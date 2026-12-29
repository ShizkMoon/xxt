//! 章节模型：章节树、节点、完成状态与条目。

use serde::Serialize;

use super::Progress;

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct ChapterNode {
    pub level: u8,
    pub text: String,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ChapterTree {
    pub progress: Option<Progress>,
    pub nodes: Vec<ChapterNode>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ChapterCompletion {
    Completed,
    Unfinished,
    Unknown,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct ChapterEntry {
    pub knowledge_id: String,
    pub completion: ChapterCompletion,
}
