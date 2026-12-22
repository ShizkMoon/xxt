//! `run.resume <run>`（设计 §6 行 20、§7.2）：按设计只恢复可恢复的状态。
//!
//! 接受：
//! - `waiting(window / rate / manual / auth)`：`not_before` 到期（未到期 409 + retry）、
//!   抢占租约并按 kind 调用 library / study / answer 的续跑执行器；
//! - `waiting(captcha)`：绑定 challenge 已 `consumed` / 过期且 `not_before` 为空或到期才唤醒；
//! - `failed(WriteUnknown)`：只读回查（不重发写），可转 done / waiting(answer) 或保持 failed；
//! - `running` 且租约为空 / 过期：接管并按 checkpoint 续跑；有效租约 409 `RunBusy`。
//!
//! `waiting(answer)` 明确拒绝并给出 `study.answer` 下一步；`done` / `dead` / `cancelled` 与其它
//! `failed` 返回 409 不可恢复。并发 resume 靠 `resume_waiting` / `acquire_worker_lease` 的条件
//! `UPDATE` 保证只有一个调用拿到租约，失败方不改动任何状态。

use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::json;
use xxt_core::contract::v2::manifest::{Effect, Scope};
use xxt_core::contract::v2::write::{WriteResult, WriteStatus};
use xxt_core::contract::v2::{JobStatus, NextStep, PauseKind};

use crate::kernel::command::{BoxFuture, Command, CommandMeta, TypedCommand};
use crate::kernel::dispatcher::Context;
use crate::kernel::error::{ErrorCode, KernelError};
use crate::kernel::registry::Registry;
use crate::kernel::runs::{RunError, Runs, WORKER_LEASE_SECS};
use crate::kernel::store::{
    Run, RunKind as StoreRunKind, RunState as StoreRunState, WaitingReason, WriteIntentState,
};
use crate::packs::answer::resume_submit_run_for_profile;
use crate::packs::library::run_materialize;
use crate::packs::study::state::random_token_hex;
use crate::packs::study::{resume_study_run, run_study_with, StudyOptions};

/// `xxt run resume <run>` 的参数。
#[derive(Debug, Clone, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct RunResumeArgs {
    pub run: String,
}

pub fn command() -> Box<dyn Command> {
    Box::new(TypedCommand::new(
        CommandMeta {
            id: "run.resume",
            cli: &["run", "resume"],
            summary: "恢复可推进的 run（waiting / failed(WriteUnknown) / 过期租约接管），返回 xxt.job-status/v1",
            scope: Scope::Act,
            requires_profile: true,
            effect: Effect::Write,
            idempotent: false,
            durable: true,
            pauses: &[
                PauseKind::Answer,
                PauseKind::Captcha,
                PauseKind::Rate,
                PauseKind::Window,
                PauseKind::Manual,
                PauseKind::Auth,
            ],
        },
        resume_handler,
    ))
}

fn resume_handler<'a>(
    ctx: &'a mut Context,
    _registry: &'a Registry,
    args: RunResumeArgs,
) -> BoxFuture<'a, Result<JobStatus, KernelError>> {
    Box::pin(async move {
        if args.run.trim().is_empty() {
            return Err(KernelError::invalid_args("run 不能为空"));
        }
        let profile_id = ctx
            .profile_id()
            .ok_or_else(|| KernelError::profile_required("run.resume"))?;
        resume_run(ctx, profile_id, &args.run).await
    })
}

/// `run.resume` 的实现（供命令与测试直接调用）。
pub async fn resume_run(
    ctx: &mut Context,
    profile_id: i64,
    run_id: &str,
) -> Result<JobStatus, KernelError> {
    let run = Runs::new(&mut ctx.store, &ctx.config.notify)
        .get_for_profile(profile_id, run_id)
        .map_err(KernelError::from)?;
    let now = ctx.now();
    match run.state {
        StoreRunState::Waiting => match run.waiting_reason {
            Some(WaitingReason::Answer) => {
                if waiting_answer_unknown_reconcilable(ctx, profile_id, &run)? {
                    return resume_study_run(ctx, profile_id, run_id).await;
                }
                Err(answer_required(run_id))
            }
            Some(
                WaitingReason::Window
                | WaitingReason::Rate
                | WaitingReason::Manual
                | WaitingReason::Auth,
            )
            | Some(WaitingReason::Captcha) => resume_waiting(ctx, profile_id, &run, now).await,
            None => Err(KernelError::new(
                ErrorCode::Conflict,
                format!("run {run_id} 处于 waiting 但缺少 waiting_reason"),
            )
            .with_details(json!({ "run_id": run_id, "state": "waiting" }))),
        },
        StoreRunState::Running => resume_running(ctx, profile_id, &run, now).await,
        StoreRunState::Failed => reconcile_failed(ctx, profile_id, &run).await,
        StoreRunState::Done | StoreRunState::Dead | StoreRunState::Cancelled => {
            Err(not_recoverable(&run))
        }
    }
}

async fn resume_waiting(
    ctx: &mut Context,
    profile_id: i64,
    run: &Run,
    now: i64,
) -> Result<JobStatus, KernelError> {
    if run.waiting_reason == Some(WaitingReason::Captcha) {
        ensure_bound_challenge_cleared(ctx, profile_id, &run.id, now)?;
    }
    if let Some(not_before) = run.not_before {
        if not_before > now {
            return Err(KernelError::from(RunError::NotDue {
                run_id: run.id.clone(),
                not_before,
                now,
            }));
        }
    }
    if run.kind == StoreRunKind::Submit {
        // submit 的续跑是只读回查：不抢占租约，状态迁移由 answer pack 的条件 UPDATE 裁决，
        // 失败时保持原等待状态不变。
        resume_submit_run_for_profile(ctx, profile_id, &run.id).await?;
        return fresh_status(ctx, profile_id, &run.id);
    }
    // 抢占等待 run 的租约：条件 UPDATE 保证并发 resume 只有一个成功；未到期 / 被占都返回 409。
    let owner = format!("resume:{}", random_token_hex());
    Runs::new(&mut ctx.store, &ctx.config.notify)
        .resume_waiting(&run.id, &owner, WORKER_LEASE_SECS, now)
        .map_err(|err| map_lease_error(err, now))?;
    dispatch_owned(ctx, profile_id, run.kind, &run.id, &owner).await
}

async fn resume_running(
    ctx: &mut Context,
    profile_id: i64,
    run: &Run,
    now: i64,
) -> Result<JobStatus, KernelError> {
    // 有效租约由 acquire_worker_lease 拒绝（409 RunBusy）；空或过期租约被原子接管。
    let owner = format!("resume:{}", random_token_hex());
    Runs::new(&mut ctx.store, &ctx.config.notify)
        .acquire_worker_lease(&run.id, &owner, now)
        .map_err(|err| map_lease_error(err, now))?;
    dispatch_owned(ctx, profile_id, run.kind, &run.id, &owner).await
}

/// 已持有租约后按 kind 调度；执行器报错且租约仍由本次调用持有时释放，便于立刻重试，
/// 不覆盖执行器已写入的终态 / 等待状态。
async fn dispatch_owned(
    ctx: &mut Context,
    profile_id: i64,
    kind: StoreRunKind,
    run_id: &str,
    owner: &str,
) -> Result<JobStatus, KernelError> {
    let result = dispatch_active(ctx, profile_id, kind, run_id, owner).await;
    if result.is_err() {
        let now = ctx.now();
        let _ = Runs::new(&mut ctx.store, &ctx.config.notify).release_lease(run_id, owner, now);
    }
    result
}

pub(crate) async fn dispatch_active(
    ctx: &mut Context,
    profile_id: i64,
    kind: StoreRunKind,
    run_id: &str,
    owner: &str,
) -> Result<JobStatus, KernelError> {
    match kind {
        StoreRunKind::Study => {
            let options = StudyOptions::from_config(&ctx.config.study.video);
            run_study_with(ctx, profile_id, run_id, owner, &options).await
        }
        StoreRunKind::Materialize => run_materialize(ctx, profile_id, run_id, owner).await,
        StoreRunKind::Submit => {
            // submit 没有重放写的执行器：复用 answer pack 的只读回查。
            resume_submit_run_for_profile(ctx, profile_id, run_id).await?;
            fresh_status(ctx, profile_id, run_id)
        }
    }
}

async fn reconcile_failed(
    ctx: &mut Context,
    profile_id: i64,
    run: &Run,
) -> Result<JobStatus, KernelError> {
    if !is_write_unknown(ctx, profile_id, run)? {
        return Err(not_recoverable(run));
    }
    match run.kind {
        StoreRunKind::Study => resume_study_run(ctx, profile_id, &run.id).await,
        StoreRunKind::Submit => {
            resume_submit_run_for_profile(ctx, profile_id, &run.id).await?;
            fresh_status(ctx, profile_id, &run.id)
        }
        StoreRunKind::Materialize => Err(not_recoverable(run)),
    }
}

/// `failed(WriteUnknown)` 的唯一判据：结果明确为 `status=unknown`，或该 run 有 `unknown` 写意图。
fn is_write_unknown(ctx: &Context, profile_id: i64, run: &Run) -> Result<bool, KernelError> {
    if let Some(raw) = run.result.as_deref() {
        if let Ok(result) = serde_json::from_str::<WriteResult>(raw) {
            if result.status == WriteStatus::Unknown {
                return Ok(true);
            }
        }
    }
    let intents = ctx
        .store
        .write_intents_for_run(profile_id, &run.id)
        .map_err(KernelError::from)?;
    Ok(intents
        .iter()
        .any(|intent| intent.state == WriteIntentState::Unknown))
}

/// 旧版本可能遗留 `waiting(answer)` + `unknown` 写意图：允许 resume/worker 走 study 的只读对账；
/// 其他 waiting(answer) 仍拒绝 run.resume，必须由 study.answer 提交。
pub(crate) fn waiting_answer_unknown_reconcilable(
    ctx: &Context,
    profile_id: i64,
    run: &Run,
) -> Result<bool, KernelError> {
    if run.kind != StoreRunKind::Study || run.waiting_reason != Some(WaitingReason::Answer) {
        return Ok(false);
    }
    is_write_unknown(ctx, profile_id, run)
}

/// 绑定 challenge 必须已消费或过期；否则保持等待并返回 409。
pub(crate) fn ensure_bound_challenge_cleared(
    ctx: &mut Context,
    profile_id: i64,
    run_id: &str,
    now: i64,
) -> Result<(), KernelError> {
    let Some(challenge) = ctx
        .store
        .open_challenge_for_run(profile_id, run_id, now)
        .map_err(KernelError::from)?
    else {
        // 无开放绑定 challenge（未登记、已消费/失败/过期或已到期）：可按 not_before 推进。
        return Ok(());
    };
    Err(KernelError::new(
        ErrorCode::Conflict,
        format!(
            "run {run_id} 等待验证码挑战 {}（{}），尚未消费或过期",
            challenge.id,
            challenge.state.as_str()
        ),
    )
    .with_next(NextStep::Command {
        command: vec![
            "captcha".to_string(),
            "pending".to_string(),
            "--run".to_string(),
            run_id.to_string(),
        ],
    })
    .with_details(json!({
        "run_id": run_id,
        "state": "waiting",
        "waiting_reason": "captcha",
        "challenge_id": challenge.id,
        "challenge_state": challenge.state.as_str(),
        "expires_at": challenge.expires_at,
    })))
}

pub(crate) fn fresh_status(
    ctx: &mut Context,
    profile_id: i64,
    run_id: &str,
) -> Result<JobStatus, KernelError> {
    Runs::new(&mut ctx.store, &ctx.config.notify)
        .job_status(profile_id, run_id)
        .map_err(KernelError::from)
}

pub(crate) fn answer_required(run_id: &str) -> KernelError {
    KernelError::new(
        ErrorCode::Conflict,
        format!("run {run_id} 正在等待外部答案；请用 study answer 提交，run resume 不代替答题"),
    )
    .with_next(NextStep::Command {
        command: vec![
            "study".to_string(),
            "answer".to_string(),
            run_id.to_string(),
        ],
    })
    .with_details(json!({
        "run_id": run_id,
        "state": "waiting",
        "waiting_reason": "answer",
    }))
}

fn not_recoverable(run: &Run) -> KernelError {
    let state = contract_state(run.state);
    let message = match run.state {
        StoreRunState::Failed => format!(
            "run {} 处于 failed 但不是 WriteUnknown；只有 failed(WriteUnknown) 可只读回查",
            run.id
        ),
        other => format!(
            "run {} 当前状态 {} 不可恢复（仅 waiting / failed(WriteUnknown) / 过期租约的 running 可 resume）",
            run.id,
            other.as_str()
        ),
    };
    KernelError::new(ErrorCode::Conflict, message)
        .with_details(json!({
            "run_id": run.id,
            "state": state.as_str(),
            "waiting_reason": run.waiting_reason.map(|reason| reason.as_str()),
        }))
        .with_next(NextStep::Fix {
            hint: "用 run status 查看当前状态；done / dead / cancelled 与已定案的 failed 不再推进"
                .to_string(),
        })
}

fn contract_state(state: StoreRunState) -> xxt_core::contract::v2::RunState {
    use xxt_core::contract::v2::RunState as ContractRunState;
    match state {
        StoreRunState::Running => ContractRunState::Running,
        StoreRunState::Waiting => ContractRunState::Waiting,
        StoreRunState::Done => ContractRunState::Done,
        StoreRunState::Failed => ContractRunState::Failed,
        StoreRunState::Dead => ContractRunState::Dead,
        StoreRunState::Cancelled => ContractRunState::Cancelled,
    }
}

/// 租约 / 到期错误的统一映射：`LeaseHeld` → 409 `RunBusy` + `Retry`；`NotDue` 保持
/// `Conflict` + `Retry`（`RunError` 的既有映射已带）；其他错误原样转 `KernelError`。
pub(crate) fn map_lease_error(err: RunError, now: i64) -> KernelError {
    match err {
        RunError::LeaseHeld {
            run_id,
            lease_until,
        } => {
            let wait = lease_until.map(|until| until - now).unwrap_or(1).max(1);
            let after_s = u32::try_from(wait).unwrap_or(u32::MAX);
            KernelError::new(
                ErrorCode::RunBusy,
                format!("run {run_id} 正被其他调用持有有效租约"),
            )
            .with_next(NextStep::Retry { after_s })
            .with_details(json!({
                "run_id": run_id,
                "lease_until": lease_until,
                "now": now,
            }))
        }
        other => KernelError::from(other),
    }
}
