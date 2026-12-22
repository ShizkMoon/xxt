//! `course.*` 四条命令：列表、合并详情、资料列表、资料物化。

use schemars::JsonSchema;
use serde::Deserialize;
use xxt_core::contract::v2::manifest::{Effect, PauseKind, Scope};
use xxt_core::contract::v2::{
    ChapterNodeView, CourseDetail, CourseDetailVersion, CourseList, CourseListVersion, CoursePlan,
    CourseRow, CourseTaskPoint, ListView, MaterialList, MaterialListVersion, MaterialRow,
    MaterializeOutput, ProgressView, ReadOutput,
};

use crate::kernel::command::{BoxFuture, Command, CommandMeta, TypedCommand};
use crate::kernel::dispatcher::Context;
use crate::kernel::error::KernelError;
use crate::kernel::registry::Registry;

use super::assets::{create_materialize_run, materialize_sync, MaterializeTask};
use super::common::{course_keyword, optional_clazzid, resolve_course, resolve_material_id};
use super::pagination::paginate;

#[derive(Debug, Clone, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CourseListArgs {
    #[serde(default)]
    pub view: ListView,
    #[serde(default)]
    pub cursor: Option<String>,
    #[serde(default)]
    pub limit: Option<u32>,
}

#[derive(Debug, Clone, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CourseShowArgs {
    pub course: String,
    #[serde(default)]
    pub clazzid: Option<String>,
}

#[derive(Debug, Clone, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CourseMaterialsArgs {
    pub course: String,
    #[serde(default)]
    pub clazzid: Option<String>,
    #[serde(default)]
    pub view: ListView,
    #[serde(default)]
    pub cursor: Option<String>,
    #[serde(default)]
    pub limit: Option<u32>,
}

#[derive(Debug, Clone, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CourseDownloadArgs {
    pub course: String,
    #[serde(default)]
    pub clazzid: Option<String>,
    #[serde(default)]
    pub material: Option<i64>,
    #[serde(default)]
    pub material_id: Option<i64>,
    #[serde(default)]
    pub detach: bool,
}

pub fn commands() -> Vec<Box<dyn Command>> {
    vec![
        Box::new(TypedCommand::new(
            CommandMeta {
                id: "course.list",
                cli: &["course", "list"],
                summary: "列出课程（xxt.course-list/v1，默认 brief 分页）",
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
                id: "course.show",
                cli: &["course", "show"],
                summary: "课程进度、章节、任务点与策略合并视图（xxt.course-detail/v1）",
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
                id: "course.materials",
                cli: &["course", "materials"],
                summary: "列出课程资料区（xxt.material-list/v1，默认 brief 分页）",
                scope: Scope::Read,
                requires_profile: true,
                effect: Effect::Read,
                idempotent: true,
                durable: false,
                pauses: &[],
            },
            materials_handler,
        )),
        Box::new(TypedCommand::new(
            CommandMeta {
                id: "course.download",
                cli: &["course", "download"],
                summary: "物化课程资料/音频到 CAS（xxt.asset-manifest/v1 或 xxt.job-status/v1）",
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
            download_handler,
        )),
    ]
}

fn list_handler<'a>(
    ctx: &'a mut Context,
    registry: &'a Registry,
    args: CourseListArgs,
) -> BoxFuture<'a, Result<ReadOutput<CourseList>, KernelError>> {
    Box::pin(async move {
        let mut retry_allowed = true;
        loop {
            let result = list_async(ctx, registry, args.clone()).await;
            match crate::kernel::read_challenge::finish_read(
                ctx,
                "course.list",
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
    args: CourseListArgs,
) -> Result<CourseList, KernelError> {
    let profile_id = ctx
        .profile_id()
        .ok_or_else(|| KernelError::profile_required("course.list"))?;
    let services = ctx.require_services()?;
    let schedule = services
        .platform
        .schedule(&mut ctx.store, profile_id)
        .await?;
    let active = schedule.active_names();
    let courses = services
        .platform
        .courses(&mut ctx.store, profile_id)
        .await?;
    let full = args.view == ListView::Full;
    let rows: Vec<CourseRow> = courses
        .into_iter()
        .map(|course| CourseRow {
            name: course.name.clone(),
            teacher: course.teacher,
            courseid: course.courseid,
            active: active.contains(course.name.trim()),
            clazzid: full.then_some(course.clazzid),
        })
        .collect();
    let (items, next_cursor) = paginate(rows, args.limit, args.cursor.as_deref())?;
    Ok(CourseList {
        schema_version: CourseListVersion,
        view: args.view,
        items,
        next_cursor,
    })
}

fn show_handler<'a>(
    ctx: &'a mut Context,
    registry: &'a Registry,
    args: CourseShowArgs,
) -> BoxFuture<'a, Result<ReadOutput<CourseDetail>, KernelError>> {
    Box::pin(async move {
        let mut retry_allowed = true;
        loop {
            let result = show_async(ctx, registry, args.clone()).await;
            match crate::kernel::read_challenge::finish_read(
                ctx,
                "course.show",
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
    args: CourseShowArgs,
) -> Result<CourseDetail, KernelError> {
    let profile_id = ctx
        .profile_id()
        .ok_or_else(|| KernelError::profile_required("course.show"))?;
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
    let tree = services
        .platform
        .chapters(&mut ctx.store, profile_id, course.clone())
        .await?;
    let chapters: Vec<ChapterNodeView> = tree
        .nodes
        .into_iter()
        .map(|node| ChapterNodeView {
            level: node.level,
            text: node.text,
        })
        .collect();
    let task_points = chapters
        .iter()
        .filter(|node| node.level == 1)
        .filter_map(|node| {
            let (text, status) = node.text.split_once(" | ")?;
            Some(CourseTaskPoint {
                text: text.trim().to_owned(),
                status: status.trim().to_owned(),
            })
        })
        .collect();
    Ok(CourseDetail {
        schema_version: CourseDetailVersion,
        course: course.name,
        teacher: course.teacher,
        courseid: course.courseid,
        clazzid: course.clazzid,
        progress: tree.progress.map(|progress| ProgressView {
            done: progress.done,
            total: progress.total,
        }),
        nodes: chapters.clone(),
        chapters,
        plan: CoursePlan { task_points },
    })
}

fn materials_handler<'a>(
    ctx: &'a mut Context,
    registry: &'a Registry,
    args: CourseMaterialsArgs,
) -> BoxFuture<'a, Result<ReadOutput<MaterialList>, KernelError>> {
    Box::pin(async move {
        let mut retry_allowed = true;
        loop {
            let result = materials_async(ctx, registry, args.clone()).await;
            match crate::kernel::read_challenge::finish_read(
                ctx,
                "course.materials",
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

async fn materials_async(
    ctx: &mut Context,
    _registry: &Registry,
    args: CourseMaterialsArgs,
) -> Result<MaterialList, KernelError> {
    let profile_id = ctx
        .profile_id()
        .ok_or_else(|| KernelError::profile_required("course.materials"))?;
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
    let materials = services
        .platform
        .materials(&mut ctx.store, profile_id, course, None)
        .await?;
    let full = args.view == ListView::Full;
    let rows: Vec<MaterialRow> = materials
        .into_iter()
        .map(|material| MaterialRow {
            kind: material.kind,
            name: material.name,
            data_id: material.data_id,
            path: if full { material.path } else { None },
        })
        .collect();
    let (items, next_cursor) = paginate(rows, args.limit, args.cursor.as_deref())?;
    Ok(MaterialList {
        schema_version: MaterialListVersion,
        view: args.view,
        items,
        next_cursor,
    })
}

fn download_handler<'a>(
    ctx: &'a mut Context,
    registry: &'a Registry,
    args: CourseDownloadArgs,
) -> BoxFuture<'a, Result<MaterializeOutput, KernelError>> {
    Box::pin(async move { download_async(ctx, registry, args).await })
}

async fn download_async(
    ctx: &mut Context,
    _registry: &Registry,
    args: CourseDownloadArgs,
) -> Result<MaterializeOutput, KernelError> {
    let profile_id = ctx
        .profile_id()
        .ok_or_else(|| KernelError::profile_required("course.download"))?;
    let keyword = course_keyword(&args.course)?;
    let clazzid = optional_clazzid(args.clazzid);
    let material = resolve_material_id(args.material, args.material_id)?;
    let task = MaterializeTask::CourseDownload {
        course: keyword,
        clazzid,
        material,
    };
    if args.detach {
        let status = create_materialize_run(ctx, profile_id, task).await?;
        return Ok(MaterializeOutput::Job(status));
    }
    let manifest = materialize_sync(ctx, profile_id, task).await?;
    Ok(MaterializeOutput::Manifest(manifest))
}
