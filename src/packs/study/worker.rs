//! `study` worker：`run_study` 按 checkpoint 续跑任务点。
//!
//! 视频/音频只认服务端 `isPassed`；文档/阅读只认完成上报响应明确确认，失败/
//! 超时/9010/challenge 按现有错误与暂停路径处理，不冒充完成；未知/链接/直播等
//! 非可执行任务点只标记阻断，不中止同课程其余任务点。
//! quiz 物化题目集后进入 `waiting(answer)`（同步 `study.start --input` 由调用方追加提交）。
//!
//! 所有出网都经 `Platform`（Gate Permit 在 `GateTransport` 里取）；单跳间隔可注入
//! [`Sleeper`]，生产默认 30–90 s 抖动。

use std::future::Future;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::json;
use xxt_core::contract::v2::events::QuestionUnsupportedData;
use xxt_core::contract::v2::{
    question_set_digest, unsupported_summary, AnswerSet, AssetRole, JobStatus, PauseKind,
};

use crate::chaoxing::platform::proto_error_to_kernel;
use crate::chaoxing::study::{DocumentJobRequest, ReadingJobRequest};
use crate::chaoxing::{knowledge_cards_url, MediaFetchError, MediaReportRequest, Platform};
use crate::kernel::cas::{Cas, MAX_BLOB_BYTES};
use crate::kernel::command::BoxFuture;
use crate::kernel::config::{
    NotifyConfig, VideoConfig, VideoMode, DEFAULT_VIDEO_HOP_MAX_SECS, DEFAULT_VIDEO_HOP_MIN_SECS,
    DEFAULT_VIDEO_JITTER_MS, DEFAULT_VIDEO_SPEED_MAX, DEFAULT_VIDEO_SPEED_MIN,
};
use crate::kernel::dispatcher::Context;
use crate::kernel::error::{ErrorCode, KernelError};
use crate::kernel::events::EventPayload;
use crate::kernel::runs::{
    has_valid_lease, sha256_hex, wake_due, RunError, Runs, WORKER_HEARTBEAT_SECS, WORKER_LEASE_SECS,
};
use crate::kernel::store::{CaptchaState, Run, RunKind, RunState, Store, WaitingReason};
use crate::kernel::Clock;
use crate::packs::shared::question::build_question_set;
use crate::proto::endpoints::{self, MediaLogPrefix};
use crate::proto::media::parse_report;
use crate::proto::model::{CardAttachment, Course, JobOutcome};
use crate::proto::parse::cards::parse_job_response;
use crate::proto::transport::{is_antispider_response, is_login_location, is_login_page, Response};

use super::captcha::{auto_solve_bound, solver_can_auto_solve, AutoSolveOutcome};
use super::quiz::{quiz_submit_unknown, submit_study_answer};
use super::state::{
    QuizAssetSource, QuizState, StudyPhase, StudyState, TaskBlockReason, TaskKind, TaskPoint,
    TaskStatus, DEFAULT_ISDRAG, DEFAULT_MEDIA_PREFIX, MAX_MEDIA_REPORTS, MAX_TASK_RECOVERIES,
};
use crate::packs::shared::tx;

/// 风控/限流没有给出 `until` 时的回退等待秒数。
const RISK_WAIT_FALLBACK_SECS: i64 = 60;

/// instant 探针发送前随机延迟区间（毫秒，含端点）。
const INSTANT_DELAY_MIN_MS: u32 = 500;
const INSTANT_DELAY_MAX_MS: u32 = 2000;
/// instant 全时长探针的 `isdrag`。
const INSTANT_ISDRAG: u8 = 4;
/// 题目直链素材单次下载超时：超时按传输失败关闭，不留下半截 checkpoint。
const DIRECT_ASSET_TIMEOUT: Duration = Duration::from_secs(60);

/// 临时暂存文件清理守卫：无论下载、校验或 CAS 导入成败都删除暂存件。
struct StagingCleanup(PathBuf);

impl Drop for StagingCleanup {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

/// 可注入随机源：输出 [0,1) 均匀采样；测试用确定性序列避免全同间隔。
pub trait RandomSource: Send + Sync {
    fn unit(&self) -> f64;
}

/// 生产默认：线程随机源。
pub struct ThreadRandom;

impl RandomSource for ThreadRandom {
    fn unit(&self) -> f64 {
        rand::random::<f64>()
    }
}

fn unit_sample(options: &StudyOptions) -> f64 {
    let value = options.random.unit();
    if value.is_finite() {
        value.clamp(0.0, 0.999_999_999_999_999_9)
    } else {
        0.0
    }
}

fn random_u32_inclusive(options: &StudyOptions, min: u32, max: u32) -> u32 {
    if min >= max {
        return min;
    }
    let span = u64::from(max - min) + 1;
    let offset = (unit_sample(options) * span as f64).floor() as u64;
    min + u32::try_from(offset.min(span - 1)).unwrap_or(0)
}

fn random_f64_inclusive(options: &StudyOptions, min: f64, max: f64) -> f64 {
    if min >= max {
        return min;
    }
    min + unit_sample(options) * (max - min)
}

/// 租约续租间隔：与 `__worker` 后台周期一致，必须明显小于 15 s 租约。
const LEASE_HEARTBEAT_INTERVAL: Duration = Duration::from_secs(WORKER_HEARTBEAT_SECS as u64);

/// 跳间隔等待缝：生产用 tokio sleep，测试注入记录型实现。
pub trait Sleeper: Send + Sync {
    fn sleep<'a>(&'a self, secs: u32) -> BoxFuture<'a, ()>;

    /// 亚秒/毫秒级等待（instant 延迟与请求抖动）。默认立即返回。
    fn sleep_ms<'a>(&'a self, ms: u32) -> BoxFuture<'a, ()> {
        let _ = ms;
        Box::pin(async {})
    }
}

/// 生产默认：真实等待 `secs` 秒。
pub struct TokioSleeper;

impl Sleeper for TokioSleeper {
    fn sleep<'a>(&'a self, secs: u32) -> BoxFuture<'a, ()> {
        Box::pin(async move {
            tokio::time::sleep(Duration::from_secs(u64::from(secs))).await;
        })
    }

    fn sleep_ms<'a>(&'a self, ms: u32) -> BoxFuture<'a, ()> {
        Box::pin(async move {
            tokio::time::sleep(Duration::from_millis(u64::from(ms))).await;
        })
    }
}

/// 测试用：立即返回，并记录每次请求的等待秒数与毫秒等待。
#[derive(Default)]
pub struct RecordingSleeper {
    waits: std::sync::Mutex<Vec<u32>>,
    ms_waits: std::sync::Mutex<Vec<u32>>,
}

impl RecordingSleeper {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn waits(&self) -> Vec<u32> {
        self.waits
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    pub fn ms_waits(&self) -> Vec<u32> {
        self.ms_waits
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }
}

impl Sleeper for RecordingSleeper {
    fn sleep<'a>(&'a self, secs: u32) -> BoxFuture<'a, ()> {
        self.waits
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .push(secs);
        Box::pin(async move {})
    }

    fn sleep_ms<'a>(&'a self, ms: u32) -> BoxFuture<'a, ()> {
        self.ms_waits
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .push(ms);
        Box::pin(async move {})
    }
}

/// worker 的可注入参数（测试可直接构造；生产用 [`StudyOptions::from_config`]）。
#[derive(Clone)]
pub struct StudyOptions {
    pub sleeper: Arc<dyn Sleeper>,
    pub isdrag: u8,
    pub prefix: MediaLogPrefix,
    /// 音频链的 `dtype`。参考 `chaoxing/api/base.py:699,856` 与 `main.py:284`
    /// 使用 `Audio`；视频保持 `Video`。
    pub audio_dtype: String,
    pub max_reports: u32,
    /// 固定跳间隔秒数（测试用）；`None` 时按配置 hop 区间随机抖动。
    pub hop_secs: Option<u32>,
    /// 同步 `study.start --input` 携带的答案；只用于本次调用遇到的第一个 quiz。
    pub answers: Option<AnswerSet>,
    pub mode: VideoMode,
    pub speed_min: f64,
    pub speed_max: f64,
    pub hop_min_secs: u32,
    pub hop_max_secs: u32,
    pub jitter_ms: u32,
    pub auto_solve: bool,
    pub instant_probe: bool,
    pub random: Arc<dyn RandomSource>,
}

impl Default for StudyOptions {
    fn default() -> Self {
        Self {
            sleeper: Arc::new(TokioSleeper),
            isdrag: DEFAULT_ISDRAG,
            prefix: DEFAULT_MEDIA_PREFIX,
            audio_dtype: "Audio".to_string(),
            max_reports: MAX_MEDIA_REPORTS,
            hop_secs: None,
            answers: None,
            // 与 [study.video] 默认一致：保守 fast，不默认发送 isdrag=4 探针。
            mode: VideoMode::Fast,
            speed_min: DEFAULT_VIDEO_SPEED_MIN,
            speed_max: DEFAULT_VIDEO_SPEED_MAX,
            hop_min_secs: DEFAULT_VIDEO_HOP_MIN_SECS,
            hop_max_secs: DEFAULT_VIDEO_HOP_MAX_SECS,
            jitter_ms: DEFAULT_VIDEO_JITTER_MS,
            auto_solve: true,
            instant_probe: false,
            random: Arc::new(ThreadRandom),
        }
    }
}

impl StudyOptions {
    /// 生产选项：从 `[study.video]` 取值；其余字段（sleeper、prefix 等）保持默认。
    pub fn from_config(video: &VideoConfig) -> Self {
        Self {
            mode: video.mode,
            speed_min: video.speed_min,
            speed_max: video.speed_max,
            hop_min_secs: video.hop_min_secs,
            hop_max_secs: video.hop_max_secs,
            jitter_ms: video.jitter_ms,
            auto_solve: video.auto_solve,
            instant_probe: video.instant_probe,
            ..Self::default()
        }
    }
}

/// `run_study`：以默认选项推进一个 study run；供 `__worker`、serve supervisor 与测试调用。
/// worker 推进循环内重复使用的身份与依赖；拆分参数用。
#[derive(Clone, Copy)]
pub(super) struct RunHandle<'a> {
    pub(super) platform: &'a Platform,
    pub(super) profile_id: i64,
    pub(super) run_id: &'a str,
    pub(super) owner: &'a str,
    pub(super) lease: &'a LeaseHeartbeat,
}

pub async fn run_study(
    ctx: &mut Context,
    profile_id: i64,
    run_id: &str,
    owner: &str,
) -> Result<JobStatus, KernelError> {
    let options = StudyOptions::from_config(&ctx.config.study.video);
    run_study_with(ctx, profile_id, run_id, owner, &options).await
}

/// 带注入选项的 worker。
pub async fn run_study_with(
    ctx: &mut Context,
    profile_id: i64,
    run_id: &str,
    owner: &str,
    options: &StudyOptions,
) -> Result<JobStatus, KernelError> {
    let services = crate::services::require_services(ctx)?;
    let platform = Arc::clone(&services.platform);
    let mut pending_answers = options.answers.clone();

    // 入口：已停 waiting(answer) 的 run 若带答案，先走提交；否则原样返回状态。
    let entry = load_run(ctx, profile_id, run_id)?;
    if entry.kind != RunKind::Study {
        return Err(KernelError::invalid_args(format!(
            "run {run_id} 不是 study 类型"
        )));
    }
    if entry.state == RunState::Waiting && entry.waiting_reason == Some(WaitingReason::Answer) {
        let mut reconciled_running = false;
        if let Some(status) =
            crate::packs::study::quiz::reconcile_waiting_unknown_quiz(ctx, profile_id, run_id)
                .await?
        {
            if status.state != xxt_core::contract::v2::RunState::Running {
                let now = ctx.now();
                let _ =
                    Runs::new(&mut ctx.store, &ctx.config.notify).release_lease(run_id, owner, now);
                return Ok(status);
            }
            reconciled_running = true;
            pending_answers = None;
        }
        if let Some(answers) = pending_answers.take() {
            let status = submit_study_answer(ctx, profile_id, run_id, &answers, None).await?;
            if status.state != xxt_core::contract::v2::RunState::Running {
                return Ok(status);
            }
        } else if !reconciled_running {
            return job_status(ctx, profile_id, run_id);
        }
    }

    let run = loop {
        let now = ctx.now();
        let run = {
            let runs = Runs::new(&mut ctx.store, &ctx.config.notify);
            runs.get_for_profile(profile_id, run_id)
                .map_err(map_run_error)?
        };
        match run.state {
            RunState::Done | RunState::Failed | RunState::Dead | RunState::Cancelled => {
                let runs = Runs::new(&mut ctx.store, &ctx.config.notify);
                return runs.job_status(profile_id, run_id).map_err(map_run_error);
            }
            RunState::Waiting => {
                // 状态与绑定 challenge 必须按先后顺序读取：waiting(captcha) 与 challenge 在同一事务
                // 提交，先读到 waiting 再查 challenge 才不会漏判刚建好的开放 challenge。
                if run.waiting_reason == Some(WaitingReason::Captcha)
                    && bound_challenge_pending(ctx, profile_id, run_id, now)?
                {
                    let runs = Runs::new(&mut ctx.store, &ctx.config.notify);
                    return runs.job_status(profile_id, run_id).map_err(map_run_error);
                }
                if run.waiting_reason == Some(WaitingReason::Captcha) {
                    if let Some(status) = crate::packs::study::quiz::reconcile_waiting_unknown_quiz(
                        ctx, profile_id, run_id,
                    )
                    .await?
                    {
                        // 对账确认通过且还有后续任务点：run 已置回 running 并清租约，
                        // 重新进入上面的状态分派，由当前 worker 继续认领并推进，不停在 running。
                        if status.state == xxt_core::contract::v2::RunState::Running {
                            continue;
                        }
                        return Ok(status);
                    }
                }
                let resumable = match run.waiting_reason {
                    Some(WaitingReason::Rate | WaitingReason::Window | WaitingReason::Captcha) => {
                        wake_due(&run, now)
                    }
                    Some(WaitingReason::Manual | WaitingReason::Auth) => false,
                    Some(WaitingReason::Answer) => false,
                    None => false,
                };
                if !resumable {
                    let runs = Runs::new(&mut ctx.store, &ctx.config.notify);
                    return runs.job_status(profile_id, run_id).map_err(map_run_error);
                }
                let mut runs = Runs::new(&mut ctx.store, &ctx.config.notify);
                match runs.resume_waiting(run_id, owner, WORKER_LEASE_SECS, now) {
                    Ok(run) => break run,
                    Err(RunError::NotDue { .. }) | Err(RunError::LeaseHeld { .. }) => {
                        return runs.job_status(profile_id, run_id).map_err(map_run_error);
                    }
                    Err(err) => return Err(map_run_error(err)),
                }
            }
            RunState::Running => {
                // `run resume` / `__worker` 可能已用同一个 owner 预先持有租约：沿用有效租约，否则原子认领。
                if has_valid_lease(&run, owner, now) {
                    break run;
                }
                let mut runs = Runs::new(&mut ctx.store, &ctx.config.notify);
                match runs.acquire_worker_lease(run_id, owner, now) {
                    Ok(run) if run.state == RunState::Running => break run,
                    Ok(_) => {
                        // 认领窗口内另一 worker 已把 run 置为 waiting 并清租约；归还本次租约后重新观察，
                        // 绝不把 waiting 的旧 checkpoint 当 running 继续推进。
                        runs.release_lease(run_id, owner, now)
                            .map_err(map_run_error)?;
                        continue;
                    }
                    Err(err) => return Err(map_run_error(err)),
                }
            }
        }
    };
    let mut state = StudyState::from_run(&run)?;
    state.migrate_legacy_quiz(&Cas::new(ctx.temp.clone()), profile_id)?;
    let lease = LeaseHeartbeat::new(ctx, run_id, owner)?;
    let run = RunHandle {
        platform: platform.as_ref(),
        profile_id,
        run_id,
        owner,
        lease: &lease,
    };
    if state.quiz.is_some() && quiz_submit_unknown(ctx, profile_id, &state)? {
        return crate::packs::study::quiz::reconcile_running_unknown_quiz(ctx, &run, &mut state)
            .await;
    }
    let mut skipped_since_persist = false;

    loop {
        if state.phase == StudyPhase::Discover {
            match discover(ctx, &platform, profile_id, &lease, &mut state).await {
                Ok(()) => {
                    state.phase = StudyPhase::Run;
                    persist_state(ctx, run_id, owner, &state)?;
                }
                Err(err) => {
                    return settle_error(ctx, &run, &state, err).await;
                }
            }
        }
        let Some(point) = state.current_task().cloned() else {
            if state.all_passed() {
                return complete_run(ctx, profile_id, run_id, owner, &state);
            }
            if state.all_unfinished_blocked() {
                return block_run(ctx, profile_id, run_id, owner, &mut state);
            }
            let err = KernelError::new(ErrorCode::Conflict, "study run 没有可推进的任务点");
            return fail_run(ctx, profile_id, run_id, owner, &state, err);
        };
        match point.status {
            TaskStatus::Passed => {
                state.current += 1;
                skipped_since_persist = true;
                continue;
            }
            TaskStatus::Failed => {
                let err = KernelError::new(
                    ErrorCode::Conflict,
                    format!("任务点 {} 已标记失败，不冒充完成", point.key),
                );
                return fail_run(ctx, profile_id, run_id, owner, &state, err);
            }
            TaskStatus::Pending => {}
        }
        if skipped_since_persist {
            // 连续已通过点合并到这里只落一次 checkpoint；后面若崩溃，重扫已通过点是幂等的。
            persist_state(ctx, run_id, owner, &state)?;
            skipped_since_persist = false;
        }
        match point.kind {
            TaskKind::Video | TaskKind::Audio => {
                match advance_media(ctx, &run, &mut state, options).await {
                    Ok(MediaStep::Passed) => continue,
                    Ok(MediaStep::Paused(status)) => return Ok(status),
                    Ok(MediaStep::Retry) => {
                        let run = load_run(ctx, profile_id, run_id)?;
                        state = StudyState::from_run(&run)?;
                        state.migrate_legacy_quiz(&Cas::new(ctx.temp.clone()), profile_id)?;
                        continue;
                    }
                    Err(err) => {
                        return settle_error(ctx, &run, &state, err).await;
                    }
                }
            }
            TaskKind::Quiz => {
                match advance_quiz(ctx, &run, &mut state).await {
                    Ok(QuizStep::Wait(status)) => {
                        if status.waiting_reason == Some(PauseKind::Answer) {
                            if let Some(answers) = pending_answers.take() {
                                let submitted =
                                    submit_study_answer(ctx, profile_id, run_id, &answers, None)
                                        .await?;
                                if submitted.state != xxt_core::contract::v2::RunState::Running {
                                    return Ok(submitted);
                                }
                                // 平台已确认通过且还有后续任务点：重新认领租约继续推进。
                                let now = ctx.now();
                                let mut runs = Runs::new(&mut ctx.store, &ctx.config.notify);
                                let run = runs
                                    .acquire_worker_lease(run_id, owner, now)
                                    .map_err(map_run_error)?;
                                state = StudyState::from_run(&run)?;
                                state
                                    .migrate_legacy_quiz(&Cas::new(ctx.temp.clone()), profile_id)?;
                                continue;
                            }
                        }
                        return Ok(status);
                    }
                    Err(err) => {
                        return settle_error(ctx, &run, &state, err).await;
                    }
                }
            }
            TaskKind::Document | TaskKind::Reading => {
                match advance_task_job(ctx, &run, &mut state, options).await {
                    Ok(JobStep::Passed) => continue,
                    Ok(JobStep::Paused(status)) => return Ok(status),
                    Ok(JobStep::Retry) => {
                        let run = load_run(ctx, profile_id, run_id)?;
                        state = StudyState::from_run(&run)?;
                        state.migrate_legacy_quiz(&Cas::new(ctx.temp.clone()), profile_id)?;
                        continue;
                    }
                    Err(err) => {
                        return settle_error(ctx, &run, &state, err).await;
                    }
                }
            }
            TaskKind::Hyperlink | TaskKind::Live | TaskKind::Unknown => {
                // 无已验证完成路径：只标记不可自动完成，不冒充通过，继续后续任务点。
                let slot = &mut state.task_points[state.current];
                if slot.blocked_reason.is_none() {
                    slot.blocked_reason = Some(TaskBlockReason::TaskKindUnsupported);
                }
                state.current += 1;
                persist_state(ctx, run_id, owner, &state)?;
                continue;
            }
        }
    }
}

enum MediaStep {
    Passed,
    Paused(JobStatus),
    /// 自动过验证成功消费 challenge；重新观察媒体状态后再决定是否重报。
    Retry,
}

enum QuizStep {
    Wait(JobStatus),
}

enum JobStep {
    Passed,
    Paused(JobStatus),
    /// 自动过验证成功消费 challenge；重新只读任务卡后再决定是否发送完成请求。
    Retry,
}

mod advance_quiz;
mod direct;
mod discovery;
mod job;
mod lease;
mod media;

use advance_quiz::*;
use direct::*;
use discovery::*;
use job::*;
use lease::*;
use media::*;

pub(crate) use advance_quiz::quiz_dowork_url;
pub(super) use discovery::{card_matches, cards_for_task_point};
pub(crate) use lease::{
    await_with_lease, is_lease_lost, is_lease_storage_unavailable, LeaseHeartbeat,
};
pub(super) fn bound_challenge_pending(
    ctx: &Context,
    profile_id: i64,
    run_id: &str,
    now: i64,
) -> Result<bool, KernelError> {
    let Some(challenge) = ctx
        .store
        .latest_captcha_for_run(profile_id, run_id)
        .map_err(KernelError::from)?
    else {
        return Ok(false);
    };
    Ok(challenge.state != CaptchaState::Consumed
        && challenge.state != CaptchaState::Expired
        && challenge.expires_at > now)
}

fn risk_not_before(err: &KernelError, now: i64) -> i64 {
    let until_ms = err
        .details()
        .and_then(|details| details.get("until"))
        .and_then(serde_json::Value::as_i64)
        .filter(|until| *until > 0);
    let target = match until_ms {
        Some(ms) => (ms + 999).div_euclid(1_000),
        None => now.saturating_add(RISK_WAIT_FALLBACK_SECS),
    };
    target.max(now.saturating_add(1))
}

fn load_run(ctx: &mut Context, profile_id: i64, run_id: &str) -> Result<Run, KernelError> {
    Runs::new(&mut ctx.store, &ctx.config.notify)
        .get_for_profile(profile_id, run_id)
        .map_err(map_run_error)
}

pub(crate) fn job_status(
    ctx: &mut Context,
    profile_id: i64,
    run_id: &str,
) -> Result<JobStatus, KernelError> {
    Runs::new(&mut ctx.store, &ctx.config.notify)
        .job_status(profile_id, run_id)
        .map_err(map_run_error)
}

pub(crate) fn map_run_error(err: RunError) -> KernelError {
    match err {
        RunError::LeaseLost { .. } => tag_lease_lost(err),
        RunError::LeaseHeld {
            run_id,
            lease_until,
        } => KernelError::new(ErrorCode::RunBusy, format!("run {run_id} 正在执行")).with_details(
            json!({
                "run_id": run_id,
                "lease_until": lease_until,
            }),
        ),
        other => other.into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::kernel::store::StoreError;
    fn sqlite_busy() -> RunError {
        RunError::Store(StoreError::Sqlite(rusqlite::Error::SqliteFailure(
            rusqlite::ffi::Error::new(5),
            Some("database is locked".to_string()),
        )))
    }
    #[test]
    fn heartbeat_retry_recovers_from_transient_sqlite_busy() {
        let mut attempts = 0u32;
        let result = run_heartbeat_with_retry("run-1", || {
            attempts += 1;
            if attempts < 3 {
                Err(sqlite_busy())
            } else {
                Ok(())
            }
        });
        assert!(result.is_ok());
        assert_eq!(attempts, 3);
    }
    #[test]
    fn heartbeat_retry_exhaustion_is_tagged_storage_unavailable() {
        let mut attempts = 0u32;
        let err = run_heartbeat_with_retry("run-2", || {
            attempts += 1;
            Err(sqlite_busy())
        })
        .unwrap_err();
        assert_eq!(attempts, HEARTBEAT_MAX_RETRIES + 1);
        assert_eq!(err.code(), ErrorCode::Internal);
        assert_eq!(
            err.details()
                .and_then(|details| details.get("lease_heartbeat")),
            Some(&json!("storage_exhausted"))
        );
    }
    #[test]
    fn heartbeat_retry_aborts_immediately_on_lease_lost() {
        let mut attempts = 0u32;
        let err = run_heartbeat_with_retry("run-3", || {
            attempts += 1;
            Err(RunError::LeaseLost {
                run_id: "run-3".to_string(),
            })
        })
        .unwrap_err();
        assert_eq!(attempts, 1, "租约丢失不重试");
        assert_eq!(err.code(), ErrorCode::Conflict);
        assert_eq!(
            err.details()
                .and_then(|details| details.get("lease_heartbeat")),
            Some(&json!("lost"))
        );
    }
}
