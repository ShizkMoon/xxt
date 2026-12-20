use thiserror::Error;

use crate::engine::job::JobState;

#[derive(Debug, Error)]
pub enum EngineError {
    /// 非法状态转移。状态机是穷尽匹配，非法边返回它而不是 panic（architecture.md §5.3）。
    #[error("非法状态转移：{from} → {to}")]
    IllegalTransition { from: JobState, to: JobState },
    /// 实现方（根 package 的 store）报错。
    #[error("存储错误：{0}")]
    Store(String),
    /// 题库查询失败。
    #[error("题库错误：{0}")]
    Answer(String),
}
