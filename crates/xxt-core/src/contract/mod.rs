//! 契约类型：`schemas/*.json` 的手写对应物（architecture.md §4、§15.1）。
//!
//! 运行期不读 `schemas/`：校验靠这里的类型、`deny_unknown_fields` 与各字段上的
//! `deserialize_with`，schema 文件给外部 Agent 与编辑器用，两者由 `tests/contract_roundtrip.rs`
//! 用 golden fixture 比对。
//!
//! 每个顶层类型的 `schema_version` 字段是 `doc_versions!` 生成的单位类型，不是 `SchemaVersion`
//! 枚举：读到别的版本号就 `Err`，与 schema 的 `const` 同结论；把这个字段写成别的文档的单位
//! 类型则是编译错误。

pub mod answer_set;
pub mod asset_manifest;
pub mod captcha;
pub mod error;
pub mod question_set;
pub mod v2;
pub mod write;

use std::fmt;

use serde::de::{Deserializer, Error as DeError, Visitor};
use serde::ser::Serializer;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

pub use error::ErrorType;

/// 错误信封的版本号，也是契约层唯一的 `SCHEMA_VERSION` 常量。
///
/// 其余十个版本号由 `SchemaVersion` 承载（`as_str`），不各立一个常量，免得同一个字符串
/// 在两个地方改。`src/store/schema.rs` 里另有一个同名常量，那是 SQLite 的 schema 版本，
/// 与这里的 JSON 契约版本无关。
pub const SCHEMA_VERSION: &str = SchemaVersion::Error.as_str();

/// 十一份 v1 schema 的版本号（architecture.md §4.1 的表）：schema 文件名、`$id` 与测试
/// 用例表都从这里取字符串。
///
/// 它不当字段类型。用 `SchemaVersion` 当 `schema_version` 字段，十一个版本号就都能落到任意
/// 一份文档上，与 schema 的 `const` 分叉；字段类型是下面 `doc_versions!` 生成的单位类型。
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum SchemaVersion {
    QuestionSet,
    AssetManifest,
    AnswerSet,
    WritePreview,
    WriteResult,
    CaptchaChallenge,
    CaptchaAnswer,
    CaptchaResult,
    JobStatus,
    OperationResult,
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

/// 每份文档的 `schema_version` 字段类型：单位类型，只认本文件的那一个字符串。
///
/// 生成的类型带 `SCHEMA`（对应的 `SchemaVersion`）与手写的 `Serialize`/`Deserialize`：
/// 反序列化只接受 `SCHEMA.as_str()`，别的版本号是 `Err`；序列化永远写自己的版本号。
/// 字段类型写错是编译错误，版本号写错是反序列化错误，两边都不会带着错的版本往下走。
macro_rules! doc_versions {
    ($($name:ident = $version:ident;)*) => {$(
        #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
        pub struct $name;

        impl $name {
            pub const SCHEMA: SchemaVersion = SchemaVersion::$version;
        }

        impl Serialize for $name {
            fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
            where
                S: Serializer,
            {
                serializer.serialize_str(Self::SCHEMA.as_str())
            }
        }

        impl<'de> Deserialize<'de> for $name {
            fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
            where
                D: Deserializer<'de>,
            {
                struct OnlyThisDocument;

                impl Visitor<'_> for OnlyThisDocument {
                    type Value = $name;

                    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                        write!(f, "\"{}\"", $name::SCHEMA.as_str())
                    }

                    fn visit_str<E>(self, value: &str) -> Result<Self::Value, E>
                    where
                        E: DeError,
                    {
                        if value == $name::SCHEMA.as_str() {
                            Ok($name)
                        } else {
                            Err(E::invalid_value(serde::de::Unexpected::Str(value), &self))
                        }
                    }
                }

                deserializer.deserialize_str(OnlyThisDocument)
            }
        }
    )*};
}

doc_versions! {
    QuestionSetVersion = QuestionSet;
    AssetManifestVersion = AssetManifest;
    AnswerSetVersion = AnswerSet;
    WritePreviewVersion = WritePreview;
    WriteResultVersion = WriteResult;
    CaptchaChallengeVersion = CaptchaChallenge;
    CaptchaAnswerVersion = CaptchaAnswer;
    CaptchaResultVersion = CaptchaResult;
    JobStatusVersion = JobStatus;
    OperationResultVersion = OperationResult;
    ErrorVersion = Error;
}

/// 必填但值可为 null 的字段：挂 `deserialize_with = "required_nullable"`。
///
/// `Option<T>` 缺键默认给 `None`，`null` 也是 `None`，于是一份漏掉必填键的文档能过反序列化，
/// 而 schema 的 `required` 会拒收。挂上这个函数之后 serde 不再把缺键当成 `Option` 的缺省：
/// 缺键是 `missing field`，`null` 仍是 `None`，序列化仍是 `null`。
pub(crate) fn required_nullable<'de, T, D>(deserializer: D) -> Result<Option<T>, D::Error>
where
    T: Deserialize<'de>,
    D: Deserializer<'de>,
{
    Option::<T>::deserialize(deserializer)
}

/// schema 的 `minimum: 1`：题号与空位号都从 1 起，`u32` 自己允许 0。
pub(crate) fn nonzero_u32<'de, D>(deserializer: D) -> Result<u32, D::Error>
where
    D: Deserializer<'de>,
{
    let value = u32::deserialize(deserializer)?;
    if value == 0 {
        return Err(DeError::custom("编号从 1 起（schema minimum: 1）"));
    }
    Ok(value)
}

/// 契约层的统一错误：带 `error.type` 分类、人读消息与可选下一步。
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
    pub schema_version: OperationResultVersion,
    pub ok: bool,
    /// 命令 id，例如 `account.whoami`、`temp.clean`。
    pub action: String,
    /// 该命令自己的载荷；动作类命令给 null。键必填，值可为 null。
    #[serde(deserialize_with = "required_nullable")]
    pub data: Option<OperationData>,
    /// 列表类命令的元素数，动作类为 null。键必填，值可为 null。
    #[serde(deserialize_with = "required_nullable")]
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
    pub schema_version: JobStatusVersion,
    /// 流式行给值；非流式为 null。键必填，值可为 null。
    #[serde(deserialize_with = "required_nullable")]
    pub event: Option<JobEvent>,
    /// 事件所属 job；非流式为 null。键必填，值可为 null。
    #[serde(deserialize_with = "required_nullable")]
    pub jobid: Option<String>,
    #[serde(deserialize_with = "required_nullable")]
    pub play_time: Option<i64>,
    #[serde(deserialize_with = "required_nullable")]
    pub duration: Option<i64>,
    #[serde(deserialize_with = "required_nullable")]
    pub is_passed: Option<bool>,
    /// 只有 `study status` 给，其余 null。键必填，值可为 null。
    #[serde(deserialize_with = "required_nullable")]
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
    /// 键必填，值可为 null。
    #[serde(deserialize_with = "required_nullable")]
    pub paused_reason: Option<String>,
    /// 键必填，值可为 null。
    #[serde(deserialize_with = "required_nullable")]
    pub checkpoint_secs: Option<u64>,
    pub attempts: u32,
    pub course_id: String,
}

/// 八个状态，顺序同 architecture.md §9.3（D7）。`unconfirmed` 等回查，`dead` 等人工处理。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum JobState {
    Queued,
    Running,
    Paused,
    Unconfirmed,
    Done,
    Failed,
    Dead,
    Skipped,
}
