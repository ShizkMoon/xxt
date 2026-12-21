//! v2 runs 状态机集成测试：幂等创建复用、条件迁移、租约排他/过期接管、到期扫描、
//! checkpoint 校验、事件红包原子性与 `xxt.job-status/v1`。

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
    NewProfile,
    OutboxState, // run kind 仅用契约类型
    Run,
    RunState as StoreRunState,
    Store,
    WaitingReason,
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
        let path = dir.join("xxt.db");
        Self { dir, path }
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
    let mut webhooks = BTreeMap::new();
    webhooks.insert(
        "hook".to_string(),
        WebhookConfig {
            url: "https://example.test/hook".to_string(),
            secret_file: None,
            secret_env: Some("XXT_TEST_WEBHOOK_SECRET".to_string()),
            events: EventType::ALL.to_vec(),
        },
    );
    NotifyConfig {
        max_attempts: 3,
        webhooks,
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

fn kernel(err: RunError) -> KernelError {
    KernelError::from(err)
}

#[test]
fn create_reuses_active_and_allows_new_after_terminal() {
    let db = TestDb::new("idempotent");
    let mut store = db.open();
    let notify = NotifyConfig::default();
    let p1 = make_profile(&mut store, "13800000001");
    let p2 = make_profile(&mut store, "13800000002");

    let first = create(
        &mut store,
        &notify,
        p1,
        RunKind::Study,
        "digest-a",
        r#"{"phase":"start"}"#,
        100,
    )
    .unwrap();
    assert!(first.created);
    assert_eq!(first.run.state, StoreRunState::Running);
    assert_eq!(first.run.attempts, 0);
    assert!(first.run.lease_owner.is_none());
    assert!(first.run.id.starts_with("run_"));
    assert!(first.run.id.len() >= 32);
    assert!(first
        .run
        .id
        .chars()
        .all(|ch| ch.is_ascii_alphanumeric() || ch == '_' || ch == '-'));

    // 同 (profile, kind, digest) 的活跃 run 复用，新 checkpoint 不覆盖旧 run。
    let reused = create(
        &mut store,
        &notify,
        p1,
        RunKind::Study,
        "digest-a",
        r#"{"phase":"ignored"}"#,
        101,
    )
    .unwrap();
    assert!(!reused.created);
    assert_eq!(reused.run.id, first.run.id);
    assert_eq!(reused.run.checkpoint, r#"{"phase":"start"}"#);
    assert_eq!(reused.run.created_at, 100);
    assert_eq!(reused.run.updated_at, 100);

    // 不同 kind、不同 digest、不同 profile 都各自新建。
    let submit = create(
        &mut store,
        &notify,
        p1,
        RunKind::Submit,
        "digest-a",
        "{}",
        102,
    )
    .unwrap();
    assert!(submit.created);
    assert_ne!(submit.run.id, first.run.id);

    let materialize = create(
        &mut store,
        &notify,
        p1,
        RunKind::Materialize,
        "digest-a",
        "{}",
        103,
    )
    .unwrap();
    assert!(materialize.created);
    assert_ne!(materialize.run.id, first.run.id);

    let other_digest = create(
        &mut store,
        &notify,
        p1,
        RunKind::Study,
        "digest-b",
        "{}",
        104,
    )
    .unwrap();
    assert!(other_digest.created);
    assert_ne!(other_digest.run.id, first.run.id);

    let other_profile = create(
        &mut store,
        &notify,
        p2,
        RunKind::Study,
        "digest-a",
        "{}",
        105,
    )
    .unwrap();
    assert!(other_profile.created);
    assert_ne!(other_profile.run.id, first.run.id);

    // 完成后的终态不再占用活跃唯一索引：同 digest 新建新 run。
    {
        let mut runs = Runs::new(&mut store, &notify);
        runs.acquire_worker_lease(&first.run.id, "worker-1", 100)
            .unwrap();
        runs.complete(&first.run.id, "worker-1", None, None, 101)
            .unwrap();
    }
    let after_done = create(
        &mut store,
        &notify,
        p1,
        RunKind::Study,
        "digest-a",
        "{}",
        106,
    )
    .unwrap();
    assert!(after_done.created);
    assert_ne!(after_done.run.id, first.run.id);

    // 失败终态同样可以新建；失败不计为活跃。
    {
        let mut runs = Runs::new(&mut store, &notify);
        runs.acquire_worker_lease(&after_done.run.id, "worker-2", 100)
            .unwrap();
        runs.fail(&after_done.run.id, Some("worker-2"), None, 107)
            .unwrap();
    }
    let after_failed = create(
        &mut store,
        &notify,
        p1,
        RunKind::Study,
        "digest-a",
        "{}",
        108,
    )
    .unwrap();
    assert!(after_failed.created);
    assert_ne!(after_failed.run.id, after_done.run.id);
    assert_eq!(after_failed.run.attempts, 0);

    // 取消终态也一样。
    {
        let mut runs = Runs::new(&mut store, &notify);
        runs.cancel(&after_failed.run.id, None, None, 109).unwrap();
    }
    let after_cancel = create(
        &mut store,
        &notify,
        p1,
        RunKind::Study,
        "digest-a",
        "{}",
        110,
    )
    .unwrap();
    assert!(after_cancel.created);
    assert_ne!(after_cancel.run.id, after_failed.run.id);

    // 找不到 profile -> 404；空 digest -> 400。
    let missing = create(
        &mut store,
        &notify,
        999_999,
        RunKind::Study,
        "digest-x",
        "{}",
        111,
    )
    .unwrap_err();
    let k = kernel(missing);
    assert_eq!(k.code(), ErrorCode::NotFound);
    assert_eq!(k.http_status(), 404);

    let empty = create(&mut store, &notify, p1, RunKind::Study, "  ", "{}", 112).unwrap_err();
    let k = kernel(empty);
    assert_eq!(k.code(), ErrorCode::InvalidArgs);
    assert_eq!(k.http_status(), 400);
}

#[test]
fn digest_and_checkpoint_helpers_are_stable() {
    let a: Value = serde_json::from_str(r#"{"b":[2,{"z":1,"a":2}],"a":1}"#).unwrap();
    let b: Value = serde_json::from_str(r#"{"a":1,"b":[2,{"a":2,"z":1}]}"#).unwrap();
    assert_eq!(
        canonical_json(&a).unwrap(),
        r#"{"a":1,"b":[2,{"a":2,"z":1}]}"#
    );
    let da = input_digest(&a).unwrap();
    let db = input_digest(&b).unwrap();
    assert_eq!(da, db);
    assert_eq!(da.len(), 64);
    assert!(da.chars().all(|ch| ch.is_ascii_hexdigit()));
    assert_ne!(da, input_digest(&json!({"a":2})).unwrap());

    let parsed =
        validate_checkpoint(r#"{"phase":"quiz","blob":{"opaque":"DO-NOT-LEAK"}}"#).unwrap();
    assert_eq!(parsed["blob"]["opaque"], "DO-NOT-LEAK");

    // 非法 JSON / 超限 / 敏感键都被拒绝，且错误不回显值。
    let err = validate_checkpoint("not-json").unwrap_err();
    let k = kernel(err);
    assert_eq!(k.code(), ErrorCode::ValidationFailed);
    assert_eq!(k.http_status(), 422);

    let huge = format!("\"{}\"", "x".repeat(CHECKPOINT_MAX_BYTES));
    let err = validate_checkpoint(&huge).unwrap_err();
    let k = kernel(err);
    assert_eq!(k.code(), ErrorCode::ValidationFailed);
    assert_eq!(k.http_status(), 422);

    let err = validate_checkpoint(r#"{"nested":[{"Password":"TOPSECRET-VALUE"}]}"#).unwrap_err();
    let k = kernel(err);
    assert_eq!(k.code(), ErrorCode::ValidationFailed);
    assert!(!k.message().contains("TOPSECRET-VALUE"));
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
    let path = db.path.clone();
    let mut handles = Vec::new();
    for _ in 0..threads {
        let path = path.clone();
        let barrier = barrier.clone();
        handles.push(thread::spawn(move || {
            let mut store = Store::open(path).unwrap();
            let notify = NotifyConfig::default();
            let mut runs = Runs::new(&mut store, &notify);
            barrier.wait();
            runs.create_or_reuse(
                create_req(p, RunKind::Study, "same-digest", r#"{"n":1}"#),
                1_000,
            )
            .map(|outcome| (outcome.created, outcome.run.id))
        }));
    }
    let mut created_count = 0;
    let mut ids = Vec::new();
    for handle in handles {
        let (created, id) = handle.join().unwrap().expect("并发创建都应成功");
        if created {
            created_count += 1;
        }
        ids.push(id);
    }
    assert_eq!(created_count, 1, "同一 digest 只能有一次真正插入");
    assert_eq!(ids.len(), threads);
    for id in &ids {
        assert_eq!(id, &ids[0]);
    }
    let raw = db.raw();
    let count: i64 = raw
        .query_row(
            "SELECT COUNT(*) FROM runs WHERE profile_id = ?1 AND kind = 'study' AND input_digest = 'same-digest'",
            [p],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(count, 1);
}

#[test]
fn waiting_resume_complete_and_terminal_rules() {
    let db = TestDb::new("transitions");
    let mut store = db.open();
    let notify = NotifyConfig::default();
    let p = make_profile(&mut store, "13800000020");

    let run = create(
        &mut store,
        &notify,
        p,
        RunKind::Study,
        "digest-main",
        r#"{"phase":"start"}"#,
        1_000,
    )
    .unwrap()
    .run;
    {
        let mut runs = Runs::new(&mut store, &notify);
        // 租约约束：无租约不能 wait / complete。
        let err = runs
            .wait(
                WaitRequest::new(&run.id, "w1", PauseKind::Rate).with_not_before(2_000),
                1_000,
            )
            .unwrap_err();
        assert_eq!(kernel(err).code(), ErrorCode::Conflict);

        runs.acquire_worker_lease(&run.id, "w1", 1_000).unwrap();
        // rate/window 必须带 not_before；answer/manual/auth 不得带。
        for req in [
            WaitRequest::new(&run.id, "w1", PauseKind::Rate),
            WaitRequest::new(&run.id, "w1", PauseKind::Window),
        ] {
            let k = kernel(runs.wait(req, 1_000).unwrap_err());
            assert_eq!(k.code(), ErrorCode::InvalidArgs);
        }
        for req in [
            WaitRequest::new(&run.id, "w1", PauseKind::Answer).with_not_before(2_000),
            WaitRequest::new(&run.id, "w1", PauseKind::Manual).with_not_before(2_000),
            WaitRequest::new(&run.id, "w1", PauseKind::Auth).with_not_before(2_000),
        ] {
            let k = kernel(runs.wait(req, 1_000).unwrap_err());
            assert_eq!(k.code(), ErrorCode::InvalidArgs);
        }

        let waiting = runs
            .wait(
                WaitRequest::new(&run.id, "w1", PauseKind::Rate)
                    .with_not_before(2_000)
                    .with_checkpoint(r#"{"phase":"rate-wait"}"#),
                1_000,
            )
            .unwrap();
        assert_eq!(waiting.state, StoreRunState::Waiting);
        assert_eq!(waiting.waiting_reason, Some(WaitingReason::Rate));
        assert_eq!(waiting.not_before, Some(2_000));
        assert_eq!(waiting.checkpoint, r#"{"phase":"rate-wait"}"#);
        assert!(waiting.lease_owner.is_none());
        assert!(waiting.lease_until.is_none());

        // 已 waiting 不能重复 wait，也不能直接 complete。
        assert_eq!(
            kernel(
                runs.wait(WaitRequest::new(&run.id, "w1", PauseKind::Manual), 1_001)
                    .unwrap_err()
            )
            .code(),
            ErrorCode::Conflict
        );
        assert_eq!(
            kernel(runs.complete(&run.id, "w1", None, None, 1_001).unwrap_err()).code(),
            ErrorCode::Conflict
        );

        // 未到期：409 + 可重试等待秒数。
        let err = runs.resume_waiting(&run.id, "w2", 15, 1_999).unwrap_err();
        let k = kernel(err);
        assert_eq!(k.code(), ErrorCode::Conflict);
        assert_eq!(k.http_status(), 409);
        assert_eq!(k.retry_after_s(), Some(1));
        assert_eq!(
            runs.get(&run.id).unwrap().state,
            StoreRunState::Waiting,
            "未到期不得改变状态"
        );

        // 到期后等待者接管。
        let resumed = runs.resume_waiting(&run.id, "w2", 15, 2_000).unwrap();
        assert_eq!(resumed.state, StoreRunState::Running);
        assert_eq!(resumed.waiting_reason, None);
        assert_eq!(resumed.not_before, None);
        assert_eq!(resumed.lease_owner.as_deref(), Some("w2"));
        assert_eq!(resumed.lease_until, Some(2_015));

        // 错 owner 不能完成，原租约保留。
        assert_eq!(
            kernel(runs.complete(&run.id, "w1", None, None, 2_001).unwrap_err()).code(),
            ErrorCode::Conflict
        );
        assert_eq!(
            runs.get(&run.id).unwrap().lease_owner.as_deref(),
            Some("w2")
        );

        let done = runs
            .complete(
                &run.id,
                "w2",
                Some(json!({"manifest": "ok"})),
                Some(NextStep::Retry { after_s: 2 }),
                2_002,
            )
            .unwrap();
        assert_eq!(done.state, StoreRunState::Done);
        assert_eq!(done.result.as_deref(), Some(r#"{"manifest":"ok"}"#));
        assert!(done.lease_owner.is_none());
        assert_eq!(done.attempts, 0);

        // 终态不可复活：所有普通迁移与租约操作都失败。
        assert_eq!(
            kernel(runs.acquire_worker_lease(&run.id, "w3", 2_003).unwrap_err()).code(),
            ErrorCode::Conflict
        );
        assert_eq!(
            kernel(runs.fail(&run.id, Some("w2"), None, 2_003).unwrap_err()).code(),
            ErrorCode::Conflict
        );
        assert_eq!(
            kernel(runs.cancel(&run.id, None, None, 2_003).unwrap_err()).code(),
            ErrorCode::Conflict
        );
        assert_eq!(
            kernel(runs.mark_dead(&run.id, None, 2_003).unwrap_err()).code(),
            ErrorCode::Conflict
        );
        assert_eq!(
            kernel(
                runs.reconcile_failed_write_unknown(
                    &run.id,
                    WriteUnknownResolution::StillFailed,
                    2_003
                )
                .unwrap_err()
            )
            .code(),
            ErrorCode::Conflict
        );
    }

    // running -> failed -> dead：attempts 递增且终态不可再动。
    let run2 = create(
        &mut store,
        &notify,
        p,
        RunKind::Study,
        "digest-fail",
        "{}",
        3_000,
    )
    .unwrap()
    .run;
    {
        let mut runs = Runs::new(&mut store, &notify);
        runs.acquire_worker_lease(&run2.id, "w1", 3_000).unwrap();
        let failed = runs.fail(&run2.id, Some("w1"), None, 3_001).unwrap();
        assert_eq!(failed.state, StoreRunState::Failed);
        assert_eq!(failed.attempts, 1);
        assert!(failed.lease_owner.is_none());
        let dead = runs.mark_dead(&run2.id, None, 3_002).unwrap();
        assert_eq!(dead.state, StoreRunState::Dead);
        assert_eq!(dead.attempts, 1);
        assert_eq!(
            kernel(
                runs.acquire_worker_lease(&run2.id, "w2", 3_003)
                    .unwrap_err()
            )
            .code(),
            ErrorCode::Conflict
        );
    }

    // waiting -> failed（无租约）与 waiting(answer) 的 claim 租约保护。
    let run3 = create(
        &mut store,
        &notify,
        p,
        RunKind::Study,
        "digest-wait-fail",
        "{}",
        4_000,
    )
    .unwrap()
    .run;
    {
        let mut runs = Runs::new(&mut store, &notify);
        runs.acquire_worker_lease(&run3.id, "w1", 4_000).unwrap();
        runs.wait(WaitRequest::new(&run3.id, "w1", PauseKind::Manual), 4_001)
            .unwrap();
        let failed = runs.fail(&run3.id, None, None, 4_002).unwrap();
        assert_eq!(failed.state, StoreRunState::Failed);
        assert_eq!(failed.attempts, 1);
    }

    let run4 = create(
        &mut store,
        &notify,
        p,
        RunKind::Study,
        "digest-answer",
        "{}",
        5_000,
    )
    .unwrap()
    .run;
    {
        let mut runs = Runs::new(&mut store, &notify);
        runs.acquire_worker_lease(&run4.id, "w1", 5_000).unwrap();
        runs.wait(WaitRequest::new(&run4.id, "w1", PauseKind::Answer), 5_001)
            .unwrap();
        // waiting(answer) 不走 run resume。
        let k = kernel(runs.resume_waiting(&run4.id, "w2", 15, 5_002).unwrap_err());
        assert_eq!(k.code(), ErrorCode::Conflict);
        // study claim 语义的原始租约：等待中也可认领，占用后 fail/renew 需匹配。
        runs.acquire_lease(&run4.id, "claim:abc", 600, 5_002)
            .unwrap();
        assert_eq!(
            kernel(runs.fail(&run4.id, None, None, 5_003).unwrap_err()).code(),
            ErrorCode::Conflict
        );
        assert_eq!(
            kernel(runs.fail(&run4.id, Some("wrong"), None, 5_003).unwrap_err()).code(),
            ErrorCode::Conflict
        );
        let failed = runs.fail(&run4.id, Some("claim:abc"), None, 5_004).unwrap();
        assert_eq!(failed.state, StoreRunState::Failed);
        assert!(failed.lease_owner.is_none());
    }

    // waiting -> cancelled 清等待字段。
    let run5 = create(
        &mut store,
        &notify,
        p,
        RunKind::Study,
        "digest-cancel-wait",
        "{}",
        6_000,
    )
    .unwrap()
    .run;
    {
        let mut runs = Runs::new(&mut store, &notify);
        runs.acquire_worker_lease(&run5.id, "w1", 6_000).unwrap();
        runs.wait(
            WaitRequest::new(&run5.id, "w1", PauseKind::Captcha).with_not_before(9_000),
            6_001,
        )
        .unwrap();
        let cancelled = runs.cancel(&run5.id, None, None, 6_002).unwrap();
        assert_eq!(cancelled.state, StoreRunState::Cancelled);
        assert_eq!(cancelled.waiting_reason, None);
        assert_eq!(cancelled.not_before, None);
        assert!(cancelled.lease_owner.is_none());
    }

    // 纯函数状态表。
    assert!(can_transition(RunState::Running, RunState::Waiting));
    assert!(can_transition(RunState::Running, RunState::Done));
    assert!(can_transition(RunState::Waiting, RunState::Running));
    assert!(can_transition(RunState::Failed, RunState::Dead));
    assert!(!can_transition(RunState::Waiting, RunState::Done));
    assert!(!can_transition(RunState::Running, RunState::Dead));
    assert!(!can_transition(RunState::Failed, RunState::Done));
    for terminal in [
        RunState::Done,
        RunState::Dead,
        RunState::Cancelled,
        RunState::Failed,
    ] {
        for to in RunState::ALL {
            if terminal == RunState::Failed && to == RunState::Dead {
                continue;
            }
            assert!(
                !can_transition(terminal, to),
                "{terminal:?} 不应能普通迁移到 {to:?}"
            );
        }
    }
}

#[test]
fn failed_write_unknown_reconcile_paths() {
    let db = TestDb::new("reconcile");
    let mut store = db.open();
    let notify = notify_with_hooks();
    let p = make_profile(&mut store, "13800000030");

    // StillFailed 不改行、不发事件。
    let run = create(
        &mut store,
        &notify,
        p,
        RunKind::Study,
        "digest-still",
        r#"{"phase":"write-unknown"}"#,
        7_000,
    )
    .unwrap()
    .run;
    let seq_before;
    {
        let mut runs = Runs::new(&mut store, &notify);
        runs.acquire_worker_lease(&run.id, "w1", 7_000).unwrap();
        let failed = runs.fail(&run.id, Some("w1"), None, 7_001).unwrap();
        assert_eq!(failed.state, StoreRunState::Failed);
        let unchanged = runs
            .reconcile_failed_write_unknown(&run.id, WriteUnknownResolution::StillFailed, 7_002)
            .unwrap();
        assert_eq!(unchanged.state, StoreRunState::Failed);
        assert_eq!(unchanged.updated_at, 7_001);
        assert_eq!(unchanged.checkpoint, r#"{"phase":"write-unknown"}"#);
    }
    seq_before = store.latest_event_seq(p).unwrap();
    assert_eq!(
        store.events_after(p, 0, Some(&run.id), 10).unwrap().len(),
        1,
        "仍失败不得追加新事件"
    );

    // 转 waiting(answer)：默认 cause=reconciled，保留 checkpoint 时可给 None。
    {
        let mut runs = Runs::new(&mut store, &notify);
        let waiting = runs
            .reconcile_failed_write_unknown(
                &run.id,
                WriteUnknownResolution::WaitingAnswer {
                    checkpoint: None,
                    cause: None,
                },
                7_003,
            )
            .unwrap();
        assert_eq!(waiting.state, StoreRunState::Waiting);
        assert_eq!(waiting.waiting_reason, Some(WaitingReason::Answer));
        assert_eq!(waiting.not_before, None);
        assert_eq!(waiting.attempts, 1);
        assert_eq!(waiting.checkpoint, r#"{"phase":"write-unknown"}"#);
        assert!(waiting.lease_owner.is_none());
        let err = runs
            .reconcile_failed_write_unknown(&run.id, WriteUnknownResolution::StillFailed, 7_004)
            .unwrap_err();
        assert_eq!(kernel(err).code(), ErrorCode::Conflict);
    }
    let events = store.events_after(p, 0, Some(&run.id), 10).unwrap();
    assert_eq!(events.len() as i64, seq_before + 1);
    let payload: Value = serde_json::from_str(events.last().unwrap().payload.as_str()).unwrap();
    assert_eq!(
        payload,
        json!({"reason":"answer","cause":"reconciled"}),
        "只读回查转等待的 cause 必须是 reconciled"
    );

    // 转 done（带结果）与 cause=rejected。
    let run_done = create(
        &mut store,
        &notify,
        p,
        RunKind::Submit,
        "digest-reconcile-done",
        "{}",
        8_000,
    )
    .unwrap()
    .run;
    let run_rejected = create(
        &mut store,
        &notify,
        p,
        RunKind::Submit,
        "digest-reconcile-rejected",
        "{}",
        8_100,
    )
    .unwrap()
    .run;
    {
        let mut runs = Runs::new(&mut store, &notify);
        runs.acquire_worker_lease(&run_done.id, "w1", 8_000)
            .unwrap();
        runs.fail(&run_done.id, Some("w1"), None, 8_001).unwrap();
        // 仍处于 running 的另一个 run 不允许走该路径。
        let err = runs
            .reconcile_failed_write_unknown(
                &run_rejected.id,
                WriteUnknownResolution::StillFailed,
                8_101,
            )
            .unwrap_err();
        assert_eq!(kernel(err).code(), ErrorCode::Conflict);

        let done = runs
            .reconcile_failed_write_unknown(
                &run_done.id,
                WriteUnknownResolution::Done {
                    result: Some(json!({"confirmed": true})),
                    next: None,
                },
                8_002,
            )
            .unwrap();
        assert_eq!(done.state, StoreRunState::Done);
        assert_eq!(done.attempts, 1);
        assert_eq!(done.result.as_deref(), Some(r#"{"confirmed":true}"#));
    }

    let run_rejected = {
        let mut runs = Runs::new(&mut store, &notify);
        runs.acquire_worker_lease(&run_rejected.id, "w2", 8_100)
            .unwrap();
        runs.fail(&run_rejected.id, Some("w2"), None, 8_101)
            .unwrap();
        // 非法 checkpoint 在事务前拒绝，不改变 failed 状态。
        let err = runs
            .reconcile_failed_write_unknown(
                &run_rejected.id,
                WriteUnknownResolution::WaitingAnswer {
                    checkpoint: Some(r#"{"password":"SECRET"}"#.to_string()),
                    cause: None,
                },
                8_102,
            )
            .unwrap_err();
        assert_eq!(kernel(err).code(), ErrorCode::ValidationFailed);
        assert_eq!(
            runs.get(&run_rejected.id).unwrap().state,
            StoreRunState::Failed
        );
        runs.reconcile_failed_write_unknown(
            &run_rejected.id,
            WriteUnknownResolution::WaitingAnswer {
                checkpoint: Some(r#"{"phase":"retry"}"#.to_string()),
                cause: Some(WaitingCause::Rejected),
            },
            8_103,
        )
        .unwrap()
    };
    assert_eq!(run_rejected.state, StoreRunState::Waiting);
    assert_eq!(run_rejected.checkpoint, r#"{"phase":"retry"}"#);
    let last = store
        .events_after(p, 0, Some(&run_rejected.id), 10)
        .unwrap()
        .pop()
        .unwrap();
    assert_eq!(
        serde_json::from_str::<Value>(&last.payload).unwrap(),
        json!({"reason":"answer","cause":"rejected"})
    );
}

#[test]
fn lease_is_exclusive_expires_and_can_be_taken_over() {
    let db = TestDb::new("leases");
    let mut store = db.open();
    let notify = NotifyConfig::default();
    let p = make_profile(&mut store, "13800000040");
    let run = create(
        &mut store,
        &notify,
        p,
        RunKind::Study,
        "digest-lease",
        "{}",
        1_000,
    )
    .unwrap()
    .run;

    {
        let mut runs = Runs::new(&mut store, &notify);
        let leased = runs.acquire_worker_lease(&run.id, "w1", 1_000).unwrap();
        assert_eq!(leased.lease_owner.as_deref(), Some("w1"));
        assert_eq!(leased.lease_until, Some(1_000 + WORKER_LEASE_SECS));
        assert_eq!(leased.updated_at, 1_000);

        // 有效租约期间其他 owner 抢不到。
        let err = runs.acquire_worker_lease(&run.id, "w2", 1_001).unwrap_err();
        let k = kernel(err);
        assert_eq!(k.code(), ErrorCode::Conflict);
        assert_eq!(k.http_status(), 409);

        // 心跳续租：TTL 15 s（5 s 心跳语义由调用方按 WORKER_HEARTBEAT_SECS 驱动）。
        assert_eq!(WORKER_LEASE_SECS, 15);
        assert_eq!(WORKER_HEARTBEAT_SECS, 5);
        let renewed = runs.heartbeat(&run.id, "w1", 1_005).unwrap();
        assert_eq!(renewed.lease_until, Some(1_005 + WORKER_LEASE_SECS));
        assert_eq!(renewed.lease_owner.as_deref(), Some("w1"));

        // 错 owner 的心跳 / 释放 / checkpoint 更新都报 Conflict(LeaseLost)。
        for err in [
            runs.heartbeat(&run.id, "w2", 1_006).unwrap_err(),
            runs.release_lease(&run.id, "w2", 1_006).unwrap_err(),
            runs.update_checkpoint(&run.id, "w2", r#"{"x":1}"#, 1_006)
                .unwrap_err(),
        ] {
            let k = kernel(err);
            assert_eq!(k.code(), ErrorCode::Conflict);
            assert_eq!(k.http_status(), 409);
        }

        let updated = runs
            .update_checkpoint(&run.id, "w1", r#"{"step":2}"#, 1_007)
            .unwrap();
        assert_eq!(updated.checkpoint, r#"{"step":2}"#);
        assert_eq!(updated.updated_at, 1_007);

        // 租约到期时刻（lease_until == now）即可被其他 owner 接管。
        assert!(lease_is_free(&runs.get(&run.id).unwrap(), 1_020));
        let taken = runs.acquire_worker_lease(&run.id, "w2", 1_020).unwrap();
        assert_eq!(taken.lease_owner.as_deref(), Some("w2"));
        assert_eq!(taken.lease_until, Some(1_035));

        // 旧 owner 已失效：心跳 / 释放 / 更新都被拒。
        for err in [
            runs.heartbeat(&run.id, "w1", 1_020).unwrap_err(),
            runs.release_lease(&run.id, "w1", 1_020).unwrap_err(),
            runs.update_checkpoint(&run.id, "w1", r#"{"stale":true}"#, 1_020)
                .unwrap_err(),
        ] {
            assert_eq!(kernel(err).code(), ErrorCode::Conflict);
        }
        assert_eq!(
            runs.get(&run.id).unwrap().checkpoint,
            r#"{"step":2}"#,
            "旧 owner 的更新不得写入"
        );

        // 新 owner 在租约过期时刻心跳失败。
        let err = runs.heartbeat(&run.id, "w2", 1_035).unwrap_err();
        assert_eq!(kernel(err).code(), ErrorCode::Conflict);
        let taken2 = runs
            .takeover_expired_lease(&run.id, "w3", WORKER_LEASE_SECS, 1_035)
            .unwrap();
        assert_eq!(taken2.lease_owner.as_deref(), Some("w3"));
        assert_eq!(taken2.lease_until, Some(1_050));

        let released = runs.release_lease(&run.id, "w3", 1_036).unwrap();
        assert!(released.lease_owner.is_none());
        assert!(released.lease_until.is_none());
        // 已释放后旧 owner 不能再释放。
        assert_eq!(
            kernel(runs.release_lease(&run.id, "w3", 1_037).unwrap_err()).code(),
            ErrorCode::Conflict
        );
        let taken3 = runs.acquire_worker_lease(&run.id, "w4", 1_037).unwrap();
        assert_eq!(taken3.lease_owner.as_deref(), Some("w4"));
        assert!(has_valid_lease(&taken3, "w4", 1_051));
        assert!(!has_valid_lease(&taken3, "w4", 1_052));
    }

    // waiting 状态的原始租约条件（供 study claim 等后续使用）。
    let waiting_run = create(
        &mut store,
        &notify,
        p,
        RunKind::Study,
        "digest-claim",
        "{}",
        2_000,
    )
    .unwrap()
    .run;
    {
        let mut runs = Runs::new(&mut store, &notify);
        runs.acquire_worker_lease(&waiting_run.id, "w1", 2_000)
            .unwrap();
        runs.wait(
            WaitRequest::new(&waiting_run.id, "w1", PauseKind::Answer),
            2_001,
        )
        .unwrap();
        let claim = runs
            .acquire_lease(&waiting_run.id, "claim:abc", 600, 2_002)
            .unwrap();
        assert_eq!(claim.state, StoreRunState::Waiting);
        assert_eq!(claim.lease_owner.as_deref(), Some("claim:abc"));
        assert_eq!(claim.lease_until, Some(2_602));
        assert_eq!(
            kernel(
                runs.resume_waiting(&waiting_run.id, "w2", 15, 2_003)
                    .unwrap_err()
            )
            .code(),
            ErrorCode::Conflict
        );
        let hb = runs
            .renew_lease(&waiting_run.id, "claim:abc", 600, 2_007)
            .unwrap();
        assert_eq!(hb.lease_until, Some(2_607));
        runs.release_lease(&waiting_run.id, "claim:abc", 2_008)
            .unwrap();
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
        let notify = NotifyConfig::default();
        run_id = create(
            &mut store,
            &notify,
            p,
            RunKind::Study,
            "digest-race",
            "{}",
            1_000,
        )
        .unwrap()
        .run
        .id;
    }

    // 8 个 owner 同时抢同一个空租约：只能一个成功。
    let threads = 8usize;
    let barrier = Arc::new(Barrier::new(threads));
    let path = db.path.clone();
    let mut handles = Vec::new();
    for index in 0..threads {
        let path = path.clone();
        let barrier = barrier.clone();
        let run_id = run_id.clone();
        handles.push(thread::spawn(move || {
            let mut store = Store::open(path).unwrap();
            let notify = NotifyConfig::default();
            let mut runs = Runs::new(&mut store, &notify);
            let owner = format!("owner-{index}");
            barrier.wait();
            let result = runs
                .acquire_lease(&run_id, &owner, 15, 2_000)
                .map(|_| owner)
                .map_err(KernelError::from);
            result
        }));
    }
    let mut winners = Vec::new();
    for handle in handles {
        match handle.join().unwrap() {
            Ok(owner) => winners.push(owner),
            Err(err) => {
                assert_eq!(err.code(), ErrorCode::Conflict);
                assert_eq!(err.http_status(), 409);
            }
        }
    }
    assert_eq!(winners.len(), 1, "只能有一个并发 owner 拿到租约");
    {
        let store = db.open();
        let run = store.run(&run_id).unwrap().unwrap();
        assert_eq!(run.lease_owner.as_deref(), Some(winners[0].as_str()));
        assert_eq!(run.lease_until, Some(2_015));
    }

    // 同一有效租约下两个线程同时 complete：一个成功，另一个 409，事件只有一条。
    let barrier = Arc::new(Barrier::new(2));
    let path = db.path.clone();
    let winner = winners[0].clone();
    let mut handles = Vec::new();
    for index in 0..2 {
        let path = path.clone();
        let barrier = barrier.clone();
        let run_id = run_id.clone();
        let winner = winner.clone();
        handles.push(thread::spawn(move || {
            let mut store = Store::open(path).unwrap();
            let notify = NotifyConfig::default();
            let mut runs = Runs::new(&mut store, &notify);
            barrier.wait();
            runs.complete(
                &run_id,
                &winner,
                Some(json!({ "winner": index })),
                None,
                2_001,
            )
            .map(|_| index)
            .map_err(KernelError::from)
        }));
    }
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
        assert_eq!(run.state, StoreRunState::Done);
        assert_eq!(
            run.result.as_deref(),
            Some(format!(r#"{{"winner":{}}}"#, completed[0]).as_str())
        );
        let done_events = store
            .events_after(p, 0, Some(&run_id), 10)
            .unwrap()
            .into_iter()
            .filter(|event| event.event_type == "run.done")
            .count();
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

    let create_wait = |store: &mut Store,
                       profile_id: i64,
                       digest: &str,
                       reason: PauseKind,
                       not_before: Option<i64>,
                       now: i64|
     -> Run {
        let mut runs = Runs::new(store, &notify);
        let run = runs
            .create_or_reuse(create_req(profile_id, RunKind::Study, digest, "{}"), now)
            .unwrap()
            .run;
        runs.acquire_worker_lease(&run.id, "w", now).unwrap();
        let mut req = WaitRequest::new(&run.id, "w", reason);
        if let Some(not_before) = not_before {
            req = req.with_not_before(not_before);
        }
        runs.wait(req, now).unwrap()
    };

    let rate = create_wait(
        &mut store,
        p1,
        "d-rate",
        PauseKind::Rate,
        Some(2_000),
        1_000,
    );
    let window = create_wait(
        &mut store,
        p1,
        "d-window",
        PauseKind::Window,
        Some(3_000),
        1_000,
    );
    let captcha_future = create_wait(
        &mut store,
        p1,
        "d-captcha-future",
        PauseKind::Captcha,
        Some(2_500),
        1_000,
    );
    let captcha_now = create_wait(
        &mut store,
        p1,
        "d-captcha-now",
        PauseKind::Captcha,
        None,
        1_000,
    );
    let manual = create_wait(&mut store, p1, "d-manual", PauseKind::Manual, None, 1_000);
    let auth = create_wait(&mut store, p1, "d-auth", PauseKind::Auth, None, 1_000);
    let answer = create_wait(&mut store, p1, "d-answer", PauseKind::Answer, None, 1_000);
    let p2_rate = create_wait(
        &mut store,
        p2,
        "d-rate",
        PauseKind::Rate,
        Some(2_000),
        1_000,
    );

    // 仍在 running 且无租约 / 有租约过期的行。
    let stale_now = create(
        &mut store,
        &notify,
        p1,
        RunKind::Submit,
        "d-stale-now",
        "{}",
        1_100,
    )
    .unwrap()
    .run;
    let stale_lease = create(
        &mut store,
        &notify,
        p1,
        RunKind::Submit,
        "d-stale-lease",
        "{}",
        1_101,
    )
    .unwrap()
    .run;
    let stale_lease = Runs::new(&mut store, &notify)
        .acquire_worker_lease(&stale_lease.id, "w", 1_101)
        .unwrap();

    {
        let runs = Runs::new(&mut store, &notify);
        let ids = |runs: &[Run]| -> Vec<String> { runs.iter().map(|run| run.id.clone()).collect() };

        let due_1999 = ids(&runs.due_waiting_runs(None, 1_999).unwrap());
        assert_eq!(due_1999, vec![captcha_now.id.clone()]);

        let due_2000 = ids(&runs.due_waiting_runs(None, 2_000).unwrap());
        assert_eq!(due_2000.len(), 3);
        assert!(due_2000.contains(&rate.id));
        assert!(due_2000.contains(&p2_rate.id));
        assert!(due_2000.contains(&captcha_now.id));
        assert!(!due_2000.contains(&manual.id));
        assert!(!due_2000.contains(&auth.id));
        assert!(!due_2000.contains(&answer.id));

        let due_p1 = ids(&runs.due_waiting_runs(Some(p1), 2_000).unwrap());
        assert!(due_p1.contains(&rate.id));
        assert!(!due_p1.contains(&p2_rate.id));

        let due_2500 = ids(&runs.due_waiting_runs(Some(p1), 2_500).unwrap());
        assert!(due_2500.contains(&rate.id));
        assert!(due_2500.contains(&captcha_future.id));
        assert!(!due_2500.contains(&window.id));

        let due_3000 = ids(&runs.due_waiting_runs(Some(p1), 3_000).unwrap());
        assert!(due_3000.contains(&window.id));

        // wake_due 与扫描一致：manual/auth/answer 永不自动唤醒。
        assert!(!wake_due(&rate, 1_999));
        assert!(wake_due(&rate, 2_000));
        assert!(wake_due(&captcha_now, 1_000));
        assert!(!wake_due(&captcha_future, 2_499));
        assert!(wake_due(&captcha_future, 2_500));
        assert!(!wake_due(&manual, 9_999));
        assert!(!wake_due(&auth, 9_999));
        assert!(!wake_due(&answer, 9_999));

        // running 的租约为空或过期才能回收。
        let stale_1000 = ids(&runs.stale_running_runs(None, 1_100).unwrap());
        assert_eq!(stale_1000, vec![stale_now.id.clone()]);
        let stale_1116 = ids(&runs.stale_running_runs(Some(p1), 1_116).unwrap());
        assert!(stale_1116.contains(&stale_now.id));
        assert!(stale_1116.contains(&stale_lease.id));
        assert!(is_stale_running(&stale_now, 1_100));
        assert!(!is_stale_running(&stale_lease, 1_115));
        assert!(is_stale_running(&stale_lease, 1_116));
        assert!(!is_stale_running(&rate, 9_999), "waiting 不归 running 回收");

        // active / state 列表与 recent 排序。
        let active = ids(&runs.active_runs(p1).unwrap());
        assert!(active.contains(&rate.id));
        assert!(active.contains(&stale_now.id));
        let waiting_only = ids(&runs.list_runs(p1, Some(RunState::Waiting)).unwrap());
        assert!(waiting_only.contains(&answer.id));
        assert!(!waiting_only.contains(&stale_now.id));
        assert_eq!(runs.recent_runs(p1, 1).unwrap().len(), 1);
        let err = runs.recent_runs(p1, 0).unwrap_err();
        assert_eq!(kernel(err).code(), ErrorCode::InvalidArgs);
    }

    // 到期后 resume 接管，且租约被占时不可重复接管。
    {
        let mut runs = Runs::new(&mut store, &notify);
        let resumed = runs
            .resume_waiting(&rate.id, "w-resume", 15, 2_000)
            .unwrap();
        assert_eq!(resumed.state, StoreRunState::Running);
        assert_eq!(resumed.lease_owner.as_deref(), Some("w-resume"));
        let err = runs
            .resume_waiting(&rate.id, "other", 15, 2_001)
            .unwrap_err();
        assert_eq!(kernel(err).code(), ErrorCode::Conflict);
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

    let run = {
        let mut runs = Runs::new(&mut store, &notify);
        runs.create_or_reuse(
            create_req(p, RunKind::Materialize, "digest-status", checkpoint),
            1_000,
        )
        .unwrap()
        .run
    };

    {
        let mut runs = Runs::new(&mut store, &notify);
        let initial = runs.job_status(p, &run.id).unwrap();
        assert_eq!(initial.run_id, run.id);
        assert_eq!(initial.kind, RunKind::Materialize);
        assert_eq!(initial.state, RunState::Running);
        assert_eq!(initial.waiting_reason, None);
        assert_eq!(initial.not_before, None);
        assert_eq!(initial.progress.bytes, checkpoint.len() as u64);
        assert_eq!(initial.result, None);
        assert_eq!(initial.attempts, 0);
        assert_eq!(initial.events_cursor, 0);
        assert_eq!(initial.created_at, 1_000);
        assert_eq!(initial.updated_at, 1_000);

        let value = serde_json::to_value(&initial).unwrap();
        assert_eq!(value["schema_version"], "xxt.job-status/v1");
        for key in [
            "run_id",
            "kind",
            "state",
            "progress",
            "attempts",
            "events_cursor",
            "created_at",
            "updated_at",
        ] {
            assert!(value.get(key).is_some(), "JobStatus 缺字段 {key}");
        }
        assert!(value.get("waiting_reason").is_none());
        assert!(value.get("not_before").is_none());
        assert!(value.get("result").is_none());
        let text = serde_json::to_string(&initial).unwrap();
        for leaked in ["DO-NOT-LEAK-42", "opaque", "phase", "count"] {
            assert!(
                !text.contains(leaked),
                "job-status 泄漏 checkpoint 内容：{leaked}"
            );
        }
        let parsed: JobStatus = serde_json::from_value(value).unwrap();
        assert_eq!(parsed, initial);

        // 跨 profile 读取按 NotFound 处理。
        let err = runs.job_status(other, &run.id).unwrap_err();
        assert_eq!(kernel(err).http_status(), 404);

        runs.acquire_worker_lease(&run.id, "w1", 1_000).unwrap();
        let waiting = runs
            .wait(
                WaitRequest::new(&run.id, "w1", PauseKind::Window).with_not_before(2_500),
                1_001,
            )
            .unwrap();
        let status_waiting = runs.job_status(p, &waiting.id).unwrap();
        assert_eq!(status_waiting.state, RunState::Waiting);
        assert_eq!(status_waiting.waiting_reason, Some(PauseKind::Window));
        assert_eq!(status_waiting.not_before, Some(2_500));
        assert_eq!(status_waiting.events_cursor, 1);
        assert_eq!(status_waiting.progress.bytes, checkpoint.len() as u64);
        assert_eq!(status_waiting.updated_at, 1_001);
        let value = serde_json::to_value(&status_waiting).unwrap();
        assert_eq!(value["waiting_reason"], "window");
        assert_eq!(value["not_before"], 2_500);
        assert!(!serde_json::to_string(&value)
            .unwrap()
            .contains("DO-NOT-LEAK-42"));

        // 到点恢复并完成后，status 带 result 与事件游标。
        runs.resume_waiting(&run.id, "w2", 15, 2_500).unwrap();
        runs.complete(
            &run.id,
            "w2",
            Some(json!({"manifest":"xxt.manifest/v1","answer":42})),
            None,
            2_501,
        )
        .unwrap();
        let done = runs.job_status(p, &run.id).unwrap();
        assert_eq!(done.state, RunState::Done);
        assert_eq!(done.waiting_reason, None);
        assert_eq!(done.not_before, None);
        assert_eq!(
            done.result,
            Some(json!({"manifest":"xxt.manifest/v1","answer":42}))
        );
        assert_eq!(done.events_cursor, 2);
        assert_eq!(done.attempts, 0);
        let done_text = serde_json::to_string(&done).unwrap();
        assert!(!done_text.contains("DO-NOT-LEAK-42"));
    }

    // read_checkpoint 返回校验后的 JSON 值；坏掉的存储内容在读取时 422。
    {
        let runs = Runs::new(&mut store, &notify);
        let value = runs.read_checkpoint(&run.id).unwrap();
        assert_eq!(value["blob"]["opaque"], "DO-NOT-LEAK-42");
        assert_eq!(
            kernel(runs.read_checkpoint("run_missing").unwrap_err()).http_status(),
            404
        );
    }
    {
        let raw = db.raw();
        raw.execute(
            "UPDATE runs SET checkpoint = 'broken-json' WHERE id = ?1",
            [&run.id],
        )
        .unwrap();
    }
    {
        let runs = Runs::new(&mut store, &notify);
        let k = kernel(runs.read_checkpoint(&run.id).unwrap_err());
        assert_eq!(k.code(), ErrorCode::ValidationFailed);
        assert_eq!(k.http_status(), 422);
    }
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
        // 无事件 profile 的游标为 0。
        let run = runs
            .create_or_reuse(create_req(p1, RunKind::Study, "digest-events", "{}"), 1_000)
            .unwrap()
            .run;
        assert_eq!(runs.job_status(p1, &run.id).unwrap().events_cursor, 0);
        run_a = run;
    }

    {
        let mut store = db.open();
        let notify = notify_with_hooks();
        let mut runs = Runs::new(&mut store, &notify);
        runs.acquire_worker_lease(&run_a.id, "w1", 1_000).unwrap();
        // 未到期等待（rate, not_before=5000），事件序号为 1。
        let waiting = runs
            .wait(
                WaitRequest::new(&run_a.id, "w1", PauseKind::Rate).with_not_before(5_000),
                1_001,
            )
            .unwrap();
        assert_eq!(waiting.state, StoreRunState::Waiting);
        let status = runs.job_status(p1, &waiting.id).unwrap();
        assert_eq!(status.events_cursor, 1);

        // 另一 profile 的事件不推进 p1 的游标（events.seq 全局递增）。
        let run_b = runs
            .create_or_reuse(
                create_req(p2, RunKind::Study, "digest-events-b", "{}"),
                1_100,
            )
            .unwrap()
            .run;
        runs.acquire_worker_lease(&run_b.id, "wb", 1_100).unwrap();
        runs.wait(
            WaitRequest::new(&run_b.id, "wb", PauseKind::Rate).with_not_before(4_000),
            1_101,
        )
        .unwrap();
        assert_eq!(runs.job_status(p1, &run_a.id).unwrap().events_cursor, 1);
        assert_eq!(runs.job_status(p2, &run_b.id).unwrap().events_cursor, 2);
    }
    {
        let mut store = db.open();
        let notify = notify_with_hooks();
        let mut runs = Runs::new(&mut store, &notify);
        // 错误 owner 的失败操作不得留下事件或改变状态。
        let err = runs
            .wait(
                WaitRequest::new(&run_a.id, "wrong", PauseKind::Manual),
                1_200,
            )
            .unwrap_err();
        assert_eq!(kernel(err).code(), ErrorCode::Conflict);
        assert_eq!(
            runs.job_status(p1, &run_a.id).unwrap().events_cursor,
            1,
            "失败迁移不得追加事件"
        );
        assert_eq!(runs.get(&run_a.id).unwrap().state, StoreRunState::Waiting);

        // 恢复、完成：p1 的事件序号推进到 3。
        runs.resume_waiting(&run_a.id, "w1", 15, 5_000).unwrap();
        let done = runs
            .complete(
                &run_a.id,
                "w1",
                Some(json!({"ok":true})),
                Some(NextStep::Fix {
                    hint: "done".to_string(),
                }),
                5_001,
            )
            .unwrap();
        assert_eq!(done.state, StoreRunState::Done);
        let status = runs.job_status(p1, &run_a.id).unwrap();
        assert_eq!(status.events_cursor, 3);
        assert_eq!(status.result, Some(json!({"ok":true})));
    }

    // 事件 payload 只带原因，不带 events_cursor；事件与 outbox 同事务入队。
    let store = db.open();
    let events = store.events_after(p1, 0, Some(&run_a.id), 10).unwrap();
    assert_eq!(events.len(), 2);
    assert_eq!(events[0].event_type, "run.waiting");
    let waiting_payload: Value = serde_json::from_str(&events[0].payload).unwrap();
    assert_eq!(waiting_payload, json!({"reason": "rate"}));
    assert!(waiting_payload.get("events_cursor").is_none());
    assert_eq!(events[1].event_type, "run.done");
    let outbox = store.outbox_for_event(events[0].seq).unwrap();
    assert_eq!(outbox.len(), 1);
    assert_eq!(outbox[0].channel, "webhook:hook");
    assert_eq!(outbox[0].state, OutboxState::Pending);
    assert_eq!(stores_latest(&store, p1).unwrap(), 3);

    // 原子性：让 outbox 插入失败（触发器中止），wait 的 run 状态、checkpoint、事件必须全部回滚。
    {
        let raw = db.raw();
        raw.execute_batch(
            "CREATE TRIGGER block_outbox BEFORE INSERT ON outbox
             BEGIN SELECT RAISE(ABORT, 'outbox blocked'); END;",
        )
        .unwrap();
    }
    {
        let mut store = db.open();
        let notify = notify_with_hooks();
        let run = create(
            &mut store,
            &notify,
            p1,
            RunKind::Submit,
            "digest-rollback",
            r#"{"phase":"before"}"#,
            6_000,
        )
        .unwrap()
        .run;
        let before_events = stores_latest(&store, p1).unwrap();
        let mut runs = Runs::new(&mut store, &notify);
        runs.acquire_worker_lease(&run.id, "w", 6_000).unwrap();
        let err = runs
            .wait(
                WaitRequest::new(&run.id, "w", PauseKind::Rate)
                    .with_not_before(7_000)
                    .with_checkpoint(r#"{"phase":"after"}"#),
                6_001,
            )
            .unwrap_err();
        let k = kernel(err);
        assert!(k.http_status() >= 500, "outbox 写失败应上抛：{k:?}");

        let after = runs.get(&run.id).unwrap();
        assert_eq!(after.state, StoreRunState::Running, "状态必须回滚");
        assert_eq!(after.waiting_reason, None);
        assert_eq!(after.not_before, None);
        assert_eq!(
            after.checkpoint, r#"{"phase":"before"}"#,
            "checkpoint 必须回滚"
        );
        assert_eq!(after.lease_owner.as_deref(), Some("w"), "租约必须回滚");
        assert_eq!(after.updated_at, 6_000);
        drop(runs);
        assert_eq!(
            stores_latest(&store, p1).unwrap(),
            before_events,
            "事件必须随事务回滚"
        );
        let outbox_rows: i64 = db
            .raw()
            .query_row("SELECT COUNT(*) FROM outbox", [], |row| row.get(0))
            .unwrap();
        assert_eq!(outbox_rows, 3, "此前三条成功事件各产生一条 outbox");
    }
}

fn stores_latest(store: &Store, profile_id: i64) -> Result<i64, StoreError> {
    store.latest_event_seq(profile_id)
}

use xxt::kernel::store::StoreError;
