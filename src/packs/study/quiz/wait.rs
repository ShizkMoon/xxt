//! quiz 等待状态构造与验证码处理。

use super::*;

pub(super) struct WaitPrepared<'a> {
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

pub(super) fn wait_prepared(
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

pub(super) fn wait_quiz(
    ctx: &mut Context,
    run_id: &str,
    p: &PreparedAnswer,
    reason: PauseKind,
    phase: StudyPhase,
) -> Result<JobStatus, KernelError> {
    wait_prepared(ctx, run_id, p, WaitPrepared::new(reason, phase))
}

pub(super) fn wait_rate(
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

pub(super) fn wait_intent(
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

pub(super) fn wait_submit_unknown(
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

pub(super) fn wait_rejected(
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

pub(super) fn wait_challenge(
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
pub(super) async fn plan_captcha_challenge(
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
pub(super) fn wait_captcha_plan_error(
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
pub(super) async fn await_quiz_captcha(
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
