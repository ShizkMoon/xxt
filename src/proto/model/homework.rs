//! 作业模型：作业页、成绩页、分节与结果题目。

use serde::Serialize;

use super::asset::AssetRef;
use super::progress::Progress;
use super::question::Question;

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct DoworkPage {
    pub title: String,
    pub action_url: String,
    pub declared_count: Option<u32>,
    pub full_score: Option<u32>,
    pub window: Option<String>,
    pub form_fields: usize,
    pub questions: Vec<Question>,
    pub assets: Vec<AssetRef>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct HwResultPage {
    pub title: String,
    pub declared_count: Option<u32>,
    pub full_score: Option<String>,
    pub window: Option<String>,
    pub score: Option<String>,
    pub sections: Vec<Section>,
    pub questions: Vec<ResultQuestion>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Section {
    pub title: String,
    pub count: Option<u32>,
    pub full_score: Option<String>,
}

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

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct HomeworkList {
    pub progress: Option<Progress>,
    pub items: Vec<HomeworkItem>,
}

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

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct HomeworkMeta {
    pub title: Option<String>,
    pub question_count: Option<u32>,
    pub full_score: Option<u32>,
    pub start_time: Option<String>,
    pub deadline: Option<String>,
    pub score: Option<String>,
}
