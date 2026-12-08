//! `xxt.error/v1`：任意命令失败时 stdout 的唯一对象（architecture.md §4.4）。

use serde::de::{Deserializer, Error as DeError};
use serde::{Deserialize, Serialize};

use super::ErrorVersion;

/// 失败信封。序列化顺序与文档示例一致：`schema_version` → `ok` → `error`。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ErrorEnvelope {
    pub schema_version: ErrorVersion,
    pub ok: bool,
    pub error: ErrorBody,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ErrorBody {
    #[serde(rename = "type")]
    pub r#type: ErrorType,
    #[serde(deserialize_with = "exit_code")]
    pub code: u8,
    pub message: String,
    /// 只给能直接照做的下一步；没有时整个键不出现，与文档示例的「hint 可选」一致。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hint: Option<String>,
}

/// 退出码的十二个码值（architecture.md §11）。只有这里是权威：`error.code` 反序列化按它拒收，
/// `cli::exit` 的码表由 `tests/exit_codes.rs` 与它对上。
pub const ERROR_CODES: [u8; 12] = [0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 130];

/// schema 的 `code` 是一个十二值的 `enum`：`u8` 自己接受 11、200 这些码。
fn exit_code<'de, D>(deserializer: D) -> Result<u8, D::Error>
where
    D: Deserializer<'de>,
{
    let code = u8::deserialize(deserializer)?;
    if !ERROR_CODES.contains(&code) {
        return Err(DeError::custom(format!(
            "error.code 只认 {ERROR_CODES:?} 这十二个码值，收到 {code}"
        )));
    }
    Ok(code)
}

/// `error.type` 的十三个取值（architecture.md §11）。`Ok` 不是错误，列在这里是为了与
/// 那张表逐行对应，也让 `cli::exit` 的码表少一个例外。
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
