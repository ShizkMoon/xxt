//! 事件类型（设计 §5.8）：Webhook 订阅与事件日志共用同一组线上名称。

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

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
}
