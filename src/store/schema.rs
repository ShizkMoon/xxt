//! 库表定义（D3：五张表，schema 只有这一处）。
//!
//! 迁移用 `PRAGMA user_version`：0 → 1 是全量建表。往后每加一版只追加 `if version < N`
//! 一段，不写「向下迁移」，因为 xxt 的库可以从服务端与 keyring 重建，回滚靠删库。

use rusqlite::Connection;

/// 当前 schema 版本。加表或加列时 +1，并在 `migrate` 里追加一段。
pub const SCHEMA_VERSION: i32 = 1;

const V1: &str = r#"
CREATE TABLE profiles (
    id              INTEGER PRIMARY KEY,
    phone           TEXT NOT NULL UNIQUE,
    name            TEXT,
    uid             TEXT,
    fid             TEXT,
    cookie_blob_enc BLOB,
    created_at      TEXT NOT NULL DEFAULT (datetime('now')),
    last_login_at   TEXT
);

CREATE TABLE jobs (
    id             INTEGER PRIMARY KEY,
    profile_id     INTEGER NOT NULL REFERENCES profiles(id) ON DELETE CASCADE,
    course_id      TEXT NOT NULL,
    course_name    TEXT,
    knowledge_id   INTEGER NOT NULL,
    jobid          TEXT NOT NULL,
    kind           TEXT NOT NULL CHECK (kind IN ('video','audio','document','read','quiz')),
    state          TEXT NOT NULL CHECK (state IN
                       ('queued','running','paused','unconfirmed','done','failed','dead','skipped')),
    paused_reason  TEXT CHECK (paused_reason IN ('captcha','risk','manual','window')),
    checkpoint_secs INTEGER NOT NULL DEFAULT 0,
    attempts       INTEGER NOT NULL DEFAULT 0,
    last_error     TEXT,
    created_at     TEXT NOT NULL DEFAULT (datetime('now')),
    updated_at     TEXT NOT NULL DEFAULT (datetime('now')),
    UNIQUE (profile_id, knowledge_id, jobid)
);
CREATE INDEX idx_jobs_profile_state ON jobs (profile_id, state);

CREATE TABLE pending_writes (
    id           INTEGER PRIMARY KEY,
    profile_id   INTEGER NOT NULL REFERENCES profiles(id) ON DELETE CASCADE,
    kind         TEXT NOT NULL CHECK (kind IN ('hw_submit','hw_temp_save')),
    payload_json TEXT NOT NULL,
    created_at   TEXT NOT NULL DEFAULT (datetime('now')),
    resolved_at  TEXT
);

CREATE TABLE answer_cache (
    question_hash TEXT PRIMARY KEY,
    answer_json   TEXT NOT NULL,
    source        TEXT,
    created_at    TEXT NOT NULL DEFAULT (datetime('now')),
    expires_at    TEXT NOT NULL
);

CREATE TABLE control (
    id          INTEGER PRIMARY KEY,
    command     TEXT NOT NULL CHECK (command IN ('pause','resume','stop')),
    arg         TEXT,
    created_at  TEXT NOT NULL DEFAULT (datetime('now')),
    consumed_at TEXT
);
"#;

/// 连接级 PRAGMA 与迁移。每次开库都跑，开销是一次 pragma 读。
pub fn initialize(conn: &Connection) -> rusqlite::Result<()> {
    conn.pragma_update(None, "journal_mode", "WAL")?;
    conn.pragma_update(None, "synchronous", "NORMAL")?;
    conn.pragma_update(None, "busy_timeout", 5000)?;
    conn.pragma_update(None, "foreign_keys", "ON")?;
    migrate(conn)
}

fn migrate(conn: &Connection) -> rusqlite::Result<()> {
    let version: i32 = conn.pragma_query_value(None, "user_version", |row| row.get(0))?;
    if version == 0 {
        conn.execute_batch(V1)?;
        conn.pragma_update(None, "user_version", SCHEMA_VERSION)?;
        return Ok(());
    }
    if version > SCHEMA_VERSION {
        return Err(rusqlite::Error::SqliteFailure(
            rusqlite::ffi::Error::new(1),
            Some(format!(
                "库 schema 版本 {version} 高于程序支持的 {SCHEMA_VERSION}：请升级 xxt"
            )),
        ));
    }
    Ok(())
}
