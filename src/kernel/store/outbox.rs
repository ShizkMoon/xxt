//! `outbox`：每个事件 × 匹配通道一行，事务性出队。
//!
//! 认领在 `IMMEDIATE` 事务里按到期顺序批量取行并递增 `attempts`、写租约；`attempts` 是
//! 这次认领的栅栏令牌，`finish_outbox` 必须带上认领时的 `attempts`，租约过期被别的 worker
//! 重新认领后旧 worker 的完成会被拒绝（`LeaseLost`）。`Delivered` 的重复提交是幂等的。

use rusqlite::{params, Connection, OptionalExtension, Row, TransactionBehavior};

use super::{
    map_write_error, NewOutbox, OutboxEntry, OutboxOutcome, OutboxState, Store, StoreError,
};

const COLUMNS: &str = "id, profile_id, event_seq, channel, state, attempts, next_at, lease_until, \
                       last_error, created_at, delivered_at";

fn outbox_row(row: &Row<'_>) -> rusqlite::Result<OutboxEntry> {
    Ok(OutboxEntry {
        id: row.get(0)?,
        profile_id: row.get(1)?,
        event_seq: row.get(2)?,
        channel: row.get(3)?,
        state: row.get(4)?,
        attempts: row.get(5)?,
        next_at: row.get(6)?,
        lease_until: row.get(7)?,
        last_error: row.get(8)?,
        created_at: row.get(9)?,
        delivered_at: row.get(10)?,
    })
}

fn load(conn: &Connection, id: i64) -> rusqlite::Result<Option<OutboxEntry>> {
    conn.query_row(
        &format!("SELECT {COLUMNS} FROM outbox WHERE id = ?1"),
        params![id],
        outbox_row,
    )
    .optional()
}

impl Store {
    /// 入队一行 `pending`；`(event_seq, channel)` 已存在时返回 `Conflict`。
    pub fn enqueue_outbox(&mut self, new: NewOutbox, now: i64) -> Result<OutboxEntry, StoreError> {
        if new.channel.is_empty() {
            return Err(StoreError::InvalidInput(
                "outbox.channel 不能为空".to_string(),
            ));
        }
        self.conn()
            .execute(
                "INSERT INTO outbox (profile_id, event_seq, channel, state, attempts, next_at,
                                     lease_until, last_error, created_at, delivered_at)
                 VALUES (?1, ?2, ?3, 'pending', 0, ?4, NULL, NULL, ?5, NULL)",
                params![new.profile_id, new.event_seq, new.channel, new.next_at, now],
            )
            .map_err(|err| map_write_error("outbox", err))?;
        let id = self.conn().last_insert_rowid();
        self.outbox_entry(id)?.ok_or_else(|| StoreError::NotFound {
            entity: "outbox",
            id: id.to_string(),
        })
    }

    /// 按 id 读；没有返回 `None`。
    pub fn outbox_entry(&self, id: i64) -> Result<Option<OutboxEntry>, StoreError> {
        Ok(load(self.conn(), id)?)
    }

    /// 列出某个事件的全部通道行（按 id 升序）。
    pub fn outbox_for_event(&self, event_seq: i64) -> Result<Vec<OutboxEntry>, StoreError> {
        let mut stmt = self.conn().prepare(&format!(
            "SELECT {COLUMNS} FROM outbox WHERE event_seq = ?1 ORDER BY id ASC"
        ))?;
        let rows = stmt.query_map(params![event_seq], outbox_row)?;
        let mut entries = Vec::new();
        for row in rows {
            entries.push(row?);
        }
        Ok(entries)
    }

    /// 原子认领到期的 outbox 行：`pending` 且 `next_at <= now`，或 `delivering` 且租约已过期。
    /// 按 `next_at`、`id` 升序最多取 `limit` 条；每条置 `delivering`、`attempts + 1`、
    /// `lease_until = now + lease_secs`。
    pub fn claim_outbox(
        &mut self,
        now: i64,
        lease_secs: i64,
        limit: u32,
    ) -> Result<Vec<OutboxEntry>, StoreError> {
        if lease_secs <= 0 {
            return Err(StoreError::InvalidInput("lease_secs 必须为正".to_string()));
        }
        if limit == 0 {
            return Err(StoreError::InvalidInput("limit 必须为正".to_string()));
        }
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let due_ids: Vec<i64> = {
            let mut stmt = tx.prepare(
                "SELECT id FROM outbox
                 WHERE (state = 'pending' AND next_at <= ?1)
                    OR (state = 'delivering' AND lease_until <= ?1)
                 ORDER BY next_at ASC, id ASC
                 LIMIT ?2",
            )?;
            let rows = stmt.query_map(params![now, limit], |row| row.get(0))?;
            let mut ids = Vec::new();
            for row in rows {
                ids.push(row?);
            }
            ids
        };
        let lease_until = now + lease_secs;
        let mut claimed = Vec::with_capacity(due_ids.len());
        for id in due_ids {
            let changed = tx.execute(
                "UPDATE outbox
                 SET state = 'delivering', attempts = attempts + 1, lease_until = ?2
                 WHERE id = ?1
                   AND ((state = 'pending' AND next_at <= ?3)
                        OR (state = 'delivering' AND lease_until <= ?3))",
                params![id, lease_until, now],
            )?;
            if changed == 1 {
                let entry = load(&tx, id)?.ok_or_else(|| StoreError::NotFound {
                    entity: "outbox",
                    id: id.to_string(),
                })?;
                claimed.push(entry);
            }
        }
        tx.commit()?;
        Ok(claimed)
    }

    /// 结束一次认领。`attempt` 是认领时拿到的 `attempts`（栅栏令牌）。
    ///
    /// - `Delivered`：置 `delivered`，写 `delivered_at`，清租约与 `last_error`；重复提交幂等。
    /// - `Retry`：回到 `pending`，写 `next_at` 与 `last_error`，等下一轮认领。
    /// - `Dead`：置 `dead`，写 `last_error`，不再认领。
    ///
    /// 令牌不符（租约被回收后旧 worker 才回来）返回 `LeaseLost`。
    pub fn finish_outbox(
        &mut self,
        id: i64,
        attempt: i64,
        outcome: OutboxOutcome,
        now: i64,
    ) -> Result<OutboxEntry, StoreError> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let Some(current) = load(&tx, id)? else {
            return Err(StoreError::NotFound {
                entity: "outbox",
                id: id.to_string(),
            });
        };
        if current.state == OutboxState::Delivered && matches!(outcome, OutboxOutcome::Delivered) {
            tx.commit()?;
            return Ok(current);
        }
        if current.state != OutboxState::Delivering || current.attempts != attempt {
            return Err(StoreError::LeaseLost {
                entity: "outbox",
                id: id.to_string(),
            });
        }
        let changed = match &outcome {
            OutboxOutcome::Delivered => tx.execute(
                "UPDATE outbox
                 SET state = 'delivered', delivered_at = ?3, lease_until = NULL, last_error = NULL
                 WHERE id = ?1 AND state = 'delivering' AND attempts = ?2",
                params![id, attempt, now],
            )?,
            OutboxOutcome::Retry { next_at, error } => tx.execute(
                "UPDATE outbox
                 SET state = 'pending', next_at = ?4, lease_until = NULL, last_error = ?3
                 WHERE id = ?1 AND state = 'delivering' AND attempts = ?2",
                params![id, attempt, error, next_at],
            )?,
            OutboxOutcome::Dead { error } => tx.execute(
                "UPDATE outbox
                 SET state = 'dead', lease_until = NULL, last_error = ?3
                 WHERE id = ?1 AND state = 'delivering' AND attempts = ?2",
                params![id, attempt, error],
            )?,
        };
        if changed != 1 {
            return Err(StoreError::LeaseLost {
                entity: "outbox",
                id: id.to_string(),
            });
        }
        let finished = load(&tx, id)?.ok_or_else(|| StoreError::NotFound {
            entity: "outbox",
            id: id.to_string(),
        })?;
        tx.commit()?;
        Ok(finished)
    }
}
