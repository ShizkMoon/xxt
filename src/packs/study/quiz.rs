//! quiz 认领后的答案提交、回查与只读对账（设计 §5.3、§7.2）。
//!
//! 答案只在内存里过一遍：`study.answer` 在 `BEGIN IMMEDIATE` 里校验 claim 与 answer-set、
//! 登记 `write_intents`、把 run 置回 `running` 并写 worker 租约，随后才出网提交。答案字节
//! 不进入 run checkpoint、`write_intents`、事件、错误或日志；`request_digest` 只由题目集
//! 摘要与生成号派生。

use std::sync::Arc;

use serde_json::json;
use xxt_core::contract::v2::events::{RunEventData, RunWaitingData, WaitingCause};
use xxt_core::contract::v2::{
    question_set_digest, validate_answers, AnswerSet, ErrorCode, JobStatus, NextStep, PauseKind,
    ValidatedAnswer,
};

use crate::chaoxing::Platform;
use crate::kernel::cas::Cas;
use crate::kernel::dispatcher::Context;
use crate::kernel::error::KernelError;
use crate::kernel::events::{append_in_tx, EventPayload};
use crate::kernel::runs::{has_valid_lease, Runs, WORKER_LEASE_SECS};
use crate::kernel::store::runs::{
    run_for_profile_in, run_in, update_run_if_leased_in, update_run_if_state_in, RunUpdate,
};
use crate::kernel::store::{
    NewWriteIntent, RunKind, RunState as StoreRunState, WaitingReason,
    WriteIntentState as StoreIntentState,
};
use crate::packs::answer::{answer_error, fill_form};
use crate::packs::library::build_question_set;
use crate::proto::model::{SubmitOutcome, ValidationStatus};

use super::state::{
    business_key, business_key_prefix, has_valid_claim, request_digest, StudyPhase, StudyState,
    TaskKind, TaskStatus,
};
use super::worker::{job_status, map_run_error, quiz_dowork_url, StudyOptions};

struct PreparedAnswer {
    profile_id: i64,
    owner: String,
    business_key: String,
    state: StudyState,
    question_set: xxt_core::contract::v2::QuestionSet,
    validated: Vec<ValidatedAnswer>,
}

/// `study.answer` 与 `study.start --input` 共用的提交入口；返回 job-status。
pub(crate) async fn submit_study_answer(
    ctx: &mut Context,
    profile_id: i64,
    run_id: &str,
    answers: &AnswerSet,
    claim_token: Option<&str>,
) -> Result<JobStatus, KernelError> {
    let prepared = prepare_answer(ctx, profile_id, run_id, answers, claim_token)?;
    let services = match ctx.require_services() {
        Ok(services) => services,
        Err(err) => return fail_prepared(ctx, profile_id, run_id, &prepared, err),
    };
    let platform = Arc::clone(&services.platform);
    let index = prepared.state.current;
    let point = prepared.state.task_points[index].clone();
    let course = prepared.state.course_model();
    let url = quiz_dowork_url(&course, &point);

    if let Err(err) = heartbeat_runs(ctx, run_id, &prepared.owner) {
        return fail_prepared(ctx, profile_id, run_id, &prepared, err);
    }
    let page = match platform
        .homework_work_page(&mut ctx.store, profile_id, url)
        .await
    {
        Ok(Some(page)) => page,
        Ok(None) => {
            let err = KernelError::new(
                ErrorCode::Conflict,
                "测验作答页不可作答（只读、已截止或已批阅）",
            );
            return fail_prepared(ctx, profile_id, run_id, &prepared, err);
        }
        Err(err) => return fail_prepared(ctx, profile_id, run_id, &prepared, err),
    };
    let fresh = match build_question_set(Some(&page.page)) {
        Ok(set) => set,
        Err(err) => return fail_prepared(ctx, profile_id, run_id, &prepared, err),
    };
    if fresh.questions != prepared.question_set.questions {
        let err = KernelError::new(
            ErrorCode::ParseDrift,
            "测验作答页的题目集与已物化题集不一致",
        );
        return fail_prepared(ctx, profile_id, run_id, &prepared, err);
    }
    let form = match fill_form(&page.form, &prepared.validated, &prepared.question_set) {
        Ok((form, _)) => form,
        Err(err) => return fail_prepared(ctx, profile_id, run_id, &prepared, err),
    };

    if let Err(err) = heartbeat_runs(ctx, run_id, &prepared.owner) {
        return fail_prepared(ctx, profile_id, run_id, &prepared, err);
    }
    match platform
        .homework_validate(&mut ctx.store, profile_id, form.clone())
        .await
    {
        Ok(ValidationStatus::Ok | ValidationStatus::Warning | ValidationStatus::Skipped) => {}
        Ok(ValidationStatus::NeedCaptcha) => {
            let point_key = prepared
                .state
                .current_task()
                .map(|point| point.key.clone())
                .unwrap_or_default();
            return match plan_captcha_challenge(ctx, &platform, profile_id, run_id, &point_key)
                .await
            {
                Ok(plan) => wait_prepared(
                    ctx,
                    profile_id,
                    run_id,
                    &prepared,
                    PauseKind::Captcha,
                    None,
                    None,
                    StudyPhase::QuizCaptcha,
                    Some((StoreIntentState::Failed, Some("validate:captcha"))),
                    Some(&plan),
                ),
                Err(err) => wait_captcha_plan_error(ctx, profile_id, run_id, &prepared, err),
            };
        }
        Ok(ValidationStatus::AccountAbnormal) => {
            let err = KernelError::new(ErrorCode::Auth, "平台校验提示账号异常，未提交");
            return fail_prepared_status(ctx, profile_id, run_id, &prepared, err);
        }
        Err(err) => {
            return handle_pre_submit_error(ctx, &platform, profile_id, run_id, &prepared, err)
                .await;
        }
    }

    if let Err(err) = heartbeat_runs(ctx, run_id, &prepared.owner) {
        return fail_prepared(ctx, profile_id, run_id, &prepared, err);
    }
    let submit_result = platform
        .homework_submit(&mut ctx.store, profile_id, form)
        .await;
    match submit_result {
        Ok(SubmitOutcome::Accepted) | Ok(SubmitOutcome::BackToTask { .. }) => {
            finish_after_submit(ctx, &platform, profile_id, run_id, &prepared).await
        }
        Ok(SubmitOutcome::Rejected { msg }) => {
            let message = head_text(&msg, 160);
            if looks_already_submitted(&msg) {
                finish_after_submit(ctx, &platform, profile_id, run_id, &prepared).await
            } else if terminal_rejection(&msg) {
                let err = KernelError::new(
                    ErrorCode::Conflict,
                    format!("平台拒绝且不可再交：{message}"),
                )
                .with_next(NextStep::Fix {
                    hint: "该测验已不能再次提交；在平台查看状态后处理".to_string(),
                });
                fail_prepared_status(ctx, profile_id, run_id, &prepared, err)
            } else {
                // 确认答错可重试：intent=failed，gen+1 留给下一次换答案，回 waiting(answer)。
                wait_prepared(
                    ctx,
                    profile_id,
                    run_id,
                    &prepared,
                    PauseKind::Answer,
                    None,
                    Some(WaitingCause::Rejected),
                    StudyPhase::QuizWait,
                    Some((StoreIntentState::Failed, Some("platform:submit_rejected"))),
                    None,
                )
            }
        }
        Ok(SubmitOutcome::Uncertain { reason }) => {
            let err = KernelError::new(
                ErrorCode::WriteUnknown,
                format!(
                    "提交响应不确定（{}）；不重放写请求，需只读回查",
                    head_text(&reason, 120)
                ),
            )
            .with_next(NextStep::Command {
                command: vec!["run".to_string(), "resume".to_string(), run_id.to_string()],
            });
            fail_unknown_status(ctx, profile_id, run_id, &prepared, err)
        }
        Err(err) => handle_submit_error(ctx, profile_id, run_id, &prepared, err),
    }
}

fn prepare_answer(
    ctx: &mut Context,
    profile_id: i64,
    run_id: &str,
    answers: &AnswerSet,
    claim_token: Option<&str>,
) -> Result<PreparedAnswer, KernelError> {
    let now = ctx.now();
    let tx = ctx.store.begin_immediate()?;
    let run = run_for_profile_in(&tx, profile_id, run_id)?
        .ok_or_else(|| KernelError::new(ErrorCode::NotFound, format!("找不到 run：{run_id}")))?;
    if run.kind != RunKind::Study {
        return Err(KernelError::invalid_args(format!(
            "run {run_id} 不是 study 类型"
        )));
    }
    let mut state = StudyState::decode(&run.checkpoint)?;
    let cas = Cas::new(ctx.temp.clone());
    state.migrate_legacy_quiz(&cas, profile_id)?;
    let index = state.current;
    let point = state
        .task_points
        .get(index)
        .cloned()
        .ok_or_else(|| KernelError::new(ErrorCode::Conflict, "run 没有当前任务点"))?;
    if point.kind != TaskKind::Quiz {
        return Err(KernelError::new(
            ErrorCode::Conflict,
            format!("当前任务点 {} 不是 quiz", point.key),
        ));
    }
    let quiz = state
        .quiz
        .clone()
        .filter(|quiz| quiz.task_point_key == point.key)
        .ok_or_else(|| KernelError::new(ErrorCode::Conflict, "quiz 尚未物化题目集"))?;

    match run.state {
        StoreRunState::Waiting => {
            if run.waiting_reason != Some(WaitingReason::Answer) {
                return Err(KernelError::new(
                    ErrorCode::Conflict,
                    format!(
                        "run {run_id} 当前状态 waiting({})，不是 waiting(answer)",
                        run.waiting_reason
                            .map(|reason| reason.as_str())
                            .unwrap_or("unknown")
                    ),
                ));
            }
            if let Some(token) = claim_token {
                let expected = format!(
                    "claim:{}",
                    crate::kernel::runs::sha256_hex(token.as_bytes())
                );
                let valid = run.lease_owner.as_deref() == Some(expected.as_str())
                    && run.lease_until.is_some_and(|until| until > now);
                if !valid {
                    return Err(KernelError::new(
                        ErrorCode::ClaimExpired,
                        "认领令牌已过期或与当前租约不匹配",
                    ));
                }
            } else if has_valid_claim(&run, now) {
                return Err(KernelError::new(
                    ErrorCode::ClaimHeld,
                    "该 run 已被其他调用有效认领",
                ));
            } else if run.lease_owner.is_some() && run.lease_until.is_some_and(|until| until > now)
            {
                return Err(KernelError::new(
                    ErrorCode::RunBusy,
                    format!("run {run_id} 正在被 worker 处理"),
                ));
            }
        }
        StoreRunState::Running => {
            if has_valid_lease(&run, &run.lease_owner.clone().unwrap_or_default(), now) {
                return Err(KernelError::new(
                    ErrorCode::RunBusy,
                    format!("run {run_id} 正在被 worker 处理"),
                ));
            }
            return Err(KernelError::new(
                ErrorCode::Conflict,
                format!("run {run_id} 处于 running 且租约已过期，先运行 xxt run resume {run_id}"),
            )
            .with_next(NextStep::Command {
                command: vec!["run".to_string(), "resume".to_string(), run_id.to_string()],
            }));
        }
        other => {
            return Err(KernelError::new(
                ErrorCode::Conflict,
                format!("run {run_id} 当前状态 {} 不能接收答案", other.as_str()),
            ));
        }
    }

    let question_set = quiz.question_set(&cas, profile_id)?;
    let validated = validate_answers(&question_set, answers).map_err(answer_error)?;
    let set_digest = question_set_digest(&question_set);
    let prefix = business_key_prefix(&state.course.course_id, &quiz.task_point_key);
    let existing = crate::packs::study::tx::prefix_intents_in_tx(&tx, profile_id, &prefix)?;
    let gen = allocate_generation(&existing, run_id)?;
    let key = business_key(&state.course.course_id, &quiz.task_point_key, gen);
    let digest = request_digest(&set_digest, gen);
    let outcome = crate::kernel::store::write_intents::insert_in(
        &tx,
        &NewWriteIntent {
            profile_id,
            business_key: key.clone(),
            run_id: run_id.to_string(),
            step_key: format!("quiz:{}", quiz.task_point_key),
            request_digest: digest,
        },
        now,
    )?;
    if !outcome.created {
        return Err(KernelError::new(
            ErrorCode::Conflict,
            format!("同业务键写意图已存在（{}）", key),
        ));
    }
    let owner = format!("study-answer:{}", super::state::random_token_hex());
    let lease_until = now.saturating_add(WORKER_LEASE_SECS);
    state.phase = StudyPhase::QuizSubmit;
    let checkpoint = state.encode()?;
    let mut values = RunUpdate::from_run(&run);
    values.state = StoreRunState::Running;
    values.waiting_reason = None;
    values.not_before = None;
    values.checkpoint = &checkpoint;
    values.result = None;
    values.lease_owner = Some(&owner);
    values.lease_until = Some(lease_until);
    let changed = crate::kernel::store::runs::update_run_if_state_in(
        &tx,
        run_id,
        StoreRunState::Waiting,
        &values,
        now,
    )?;
    if !changed {
        return Err(KernelError::new(
            ErrorCode::Conflict,
            format!("run {run_id} 状态已变化，重试"),
        ));
    }
    tx.commit().map_err(crate::packs::study::tx::db_err)?;
    Ok(PreparedAnswer {
        profile_id,
        owner,
        business_key: key,
        state,
        question_set,
        validated,
    })
}

fn allocate_generation(
    existing: &[(u32, String, StoreIntentState, String)],
    run_id: &str,
) -> Result<u32, KernelError> {
    let Some((gen, _key, state, _digest)) = existing.last() else {
        return Ok(1);
    };
    match state {
        StoreIntentState::Intent | StoreIntentState::Unknown => Err(KernelError::new(
            ErrorCode::Conflict,
            "上一生成号的写意图仍未确认，先做只读回查，不递增 gen 也不重发旧写",
        )
        .with_next(NextStep::Command {
            command: vec!["run".to_string(), "resume".to_string(), run_id.to_string()],
        })),
        StoreIntentState::Confirmed => Err(KernelError::new(
            ErrorCode::Conflict,
            "该任务点最近一次写已确认，先只读回查，不重复提交",
        )
        .with_details(json!({ "gen": gen }))
        .with_next(NextStep::Command {
            command: vec!["run".to_string(), "resume".to_string(), run_id.to_string()],
        })),
        StoreIntentState::Failed => gen
            .checked_add(1)
            .ok_or_else(|| KernelError::internal("写意图生成号溢出")),
    }
}

async fn finish_after_submit(
    ctx: &mut Context,
    platform: &Platform,
    profile_id: i64,
    run_id: &str,
    prepared: &PreparedAnswer,
) -> Result<JobStatus, KernelError> {
    let index = prepared.state.current;
    let point = prepared.state.task_points[index].clone();
    let course = prepared.state.course_model();
    if let Err(err) = heartbeat_runs(ctx, run_id, &prepared.owner) {
        return fail_prepared(ctx, profile_id, run_id, prepared, err);
    }
    let cards = match platform
        .knowledge_cards(&mut ctx.store, profile_id, &course, &point.knowledge_id)
        .await
    {
        Ok(cards) => cards,
        Err(_) => {
            let err = KernelError::new(
                ErrorCode::WriteUnknown,
                "提交后回查任务卡失败，结果不确定；不重发旧写",
            )
            .with_next(NextStep::Command {
                command: vec!["run".to_string(), "resume".to_string(), run_id.to_string()],
            });
            return fail_prepared_status(ctx, profile_id, run_id, prepared, err);
        }
    };
    let verdict = cards
        .iter()
        .find(|card| card_matches(card, &point))
        .and_then(|card| card.is_passed);
    match verdict {
        Some(true) => {
            let mut next_state = prepared.state.clone();
            next_state.task_points[index].status = TaskStatus::Passed;
            next_state.current += 1;
            next_state.quiz = None;
            next_state.phase = StudyPhase::Run;
            if let Err(err) =
                commit_pass(ctx, run_id, prepared, &next_state, "recheck:cards_passed")
            {
                return fail_prepared(ctx, profile_id, run_id, prepared, err);
            }
            let now = ctx.now();
            let mut runs = Runs::new(&mut ctx.store, &ctx.config.notify);
            let finished = if next_state.all_passed() {
                runs.complete(
                    run_id,
                    &prepared.owner,
                    Some(next_state.result_value()),
                    None,
                    now,
                )
                .map_err(map_run_error)
            } else {
                runs.continue_running(run_id, &prepared.owner, None, now)
                    .map_err(map_run_error)
            };
            if let Err(err) = finished {
                return fail_prepared(ctx, profile_id, run_id, prepared, err);
            }
            job_status(ctx, profile_id, run_id)
        }
        Some(false) => wait_prepared(
            ctx,
            profile_id,
            run_id,
            prepared,
            PauseKind::Answer,
            None,
            Some(WaitingCause::Rejected),
            StudyPhase::QuizWait,
            Some((StoreIntentState::Failed, Some("recheck:cards_not_passed"))),
            None,
        ),
        None => {
            let err = KernelError::new(
                ErrorCode::WriteUnknown,
                "任务卡没有给出可判读的 isPassed，提交结果不确定；不重发旧写",
            )
            .with_next(NextStep::Command {
                command: vec!["run".to_string(), "resume".to_string(), run_id.to_string()],
            });
            fail_prepared_status(ctx, profile_id, run_id, prepared, err)
        }
    }
}

fn card_matches(
    card: &crate::proto::model::CardAttachment,
    point: &super::state::TaskPoint,
) -> bool {
    if let Some(jobid) = point.jobid.as_deref() {
        if card.jobid.as_deref() == Some(jobid) {
            return true;
        }
    }
    if let Some(object_id) = point.object_id.as_deref() {
        if card.object_id.as_deref() == Some(object_id) {
            return true;
        }
    }
    false
}

fn commit_pass(
    ctx: &mut Context,
    run_id: &str,
    prepared: &PreparedAnswer,
    state: &StudyState,
    response_ref: &str,
) -> Result<(), KernelError> {
    let text = state.encode()?;
    let now = ctx.now();
    let tx = ctx.store.begin_immediate()?;
    let run = run_in(&tx, run_id)?.ok_or_else(|| KernelError::internal("找不到 run"))?;
    if run.state != StoreRunState::Running || !has_valid_lease(&run, &prepared.owner, now) {
        return Err(KernelError::new(
            ErrorCode::Conflict,
            format!("run {run_id} 的提交租约已失效"),
        ));
    }
    crate::packs::study::tx::resolve_intent_in_tx(
        &tx,
        prepared.profile_id,
        &prepared.business_key,
        StoreIntentState::Confirmed,
        Some(response_ref),
        now,
    )?;
    let mut values = RunUpdate::from_run(&run);
    values.checkpoint = &text;
    let changed = update_run_if_leased_in(
        &tx,
        run_id,
        StoreRunState::Running,
        &prepared.owner,
        &values,
        now,
    )?;
    if !changed {
        return Err(KernelError::new(
            ErrorCode::Conflict,
            format!("run {run_id} 的提交租约已失效"),
        ));
    }
    tx.commit().map_err(crate::packs::study::tx::db_err)?;
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn wait_prepared(
    ctx: &mut Context,
    profile_id: i64,
    run_id: &str,
    prepared: &PreparedAnswer,
    reason: PauseKind,
    not_before: Option<i64>,
    cause: Option<WaitingCause>,
    phase: StudyPhase,
    intent: Option<(StoreIntentState, Option<&str>)>,
    challenge: Option<&super::tx::AntispiderPlan>,
) -> Result<JobStatus, KernelError> {
    let mut state = prepared.state.clone();
    state.phase = phase;
    let text = state.encode()?;
    let services = ctx.require_services()?;
    let secrets = Arc::clone(&services.secrets);
    let now = ctx.now();
    let tx = ctx.store.begin_immediate()?;
    let run = run_in(&tx, run_id)?.ok_or_else(|| KernelError::internal("找不到 run"))?;
    if run.state != StoreRunState::Running || !has_valid_lease(&run, &prepared.owner, now) {
        return Err(KernelError::new(
            ErrorCode::Conflict,
            format!("run {run_id} 的提交租约已失效"),
        ));
    }
    if let Some((target, response_ref)) = intent {
        crate::packs::study::tx::resolve_intent_in_tx(
            &tx,
            profile_id,
            &prepared.business_key,
            target,
            response_ref,
            now,
        )?;
    }
    let pending_challenge = if reason == PauseKind::Captcha {
        super::tx::ensure_bound_challenge_in_tx(
            &ctx.store, &tx, &secrets, profile_id, run_id, challenge, now,
        )?
    } else {
        None
    };
    let mut values = RunUpdate::from_run(&run);
    values.state = StoreRunState::Waiting;
    values.waiting_reason = Some(crate::packs::study::tx::reason_to_store(reason));
    values.not_before = not_before;
    values.checkpoint = &text;
    values.result = None;
    values.lease_owner = None;
    values.lease_until = None;
    let changed = update_run_if_leased_in(
        &tx,
        run_id,
        StoreRunState::Running,
        &prepared.owner,
        &values,
        now,
    )?;
    if !changed {
        return Err(KernelError::new(
            ErrorCode::Conflict,
            format!("run {run_id} 的提交租约已失效"),
        ));
    }
    let waiting = EventPayload::RunWaiting(RunWaitingData { reason, cause });
    append_in_tx(
        &tx,
        profile_id,
        Some(run_id),
        &waiting,
        &ctx.config.notify,
        now,
    )?;
    if let Some(challenge) = pending_challenge {
        let event = super::tx::challenge_pending_event(&challenge);
        append_in_tx(
            &tx,
            profile_id,
            Some(run_id),
            &event,
            &ctx.config.notify,
            now,
        )?;
    }
    tx.commit().map_err(crate::packs::study::tx::db_err)?;
    crate::kernel::events::notify_event_written();
    job_status(ctx, profile_id, run_id)
}

fn heartbeat_runs(ctx: &mut Context, run_id: &str, owner: &str) -> Result<(), KernelError> {
    let now = ctx.now();
    Runs::new(&mut ctx.store, &ctx.config.notify)
        .heartbeat(run_id, owner, now)
        .map_err(map_run_error)?;
    Ok(())
}

/// 取图入 CAS 并规划 challenge；错误由调用方按分类路由，不在这里吞掉。
async fn plan_captcha_challenge(
    ctx: &mut Context,
    platform: &Platform,
    profile_id: i64,
    run_id: &str,
    task_point_key: &str,
) -> Result<super::tx::AntispiderPlan, KernelError> {
    super::tx::plan_antispider_challenge(ctx, platform, profile_id, run_id, task_point_key).await
}

/// 取图失败按错误分类路由：Auth 等待认证，风控/限流进入 rate 等待，其余可恢复错误
/// 保持 waiting(captcha) 并记录诊断信息，已开放的 challenge 不动。
fn wait_captcha_plan_error(
    ctx: &mut Context,
    profile_id: i64,
    run_id: &str,
    prepared: &PreparedAnswer,
    err: KernelError,
) -> Result<JobStatus, KernelError> {
    match err.code() {
        ErrorCode::Auth => wait_prepared(
            ctx,
            profile_id,
            run_id,
            prepared,
            PauseKind::Auth,
            None,
            None,
            StudyPhase::QuizWait,
            Some((StoreIntentState::Failed, Some("validate:auth"))),
            None,
        ),
        ErrorCode::RiskControl | ErrorCode::RateLimited => {
            let not_before = risk_not_before(&err, ctx.now());
            wait_prepared(
                ctx,
                profile_id,
                run_id,
                prepared,
                PauseKind::Rate,
                Some(not_before),
                None,
                StudyPhase::QuizWait,
                Some((StoreIntentState::Failed, Some("validate:risk"))),
                None,
            )
        }
        _ => {
            tracing::warn!(
                run_id = %run_id,
                code = err.code().as_str(),
                error = %err,
                "平台安全校验图片获取失败，保持 waiting(captcha) 并保留已开放 challenge"
            );
            wait_prepared(
                ctx,
                profile_id,
                run_id,
                prepared,
                PauseKind::Captcha,
                None,
                None,
                StudyPhase::QuizCaptcha,
                Some((StoreIntentState::Failed, Some("validate:captcha"))),
                None,
            )
        }
    }
}

async fn handle_pre_submit_error(
    ctx: &mut Context,
    platform: &Platform,
    profile_id: i64,
    run_id: &str,
    prepared: &PreparedAnswer,
    err: KernelError,
) -> Result<JobStatus, KernelError> {
    match err.code() {
        ErrorCode::Captcha => {
            let point_key = prepared
                .state
                .current_task()
                .map(|point| point.key.clone())
                .unwrap_or_default();
            match plan_captcha_challenge(ctx, platform, profile_id, run_id, &point_key).await {
                Ok(plan) => wait_prepared(
                    ctx,
                    profile_id,
                    run_id,
                    prepared,
                    PauseKind::Captcha,
                    None,
                    None,
                    StudyPhase::QuizCaptcha,
                    Some((StoreIntentState::Failed, Some("validate:captcha"))),
                    Some(&plan),
                ),
                Err(err) => wait_captcha_plan_error(ctx, profile_id, run_id, prepared, err),
            }
        }
        ErrorCode::RiskControl | ErrorCode::RateLimited => {
            let now = ctx.now();
            let not_before = risk_not_before(&err, now);
            wait_prepared(
                ctx,
                profile_id,
                run_id,
                prepared,
                PauseKind::Rate,
                Some(not_before),
                None,
                StudyPhase::QuizWait,
                Some((StoreIntentState::Failed, Some("validate:risk"))),
                None,
            )
        }
        ErrorCode::Auth => wait_prepared(
            ctx,
            profile_id,
            run_id,
            prepared,
            PauseKind::Auth,
            None,
            None,
            StudyPhase::QuizWait,
            Some((StoreIntentState::Failed, Some("validate:auth"))),
            None,
        ),
        _ => fail_prepared_status(ctx, profile_id, run_id, prepared, err),
    }
}

fn handle_submit_error(
    ctx: &mut Context,
    profile_id: i64,
    run_id: &str,
    prepared: &PreparedAnswer,
    err: KernelError,
) -> Result<JobStatus, KernelError> {
    match err.code() {
        // 提交 POST 已发出：结果不确定，不重放也不建新 challenge，维持 unknown 意图与
        // waiting(captcha)；后续只能走只读回查。
        ErrorCode::Captcha => wait_prepared(
            ctx,
            profile_id,
            run_id,
            prepared,
            PauseKind::Captcha,
            None,
            None,
            StudyPhase::QuizCaptcha,
            Some((StoreIntentState::Unknown, Some("submit:captcha"))),
            None,
        ),
        ErrorCode::RiskControl | ErrorCode::RateLimited => {
            let now = ctx.now();
            let not_before = risk_not_before(&err, now);
            wait_prepared(
                ctx,
                profile_id,
                run_id,
                prepared,
                PauseKind::Rate,
                Some(not_before),
                None,
                StudyPhase::QuizWait,
                Some((StoreIntentState::Unknown, Some("submit:risk"))),
                None,
            )
        }
        ErrorCode::Auth => wait_prepared(
            ctx,
            profile_id,
            run_id,
            prepared,
            PauseKind::Auth,
            None,
            None,
            StudyPhase::QuizWait,
            Some((StoreIntentState::Unknown, Some("submit:auth"))),
            None,
        ),
        ErrorCode::Unsupported => fail_prepared_status(ctx, profile_id, run_id, prepared, err),
        _ => {
            let unknown = KernelError::new(
                ErrorCode::WriteUnknown,
                format!(
                    "提交未取得可判定响应（{}）；不重放写请求，需只读回查",
                    err.code().as_str()
                ),
            )
            .with_next(NextStep::Command {
                command: vec!["run".to_string(), "resume".to_string(), run_id.to_string()],
            });
            fail_unknown_status(ctx, profile_id, run_id, prepared, unknown)
        }
    }
}

/// 提交阶段的硬失败：写意图置 failed、checkpoint 置 failed、run 转 failed，返回 Err。
fn fail_prepared(
    ctx: &mut Context,
    profile_id: i64,
    run_id: &str,
    prepared: &PreparedAnswer,
    err: KernelError,
) -> Result<JobStatus, KernelError> {
    let _ = fail_prepared_status(ctx, profile_id, run_id, prepared, err.clone());
    Err(err)
}

/// 提交阶段的终态失败：返回 job-status（state=failed），不重发旧写。
fn fail_prepared_status(
    ctx: &mut Context,
    profile_id: i64,
    run_id: &str,
    prepared: &PreparedAnswer,
    err: KernelError,
) -> Result<JobStatus, KernelError> {
    let now = ctx.now();
    let _ = ctx.store.resolve_write_intent(
        profile_id,
        &prepared.business_key,
        StoreIntentState::Failed,
        Some("submit:failed"),
        now,
    );
    let mut state = prepared.state.clone();
    state.phase = StudyPhase::Failed;
    if let Ok(text) = state.encode() {
        let mut runs = Runs::new(&mut ctx.store, &ctx.config.notify);
        let _ = runs.update_checkpoint(run_id, &prepared.owner, &text, now);
    }
    let mut runs = Runs::new(&mut ctx.store, &ctx.config.notify);
    let _ = runs.fail(run_id, Some(&prepared.owner), err.next().cloned(), now);
    job_status(ctx, profile_id, run_id)
}

fn fail_unknown_status(
    ctx: &mut Context,
    profile_id: i64,
    run_id: &str,
    prepared: &PreparedAnswer,
    err: KernelError,
) -> Result<JobStatus, KernelError> {
    let now = ctx.now();
    let _ = ctx.store.resolve_write_intent(
        profile_id,
        &prepared.business_key,
        StoreIntentState::Unknown,
        Some("submit:unknown"),
        now,
    );
    let mut state = prepared.state.clone();
    state.phase = StudyPhase::Failed;
    if let Ok(text) = state.encode() {
        let mut runs = Runs::new(&mut ctx.store, &ctx.config.notify);
        let _ = runs.update_checkpoint(run_id, &prepared.owner, &text, now);
    }
    let mut runs = Runs::new(&mut ctx.store, &ctx.config.notify);
    let _ = runs.fail(run_id, Some(&prepared.owner), err.next().cloned(), now);
    job_status(ctx, profile_id, run_id)
}

fn looks_already_submitted(msg: &str) -> bool {
    msg.contains("已提交") || msg.contains("已作答") || msg.contains("已交卷")
}

fn terminal_rejection(msg: &str) -> bool {
    let terminal = [
        "次数已用完",
        "次数用完",
        "超出次数",
        "不能再次",
        "无法再次",
        "不可再次",
        "已截止",
        "已结束",
        "已批阅",
        "不能提交",
    ];
    terminal.iter().any(|marker| msg.contains(marker))
}

fn head_text(raw: &str, limit: usize) -> String {
    let text: String = raw.chars().take(limit).collect();
    text.trim().to_string()
}

fn risk_not_before(err: &KernelError, now: i64) -> i64 {
    let until_ms = err
        .details()
        .and_then(|details| details.get("until"))
        .and_then(serde_json::Value::as_i64)
        .filter(|until| *until > 0);
    let target = match until_ms {
        Some(ms) => (ms + 999).div_euclid(1_000),
        None => now.saturating_add(60),
    };
    target.max(now.saturating_add(1))
}

// ---- 只读对账（run resume 对 failed(WriteUnknown) 的 quiz） ----

/// `run resume` 的 study 入口：处理 `failed(WriteUnknown)` 只读回查、手动/鉴权等待恢复与
/// 过期租约接管。`waiting(answer)` 不走这里（用 `study.answer`）。
pub async fn resume_study_run(
    ctx: &mut Context,
    profile_id: i64,
    run_id: &str,
) -> Result<JobStatus, KernelError> {
    let run = {
        let runs = Runs::new(&mut ctx.store, &ctx.config.notify);
        runs.get_for_profile(profile_id, run_id)
            .map_err(map_run_error)?
    };
    if run.kind != RunKind::Study {
        return Err(KernelError::invalid_args(format!(
            "run {run_id} 不是 study 类型"
        )));
    }
    match run.state {
        StoreRunState::Failed => reconcile_failed_study(ctx, profile_id, run_id).await,
        StoreRunState::Waiting if run.waiting_reason == Some(WaitingReason::Answer) => {
            job_status(ctx, profile_id, run_id)
        }
        StoreRunState::Waiting => {
            let reason = run.waiting_reason;
            if matches!(reason, Some(WaitingReason::Manual | WaitingReason::Auth)) {
                let now = ctx.now();
                let owner = format!("resume:{}", super::state::random_token_hex());
                let mut runs = Runs::new(&mut ctx.store, &ctx.config.notify);
                runs.resume_waiting(run_id, &owner, WORKER_LEASE_SECS, now)
                    .map_err(map_run_error)?;
                runs.release_lease(run_id, &owner, now)
                    .map_err(map_run_error)?;
            }
            run_study_with_resume(ctx, profile_id, run_id).await
        }
        _ => run_study_with_resume(ctx, profile_id, run_id).await,
    }
}

async fn run_study_with_resume(
    ctx: &mut Context,
    profile_id: i64,
    run_id: &str,
) -> Result<JobStatus, KernelError> {
    let owner = format!("resume:{}", super::state::random_token_hex());
    super::worker::run_study_with(ctx, profile_id, run_id, &owner, &StudyOptions::default()).await
}

fn persist_migrated_checkpoint(
    ctx: &mut Context,
    profile_id: i64,
    run_id: &str,
    original_checkpoint: &str,
    state: &StudyState,
) -> Result<(), KernelError> {
    let text = state.encode()?;
    let now = ctx.now();
    let tx = ctx.store.begin_immediate()?;
    let current = run_for_profile_in(&tx, profile_id, run_id)?
        .ok_or_else(|| KernelError::internal("找不到 run"))?;
    if current.checkpoint != original_checkpoint {
        return Ok(());
    }
    let mut values = RunUpdate::from_run(&current);
    values.checkpoint = &text;
    let changed = update_run_if_state_in(&tx, run_id, current.state, &values, now)?;
    if !changed {
        return Ok(());
    }
    tx.commit().map_err(crate::packs::study::tx::db_err)?;
    Ok(())
}

async fn reconcile_failed_study(
    ctx: &mut Context,
    profile_id: i64,
    run_id: &str,
) -> Result<JobStatus, KernelError> {
    let run = {
        let runs = Runs::new(&mut ctx.store, &ctx.config.notify);
        runs.get_for_profile(profile_id, run_id)
            .map_err(map_run_error)?
    };
    let mut state = StudyState::from_run(&run)?;
    let migrated_legacy = state
        .quiz
        .as_ref()
        .is_some_and(|quiz| quiz.legacy_question_set.is_some());
    let cas = Cas::new(ctx.temp.clone());
    state.migrate_legacy_quiz(&cas, profile_id)?;
    if migrated_legacy {
        if let Some(quiz) = state.quiz.as_ref() {
            quiz.question_set(&cas, profile_id)?;
        }
        // CAS/摘要校验通过后先落库，后续服务获取或出网查询失败也不会残留旧明文。
        persist_migrated_checkpoint(ctx, profile_id, run_id, &run.checkpoint, &state)?;
    }
    let Some(quiz) = state.quiz.clone() else {
        return job_status(ctx, profile_id, run_id);
    };
    let prefix = business_key_prefix(&state.course.course_id, &quiz.task_point_key);
    let intents = {
        let tx = ctx.store.begin_immediate()?;
        crate::packs::study::tx::prefix_intents_in_tx(&tx, profile_id, &prefix)?
    };
    let Some((_gen, key, last_state, _digest)) = intents.last().cloned() else {
        return job_status(ctx, profile_id, run_id);
    };
    if !matches!(
        last_state,
        StoreIntentState::Unknown | StoreIntentState::Intent
    ) {
        return job_status(ctx, profile_id, run_id);
    }
    let services = ctx.require_services()?;
    let platform = Arc::clone(&services.platform);
    let index = state.current;
    let point = state
        .task_points
        .get(index)
        .cloned()
        .ok_or_else(|| KernelError::new(ErrorCode::Conflict, "run 没有当前任务点"))?;
    if point.kind != TaskKind::Quiz || point.key != quiz.task_point_key {
        return job_status(ctx, profile_id, run_id);
    }
    let course = state.course_model();
    let cards = platform
        .knowledge_cards(&mut ctx.store, profile_id, &course, &point.knowledge_id)
        .await?;
    let verdict = cards
        .iter()
        .find(|card| card_matches(card, &point))
        .and_then(|card| card.is_passed);
    match verdict {
        Some(true) => {
            state.task_points[index].status = TaskStatus::Passed;
            state.current += 1;
            state.quiz = None;
            state.phase = StudyPhase::Run;
            let text = state.encode()?;
            let now = ctx.now();
            let tx = ctx.store.begin_immediate()?;
            let current =
                run_in(&tx, run_id)?.ok_or_else(|| KernelError::internal("找不到 run"))?;
            if current.state != StoreRunState::Failed {
                drop(tx);
                return job_status(ctx, profile_id, run_id);
            }
            crate::packs::study::tx::resolve_intent_in_tx(
                &tx,
                profile_id,
                &key,
                StoreIntentState::Confirmed,
                Some("reconcile:cards_passed"),
                now,
            )?;
            let mut values = RunUpdate::from_run(&current);
            values.checkpoint = &text;
            values.waiting_reason = None;
            values.not_before = None;
            values.lease_owner = None;
            values.lease_until = None;
            let mut wrote_event = false;
            if state.all_passed() {
                values.state = StoreRunState::Done;
                let result_text = crate::packs::study::tx::result_json(&state.result_value())?;
                values.result = Some(&result_text);
                let changed = crate::kernel::store::runs::update_run_if_state_in(
                    &tx,
                    run_id,
                    StoreRunState::Failed,
                    &values,
                    now,
                )?;
                if !changed {
                    return Err(KernelError::new(ErrorCode::Conflict, "run 状态已变化"));
                }
                let event = EventPayload::RunDone(RunEventData { next: None });
                append_in_tx(
                    &tx,
                    profile_id,
                    Some(run_id),
                    &event,
                    &ctx.config.notify,
                    now,
                )?;
                wrote_event = true;
            } else {
                values.state = StoreRunState::Running;
                let changed = crate::kernel::store::runs::update_run_if_state_in(
                    &tx,
                    run_id,
                    StoreRunState::Failed,
                    &values,
                    now,
                )?;
                if !changed {
                    return Err(KernelError::new(ErrorCode::Conflict, "run 状态已变化"));
                }
            }
            tx.commit().map_err(crate::packs::study::tx::db_err)?;
            if wrote_event {
                crate::kernel::events::notify_event_written();
            }
            job_status(ctx, profile_id, run_id)
        }
        Some(false) => {
            state.phase = StudyPhase::QuizWait;
            let text = state.encode()?;
            let now = ctx.now();
            let tx = ctx.store.begin_immediate()?;
            let current =
                run_in(&tx, run_id)?.ok_or_else(|| KernelError::internal("找不到 run"))?;
            if current.state != StoreRunState::Failed {
                drop(tx);
                return job_status(ctx, profile_id, run_id);
            }
            crate::packs::study::tx::resolve_intent_in_tx(
                &tx,
                profile_id,
                &key,
                StoreIntentState::Failed,
                Some("reconcile:cards_not_passed"),
                now,
            )?;
            let mut values = RunUpdate::from_run(&current);
            values.state = StoreRunState::Waiting;
            values.waiting_reason = Some(WaitingReason::Answer);
            values.not_before = None;
            values.checkpoint = &text;
            values.lease_owner = None;
            values.lease_until = None;
            let changed = crate::kernel::store::runs::update_run_if_state_in(
                &tx,
                run_id,
                StoreRunState::Failed,
                &values,
                now,
            )?;
            if !changed {
                return Err(KernelError::new(ErrorCode::Conflict, "run 状态已变化"));
            }
            let event = EventPayload::RunWaiting(RunWaitingData {
                reason: PauseKind::Answer,
                cause: Some(WaitingCause::Reconciled),
            });
            append_in_tx(
                &tx,
                profile_id,
                Some(run_id),
                &event,
                &ctx.config.notify,
                now,
            )?;
            tx.commit().map_err(crate::packs::study::tx::db_err)?;
            crate::kernel::events::notify_event_written();
            job_status(ctx, profile_id, run_id)
        }
        None => {
            // 无法判定：保持 failed(WriteUnknown)，不重发旧写。
            job_status(ctx, profile_id, run_id)
        }
    }
}
