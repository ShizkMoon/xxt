//! `xxt.job-status/v1`（设计 §5.1、§5.8、§6）：durable run 的状态输出。
//!
//! 只暴露可安全公开的字段：run 的标识与状态、等待原因、`not_before`、checkpoint 的字节摘要
//! （绝不输出 checkpoint 内容）、结果与事件游标。`result` 为存储的 JSON 值（例如物化
//! manifest）；没有结果时省略该字段。

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::manifest::PauseKind;
use super::{JobStatusVersion, RunListVersion};

/// `runs.kind`：三种 durable 执行。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum RunKind {
    Study,
    Submit,
    Materialize,
}

impl RunKind {
    pub const ALL: [RunKind; 3] = [RunKind::Study, RunKind::Submit, RunKind::Materialize];

    pub const fn as_str(self) -> &'static str {
        match self {
            RunKind::Study => "study",
            RunKind::Submit => "submit",
            RunKind::Materialize => "materialize",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        Self::ALL.iter().copied().find(|kind| kind.as_str() == raw)
    }
}

/// `runs.state`：六态机。`running` / `waiting` 占活跃唯一索引，其余为终态（`failed` 允许
/// `run resume` 对 `WriteUnknown` 做只读回查后转 `done` / `waiting(answer)`）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum RunState {
    Running,
    Waiting,
    Done,
    Failed,
    Dead,
    Cancelled,
}

impl RunState {
    pub const ALL: [RunState; 6] = [
        RunState::Running,
        RunState::Waiting,
        RunState::Done,
        RunState::Failed,
        RunState::Dead,
        RunState::Cancelled,
    ];

    pub const fn as_str(self) -> &'static str {
        match self {
            RunState::Running => "running",
            RunState::Waiting => "waiting",
            RunState::Done => "done",
            RunState::Failed => "failed",
            RunState::Dead => "dead",
            RunState::Cancelled => "cancelled",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        Self::ALL
            .iter()
            .copied()
            .find(|state| state.as_str() == raw)
    }

    /// 是否占用 `runs_active` 部分唯一索引。
    pub const fn is_active(self) -> bool {
        matches!(self, RunState::Running | RunState::Waiting)
    }

    /// `done` / `failed` / `dead` / `cancelled` 不再由普通状态迁移离开（`failed` 的
    /// `WriteUnknown` 回查走专用 helper）。
    pub const fn is_terminal(self) -> bool {
        !self.is_active()
    }
}

/// checkpoint 的安全摘要：只给存储 JSON 的字节数，不输出任何内容或键名。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CheckpointSummary {
    pub bytes: u64,
}

/// `xxt.job-status/v1`：`run status` / `run resume` / durable 命令的通用输出。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct JobStatus {
    pub schema_version: JobStatusVersion,
    pub run_id: String,
    pub kind: RunKind,
    pub state: RunState,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub waiting_reason: Option<PauseKind>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub not_before: Option<i64>,
    pub progress: CheckpointSummary,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub result: Option<Value>,
    pub attempts: u32,
    pub events_cursor: i64,
    pub created_at: i64,
    pub updated_at: i64,
}

/// `xxt.run-list/v1`：`run status` 不带 run 时的分页列表（设计 §5.6 窗口）。
///
/// 行是完整的 [`JobStatus`]（同一 schema，不另造行类型）；按最近更新倒序，每页最多 50 行，
/// 续页用不透明的 `next_cursor`。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct RunList {
    pub schema_version: RunListVersion,
    pub runs: Vec<JobStatus>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_cursor: Option<String>,
}

/// `run.status` 的输出：给 run id 时是单个 `xxt.job-status/v1`，否则是 `xxt.run-list/v1`。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(untagged)]
pub enum RunStatusOutput {
    Run(JobStatus),
    List(RunList),
}
