//! quiz 提交错误分类、等待与失败收束。

use super::*;

pub(super) async fn handle_pre_submit_error(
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

pub(super) fn handle_submit_error(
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
pub(super) fn fail_prepared(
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
pub(super) fn lease_storage_wait(
    ctx: &mut Context,
    run_id: &str,
    prepared: &PreparedAnswer,
) -> Result<JobStatus, KernelError> {
    let not_before = ctx.now().saturating_add(60);
    let phase = prepared.state.phase;
    wait_rate(ctx, run_id, prepared, not_before, phase)
}

/// 提交阶段的终态失败：返回 job-status（state=failed），不重发旧写。
pub(super) fn fail_prepared_status(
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

pub(super) fn fail_unknown_status(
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
pub(super) fn ensure_lease(
    ctx: &mut Context,
    run_id: &str,
    owner: &str,
) -> Result<(), KernelError> {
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

pub(super) fn looks_already_submitted(msg: &str) -> bool {
    msg.contains("已提交") || msg.contains("已作答") || msg.contains("已交卷")
}

pub(super) fn terminal_rejection(msg: &str) -> bool {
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

pub(super) fn head_text(raw: &str, limit: usize) -> String {
    let text: String = raw.chars().take(limit).collect();
    text.trim().to_string()
}

pub(super) fn risk_not_before(err: &KernelError, now: i64) -> i64 {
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
