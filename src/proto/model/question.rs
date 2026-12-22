use serde::Serialize;

/// 一道题的公共形状：作答页与结果页共用。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Question {
    /// 页面内序号，从 1 开始（`aria-label="题目 1."` 的顺序，不是题号）。
    pub number: u32,
    /// 题目的 data/itemId，提交与对答案都以它为准。组合题子题这里放页面 `itemId`
    /// （uuid），不是数字 qid。
    pub qid: String,
    /// 页面上的题型名（`typeName`）：单选题 / 简答题 / 其它。
    pub kind: String,
    /// 题型的数字代码（`answertype` 隐藏域）：0 单选、1 多选、2 填空、3 判断、4 简答……
    pub answer_type: String,
    /// 题干纯文本，空白折叠；媒体位置是 `[asset:aN]`，填空位置是 `【n】`。
    pub stem: String,
    pub options: Vec<OptionItem>,
    /// `answer_type` 映射出的作答形态。表外的码进 `unsupported`，保留原码。
    pub response: Response,
    /// `answer_type` 为 14/15/16/19 组合题时的子题；其它题型是空数组。
    pub children: Vec<Question>,
    /// 题干里的附件入口（`iframe.attach-iframe`）。位置与出处见 `assets`，
    /// 这里留 `filename`：`assets` 只记 objectid，丢掉它调用方就不知道该交哪个文件。
    pub attachment: Option<Attachment>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct OptionItem {
    /// 提交用的值：`span.num_option` 的 `data` 属性。`randomOptions` 打开时它与
    /// 显示字母不同，提交和题库匹配都得用它。
    pub key: String,
    /// 页面显示的字母。
    pub label: String,
    pub text: String,
}

/// 七种作答形态。`type` 是稳定标签；`raw_type` 只在 `unsupported` 上出现。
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
    /// `answertype` 隐藏域的码 → 作答形态。表外的码（11/13/17/20/21/22/24/26 等）
    /// 留 `raw_type`，不压成 `text`：压平之后调用方分不出「简答」和「不认识」。
    /// 2/9/10 共用多空填空（页面 JS `tiankongsize` + `answerEditor` 循环）；
    /// 4/5/6/7/8/18 共用富文本编辑器；14/15/16/19 共用 `reading_answer` 子题结构。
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

/// 题型码 → 页面题型名。组合题子题只有 `qtype` 属性，不带 `typeName`，题型名只能
/// 从码反查（`C:/Repos/xuexitong-submit/xuexitong_submit/pages.py:26-29`）。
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
