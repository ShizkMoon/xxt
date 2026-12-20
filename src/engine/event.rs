//! 引擎事件。`EventSink` 的两个实现（进程内 broadcast、daemon 的 tracing 日志）
//! 消费同一套枚举，TUI 与 `brush watch` 因此看到同一份事实。

use crate::engine::job::PauseCause;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Event {
    /// 视频/音频类任务点推进一跳。
    Progress { job_id: i64, secs: u32, total: u32 },
    /// 服务端确认 `isPassed`。这是唯一的完成判据。
    Passed { job_id: i64 },
    /// 状态转移到 paused。captcha/risk/manual/window 四因共用这一条，`cause` 区分。
    ///
    /// 事件带的是运行时原因（含 `risk`），不是 `jobs.paused_reason` 的列值：9010 在库里落
    /// `manual`，看流水的调用方（TUI / `brush watch`）靠这里区出风控。
    Paused { job_id: i64, cause: PauseCause },
    /// 失败。`job_id` 为空表示账号级错误（登录失效等）。
    Error {
        job_id: Option<i64>,
        message: String,
    },
}
