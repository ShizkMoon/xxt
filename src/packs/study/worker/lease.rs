//! 暂停、租约心跳、阻断与终态落库。

use super::*;

pub(super) fn pause_run(
    ctx: &mut Context,
    run_id: &str,
    owner: &str,
    state: &StudyState,
    reason: PauseKind,
    not_before: Option<i64>,
) -> Result<JobStatus, KernelError> {
    let checkpoint = state.encode()?;
    let services = crate::services::require_services(ctx)?;
    let secrets = Arc::clone(&services.secrets);
    let now = ctx.now();
    let spec =
        tx::WaitRun::new(run_id, owner, &checkpoint, reason, now).with_not_before(not_before);
    let run = tx::wait_run(&mut ctx.store, &ctx.config.notify, &secrets, spec)?;
    job_status(ctx, run.profile_id, run_id)
}

/// 遇到 9010/antispider：取图入 CAS 并建/复用绑定该 run 的 challenge。取图/建
/// challenge 失败或事务内无开放 challenge 时拒绝进入空 `waiting(captcha)`，把错误交给
/// 上层失败关闭。
pub(super) async fn pause_captcha(
    ctx: &mut Context,
    run: &RunHandle<'_>,
    state: &StudyState,
    task_point_key: &str,
) -> Result<JobStatus, KernelError> {
    let &RunHandle {
        platform,
        profile_id,
        run_id,
        owner,
        lease,
    } = run;
    let plan = match await_with_lease(
        lease,
        tx::plan_antispider_challenge(ctx, platform, profile_id, run_id, task_point_key),
    )
    .await
    {
        Err(err) => return Err(err),
        Ok(Ok(plan)) => Some(plan),
        Ok(Err(err)) if is_lease_lost(&err) => return Err(err),
        Ok(Err(err)) => {
            match err.code() {
                ErrorCode::Auth => {
                    return pause_run(ctx, run_id, owner, state, PauseKind::Auth, None);
                }
                ErrorCode::RiskControl | ErrorCode::RateLimited => {
                    let not_before = risk_not_before(&err, ctx.now());
                    return pause_run(ctx, run_id, owner, state, PauseKind::Rate, Some(not_before));
                }
                _ => {
                    tracing::warn!(
                        run_id = %run_id,
                        code = err.code().as_str(),
                        error = %err,
                        "平台安全校验图片获取失败，拒绝进入空 waiting(captcha)"
                    );
                    return Err(KernelError::new(
                    ErrorCode::Conflict,
                    format!("任务点 {task_point_key} 平台安全校验图片获取失败，未进入 waiting(captcha)"),
                )
                .with_details(json!({
                    "stage": "captcha_image",
                    "cause": err.code().as_str(),
                })));
                }
            }
        }
    };
    let checkpoint = state.encode()?;
    let services = crate::services::require_services(ctx)?;
    let secrets = Arc::clone(&services.secrets);
    let now = ctx.now();
    let mut spec = tx::WaitRun::new(run_id, owner, &checkpoint, PauseKind::Captcha, now);
    if let Some(plan) = plan.as_ref() {
        spec = spec.with_challenge(plan, true);
    }
    let run = tx::wait_run(&mut ctx.store, &ctx.config.notify, &secrets, spec)?;
    job_status(ctx, run.profile_id, run_id)
}

/// 租约心跳瞬时存储错误的最大重试次数（首次尝试之外）。
pub(super) const HEARTBEAT_MAX_RETRIES: u32 = 4;
/// 瞬时心跳错误的首轮退避毫秒数，后续按 2 倍递增（25/50/100/200 ms）。
pub(super) const HEARTBEAT_RETRY_BASE_MS: u64 = 25;

/// discovery 等长翻页期间共用的心跳句柄：独立连接续租当前 owner。
/// 每章只派发新的回调闭包，不重复打开连接。
pub(crate) struct LeaseHeartbeat {
    store: Arc<Mutex<Store>>,
    clock: Arc<dyn Clock>,
    notify: NotifyConfig,
    run_id: String,
    owner: String,
}

impl LeaseHeartbeat {
    pub(crate) fn new(ctx: &Context, run_id: &str, owner: &str) -> Result<Self, KernelError> {
        let store = ctx.store.reopen().map_err(KernelError::from)?;
        Ok(Self {
            store: Arc::new(Mutex::new(store)),
            clock: Arc::clone(&ctx.clock),
            notify: ctx.config.notify.clone(),
            run_id: run_id.to_string(),
            owner: owner.to_string(),
        })
    }

    /// 同步续租一次：LeaseLost 立即返回带标记错误；瞬时存储故障有界重试。
    pub(crate) fn heartbeat(&self) -> Result<(), KernelError> {
        let mut store = self
            .store
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        heartbeat_with_retry(
            &mut store,
            &self.notify,
            &self.run_id,
            &self.owner,
            self.clock.as_ref(),
        )
    }

    pub(crate) fn callback(&self) -> impl FnMut() -> Result<(), KernelError> + Send + 'static {
        let store = Arc::clone(&self.store);
        let clock = Arc::clone(&self.clock);
        let notify = self.notify.clone();
        let run_id = self.run_id.clone();
        let owner = self.owner.clone();
        move || {
            let mut store = store
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            heartbeat_with_retry(&mut store, &notify, &run_id, &owner, clock.as_ref())
        }
    }
}

/// 在等待一个 future 完成期间周期续租；future 完成、出错或租约丢失时立刻释放 ticker。
/// 心跳失败会取消 future 并返回错误；同一时刻只有一个心跳写，不派生后台任务。
pub(crate) async fn await_with_lease<T>(
    lease: &LeaseHeartbeat,
    wait: impl Future<Output = T>,
) -> Result<T, KernelError> {
    let mut wait = std::pin::pin!(wait);
    let mut ticker = tokio::time::interval_at(
        tokio::time::Instant::now() + LEASE_HEARTBEAT_INTERVAL,
        LEASE_HEARTBEAT_INTERVAL,
    );
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        tokio::select! {
            result = &mut wait => return Ok(result),
            _ = ticker.tick() => lease.heartbeat()?,
        }
    }
}

/// 租约丢失（续租或写操作失败）标记；调用方不得再写 run/checkpoint/平台。
pub(crate) fn is_lease_lost(err: &KernelError) -> bool {
    lease_heartbeat_tag(err) == Some("lost")
}

/// 心跳瞬时存储故障重试耗尽：转可恢复等待，不把 run fail_run。
pub(crate) fn is_lease_storage_unavailable(err: &KernelError) -> bool {
    lease_heartbeat_tag(err) == Some("storage_exhausted")
}

pub(super) fn lease_heartbeat_tag(err: &KernelError) -> Option<&str> {
    err.details()
        .and_then(|details| details.get("lease_heartbeat"))
        .and_then(serde_json::Value::as_str)
}

/// 心跳存储瞬时故障（SQLITE_BUSY、锁冲突、IO/事件写入失败）可重试；
/// 租约丢失必须立即中止，不能吞掉或掩盖。
pub(super) fn is_retryable_heartbeat_error(err: &RunError) -> bool {
    matches!(
        err,
        RunError::Store(_) | RunError::Sqlite(_) | RunError::Event(_)
    )
}

pub(super) fn tag_lease_lost(err: RunError) -> KernelError {
    let mapped: KernelError = err.into();
    let mut details = mapped.details().cloned().unwrap_or_else(|| json!({}));
    if let Some(object) = details.as_object_mut() {
        object.insert("lease_heartbeat".to_string(), json!("lost"));
    }
    let mut tagged =
        KernelError::new(mapped.code(), mapped.message().to_string()).with_details(details);
    if let Some(next) = mapped.next().cloned() {
        tagged = tagged.with_next(next);
    }
    tagged
}

pub(super) fn lease_storage_unavailable(run_id: &str, err: &RunError) -> KernelError {
    KernelError::new(
        ErrorCode::Internal,
        format!("run {run_id} 租约心跳存储暂不可用：{err}"),
    )
    .with_details(json!({
        "run_id": run_id,
        "lease_heartbeat": "storage_exhausted",
    }))
}

pub(super) fn run_heartbeat_with_retry<F>(run_id: &str, mut attempt: F) -> Result<(), KernelError>
where
    F: FnMut() -> Result<(), RunError>,
{
    let mut retries = 0u32;
    loop {
        match attempt() {
            Ok(()) => return Ok(()),
            Err(err) if matches!(err, RunError::LeaseLost { .. }) => {
                return Err(tag_lease_lost(err));
            }
            Err(err) if is_retryable_heartbeat_error(&err) => {
                if retries >= HEARTBEAT_MAX_RETRIES {
                    return Err(lease_storage_unavailable(run_id, &err));
                }
                let delay = HEARTBEAT_RETRY_BASE_MS << retries;
                std::thread::sleep(Duration::from_millis(delay));
                retries += 1;
            }
            Err(err) => return Err(map_run_error(err)),
        }
    }
}

pub(super) fn heartbeat_with_retry(
    store: &mut Store,
    notify: &NotifyConfig,
    run_id: &str,
    owner: &str,
    clock: &dyn Clock,
) -> Result<(), KernelError> {
    run_heartbeat_with_retry(run_id, || {
        let now = clock.now_unix();
        Runs::new(store, notify)
            .heartbeat(run_id, owner, now)
            .map(|_| ())
    })
}

/// 剩余未完成项全部不可自动完成：进入 `waiting(manual)` 并写安全摘要，不标 done/通过。
pub(super) fn block_run(
    ctx: &mut Context,
    profile_id: i64,
    run_id: &str,
    owner: &str,
    state: &mut StudyState,
) -> Result<JobStatus, KernelError> {
    for point in &mut state.task_points {
        if point.status != TaskStatus::Passed
            && !point.kind.is_auto_executable()
            && point.blocked_reason.is_none()
        {
            point.blocked_reason = Some(TaskBlockReason::TaskKindUnsupported);
        }
    }
    let checkpoint = state.encode()?;
    let result = tx::result_json(&state.result_value())?;
    let services = crate::services::require_services(ctx)?;
    let secrets = Arc::clone(&services.secrets);
    let now = ctx.now();
    let spec =
        tx::WaitRun::new(run_id, owner, &checkpoint, PauseKind::Manual, now).with_result(&result);
    tx::wait_run(&mut ctx.store, &ctx.config.notify, &secrets, spec)?;
    job_status(ctx, profile_id, run_id)
}

pub(super) fn persist_state(
    ctx: &mut Context,
    run_id: &str,
    owner: &str,
    state: &StudyState,
) -> Result<Run, KernelError> {
    let text = state.encode()?;
    let now = ctx.now();
    let mut runs = Runs::new(&mut ctx.store, &ctx.config.notify);
    runs.update_checkpoint(run_id, owner, &text, now)
        .map_err(map_run_error)
}

pub(super) fn complete_run(
    ctx: &mut Context,
    profile_id: i64,
    run_id: &str,
    owner: &str,
    state: &StudyState,
) -> Result<JobStatus, KernelError> {
    persist_state(ctx, run_id, owner, state)?;
    let now = ctx.now();
    let mut runs = Runs::new(&mut ctx.store, &ctx.config.notify);
    runs.complete(run_id, owner, Some(state.result_value()), None, now)
        .map_err(map_run_error)?;
    runs.job_status(profile_id, run_id).map_err(map_run_error)
}

pub(super) fn fail_run(
    ctx: &mut Context,
    profile_id: i64,
    run_id: &str,
    owner: &str,
    state: &StudyState,
    err: KernelError,
) -> Result<JobStatus, KernelError> {
    if is_lease_lost(&err) {
        return Err(err);
    }
    let mut failed_state = state.clone();
    failed_state.phase = StudyPhase::Failed;
    if let Ok(text) = failed_state.encode() {
        let now = ctx.now();
        let mut runs = Runs::new(&mut ctx.store, &ctx.config.notify);
        let _ = runs.update_checkpoint(run_id, owner, &text, now);
    }
    let now = ctx.now();
    let mut runs = Runs::new(&mut ctx.store, &ctx.config.notify);
    match runs.fail(run_id, Some(owner), err.next().cloned(), now) {
        Ok(_) => {
            let _ = job_status(ctx, profile_id, run_id);
            Err(err)
        }
        Err(run_err) => Err(map_run_error(run_err)),
    }
}

/// 把 worker 内层错误归类成等待（captcha/rate/auth）或失败。等待返回 `Ok(job-status)`。
pub(super) async fn settle_error(
    ctx: &mut Context,
    run: &RunHandle<'_>,
    state: &StudyState,
    err: KernelError,
) -> Result<JobStatus, KernelError> {
    let &RunHandle {
        platform: _,
        profile_id,
        run_id,
        owner,
        lease: _,
    } = run;
    if let Some(heartbeat) = err
        .details()
        .and_then(|details| details.get("lease_heartbeat"))
        .and_then(|value| value.as_str())
    {
        return match heartbeat {
            // 租约已被接管/失效：立即中止，不 fail_run、不写任何状态。
            "lost" => Err(err),
            // 存储瞬时故障重试耗尽：转可恢复等待；wait_run 仍按 owner+租约条件更新。
            _ => {
                let not_before = ctx.now().saturating_add(RISK_WAIT_FALLBACK_SECS);
                pause_run(ctx, run_id, owner, state, PauseKind::Rate, Some(not_before))
            }
        };
    }
    match err.code() {
        ErrorCode::Captcha => {
            let mut next = state.clone();
            if next.phase == StudyPhase::QuizSubmit || next.phase == StudyPhase::QuizWait {
                next.phase = StudyPhase::QuizCaptcha;
            }
            let task_key = next
                .current_task()
                .map(|point| point.key.clone())
                .unwrap_or_else(|| "run".to_string());
            pause_captcha(ctx, run, &next, &task_key).await
        }
        ErrorCode::RiskControl | ErrorCode::RateLimited => {
            let now = ctx.now();
            let not_before = risk_not_before(&err, now);
            pause_run(ctx, run_id, owner, state, PauseKind::Rate, Some(not_before))
        }
        ErrorCode::Auth => pause_run(ctx, run_id, owner, state, PauseKind::Auth, None),
        _ => {
            let _ = profile_id;
            fail_run(ctx, profile_id, run_id, owner, state, err)
        }
    }
}
