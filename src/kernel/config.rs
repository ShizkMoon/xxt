//! v2 内核配置：`config.toml` 加载、校验、默认值与数据目录 / 配置文件路径解析（设计 §5.5、§5.8）。
//!
//! 配置是 profile 无关的（`server` / `limits` / `solver` / `notify` / `study` / `agent`）。
//!
//! 规则：
//! - 未知字段与越界值在加载时显式报错（`#[serde(deny_unknown_fields)]` + [`Config::validate`]），
//!   不静默忽略；错误信息带字段路径，但不回显密钥材料。
//! - 密钥只以引用出现（`secret_file` / `secret_env`），加载时不读密钥内容；用时经
//!   [`SecretRef::load`] 读原始字节，[`Secret`] 的 `Debug` / `Display` 一律脱敏。
//! - 配置文件路径：显式 `--config` 优先，否则 `<data_dir>/config.toml`；默认路径缺文件时用
//!   默认配置，显式路径缺文件时报错。
//! - 数据目录：`--data-dir` > `XXT_HOME` > `[server].data_dir` > 平台默认（Windows
//!   `%LOCALAPPDATA%\xxt`，Unix `$XDG_DATA_HOME/xxt` 或 `~/.local/share/xxt`）。

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::fmt;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use url::{Host, Url};
use xxt_core::contract::v2::EventType;

use crate::kernel::error::{ErrorCode, KernelError, NextStep};

/// 为配置结构生成与设计默认值一致的 `Default` 实现。
macro_rules! default_impl {
    ($ty:ty { $($field:ident: $value:expr),* $(,)? }) => {
        impl Default for $ty {
            fn default() -> Self {
                Self { $($field: $value),* }
            }
        }
    };
}

/// 整数字段范围检查（`u32` / `u64` 统一提升到 `u64`）。
macro_rules! check_u64 {
    ($fields:expr, $path:expr, $value:expr, $min:expr, $max:expr $(,)?) => {
        check_range(
            $fields,
            $path,
            u64::from($value),
            u64::from($min),
            u64::from($max),
        )
    };
}

/// 浮点字段范围检查。
macro_rules! check_f64 {
    ($fields:expr, $path:expr, $value:expr, $min:expr, $max:expr $(,)?) => {
        check_f64_range($fields, $path, $value, $min, $max)
    };
}

macro_rules! push_error {
    ($fields:expr, $path:expr, $message:expr) => {
        $fields.push(FieldError::new($path, $message));
    };
}

macro_rules! fail {
    ($fields:expr, $path:expr, $($arg:tt)+) => {
        push_error!($fields, $path, format!($($arg)+));
    };
}

/// 至多一个密钥引用：文件优先于环境变量，同时配置或都未配置时返回 `None`。
macro_rules! secret_ref {
    ($file:expr, $env:expr) => {
        match (&$file, &$env) {
            (Some(path), None) => Some(SecretRef::File(path.clone())),
            (None, Some(name)) => Some(SecretRef::Env(name.clone())),
            _ => None,
        }
    };
}

/// 数据目录环境变量（设计 §5.5）。
pub const HOME_ENV: &str = "XXT_HOME";

/// 配置文件名；数据目录只放 `xxt.db`、`config.toml`、`master.key`、`serve.lock`。
pub const CONFIG_FILE_NAME: &str = "config.toml";
pub const DB_FILE_NAME: &str = "xxt.db";
pub const MASTER_KEY_FILE_NAME: &str = "master.key";
pub const SERVE_LOCK_FILE_NAME: &str = "serve.lock";

/// HTTP 默认只监听回环（设计 §5.9）。
pub const DEFAULT_LISTEN: &str = "127.0.0.1:7777";

pub const DEFAULT_WORKERS: u32 = 4;
pub const MIN_WORKERS: u32 = 1;
pub const MAX_WORKERS: u32 = 64;

pub const DEFAULT_API_RATE_PER_MIN: u32 = 120;
pub const MIN_API_RATE_PER_MIN: u32 = 1;
pub const MAX_API_RATE_PER_MIN: u32 = 60_000;

/// HTTP solver 超时上限 20 s（设计 §5.2）。
pub const MAX_HTTP_SOLVER_TIMEOUT_MS: u64 = 20_000;
pub const DEFAULT_HTTP_SOLVER_TIMEOUT_MS: u64 = MAX_HTTP_SOLVER_TIMEOUT_MS;

pub const MAX_COMMAND_SOLVER_TIMEOUT_MS: u64 = 60_000;
pub const DEFAULT_COMMAND_SOLVER_TIMEOUT_MS: u64 = 20_000;
pub const DEFAULT_COMMAND_SOLVER_MAX_OUTPUT_BYTES: u64 = 1024 * 1024;
pub const MAX_COMMAND_SOLVER_OUTPUT_BYTES: u64 = 8 * 1024 * 1024;

/// Webhook 重试上限默认 8 次（设计 §5.8「最多 8 次（可配）」）。
pub const DEFAULT_WEBHOOK_MAX_ATTEMPTS: u32 = 8;
pub const MIN_WEBHOOK_MAX_ATTEMPTS: u32 = 1;
pub const MAX_WEBHOOK_MAX_ATTEMPTS: u32 = 100;

pub const DEFAULT_AGENT_PROFILE: &str = "default";
/// `agent.max_attempts` 1–10（设计 §5.3）。
pub const DEFAULT_AGENT_MAX_ATTEMPTS: u32 = 3;
pub const MIN_AGENT_MAX_ATTEMPTS: u32 = 1;
pub const MAX_AGENT_MAX_ATTEMPTS: u32 = 10;
/// `agent.claim_lease_s` 60–3600 秒（设计 §5.3）。
pub const DEFAULT_AGENT_CLAIM_LEASE_S: u64 = 600;
pub const MIN_AGENT_CLAIM_LEASE_S: u64 = 60;
pub const MAX_AGENT_CLAIM_LEASE_S: u64 = 3600;

/// `agent.transcribe.timeout_ms` 默认值与上限（单条音频转写）。
pub const DEFAULT_TRANSCRIBE_TIMEOUT_MS: u64 = 60_000;
pub const MAX_TRANSCRIBE_TIMEOUT_MS: u64 = 300_000;
/// 转写输出文本上限：默认 1 MiB，最大 8 MiB。
pub const DEFAULT_TRANSCRIBE_MAX_OUTPUT_BYTES: u64 = 1024 * 1024;
pub const MAX_TRANSCRIBE_MAX_OUTPUT_BYTES: u64 = 8 * 1024 * 1024;

/// `audio_mode = "native"` 的统一拒绝原因：当前没有任何驱动具备音频输入通道。
pub const NATIVE_AUDIO_UNAVAILABLE: &str = "audio_mode = \"native\" 当前不可用：Pi 1.10.0 只有 text/image 输入，codex 与 command 也未实现音频输入通道；请使用 audio_mode = \"transcribe\" 并配置 [agent.transcribe]";

/// `[study.video]`：视频推进与自动过验证策略。
/// 默认保守极速：真实 2901s 视频用 instant（isdrag=4）+ fast 8–16x 未获 isPassed，
/// 91s 视频 1x 通过，参考实现 2x 稳定、3/4x 会被播放器重置；默认 fast 1.6–2.0x、
/// hop 30–90s。更高倍速保留为显式实验配置，可能不被平台接受或触发风控/9010。
pub const MIN_VIDEO_SPEED: f64 = 1.0;
pub const MAX_VIDEO_SPEED: f64 = 64.0;
pub const DEFAULT_VIDEO_SPEED_MIN: f64 = 1.6;
pub const DEFAULT_VIDEO_SPEED_MAX: f64 = 2.0;
pub const MIN_VIDEO_HOP_SECS: u32 = 1;
pub const MAX_VIDEO_HOP_SECS: u32 = 90;
pub const DEFAULT_VIDEO_HOP_MIN_SECS: u32 = 30;
pub const DEFAULT_VIDEO_HOP_MAX_SECS: u32 = 90;
pub const MAX_VIDEO_JITTER_MS: u32 = 3000;
pub const DEFAULT_VIDEO_JITTER_MS: u32 = 2000;

/// 配置校验失败时的单个字段错误。`path` 是点分路径（如 `agent.max_attempts`）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FieldError {
    pub path: String,
    pub message: String,
}

impl FieldError {
    fn new(path: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            path: path.into(),
            message: message.into(),
        }
    }
}

impl fmt::Display for FieldError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: {}", self.path, self.message)
    }
}

/// 配置加载 / 校验失败。
#[derive(Debug)]
pub enum ConfigError {
    /// 显式给出的配置文件不存在。
    Missing { path: String },
    /// `write_default` 拒绝覆盖已有文件。
    Exists { path: String },
    /// 读文件失败。
    Io {
        path: String,
        source: std::io::Error,
    },
    /// TOML 语法错误或未知字段。
    Syntax {
        path: String,
        source: toml::de::Error,
    },
    /// 字段取值越界或互相矛盾；`fields` 收集本次全部字段错误。
    Invalid { fields: Vec<FieldError> },
    /// 环境变量缺失或无法读密钥环境变量。
    Environment(String),
    /// 序列化配置失败。
    Serialize(String),
}

impl fmt::Display for ConfigError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ConfigError::Missing { path } => write!(f, "配置文件不存在：{path}"),
            ConfigError::Exists { path } => write!(f, "配置文件已存在，拒绝覆盖：{path}"),
            ConfigError::Io { path, source } => write!(f, "读配置文件失败（{path}）：{source}"),
            ConfigError::Syntax { path, source } => write!(
                f,
                "配置文件不是合法 TOML 或包含未知字段（{path}）：{source}"
            ),
            ConfigError::Invalid { fields } => {
                write!(f, "配置校验失败：")?;
                for (index, field) in fields.iter().enumerate() {
                    if index > 0 {
                        write!(f, "；")?;
                    }
                    write!(f, "{field}")?;
                }
                Ok(())
            }
            ConfigError::Environment(message) => write!(f, "无法确定数据目录：{message}"),
            ConfigError::Serialize(message) => write!(f, "序列化配置失败：{message}"),
        }
    }
}

impl std::error::Error for ConfigError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            ConfigError::Io { source, .. } => Some(source),
            ConfigError::Syntax { source, .. } => Some(source),
            _ => None,
        }
    }
}

impl From<ConfigError> for KernelError {
    fn from(err: ConfigError) -> Self {
        KernelError::new(ErrorCode::ConfigInvalid, format!("配置无效：{err}")).with_next(
            NextStep::Fix {
                hint: "修正 config.toml 的字段名与取值范围后重试".to_string(),
            },
        )
    }
}

/// 运行时密钥字节（文件原始字节，保留末尾换行）。`Debug` / `Display` 一律脱敏。
#[derive(Clone, PartialEq, Eq, Default)]
pub struct Secret(Vec<u8>);

impl Secret {
    pub fn new(bytes: impl Into<Vec<u8>>) -> Self {
        Self(bytes.into())
    }

    /// 唯一取到明文的入口；调用方不得把它写进日志、错误、事件或数据库。
    pub fn expose(&self) -> &[u8] {
        &self.0
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

impl fmt::Debug for Secret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Secret(<redacted>)")
    }
}

impl fmt::Display for Secret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("<redacted>")
    }
}

/// 配置里对密钥的引用：文件（设计 §5.8 的 `secret_file`）或环境变量名（设计 §5.7
/// 「支持环境变量注入」）。配置本身不存密钥内容。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SecretRef {
    File(PathBuf),
    Env(String),
}

impl SecretRef {
    /// 读取密钥原始字节：文件按原样（保留末尾换行），环境变量按 UTF-8 字节。
    pub fn load(&self) -> Result<Secret, ConfigError> {
        match self {
            SecretRef::File(path) => {
                let metadata = std::fs::metadata(path).map_err(|source| ConfigError::Io {
                    path: path.display().to_string(),
                    source,
                })?;
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt as _;
                    if metadata.permissions().mode() & 0o077 != 0 {
                        return Err(ConfigError::Environment(format!(
                            "密钥文件权限过宽（需要 0600）：{}",
                            path.display()
                        )));
                    }
                }
                let _ = metadata;
                let bytes = std::fs::read(path).map_err(|source| ConfigError::Io {
                    path: path.display().to_string(),
                    source,
                })?;
                Ok(Secret::new(bytes))
            }
            SecretRef::Env(name) => {
                let value = std::env::var(name).map_err(|err| {
                    ConfigError::Environment(format!("读取密钥环境变量 {name} 失败：{err}"))
                })?;
                Ok(Secret::new(value.into_bytes()))
            }
        }
    }
}

/// 全部配置。
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Config {
    pub server: ServerConfig,
    pub limits: LimitsConfig,
    pub solver: SolverConfig,
    pub notify: NotifyConfig,
    pub study: StudyConfig,
    pub agent: AgentConfig,
}

/// `[server]`：监听地址与可选的数据目录覆盖。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ServerConfig {
    pub listen: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub data_dir: Option<PathBuf>,
}

default_impl! { ServerConfig { listen: DEFAULT_LISTEN.to_string(), data_dir: None } }

/// `[limits]`：worker 并发与每 key 令牌桶限流。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct LimitsConfig {
    pub workers: u32,
    pub api_rate_per_min: u32,
}

default_impl! { LimitsConfig { workers: DEFAULT_WORKERS, api_rate_per_min: DEFAULT_API_RATE_PER_MIN } }

/// `[solver]`：challenge Solver 链与各适配器配置。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct SolverConfig {
    pub chain: Vec<String>,
    pub http: BTreeMap<String, HttpSolverConfig>,
    pub command: BTreeMap<String, CommandSolverConfig>,
}

default_impl! {
    SolverConfig {
        chain: vec!["agent".to_string()], http: BTreeMap::new(), command: BTreeMap::new(),
    }
}

/// `[solver.http.<name>]`：外部 HTTP Solver（设计 §5.2）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct HttpSolverConfig {
    pub url: String,
    pub timeout_ms: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub secret_file: Option<PathBuf>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub secret_env: Option<String>,
}

default_impl! {
    HttpSolverConfig {
        url: String::new(), timeout_ms: DEFAULT_HTTP_SOLVER_TIMEOUT_MS,
        secret_file: None, secret_env: None,
    }
}

impl HttpSolverConfig {
    /// 校验后至多一个密钥引用；都没配时返回 `None`（不带 Authorization）。
    pub fn secret(&self) -> Option<SecretRef> {
        secret_ref!(self.secret_file, self.secret_env)
    }
}

/// `[solver.command.<name>]`：本地命令 Solver；无 shell，stdin / stdout JSON。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct CommandSolverConfig {
    pub argv: Vec<String>,
    pub timeout_ms: u64,
    pub max_output_bytes: u64,
}

default_impl! {
    CommandSolverConfig {
        argv: Vec::new(), timeout_ms: DEFAULT_COMMAND_SOLVER_TIMEOUT_MS,
        max_output_bytes: DEFAULT_COMMAND_SOLVER_MAX_OUTPUT_BYTES,
    }
}

/// `[notify]`：Webhook 通道与 outbox 重试上限。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct NotifyConfig {
    pub max_attempts: u32,
    pub webhooks: BTreeMap<String, WebhookConfig>,
}

default_impl! { NotifyConfig { max_attempts: DEFAULT_WEBHOOK_MAX_ATTEMPTS, webhooks: BTreeMap::new() } }

/// `[notify.webhooks.<name>]`：一个 Webhook 通道（设计 §5.8）。
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct WebhookConfig {
    pub url: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub secret_file: Option<PathBuf>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub secret_env: Option<String>,
    pub events: Vec<EventType>,
}

impl WebhookConfig {
    /// 校验后必有且仅有一个密钥引用。
    pub fn secret(&self) -> Option<SecretRef> {
        secret_ref!(self.secret_file, self.secret_env)
    }
}

/// 视频推进模式：默认 `fast`（证据支持的保守倍速）；显式 `instant` 才做全时长探针；
/// `standard` 固定 1x 低特征。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum VideoMode {
    Standard,
    #[default]
    Fast,
    Instant,
}

impl VideoMode {
    pub const fn as_str(self) -> &'static str {
        match self {
            VideoMode::Standard => "standard",
            VideoMode::Fast => "fast",
            VideoMode::Instant => "instant",
        }
    }
}

/// `[study.video]`：视频快进参数与自动过验证开关。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct VideoConfig {
    /// `standard`=1x 低特征；`fast`=随机倍速+随机 hop（默认 1.6–2.0x、30–90s）；
    /// `instant`=每任务点单次全时长探针后回退 fast。
    pub mode: VideoMode,
    /// 倍速区间（1.0–64.0）；默认 1.6–2.0，更高倍速属实验性配置。
    pub speed_min: f64,
    pub speed_max: f64,
    /// 单次 hop 秒数区间（1–90）；默认 30–90。
    pub hop_min_secs: u32,
    pub hop_max_secs: u32,
    pub jitter_ms: u32,
    /// 媒体 403/9010 建好绑定 challenge 后是否调用 solver 链自动作答（默认链 `agent` 仍只交接）。
    pub auto_solve: bool,
    /// `instant` 模式是否发送 `isdrag=4` 全时长探针，默认 false。开启后若探针未确认
    /// `isPassed=true` 自动回退 `fast`；真账号 2901s 视频使用该探针未获平台通过，
    /// 且可能触发风控/9010，仅显式 `mode="instant"` 且开启本项时尝试。
    pub instant_probe: bool,
}

default_impl! {
    VideoConfig {
        mode: VideoMode::Fast, speed_min: DEFAULT_VIDEO_SPEED_MIN, speed_max: DEFAULT_VIDEO_SPEED_MAX,
        hop_min_secs: DEFAULT_VIDEO_HOP_MIN_SECS, hop_max_secs: DEFAULT_VIDEO_HOP_MAX_SECS,
        jitter_ms: DEFAULT_VIDEO_JITTER_MS, auto_solve: true, instant_probe: false,
    }
}

/// `[study]`：刷课策略。
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct StudyConfig {
    /// 真听力页验收前保持 false（设计 §5.3）。
    pub listening_auto: bool,
    pub video: VideoConfig,
}

/// 本地 Agent driver：`pi` | `codex` | `command`。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AgentDriver {
    Pi,
    Codex,
    Command,
}

impl AgentDriver {
    pub const fn as_str(self) -> &'static str {
        match self {
            AgentDriver::Pi => "pi",
            AgentDriver::Codex => "codex",
            AgentDriver::Command => "command",
        }
    }
}

/// `[agent].audio_mode`：听力音频交给驱动前如何处理。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AudioMode {
    /// 先转写为文本再交给驱动（默认）。
    #[default]
    Transcribe,
    /// 由驱动/模型直接读取音频。当前是留给未来具备音频输入通道的 Pi 的接缝，
    /// 现阶段配置校验与启动校验都明确拒绝。
    Native,
}

impl AudioMode {
    pub const fn as_str(self) -> &'static str {
        match self {
            AudioMode::Transcribe => "transcribe",
            AudioMode::Native => "native",
        }
    }
}

/// `[agent.transcribe].provider`：音频转写后端。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum TranscribeProvider {
    /// 不转写；非音频题照常运行，遇到音频题在调用驱动前失败并释放 claim。
    #[default]
    None,
    /// OpenAI 兼容 `POST` multipart 接口（`response_format=text`）。
    Http,
    /// 本机 argv 命令，stdout 为转写文本。
    Command,
}

impl TranscribeProvider {
    pub const fn as_str(self) -> &'static str {
        match self {
            TranscribeProvider::None => "none",
            TranscribeProvider::Http => "http",
            TranscribeProvider::Command => "command",
        }
    }
}

/// `[agent.transcribe]`：听力音频转写配置（默认 `provider = "none"`）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct TranscribeConfig {
    pub provider: TranscribeProvider,
    pub url: String,
    pub model: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub language: Option<String>,
    pub timeout_ms: u64,
    pub max_output_bytes: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub api_key_env: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub api_key_file: Option<PathBuf>,
    pub argv: Vec<String>,
}

default_impl! {
    TranscribeConfig {
        provider: TranscribeProvider::None, url: String::new(), model: String::new(), language: None,
        timeout_ms: DEFAULT_TRANSCRIBE_TIMEOUT_MS,
        max_output_bytes: DEFAULT_TRANSCRIBE_MAX_OUTPUT_BYTES,
        api_key_env: None, api_key_file: None, argv: Vec::new(),
    }
}

impl TranscribeConfig {
    /// 密钥来源（只允许二选一；密钥值只在内存中使用）。
    pub fn secret(&self) -> Option<SecretRef> {
        secret_ref!(self.api_key_file, self.api_key_env)
    }

    /// Provider 相关的字段校验；配置加载与 Agent 启动共用同一套规则。
    pub fn field_errors(&self) -> Vec<FieldError> {
        let mut fields = Vec::new();
        check_u64! { &mut fields, "agent.transcribe.timeout_ms", self.timeout_ms, 1u64, MAX_TRANSCRIBE_TIMEOUT_MS };
        check_u64! { &mut fields, "agent.transcribe.max_output_bytes", self.max_output_bytes, 1u64, MAX_TRANSCRIBE_MAX_OUTPUT_BYTES };
        match (&self.api_key_file, &self.api_key_env) {
            (Some(_), Some(_)) => {
                push_error! { fields, "agent.transcribe.api_key_env", "api_key_file 与 api_key_env 只能配置一个" }
            }
            (Some(file), None) if file.as_os_str().is_empty() => {
                push_error! { fields, "agent.transcribe.api_key_file", "不能为空" }
            }
            (None, Some(name)) if !valid_env_name(name) => {
                fail! { fields, "agent.transcribe.api_key_env", "不是合法的环境变量名：{name:?}" }
            }
            _ => {}
        }
        if let Some(language) = &self.language {
            if language.is_empty() || language.len() > 64 || language.chars().any(char::is_control)
            {
                push_error! { fields, "agent.transcribe.language", "必须是非空、≤64 字节且不含控制字符的语言代码" };
            }
        }
        match self.provider {
            TranscribeProvider::None => {}
            TranscribeProvider::Http => {
                validate_url("agent.transcribe.url", &self.url, &mut fields);
                if self.model.trim().is_empty() {
                    push_error! { fields, "agent.transcribe.model", "provider = \"http\" 时 model 不能为空" };
                }
            }
            TranscribeProvider::Command => {
                validate_argv(&mut fields, "agent.transcribe.argv", &self.argv);
                if !self.argv.is_empty() && !self.argv.iter().any(|arg| arg.contains("{audio}")) {
                    push_error! { fields, "agent.transcribe.argv", "必须包含 {audio} 占位符" };
                }
            }
        }
        fields
    }
}

/// 驱动是否具备原生音频输入通道。Pi 1.10.0 只有 text/image，codex/command 未实现；
/// 这里是 Pi 驱动/模型能力判别的接缝，未来 Pi 支持音频内容类型后再按驱动/模型放行。
fn native_audio_supported(_driver: AgentDriver) -> bool {
    false
}

/// `[agent]`：本地自动解题 runner（设计 §5.3 / §5.9）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct AgentConfig {
    pub enabled: bool,
    pub driver: AgentDriver,
    pub profile: String,
    pub max_attempts: u32,
    pub claim_lease_s: u64,
    pub pass_env: Vec<String>,
    pub command: CommandDriverConfig,
    pub audio_mode: AudioMode,
    pub transcribe: TranscribeConfig,
}

default_impl! {
    AgentConfig {
        enabled: false, driver: AgentDriver::Pi, profile: DEFAULT_AGENT_PROFILE.to_string(),
        max_attempts: DEFAULT_AGENT_MAX_ATTEMPTS, claim_lease_s: DEFAULT_AGENT_CLAIM_LEASE_S,
        pass_env: Vec::new(), command: CommandDriverConfig::default(),
        audio_mode: AudioMode::Transcribe, transcribe: TranscribeConfig::default(),
    }
}

/// `[agent.command]`：`driver = "command"` 时的 argv 模板（设计 §5.3「command 用配置 argv 模板」）。
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct CommandDriverConfig {
    pub argv: Vec<String>,
}

impl Config {
    /// 解析并校验 TOML 文本。
    pub fn from_toml(text: &str) -> Result<Self, ConfigError> {
        let config: Config = toml::from_str(text).map_err(|source| ConfigError::Syntax {
            path: "<inline>".to_string(),
            source,
        })?;
        config.validate()?;
        Ok(config)
    }

    /// 从显式路径加载：文件不存在是错误。
    pub fn load(path: &Path) -> Result<Self, ConfigError> {
        let text = match std::fs::read_to_string(path) {
            Ok(text) => text,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                return Err(ConfigError::Missing {
                    path: path.display().to_string(),
                })
            }
            Err(source) => {
                return Err(ConfigError::Io {
                    path: path.display().to_string(),
                    source,
                })
            }
        };
        let config: Config = toml::from_str(&text).map_err(|source| ConfigError::Syntax {
            path: path.display().to_string(),
            source,
        })?;
        config.validate()?;
        Ok(config)
    }

    /// 默认路径加载：文件不存在时用默认配置（CLI 开箱可用）。
    pub fn load_or_default(path: &Path) -> Result<Self, ConfigError> {
        match Self::load(path) {
            Err(ConfigError::Missing { .. }) => Ok(Self::default()),
            other => other,
        }
    }

    /// 序列化为 TOML（默认配置生成与测试用）。
    pub fn to_toml(&self) -> Result<String, ConfigError> {
        toml::to_string_pretty(self).map_err(|err| ConfigError::Serialize(err.to_string()))
    }

    /// 设计默认值的 TOML 文本。
    pub fn default_toml() -> Result<String, ConfigError> {
        Self::default().to_toml()
    }

    /// 把默认配置写到 `path`；父目录按需建出，已有文件不覆盖。
    pub fn write_default(path: &Path) -> Result<(), ConfigError> {
        if path.exists() {
            return Err(ConfigError::Exists {
                path: path.display().to_string(),
            });
        }
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent).map_err(|source| ConfigError::Io {
                    path: parent.display().to_string(),
                    source,
                })?;
            }
        }
        let text = Self::default_toml()?;
        std::fs::write(path, text).map_err(|source| ConfigError::Io {
            path: path.display().to_string(),
            source,
        })
    }

    /// 校验越界值与跨字段约束；一次收集全部字段错误。
    pub fn validate(&self) -> Result<(), ConfigError> {
        let mut fields = Vec::new();
        self.server.validate(&mut fields);
        self.limits.validate(&mut fields);
        self.solver.validate(&mut fields);
        self.notify.validate(&mut fields);
        self.study.validate(&mut fields);
        self.agent.validate(&mut fields);
        if fields.is_empty() {
            Ok(())
        } else {
            Err(ConfigError::Invalid { fields })
        }
    }
}

impl StudyConfig {
    fn validate(&self, fields: &mut Vec<FieldError>) {
        self.video.validate(fields);
    }
}

impl VideoConfig {
    fn validate(&self, fields: &mut Vec<FieldError>) {
        check_f64! { fields, "study.video.speed_min", self.speed_min, MIN_VIDEO_SPEED, MAX_VIDEO_SPEED };
        check_f64! { fields, "study.video.speed_max", self.speed_max, MIN_VIDEO_SPEED, MAX_VIDEO_SPEED };
        if self.speed_min.is_finite()
            && self.speed_max.is_finite()
            && self.speed_min >= MIN_VIDEO_SPEED
            && self.speed_min <= MAX_VIDEO_SPEED
            && self.speed_max >= MIN_VIDEO_SPEED
            && self.speed_max <= MAX_VIDEO_SPEED
            && self.speed_min > self.speed_max
        {
            fail! { fields, "study.video.speed_max", "必须不小于 study.video.speed_min（{}），收到 {}", self.speed_min, self.speed_max };
        }
        check_u64! { fields, "study.video.hop_min_secs", self.hop_min_secs, MIN_VIDEO_HOP_SECS, MAX_VIDEO_HOP_SECS };
        check_u64! { fields, "study.video.hop_max_secs", self.hop_max_secs, MIN_VIDEO_HOP_SECS, MAX_VIDEO_HOP_SECS };
        if self.hop_min_secs >= MIN_VIDEO_HOP_SECS
            && self.hop_min_secs <= MAX_VIDEO_HOP_SECS
            && self.hop_max_secs >= MIN_VIDEO_HOP_SECS
            && self.hop_max_secs <= MAX_VIDEO_HOP_SECS
            && self.hop_min_secs > self.hop_max_secs
        {
            fail! { fields, "study.video.hop_max_secs", "必须不小于 study.video.hop_min_secs（{}），收到 {}", self.hop_min_secs, self.hop_max_secs };
        }
        check_u64! { fields, "study.video.jitter_ms", self.jitter_ms, 0u64, MAX_VIDEO_JITTER_MS };
    }
}

impl ServerConfig {
    fn validate(&self, fields: &mut Vec<FieldError>) {
        if self.listen.parse::<std::net::SocketAddr>().is_err() {
            fail! { fields, "server.listen", "必须是 IP:端口（如 {DEFAULT_LISTEN}），收到 {:?}", self.listen };
        }
        if let Some(dir) = &self.data_dir {
            if dir.as_os_str().is_empty() {
                push_error! { fields, "server.data_dir", "不能为空" };
            }
        }
    }
}

impl LimitsConfig {
    fn validate(&self, fields: &mut Vec<FieldError>) {
        check_u64! { fields, "limits.workers", self.workers, MIN_WORKERS, MAX_WORKERS };
        check_u64! { fields, "limits.api_rate_per_min", self.api_rate_per_min, MIN_API_RATE_PER_MIN, MAX_API_RATE_PER_MIN };
    }
}

impl SolverConfig {
    fn validate(&self, fields: &mut Vec<FieldError>) {
        if self.chain.is_empty() {
            push_error! { fields, "solver.chain", "至少需要一个策略（默认 [\"agent\"]）" };
        }
        for (index, entry) in self.chain.iter().enumerate() {
            let path = format!("solver.chain.{index}");
            if entry == "agent" {
                continue;
            }
            if let Some(name) = entry.strip_prefix("http:") {
                if !valid_name(name) {
                    fail! { fields, path, "http 策略名不合法：{name:?}（允许 A-Za-z0-9_-，首字符字母数字，≤64）" };
                } else if !self.http.contains_key(name) {
                    fail! { fields, path, "引用了未定义的 [solver.http.{name}]" };
                }
                continue;
            }
            if let Some(name) = entry.strip_prefix("command:") {
                if !valid_name(name) {
                    fail! { fields, path, "command 策略名不合法：{name:?}（允许 A-Za-z0-9_-，首字符字母数字，≤64）" };
                } else if !self.command.contains_key(name) {
                    fail! { fields, path, "引用了未定义的 [solver.command.{name}]" };
                }
                continue;
            }
            if entry.starts_with("builtin:") {
                fail! { fields, path, "v1 不支持内置模型策略：{entry}" };
                continue;
            }
            fail! { fields, path, "未知策略 {entry:?}（可用 agent / http:<name> / command:<name>）" };
        }

        for (name, http) in &self.http {
            let path = format!("solver.http.{name}");
            if !valid_name(name) {
                fail! { fields, format!("{path}.name"), "策略名不合法：{name:?}" };
            }
            validate_url(&format!("{path}.url"), &http.url, fields);
            check_u64! { fields, format!("{path}.timeout_ms"), http.timeout_ms, 1u64, MAX_HTTP_SOLVER_TIMEOUT_MS };
            validate_secret_source(
                fields,
                &path,
                http.secret_file.as_deref(),
                http.secret_env.as_deref(),
                false,
            );
        }

        for (name, command) in &self.command {
            let path = format!("solver.command.{name}");
            if !valid_name(name) {
                fail! { fields, format!("{path}.name"), "策略名不合法：{name:?}" };
            }
            validate_argv(fields, &format!("{path}.argv"), &command.argv);
            check_u64! { fields, format!("{path}.timeout_ms"), command.timeout_ms, 1u64, MAX_COMMAND_SOLVER_TIMEOUT_MS };
            check_u64! { fields, format!("{path}.max_output_bytes"), command.max_output_bytes, 1u64, MAX_COMMAND_SOLVER_OUTPUT_BYTES };
        }
    }
}

impl NotifyConfig {
    fn validate(&self, fields: &mut Vec<FieldError>) {
        check_u64! { fields, "notify.max_attempts", self.max_attempts, MIN_WEBHOOK_MAX_ATTEMPTS, MAX_WEBHOOK_MAX_ATTEMPTS };
        for (name, webhook) in &self.webhooks {
            let path = format!("notify.webhooks.{name}");
            if !valid_name(name) {
                fail! { fields, format!("{path}.name"), "通道名不合法：{name:?}" };
            }
            validate_url(&format!("{path}.url"), &webhook.url, fields);
            validate_secret_source(
                fields,
                &path,
                webhook.secret_file.as_deref(),
                webhook.secret_env.as_deref(),
                true,
            );
            if webhook.events.is_empty() {
                push_error! { fields, format!("{path}.events"), "至少订阅一个事件" };
            }
        }
    }
}

impl AgentConfig {
    fn validate(&self, fields: &mut Vec<FieldError>) {
        if self.profile.is_empty()
            || self.profile.len() > 128
            || self.profile.chars().any(char::is_control)
        {
            push_error! { fields, "agent.profile", "必须是非空、≤128 字节且不含控制字符的 profile 名或 id" };
        }
        check_u64! { fields, "agent.max_attempts", self.max_attempts, MIN_AGENT_MAX_ATTEMPTS, MAX_AGENT_MAX_ATTEMPTS };
        check_u64! { fields, "agent.claim_lease_s", self.claim_lease_s, MIN_AGENT_CLAIM_LEASE_S, MAX_AGENT_CLAIM_LEASE_S };
        for (index, name) in self.pass_env.iter().enumerate() {
            let path = format!("agent.pass_env.{index}");
            if !valid_env_name(name) {
                fail! { fields, path, "不是合法的环境变量名：{name:?}" };
                continue;
            }
            let upper = name.to_ascii_uppercase();
            if upper.starts_with("XXT_") || upper.starts_with("CHAOXING_") {
                fail! { fields, path, "不得把 xxt 或平台凭据变量传给子进程：{name}" };
            }
        }
        if self.driver == AgentDriver::Command {
            validate_argv(fields, "agent.command.argv", &self.command.argv);
        }
        if self.audio_mode == AudioMode::Native && !native_audio_supported(self.driver) {
            push_error! { fields, "agent.audio_mode", NATIVE_AUDIO_UNAVAILABLE };
        }
        fields.extend(self.transcribe.field_errors());
    }
}

fn check_range(
    fields: &mut Vec<FieldError>,
    path: impl Into<String>,
    value: u64,
    min: u64,
    max: u64,
) {
    if value < min || value > max {
        fail! { fields, path, "必须在 {min}–{max} 之间，收到 {value}" };
    }
}

fn check_f64_range(
    fields: &mut Vec<FieldError>,
    path: impl Into<String>,
    value: f64,
    min: f64,
    max: f64,
) {
    if !value.is_finite() || value < min || value > max {
        fail! { fields, path, "必须在 {min}–{max} 之间，收到 {value}" };
    }
}

fn validate_argv(fields: &mut Vec<FieldError>, path: &str, argv: &[String]) {
    if argv.is_empty() {
        push_error! { fields, path, "argv 不能为空" };
        return;
    }
    if argv[0].is_empty() {
        push_error! { fields, path, "argv[0]（程序路径）不能为空" };
    }
}

fn validate_secret_source(
    fields: &mut Vec<FieldError>,
    path: &str,
    secret_file: Option<&Path>,
    secret_env: Option<&str>,
    required: bool,
) {
    match (secret_file, secret_env) {
        (Some(_), Some(_)) => {
            push_error! { fields, path, "secret_file 与 secret_env 只能配置一个" }
        }
        (None, None) if required => {
            push_error! { fields, path, "必须配置 secret_file 或 secret_env" }
        }
        (None, None) => {}
        (Some(file), None) if file.as_os_str().is_empty() => {
            push_error! { fields, format!("{path}.secret_file"), "不能为空" }
        }
        (Some(_), None) => {}
        (None, Some(name)) if !valid_env_name(name) => {
            fail! { fields, format!("{path}.secret_env"), "不是合法的环境变量名：{name:?}" }
        }
        (None, Some(_)) => {}
    }
}

fn validate_url(path: &str, raw: &str, fields: &mut Vec<FieldError>) {
    let url = match Url::parse(raw) {
        Ok(url) => url,
        Err(err) => {
            fail! { fields, path, "不是合法 URL：{err}" };
            return;
        }
    };
    if !matches!(url.scheme(), "http" | "https") {
        fail! { fields, path, "只支持 http / https，收到 {:?}", url.scheme() };
        return;
    }
    let Some(host) = url.host() else {
        push_error! { fields, path, "缺少主机名" };
        return;
    };
    if url.scheme() == "http" && !is_loopback(host) {
        push_error! { fields, path, "非回环地址必须使用 https" };
    }
}

fn is_loopback(host: Host<&str>) -> bool {
    match host {
        Host::Domain(domain) => domain.eq_ignore_ascii_case("localhost"),
        Host::Ipv4(ip) => ip.is_loopback(),
        Host::Ipv6(ip) => ip.is_loopback(),
    }
}

/// 策略 / 通道名：`A-Za-z0-9` 开头，只含 `A-Za-z0-9_-`，≤64 字节。
fn valid_name(raw: &str) -> bool {
    if raw.is_empty() || raw.len() > 64 {
        return false;
    }
    let mut bytes = raw.bytes();
    match bytes.next() {
        Some(first) if first.is_ascii_alphanumeric() => {}
        _ => return false,
    }
    bytes.all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'))
}

/// 环境变量名：首字符字母或 `_`，其余 `A-Za-z0-9_`。
fn valid_env_name(raw: &str) -> bool {
    let mut chars = raw.chars();
    match chars.next() {
        Some(first) if first.is_ascii_alphabetic() || first == '_' => {}
        _ => return false,
    }
    chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

/// 数据目录与配置文件的解析结果。
#[derive(Debug, Clone, PartialEq)]
pub struct Locations {
    pub data_dir: PathBuf,
    pub config_file: PathBuf,
    pub config: Config,
}

impl Locations {
    /// 按设计 §5.5 解析数据目录、配置路径并加载校验配置。读真实进程环境变量。
    pub fn discover(
        cli_data_dir: Option<&Path>,
        cli_config: Option<&Path>,
    ) -> Result<Self, ConfigError> {
        Self::discover_with(cli_data_dir, cli_config, &|name| std::env::var_os(name))
    }

    fn discover_with<E: Fn(&str) -> Option<OsString>>(
        cli_data_dir: Option<&Path>,
        cli_config: Option<&Path>,
        env: &E,
    ) -> Result<Self, ConfigError> {
        let env_home = env(HOME_ENV)
            .filter(|value| !value.is_empty())
            .map(PathBuf::from);
        let platform = platform_data_dir(env)?;
        let base = cli_data_dir
            .map(Path::to_path_buf)
            .or_else(|| env_home.clone())
            .unwrap_or_else(|| platform.clone());
        let (config_file, explicit) = match cli_config {
            Some(path) => (path.to_path_buf(), true),
            None => (base.join(CONFIG_FILE_NAME), false),
        };
        let config = if explicit {
            Config::load(&config_file)?
        } else {
            Config::load_or_default(&config_file)?
        };
        let data_dir = if let Some(cli) = cli_data_dir {
            cli.to_path_buf()
        } else if let Some(home) = env_home {
            home
        } else if let Some(dir) = &config.server.data_dir {
            dir.clone()
        } else {
            platform
        };
        Ok(Self {
            data_dir,
            config_file,
            config,
        })
    }

    pub fn db_file(&self) -> PathBuf {
        self.data_dir.join(DB_FILE_NAME)
    }

    pub fn master_key_file(&self) -> PathBuf {
        self.data_dir.join(MASTER_KEY_FILE_NAME)
    }

    pub fn serve_lock_file(&self) -> PathBuf {
        self.data_dir.join(SERVE_LOCK_FILE_NAME)
    }
}

fn platform_data_dir<E: Fn(&str) -> Option<OsString>>(env: &E) -> Result<PathBuf, ConfigError> {
    if cfg!(windows) {
        match env("LOCALAPPDATA").filter(|value| !value.is_empty()) {
            Some(dir) => Ok(PathBuf::from(dir).join("xxt")),
            None => Err(ConfigError::Environment(
                "未设置 LOCALAPPDATA；请用 XXT_HOME 或 --data-dir 指定数据目录".to_string(),
            )),
        }
    } else {
        if let Some(xdg) = env("XDG_DATA_HOME")
            .map(PathBuf::from)
            .filter(|dir| !dir.as_os_str().is_empty() && dir.is_absolute())
        {
            return Ok(xdg.join("xxt"));
        }
        match env("HOME").filter(|value| !value.is_empty()) {
            Some(home) => Ok(PathBuf::from(home).join(".local").join("share").join("xxt")),
            None => Err(ConfigError::Environment(
                "未设置 XDG_DATA_HOME 或 HOME；请用 XXT_HOME 或 --data-dir 指定数据目录"
                    .to_string(),
            )),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    macro_rules! asserts {
        ($($body:tt)*) => {{ $($body)* }};
    }
    fn ok(text: &str) -> Config {
        Config::from_toml(text).unwrap()
    }
    fn err_of(text: &str) -> ConfigError {
        Config::from_toml(text).unwrap_err()
    }
    fn assert_contains(rendered: &str, needles: &[&str]) {
        for needle in needles {
            assert!(rendered.contains(needle), "缺少 {needle}：{rendered}");
        }
    }
    fn expect_invalid(text: &str, needles: &[&str]) {
        let err = err_of(text);
        assert!(
            matches!(err, ConfigError::Invalid { .. }),
            "应报 Invalid：{text} -> {err}"
        );
        assert_contains(&err.to_string(), needles);
    }
    fn expect_syntax(text: &str, needle: &str) {
        let err = err_of(text);
        assert!(
            matches!(err, ConfigError::Syntax { .. }),
            "应报 Syntax：{text} -> {err}"
        );
        assert_contains(&err.to_string(), &[needle]);
    }
    fn invalid_fields(text: &str) -> Vec<FieldError> {
        match err_of(text) {
            ConfigError::Invalid { fields } => fields,
            other => panic!("应报字段校验错误，收到 {other}"),
        }
    }
    const DESIGN_SAMPLE: &str = r#"
[server]
listen = "127.0.0.1:7777"
[limits]
workers = 4
api_rate_per_min = 120
[solver]
chain = ["http:vision", "agent"]
[solver.http.vision]
url = "http://127.0.0.1:9000/solve"
timeout_ms = 20000
[notify.webhooks.ops]
url = "https://hooks.example/xxx"
secret_file = "/etc/xxt/wh.secret"
events = ["run.waiting", "run.done", "run.dead", "challenge.pending", "session.expired", "question.unsupported", "study.claim_exhausted"]
[study]
listening_auto = false
[agent]
enabled = false
driver = "pi"
profile = "default"
max_attempts = 3
claim_lease_s = 600
"#;
    #[test]
    fn design_sample_parses_with_all_sections() {
        asserts! {
            let config = ok(DESIGN_SAMPLE);
            assert_eq!((config.server.listen.as_str(), config.limits.workers), ("127.0.0.1:7777", 4));
            assert_eq!(config.solver.chain, vec!["http:vision", "agent"]);
            let vision = &config.solver.http["vision"];
            assert_eq!((vision.url.as_str(), vision.timeout_ms, vision.secret()), ("http://127.0.0.1:9000/solve", 20_000, None));
            let ops = &config.notify.webhooks["ops"];
            assert_eq!(ops.url, "https://hooks.example/xxx");
            assert_eq!(ops.secret(), Some(SecretRef::File(PathBuf::from("/etc/xxt/wh.secret"))));
            assert_eq!(ops.events.len(), 7); assert!(ops.events.contains(&EventType::StudyClaimExhausted));
            assert!(!config.study.listening_auto);
            assert_eq!((config.agent.driver, config.agent.max_attempts, config.agent.claim_lease_s), (AgentDriver::Pi, 3, 600));
            let partial = ok("[agent]\nenabled = true\n");
            assert!(partial.agent.enabled); assert_eq!(partial.agent.driver, AgentDriver::Pi);
            assert_eq!(partial.server.listen, DEFAULT_LISTEN); assert_eq!(partial.study.video, VideoConfig::default());
        }
    }
    #[test]
    fn study_video_rejects_out_of_range_and_inverted_values() {
        asserts! {
            for (text, field) in [
                ("[study.video]\nspeed_min = 0.5\n", "study.video.speed_min"),
                ("[study.video]\nspeed_max = 64.5\n", "study.video.speed_max"),
                ("[study.video]\nspeed_min = 20.0\n", "study.video.speed_max"),
                ("[study.video]\nhop_min_secs = 0\n", "study.video.hop_min_secs"),
                ("[study.video]\nhop_max_secs = 91\n", "study.video.hop_max_secs"),
                ("[study.video]\nhop_min_secs = 20\nhop_max_secs = 10\n", "study.video.hop_max_secs"),
                ("[study.video]\njitter_ms = 3001\n", "study.video.jitter_ms"),
            ] { expect_invalid(text, &[field]); }
            expect_syntax("[study.video]\nmode = \"turbo\"\n", "turbo");
            assert!(matches!(err_of("[study.video]\ninstant_probe = \"false\"\n"), ConfigError::Syntax { .. }));
        }
    }
    #[test]
    fn unknown_fields_and_sections_are_rejected_with_the_field_name() {
        asserts! {
            for (text, needle) in [
                ("[server]\nlisten = \"127.0.0.1:7777\"\nbogus = 1\n", "bogus"),
                ("[unknown]\nflag = true\n", "unknown"),
                ("[agent]\nenabled = false\nmystery = 3\n", "mystery"),
                ("[notify.webhooks.ops]\nurl = \"https://example.com/h\"\nsecret_file = \"/tmp/s\"\nevents = [\"run.done\"]\nunknown_key = 1\n", "unknown_key"),
                ("[agent]\ndriver = \"gpt\"\n", "gpt"),
                ("[notify.webhooks.ops]\nurl = \"https://example.com/h\"\nsecret_file = \"/tmp/s\"\nevents = [\"run.exploded\"]\n", "run.exploded"),
            ] { expect_syntax(text, needle); }
        }
    }
    #[test]
    fn out_of_range_values_are_reported_with_all_field_paths() {
        let text = r#"
[limits]
workers = 0
api_rate_per_min = 0
[solver]
chain = ["agent"]
[solver.http.vision]
url = "http://127.0.0.1:9000/solve"
timeout_ms = 20001
[notify]
max_attempts = 0
[agent]
max_attempts = 11
claim_lease_s = 59
driver = "command"
"#;
        asserts! {
            let fields = invalid_fields(text);
            let paths: Vec<&str> = fields.iter().map(|field| field.path.as_str()).collect();
            for path in ["limits.workers", "limits.api_rate_per_min", "solver.http.vision.timeout_ms", "notify.max_attempts", "agent.max_attempts", "agent.claim_lease_s", "agent.command.argv"] {
                assert!(paths.contains(&path), "缺少字段错误 {path}：{paths:?}");
            }
            let fields = invalid_fields("[agent]\nmax_attempts = 0\nclaim_lease_s = 3601\n");
            assert_eq!(fields.len(), 2);
            assert!(fields[0].to_string().contains("1–10") && fields[1].to_string().contains("60–3600"));
        }
    }
    #[test]
    fn listen_must_be_ip_and_port() {
        asserts! {
            assert_eq!(ok("[server]\nlisten = \"127.0.0.1:7777\"\n").server.listen, "127.0.0.1:7777");
            assert_eq!(ok("[server]\nlisten = \"[::1]:7777\"\n").server.listen, "[::1]:7777");
            expect_invalid("[server]\nlisten = \"localhost:7777\"\n", &["server.listen"]);
        }
    }
    #[test]
    fn solver_chain_entries_must_exist_and_builtin_is_rejected_in_v1() {
        asserts! {
            let cases: [(&str, &[&str]); 5] = [
                ("[solver]\nchain = [\"http:vision\"]\n", &["solver.chain.0", "solver.http.vision"]),
                ("[solver]\nchain = [\"command:local\"]\n", &["solver.command.local"]),
                ("[solver]\nchain = [\"builtin:ocr\"]\n", &["builtin:ocr"]),
                ("[solver]\nchain = [\"magic\"]\n", &["magic"]),
                ("[solver]\nchain = []\n", &["solver.chain"]),
            ];
            for (text, needles) in cases { expect_invalid(text, needles); }
            let parsed = ok("[solver]\nchain = [\"http:vision\", \"command:local\", \"agent\"]\n[solver.http.vision]\nurl = \"http://127.0.0.1:9000/solve\"\nsecret_env = \"VISION_SECRET\"\n[solver.command.local]\nargv = [\"/usr/local/bin/solver\"]\n");
            assert_eq!(parsed.solver.chain.len(), 3);
            assert_eq!(parsed.solver.http["vision"].secret(), Some(SecretRef::Env("VISION_SECRET".to_string())));
        }
    }
    #[test]
    fn solver_names_and_timeouts_are_validated() {
        asserts! {
            for (text, needle) in [
                ("[solver.http.\"bad name\"]\nurl = \"http://127.0.0.1:9000/solve\"\n", "name"),
                ("[solver.http.vision]\nurl = \"http://127.0.0.1:9000/solve\"\ntimeout_ms = 0\n", "timeout_ms"),
                ("[solver.http.vision]\nurl = \"http://127.0.0.1:9000/solve\"\nsecret_file = \"/tmp/a\"\nsecret_env = \"A\"\n", "secret_file"),
                ("[solver.command.local]\nargv = []\n", "argv"),
            ] { expect_invalid(text, &[needle]); }
        }
    }
    #[test]
    fn webhook_requires_https_off_loopback_secret_and_events() {
        asserts! {
            for (text, needle) in [
                ("[notify.webhooks.ops]\nurl = \"http://hooks.example/h\"\nsecret_file = \"/tmp/s\"\nevents = [\"run.done\"]\n", "https"),
                ("[notify.webhooks.ops]\nurl = \"https://hooks.example/h\"\nevents = [\"run.done\"]\n", "secret_file"),
                ("[notify.webhooks.ops]\nurl = \"https://hooks.example/h\"\nsecret_file = \"/tmp/s\"\nevents = []\n", "events"),
                ("[notify.webhooks.ops]\nurl = \"https://hooks.example/h\"\nsecret_file = \"/tmp/s\"\nsecret_env = \"HOOK\"\nevents = [\"run.done\"]\n", "secret_file"),
            ] { expect_invalid(text, &[needle]); }
            let parsed = ok("[notify.webhooks.ops]\nurl = \"http://127.0.0.1:9000/h\"\nsecret_env = \"HOOK_SECRET\"\nevents = [\"run.done\"]\n");
            assert_eq!(parsed.notify.webhooks["ops"].secret(), Some(SecretRef::Env("HOOK_SECRET".to_string())));
        }
    }
    #[test]
    fn agent_pass_env_rejects_control_variables_and_bad_names() {
        asserts! {
            let fields = invalid_fields("[agent]\npass_env = [\"OPENAI_API_KEY\", \"XXT_API_KEY\", \"CHAOXING_COOKIE\", \"1BAD\", \"bad-name\"]\n");
            let paths: Vec<&str> = fields.iter().map(|field| field.path.as_str()).collect();
            assert!(!paths.contains(&"agent.pass_env.0"), "OPENAI_API_KEY 合法");
            for expected in ["agent.pass_env.1", "agent.pass_env.2", "agent.pass_env.3", "agent.pass_env.4"] {
                assert!(paths.contains(&expected), "缺少 {expected}：{paths:?}");
            }
        }
    }
    #[test]
    fn command_driver_requires_argv() {
        asserts! {
            expect_invalid("[agent]\ndriver = \"command\"\n", &["agent.command.argv"]);
            let parsed = ok("[agent]\ndriver = \"command\"\n[agent.command]\nargv = [\"solver\", \"--json\"]\n");
            assert_eq!(parsed.agent.driver, AgentDriver::Command); assert_eq!(parsed.agent.command.argv, vec!["solver", "--json"]);
        }
    }
    #[test]
    fn transcribe_http_and_command_configs_parse_with_defaults() {
        asserts! {
            let http = ok("[agent.transcribe]\nprovider = \"http\"\nurl = \"https://asr.example/v1/audio/transcriptions\"\nmodel = \"whisper-1\"\nlanguage = \"zh\"\ntimeout_ms = 30000\nmax_output_bytes = 2048\napi_key_env = \"ASR_KEY\"\n");
            let t = &http.agent.transcribe;
            assert_eq!(t.provider, TranscribeProvider::Http); assert_eq!(t.url, "https://asr.example/v1/audio/transcriptions");
            assert_eq!((t.model.as_str(), t.language.as_deref(), t.timeout_ms, t.max_output_bytes), ("whisper-1", Some("zh"), 30_000, 2048));
            assert_eq!(t.secret(), Some(SecretRef::Env("ASR_KEY".to_string())));
            let loopback = ok("[agent.transcribe]\nprovider = \"http\"\nurl = \"http://127.0.0.1:9000/v1/audio/transcriptions\"\nmodel = \"m\"\n");
            assert_eq!(loopback.agent.transcribe.provider, TranscribeProvider::Http);
            let command = ok("[agent]\ndriver = \"command\"\ncommand.argv = [\"/usr/bin/collector\"]\n[agent.transcribe]\nprovider = \"command\"\ntimeout_ms = 5000\nargv = [\"/usr/bin/whisper-cli\", \"--file\", \"{audio}\", \"--out-dir\", \"{workspace}\"]\n");
            assert_eq!((command.agent.transcribe.provider, command.agent.transcribe.argv.len()), (TranscribeProvider::Command, 5));
            let partial = ok("[agent]\nenabled = true\n");
            assert_eq!((partial.agent.audio_mode, partial.agent.transcribe.provider), (AudioMode::Transcribe, TranscribeProvider::None));
        }
    }
    #[test]
    fn native_audio_mode_is_rejected_for_every_driver() {
        asserts! {
            for driver in ["pi", "codex", "command"] {
                let mut text = format!("[agent]\ndriver = \"{driver}\"\naudio_mode = \"native\"\n");
                if driver == "command" { text.push_str("command.argv = [\"/usr/bin/collector\"]\n"); }
                expect_invalid(&text, &["agent.audio_mode", "native"]);
            }
            expect_invalid("[agent]\naudio_mode = \"native\"\n[agent.transcribe]\nprovider = \"command\"\nargv = [\"whisper\", \"{audio}\"]\n", &["agent.audio_mode"]);
        }
    }
    #[test]
    fn transcribe_validation_covers_url_timeout_secret_and_argv() {
        asserts! {
            let base = "[agent.transcribe]\nprovider = \"http\"\nurl = \"https://asr.example/v1\"\nmodel = \"m\"\n";
            let too_long = MAX_TRANSCRIBE_TIMEOUT_MS + 1;
            let cases: [(&str, String, &[&str]); 9] = [
                ("url", "[agent.transcribe]\nprovider = \"http\"\nurl = \"http://asr.example/v1\"\nmodel = \"m\"\n".to_string(), &["agent.transcribe.url", "https"]),
                ("model", "[agent.transcribe]\nprovider = \"http\"\nurl = \"https://asr.example/v1\"\nmodel = \" \"\n".to_string(), &["agent.transcribe.model"]),
                ("timeout", format!("{base}timeout_ms = 0\n"), &["agent.transcribe.timeout_ms"]),
                ("output", format!("{base}max_output_bytes = 8388609\n"), &["agent.transcribe.max_output_bytes"]),
                ("too_long", format!("{base}timeout_ms = {too_long}\n"), &["agent.transcribe.timeout_ms"]),
                ("both_keys", format!("{base}api_key_env = \"ASR_KEY\"\napi_key_file = \"/tmp/asr.key\"\n"), &["agent.transcribe.api_key"]),
                ("bad_env", format!("{base}api_key_env = \"bad-name\"\n"), &["agent.transcribe.api_key_env"]),
                ("argv", "[agent.transcribe]\nprovider = \"command\"\nargv = []\n".to_string(), &["agent.transcribe.argv"]),
                ("audio", "[agent.transcribe]\nprovider = \"command\"\nargv = [\"whisper\", \"--out\", \"{workspace}\"]\n".to_string(), &["{audio}"]),
            ];
            for (case, text, needles) in cases {
                let err = err_of(&text);
                assert!(matches!(err, ConfigError::Invalid { .. }), "{case}: 应报 Invalid：{err}");
                let rendered = err.to_string();
                for needle in needles { assert!(rendered.contains(needle), "{case}: 缺少 {needle}：{rendered}"); }
            }
            assert_eq!(ok("[study]\nlistening_auto = true\n").agent.transcribe.provider, TranscribeProvider::None);
        }
    }
}
