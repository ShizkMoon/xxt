//! `xxt.question-set/v1`（architecture.md §5）。
//!
//! `Target` 与 `AssetSource` 被 asset-manifest、answer-set、write-preview 复用：四份 schema
//! 里的 target 逐字段相等，类型也只能有一份，否则「逐字段比较」会变成四份比较器。

use serde::{Deserialize, Serialize};

use super::SchemaVersion;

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
    pub work_id: Option<String>,
    pub exam_id: Option<String>,
    pub job_id: Option<String>,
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
    pub schema_version: SchemaVersion,
    pub target: Target,
    pub content_format: ContentFormat,
    pub questions: Vec<Question>,
    pub assets: Vec<AssetRef>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Question {
    pub qid: String,
    pub number: u32,
    pub kind: String,
    /// 平台 `answertype` 隐藏域的原始数字码，不归一化。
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
    pub number: u32,
    pub kind: String,
    pub answer_type: i64,
    pub stem: String,
    pub options: Vec<QuestionOption>,
    pub response: ChildResponse,
}

/// 归一化作答形态（architecture.md §5.3）。`unsupported` 保留原码，不压成 `text`。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Response {
    Choice,
    MultiChoice,
    FillBlank {
        /// 页面已知空数时给整数，未知给 null。
        blanks: Option<u32>,
    },
    Judge,
    Text,
    Composite,
    Unsupported {
        raw_type: String,
    },
}

/// 子题的作答形态：不允许 `composite` 与 `unsupported`。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ChildResponse {
    Choice,
    MultiChoice,
    FillBlank { blanks: Option<u32> },
    Judge,
    Text,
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
#[serde(tag = "kind", rename_all = "snake_case")]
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
    pub child_id: Option<String>,
    pub role: AssetRole,
    pub option_key: Option<String>,
    pub source: AssetSource,
    pub filename: Option<String>,
    pub mime: Option<String>,
    pub bytes: Option<u64>,
    pub sha256: Option<String>,
    pub status: AssetStatus,
}
