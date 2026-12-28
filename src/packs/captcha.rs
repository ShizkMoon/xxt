//! captcha pack：列出待解 challenge、提交一次性答案（设计 §6）。
//!
//! 并发、30 秒租约、错误次数上限与过期清理都由 `kernel::challenge::Challenges` 保证；
//! 这里只做 profile 归属校验、调用 Platform 验证器与返回 `xxt.challenge-result/v1`。

use std::sync::Arc;

use schemars::JsonSchema;
use serde::Deserialize;
use xxt_core::contract::v2::manifest::{Effect, Scope};
use xxt_core::contract::v2::{
    ChallengeList, ChallengeListVersion, ChallengePurpose, ChallengeResult, ChallengeState,
    ErrorCode, NextStep, SolverAnswer,
};

use crate::chaoxing::{VerifyDecision, VerifyRequest, LOGIN_GATE_PROFILE_ID};
use crate::kernel::challenge::{Challenge, Challenges, DEFAULT_MAX_ATTEMPTS};
use crate::kernel::command::{BoxFuture, Command, CommandMeta, TypedCommand};
use crate::kernel::dispatcher::{Context, InvocationSource};
use crate::kernel::error::KernelError;
use crate::kernel::registry::Registry;

/// 手动 / CLI 提交 challenge 答案时写入 `solver` 与租约归属的稳定标签。
const ANSWER_SOLVER: &str = "captcha.answer";

/// `captcha.pending` 的输入；`run` 可选，对应 CLI `--run <id>`。
#[derive(Debug, Clone, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct PendingArgs {
    #[serde(default)]
    pub run: Option<String>,
}

/// `captcha.answer` 的输入：challenge id 与 `answer.json` 解析后的 `SolverAnswer`。
#[derive(Clone, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct AnswerArgs {
    #[schemars(length(min = 1))]
    pub id: String,
    #[schemars(extend("sensitive" = true))]
    pub input: SolverAnswer,
}

/// captcha pack 的命令集合，供 CLI / HTTP 注册到 `Registry::builtin_with`。
pub fn commands() -> Vec<Box<dyn Command>> {
    vec![
        Box::new(TypedCommand::new(
            CommandMeta {
                id: "captcha.pending",
                cli: &["captcha", "pending"],
                summary: "列出当前 profile 未消费且未过期的 challenge（xxt.challenge-list/v1）",
                scope: Scope::Read,
                requires_profile: false,
                effect: Effect::Read,
                idempotent: true,
                durable: false,
                pauses: &[],
            },
            pending_handler,
        )),
        Box::new(TypedCommand::new(
            CommandMeta {
                id: "captcha.answer",
                cli: &["captcha", "answer"],
                summary: "一次性提交 challenge 答案并校验（xxt.challenge-result/v1）",
                scope: Scope::Act,
                requires_profile: false,
                effect: Effect::Write,
                idempotent: false,
                durable: false,
                pauses: &[],
            },
            answer_handler,
        )),
    ]
}

fn pending_handler<'a>(
    ctx: &'a mut Context,
    registry: &'a Registry,
    args: PendingArgs,
) -> BoxFuture<'a, Result<ChallengeList, KernelError>> {
    Box::pin(async move { pending_async(ctx, registry, args).await })
}

async fn pending_async(
    ctx: &mut Context,
    _registry: &Registry,
    args: PendingArgs,
) -> Result<ChallengeList, KernelError> {
    let services = crate::services::require_services(ctx)?;
    let now = ctx.now();
    let caller = ctx.profile_id();
    if caller.is_none() && ctx.source() != InvocationSource::Local {
        return Err(KernelError::profile_required("captcha.pending"));
    }
    if let Some(profile_id) = caller {
        if ctx.store.profile(profile_id)?.is_none() {
            return Err(KernelError::new(
                ErrorCode::NotFound,
                format!("找不到 profile：{profile_id}"),
            ));
        }
    }
    if let Some(run) = &args.run {
        if run.trim().is_empty() {
            return Err(KernelError::invalid_args("run 不能为空"));
        }
    }

    let mut challenges = Challenges::new(&mut ctx.store, &services.secrets);
    challenges.reap(now)?;
    let open = challenges.list_open(caller, args.run.as_deref(), now)?;
    let challenges = open.iter().map(Challenge::to_pending).collect();
    Ok(ChallengeList {
        schema_version: ChallengeListVersion,
        challenges,
    })
}

fn answer_handler<'a>(
    ctx: &'a mut Context,
    registry: &'a Registry,
    args: AnswerArgs,
) -> BoxFuture<'a, Result<ChallengeResult, KernelError>> {
    Box::pin(async move { answer_async(ctx, registry, args).await })
}

async fn answer_async(
    ctx: &mut Context,
    _registry: &Registry,
    args: AnswerArgs,
) -> Result<ChallengeResult, KernelError> {
    let services = crate::services::require_services(ctx)?;
    if args.input.challenge_id != args.id {
        return Err(KernelError::new(
            ErrorCode::ValidationFailed,
            "answer.json 中的 challenge_id 与命令参数不一致",
        )
        .with_next(NextStep::Fix {
            hint: "使用 answer.json 里的 challenge_id 作为命令参数后重试".to_string(),
        }));
    }
    let now = ctx.now();
    let caller = ctx.profile_id();
    let source = ctx.source();

    let (claimed, context) = {
        let mut challenges = Challenges::new(&mut ctx.store, &services.secrets);
        challenges.reap(now)?;
        let challenge = challenges.get(&args.id)?.ok_or_else(|| {
            KernelError::new(
                ErrorCode::NotFound,
                format!("找不到 challenge：{}", args.id),
            )
        })?;
        authorize_challenge(&challenge, caller, source)?;
        if challenge.state == ChallengeState::Expired {
            let next = Some(NextStep::Fix {
                hint: "验证码已过期，请重新获取挑战后再提交答案".to_string(),
            });
            return Ok(challenge.to_result(next));
        }
        let claimed = challenges.claim(&args.id, ANSWER_SOLVER, now)?;
        let context = challenges.open_context(&args.id, ANSWER_SOLVER, now)?;
        (claimed, context)
    };

    let request = VerifyRequest {
        profile_id: claimed.profile_id.unwrap_or(LOGIN_GATE_PROFILE_ID),
        purpose: claimed.purpose,
        kind: claimed.kind.clone(),
        scope: claimed.scope.clone(),
        payload: claimed.payload.clone(),
        answer: args.input.answer.clone(),
        context,
    };
    let platform = Arc::clone(&services.platform);
    let decision = platform.verify_challenge(&mut ctx.store, request).await;

    let mut challenges = Challenges::new(&mut ctx.store, &services.secrets);
    match decision {
        Ok(VerifyDecision::Accepted) => {
            let updated = challenges.complete(&args.id, ANSWER_SOLVER, now)?;
            let next = accepted_next(&updated);
            Ok(updated.to_result(next))
        }
        Ok(VerifyDecision::Rejected) => {
            let updated = challenges.reject(&args.id, ANSWER_SOLVER, now, DEFAULT_MAX_ATTEMPTS)?;
            let next = rejected_next(&updated);
            Ok(updated.to_result(next))
        }
        Err(err) => {
            if let Err(release_err) = challenges.release_lease(&args.id, ANSWER_SOLVER, now) {
                tracing::warn!(
                    challenge_id = %args.id,
                    error = %release_err,
                    "校验失败后释放 challenge 租约失败，将等待租约过期"
                );
            }
            Err(err)
        }
    }
}

fn authorize_challenge(
    challenge: &Challenge,
    caller: Option<i64>,
    source: InvocationSource,
) -> Result<(), KernelError> {
    match challenge.profile_id {
        Some(owner) => match caller {
            Some(profile_id) if profile_id == owner => Ok(()),
            Some(_) => Err(KernelError::new(
                ErrorCode::Forbidden,
                "该 challenge 不属于当前 profile",
            )),
            None => Err(KernelError::profile_required("captcha.answer")),
        },
        None => {
            if source == InvocationSource::Local {
                Ok(())
            } else {
                Err(KernelError::new(
                    ErrorCode::Forbidden,
                    "无 profile 的登录 challenge 只允许本机 CLI 处理",
                )
                .with_next(NextStep::Fix {
                    hint: "在运行 xxt 的本机终端执行 xxt captcha answer <id> --input answer.json"
                        .to_string(),
                }))
            }
        }
    }
}

fn accepted_next(challenge: &Challenge) -> Option<NextStep> {
    match (challenge.purpose, challenge.run_id.as_deref()) {
        (ChallengePurpose::Platform, Some(run_id)) => Some(NextStep::Command {
            command: vec!["run".to_string(), "resume".to_string(), run_id.to_string()],
        }),
        (ChallengePurpose::Platform, None) => None,
        (ChallengePurpose::Login, _) => Some(NextStep::Fix {
            hint: "登录校验已通过；登录续跑协议尚未取证，请重新运行 xxt login 确认登录态"
                .to_string(),
        }),
    }
}

fn rejected_next(challenge: &Challenge) -> Option<NextStep> {
    match challenge.state {
        ChallengeState::Pending => Some(NextStep::Fix {
            hint: "答案未通过校验，请重新识别后再次提交".to_string(),
        }),
        ChallengeState::Failed => Some(NextStep::Fix {
            hint: "验证码错误次数已达上限，请重新获取挑战".to_string(),
        }),
        _ => None,
    }
}
