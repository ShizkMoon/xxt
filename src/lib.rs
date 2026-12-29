//! xxt 根 package：v2 内核、协议层、能力包、CLI 与本地服务。
//!
//! 依赖方向：根 → `xxt-core`；`kernel` 提供配置、存储、错误、命令注册/分发、CAS 与
//! TempRoot；`proto` 与 `chaoxing` 是学习通协议层与平台适配；`packs` 实现能力包命令；
//! `cli` / `serve` / `agent` 是命令面与本地服务面。

#![deny(unsafe_code)]
#![deny(unsafe_op_in_unsafe_fn)]
#![allow(clippy::nonstandard_macro_braces)]

pub mod agent;
pub mod chaoxing;
pub mod cli;
pub mod control;
pub mod kernel;
pub mod mcp;
pub mod packs;
pub mod proto;
pub mod serve;
pub mod services;

/// 全部 manifest 命令：六个能力包与控制面。
pub fn commands() -> Vec<Box<dyn kernel::command::Command>> {
    let mut commands = packs::commands();
    commands.extend(control::commands());
    commands
}
