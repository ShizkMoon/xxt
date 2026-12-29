//! 主密钥与 AEAD 加密（设计 §5.5、§5.7、§5.9）。
//!
//! `Locations.master_key_file()` 指向 `master.key`：首次使用生成 32 字节随机主密钥，原子发布
//! （同目录临时文件 0600 + 不可覆盖的 hard link）后限制权限；已有则只读加载，长度不对或权限
//! 过宽显式报错，不自动改写。主密钥是 `profile.cookie_blob_enc` 与 challenge `context_enc`
//! 的唯一保护层，备份时与 `xxt.db` 分开保管。
//!
//! 密文格式：`[version: u8 = 1][nonce: 12][ciphertext || tag]`，AAD 为 `version || context`。
//! 每次加密用 96 位随机 nonce；调用方用 `context` 把密文绑定到具体行（例如 challenge id 与
//! purpose），换行或换用途后解密失败。错误消息只带路径 / 长度 / 状态，不带明文、密钥或密文。

use std::fmt;
use std::fs::OpenOptions;
use std::io::Write as _;
use std::path::{Path, PathBuf};

use aes_gcm::aead::{Aead as _, KeyInit as _, Payload};
use aes_gcm::{Aes256Gcm, Nonce};

use crate::kernel::config::Locations;

/// 主密钥文件固定 32 字节。
pub const MASTER_KEY_BYTES: usize = 32;
/// 密文格式版本号。
pub const CIPHERTEXT_VERSION: u8 = 1;
/// AES-256-GCM 的 96 位 nonce 长度。
pub const NONCE_BYTES: usize = 12;
/// AES-256-GCM 认证标签长度。
pub const TAG_BYTES: usize = 16;

/// 主密钥 / 加密失败归类。`message` 不含密钥、明文或密文。
#[derive(Debug, thiserror::Error)]
pub enum SecretsError {
    #[error("主密钥文件读写失败（{path}）：{source}")]
    Io {
        path: String,
        #[source]
        source: std::io::Error,
    },
    #[error("主密钥文件不是普通文件：{path}")]
    NotRegularFile { path: String },
    #[error("主密钥文件权限过宽（需要 0600，实际 {mode:o}）：{path}")]
    InsecurePermissions { path: String, mode: u32 },
    #[error("主密钥长度必须为 {MASTER_KEY_BYTES} 字节，实际 {found} 字节：{path}")]
    InvalidKeyLength { path: String, found: usize },
    #[error("密文为空或过短（至少需要 {min} 字节）")]
    CiphertextTruncated { min: usize },
    #[error("密文版本 {version} 不受支持（当前支持 {CIPHERTEXT_VERSION}）")]
    UnsupportedVersion { version: u8 },
    #[error("密文解密失败：密钥、绑定上下文或密文不匹配")]
    DecryptFailed,
    #[error("密文加密失败")]
    EncryptFailed,
}

impl From<SecretsError> for crate::kernel::error::KernelError {
    fn from(err: SecretsError) -> Self {
        crate::kernel::error::KernelError::internal(format!("主密钥 / 加密失败：{err}"))
    }
}

/// 已加载的 32 字节主密钥。不实现 `Display`，`Debug` 一律脱敏。
#[derive(Clone)]
pub struct MasterKey {
    bytes: [u8; MASTER_KEY_BYTES],
}

impl fmt::Debug for MasterKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("MasterKey(<redacted>)")
    }
}

impl MasterKey {
    /// 从 `path` 加载；文件不存在时生成新主密钥并原子发布。已有文件损坏或权限过宽时报错，
    /// 不覆盖原文件。
    pub fn load_or_create(path: impl AsRef<Path>) -> Result<Self, SecretsError> {
        let path = path.as_ref();
        match load_key_file(path) {
            Ok(bytes) => Ok(Self { bytes }),
            Err(SecretsError::Io { source, .. })
                if source.kind() == std::io::ErrorKind::NotFound =>
            {
                create_key_file(path)?;
                let bytes = load_key_file(path)?;
                Ok(Self { bytes })
            }
            Err(err) => Err(err),
        }
    }

    /// 只加载已存在的主密钥；不存在时报 `Io`（`NotFound`）。
    pub fn load(path: impl AsRef<Path>) -> Result<Self, SecretsError> {
        Ok(Self {
            bytes: load_key_file(path.as_ref())?,
        })
    }

    /// 从 `Locations` 指向的 `master.key` 加载或首次生成。
    pub fn from_locations(locations: &Locations) -> Result<Self, SecretsError> {
        Self::load_or_create(locations.master_key_file())
    }
}

/// 持有一份主密钥的 AEAD 服务。按需 `Clone`（克隆的是同一份密钥副本），`Debug` 脱敏。
#[derive(Clone)]
pub struct Secrets {
    key: MasterKey,
}

impl fmt::Debug for Secrets {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Secrets(<redacted>)")
    }
}

impl Secrets {
    /// 从 `master.key` 加载或首次生成。
    pub fn load_or_create(path: impl AsRef<Path>) -> Result<Self, SecretsError> {
        Ok(Self {
            key: MasterKey::load_or_create(path)?,
        })
    }

    /// 从 `Locations` 指向的 `master.key` 加载或首次生成。
    pub fn from_locations(locations: &Locations) -> Result<Self, SecretsError> {
        Ok(Self {
            key: MasterKey::from_locations(locations)?,
        })
    }

    /// 加密 `plaintext`，AAD 绑定 `context`；返回 `[version][nonce][ciphertext || tag]`。
    pub fn encrypt(&self, plaintext: &[u8], context: &[u8]) -> Result<Vec<u8>, SecretsError> {
        use rand::RngCore as _;

        let cipher =
            Aes256Gcm::new_from_slice(&self.key.bytes).map_err(|_| SecretsError::EncryptFailed)?;
        let mut nonce_bytes = [0u8; NONCE_BYTES];
        rand::rng().fill_bytes(&mut nonce_bytes);
        let nonce = Nonce::from_slice(&nonce_bytes);
        let aad = aad(CIPHERTEXT_VERSION, context);
        let ciphertext = cipher
            .encrypt(
                nonce,
                Payload {
                    msg: plaintext,
                    aad: &aad,
                },
            )
            .map_err(|_| SecretsError::EncryptFailed)?;
        let mut out = Vec::with_capacity(1 + NONCE_BYTES + ciphertext.len());
        out.push(CIPHERTEXT_VERSION);
        out.extend_from_slice(&nonce_bytes);
        out.extend_from_slice(&ciphertext);
        Ok(out)
    }

    /// 解密 `ciphertext`；`context` 必须与加密时一致。失败不区分密钥错、上下文错或密文被改。
    pub fn decrypt(&self, ciphertext: &[u8], context: &[u8]) -> Result<Vec<u8>, SecretsError> {
        let min = 1 + NONCE_BYTES + TAG_BYTES;
        if ciphertext.len() < min {
            return Err(SecretsError::CiphertextTruncated { min });
        }
        let version = ciphertext[0];
        if version != CIPHERTEXT_VERSION {
            return Err(SecretsError::UnsupportedVersion { version });
        }
        let nonce = Nonce::from_slice(&ciphertext[1..1 + NONCE_BYTES]);
        let body = &ciphertext[1 + NONCE_BYTES..];
        let cipher =
            Aes256Gcm::new_from_slice(&self.key.bytes).map_err(|_| SecretsError::DecryptFailed)?;
        let aad = aad(version, context);
        cipher
            .decrypt(
                nonce,
                Payload {
                    msg: body,
                    aad: &aad,
                },
            )
            .map_err(|_| SecretsError::DecryptFailed)
    }
}

fn aad(version: u8, context: &[u8]) -> Vec<u8> {
    let mut aad = Vec::with_capacity(1 + context.len());
    aad.push(version);
    aad.extend_from_slice(context);
    aad
}

fn load_key_file(path: &Path) -> Result<[u8; MASTER_KEY_BYTES], SecretsError> {
    let metadata = match std::fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(source) => {
            return Err(SecretsError::Io {
                path: path.display().to_string(),
                source,
            });
        }
    };
    if !metadata.file_type().is_file() {
        return Err(SecretsError::NotRegularFile {
            path: path.display().to_string(),
        });
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let mode = metadata.permissions().mode() & 0o777;
        if mode & 0o077 != 0 {
            return Err(SecretsError::InsecurePermissions {
                path: path.display().to_string(),
                mode,
            });
        }
    }
    #[cfg(not(unix))]
    let _ = &metadata;
    let bytes = std::fs::read(path).map_err(|source| SecretsError::Io {
        path: path.display().to_string(),
        source,
    })?;
    if bytes.len() != MASTER_KEY_BYTES {
        return Err(SecretsError::InvalidKeyLength {
            path: path.display().to_string(),
            found: bytes.len(),
        });
    }
    let mut key = [0u8; MASTER_KEY_BYTES];
    key.copy_from_slice(&bytes);
    Ok(key)
}

fn create_key_file(path: &Path) -> Result<(), SecretsError> {
    use rand::RngCore as _;

    let parent = path.parent().filter(|p| !p.as_os_str().is_empty());
    if let Some(parent) = parent {
        std::fs::create_dir_all(parent).map_err(|source| SecretsError::Io {
            path: parent.display().to_string(),
            source,
        })?;
    }
    let mut key = [0u8; MASTER_KEY_BYTES];
    rand::rng().fill_bytes(&mut key);
    let tmp = temp_sibling(path);
    let write_result = (|| -> Result<(), SecretsError> {
        let mut options = OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt as _;
            options.mode(0o600);
        }
        let mut file = options.open(&tmp).map_err(|source| SecretsError::Io {
            path: tmp.display().to_string(),
            source,
        })?;
        file.write_all(&key).map_err(|source| SecretsError::Io {
            path: tmp.display().to_string(),
            source,
        })?;
        file.sync_all().map_err(|source| SecretsError::Io {
            path: tmp.display().to_string(),
            source,
        })?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o600)).map_err(
                |source| SecretsError::Io {
                    path: tmp.display().to_string(),
                    source,
                },
            )?;
        }
        // hard link 原子且不覆盖：并发首启时只有一个发布成功，其余走 AlreadyExists 读回它。
        match std::fs::hard_link(&tmp, path) {
            Ok(()) => Ok(()),
            Err(source) if source.kind() == std::io::ErrorKind::AlreadyExists => Ok(()),
            Err(source) => Err(SecretsError::Io {
                path: path.display().to_string(),
                source,
            }),
        }
    })();
    let _ = std::fs::remove_file(&tmp);
    write_result
}

fn temp_sibling(path: &Path) -> PathBuf {
    let name = path
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| "master.key".to_string());
    let suffix = crate::kernel::random_hex(8);
    path.with_file_name(format!(".{name}.tmp-{suffix}"))
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU32, Ordering};

    use super::*;

    static NEXT: AtomicU32 = AtomicU32::new(0);

    struct Scratch(PathBuf);

    impl Scratch {
        fn new(tag: &str) -> Self {
            let dir = std::env::temp_dir().join(format!(
                "xxt-kernel-secrets-test-{}-{}-{}",
                std::process::id(),
                tag,
                NEXT.fetch_add(1, Ordering::SeqCst)
            ));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }

        fn key_path(&self) -> PathBuf {
            self.0.join("master.key")
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn roundtrip_binds_context_and_uses_fresh_nonces() {
        let scratch = Scratch::new("roundtrip");
        let secrets = Secrets::load_or_create(scratch.key_path()).unwrap();
        let plaintext = b"cookie=secret-value; uid=42";
        let first = secrets.encrypt(plaintext, b"challenge:1").unwrap();
        let second = secrets.encrypt(plaintext, b"challenge:1").unwrap();
        assert_ne!(first, second, "同一明文两次加密必须用不同 nonce");
        assert_eq!(first[0], CIPHERTEXT_VERSION);
        assert_eq!(secrets.decrypt(&first, b"challenge:1").unwrap(), plaintext);
        assert_eq!(secrets.decrypt(&second, b"challenge:1").unwrap(), plaintext);
        assert!(matches!(
            secrets.decrypt(&first, b"challenge:2"),
            Err(SecretsError::DecryptFailed)
        ));
    }

    #[test]
    fn tampering_version_or_ciphertext_is_rejected() {
        let scratch = Scratch::new("tamper");
        let secrets = Secrets::load_or_create(scratch.key_path()).unwrap();
        let sealed = secrets.encrypt(b"login-context", b"aad").unwrap();

        let mut wrong_tag = sealed.clone();
        let last = wrong_tag.len() - 1;
        wrong_tag[last] ^= 0x01;
        assert!(matches!(
            secrets.decrypt(&wrong_tag, b"aad"),
            Err(SecretsError::DecryptFailed)
        ));

        let mut wrong_nonce = sealed.clone();
        wrong_nonce[1] ^= 0x80;
        assert!(matches!(
            secrets.decrypt(&wrong_nonce, b"aad"),
            Err(SecretsError::DecryptFailed)
        ));

        let mut wrong_version = sealed.clone();
        wrong_version[0] = 2;
        assert!(matches!(
            secrets.decrypt(&wrong_version, b"aad"),
            Err(SecretsError::UnsupportedVersion { version: 2 })
        ));

        assert!(matches!(
            secrets.decrypt(&sealed[..5], b"aad"),
            Err(SecretsError::CiphertextTruncated { .. })
        ));
    }

    #[test]
    fn key_file_is_created_once_with_restricted_mode() {
        let scratch = Scratch::new("idempotent");
        let path = scratch.key_path();
        let first = Secrets::load_or_create(&path).unwrap();
        let bytes = std::fs::read(&path).unwrap();
        assert_eq!(bytes.len(), MASTER_KEY_BYTES);

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }

        let second = Secrets::load_or_create(&path).unwrap();
        let sealed = first.encrypt(b"same-key", b"ctx").unwrap();
        assert_eq!(second.decrypt(&sealed, b"ctx").unwrap(), b"same-key");
        assert_eq!(
            std::fs::read(&path).unwrap(),
            bytes,
            "重复加载不得改写密钥文件"
        );
    }

    #[test]
    fn corrupt_length_and_wide_permissions_are_explicit_errors() {
        let scratch = Scratch::new("corrupt");
        let path = scratch.key_path();
        std::fs::write(&path, b"too-short").unwrap();
        let err = Secrets::load_or_create(&path).unwrap_err();
        assert!(matches!(
            err,
            SecretsError::InvalidKeyLength { found: 9, .. }
        ));
        assert!(!err.to_string().contains("too-short"));

        std::fs::write(&path, [7u8; MASTER_KEY_BYTES]).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
            let err = Secrets::load_or_create(&path).unwrap_err();
            assert!(matches!(
                err,
                SecretsError::InsecurePermissions { mode: 0o644, .. }
            ));
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
        }
        let loaded = Secrets::load_or_create(&path).unwrap();
        assert!(format!("{loaded:?}").contains("redacted"));
    }

    #[test]
    fn debug_and_errors_never_reveal_key_or_plaintext() {
        let scratch = Scratch::new("redact");
        let secrets = Secrets::load_or_create(scratch.key_path()).unwrap();
        let key_hex: String = std::fs::read(scratch.key_path())
            .unwrap()
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect();
        let debug = format!("{secrets:?}");
        assert!(!debug.contains(&key_hex));
        assert!(debug.contains("redacted"));

        let master = MasterKey::load(scratch.key_path()).unwrap();
        let master_debug = format!("{master:?}");
        assert!(!master_debug.contains(&key_hex));
        assert!(master_debug.contains("redacted"));

        let sealed = secrets.encrypt(b"TOP-SECRET-PLAINTEXT", b"ctx").unwrap();
        let err = secrets.decrypt(&sealed, b"other").unwrap_err();
        let message = err.to_string();
        assert!(!message.contains("TOP-SECRET-PLAINTEXT"));
        assert!(!message.contains(&key_hex));
    }

    #[test]
    fn locations_resolves_master_key_file() {
        let scratch = Scratch::new("locations");
        let locations = Locations {
            data_dir: scratch.0.clone(),
            config_file: scratch.0.join("config.toml"),
            config: crate::kernel::config::Config::default(),
        };
        let secrets = Secrets::from_locations(&locations).unwrap();
        assert!(locations.master_key_file().is_file());
        let sealed = secrets.encrypt(b"x", b"y").unwrap();
        assert_eq!(secrets.decrypt(&sealed, b"y").unwrap(), b"x");
    }
}
