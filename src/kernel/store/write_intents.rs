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

fn load(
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
        let intent =
            load(&tx, new.profile_id, &new.business_key)?.ok_or_else(|| StoreError::NotFound {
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
        Ok(load(self.conn(), profile_id, business_key)?)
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
        let Some(current) = load(&tx, profile_id, business_key)? else {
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
            load(&tx, profile_id, business_key)?.ok_or_else(|| StoreError::NotFound {
                entity: "write_intents",
                id: format!("{profile_id}/{business_key}"),
            })?;
        tx.commit()?;
        Ok(resolved)
    }
}
