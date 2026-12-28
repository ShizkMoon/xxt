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

mod artifact_validation;
mod model;
mod schema;
mod validation;

#[cfg(test)]
mod tests;

use artifact_validation::*;
use validation::*;

pub use artifact_validation::{
    recheck_validated_artifact, recheck_validated_artifact_with, validate_artifact,
    validate_artifact_with,
};
pub use model::*;
pub use schema::answer_schema;
pub use validation::{answer_set_digest, validate_answers, validate_answers_with};
