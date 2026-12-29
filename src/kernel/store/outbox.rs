//! 通知发件箱表访问：入队、认领、投递结果与清理。

use rusqlite::{Connection, OptionalExtension, Row, TransactionBehavior, params};

use super::{
    NewOutbox, OutboxEntry, OutboxOutcome, OutboxState, Store, StoreError, map_write_error,
};

const COLUMNS: &str = "id, profile_id, event_seq, channel, state, attempts, next_at, lease_until, \
                       last_error, created_at, delivered_at";

fn invalid(message: &str) -> StoreError {
    StoreError::InvalidInput(message.to_string())
}

fn not_found(id: i64) -> StoreError {
    StoreError::NotFound {
        entity: "outbox",
        id: id.to_string(),
    }
}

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
    pub fn enqueue_outbox(&mut self, new: NewOutbox, now: i64) -> Result<OutboxEntry, StoreError> {
        if new.channel.is_empty() {
            return Err(invalid("outbox.channel 不能为空"));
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
        self.outbox_entry(id)?.ok_or_else(|| not_found(id))
    }

    pub fn outbox_entry(&self, id: i64) -> Result<Option<OutboxEntry>, StoreError> {
        Ok(load(self.conn(), id)?)
    }

    pub fn outbox_for_event(&self, event_seq: i64) -> Result<Vec<OutboxEntry>, StoreError> {
        let mut stmt = self.conn().prepare(&format!(
            "SELECT {COLUMNS} FROM outbox WHERE event_seq = ?1 ORDER BY id ASC"
        ))?;
        let rows = stmt.query_map(params![event_seq], outbox_row)?;
        Ok(rows.collect::<Result<Vec<_>, _>>()?)
    }

    pub fn claim_outbox(
        &mut self,
        now: i64,
        lease_secs: i64,
        limit: u32,
    ) -> Result<Vec<OutboxEntry>, StoreError> {
        if lease_secs <= 0 {
            return Err(invalid("lease_secs 必须为正"));
        }
        if limit == 0 {
            return Err(invalid("limit 必须为正"));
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
            rows.collect::<Result<Vec<i64>, _>>()?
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
                claimed.push(load(&tx, id)?.ok_or_else(|| not_found(id))?);
            }
        }
        tx.commit()?;
        Ok(claimed)
    }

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
            return Err(not_found(id));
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
        let finished = load(&tx, id)?.ok_or_else(|| not_found(id))?;
        tx.commit()?;
        Ok(finished)
    }
}
