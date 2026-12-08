//! xxt 根 package：用例编排、SQLite store、CLI、凭据与 doctor。
//!
//! 依赖方向（architecture.md §1）：根 → engine → proto，反向无边。
//! 这里唯一被 proto/engine 反向调用的地方是四个 trait 的实现：`Transport`（replay）、
//! `CheckpointStore`/`EventSink`/`AnswerSource`（M4 起）。

pub mod app;
pub mod cli;
pub mod config;
pub mod contract;
pub mod creds;
pub mod doctor;
pub mod run;
pub mod store;

pub use config::Paths;
