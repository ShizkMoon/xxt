//! 事件表访问：追加、按游标分页、最新序号与截断查询。

use rusqlite::{Row, params};

use super::{Event, NewEvent, Store, StoreError, ensure_json};

const COLUMNS: &str = "seq, profile_id, run_id, type, payload, created_at";

fn invalid(message: &str) -> StoreError {
    StoreError::InvalidInput(message.to_string())
}

fn event_row(row: &Row<'_>) -> rusqlite::Result<Event> {
    Ok(Event {
        seq: row.get(0)?,
        profile_id: row.get(1)?,
        run_id: row.get(2)?,
        event_type: row.get(3)?,
        payload: row.get(4)?,
        created_at: row.get(5)?,
    })
}

impl Store {
    pub fn append_event(&mut self, new: NewEvent, now: i64) -> Result<Event, StoreError> {
        if new.event_type.is_empty() {
            return Err(invalid("events.type 不能为空"));
        }
        ensure_json("events.payload", &new.payload)?;
        self.conn().execute(
            "INSERT INTO events (profile_id, run_id, type, payload, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5)",
            params![new.profile_id, new.run_id, new.event_type, new.payload, now],
        )?;
        let seq = self.conn().last_insert_rowid();
        crate::kernel::events::notify_event_written();
        Ok(Event {
            seq,
            profile_id: new.profile_id,
            run_id: new.run_id,
            event_type: new.event_type,
            payload: new.payload,
            created_at: now,
        })
    }

    pub fn events_after(
        &self,
        profile_id: i64,
        after_seq: i64,
        run_id: Option<&str>,
        limit: u32,
    ) -> Result<Vec<Event>, StoreError> {
        if limit == 0 {
            return Err(invalid("limit 必须为正"));
        }
        let mut stmt = self.conn().prepare(&format!(
            "SELECT {COLUMNS} FROM events
             WHERE profile_id = ?1 AND seq > ?2 AND (?3 IS NULL OR run_id = ?3)
             ORDER BY seq ASC LIMIT ?4"
        ))?;
        let rows = stmt.query_map(params![profile_id, after_seq, run_id, limit], event_row)?;
        collect_events(rows)
    }

    pub fn latest_event_seq(&self, profile_id: i64) -> Result<i64, StoreError> {
        Ok(self.conn().query_row(
            "SELECT COALESCE(MAX(seq), 0) FROM events WHERE profile_id = ?1",
            params![profile_id],
            |row| row.get(0),
        )?)
    }

    pub fn events_dropped_max_seq(
        &self,
        profile_id: i64,
        cutoff: i64,
        max_rows: i64,
    ) -> Result<Option<i64>, StoreError> {
        if max_rows <= 0 {
            return Err(invalid("max_rows 必须为正整数"));
        }
        let value: Option<i64> = self.conn().query_row(
            "WITH retained AS (
                 SELECT seq FROM events
                 WHERE profile_id = ?1 AND created_at >= ?2
                 ORDER BY seq DESC LIMIT ?3
             )
             SELECT MAX(seq) FROM events
             WHERE profile_id = ?1 AND seq NOT IN (SELECT seq FROM retained)",
            params![profile_id, cutoff, max_rows],
            |row| row.get(0),
        )?;
        Ok(value)
    }

    pub fn retained_events_after(
        &self,
        profile_id: i64,
        after_seq: i64,
        run_id: Option<&str>,
        cutoff: i64,
        max_rows: i64,
        limit: u32,
    ) -> Result<Vec<Event>, StoreError> {
        if limit == 0 {
            return Err(invalid("limit 必须为正"));
        }
        if max_rows <= 0 {
            return Err(invalid("max_rows 必须为正整数"));
        }
        let mut stmt = self.conn().prepare(&format!(
            "WITH retained AS (
                 SELECT {COLUMNS} FROM events
                 WHERE profile_id = ?1 AND created_at >= ?2
                 ORDER BY seq DESC LIMIT ?3
             )
             SELECT {COLUMNS} FROM retained
             WHERE seq > ?4 AND (?5 IS NULL OR run_id = ?5)
             ORDER BY seq ASC LIMIT ?6"
        ))?;
        let rows = stmt.query_map(
            params![profile_id, cutoff, max_rows, after_seq, run_id, limit],
            event_row,
        )?;
        collect_events(rows)
    }

    pub fn earliest_retained_run_seq(
        &self,
        profile_id: i64,
        run_id: &str,
        cutoff: i64,
        max_rows: i64,
    ) -> Result<Option<i64>, StoreError> {
        if max_rows <= 0 {
            return Err(invalid("max_rows 必须为正整数"));
        }
        let value: Option<i64> = self.conn().query_row(
            "WITH retained AS (
                 SELECT seq, run_id FROM events
                 WHERE profile_id = ?1 AND created_at >= ?2
                 ORDER BY seq DESC LIMIT ?3
             )
             SELECT MIN(seq) FROM retained WHERE run_id = ?4",
            params![profile_id, cutoff, max_rows, run_id],
            |row| row.get(0),
        )?;
        Ok(value)
    }
}

fn collect_events(
    rows: impl Iterator<Item = rusqlite::Result<Event>>,
) -> Result<Vec<Event>, StoreError> {
    Ok(rows.collect::<Result<Vec<_>, _>>()?)
}
