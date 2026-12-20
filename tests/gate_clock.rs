//! A3 验收：闸门节奏、抖动可复现、端点级退避、假时钟。
//!
//! 全部离线：时间来自假时钟（`Clock::now` 的 Duration 按 Unix 毫秒解释），抖动用
//! seed 42 的确定性源，测试里没有一次真睡。唯一的例外是
//! `a_production_gate_writes_epoch_milliseconds_and_does_not_stall`：它用生产构造的
//! `UnixClock`，只断言游标落在现在的几秒内，不等任何间隔。

use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use xxt::config::Paths;
use xxt::engine::pool::Clock;
use xxt::proto::class::{class_scope, scope_for, RateClass};
use xxt::proto::endpoints::COURSE_PAGE;
use xxt::proto::error::ProtoError;
use xxt::run::gate::{AccountGate, BUDGETS, JITTER_SEED, STAGGER_MAX_MS};
use xxt::store::rate;
use xxt::store::Store;

/// 假时钟的起点：2023-11-14 22:13:20 UTC，一个整数毫秒。
const T0: i64 = 1_700_000_000_000;

/// 假时钟：`now` 就是 Unix 毫秒，`sleep_until` 把指针拨过去，不真睡。
struct FakeClock {
    now_ms: AtomicI64,
}

impl FakeClock {
    fn at(now_ms: i64) -> Arc<Self> {
        Arc::new(Self {
            now_ms: AtomicI64::new(now_ms),
        })
    }

    fn now_ms(&self) -> i64 {
        self.now_ms.load(Ordering::SeqCst)
    }

    fn advance(&self, delta_ms: i64) {
        self.now_ms.fetch_add(delta_ms, Ordering::SeqCst);
    }
}

impl Clock for FakeClock {
    fn now(&self) -> Duration {
        Duration::from_millis(self.now_ms() as u64)
    }

    fn sleep_until(&self, deadline: Duration) {
        // 只进不退：真实时钟不会倒流，测试也不许靠倒流凑出间隔。
        self.now_ms
            .fetch_max(deadline.as_millis() as i64, Ordering::SeqCst);
    }
}

/// 会少睡一次的假时钟：模拟「醒来发现游标又被人推远」的等待者。
///
/// `now` 仍是 Unix 毫秒；`sleeps` 记下每次被要求的到期时刻，用来断言重试的错开量。
/// 少睡的那一次推进到 `deadline - SHORT_SLEEP_MS`，于是调用方醒来时游标还没到。
const SHORT_SLEEP_MS: i64 = 300;

struct ShortSleepClock {
    now_ms: AtomicI64,
    sleeps: Mutex<Vec<i64>>,
    shorten_next: AtomicBool,
}

impl ShortSleepClock {
    fn at(now_ms: i64) -> Arc<Self> {
        Arc::new(Self {
            now_ms: AtomicI64::new(now_ms),
            sleeps: Mutex::new(Vec::new()),
            shorten_next: AtomicBool::new(false),
        })
    }

    fn sleeps(&self) -> Vec<i64> {
        self.sleeps.lock().expect("sleeps lock").clone()
    }

    fn shorten_next_sleep(&self) {
        self.shorten_next.store(true, Ordering::SeqCst);
    }
}

impl Clock for ShortSleepClock {
    fn now(&self) -> Duration {
        Duration::from_millis(self.now_ms.load(Ordering::SeqCst) as u64)
    }

    fn sleep_until(&self, deadline: Duration) {
        let deadline_ms = deadline.as_millis() as i64;
        self.sleeps.lock().expect("sleeps lock").push(deadline_ms);
        let target = if self.shorten_next.swap(false, Ordering::SeqCst) {
            deadline_ms - SHORT_SLEEP_MS
        } else {
            deadline_ms
        };
        // 只进不退：真实时钟不会倒流。
        self.now_ms.fetch_max(target, Ordering::SeqCst);
    }
}

/// 每个测试一个独立根。
struct Scratch {
    path: PathBuf,
}

impl Scratch {
    fn new(tag: &str) -> Self {
        static COUNTER: AtomicU32 = AtomicU32::new(0);
        let nth = COUNTER.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!("xxt-a3-{tag}-{}-{nth}", std::process::id()));
        if let Err(err) = fs::create_dir_all(&path) {
            panic!("建测试根失败 {}：{err}", path.display());
        }
        Self { path }
    }

    fn paths(&self) -> Paths {
        Paths::at(self.path.join("xxt"))
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

/// 闸门要的只是「这个 profile 存在」：`rate_state.profile_id` 挂着外键。测试不登录，
/// 直接插一行最小账号，`phone` 用可读的假号。
const PROFILE: i64 = 1;

fn seed_profile(paths: &Paths, profile_id: i64) {
    let conn = rusqlite::Connection::open(paths.db_file()).expect("插账号");
    conn.execute(
        "INSERT INTO profiles (id, phone, name, uid, fid, created_at)
         VALUES (?1, ?2, '', '', '', 0)",
        rusqlite::params![profile_id, format!("1380000{profile_id:04}")],
    )
    .expect("插 profiles 行");
}

#[test]
fn page_requests_are_paced_and_the_total_window_stays_in_band() {
    let scratch = Scratch::new("window");
    let paths = scratch.paths();
    let store = Store::open(&paths).expect("开库");
    seed_profile(&paths, PROFILE);
    let clock = FakeClock::at(T0);
    let gate = AccountGate::with_clock(&store, clock.clone(), 1);
    let scope = class_scope(RateClass::Page);

    let mut sent_at = Vec::with_capacity(100);
    for _ in 0..100 {
        let permit = gate.acquire(RateClass::Page, &scope).expect("许可");
        sent_at.push(clock.now_ms());
        drop(permit);
    }

    let gaps: Vec<i64> = sent_at.windows(2).map(|pair| pair[1] - pair[0]).collect();
    assert_eq!(gaps.len(), 99, "100 次请求有 99 个相邻间隔");
    for gap in &gaps {
        assert!(
            *gap >= 540,
            "相邻间隔 {gap}ms 低于硬下界 540ms（900 − 360）"
        );
        assert!(*gap <= 1260, "相邻间隔 {gap}ms 高过抖动上界 1260ms");
    }

    let total = sent_at[99] - sent_at[0];
    assert!(
        (83_000..=95_000).contains(&total),
        "100 次 Page 的总窗口 {total}ms 应落在 [83000, 95000]（期望 89.1s）"
    );

    let row = rate::load(&store, 1, &scope)
        .expect("读 rate_state")
        .expect("节奏行");
    assert_eq!(row.class, "Page");
    let ahead = row.next_at - sent_at[99];
    assert!(
        (540..=1260).contains(&ahead),
        "最后一发的游标应当领先 {ahead}ms 落在 [540, 1260] 内"
    );
    assert_eq!(row.strikes, 0);
    assert_eq!(row.backoff_until, None);
}

#[test]
fn jitter_with_seed_42_reproduces_the_same_sequence() {
    let mut sequences = Vec::new();
    for tag in ["seed-a", "seed-b"] {
        let scratch = Scratch::new(tag);
        let paths = scratch.paths();
        let store = Store::open(&paths).expect("开库");
        seed_profile(&paths, PROFILE);
        let clock = FakeClock::at(T0);
        let gate = AccountGate::with_clock(&store, clock.clone(), 1);
        let scope = class_scope(RateClass::List);

        let mut sent_at = Vec::new();
        for _ in 0..20 {
            drop(gate.acquire(RateClass::List, &scope).expect("许可"));
            sent_at.push(clock.now_ms());
        }
        sequences.push(sent_at);
    }
    assert_eq!(JITTER_SEED, 42);
    assert_eq!(
        sequences[0], sequences[1],
        "固定 seed 42 的两次运行必须给出同一串间隔"
    );
    assert_eq!(sequences[0].len(), 20);
}

#[test]
fn budgets_match_the_design_table() {
    let table = [
        (RateClass::Auth, 2000, 1, 0),
        (RateClass::Page, 900, 2, 360),
        (RateClass::List, 600, 3, 240),
        (RateClass::Media, 2100, 1, 840),
        (RateClass::Binary, 400, 2, 0),
        (RateClass::Write, 3000, 1, 0),
    ];
    for (class, min_interval_ms, burst, jitter_ms) in table {
        let budget = BUDGETS[class.index()];
        assert_eq!(
            budget.min_interval,
            Duration::from_millis(min_interval_ms),
            "{} 的最小间隔",
            class.as_str()
        );
        assert_eq!(budget.burst, burst, "{} 的 burst", class.as_str());
        assert_eq!(
            budget.jitter,
            Duration::from_millis(jitter_ms),
            "{} 的抖动",
            class.as_str()
        );
    }
}

#[test]
fn one_hit_backs_off_only_the_endpoint_that_was_hit() {
    let scratch = Scratch::new("hit");
    let paths = scratch.paths();
    let store = Store::open(&paths).expect("开库");
    seed_profile(&paths, PROFILE);
    let clock = FakeClock::at(T0);
    let gate = AccountGate::with_clock(&store, clock.clone(), 1);

    // 先把五类的游标与命中端点的行都写出来，才能断言「其余为 NULL」。
    let mut scopes: Vec<String> = Vec::new();
    for class in [
        RateClass::Page,
        RateClass::List,
        RateClass::Media,
        RateClass::Binary,
        RateClass::Write,
    ] {
        let scope = class_scope(class);
        drop(gate.acquire(class, &scope).expect("许可"));
        scopes.push(scope);
    }
    let hit_scope = scope_for(COURSE_PAGE.id);
    drop(gate.acquire(RateClass::Page, &hit_scope).expect("许可"));
    scopes.push(hit_scope.clone());

    let hit = gate
        .note_hit(RateClass::Page, &hit_scope)
        .expect("记录一次 9010");
    assert_eq!(hit.strikes, 1);
    assert_eq!(hit.probe_after_secs, 60);
    assert_eq!(hit.backoff_until, T0 + 60_000);

    // 库里只有命中端点那一行有 backoff_until。
    let conn = rusqlite::Connection::open(paths.db_file()).expect("读库");
    let with_backoff: Vec<String> = {
        let mut stmt = conn
            .prepare("SELECT scope FROM rate_state WHERE backoff_until IS NOT NULL ORDER BY scope")
            .expect("查退避行");
        stmt.query_map([], |row| row.get(0))
            .expect("遍历退避行")
            .map(|scope| scope.expect("scope"))
            .collect()
    };
    assert_eq!(
        with_backoff,
        vec![hit_scope.clone()],
        "9010 只写在命中端点那一行上"
    );
    let rows: i64 = conn
        .query_row("SELECT COUNT(*) FROM rate_state", [], |row| row.get(0))
        .expect("数行");
    assert_eq!(rows as usize, scopes.len(), "每个 scope 一行，不多不少");

    // 命中端点在退避期内直接判 Risk，并带上端点与到期时刻。
    let err = gate
        .acquire(RateClass::Page, &hit_scope)
        .expect_err("退避未到期时不该发请求");
    let proto = err
        .downcast_ref::<ProtoError>()
        .expect("应当是可分类的 ProtoError");
    match proto {
        ProtoError::Risk { endpoint, until } => {
            assert_eq!(endpoint, COURSE_PAGE.id, "退避报错要带端点 id");
            assert_eq!(*until, Some(T0 + 60_000), "退避报错要带到期时刻");
        }
        other => panic!("退避未到期应判 Risk(10)，实际 {other:?}"),
    }

    // 其它端点的行没有被预置退避。
    for scope in &scopes {
        let row = rate::load(&store, 1, scope).expect("读行").expect("行存在");
        if *scope == hit_scope {
            assert_eq!(row.backoff_until, Some(T0 + 60_000));
        } else {
            assert_eq!(row.backoff_until, None, "{scope} 不该有退避");
            assert_eq!(row.strikes, 0, "{scope} 不该有 strikes");
        }
    }
}

#[test]
fn three_hits_double_the_probe_and_a_quiet_day_resets_strikes() {
    let scratch = Scratch::new("strikes");
    let paths = scratch.paths();
    let store = Store::open(&paths).expect("开库");
    seed_profile(&paths, PROFILE);
    let clock = FakeClock::at(T0);
    let gate = AccountGate::with_clock(&store, clock.clone(), 1);
    let scope = scope_for(COURSE_PAGE.id);

    drop(gate.acquire(RateClass::Page, &scope).expect("许可"));

    let first = gate.note_hit(RateClass::Page, &scope).expect("第 1 次");
    let second = gate.note_hit(RateClass::Page, &scope).expect("第 2 次");
    let third = gate.note_hit(RateClass::Page, &scope).expect("第 3 次");
    assert_eq!(
        (
            first.probe_after_secs,
            second.probe_after_secs,
            third.probe_after_secs
        ),
        (60, 120, 240),
        "连续命中依次翻倍"
    );
    assert_eq!(third.strikes, 3);
    assert_eq!(third.backoff_until, T0 + 240_000);

    let row = rate::load(&store, 1, &scope).expect("读行").expect("行");
    assert_eq!(row.strikes, 3);

    // 24 小时没有新增命中：下一次发请求时 strikes 归零。
    clock.advance(24 * 60 * 60 * 1000);
    drop(
        gate.acquire(RateClass::Page, &scope)
            .expect("退避过期后放行"),
    );

    let row = rate::load(&store, 1, &scope).expect("读行").expect("行");
    assert_eq!(row.strikes, 0, "24 小时无新增命中后 strikes 归零");
    assert_eq!(row.backoff_until, None, "过期的退避随这一发清掉");
}

#[test]
fn a_successful_probe_clears_the_backoff() {
    let scratch = Scratch::new("clear");
    let paths = scratch.paths();
    let store = Store::open(&paths).expect("开库");
    seed_profile(&paths, PROFILE);
    let clock = FakeClock::at(T0);
    let gate = AccountGate::with_clock(&store, clock.clone(), 1);
    let scope = scope_for(COURSE_PAGE.id);

    gate.note_hit(RateClass::Page, &scope).expect("命中");
    gate.clear(&scope).expect("探测成功");

    let row = rate::load(&store, 1, &scope).expect("读行").expect("行");
    assert_eq!(row.strikes, 0);
    assert_eq!(row.backoff_until, None);
    drop(gate.acquire(RateClass::Page, &scope).expect("清完就该放行"));
}

#[test]
fn a_permit_is_released_on_drop_and_never_blocks_for_real() {
    let scratch = Scratch::new("permit");
    let paths = scratch.paths();
    let store = Store::open(&paths).expect("开库");
    seed_profile(&paths, PROFILE);
    let clock = FakeClock::at(T0);
    let gate = AccountGate::with_clock(&store, clock.clone(), 1);
    let scope = class_scope(RateClass::Page);

    let permit = gate.acquire(RateClass::Page, &scope).expect("许可");
    assert_eq!(gate.in_flight(), 1, "许可在手上时算在途");
    drop(permit);
    assert_eq!(gate.in_flight(), 0, "drop 立刻归还，不等超时");

    let started = Instant::now();
    drop(gate.acquire(RateClass::Page, &scope).expect("第二次许可"));
    assert!(
        started.elapsed() < Duration::from_secs(1),
        "等待只能发生在假时钟上，真线程不许被睡住"
    );
}

#[test]
fn two_processes_never_both_think_they_can_send() {
    let scratch = Scratch::new("two-procs");
    let paths = scratch.paths();
    let first = Store::open(&paths).expect("第一条连接");
    seed_profile(&paths, PROFILE);
    let second = Store::open(&paths).expect("第二条连接");
    let clock = FakeClock::at(T0);
    let gate_a = AccountGate::with_clock(&first, clock.clone(), 1);
    let gate_b = AccountGate::with_clock(&second, clock.clone(), 1);
    let scope = class_scope(RateClass::Page);

    drop(gate_a.acquire(RateClass::Page, &scope).expect("A 的许可"));
    assert_eq!(clock.now_ms(), T0, "A 首发不用等");

    drop(gate_b.acquire(RateClass::Page, &scope).expect("B 的许可"));
    let waited = clock.now_ms() - T0;
    assert!(
        waited >= 540,
        "B 必须看到 A 写下的游标并等到点，实际只等了 {waited}ms"
    );
}

#[test]
fn a_production_gate_writes_epoch_milliseconds_and_does_not_stall() {
    let scratch = Scratch::new("epoch");
    let paths = scratch.paths();
    let store = Store::open(&paths).expect("开库");
    seed_profile(&paths, PROFILE);
    // 生产构造不带时钟：如果它接的是进程内相对时钟，这行的 `next_at` 会是十万量级，
    // 与上一个进程写下的 epoch 游标差半个世纪，下一次 acquire 会睡到 epoch 追平。
    let gate = AccountGate::new(&store, PROFILE);
    let scope = scope_for(COURSE_PAGE.id);

    let started = Instant::now();
    drop(gate.acquire(RateClass::Page, &scope).expect("首次许可"));
    assert!(
        started.elapsed() < Duration::from_secs(1),
        "首次 acquire 不该等待，实际 {:?}",
        started.elapsed()
    );

    let now_ms = xxt::run::clock::UnixClock::new().now().as_millis() as i64;
    let row = rate::load(&store, PROFILE, &scope)
        .expect("读 rate_state")
        .expect("节奏行");
    assert!(
        row.next_at > 1_600_000_000_000,
        "游标必须是 Unix 毫秒，实际 {}",
        row.next_at
    );
    let ahead = row.next_at - now_ms;
    assert!(
        (-1_000..=5_000).contains(&ahead),
        "游标应落在 now 之后一个间隔内，实际 {ahead}ms"
    );
}

#[test]
fn a_hit_never_shortens_an_existing_backoff() {
    let scratch = Scratch::new("extend");
    let paths = scratch.paths();
    let store = Store::open(&paths).expect("开库");
    seed_profile(&paths, PROFILE);
    let clock = FakeClock::at(T0);
    let gate = AccountGate::with_clock(&store, clock.clone(), 1);
    let scope = scope_for(COURSE_PAGE.id);

    // 库里已有一条 30 分钟的退避（人工设定或上一轮留下的）。这一次命中只算出 120 秒，
    // 不能把冷却改短。
    let conn = rusqlite::Connection::open(paths.db_file()).expect("写库");
    conn.execute(
        "INSERT INTO rate_state (profile_id, scope, class, next_at, backoff_until, strikes, last_hit)
         VALUES (?1, ?2, 'Page', 0, ?3, 1, ?4)",
        rusqlite::params![PROFILE, scope, T0 + 1_800_000, T0],
    )
    .expect("预置长退避");
    drop(conn);

    let hit = gate.note_hit(RateClass::Page, &scope).expect("命中");
    assert_eq!(hit.strikes, 2);
    assert_eq!(hit.probe_after_secs, 120);
    assert_eq!(
        hit.backoff_until,
        T0 + 1_800_000,
        "已有更远的退避不能被 120 秒覆盖"
    );

    let row = rate::load(&store, PROFILE, &scope)
        .expect("读 row")
        .expect("行");
    assert_eq!(row.backoff_until, Some(T0 + 1_800_000));
}

#[test]
fn a_waiter_that_wakes_early_restarts_with_a_bounded_stagger() {
    let scratch = Scratch::new("stagger");
    let paths = scratch.paths();
    let store = Store::open(&paths).expect("开库");
    seed_profile(&paths, PROFILE);
    let clock = ShortSleepClock::at(T0);
    let gate = AccountGate::with_clock(&store, clock.clone(), 1);
    let scope = class_scope(RateClass::Page);

    // 首发只写游标，不睡。
    drop(gate.acquire(RateClass::Page, &scope).expect("首发许可"));
    assert!(clock.sleeps().is_empty(), "首发不该等");

    // 第二发睡到游标，但这一觉少睡 300ms：醒来仍是 Wait，走错开重试的那条路。
    clock.shorten_next_sleep();
    drop(gate.acquire(RateClass::Page, &scope).expect("第二发许可"));

    let sleeps = clock.sleeps();
    assert_eq!(sleeps.len(), 2, "应当睡两次：一次到点、一次醒来重试");
    let stagger = sleeps[1] - sleeps[0];
    assert!(
        (0..=STAGGER_MAX_MS as i64).contains(&stagger),
        "重试的错开量要在 0..={STAGGER_MAX_MS}ms，实际 {stagger}ms"
    );
}
