//! v2 通用控制包（设计 `ai-core-architecture-proposal.md` §5.5–§5.8、§6 行 19–21 / 26、§7.2、
//! §7.4、§11）：`run.status`、`run.resume`、`events.wait`、`temp.clean` 与隐藏 `__worker`。
//!
//! 这些命令由内核 / surface 提供，不隶属于某个学习能力包；放在 `packs::control` 作为统一
//! 注册与 helper 入口，复用 `kernel::{runs,events,temp,store}` 与各 pack 的执行器：
//! - `status`：单 run 读 `job-status`；不带 run 时给出该 profile 的分页 run 列表；
//! - `resume`：按设计只推进可恢复状态，调用 library / study / answer 的续跑函数；
//! - `events_wait`：游标回放 + 长轮询，保留窗口 7 天或最近若干行；
//! - `temp_clean`：按保护集清理固定 TempRoot，Agent 工作区固定 24 h TTL；
//! - `worker`：隐藏 `__worker <run-id>` 的库实现（租约 + 心跳 + 按 kind 调度）。

pub mod events_wait;
pub mod resume;
pub mod status;
pub mod temp_clean;
pub mod worker;

use crate::kernel::command::Command;

pub use events_wait::{
    wait_events, wait_events_with, EventsWaitArgs, EVENTS_PAGE_LIMIT, EVENTS_RETENTION_DAYS,
    EVENTS_RETENTION_ROWS, EVENTS_RETENTION_SECS, EVENTS_WAIT_DEFAULT_SECS, EVENTS_WAIT_MAX_SECS,
    EVENTS_WAIT_POLL_SECS,
};
pub use resume::{resume_run, RunResumeArgs};
pub use status::{run_status, RunStatusArgs};
pub use temp_clean::{parse_older_than, temp_clean, TempCleanArgs, DEFAULT_OLDER_THAN_SECS};
pub use worker::{
    run_worker, run_worker_with, spawn_detached_worker, KindExecutor, PackExecutor, WorkerOptions,
};

/// 控制包的 4 条命令（`run status` / `run resume` / `events wait` / `temp clean`）。
/// 隐藏 `__worker` 不进 manifest，由 CLI 直接调用 [`worker::run_worker`]。
pub fn commands() -> Vec<Box<dyn Command>> {
    vec![
        events_wait::command(),
        resume::command(),
        status::command(),
        temp_clean::command(),
    ]
}
