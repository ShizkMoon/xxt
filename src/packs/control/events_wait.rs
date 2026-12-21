//! `events.wait [--after <cursor>] [--run <id>] [--timeout 30]`（设计 §5.8、§6 行 21）。
//!
//! 游标是 `events.seq`；查询按 profile 隔离。保留窗口 = 最近 7 天且在每个 profile 最新
//! [`EVENTS_RETENTION_ROWS`] 行内（两者取交集：早于 7 天或落到 N 行之外的都视为窗口外）。
//!
//! - 给 `--after`：从游标往后回放并续等；游标早于保留窗口返回 `EventsTruncated` + 最新游标。
//! - 省略 `--after` 且带 `--run`：从该 run 保留窗口内最早事件回放，之后继续等该 run 的新事件。
//! - 两者都无：从当前 profile 最新游标起只等新事件。
//!
//! 长轮询到 `--timeout`（缺省 30 秒，上限 [`EVENTS_WAIT_MAX_SECS`]）；实际等待经 `Context`
//! 注入的 [`Waiter`]，测试不真睡。每页至多 [`EVENTS_PAGE_LIMIT`] 条，超时或无事件返回
//! 空 `events` 与 `next_cursor`。

use std::time::{Duration, Instant};

use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::json;
use xxt_core::contract::v2::manifest::{Effect, Scope};
use xxt_core::contract::v2::{
    EventRecord, EventType, EventVersion, EventsPage, EventsVersion, NextStep,
};

use crate::kernel::command::{BoxFuture, Command, CommandMeta, TypedCommand};
use crate::kernel::dispatcher::Context;
use crate::kernel::error::{ErrorCode, KernelError};
use crate::kernel::events::validate_payload;
use crate::kernel::registry::Registry;
use crate::kernel::store::Event;
use crate::kernel::waiter::Waiter;

/// 事件保留天数。
pub const EVENTS_RETENTION_DAYS: i64 = 7;
/// 事件保留窗口的时间长度（秒）。
pub const EVENTS_RETENTION_SECS: i64 = EVENTS_RETENTION_DAYS * 24 * 60 * 60;
/// 每个 profile 保留的最新事件行数上限（窗口外的行视为过期）。
pub const EVENTS_RETENTION_ROWS: i64 = 10_000;
/// 单页事件上限（`xxt.events/v1`）。
pub const EVENTS_PAGE_LIMIT: u32 = 100;
/// `--timeout` 缺省秒数。
pub const EVENTS_WAIT_DEFAULT_SECS: u32 = 30;
/// `--timeout` 上限秒数。
pub const EVENTS_WAIT_MAX_SECS: u32 = 60;
/// 长轮询的单次轮询间隔秒数。
pub const EVENTS_WAIT_POLL_SECS: u32 = 1;

/// `xxt events wait [--after <cursor>] [--run <id>] [--timeout <s>]` 的参数。
#[derive(Debug, Clone, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct EventsWaitArgs {
    #[serde(default)]
    pub after: Option<i64>,
    #[serde(default)]
    pub run: Option<String>,
    #[serde(default)]
    pub timeout: Option<u32>,
}

pub fn command() -> Box<dyn Command> {
    Box::new(TypedCommand::new(
        CommandMeta {
            id: "events.wait",
            cli: &["events", "wait"],
            summary: "按游标回放并在无新事件时长轮询（xxt.events/v1）",
            scope: Scope::Read,
            requires_profile: true,
            effect: Effect::Read,
            idempotent: true,
            durable: false,
            pauses: &[],
        },
        wait_handler,
    ))
}

fn wait_handler<'a>(
    ctx: &'a mut Context,
    _registry: &'a Registry,
    args: EventsWaitArgs,
) -> BoxFuture<'a, Result<EventsPage, KernelError>> {
    Box::pin(async move { wait_events(ctx, args).await })
}

/// `events.wait` 实现：使用 `Context` 里注入的等待器（默认真实 sleep）。
pub async fn wait_events(
    ctx: &mut Context,
    args: EventsWaitArgs,
) -> Result<EventsPage, KernelError> {
    let profile_id = ctx
        .profile_id()
        .ok_or_else(|| KernelError::profile_required("events.wait"))?;
    let waiter = ctx.waiter();
    wait_events_with(ctx, profile_id, args, waiter.as_ref()).await
}

/// 带显式等待器的实现（测试注入假等待器，不真睡）。
pub async fn wait_events_with(
    ctx: &mut Context,
    profile_id: i64,
    args: EventsWaitArgs,
    waiter: &dyn Waiter,
) -> Result<EventsPage, KernelError> {
    let after_arg = match args.after {
        Some(after) if after < 0 => {
            return Err(KernelError::invalid_args("after 必须是非负整数游标"));
        }
        other => other,
    };
    let run = match args.run {
        Some(run) if run.trim().is_empty() => {
            return Err(KernelError::invalid_args("run 不能为空"));
        }
        other => other,
    };
    let timeout_s = match args.timeout {
        Some(timeout) if timeout > EVENTS_WAIT_MAX_SECS => {
            return Err(KernelError::invalid_args(format!(
                "timeout 不能超过 {EVENTS_WAIT_MAX_SECS} 秒"
            )));
        }
        other => other.unwrap_or(EVENTS_WAIT_DEFAULT_SECS),
    };
    let now = ctx.now();
    let started = Instant::now();
    let metrics = crate::kernel::metrics::metrics_for_path(ctx.store.path());
    let mut events_rx = crate::kernel::events::global_event_notify().subscribe();
    let cutoff = now.saturating_sub(EVENTS_RETENTION_SECS);
    let latest_at_start = ctx
        .store
        .latest_event_seq(profile_id)
        .map_err(KernelError::from)?;

    // 初始游标：给 after 用 after；只带 run 从该 run 保留窗口最早事件之前开始；都无从最新游标等新事件。
    let after = match (after_arg, run.as_deref()) {
        (Some(after), _) => after,
        (None, Some(run_id)) => {
            match ctx
                .store
                .earliest_retained_run_seq(profile_id, run_id, cutoff, EVENTS_RETENTION_ROWS)
                .map_err(KernelError::from)?
            {
                Some(first) => first.saturating_sub(1),
                None => latest_at_start,
            }
        }
        (None, None) => latest_at_start,
    };

    let mut remaining = Duration::from_secs(u64::from(timeout_s));
    loop {
        if after_arg.is_some() {
            check_truncated(ctx, profile_id, after, cutoff)?;
        }
        let events = ctx
            .store
            .retained_events_after(
                profile_id,
                after,
                run.as_deref(),
                cutoff,
                EVENTS_RETENTION_ROWS,
                EVENTS_PAGE_LIMIT,
            )
            .map_err(KernelError::from)?;
        if !events.is_empty() {
            let next_cursor = events
                .last()
                .map(|event| event.seq)
                .unwrap_or(latest_at_start);
            let records = events
                .iter()
                .map(event_record)
                .collect::<Result<Vec<_>, _>>()?;
            if let Some(metrics) = &metrics {
                metrics.record_events_wait("event", started.elapsed().as_secs_f64());
            }
            return Ok(EventsPage {
                schema_version: EventsVersion,
                events: records,
                next_cursor,
            });
        }
        if remaining.is_zero() {
            let latest = ctx
                .store
                .latest_event_seq(profile_id)
                .map_err(KernelError::from)?;
            if let Some(metrics) = &metrics {
                metrics.record_events_wait("timeout", started.elapsed().as_secs_f64());
            }
            return Ok(EventsPage {
                schema_version: EventsVersion,
                events: Vec::new(),
                next_cursor: latest.max(after),
            });
        }
        let step = remaining.min(Duration::from_secs(u64::from(EVENTS_WAIT_POLL_SECS)));
        let waited = waiter.wait_for_event(step, &mut events_rx).await;
        remaining = remaining.saturating_sub(waited);
    }
}

fn check_truncated(
    ctx: &Context,
    profile_id: i64,
    after: i64,
    cutoff: i64,
) -> Result<(), KernelError> {
    let dropped_max = ctx
        .store
        .events_dropped_max_seq(profile_id, cutoff, EVENTS_RETENTION_ROWS)
        .map_err(KernelError::from)?;
    let Some(dropped_max) = dropped_max else {
        return Ok(());
    };
    if after >= dropped_max {
        return Ok(());
    }
    let latest = ctx
        .store
        .latest_event_seq(profile_id)
        .map_err(KernelError::from)?;
    Err(
        KernelError::new(
            ErrorCode::EventsTruncated,
            format!(
                "事件游标 {after} 早于保留窗口（{EVENTS_RETENTION_DAYS} 天或 {EVENTS_RETENTION_ROWS} 行）；最新游标 {latest}"
            ),
        )
        .with_next(NextStep::Fix {
            hint: format!("用 --after {latest} 从最新游标重新开始"),
        })
        .with_details(json!({
            "latest_cursor": latest,
            "retention_secs": EVENTS_RETENTION_SECS,
            "retention_rows": EVENTS_RETENTION_ROWS,
        })),
    )
}

/// 库里的 `events` 行 → 安全的事件记录。负载再校验一次 schema / 敏感键，畸形行不输出。
fn event_record(event: &Event) -> Result<EventRecord, KernelError> {
    let event_type = EventType::parse(&event.event_type).ok_or_else(|| {
        KernelError::internal(format!(
            "事件 {} 的类型未知：{}",
            event.seq, event.event_type
        ))
    })?;
    validate_payload(event_type, &event.payload)
        .map_err(|err| KernelError::internal(format!("事件 {} 负载校验失败：{err}", event.seq)))?;
    let data: serde_json::Value = serde_json::from_str(&event.payload).map_err(|err| {
        KernelError::internal(format!("事件 {} 负载不是合法 JSON：{err}", event.seq))
    })?;
    Ok(EventRecord {
        schema_version: EventVersion,
        seq: event.seq,
        profile_id: event.profile_id,
        run_id: event.run_id.clone(),
        event_type,
        created_at: event.created_at,
        data,
    })
}
