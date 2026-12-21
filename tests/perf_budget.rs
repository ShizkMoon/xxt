//! 轻量性能基线与预算探针，不引入新依赖。
//!
//! 用 `cargo test --test perf_budget -- --ignored --nocapture` 运行。普通测试默认忽略，
//! 避免 CI 负载造成抖动。输出 p50 / p95，仅作基线记录，不设硬性失败阈值。

use std::path::PathBuf;
use std::process::Command;
use std::sync::Arc;
use std::time::{Duration, Instant};

use serde_json::json;
use xxt::kernel::config::{Config, NotifyConfig};
use xxt::kernel::dispatcher::Context;
use xxt::kernel::events::{append, EventPayload};
use xxt::kernel::store::{NewProfile, Store};
use xxt::kernel::temp::TempRoot;
use xxt::kernel::waiter::TokioWaiter;
use xxt::kernel::FixedClock;
use xxt::packs::control::{wait_events_with, EventsWaitArgs};
use xxt_core::contract::v2::events::RunEventData;

fn percentile(sorted: &[Duration], pct: usize) -> Duration {
    if sorted.is_empty() {
        return Duration::ZERO;
    }
    let idx = (sorted.len() * pct / 100).min(sorted.len() - 1);
    sorted[idx]
}

fn report(name: &str, samples: &mut [Duration]) {
    samples.sort();
    let p50 = percentile(samples, 50);
    let p95 = percentile(samples, 95);
    println!(
        "{}",
        json!({
            "benchmark": name,
            "samples": samples.len(),
            "p50_ms": p50.as_secs_f64() * 1000.0,
            "p95_ms": p95.as_secs_f64() * 1000.0,
        })
    );
}

struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> Self {
        static NEXT: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
        let path = std::env::temp_dir().join(format!(
            "xxt-perf-{}-{}-{}",
            std::process::id(),
            tag,
            NEXT.fetch_add(1, std::sync::atomic::Ordering::SeqCst)
        ));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).expect("创建临时目录");
        Self(path)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[test]
#[ignore = "性能基线探针，按 --ignored 手动运行"]
fn baseline_manifest_cold_start_and_event_wake() {
    // 1. manifest 冷启动（真实二进制子进程 + 临时 XXT_HOME）。
    let home = TempDir::new("manifest");
    let exe = env!("CARGO_BIN_EXE_xxt");
    let mut cold = Vec::new();
    for _ in 0..5 {
        let started = Instant::now();
        let output = Command::new(exe)
            .arg("manifest")
            .env("XXT_HOME", &home.0)
            .env("XXT_LOG", "off")
            .output()
            .expect("运行 xxt manifest");
        assert!(output.status.success(), "xxt manifest 失败：{output:?}");
        cold.push(started.elapsed());
    }
    report("manifest_cold_start", &mut cold);

    // 2. events.wait 唤醒延迟：append 到等待者返回（本机事件驱动）。
    let rt = tokio::runtime::Runtime::new().expect("tokio runtime");
    let mut wake = rt.block_on(async {
        let temp = TempRoot::new();
        let dir = TempDir::new("wake");
        let db_path = dir.0.join("perf.db");
        let mut store = Store::open(&db_path).expect("open store");
        let profile = store
            .create_profile(
                NewProfile {
                    phone: "13800000000".to_string(),
                    name: String::new(),
                    uid: "uid-perf".to_string(),
                    fid: "fid-perf".to_string(),
                    cookie_blob_enc: vec![1, 2, 3],
                },
                1_760_000_000,
            )
            .expect("create profile")
            .id;
        let notify = NotifyConfig::default();
        let mut writer = Store::open(&db_path).expect("writer store");
        let mut cursor = append(
            &mut writer,
            profile,
            None,
            &EventPayload::RunDone(RunEventData { next: None }),
            &notify,
            1_760_000_000,
        )
        .expect("append seed")
        .seq;

        let mut samples = Vec::new();
        for i in 1..=20i64 {
            let writer_path = db_path.clone();
            let notify_writer = NotifyConfig::default();
            let handle = tokio::spawn(async move {
                tokio::time::sleep(Duration::from_millis(40)).await;
                let mut writer = Store::open(&writer_path).expect("writer store");
                append(
                    &mut writer,
                    profile,
                    None,
                    &EventPayload::RunDone(RunEventData { next: None }),
                    &notify_writer,
                    1_760_000_000 + i,
                )
                .expect("append event")
                .seq
            });
            let started = Instant::now();
            let mut ctx = Context::new(
                Store::open(&db_path).expect("reader store"),
                temp.clone(),
                Arc::new(FixedClock::new(1_760_000_100 + i)),
                Config::default(),
            );
            let page = wait_events_with(
                &mut ctx,
                profile,
                EventsWaitArgs {
                    after: Some(cursor),
                    run: None,
                    timeout: Some(2),
                },
                &TokioWaiter,
            )
            .await
            .expect("events.wait");
            let new_cursor = handle.await.expect("writer task");
            assert_eq!(page.events.len(), 1, "等待者应收到一条新事件");
            assert_eq!(page.events[0].seq, new_cursor);
            cursor = page.next_cursor;
            samples.push(started.elapsed().saturating_sub(Duration::from_millis(40)));
        }
        samples
    });
    report("events_wait_append_to_wake", &mut wake);
}
