//! Agent runner 的错误与端口错误类型。
//!
//! 错误文本不携带答案正文；`claim_token` 只存在于内存并在构造诊断前脱敏。

use std::fmt;

use thiserror::Error;

/// 端口（本机 dispatcher 或远程 HTTP）调用失败的稳定载体。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PortError {
    /// 稳定错误码（优先沿用 `xxt.error/v1` 的 PascalCase 码）。
    pub code: String,
    /// 诊断消息；不得含令牌、cookie、API key、答案正文。
    pub message: String,
    /// 同一请求稍后重试是否可能成功。
    pub retryable: bool,
}

impl PortError {
    pub fn new(code: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            code: code.into(),
            message: message.into(),
            retryable: false,
        }
    }

    pub fn retryable(mut self, retryable: bool) -> Self {
        self.retryable = retryable;
        self
    }
}

impl fmt::Display for PortError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: {}", self.code, self.message)
    }
}

impl std::error::Error for PortError {}

/// 把已知秘密从诊断文本里替换掉。
pub(crate) fn redact(text: &str, secrets: &[&str]) -> String {
    let mut out = text.to_string();
    for secret in secrets {
        if !secret.is_empty() {
            out = out.replace(secret, "<redacted>");
        }
    }
    out
}

/// 本地解题执行器错误。
#[derive(Debug, Error)]
pub enum AgentError {
    #[error("配置无效：{0}")]
    Config(String),

    #[error("端口调用 {command} 失败（{}）", .error.code)]
    Port { command: String, error: PortError },

    #[error("工作区错误：{0}")]
    Workspace(String),

    #[error("答案无效：{0}")]
    InvalidAnswers(String),

    #[error("资产无效：{0}")]
    Asset(String),

    #[error("驱动不可用：{0}")]
    DriverUnavailable(String),

    #[error("音频转写不可用：{0}")]
    TranscriptionUnavailable(String),

    #[error("音频转写失败：{0}")]
    TranscriptionFailed(String),

    #[error("驱动超出截止时间")]
    Timeout,

    #[error("驱动退出码非零：{code:?}")]
    DriverFailed { code: Option<i32> },

    #[error("文件读写失败：{0}")]
    Io(#[from] std::io::Error),

    #[error("内部错误：{0}")]
    Internal(String),

    #[error("已取消")]
    Cancelled,
}

impl AgentError {
    /// `xxt.agent-pass/v1` 的稳定 `error_code`。
    pub fn error_code(&self) -> String {
        match self {
            Self::Config(_) => "ConfigInvalid".to_string(),
            Self::Port { error, .. } => error.code.clone(),
            Self::Workspace(_) | Self::Io(_) | Self::Internal(_) => "Internal".to_string(),
            Self::InvalidAnswers(_) => "ValidationFailed".to_string(),
            Self::Asset(_) => "InputMissing".to_string(),
            Self::DriverUnavailable(_) => "DriverUnavailable".to_string(),
            Self::TranscriptionUnavailable(_) => "TranscriptionUnavailable".to_string(),
            Self::TranscriptionFailed(_) => "TranscriptionFailed".to_string(),
            Self::Timeout => "Timeout".to_string(),
            Self::DriverFailed { .. } => "DriverFailed".to_string(),
            Self::Cancelled => "Cancelled".to_string(),
        }
    }

    /// 是否适合常驻循环稍后重试（仅限标记为可重试的端口错误）。
    pub fn is_transient(&self) -> bool {
        matches!(self, Self::Port { error, .. } if error.retryable)
    }

    /// 用已知秘密脱敏端口错误消息（错误码不变）。
    pub(crate) fn redact_secrets(mut self, secrets: &[&str]) -> Self {
        if let Self::Port { error, .. } = &mut self {
            error.message = redact(&error.message, secrets);
        }
        self
    }
}
