//! 答案值模型、反序列化与脱敏调试输出。

use super::*;

fn artifacts_omitted(artifacts: &Option<Vec<Artifact>>) -> bool {
    artifacts.as_ref().is_none_or(Vec::is_empty)
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct TextAnswer {
    pub text: String,
    #[serde(default, skip_serializing_if = "artifacts_omitted")]
    pub artifacts: Option<Vec<Artifact>>,
}

redacted_debug!(TextAnswer, this {
    "text" => "<redacted>",
    "artifacts" => this.artifacts.as_ref().map(Vec::len),
});

/// 组合题的答案：`answers` 以子题 qid 为键，值按子题题型给出。
///
/// 0 单选的值为 option key 字符串，1 多选为 option key 数组，2 填空为
/// `{"blanks":[{"index":1,"text":"…"}]}`，3 判断为 bool，4 文本为 `{"text":"…"}`。
/// 未知字段、未知 / 缺失 / 重复子题 qid 与错误类型在反序列化或校验阶段被拒绝。
#[derive(Clone, PartialEq, Eq, Serialize, JsonSchema)]
pub struct CompositeAnswer {
    pub answers: BTreeMap<String, CompositeChildAnswer>,
}

redacted_debug!(CompositeAnswer, this { "answers" => "<redacted>" });

struct CompositeVisitor;

impl<'de> Visitor<'de> for CompositeVisitor {
    type Value = CompositeAnswer;

    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("a composite answer object with only an `answers` field")
    }

    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<CompositeAnswer, A::Error> {
        let mut answers = None;
        while let Some(key) = map.next_key::<String>()? {
            if key != "answers" {
                return Err(A::Error::custom("composite answer has an unknown field"));
            }
            if answers.is_some() {
                return Err(A::Error::custom("composite answer.answers is duplicated"));
            }
            answers = Some(map.next_value::<UniqueAnswers>()?.0);
        }
        let answers =
            answers.ok_or_else(|| A::Error::custom("composite answer.answers is required"))?;
        Ok(CompositeAnswer { answers })
    }
}

impl<'de> Deserialize<'de> for CompositeAnswer {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        deserializer.deserialize_map(CompositeVisitor)
    }
}

/// 子题答案映射：拒绝同一对象里重复出现的 qid 键。
struct UniqueAnswers(BTreeMap<String, CompositeChildAnswer>);

struct AnswersVisitor;

impl<'de> Visitor<'de> for AnswersVisitor {
    type Value = UniqueAnswers;

    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("an object keyed by child question qid")
    }

    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<UniqueAnswers, A::Error> {
        let mut answers = BTreeMap::new();
        while let Some(key) = map.next_key::<String>()? {
            let value = map.next_value::<CompositeChildAnswer>()?;
            if answers.insert(key, value).is_some() {
                return Err(A::Error::custom(
                    "composite answer contains a duplicate child qid",
                ));
            }
        }
        Ok(UniqueAnswers(answers))
    }
}

impl<'de> Deserialize<'de> for UniqueAnswers {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        deserializer.deserialize_map(AnswersVisitor)
    }
}

/// 单个子题的答案值：0 单选为 option key 字符串，1 多选为 key 数组，2 填空为
/// `FillBlankAnswer`（`blanks`），3 判断为 bool，4 文本为 `TextAnswer`（`text`）。
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(untagged)]
pub enum CompositeChildAnswer {
    Choice(String),
    MultiChoice(Vec<String>),
    FillBlank(FillBlankAnswer),
    Judge(bool),
    Text(TextAnswer),
}

impl CompositeChildAnswer {
    pub const fn kind(&self) -> &'static str {
        match self {
            Self::Choice(_) => "choice",
            Self::MultiChoice(_) => "multi_choice",
            Self::FillBlank(_) => "fill_blank",
            Self::Judge(_) => "judge",
            Self::Text(_) => "text",
        }
    }
}

impl fmt::Debug for CompositeChildAnswer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Choice(_) => f.write_str("CompositeChildAnswer::Choice(<redacted>)"),
            Self::MultiChoice(_) => f.write_str("CompositeChildAnswer::MultiChoice(<redacted>)"),
            Self::FillBlank(_) => f.write_str("CompositeChildAnswer::FillBlank(<redacted>)"),
            Self::Judge(_) => f.write_str("CompositeChildAnswer::Judge(<redacted>)"),
            Self::Text(_) => f.write_str("CompositeChildAnswer::Text(<redacted>)"),
        }
    }
}

/// 校验通过后的强类型答案；`Debug` 对答案值脱敏。
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ValidatedAnswer {
    Choice {
        qid: String,
        option_keys: Vec<String>,
    },
    MultiChoice {
        qid: String,
        option_keys: Vec<String>,
    },
    FillBlank {
        qid: String,
        blanks: Vec<BlankAnswer>,
    },
    Judge {
        qid: String,
        value: bool,
    },
    Text {
        qid: String,
        text: String,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        artifacts: Vec<ValidatedArtifact>,
    },
    Composite {
        qid: String,
        answers: BTreeMap<String, CompositeChildAnswer>,
    },
}

impl ValidatedAnswer {
    pub fn qid(&self) -> &str {
        match self {
            Self::Choice { qid, .. }
            | Self::MultiChoice { qid, .. }
            | Self::FillBlank { qid, .. }
            | Self::Judge { qid, .. }
            | Self::Text { qid, .. }
            | Self::Composite { qid, .. } => qid,
        }
    }

    pub const fn kind(&self) -> &'static str {
        match self {
            Self::Choice { .. } => "choice",
            Self::MultiChoice { .. } => "multi_choice",
            Self::FillBlank { .. } => "fill_blank",
            Self::Judge { .. } => "judge",
            Self::Text { .. } => "text",
            Self::Composite { .. } => "composite",
        }
    }
}

impl fmt::Debug for ValidatedAnswer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Choice { qid, .. } => {
                variant_debug!(f, "ValidatedAnswer::Choice", qid, "option_keys" => "<redacted>")
            }
            Self::MultiChoice { qid, .. } => {
                variant_debug!(f, "ValidatedAnswer::MultiChoice", qid, "option_keys" => "<redacted>")
            }
            Self::FillBlank { qid, blanks } => {
                let indexes: Vec<u32> = blanks.iter().map(|blank| blank.index).collect();
                variant_debug!(f, "ValidatedAnswer::FillBlank", qid, "blank_indexes" => indexes, "blank_texts" => "<redacted>")
            }
            Self::Judge { qid, .. } => {
                variant_debug!(f, "ValidatedAnswer::Judge", qid, "value" => "<redacted>")
            }
            Self::Text { qid, .. } => {
                variant_debug!(f, "ValidatedAnswer::Text", qid, "text" => "<redacted>")
            }
            Self::Composite { qid, .. } => {
                variant_debug!(f, "ValidatedAnswer::Composite", qid, "answers" => "<redacted>")
            }
        }
    }
}

/// 答案校验的稳定错误。错误文本与 `Debug` 不含答案正文。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AnswerError {
    DuplicateQid {
        qid: String,
    },
    UnknownQid {
        qid: String,
    },
    MissingQid {
        qid: String,
    },
    /// 题集含 unsupported 题；映射到 422 / `Unsupported`。
    QuestionUnsupported {
        unsupported_count: u32,
        raw_types: BTreeMap<String, u32>,
        qids: Vec<String>,
        truncated: bool,
    },
    InvalidQuestion {
        qid: String,
        reason: &'static str,
    },
    KindMismatch {
        qid: String,
        expected: &'static str,
        actual: &'static str,
    },
    InvalidAnswer {
        qid: String,
        field: &'static str,
        reason: &'static str,
    },
    /// 附件 blob 在当前 profile CAS 中不存在；映射到 422 / `InputMissing`。
    ArtifactMissing {
        qid: String,
        field: &'static str,
    },
}

impl AnswerError {
    /// 映射到 v2 稳定错误码：unsupported 为 `Unsupported`，其余为 `ValidationFailed`。
    pub const fn code(&self) -> ErrorCode {
        match self {
            Self::QuestionUnsupported { .. } => ErrorCode::Unsupported,
            Self::ArtifactMissing { .. } => ErrorCode::InputMissing,
            _ => ErrorCode::ValidationFailed,
        }
    }

    /// 若是 unsupported 错误，返回事件/API 复用的摘要。
    pub fn unsupported_summary(&self) -> Option<UnsupportedSummary> {
        match self {
            Self::QuestionUnsupported {
                unsupported_count,
                raw_types,
                qids,
                truncated,
            } => Some(UnsupportedSummary {
                unsupported_count: *unsupported_count,
                raw_types: raw_types.clone(),
                qids: qids.clone(),
                truncated: *truncated,
            }),
            _ => None,
        }
    }
}

impl fmt::Display for AnswerError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::DuplicateQid { qid } => write!(f, "duplicate answer qid: {qid}"),
            Self::UnknownQid { qid } => write!(f, "unknown answer qid: {qid}"),
            Self::MissingQid { qid } => write!(f, "missing answer for qid: {qid}"),
            Self::QuestionUnsupported {
                unsupported_count,
                qids,
                ..
            } => write!(
                f,
                "question set contains {unsupported_count} unsupported question(s): {}",
                qids.join(", ")
            ),
            Self::InvalidQuestion { qid, reason } => {
                write!(f, "invalid question {qid}: {reason}")
            }
            Self::KindMismatch {
                qid,
                expected,
                actual,
            } => write!(
                f,
                "answer kind mismatch for {qid}: expected {expected}, got {actual}"
            ),
            Self::InvalidAnswer { qid, field, reason } => {
                write!(f, "invalid answer for {qid} at {field}: {reason}")
            }
            Self::ArtifactMissing { qid, field } => {
                write!(f, "missing artifact for {qid} at {field}")
            }
        }
    }
}

impl std::error::Error for AnswerError {}
