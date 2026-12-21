//! `run.status`（设计 §6 行 19）：单 run 返回 `xxt.job-status/v1`；不带 run 返回该 profile 的
//! 分页 run 列表 `xxt.run-list/v1`（行是同一种 `JobStatus`，默认 / 上限 50，不透明续页游标）。

use schemars::JsonSchema;
use serde::Deserialize;
use xxt_core::contract::v2::manifest::{Effect, Scope};
use xxt_core::contract::v2::{JobStatus, RunList, RunListVersion, RunStatusOutput};

use crate::kernel::command::{BoxFuture, Command, CommandMeta, TypedCommand};
use crate::kernel::dispatcher::Context;
use crate::kernel::error::KernelError;
use crate::kernel::registry::Registry;
use crate::kernel::runs::{job_status_from_run, Runs};
use crate::packs::library::pagination::paginate;

/// `xxt run status [<run>]` 的参数。带 `run` 时忽略分页字段（给了即报参数错误）。
#[derive(Debug, Clone, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct RunStatusArgs {
    #[serde(default)]
    pub run: Option<String>,
    #[serde(default)]
    pub limit: Option<u32>,
    #[serde(default)]
    pub cursor: Option<String>,
}

pub fn command() -> Box<dyn Command> {
    Box::new(TypedCommand::new(
        CommandMeta {
            id: "run.status",
            cli: &["run", "status"],
            summary:
                "读取 run 状态（xxt.job-status/v1）或该 profile 的 run 列表（xxt.run-list/v1）",
            scope: Scope::Read,
            requires_profile: true,
            effect: Effect::Read,
            idempotent: true,
            durable: false,
            pauses: &[],
        },
        status_handler,
    ))
}

fn status_handler<'a>(
    ctx: &'a mut Context,
    _registry: &'a Registry,
    args: RunStatusArgs,
) -> BoxFuture<'a, Result<RunStatusOutput, KernelError>> {
    Box::pin(async move { run_status(ctx, args).await })
}

/// `run.status` 的实现：按 profile 隔离；单 run 与列表都是同一个 `JobStatus` 行形状。
pub async fn run_status(
    ctx: &mut Context,
    args: RunStatusArgs,
) -> Result<RunStatusOutput, KernelError> {
    let profile_id = ctx
        .profile_id()
        .ok_or_else(|| KernelError::profile_required("run.status"))?;
    if let Some(run_id) = args.run.as_deref() {
        if run_id.trim().is_empty() {
            return Err(KernelError::invalid_args("run 不能为空"));
        }
        if args.limit.is_some() || args.cursor.is_some() {
            return Err(KernelError::invalid_args(
                "给出 run 时不能同时给 limit 或 cursor",
            ));
        }
        let status = Runs::new(&mut ctx.store, &ctx.config.notify)
            .job_status(profile_id, run_id)
            .map_err(KernelError::from)?;
        return Ok(RunStatusOutput::Run(status));
    }

    let mut runs = Runs::new(&mut ctx.store, &ctx.config.notify)
        .list_runs(profile_id, None)
        .map_err(KernelError::from)?;
    // 最近更新的在前；同一时刻按创建时间、id 倒序，保证顺序稳定可复现。
    runs.sort_by(|left, right| {
        right
            .updated_at
            .cmp(&left.updated_at)
            .then_with(|| right.created_at.cmp(&left.created_at))
            .then_with(|| right.id.cmp(&left.id))
    });
    let (page, next_cursor) = paginate(runs, args.limit, args.cursor.as_deref())?;
    let events_cursor = ctx
        .store
        .latest_event_seq(profile_id)
        .map_err(KernelError::from)?;
    let rows = page
        .iter()
        .map(|run| job_status_from_run(run, events_cursor))
        .collect::<Result<Vec<JobStatus>, _>>()
        .map_err(KernelError::from)?;
    Ok(RunStatusOutput::List(RunList {
        schema_version: RunListVersion,
        runs: rows,
        next_cursor,
    }))
}
