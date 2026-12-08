//! 任务点的八态（D7）。表形状与 `jobs.state` 的 CHECK 约束一一对应，
//! `as_str`/`parse` 是数据库列的编解码，写在引擎里避免根 package 与 SQL 各写一份字面量。
//!
//! `JobRecord` 的字段名与 `jobs` 表同名列逐字一致（architecture.md §13.1，`docs/design/architecture.md:1281`），
//! 一行记录一对一落进一行表：B7 的 `CheckpointStore` 只做列搬运，不重排、不改名。
//! 表里的 `profile_id` 由调用方按账号分组，`last_error` 与两个时间戳不进记录（记录回答的是
//! 「这个任务点跑到哪」，不是「哪个账号的哪一行」）。serde 的 `snake_case` 与列字面量一致，
//! 同一份结构既是表行也是 checkpoint 的形状。
//!
//! B7 实现 `CheckpointStore` 的落库规则（字段名与列名逐字一致，不做第二次翻译）：
//!
//! - `transition(.., Some(TransitionCause::Pause(cause)))`：`state = 'paused'`，
//!   `paused_reason = cause.persisted().as_str()`。不要自己 `match PauseCause`：9010 的
//!   `risk` 在这里落 `manual`，写 `'risk'` 会被 CHECK 拒。
//! - 两条恢复边与其余所有边：`TransitionCause::paused_reason()` 返回 None，`paused_reason` 写 NULL。
//! - 恢复（`load`）：这一列只有三个字面量。9010 暂停的行读回来是 `manual`，用
//!   `ManualRelease` 回 `queued`；退避是否到点问 gate 的 `rate_state`，`jobs` 不参与风控判断。
//!   `parse` 返回 None 说明库被外部改过，按 `EngineError::Store` 报错，不要猜一个原因。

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

/// `jobs.paused_reason` 列的可落库集合（`docs/design/architecture.md:1290`、
/// `src/store/schema.rs:188`）。
///
/// 这三个值是这一列的全集。`risk` 不在里面：9010 的证据留在 gate 的 `rate_state`，
/// `jobs` 不存第二份（architecture.md §12.4）。库里确实有过 `risk` 行，v5 迁移把它们
/// 改写成 `manual`（`src/store/schema.rs:200`），引擎侧的同一条映射是
/// `PauseCause::persisted`，两处口径一致。
///
/// 两个不变量：`state = 'paused'` 的行这一列非 NULL，NULL 只出现在非 paused 行；
/// `parse` 只认三个字面量，读到别的值说明库被外部改过，返回 None。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PausedReason {
    Captcha,
    Manual,
    Window,
}

impl PausedReason {
    pub const ALL: [PausedReason; 3] = [
        PausedReason::Captcha,
        PausedReason::Manual,
        PausedReason::Window,
    ];

    /// `jobs.paused_reason` 列的字面量。
    pub fn as_str(self) -> &'static str {
        match self {
            PausedReason::Captcha => "captcha",
            PausedReason::Manual => "manual",
            PausedReason::Window => "window",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|r| r.as_str() == raw)
    }
}

/// 一次暂停的运行时原因：比可落库的 `PausedReason` 多一个 `risk`（9010 的账号级暂停，
/// `pool::RunOutcome::AccountPaused`）。
///
/// 这个类型没有 serde 派生，也没有 `parse`：它进不了 `JobRecord` 的 JSON，也进不了
/// `jobs` 行，要落库只能过 `persisted`。拆掉这层会损失什么：`PausedReason` 重新带上
/// `Risk`，`serde_json::to_string(&JobRecord)` 就能产出 `"paused_reason":"risk"`，
/// `jobs.paused_reason` 的 CHECK 退回运行期才炸的约束，而不再是类型上不可表达。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum PauseCause {
    Captcha,
    Risk,
    Manual,
    Window,
}

impl PauseCause {
    pub const ALL: [PauseCause; 4] = [
        PauseCause::Captcha,
        PauseCause::Risk,
        PauseCause::Manual,
        PauseCause::Window,
    ];

    /// 落 `jobs.paused_reason` 的值。`risk` 落 `manual`：行只回答「这个任务点等人处理」，
    /// 风控的退避与解除在 `rate_state`（§12.4），迁移把旧的 `risk` 行改成 `manual` 也是同一读法。
    /// 「等外部答案」同样落 `manual`，由 `kind = quiz` 加上 `AnswerSource` 返回 `None` 判定。
    pub fn persisted(self) -> PausedReason {
        match self {
            PauseCause::Captcha => PausedReason::Captcha,
            PauseCause::Manual | PauseCause::Risk => PausedReason::Manual,
            PauseCause::Window => PausedReason::Window,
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
    /// `jobs.paused_reason`：`state = 'paused'` 时非空，其余状态为 NULL。
    pub paused_reason: Option<PausedReason>,
    pub checkpoint_secs: u32,
    pub attempts: u32,
}
