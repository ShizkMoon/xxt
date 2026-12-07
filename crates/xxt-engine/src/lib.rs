//! xxt-engine：刷课与作业执行。
//!
//! 边界（D2）：不 import rusqlite/reqwest/clap/ratatui，不直接读写文件。
//! 与存储、题库、前端的耦合全部收在 `port` 的三个 trait 里，实现方在根 package。
//! 删掉这条反向 trait 边界会损失什么：引擎测试要么连真库要么连真网，8 态全路径测试
//! 失去可行性，daemon 与 CLI 各自长出第二套引擎（architecture.md §2.3）。
//!
//! 已落地：状态与事件（`state`、`event`）、端口契约（`port`）、跳间隔与并发（`pacing`、
//! `pool`）、孤儿恢复（`orphan`）。执行器（`brush` 的 8 态推进）随 M4 落地。

pub mod error;
pub mod event;
pub mod job;
pub mod orphan;
pub mod pacing;
pub mod pool;
pub mod port;
pub mod state;

pub use error::EngineError;
pub use event::Event;
pub use job::{JobRecord, JobState, PausedReason};
pub use orphan::{find_orphans, recover_orphans};
pub use pool::{hop_wait, Clock, HopOutcome, Pool, PoolConfig, RunOutcome, SystemClock};
pub use port::{Answer, AnswerQuery, AnswerSource, CheckpointStore, EventSink};
pub use state::{after_failure, MAX_ATTEMPTS};
