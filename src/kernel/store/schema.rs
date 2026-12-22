//! schema：v1 的 8 张核心/服务表 + v2 的签到位置表。
//!
//! 这里只有一份 DDL，列、CHECK、UNIQUE 与索引逐字对应设计文档。迁移用
//! `PRAGMA user_version`：每段迁移在 `IMMEDIATE` 事务里只追加新对象并更新版本号，重复打开幂等；
//! 版本高于当前程序支持的值直接报 `SchemaTooNew`，不尝试降级。

use super::StoreError;
use rusqlite::{Connection, TransactionBehavior};
pub const SCHEMA_VERSION: i32 = 2;
pub const TABLES: [&str; 9] = [
    "profiles",
    "runs",
    "gates",
    "captchas",
    "write_intents",
    "api_keys",
    "events",
    "outbox",
    "checkin_locations",
];
pub const INDEXES: [&str; 8] = [
    "runs_active",
    "runs_due",
    "runs_profile_state",
    "events_profile_seq",
    "events_run_seq",
    "outbox_due",
    "captchas_state",
    "captchas_profile_state",
];
const V1: &str = r#"
CREATE TABLE profiles(id INTEGER PRIMARY KEY, phone TEXT NOT NULL UNIQUE, name TEXT NOT NULL DEFAULT '',
         uid TEXT NOT NULL, fid TEXT NOT NULL, cookie_blob_enc BLOB NOT NULL,
         created_at INTEGER NOT NULL, last_login_at INTEGER);
CREATE TABLE runs(id TEXT PRIMARY KEY, profile_id INTEGER NOT NULL REFERENCES profiles(id),
     kind TEXT NOT NULL CHECK (kind IN ('study','submit','materialize')),
     state TEXT NOT NULL CHECK (state IN ('running','waiting','done','failed','dead','cancelled')),
     waiting_reason TEXT CHECK (waiting_reason IN ('answer','captcha','rate','window','manual','auth')),
     not_before INTEGER, checkpoint TEXT NOT NULL, result TEXT,
     input_digest TEXT NOT NULL, attempts INTEGER NOT NULL DEFAULT 0,
     lease_owner TEXT, lease_until INTEGER,
     created_at INTEGER NOT NULL, updated_at INTEGER NOT NULL);
CREATE UNIQUE INDEX runs_active ON runs(profile_id, kind, input_digest)
  WHERE state IN ('running','waiting');
CREATE TABLE gates(profile_id INTEGER NOT NULL, scope TEXT NOT NULL, class TEXT NOT NULL,
      next_at INTEGER NOT NULL, backoff_until INTEGER, strikes INTEGER NOT NULL DEFAULT 0,
      PRIMARY KEY (profile_id, scope, class));
CREATE TABLE captchas(id TEXT PRIMARY KEY, profile_id INTEGER, run_id TEXT,
         purpose TEXT NOT NULL CHECK (purpose IN ('platform','login')),
         kind TEXT NOT NULL, scope TEXT NOT NULL,
         state TEXT NOT NULL CHECK (state IN ('pending','solving','consumed','failed','expired')),
         payload TEXT NOT NULL, context_enc BLOB, solver TEXT NOT NULL,
         attempts INTEGER NOT NULL DEFAULT 0, expires_at INTEGER NOT NULL,
         lease_until INTEGER, created_at INTEGER NOT NULL,
         consumed_at INTEGER, failed_at INTEGER);
CREATE TABLE write_intents(profile_id INTEGER NOT NULL, business_key TEXT NOT NULL,
              run_id TEXT NOT NULL, step_key TEXT NOT NULL,
              request_digest TEXT NOT NULL,
              state TEXT NOT NULL CHECK (state IN ('intent','confirmed','unknown','failed')),
              response_ref TEXT, created_at INTEGER NOT NULL, confirmed_at INTEGER,
              PRIMARY KEY (profile_id, business_key));
CREATE TABLE api_keys(id TEXT PRIMARY KEY, label TEXT NOT NULL, key_prefix TEXT NOT NULL,
         key_hash TEXT NOT NULL UNIQUE, profile_id INTEGER, scopes TEXT NOT NULL,
         created_at INTEGER NOT NULL, last_used_at INTEGER, revoked_at INTEGER);
CREATE TABLE events(seq INTEGER PRIMARY KEY AUTOINCREMENT, profile_id INTEGER NOT NULL, run_id TEXT,
       type TEXT NOT NULL, payload TEXT NOT NULL, created_at INTEGER NOT NULL);
CREATE TABLE outbox(id INTEGER PRIMARY KEY AUTOINCREMENT, profile_id INTEGER NOT NULL,
       event_seq INTEGER NOT NULL, channel TEXT NOT NULL,
       state TEXT NOT NULL CHECK (state IN ('pending','delivering','delivered','dead')),
       attempts INTEGER NOT NULL DEFAULT 0, next_at INTEGER NOT NULL,
       lease_until INTEGER, last_error TEXT, created_at INTEGER NOT NULL, delivered_at INTEGER,
       UNIQUE (event_seq, channel));
CREATE INDEX runs_due ON runs(state, not_before);
CREATE INDEX runs_profile_state ON runs(profile_id, state);
CREATE INDEX events_profile_seq ON events(profile_id, seq);
CREATE INDEX events_run_seq ON events(run_id, seq);
CREATE INDEX outbox_due ON outbox(state, next_at);
CREATE INDEX captchas_state ON captchas(state, expires_at);
CREATE INDEX captchas_profile_state ON captchas(profile_id, state);
"#;
const V2: &str = r#"
CREATE TABLE checkin_locations(
    profile_id INTEGER PRIMARY KEY REFERENCES profiles(id) ON DELETE CASCADE,
    latitude REAL NOT NULL,
    longitude REAL NOT NULL,
    address TEXT NOT NULL,
    updated_at INTEGER NOT NULL
);
"#;
/// `busy_timeout` 最先设：并发打开同一个新库时，其余 pragma 与迁移本身也要等锁。
pub fn initialize(conn: &mut Connection) -> Result<(), StoreError> {
    conn.pragma_update(None, "busy_timeout", 5000)?;
    conn.pragma_update(None, "journal_mode", "WAL")?;
    conn.pragma_update(None, "synchronous", "NORMAL")?;
    conn.pragma_update(None, "temp_store", "MEMORY")?;
    conn.pragma_update(None, "foreign_keys", "ON")?;
    migrate(conn)
}
fn migrate(conn: &mut Connection) -> Result<(), StoreError> {
    let version: i32 = conn.pragma_query_value(None, "user_version", |row| row.get(0))?;
    if version > SCHEMA_VERSION {
        fail! { StoreError::SchemaTooNew {found: version, supported: SCHEMA_VERSION,} };
    }
    if version == SCHEMA_VERSION {
        return Ok(());
    }
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    if version < 1 {
        tx.execute_batch(V1)?;
    }
    if version < 2 {
        tx.execute_batch(V2)?;
    }
    tx.pragma_update(None, "user_version", SCHEMA_VERSION)?;
    tx.commit()?;
    Ok(())
}
