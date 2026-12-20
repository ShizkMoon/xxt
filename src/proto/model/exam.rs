use serde::Serialize;

/// 考试结果页（`exam-ans/exam/test/look`）。
///
/// 交卷成功后服务端关闭作答，页面只留这些字段。考后是否有权看卷由 `viewable` 决定，
/// 它对应正文里的「本试卷考后不允许查看」。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ExamLookPage {
    /// 交卷状态文案，正常是「交卷成功」。
    pub status: String,
    pub answer_id: String,
    pub exam_relation_id: String,
    pub course_id: String,
    pub class_id: String,
    pub cpi: String,
    /// 得分；无权看卷时为空。
    pub score: Option<String>,
    pub student_name: Option<String>,
    pub student_no: Option<String>,
    pub received_at: Option<String>,
    pub submitted_at: Option<String>,
    pub duration_min: Option<u32>,
    pub submit_mode: Option<String>,
    pub viewable: bool,
}

/// 考试安排表（`examcode/examlist`）的一行。
///
/// 列序固定，取自表格各单元格（旧读侧 `parse_exam_rows` 的列序）：名称/时间/时长/
/// 考试状态/作答状态/分数/方式。时间列两形态：`2026-01-05 09:00 至 2026-01-05 11:00`
/// 或只有开始时间（此时 `end == start`）。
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
