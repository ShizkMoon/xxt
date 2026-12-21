//! CAS：`TempRoot/assets/<scope>/<sha256>.<ext>` 内容寻址资产存储（设计 §5.5）。
//!
//! 一份字节一条路径：边读边算 sha256、记前 512 字节嗅探 mime、超限即停；字节先落到
//! `staging/<scope>/upload-*`，校验通过后原子 rename 进 CAS。同一内容已存在且复算校验通过时
//! 复用现有路径（并发写同一内容收敛到一条路径，幂等）。读前复算 sha256，不符即报损坏。
//!
//! 单文件上限 200 MiB、每 scope（profile 或 `_login`）配额 2 GiB 由 [`CasLimits`] 给出；配额
//! 是写前检查（先校验已有内容可复用，再检查 `已用 + 新增 ≤ 上限`）。Unix 暂存文件 0600、
//! 目录 0700；Windows 依赖用户 Temp 的 ACL。

use std::collections::HashMap;
use std::fs::{File, OpenOptions};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};

use sha2::{Digest, Sha256};

use crate::kernel::error::{ErrorCode, KernelError, NextStep};
use crate::kernel::temp::{TempError, TempRoot, LOGIN_SCOPE};

/// 单文件上限：200 MiB。
pub const MAX_BLOB_BYTES: u64 = 200 * 1024 * 1024;
/// 每 scope 配额：2 GiB。
pub const PROFILE_QUOTA_BYTES: u64 = 2 * 1024 * 1024 * 1024;

const SNIFF_BYTES: usize = 512;
const CHUNK_BYTES: usize = 64 * 1024;
const STAGING_NAME_ATTEMPTS: usize = 8;
const COMMIT_ATTEMPTS: usize = 16;

/// CAS 的容量上限。默认按设计；测试可注入小上限。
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

/// 一个已落 CAS 的 blob。`path` 是 `assets/<scope>/<sha256>.<ext>` 的绝对路径。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Blob {
    pub sha256: String,
    pub bytes: u64,
    pub mime: String,
    pub ext: String,
    pub path: PathBuf,
}

/// 一次写入的结果；`reused` 表示同一 scope 内已有同内容 blob，未新增文件。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PutOutcome {
    pub blob: Blob,
    pub reused: bool,
}

/// CAS 失败归类。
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

impl From<CasError> for KernelError {
    fn from(err: CasError) -> Self {
        let message = err.to_string();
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

/// 内容寻址资产存储。`TempRoot` 固定 `<系统临时目录>/xxt`，不在配置里覆盖。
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

    /// 字节写入：等价于 `put_reader(profile, bytes.as_slice(), expected_sha256)`。
    pub fn put_bytes(
        &self,
        profile: Option<i64>,
        bytes: &[u8],
        expected_sha256: Option<&str>,
    ) -> Result<PutOutcome, CasError> {
        self.put_reader(profile, bytes, expected_sha256)
    }

    /// 流式写入：边读边算 sha256、嗅探前 512 字节、超过单文件上限即停。
    ///
    /// `expected_sha256` 给出时（如 `PUT /v1/blobs/{sha256}`）必须与字节复算结果一致。
    /// 同一 scope 内已有同内容且校验通过的 blob 时复用其路径，不重写。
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
                .map_err(|source| CasError::Io {
                    path: staged_path.display().to_string(),
                    source,
                })?;
        }
        file.flush().map_err(|source| CasError::Io {
            path: staged_path.display().to_string(),
            source,
        })?;
        drop(file);

        let actual = hex(&hasher.finalize());
        if let Some(expected) = expected_sha256 {
            if expected != actual {
                return Err(CasError::DigestMismatch {
                    expected: expected.to_string(),
                    actual,
                });
            }
        }
        let (mime, ext) = sniff_mime(&head);

        let scope_dir = self.scope_dir(&scope);
        let target = self.temp.asset_path(profile, &actual, ext)?;
        // 配额统计 + rename 提交在按 scope 串行的临界区内完成，避免并发 PUT 同时通过配额
        // 检查后一起落盘超配额；同进程的所有 Cas 实例共享同一把 scope 锁。
        let scope_lock = scope_commit_lock(&scope_dir);
        let _commit_guard = scope_lock
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let mut last_error = None;
        for attempt in 0..COMMIT_ATTEMPTS {
            // GC / temp.clean 可能刚删除空目录：每次提交前重建父目录（幂等）。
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
                    // 目录在 rename 前被并发清理掉：重建父目录后重试。
                    self.temp.asset_scope_dir(profile)?;
                    if attempt + 1 == COMMIT_ATTEMPTS {
                        last_error = Some(err);
                    }
                }
                Err(err)
                    if err.kind() == std::io::ErrorKind::AlreadyExists
                        || err.kind() == std::io::ErrorKind::PermissionDenied =>
                {
                    // Windows：目标已存在时 rename 不覆盖。损坏的旧副本删掉后重试；
                    // 有效副本会在下一轮 find_valid 命中并复用。
                    if target.is_file() && !file_matches(&target, &actual)? {
                        let _ = std::fs::remove_file(&target);
                    }
                    if attempt + 1 == COMMIT_ATTEMPTS {
                        last_error = Some(err);
                    }
                }
                Err(err) => {
                    return Err(CasError::Io {
                        path: target.display().to_string(),
                        source: err,
                    })
                }
            }
        }
        Err(CasError::Io {
            path: target.display().to_string(),
            source: last_error
                .unwrap_or_else(|| std::io::Error::other("并发写入 CAS 未能收敛到同一路径")),
        })
    }

    /// 校验并定位 blob：读前复算 sha256，不符报 `Corrupt`，没有报 `NotFound`。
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
                return Ok(Blob {
                    sha256: sha256.to_string(),
                    bytes: digest.bytes,
                    mime: sniff_mime(&digest.head).0.to_string(),
                    ext,
                    path,
                });
            }
            last_actual = Some(digest.sha256);
        }
        Err(CasError::Corrupt {
            sha256: sha256.to_string(),
            actual: last_actual.unwrap_or_default(),
        })
    }

    /// 复算校验后打开只读文件句柄：大文件由调用方流式读（HTTP Range 的后续基础）。
    /// GC 清理可能在校验与打开之间删掉旧文件：短暂重试，仍不存在按 `NotFound` 处理。
    pub fn open(&self, profile: Option<i64>, sha256: &str) -> Result<(Blob, File), CasError> {
        for attempt in 0..4 {
            let blob = self.verify(profile, sha256)?;
            match File::open(&blob.path) {
                Ok(file) => return Ok((blob, file)),
                Err(err) if err.kind() == std::io::ErrorKind::NotFound && attempt < 3 => {
                    continue;
                }
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                    return Err(CasError::NotFound {
                        sha256: sha256.to_string(),
                    });
                }
                Err(source) => {
                    return Err(CasError::Io {
                        path: blob.path.display().to_string(),
                        source,
                    })
                }
            }
        }
        Err(CasError::NotFound {
            sha256: sha256.to_string(),
        })
    }

    /// 某 scope 当前占用的字节数（只统计 `<64hex>.<ext>` 形态的普通文件）。
    pub fn usage(&self, profile: Option<i64>) -> Result<u64, CasError> {
        let scope = scope_name(profile)?;
        let scope_dir = self.scope_dir(&scope);
        let entries = match std::fs::read_dir(&scope_dir) {
            Ok(entries) => entries,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(0),
            Err(source) => {
                return Err(CasError::Io {
                    path: scope_dir.display().to_string(),
                    source,
                })
            }
        };
        let mut total = 0u64;
        for entry in entries {
            let entry = entry.map_err(|source| CasError::Io {
                path: scope_dir.display().to_string(),
                source,
            })?;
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
            let path = entry.path();
            let meta = match std::fs::symlink_metadata(&path) {
                Ok(meta) => meta,
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => continue,
                Err(source) => {
                    return Err(CasError::Io {
                        path: path.display().to_string(),
                        source,
                    })
                }
            };
            if meta.file_type().is_symlink() || !meta.is_file() {
                continue;
            }
            total = total.saturating_add(meta.len());
        }
        Ok(total)
    }

    /// 配额检查接口：`已用 + 本次新增 ≤ 每 profile 2 GiB`。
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

    /// `staging/<scope>`；与 `TempRoot` 的 `staging/` 布局一致，目录 0700。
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

/// 同进程内按 `assets/<scope>` 目录串行的提交锁（配额检查 + rename 的临界区）。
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

/// 暂存文件守卫：出错或提前返回时删掉暂存文件；rename 成功后解除。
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
                // GC 清掉了空暂存目录：重建后重试。
                create_private_dir(dir)?;
                continue;
            }
            Err(source) => {
                return Err(CasError::Io {
                    path: path.display().to_string(),
                    source,
                })
            }
        }
    }
    Err(CasError::Io {
        path: dir.display().to_string(),
        source: std::io::Error::other("无法生成唯一的暂存文件名"),
    })
}

fn create_private_dir(path: &Path) -> Result<(), CasError> {
    std::fs::create_dir_all(path).map_err(|source| CasError::Io {
        path: path.display().to_string(),
        source,
    })?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700)).map_err(
            |source| CasError::Io {
                path: path.display().to_string(),
                source,
            },
        )?;
    }
    Ok(())
}

/// 列出 `<scope>` 下形如 `<sha256>.<ext>` 的候选文件（按 ext 名排序，符号链接与非普通文件跳过）。
fn blob_candidates(scope_dir: &Path, sha256: &str) -> Result<Vec<(String, PathBuf)>, CasError> {
    let entries = match std::fs::read_dir(scope_dir) {
        Ok(entries) => entries,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(source) => {
            return Err(CasError::Io {
                path: scope_dir.display().to_string(),
                source,
            })
        }
    };
    let mut candidates = Vec::new();
    for entry in entries {
        let entry = entry.map_err(|source| CasError::Io {
            path: scope_dir.display().to_string(),
            source,
        })?;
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
        let meta = match std::fs::symlink_metadata(&path) {
            Ok(meta) => meta,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => continue,
            Err(source) => {
                return Err(CasError::Io {
                    path: path.display().to_string(),
                    source,
                })
            }
        };
        if meta.file_type().is_symlink() || !meta.is_file() {
            continue;
        }
        candidates.push((ext.to_string(), path));
    }
    candidates.sort();
    Ok(candidates)
}

/// 找同内容且复算通过的有效副本；损坏副本跳过（put 后续会覆盖/替换它）。
fn find_valid(scope_dir: &Path, sha256: &str) -> Result<Option<Blob>, CasError> {
    for (ext, path) in blob_candidates(scope_dir, sha256)? {
        let digest = digest_file(&path)?;
        if digest.sha256 == sha256 {
            return Ok(Some(Blob {
                sha256: sha256.to_string(),
                bytes: digest.bytes,
                mime: sniff_mime(&digest.head).0.to_string(),
                ext,
                path,
            }));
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
    let mut file = File::open(path).map_err(|source| CasError::Io {
        path: path.display().to_string(),
        source,
    })?;
    let mut hasher = Sha256::new();
    let mut buffer = vec![0u8; CHUNK_BYTES];
    let mut head = Vec::with_capacity(SNIFF_BYTES);
    let mut total = 0u64;
    loop {
        let read = file.read(&mut buffer).map_err(|source| CasError::Io {
            path: path.display().to_string(),
            source,
        })?;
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

/// 按前 512 字节嗅探 mime 与扩展名（设计 §5.5：以字节嗅探为准，音频覆盖 mp3 / m4a / aac /
/// wav / ogg / flac 等）。未知格式落 `application/octet-stream` / `bin`。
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
    if head.len() >= 12 && &head[0..4] == b"RIFF" && &head[8..12] == b"WAVE" {
        return ("audio/wav", "wav");
    }
    if head.len() >= 12 && &head[0..4] == b"RIFF" && &head[8..12] == b"WEBP" {
        return ("image/webp", "webp");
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
        let brand = &head[8..12];
        if brand == b"M4A "
            || brand == b"M4B "
            || brand == b"M4P "
            || brand == b"mp41"
            || brand == b"mp42"
            || brand == b"isom"
            || brand == b"iso2"
            || brand == b"dash"
        {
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
    use std::collections::HashSet;
    use std::io::Cursor;
    use std::sync::atomic::{AtomicI64, Ordering};
    use std::sync::{Arc, Barrier};
    use std::thread;

    use super::*;

    static NEXT_PROFILE: AtomicI64 = AtomicI64::new(0);

    /// 每个用例独占一个临时 profile scope，结束后删掉对应的 `assets/` 与 `staging/` 目录。
    struct Scope {
        temp: TempRoot,
        profile: i64,
    }

    impl Scope {
        fn new(tag: &str) -> Self {
            let _ = tag;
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

        fn assets_dir(&self) -> PathBuf {
            self.temp
                .root()
                .join("assets")
                .join(self.profile.to_string())
        }

        fn staging_dir(&self) -> PathBuf {
            self.temp
                .root()
                .join("staging")
                .join(self.profile.to_string())
        }
    }

    impl Drop for Scope {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(self.assets_dir());
            let _ = std::fs::remove_dir_all(self.staging_dir());
        }
    }

    fn sha256_hex(bytes: &[u8]) -> String {
        hex(&Sha256::digest(bytes))
    }

    const PNG: &[u8] = &[
        0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D,
    ];

    #[test]
    fn put_writes_content_addressed_blob_and_reuses_same_bytes() {
        let scope = Scope::new("put");
        let cas = scope.cas();
        let bytes = b"hello world";
        let expected = "b94d27b9934d3e08a52e52d7da7dabfac484efe37a5380ee9088f7ace2efcde9";
        assert_eq!(sha256_hex(bytes), expected);

        let first = cas
            .put_bytes(Some(scope.profile), bytes, Some(expected))
            .unwrap();
        assert!(!first.reused);
        assert_eq!(first.blob.sha256, expected);
        assert_eq!(first.blob.bytes, bytes.len() as u64);
        assert_eq!(first.blob.mime, "application/octet-stream");
        assert_eq!(first.blob.ext, "bin");
        assert_eq!(
            first.blob.path,
            scope.assets_dir().join(format!("{expected}.bin"))
        );
        assert!(first.blob.path.is_file());

        let second = cas.put_bytes(Some(scope.profile), bytes, None).unwrap();
        assert!(second.reused, "同内容同 scope 必须复用");
        assert_eq!(second.blob, first.blob);
        let files: Vec<_> = std::fs::read_dir(scope.assets_dir())
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        assert_eq!(files.len(), 1, "盘上只有一份拷贝");
        assert!(std::fs::read_dir(scope.staging_dir())
            .map(|mut entries| entries.next().is_none())
            .unwrap_or(true));
    }

    #[test]
    fn png_bytes_are_sniffed_and_dot_extension_follows_mime() {
        let scope = Scope::new("png");
        let cas = scope.cas();
        let outcome = cas.put_bytes(Some(scope.profile), PNG, None).unwrap();
        assert_eq!(outcome.blob.mime, "image/png");
        assert_eq!(outcome.blob.ext, "png");
        assert!(outcome
            .blob
            .path
            .file_name()
            .unwrap()
            .to_string_lossy()
            .ends_with(".png"));

        let (verified, mut file) = cas.open(Some(scope.profile), &outcome.blob.sha256).unwrap();
        assert_eq!(verified, outcome.blob);
        let mut read_back = Vec::new();
        file.read_to_end(&mut read_back).unwrap();
        assert_eq!(read_back, PNG);
    }

    #[test]
    fn streaming_reader_handles_chunked_input_and_reader_errors_leave_no_residue() {
        struct Chunked<'a> {
            bytes: &'a [u8],
            step: usize,
        }
        impl Read for Chunked<'_> {
            fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
                if self.bytes.is_empty() {
                    return Ok(0);
                }
                let take = self.step.min(buf.len()).min(self.bytes.len());
                buf[..take].copy_from_slice(&self.bytes[..take]);
                self.bytes = &self.bytes[take..];
                Ok(take)
            }
        }

        let scope = Scope::new("stream");
        let cas = scope.cas();
        let data: Vec<u8> = (0..200_000u32).map(|i| (i % 251) as u8).collect();
        let outcome = cas
            .put_reader(
                Some(scope.profile),
                Chunked {
                    bytes: &data,
                    step: 7,
                },
                None,
            )
            .unwrap();
        assert_eq!(outcome.blob.bytes, data.len() as u64);
        assert_eq!(outcome.blob.sha256, sha256_hex(&data));
        let (_, mut file) = cas.open(Some(scope.profile), &outcome.blob.sha256).unwrap();
        let mut read_back = Vec::new();
        file.read_to_end(&mut read_back).unwrap();
        assert_eq!(read_back, data);

        struct Failing;
        impl Read for Failing {
            fn read(&mut self, _buf: &mut [u8]) -> std::io::Result<usize> {
                Err(std::io::Error::new(std::io::ErrorKind::BrokenPipe, "boom"))
            }
        }
        let err = cas
            .put_reader(Some(scope.profile), Failing, None)
            .unwrap_err();
        assert!(matches!(err, CasError::Read(_)));
        let leftovers: Vec<_> = std::fs::read_dir(scope.staging_dir())
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        assert!(leftovers.is_empty(), "失败后暂存必须清掉：{leftovers:?}");
    }

    #[test]
    fn hash_mismatch_is_rejected_without_storing_anything() {
        let scope = Scope::new("mismatch");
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
        assert!(!scope.assets_dir().exists(), "不匹配不得落盘");
        assert!(std::fs::read_dir(scope.staging_dir())
            .map(|mut entries| entries.next().is_none())
            .unwrap_or(true));

        let err = cas
            .put_bytes(Some(scope.profile), b"payload", Some("not-a-sha"))
            .unwrap_err();
        assert!(matches!(err, CasError::InvalidSha256(_)));
        assert!(!scope.assets_dir().exists());
    }

    #[test]
    fn oversized_blob_is_rejected_at_the_limit() {
        let scope = Scope::new("too-large");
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
        assert!(!scope.assets_dir().exists());
        let ok = cas
            .put_bytes(Some(scope.profile), b"12345678", None)
            .unwrap();
        assert_eq!(ok.blob.bytes, 8);
    }

    #[test]
    fn corrupt_blob_is_detected_and_replaced_by_the_next_put() {
        let scope = Scope::new("corrupt");
        let cas = scope.cas();
        let bytes = b"real payload bytes";
        let outcome = cas.put_bytes(Some(scope.profile), bytes, None).unwrap();
        let path = outcome.blob.path.clone();

        // 等长污染：verify / open 都必须复算并报损坏。
        let mut corrupted = bytes.to_vec();
        corrupted[0] ^= 0xFF;
        std::fs::write(&path, &corrupted).unwrap();
        let err = cas
            .verify(Some(scope.profile), &outcome.blob.sha256)
            .unwrap_err();
        assert!(matches!(err, CasError::Corrupt { .. }), "{err:?}");
        assert!(matches!(
            cas.open(Some(scope.profile), &outcome.blob.sha256)
                .unwrap_err(),
            CasError::Corrupt { .. }
        ));

        // 再写一次同样内容：识别损坏副本并替换，重新校验通过。
        let repaired = cas.put_bytes(Some(scope.profile), bytes, None).unwrap();
        assert!(!repaired.reused);
        assert_eq!(std::fs::read(&path).unwrap(), bytes);
        assert_eq!(
            cas.verify(Some(scope.profile), &outcome.blob.sha256)
                .unwrap(),
            outcome.blob
        );
    }

    #[test]
    fn concurrent_puts_of_same_content_converge_to_one_path() {
        let scope = Scope::new("concurrent");
        let cas = Arc::new(scope.cas());
        let data = Arc::new(vec![0xABu8; 32 * 1024]);
        let expected = sha256_hex(&data);
        let threads = 8;
        let barrier = Arc::new(Barrier::new(threads));
        let mut handles = Vec::new();
        for _ in 0..threads {
            let cas = Arc::clone(&cas);
            let data = Arc::clone(&data);
            let barrier = Arc::clone(&barrier);
            let profile = scope.profile;
            let expected = expected.clone();
            handles.push(thread::spawn(move || {
                barrier.wait();
                cas.put_bytes(Some(profile), &data, Some(&expected))
                    .unwrap()
            }));
        }
        let outcomes: Vec<PutOutcome> = handles
            .into_iter()
            .map(|handle| handle.join().unwrap())
            .collect();
        let paths: HashSet<PathBuf> = outcomes.iter().map(|o| o.blob.path.clone()).collect();
        assert_eq!(paths.len(), 1, "并发写同一内容只能有一条路径");
        assert!(outcomes.iter().any(|o| !o.reused), "至少一个写入者落盘");
        let files: Vec<_> = std::fs::read_dir(scope.assets_dir())
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        assert_eq!(files.len(), 1, "盘上只有一份：{files:?}");
        let leftovers: Vec<_> = std::fs::read_dir(scope.staging_dir())
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        assert!(leftovers.is_empty(), "暂存全部清掉：{leftovers:?}");
        assert_eq!(
            cas.verify(Some(scope.profile), &expected).unwrap().path,
            outcomes[0].blob.path
        );
    }

    #[test]
    fn quota_is_checked_per_scope_and_reuse_does_not_add_usage() {
        let scope = Scope::new("quota");
        let other = Scope::new("quota-other");
        let cas = scope.cas_with(CasLimits {
            max_blob_bytes: 1024,
            profile_quota_bytes: 12,
        });
        let cas_other = other.cas_with(CasLimits {
            max_blob_bytes: 1024,
            profile_quota_bytes: 12,
        });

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
                assert_eq!(used, 6);
                assert_eq!(added, 7);
                assert_eq!(limit, 12);
            }
            other => panic!("应报配额超限，收到 {other:?}"),
        }

        // 复用已有内容不占新增配额。
        let reused = cas.put_bytes(Some(scope.profile), b"aaaaaa", None).unwrap();
        assert!(reused.reused);
        assert_eq!(cas.usage(Some(scope.profile)).unwrap(), 6);

        // 另一个 profile 有独立配额。
        let other_put = cas_other
            .put_bytes(Some(other.profile), b"cccccc", None)
            .unwrap();
        assert!(!other_put.reused);
        assert_eq!(cas.usage(Some(other.profile)).unwrap(), 6);
    }

    #[test]
    fn scopes_are_isolated_and_paths_are_validated() {
        let scope = Scope::new("isolation");
        let other = Scope::new("isolation-other");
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
    }

    #[test]
    fn login_scope_lives_under_underscore_login() {
        let temp = TempRoot::new();
        let cas = Cas::new(temp.clone());
        let data = b"login-challenge-image";
        let sha = sha256_hex(data);
        let outcome = cas.put_bytes(None, data, None).unwrap();
        assert_eq!(
            outcome.blob.path,
            temp.root()
                .join("assets")
                .join(LOGIN_SCOPE)
                .join(format!("{sha}.bin"))
        );
        let verified = cas.verify(None, &sha).unwrap();
        assert_eq!(verified, outcome.blob);
        let _ = std::fs::remove_file(&outcome.blob.path);
    }

    #[test]
    fn mime_sniffing_covers_images_audio_and_fallback() {
        let cases: [(&[u8], &str, &str); 12] = [
            (PNG, "image/png", "png"),
            (&[0xFF, 0xD8, 0xFF, 0xE0], "image/jpeg", "jpg"),
            (b"GIF89a\x01\x00", "image/gif", "gif"),
            (b"RIFF\x00\x00\x00\x00WEBP", "image/webp", "webp"),
            (b"%PDF-1.7", "application/pdf", "pdf"),
            (b"ID3\x04\x00\x00\x00", "audio/mpeg", "mp3"),
            (&[0xFF, 0xFB, 0x90, 0x64], "audio/mpeg", "mp3"),
            (b"\x00\x00\x00\x18ftypM4A \x00", "audio/mp4", "m4a"),
            (&[0xFF, 0xF1, 0x50, 0x80], "audio/aac", "aac"),
            (b"RIFF\x24\x00\x00\x00WAVEfmt ", "audio/wav", "wav"),
            (b"OggS\x00\x02", "audio/ogg", "ogg"),
            (b"fLaC\x00\x00\x00\x22", "audio/flac", "flac"),
        ];
        let scope = Scope::new("sniff");
        let cas = scope.cas();
        for (bytes, mime, ext) in cases {
            let outcome = cas.put_bytes(Some(scope.profile), bytes, None).unwrap();
            assert_eq!(outcome.blob.mime, mime, "{bytes:?}");
            assert_eq!(outcome.blob.ext, ext, "{bytes:?}");
        }
        let unknown = cas
            .put_bytes(Some(scope.profile), &[0x00, 0x01, 0x02, 0x03], None)
            .unwrap();
        assert_eq!(unknown.blob.mime, "application/octet-stream");
        assert_eq!(unknown.blob.ext, "bin");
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
    fn read_after_put_from_cursor_matches_bytes_exactly() {
        let scope = Scope::new("cursor");
        let cas = scope.cas();
        let bytes: Vec<u8> = (0u8..=255).cycle().take(70_000).collect();
        let outcome = cas
            .put_reader(Some(scope.profile), Cursor::new(bytes.clone()), None)
            .unwrap();
        let (blob, mut file) = cas.open(Some(scope.profile), &outcome.blob.sha256).unwrap();
        assert_eq!(blob.bytes, bytes.len() as u64);
        let mut back = Vec::new();
        file.read_to_end(&mut back).unwrap();
        assert_eq!(back, bytes);
    }
}
