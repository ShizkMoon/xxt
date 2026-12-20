//! `xxt.write-preview/v1` 与 `xxt.write-result/v1`（architecture.md §8.5）：同属写路径，
//! 共用 `Target`、`mode` 与 `warnings` 的取值，所以放一个文件。

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use super::question_set::Target;
use super::{required_nullable, WritePreviewVersion, WriteResultVersion};

/// 题目在写计划里的作答形态，取值与 question-set 的 `response.type` 一致。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AnswerType {
    Choice,
    MultiChoice,
    Judge,
    FillBlank,
    Text,
    Composite,
    Unsupported,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WriteMode {
    Submit,
    TempSave,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WritePreview {
    pub schema_version: WritePreviewVersion,
    pub target: Target,
    #[serde(rename = "mode")]
    pub preview_mode: PreviewMode,
    pub questions: Vec<PlannedQuestion>,
    pub uploads: Vec<PlannedUpload>,
    pub validation: Validation,
    pub warnings: Vec<String>,
    pub will_write: WillWrite,
}

/// 预览恒为 `dry_run`：真跑的话命令该输出 `write-result`。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum PreviewMode {
    #[serde(rename = "dry_run")]
    DryRun,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PlannedQuestion {
    pub qid: String,
    pub number: u32,
    pub kind: String,
    #[serde(rename = "type")]
    pub r#type: AnswerType,
    /// 该题将写入的字段名到人读值。键集由作答形态决定，所以这里是自由映射而不是结构体。
    pub planned: Map<String, Value>,
    pub warnings: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum UploadAction {
    #[serde(rename = "would_upload")]
    WouldUpload,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PlannedUpload {
    pub qid: String,
    pub path: String,
    pub filename: String,
    pub mime: String,
    pub bytes: u64,
    pub action: UploadAction,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Validation {
    pub valid: bool,
    pub issues: Vec<Issue>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Issue {
    /// 全局问题（例如 target 不匹配）没有 qid。键必填，值可为 null。
    #[serde(deserialize_with = "required_nullable")]
    pub qid: Option<String>,
    pub field: String,
    pub message: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WillWrite {
    /// 端点路径已脱敏，不含 token。
    pub endpoint_path: String,
    pub field_count: u32,
    pub mode: WriteMode,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WriteResult {
    pub schema_version: WriteResultVersion,
    pub target: Target,
    pub mode: WriteMode,
    pub uploads: Vec<Upload>,
    pub request: RequestSummary,
    pub verification: Verification,
    pub warnings: Vec<String>,
    /// 进 pending 恢复时给 `pending_writes.id`。键必填，值可为 null。
    #[serde(deserialize_with = "required_nullable")]
    pub pending_id: Option<i64>,
    /// unix 秒。schema 里唯一的易变字段，它陈述的是业务事实。
    pub submitted_at: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Upload {
    pub qid: String,
    pub filename: String,
    pub objectid: String,
    /// 嵌入答案用的最终地址。
    pub url: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RequestSummary {
    pub field_count: u32,
    pub endpoint_path: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Verification {
    pub state: VerificationState,
    pub source: String,
    pub detail: String,
}

/// `unknown` 表示回查不可信：退出码 5，写 pending，不重放。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VerificationState {
    Pending,
    Submitted,
    Graded,
    Unknown,
}
