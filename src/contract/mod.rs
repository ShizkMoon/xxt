//! 契约类型：`schemas/*.json` 的手写对应物（architecture.md §4、§15.1）。
//!
//! 运行期不读 `schemas/`：校验靠这里的类型与 `deny_unknown_fields`，schema 文件给外部
//! Agent 与编辑器用，两者由 `tests/contract_roundtrip.rs` 用 golden fixture 比对。
//!
//! 每个顶层类型的 `schema_version` 字段是 `SchemaVersion` 枚举而不是 `String`：写错版本号
//! 在反序列化时就失败，不会带着错的版本往下走。

pub mod answer_set;
pub mod asset_manifest;
pub mod captcha;
pub mod error;
pub mod question_set;
pub mod write;

use std::fmt;

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

pub use error::ErrorType;

/// 错误信封的版本号，也是本 crate 唯一的 `SCHEMA_VERSION` 常量。
///
/// 其余十个版本号由 `SchemaVersion` 承载（`as_str`），不各立一个常量，免得同一个字符串
/// 在两个地方改。
pub const SCHEMA_VERSION: &str = SchemaVersion::Error.as_str();

/// 十一份 v1 schema 的版本号（architecture.md §4.1 的表）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub enum SchemaVersion {
    #[serde(rename = "xxt.question-set/v1")]
    QuestionSet,
    #[serde(rename = "xxt.asset-manifest/v1")]
    AssetManifest,
    #[serde(rename = "xxt.answer-set/v1")]
    AnswerSet,
    #[serde(rename = "xxt.write-preview/v1")]
    WritePreview,
    #[serde(rename = "xxt.write-result/v1")]
    WriteResult,
    #[serde(rename = "xxt.captcha-challenge/v1")]
    CaptchaChallenge,
    #[serde(rename = "xxt.captcha-answer/v1")]
    CaptchaAnswer,
    #[serde(rename = "xxt.captcha-result/v1")]
    CaptchaResult,
    #[serde(rename = "xxt.job-status/v1")]
    JobStatus,
    #[serde(rename = "xxt.operation-result/v1")]
    OperationResult,
    #[serde(rename = "xxt.error/v1")]
    Error,
}

impl SchemaVersion {
    /// 全部十一个版本号，顺序与 `schemas/` 的文件名一致。测试按它核对文件数与 `$id`。
    pub const ALL: [SchemaVersion; 11] = [
        SchemaVersion::QuestionSet,
        SchemaVersion::AssetManifest,
        SchemaVersion::AnswerSet,
        SchemaVersion::WritePreview,
        SchemaVersion::WriteResult,
        SchemaVersion::CaptchaChallenge,
        SchemaVersion::CaptchaAnswer,
        SchemaVersion::CaptchaResult,
        SchemaVersion::JobStatus,
        SchemaVersion::OperationResult,
        SchemaVersion::Error,
    ];

    pub const fn as_str(self) -> &'static str {
        match self {
            SchemaVersion::QuestionSet => "xxt.question-set/v1",
            SchemaVersion::AssetManifest => "xxt.asset-manifest/v1",
            SchemaVersion::AnswerSet => "xxt.answer-set/v1",
            SchemaVersion::WritePreview => "xxt.write-preview/v1",
            SchemaVersion::WriteResult => "xxt.write-result/v1",
            SchemaVersion::CaptchaChallenge => "xxt.captcha-challenge/v1",
            SchemaVersion::CaptchaAnswer => "xxt.captcha-answer/v1",
            SchemaVersion::CaptchaResult => "xxt.captcha-result/v1",
            SchemaVersion::JobStatus => "xxt.job-status/v1",
            SchemaVersion::OperationResult => "xxt.operation-result/v1",
            SchemaVersion::Error => "xxt.error/v1",
        }
    }
}

/// `src/contract` 的统一错误：带 `error.type` 分类、人读消息与可选下一步。
///
/// 用它可以穿过 `anyhow` 链：`cli::exit` 只认这一个个类型就知道该给哪个码，不必把
/// 「参数错了」压成 `Transport`。
#[derive(Debug)]
pub struct ContractError {
    pub error_type: ErrorType,
    pub message: String,
    pub hint: Option<String>,
}

impl ContractError {
    pub fn new(error_type: ErrorType, message: impl Into<String>) -> Self {
        Self {
            error_type,
            message: message.into(),
            hint: None,
        }
    }

    /// 参数不合法：未知子命令、缺必填旗标、互斥旗标同时给。退出码 2。
    pub fn usage(message: impl Into<String>) -> Self {
        Self::new(ErrorType::Usage, message)
    }

    /// 输入侧 schema 拒收：未知字段、缺必填、类型不兼容。退出码 2。
    pub fn input_invalid(message: impl Into<String>, hint: impl Into<String>) -> Self {
        Self {
            error_type: ErrorType::InputInvalid,
            message: message.into(),
            hint: Some(hint.into()),
        }
    }

    pub fn with_hint(mut self, hint: impl Into<String>) -> Self {
        self.hint = Some(hint.into());
        self
    }
}

impl fmt::Display for ContractError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: {}", self.error_type.as_str(), self.message)
    }
}

impl std::error::Error for ContractError {}

/// `xxt.operation-result/v1`（architecture.md §4.5）：没有专属字段集的命令用它，
/// 免得出现表外的形状。放在 `mod.rs` 是因为它是所有命令共用的外壳，没有专属类型文件。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OperationResult {
    pub schema_version: SchemaVersion,
    pub ok: bool,
    /// 命令 id，例如 `account.whoami`、`temp.clean`。
    pub action: String,
    /// 该命令自己的载荷；动作类命令给 null。
    pub data: Option<OperationData>,
    /// 列表类命令的元素数，动作类为 null。
    pub count: Option<u32>,
    pub notes: Vec<String>,
}

/// `data` 自描述：`kind` 必填，其余键集由命令决定。
///
/// 不能用 `deny_unknown_fields`：它和 `flatten` 互斥，而这里正是要 `kind` 之外再放命令自己的键。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OperationData {
    pub kind: String,
    #[serde(flatten)]
    pub fields: Map<String, Value>,
}

impl OperationData {
    pub fn new(kind: impl Into<String>) -> Self {
        Self {
            kind: kind.into(),
            fields: Map::new(),
        }
    }

    pub fn with(mut self, key: &str, value: Value) -> Self {
        self.fields.insert(key.to_owned(), value);
        self
    }
}

/// `xxt.job-status/v1`（architecture.md §4.5）：状态命令与 `study watch` 的事件行同形。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct JobStatus {
    pub schema_version: SchemaVersion,
    /// 流式行给值；非流式为 null。
    pub event: Option<JobEvent>,
    /// 事件所属 job；非流式为 null。
    pub jobid: Option<String>,
    pub play_time: Option<i64>,
    pub duration: Option<i64>,
    pub is_passed: Option<bool>,
    /// 只有 `study status` 给，其余 null。
    pub daemon: Option<DaemonInfo>,
    /// 状态类命令给全量，事件行给空数组。
    pub jobs: Vec<JobEntry>,
}

/// 流式行的事件名。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum JobEvent {
    Progress,
    Passed,
    Captcha,
    Backoff,
    Paused,
    Error,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DaemonInfo {
    pub alive: bool,
    pub pid: u32,
    /// 运行窗口，例如 `2h`。
    pub window: String,
}

/// `jobid` 一律字符串：SQLite 里是 TEXT，平台返回值也不保证是整数。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct JobEntry {
    pub jobid: String,
    pub kind: String,
    pub state: JobState,
    pub paused_reason: Option<String>,
    pub checkpoint_secs: Option<u64>,
    pub attempts: u32,
    pub course_id: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum JobState {
    Queued,
    Running,
    Paused,
    Done,
    Failed,
    Skipped,
}
