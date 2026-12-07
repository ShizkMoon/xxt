use serde::Serialize;

/// 一道题的公共形状：作答页与结果页共用。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Question {
    /// 页面内序号，从 1 开始（`aria-label="题目 1."` 的顺序，不是题号）。
    pub number: u32,
    /// 题目的 data/itemId，提交与对答案都以它为准。
    pub qid: String,
    /// 页面上的题型名（`typeName`）：单选题 / 简答题 / 其它。
    pub kind: String,
    /// 题型的数字代码（`answertype` 隐藏域）：0 单选、1 多选、2 填空、3 判断、4 简答……
    pub answer_type: String,
    pub stem: String,
    pub options: Vec<OptionItem>,
    /// 题干里的附件（`iframe.attach-iframe`）。大作业类题目靠它定位要交的文件。
    pub attachment: Option<Attachment>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct OptionItem {
    /// 选择项字母。判断题这类没有字母的选项留空串。
    pub letter: String,
    pub text: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Attachment {
    pub objectid: String,
    pub filename: String,
}
