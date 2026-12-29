//! serve 后台监督：worker 回收、租约清扫与临时目录 GC。

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::Duration;

use rusqlite::{TransactionBehavior, params};
use tokio::sync::{Semaphore, watch};
use tokio::task::JoinHandle;

use crate::control::temp_clean::{TempCleanArgs, temp_clean};
use crate::control::worker::{WorkerOptions, run_worker_with_owner};
use crate::control::{EVENTS_RETENTION_DAYS, EVENTS_RETENTION_ROWS, EVENTS_RETENTION_SECS};
use crate::kernel::config::Config;
use crate::kernel::dispatcher::Context;
use crate::kernel::error::{ErrorCode, KernelError};
use crate::kernel::events::EventNotify;
use crate::kernel::runs::Runs;
use crate::kernel::store::{RunState, Store, WaitingReason};
use crate::kernel::temp::TempRoot;
use crate::kernel::{SystemClock, random_hex, unix_now};
use crate::services::RuntimeServices;

pub(crate) const WORKER_POLL_MILLIS: u64 = 200;
pub(crate) const WORKER_SHUTDOWN_WAIT_SECS: u64 = 2;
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

fn is_worker_candidate(
    state: RunState,
    waiting_reason: Option<WaitingReason>,
    has_open_challenge: bool,
) -> bool {
    if has_open_challenge {
        return false;
    }
    match state {
        RunState::Running => true,
        RunState::Waiting => !matches!(waiting_reason, None | Some(WaitingReason::Answer)),
        _ => false,
    }
}

fn is_challenge_wait_conflict(err: &KernelError) -> bool {
    let details = err.details();
    err.code() == ErrorCode::Conflict
        && details.is_some_and(|details| {
            details
                .get("waiting_reason")
                .and_then(|reason| reason.as_str())
                == Some("captcha")
                && details.get("challenge_state").is_some()
        })
}

fn push_candidates(
    store: &Store,
    runs: Vec<crate::kernel::store::Run>,
    now: i64,
    ids: &mut Vec<String>,
    seen: &mut HashSet<String>,
) -> Result<(), KernelError> {
    for run in runs {
        let open_challenge = store
            .open_challenge_for_run(run.profile_id, &run.id, now)
            .map_err(KernelError::from)?
            .is_some();
        if is_worker_candidate(run.state, run.waiting_reason, open_challenge)
            && seen.insert(run.id.clone())
        {
            ids.push(run.id);
        }
    }
    Ok(())
}

fn candidate_run_ids(store: &Store, now: i64) -> Result<Vec<String>, KernelError> {
    let mut ids = Vec::new();
    let mut seen = HashSet::new();
    let due = store
        .due_waiting_runs(None, now)
        .map_err(KernelError::from)?;
    push_candidates(store, due, now, &mut ids, &mut seen)?;
    let stale = store
        .stale_running_runs(None, now)
        .map_err(KernelError::from)?;
    push_candidates(store, stale, now, &mut ids, &mut seen)?;
    Ok(ids)
}

async fn scan_backoff(
    shutdown: &mut watch::Receiver<bool>,
    backoff_ms: &mut u64,
    code: &str,
    message: &str,
) {
    tracing::warn!(code, "{message}");
    let delay = Duration::from_millis(*backoff_ms);
    *backoff_ms = (*backoff_ms * 2).min(5_000);
    let _ = sleep_or_shutdown_scan(shutdown, delay).await;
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
    let mut store: Option<Store> = None;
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
                    scan_backoff(
                        &mut shutdown,
                        &mut scan_backoff_ms,
                        code.as_str(),
                        "serve worker supervisor 打开数据库失败，退避重试",
                    )
                    .await;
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
                store = None;
                scan_backoff(
                    &mut shutdown,
                    &mut scan_backoff_ms,
                    err.code().as_str(),
                    "serve worker supervisor 扫描失败，退避重试",
                )
                .await;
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
                let mut notify_after = true;
                if let Err(err) = &outcome {
                    if is_challenge_wait_conflict(err) {
                        notify_after = false;
                    }
                    tracing::debug!(
                        run_id = %spawn_run_id,
                        code = err.code().as_str(),
                        "serve worker 结束于错误"
                    );
                }
                if notify_after {
                    events.notify();
                }
            });
            tasks.insert(run_id, RunningTask { owner, handle });
        }
        if *shutdown.borrow() {
            break;
        }
        wait_scan_or_wake(&mut shutdown, &mut events_rx).await;
    }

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
            let pause = if changed.is_ok() { Duration::from_millis(10) } else { delay };
            let _ = sleep_or_shutdown_scan(shutdown, pause).await;
        }
    }
}

async fn sleep_or_shutdown_scan(shutdown: &mut watch::Receiver<bool>, delay: Duration) {
    let mut rx = shutdown.clone();
    tokio::select! {
        _ = tokio::time::sleep(delay) => {}
        _ = wait_shutdown(&mut rx) => {}
    }
}

fn gc_error(action: &str) -> impl FnOnce(rusqlite::Error) -> KernelError + '_ {
    move |err| KernelError::internal(format!("GC {action}失败：{err}"))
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
    let mut conn = rusqlite::Connection::open(db_path).map_err(gc_error("打开数据库"))?;
    conn.busy_timeout(Duration::from_secs(5))
        .map_err(gc_error("设置 busy_timeout "))?;
    let tx = conn
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(gc_error("开启事务"))?;
    tx.execute(
        "DELETE FROM outbox
         WHERE state IN ('delivered', 'dead') AND created_at < ?1",
        params![cutoff],
    )
    .map_err(gc_error("清理 outbox "))?;
    let profile_ids: Vec<i64> = {
        let mut stmt = tx
            .prepare("SELECT DISTINCT profile_id FROM events")
            .map_err(gc_error("查询 profile "))?;
        let rows = stmt
            .query_map([], |row| row.get(0))
            .map_err(gc_error("查询 profile "))?;
        rows.collect::<Result<Vec<i64>, _>>()
            .map_err(gc_error("读取 profile "))?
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
        .map_err(gc_error("清理 events "))?;
    }
    tx.commit().map_err(gc_error("提交"))?;
    Ok(())
}

pub(crate) async fn run_gc_loop(
    db_path: std::path::PathBuf,
    temp: TempRoot,
    config: Config,
    services: Arc<RuntimeServices>,
    mut shutdown: watch::Receiver<bool>,
) -> Result<(), KernelError> {
    loop {
        let sleep = tokio::time::sleep(Duration::from_secs(GC_INTERVAL_SECS));
        tokio::pin!(sleep);
        tokio::select! {
            _ = &mut sleep => {}
            _ = wait_shutdown(&mut shutdown) => return Ok(()),
        }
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
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn challenge_wait_predicates_fail_closed() {
        assert!(!is_worker_candidate(
            RunState::Waiting,
            Some(WaitingReason::Captcha),
            true
        ));
        assert!(is_worker_candidate(
            RunState::Waiting,
            Some(WaitingReason::Captcha),
            false
        ));
        let conflict = KernelError::new(ErrorCode::Conflict, "等待验证码").with_details(
            serde_json::json!({ "waiting_reason": "captcha", "challenge_state": "pending" }),
        );
        assert!(is_challenge_wait_conflict(&conflict));
        assert!(!is_challenge_wait_conflict(&KernelError::new(
            ErrorCode::Conflict,
            "其他冲突"
        )));
    }
}
