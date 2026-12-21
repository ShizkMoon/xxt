//! v2 `study` pack 的认领、待答列表与暂停契约（设计 §5.3、§5.8、§6 行 13–18）。
//!
//! 这些类型只携带 run 标识、状态、计数、题型策略与题目集；不含答案正文、cookie、
//! objectid 或签名 URL。`claim_token` 只在认领响应里出现一次，`Debug` 打码。

use std::fmt;

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::job::JobStatus;
use super::question_set::QuestionSet;
use super::{AgentClaimVersion, StudyPauseVersion, StudyPendingVersion};

/// 自动认领被拦住的原因；`None` 表示当前可自动认领。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum BlockedReason {
    /// 题集含 v1 未启用题型（含 19 听力复合题）。
    Unsupported,
    /// 带音频的启用题，`[study] listening_auto=false` 禁止自动认领。
    ListeningAutoDisabled,
    /// 自动认领次数达到 `agent.max_attempts`。
    Exhausted,
}

impl BlockedReason {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Unsupported => "unsupported",
            Self::ListeningAutoDisabled => "listening_auto_disabled",
            Self::Exhausted => "exhausted",
        }
    }
}

/// `study.pending` 的一条等待项：一个 `waiting(answer)` 的 study run。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct PendingQuiz {
    pub run_id: String,
    pub task_point_key: String,
    pub question_set: QuestionSet,
    pub claimable: bool,
    #[serde(default)]
    pub blocked_reason: Option<BlockedReason>,
    pub auto_attempts: u32,
    pub auto_attempts_limit: u32,
    pub events_cursor: i64,
}

/// `xxt.study-pending/v1`：所有在等外部答案的 quiz。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct StudyPending {
    pub schema_version: StudyPendingVersion,
    pub runs: Vec<PendingQuiz>,
    pub events_cursor: i64,
}

/// 一次成功认领的内容。`claim_token` 明文只在此响应出现一次，库里只有哈希。
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Claim {
    pub run: String,
    #[schemars(extend("sensitive" = true))]
    pub claim_token: String,
    pub lease: u32,
    pub server_time: i64,
    pub lease_until: i64,
    pub auto_attempts: u32,
    pub auto_attempts_limit: u32,
    pub question_set: QuestionSet,
    pub answer_schema: Value,
}

impl fmt::Debug for Claim {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Claim")
            .field("run", &self.run)
            .field("claim_token", &"<redacted>")
            .field("lease", &self.lease)
            .field("server_time", &self.server_time)
            .field("lease_until", &self.lease_until)
            .field("auto_attempts", &self.auto_attempts)
            .field("auto_attempts_limit", &self.auto_attempts_limit)
            .field("question_set", &self.question_set)
            .field("answer_schema", &self.answer_schema)
            .finish()
    }
}

/// `xxt.agent-claim/v1`：认领结果；无可领时 `claim` 为 null，仍带 `events_cursor`。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct AgentClaim {
    pub schema_version: AgentClaimVersion,
    #[serde(default)]
    pub claim: Option<Claim>,
    pub events_cursor: i64,
}

/// `study.pause` 允许的原因：v1 只接受 `manual`；`window` 由 worker 自置 `not_before`。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum StudyPauseReason {
    Manual,
}

/// 不带 run 的 `study.pause`：一次暂停该 profile 的全部 study run。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct StudyPause {
    pub schema_version: StudyPauseVersion,
    pub runs: Vec<JobStatus>,
}

/// `study.pause` 的输出：带 run 返回 `xxt.job-status/v1`，不带 run 返回 `xxt.study-pause/v1`。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(untagged)]
pub enum StudyPauseOutput {
    Status(JobStatus),
    Paused(StudyPause),
}

/// `study.start` 的输出：同步推进到 quiz 停顿且无答案时给 `xxt.question-set/v1`，否则给
/// `xxt.job-status/v1`。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(untagged)]
pub enum StudyStartOutput {
    JobStatus(JobStatus),
    QuestionSet(QuestionSet),
}
