//! v2 `answer` pack：两段式 `homework.submit`（设计 §5.1–§5.3、§5.6、§7.2、§11 #6）。
//!
//! 默认或 `--dry-run` 只做只读预览；`--yes` 才进入写路径。答案只在进程内存里用于
//! 校验与生成提交表单，不进入日志、错误、事件、checkpoint 或结果结构。

macro_rules! kerr {
    ($code:ident; $msg:expr) => {
        KernelError::new(ErrorCode::$code, $msg)
    };
    ($code:ident; $msg:expr; fix $hint:expr) => {
        KernelError::new(ErrorCode::$code, $msg).with_next(NextStep::Fix {
            hint: $hint.to_string(),
        })
    };
    ($code:ident; $msg:expr; next $next:expr) => {
        KernelError::new(ErrorCode::$code, $msg).with_next($next)
    };
    ($code:ident; $msg:expr; details $details:expr) => {
        KernelError::new(ErrorCode::$code, $msg).with_details($details)
    };
    ($code:ident; $msg:expr; fix $hint:expr; details $details:expr) => {
        KernelError::new(ErrorCode::$code, $msg)
            .with_next(NextStep::Fix {
                hint: $hint.to_string(),
            })
            .with_details($details)
    };
}

macro_rules! bail {
    ($($tt:tt)*) => { return Err(kerr!{ $($tt)* }) };
}

mod artifact;
mod submit;

pub(crate) use artifact::ArtifactAccess;
pub use submit::{reconcile_submit_run, resume_submit_run, resume_submit_run_for_profile};

use std::collections::BTreeMap;
use std::fmt;

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use xxt_core::contract::v2::manifest::{Effect, PauseKind, Scope};
use xxt_core::contract::v2::{
    answer_set_digest, AnswerError, AnswerSet, ArtifactKind, CompositeChildAnswer, ErrorCode,
    NextStep, Question, QuestionSet, ValidatedAnswer, ValidatedArtifact, WriteMode, WriteOutput,
    WritePreview, WritePreviewVersion, WriteQuestionSummary, WriteRequestSummary, WriteTarget,
};

use crate::chaoxing::Platform;
use crate::kernel::command::{BoxFuture, Command, CommandMeta, TypedCommand};
use crate::kernel::dispatcher::Context;
use crate::kernel::error::KernelError;
use crate::kernel::registry::Registry;
use crate::kernel::runs::sha256_hex;
use crate::kernel::store::Store;
use crate::proto::model::{Course, HomeworkItem, SubmitForm, UploadContext};

use super::library::common::{
    course_keyword, is_pending, resolve_course, resolve_course_selector, resolve_index,
    resolve_work_item,
};
use super::library::question::build_question_set;

/// `homework.submit` 的参数。`answers` 全文敏感，Debug 永不回显。
#[derive(Clone, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct HomeworkSubmitArgs {
    pub course: String,
    #[serde(default)]
    pub clazzid: Option<String>,
    #[serde(default)]
    pub index: Option<u32>,
    #[serde(default)]
    pub n: Option<u32>,
    #[schemars(extend("sensitive" = true))]
    pub answers: AnswerSet,
    #[serde(default)]
    pub dry_run: bool,
    #[serde(default)]
    pub yes: bool,
}

impl fmt::Debug for HomeworkSubmitArgs {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("HomeworkSubmitArgs")
            .field("course", &self.course)
            .field("clazzid", &self.clazzid)
            .field("index", &self.index)
            .field("n", &self.n)
            .field("answers", &"<redacted>")
            .field("dry_run", &self.dry_run)
            .field("yes", &self.yes)
            .finish()
    }
}

pub fn commands() -> Vec<Box<dyn Command>> {
    vec![Box::new(TypedCommand::new(
        CommandMeta {
            id: "homework.submit",
            cli: &["homework", "submit"],
            summary: "两段式提交作业（xxt.write-preview/v1 / xxt.write-result/v1）",
            scope: Scope::Act,
            requires_profile: true,
            effect: Effect::Write,
            idempotent: true,
            durable: true,
            pauses: &[PauseKind::Captcha],
        },
        submit_handler,
    ))]
}

fn submit_handler<'a>(
    ctx: &'a mut Context,
    registry: &'a Registry,
    args: HomeworkSubmitArgs,
) -> BoxFuture<'a, Result<WriteOutput, KernelError>> {
    Box::pin(async move { submit_async(ctx, registry, args).await })
}

async fn submit_async(
    ctx: &mut Context,
    _registry: &Registry,
    args: HomeworkSubmitArgs,
) -> Result<WriteOutput, KernelError> {
    let profile_id = ctx
        .profile_id()
        .ok_or_else(|| KernelError::profile_required("homework.submit"))?;
    if args.dry_run && args.yes {
        return Err(KernelError::invalid_args(
            "dry_run 与 yes 互斥：只预览用 --dry-run，确认提交用 --yes",
        ));
    }
    let services = ctx.require_services()?;
    let index = resolve_index(args.index, args.n)?;
    let keyword = course_keyword(&args.course)?;
    let course = resolve_course(
        &services.platform,
        &mut ctx.store,
        profile_id,
        &keyword,
        args.clazzid.as_deref(),
    )
    .await?;

    let answer_digest = answer_set_digest(&args.answers);
    let business_key = business_key(&course.courseid, index, &answer_digest);

    if args.yes {
        if let Some(intent) = ctx.store.write_intent(profile_id, &business_key)? {
            if submit::should_retry_failed_intent(ctx, &intent)? {
                ctx.store
                    .discard_failed_write_intent(profile_id, &business_key)?;
            } else {
                return submit::reconcile_existing_intent(
                    ctx,
                    &services.platform,
                    profile_id,
                    &keyword,
                    &course,
                    index,
                    &business_key,
                    &answer_digest,
                    intent,
                )
                .await
                .map(WriteOutput::Result);
            }
        }
    }

    let access = if args.yes {
        ArtifactAccess::new(ctx, profile_id)
    } else {
        ArtifactAccess::preview(ctx, profile_id)
    };
    let item = resolve_work_item(
        &services.platform,
        &mut ctx.store,
        profile_id,
        &course,
        index,
    )
    .await?;
    let prepared = prepare_submit(
        &services.platform,
        &mut ctx.store,
        profile_id,
        &course,
        &item,
        index,
        &args.answers,
        &access,
    )
    .await?;

    if !args.yes {
        submit::validate_preview(&services.platform, &mut ctx.store, profile_id, &prepared).await?;
        return preview(
            ctx,
            profile_id,
            &keyword,
            &prepared,
            access.has_unverified_blob(),
        )
        .map(WriteOutput::Preview);
    }
    if ctx
        .store
        .write_intent(profile_id, &prepared.business_key)?
        .is_some()
    {
        let intent = ctx
            .store
            .write_intent(profile_id, &prepared.business_key)?
            .ok_or_else(|| KernelError::internal("写意图在读取间隙消失"))?;
        return submit::reconcile_existing_intent(
            ctx,
            &services.platform,
            profile_id,
            &keyword,
            &course,
            index,
            &prepared.business_key,
            &prepared.answer_set_digest,
            intent,
        )
        .await
        .map(WriteOutput::Result);
    }

    submit::commit(
        ctx,
        &services.platform,
        profile_id,
        &keyword,
        &course,
        &item,
        prepared,
        &args,
    )
    .await
    .map(WriteOutput::Result)
}

fn preview(
    ctx: &Context,
    profile_id: i64,
    keyword: &str,
    prepared: &Prepared,
    unverified_blob: bool,
) -> Result<WritePreview, KernelError> {
    let existing = ctx.store.write_intent(profile_id, &prepared.business_key)?;
    let already_confirmed = existing
        .as_ref()
        .is_some_and(|intent| intent.state == crate::kernel::store::WriteIntentState::Confirmed);
    let mut warnings = Vec::new();
    if unverified_blob {
        warnings.push(
            "附件 blob 仅按声明元数据预览，未核对字节；--yes 提交前需上传并通过服务端 CAS 校验"
                .to_string(),
        );
    }
    if let Some(intent) = &existing {
        if already_confirmed {
            warnings.push("该答案的业务键已确认提交，不会再次发出写请求".to_string());
        } else {
            warnings.push(format!(
                "已有同业务键写记录（{}），提交时只做只读回查，不重放写请求",
                intent_state_label(intent.state)
            ));
        }
    }
    let next = if already_confirmed {
        None
    } else if existing.is_some() {
        Some(NextStep::Command {
            command: vec![
                "run".to_string(),
                "resume".to_string(),
                existing
                    .as_ref()
                    .map(|intent| intent.run_id.clone())
                    .unwrap_or_default(),
            ],
        })
    } else {
        let mut command = vec![
            "homework".to_string(),
            "submit".to_string(),
            keyword.to_string(),
            prepared.target.index.to_string(),
        ];
        if !prepared.target.class_id.trim().is_empty() {
            command.push("--clazzid".to_string());
            command.push(prepared.target.class_id.clone());
        }
        command.push("--yes".to_string());
        Some(NextStep::Command { command })
    };
    Ok(WritePreview {
        schema_version: WritePreviewVersion,
        command: "homework.submit".to_string(),
        target: prepared.target.clone(),
        business_key: prepared.business_key.clone(),
        answer_set_digest: prepared.answer_set_digest.clone(),
        question_set_digest: prepared.question_set_digest.clone(),
        questions: prepared.questions.clone(),
        request: prepared.request.clone(),
        already_confirmed,
        existing_run_id: existing.as_ref().map(|intent| intent.run_id.clone()),
        will_write: existing.is_none(),
        warnings,
        next,
    })
}

/// 一次预览或提交在内存里的写计划；不实现 Debug，避免表单字段被意外打印。
pub(super) struct Prepared {
    pub target: WriteTarget,
    pub business_key: String,
    pub answer_set_digest: String,
    pub question_set_digest: String,
    pub questions: Vec<WriteQuestionSummary>,
    pub request: WriteRequestSummary,
    pub form: SubmitForm,
    /// 本次提交的校验后答案，仅在当前进程的两段式提交中使用。
    pub validated: Vec<ValidatedAnswer>,
    /// 题目集；从 checkpoint 恢复时为空，不重放上传或提交。
    pub question_set: Option<QuestionSet>,
    /// 作答页最终 URL，作为重新拉取 UploadContext 与上传 Referer 的来源。
    pub task_url: String,
}

/// `homework:<course_id>:<n>:<sha256(answer-set)>`；课程用平台课程 id，不含答案原文。
pub(super) fn business_key(course_id: &str, index: u32, answer_digest: &str) -> String {
    format!("homework:{}:{index}:{answer_digest}", course_id.trim())
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn prepare_submit(
    platform: &Platform,
    store: &mut Store,
    profile_id: i64,
    course: &Course,
    item: &HomeworkItem,
    index: u32,
    answers: &AnswerSet,
    access: &ArtifactAccess,
) -> Result<Prepared, KernelError> {
    let work_page = platform
        .homework_work_page(store, profile_id, item.url.clone())
        .await?
        .ok_or_else(|| {
            KernelError::new(
                ErrorCode::Conflict,
                format!("作业 {index} 当前不可作答（只读、已截止或已提交）"),
            )
            .with_next(NextStep::Fix {
                hint: "先用 xxt homework show 查看作业状态".to_string(),
            })
        })?;
    let question_set = build_question_set(Some(&work_page.page))?;
    let validated = access
        .validate(&question_set, answers)
        .map_err(answer_error)?;
    let question_set_digest = xxt_core::contract::v2::question_set_digest(&question_set);
    let answer_set_digest = answer_set_digest(answers);

    let target = WriteTarget {
        course_id: pick_id(&item.course_id, &course.courseid),
        class_id: pick_id(&item.class_id, &course.clazzid),
        course_name: course.name.clone(),
        index,
        work_id: pick_id(&item.work_id, ""),
        title: item.title.clone(),
    };
    let (form, questions) = fill_form(&work_page.form, &validated, &question_set)?;
    let request = request_summary(&form);
    let business_key = business_key(&course.courseid, index, &answer_set_digest);

    Ok(Prepared {
        target,
        business_key,
        answer_set_digest,
        question_set_digest,
        questions,
        request,
        form,
        validated,
        question_set: Some(question_set),
        task_url: work_page.url,
    })
}

fn pick_id(primary: &str, fallback: &str) -> String {
    if primary.trim().is_empty() {
        fallback.trim().to_string()
    } else {
        primary.trim().to_string()
    }
}

pub(crate) fn fill_form(
    form: &SubmitForm,
    validated: &[ValidatedAnswer],
    question_set: &QuestionSet,
) -> Result<(SubmitForm, Vec<WriteQuestionSummary>), KernelError> {
    fill_form_inner(form, validated, question_set, &BTreeMap::new(), false)
}

/// 提交前填入答案并附加已完成上传的附件嵌入 HTML；缺少任一附件嵌入时失败关闭。
pub(crate) fn fill_form_with_embeds(
    form: &SubmitForm,
    validated: &[ValidatedAnswer],
    question_set: &QuestionSet,
    embeds: &BTreeMap<(String, u32), String>,
) -> Result<(SubmitForm, Vec<WriteQuestionSummary>), KernelError> {
    fill_form_inner(form, validated, question_set, embeds, true)
}

fn fill_form_inner(
    form: &SubmitForm,
    validated: &[ValidatedAnswer],
    question_set: &QuestionSet,
    embeds: &BTreeMap<(String, u32), String>,
    require_embeds: bool,
) -> Result<(SubmitForm, Vec<WriteQuestionSummary>), KernelError> {
    let mut form = form.clone();
    let mut summaries = Vec::with_capacity(validated.len());
    for answer in validated {
        let qid = answer.qid();
        let slot = form
            .slots
            .iter()
            .find(|slot| slot.qid == qid)
            .cloned()
            .ok_or_else(|| {
                KernelError::new(
                    ErrorCode::ParseDrift,
                    format!("作答页缺少题 {qid} 的提交槽位"),
                )
            })?;
        let mut fields = Vec::new();
        match answer {
            ValidatedAnswer::Choice { option_keys, .. } => {
                let key = option_keys.first().ok_or_else(|| {
                    KernelError::new(
                        ErrorCode::ValidationFailed,
                        format!("题 {qid} 的单选题答案为空"),
                    )
                })?;
                let field = require_answer_field(&slot, qid)?;
                set_field(&mut form, &field, key)?;
                fields.push(field);
            }
            ValidatedAnswer::MultiChoice { option_keys, .. } => {
                let field = require_answer_field(&slot, qid)?;
                let mut keys = option_keys.clone();
                keys.sort();
                set_field(&mut form, &field, &keys.concat())?;
                fields.push(field);
            }
            ValidatedAnswer::Judge { value, .. } => {
                let field = require_answer_field(&slot, qid)?;
                set_field(&mut form, &field, if *value { "true" } else { "false" })?;
                fields.push(field);
            }
            ValidatedAnswer::Text {
                text, artifacts, ..
            } => {
                let field = require_answer_field(&slot, qid)?;
                let html =
                    render_text_with_artifacts(text, artifacts.len(), qid, embeds, require_embeds)?;
                set_field(&mut form, &field, &html)?;
                fields.push(field);
            }
            ValidatedAnswer::FillBlank { blanks, .. } => {
                let mut blanks = blanks.clone();
                blanks.sort_by_key(|blank| blank.index);
                if slot.editor_fields.is_empty() {
                    let raw = question_set
                        .questions
                        .iter()
                        .find(|question| question.qid == qid)
                        .map(|question| question.raw_answer_type);
                    if matches!(raw, Some(9 | 10)) {
                        return Err(KernelError::new(
                            ErrorCode::ParseDrift,
                            format!("作答页缺少题 {qid} 的多空编辑器字段"),
                        ));
                    }
                    let joined = blanks
                        .iter()
                        .map(|blank| blank.text.as_str())
                        .collect::<Vec<_>>()
                        .join("\n");
                    let field = require_answer_field(&slot, qid)?;
                    set_field(&mut form, &field, &render_text_html(&joined))?;
                    fields.push(field);
                } else {
                    for blank in &blanks {
                        let expected = format!("answerEditor{}{}", qid, blank.index);
                        let field = if slot.editor_fields.iter().any(|name| name == &expected) {
                            expected
                        } else {
                            return Err(KernelError::new(
                                ErrorCode::ParseDrift,
                                format!("作答页缺少题 {qid} 第 {} 空的提交字段", blank.index),
                            ));
                        };
                        set_field(&mut form, &field, &blank.text)?;
                        fields.push(field);
                    }
                }
            }
            ValidatedAnswer::Composite { answers, .. } => {
                let question = question_set
                    .questions
                    .iter()
                    .find(|question| question.qid == qid)
                    .ok_or_else(|| {
                        KernelError::new(
                            ErrorCode::ValidationFailed,
                            format!("题 {qid} 不在题目集中"),
                        )
                    })?;
                let encoded = encode_composite_answer(question, answers, embeds, require_embeds)?;
                let field = require_answer_field(&slot, qid)?;
                set_field(&mut form, &field, &encoded)?;
                fields.push(field);
            }
        }
        let number = question_set
            .questions
            .iter()
            .find(|question| question.qid == qid)
            .map(|question| question.number)
            .unwrap_or(1);
        summaries.push(WriteQuestionSummary {
            qid: qid.to_string(),
            number,
            kind: answer.kind().to_string(),
            fields,
        });
    }
    Ok((form, summaries))
}

/// 组合题 14/15/16/19：生成 `answer{父qid}` 的原生 JSON 字符串。
///
/// 形状与页面 `setReadComprehensionAnswer`（`biz-final-quiz.html:1873-1935`）一致：
/// 单个数组、单个对象，对象按页面子题顺序插入子题 qid，每项为
/// `{"type":<子题原码>,"answer":<编码>}`；0 为提交值字符串、1 为按字母序拼接的字符串、
/// 2 为 `[{"content":"<p>…</p>","name":"1"},…]`、3 为 JSON bool、4 为富文本 HTML
/// 字符串。JSON 由本函数按插入顺序拼装，不依赖 `serde_json::Map` 的键顺序；qid 与
/// 字符串值用 JSON 转义，表单 URL 编码交给提交层。
fn encode_composite_answer(
    question: &Question,
    answers: &std::collections::BTreeMap<String, CompositeChildAnswer>,
    embeds: &BTreeMap<(String, u32), String>,
    require_embeds: bool,
) -> Result<String, KernelError> {
    let mut out = String::from("[{");
    for (index, child) in question.children.iter().enumerate() {
        let value = answers.get(&child.qid).ok_or_else(|| {
            KernelError::new(
                ErrorCode::ValidationFailed,
                format!("组合题 {} 缺少子题 {} 的答案", question.qid, child.qid),
            )
        })?;
        if index > 0 {
            out.push(',');
        }
        let key = serde_json::to_string(&child.qid)
            .map_err(|err| KernelError::internal(format!("组合题子题 qid JSON 编码失败：{err}")))?;
        out.push_str(&key);
        out.push_str(":{\"type\":");
        out.push_str(&child.raw_answer_type.to_string());
        out.push_str(",\"answer\":");
        match (child.raw_answer_type, value) {
            (0, CompositeChildAnswer::Choice(option_key)) => {
                let encoded = serde_json::to_string(option_key).map_err(|err| {
                    KernelError::internal(format!("组合题选项 JSON 编码失败：{err}"))
                })?;
                out.push_str(&encoded);
            }
            (1, CompositeChildAnswer::MultiChoice(option_keys)) => {
                let mut keys = option_keys.clone();
                keys.sort();
                let joined = keys.concat();
                let encoded = serde_json::to_string(&joined).map_err(|err| {
                    KernelError::internal(format!("组合题多选 JSON 编码失败：{err}"))
                })?;
                out.push_str(&encoded);
            }
            (2, CompositeChildAnswer::FillBlank(answer)) => {
                let blanks: Vec<serde_json::Value> = answer
                    .blanks
                    .iter()
                    .map(|blank| {
                        serde_json::json!({
                            "content": render_text_html(&blank.text),
                            "name": blank.index.to_string(),
                        })
                    })
                    .collect();
                let encoded = serde_json::to_string(&blanks).map_err(|err| {
                    KernelError::internal(format!("组合题填空 JSON 编码失败：{err}"))
                })?;
                out.push_str(&encoded);
            }
            (3, CompositeChildAnswer::Judge(value)) => {
                out.push_str(if *value { "true" } else { "false" });
            }
            (4, CompositeChildAnswer::Text(answer)) => {
                let artifact_count = answer.artifacts.as_deref().map_or(0, <[_]>::len);
                let owner = format!("{}/{}", question.qid, child.qid);
                let html = render_text_with_artifacts(
                    &answer.text,
                    artifact_count,
                    &owner,
                    embeds,
                    require_embeds,
                )?;
                let encoded = serde_json::to_string(&html).map_err(|err| {
                    KernelError::internal(format!("组合题文本 JSON 编码失败：{err}"))
                })?;
                out.push_str(&encoded);
            }
            _ => {
                return Err(KernelError::new(
                    ErrorCode::ValidationFailed,
                    format!(
                        "组合题 {} 子题 {} 的答案类型与原码 {} 不匹配",
                        question.qid, child.qid, child.raw_answer_type
                    ),
                ));
            }
        }
        out.push('}');
    }
    out.push_str("}]");
    Ok(out)
}

/// 文本答案按编辑器的 HTML 形状提交：每行一个 `<p>`，HTML 特殊字符转义。
/// 与参考 `wrap_text_answer` 一致；契约层仍只接受纯文本。
fn render_text_with_artifacts(
    text: &str,
    artifact_count: usize,
    owner: &str,
    embeds: &BTreeMap<(String, u32), String>,
    require_embeds: bool,
) -> Result<String, KernelError> {
    let mut out = render_text_html(text);
    for slot in 0..artifact_count {
        let key = (owner.to_string(), u32::try_from(slot).unwrap_or(u32::MAX));
        match embeds.get(&key) {
            Some(embed) => out.push_str(embed),
            None if require_embeds => {
                return Err(KernelError::new(
                    ErrorCode::Internal,
                    format!("题 {owner} 的附件 {slot} 缺少上传嵌入结果"),
                ));
            }
            None => {}
        }
    }
    Ok(out)
}

fn render_text_html(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for line in text.split(['\n', '\r']) {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        out.push_str("<p>");
        escape_html_into(line, &mut out);
        out.push_str("</p>");
    }
    out
}

fn escape_html_into(text: &str, out: &mut String) {
    for ch in text.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#x27;"),
            _ => out.push(ch),
        }
    }
}

fn require_answer_field(
    slot: &crate::proto::model::AnswerSlot,
    qid: &str,
) -> Result<String, KernelError> {
    slot.answer_field.clone().ok_or_else(|| {
        KernelError::new(
            ErrorCode::ParseDrift,
            format!("作答页缺少题 {qid} 的 answer 字段"),
        )
    })
}

fn set_field(form: &mut SubmitForm, name: &str, value: &str) -> Result<(), KernelError> {
    let field = form
        .fields
        .iter_mut()
        .find(|field| field.name == name)
        .ok_or_else(|| {
            KernelError::new(ErrorCode::ParseDrift, format!("作答页表单缺少字段 {name}"))
        })?;
    field.value = value.to_string();
    Ok(())
}

fn request_summary(form: &SubmitForm) -> WriteRequestSummary {
    request_summary_from_path(
        &endpoint_path(&form.action_url),
        u32::try_from(form.fields.len()).unwrap_or(u32::MAX),
    )
}

pub(super) fn request_summary_from_path(
    endpoint_path: &str,
    field_count: u32,
) -> WriteRequestSummary {
    WriteRequestSummary {
        endpoint_path: endpoint_path.to_string(),
        field_count,
        mode: WriteMode::Submit,
    }
}

/// 只保留动作 URL 的路径：去掉 query（可能带签名/token）、fragment 与主机。
fn endpoint_path(action_url: &str) -> String {
    let without_fragment = action_url.split('#').next().unwrap_or(action_url);
    let without_query = without_fragment
        .split('?')
        .next()
        .unwrap_or(without_fragment);
    if let Some((_, rest)) = without_query.split_once("://") {
        match rest.find('/') {
            Some(index) => rest[index..].to_string(),
            None => "/".to_string(),
        }
    } else {
        without_query.to_string()
    }
}

/// 已上传附件在 checkpoint 中的最小记录；不包含本地路径、文件名或答案内容。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct UploadedArtifactRecord {
    pub owner: String,
    pub slot: u32,
    pub kind: ArtifactKind,
    pub sha256: String,
    pub objectid: String,
    pub embed_digest: String,
}

/// 待上传附件：`owner` 为顶层题 qid 或组合题 `父qid/子qid`，`slot` 为该答案内序号。
#[derive(Debug, Clone)]
pub(crate) struct PendingArtifact {
    pub qid: String,
    pub owner: String,
    pub slot: u32,
    pub artifact: ValidatedArtifact,
}

pub(crate) fn pending_artifacts(
    validated: &[ValidatedAnswer],
    access: &ArtifactAccess,
) -> Result<Vec<PendingArtifact>, KernelError> {
    let mut pending = Vec::new();
    for answer in validated {
        match answer {
            ValidatedAnswer::Text { qid, artifacts, .. } => {
                for (slot, artifact) in artifacts.iter().enumerate() {
                    pending.push(PendingArtifact {
                        qid: qid.clone(),
                        owner: qid.clone(),
                        slot: u32::try_from(slot)
                            .map_err(|_| KernelError::internal("附件数量超出上限"))?,
                        artifact: artifact.clone(),
                    });
                }
            }
            ValidatedAnswer::Composite { qid, answers } => {
                for (child_qid, child) in answers {
                    let CompositeChildAnswer::Text(text) = child else {
                        continue;
                    };
                    let Some(artifacts) = &text.artifacts else {
                        continue;
                    };
                    for (slot, artifact) in artifacts.iter().enumerate() {
                        let validated = access
                            .validate_artifact(child_qid, artifact)
                            .map_err(answer_error)?;
                        pending.push(PendingArtifact {
                            qid: child_qid.clone(),
                            owner: format!("{qid}/{child_qid}"),
                            slot: u32::try_from(slot)
                                .map_err(|_| KernelError::internal("附件数量超出上限"))?,
                            artifact: validated,
                        });
                    }
                }
            }
            _ => {}
        }
    }
    pending.sort_by(|left, right| {
        left.owner
            .cmp(&right.owner)
            .then(left.slot.cmp(&right.slot))
    });
    Ok(pending)
}

/// 与 D60 一致的附件嵌入 HTML：图片进 `<img>`，非图片进 `<a>`（文件名转义）。
pub(crate) fn embed_html(artifact: &ValidatedArtifact, objectid: &str) -> String {
    if artifact.kind == ArtifactKind::Image {
        format!(
            r#"<img class="ans-ued-img" src="https://p.ananas.chaoxing.com/star4/{objectid}/origin.png">"#
        )
    } else {
        let mut out = String::from(r#"<a href="/mooc-ans/ueditorupload/read?objectId="#);
        out.push_str(objectid);
        out.push_str("\">");
        escape_html_into(&artifact.filename, &mut out);
        out.push_str("</a>");
        out
    }
}

/// objectid 会被直接拼入嵌入 HTML/URL；只允许安全字符，避免属性或路径注入。
pub(crate) fn valid_objectid(objectid: &str) -> bool {
    !objectid.is_empty()
        && objectid.len() <= 128
        && objectid != "."
        && objectid != ".."
        && objectid
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.'))
}

/// 复用已有上传记录；没有匹配记录时先重新校验本地文件再上传一次。
///
/// 上传前复核可缩小 TOCTOU 窗口，但复核与上传打开文件之间仍有竞态；
/// 相同内容出现在不同 owner/slot 时按各自槽位独立上传（不做跨槽位去重）。
#[allow(clippy::too_many_arguments)]
pub(crate) async fn resolve_or_upload_artifact(
    platform: &Platform,
    store: &mut Store,
    profile_id: i64,
    upload: &UploadContext,
    referer: &str,
    item: &PendingArtifact,
    records: &mut Vec<UploadedArtifactRecord>,
    access: &ArtifactAccess,
) -> Result<String, KernelError> {
    if let Some(record) = records.iter().rev().find(|record| {
        record.owner == item.owner
            && record.slot == item.slot
            && record.kind == item.artifact.kind
            && record.sha256 == item.artifact.sha256
            && valid_objectid(&record.objectid)
            && record.embed_digest
                == sha256_hex(embed_html(&item.artifact, &record.objectid).as_bytes())
    }) {
        return Ok(embed_html(&item.artifact, &record.objectid));
    }
    let path = access
        .recheck_for_upload(&item.qid, &item.artifact)
        .map_err(answer_error)?;
    let objectid = platform
        .homework_upload_attachment(store, profile_id, upload, referer, &item.artifact, &path)
        .await?;
    if !valid_objectid(&objectid) {
        return Err(KernelError::new(
            ErrorCode::ParseDrift,
            "附件上传返回的 objectid 非法",
        ));
    }
    let embed = embed_html(&item.artifact, &objectid);
    let embed_digest = sha256_hex(embed.as_bytes());
    records.retain(|record| !(record.owner == item.owner && record.slot == item.slot));
    records.push(UploadedArtifactRecord {
        owner: item.owner.clone(),
        slot: item.slot,
        kind: item.artifact.kind,
        sha256: item.artifact.sha256.clone(),
        objectid,
        embed_digest,
    });
    Ok(embed)
}

pub(crate) fn answer_error(err: AnswerError) -> KernelError {
    let code = err.code();
    let message = err.to_string();
    let details = match &err {
        AnswerError::DuplicateQid { qid }
        | AnswerError::UnknownQid { qid }
        | AnswerError::MissingQid { qid } => {
            serde_json::json!({ "qid": qid })
        }
        AnswerError::QuestionUnsupported {
            unsupported_count,
            raw_types,
            qids,
            truncated,
        } => serde_json::json!({
            "unsupported_count": unsupported_count,
            "raw_types": raw_types,
            "qids": qids,
            "truncated": truncated,
        }),
        AnswerError::InvalidQuestion { qid, reason } => {
            serde_json::json!({ "qid": qid, "reason": reason })
        }
        AnswerError::KindMismatch {
            qid,
            expected,
            actual,
        } => serde_json::json!({
            "qid": qid,
            "expected": expected,
            "actual": actual,
        }),
        AnswerError::InvalidAnswer { qid, field, reason } => {
            serde_json::json!({ "qid": qid, "field": field, "reason": reason })
        }
        AnswerError::ArtifactMissing { qid, field } => {
            serde_json::json!({ "qid": qid, "field": field })
        }
    };
    let hint = if code == ErrorCode::Unsupported {
        "题集含 v1 未支持的题型；不支持题无法提交，请移除后重试或等待后续版本"
    } else {
        "按 answer-set 契约修正 answers.json 中的缺失、重复、越界或非法项后重试"
    };
    KernelError::new(code, message)
        .with_details(details)
        .with_next(NextStep::Fix {
            hint: hint.to_string(),
        })
}

/// 只读回查的稳定结果；`state` 为 `Pending` 表示平台回查未发现已提交。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ReadonlyVerdict {
    Submitted,
    Pending,
}

/// 通过作业列表状态做只读回查，不发任何写请求。
pub(super) async fn readonly_verify(
    platform: &Platform,
    store: &mut Store,
    profile_id: i64,
    course_keyword_text: &str,
    target: &WriteTarget,
) -> Result<(ReadonlyVerdict, String), KernelError> {
    let course = if target.course_id.trim().is_empty() {
        resolve_course(platform, store, profile_id, course_keyword_text, None).await?
    } else {
        resolve_course_selector(
            platform,
            store,
            profile_id,
            None,
            Some(&target.course_id),
            Some(&target.class_id),
        )
        .await?
    };
    let item = resolve_work_item(platform, store, profile_id, &course, target.index).await?;
    let status = item.status.trim();
    if status.is_empty() || is_pending(status) {
        Ok((
            ReadonlyVerdict::Pending,
            "readonly:homework_list".to_string(),
        ))
    } else {
        Ok((
            ReadonlyVerdict::Submitted,
            "readonly:homework_list".to_string(),
        ))
    }
}

/// 返回 `xxt.write-result/v1` 的 `result` 序列化后写入 run；不在错误中回显答案。
pub(super) fn serialize_result(
    result: &xxt_core::contract::v2::WriteResult,
) -> Result<String, KernelError> {
    serde_json::to_string(result)
        .map_err(|err| KernelError::internal(format!("写入结果序列化失败：{err}")))
}

fn intent_state_label(state: crate::kernel::store::WriteIntentState) -> &'static str {
    match state {
        crate::kernel::store::WriteIntentState::Intent => "intent",
        crate::kernel::store::WriteIntentState::Confirmed => "confirmed",
        crate::kernel::store::WriteIntentState::Unknown => "unknown",
        crate::kernel::store::WriteIntentState::Failed => "failed",
    }
}

#[cfg(test)]
mod tests {
    use super::endpoint_path;
    #[test]
    fn endpoint_path_strips_host_query_and_fragment() {
        assert_eq!(
            endpoint_path(
                "https://mooc1.chaoxing.com/mooc-ans/work/addStudentWorkNewWeb?token=secret#x"
            ),
            "/mooc-ans/work/addStudentWorkNewWeb"
        );
        assert_eq!(
            endpoint_path("/work/addStudentWorkNewWeb?x=1"),
            "/work/addStudentWorkNewWeb"
        );
    }
}
