//! 运行时可观测性集成测试：事件唤醒、共享指标与结构化日志。全部使用临时目录与回环，无外网。

use std::collections::BTreeMap;
use std::io::Write;
use std::path::PathBuf;
use std::process::{self, Command};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::{json, Value};

use xxt::kernel::config::{Config, NotifyConfig, WebhookConfig};
use xxt::kernel::events::{append, EventPayload};
use xxt::kernel::gate::{Gate, GateClass};
use xxt::kernel::logging::{parse_level, sanitize_text, JsonSubscriber};
use xxt::kernel::metrics::{metrics_for_path, Metrics, RunStateCounts};
use xxt::kernel::notify::dispatch_once;
use xxt::kernel::runs::{CreateRun, Runs};
use xxt::kernel::store::{NewProfile, OutboxState, Store};
use xxt::kernel::temp::TempRoot;
use xxt::kernel::waiter::TokioWaiter;
use xxt::kernel::FixedClock;
use xxt::packs::control::{wait_events_with, EventsWaitArgs};
use xxt_core::contract::v2::events::{EventRecord, RunEventData, RunWaitingData};
use xxt_core::contract::v2::manifest::PauseKind;
use xxt_core::contract::v2::RunKind;

static NEXT_CASE: AtomicU32 = AtomicU32::new(0);
const NOW: i64 = 1_760_000_000;

struct TempEnv {
    dir: PathBuf,
    db_path: PathBuf,
}

impl TempEnv {
    fn new(tag: &str) -> Self {
        let dir = std::env::temp_dir().join(format!(
            "xxt-observability-{}-{}-{}",
            process::id(),
            tag,
            NEXT_CASE.fetch_add(1, Ordering::SeqCst)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let db_path = dir.join("xxt.db");
        Store::open(&db_path).unwrap();
        Self { dir, db_path }
    }

    fn store(&self) -> Store {
        Store::open(&self.db_path).unwrap()
    }

    fn create_profile(&self, phone: &str) -> i64 {
        let mut store = self.store();
        store
            .create_profile(
                NewProfile {
                    phone: phone.to_string(),
                    name: String::new(),
                    uid: "uid-obs".to_string(),
                    fid: "fid-obs".to_string(),
                    cookie_blob_enc: vec![1, 2, 3],
                },
                NOW,
            )
            .unwrap()
            .id
    }

    fn context(&self) -> xxt::kernel::dispatcher::Context {
        xxt::kernel::dispatcher::Context::new(
            self.store(),
            TempRoot::new(),
            Arc::new(FixedClock::new(NOW + 1)),
            Config::default(),
        )
    }
}

impl Drop for TempEnv {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn append_event(env: &TempEnv, profile_id: i64, run_id: Option<&str>, now: i64) -> i64 {
    let mut store = env.store();
    append(
        &mut store,
        profile_id,
        run_id,
        &EventPayload::RunDone(RunEventData { next: None }),
        &NotifyConfig::default(),
        now,
    )
    .unwrap()
    .seq
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn events_wait_wakes_within_200ms_after_append() {
    let env = TempEnv::new("wake");
    let profile = env.create_profile("13800000001");
    let cursor = append_event(&env, profile, Some("run_base"), NOW);

    let mut ctx = env.context();
    let args = EventsWaitArgs {
        after: Some(cursor),
        run: None,
        timeout: Some(5),
    };
    let waiter = TokioWaiter;
    let join =
        tokio::spawn(async move { wait_events_with(&mut ctx, profile, args, &waiter).await });
    tokio::time::sleep(Duration::from_millis(40)).await;

    let started = Instant::now();
    let mut store = env.store();
    let appended = append(
        &mut store,
        profile,
        Some("run_wake"),
        &EventPayload::RunDone(RunEventData { next: None }),
        &NotifyConfig::default(),
        NOW + 1,
    )
    .unwrap();
    let page = tokio::time::timeout(Duration::from_secs(2), join)
        .await
        .expect("等待者按时被唤醒")
        .unwrap()
        .unwrap();
    let elapsed = started.elapsed();
    assert!(
        elapsed < Duration::from_millis(300),
        "追加到 events.wait 返回耗时 {:?}，应 <=300ms",
        elapsed
    );
    assert_eq!(page.events.len(), 1);
    assert_eq!(page.events[0].seq, appended.seq);
    assert_eq!(page.next_cursor, appended.seq);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn events_wait_timeout_returns_empty_page_without_event() {
    let env = TempEnv::new("timeout");
    let profile = env.create_profile("13800000002");
    let cursor = append_event(&env, profile, None, NOW);
    let mut ctx = env.context();
    let waiter = TokioWaiter;
    let started = Instant::now();
    let page = wait_events_with(
        &mut ctx,
        profile,
        EventsWaitArgs {
            after: Some(cursor),
            run: None,
            timeout: Some(1),
        },
        &waiter,
    )
    .await
    .unwrap();
    let elapsed = started.elapsed();
    assert!(
        elapsed >= Duration::from_millis(900),
        "应按 timeout 等待，实际 {:?}",
        elapsed
    );
    assert!(
        elapsed < Duration::from_secs(4),
        "超时返回过慢：{:?}",
        elapsed
    );
    assert!(page.events.is_empty());
    assert_eq!(page.next_cursor, cursor);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn events_wait_concurrent_waiters_wake_and_respect_run_filter() {
    let env = TempEnv::new("concurrent");
    let profile = env.create_profile("13800000003");
    let base = append_event(&env, profile, None, NOW);

    let mut joins = Vec::new();
    for _ in 0..4 {
        let mut ctx = env.context();
        let waiter = TokioWaiter;
        joins.push(tokio::spawn(async move {
            wait_events_with(
                &mut ctx,
                profile,
                EventsWaitArgs {
                    after: Some(base),
                    run: None,
                    timeout: Some(5),
                },
                &waiter,
            )
            .await
        }));
    }
    tokio::time::sleep(Duration::from_millis(40)).await;
    let started = Instant::now();
    let mut store = env.store();
    let appended = append(
        &mut store,
        profile,
        None,
        &EventPayload::RunDone(RunEventData { next: None }),
        &NotifyConfig::default(),
        NOW + 1,
    )
    .unwrap();
    for join in joins {
        let page = tokio::time::timeout(Duration::from_secs(2), join)
            .await
            .expect("并发等待者被唤醒")
            .unwrap()
            .unwrap();
        assert_eq!(page.events.len(), 1);
        assert_eq!(page.events[0].seq, appended.seq);
    }
    assert!(
        started.elapsed() < Duration::from_millis(300),
        "并发等待者唤醒应 <=300ms，实际 {:?}",
        started.elapsed()
    );

    // run 过滤：先来不匹配的 run（唤醒后继续等），再来匹配 run。
    let base2 = env.store().latest_event_seq(profile).unwrap();
    let mut ctx = env.context();
    let waiter = TokioWaiter;
    let join = tokio::spawn(async move {
        wait_events_with(
            &mut ctx,
            profile,
            EventsWaitArgs {
                after: Some(base2),
                run: Some("run_target".to_string()),
                timeout: Some(5),
            },
            &waiter,
        )
        .await
    });
    tokio::time::sleep(Duration::from_millis(40)).await;
    let mut store = env.store();
    append(
        &mut store,
        profile,
        Some("run_other"),
        &EventPayload::RunWaiting(RunWaitingData {
            reason: PauseKind::Answer,
            cause: None,
        }),
        &NotifyConfig::default(),
        NOW + 2,
    )
    .unwrap();
    tokio::time::sleep(Duration::from_millis(40)).await;
    let started = Instant::now();
    let target = append(
        &mut store,
        profile,
        Some("run_target"),
        &EventPayload::RunDone(RunEventData { next: None }),
        &NotifyConfig::default(),
        NOW + 3,
    )
    .unwrap();
    let page = tokio::time::timeout(Duration::from_secs(2), join)
        .await
        .expect("run 过滤等待者被唤醒")
        .unwrap()
        .unwrap();
    assert!(
        started.elapsed() < Duration::from_millis(300),
        "run 过滤唤醒应 <=300ms"
    );
    assert_eq!(page.events.len(), 1);
    assert_eq!(page.events[0].seq, target.seq);
    assert_eq!(page.events[0].run_id.as_deref(), Some("run_target"));
    let record: EventRecord = serde_json::from_value(json!(page.events[0])).unwrap();
    assert_eq!(record.seq, target.seq);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn events_wait_isolates_profiles_and_wakes_by_notification() {
    let env = TempEnv::new("profile-wake");
    let first_profile = env.create_profile("13800000006");
    let second_profile = env.create_profile("13800000007");
    let cursor = append_event(&env, first_profile, Some("run_base"), NOW);

    let mut ctx = env.context();
    let args = EventsWaitArgs {
        after: Some(cursor),
        run: None,
        timeout: Some(5),
    };
    let waiter = TokioWaiter;
    let join =
        tokio::spawn(async move { wait_events_with(&mut ctx, first_profile, args, &waiter).await });
    tokio::time::sleep(Duration::from_millis(40)).await;

    let other = append_event(&env, second_profile, Some("run_other"), NOW + 1);
    tokio::time::sleep(Duration::from_millis(30)).await;
    assert!(
        !join.is_finished(),
        "其他 profile 的事件 {} 不应让等待返回",
        other
    );

    let started = Instant::now();
    let target = append_event(&env, first_profile, Some("run_target"), NOW + 2);
    let page = tokio::time::timeout(Duration::from_secs(2), join)
        .await
        .expect("目标 profile 事件应唤醒等待")
        .unwrap()
        .unwrap();
    let elapsed = started.elapsed();
    assert!(
        elapsed < Duration::from_millis(100),
        "通知唤醒耗时 {:?} 应 <100ms（兜底轮询为 100ms）",
        elapsed
    );
    assert_eq!(page.events.len(), 1);
    assert_eq!(page.events[0].seq, target);
    assert_eq!(page.events[0].profile_id, first_profile);
}

#[tokio::test]
async fn metrics_record_gate_waits_outbox_retries_and_run_takeovers() {
    let env = TempEnv::new("metrics");
    let profile = env.create_profile("13800000004");

    // Gate 等待指标。
    let gate = Gate::new(env.store());
    let _permit = gate
        .reserve(profile, "endpoint:obs", GateClass::Auth)
        .unwrap();
    let err = gate
        .reserve(profile, "endpoint:obs", GateClass::Auth)
        .unwrap_err();
    assert!(matches!(err, xxt::kernel::gate::GateError::Wait { .. }));
    let metrics = gate.metrics();
    let text = metrics.render(true, &RunStateCounts::default());
    assert!(
        text.contains("xxt_gate_wait_seconds_count{reason=\"wait\"} 1"),
        "gate wait histogram missing:\n{text}"
    );
    assert!(text.contains("xxt_gate_waits_total{reason=\"wait\"} 1"));
    assert!(text.contains("# TYPE xxt_gate_wait_seconds histogram"));

    // Runs 租约过期接管计数。
    let mut store = env.store();
    let created = Runs::new(&mut store, &NotifyConfig::default())
        .create_or_reuse(
            CreateRun {
                profile_id: profile,
                kind: RunKind::Study,
                input_digest: "obs-input-digest".to_string(),
                checkpoint: "{}".to_string(),
            },
            NOW,
        )
        .unwrap();
    Runs::new(&mut store, &NotifyConfig::default())
        .acquire_lease(&created.run.id, "owner-a", 10, NOW)
        .unwrap();
    Runs::new(&mut store, &NotifyConfig::default())
        .takeover_expired_lease(&created.run.id, "owner-b", 10, NOW + 11)
        .unwrap();
    let text = metrics.render(true, &RunStateCounts::default());
    assert!(
        text.contains("xxt_run_lease_takeovers_total 1"),
        "takeover counter missing:\n{text}"
    );
    // 生产 worker 路径：租约过期后 acquire_worker_lease 接管也要计数。
    Runs::new(&mut store, &NotifyConfig::default())
        .acquire_worker_lease(&created.run.id, "worker-c", NOW + 22)
        .unwrap();
    let text = metrics.render(true, &RunStateCounts::default());
    assert!(
        text.contains("xxt_run_lease_takeovers_total 2"),
        "worker takeover counter missing:\n{text}"
    );

    // Outbox 投递失败（非法 URL，不发起网络连接）→ retry 延迟与计数。
    let secret_path = env.dir.join("webhook.secret");
    std::fs::write(&secret_path, b"test-secret").unwrap();
    let mut webhooks = BTreeMap::new();
    webhooks.insert(
        "ops".to_string(),
        WebhookConfig {
            url: "not-a-valid-url".to_string(),
            secret_file: Some(secret_path),
            secret_env: None,
            events: vec![xxt_core::contract::v2::EventType::RunDone],
        },
    );
    let notify = NotifyConfig {
        max_attempts: 3,
        webhooks,
    };
    let mut store = env.store();
    append(
        &mut store,
        profile,
        None,
        &EventPayload::RunDone(RunEventData { next: None }),
        &notify,
        NOW + 20,
    )
    .unwrap();
    let entry = dispatch_once(&notify, &mut store, NOW + 20)
        .await
        .unwrap()
        .expect("应有待投递 outbox 行");
    assert_eq!(
        entry.state,
        OutboxState::Pending,
        "失败行应回到 pending 重试"
    );
    let text = metrics_for_path(&env.db_path)
        .expect("指标实例已按路径登记")
        .render(true, &RunStateCounts::default());
    assert!(
        text.contains("xxt_outbox_delivery_seconds_count{outcome=\"retry\"} 1"),
        "outbox histogram missing:\n{text}"
    );
    assert!(text.contains("xxt_outbox_retries_total 1"));
    assert!(text.contains("xxt_outbox_deliveries_total{outcome=\"retry\"} 1"));
}

#[test]
fn gate_metrics_are_shared_for_same_database_path() {
    let env = TempEnv::new("gate-shared");
    let profile = env.create_profile("13800000005");
    let gate_a = Gate::new(env.store());
    let gate_b = Gate::new(env.store());
    assert!(
        Arc::ptr_eq(&gate_a.metrics(), &gate_b.metrics()),
        "同路径第二次构造应复用存活指标实例"
    );
    let _permit = gate_b
        .reserve(profile, "endpoint:shared", GateClass::Auth)
        .unwrap();
    let err = gate_b
        .reserve(profile, "endpoint:shared", GateClass::Auth)
        .unwrap_err();
    assert!(matches!(err, xxt::kernel::gate::GateError::Wait { .. }));
    let text = gate_a.metrics().render(false, &RunStateCounts::default());
    assert!(
        text.contains("xxt_gate_waits_total{reason=\"wait\"} 1"),
        "两处观测应写入同一指标:\n{text}"
    );
}

#[derive(Clone, Default)]
struct SharedBuffer(Arc<Mutex<Vec<u8>>>);

impl Write for SharedBuffer {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

#[test]
fn structured_logging_filters_redacts_and_keeps_json_contract() {
    assert_eq!(
        parse_level("DEBUG"),
        Some(tracing::level_filters::LevelFilter::DEBUG)
    );
    assert_eq!(parse_level("bogus"), None);
    assert!(!sanitize_text("password=hunter2").contains("hunter2"));

    let buffer = SharedBuffer::default();
    let subscriber = JsonSubscriber::with_writer(
        tracing::level_filters::LevelFilter::WARN,
        Box::new(buffer.clone()),
    );
    tracing::subscriber::with_default(subscriber, || {
        tracing::warn!(
            token = "tok-secret-1",
            password = "pw-secret",
            cookie = "cookie-secret",
            answer = "answer-secret",
            phone = "13800000099",
            latitude = 30.123,
            longitude = 120.456,
            address = "secret-address",
            context = "secret-context",
            code = "RateLimited",
            error = "upstream token=err-secret-9 failed",
            run = "run-obs-77",
            challenge_id = "challenge-obs-88",
            path = "https://alice:pw@example.com/a?cookie=path-cookie",
            "请求失败"
        );
        tracing::debug!(token = "debug-secret", "不应输出");
        tracing::warn!("https://alice:pass@example.com/a?token=tok-query&cookie=c 失败");
        tracing::warn!("token=tok-inline phone=13800000098 answer=A2");
    });
    let text = String::from_utf8(buffer.0.lock().unwrap().clone()).unwrap();
    for forbidden in [
        "tok-secret-1",
        "pw-secret",
        "cookie-secret",
        "answer-secret",
        "13800000099",
        "30.123",
        "120.456",
        "secret-address",
        "secret-context",
        "debug-secret",
        "alice:pass",
        "tok-query",
        "tok-inline",
        "13800000098",
        "A2",
        "err-secret-9",
        "alice:pw",
        "path-cookie",
    ] {
        assert!(
            !text.contains(forbidden),
            "日志泄漏敏感值 {forbidden}: {text}"
        );
    }
    let lines: Vec<&str> = text.lines().collect();
    assert_eq!(lines.len(), 3, "debug 事件应被级别过滤：{text}");
    for line in &lines {
        let value: Value = serde_json::from_str(line).expect("每行必须是合法 JSON");
        assert!(value["ts"].is_u64());
        assert_eq!(value["level"], "WARN");
        assert!(value["target"].is_string());
        assert!(value["message"].is_string());
    }
    let first: Value = serde_json::from_str(lines[0]).unwrap();
    assert_eq!(first["message"], "请求失败");
    assert_eq!(first["fields"]["code"], "RateLimited");
    assert_eq!(first["fields"]["run"], "run-obs-77");
    assert_eq!(first["fields"]["challenge_id"], "challenge-obs-88");
    let error_field = first["fields"]["error"].as_str().unwrap();
    assert!(error_field.contains("upstream"), "{error_field}");
    assert!(!error_field.contains("err-secret-9"), "{error_field}");
    let path_field = first["fields"]["path"].as_str().unwrap();
    assert!(path_field.contains("[redacted]"), "{path_field}");
    assert!(!path_field.contains("path-cookie"), "{path_field}");
    assert!(first.get("token").is_none());
    assert!(first["fields"].get("token").is_none());
}

#[test]
fn metrics_registry_isolated_per_database_path() {
    let env = TempEnv::new("isolated");
    let metrics = Arc::new(Metrics::new());
    xxt::kernel::metrics::register_metrics_for_path(&env.db_path, &metrics);
    let looked = metrics_for_path(&env.db_path).expect("registered");
    assert!(Arc::ptr_eq(&metrics, &looked));
}

#[test]
fn cli_stdout_stays_pure_json_when_debug_logging_enabled() {
    let env = TempEnv::new("cli-log");
    let out = Command::new(env!("CARGO_BIN_EXE_xxt"))
        .arg("manifest")
        .env("XXT_HOME", &env.dir)
        .env("XXT_LOG", "debug")
        .output()
        .expect("执行 xxt manifest");
    let stdout = String::from_utf8(out.stdout).expect("stdout UTF-8");
    let value: Value = serde_json::from_str(stdout.trim())
        .unwrap_or_else(|err| panic!("stdout 不是单个 JSON 对象：{err}；原文：{stdout}"));
    assert!(value.is_object());
    let stderr = String::from_utf8(out.stderr).expect("stderr UTF-8");
    for line in stderr.lines().filter(|line| !line.trim().is_empty()) {
        let parsed: Value = serde_json::from_str(line)
            .unwrap_or_else(|err| panic!("stderr 日志不是 JSON 行：{err}；原文：{line}"));
        assert!(
            parsed["ts"].is_u64() && parsed["level"].is_string() && parsed["target"].is_string()
        );
    }
}
