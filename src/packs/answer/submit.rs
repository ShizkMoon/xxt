//! `homework.submit` 的写路径：写意图事务、单次 POST、挑战重规划与只读回查。

use xxt_core::contract::v2::events::{ChallengePendingData, RunEventData};
use xxt_core::contract::v2::{
    ChallengePayload, ChallengePurpose, ErrorCode, NextStep, WriteIntentStateView, WriteResult,
    WriteResultVersion, WriteStatus, WriteTarget, WriteVerification, WriteVerificationState,
};

use crate::chaoxing::Platform;
use crate::kernel::cas::Cas;
use crate::kernel::challenge::{Challenge, Challenges, NewChallenge, DEFAULT_MAX_ATTEMPTS};
use crate::kernel::dispatcher::Context;
use crate::kernel::error::KernelError;
use crate::kernel::events::{self, EventPayload};
use crate::kernel::runs::{input_digest, sha256_hex};
use crate::kernel::store::runs::{
    acquire_lease_in, find_active_run_in, insert_run_in, renew_lease_in, run_for_profile_in,
    run_in, update_run_if_leased_in, update_run_if_state_in, RunUpdate,
};
use crate::kernel::store::write_intents::{insert_in, resolve_reconcile_in};
use crate::kernel::store::{
    NewRun, NewWriteIntent, Run, RunKind, RunState, WriteIntent, WriteIntentState,
};
use crate::proto::model::{Course, HomeworkItem};

use super::{
    prepare_submit, readonly_verify, request_summary_from_path, serialize_result,
    HomeworkSubmitArgs, Prepared, ReadonlyVerdict,
};

const SUBMIT_OWNER_PREFIX: &str = "submit:";
const SUBMIT_LEASE_MS: i64 = 120_000;
const CHALLENGE_TTL_MS: i64 = 5 * 60 * 1000;
const SOLVER_NAME: &str = "pending";
const CHALLENGE_SCOPE_PREFIX: &str = "homework.submit";
const MAX_IN_CALL_ROUNDS: usize = 2;

/// 提交入口：先校验，再在事务里登记写意图，最后只发一次 POST。
#[allow(clippy::too_many_arguments)]
pub(super) async fn commit(
    ctx: &mut Context,
    platform: &Platform,
    profile_id: i64,
    course_keyword: &str,
    course: &Course,
    item: &HomeworkItem,
    prepared: Prepared,
    args: &HomeworkSubmitArgs,
) -> Result<WriteResult, KernelError> {
    let validation = platform
        .homework_validate(&mut ctx.store, profile_id, prepared.form.clone())
        .await;
    match validation {
        Ok(crate::proto::model::ValidationStatus::Ok)
        | Ok(crate::proto::model::ValidationStatus::Warning)
        | Ok(crate::proto::model::ValidationStatus::Skipped) => {
            send_first_attempt(
                ctx,
                platform,
                profile_id,
                course_keyword,
                course,
                item,
                &prepared,
                args,
            )
            .await
        }
        Ok(crate::proto::model::ValidationStatus::NeedCaptcha) => {
            handle_challenge(
                ctx,
                platform,
                profile_id,
                course_keyword,
                course,
                item,
                prepared,
                args,
                None,
            )
            .await
        }
        Ok(crate::proto::model::ValidationStatus::AccountAbnormal) => Err(KernelError::new(
            ErrorCode::ValidationFailed,
            "平台提交前校验返回账号异常，本次不发送写请求",
        )
        .with_next(NextStep::Fix {
            hint: "在平台确认账号状态后再试".to_string(),
        })),
        Err(err) if err.code() == ErrorCode::Captcha => {
            handle_challenge(
                ctx,
                platform,
                profile_id,
                course_keyword,
                course,
                item,
                prepared,
                args,
                Some(err),
            )
            .await
        }
        Err(err) => Err(err),
    }
}

#[allow(clippy::too_many_arguments)]
async fn send_first_attempt(
    ctx: &mut Context,
    platform: &Platform,
    profile_id: i64,
    course_keyword: &str,
    _course: &Course,
    _item: &HomeworkItem,
    prepared: &Prepared,
    _args: &HomeworkSubmitArgs,
) -> Result<WriteResult, KernelError> {
    let now = ctx.now();
    match reserve_new_or_active(ctx, profile_id, prepared, course_keyword, now)? {
        Reserve::Existing(intent) => {
            reconcile_known_intent(
                ctx,
                platform,
                profile_id,
                course_keyword,
                &prepared.target,
                prepared,
                intent,
            )
            .await
        }
        Reserve::Ready { run, owner } => {
            send_reserved(ctx, platform, profile_id, prepared, run, owner).await
        }
    }
}

enum Reserve {
    Existing(WriteIntent),
    Ready { run: Run, owner: String },
}

fn submit_input_digest(prepared: &Prepared) -> Result<String, KernelError> {
    input_digest(&serde_json::json!({
        "kind": "homework.submit",
        "business_key": prepared.business_key,
        "question_set_digest": prepared.question_set_digest,
    }))
    .map_err(KernelError::from)
}

pub(super) fn checkpoint_json(
    prepared: &Prepared,
    course_keyword: &str,
) -> Result<String, KernelError> {
    let value = serde_json::json!({
        "business_key": prepared.business_key,
        "answer_set_digest": prepared.answer_set_digest,
        "question_set_digest": prepared.question_set_digest,
        "target": prepared.target,
        "request": prepared.request,
        "course": course_keyword,
    });
    let raw = serde_json::to_string(&value)
        .map_err(|err| KernelError::internal(format!("checkpoint 序列化失败：{err}")))?;
    crate::kernel::runs::validate_checkpoint(&raw).map_err(KernelError::from)?;
    Ok(raw)
}

fn reserve_new_or_active(
    ctx: &mut Context,
    profile_id: i64,
    prepared: &Prepared,
    course_keyword: &str,
    now: i64,
) -> Result<Reserve, KernelError> {
    let input = submit_input_digest(prepared)?;
    let checkpoint = checkpoint_json(prepared, course_keyword)?;
    let tx = ctx.store.begin_immediate()?;
    let run = match find_active_run_in(&tx, profile_id, RunKind::Submit, &input)? {
        Some(existing) => {
            if existing.state != RunState::Running {
                return Err(KernelError::new(
                    ErrorCode::Conflict,
                    "同一答案已有等待中的提交 run，请先处理它",
                )
                .with_next(NextStep::Command {
                    command: vec!["run".to_string(), "resume".to_string(), existing.id],
                }));
            }
            existing
        }
        None => insert_run_in(
            &tx,
            &NewRun {
                id: crate::kernel::random_hex(16),
                profile_id,
                kind: RunKind::Submit,
                input_digest: input,
                checkpoint,
            },
            now,
        )?,
    };
    let owner = format!("{SUBMIT_OWNER_PREFIX}{}", run.id);
    let acquired = acquire_lease_in(
        &tx,
        &run.id,
        &owner,
        now.saturating_add(SUBMIT_LEASE_MS),
        now,
    )?;
    if !acquired {
        return Err(KernelError::new(
            ErrorCode::Conflict,
            "同一答案的提交 run 正在被另一个执行者处理",
        )
        .with_next(NextStep::Fix {
            hint: "稍后用 xxt run status 查看该 run 或运行 xxt run resume".to_string(),
        }));
    }
    let outcome = insert_in(
        &tx,
        &NewWriteIntent {
            profile_id,
            business_key: prepared.business_key.clone(),
            run_id: run.id.clone(),
            step_key: "submit".to_string(),
            request_digest: prepared.question_set_digest.clone(),
        },
        now,
    )?;
    if !outcome.created {
        tx.rollback()
            .map_err(crate::kernel::store::StoreError::from)?;
        return Ok(Reserve::Existing(outcome.intent));
    }
    let updated = run_in(&tx, &run.id)?.ok_or_else(|| KernelError::internal("run 在事务内消失"))?;
    tx.commit()
        .map_err(crate::kernel::store::StoreError::from)?;
    Ok(Reserve::Ready {
        run: updated,
        owner,
    })
}

fn ensure_challenge_run(
    ctx: &mut Context,
    profile_id: i64,
    prepared: &Prepared,
    course_keyword: &str,
    now: i64,
) -> Result<(Run, String), KernelError> {
    let input = submit_input_digest(prepared)?;
    let checkpoint = checkpoint_json(prepared, course_keyword)?;
    let tx = ctx.store.begin_immediate()?;
    let run = match find_active_run_in(&tx, profile_id, RunKind::Submit, &input)? {
        Some(existing) => existing,
        None => insert_run_in(
            &tx,
            &NewRun {
                id: crate::kernel::random_hex(16),
                profile_id,
                kind: RunKind::Submit,
                input_digest: input,
                checkpoint,
            },
            now,
        )?,
    };
    if run.state != RunState::Running {
        return Err(KernelError::new(
            ErrorCode::Conflict,
            "同一答案已有等待中的提交 run，请先处理它",
        )
        .with_next(NextStep::Command {
            command: vec!["run".to_string(), "resume".to_string(), run.id],
        }));
    }
    let owner = format!("{SUBMIT_OWNER_PREFIX}{}", run.id);
    let acquired = acquire_lease_in(
        &tx,
        &run.id,
        &owner,
        now.saturating_add(SUBMIT_LEASE_MS),
        now,
    )?;
    if !acquired {
        return Err(KernelError::new(
            ErrorCode::Conflict,
            "同一答案的提交 run 正在被另一个执行者处理",
        )
        .with_next(NextStep::Fix {
            hint: "稍后用 xxt run resume 查看该 run".to_string(),
        }));
    }
    let updated = run_in(&tx, &run.id)?.ok_or_else(|| KernelError::internal("run 在事务内消失"))?;
    tx.commit()
        .map_err(crate::kernel::store::StoreError::from)?;
    Ok((updated, owner))
}

fn reserve_on_run(
    ctx: &mut Context,
    profile_id: i64,
    prepared: &Prepared,
    run_id: &str,
    owner: &str,
    now: i64,
) -> Result<Reserve, KernelError> {
    let tx = ctx.store.begin_immediate()?;
    let run = run_in(&tx, run_id)?.ok_or_else(|| {
        KernelError::new(ErrorCode::NotFound, format!("找不到 submit run：{run_id}"))
    })?;
    if run.profile_id != profile_id || run.kind != RunKind::Submit || run.state != RunState::Running
    {
        return Err(KernelError::new(
            ErrorCode::Conflict,
            "submit run 当前不可发送写请求",
        ));
    }
    let lease_ok = run.lease_owner.as_deref() == Some(owner)
        && run.lease_until.is_some_and(|until| until > now);
    if !lease_ok {
        let renewed = renew_lease_in(&tx, run_id, owner, now.saturating_add(SUBMIT_LEASE_MS), now)?;
        if !renewed {
            let acquired =
                acquire_lease_in(&tx, run_id, owner, now.saturating_add(SUBMIT_LEASE_MS), now)?;
            if !acquired {
                return Err(KernelError::new(
                    ErrorCode::Conflict,
                    "submit run 租约已被其他执行者持有",
                ));
            }
        }
    }
    let outcome = insert_in(
        &tx,
        &NewWriteIntent {
            profile_id,
            business_key: prepared.business_key.clone(),
            run_id: run_id.to_string(),
            step_key: "submit".to_string(),
            request_digest: prepared.question_set_digest.clone(),
        },
        now,
    )?;
    if !outcome.created {
        tx.rollback()
            .map_err(crate::kernel::store::StoreError::from)?;
        return Ok(Reserve::Existing(outcome.intent));
    }
    let updated = run_in(&tx, run_id)?.ok_or_else(|| KernelError::internal("run 在事务内消失"))?;
    tx.commit()
        .map_err(crate::kernel::store::StoreError::from)?;
    Ok(Reserve::Ready {
        run: updated,
        owner: owner.to_string(),
    })
}

async fn send_reserved(
    ctx: &mut Context,
    platform: &Platform,
    profile_id: i64,
    prepared: &Prepared,
    run: Run,
    owner: String,
) -> Result<WriteResult, KernelError> {
    let submit_result = platform
        .homework_submit(&mut ctx.store, profile_id, prepared.form.clone())
        .await;
    let now = ctx.now();
    match submit_result {
        Ok(crate::proto::model::SubmitOutcome::Accepted) => finish_result(
            ctx,
            profile_id,
            &run.id,
            &owner,
            prepared,
            Finish {
                status: WriteStatus::Submitted,
                intent_state: WriteIntentState::Confirmed,
                verification: WriteVerificationState::Submitted,
                source: "platform:submit_accepted",
                run_state: RunState::Done,
                next: None,
                warnings: Vec::new(),
                challenge: None,
                response_intent: true,
            },
            now,
        ),
        Ok(crate::proto::model::SubmitOutcome::BackToTask { .. }) => finish_result(
            ctx,
            profile_id,
            &run.id,
            &owner,
            prepared,
            Finish {
                status: WriteStatus::Submitted,
                intent_state: WriteIntentState::Confirmed,
                verification: WriteVerificationState::Submitted,
                source: "platform:submit_back_to_task",
                run_state: RunState::Done,
                next: None,
                warnings: Vec::new(),
                challenge: None,
                response_intent: true,
            },
            now,
        ),
        Ok(crate::proto::model::SubmitOutcome::Rejected { msg }) => {
            if looks_already_submitted(&msg) {
                finish_result(
                    ctx,
                    profile_id,
                    &run.id,
                    &owner,
                    prepared,
                    Finish {
                        status: WriteStatus::AlreadySubmitted,
                        intent_state: WriteIntentState::Confirmed,
                        verification: WriteVerificationState::Submitted,
                        source: "platform:already_submitted",
                        run_state: RunState::Done,
                        next: None,
                        warnings: vec!["平台提示该作业已提交，未再次发出写请求".to_string()],
                        challenge: None,
                        response_intent: true,
                    },
                    now,
                )
            } else {
                finish_result(
                    ctx,
                    profile_id,
                    &run.id,
                    &owner,
                    prepared,
                    Finish {
                        status: WriteStatus::Rejected,
                        intent_state: WriteIntentState::Failed,
                        verification: WriteVerificationState::Rejected,
                        source: "platform:submit_rejected",
                        run_state: RunState::Failed,
                        next: Some(NextStep::Fix {
                            hint: "平台拒绝了提交；修正答案后重新运行 xxt homework submit"
                                .to_string(),
                        }),
                        warnings: vec!["平台拒绝了本次提交，结果未确认成功".to_string()],
                        challenge: None,
                        response_intent: true,
                    },
                    now,
                )
            }
        }
        Ok(crate::proto::model::SubmitOutcome::Uncertain { .. }) => finish_result(
            ctx,
            profile_id,
            &run.id,
            &owner,
            prepared,
            Finish {
                status: WriteStatus::Unknown,
                intent_state: WriteIntentState::Unknown,
                verification: WriteVerificationState::Unknown,
                source: "platform:submit_uncertain",
                run_state: RunState::Failed,
                next: Some(NextStep::Command {
                    command: vec!["run".to_string(), "resume".to_string(), run.id.clone()],
                }),
                warnings: vec!["提交响应不确定；不重放写请求，需只读回查".to_string()],
                challenge: None,
                response_intent: true,
            },
            now,
        ),
        Err(err) => {
            let code = err.code();
            let status = if code == ErrorCode::Unsupported {
                WriteStatus::Failed
            } else {
                WriteStatus::Unknown
            };
            let warnings = vec![format!(
                "提交请求未取得可判定响应（{}）；不重放写请求，需只读回查",
                code.as_str()
            )];
            finish_result(
                ctx,
                profile_id,
                &run.id,
                &owner,
                prepared,
                Finish {
                    status,
                    intent_state: if status == WriteStatus::Failed {
                        WriteIntentState::Failed
                    } else {
                        WriteIntentState::Unknown
                    },
                    verification: WriteVerificationState::Unknown,
                    source: "platform:submit_error",
                    run_state: RunState::Failed,
                    next: Some(NextStep::Command {
                        command: vec!["run".to_string(), "resume".to_string(), run.id.clone()],
                    }),
                    warnings,
                    challenge: None,
                    response_intent: true,
                },
                now,
            )
        }
    }
}

fn looks_already_submitted(msg: &str) -> bool {
    ["已提交", "已经提交", "已交", "已完成", "已批阅"]
        .iter()
        .any(|mark| msg.contains(mark))
}

struct Finish<'a> {
    status: WriteStatus,
    intent_state: WriteIntentState,
    verification: WriteVerificationState,
    source: &'a str,
    run_state: RunState,
    next: Option<NextStep>,
    warnings: Vec<String>,
    challenge: Option<xxt_core::contract::v2::ChallengeResponse>,
    response_intent: bool,
}

#[allow(clippy::too_many_arguments)]
fn finish_result(
    ctx: &mut Context,
    profile_id: i64,
    run_id: &str,
    owner: &str,
    prepared: &Prepared,
    finish: Finish<'_>,
    now: i64,
) -> Result<WriteResult, KernelError> {
    let tx = ctx.store.begin_immediate()?;
    let run = run_in(&tx, run_id)?.ok_or_else(|| {
        KernelError::new(ErrorCode::NotFound, format!("找不到 submit run：{run_id}"))
    })?;
    if run.profile_id != profile_id || run.kind != RunKind::Submit || run.state != RunState::Running
    {
        return Err(KernelError::new(
            ErrorCode::Conflict,
            "submit run 当前状态不允许写入终态结果",
        ));
    }
    let event_payload = if finish.run_state == RunState::Done {
        EventPayload::RunDone(RunEventData {
            next: finish.next.clone(),
        })
    } else {
        EventPayload::RunFailed(RunEventData {
            next: finish.next.clone(),
        })
    };
    let event = events::append_in_tx(
        &tx,
        profile_id,
        Some(run_id),
        &event_payload,
        &ctx.config.notify,
        now,
    )
    .map_err(KernelError::from)?;
    let response_ref = format!(
        "submit:{}:{}:{}",
        finish.source,
        status_label(finish.status),
        run_id
    );
    let response_ref = sha256_hex(response_ref.as_bytes());
    let result = WriteResult {
        schema_version: WriteResultVersion,
        run_id: run_id.to_string(),
        target: prepared.target.clone(),
        business_key: prepared.business_key.clone(),
        answer_set_digest: prepared.answer_set_digest.clone(),
        status: finish.status,
        verification: WriteVerification {
            state: finish.verification,
            source: finish.source.to_string(),
        },
        write_intent_state: intent_view(finish.intent_state),
        request: prepared.request.clone(),
        challenge: finish.challenge,
        events_cursor: event.seq,
        updated_at: now,
        next: finish.next.clone(),
        warnings: finish.warnings.clone(),
    };
    let result_json = serialize_result(&result)?;
    let attempts = if finish.run_state == RunState::Failed {
        run.attempts.saturating_add(1)
    } else {
        run.attempts
    };
    let update = RunUpdate {
        state: finish.run_state,
        waiting_reason: None,
        not_before: None,
        checkpoint: &run.checkpoint,
        result: Some(result_json.as_str()),
        attempts,
        lease_owner: None,
        lease_until: None,
    };
    let changed = update_run_if_leased_in(&tx, run_id, RunState::Running, owner, &update, now)?;
    if !changed {
        return Err(KernelError::new(
            ErrorCode::WriteUnknown,
            "submit run 租约已失效；结果未落库，请用 run resume 只读回查",
        ));
    }
    if finish.response_intent {
        let intent = crate::kernel::store::write_intents::load_for_run_in(&tx, profile_id, run_id)?
            .ok_or_else(|| {
                KernelError::new(
                    ErrorCode::WriteUnknown,
                    "submit run 缺少写意图记录，请用 run resume 只读回查",
                )
            })?;
        resolve_reconcile_in(
            &tx,
            profile_id,
            &intent.business_key,
            finish.intent_state,
            Some(&response_ref),
            now,
        )?;
    }
    tx.commit()
        .map_err(crate::kernel::store::StoreError::from)?;
    crate::kernel::events::notify_event_written();
    Ok(result)
}

fn status_label(status: WriteStatus) -> &'static str {
    match status {
        WriteStatus::Submitted => "submitted",
        WriteStatus::AlreadySubmitted => "already_submitted",
        WriteStatus::Rejected => "rejected",
        WriteStatus::Unknown => "unknown",
        WriteStatus::ChallengeRequired => "challenge_required",
        WriteStatus::Failed => "failed",
    }
}

fn intent_view(state: WriteIntentState) -> WriteIntentStateView {
    match state {
        WriteIntentState::Intent => WriteIntentStateView::Intent,
        WriteIntentState::Confirmed => WriteIntentStateView::Confirmed,
        WriteIntentState::Unknown => WriteIntentStateView::Unknown,
        WriteIntentState::Failed => WriteIntentStateView::Failed,
    }
}

#[allow(clippy::too_many_arguments)]
async fn handle_challenge(
    ctx: &mut Context,
    platform: &Platform,
    profile_id: i64,
    course_keyword: &str,
    course: &Course,
    item: &HomeworkItem,
    prepared: Prepared,
    args: &HomeworkSubmitArgs,
    validation_error: Option<KernelError>,
) -> Result<WriteResult, KernelError> {
    let now = ctx.now();
    let (run, owner) = ensure_challenge_run(ctx, profile_id, &prepared, course_keyword, now)?;
    let mut current = prepared;
    let mut initial_warning = validation_error.map(|err| {
        format!(
            "平台校验遇到挑战（{}）；挑战未通过前不发送写请求",
            err.code().as_str()
        )
    });
    for _round in 0..MAX_IN_CALL_ROUNDS {
        let now = ctx.now();
        let challenge = match create_work_challenge(ctx, profile_id, &run.id, &current, course, now)
        {
            Ok(challenge) => challenge,
            Err(err) => {
                let _ = finalize_handoff(
                    ctx,
                    profile_id,
                    &run.id,
                    &owner,
                    &current,
                    None,
                    course_keyword,
                    vec![format!("创建挑战失败：{}", err.code().as_str())],
                    now,
                );
                return Err(err);
            }
        };
        let claimed = {
            let services = ctx.require_services()?;
            let mut challenges = Challenges::new(&mut ctx.store, &services.secrets);
            challenges.claim(&challenge.id, SOLVER_NAME, now)?
        };
        let cas = Cas::new(ctx.temp.clone());
        let outcome = ctx.require_services()?.solvers.solve(&claimed, &cas).await;
        match outcome {
            crate::kernel::solver::SolveOutcome::Agent { .. } => {
                let updated = release_and_get(ctx, &challenge.id, now)?;
                let mut warnings = Vec::new();
                if let Some(warning) = initial_warning.take() {
                    warnings.push(warning);
                }
                warnings.push(
                    "验证码挑战已交接；提交 run 置为 failed，可重试，next 为同一答案重跑"
                        .to_string(),
                );
                return finalize_handoff(
                    ctx,
                    profile_id,
                    &run.id,
                    &owner,
                    &current,
                    Some(updated),
                    course_keyword,
                    warnings,
                    now,
                );
            }
            crate::kernel::solver::SolveOutcome::Answered { answer, .. } => {
                let Some(answer_text) = solver_answer_text(&answer.answer) else {
                    let updated = reject_and_get(ctx, &challenge.id, now)?;
                    return finalize_handoff(
                        ctx,
                        profile_id,
                        &run.id,
                        &owner,
                        &current,
                        Some(updated),
                        course_keyword,
                        vec!["验证码答案形状不符合平台协议要求，未重放旧请求".to_string()],
                        now,
                    );
                };
                let verify = platform
                    .homework_verify_code(
                        &mut ctx.store,
                        profile_id,
                        current.form.clone(),
                        answer_text,
                    )
                    .await;
                match verify {
                    Ok(outcome) if outcome.verified => {
                        complete_challenge(ctx, &challenge.id, now)?;
                        let refreshed = match prepare_submit(
                            platform,
                            &mut ctx.store,
                            profile_id,
                            course,
                            item,
                            current.target.index,
                            &args.answers,
                        )
                        .await
                        {
                            Ok(prepared) => prepared,
                            Err(err) => {
                                let _ = finalize_handoff(
                                    ctx,
                                    profile_id,
                                    &run.id,
                                    &owner,
                                    &current,
                                    None,
                                    course_keyword,
                                    vec!["验证码已通过但重新规划失败，未重放旧请求".to_string()],
                                    ctx.now(),
                                );
                                return Err(err);
                            }
                        };
                        let mut refreshed = refreshed;
                        if let Some(enc) = outcome.enc.as_deref() {
                            if !enc.trim().is_empty() {
                                refreshed.form.set_work_times_enc(enc.trim());
                            }
                        }
                        let validation = platform
                            .homework_validate(&mut ctx.store, profile_id, refreshed.form.clone())
                            .await;
                        let next_now = ctx.now();
                        match validation {
                            Ok(crate::proto::model::ValidationStatus::Ok)
                            | Ok(crate::proto::model::ValidationStatus::Warning)
                            | Ok(crate::proto::model::ValidationStatus::Skipped) => {
                                match reserve_on_run(
                                    ctx, profile_id, &refreshed, &run.id, &owner, next_now,
                                )? {
                                    Reserve::Existing(intent) => {
                                        return reconcile_known_intent(
                                            ctx,
                                            platform,
                                            profile_id,
                                            course_keyword,
                                            &refreshed.target,
                                            &refreshed,
                                            intent,
                                        )
                                        .await;
                                    }
                                    Reserve::Ready { run, owner } => {
                                        return send_reserved(
                                            ctx, platform, profile_id, &refreshed, run, owner,
                                        )
                                        .await;
                                    }
                                }
                            }
                            Ok(crate::proto::model::ValidationStatus::NeedCaptcha) => {
                                current = refreshed;
                                initial_warning = Some(
                                    "验证码已通过，但重新校验后平台再次要求验证；这不能证明未写入，继续按写意图处理"
                                        .to_string(),
                                );
                                continue;
                            }
                            Ok(crate::proto::model::ValidationStatus::AccountAbnormal) => {
                                let _ = finalize_handoff(
                                    ctx,
                                    profile_id,
                                    &run.id,
                                    &owner,
                                    &refreshed,
                                    None,
                                    course_keyword,
                                    vec!["重新校验返回账号异常，未重放旧请求".to_string()],
                                    next_now,
                                );
                                return Err(KernelError::new(
                                    ErrorCode::ValidationFailed,
                                    "平台重新校验返回账号异常",
                                ));
                            }
                            Err(err) if err.code() == ErrorCode::Captcha => {
                                current = refreshed;
                                initial_warning = Some(
                                    "验证码已通过，但重新校验再次返回挑战；未重放旧请求"
                                        .to_string(),
                                );
                                continue;
                            }
                            Err(err) => {
                                let _ = finalize_handoff(
                                    ctx,
                                    profile_id,
                                    &run.id,
                                    &owner,
                                    &refreshed,
                                    None,
                                    course_keyword,
                                    vec!["验证码已通过但重新校验失败，未重放旧请求".to_string()],
                                    next_now,
                                );
                                return Err(err);
                            }
                        }
                    }
                    Ok(_) => {
                        let updated = reject_and_get(ctx, &challenge.id, now)?;
                        return finalize_handoff(
                            ctx,
                            profile_id,
                            &run.id,
                            &owner,
                            &current,
                            Some(updated),
                            course_keyword,
                            vec!["验证码答案未通过平台校验，未重放旧请求".to_string()],
                            ctx.now(),
                        );
                    }
                    Err(err) => {
                        let updated = release_and_get(ctx, &challenge.id, now)?;
                        return finalize_handoff(
                            ctx,
                            profile_id,
                            &run.id,
                            &owner,
                            &current,
                            Some(updated),
                            course_keyword,
                            vec![format!(
                                "验证码校验请求失败（{}），未重放旧请求",
                                err.code().as_str()
                            )],
                            ctx.now(),
                        );
                    }
                }
            }
        }
    }
    let updated = current_challenge_for_run(ctx, &run.id, profile_id)?;
    let warnings = initial_warning
        .into_iter()
        .chain(std::iter::once(
            "调用内多轮验证码仍未通过，提交 run 置为 failed，未重放旧请求".to_string(),
        ))
        .collect();
    finalize_handoff(
        ctx,
        profile_id,
        &run.id,
        &owner,
        &current,
        updated,
        course_keyword,
        warnings,
        ctx.now(),
    )
}

fn solver_answer_text(value: &serde_json::Value) -> Option<String> {
    let text = value.as_str()?.trim();
    if text.is_empty() || text.chars().count() > 8 {
        return None;
    }
    if text.chars().any(char::is_control) {
        return None;
    }
    Some(text.to_string())
}

fn create_work_challenge(
    ctx: &mut Context,
    profile_id: i64,
    run_id: &str,
    prepared: &Prepared,
    course: &Course,
    now: i64,
) -> Result<Challenge, KernelError> {
    let form = &prepared.form;
    let target = &prepared.target;
    let course_id = form
        .field("courseId")
        .map(str::to_owned)
        .unwrap_or_else(|| target.course_id.clone());
    let class_id = form
        .field("classId")
        .map(str::to_owned)
        .unwrap_or_else(|| target.class_id.clone());
    let cpi = form
        .field("cpi")
        .map(str::to_owned)
        .unwrap_or_else(|| course.cpi.clone());
    let work_relation_id = form
        .field("workRelationId")
        .map(str::to_owned)
        .unwrap_or_else(|| target.work_id.clone());
    let work_answer_id = form
        .field("workAnswerId")
        .map(str::to_owned)
        .unwrap_or_else(|| target.work_id.clone());
    let payload = ChallengePayload {
        prompt: Some("请完成平台图形验证码；通过后按同一答案重新运行 homework submit".to_string()),
        context: Some(serde_json::json!({
            "courseId": course_id,
            "classId": class_id,
            "cpi": cpi,
            "workRelationId": work_relation_id,
            "workAnswerId": work_answer_id,
        })),
        assets: Vec::new(),
    };
    let services = ctx.require_services()?;
    let mut challenges = Challenges::new(&mut ctx.store, &services.secrets);
    let challenge = challenges.create(
        NewChallenge {
            profile_id: Some(profile_id),
            run_id: Some(run_id.to_string()),
            purpose: ChallengePurpose::Platform,
            kind: "image".to_string(),
            scope: format!("{CHALLENGE_SCOPE_PREFIX}:{}", target.work_id),
            payload,
            context: None,
            expires_at: now.saturating_add(CHALLENGE_TTL_MS),
        },
        now,
    )?;
    let next = Some(NextStep::Command {
        command: vec![
            "captcha".to_string(),
            "answer".to_string(),
            challenge.id.clone(),
        ],
    });
    events::append(
        &mut ctx.store,
        profile_id,
        Some(run_id),
        &EventPayload::ChallengePending(ChallengePendingData {
            challenge_id: challenge.id.clone(),
            purpose: ChallengePurpose::Platform,
            kind: challenge.kind.clone(),
            expires_at: challenge.expires_at,
            next: next.clone(),
        }),
        &ctx.config.notify,
        now,
    )
    .map_err(KernelError::from)?;
    Ok(challenge)
}

fn release_and_get(
    ctx: &mut Context,
    challenge_id: &str,
    now: i64,
) -> Result<Challenge, KernelError> {
    let services = ctx.require_services()?;
    let secrets = std::sync::Arc::clone(&services.secrets);
    let mut challenges = Challenges::new(&mut ctx.store, &secrets);
    challenges.release_lease(challenge_id, SOLVER_NAME, now)?;
    challenges.get(challenge_id)?.ok_or_else(|| {
        KernelError::new(
            ErrorCode::NotFound,
            format!("找不到 challenge：{challenge_id}"),
        )
    })
}

fn reject_and_get(
    ctx: &mut Context,
    challenge_id: &str,
    now: i64,
) -> Result<Challenge, KernelError> {
    let services = ctx.require_services()?;
    let secrets = std::sync::Arc::clone(&services.secrets);
    let mut challenges = Challenges::new(&mut ctx.store, &secrets);
    challenges.reject(challenge_id, SOLVER_NAME, now, DEFAULT_MAX_ATTEMPTS)?;
    challenges.get(challenge_id)?.ok_or_else(|| {
        KernelError::new(
            ErrorCode::NotFound,
            format!("找不到 challenge：{challenge_id}"),
        )
    })
}

fn complete_challenge(ctx: &mut Context, challenge_id: &str, now: i64) -> Result<(), KernelError> {
    let services = ctx.require_services()?;
    let secrets = std::sync::Arc::clone(&services.secrets);
    let mut challenges = Challenges::new(&mut ctx.store, &secrets);
    challenges.complete(challenge_id, SOLVER_NAME, now)?;
    Ok(())
}

fn current_challenge_for_run(
    ctx: &mut Context,
    run_id: &str,
    profile_id: i64,
) -> Result<Option<Challenge>, KernelError> {
    let now = ctx.now();
    let services = ctx.require_services()?;
    let secrets = std::sync::Arc::clone(&services.secrets);
    let challenges = Challenges::new(&mut ctx.store, &secrets);
    let open = challenges.list_open(Some(profile_id), Some(run_id), now)?;
    Ok(open.into_iter().next())
}

fn rerun_next(course_keyword: &str, index: u32) -> NextStep {
    NextStep::Command {
        command: vec![
            "homework".to_string(),
            "submit".to_string(),
            course_keyword.to_string(),
            index.to_string(),
            "--yes".to_string(),
        ],
    }
}

#[allow(clippy::too_many_arguments)]
fn finalize_handoff(
    ctx: &mut Context,
    profile_id: i64,
    run_id: &str,
    owner: &str,
    prepared: &Prepared,
    challenge: Option<Challenge>,
    course_keyword: &str,
    warnings: Vec<String>,
    now: i64,
) -> Result<WriteResult, KernelError> {
    let rerun = rerun_next(course_keyword, prepared.target.index);
    let challenge_response = challenge.map(|value| value.to_response(rerun.clone()));
    let tx = ctx.store.begin_immediate()?;
    let run = run_in(&tx, run_id)?.ok_or_else(|| {
        KernelError::new(ErrorCode::NotFound, format!("找不到 submit run：{run_id}"))
    })?;
    if run.profile_id != profile_id || run.kind != RunKind::Submit || run.state != RunState::Running
    {
        return Err(KernelError::new(
            ErrorCode::Conflict,
            "submit run 当前状态不允许写入失败结果",
        ));
    }
    let payload = EventPayload::RunFailed(RunEventData {
        next: Some(rerun.clone()),
    });
    let event = events::append_in_tx(
        &tx,
        profile_id,
        Some(run_id),
        &payload,
        &ctx.config.notify,
        now,
    )
    .map_err(KernelError::from)?;
    let result = WriteResult {
        schema_version: WriteResultVersion,
        run_id: run_id.to_string(),
        target: prepared.target.clone(),
        business_key: prepared.business_key.clone(),
        answer_set_digest: prepared.answer_set_digest.clone(),
        status: WriteStatus::ChallengeRequired,
        verification: WriteVerification {
            state: WriteVerificationState::Pending,
            source: "platform:challenge_pending".to_string(),
        },
        write_intent_state: WriteIntentStateView::Intent,
        request: prepared.request.clone(),
        challenge: challenge_response,
        events_cursor: event.seq,
        updated_at: now,
        next: Some(rerun),
        warnings,
    };
    let result_json = serialize_result(&result)?;
    let update = RunUpdate {
        state: RunState::Failed,
        waiting_reason: None,
        not_before: None,
        checkpoint: &run.checkpoint,
        result: Some(result_json.as_str()),
        attempts: run.attempts.saturating_add(1),
        lease_owner: None,
        lease_until: None,
    };
    let changed = update_run_if_leased_in(&tx, run_id, RunState::Running, owner, &update, now)?;
    if !changed {
        return Err(KernelError::new(
            ErrorCode::Conflict,
            "submit run 租约已失效，无法记录挑战失败状态",
        ));
    }
    tx.commit()
        .map_err(crate::kernel::store::StoreError::from)?;
    crate::kernel::events::notify_event_written();
    Ok(result)
}

/// 对已存在的写意图做只读处理：confirmed 直接返回原结果；其它状态不发写请求。
#[allow(clippy::too_many_arguments)]
pub(super) async fn reconcile_existing_intent(
    ctx: &mut Context,
    platform: &Platform,
    profile_id: i64,
    course_keyword: &str,
    _course: &Course,
    _index: u32,
    _business_key: &str,
    _answer_digest: &str,
    intent: WriteIntent,
) -> Result<WriteResult, KernelError> {
    if let Some(result) = stored_result_if_confirmed(ctx, &intent)? {
        return Ok(result);
    }
    let run = ctx
        .store
        .run_for_profile(profile_id, &intent.run_id)?
        .ok_or_else(|| {
            KernelError::new(
                ErrorCode::NotFound,
                format!("找不到 submit run：{}", intent.run_id),
            )
        })?;
    let prepared = prepared_from_checkpoint(&run)?;
    let course_keyword_text = checkpoint_course(&run).unwrap_or_else(|| course_keyword.to_string());
    reconcile_known_intent(
        ctx,
        platform,
        profile_id,
        &course_keyword_text,
        &prepared.target,
        &prepared,
        intent,
    )
    .await
}

fn stored_result_if_confirmed(
    ctx: &Context,
    intent: &WriteIntent,
) -> Result<Option<WriteResult>, KernelError> {
    if intent.state != WriteIntentState::Confirmed {
        return Ok(None);
    }
    let Some(run) = ctx.store.run(&intent.run_id)? else {
        return Ok(None);
    };
    let Some(raw) = run.result.as_deref() else {
        return Ok(None);
    };
    let result: WriteResult = serde_json::from_str(raw)
        .map_err(|err| KernelError::internal(format!("submit run 结果无法解析：{err}")))?;
    Ok(Some(result))
}

fn prepared_from_checkpoint(run: &Run) -> Result<Prepared, KernelError> {
    let checkpoint = checkpoint_fields(run)?;
    let target = checkpoint
        .get("target")
        .and_then(|value| serde_json::from_value::<WriteTarget>(value.clone()).ok())
        .ok_or_else(|| {
            KernelError::new(ErrorCode::Internal, "submit run checkpoint 缺少目标信息")
        })?;
    let request = checkpoint
        .get("request")
        .and_then(|value| serde_json::from_value(value.clone()).ok())
        .unwrap_or_else(|| request_summary_from_path("/work/addStudentWorkNewWeb", 0));
    let business_key = checkpoint
        .get("business_key")
        .and_then(|value| value.as_str())
        .ok_or_else(|| {
            KernelError::new(
                ErrorCode::Internal,
                "submit run checkpoint 缺少 business_key",
            )
        })?
        .to_string();
    let answer_set_digest = checkpoint
        .get("answer_set_digest")
        .and_then(|value| value.as_str())
        .unwrap_or_default()
        .to_string();
    let question_set_digest = checkpoint
        .get("question_set_digest")
        .and_then(|value| value.as_str())
        .unwrap_or_default()
        .to_string();
    Ok(Prepared {
        target,
        business_key,
        answer_set_digest,
        question_set_digest,
        questions: Vec::new(),
        request,
        form: crate::proto::model::SubmitForm {
            action_url: String::new(),
            fields: Vec::new(),
            work_times_enc: String::new(),
            page_enc: String::new(),
            slots: Vec::new(),
        },
    })
}

fn checkpoint_course(run: &Run) -> Option<String> {
    let checkpoint = checkpoint_fields(run).ok()?;
    checkpoint
        .get("course")
        .and_then(|value| value.as_str())
        .map(str::to_owned)
}

fn checkpoint_fields(run: &Run) -> Result<serde_json::Map<String, serde_json::Value>, KernelError> {
    let value: serde_json::Value = serde_json::from_str(&run.checkpoint).map_err(|err| {
        KernelError::new(ErrorCode::Internal, format!("checkpoint 无法解析：{err}"))
    })?;
    value
        .as_object()
        .cloned()
        .ok_or_else(|| KernelError::new(ErrorCode::Internal, "checkpoint 不是 JSON 对象"))
}

async fn reconcile_known_intent(
    ctx: &mut Context,
    platform: &Platform,
    profile_id: i64,
    course_keyword: &str,
    target: &WriteTarget,
    prepared: &Prepared,
    intent: WriteIntent,
) -> Result<WriteResult, KernelError> {
    if let Some(result) = stored_result_if_confirmed(ctx, &intent)? {
        return Ok(result);
    }
    if intent.state == WriteIntentState::Failed {
        if let Some(run) = ctx.store.run(&intent.run_id)? {
            if let Some(raw) = run.result.as_deref() {
                if let Ok(result) = serde_json::from_str::<WriteResult>(raw) {
                    return Ok(result);
                }
            }
        }
    }
    let now = ctx.now();
    let verdict =
        readonly_verify(platform, &mut ctx.store, profile_id, course_keyword, target).await;
    let (verdict, source) = match verdict {
        Ok((verdict, source)) => (verdict, source),
        Err(_) => (ReadonlyVerdict::Pending, "readonly:unavailable".to_string()),
    };
    let run = ctx
        .store
        .run_for_profile(profile_id, &intent.run_id)?
        .ok_or_else(|| {
            KernelError::new(
                ErrorCode::NotFound,
                format!("找不到 submit run：{}", intent.run_id),
            )
        })?;
    match (intent.state, verdict) {
        (
            WriteIntentState::Unknown | WriteIntentState::Intent | WriteIntentState::Confirmed,
            ReadonlyVerdict::Submitted,
        ) => confirm_reconciled(ctx, profile_id, &run, prepared, &intent, &source, now),
        (WriteIntentState::Unknown | WriteIntentState::Intent, ReadonlyVerdict::Pending) => {
            unknown_reconciled(ctx, profile_id, &run, prepared, &intent, &source, now)
        }
        (WriteIntentState::Failed, ReadonlyVerdict::Pending | ReadonlyVerdict::Submitted) => {
            // 已拒绝的意图直接返回失败结果，不因列表状态变化而改判。
            if let Some(raw) = run.result.as_deref() {
                if let Ok(result) = serde_json::from_str::<WriteResult>(raw) {
                    return Ok(result);
                }
            }
            Ok(WriteResult {
                schema_version: WriteResultVersion,
                run_id: run.id,
                target: prepared.target.clone(),
                business_key: prepared.business_key.clone(),
                answer_set_digest: prepared.answer_set_digest.clone(),
                status: WriteStatus::Rejected,
                verification: WriteVerification {
                    state: WriteVerificationState::Rejected,
                    source: "platform:submit_rejected".to_string(),
                },
                write_intent_state: WriteIntentStateView::Failed,
                request: prepared.request.clone(),
                challenge: None,
                events_cursor: crate::kernel::events::latest_seq(&ctx.store, profile_id)
                    .map_err(KernelError::from)?,
                updated_at: now,
                next: Some(NextStep::Fix {
                    hint: "修正答案后重新运行 xxt homework submit".to_string(),
                }),
                warnings: vec!["平台曾拒绝该提交，未重放写请求".to_string()],
            })
        }
        (WriteIntentState::Confirmed, ReadonlyVerdict::Pending) => {
            // confirmed 必须有可返回的原结果；无法恢复时仍不发写请求。
            if let Some(raw) = run.result.as_deref() {
                if let Ok(result) = serde_json::from_str::<WriteResult>(raw) {
                    return Ok(result);
                }
            }
            Ok(WriteResult {
                schema_version: WriteResultVersion,
                run_id: run.id,
                target: prepared.target.clone(),
                business_key: prepared.business_key.clone(),
                answer_set_digest: prepared.answer_set_digest.clone(),
                status: WriteStatus::AlreadySubmitted,
                verification: WriteVerification {
                    state: WriteVerificationState::Submitted,
                    source: "write_intent:confirmed".to_string(),
                },
                write_intent_state: WriteIntentStateView::Confirmed,
                request: prepared.request.clone(),
                challenge: None,
                events_cursor: crate::kernel::events::latest_seq(&ctx.store, profile_id)
                    .map_err(KernelError::from)?,
                updated_at: now,
                next: None,
                warnings: vec!["业务键已确认提交，未再次发出写请求".to_string()],
            })
        }
    }
}

fn confirm_reconciled(
    ctx: &mut Context,
    profile_id: i64,
    run: &Run,
    prepared: &Prepared,
    intent: &WriteIntent,
    source: &str,
    now: i64,
) -> Result<WriteResult, KernelError> {
    if run.state == RunState::Done {
        if let Some(raw) = run.result.as_deref() {
            if let Ok(result) = serde_json::from_str::<WriteResult>(raw) {
                return Ok(result);
            }
        }
    }
    let tx = ctx.store.begin_immediate()?;
    let current = run_for_profile_in(&tx, profile_id, &run.id)?.ok_or_else(|| {
        KernelError::new(
            ErrorCode::NotFound,
            format!("找不到 submit run：{}", run.id),
        )
    })?;
    let response_ref = sha256_hex(format!("reconcile:{}:{}", current.id, source).as_bytes());
    let payload = EventPayload::RunDone(RunEventData { next: None });
    let event = events::append_in_tx(
        &tx,
        profile_id,
        Some(&current.id),
        &payload,
        &ctx.config.notify,
        now,
    )
    .map_err(KernelError::from)?;
    let result = WriteResult {
        schema_version: WriteResultVersion,
        run_id: current.id.clone(),
        target: prepared.target.clone(),
        business_key: prepared.business_key.clone(),
        answer_set_digest: prepared.answer_set_digest.clone(),
        status: WriteStatus::AlreadySubmitted,
        verification: WriteVerification {
            state: WriteVerificationState::Submitted,
            source: source.to_string(),
        },
        write_intent_state: WriteIntentStateView::Confirmed,
        request: prepared.request.clone(),
        challenge: None,
        events_cursor: event.seq,
        updated_at: now,
        next: None,
        warnings: vec!["只读回查确认已提交，未重放写请求".to_string()],
    };
    let result_json = serialize_result(&result)?;
    let checkpoint = if prepared.form.fields.is_empty() {
        current.checkpoint.clone()
    } else {
        checkpoint_json(prepared, source).unwrap_or_else(|_| current.checkpoint.clone())
    };
    let update = RunUpdate {
        state: RunState::Done,
        waiting_reason: None,
        not_before: None,
        checkpoint: &checkpoint,
        result: Some(result_json.as_str()),
        attempts: current.attempts,
        lease_owner: None,
        lease_until: None,
    };
    let changed = if current.state == RunState::Running {
        let owner = current.lease_owner.as_deref().unwrap_or("");
        update_run_if_leased_in(&tx, &current.id, RunState::Running, owner, &update, now)?
    } else {
        update_run_if_state_in(&tx, &current.id, current.state, &update, now)?
    };
    if !changed {
        return Err(KernelError::new(
            ErrorCode::Conflict,
            "submit run 状态已变化，请稍后重试只读回查",
        ));
    }
    if intent.state != WriteIntentState::Confirmed {
        resolve_reconcile_in(
            &tx,
            profile_id,
            &intent.business_key,
            WriteIntentState::Confirmed,
            Some(&response_ref),
            now,
        )?;
    }
    tx.commit()
        .map_err(crate::kernel::store::StoreError::from)?;
    crate::kernel::events::notify_event_written();
    Ok(result)
}

fn unknown_reconciled(
    ctx: &mut Context,
    profile_id: i64,
    run: &Run,
    prepared: &Prepared,
    intent: &WriteIntent,
    source: &str,
    now: i64,
) -> Result<WriteResult, KernelError> {
    if let Some(raw) = run.result.as_deref() {
        if run.state == RunState::Failed {
            if let Ok(result) = serde_json::from_str::<WriteResult>(raw) {
                if result.status == WriteStatus::Unknown {
                    return Ok(result);
                }
            }
        }
    }
    let next = NextStep::Command {
        command: vec!["run".to_string(), "resume".to_string(), run.id.clone()],
    };
    let tx = ctx.store.begin_immediate()?;
    let current = run_for_profile_in(&tx, profile_id, &run.id)?.ok_or_else(|| {
        KernelError::new(
            ErrorCode::NotFound,
            format!("找不到 submit run：{}", run.id),
        )
    })?;
    let payload = EventPayload::RunFailed(RunEventData {
        next: Some(next.clone()),
    });
    let event = events::append_in_tx(
        &tx,
        profile_id,
        Some(&current.id),
        &payload,
        &ctx.config.notify,
        now,
    )
    .map_err(KernelError::from)?;
    let response_ref = sha256_hex(format!("unknown:{}:{}", current.id, source).as_bytes());
    let result = WriteResult {
        schema_version: WriteResultVersion,
        run_id: current.id.clone(),
        target: prepared.target.clone(),
        business_key: prepared.business_key.clone(),
        answer_set_digest: prepared.answer_set_digest.clone(),
        status: WriteStatus::Unknown,
        verification: WriteVerification {
            state: WriteVerificationState::Unknown,
            source: source.to_string(),
        },
        write_intent_state: WriteIntentStateView::Unknown,
        request: prepared.request.clone(),
        challenge: None,
        events_cursor: event.seq,
        updated_at: now,
        next: Some(next),
        warnings: vec!["只读回查未确认提交；不重放写请求".to_string()],
    };
    let result_json = serialize_result(&result)?;
    let update = RunUpdate {
        state: RunState::Failed,
        waiting_reason: None,
        not_before: None,
        checkpoint: &current.checkpoint,
        result: Some(result_json.as_str()),
        attempts: current.attempts.saturating_add(1),
        lease_owner: None,
        lease_until: None,
    };
    let changed = if current.state == RunState::Running {
        let owner = current.lease_owner.as_deref().unwrap_or("");
        update_run_if_leased_in(&tx, &current.id, RunState::Running, owner, &update, now)?
    } else {
        update_run_if_state_in(&tx, &current.id, current.state, &update, now)?
    };
    if !changed {
        return Err(KernelError::new(
            ErrorCode::Conflict,
            "submit run 状态已变化，请稍后重试只读回查",
        ));
    }
    if intent.state == WriteIntentState::Intent {
        resolve_reconcile_in(
            &tx,
            profile_id,
            &intent.business_key,
            WriteIntentState::Unknown,
            Some(&response_ref),
            now,
        )?;
    }
    tx.commit()
        .map_err(crate::kernel::store::StoreError::from)?;
    crate::kernel::events::notify_event_written();
    Ok(result)
}

/// 对外暴露的只读回查：`run resume` 对 submit run 走这里，不发任何写请求。
///
/// - 已 `confirmed`：返回原结果；
/// - `intent`/`unknown`：只读查作业列表，确认已提交则推进 `confirmed` + `done`，
///   否则保持 `unknown`/`failed`，不重放原 POST；
/// - 挑战交接导致的 `failed` 且无写意图：返回 `Conflict`，提示用同一答案重跑。
pub async fn resume_submit_run(
    ctx: &mut Context,
    run_id: &str,
) -> Result<WriteResult, KernelError> {
    let profile_id = ctx
        .profile_id()
        .ok_or_else(|| KernelError::profile_required("run.resume"))?;
    resume_submit_run_for_profile(ctx, profile_id, run_id).await
}

/// 同 [`resume_submit_run`]，但允许调用方显式给出 profile（供 `run.resume` 或测试调用）。
pub async fn resume_submit_run_for_profile(
    ctx: &mut Context,
    profile_id: i64,
    run_id: &str,
) -> Result<WriteResult, KernelError> {
    let run = ctx
        .store
        .run_for_profile(profile_id, run_id)?
        .ok_or_else(|| {
            KernelError::new(ErrorCode::NotFound, format!("找不到 submit run：{run_id}"))
        })?;
    if run.kind != RunKind::Submit {
        return Err(KernelError::invalid_args("该 run 不是 submit run"));
    }
    let ctx_services = ctx.require_services()?;
    let platform = std::sync::Arc::clone(&ctx_services.platform);
    let checkpoint = checkpoint_fields(&run)?;
    let target = checkpoint
        .get("target")
        .and_then(|value| serde_json::from_value::<WriteTarget>(value.clone()).ok());
    let business_key = checkpoint
        .get("business_key")
        .and_then(|value| value.as_str())
        .map(str::to_owned);
    let answer_digest = checkpoint
        .get("answer_set_digest")
        .and_then(|value| value.as_str())
        .map(str::to_owned);
    let question_digest = checkpoint
        .get("question_set_digest")
        .and_then(|value| value.as_str())
        .map(str::to_owned);
    let course_keyword = checkpoint
        .get("course")
        .and_then(|value| value.as_str())
        .map(str::to_owned);

    let intent = {
        let tx = ctx.store.begin_immediate()?;
        let intent = crate::kernel::store::write_intents::load_for_run_in(&tx, profile_id, run_id)?;
        tx.commit()
            .map_err(crate::kernel::store::StoreError::from)?;
        intent
    };
    let Some(intent) = intent else {
        return Err(KernelError::new(
            ErrorCode::Conflict,
            "该 submit run 尚未登记写意图（挑战交接），不会重放写请求；请按 next 重跑原答案",
        )
        .with_next(NextStep::Fix {
            hint: "按 run 结果中的 next 命令重跑同一答案；不要直接重放旧请求".to_string(),
        }));
    };
    if let Some(result) = stored_result_if_confirmed(ctx, &intent)? {
        return Ok(result);
    }
    let (Some(target), Some(business_key), Some(course_keyword)) =
        (target, business_key.clone(), course_keyword.clone())
    else {
        return Err(KernelError::new(
            ErrorCode::Internal,
            "submit run checkpoint 缺少必需的定位字段",
        ));
    };
    let prepared = Prepared {
        target,
        business_key,
        answer_set_digest: answer_digest.unwrap_or_default(),
        question_set_digest: question_digest.unwrap_or_default(),
        questions: Vec::new(),
        request: checkpoint
            .get("request")
            .and_then(|value| serde_json::from_value(value.clone()).ok())
            .unwrap_or_else(|| request_summary_from_path("/work/addStudentWorkNewWeb", 0)),
        form: crate::proto::model::SubmitForm {
            action_url: String::new(),
            fields: Vec::new(),
            work_times_enc: String::new(),
            page_enc: String::new(),
            slots: Vec::new(),
        },
    };
    reconcile_known_intent(
        ctx,
        &platform,
        profile_id,
        &course_keyword,
        &prepared.target,
        &prepared,
        intent,
    )
    .await
}

/// 别名：只读核验一个 submit run（语义与 `resume_submit_run_for_profile` 一致）。
pub async fn reconcile_submit_run(
    ctx: &mut Context,
    profile_id: i64,
    run_id: &str,
) -> Result<WriteResult, KernelError> {
    resume_submit_run_for_profile(ctx, profile_id, run_id).await
}
