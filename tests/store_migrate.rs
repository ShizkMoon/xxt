//! A3 验收：v1 库升到 v5、再开幂等、七张表齐全、列类型与 CHECK 落到目标形状。
//!
//! 迁移的输入是一份手抄的 v1 DDL（就是 A3 之前 `schema.rs` 里的那一段），带四行历史
//! 数据：一个账号、一条 `paused_reason = 'risk'` 的 job、一条 `hw_submit` 的
//! pending_write、一条 control、一条 answer_cache。断言全部落在迁移之后。

use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, Ordering};

use rusqlite::Connection;
use xxt::store::schema::{self, SCHEMA_VERSION, TABLES};

/// v1 的全量建表语句，逐字照抄 A3 之前的 `schema.rs`。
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

/// v1 数据：`paused_reason = 'risk'` 与 `kind = 'hw_submit'` 是迁移必须改写的两个值。
const V1_ROWS: &str = r#"
INSERT INTO profiles (phone, name, uid, fid, cookie_blob_enc, created_at, last_login_at)
    VALUES ('13800000000', '张三', 'u-1', 'f-1', x'00', '2026-12-01 10:00:00', '2026-12-01 10:00:00');
INSERT INTO jobs (profile_id, course_id, course_name, knowledge_id, jobid, kind, state,
                  paused_reason, created_at, updated_at)
    VALUES (1, 'c-1', '课程一', 123456, 'job-1', 'video', 'paused', 'risk',
            '2026-12-01 10:00:00', '2026-12-01 11:00:00');
INSERT INTO pending_writes (profile_id, kind, payload_json, created_at)
    VALUES (1, 'hw_submit', '{"artifacts":[]}', '2026-12-01 10:00:00');
INSERT INTO control (command, created_at) VALUES ('pause', '2026-12-01 10:00:00');
INSERT INTO answer_cache (question_hash, answer_json, created_at, expires_at)
    VALUES ('q-1', '{}', '2026-12-01 10:00:00', '2026-12-02 10:00:00');
"#;

/// 每个测试一个独立根。
struct Scratch {
    path: PathBuf,
}

impl Scratch {
    fn new(tag: &str) -> Self {
        static COUNTER: AtomicU32 = AtomicU32::new(0);
        let nth = COUNTER.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!("xxt-a3-{tag}-{}-{nth}", std::process::id()));
        if let Err(err) = fs::create_dir_all(&path) {
            panic!("建测试根失败 {}：{err}", path.display());
        }
        Self { path }
    }

    fn db(&self) -> PathBuf {
        self.path.join("xxt.db")
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

/// 建一个 v1 库：v1 DDL + 五行历史数据 + `user_version = 1`。
fn v1_database(scratch: &Scratch) -> Connection {
    let conn = Connection::open(scratch.db()).expect("建库");
    conn.execute_batch(V1).expect("v1 建表");
    conn.execute_batch(V1_ROWS).expect("v1 数据");
    conn.pragma_update(None, "user_version", 1).expect("版本号");
    conn
}

fn user_version(conn: &Connection) -> i32 {
    conn.pragma_query_value(None, "user_version", |row| row.get(0))
        .expect("读 user_version")
}

fn table_names(conn: &Connection) -> Vec<String> {
    let mut stmt = conn
        .prepare("SELECT name FROM sqlite_master WHERE type = 'table' AND name NOT LIKE 'sqlite_%'")
        .expect("查表名");
    let mut names: Vec<String> = stmt
        .query_map([], |row| row.get(0))
        .expect("遍历表名")
        .map(|name| name.expect("表名"))
        .collect();
    names.sort();
    names
}

fn column_type(conn: &Connection, table: &str, column: &str) -> String {
    let mut stmt = conn
        .prepare(&format!("PRAGMA table_info({table})"))
        .expect("table_info");
    let rows = stmt
        .query_map([], |row| {
            Ok((row.get::<_, String>(1)?, row.get::<_, String>(2)?))
        })
        .expect("遍历列");
    for row in rows {
        let (name, kind) = row.expect("列行");
        if name == column {
            return kind;
        }
    }
    panic!("{table} 没有列 {column}");
}

/// 抠出 `column IN (...)` 里的取值，按书写顺序。
fn check_values(ddl: &str, column: &str) -> Vec<String> {
    // CHECK 里的换行与对齐空格只是书写格式，先压成单空格再找 `column IN (...)`。
    let squeezed = ddl.split_whitespace().collect::<Vec<_>>().join(" ");
    let needle = format!("{column} IN (");
    let start = squeezed
        .find(&needle)
        .unwrap_or_else(|| panic!("{column} 没有 CHECK 约束：{ddl}"));
    let rest = &squeezed[start + needle.len()..];
    let end = rest.find(')').expect("CHECK 的右括号");
    rest[..end]
        .split(',')
        .map(|value| value.trim().trim_matches('\'').to_owned())
        .filter(|value| !value.is_empty())
        .collect()
}

fn ddl(conn: &Connection, table: &str) -> String {
    conn.query_row(
        "SELECT sql FROM sqlite_master WHERE type = 'table' AND name = ?1",
        [table],
        |row| row.get(0),
    )
    .unwrap_or_else(|err| panic!("读 {table} 的建表语句失败：{err}"))
}

fn scalar<T: rusqlite::types::FromSql>(conn: &Connection, sql: &str) -> T {
    conn.query_row(sql, [], |row| row.get(0))
        .unwrap_or_else(|err| panic!("{sql} 失败：{err}"))
}

#[test]
fn v1_upgrades_to_v5_and_lands_on_the_target_shape() {
    let scratch = Scratch::new("v1-to-v5");
    let conn = v1_database(&scratch);
    assert_eq!(user_version(&conn), 1);

    schema::initialize(&conn).expect("迁移到 v5");

    assert_eq!(SCHEMA_VERSION, 5);
    assert_eq!(user_version(&conn), SCHEMA_VERSION);

    // 七张表齐全，`answer_cache` 已删。
    let mut expected: Vec<String> = TABLES.iter().map(|name| name.to_string()).collect();
    expected.sort();
    assert_eq!(table_names(&conn), expected, "目标表集合");
    assert!(!expected.iter().any(|name| name == "answer_cache"));
    assert_eq!(expected.len(), 7);

    // 时间列是 INTEGER（秒）。
    for column in ["created_at", "updated_at"] {
        assert_eq!(
            column_type(&conn, "jobs", column),
            "INTEGER",
            "jobs.{column}"
        );
    }
    for column in ["created_at", "resolved_at"] {
        assert_eq!(
            column_type(&conn, "pending_writes", column),
            "INTEGER",
            "pending_writes.{column}"
        );
    }
    for column in ["next_at", "backoff_until", "strikes", "last_hit"] {
        assert_eq!(
            column_type(&conn, "rate_state", column),
            "INTEGER",
            "rate_state.{column}"
        );
    }

    // CHECK 恰好三值（`jobs.paused_reason` 去掉了 risk，`pending_writes.kind` 换成终名）。
    assert_eq!(
        check_values(&ddl(&conn, "jobs"), "paused_reason"),
        ["captcha", "manual", "window"]
    );
    assert_eq!(
        check_values(&ddl(&conn, "pending_writes"), "kind"),
        ["homework_submit", "homework_temp_save", "study_quiz"]
    );
    assert_eq!(
        check_values(&ddl(&conn, "cache_negative"), "kind"),
        ["not_found", "gone"]
    );
    // CHECK 的值集与 architecture.md §13.1 逐项相等：DDL 不缩到某条 lane 的插入形状。
    assert_eq!(
        check_values(&ddl(&conn, "jobs"), "kind"),
        ["video", "audio", "document", "read", "quiz"]
    );
    assert_eq!(
        check_values(&ddl(&conn, "jobs"), "state"),
        [
            "queued",
            "running",
            "paused",
            "unconfirmed",
            "done",
            "failed",
            "dead",
            "skipped"
        ]
    );
    assert_eq!(
        check_values(&ddl(&conn, "control"), "command"),
        ["pause", "resume", "stop"]
    );

    // 历史行按新口径改写：risk → manual，hw_submit → homework_submit，时间转整秒。
    assert_eq!(
        scalar::<String>(
            &conn,
            "SELECT paused_reason FROM jobs WHERE jobid = 'job-1'"
        ),
        "manual"
    );
    assert_eq!(
        scalar::<i64>(
            &conn,
            "SELECT created_at = CAST(strftime('%s','2026-12-01 10:00:00') AS INTEGER)
               FROM jobs WHERE jobid = 'job-1'"
        ),
        1,
        "jobs.created_at 应等于同一时刻的整秒"
    );
    // id 不重发：重建表时按原值搬过来，下一行的 id 接着 max(id) 走。
    assert_eq!(
        scalar::<i64>(&conn, "SELECT id FROM jobs WHERE jobid = 'job-1'"),
        1,
        "重建表不许换 id"
    );
    conn.execute(
        "INSERT INTO jobs (profile_id, course_id, course_name, knowledge_id, jobid, kind, state,
                           checkpoint_secs, attempts, created_at, updated_at)
         VALUES (1, 'c-2', '课程二', 'k-2', 'job-2', 'read', 'queued', 0, 0, 0, 0)",
        [],
    )
    .expect("迁移后还能插新行");
    assert_eq!(
        scalar::<i64>(&conn, "SELECT id FROM jobs WHERE jobid = 'job-2'"),
        2,
        "新行的 id 应接着 max(id)，不从头发号"
    );
    assert_eq!(
        scalar::<String>(&conn, "SELECT kind FROM pending_writes WHERE id = 1"),
        "homework_submit"
    );
    assert_eq!(
        scalar::<String>(&conn, "SELECT intent FROM pending_writes WHERE id = 1"),
        ""
    );
    assert_eq!(
        scalar::<i64>(&conn, "SELECT COUNT(*) FROM control"),
        1,
        "control 的行不能丢"
    );
    assert_eq!(
        scalar::<i64>(&conn, "SELECT COUNT(*) FROM profiles"),
        1,
        "profiles 的行不能丢"
    );

    // `temp_store = MEMORY`：2 是 MEMORY。
    let temp_store: i64 = conn
        .pragma_query_value(None, "temp_store", |row| row.get(0))
        .expect("读 temp_store");
    assert_eq!(temp_store, 2, "排序临时表不许落到临时目录");
}

#[test]
fn opening_a_v5_database_again_changes_nothing() {
    let scratch = Scratch::new("idempotent");
    let conn = v1_database(&scratch);
    schema::initialize(&conn).expect("第一次迁移");

    let before = (
        table_names(&conn),
        scalar::<i64>(&conn, "SELECT COUNT(*) FROM jobs"),
        scalar::<i64>(&conn, "SELECT COUNT(*) FROM pending_writes"),
        ddl(&conn, "jobs"),
    );

    schema::initialize(&conn).expect("第二次初始化应当幂等");

    let after = (
        table_names(&conn),
        scalar::<i64>(&conn, "SELECT COUNT(*) FROM jobs"),
        scalar::<i64>(&conn, "SELECT COUNT(*) FROM pending_writes"),
        ddl(&conn, "jobs"),
    );
    assert_eq!(before, after, "再开一次不该改表、改行、改建表语句");
    assert_eq!(user_version(&conn), SCHEMA_VERSION);
}

#[test]
fn a_fresh_database_reaches_v5_in_one_open() {
    let scratch = Scratch::new("fresh");
    let conn = Connection::open(scratch.db()).expect("建库");

    schema::initialize(&conn).expect("新库直接到 v5");

    assert_eq!(user_version(&conn), SCHEMA_VERSION);
    assert_eq!(table_names(&conn).len(), 7);
    assert_eq!(column_type(&conn, "jobs", "created_at"), "INTEGER");
    assert!(
        table_names(&conn).iter().all(|name| name != "answer_cache"),
        "新库不该建 answer_cache"
    );
}

/// 插一行 jobs，返回 rusqlite 的结果：允许与拒绝两种断言共用这一个入口。
fn insert_job(
    conn: &Connection,
    jobid: &str,
    kind: &str,
    state: &str,
    paused_reason: Option<&str>,
) -> rusqlite::Result<usize> {
    conn.execute(
        "INSERT INTO jobs (profile_id, course_id, course_name, knowledge_id, jobid, kind, state,
                           paused_reason, checkpoint_secs, attempts, created_at, updated_at)
         VALUES (1, 'c-1', '课程一', 'k-1', ?1, ?2, ?3, ?4, 0, 0, 0, 0)",
        rusqlite::params![jobid, kind, state, paused_reason],
    )
}

/// 一个已迁到 v5 的空库，带一行账号（jobs/pending_writes 的外键）。
fn v5_database(scratch: &Scratch) -> Connection {
    let conn = Connection::open(scratch.db()).expect("建库");
    schema::initialize(&conn).expect("新库到 v5");
    conn.execute(
        "INSERT INTO profiles (id, phone, name, uid, fid, created_at)
         VALUES (1, '13800000000', '', '', '', 0)",
        [],
    )
    .expect("插账号");
    conn
}

/// P1-3 的正面：DDL 接受 architecture.md §13.1 允许的每一个值，不只看某条 lane 插入的那几个。
#[test]
fn every_design_value_passes_the_check_constraints() {
    let scratch = Scratch::new("check-accept");
    let conn = v5_database(&scratch);

    // jobs.kind 与 jobs.state 的全集就是引擎导出的两份值集。
    for kind in xxt::engine::JobKind::ALL {
        insert_job(
            &conn,
            &format!("kind-{}", kind.as_str()),
            kind.as_str(),
            "queued",
            None,
        )
        .unwrap_or_else(|err| panic!("jobs.kind = {} 被 CHECK 拒：{err}", kind.as_str()));
    }
    for state in xxt::engine::JobState::ALL {
        insert_job(
            &conn,
            &format!("state-{}", state.as_str()),
            "video",
            state.as_str(),
            None,
        )
        .unwrap_or_else(|err| panic!("jobs.state = {} 被 CHECK 拒：{err}", state.as_str()));
    }

    // 三个可落库的暂停原因（architecture.md:1290）。
    for reason in ["captcha", "manual", "window"] {
        insert_job(
            &conn,
            &format!("pause-{reason}"),
            "video",
            "paused",
            Some(reason),
        )
        .unwrap_or_else(|err| panic!("jobs.paused_reason = {reason} 被 CHECK 拒：{err}"));
    }

    for kind in ["homework_submit", "homework_temp_save", "study_quiz"] {
        conn.execute(
            "INSERT INTO pending_writes (profile_id, kind, intent, payload_json, created_at)
             VALUES (1, ?1, '', '{}', 0)",
            [kind],
        )
        .unwrap_or_else(|err| panic!("pending_writes.kind = {kind} 被 CHECK 拒：{err}"));
    }

    for kind in ["not_found", "gone"] {
        conn.execute(
            "INSERT INTO cache_negative (key, kind, until_at, note) VALUES (?1, ?2, 0, NULL)",
            rusqlite::params![format!("key-{kind}"), kind],
        )
        .unwrap_or_else(|err| panic!("cache_negative.kind = {kind} 被 CHECK 拒：{err}"));
    }

    for command in ["pause", "resume", "stop"] {
        conn.execute(
            "INSERT INTO control (command, created_at) VALUES (?1, 0)",
            [command],
        )
        .unwrap_or_else(|err| panic!("control.command = {command} 被 CHECK 拒：{err}"));
    }
}

/// P1-3 的反面：设计之外的值照样被拒，尤其是 `risk` 不许借道 jobs 落库（D47）。
#[test]
fn values_outside_the_design_are_rejected() {
    let scratch = Scratch::new("check-reject");
    let conn = v5_database(&scratch);

    let rejected = [
        ("risk 暂停原因", "video", "paused", Some("risk")),
        ("未知的 kind", "exam", "queued", None),
        ("未知的 state", "video", "blocked", None),
        (
            "pause 与原因不配对时原因仍须合法",
            "video",
            "queued",
            Some("manual"),
        ),
    ];
    for (case, kind, state, reason) in rejected {
        let result = insert_job(&conn, case, kind, state, reason);
        if case.starts_with("pause 与原因不配对") {
            // 这一行只验证「原因合法就放行」，与 state 无关：DDL 不约束两者的组合。
            result.unwrap_or_else(|err| panic!("{case} 应当被接受：{err}"));
        } else {
            assert!(
                result.is_err(),
                "{case}（{kind}/{state}/{reason:?}）不该被接受"
            );
        }
    }

    assert!(
        conn.execute(
            "INSERT INTO pending_writes (profile_id, kind, intent, payload_json, created_at)
             VALUES (1, 'hw_submit', '', '{}', 0)",
            [],
        )
        .is_err(),
        "迁移前的旧 kind 名不该还能插入"
    );
    assert!(
        conn.execute(
            "INSERT INTO cache_negative (key, kind, until_at, note) VALUES ('k', 'stale', 0, NULL)",
            [],
        )
        .is_err(),
        "cache_negative.kind 只有 not_found 与 gone"
    );
    assert!(
        conn.execute(
            "INSERT INTO control (command, created_at) VALUES ('kill', 0)",
            []
        )
        .is_err(),
        "control.command 只有 pause/resume/stop"
    );
}

#[test]
fn a_newer_database_is_refused_instead_of_migrated_down() {
    let scratch = Scratch::new("newer");
    let conn = Connection::open(scratch.db()).expect("建库");
    conn.pragma_update(None, "user_version", SCHEMA_VERSION + 1)
        .expect("版本号");

    let err = schema::initialize(&conn).expect_err("库版本更高时应当报错");
    assert!(
        err.to_string().contains("高于程序支持"),
        "错误要说清是版本问题，实际 {err}"
    );
}
