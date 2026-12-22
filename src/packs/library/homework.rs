//! `homework.*` 五条命令：作业列表、详情、批阅结果、题目契约、题目资产物化。

use std::collections::HashMap;

use schemars::JsonSchema;
use serde::Deserialize;
use xxt_core::contract::v2::manifest::{Effect, PauseKind, Scope};
use xxt_core::contract::v2::{
    CourseTally, HomeworkDetail, HomeworkDetailVersion, HomeworkList, HomeworkListRow,
    HomeworkListVersion, HomeworkResult, HomeworkResultOption, HomeworkResultQuestion,
    HomeworkResultSection, HomeworkResultVersion, ListView, MaterializeOutput, ProgressView,
    QuestionSet, ReadOutput,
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
pub struct HomeworkResultArgs {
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
                id: "homework.result",
                cli: &["homework", "result"],
                summary: "已批阅作业结果与逐题得分（xxt.homework-result/v1）",
                scope: Scope::Read,
                requires_profile: true,
                effect: Effect::Read,
                idempotent: true,
                durable: false,
                pauses: &[],
            },
            result_handler,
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
) -> BoxFuture<'a, Result<ReadOutput<HomeworkList>, KernelError>> {
    Box::pin(async move {
        let mut retry_allowed = true;
        loop {
            let result = list_async(ctx, registry, args.clone()).await;
            match crate::kernel::read_challenge::finish_read(
                ctx,
                "homework.list",
                result,
                retry_allowed,
            )
            .await?
            {
                crate::kernel::read_challenge::ReadFinish::Output(output) => return Ok(output),
                crate::kernel::read_challenge::ReadFinish::Retry => retry_allowed = false,
            }
        }
    })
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
    // 同一次列表里重复出现同一作业 URL 时只拉一次详情页（含失败后的 None）。
    let mut deadlines: HashMap<String, Option<String>> = HashMap::new();
    for item in list.items {
        let pending = is_pending(&item.status);
        if !pending && !args.include_finished {
            continue;
        }
        let deadline = if pending {
            if let Some(cached) = deadlines.get(&item.url) {
                cached.clone()
            } else {
                let value = pending_deadline(
                    &services.platform,
                    &mut ctx.store,
                    profile_id,
                    &item.url,
                    today,
                )
                .await?;
                deadlines.insert(item.url.clone(), value.clone());
                value
            }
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
) -> BoxFuture<'a, Result<ReadOutput<HomeworkDetail>, KernelError>> {
    Box::pin(async move {
        let mut retry_allowed = true;
        loop {
            let result = show_async(ctx, registry, args.clone()).await;
            match crate::kernel::read_challenge::finish_read(
                ctx,
                "homework.show",
                result,
                retry_allowed,
            )
            .await?
            {
                crate::kernel::read_challenge::ReadFinish::Output(output) => return Ok(output),
                crate::kernel::read_challenge::ReadFinish::Retry => retry_allowed = false,
            }
        }
    })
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

fn result_handler<'a>(
    ctx: &'a mut Context,
    registry: &'a Registry,
    args: HomeworkResultArgs,
) -> BoxFuture<'a, Result<ReadOutput<HomeworkResult>, KernelError>> {
    Box::pin(async move {
        let mut retry_allowed = true;
        loop {
            let result = result_async(ctx, registry, args.clone()).await;
            match crate::kernel::read_challenge::finish_read(
                ctx,
                "homework.result",
                result,
                retry_allowed,
            )
            .await?
            {
                crate::kernel::read_challenge::ReadFinish::Output(output) => return Ok(output),
                crate::kernel::read_challenge::ReadFinish::Retry => retry_allowed = false,
            }
        }
    })
}

async fn result_async(
    ctx: &mut Context,
    _registry: &Registry,
    args: HomeworkResultArgs,
) -> Result<HomeworkResult, KernelError> {
    let profile_id = ctx
        .profile_id()
        .ok_or_else(|| KernelError::profile_required("homework.result"))?;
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
    if is_pending(&item.status) {
        return Err(KernelError::new(
            ErrorCode::Conflict,
            format!("作业 {index} 尚未提交，不能查看批阅结果"),
        )
        .with_next(NextStep::Fix {
            hint: "先用 xxt homework show 查看作业状态".to_string(),
        }));
    }
    ensure_http_url(&item.url)?;
    let page = services
        .platform
        .homework_result(&mut ctx.store, profile_id, item.url)
        .await?
        .ok_or_else(|| {
            KernelError::new(
                ErrorCode::Conflict,
                format!("作业 {index} 尚未批阅或页面不提供批阅结果（旧版查看页）"),
            )
            .with_next(NextStep::Fix {
                hint: "先用 xxt homework show 查看作业状态；待教师批阅后再试".to_string(),
            })
        })?;
    let status = if item.status.trim().is_empty() {
        "未知".to_owned()
    } else {
        item.status
    };
    Ok(HomeworkResult {
        schema_version: HomeworkResultVersion,
        course: course.name,
        index,
        status,
        title: page.title,
        declared_count: page.declared_count,
        full_score: page.full_score,
        window: clean_text(page.window),
        score: clean_text(page.score),
        sections: page
            .sections
            .into_iter()
            .map(|section| HomeworkResultSection {
                title: section.title,
                count: section.count,
                full_score: section.full_score,
            })
            .collect(),
        questions: page
            .questions
            .into_iter()
            .map(|question| HomeworkResultQuestion {
                number: question.number,
                qid: question.qid,
                kind: question.kind,
                stem: question.stem,
                options: question
                    .options
                    .into_iter()
                    .map(|option| HomeworkResultOption {
                        key: option.key,
                        label: option.label,
                        text: option.text,
                    })
                    .collect(),
                my_answer: clean_answer(question.my_answer),
                correct_answer: clean_answer(question.correct_answer),
                score: clean_text(question.score),
            })
            .collect(),
    })
}

fn questions_handler<'a>(
    ctx: &'a mut Context,
    registry: &'a Registry,
    args: HomeworkQuestionsArgs,
) -> BoxFuture<'a, Result<ReadOutput<QuestionSet>, KernelError>> {
    Box::pin(async move {
        let mut retry_allowed = true;
        loop {
            let result = questions_async(ctx, registry, args.clone()).await;
            match crate::kernel::read_challenge::finish_read(
                ctx,
                "homework.questions",
                result,
                retry_allowed,
            )
            .await?
            {
                crate::kernel::read_challenge::ReadFinish::Output(output) => return Ok(output),
                crate::kernel::read_challenge::ReadFinish::Retry => retry_allowed = false,
            }
        }
    })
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

/// 多空答案用换行分隔、空位占一行；保留首尾空位，不按普通文本 trim。
fn clean_answer(value: Option<String>) -> Option<String> {
    value.and_then(|text| {
        if text.contains('\n') {
            return Some(text);
        }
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
