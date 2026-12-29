//! 内核错误类型：稳定错误码、下一步动作与结构化 details。

use std::fmt;

use serde_json::Value;
pub use xxt_core::contract::v2::error::exit_code;
pub use xxt_core::contract::v2::{ErrorBody, ErrorCode, ErrorEnvelope, ErrorVersion, NextStep};

pub use xxt_core::contract::ErrorType as ErrorCategory;

#[derive(Debug, Clone, PartialEq)]
pub struct KernelError {
    code: ErrorCode,
    message: String,
    next: Option<NextStep>,
    details: Option<Value>,
}

impl KernelError {
    pub fn new(code: ErrorCode, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
            next: None,
            details: None,
        }
    }

    pub fn with_next(mut self, next: NextStep) -> Self {
        self.next = Some(next);
        self
    }

    pub fn with_details(mut self, details: Value) -> Self {
        self.details = Some(details);
        self
    }

    pub fn code(&self) -> ErrorCode {
        self.code
    }

    pub fn category(&self) -> ErrorCategory {
        self.code.category()
    }

    pub fn exit_code(&self) -> u8 {
        exit_code(self.category())
    }

    pub fn http_status(&self) -> u16 {
        self.code.http_status()
    }

    pub fn retryable(&self) -> bool {
        self.code.retryable()
    }

    pub fn retry_after_s(&self) -> Option<u32> {
        match &self.next {
            Some(NextStep::Retry { after_s }) => Some(*after_s),
            _ => None,
        }
    }

    pub fn message(&self) -> &str {
        &self.message
    }

    pub fn next(&self) -> Option<&NextStep> {
        self.next.as_ref()
    }

    pub fn details(&self) -> Option<&Value> {
        self.details.as_ref()
    }

    pub fn envelope(&self) -> ErrorEnvelope {
        ErrorEnvelope {
            schema_version: ErrorVersion,
            ok: false,
            error: ErrorBody {
                code: self.code,
                message: self.message.clone(),
                retryable: self.code.retryable(),
                next: self.next.clone(),
                details: self.details.clone(),
            },
        }
    }

    pub fn usage(message: impl Into<String>) -> Self {
        Self::new(ErrorCode::Usage, message)
    }

    pub fn invalid_args(message: impl Into<String>) -> Self {
        Self::new(ErrorCode::InvalidArgs, message).with_next(NextStep::Fix {
            hint: "按 `xxt schema <id>` 给出的输入 schema 检查参数".to_string(),
        })
    }

    pub fn unknown_command(id: &str) -> Self {
        Self::new(ErrorCode::UnknownCommand, format!("未知命令：{id}")).with_next(NextStep::Fix {
            hint: "运行 `xxt manifest` 查看全部命令".to_string(),
        })
    }

    pub fn profile_required(command: &str) -> Self {
        Self::new(
            ErrorCode::ProfileRequired,
            format!(
                "命令 {command} 需要 profile：用 --profile <name|id> 或 HTTP 头 X-XXT-Profile 指定"
            ),
        )
        .with_next(NextStep::Fix {
            hint: "给出 --profile 或 X-XXT-Profile".to_string(),
        })
    }

    pub fn internal(message: impl Into<String>) -> Self {
        Self::new(ErrorCode::Internal, message)
    }
}

impl fmt::Display for KernelError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: {}", self.code.as_str(), self.message)
    }
}

impl std::error::Error for KernelError {}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn every_error_code_is_unique_stable_and_maps_to_a_legacy_exit_code() {
        let mut names: Vec<&'static str> = ErrorCode::ALL.iter().map(|c| c.as_str()).collect();
        names.sort_unstable();
        names.dedup();
        assert_eq!(names.len(), ErrorCode::ALL.len(), "错误码字符串不得重复");
        let legacy_nonzero = [1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 130];
        for code in ErrorCode::ALL {
            assert_eq!(ErrorCode::parse(code.as_str()), Some(*code));
            let serialized = serde_json::to_string(code).unwrap();
            assert_eq!(serialized, format!("\"{}\"", code.as_str()));
            assert_eq!(
                serde_json::from_str::<ErrorCode>(&serialized).unwrap(),
                *code
            );
            assert!(
                legacy_nonzero.contains(&exit_code(code.category())),
                "{code:?} 退出码不在旧表"
            );
            assert!(
                (400..=599).contains(&code.http_status()),
                "{code:?} HTTP 状态非法"
            );
        }
    }
    #[test]
    fn retryable_is_limited_to_transport_and_rate_limits() {
        for code in ErrorCode::ALL {
            let expected = matches!(
                code,
                ErrorCode::Transport | ErrorCode::RateLimited | ErrorCode::RiskControl
            );
            assert_eq!(code.retryable(), expected, "{code:?}");
        }
        let err = KernelError::new(ErrorCode::WriteUnknown, "写结果不确定");
        assert!(!err.retryable(), "写不确定不得标记为可重试");
    }
    #[test]
    fn envelope_has_the_designed_fields_and_next_variants() {
        let err = KernelError::new(ErrorCode::RateLimited, "请求过于频繁")
            .with_next(NextStep::Retry { after_s: 30 });
        assert_eq!(err.retry_after_s(), Some(30));
        let value = serde_json::to_value(err.envelope()).unwrap();
        assert_eq!(value["schema_version"], "xxt.error/v1");
        assert_eq!(value["ok"], false);
        assert_eq!(value["error"]["code"], "RateLimited");
        assert_eq!(value["error"]["message"], "请求过于频繁");
        assert_eq!(value["error"]["retryable"], true);
        assert_eq!(
            value["error"]["next"],
            serde_json::json!({ "kind": "retry", "after_s": 30 })
        );
        assert!(value["error"].get("details").is_none(), "空 details 不出现");
        let fix = KernelError::new(ErrorCode::InvalidArgs, "缺少字段")
            .with_details(serde_json::json!([{ "path": "/n", "message": "缺必填" }]))
            .with_next(NextStep::Fix {
                hint: "补上 n".to_string(),
            });
        let value = serde_json::to_value(fix.envelope()).unwrap();
        assert_eq!(
            value["error"]["next"],
            serde_json::json!({ "kind": "fix", "hint": "补上 n" })
        );
        assert_eq!(value["error"]["details"][0]["path"], "/n");
        let command = KernelError::new(ErrorCode::ClaimExpired, "claim 已过期").with_next(
            NextStep::Command {
                command: vec!["study".into(), "claim".into()],
            },
        );
        assert_eq!(
            serde_json::to_value(command.envelope()).unwrap()["error"]["next"],
            serde_json::json!({ "kind": "command", "command": ["study", "claim"] })
        );
    }
}
