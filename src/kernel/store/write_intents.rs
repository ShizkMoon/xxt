//! `write_intents`：跨 run 的写幂等账本。
//!
//! 主键是 `(profile_id, business_key)`。同一业务键只落一行：摘要一致时重复登记是幂等回放
//! （`created = false`），摘要不同则拒绝（`Conflict`）。状态只能从 `intent` 前进到
//! `confirmed` / `unknown` / `failed`，重复给出同一终态是幂等的。

use rusqlite::{params, Connection, OptionalExtension, Row, TransactionBehavior};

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
    conn.query_row(
        &format!("SELECT {COLUMNS} FROM write_intents WHERE profile_id = ?1 AND business_key = ?2"),
        params![profile_id, business_key],
        intent_row,
    )
    .optional()
}

impl Store {
    /// 登记一条写意图，在 `IMMEDIATE` 事务里完成「插入或回查」。
    ///
    /// 同一 `(profile_id, business_key)` 已存在且 `request_digest` 一致时不再写入，返回已有行
    /// 与 `created = false`；摘要不同返回 `Conflict`。保证同一个业务键只写一次。
    pub fn record_write_intent(
        &mut self,
        new: NewWriteIntent,
        now: i64,
    ) -> Result<WriteIntentOutcome, StoreError> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let inserted = tx.execute(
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
        let intent = load_in(&tx, new.profile_id, &new.business_key)?.ok_or_else(|| {
            StoreError::NotFound {
                entity: "write_intents",
                id: format!("{}/{}", new.profile_id, new.business_key),
            }
        })?;
        if inserted == 0 && intent.request_digest != new.request_digest {
            return Err(StoreError::Conflict {
                entity: "write_intents",
                detail: format!(
                    "business_key {} 已登记且 request_digest 不同",
                    new.business_key
                ),
            });
        }
        tx.commit()?;
        Ok(WriteIntentOutcome {
            intent,
            created: inserted == 1,
        })
    }

    /// 按 `(profile_id, business_key)` 读；没有返回 `None`。
    pub fn write_intent(
        &self,
        profile_id: i64,
        business_key: &str,
    ) -> Result<Option<WriteIntent>, StoreError> {
        Ok(load_in(self.conn(), profile_id, business_key)?)
    }

    /// 把写意图推进到 `confirmed` / `unknown` / `failed`。
    ///
    /// 重复给出同一终态与同一 `response_ref` 是幂等回放；从别的终态改成另一结局返回
    /// `Conflict`；`intent` 不能作为目标状态。`confirmed` 时写 `confirmed_at = now`。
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
        let Some(current) = load_in(&tx, profile_id, business_key)? else {
            return Err(StoreError::NotFound {
                entity: "write_intents",
                id: format!("{profile_id}/{business_key}"),
            });
        };
        if current.state == state && current.response_ref.as_deref() == response_ref {
            tx.commit()?;
            return Ok(current);
        }
        if current.state != WriteIntentState::Intent {
            return Err(StoreError::Conflict {
                entity: "write_intents",
                detail: format!(
                    "{profile_id}/{business_key} 已是 {}，不能改为 {}",
                    current.state, state
                ),
            });
        }
        let changed = tx.execute(
            "UPDATE write_intents
             SET state = ?3, response_ref = ?4,
                 confirmed_at = CASE WHEN ?3 = 'confirmed' THEN ?5 ELSE confirmed_at END
             WHERE profile_id = ?1 AND business_key = ?2 AND state = 'intent'",
            params![profile_id, business_key, state, response_ref, now],
        )?;
        if changed != 1 {
            return Err(StoreError::Conflict {
                entity: "write_intents",
                detail: format!("{profile_id}/{business_key} 状态已变化"),
            });
        }
        let resolved =
            load_in(&tx, profile_id, business_key)?.ok_or_else(|| StoreError::NotFound {
                entity: "write_intents",
                id: format!("{profile_id}/{business_key}"),
            })?;
        tx.commit()?;
        Ok(resolved)
    }

    /// 某个 run 的全部写意图，按 `created_at`、`business_key` 升序。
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
        let mut intents = Vec::new();
        for row in rows {
            intents.push(row?);
        }
        Ok(intents)
    }

    /// 活跃（`intent` / `unknown`）写意图，跨 profile；`temp.clean` 保护集用。
    pub fn active_write_intents(&self) -> Result<Vec<WriteIntent>, StoreError> {
        let mut stmt = self.conn().prepare(&format!(
            "SELECT {COLUMNS} FROM write_intents
             WHERE state IN ('intent', 'unknown')
             ORDER BY profile_id ASC, created_at ASC, business_key ASC"
        ))?;
        let rows = stmt.query_map([], intent_row)?;
        let mut intents = Vec::new();
        for row in rows {
            intents.push(row?);
        }
        Ok(intents)
    }
}

/// 事务内登记写意图：与调用方的事务一起成或败。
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
    let intent =
        load_in(conn, new.profile_id, &new.business_key)?.ok_or_else(|| StoreError::NotFound {
            entity: "write_intents",
            id: format!("{}/{}", new.profile_id, new.business_key),
        })?;
    if inserted == 0 && intent.request_digest != new.request_digest {
        return Err(StoreError::Conflict {
            entity: "write_intents",
            detail: format!(
                "business_key {} 已登记且 request_digest 不同",
                new.business_key
            ),
        });
    }
    Ok(WriteIntentOutcome {
        intent,
        created: inserted == 1,
    })
}

/// 事务内推进写意图：`intent` 可到任意终态，`unknown` 可在只读回查确认后到 `confirmed`。
///
/// 重复同一目标幂等；其它跨终态改判返回 `Conflict`。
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
    let current = load_in(conn, profile_id, business_key)?.ok_or_else(|| StoreError::NotFound {
        entity: "write_intents",
        id: format!("{profile_id}/{business_key}"),
    })?;
    if current.state == state && current.response_ref.as_deref() == response_ref {
        return Ok(current);
    }
    let allowed = current.state == WriteIntentState::Intent
        || (current.state == WriteIntentState::Unknown && state == WriteIntentState::Confirmed);
    if !allowed {
        return Err(StoreError::Conflict {
            entity: "write_intents",
            detail: format!(
                "{profile_id}/{business_key} 已是 {}，不能改为 {}",
                current.state, state
            ),
        });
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
        return Err(StoreError::Conflict {
            entity: "write_intents",
            detail: format!("{profile_id}/{business_key} 状态已变化"),
        });
    }
    load_in(conn, profile_id, business_key)?.ok_or_else(|| StoreError::NotFound {
        entity: "write_intents",
        id: format!("{profile_id}/{business_key}"),
    })
}

/// 按 run id 查写意图（同一 run 的提交步骤至多一条）。
pub(crate) fn load_for_run_in(
    conn: &Connection,
    profile_id: i64,
    run_id: &str,
) -> Result<Option<WriteIntent>, StoreError> {
    use rusqlite::OptionalExtension as _;
    Ok(conn
        .query_row(
            &format!(
                "SELECT {COLUMNS} FROM write_intents WHERE profile_id = ?1 AND run_id = ?2 \
                 ORDER BY created_at ASC LIMIT 1"
            ),
            params![profile_id, run_id],
            intent_row,
        )
        .optional()?)
}
