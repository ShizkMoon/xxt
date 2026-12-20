//! 八态状态机：10 条合法边（architecture.md §5.3，D7）。
//!
//! 矩阵就是下面 `transition` 的 match 表本身，穷尽匹配。非法边返回
//! `IllegalTransition` 而不是 panic：状态行来自数据库，人工改库与旧版本残留都可能造出
//! 非法转移，引擎要做的是报错停下，不是把进程打崩。
//!
//! 三条刻意堵死的边：paused 不能直接回 running（必须先 queued，让 worker 重新认领时
//! 重读 checkpoint 与 attempts）；unconfirmed 不能直接回 running（复查由 queued 重入
//! 触发，路径唯一）；done/dead/skipped 无出边（终态，避免状态被悄悄改写）。
//!
//! 矩阵里有两条边共用同一对 (from, to)：paused → queued 既可能是 `study answer` 写进答案后
//! 恢复，也可能是 `study resume` 人工解除。两者落库后是同一行（`state = queued`、
//! `paused_reason` 清空），`PauseCause` 因此分不开它们：一行 paused(manual) 既可能等答案，
//! 也可能等人解除。恢复后的动作确实不同（前者带新答案重认领，后者不带），所以
//! `TransitionCause` 把这两条边分开，不合成一条带参数的边。

use crate::engine::error::EngineError;
use crate::engine::job::{JobState, PauseCause, PausedReason};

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

/// 一次转移的触发因。只在矩阵里需要它的边上给值：
///
/// - `running → paused` 带暂停原因，`Pause` 的原因决定 `jobs.paused_reason` 落什么。
/// - `paused → queued` 带是哪一个恢复，`AnswerWritten` 与 `ManualRelease` 是两条边。
///
/// 原因的类型是运行时的 `PauseCause`（四个值，含 `risk`），而 `paused_reason()` 交出去的是
/// 可落库的 `PausedReason`（三个值）：9010 的 `risk` 在 `PauseCause::persisted` 里落 `manual`。
/// 命中 quiz 任务点、`AnswerSource` 又没有预载答案时走 `Pause(Manual)`；等外部答案不新增
/// 原因值（architecture.md §9.3）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TransitionCause {
    /// `running → paused`：暂停原因。
    Pause(PauseCause),
    /// `paused → queued`：`study answer` 把答案写进答案表后恢复。
    AnswerWritten,
    /// `paused → queued`：`study resume` 人工解除，不带新答案（窗口、人工放行等）。
    ManualRelease,
}

impl TransitionCause {
    /// 这条转移要落到 `jobs.paused_reason` 的值。恢复边把它清空。
    ///
    /// 返回类型是可落库的 `PausedReason`：`PauseCause::Risk` 在这里变成 `Manual`，所以这条
    /// 返回值不存在写进 CHECK 会被拒的值。
    pub fn paused_reason(self) -> Option<PausedReason> {
        match self {
            TransitionCause::Pause(cause) => Some(cause.persisted()),
            TransitionCause::AnswerWritten | TransitionCause::ManualRelease => None,
        }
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
    /// `cause` 只在 `running → paused` 与 `paused → queued` 两条（对）边上给值；在别的边上
    /// 带原因算非法转移，因为那说明调用方把自己认为的因写到了不相干的边上。
    pub fn transition(
        self,
        to: JobState,
        cause: Option<TransitionCause>,
    ) -> Result<JobState, EngineError> {
        match (self, to, cause) {
            (JobState::Queued, JobState::Running, None)
            | (JobState::Queued, JobState::Skipped, None)
            | (JobState::Running, JobState::Unconfirmed, None)
            | (JobState::Running, JobState::Done, None)
            | (JobState::Running, JobState::Failed, None)
            | (JobState::Unconfirmed, JobState::Queued, None)
            | (JobState::Failed, JobState::Queued, None)
            | (JobState::Failed, JobState::Dead, None) => Ok(to),
            (JobState::Running, JobState::Paused, Some(TransitionCause::Pause(_))) => Ok(to),
            // 两条 paused → queued 边：写入答案后恢复。
            (JobState::Paused, JobState::Queued, Some(TransitionCause::AnswerWritten)) => Ok(to),
            // 人工解除，不带新答案。
            (JobState::Paused, JobState::Queued, Some(TransitionCause::ManualRelease)) => Ok(to),
            _ => Err(EngineError::IllegalTransition { from: self, to }),
        }
    }

    /// 矩阵查询，不产生错误：判断这对 (from, to) 是否在 10 条边里。
    ///
    /// 它只回答 pair 层面。`paused → queued` 还要求一个 `TransitionCause`，单看 pair 不够。
    pub fn can_transition_to(self, to: JobState) -> bool {
        Self::LEGAL_EDGES.contains(&(self, to))
    }
}
