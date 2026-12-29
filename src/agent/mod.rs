//! 本地解题执行器（`xxt agent run`）：通过 dispatcher 或远端 API 认领 quiz 并驱动子进程。
//!
//! 依赖方向：`agent` 只依赖内核配置 / TempRoot 与 `xxt-core` 契约，不直连学习通、不写数据库；
//! 命令调用与资产读取都经 [`AgentPort`] / [`CommandPort`]，本机与远程共用同一套 runner。

macro_rules! ojson {
    ($($tt:tt)*) => { serde_json::json!({ $($tt)* }) };
}
macro_rules! fail {
    ($e:expr $(,)?) => {
        return Err($e)
    };
}
mod driver;
mod error;
mod options;
mod port;
mod runner;
mod transcribe;
mod workspace;
pub use crate::kernel::config::AgentDriver;
pub use driver::{LEASE_MARGIN_SECS, PROMPT_MD, apply_minimal_env};
pub use error::{AgentError, PortError};
pub use options::{AgentOptions, DEFAULT_AGENT_POLL_INTERVAL};
pub use port::{
    AgentPort, BoxFuture, CommandPort, CommandPortAgent, LocalDispatcherPort, RemoteHttpPort,
    local_port, remote_port,
};
pub use runner::{AGENT_PASS_VERSION, AgentOutcome, AgentPass, AgentRunner};
pub use workspace::{
    AGENT_TASK_VERSION, ASSETS_DIR, AgentTask, AgentTaskAsset, MAX_ANSWERS_BYTES, TRANSCRIPTS_DIR,
    WorkspaceGuard,
};
