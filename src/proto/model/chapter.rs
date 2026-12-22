use serde::Serialize;

use super::Progress;

/// 章节树里的一个节点。`level` 0 = 一级章，1 = 二级小节（小节文本里带任务点状态）。
/// 层级用数字而不是嵌套结构：旧命令面 `chapters --json` 的 `nodes` 就是平铺的
/// `[{level,text}]`，TUI 也只按 level 缩进，树形结构没有任何消费者。
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct ChapterNode {
    pub level: u8,
    pub text: String,
}

/// 章节页解析结果。`progress` 为 None 表示页面没给「已完成任务点: N/M」。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ChapterTree {
    pub progress: Option<Progress>,
    pub nodes: Vec<ChapterNode>,
}

/// 章节完成状态。只从页面明确标记推断；缺少标记或标记冲突时保持 `Unknown`，
/// 调用方必须按全量扫描处理，禁止猜测「已完成」。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ChapterCompletion {
    /// 明确已完成且没有任何未完成/待学标记。
    Completed,
    /// 明确存在未完成、待学、暂未开放等标记（即使同时出现已完成图标也不跳过）。
    Unfinished,
    /// 页面没有给出可判定的状态标记。
    Unknown,
}

/// 带 `knowledgeid` 的章节目录条目；顺序与页面 `toOld(...)` 顺序一致。
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct ChapterEntry {
    pub knowledge_id: String,
    pub completion: ChapterCompletion,
}
