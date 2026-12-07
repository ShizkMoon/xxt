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

    /// running → failed 的一条事务：attempts 自增、last_error 落库，返回新的 attempts。
    ///
    /// attempts 必须跨崩溃存活，否则达 5 转 dead 的判据失效；它跟这条边同一个事务写，
    /// 单独一次 update 会让「行是 failed、attempts 没动」的中间态可被 kill -9 观察到。
    fn fail(&self, job_id: i64, message: &str) -> Result<u32, EngineError>;

    /// 某个账号下 state=running 的全部行。orphan 检测（`crate::orphan`）的扫描入口。
    fn running(&self, profile_id: i64) -> Result<Vec<JobRecord>, EngineError>;

    /// 把无活进程持有的 running 行置回 queued，返回改了几行。
    ///
    /// 这不是状态机的一条边：§5.3 的 10 条边里没有 running→queued。它是恢复期的修复写，
    /// 与 D22 的 `brush plan --retry` 同类——矩阵管引擎的转移，修复路径单独存在。
    fn reset_orphans(&self, job_ids: &[i64]) -> Result<usize, EngineError>;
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
