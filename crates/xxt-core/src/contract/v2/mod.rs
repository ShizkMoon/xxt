//! v2 命令面契约（设计 `ai-core-architecture-proposal.md` §5.6）：manifest、schema 与错误信封。
//!
//! v1 契约已删除；这里的类型只服务 v2 内核与 surface。旧错误类别 `ErrorType` 定义在
//! `error`，由 `contract` 根 re-export 供内核映射退出码。schema 版本字符串按设计保持
//! `xxt.*/v1`。所有 JSON Schema 由 `schemars` 从这些类型派生，不手写第二份。

pub mod account;
pub mod answer_set;
pub mod asset_manifest;
pub mod challenge;
pub mod checkin;
pub mod diagnostic;
pub mod error;
pub mod events;
pub mod job;
pub mod library;
pub mod manifest;
pub mod question_set;
pub mod result;
pub mod schema;
pub mod study;
pub mod write;

use std::borrow::Cow;
use std::fmt;

use schemars::{json_schema, JsonSchema, Schema, SchemaGenerator};
use serde::de::{Deserializer, Error as DeError, Visitor};
use serde::Serialize;
use serde::{Deserialize, Serializer};

pub use account::{
    AccountGateStatus, AccountProbeStatus, AccountProfileStatus, AccountRunStatus, AccountStatus,
};
pub use answer_set::{
    answer_schema, answer_set_digest, validate_answers, validate_plain_text, Answer, AnswerError,
    AnswerResponse, AnswerSet, BlankAnswer, ChoiceAnswer, CompositeAnswer, CompositeChildAnswer,
    FillBlankAnswer, JudgeAnswer, MultiChoiceAnswer, PlainTextError, TextAnswer, ValidatedAnswer,
    MAX_ANSWER_TEXT_CHARS,
};
pub use asset_manifest::{
    AssetManifest, AssetStats, AssetStatus, ManifestAsset, ManifestSource, MaterializeOutput,
};
pub use challenge::{
    ChallengeAsset, ChallengeList, ChallengePayload, ChallengePending, ChallengePurpose,
    ChallengeResponse, ChallengeResult, ChallengeState, ReadOutput, SolverAnswer, SolverAsset,
    SolverRequest,
};
pub use checkin::{
    CheckinActivity, CheckinAnswer, CheckinAnswerStatus, CheckinKind, CheckinList, CheckinLocation,
};
pub use diagnostic::{Diagnostic, DiagnosticCheck};
pub use error::{ErrorBody, ErrorCode, ErrorEnvelope, ErrorType, NextStep};
pub use events::{EventRecord, EventType, EventsPage};
pub use job::{CheckpointSummary, JobStatus, RunKind, RunList, RunState, RunStatusOutput};
pub use library::{
    ChapterNodeView, CourseDetail, CourseList, CoursePlan, CourseRow, CourseTally, CourseTaskPoint,
    HomeworkDetail, HomeworkList, HomeworkListRow, HomeworkResult, HomeworkResultOption,
    HomeworkResultQuestion, HomeworkResultSection, ListView, MaterialList, MaterialRow,
    ProgressView,
};
pub use manifest::{Effect, Manifest, ManifestCommand, PauseKind, SchemaPart, SchemaRef, Scope};
pub use question_set::{
    candidate_for_raw_answer_type, canonical_json, composite_children_supported,
    is_enabled_raw_answer_type, max_blank_marker, normalize_response, question_set_digest,
    response_kind_for_raw_answer_type, unsupported_summary, valid_blank_slots, AssetRole,
    BlankSlot, ContentFormat, Question, QuestionAsset, QuestionOption, QuestionResponse,
    QuestionSet, TextMode, UnsupportedCandidate, UnsupportedSummary, ENABLED_RAW_ANSWER_TYPES,
    MAX_BLANK_SLOTS, MAX_UNSUPPORTED_QIDS, RAW_ANSWER_TYPE_MISSING,
};
pub use result::{
    AccountLoginOutput, CommandResult, ProfileSummary, SessionSummary, TempCleanData,
};
pub use schema::SchemaDoc;
pub use study::{
    AgentClaim, BlockedReason, Claim, PendingQuiz, StudyPause, StudyPauseOutput, StudyPauseReason,
    StudyPending, StudyStartOutput,
};
pub use write::{
    WriteIntentStateView, WriteMode, WriteOutput, WritePreview, WriteQuestionSummary,
    WriteRequestSummary, WriteResult, WriteStatus, WriteTarget, WriteVerification,
    WriteVerificationState,
};

/// 只认一个固定字符串的版本字段：反序列化拒收别的版本号，JSON Schema 是 `const`。
macro_rules! fixed_version {
    ($name:ident, $text:literal) => {
        #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
        pub struct $name;

        impl $name {
            pub const AS_STR: &'static str = $text;
        }

        impl Serialize for $name {
            fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
            where
                S: Serializer,
            {
                serializer.serialize_str($text)
            }
        }

        impl<'de> Deserialize<'de> for $name {
            fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
            where
                D: Deserializer<'de>,
            {
                struct OnlyThisVersion;

                impl Visitor<'_> for OnlyThisVersion {
                    type Value = $name;

                    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                        write!(f, "\"{}\"", $text)
                    }

                    fn visit_str<E>(self, value: &str) -> Result<Self::Value, E>
                    where
                        E: DeError,
                    {
                        if value == $text {
                            Ok($name)
                        } else {
                            Err(E::invalid_value(serde::de::Unexpected::Str(value), &self))
                        }
                    }
                }

                deserializer.deserialize_str(OnlyThisVersion)
            }
        }

        impl JsonSchema for $name {
            fn inline_schema() -> bool {
                true
            }

            fn schema_name() -> Cow<'static, str> {
                stringify!($name).into()
            }

            fn schema_id() -> Cow<'static, str> {
                concat!(module_path!(), "::", stringify!($name)).into()
            }

            fn json_schema(_generator: &mut SchemaGenerator) -> Schema {
                json_schema!({ "type": "string", "const": $text })
            }
        }
    };
}

fixed_version!(ManifestVersion, "xxt.manifest/v1");
fixed_version!(SchemaDocVersion, "xxt.schema/v1");
fixed_version!(ErrorVersion, "xxt.error/v1");
fixed_version!(ChallengeVersion, "xxt.challenge/v1");
fixed_version!(ChallengeListVersion, "xxt.challenge-list/v1");
fixed_version!(ChallengeResultVersion, "xxt.challenge-result/v1");
fixed_version!(SolverRequestVersion, "xxt.solver-request/v1");
fixed_version!(SolverAnswerVersion, "xxt.solver-answer/v1");
fixed_version!(ResultVersion, "xxt.result/v1");
fixed_version!(EventsVersion, "xxt.events/v1");
fixed_version!(EventVersion, "xxt.event/v1");
fixed_version!(RunListVersion, "xxt.run-list/v1");
fixed_version!(AccountStatusVersion, "xxt.account-status/v1");
fixed_version!(DiagnosticVersion, "xxt.diagnostic/v1");
fixed_version!(JobStatusVersion, "xxt.job-status/v1");
fixed_version!(QuestionSetVersion, "xxt.question-set/v1");
fixed_version!(AnswerSetVersion, "xxt.answer-set/v1");
fixed_version!(CourseListVersion, "xxt.course-list/v1");
fixed_version!(CourseDetailVersion, "xxt.course-detail/v1");
fixed_version!(MaterialListVersion, "xxt.material-list/v1");
fixed_version!(HomeworkListVersion, "xxt.homework-list/v1");
fixed_version!(HomeworkDetailVersion, "xxt.homework-detail/v1");
fixed_version!(HomeworkResultVersion, "xxt.homework-result/v1");
fixed_version!(WritePreviewVersion, "xxt.write-preview/v1");
fixed_version!(WriteResultVersion, "xxt.write-result/v1");
fixed_version!(AssetManifestVersion, "xxt.asset-manifest/v1");
fixed_version!(StudyPendingVersion, "xxt.study-pending/v1");
fixed_version!(AgentClaimVersion, "xxt.agent-claim/v1");
fixed_version!(StudyPauseVersion, "xxt.study-pause/v1");
fixed_version!(CheckinListVersion, "xxt.checkin-list/v1");
fixed_version!(CheckinAnswerVersion, "xxt.checkin-answer/v1");
fixed_version!(CheckinLocationVersion, "xxt.checkin-location/v1");
