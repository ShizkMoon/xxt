//! 只读命令的共享验证码处理：无 run 挑战、CAS 回退与重放决策。

use rusqlite::Transaction;
use serde_json::json;
use xxt_core::contract::v2::{
    ChallengeAsset, ChallengePayload, ChallengePurpose, ChallengeResponse, ChallengeState,
    ErrorCode, NextStep, ReadOutput,
};

use crate::chaoxing::{LOGIN_GATE_PROFILE_ID, VerifyDecision, VerifyRequest};
use crate::kernel::cas::{Blob, Cas};
use crate::kernel::challenge::{
    self, ANTISPIDER_KIND, ANTISPIDER_TTL_SECS, ANTISPIDER_VERIFIER_CONTEXT, Challenge,
    ChallengeError, Challenges, DEFAULT_MAX_ATTEMPTS, NewChallenge,
};
use crate::kernel::dispatcher::Context;
use crate::kernel::error::KernelError;
use crate::kernel::secrets::Secrets;
use crate::kernel::solver::{SolveOutcome, SolverChain};
use crate::kernel::store::Store;

const READ_AUTO_SOLVER: &str = "read.auto";

enum EnsuredReadChallenge {
    Ready(Challenge),
    Busy(Challenge),
}

enum AutoSolveOutcome {
    Solved,
    Challenge(Box<Challenge>),
    Unavailable,
}

pub(crate) enum ReadFinish<T> {
    Output(ReadOutput<T>),
    Retry,
}

pub(crate) async fn finish_read<T>(
    ctx: &mut Context,
    command_id: &str,
    result: Result<T, KernelError>,
    retry_allowed: bool,
) -> Result<ReadFinish<T>, KernelError> {
    let err = match result {
        Ok(data) => return Ok(ReadFinish::Output(ReadOutput::Data(data))),
        Err(err) => err,
    };
    if !is_antispider_captcha(&err) {
        return Err(err);
    }

    let ensured = match ensure_read_challenge(ctx, command_id).await {
        Ok(ensured) => ensured,
        Err(failure) => {
            tracing::warn!(
                command = command_id,
                error = %failure,
                "读命令未能创建验证码 challenge，回退原始 Captcha 错误"
            );
            return Err(err);
        }
    };
    let auto_solve = retry_allowed
        && crate::services::require_services(ctx)
            .is_ok_and(|services| solver_can_auto_solve(&services.solvers));

    let challenge = match ensured {
        EnsuredReadChallenge::Ready(challenge) => challenge,
        EnsuredReadChallenge::Busy(challenge) => {
            if auto_solve {
                return Ok(challenge_finish(&challenge));
            }
            tracing::warn!(
                command = command_id,
                challenge_id = %challenge.id,
                "读命令的验证码 challenge 正在作答，回退原始 Captcha 错误"
            );
            return Err(err);
        }
    };
    if !auto_solve {
        return Ok(challenge_finish(&challenge));
    }

    match auto_solve_read_challenge(ctx, &challenge).await {
        AutoSolveOutcome::Solved => Ok(ReadFinish::Retry),
        AutoSolveOutcome::Challenge(challenge) => Ok(challenge_finish(&challenge)),
        AutoSolveOutcome::Unavailable => Err(err),
    }
}

fn challenge_finish<T>(challenge: &Challenge) -> ReadFinish<T> {
    ReadFinish::Output(ReadOutput::Challenge(challenge_response(challenge)))
}

fn warn_read(challenge_id: &str, error: &dyn std::fmt::Display, message: &str) {
    tracing::warn!(challenge_id = challenge_id, error = %error, "{message}");
}

fn solver_can_auto_solve(solvers: &SolverChain) -> bool {
    solvers
        .strategy_names()
        .first()
        .is_some_and(|name| name != "agent")
}

async fn auto_solve_read_challenge(ctx: &mut Context, challenge: &Challenge) -> AutoSolveOutcome {
    let services = match crate::services::require_services(ctx) {
        Ok(services) => services,
        Err(_) => return AutoSolveOutcome::Unavailable,
    };
    let now = ctx.now();
    let claimed = {
        let mut challenges = Challenges::new(&mut ctx.store, &services.secrets);
        match challenges.claim(&challenge.id, READ_AUTO_SOLVER, now) {
            Ok(claimed) => claimed,
            Err(ChallengeError::Unavailable { state, .. })
                if state == ChallengeState::Solving.as_str() =>
            {
                return AutoSolveOutcome::Challenge(Box::new(challenge.clone()));
            }
            Err(err) => {
                warn_read(&challenge.id, &err, "读命令自动求解未能认领 challenge");
                return AutoSolveOutcome::Unavailable;
            }
        }
    };

    let cas = Cas::new(ctx.temp.clone());
    let outcome = services.solvers.solve(&claimed, &cas).await;
    match outcome {
        SolveOutcome::Agent { failures } => {
            tracing::debug!(
                challenge_id = %claimed.id,
                failed_strategies = failures.len(),
                "读命令自动求解未得到答案，回退人工验证码 challenge"
            );
            release_read_lease(ctx, &services.secrets, &claimed.id)
        }
        SolveOutcome::Answered {
            strategy, answer, ..
        } => {
            tracing::debug!(
                challenge_id = %claimed.id,
                strategy = %strategy,
                "读命令自动求解得到答案，提交平台校验"
            );
            let now = ctx.now();
            let context = {
                let challenges = Challenges::new(&mut ctx.store, &services.secrets);
                challenges.open_context(&claimed.id, READ_AUTO_SOLVER, now)
            };
            let context = match context {
                Ok(context) => context,
                Err(err) => {
                    warn_read(&claimed.id, &err, "读命令自动求解打开 challenge 上下文失败");
                    return release_read_lease(ctx, &services.secrets, &claimed.id);
                }
            };
            let request = VerifyRequest {
                profile_id: claimed.profile_id.unwrap_or(LOGIN_GATE_PROFILE_ID),
                purpose: claimed.purpose,
                kind: claimed.kind.clone(),
                scope: claimed.scope.clone(),
                payload: claimed.payload.clone(),
                answer: answer.answer,
                context,
            };
            let decision = services
                .platform
                .verify_challenge(&mut ctx.store, request)
                .await;
            let now = ctx.now();
            let mut challenges = Challenges::new(&mut ctx.store, &services.secrets);
            match decision {
                Ok(VerifyDecision::Accepted) => {
                    match challenges.complete(&claimed.id, READ_AUTO_SOLVER, now) {
                        Ok(_) => AutoSolveOutcome::Solved,
                        Err(err) => {
                            warn_read(&claimed.id, &err, "读命令自动求解消费 challenge 失败");
                            AutoSolveOutcome::Unavailable
                        }
                    }
                }
                Ok(VerifyDecision::Rejected) => match challenges.reject(
                    &claimed.id,
                    READ_AUTO_SOLVER,
                    now,
                    DEFAULT_MAX_ATTEMPTS,
                ) {
                    Ok(updated) => AutoSolveOutcome::Challenge(Box::new(updated)),
                    Err(err) => {
                        warn_read(&claimed.id, &err, "读命令自动求解记录错答失败");
                        AutoSolveOutcome::Unavailable
                    }
                },
                Err(err) => {
                    warn_read(
                        &claimed.id,
                        &err,
                        "读命令自动求解平台校验失败，释放租约回退人工验证码",
                    );
                    match challenges.release_lease(&claimed.id, READ_AUTO_SOLVER, now) {
                        Ok(updated) => AutoSolveOutcome::Challenge(Box::new(updated)),
                        Err(release_err) => {
                            warn_read(
                                &claimed.id,
                                &release_err,
                                "读命令自动求解释放 challenge 租约失败",
                            );
                            AutoSolveOutcome::Unavailable
                        }
                    }
                }
            }
        }
    }
}

fn release_read_lease(
    ctx: &mut Context,
    secrets: &Secrets,
    challenge_id: &str,
) -> AutoSolveOutcome {
    let now = ctx.now();
    let mut challenges = Challenges::new(&mut ctx.store, secrets);
    match challenges.release_lease(challenge_id, READ_AUTO_SOLVER, now) {
        Ok(updated) => AutoSolveOutcome::Challenge(Box::new(updated)),
        Err(err) => {
            warn_read(challenge_id, &err, "读命令自动求解释放 challenge 租约失败");
            AutoSolveOutcome::Unavailable
        }
    }
}

fn is_antispider_captcha(err: &KernelError) -> bool {
    err.code() == ErrorCode::Captcha
        && err
            .details()
            .and_then(|details| details.get("endpoint"))
            .and_then(|endpoint| endpoint.as_str())
            .is_some_and(|endpoint| !endpoint.trim().is_empty())
}

fn scope_for(command_id: &str) -> String {
    format!("read.antispider:{command_id}")
}

async fn ensure_read_challenge(
    ctx: &mut Context,
    command_id: &str,
) -> Result<EnsuredReadChallenge, KernelError> {
    let profile_id = ctx
        .profile_id()
        .ok_or_else(|| KernelError::profile_required(command_id))?;
    let services = crate::services::require_services(ctx)?;
    let started = ctx.now();
    let scope = scope_for(command_id);

    {
        let mut challenges = Challenges::new(&mut ctx.store, &services.secrets);
        challenges.reap(started)?;
    }

    if let Some(existing) = challenge::open_challenge_for_scope(
        &ctx.store,
        profile_id,
        ChallengePurpose::Platform,
        &scope,
        started,
    )? {
        return Ok(if existing.state == ChallengeState::Pending {
            EnsuredReadChallenge::Ready(existing)
        } else {
            EnsuredReadChallenge::Busy(existing)
        });
    }

    let name = format!("antispider-{}.png", crate::kernel::random_hex(8));
    ctx.temp.staging_scope_dir(profile_id).map_err(temp_error)?;
    let path = ctx
        .temp
        .staging_path(profile_id, &name)
        .map_err(temp_error)?;
    let bytes = services
        .platform
        .antispider_captcha_image(&mut ctx.store, profile_id, &path)
        .await?;
    let cas = Cas::new(ctx.temp.clone());
    let outcome = cas.put_bytes(Some(profile_id), &bytes, None)?;
    let asset = captcha_asset_from_blob(outcome.blob)?;

    let now = ctx.now();
    let tx = ctx.store.begin_immediate()?;
    let outcome = ensure_runless_platform_challenge_in_tx(
        &tx,
        &ctx.store,
        &services.secrets,
        ReadChallengeSpec {
            profile_id,
            command_id,
            scope: &scope,
            asset,
            now,
        },
    );
    let created = match outcome {
        Ok(created) => created,
        Err(ChallengeError::Unavailable { id, state })
            if state == ChallengeState::Solving.as_str() =>
        {
            drop(tx);
            let challenges = Challenges::new(&mut ctx.store, &services.secrets);
            return match challenges.get(&id)? {
                Some(existing) => Ok(EnsuredReadChallenge::Busy(existing)),
                None => Err(ChallengeError::Unavailable { id, state }.into()),
            };
        }
        Err(err) => {
            drop(tx);
            return Err(err.into());
        }
    };
    tx.commit().map_err(db_err)?;
    Ok(EnsuredReadChallenge::Ready(created))
}

pub(crate) struct ReadChallengeSpec<'a> {
    pub(crate) profile_id: i64,
    pub(crate) command_id: &'a str,
    pub(crate) scope: &'a str,
    pub(crate) asset: ChallengeAsset,
    pub(crate) now: i64,
}

pub(crate) fn ensure_runless_platform_challenge_in_tx(
    tx: &Transaction<'_>,
    store: &Store,
    secrets: &Secrets,
    spec: ReadChallengeSpec<'_>,
) -> Result<Challenge, ChallengeError> {
    if let Some(existing) = challenge::open_challenge_for_scope_in_tx(
        store,
        tx,
        spec.profile_id,
        ChallengePurpose::Platform,
        spec.scope,
        spec.now,
    )? {
        return reusable_challenge(existing);
    }
    challenge::create_challenge_in_tx(
        tx,
        store,
        secrets,
        NewChallenge {
            profile_id: Some(spec.profile_id),
            run_id: None,
            purpose: ChallengePurpose::Platform,
            kind: ANTISPIDER_KIND.to_string(),
            scope: spec.scope.to_string(),
            payload: ChallengePayload {
                prompt: Some(format!(
                    "平台触发安全校验：请识别图片中的验证码并执行 captcha answer；完成后重跑原读命令：{}",
                    spec.command_id
                )),
                context: None,
                assets: vec![spec.asset],
            },
            context: Some(ANTISPIDER_VERIFIER_CONTEXT.to_vec()),
            expires_at: spec.now.saturating_add(ANTISPIDER_TTL_SECS),
        },
        spec.now,
    )
}

fn reusable_challenge(existing: Challenge) -> Result<Challenge, ChallengeError> {
    if existing.state == ChallengeState::Pending {
        return Ok(existing);
    }
    Err(ChallengeError::Unavailable {
        id: existing.id,
        state: existing.state.as_str().to_string(),
    })
}

fn captcha_asset_from_blob(blob: Blob) -> Result<ChallengeAsset, KernelError> {
    if blob.mime != "image/png" {
        return Err(KernelError::new(
            ErrorCode::Captcha,
            format!("平台安全校验图片类型异常：{}", blob.mime),
        )
        .with_details(json!({
            "antispider": "captcha_image",
            "mime": blob.mime,
        })));
    }
    Ok(ChallengeAsset {
        sha256: blob.sha256,
        mime: blob.mime,
        bytes: blob.bytes,
        role: Some("image".to_string()),
    })
}

fn challenge_response(challenge: &Challenge) -> ChallengeResponse {
    let command = ["captcha", "answer", &challenge.id, "--input", "answer.json"]
        .map(str::to_string)
        .to_vec();
    challenge.to_response(NextStep::Command { command })
}

fn temp_error(err: crate::kernel::temp::TempError) -> KernelError {
    use crate::kernel::temp::TempError;
    match err {
        TempError::InvalidArgument(message) => KernelError::new(ErrorCode::InvalidArgs, message),
        TempError::UnsafeComponent(_) => KernelError::internal("临时文件名校验失败"),
        TempError::Io { .. } => KernelError::internal("临时目录操作失败"),
    }
}

fn db_err(err: rusqlite::Error) -> KernelError {
    KernelError::internal(format!("提交验证码 challenge 事务失败：{err}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::path::PathBuf;
    fn blob_with_mime(mime: &str) -> Blob {
        Blob {
            sha256: "a".repeat(64),
            bytes: 8,
            mime: mime.to_string(),
            ext: "bin".to_string(),
            path: PathBuf::from("blob.bin"),
        }
    }
    #[test]
    fn is_antispider_captcha_requires_captcha_code_and_nonblank_endpoint() {
        for details in [
            Some(json!({ "endpoint": "endpoint:course.list" })),
            Some(json!({ "endpoint": " x " })),
        ] {
            let err = KernelError::new(ErrorCode::Captcha, "校验").with_details(details.unwrap());
            assert!(is_antispider_captcha(&err));
        }
        let non_captcha = KernelError::new(ErrorCode::Internal, "非验证码")
            .with_details(json!({ "endpoint": "endpoint:course.list" }));
        assert!(!is_antispider_captcha(&non_captcha));
        assert!(!is_antispider_captcha(&KernelError::new(
            ErrorCode::Captcha,
            "无 details"
        )));
        for details in [
            json!({}),
            json!({ "endpoint": "" }),
            json!({ "endpoint": "   \t" }),
            json!({ "endpoint": 42 }),
        ] {
            assert!(!is_antispider_captcha(
                &KernelError::new(ErrorCode::Captcha, "非法 endpoint").with_details(details)
            ));
        }
    }
    #[test]
    fn captcha_asset_rejects_non_png_mime() {
        let error = captcha_asset_from_blob(blob_with_mime("image/jpeg")).unwrap_err();
        assert_eq!(error.code(), ErrorCode::Captcha);
        assert_eq!(
            error.details(),
            Some(&json!({ "antispider": "captcha_image", "mime": "image/jpeg" }))
        );
        assert!(
            error
                .message()
                .contains("平台安全校验图片类型异常：image/jpeg")
        );
        let asset = captcha_asset_from_blob(blob_with_mime("image/png")).unwrap();
        assert_eq!(
            (
                asset.sha256.as_str(),
                asset.mime.as_str(),
                asset.bytes,
                asset.role.as_deref()
            ),
            ("a".repeat(64).as_str(), "image/png", 8, Some("image"))
        );
    }
}
