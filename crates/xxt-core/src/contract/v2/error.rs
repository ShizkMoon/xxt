//! `xxt.error/v1`（v2 命令面）：稳定错误码、类别、HTTP 状态与退出码映射（设计 §5.6）。
//!
//! 错误对象带 `code`、`message`、`retryable`、`next`（`command` / `retry` / `fix`），可选
//! `details`。`code` 是稳定字符串，一旦发布不改名、不复用；类别与退出码保持旧表（12 个非零码），
//! HTTP 状态按设计 §5.6 的映射逐码给出。敏感信息（密码、令牌、cookie、密钥）不进
//! `message` / `details`。

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::ErrorVersion;

/// 旧表的十三个错误类别（architecture.md §11）：退出码经 [`exit_code`] 映射。
/// `Ok` 不是错误，列在这里是为了与旧表逐行对应。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum ErrorType {
    Ok,
    Transport,
    Usage,
    InputInvalid,
    Auth,
    ParseDrift,
    WriteUncertain,
    AmbiguousTarget,
    PartialResult,
    Captcha,
    WaitingExternalAnswer,
    RiskControl,
    Interrupted,
}

impl ErrorType {
    pub const ALL: [ErrorType; 13] = [
        ErrorType::Ok,
        ErrorType::Transport,
        ErrorType::Usage,
        ErrorType::InputInvalid,
        ErrorType::Auth,
        ErrorType::ParseDrift,
        ErrorType::WriteUncertain,
        ErrorType::AmbiguousTarget,
        ErrorType::PartialResult,
        ErrorType::Captcha,
        ErrorType::WaitingExternalAnswer,
        ErrorType::RiskControl,
        ErrorType::Interrupted,
    ];

    /// 与 serde 的线上名字同值，给人读消息用；serde 那份是权威，这里只省一次 `json!`。
    pub const fn as_str(self) -> &'static str {
        match self {
            ErrorType::Ok => "Ok",
            ErrorType::Transport => "Transport",
            ErrorType::Usage => "Usage",
            ErrorType::InputInvalid => "InputInvalid",
            ErrorType::Auth => "Auth",
            ErrorType::ParseDrift => "ParseDrift",
            ErrorType::WriteUncertain => "WriteUncertain",
            ErrorType::AmbiguousTarget => "AmbiguousTarget",
            ErrorType::PartialResult => "PartialResult",
            ErrorType::Captcha => "Captcha",
            ErrorType::WaitingExternalAnswer => "WaitingExternalAnswer",
            ErrorType::RiskControl => "RiskControl",
            ErrorType::Interrupted => "Interrupted",
        }
    }
}

/// 稳定错误码。序列化为 PascalCase 字符串（如 `"UnknownCommand"`）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
pub enum ErrorCode {
    /// CLI / HTTP 用法错误：未知参数、缺必填旗标、互斥项同时给。
    Usage,
    /// 参数 JSON 不符合命令的输入 schema（未知字段、缺必填、类型或范围不符）。
    InvalidArgs,
    /// 未知命令 id（`schema <id>` 的未知 id 同归这里）。
    UnknownCommand,
    /// 命令需要 profile，但请求没有给出（§5.6）。
    ProfileRequired,
    /// `config.toml` 语法或校验失败。
    ConfigInvalid,
    /// 平台 / API 鉴权失败（401）。
    Auth,
    /// 作用域或 profile 绑定不符（403）。
    Forbidden,
    /// 资源（run / blob / profile）不存在或跨 profile。
    NotFound,
    /// 状态冲突。
    Conflict,
    /// 目标不唯一。
    AmbiguousTarget,
    /// 语义校验失败（answer-set、challenge 答案、artifact 等）。
    ValidationFailed,
    /// 引用的 blob 不在 CAS 且无来源可重建。
    InputMissing,
    /// 题型或能力不受支持（如 `unsupported{raw_answer_type}`）。
    Unsupported,
    /// 该签到只能由手机端完成（人脸、拍照、二维码、手势、密码或无法确认类型）。
    PhoneOnly,
    /// 当前 profile 尚未保存定位签到所需的坐标与地址。
    LocationRequired,
    /// 单文件超过 200 MiB 上限。
    BlobTooLarge,
    /// 上传字节的 sha256 与声明的值不一致。
    BlobDigestMismatch,
    /// 超出每 profile 的 2 GiB 配额。
    QuotaExceeded,
    /// `study answer` 的 claim token 已过期。
    ClaimExpired,
    /// 目标 run 已被其他调用有效认领。
    ClaimHeld,
    /// run 正在被 worker 处理（租约有效）。
    RunBusy,
    /// 事件游标早于保留窗口。
    EventsTruncated,
    /// 令牌桶限流（429 + Retry-After）。
    RateLimited,
    /// 平台风控 / 退避（429）。
    RiskControl,
    /// 平台挑战页，等待人工或 Agent 提交答案。
    Captcha,
    /// 刷课 quiz 等待外部答案。
    WaitingExternalAnswer,
    /// 端点响应形状变化。
    ParseDrift,
    /// 写结果不确定，不自动重放。
    WriteUnknown,
    /// 多项部分失败。
    PartialResult,
    /// 网络、5xx、超时。
    Transport,
    /// 内部错误（IO、库、序列化）。
    Internal,
    /// SIGINT / 关闭中断。
    Interrupted,
    /// 已存 blob 复算 sha256 不符（CAS 损坏）。
    BlobCorrupt,
}

/// 旧表的全部非零退出码（architecture.md §11）：类别到退出码只有这一张表。
pub const fn exit_code(category: ErrorType) -> u8 {
    match category {
        ErrorType::Ok => 0,
        ErrorType::Transport => 1,
        ErrorType::Usage => 2,
        ErrorType::InputInvalid => 2,
        ErrorType::Auth => 3,
        ErrorType::ParseDrift => 4,
        ErrorType::WriteUncertain => 5,
        ErrorType::AmbiguousTarget => 6,
        ErrorType::PartialResult => 7,
        ErrorType::Captcha => 8,
        ErrorType::WaitingExternalAnswer => 9,
        ErrorType::RiskControl => 10,
        ErrorType::Interrupted => 130,
    }
}

impl ErrorCode {
    pub const ALL: &'static [ErrorCode] = &[
        ErrorCode::Usage,
        ErrorCode::InvalidArgs,
        ErrorCode::UnknownCommand,
        ErrorCode::ProfileRequired,
        ErrorCode::ConfigInvalid,
        ErrorCode::Auth,
        ErrorCode::Forbidden,
        ErrorCode::NotFound,
        ErrorCode::Conflict,
        ErrorCode::AmbiguousTarget,
        ErrorCode::ValidationFailed,
        ErrorCode::InputMissing,
        ErrorCode::Unsupported,
        ErrorCode::PhoneOnly,
        ErrorCode::LocationRequired,
        ErrorCode::BlobTooLarge,
        ErrorCode::BlobDigestMismatch,
        ErrorCode::QuotaExceeded,
        ErrorCode::ClaimExpired,
        ErrorCode::ClaimHeld,
        ErrorCode::RunBusy,
        ErrorCode::EventsTruncated,
        ErrorCode::RateLimited,
        ErrorCode::RiskControl,
        ErrorCode::Captcha,
        ErrorCode::WaitingExternalAnswer,
        ErrorCode::ParseDrift,
        ErrorCode::WriteUnknown,
        ErrorCode::PartialResult,
        ErrorCode::Transport,
        ErrorCode::Internal,
        ErrorCode::Interrupted,
        ErrorCode::BlobCorrupt,
    ];

    /// 与 serde 的线上名字同值。
    pub const fn as_str(self) -> &'static str {
        match self {
            ErrorCode::Usage => "Usage",
            ErrorCode::InvalidArgs => "InvalidArgs",
            ErrorCode::UnknownCommand => "UnknownCommand",
            ErrorCode::ProfileRequired => "ProfileRequired",
            ErrorCode::ConfigInvalid => "ConfigInvalid",
            ErrorCode::Auth => "Auth",
            ErrorCode::Forbidden => "Forbidden",
            ErrorCode::NotFound => "NotFound",
            ErrorCode::Conflict => "Conflict",
            ErrorCode::AmbiguousTarget => "AmbiguousTarget",
            ErrorCode::ValidationFailed => "ValidationFailed",
            ErrorCode::InputMissing => "InputMissing",
            ErrorCode::Unsupported => "Unsupported",
            ErrorCode::PhoneOnly => "PhoneOnly",
            ErrorCode::LocationRequired => "LocationRequired",
            ErrorCode::BlobTooLarge => "BlobTooLarge",
            ErrorCode::BlobDigestMismatch => "BlobDigestMismatch",
            ErrorCode::QuotaExceeded => "QuotaExceeded",
            ErrorCode::ClaimExpired => "ClaimExpired",
            ErrorCode::ClaimHeld => "ClaimHeld",
            ErrorCode::RunBusy => "RunBusy",
            ErrorCode::EventsTruncated => "EventsTruncated",
            ErrorCode::RateLimited => "RateLimited",
            ErrorCode::RiskControl => "RiskControl",
            ErrorCode::Captcha => "Captcha",
            ErrorCode::WaitingExternalAnswer => "WaitingExternalAnswer",
            ErrorCode::ParseDrift => "ParseDrift",
            ErrorCode::WriteUnknown => "WriteUnknown",
            ErrorCode::PartialResult => "PartialResult",
            ErrorCode::Transport => "Transport",
            ErrorCode::Internal => "Internal",
            ErrorCode::Interrupted => "Interrupted",
            ErrorCode::BlobCorrupt => "BlobCorrupt",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        Self::ALL.iter().copied().find(|code| code.as_str() == raw)
    }

    /// 归入旧表的类别；退出码从 [`exit_code`] 取。
    pub const fn category(self) -> ErrorType {
        match self {
            ErrorCode::Usage
            | ErrorCode::InvalidArgs
            | ErrorCode::UnknownCommand
            | ErrorCode::ProfileRequired
            | ErrorCode::ConfigInvalid
            | ErrorCode::NotFound => ErrorType::Usage,
            ErrorCode::Auth | ErrorCode::Forbidden => ErrorType::Auth,
            ErrorCode::Conflict
            | ErrorCode::AmbiguousTarget
            | ErrorCode::QuotaExceeded
            | ErrorCode::ClaimExpired
            | ErrorCode::ClaimHeld
            | ErrorCode::RunBusy
            | ErrorCode::EventsTruncated => ErrorType::AmbiguousTarget,
            ErrorCode::ValidationFailed
            | ErrorCode::InputMissing
            | ErrorCode::Unsupported
            | ErrorCode::PhoneOnly
            | ErrorCode::LocationRequired
            | ErrorCode::BlobTooLarge
            | ErrorCode::BlobDigestMismatch => ErrorType::InputInvalid,
            ErrorCode::RateLimited | ErrorCode::RiskControl => ErrorType::RiskControl,
            ErrorCode::Captcha => ErrorType::Captcha,
            ErrorCode::WaitingExternalAnswer => ErrorType::WaitingExternalAnswer,
            ErrorCode::ParseDrift => ErrorType::ParseDrift,
            ErrorCode::WriteUnknown => ErrorType::WriteUncertain,
            ErrorCode::PartialResult => ErrorType::PartialResult,
            ErrorCode::Transport | ErrorCode::Internal | ErrorCode::BlobCorrupt => {
                ErrorType::Transport
            }
            ErrorCode::Interrupted => ErrorType::Interrupted,
        }
    }

    /// 设计 §5.6 的 HTTP 状态映射：400 用法 / 输入 / 缺 profile 选择；401 鉴权；403 作用域 /
    /// profile；404 未知命令 / 跨 profile run 或 blob；409 冲突 / 歧义；422 校验；429 限流 /
    /// 风控；5xx 传输 / 内部。
    pub const fn http_status(self) -> u16 {
        match self {
            ErrorCode::Usage
            | ErrorCode::InvalidArgs
            | ErrorCode::ProfileRequired
            | ErrorCode::ConfigInvalid => 400,
            ErrorCode::Auth => 401,
            ErrorCode::Forbidden => 403,
            ErrorCode::UnknownCommand | ErrorCode::NotFound => 404,
            ErrorCode::Conflict
            | ErrorCode::AmbiguousTarget
            | ErrorCode::QuotaExceeded
            | ErrorCode::ClaimExpired
            | ErrorCode::ClaimHeld
            | ErrorCode::RunBusy
            | ErrorCode::EventsTruncated
            | ErrorCode::Captcha
            | ErrorCode::WaitingExternalAnswer => 409,
            ErrorCode::ValidationFailed
            | ErrorCode::InputMissing
            | ErrorCode::Unsupported
            | ErrorCode::PhoneOnly
            | ErrorCode::LocationRequired
            | ErrorCode::BlobTooLarge
            | ErrorCode::BlobDigestMismatch => 422,
            ErrorCode::RateLimited | ErrorCode::RiskControl => 429,
            ErrorCode::ParseDrift | ErrorCode::WriteUnknown | ErrorCode::Transport => 502,
            ErrorCode::PartialResult | ErrorCode::Internal | ErrorCode::BlobCorrupt => 500,
            ErrorCode::Interrupted => 503,
        }
    }

    /// 同一请求重试是否可能成功。写不确定（`WriteUnknown`）不重试。
    pub const fn retryable(self) -> bool {
        matches!(
            self,
            ErrorCode::Transport | ErrorCode::RateLimited | ErrorCode::RiskControl
        )
    }
}

/// `next` 的三种形态：下一步命令、稍后重试、修正输入或环境。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum NextStep {
    /// 下一步应执行的命令（argv，不含程序名，与 manifest 的 `cli` 同形）。
    Command { command: Vec<String> },
    /// 稍后重试；`after_s` 是建议等待秒数（HTTP 429 同时写 `Retry-After`）。
    Retry { after_s: u32 },
    /// 修正输入、配置或现场状态；`hint` 可直接照做。
    Fix { hint: String },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ErrorBody {
    pub code: ErrorCode,
    pub message: String,
    pub retryable: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next: Option<NextStep>,
    /// 结构化细节；只放非敏感、可公开的诊断信息。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub details: Option<Value>,
}

/// `xxt.error/v1` 信封。字段顺序固定：`schema_version` → `ok` → `error`。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ErrorEnvelope {
    pub schema_version: ErrorVersion,
    pub ok: bool,
    pub error: ErrorBody,
}
