//! v2 存储集成测试：schema 契约、活跃唯一约束、并发认领、写幂等、事件游标与 outbox。

macro_rules! tb { ($($t:tt)*) => { $($t)* }; }

tb! {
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

struct TestDb { dir: PathBuf, path: PathBuf }

impl TestDb {
    fn new(tag: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("xxt-kernel-store-test-{}-{tag}-{}", std::process::id(), NEXT.fetch_add(1, Ordering::SeqCst)));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        Self { path: dir.join("xxt.db"), dir }
    }
    fn path(&self) -> PathBuf { self.path.clone() }
    fn open(&self) -> Store { Store::open(&self.path).unwrap() }
    fn raw(&self) -> Connection { Connection::open(&self.path).unwrap() }
}

impl Drop for TestDb {
    fn drop(&mut self) { let _ = std::fs::remove_dir_all(&self.dir); }
}

fn new_profile(phone: &str) -> NewProfile {
    NewProfile { phone: phone.to_string(), name: "张三".to_string(), uid: "uid-1".to_string(), fid: "fid-1".to_string(), cookie_blob_enc: b"COOKIE-SECRET".to_vec() }
}
fn make_profile(store: &mut Store, phone: &str) -> i64 { store.create_profile(new_profile(phone), 1_000).unwrap().id }
fn new_run(id: &str, profile_id: i64, digest: &str) -> NewRun {
    NewRun { id: id.to_string(), profile_id, kind: RunKind::Study, input_digest: digest.to_string(), checkpoint: "{}".to_string() }
}
fn new_captcha(id: &str, expires_at: i64) -> NewCaptcha {
    NewCaptcha { id: id.to_string(), profile_id: Some(7), run_id: Some("run-1".to_string()), purpose: CaptchaPurpose::Platform, kind: "image".to_string(), scope: "login".to_string(), payload: r#"{"prompt":"选择图片"}"#.to_string(), context_enc: Some(b"CTX-SECRET".to_vec()), expires_at }
}
fn sha256_hex(input: &str) -> String {
    use sha2::{Digest as _, Sha256};
    use std::fmt::Write as _;
    let mut hex = String::with_capacity(64);
    for byte in Sha256::digest(input.as_bytes()) { let _ = write!(hex, "{byte:02x}"); }
    hex
}
fn unavailable<T: std::fmt::Debug>(result: Result<T, StoreError>) -> StoreError {
    let err = result.unwrap_err();
    assert!(matches!(err, StoreError::CaptchaUnavailable { .. }), "{err:?}");
    err
}

#[test]
fn schema_tables_indexes_checks_and_idempotent_open() {
    let db = TestDb::new("schema");
    let mut store = db.open();
    let profile = store.create_profile(new_profile("13800000001"), 100).unwrap();
    let pid = profile.id;
    {
        let raw = db.raw();
        let version: i32 = raw.pragma_query_value(None, "user_version", |r| r.get(0)).unwrap();
        assert_eq!(version, 2);
        let journal: String = raw.pragma_query_value(None, "journal_mode", |r| r.get(0)).unwrap();
        assert_eq!(journal, "wal");
        let names = |kind: &str| -> Vec<String> {
            raw.prepare(&format!("SELECT name FROM sqlite_master WHERE type = '{kind}' AND name NOT LIKE 'sqlite_%' ORDER BY name")).unwrap().query_map([], |row| row.get(0)).unwrap().collect::<Result<Vec<String>, _>>().unwrap()
        };
        assert_eq!(names("table"), ["api_keys", "captchas", "checkin_locations", "events", "gates", "outbox", "profiles", "runs", "write_intents"]);
        assert_eq!(names("index"), ["captchas_profile_state", "captchas_state", "events_profile_seq", "events_run_seq", "outbox_due", "runs_active", "runs_due", "runs_profile_state"]);
        let runs_active_sql: String = raw.query_row("SELECT sql FROM sqlite_master WHERE type = 'index' AND name = 'runs_active'", [], |row| row.get(0)).unwrap();
        assert!(runs_active_sql.contains("UNIQUE INDEX"));
        assert!(runs_active_sql.contains("WHERE state IN ('running','waiting')"));
        let run_bad = |kind: &str, state: &str| format!("INSERT INTO runs(id, profile_id, kind, state, checkpoint, input_digest, created_at, updated_at) VALUES ('bad', {pid}, '{kind}', '{state}', '', 'd', 0, 0)");
        for sql in [
            run_bad("bogus", "running"),
            run_bad("study", "bogus"),
            "INSERT INTO captchas(id, profile_id, run_id, purpose, kind, scope, state, payload, solver, expires_at, created_at) VALUES ('bad', NULL, NULL, 'platform', 'image', 's', 'bogus', '{}', '', 1, 1)".to_string(),
            "INSERT INTO captchas(id, profile_id, run_id, purpose, kind, scope, state, payload, solver, expires_at, created_at) VALUES ('bad', NULL, NULL, 'bogus', 'image', 's', 'pending', '{}', '', 1, 1)".to_string(),
            "INSERT INTO write_intents(profile_id, business_key, run_id, step_key, request_digest, state, created_at) VALUES (1, 'k', 'r', 's', 'd', 'bogus', 1)".to_string(),
            "INSERT INTO outbox(profile_id, event_seq, channel, state, next_at, created_at) VALUES (1, 1, 'c', 'bogus', 1, 1)".to_string(),
        ] {
            assert!(raw.execute(&sql, []).is_err(), "应被 CHECK 拒绝：{sql}");
        }
    }
    drop(store);
    let reopened = Store::open(&db.path).unwrap();
    assert_eq!(reopened.profile(profile.id).unwrap().unwrap().phone, "13800000001");
    let raw = db.raw();
    let version: i32 = raw.pragma_query_value(None, "user_version", |r| r.get(0)).unwrap();
    assert_eq!(version, 2);
    raw.pragma_update(None, "user_version", 3).unwrap();
    drop(raw);
    drop(reopened);
    assert!(matches!(Store::open(&db.path), Err(StoreError::SchemaTooNew { found: 3, supported: 2 })));
}

#[test]
fn schema_v1_database_migrates_to_v2_without_losing_profiles() {
    let db = TestDb::new("migrate-v1");
    Connection::open(db.path()).unwrap().execute_batch("CREATE TABLE profiles(
        id INTEGER PRIMARY KEY, phone TEXT NOT NULL UNIQUE, name TEXT NOT NULL DEFAULT '',
        uid TEXT NOT NULL, fid TEXT NOT NULL, cookie_blob_enc BLOB NOT NULL,
        created_at INTEGER NOT NULL, last_login_at INTEGER);
        INSERT INTO profiles(phone, name, uid, fid, cookie_blob_enc, created_at) VALUES ('13800000011', '旧用户', 'uid-old', 'fid-old', x'AA', 123);
        PRAGMA user_version = 1;").unwrap();
    let mut store = Store::open(&db.path).unwrap();
    let raw = db.raw();
    let version: i32 = raw.pragma_query_value(None, "user_version", |r| r.get(0)).unwrap();
    assert_eq!(version, 2);
    let profile = store.profile_by_phone("13800000011").unwrap().unwrap();
    assert_eq!(profile.name, "旧用户");
    assert_eq!(profile.uid, "uid-old");
    assert_eq!(profile.fid, "fid-old");
    assert_eq!(profile.cookie_blob_enc, vec![0xAA]);
    assert!(store.checkin_location(profile.id).unwrap().is_none());
    let stored = store.upsert_checkin_location(profile.id, 31.25, 121.5, "合成地址", 456).unwrap();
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
    let saved = store.upsert_checkin_location(first, 31.1234567, 121.7654321, "合成地址甲", 1_000).unwrap();
    assert_eq!((saved.profile_id, saved.address.as_str()), (first, "合成地址甲"));
    assert_eq!(store.checkin_location(first).unwrap().unwrap(), saved);
    assert!(store.checkin_location(second).unwrap().is_none());
    let debug = format!("{saved:?}");
    for secret in ["31.1234567", "121.7654321", "合成地址甲"] { assert!(!debug.contains(secret)); }
    let updated = store.upsert_checkin_location(first, -12.5, 130.25, "合成地址乙", 2_000).unwrap();
    assert_eq!((updated.latitude, updated.longitude, updated.address.as_str(), updated.updated_at), (-12.5, 130.25, "合成地址乙", 2_000));
    assert!(store.checkin_location(second).unwrap().is_none());
    let other = store.upsert_checkin_location(second, 1.0, 2.0, "合成地址丙", 3_000).unwrap();
    assert_eq!(other.profile_id, second);
    assert_eq!(store.checkin_location(first).unwrap().unwrap(), updated);
    let raw = db.raw();
    raw.pragma_update(None, "foreign_keys", "ON").unwrap();
    raw.execute("DELETE FROM profiles WHERE id = ?1", [first]).unwrap();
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
    assert_eq!((created.phone.as_str(), created.name.as_str(), created.uid.as_str(), created.fid.as_str()), ("13800000002", "张三", "uid-1", "fid-1"));
    assert_eq!(created.cookie_blob_enc, b"COOKIE-SECRET");
    assert_eq!((created.created_at, created.last_login_at), (1_000, None));
    let debug = format!("{created:?}");
    assert!(!debug.contains("COOKIE-SECRET") && !debug.contains("13800000002"));
    assert!(debug.contains("<redacted>"));
    assert!(matches!(store.create_profile(new_profile("13800000002"), 2_000), Err(StoreError::Conflict { entity: "profiles", .. })));
    assert_eq!(store.profile(created.id).unwrap(), Some(created.clone()));
    assert_eq!(store.profile_by_phone("13800000002").unwrap(), Some(created.clone()));
    assert!(store.profile(999).unwrap().is_none());
    assert!(store.profile_by_phone("13900000000").unwrap().is_none());
    let updated = store.update_profile_login(created.id, "uid-new", "fid-new", b"NEW-COOKIE", None, 2_000).unwrap();
    assert_eq!((updated.uid.as_str(), updated.fid.as_str(), updated.cookie_blob_enc.as_slice()), ("uid-new", "fid-new", b"NEW-COOKIE".as_slice()));
    assert_eq!((updated.name.as_str(), updated.created_at, updated.last_login_at), ("张三", 1_000, Some(2_000)));
    let renamed = store.update_profile_login(created.id, "uid-new", "fid-new", b"NEW-COOKIE", Some("李四"), 3_000).unwrap();
    assert_eq!((renamed.name.as_str(), renamed.last_login_at), ("李四", Some(3_000)));
    assert!(matches!(store.update_profile_login(999, "u", "f", b"", None, 4_000), Err(StoreError::NotFound { entity: "profiles", .. })));
}

#[test]
fn profile_imported_cookies_update_preserves_last_login_at() {
    let db = TestDb::new("profile-import");
    let mut store = db.open();
    let created = store.create_profile(new_profile("13800000021"), 1_000).unwrap();
    assert_eq!(created.last_login_at, None);
    let imported = store.update_profile_imported_cookies(created.id, "uid-import", "fid-import", b"IMPORTED-COOKIE", Some("导入名")).unwrap();
    assert_eq!((imported.uid.as_str(), imported.fid.as_str(), imported.cookie_blob_enc.as_slice()), ("uid-import", "fid-import", b"IMPORTED-COOKIE".as_slice()));
    assert_eq!((imported.name.as_str(), imported.created_at, imported.last_login_at), ("导入名", 1_000, None));
    let logged_in = store.update_profile_login(created.id, "uid-2", "fid-2", b"LOGIN", None, 2_000).unwrap();
    assert_eq!(logged_in.last_login_at, Some(2_000));
    let replaced = store.update_profile_imported_cookies(created.id, "uid-3", "fid-3", b"IMPORTED-2", None).unwrap();
    assert_eq!((replaced.uid.as_str(), replaced.name.as_str(), replaced.cookie_blob_enc.as_slice()), ("uid-3", "导入名", b"IMPORTED-2".as_slice()));
    assert_eq!(replaced.last_login_at, Some(2_000));
    assert!(matches!(store.update_profile_imported_cookies(999, "u", "f", b"", None), Err(StoreError::NotFound { entity: "profiles", .. })));
}

#[test]
fn profile_cookie_cas_update_only_when_expected_blob_matches() {
    let db = TestDb::new("profile-cookie-cas");
    let mut store = db.open();
    let created = store.create_profile(new_profile("13800000031"), 1_000).unwrap();
    assert_eq!(created.cookie_blob_enc, b"COOKIE-SECRET");
    let blob = |store: &Store| store.profile(created.id).unwrap().unwrap().cookie_blob_enc;
    assert!(!store.update_profile_cookies_if_unchanged(created.id, b"WRONG-BLOB", b"ROTATED").unwrap());
    assert_eq!(blob(&store), b"COOKIE-SECRET");
    assert!(store.update_profile_cookies_if_unchanged(created.id, b"COOKIE-SECRET", b"ROTATED").unwrap());
    assert_eq!(blob(&store), b"ROTATED");
    assert!(!store.update_profile_cookies_if_unchanged(created.id, b"COOKIE-SECRET", b"STALE").unwrap());
    assert_eq!(blob(&store), b"ROTATED");
    assert!(!store.update_profile_cookies_if_unchanged(999, b"COOKIE-SECRET", b"ROTATED").unwrap());
}

#[test]
fn runs_active_unique_fk_and_listing() {
    let db = TestDb::new("runs");
    let mut store = db.open();
    let p1 = make_profile(&mut store, "13800000003");
    let p2 = make_profile(&mut store, "13800000004");
    let run = store.create_run(new_run("run-1", p1, "digest-1"), 100).unwrap();
    assert_eq!((run.profile_id, run.kind, run.state, run.waiting_reason, run.attempts), (p1, RunKind::Study, RunState::Running, None, 0));
    assert_eq!((run.created_at, run.updated_at), (100, 100));
    assert!(matches!(store.create_run(new_run("run-dup", p1, "digest-1"), 101), Err(StoreError::Conflict { entity: "runs", .. })));
    store.create_run(new_run("run-p2", p2, "digest-1"), 101).unwrap();
    store.create_run(NewRun { id: "run-submit".into(), profile_id: p1, kind: RunKind::Submit, input_digest: "digest-1".into(), checkpoint: "{}".into() }, 101).unwrap();
    assert!(store.create_run(new_run("run-fk", 999, "digest-x"), 101).is_err());
    let waiting = store.update_run_state("run-1", RunState::Waiting, Some(WaitingReason::Captcha), Some(500), 200).unwrap();
    assert_eq!((waiting.state, waiting.waiting_reason, waiting.not_before, waiting.updated_at), (RunState::Waiting, Some(WaitingReason::Captcha), Some(500), 200));
    assert!(matches!(store.create_run(new_run("run-dup-waiting", p1, "digest-1"), 201), Err(StoreError::Conflict { entity: "runs", .. })));
    let done = store.update_run_state("run-1", RunState::Done, None, None, 300).unwrap();
    assert_eq!((done.state, done.waiting_reason, done.not_before), (RunState::Done, None, None));
    let again = store.create_run(new_run("run-2", p1, "digest-1"), 301).unwrap();
    assert_eq!(again.state, RunState::Running);
    let ids = |runs: Vec<xxt::kernel::store::Run>| runs.into_iter().map(|r| r.id).collect::<Vec<_>>();
    assert_eq!(ids(store.list_runs(p1, None).unwrap()), ["run-1", "run-submit", "run-2"]);
    assert_eq!(ids(store.list_runs(p1, Some(RunState::Running)).unwrap()), ["run-submit", "run-2"]);
    assert_eq!(ids(store.list_runs(p1, Some(RunState::Done)).unwrap()), ["run-1"]);
    assert_eq!(store.list_runs(p2, None).unwrap().len(), 1);
    assert!(store.list_runs(p2, Some(RunState::Waiting)).unwrap().is_empty());
    assert!(matches!(store.update_run_state("run-2", RunState::Waiting, None, None, 302), Err(StoreError::InvalidInput(_))));
    assert!(matches!(store.update_run_state("run-2", RunState::Done, Some(WaitingReason::Auth), None, 302), Err(StoreError::InvalidInput(_))));
    assert!(matches!(store.update_run_state("missing", RunState::Done, None, None, 302), Err(StoreError::NotFound { entity: "runs", .. })));
    assert!(store.run("missing").unwrap().is_none());
}

#[test]
fn captcha_claim_complete_release_and_expiry() {
    let db = TestDb::new("captcha");
    let mut store = db.open();
    let now = 10_000;
    let created = store.create_captcha(new_captcha("cap-1", now + 300), now).unwrap();
    assert_eq!((created.state, created.solver.as_str(), created.attempts, created.lease_until), (CaptchaState::Pending, "", 0, None));
    assert_eq!((created.created_at, created.consumed_at, created.failed_at), (now, None, None));
    assert!(!format!("{created:?}").contains("CTX-SECRET"));
    let mut bad = new_captcha("cap-bad", now + 300);
    bad.payload = "not-json".to_string();
    assert!(matches!(store.create_captcha(bad, now), Err(StoreError::InvalidInput(_))));
    let claimed = store.claim_captcha("cap-1", "agent", now, CAPTCHA_LEASE_SECS).unwrap();
    assert_eq!((claimed.state, claimed.solver.as_str(), claimed.lease_until), (CaptchaState::Solving, "agent", Some(now + 30)));
    unavailable(store.claim_captcha("cap-1", "other", now + 1, 30));
    unavailable(store.complete_captcha("cap-1", "other", now + 2));
    unavailable(store.complete_captcha("cap-1", "agent", now + 31));
    let reclaimed = store.claim_captcha("cap-1", "human", now + 31, 30).unwrap();
    assert_eq!((reclaimed.solver.as_str(), reclaimed.lease_until, reclaimed.attempts), ("human", Some(now + 61), 0));
    unavailable(store.complete_captcha("cap-1", "agent", now + 32));
    let consumed = store.complete_captcha("cap-1", "human", now + 32).unwrap();
    assert_eq!((consumed.state, consumed.consumed_at, consumed.lease_until, consumed.context_enc.clone()), (CaptchaState::Consumed, Some(now + 32), None, None));
    unavailable(store.claim_captcha("cap-1", "agent", now + 33, 30));
    store.create_captcha(new_captcha("cap-2", now + 300), now).unwrap();
    store.claim_captcha("cap-2", "command:local", now, 30).unwrap();
    let released = store.release_captcha("cap-2", "command:local", now + 1, 2).unwrap();
    assert_eq!((released.state, released.attempts, released.solver.as_str(), released.lease_until), (CaptchaState::Pending, 1, "", None));
    assert!(released.context_enc.is_some());
    store.claim_captcha("cap-2", "http:vision", now + 2, 30).unwrap();
    let failed = store.release_captcha("cap-2", "http:vision", now + 3, 2).unwrap();
    assert_eq!((failed.state, failed.attempts, failed.failed_at, failed.lease_until, failed.context_enc.clone()), (CaptchaState::Failed, 2, Some(now + 3), None, None));
    unavailable(store.claim_captcha("cap-2", "agent", now + 4, 30));
    store.create_captcha(new_captcha("cap-3", now + 10), now).unwrap();
    let err = unavailable(store.claim_captcha("cap-3", "agent", now + 11, 30));
    assert!(matches!(&err, StoreError::CaptchaUnavailable { state, .. } if state == "expired"));
    let expired = store.captcha("cap-3").unwrap().unwrap();
    assert_eq!((expired.state, expired.context_enc.clone(), expired.lease_until), (CaptchaState::Expired, None, None));
    unavailable(store.claim_captcha("cap-3", "agent", now + 12, 30));
    store.create_captcha(new_captcha("cap-4", now + 300), now).unwrap();
    store.claim_captcha("cap-4", "agent", now, 30).unwrap();
    let terminal_failed = store.fail_captcha("cap-4", "agent", now + 1).unwrap();
    assert_eq!((terminal_failed.state, terminal_failed.failed_at, terminal_failed.context_enc.clone()), (CaptchaState::Failed, Some(now + 1), None));
    store.create_captcha(new_captcha("cap-5", now + 10), now).unwrap();
    store.claim_captcha("cap-5", "agent", now, 30).unwrap();
    let err = unavailable(store.complete_captcha("cap-5", "agent", now + 11));
    assert!(matches!(&err, StoreError::CaptchaUnavailable { state, .. } if state == "expired"));
    let exp_under = store.captcha("cap-5").unwrap().unwrap();
    assert_eq!((exp_under.state, exp_under.context_enc.clone(), exp_under.lease_until, exp_under.consumed_at), (CaptchaState::Expired, None, None, None));
    unavailable(store.complete_captcha("cap-5", "agent", now + 12));
    store.create_captcha(new_captcha("cap-6", now + 10), now).unwrap();
    store.claim_captcha("cap-6", "agent", now, 30).unwrap();
    let err = unavailable(store.release_captcha("cap-6", "agent", now + 11, 4));
    assert!(matches!(&err, StoreError::CaptchaUnavailable { state, .. } if state == "expired"));
    let rel_exp = store.captcha("cap-6").unwrap().unwrap();
    assert_eq!((rel_exp.state, rel_exp.attempts, rel_exp.context_enc.clone()), (CaptchaState::Expired, 0, None));
    assert!(matches!(store.claim_captcha("cap-4", "", now, 30), Err(StoreError::InvalidInput(_))));
    assert!(matches!(store.claim_captcha("cap-4", "agent", now, 0), Err(StoreError::InvalidInput(_))));
    assert!(matches!(store.claim_captcha("missing", "agent", now, 30), Err(StoreError::NotFound { entity: "captchas", .. })));
}

#[test]
fn captcha_claim_is_atomic_under_concurrency() {
    let db = TestDb::new("captcha-race");
    let mut store = db.open();
    let now = 50_000;
    store.create_captcha(new_captcha("cap-race", now + 600), now).unwrap();
    let path = db.path();
    let barrier = Arc::new(Barrier::new(8));
    let handles: Vec<_> = (0..8).map(|index| {
        let (path, barrier) = (path.clone(), Arc::clone(&barrier));
        thread::spawn(move || {
            let mut store = Store::open(&path).unwrap();
            barrier.wait();
            let solver = format!("solver-{index}");
            let outcome = store.claim_captcha("cap-race", &solver, now, 30);
            (solver, outcome)
        })
    }).collect();
    let mut winners = Vec::new();
    for handle in handles {
        let (solver, outcome) = handle.join().unwrap();
        match outcome {
            Ok(captcha) => {
                assert_eq!((captcha.state, captcha.solver), (CaptchaState::Solving, solver.clone()));
                winners.push(solver);
            }
            Err(StoreError::CaptchaUnavailable { .. }) => {}
            Err(other) => panic!("意外的认领错误：{other}"),
        }
    }
    assert_eq!(winners.len(), 1, "并发认领只能有一个成功");
    let final_row = store.captcha("cap-race").unwrap().unwrap();
    assert_eq!((final_row.state, final_row.solver, final_row.lease_until), (CaptchaState::Solving, winners.remove(0), Some(now + 30)));
}

#[test]
fn write_intent_same_business_key_is_written_once() {
    let db = TestDb::new("intent");
    let mut store = db.open();
    let new = NewWriteIntent { profile_id: 7, business_key: "homework:123:submit".to_string(), run_id: "run-1".to_string(), step_key: "submit-1".to_string(), request_digest: "digest-a".to_string() };
    let first = store.record_write_intent(new.clone(), 1_000).unwrap();
    assert!(first.created);
    assert_eq!((first.intent.state, first.intent.created_at, first.intent.confirmed_at), (WriteIntentState::Intent, 1_000, None));
    let replay = store.record_write_intent(new.clone(), 2_000).unwrap();
    assert!(!replay.created);
    assert_eq!(replay.intent, first.intent);
    let mut different = new.clone();
    different.request_digest = "digest-b".to_string();
    assert!(matches!(store.record_write_intent(different, 3_000), Err(StoreError::Conflict { entity: "write_intents", .. })));
    let mut other_profile = new.clone();
    other_profile.profile_id = 8;
    assert!(store.record_write_intent(other_profile, 3_000).unwrap().created);
    let count: i64 = db.raw().query_row("SELECT COUNT(*) FROM write_intents WHERE profile_id = 7 AND business_key = ?1", ["homework:123:submit"], |row| row.get(0)).unwrap();
    assert_eq!(count, 1);
    let confirmed = store.resolve_write_intent(7, "homework:123:submit", WriteIntentState::Confirmed, Some("blob:abc"), 4_000).unwrap();
    assert_eq!((confirmed.state, confirmed.response_ref.as_deref(), confirmed.confirmed_at), (WriteIntentState::Confirmed, Some("blob:abc"), Some(4_000)));
    let replay = store.resolve_write_intent(7, "homework:123:submit", WriteIntentState::Confirmed, Some("blob:abc"), 5_000).unwrap();
    assert_eq!(replay, confirmed);
    assert!(matches!(store.resolve_write_intent(7, "homework:123:submit", WriteIntentState::Failed, Some("x"), 6_000), Err(StoreError::Conflict { .. })));
    assert!(matches!(store.resolve_write_intent(7, "homework:123:submit", WriteIntentState::Intent, None, 6_000), Err(StoreError::InvalidInput(_))));
    assert!(matches!(store.resolve_write_intent(7, "missing", WriteIntentState::Failed, None, 6_000), Err(StoreError::NotFound { entity: "write_intents", .. })));
    let unknown = store.resolve_write_intent(8, "homework:123:submit", WriteIntentState::Unknown, None, 7_000).unwrap();
    assert_eq!((unknown.state, unknown.confirmed_at), (WriteIntentState::Unknown, None));
    assert_eq!(store.write_intent(7, "homework:123:submit").unwrap().unwrap().state, WriteIntentState::Confirmed);
    assert!(store.write_intent(9, "homework:123:submit").unwrap().is_none());
}

#[test]
fn write_intent_concurrent_same_key_creates_one_row() {
    let db = TestDb::new("intent-race");
    let mut store = db.open();
    store.create_profile(new_profile("13800000005"), 1).unwrap();
    let path = db.path();
    let barrier = Arc::new(Barrier::new(8));
    let handles: Vec<_> = (0..8).map(|index| {
        let (path, barrier) = (path.clone(), Arc::clone(&barrier));
        thread::spawn(move || {
            let mut store = Store::open(&path).unwrap();
            barrier.wait();
            store.record_write_intent(NewWriteIntent { profile_id: 1, business_key: "k-race".to_string(), run_id: "run-1".to_string(), step_key: format!("step-{index}"), request_digest: "same-digest".to_string() }, 1_000 + index as i64).unwrap()
        })
    }).collect();
    let mut created_count = 0;
    let mut seen_created_at = Vec::new();
    for handle in handles {
        let outcome = handle.join().unwrap();
        assert_eq!(outcome.intent.request_digest, "same-digest");
        created_count += usize::from(outcome.created);
        seen_created_at.push(outcome.intent.created_at);
    }
    assert_eq!(created_count, 1);
    assert!(seen_created_at.iter().all(|at| *at == seen_created_at[0]));
    let count: i64 = db.raw().query_row("SELECT COUNT(*) FROM write_intents WHERE profile_id = 1 AND business_key = 'k-race'", [], |row| row.get(0)).unwrap();
    assert_eq!(count, 1);
}

#[test]
fn events_cursor_replay_filter_and_wait_query() {
    let db = TestDb::new("events");
    let mut store = db.open();
    let event = |profile_id: i64, run_id: Option<&str>, event_type: &str, payload: &str| NewEvent { profile_id, run_id: run_id.map(str::to_string), event_type: event_type.to_string(), payload: payload.to_string() };
    let e1 = store.append_event(event(1, Some("run-1"), "run.state", r#"{"state":"running"}"#), 100).unwrap();
    let e2 = store.append_event(event(1, None, "notice", r#"{"text":"hi"}"#), 101).unwrap();
    let e3 = store.append_event(event(2, Some("run-1"), "run.state", "{}"), 102).unwrap();
    let e4 = store.append_event(event(1, Some("run-1"), "run.state", r#"{"state":"done"}"#), 103).unwrap();
    assert!(e1.seq < e2.seq && e2.seq < e3.seq && e3.seq < e4.seq);
    let seqs = |events: Vec<xxt::kernel::store::Event>| events.into_iter().map(|e| e.seq).collect::<Vec<_>>();
    assert_eq!(seqs(store.events_after(1, 0, None, 10).unwrap()), [e1.seq, e2.seq, e4.seq]);
    assert_eq!(store.events_after(1, 0, None, 10).unwrap()[0], e1);
    assert_eq!(seqs(store.events_after(1, e2.seq, None, 10).unwrap()), [e4.seq]);
    let limited = store.events_after(1, 0, None, 1).unwrap();
    assert_eq!((limited.len(), limited[0].seq), (1, e1.seq));
    assert_eq!(seqs(store.events_after(1, 0, Some("run-1"), 10).unwrap()), [e1.seq, e4.seq]);
    assert_eq!(store.events_after(2, 0, None, 10).unwrap(), vec![e3.clone()]);
    assert_eq!((store.latest_event_seq(1).unwrap(), store.latest_event_seq(2).unwrap(), store.latest_event_seq(3).unwrap()), (e4.seq, e3.seq, 0));
    assert!(matches!(store.events_after(1, 0, None, 0), Err(StoreError::InvalidInput(_))));
    assert!(matches!(store.append_event(event(1, None, "x", "not-json"), 104), Err(StoreError::InvalidInput(_))));
    assert!(matches!(store.append_event(event(1, None, "", "{}"), 105), Err(StoreError::InvalidInput(_))));
    let path = db.path();
    let writer = thread::spawn(move || {
        let mut writer = Store::open(&path).unwrap();
        thread::sleep(std::time::Duration::from_millis(50));
        writer.append_event(event(1, None, "notice", r#"{"n":1}"#), 200).unwrap()
    });
    let cursor = e4.seq;
    let waited = loop {
        if store.latest_event_seq(1).unwrap() > cursor {
            let page = store.events_after(1, cursor, None, 10).unwrap();
            if !page.is_empty() { break page; }
        }
        thread::sleep(std::time::Duration::from_millis(5));
    };
    let appended = writer.join().unwrap();
    assert_eq!(waited, vec![appended.clone()]);
    assert!(store.events_after(1, appended.seq, None, 10).unwrap().is_empty());
}

#[test]
fn outbox_enqueue_claim_lease_retry_deliver_and_dead() {
    let db = TestDb::new("outbox");
    let mut store = db.open();
    let now = 1_000;
    let event = store.append_event(NewEvent { profile_id: 1, run_id: None, event_type: "challenge.pending".into(), payload: "{}".into() }, now).unwrap();
    let outbox = |channel: &str, next_at: i64| NewOutbox { profile_id: 1, event_seq: event.seq, channel: channel.to_string(), next_at };
    let webhook = store.enqueue_outbox(outbox("webhook", now), now).unwrap();
    let log = store.enqueue_outbox(outbox("log", now), now).unwrap();
    store.enqueue_outbox(outbox("future", now + 100), now).unwrap();
    assert_eq!((webhook.state, webhook.attempts, webhook.lease_until), (OutboxState::Pending, 0, None));
    assert!(matches!(store.enqueue_outbox(outbox("webhook", now), now), Err(StoreError::Conflict { entity: "outbox", .. })));
    let channels = |rows: Vec<xxt::kernel::store::OutboxEntry>| rows.into_iter().map(|e| e.channel).collect::<Vec<_>>();
    assert_eq!(channels(store.outbox_for_event(event.seq).unwrap()), ["webhook", "log", "future"]);
    let claimed = store.claim_outbox(now, 30, 10).unwrap();
    assert_eq!(channels(claimed.clone()), ["webhook", "log"]);
    assert!(claimed.iter().all(|e| e.state == OutboxState::Delivering && e.attempts == 1 && e.lease_until == Some(now + 30)));
    assert!(store.claim_outbox(now + 1, 30, 10).unwrap().is_empty());
    assert!(matches!(store.finish_outbox(webhook.id, 99, OutboxOutcome::Delivered, now + 2), Err(StoreError::LeaseLost { entity: "outbox", .. })));
    let delivered = store.finish_outbox(webhook.id, 1, OutboxOutcome::Delivered, now + 2).unwrap();
    assert_eq!((delivered.state, delivered.delivered_at, delivered.lease_until, delivered.last_error.clone()), (OutboxState::Delivered, Some(now + 2), None, None));
    assert_eq!(store.finish_outbox(webhook.id, 1, OutboxOutcome::Delivered, now + 3).unwrap(), delivered);
    assert!(matches!(store.finish_outbox(webhook.id, 1, OutboxOutcome::Dead { error: "x".into() }, now + 3), Err(StoreError::LeaseLost { .. })));
    let reclaimed = store.claim_outbox(now + 31, 30, 10).unwrap();
    assert_eq!(channels(reclaimed.clone()), ["log"]);
    assert_eq!((reclaimed[0].attempts, reclaimed[0].lease_until), (2, Some(now + 61)));
    assert!(matches!(store.finish_outbox(log.id, 1, OutboxOutcome::Delivered, now + 32), Err(StoreError::LeaseLost { .. })));
    let retried = store.finish_outbox(log.id, 2, OutboxOutcome::Retry { next_at: now + 100, error: "503".into() }, now + 32).unwrap();
    assert_eq!((retried.state, retried.next_at, retried.lease_until, retried.last_error.as_deref(), retried.delivered_at), (OutboxState::Pending, now + 100, None, Some("503"), None));
    assert!(store.claim_outbox(now + 99, 30, 10).unwrap().is_empty());
    let due = store.claim_outbox(now + 100, 30, 10).unwrap();
    assert_eq!(channels(due.clone()), ["log", "future"]);
    let log_due = due.iter().find(|e| e.channel == "log").unwrap();
    assert_eq!(log_due.attempts, 3);
    let dead = store.finish_outbox(log_due.id, 3, OutboxOutcome::Dead { error: "fatal".into() }, now + 101).unwrap();
    assert_eq!((dead.state, dead.last_error.as_deref(), dead.lease_until, dead.delivered_at), (OutboxState::Dead, Some("fatal"), None, None));
    let future_due = due.iter().find(|e| e.channel == "future").unwrap();
    assert_eq!(future_due.attempts, 1);
    store.finish_outbox(future_due.id, 1, OutboxOutcome::Delivered, now + 101).unwrap();
    assert!(store.claim_outbox(now + 10_000, 30, 10).unwrap().is_empty());
    assert!(matches!(store.finish_outbox(9999, 1, OutboxOutcome::Delivered, now), Err(StoreError::NotFound { entity: "outbox", .. })));
    assert!(matches!(store.claim_outbox(now, 0, 10), Err(StoreError::InvalidInput(_))));
    assert!(matches!(store.claim_outbox(now, 30, 0), Err(StoreError::InvalidInput(_))));
}

#[test]
fn outbox_claim_is_atomic_under_concurrency() {
    let db = TestDb::new("outbox-race");
    let mut store = db.open();
    let now = 20_000;
    let event = store.append_event(NewEvent { profile_id: 1, run_id: None, event_type: "t".into(), payload: "{}".into() }, now).unwrap();
    store.enqueue_outbox(NewOutbox { profile_id: 1, event_seq: event.seq, channel: "webhook".into(), next_at: now }, now).unwrap();
    let path = db.path();
    let barrier = Arc::new(Barrier::new(8));
    let handles: Vec<_> = (0..8).map(|_| {
        let (path, barrier) = (path.clone(), Arc::clone(&barrier));
        thread::spawn(move || {
            let mut store = Store::open(&path).unwrap();
            barrier.wait();
            store.claim_outbox(now, 30, 1).unwrap()
        })
    }).collect();
    let mut claimed = Vec::new();
    for handle in handles { claimed.extend(handle.join().unwrap()); }
    assert_eq!(claimed.len(), 1);
    assert_eq!(claimed[0].attempts, 1);
}

#[test]
fn api_key_create_verify_revoke_and_secret_storage() {
    let db = TestDb::new("api-keys");
    let mut store = db.open();
    let issued = store.create_api_key(NewApiKey { label: "laptop".into(), profile_id: Some(7), scopes: vec![ApiScope::Act, ApiScope::Read, ApiScope::Read] }, 1_000).unwrap();
    let parts: Vec<&str> = issued.key.split('_').collect();
    assert_eq!((parts.len(), parts[0], parts[1], parts[2].len()), (3, "xxt", issued.api_key.key_prefix.as_str(), 64));
    assert_eq!(issued.api_key.scopes, [ApiScope::Read, ApiScope::Act]);
    assert_eq!((issued.api_key.label.as_str(), issued.api_key.profile_id, issued.api_key.created_at, issued.api_key.last_used_at), ("laptop", Some(7), 1_000, None));
    assert!(!issued.api_key.is_revoked());
    assert_eq!(issued.api_key.key_hash, sha256_hex(&issued.key));
    assert_ne!(issued.api_key.key_hash, issued.key);
    let issued_debug = format!("{issued:?}");
    assert!(!issued_debug.contains(&issued.key));
    assert!(!issued_debug.contains(&issued.api_key.key_hash));
    {
        let raw = db.raw();
        let (prefix, hash, scopes): (String, String, String) = raw.query_row("SELECT key_prefix, key_hash, scopes FROM api_keys WHERE id = ?1", [&issued.api_key.id], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?))).unwrap();
        assert_eq!((prefix.as_str(), hash.as_str(), scopes.as_str()), (issued.api_key.key_prefix.as_str(), sha256_hex(&issued.key).as_str(), "read,act"));
        let rows: Vec<String> = raw.prepare("SELECT id || '|' || label || '|' || key_prefix || '|' || key_hash || '|' || scopes FROM api_keys").unwrap().query_map([], |row| row.get(0)).unwrap().collect::<Result<_, _>>().unwrap();
        assert!(rows.iter().all(|row| !row.contains(&issued.key)));
    }
    let verified = store.verify_api_key(&issued.key, 2_000).unwrap().expect("未吊销 key 应通过");
    assert_eq!((verified.id.as_str(), verified.last_used_at), (issued.api_key.id.as_str(), Some(2_000)));
    assert_eq!(store.api_key(&issued.api_key.id).unwrap().unwrap().last_used_at, Some(2_000));
    assert!(store.verify_api_key("xxt_deadbeef_wrong", 2_001).unwrap().is_none());
    assert!(store.verify_api_key("", 2_001).unwrap().is_none());
    let revoked = store.revoke_api_key(&issued.api_key.id, 3_000).unwrap();
    assert_eq!(revoked.revoked_at, Some(3_000));
    assert!(revoked.is_revoked());
    assert!(store.verify_api_key(&issued.key, 3_001).unwrap().is_none());
    assert_eq!(store.revoke_api_key(&issued.api_key.id, 4_000).unwrap().revoked_at, Some(3_000));
    assert_eq!(store.api_key(&issued.api_key.id).unwrap().unwrap().last_used_at, Some(2_000));
    assert!(matches!(store.revoke_api_key("missing", 4_000), Err(StoreError::NotFound { entity: "api_keys", .. })));
    assert!(store.api_key("missing").unwrap().is_none());
    assert!(matches!(store.create_api_key(NewApiKey { label: "x".into(), profile_id: None, scopes: vec![] }, 5_000), Err(StoreError::InvalidInput(_))));
    let second = store.create_api_key(NewApiKey { label: "ci".into(), profile_id: None, scopes: vec![ApiScope::Admin] }, 5_000).unwrap();
    assert_ne!(second.api_key.id, issued.api_key.id);
    assert_ne!(second.key, issued.key);
    assert_ne!(second.api_key.key_prefix, issued.api_key.key_prefix);
    assert_eq!(second.api_key.scopes, [ApiScope::Admin]);
    assert_eq!(second.api_key.profile_id, None);
}
}
