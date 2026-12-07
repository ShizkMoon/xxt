use serde::Serialize;

use super::question::Question;

/// 作答页（`mooc-ans/mooc2/work/dowork`）。
///
/// `action_url` 是 `submitForm` 的 action。没有表单的页面（预览、已截止、只看结果）
/// 解析不成本类型，调用方应先按 `ReadOnlyWork` 处理——M2 的写侧再补这个分支。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct DoworkPage {
    pub title: String,
    pub action_url: String,
    /// 页面声明的题量（`题量: N`），用于和实际解析出的题数对账。
    pub declared_count: Option<u32>,
    /// 满分（`满分: N`）。
    pub full_score: Option<u32>,
    /// 作答时间窗：`11-30 11:21 至 11-30 11:42`，或 `作答开始时间: 11-16 11:25`。
    pub window: Option<String>,
    /// 表单内带 name 的控件数。提交 payload 的顺序与条数就是它，漂移从这里先看出来。
    pub form_fields: usize,
    pub questions: Vec<Question>,
}

/// 作业详情结果页（`mooc-ans/mooc2/work/task`）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct HwResultPage {
    pub title: String,
    pub declared_count: Option<u32>,
    pub full_score: Option<u32>,
    pub window: Option<String>,
    /// 智能分析给出的得分，字符串保留页面原样（`65.1`）。
    pub score: Option<String>,
    pub sections: Vec<Section>,
    pub questions: Vec<ResultQuestion>,
}

/// 结果页的分区标题（`一. 单选题（共23题，100分）`）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Section {
    pub title: String,
    pub count: Option<u32>,
    pub full_score: Option<u32>,
}

/// 结果页的一道题：我的答案、正确答案、得分。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ResultQuestion {
    pub number: u32,
    pub qid: String,
    pub kind: String,
    pub stem: String,
    pub options: Vec<super::question::OptionItem>,
    pub my_answer: Option<String>,
    pub correct_answer: Option<String>,
    pub score: Option<String>,
}
