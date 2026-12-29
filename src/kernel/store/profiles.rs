//! profile 表访问：创建、查询、列表与登录状态更新。

use rusqlite::{OptionalExtension, Row, params};

use super::{NewProfile, Profile, Store, StoreError, map_write_error};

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
    pub fn create_profile(&mut self, new: NewProfile, now: i64) -> Result<Profile, StoreError> {
        self.insert_profile(new, now, None)
    }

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

    pub fn list_profiles(&self) -> Result<Vec<Profile>, StoreError> {
        let mut stmt = self
            .conn()
            .prepare(&format!("SELECT {COLUMNS} FROM profiles ORDER BY id ASC"))?;
        let rows = stmt.query_map([], profile_row)?;
        Ok(rows.collect::<Result<Vec<_>, _>>()?)
    }

    pub fn create_profile_logged_in(
        &mut self,
        new: NewProfile,
        now: i64,
    ) -> Result<Profile, StoreError> {
        self.insert_profile(new, now, Some(now))
    }

    fn insert_profile(
        &mut self,
        new: NewProfile,
        created_at: i64,
        last_login_at: Option<i64>,
    ) -> Result<Profile, StoreError> {
        self.conn()
            .execute(
                "INSERT INTO profiles (phone, name, uid, fid, cookie_blob_enc, created_at, last_login_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                params![
                    new.phone,
                    new.name,
                    new.uid,
                    new.fid,
                    new.cookie_blob_enc,
                    created_at,
                    last_login_at
                ],
            )
            .map_err(|err| map_write_error("profiles", err))?;
        let id = self.conn().last_insert_rowid();
        self.profile_required(id)
    }

    fn profile_required(&self, id: i64) -> Result<Profile, StoreError> {
        self.profile(id)?.ok_or_else(|| StoreError::NotFound {
            entity: "profiles",
            id: id.to_string(),
        })
    }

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
        self.profile_required(id)
    }

    pub fn update_profile_cookies_if_unchanged(
        &mut self,
        id: i64,
        expected_cookie_blob_enc: &[u8],
        cookie_blob_enc: &[u8],
    ) -> Result<bool, StoreError> {
        let changed = self
            .conn()
            .execute(
                "UPDATE profiles SET cookie_blob_enc = ?3 WHERE id = ?1 AND cookie_blob_enc = ?2",
                params![id, expected_cookie_blob_enc, cookie_blob_enc],
            )
            .map_err(|err| map_write_error("profiles", err))?;
        Ok(changed > 0)
    }

    pub fn update_profile_imported_cookies(
        &mut self,
        id: i64,
        uid: &str,
        fid: &str,
        cookie_blob_enc: &[u8],
        name: Option<&str>,
    ) -> Result<Profile, StoreError> {
        self.write_imported_cookies(id, None, uid, fid, cookie_blob_enc, name)
    }

    pub fn update_profile_imported_cookies_if_unchanged(
        &mut self,
        id: i64,
        expected_cookie_blob_enc: &[u8],
        uid: &str,
        fid: &str,
        cookie_blob_enc: &[u8],
        name: Option<&str>,
    ) -> Result<Profile, StoreError> {
        self.write_imported_cookies(
            id,
            Some(expected_cookie_blob_enc),
            uid,
            fid,
            cookie_blob_enc,
            name,
        )
    }

    fn write_imported_cookies(
        &mut self,
        id: i64,
        expected_cookie_blob_enc: Option<&[u8]>,
        uid: &str,
        fid: &str,
        cookie_blob_enc: &[u8],
        name: Option<&str>,
    ) -> Result<Profile, StoreError> {
        let changed = self
            .conn()
            .execute(
                "UPDATE profiles
                 SET uid = ?3, fid = ?4, cookie_blob_enc = ?5, name = COALESCE(?6, name)
                 WHERE id = ?1 AND (?2 IS NULL OR cookie_blob_enc = ?2)",
                params![
                    id,
                    expected_cookie_blob_enc,
                    uid,
                    fid,
                    cookie_blob_enc,
                    name
                ],
            )
            .map_err(|err| map_write_error("profiles", err))?;
        if changed == 0 {
            if expected_cookie_blob_enc.is_some() && self.profile(id)?.is_some() {
                return Err(StoreError::Conflict {
                    entity: "profiles",
                    detail: format!("profile {id} 的会话 cookie 已被其他操作更新"),
                });
            }
            return Err(StoreError::NotFound {
                entity: "profiles",
                id: id.to_string(),
            });
        }
        self.profile_required(id)
    }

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
        self.profile_required(id)
    }
}
