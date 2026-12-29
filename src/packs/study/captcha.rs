//! 媒体 403/9010 的自动过验证闭环：复用 `Challenges` 原子租约、`SolverChain::solve`
//! 与 `Platform::verify_challenge`，答案只在内存流转，不写 DB/checkpoint/事件/日志。
//!
//! 只在显式配置有可自动作答的 solver 策略（首个策略不是 `agent`）时尝试；默认
//! `solver.chain = ["agent"]` 保持原 waiting(captcha) 交接行为。

use std::sync::Arc;

use xxt_core::contract::v2::{ChallengeState, JobStatus};

use crate::chaoxing::{LOGIN_GATE_PROFILE_ID, Platform, VerifyDecision, VerifyRequest};
use crate::kernel::cas::Cas;
use crate::kernel::challenge::{Challenge, ChallengeError, Challenges};
use crate::kernel::dispatcher::Context;
use crate::kernel::error::KernelError;
use crate::kernel::runs::{RunError, Runs, WORKER_LEASE_SECS};
use crate::kernel::secrets::Secrets;
use crate::kernel::solver::SolveOutcome;

use super::worker::{LeaseHeartbeat, StudyOptions, await_with_lease, job_status, map_run_error};
use crate::packs::shared::tx;

/// 自动作答写入 challenge `solver`/租约归属的稳定标签。
pub(crate) const AUTO_SOLVER: &str = "study.auto";
/// 单个 challenge 的自动错答上限（总 attempts）。
pub(crate) const AUTO_MAX_ATTEMPTS: i64 = 3;

/// 自动过验证的结论。
pub(crate) enum AutoSolveOutcome {
    /// 平台校验通过且 challenge 已 consumed；run 仍以本次 owner 持有租约，外层应重新观测媒体。
    Solved,
    /// 已释放 challenge 租约并静默回到 waiting(captcha)，交给外部 Agent/人工。
    Waiting(JobStatus),
    /// 错答耗尽，challenge 已 failed；run 仍由本次 owner 持租约，由外层失败关闭。
    Exhausted,
}

/// 当前 solver 链是否可能在 `agent` 之前给出答案；默认 `["agent"]` 直接走原交接。
pub(crate) fn solver_can_auto_solve(ctx: &Context) -> Result<bool, KernelError> {
    let services = crate::services::require_services(ctx)?;
    let names = services.solvers.strategy_names();
    Ok(names.first().is_some_and(|name| name != "agent"))
}

fn reject_wait_secs(options: &StudyOptions) -> u32 {
    let unit = options.random.unit();
    let unit = if unit.is_finite() {
        unit.clamp(0.0, 0.999_999_999_999_999_9)
    } else {
        0.0
    };
    (1.0 + unit * 3.0).floor() as u32
}

fn restore_waiting(
    ctx: &mut Context,
    profile_id: i64,
    run_id: &str,
    owner: &str,
) -> Result<JobStatus, KernelError> {
    let now = ctx.now();
    tx::wait_captcha_quiet(&mut ctx.store, run_id, owner, now)?;
    job_status(ctx, profile_id, run_id)
}

fn release_claim(ctx: &mut Context, secrets: &Secrets, challenge_id: &str) {
    let now = ctx.now();
    let mut challenges = Challenges::new(&mut ctx.store, secrets);
    if let Err(err) = challenges.release_lease(challenge_id, AUTO_SOLVER, now) {
        // 不记录答案或上下文；仅释放失败时告知将等租约过期。
        tracing::warn!(
            challenge_id = %challenge_id,
            error = %err,
            "自动验证未完成，释放 challenge 租约失败，将等待租约过期"
        );
    }
}

/// 对当前 run 绑定的开放 challenge 自动作答；调用前 run 为 waiting(captcha)。
pub(crate) async fn auto_solve_bound(
    ctx: &mut Context,
    profile_id: i64,
    run_id: &str,
    owner: &str,
    options: &StudyOptions,
) -> Result<AutoSolveOutcome, KernelError> {
    let services = crate::services::require_services(ctx)?;
    let secrets = Arc::clone(&services.secrets);
    let solvers = Arc::clone(&services.solvers);
    let platform: Arc<Platform> = Arc::clone(&services.platform);
    let cas = Cas::new(ctx.temp.clone());

    let now = ctx.now();
    let has_open = {
        let mut challenges = Challenges::new(&mut ctx.store, &secrets);
        challenges.reap(now)?;
        !challenges
            .list_open(Some(profile_id), Some(run_id), now)?
            .is_empty()
    };
    if !has_open {
        return Ok(AutoSolveOutcome::Waiting(job_status(
            ctx, profile_id, run_id,
        )?));
    }

    let mut runs = Runs::new(&mut ctx.store, &ctx.config.notify);
    match runs.resume_waiting(run_id, owner, WORKER_LEASE_SECS, now) {
        Ok(_) => {}
        Err(RunError::LeaseHeld { .. }) | Err(RunError::NotDue { .. }) => {
            return Ok(AutoSolveOutcome::Waiting(job_status(
                ctx, profile_id, run_id,
            )?));
        }
        Err(err) => return Err(map_run_error(err)),
    }
    let lease = LeaseHeartbeat::new(ctx, run_id, owner)?;

    loop {
        let now = ctx.now();
        let challenge = {
            let mut challenges = Challenges::new(&mut ctx.store, &secrets);
            challenges.reap(now)?;
            challenges
                .list_open(Some(profile_id), Some(run_id), now)?
                .into_iter()
                .next()
        };
        let Some(challenge) = challenge else {
            return Ok(AutoSolveOutcome::Waiting(restore_waiting(
                ctx, profile_id, run_id, owner,
            )?));
        };
        let (claimed, context) = {
            let mut challenges = Challenges::new(&mut ctx.store, &secrets);
            let claimed = match challenges.claim(&challenge.id, AUTO_SOLVER, now) {
                Ok(claimed) => claimed,
                Err(ChallengeError::Unavailable { .. }) | Err(ChallengeError::NotFound { .. }) => {
                    return Ok(AutoSolveOutcome::Waiting(restore_waiting(
                        ctx, profile_id, run_id, owner,
                    )?));
                }
                Err(err) => return Err(err.into()),
            };
            let context = match challenges.open_context(&challenge.id, AUTO_SOLVER, now) {
                Ok(context) => context,
                Err(_) => {
                    let _ = challenges.release_lease(&challenge.id, AUTO_SOLVER, now);
                    return Ok(AutoSolveOutcome::Waiting(restore_waiting(
                        ctx, profile_id, run_id, owner,
                    )?));
                }
            };
            (claimed, context)
        };

        lease.heartbeat()?;
        let outcome = await_with_lease(&lease, solvers.solve(&claimed, &cas)).await?;
        // solver 返回后先确认租约仍有效；被接管立即中止，不 verify/complete/reject。
        lease.heartbeat()?;
        match outcome {
            SolveOutcome::Agent { .. } => {
                release_claim(ctx, &secrets, &challenge.id);
                return Ok(AutoSolveOutcome::Waiting(restore_waiting(
                    ctx, profile_id, run_id, owner,
                )?));
            }
            SolveOutcome::Answered { answer, .. } => {
                let request = VerifyRequest {
                    profile_id: claimed.profile_id.unwrap_or(LOGIN_GATE_PROFILE_ID),
                    purpose: claimed.purpose,
                    kind: claimed.kind.clone(),
                    scope: claimed.scope.clone(),
                    payload: claimed.payload.clone(),
                    answer: answer.answer.clone(),
                    context,
                };
                let decision = match await_with_lease(
                    &lease,
                    platform.verify_challenge(&mut ctx.store, request),
                )
                .await
                {
                    Ok(result) => result,
                    Err(lease_err) => return Err(lease_err),
                };
                match decision {
                    Ok(VerifyDecision::Accepted) => {
                        lease.heartbeat()?;
                        let now = ctx.now();
                        let mut challenges = Challenges::new(&mut ctx.store, &secrets);
                        match challenges.complete(&challenge.id, AUTO_SOLVER, now) {
                            Ok(_) => return Ok(AutoSolveOutcome::Solved),
                            Err(err) => {
                                let _ = challenges.release_lease(&challenge.id, AUTO_SOLVER, now);
                                return Err(err.into());
                            }
                        }
                    }
                    Ok(VerifyDecision::Rejected) => {
                        lease.heartbeat()?;
                        let now = ctx.now();
                        let updated = {
                            let mut challenges = Challenges::new(&mut ctx.store, &secrets);
                            match challenges.reject(
                                &challenge.id,
                                AUTO_SOLVER,
                                now,
                                AUTO_MAX_ATTEMPTS,
                            ) {
                                Ok(updated) => updated,
                                Err(err) => return Err(err.into()),
                            }
                        };
                        match updated.state {
                            ChallengeState::Failed => return Ok(AutoSolveOutcome::Exhausted),
                            ChallengeState::Pending => {
                                let sleep_secs = reject_wait_secs(options).clamp(1, 3);
                                await_with_lease(&lease, options.sleeper.sleep(sleep_secs)).await?;
                                lease.heartbeat()?;
                                continue;
                            }
                            _ => {
                                return Ok(AutoSolveOutcome::Waiting(restore_waiting(
                                    ctx, profile_id, run_id, owner,
                                )?));
                            }
                        }
                    }
                    Err(_) => {
                        release_claim(ctx, &secrets, &challenge.id);
                        return Ok(AutoSolveOutcome::Waiting(restore_waiting(
                            ctx, profile_id, run_id, owner,
                        )?));
                    }
                }
            }
        }
    }
}

/// 测试与内部诊断用：bound challenge 安全视图（不含 context/答案）。
#[allow(dead_code)]
pub(crate) fn bound_open_challenges(
    ctx: &mut Context,
    profile_id: i64,
    run_id: &str,
) -> Result<Vec<Challenge>, KernelError> {
    let services = crate::services::require_services(ctx)?;
    let secrets = Arc::clone(&services.secrets);
    let now = ctx.now();
    let mut challenges = Challenges::new(&mut ctx.store, &secrets);
    challenges.reap(now)?;
    Ok(challenges.list_open(Some(profile_id), Some(run_id), now)?)
}
