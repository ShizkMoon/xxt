//! 八态状态机：10 条合法边（architecture.md §5.3，D7）。
//!
//! 矩阵就是下面 `transition` 的 match 表本身，穷尽匹配。非法边返回
//! `IllegalTransition` 而不是 panic：状态行来自数据库，人工改库与旧版本残留都可能造出
//! 非法转移，引擎要做的是报错停下，不是把进程打崩。
//!
//! 三条刻意堵死的边：paused 不能直接回 running（必须先 queued，让 worker 重新认领时
//! 重读 checkpoint 与 attempts）；unconfirmed 不能直接回 running（复查由 queued 重入
//! 触发，路径唯一）；done/dead/skipped 无出边（终态，避免状态被悄悄改写）。

use crate::error::EngineError;
use crate::job::JobState;

/// 失败上限。attempts 达到 5 转 dead，未达则退避重排回 queued（D7）。
pub const MAX_ATTEMPTS: u32 = 5;

/// Failed 之后的落点：未达上限回 queued 等退避重排，达上限进 dead。
pub fn after_failure(attempts: u32) -> JobState {
    if attempts < MAX_ATTEMPTS {
        JobState::Queued
    } else {
        JobState::Dead
    }
}

impl JobState {
    /// 全部 10 条合法边，顺序与 §5.3 矩阵一致。`transition` 必须与它逐条对应。
    pub const LEGAL_EDGES: [(JobState, JobState); 10] = [
        (JobState::Queued, JobState::Running),
        (JobState::Queued, JobState::Skipped),
        (JobState::Running, JobState::Paused),
        (JobState::Running, JobState::Unconfirmed),
        (JobState::Running, JobState::Done),
        (JobState::Running, JobState::Failed),
        (JobState::Paused, JobState::Queued),
        (JobState::Unconfirmed, JobState::Queued),
        (JobState::Failed, JobState::Queued),
        (JobState::Failed, JobState::Dead),
    ];

    /// 一次状态转移。返回新状态，非法边返回 `IllegalTransition`。
    ///
    /// 自环也算非法：转移只走矩阵里的边，重复写同一状态说明调用方逻辑出错。
    pub fn transition(self, to: JobState) -> Result<JobState, EngineError> {
        match (self, to) {
            (JobState::Queued, JobState::Running)
            | (JobState::Queued, JobState::Skipped)
            | (JobState::Running, JobState::Paused)
            | (JobState::Running, JobState::Unconfirmed)
            | (JobState::Running, JobState::Done)
            | (JobState::Running, JobState::Failed)
            | (JobState::Paused, JobState::Queued)
            | (JobState::Unconfirmed, JobState::Queued)
            | (JobState::Failed, JobState::Queued)
            | (JobState::Failed, JobState::Dead) => Ok(to),
            _ => Err(EngineError::IllegalTransition { from: self, to }),
        }
    }

    /// 矩阵查询，不产生错误：判断一条边是否合法。
    pub fn can_transition_to(self, to: JobState) -> bool {
        Self::LEGAL_EDGES.contains(&(self, to))
    }
}
