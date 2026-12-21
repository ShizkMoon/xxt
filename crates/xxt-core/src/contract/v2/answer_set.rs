//! `xxt.answer-set/v1`（设计 §5.3、§5.5）：v2 答案契约、纯校验与答案 JSON Schema。
//!
//! 答案只按 `qid` 与题目 `response` 同构；选项只引用平台提交值 `key`，不认显示 `label`。
//! 文本只校验 UTF-8 纯文本，不做 HTML 包装或转义（包装属运行时写侧）。错误与 `Debug`
//! 不回显答案内容。

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fmt;

use schemars::generate::SchemaSettings;
use schemars::JsonSchema;
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::{json, Value};
use sha2::{Digest as _, Sha256};

use super::question_set::{
    is_enabled_raw_answer_type, response_kind_for_raw_answer_type, unsupported_summary, BlankSlot,
    Question, QuestionOption, QuestionResponse, QuestionSet, TextMode, UnsupportedSummary,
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
}

impl AnswerResponse {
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
        use serde::de::Error as DeError;

        let mut object = match Value::deserialize(deserializer)? {
            Value::Object(object) => object,
            _ => return Err(D::Error::custom("answer must be a JSON object")),
        };
        let qid = match object.remove("qid") {
            Some(Value::String(qid)) => qid,
            Some(_) => return Err(D::Error::custom("answer.qid must be a string")),
            None => return Err(D::Error::custom("answer.qid is required")),
        };
        if object.len() != 1 {
            return Err(D::Error::custom(
                "answer must contain exactly one response field",
            ));
        }
        let (kind, payload) = object
            .into_iter()
            .next()
            .ok_or_else(|| D::Error::custom("answer response field is required"))?;
        let response = match kind.as_str() {
            "choice" => AnswerResponse::Choice(
                serde_json::from_value::<ChoiceAnswer>(payload)
                    .map_err(|_| D::Error::custom("invalid choice answer"))?,
            ),
            "multi_choice" => AnswerResponse::MultiChoice(
                serde_json::from_value::<MultiChoiceAnswer>(payload)
                    .map_err(|_| D::Error::custom("invalid multi_choice answer"))?,
            ),
            "fill_blank" => AnswerResponse::FillBlank(
                serde_json::from_value::<FillBlankAnswer>(payload)
                    .map_err(|_| D::Error::custom("invalid fill_blank answer"))?,
            ),
            "judge" => AnswerResponse::Judge(
                serde_json::from_value::<JudgeAnswer>(payload)
                    .map_err(|_| D::Error::custom("invalid judge answer"))?,
            ),
            "text" => AnswerResponse::Text(
                serde_json::from_value::<TextAnswer>(payload)
                    .map_err(|_| D::Error::custom("invalid text answer"))?,
            ),
            _ => return Err(D::Error::custom("answer has an unknown response field")),
        };
        Ok(Self { qid, response })
    }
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
}

impl ValidatedAnswer {
    pub fn qid(&self) -> &str {
        match self {
            Self::Choice { qid, .. }
            | Self::MultiChoice { qid, .. }
            | Self::FillBlank { qid, .. }
            | Self::Judge { qid, .. }
            | Self::Text { qid, .. } => qid,
        }
    }

    pub const fn kind(&self) -> &'static str {
        match self {
            Self::Choice { .. } => "choice",
            Self::MultiChoice { .. } => "multi_choice",
            Self::FillBlank { .. } => "fill_blank",
            Self::Judge { .. } => "judge",
            Self::Text { .. } => "text",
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
    if let Some(expected) = response_kind_for_raw_answer_type(question.raw_answer_type) {
        if question.response.kind() != expected {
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
        (
            QuestionResponse::Text {
                mode: TextMode::Short,
            },
            AnswerResponse::Text(payload),
        ) => {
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
        (response, answer_response) => Err(AnswerError::KindMismatch {
            qid: qid.to_owned(),
            expected: response.kind(),
            actual: answer_response.kind(),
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
    let mut seen_slots = HashSet::new();
    for slot in slots {
        if slot.index == 0 || !seen_slots.insert(slot.index) {
            return Err(AnswerError::InvalidQuestion {
                qid: qid.to_owned(),
                reason: "blank slots must be nonzero and unique",
            });
        }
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
        QuestionResponse::FillBlank { blanks } => {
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
            ("fill_blank", payload)
        }
        QuestionResponse::Judge {} => ("judge", payload_schema::<JudgeAnswer>()),
        QuestionResponse::Text {
            mode: TextMode::Short,
        } => {
            let mut payload = payload_schema::<TextAnswer>();
            override_property(&mut payload, "text", plain_text_schema());
            ("text", payload)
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
        let expected = response_kind_for_raw_answer_type(question.raw_answer_type);
        if expected != Some(question.response.kind()) {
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
