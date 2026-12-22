//! `xxt serve` 后台角色（设计 §5.9）：worker supervisor 与 GC。
//!
//! - worker supervisor：默认 `limits.workers=4` 并发，复用 `__worker` 的
//!   [`run_worker_with_owner`](crate::packs::control::worker::run_worker_with_owner) 调度到期
//!   waiting run 与租约过期的 running run（启动首轮即恢复）。停机时停止领新活，限时等待在途
//!   worker 到安全点；超时取消任务后用同一 owner 释放租约，下次启动可接管。
//! - GC：复用 `temp.clean` 清理 TempRoot（7 天 / Agent 24 h 保护集），并按保留窗口裁剪
//!   `events`（7 天且每 profile 最新 10000 行；仍在 pending/delivering outbox 引用的事件除外）
//!   与清理过期的 delivered/dead outbox 行。

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::Duration;

use rusqlite::{params, TransactionBehavior};
use tokio::sync::{watch, Semaphore};
use tokio::task::JoinHandle;

use crate::kernel::config::Config;
use crate::kernel::dispatcher::Context;
use crate::kernel::error::KernelError;
use crate::kernel::events::EventNotify;
use crate::kernel::runs::Runs;
use crate::kernel::services::RuntimeServices;
use crate::kernel::store::{RunState, Store, WaitingReason};
use crate::kernel::temp::TempRoot;
use crate::kernel::{random_hex, unix_now, SystemClock};
use crate::packs::control::temp_clean::{temp_clean, TempCleanArgs};
use crate::packs::control::worker::{run_worker_with_owner, WorkerOptions};
use crate::packs::control::{EVENTS_RETENTION_DAYS, EVENTS_RETENTION_ROWS, EVENTS_RETENTION_SECS};

/// worker supervisor 扫描间隔（毫秒）。
pub(crate) const WORKER_POLL_MILLIS: u64 = 200;
/// 停机等待在途 worker 到达安全点的上限（秒）；超时后取消并释放租约。
pub(crate) const WORKER_SHUTDOWN_WAIT_SECS: u64 = 2;
/// GC 周期（秒）。
pub(crate) const GC_INTERVAL_SECS: u64 = 3600;

struct RunningTask {
    owner: String,
    handle: JoinHandle<()>,
}

async fn wait_shutdown(rx: &mut watch::Receiver<bool>) {
    if *rx.borrow() {
        return;
    }
    loop {
        if rx.changed().await.is_err() {
            return;
        }
        if *rx.borrow() {
            return;
        }
    }
}

fn is_worker_candidate(state: RunState, waiting_reason: Option<WaitingReason>) -> bool {
    match state {
        RunState::Running => true,
        RunState::Waiting => !matches!(waiting_reason, None | Some(WaitingReason::Answer)),
        _ => false,
    }
}

fn candidate_run_ids(store: &Store, now: i64) -> Result<Vec<String>, KernelError> {
    let mut ids = Vec::new();
    let mut seen = HashSet::new();
    for run in store
        .due_waiting_runs(None, now)
        .map_err(KernelError::from)?
    {
        if is_worker_candidate(run.state, run.waiting_reason) && seen.insert(run.id.clone()) {
            ids.push(run.id);
        }
    }
    for run in store
        .stale_running_runs(None, now)
        .map_err(KernelError::from)?
    {
        if is_worker_candidate(run.state, run.waiting_reason) && seen.insert(run.id.clone()) {
            ids.push(run.id);
        }
    }
    Ok(ids)
}

async fn reap_finished(tasks: &mut HashMap<String, RunningTask>) {
    let done: Vec<String> = tasks
        .iter()
        .filter(|(_, task)| task.handle.is_finished())
        .map(|(run_id, _)| run_id.clone())
        .collect();
    for run_id in done {
        if let Some(task) = tasks.remove(&run_id) {
            let _ = task.handle.await;
        }
    }
}

async fn release_remaining_leases(
    db_path: &std::path::Path,
    config: &Config,
    tasks: Vec<(String, RunningTask)>,
) {
    for (run_id, task) in tasks {
        task.handle.abort();
        let _ = task.handle.await;
        let Ok(mut store) = Store::open(db_path) else {
            continue;
        };
        let mut runs = Runs::new(&mut store, &config.notify);
        let _ = runs.release_lease(&run_id, &task.owner, unix_now());
    }
}

/// serve 进程内 worker supervisor 循环；启动首轮即扫描到期 / 过期租约 run。
pub(crate) async fn run_worker_supervisor(
    db_path: std::path::PathBuf,
    config: Config,
    services: Arc<RuntimeServices>,
    events: Arc<EventNotify>,
    mut shutdown: watch::Receiver<bool>,
) -> Result<(), KernelError> {
    let concurrency = config.limits.workers.max(1) as usize;
    let semaphore = Arc::new(Semaphore::new(concurrency));
    let mut tasks: HashMap<String, RunningTask> = HashMap::new();
    let mut scan_backoff_ms = 100u64;
    // 复用同一条连接扫描，避免每 200 ms 重开库并重跑连接级 PRAGMA。
    let mut store: Option<Store> = None;
    // 进程内事件通知（命令完成、worker 完成、全局事件写入）立即触发重扫。
    let mut events_rx = events.subscribe();

    loop {
        reap_finished(&mut tasks).await;
        if *shutdown.borrow() {
            break;
        }
        if store.is_none() {
            match Store::open(&db_path) {
                Ok(opened) => store = Some(opened),
                Err(err) => {
                    let code = KernelError::from(err).code();
                    tracing::warn!(
                        code = code.as_str(),
                        "serve worker supervisor 打开数据库失败，退避重试"
                    );
                    let delay = Duration::from_millis(scan_backoff_ms);
                    scan_backoff_ms = (scan_backoff_ms * 2).min(5_000);
                    let _ = sleep_or_shutdown_scan(&mut shutdown, delay).await;
                    continue;
                }
            }
        }
        let candidates = match store.as_ref().map(|s| candidate_run_ids(s, unix_now())) {
            Some(Ok(candidates)) => {
                scan_backoff_ms = 100;
                candidates
            }
            Some(Err(err)) => {
                // 单轮 DB 瞬时错误不退出 supervisor：丢弃连接，有界退避后重开重扫。
                store = None;
                tracing::warn!(
                    code = err.code().as_str(),
                    "serve worker supervisor 扫描失败，退避重试"
                );
                let delay = Duration::from_millis(scan_backoff_ms);
                scan_backoff_ms = (scan_backoff_ms * 2).min(5_000);
                let _ = sleep_or_shutdown_scan(&mut shutdown, delay).await;
                continue;
            }
            None => continue,
        };
        for run_id in candidates {
            if *shutdown.borrow() {
                break;
            }
            if tasks.contains_key(&run_id) {
                continue;
            }
            let Ok(permit) = Arc::clone(&semaphore).try_acquire_owned() else {
                break;
            };
            let owner = format!("serve-worker:{}", random_hex(12));
            let db_path = db_path.clone();
            let config = config.clone();
            let services = Arc::clone(&services);
            let events = Arc::clone(&events);
            let spawn_run_id = run_id.clone();
            let spawn_owner = owner.clone();
            let handle = tokio::spawn(async move {
                let _permit = permit;
                let outcome = async {
                    let store = Store::open(&db_path).map_err(KernelError::from)?;
                    let mut ctx = Context::new(
                        store,
                        TempRoot::new(),
                        Arc::new(SystemClock),
                        config.clone(),
                    )
                    .with_services(services);
                    run_worker_with_owner(
                        &mut ctx,
                        &spawn_run_id,
                        &spawn_owner,
                        WorkerOptions::default(),
                    )
                    .await
                }
                .await;
                if let Err(err) = outcome {
                    tracing::debug!(
                        run_id = %spawn_run_id,
                        code = err.code().as_str(),
                        "serve worker 结束于错误"
                    );
                }
                events.notify();
            });
            tasks.insert(run_id, RunningTask { owner, handle });
        }
        if *shutdown.borrow() {
            break;
        }
        wait_scan_or_wake(&mut shutdown, &mut events_rx).await;
    }

    // 停机：等待到安全点；超时取消并用同一 owner 释放租约。
    let deadline = tokio::time::Instant::now() + Duration::from_secs(WORKER_SHUTDOWN_WAIT_SECS);
    loop {
        reap_finished(&mut tasks).await;
        if tasks.is_empty() || tokio::time::Instant::now() >= deadline {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let remaining: Vec<(String, RunningTask)> = tasks.drain().collect();
    release_remaining_leases(&db_path, &config, remaining).await;
    Ok(())
}

async fn wait_scan_or_wake(
    shutdown: &mut watch::Receiver<bool>,
    events_rx: &mut watch::Receiver<u64>,
) {
    let delay = Duration::from_millis(WORKER_POLL_MILLIS);
    if *shutdown.borrow() {
        return;
    }
    tokio::select! {
        _ = tokio::time::sleep(delay) => {}
        _ = wait_shutdown(shutdown) => {}
        changed = events_rx.changed() => {
            if changed.is_ok() {
                // 10 ms 合并同一批命令/worker 连续写入的通知，避免每次事件都重扫。
                tokio::select! {
                    _ = tokio::time::sleep(Duration::from_millis(10)) => {}
                    _ = wait_shutdown(shutdown) => {}
                }
            } else {
                tokio::select! {
                    _ = tokio::time::sleep(delay) => {}
                    _ = wait_shutdown(shutdown) => {}
                }
            }
        }
    }
}

/// 错误退避：只等待定时器或停机信号，不被事件通知提前唤醒。
async fn sleep_or_shutdown_scan(shutdown: &mut watch::Receiver<bool>, delay: Duration) {
    let mut rx = shutdown.clone();
    tokio::select! {
        _ = tokio::time::sleep(delay) => {}
        _ = wait_shutdown(&mut rx) => {}
    }
}

fn gc_once_blocking(
    db_path: &std::path::Path,
    temp: TempRoot,
    config: Config,
    services: Arc<RuntimeServices>,
) -> Result<(), KernelError> {
    let store = Store::open(db_path).map_err(KernelError::from)?;
    let mut ctx = Context::new(store, temp, Arc::new(SystemClock), config).with_services(services);
    temp_clean(
        &mut ctx,
        TempCleanArgs {
            older_than: Some(format!("{EVENTS_RETENTION_DAYS}d")),
            dry_run: false,
        },
    )?;

    let cutoff = unix_now().saturating_sub(EVENTS_RETENTION_SECS);
    let mut conn = rusqlite::Connection::open(db_path)
        .map_err(|err| KernelError::internal(format!("GC 打开数据库失败：{err}")))?;
    conn.busy_timeout(Duration::from_secs(5))
        .map_err(|err| KernelError::internal(format!("GC 设置 busy_timeout 失败：{err}")))?;
    let tx = conn
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(|err| KernelError::internal(format!("GC 开启事务失败：{err}")))?;
    tx.execute(
        "DELETE FROM outbox
         WHERE state IN ('delivered', 'dead') AND created_at < ?1",
        params![cutoff],
    )
    .map_err(|err| KernelError::internal(format!("GC 清理 outbox 失败：{err}")))?;
    let profile_ids: Vec<i64> = {
        let mut stmt = tx
            .prepare("SELECT DISTINCT profile_id FROM events")
            .map_err(|err| KernelError::internal(format!("GC 查询 profile 失败：{err}")))?;
        let rows = stmt
            .query_map([], |row| row.get(0))
            .map_err(|err| KernelError::internal(format!("GC 查询 profile 失败：{err}")))?;
        let mut ids = Vec::new();
        for row in rows {
            ids.push(
                row.map_err(|err| KernelError::internal(format!("GC 读取 profile 失败：{err}")))?,
            );
        }
        ids
    };
    for profile_id in profile_ids {
        tx.execute(
            "DELETE FROM events
             WHERE profile_id = ?1
               AND seq NOT IN (
                   SELECT seq FROM events
                   WHERE profile_id = ?1 AND created_at >= ?2
                   ORDER BY seq DESC LIMIT ?3
               )
               AND NOT EXISTS (
                   SELECT 1 FROM outbox
                   WHERE outbox.event_seq = events.seq
                     AND outbox.state IN ('pending', 'delivering')
               )",
            params![profile_id, cutoff, EVENTS_RETENTION_ROWS],
        )
        .map_err(|err| KernelError::internal(format!("GC 清理 events 失败：{err}")))?;
    }
    tx.commit()
        .map_err(|err| KernelError::internal(format!("GC 提交失败：{err}")))?;
    Ok(())
}

/// serve 进程内 GC 循环：按小时周期执行，收到 shutdown 退出。
///
/// 首轮等到一个完整周期之后：`temp.clean` 会删除空的 profile 目录，启动瞬间与并发请求
/// （尤其是新建 staging / asset scope）竞争会删掉刚建的空目录，故不在启动阶段扫描。
pub(crate) async fn run_gc_loop(
    db_path: std::path::PathBuf,
    temp: TempRoot,
    config: Config,
    services: Arc<RuntimeServices>,
    mut shutdown: watch::Receiver<bool>,
) -> Result<(), KernelError> {
    let sleep = tokio::time::sleep(Duration::from_secs(GC_INTERVAL_SECS));
    tokio::pin!(sleep);
    tokio::select! {
        _ = &mut sleep => {}
        _ = wait_shutdown(&mut shutdown) => return Ok(()),
    }
    loop {
        let db = db_path.clone();
        let temp = temp.clone();
        let config = config.clone();
        let services = Arc::clone(&services);
        let outcome =
            tokio::task::spawn_blocking(move || gc_once_blocking(&db, temp, config, services))
                .await
                .map_err(|err| KernelError::internal(format!("GC 任务失败：{err}")))?;
        if let Err(err) = outcome {
            tracing::warn!(code = err.code().as_str(), "serve GC 失败");
        }
        if *shutdown.borrow() {
            return Ok(());
        }
        let sleep = tokio::time::sleep(Duration::from_secs(GC_INTERVAL_SECS));
        tokio::pin!(sleep);
        tokio::select! {
            _ = &mut sleep => {}
            _ = wait_shutdown(&mut shutdown) => return Ok(()),
        }
    }
}
