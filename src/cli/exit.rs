//! 错误分类到退出码的唯一映射（D8，architecture.md §7）。
//!
//! 七类错误 + SIGINT。`main` 只在边界调用一次 `code()`；任何函数自己 `exit()` 都算重复。

use anyhow::Error;
use xxt_proto::error::ProtoError;

use crate::app::probe::ProbeHalt;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExitCode {
    Ok,
    /// 网络/端点改版/写结果不确定，都是「这次没成，但环境没坏」。
    Transport,
    /// 未登录或登录被拒。
    Auth,
    /// 9010 人机验证。
    Captcha,
    /// 风控标记。
    Risk,
    /// 上报到位但复查未通过。
    Unconfirmed,
    /// Ctrl+C：checkpoint 已落盘。
    Interrupted,
}

impl ExitCode {
    pub fn code(self) -> u8 {
        match self {
            ExitCode::Ok => 0,
            ExitCode::Transport => 1,
            ExitCode::Auth => 2,
            ExitCode::Captcha => 3,
            ExitCode::Risk => 4,
            ExitCode::Unconfirmed => 5,
            ExitCode::Interrupted => 130,
        }
    }

    /// 错误信封里的 `type`：与错误类同名，脚本按它分流。
    pub fn error_type(error: &Error) -> &'static str {
        // ProbeHalt 与退出码 3 同语义：信封 type 标 Captcha，脚本按 type 分流所见一致。
        if error.downcast_ref::<ProbeHalt>().is_some() {
            return "Captcha";
        }
        match error.downcast_ref::<ProtoError>() {
            Some(ProtoError::Transport(_)) => "Transport",
            Some(ProtoError::Auth | ProtoError::LoginRejected(_)) => "Auth",
            Some(ProtoError::Captcha) => "Captcha",
            Some(ProtoError::Risk(_)) => "Risk",
            Some(ProtoError::ParseDrift { .. }) => "ParseDrift",
            Some(ProtoError::UncertainWrite(_)) => "UncertainWrite",
            Some(ProtoError::Unconfirmed) => "Unconfirmed",
            None => "Internal",
        }
    }

    pub fn of(error: &Error) -> Self {
        // 探针停跑是根 package 自己的错误类型（写侧非 200 或响应含 9010），不在 ProtoError
        // 七类里。roadmap §3 与 D27 都把它定为退出码 3，不与 Transport 合并。
        if error.downcast_ref::<ProbeHalt>().is_some() {
            return ExitCode::Captcha;
        }
        match error.downcast_ref::<ProtoError>() {
            Some(ProtoError::Auth | ProtoError::LoginRejected(_)) => ExitCode::Auth,
            Some(ProtoError::Captcha) => ExitCode::Captcha,
            Some(ProtoError::Risk(_)) => ExitCode::Risk,
            Some(ProtoError::Unconfirmed) => ExitCode::Unconfirmed,
            // Transport / ParseDrift / UncertainWrite 与任何未分类错误都按「一般失败」退出。
            _ => ExitCode::Transport,
        }
    }
}

/// `{"ok":false,"error":{"type":…,"message":…}}`。`message` 用 Display：Auth 恰好是「未登录」。
///
/// 用带字段顺序的结构体而不是 `json!` 宏：`json!` 的 Object 是不保序的 map，
/// 输出会变成按字母排的 `{"error":…,"ok":…}`，与文档里的样子对不上。
pub fn envelope(error: &Error) -> ErrorEnvelope<'_> {
    ErrorEnvelope {
        ok: false,
        error: ErrorBody {
            r#type: ExitCode::error_type(error),
            message: format!("{error:#}"),
        },
    }
}

#[derive(Debug, serde::Serialize)]
pub struct ErrorEnvelope<'a> {
    pub ok: bool,
    pub error: ErrorBody<'a>,
}

#[derive(Debug, serde::Serialize)]
pub struct ErrorBody<'a> {
    pub r#type: &'a str,
    pub message: String,
}
