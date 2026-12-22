//! `xxt.write-preview/v1` 与 `xxt.write-result/v1`（设计 §5.1、§5.3、§5.6）。
//!
//! 两者只携带定位信息、摘要、计数与状态；答案正文、cookie、token 与带签名的提交
//! 地址查询串都不进入这些结构，因此可以安全输出、落库与进入事件。

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use super::{wire_enum, ChallengeResponse, NextStep, WritePreviewVersion, WriteResultVersion};

/// 写目标：课程、作业序号与平台三件套。都是公开定位字段。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct WriteTarget {
    pub course_id: String,
    pub class_id: String,
    pub course_name: String,
    pub index: u32,
    pub work_id: String,
    pub title: String,
}

/// 题目在写计划中的形态摘要；列出将写入的字段名，不含字段值。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct WriteQuestionSummary {
    pub qid: String,
    pub number: u32,
    pub kind: String,
    pub fields: Vec<String>,
}

wire_enum!(plain
    /// 写模式：v1 只提交，临时保存未取证。
    #[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
    pub enum WriteMode {
        Submit => "submit",
    }
);

/// 提交请求摘要：端点路径已去掉查询串与主机，避免泄露表单 token。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct WriteRequestSummary {
    pub endpoint_path: String,
    pub field_count: u32,
    pub mode: WriteMode,
}

/// 预览输出；`dry_run` 或默认调用产生，不创建 run / challenge / write_intent。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct WritePreview {
    pub schema_version: WritePreviewVersion,
    pub command: String,
    pub target: WriteTarget,
    pub business_key: String,
    pub answer_set_digest: String,
    pub question_set_digest: String,
    pub questions: Vec<WriteQuestionSummary>,
    pub request: WriteRequestSummary,
    pub already_confirmed: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub existing_run_id: Option<String>,
    pub will_write: bool,
    pub warnings: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next: Option<NextStep>,
}

wire_enum!(plain
    /// 提交结果状态。`already_submitted` 复用业务键已确认的原结果；`unknown` 不自动重放。
    #[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
    pub enum WriteStatus {
        Submitted => "submitted", AlreadySubmitted => "already_submitted", Rejected => "rejected",
        Unknown => "unknown", ChallengeRequired => "challenge_required", Failed => "failed",
    }
);

wire_enum!(plain
    /// 平台回查状态。
    #[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
    pub enum WriteVerificationState {
        Submitted => "submitted", Rejected => "rejected", Unknown => "unknown", Pending => "pending",
    }
);

/// 结果核验摘要；`source` 是稳定来源标签，不携带页面原文。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct WriteVerification {
    pub state: WriteVerificationState,
    pub source: String,
}

wire_enum!(plain
    /// 写意图状态的安全投影，避免结果结构依赖存储枚举。
    #[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
    pub enum WriteIntentStateView {
        Intent => "intent", Confirmed => "confirmed", Unknown => "unknown", Failed => "failed",
    }
);

/// 提交输出；`events_cursor` 与结果/事件在同一 SQLite 事务里写入。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct WriteResult {
    pub schema_version: WriteResultVersion,
    pub run_id: String,
    pub target: WriteTarget,
    pub business_key: String,
    pub answer_set_digest: String,
    pub status: WriteStatus,
    pub verification: WriteVerification,
    pub write_intent_state: WriteIntentStateView,
    pub request: WriteRequestSummary,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub challenge: Option<ChallengeResponse>,
    pub events_cursor: i64,
    pub updated_at: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next: Option<NextStep>,
    pub warnings: Vec<String>,
}

/// `homework.submit` 的统一输出；两段式由 `schema_version` 自行区分。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(untagged)]
pub enum WriteOutput {
    Preview(WritePreview),
    Result(WriteResult),
}
