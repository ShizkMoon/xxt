//! `course.*` 四条命令：列表、合并详情、资料列表、资料物化。

use super::assets::{MaterializeTask, create_materialize_run, materialize_sync};
use crate::kernel::command::{BoxFuture, Command, CommandMeta, TypedCommand};
use crate::kernel::dispatcher::Context;
use crate::kernel::error::KernelError;
use crate::kernel::registry::Registry;
use crate::packs::shared::course::{
    course_keyword, optional_clazzid, resolve_course, resolve_material_id,
};
use crate::packs::shared::pagination::paginate;
use schemars::JsonSchema;
use serde::Deserialize;
use xxt_core::contract::v2::manifest::{Effect, PauseKind, Scope};
use xxt_core::contract::v2::{
    ChapterNodeView, CourseDetail, CourseDetailVersion, CourseList, CourseListVersion, CoursePlan,
    CourseRow, CourseTaskPoint, ListView, MaterialList, MaterialListVersion, MaterialRow,
    MaterializeOutput, ProgressView, ReadOutput,
};
macro_rules! command {
    ($id:literal, $cli:expr, $summary:literal, $effect:expr, $durable:expr, $pauses:expr, $handler:ident) => {
        Box::new(TypedCommand::new(
            CommandMeta {
                id: $id,
                cli: $cli,
                summary: $summary,
                scope: Scope::Read,
                requires_profile: true,
                effect: $effect,
                idempotent: true,
                durable: $durable,
                pauses: $pauses,
            },
            $handler,
        ))
    };
}
macro_rules! read_handler {
    ($name:ident, $op:ident, $args:ty, $out:ty, $id:literal) => {
        fn $name<'a>(
            ctx: &'a mut Context,
            registry: &'a Registry,
            args: $args,
        ) -> BoxFuture<'a, Result<ReadOutput<$out>, KernelError>> {
            Box::pin(async move {
                let mut retry_allowed = true;
                loop {
                    let result = $op(ctx, registry, args.clone()).await;
                    match crate::packs::shared::read_challenge::finish_read(
                        ctx,
                        $id,
                        result,
                        retry_allowed,
                    )
                    .await?
                    {
                        crate::packs::shared::read_challenge::ReadFinish::Output(output) => {
                            return Ok(output);
                        }
                        crate::packs::shared::read_challenge::ReadFinish::Retry => {
                            retry_allowed = false
                        }
                    }
                }
            })
        }
    };
}
pub(super) use {command, read_handler};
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
        command! { "course.list", &["course", "list"], "列出课程（xxt.course-list/v1，默认 brief 分页）", Effect::Read, false, &[], list_handler },
        command! { "course.show", &["course", "show"], "课程进度、章节、任务点与策略合并视图（xxt.course-detail/v1）", Effect::Read, false, &[], show_handler },
        command! { "course.materials", &["course", "materials"], "列出课程资料区（xxt.material-list/v1，默认 brief 分页）", Effect::Read, false, &[], materials_handler },
        command! { "course.download", &["course", "download"], "物化课程资料/音频到 CAS（xxt.asset-manifest/v1 或 xxt.job-status/v1）", Effect::Materialize, true, &[PauseKind::Rate, PauseKind::Captcha, PauseKind::Window, PauseKind::Auth, ], download_handler },
    ]
}
read_handler! { list_handler, list_async, CourseListArgs, CourseList, "course.list" }
async fn list_async(
    ctx: &mut Context,
    _registry: &Registry,
    args: CourseListArgs,
) -> Result<CourseList, KernelError> {
    let profile_id = ctx
        .profile_id()
        .ok_or_else(|| KernelError::profile_required("course.list"))?;
    let services = crate::services::require_services(ctx)?;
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
read_handler! { show_handler, show_async, CourseShowArgs, CourseDetail, "course.show" }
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
    let services = crate::services::require_services(ctx)?;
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
read_handler! { materials_handler, materials_async, CourseMaterialsArgs, MaterialList, "course.materials" }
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
    let services = crate::services::require_services(ctx)?;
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
