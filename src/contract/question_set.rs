//! `xxt.question-set/v1`（architecture.md §5）。
//!
//! `Target` 与 `AssetSource` 被 asset-manifest、answer-set、write-preview 复用：四份 schema
//! 里的 target 逐字段相等，类型也只能有一份，否则「逐字段比较」会变成四份比较器。

use serde::de::{Deserializer, Error as DeError};
use serde::{Deserialize, Serialize};

use super::{nonzero_u32, required_nullable, QuestionSetVersion};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TargetKind {
    Homework,
    Exam,
    StudyQuiz,
}

/// 作业/考试/任务点的身份。answer-set 必须逐字段回贴，任一字段不等即拒收。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Target {
    pub kind: TargetKind,
    pub course_id: String,
    pub course_name: String,
    pub clazz_id: String,
    /// 键必填，值可为 null。
    #[serde(deserialize_with = "required_nullable")]
    pub work_id: Option<String>,
    #[serde(deserialize_with = "required_nullable")]
    pub exam_id: Option<String>,
    #[serde(deserialize_with = "required_nullable")]
    pub job_id: Option<String>,
    #[serde(deserialize_with = "required_nullable")]
    pub index: Option<i64>,
    pub title: String,
}

/// v1 只有一个取值；将来加 Markdown 时新开 `..._v2`，不在 v1 里加字段。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ContentFormat {
    #[serde(rename = "plain_text_asset_refs_v1")]
    PlainTextAssetRefsV1,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct QuestionSet {
    pub schema_version: QuestionSetVersion,
    pub target: Target,
    pub content_format: ContentFormat,
    pub questions: Vec<Question>,
    pub assets: Vec<AssetRef>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Question {
    pub qid: String,
    #[serde(deserialize_with = "nonzero_u32")]
    pub number: u32,
    pub kind: String,
    /// 平台 `answertype` 隐藏域的原始数字码，不归一化。
    #[serde(deserialize_with = "nonnegative_i64")]
    pub answer_type: i64,
    pub stem: String,
    pub options: Vec<QuestionOption>,
    pub response: Response,
    pub children: Vec<ChildQuestion>,
}

/// 选项。`key` 与 `label` 必须同时给：`randomOptions` 打开时 DOM 顺序、`data`、显示字母三者
/// 可以两两错位，只给一个字段调用方一定拿错。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct QuestionOption {
    pub key: String,
    pub label: String,
    pub text: String,
}

/// 组合题子题。子题不允许再嵌套 `children`，所以这里是另一个结构体而不是 `Question`。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ChildQuestion {
    pub id: String,
    #[serde(deserialize_with = "nonzero_u32")]
    pub number: u32,
    pub kind: String,
    #[serde(deserialize_with = "nonnegative_i64")]
    pub answer_type: i64,
    pub stem: String,
    pub options: Vec<QuestionOption>,
    pub response: ChildResponse,
}

/// 归一化作答形态（architecture.md §5.3）。`unsupported` 保留原码，不压成 `text`。
///
/// 无字段的形态写成 `Choice {}` 而不是 `Choice`：内部 tag 的单元变体不接受 `deny_unknown_fields`，
/// 多给一个键会被静静丢掉；空结构体变体才能把这些键报成错误。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum Response {
    Choice {},
    MultiChoice {},
    FillBlank {
        /// 页面已知空数时给整数，未知给 null。键必填，值可为 null。
        #[serde(deserialize_with = "required_nullable")]
        blanks: Option<u32>,
    },
    Judge {},
    Text {},
    Composite {},
    Unsupported {
        #[serde(deserialize_with = "raw_type_digits")]
        raw_type: String,
    },
}

/// 子题的作答形态：不允许 `composite` 与 `unsupported`。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum ChildResponse {
    Choice {},
    MultiChoice {},
    FillBlank {
        /// 键必填，值可为 null。
        #[serde(deserialize_with = "required_nullable")]
        blanks: Option<u32>,
    },
    Judge {},
    Text {},
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AssetRole {
    StemImage,
    OptionImage,
    Audio,
    Video,
    Attachment,
    Instructions,
    Captcha,
    Other,
}

/// 两套 id 体系不能合并：题干附件是 32 位 hex 的 `objectid`，资料区是整数 `data_id`。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum AssetSource {
    Objectid { objectid: String },
    DirectUrl { url: String },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AssetStatus {
    Referenced,
}

/// question-set 阶段的 asset：不给 `path`、`bytes`、`sha256` 的实际值，因为物化还没发生。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssetRef {
    pub id: String,
    pub qid: String,
    #[serde(deserialize_with = "required_nullable")]
    pub child_id: Option<String>,
    pub role: AssetRole,
    #[serde(deserialize_with = "required_nullable")]
    pub option_key: Option<String>,
    pub source: AssetSource,
    #[serde(deserialize_with = "required_nullable")]
    pub filename: Option<String>,
    #[serde(deserialize_with = "required_nullable")]
    pub mime: Option<String>,
    #[serde(deserialize_with = "required_nullable")]
    pub bytes: Option<u64>,
    #[serde(deserialize_with = "required_nullable")]
    pub sha256: Option<String>,
    pub status: AssetStatus,
}

/// schema 的 `minimum: 0`：`answer_type` 是平台数字码，没有负值。
fn nonnegative_i64<'de, D>(deserializer: D) -> Result<i64, D::Error>
where
    D: Deserializer<'de>,
{
    let value = i64::deserialize(deserializer)?;
    if value < 0 {
        return Err(DeError::custom(format!(
            "answer_type 不能为负（schema minimum: 0），收到 {value}"
        )));
    }
    Ok(value)
}

/// schema 的 `pattern: ^[0-9]+$`：`unsupported` 保留平台的原始数字码，不认别的形状。
fn raw_type_digits<'de, D>(deserializer: D) -> Result<String, D::Error>
where
    D: Deserializer<'de>,
{
    let value = String::deserialize(deserializer)?;
    if value.is_empty() || !value.bytes().all(|byte| byte.is_ascii_digit()) {
        return Err(DeError::custom(format!(
            "raw_type 必须是纯数字串（schema pattern: ^[0-9]+$），收到 \"{value}\""
        )));
    }
    Ok(value)
}
