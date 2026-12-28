//! Run 状态迁移：等待、恢复、完成、失败与写未知对账。

use super::*;

impl<'a> Runs<'a> {
    /// `running -> waiting`：必须持有有效租约；清租约，写 `waiting_reason`、`not_before`
    /// 与可选的新 checkpoint，并在同一事务追加 `run.waiting` 事件与 outbox。
    pub fn wait(&mut self, req: WaitRequest, now: i64) -> Result<Run, RunError> {
        validate_owner(&req.owner)?;
        match (req.reason, req.not_before.is_some()) {
            (PauseKind::Rate | PauseKind::Window, false) => {
                return Err(RunError::InvalidInput(format!(
                    "waiting({}) 必须给出 not_before",
                    req.reason.as_str()
                )));
            }
            (PauseKind::Answer | PauseKind::Manual | PauseKind::Auth, true) => {
                return Err(RunError::InvalidInput(format!(
                    "waiting({}) 不得带 not_before",
                    req.reason.as_str()
                )));
            }
            _ => {}
        }
        if let Some(checkpoint) = req.checkpoint.as_deref() {
            validate_checkpoint(checkpoint)?;
        }
        let tx = self.store.begin_immediate()?;
        let run = run_in(&tx, &req.run_id)?.ok_or_else(|| RunError::NotFound {
            entity: "runs",
            id: req.run_id.clone(),
        })?;
        if run.state != RunState::Running {
            return Err(RunError::InvalidTransition {
                run_id: req.run_id.clone(),
                state: run.state.as_str(),
                action: "wait",
            });
        }
        if !has_valid_lease(&run, &req.owner, now) {
            return Err(RunError::LeaseLost {
                run_id: req.run_id.clone(),
            });
        }
        let reason = to_store_reason(req.reason);
        let checkpoint_text = req.checkpoint.as_deref().unwrap_or(&run.checkpoint);
        let mut values = RunUpdate::from_run(&run);
        values.state = RunState::Waiting;
        values.waiting_reason = Some(reason);
        values.not_before = req.not_before;
        values.checkpoint = checkpoint_text;
        values.lease_owner = None;
        values.lease_until = None;
        let changed = update_run_if_leased_in(
            &tx,
            &req.run_id,
            RunState::Running,
            &req.owner,
            &values,
            now,
        )?;
        if !changed {
            let current = run_in(&tx, &req.run_id)?.ok_or_else(|| RunError::NotFound {
                entity: "runs",
                id: req.run_id.clone(),
            })?;
            if current.state != RunState::Running {
                return Err(RunError::InvalidTransition {
                    run_id: req.run_id.clone(),
                    state: current.state.as_str(),
                    action: "wait",
                });
            }
            return Err(RunError::LeaseLost {
                run_id: req.run_id.clone(),
            });
        }
        let payload = EventPayload::RunWaiting(RunWaitingData {
            reason: req.reason,
            cause: req.cause,
        });
        record_event_in_tx(&tx, run.profile_id, &req.run_id, &payload, self.notify, now)?;
        let updated = run_in(&tx, &req.run_id)?.ok_or_else(|| RunError::NotFound {
            entity: "runs",
            id: req.run_id.clone(),
        })?;
        tx.commit()?;
        crate::kernel::events::notify_event_written();
        Ok(updated)
    }

    /// `waiting -> running`：`not_before` 为空或已到期且无有效租约时，写入新租约并恢复
    /// `running`。未到期返回 `NotDue`（409 + `NextStep::Retry`），租约被占返回 `LeaseHeld`。
    pub fn resume_waiting(
        &mut self,
        run_id: &str,
        owner: &str,
        lease_secs: i64,
        now: i64,
    ) -> Result<Run, RunError> {
        validate_owner(owner)?;
        validate_lease_secs(lease_secs)?;
        let until = lease_until(now, lease_secs)?;
        let tx = self.store.begin_immediate()?;
        let run = run_in(&tx, run_id)?.ok_or_else(|| RunError::NotFound {
            entity: "runs",
            id: run_id.to_string(),
        })?;
        if run.state != RunState::Waiting {
            return Err(RunError::InvalidTransition {
                run_id: run_id.to_string(),
                state: run.state.as_str(),
                action: "resume_waiting",
            });
        }
        if !matches!(
            run.waiting_reason,
            Some(
                WaitingReason::Window
                    | WaitingReason::Rate
                    | WaitingReason::Manual
                    | WaitingReason::Auth
                    | WaitingReason::Captcha
            )
        ) {
            return Err(RunError::InvalidTransition {
                run_id: run_id.to_string(),
                state: run.state.as_str(),
                action: "resume_waiting",
            });
        }
        if let Some(not_before) = run.not_before {
            if not_before > now {
                return Err(RunError::NotDue {
                    run_id: run_id.to_string(),
                    not_before,
                    now,
                });
            }
        }
        if !lease_is_free(&run, now) {
            return Err(RunError::LeaseHeld {
                run_id: run_id.to_string(),
                lease_until: run.lease_until,
            });
        }
        let mut values = RunUpdate::from_run(&run);
        values.state = RunState::Running;
        values.waiting_reason = None;
        values.not_before = None;
        values.lease_owner = Some(owner);
        values.lease_until = Some(until);
        let changed = update_waiting_resume_in(&tx, run_id, &values, now)?;
        if !changed {
            let current = run_in(&tx, run_id)?.ok_or_else(|| RunError::NotFound {
                entity: "runs",
                id: run_id.to_string(),
            })?;
            if current.state != RunState::Waiting {
                return Err(RunError::InvalidTransition {
                    run_id: run_id.to_string(),
                    state: current.state.as_str(),
                    action: "resume_waiting",
                });
            }
            if let Some(not_before) = current.not_before {
                if not_before > now {
                    return Err(RunError::NotDue {
                        run_id: run_id.to_string(),
                        not_before,
                        now,
                    });
                }
            }
            return Err(RunError::LeaseHeld {
                run_id: run_id.to_string(),
                lease_until: current.lease_until,
            });
        }
        let updated = run_in(&tx, run_id)?.ok_or_else(|| RunError::NotFound {
            entity: "runs",
            id: run_id.to_string(),
        })?;
        tx.commit()?;
        Ok(updated)
    }

    /// `running -> done`：必须持有有效租约；写可选结果 JSON、清 lease / 等待字段，并在同一
    /// 事务追加 `run.done` 事件与 outbox。
    pub fn complete(
        &mut self,
        run_id: &str,
        owner: &str,
        result: Option<Value>,
        next: Option<NextStep>,
        now: i64,
    ) -> Result<Run, RunError> {
        validate_owner(owner)?;
        let result_json = serialize_result(&result)?;
        let tx = self.store.begin_immediate()?;
        let run = run_in(&tx, run_id)?.ok_or_else(|| RunError::NotFound {
            entity: "runs",
            id: run_id.to_string(),
        })?;
        if run.state != RunState::Running {
            return Err(RunError::InvalidTransition {
                run_id: run_id.to_string(),
                state: run.state.as_str(),
                action: "complete",
            });
        }
        if !has_valid_lease(&run, owner, now) {
            return Err(RunError::LeaseLost {
                run_id: run_id.to_string(),
            });
        }
        let mut values = RunUpdate::from_run(&run);
        values.state = RunState::Done;
        values.waiting_reason = None;
        values.not_before = None;
        values.result = result_json.as_deref();
        values.lease_owner = None;
        values.lease_until = None;
        let changed = update_run_if_leased_in(&tx, run_id, RunState::Running, owner, &values, now)?;
        if !changed {
            return Err(RunError::LeaseLost {
                run_id: run_id.to_string(),
            });
        }
        let payload = EventPayload::RunDone(RunEventData { next });
        record_event_in_tx(&tx, run.profile_id, run_id, &payload, self.notify, now)?;
        let updated = run_in(&tx, run_id)?.ok_or_else(|| RunError::NotFound {
            entity: "runs",
            id: run_id.to_string(),
        })?;
        tx.commit()?;
        crate::kernel::events::notify_event_written();
        Ok(updated)
    }

    /// `running|waiting -> failed`：`attempts += 1`，清租约与等待字段，同一事务追加
    /// `run.failed` 事件。`running` 必须提供持有有效租约的 owner；`waiting` 可无 owner，
    /// 但若有有效 claim 租约则必须匹配（避免覆盖正在进行的认领）。
    pub fn fail(
        &mut self,
        run_id: &str,
        owner: Option<&str>,
        next: Option<NextStep>,
        now: i64,
    ) -> Result<Run, RunError> {
        if let Some(owner) = owner {
            validate_owner(owner)?;
        }
        let tx = self.store.begin_immediate()?;
        let run = run_in(&tx, run_id)?.ok_or_else(|| RunError::NotFound {
            entity: "runs",
            id: run_id.to_string(),
        })?;
        let attempts = run
            .attempts
            .checked_add(1)
            .ok_or_else(|| RunError::InvalidInput("attempts 溢出".to_string()))?;
        let expected = match run.state {
            RunState::Running => {
                let owner = owner.ok_or_else(|| RunError::LeaseLost {
                    run_id: run_id.to_string(),
                })?;
                if !has_valid_lease(&run, owner, now) {
                    return Err(RunError::LeaseLost {
                        run_id: run_id.to_string(),
                    });
                }
                RunState::Running
            }
            RunState::Waiting => {
                if let Some(owner) = owner {
                    if !has_valid_lease(&run, owner, now) {
                        return Err(RunError::LeaseLost {
                            run_id: run_id.to_string(),
                        });
                    }
                } else if !lease_is_free(&run, now) {
                    return Err(RunError::LeaseHeld {
                        run_id: run_id.to_string(),
                        lease_until: run.lease_until,
                    });
                }
                RunState::Waiting
            }
            other => {
                return Err(RunError::InvalidTransition {
                    run_id: run_id.to_string(),
                    state: other.as_str(),
                    action: "fail",
                });
            }
        };
        let mut values = RunUpdate::from_run(&run);
        values.state = RunState::Failed;
        values.waiting_reason = None;
        values.not_before = None;
        values.attempts = attempts;
        values.lease_owner = None;
        values.lease_until = None;
        let changed = if expected == RunState::Running {
            update_run_if_leased_in(
                &tx,
                run_id,
                RunState::Running,
                owner.expect("running 分支已校验 owner"),
                &values,
                now,
            )?
        } else {
            update_run_if_state_in(&tx, run_id, RunState::Waiting, &values, now)?
        };
        if !changed {
            return Err(RunError::Conflict {
                run_id: run_id.to_string(),
                detail: "状态迁移条件未命中".to_string(),
            });
        }
        let payload = EventPayload::RunFailed(RunEventData { next });
        record_event_in_tx(&tx, run.profile_id, run_id, &payload, self.notify, now)?;
        let updated = run_in(&tx, run_id)?.ok_or_else(|| RunError::NotFound {
            entity: "runs",
            id: run_id.to_string(),
        })?;
        tx.commit()?;
        crate::kernel::events::notify_event_written();
        Ok(updated)
    }

    /// `failed -> dead`：仅失败状态可标记为耗尽；清租约并追加 `run.dead` 事件。
    pub fn mark_dead(
        &mut self,
        run_id: &str,
        next: Option<NextStep>,
        now: i64,
    ) -> Result<Run, RunError> {
        let tx = self.store.begin_immediate()?;
        let run = run_in(&tx, run_id)?.ok_or_else(|| RunError::NotFound {
            entity: "runs",
            id: run_id.to_string(),
        })?;
        if run.state != RunState::Failed {
            return Err(RunError::InvalidTransition {
                run_id: run_id.to_string(),
                state: run.state.as_str(),
                action: "mark_dead",
            });
        }
        let mut values = RunUpdate::from_run(&run);
        values.state = RunState::Dead;
        values.waiting_reason = None;
        values.not_before = None;
        values.lease_owner = None;
        values.lease_until = None;
        let changed = update_run_if_state_in(&tx, run_id, RunState::Failed, &values, now)?;
        if !changed {
            return Err(RunError::Conflict {
                run_id: run_id.to_string(),
                detail: "状态迁移条件未命中".to_string(),
            });
        }
        let payload = EventPayload::RunDead(RunEventData { next });
        record_event_in_tx(&tx, run.profile_id, run_id, &payload, self.notify, now)?;
        let updated = run_in(&tx, run_id)?.ok_or_else(|| RunError::NotFound {
            entity: "runs",
            id: run_id.to_string(),
        })?;
        tx.commit()?;
        crate::kernel::events::notify_event_written();
        Ok(updated)
    }

    /// `running|waiting -> cancelled`：清等待字段与租约，同一事务追加 `run.cancelled` 事件。
    /// `owner` 为 `Some` 时必须匹配有效租约；`None` 表示用户强制取消。
    pub fn cancel(
        &mut self,
        run_id: &str,
        owner: Option<&str>,
        next: Option<NextStep>,
        now: i64,
    ) -> Result<Run, RunError> {
        if let Some(owner) = owner {
            validate_owner(owner)?;
        }
        let tx = self.store.begin_immediate()?;
        let run = run_in(&tx, run_id)?.ok_or_else(|| RunError::NotFound {
            entity: "runs",
            id: run_id.to_string(),
        })?;
        if !run.state.is_active() {
            return Err(RunError::InvalidTransition {
                run_id: run_id.to_string(),
                state: run.state.as_str(),
                action: "cancel",
            });
        }
        if let Some(owner) = owner {
            if !has_valid_lease(&run, owner, now) {
                return Err(RunError::LeaseLost {
                    run_id: run_id.to_string(),
                });
            }
        }
        let expected = run.state;
        let mut values = RunUpdate::from_run(&run);
        values.state = RunState::Cancelled;
        values.waiting_reason = None;
        values.not_before = None;
        values.lease_owner = None;
        values.lease_until = None;
        let changed = update_run_if_state_in(&tx, run_id, expected, &values, now)?;
        if !changed {
            return Err(RunError::Conflict {
                run_id: run_id.to_string(),
                detail: "状态迁移条件未命中".to_string(),
            });
        }
        let payload = EventPayload::RunCancelled(RunEventData { next });
        record_event_in_tx(&tx, run.profile_id, run_id, &payload, self.notify, now)?;
        let updated = run_in(&tx, run_id)?.ok_or_else(|| RunError::NotFound {
            entity: "runs",
            id: run_id.to_string(),
        })?;
        tx.commit()?;
        crate::kernel::events::notify_event_written();
        Ok(updated)
    }

    /// 清租约但保持 `running`：quiz 提交通过但还有后续任务点时，由 worker 继续推进。
    /// 必须持有有效租约；可选地同事务更新 checkpoint，不发事件。
    pub fn continue_running(
        &mut self,
        run_id: &str,
        owner: &str,
        checkpoint: Option<&str>,
        now: i64,
    ) -> Result<Run, RunError> {
        validate_owner(owner)?;
        if let Some(checkpoint) = checkpoint {
            validate_checkpoint(checkpoint)?;
        }
        let tx = self.store.begin_immediate()?;
        let run = run_in(&tx, run_id)?.ok_or_else(|| RunError::NotFound {
            entity: "runs",
            id: run_id.to_string(),
        })?;
        if run.state != RunState::Running {
            return Err(RunError::InvalidTransition {
                run_id: run_id.to_string(),
                state: run.state.as_str(),
                action: "continue_running",
            });
        }
        if !has_valid_lease(&run, owner, now) {
            return Err(RunError::LeaseLost {
                run_id: run_id.to_string(),
            });
        }
        let checkpoint_text = checkpoint.unwrap_or(&run.checkpoint);
        let mut values = RunUpdate::from_run(&run);
        values.checkpoint = checkpoint_text;
        values.lease_owner = None;
        values.lease_until = None;
        let changed = update_run_if_leased_in(&tx, run_id, RunState::Running, owner, &values, now)?;
        if !changed {
            return Err(RunError::LeaseLost {
                run_id: run_id.to_string(),
            });
        }
        let updated = run_in(&tx, run_id)?.ok_or_else(|| RunError::NotFound {
            entity: "runs",
            id: run_id.to_string(),
        })?;
        tx.commit()?;
        Ok(updated)
    }

    /// `failed(WriteUnknown)` 只读回查后的显式迁移：仅接受 `failed` 源状态，可转 `done`
    /// 或 `waiting(answer)` / `running`，或保持 `failed` 不动。不重发旧写。
    pub fn reconcile_failed_write_unknown(
        &mut self,
        run_id: &str,
        resolution: WriteUnknownResolution,
        now: i64,
    ) -> Result<Run, RunError> {
        match &resolution {
            WriteUnknownResolution::WaitingAnswer {
                checkpoint: Some(checkpoint),
                ..
            }
            | WriteUnknownResolution::Running {
                checkpoint: Some(checkpoint),
            } => {
                validate_checkpoint(checkpoint)?;
            }
            _ => {}
        }
        let tx = self.store.begin_immediate()?;
        let run = run_in(&tx, run_id)?.ok_or_else(|| RunError::NotFound {
            entity: "runs",
            id: run_id.to_string(),
        })?;
        if run.state != RunState::Failed {
            return Err(RunError::InvalidTransition {
                run_id: run_id.to_string(),
                state: run.state.as_str(),
                action: "reconcile_failed_write_unknown",
            });
        }
        match resolution {
            WriteUnknownResolution::StillFailed => {
                tx.commit()?;
                return Ok(run);
            }
            WriteUnknownResolution::Done { result, next } => {
                let result_json = serialize_result(&result)?;
                let mut values = RunUpdate::from_run(&run);
                values.state = RunState::Done;
                values.waiting_reason = None;
                values.not_before = None;
                values.result = result_json.as_deref();
                values.lease_owner = None;
                values.lease_until = None;
                let changed = update_run_if_state_in(&tx, run_id, RunState::Failed, &values, now)?;
                if !changed {
                    return Err(RunError::Conflict {
                        run_id: run_id.to_string(),
                        detail: "状态迁移条件未命中".to_string(),
                    });
                }
                let payload = EventPayload::RunDone(RunEventData { next });
                record_event_in_tx(&tx, run.profile_id, run_id, &payload, self.notify, now)?;
            }
            WriteUnknownResolution::Running { checkpoint } => {
                let checkpoint_text = checkpoint.as_deref().unwrap_or(&run.checkpoint);
                let mut values = RunUpdate::from_run(&run);
                values.state = RunState::Running;
                values.waiting_reason = None;
                values.not_before = None;
                values.checkpoint = checkpoint_text;
                values.lease_owner = None;
                values.lease_until = None;
                let changed = update_run_if_state_in(&tx, run_id, RunState::Failed, &values, now)?;
                if !changed {
                    return Err(RunError::Conflict {
                        run_id: run_id.to_string(),
                        detail: "状态迁移条件未命中".to_string(),
                    });
                }
            }
            WriteUnknownResolution::WaitingAnswer { checkpoint, cause } => {
                let checkpoint_text = checkpoint.as_deref().unwrap_or(&run.checkpoint);
                let mut values = RunUpdate::from_run(&run);
                values.state = RunState::Waiting;
                values.waiting_reason = Some(WaitingReason::Answer);
                values.not_before = None;
                values.checkpoint = checkpoint_text;
                values.lease_owner = None;
                values.lease_until = None;
                let changed = update_run_if_state_in(&tx, run_id, RunState::Failed, &values, now)?;
                if !changed {
                    return Err(RunError::Conflict {
                        run_id: run_id.to_string(),
                        detail: "状态迁移条件未命中".to_string(),
                    });
                }
                let payload = EventPayload::RunWaiting(RunWaitingData {
                    reason: PauseKind::Answer,
                    cause: cause.or(Some(WaitingCause::Reconciled)),
                });
                record_event_in_tx(&tx, run.profile_id, run_id, &payload, self.notify, now)?;
            }
        }
        let updated = run_in(&tx, run_id)?.ok_or_else(|| RunError::NotFound {
            entity: "runs",
            id: run_id.to_string(),
        })?;
        tx.commit()?;
        crate::kernel::events::notify_event_written();
        Ok(updated)
    }
}
