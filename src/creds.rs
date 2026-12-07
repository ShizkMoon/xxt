//! 主密钥与 cookie 加解密（D4）。
//!
//! 32B 主密钥优先存 OS keyring；keyring 不可用（无 dbus 的 Linux、被策略禁用的 Windows
//! 凭据管理器）时降级到 0600 密钥文件，并由 doctor 打警告。cookie jar 用 AES-256-GCM
//! 加密后入 `profiles.cookie_blob_enc`：家目录会被云同步与备份带走，明文
//! `session_cookies.json`（旧读侧 `client.py:462-468`）等于随取随用的会话劫持材料。

use std::path::PathBuf;

use aes_gcm::aead::{Aead, AeadCore, Key, KeyInit, OsRng};
use aes_gcm::{Aes256Gcm, Nonce};
use anyhow::{bail, Context, Result};
use base64::Engine as _;
use rand::RngCore;

use crate::config::Paths;

const KEYRING_SERVICE: &str = "xxt";
const KEYRING_USER: &str = "master-key";
pub const KEY_LEN: usize = 32;
const NONCE_LEN: usize = 12;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum KeySource {
    Keyring,
    /// 降级：密钥文件路径。
    File(PathBuf),
}

#[derive(Debug, Clone)]
pub struct MasterKey {
    key: [u8; KEY_LEN],
    source: KeySource,
    warning: Option<String>,
}

impl MasterKey {
    pub fn load_or_create(paths: &Paths) -> Result<Self> {
        match keyring_slot() {
            Ok(entry) => match entry.get_password() {
                Ok(text) => Ok(Self {
                    key: decode_key(&text)?,
                    source: KeySource::Keyring,
                    warning: None,
                }),
                Err(keyring::Error::NoEntry) => {
                    let key = random_key();
                    entry
                        .set_password(&encode_key(&key))
                        .context("写入 keyring 主密钥失败")?;
                    Ok(Self {
                        key,
                        source: KeySource::Keyring,
                        warning: None,
                    })
                }
                Err(err) => Ok(Self::from_file(paths, Some(keyring_warning(&err, paths)))),
            },
            Err(err) => Ok(Self::from_file(paths, Some(keyring_warning(&err, paths)))),
        }
    }

    pub fn source(&self) -> &KeySource {
        &self.source
    }

    /// 降级时的警告文本，doctor 原样输出；正常路径为 None。
    pub fn warning(&self) -> Option<&str> {
        self.warning.as_deref()
    }

    /// 返回 `12B nonce || 密文`。
    pub fn encrypt(&self, plaintext: &[u8]) -> Result<Vec<u8>> {
        let cipher = Aes256Gcm::new(&Key::<Aes256Gcm>::from(self.key));
        let nonce_bytes = Aes256Gcm::generate_nonce(&mut OsRng);
        let ciphertext = cipher
            .encrypt(&nonce_bytes, plaintext)
            .map_err(|_| anyhow::anyhow!("cookie 加密失败"))?;
        let mut blob = Vec::with_capacity(NONCE_LEN + ciphertext.len());
        blob.extend_from_slice(nonce_bytes.as_slice());
        blob.extend_from_slice(&ciphertext);
        Ok(blob)
    }

    pub fn decrypt(&self, blob: &[u8]) -> Result<Vec<u8>> {
        if blob.len() <= NONCE_LEN {
            bail!("cookie 密文长度非法（{} 字节）", blob.len());
        }
        let (nonce, ciphertext) = blob.split_at(NONCE_LEN);
        let nonce = Nonce::from_slice(nonce);
        let cipher = Aes256Gcm::new(&Key::<Aes256Gcm>::from(self.key));
        cipher
            .decrypt(nonce, ciphertext)
            .map_err(|_| anyhow::anyhow!("cookie 解密失败：主密钥与密文不匹配"))
    }

    fn from_file(paths: &Paths, warning: Option<String>) -> Self {
        let path = paths.key_file();
        match std::fs::read_to_string(&path) {
            Ok(text) => match decode_key(&text) {
                Ok(key) => Self {
                    key,
                    source: KeySource::File(path),
                    warning,
                },
                // 内容坏了不覆盖原文件：覆盖会让既有密文永久无法解密，宁可本次降级。
                Err(err) => Self::ephemeral(
                    path,
                    merge_warning(
                        warning,
                        format!("主密钥文件内容无法解析（{err}）：本次运行的 cookie 加密不可持久，原文件未改动"),
                    ),
                ),
            },
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                let key = random_key();
                if let Err(err) = write_key_file(&path, &key) {
                    // 写不进去就没有可用的长期密钥；本次会话仍可用随机密钥（重启即失效），
                    // 让 doctor 的 cookie_encryption 项把这条事实报出来。
                    return Self::ephemeral(
                        path,
                        merge_warning(
                            warning,
                            format!("主密钥文件写入失败（{err}）：本次运行的 cookie 加密不可持久"),
                        ),
                    );
                }
                Self {
                    key,
                    source: KeySource::File(path),
                    warning,
                }
            }
            // 路径在、内容读不出（权限/占用）：不覆盖原文件，降级为临时密钥，事实交给 doctor。
            Err(err) => Self::ephemeral(
                path,
                merge_warning(
                    warning,
                    format!("主密钥文件不可读（{err}）：本次运行的 cookie 加密不可持久，原文件未改动"),
                ),
            ),
        }
    }

    /// 只活在本次运行的密钥：能加密落库，重启后无法再解。warning 把这条事实带到 doctor。
    fn ephemeral(path: std::path::PathBuf, warning: Option<String>) -> Self {
        Self {
            key: random_key(),
            source: KeySource::File(path),
            warning,
        }
    }
}

fn keyring_slot() -> Result<keyring::Entry, keyring::Error> {
    keyring::Entry::new(KEYRING_SERVICE, KEYRING_USER)
}

fn keyring_warning(err: &keyring::Error, paths: &Paths) -> String {
    format!(
        "keyring 不可用（{err}），主密钥降级为 0600 文件 {}",
        paths.key_file().display()
    )
}

/// keyring 的降级事实与新产生的文件级事实合并成一条 warning：doctor 一次全报。
fn merge_warning(existing: Option<String>, fresh: String) -> Option<String> {
    Some(match existing {
        Some(prev) => format!("{prev}；{fresh}"),
        None => fresh,
    })
}

fn random_key() -> [u8; KEY_LEN] {
    let mut key = [0u8; KEY_LEN];
    rand::rng().fill_bytes(&mut key);
    key
}

fn encode_key(key: &[u8; KEY_LEN]) -> String {
    base64::engine::general_purpose::STANDARD.encode(key)
}

fn decode_key(text: &str) -> Result<[u8; KEY_LEN]> {
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(text.trim())
        .context("主密钥不是合法 base64")?;
    if bytes.len() != KEY_LEN {
        bail!("主密钥长度应为 {KEY_LEN} 字节，实际 {}", bytes.len());
    }
    let mut key = [0u8; KEY_LEN];
    key.copy_from_slice(&bytes);
    Ok(key)
}

fn write_key_file(path: &std::path::Path, key: &[u8; KEY_LEN]) -> Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("创建密钥目录失败：{}", parent.display()))?;
    }
    std::fs::write(path, encode_key(key))
        .with_context(|| format!("写入主密钥文件失败：{}", path.display()))?;
    restrict_permissions(path)?;
    Ok(())
}

/// 0600 口径：Unix 直接改 mode；Windows 没有 mode 位，靠用户配置目录的 ACL（只有本用户
/// 与本机管理员可读）。这里用 `icacls` 把继承权限改成仅当前用户，失败不影响可用性。
#[cfg(unix)]
fn restrict_permissions(path: &std::path::Path) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let mut perms = std::fs::metadata(path)?.permissions();
    perms.set_mode(0o600);
    std::fs::set_permissions(path, perms)?;
    Ok(())
}

#[cfg(windows)]
fn restrict_permissions(path: &std::path::Path) -> Result<()> {
    use std::process::Command;
    let user = std::env::var("USERNAME").context("环境变量 USERNAME 缺失，无法收紧密钥文件 ACL")?;
    let status = Command::new("icacls")
        .arg(path)
        .arg("/inheritance:r")
        .arg("/grant:r")
        .arg(format!("{user}:F"))
        .status()
        .context("调用 icacls 失败")?;
    if !status.success() {
        bail!("icacls 收紧密钥文件 ACL 失败：{status}");
    }
    Ok(())
}
