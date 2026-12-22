//! 本地解题循环：发现可领任务 → claim → 工作区 → 驱动 → 校验 → 提交/释放 → 清理。

use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::pin::Pin;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use xxt_core::contract::v2::{
    AgentClaim, AssetStatus, Claim, JobStatus, PauseKind, RunState, StudyPending,
};

use crate::kernel::temp::new_attempt_id;

use super::driver::{
    driver_fingerprint, run_driver, validate_driver, DriverFingerprint, LEASE_MARGIN_SECS,
    PROMPT_MD,
};
use super::error::AgentError;
use super::options::AgentOptions;
use super::port::AgentPort;
use super::transcribe::{
    prompt_with_transcripts, select_audio_indices, transcribe_batch, TranscribeJob,
};
use super::workspace::{
    create_workspace, ensure_manifest_usable, validate_answers_output, write_answer_schema,
    write_asset, write_prompt, write_question_set, write_task, write_transcript, AgentTask,
    AGENT_TASK_VERSION,
};

/// `xxt.agent-pass/v1`。
pub const AGENT_PASS_VERSION: &str = "xxt.agent-pass/v1";

/// 认领租约相对配置值的允许偏差（服务端时钟/取整误差）。
const MAX_LEASE_SKEW_SECS: i64 = 5;
/// release 的可重试次数与退避基数（仅对 transient 错误）。
const RELEASE_MAX_RETRIES: u32 = 2;
const RELEASE_RETRY_DELAY: Duration = Duration::from_millis(40);
/// 常驻循环失败后的初始退避与上限下限，避免失败 claim 或瞬时错误形成热循环。
const FAILURE_BACKOFF_MIN: Duration = Duration::from_millis(200);
const FAILURE_BACKOFF_MAX_FLOOR: Duration = Duration::from_secs(2);

struct FailureBackoff {
    next: Duration,
    cap: Duration,
}

impl FailureBackoff {
    fn new(poll_interval: Duration) -> Self {
        Self {
            next: FAILURE_BACKOFF_MIN,
            cap: poll_interval.max(FAILURE_BACKOFF_MAX_FLOOR),
        }
    }

    fn reset(&mut self) {
        self.next = FAILURE_BACKOFF_MIN;
    }

    fn next_delay(&mut self) -> Duration {
        let delay = self.next;
        self.next = (self.next * 2).min(self.cap);
        delay
    }
}

/// 一次认领处理的结果类别。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AgentOutcome {
    Submitted,
    Failed,
}

/// stdout 上的一条 NDJSON 事件：只有 profile_id、run_id、outcome、error_code，无答案与令牌。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AgentPass {
    pub schema_version: String,
    pub profile_id: i64,
    pub run_id: String,
    pub outcome: AgentOutcome,
    pub error_code: Option<String>,
}

impl AgentPass {
    pub fn submitted(profile_id: i64, run_id: impl Into<String>) -> Self {
        Self {
            schema_version: AGENT_PASS_VERSION.to_string(),
            profile_id,
            run_id: run_id.into(),
            outcome: AgentOutcome::Submitted,
            error_code: None,
        }
    }

    pub fn failed(
        profile_id: i64,
        run_id: impl Into<String>,
        error_code: impl Into<String>,
    ) -> Self {
        Self {
            schema_version: AGENT_PASS_VERSION.to_string(),
            profile_id,
            run_id: run_id.into(),
            outcome: AgentOutcome::Failed,
            error_code: Some(error_code.into()),
        }
    }

    /// 单行 NDJSON（含换行符）。
    pub fn to_ndjson_line(&self) -> String {
        let mut line = serde_json::to_string(self).expect("AgentPass must serialize");
        line.push('\n');
        line
    }

    /// 写入调用方提供的流（CLI 写 stdout；serve 可写日志或丢弃）。
    pub fn write_ndjson(&self, writer: &mut impl std::io::Write) -> std::io::Result<()> {
        writer.write_all(self.to_ndjson_line().as_bytes())?;
        writer.flush()
    }
}

/// 本地解题执行器；绑定一组选项与一个 [`AgentPort`]。
pub struct AgentRunner<P> {
    options: AgentOptions,
    port: P,
    /// 驱动探测结果缓存：记录探测时的可执行文件指纹，替换或运行失败后重新探测。
    ///
    /// 探测失败不置位，下次调用仍会重试。
    driver_validated: bool,
    driver_fingerprint: Option<DriverFingerprint>,
}

impl<P: AgentPort> AgentRunner<P> {
    pub fn new(options: AgentOptions, port: P) -> Self {
        Self {
            options,
            port,
            driver_validated: false,
            driver_fingerprint: None,
        }
    }

    pub fn options(&self) -> &AgentOptions {
        &self.options
    }

    pub fn port(&self) -> &P {
        &self.port
    }

    pub fn port_mut(&mut self) -> &mut P {
        &mut self.port
    }

    pub fn into_port(self) -> P {
        self.port
    }

    /// 跑一轮：启动校验 driver → `study.pending` → 确认有 claimable 后 `study.claim` →
    /// 处理至多一个任务。无可领返回 `Ok(None)`，不产生事件。
    pub async fn run_once(&mut self) -> Result<Option<AgentPass>, AgentError> {
        self.options.validate()?;
        let mut cancel = Box::pin(std::future::pending::<()>());
        self.ensure_driver_validated(&mut cancel).await?;
        let outcome = self.run_round(&mut cancel).await?;
        Ok(outcome.map(|outcome| outcome.pass))
    }

    /// 常驻循环（`--once = false`）：每个 `AgentPass` 通过 `on_pass` 交给调用方输出；
    /// `cancel` 完成时停止认领，若正在跑驱动则杀掉子进程树并释放认领。
    pub async fn run<C, F>(&mut self, cancel: C, mut on_pass: F) -> Result<(), AgentError>
    where
        C: Future<Output = ()> + Send,
        F: FnMut(AgentPass) + Send,
    {
        self.options.validate()?;
        let mut cancel = Box::pin(cancel);
        match self.ensure_driver_validated(&mut cancel).await {
            Ok(()) => {}
            Err(AgentError::Cancelled) => return Ok(()),
            Err(err) => return Err(err),
        }
        let mut backoff = FailureBackoff::new(self.options.poll_interval);
        let mut last_transient: Option<String> = None;
        loop {
            // 驱动被替换或上次运行失败后重新探测；指纹未变时只做一次元数据比较。
            if !self.driver_validated
                || driver_fingerprint(&self.options) != self.driver_fingerprint
            {
                match self.ensure_driver_validated(&mut cancel).await {
                    Ok(()) => {}
                    Err(AgentError::Cancelled) => return Ok(()),
                    Err(err) => return Err(err),
                }
            }
            let sleep_for = match self.run_round(&mut cancel).await {
                Ok(Some(outcome)) => {
                    let cancelled = outcome.cancelled;
                    let pass = outcome.pass;
                    let failed = pass.outcome == AgentOutcome::Failed;
                    if failed
                        && matches!(
                            pass.error_code.as_deref(),
                            Some("DriverFailed" | "DriverUnavailable")
                        )
                    {
                        self.driver_validated = false;
                        self.driver_fingerprint = None;
                    }
                    on_pass(pass);
                    if cancelled {
                        return Ok(());
                    }
                    if failed {
                        // 失败 claim（release 后可再次 claimable）必须退避，不能热循环。
                        Some(backoff.next_delay())
                    } else {
                        // 成功处理完一单立即重查队列，不额外等待 poll_interval。
                        backoff.reset();
                        last_transient = None;
                        None
                    }
                }
                Ok(None) => {
                    backoff.reset();
                    last_transient = None;
                    Some(self.options.poll_interval)
                }
                Err(AgentError::Cancelled) => return Ok(()),
                Err(err) if err.is_transient() => {
                    let code = err.error_code().to_string();
                    if last_transient.as_deref() != Some(code.as_str()) {
                        eprintln!(
                            "xxt agent: run {} 端口暂时不可用（{}），稍后重试",
                            self.options.profile, code
                        );
                        last_transient = Some(code);
                    }
                    Some(backoff.next_delay())
                }
                Err(err) => return Err(err),
            };
            let Some(sleep_for) = sleep_for else {
                continue;
            };

            tokio::select! {
                biased;
                _ = cancel.as_mut() => return Ok(()),
                _ = tokio::time::sleep(sleep_for) => {}
            }
        }
    }

    /// 首次调用时探测 driver；成功后缓存，后续 `run_once` / `run` 不再起子进程。
    async fn ensure_driver_validated<C: Future<Output = ()> + Send>(
        &mut self,
        cancel: &mut Pin<Box<C>>,
    ) -> Result<(), AgentError> {
        let fingerprint = driver_fingerprint(&self.options);
        if self.driver_validated && self.driver_fingerprint == fingerprint {
            return Ok(());
        }
        validate_driver(&self.options, cancel).await?;
        self.driver_validated = true;
        self.driver_fingerprint = fingerprint;
        Ok(())
    }

    async fn run_round<C: Future<Output = ()> + Send>(
        &mut self,
        cancel: &mut Pin<Box<C>>,
    ) -> Result<Option<ClaimOutcome>, AgentError> {
        let pending: StudyPending = cancellable(self.port.pending(), cancel)
            .await
            .map_err(|err| err.redact_secrets(&[&self.options.profile]))?;
        let has_claimable = pending
            .runs
            .iter()
            .any(|row| row.claimable && row.blocked_reason.is_none());
        if !has_claimable {
            return Ok(None);
        }

        let claimed: AgentClaim = cancellable(self.port.claim(None, self.options.lease_s), cancel)
            .await
            .map_err(|err| err.redact_secrets(&[&self.options.profile]))?;
        let Some(claim) = claimed.claim else {
            return Ok(None);
        };
        let outcome = process_claim(&self.options, &mut self.port, claim, cancel).await;
        Ok(Some(outcome))
    }
}

struct ClaimOutcome {
    pass: AgentPass,
    cancelled: bool,
}

/// 校验服务端返回的租约，返回可用的执行秒数（已扣 30 s 余量）与 `task.json` 的绝对截止时间。
///
/// 有效租约受 `options.lease_s` 与允许偏差约束；任何异常值都拒绝，不做无界 `Instant + Duration`。
struct LeaseInfo {
    exec_secs: u64,
    task_deadline_unix: i64,
}

fn lease_info(claim: &Claim, configured_lease_s: u32) -> Option<LeaseInfo> {
    if claim.lease == 0 || claim.lease > configured_lease_s {
        return None;
    }
    if claim.server_time < 0 || claim.lease_until <= claim.server_time {
        return None;
    }
    let span = claim.lease_until.checked_sub(claim.server_time)?;
    let max_span = i64::from(configured_lease_s).checked_add(MAX_LEASE_SKEW_SECS)?;
    if span > max_span {
        return None;
    }
    let effective = span
        .min(i64::from(configured_lease_s))
        .min(i64::from(claim.lease));
    let remaining = effective.checked_sub(LEASE_MARGIN_SECS)?;
    if remaining <= 0 {
        return None;
    }
    let exec_secs = u64::try_from(remaining).ok()?;
    // 截止时间也按有效租约截断，避免服务端超大 lease_until 写进 task.json。
    let task_deadline_unix = claim
        .server_time
        .checked_add(effective)?
        .checked_sub(LEASE_MARGIN_SECS)?;
    Some(LeaseInfo {
        exec_secs,
        task_deadline_unix,
    })
}

async fn cancellable<F, T, C>(future: F, cancel: &mut Pin<Box<C>>) -> Result<T, AgentError>
where
    F: Future<Output = Result<T, AgentError>>,
    C: Future<Output = ()> + Send,
{
    tokio::select! {
        biased;
        _ = cancel.as_mut() => Err(AgentError::Cancelled),
        result = future => result,
    }
}

/// 尽力释放认领：不静默吞失败，记录脱敏 error_code；仅 transient 错误做有界重试。
/// 返回值不参与提交结果判定，release 失败不会被误报为成功提交。
async fn release_best_effort<A: AgentPort>(
    options: &AgentOptions,
    port: &mut A,
    run_id: &str,
    claim_token: &str,
    context: &str,
) {
    let mut attempt: u32 = 0;
    loop {
        match port
            .release(run_id.to_string(), claim_token.to_string())
            .await
        {
            Ok(()) => return,
            Err(err) => {
                let code = err.error_code();
                tracing::warn!(
                    run = %run_id,
                    driver = options.driver.as_str(),
                    error_code = %code,
                    context = %context,
                    attempt,
                    "释放认领失败"
                );
                if err.is_transient() && attempt < RELEASE_MAX_RETRIES {
                    attempt += 1;
                    tokio::time::sleep(RELEASE_RETRY_DELAY * attempt).await;
                    continue;
                }
                return;
            }
        }
    }
}

async fn process_claim<A: AgentPort, C: Future<Output = ()> + Send>(
    options: &AgentOptions,
    port: &mut A,
    claim: Claim,
    cancel: &mut Pin<Box<C>>,
) -> ClaimOutcome {
    let run_id = claim.run.clone();
    let secret = claim.claim_token.clone();

    let Some(lease) = lease_info(&claim, options.lease_s) else {
        release_best_effort(options, port, &run_id, &secret, "lease-invalid").await;
        return ClaimOutcome {
            pass: AgentPass::failed(options.profile_id, run_id, "ClaimExpired"),
            cancelled: false,
        };
    };

    let Some(deadline) =
        tokio::time::Instant::now().checked_add(Duration::from_secs(lease.exec_secs))
    else {
        release_best_effort(options, port, &run_id, &secret, "deadline-overflow").await;
        return ClaimOutcome {
            pass: AgentPass::failed(options.profile_id, run_id, "ClaimExpired"),
            cancelled: false,
        };
    };

    let attempt_id = new_attempt_id();
    let (workspace_path, mut guard) =
        match create_workspace(options.profile_id, &run_id, &attempt_id) {
            Ok(created) => created,
            Err(err) => {
                release_best_effort(options, port, &run_id, &secret, "workspace").await;
                return ClaimOutcome {
                    pass: AgentPass::failed(options.profile_id, run_id, err.error_code()),
                    cancelled: false,
                };
            }
        };

    let inner = attempt_claim(
        options,
        port,
        &claim,
        &workspace_path,
        lease.task_deadline_unix,
        deadline,
        cancel,
    )
    .await;

    let (pass, cancelled, needs_release) = match inner {
        Ok(SubmitStatus::Done) => (
            AgentPass::submitted(options.profile_id, run_id.clone()),
            false,
            false,
        ),
        Ok(SubmitStatus::NotAccepted(code)) => (
            AgentPass::failed(options.profile_id, run_id.clone(), code),
            false,
            true,
        ),
        Err(err) => {
            let cancelled = matches!(err, AgentError::Cancelled);
            let code = err.error_code();
            (
                AgentPass::failed(options.profile_id, run_id.clone(), code),
                cancelled,
                true,
            )
        }
    };

    // 先显式重试清理工作区，确认没有残留子进程/文件句柄后再释放认领与返回。
    if let Err(err) = guard.cleanup().await {
        let code = err.error_code();
        tracing::error!(
            run = %run_id,
            driver = options.driver.as_str(),
            error_code = %code,
            "工作区清理失败"
        );
        eprintln!("xxt agent: run {run_id} 工作区清理失败（{code}）");
    }
    drop(guard);

    if needs_release {
        // `study.answer` 已消费认领时 release 通常会 ClaimExpired；仅诊断，不改变失败结论。
        release_best_effort(options, port, &run_id, &secret, "after-cleanup").await;
    }
    ClaimOutcome { pass, cancelled }
}

enum SubmitStatus {
    Done,
    NotAccepted(&'static str),
}

/// 提交后 job-status 必须明确为 `done` 才算成功；failed/dead/cancelled 与各 waiting 原因
/// 都映射为稳定的非成功错误码，不输出服务端 result/答案/题干。
fn status_to_submit(status: &JobStatus) -> SubmitStatus {
    match status.state {
        RunState::Done => SubmitStatus::Done,
        RunState::Failed | RunState::Dead => SubmitStatus::NotAccepted("AnswerFailed"),
        RunState::Cancelled => SubmitStatus::NotAccepted("Cancelled"),
        RunState::Running => SubmitStatus::NotAccepted("AnswerPending"),
        RunState::Waiting => SubmitStatus::NotAccepted(match status.waiting_reason {
            Some(PauseKind::Answer) => "AnswerRejected",
            Some(PauseKind::Captcha) => "Captcha",
            Some(PauseKind::Rate) => "RateLimited",
            Some(PauseKind::Window) => "WindowClosed",
            Some(PauseKind::Manual) => "ManualPause",
            Some(PauseKind::Auth) => "Auth",
            None => "AnswerPending",
        }),
    }
}

#[allow(clippy::too_many_arguments)]
async fn attempt_claim<A: AgentPort, C: Future<Output = ()> + Send>(
    options: &AgentOptions,
    port: &mut A,
    claim: &Claim,
    workspace: &std::path::Path,
    task_deadline_unix: i64,
    deadline: tokio::time::Instant,
    cancel: &mut Pin<Box<C>>,
) -> Result<SubmitStatus, AgentError> {
    write_question_set(workspace, &claim.question_set)?;
    write_answer_schema(workspace, &claim.answer_schema)?;

    let manifest = cancellable(port.files(claim.run.clone()), cancel)
        .await
        .map_err(|err| err.redact_secrets(&[&claim.claim_token]))?;

    let audio_indices: HashSet<usize> = select_audio_indices(&claim.question_set, &manifest)
        .into_iter()
        .collect();
    let mut task_assets = Vec::with_capacity(manifest.assets.len());
    // 本 attempt 内按唯一 sha256 提交一次转写；重复 sha 复用同一结果与 transcripts/<sha>.txt。
    let mut transcript_jobs: Vec<TranscribeJob> = Vec::new();
    let mut transcript_shas: Vec<String> = Vec::new();
    let mut pending_transcripts: Vec<(usize, String)> = Vec::new();
    let mut seen_transcript_shas: HashSet<String> = HashSet::new();
    for (index, asset) in manifest.assets.iter().enumerate() {
        ensure_manifest_usable(asset)?;
        if asset.status == AssetStatus::Materialized {
            let bytes = cancellable(port.read_asset(asset.clone()), cancel)
                .await
                .map_err(|err| err.redact_secrets(&[&claim.claim_token]))?;
            let ordinal = task_assets.len();
            let task_asset = write_asset(workspace, asset, &bytes, ordinal)?;
            if audio_indices.contains(&index) {
                if options.transcribe.provider == crate::kernel::config::TranscribeProvider::None {
                    return Err(AgentError::TranscriptionUnavailable(
                        "当前题包含听力音频，但未配置音频转写（[agent.transcribe] provider = \"none\"）"
                            .to_string(),
                    ));
                }
                let sha256 = task_asset.sha256.clone();
                pending_transcripts.push((ordinal, sha256.clone()));
                if seen_transcript_shas.insert(sha256.clone()) {
                    let audio_path = workspace.join(&task_asset.path);
                    transcript_shas.push(sha256);
                    transcript_jobs.push(TranscribeJob {
                        asset: asset.clone(),
                        audio_path,
                        bytes,
                    });
                }
            }
            task_assets.push(task_asset);
        }
    }
    if !transcript_jobs.is_empty() {
        let texts = cancellable(
            transcribe_batch(options, workspace, transcript_jobs, deadline),
            cancel,
        )
        .await?;
        let mut written: HashMap<String, String> = HashMap::new();
        for (sha256, text) in transcript_shas.iter().zip(texts.iter()) {
            let relative = write_transcript(workspace, sha256, text)?;
            written.insert(sha256.clone(), relative);
        }
        for (ordinal, sha256) in pending_transcripts {
            if let Some(relative) = written.get(&sha256) {
                task_assets[ordinal].transcript = Some(relative.clone());
            }
        }
    }

    let task = AgentTask {
        schema_version: AGENT_TASK_VERSION.to_string(),
        run: claim.run.clone(),
        deadline: task_deadline_unix,
        question_set_digest: xxt_core::contract::v2::question_set_digest(&claim.question_set),
        assets: task_assets,
    };
    write_task(workspace, &task)?;

    let prompt = prompt_with_transcripts(PROMPT_MD, &task.assets);
    write_prompt(workspace, &prompt)?;
    run_driver(options, workspace, &prompt, deadline, cancel).await?;

    let answers = validate_answers_output(workspace, &claim.question_set, &claim.answer_schema)?;
    let status = cancellable(
        port.answer(claim.run.clone(), claim.claim_token.clone(), answers),
        cancel,
    )
    .await
    .map_err(|err| err.redact_secrets(&[&claim.claim_token]))?;
    Ok(status_to_submit(&status))
}

#[cfg(test)]
mod backoff_tests {
    use super::*;

    #[test]
    fn failure_backoff_is_exponential_and_bounded() {
        let mut backoff = FailureBackoff::new(Duration::from_secs(1));
        assert_eq!(backoff.next_delay(), Duration::from_millis(200));
        assert_eq!(backoff.next_delay(), Duration::from_millis(400));
        assert_eq!(backoff.next_delay(), Duration::from_millis(800));
        assert_eq!(backoff.next_delay(), Duration::from_millis(1600));
        assert_eq!(backoff.next_delay(), Duration::from_secs(2));
        assert_eq!(backoff.next_delay(), Duration::from_secs(2));
        backoff.reset();
        assert_eq!(backoff.next_delay(), Duration::from_millis(200));
    }

    #[test]
    fn failure_backoff_cap_not_below_poll_interval() {
        let mut backoff = FailureBackoff::new(Duration::from_secs(5));
        for expected in [200, 400, 800, 1600, 3200, 5000, 5000] {
            assert_eq!(
                backoff.next_delay(),
                Duration::from_millis(expected),
                "expected {expected}ms"
            );
        }
    }
}
