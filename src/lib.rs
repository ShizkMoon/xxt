//! xxt 根 package：用例编排、SQLite store、CLI、凭据与 doctor。
//!
//! 依赖方向：根 → `xxt-core`；协议与引擎实现收在 `proto` / `engine` 模块里，
//! 反向只通过 trait 注入（`Transport`、`CheckpointStore`/`EventSink`/`AnswerSource`）。

pub mod app;
pub mod chaoxing;
pub mod cli;
pub mod config;
pub mod contract;
pub mod creds;
pub mod doctor;
pub mod engine;
pub mod kernel;
pub mod packs;
pub mod proto;
pub mod run;
pub mod store;

pub use config::Paths;
