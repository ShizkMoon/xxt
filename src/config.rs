//! 配置目录解析。
//!
//! 目录是唯一可注入的「机器状态」入口：测试靠 `XXT_HOME` 指到临时目录，
//! 其余代码只认 `Paths`，不直接读环境变量，也就不可能出现「测试写到真家目录」。
//! 旧实现把配置放在 site-packages 里（`cli.py:236-262` 的 root），升级即丢；
//! 新实现放用户配置目录。

use std::path::{Path, PathBuf};

use anyhow::{Context, Result};

/// 覆盖配置根目录的环境变量。测试与 `--replay` 演示用它隔离。
pub const HOME_ENV: &str = "XXT_HOME";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Paths {
    root: PathBuf,
}

impl Paths {
    /// `XXT_HOME` 优先；否则 `%APPDATA%\xxt`（Linux/macOS 走 `~/.xxt`，M4 起装 TUI 时再接 XDG）。
    pub fn resolve() -> Result<Self> {
        if let Some(dir) = std::env::var_os(HOME_ENV) {
            return Ok(Self {
                root: PathBuf::from(dir),
            });
        }
        if let Some(appdata) = std::env::var_os("APPDATA") {
            return Ok(Self {
                root: PathBuf::from(appdata).join("xxt"),
            });
        }
        let home = std::env::var_os("HOME")
            .context("环境变量 APPDATA 与 HOME 都缺失，请用 XXT_HOME 指定配置目录")?;
        Ok(Self {
            root: PathBuf::from(home).join(".xxt"),
        })
    }

    pub fn at(root: impl Into<PathBuf>) -> Self {
        Self { root: root.into() }
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    /// 默认账号配置文件。密码不落盘（D4），这里只有默认手机号这类非敏感设置。
    pub fn config_file(&self) -> PathBuf {
        self.root.join("config.json")
    }

    pub fn db_file(&self) -> PathBuf {
        self.root.join("xxt.db")
    }

    /// keyring 不可用时的降级主密钥文件（0600，D4）。
    pub fn key_file(&self) -> PathBuf {
        self.root.join("master.key")
    }

    pub fn ensure_root(&self) -> Result<()> {
        std::fs::create_dir_all(&self.root)
            .with_context(|| format!("创建配置目录失败：{}", self.root.display()))
    }

    /// 读默认账号。文件不存在、字段缺失都返回 None；只有 JSON 本身坏了才算错误。
    pub fn default_phone(&self) -> Result<Option<String>> {
        let path = self.config_file();
        let text = match std::fs::read_to_string(&path) {
            Ok(text) => text,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(err) => {
                return Err(err).with_context(|| format!("读配置文件失败：{}", path.display()))
            }
        };
        let config: Config = serde_json::from_str(&text)
            .with_context(|| format!("配置文件不是合法 JSON：{}", path.display()))?;
        Ok(config.default_phone)
    }

    /// 登录成功后记下默认账号。密码永不写这里（D4）。
    pub fn set_default_phone(&self, phone: &str) -> Result<()> {
        self.ensure_root()?;
        let config = Config {
            default_phone: Some(phone.to_owned()),
        };
        let text = serde_json::to_string_pretty(&config).context("序列化配置失败")?;
        std::fs::write(self.config_file(), text)
            .with_context(|| format!("写配置文件失败：{}", self.config_file().display()))
    }
}

/// `config.json`。目前只有默认手机号，字段名与旧版保持一致不是目标（旧版存了密码）。
#[derive(Debug, Default, serde::Deserialize, serde::Serialize)]
struct Config {
    default_phone: Option<String>,
}
