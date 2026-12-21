//! v2 存储集成测试：schema 契约、活跃唯一约束、并发认领、写幂等、事件游标与 outbox。
//!
//! 每个测试使用独立的临时数据库路径（`<temp>/xxt-kernel-store-test-*`），不碰真实 XXT_HOME；
//! 并发用例由每个线程各开一个 `Store` 连到同一文件，验证 WAL + `IMMEDIATE` 事务下的原子性。

use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Barrier};
use std::thread;

use rusqlite::Connection;
use xxt::kernel::store::{
    ApiScope, CaptchaPurpose, CaptchaState, NewApiKey, NewCaptcha, NewEvent, NewOutbox, NewProfile,
    NewRun, NewWriteIntent, OutboxOutcome, OutboxState, RunKind, RunState, Store, StoreError,
    WaitingReason, WriteIntentState, CAPTCHA_LEASE_SECS,
};

static NEXT: AtomicU32 = AtomicU32::new(0);

struct TestDb {
    dir: PathBuf,
    path: PathBuf,
}

impl TestDb {
    fn new(tag: &str) -> Self {
        let dir = std::env::temp_dir().join(format!(
            "xxt-kernel-store-test-{}-{}-{}",
            std::process::id(),
            tag,
            NEXT.fetch_add(1, Ordering::SeqCst)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("xxt.db");
        Self { dir, path }
    }

    fn path(&self) -> PathBuf {
        self.path.clone()
    }

    fn open(&self) -> Store {
        Store::open(&self.path).unwrap()
    }

    fn raw(&self) -> Connection {
        Connection::open(&self.path).unwrap()
    }
}

impl Drop for TestDb {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn new_profile(phone: &str) -> NewProfile {
    NewProfile {
        phone: phone.to_string(),
        name: "张三".to_string(),
        uid: "uid-1".to_string(),
        fid: "fid-1".to_string(),
        cookie_blob_enc: b"COOKIE-SECRET".to_vec(),
    }
}

fn make_profile(store: &mut Store, phone: &str) -> i64 {
    store.create_profile(new_profile(phone), 1_000).unwrap().id
}

fn new_run(id: &str, profile_id: i64, digest: &str) -> NewRun {
    NewRun {
        id: id.to_string(),
        profile_id,
        kind: RunKind::Study,
        input_digest: digest.to_string(),
        checkpoint: "{}".to_string(),
    }
}

fn new_captcha(id: &str, expires_at: i64) -> NewCaptcha {
    NewCaptcha {
        id: id.to_string(),
        profile_id: Some(7),
        run_id: Some("run-1".to_string()),
        purpose: CaptchaPurpose::Platform,
        kind: "image".to_string(),
        scope: "login".to_string(),
        payload: r#"{"prompt":"选择图片"}"#.to_string(),
        context_enc: Some(b"CTX-SECRET".to_vec()),
        expires_at,
    }
}

fn sha256_hex(input: &str) -> String {
    use sha2::{Digest as _, Sha256};
    use std::fmt::Write as _;

    let digest = Sha256::digest(input.as_bytes());
    let mut hex = String::with_capacity(64);
    for byte in digest {
        let _ = write!(hex, "{byte:02x}");
    }
    hex
}

#[test]
fn schema_tables_indexes_checks_and_idempotent_open() {
    let db = TestDb::new("schema");
    let mut store = db.open();
    let profile = store
        .create_profile(new_profile("13800000001"), 100)
        .unwrap();

    {
        let raw = db.raw();
        let version: i32 = raw
            .pragma_query_value(None, "user_version", |row| row.get(0))
            .unwrap();
        assert_eq!(version, 2);
        let journal: String = raw
            .pragma_query_value(None, "journal_mode", |row| row.get(0))
            .unwrap();
        assert_eq!(journal, "wal");

        let mut tables: Vec<String> = raw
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
        assert_eq!(
            tables,
            vec![
                "api_keys",
                "captchas",
                "checkin_locations",
                "events",
                "gates",
                "outbox",
                "profiles",
                "runs",
                "write_intents",
            ],
            "当前 schema 严格 9 张表，不含旧库表"
        );

        let mut indexes: Vec<String> = raw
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
        assert_eq!(
            indexes,
            vec![
                "captchas_profile_state",
                "captchas_state",
                "events_profile_seq",
                "events_run_seq",
                "outbox_due",
                "runs_active",
                "runs_due",
                "runs_profile_state",
            ]
        );

        let runs_active_sql: String = raw
            .query_row(
                "SELECT sql FROM sqlite_master WHERE type = 'index' AND name = 'runs_active'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert!(runs_active_sql.contains("UNIQUE INDEX"));
        assert!(runs_active_sql.contains("WHERE state IN ('running','waiting')"));

        // CHECK 约束在库里兜底：非法取值插不进去。
        for (sql, params) in [
            (
                "INSERT INTO runs(id, profile_id, kind, state, checkpoint, input_digest, created_at, updated_at)
                 VALUES ('bad', ?1, 'bogus', 'running', '', 'd', 0, 0)",
                vec![profile.id.to_string()],
            ),
            (
                "INSERT INTO runs(id, profile_id, kind, state, checkpoint, input_digest, created_at, updated_at)
                 VALUES ('bad', ?1, 'study', 'bogus', '', 'd', 0, 0)",
                vec![profile.id.to_string()],
            ),
            (
                "INSERT INTO captchas(id, profile_id, run_id, purpose, kind, scope, state, payload, solver, expires_at, created_at)
                 VALUES ('bad', NULL, NULL, 'platform', 'image', 's', 'bogus', '{}', '', 1, 1)",
                vec![],
            ),
            (
                "INSERT INTO captchas(id, profile_id, run_id, purpose, kind, scope, state, payload, solver, expires_at, created_at)
                 VALUES ('bad', NULL, NULL, 'bogus', 'image', 's', 'pending', '{}', '', 1, 1)",
                vec![],
            ),
            (
                "INSERT INTO write_intents(profile_id, business_key, run_id, step_key, request_digest, state, created_at)
                 VALUES (1, 'k', 'r', 's', 'd', 'bogus', 1)",
                vec![],
            ),
            (
                "INSERT INTO outbox(profile_id, event_seq, channel, state, next_at, created_at)
                 VALUES (1, 1, 'c', 'bogus', 1, 1)",
                vec![],
            ),
        ] {
            let bound: Vec<&dyn rusqlite::ToSql> = params
                .iter()
                .map(|value| value as &dyn rusqlite::ToSql)
                .collect();
            assert!(
                raw.execute(sql, bound.as_slice()).is_err(),
                "应被 CHECK 拒绝：{sql}"
            );
        }
    }

    // 重复打开幂等：版本不变、数据还在。
    drop(store);
    let reopened = Store::open(&db.path).unwrap();
    assert_eq!(
        reopened.profile(profile.id).unwrap().unwrap().phone,
        "13800000001"
    );
    let raw = db.raw();
    let version: i32 = raw
        .pragma_query_value(None, "user_version", |row| row.get(0))
        .unwrap();
    assert_eq!(version, 2);
    raw.pragma_update(None, "user_version", 3).unwrap();
    drop(raw);
    drop(reopened);
    let err = match Store::open(&db.path) {
        Ok(_) => panic!("版本过高时打开应失败"),
        Err(err) => err,
    };
    assert!(matches!(
        err,
        StoreError::SchemaTooNew {
            found: 3,
            supported: 2
        }
    ));
}

#[test]
fn schema_v1_database_migrates_to_v2_without_losing_profiles() {
    let db = TestDb::new("migrate-v1");
    {
        let raw = Connection::open(db.path()).unwrap();
        raw.execute_batch(
            "CREATE TABLE profiles(
                id INTEGER PRIMARY KEY, phone TEXT NOT NULL UNIQUE, name TEXT NOT NULL DEFAULT '',
                uid TEXT NOT NULL, fid TEXT NOT NULL, cookie_blob_enc BLOB NOT NULL,
                created_at INTEGER NOT NULL, last_login_at INTEGER);
             INSERT INTO profiles(phone, name, uid, fid, cookie_blob_enc, created_at)
             VALUES ('13800000011', '旧用户', 'uid-old', 'fid-old', x'AA', 123);
             PRAGMA user_version = 1;",
        )
        .unwrap();
    }
    let mut store = Store::open(&db.path).unwrap();
    let raw = db.raw();
    let version: i32 = raw
        .pragma_query_value(None, "user_version", |row| row.get(0))
        .unwrap();
    assert_eq!(version, 2);
    let profile = store.profile_by_phone("13800000011").unwrap().unwrap();
    assert_eq!(profile.name, "旧用户");
    assert_eq!(profile.uid, "uid-old");
    assert_eq!(profile.fid, "fid-old");
    assert_eq!(profile.cookie_blob_enc, vec![0xAA]);
    assert!(store.checkin_location(profile.id).unwrap().is_none());
    let stored = store
        .upsert_checkin_location(profile.id, 31.25, 121.5, "合成地址", 456)
        .unwrap();
    assert_eq!(stored.latitude, 31.25);
    assert_eq!(stored.updated_at, 456);
}

#[test]
fn checkin_location_is_per_profile_and_cascades_on_profile_delete() {
    let db = TestDb::new("checkin-location");
    let mut store = db.open();
    let first = make_profile(&mut store, "13800000021");
    let second = make_profile(&mut store, "13800000022");
    assert!(store.checkin_location(first).unwrap().is_none());
    assert!(store.checkin_location(second).unwrap().is_none());

    let saved = store
        .upsert_checkin_location(first, 31.1234567, 121.7654321, "合成地址甲", 1_000)
        .unwrap();
    assert_eq!(saved.profile_id, first);
    assert_eq!(saved.address, "合成地址甲");
    assert_eq!(store.checkin_location(first).unwrap().unwrap(), saved);
    assert!(store.checkin_location(second).unwrap().is_none());
    let debug = format!("{saved:?}");
    assert!(!debug.contains("31.1234567"));
    assert!(!debug.contains("121.7654321"));
    assert!(!debug.contains("合成地址甲"));

    let updated = store
        .upsert_checkin_location(first, -12.5, 130.25, "合成地址乙", 2_000)
        .unwrap();
    assert_eq!(updated.latitude, -12.5);
    assert_eq!(updated.longitude, 130.25);
    assert_eq!(updated.address, "合成地址乙");
    assert_eq!(updated.updated_at, 2_000);
    assert!(store.checkin_location(second).unwrap().is_none());

    let other = store
        .upsert_checkin_location(second, 1.0, 2.0, "合成地址丙", 3_000)
        .unwrap();
    assert_eq!(other.profile_id, second);
    assert_eq!(store.checkin_location(first).unwrap().unwrap(), updated);

    let raw = db.raw();
    raw.pragma_update(None, "foreign_keys", "ON").unwrap();
    raw.execute("DELETE FROM profiles WHERE id = ?1", [first])
        .unwrap();
    assert!(store.checkin_location(first).unwrap().is_none());
    assert_eq!(store.checkin_location(second).unwrap().unwrap(), other);
}

#[test]
fn profile_create_read_update_and_debug_redaction() {
    let db = TestDb::new("profile");
    let mut store = db.open();
    let new = new_profile("13800000002");
    let new_debug = format!("{new:?}");
    assert!(!new_debug.contains("COOKIE-SECRET"));
    assert!(!new_debug.contains("13800000002"));

    let created = store.create_profile(new, 1_000).unwrap();
    assert_eq!(created.phone, "13800000002");
    assert_eq!(created.name, "张三");
    assert_eq!(created.uid, "uid-1");
    assert_eq!(created.fid, "fid-1");
    assert_eq!(created.cookie_blob_enc, b"COOKIE-SECRET");
    assert_eq!(created.created_at, 1_000);
    assert_eq!(created.last_login_at, None);

    let debug = format!("{created:?}");
    assert!(!debug.contains("COOKIE-SECRET"));
    assert!(!debug.contains("13800000002"));
    assert!(debug.contains("<redacted>"));

    assert!(matches!(
        store.create_profile(new_profile("13800000002"), 2_000),
        Err(StoreError::Conflict {
            entity: "profiles",
            ..
        })
    ));
    assert_eq!(store.profile(created.id).unwrap(), Some(created.clone()));
    assert_eq!(
        store.profile_by_phone("13800000002").unwrap(),
        Some(created.clone())
    );
    assert!(store.profile(999).unwrap().is_none());
    assert!(store.profile_by_phone("13900000000").unwrap().is_none());

    let updated = store
        .update_profile_login(created.id, "uid-new", "fid-new", b"NEW-COOKIE", None, 2_000)
        .unwrap();
    assert_eq!(updated.uid, "uid-new");
    assert_eq!(updated.fid, "fid-new");
    assert_eq!(updated.cookie_blob_enc, b"NEW-COOKIE");
    assert_eq!(updated.name, "张三", "name 为 None 时保留原值");
    assert_eq!(updated.created_at, 1_000);
    assert_eq!(updated.last_login_at, Some(2_000));

    let renamed = store
        .update_profile_login(
            created.id,
            "uid-new",
            "fid-new",
            b"NEW-COOKIE",
            Some("李四"),
            3_000,
        )
        .unwrap();
    assert_eq!(renamed.name, "李四");
    assert_eq!(renamed.last_login_at, Some(3_000));

    assert!(matches!(
        store.update_profile_login(999, "u", "f", b"", None, 4_000),
        Err(StoreError::NotFound {
            entity: "profiles",
            ..
        })
    ));
}

#[test]
fn runs_active_unique_fk_and_listing() {
    let db = TestDb::new("runs");
    let mut store = db.open();
    let p1 = make_profile(&mut store, "13800000003");
    let p2 = make_profile(&mut store, "13800000004");

    let run = store
        .create_run(new_run("run-1", p1, "digest-1"), 100)
        .unwrap();
    assert_eq!(run.profile_id, p1);
    assert_eq!(run.kind, RunKind::Study);
    assert_eq!(run.state, RunState::Running);
    assert_eq!(run.waiting_reason, None);
    assert_eq!(run.attempts, 0);
    assert_eq!(run.created_at, 100);
    assert_eq!(run.updated_at, 100);

    // 同一 (profile, kind, input_digest) 的活跃 run 只能有一个。
    assert!(matches!(
        store.create_run(new_run("run-dup", p1, "digest-1"), 101),
        Err(StoreError::Conflict { entity: "runs", .. })
    ));
    // 不同 profile 或不同 kind 同摘要互不冲突。
    store
        .create_run(new_run("run-p2", p2, "digest-1"), 101)
        .unwrap();
    store
        .create_run(
            NewRun {
                id: "run-submit".to_string(),
                profile_id: p1,
                kind: RunKind::Submit,
                input_digest: "digest-1".to_string(),
                checkpoint: "{}".to_string(),
            },
            101,
        )
        .unwrap();
    // 外键：不存在的 profile 插不进去。
    assert!(store
        .create_run(new_run("run-fk", 999, "digest-x"), 101)
        .is_err());

    // waiting 也占活跃位。
    let waiting = store
        .update_run_state(
            "run-1",
            RunState::Waiting,
            Some(WaitingReason::Captcha),
            Some(500),
            200,
        )
        .unwrap();
    assert_eq!(waiting.state, RunState::Waiting);
    assert_eq!(waiting.waiting_reason, Some(WaitingReason::Captcha));
    assert_eq!(waiting.not_before, Some(500));
    assert_eq!(waiting.updated_at, 200);
    assert!(matches!(
        store.create_run(new_run("run-dup-waiting", p1, "digest-1"), 201),
        Err(StoreError::Conflict { entity: "runs", .. })
    ));

    // 终态释放活跃位，同摘要可以重新建 run。
    let done = store
        .update_run_state("run-1", RunState::Done, None, None, 300)
        .unwrap();
    assert_eq!(done.state, RunState::Done);
    assert_eq!(done.waiting_reason, None);
    assert_eq!(done.not_before, None);
    let again = store
        .create_run(new_run("run-2", p1, "digest-1"), 301)
        .unwrap();
    assert_eq!(again.state, RunState::Running);

    let all_p1 = store.list_runs(p1, None).unwrap();
    assert_eq!(
        all_p1.iter().map(|r| r.id.as_str()).collect::<Vec<_>>(),
        vec!["run-1", "run-submit", "run-2"]
    );
    assert_eq!(
        store
            .list_runs(p1, Some(RunState::Running))
            .unwrap()
            .iter()
            .map(|r| r.id.as_str())
            .collect::<Vec<_>>(),
        vec!["run-submit", "run-2"]
    );
    assert_eq!(
        store
            .list_runs(p1, Some(RunState::Done))
            .unwrap()
            .iter()
            .map(|r| r.id.as_str())
            .collect::<Vec<_>>(),
        vec!["run-1"]
    );
    assert_eq!(store.list_runs(p2, None).unwrap().len(), 1);
    assert!(store
        .list_runs(p2, Some(RunState::Waiting))
        .unwrap()
        .is_empty());

    assert!(matches!(
        store.update_run_state("run-2", RunState::Waiting, None, None, 302),
        Err(StoreError::InvalidInput(_))
    ));
    assert!(matches!(
        store.update_run_state(
            "run-2",
            RunState::Done,
            Some(WaitingReason::Auth),
            None,
            302
        ),
        Err(StoreError::InvalidInput(_))
    ));
    assert!(matches!(
        store.update_run_state("missing", RunState::Done, None, None, 302),
        Err(StoreError::NotFound { entity: "runs", .. })
    ));
    assert!(store.run("missing").unwrap().is_none());
}

#[test]
fn captcha_claim_complete_release_and_expiry() {
    let db = TestDb::new("captcha");
    let mut store = db.open();
    let now = 10_000;

    let created = store
        .create_captcha(new_captcha("cap-1", now + 300), now)
        .unwrap();
    assert_eq!(created.state, CaptchaState::Pending);
    assert_eq!(created.solver, "");
    assert_eq!(created.attempts, 0);
    assert_eq!(created.lease_until, None);
    assert_eq!(created.created_at, now);
    assert_eq!(created.consumed_at, None);
    assert_eq!(created.failed_at, None);
    let debug = format!("{created:?}");
    assert!(!debug.contains("CTX-SECRET"), "context_enc 不出现在 Debug");

    let mut bad = new_captcha("cap-bad", now + 300);
    bad.payload = "not-json".to_string();
    assert!(matches!(
        store.create_captcha(bad, now),
        Err(StoreError::InvalidInput(_))
    ));

    let claimed = store
        .claim_captcha("cap-1", "agent", now, CAPTCHA_LEASE_SECS)
        .unwrap();
    assert_eq!(claimed.state, CaptchaState::Solving);
    assert_eq!(claimed.solver, "agent");
    assert_eq!(claimed.lease_until, Some(now + 30));
    assert!(matches!(
        store.claim_captcha("cap-1", "other", now + 1, 30),
        Err(StoreError::CaptchaUnavailable { .. })
    ));
    assert!(matches!(
        store.complete_captcha("cap-1", "other", now + 2),
        Err(StoreError::CaptchaUnavailable { .. })
    ));
    assert!(
        matches!(
            store.complete_captcha("cap-1", "agent", now + 31),
            Err(StoreError::CaptchaUnavailable { .. })
        ),
        "租约过期后不能完成"
    );

    // 租约到期后可被别的 solver 重新认领。
    let reclaimed = store.claim_captcha("cap-1", "human", now + 31, 30).unwrap();
    assert_eq!(reclaimed.solver, "human");
    assert_eq!(reclaimed.lease_until, Some(now + 61));
    assert_eq!(reclaimed.attempts, 0);
    assert!(
        matches!(
            store.complete_captcha("cap-1", "agent", now + 32),
            Err(StoreError::CaptchaUnavailable { .. })
        ),
        "旧 solver 不能完成"
    );
    let consumed = store.complete_captcha("cap-1", "human", now + 32).unwrap();
    assert_eq!(consumed.state, CaptchaState::Consumed);
    assert_eq!(consumed.consumed_at, Some(now + 32));
    assert_eq!(consumed.lease_until, None);
    assert_eq!(consumed.context_enc, None, "consumed 后清空 context_enc");
    assert!(matches!(
        store.claim_captcha("cap-1", "agent", now + 33, 30),
        Err(StoreError::CaptchaUnavailable { .. })
    ));

    // 释放：attempts++ 回 pending；达到上限 failed 并清空 context_enc。
    store
        .create_captcha(new_captcha("cap-2", now + 300), now)
        .unwrap();
    store
        .claim_captcha("cap-2", "command:local", now, 30)
        .unwrap();
    let released = store
        .release_captcha("cap-2", "command:local", now + 1, 2)
        .unwrap();
    assert_eq!(released.state, CaptchaState::Pending);
    assert_eq!(released.attempts, 1);
    assert_eq!(released.solver, "");
    assert_eq!(released.lease_until, None);
    assert!(
        released.context_enc.is_some(),
        "回到 pending 的 challenge 仍可续跑"
    );
    store
        .claim_captcha("cap-2", "http:vision", now + 2, 30)
        .unwrap();
    let failed = store
        .release_captcha("cap-2", "http:vision", now + 3, 2)
        .unwrap();
    assert_eq!(failed.state, CaptchaState::Failed);
    assert_eq!(failed.attempts, 2);
    assert_eq!(failed.failed_at, Some(now + 3));
    assert_eq!(failed.lease_until, None);
    assert_eq!(failed.context_enc, None, "failed 后清空 context_enc");
    assert!(matches!(
        store.claim_captcha("cap-2", "agent", now + 4, 30),
        Err(StoreError::CaptchaUnavailable { .. })
    ));

    // 已过期的 challenge 在认领时落库为 expired 并清空 context_enc。
    store
        .create_captcha(new_captcha("cap-3", now + 10), now)
        .unwrap();
    let err = store
        .claim_captcha("cap-3", "agent", now + 11, 30)
        .unwrap_err();
    assert!(matches!(
        &err,
        StoreError::CaptchaUnavailable { state, .. } if state == "expired"
    ));
    let expired = store.captcha("cap-3").unwrap().unwrap();
    assert_eq!(expired.state, CaptchaState::Expired);
    assert_eq!(expired.context_enc, None);
    assert_eq!(expired.lease_until, None);
    assert!(matches!(
        store.claim_captcha("cap-3", "agent", now + 12, 30),
        Err(StoreError::CaptchaUnavailable { .. })
    ));

    // fail_captcha 与参数校验。
    store
        .create_captcha(new_captcha("cap-4", now + 300), now)
        .unwrap();
    store.claim_captcha("cap-4", "agent", now, 30).unwrap();
    let terminal_failed = store.fail_captcha("cap-4", "agent", now + 1).unwrap();
    assert_eq!(terminal_failed.state, CaptchaState::Failed);
    assert_eq!(terminal_failed.failed_at, Some(now + 1));
    assert_eq!(terminal_failed.context_enc, None);

    // 租约未到期但 challenge 已过期：完成被拒绝并落库为 expired，释放同样拒绝。
    store
        .create_captcha(new_captcha("cap-5", now + 10), now)
        .unwrap();
    store.claim_captcha("cap-5", "agent", now, 30).unwrap();
    let err = store
        .complete_captcha("cap-5", "agent", now + 11)
        .unwrap_err();
    assert!(matches!(
        &err,
        StoreError::CaptchaUnavailable { state, .. } if state == "expired"
    ));
    let expired_under_lease = store.captcha("cap-5").unwrap().unwrap();
    assert_eq!(expired_under_lease.state, CaptchaState::Expired);
    assert_eq!(expired_under_lease.context_enc, None);
    assert_eq!(expired_under_lease.lease_until, None);
    assert_eq!(expired_under_lease.consumed_at, None);
    assert!(matches!(
        store.complete_captcha("cap-5", "agent", now + 12),
        Err(StoreError::CaptchaUnavailable { .. })
    ));
    store
        .create_captcha(new_captcha("cap-6", now + 10), now)
        .unwrap();
    store.claim_captcha("cap-6", "agent", now, 30).unwrap();
    let err = store
        .release_captcha("cap-6", "agent", now + 11, 4)
        .unwrap_err();
    assert!(matches!(
        &err,
        StoreError::CaptchaUnavailable { state, .. } if state == "expired"
    ));
    let released_expired = store.captcha("cap-6").unwrap().unwrap();
    assert_eq!(released_expired.state, CaptchaState::Expired);
    assert_eq!(released_expired.attempts, 0);
    assert_eq!(released_expired.context_enc, None);
    assert!(matches!(
        store.claim_captcha("cap-4", "", now, 30),
        Err(StoreError::InvalidInput(_))
    ));
    assert!(matches!(
        store.claim_captcha("cap-4", "agent", now, 0),
        Err(StoreError::InvalidInput(_))
    ));
    assert!(matches!(
        store.claim_captcha("missing", "agent", now, 30),
        Err(StoreError::NotFound {
            entity: "captchas",
            ..
        })
    ));
}

#[test]
fn captcha_claim_is_atomic_under_concurrency() {
    let db = TestDb::new("captcha-race");
    let mut store = db.open();
    let now = 50_000;
    store
        .create_captcha(new_captcha("cap-race", now + 600), now)
        .unwrap();

    let path = db.path();
    let barrier = Arc::new(Barrier::new(8));
    let handles: Vec<_> = (0..8)
        .map(|index| {
            let path = path.clone();
            let barrier = Arc::clone(&barrier);
            thread::spawn(move || {
                let mut store = Store::open(&path).unwrap();
                barrier.wait();
                let solver = format!("solver-{index}");
                let outcome = store.claim_captcha("cap-race", &solver, now, 30);
                (solver, outcome)
            })
        })
        .collect();

    let mut winners = Vec::new();
    for handle in handles {
        let (solver, outcome) = handle.join().unwrap();
        match outcome {
            Ok(captcha) => {
                assert_eq!(captcha.state, CaptchaState::Solving);
                assert_eq!(captcha.solver, solver);
                winners.push(solver);
            }
            Err(StoreError::CaptchaUnavailable { .. }) => {}
            Err(other) => panic!("意外的认领错误：{other}"),
        }
    }
    assert_eq!(winners.len(), 1, "并发认领只能有一个成功");

    let final_row = store.captcha("cap-race").unwrap().unwrap();
    assert_eq!(final_row.state, CaptchaState::Solving);
    assert_eq!(final_row.solver, winners[0]);
    assert_eq!(final_row.lease_until, Some(now + 30));
}

#[test]
fn write_intent_same_business_key_is_written_once() {
    let db = TestDb::new("intent");
    let mut store = db.open();
    let new = NewWriteIntent {
        profile_id: 7,
        business_key: "homework:123:submit".to_string(),
        run_id: "run-1".to_string(),
        step_key: "submit-1".to_string(),
        request_digest: "digest-a".to_string(),
    };
    let first = store.record_write_intent(new.clone(), 1_000).unwrap();
    assert!(first.created);
    assert_eq!(first.intent.state, WriteIntentState::Intent);
    assert_eq!(first.intent.created_at, 1_000);
    assert_eq!(first.intent.confirmed_at, None);

    let replay = store.record_write_intent(new.clone(), 2_000).unwrap();
    assert!(!replay.created, "同业务键同摘要不再写");
    assert_eq!(replay.intent, first.intent, "回放返回原行");

    let mut different = new.clone();
    different.request_digest = "digest-b".to_string();
    assert!(matches!(
        store.record_write_intent(different, 3_000),
        Err(StoreError::Conflict {
            entity: "write_intents",
            ..
        })
    ));

    // 同 business_key 不同 profile 是独立的一行。
    let mut other_profile = new.clone();
    other_profile.profile_id = 8;
    assert!(
        store
            .record_write_intent(other_profile, 3_000)
            .unwrap()
            .created
    );

    {
        let raw = db.raw();
        let count: i64 = raw
            .query_row(
                "SELECT COUNT(*) FROM write_intents WHERE profile_id = 7 AND business_key = ?1",
                ["homework:123:submit"],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(count, 1, "每个 (profile_id, business_key) 只有一行");
    }

    let confirmed = store
        .resolve_write_intent(
            7,
            "homework:123:submit",
            WriteIntentState::Confirmed,
            Some("blob:abc"),
            4_000,
        )
        .unwrap();
    assert_eq!(confirmed.state, WriteIntentState::Confirmed);
    assert_eq!(confirmed.response_ref.as_deref(), Some("blob:abc"));
    assert_eq!(confirmed.confirmed_at, Some(4_000));

    let replay = store
        .resolve_write_intent(
            7,
            "homework:123:submit",
            WriteIntentState::Confirmed,
            Some("blob:abc"),
            5_000,
        )
        .unwrap();
    assert_eq!(replay, confirmed, "同终态重复提交幂等");

    assert!(matches!(
        store.resolve_write_intent(
            7,
            "homework:123:submit",
            WriteIntentState::Failed,
            Some("x"),
            6_000
        ),
        Err(StoreError::Conflict { .. })
    ));
    assert!(matches!(
        store.resolve_write_intent(
            7,
            "homework:123:submit",
            WriteIntentState::Intent,
            None,
            6_000
        ),
        Err(StoreError::InvalidInput(_))
    ));
    assert!(matches!(
        store.resolve_write_intent(7, "missing", WriteIntentState::Failed, None, 6_000),
        Err(StoreError::NotFound {
            entity: "write_intents",
            ..
        })
    ));

    let unknown = store
        .resolve_write_intent(
            8,
            "homework:123:submit",
            WriteIntentState::Unknown,
            None,
            7_000,
        )
        .unwrap();
    assert_eq!(unknown.state, WriteIntentState::Unknown);
    assert_eq!(unknown.confirmed_at, None);

    assert_eq!(
        store
            .write_intent(7, "homework:123:submit")
            .unwrap()
            .unwrap()
            .state,
        WriteIntentState::Confirmed
    );
    assert!(store
        .write_intent(9, "homework:123:submit")
        .unwrap()
        .is_none());
}

#[test]
fn write_intent_concurrent_same_key_creates_one_row() {
    let db = TestDb::new("intent-race");
    let mut store = db.open();
    store.create_profile(new_profile("13800000005"), 1).unwrap();

    let path = db.path();
    let barrier = Arc::new(Barrier::new(8));
    let handles: Vec<_> = (0..8)
        .map(|index| {
            let path = path.clone();
            let barrier = Arc::clone(&barrier);
            thread::spawn(move || {
                let mut store = Store::open(&path).unwrap();
                barrier.wait();
                store
                    .record_write_intent(
                        NewWriteIntent {
                            profile_id: 1,
                            business_key: "k-race".to_string(),
                            run_id: "run-1".to_string(),
                            step_key: format!("step-{index}"),
                            request_digest: "same-digest".to_string(),
                        },
                        1_000 + index as i64,
                    )
                    .unwrap()
            })
        })
        .collect();

    let mut created_count = 0;
    let mut seen_created_at = Vec::new();
    for handle in handles {
        let outcome = handle.join().unwrap();
        assert_eq!(outcome.intent.request_digest, "same-digest");
        if outcome.created {
            created_count += 1;
        }
        seen_created_at.push(outcome.intent.created_at);
    }
    assert_eq!(created_count, 1, "同一 business_key 只创建一次");
    assert!(
        seen_created_at.iter().all(|at| *at == seen_created_at[0]),
        "所有回放看到同一行"
    );

    let raw = db.raw();
    let count: i64 = raw
        .query_row(
            "SELECT COUNT(*) FROM write_intents WHERE profile_id = 1 AND business_key = 'k-race'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(count, 1);
}

#[test]
fn events_cursor_replay_filter_and_wait_query() {
    let db = TestDb::new("events");
    let mut store = db.open();
    let e1 = store
        .append_event(
            NewEvent {
                profile_id: 1,
                run_id: Some("run-1".to_string()),
                event_type: "run.state".to_string(),
                payload: r#"{"state":"running"}"#.to_string(),
            },
            100,
        )
        .unwrap();
    let e2 = store
        .append_event(
            NewEvent {
                profile_id: 1,
                run_id: None,
                event_type: "notice".to_string(),
                payload: r#"{"text":"hi"}"#.to_string(),
            },
            101,
        )
        .unwrap();
    let e3 = store
        .append_event(
            NewEvent {
                profile_id: 2,
                run_id: Some("run-1".to_string()),
                event_type: "run.state".to_string(),
                payload: "{}".to_string(),
            },
            102,
        )
        .unwrap();
    let e4 = store
        .append_event(
            NewEvent {
                profile_id: 1,
                run_id: Some("run-1".to_string()),
                event_type: "run.state".to_string(),
                payload: r#"{"state":"done"}"#.to_string(),
            },
            103,
        )
        .unwrap();
    assert!(
        e1.seq < e2.seq && e2.seq < e3.seq && e3.seq < e4.seq,
        "seq 全局递增"
    );

    let all = store.events_after(1, 0, None, 10).unwrap();
    assert_eq!(
        all.iter().map(|e| e.seq).collect::<Vec<_>>(),
        vec![e1.seq, e2.seq, e4.seq]
    );
    assert_eq!(all[0], e1);

    let after = store.events_after(1, e2.seq, None, 10).unwrap();
    assert_eq!(
        after.iter().map(|e| e.seq).collect::<Vec<_>>(),
        vec![e4.seq]
    );
    let limited = store.events_after(1, 0, None, 1).unwrap();
    assert_eq!(limited.len(), 1);
    assert_eq!(limited[0].seq, e1.seq);
    let run_only = store.events_after(1, 0, Some("run-1"), 10).unwrap();
    assert_eq!(
        run_only.iter().map(|e| e.seq).collect::<Vec<_>>(),
        vec![e1.seq, e4.seq]
    );
    assert_eq!(
        store.events_after(2, 0, None, 10).unwrap(),
        vec![e3.clone()]
    );

    assert_eq!(store.latest_event_seq(1).unwrap(), e4.seq);
    assert_eq!(store.latest_event_seq(2).unwrap(), e3.seq);
    assert_eq!(store.latest_event_seq(3).unwrap(), 0);

    assert!(matches!(
        store.events_after(1, 0, None, 0),
        Err(StoreError::InvalidInput(_))
    ));
    let mut bad = NewEvent {
        profile_id: 1,
        run_id: None,
        event_type: "x".to_string(),
        payload: "not-json".to_string(),
    };
    assert!(matches!(
        store.append_event(bad.clone(), 104),
        Err(StoreError::InvalidInput(_))
    ));
    bad.payload = "{}".to_string();
    bad.event_type = String::new();
    assert!(matches!(
        store.append_event(bad, 105),
        Err(StoreError::InvalidInput(_))
    ));

    // 等待查询：另一个连接追加后，本连接用 latest_event_seq + events_after 取到新事件。
    let path = db.path();
    let writer = thread::spawn(move || {
        let mut writer = Store::open(&path).unwrap();
        thread::sleep(std::time::Duration::from_millis(50));
        writer
            .append_event(
                NewEvent {
                    profile_id: 1,
                    run_id: None,
                    event_type: "notice".to_string(),
                    payload: r#"{"n":1}"#.to_string(),
                },
                200,
            )
            .unwrap()
    });
    let cursor = e4.seq;
    let waited = loop {
        if store.latest_event_seq(1).unwrap() > cursor {
            let page = store.events_after(1, cursor, None, 10).unwrap();
            if !page.is_empty() {
                break page;
            }
        }
        thread::sleep(std::time::Duration::from_millis(5));
    };
    let appended = writer.join().unwrap();
    assert_eq!(waited, vec![appended.clone()]);
    assert!(store
        .events_after(1, appended.seq, None, 10)
        .unwrap()
        .is_empty());
}

#[test]
fn outbox_enqueue_claim_lease_retry_deliver_and_dead() {
    let db = TestDb::new("outbox");
    let mut store = db.open();
    let now = 1_000;
    let event = store
        .append_event(
            NewEvent {
                profile_id: 1,
                run_id: None,
                event_type: "challenge.pending".to_string(),
                payload: "{}".to_string(),
            },
            now,
        )
        .unwrap();

    let webhook = store
        .enqueue_outbox(
            NewOutbox {
                profile_id: 1,
                event_seq: event.seq,
                channel: "webhook".to_string(),
                next_at: now,
            },
            now,
        )
        .unwrap();
    let log = store
        .enqueue_outbox(
            NewOutbox {
                profile_id: 1,
                event_seq: event.seq,
                channel: "log".to_string(),
                next_at: now,
            },
            now,
        )
        .unwrap();
    store
        .enqueue_outbox(
            NewOutbox {
                profile_id: 1,
                event_seq: event.seq,
                channel: "future".to_string(),
                next_at: now + 100,
            },
            now,
        )
        .unwrap();
    assert_eq!(webhook.state, OutboxState::Pending);
    assert_eq!(webhook.attempts, 0);
    assert_eq!(webhook.lease_until, None);
    assert!(matches!(
        store.enqueue_outbox(
            NewOutbox {
                profile_id: 1,
                event_seq: event.seq,
                channel: "webhook".to_string(),
                next_at: now,
            },
            now
        ),
        Err(StoreError::Conflict {
            entity: "outbox",
            ..
        })
    ));
    assert_eq!(
        store
            .outbox_for_event(event.seq)
            .unwrap()
            .iter()
            .map(|e| e.channel.as_str())
            .collect::<Vec<_>>(),
        vec!["webhook", "log", "future"]
    );

    let claimed = store.claim_outbox(now, 30, 10).unwrap();
    assert_eq!(
        claimed
            .iter()
            .map(|e| e.channel.as_str())
            .collect::<Vec<_>>(),
        vec!["webhook", "log"]
    );
    assert!(claimed.iter().all(|e| e.state == OutboxState::Delivering
        && e.attempts == 1
        && e.lease_until == Some(now + 30)));
    assert!(
        store.claim_outbox(now + 1, 30, 10).unwrap().is_empty(),
        "租约内不会被重复认领"
    );

    assert!(matches!(
        store.finish_outbox(webhook.id, 99, OutboxOutcome::Delivered, now + 2),
        Err(StoreError::LeaseLost {
            entity: "outbox",
            ..
        })
    ));
    let delivered = store
        .finish_outbox(webhook.id, 1, OutboxOutcome::Delivered, now + 2)
        .unwrap();
    assert_eq!(delivered.state, OutboxState::Delivered);
    assert_eq!(delivered.delivered_at, Some(now + 2));
    assert_eq!(delivered.lease_until, None);
    assert_eq!(delivered.last_error, None);
    let replay = store
        .finish_outbox(webhook.id, 1, OutboxOutcome::Delivered, now + 3)
        .unwrap();
    assert_eq!(replay, delivered, "Delivered 重复提交幂等");
    assert!(matches!(
        store.finish_outbox(
            webhook.id,
            1,
            OutboxOutcome::Dead {
                error: "x".to_string()
            },
            now + 3
        ),
        Err(StoreError::LeaseLost { .. })
    ));

    // 租约过期后另一个 worker 认领（attempts = 2）；旧令牌的完成被拒。
    let reclaimed = store.claim_outbox(now + 31, 30, 10).unwrap();
    assert_eq!(
        reclaimed
            .iter()
            .map(|e| e.channel.as_str())
            .collect::<Vec<_>>(),
        vec!["log"]
    );
    assert_eq!(reclaimed[0].attempts, 2);
    assert_eq!(reclaimed[0].lease_until, Some(now + 61));
    assert!(matches!(
        store.finish_outbox(log.id, 1, OutboxOutcome::Delivered, now + 32),
        Err(StoreError::LeaseLost { .. })
    ));
    let retried = store
        .finish_outbox(
            log.id,
            2,
            OutboxOutcome::Retry {
                next_at: now + 100,
                error: "503".to_string(),
            },
            now + 32,
        )
        .unwrap();
    assert_eq!(retried.state, OutboxState::Pending);
    assert_eq!(retried.next_at, now + 100);
    assert_eq!(retried.lease_until, None);
    assert_eq!(retried.last_error.as_deref(), Some("503"));
    assert_eq!(retried.delivered_at, None);

    assert!(
        store.claim_outbox(now + 99, 30, 10).unwrap().is_empty(),
        "next_at 未到不认领"
    );
    let due = store.claim_outbox(now + 100, 30, 10).unwrap();
    assert_eq!(
        due.iter().map(|e| e.channel.as_str()).collect::<Vec<_>>(),
        vec!["log", "future"]
    );
    let log_due = due.iter().find(|e| e.channel == "log").unwrap();
    assert_eq!(log_due.attempts, 3);
    let dead = store
        .finish_outbox(
            log_due.id,
            3,
            OutboxOutcome::Dead {
                error: "fatal".to_string(),
            },
            now + 101,
        )
        .unwrap();
    assert_eq!(dead.state, OutboxState::Dead);
    assert_eq!(dead.last_error.as_deref(), Some("fatal"));
    assert_eq!(dead.lease_until, None);
    assert_eq!(dead.delivered_at, None);
    let future_due = due.iter().find(|e| e.channel == "future").unwrap();
    assert_eq!(future_due.attempts, 1);
    store
        .finish_outbox(future_due.id, 1, OutboxOutcome::Delivered, now + 101)
        .unwrap();
    assert!(
        store.claim_outbox(now + 10_000, 30, 10).unwrap().is_empty(),
        "delivered 与 dead 都不再认领"
    );

    assert!(matches!(
        store.finish_outbox(9999, 1, OutboxOutcome::Delivered, now),
        Err(StoreError::NotFound {
            entity: "outbox",
            ..
        })
    ));
    assert!(matches!(
        store.claim_outbox(now, 0, 10),
        Err(StoreError::InvalidInput(_))
    ));
    assert!(matches!(
        store.claim_outbox(now, 30, 0),
        Err(StoreError::InvalidInput(_))
    ));
}

#[test]
fn outbox_claim_is_atomic_under_concurrency() {
    let db = TestDb::new("outbox-race");
    let mut store = db.open();
    let now = 20_000;
    let event = store
        .append_event(
            NewEvent {
                profile_id: 1,
                run_id: None,
                event_type: "t".to_string(),
                payload: "{}".to_string(),
            },
            now,
        )
        .unwrap();
    store
        .enqueue_outbox(
            NewOutbox {
                profile_id: 1,
                event_seq: event.seq,
                channel: "webhook".to_string(),
                next_at: now,
            },
            now,
        )
        .unwrap();

    let path = db.path();
    let barrier = Arc::new(Barrier::new(8));
    let handles: Vec<_> = (0..8)
        .map(|_| {
            let path = path.clone();
            let barrier = Arc::clone(&barrier);
            thread::spawn(move || {
                let mut store = Store::open(&path).unwrap();
                barrier.wait();
                store.claim_outbox(now, 30, 1).unwrap()
            })
        })
        .collect();

    let mut claimed = Vec::new();
    for handle in handles {
        claimed.extend(handle.join().unwrap());
    }
    assert_eq!(claimed.len(), 1, "一条 outbox 只能被一个 worker 认领");
    assert_eq!(claimed[0].attempts, 1);
}

#[test]
fn api_key_create_verify_revoke_and_secret_storage() {
    let db = TestDb::new("api-keys");
    let mut store = db.open();
    let issued = store
        .create_api_key(
            NewApiKey {
                label: "laptop".to_string(),
                profile_id: Some(7),
                scopes: vec![ApiScope::Act, ApiScope::Read, ApiScope::Read],
            },
            1_000,
        )
        .unwrap();

    let parts: Vec<&str> = issued.key.split('_').collect();
    assert_eq!(parts.len(), 3, "key 形如 xxt_<prefix>_<secret>");
    assert_eq!(parts[0], "xxt");
    assert_eq!(parts[1], issued.api_key.key_prefix);
    assert_eq!(parts[2].len(), 64);
    assert_eq!(
        issued.api_key.scopes,
        vec![ApiScope::Read, ApiScope::Act],
        "scope 去重并按规范顺序存储"
    );
    assert_eq!(issued.api_key.label, "laptop");
    assert_eq!(issued.api_key.profile_id, Some(7));
    assert_eq!(issued.api_key.created_at, 1_000);
    assert_eq!(issued.api_key.last_used_at, None);
    assert!(!issued.api_key.is_revoked());
    assert_eq!(issued.api_key.key_hash, sha256_hex(&issued.key));
    assert_ne!(issued.api_key.key_hash, issued.key);

    let issued_debug = format!("{issued:?}");
    assert!(
        !issued_debug.contains(&issued.key),
        "明文 key 不出现在 Debug"
    );
    assert!(
        !issued_debug.contains(&issued.api_key.key_hash),
        "哈希不出现在 Debug"
    );

    {
        let raw = db.raw();
        let (prefix, hash, scopes): (String, String, String) = raw
            .query_row(
                "SELECT key_prefix, key_hash, scopes FROM api_keys WHERE id = ?1",
                [&issued.api_key.id],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .unwrap();
        assert_eq!(prefix, issued.api_key.key_prefix);
        assert_eq!(hash, sha256_hex(&issued.key));
        assert_eq!(scopes, "read,act");
        let rows: Vec<String> = raw
            .prepare(
                "SELECT id || '|' || label || '|' || key_prefix || '|' || key_hash || '|' || scopes
                 FROM api_keys",
            )
            .unwrap()
            .query_map([], |row| row.get(0))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        assert!(
            rows.iter().all(|row| !row.contains(&issued.key)),
            "明文 key 不入库"
        );
    }

    let verified = store
        .verify_api_key(&issued.key, 2_000)
        .unwrap()
        .expect("未吊销 key 应通过");
    assert_eq!(verified.id, issued.api_key.id);
    assert_eq!(verified.last_used_at, Some(2_000));
    assert_eq!(
        store
            .api_key(&issued.api_key.id)
            .unwrap()
            .unwrap()
            .last_used_at,
        Some(2_000)
    );
    assert!(store
        .verify_api_key("xxt_deadbeef_wrong", 2_001)
        .unwrap()
        .is_none());
    assert!(store.verify_api_key("", 2_001).unwrap().is_none());

    let revoked = store.revoke_api_key(&issued.api_key.id, 3_000).unwrap();
    assert_eq!(revoked.revoked_at, Some(3_000));
    assert!(revoked.is_revoked());
    assert!(
        store.verify_api_key(&issued.key, 3_001).unwrap().is_none(),
        "已吊销 key 不能通过"
    );
    let revoked_again = store.revoke_api_key(&issued.api_key.id, 4_000).unwrap();
    assert_eq!(
        revoked_again.revoked_at,
        Some(3_000),
        "重复吊销保留首次时间"
    );
    assert_eq!(
        store
            .api_key(&issued.api_key.id)
            .unwrap()
            .unwrap()
            .last_used_at,
        Some(2_000),
        "吊销后校验不再刷新 last_used_at"
    );

    assert!(matches!(
        store.revoke_api_key("missing", 4_000),
        Err(StoreError::NotFound {
            entity: "api_keys",
            ..
        })
    ));
    assert!(store.api_key("missing").unwrap().is_none());
    assert!(matches!(
        store.create_api_key(
            NewApiKey {
                label: "x".to_string(),
                profile_id: None,
                scopes: vec![],
            },
            5_000
        ),
        Err(StoreError::InvalidInput(_))
    ));

    let second = store
        .create_api_key(
            NewApiKey {
                label: "ci".to_string(),
                profile_id: None,
                scopes: vec![ApiScope::Admin],
            },
            5_000,
        )
        .unwrap();
    assert_ne!(second.api_key.id, issued.api_key.id);
    assert_ne!(second.key, issued.key);
    assert_ne!(second.api_key.key_prefix, issued.api_key.key_prefix);
    assert_eq!(second.api_key.scopes, vec![ApiScope::Admin]);
    assert_eq!(second.api_key.profile_id, None);
}
