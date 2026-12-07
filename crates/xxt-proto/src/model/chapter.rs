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
