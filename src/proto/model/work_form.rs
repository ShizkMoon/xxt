//! 写侧协议类型：作答页 `#submitForm` 的表单形状、上传上下文、校验与提交的判定结果。

use serde::Serialize;

pub const SUBMIT_FIXED_FIELDS: [&str; 15] = [
    "courseId",
    "classId",
    "knowledgeid",
    "cpi",
    "workRelationId",
    "workAnswerId",
    "jobid",
    "standardEnc",
    "enc_work",
    "totalQuestionNum",
    "pyFlag",
    "answerwqbid",
    "mooc2",
    "randomOptions",
    "workTimesEnc",
];

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct FormField {
    pub name: String,
    pub value: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct AnswerSlot {
    pub qid: String,
    pub answer_type_field: String,
    pub answer_field: Option<String>,
    pub editor_fields: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SubmitForm {
    pub action_url: String,
    pub fields: Vec<FormField>,
    pub work_times_enc: String,
    pub page_enc: String,
    pub slots: Vec<AnswerSlot>,
}

impl SubmitForm {
    pub fn field(&self, name: &str) -> Option<&str> {
        self.fields
            .iter()
            .find(|field| field.name == name)
            .map(|field| field.value.as_str())
    }

    pub fn set_work_times_enc(&mut self, enc: &str) {
        self.work_times_enc = enc.to_owned();
        match self
            .fields
            .iter_mut()
            .find(|field| field.name == "workTimesEnc")
        {
            Some(field) => field.value = enc.to_owned(),
            None => self.fields.push(FormField {
                name: "workTimesEnc".to_owned(),
                value: enc.to_owned(),
            }),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct UploadContext {
    pub upload_enc: String,
    pub timestamp_ms: i64,
    pub user_id: String,
    pub upload_type: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub enum ValidationStatus {
    Ok,
    NeedCaptcha,
    AccountAbnormal,
    Warning,
    Skipped,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub enum SubmitOutcome {
    Accepted,
    BackToTask { back_url: String },
    Rejected { msg: String },
    Uncertain { reason: String },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct VerifyCodeOutcome {
    pub verified: bool,
    pub enc: Option<String>,
    pub msg: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct PromptPage {
    pub url: String,
    pub title: Option<String>,
}
