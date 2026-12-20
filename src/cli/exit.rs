//! 错误分类到退出码的唯一映射（architecture.md §11，D55）。
//!
//! 十二个码，十三个 `error.type`：`Usage` 与 `InputInvalid` 同为码 2。`ExitCode::spec` 是
//! 唯一一张 (type, 码) 表，`code()` 与 `error_type()` 都从它取。文件级只有这一处，但新增一个
//! `error.type` 要改六处：`contract::error` 的枚举、`ALL`、`as_str`，以及这里的 `ALL`、
//! `spec`、`From`。`spec` 与 `From` 互为逆映射，改一处忘另一处 `tests/exit_codes.rs` 会红。
//!
//! `main` 只在边界调用一次 `of()`；任何函数自己 `exit()` 都算重复。

use crate::proto::error::ProtoError;
use anyhow::Error;

use crate::app::probe::ProbeHalt;
use crate::contract::error::{ErrorBody, ErrorEnvelope, ErrorType};
use crate::contract::{ContractError, ErrorVersion};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExitCode {
    Ok,
    /// 网络、5xx、超时、内部错误。读请求已退避重试，写请求不重放。
    Transport,
    /// 参数不合法、缺必填旗标、未知子命令。
    Usage,
    /// answer-set / captcha-answer / artifact 校验失败。
    InputInvalid,
    /// 3xx 到登录页，登录态失效。
    Auth,
    /// 端点改版，字段缺失或形状变化。
    ParseDrift,
    /// 写结果不确定：落 pending，不重放。
    WriteUncertain,
    /// 课程名或作业序号命中多条。
    AmbiguousTarget,
    /// 多项部分失败：stdout 仍是完整对象，stderr 给清单。
    PartialResult,
    /// 平台侧挑战页，等人交答案。
    Captcha,
    /// 刷课 quiz 需要外部答案。
    WaitingExternalAnswer,
    /// 9010 命中且端点退避未到期。
    RiskControl,
    /// SIGINT / Ctrl+C：checkpoint 落盘后退出。
    Interrupted,
}

impl ExitCode {
    /// 全部变体，测试按它核对「十二个码、十三个 type」。
    pub const ALL: [ExitCode; 13] = [
        ExitCode::Ok,
        ExitCode::Transport,
        ExitCode::Usage,
        ExitCode::InputInvalid,
        ExitCode::Auth,
        ExitCode::ParseDrift,
        ExitCode::WriteUncertain,
        ExitCode::AmbiguousTarget,
        ExitCode::PartialResult,
        ExitCode::Captcha,
        ExitCode::WaitingExternalAnswer,
        ExitCode::RiskControl,
        ExitCode::Interrupted,
    ];

    /// (error.type, 退出码)。§11 的表逐行落地，只有这一处写死数值。
    fn spec(self) -> (ErrorType, u8) {
        match self {
            ExitCode::Ok => (ErrorType::Ok, 0),
            ExitCode::Transport => (ErrorType::Transport, 1),
            ExitCode::Usage => (ErrorType::Usage, 2),
            ExitCode::InputInvalid => (ErrorType::InputInvalid, 2),
            ExitCode::Auth => (ErrorType::Auth, 3),
            ExitCode::ParseDrift => (ErrorType::ParseDrift, 4),
            ExitCode::WriteUncertain => (ErrorType::WriteUncertain, 5),
            ExitCode::AmbiguousTarget => (ErrorType::AmbiguousTarget, 6),
            ExitCode::PartialResult => (ErrorType::PartialResult, 7),
            ExitCode::Captcha => (ErrorType::Captcha, 8),
            ExitCode::WaitingExternalAnswer => (ErrorType::WaitingExternalAnswer, 9),
            ExitCode::RiskControl => (ErrorType::RiskControl, 10),
            ExitCode::Interrupted => (ErrorType::Interrupted, 130),
        }
    }

    pub fn error_type(self) -> ErrorType {
        self.spec().0
    }

    pub fn code(self) -> u8 {
        self.spec().1
    }

    /// 一次 `anyhow` 链只看最外层能认出的那一类：本 crate 的 `ContractError` 优先，
    /// 其次是探针停跑，最后是协议层八类；都不认得就按一般失败（Transport, 1）。
    pub fn of(error: &Error) -> Self {
        if let Some(contract) = error.downcast_ref::<ContractError>() {
            return ExitCode::from(contract.error_type);
        }
        // 探针停跑是根 package 自己的错误类型（写侧非 200 或响应含 9010）。A3 把验证码
        // 端点化之后改这一支；在那之前它与 `ProtoError::Captcha` 同归码 8。
        if error.downcast_ref::<ProbeHalt>().is_some() {
            return ExitCode::Captcha;
        }
        match error.downcast_ref::<ProtoError>() {
            Some(ProtoError::Transport(_)) => ExitCode::Transport,
            Some(ProtoError::Auth | ProtoError::LoginRejected(_)) => ExitCode::Auth,
            Some(ProtoError::Captcha { .. }) => ExitCode::Captcha,
            Some(ProtoError::Risk { .. }) => ExitCode::RiskControl,
            Some(ProtoError::ParseDrift { .. }) => ExitCode::ParseDrift,
            // `Unconfirmed` 不再单独占一个码：它属于写侧的不确定，按 WriteUncertain 走。
            Some(ProtoError::UncertainWrite(_) | ProtoError::Unconfirmed) => {
                ExitCode::WriteUncertain
            }
            None => ExitCode::Transport,
        }
    }
}

/// `error.type` 到退出码的翻译。与 `spec` 互为逆映射，`tests/exit_codes.rs` 逐值断言。
impl From<ErrorType> for ExitCode {
    fn from(error_type: ErrorType) -> Self {
        match error_type {
            ErrorType::Ok => ExitCode::Ok,
            ErrorType::Transport => ExitCode::Transport,
            ErrorType::Usage => ExitCode::Usage,
            ErrorType::InputInvalid => ExitCode::InputInvalid,
            ErrorType::Auth => ExitCode::Auth,
            ErrorType::ParseDrift => ExitCode::ParseDrift,
            ErrorType::WriteUncertain => ExitCode::WriteUncertain,
            ErrorType::AmbiguousTarget => ExitCode::AmbiguousTarget,
            ErrorType::PartialResult => ExitCode::PartialResult,
            ErrorType::Captcha => ExitCode::Captcha,
            ErrorType::WaitingExternalAnswer => ExitCode::WaitingExternalAnswer,
            ErrorType::RiskControl => ExitCode::RiskControl,
            ErrorType::Interrupted => ExitCode::Interrupted,
        }
    }
}

/// 失败信封：五个必填字段（`schema_version`、`ok`、`error.type`、`error.code`、`error.message`），
/// `error.hint` 只在有下一步时出现。
pub fn envelope(error: &Error) -> ErrorEnvelope {
    let exit = ExitCode::of(error);
    ErrorEnvelope {
        schema_version: ErrorVersion,
        ok: false,
        error: ErrorBody {
            r#type: exit.error_type(),
            code: exit.code(),
            message: format!("{error:#}"),
            hint: error
                .downcast_ref::<ContractError>()
                .and_then(|contract| contract.hint.clone()),
        },
    }
}
