//! 考试模型：考试列表页与行项目。

use serde::Serialize;

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ExamLookPage {
    pub status: String,
    pub answer_id: String,
    pub exam_relation_id: String,
    pub course_id: String,
    pub class_id: String,
    pub cpi: String,
    pub score: Option<String>,
    pub student_name: Option<String>,
    pub student_no: Option<String>,
    pub received_at: Option<String>,
    pub submitted_at: Option<String>,
    pub duration_min: Option<u32>,
    pub submit_mode: Option<String>,
    pub viewable: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct ExamRow {
    pub name: String,
    pub start: super::civil::DateTime,
    pub end: super::civil::DateTime,
    #[serde(rename = "durationMin")]
    pub duration_min: String,
    pub status: String,
    pub answer: String,
    pub score: String,
    pub mode: String,
}
