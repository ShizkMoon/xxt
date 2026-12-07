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
