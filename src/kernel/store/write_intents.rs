//! 写意图表访问：登记、查询、确认与失败收敛。

use rusqlite::{Connection, OptionalExtension, Row, TransactionBehavior, params};

use super::{NewWriteIntent, Store, StoreError, WriteIntent, WriteIntentOutcome, WriteIntentState};

const COLUMNS: &str = "profile_id, business_key, run_id, step_key, request_digest, state, \
                       response_ref, created_at, confirmed_at";

fn intent_row(row: &Row<'_>) -> rusqlite::Result<WriteIntent> {
    Ok(WriteIntent {
        profile_id: row.get(0)?,
        business_key: row.get(1)?,
        run_id: row.get(2)?,
        step_key: row.get(3)?,
        request_digest: row.get(4)?,
        state: row.get(5)?,
        response_ref: row.get(6)?,
        created_at: row.get(7)?,
        confirmed_at: row.get(8)?,
    })
}

pub(crate) fn load_in(
    conn: &Connection,
    profile_id: i64,
    business_key: &str,
) -> rusqlite::Result<Option<WriteIntent>> {
    let sql =
        format!("SELECT {COLUMNS} FROM write_intents WHERE profile_id = ?1 AND business_key = ?2");
    conn.query_row(&sql, params![profile_id, business_key], intent_row)
        .optional()
}

fn not_found(profile_id: i64, business_key: &str) -> StoreError {
    StoreError::NotFound {
        entity: "write_intents",
        id: format!("{profile_id}/{business_key}"),
    }
}

fn conflict(detail: impl Into<String>) -> StoreError {
    StoreError::Conflict {
        entity: "write_intents",
        detail: detail.into(),
    }
}

fn require_in(
    conn: &Connection,
    profile_id: i64,
    business_key: &str,
) -> Result<WriteIntent, StoreError> {
    load_in(conn, profile_id, business_key)?.ok_or_else(|| not_found(profile_id, business_key))
}

fn collect_intents(
    rows: impl Iterator<Item = rusqlite::Result<WriteIntent>>,
) -> Result<Vec<WriteIntent>, StoreError> {
    Ok(rows.collect::<Result<Vec<_>, _>>()?)
}

impl Store {
    pub fn record_write_intent(
        &mut self,
        new: NewWriteIntent,
        now: i64,
    ) -> Result<WriteIntentOutcome, StoreError> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let outcome = insert_in(&tx, &new, now)?;
        tx.commit()?;
        Ok(outcome)
    }

    pub fn write_intent(
        &self,
        profile_id: i64,
        business_key: &str,
    ) -> Result<Option<WriteIntent>, StoreError> {
        Ok(load_in(self.conn(), profile_id, business_key)?)
    }

    pub fn resolve_write_intent(
        &mut self,
        profile_id: i64,
        business_key: &str,
        state: WriteIntentState,
        response_ref: Option<&str>,
        now: i64,
    ) -> Result<WriteIntent, StoreError> {
        if state == WriteIntentState::Intent {
            return Err(StoreError::InvalidInput(
                "resolve_write_intent 的目标状态不能是 intent".to_string(),
            ));
        }
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let current = require_in(&tx, profile_id, business_key)?;
        if current.state == state && current.response_ref.as_deref() == response_ref {
            tx.commit()?;
            return Ok(current);
        }
        if current.state != WriteIntentState::Intent {
            return Err(conflict(format!(
                "{profile_id}/{business_key} 已是 {}，不能改为 {}",
                current.state, state
            )));
        }
        let changed = tx.execute(
            "UPDATE write_intents
             SET state = ?3, response_ref = ?4,
                 confirmed_at = CASE WHEN ?3 = 'confirmed' THEN ?5 ELSE confirmed_at END
             WHERE profile_id = ?1 AND business_key = ?2 AND state = 'intent'",
            params![profile_id, business_key, state, response_ref, now],
        )?;
        if changed != 1 {
            return Err(conflict(format!("{profile_id}/{business_key} 状态已变化")));
        }
        let resolved = require_in(&tx, profile_id, business_key)?;
        tx.commit()?;
        Ok(resolved)
    }

    pub fn discard_failed_write_intent(
        &mut self,
        profile_id: i64,
        business_key: &str,
    ) -> Result<bool, StoreError> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let changed = tx.execute(
            "DELETE FROM write_intents
             WHERE profile_id = ?1 AND business_key = ?2 AND state = 'failed'",
            params![profile_id, business_key],
        )?;
        tx.commit()?;
        Ok(changed > 0)
    }

    pub fn write_intents_for_run(
        &self,
        profile_id: i64,
        run_id: &str,
    ) -> Result<Vec<WriteIntent>, StoreError> {
        let mut stmt = self.conn().prepare(&format!(
            "SELECT {COLUMNS} FROM write_intents
             WHERE profile_id = ?1 AND run_id = ?2
             ORDER BY created_at ASC, business_key ASC"
        ))?;
        let rows = stmt.query_map(params![profile_id, run_id], intent_row)?;
        collect_intents(rows)
    }

    pub fn active_write_intents(&self) -> Result<Vec<WriteIntent>, StoreError> {
        let mut stmt = self.conn().prepare(&format!(
            "SELECT {COLUMNS} FROM write_intents
             WHERE state IN ('intent', 'unknown')
             ORDER BY profile_id ASC, created_at ASC, business_key ASC"
        ))?;
        let rows = stmt.query_map([], intent_row)?;
        collect_intents(rows)
    }
}

pub(crate) fn insert_in(
    conn: &Connection,
    new: &NewWriteIntent,
    now: i64,
) -> Result<WriteIntentOutcome, StoreError> {
    let inserted = conn.execute(
        "INSERT INTO write_intents (profile_id, business_key, run_id, step_key, request_digest,
                                    state, response_ref, created_at, confirmed_at)
         VALUES (?1, ?2, ?3, ?4, ?5, 'intent', NULL, ?6, NULL)
         ON CONFLICT(profile_id, business_key) DO NOTHING",
        params![
            new.profile_id,
            new.business_key,
            new.run_id,
            new.step_key,
            new.request_digest,
            now
        ],
    )?;
    let intent = load_in(conn, new.profile_id, &new.business_key)?
        .ok_or_else(|| not_found(new.profile_id, &new.business_key))?;
    if inserted == 0 && intent.request_digest != new.request_digest {
        return Err(conflict(format!(
            "business_key {} 已登记且 request_digest 不同",
            new.business_key
        )));
    }
    Ok(WriteIntentOutcome {
        intent,
        created: inserted == 1,
    })
}

pub(crate) fn resolve_reconcile_in(
    conn: &Connection,
    profile_id: i64,
    business_key: &str,
    state: WriteIntentState,
    response_ref: Option<&str>,
    now: i64,
) -> Result<WriteIntent, StoreError> {
    if state == WriteIntentState::Intent {
        return Err(StoreError::InvalidInput(
            "写意图不能回退到 intent".to_string(),
        ));
    }
    let current = require_in(conn, profile_id, business_key)?;
    if current.state == state && current.response_ref.as_deref() == response_ref {
        return Ok(current);
    }
    let allowed = current.state == WriteIntentState::Intent
        || (current.state == WriteIntentState::Unknown && state == WriteIntentState::Confirmed);
    if !allowed {
        return Err(conflict(format!(
            "{profile_id}/{business_key} 已是 {}，不能改为 {}",
            current.state, state
        )));
    }
    let changed = conn.execute(
        "UPDATE write_intents
         SET state = ?3, response_ref = ?4,
             confirmed_at = CASE WHEN ?3 = 'confirmed' THEN COALESCE(confirmed_at, ?5)
                                 ELSE confirmed_at END
         WHERE profile_id = ?1 AND business_key = ?2 AND state = ?6",
        params![
            profile_id,
            business_key,
            state,
            response_ref,
            now,
            current.state
        ],
    )?;
    if changed != 1 {
        return Err(conflict(format!("{profile_id}/{business_key} 状态已变化")));
    }
    require_in(conn, profile_id, business_key)
}

pub(crate) fn load_for_run_in(
    conn: &Connection,
    profile_id: i64,
    run_id: &str,
) -> Result<Option<WriteIntent>, StoreError> {
    let sql = format!(
        "SELECT {COLUMNS} FROM write_intents WHERE profile_id = ?1 AND run_id = ?2 \
         ORDER BY created_at ASC LIMIT 1"
    );
    Ok(conn
        .query_row(&sql, params![profile_id, run_id], intent_row)
        .optional()?)
}
