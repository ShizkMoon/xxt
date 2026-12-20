//! 测试替身：虚拟时钟、内存 CheckpointStore、事件记录器。
//!
//! MemStore 的 `transition` 会走一遍 `JobState::transition`，所以池只要写出矩阵里没有的
//! 边，测试立刻报 `IllegalTransition`，不用到真库才发现。

#![allow(dead_code)]

use std::collections::{BTreeMap, HashMap};
use std::sync::Mutex;
use std::time::Duration;

use xxt::engine::{
    CheckpointStore, Clock, EngineError, Event, EventSink, JobKind, JobRecord, JobState,
    TransitionCause,
};

/// 虚拟时钟：`sleep_until` 把当前时刻推到 deadline，并把每次调用记下来供断言。
pub struct FakeClock {
    now: Mutex<Duration>,
    sleeps: Mutex<Vec<Duration>>,
}

impl FakeClock {
    pub fn new() -> Self {
        Self {
            now: Mutex::new(Duration::ZERO),
            sleeps: Mutex::new(Vec::new()),
        }
    }

    pub fn sleeps(&self) -> Vec<Duration> {
        self.sleeps.lock().unwrap().clone()
    }
}

impl Default for FakeClock {
    fn default() -> Self {
        Self::new()
    }
}

impl Clock for FakeClock {
    fn now(&self) -> Duration {
        *self.now.lock().unwrap()
    }

    fn sleep_until(&self, deadline: Duration) {
        self.sleeps.lock().unwrap().push(deadline);
        let mut now = self.now.lock().unwrap();
        if deadline > *now {
            *now = deadline;
        }
    }
}

/// 内存 jobs 表，外加转移流水与在飞峰值。每行带 `profile_id` 与 `last_error`，
/// 对应真库的两列：`running` 按账号过滤，`fail` 落最后一次错误。
struct MemRow {
    record: JobRecord,
    profile_id: i64,
    last_error: Option<String>,
}

#[derive(Default)]
struct StoreState {
    rows: BTreeMap<i64, MemRow>,
    transitions: Vec<(i64, JobState, JobState)>,
    resets: Vec<i64>,
    max_running: usize,
}

impl StoreState {
    fn note_running(&mut self) {
        let running = self
            .rows
            .values()
            .filter(|row| row.record.state == JobState::Running)
            .count();
        self.max_running = self.max_running.max(running);
    }

    fn get_mut(&mut self, job_id: i64) -> Result<&mut MemRow, EngineError> {
        self.rows
            .get_mut(&job_id)
            .ok_or_else(|| EngineError::Store(format!("jobs 里没有 {job_id}")))
    }
}

pub struct MemStore {
    state: Mutex<StoreState>,
}

impl MemStore {
    pub fn new(jobs: &[JobRecord]) -> Self {
        Self::new_for_profile(jobs, 0)
    }

    /// 这些行所属的账号。池的测试不关心账号，orphan 的测试要用真 profile id 走过滤。
    pub fn new_for_profile(jobs: &[JobRecord], profile_id: i64) -> Self {
        let rows = jobs
            .iter()
            .map(|job| {
                (
                    job.id,
                    MemRow {
                        record: job.clone(),
                        profile_id,
                        last_error: None,
                    },
                )
            })
            .collect();
        Self {
            state: Mutex::new(StoreState {
                rows,
                ..StoreState::default()
            }),
        }
    }

    pub fn get(&self, job_id: i64) -> JobRecord {
        self.state.lock().unwrap().rows[&job_id].record.clone()
    }

    pub fn last_error(&self, job_id: i64) -> Option<String> {
        self.state.lock().unwrap().rows[&job_id].last_error.clone()
    }

    pub fn transitions(&self) -> Vec<(i64, JobState, JobState)> {
        self.state.lock().unwrap().transitions.clone()
    }

    pub fn resets(&self) -> Vec<i64> {
        self.state.lock().unwrap().resets.clone()
    }

    pub fn max_running(&self) -> usize {
        self.state.lock().unwrap().max_running
    }
}

impl CheckpointStore for MemStore {
    fn transition(
        &self,
        job_id: i64,
        to: JobState,
        cause: Option<TransitionCause>,
    ) -> Result<(), EngineError> {
        let mut state = self.state.lock().unwrap();
        let from = {
            let row = state.get_mut(job_id)?;
            let from = row.record.state;
            row.record.state = from.transition(to, cause)?;
            row.record.paused_reason = cause.and_then(|cause| cause.paused_reason());
            from
        };
        state.transitions.push((job_id, from, to));
        state.note_running();
        Ok(())
    }

    fn checkpoint(&self, job_id: i64, secs: u32) -> Result<(), EngineError> {
        let mut state = self.state.lock().unwrap();
        state.get_mut(job_id)?.record.checkpoint_secs = secs;
        Ok(())
    }

    fn load(&self, job_id: i64) -> Result<JobRecord, EngineError> {
        let state = self.state.lock().unwrap();
        state
            .rows
            .get(&job_id)
            .map(|row| row.record.clone())
            .ok_or_else(|| EngineError::Store(format!("jobs 里没有 {job_id}")))
    }

    fn fail(&self, job_id: i64, message: &str) -> Result<u32, EngineError> {
        let mut state = self.state.lock().unwrap();
        let (from, attempts) = {
            let row = state.get_mut(job_id)?;
            let from = row.record.state;
            row.record.state = from.transition(JobState::Failed, None)?;
            row.record.attempts += 1;
            row.last_error = Some(message.to_string());
            (from, row.record.attempts)
        };
        state.transitions.push((job_id, from, JobState::Failed));
        state.note_running();
        Ok(attempts)
    }

    fn running(&self, profile_id: i64) -> Result<Vec<JobRecord>, EngineError> {
        let state = self.state.lock().unwrap();
        Ok(state
            .rows
            .values()
            .filter(|row| row.profile_id == profile_id && row.record.state == JobState::Running)
            .map(|row| row.record.clone())
            .collect())
    }

    fn reset_orphans(&self, job_ids: &[i64]) -> Result<usize, EngineError> {
        let mut state = self.state.lock().unwrap();
        let mut reset = 0;
        for job_id in job_ids {
            let Some(row) = state.rows.get_mut(job_id) else {
                continue;
            };
            // 与真库的 `UPDATE ... WHERE state='running'` 同口径：非 running 的行不动。
            if row.record.state != JobState::Running {
                continue;
            }
            row.record.state = JobState::Queued;
            row.record.paused_reason = None;
            state.resets.push(*job_id);
            reset += 1;
        }
        Ok(reset)
    }
}

pub struct RecordingSink {
    events: Mutex<Vec<Event>>,
}

impl RecordingSink {
    pub fn new() -> Self {
        Self {
            events: Mutex::new(Vec::new()),
        }
    }

    pub fn events(&self) -> Vec<Event> {
        self.events.lock().unwrap().clone()
    }
}

impl Default for RecordingSink {
    fn default() -> Self {
        Self::new()
    }
}

impl EventSink for RecordingSink {
    fn publish(&self, event: Event) {
        self.events.lock().unwrap().push(event);
    }
}

/// 造一行任务点。默认是视频，要 quiz 的测试自己改 `kind`。
pub fn job(id: i64) -> JobRecord {
    JobRecord {
        id,
        course_id: "course-1".to_string(),
        course_name: "高等数学".to_string(),
        knowledge_id: format!("knowledge-{id}"),
        jobid: format!("jobid-{id}"),
        kind: JobKind::Video,
        state: JobState::Queued,
        paused_reason: None,
        checkpoint_secs: 0,
        attempts: 0,
    }
}

/// 造一行 quiz 任务点。
pub fn quiz_job(id: i64) -> JobRecord {
    JobRecord {
        kind: JobKind::Quiz,
        ..job(id)
    }
}

/// 造一行处于指定状态的任务点。
pub fn job_in(id: i64, state: JobState) -> JobRecord {
    JobRecord { state, ..job(id) }
}

/// 循环取一个固定的采样序列，模拟每次重掷。
pub fn cycler(values: &[f64]) -> impl FnMut() -> f64 {
    let values = values.to_vec();
    let mut index = 0;
    move || {
        let value = values[index % values.len()];
        index += 1;
        value
    }
}

/// 记下每一跳属于哪个 job，用来断言认领顺序与跳数。
#[derive(Default)]
pub struct HopLog {
    pub jobs: Vec<i64>,
    pub counts: HashMap<i64, u32>,
}

impl HopLog {
    pub fn record(&mut self, job_id: i64) -> u32 {
        self.jobs.push(job_id);
        let count = self.counts.entry(job_id).or_default();
        *count += 1;
        *count
    }
}
