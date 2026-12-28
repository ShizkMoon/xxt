//! 提交结果组装、终态写入与下一步构造。

use super::*;

pub(super) struct Finish<'a> {
    pub(super) status: WriteStatus,
    pub(super) intent_state: WriteIntentState,
    pub(super) verification: WriteVerificationState,
    pub(super) source: &'a str,
    pub(super) run_state: RunState,
    pub(super) next: Option<NextStep>,
    pub(super) warnings: Vec<String>,
    pub(super) challenge: Option<xxt_core::contract::v2::ChallengeResponse>,
    pub(super) response_intent: bool,
}

pub(super) fn submit_result(
    prepared: &Prepared,
    run_id: &str,
    now: i64,
    fields: SubmitResultFields<'_>,
) -> WriteResult {
    let SubmitResultFields {
        cursor,
        status,
        verification,
        intent_state,
        challenge,
        next,
        warnings,
    } = fields;
    WriteResult {
        schema_version: WriteResultVersion,
        run_id: run_id.to_string(),
        target: prepared.target.clone(),
        business_key: prepared.business_key.clone(),
        answer_set_digest: prepared.answer_set_digest.clone(),
        status,
        verification: WriteVerification {
            state: verification.0,
            source: verification.1.to_string(),
        },
        write_intent_state: intent_view(intent_state),
        request: prepared.request.clone(),
        challenge,
        events_cursor: cursor,
        updated_at: now,
        next,
        warnings,
    }
}

pub(super) fn terminal_update<'a>(
    state: RunState,
    checkpoint: &'a str,
    result: &'a str,
    attempts: i64,
) -> RunUpdate<'a> {
    RunUpdate {
        state,
        waiting_reason: None,
        not_before: None,
        checkpoint,
        result: Some(result),
        attempts,
        lease_owner: None,
        lease_until: None,
    }
}

pub(super) fn store_commit(tx: rusqlite::Transaction<'_>) -> Result<(), KernelError> {
    tx.commit()
        .map_err(crate::kernel::store::StoreError::from)
        .map_err(KernelError::from)
}

pub(super) fn store_commit_notify(tx: rusqlite::Transaction<'_>) -> Result<(), KernelError> {
    store_commit(tx)?;
    crate::kernel::events::notify_event_written();
    Ok(())
}

pub(super) fn update_reconciled(
    tx: &rusqlite::Transaction<'_>,
    current: &Run,
    update: &RunUpdate<'_>,
    now: i64,
) -> Result<(), KernelError> {
    let changed = if current.state == RunState::Running {
        let owner = current.lease_owner.as_deref().unwrap_or("");
        update_run_if_leased_in(tx, &current.id, RunState::Running, owner, update, now)?
    } else {
        update_run_if_state_in(tx, &current.id, current.state, update, now)?
    };
    if !changed {
        return Err(KernelError::new(
            ErrorCode::Conflict,
            "submit run 状态已变化，请稍后重试只读回查",
        ));
    }
    Ok(())
}

pub(super) fn finish_result(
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
    let result = submit_result(
        prepared,
        run_id,
        now,
        SubmitResultFields {
            cursor: event.seq,
            status: finish.status,
            verification: (finish.verification, finish.source),
            intent_state: finish.intent_state,
            challenge: finish.challenge,
            next: finish.next.clone(),
            warnings: finish.warnings.clone(),
        },
    );
    let result_json = serialize_result(&result)?;
    let attempts = if finish.run_state == RunState::Failed {
        run.attempts.saturating_add(1)
    } else {
        run.attempts
    };
    let update = terminal_update(finish.run_state, &run.checkpoint, &result_json, attempts);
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
    store_commit_notify(tx)?;
    Ok(result)
}

pub(super) fn status_label(status: WriteStatus) -> &'static str {
    match status {
        WriteStatus::Submitted => "submitted",
        WriteStatus::AlreadySubmitted => "already_submitted",
        WriteStatus::Rejected => "rejected",
        WriteStatus::Unknown => "unknown",
        WriteStatus::ChallengeRequired => "challenge_required",
        WriteStatus::Failed => "failed",
    }
}

pub(super) fn intent_view(state: WriteIntentState) -> WriteIntentStateView {
    match state {
        WriteIntentState::Intent => WriteIntentStateView::Intent,
        WriteIntentState::Confirmed => WriteIntentStateView::Confirmed,
        WriteIntentState::Unknown => WriteIntentStateView::Unknown,
        WriteIntentState::Failed => WriteIntentStateView::Failed,
    }
}

pub(super) fn fix_next(hint: &str) -> NextStep {
    NextStep::Fix {
        hint: hint.to_string(),
    }
}

pub(super) fn run_next(run_id: &str) -> NextStep {
    cmd_next(&["run", "resume", run_id])
}

pub(super) fn fin_failed(
    source: &str,
    next: Option<NextStep>,
    warnings: Vec<String>,
) -> Finish<'_> {
    Finish {
        status: WriteStatus::Failed,
        intent_state: WriteIntentState::Failed,
        verification: WriteVerificationState::Pending,
        source,
        run_state: RunState::Failed,
        next,
        warnings,
        challenge: None,
        response_intent: true,
    }
}

pub(super) fn fin_failed_no_intent(
    source: &str,
    next: Option<NextStep>,
    warnings: Vec<String>,
) -> Finish<'_> {
    let mut f = fin_failed(source, next, warnings);
    f.response_intent = false;
    f
}

pub(super) fn fin_submitted(source: &str, warnings: Vec<String>) -> Finish<'_> {
    Finish {
        status: WriteStatus::Submitted,
        intent_state: WriteIntentState::Confirmed,
        verification: WriteVerificationState::Submitted,
        source,
        run_state: RunState::Done,
        next: None,
        warnings,
        challenge: None,
        response_intent: true,
    }
}

pub(super) fn fin_already_submitted() -> Finish<'static> {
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
    }
}

pub(super) fn fin_rejected(next: Option<NextStep>, warnings: Vec<String>) -> Finish<'static> {
    Finish {
        status: WriteStatus::Rejected,
        intent_state: WriteIntentState::Failed,
        verification: WriteVerificationState::Rejected,
        source: "platform:submit_rejected",
        run_state: RunState::Failed,
        next,
        warnings,
        challenge: None,
        response_intent: true,
    }
}

pub(super) fn fin_unknown(
    source: &str,
    next: Option<NextStep>,
    warnings: Vec<String>,
) -> Finish<'_> {
    Finish {
        status: WriteStatus::Unknown,
        intent_state: WriteIntentState::Unknown,
        verification: WriteVerificationState::Unknown,
        source,
        run_state: RunState::Failed,
        next,
        warnings,
        challenge: None,
        response_intent: true,
    }
}

pub(super) fn rerun_next(course_keyword: &str, index: u32, class_id: &str) -> NextStep {
    let mut command = vec![
        "homework".to_string(),
        "submit".to_string(),
        course_keyword.to_string(),
        index.to_string(),
    ];
    if !class_id.trim().is_empty() {
        command.push("--clazzid".to_string());
        command.push(class_id.to_string());
    }
    command.push("--yes".to_string());
    NextStep::Command { command }
}

pub(super) struct Handoff<'a> {
    pub(super) run_id: &'a str,
    pub(super) owner: &'a str,
    pub(super) challenge: Option<Challenge>,
    pub(super) course_keyword: &'a str,
    pub(super) warnings: Vec<String>,
    pub(super) now: i64,
}

pub(super) fn finalize_handoff(
    ctx: &mut Context,
    profile_id: i64,
    prepared: &Prepared,
    handoff: Handoff<'_>,
) -> Result<WriteResult, KernelError> {
    let Handoff {
        run_id,
        owner,
        challenge,
        course_keyword,
        warnings,
        now,
    } = handoff;
    let rerun = rerun_next(
        course_keyword,
        prepared.target.index,
        &prepared.target.class_id,
    );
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
    let result = submit_result(
        prepared,
        run_id,
        now,
        SubmitResultFields {
            cursor: event.seq,
            status: WriteStatus::ChallengeRequired,
            verification: (
                WriteVerificationState::Pending,
                "platform:challenge_pending",
            ),
            intent_state: WriteIntentState::Intent,
            challenge: challenge_response,
            next: Some(rerun),
            warnings,
        },
    );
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
    store_commit_notify(tx)?;
    Ok(result)
}
