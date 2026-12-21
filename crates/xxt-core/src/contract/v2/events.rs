//! 事件类型与负载（设计 §5.8）：Webhook 订阅、事件日志与 `xxt.event/v1` 共用同一组线上名称。
//!
//! 负载只放 id、状态、计数 / 类型摘要与下一步命令，不放题干、选项文本、cookie、答案、令牌。
//! 每种事件对应一个 `deny_unknown_fields` 的类型，内核写事件前按类型校验。

use std::collections::BTreeMap;

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::manifest::PauseKind;
use super::{ChallengePurpose, EventVersion, EventsVersion, NextStep};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
pub enum EventType {
    #[serde(rename = "run.waiting")]
    RunWaiting,
    #[serde(rename = "run.done")]
    RunDone,
    #[serde(rename = "run.failed")]
    RunFailed,
    #[serde(rename = "run.dead")]
    RunDead,
    #[serde(rename = "run.cancelled")]
    RunCancelled,
    #[serde(rename = "challenge.pending")]
    ChallengePending,
    #[serde(rename = "challenge.expired")]
    ChallengeExpired,
    #[serde(rename = "session.expired")]
    SessionExpired,
    #[serde(rename = "question.unsupported")]
    QuestionUnsupported,
    #[serde(rename = "study.claim_exhausted")]
    StudyClaimExhausted,
}

impl EventType {
    pub const ALL: [EventType; 10] = [
        EventType::RunWaiting,
        EventType::RunDone,
        EventType::RunFailed,
        EventType::RunDead,
        EventType::RunCancelled,
        EventType::ChallengePending,
        EventType::ChallengeExpired,
        EventType::SessionExpired,
        EventType::QuestionUnsupported,
        EventType::StudyClaimExhausted,
    ];

    pub const fn as_str(self) -> &'static str {
        match self {
            EventType::RunWaiting => "run.waiting",
            EventType::RunDone => "run.done",
            EventType::RunFailed => "run.failed",
            EventType::RunDead => "run.dead",
            EventType::RunCancelled => "run.cancelled",
            EventType::ChallengePending => "challenge.pending",
            EventType::ChallengeExpired => "challenge.expired",
            EventType::SessionExpired => "session.expired",
            EventType::QuestionUnsupported => "question.unsupported",
            EventType::StudyClaimExhausted => "study.claim_exhausted",
        }
    }

    /// 解析线上 / 库里的事件类型名；未知返回 `None`。
    pub fn parse(raw: &str) -> Option<Self> {
        Self::ALL.iter().copied().find(|kind| kind.as_str() == raw)
    }
}

/// `xxt.event/v1`：事件日志里的一条事件；HTTP `stream=1` 的 NDJSON 每行也是这个形状。
///
/// `data` 是入库时已按类型校验过的事件负载（不含题干、选项文本、cookie、答案、令牌）。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct EventRecord {
    pub schema_version: EventVersion,
    pub seq: i64,
    pub profile_id: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub run_id: Option<String>,
    #[serde(rename = "type")]
    pub event_type: EventType,
    pub created_at: i64,
    pub data: Value,
}

/// `xxt.events/v1`：`events wait` 返回的一页事件（设计 §5.8）。
///
/// 超时或无新事件时 `events` 为空数组；`next_cursor` 是继续等待的游标（新事件最大 seq，
/// 无新事件时是该 profile 当前最大 seq）。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct EventsPage {
    pub schema_version: EventsVersion,
    pub events: Vec<EventRecord>,
    pub next_cursor: i64,
}

/// `run.waiting` 的可选原因（`rejected` / `reconciled`）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum WaitingCause {
    Rejected,
    Reconciled,
}

/// `run.waiting` 负载：等待原因与可选 cause。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct RunWaitingData {
    pub reason: PauseKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cause: Option<WaitingCause>,
}

/// `run.done` / `run.failed` / `run.dead` / `run.cancelled` 负载：只放可选的下一步命令。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct RunEventData {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next: Option<NextStep>,
}

/// `challenge.pending` 负载：只放 challenge id、类型摘要与下一步命令；不放答案或题干。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ChallengePendingData {
    pub challenge_id: String,
    pub purpose: ChallengePurpose,
    pub kind: String,
    pub expires_at: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next: Option<NextStep>,
}

/// `challenge.expired` 负载。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ChallengeExpiredData {
    pub challenge_id: String,
    pub purpose: ChallengePurpose,
    pub kind: String,
}

/// `session.expired` 负载：只放可选的下一步命令（如重新登录）。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SessionExpiredData {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next: Option<NextStep>,
}

/// `question.unsupported` 负载：物化时每 run + 任务点一次。`qids` 至多 20 条。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct QuestionUnsupportedData {
    pub run_id: String,
    pub task_point_key: String,
    pub unsupported_count: u32,
    /// `raw_answer_type` 到题数的摘要；键是页面原值。
    pub raw_types: BTreeMap<String, u32>,
    pub qids: Vec<String>,
    pub truncated: bool,
}

/// `study.claim_exhausted` 负载：每任务点一次。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct StudyClaimExhaustedData {
    pub run_id: String,
    pub task_point_key: String,
    pub attempts: u32,
    pub limit: u32,
}
