//! 隐藏 `__worker <run-id>` 的库实现（设计 §6、§7.2、§7.4）。
//!
//! worker 只针对一个已有 run：认领 15 s worker 租约（后台每 5 s 心跳续租），按 kind 调用
//! library / study / answer 的续跑执行器；执行器自己把完成 / 等待 / 失败写回 runs + result /
//! events。心跳失败或租约丢失时立刻停止（不覆盖他人状态、不写终态）。
//!
//! 这里不进 manifest；CLI 隐藏命令与 `--detach` 拉起同 bin `__worker <id>` 都调用本模块。

use std::ffi::OsStr;
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::time::Duration;

use serde_json::{json, Value};
use xxt_core::contract::v2::{JobStatus, JobStatusVersion, NextStep};

use crate::kernel::command::BoxFuture;
use crate::kernel::dispatcher::Context;
use crate::kernel::error::{ErrorCode, KernelError};
use crate::kernel::runs::{RunError, Runs, WORKER_HEARTBEAT_SECS, WORKER_LEASE_SECS};
use crate::kernel::store::{Run, RunState as StoreRunState, WaitingReason};
use crate::kernel::waiter::{TokioWaiter, Waiter};
use crate::packs::study::state::random_token_hex;

use super::resume::{
    answer_required, dispatch_active, ensure_bound_challenge_cleared, fresh_status,
    map_lease_error, waiting_answer_unknown_reconcilable,
};

/// 按 kind 调度的执行器缝：生产用 [`PackExecutor`]，测试可注入记录 / 阻塞型实现。
pub trait KindExecutor: Send + Sync {
    fn execute<'a>(
        &'a self,
        ctx: &'a mut Context,
        profile_id: i64,
        run: &'a Run,
        owner: &'a str,
    ) -> BoxFuture<'a, Result<JobStatus, KernelError>>;
}

/// 生产执行器：按 kind 调用 materialize / study / answer submit 的续跑函数。
#[derive(Debug, Clone, Copy, Default)]
pub struct PackExecutor;

impl KindExecutor for PackExecutor {
    fn execute<'a>(
        &'a self,
        ctx: &'a mut Context,
        profile_id: i64,
        run: &'a Run,
        owner: &'a str,
    ) -> BoxFuture<'a, Result<JobStatus, KernelError>> {
        Box::pin(async move { dispatch_active(ctx, profile_id, run.kind, &run.id, owner).await })
    }
}

/// worker 的可注入参数。默认：每 5 s 心跳、生产执行器、真实 sleep。
pub struct WorkerOptions {
    pub heartbeat_interval: Duration,
    pub executor: Arc<dyn KindExecutor>,
    pub waiter: Arc<dyn Waiter>,
}

impl Default for WorkerOptions {
    fn default() -> Self {
        Self {
            heartbeat_interval: Duration::from_secs(WORKER_HEARTBEAT_SECS as u64),
            executor: Arc::new(PackExecutor),
            waiter: Arc::new(TokioWaiter),
        }
    }
}

/// `__worker <run-id>`：用默认选项执行一个 run。
pub async fn run_worker(ctx: &mut Context, run_id: &str) -> Result<JobStatus, KernelError> {
    run_worker_with(ctx, run_id, WorkerOptions::default()).await
}

/// `__worker <run-id>` 的可注入实现。
///
/// - run 不存在 → 404；
/// - 终态 → 409（没有可执行任务）；
/// - `waiting(answer)` → 409 + `study.answer`；
/// - `waiting(captcha)` 带未消费 / 未过期绑定 challenge → 409；
/// - `waiting(window|rate)` 未到 `not_before` → 409 + retry；
/// - `running` 且租约有效 → 409 `RunBusy`；租约为空 / 过期则接管；
/// - 其余可推进的等待状态原子认领租约后按 kind 调度。
pub async fn run_worker_with(
    ctx: &mut Context,
    run_id: &str,
    options: WorkerOptions,
) -> Result<JobStatus, KernelError> {
    let owner = format!("worker:{}", random_token_hex());
    run_worker_with_owner(ctx, run_id, &owner, options).await
}

/// 同 [`run_worker_with`]，但由调用方提供租约 owner：serve supervisor 在停机取消任务时
/// 用同一 owner 释放租约，使 run 可被下次启动接管。owner 必须非空。
pub async fn run_worker_with_owner(
    ctx: &mut Context,
    run_id: &str,
    owner: &str,
    options: WorkerOptions,
) -> Result<JobStatus, KernelError> {
    if run_id.trim().is_empty() {
        return Err(KernelError::invalid_args("run 不能为空"));
    }
    if owner.trim().is_empty() {
        return Err(KernelError::invalid_args("owner 不能为空"));
    }
    let run = ctx
        .store
        .run(run_id)
        .map_err(KernelError::from)?
        .ok_or_else(|| KernelError::new(ErrorCode::NotFound, format!("找不到 run：{run_id}")))?;
    let profile_id = run.profile_id;
    let now = ctx.now();
    let owner = owner.to_string();

    if run.state == StoreRunState::Waiting
        && waiting_answer_unknown_reconcilable(ctx, profile_id, &run)?
    {
        return crate::packs::study::resume_study_run(ctx, profile_id, run_id).await;
    }

    match run.state {
        StoreRunState::Done
        | StoreRunState::Failed
        | StoreRunState::Dead
        | StoreRunState::Cancelled => {
            return Err(no_task(&run));
        }
        StoreRunState::Waiting => {
            match run.waiting_reason {
                Some(WaitingReason::Answer) => return Err(answer_required(run_id)),
                Some(WaitingReason::Captcha) => {
                    ensure_bound_challenge_cleared(ctx, profile_id, run_id, now)?;
                }
                Some(WaitingReason::Window | WaitingReason::Rate) => {
                    if let Some(not_before) = run.not_before {
                        if not_before > now {
                            return Err(KernelError::from(RunError::NotDue {
                                run_id: run_id.to_string(),
                                not_before,
                                now,
                            }));
                        }
                    }
                }
                Some(WaitingReason::Manual | WaitingReason::Auth) => {}
                None => {
                    return Err(KernelError::new(
                        ErrorCode::Conflict,
                        format!("run {run_id} 处于 waiting 但缺少 waiting_reason"),
                    )
                    .with_details(json!({ "run_id": run_id, "state": "waiting" })));
                }
            }
            Runs::new(&mut ctx.store, &ctx.config.notify)
                .resume_waiting(run_id, &owner, WORKER_LEASE_SECS, now)
                .map_err(|err| map_lease_error(err, now))?;
        }
        StoreRunState::Running => {
            Runs::new(&mut ctx.store, &ctx.config.notify)
                .acquire_worker_lease(run_id, &owner, now)
                .map_err(|err| map_lease_error(err, now))?;
        }
    }

    let mut heartbeat_store = ctx.store.reopen().map_err(KernelError::from)?;
    let heartbeat_notify = ctx.config.notify.clone();
    let heartbeat_clock = Arc::clone(&ctx.clock);
    let heartbeat_waiter = Arc::clone(&options.waiter);
    let heartbeat_interval = options.heartbeat_interval;
    let heartbeat_run_id = run_id.to_string();
    let heartbeat_owner = owner.clone();

    enum Race {
        Executed(Result<JobStatus, KernelError>),
        HeartbeatLost(KernelError),
    }

    let outcome = {
        let execute = options.executor.execute(ctx, profile_id, &run, &owner);
        let heartbeat = async move {
            loop {
                heartbeat_waiter.wait(heartbeat_interval).await;
                let now = heartbeat_clock.now_unix();
                let mut runs = Runs::new(&mut heartbeat_store, &heartbeat_notify);
                if let Err(err) = runs.heartbeat(&heartbeat_run_id, &heartbeat_owner, now) {
                    // 租约丢失 / 失效：只报告错误，不改 run 行，不覆盖新持有者的状态。
                    return match err {
                        RunError::LeaseLost { .. } | RunError::LeaseHeld { .. } => {
                            KernelError::new(
                                ErrorCode::RunBusy,
                                format!("run {heartbeat_run_id} 的 worker 租约已丢失，停止执行"),
                            )
                            .with_details(json!({
                                "run_id": heartbeat_run_id,
                                "lease_lost": true,
                            }))
                        }
                        other => KernelError::from(other),
                    };
                }
            }
        };
        tokio::pin!(execute);
        tokio::pin!(heartbeat);
        tokio::select! {
            result = &mut execute => Race::Executed(result),
            lost = &mut heartbeat => Race::HeartbeatLost(lost),
        }
    };

    match outcome {
        Race::Executed(Ok(_status)) => fresh_status(ctx, profile_id, run_id),
        Race::Executed(Err(err)) => Err(err),
        Race::HeartbeatLost(err) => Err(err),
    }
}

fn no_task(run: &Run) -> KernelError {
    KernelError::new(
        ErrorCode::Conflict,
        format!(
            "run {} 已是终态 {}，没有可执行的任务",
            run.id,
            run.state.as_str()
        ),
    )
    .with_details(json!({
        "run_id": run.id,
        "state": run.state.as_str(),
        "waiting_reason": run.waiting_reason.map(|reason| reason.as_str()),
    }))
    .with_next(NextStep::Fix {
        hint: "用 run status 查看状态；终态 run 不再由 __worker 推进".to_string(),
    })
}

/// `--detach` 拉起同 bin `__worker <run-id>` 的命令构造。
///
/// `data_dir` / `config` 只在显式给出时追加到 `__worker` 子命令之前（clap 全局参数）；
/// 只把 run id 作为独立 argv 传入，不走 shell、不经命令行传任何密钥。
pub fn detached_worker_command(
    exe: impl AsRef<OsStr>,
    run_id: &str,
    data_dir: Option<&Path>,
    config: Option<&Path>,
) -> std::io::Result<Command> {
    validate_run_id(run_id)?;
    let mut command = Command::new(exe);
    if let Some(dir) = data_dir {
        command.arg("--data-dir").arg(dir);
    }
    if let Some(path) = config {
        command.arg("--config").arg(path);
    }
    command
        .arg("__worker")
        .arg(run_id)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    Ok(command)
}

/// `--detach` 拉起同 bin `__worker <run-id>`（沿用当前环境的数据目录与配置）。
pub fn spawn_detached_worker(run_id: &str) -> std::io::Result<Child> {
    spawn_detached_worker_with(run_id, None, None)
}

/// 同 [`spawn_detached_worker`]，并把显式给出的 `--data-dir` / `--config` 传给子进程，
/// 保证 worker 指向同一数据目录与配置。
pub fn spawn_detached_worker_with(
    run_id: &str,
    data_dir: Option<&Path>,
    config: Option<&Path>,
) -> std::io::Result<Child> {
    validate_run_id(run_id)?;
    let exe = std::env::current_exe()?;
    detached_worker_command(exe, run_id, data_dir, config)?.spawn()
}

/// 是否属于带 `--detach` 选项的三条命令。
pub fn is_detach_command(command_id: &str) -> bool {
    matches!(
        command_id,
        "study.start" | "course.download" | "homework.files"
    )
}

/// 判断一条成功的命令输出是否应拉起 `__worker`，需要时返回 run id。
///
/// 只有 `study.start` / `course.download` / `homework.files` 且 `detach=true`，输出为
/// 可自动推进的 `xxt.job-status/v1` 且 run id 合法时才拉起：`running`，或
/// `waiting(captcha|rate|window)`。`waiting(answer|manual|auth)` 需要人工输入或显式
/// `run resume`，拉起 worker 会绕过暂停/等待语义；终态、无 run id 或其他输出一律不拉起。
pub fn detached_worker_target(command_id: &str, args: &Value, output: &Value) -> Option<String> {
    if !is_detach_command(command_id) {
        return None;
    }
    if args.get("detach") != Some(&Value::Bool(true)) {
        return None;
    }
    if output.get("schema_version").and_then(Value::as_str) != Some(JobStatusVersion::AS_STR) {
        return None;
    }
    match output.get("state").and_then(Value::as_str)? {
        "running" => {}
        "waiting" => {
            let reason = output.get("waiting_reason").and_then(Value::as_str)?;
            if !matches!(reason, "captcha" | "rate" | "window") {
                return None;
            }
        }
        _ => return None,
    }
    let run_id = output.get("run_id").and_then(Value::as_str)?;
    validate_run_id(run_id).ok()?;
    Some(run_id.to_string())
}

fn validate_run_id(run_id: &str) -> std::io::Result<()> {
    if run_id.is_empty() || run_id.starts_with('-') {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "run id 不合法",
        ));
    }
    Ok(())
}
