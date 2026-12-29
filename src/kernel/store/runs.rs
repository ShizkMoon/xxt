//! run 表访问：创建、查询、状态迁移、租约与清理。

use rusqlite::{OptionalExtension, Row, params};

use super::{
    Captcha, NewRun, Run, RunKind, RunState, Store, StoreError, WaitingReason, map_write_error,
};

const COLUMNS: &str = "id, profile_id, kind, state, waiting_reason, not_before, checkpoint, result, \
                       input_digest, attempts, lease_owner, lease_until, created_at, updated_at";

fn invalid(message: impl Into<String>) -> StoreError {
    StoreError::InvalidInput(message.into())
}

fn not_found(id: &str) -> StoreError {
    StoreError::NotFound {
        entity: "runs",
        id: id.to_string(),
    }
}

macro_rules! state_update_params {
    ($id:expr, $values:expr, $now:expr $(, $extra:expr)*) => {
        params![
            $id,
            $values.state,
            $values.waiting_reason,
            $values.not_before,
            $values.checkpoint,
            $values.result,
            $values.attempts,
            $values.lease_owner,
            $values.lease_until,
            $now
            $(, $extra)*
        ]
    };
}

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
    pub fn create_run(&mut self, new: NewRun, now: i64) -> Result<Run, StoreError> {
        insert_run_in(self.conn(), &new, now)
    }

    pub fn run(&self, id: &str) -> Result<Option<Run>, StoreError> {
        run_in(self.conn(), id)
    }

    pub fn run_for_profile(&self, profile_id: i64, id: &str) -> Result<Option<Run>, StoreError> {
        run_for_profile_in(self.conn(), profile_id, id)
    }

    pub fn active_run(
        &self,
        profile_id: i64,
        kind: RunKind,
        input_digest: &str,
    ) -> Result<Option<Run>, StoreError> {
        find_active_run_in(self.conn(), profile_id, kind, input_digest)
    }

    pub fn active_runs(&self, profile_id: i64) -> Result<Vec<Run>, StoreError> {
        let mut stmt = self.conn().prepare(&format!(
            "SELECT {COLUMNS} FROM runs
             WHERE profile_id = ?1 AND state IN ('running', 'waiting')
             ORDER BY created_at ASC, id ASC"
        ))?;
        let rows = stmt.query_map(params![profile_id], run_row)?;
        collect_runs(rows)
    }

    pub fn active_runs_all(&self) -> Result<Vec<Run>, StoreError> {
        let mut stmt = self.conn().prepare(&format!(
            "SELECT {COLUMNS} FROM runs
             WHERE state IN ('running', 'waiting')
             ORDER BY profile_id ASC, created_at ASC, id ASC"
        ))?;
        let rows = stmt.query_map([], run_row)?;
        collect_runs(rows)
    }

    pub fn recent_runs(&self, profile_id: i64, limit: u32) -> Result<Vec<Run>, StoreError> {
        if limit == 0 {
            return Err(invalid("recent_runs 的 limit 必须大于 0"));
        }
        list_recent_runs_in(self.conn(), profile_id, limit)
    }

    pub fn open_challenge_for_run(
        &self,
        profile_id: i64,
        run_id: &str,
        now: i64,
    ) -> Result<Option<Captcha>, StoreError> {
        self.open_captcha_for_run_in(self.conn(), profile_id, run_id, now)
    }

    pub fn due_waiting_runs(
        &self,
        profile_id: Option<i64>,
        now: i64,
    ) -> Result<Vec<Run>, StoreError> {
        list_due_waiting_in(self.conn(), profile_id, now)
    }

    pub fn stale_running_runs(
        &self,
        profile_id: Option<i64>,
        now: i64,
    ) -> Result<Vec<Run>, StoreError> {
        list_stale_running_in(self.conn(), profile_id, now)
    }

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
        collect_runs(rows)
    }

    pub fn update_run_state(
        &mut self,
        id: &str,
        state: RunState,
        waiting_reason: Option<WaitingReason>,
        not_before: Option<i64>,
        now: i64,
    ) -> Result<Run, StoreError> {
        if state == RunState::Waiting && waiting_reason.is_none() {
            return Err(invalid("waiting 状态必须给出 waiting_reason"));
        }
        if state != RunState::Waiting && waiting_reason.is_some() {
            return Err(invalid(format!(
                "{} 状态不能带 waiting_reason",
                state.as_str()
            )));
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
            return Err(not_found(id));
        }
        self.run(id)?.ok_or_else(|| not_found(id))
    }
}

pub(crate) fn run_in(conn: &rusqlite::Connection, id: &str) -> Result<Option<Run>, StoreError> {
    let sql = format!("SELECT {COLUMNS} FROM runs WHERE id = ?1");
    Ok(conn.query_row(&sql, params![id], run_row).optional()?)
}

pub(crate) fn run_for_profile_in(
    conn: &rusqlite::Connection,
    profile_id: i64,
    id: &str,
) -> Result<Option<Run>, StoreError> {
    let sql = format!("SELECT {COLUMNS} FROM runs WHERE id = ?1 AND profile_id = ?2");
    Ok(conn
        .query_row(&sql, params![id, profile_id], run_row)
        .optional()?)
}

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
    run_in(conn, &new.id)?.ok_or_else(|| not_found(&new.id))
}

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
            state_update_params!(id, values, now, expected),
        )
        .map_err(|err| map_write_error("runs", err))?;
    Ok(changed == 1)
}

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
            state_update_params!(id, values, now, expected, owner),
        )
        .map_err(|err| map_write_error("runs", err))?;
    Ok(changed == 1)
}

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
            state_update_params!(id, values, now),
        )
        .map_err(|err| map_write_error("runs", err))?;
    Ok(changed == 1)
}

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
    collect_runs(rows)
}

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
    collect_runs(rows)
}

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
    collect_runs(rows)
}

fn collect_runs(rows: impl Iterator<Item = rusqlite::Result<Run>>) -> Result<Vec<Run>, StoreError> {
    Ok(rows.collect::<Result<Vec<_>, _>>()?)
}
