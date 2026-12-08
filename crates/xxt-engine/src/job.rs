//! 任务点的八态（D7）。表形状与 `jobs.state` 的 CHECK 约束一一对应，
//! `as_str`/`parse` 是数据库列的编解码，写在引擎里避免根 package 与 SQL 各写一份字面量。
//!
//! `JobRecord` 的字段名与 `jobs` 表同名列逐字一致（architecture.md §13.1，`docs/design/architecture.md:1281`），
//! 一行记录一对一落进一行表：B7 的 `CheckpointStore` 只做列搬运，不重排、不改名。
//! 表里的 `profile_id` 由调用方按账号分组，`last_error` 与两个时间戳不进记录（记录回答的是
//! 「这个任务点跑到哪」，不是「哪个账号的哪一行」）。serde 的 `snake_case` 与列字面量一致，
//! 同一份结构既是表行也是 checkpoint 的形状。

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum JobState {
    Queued,
    Running,
    Paused,
    Unconfirmed,
    Done,
    Failed,
    Dead,
    Skipped,
}

impl JobState {
    pub const ALL: [JobState; 8] = [
        JobState::Queued,
        JobState::Running,
        JobState::Paused,
        JobState::Unconfirmed,
        JobState::Done,
        JobState::Failed,
        JobState::Dead,
        JobState::Skipped,
    ];

    /// `jobs.state` 列的字面量。
    pub fn as_str(self) -> &'static str {
        match self {
            JobState::Queued => "queued",
            JobState::Running => "running",
            JobState::Paused => "paused",
            JobState::Unconfirmed => "unconfirmed",
            JobState::Done => "done",
            JobState::Failed => "failed",
            JobState::Dead => "dead",
            JobState::Skipped => "skipped",
        }
    }

    /// 从库里读回来。列有 CHECK 约束，读出不认识的值说明库被外部改过，返回 None。
    pub fn parse(raw: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|s| s.as_str() == raw)
    }
}

impl std::fmt::Display for JobState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// 任务点类型（`jobs.kind` 的 CHECK，`docs/design/architecture.md:1288`）。
/// 五值写在这里，根 package 不再抄一份。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum JobKind {
    Video,
    Audio,
    Document,
    Read,
    Quiz,
}

impl JobKind {
    pub const ALL: [JobKind; 5] = [
        JobKind::Video,
        JobKind::Audio,
        JobKind::Document,
        JobKind::Read,
        JobKind::Quiz,
    ];

    /// `jobs.kind` 列的字面量。
    pub fn as_str(self) -> &'static str {
        match self {
            JobKind::Video => "video",
            JobKind::Audio => "audio",
            JobKind::Document => "document",
            JobKind::Read => "read",
            JobKind::Quiz => "quiz",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|k| k.as_str() == raw)
    }
}

impl std::fmt::Display for JobKind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// 暂停的原因（`jobs.paused_reason`）。
///
/// 三个可落库的值 `captcha`、`manual`、`window` 与 `docs/design/architecture.md:1290` 的 CHECK
/// 逐字对应。`risk` 是 9010 的账号级暂停（`pool::RunOutcome`），只在内存与事件里用：风控信息
/// 留在 gate，`jobs` 不存第二份（`docs/design/architecture.md:1236`），写进这一列会被 CHECK 拒，
/// B7 的 store 实现要在 `transition` 之前把 `risk` 挡下来。再加一个可落库的值要重开迁移，
/// 所以「等外部答案」不占原因值：它由 `kind = quiz` 加上 `AnswerSource` 返回 `None` 共同判定，
/// 落 `manual`。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PausedReason {
    Captcha,
    Risk,
    Manual,
    Window,
}

impl PausedReason {
    pub fn as_str(self) -> &'static str {
        match self {
            PausedReason::Captcha => "captcha",
            PausedReason::Risk => "risk",
            PausedReason::Manual => "manual",
            PausedReason::Window => "window",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw {
            "captcha" => Some(PausedReason::Captcha),
            "risk" => Some(PausedReason::Risk),
            "manual" => Some(PausedReason::Manual),
            "window" => Some(PausedReason::Window),
            _ => None,
        }
    }
}

/// 执行器从库里读到的一行（恢复语义只读库重建，D7 §5.4）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct JobRecord {
    pub id: i64,
    pub course_id: String,
    pub course_name: String,
    pub knowledge_id: String,
    pub jobid: String,
    pub kind: JobKind,
    pub state: JobState,
    pub paused_reason: Option<PausedReason>,
    pub checkpoint_secs: u32,
    pub attempts: u32,
}
