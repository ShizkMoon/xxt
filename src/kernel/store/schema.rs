//! schema：v1 的 8 张核心/服务表 + v2 的签到位置表。
//!
//! 这里只有一份 DDL，列、CHECK、UNIQUE 与索引逐字对应设计文档。迁移用
//! `PRAGMA user_version`：每段迁移在 `IMMEDIATE` 事务里只追加新对象并更新版本号，重复打开幂等；
//! 版本高于当前程序支持的值直接报 `SchemaTooNew`，不尝试降级。

use rusqlite::{Connection, TransactionBehavior};

use super::StoreError;

/// 当前 schema 版本。加表或加列时 +1，并在 `migrate` 里追加一段。
pub const SCHEMA_VERSION: i32 = 2;

/// 当前全部 9 张表；测试按它核对「该有的都有、旧表没有留下」。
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

/// 设计文档列出的全部索引（`runs_active` 为部分唯一索引）。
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

/// 连接级 PRAGMA 与迁移。每次开库都跑，开销是一次 pragma 读。
///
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
        return Err(StoreError::SchemaTooNew {
            found: version,
            supported: SCHEMA_VERSION,
        });
    }
    if version == SCHEMA_VERSION {
        return Ok(());
    }
    // 按版本逐段追加；每段只创建新对象，不重建或改写旧表数据。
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

#[cfg(test)]
mod tests {
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU32, Ordering};

    use rusqlite::Connection;

    use super::*;

    static NEXT: AtomicU32 = AtomicU32::new(0);

    struct TestDb {
        path: PathBuf,
    }

    impl TestDb {
        fn new(tag: &str) -> Self {
            let dir = std::env::temp_dir().join(format!(
                "xxt-kernel-schema-test-{}-{}-{}",
                std::process::id(),
                tag,
                NEXT.fetch_add(1, Ordering::SeqCst)
            ));
            std::fs::create_dir_all(&dir).unwrap();
            Self {
                path: dir.join("xxt.db"),
            }
        }
    }

    impl Drop for TestDb {
        fn drop(&mut self) {
            if let Some(dir) = self.path.parent() {
                let _ = std::fs::remove_dir_all(dir);
            }
        }
    }

    fn pragma_i64(conn: &Connection, name: &str) -> i64 {
        conn.pragma_query_value(None, name, |row| row.get(0))
            .unwrap()
    }

    #[test]
    fn initialize_sets_connection_pragmas_and_is_idempotent() {
        let db = TestDb::new("pragmas");
        let mut conn = Connection::open(&db.path).unwrap();
        initialize(&mut conn).unwrap();

        assert_eq!(pragma_i64(&conn, "foreign_keys"), 1);
        assert_eq!(pragma_i64(&conn, "busy_timeout"), 5000);
        assert_eq!(pragma_i64(&conn, "synchronous"), 1, "NORMAL");
        assert_eq!(pragma_i64(&conn, "temp_store"), 2, "MEMORY");
        let journal: String = conn
            .pragma_query_value(None, "journal_mode", |row| row.get(0))
            .unwrap();
        assert_eq!(journal, "wal");
        assert_eq!(pragma_i64(&conn, "user_version"), 2);

        // 重复 initialize 不改版本、不重建表。
        initialize(&mut conn).unwrap();
        assert_eq!(pragma_i64(&conn, "user_version"), 2);
        conn.execute(
            "INSERT INTO profiles(phone, uid, fid, cookie_blob_enc, created_at)
             VALUES ('13800000000', 'u', 'f', x'00', 1)",
            [],
        )
        .unwrap();
        initialize(&mut conn).unwrap();
        let count: i64 = conn
            .query_row("SELECT COUNT(*) FROM profiles", [], |row| row.get(0))
            .unwrap();
        assert_eq!(count, 1);
    }

    #[test]
    fn newer_user_version_is_rejected() {
        let db = TestDb::new("too-new");
        let mut conn = Connection::open(&db.path).unwrap();
        initialize(&mut conn).unwrap();
        conn.pragma_update(None, "user_version", 3).unwrap();

        let err = initialize(&mut conn).unwrap_err();
        assert!(matches!(
            err,
            StoreError::SchemaTooNew {
                found: 3,
                supported: 2
            }
        ));
    }

    #[test]
    fn v1_ddl_creates_exact_tables_and_indexes() {
        let db = TestDb::new("tables");
        let mut conn = Connection::open(&db.path).unwrap();
        initialize(&mut conn).unwrap();

        let mut tables: Vec<String> = conn
            .prepare(
                "SELECT name FROM sqlite_master
                 WHERE type = 'table' AND name NOT LIKE 'sqlite_%' ORDER BY name",
            )
            .unwrap()
            .query_map([], |row| row.get(0))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        tables.sort();
        let mut expected_tables: Vec<String> = TABLES.iter().map(|s| s.to_string()).collect();
        expected_tables.sort();
        assert_eq!(tables, expected_tables);

        let mut indexes: Vec<String> = conn
            .prepare(
                "SELECT name FROM sqlite_master
                 WHERE type = 'index' AND name NOT LIKE 'sqlite_%' ORDER BY name",
            )
            .unwrap()
            .query_map([], |row| row.get(0))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        indexes.sort();
        let mut expected_indexes: Vec<String> = INDEXES.iter().map(|s| s.to_string()).collect();
        expected_indexes.sort();
        assert_eq!(indexes, expected_indexes);

        // 旧库的 3 张表不能出现在 v2 里。
        for legacy in [
            "jobs",
            "pending_writes",
            "rate_state",
            "control",
            "cache_page",
            "cache_negative",
        ] {
            let count: i64 = conn
                .query_row(
                    "SELECT COUNT(*) FROM sqlite_master WHERE type = 'table' AND name = ?1",
                    [legacy],
                    |row| row.get(0),
                )
                .unwrap();
            assert_eq!(count, 0, "{legacy} 不应存在");
        }
    }
}
