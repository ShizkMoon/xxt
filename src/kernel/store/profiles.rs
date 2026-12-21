//! `profiles` 读写：新增、按 id / 手机号查询、登录成功后的字段更新。

use rusqlite::{params, OptionalExtension, Row};

use super::{map_write_error, NewProfile, Profile, Store, StoreError};

const COLUMNS: &str = "id, phone, name, uid, fid, cookie_blob_enc, created_at, last_login_at";

fn profile_row(row: &Row<'_>) -> rusqlite::Result<Profile> {
    Ok(Profile {
        id: row.get(0)?,
        phone: row.get(1)?,
        name: row.get(2)?,
        uid: row.get(3)?,
        fid: row.get(4)?,
        cookie_blob_enc: row.get(5)?,
        created_at: row.get(6)?,
        last_login_at: row.get(7)?,
    })
}

impl Store {
    /// 新增一个 profile。手机号已存在时返回 `Conflict`。
    pub fn create_profile(&mut self, new: NewProfile, now: i64) -> Result<Profile, StoreError> {
        self.conn()
            .execute(
                "INSERT INTO profiles (phone, name, uid, fid, cookie_blob_enc, created_at, last_login_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, NULL)",
                params![new.phone, new.name, new.uid, new.fid, new.cookie_blob_enc, now],
            )
            .map_err(|err| map_write_error("profiles", err))?;
        let id = self.conn().last_insert_rowid();
        self.profile(id)?.ok_or_else(|| StoreError::NotFound {
            entity: "profiles",
            id: id.to_string(),
        })
    }

    /// 按 id 读；没有返回 `None`。
    pub fn profile(&self, id: i64) -> Result<Option<Profile>, StoreError> {
        Ok(self
            .conn()
            .query_row(
                &format!("SELECT {COLUMNS} FROM profiles WHERE id = ?1"),
                params![id],
                profile_row,
            )
            .optional()?)
    }

    /// 列出全部 profile，按 id 升序（`account status` 无选中 profile 时用）。
    pub fn list_profiles(&self) -> Result<Vec<Profile>, StoreError> {
        let mut stmt = self
            .conn()
            .prepare(&format!("SELECT {COLUMNS} FROM profiles ORDER BY id ASC"))?;
        let rows = stmt.query_map([], profile_row)?;
        let mut profiles = Vec::new();
        for row in rows {
            profiles.push(row?);
        }
        Ok(profiles)
    }

    /// 新手机号首次登录成功时一次性写入，`last_login_at` 为本次登录时刻。
    pub fn create_profile_logged_in(
        &mut self,
        new: NewProfile,
        now: i64,
    ) -> Result<Profile, StoreError> {
        self.conn()
            .execute(
                "INSERT INTO profiles (phone, name, uid, fid, cookie_blob_enc, created_at, last_login_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?6)",
                params![new.phone, new.name, new.uid, new.fid, new.cookie_blob_enc, now],
            )
            .map_err(|err| map_write_error("profiles", err))?;
        let id = self.conn().last_insert_rowid();
        self.profile(id)?.ok_or_else(|| StoreError::NotFound {
            entity: "profiles",
            id: id.to_string(),
        })
    }

    /// 会话探测 / 校验后 cookie 轮换：只替换密文，不改 `last_login_at` 与其他字段。
    pub fn update_profile_cookies(
        &mut self,
        id: i64,
        cookie_blob_enc: &[u8],
    ) -> Result<Profile, StoreError> {
        let changed = self
            .conn()
            .execute(
                "UPDATE profiles SET cookie_blob_enc = ?2 WHERE id = ?1",
                params![id, cookie_blob_enc],
            )
            .map_err(|err| map_write_error("profiles", err))?;
        if changed == 0 {
            return Err(StoreError::NotFound {
                entity: "profiles",
                id: id.to_string(),
            });
        }
        self.profile(id)?.ok_or_else(|| StoreError::NotFound {
            entity: "profiles",
            id: id.to_string(),
        })
    }

    /// 按手机号读；没有返回 `None`。
    pub fn profile_by_phone(&self, phone: &str) -> Result<Option<Profile>, StoreError> {
        Ok(self
            .conn()
            .query_row(
                &format!("SELECT {COLUMNS} FROM profiles WHERE phone = ?1"),
                params![phone],
                profile_row,
            )
            .optional()?)
    }

    /// 登录成功或 cookie 轮换后写回 `uid` / `fid` / 加密 cookie 与 `last_login_at`。
    ///
    /// `name` 为 `None` 时保留原值；密码从不进这里。
    pub fn update_profile_login(
        &mut self,
        id: i64,
        uid: &str,
        fid: &str,
        cookie_blob_enc: &[u8],
        name: Option<&str>,
        now: i64,
    ) -> Result<Profile, StoreError> {
        let changed = self
            .conn()
            .execute(
                "UPDATE profiles
                 SET uid = ?2, fid = ?3, cookie_blob_enc = ?4,
                     name = COALESCE(?5, name), last_login_at = ?6
                 WHERE id = ?1",
                params![id, uid, fid, cookie_blob_enc, name, now],
            )
            .map_err(|err| map_write_error("profiles", err))?;
        if changed == 0 {
            return Err(StoreError::NotFound {
                entity: "profiles",
                id: id.to_string(),
            });
        }
        self.profile(id)?.ok_or_else(|| StoreError::NotFound {
            entity: "profiles",
            id: id.to_string(),
        })
    }
}
