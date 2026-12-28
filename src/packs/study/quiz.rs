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
    question_set_digest, AnswerSet, ErrorCode, JobStatus, NextStep, PauseKind, ValidatedAnswer,
};

use crate::chaoxing::Platform;
use crate::kernel::cas::Cas;
use crate::kernel::dispatcher::Context;
use crate::kernel::error::KernelError;
use crate::kernel::events::{append_in_tx, EventPayload};
use crate::kernel::runs::{has_valid_lease, RunError, Runs, WORKER_LEASE_SECS};
use crate::kernel::store::runs::{
    run_for_profile_in, run_in, update_run_if_leased_in, update_run_if_state_in, RunUpdate,
};
use crate::kernel::store::{
    NewWriteIntent, RunKind, RunState as StoreRunState, WaitingReason,
    WriteIntentState as StoreIntentState,
};
use crate::packs::shared::artifact::{
    pending_artifacts, resolve_or_upload_artifact, ArtifactAccess, UploadTarget,
    UploadedArtifactRecord,
};
use crate::packs::shared::form::{fill_form, fill_form_with_embeds};
use crate::packs::shared::question::build_question_set;
use crate::packs::shared::tx as study_tx;
use crate::packs::shared::validation::answer_error;
use crate::proto::endpoints;
use crate::proto::model::{SubmitOutcome, ValidationStatus};

use super::captcha::{auto_solve_bound, solver_can_auto_solve, AutoSolveOutcome};
use super::state::{
    business_key, business_key_prefix, has_valid_claim, request_digest, QuizUploadedArtifact,
    StudyPhase, StudyState, TaskKind, TaskStatus,
};
use super::worker::{
    await_with_lease, bound_challenge_pending, card_matches, cards_for_task_point, is_lease_lost,
    is_lease_storage_unavailable, job_status, map_run_error, quiz_dowork_url, LeaseHeartbeat,
    RunHandle, StudyOptions,
};

struct PreparedAnswer {
    profile_id: i64,
    owner: String,
    business_key: String,
    request_digest: String,
    step_key: String,
    state: StudyState,
    question_set: xxt_core::contract::v2::QuestionSet,
    validated: Vec<ValidatedAnswer>,
}

/// 单次提交内自动过验证并重做预提交校验的次数上限；POST 提交后绝不自动重放。
const QUIZ_MAX_AUTO_SOLVE_ROUNDS: u32 = 1;

enum QuizFlow {
    Retry,
    Status(JobStatus),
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
    let mut prepared = prepared;
    let services = match crate::services::require_services(ctx) {
        Ok(services) => services,
        Err(err) => return fail_prepared(ctx, profile_id, run_id, &prepared, err),
    };
    let platform = Arc::clone(&services.platform);
    let lease = match LeaseHeartbeat::new(ctx, run_id, &prepared.owner) {
        Ok(lease) => lease,
        Err(err) => return fail_prepared(ctx, profile_id, run_id, &prepared, err),
    };
    let index = prepared.state.current;
    let point = prepared.state.task_points[index].clone();
    let course = prepared.state.course_model();
    let url = quiz_dowork_url(&course, &point);
    let mut auto_solve_rounds = 0u32;

    'submit: loop {
        if let Err(err) = lease.heartbeat() {
            return fail_prepared(ctx, profile_id, run_id, &prepared, err);
        }
        let page_result = match await_with_lease(
            &lease,
            platform.homework_work_page(&mut ctx.store, profile_id, url.clone()),
        )
        .await
        {
            Err(err) => return fail_prepared(ctx, profile_id, run_id, &prepared, err),
            Ok(result) => result,
        };
        let page = match page_result {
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

        if let Err(err) = lease.heartbeat() {
            return fail_prepared(ctx, profile_id, run_id, &prepared, err);
        }
        let validate_result = match await_with_lease(
            &lease,
            platform.homework_validate(&mut ctx.store, profile_id, form.clone()),
        )
        .await
        {
            Err(err) => return fail_prepared(ctx, profile_id, run_id, &prepared, err),
            Ok(result) => result,
        };
        match validate_result {
            Ok(ValidationStatus::Ok | ValidationStatus::Warning | ValidationStatus::Skipped) => {}
            Ok(ValidationStatus::NeedCaptcha) => {
                match await_quiz_captcha(
                    ctx,
                    &platform,
                    profile_id,
                    run_id,
                    &prepared,
                    &lease,
                    &mut auto_solve_rounds,
                )
                .await?
                {
                    QuizFlow::Retry => continue 'submit,
                    QuizFlow::Status(status) => return Ok(status),
                }
            }
            Ok(ValidationStatus::AccountAbnormal) => {
                let err = KernelError::new(ErrorCode::Auth, "平台校验提示账号异常，未提交");
                return fail_prepared_status(ctx, profile_id, run_id, &prepared, err);
            }
            Err(err) => {
                let flow = if err.code() == ErrorCode::Captcha {
                    await_quiz_captcha(
                        ctx,
                        &platform,
                        profile_id,
                        run_id,
                        &prepared,
                        &lease,
                        &mut auto_solve_rounds,
                    )
                    .await?
                } else {
                    handle_pre_submit_error(ctx, profile_id, run_id, &prepared, err).await?
                };
                match flow {
                    QuizFlow::Retry => continue 'submit,
                    QuizFlow::Status(status) => return Ok(status),
                }
            }
        }

        let access = ArtifactAccess::new(ctx, profile_id);
        let pending = match pending_artifacts(&prepared.validated, &access) {
            Ok(pending) => pending,
            Err(err) => return fail_prepared(ctx, profile_id, run_id, &prepared, err),
        };
        let form = if pending.is_empty() {
            form
        } else {
            // 校验通过后重新拉作答页，取当前 UploadContext 上传附件并重建带嵌入的表单。
            let upload_page = match await_with_lease(
                &lease,
                platform.homework_work_page(&mut ctx.store, profile_id, url.clone()),
            )
            .await
            {
                Ok(Ok(Some(page))) => page,
                Ok(Ok(None)) => {
                    let err = KernelError::new(
                        ErrorCode::Conflict,
                        "测验作答页不可作答（只读、已截止或已批阅）",
                    );
                    return fail_prepared(ctx, profile_id, run_id, &prepared, err);
                }
                Ok(Err(err)) => return fail_prepared(ctx, profile_id, run_id, &prepared, err),
                Err(err) => return fail_prepared(ctx, profile_id, run_id, &prepared, err),
            };
            let fresh = match build_question_set(Some(&upload_page.page)) {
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
            let mut records: Vec<UploadedArtifactRecord> = prepared
                .state
                .quiz
                .as_ref()
                .map(|quiz| {
                    quiz.uploaded_artifacts
                        .iter()
                        .map(upload_record_from_state)
                        .collect()
                })
                .unwrap_or_default();
            let mut embeds = std::collections::BTreeMap::new();
            for item in &pending {
                if let Err(err) = lease.heartbeat() {
                    return fail_prepared(ctx, profile_id, run_id, &prepared, err);
                }
                let uploaded = {
                    let mut target = UploadTarget {
                        platform: platform.as_ref(),
                        store: &mut ctx.store,
                        profile_id,
                        upload: &upload_page.upload,
                        referer: &upload_page.url,
                        access: &access,
                    };
                    await_with_lease(
                        &lease,
                        resolve_or_upload_artifact(&mut target, item, &mut records),
                    )
                    .await
                };
                match uploaded {
                    Ok(Ok(embed)) => {
                        embeds.insert((item.owner.clone(), item.slot), embed);
                        sync_upload_records(&mut prepared.state, &records);
                        if let Err(err) =
                            persist_quiz_uploads(ctx, run_id, &prepared.owner, &prepared.state)
                        {
                            return fail_prepared(ctx, profile_id, run_id, &prepared, err);
                        }
                    }
                    Ok(Err(err)) => {
                        return wait_after_upload_failure(ctx, run_id, &prepared, err);
                    }
                    Err(err) => return fail_prepared(ctx, profile_id, run_id, &prepared, err),
                }
            }
            match fill_form_with_embeds(
                &upload_page.form,
                &prepared.validated,
                &prepared.question_set,
                &embeds,
            ) {
                Ok((form, _)) => form,
                Err(err) => return fail_prepared(ctx, profile_id, run_id, &prepared, err),
            }
        };

        if let Err(err) = lease.heartbeat() {
            return fail_prepared(ctx, profile_id, run_id, &prepared, err);
        }
        if let Err(err) = insert_quiz_intent(ctx, run_id, &prepared) {
            return fail_prepared(ctx, profile_id, run_id, &prepared, err);
        }
        let submit_result = match await_with_lease(
            &lease,
            platform.homework_submit(&mut ctx.store, profile_id, form),
        )
        .await
        {
            Err(err) => return fail_prepared(ctx, profile_id, run_id, &prepared, err),
            Ok(result) => result,
        };
        return match submit_result {
            Ok(SubmitOutcome::Accepted) | Ok(SubmitOutcome::BackToTask { .. }) => {
                finish_after_submit(ctx, &platform, profile_id, run_id, &prepared, &lease).await
            }
            Ok(SubmitOutcome::Rejected { msg }) => {
                let message = head_text(&msg, 160);
                if looks_already_submitted(&msg) {
                    finish_after_submit(ctx, &platform, profile_id, run_id, &prepared, &lease).await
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
                    wait_rejected(ctx, run_id, &prepared, "platform:submit_rejected")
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
        };
    }
}

fn upload_record_from_state(record: &QuizUploadedArtifact) -> UploadedArtifactRecord {
    UploadedArtifactRecord {
        owner: record.owner.clone(),
        slot: record.slot,
        kind: record.kind,
        sha256: record.sha256.clone(),
        objectid: record.objectid.clone(),
        embed_digest: record.embed_digest.clone(),
    }
}

fn sync_upload_records(state: &mut StudyState, records: &[UploadedArtifactRecord]) {
    if let Some(quiz) = state.quiz.as_mut() {
        quiz.uploaded_artifacts = records
            .iter()
            .map(|record| QuizUploadedArtifact {
                owner: record.owner.clone(),
                slot: record.slot,
                kind: record.kind,
                sha256: record.sha256.clone(),
                objectid: record.objectid.clone(),
                embed_digest: record.embed_digest.clone(),
            })
            .collect();
    }
}

/// 每成功上传一项就落 checkpoint；记录不含本地路径、文件名或答案。
fn persist_quiz_uploads(
    ctx: &mut Context,
    run_id: &str,
    owner: &str,
    state: &StudyState,
) -> Result<(), KernelError> {
    let text = state.encode()?;
    let now = ctx.now();
    let tx = ctx.store.begin_immediate()?;
    let run = run_in(&tx, run_id)?
        .ok_or_else(|| KernelError::new(ErrorCode::NotFound, format!("找不到 run：{run_id}")))?;
    if run.state != StoreRunState::Running {
        return Err(KernelError::new(
            ErrorCode::Conflict,
            "study run 当前状态不允许写入附件上传记录",
        ));
    }
    let mut values = RunUpdate::from_run(&run);
    values.checkpoint = &text;
    let changed =
        update_run_if_leased_in(&tx, run_id, StoreRunState::Running, owner, &values, now)?;
    if !changed {
        return Err(KernelError::new(
            ErrorCode::WriteUnknown,
            "测验附件上传记录落库时租约已失效；请用 run resume 只读对账",
        ));
    }
    study_tx::commit(tx)?;
    Ok(())
}

/// 附件上传失败（尚未登记写意图）：回到 waiting(answer) 保留已上传记录，返回原错误。
fn wait_after_upload_failure(
    ctx: &mut Context,
    run_id: &str,
    prepared: &PreparedAnswer,
    err: KernelError,
) -> Result<JobStatus, KernelError> {
    if is_lease_lost(&err) {
        return Err(err);
    }
    if is_lease_storage_unavailable(&err) {
        return lease_storage_wait(ctx, run_id, prepared);
    }
    let _ = wait_quiz(
        ctx,
        run_id,
        prepared,
        PauseKind::Answer,
        StudyPhase::QuizWait,
    )?;
    Err(err)
}

/// 附件上传完成后、POST 前才登记写意图，避免上传失败留下不可重试的 failed 意图。
fn insert_quiz_intent(
    ctx: &mut Context,
    run_id: &str,
    prepared: &PreparedAnswer,
) -> Result<(), KernelError> {
    let now = ctx.now();
    let tx = ctx.store.begin_immediate()?;
    let run = run_in(&tx, run_id)?
        .ok_or_else(|| KernelError::new(ErrorCode::NotFound, format!("找不到 run：{run_id}")))?;
    study_tx::require_leased(&run, run_id, &prepared.owner, now)?;
    let outcome = crate::kernel::store::write_intents::insert_in(
        &tx,
        &NewWriteIntent {
            profile_id: prepared.profile_id,
            business_key: prepared.business_key.clone(),
            run_id: run_id.to_string(),
            step_key: prepared.step_key.clone(),
            request_digest: prepared.request_digest.clone(),
        },
        now,
    )?;
    if !outcome.created {
        tx.rollback().map_err(study_tx::db_err)?;
        return Err(KernelError::new(
            ErrorCode::Conflict,
            format!("同业务键写意图已存在（{}）", prepared.business_key),
        ));
    }
    study_tx::commit(tx)?;
    Ok(())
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
    let access = ArtifactAccess::new(ctx, profile_id);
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
    let validated = access
        .validate(&question_set, answers)
        .map_err(answer_error)?;
    let set_digest = question_set_digest(&question_set);
    let prefix = business_key_prefix(&state.course.course_id, &quiz.task_point_key);
    let existing = study_tx::prefix_intents_in_tx(&tx, profile_id, &prefix)?;
    let gen = allocate_generation(&existing, run_id)?;
    let key = business_key(&state.course.course_id, &quiz.task_point_key, gen);
    let digest = request_digest(&set_digest, gen);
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
    study_tx::commit(tx)?;
    Ok(PreparedAnswer {
        profile_id,
        owner,
        business_key: key,
        request_digest: digest,
        step_key: format!("quiz:{}", quiz.task_point_key),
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
    lease: &LeaseHeartbeat,
) -> Result<JobStatus, KernelError> {
    let index = prepared.state.current;
    let point = prepared.state.task_points[index].clone();
    let course = prepared.state.course_model();
    if let Err(err) = lease.heartbeat() {
        return fail_prepared(ctx, profile_id, run_id, prepared, err);
    }
    let cards_result =
        cards_for_task_point(ctx, platform, profile_id, &course, &point, lease).await;
    let cards = match cards_result {
        Ok(cards) => cards,
        Err(err) if is_lease_lost(&err) => return Err(err),
        Err(_) => {
            let err = KernelError::new(
                ErrorCode::WriteUnknown,
                "提交后回查任务卡失败，结果不确定；不重发旧写",
            )
            .with_next(NextStep::Command {
                command: vec!["run".to_string(), "resume".to_string(), run_id.to_string()],
            });
            return fail_unknown_status(ctx, profile_id, run_id, prepared, err);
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
                recover_commit_pass_unknown(ctx, run_id, prepared, &err);
                return Err(err);
            }
            job_status(ctx, profile_id, run_id)
        }
        Some(false) => wait_rejected(ctx, run_id, prepared, "recheck:cards_not_passed"),
        None => {
            let err = KernelError::new(
                ErrorCode::WriteUnknown,
                "任务卡没有给出可判读的 isPassed，提交结果不确定；不重发旧写",
            )
            .with_next(NextStep::Command {
                command: vec!["run".to_string(), "resume".to_string(), run_id.to_string()],
            });
            fail_unknown_status(ctx, profile_id, run_id, prepared, err)
        }
    }
}

/// 平台已确认通过：写意图 `confirmed`、checkpoint 推进、run 完成/继续运行状态与
/// `run.done` 事件（全部通过时）在同一个事务里原子提交。事务失败时本事务全部回滚；
/// 调用方随后用 [`recover_commit_pass_unknown`] 转入只读对账，绝不记为 failed 或重发 POST。
fn commit_pass(
    ctx: &mut Context,
    run_id: &str,
    prepared: &PreparedAnswer,
    state: &StudyState,
    response_ref: &str,
) -> Result<(), KernelError> {
    let text = state.encode()?;
    let all_passed = state.all_passed();
    let result_text = if all_passed {
        Some(study_tx::result_json(&state.result_value())?)
    } else {
        None
    };
    let now = ctx.now();
    let tx = ctx.store.begin_immediate()?;
    let run = study_tx::load_run(&tx, run_id)?;
    study_tx::require_leased(&run, run_id, &prepared.owner, now)?;
    study_tx::resolve_intent_in_tx(
        &tx,
        prepared.profile_id,
        &prepared.business_key,
        StoreIntentState::Confirmed,
        Some(response_ref),
        now,
    )?;
    let mut values = RunUpdate::from_run(&run);
    values.checkpoint = &text;
    values.waiting_reason = None;
    values.not_before = None;
    values.lease_owner = None;
    values.lease_until = None;
    if let Some(result) = result_text.as_deref() {
        values.state = StoreRunState::Done;
        values.result = Some(result);
    } else {
        values.state = StoreRunState::Running;
    }
    study_tx::update_leased(&tx, run_id, &prepared.owner, &values, now)?;
    if all_passed {
        let event = EventPayload::RunDone(RunEventData { next: None });
        append_in_tx(
            &tx,
            prepared.profile_id,
            Some(run_id),
            &event,
            &ctx.config.notify,
            now,
        )?;
    }
    study_tx::commit(tx)?;
    if all_passed {
        crate::kernel::events::notify_event_written();
    }
    Ok(())
}

/// `commit_pass` 事务失败后的 best-effort 恢复：平台已确认通过但本地持久化事务失败时，
/// 不能把写意图或 run 落成 failed（否则 `run resume` 的只读对账无法恢复），也不重发 POST。
/// 在独立小事务里把写意图置 Unknown、保留当前 quiz 并把 checkpoint 置 QuizCaptcha、
/// run 保持 running 且清租约，交给 `run resume` / `__worker` 的只读卡片对账推进；
/// 恢复本身失败时保留原事务回滚后的状态，只返回原错误，不覆盖为 failed。
fn recover_commit_pass_unknown(
    ctx: &mut Context,
    run_id: &str,
    prepared: &PreparedAnswer,
    err: &KernelError,
) {
    if is_lease_lost(err) {
        return;
    }
    let mut state = prepared.state.clone();
    state.phase = StudyPhase::QuizCaptcha;
    let Ok(text) = state.encode() else {
        return;
    };
    let now = ctx.now();
    let recovered = (|| -> Result<(), KernelError> {
        let tx = ctx.store.begin_immediate()?;
        let run = study_tx::load_run(&tx, run_id)?;
        study_tx::require_leased(&run, run_id, &prepared.owner, now)?;
        study_tx::resolve_intent_in_tx(
            &tx,
            prepared.profile_id,
            &prepared.business_key,
            StoreIntentState::Unknown,
            Some("commit:unknown"),
            now,
        )?;
        let mut values = RunUpdate::from_run(&run);
        values.state = StoreRunState::Running;
        values.waiting_reason = None;
        values.not_before = None;
        values.checkpoint = &text;
        values.result = None;
        values.lease_owner = None;
        values.lease_until = None;
        study_tx::update_leased(&tx, run_id, &prepared.owner, &values, now)?;
        study_tx::commit(tx)?;
        Ok(())
    })();
    if let Err(recovery_err) = recovered {
        tracing::warn!(
            run_id = %run_id,
            error = %recovery_err,
            "commit_pass 失败后无法写入可恢复的未知状态，返回原错误"
        );
    }
}

struct WaitPrepared<'a> {
    reason: PauseKind,
    not_before: Option<i64>,
    cause: Option<WaitingCause>,
    phase: StudyPhase,
    intent: Option<(StoreIntentState, Option<&'a str>)>,
    challenge: Option<&'a study_tx::AntispiderPlan>,
}

impl<'a> WaitPrepared<'a> {
    fn new(reason: PauseKind, phase: StudyPhase) -> Self {
        Self {
            reason,
            not_before: None,
            cause: None,
            phase,
            intent: None,
            challenge: None,
        }
    }

    fn with_not_before(mut self, not_before: Option<i64>) -> Self {
        self.not_before = not_before;
        self
    }

    fn with_cause(mut self, cause: WaitingCause) -> Self {
        self.cause = Some(cause);
        self
    }

    fn with_intent(mut self, intent: Option<(StoreIntentState, Option<&'a str>)>) -> Self {
        self.intent = intent;
        self
    }

    fn with_challenge(mut self, challenge: &'a study_tx::AntispiderPlan) -> Self {
        self.challenge = Some(challenge);
        self
    }
}

fn wait_prepared(
    ctx: &mut Context,
    run_id: &str,
    prepared: &PreparedAnswer,
    opts: WaitPrepared<'_>,
) -> Result<JobStatus, KernelError> {
    let WaitPrepared {
        reason,
        not_before,
        cause,
        phase,
        intent,
        challenge,
    } = opts;
    let profile_id = prepared.profile_id;
    let mut state = prepared.state.clone();
    state.phase = phase;
    let text = state.encode()?;
    let services = crate::services::require_services(ctx)?;
    let secrets = Arc::clone(&services.secrets);
    let now = ctx.now();
    let tx = ctx.store.begin_immediate()?;
    let run = study_tx::load_run(&tx, run_id)?;
    study_tx::require_leased(&run, run_id, &prepared.owner, now)?;
    if let Some((target, response_ref)) = intent {
        study_tx::resolve_intent_in_tx(
            &tx,
            profile_id,
            &prepared.business_key,
            target,
            response_ref,
            now,
        )?;
    }
    let pending_challenge = if reason == PauseKind::Captcha {
        crate::packs::shared::tx::ensure_bound_challenge_in_tx(
            &ctx.store, &tx, &secrets, profile_id, run_id, challenge, now,
        )?
    } else {
        None
    };
    // 取图后进入 waiting(captcha) 必须确实绑定开放 challenge（与媒体 require_challenge 同语义）；
    // 仅“提交 POST 后结果未知”的 waiting(captcha) 由 handle_submit_error 以 challenge=None 显式允许。
    if reason == PauseKind::Captcha && challenge.is_some() && pending_challenge.is_none() {
        return Err(KernelError::new(
            ErrorCode::Conflict,
            "安全校验 challenge 未能绑定，拒绝进入空 waiting(captcha)",
        ));
    }
    let mut values = RunUpdate::from_run(&run);
    values.state = StoreRunState::Waiting;
    values.waiting_reason = Some(study_tx::reason_to_store(reason));
    values.not_before = not_before;
    values.checkpoint = &text;
    values.result = None;
    values.lease_owner = None;
    values.lease_until = None;
    study_tx::update_leased(&tx, run_id, &prepared.owner, &values, now)?;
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
        let event = crate::packs::shared::tx::challenge_pending_event(&challenge);
        append_in_tx(
            &tx,
            profile_id,
            Some(run_id),
            &event,
            &ctx.config.notify,
            now,
        )?;
    }
    study_tx::commit_notify(tx)?;
    job_status(ctx, profile_id, run_id)
}

fn wait_quiz(
    ctx: &mut Context,
    run_id: &str,
    p: &PreparedAnswer,
    reason: PauseKind,
    phase: StudyPhase,
) -> Result<JobStatus, KernelError> {
    wait_prepared(ctx, run_id, p, WaitPrepared::new(reason, phase))
}

fn wait_rate(
    ctx: &mut Context,
    run_id: &str,
    p: &PreparedAnswer,
    not_before: i64,
    phase: StudyPhase,
) -> Result<JobStatus, KernelError> {
    wait_prepared(
        ctx,
        run_id,
        p,
        WaitPrepared::new(PauseKind::Rate, phase).with_not_before(Some(not_before)),
    )
}

fn wait_intent(
    ctx: &mut Context,
    run_id: &str,
    p: &PreparedAnswer,
    reason: PauseKind,
    not_before: Option<i64>,
    phase: StudyPhase,
    intent: Option<(StoreIntentState, Option<&str>)>,
) -> Result<JobStatus, KernelError> {
    wait_prepared(
        ctx,
        run_id,
        p,
        WaitPrepared::new(reason, phase)
            .with_not_before(not_before)
            .with_intent(intent),
    )
}

fn wait_submit_unknown(
    ctx: &mut Context,
    run_id: &str,
    p: &PreparedAnswer,
    reason: PauseKind,
    not_before: Option<i64>,
    phase: StudyPhase,
    response_ref: &str,
) -> Result<JobStatus, KernelError> {
    wait_intent(
        ctx,
        run_id,
        p,
        reason,
        not_before,
        phase,
        Some((StoreIntentState::Unknown, Some(response_ref))),
    )
}

fn wait_rejected(
    ctx: &mut Context,
    run_id: &str,
    p: &PreparedAnswer,
    response_ref: &str,
) -> Result<JobStatus, KernelError> {
    wait_prepared(
        ctx,
        run_id,
        p,
        WaitPrepared::new(PauseKind::Answer, StudyPhase::QuizWait)
            .with_cause(WaitingCause::Rejected)
            .with_intent(Some((StoreIntentState::Failed, Some(response_ref)))),
    )
}

fn wait_challenge(
    ctx: &mut Context,
    run_id: &str,
    p: &PreparedAnswer,
    plan: &crate::packs::shared::tx::AntispiderPlan,
) -> Result<JobStatus, KernelError> {
    wait_prepared(
        ctx,
        run_id,
        p,
        WaitPrepared::new(PauseKind::Captcha, StudyPhase::QuizCaptcha).with_challenge(plan),
    )
}

/// 取图入 CAS 并规划 challenge；错误由调用方按分类路由，不在这里吞掉。
async fn plan_captcha_challenge(
    ctx: &mut Context,
    platform: &Platform,
    profile_id: i64,
    run_id: &str,
    task_point_key: &str,
    lease: &LeaseHeartbeat,
) -> Result<crate::packs::shared::tx::AntispiderPlan, KernelError> {
    await_with_lease(
        lease,
        crate::packs::shared::tx::plan_antispider_challenge(
            ctx,
            platform,
            profile_id,
            run_id,
            task_point_key,
        ),
    )
    .await?
}

/// 取图失败按错误分类路由：租约丢失上抛，租约存储暂不可用沿用既有等待；Auth 等待认证，
/// 风控/限流进入 rate 等待；其余错误按 Conflict 失败关闭，不进入空 waiting(captcha)。
fn wait_captcha_plan_error(
    ctx: &mut Context,
    profile_id: i64,
    run_id: &str,
    prepared: &PreparedAnswer,
    err: KernelError,
) -> Result<JobStatus, KernelError> {
    if is_lease_lost(&err) {
        return Err(err);
    }
    if is_lease_storage_unavailable(&err) {
        return lease_storage_wait(ctx, run_id, prepared);
    }
    match err.code() {
        ErrorCode::Auth => wait_quiz(ctx, run_id, prepared, PauseKind::Auth, StudyPhase::QuizWait),
        ErrorCode::RiskControl | ErrorCode::RateLimited => {
            let not_before = risk_not_before(&err, ctx.now());
            wait_rate(ctx, run_id, prepared, not_before, StudyPhase::QuizWait)
        }
        _ => {
            let code = err.code().as_str();
            tracing::warn!(
                run_id = %run_id,
                code,
                error = %err,
                "平台安全校验图片获取失败，按 Conflict 失败关闭，不进入空 waiting(captcha)"
            );
            let conflict = KernelError::new(
                ErrorCode::Conflict,
                format!("平台安全校验图片获取失败（{code}），未提交且未进入 waiting(captcha)"),
            )
            .with_details(json!({ "stage": "captcha_image", "cause": code }));
            fail_prepared(ctx, profile_id, run_id, prepared, conflict)
        }
    }
}

/// 预提交阶段的验证码：先建/复用绑定 challenge 并 waiting(captcha)；若首个 solver 策略
/// 不是 agent 且配置允许，自动作答一次，成功后交由外层重做只读校验与提交流程。
async fn await_quiz_captcha(
    ctx: &mut Context,
    platform: &Platform,
    profile_id: i64,
    run_id: &str,
    prepared: &PreparedAnswer,
    lease: &LeaseHeartbeat,
    auto_rounds: &mut u32,
) -> Result<QuizFlow, KernelError> {
    let point_key = prepared
        .state
        .current_task()
        .map(|point| point.key.clone())
        .unwrap_or_default();
    let status =
        match plan_captcha_challenge(ctx, platform, profile_id, run_id, &point_key, lease).await {
            Ok(plan) => wait_challenge(ctx, run_id, prepared, &plan)?,
            Err(err) => wait_captcha_plan_error(ctx, profile_id, run_id, prepared, err)?,
        };
    if status.state != xxt_core::contract::v2::RunState::Waiting
        || status.waiting_reason != Some(PauseKind::Captcha)
    {
        return Ok(QuizFlow::Status(status));
    }
    if *auto_rounds >= QUIZ_MAX_AUTO_SOLVE_ROUNDS {
        return Ok(QuizFlow::Status(status));
    }
    let options = StudyOptions::from_config(&ctx.config.study.video);
    if !options.auto_solve || !solver_can_auto_solve(ctx)? {
        return Ok(QuizFlow::Status(status));
    }
    match auto_solve_bound(ctx, profile_id, run_id, &prepared.owner, &options).await {
        Ok(AutoSolveOutcome::Solved) => {
            *auto_rounds = auto_rounds.saturating_add(1);
            if let Err(err) = lease.heartbeat() {
                return fail_prepared(ctx, profile_id, run_id, prepared, err).map(QuizFlow::Status);
            }
            Ok(QuizFlow::Retry)
        }
        Ok(AutoSolveOutcome::Waiting(status)) => Ok(QuizFlow::Status(status)),
        Ok(AutoSolveOutcome::Exhausted) => {
            let err = KernelError::new(ErrorCode::Conflict, "自动验证码尝试次数耗尽，未提交");
            fail_prepared(ctx, profile_id, run_id, prepared, err).map(QuizFlow::Status)
        }
        Err(err) => fail_prepared(ctx, profile_id, run_id, prepared, err).map(QuizFlow::Status),
    }
}

async fn handle_pre_submit_error(
    ctx: &mut Context,
    profile_id: i64,
    run_id: &str,
    prepared: &PreparedAnswer,
    err: KernelError,
) -> Result<QuizFlow, KernelError> {
    match err.code() {
        ErrorCode::RiskControl | ErrorCode::RateLimited => {
            let now = ctx.now();
            let not_before = risk_not_before(&err, now);
            wait_rate(ctx, run_id, prepared, not_before, StudyPhase::QuizWait).map(QuizFlow::Status)
        }
        ErrorCode::Auth => wait_quiz(ctx, run_id, prepared, PauseKind::Auth, StudyPhase::QuizWait)
            .map(QuizFlow::Status),
        _ => fail_prepared_status(ctx, profile_id, run_id, prepared, err).map(QuizFlow::Status),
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
        ErrorCode::Captcha => wait_submit_unknown(
            ctx,
            run_id,
            prepared,
            PauseKind::Captcha,
            None,
            StudyPhase::QuizCaptcha,
            "submit:captcha",
        ),
        ErrorCode::RiskControl | ErrorCode::RateLimited => {
            let now = ctx.now();
            let not_before = risk_not_before(&err, now);
            wait_submit_unknown(
                ctx,
                run_id,
                prepared,
                PauseKind::Rate,
                Some(not_before),
                StudyPhase::QuizSubmit,
                "submit:risk",
            )
        }
        // 提交跳登录页 / 401 发生在业务写入之前：确定未写入，写意图置 failed 并回到
        // waiting(answer)，登录后可重试同一测验（换新生成号），不留在未知意图里。
        ErrorCode::Auth => wait_intent(
            ctx,
            run_id,
            prepared,
            PauseKind::Answer,
            None,
            StudyPhase::QuizWait,
            Some((StoreIntentState::Failed, Some("submit:auth"))),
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
    if is_lease_lost(&err) {
        return Err(err);
    }
    if is_lease_storage_unavailable(&err) {
        return lease_storage_wait(ctx, run_id, prepared);
    }
    let _ = fail_prepared_status(ctx, profile_id, run_id, prepared, err.clone());
    Err(err)
}

/// 心跳存储瞬时故障重试耗尽：保持既有写意图与进度，转 waiting(rate) 等后续恢复。
fn lease_storage_wait(
    ctx: &mut Context,
    run_id: &str,
    prepared: &PreparedAnswer,
) -> Result<JobStatus, KernelError> {
    let not_before = ctx.now().saturating_add(60);
    let phase = prepared.state.phase;
    wait_rate(ctx, run_id, prepared, not_before, phase)
}

/// 提交阶段的终态失败：返回 job-status（state=failed），不重发旧写。
fn fail_prepared_status(
    ctx: &mut Context,
    profile_id: i64,
    run_id: &str,
    prepared: &PreparedAnswer,
    err: KernelError,
) -> Result<JobStatus, KernelError> {
    if is_lease_lost(&err) {
        return Err(err);
    }
    if is_lease_storage_unavailable(&err) {
        return lease_storage_wait(ctx, run_id, prepared);
    }
    ensure_lease(ctx, run_id, &prepared.owner)?;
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
    ensure_lease(ctx, run_id, &prepared.owner)?;
    let now = ctx.now();
    let mut state = prepared.state.clone();
    state.phase = StudyPhase::Failed;
    let text = state.encode()?;
    crate::kernel::runs::validate_checkpoint(&text)?;
    let tx = ctx.store.begin_immediate()?;
    let run = study_tx::load_run(&tx, run_id)?;
    if !has_valid_lease(&run, &prepared.owner, now) {
        return Err(map_run_error(RunError::LeaseLost {
            run_id: run_id.to_string(),
        }));
    }
    let attempts = run
        .attempts
        .checked_add(1)
        .ok_or_else(|| KernelError::internal("run attempts 溢出"))?;
    study_tx::resolve_intent_in_tx(
        &tx,
        profile_id,
        &prepared.business_key,
        StoreIntentState::Unknown,
        Some("submit:unknown"),
        now,
    )?;
    let mut values = RunUpdate::from_run(&run);
    values.state = StoreRunState::Failed;
    values.waiting_reason = None;
    values.not_before = None;
    values.attempts = attempts;
    values.checkpoint = &text;
    values.lease_owner = None;
    values.lease_until = None;
    study_tx::update_leased(&tx, run_id, &prepared.owner, &values, now)?;
    let event = EventPayload::RunFailed(RunEventData {
        next: err.next().cloned(),
    });
    append_in_tx(
        &tx,
        profile_id,
        Some(run_id),
        &event,
        &ctx.config.notify,
        now,
    )?;
    study_tx::commit_notify(tx)?;
    job_status(ctx, profile_id, run_id)
}

/// 写前确认仍持有有效租约；丢失返回带 `lease_heartbeat=lost` 标记的 Conflict，绝不写库。
fn ensure_lease(ctx: &mut Context, run_id: &str, owner: &str) -> Result<(), KernelError> {
    let run = Runs::new(&mut ctx.store, &ctx.config.notify)
        .get(run_id)
        .map_err(map_run_error)?;
    if has_valid_lease(&run, owner, ctx.now()) {
        Ok(())
    } else {
        Err(map_run_error(RunError::LeaseLost {
            run_id: run_id.to_string(),
        }))
    }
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

/// 当前 quiz 的最新写意图是否仍为未知（Intent/Unknown）。用于区分“提交 POST 后结果未知”
/// 与校验阶段已验证失败的 waiting(captcha)。
pub(super) fn quiz_submit_unknown(
    ctx: &mut Context,
    profile_id: i64,
    state: &StudyState,
) -> Result<bool, KernelError> {
    let Some(quiz) = state.quiz.as_ref() else {
        return Ok(false);
    };
    let prefix = business_key_prefix(&state.course.course_id, &quiz.task_point_key);
    let tx = ctx.store.begin_immediate()?;
    let intents = study_tx::prefix_intents_in_tx(&tx, profile_id, &prefix)?;
    Ok(intents.last().is_some_and(|(_, _, last, _)| {
        matches!(*last, StoreIntentState::Unknown | StoreIntentState::Intent)
    }))
}

/// 无开放 challenge 且写意图未知的 `waiting(captcha)` 或 `waiting(answer)`：resume/worker
/// 只做只读卡片对账，不重放旧写。返回 `None` 表示不属于该状态，交回原有等待恢复逻辑。
pub(super) async fn reconcile_waiting_unknown_quiz(
    ctx: &mut Context,
    profile_id: i64,
    run_id: &str,
) -> Result<Option<JobStatus>, KernelError> {
    let run = {
        let runs = Runs::new(&mut ctx.store, &ctx.config.notify);
        runs.get_for_profile(profile_id, run_id)
            .map_err(map_run_error)?
    };
    let reason = run.waiting_reason;
    if run.state != StoreRunState::Waiting
        || !matches!(reason, Some(WaitingReason::Captcha | WaitingReason::Answer))
    {
        return Ok(None);
    }
    if reason == Some(WaitingReason::Captcha)
        && bound_challenge_pending(ctx, profile_id, run_id, ctx.now())?
    {
        return Ok(None);
    }
    let state = StudyState::from_run(&run)?;
    if !quiz_submit_unknown(ctx, profile_id, &state)? {
        return Ok(None);
    }
    reconcile_quiz_unknown(ctx, profile_id, run_id, true)
        .await
        .map(Some)
}

/// 控制面 `run resume` 会先把 waiting 抢占为 running 再进 worker；此处对已持有租约的
/// “提交 POST 后结果未知或 commit_pass 事务失败（含旧版本遗留 phase=failed）”做只读
/// 卡片对账：确认通过才完成，明确未通过才回落 waiting(answer,cause=reconciled)，
/// 无法判读则放回等待，绝不重放旧写。
pub(super) async fn reconcile_running_unknown_quiz(
    ctx: &mut Context,
    run: &RunHandle<'_>,
    state: &mut StudyState,
) -> Result<JobStatus, KernelError> {
    let &RunHandle {
        platform,
        profile_id,
        run_id,
        owner,
        lease,
    } = run;
    if !quiz_submit_unknown(ctx, profile_id, state)? {
        return job_status(ctx, profile_id, run_id);
    }
    let Some(quiz) = state.quiz.clone() else {
        return job_status(ctx, profile_id, run_id);
    };
    let index = state.current;
    let point = state
        .task_points
        .get(index)
        .cloned()
        .ok_or_else(|| KernelError::new(ErrorCode::Conflict, "run 没有当前任务点"))?;
    if point.kind != TaskKind::Quiz || point.key != quiz.task_point_key {
        return job_status(ctx, profile_id, run_id);
    }
    let prefix = business_key_prefix(&state.course.course_id, &quiz.task_point_key);
    let intents = {
        let tx = ctx.store.begin_immediate()?;
        study_tx::prefix_intents_in_tx(&tx, profile_id, &prefix)?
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
    let course = state.course_model();
    let cards = cards_for_task_point(ctx, platform, profile_id, &course, &point, lease).await?;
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
            let all_passed = {
                let tx = ctx.store.begin_immediate()?;
                let current = study_tx::load_run(&tx, run_id)?;
                if !has_valid_lease(&current, owner, now) {
                    return Err(map_run_error(RunError::LeaseLost {
                        run_id: run_id.to_string(),
                    }));
                }
                study_tx::resolve_intent_in_tx(
                    &tx,
                    profile_id,
                    &key,
                    StoreIntentState::Confirmed,
                    Some("reconcile:cards_passed"),
                    now,
                )?;
                let mut values = RunUpdate::from_run(&current);
                values.checkpoint = &text;
                study_tx::update_leased(&tx, run_id, owner, &values, now)?;
                study_tx::commit(tx)?;
                let mut runs = Runs::new(&mut ctx.store, &ctx.config.notify);
                if state.all_passed() {
                    runs.complete(run_id, owner, Some(state.result_value()), None, now)
                        .map_err(map_run_error)?;
                } else {
                    runs.continue_running(run_id, owner, None, now)
                        .map_err(map_run_error)?;
                }
                state.all_passed()
            };
            if all_passed {
                return job_status(ctx, profile_id, run_id);
            }
            // 还有后续任务点：continue_running 已清租约，直接继续执行本轮 run，
            // 避免只返回 running 还要调用方再 resume 一次。用 Box::pin 打破 async 递归调用链。
            Box::pin(super::worker::run_study_with(
                ctx,
                profile_id,
                run_id,
                owner,
                &StudyOptions::from_config(&ctx.config.study.video),
            ))
            .await
        }
        Some(false) => {
            state.phase = StudyPhase::QuizWait;
            let text = state.encode()?;
            let now = ctx.now();
            let tx = ctx.store.begin_immediate()?;
            let current = study_tx::load_run(&tx, run_id)?;
            if !has_valid_lease(&current, owner, now) {
                return Err(map_run_error(RunError::LeaseLost {
                    run_id: run_id.to_string(),
                }));
            }
            study_tx::resolve_intent_in_tx(
                &tx,
                profile_id,
                &key,
                StoreIntentState::Failed,
                Some("reconcile:cards_not_passed"),
                now,
            )?;
            let mut values = RunUpdate::from_run(&current);
            values.state = StoreRunState::Waiting;
            values.waiting_reason = Some(study_tx::reason_to_store(PauseKind::Answer));
            values.not_before = None;
            values.checkpoint = &text;
            values.result = None;
            values.lease_owner = None;
            values.lease_until = None;
            let changed =
                update_run_if_leased_in(&tx, run_id, StoreRunState::Running, owner, &values, now)?;
            if !changed {
                return Err(map_run_error(RunError::LeaseLost {
                    run_id: run_id.to_string(),
                }));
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
            study_tx::commit_notify(tx)?;
            job_status(ctx, profile_id, run_id)
        }
        None => {
            let now = ctx.now();
            crate::packs::shared::tx::wait_captcha_quiet(&mut ctx.store, run_id, owner, now)?;
            job_status(ctx, profile_id, run_id)
        }
    }
}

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
        StoreRunState::Waiting => {
            if let Some(status) = reconcile_waiting_unknown_quiz(ctx, profile_id, run_id).await? {
                // 对账确认通过且还有后续任务点：run 已置回 running 并清租约，直接继续执行，
                // 避免只返回 running 还需要第二次 resume。
                if status.state == xxt_core::contract::v2::RunState::Running {
                    return run_study_with_resume(ctx, profile_id, run_id).await;
                }
                return Ok(status);
            }
            if run.waiting_reason == Some(WaitingReason::Answer) {
                return job_status(ctx, profile_id, run_id);
            }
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
    let options = StudyOptions::from_config(&ctx.config.study.video);
    super::worker::run_study_with(ctx, profile_id, run_id, &owner, &options).await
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
    study_tx::commit(tx)?;
    Ok(())
}

async fn reconcile_failed_study(
    ctx: &mut Context,
    profile_id: i64,
    run_id: &str,
) -> Result<JobStatus, KernelError> {
    reconcile_quiz_unknown(ctx, profile_id, run_id, false).await
}

/// 只读对账的统一实现：`from_waiting=false` 对账 `failed(WriteUnknown)`；
/// `from_waiting=true` 对账无开放 challenge 且写意图未知的 `waiting(captcha)` /
/// `waiting(answer)`（只读卡片，不重放旧写）。
async fn reconcile_quiz_unknown(
    ctx: &mut Context,
    profile_id: i64,
    run_id: &str,
    from_waiting: bool,
) -> Result<JobStatus, KernelError> {
    let run = {
        let runs = Runs::new(&mut ctx.store, &ctx.config.notify);
        runs.get_for_profile(profile_id, run_id)
            .map_err(map_run_error)?
    };
    let expected = if from_waiting {
        if run.state != StoreRunState::Waiting
            || !matches!(
                run.waiting_reason,
                Some(WaitingReason::Captcha | WaitingReason::Answer)
            )
        {
            return job_status(ctx, profile_id, run_id);
        }
        StoreRunState::Waiting
    } else {
        if run.state != StoreRunState::Failed {
            return job_status(ctx, profile_id, run_id);
        }
        StoreRunState::Failed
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
        study_tx::prefix_intents_in_tx(&tx, profile_id, &prefix)?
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
    let services = crate::services::require_services(ctx)?;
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
    let cards = if let Some(page) = point
        .card_page
        .filter(|page| *page <= endpoints::KNOWLEDGE_CARDS_MAX_NUM)
    {
        let page_cards = platform
            .knowledge_cards_page(
                &mut ctx.store,
                profile_id,
                &course,
                &point.knowledge_id,
                page,
            )
            .await?;
        if page_cards.iter().any(|card| card_matches(card, &point)) {
            page_cards
        } else {
            platform
                .knowledge_cards(&mut ctx.store, profile_id, &course, &point.knowledge_id)
                .await?
        }
    } else {
        platform
            .knowledge_cards(&mut ctx.store, profile_id, &course, &point.knowledge_id)
            .await?
    };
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
            let current = study_tx::load_run(&tx, run_id)?;
            if current.state != expected {
                drop(tx);
                return job_status(ctx, profile_id, run_id);
            }
            study_tx::resolve_intent_in_tx(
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
                let result_text = study_tx::result_json(&state.result_value())?;
                values.result = Some(&result_text);
                let changed = crate::kernel::store::runs::update_run_if_state_in(
                    &tx, run_id, expected, &values, now,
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
                    &tx, run_id, expected, &values, now,
                )?;
                if !changed {
                    return Err(KernelError::new(ErrorCode::Conflict, "run 状态已变化"));
                }
            }
            study_tx::commit(tx)?;
            if wrote_event {
                crate::kernel::events::notify_event_written();
            }
            job_status(ctx, profile_id, run_id)
        }
        Some(false) => {
            // 卡片明确判未通过，结果已可知（不属于未知）；与 failed(WriteUnknown) 对账同语义，
            // 写意图置 failed 后回到 waiting(answer) 等待下一次提交。无法判读(None) 时绝不改状态。
            state.phase = StudyPhase::QuizWait;
            let text = state.encode()?;
            let now = ctx.now();
            let tx = ctx.store.begin_immediate()?;
            let current = study_tx::load_run(&tx, run_id)?;
            if current.state != expected {
                drop(tx);
                return job_status(ctx, profile_id, run_id);
            }
            study_tx::resolve_intent_in_tx(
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
                &tx, run_id, expected, &values, now,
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
            study_tx::commit_notify(tx)?;
            job_status(ctx, profile_id, run_id)
        }
        None => {
            // 无法判定：保持原状态（failed(WriteUnknown) 或 waiting(captcha)），不重发旧写，
            // 也不把提交结果未知的 waiting(captcha) 改成 waiting(answer)。
            job_status(ctx, profile_id, run_id)
        }
    }
}
