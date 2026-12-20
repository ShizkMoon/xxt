//! 引擎的三个端口（D5）。定义在引擎，实现在根 package：
//! `CheckpointStore` 落在 SQLite store，`EventSink` 落在 broadcast 与 tracing，
//! `AnswerSource` 落在外部预载答案的读取端。引擎因此不需要 import 任何 IO crate。
//!
//! 三个 trait 都是同步的：唯一的实现是同步的 rusqlite 与内存答案表，单行 checkpoint 是
//! 微秒级事务；套上 async trait 只会给每跳加一个 await 点，阻塞的工作仍然阻塞。

use crate::engine::error::EngineError;
use crate::engine::event::Event;
use crate::engine::job::{JobRecord, JobState};
use crate::engine::state::TransitionCause;

/// 状态转移、checkpoint 与事务边界。
pub trait CheckpointStore: Send + Sync {
    /// 一次转移一条事务：要么转移已提交，要么没发生（D7 的崩溃自洽）。
    ///
    /// `cause` 同时决定这条边合法与否（`JobState::transition`）与 `jobs.paused_reason` 落什么值：
    /// `Some(Pause(cause))` 写 `cause.paused_reason()`（即 `PauseCause::persisted`，`risk` 在这里
    /// 变成 `manual`），两条恢复边把它清空，其余边必须传 `None`。因为类型上拿不到 `risk`，
    /// 这个端口没有任何一条路径能写出 `jobs.paused_reason` 的 CHECK 拒收的值。
    fn transition(
        &self,
        job_id: i64,
        to: JobState,
        cause: Option<TransitionCause>,
    ) -> Result<(), EngineError>;

    /// 单行 checkpoint，每跳一提交。`secs` 只回答「下次从哪继续」。
    fn checkpoint(&self, job_id: i64, secs: u32) -> Result<(), EngineError>;

    /// 认领或恢复前的一次读取。
    fn load(&self, job_id: i64) -> Result<JobRecord, EngineError>;

    /// running → failed 的一条事务：attempts 自增、last_error 落库，返回新的 attempts。
    ///
    /// attempts 必须跨崩溃存活，否则达 5 转 dead 的判据失效；它跟这条边同一个事务写，
    /// 单独一次 update 会让「行是 failed、attempts 没动」的中间态可被 kill -9 观察到。
    /// 只有这条路径加 attempts：orphan 复位不加（见 `crate::engine::orphan::recover_orphans`）。
    fn fail(&self, job_id: i64, message: &str) -> Result<u32, EngineError>;

    /// 某个账号下 state=running 的全部行。orphan 检测（`crate::engine::orphan`）的扫描入口。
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

/// 外部答案查询的输入（architecture.md §9.1）。
///
/// 键的用途分三种：`qid` 与 `options[].key` 是页面上的稳定标识，题库或预载答案按它们
/// 精确匹配；`stem`/`kind`/`answer_type` 给没有 qid 的老题库做兜底；`options[].label`
/// 是页面显示字母，只给人看，不参与匹配。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AnswerQuery<'a> {
    /// 题目 id。同一份作业里唯一，外部答案按它精确匹配。
    pub qid: &'a str,
    /// 题干纯文本（已去掉序号与题型括注）。
    pub stem: &'a str,
    /// 题型名：单选题 / 多选题 / 填空题 / 判断题 / 简答题……
    pub kind: &'a str,
    /// 题型码：页面上报用的那个整数，不做单选/多选以外的归一（题库按 0 与 1 区分）。
    ///
    /// 类型与契约的 `answer_type` 一致（`i64`，`crates/xxt-core/src/contract/question_set.rs:65`），也覆盖
    /// proto 的 `String` 能表示的每一个数字码。proto 侧 `Question.answer_type` 是页面
    /// `answertype` 隐藏域的原样字符串（`src/proto/model/question.rs:14`），
    /// 解析与桥接归 B1：数字串按 `i64` 传进来；非数字原码（proto 的
    /// `Response::Unsupported { raw_type }`）没有数值可传，B1 在桥接前就把它判成不可作答，
    /// 不进 `AnswerQuery`。引擎不接字符串，也不悄悄拿一个默认码顶替。
    pub answer_type: i64,
    /// 选项，按页面顺序；无选项的题型为空表。
    pub options: Vec<QueryOption<'a>>,
}

/// 一个选项：`key` 是提交用的值，`label` 是页面显示字母。
///
/// `key` 是 `div.answerBg > span.num_option` 的 `data` 属性，与契约的
/// `options[].key`（`crates/xxt-core/src/contract/question_set.rs:77`）与 proto 的 `OptionItem.key` 同义。
/// 外部答案里 choice 的值只与它比对：拿 `label` 去比，在 `randomOptions` 打开时会挑错选项
/// （`docs/design/architecture.md:458`）。
///
/// 两个字段必须同时给：`biz-final-quiz.html:735-747` 的 qid `406606706`，DOM 顺序与
/// `data` 是 C、D、A、B，显示字母是 A、B、C、D。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QueryOption<'a> {
    /// 提交用 key（`span.num_option` 的 `data`），不允许换成显示字母。
    pub key: &'a str,
    /// 页面显示字母。只给人看，不参与匹配，也不参与提交。
    pub label: &'a str,
}

/// 命中的外部答案。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Answer {
    /// 页面字段值：单选一个提交用 key，多选 key 升序，判断 `true`/`false`，填空逐空文本，
    /// 简答 HTML。不是「模型返回的文本」。
    ///
    /// 引擎原样交出，不重排、不改写；每个值是否落在 `AnswerQuery.options` 的 key 集合里
    /// 由答案集校验（B3）判定。
    pub values: Vec<String>,
    /// 命中来源，写进 `answer_cache.source`。
    pub source: String,
}

/// 外部答案端口。章节测验与作业共用。
///
/// 语义是「读外部预载的答案」，不是「查题库」：xxt 内部没有任何实现调用模型，也没有第二个
/// 答案来源。`lookup` 返回 `None` 表示这个 qid 没有预载答案，引擎据此把 quiz 任务点置
/// `paused(manual)` 等信息补上（architecture.md §9.2），而不是判失败。
pub trait AnswerSource: Send + Sync {
    fn lookup(&self, query: &AnswerQuery<'_>) -> Result<Option<Answer>, EngineError>;
}
