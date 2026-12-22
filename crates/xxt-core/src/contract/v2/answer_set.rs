//! `xxt.answer-set/v1`（设计 §5.3、§5.5）：v2 答案契约、纯校验与答案 JSON Schema。
//!
//! 答案只按 `qid` 与题目 `response` 同构；选项只引用平台提交值 `key`，不认显示 `label`。
//! 文本只校验 UTF-8 纯文本，不做 HTML 包装或转义（包装属运行时写侧）。错误与 `Debug`
//! 不回显答案内容。

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fmt;
use std::fmt::Write as _;
use std::fs;
use std::io::{ErrorKind, Read};
use std::path::Path;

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

macro_rules! redacted_debug {
    ($ty:ident, $this:ident { $($field:literal => $value:expr),* $(,)? }) => {
        impl fmt::Debug for $ty {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                let $this = self;
                let _ = $this;
                f.debug_struct(stringify!($ty))$(.field($field, &$value))*.finish()
            }
        }
    };
}

macro_rules! variant_debug {
    ($f:expr, $name:literal, $qid:expr $(, $field:literal => $value:expr)* $(,)?) => {
        $f.debug_struct($name).field("qid", &$qid)$(.field($field, &$value))*.finish()
    };
}

/// 单条文本答案的字符上限（按 Unicode 字符计，与 JSON Schema `maxLength` 一致）。
pub const MAX_ANSWER_TEXT_CHARS: usize = 4096;

/// 单个附件文件的大小上限（200 MiB，与平台上传上限一致）。
pub const MAX_ARTIFACT_BYTES: u64 = 200 * 1024 * 1024;

const IMAGE_EXTENSIONS: &[&str] = &["png", "jpg", "jpeg", "gif", "bmp", "webp"];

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
    bytes
        .iter()
        .enumerate()
        .any(|(index, &byte)| byte == b'<' && html_starts_at(bytes, index))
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

struct AnswerVisitor;

impl<'de> Visitor<'de> for AnswerVisitor {
    type Value = Answer;

    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("an answer object with qid and exactly one response field")
    }

    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Answer, A::Error> {
        parse_answer_map(&mut map)
    }
}

fn parse_answer_map<'de, A: MapAccess<'de>>(map: &mut A) -> Result<Answer, A::Error> {
    let mut qid: Option<String> = None;
    let mut response: Option<AnswerResponse> = None;
    while let Some(key) = map.next_key::<String>()? {
        match key.as_str() {
            "qid" => {
                if qid.is_some() {
                    return Err(A::Error::custom("answer.qid is duplicated"));
                }
                qid = Some(map.next_value()?);
            }
            "choice" => assign(&mut response, AnswerResponse::Choice(map.next_value()?))?,
            "multi_choice" => assign(
                &mut response,
                AnswerResponse::MultiChoice(map.next_value()?),
            )?,
            "fill_blank" => assign(&mut response, AnswerResponse::FillBlank(map.next_value()?))?,
            "judge" => assign(&mut response, AnswerResponse::Judge(map.next_value()?))?,
            "text" => assign(&mut response, AnswerResponse::Text(map.next_value()?))?,
            "composite" => assign(&mut response, AnswerResponse::Composite(map.next_value()?))?,
            _ => return Err(A::Error::custom("answer has an unknown field")),
        }
    }
    let qid = qid.ok_or_else(|| A::Error::custom("answer.qid is required"))?;
    let response = response.ok_or_else(|| A::Error::custom("answer response field is required"))?;
    Ok(Answer { qid, response })
}

impl<'de> Deserialize<'de> for Answer {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        deserializer.deserialize_map(AnswerVisitor)
    }
}

fn assign<E: DeError>(slot: &mut Option<AnswerResponse>, value: AnswerResponse) -> Result<(), E> {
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

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct MultiChoiceAnswer {
    pub option_keys: Vec<String>,
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct BlankAnswer {
    pub index: u32,
    pub text: String,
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

redacted_debug!(ChoiceAnswer, this { "option_keys" => "<redacted>" });
redacted_debug!(MultiChoiceAnswer, this { "option_keys" => "<redacted>" });
redacted_debug!(BlankAnswer, this { "index" => this.index, "text" => "<redacted>" });
redacted_debug!(JudgeAnswer, this { "value" => "<redacted>" });

/// 附件类型：图片走 `<img>` 嵌入，其余文件走 `<a>` 下载链接嵌入。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ArtifactKind {
    Image,
    File,
}

/// answer-set 中的附件声明。`path` 接受本地绝对路径（仅本机来源）或
/// `blob:<sha256>`（当前 profile CAS 中的内容寻址引用），不随答案 JSON 外传本地路径。
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Artifact {
    pub kind: ArtifactKind,
    pub path: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub filename: Option<String>,
    pub mime: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sha256: Option<String>,
}

redacted_debug!(Artifact, this {
    "kind" => this.kind,
    "path" => "<redacted>",
    "filename" => this.filename,
    "mime" => this.mime,
    "sha256" => this.sha256,
});

/// 解析后的附件来源。`Debug` 不输出本地路径。
#[derive(Clone, PartialEq, Eq)]
pub enum ArtifactSource {
    /// 本机绝对路径；仅允许本机来源解析。
    Local(String),
    /// 当前 profile CAS 中的 blob（64 位小写 sha256）。
    Blob(String),
}

impl fmt::Debug for ArtifactSource {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Local(_) => f.write_str("ArtifactSource::Local(<redacted>)"),
            Self::Blob(sha256) => f.debug_tuple("ArtifactSource::Blob").field(sha256).finish(),
        }
    }
}

/// 附件 `path` 语法错误；原因文本不含输入原文。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ArtifactPathError {
    Relative,
    UnsupportedScheme,
    InvalidBlobDigest,
}

impl ArtifactPathError {
    pub const fn reason(self) -> &'static str {
        match self {
            Self::Relative => "artifact path must be absolute or a blob:<sha256> reference",
            Self::UnsupportedScheme => "artifact path scheme is not supported",
            Self::InvalidBlobDigest => {
                "artifact blob sha256 must contain 64 hexadecimal characters"
            }
        }
    }
}

fn has_uri_scheme(raw: &str) -> bool {
    let bytes = raw.as_bytes();
    if bytes.is_empty() || !bytes[0].is_ascii_alphabetic() {
        return false;
    }
    for &byte in &bytes[1..] {
        if byte == b':' {
            return true;
        }
        if !(byte.is_ascii_alphanumeric() || matches!(byte, b'+' | b'-' | b'.')) {
            return false;
        }
    }
    false
}

/// 解析附件 `path`：本地绝对路径或 `blob:<64 位十六进制 sha256>`。
///
/// blob 摘要大小写不敏感，规范化输出小写；相对路径、其它 scheme、非法摘要均拒绝。
pub fn parse_artifact_source(raw: &str) -> Result<ArtifactSource, ArtifactPathError> {
    if let Some(sha256) = raw.strip_prefix("blob:") {
        if sha256.len() == 64 && sha256.bytes().all(|byte| byte.is_ascii_hexdigit()) {
            return Ok(ArtifactSource::Blob(sha256.to_ascii_lowercase()));
        }
        return Err(ArtifactPathError::InvalidBlobDigest);
    }
    if is_contract_absolute_path(raw) {
        return Ok(ArtifactSource::Local(raw.to_owned()));
    }
    if has_uri_scheme(raw) {
        return Err(ArtifactPathError::UnsupportedScheme);
    }
    Err(ArtifactPathError::Relative)
}

/// 与 answer-set schema 一致的绝对路径口径：Unix 以 `/` 开头（schema 不单独区分 `//`，
/// 按 Unix 绝对路径放行），或 Windows 盘符后紧跟分隔符（`C:\\` / `C:/`）。
/// 反斜杠 UNC、盘符相对（`C:foo`）与反斜杠相对路径均拒绝。
fn is_contract_absolute_path(raw: &str) -> bool {
    let bytes = raw.as_bytes();
    if bytes.first() == Some(&b'/') {
        return true;
    }
    bytes.len() >= 3
        && bytes[0].is_ascii_alphabetic()
        && bytes[1] == b':'
        && matches!(bytes[2], b'\\' | b'/')
}

/// 解析器返回的附件内容元数据（大小与 sha256 均来自实际读取/校验）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ArtifactContent {
    pub bytes: u64,
    pub sha256: String,
}

/// 附件内容解析失败；`Missing` 映射为 `InputMissing`，`Invalid` 映射为校验失败。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ArtifactResolveError {
    Missing,
    Invalid(&'static str),
}

/// 附件内容解析器：按来源读取并校验内容，错误文本不得包含服务器路径。
pub trait ArtifactResolver {
    fn resolve(&self, source: &ArtifactSource) -> Result<ArtifactContent, ArtifactResolveError>;

    /// 只读预览钩子：允许尚未物化到 CAS 的 `blob:<sha256>` 声明通过元数据校验。
    /// 默认拒绝；实现只能在只读预览路径返回 `true`，提交路径必须返回 `false`。
    fn accepts_declared_blob(&self, _sha256: &str) -> bool {
        false
    }
}

/// 默认解析器：只解析本机绝对路径（流式读取并复算 sha256）；blob 需 CAS 解析器。
#[derive(Debug, Clone, Copy, Default)]
pub struct LocalArtifactResolver;

impl ArtifactResolver for LocalArtifactResolver {
    fn resolve(&self, source: &ArtifactSource) -> Result<ArtifactContent, ArtifactResolveError> {
        match source {
            ArtifactSource::Local(path) => read_artifact_bytes(path)
                .map(|(bytes, sha256)| ArtifactContent { bytes, sha256 })
                .map_err(|err| ArtifactResolveError::Invalid(err.reason())),
            ArtifactSource::Blob(_) => Err(ArtifactResolveError::Invalid(
                "blob artifact requires a CAS resolver",
            )),
        }
    }
}

/// 校验并读取字节摘要后的附件；`Debug` 隐藏本地路径。
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ValidatedArtifact {
    pub kind: ArtifactKind,
    pub path: String,
    /// 上传与嵌入使用的最终文件名：优先 `filename`，否则取 `path` 的末段。
    pub filename: String,
    pub mime: String,
    pub sha256: String,
    pub bytes: u64,
}

redacted_debug!(ValidatedArtifact, this {
    "kind" => this.kind,
    "path" => "<redacted>",
    "filename" => "<redacted>",
    "mime" => this.mime,
    "sha256" => this.sha256,
    "bytes" => this.bytes,
});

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

fn hex_encode(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        let _ = write!(out, "{byte:02x}");
    }
    out
}

/// `artifacts` 省略与显式空数组语义相同：摘要前统一折叠为 `None`，保持旧答案摘要不变。
fn normalize_empty_artifacts(text: &mut TextAnswer) {
    if text.artifacts.as_ref().is_some_and(Vec::is_empty) {
        text.artifacts = None;
    }
}

/// 答案包摘要：按 qid 排序、多选 option_keys 排序后取规范 JSON 的 sha256。
///
/// 同一组答案不因文件条目顺序、多选选项顺序、空 artifacts 的两种写法不同而改变业务键。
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
            AnswerResponse::Text(text) => normalize_empty_artifacts(text),
            AnswerResponse::Composite(composite) => {
                for child in composite.answers.values_mut() {
                    match child {
                        CompositeChildAnswer::MultiChoice(option_keys) => option_keys.sort(),
                        CompositeChildAnswer::FillBlank(blank) => {
                            blank.blanks.sort_by_key(|item| item.index);
                        }
                        CompositeChildAnswer::Text(text) => normalize_empty_artifacts(text),
                        CompositeChildAnswer::Choice(_) | CompositeChildAnswer::Judge(_) => {}
                    }
                }
            }
            AnswerResponse::Judge(_) => {}
        }
    }
    let canonical =
        super::question_set::canonical_json(&normalized).expect("AnswerSet must serialize to JSON");
    hex_encode(&Sha256::digest(canonical.as_bytes()))
}

macro_rules! qid_error {
    ($fn_name:ident, $variant:ident $(, $field:ident: $ty:ty)*) => {
        fn $fn_name(qid: &str $(, $field: $ty)*) -> AnswerError {
            AnswerError::$variant { qid: qid.into() $(, $field)* }
        }
    };
}

qid_error!(duplicate_qid, DuplicateQid);
qid_error!(unknown_qid, UnknownQid);
qid_error!(missing_qid, MissingQid);
qid_error!(invalid_question, InvalidQuestion, reason: &'static str);
qid_error!(artifact_missing, ArtifactMissing, field: &'static str);
qid_error!(invalid_answer, InvalidAnswer, field: &'static str, reason: &'static str);

/// 校验答案包：unsupported 题集优先拦下；随后检查 qid 完整性并逐题强类型校验。
///
/// 返回的 `Vec<ValidatedAnswer>` 按题集题目顺序排列；任何错误都不回显答案文本。
pub fn validate_answers(
    question_set: &QuestionSet,
    answer_set: &AnswerSet,
) -> Result<Vec<ValidatedAnswer>, AnswerError> {
    validate_answers_with(question_set, answer_set, &LocalArtifactResolver)
}

/// 用指定解析器校验答案包：附件来源解析与来源隔离由解析器负责。
pub fn validate_answers_with(
    question_set: &QuestionSet,
    answer_set: &AnswerSet,
    resolver: &dyn ArtifactResolver,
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
            return Err(invalid_question(
                question.qid.as_str(),
                "duplicate question qid",
            ));
        }
    }

    let mut seen_answers: HashSet<&str> = HashSet::new();
    for answer in &answer_set.answers {
        if !seen_answers.insert(answer.qid.as_str()) {
            return Err(duplicate_qid(&answer.qid));
        }
    }

    let mut answers_by_qid: HashMap<&str, &Answer> = HashMap::new();
    for answer in &answer_set.answers {
        if !questions_by_qid.contains_key(answer.qid.as_str()) {
            return Err(unknown_qid(&answer.qid));
        }
        answers_by_qid.insert(answer.qid.as_str(), answer);
    }

    for question in &question_set.questions {
        if !answers_by_qid.contains_key(question.qid.as_str()) {
            return Err(missing_qid(&question.qid));
        }
    }

    let mut validated = Vec::with_capacity(question_set.questions.len());
    for question in &question_set.questions {
        let answer = answers_by_qid
            .get(question.qid.as_str())
            .expect("missing qid checked above");
        validated.push(validate_one(question, answer, resolver)?);
    }
    Ok(validated)
}

fn validate_one(
    question: &Question,
    answer: &Answer,
    resolver: &dyn ArtifactResolver,
) -> Result<ValidatedAnswer, AnswerError> {
    let qid = question.qid.as_str();
    let invalid = |reason| invalid_question(qid, reason);
    if response_kind_for_raw_answer_type(question.raw_answer_type).is_some() {
        if !response_matches_raw_answer_type(question.raw_answer_type, &question.response) {
            return Err(invalid("response does not match raw_answer_type"));
        }
    } else if !is_enabled_raw_answer_type(question.raw_answer_type) {
        return Err(invalid("unsupported question was not rejected"));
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
            validate_plain_text(&payload.text)
                .map_err(|err| invalid_answer(qid, "text.text", err.reason()))?;
            let artifacts = validate_artifacts(qid, payload.artifacts.as_deref(), resolver)?;
            Ok(ValidatedAnswer::Text {
                qid: qid.to_owned(),
                text: payload.text.clone(),
                artifacts,
            })
        }
        (QuestionResponse::Composite {}, AnswerResponse::Composite(payload)) => {
            validate_composite(qid, question, payload, resolver)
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
    resolver: &dyn ArtifactResolver,
) -> Result<ValidatedAnswer, AnswerError> {
    if !composite_children_supported(&question.children) {
        return Err(invalid_question(
            qid,
            "composite children are missing or invalid",
        ));
    }
    let child_qids: HashSet<&str> = question
        .children
        .iter()
        .map(|child| child.qid.as_str())
        .collect();
    for child_qid in payload.answers.keys() {
        if !child_qids.contains(child_qid.as_str()) {
            return Err(unknown_qid(child_qid));
        }
    }
    for child in &question.children {
        if !payload.answers.contains_key(&child.qid) {
            return Err(missing_qid(&child.qid));
        }
    }
    for child in &question.children {
        validate_composite_child(child, &payload.answers[&child.qid], resolver)?;
    }
    Ok(ValidatedAnswer::Composite {
        qid: qid.to_owned(),
        answers: payload.answers.clone(),
    })
}

fn validate_composite_child(
    child: &Question,
    value: &CompositeChildAnswer,
    resolver: &dyn ArtifactResolver,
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
            validate_plain_text(&payload.text)
                .map_err(|err| invalid_answer(qid, "text.text", err.reason()))?;
            validate_artifacts(qid, payload.artifacts.as_deref(), resolver)?;
            Ok(())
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
    let invalid = |reason| invalid_answer(qid, field, reason);
    if exactly_one {
        if option_keys.len() != 1 {
            return Err(invalid("must contain exactly one option key"));
        }
    } else {
        if option_keys.is_empty() {
            return Err(invalid("must contain at least one option key"));
        }
        let unique: HashSet<&str> = option_keys.iter().map(String::as_str).collect();
        if unique.len() != option_keys.len() {
            return Err(invalid("option keys must be unique"));
        }
    }

    let known: HashSet<&str> = options.iter().map(|option| option.key.as_str()).collect();
    for key in option_keys {
        if !known.contains(key.as_str()) {
            return Err(invalid("option key is not in the question options"));
        }
    }
    Ok(())
}

fn validate_fill_blank(
    qid: &str,
    slots: &[BlankSlot],
    payload: &FillBlankAnswer,
) -> Result<(), AnswerError> {
    let invalid_q = |reason| invalid_question(qid, reason);
    let invalid = |reason| invalid_answer(qid, "fill_blank.blanks", reason);
    if slots.is_empty() {
        return Err(invalid_q("fill_blank question has no blank slots"));
    }
    if slots.len() > MAX_BLANK_SLOTS as usize {
        return Err(invalid_q("fill_blank question has too many blank slots"));
    }
    if !valid_blank_slots(slots) {
        return Err(invalid_q("blank slots must be contiguous from 1"));
    }
    if payload.blanks.len() != slots.len() {
        return Err(invalid("blank count does not match the question slots"));
    }
    for (slot, blank) in slots.iter().zip(&payload.blanks) {
        if blank.index != slot.index {
            return Err(invalid(
                "blank indices must match the question slots in order",
            ));
        }
        validate_plain_text(&blank.text).map_err(|err| invalid(err.reason()))?;
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// 附件校验（D59）
// ---------------------------------------------------------------------------

enum ArtifactReadError {
    NotFound,
    NotAccessible,
    Symlink,
    NotRegular,
    Empty,
    TooLarge,
    Changed,
    Unreadable,
}

impl ArtifactReadError {
    const fn reason(self) -> &'static str {
        match self {
            Self::NotFound => "artifact file does not exist",
            Self::NotAccessible => "artifact file is not accessible",
            Self::Symlink => "artifact path must not be a symbolic link",
            Self::NotRegular => "artifact path must be a regular file",
            Self::Empty => "artifact file is empty",
            Self::TooLarge => "artifact exceeds 200 MiB limit",
            Self::Changed => "artifact file changed while it was read",
            Self::Unreadable => "artifact file could not be read",
        }
    }
}

fn read_artifact_bytes(path: &str) -> Result<(u64, String), ArtifactReadError> {
    // 拒绝父目录中的符号链接，避免校验与上传经由不同解析路径落到别的文件。
    // 校验后到上传打开文件之间仍有 TOCTOU 窗口；调用方在上传前用
    // `recheck_validated_artifact` 再校验一次字节与摘要。
    for ancestor in Path::new(path).ancestors().skip(1) {
        if fs::symlink_metadata(ancestor).is_ok_and(|meta| meta.file_type().is_symlink()) {
            return Err(ArtifactReadError::Symlink);
        }
    }
    let metadata = match fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(err) if err.kind() == ErrorKind::NotFound => return Err(ArtifactReadError::NotFound),
        Err(_) => return Err(ArtifactReadError::NotAccessible),
    };
    let file_type = metadata.file_type();
    if file_type.is_symlink() {
        return Err(ArtifactReadError::Symlink);
    }
    if !file_type.is_file() {
        return Err(ArtifactReadError::NotRegular);
    }
    let expected_bytes = metadata.len();
    if expected_bytes == 0 {
        return Err(ArtifactReadError::Empty);
    }
    if expected_bytes > MAX_ARTIFACT_BYTES {
        return Err(ArtifactReadError::TooLarge);
    }
    let mut file = fs::File::open(path).map_err(|err| {
        if err.kind() == ErrorKind::NotFound {
            ArtifactReadError::NotFound
        } else {
            ArtifactReadError::Unreadable
        }
    })?;
    let mut hasher = Sha256::new();
    let mut buffer = [0u8; 64 * 1024];
    let mut total = 0u64;
    loop {
        let read = match file.read(&mut buffer) {
            Ok(0) => break,
            Ok(read) => read,
            Err(err) if err.kind() == ErrorKind::Interrupted => continue,
            Err(_) => return Err(ArtifactReadError::Unreadable),
        };
        total = total.saturating_add(read as u64);
        if total > MAX_ARTIFACT_BYTES {
            return Err(ArtifactReadError::TooLarge);
        }
        hasher.update(&buffer[..read]);
    }
    if total == 0 {
        return Err(ArtifactReadError::Empty);
    }
    if total != expected_bytes {
        return Err(ArtifactReadError::Changed);
    }
    Ok((total, hex_encode(&hasher.finalize())))
}

fn is_image_extension(extension: &str) -> bool {
    IMAGE_EXTENSIONS.contains(&extension)
}

fn valid_mime_token(token: &str) -> bool {
    !token.is_empty()
        && token.bytes().all(|byte| {
            byte.is_ascii_alphanumeric()
                || matches!(
                    byte,
                    b'!' | b'#' | b'$' | b'&' | b'^' | b'_' | b'.' | b'+' | b'-'
                )
        })
}

fn valid_mime(mime: &str) -> bool {
    let Some((major, minor)) = mime.split_once('/') else {
        return false;
    };
    valid_mime_token(major) && valid_mime_token(minor)
}

fn is_image_mime(mime: &str) -> bool {
    mime.split_once('/')
        .is_some_and(|(major, _)| major.eq_ignore_ascii_case("image"))
}

fn extension_of(name: &str) -> Option<String> {
    let (_, extension) = name.rsplit_once('.')?;
    if extension.is_empty() {
        return None;
    }
    Some(extension.to_ascii_lowercase())
}

fn path_extension_of(path: &str) -> Option<String> {
    Path::new(path)
        .extension()
        .and_then(|extension| extension.to_str())
        .map(str::to_ascii_lowercase)
}

fn validate_artifact_filename(name: &str) -> Option<&'static str> {
    if name.trim().is_empty() || name == "." || name == ".." {
        return Some("artifact filename is empty");
    }
    if name.chars().count() > 255 {
        return Some("artifact filename is too long");
    }
    if name
        .chars()
        .any(|ch| ch == '/' || ch == '\\' || ch.is_control() || ch == '\u{FEFF}')
    {
        return Some("artifact filename contains a path separator or control character");
    }
    None
}

/// 校验单个附件并返回快照；失败原因不含本地路径。校验顺序遵循 D59。
pub fn validate_artifact(qid: &str, artifact: &Artifact) -> Result<ValidatedArtifact, AnswerError> {
    validate_artifact_with(qid, artifact, &LocalArtifactResolver)
}

/// 用指定解析器校验单个附件：本地绝对路径或当前 profile 的 blob。
pub fn validate_artifact_with(
    qid: &str,
    artifact: &Artifact,
    resolver: &dyn ArtifactResolver,
) -> Result<ValidatedArtifact, AnswerError> {
    let path_err = |reason| invalid_answer(qid, "artifact.path", reason);
    let sha_err = |reason| invalid_answer(qid, "artifact.sha256", reason);
    let name_err = |reason| invalid_answer(qid, "artifact.filename", reason);
    let mime_err = |reason| invalid_answer(qid, "artifact.mime", reason);
    let source = parse_artifact_source(&artifact.path).map_err(|err| path_err(err.reason()))?;
    let mut bytes_verified = true;
    let content = match resolver.resolve(&source) {
        Ok(content) => content,
        Err(ArtifactResolveError::Missing) => match &source {
            ArtifactSource::Blob(sha256) if resolver.accepts_declared_blob(sha256) => {
                // 预览不能确认未上传字节；仅继续校验摘要与元数据，bytes 不参与预览表单。
                bytes_verified = false;
                ArtifactContent {
                    bytes: 0,
                    sha256: sha256.clone(),
                }
            }
            _ => return Err(artifact_missing(qid, "artifact.path")),
        },
        Err(ArtifactResolveError::Invalid(reason)) => return Err(path_err(reason)),
    };
    if bytes_verified {
        if content.bytes == 0 {
            return Err(path_err("artifact file is empty"));
        }
        if content.bytes > MAX_ARTIFACT_BYTES {
            return Err(path_err("artifact exceeds 200 MiB limit"));
        }
    }
    if content.sha256.len() != 64 || !content.sha256.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return Err(path_err("artifact content digest is invalid"));
    }
    let bytes = content.bytes;
    let sha256 = content.sha256.to_ascii_lowercase();
    if let Some(expected) = &artifact.sha256 {
        let expected_valid =
            expected.len() == 64 && expected.bytes().all(|byte| byte.is_ascii_hexdigit());
        if !expected_valid {
            return Err(sha_err("sha256 must contain 64 hexadecimal characters"));
        }
        if !sha256.eq_ignore_ascii_case(expected) {
            return Err(sha_err("sha256 does not match file contents"));
        }
    }
    let canonical_path = match &source {
        ArtifactSource::Local(path) => path.clone(),
        ArtifactSource::Blob(sha256) => format!("blob:{sha256}"),
    };
    let filename = match &artifact.filename {
        Some(filename) => filename.clone(),
        None => match &source {
            ArtifactSource::Blob(_) => return Err(name_err("artifact filename is missing")),
            ArtifactSource::Local(path) => Path::new(path)
                .file_name()
                .and_then(|name| name.to_str())
                .map(str::to_owned)
                .ok_or_else(|| name_err("artifact filename is missing"))?,
        },
    };
    if let Some(reason) = validate_artifact_filename(&filename) {
        return Err(name_err(reason));
    }
    if artifact.mime.len() > 255 || !valid_mime(&artifact.mime) {
        return Err(mime_err("mime must have type/subtype form"));
    }
    let name_extension = extension_of(&filename);
    let path_extension = match &source {
        ArtifactSource::Local(path) => path_extension_of(path),
        ArtifactSource::Blob(_) => None,
    };
    match artifact.kind {
        ArtifactKind::Image => {
            if !name_extension.as_deref().is_some_and(is_image_extension) {
                return Err(path_err(
                    "image artifact requires a png/jpg/jpeg/gif/bmp/webp extension",
                ));
            }
            if path_extension
                .as_deref()
                .is_some_and(|extension| !is_image_extension(extension))
            {
                return Err(path_err(
                    "artifact path extension conflicts with image kind",
                ));
            }
            if !is_image_mime(&artifact.mime) {
                return Err(mime_err("image artifact requires image/* mime"));
            }
        }
        ArtifactKind::File => {
            if name_extension.as_deref().is_some_and(is_image_extension)
                || path_extension.as_deref().is_some_and(is_image_extension)
            {
                return Err(path_err("artifact extension conflicts with file kind"));
            }
            if is_image_mime(&artifact.mime) {
                return Err(mime_err("file artifact requires non-image mime"));
            }
        }
    }
    Ok(ValidatedArtifact {
        kind: artifact.kind,
        path: canonical_path,
        filename,
        mime: artifact.mime.clone(),
        sha256,
        bytes,
    })
}

fn validate_artifacts(
    qid: &str,
    artifacts: Option<&[Artifact]>,
    resolver: &dyn ArtifactResolver,
) -> Result<Vec<ValidatedArtifact>, AnswerError> {
    artifacts
        .unwrap_or(&[])
        .iter()
        .map(|artifact| validate_artifact_with(qid, artifact, resolver))
        .collect()
}

/// 上传前重新校验文件快照：防止在校验与上传之间文件被替换、改大小或改内容。
pub fn recheck_validated_artifact(
    qid: &str,
    artifact: &ValidatedArtifact,
) -> Result<(), AnswerError> {
    recheck_validated_artifact_with(qid, artifact, &LocalArtifactResolver)
}

/// 用指定解析器复核快照：blob 走 CAS 校验，本地路径重新读文件。
pub fn recheck_validated_artifact_with(
    qid: &str,
    artifact: &ValidatedArtifact,
    resolver: &dyn ArtifactResolver,
) -> Result<(), AnswerError> {
    let path_err = |reason| invalid_answer(qid, "artifact.path", reason);
    let source = parse_artifact_source(&artifact.path).map_err(|err| path_err(err.reason()))?;
    let content = resolver.resolve(&source).map_err(|err| match err {
        ArtifactResolveError::Missing => artifact_missing(qid, "artifact.path"),
        ArtifactResolveError::Invalid(reason) => path_err(reason),
    })?;
    if content.bytes != artifact.bytes || content.sha256.to_ascii_lowercase() != artifact.sha256 {
        return Err(path_err("artifact file changed since validation"));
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

fn override_properties(schema: &mut Value, properties: Value) {
    for (name, value) in properties
        .as_object()
        .expect("override properties must be an object")
    {
        override_property(schema, name, value.clone());
    }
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
                override_properties(
                    &mut item,
                    json!({
                        "index": { "type": "integer", "const": slot.index },
                        "text": plain_text_schema()
                    }),
                );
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

fn artifact_payload_schema() -> Value {
    let mut schema = payload_schema::<Artifact>();
    override_properties(
        &mut schema,
        json!({
            "path": {
                "type": "string",
                "minLength": 1,
                "pattern": "^(?:/|[A-Za-z]:[\\\\/]|blob:[0-9A-Fa-f]{64}$)"
            },
            "filename": {
                "oneOf": [
                    { "type": "null" },
                    {
                        "type": "string",
                        "minLength": 1,
                        "maxLength": 255,
                        "allOf": [
                            { "pattern": "\\S" },
                            { "pattern": "^[^/\\\\\\u0000-\\u001F\\u007F-\\u009F\\uFEFF]+$" },
                            { "not": { "enum": [".", ".."] } }
                        ]
                    }
                ]
            },
            "mime": {
                "type": "string",
                "minLength": 3,
                "maxLength": 255,
                "pattern": "^[A-Za-z0-9!#$&^_.+-]+/[A-Za-z0-9!#$&^_.+-]+$"
            },
            "sha256": {
                "oneOf": [
                    { "type": "null" },
                    {
                        "type": "string",
                        "pattern": "^[0-9A-Fa-f]{64}$"
                    }
                ]
            }
        }),
    );
    schema
}

fn text_payload_schema() -> Value {
    let mut payload = payload_schema::<TextAnswer>();
    override_properties(
        &mut payload,
        json!({
            "text": plain_text_schema(),
            "artifacts": {
                "oneOf": [
                    { "type": "null" },
                    {
                        "type": "array",
                        "items": artifact_payload_schema()
                    }
                ]
            }
        }),
    );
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

#[cfg(test)]
mod tests {
    use super::*;

    struct PreviewResolver(String);

    impl ArtifactResolver for PreviewResolver {
        fn resolve(&self, _: &ArtifactSource) -> Result<ArtifactContent, ArtifactResolveError> {
            Err(ArtifactResolveError::Missing)
        }

        fn accepts_declared_blob(&self, sha256: &str) -> bool {
            sha256 == self.0
        }
    }

    #[test]
    fn parse_artifact_source_matches_contract_path_rules() {
        let p = parse_artifact_source;
        let sha = "A".repeat(64);
        let blob = p(&format!("blob:{sha}")).unwrap();
        assert_eq!(blob, ArtifactSource::Blob(sha.to_ascii_lowercase()));
        for raw in ["/tmp/a.png", "C:\\a.png", "c:/a.png"] {
            assert!(matches!(p(raw), Ok(ArtifactSource::Local(_))), "{raw}");
        }
        for raw in ["\\\\server\\share\\a.png", "dir\\a.png", "\\a.png"] {
            assert_eq!(p(raw).unwrap_err(), ArtifactPathError::Relative, "{raw}");
        }
        let upper_blob = format!("BLOB:{sha}");
        for raw in ["C:foo", upper_blob.as_str(), "file:///a.png"] {
            let err = p(raw).unwrap_err();
            assert_eq!(err, ArtifactPathError::UnsupportedScheme, "{raw}");
        }
        for raw in [
            "blob:xyz".to_string(),
            format!("blob:{}", "a".repeat(63)),
            format!("blob:{}", "a".repeat(65)),
        ] {
            let err = p(&raw).unwrap_err();
            assert_eq!(err, ArtifactPathError::InvalidBlobDigest, "{raw}");
        }
    }

    #[test]
    fn declared_blob_preview_skips_bytes_but_enforces_metadata() {
        let sha = "a".repeat(64);
        let resolver = PreviewResolver(sha.clone());
        let artifact = Artifact {
            kind: ArtifactKind::Image,
            path: format!("blob:{sha}"),
            filename: Some("preview.png".to_string()),
            mime: "image/png".to_string(),
            sha256: Some(sha.to_ascii_uppercase()),
        };
        let validated = validate_artifact_with("q1", &artifact, &resolver).unwrap();
        assert_eq!(validated.bytes, 0);
        assert_eq!(validated.sha256, sha);
        assert_eq!(validated.filename, "preview.png");

        let err = validate_artifact_with("q1", &artifact, &LocalArtifactResolver).unwrap_err();
        assert!(
            err.to_string()
                .contains("blob artifact requires a CAS resolver"),
            "{err}"
        );

        let other = PreviewResolver("b".repeat(64));
        let err = validate_artifact_with("q1", &artifact, &other).unwrap_err();
        assert!(
            matches!(err, AnswerError::ArtifactMissing { .. }),
            "{err:?}"
        );

        let check_err = |bad: &Artifact, text: &str| {
            let err = validate_artifact_with("q1", bad, &resolver).unwrap_err();
            assert!(err.to_string().contains(text), "{err}");
        };
        let mut bad = artifact.clone();
        bad.filename = None;
        check_err(&bad, "artifact filename is missing");
        bad = artifact.clone();
        bad.sha256 = Some("c".repeat(64));
        check_err(&bad, "sha256 does not match file contents");
        bad = artifact.clone();
        bad.kind = ArtifactKind::File;
        check_err(&bad, "artifact extension conflicts with file kind");
    }
}
