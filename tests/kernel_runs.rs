//! v2 runs 状态机集成测试：幂等创建复用、条件迁移、租约排他/过期接管、到期扫描、
//! checkpoint 校验、事件红包原子性与 `xxt.job-status/v1`。

macro_rules! tb { ($($t:tt)*) => { $($t)* }; }

tb! {
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Barrier};
use std::thread;

use rusqlite::Connection;
use serde_json::{json, Value};
use xxt::kernel::config::{NotifyConfig, WebhookConfig};
use xxt::kernel::error::{ErrorCode, KernelError};
use xxt::kernel::runs::{
    can_transition, canonical_json, has_valid_lease, input_digest, is_stale_running, lease_is_free,
    validate_checkpoint, wake_due, CreateRun, RunError, Runs, WaitRequest, WriteUnknownResolution,
    CHECKPOINT_MAX_BYTES, WORKER_HEARTBEAT_SECS, WORKER_LEASE_SECS,
};
use xxt::kernel::store::{
    NewProfile, OutboxState, Run, RunState as StoreRunState, Store, WaitingReason,
};
use xxt_core::contract::v2::events::{EventType, WaitingCause};
use xxt_core::contract::v2::manifest::PauseKind;
use xxt_core::contract::v2::{JobStatus, NextStep, RunKind, RunState};

static NEXT: AtomicU32 = AtomicU32::new(0);

struct TestDb {
    dir: PathBuf,
    path: PathBuf,
}

impl TestDb {
    fn new(tag: &str) -> Self {
        let dir = std::env::temp_dir().join(format!(
            "xxt-kernel-runs-test-{}-{}-{}",
            std::process::id(),
            tag,
            NEXT.fetch_add(1, Ordering::SeqCst)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        Self { path: dir.join("xxt.db"), dir }
    }
    fn open(&self) -> Store { Store::open(&self.path).unwrap() }
    fn raw(&self) -> Connection { Connection::open(&self.path).unwrap() }
}

impl Drop for TestDb {
    fn drop(&mut self) { let _ = std::fs::remove_dir_all(&self.dir); }
}

fn make_profile(store: &mut Store, phone: &str) -> i64 {
    store
        .create_profile(
            NewProfile {
                phone: phone.to_string(),
                name: "张三".to_string(),
                uid: format!("uid-{phone}"),
                fid: "fid-1".to_string(),
                cookie_blob_enc: b"COOKIE-SECRET".to_vec(),
            },
            1_000,
        )
        .unwrap()
        .id
}

fn notify_with_hooks() -> NotifyConfig {
    NotifyConfig {
        max_attempts: 3,
        webhooks: BTreeMap::from([(
            "hook".to_string(),
            WebhookConfig {
                url: "https://example.test/hook".to_string(),
                secret_file: None,
                secret_env: Some("XXT_TEST_WEBHOOK_SECRET".to_string()),
                events: EventType::ALL.to_vec(),
            },
        )]),
    }
}

fn create_req(profile_id: i64, kind: RunKind, digest: &str, checkpoint: &str) -> CreateRun {
    CreateRun {
        profile_id,
        kind,
        input_digest: digest.to_string(),
        checkpoint: checkpoint.to_string(),
    }
}

fn create(
    store: &mut Store,
    notify: &NotifyConfig,
    profile_id: i64,
    kind: RunKind,
    digest: &str,
    checkpoint: &str,
    now: i64,
) -> Result<xxt::kernel::runs::CreateOutcome, RunError> {
    Runs::new(store, notify).create_or_reuse(create_req(profile_id, kind, digest, checkpoint), now)
}

fn make_run(
    store: &mut Store, notify: &NotifyConfig, profile_id: i64, kind: RunKind, digest: &str,
    checkpoint: &str, now: i64,
) -> Run {
    create(store, notify, profile_id, kind, digest, checkpoint, now).unwrap().run
}

fn kernel(err: RunError) -> KernelError { KernelError::from(err) }
fn code(err: RunError) -> ErrorCode { kernel(err).code() }
fn assert_conflict(err: RunError) {
    let k = kernel(err);
    assert_eq!((k.code(), k.http_status()), (ErrorCode::Conflict, 409));
}

#[test]
fn create_reuses_active_and_allows_new_after_terminal() {
    let db = TestDb::new("idempotent");
    let mut store = db.open();
    let notify = NotifyConfig::default();
    let p1 = make_profile(&mut store, "13800000001");
    let p2 = make_profile(&mut store, "13800000002");

    let first = create(&mut store, &notify, p1, RunKind::Study, "digest-a", r#"{"phase":"start"}"#, 100).unwrap();
    assert!(first.created);
    assert_eq!((first.run.state, first.run.attempts), (StoreRunState::Running, 0));
    assert!(first.run.lease_owner.is_none());
    assert!(first.run.id.starts_with("run_") && first.run.id.len() >= 32);
    assert!(first.run.id.chars().all(|ch| ch.is_ascii_alphanumeric() || ch == '_' || ch == '-'));

    let reused = create(&mut store, &notify, p1, RunKind::Study, "digest-a", r#"{"phase":"ignored"}"#, 101).unwrap();
    assert!(!reused.created);
    assert_eq!((reused.run.id.as_str(), reused.run.checkpoint.as_str(), reused.run.created_at, reused.run.updated_at), (first.run.id.as_str(), r#"{"phase":"start"}"#, 100, 100));

    for (kind, digest, profile, now) in [
        (RunKind::Submit, "digest-a", p1, 102),
        (RunKind::Materialize, "digest-a", p1, 103),
        (RunKind::Study, "digest-b", p1, 104),
        (RunKind::Study, "digest-a", p2, 105),
    ] {
        let made = create(&mut store, &notify, profile, kind, digest, "{}", now).unwrap();
        assert!(made.created);
        assert_ne!(made.run.id, first.run.id);
    }

    {
        let mut runs = Runs::new(&mut store, &notify);
        runs.acquire_worker_lease(&first.run.id, "worker-1", 100).unwrap();
        runs.complete(&first.run.id, "worker-1", None, None, 101).unwrap();
    }
    let after_done = create(&mut store, &notify, p1, RunKind::Study, "digest-a", "{}", 106).unwrap();
    assert!(after_done.created);
    assert_ne!(after_done.run.id, first.run.id);
    {
        let mut runs = Runs::new(&mut store, &notify);
        runs.acquire_worker_lease(&after_done.run.id, "worker-2", 100).unwrap();
        runs.fail(&after_done.run.id, Some("worker-2"), None, 107).unwrap();
    }
    let after_failed = create(&mut store, &notify, p1, RunKind::Study, "digest-a", "{}", 108).unwrap();
    assert!(after_failed.created);
    assert_ne!(after_failed.run.id, after_done.run.id);
    assert_eq!(after_failed.run.attempts, 0);
    Runs::new(&mut store, &notify).cancel(&after_failed.run.id, None, None, 109).unwrap();
    let after_cancel = create(&mut store, &notify, p1, RunKind::Study, "digest-a", "{}", 110).unwrap();
    assert!(after_cancel.created);
    assert_ne!(after_cancel.run.id, after_failed.run.id);

    let missing = kernel(create(&mut store, &notify, 999_999, RunKind::Study, "digest-x", "{}", 111).unwrap_err());
    assert_eq!((missing.code(), missing.http_status()), (ErrorCode::NotFound, 404));
    let empty = kernel(create(&mut store, &notify, p1, RunKind::Study, "  ", "{}", 112).unwrap_err());
    assert_eq!((empty.code(), empty.http_status()), (ErrorCode::InvalidArgs, 400));
}

#[test]
fn digest_and_checkpoint_helpers_are_stable() {
    let a: Value = serde_json::from_str(r#"{"b":[2,{"z":1,"a":2}],"a":1}"#).unwrap();
    let b: Value = serde_json::from_str(r#"{"a":1,"b":[2,{"a":2,"z":1}]}"#).unwrap();
    assert_eq!(canonical_json(&a).unwrap(), r#"{"a":1,"b":[2,{"a":2,"z":1}]}"#);
    let da = input_digest(&a).unwrap();
    assert_eq!(da, input_digest(&b).unwrap());
    assert_eq!(da.len(), 64);
    assert!(da.chars().all(|ch| ch.is_ascii_hexdigit()));
    assert_ne!(da, input_digest(&json!({"a":2})).unwrap());

    let parsed = validate_checkpoint(r#"{"phase":"quiz","blob":{"opaque":"DO-NOT-LEAK"}}"#).unwrap();
    assert_eq!(parsed["blob"]["opaque"], "DO-NOT-LEAK");
    let huge = format!("\"{}\"", "x".repeat(CHECKPOINT_MAX_BYTES));
    for (checkpoint, secret) in [
        ("not-json".to_string(), None),
        (huge, None),
        (r#"{"nested":[{"Password":"TOPSECRET-VALUE"}]}"#.to_string(), Some("TOPSECRET-VALUE")),
    ] {
        let k = kernel(validate_checkpoint(&checkpoint).unwrap_err());
        assert_eq!((k.code(), k.http_status()), (ErrorCode::ValidationFailed, 422));
        if let Some(secret) = secret {
            assert!(!k.message().contains(secret));
        }
    }
}

#[test]
fn concurrent_create_same_digest_yields_one_run() {
    let db = TestDb::new("concurrent-create");
    let p;
    {
        let mut store = db.open();
        p = make_profile(&mut store, "13800000010");
    }
    let threads = 8usize;
    let barrier = Arc::new(Barrier::new(threads));
    let handles: Vec<_> = (0..threads)
        .map(|_| {
            let (path, barrier) = (db.path.clone(), Arc::clone(&barrier));
            thread::spawn(move || {
                let mut store = Store::open(path).unwrap();
                let notify = NotifyConfig::default();
                let mut runs = Runs::new(&mut store, &notify);
                barrier.wait();
                runs.create_or_reuse(create_req(p, RunKind::Study, "same-digest", r#"{"n":1}"#), 1_000)
                    .map(|outcome| (outcome.created, outcome.run.id))
            })
        })
        .collect();
    let mut created_count = 0;
    let mut ids = Vec::new();
    for handle in handles {
        let (created, id) = handle.join().unwrap().expect("并发创建都应成功");
        created_count += usize::from(created);
        ids.push(id);
    }
    assert_eq!(created_count, 1, "同一 digest 只能有一次真正插入");
    assert_eq!(ids.len(), threads);
    assert!(ids.iter().all(|id| id == &ids[0]));
    let count: i64 = db.raw().query_row(
        "SELECT COUNT(*) FROM runs WHERE profile_id = ?1 AND kind = 'study' AND input_digest = 'same-digest'",
        [p],
        |row| row.get(0),
    ).unwrap();
    assert_eq!(count, 1);
}

#[test]
fn waiting_resume_complete_and_terminal_rules() {
    let db = TestDb::new("transitions");
    let mut store = db.open();
    let notify = NotifyConfig::default();
    let p = make_profile(&mut store, "13800000020");
    let run = make_run(&mut store, &notify, p, RunKind::Study, "digest-main", r#"{"phase":"start"}"#, 1_000);
    {
        let mut runs = Runs::new(&mut store, &notify);
        assert_conflict(runs.wait(WaitRequest::new(&run.id, "w1", PauseKind::Rate).with_not_before(2_000), 1_000).unwrap_err());
        runs.acquire_worker_lease(&run.id, "w1", 1_000).unwrap();
        for req in [
            WaitRequest::new(&run.id, "w1", PauseKind::Rate),
            WaitRequest::new(&run.id, "w1", PauseKind::Window),
            WaitRequest::new(&run.id, "w1", PauseKind::Answer).with_not_before(2_000),
            WaitRequest::new(&run.id, "w1", PauseKind::Manual).with_not_before(2_000),
            WaitRequest::new(&run.id, "w1", PauseKind::Auth).with_not_before(2_000),
        ] {
            assert_eq!(code(runs.wait(req, 1_000).unwrap_err()), ErrorCode::InvalidArgs);
        }

        let waiting = runs.wait(WaitRequest::new(&run.id, "w1", PauseKind::Rate).with_not_before(2_000).with_checkpoint(r#"{"phase":"rate-wait"}"#), 1_000).unwrap();
        assert_eq!((waiting.state, waiting.waiting_reason, waiting.not_before, waiting.checkpoint.as_str()), (StoreRunState::Waiting, Some(WaitingReason::Rate), Some(2_000), r#"{"phase":"rate-wait"}"#));
        assert!(waiting.lease_owner.is_none() && waiting.lease_until.is_none());
        assert_eq!(code(runs.wait(WaitRequest::new(&run.id, "w1", PauseKind::Manual), 1_001).unwrap_err()), ErrorCode::Conflict);
        assert_eq!(code(runs.complete(&run.id, "w1", None, None, 1_001).unwrap_err()), ErrorCode::Conflict);

        let k = kernel(runs.resume_waiting(&run.id, "w2", 15, 1_999).unwrap_err());
        assert_eq!((k.code(), k.http_status(), k.retry_after_s()), (ErrorCode::Conflict, 409, Some(1)));
        assert_eq!(runs.get(&run.id).unwrap().state, StoreRunState::Waiting);

        let resumed = runs.resume_waiting(&run.id, "w2", 15, 2_000).unwrap();
        assert_eq!((resumed.state, resumed.waiting_reason, resumed.not_before, resumed.lease_owner.as_deref(), resumed.lease_until), (StoreRunState::Running, None, None, Some("w2"), Some(2_015)));
        assert_eq!(code(runs.complete(&run.id, "w1", None, None, 2_001).unwrap_err()), ErrorCode::Conflict);
        assert_eq!(runs.get(&run.id).unwrap().lease_owner.as_deref(), Some("w2"));

        let done = runs.complete(&run.id, "w2", Some(json!({"manifest": "ok"})), Some(NextStep::Retry { after_s: 2 }), 2_002).unwrap();
        assert_eq!(done.state, StoreRunState::Done);
        assert_eq!(done.result.as_deref(), Some(r#"{"manifest":"ok"}"#));
        assert!(done.lease_owner.is_none());
        assert_eq!(done.attempts, 0);

        for err in [
            runs.acquire_worker_lease(&run.id, "w3", 2_003).unwrap_err(),
            runs.fail(&run.id, Some("w2"), None, 2_003).unwrap_err(),
            runs.cancel(&run.id, None, None, 2_003).unwrap_err(),
            runs.mark_dead(&run.id, None, 2_003).unwrap_err(),
            runs.reconcile_failed_write_unknown(&run.id, WriteUnknownResolution::StillFailed, 2_003).unwrap_err(),
        ] {
            assert_eq!(code(err), ErrorCode::Conflict);
        }
    }

    let run2 = make_run(&mut store, &notify, p, RunKind::Study, "digest-fail", "{}", 3_000);
    {
        let mut runs = Runs::new(&mut store, &notify);
        runs.acquire_worker_lease(&run2.id, "w1", 3_000).unwrap();
        let failed = runs.fail(&run2.id, Some("w1"), None, 3_001).unwrap();
        assert_eq!((failed.state, failed.attempts), (StoreRunState::Failed, 1));
        assert!(failed.lease_owner.is_none());
        let dead = runs.mark_dead(&run2.id, None, 3_002).unwrap();
        assert_eq!((dead.state, dead.attempts), (StoreRunState::Dead, 1));
        assert_eq!(code(runs.acquire_worker_lease(&run2.id, "w2", 3_003).unwrap_err()), ErrorCode::Conflict);
    }
    let run3 = make_run(&mut store, &notify, p, RunKind::Study, "digest-wait-fail", "{}", 4_000);
    {
        let mut runs = Runs::new(&mut store, &notify);
        runs.acquire_worker_lease(&run3.id, "w1", 4_000).unwrap();
        runs.wait(WaitRequest::new(&run3.id, "w1", PauseKind::Manual), 4_001).unwrap();
        let failed = runs.fail(&run3.id, None, None, 4_002).unwrap();
        assert_eq!((failed.state, failed.attempts), (StoreRunState::Failed, 1));
    }
    let run4 = make_run(&mut store, &notify, p, RunKind::Study, "digest-answer", "{}", 5_000);
    {
        let mut runs = Runs::new(&mut store, &notify);
        runs.acquire_worker_lease(&run4.id, "w1", 5_000).unwrap();
        runs.wait(WaitRequest::new(&run4.id, "w1", PauseKind::Answer), 5_001).unwrap();
        assert_eq!(code(runs.resume_waiting(&run4.id, "w2", 15, 5_002).unwrap_err()), ErrorCode::Conflict);
        runs.acquire_lease(&run4.id, "claim:abc", 600, 5_002).unwrap();
        assert_eq!(code(runs.fail(&run4.id, None, None, 5_003).unwrap_err()), ErrorCode::Conflict);
        assert_eq!(code(runs.fail(&run4.id, Some("wrong"), None, 5_003).unwrap_err()), ErrorCode::Conflict);
        let failed = runs.fail(&run4.id, Some("claim:abc"), None, 5_004).unwrap();
        assert_eq!(failed.state, StoreRunState::Failed);
        assert!(failed.lease_owner.is_none());
    }
    let run5 = make_run(&mut store, &notify, p, RunKind::Study, "digest-cancel-wait", "{}", 6_000);
    {
        let mut runs = Runs::new(&mut store, &notify);
        runs.acquire_worker_lease(&run5.id, "w1", 6_000).unwrap();
        runs.wait(WaitRequest::new(&run5.id, "w1", PauseKind::Captcha).with_not_before(9_000), 6_001).unwrap();
        let cancelled = runs.cancel(&run5.id, None, None, 6_002).unwrap();
        assert_eq!((cancelled.state, cancelled.waiting_reason, cancelled.not_before), (StoreRunState::Cancelled, None, None));
        assert!(cancelled.lease_owner.is_none());
    }

    assert!(can_transition(RunState::Running, RunState::Waiting));
    assert!(can_transition(RunState::Running, RunState::Done));
    assert!(can_transition(RunState::Waiting, RunState::Running));
    assert!(can_transition(RunState::Failed, RunState::Dead));
    assert!(!can_transition(RunState::Waiting, RunState::Done));
    assert!(!can_transition(RunState::Running, RunState::Dead));
    assert!(!can_transition(RunState::Failed, RunState::Done));
    for terminal in [RunState::Done, RunState::Dead, RunState::Cancelled, RunState::Failed] {
        for to in RunState::ALL {
            if terminal == RunState::Failed && to == RunState::Dead {
                continue;
            }
            assert!(!can_transition(terminal, to), "{terminal:?} 不应能普通迁移到 {to:?}");
        }
    }
}

#[test]
fn failed_write_unknown_reconcile_paths() {
    let db = TestDb::new("reconcile");
    let mut store = db.open();
    let notify = notify_with_hooks();
    let p = make_profile(&mut store, "13800000030");
    let run = make_run(&mut store, &notify, p, RunKind::Study, "digest-still", r#"{"phase":"write-unknown"}"#, 7_000);
    {
        let mut runs = Runs::new(&mut store, &notify);
        runs.acquire_worker_lease(&run.id, "w1", 7_000).unwrap();
        runs.fail(&run.id, Some("w1"), None, 7_001).unwrap();
        let unchanged = runs.reconcile_failed_write_unknown(&run.id, WriteUnknownResolution::StillFailed, 7_002).unwrap();
        assert_eq!((unchanged.state, unchanged.updated_at, unchanged.checkpoint.as_str()), (StoreRunState::Failed, 7_001, r#"{"phase":"write-unknown"}"#));
    }
    let seq_before = store.latest_event_seq(p).unwrap();
    assert_eq!(store.events_after(p, 0, Some(&run.id), 10).unwrap().len(), 1);

    {
        let mut runs = Runs::new(&mut store, &notify);
        let waiting = runs.reconcile_failed_write_unknown(&run.id, WriteUnknownResolution::WaitingAnswer { checkpoint: None, cause: None }, 7_003).unwrap();
        assert_eq!((waiting.state, waiting.waiting_reason, waiting.not_before, waiting.attempts, waiting.checkpoint.as_str()), (StoreRunState::Waiting, Some(WaitingReason::Answer), None, 1, r#"{"phase":"write-unknown"}"#));
        assert!(waiting.lease_owner.is_none());
        assert_conflict(runs.reconcile_failed_write_unknown(&run.id, WriteUnknownResolution::StillFailed, 7_004).unwrap_err());
    }
    let events = store.events_after(p, 0, Some(&run.id), 10).unwrap();
    assert_eq!(events.len() as i64, seq_before + 1);
    assert_eq!(serde_json::from_str::<Value>(&events.last().unwrap().payload).unwrap(), json!({"reason":"answer","cause":"reconciled"}));

    let run_done = make_run(&mut store, &notify, p, RunKind::Submit, "digest-reconcile-done", "{}", 8_000);
    let run_rejected = make_run(&mut store, &notify, p, RunKind::Submit, "digest-reconcile-rejected", "{}", 8_100);
    {
        let mut runs = Runs::new(&mut store, &notify);
        runs.acquire_worker_lease(&run_done.id, "w1", 8_000).unwrap();
        runs.fail(&run_done.id, Some("w1"), None, 8_001).unwrap();
        assert_conflict(runs.reconcile_failed_write_unknown(&run_rejected.id, WriteUnknownResolution::StillFailed, 8_101).unwrap_err());
        let done = runs.reconcile_failed_write_unknown(&run_done.id, WriteUnknownResolution::Done { result: Some(json!({"confirmed": true})), next: None }, 8_002).unwrap();
        assert_eq!((done.state, done.attempts, done.result.as_deref()), (StoreRunState::Done, 1, Some(r#"{"confirmed":true}"#)));
    }
    let run_rejected = {
        let mut runs = Runs::new(&mut store, &notify);
        runs.acquire_worker_lease(&run_rejected.id, "w2", 8_100).unwrap();
        runs.fail(&run_rejected.id, Some("w2"), None, 8_101).unwrap();
        let err = runs.reconcile_failed_write_unknown(&run_rejected.id, WriteUnknownResolution::WaitingAnswer { checkpoint: Some(r#"{"password":"SECRET"}"#.to_string()), cause: None }, 8_102).unwrap_err();
        assert_eq!(code(err), ErrorCode::ValidationFailed);
        assert_eq!(runs.get(&run_rejected.id).unwrap().state, StoreRunState::Failed);
        runs.reconcile_failed_write_unknown(&run_rejected.id, WriteUnknownResolution::WaitingAnswer { checkpoint: Some(r#"{"phase":"retry"}"#.to_string()), cause: Some(WaitingCause::Rejected) }, 8_103).unwrap()
    };
    assert_eq!((run_rejected.state, run_rejected.checkpoint.as_str()), (StoreRunState::Waiting, r#"{"phase":"retry"}"#));
    let last = store.events_after(p, 0, Some(&run_rejected.id), 10).unwrap().pop().unwrap();
    assert_eq!(serde_json::from_str::<Value>(&last.payload).unwrap(), json!({"reason":"answer","cause":"rejected"}));
}

#[test]
fn lease_is_exclusive_expires_and_can_be_taken_over() {
    let db = TestDb::new("leases");
    let mut store = db.open();
    let notify = NotifyConfig::default();
    let p = make_profile(&mut store, "13800000040");
    let run = make_run(&mut store, &notify, p, RunKind::Study, "digest-lease", "{}", 1_000);
    {
        let mut runs = Runs::new(&mut store, &notify);
        let leased = runs.acquire_worker_lease(&run.id, "w1", 1_000).unwrap();
        assert_eq!((leased.lease_owner.as_deref(), leased.lease_until, leased.updated_at), (Some("w1"), Some(1_000 + WORKER_LEASE_SECS), 1_000));
        assert_conflict(runs.acquire_worker_lease(&run.id, "w2", 1_001).unwrap_err());
        assert_eq!((WORKER_LEASE_SECS, WORKER_HEARTBEAT_SECS), (15, 5));
        let renewed = runs.heartbeat(&run.id, "w1", 1_005).unwrap();
        assert_eq!((renewed.lease_until, renewed.lease_owner.as_deref()), (Some(1_005 + WORKER_LEASE_SECS), Some("w1")));
        for err in [
            runs.heartbeat(&run.id, "w2", 1_006).unwrap_err(),
            runs.release_lease(&run.id, "w2", 1_006).unwrap_err(),
            runs.update_checkpoint(&run.id, "w2", r#"{"x":1}"#, 1_006).unwrap_err(),
        ] {
            assert_conflict(err);
        }
        let updated = runs.update_checkpoint(&run.id, "w1", r#"{"step":2}"#, 1_007).unwrap();
        assert_eq!((updated.checkpoint.as_str(), updated.updated_at), (r#"{"step":2}"#, 1_007));
        assert!(lease_is_free(&runs.get(&run.id).unwrap(), 1_020));
        let taken = runs.acquire_worker_lease(&run.id, "w2", 1_020).unwrap();
        assert_eq!((taken.lease_owner.as_deref(), taken.lease_until), (Some("w2"), Some(1_035)));
        for err in [
            runs.heartbeat(&run.id, "w1", 1_020).unwrap_err(),
            runs.release_lease(&run.id, "w1", 1_020).unwrap_err(),
            runs.update_checkpoint(&run.id, "w1", r#"{"stale":true}"#, 1_020).unwrap_err(),
        ] {
            assert_eq!(code(err), ErrorCode::Conflict);
        }
        assert_eq!(runs.get(&run.id).unwrap().checkpoint, r#"{"step":2}"#);
        assert_conflict(runs.heartbeat(&run.id, "w2", 1_035).unwrap_err());
        let taken2 = runs.takeover_expired_lease(&run.id, "w3", WORKER_LEASE_SECS, 1_035).unwrap();
        assert_eq!((taken2.lease_owner.as_deref(), taken2.lease_until), (Some("w3"), Some(1_050)));
        let released = runs.release_lease(&run.id, "w3", 1_036).unwrap();
        assert!(released.lease_owner.is_none() && released.lease_until.is_none());
        assert_eq!(code(runs.release_lease(&run.id, "w3", 1_037).unwrap_err()), ErrorCode::Conflict);
        let taken3 = runs.acquire_worker_lease(&run.id, "w4", 1_037).unwrap();
        assert_eq!(taken3.lease_owner.as_deref(), Some("w4"));
        assert!(has_valid_lease(&taken3, "w4", 1_051));
        assert!(!has_valid_lease(&taken3, "w4", 1_052));
    }
    let waiting_run = make_run(&mut store, &notify, p, RunKind::Study, "digest-claim", "{}", 2_000);
    {
        let mut runs = Runs::new(&mut store, &notify);
        runs.acquire_worker_lease(&waiting_run.id, "w1", 2_000).unwrap();
        runs.wait(WaitRequest::new(&waiting_run.id, "w1", PauseKind::Answer), 2_001).unwrap();
        let claim = runs.acquire_lease(&waiting_run.id, "claim:abc", 600, 2_002).unwrap();
        assert_eq!((claim.state, claim.lease_owner.as_deref(), claim.lease_until), (StoreRunState::Waiting, Some("claim:abc"), Some(2_602)));
        assert_eq!(code(runs.resume_waiting(&waiting_run.id, "w2", 15, 2_003).unwrap_err()), ErrorCode::Conflict);
        let hb = runs.renew_lease(&waiting_run.id, "claim:abc", 600, 2_007).unwrap();
        assert_eq!(hb.lease_until, Some(2_607));
        runs.release_lease(&waiting_run.id, "claim:abc", 2_008).unwrap();
    }
}

#[test]
fn concurrent_acquire_and_transition_have_single_winner() {
    let db = TestDb::new("concurrent-lease");
    let p;
    let run_id;
    {
        let mut store = db.open();
        p = make_profile(&mut store, "13800000050");
        run_id = make_run(&mut store, &NotifyConfig::default(), p, RunKind::Study, "digest-race", "{}", 1_000).id;
    }
    let threads = 8usize;
    let barrier = Arc::new(Barrier::new(threads));
    let handles: Vec<_> = (0..threads)
        .map(|index| {
            let (path, barrier, run_id) = (db.path.clone(), Arc::clone(&barrier), run_id.clone());
            thread::spawn(move || {
                let mut store = Store::open(path).unwrap();
                let notify = NotifyConfig::default();
                let mut runs = Runs::new(&mut store, &notify);
                let owner = format!("owner-{index}");
                barrier.wait();
                runs.acquire_lease(&run_id, &owner, 15, 2_000).map(|_| owner).map_err(KernelError::from)
            })
        })
        .collect();
    let mut winners = Vec::new();
    for handle in handles {
        match handle.join().unwrap() {
            Ok(owner) => winners.push(owner),
            Err(err) => assert_eq!((err.code(), err.http_status()), (ErrorCode::Conflict, 409)),
        }
    }
    assert_eq!(winners.len(), 1, "只能有一个并发 owner 拿到租约");
    {
        let store = db.open();
        let run = store.run(&run_id).unwrap().unwrap();
        assert_eq!((run.lease_owner.as_deref(), run.lease_until), (Some(winners[0].as_str()), Some(2_015)));
    }

    let barrier = Arc::new(Barrier::new(2));
    let winner = winners[0].clone();
    let handles: Vec<_> = (0..2)
        .map(|index| {
            let (path, barrier, run_id, winner) = (db.path.clone(), Arc::clone(&barrier), run_id.clone(), winner.clone());
            thread::spawn(move || {
                let mut store = Store::open(path).unwrap();
                let notify = NotifyConfig::default();
                let mut runs = Runs::new(&mut store, &notify);
                barrier.wait();
                runs.complete(&run_id, &winner, Some(json!({ "winner": index })), None, 2_001).map(|_| index).map_err(KernelError::from)
            })
        })
        .collect();
    let mut completed = Vec::new();
    for handle in handles {
        match handle.join().unwrap() {
            Ok(index) => completed.push(index),
            Err(err) => assert_eq!(err.code(), ErrorCode::Conflict),
        }
    }
    assert_eq!(completed.len(), 1);
    {
        let store = db.open();
        let run = store.run(&run_id).unwrap().unwrap();
        assert_eq!((run.state, run.result.as_deref()), (StoreRunState::Done, Some(format!(r#"{{"winner":{}}}"#, completed[0]).as_str())));
        let done_events = store.events_after(p, 0, Some(&run_id), 10).unwrap().into_iter().filter(|event| event.event_type == "run.done").count();
        assert_eq!(done_events, 1);
    }
}

#[test]
fn due_scanning_and_wake_rules_exclude_manual_reasons() {
    let db = TestDb::new("due");
    let mut store = db.open();
    let notify = NotifyConfig::default();
    let p1 = make_profile(&mut store, "13800000060");
    let p2 = make_profile(&mut store, "13800000061");
    let create_wait = |store: &mut Store, profile_id: i64, digest: &str, reason: PauseKind, not_before: Option<i64>, now: i64| -> Run {
        let mut runs = Runs::new(store, &notify);
        let run = runs.create_or_reuse(create_req(profile_id, RunKind::Study, digest, "{}"), now).unwrap().run;
        runs.acquire_worker_lease(&run.id, "w", now).unwrap();
        let mut req = WaitRequest::new(&run.id, "w", reason);
        if let Some(not_before) = not_before { req = req.with_not_before(not_before); }
        runs.wait(req, now).unwrap()
    };
    let rate = create_wait(&mut store, p1, "d-rate", PauseKind::Rate, Some(2_000), 1_000);
    let window = create_wait(&mut store, p1, "d-window", PauseKind::Window, Some(3_000), 1_000);
    let captcha_future = create_wait(&mut store, p1, "d-captcha-future", PauseKind::Captcha, Some(2_500), 1_000);
    let captcha_now = create_wait(&mut store, p1, "d-captcha-now", PauseKind::Captcha, None, 1_000);
    let manual = create_wait(&mut store, p1, "d-manual", PauseKind::Manual, None, 1_000);
    let auth = create_wait(&mut store, p1, "d-auth", PauseKind::Auth, None, 1_000);
    let answer = create_wait(&mut store, p1, "d-answer", PauseKind::Answer, None, 1_000);
    let p2_rate = create_wait(&mut store, p2, "d-rate", PauseKind::Rate, Some(2_000), 1_000);
    let stale_now = make_run(&mut store, &notify, p1, RunKind::Submit, "d-stale-now", "{}", 1_100);
    let stale_lease = make_run(&mut store, &notify, p1, RunKind::Submit, "d-stale-lease", "{}", 1_101);
    let stale_lease = Runs::new(&mut store, &notify).acquire_worker_lease(&stale_lease.id, "w", 1_101).unwrap();
    {
        let runs = Runs::new(&mut store, &notify);
        let ids = |runs: &[Run]| -> Vec<String> { runs.iter().map(|run| run.id.clone()).collect() };
        assert_eq!(ids(&runs.due_waiting_runs(None, 1_999).unwrap()), vec![captcha_now.id.clone()]);
        let due_2000 = ids(&runs.due_waiting_runs(None, 2_000).unwrap());
        assert_eq!(due_2000.len(), 3);
        for id in [&rate.id, &p2_rate.id, &captcha_now.id] { assert!(due_2000.contains(id)); }
        for id in [&manual.id, &auth.id, &answer.id] { assert!(!due_2000.contains(id)); }
        let due_p1 = ids(&runs.due_waiting_runs(Some(p1), 2_000).unwrap());
        assert!(due_p1.contains(&rate.id) && !due_p1.contains(&p2_rate.id));
        let due_2500 = ids(&runs.due_waiting_runs(Some(p1), 2_500).unwrap());
        assert!(due_2500.contains(&rate.id) && due_2500.contains(&captcha_future.id) && !due_2500.contains(&window.id));
        assert!(ids(&runs.due_waiting_runs(Some(p1), 3_000).unwrap()).contains(&window.id));

        assert!(!wake_due(&rate, 1_999) && wake_due(&rate, 2_000));
        assert!(wake_due(&captcha_now, 1_000) && !wake_due(&captcha_future, 2_499) && wake_due(&captcha_future, 2_500));
        assert!(!wake_due(&manual, 9_999) && !wake_due(&auth, 9_999) && !wake_due(&answer, 9_999));
        assert_eq!(ids(&runs.stale_running_runs(None, 1_100).unwrap()), vec![stale_now.id.clone()]);
        let stale_1116 = ids(&runs.stale_running_runs(Some(p1), 1_116).unwrap());
        assert!(stale_1116.contains(&stale_now.id) && stale_1116.contains(&stale_lease.id));
        assert!(is_stale_running(&stale_now, 1_100) && !is_stale_running(&stale_lease, 1_115) && is_stale_running(&stale_lease, 1_116) && !is_stale_running(&rate, 9_999));
        let active = ids(&runs.active_runs(p1).unwrap());
        assert!(active.contains(&rate.id) && active.contains(&stale_now.id));
        let waiting_only = ids(&runs.list_runs(p1, Some(RunState::Waiting)).unwrap());
        assert!(waiting_only.contains(&answer.id) && !waiting_only.contains(&stale_now.id));
        assert_eq!(runs.recent_runs(p1, 1).unwrap().len(), 1);
        assert_eq!(code(runs.recent_runs(p1, 0).unwrap_err()), ErrorCode::InvalidArgs);
    }
    {
        let mut runs = Runs::new(&mut store, &notify);
        let resumed = runs.resume_waiting(&rate.id, "w-resume", 15, 2_000).unwrap();
        assert_eq!((resumed.state, resumed.lease_owner.as_deref()), (StoreRunState::Running, Some("w-resume")));
        assert_conflict(runs.resume_waiting(&rate.id, "other", 15, 2_001).unwrap_err());
    }
}

#[test]
fn job_status_is_complete_and_never_exposes_checkpoint_content() {
    let db = TestDb::new("status");
    let mut store = db.open();
    let notify = notify_with_hooks();
    let p = make_profile(&mut store, "13800000070");
    let other = make_profile(&mut store, "13800000071");
    let checkpoint = r#"{"phase":"quiz","blob":{"opaque":"DO-NOT-LEAK-42"},"count":3}"#;
    let run = make_run(&mut store, &notify, p, RunKind::Materialize, "digest-status", checkpoint, 1_000);
    {
        let mut runs = Runs::new(&mut store, &notify);
        let initial = runs.job_status(p, &run.id).unwrap();
        assert_eq!((initial.run_id.as_str(), initial.kind, initial.state), (run.id.as_str(), RunKind::Materialize, RunState::Running));
        assert_eq!((initial.waiting_reason, initial.not_before, initial.result.clone(), initial.attempts, initial.events_cursor), (None, None, None, 0, 0));
        assert_eq!((initial.progress.bytes, initial.created_at, initial.updated_at), (checkpoint.len() as u64, 1_000, 1_000));
        let value = serde_json::to_value(&initial).unwrap();
        assert_eq!(value["schema_version"], "xxt.job-status/v1");
        for key in ["run_id", "kind", "state", "progress", "attempts", "events_cursor", "created_at", "updated_at"] {
            assert!(value.get(key).is_some(), "JobStatus 缺字段 {key}");
        }
        for key in ["waiting_reason", "not_before", "result"] { assert!(value.get(key).is_none()); }
        let text = serde_json::to_string(&initial).unwrap();
        for leaked in ["DO-NOT-LEAK-42", "opaque", "phase", "count"] { assert!(!text.contains(leaked)); }
        assert_eq!(serde_json::from_value::<JobStatus>(value).unwrap(), initial);
        assert_eq!(kernel(runs.job_status(other, &run.id).unwrap_err()).http_status(), 404);

        runs.acquire_worker_lease(&run.id, "w1", 1_000).unwrap();
        let waiting = runs.wait(WaitRequest::new(&run.id, "w1", PauseKind::Window).with_not_before(2_500), 1_001).unwrap();
        let status_waiting = runs.job_status(p, &waiting.id).unwrap();
        assert_eq!((status_waiting.state, status_waiting.waiting_reason, status_waiting.not_before, status_waiting.events_cursor), (RunState::Waiting, Some(PauseKind::Window), Some(2_500), 1));
        assert_eq!((status_waiting.progress.bytes, status_waiting.updated_at), (checkpoint.len() as u64, 1_001));
        let value = serde_json::to_value(&status_waiting).unwrap();
        assert_eq!((value["waiting_reason"].as_str(), value["not_before"].as_i64()), (Some("window"), Some(2_500)));
        assert!(!serde_json::to_string(&value).unwrap().contains("DO-NOT-LEAK-42"));

        runs.resume_waiting(&run.id, "w2", 15, 2_500).unwrap();
        runs.complete(&run.id, "w2", Some(json!({"manifest":"xxt.manifest/v1","answer":42})), None, 2_501).unwrap();
        let done = runs.job_status(p, &run.id).unwrap();
        assert_eq!((done.state, done.waiting_reason, done.not_before, done.result.clone(), done.events_cursor, done.attempts), (RunState::Done, None, None, Some(json!({"manifest":"xxt.manifest/v1","answer":42})), 2, 0));
        assert!(!serde_json::to_string(&done).unwrap().contains("DO-NOT-LEAK-42"));
    }
    {
        let runs = Runs::new(&mut store, &notify);
        let value = runs.read_checkpoint(&run.id).unwrap();
        assert_eq!(value["blob"]["opaque"], "DO-NOT-LEAK-42");
        assert_eq!(kernel(runs.read_checkpoint("run_missing").unwrap_err()).http_status(), 404);
    }
    db.raw().execute("UPDATE runs SET checkpoint = 'broken-json' WHERE id = ?1", [&run.id]).unwrap();
    let k = kernel(Runs::new(&mut store, &notify).read_checkpoint(&run.id).unwrap_err());
    assert_eq!((k.code(), k.http_status()), (ErrorCode::ValidationFailed, 422));
}

#[test]
fn events_cursor_outbox_and_transaction_rollback() {
    let db = TestDb::new("events");
    let p1;
    let p2;
    let run_a;
    {
        let mut store = db.open();
        p1 = make_profile(&mut store, "13800000080");
        p2 = make_profile(&mut store, "13800000081");
        let notify = notify_with_hooks();
        let mut runs = Runs::new(&mut store, &notify);
        let run = runs.create_or_reuse(create_req(p1, RunKind::Study, "digest-events", "{}"), 1_000).unwrap().run;
        assert_eq!(runs.job_status(p1, &run.id).unwrap().events_cursor, 0);
        run_a = run;
    }
    {
        let mut store = db.open();
        let notify = notify_with_hooks();
        let mut runs = Runs::new(&mut store, &notify);
        runs.acquire_worker_lease(&run_a.id, "w1", 1_000).unwrap();
        let waiting = runs.wait(WaitRequest::new(&run_a.id, "w1", PauseKind::Rate).with_not_before(5_000), 1_001).unwrap();
        assert_eq!(waiting.state, StoreRunState::Waiting);
        assert_eq!(runs.job_status(p1, &waiting.id).unwrap().events_cursor, 1);
        let run_b = runs.create_or_reuse(create_req(p2, RunKind::Study, "digest-events-b", "{}"), 1_100).unwrap().run;
        runs.acquire_worker_lease(&run_b.id, "wb", 1_100).unwrap();
        runs.wait(WaitRequest::new(&run_b.id, "wb", PauseKind::Rate).with_not_before(4_000), 1_101).unwrap();
        assert_eq!(runs.job_status(p1, &run_a.id).unwrap().events_cursor, 1);
        assert_eq!(runs.job_status(p2, &run_b.id).unwrap().events_cursor, 2);
    }
    {
        let mut store = db.open();
        let notify = notify_with_hooks();
        let mut runs = Runs::new(&mut store, &notify);
        assert_conflict(runs.wait(WaitRequest::new(&run_a.id, "wrong", PauseKind::Manual), 1_200).unwrap_err());
        assert_eq!(runs.job_status(p1, &run_a.id).unwrap().events_cursor, 1);
        assert_eq!(runs.get(&run_a.id).unwrap().state, StoreRunState::Waiting);
        runs.resume_waiting(&run_a.id, "w1", 15, 5_000).unwrap();
        let done = runs.complete(&run_a.id, "w1", Some(json!({"ok":true})), Some(NextStep::Fix { hint: "done".to_string() }), 5_001).unwrap();
        assert_eq!(done.state, StoreRunState::Done);
        let status = runs.job_status(p1, &run_a.id).unwrap();
        assert_eq!((status.events_cursor, status.result), (3, Some(json!({"ok":true}))));
    }
    let store = db.open();
    let events = store.events_after(p1, 0, Some(&run_a.id), 10).unwrap();
    assert_eq!(events.len(), 2);
    assert_eq!(events[0].event_type, "run.waiting");
    let waiting_payload: Value = serde_json::from_str(&events[0].payload).unwrap();
    assert_eq!(waiting_payload, json!({"reason": "rate"}));
    assert!(waiting_payload.get("events_cursor").is_none());
    assert_eq!(events[1].event_type, "run.done");
    let outbox = store.outbox_for_event(events[0].seq).unwrap();
    assert_eq!((outbox.len(), outbox[0].channel.as_str(), outbox[0].state), (1, "webhook:hook", OutboxState::Pending));
    assert_eq!(store.latest_event_seq(p1).unwrap(), 3);

    db.raw().execute_batch("CREATE TRIGGER block_outbox BEFORE INSERT ON outbox BEGIN SELECT RAISE(ABORT, 'outbox blocked'); END;").unwrap();
    {
        let mut store = db.open();
        let notify = notify_with_hooks();
        let run = make_run(&mut store, &notify, p1, RunKind::Submit, "digest-rollback", r#"{"phase":"before"}"#, 6_000);
        let before_events = store.latest_event_seq(p1).unwrap();
        let mut runs = Runs::new(&mut store, &notify);
        runs.acquire_worker_lease(&run.id, "w", 6_000).unwrap();
        let k = kernel(runs.wait(WaitRequest::new(&run.id, "w", PauseKind::Rate).with_not_before(7_000).with_checkpoint(r#"{"phase":"after"}"#), 6_001).unwrap_err());
        assert!(k.http_status() >= 500);
        let after = runs.get(&run.id).unwrap();
        assert_eq!((after.state, after.waiting_reason, after.not_before, after.checkpoint.as_str(), after.lease_owner.as_deref(), after.updated_at), (StoreRunState::Running, None, None, r#"{"phase":"before"}"#, Some("w"), 6_000));
        assert_eq!(store.latest_event_seq(p1).unwrap(), before_events);
        let outbox_rows: i64 = db.raw().query_row("SELECT COUNT(*) FROM outbox", [], |row| row.get(0)).unwrap();
        assert_eq!(outbox_rows, 3);
    }
}
}
