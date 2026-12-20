//! AccountGate：跨端点的账号节奏与端点级退避（D34、D47，architecture.md §12.2/§12.3）。
//!
//! 顺序固定：先向闸门申请许可，再进 transport。transport 内部的 4/15/45 秒阶梯不重新
//! 申请许可；写请求在 transport 里就已经单发，闸门没有重试逻辑，也不会把重放加回来。
//!
//! 闸门只回答一件事：这一刻能不能发、最早什么时候能发。它不读响应、不改 job 状态、
//! 不认验证码；命中后的退避由调用方通过 `note_hit` 记，探测成功后 `clear`。

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use crate::engine::pool::Clock;
use crate::proto::class::{endpoint_of_scope, RateClass};
use crate::proto::error::ProtoError;
use anyhow::{Context, Result};
use rand::rngs::StdRng;
use rand::{Rng, SeedableRng};

use crate::run::clock::UnixClock;
use crate::store::rate::{self, Reserve};
use crate::store::Store;

/// 抖动种子。固定值：节奏必须可复现，验算窗口与相邻间隔都靠它（§12.2）。
pub const JITTER_SEED: u64 = 42;

/// 竞争失败的等待者最多错开多少毫秒再重来。
pub const STAGGER_MAX_MS: u64 = 20;

/// 一类的节奏预算。数值是本地初值，不是协议事实（§12.2 表格与「本地初值」定位）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Budget {
    /// 相邻两次同类请求的最小间隔。
    pub min_interval: Duration,
    /// 空闲时最多能攒下的连续立即请求数，1 表示不攒。
    pub burst: u32,
    /// 间隔的对称抖动幅度：间隔 = `min_interval + U(-jitter, +jitter)`；0 表示固定。
    pub jitter: Duration,
}

const fn budget(min_interval_ms: u64, burst: u32, jitter_ms: u64) -> Budget {
    Budget {
        min_interval: Duration::from_millis(min_interval_ms),
        burst,
        jitter: Duration::from_millis(jitter_ms),
    }
}

/// 六类预算表，下标是 `RateClass::index()`。
///
/// 抖动只加在 Page、List、Media：固定节奏更容易被认出来。Auth、Binary、Write 固定，
/// 因为写侧的 dry-run 耗时预估要确定值。
pub const BUDGETS: [Budget; 6] = [
    budget(2000, 1, 0),
    budget(900, 2, 360),
    budget(600, 3, 240),
    budget(2100, 1, 840),
    budget(400, 2, 0),
    budget(3000, 1, 0),
];

/// 账号闸门。一次 run 一个，`profile_id` 定死，跨进程状态全在 `rate_state`。
pub struct AccountGate<'a> {
    store: &'a Store,
    clock: Arc<dyn Clock>,
    profile_id: i64,
    /// 抖动源。固定种子，`acquire` 每发一次抽一个样本。
    jitter: Mutex<StdRng>,
    /// 在途许可数。`Permit` 的 Drop 把它减回去，测试靠它断言「闸门不吞请求」。
    in_flight: AtomicUsize,
}

impl<'a> AccountGate<'a> {
    /// 生产构造：时钟固定是 `UnixClock`，签名里没有注入口。
    ///
    /// `rate_state` 跨进程共享，写进去的毫秒只有与读出来的用同一条时间基才有意义；
    /// engine 的 `SystemClock` 是进程内相对时刻，接了它就会在第一次 acquire 上睡到
    /// epoch 追平（约 56 年）。所以这里不给调用方选时钟的机会，测试要假时钟走 `with_clock`。
    pub fn new(store: &'a Store, profile_id: i64) -> Self {
        Self::with_clock(store, Arc::new(UnixClock::new()), profile_id)
    }

    /// 注入时钟的构造函数。测试用假时钟（epoch 毫秒），生产走 `new`。
    pub fn with_clock(store: &'a Store, clock: Arc<dyn Clock>, profile_id: i64) -> Self {
        Self::with_seed(store, clock, profile_id, JITTER_SEED)
    }

    /// 换种子的构造函数。只有测试用：生产走 `new`，种子固定。
    pub fn with_seed(store: &'a Store, clock: Arc<dyn Clock>, profile_id: i64, seed: u64) -> Self {
        Self {
            store,
            clock,
            profile_id,
            jitter: Mutex::new(StdRng::seed_from_u64(seed)),
            in_flight: AtomicUsize::new(0),
        }
    }

    /// 申请一个许可。到点就发，没到点就在假时钟上睡到点，退避未到期直接判 `Risk`。
    ///
    /// `scope` 用 `crate::proto::class::scope_for(端点 id)`；`class:Page` 这类类别 scope
    /// 只给测试与本地节奏基准用。
    pub fn acquire(&self, class: RateClass, scope: &str) -> Result<Permit<'_>> {
        // 睡眠已经发生过一次之后才错开：第一觉睡到游标点是所有等待者共同的信息，
        // 错开它只会把节奏拖长；真正要打散的是「醒来发现游标又被人推走」的那批重试。
        let mut slept_once = false;
        loop {
            let now = self.now_ms();
            let interval = self.interval_ms(class);
            let lag = (BUDGETS[class.index()].burst as i64 - 1) * interval;
            let reserve = rate::reserve(
                self.store,
                self.profile_id,
                scope,
                class,
                now,
                interval,
                lag,
            )
            .with_context(|| format!("申请许可失败：{} {}", class.as_str(), scope))?;
            match reserve {
                Reserve::Granted { next_at } => {
                    tracing::debug!(scope, class = class.as_str(), next_at, "许可发放");
                    return Ok(Permit::new(&self.in_flight));
                }
                Reserve::Wait { until } => {
                    // 睡到点再问一次：等待期间别的进程可能刚撞了 9010，游标或退避会变。
                    let deadline = until.max(now) as u64;
                    let deadline = if slept_once {
                        deadline + stagger_ms(scope, until)
                    } else {
                        deadline
                    };
                    self.clock.sleep_until(Duration::from_millis(deadline));
                    slept_once = true;
                }
                Reserve::Backoff { until } => {
                    tracing::debug!(scope, until, "端点退避未到期，请求不发");
                    return Err(ProtoError::Risk {
                        endpoint: endpoint_of_scope(scope).to_owned(),
                        until: Some(until),
                    }
                    .into());
                }
            }
        }
    }

    /// 记一次命中（9010 或挑战页），只写这个 scope 的退避。
    pub fn note_hit(&self, class: RateClass, scope: &str) -> Result<rate::Hit> {
        rate::note_hit(self.store, self.profile_id, scope, class, self.now_ms())
            .with_context(|| format!("记录风控命中失败：{scope}"))
    }

    /// 探测成功：清这个 scope 的 strikes 与 `backoff_until`。
    pub fn clear(&self, scope: &str) -> Result<()> {
        rate::clear(self.store, self.profile_id, scope)
    }

    /// 在途许可数。没有许可在飞时是 0。
    pub fn in_flight(&self) -> usize {
        self.in_flight.load(Ordering::SeqCst)
    }

    /// 时钟按 Unix 毫秒解释。生产时钟由 `new` 定成 `UnixClock`；`with_clock` 的注入
    /// 口只给测试，注入的时钟必须是 epoch 基准的（`rate_state` 两边同一个时间基）。
    fn now_ms(&self) -> i64 {
        self.clock.now().as_millis() as i64
    }

    /// 本次间隔：最小间隔加对称抖动。
    fn interval_ms(&self, class: RateClass) -> i64 {
        let budget = BUDGETS[class.index()];
        let base = budget.min_interval.as_millis() as i64;
        let jitter = budget.jitter.as_millis() as i64;
        if jitter == 0 {
            return base;
        }
        let mut rng = self.jitter.lock().expect("jitter rng lock");
        base + rng.random_range(-jitter..=jitter)
    }
}

/// 等待重试的错开量，0 到 `STAGGER_MAX_MS` 毫秒。
///
/// 用 pid 与 `(scope, until)` 散列：同一个 `with_seed(42)` 的测试进程内逐次可复现，
/// 两个真实进程拿到不同偏移。`DefaultHasher::new()` 的键是固定的，所以不是随机数，
/// 是「谁在等」的函数。
fn stagger_ms(scope: &str, until: i64) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    std::process::id().hash(&mut hasher);
    scope.hash(&mut hasher);
    until.hash(&mut hasher);
    hasher.finish() % (STAGGER_MAX_MS + 1)
}

/// 一次许可。Drop 即归还：闸门不缓存、不吞许可，也不需要调用方显式释放。
#[derive(Debug)]
pub struct Permit<'a> {
    in_flight: &'a AtomicUsize,
}

impl<'a> Permit<'a> {
    fn new(in_flight: &'a AtomicUsize) -> Self {
        in_flight.fetch_add(1, Ordering::SeqCst);
        Self { in_flight }
    }
}

impl Drop for Permit<'_> {
    fn drop(&mut self) {
        self.in_flight.fetch_sub(1, Ordering::SeqCst);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_restart_stagger_is_bounded_and_reproducible() {
        for until in [1_700_000_000_000, 1_700_000_060_000, 1_700_003_600_000] {
            let stagger = stagger_ms("endpoint:mooc1/visit/stucoursemiddle", until);
            assert!(
                stagger <= STAGGER_MAX_MS,
                "错开量 {stagger}ms 超过上限 {STAGGER_MAX_MS}ms"
            );
            assert_eq!(
                stagger,
                stagger_ms("endpoint:mooc1/visit/stucoursemiddle", until),
                "同一进程、同一次等待的错开量必须稳定"
            );
        }
    }
}
