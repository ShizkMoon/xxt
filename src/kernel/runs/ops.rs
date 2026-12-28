//! Run 创建、查询、checkpoint 与租约操作。

use super::*;

impl<'a> Runs<'a> {
    pub fn new(store: &'a mut Store, notify: &'a NotifyConfig) -> Self {
        Self { store, notify }
    }

    /// 幂等创建：同一 `(profile_id, kind, input_digest)` 如果已有 `running` / `waiting` run，
    /// 直接返回该 run（`created=false`）；终态或不存在则插入新 run（`created=true`）。
    /// 查活跃与插入在同一个 `IMMEDIATE` 事务内完成，活跃唯一索引冲突时回查并复用。
    pub fn create_or_reuse(&mut self, req: CreateRun, now: i64) -> Result<CreateOutcome, RunError> {
        if req.input_digest.trim().is_empty() {
            return Err(RunError::InvalidInput("input_digest 不能为空".to_string()));
        }
        validate_checkpoint(&req.checkpoint)?;
        let kind = to_store_kind(req.kind);
        let tx = self.store.begin_immediate()?;
        if let Some(run) = find_active_run_in(&tx, req.profile_id, kind, &req.input_digest)? {
            tx.commit()?;
            return Ok(CreateOutcome {
                run,
                created: false,
            });
        }
        ensure_profile_exists_in(&tx, req.profile_id)?;
        let id = new_run_id();
        let new = NewRun {
            id: id.clone(),
            profile_id: req.profile_id,
            kind,
            input_digest: req.input_digest.clone(),
            checkpoint: req.checkpoint,
        };
        let run = match insert_run_in(&tx, &new, now) {
            Ok(run) => run,
            Err(StoreError::Conflict { .. }) => {
                if let Some(run) = find_active_run_in(&tx, req.profile_id, kind, &req.input_digest)?
                {
                    tx.commit()?;
                    return Ok(CreateOutcome {
                        run,
                        created: false,
                    });
                }
                return Err(RunError::Conflict {
                    run_id: id,
                    detail: "活跃唯一索引冲突但未找到活跃 run".to_string(),
                });
            }
            Err(err) => return Err(err.into()),
        };
        tx.commit()?;
        Ok(CreateOutcome { run, created: true })
    }

    pub fn get(&self, run_id: &str) -> Result<Run, RunError> {
        self.store.run(run_id)?.ok_or_else(|| RunError::NotFound {
            entity: "runs",
            id: run_id.to_string(),
        })
    }

    /// 跨 profile 的 run 按 `NotFound` 处理，不泄露存在性。
    pub fn get_for_profile(&self, profile_id: i64, run_id: &str) -> Result<Run, RunError> {
        self.store
            .run_for_profile(profile_id, run_id)?
            .ok_or_else(|| RunError::NotFound {
                entity: "runs",
                id: run_id.to_string(),
            })
    }

    pub fn active_runs(&self, profile_id: i64) -> Result<Vec<Run>, RunError> {
        Ok(self.store.active_runs(profile_id)?)
    }

    pub fn list_runs(
        &self,
        profile_id: i64,
        state: Option<ContractRunState>,
    ) -> Result<Vec<Run>, RunError> {
        let state = state.map(to_store_state);
        Ok(self.store.list_runs(profile_id, state)?)
    }

    pub fn recent_runs(&self, profile_id: i64, limit: u32) -> Result<Vec<Run>, RunError> {
        Ok(self.store.recent_runs(profile_id, limit)?)
    }

    /// 到期的 `waiting` run（`not_before IS NULL OR not_before <= now`），供 supervisor、
    /// `run resume` 与 `__worker` 扫描。`profile_id=None` 覆盖全部 profile。
    pub fn due_waiting_runs(
        &self,
        profile_id: Option<i64>,
        now: i64,
    ) -> Result<Vec<Run>, RunError> {
        Ok(self.store.due_waiting_runs(profile_id, now)?)
    }

    /// 租约为空或已过期的 `running` run（可接管）。
    pub fn stale_running_runs(
        &self,
        profile_id: Option<i64>,
        now: i64,
    ) -> Result<Vec<Run>, RunError> {
        Ok(self.store.stale_running_runs(profile_id, now)?)
    }

    /// `xxt.job-status/v1`：在同一个只读事务里读 run 与该 profile 的 `MAX(events.seq)`。
    /// checkpoint 仅输出字节摘要，不输出内容。
    pub fn job_status(&self, profile_id: i64, run_id: &str) -> Result<JobStatus, RunError> {
        let tx = self.store.begin_deferred()?;
        let run =
            run_for_profile_in(&tx, profile_id, run_id)?.ok_or_else(|| RunError::NotFound {
                entity: "runs",
                id: run_id.to_string(),
            })?;
        let events_cursor: i64 = tx.query_row(
            "SELECT COALESCE(MAX(seq), 0) FROM events WHERE profile_id = ?1",
            params![profile_id],
            |row| row.get(0),
        )?;
        tx.commit()?;

        job_status_from_run(&run, events_cursor)
    }

    /// 读取并校验 checkpoint JSON（不返回原始文本绕过校验）。
    pub fn read_checkpoint(&self, run_id: &str) -> Result<Value, RunError> {
        let run = self.get(run_id)?;
        validate_checkpoint(&run.checkpoint)
    }

    /// 在持有有效租约时更新 checkpoint；须在 `running` 或 active 状态。持有者不匹配或
    /// 租约过期返回 `LeaseLost`。
    pub fn update_checkpoint(
        &mut self,
        run_id: &str,
        owner: &str,
        checkpoint: &str,
        now: i64,
    ) -> Result<Run, RunError> {
        validate_owner(owner)?;
        validate_checkpoint(checkpoint)?;
        let tx = self.store.begin_immediate()?;
        let run = run_in(&tx, run_id)?.ok_or_else(|| RunError::NotFound {
            entity: "runs",
            id: run_id.to_string(),
        })?;
        if !run.state.is_active() {
            return Err(RunError::InvalidTransition {
                run_id: run_id.to_string(),
                state: run.state.as_str(),
                action: "update_checkpoint",
            });
        }
        if !has_valid_lease(&run, owner, now) {
            return Err(RunError::LeaseLost {
                run_id: run_id.to_string(),
            });
        }
        let mut values = RunUpdate::from_run(&run);
        values.checkpoint = checkpoint;
        let changed = update_run_if_leased_in(&tx, run_id, run.state, owner, &values, now)?;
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

    /// 条件认领租约：仅 active run 且原租约为空或已过期时成功。
    pub fn acquire_lease(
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
        if !run.state.is_active() {
            return Err(RunError::InvalidTransition {
                run_id: run_id.to_string(),
                state: run.state.as_str(),
                action: "acquire_lease",
            });
        }
        // 旧租约属于他人且已过期：本次认领实际是一次接管，生产 worker 路径也计入指标。
        let took_over_expired_lease = run.lease_owner.as_deref().is_some_and(|old| old != owner)
            && run.lease_until.is_none_or(|until| until <= now);
        let changed = acquire_lease_in(&tx, run_id, owner, until, now)?;
        if !changed {
            let current = run_in(&tx, run_id)?.ok_or_else(|| RunError::NotFound {
                entity: "runs",
                id: run_id.to_string(),
            })?;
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
        if took_over_expired_lease {
            if let Some(metrics) = crate::kernel::metrics::metrics_for_path(self.store.path()) {
                metrics.inc_run_lease_takeover();
            }
        }
        Ok(updated)
    }

    /// 认领 worker 租约：TTL 固定 15 s。
    pub fn acquire_worker_lease(
        &mut self,
        run_id: &str,
        owner: &str,
        now: i64,
    ) -> Result<Run, RunError> {
        self.acquire_lease(run_id, owner, WORKER_LEASE_SECS, now)
    }

    /// 接管一个租约为空或已过期的 run（未过期时返回 `LeaseHeld`）。
    pub fn takeover_expired_lease(
        &mut self,
        run_id: &str,
        owner: &str,
        lease_secs: i64,
        now: i64,
    ) -> Result<Run, RunError> {
        validate_owner(owner)?;
        validate_lease_secs(lease_secs)?;
        let run = self.get(run_id)?;
        if !run.state.is_active() {
            return Err(RunError::InvalidTransition {
                run_id: run_id.to_string(),
                state: run.state.as_str(),
                action: "takeover_expired_lease",
            });
        }
        if !lease_is_free(&run, now) {
            return Err(RunError::LeaseHeld {
                run_id: run_id.to_string(),
                lease_until: run.lease_until,
            });
        }
        self.acquire_lease(run_id, owner, lease_secs, now)
    }

    /// 续租：必须匹配当前 owner 且租约尚未过期。条件 `UPDATE` 防并发续租丢失。
    pub fn renew_lease(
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
        if !run.state.is_active() {
            return Err(RunError::LeaseLost {
                run_id: run_id.to_string(),
            });
        }
        let changed = renew_lease_in(&tx, run_id, owner, until, now)?;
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

    /// worker 心跳：续租 15 s；owner 不匹配或租约已过期返回 `LeaseLost`。
    pub fn heartbeat(&mut self, run_id: &str, owner: &str, now: i64) -> Result<Run, RunError> {
        self.renew_lease(run_id, owner, WORKER_LEASE_SECS, now)
    }

    /// 释放租约：必须匹配当前 owner 且租约未过期。
    pub fn release_lease(&mut self, run_id: &str, owner: &str, now: i64) -> Result<Run, RunError> {
        validate_owner(owner)?;
        let tx = self.store.begin_immediate()?;
        let _run = run_in(&tx, run_id)?.ok_or_else(|| RunError::NotFound {
            entity: "runs",
            id: run_id.to_string(),
        })?;
        let changed = release_lease_in(&tx, run_id, owner, now)?;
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
}
