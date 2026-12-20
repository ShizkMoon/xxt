//! 账号内 worker 池（D10）：并发默认 2、上限 4，每跳前按 uniform(30,90)s 重掷间隔（D9）。
//!
//! 池是调度策略，不含网络与数据库：一跳做什么由调用方以闭包传入（M4 的 brush 接
//! transport 与解析器），状态转移与事件走 `CheckpointStore` / `EventSink` 端口。
//! 并发是「同时在飞的 job 数」，不是线程数：一跳的 I/O 在 30-90s 间隔里占比可忽略，
//! 池因此单线程跑事件循环；需要跨账号并行时，调用方按账号各起一个池（一个线程一个池）。
//!
//! 时间全部走注入的 `Clock`。唯一实现之外的用途是测试里的虚拟时钟：`sleep_until`
//! 只推进虚拟时间，整条状态机路径因此可在毫秒内确定性跑完（D1 的 fake clock 理由）。

use std::collections::VecDeque;
use std::time::{Duration, Instant};

use crate::engine::error::EngineError;
use crate::engine::event::Event;
use crate::engine::job::{JobRecord, JobState, PauseCause};
use crate::engine::pacing::{SECONDS_MAX, SECONDS_MIN};
use crate::engine::port::{CheckpointStore, EventSink};
use crate::engine::state::{after_failure, TransitionCause};

/// 账号内并发默认值（D10，出处 Samueli924 config jobs=2 一侧的保守起点）。
pub const DEFAULT_CONCURRENCY: usize = 2;

/// 账号内并发上限（D10）。删掉上限的损失：风控面不可控。
pub const MAX_CONCURRENCY: usize = 4;

/// 注入时钟。`now` 是自引擎启动以来的单调时刻。
pub trait Clock: Send + Sync {
    fn now(&self) -> Duration;
    /// 睡到 `deadline`。已经过了就直接返回。
    fn sleep_until(&self, deadline: Duration);
}

/// 真实时钟，给 M4 的 brush 用；测试注入虚拟时钟。
pub struct SystemClock {
    start: Instant,
}

impl SystemClock {
    pub fn new() -> Self {
        Self {
            start: Instant::now(),
        }
    }
}

impl Default for SystemClock {
    fn default() -> Self {
        Self::new()
    }
}

impl Clock for SystemClock {
    fn now(&self) -> Duration {
        self.start.elapsed()
    }

    fn sleep_until(&self, deadline: Duration) {
        let now = self.start.elapsed();
        if deadline > now {
            std::thread::sleep(deadline - now);
        }
    }
}

/// 一跳前的等待：`uniform(SECONDS_MIN, SECONDS_MAX)`，由调用方给一个 [0,1] 采样。
///
/// 采样从外面进来，随机源（rand）留在 pacing 一侧，池只负责把 [0,1] 映射到区间并每跳重掷。
pub fn hop_wait(unit_sample: f64) -> Duration {
    let unit = unit_sample.clamp(0.0, 1.0);
    let secs = SECONDS_MIN as f64 + unit * (SECONDS_MAX - SECONDS_MIN) as f64;
    Duration::from_secs_f64(secs)
}

/// 池的并发配置。0 与超过上限的输入都夹到合法区间，构造即合法。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PoolConfig {
    concurrency: usize,
}

impl PoolConfig {
    pub fn new(concurrency: usize) -> Self {
        Self {
            concurrency: concurrency.clamp(1, MAX_CONCURRENCY),
        }
    }

    pub fn concurrency(self) -> usize {
        self.concurrency
    }
}

impl Default for PoolConfig {
    fn default() -> Self {
        Self::new(DEFAULT_CONCURRENCY)
    }
}

/// 一跳的结论，由任务点处理器（M4）给出。池据此推进状态机。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HopOutcome {
    /// 尚未通过，checkpoint 推进到 `secs`，`total` 是该任务点总时长。
    Progress { secs: u32, total: u32 },
    /// 服务端 `isPassed` 为真，唯一完成判据。
    Passed,
    /// 上报到位但复查仍未通过（D7）：停，不重试。
    Unconfirmed,
    /// 命中 captcha / risk / manual / window。前两者是账号级暂停：池把同账号在飞的 job
    /// 一并暂停并停下（roadmap M4 交付物 6）；后两者只停这一个 job。
    Paused(PauseCause),
    /// 命中 quiz 任务点，`AnswerSource` 没有预载答案（architecture.md §9.2）。
    ///
    /// 池把它当单个 job 的暂停：落 `paused(manual)`，发 `Paused` 事件，然后继续认领下一个
    /// job。等答案不是失败也不是账号级结论，`RunOutcome` 因此还是 `Drained`；输出 question-set
    /// 与 exit 9 是调用方（B7）的事。
    NeedsAnswer,
    /// Transport 类错误，`message` 落 `jobs.last_error`。
    Failed { message: String },
}

/// `run` 的结束方式。调用方靠它区分「全部落定」与「账号被暂停」，后者等人工解锁
/// （captcha 回放要 exit=3，D8 / roadmap §6）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RunOutcome {
    /// 所有 job 都离开了 running：done、dead、skipped、unconfirmed、paused(manual|window)。
    Drained,
    /// 账号级暂停（captcha/risk）：在飞的 job 全部暂停，剩下 queued 的留给人工 resume。
    AccountPaused(PauseCause),
}

struct Slot {
    /// `jobs` 切片里的下标。
    index: usize,
    next_at: Duration,
}

/// 一个账号的池。
pub struct Pool<'a> {
    config: PoolConfig,
    clock: &'a dyn Clock,
    store: &'a dyn CheckpointStore,
    sink: &'a dyn EventSink,
}

impl<'a> Pool<'a> {
    pub fn new(
        config: PoolConfig,
        clock: &'a dyn Clock,
        store: &'a dyn CheckpointStore,
        sink: &'a dyn EventSink,
    ) -> Self {
        Self {
            config,
            clock,
            store,
            sink,
        }
    }

    /// 跑完所有 queued 的 job，直到它们各自离开 running。
    ///
    /// 返回值区分两种停下：`RunOutcome::Drained` 是全部落定（含 paused：等外部答案、窗口外、
    /// 人工暂停都算落定），`AccountPaused` 是 captcha/risk 把账号停了、剩下 queued 的行等人工
    /// resume（调用方据此回 exit=3，D8）。一个 quiz job 等答案不改账号级结论。
    ///
    /// 输入行必须是 queued：崩溃残留的 running 行先由 `crate::engine::orphan::recover_orphans`
    /// 置回 queued 再进来（§5.4 第 2 条）。`sample` 每次需要新间隔时调用一次，`hop`
    /// 每次执行一跳调用一次；`hop` 返回 `Err` 表示账号级中止，此时该行留在 running，
    /// 下次启动由 orphan 检测修复。
    pub fn run(
        &self,
        jobs: &mut [JobRecord],
        sample: &mut dyn FnMut() -> f64,
        hop: &mut dyn FnMut(&JobRecord) -> Result<HopOutcome, EngineError>,
    ) -> Result<RunOutcome, EngineError> {
        let mut ready: VecDeque<usize> = jobs
            .iter()
            .enumerate()
            .filter(|(_, job)| job.state == JobState::Queued)
            .map(|(index, _)| index)
            .collect();
        // 退避重排的 queued 行：排队时刻早于它就不认领。
        let mut delayed: Vec<(usize, Duration)> = Vec::new();
        let mut in_flight: Vec<Slot> = Vec::with_capacity(self.config.concurrency());

        loop {
            let mut now = self.clock.now();

            while in_flight.len() < self.config.concurrency() {
                let index = match ready.pop_front() {
                    Some(index) => index,
                    None => match delayed.iter().position(|(_, at)| *at <= now) {
                        Some(position) => delayed.swap_remove(position).0,
                        None => break,
                    },
                };
                self.store
                    .transition(jobs[index].id, JobState::Running, None)?;
                jobs[index].state = JobState::Running;
                in_flight.push(Slot {
                    index,
                    next_at: now,
                });
            }

            // 只为能在身份空位时补位的 delayed 行设闹钟：满员时 delayed 的到期时刻
            // 无人在等，把它并进来会让 sleep_until 立刻返回、循环原地空转（100% CPU）。
            let mut wake = in_flight.iter().map(|slot| slot.next_at).min();
            if in_flight.len() < self.config.concurrency() {
                if let Some(at) = delayed.iter().map(|(_, at)| *at).min() {
                    wake = Some(wake.map_or(at, |w| w.min(at)));
                }
            }
            let Some(wake) = wake else {
                break;
            };

            if !in_flight.iter().any(|slot| slot.next_at <= now) {
                self.clock.sleep_until(wake);
                now = self.clock.now().max(wake);
            }

            let Some(position) = in_flight
                .iter()
                .enumerate()
                .filter(|(_, slot)| slot.next_at <= now)
                .min_by_key(|(_, slot)| slot.next_at)
                .map(|(position, _)| position)
            else {
                // 只有 delayed 到期：睡醒后回到补位，把它认领进来。
                continue;
            };
            let index = in_flight.remove(position).index;
            let id = jobs[index].id;

            let outcome = match hop(&jobs[index]) {
                Ok(outcome) => outcome,
                Err(error) => {
                    self.sink.publish(Event::Error {
                        job_id: None,
                        message: error.to_string(),
                    });
                    return Err(error);
                }
            };

            let account_paused = matches!(
                outcome,
                HopOutcome::Paused(PauseCause::Captcha | PauseCause::Risk)
            );

            match outcome {
                HopOutcome::Progress { secs, total } => {
                    self.store.checkpoint(id, secs)?;
                    jobs[index].checkpoint_secs = secs;
                    self.sink.publish(Event::Progress {
                        job_id: id,
                        secs,
                        total,
                    });
                    in_flight.push(Slot {
                        index,
                        // 从跳结束计时，否则真实时钟下间隔会被这一跳的耗时吃掉一截。
                        next_at: self.clock.now() + hop_wait(sample()),
                    });
                }
                HopOutcome::Passed => {
                    self.store.transition(id, JobState::Done, None)?;
                    jobs[index].state = JobState::Done;
                    self.sink.publish(Event::Passed { job_id: id });
                }
                HopOutcome::Unconfirmed => {
                    self.store.transition(id, JobState::Unconfirmed, None)?;
                    jobs[index].state = JobState::Unconfirmed;
                    // 六名事件里没有 Unconfirmed（D7 §6.3），落到 Error 上让 watch 看到停点。
                    self.sink.publish(Event::Error {
                        job_id: Some(id),
                        message: "上报后复查仍未通过".to_string(),
                    });
                }
                HopOutcome::Paused(cause) => {
                    self.pause(&mut jobs[index], cause)?;
                    if account_paused {
                        for slot in in_flight.drain(..) {
                            self.pause(&mut jobs[slot.index], cause)?;
                        }
                        // 账号级暂停（captcha/risk）：剩下的 queued 行留给人工 resume，池停下。
                        return Ok(RunOutcome::AccountPaused(cause));
                    }
                }
                HopOutcome::NeedsAnswer => {
                    // 只停当前 job：槽位直接空出来，下一轮循环认领下一个 queued 行。
                    self.pause(&mut jobs[index], PauseCause::Manual)?;
                }
                HopOutcome::Failed { message } => {
                    let attempts = self.store.fail(id, &message)?;
                    jobs[index].attempts = attempts;
                    self.sink.publish(Event::Error {
                        job_id: Some(id),
                        message,
                    });
                    let next = after_failure(attempts);
                    self.store.transition(id, next, None)?;
                    jobs[index].state = next;
                    if next == JobState::Queued {
                        // 退避时长取一次正常上报间隔：D9 没有单独的失败退避表，不自创倍数。
                        delayed.push((index, self.clock.now() + hop_wait(sample())));
                    }
                }
            }
        }

        Ok(RunOutcome::Drained)
    }

    /// Running → Paused：一条事务写状态与原因，再广播事件。
    ///
    /// 落库的 `paused_reason` 取 `cause.persisted()`（9010 的 `risk` 落 `manual`），事件带
    /// 完整的运行时原因：库里看不到 `risk`，流水里看得到，两处信息不重复存也不相互矛盾。
    fn pause(&self, job: &mut JobRecord, cause: PauseCause) -> Result<(), EngineError> {
        self.store.transition(
            job.id,
            JobState::Paused,
            Some(TransitionCause::Pause(cause)),
        )?;
        job.state = JobState::Paused;
        job.paused_reason = Some(cause.persisted());
        self.sink.publish(Event::Paused {
            job_id: job.id,
            cause,
        });
        Ok(())
    }
}
