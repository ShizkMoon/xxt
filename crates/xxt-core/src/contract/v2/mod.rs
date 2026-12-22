//! v2 命令面契约（设计 `ai-core-architecture-proposal.md` §5.6）：manifest、schema 与错误信封。
//!
//! v1 契约已删除；`ErrorType` 定义在 `error` 并由 `contract` 根 re-export 供内核映射退出码。
//! schema 版本字符串保持 `xxt.*/v1`；JSON Schema 全部由 `schemars` 从这些类型派生。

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
use serde::{Deserialize, Serialize, Serializer};

pub use account::{
    AccountGateStatus, AccountProbeStatus, AccountProfileStatus, AccountRunStatus, AccountStatus,
};
pub use answer_set::{
    answer_schema, answer_set_digest, parse_artifact_source, recheck_validated_artifact,
    recheck_validated_artifact_with, validate_answers, validate_answers_with, validate_artifact,
    validate_artifact_with, validate_plain_text, Answer, AnswerError, AnswerResponse, AnswerSet,
    Artifact, ArtifactContent, ArtifactKind, ArtifactPathError, ArtifactResolveError,
    ArtifactResolver, ArtifactSource, BlankAnswer, ChoiceAnswer, CompositeAnswer,
    CompositeChildAnswer, FillBlankAnswer, JudgeAnswer, LocalArtifactResolver, MultiChoiceAnswer,
    PlainTextError, TextAnswer, ValidatedAnswer, ValidatedArtifact, MAX_ANSWER_TEXT_CHARS,
    MAX_ARTIFACT_BYTES,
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
    ($($name:ident = $text:literal;)*) => {
        $(
            #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)] pub struct $name;
            impl $name { pub const AS_STR: &'static str = $text; }
            impl Serialize for $name { fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> { serializer.serialize_str($text) } }
            impl<'de> Deserialize<'de> for $name {
                fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
                    struct OnlyThisVersion;
                    impl Visitor<'_> for OnlyThisVersion {
                        type Value = $name;
                        fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result { write!(f, "\"{}\"", $text) }
                        fn visit_str<E: DeError>(self, value: &str) -> Result<Self::Value, E> { if value == $text { Ok($name) } else { Err(E::invalid_value(serde::de::Unexpected::Str(value), &self)) } }
                    }
                    deserializer.deserialize_str(OnlyThisVersion)
                }
            }
            impl JsonSchema for $name {
                fn inline_schema() -> bool { true }
                fn schema_name() -> Cow<'static, str> { stringify!($name).into() }
                fn schema_id() -> Cow<'static, str> { concat!(module_path!(), "::", stringify!($name)).into() }
                fn json_schema(_generator: &mut SchemaGenerator) -> Schema { json_schema!({ "type": "string", "const": $text }) }
            }
        )*
    };
}

fixed_version! {
    ManifestVersion = "xxt.manifest/v1"; SchemaDocVersion = "xxt.schema/v1"; ErrorVersion = "xxt.error/v1";
    ChallengeVersion = "xxt.challenge/v1"; ChallengeListVersion = "xxt.challenge-list/v1"; ChallengeResultVersion = "xxt.challenge-result/v1";
    SolverRequestVersion = "xxt.solver-request/v1"; SolverAnswerVersion = "xxt.solver-answer/v1"; ResultVersion = "xxt.result/v1";
    EventsVersion = "xxt.events/v1"; EventVersion = "xxt.event/v1"; RunListVersion = "xxt.run-list/v1";
    AccountStatusVersion = "xxt.account-status/v1"; DiagnosticVersion = "xxt.diagnostic/v1"; JobStatusVersion = "xxt.job-status/v1";
    QuestionSetVersion = "xxt.question-set/v1"; AnswerSetVersion = "xxt.answer-set/v1"; CourseListVersion = "xxt.course-list/v1";
    CourseDetailVersion = "xxt.course-detail/v1"; MaterialListVersion = "xxt.material-list/v1"; HomeworkListVersion = "xxt.homework-list/v1";
    HomeworkDetailVersion = "xxt.homework-detail/v1"; HomeworkResultVersion = "xxt.homework-result/v1"; WritePreviewVersion = "xxt.write-preview/v1";
    WriteResultVersion = "xxt.write-result/v1"; AssetManifestVersion = "xxt.asset-manifest/v1"; StudyPendingVersion = "xxt.study-pending/v1";
    AgentClaimVersion = "xxt.agent-claim/v1"; StudyPauseVersion = "xxt.study-pause/v1"; CheckinListVersion = "xxt.checkin-list/v1";
    CheckinAnswerVersion = "xxt.checkin-answer/v1"; CheckinLocationVersion = "xxt.checkin-location/v1";
}

/// 线上枚举样板：按给定 `wire` 字符串序列化，可选生成 `ALL` / `as_str` / `parse`。
macro_rules! wire_enum {
    (plain $($rest:tt)*) => { wire_enum!(@def $($rest)*); };
    (str $($rest:tt)*) => { wire_enum!(@def $($rest)*); wire_enum!(@str $($rest)*); };
    (all $($rest:tt)*) => { wire_enum!(@def $($rest)*); wire_enum!(@all $($rest)*); wire_enum!(@str $($rest)*); };
    (all_parse $($rest:tt)*) => { wire_enum!(@def $($rest)*); wire_enum!(@all $($rest)*); wire_enum!(@str $($rest)*); wire_enum!(@parse $($rest)*); };
    (slice_parse $($rest:tt)*) => { wire_enum!(@def $($rest)*); wire_enum!(@slice $($rest)*); wire_enum!(@str $($rest)*); wire_enum!(@parse $($rest)*); };
    (@def $(#[$meta:meta])* $vis:vis enum $name:ident { $($(#[$vmeta:meta])* $variant:ident => $wire:literal),* $(,)? }) => { $(#[$meta])* $vis enum $name { $($(#[$vmeta])* #[serde(rename = $wire)] $variant),* } };
    (@str $(#[$meta:meta])* $vis:vis enum $name:ident { $($(#[$vmeta:meta])* $variant:ident => $wire:literal),* $(,)? }) => { impl $name { pub const fn as_str(self) -> &'static str { match self { $(Self::$variant => $wire),* } } } };
    (@all $(#[$meta:meta])* $vis:vis enum $name:ident { $($(#[$vmeta:meta])* $variant:ident => $wire:literal),* $(,)? }) => { impl $name { pub const ALL: [Self; [$(stringify!($variant)),*].len()] = [$(Self::$variant),*]; } };
    (@slice $(#[$meta:meta])* $vis:vis enum $name:ident { $($(#[$vmeta:meta])* $variant:ident => $wire:literal),* $(,)? }) => { impl $name { pub const ALL: &'static [Self] = &[$(Self::$variant),*]; } };
    (@parse $(#[$meta:meta])* $vis:vis enum $name:ident { $($(#[$vmeta:meta])* $variant:ident => $wire:literal),* $(,)? }) => { impl $name { pub fn parse(raw: &str) -> Option<Self> { Self::ALL.iter().copied().find(|value| value.as_str() == raw) } } };
}

pub(crate) use wire_enum;
