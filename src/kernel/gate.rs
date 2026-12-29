//! 请求节流闸门：限速预算、抖动退避与探测窗口。

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{SystemTime, UNIX_EPOCH};

use rand::rngs::StdRng;
use rand::{Rng as _, SeedableRng as _};
use rusqlite::{OptionalExtension, Transaction, TransactionBehavior, params};

use crate::kernel::error::{ErrorCode, KernelError, NextStep};
use crate::kernel::metrics::{self, Metrics};
use crate::kernel::store::Store;

pub const JITTER_SEED: u64 = 42;
pub const PROBE_AFTER_BASE_SECS: i64 = 60;
pub const PROBE_AFTER_MAX_SECS: i64 = 1800;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Budget {
    pub min_interval_ms: u64,
    pub burst: u32,
    pub jitter_ms: u64,
}

const fn budget(min_interval_ms: u64, burst: u32, jitter_ms: u64) -> Budget {
    Budget {
        min_interval_ms,
        burst,
        jitter_ms,
    }
}

pub const DEFAULT_BUDGETS: [Budget; 6] = [
    budget(2_000, 1, 0),
    budget(900, 2, 360),
    budget(600, 3, 240),
    budget(2_100, 1, 840),
    budget(400, 2, 0),
    budget(3_000, 1, 0),
];

macro_rules! gate_classes {
    ($($variant:ident = $value:expr),*) => {
        #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
        pub enum GateClass { $($variant = $value),* }

        impl GateClass {
            pub const ALL: [GateClass; 6] = [$(GateClass::$variant),*];

            pub const fn as_str(self) -> &'static str {
                match self { $(GateClass::$variant => stringify!($variant)),* }
            }

            pub fn parse(raw: &str) -> Option<Self> {
                Self::ALL.iter().copied().find(|class| class.as_str() == raw)
            }

            pub const fn index(self) -> usize {
                self as usize
            }
        }
    };
}

gate_classes! { Auth = 0, Page = 1, List = 2, Media = 3, Binary = 4, Write = 5 }

pub trait GateClock: Send + Sync {
    fn now_ms(&self) -> i64;
}

#[derive(Debug, Clone, Copy, Default)]
pub struct SystemGateClock;

impl GateClock for SystemGateClock {
    fn now_ms(&self) -> i64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|elapsed| elapsed.as_millis() as i64)
            .unwrap_or(0)
    }
}

#[derive(Debug, thiserror::Error)]
pub enum GateError {
    #[error("本地节奏预算未到点：还需等待 {wait_ms} 毫秒")]
    Wait { until_ms: i64, wait_ms: i64 },
    #[error("端点退避未到期（连续命中 {strikes} 次）：还需等待 {wait_ms} 毫秒")]
    Backoff {
        until_ms: i64,
        wait_ms: i64,
        strikes: i64,
    },
    #[error("非法参数：{0}")]
    InvalidInput(String),
    #[error("读写 gates 失败：{0}")]
    Sqlite(#[from] rusqlite::Error),
}

impl GateError {
    pub fn retry_after_s(&self) -> Option<u32> {
        match self {
            GateError::Wait { wait_ms, .. } | GateError::Backoff { wait_ms, .. } => {
                Some(wait_ms_to_secs(*wait_ms))
            }
            _ => None,
        }
    }
}

fn rate_limited_kernel_error(err: &GateError, code: ErrorCode) -> KernelError {
    KernelError::new(code, err.to_string()).with_next(NextStep::Retry {
        after_s: err.retry_after_s().unwrap_or(1),
    })
}

impl From<GateError> for KernelError {
    fn from(err: GateError) -> Self {
        match err {
            err @ GateError::Wait { .. } => rate_limited_kernel_error(&err, ErrorCode::RateLimited),
            err @ GateError::Backoff { .. } => {
                rate_limited_kernel_error(&err, ErrorCode::RiskControl)
            }
            GateError::InvalidInput(message) => KernelError::new(ErrorCode::InvalidArgs, message),
            GateError::Sqlite(err) => KernelError::internal(format!("读写 gates 失败：{err}")),
        }
    }
}

fn wait_ms_to_secs(wait_ms: i64) -> u32 {
    let millis = wait_ms.max(1) as u64;
    millis.div_ceil(1_000).min(u64::from(u32::MAX)) as u32
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GateBackoff {
    pub strikes: i64,
    pub probe_after_secs: i64,
    pub backoff_until_ms: i64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GateSnapshot {
    pub profile_id: i64,
    pub scope: String,
    pub class: GateClass,
    pub next_at: i64,
    pub backoff_until: Option<i64>,
    pub strikes: i64,
}

pub struct Gate {
    store: Mutex<Store>,
    clock: Arc<dyn GateClock>,
    budgets: [Budget; 6],
    jitter: Mutex<StdRng>,
    in_flight: Arc<AtomicUsize>,
    metrics: Arc<Metrics>,
}

impl std::fmt::Debug for Gate {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Gate")
            .field("budgets", &self.budgets)
            .field("in_flight", &self.in_flight())
            .finish_non_exhaustive()
    }
}

impl Gate {
    pub fn new(store: Store) -> Self {
        Self::with_clock(store, Arc::new(SystemGateClock))
    }

    pub fn with_clock(store: Store, clock: Arc<dyn GateClock>) -> Self {
        Self::with_budgets_and_clock(store, clock, DEFAULT_BUDGETS)
    }

    pub fn with_budgets_and_clock(
        store: Store,
        clock: Arc<dyn GateClock>,
        budgets: [Budget; 6],
    ) -> Self {
        let metrics = metrics::metrics_for_path(store.path()).unwrap_or_else(|| {
            let metrics = Arc::new(Metrics::new());
            metrics::register_metrics_for_path(store.path(), &metrics);
            metrics
        });
        Self {
            store: Mutex::new(store),
            clock,
            budgets,
            jitter: Mutex::new(StdRng::seed_from_u64(JITTER_SEED)),
            in_flight: Arc::new(AtomicUsize::new(0)),
            metrics,
        }
    }

    pub fn metrics(&self) -> Arc<Metrics> {
        Arc::clone(&self.metrics)
    }

    pub fn with_metrics(mut self, metrics: Arc<Metrics>) -> Self {
        metrics::register_metrics_for_path(self.lock_store().path(), &metrics);
        self.metrics = metrics;
        self
    }

    fn lock_store(&self) -> MutexGuard<'_, Store> {
        self.store
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    pub fn with_budgets(mut self, budgets: [Budget; 6]) -> Self {
        self.budgets = budgets;
        self
    }

    pub fn reserve(
        &self,
        profile_id: i64,
        scope: &str,
        class: GateClass,
    ) -> Result<Permit, GateError> {
        validate_target(profile_id, scope)?;
        let now = self.clock.now_ms();
        let store = self.lock_store();
        let tx = Transaction::new_unchecked(store.conn(), TransactionBehavior::Immediate)?;
        let rows = load_scope_rows(&tx, profile_id, scope)?;
        let mut active_backoff: Option<(i64, i64)> = None;
        for row in &rows {
            let Some(until) = row.backoff_until.filter(|&until| until > now) else {
                continue;
            };
            if active_backoff.is_none_or(|(best_until, _)| until > best_until) {
                active_backoff = Some((until, row.strikes));
            }
        }
        if let Some((until_ms, strikes)) = active_backoff {
            let wait_ms = until_ms.saturating_sub(now);
            self.metrics
                .record_gate_wait("backoff", wait_ms as f64 / 1000.0);
            return Err(GateError::Backoff {
                until_ms,
                wait_ms,
                strikes,
            });
        }
        let class_row = rows.iter().find(|row| row.class == class);
        let (stored_next_at, stored_strikes) =
            class_row.map_or((0, 0), |row| (row.next_at, row.strikes));
        if stored_next_at > now {
            let wait_ms = stored_next_at.saturating_sub(now);
            self.metrics
                .record_gate_wait("wait", wait_ms as f64 / 1000.0);
            return Err(GateError::Wait {
                until_ms: stored_next_at,
                wait_ms,
            });
        }

        let budget = self.budgets[class.index()];
        let interval = self.interval_ms(budget);
        let burst_lag = i64::from(budget.burst.saturating_sub(1)).saturating_mul(interval);
        let base = if stored_next_at == 0 {
            now
        } else {
            stored_next_at.max(now.saturating_sub(burst_lag))
        };
        let next_at = base.saturating_add(interval);

        tx.execute(
            "UPDATE gates SET backoff_until = NULL
             WHERE profile_id = ?1 AND scope = ?2 AND backoff_until IS NOT NULL AND backoff_until <= ?3",
            params![profile_id, scope, now],
        )?;
        tx.execute(
            "INSERT INTO gates (profile_id, scope, class, next_at, backoff_until, strikes)
             VALUES (?1, ?2, ?3, ?4, NULL, ?5)
             ON CONFLICT(profile_id, scope, class) DO UPDATE SET
                 next_at = excluded.next_at,
                 backoff_until = NULL,
                 strikes = excluded.strikes",
            params![profile_id, scope, class.as_str(), next_at, stored_strikes],
        )?;
        tx.commit()?;
        Ok(Permit::new(
            Arc::clone(&self.in_flight),
            profile_id,
            scope.to_string(),
            class,
            now,
        ))
    }

    pub fn note_hit(
        &self,
        profile_id: i64,
        scope: &str,
        class: GateClass,
    ) -> Result<GateBackoff, GateError> {
        validate_target(profile_id, scope)?;
        let now = self.clock.now_ms();
        let store = self.lock_store();
        let tx = Transaction::new_unchecked(store.conn(), TransactionBehavior::Immediate)?;
        let existing: Option<(i64, Option<i64>, i64)> = tx
            .query_row(
                "SELECT next_at, backoff_until, strikes FROM gates
                 WHERE profile_id = ?1 AND scope = ?2 AND class = ?3",
                params![profile_id, scope, class.as_str()],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .optional()?;
        let (stored_next_at, stored_backoff, stored_strikes) = existing.unwrap_or((0, None, 0));
        let strikes = stored_strikes.saturating_add(1);
        let probe_after_secs = probe_after_secs(strikes);
        let computed = now.saturating_add(probe_after_secs.saturating_mul(1_000));
        let backoff_until_ms = stored_backoff
            .filter(|&existing| existing > computed)
            .unwrap_or(computed);
        tx.execute(
            "INSERT INTO gates (profile_id, scope, class, next_at, backoff_until, strikes)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)
             ON CONFLICT(profile_id, scope, class) DO UPDATE SET
                 backoff_until = excluded.backoff_until,
                 strikes = excluded.strikes",
            params![
                profile_id,
                scope,
                class.as_str(),
                stored_next_at,
                backoff_until_ms,
                strikes
            ],
        )?;
        tx.commit()?;
        Ok(GateBackoff {
            strikes,
            probe_after_secs,
            backoff_until_ms,
        })
    }

    pub fn clear(&self, profile_id: i64, scope: &str) -> Result<(), GateError> {
        validate_target(profile_id, scope)?;
        let store = self.lock_store();
        let tx = Transaction::new_unchecked(store.conn(), TransactionBehavior::Immediate)?;
        tx.execute(
            "UPDATE gates SET strikes = 0, backoff_until = NULL
             WHERE profile_id = ?1 AND scope = ?2",
            params![profile_id, scope],
        )?;
        tx.commit()?;
        Ok(())
    }

    pub fn list_gates(&self, profile_id: i64) -> Result<Vec<GateSnapshot>, GateError> {
        validate_profile_id(profile_id)?;
        let store = self.lock_store();
        let mut stmt = store.conn().prepare(
            "SELECT scope, class, next_at, backoff_until, strikes FROM gates
             WHERE profile_id = ?1 ORDER BY scope ASC, class ASC",
        )?;
        let rows = stmt.query_map(params![profile_id], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, i64>(2)?,
                row.get::<_, Option<i64>>(3)?,
                row.get::<_, i64>(4)?,
            ))
        })?;
        let mut snapshots = Vec::new();
        for row in rows {
            let (scope, class, next_at, backoff_until, strikes) = row?;
            let class = parse_class(&class)?;
            snapshots.push(GateSnapshot {
                profile_id,
                scope,
                class,
                next_at,
                backoff_until,
                strikes,
            });
        }
        Ok(snapshots)
    }

    pub fn in_flight(&self) -> usize {
        self.in_flight.load(Ordering::SeqCst)
    }

    fn interval_ms(&self, budget: Budget) -> i64 {
        let base = budget.min_interval_ms as i64;
        if budget.jitter_ms == 0 {
            return base;
        }
        let jitter = budget.jitter_ms.min(i64::MAX as u64) as i64;
        let mut rng = self
            .jitter
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        base.saturating_add(rng.random_range(-jitter..=jitter))
            .max(1)
    }
}

pub fn probe_after_secs(strikes: i64) -> i64 {
    let doublings = (strikes.saturating_sub(1)).clamp(0, 5);
    PROBE_AFTER_BASE_SECS
        .saturating_mul(1_i64 << doublings)
        .min(PROBE_AFTER_MAX_SECS)
}

fn validate_profile_id(profile_id: i64) -> Result<(), GateError> {
    if profile_id > 0 {
        return Ok(());
    }
    Err(GateError::InvalidInput(format!(
        "profile_id 必须为正整数：{profile_id}"
    )))
}

fn validate_target(profile_id: i64, scope: &str) -> Result<(), GateError> {
    validate_profile_id(profile_id)?;
    if scope.is_empty() {
        return Err(GateError::InvalidInput("scope 不能为空".to_string()));
    }
    Ok(())
}

fn parse_class(raw: &str) -> Result<GateClass, GateError> {
    GateClass::parse(raw)
        .ok_or_else(|| GateError::InvalidInput(format!("gates.class 含未知值：{raw:?}")))
}

struct ScopeRow {
    class: GateClass,
    next_at: i64,
    backoff_until: Option<i64>,
    strikes: i64,
}

fn load_scope_rows(
    tx: &Transaction<'_>,
    profile_id: i64,
    scope: &str,
) -> Result<Vec<ScopeRow>, GateError> {
    let mut stmt = tx.prepare(
        "SELECT class, next_at, backoff_until, strikes FROM gates
         WHERE profile_id = ?1 AND scope = ?2",
    )?;
    let rows = stmt.query_map(params![profile_id, scope], |row| {
        Ok((
            row.get::<_, String>(0)?,
            row.get::<_, i64>(1)?,
            row.get::<_, Option<i64>>(2)?,
            row.get::<_, i64>(3)?,
        ))
    })?;
    let mut out = Vec::new();
    for row in rows {
        let (class, next_at, backoff_until, strikes) = row?;
        let class = parse_class(&class)?;
        out.push(ScopeRow {
            class,
            next_at,
            backoff_until,
            strikes,
        });
    }
    Ok(out)
}

#[derive(Debug)]
pub struct Permit {
    in_flight: Arc<AtomicUsize>,
    profile_id: i64,
    scope: String,
    class: GateClass,
    granted_at_ms: i64,
}

impl Permit {
    fn new(
        in_flight: Arc<AtomicUsize>,
        profile_id: i64,
        scope: String,
        class: GateClass,
        granted_at_ms: i64,
    ) -> Self {
        in_flight.fetch_add(1, Ordering::SeqCst);
        Self {
            in_flight,
            profile_id,
            scope,
            class,
            granted_at_ms,
        }
    }

    pub fn profile_id(&self) -> i64 {
        self.profile_id
    }

    pub fn scope(&self) -> &str {
        &self.scope
    }

    pub fn class(&self) -> GateClass {
        self.class
    }

    pub fn granted_at_ms(&self) -> i64 {
        self.granted_at_ms
    }
}

impl Drop for Permit {
    fn drop(&mut self) {
        self.in_flight.fetch_sub(1, Ordering::SeqCst);
    }
}

#[derive(Debug)]
pub struct AuthorizedRequest<Req> {
    permit: Permit,
    request: Req,
}

impl<Req> AuthorizedRequest<Req> {
    pub fn new(permit: Permit, request: Req) -> Self {
        Self { permit, request }
    }

    pub fn permit(&self) -> &Permit {
        &self.permit
    }

    pub fn request(&self) -> &Req {
        &self.request
    }

    pub fn into_parts(self) -> (Permit, Req) {
        (self.permit, self.request)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::kernel::store::NewProfile;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicI64, AtomicU32};
    use std::thread::{self, JoinHandle};
    static NEXT: AtomicU32 = AtomicU32::new(0);
    const T0: i64 = 1_700_000_000_000;
    struct TestDb {
        dir: PathBuf,
        path: PathBuf,
    }
    impl TestDb {
        fn new(tag: &str) -> Self {
            let dir = std::env::temp_dir().join(format!(
                "xxt-gate-{}-{tag}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::SeqCst)
            ));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            let path = dir.join("xxt.db");
            drop(Store::open(&path).unwrap());
            Self { dir, path }
        }
        fn open(&self) -> Store {
            Store::open(&self.path).unwrap()
        }
        fn gate(&self, clock: Arc<dyn GateClock>, budgets: [Budget; 6]) -> Gate {
            Gate::with_budgets_and_clock(self.open(), clock, budgets)
        }
    }
    impl Drop for TestDb {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }
    struct ManualClock(AtomicI64);
    impl ManualClock {
        fn new(now_ms: i64) -> Self {
            Self(AtomicI64::new(now_ms))
        }
        fn advance(&self, delta_ms: i64) {
            self.0.fetch_add(delta_ms, Ordering::SeqCst);
        }
    }
    impl GateClock for ManualClock {
        fn now_ms(&self) -> i64 {
            self.0.load(Ordering::SeqCst)
        }
    }
    struct FixedClock(i64);
    impl GateClock for FixedClock {
        fn now_ms(&self) -> i64 {
            self.0
        }
    }
    fn fixed(ms: u64) -> Budget {
        Budget {
            min_interval_ms: ms,
            burst: 1,
            jitter_ms: 0,
        }
    }
    fn create_profile(store: &mut Store, phone: &str) -> i64 {
        store
            .create_profile(
                NewProfile {
                    phone: phone.to_string(),
                    name: String::new(),
                    uid: "u".to_string(),
                    fid: "f".to_string(),
                    cookie_blob_enc: vec![1, 2, 3],
                },
                T0 / 1000,
            )
            .unwrap()
            .id
    }
    #[test]
    fn budget_reserves_then_waits_until_clock_advances() {
        let db = TestDb::new("wait");
        let clock = Arc::new(ManualClock::new(T0));
        let gate = db.gate(clock.clone(), [fixed(1_000); 6]);
        let mut store = db.open();
        let profile = create_profile(&mut store, "13800000001");
        drop(store);
        let permit = gate
            .reserve(profile, "endpoint:mooc1/x", GateClass::Write)
            .unwrap();
        assert_eq!((permit.profile_id(), gate.in_flight()), (profile, 1));
        let err = gate
            .reserve(profile, "endpoint:mooc1/x", GateClass::Write)
            .unwrap_err();
        assert_eq!(err.retry_after_s(), Some(1));
        let GateError::Wait { until_ms, wait_ms } = err else {
            panic!("期望 Wait，收到 {err:?}");
        };
        assert_eq!((until_ms, wait_ms), (T0 + 1_000, 1_000));
        clock.advance(1_000);
        let second = gate
            .reserve(profile, "endpoint:mooc1/x", GateClass::Write)
            .unwrap();
        assert_eq!((second.granted_at_ms(), gate.in_flight()), (T0 + 1_000, 2));
        drop(permit);
        assert_eq!(gate.in_flight(), 1);
        drop(second);
        assert_eq!(gate.in_flight(), 0);
        assert!(matches!(
            gate.reserve(profile, "endpoint:mooc1/x", GateClass::Write),
            Err(GateError::Wait { .. })
        ));
    }
    #[test]
    fn concurrent_reserve_never_oversubscribes() {
        let db = TestDb::new("concurrent");
        let mut store = db.open();
        let profile = create_profile(&mut store, "13800000002");
        drop(store);
        let workers = 8;
        let barrier = Arc::new(std::sync::Barrier::new(workers));
        let mut handles: Vec<JoinHandle<Result<Permit, GateError>>> = Vec::new();
        for _ in 0..workers {
            let (path, barrier) = (db.path.clone(), Arc::clone(&barrier));
            handles.push(thread::spawn(move || {
                let store = Store::open(&path).unwrap();
                let gate = Gate::with_budgets_and_clock(
                    store,
                    Arc::new(FixedClock(T0)),
                    [fixed(10_000); 6],
                );
                barrier.wait();
                gate.reserve(profile, "endpoint:concurrent", GateClass::Write)
            }));
        }
        let (mut granted, mut waited) = (0, 0);
        let mut permits = Vec::new();
        for handle in handles {
            match handle.join().unwrap() {
                Ok(permit) => {
                    granted += 1;
                    permits.push(permit);
                }
                Err(GateError::Wait { .. }) => waited += 1,
                Err(other) => panic!("意外错误：{other:?}"),
            }
        }
        assert_eq!(
            (granted, waited),
            (1, workers - 1),
            "同一时刻只允许一个名额发出"
        );
        drop(permits);
    }
    #[test]
    fn backoff_doubles_caps_and_clear_recovers() {
        let db = TestDb::new("backoff");
        let clock = Arc::new(ManualClock::new(T0));
        let gate = db.gate(clock.clone(), [fixed(500); 6]);
        let mut store = db.open();
        let profile = create_profile(&mut store, "13800000003");
        drop(store);
        let first = gate
            .note_hit(profile, "endpoint:mooc1/login", GateClass::Auth)
            .unwrap();
        assert_eq!(
            (
                first.strikes,
                first.probe_after_secs,
                first.backoff_until_ms
            ),
            (1, 60, T0 + 60_000)
        );
        let blocked = gate
            .reserve(profile, "endpoint:mooc1/login", GateClass::Page)
            .unwrap_err();
        let GateError::Backoff {
            until_ms, wait_ms, ..
        } = blocked
        else {
            panic!("期望 Backoff，收到 {blocked:?}");
        };
        assert_eq!((until_ms, wait_ms), (T0 + 60_000, 60_000));
        let second = gate
            .note_hit(profile, "endpoint:mooc1/login", GateClass::Auth)
            .unwrap();
        assert_eq!(
            (
                second.strikes,
                second.probe_after_secs,
                second.backoff_until_ms
            ),
            (2, 120, T0 + 120_000)
        );
        for (strikes, secs) in [(1, 60), (2, 120), (5, 960), (6, 1800), (50, 1800)] {
            assert_eq!(super::probe_after_secs(strikes), secs);
        }
        clock.advance(120_000);
        let permit = gate
            .reserve(profile, "endpoint:mooc1/login", GateClass::Auth)
            .unwrap();
        drop(permit);
        gate.clear(profile, "endpoint:mooc1/login").unwrap();
        assert!(
            gate.list_gates(profile)
                .unwrap()
                .iter()
                .all(|row| row.strikes == 0 && row.backoff_until.is_none())
        );
        let after_clear = gate
            .note_hit(profile, "endpoint:mooc1/login", GateClass::Auth)
            .unwrap();
        assert_eq!(
            (after_clear.strikes, after_clear.backoff_until_ms),
            (1, T0 + 180_000)
        );
    }
}
