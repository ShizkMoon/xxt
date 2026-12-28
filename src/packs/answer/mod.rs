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

mod submit;
pub use submit::{reconcile_submit_run, resume_submit_run, resume_submit_run_for_profile};

use std::fmt;

use schemars::JsonSchema;
use serde::Deserialize;
use xxt_core::contract::v2::manifest::{Effect, PauseKind, Scope};
use xxt_core::contract::v2::{
    answer_set_digest, AnswerSet, ErrorCode, NextStep, QuestionSet, ValidatedAnswer, WriteMode,
    WriteOutput, WritePreview, WritePreviewVersion, WriteQuestionSummary, WriteRequestSummary,
    WriteTarget,
};

use crate::chaoxing::Platform;
use crate::kernel::command::{BoxFuture, Command, CommandMeta, TypedCommand};
use crate::kernel::dispatcher::Context;
use crate::kernel::error::KernelError;
use crate::kernel::registry::Registry;
use crate::kernel::store::Store;
use crate::proto::model::{Course, HomeworkItem, SubmitForm};

use crate::packs::shared::artifact::ArtifactAccess;
use crate::packs::shared::course::{
    course_keyword, is_pending, resolve_course, resolve_course_selector, resolve_index,
    resolve_work_item,
};
use crate::packs::shared::form::fill_form;
use crate::packs::shared::question::build_question_set;
use crate::packs::shared::validation::answer_error;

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
    let services = crate::services::require_services(ctx)?;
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
    let prepared = prepare_submit(PrepareSubmit {
        platform: &services.platform,
        store: &mut ctx.store,
        profile_id,
        course: &course,
        item: &item,
        index,
        answers: &args.answers,
        access: &access,
    })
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
            intent,
        )
        .await
        .map(WriteOutput::Result);
    }

    submit::commit(
        ctx,
        &services.platform,
        profile_id,
        submit::SubmitTarget {
            course_keyword: &keyword,
            course: &course,
            item: &item,
            args: &args,
        },
        prepared,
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

pub(super) struct PrepareSubmit<'a> {
    pub platform: &'a Platform,
    pub store: &'a mut Store,
    pub profile_id: i64,
    pub course: &'a Course,
    pub item: &'a HomeworkItem,
    pub index: u32,
    pub answers: &'a AnswerSet,
    pub access: &'a ArtifactAccess,
}

pub(super) async fn prepare_submit(req: PrepareSubmit<'_>) -> Result<Prepared, KernelError> {
    let PrepareSubmit {
        platform,
        store,
        profile_id,
        course,
        item,
        index,
        answers,
        access,
    } = req;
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
