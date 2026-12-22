//! `xxt.answer-set/v1`（设计 §5.3、§5.5）：v2 答案契约、纯校验与答案 JSON Schema。
//!
//! 答案只按 `qid` 与题目 `response` 同构；选项只引用平台提交值 `key`，不认显示 `label`。
//! 文本只校验 UTF-8 纯文本，不做 HTML 包装或转义（包装属运行时写侧）。错误与 `Debug`
//! 不回显答案内容。

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fmt;

use schemars::generate::SchemaSettings;
use schemars::JsonSchema;
use serde::de::{Error as DeError, MapAccess, Visitor};
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::{json, Value};
use sha2::{Digest as _, Sha256};

use super::question_set::{
    composite_children_supported, is_enabled_raw_answer_type, response_kind_for_raw_answer_type,
    response_matches_raw_answer_type, unsupported_summary, valid_blank_slots, BlankSlot, Question,
    QuestionOption, QuestionResponse, QuestionSet, UnsupportedSummary, MAX_BLANK_SLOTS,
};
use super::{AnswerSetVersion, ErrorCode};

/// 单条文本答案的字符上限（按 Unicode 字符计，与 JSON Schema `maxLength` 一致）。
pub const MAX_ANSWER_TEXT_CHARS: usize = 4096;

/// 纯文本答案的错误原因；不携带答案正文。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PlainTextError {
    Empty,
    TooLong,
    ContainsBom,
    ContainsControl,
    ContainsHtml,
}

impl PlainTextError {
    pub const fn reason(self) -> &'static str {
        match self {
            Self::Empty => "text must contain visible characters",
            Self::TooLong => "text exceeds maximum length",
            Self::ContainsBom => "text contains a byte order mark",
            Self::ContainsControl => "text contains a forbidden control character",
            Self::ContainsHtml => "text contains HTML markup; plain text is required",
        }
    }
}

impl fmt::Display for PlainTextError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.reason())
    }
}

impl std::error::Error for PlainTextError {}

/// 校验一段纯文本答案：非空、字符上限、无 BOM、无控制字符、无 HTML 标签。
///
/// 允许数学比较式中的 `<`（例如 `x < y`、`a <= b`、`3<5`）；只有形似 HTML 注释、声明、
/// 处理指令或标签的片段才判为 HTML。原文不做 trim、转义或改写。
pub fn validate_plain_text(text: &str) -> Result<(), PlainTextError> {
    if text.chars().count() > MAX_ANSWER_TEXT_CHARS {
        return Err(PlainTextError::TooLong);
    }
    if text.trim().is_empty() {
        return Err(PlainTextError::Empty);
    }
    if text.contains('\u{feff}') {
        return Err(PlainTextError::ContainsBom);
    }
    if text.chars().any(is_forbidden_control) {
        return Err(PlainTextError::ContainsControl);
    }
    if contains_html_tag(text) {
        return Err(PlainTextError::ContainsHtml);
    }
    Ok(())
}

fn is_forbidden_control(ch: char) -> bool {
    let code = ch as u32;
    matches!(code, 0x00..=0x08 | 0x0B | 0x0C | 0x0E..=0x1F | 0x7F..=0x9F)
}

/// 只扫描 ASCII 标记（UTF-8 非 ASCII 字节不会命中），避免把普通比较符一律当标签。
fn contains_html_tag(text: &str) -> bool {
    let bytes = text.as_bytes();
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'<' && html_starts_at(bytes, index) {
            return true;
        }
        index += 1;
    }
    false
}

fn html_starts_at(bytes: &[u8], start: usize) -> bool {
    let rest = &bytes[start..];
    if rest.starts_with(b"<!--") {
        return true;
    }
    if let Some(after_lt) = rest.get(1) {
        if *after_lt == b'!' {
            return matches!(rest.get(2), Some(b) if b.is_ascii_alphabetic() || *b == b'[');
        }
        if *after_lt == b'?' {
            return matches!(rest.get(2), Some(b) if b.is_ascii_alphabetic());
        }
    }

    let mut cursor = 1;
    if rest.get(cursor) == Some(&b'/') {
        cursor += 1;
    }
    let Some(first) = rest.get(cursor) else {
        return false;
    };
    if !first.is_ascii_alphabetic() {
        return false;
    }
    cursor += 1;
    while let Some(byte) = rest.get(cursor) {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b':') {
            cursor += 1;
        } else {
            break;
        }
    }
    let Some(terminator) = rest.get(cursor) else {
        return false;
    };
    if !(*terminator == b'>' || *terminator == b'/' || terminator.is_ascii_whitespace()) {
        return false;
    }
    rest[cursor..]
        .iter()
        .take_while(|byte| **byte != b'<')
        .any(|byte| *byte == b'>')
}

/// 答案包：仅版本与答案列表，按 qid 索引。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct AnswerSet {
    pub schema_version: AnswerSetVersion,
    pub answers: Vec<Answer>,
}

/// 单条答案。JSON 形状为 `{"qid":"…","choice":{"option_keys":["…"]}}` 等。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, JsonSchema)]
pub struct Answer {
    pub qid: String,
    #[serde(flatten)]
    pub response: AnswerResponse,
}

/// 与 `QuestionResponse` 对应的答案分支；每个分支只带该题型的字段。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum AnswerResponse {
    Choice(ChoiceAnswer),
    MultiChoice(MultiChoiceAnswer),
    FillBlank(FillBlankAnswer),
    Judge(JudgeAnswer),
    Text(TextAnswer),
    Composite(CompositeAnswer),
}

impl AnswerResponse {
    pub const fn kind(&self) -> &'static str {
        match self {
            Self::Choice(_) => "choice",
            Self::MultiChoice(_) => "multi_choice",
            Self::FillBlank(_) => "fill_blank",
            Self::Judge(_) => "judge",
            Self::Text(_) => "text",
            Self::Composite(_) => "composite",
        }
    }
}

impl Answer {
    pub fn qid(&self) -> &str {
        &self.qid
    }
}

impl<'de> Deserialize<'de> for Answer {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        struct AnswerVisitor;

        impl<'de> Visitor<'de> for AnswerVisitor {
            type Value = Answer;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("an answer object with qid and exactly one response field")
            }

            fn visit_map<A>(self, mut map: A) -> Result<Self::Value, A::Error>
            where
                A: MapAccess<'de>,
            {
                let mut qid: Option<String> = None;
                let mut response: Option<AnswerResponse> = None;
                while let Some(key) = map.next_key::<String>()? {
                    match key.as_str() {
                        "qid" => {
                            if qid.is_some() {
                                return Err(A::Error::custom("answer.qid is duplicated"));
                            }
                            qid = Some(map.next_value::<String>()?);
                        }
                        "choice" => {
                            assign_response(
                                &mut response,
                                AnswerResponse::Choice(map.next_value::<ChoiceAnswer>()?),
                            )?;
                        }
                        "multi_choice" => {
                            assign_response(
                                &mut response,
                                AnswerResponse::MultiChoice(map.next_value::<MultiChoiceAnswer>()?),
                            )?;
                        }
                        "fill_blank" => {
                            assign_response(
                                &mut response,
                                AnswerResponse::FillBlank(map.next_value::<FillBlankAnswer>()?),
                            )?;
                        }
                        "judge" => {
                            assign_response(
                                &mut response,
                                AnswerResponse::Judge(map.next_value::<JudgeAnswer>()?),
                            )?;
                        }
                        "text" => {
                            assign_response(
                                &mut response,
                                AnswerResponse::Text(map.next_value::<TextAnswer>()?),
                            )?;
                        }
                        "composite" => {
                            assign_response(
                                &mut response,
                                AnswerResponse::Composite(map.next_value::<CompositeAnswer>()?),
                            )?;
                        }
                        _ => return Err(A::Error::custom("answer has an unknown field")),
                    }
                }
                let qid = qid.ok_or_else(|| A::Error::custom("answer.qid is required"))?;
                let response = response
                    .ok_or_else(|| A::Error::custom("answer response field is required"))?;
                Ok(Answer { qid, response })
            }
        }

        deserializer.deserialize_map(AnswerVisitor)
    }
}

fn assign_response<E: DeError>(
    slot: &mut Option<AnswerResponse>,
    value: AnswerResponse,
) -> Result<(), E> {
    if slot.is_some() {
        return Err(E::custom("answer must contain exactly one response field"));
    }
    *slot = Some(value);
    Ok(())
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ChoiceAnswer {
    pub option_keys: Vec<String>,
}

impl fmt::Debug for ChoiceAnswer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ChoiceAnswer")
            .field("option_keys", &"<redacted>")
            .finish()
    }
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct MultiChoiceAnswer {
    pub option_keys: Vec<String>,
}

impl fmt::Debug for MultiChoiceAnswer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("MultiChoiceAnswer")
            .field("option_keys", &"<redacted>")
            .finish()
    }
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct BlankAnswer {
    pub index: u32,
    pub text: String,
}

impl fmt::Debug for BlankAnswer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("BlankAnswer")
            .field("index", &self.index)
            .field("text", &"<redacted>")
            .finish()
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct FillBlankAnswer {
    pub blanks: Vec<BlankAnswer>,
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct JudgeAnswer {
    pub value: bool,
}

impl fmt::Debug for JudgeAnswer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("JudgeAnswer")
            .field("value", &"<redacted>")
            .finish()
    }
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct TextAnswer {
    pub text: String,
}

impl fmt::Debug for TextAnswer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TextAnswer")
            .field("text", &"<redacted>")
            .finish()
    }
}

/// 组合题的答案：`answers` 以子题 qid 为键，值按子题题型给出。
///
/// 0 单选的值为 option key 字符串，1 多选为 option key 数组，2 填空为
/// `{"blanks":[{"index":1,"text":"…"}]}`，3 判断为 bool，4 文本为 `{"text":"…"}`。
/// 未知字段、未知 / 缺失 / 重复子题 qid 与错误类型在反序列化或校验阶段被拒绝。
#[derive(Clone, PartialEq, Eq, Serialize, JsonSchema)]
pub struct CompositeAnswer {
    pub answers: BTreeMap<String, CompositeChildAnswer>,
}

impl fmt::Debug for CompositeAnswer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CompositeAnswer")
            .field("answers", &"<redacted>")
            .finish()
    }
}

impl<'de> Deserialize<'de> for CompositeAnswer {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        struct CompositeVisitor;

        impl<'de> Visitor<'de> for CompositeVisitor {
            type Value = CompositeAnswer;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("a composite answer object with only an `answers` field")
            }

            fn visit_map<A>(self, mut map: A) -> Result<Self::Value, A::Error>
            where
                A: MapAccess<'de>,
            {
                let mut answers: Option<BTreeMap<String, CompositeChildAnswer>> = None;
                while let Some(key) = map.next_key::<String>()? {
                    if key != "answers" {
                        return Err(A::Error::custom("composite answer has an unknown field"));
                    }
                    if answers.is_some() {
                        return Err(A::Error::custom("composite answer.answers is duplicated"));
                    }
                    answers = Some(map.next_value::<UniqueAnswers>()?.0);
                }
                let answers = answers
                    .ok_or_else(|| A::Error::custom("composite answer.answers is required"))?;
                Ok(CompositeAnswer { answers })
            }
        }

        deserializer.deserialize_map(CompositeVisitor)
    }
}

/// 子题答案映射：拒绝同一对象里重复出现的 qid 键。
struct UniqueAnswers(BTreeMap<String, CompositeChildAnswer>);

impl<'de> Deserialize<'de> for UniqueAnswers {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        struct AnswersVisitor;

        impl<'de> Visitor<'de> for AnswersVisitor {
            type Value = UniqueAnswers;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("an object keyed by child question qid")
            }

            fn visit_map<A>(self, mut map: A) -> Result<Self::Value, A::Error>
            where
                A: MapAccess<'de>,
            {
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
            Self::Choice { qid, .. } => f
                .debug_struct("ValidatedAnswer::Choice")
                .field("qid", qid)
                .field("option_keys", &"<redacted>")
                .finish(),
            Self::MultiChoice { qid, .. } => f
                .debug_struct("ValidatedAnswer::MultiChoice")
                .field("qid", qid)
                .field("option_keys", &"<redacted>")
                .finish(),
            Self::FillBlank { qid, blanks } => {
                let indexes: Vec<u32> = blanks.iter().map(|blank| blank.index).collect();
                f.debug_struct("ValidatedAnswer::FillBlank")
                    .field("qid", qid)
                    .field("blank_indexes", &indexes)
                    .field("blank_texts", &"<redacted>")
                    .finish()
            }
            Self::Judge { qid, .. } => f
                .debug_struct("ValidatedAnswer::Judge")
                .field("qid", qid)
                .field("value", &"<redacted>")
                .finish(),
            Self::Text { qid, .. } => f
                .debug_struct("ValidatedAnswer::Text")
                .field("qid", qid)
                .field("text", &"<redacted>")
                .finish(),
            Self::Composite { qid, .. } => f
                .debug_struct("ValidatedAnswer::Composite")
                .field("qid", qid)
                .field("answers", &"<redacted>")
                .finish(),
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
}

impl AnswerError {
    /// 映射到 v2 稳定错误码：unsupported 为 `Unsupported`，其余为 `ValidationFailed`。
    pub const fn code(&self) -> ErrorCode {
        match self {
            Self::QuestionUnsupported { .. } => ErrorCode::Unsupported,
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
        }
    }
}

impl std::error::Error for AnswerError {}

/// 答案包摘要：按 qid 排序、多选 option_keys 排序后取规范 JSON 的 sha256。
///
/// 同一组答案不因文件条目顺序或多选选项顺序不同而改变业务键。
pub fn answer_set_digest(answer_set: &AnswerSet) -> String {
    let mut normalized = answer_set.clone();
    normalized
        .answers
        .sort_by(|left, right| left.qid.cmp(&right.qid));
    for answer in &mut normalized.answers {
        match &mut answer.response {
            AnswerResponse::Choice(choice) => choice.option_keys.sort(),
            AnswerResponse::MultiChoice(choice) => choice.option_keys.sort(),
            AnswerResponse::FillBlank(blank) => blank.blanks.sort_by_key(|item| item.index),
            AnswerResponse::Composite(composite) => {
                for child in composite.answers.values_mut() {
                    match child {
                        CompositeChildAnswer::MultiChoice(option_keys) => option_keys.sort(),
                        CompositeChildAnswer::FillBlank(blank) => {
                            blank.blanks.sort_by_key(|item| item.index);
                        }
                        CompositeChildAnswer::Choice(_)
                        | CompositeChildAnswer::Judge(_)
                        | CompositeChildAnswer::Text(_) => {}
                    }
                }
            }
            AnswerResponse::Judge(_) | AnswerResponse::Text(_) => {}
        }
    }
    let canonical =
        super::question_set::canonical_json(&normalized).expect("AnswerSet must serialize to JSON");
    let digest = Sha256::digest(canonical.as_bytes());
    let mut out = String::with_capacity(digest.len() * 2);
    for byte in digest {
        use std::fmt::Write as _;
        let _ = write!(out, "{byte:02x}");
    }
    out
}

/// 校验答案包：unsupported 题集优先拦下；随后检查 qid 完整性并逐题强类型校验。
///
/// 返回的 `Vec<ValidatedAnswer>` 按题集题目顺序排列；任何错误都不回显答案文本。
pub fn validate_answers(
    question_set: &QuestionSet,
    answer_set: &AnswerSet,
) -> Result<Vec<ValidatedAnswer>, AnswerError> {
    if let Some(summary) = unsupported_summary(question_set) {
        return Err(AnswerError::QuestionUnsupported {
            unsupported_count: summary.unsupported_count,
            raw_types: summary.raw_types,
            qids: summary.qids,
            truncated: summary.truncated,
        });
    }

    let mut questions_by_qid: HashMap<&str, &Question> = HashMap::new();
    for question in &question_set.questions {
        if questions_by_qid
            .insert(question.qid.as_str(), question)
            .is_some()
        {
            return Err(AnswerError::InvalidQuestion {
                qid: question.qid.clone(),
                reason: "duplicate question qid",
            });
        }
    }

    let mut seen_answers: HashSet<&str> = HashSet::new();
    for answer in &answer_set.answers {
        if !seen_answers.insert(answer.qid.as_str()) {
            return Err(AnswerError::DuplicateQid {
                qid: answer.qid.clone(),
            });
        }
    }

    let mut answers_by_qid: HashMap<&str, &Answer> = HashMap::new();
    for answer in &answer_set.answers {
        if !questions_by_qid.contains_key(answer.qid.as_str()) {
            return Err(AnswerError::UnknownQid {
                qid: answer.qid.clone(),
            });
        }
        answers_by_qid.insert(answer.qid.as_str(), answer);
    }

    for question in &question_set.questions {
        if !answers_by_qid.contains_key(question.qid.as_str()) {
            return Err(AnswerError::MissingQid {
                qid: question.qid.clone(),
            });
        }
    }

    let mut validated = Vec::with_capacity(question_set.questions.len());
    for question in &question_set.questions {
        let answer = answers_by_qid
            .get(question.qid.as_str())
            .expect("missing qid checked above");
        validated.push(validate_one(question, answer)?);
    }
    Ok(validated)
}

fn validate_one(question: &Question, answer: &Answer) -> Result<ValidatedAnswer, AnswerError> {
    let qid = question.qid.as_str();
    if response_kind_for_raw_answer_type(question.raw_answer_type).is_some() {
        if !response_matches_raw_answer_type(question.raw_answer_type, &question.response) {
            return Err(AnswerError::InvalidQuestion {
                qid: qid.to_owned(),
                reason: "response does not match raw_answer_type",
            });
        }
    } else if !is_enabled_raw_answer_type(question.raw_answer_type) {
        return Err(AnswerError::InvalidQuestion {
            qid: qid.to_owned(),
            reason: "unsupported question was not rejected",
        });
    }

    match (&question.response, &answer.response) {
        (QuestionResponse::Choice { options }, AnswerResponse::Choice(payload)) => {
            validate_option_keys(qid, options, &payload.option_keys, true)?;
            Ok(ValidatedAnswer::Choice {
                qid: qid.to_owned(),
                option_keys: payload.option_keys.clone(),
            })
        }
        (QuestionResponse::MultiChoice { options }, AnswerResponse::MultiChoice(payload)) => {
            validate_option_keys(qid, options, &payload.option_keys, false)?;
            Ok(ValidatedAnswer::MultiChoice {
                qid: qid.to_owned(),
                option_keys: payload.option_keys.clone(),
            })
        }
        (QuestionResponse::FillBlank { blanks }, AnswerResponse::FillBlank(payload)) => {
            validate_fill_blank(qid, blanks, payload)?;
            Ok(ValidatedAnswer::FillBlank {
                qid: qid.to_owned(),
                blanks: payload.blanks.clone(),
            })
        }
        (QuestionResponse::Judge {}, AnswerResponse::Judge(payload)) => {
            Ok(ValidatedAnswer::Judge {
                qid: qid.to_owned(),
                value: payload.value,
            })
        }
        (QuestionResponse::Text { .. }, AnswerResponse::Text(payload)) => {
            validate_plain_text(&payload.text).map_err(|err| AnswerError::InvalidAnswer {
                qid: qid.to_owned(),
                field: "text.text",
                reason: err.reason(),
            })?;
            Ok(ValidatedAnswer::Text {
                qid: qid.to_owned(),
                text: payload.text.clone(),
            })
        }
        (QuestionResponse::Composite {}, AnswerResponse::Composite(payload)) => {
            validate_composite(qid, question, payload)
        }
        (response, answer_response) => Err(AnswerError::KindMismatch {
            qid: qid.to_owned(),
            expected: response.kind(),
            actual: answer_response.kind(),
        }),
    }
}

fn validate_composite(
    qid: &str,
    question: &Question,
    payload: &CompositeAnswer,
) -> Result<ValidatedAnswer, AnswerError> {
    if !composite_children_supported(&question.children) {
        return Err(AnswerError::InvalidQuestion {
            qid: qid.to_owned(),
            reason: "composite children are missing or invalid",
        });
    }
    let child_qids: HashSet<&str> = question
        .children
        .iter()
        .map(|child| child.qid.as_str())
        .collect();
    for child_qid in payload.answers.keys() {
        if !child_qids.contains(child_qid.as_str()) {
            return Err(AnswerError::UnknownQid {
                qid: child_qid.clone(),
            });
        }
    }
    for child in &question.children {
        if !payload.answers.contains_key(&child.qid) {
            return Err(AnswerError::MissingQid {
                qid: child.qid.clone(),
            });
        }
    }
    for child in &question.children {
        let value = payload
            .answers
            .get(&child.qid)
            .expect("missing child answers checked above");
        validate_composite_child(child, value)?;
    }
    Ok(ValidatedAnswer::Composite {
        qid: qid.to_owned(),
        answers: payload.answers.clone(),
    })
}

fn validate_composite_child(
    child: &Question,
    value: &CompositeChildAnswer,
) -> Result<(), AnswerError> {
    let qid = child.qid.as_str();
    match (&child.response, value) {
        (QuestionResponse::Choice { options }, CompositeChildAnswer::Choice(option_key)) => {
            validate_option_keys(qid, options, std::slice::from_ref(option_key), true)
        }
        (
            QuestionResponse::MultiChoice { options },
            CompositeChildAnswer::MultiChoice(option_keys),
        ) => validate_option_keys(qid, options, option_keys, false),
        (QuestionResponse::FillBlank { blanks }, CompositeChildAnswer::FillBlank(payload)) => {
            validate_fill_blank(qid, blanks, payload)
        }
        (QuestionResponse::Judge {}, CompositeChildAnswer::Judge(_)) => Ok(()),
        (QuestionResponse::Text { .. }, CompositeChildAnswer::Text(payload)) => {
            validate_plain_text(&payload.text).map_err(|err| AnswerError::InvalidAnswer {
                qid: qid.to_owned(),
                field: "text.text",
                reason: err.reason(),
            })
        }
        (response, value) => Err(AnswerError::KindMismatch {
            qid: qid.to_owned(),
            expected: response.kind(),
            actual: value.kind(),
        }),
    }
}

fn validate_option_keys(
    qid: &str,
    options: &[QuestionOption],
    option_keys: &[String],
    exactly_one: bool,
) -> Result<(), AnswerError> {
    let field = if exactly_one {
        "choice.option_keys"
    } else {
        "multi_choice.option_keys"
    };
    if exactly_one {
        if option_keys.len() != 1 {
            return Err(AnswerError::InvalidAnswer {
                qid: qid.to_owned(),
                field,
                reason: "must contain exactly one option key",
            });
        }
    } else {
        if option_keys.is_empty() {
            return Err(AnswerError::InvalidAnswer {
                qid: qid.to_owned(),
                field,
                reason: "must contain at least one option key",
            });
        }
        let mut seen = HashSet::new();
        for key in option_keys {
            if !seen.insert(key.as_str()) {
                return Err(AnswerError::InvalidAnswer {
                    qid: qid.to_owned(),
                    field,
                    reason: "option keys must be unique",
                });
            }
        }
    }

    let known: HashSet<&str> = options.iter().map(|option| option.key.as_str()).collect();
    for key in option_keys {
        if !known.contains(key.as_str()) {
            return Err(AnswerError::InvalidAnswer {
                qid: qid.to_owned(),
                field,
                reason: "option key is not in the question options",
            });
        }
    }
    Ok(())
}

fn validate_fill_blank(
    qid: &str,
    slots: &[BlankSlot],
    payload: &FillBlankAnswer,
) -> Result<(), AnswerError> {
    if slots.is_empty() {
        return Err(AnswerError::InvalidQuestion {
            qid: qid.to_owned(),
            reason: "fill_blank question has no blank slots",
        });
    }
    if slots.len() > MAX_BLANK_SLOTS as usize {
        return Err(AnswerError::InvalidQuestion {
            qid: qid.to_owned(),
            reason: "fill_blank question has too many blank slots",
        });
    }
    if !valid_blank_slots(slots) {
        return Err(AnswerError::InvalidQuestion {
            qid: qid.to_owned(),
            reason: "blank slots must be contiguous from 1",
        });
    }
    if payload.blanks.len() != slots.len() {
        return Err(AnswerError::InvalidAnswer {
            qid: qid.to_owned(),
            field: "fill_blank.blanks",
            reason: "blank count does not match the question slots",
        });
    }
    for (slot, blank) in slots.iter().zip(&payload.blanks) {
        if blank.index != slot.index {
            return Err(AnswerError::InvalidAnswer {
                qid: qid.to_owned(),
                field: "fill_blank.blanks",
                reason: "blank indices must match the question slots in order",
            });
        }
        validate_plain_text(&blank.text).map_err(|err| AnswerError::InvalidAnswer {
            qid: qid.to_owned(),
            field: "fill_blank.blanks",
            reason: err.reason(),
        })?;
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// 答案 JSON Schema（由契约类型派生并按题集收紧）
// ---------------------------------------------------------------------------

const HTML_TAG_PATTERN: &str =
    r"<!--|<!\[CDATA\[|<![A-Za-z]|<\?[A-Za-z]|</?[A-Za-z][A-Za-z0-9:_-]*(?:[\s/][^<>]*)?>";
const FORBIDDEN_CONTROL_PATTERN: &str =
    r"[\u0000-\u0008\u000B\u000C\u000E-\u001F\u007F-\u009F\uFEFF]";

fn plain_text_schema() -> Value {
    json!({
        "type": "string",
        "minLength": 1,
        "maxLength": MAX_ANSWER_TEXT_CHARS,
        "allOf": [
            { "pattern": "\\S" },
            { "not": { "pattern": FORBIDDEN_CONTROL_PATTERN } },
            { "not": { "pattern": HTML_TAG_PATTERN } }
        ]
    })
}

fn payload_schema<T: JsonSchema>() -> Value {
    let mut generator = SchemaSettings::draft2020_12()
        .with(|settings| settings.inline_subschemas = true)
        .into_generator();
    let mut value = generator.subschema_for::<T>().to_value();
    if let Some(object) = value.as_object_mut() {
        object.remove("$schema");
        object.remove("$defs");
        object.insert("additionalProperties".to_owned(), Value::Bool(false));
    }
    value
}

fn override_property(schema: &mut Value, property: &str, value: Value) {
    let object = schema
        .as_object_mut()
        .expect("derived payload schema must be an object");
    let properties = object
        .entry("properties")
        .or_insert_with(|| Value::Object(serde_json::Map::new()))
        .as_object_mut()
        .expect("derived payload properties must be an object");
    properties.insert(property.to_owned(), value);
}

fn option_key_item_schema(options: &[QuestionOption]) -> Value {
    let mut keys: Vec<&str> = Vec::new();
    for option in options {
        if !keys.contains(&option.key.as_str()) {
            keys.push(option.key.as_str());
        }
    }
    if keys.is_empty() {
        json!({ "not": {} })
    } else {
        json!({ "type": "string", "enum": keys })
    }
}

fn question_item_schema(question: &Question) -> Value {
    let qid = question.qid.as_str();
    let (kind, payload) = match &question.response {
        QuestionResponse::Choice { options } => {
            let mut payload = payload_schema::<ChoiceAnswer>();
            override_property(
                &mut payload,
                "option_keys",
                json!({
                    "type": "array",
                    "minItems": 1,
                    "maxItems": 1,
                    "items": option_key_item_schema(options)
                }),
            );
            ("choice", payload)
        }
        QuestionResponse::MultiChoice { options } => {
            let mut payload = payload_schema::<MultiChoiceAnswer>();
            override_property(
                &mut payload,
                "option_keys",
                json!({
                    "type": "array",
                    "minItems": 1,
                    "items": option_key_item_schema(options),
                    "uniqueItems": true
                }),
            );
            ("multi_choice", payload)
        }
        QuestionResponse::FillBlank { blanks } => ("fill_blank", fill_blank_payload_schema(blanks)),
        QuestionResponse::Judge {} => ("judge", payload_schema::<JudgeAnswer>()),
        QuestionResponse::Text { .. } => ("text", text_payload_schema()),
        QuestionResponse::Composite {} => {
            ("composite", composite_payload_schema(&question.children))
        }
        QuestionResponse::Unsupported { .. } => {
            unreachable!("unsupported questions are handled before item schema generation")
        }
    };

    let mut properties = serde_json::Map::new();
    properties.insert("qid".to_owned(), json!({ "const": qid }));
    properties.insert(kind.to_owned(), payload);
    json!({
        "type": "object",
        "additionalProperties": false,
        "required": ["qid", kind],
        "properties": properties
    })
}

fn fill_blank_payload_schema(blanks: &[BlankSlot]) -> Value {
    let mut payload = payload_schema::<FillBlankAnswer>();
    let blanks_schema = if blanks.is_empty() {
        json!({ "not": {} })
    } else {
        let prefix_items: Vec<Value> = blanks
            .iter()
            .map(|slot| {
                let mut item = payload_schema::<BlankAnswer>();
                override_property(
                    &mut item,
                    "index",
                    json!({ "type": "integer", "const": slot.index }),
                );
                override_property(&mut item, "text", plain_text_schema());
                item
            })
            .collect();
        json!({
            "type": "array",
            "minItems": blanks.len(),
            "maxItems": blanks.len(),
            "prefixItems": prefix_items
        })
    };
    override_property(&mut payload, "blanks", blanks_schema);
    payload
}

fn text_payload_schema() -> Value {
    let mut payload = payload_schema::<TextAnswer>();
    override_property(&mut payload, "text", plain_text_schema());
    payload
}

fn composite_payload_schema(children: &[Question]) -> Value {
    if !composite_children_supported(children) {
        return json!({ "not": {} });
    }
    let mut properties = serde_json::Map::new();
    let mut required = Vec::with_capacity(children.len());
    for child in children {
        let child_schema = match &child.response {
            QuestionResponse::Choice { options } => option_key_item_schema(options),
            QuestionResponse::MultiChoice { options } => {
                let item = option_key_item_schema(options);
                if item.get("not").is_some() {
                    json!({ "not": {} })
                } else {
                    json!({
                        "type": "array",
                        "minItems": 1,
                        "uniqueItems": true,
                        "items": item
                    })
                }
            }
            QuestionResponse::FillBlank { blanks } => fill_blank_payload_schema(blanks),
            QuestionResponse::Judge {} => json!({ "type": "boolean" }),
            QuestionResponse::Text { .. } => text_payload_schema(),
            _ => json!({ "not": {} }),
        };
        properties.insert(child.qid.clone(), child_schema);
        required.push(Value::String(child.qid.clone()));
    }
    json!({
        "type": "object",
        "additionalProperties": false,
        "required": ["answers"],
        "properties": {
            "answers": {
                "type": "object",
                "additionalProperties": false,
                "required": required,
                "properties": properties
            }
        }
    })
}

fn blocked_answer_schema(reason: &str) -> Value {
    json!({
        "$schema": "https://json-schema.org/draft/2020-12/schema",
        "title": "AnswerSet",
        "description": reason,
        "not": {}
    })
}

/// 生成该题集对应的答案 JSON Schema（draft 2020-12）。
///
/// 题集含 unsupported 题或题型与 raw code 不一致时，schema 明确拒绝所有答案；否则按
/// qid 逐题限定：单选恰好一个、多选非空唯一、填空按槽位顺序、判断为 bool、简答为纯文本，
/// 并拒绝缺失、重复、未知 qid。与 [`validate_answers`] 使用同一套边界。
pub fn answer_schema(question_set: &QuestionSet) -> Value {
    if let Some(summary) = unsupported_summary(question_set) {
        return blocked_answer_schema(&format!(
            "question set contains {} unsupported question(s); no answers are accepted",
            summary.unsupported_count
        ));
    }
    for question in &question_set.questions {
        if !response_matches_raw_answer_type(question.raw_answer_type, &question.response) {
            return blocked_answer_schema(
                "question set contains an inconsistent question; no answers are accepted",
            );
        }
    }

    let item_schemas: Vec<Value> = question_set
        .questions
        .iter()
        .map(question_item_schema)
        .collect();
    let answers_schema = if item_schemas.is_empty() {
        json!({ "type": "array", "maxItems": 0 })
    } else {
        let per_question: Vec<Value> = item_schemas
            .iter()
            .map(|item| {
                json!({
                    "contains": item,
                    "minContains": 1,
                    "maxContains": 1
                })
            })
            .collect();
        json!({
            "type": "array",
            "minItems": question_set.questions.len(),
            "maxItems": question_set.questions.len(),
            "items": { "oneOf": item_schemas },
            "allOf": per_question
        })
    };

    json!({
        "$schema": "https://json-schema.org/draft/2020-12/schema",
        "title": "AnswerSet",
        "type": "object",
        "additionalProperties": false,
        "required": ["schema_version", "answers"],
        "properties": {
            "schema_version": { "const": AnswerSetVersion::AS_STR },
            "answers": answers_schema
        }
    })
}
