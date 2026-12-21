use serde::Serialize;

use super::asset::AssetRef;
use super::progress::Progress;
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
    /// 整页的媒体位置表，与题干/选项里的 `[asset:aN]` 一一对应。
    pub assets: Vec<AssetRef>,
}

/// 作业详情结果页（`mooc-ans/mooc2/work/task`）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct HwResultPage {
    pub title: String,
    pub declared_count: Option<u32>,
    /// 满分，规范化十进制字符串（`100`、`87.5`），不截断小数。
    pub full_score: Option<String>,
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
    pub full_score: Option<String>,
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

/// 一门课的作业列表（`mooc1/mooc2/work/list`）。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct HomeworkList {
    pub progress: Option<Progress>,
    pub items: Vec<HomeworkItem>,
}

/// 作业列表的一行。`url` 是条目 `data` 属性里的详情页地址，它自带独立签名，
/// 取详情不必再造一次；三件套（课程/班级/作业 id）供截止看板拼九键行。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct HomeworkItem {
    pub index: u32,
    pub title: String,
    pub status: String,
    pub url: String,
    pub course_id: String,
    pub class_id: String,
    pub work_id: String,
}

/// 作业详情页（`mooc-ans/mooc2/work/task`）上那几个标量。
///
/// 与 `HwResultPage` 的区别：这里不要求有题目块。未交的作业根本没有作答内容，
/// 但题量/满分/作答时间窗/得分照样在页面上，`hw info` 要的正是这几项。
/// 解析不到的字段是 `None`，不同题型页面结构有差异，尽力而为不报错。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct HomeworkMeta {
    pub title: Option<String>,
    pub question_count: Option<u32>,
    pub full_score: Option<u32>,
    /// 作答时间窗原文，形如 `06-21 18:51 至 07-01 18:51`，也可能只有开始时间。
    pub start_time: Option<String>,
    pub deadline: Option<String>,
    pub score: Option<String>,
}
