//! SQLite 持久层：唯一持久状态（D3）。WAL 让 daemon 与 CLI/TUI 并发读写同一库。
//!
//! 这一层只做「库」，不做决策：状态转移的合法性在 engine（D7），
//! 这里提供的是幂等的 upsert/读取，供 app 用例与 engine 的 `CheckpointStore` 实现共用。

pub mod rate;
pub mod schema;

use std::collections::BTreeMap;

use crate::proto::session::CookieJar;
use anyhow::{Context, Result};
use rusqlite::{Connection, OpenFlags, OptionalExtension};

use crate::config::Paths;
use crate::creds::MasterKey;

pub struct Store {
    conn: Connection,
}

impl Store {
    /// 打开（或创建）库并跑迁移。写路径：登录、checkpoint。
    pub fn open(paths: &Paths) -> Result<Self> {
        paths.ensure_root()?;
        let conn = Connection::open(paths.db_file())
            .with_context(|| format!("打开数据库失败：{}", paths.db_file().display()))?;
        schema::initialize(&conn).context("初始化数据库 schema 失败")?;
        Ok(Self { conn })
    }

    /// 只读打开；库不存在返回 None。读路径（status、doctor）用它，避免顺手建库。
    pub fn open_existing(paths: &Paths) -> Result<Option<Self>> {
        if !paths.db_file().exists() {
            return Ok(None);
        }
        let conn = Connection::open_with_flags(
            paths.db_file(),
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )
        .with_context(|| format!("只读打开数据库失败：{}", paths.db_file().display()))?;
        conn.pragma_update(None, "busy_timeout", 5000)?;
        Ok(Some(Self { conn }))
    }

    /// 读回该账号的 cookie jar。解密失败按「凭据失效」处理：返回错误让上层重新登录，
    /// 而不是带着半截 cookie 去请求。
    pub fn load_cookies(&self, master: &MasterKey, phone: &str) -> Result<Option<CookieJar>> {
        let blob: Option<Vec<u8>> = self
            .conn
            .query_row(
                "SELECT cookie_blob_enc FROM profiles WHERE phone = ?1",
                [phone],
                |row| row.get(0),
            )
            .optional()?;
        let Some(blob) = blob else {
            return Ok(None);
        };
        let plaintext = master.decrypt(&blob)?;
        let map: BTreeMap<String, String> =
            serde_json::from_slice(&plaintext).context("cookie jar 解密后不是合法 JSON")?;
        Ok(Some(CookieJar::from_map(map)))
    }

    /// 登录成功或 cookie 轮换后写回。密码从不进这里（D4）。
    ///
    /// 时间列是 Unix 整秒（schema 5）：`profiles.created_at` 走默认，`last_login_at` 在这里写。
    pub fn save_session(
        &self,
        master: &MasterKey,
        phone: &str,
        uid: &str,
        fid: &str,
        name: Option<&str>,
        jar: &CookieJar,
    ) -> Result<()> {
        let plaintext = serde_json::to_vec(&jar.to_map()).context("序列化 cookie jar 失败")?;
        let blob = master.encrypt(&plaintext)?;
        self.conn
            .execute(
                "INSERT INTO profiles (phone, name, uid, fid, cookie_blob_enc, created_at, last_login_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, CAST(strftime('%s','now') AS INTEGER), CAST(strftime('%s','now') AS INTEGER))
                 ON CONFLICT(phone) DO UPDATE SET
                     name = excluded.name,
                     uid = excluded.uid,
                     fid = excluded.fid,
                     cookie_blob_enc = excluded.cookie_blob_enc,
                     last_login_at = excluded.last_login_at",
                rusqlite::params![phone, name.unwrap_or(""), uid, fid, blob],
            )
            .context("写入 profiles 失败")?;
        Ok(())
    }

    /// 最近一次登录距今的小时数（保留 1 位小数，与旧 `cookies_age_h` 同口径）。
    pub fn cookie_age_hours(&self) -> Result<Option<f64>> {
        let age: Option<f64> = self
            .conn
            .query_row(
                "SELECT ROUND((strftime('%s','now') - last_login_at) / 3600.0, 1)
                 FROM profiles
                 WHERE cookie_blob_enc IS NOT NULL AND last_login_at IS NOT NULL
                 ORDER BY last_login_at DESC
                 LIMIT 1",
                [],
                |row| row.get(0),
            )
            .optional()?
            .flatten();
        Ok(age)
    }

    /// 本库是否已有可用会话（status 的 `cookies` 字段）。
    pub fn has_cookies(&self) -> Result<bool> {
        let count: i64 = self.conn.query_row(
            "SELECT COUNT(*) FROM profiles WHERE cookie_blob_enc IS NOT NULL",
            [],
            |row| row.get(0),
        )?;
        Ok(count > 0)
    }
}
