//! xxt-engine：刷课与作业执行。
//!
//! 边界（D2）：不 import rusqlite/reqwest/clap/ratatui，不直接读写文件。
//! 与存储、题库、前端的耦合全部收在 `port` 的三个 trait 里，实现方在根 package。
//! 删掉这条反向 trait 边界会损失什么：引擎测试要么连真库要么连真网，8 态全路径测试
//! 失去可行性，daemon 与 CLI 各自长出第二套引擎（architecture.md §2.3）。
//!
//! M0 是空壳：状态、事件与端口契约先落定，执行器（`brush`）、pacing、worker 池随 M4 落地。

pub mod error;
pub mod event;
pub mod job;
pub mod port;

pub use error::EngineError;
pub use event::Event;
pub use job::{JobRecord, JobState, PausedReason};
pub use port::{Answer, AnswerQuery, AnswerSource, CheckpointStore, EventSink};
