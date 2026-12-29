//! 题目模型：题干、选项、作答类型与响应状态。

use serde::Serialize;

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Question {
    pub number: u32,
    pub qid: String,
    pub kind: String,
    pub answer_type: String,
    pub stem: String,
    pub options: Vec<OptionItem>,
    pub response: Response,
    pub children: Vec<Question>,
    pub attachment: Option<Attachment>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct OptionItem {
    pub key: String,
    pub label: String,
    pub text: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Response {
    Choice,
    MultiChoice,
    FillBlank { blanks: Option<u32> },
    Judge,
    Text,
    Composite,
    Unsupported { raw_type: String },
}

impl Response {
    pub fn from_answer_type(raw: &str) -> Self {
        match raw.trim() {
            "0" => Self::Choice,
            "1" => Self::MultiChoice,
            "2" | "9" | "10" => Self::FillBlank { blanks: None },
            "3" => Self::Judge,
            "4" | "5" | "6" | "7" | "8" | "18" => Self::Text,
            "14" | "15" | "16" | "19" => Self::Composite,
            other => Self::Unsupported {
                raw_type: other.to_owned(),
            },
        }
    }
}

pub fn kind_name(raw: &str) -> Option<&'static str> {
    match raw.trim() {
        "0" => Some("单选题"),
        "1" => Some("多选题"),
        "2" => Some("填空题"),
        "3" => Some("判断题"),
        "4" => Some("简答题"),
        "6" => Some("论述题"),
        "8" => Some("其它题"),
        "9" => Some("编程题"),
        _ => None,
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Attachment {
    pub objectid: String,
    pub filename: String,
}
