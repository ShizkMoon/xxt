//! 库表定义（D65：七张表，schema 只有这一处；A3 之后冻结）。
//!
//! 迁移用 `PRAGMA user_version`：0 → 1 是全量建表，之后每个版本的 DDL 变更各占一段
//! `if version < N`，幂等靠版本号本身。不写「向下迁移」，因为 xxt 的库可以从服务端与
//! keyring 重建，回滚靠删库。
//!
//! 时间列的最终口径是 Unix 整秒（`INTEGER`），`rate_state` 例外：它的三列是同一台
//! 时钟上的 Unix 毫秒，因为 `Page` 的 900ms 间隔与 540ms 下界都在秒以下，秒级游标
//! 表达不了节奏（§12.2 的抖动验收按毫秒算）。
//!
//! v1 的时间列是 `TEXT`（`datetime('now')`），迁移 5 把它们就地转成整秒。转不动的
//! 历史值按 0 落库而不是让整次打开失败：库可以从服务端重建，卡在打开这一步更糟。

use rusqlite::Connection;

/// 当前 schema 版本。加表或加列时 +1，并在 `migrate` 里追加一段。
pub const SCHEMA_VERSION: i32 = 5;

/// 七张表的表名，测试按它核对「该有的都有、删掉的没有」。
pub const TABLES: [&str; 7] = [
    "profiles",
    "jobs",
    "pending_writes",
    "control",
    "cache_page",
    "cache_negative",
    "rate_state",
];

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

/// 2：删 `answer_cache`（答案不落库），建 `cache_page`、`cache_negative`、`rate_state`。
const V2: &str = r#"
DROP TABLE IF EXISTS answer_cache;

CREATE TABLE cache_page (
    key          TEXT PRIMARY KEY,
    fetched_at   INTEGER NOT NULL,
    ttl_secs     INTEGER NOT NULL,
    payload_json TEXT NOT NULL
);

CREATE TABLE cache_negative (
    key      TEXT PRIMARY KEY,
    kind     TEXT NOT NULL CHECK (kind IN ('not_found','gone')),
    until_at INTEGER NOT NULL,
    note     TEXT
);

CREATE TABLE rate_state (
    profile_id    INTEGER NOT NULL REFERENCES profiles(id),
    scope         TEXT    NOT NULL,
    class         TEXT    NOT NULL,
    next_at       INTEGER NOT NULL DEFAULT 0,
    backoff_until INTEGER,
    strikes       INTEGER NOT NULL DEFAULT 0,
    last_hit      INTEGER,
    PRIMARY KEY (profile_id, scope)
);
"#;

/// 3：`pending_writes` 加 `intent`（人可读的动作描述），`kind` 放宽到三值。
/// SQLite 改不了 CHECK，只能重建表。
const V3: &str = r#"
PRAGMA foreign_keys = OFF;
BEGIN IMMEDIATE;
CREATE TABLE pending_writes_v3 (
    id           INTEGER PRIMARY KEY,
    profile_id   INTEGER NOT NULL REFERENCES profiles(id) ON DELETE CASCADE,
    kind         TEXT NOT NULL CHECK (kind IN ('hw_submit','hw_temp_save','study_quiz')),
    intent       TEXT NOT NULL,
    payload_json TEXT NOT NULL,
    created_at   TEXT NOT NULL DEFAULT (datetime('now')),
    resolved_at  TEXT
);
INSERT INTO pending_writes_v3 (id, profile_id, kind, intent, payload_json, created_at, resolved_at)
    SELECT id, profile_id, kind, '', payload_json, created_at, resolved_at FROM pending_writes;
DROP TABLE pending_writes;
ALTER TABLE pending_writes_v3 RENAME TO pending_writes;
COMMIT;
PRAGMA foreign_keys = ON;
"#;

/// 4：删 `ui_state`。TUI 已取消（D52），这张表只在早期草案里存在过。
const V4: &str = r#"
DROP TABLE IF EXISTS ui_state;
"#;

/// 5：目标 DDL 的收尾。
///
/// - `pending_writes.kind` 换成 `homework_submit` / `homework_temp_save` / `study_quiz`（D67 改名）。
/// - `jobs.paused_reason` 去掉 `risk`：风控不再进 job 状态，退避归 `rate_state`（D47）。
/// - 所有时间列改 `INTEGER`（Unix 整秒），默认值改成 `strftime('%s','now')`。
///
/// 两处与 §13.1 的 DDL 不一致，都是有意的：
///
/// - `ON DELETE CASCADE` 是 v1 就有的，§13.1 省略了它。留着，删账号时不留孤儿行。
/// - `profiles.cookie_blob_enc` 保持可空：NULL 表示这个账号还没有过一次会话，
///   `Store::has_cookies` 与 `load_cookies` 靠它区分「没会话」与「解不开」。
const V5: &str = r#"
PRAGMA foreign_keys = OFF;
BEGIN IMMEDIATE;

CREATE TABLE profiles_v5 (
    id              INTEGER PRIMARY KEY,
    phone           TEXT NOT NULL UNIQUE,
    name            TEXT NOT NULL DEFAULT '',
    uid             TEXT NOT NULL,
    fid             TEXT NOT NULL,
    cookie_blob_enc BLOB,
    created_at      INTEGER NOT NULL,
    last_login_at   INTEGER
);
INSERT INTO profiles_v5 (id, phone, name, uid, fid, cookie_blob_enc, created_at, last_login_at)
    SELECT id, phone, COALESCE(name, ''), COALESCE(uid, ''), COALESCE(fid, ''), cookie_blob_enc,
           COALESCE(CAST(strftime('%s', created_at) AS INTEGER), 0),
           CAST(strftime('%s', last_login_at) AS INTEGER)
      FROM profiles;
DROP TABLE profiles;
ALTER TABLE profiles_v5 RENAME TO profiles;

CREATE TABLE jobs_v5 (
    id              INTEGER PRIMARY KEY,
    profile_id      INTEGER NOT NULL REFERENCES profiles(id) ON DELETE CASCADE,
    course_id       TEXT NOT NULL,
    course_name     TEXT NOT NULL,
    knowledge_id    TEXT NOT NULL,
    jobid           TEXT NOT NULL,
    kind            TEXT NOT NULL CHECK (kind IN ('video','audio','document','read','quiz')),
    state           TEXT NOT NULL CHECK (state IN
                        ('queued','running','paused','unconfirmed','done','failed','dead','skipped')),
    paused_reason   TEXT CHECK (paused_reason IN ('captcha','manual','window')),
    checkpoint_secs INTEGER NOT NULL DEFAULT 0,
    attempts        INTEGER NOT NULL DEFAULT 0,
    last_error      TEXT,
    created_at      INTEGER NOT NULL,
    updated_at      INTEGER NOT NULL,
    UNIQUE (profile_id, knowledge_id, jobid)
);
INSERT INTO jobs_v5 (id, profile_id, course_id, course_name, knowledge_id, jobid, kind, state,
                     paused_reason, checkpoint_secs, attempts, last_error, created_at, updated_at)
    SELECT id, profile_id, course_id, COALESCE(course_name, ''), CAST(knowledge_id AS TEXT), jobid,
           kind, state,
           CASE paused_reason WHEN 'risk' THEN 'manual' ELSE paused_reason END,
           checkpoint_secs, attempts, last_error,
           COALESCE(CAST(strftime('%s', created_at) AS INTEGER), 0),
           COALESCE(CAST(strftime('%s', updated_at) AS INTEGER), 0)
      FROM jobs;
DROP TABLE jobs;
ALTER TABLE jobs_v5 RENAME TO jobs;
CREATE INDEX idx_jobs_profile_state ON jobs (profile_id, state);

CREATE TABLE pending_writes_v5 (
    id           INTEGER PRIMARY KEY,
    profile_id   INTEGER NOT NULL REFERENCES profiles(id) ON DELETE CASCADE,
    kind         TEXT NOT NULL CHECK (kind IN ('homework_submit','homework_temp_save','study_quiz')),
    intent       TEXT NOT NULL,
    payload_json TEXT NOT NULL,
    created_at   INTEGER NOT NULL,
    resolved_at  INTEGER
);
INSERT INTO pending_writes_v5 (id, profile_id, kind, intent, payload_json, created_at, resolved_at)
    SELECT id, profile_id,
           CASE kind WHEN 'hw_submit' THEN 'homework_submit'
                     WHEN 'hw_temp_save' THEN 'homework_temp_save'
                     ELSE kind END,
           intent, payload_json,
           COALESCE(CAST(strftime('%s', created_at) AS INTEGER), 0),
           CAST(strftime('%s', resolved_at) AS INTEGER)
      FROM pending_writes;
DROP TABLE pending_writes;
ALTER TABLE pending_writes_v5 RENAME TO pending_writes;

CREATE TABLE control_v5 (
    id          INTEGER PRIMARY KEY,
    command     TEXT NOT NULL CHECK (command IN ('pause','resume','stop')),
    arg         TEXT,
    created_at  INTEGER NOT NULL,
    consumed_at INTEGER
);
INSERT INTO control_v5 (id, command, arg, created_at, consumed_at)
    SELECT id, command, arg,
           COALESCE(CAST(strftime('%s', created_at) AS INTEGER), 0),
           CAST(strftime('%s', consumed_at) AS INTEGER)
      FROM control;
DROP TABLE control;
ALTER TABLE control_v5 RENAME TO control;

COMMIT;
PRAGMA foreign_keys = ON;
"#;

/// 连接级 PRAGMA 与迁移。每次开库都跑，开销是一次 pragma 读。
pub fn initialize(conn: &Connection) -> rusqlite::Result<()> {
    conn.pragma_update(None, "journal_mode", "WAL")?;
    conn.pragma_update(None, "synchronous", "NORMAL")?;
    conn.pragma_update(None, "busy_timeout", 5000)?;
    conn.pragma_update(None, "foreign_keys", "ON")?;
    // 排序与临时索引留在内存里，不落临时目录（§3.2 的写集约束，§13.2）。
    conn.pragma_update(None, "temp_store", "MEMORY")?;
    migrate(conn)
}

fn migrate(conn: &Connection) -> rusqlite::Result<()> {
    let mut version: i32 = conn.pragma_query_value(None, "user_version", |row| row.get(0))?;
    if version > SCHEMA_VERSION {
        return Err(rusqlite::Error::SqliteFailure(
            rusqlite::ffi::Error::new(1),
            Some(format!(
                "库 schema 版本 {version} 高于程序支持的 {SCHEMA_VERSION}：请升级 xxt"
            )),
        ));
    }
    if version == 0 {
        conn.execute_batch(V1)?;
        conn.pragma_update(None, "user_version", 1)?;
        version = 1;
    }
    for (target, script) in [(2, V2), (3, V3), (4, V4), (5, V5)] {
        if version < target {
            conn.execute_batch(script)?;
            conn.pragma_update(None, "user_version", target)?;
            version = target;
        }
    }
    Ok(())
}
