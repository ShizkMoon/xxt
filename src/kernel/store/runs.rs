//! `runs` 读写：新建、按 id 读取、按 profile 与状态列表、状态更新。
//!
//! 活跃唯一性由部分索引 `runs_active(profile_id, kind, input_digest) WHERE state IN
//! ('running','waiting')` 在库里兜底：同一 profile 同一类 durable 执行的同一份输入最多一个
//! 在跑；终态或取消后同摘要可以重新建 run。

use rusqlite::{params, OptionalExtension, Row};

use super::{map_write_error, NewRun, Run, RunState, Store, StoreError, WaitingReason};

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
        Ok(self
            .conn()
            .query_row(
                &format!("SELECT {COLUMNS} FROM runs WHERE id = ?1"),
                params![id],
                run_row,
            )
            .optional()?)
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
