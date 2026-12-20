//! `xxt.answer-set/v1`（architecture.md §7）：Agent 交给 xxt 的答案包。

use std::collections::{HashMap, HashSet};
use std::fmt;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::{Map as JsonMap, Value};

use super::question_set::{ChildResponse, Question, QuestionOption, QuestionSet, Response, Target};
use super::{nonzero_u32, required_nullable, AnswerSetVersion, ContractError, ErrorType};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AnswerSet {
    pub schema_version: AnswerSetVersion,
    /// 从 question-set 逐字段复制；不相等即拒收（退出码 2）。
    pub target: Target,
    pub answers: Vec<Answer>,
}

/// 六种答案类型，tagged union（architecture.md §7.2）。`type` 之外的字段由 `type` 决定。
///
/// `deny_unknown_fields` 在内部 tag 的枚举上只对结构体变体生效，这六个变体都是结构体，
/// 所以变体内部的未知键也是错误（§7.2「未知字段一律拒收」）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum Answer {
    Choice {
        qid: String,
        /// 恰好一个元素，值是 option 的 `key`。
        choices: Vec<String>,
    },
    MultiChoice {
        qid: String,
        /// 至少一个元素，互不重复；排序由 xxt 做。
        choices: Vec<String>,
    },
    Judge {
        qid: String,
        value: bool,
    },
    FillBlank {
        qid: String,
        blanks: Vec<Blank>,
    },
    Text {
        qid: String,
        text: String,
        artifacts: Vec<Artifact>,
    },
    Composite {
        qid: String,
        children: Vec<ChildAnswer>,
    },
}

/// 组合题子答案用 `id` 而不是 `qid`，与 question-set 的 `children[].id` 一致。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum ChildAnswer {
    Choice {
        id: String,
        choices: Vec<String>,
    },
    MultiChoice {
        id: String,
        choices: Vec<String>,
    },
    Judge {
        id: String,
        value: bool,
    },
    FillBlank {
        id: String,
        blanks: Vec<Blank>,
    },
    Text {
        id: String,
        text: String,
        artifacts: Vec<Artifact>,
    },
}

/// 空位序号到文本的映射，不是从 0 起的数组下标：平台字段是 `answerEditor{qid}{n}`，n 从 1 起。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Blank {
    #[serde(deserialize_with = "nonzero_u32")]
    pub index: u32,
    pub text: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ArtifactKind {
    Image,
    File,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Artifact {
    pub kind: ArtifactKind,
    /// 绝对路径，指向调用方机器上的普通文件。
    pub path: String,
    /// 键必填，值可为 null。
    #[serde(deserialize_with = "required_nullable")]
    pub filename: Option<String>,
    #[serde(deserialize_with = "required_nullable")]
    pub mime: Option<String>,
    #[serde(deserialize_with = "required_nullable")]
    pub sha256: Option<String>,
}

impl Answer {
    pub fn qid(&self) -> &str {
        match self {
            Self::Choice { qid, .. }
            | Self::MultiChoice { qid, .. }
            | Self::Judge { qid, .. }
            | Self::FillBlank { qid, .. }
            | Self::Text { qid, .. }
            | Self::Composite { qid, .. } => qid,
        }
    }
}

impl ChildAnswer {
    pub fn id(&self) -> &str {
        match self {
            Self::Choice { id, .. }
            | Self::MultiChoice { id, .. }
            | Self::Judge { id, .. }
            | Self::FillBlank { id, .. }
            | Self::Text { id, .. } => id,
        }
    }
}

// ---------------------------------------------------------------------------
// 校验（架构 §7.3-§7.4、D68）
// ---------------------------------------------------------------------------

/// 单个文件的上限，与参考实现 `upload.py:20-23` 同值。
pub const MAX_ARTIFACT_BYTES: u64 = 200 * 1024 * 1024;

/// artifact 文件探测得到的元信息：是否存在由 `Err(NotFound)` 表示。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ArtifactMetadata {
    pub bytes: u64,
    pub is_symlink: bool,
    pub is_file: bool,
}

/// 探测失败的原因。IO 文本由运行时生成，core 只负责转成带字段路径的错误。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProbeError {
    NotFound,
    /// 读取元信息失败。
    Io(String),
    /// 读取文件内容（复算 sha256）失败。
    Read(String),
}

/// artifact 的文件访问端口：core 只依赖这个 trait，实现放在运行时。
pub trait ArtifactProbe {
    fn metadata(&self, path: &Path) -> Result<ArtifactMetadata, ProbeError>;
    fn sha256(&self, path: &Path) -> Result<String, ProbeError>;
}

/// 平台不渲染这些，交上去等于交一个空附件（architecture.md:806-808）。
const EXECUTABLE_EXTENSIONS: [&str; 7] = ["exe", "dll", "msi", "bat", "cmd", "ps1", "sh"];

const EXECUTABLE_MIMES: [&str; 6] = [
    "application/x-msdownload",
    "application/x-msdos-program",
    "application/x-msi",
    "application/x-sh",
    "application/x-bat",
    "application/x-powershell",
];

/// 一条拒收理由。`path` 是 JSON 字段路径，例如 `answers[2].choices`。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FieldError {
    pub path: String,
    pub message: String,
    pub hint: Option<String>,
}

impl FieldError {
    pub fn new(path: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            path: path.into(),
            message: message.into(),
            hint: None,
        }
    }

    pub fn with_hint(mut self, hint: impl Into<String>) -> Self {
        self.hint = Some(hint.into());
        self
    }
}

impl fmt::Display for FieldError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: {}", self.path, self.message)
    }
}

/// 整份错误表只能落成一个 `InputInvalid`：`cli::exit` 按它给退出码 2。
///
/// 只把第一条放进 `message`，其余计数放括号里：Agent 先改第一条，再跑一次就能看到下一条。
pub fn contract_error(errors: &[FieldError]) -> ContractError {
    let Some(first) = errors.first() else {
        return ContractError::input_invalid(
            "answer-set 校验失败",
            "修正 answers.json 后重试；校验阶段未发出任何网络请求",
        );
    };
    let mut message = first.to_string();
    if errors.len() > 1 {
        message.push_str(&format!("（另有 {} 处错误）", errors.len() - 1));
    }
    let hint = first
        .hint
        .clone()
        .unwrap_or_else(|| "修正 answers.json 后重试；校验阶段未发出任何网络请求".to_owned());
    ContractError {
        error_type: ErrorType::InputInvalid,
        message,
        hint: Some(hint),
    }
}

/// question-set 里有、答案包里没有的题。`--allow-partial` 放行后由调用方写成 warnings。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MissingQuestion {
    pub qid: String,
    pub number: u32,
}

/// 通过校验的 artifact：路径、字节数与推断后的文件名、mime 都已就位，B4 直接拿去上传。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedArtifact {
    pub qid: String,
    /// 组合题子答案的 id；非组合题为 None。
    pub child_id: Option<String>,
    /// 在该答案 `artifacts` 数组里的下标。
    pub index: usize,
    pub kind: ArtifactKind,
    pub path: PathBuf,
    pub filename: String,
    pub mime: String,
    pub bytes: u64,
    /// 只有答案包里给了 sha256 才会填：那是复算并比对过的值。
    pub sha256: Option<String>,
}

/// 两段校验的共同产物。静态阶段 `missing` 恒为空，与 question-set 比对后才有值。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Validated {
    pub artifacts: Vec<ResolvedArtifact>,
    pub missing: Vec<MissingQuestion>,
}

/// 连 schema 与契约类型一起读：反序列化前先按字段路径检查一遍。
///
/// `serde` 的 `unknown field` 只给行列号，不给 `answers[2].choices` 这样的路径，而退出码 2
/// 的消息必须能指到字段。所以先走一次 `Value` 上的结构检查，再交给 `AnswerSet` 反序列化；
/// 结构检查通过后第二次反序列化不应失败，真失败说明两处定义分叉，按 `$` 报出来。
pub fn parse(bytes: &[u8]) -> Result<AnswerSet, Vec<FieldError>> {
    let value: Value = match serde_json::from_slice(bytes) {
        Ok(value) => value,
        Err(err) => {
            return Err(vec![FieldError::new("$", format!("不是合法 JSON：{err}"))]);
        }
    };
    let mut errors = Vec::new();
    check_document(&value, &mut errors);
    if !errors.is_empty() {
        return Err(errors);
    }
    serde_json::from_value(value).map_err(|err| {
        vec![FieldError::new(
            "$",
            format!("answer-set 与契约类型不一致：{err}"),
        )]
    })
}

/// 静态校验：字段约束、重复 qid、artifact 六步。不触网，也不看 question-set。
pub fn validate_static_with<P: ArtifactProbe + ?Sized>(
    set: &AnswerSet,
    probe: &P,
) -> Result<Validated, Vec<FieldError>> {
    let mut errors = Vec::new();
    let mut artifacts = Vec::new();
    let mut seen_qids: HashMap<&str, usize> = HashMap::new();
    for (index, answer) in set.answers.iter().enumerate() {
        let path = format!("answers[{index}]");
        let qid = answer.qid();
        if qid.is_empty() {
            errors.push(FieldError::new(format!("{path}.qid"), "qid 不能是空字符串"));
        }
        if let Some(first) = seen_qids.insert(qid, index) {
            errors.push(
                FieldError::new(
                    format!("{path}.qid"),
                    format!("重复的 qid \"{qid}\"，已在 answers[{first}] 出现过"),
                )
                .with_hint("同一个 qid 只能出现一次"),
            );
        }
        match answer {
            Answer::Choice { choices, .. } => {
                check_choices(choices, &path, true, false, &mut errors);
            }
            Answer::MultiChoice { choices, .. } => {
                check_choices(choices, &path, false, true, &mut errors);
            }
            Answer::Judge { .. } => {}
            Answer::FillBlank { blanks, .. } => {
                check_blanks(blanks, &path, &mut errors);
            }
            Answer::Text {
                text,
                artifacts: list,
                ..
            } => {
                if text.is_empty() && list.is_empty() {
                    errors.push(FieldError::new(
                        format!("{path}.text"),
                        "text 与 artifacts 不能同时为空",
                    ));
                }
                collect_artifacts(list, qid, None, &path, &mut artifacts, &mut errors, probe);
            }
            Answer::Composite { children, .. } => {
                check_children(children, qid, &path, &mut artifacts, &mut errors, probe);
            }
        }
    }
    if errors.is_empty() {
        Ok(Validated {
            artifacts,
            missing: Vec::new(),
        })
    } else {
        Err(errors)
    }
}

/// 拿到 question-set 之后的校验：target 逐字段、qid 成员、题型兼容、填空序号、缺题。
///
/// 先重跑 [`validate_static_with`]：入口只有这一个时，调用方不可能绕过 schema 与 artifact 检查。
pub fn validate_against_with<P: ArtifactProbe + ?Sized>(
    set: &AnswerSet,
    qs: &QuestionSet,
    allow_partial: bool,
    probe: &P,
) -> Result<Validated, Vec<FieldError>> {
    let mut errors = Vec::new();
    let mut validated = match validate_static_with(set, probe) {
        Ok(validated) => validated,
        Err(mut static_errors) => {
            errors.append(&mut static_errors);
            Validated::default()
        }
    };

    check_target_equal(&set.target, &qs.target, &mut errors);

    let by_qid: HashMap<&str, &Question> = qs
        .questions
        .iter()
        .map(|question| (question.qid.as_str(), question))
        .collect();
    for (index, answer) in set.answers.iter().enumerate() {
        let path = format!("answers[{index}]");
        match by_qid.get(answer.qid()) {
            None => errors.push(
                FieldError::new(
                    format!("{path}.qid"),
                    format!("qid \"{}\" 不在 question-set 里", answer.qid()),
                )
                .with_hint("answer-set 只能回答这次取到的题目"),
            ),
            Some(question) => check_compatible(answer, question, &path, &mut errors),
        }
    }

    let missing = missing_questions(set, qs);
    if allow_partial {
        validated.missing = missing;
    } else {
        for item in &missing {
            errors.push(
                FieldError::new(
                    "answers",
                    format!("缺少第 {} 题（qid \"{}\"）", item.number, item.qid),
                )
                .with_hint("补上该题，或加 --allow-partial 放行"),
            );
        }
    }

    if errors.is_empty() {
        Ok(validated)
    } else {
        Err(errors)
    }
}

/// question-set 里没有对应答案的题，按 question-set 顺序。
pub fn missing_questions(set: &AnswerSet, qs: &QuestionSet) -> Vec<MissingQuestion> {
    let answered: HashSet<&str> = set.answers.iter().map(Answer::qid).collect();
    qs.questions
        .iter()
        .filter(|question| !answered.contains(question.qid.as_str()))
        .map(|question| MissingQuestion {
            qid: question.qid.clone(),
            number: question.number,
        })
        .collect()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AnswerKind {
    Choice,
    MultiChoice,
    Judge,
    FillBlank,
    Text,
    Composite,
}

impl AnswerKind {
    fn as_str(self) -> &'static str {
        match self {
            Self::Choice => "choice",
            Self::MultiChoice => "multi_choice",
            Self::Judge => "judge",
            Self::FillBlank => "fill_blank",
            Self::Text => "text",
            Self::Composite => "composite",
        }
    }
}

fn kind_of_answer(answer: &Answer) -> AnswerKind {
    match answer {
        Answer::Choice { .. } => AnswerKind::Choice,
        Answer::MultiChoice { .. } => AnswerKind::MultiChoice,
        Answer::Judge { .. } => AnswerKind::Judge,
        Answer::FillBlank { .. } => AnswerKind::FillBlank,
        Answer::Text { .. } => AnswerKind::Text,
        Answer::Composite { .. } => AnswerKind::Composite,
    }
}

fn kind_of_child(child: &ChildAnswer) -> AnswerKind {
    match child {
        ChildAnswer::Choice { .. } => AnswerKind::Choice,
        ChildAnswer::MultiChoice { .. } => AnswerKind::MultiChoice,
        ChildAnswer::Judge { .. } => AnswerKind::Judge,
        ChildAnswer::FillBlank { .. } => AnswerKind::FillBlank,
        ChildAnswer::Text { .. } => AnswerKind::Text,
    }
}

/// `answer_type` 到答案形态的兼容表（architecture.md:460-475）。
fn kind_of_answer_type(answer_type: i64) -> Option<AnswerKind> {
    match answer_type {
        0 => Some(AnswerKind::Choice),
        1 => Some(AnswerKind::MultiChoice),
        2 => Some(AnswerKind::FillBlank),
        3 => Some(AnswerKind::Judge),
        4 | 5 | 6 | 7 | 8 | 9 | 18 => Some(AnswerKind::Text),
        19 => Some(AnswerKind::Composite),
        _ => None,
    }
}

/// 子题只允许 0-8 与 18（architecture.md:496-499），没有 9 与 19。
fn kind_of_child_answer_type(answer_type: i64) -> Option<AnswerKind> {
    match answer_type {
        0 => Some(AnswerKind::Choice),
        1 => Some(AnswerKind::MultiChoice),
        2 => Some(AnswerKind::FillBlank),
        3 => Some(AnswerKind::Judge),
        4 | 5 | 6 | 7 | 8 | 18 => Some(AnswerKind::Text),
        _ => None,
    }
}

fn check_choices(
    choices: &[String],
    base: &str,
    exactly_one: bool,
    unique: bool,
    errors: &mut Vec<FieldError>,
) {
    if exactly_one && choices.len() != 1 {
        errors.push(FieldError::new(
            format!("{base}.choices"),
            format!(
                "choice 的 choices 必须恰好 1 个元素，收到 {}",
                choices.len()
            ),
        ));
    }
    if !exactly_one && choices.is_empty() {
        errors.push(FieldError::new(
            format!("{base}.choices"),
            "multi_choice 的 choices 至少 1 个元素",
        ));
    }
    let mut seen: HashSet<&str> = HashSet::new();
    for (index, choice) in choices.iter().enumerate() {
        if choice.is_empty() {
            errors.push(FieldError::new(
                format!("{base}.choices[{index}]"),
                "选项 key 不能是空字符串",
            ));
        } else if unique && !seen.insert(choice.as_str()) {
            errors.push(FieldError::new(
                format!("{base}.choices[{index}]"),
                format!("重复的选项 key \"{choice}\""),
            ));
        }
    }
}

fn check_blanks(blanks: &[Blank], base: &str, errors: &mut Vec<FieldError>) {
    if blanks.is_empty() {
        errors.push(FieldError::new(format!("{base}.blanks"), "至少 1 个空位"));
    }
    let mut seen: HashMap<u32, usize> = HashMap::new();
    for (index, blank) in blanks.iter().enumerate() {
        if let Some(first) = seen.insert(blank.index, index) {
            errors.push(FieldError::new(
                format!("{base}.blanks[{index}].index"),
                format!(
                    "重复的空位序号 {}，已在 blanks[{first}] 出现过",
                    blank.index
                ),
            ));
        }
    }
}

fn check_children<P: ArtifactProbe + ?Sized>(
    children: &[ChildAnswer],
    qid: &str,
    base: &str,
    artifacts: &mut Vec<ResolvedArtifact>,
    errors: &mut Vec<FieldError>,
    probe: &P,
) {
    if children.is_empty() {
        errors.push(FieldError::new(
            format!("{base}.children"),
            "composite 至少 1 个子答案",
        ));
    }
    let mut seen: HashMap<&str, usize> = HashMap::new();
    for (index, child) in children.iter().enumerate() {
        let path = format!("{base}.children[{index}]");
        if child.id().is_empty() {
            errors.push(FieldError::new(
                format!("{path}.id"),
                "子题 id 不能是空字符串",
            ));
        }
        if let Some(first) = seen.insert(child.id(), index) {
            errors.push(
                FieldError::new(
                    format!("{path}.id"),
                    format!(
                        "重复的子题 id \"{}\"，已在 children[{first}] 出现过",
                        child.id()
                    ),
                )
                .with_hint("同一个子题 id 只能出现一次"),
            );
        }
        match child {
            ChildAnswer::Choice { choices, .. } => {
                check_choices(choices, &path, true, false, errors);
            }
            ChildAnswer::MultiChoice { choices, .. } => {
                check_choices(choices, &path, false, true, errors);
            }
            ChildAnswer::Judge { .. } => {}
            ChildAnswer::FillBlank { blanks, .. } => {
                check_blanks(blanks, &path, errors);
            }
            ChildAnswer::Text {
                text,
                artifacts: list,
                ..
            } => {
                if text.is_empty() && list.is_empty() {
                    errors.push(FieldError::new(
                        format!("{path}.text"),
                        "text 与 artifacts 不能同时为空",
                    ));
                }
                collect_artifacts(list, qid, Some(child.id()), &path, artifacts, errors, probe);
            }
        }
    }
}

fn check_target_equal(got: &Target, want: &Target, errors: &mut Vec<FieldError>) {
    macro_rules! field {
        ($name:literal, $got:expr, $want:expr) => {
            if $got != $want {
                errors.push(
                    FieldError::new(
                        concat!("target.", $name),
                        format!(
                            "与 question-set 不相等：question-set 是 {:?}，answer-set 是 {:?}",
                            $want, $got
                        ),
                    )
                    .with_hint("target 必须从 question-set 逐字段复制"),
                );
            }
        };
    }
    field!("kind", &got.kind, &want.kind);
    field!("course_id", &got.course_id, &want.course_id);
    field!("course_name", &got.course_name, &want.course_name);
    field!("clazz_id", &got.clazz_id, &want.clazz_id);
    field!("work_id", &got.work_id, &want.work_id);
    field!("exam_id", &got.exam_id, &want.exam_id);
    field!("job_id", &got.job_id, &want.job_id);
    field!("index", &got.index, &want.index);
    field!("title", &got.title, &want.title);
}

fn check_compatible(
    answer: &Answer,
    question: &Question,
    path: &str,
    errors: &mut Vec<FieldError>,
) {
    let Some(expected) = kind_of_answer_type(question.answer_type) else {
        errors.push(FieldError::new(
            format!("{path}.type"),
            format!(
                "第 {} 题的 answer_type {} 不在兼容表里，不能提交",
                question.number, question.answer_type
            ),
        ));
        return;
    };
    let actual = kind_of_answer(answer);
    if actual != expected {
        errors.push(FieldError::new(
            format!("{path}.type"),
            format!(
                "答案是 {}，第 {} 题的 answer_type {} 要求 {}",
                actual.as_str(),
                question.number,
                question.answer_type,
                expected.as_str()
            ),
        ));
    }
    match answer {
        // 成员校验与题型兼容无关：同一题的 options 就是它唯一的 key 全集。
        Answer::Choice { choices, .. } | Answer::MultiChoice { choices, .. } => {
            check_choice_keys(
                choices,
                &question.options,
                path,
                &format!("第 {} 题", question.number),
                errors,
            );
        }
        Answer::FillBlank { blanks, .. } if expected == AnswerKind::FillBlank => {
            check_blank_bounds(blanks, &question.response, path, errors);
        }
        Answer::Composite { children, .. } if expected == AnswerKind::Composite => {
            check_child_answers(children, question, path, errors);
        }
        _ => {}
    }
}

/// `choices` 里的每个 key 必须是该题 `options[].key`（architecture.md:783）。
///
/// 平台提交只认 key：认不出的 key 会被原样写进表单或直接被丢掉，两种结果都是「答案看着交了、
/// 分没拿到」，所以在校验阶段拒收。`label` 是页面显示字母，`randomOptions` 下与 key 错位，
/// 拿 label 当 key 在这里同样拒收。
fn check_choice_keys(
    choices: &[String],
    options: &[QuestionOption],
    base: &str,
    label: &str,
    errors: &mut Vec<FieldError>,
) {
    let keys: HashSet<&str> = options.iter().map(|option| option.key.as_str()).collect();
    let hint = if options.is_empty() {
        format!("{label}在 question-set 里没有 options，无法确认 key；先查读侧解析")
    } else {
        let listed: Vec<&str> = options.iter().map(|option| option.key.as_str()).collect();
        format!("可用 key：{}", listed.join("、"))
    };
    for (index, choice) in choices.iter().enumerate() {
        // 空串由 `check_choices` 单独报，避免同一路径两条错误。
        if choice.is_empty() || keys.contains(choice.as_str()) {
            continue;
        }
        errors.push(
            FieldError::new(
                format!("{base}.choices[{index}]"),
                format!("选项 key \"{choice}\" 不在{label}的选项里"),
            )
            .with_hint(hint.clone()),
        );
    }
}

fn check_blank_bounds(
    blanks: &[Blank],
    response: &Response,
    path: &str,
    errors: &mut Vec<FieldError>,
) {
    // D68：页面没给空数（null）就不猜，只信 question-set 的输入。
    let Response::FillBlank {
        blanks: Some(count),
    } = response
    else {
        return;
    };
    for (index, blank) in blanks.iter().enumerate() {
        if blank.index > *count {
            errors.push(FieldError::new(
                format!("{path}.blanks[{index}].index"),
                format!("空位序号 {} 超过页面空数 {count}", blank.index),
            ));
        }
    }
}

fn check_child_answers(
    children: &[ChildAnswer],
    question: &Question,
    path: &str,
    errors: &mut Vec<FieldError>,
) {
    for (index, child) in children.iter().enumerate() {
        let child_path = format!("{path}.children[{index}]");
        let Some(expected_question) = question
            .children
            .iter()
            .find(|candidate| candidate.id == child.id())
        else {
            errors.push(
                FieldError::new(
                    format!("{child_path}.id"),
                    format!("子题 id \"{}\" 不在第 {} 题里", child.id(), question.number),
                )
                .with_hint("子答案只能用 question-set children[].id"),
            );
            continue;
        };
        if let ChildAnswer::Choice { choices, .. } | ChildAnswer::MultiChoice { choices, .. } =
            child
        {
            check_choice_keys(
                choices,
                &expected_question.options,
                &child_path,
                &format!("子题 {}", expected_question.number),
                errors,
            );
        }
        let Some(expected) = kind_of_child_answer_type(expected_question.answer_type) else {
            errors.push(FieldError::new(
                format!("{child_path}.type"),
                format!(
                    "子题 {} 的 answer_type {} 不在兼容表里，不能提交",
                    expected_question.number, expected_question.answer_type
                ),
            ));
            continue;
        };
        let actual = kind_of_child(child);
        if actual != expected {
            errors.push(FieldError::new(
                format!("{child_path}.type"),
                format!(
                    "子答案是 {}，子题 {} 的 answer_type {} 要求 {}",
                    actual.as_str(),
                    expected_question.number,
                    expected_question.answer_type,
                    expected.as_str()
                ),
            ));
        }
        if let (
            ChildAnswer::FillBlank { blanks, .. },
            ChildResponse::FillBlank {
                blanks: Some(count),
            },
        ) = (child, &expected_question.response)
        {
            for (blank_index, blank) in blanks.iter().enumerate() {
                if blank.index > *count {
                    errors.push(FieldError::new(
                        format!("{child_path}.blanks[{blank_index}].index"),
                        format!("空位序号 {} 超过页面空数 {count}", blank.index),
                    ));
                }
            }
        }
    }
}

fn collect_artifacts<P: ArtifactProbe + ?Sized>(
    list: &[Artifact],
    qid: &str,
    child_id: Option<&str>,
    base: &str,
    out: &mut Vec<ResolvedArtifact>,
    errors: &mut Vec<FieldError>,
    probe: &P,
) {
    for (index, artifact) in list.iter().enumerate() {
        let path = format!("{base}.artifacts[{index}]");
        match resolve_artifact(artifact, qid, child_id, index, &path, probe) {
            Ok(resolved) => out.push(resolved),
            Err(error) => errors.push(error),
        }
    }
}

/// 六步固定顺序：存在 → 普通文件（不跟随符号链接） → 非空 → 200MiB → sha256 → 扩展名/mime。
fn resolve_artifact<P: ArtifactProbe + ?Sized>(
    artifact: &Artifact,
    qid: &str,
    child_id: Option<&str>,
    index: usize,
    base: &str,
    probe: &P,
) -> Result<ResolvedArtifact, FieldError> {
    let (path, bytes) = check_artifact_file(artifact, qid, base, probe)?;
    let sha256 = check_artifact_sha256(artifact, qid, path, base, probe)?;
    check_artifact_kind(artifact, qid, path, base)?;
    let filename = match &artifact.filename {
        Some(filename) => filename.clone(),
        None => path
            .file_name()
            .and_then(std::ffi::OsStr::to_str)
            .map(str::to_owned)
            .ok_or_else(|| {
                FieldError::new(
                    format!("{base}.path"),
                    format!("路径没有文件名部分：{}（qid {qid}）", artifact.path),
                )
            })?,
    };
    let extension = artifact_extension(path);
    let mime = match &artifact.mime {
        Some(mime) => mime.clone(),
        None => extension
            .as_deref()
            .and_then(extension_mime)
            .unwrap_or("application/octet-stream")
            .to_owned(),
    };
    Ok(ResolvedArtifact {
        qid: qid.to_owned(),
        child_id: child_id.map(str::to_owned),
        index,
        kind: artifact.kind,
        path: path.to_path_buf(),
        filename,
        mime,
        bytes,
        sha256,
    })
}

/// 前四步：存在、是普通文件（不跟随符号链接）、非空、不超过 200MiB。
fn check_artifact_file<'a, P: ArtifactProbe + ?Sized>(
    artifact: &'a Artifact,
    qid: &str,
    base: &str,
    probe: &P,
) -> Result<(&'a Path, u64), FieldError> {
    if !is_absolute_path(&artifact.path) {
        return Err(FieldError::new(
            format!("{base}.path"),
            format!(
                "artifact 路径必须是绝对路径（/ 或盘符开头）：{}",
                artifact.path
            ),
        ));
    }
    let path = Path::new(&artifact.path);
    let metadata = probe.metadata(path).map_err(|err| {
        let message = match err {
            ProbeError::NotFound => format!("artifact 不存在：{}（qid {qid}）", artifact.path),
            ProbeError::Io(detail) | ProbeError::Read(detail) => {
                format!(
                    "无法读取 artifact：{}（qid {qid}）：{detail}",
                    artifact.path
                )
            }
        };
        FieldError::new(format!("{base}.path"), message)
    })?;
    if metadata.is_symlink {
        return Err(FieldError::new(
            format!("{base}.path"),
            format!(
                "artifact 必须是普通文件，不跟随符号链接：{}（qid {qid}）",
                artifact.path
            ),
        ));
    }
    if !metadata.is_file {
        return Err(FieldError::new(
            format!("{base}.path"),
            format!("artifact 不是普通文件：{}（qid {qid}）", artifact.path),
        ));
    }
    let bytes = metadata.bytes;
    if bytes == 0 {
        return Err(FieldError::new(
            format!("{base}.path"),
            format!("artifact 是空文件：{}（qid {qid}）", artifact.path),
        ));
    }
    if bytes > MAX_ARTIFACT_BYTES {
        return Err(FieldError::new(
            format!("{base}.path"),
            format!(
                "artifact 超过 200MiB 上限（{bytes} 字节）：{}（qid {qid}）",
                artifact.path
            ),
        ));
    }
    Ok((path, bytes))
}

fn check_artifact_sha256<P: ArtifactProbe + ?Sized>(
    artifact: &Artifact,
    qid: &str,
    path: &Path,
    base: &str,
    probe: &P,
) -> Result<Option<String>, FieldError> {
    let Some(expected) = &artifact.sha256 else {
        return Ok(None);
    };
    let actual = probe.sha256(path).map_err(|err| {
        let detail = match err {
            ProbeError::NotFound => "文件不存在".to_owned(),
            ProbeError::Io(detail) | ProbeError::Read(detail) => detail,
        };
        FieldError::new(
            format!("{base}.sha256"),
            format!(
                "读取 artifact 失败：{}（qid {qid}）：{detail}",
                artifact.path
            ),
        )
    })?;
    if &actual != expected {
        return Err(FieldError::new(
            format!("{base}.sha256"),
            format!("sha256 不匹配：答案包给 {expected}，实际是 {actual}（qid {qid}）"),
        ));
    }
    Ok(Some(actual))
}

/// 第六步：扩展名与 mime 不与 `kind` 冲突。
fn check_artifact_kind(
    artifact: &Artifact,
    qid: &str,
    path: &Path,
    base: &str,
) -> Result<(), FieldError> {
    let extension = artifact_extension(path);
    match artifact.kind {
        ArtifactKind::Image => {
            let Some(extension) = extension.as_deref() else {
                return Err(FieldError::new(
                    format!("{base}.path"),
                    format!(
                        "kind=image 的路径没有扩展名：{}（qid {qid}）",
                        artifact.path
                    ),
                ));
            };
            let Some(image_mime) = image_mime(extension) else {
                return Err(FieldError::new(
                    format!("{base}.path"),
                    format!(
                        "kind=image 只接受 png/jpg/jpeg/gif/webp/bmp，收到 .{extension}：{}（qid {qid}）",
                        artifact.path
                    ),
                ));
            };
            if let Some(mime) = &artifact.mime {
                if normalize_mime(mime) != image_mime {
                    return Err(FieldError::new(
                        format!("{base}.mime"),
                        format!(
                            "mime {mime} 与扩展名 .{extension}（{image_mime}）冲突（qid {qid}）"
                        ),
                    ));
                }
            }
        }
        ArtifactKind::File => {
            if let Some(extension) = extension.as_deref() {
                if EXECUTABLE_EXTENSIONS.contains(&extension) {
                    return Err(FieldError::new(
                        format!("{base}.path"),
                        format!(
                            "kind=file 拒绝可执行扩展名 .{extension}：{}（qid {qid}）",
                            artifact.path
                        ),
                    ));
                }
            }
            if let Some(mime) = &artifact.mime {
                if EXECUTABLE_MIMES.contains(&normalize_mime(mime).as_str()) {
                    return Err(FieldError::new(
                        format!("{base}.mime"),
                        format!("kind=file 拒绝可执行 mime {mime}（qid {qid}）"),
                    ));
                }
            }
        }
    }
    Ok(())
}

fn artifact_extension(path: &Path) -> Option<String> {
    path.extension()
        .and_then(std::ffi::OsStr::to_str)
        .map(str::to_ascii_lowercase)
}

fn normalize_mime(mime: &str) -> String {
    mime.split(';')
        .next()
        .unwrap_or(mime)
        .trim()
        .to_ascii_lowercase()
}

/// 上传时的 Content-Type：图片之外再认几种常见附件，认不出的回退 `application/octet-stream`。
fn extension_mime(extension: &str) -> Option<&'static str> {
    if let Some(mime) = image_mime(extension) {
        return Some(mime);
    }
    match extension {
        "pdf" => Some("application/pdf"),
        "txt" => Some("text/plain"),
        "csv" => Some("text/csv"),
        "zip" => Some("application/zip"),
        "doc" => Some("application/msword"),
        "docx" => Some("application/vnd.openxmlformats-officedocument.wordprocessingml.document"),
        "ppt" => Some("application/vnd.ms-powerpoint"),
        "pptx" => Some("application/vnd.openxmlformats-officedocument.presentationml.presentation"),
        "xls" => Some("application/vnd.ms-excel"),
        "xlsx" => Some("application/vnd.openxmlformats-officedocument.spreadsheetml.sheet"),
        "mp3" => Some("audio/mpeg"),
        "mp4" => Some("video/mp4"),
        "wav" => Some("audio/wav"),
        _ => None,
    }
}

fn image_mime(extension: &str) -> Option<&'static str> {
    match extension {
        "png" => Some("image/png"),
        "jpg" | "jpeg" => Some("image/jpeg"),
        "gif" => Some("image/gif"),
        "webp" => Some("image/webp"),
        "bmp" => Some("image/bmp"),
        _ => None,
    }
}

/// schema 的 `pattern: "^(/|[A-Za-z]:[\\\\/])"`，与 [`Artifact::path`] 的「绝对路径」同口径。
pub fn is_absolute_path(path: &str) -> bool {
    let bytes = path.as_bytes();
    if bytes.first() == Some(&b'/') {
        return true;
    }
    bytes.len() >= 3
        && bytes[0].is_ascii_alphabetic()
        && bytes[1] == b':'
        && (bytes[2] == b'/' || bytes[2] == b'\\')
}

// ---------------------------------------------------------------------------
// JSON 结构检查：只为了给出字段路径，语义约束留给 validate_static
// ---------------------------------------------------------------------------

fn check_document(value: &Value, errors: &mut Vec<FieldError>) {
    let Some(object) = check_object(value, "$", errors) else {
        return;
    };
    check_keys(
        object,
        "",
        &["schema_version", "target", "answers"],
        &["schema_version", "target", "answers"],
        errors,
    );
    if let Some(version) = object.get("schema_version") {
        match version.as_str() {
            Some(text) if text == AnswerSetVersion::SCHEMA.as_str() => {}
            Some(text) => errors.push(
                FieldError::new(
                    "schema_version",
                    format!(
                        "只认 \"{}\"，收到 \"{text}\"",
                        AnswerSetVersion::SCHEMA.as_str()
                    ),
                )
                .with_hint("schema_version 必须逐字等于 xxt.answer-set/v1"),
            ),
            None => errors.push(FieldError::new("schema_version", "必须是字符串")),
        }
    }
    if let Some(target) = object.get("target") {
        check_target_shape(target, "target", errors);
    }
    if let Some(answers) = object.get("answers") {
        if let Some(items) = answers.as_array() {
            for (index, item) in items.iter().enumerate() {
                check_answer_shape(item, &format!("answers[{index}]"), false, errors);
            }
        } else {
            errors.push(FieldError::new("answers", "必须是数组"));
        }
    }
}

fn check_target_shape(value: &Value, path: &str, errors: &mut Vec<FieldError>) {
    const KEYS: [&str; 9] = [
        "kind",
        "course_id",
        "course_name",
        "clazz_id",
        "work_id",
        "exam_id",
        "job_id",
        "index",
        "title",
    ];
    let Some(object) = check_object(value, path, errors) else {
        return;
    };
    check_keys(object, path, &KEYS, &KEYS, errors);
    if let Some(kind) = string_field(object, "kind", path, 1, errors) {
        if !matches!(kind, "homework" | "exam" | "study_quiz") {
            errors.push(FieldError::new(
                format!("{path}.kind"),
                format!("只认 homework、exam、study_quiz，收到 \"{kind}\""),
            ));
        }
    }
    string_field(object, "course_id", path, 1, errors);
    string_field(object, "course_name", path, 0, errors);
    string_field(object, "clazz_id", path, 1, errors);
    nullable_string(object, "work_id", path, errors);
    nullable_string(object, "exam_id", path, errors);
    nullable_string(object, "job_id", path, errors);
    if let Some(index) = object.get("index") {
        if !index.is_null() && index.as_i64().is_none() {
            errors.push(FieldError::new(
                format!("{path}.index"),
                "必须是整数或 null",
            ));
        }
    }
    string_field(object, "title", path, 0, errors);
}

fn check_answer_shape(value: &Value, path: &str, is_child: bool, errors: &mut Vec<FieldError>) {
    let Some(object) = check_object(value, path, errors) else {
        return;
    };
    let id_key = if is_child { "id" } else { "qid" };
    let Some(tag_value) = object.get("type") else {
        errors.push(FieldError::new(
            format!("{path}.type"),
            "缺少必填字段 \"type\"",
        ));
        return;
    };
    let Some(tag) = tag_value.as_str() else {
        errors.push(FieldError::new(format!("{path}.type"), "必须是字符串"));
        return;
    };
    match tag {
        "choice" => {
            keys(object, path, &["type", id_key, "choices"], errors);
            string_field(object, id_key, path, 1, errors);
            check_string_array(
                object.get("choices"),
                &format!("{path}.choices"),
                1,
                Some(1),
                false,
                errors,
            );
        }
        "multi_choice" => {
            keys(object, path, &["type", id_key, "choices"], errors);
            string_field(object, id_key, path, 1, errors);
            check_string_array(
                object.get("choices"),
                &format!("{path}.choices"),
                1,
                None,
                true,
                errors,
            );
        }
        "judge" => {
            keys(object, path, &["type", id_key, "value"], errors);
            string_field(object, id_key, path, 1, errors);
            if let Some(value) = object.get("value") {
                if !value.is_boolean() {
                    errors.push(FieldError::new(format!("{path}.value"), "必须是布尔"));
                }
            }
        }
        "fill_blank" => {
            keys(object, path, &["type", id_key, "blanks"], errors);
            string_field(object, id_key, path, 1, errors);
            check_blanks_shape(object.get("blanks"), &format!("{path}.blanks"), errors);
        }
        "text" => {
            keys(object, path, &["type", id_key, "text", "artifacts"], errors);
            string_field(object, id_key, path, 1, errors);
            string_field(object, "text", path, 0, errors);
            check_artifacts_shape(
                object.get("artifacts"),
                &format!("{path}.artifacts"),
                errors,
            );
        }
        "composite" if !is_child => {
            keys(object, path, &["type", id_key, "children"], errors);
            string_field(object, id_key, path, 1, errors);
            match object.get("children") {
                None => {}
                Some(value) => match value.as_array() {
                    None => errors.push(FieldError::new(format!("{path}.children"), "必须是数组")),
                    Some(items) => {
                        if items.is_empty() {
                            errors.push(FieldError::new(
                                format!("{path}.children"),
                                "至少 1 个子答案",
                            ));
                        }
                        for (index, item) in items.iter().enumerate() {
                            check_answer_shape(
                                item,
                                &format!("{path}.children[{index}]"),
                                true,
                                errors,
                            );
                        }
                    }
                },
            }
        }
        other => errors.push(FieldError::new(
            format!("{path}.type"),
            format!("未知的答案类型 \"{other}\""),
        )),
    }
}

fn check_string_array(
    value: Option<&Value>,
    path: &str,
    min: usize,
    max: Option<usize>,
    unique: bool,
    errors: &mut Vec<FieldError>,
) {
    let Some(value) = value else {
        return;
    };
    let Some(items) = value.as_array() else {
        errors.push(FieldError::new(path, "必须是数组"));
        return;
    };
    if items.len() < min {
        errors.push(FieldError::new(path, format!("至少 {min} 个元素")));
    }
    if let Some(max) = max {
        if items.len() > max {
            errors.push(FieldError::new(path, format!("最多 {max} 个元素")));
        }
    }
    let mut seen: HashSet<&str> = HashSet::new();
    for (index, item) in items.iter().enumerate() {
        match item.as_str() {
            Some("") => errors.push(FieldError::new(
                format!("{path}[{index}]"),
                "不能是空字符串",
            )),
            Some(text) => {
                if unique && !seen.insert(text) {
                    errors.push(FieldError::new(
                        format!("{path}[{index}]"),
                        format!("重复的元素 \"{text}\""),
                    ));
                }
            }
            None => errors.push(FieldError::new(format!("{path}[{index}]"), "必须是字符串")),
        }
    }
}

fn check_blanks_shape(value: Option<&Value>, path: &str, errors: &mut Vec<FieldError>) {
    let Some(value) = value else {
        return;
    };
    let Some(items) = value.as_array() else {
        errors.push(FieldError::new(path, "必须是数组"));
        return;
    };
    if items.is_empty() {
        errors.push(FieldError::new(path, "至少 1 个空位"));
    }
    for (index, item) in items.iter().enumerate() {
        let item_path = format!("{path}[{index}]");
        let Some(object) = check_object(item, &item_path, errors) else {
            continue;
        };
        check_keys(
            object,
            &item_path,
            &["index", "text"],
            &["index", "text"],
            errors,
        );
        if let Some(index_value) = object.get("index") {
            match index_value.as_i64() {
                Some(number) if (1..=i64::from(u32::MAX)).contains(&number) => {}
                _ => errors.push(FieldError::new(
                    format!("{item_path}.index"),
                    "必须是从 1 起、不超过 u32 的整数",
                )),
            }
        }
        string_field(object, "text", &item_path, 0, errors);
    }
}

fn check_artifacts_shape(value: Option<&Value>, path: &str, errors: &mut Vec<FieldError>) {
    let Some(value) = value else {
        return;
    };
    let Some(items) = value.as_array() else {
        errors.push(FieldError::new(path, "必须是数组"));
        return;
    };
    for (index, item) in items.iter().enumerate() {
        check_artifact_shape(item, &format!("{path}[{index}]"), errors);
    }
}

fn check_artifact_shape(value: &Value, path: &str, errors: &mut Vec<FieldError>) {
    const KEYS: [&str; 5] = ["kind", "path", "filename", "mime", "sha256"];
    let Some(object) = check_object(value, path, errors) else {
        return;
    };
    check_keys(object, path, &KEYS, &KEYS, errors);
    if let Some(kind) = string_field(object, "kind", path, 1, errors) {
        if !matches!(kind, "image" | "file") {
            errors.push(FieldError::new(
                format!("{path}.kind"),
                format!("只认 image 或 file，收到 \"{kind}\""),
            ));
        }
    }
    if let Some(artifact_path) = string_field(object, "path", path, 1, errors) {
        if !is_absolute_path(artifact_path) {
            errors.push(FieldError::new(
                format!("{path}.path"),
                format!("必须是绝对路径（/ 或盘符开头），收到 \"{artifact_path}\""),
            ));
        }
    }
    nullable_string(object, "filename", path, errors);
    nullable_string(object, "mime", path, errors);
    if let Some(sha256) = object.get("sha256") {
        if !sha256.is_null() && !sha256.as_str().is_some_and(is_sha256) {
            errors.push(FieldError::new(
                format!("{path}.sha256"),
                "必须是小写 64 位 hex 或 null",
            ));
        }
    }
}

fn check_object<'a>(
    value: &'a Value,
    path: &str,
    errors: &mut Vec<FieldError>,
) -> Option<&'a JsonMap<String, Value>> {
    match value.as_object() {
        Some(object) => Some(object),
        None => {
            errors.push(FieldError::new(path, "必须是对象"));
            None
        }
    }
}

fn keys(
    object: &JsonMap<String, Value>,
    path: &str,
    expected: &[&str],
    errors: &mut Vec<FieldError>,
) {
    check_keys(object, path, expected, expected, errors);
}

fn check_keys(
    object: &JsonMap<String, Value>,
    path: &str,
    required: &[&str],
    allowed: &[&str],
    errors: &mut Vec<FieldError>,
) {
    for key in object.keys() {
        if !allowed.contains(&key.as_str()) {
            errors.push(FieldError::new(
                join(path, key),
                format!("未知字段 \"{key}\""),
            ));
        }
    }
    for key in required {
        if !object.contains_key(*key) {
            errors.push(FieldError::new(
                join(path, key),
                format!("缺少必填字段 \"{key}\""),
            ));
        }
    }
}

fn string_field<'a>(
    object: &'a JsonMap<String, Value>,
    key: &str,
    path: &str,
    min_len: usize,
    errors: &mut Vec<FieldError>,
) -> Option<&'a str> {
    let value = object.get(key)?;
    match value.as_str() {
        Some(text) if text.len() >= min_len => Some(text),
        Some(_) => {
            errors.push(FieldError::new(
                join(path, key),
                format!("不能短于 {min_len} 个字符"),
            ));
            None
        }
        None => {
            errors.push(FieldError::new(join(path, key), "必须是字符串"));
            None
        }
    }
}

fn nullable_string(
    object: &JsonMap<String, Value>,
    key: &str,
    path: &str,
    errors: &mut Vec<FieldError>,
) {
    if let Some(value) = object.get(key) {
        if !value.is_null() && value.as_str().is_none() {
            errors.push(FieldError::new(join(path, key), "必须是字符串或 null"));
        }
    }
}

fn join(path: &str, key: &str) -> String {
    if path.is_empty() {
        key.to_owned()
    } else {
        format!("{path}.{key}")
    }
}

fn is_sha256(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}
