//! Submit run 锁、租约与意图登记。

use super::*;

pub(super) fn not_found_run(run_id: &str) -> KernelError {
    kerr! { NotFound; format!("找不到 submit run：{run_id}") }
}

pub(super) fn cmd_next(args: &[&str]) -> NextStep {
    NextStep::Command {
        command: args.iter().map(|s| s.to_string()).collect(),
    }
}

pub(super) fn lock_submit_run(
    tx: &rusqlite::Transaction<'_>,
    profile_id: i64,
    input: String,
    checkpoint: String,
    now: i64,
    lease_hint: &str,
) -> Result<(Run, String), KernelError> {
    let new_run = NewRun {
        id: crate::kernel::random_hex(16),
        profile_id,
        kind: RunKind::Submit,
        input_digest: input,
        checkpoint,
    };
    let run = match find_active_run_in(tx, profile_id, RunKind::Submit, &new_run.input_digest)? {
        Some(existing) => existing,
        None => insert_run_in(tx, &new_run, now)?,
    };
    if run.state != RunState::Running {
        bail! { Conflict; "同一答案已有等待中的提交 run，请先处理它"; next cmd_next(&["run", "resume", &run.id]) }
    }
    let owner = format!("{SUBMIT_OWNER_PREFIX}{}", run.id);
    if !acquire_lease_in(
        tx,
        &run.id,
        &owner,
        now.saturating_add(SUBMIT_LEASE_MS),
        now,
    )? {
        bail! { Conflict; "同一答案的提交 run 正在被另一个执行者处理"; fix lease_hint }
    }
    let updated = run_in(tx, &run.id)?.ok_or_else(|| KernelError::internal("run 在事务内消失"))?;
    Ok((updated, owner))
}

pub(super) fn ensure_lease_held(
    tx: &rusqlite::Transaction<'_>,
    run: &Run,
    owner: &str,
    now: i64,
) -> Result<(), KernelError> {
    if run.lease_owner.as_deref() == Some(owner) && run.lease_until.is_some_and(|until| until > now)
    {
        return Ok(());
    }
    let until = now.saturating_add(SUBMIT_LEASE_MS);
    if renew_lease_in(tx, &run.id, owner, until, now)?
        || acquire_lease_in(tx, &run.id, owner, until, now)?
    {
        return Ok(());
    }
    Err(kerr! { Conflict; "submit run 租约已被其他执行者持有" })
}

pub(super) fn reserve_new_or_active(
    ctx: &mut Context,
    profile_id: i64,
    prepared: &Prepared,
    course_keyword: &str,
    now: i64,
) -> Result<Reserve, KernelError> {
    let input = submit_input_digest(prepared)?;
    let checkpoint = checkpoint_json(prepared, course_keyword)?;
    let tx = ctx.store.begin_immediate()?;
    let (run, owner) = lock_submit_run(
        &tx,
        profile_id,
        input,
        checkpoint,
        now,
        "稍后用 xxt run status 查看该 run 或运行 xxt run resume",
    )?;
    if let Some(intent) = load_in(&tx, profile_id, &prepared.business_key)
        .map_err(crate::kernel::store::StoreError::from)?
    {
        tx.rollback()
            .map_err(crate::kernel::store::StoreError::from)?;
        return Ok(Reserve::Existing(intent));
    }
    store_commit(tx)?;
    Ok(Reserve::Ready { run, owner })
}

pub(super) fn ensure_challenge_run(
    ctx: &mut Context,
    profile_id: i64,
    prepared: &Prepared,
    course_keyword: &str,
    now: i64,
) -> Result<(Run, String), KernelError> {
    let input = submit_input_digest(prepared)?;
    let checkpoint = checkpoint_json(prepared, course_keyword)?;
    let tx = ctx.store.begin_immediate()?;
    let (run, owner) = lock_submit_run(
        &tx,
        profile_id,
        input,
        checkpoint,
        now,
        "稍后用 xxt run resume 查看该 run",
    )?;
    store_commit(tx)?;
    Ok((run, owner))
}

pub(super) fn renew_or_acquire_run_lease(
    ctx: &mut Context,
    run_id: &str,
    owner: &str,
    now: i64,
) -> Result<(), KernelError> {
    let tx = ctx.store.begin_immediate()?;
    let run = run_in(&tx, run_id)?.ok_or_else(|| not_found_run(run_id))?;
    if run.kind != RunKind::Submit || run.state != RunState::Running {
        bail! { Conflict; "submit run 当前不可发送写请求" }
    }
    ensure_lease_held(&tx, &run, owner, now)?;
    store_commit(tx)?;
    Ok(())
}

/// 上传完成后、POST 前才登记写意图；已有同业务键意图时返回 `Existing`。
pub(super) fn insert_intent_on_run(
    ctx: &mut Context,
    profile_id: i64,
    prepared: &Prepared,
    run_id: &str,
    owner: &str,
    now: i64,
) -> Result<Reserve, KernelError> {
    let tx = ctx.store.begin_immediate()?;
    let run = run_in(&tx, run_id)?.ok_or_else(|| not_found_run(run_id))?;
    if run.profile_id != profile_id || run.kind != RunKind::Submit || run.state != RunState::Running
    {
        bail! { Conflict; "submit run 当前不可发送写请求" }
    }
    ensure_lease_held(&tx, &run, owner, now)?;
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
    store_commit(tx)?;
    Ok(Reserve::Ready {
        run: updated,
        owner: owner.to_string(),
    })
}

/// 附件上传期间的租约心跳：独立连接续租，LeaseLost 立即中止上传 future。
pub(super) struct SubmitLeaseHeartbeat {
    store: Arc<Mutex<Store>>,
    clock: Arc<dyn Clock>,
    notify: NotifyConfig,
    run_id: String,
    owner: String,
}

impl SubmitLeaseHeartbeat {
    pub(super) fn new(ctx: &Context, run_id: &str, owner: &str) -> Result<Self, KernelError> {
        let store = ctx.store.reopen().map_err(KernelError::from)?;
        Ok(Self {
            store: Arc::new(Mutex::new(store)),
            clock: Arc::clone(&ctx.clock),
            notify: ctx.config.notify.clone(),
            run_id: run_id.to_string(),
            owner: owner.to_string(),
        })
    }

    pub(super) fn heartbeat(&self) -> Result<(), KernelError> {
        let mut store = self
            .store
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let now = self.clock.now_unix();
        Runs::new(&mut store, &self.notify)
            .renew_lease(&self.run_id, &self.owner, SUBMIT_LEASE_MS / 1_000, now)
            .map(|_| ())
            .map_err(|err| match err {
                RunError::LeaseLost { run_id } => submit_lease_lost(&run_id),
                other => other.into(),
            })
    }
}

pub(super) fn submit_lease_lost(run_id: &str) -> KernelError {
    kerr! { Conflict; format!("submit run {run_id} 租约已丢失"); details json!({ "run_id": run_id, "lease_heartbeat": "lost" }) }
}

pub(super) fn is_submit_lease_lost(err: &KernelError) -> bool {
    err.details()
        .and_then(|details| details.get("lease_heartbeat"))
        .and_then(serde_json::Value::as_str)
        == Some("lost")
}

pub(super) async fn await_upload_with_lease<T>(
    lease: &SubmitLeaseHeartbeat,
    wait: impl Future<Output = T>,
) -> Result<T, KernelError> {
    let mut wait = std::pin::pin!(wait);
    let mut ticker = tokio::time::interval_at(
        tokio::time::Instant::now() + SUBMIT_HEARTBEAT_INTERVAL,
        SUBMIT_HEARTBEAT_INTERVAL,
    );
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        tokio::select! {
            result = &mut wait => return Ok(result),
            _ = ticker.tick() => lease.heartbeat()?,
        }
    }
}
