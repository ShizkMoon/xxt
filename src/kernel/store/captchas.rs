//! 验证码表访问：创建、开放行去重、租约与消费。

use rusqlite::{Connection, OptionalExtension, Row, TransactionBehavior, params};

use super::{
    Captcha, CaptchaPurpose, CaptchaState, NewCaptcha, Store, StoreError, ensure_json,
    map_write_error,
};

pub const CAPTCHA_LEASE_SECS: i64 = 30;

const COLUMNS: &str = "id, profile_id, run_id, purpose, kind, scope, state, payload, context_enc, \
                       solver, attempts, expires_at, lease_until, created_at, consumed_at, failed_at";

fn captcha_row(row: &Row<'_>) -> rusqlite::Result<Captcha> {
    Ok(Captcha {
        id: row.get(0)?,
        profile_id: row.get(1)?,
        run_id: row.get(2)?,
        purpose: row.get(3)?,
        kind: row.get(4)?,
        scope: row.get(5)?,
        state: row.get(6)?,
        payload: row.get(7)?,
        context_enc: row.get(8)?,
        solver: row.get(9)?,
        attempts: row.get(10)?,
        expires_at: row.get(11)?,
        lease_until: row.get(12)?,
        created_at: row.get(13)?,
        consumed_at: row.get(14)?,
        failed_at: row.get(15)?,
    })
}

fn load(conn: &Connection, id: &str) -> rusqlite::Result<Option<Captcha>> {
    conn.query_row(
        &format!("SELECT {COLUMNS} FROM captchas WHERE id = ?1"),
        params![id],
        captcha_row,
    )
    .optional()
}

impl Store {
    pub fn create_captcha(&mut self, new: NewCaptcha, now: i64) -> Result<Captcha, StoreError> {
        self.insert_captcha_in(self.conn(), new, now)
    }

    pub(crate) fn insert_captcha_in(
        &self,
        conn: &Connection,
        new: NewCaptcha,
        now: i64,
    ) -> Result<Captcha, StoreError> {
        ensure_json("captchas.payload", &new.payload)?;
        if new.expires_at <= now {
            return Err(StoreError::InvalidInput(
                "captchas.expires_at 必须晚于创建时间".to_string(),
            ));
        }
        let id = new.id.clone();
        conn.execute(
            "INSERT INTO captchas (id, profile_id, run_id, purpose, kind, scope, state, payload,
                                   context_enc, solver, attempts, expires_at, lease_until,
                                   created_at, consumed_at, failed_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, 'pending', ?7, ?8, '', 0, ?9, NULL, ?10, NULL, NULL)",
            params![
                new.id,
                new.profile_id,
                new.run_id,
                new.purpose,
                new.kind,
                new.scope,
                new.payload,
                new.context_enc,
                new.expires_at,
                now
            ],
        )
        .map_err(|err| map_write_error("captchas", err))?;
        load(conn, &id)?.ok_or_else(|| StoreError::NotFound {
            entity: "captchas",
            id,
        })
    }

    pub(crate) fn open_captcha_for_run_in(
        &self,
        conn: &Connection,
        profile_id: i64,
        run_id: &str,
        now: i64,
    ) -> Result<Option<Captcha>, StoreError> {
        Ok(conn
            .query_row(
                &format!(
                    "SELECT {COLUMNS} FROM captchas
                     WHERE profile_id = ?1 AND run_id = ?2
                       AND state IN ('pending', 'solving') AND expires_at > ?3
                     ORDER BY created_at ASC, id ASC LIMIT 1"
                ),
                params![profile_id, run_id, now],
                captcha_row,
            )
            .optional()?)
    }

    pub(crate) fn open_captcha_for_scope(
        &self,
        profile_id: i64,
        purpose: CaptchaPurpose,
        scope: &str,
        now: i64,
    ) -> Result<Option<Captcha>, StoreError> {
        self.open_captcha_for_scope_in(self.conn(), profile_id, purpose, scope, now)
    }

    pub(crate) fn open_captcha_for_scope_in(
        &self,
        conn: &Connection,
        profile_id: i64,
        purpose: CaptchaPurpose,
        scope: &str,
        now: i64,
    ) -> Result<Option<Captcha>, StoreError> {
        Ok(conn
            .query_row(
                &format!(
                    "SELECT {COLUMNS} FROM captchas
                     WHERE profile_id = ?1 AND purpose = ?2 AND scope = ?3
                       AND run_id IS NULL
                       AND kind = 'image' AND context_enc IS NOT NULL
                       AND state IN ('pending', 'solving') AND expires_at > ?4
                     ORDER BY created_at ASC, id ASC LIMIT 1"
                ),
                params![profile_id, purpose, scope, now],
                captcha_row,
            )
            .optional()?)
    }

    pub fn captcha(&self, id: &str) -> Result<Option<Captcha>, StoreError> {
        Ok(load(self.conn(), id)?)
    }

    pub fn claim_captcha(
        &mut self,
        id: &str,
        solver: &str,
        now: i64,
        lease_secs: i64,
    ) -> Result<Captcha, StoreError> {
        if solver.is_empty() {
            return Err(StoreError::InvalidInput("solver 不能为空".to_string()));
        }
        if lease_secs <= 0 {
            return Err(StoreError::InvalidInput("lease_secs 必须为正".to_string()));
        }
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let Some(current) = load(&tx, id)? else {
            return Err(StoreError::NotFound {
                entity: "captchas",
                id: id.to_string(),
            });
        };
        if matches!(current.state, CaptchaState::Pending | CaptchaState::Solving)
            && current.expires_at <= now
        {
            tx.execute(
                "UPDATE captchas SET state = 'expired', lease_until = NULL, context_enc = NULL
                 WHERE id = ?1 AND state IN ('pending', 'solving')",
                params![id],
            )?;
            tx.commit()?;
            return Err(StoreError::CaptchaUnavailable {
                id: id.to_string(),
                state: CaptchaState::Expired.as_str().to_string(),
            });
        }
        let lease_reclaimable = current
            .lease_until
            .is_none_or(|lease_until| lease_until <= now);
        let claimable = match current.state {
            CaptchaState::Pending => true,
            CaptchaState::Solving => lease_reclaimable,
            CaptchaState::Consumed | CaptchaState::Failed | CaptchaState::Expired => false,
        };
        if !claimable {
            return Err(StoreError::CaptchaUnavailable {
                id: id.to_string(),
                state: current.state.as_str().to_string(),
            });
        }
        let lease_until = now + lease_secs;
        let changed = tx.execute(
            "UPDATE captchas SET state = 'solving', solver = ?2, lease_until = ?3
             WHERE id = ?1
               AND (state = 'pending' OR (state = 'solving' AND (lease_until IS NULL OR lease_until <= ?4)))
               AND expires_at > ?4",
            params![id, solver, lease_until, now],
        )?;
        if changed != 1 {
            return Err(StoreError::CaptchaUnavailable {
                id: id.to_string(),
                state: current.state.as_str().to_string(),
            });
        }
        let claimed = load(&tx, id)?.ok_or_else(|| StoreError::NotFound {
            entity: "captchas",
            id: id.to_string(),
        })?;
        tx.commit()?;
        Ok(claimed)
    }

    pub fn complete_captcha(
        &mut self,
        id: &str,
        solver: &str,
        now: i64,
    ) -> Result<Captcha, StoreError> {
        let changed = self.conn().execute(
            "UPDATE captchas
             SET state = 'consumed', consumed_at = ?3, lease_until = NULL, context_enc = NULL
             WHERE id = ?1 AND state = 'solving' AND solver = ?2 AND lease_until > ?3
               AND expires_at > ?3",
            params![id, solver, now],
        )?;
        if changed == 0 {
            self.expire_if_due(id, now)?;
            return Err(self.captcha_unavailable(id)?);
        }
        self.captcha(id)?.ok_or_else(|| StoreError::NotFound {
            entity: "captchas",
            id: id.to_string(),
        })
    }

    pub fn fail_captcha(
        &mut self,
        id: &str,
        solver: &str,
        now: i64,
    ) -> Result<Captcha, StoreError> {
        let changed = self.conn().execute(
            "UPDATE captchas
             SET state = 'failed', failed_at = ?3, lease_until = NULL, context_enc = NULL
             WHERE id = ?1 AND state = 'solving' AND solver = ?2 AND lease_until > ?3
               AND expires_at > ?3",
            params![id, solver, now],
        )?;
        if changed == 0 {
            self.expire_if_due(id, now)?;
            return Err(self.captcha_unavailable(id)?);
        }
        self.captcha(id)?.ok_or_else(|| StoreError::NotFound {
            entity: "captchas",
            id: id.to_string(),
        })
    }

    pub fn release_captcha(
        &mut self,
        id: &str,
        solver: &str,
        now: i64,
        max_attempts: i64,
    ) -> Result<Captcha, StoreError> {
        if max_attempts <= 0 {
            return Err(StoreError::InvalidInput(
                "max_attempts 必须为正".to_string(),
            ));
        }
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let Some(current) = load(&tx, id)? else {
            return Err(StoreError::NotFound {
                entity: "captchas",
                id: id.to_string(),
            });
        };
        if matches!(current.state, CaptchaState::Pending | CaptchaState::Solving)
            && current.expires_at <= now
        {
            tx.execute(
                "UPDATE captchas SET state = 'expired', lease_until = NULL, context_enc = NULL
                 WHERE id = ?1 AND state IN ('pending', 'solving')",
                params![id],
            )?;
            tx.commit()?;
            return Err(StoreError::CaptchaUnavailable {
                id: id.to_string(),
                state: CaptchaState::Expired.as_str().to_string(),
            });
        }
        let holds_lease = current.state == CaptchaState::Solving
            && current.solver == solver
            && current.lease_until.is_some_and(|until| until > now);
        if !holds_lease {
            return Err(StoreError::CaptchaUnavailable {
                id: id.to_string(),
                state: current.state.as_str().to_string(),
            });
        }
        let attempts = current.attempts + 1;
        let changed = if attempts >= max_attempts {
            tx.execute(
                "UPDATE captchas
                 SET state = 'failed', attempts = ?2, failed_at = ?3, lease_until = NULL,
                     context_enc = NULL
                 WHERE id = ?1 AND state = 'solving' AND solver = ?4 AND lease_until > ?3",
                params![id, attempts, now, solver],
            )?
        } else {
            tx.execute(
                "UPDATE captchas
                 SET state = 'pending', attempts = ?2, solver = '', lease_until = NULL
                 WHERE id = ?1 AND state = 'solving' AND solver = ?4 AND lease_until > ?3",
                params![id, attempts, now, solver],
            )?
        };
        if changed != 1 {
            return Err(StoreError::CaptchaUnavailable {
                id: id.to_string(),
                state: current.state.as_str().to_string(),
            });
        }
        let released = load(&tx, id)?.ok_or_else(|| StoreError::NotFound {
            entity: "captchas",
            id: id.to_string(),
        })?;
        tx.commit()?;
        Ok(released)
    }

    pub fn open_captchas(&self, now: i64) -> Result<Vec<Captcha>, StoreError> {
        let mut stmt = self.conn().prepare(&format!(
            "SELECT {COLUMNS} FROM captchas
             WHERE state NOT IN ('consumed', 'expired') AND expires_at > ?1
             ORDER BY profile_id ASC, created_at ASC, id ASC"
        ))?;
        let rows = stmt.query_map(params![now], captcha_row)?;
        let mut captchas = Vec::new();
        for row in rows {
            captchas.push(row?);
        }
        Ok(captchas)
    }

    pub fn latest_captcha_for_run(
        &self,
        profile_id: i64,
        run_id: &str,
    ) -> Result<Option<Captcha>, StoreError> {
        Ok(self
            .conn()
            .query_row(
                &format!(
                    "SELECT {COLUMNS} FROM captchas
                     WHERE profile_id = ?1 AND run_id = ?2
                     ORDER BY created_at DESC, id DESC LIMIT 1"
                ),
                params![profile_id, run_id],
                captcha_row,
            )
            .optional()?)
    }

    fn expire_if_due(&mut self, id: &str, now: i64) -> Result<(), StoreError> {
        self.conn().execute(
            "UPDATE captchas SET state = 'expired', lease_until = NULL, context_enc = NULL
             WHERE id = ?1 AND state IN ('pending', 'solving') AND expires_at <= ?2",
            params![id, now],
        )?;
        Ok(())
    }

    fn captcha_unavailable(&self, id: &str) -> Result<StoreError, StoreError> {
        match self.captcha(id)? {
            None => Ok(StoreError::NotFound {
                entity: "captchas",
                id: id.to_string(),
            }),
            Some(row) => Ok(StoreError::CaptchaUnavailable {
                id: id.to_string(),
                state: row.state.as_str().to_string(),
            }),
        }
    }
}
