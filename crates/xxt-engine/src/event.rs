//! 引擎事件。`EventSink` 的两个实现（进程内 broadcast、daemon 的 tracing 日志）
//! 消费同一套枚举，TUI 与 `brush watch` 因此看到同一份事实。

use crate::job::PausedReason;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Event {
    /// 视频/音频类任务点推进一跳。
    Progress { job_id: i64, secs: u32, total: u32 },
    /// 服务端确认 `isPassed`。这是唯一的完成判据。
    Passed { job_id: i64 },
    /// 命中 9010，账号级暂停，等人工过验证码。
    Captcha { profile_id: i64 },
    /// 风控标记，暂停等人工。
    Risk { profile_id: i64 },
    /// 状态转移到 paused。
    Paused { job_id: i64, reason: PausedReason },
    /// 失败。`job_id` 为空表示账号级错误（登录失效等）。
    Error {
        job_id: Option<i64>,
        message: String,
    },
}
