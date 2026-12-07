//! 任务点的八态（D7）。表形状与 `jobs.state` 的 CHECK 约束一一对应，
//! `as_str`/`parse` 是数据库列的编解码，写在引擎里避免根 package 与 SQL 各写一份字面量。

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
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

    pub fn is_terminal(self) -> bool {
        matches!(self, JobState::Done | JobState::Dead | JobState::Skipped)
    }
}

impl std::fmt::Display for JobState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// 暂停的四种原因（`jobs.paused_reason`）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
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
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JobRecord {
    pub id: i64,
    pub state: JobState,
    pub paused_reason: Option<PausedReason>,
    pub checkpoint_secs: u32,
    pub attempts: u32,
}
