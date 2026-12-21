//! AccountGate 与 Permit（设计 §5.4）：六类请求预算 + 端点退避，状态全在 SQLite `gates` 表。
//!
//! 为什么选「纯 `gates` 表」而不是纯内存或内存 + 持久化混合：`xxt serve` 的 worker 池、同机
//! CLI 与多个进程共享同一张 `gates` 表（§5.4「全局共享一张 gates 表；不看本进程空闲就发
//! 请求」）。纯内存会让每个进程各自认为可以发，预算超发且重启丢退避；混合方案有内存与库两份
//! 可写状态，崩溃或并发时还要做一致性对账，等于发明第三套规则。删掉当前方案而退回纯内存会
//! 失去跨进程共享与重启后保留的退避，删掉 SQLite 事务而改用内存缓存会重新引入竞态；当前
//! 方案用 `BEGIN IMMEDIATE` 把「读游标 / 判退避 / 推游标」收进同一事务，唯一的代价是每次
//! 请求前有一次本地 SQLite 写事务（WAL 下是微秒级）。
//!
//! 时间口径：`gates` 表的 `next_at` / `backoff_until` 是 Unix 毫秒。六类预算的最小间隔低到
//! 400 ms，秒级游标会把节奏压扁；其余表仍是 Unix 整秒。`Gate` 不睡眠：到点前由
//! [`Gate::reserve`] 返回 [`GateError::Wait`] / [`GateError::Backoff`]，调用方决定等待、把
//! run 置 `not_before` 或映射成 HTTP 429 + Retry-After。这比旧 `acquire` 阻塞更可控，也让
//! 时钟注入测试无需真实睡眠。
//!
//! 预占 / 消费语义：`reserve` 在事务里把游标推到 `now + interval` 并返回 `Permit`，这个名额
//! 立即被消费（即使调用方随后丢弃 Permit 或请求失败也不退还，保守方向是不超发）。`Permit`
//! 不可 Clone、字段私有，只能由 `Gate::reserve` 产生；`Authorization` 外的平台请求用
//! [`AuthorizedRequest`] 持有 `Permit`。`Drop` 只归还本进程在途计数，不回滚预算游标。
//!
//! 退避按 `(profile_id, scope)` 跨 class 生效：任一 class 行上的 `backoff_until > now` 都
//! 阻止同一端点的所有请求；`clear` 在探测成功后清该端点全部行的 strikes 与退避。没有
//! `class='account'` 行，也不做账号级全局停摆（D47）。

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use rand::rngs::StdRng;
use rand::{Rng as _, SeedableRng as _};
use rusqlite::{params, OptionalExtension, Transaction, TransactionBehavior};

use crate::kernel::error::{ErrorCode, KernelError, NextStep};
use crate::kernel::metrics::{self, Metrics};
use crate::kernel::store::Store;

/// 抖动种子：固定值让节奏可复现；只有 Page / List / Media 有抖动。
pub const JITTER_SEED: u64 = 42;
/// 第一次命中后的探测间隔（秒）。
pub const PROBE_AFTER_BASE_SECS: i64 = 60;
/// 连续命中时探测间隔的上限（秒）。
pub const PROBE_AFTER_MAX_SECS: i64 = 1800;

/// 一类的节奏预算。数值是本地初值，不是协议事实。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Budget {
    /// 相邻两次同类请求的最小间隔（毫秒）。
    pub min_interval_ms: u64,
    /// 空闲后可连续立即请求的次数（1 表示不攒 burst）。
    pub burst: u32,
    /// 间隔的对称抖动幅度（毫秒）：间隔 = min_interval ± U(0, jitter)。
    pub jitter_ms: u64,
}

const fn budget(min_interval_ms: u64, burst: u32, jitter_ms: u64) -> Budget {
    Budget {
        min_interval_ms,
        burst,
        jitter_ms,
    }
}

/// 六类预算表，下标是 [`GateClass::index`]。Auth / Binary / Write 固定间隔，Page / List /
/// Media 加抖动以降低固定节奏特征；数值为冻结的本地初值。
pub const DEFAULT_BUDGETS: [Budget; 6] = [
    budget(2_000, 1, 0),
    budget(900, 2, 360),
    budget(600, 3, 240),
    budget(2_100, 1, 840),
    budget(400, 2, 0),
    budget(3_000, 1, 0),
];

/// 六类请求：Auth、Page、List、Media、Binary、Write。判别值是预算表下标，不要重排。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum GateClass {
    Auth = 0,
    Page = 1,
    List = 2,
    Media = 3,
    Binary = 4,
    Write = 5,
}

impl GateClass {
    pub const ALL: [GateClass; 6] = [
        GateClass::Auth,
        GateClass::Page,
        GateClass::List,
        GateClass::Media,
        GateClass::Binary,
        GateClass::Write,
    ];

    pub const fn as_str(self) -> &'static str {
        match self {
            GateClass::Auth => "Auth",
            GateClass::Page => "Page",
            GateClass::List => "List",
            GateClass::Media => "Media",
            GateClass::Binary => "Binary",
            GateClass::Write => "Write",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        Self::ALL
            .iter()
            .copied()
            .find(|class| class.as_str() == raw)
    }

    pub const fn index(self) -> usize {
        self as usize
    }
}

/// Gate 使用的毫秒时钟。与 `kernel::Clock`（Unix 秒）分开，避免把预算压到秒级；
/// 生产用 [`SystemGateClock`]，测试注入可推进的假时钟。
pub trait GateClock: Send + Sync {
    fn now_ms(&self) -> i64;
}

/// 系统毫秒时钟（Unix 毫秒）。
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

/// Gate 失败归类。`Wait` / `Backoff` 带到期时刻，调用方据此等待或写 `not_before`。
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
    /// 建议等待秒数（向上取整，至少 1 秒），供 HTTP Retry-After 与错误 next 使用。
    pub fn retry_after_s(&self) -> Option<u32> {
        match self {
            GateError::Wait { wait_ms, .. } | GateError::Backoff { wait_ms, .. } => {
                Some(wait_ms_to_secs(*wait_ms))
            }
            _ => None,
        }
    }
}

impl From<GateError> for KernelError {
    fn from(err: GateError) -> Self {
        let after_s = err.retry_after_s();
        match err {
            err @ GateError::Wait { .. } => {
                KernelError::new(ErrorCode::RateLimited, err.to_string()).with_next(
                    NextStep::Retry {
                        after_s: after_s.unwrap_or(1),
                    },
                )
            }
            err @ GateError::Backoff { .. } => {
                KernelError::new(ErrorCode::RiskControl, err.to_string()).with_next(
                    NextStep::Retry {
                        after_s: after_s.unwrap_or(1),
                    },
                )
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

/// 一次命中的退避结果。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GateBackoff {
    pub strikes: i64,
    pub probe_after_secs: i64,
    pub backoff_until_ms: i64,
}

/// `gates` 一行（按调用方视角的只读快照）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GateSnapshot {
    pub profile_id: i64,
    pub scope: String,
    pub class: GateClass,
    pub next_at: i64,
    pub backoff_until: Option<i64>,
    pub strikes: i64,
}

/// 账号闸门。一个实例持有一个 `Store` 连接，跨进程共享由 SQLite 事务保证。
pub struct Gate {
    // Gate 经 Arc 跨线程/跨请求共享，每次取用 Store 的短临界区由该 Mutex 串行化；
    // rusqlite `Connection` 是 Send 但不是 Sync。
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
    /// 生产构造：系统毫秒时钟与默认预算表。
    pub fn new(store: Store) -> Self {
        Self::with_clock(store, Arc::new(SystemGateClock))
    }

    /// 注入时钟的构造。
    pub fn with_clock(store: Store, clock: Arc<dyn GateClock>) -> Self {
        Self::with_budgets_and_clock(store, clock, DEFAULT_BUDGETS)
    }

    /// 注入时钟与预算表（六类顺序同 [`GateClass::index`]）。测试与后续 profile 覆盖用。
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

    /// 与调用方共享的指标实例（HTTP `/metrics` 与内核写路径读同一份）。
    pub fn metrics(&self) -> Arc<Metrics> {
        Arc::clone(&self.metrics)
    }

    /// 替换指标实例并重新登记到本 Gate 的数据库路径（测试注入用）。
    pub fn with_metrics(mut self, metrics: Arc<Metrics>) -> Self {
        {
            let store = self
                .store
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            metrics::register_metrics_for_path(store.path(), &metrics);
        }
        self.metrics = metrics;
        self
    }

    /// 只替换预算表（给测试用）。
    pub fn with_budgets(mut self, budgets: [Budget; 6]) -> Self {
        self.budgets = budgets;
        self
    }

    /// 预占一个请求名额。到点则推进游标并返回 `Permit`；未到点返回 `Wait`，端点退避中返回
    /// `Backoff`，两种情况都不改动库。`profile_id` 必须为正，
    /// `scope` 不能为空。
    pub fn reserve(
        &self,
        profile_id: i64,
        scope: &str,
        class: GateClass,
    ) -> Result<Permit, GateError> {
        if profile_id <= 0 {
            return Err(GateError::InvalidInput(format!(
                "profile_id 必须为正整数：{profile_id}"
            )));
        }
        if scope.is_empty() {
            return Err(GateError::InvalidInput("scope 不能为空".to_string()));
        }
        let now = self.clock.now_ms();
        let store = self
            .store
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let tx = Transaction::new_unchecked(store.conn(), TransactionBehavior::Immediate)?;
        let rows = load_scope_rows(&tx, profile_id, scope)?;
        let mut active_backoff: Option<(i64, i64)> = None;
        for row in &rows {
            if let Some(until) = row.backoff_until {
                if until > now {
                    let strikes = row.strikes;
                    match active_backoff {
                        Some((best_until, _)) if best_until >= until => {}
                        _ => active_backoff = Some((until, strikes)),
                    }
                }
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
        let stored_next_at = class_row.map_or(0, |row| row.next_at);
        let stored_strikes = class_row.map_or(0, |row| row.strikes);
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

        // 退避已过期：清掉本端点所有行上残留的 backoff_until，strikes 留待探测成功后 clear。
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

    /// 记一次风控命中（9010 / 挑战页）。`strikes + 1`，退避按 `60 × 2^(strikes-1)` 秒翻倍、
    /// 上限 1800 秒；已有更晚的 `backoff_until` 不会被缩短。游标不动。
    pub fn note_hit(
        &self,
        profile_id: i64,
        scope: &str,
        class: GateClass,
    ) -> Result<GateBackoff, GateError> {
        if profile_id <= 0 {
            return Err(GateError::InvalidInput(format!(
                "profile_id 必须为正整数：{profile_id}"
            )));
        }
        if scope.is_empty() {
            return Err(GateError::InvalidInput("scope 不能为空".to_string()));
        }
        let now = self.clock.now_ms();
        let store = self
            .store
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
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
        let backoff_until_ms = match stored_backoff {
            Some(existing) if existing > computed => existing,
            _ => computed,
        };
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

    /// 探测成功：清该 `(profile, scope)` 全部行的 `strikes` 与 `backoff_until`，游标不动。
    pub fn clear(&self, profile_id: i64, scope: &str) -> Result<(), GateError> {
        if profile_id <= 0 {
            return Err(GateError::InvalidInput(format!(
                "profile_id 必须为正整数：{profile_id}"
            )));
        }
        if scope.is_empty() {
            return Err(GateError::InvalidInput("scope 不能为空".to_string()));
        }
        let store = self
            .store
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let tx = Transaction::new_unchecked(store.conn(), TransactionBehavior::Immediate)?;
        tx.execute(
            "UPDATE gates SET strikes = 0, backoff_until = NULL
             WHERE profile_id = ?1 AND scope = ?2",
            params![profile_id, scope],
        )?;
        tx.commit()?;
        Ok(())
    }

    /// 某 profile 的全部 gates 行（`account status` / 测试用）。
    pub fn list_gates(&self, profile_id: i64) -> Result<Vec<GateSnapshot>, GateError> {
        if profile_id <= 0 {
            return Err(GateError::InvalidInput(format!(
                "profile_id 必须为正整数：{profile_id}"
            )));
        }
        let store = self
            .store
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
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
            let class = GateClass::parse(&class).ok_or_else(|| {
                GateError::InvalidInput(format!("gates.class 含未知值：{class:?}"))
            })?;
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

    /// 本实例当前在途许可数（`Permit` Drop 时归还）。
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

/// 探测间隔（秒）：60 → 120 → … → 1800 封顶。
pub fn probe_after_secs(strikes: i64) -> i64 {
    let doublings = (strikes.saturating_sub(1)).clamp(0, 5);
    PROBE_AFTER_BASE_SECS
        .saturating_mul(1_i64 << doublings)
        .min(PROBE_AFTER_MAX_SECS)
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
        let class = GateClass::parse(&class)
            .ok_or_else(|| GateError::InvalidInput(format!("gates.class 含未知值：{class:?}")))?;
        out.push(ScopeRow {
            class,
            next_at,
            backoff_until,
            strikes,
        });
    }
    Ok(out)
}

/// 一次预占的许可。不可 Clone、字段私有，只能由 [`Gate::reserve`] 产生；Drop 归还本进程
/// 在途计数。预算名额在 `reserve` 时已消费，Drop 不退还。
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

/// 平台请求的类型契约：构造时必须交出 [`Permit`]，字段私有，无法无许可发平台请求。
/// 平台 transport 的 `send` 应接收 `AuthorizedRequest<Req>` 或 `&Permit`（设计 §5.4）。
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
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicI64, AtomicU32};
    use std::thread::{self, JoinHandle};

    use super::*;
    use crate::kernel::store::NewProfile;

    static NEXT: AtomicU32 = AtomicU32::new(0);
    const T0: i64 = 1_700_000_000_000;

    struct TestDb {
        dir: PathBuf,
        path: PathBuf,
    }

    impl TestDb {
        fn new(tag: &str) -> Self {
            let dir = std::env::temp_dir().join(format!(
                "xxt-kernel-gate-test-{}-{}-{}",
                std::process::id(),
                tag,
                NEXT.fetch_add(1, Ordering::SeqCst)
            ));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            let path = dir.join("xxt.db");
            let store = Store::open(&path).unwrap();
            drop(store);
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

    struct ManualClock {
        now_ms: AtomicI64,
    }

    impl ManualClock {
        fn new(now_ms: i64) -> Self {
            Self {
                now_ms: AtomicI64::new(now_ms),
            }
        }

        fn advance(&self, delta_ms: i64) {
            self.now_ms.fetch_add(delta_ms, Ordering::SeqCst);
        }
    }

    impl GateClock for ManualClock {
        fn now_ms(&self) -> i64 {
            self.now_ms.load(Ordering::SeqCst)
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
        assert_eq!(permit.profile_id(), profile);
        assert_eq!(gate.in_flight(), 1);
        let err = gate
            .reserve(profile, "endpoint:mooc1/x", GateClass::Write)
            .unwrap_err();
        assert_eq!(err.retry_after_s(), Some(1));
        match err {
            GateError::Wait { until_ms, wait_ms } => {
                assert_eq!(until_ms, T0 + 1_000);
                assert_eq!(wait_ms, 1_000);
            }
            other => panic!("期望 Wait，收到 {other:?}"),
        }

        clock.advance(1_000);
        let second = gate
            .reserve(profile, "endpoint:mooc1/x", GateClass::Write)
            .unwrap();
        assert_eq!(second.granted_at_ms(), T0 + 1_000);
        assert_eq!(gate.in_flight(), 2);
        drop(permit);
        assert_eq!(gate.in_flight(), 1);
        drop(second);
        assert_eq!(gate.in_flight(), 0);

        // 名额在 reserve 时已消费，Drop 不退还。
        let err = gate
            .reserve(profile, "endpoint:mooc1/x", GateClass::Write)
            .unwrap_err();
        assert!(matches!(err, GateError::Wait { .. }));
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
            let path = db.path.clone();
            let barrier = Arc::clone(&barrier);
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
        let mut granted = 0;
        let mut waited = 0;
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
        assert_eq!(granted, 1, "同一时刻只允许一个名额发出");
        assert_eq!(waited, workers - 1);
        drop(permits);
    }

    #[test]
    fn backoff_doubles_and_clear_recovers() {
        let db = TestDb::new("backoff");
        let clock = Arc::new(ManualClock::new(T0));
        let gate = db.gate(clock.clone(), [fixed(500); 6]);
        let mut store = db.open();
        let profile = create_profile(&mut store, "13800000003");
        drop(store);

        let first = gate
            .note_hit(profile, "endpoint:mooc1/login", GateClass::Auth)
            .unwrap();
        assert_eq!(first.strikes, 1);
        assert_eq!(first.probe_after_secs, 60);
        assert_eq!(first.backoff_until_ms, T0 + 60_000);

        // 同一端点其他 class 也被退避拦住。
        let blocked = gate
            .reserve(profile, "endpoint:mooc1/login", GateClass::Page)
            .unwrap_err();
        match blocked {
            GateError::Backoff {
                until_ms, wait_ms, ..
            } => {
                assert_eq!(until_ms, T0 + 60_000);
                assert_eq!(wait_ms, 60_000);
            }
            other => panic!("期望 Backoff，收到 {other:?}"),
        }

        let second = gate
            .note_hit(profile, "endpoint:mooc1/login", GateClass::Auth)
            .unwrap();
        assert_eq!(second.strikes, 2);
        assert_eq!(second.probe_after_secs, 120);
        assert_eq!(second.backoff_until_ms, T0 + 120_000);

        clock.advance(120_000);
        let permit = gate
            .reserve(profile, "endpoint:mooc1/login", GateClass::Auth)
            .unwrap();
        drop(permit);
        gate.clear(profile, "endpoint:mooc1/login").unwrap();
        let rows = gate.list_gates(profile).unwrap();
        assert!(rows
            .iter()
            .all(|row| row.strikes == 0 && row.backoff_until.is_none()));

        let after_clear = gate
            .note_hit(profile, "endpoint:mooc1/login", GateClass::Auth)
            .unwrap();
        assert_eq!(after_clear.strikes, 1, "clear 后重新计数");
        assert_eq!(after_clear.backoff_until_ms, T0 + 180_000);
    }

    #[test]
    fn profiles_are_isolated_and_no_account_wide_row_exists() {
        let db = TestDb::new("isolated");
        let clock = Arc::new(ManualClock::new(T0));
        let gate = db.gate(clock, [fixed(2_000); 6]);
        let mut store = db.open();
        let first = create_profile(&mut store, "13800000004");
        let second = create_profile(&mut store, "13800000005");
        drop(store);

        let permit = gate
            .reserve(first, "endpoint:mooc1/x", GateClass::Page)
            .unwrap();
        drop(permit);
        assert!(matches!(
            gate.reserve(first, "endpoint:mooc1/x", GateClass::Page),
            Err(GateError::Wait { .. })
        ));
        let other = gate
            .reserve(second, "endpoint:mooc1/x", GateClass::Page)
            .unwrap();
        drop(other);

        let rows = gate.list_gates(first).unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].scope, "endpoint:mooc1/x");
        assert_eq!(rows[0].class, GateClass::Page);
        assert_eq!(rows[0].strikes, 0);
        assert_ne!(first, second);
    }

    #[test]
    fn default_budgets_match_the_legacy_local_values() {
        let values: Vec<(u64, u32, u64)> = DEFAULT_BUDGETS
            .iter()
            .map(|budget| (budget.min_interval_ms, budget.burst, budget.jitter_ms))
            .collect();
        assert_eq!(
            values,
            vec![
                (2_000, 1, 0),
                (900, 2, 360),
                (600, 3, 240),
                (2_100, 1, 840),
                (400, 2, 0),
                (3_000, 1, 0),
            ]
        );
        assert_eq!(
            GateClass::ALL
                .iter()
                .map(|class| class.as_str())
                .collect::<Vec<_>>(),
            vec!["Auth", "Page", "List", "Media", "Binary", "Write"]
        );
    }

    #[test]
    fn probe_after_secs_doubles_and_caps() {
        assert_eq!(probe_after_secs(1), 60);
        assert_eq!(probe_after_secs(2), 120);
        assert_eq!(probe_after_secs(5), 960);
        assert_eq!(probe_after_secs(6), 1800);
        assert_eq!(probe_after_secs(50), 1800);
    }

    #[test]
    fn gate_errors_map_to_rate_limit_and_risk_control() {
        let wait = KernelError::from(GateError::Wait {
            until_ms: T0 + 2_500,
            wait_ms: 2_500,
        });
        assert_eq!(wait.code(), ErrorCode::RateLimited);
        assert_eq!(wait.retry_after_s(), Some(3));

        let backoff = KernelError::from(GateError::Backoff {
            until_ms: T0 + 60_000,
            wait_ms: 60_000,
            strikes: 1,
        });
        assert_eq!(backoff.code(), ErrorCode::RiskControl);
        assert_eq!(backoff.retry_after_s(), Some(60));

        let authorized = AuthorizedRequest::new(
            Permit::new(
                Arc::new(AtomicUsize::new(0)),
                1,
                "endpoint:x".to_string(),
                GateClass::Auth,
                T0,
            ),
            "request",
        );
        assert_eq!(*authorized.request(), "request");
        assert_eq!(authorized.permit().profile_id(), 1);
    }

    #[test]
    fn invalid_arguments_are_rejected() {
        let db = TestDb::new("invalid");
        let gate = db.gate(Arc::new(FixedClock(T0)), [fixed(100); 6]);
        assert!(matches!(
            gate.reserve(0, "scope", GateClass::Auth),
            Err(GateError::InvalidInput(_))
        ));
        assert!(matches!(
            gate.reserve(1, "", GateClass::Auth),
            Err(GateError::InvalidInput(_))
        ));
        assert!(matches!(
            gate.note_hit(0, "scope", GateClass::Auth),
            Err(GateError::InvalidInput(_))
        ));
        assert!(matches!(
            gate.clear(0, "scope"),
            Err(GateError::InvalidInput(_))
        ));
    }
}
