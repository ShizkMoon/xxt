//! v2 内核错误：稳定错误码、类别、HTTP 状态与 CLI 退出码（设计 §5.6）。
//!
//! 错误码与映射表在 `xxt_core::contract::v2::error`（设计 §4.2：`xxt-core` 拥有错误与
//! 退出码映射）；这里只把一次失败的现场信息（message / next / details）收成 `KernelError`。
//! 退出码沿用冻结的旧表 12 个非零码，一致性由本模块测试守卫。
//! `message` 与 `details` 不得放密码、令牌、cookie、密钥等敏感材料。

use std::fmt;

use serde_json::Value;
pub use xxt_core::contract::v2::error::exit_code;
pub use xxt_core::contract::v2::{ErrorBody, ErrorCode, ErrorEnvelope, ErrorVersion, NextStep};

/// 旧表的错误类别（13 个 `error.type`），用于退出码映射。
pub use xxt_core::contract::ErrorType as ErrorCategory;

/// 一次命令失败的统一载体。构造后不可变；`code` 决定类别、HTTP 状态与可重试属性。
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

    /// CLI 退出码：12 个非零码之一（沿用冻结的旧表）。
    pub fn exit_code(&self) -> u8 {
        exit_code(self.category())
    }

    /// HTTP 状态码（设计 §5.6）。
    pub fn http_status(&self) -> u16 {
        self.code.http_status()
    }

    pub fn retryable(&self) -> bool {
        self.code.retryable()
    }

    /// `next` 为 `retry` 时的建议等待秒数，供 HTTP `Retry-After` 使用。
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

    /// 线上错误信封 `xxt.error/v1`。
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

    /// 用法错误（CLI 参数 / HTTP 请求形状）。
    pub fn usage(message: impl Into<String>) -> Self {
        Self::new(ErrorCode::Usage, message)
    }

    /// 参数 JSON 不符合命令输入 schema（类型、未知字段、越界）。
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
    use xxt_core::contract::ErrorType;

    #[test]
    fn exit_code_table_matches_frozen_legacy_mapping() {
        let frozen = [
            (ErrorType::Ok, 0u8),
            (ErrorType::Transport, 1),
            (ErrorType::Usage, 2),
            (ErrorType::InputInvalid, 2),
            (ErrorType::Auth, 3),
            (ErrorType::ParseDrift, 4),
            (ErrorType::WriteUncertain, 5),
            (ErrorType::AmbiguousTarget, 6),
            (ErrorType::PartialResult, 7),
            (ErrorType::Captcha, 8),
            (ErrorType::WaitingExternalAnswer, 9),
            (ErrorType::RiskControl, 10),
            (ErrorType::Interrupted, 130),
        ];
        assert_eq!(frozen.len(), ErrorType::ALL.len());
        for (category, code) in frozen {
            assert_eq!(
                exit_code(category),
                code,
                "{category:?} 的退出码必须保持冻结的旧表"
            );
            assert!(
                ErrorType::ALL.contains(&category),
                "{category:?} 不在 ErrorType::ALL 中"
            );
        }
        assert_eq!(exit_code(ErrorType::Ok), 0);
    }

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
            let exit = exit_code(code.category());
            assert!(
                legacy_nonzero.contains(&exit),
                "{code:?} 的退出码 {exit} 不在旧表里"
            );
            let status = code.http_status();
            assert!(
                (400..=599).contains(&status),
                "{code:?} 的 HTTP 状态 {status} 不合法"
            );
        }
    }

    #[test]
    fn http_status_follows_the_design_mapping() {
        let cases = [
            (ErrorCode::Usage, 400),
            (ErrorCode::InvalidArgs, 400),
            (ErrorCode::ProfileRequired, 400),
            (ErrorCode::ConfigInvalid, 400),
            (ErrorCode::Auth, 401),
            (ErrorCode::Forbidden, 403),
            (ErrorCode::UnknownCommand, 404),
            (ErrorCode::NotFound, 404),
            (ErrorCode::Conflict, 409),
            (ErrorCode::AmbiguousTarget, 409),
            (ErrorCode::ClaimExpired, 409),
            (ErrorCode::ClaimHeld, 409),
            (ErrorCode::RunBusy, 409),
            (ErrorCode::ValidationFailed, 422),
            (ErrorCode::InputMissing, 422),
            (ErrorCode::PhoneOnly, 422),
            (ErrorCode::LocationRequired, 422),
            (ErrorCode::BlobTooLarge, 422),
            (ErrorCode::BlobDigestMismatch, 422),
            (ErrorCode::RateLimited, 429),
            (ErrorCode::RiskControl, 429),
            (ErrorCode::Transport, 502),
            (ErrorCode::Internal, 500),
            (ErrorCode::Interrupted, 503),
        ];
        for (code, status) in cases {
            assert_eq!(code.http_status(), status, "{code:?}");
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
        let value = serde_json::to_value(command.envelope()).unwrap();
        assert_eq!(
            value["error"]["next"],
            serde_json::json!({ "kind": "command", "command": ["study", "claim"] })
        );
    }

    #[test]
    fn constructors_map_to_documented_status_and_exit_codes() {
        let unknown = KernelError::unknown_command("nope");
        assert_eq!(unknown.code(), ErrorCode::UnknownCommand);
        assert_eq!(unknown.http_status(), 404);
        assert_eq!(unknown.exit_code(), 2);
        assert!(matches!(unknown.next(), Some(NextStep::Fix { .. })));

        let profile = KernelError::profile_required("study.start");
        assert_eq!(profile.http_status(), 400);
        assert_eq!(profile.exit_code(), 2);

        let internal = KernelError::internal("磁盘写满");
        assert_eq!(internal.http_status(), 500);
        assert_eq!(internal.exit_code(), 1);
    }
}
