//! `events`：全局递增 `seq` 的事件日志，按 profile 隔离、按游标回放。
//!
//! 长轮询（`events wait` / `GET /v1/events`）的等待查询由两件事组成：先用
//! [`Store::latest_event_seq`] 看有没有新游标，再用 [`Store::events_after`] 取一页。
//! 读走 WAL，不挡写连接追加。

use rusqlite::{params, Row};

use super::{ensure_json, Event, NewEvent, Store, StoreError};

const COLUMNS: &str = "seq, profile_id, run_id, type, payload, created_at";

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
    /// 追加一条事件，返回带全局 `seq` 的行。`payload` 必须是 JSON，`type` 不能为空。
    pub fn append_event(&mut self, new: NewEvent, now: i64) -> Result<Event, StoreError> {
        if new.event_type.is_empty() {
            return Err(StoreError::InvalidInput("events.type 不能为空".to_string()));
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

    /// 按游标取一页事件：`seq > after_seq`，按 `seq` 升序，最多 `limit` 条。
    /// `run_id` 为 `Some` 时只取该 run 的事件。`limit` 必须为正。
    pub fn events_after(
        &self,
        profile_id: i64,
        after_seq: i64,
        run_id: Option<&str>,
        limit: u32,
    ) -> Result<Vec<Event>, StoreError> {
        if limit == 0 {
            return Err(StoreError::InvalidInput("limit 必须为正".to_string()));
        }
        let mut stmt = self.conn().prepare(&format!(
            "SELECT {COLUMNS} FROM events
             WHERE profile_id = ?1 AND seq > ?2 AND (?3 IS NULL OR run_id = ?3)
             ORDER BY seq ASC LIMIT ?4"
        ))?;
        let rows = stmt.query_map(params![profile_id, after_seq, run_id, limit], event_row)?;
        let mut events = Vec::new();
        for row in rows {
            events.push(row?);
        }
        Ok(events)
    }

    /// 该 profile 当前最大事件 `seq`；没有事件时为 0。长轮询用它判断要不要继续等。
    pub fn latest_event_seq(&self, profile_id: i64) -> Result<i64, StoreError> {
        Ok(self.conn().query_row(
            "SELECT COALESCE(MAX(seq), 0) FROM events WHERE profile_id = ?1",
            params![profile_id],
            |row| row.get(0),
        )?)
    }

    /// 保留窗口之外（`created_at < cutoff` 或不在窗口内最新 `max_rows` 行里）的该 profile
    /// 事件的最大 `seq`；没有落到窗口外的事件时为 `None`。
    ///
    /// `events wait` 用它判断游标是否早于保留窗口：`after < dropped_max_seq` 即已截断。
    pub fn events_dropped_max_seq(
        &self,
        profile_id: i64,
        cutoff: i64,
        max_rows: i64,
    ) -> Result<Option<i64>, StoreError> {
        if max_rows <= 0 {
            return Err(StoreError::InvalidInput(
                "max_rows 必须为正整数".to_string(),
            ));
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

    /// 保留窗口内 `seq > after_seq` 的事件（可按 run 过滤），按 `seq` 升序至多 `limit` 条。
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
            return Err(StoreError::InvalidInput("limit 必须为正".to_string()));
        }
        if max_rows <= 0 {
            return Err(StoreError::InvalidInput(
                "max_rows 必须为正整数".to_string(),
            ));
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
        let mut events = Vec::new();
        for row in rows {
            events.push(row?);
        }
        Ok(events)
    }

    /// 该 run 在保留窗口内最早事件的 `seq`；没有则为 `None`。
    pub fn earliest_retained_run_seq(
        &self,
        profile_id: i64,
        run_id: &str,
        cutoff: i64,
        max_rows: i64,
    ) -> Result<Option<i64>, StoreError> {
        if max_rows <= 0 {
            return Err(StoreError::InvalidInput(
                "max_rows 必须为正整数".to_string(),
            ));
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
