//! quiz 提交成功、失败与未知回查路径。

use super::*;

pub(super) async fn finish_after_submit(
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
pub(super) fn commit_pass(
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
pub(super) fn recover_commit_pass_unknown(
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
