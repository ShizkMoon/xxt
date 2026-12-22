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
use crate::packs::library::build_question_set;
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
use super::tx;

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
    let services = ctx.require_services()?;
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
    if state.quiz.is_some() && quiz_submit_unknown(ctx, profile_id, &state)? {
        return crate::packs::study::quiz::reconcile_running_unknown_quiz(
            ctx, &platform, profile_id, run_id, owner, &lease, &mut state,
        )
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
                    return settle_error(
                        ctx, &platform, profile_id, run_id, owner, &lease, &state, err,
                    )
                    .await;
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
                match advance_media(
                    ctx, &platform, profile_id, run_id, owner, &lease, &mut state, options,
                )
                .await
                {
                    Ok(MediaStep::Passed) => continue,
                    Ok(MediaStep::Paused(status)) => return Ok(status),
                    Ok(MediaStep::Retry) => {
                        let run = load_run(ctx, profile_id, run_id)?;
                        state = StudyState::from_run(&run)?;
                        state.migrate_legacy_quiz(&Cas::new(ctx.temp.clone()), profile_id)?;
                        continue;
                    }
                    Err(err) => {
                        return settle_error(
                            ctx, &platform, profile_id, run_id, owner, &lease, &state, err,
                        )
                        .await;
                    }
                }
            }
            TaskKind::Quiz => {
                match advance_quiz(
                    ctx, &platform, profile_id, run_id, owner, &lease, &mut state,
                )
                .await
                {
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
                        return settle_error(
                            ctx, &platform, profile_id, run_id, owner, &lease, &state, err,
                        )
                        .await;
                    }
                }
            }
            TaskKind::Document | TaskKind::Reading => {
                match advance_task_job(
                    ctx, &platform, profile_id, run_id, owner, &lease, &mut state, options,
                )
                .await
                {
                    Ok(JobStep::Passed) => continue,
                    Ok(JobStep::Paused(status)) => return Ok(status),
                    Ok(JobStep::Retry) => {
                        let run = load_run(ctx, profile_id, run_id)?;
                        state = StudyState::from_run(&run)?;
                        state.migrate_legacy_quiz(&Cas::new(ctx.temp.clone()), profile_id)?;
                        continue;
                    }
                    Err(err) => {
                        return settle_error(
                            ctx, &platform, profile_id, run_id, owner, &lease, &state, err,
                        )
                        .await;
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

#[allow(clippy::too_many_arguments)]
async fn discover(
    ctx: &mut Context,
    platform: &Platform,
    profile_id: i64,
    lease: &LeaseHeartbeat,
    state: &mut StudyState,
) -> Result<(), KernelError> {
    let course = state.course_model();
    lease.heartbeat()?;
    let entries = await_with_lease(
        lease,
        platform.chapter_entries(&mut ctx.store, profile_id, &course),
    )
    .await??;
    lease.heartbeat()?;
    if entries.is_empty() {
        return Err(KernelError::new(
            ErrorCode::ParseDrift,
            "课程目录里没读到章节 knowledgeid",
        ));
    }
    let mut points: Vec<TaskPoint> = Vec::new();
    for entry in &entries {
        // 真实章节页完成标记与 knowledgeid 的对应关系未在真账号完整验证；
        // 仅跳过无任何未完成标记的明确 Completed 章节，其余一律全量扫任务卡。
        if entry.completion == crate::proto::model::ChapterCompletion::Completed {
            continue;
        }
        let cards = platform
            .knowledge_cards_with_pages(
                &mut ctx.store,
                profile_id,
                &course,
                &entry.knowledge_id,
                lease.callback(),
            )
            .await?;
        for (index, (card, page)) in cards.iter().enumerate() {
            if let Some(point) =
                TaskPoint::from_card_at_page(&entry.knowledge_id, index, card, Some(*page))
            {
                points.push(point);
            }
        }
    }
    if points.is_empty() {
        return Err(KernelError::new(
            ErrorCode::Conflict,
            "任务卡里没有任何任务点",
        ));
    }
    state.task_points = points;
    state.current = 0;
    Ok(())
}

/// 任务卡是否对应当前任务点：双方都有 jobid 时只认 jobid 相等；双方都无 jobid 时才退回
/// objectId 相等；只有一方有 jobid 视为不可判定，不匹配（避免同素材不同作业误取 jtoken/判通过）。
pub(super) fn card_matches(card: &CardAttachment, point: &TaskPoint) -> bool {
    match (point.jobid.as_deref(), card.jobid.as_deref()) {
        (Some(point_job), Some(card_job)) => point_job == card_job,
        (None, None) => match (point.object_id.as_deref(), card.object_id.as_deref()) {
            (Some(point_object), Some(card_object)) => point_object == card_object,
            _ => false,
        },
        _ => false,
    }
}

/// 定位任务点的卡片：有来源页号时先只请求目标页；目标页空/占位/未命中才退化整章扫描兜底。
/// 认证/验证码/限流/传输/解析错误直接传播，绝不当成未命中而继续回退。
pub(super) async fn cards_for_task_point(
    ctx: &mut Context,
    platform: &Platform,
    profile_id: i64,
    course: &Course,
    point: &TaskPoint,
    lease: &LeaseHeartbeat,
) -> Result<Vec<CardAttachment>, KernelError> {
    if let Some(page) = point
        .card_page
        .filter(|page| *page <= endpoints::KNOWLEDGE_CARDS_MAX_NUM)
    {
        let cards = platform
            .knowledge_cards_page_with_heartbeat(
                &mut ctx.store,
                profile_id,
                course,
                &point.knowledge_id,
                page,
                lease.callback(),
            )
            .await?;
        if cards.iter().any(|card| card_matches(card, point)) {
            return Ok(cards);
        }
    }
    platform
        .knowledge_cards_with_heartbeat(
            &mut ctx.store,
            profile_id,
            course,
            &point.knowledge_id,
            lease.callback(),
        )
        .await
}

/// 媒体观测摘要：只用 dtoken/时长/状态/本地发送的 playTime，checkpoint 不存原始 dtoken。
/// `local_playing_secs` 是本地 checkpoint 记录的播放秒数（即上报时发送的值）；
/// `MediaStatus` 响应不包含 playTime 字段，这里不猜测协议增补解析。
fn media_observation_digest(
    dtoken: &str,
    duration_secs: u32,
    status: &str,
    local_playing_secs: u32,
) -> String {
    crate::kernel::runs::sha256_hex(
        format!("{dtoken}|{duration_secs}|{status}|{local_playing_secs}").as_bytes(),
    )
}

/// 上报响应的登录态失效判定：401、登录页正文或跳转登录域名。
fn is_media_auth_failure(response: &Response) -> bool {
    if response.status == 401 {
        return true;
    }
    if is_login_location(response.location.as_deref()) {
        return true;
    }
    (response.status == 200 || response.status == 403) && is_login_page(&response.body)
}

/// 明确的风控拒绝：既有 9010 形态，或 HTTP 403 且正文/跳转带验证码/antispider 标记。
/// 普通 403（无任何标记）不在此列。
fn is_captcha_rejection(response: &Response) -> bool {
    if is_antispider_response(response) {
        return true;
    }
    if response.status != 403 {
        return false;
    }
    if response
        .location
        .as_deref()
        .is_some_and(|location| location.to_ascii_lowercase().contains("antispider"))
    {
        return true;
    }
    let body = response.body.to_ascii_lowercase();
    body.contains("验证码") || body.contains("antispider")
}

/// 文档/阅读完成的只读观测摘要：只含可回查的卡片/任务点字段，不含 URL 或答案。
fn job_observation_digest(point: &TaskPoint) -> String {
    sha256_hex(
        format!(
            "job|{}|{}|{}|{}|{}|{}|{}",
            point.kind.as_str(),
            point.knowledge_id,
            point.jobid.as_deref().unwrap_or(""),
            point.object_id.as_deref().unwrap_or(""),
            point.jtoken.as_deref().unwrap_or(""),
            point.other_info.as_deref().unwrap_or(""),
            point.status == TaskStatus::Passed,
        )
        .as_bytes(),
    )
}

/// 把匹配卡片的可回查字段同步到任务点；空值不覆盖既有值。
fn sync_job_point_from_card(point: &mut TaskPoint, card: &CardAttachment) {
    let sync = |slot: &mut Option<String>, value: &Option<String>| {
        if let Some(value) = value.as_deref().map(str::trim).filter(|v| !v.is_empty()) {
            *slot = Some(value.to_owned());
        }
    };
    sync(&mut point.jobid, &card.jobid);
    sync(&mut point.object_id, &card.object_id);
    sync(&mut point.other_info, &card.other_info);
    sync(&mut point.jtoken, &card.jtoken);
}

fn direct_asset_url_error() -> KernelError {
    KernelError::new(
        ErrorCode::ValidationFailed,
        "直链素材地址不是可信 https 平台域，拒绝下载",
    )
}

/// 直链素材只允许 https 与平台可信域；不把原始 URL/query 写入错误或 checkpoint。
fn validate_direct_asset_url(raw: &str) -> Result<String, KernelError> {
    const TRUSTED_DOMAINS: [&str; 2] = ["chaoxing.com", "chaoxingcdn.com"];
    let trimmed = raw.trim();
    let candidate = if trimmed.starts_with("//") {
        format!("https:{trimmed}")
    } else {
        trimmed.to_owned()
    };
    let parsed = url::Url::parse(&candidate).map_err(|_| direct_asset_url_error())?;
    let trusted = parsed
        .host_str()
        .map(str::to_ascii_lowercase)
        .is_some_and(|host| {
            TRUSTED_DOMAINS
                .iter()
                .any(|domain| host == *domain || host.ends_with(&format!(".{domain}")))
        });
    if parsed.scheme() != "https"
        || !parsed.username().is_empty()
        || parsed.password().is_some()
        || parsed.port().is_some_and(|port| port != 443)
        || !trusted
        || parsed.cannot_be_a_base()
    {
        return Err(direct_asset_url_error());
    }
    Ok(candidate)
}

fn direct_asset_mime_matches(role: AssetRole, mime: &str) -> bool {
    match role {
        AssetRole::StemImage | AssetRole::OptionImage => {
            matches!(
                mime,
                "image/png" | "image/jpeg" | "image/gif" | "image/webp"
            )
        }
        AssetRole::Audio => mime.starts_with("audio/"),
        AssetRole::Attachment => {
            matches!(
                mime,
                "application/pdf" | "application/zip" | "application/octet-stream"
            )
        }
        _ => false,
    }
}

/// 准备 quiz 时把页面直链素材下载入 CAS：限时、限大小、按角色校验 MIME，checkpoint 只记摘要。
async fn fetch_direct_quiz_asset(
    ctx: &mut Context,
    platform: &Platform,
    profile_id: i64,
    lease: &LeaseHeartbeat,
    raw_url: &str,
    role: AssetRole,
) -> Result<(String, u64, String), KernelError> {
    let url = validate_direct_asset_url(raw_url)?;
    ctx.temp
        .staging_scope_dir(profile_id)
        .map_err(tx::temp_error)?;
    let name = format!("quiz-direct-{}.part", crate::kernel::random_hex(12));
    let path = ctx
        .temp
        .staging_path(profile_id, &name)
        .map_err(tx::temp_error)?;
    let _cleanup = StagingCleanup(path.clone());
    let fetched = await_with_lease(
        lease,
        tokio::time::timeout(
            DIRECT_ASSET_TIMEOUT,
            platform.fetch_asset_media(
                &mut ctx.store,
                profile_id,
                crate::proto::model::AssetSource::DirectUrl { url },
                &path,
            ),
        ),
    )
    .await?;
    let media = match fetched {
        Err(_) => {
            return Err(KernelError::new(
                ErrorCode::Transport,
                "直链素材下载超时，未物化",
            ));
        }
        Ok(Err(MediaFetchError::Item(message))) => {
            return Err(KernelError::new(
                ErrorCode::Transport,
                format!("直链素材下载失败：{message}"),
            ));
        }
        Ok(Err(MediaFetchError::Fatal(err))) => return Err(err),
        Ok(Ok(media)) => media,
    };
    let size = std::fs::metadata(&path)
        .map(|meta| meta.len())
        .map_err(|_| KernelError::internal("直链素材暂存文件不可读"))?;
    if size == 0 || size != media.bytes {
        return Err(KernelError::new(
            ErrorCode::Transport,
            "直链素材下载不完整，未物化",
        ));
    }
    if size > MAX_BLOB_BYTES {
        return Err(KernelError::new(
            ErrorCode::BlobTooLarge,
            format!("直链素材超过单文件上限（{MAX_BLOB_BYTES} 字节），未物化"),
        ));
    }
    lease.heartbeat()?;
    let file =
        std::fs::File::open(&path).map_err(|_| KernelError::internal("直链素材暂存文件不可读"))?;
    let stored = Cas::new(ctx.temp.clone()).put_reader(Some(profile_id), file, None)?;
    if !direct_asset_mime_matches(role, &stored.blob.mime) {
        return Err(KernelError::new(
            ErrorCode::ValidationFailed,
            format!(
                "直链素材类型 {} 不符合题目素材角色，拒绝物化",
                stored.blob.mime
            ),
        ));
    }
    lease.heartbeat()?;
    Ok((stored.blob.sha256, stored.blob.bytes, stored.blob.mime))
}

enum CaptchaRecovery {
    Solved,
    Waiting(JobStatus),
}

/// 9010/标记 403 的统一严格恢复：记观测摘要、取图建/复用 challenge（失败不进空 waiting），
/// 配置了自动 solver 时尝试作答；成功只返回可重试标记，由上层重新只读观测后再决定是否新请求。
#[allow(clippy::too_many_arguments)]
async fn recover_from_captcha(
    ctx: &mut Context,
    platform: &Platform,
    profile_id: i64,
    run_id: &str,
    owner: &str,
    lease: &LeaseHeartbeat,
    state: &mut StudyState,
    index: usize,
    observation: String,
    options: &StudyOptions,
) -> Result<CaptchaRecovery, KernelError> {
    let point = &mut state.task_points[index];
    if point.recoveries >= MAX_TASK_RECOVERIES {
        return Err(KernelError::new(
            ErrorCode::Conflict,
            format!(
                "任务点 {} 平台安全校验恢复次数已达上限（{}），停止重试",
                point.key, MAX_TASK_RECOVERIES
            ),
        ));
    }
    point.recoveries = point.recoveries.saturating_add(1);
    point.rejected_observation = Some(observation);
    let task_key = point.key.clone();
    let status = pause_captcha(
        ctx, platform, profile_id, run_id, owner, lease, state, &task_key,
    )
    .await?;
    if options.auto_solve
        && status.state == xxt_core::contract::v2::RunState::Waiting
        && status.waiting_reason == Some(PauseKind::Captcha)
        && solver_can_auto_solve(ctx)?
    {
        match auto_solve_bound(ctx, profile_id, run_id, owner, options).await? {
            AutoSolveOutcome::Solved => Ok(CaptchaRecovery::Solved),
            AutoSolveOutcome::Waiting(status) => Ok(CaptchaRecovery::Waiting(status)),
            AutoSolveOutcome::Exhausted => Err(KernelError::new(
                ErrorCode::Conflict,
                format!("任务点 {task_key} 自动验证码尝试次数耗尽，不冒充通过"),
            )),
        }
    } else {
        Ok(CaptchaRecovery::Waiting(status))
    }
}

#[allow(clippy::too_many_arguments)]
async fn advance_media(
    ctx: &mut Context,
    platform: &Platform,
    profile_id: i64,
    run_id: &str,
    owner: &str,
    lease: &LeaseHeartbeat,
    state: &mut StudyState,
    options: &StudyOptions,
) -> Result<MediaStep, KernelError> {
    let index = state.current;
    let point = state.task_points[index].clone();
    let object_id = point.object_id.clone().ok_or_else(|| {
        KernelError::new(
            ErrorCode::ValidationFailed,
            format!("任务点 {} 缺 objectId，无法上报媒体进度", point.key),
        )
    })?;
    let other_info = point.other_info.clone().ok_or_else(|| {
        KernelError::new(
            ErrorCode::ValidationFailed,
            format!("任务点 {} 缺 otherInfo，上报串构造不出来", point.key),
        )
    })?;
    let job_id = point.jobid.clone().unwrap_or_default();
    let course = state.course_model();
    let referer = knowledge_cards_url(&course, &point.knowledge_id);

    lease.heartbeat()?;
    let media = await_with_lease(
        lease,
        platform.media_status(&mut ctx.store, profile_id, &object_id, &referer),
    )
    .await??;
    if media.status != "success" {
        return Err(KernelError::new(
            ErrorCode::Conflict,
            format!(
                "媒体元数据状态不是 success（{}），任务点 {} 当前不可上报",
                media.status, point.key
            ),
        ));
    }
    let duration = if media.duration_secs > 0 {
        media.duration_secs
    } else {
        point.duration_secs
    };
    if duration == 0 {
        return Err(KernelError::new(
            ErrorCode::ValidationFailed,
            format!("任务点 {} 时长为 0，无法构造 enc", point.key),
        ));
    }
    let dtoken = media.dtoken.clone();
    let mut point = point;
    if let Some(rejected) = point.rejected_observation.as_deref() {
        // 摘要里的 playTime 取本地发送值 `playing`，不是 ananas/status 返回字段。
        let playing = point.playing_secs.min(duration);
        let observed = media_observation_digest(&dtoken, duration, &media.status, playing);
        if rejected == observed {
            if point.recoveries >= MAX_TASK_RECOVERIES {
                return Err(KernelError::new(
                    ErrorCode::Conflict,
                    format!(
                        "任务点 {} 平台安全校验后媒体状态未变化且恢复次数已达上限，不重发旧上报",
                        point.key
                    ),
                ));
            }
            point.recoveries = point.recoveries.saturating_add(1);
            state.task_points[index] = point;
            let not_before = ctx.now().saturating_add(RISK_WAIT_FALLBACK_SECS);
            let status = pause_run(ctx, run_id, owner, state, PauseKind::Rate, Some(not_before))?;
            return Ok(MediaStep::Paused(status));
        }
        point.rejected_observation = None;
    }
    loop {
        if point.reports >= options.max_reports {
            return Err(KernelError::new(
                ErrorCode::Conflict,
                format!(
                    "任务点 {} 上报 {} 次后 isPassed 仍为 false，停止且不冒充完成",
                    point.key, point.reports
                ),
            ));
        }
        lease.heartbeat()?;
        let is_video = point.kind == TaskKind::Video;
        let fast = is_video && options.mode != VideoMode::Standard;
        let instant = fast
            && options.mode == VideoMode::Instant
            && options.instant_probe
            && !point.instant_probed;
        let (playing, isdrag) = if instant {
            let delay_ms =
                random_u32_inclusive(options, INSTANT_DELAY_MIN_MS, INSTANT_DELAY_MAX_MS);
            await_with_lease(lease, options.sleeper.sleep_ms(delay_ms)).await?;
            lease.heartbeat()?;
            // 发送前先持久化 instant_probed：崩溃/恢复后不会第二次探针。
            point.instant_probed = true;
            state.task_points[index] = point.clone();
            persist_state(ctx, run_id, owner, state)?;
            (duration, INSTANT_ISDRAG)
        } else {
            if fast && options.jitter_ms > 0 {
                let jitter = random_u32_inclusive(options, 0, options.jitter_ms);
                if jitter > 0 {
                    await_with_lease(lease, options.sleeper.sleep_ms(jitter)).await?;
                    lease.heartbeat()?;
                }
            }
            (point.playing_secs.min(duration), options.isdrag)
        };
        let now = ctx.now();
        let dtype = if point.kind == TaskKind::Audio {
            options.audio_dtype.as_str()
        } else {
            "Video"
        };
        let request = MediaReportRequest {
            prefix: options.prefix,
            cpi: &course.cpi,
            dtoken: &dtoken,
            referer: &referer,
            clazz_id: &course.clazzid,
            course_id: &course.courseid,
            job_id: &job_id,
            object_id: &object_id,
            playing_secs: playing,
            duration_secs: duration,
            isdrag,
            other_info: &other_info,
            dtype,
            rt: point.rt.as_deref(),
            att_duration: point.att_duration.as_deref(),
            att_duration_enc: point.att_duration_enc.as_deref(),
            video_face_capture_enc: point.video_face_capture_enc.as_deref(),
            now_ms: u128::try_from(now.max(0)).unwrap_or(0) * 1000,
        };
        let response = await_with_lease(
            lease,
            platform.media_report(&mut ctx.store, profile_id, request),
        )
        .await??;
        if is_media_auth_failure(&response) {
            state.task_points[index] = point;
            let status = pause_run(ctx, run_id, owner, state, PauseKind::Auth, None)?;
            return Ok(MediaStep::Paused(status));
        }
        if is_captcha_rejection(&response) {
            // 9010 正文形态与带标记 403 走同一严格恢复路径：记录观测摘要，
            // resume 观察到新状态才允许新报；取图/建 challenge 失败拒绝空 waiting(captcha)。
            // 摘要用本地基线 playTime（instant 探针失败时也不把探针值写进摘要），
            // 恢复后同 dtoken/状态/基线不得重报旧 payload。
            let baseline = point.playing_secs.min(duration);
            let observation = media_observation_digest(&dtoken, duration, &media.status, baseline);
            state.task_points[index] = point.clone();
            return match recover_from_captcha(
                ctx,
                platform,
                profile_id,
                run_id,
                owner,
                lease,
                state,
                index,
                observation,
                options,
            )
            .await?
            {
                CaptchaRecovery::Solved => Ok(MediaStep::Retry),
                CaptchaRecovery::Waiting(status) => Ok(MediaStep::Paused(status)),
            };
        }
        if response.status != 200 {
            if response.status == 429 || response.status >= 500 {
                state.task_points[index] = point;
                let not_before = now.saturating_add(RISK_WAIT_FALLBACK_SECS);
                let status =
                    pause_run(ctx, run_id, owner, state, PauseKind::Rate, Some(not_before))?;
                return Ok(MediaStep::Paused(status));
            }
            return Err(KernelError::new(
                ErrorCode::Transport,
                format!("媒体上报返回 HTTP {}，未冒充成功", response.status),
            ));
        }
        let parsed = parse_report(&response.body, duration)
            .map_err(|err| proto_error_to_kernel(err, "解析媒体上报响应", None, None))?;
        let was_instant = instant;
        point.reports += 1;
        if parsed.is_passed {
            point.status = TaskStatus::Passed;
            point.playing_secs = playing
                .max(parsed.play_time.unwrap_or(playing))
                .min(duration.max(playing));
            state.task_points[index] = point;
            state.current += 1;
            persist_state(ctx, run_id, owner, state)?;
            return Ok(MediaStep::Passed);
        }
        let echoed = parsed.play_time.unwrap_or(playing);
        // instant 探针未通过时回退 fast：保留基线 playTime，不被探针的全时长污染。
        let next_play = if was_instant {
            point.playing_secs.min(duration)
        } else {
            playing.max(echoed)
        };
        point.playing_secs = next_play.min(duration);
        state.task_points[index] = point.clone();
        if point.reports >= options.max_reports || point.playing_secs >= duration {
            persist_state(ctx, run_id, owner, state)?;
            return Err(KernelError::new(
                ErrorCode::Conflict,
                format!(
                    "任务点 {} 达到时长边界或上报上限后 isPassed 仍为 false",
                    point.key
                ),
            ));
        }
        persist_state(ctx, run_id, owner, state)?;
        if fast && options.jitter_ms > 0 {
            let jitter = random_u32_inclusive(options, 0, options.jitter_ms);
            if jitter > 0 {
                await_with_lease(lease, options.sleeper.sleep_ms(jitter)).await?;
                lease.heartbeat()?;
            }
        }
        let wait_secs = options
            .hop_secs
            .unwrap_or_else(|| {
                random_u32_inclusive(options, options.hop_min_secs, options.hop_max_secs)
            })
            .max(1);
        let speed = if fast {
            random_f64_inclusive(options, options.speed_min, options.speed_max)
        } else {
            1.0
        };
        await_with_lease(lease, options.sleeper.sleep(wait_secs)).await?;
        lease.heartbeat()?;
        let gain = (f64::from(wait_secs) * speed).round();
        let gain = if gain.is_finite() && gain >= 1.0 {
            gain.min(f64::from(u32::MAX)) as u32
        } else {
            1
        };
        point.playing_secs = point.playing_secs.saturating_add(gain).min(duration);
        state.task_points[index] = point.clone();
    }
}

/// 文档/阅读任务点完成上报：只有平台响应明确确认才置 Passed；9010/标记 403
/// 走与媒体相同的严格恢复，resume 后先只读卡片观测，未变化不重发旧请求。
#[allow(clippy::too_many_arguments)]
async fn advance_task_job(
    ctx: &mut Context,
    platform: &Platform,
    profile_id: i64,
    run_id: &str,
    owner: &str,
    lease: &LeaseHeartbeat,
    state: &mut StudyState,
    options: &StudyOptions,
) -> Result<JobStep, KernelError> {
    let index = state.current;
    let mut point = state.task_points[index].clone();
    if point.rejected_observation.is_some() {
        let course = state.course_model();
        let cards = cards_for_task_point(ctx, platform, profile_id, &course, &point, lease).await?;
        if let Some(card) = cards.iter().find(|card| card_matches(card, &point)) {
            sync_job_point_from_card(&mut point, card);
            if card.is_passed == Some(true) {
                point.status = TaskStatus::Passed;
                point.rejected_observation = None;
                state.task_points[index] = point;
                state.current += 1;
                persist_state(ctx, run_id, owner, state)?;
                return Ok(JobStep::Passed);
            }
        }
        let observed = job_observation_digest(&point);
        if point.rejected_observation.as_deref() == Some(observed.as_str()) {
            if point.recoveries >= MAX_TASK_RECOVERIES {
                return Err(KernelError::new(
                    ErrorCode::Conflict,
                    format!(
                        "任务点 {} 平台安全校验后状态未变化且恢复次数已达上限，不重发旧完成上报",
                        point.key
                    ),
                ));
            }
            point.recoveries = point.recoveries.saturating_add(1);
            state.task_points[index] = point;
            let not_before = ctx.now().saturating_add(RISK_WAIT_FALLBACK_SECS);
            let status = pause_run(ctx, run_id, owner, state, PauseKind::Rate, Some(not_before))?;
            return Ok(JobStep::Paused(status));
        }
        point.rejected_observation = None;
        state.task_points[index] = point.clone();
    }
    let job_id = point.jobid.clone().ok_or_else(|| {
        KernelError::new(
            ErrorCode::ValidationFailed,
            format!("任务点 {} 缺 jobid，无法完成上报", point.key),
        )
    })?;
    let missing_key = point.key.clone();
    let missing_jtoken = || {
        KernelError::new(
            ErrorCode::ValidationFailed,
            format!("任务点 {missing_key} 缺 jtoken，无法完成上报"),
        )
    };
    let jtoken = match point.jtoken.clone().filter(|token| !token.is_empty()) {
        Some(token) => token,
        None => {
            let course = state.course_model();
            let cards =
                cards_for_task_point(ctx, platform, profile_id, &course, &point, lease).await?;
            let card = cards
                .iter()
                .find(|card| {
                    card_matches(card, &point)
                        && card
                            .jtoken
                            .as_deref()
                            .is_some_and(|token| !token.is_empty())
                })
                .ok_or_else(|| {
                    KernelError::new(
                        ErrorCode::ValidationFailed,
                        format!("任务点 {} 缺 jtoken，无法完成上报", point.key),
                    )
                })?;
            sync_job_point_from_card(&mut point, card);
            point
                .jtoken
                .clone()
                .filter(|token| !token.is_empty())
                .ok_or_else(missing_jtoken)?
        }
    };
    state.task_points[index] = point.clone();
    let course = state.course_model();
    let now = ctx.now();
    let now_ms = u128::try_from(now.max(0)).unwrap_or(0) * 1000;
    lease.heartbeat()?;
    let (response, endpoint_id) = match point.kind {
        TaskKind::Document => {
            let knowledge_id = document_node_id(&point);
            if knowledge_id.is_empty() {
                return Err(KernelError::new(
                    ErrorCode::ValidationFailed,
                    format!("任务点 {} 缺 knowledgeid，无法完成文档上报", point.key),
                ));
            }
            let response = await_with_lease(
                lease,
                platform.document_job(
                    &mut ctx.store,
                    profile_id,
                    DocumentJobRequest {
                        clazz_id: &course.clazzid,
                        course_id: &course.courseid,
                        knowledge_id: &knowledge_id,
                        job_id: &job_id,
                        jtoken: &jtoken,
                        now_ms,
                    },
                ),
            )
            .await??;
            (response, endpoints::DOCUMENT_JOB.id)
        }
        TaskKind::Reading => {
            let response = await_with_lease(
                lease,
                platform.reading_job(
                    &mut ctx.store,
                    profile_id,
                    ReadingJobRequest {
                        clazz_id: &course.clazzid,
                        course_id: &course.courseid,
                        knowledge_id: &point.knowledge_id,
                        job_id: &job_id,
                        jtoken: &jtoken,
                    },
                ),
            )
            .await??;
            (response, endpoints::READ_JOB.id)
        }
        _ => {
            return Err(KernelError::new(
                ErrorCode::Conflict,
                format!("任务点 {} 不是文档/阅读，不能走完成上报", point.key),
            ));
        }
    };
    if is_captcha_rejection(&response) {
        let observation = job_observation_digest(&point);
        return match recover_from_captcha(
            ctx,
            platform,
            profile_id,
            run_id,
            owner,
            lease,
            state,
            index,
            observation,
            options,
        )
        .await?
        {
            CaptchaRecovery::Solved => Ok(JobStep::Retry),
            CaptchaRecovery::Waiting(status) => Ok(JobStep::Paused(status)),
        };
    }
    if is_job_auth_failure(&response) {
        let status = pause_run(ctx, run_id, owner, state, PauseKind::Auth, None)?;
        return Ok(JobStep::Paused(status));
    }
    if response.status != 200 {
        if response.status == 429 || response.status >= 500 {
            let not_before = now.saturating_add(RISK_WAIT_FALLBACK_SECS);
            let status = pause_run(ctx, run_id, owner, state, PauseKind::Rate, Some(not_before))?;
            return Ok(JobStep::Paused(status));
        }
        return Err(KernelError::new(
            ErrorCode::Transport,
            format!(
                "任务点 {} 完成上报返回 HTTP {}，未冒充成功",
                point.key, response.status
            ),
        ));
    }
    match parse_job_response(&response.body, endpoint_id)
        .map_err(|err| proto_error_to_kernel(err, "解析任务点完成响应", None, None))?
    {
        JobOutcome::Confirmed => {
            point.status = TaskStatus::Passed;
            state.task_points[index] = point;
            state.current += 1;
            persist_state(ctx, run_id, owner, state)?;
            Ok(JobStep::Passed)
        }
        JobOutcome::Rejected { reason } => Err(KernelError::new(
            ErrorCode::Conflict,
            format!("任务点 {} 完成上报被平台拒绝：{reason}", point.key),
        )),
    }
}

/// 文档上报的 `knowledgeid` 取 `otherInfo` 的 `nodeId_<id>-`，缺失时退回章节 id。
fn document_node_id(point: &TaskPoint) -> String {
    point
        .other_info
        .as_deref()
        .and_then(|info| {
            let start = info.find("nodeId_")? + "nodeId_".len();
            let rest = &info[start..];
            let end = rest.find(['-', '&']).unwrap_or(rest.len());
            let id = rest[..end].trim();
            (!id.is_empty()).then(|| id.to_owned())
        })
        .unwrap_or_else(|| point.knowledge_id.clone())
}

/// 完成上报的登录态失效判定：401、登录页正文、或 3xx 跳到登录域名。
fn is_job_auth_failure(response: &Response) -> bool {
    if response.status == 401 {
        return true;
    }
    if (response.status == 200 || response.status == 403) && is_login_page(&response.body) {
        return true;
    }
    (300..400).contains(&response.status)
        && response.location.as_deref().is_some_and(|location| {
            location.contains("passport2.chaoxing.com")
                || location.contains("passport.chaoxing.com")
                || location.contains("/login")
        })
}

#[allow(clippy::too_many_arguments)]
async fn advance_quiz(
    ctx: &mut Context,
    platform: &Platform,
    profile_id: i64,
    run_id: &str,
    owner: &str,
    lease: &LeaseHeartbeat,
    state: &mut StudyState,
) -> Result<QuizStep, KernelError> {
    let index = state.current;
    let point = state.task_points[index].clone();
    if state
        .quiz
        .as_ref()
        .is_some_and(|quiz| quiz.task_point_key == point.key)
    {
        // 提交 POST 后结果未知或 commit_pass 事务失败：不直接改 waiting(answer)，交回只读卡片对账。
        // 不按阶段过滤，兼容旧版本遗留的 phase=failed + unknown 组合。
        if quiz_submit_unknown(ctx, profile_id, state)? {
            return Err(KernelError::new(
                ErrorCode::WriteUnknown,
                "提交结果未知，需只读回查任务卡；不改为 waiting(answer)",
            )
            .with_next(xxt_core::contract::v2::NextStep::Command {
                command: vec!["run".to_string(), "resume".to_string(), run_id.to_string()],
            }));
        }
        state.phase = StudyPhase::QuizWait;
        let status = pause_run(ctx, run_id, owner, state, PauseKind::Answer, None)?;
        return Ok(QuizStep::Wait(status));
    }
    let course = state.course_model();
    let url = quiz_dowork_url(&course, &point);
    lease.heartbeat()?;
    let page = await_with_lease(
        lease,
        platform.homework_work_page(&mut ctx.store, profile_id, url),
    )
    .await??
    .ok_or_else(|| {
        KernelError::new(
            ErrorCode::Conflict,
            format!(
                "quiz 任务点 {} 的作答页不可作答（只读、已截止或已批阅）",
                point.key
            ),
        )
    })?;
    let mut question_set = build_question_set(Some(&page.page))?;
    question_set.run_id = Some(run_id.to_string());
    question_set.task_point_key = Some(point.key.clone());
    let unsupported = unsupported_summary(&question_set);
    let mut assets: Vec<QuizAssetSource> = Vec::with_capacity(page.page.assets.len());
    for asset in &page.page.assets {
        let role = contract_role(asset.role);
        match &asset.source {
            crate::proto::model::AssetSource::ObjectId { objectid } => {
                assets.push(QuizAssetSource {
                    id: asset.id.clone(),
                    qid: asset.qid.clone(),
                    child_id: asset.child_id.clone(),
                    option_key: asset.option_key.clone(),
                    role,
                    objectid: Some(objectid.clone()),
                    sha256: None,
                    bytes: None,
                    mime: None,
                    filename: asset.filename.clone(),
                });
            }
            crate::proto::model::AssetSource::DirectUrl { url } => {
                lease.heartbeat()?;
                let (sha256, bytes, mime) =
                    fetch_direct_quiz_asset(ctx, platform, profile_id, lease, url, role).await?;
                // 直链 URL 不入 checkpoint；只保存 CAS 摘要与角色/文件信息供 study.files 物化。
                assets.push(QuizAssetSource {
                    id: asset.id.clone(),
                    qid: asset.qid.clone(),
                    child_id: asset.child_id.clone(),
                    option_key: asset.option_key.clone(),
                    role,
                    objectid: None,
                    sha256: Some(sha256),
                    bytes: Some(bytes),
                    mime: Some(mime),
                    filename: asset.filename.clone(),
                });
            }
        }
    }
    let question_set_text = serde_json::to_string(&question_set)
        .map_err(|err| KernelError::internal(format!("题目集序列化失败：{err}")))?;
    let cas = Cas::new(ctx.temp.clone());
    let stored = cas.put_bytes(Some(profile_id), question_set_text.as_bytes(), None)?;
    let mut quiz = QuizState {
        task_point_key: point.key.clone(),
        question_set_sha256: stored.blob.sha256,
        question_set_digest: question_set_digest(&question_set),
        legacy_question_set: None,
        assets,
        auto_attempts: 0,
        auto_attempts_limit: None,
        unsupported_notified: false,
        exhausted_notified: false,
        uploaded_artifacts: Vec::new(),
    };
    let mut extra_events = Vec::new();
    if let Some(summary) = unsupported {
        quiz.unsupported_notified = true;
        extra_events.push(EventPayload::QuestionUnsupported(QuestionUnsupportedData {
            run_id: run_id.to_string(),
            task_point_key: point.key.clone(),
            unsupported_count: summary.unsupported_count,
            raw_types: summary.raw_types,
            qids: summary.qids,
            truncated: summary.truncated,
        }));
    }
    state.quiz = Some(quiz);
    state.phase = StudyPhase::QuizWait;
    let checkpoint = state.encode()?;
    let now = ctx.now();
    let services = ctx.require_services()?;
    let secrets = Arc::clone(&services.secrets);
    tx::wait_run(
        &mut ctx.store,
        &ctx.config.notify,
        &secrets,
        run_id,
        owner,
        &checkpoint,
        PauseKind::Answer,
        None,
        None,
        None,
        &extra_events,
        None,
        false,
        now,
    )?;
    Ok(QuizStep::Wait(job_status(ctx, profile_id, run_id)?))
}

/// quiz 作答页地址：复用已取证的 `DOWORK` 页面端点；章节测验的查询参数组合（`workId`
/// 等）未独立取证，只做最小拼装，页面不合法时由 `parse_dowork` 报漂移并 fail-closed。
pub(crate) fn quiz_dowork_url(course: &crate::proto::model::Course, point: &TaskPoint) -> String {
    let work_id = point.jobid.clone().unwrap_or_default();
    format!(
        "{}?courseId={}&classId={}&knowledgeid={}&jobid={}&workId={}&cpi={}&ut=s",
        crate::proto::endpoints::DOWORK.url,
        course.courseid,
        course.clazzid,
        point.knowledge_id,
        work_id,
        work_id,
        course.cpi
    )
}

fn contract_role(role: crate::proto::model::AssetRole) -> AssetRole {
    match role {
        crate::proto::model::AssetRole::StemImage => AssetRole::StemImage,
        crate::proto::model::AssetRole::OptionImage => AssetRole::OptionImage,
        crate::proto::model::AssetRole::Audio => AssetRole::Audio,
        crate::proto::model::AssetRole::Attachment => AssetRole::Attachment,
    }
}

fn pause_run(
    ctx: &mut Context,
    run_id: &str,
    owner: &str,
    state: &StudyState,
    reason: PauseKind,
    not_before: Option<i64>,
) -> Result<JobStatus, KernelError> {
    let checkpoint = state.encode()?;
    let services = ctx.require_services()?;
    let secrets = Arc::clone(&services.secrets);
    let now = ctx.now();
    let run = tx::wait_run(
        &mut ctx.store,
        &ctx.config.notify,
        &secrets,
        run_id,
        owner,
        &checkpoint,
        reason,
        not_before,
        None,
        None,
        &[],
        None,
        false,
        now,
    )?;
    job_status(ctx, run.profile_id, run_id)
}

/// 遇到 9010/antispider：取图入 CAS 并建/复用绑定该 run 的 challenge。取图/建
/// challenge 失败或事务内无开放 challenge 时拒绝进入空 `waiting(captcha)`，把错误交给
/// 上层失败关闭。
#[allow(clippy::too_many_arguments)]
async fn pause_captcha(
    ctx: &mut Context,
    platform: &Platform,
    profile_id: i64,
    run_id: &str,
    owner: &str,
    lease: &LeaseHeartbeat,
    state: &StudyState,
    task_point_key: &str,
) -> Result<JobStatus, KernelError> {
    let plan = match await_with_lease(
        lease,
        tx::plan_antispider_challenge(ctx, platform, profile_id, run_id, task_point_key),
    )
    .await
    {
        Err(err) => return Err(err),
        Ok(Ok(plan)) => Some(plan),
        Ok(Err(err)) if is_lease_lost(&err) => return Err(err),
        Ok(Err(err)) => {
            match err.code() {
                ErrorCode::Auth => {
                    return pause_run(ctx, run_id, owner, state, PauseKind::Auth, None);
                }
                ErrorCode::RiskControl | ErrorCode::RateLimited => {
                    let not_before = risk_not_before(&err, ctx.now());
                    return pause_run(ctx, run_id, owner, state, PauseKind::Rate, Some(not_before));
                }
                _ => {
                    tracing::warn!(
                        run_id = %run_id,
                        code = err.code().as_str(),
                        error = %err,
                        "平台安全校验图片获取失败，拒绝进入空 waiting(captcha)"
                    );
                    return Err(KernelError::new(
                    ErrorCode::Conflict,
                    format!("任务点 {task_point_key} 平台安全校验图片获取失败，未进入 waiting(captcha)"),
                )
                .with_details(json!({
                    "stage": "captcha_image",
                    "cause": err.code().as_str(),
                })));
                }
            }
        }
    };
    let checkpoint = state.encode()?;
    let services = ctx.require_services()?;
    let secrets = Arc::clone(&services.secrets);
    let now = ctx.now();
    let run = tx::wait_run(
        &mut ctx.store,
        &ctx.config.notify,
        &secrets,
        run_id,
        owner,
        &checkpoint,
        PauseKind::Captcha,
        None,
        None,
        None,
        &[],
        plan.as_ref(),
        true,
        now,
    )?;
    job_status(ctx, run.profile_id, run_id)
}

/// 租约心跳瞬时存储错误的最大重试次数（首次尝试之外）。
const HEARTBEAT_MAX_RETRIES: u32 = 4;
/// 瞬时心跳错误的首轮退避毫秒数，后续按 2 倍递增（25/50/100/200 ms）。
const HEARTBEAT_RETRY_BASE_MS: u64 = 25;

/// discovery 等长翻页期间共用的心跳句柄：独立连接续租当前 owner。
/// 每章只派发新的回调闭包，不重复打开连接。
pub(crate) struct LeaseHeartbeat {
    store: Arc<Mutex<Store>>,
    clock: Arc<dyn Clock>,
    notify: NotifyConfig,
    run_id: String,
    owner: String,
}

impl LeaseHeartbeat {
    pub(crate) fn new(ctx: &Context, run_id: &str, owner: &str) -> Result<Self, KernelError> {
        let store = ctx.store.reopen().map_err(KernelError::from)?;
        Ok(Self {
            store: Arc::new(Mutex::new(store)),
            clock: Arc::clone(&ctx.clock),
            notify: ctx.config.notify.clone(),
            run_id: run_id.to_string(),
            owner: owner.to_string(),
        })
    }

    /// 同步续租一次：LeaseLost 立即返回带标记错误；瞬时存储故障有界重试。
    pub(crate) fn heartbeat(&self) -> Result<(), KernelError> {
        let mut store = self
            .store
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        heartbeat_with_retry(
            &mut store,
            &self.notify,
            &self.run_id,
            &self.owner,
            self.clock.as_ref(),
        )
    }

    pub(crate) fn callback(&self) -> impl FnMut() -> Result<(), KernelError> + Send + 'static {
        let store = Arc::clone(&self.store);
        let clock = Arc::clone(&self.clock);
        let notify = self.notify.clone();
        let run_id = self.run_id.clone();
        let owner = self.owner.clone();
        move || {
            let mut store = store
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            heartbeat_with_retry(&mut store, &notify, &run_id, &owner, clock.as_ref())
        }
    }
}

/// 在等待一个 future 完成期间周期续租；future 完成、出错或租约丢失时立刻释放 ticker。
/// 心跳失败会取消 future 并返回错误；同一时刻只有一个心跳写，不派生后台任务。
pub(crate) async fn await_with_lease<T>(
    lease: &LeaseHeartbeat,
    wait: impl Future<Output = T>,
) -> Result<T, KernelError> {
    let mut wait = std::pin::pin!(wait);
    let mut ticker = tokio::time::interval_at(
        tokio::time::Instant::now() + LEASE_HEARTBEAT_INTERVAL,
        LEASE_HEARTBEAT_INTERVAL,
    );
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        tokio::select! {
            result = &mut wait => return Ok(result),
            _ = ticker.tick() => lease.heartbeat()?,
        }
    }
}

/// 租约丢失（续租或写操作失败）标记；调用方不得再写 run/checkpoint/平台。
pub(crate) fn is_lease_lost(err: &KernelError) -> bool {
    lease_heartbeat_tag(err) == Some("lost")
}

/// 心跳瞬时存储故障重试耗尽：转可恢复等待，不把 run fail_run。
pub(crate) fn is_lease_storage_unavailable(err: &KernelError) -> bool {
    lease_heartbeat_tag(err) == Some("storage_exhausted")
}

fn lease_heartbeat_tag(err: &KernelError) -> Option<&str> {
    err.details()
        .and_then(|details| details.get("lease_heartbeat"))
        .and_then(serde_json::Value::as_str)
}

/// 心跳存储瞬时故障（SQLITE_BUSY、锁冲突、IO/事件写入失败）可重试；
/// 租约丢失必须立即中止，不能吞掉或掩盖。
fn is_retryable_heartbeat_error(err: &RunError) -> bool {
    matches!(
        err,
        RunError::Store(_) | RunError::Sqlite(_) | RunError::Event(_)
    )
}

fn tag_lease_lost(err: RunError) -> KernelError {
    let mapped: KernelError = err.into();
    let mut details = mapped.details().cloned().unwrap_or_else(|| json!({}));
    if let Some(object) = details.as_object_mut() {
        object.insert("lease_heartbeat".to_string(), json!("lost"));
    }
    let mut tagged =
        KernelError::new(mapped.code(), mapped.message().to_string()).with_details(details);
    if let Some(next) = mapped.next().cloned() {
        tagged = tagged.with_next(next);
    }
    tagged
}

fn lease_storage_unavailable(run_id: &str, err: &RunError) -> KernelError {
    KernelError::new(
        ErrorCode::Internal,
        format!("run {run_id} 租约心跳存储暂不可用：{err}"),
    )
    .with_details(json!({
        "run_id": run_id,
        "lease_heartbeat": "storage_exhausted",
    }))
}

fn run_heartbeat_with_retry<F>(run_id: &str, mut attempt: F) -> Result<(), KernelError>
where
    F: FnMut() -> Result<(), RunError>,
{
    let mut retries = 0u32;
    loop {
        match attempt() {
            Ok(()) => return Ok(()),
            Err(err) if matches!(err, RunError::LeaseLost { .. }) => {
                return Err(tag_lease_lost(err));
            }
            Err(err) if is_retryable_heartbeat_error(&err) => {
                if retries >= HEARTBEAT_MAX_RETRIES {
                    return Err(lease_storage_unavailable(run_id, &err));
                }
                let delay = HEARTBEAT_RETRY_BASE_MS << retries;
                std::thread::sleep(Duration::from_millis(delay));
                retries += 1;
            }
            Err(err) => return Err(map_run_error(err)),
        }
    }
}

fn heartbeat_with_retry(
    store: &mut Store,
    notify: &NotifyConfig,
    run_id: &str,
    owner: &str,
    clock: &dyn Clock,
) -> Result<(), KernelError> {
    run_heartbeat_with_retry(run_id, || {
        let now = clock.now_unix();
        Runs::new(store, notify)
            .heartbeat(run_id, owner, now)
            .map(|_| ())
    })
}

/// 剩余未完成项全部不可自动完成：进入 `waiting(manual)` 并写安全摘要，不标 done/通过。
fn block_run(
    ctx: &mut Context,
    profile_id: i64,
    run_id: &str,
    owner: &str,
    state: &mut StudyState,
) -> Result<JobStatus, KernelError> {
    for point in &mut state.task_points {
        if point.status != TaskStatus::Passed
            && !point.kind.is_auto_executable()
            && point.blocked_reason.is_none()
        {
            point.blocked_reason = Some(TaskBlockReason::TaskKindUnsupported);
        }
    }
    let checkpoint = state.encode()?;
    let result = tx::result_json(&state.result_value())?;
    let services = ctx.require_services()?;
    let secrets = Arc::clone(&services.secrets);
    let now = ctx.now();
    tx::wait_run(
        &mut ctx.store,
        &ctx.config.notify,
        &secrets,
        run_id,
        owner,
        &checkpoint,
        PauseKind::Manual,
        None,
        Some(&result),
        None,
        &[],
        None,
        false,
        now,
    )?;
    job_status(ctx, profile_id, run_id)
}

fn persist_state(
    ctx: &mut Context,
    run_id: &str,
    owner: &str,
    state: &StudyState,
) -> Result<Run, KernelError> {
    let text = state.encode()?;
    let now = ctx.now();
    let mut runs = Runs::new(&mut ctx.store, &ctx.config.notify);
    runs.update_checkpoint(run_id, owner, &text, now)
        .map_err(map_run_error)
}

fn complete_run(
    ctx: &mut Context,
    profile_id: i64,
    run_id: &str,
    owner: &str,
    state: &StudyState,
) -> Result<JobStatus, KernelError> {
    persist_state(ctx, run_id, owner, state)?;
    let now = ctx.now();
    let mut runs = Runs::new(&mut ctx.store, &ctx.config.notify);
    runs.complete(run_id, owner, Some(state.result_value()), None, now)
        .map_err(map_run_error)?;
    runs.job_status(profile_id, run_id).map_err(map_run_error)
}

fn fail_run(
    ctx: &mut Context,
    profile_id: i64,
    run_id: &str,
    owner: &str,
    state: &StudyState,
    err: KernelError,
) -> Result<JobStatus, KernelError> {
    if is_lease_lost(&err) {
        return Err(err);
    }
    let mut failed_state = state.clone();
    failed_state.phase = StudyPhase::Failed;
    if let Ok(text) = failed_state.encode() {
        let now = ctx.now();
        let mut runs = Runs::new(&mut ctx.store, &ctx.config.notify);
        let _ = runs.update_checkpoint(run_id, owner, &text, now);
    }
    let now = ctx.now();
    let mut runs = Runs::new(&mut ctx.store, &ctx.config.notify);
    match runs.fail(run_id, Some(owner), err.next().cloned(), now) {
        Ok(_) => {
            let _ = job_status(ctx, profile_id, run_id);
            Err(err)
        }
        Err(run_err) => Err(map_run_error(run_err)),
    }
}

/// 把 worker 内层错误归类成等待（captcha/rate/auth）或失败。等待返回 `Ok(job-status)`。
#[allow(clippy::too_many_arguments)]
async fn settle_error(
    ctx: &mut Context,
    platform: &Platform,
    profile_id: i64,
    run_id: &str,
    owner: &str,
    lease: &LeaseHeartbeat,
    state: &StudyState,
    err: KernelError,
) -> Result<JobStatus, KernelError> {
    if let Some(heartbeat) = err
        .details()
        .and_then(|details| details.get("lease_heartbeat"))
        .and_then(|value| value.as_str())
    {
        return match heartbeat {
            // 租约已被接管/失效：立即中止，不 fail_run、不写任何状态。
            "lost" => Err(err),
            // 存储瞬时故障重试耗尽：转可恢复等待；wait_run 仍按 owner+租约条件更新。
            _ => {
                let not_before = ctx.now().saturating_add(RISK_WAIT_FALLBACK_SECS);
                pause_run(ctx, run_id, owner, state, PauseKind::Rate, Some(not_before))
            }
        };
    }
    match err.code() {
        ErrorCode::Captcha => {
            let mut next = state.clone();
            if next.phase == StudyPhase::QuizSubmit || next.phase == StudyPhase::QuizWait {
                next.phase = StudyPhase::QuizCaptcha;
            }
            let task_key = next
                .current_task()
                .map(|point| point.key.clone())
                .unwrap_or_else(|| "run".to_string());
            pause_captcha(
                ctx, platform, profile_id, run_id, owner, lease, &next, &task_key,
            )
            .await
        }
        ErrorCode::RiskControl | ErrorCode::RateLimited => {
            let now = ctx.now();
            let not_before = risk_not_before(&err, now);
            pause_run(ctx, run_id, owner, state, PauseKind::Rate, Some(not_before))
        }
        ErrorCode::Auth => pause_run(ctx, run_id, owner, state, PauseKind::Auth, None),
        _ => {
            let _ = profile_id;
            fail_run(ctx, profile_id, run_id, owner, state, err)
        }
    }
}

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
