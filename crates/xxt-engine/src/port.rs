//! 引擎的三个端口（D5）。定义在引擎，实现在根 package：
//! `CheckpointStore` 落在 SQLite store，`EventSink` 落在 broadcast 与 tracing，
//! `AnswerSource` 落在题库 answerer。引擎因此不需要 import 任何 IO crate。
//!
//! 三个 trait 都是同步的：唯一的实现是同步的 rusqlite 与内存题库，单行 checkpoint 是
//! 微秒级事务；套上 async trait 只会给每跳加一个 await 点，阻塞的工作仍然阻塞。

use crate::error::EngineError;
use crate::event::Event;
use crate::job::{JobRecord, JobState, PausedReason};

/// 状态转移、checkpoint 与事务边界。
pub trait CheckpointStore: Send + Sync {
    /// 一次转移一条事务：要么转移已提交，要么没发生（D7 的崩溃自洽）。
    fn transition(
        &self,
        job_id: i64,
        to: JobState,
        paused_reason: Option<PausedReason>,
    ) -> Result<(), EngineError>;

    /// 单行 checkpoint，每跳一提交。`secs` 只回答「下次从哪继续」。
    fn checkpoint(&self, job_id: i64, secs: u32) -> Result<(), EngineError>;

    /// 认领或恢复前的一次读取。
    fn load(&self, job_id: i64) -> Result<JobRecord, EngineError>;
}

/// 事件发布。
pub trait EventSink: Send + Sync {
    fn publish(&self, event: Event);
}

/// 题库查询的输入。
#[derive(Debug, Clone, Copy)]
pub struct AnswerQuery<'a> {
    /// 题干纯文本（已去掉序号与题型括注）。
    pub stem: &'a str,
    /// 题型名：单选题 / 多选题 / 填空题 / 判断题 / 简答题……
    pub kind: &'a str,
    /// 选项文本，按页面顺序；无选项的题型为空。
    pub options: &'a [String],
}

/// 题库命中结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Answer {
    /// 答案值：选择题是选项字母，填空/简答是逐空文本。
    pub values: Vec<String>,
    /// 命中来源，写进 `answer_cache.source`。
    pub source: String,
}

/// 题库端口。章节测验与作业共用。
pub trait AnswerSource: Send + Sync {
    fn lookup(&self, query: &AnswerQuery<'_>) -> Result<Option<Answer>, EngineError>;
}
