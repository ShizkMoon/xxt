//! `homework.*` 四条命令：作业列表、详情、题目契约、题目资产物化。

use schemars::JsonSchema;
use serde::Deserialize;
use xxt_core::contract::v2::manifest::{Effect, PauseKind, Scope};
use xxt_core::contract::v2::{
    CourseTally, HomeworkDetail, HomeworkDetailVersion, HomeworkList, HomeworkListRow,
    HomeworkListVersion, ListView, MaterializeOutput, ProgressView, QuestionSet,
};

use crate::chaoxing::Platform;
use crate::kernel::command::{BoxFuture, Command, CommandMeta, TypedCommand};
use crate::kernel::dispatcher::Context;
use crate::kernel::error::{ErrorCode, KernelError, NextStep};
use crate::kernel::registry::Registry;
use crate::kernel::store::Store;
use crate::proto::model::{Date, DateTime};

use super::assets::{create_materialize_run, materialize_sync, MaterializeTask};
use super::common::{
    course_keyword, format_deadline, is_pending, optional_clazzid, parse_deadline, resolve_course,
    resolve_index, resolve_work_item,
};
use super::pagination::paginate;
use super::question::build_question_set;

#[derive(Debug, Clone, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct HomeworkListArgs {
    pub course: String,
    #[serde(default)]
    pub clazzid: Option<String>,
    #[serde(default)]
    pub include_finished: bool,
    #[serde(default)]
    pub view: ListView,
    #[serde(default)]
    pub cursor: Option<String>,
    #[serde(default)]
    pub limit: Option<u32>,
}

#[derive(Debug, Clone, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct HomeworkShowArgs {
    pub course: String,
    #[serde(default)]
    pub clazzid: Option<String>,
    #[serde(default)]
    pub index: Option<u32>,
    #[serde(default)]
    pub n: Option<u32>,
}

#[derive(Debug, Clone, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct HomeworkQuestionsArgs {
    pub course: String,
    #[serde(default)]
    pub clazzid: Option<String>,
    #[serde(default)]
    pub index: Option<u32>,
    #[serde(default)]
    pub n: Option<u32>,
}

#[derive(Debug, Clone, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct HomeworkFilesArgs {
    pub course: String,
    #[serde(default)]
    pub clazzid: Option<String>,
    #[serde(default)]
    pub index: Option<u32>,
    #[serde(default)]
    pub n: Option<u32>,
    #[serde(default)]
    pub detach: bool,
}

pub fn commands() -> Vec<Box<dyn Command>> {
    vec![
        Box::new(TypedCommand::new(
            CommandMeta {
                id: "homework.list",
                cli: &["homework", "list"],
                summary: "列出课程作业（xxt.homework-list/v1，默认 brief 分页）",
                scope: Scope::Read,
                requires_profile: true,
                effect: Effect::Read,
                idempotent: true,
                durable: false,
                pauses: &[],
            },
            list_handler,
        )),
        Box::new(TypedCommand::new(
            CommandMeta {
                id: "homework.show",
                cli: &["homework", "show"],
                summary: "作业详情标量（xxt.homework-detail/v1）",
                scope: Scope::Read,
                requires_profile: true,
                effect: Effect::Read,
                idempotent: true,
                durable: false,
                pauses: &[],
            },
            show_handler,
        )),
        Box::new(TypedCommand::new(
            CommandMeta {
                id: "homework.questions",
                cli: &["homework", "questions"],
                summary: "作答页题目契约，不下载字节（xxt.question-set/v1）",
                scope: Scope::Read,
                requires_profile: true,
                effect: Effect::Read,
                idempotent: true,
                durable: false,
                pauses: &[],
            },
            questions_handler,
        )),
        Box::new(TypedCommand::new(
            CommandMeta {
                id: "homework.files",
                cli: &["homework", "files"],
                summary: "物化题目引用资产到 CAS（xxt.asset-manifest/v1 或 xxt.job-status/v1）",
                scope: Scope::Read,
                requires_profile: true,
                effect: Effect::Materialize,
                idempotent: true,
                durable: true,
                pauses: &[
                    PauseKind::Rate,
                    PauseKind::Captcha,
                    PauseKind::Window,
                    PauseKind::Auth,
                ],
            },
            files_handler,
        )),
    ]
}

fn list_handler<'a>(
    ctx: &'a mut Context,
    registry: &'a Registry,
    args: HomeworkListArgs,
) -> BoxFuture<'a, Result<HomeworkList, KernelError>> {
    Box::pin(async move { list_async(ctx, registry, args).await })
}

async fn list_async(
    ctx: &mut Context,
    _registry: &Registry,
    args: HomeworkListArgs,
) -> Result<HomeworkList, KernelError> {
    let profile_id = ctx
        .profile_id()
        .ok_or_else(|| KernelError::profile_required("homework.list"))?;
    let keyword = course_keyword(&args.course)?;
    let clazzid = optional_clazzid(args.clazzid);
    let services = ctx.require_services()?;
    let course = resolve_course(
        &services.platform,
        &mut ctx.store,
        profile_id,
        &keyword,
        clazzid.as_deref(),
    )
    .await?;
    let list = services
        .platform
        .homework_list(&mut ctx.store, profile_id, course.clone())
        .await?;
    let today = Date::from_unix_secs(ctx.now());
    let full = args.view == ListView::Full;
    let total = list.items.len() as u32;
    let pending = list
        .items
        .iter()
        .filter(|item| is_pending(&item.status))
        .count() as u32;
    let tally = CourseTally {
        course: course.name.clone(),
        total,
        pending,
        progress: list.progress.map(|progress| ProgressView {
            done: progress.done,
            total: progress.total,
        }),
    };
    let mut rows: Vec<(HomeworkListRow, Option<DateTime>)> = Vec::new();
    for item in list.items {
        let pending = is_pending(&item.status);
        if !pending && !args.include_finished {
            continue;
        }
        let deadline = if pending {
            pending_deadline(
                &services.platform,
                &mut ctx.store,
                profile_id,
                &item.url,
                today,
            )
            .await?
        } else {
            None
        };
        let sort_at = deadline
            .as_deref()
            .and_then(|text| parse_deadline(text, today));
        let class_id = if item.class_id.is_empty() {
            course.clazzid.clone()
        } else {
            item.class_id
        };
        let course_id = if item.course_id.is_empty() {
            course.courseid.clone()
        } else {
            item.course_id
        };
        rows.push((
            HomeworkListRow {
                class_id: full.then_some(class_id),
                course: course.name.clone(),
                course_id: full.then_some(course_id),
                deadline,
                index: item.index,
                status: item.status,
                title: item.title,
                work_id: full.then_some(item.work_id),
            },
            sort_at,
        ));
    }
    rows.sort_by_key(|(_, when)| match when {
        Some(at) if at.date >= today => (0u8, at.total_minutes()),
        Some(at) => (1u8, at.total_minutes()),
        None => (2u8, 0),
    });
    let rows: Vec<HomeworkListRow> = rows.into_iter().map(|(row, _)| row).collect();
    let (rows, next_cursor) = paginate(rows, args.limit, args.cursor.as_deref())?;
    Ok(HomeworkList {
        schema_version: HomeworkListVersion,
        view: args.view,
        rows,
        tallies: vec![tally],
        failed: Vec::new(),
        next_cursor,
    })
}

async fn pending_deadline(
    platform: &Platform,
    store: &mut Store,
    profile_id: i64,
    url: &str,
    today: Date,
) -> Result<Option<String>, KernelError> {
    if !url.starts_with("http") {
        return Ok(None);
    }
    let meta = match platform
        .homework_meta(store, profile_id, url.to_owned())
        .await
    {
        Ok(meta) => meta,
        Err(err)
            if matches!(
                err.code(),
                ErrorCode::Auth | ErrorCode::Captcha | ErrorCode::RiskControl
            ) =>
        {
            return Err(err);
        }
        Err(_) => return Ok(None),
    };
    let Some(text) = meta.deadline else {
        return Ok(None);
    };
    let text = text.trim();
    if text.is_empty() {
        return Ok(None);
    }
    Ok(Some(format_deadline(text, today)))
}

fn show_handler<'a>(
    ctx: &'a mut Context,
    registry: &'a Registry,
    args: HomeworkShowArgs,
) -> BoxFuture<'a, Result<HomeworkDetail, KernelError>> {
    Box::pin(async move { show_async(ctx, registry, args).await })
}

async fn show_async(
    ctx: &mut Context,
    _registry: &Registry,
    args: HomeworkShowArgs,
) -> Result<HomeworkDetail, KernelError> {
    let profile_id = ctx
        .profile_id()
        .ok_or_else(|| KernelError::profile_required("homework.show"))?;
    let keyword = course_keyword(&args.course)?;
    let clazzid = optional_clazzid(args.clazzid);
    let index = resolve_index(args.index, args.n)?;
    let services = ctx.require_services()?;
    let course = resolve_course(
        &services.platform,
        &mut ctx.store,
        profile_id,
        &keyword,
        clazzid.as_deref(),
    )
    .await?;
    let item = resolve_work_item(
        &services.platform,
        &mut ctx.store,
        profile_id,
        &course,
        index,
    )
    .await?;
    ensure_http_url(&item.url)?;
    let meta = services
        .platform
        .homework_meta(&mut ctx.store, profile_id, item.url)
        .await?;
    let status = if item.status.trim().is_empty() {
        "未知".to_owned()
    } else {
        item.status
    };
    let title = meta.title.or_else(|| {
        let title = item.title.trim();
        (!title.is_empty()).then(|| title.to_owned())
    });
    Ok(HomeworkDetail {
        schema_version: HomeworkDetailVersion,
        course: course.name,
        index,
        status,
        title,
        question_count: meta.question_count,
        full_score: meta.full_score,
        start_time: clean_text(meta.start_time),
        deadline: clean_text(meta.deadline),
        score: meta.score,
    })
}

fn questions_handler<'a>(
    ctx: &'a mut Context,
    registry: &'a Registry,
    args: HomeworkQuestionsArgs,
) -> BoxFuture<'a, Result<QuestionSet, KernelError>> {
    Box::pin(async move { questions_async(ctx, registry, args).await })
}

async fn questions_async(
    ctx: &mut Context,
    _registry: &Registry,
    args: HomeworkQuestionsArgs,
) -> Result<QuestionSet, KernelError> {
    let profile_id = ctx
        .profile_id()
        .ok_or_else(|| KernelError::profile_required("homework.questions"))?;
    let keyword = course_keyword(&args.course)?;
    let clazzid = optional_clazzid(args.clazzid);
    let index = resolve_index(args.index, args.n)?;
    let services = ctx.require_services()?;
    let course = resolve_course(
        &services.platform,
        &mut ctx.store,
        profile_id,
        &keyword,
        clazzid.as_deref(),
    )
    .await?;
    let item = resolve_work_item(
        &services.platform,
        &mut ctx.store,
        profile_id,
        &course,
        index,
    )
    .await?;
    ensure_http_url(&item.url)?;
    let page = services
        .platform
        .homework_dowork(&mut ctx.store, profile_id, item.url)
        .await?;
    build_question_set(page.as_ref())
}

fn files_handler<'a>(
    ctx: &'a mut Context,
    registry: &'a Registry,
    args: HomeworkFilesArgs,
) -> BoxFuture<'a, Result<MaterializeOutput, KernelError>> {
    Box::pin(async move { files_async(ctx, registry, args).await })
}

async fn files_async(
    ctx: &mut Context,
    _registry: &Registry,
    args: HomeworkFilesArgs,
) -> Result<MaterializeOutput, KernelError> {
    let profile_id = ctx
        .profile_id()
        .ok_or_else(|| KernelError::profile_required("homework.files"))?;
    let keyword = course_keyword(&args.course)?;
    let clazzid = optional_clazzid(args.clazzid);
    let index = resolve_index(args.index, args.n)?;
    let task = MaterializeTask::HomeworkFiles {
        course: keyword,
        clazzid,
        index,
    };
    if args.detach {
        let status = create_materialize_run(ctx, profile_id, task).await?;
        return Ok(MaterializeOutput::Job(status));
    }
    let manifest = materialize_sync(ctx, profile_id, task).await?;
    Ok(MaterializeOutput::Manifest(manifest))
}

fn clean_text(value: Option<String>) -> Option<String> {
    value.and_then(|text| {
        let trimmed = text.trim();
        (!trimmed.is_empty()).then(|| trimmed.to_owned())
    })
}

fn ensure_http_url(url: &str) -> Result<(), KernelError> {
    if url.starts_with("http") {
        return Ok(());
    }
    Err(
        KernelError::new(ErrorCode::ParseDrift, "作业列表项没有详情页地址").with_next(
            NextStep::Fix {
                hint: "稍后重试；若持续出现请更新 xxt 以适配平台页面".to_string(),
            },
        ),
    )
}
