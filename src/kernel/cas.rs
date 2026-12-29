//! 内容寻址 blob 存储：哈希校验、原子写入、配额与读取。

use std::collections::HashMap;
use std::fs::{File, OpenOptions};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};

use sha2::{Digest, Sha256};

use crate::kernel::error::{ErrorCode, KernelError, NextStep};
use crate::kernel::temp::{LOGIN_SCOPE, TempError, TempRoot};

pub const MAX_BLOB_BYTES: u64 = 200 * 1024 * 1024;
pub const PROFILE_QUOTA_BYTES: u64 = 2 * 1024 * 1024 * 1024;

const SNIFF_BYTES: usize = 512;
const CHUNK_BYTES: usize = 64 * 1024;
const STAGING_NAME_ATTEMPTS: usize = 8;
const COMMIT_ATTEMPTS: usize = 16;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CasLimits {
    pub max_blob_bytes: u64,
    pub profile_quota_bytes: u64,
}

impl Default for CasLimits {
    fn default() -> Self {
        Self {
            max_blob_bytes: MAX_BLOB_BYTES,
            profile_quota_bytes: PROFILE_QUOTA_BYTES,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Blob {
    pub sha256: String,
    pub bytes: u64,
    pub mime: String,
    pub ext: String,
    pub path: PathBuf,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PutOutcome {
    pub blob: Blob,
    pub reused: bool,
}

#[derive(Debug, thiserror::Error)]
pub enum CasError {
    #[error("sha256 必须是 64 位小写 hex：{0}")]
    InvalidSha256(String),
    #[error("profile_id 必须为正整数：{0}")]
    InvalidProfile(i64),
    #[error("blob 不存在：{sha256}")]
    NotFound { sha256: String },
    #[error("blob 大小超过上限 {limit} 字节（收到 {bytes} 字节）")]
    TooLarge { bytes: u64, limit: u64 },
    #[error("sha256 不匹配：期望 {expected}，实际 {actual}")]
    DigestMismatch { expected: String, actual: String },
    #[error("blob 校验失败：{sha256}（实际 sha256 {actual}）")]
    Corrupt { sha256: String, actual: String },
    #[error("配额超限：scope {scope} 已用 {used} 字节，新增 {added} 字节，上限 {limit} 字节")]
    QuotaExceeded {
        scope: String,
        used: u64,
        added: u64,
        limit: u64,
    },
    #[error("临时目录操作失败（{path}）：{source}")]
    Io {
        path: String,
        #[source]
        source: std::io::Error,
    },
    #[error("读取输入流失败：{0}")]
    Read(#[source] std::io::Error),
    #[error(transparent)]
    Temp(#[from] TempError),
}

fn io_err(path: &Path, source: std::io::Error) -> CasError {
    CasError::Io {
        path: path.display().to_string(),
        source,
    }
}

fn read_dir_opt(dir: &Path) -> Result<Option<std::fs::ReadDir>, CasError> {
    match std::fs::read_dir(dir) {
        Ok(entries) => Ok(Some(entries)),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(source) => Err(io_err(dir, source)),
    }
}

fn regular_file_meta(path: &Path) -> Result<Option<std::fs::Metadata>, CasError> {
    let meta = match std::fs::symlink_metadata(path) {
        Ok(meta) => meta,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(source) => return Err(io_err(path, source)),
    };
    if meta.file_type().is_symlink() || !meta.is_file() {
        return Ok(None);
    }
    Ok(Some(meta))
}

fn blob_from_digest(sha256: &str, ext: String, digest: &FileDigest, path: PathBuf) -> Blob {
    Blob {
        sha256: sha256.to_string(),
        bytes: digest.bytes,
        mime: sniff_mime(&digest.head).0.to_string(),
        ext,
        path,
    }
}

fn cas_error_message(err: &CasError) -> String {
    match err {
        CasError::Io { source, .. } | CasError::Temp(TempError::Io { source, .. }) => {
            format!("临时目录操作失败（io:{}）", source.kind())
        }
        CasError::Read(source) => format!("读取输入流失败（io:{}）", source.kind()),
        CasError::Temp(other) => format!("临时目录操作失败（{}）", other.summary()),
        _ => err.to_string(),
    }
}

impl From<CasError> for KernelError {
    fn from(err: CasError) -> Self {
        let message = cas_error_message(&err);
        match err {
            CasError::InvalidSha256(_) | CasError::InvalidProfile(_) => {
                KernelError::new(ErrorCode::InvalidArgs, message)
            }
            CasError::Temp(TempError::Io { .. }) | CasError::Io { .. } | CasError::Read(_) => {
                KernelError::internal(message)
            }
            CasError::Temp(_) => KernelError::new(ErrorCode::InvalidArgs, message),
            CasError::NotFound { .. } => {
                KernelError::new(ErrorCode::NotFound, message).with_next(NextStep::Fix {
                    hint: "按 sha256 重新物化或重新上传 blob".to_string(),
                })
            }
            CasError::TooLarge { .. } => KernelError::new(ErrorCode::BlobTooLarge, message),
            CasError::DigestMismatch { .. } => {
                KernelError::new(ErrorCode::BlobDigestMismatch, message)
            }
            CasError::Corrupt { .. } => KernelError::new(ErrorCode::BlobCorrupt, message),
            CasError::QuotaExceeded { .. } => KernelError::new(ErrorCode::QuotaExceeded, message)
                .with_next(NextStep::Fix {
                    hint: "清理该 profile 不再需要的 TempRoot 资产后重试".to_string(),
                }),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Cas {
    temp: TempRoot,
    limits: CasLimits,
}

impl Cas {
    pub fn new(temp: TempRoot) -> Self {
        Self {
            temp,
            limits: CasLimits::default(),
        }
    }

    pub fn with_limits(temp: TempRoot, limits: CasLimits) -> Self {
        Self { temp, limits }
    }

    pub fn temp(&self) -> &TempRoot {
        &self.temp
    }

    pub fn limits(&self) -> CasLimits {
        self.limits
    }

    pub fn put_bytes(
        &self,
        profile: Option<i64>,
        bytes: &[u8],
        expected_sha256: Option<&str>,
    ) -> Result<PutOutcome, CasError> {
        self.put_reader(profile, bytes, expected_sha256)
    }

    pub fn put_reader<R: Read>(
        &self,
        profile: Option<i64>,
        mut reader: R,
        expected_sha256: Option<&str>,
    ) -> Result<PutOutcome, CasError> {
        let scope = scope_name(profile)?;
        if let Some(expected) = expected_sha256 {
            validate_sha256(expected)?;
        }
        let staging_dir = self.staging_dir(profile)?;
        let (staged_path, mut file) = create_staging_file(&staging_dir)?;
        let mut guard = StagedGuard::new(staged_path.clone());

        let mut hasher = Sha256::new();
        let mut buffer = vec![0u8; CHUNK_BYTES];
        let mut head = Vec::with_capacity(SNIFF_BYTES);
        let mut total: u64 = 0;
        loop {
            let read = reader.read(&mut buffer).map_err(CasError::Read)?;
            if read == 0 {
                break;
            }
            total = total.saturating_add(read as u64);
            if total > self.limits.max_blob_bytes {
                return Err(CasError::TooLarge {
                    bytes: total,
                    limit: self.limits.max_blob_bytes,
                });
            }
            if head.len() < SNIFF_BYTES {
                let take = (SNIFF_BYTES - head.len()).min(read);
                head.extend_from_slice(&buffer[..take]);
            }
            hasher.update(&buffer[..read]);
            file.write_all(&buffer[..read])
                .map_err(|source| io_err(&staged_path, source))?;
        }
        file.flush()
            .map_err(|source| io_err(&staged_path, source))?;
        drop(file);

        let actual = hex(&hasher.finalize());
        if let Some(expected) = expected_sha256
            && expected != actual
        {
            return Err(CasError::DigestMismatch {
                expected: expected.to_string(),
                actual,
            });
        }
        let (mime, ext) = sniff_mime(&head);

        let scope_dir = self.scope_dir(&scope);
        let target = self.temp.asset_path(profile, &actual, ext)?;
        let scope_lock = scope_commit_lock(&scope_dir);
        let _commit_guard = scope_lock
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let mut last_error = None;
        for attempt in 0..COMMIT_ATTEMPTS {
            self.temp.asset_scope_dir(profile)?;
            if let Some(existing) = find_valid(&scope_dir, &actual)? {
                return Ok(PutOutcome {
                    blob: existing,
                    reused: true,
                });
            }
            self.check_quota(profile, total)?;
            match std::fs::rename(&staged_path, &target) {
                Ok(()) => {
                    guard.disarm();
                    return Ok(PutOutcome {
                        blob: Blob {
                            sha256: actual,
                            bytes: total,
                            mime: mime.to_string(),
                            ext: ext.to_string(),
                            path: target,
                        },
                        reused: false,
                    });
                }
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                    self.temp.asset_scope_dir(profile)?;
                    if attempt + 1 == COMMIT_ATTEMPTS {
                        last_error = Some(err);
                    }
                }
                Err(err)
                    if err.kind() == std::io::ErrorKind::AlreadyExists
                        || err.kind() == std::io::ErrorKind::PermissionDenied =>
                {
                    if target.is_file() && !file_matches(&target, &actual)? {
                        let _ = std::fs::remove_file(&target);
                    }
                    if attempt + 1 == COMMIT_ATTEMPTS {
                        last_error = Some(err);
                    }
                }
                Err(err) => return Err(io_err(&target, err)),
            }
        }
        Err(io_err(
            &target,
            last_error.unwrap_or_else(|| std::io::Error::other("并发写入 CAS 未能收敛到同一路径")),
        ))
    }

    pub fn verify(&self, profile: Option<i64>, sha256: &str) -> Result<Blob, CasError> {
        let scope = scope_name(profile)?;
        validate_sha256(sha256)?;
        let scope_dir = self.scope_dir(&scope);
        let candidates = blob_candidates(&scope_dir, sha256)?;
        if candidates.is_empty() {
            return Err(CasError::NotFound {
                sha256: sha256.to_string(),
            });
        }
        let mut last_actual = None;
        for (ext, path) in candidates {
            let digest = digest_file(&path)?;
            if digest.sha256 == sha256 {
                return Ok(blob_from_digest(sha256, ext, &digest, path));
            }
            last_actual = Some(digest.sha256);
        }
        Err(CasError::Corrupt {
            sha256: sha256.to_string(),
            actual: last_actual.unwrap_or_default(),
        })
    }

    pub fn open(&self, profile: Option<i64>, sha256: &str) -> Result<(Blob, File), CasError> {
        for attempt in 0..4 {
            let blob = self.verify(profile, sha256)?;
            match File::open(&blob.path) {
                Ok(file) => return Ok((blob, file)),
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                    if attempt < 3 {
                        continue;
                    }
                    return Err(CasError::NotFound {
                        sha256: sha256.to_string(),
                    });
                }
                Err(source) => return Err(io_err(&blob.path, source)),
            }
        }
        Err(CasError::NotFound {
            sha256: sha256.to_string(),
        })
    }

    pub fn usage(&self, profile: Option<i64>) -> Result<u64, CasError> {
        let scope = scope_name(profile)?;
        let scope_dir = self.scope_dir(&scope);
        let Some(entries) = read_dir_opt(&scope_dir)? else {
            return Ok(0);
        };
        let mut total = 0u64;
        for entry in entries {
            let entry = entry.map_err(|source| io_err(&scope_dir, source))?;
            let name = entry.file_name();
            let Some(name) = name.to_str() else {
                continue;
            };
            let Some((stem, ext)) = name.split_once('.') else {
                continue;
            };
            if !is_sha256_hex(stem) || !is_safe_ext(ext) {
                continue;
            }
            if let Some(meta) = regular_file_meta(&entry.path())? {
                total = total.saturating_add(meta.len());
            }
        }
        Ok(total)
    }

    pub fn check_quota(&self, profile: Option<i64>, additional_bytes: u64) -> Result<(), CasError> {
        let scope = scope_name(profile)?;
        let used = self.usage(profile)?;
        let limit = self.limits.profile_quota_bytes;
        if used.saturating_add(additional_bytes) > limit {
            return Err(CasError::QuotaExceeded {
                scope,
                used,
                added: additional_bytes,
                limit,
            });
        }
        Ok(())
    }

    fn scope_dir(&self, scope: &str) -> PathBuf {
        self.temp.root().join("assets").join(scope)
    }

    fn staging_dir(&self, profile: Option<i64>) -> Result<PathBuf, CasError> {
        match profile {
            Some(id) if id > 0 => Ok(self.temp.staging_scope_dir(id)?),
            Some(id) => Err(CasError::InvalidProfile(id)),
            None => {
                let dir = self.temp.staging_dir()?.join(LOGIN_SCOPE);
                create_private_dir(&dir)?;
                Ok(dir)
            }
        }
    }
}

fn scope_commit_lock(scope_dir: &Path) -> Arc<Mutex<()>> {
    static LOCKS: OnceLock<Mutex<HashMap<PathBuf, Arc<Mutex<()>>>>> = OnceLock::new();
    let locks = LOCKS.get_or_init(|| Mutex::new(HashMap::new()));
    let mut map = locks
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    Arc::clone(
        map.entry(scope_dir.to_path_buf())
            .or_insert_with(|| Arc::new(Mutex::new(()))),
    )
}

fn scope_name(profile: Option<i64>) -> Result<String, CasError> {
    match profile {
        Some(id) if id > 0 => Ok(id.to_string()),
        Some(id) => Err(CasError::InvalidProfile(id)),
        None => Ok(LOGIN_SCOPE.to_string()),
    }
}

fn validate_sha256(raw: &str) -> Result<(), CasError> {
    if is_sha256_hex(raw) {
        Ok(())
    } else {
        Err(CasError::InvalidSha256(raw.to_string()))
    }
}

fn is_sha256_hex(raw: &str) -> bool {
    raw.len() == 64
        && raw
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

fn is_safe_ext(raw: &str) -> bool {
    !raw.is_empty() && raw.len() <= 16 && raw.bytes().all(|byte| byte.is_ascii_alphanumeric())
}

struct StagedGuard {
    path: PathBuf,
    armed: bool,
}

impl StagedGuard {
    fn new(path: PathBuf) -> Self {
        Self { path, armed: true }
    }

    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for StagedGuard {
    fn drop(&mut self) {
        if self.armed {
            let _ = std::fs::remove_file(&self.path);
        }
    }
}

fn create_staging_file(dir: &Path) -> Result<(PathBuf, File), CasError> {
    for _ in 0..STAGING_NAME_ATTEMPTS {
        let path = dir.join(format!("upload-{}", crate::kernel::random_hex(16)));
        let mut options = OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt as _;
            options.mode(0o600);
        }
        match options.open(&path) {
            Ok(file) => return Ok((path, file)),
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                create_private_dir(dir)?;
                continue;
            }
            Err(source) => return Err(io_err(&path, source)),
        }
    }
    Err(io_err(
        dir,
        std::io::Error::other("无法生成唯一的暂存文件名"),
    ))
}

fn create_private_dir(path: &Path) -> Result<(), CasError> {
    std::fs::create_dir_all(path).map_err(|source| io_err(path, source))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700))
            .map_err(|source| io_err(path, source))?;
    }
    Ok(())
}

fn blob_candidates(scope_dir: &Path, sha256: &str) -> Result<Vec<(String, PathBuf)>, CasError> {
    let Some(entries) = read_dir_opt(scope_dir)? else {
        return Ok(Vec::new());
    };
    let mut candidates = Vec::new();
    for entry in entries {
        let entry = entry.map_err(|source| io_err(scope_dir, source))?;
        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            continue;
        };
        let Some(rest) = name.strip_prefix(sha256) else {
            continue;
        };
        let Some(ext) = rest.strip_prefix('.') else {
            continue;
        };
        if !is_safe_ext(ext) {
            continue;
        }
        let path = entry.path();
        if regular_file_meta(&path)?.is_some() {
            candidates.push((ext.to_string(), path));
        }
    }
    candidates.sort();
    Ok(candidates)
}

fn find_valid(scope_dir: &Path, sha256: &str) -> Result<Option<Blob>, CasError> {
    for (ext, path) in blob_candidates(scope_dir, sha256)? {
        let digest = digest_file(&path)?;
        if digest.sha256 == sha256 {
            return Ok(Some(blob_from_digest(sha256, ext, &digest, path)));
        }
    }
    Ok(None)
}

fn file_matches(path: &Path, sha256: &str) -> Result<bool, CasError> {
    Ok(digest_file(path)?.sha256 == sha256)
}

struct FileDigest {
    sha256: String,
    bytes: u64,
    head: Vec<u8>,
}

fn digest_file(path: &Path) -> Result<FileDigest, CasError> {
    let mut file = File::open(path).map_err(|source| io_err(path, source))?;
    let mut hasher = Sha256::new();
    let mut buffer = vec![0u8; CHUNK_BYTES];
    let mut head = Vec::with_capacity(SNIFF_BYTES);
    let mut total = 0u64;
    loop {
        let read = file
            .read(&mut buffer)
            .map_err(|source| io_err(path, source))?;
        if read == 0 {
            break;
        }
        total = total.saturating_add(read as u64);
        if head.len() < SNIFF_BYTES {
            let take = (SNIFF_BYTES - head.len()).min(read);
            head.extend_from_slice(&buffer[..take]);
        }
        hasher.update(&buffer[..read]);
    }
    Ok(FileDigest {
        sha256: hex(&hasher.finalize()),
        bytes: total,
        head,
    })
}

fn hex(bytes: &[u8]) -> String {
    use std::fmt::Write as _;

    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        let _ = write!(out, "{byte:02x}");
    }
    out
}

fn sniff_mime(head: &[u8]) -> (&'static str, &'static str) {
    if head.starts_with(&[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A]) {
        return ("image/png", "png");
    }
    if head.starts_with(&[0xFF, 0xD8, 0xFF]) {
        return ("image/jpeg", "jpg");
    }
    if head.starts_with(b"GIF87a") || head.starts_with(b"GIF89a") {
        return ("image/gif", "gif");
    }
    if head.len() >= 12 && &head[0..4] == b"RIFF" {
        if &head[8..12] == b"WAVE" {
            return ("audio/wav", "wav");
        }
        if &head[8..12] == b"WEBP" {
            return ("image/webp", "webp");
        }
    }
    if head.starts_with(b"%PDF-") {
        return ("application/pdf", "pdf");
    }
    if head.starts_with(b"OggS") {
        return ("audio/ogg", "ogg");
    }
    if head.starts_with(b"fLaC") {
        return ("audio/flac", "flac");
    }
    if head.len() >= 12 && &head[4..8] == b"ftyp" {
        const BRANDS: [&[u8; 4]; 8] = [
            b"M4A ", b"M4B ", b"M4P ", b"mp41", b"mp42", b"isom", b"iso2", b"dash",
        ];
        if BRANDS.iter().any(|brand| brand.as_slice() == &head[8..12]) {
            return ("audio/mp4", "m4a");
        }
    }
    if head.len() >= 2 && head[0] == 0xFF && matches!(head[1], 0xF1 | 0xF9) {
        return ("audio/aac", "aac");
    }
    if head.starts_with(b"ID3") {
        return ("audio/mpeg", "mp3");
    }
    if head.len() >= 2 && head[0] == 0xFF && (head[1] & 0xE0) == 0xE0 {
        return ("audio/mpeg", "mp3");
    }
    if head.starts_with(&[0x50, 0x4B, 0x03, 0x04]) {
        return ("application/zip", "zip");
    }
    ("application/octet-stream", "bin")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;
    use std::sync::atomic::{AtomicI64, Ordering};
    use std::sync::{Arc, Barrier};
    use std::thread;
    static NEXT_PROFILE: AtomicI64 = AtomicI64::new(0);
    struct Scope {
        temp: TempRoot,
        profile: i64,
    }
    impl Scope {
        fn new() -> Self {
            let profile = 9_000_000
                + (i64::from(std::process::id() % 1000)) * 1000
                + NEXT_PROFILE.fetch_add(1, Ordering::SeqCst);
            Self {
                temp: TempRoot::new(),
                profile,
            }
        }
        fn cas(&self) -> Cas {
            Cas::new(self.temp.clone())
        }
        fn cas_with(&self, limits: CasLimits) -> Cas {
            Cas::with_limits(self.temp.clone(), limits)
        }
        fn dir(&self, base: &str) -> PathBuf {
            self.temp.root().join(base).join(self.profile.to_string())
        }
    }
    impl Drop for Scope {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(self.dir("assets"));
            let _ = std::fs::remove_dir_all(self.dir("staging"));
        }
    }
    fn sha256_hex(bytes: &[u8]) -> String {
        hex(&Sha256::digest(bytes))
    }
    fn read_dir_names(path: &Path) -> Vec<std::ffi::OsString> {
        std::fs::read_dir(path)
            .map(|entries| entries.map(|entry| entry.unwrap().file_name()).collect())
            .unwrap_or_default()
    }
    #[test]
    fn hash_mismatch_is_rejected_without_storing_anything() {
        let scope = Scope::new();
        let cas = scope.cas();
        let wrong = "0".repeat(64);
        let err = cas
            .put_bytes(Some(scope.profile), b"payload", Some(&wrong))
            .unwrap_err();
        match err {
            CasError::DigestMismatch { expected, actual } => {
                assert_eq!(expected, wrong);
                assert_eq!(actual, sha256_hex(b"payload"));
            }
            other => panic!("应报 DigestMismatch，收到 {other:?}"),
        }
        assert!(!scope.dir("assets").exists(), "不匹配不得落盘");
        assert!(read_dir_names(&scope.dir("staging")).is_empty());
        let err = cas
            .put_bytes(Some(scope.profile), b"payload", Some("not-a-sha"))
            .unwrap_err();
        assert!(matches!(err, CasError::InvalidSha256(_)));
        assert!(!scope.dir("assets").exists());
    }
    #[test]
    fn oversized_blob_is_rejected_at_the_limit() {
        let scope = Scope::new();
        let cas = scope.cas_with(CasLimits {
            max_blob_bytes: 8,
            profile_quota_bytes: 1024,
        });
        let err = cas
            .put_bytes(Some(scope.profile), b"123456789", None)
            .unwrap_err();
        match err {
            CasError::TooLarge { bytes, limit } => {
                assert_eq!(limit, 8);
                assert!(bytes > 8);
            }
            other => panic!("应报 TooLarge，收到 {other:?}"),
        }
        assert!(!scope.dir("assets").exists());
        assert_eq!(
            cas.put_bytes(Some(scope.profile), b"12345678", None)
                .unwrap()
                .blob
                .bytes,
            8
        );
    }
    #[test]
    fn concurrent_puts_of_same_content_converge_to_one_path() {
        let scope = Scope::new();
        let cas = Arc::new(scope.cas());
        let data = Arc::new(vec![0xABu8; 32 * 1024]);
        let expected = sha256_hex(&data);
        let threads = 8;
        let barrier = Arc::new(Barrier::new(threads));
        let mut handles = Vec::new();
        for _ in 0..threads {
            let (cas, data, barrier, expected) = (
                Arc::clone(&cas),
                Arc::clone(&data),
                Arc::clone(&barrier),
                expected.clone(),
            );
            let profile = scope.profile;
            handles.push(thread::spawn(move || {
                barrier.wait();
                cas.put_bytes(Some(profile), &data, Some(&expected))
                    .unwrap()
            }));
        }
        let outcomes: Vec<PutOutcome> = handles.into_iter().map(|h| h.join().unwrap()).collect();
        let paths: HashSet<PathBuf> = outcomes.iter().map(|o| o.blob.path.clone()).collect();
        assert_eq!(paths.len(), 1, "并发写同一内容只能有一条路径");
        assert!(outcomes.iter().any(|o| !o.reused), "至少一个写入者落盘");
        assert_eq!(
            read_dir_names(&scope.dir("assets")).len(),
            1,
            "盘上只有一份"
        );
        assert!(
            read_dir_names(&scope.dir("staging")).is_empty(),
            "暂存全部清掉"
        );
        assert_eq!(
            cas.verify(Some(scope.profile), &expected).unwrap().path,
            outcomes[0].blob.path
        );
    }
    #[test]
    fn quota_is_checked_per_scope_and_reuse_does_not_add_usage() {
        let scope = Scope::new();
        let other = Scope::new();
        let limits = CasLimits {
            max_blob_bytes: 1024,
            profile_quota_bytes: 12,
        };
        let cas = scope.cas_with(limits);
        let cas_other = other.cas_with(limits);
        cas.put_bytes(Some(scope.profile), b"aaaaaa", None).unwrap();
        assert_eq!(cas.usage(Some(scope.profile)).unwrap(), 6);
        assert!(cas.check_quota(Some(scope.profile), 6).is_ok());
        assert!(matches!(
            cas.check_quota(Some(scope.profile), 7),
            Err(CasError::QuotaExceeded { .. })
        ));
        let err = cas
            .put_bytes(Some(scope.profile), b"bbbbbbb", None)
            .unwrap_err();
        match err {
            CasError::QuotaExceeded {
                scope: name,
                used,
                added,
                limit,
            } => {
                assert_eq!(name, scope.profile.to_string());
                assert_eq!((used, added, limit), (6, 7, 12));
            }
            other => panic!("应报配额超限，收到 {other:?}"),
        }
        assert!(
            cas.put_bytes(Some(scope.profile), b"aaaaaa", None)
                .unwrap()
                .reused
        );
        assert_eq!(cas.usage(Some(scope.profile)).unwrap(), 6);
        let other_put = cas_other
            .put_bytes(Some(other.profile), b"cccccc", None)
            .unwrap();
        assert!(!other_put.reused);
        assert_eq!(cas.usage(Some(other.profile)).unwrap(), 6);
    }
    #[test]
    fn scopes_are_isolated_and_paths_are_validated() {
        let scope = Scope::new();
        let other = Scope::new();
        let cas = scope.cas();
        let outcome = cas.put_bytes(Some(scope.profile), b"scoped", None).unwrap();
        assert!(matches!(
            cas.verify(Some(other.profile), &outcome.blob.sha256)
                .unwrap_err(),
            CasError::NotFound { .. }
        ));
        assert!(matches!(
            cas.verify(None, &outcome.blob.sha256).unwrap_err(),
            CasError::NotFound { .. }
        ));
        for bad in ["../../etc/passwd", "", "ABCDEF", &"g".repeat(64)] {
            assert!(
                matches!(
                    cas.verify(Some(scope.profile), bad).unwrap_err(),
                    CasError::InvalidSha256(_)
                ),
                "应拒绝非法 sha：{bad:?}"
            );
        }
        assert!(matches!(
            cas.verify(Some(-1), &outcome.blob.sha256).unwrap_err(),
            CasError::InvalidProfile(-1)
        ));
        assert!(matches!(
            cas.put_bytes(Some(0), b"x", None).unwrap_err(),
            CasError::InvalidProfile(0)
        ));
        let login = b"login-challenge-image";
        let sha = sha256_hex(login);
        let login_outcome = cas.put_bytes(None, login, None).unwrap();
        assert_eq!(
            login_outcome.blob.path,
            cas.temp()
                .root()
                .join("assets")
                .join(LOGIN_SCOPE)
                .join(format!("{sha}.bin"))
        );
        assert_eq!(cas.verify(None, &sha).unwrap(), login_outcome.blob);
        let _ = std::fs::remove_file(&login_outcome.blob.path);
    }
    #[test]
    fn cas_errors_map_to_the_stable_error_taxonomy() {
        let mapper: fn(CasError) -> KernelError = KernelError::from;
        let cases = [
            (
                CasError::InvalidSha256("x".into()),
                ErrorCode::InvalidArgs,
                400,
            ),
            (CasError::InvalidProfile(0), ErrorCode::InvalidArgs, 400),
            (
                CasError::NotFound {
                    sha256: "a".repeat(64),
                },
                ErrorCode::NotFound,
                404,
            ),
            (
                CasError::TooLarge {
                    bytes: 11,
                    limit: 10,
                },
                ErrorCode::BlobTooLarge,
                422,
            ),
            (
                CasError::DigestMismatch {
                    expected: "a".repeat(64),
                    actual: "b".repeat(64),
                },
                ErrorCode::BlobDigestMismatch,
                422,
            ),
            (
                CasError::Corrupt {
                    sha256: "a".repeat(64),
                    actual: "b".repeat(64),
                },
                ErrorCode::BlobCorrupt,
                500,
            ),
            (
                CasError::QuotaExceeded {
                    scope: "7".into(),
                    used: 10,
                    added: 5,
                    limit: 12,
                },
                ErrorCode::QuotaExceeded,
                409,
            ),
        ];
        for (err, code, status) in cases {
            let mapped = mapper(err);
            assert_eq!(mapped.code(), code);
            assert_eq!(mapped.http_status(), status);
        }
    }
    #[test]
    fn cas_io_errors_redact_paths() {
        let secret = "C:\\secret\\temp\\xxt\\assets\\7";
        let io = || std::io::Error::new(std::io::ErrorKind::PermissionDenied, "denied");
        for err in [
            CasError::Io {
                path: secret.to_string(),
                source: io(),
            },
            CasError::Temp(TempError::Io {
                path: secret.to_string(),
                source: io(),
            }),
        ] {
            let mapped = KernelError::from(err);
            assert_eq!(mapped.code(), ErrorCode::Internal);
            assert!(
                mapped
                    .message()
                    .contains("临时目录操作失败（io:permission denied）"),
                "{}",
                mapped.message()
            );
            assert!(!mapped.message().contains(secret));
        }
        let mapped = KernelError::from(CasError::Read(std::io::Error::new(
            std::io::ErrorKind::BrokenPipe,
            "broken",
        )));
        assert_eq!(mapped.code(), ErrorCode::Internal);
        assert!(
            mapped
                .message()
                .contains("读取输入流失败（io:broken pipe）"),
            "{}",
            mapped.message()
        );
    }
}
