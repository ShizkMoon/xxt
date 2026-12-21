//! `runs` 读写：新建、按 id 读取、按 profile 与状态列表、状态更新。
//!
//! 活跃唯一性由部分索引 `runs_active(profile_id, kind, input_digest) WHERE state IN
//! ('running','waiting')` 在库里兜底：同一 profile 同一类 durable 执行的同一份输入最多一个
//! 在跑；终态或取消后同摘要可以重新建 run。

use rusqlite::{params, OptionalExtension, Row};

use super::{map_write_error, NewRun, Run, RunKind, RunState, Store, StoreError, WaitingReason};

const COLUMNS: &str =
    "id, profile_id, kind, state, waiting_reason, not_before, checkpoint, result, \
                       input_digest, attempts, lease_owner, lease_until, created_at, updated_at";

fn run_row(row: &Row<'_>) -> rusqlite::Result<Run> {
    Ok(Run {
        id: row.get(0)?,
        profile_id: row.get(1)?,
        kind: row.get(2)?,
        state: row.get(3)?,
        waiting_reason: row.get(4)?,
        not_before: row.get(5)?,
        checkpoint: row.get(6)?,
        result: row.get(7)?,
        input_digest: row.get(8)?,
        attempts: row.get(9)?,
        lease_owner: row.get(10)?,
        lease_until: row.get(11)?,
        created_at: row.get(12)?,
        updated_at: row.get(13)?,
    })
}

impl Store {
    /// 新建一个 `running` 的 run。活跃唯一索引冲突时返回 `Conflict`；
    /// `profile_id` 不存在时外键约束同样归为 `Conflict`。
    pub fn create_run(&mut self, new: NewRun, now: i64) -> Result<Run, StoreError> {
        self.conn()
            .execute(
                "INSERT INTO runs (id, profile_id, kind, state, waiting_reason, not_before,
                                   checkpoint, result, input_digest, attempts, lease_owner,
                                   lease_until, created_at, updated_at)
                 VALUES (?1, ?2, ?3, 'running', NULL, NULL, ?4, NULL, ?5, 0, NULL, NULL, ?6, ?6)",
                params![
                    new.id,
                    new.profile_id,
                    new.kind,
                    new.checkpoint,
                    new.input_digest,
                    now
                ],
            )
            .map_err(|err| map_write_error("runs", err))?;
        self.run(&new.id)?.ok_or_else(|| StoreError::NotFound {
            entity: "runs",
            id: new.id,
        })
    }

    /// 按 id 读；没有返回 `None`。
    pub fn run(&self, id: &str) -> Result<Option<Run>, StoreError> {
        run_in(self.conn(), id)
    }

    /// 按 id 读且要求属于 `profile_id`；不存在或不属于该 profile 都由调用方映射为 `NotFound`。
    pub fn run_for_profile(&self, profile_id: i64, id: &str) -> Result<Option<Run>, StoreError> {
        run_for_profile_in(self.conn(), profile_id, id)
    }

    /// 找同 `(profile_id, kind, input_digest)` 的活跃 run（`running` / `waiting`）。
    pub fn active_run(
        &self,
        profile_id: i64,
        kind: RunKind,
        input_digest: &str,
    ) -> Result<Option<Run>, StoreError> {
        find_active_run_in(self.conn(), profile_id, kind, input_digest)
    }

    /// profile 的活跃 run（`running` / `waiting`），按 `created_at ASC, id ASC`。
    pub fn active_runs(&self, profile_id: i64) -> Result<Vec<Run>, StoreError> {
        let mut stmt = self.conn().prepare(&format!(
            "SELECT {COLUMNS} FROM runs
             WHERE profile_id = ?1 AND state IN ('running', 'waiting')
             ORDER BY created_at ASC, id ASC"
        ))?;
        let rows = stmt.query_map(params![profile_id], run_row)?;
        let mut runs = Vec::new();
        for row in rows {
            runs.push(row?);
        }
        Ok(runs)
    }

    /// 所有 profile 的活跃（`running` / `waiting`）run；`temp.clean` 保护集用。
    pub fn active_runs_all(&self) -> Result<Vec<Run>, StoreError> {
        let mut stmt = self.conn().prepare(&format!(
            "SELECT {COLUMNS} FROM runs
             WHERE state IN ('running', 'waiting')
             ORDER BY profile_id ASC, created_at ASC, id ASC"
        ))?;
        let rows = stmt.query_map([], run_row)?;
        let mut runs = Vec::new();
        for row in rows {
            runs.push(row?);
        }
        Ok(runs)
    }

    /// profile 最近更新的 run，按 `updated_at DESC, created_at DESC, id DESC`。
    pub fn recent_runs(&self, profile_id: i64, limit: u32) -> Result<Vec<Run>, StoreError> {
        if limit == 0 {
            return Err(StoreError::InvalidInput(
                "recent_runs 的 limit 必须大于 0".to_string(),
            ));
        }
        list_recent_runs_in(self.conn(), profile_id, limit)
    }

    /// 到期的 `waiting` run：`not_before IS NULL OR not_before <= now`；`profile_id` 为
    /// `None` 时覆盖所有 profile。按 `not_before`、`created_at`、`id` 升序。
    pub fn due_waiting_runs(
        &self,
        profile_id: Option<i64>,
        now: i64,
    ) -> Result<Vec<Run>, StoreError> {
        list_due_waiting_in(self.conn(), profile_id, now)
    }

    /// 可回收的 `running` run：租约为空或 `lease_until <= now`。
    pub fn stale_running_runs(
        &self,
        profile_id: Option<i64>,
        now: i64,
    ) -> Result<Vec<Run>, StoreError> {
        list_stale_running_in(self.conn(), profile_id, now)
    }

    /// 按 profile 列出 run；`state` 为 `Some` 时只列该状态。按创建时间、id 升序。
    pub fn list_runs(
        &self,
        profile_id: i64,
        state: Option<RunState>,
    ) -> Result<Vec<Run>, StoreError> {
        let mut stmt = self.conn().prepare(&format!(
            "SELECT {COLUMNS} FROM runs
             WHERE profile_id = ?1 AND (?2 IS NULL OR state = ?2)
             ORDER BY created_at ASC, id ASC"
        ))?;
        let rows = stmt.query_map(params![profile_id, state], run_row)?;
        let mut runs = Vec::new();
        for row in rows {
            runs.push(row?);
        }
        Ok(runs)
    }

    /// 更新 run 的状态、等待原因与 `not_before`。
    ///
    /// `waiting` 必须带原因，非 `waiting` 不得带原因；其余字段（checkpoint、租约）由各自的
    /// 写方法负责，这里不碰。
    pub fn update_run_state(
        &mut self,
        id: &str,
        state: RunState,
        waiting_reason: Option<WaitingReason>,
        not_before: Option<i64>,
        now: i64,
    ) -> Result<Run, StoreError> {
        match (state, waiting_reason) {
            (RunState::Waiting, None) => {
                return Err(StoreError::InvalidInput(
                    "waiting 状态必须给出 waiting_reason".to_string(),
                ));
            }
            (other, Some(_)) if other != RunState::Waiting => {
                return Err(StoreError::InvalidInput(format!(
                    "{} 状态不能带 waiting_reason",
                    other.as_str()
                )));
            }
            _ => {}
        }
        let changed = self
            .conn()
            .execute(
                "UPDATE runs SET state = ?2, waiting_reason = ?3, not_before = ?4, updated_at = ?5
                 WHERE id = ?1",
                params![id, state, waiting_reason, not_before, now],
            )
            .map_err(|err| map_write_error("runs", err))?;
        if changed == 0 {
            return Err(StoreError::NotFound {
                entity: "runs",
                id: id.to_string(),
            });
        }
        self.run(id)?.ok_or_else(|| StoreError::NotFound {
            entity: "runs",
            id: id.to_string(),
        })
    }
}

/// 按 id 读 run（事务内可用）。
pub(crate) fn run_in(conn: &rusqlite::Connection, id: &str) -> Result<Option<Run>, StoreError> {
    Ok(conn
        .query_row(
            &format!("SELECT {COLUMNS} FROM runs WHERE id = ?1"),
            params![id],
            run_row,
        )
        .optional()?)
}

/// 按 id 读 run 并校验 profile 归属。
pub(crate) fn run_for_profile_in(
    conn: &rusqlite::Connection,
    profile_id: i64,
    id: &str,
) -> Result<Option<Run>, StoreError> {
    Ok(conn
        .query_row(
            &format!("SELECT {COLUMNS} FROM runs WHERE id = ?1 AND profile_id = ?2"),
            params![id, profile_id],
            run_row,
        )
        .optional()?)
}

/// 找活跃 run（事务内可用）。
pub(crate) fn find_active_run_in(
    conn: &rusqlite::Connection,
    profile_id: i64,
    kind: RunKind,
    input_digest: &str,
) -> Result<Option<Run>, StoreError> {
    Ok(conn
        .query_row(
            &format!(
                "SELECT {COLUMNS} FROM runs
                 WHERE profile_id = ?1 AND kind = ?2 AND input_digest = ?3
                   AND state IN ('running', 'waiting')
                 LIMIT 1"
            ),
            params![profile_id, kind, input_digest],
            run_row,
        )
        .optional()?)
}

/// 插入新的 `running` run（事务内可用）。活跃唯一冲突与 profile 外键失败归为 `Conflict`。
pub(crate) fn insert_run_in(
    conn: &rusqlite::Connection,
    new: &NewRun,
    now: i64,
) -> Result<Run, StoreError> {
    conn.execute(
        "INSERT INTO runs (id, profile_id, kind, state, waiting_reason, not_before,
                           checkpoint, result, input_digest, attempts, lease_owner,
                           lease_until, created_at, updated_at)
         VALUES (?1, ?2, ?3, 'running', NULL, NULL, ?4, NULL, ?5, 0, NULL, NULL, ?6, ?6)",
        params![
            new.id,
            new.profile_id,
            new.kind,
            new.checkpoint,
            new.input_digest,
            now
        ],
    )
    .map_err(|err| map_write_error("runs", err))?;
    run_in(conn, &new.id)?.ok_or_else(|| StoreError::NotFound {
        entity: "runs",
        id: new.id.clone(),
    })
}

/// 一次状态迁移要写入的整行值；未变化的列按当前 run 原值带入。
pub(crate) struct RunUpdate<'a> {
    pub state: RunState,
    pub waiting_reason: Option<WaitingReason>,
    pub not_before: Option<i64>,
    pub checkpoint: &'a str,
    pub result: Option<&'a str>,
    pub attempts: i64,
    pub lease_owner: Option<&'a str>,
    pub lease_until: Option<i64>,
}

impl<'a> RunUpdate<'a> {
    pub(crate) fn from_run(run: &'a Run) -> Self {
        Self {
            state: run.state,
            waiting_reason: run.waiting_reason,
            not_before: run.not_before,
            checkpoint: &run.checkpoint,
            result: run.result.as_deref(),
            attempts: run.attempts,
            lease_owner: run.lease_owner.as_deref(),
            lease_until: run.lease_until,
        }
    }
}

const UPDATE_COLUMNS: &str = "state = ?2, waiting_reason = ?3, not_before = ?4, checkpoint = ?5, \
     result = ?6, attempts = ?7, lease_owner = ?8, lease_until = ?9, updated_at = ?10";

/// 条件更新：仅当当前 `state` 等于 `expected` 时写入整行值。返回是否命中。
pub(crate) fn update_run_if_state_in(
    conn: &rusqlite::Connection,
    id: &str,
    expected: RunState,
    values: &RunUpdate<'_>,
    now: i64,
) -> Result<bool, StoreError> {
    let changed = conn
        .execute(
            &format!("UPDATE runs SET {UPDATE_COLUMNS} WHERE id = ?1 AND state = ?11"),
            params![
                id,
                values.state,
                values.waiting_reason,
                values.not_before,
                values.checkpoint,
                values.result,
                values.attempts,
                values.lease_owner,
                values.lease_until,
                now,
                expected
            ],
        )
        .map_err(|err| map_write_error("runs", err))?;
    Ok(changed == 1)
}

/// 条件更新：仅当当前 `state = expected` 且 `owner` 持有未过期租约时写入整行值。
pub(crate) fn update_run_if_leased_in(
    conn: &rusqlite::Connection,
    id: &str,
    expected: RunState,
    owner: &str,
    values: &RunUpdate<'_>,
    now: i64,
) -> Result<bool, StoreError> {
    let changed = conn
        .execute(
            &format!(
                "UPDATE runs SET {UPDATE_COLUMNS}
                 WHERE id = ?1 AND state = ?11 AND lease_owner = ?12
                   AND lease_until IS NOT NULL AND lease_until > ?10"
            ),
            params![
                id,
                values.state,
                values.waiting_reason,
                values.not_before,
                values.checkpoint,
                values.result,
                values.attempts,
                values.lease_owner,
                values.lease_until,
                now,
                expected,
                owner
            ],
        )
        .map_err(|err| map_write_error("runs", err))?;
    Ok(changed == 1)
}

/// 条件更新：`waiting -> running` 只允许已到期（`not_before IS NULL OR <= now`）且无有效
/// 租约时发生；同一 SQL 条件挡住并发接管。
pub(crate) fn update_waiting_resume_in(
    conn: &rusqlite::Connection,
    id: &str,
    values: &RunUpdate<'_>,
    now: i64,
) -> Result<bool, StoreError> {
    let changed = conn
        .execute(
            &format!(
                "UPDATE runs SET {UPDATE_COLUMNS}
                 WHERE id = ?1 AND state = 'waiting'
                   AND (not_before IS NULL OR not_before <= ?10)
                   AND (lease_owner IS NULL OR lease_until IS NULL OR lease_until <= ?10)"
            ),
            params![
                id,
                values.state,
                values.waiting_reason,
                values.not_before,
                values.checkpoint,
                values.result,
                values.attempts,
                values.lease_owner,
                values.lease_until,
                now
            ],
        )
        .map_err(|err| map_write_error("runs", err))?;
    Ok(changed == 1)
}

/// 条件认领租约：active 状态且原租约为空或已过期（`lease_until <= now`）。
pub(crate) fn acquire_lease_in(
    conn: &rusqlite::Connection,
    id: &str,
    owner: &str,
    lease_until: i64,
    now: i64,
) -> Result<bool, StoreError> {
    let changed = conn
        .execute(
            "UPDATE runs SET lease_owner = ?2, lease_until = ?3, updated_at = ?4
             WHERE id = ?1 AND state IN ('running', 'waiting')
               AND (lease_owner IS NULL OR lease_until IS NULL OR lease_until <= ?4)",
            params![id, owner, lease_until, now],
        )
        .map_err(|err| map_write_error("runs", err))?;
    Ok(changed == 1)
}

/// 条件续租：必须匹配当前 owner 且租约尚未过期（`lease_until > now`）。
pub(crate) fn renew_lease_in(
    conn: &rusqlite::Connection,
    id: &str,
    owner: &str,
    lease_until: i64,
    now: i64,
) -> Result<bool, StoreError> {
    let changed = conn
        .execute(
            "UPDATE runs SET lease_until = ?3, updated_at = ?4
             WHERE id = ?1 AND lease_owner = ?2 AND lease_until IS NOT NULL AND lease_until > ?4",
            params![id, owner, lease_until, now],
        )
        .map_err(|err| map_write_error("runs", err))?;
    Ok(changed == 1)
}

/// 条件释放租约：必须匹配当前 owner 且租约尚未过期。
pub(crate) fn release_lease_in(
    conn: &rusqlite::Connection,
    id: &str,
    owner: &str,
    now: i64,
) -> Result<bool, StoreError> {
    let changed = conn
        .execute(
            "UPDATE runs SET lease_owner = NULL, lease_until = NULL, updated_at = ?3
             WHERE id = ?1 AND lease_owner = ?2 AND lease_until IS NOT NULL AND lease_until > ?3",
            params![id, owner, now],
        )
        .map_err(|err| map_write_error("runs", err))?;
    Ok(changed == 1)
}

/// 到期的 waiting run（事务/只读连接可用）。
pub(crate) fn list_due_waiting_in(
    conn: &rusqlite::Connection,
    profile_id: Option<i64>,
    now: i64,
) -> Result<Vec<Run>, StoreError> {
    let mut stmt = conn.prepare(&format!(
        "SELECT {COLUMNS} FROM runs
         WHERE state = 'waiting'
           AND waiting_reason IN ('rate', 'window', 'captcha')
           AND (not_before IS NULL OR not_before <= ?1)
           AND (?2 IS NULL OR profile_id = ?2)
         ORDER BY not_before IS NOT NULL ASC, not_before ASC, created_at ASC, id ASC"
    ))?;
    let rows = stmt.query_map(params![now, profile_id], run_row)?;
    let mut runs = Vec::new();
    for row in rows {
        runs.push(row?);
    }
    Ok(runs)
}

/// 租约为空或过期的 running run（事务/只读连接可用）。
pub(crate) fn list_stale_running_in(
    conn: &rusqlite::Connection,
    profile_id: Option<i64>,
    now: i64,
) -> Result<Vec<Run>, StoreError> {
    let mut stmt = conn.prepare(&format!(
        "SELECT {COLUMNS} FROM runs
         WHERE state = 'running'
           AND (lease_owner IS NULL OR lease_until IS NULL OR lease_until <= ?1)
           AND (?2 IS NULL OR profile_id = ?2)
         ORDER BY updated_at ASC, created_at ASC, id ASC"
    ))?;
    let rows = stmt.query_map(params![now, profile_id], run_row)?;
    let mut runs = Vec::new();
    for row in rows {
        runs.push(row?);
    }
    Ok(runs)
}

/// profile 最近更新的 run。
pub(crate) fn list_recent_runs_in(
    conn: &rusqlite::Connection,
    profile_id: i64,
    limit: u32,
) -> Result<Vec<Run>, StoreError> {
    let mut stmt = conn.prepare(&format!(
        "SELECT {COLUMNS} FROM runs
         WHERE profile_id = ?1
         ORDER BY updated_at DESC, created_at DESC, id DESC
         LIMIT ?2"
    ))?;
    let rows = stmt.query_map(params![profile_id, i64::from(limit)], run_row)?;
    let mut runs = Vec::new();
    for row in rows {
        runs.push(row?);
    }
    Ok(runs)
}
