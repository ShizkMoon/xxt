//! quiz 只读对账与断点恢复。

use super::*;

// ---- 只读对账（run resume 对 failed(WriteUnknown) 的 quiz） ----

/// 当前 quiz 的最新写意图是否仍为未知（Intent/Unknown）。用于区分“提交 POST 后结果未知”
/// 与校验阶段已验证失败的 waiting(captcha)。
pub(in crate::packs::study) fn quiz_submit_unknown(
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
pub(in crate::packs::study) async fn reconcile_waiting_unknown_quiz(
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
pub(in crate::packs::study) async fn reconcile_running_unknown_quiz(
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
            Box::pin(crate::packs::study::worker::run_study_with(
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
                let owner = format!("resume:{}", crate::packs::study::state::random_token_hex());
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

pub(super) async fn run_study_with_resume(
    ctx: &mut Context,
    profile_id: i64,
    run_id: &str,
) -> Result<JobStatus, KernelError> {
    let owner = format!("resume:{}", crate::packs::study::state::random_token_hex());
    let options = StudyOptions::from_config(&ctx.config.study.video);
    crate::packs::study::worker::run_study_with(ctx, profile_id, run_id, &owner, &options).await
}

pub(super) fn persist_migrated_checkpoint(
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

pub(super) async fn reconcile_failed_study(
    ctx: &mut Context,
    profile_id: i64,
    run_id: &str,
) -> Result<JobStatus, KernelError> {
    reconcile_quiz_unknown(ctx, profile_id, run_id, false).await
}

/// 只读对账的统一实现：`from_waiting=false` 对账 `failed(WriteUnknown)`；
/// `from_waiting=true` 对账无开放 challenge 且写意图未知的 `waiting(captcha)` /
/// `waiting(answer)`（只读卡片，不重放旧写）。
pub(super) async fn reconcile_quiz_unknown(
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
