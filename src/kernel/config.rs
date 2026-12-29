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
        if let Some(language) = &self.language
            && (language.is_empty()
                || language.len() > 64
                || language.chars().any(char::is_control))
        {
            push_error! { fields, "agent.transcribe.language", "必须是非空、≤64 字节且不含控制字符的语言代码" };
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

mod impls;
mod validation;
use validation::*;
mod locations;
pub use locations::Locations;

#[cfg(test)]
mod tests;
