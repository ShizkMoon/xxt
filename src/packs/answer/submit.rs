//! `homework.submit` 的写路径：写意图事务、单次 POST、挑战重规划与只读回查。

use std::future::Future;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::json;
use xxt_core::contract::v2::events::{ChallengePendingData, RunEventData};
use xxt_core::contract::v2::{
    question_set_digest, ChallengePayload, ChallengePurpose, ErrorCode, NextStep,
    WriteIntentStateView, WriteResult, WriteResultVersion, WriteStatus, WriteTarget,
    WriteVerification, WriteVerificationState,
};

use crate::chaoxing::Platform;
use crate::kernel::cas::Cas;
use crate::kernel::challenge::{Challenge, Challenges, NewChallenge, DEFAULT_MAX_ATTEMPTS};
use crate::kernel::config::NotifyConfig;
use crate::kernel::dispatcher::Context;
use crate::kernel::error::KernelError;
use crate::kernel::events::{self, EventPayload};
use crate::kernel::runs::{input_digest, sha256_hex, RunError, Runs};
use crate::kernel::store::runs::{
    acquire_lease_in, find_active_run_in, insert_run_in, renew_lease_in, run_for_profile_in,
    run_in, update_run_if_leased_in, update_run_if_state_in, RunUpdate,
};
use crate::kernel::store::write_intents::{insert_in, load_in, resolve_reconcile_in};
use crate::kernel::store::{
    NewRun, NewWriteIntent, Run, RunKind, RunState, Store, WriteIntent, WriteIntentState,
};
use crate::kernel::Clock;
use crate::proto::model::{Course, HomeworkItem, SubmitOutcome, ValidationStatus};

use crate::packs::shared::artifact::{
    pending_artifacts, resolve_or_upload_artifact, ArtifactAccess, UploadTarget,
    UploadedArtifactRecord,
};
use crate::packs::shared::form::fill_form_with_embeds;
use crate::packs::shared::question::build_question_set;

use super::{
    prepare_submit, readonly_verify, request_summary_from_path, serialize_result,
    HomeworkSubmitArgs, PrepareSubmit, Prepared, ReadonlyVerdict,
};

macro_rules! fin {
    ($ctx:expr; $pid:expr; $run:expr; $owner:expr; $prepared:expr; $now:expr; $f:expr) => {
        finish_result($ctx, $pid, $run, $owner, $prepared, $f, $now)
    };
}

macro_rules! readback {
    ($ctx:expr; $platform:expr; $pid:expr; $kw:expr; $prepared:expr; $run_id:expr; $owner:expr; $now:expr; $receipt:expr) => {
        finish_after_accept_readback(
            $ctx,
            $platform,
            $pid,
            $prepared,
            Readback {
                course_keyword: $kw,
                run_id: $run_id,
                owner: $owner,
                now: $now,
                receipt: $receipt,
            },
        )
        .await
    };
}

const SUBMIT_OWNER_PREFIX: &str = "submit:";
const SUBMIT_LEASE_MS: i64 = 120_000;
const SUBMIT_HEARTBEAT_INTERVAL: Duration = Duration::from_secs(5);
const CHALLENGE_TTL_MS: i64 = 5 * 60 * 1000;
const SOLVER_NAME: &str = "pending";
const CHALLENGE_SCOPE_PREFIX: &str = "homework.submit";
const MAX_IN_CALL_ROUNDS: usize = 2;

/// 提交入口共享的课程/作业/参数引用。
#[derive(Clone, Copy)]
pub(super) struct SubmitTarget<'a> {
    pub(super) course_keyword: &'a str,
    pub(super) course: &'a Course,
    pub(super) item: &'a HomeworkItem,
    pub(super) args: &'a HomeworkSubmitArgs,
}

struct Readback<'a> {
    course_keyword: &'a str,
    run_id: &'a str,
    owner: &'a str,
    now: i64,
    receipt: &'a str,
}

struct SubmitResultFields<'a> {
    cursor: i64,
    status: WriteStatus,
    verification: (WriteVerificationState, &'a str),
    intent_state: WriteIntentState,
    challenge: Option<xxt_core::contract::v2::ChallengeResponse>,
    next: Option<NextStep>,
    warnings: Vec<String>,
}

/// 提交入口：先校验，再在事务里登记写意图，最后只发一次 POST。
pub(super) async fn commit(
    ctx: &mut Context,
    platform: &Platform,
    profile_id: i64,
    target: SubmitTarget<'_>,
    prepared: Prepared,
) -> Result<WriteResult, KernelError> {
    let validation = platform
        .homework_validate(&mut ctx.store, profile_id, prepared.form.clone())
        .await;
    match validation {
        Ok(ValidationStatus::Ok | ValidationStatus::Warning | ValidationStatus::Skipped) => {
            send_first_attempt(ctx, platform, profile_id, target, &prepared).await
        }
        Ok(ValidationStatus::NeedCaptcha) => {
            handle_challenge(ctx, platform, profile_id, target, prepared, None).await
        }
        Ok(ValidationStatus::AccountAbnormal) => Err(account_abnormal()),
        Err(err) if err.code() == ErrorCode::Captcha => {
            handle_challenge(ctx, platform, profile_id, target, prepared, Some(err)).await
        }
        Err(err) => Err(err),
    }
}

fn account_abnormal() -> KernelError {
    kerr! { ValidationFailed; "平台提交前校验返回账号异常，本次不发送写请求"; fix "在平台确认账号状态后再试" }
}

async fn send_first_attempt(
    ctx: &mut Context,
    platform: &Platform,
    profile_id: i64,
    target: SubmitTarget<'_>,
    prepared: &Prepared,
) -> Result<WriteResult, KernelError> {
    let course_keyword = target.course_keyword;
    let now = ctx.now();
    match reserve_new_or_active(ctx, profile_id, prepared, course_keyword, now)? {
        Reserve::Existing(intent) => {
            reconcile_known_intent(
                ctx,
                platform,
                profile_id,
                course_keyword,
                &prepared.target,
                prepared,
                intent,
            )
            .await
        }
        Reserve::Ready { run, owner } => {
            send_reserved(
                ctx,
                platform,
                profile_id,
                course_keyword,
                prepared,
                run,
                owner,
            )
            .await
        }
    }
}

/// 旧版本留下的失败写意图：仅当失败发生在确定未写入时允许丢弃后重试。
pub(super) fn should_retry_failed_intent(
    ctx: &Context,
    intent: &WriteIntent,
) -> Result<bool, KernelError> {
    if intent.state != WriteIntentState::Failed {
        return Ok(false);
    }
    let Some(run) = ctx.store.run(&intent.run_id)? else {
        return Ok(false);
    };
    let Some(raw) = run.result.as_deref() else {
        return Ok(false);
    };
    let Ok(result) = serde_json::from_str::<WriteResult>(raw) else {
        return Ok(false);
    };
    Ok(result.status == WriteStatus::Failed
        && matches!(
            result.verification.source.as_str(),
            "artifact:upload_failed" | "platform:submit_auth"
        ))
}

/// dry-run 预览前的 work/validate：只发 GET 校验，不创建 challenge/run/意图。
pub(super) async fn validate_preview(
    platform: &Platform,
    store: &mut crate::kernel::store::Store,
    profile_id: i64,
    prepared: &Prepared,
) -> Result<(), KernelError> {
    match platform
        .homework_validate(store, profile_id, prepared.form.clone())
        .await
    {
        Ok(ValidationStatus::Ok | ValidationStatus::Warning | ValidationStatus::Skipped) => Ok(()),
        Ok(ValidationStatus::NeedCaptcha) => Err(
            kerr! { Captcha; "提交前校验要求图形验证码；dry-run 不创建挑战、不发送写请求"; fix "改用 --yes 提交以进入验证码流程；dry-run 仅做只读预览" },
        ),
        Ok(ValidationStatus::AccountAbnormal) => Err(account_abnormal()),
        Err(err) => Err(err),
    }
}

enum Reserve {
    Existing(WriteIntent),
    Ready { run: Run, owner: String },
}

fn submit_input_digest(prepared: &Prepared) -> Result<String, KernelError> {
    input_digest(&serde_json::json!({
        "kind": "homework.submit",
        "business_key": prepared.business_key,
        "question_set_digest": prepared.question_set_digest,
    }))
    .map_err(KernelError::from)
}

pub(super) fn checkpoint_json(
    prepared: &Prepared,
    course_keyword: &str,
) -> Result<String, KernelError> {
    let value = serde_json::json!({
        "business_key": prepared.business_key,
        "answer_set_digest": prepared.answer_set_digest,
        "question_set_digest": prepared.question_set_digest,
        "target": prepared.target,
        "request": prepared.request,
        "course": course_keyword,
    });
    let raw = serde_json::to_string(&value)
        .map_err(|err| KernelError::internal(format!("checkpoint 序列化失败：{err}")))?;
    crate::kernel::runs::validate_checkpoint(&raw).map_err(KernelError::from)?;
    Ok(raw)
}

fn not_found_run(run_id: &str) -> KernelError {
    kerr! { NotFound; format!("找不到 submit run：{run_id}") }
}

fn cmd_next(args: &[&str]) -> NextStep {
    NextStep::Command {
        command: args.iter().map(|s| s.to_string()).collect(),
    }
}

fn lock_submit_run(
    tx: &rusqlite::Transaction<'_>,
    profile_id: i64,
    input: String,
    checkpoint: String,
    now: i64,
    lease_hint: &str,
) -> Result<(Run, String), KernelError> {
    let new_run = NewRun {
        id: crate::kernel::random_hex(16),
        profile_id,
        kind: RunKind::Submit,
        input_digest: input,
        checkpoint,
    };
    let run = match find_active_run_in(tx, profile_id, RunKind::Submit, &new_run.input_digest)? {
        Some(existing) => existing,
        None => insert_run_in(tx, &new_run, now)?,
    };
    if run.state != RunState::Running {
        bail! { Conflict; "同一答案已有等待中的提交 run，请先处理它"; next cmd_next(&["run", "resume", &run.id]) }
    }
    let owner = format!("{SUBMIT_OWNER_PREFIX}{}", run.id);
    if !acquire_lease_in(
        tx,
        &run.id,
        &owner,
        now.saturating_add(SUBMIT_LEASE_MS),
        now,
    )? {
        bail! { Conflict; "同一答案的提交 run 正在被另一个执行者处理"; fix lease_hint }
    }
    let updated = run_in(tx, &run.id)?.ok_or_else(|| KernelError::internal("run 在事务内消失"))?;
    Ok((updated, owner))
}

fn ensure_lease_held(
    tx: &rusqlite::Transaction<'_>,
    run: &Run,
    owner: &str,
    now: i64,
) -> Result<(), KernelError> {
    if run.lease_owner.as_deref() == Some(owner) && run.lease_until.is_some_and(|until| until > now)
    {
        return Ok(());
    }
    let until = now.saturating_add(SUBMIT_LEASE_MS);
    if renew_lease_in(tx, &run.id, owner, until, now)?
        || acquire_lease_in(tx, &run.id, owner, until, now)?
    {
        return Ok(());
    }
    Err(kerr! { Conflict; "submit run 租约已被其他执行者持有" })
}

fn reserve_new_or_active(
    ctx: &mut Context,
    profile_id: i64,
    prepared: &Prepared,
    course_keyword: &str,
    now: i64,
) -> Result<Reserve, KernelError> {
    let input = submit_input_digest(prepared)?;
    let checkpoint = checkpoint_json(prepared, course_keyword)?;
    let tx = ctx.store.begin_immediate()?;
    let (run, owner) = lock_submit_run(
        &tx,
        profile_id,
        input,
        checkpoint,
        now,
        "稍后用 xxt run status 查看该 run 或运行 xxt run resume",
    )?;
    if let Some(intent) = load_in(&tx, profile_id, &prepared.business_key)
        .map_err(crate::kernel::store::StoreError::from)?
    {
        tx.rollback()
            .map_err(crate::kernel::store::StoreError::from)?;
        return Ok(Reserve::Existing(intent));
    }
    store_commit(tx)?;
    Ok(Reserve::Ready { run, owner })
}

fn ensure_challenge_run(
    ctx: &mut Context,
    profile_id: i64,
    prepared: &Prepared,
    course_keyword: &str,
    now: i64,
) -> Result<(Run, String), KernelError> {
    let input = submit_input_digest(prepared)?;
    let checkpoint = checkpoint_json(prepared, course_keyword)?;
    let tx = ctx.store.begin_immediate()?;
    let (run, owner) = lock_submit_run(
        &tx,
        profile_id,
        input,
        checkpoint,
        now,
        "稍后用 xxt run resume 查看该 run",
    )?;
    store_commit(tx)?;
    Ok((run, owner))
}

fn renew_or_acquire_run_lease(
    ctx: &mut Context,
    run_id: &str,
    owner: &str,
    now: i64,
) -> Result<(), KernelError> {
    let tx = ctx.store.begin_immediate()?;
    let run = run_in(&tx, run_id)?.ok_or_else(|| not_found_run(run_id))?;
    if run.kind != RunKind::Submit || run.state != RunState::Running {
        bail! { Conflict; "submit run 当前不可发送写请求" }
    }
    ensure_lease_held(&tx, &run, owner, now)?;
    store_commit(tx)?;
    Ok(())
}

/// 上传完成后、POST 前才登记写意图；已有同业务键意图时返回 `Existing`。
fn insert_intent_on_run(
    ctx: &mut Context,
    profile_id: i64,
    prepared: &Prepared,
    run_id: &str,
    owner: &str,
    now: i64,
) -> Result<Reserve, KernelError> {
    let tx = ctx.store.begin_immediate()?;
    let run = run_in(&tx, run_id)?.ok_or_else(|| not_found_run(run_id))?;
    if run.profile_id != profile_id || run.kind != RunKind::Submit || run.state != RunState::Running
    {
        bail! { Conflict; "submit run 当前不可发送写请求" }
    }
    ensure_lease_held(&tx, &run, owner, now)?;
    let outcome = insert_in(
        &tx,
        &NewWriteIntent {
            profile_id,
            business_key: prepared.business_key.clone(),
            run_id: run_id.to_string(),
            step_key: "submit".to_string(),
            request_digest: prepared.question_set_digest.clone(),
        },
        now,
    )?;
    if !outcome.created {
        tx.rollback()
            .map_err(crate::kernel::store::StoreError::from)?;
        return Ok(Reserve::Existing(outcome.intent));
    }
    let updated = run_in(&tx, run_id)?.ok_or_else(|| KernelError::internal("run 在事务内消失"))?;
    store_commit(tx)?;
    Ok(Reserve::Ready {
        run: updated,
        owner: owner.to_string(),
    })
}

/// 附件上传期间的租约心跳：独立连接续租，LeaseLost 立即中止上传 future。
struct SubmitLeaseHeartbeat {
    store: Arc<Mutex<Store>>,
    clock: Arc<dyn Clock>,
    notify: NotifyConfig,
    run_id: String,
    owner: String,
}

impl SubmitLeaseHeartbeat {
    fn new(ctx: &Context, run_id: &str, owner: &str) -> Result<Self, KernelError> {
        let store = ctx.store.reopen().map_err(KernelError::from)?;
        Ok(Self {
            store: Arc::new(Mutex::new(store)),
            clock: Arc::clone(&ctx.clock),
            notify: ctx.config.notify.clone(),
            run_id: run_id.to_string(),
            owner: owner.to_string(),
        })
    }

    fn heartbeat(&self) -> Result<(), KernelError> {
        let mut store = self
            .store
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let now = self.clock.now_unix();
        Runs::new(&mut store, &self.notify)
            .renew_lease(&self.run_id, &self.owner, SUBMIT_LEASE_MS / 1_000, now)
            .map(|_| ())
            .map_err(|err| match err {
                RunError::LeaseLost { run_id } => submit_lease_lost(&run_id),
                other => other.into(),
            })
    }
}

fn submit_lease_lost(run_id: &str) -> KernelError {
    kerr! { Conflict; format!("submit run {run_id} 租约已丢失"); details json!({ "run_id": run_id, "lease_heartbeat": "lost" }) }
}

fn is_submit_lease_lost(err: &KernelError) -> bool {
    err.details()
        .and_then(|details| details.get("lease_heartbeat"))
        .and_then(serde_json::Value::as_str)
        == Some("lost")
}

async fn await_upload_with_lease<T>(
    lease: &SubmitLeaseHeartbeat,
    wait: impl Future<Output = T>,
) -> Result<T, KernelError> {
    let mut wait = std::pin::pin!(wait);
    let mut ticker = tokio::time::interval_at(
        tokio::time::Instant::now() + SUBMIT_HEARTBEAT_INTERVAL,
        SUBMIT_HEARTBEAT_INTERVAL,
    );
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        tokio::select! {
            result = &mut wait => return Ok(result),
            _ = ticker.tick() => lease.heartbeat()?,
        }
    }
}

async fn send_reserved(
    ctx: &mut Context,
    platform: &Platform,
    profile_id: i64,
    course_keyword: &str,
    prepared: &Prepared,
    run: Run,
    owner: String,
) -> Result<WriteResult, KernelError> {
    renew_or_acquire_run_lease(ctx, &run.id, &owner, ctx.now())?;
    let form = match prepare_artifact_form(ctx, platform, profile_id, prepared, &run, &owner).await
    {
        Ok(form) => form,
        Err(err) => {
            if is_submit_lease_lost(&err) {
                return Err(err);
            }
            let f = fin_failed_no_intent(
                "artifact:upload_failed",
                Some(fix_next(
                    "附件上传未完成，未发送提交请求；修正附件或网络后重新运行 xxt homework submit",
                )),
                vec![format!(
                    "附件上传前置步骤失败（{}）；未登记写意图、未发送提交请求",
                    err.code().as_str()
                )],
            );
            let _ = fin! { ctx; profile_id; &run.id; &owner; prepared; ctx.now(); f };
            return Err(err);
        }
    };
    let now = ctx.now();
    let reserve = match insert_intent_on_run(ctx, profile_id, prepared, &run.id, &owner, now) {
        Ok(reserve) => reserve,
        Err(err) => {
            let f = fin_failed_no_intent(
                "intent:insert_failed",
                Some(rerun_next(
                    course_keyword,
                    prepared.target.index,
                    &prepared.target.class_id,
                )),
                vec!["写意图登记失败，未发送提交请求；修正后重跑同一答案".to_string()],
            );
            let _ = fin! { ctx; profile_id; &run.id; &owner; prepared; now; f };
            return Err(err);
        }
    };
    let (run, owner) = match reserve {
        Reserve::Existing(intent) => {
            let f = fin_failed_no_intent(
                "intent:existing",
                None,
                vec!["同业务键写意图已存在，本次不发送提交请求".to_string()],
            );
            let _ = fin! { ctx; profile_id; &run.id; &owner; prepared; now; f };
            return reconcile_known_intent(
                ctx,
                platform,
                profile_id,
                course_keyword,
                &prepared.target,
                prepared,
                intent,
            )
            .await;
        }
        Reserve::Ready { run, owner } => (run, owner),
    };
    let outcome = platform
        .homework_submit(&mut ctx.store, profile_id, form)
        .await;
    let now = ctx.now();
    match outcome {
        Ok(SubmitOutcome::Accepted) => {
            readback! { ctx; platform; profile_id; course_keyword; prepared; &run.id; &owner; now; "平台提交响应已接受" }
        }
        Ok(SubmitOutcome::BackToTask { .. }) => {
            readback! { ctx; platform; profile_id; course_keyword; prepared; &run.id; &owner; now; "平台提交响应已回跳任务页" }
        }
        Ok(SubmitOutcome::Rejected { msg }) => {
            if looks_already_submitted(&msg) {
                let f = fin_already_submitted();
                fin! { ctx; profile_id; &run.id; &owner; prepared; now; f }
            } else {
                let f = fin_rejected(
                    Some(fix_next(
                        "平台拒绝了提交；修正答案后重新运行 xxt homework submit",
                    )),
                    vec!["平台拒绝了本次提交，结果未确认成功".to_string()],
                );
                fin! { ctx; profile_id; &run.id; &owner; prepared; now; f }
            }
        }
        Ok(SubmitOutcome::Uncertain { .. }) => {
            let f = fin_unknown(
                "platform:submit_uncertain",
                Some(run_next(&run.id)),
                vec!["提交响应不确定；不重放写请求，需只读回查".to_string()],
            );
            fin! { ctx; profile_id; &run.id; &owner; prepared; now; f }
        }
        Err(err) => {
            let code = err.code();
            let warnings = vec![format!(
                "提交请求未取得可判定响应（{}）；不重放写请求，需只读回查",
                code.as_str()
            )];
            if code == ErrorCode::Auth {
                let f = fin_failed(
                    "platform:submit_auth",
                    Some(rerun_next(
                        course_keyword,
                        prepared.target.index,
                        &prepared.target.class_id,
                    )),
                    vec!["提交跳转到登录页或鉴权失败，确定未写入；登录后重跑同一答案".to_string()],
                );
                return fin! { ctx; profile_id; &run.id; &owner; prepared; now; f };
            }
            let mut f = fin_unknown("platform:submit_error", Some(run_next(&run.id)), warnings);
            if code == ErrorCode::Unsupported {
                f.status = WriteStatus::Failed;
                f.intent_state = WriteIntentState::Failed;
            }
            fin! { ctx; profile_id; &run.id; &owner; prepared; now; f }
        }
    }
}

/// 平台接受了提交响应仍不算确认：只读回查作业列表/页面，确认后才置 submitted。
async fn finish_after_accept_readback(
    ctx: &mut Context,
    platform: &Platform,
    profile_id: i64,
    prepared: &Prepared,
    rb: Readback<'_>,
) -> Result<WriteResult, KernelError> {
    let Readback {
        course_keyword,
        run_id,
        owner,
        now,
        receipt,
    } = rb;
    let (verdict, source) = match readonly_verify(
        platform,
        &mut ctx.store,
        profile_id,
        course_keyword,
        &prepared.target,
    )
    .await
    {
        Ok((verdict, source)) => (verdict, source),
        Err(_) => (ReadonlyVerdict::Pending, "readonly:unavailable".to_string()),
    };
    let finish = match verdict {
        ReadonlyVerdict::Submitted => {
            fin_submitted(&source, vec![format!("{receipt}；只读回查确认已提交")])
        }
        ReadonlyVerdict::Pending if source == "readonly:unavailable" => fin_unknown(
            "readonly:unavailable",
            Some(run_next(run_id)),
            vec![format!(
                "{receipt}，但只读回查失败；不重放写请求，请只读回查"
            )],
        ),
        ReadonlyVerdict::Pending => fin_unknown(
            "platform:submit_unverified",
            Some(run_next(run_id)),
            vec![format!(
                "{receipt}，但只读回查未确认提交；不重放写请求，请只读回查"
            )],
        ),
    };
    fin! { ctx; profile_id; run_id; owner; prepared; now; finish }
}

fn checkpoint_uploads(run: &Run) -> Result<Vec<UploadedArtifactRecord>, KernelError> {
    let checkpoint = checkpoint_fields(run)?;
    match checkpoint.get("uploaded_artifacts") {
        None => Ok(Vec::new()),
        Some(value) => serde_json::from_value(value.clone()).map_err(|err| {
            KernelError::new(
                ErrorCode::Internal,
                format!("checkpoint 附件上传记录无法解析：{err}"),
            )
        }),
    }
}

fn persist_upload_records(
    ctx: &mut Context,
    run_id: &str,
    owner: &str,
    records: &[UploadedArtifactRecord],
    now: i64,
) -> Result<(), KernelError> {
    let tx = ctx.store.begin_immediate()?;
    let run = run_in(&tx, run_id)?.ok_or_else(|| {
        KernelError::new(ErrorCode::NotFound, format!("找不到 submit run：{run_id}"))
    })?;
    if run.state != RunState::Running {
        return Err(KernelError::new(
            ErrorCode::Conflict,
            "submit run 当前状态不允许写入附件上传记录",
        ));
    }
    let mut checkpoint = checkpoint_fields(&run)?;
    let value = serde_json::to_value(records)
        .map_err(|err| KernelError::internal(format!("附件上传记录序列化失败：{err}")))?;
    checkpoint.insert("uploaded_artifacts".to_string(), value);
    let raw = serde_json::to_string(&serde_json::Value::Object(checkpoint))
        .map_err(|err| KernelError::internal(format!("附件上传 checkpoint 序列化失败：{err}")))?;
    crate::kernel::runs::validate_checkpoint(&raw).map_err(KernelError::from)?;
    let mut update = RunUpdate::from_run(&run);
    update.checkpoint = &raw;
    let changed = update_run_if_leased_in(&tx, run_id, RunState::Running, owner, &update, now)?;
    if !changed {
        return Err(KernelError::new(
            ErrorCode::WriteUnknown,
            "附件上传记录落库时租约已失效；请用 run resume 只读回查",
        ));
    }
    tx.commit()
        .map_err(crate::kernel::store::StoreError::from)?;
    Ok(())
}

/// 真正 POST 前重拉作答页，用最新 UploadContext 上传附件并重建表单。
async fn prepare_artifact_form(
    ctx: &mut Context,
    platform: &Platform,
    profile_id: i64,
    prepared: &Prepared,
    run: &Run,
    owner: &str,
) -> Result<crate::proto::model::SubmitForm, KernelError> {
    let access = ArtifactAccess::new(ctx, profile_id);
    let pending = pending_artifacts(&prepared.validated, &access)?;
    if pending.is_empty() {
        return Ok(prepared.form.clone());
    }
    if prepared.task_url.trim().is_empty() {
        return Err(KernelError::new(
            ErrorCode::Internal,
            "缺少作答页地址，无法上传附件",
        ));
    }
    let question_set = prepared
        .question_set
        .as_ref()
        .ok_or_else(|| KernelError::new(ErrorCode::Internal, "缺少题目集，无法上传附件"))?;
    let lease = SubmitLeaseHeartbeat::new(ctx, &run.id, owner)?;
    let fresh = await_upload_with_lease(
        &lease,
        platform.homework_work_page(&mut ctx.store, profile_id, prepared.task_url.clone()),
    )
    .await??
    .ok_or_else(|| {
        KernelError::new(
            ErrorCode::Conflict,
            "提交前重新拉取作答页失败：作业当前不可作答",
        )
    })?;
    let fresh_set = build_question_set(Some(&fresh.page))?;
    if fresh_set.questions != question_set.questions
        || question_set_digest(&fresh_set) != prepared.question_set_digest
    {
        return Err(KernelError::new(
            ErrorCode::ParseDrift,
            "提交前重新拉取的题目集与已校验题目集不一致",
        ));
    }
    let mut records = checkpoint_uploads(run)?;
    let mut embeds = std::collections::BTreeMap::new();
    for item in &pending {
        lease.heartbeat()?;
        let result = {
            let mut target = UploadTarget {
                platform,
                store: &mut ctx.store,
                profile_id,
                upload: &fresh.upload,
                referer: &fresh.url,
                access: &access,
            };
            await_upload_with_lease(
                &lease,
                resolve_or_upload_artifact(&mut target, item, &mut records),
            )
            .await
        };
        let embed = match result {
            Ok(Ok(embed)) => embed,
            Ok(Err(err)) => {
                let now = ctx.now();
                let _ = persist_upload_records(ctx, &run.id, owner, &records, now);
                return Err(err);
            }
            Err(err) => return Err(err),
        };
        embeds.insert((item.owner.clone(), item.slot), embed);
        let now = ctx.now();
        persist_upload_records(ctx, &run.id, owner, &records, now)?;
    }
    let mut form =
        fill_form_with_embeds(&fresh.form, &prepared.validated, question_set, &embeds)?.0;
    if !prepared.form.work_times_enc.is_empty() {
        form.set_work_times_enc(&prepared.form.work_times_enc);
    }
    Ok(form)
}

fn looks_already_submitted(msg: &str) -> bool {
    ["已提交", "已经提交", "已交", "已完成", "已批阅"]
        .iter()
        .any(|mark| msg.contains(mark))
}

struct Finish<'a> {
    status: WriteStatus,
    intent_state: WriteIntentState,
    verification: WriteVerificationState,
    source: &'a str,
    run_state: RunState,
    next: Option<NextStep>,
    warnings: Vec<String>,
    challenge: Option<xxt_core::contract::v2::ChallengeResponse>,
    response_intent: bool,
}

fn submit_result(
    prepared: &Prepared,
    run_id: &str,
    now: i64,
    fields: SubmitResultFields<'_>,
) -> WriteResult {
    let SubmitResultFields {
        cursor,
        status,
        verification,
        intent_state,
        challenge,
        next,
        warnings,
    } = fields;
    WriteResult {
        schema_version: WriteResultVersion,
        run_id: run_id.to_string(),
        target: prepared.target.clone(),
        business_key: prepared.business_key.clone(),
        answer_set_digest: prepared.answer_set_digest.clone(),
        status,
        verification: WriteVerification {
            state: verification.0,
            source: verification.1.to_string(),
        },
        write_intent_state: intent_view(intent_state),
        request: prepared.request.clone(),
        challenge,
        events_cursor: cursor,
        updated_at: now,
        next,
        warnings,
    }
}

fn terminal_update<'a>(
    state: RunState,
    checkpoint: &'a str,
    result: &'a str,
    attempts: i64,
) -> RunUpdate<'a> {
    RunUpdate {
        state,
        waiting_reason: None,
        not_before: None,
        checkpoint,
        result: Some(result),
        attempts,
        lease_owner: None,
        lease_until: None,
    }
}

fn store_commit(tx: rusqlite::Transaction<'_>) -> Result<(), KernelError> {
    tx.commit()
        .map_err(crate::kernel::store::StoreError::from)
        .map_err(KernelError::from)
}

fn store_commit_notify(tx: rusqlite::Transaction<'_>) -> Result<(), KernelError> {
    store_commit(tx)?;
    crate::kernel::events::notify_event_written();
    Ok(())
}

fn update_reconciled(
    tx: &rusqlite::Transaction<'_>,
    current: &Run,
    update: &RunUpdate<'_>,
    now: i64,
) -> Result<(), KernelError> {
    let changed = if current.state == RunState::Running {
        let owner = current.lease_owner.as_deref().unwrap_or("");
        update_run_if_leased_in(tx, &current.id, RunState::Running, owner, update, now)?
    } else {
        update_run_if_state_in(tx, &current.id, current.state, update, now)?
    };
    if !changed {
        return Err(KernelError::new(
            ErrorCode::Conflict,
            "submit run 状态已变化，请稍后重试只读回查",
        ));
    }
    Ok(())
}

fn finish_result(
    ctx: &mut Context,
    profile_id: i64,
    run_id: &str,
    owner: &str,
    prepared: &Prepared,
    finish: Finish<'_>,
    now: i64,
) -> Result<WriteResult, KernelError> {
    let tx = ctx.store.begin_immediate()?;
    let run = run_in(&tx, run_id)?.ok_or_else(|| {
        KernelError::new(ErrorCode::NotFound, format!("找不到 submit run：{run_id}"))
    })?;
    if run.profile_id != profile_id || run.kind != RunKind::Submit || run.state != RunState::Running
    {
        return Err(KernelError::new(
            ErrorCode::Conflict,
            "submit run 当前状态不允许写入终态结果",
        ));
    }
    let event_payload = if finish.run_state == RunState::Done {
        EventPayload::RunDone(RunEventData {
            next: finish.next.clone(),
        })
    } else {
        EventPayload::RunFailed(RunEventData {
            next: finish.next.clone(),
        })
    };
    let event = events::append_in_tx(
        &tx,
        profile_id,
        Some(run_id),
        &event_payload,
        &ctx.config.notify,
        now,
    )
    .map_err(KernelError::from)?;
    let response_ref = format!(
        "submit:{}:{}:{}",
        finish.source,
        status_label(finish.status),
        run_id
    );
    let response_ref = sha256_hex(response_ref.as_bytes());
    let result = submit_result(
        prepared,
        run_id,
        now,
        SubmitResultFields {
            cursor: event.seq,
            status: finish.status,
            verification: (finish.verification, finish.source),
            intent_state: finish.intent_state,
            challenge: finish.challenge,
            next: finish.next.clone(),
            warnings: finish.warnings.clone(),
        },
    );
    let result_json = serialize_result(&result)?;
    let attempts = if finish.run_state == RunState::Failed {
        run.attempts.saturating_add(1)
    } else {
        run.attempts
    };
    let update = terminal_update(finish.run_state, &run.checkpoint, &result_json, attempts);
    let changed = update_run_if_leased_in(&tx, run_id, RunState::Running, owner, &update, now)?;
    if !changed {
        return Err(KernelError::new(
            ErrorCode::WriteUnknown,
            "submit run 租约已失效；结果未落库，请用 run resume 只读回查",
        ));
    }
    if finish.response_intent {
        let intent = crate::kernel::store::write_intents::load_for_run_in(&tx, profile_id, run_id)?
            .ok_or_else(|| {
                KernelError::new(
                    ErrorCode::WriteUnknown,
                    "submit run 缺少写意图记录，请用 run resume 只读回查",
                )
            })?;
        resolve_reconcile_in(
            &tx,
            profile_id,
            &intent.business_key,
            finish.intent_state,
            Some(&response_ref),
            now,
        )?;
    }
    store_commit_notify(tx)?;
    Ok(result)
}

fn status_label(status: WriteStatus) -> &'static str {
    match status {
        WriteStatus::Submitted => "submitted",
        WriteStatus::AlreadySubmitted => "already_submitted",
        WriteStatus::Rejected => "rejected",
        WriteStatus::Unknown => "unknown",
        WriteStatus::ChallengeRequired => "challenge_required",
        WriteStatus::Failed => "failed",
    }
}

fn intent_view(state: WriteIntentState) -> WriteIntentStateView {
    match state {
        WriteIntentState::Intent => WriteIntentStateView::Intent,
        WriteIntentState::Confirmed => WriteIntentStateView::Confirmed,
        WriteIntentState::Unknown => WriteIntentStateView::Unknown,
        WriteIntentState::Failed => WriteIntentStateView::Failed,
    }
}

async fn handle_challenge(
    ctx: &mut Context,
    platform: &Platform,
    profile_id: i64,
    target: SubmitTarget<'_>,
    prepared: Prepared,
    validation_error: Option<KernelError>,
) -> Result<WriteResult, KernelError> {
    let SubmitTarget {
        course_keyword,
        course,
        item,
        args,
    } = target;
    let now = ctx.now();
    let (run, owner) = ensure_challenge_run(ctx, profile_id, &prepared, course_keyword, now)?;
    let mut current = prepared;
    let mut initial_warning = validation_error.map(|err| {
        format!(
            "平台校验遇到挑战（{}）；挑战未通过前不发送写请求",
            err.code().as_str()
        )
    });
    for _round in 0..MAX_IN_CALL_ROUNDS {
        let now = ctx.now();
        let challenge = match create_work_challenge(ctx, profile_id, &run.id, &current, course, now)
        {
            Ok(challenge) => challenge,
            Err(err) => {
                let _ = finalize_handoff(
                    ctx,
                    profile_id,
                    &current,
                    Handoff {
                        run_id: &run.id,
                        owner: &owner,
                        challenge: None,
                        course_keyword,
                        warnings: vec![format!("创建挑战失败：{}", err.code().as_str())],
                        now,
                    },
                );
                return Err(err);
            }
        };
        let claimed = {
            let services = crate::services::require_services(ctx)?;
            let mut challenges = Challenges::new(&mut ctx.store, &services.secrets);
            challenges.claim(&challenge.id, SOLVER_NAME, now)?
        };
        let cas = Cas::new(ctx.temp.clone());
        let outcome = crate::services::require_services(ctx)?
            .solvers
            .solve(&claimed, &cas)
            .await;
        match outcome {
            crate::kernel::solver::SolveOutcome::Agent { .. } => {
                let updated = release_and_get(ctx, &challenge.id, now)?;
                let mut warnings = Vec::new();
                if let Some(warning) = initial_warning.take() {
                    warnings.push(warning);
                }
                warnings.push(
                    "验证码挑战已交接；提交 run 置为 failed，可重试，next 为同一答案重跑"
                        .to_string(),
                );
                return finalize_handoff(
                    ctx,
                    profile_id,
                    &current,
                    Handoff {
                        run_id: &run.id,
                        owner: &owner,
                        challenge: Some(updated),
                        course_keyword,
                        warnings,
                        now,
                    },
                );
            }
            crate::kernel::solver::SolveOutcome::Answered { answer, .. } => {
                let Some(answer_text) = solver_answer_text(&answer.answer) else {
                    let updated = reject_and_get(ctx, &challenge.id, now)?;
                    return finalize_handoff(
                        ctx,
                        profile_id,
                        &current,
                        Handoff {
                            run_id: &run.id,
                            owner: &owner,
                            challenge: Some(updated),
                            course_keyword,
                            warnings: vec![
                                "验证码答案形状不符合平台协议要求，未重放旧请求".to_string()
                            ],
                            now,
                        },
                    );
                };
                let verify = platform
                    .homework_verify_code(
                        &mut ctx.store,
                        profile_id,
                        current.form.clone(),
                        answer_text,
                    )
                    .await;
                match verify {
                    Ok(outcome) if outcome.verified => {
                        complete_challenge(ctx, &challenge.id, now)?;
                        let access = ArtifactAccess::new(ctx, profile_id);
                        let refreshed = match prepare_submit(PrepareSubmit {
                            platform,
                            store: &mut ctx.store,
                            profile_id,
                            course,
                            item,
                            index: current.target.index,
                            answers: &args.answers,
                            access: &access,
                        })
                        .await
                        {
                            Ok(prepared) => prepared,
                            Err(err) => {
                                let _ = finalize_handoff(
                                    ctx,
                                    profile_id,
                                    &current,
                                    Handoff {
                                        run_id: &run.id,
                                        owner: &owner,
                                        challenge: None,
                                        course_keyword,
                                        warnings: vec![
                                            "验证码已通过但重新规划失败，未重放旧请求".to_string()
                                        ],
                                        now: ctx.now(),
                                    },
                                );
                                return Err(err);
                            }
                        };
                        let mut refreshed = refreshed;
                        if let Some(enc) = outcome.enc.as_deref() {
                            if !enc.trim().is_empty() {
                                refreshed.form.set_work_times_enc(enc.trim());
                            }
                        }
                        let validation = platform
                            .homework_validate(&mut ctx.store, profile_id, refreshed.form.clone())
                            .await;
                        let next_now = ctx.now();
                        match validation {
                            Ok(crate::proto::model::ValidationStatus::Ok)
                            | Ok(crate::proto::model::ValidationStatus::Warning)
                            | Ok(crate::proto::model::ValidationStatus::Skipped) => {
                                return send_reserved(
                                    ctx,
                                    platform,
                                    profile_id,
                                    course_keyword,
                                    &refreshed,
                                    run.clone(),
                                    owner.clone(),
                                )
                                .await;
                            }
                            Ok(crate::proto::model::ValidationStatus::NeedCaptcha) => {
                                current = refreshed;
                                initial_warning =
                                    Some("验证码已通过，但重新校验后平台再次要求验证；这不能证明未写入，继续按写意图处理".to_string());
                                continue;
                            }
                            Ok(crate::proto::model::ValidationStatus::AccountAbnormal) => {
                                let _ = finalize_handoff(
                                    ctx,
                                    profile_id,
                                    &refreshed,
                                    Handoff {
                                        run_id: &run.id,
                                        owner: &owner,
                                        challenge: None,
                                        course_keyword,
                                        warnings: vec![
                                            "重新校验返回账号异常，未重放旧请求".to_string()
                                        ],
                                        now: next_now,
                                    },
                                );
                                return Err(KernelError::new(
                                    ErrorCode::ValidationFailed,
                                    "平台重新校验返回账号异常",
                                ));
                            }
                            Err(err) if err.code() == ErrorCode::Captcha => {
                                current = refreshed;
                                initial_warning = Some(
                                    "验证码已通过，但重新校验再次返回挑战；未重放旧请求"
                                        .to_string(),
                                );
                                continue;
                            }
                            Err(err) => {
                                let _ = finalize_handoff(
                                    ctx,
                                    profile_id,
                                    &refreshed,
                                    Handoff {
                                        run_id: &run.id,
                                        owner: &owner,
                                        challenge: None,
                                        course_keyword,
                                        warnings: vec![
                                            "验证码已通过但重新校验失败，未重放旧请求".to_string()
                                        ],
                                        now: next_now,
                                    },
                                );
                                return Err(err);
                            }
                        }
                    }
                    Ok(_) => {
                        let updated = reject_and_get(ctx, &challenge.id, now)?;
                        return finalize_handoff(
                            ctx,
                            profile_id,
                            &current,
                            Handoff {
                                run_id: &run.id,
                                owner: &owner,
                                challenge: Some(updated),
                                course_keyword,
                                warnings: vec!["验证码答案未通过平台校验，未重放旧请求".to_string()],
                                now: ctx.now(),
                            },
                        );
                    }
                    Err(err) => {
                        let updated = release_and_get(ctx, &challenge.id, now)?;
                        return finalize_handoff(
                            ctx,
                            profile_id,
                            &current,
                            Handoff {
                                run_id: &run.id,
                                owner: &owner,
                                challenge: Some(updated),
                                course_keyword,
                                warnings: vec![format!(
                                    "验证码校验请求失败（{}），未重放旧请求",
                                    err.code().as_str()
                                )],
                                now: ctx.now(),
                            },
                        );
                    }
                }
            }
        }
    }
    let updated = current_challenge_for_run(ctx, &run.id, profile_id)?;
    let warnings = initial_warning
        .into_iter()
        .chain(std::iter::once(
            "调用内多轮验证码仍未通过，提交 run 置为 failed，未重放旧请求".to_string(),
        ))
        .collect();
    finalize_handoff(
        ctx,
        profile_id,
        &current,
        Handoff {
            run_id: &run.id,
            owner: &owner,
            challenge: updated,
            course_keyword,
            warnings,
            now: ctx.now(),
        },
    )
}

fn solver_answer_text(value: &serde_json::Value) -> Option<String> {
    let text = value.as_str()?.trim();
    if text.is_empty() || text.chars().count() > 8 {
        return None;
    }
    if text.chars().any(char::is_control) {
        return None;
    }
    Some(text.to_string())
}

fn create_work_challenge(
    ctx: &mut Context,
    profile_id: i64,
    run_id: &str,
    prepared: &Prepared,
    course: &Course,
    now: i64,
) -> Result<Challenge, KernelError> {
    let form = &prepared.form;
    let target = &prepared.target;
    let course_id = form
        .field("courseId")
        .map(str::to_owned)
        .unwrap_or_else(|| target.course_id.clone());
    let class_id = form
        .field("classId")
        .map(str::to_owned)
        .unwrap_or_else(|| target.class_id.clone());
    let cpi = form
        .field("cpi")
        .map(str::to_owned)
        .unwrap_or_else(|| course.cpi.clone());
    let work_relation_id = form
        .field("workRelationId")
        .map(str::to_owned)
        .unwrap_or_else(|| target.work_id.clone());
    let work_answer_id = form
        .field("workAnswerId")
        .map(str::to_owned)
        .unwrap_or_else(|| target.work_id.clone());
    let payload = ChallengePayload {
        prompt: Some("请完成平台图形验证码；通过后按同一答案重新运行 homework submit".to_string()),
        context: Some(serde_json::json!({
            "courseId": course_id,
            "classId": class_id,
            "cpi": cpi,
            "workRelationId": work_relation_id,
            "workAnswerId": work_answer_id,
        })),
        assets: Vec::new(),
    };
    let services = crate::services::require_services(ctx)?;
    let mut challenges = Challenges::new(&mut ctx.store, &services.secrets);
    let challenge = challenges.create(
        NewChallenge {
            profile_id: Some(profile_id),
            run_id: Some(run_id.to_string()),
            purpose: ChallengePurpose::Platform,
            kind: "image".to_string(),
            scope: format!("{CHALLENGE_SCOPE_PREFIX}:{}", target.work_id),
            payload,
            context: None,
            expires_at: now.saturating_add(CHALLENGE_TTL_MS),
        },
        now,
    )?;
    let next = Some(NextStep::Command {
        command: vec![
            "captcha".to_string(),
            "answer".to_string(),
            challenge.id.clone(),
        ],
    });
    events::append(
        &mut ctx.store,
        profile_id,
        Some(run_id),
        &EventPayload::ChallengePending(ChallengePendingData {
            challenge_id: challenge.id.clone(),
            purpose: ChallengePurpose::Platform,
            kind: challenge.kind.clone(),
            expires_at: challenge.expires_at,
            next: next.clone(),
        }),
        &ctx.config.notify,
        now,
    )
    .map_err(KernelError::from)?;
    Ok(challenge)
}

fn release_and_get(
    ctx: &mut Context,
    challenge_id: &str,
    now: i64,
) -> Result<Challenge, KernelError> {
    let services = crate::services::require_services(ctx)?;
    let secrets = std::sync::Arc::clone(&services.secrets);
    let mut challenges = Challenges::new(&mut ctx.store, &secrets);
    challenges.release_lease(challenge_id, SOLVER_NAME, now)?;
    challenges.get(challenge_id)?.ok_or_else(|| {
        KernelError::new(
            ErrorCode::NotFound,
            format!("找不到 challenge：{challenge_id}"),
        )
    })
}

fn reject_and_get(
    ctx: &mut Context,
    challenge_id: &str,
    now: i64,
) -> Result<Challenge, KernelError> {
    let services = crate::services::require_services(ctx)?;
    let secrets = std::sync::Arc::clone(&services.secrets);
    let mut challenges = Challenges::new(&mut ctx.store, &secrets);
    challenges.reject(challenge_id, SOLVER_NAME, now, DEFAULT_MAX_ATTEMPTS)?;
    challenges.get(challenge_id)?.ok_or_else(|| {
        KernelError::new(
            ErrorCode::NotFound,
            format!("找不到 challenge：{challenge_id}"),
        )
    })
}

fn complete_challenge(ctx: &mut Context, challenge_id: &str, now: i64) -> Result<(), KernelError> {
    let services = crate::services::require_services(ctx)?;
    let secrets = std::sync::Arc::clone(&services.secrets);
    let mut challenges = Challenges::new(&mut ctx.store, &secrets);
    challenges.complete(challenge_id, SOLVER_NAME, now)?;
    Ok(())
}

fn current_challenge_for_run(
    ctx: &mut Context,
    run_id: &str,
    profile_id: i64,
) -> Result<Option<Challenge>, KernelError> {
    let now = ctx.now();
    let services = crate::services::require_services(ctx)?;
    let secrets = std::sync::Arc::clone(&services.secrets);
    let challenges = Challenges::new(&mut ctx.store, &secrets);
    let open = challenges.list_open(Some(profile_id), Some(run_id), now)?;
    Ok(open.into_iter().next())
}

fn fix_next(hint: &str) -> NextStep {
    NextStep::Fix {
        hint: hint.to_string(),
    }
}

fn run_next(run_id: &str) -> NextStep {
    cmd_next(&["run", "resume", run_id])
}

fn fin_failed(source: &str, next: Option<NextStep>, warnings: Vec<String>) -> Finish<'_> {
    Finish {
        status: WriteStatus::Failed,
        intent_state: WriteIntentState::Failed,
        verification: WriteVerificationState::Pending,
        source,
        run_state: RunState::Failed,
        next,
        warnings,
        challenge: None,
        response_intent: true,
    }
}

fn fin_failed_no_intent(source: &str, next: Option<NextStep>, warnings: Vec<String>) -> Finish<'_> {
    let mut f = fin_failed(source, next, warnings);
    f.response_intent = false;
    f
}

fn fin_submitted(source: &str, warnings: Vec<String>) -> Finish<'_> {
    Finish {
        status: WriteStatus::Submitted,
        intent_state: WriteIntentState::Confirmed,
        verification: WriteVerificationState::Submitted,
        source,
        run_state: RunState::Done,
        next: None,
        warnings,
        challenge: None,
        response_intent: true,
    }
}

fn fin_already_submitted() -> Finish<'static> {
    Finish {
        status: WriteStatus::AlreadySubmitted,
        intent_state: WriteIntentState::Confirmed,
        verification: WriteVerificationState::Submitted,
        source: "platform:already_submitted",
        run_state: RunState::Done,
        next: None,
        warnings: vec!["平台提示该作业已提交，未再次发出写请求".to_string()],
        challenge: None,
        response_intent: true,
    }
}

fn fin_rejected(next: Option<NextStep>, warnings: Vec<String>) -> Finish<'static> {
    Finish {
        status: WriteStatus::Rejected,
        intent_state: WriteIntentState::Failed,
        verification: WriteVerificationState::Rejected,
        source: "platform:submit_rejected",
        run_state: RunState::Failed,
        next,
        warnings,
        challenge: None,
        response_intent: true,
    }
}

fn fin_unknown(source: &str, next: Option<NextStep>, warnings: Vec<String>) -> Finish<'_> {
    Finish {
        status: WriteStatus::Unknown,
        intent_state: WriteIntentState::Unknown,
        verification: WriteVerificationState::Unknown,
        source,
        run_state: RunState::Failed,
        next,
        warnings,
        challenge: None,
        response_intent: true,
    }
}

fn rerun_next(course_keyword: &str, index: u32, class_id: &str) -> NextStep {
    let mut command = vec![
        "homework".to_string(),
        "submit".to_string(),
        course_keyword.to_string(),
        index.to_string(),
    ];
    if !class_id.trim().is_empty() {
        command.push("--clazzid".to_string());
        command.push(class_id.to_string());
    }
    command.push("--yes".to_string());
    NextStep::Command { command }
}

struct Handoff<'a> {
    run_id: &'a str,
    owner: &'a str,
    challenge: Option<Challenge>,
    course_keyword: &'a str,
    warnings: Vec<String>,
    now: i64,
}

fn finalize_handoff(
    ctx: &mut Context,
    profile_id: i64,
    prepared: &Prepared,
    handoff: Handoff<'_>,
) -> Result<WriteResult, KernelError> {
    let Handoff {
        run_id,
        owner,
        challenge,
        course_keyword,
        warnings,
        now,
    } = handoff;
    let rerun = rerun_next(
        course_keyword,
        prepared.target.index,
        &prepared.target.class_id,
    );
    let challenge_response = challenge.map(|value| value.to_response(rerun.clone()));
    let tx = ctx.store.begin_immediate()?;
    let run = run_in(&tx, run_id)?.ok_or_else(|| {
        KernelError::new(ErrorCode::NotFound, format!("找不到 submit run：{run_id}"))
    })?;
    if run.profile_id != profile_id || run.kind != RunKind::Submit || run.state != RunState::Running
    {
        return Err(KernelError::new(
            ErrorCode::Conflict,
            "submit run 当前状态不允许写入失败结果",
        ));
    }
    let payload = EventPayload::RunFailed(RunEventData {
        next: Some(rerun.clone()),
    });
    let event = events::append_in_tx(
        &tx,
        profile_id,
        Some(run_id),
        &payload,
        &ctx.config.notify,
        now,
    )
    .map_err(KernelError::from)?;
    let result = submit_result(
        prepared,
        run_id,
        now,
        SubmitResultFields {
            cursor: event.seq,
            status: WriteStatus::ChallengeRequired,
            verification: (
                WriteVerificationState::Pending,
                "platform:challenge_pending",
            ),
            intent_state: WriteIntentState::Intent,
            challenge: challenge_response,
            next: Some(rerun),
            warnings,
        },
    );
    let result_json = serialize_result(&result)?;
    let update = RunUpdate {
        state: RunState::Failed,
        waiting_reason: None,
        not_before: None,
        checkpoint: &run.checkpoint,
        result: Some(result_json.as_str()),
        attempts: run.attempts.saturating_add(1),
        lease_owner: None,
        lease_until: None,
    };
    let changed = update_run_if_leased_in(&tx, run_id, RunState::Running, owner, &update, now)?;
    if !changed {
        return Err(KernelError::new(
            ErrorCode::Conflict,
            "submit run 租约已失效，无法记录挑战失败状态",
        ));
    }
    store_commit_notify(tx)?;
    Ok(result)
}

/// 对已存在的写意图做只读处理：confirmed 直接返回原结果；其它状态不发写请求。
pub(super) async fn reconcile_existing_intent(
    ctx: &mut Context,
    platform: &Platform,
    profile_id: i64,
    course_keyword: &str,
    intent: WriteIntent,
) -> Result<WriteResult, KernelError> {
    if let Some(result) = stored_result_if_confirmed(ctx, &intent)? {
        return Ok(result);
    }
    let run = ctx
        .store
        .run_for_profile(profile_id, &intent.run_id)?
        .ok_or_else(|| {
            KernelError::new(
                ErrorCode::NotFound,
                format!("找不到 submit run：{}", intent.run_id),
            )
        })?;
    let prepared = prepared_from_checkpoint(&run)?;
    let course_keyword_text = checkpoint_course(&run).unwrap_or_else(|| course_keyword.to_string());
    reconcile_known_intent(
        ctx,
        platform,
        profile_id,
        &course_keyword_text,
        &prepared.target,
        &prepared,
        intent,
    )
    .await
}

fn stored_result_if_confirmed(
    ctx: &Context,
    intent: &WriteIntent,
) -> Result<Option<WriteResult>, KernelError> {
    if intent.state != WriteIntentState::Confirmed {
        return Ok(None);
    }
    let Some(run) = ctx.store.run(&intent.run_id)? else {
        return Ok(None);
    };
    let Some(raw) = run.result.as_deref() else {
        return Ok(None);
    };
    let result: WriteResult = serde_json::from_str(raw)
        .map_err(|err| KernelError::internal(format!("submit run 结果无法解析：{err}")))?;
    Ok(Some(result))
}

fn prepared_from_checkpoint(run: &Run) -> Result<Prepared, KernelError> {
    let checkpoint = checkpoint_fields(run)?;
    let target = checkpoint
        .get("target")
        .and_then(|value| serde_json::from_value::<WriteTarget>(value.clone()).ok())
        .ok_or_else(|| {
            KernelError::new(ErrorCode::Internal, "submit run checkpoint 缺少目标信息")
        })?;
    let request = checkpoint
        .get("request")
        .and_then(|value| serde_json::from_value(value.clone()).ok())
        .unwrap_or_else(|| request_summary_from_path("/work/addStudentWorkNewWeb", 0));
    let business_key = checkpoint
        .get("business_key")
        .and_then(|value| value.as_str())
        .ok_or_else(|| {
            KernelError::new(
                ErrorCode::Internal,
                "submit run checkpoint 缺少 business_key",
            )
        })?
        .to_string();
    let answer_set_digest = checkpoint
        .get("answer_set_digest")
        .and_then(|value| value.as_str())
        .unwrap_or_default()
        .to_string();
    let question_set_digest = checkpoint
        .get("question_set_digest")
        .and_then(|value| value.as_str())
        .unwrap_or_default()
        .to_string();
    Ok(Prepared {
        target,
        business_key,
        answer_set_digest,
        question_set_digest,
        questions: Vec::new(),
        request,
        form: crate::proto::model::SubmitForm {
            action_url: String::new(),
            fields: Vec::new(),
            work_times_enc: String::new(),
            page_enc: String::new(),
            slots: Vec::new(),
        },
        validated: Vec::new(),
        question_set: None,
        task_url: String::new(),
    })
}

fn checkpoint_course(run: &Run) -> Option<String> {
    let checkpoint = checkpoint_fields(run).ok()?;
    checkpoint
        .get("course")
        .and_then(|value| value.as_str())
        .map(str::to_owned)
}

fn checkpoint_fields(run: &Run) -> Result<serde_json::Map<String, serde_json::Value>, KernelError> {
    let value: serde_json::Value = serde_json::from_str(&run.checkpoint).map_err(|err| {
        KernelError::new(ErrorCode::Internal, format!("checkpoint 无法解析：{err}"))
    })?;
    value
        .as_object()
        .cloned()
        .ok_or_else(|| KernelError::new(ErrorCode::Internal, "checkpoint 不是 JSON 对象"))
}

async fn reconcile_known_intent(
    ctx: &mut Context,
    platform: &Platform,
    profile_id: i64,
    course_keyword: &str,
    target: &WriteTarget,
    prepared: &Prepared,
    intent: WriteIntent,
) -> Result<WriteResult, KernelError> {
    if let Some(result) = stored_result_if_confirmed(ctx, &intent)? {
        return Ok(result);
    }
    if intent.state == WriteIntentState::Failed {
        if let Some(run) = ctx.store.run(&intent.run_id)? {
            if let Some(raw) = run.result.as_deref() {
                if let Ok(result) = serde_json::from_str::<WriteResult>(raw) {
                    return Ok(result);
                }
            }
        }
    }
    let now = ctx.now();
    let verdict =
        readonly_verify(platform, &mut ctx.store, profile_id, course_keyword, target).await;
    let (verdict, source) = match verdict {
        Ok((verdict, source)) => (verdict, source),
        Err(_) => (ReadonlyVerdict::Pending, "readonly:unavailable".to_string()),
    };
    let run = ctx
        .store
        .run_for_profile(profile_id, &intent.run_id)?
        .ok_or_else(|| {
            KernelError::new(
                ErrorCode::NotFound,
                format!("找不到 submit run：{}", intent.run_id),
            )
        })?;
    match (intent.state, verdict) {
        (
            WriteIntentState::Unknown | WriteIntentState::Intent | WriteIntentState::Confirmed,
            ReadonlyVerdict::Submitted,
        ) => confirm_reconciled(ctx, profile_id, &run, prepared, &intent, &source, now),
        (WriteIntentState::Unknown | WriteIntentState::Intent, ReadonlyVerdict::Pending) => {
            unknown_reconciled(ctx, profile_id, &run, prepared, &intent, &source, now)
        }
        (WriteIntentState::Failed, ReadonlyVerdict::Pending | ReadonlyVerdict::Submitted) => {
            // 已拒绝的意图直接返回失败结果，不因列表状态变化而改判。
            if let Some(raw) = run.result.as_deref() {
                if let Ok(result) = serde_json::from_str::<WriteResult>(raw) {
                    return Ok(result);
                }
            }
            let cursor = crate::kernel::events::latest_seq(&ctx.store, profile_id)
                .map_err(KernelError::from)?;
            Ok(submit_result(
                prepared,
                &run.id,
                now,
                SubmitResultFields {
                    cursor,
                    status: WriteStatus::Rejected,
                    verification: (WriteVerificationState::Rejected, "platform:submit_rejected"),
                    intent_state: WriteIntentState::Failed,
                    challenge: None,
                    next: Some(NextStep::Fix {
                        hint: "修正答案后重新运行 xxt homework submit".to_string(),
                    }),
                    warnings: vec!["平台曾拒绝该提交，未重放写请求".to_string()],
                },
            ))
        }
        (WriteIntentState::Confirmed, ReadonlyVerdict::Pending) => {
            // confirmed 必须有可返回的原结果；无法恢复时仍不发写请求。
            if let Some(raw) = run.result.as_deref() {
                if let Ok(result) = serde_json::from_str::<WriteResult>(raw) {
                    return Ok(result);
                }
            }
            let cursor = crate::kernel::events::latest_seq(&ctx.store, profile_id)
                .map_err(KernelError::from)?;
            Ok(submit_result(
                prepared,
                &run.id,
                now,
                SubmitResultFields {
                    cursor,
                    status: WriteStatus::AlreadySubmitted,
                    verification: (WriteVerificationState::Submitted, "write_intent:confirmed"),
                    intent_state: WriteIntentState::Confirmed,
                    challenge: None,
                    next: None,
                    warnings: vec!["业务键已确认提交，未再次发出写请求".to_string()],
                },
            ))
        }
    }
}

fn confirm_reconciled(
    ctx: &mut Context,
    profile_id: i64,
    run: &Run,
    prepared: &Prepared,
    intent: &WriteIntent,
    source: &str,
    now: i64,
) -> Result<WriteResult, KernelError> {
    if run.state == RunState::Done {
        if let Some(raw) = run.result.as_deref() {
            if let Ok(result) = serde_json::from_str::<WriteResult>(raw) {
                return Ok(result);
            }
        }
    }
    let tx = ctx.store.begin_immediate()?;
    let current = run_for_profile_in(&tx, profile_id, &run.id)?.ok_or_else(|| {
        KernelError::new(
            ErrorCode::NotFound,
            format!("找不到 submit run：{}", run.id),
        )
    })?;
    let response_ref = sha256_hex(format!("reconcile:{}:{}", current.id, source).as_bytes());
    let payload = EventPayload::RunDone(RunEventData { next: None });
    let event = events::append_in_tx(
        &tx,
        profile_id,
        Some(&current.id),
        &payload,
        &ctx.config.notify,
        now,
    )
    .map_err(KernelError::from)?;
    let result = submit_result(
        prepared,
        &current.id,
        now,
        SubmitResultFields {
            cursor: event.seq,
            status: WriteStatus::AlreadySubmitted,
            verification: (WriteVerificationState::Submitted, source),
            intent_state: WriteIntentState::Confirmed,
            challenge: None,
            next: None,
            warnings: vec!["只读回查确认已提交，未重放写请求".to_string()],
        },
    );
    let result_json = serialize_result(&result)?;
    let checkpoint = if prepared.form.fields.is_empty() {
        current.checkpoint.clone()
    } else {
        checkpoint_json(prepared, source).unwrap_or_else(|_| current.checkpoint.clone())
    };
    let update = terminal_update(RunState::Done, &checkpoint, &result_json, current.attempts);
    update_reconciled(&tx, &current, &update, now)?;
    if intent.state != WriteIntentState::Confirmed {
        resolve_reconcile_in(
            &tx,
            profile_id,
            &intent.business_key,
            WriteIntentState::Confirmed,
            Some(&response_ref),
            now,
        )?;
    }
    store_commit_notify(tx)?;
    Ok(result)
}

fn unknown_reconciled(
    ctx: &mut Context,
    profile_id: i64,
    run: &Run,
    prepared: &Prepared,
    intent: &WriteIntent,
    source: &str,
    now: i64,
) -> Result<WriteResult, KernelError> {
    if let Some(raw) = run.result.as_deref() {
        if run.state == RunState::Failed {
            if let Ok(result) = serde_json::from_str::<WriteResult>(raw) {
                if result.status == WriteStatus::Unknown {
                    return Ok(result);
                }
            }
        }
    }
    let next = NextStep::Command {
        command: vec!["run".to_string(), "resume".to_string(), run.id.clone()],
    };
    let tx = ctx.store.begin_immediate()?;
    let current = run_for_profile_in(&tx, profile_id, &run.id)?.ok_or_else(|| {
        KernelError::new(
            ErrorCode::NotFound,
            format!("找不到 submit run：{}", run.id),
        )
    })?;
    let payload = EventPayload::RunFailed(RunEventData {
        next: Some(next.clone()),
    });
    let event = events::append_in_tx(
        &tx,
        profile_id,
        Some(&current.id),
        &payload,
        &ctx.config.notify,
        now,
    )
    .map_err(KernelError::from)?;
    let response_ref = sha256_hex(format!("unknown:{}:{}", current.id, source).as_bytes());
    let result = submit_result(
        prepared,
        &current.id,
        now,
        SubmitResultFields {
            cursor: event.seq,
            status: WriteStatus::Unknown,
            verification: (WriteVerificationState::Unknown, source),
            intent_state: WriteIntentState::Unknown,
            challenge: None,
            next: Some(next),
            warnings: vec!["只读回查未确认提交；不重放写请求".to_string()],
        },
    );
    let result_json = serialize_result(&result)?;
    let update = terminal_update(
        RunState::Failed,
        &current.checkpoint,
        &result_json,
        current.attempts.saturating_add(1),
    );
    update_reconciled(&tx, &current, &update, now)?;
    if intent.state == WriteIntentState::Intent {
        resolve_reconcile_in(
            &tx,
            profile_id,
            &intent.business_key,
            WriteIntentState::Unknown,
            Some(&response_ref),
            now,
        )?;
    }
    store_commit_notify(tx)?;
    Ok(result)
}

/// 对外暴露的只读回查：`run resume` 对 submit run 走这里，不发任何写请求。
///
/// - 已 `confirmed`：返回原结果；
/// - `intent`/`unknown`：只读查作业列表，确认已提交则推进 `confirmed` + `done`，
///   否则保持 `unknown`/`failed`，不重放原 POST；
/// - 挑战交接导致的 `failed` 且无写意图：返回 `Conflict`，提示用同一答案重跑。
pub async fn resume_submit_run(
    ctx: &mut Context,
    run_id: &str,
) -> Result<WriteResult, KernelError> {
    let profile_id = ctx
        .profile_id()
        .ok_or_else(|| KernelError::profile_required("run.resume"))?;
    resume_submit_run_for_profile(ctx, profile_id, run_id).await
}

/// 同 [`resume_submit_run`]，但允许调用方显式给出 profile（供 `run.resume` 或测试调用）。
pub async fn resume_submit_run_for_profile(
    ctx: &mut Context,
    profile_id: i64,
    run_id: &str,
) -> Result<WriteResult, KernelError> {
    let run = ctx
        .store
        .run_for_profile(profile_id, run_id)?
        .ok_or_else(|| {
            KernelError::new(ErrorCode::NotFound, format!("找不到 submit run：{run_id}"))
        })?;
    if run.kind != RunKind::Submit {
        return Err(KernelError::invalid_args("该 run 不是 submit run"));
    }
    let ctx_services = crate::services::require_services(ctx)?;
    let platform = std::sync::Arc::clone(&ctx_services.platform);
    let checkpoint = checkpoint_fields(&run)?;
    let target = checkpoint
        .get("target")
        .and_then(|value| serde_json::from_value::<WriteTarget>(value.clone()).ok());
    let business_key = checkpoint
        .get("business_key")
        .and_then(|value| value.as_str())
        .map(str::to_owned);
    let answer_digest = checkpoint
        .get("answer_set_digest")
        .and_then(|value| value.as_str())
        .map(str::to_owned);
    let question_digest = checkpoint
        .get("question_set_digest")
        .and_then(|value| value.as_str())
        .map(str::to_owned);
    let course_keyword = checkpoint
        .get("course")
        .and_then(|value| value.as_str())
        .map(str::to_owned);

    let intent = {
        let tx = ctx.store.begin_immediate()?;
        let intent = crate::kernel::store::write_intents::load_for_run_in(&tx, profile_id, run_id)?;
        tx.commit()
            .map_err(crate::kernel::store::StoreError::from)?;
        intent
    };
    let Some(intent) = intent else {
        return Err(KernelError::new(
            ErrorCode::Conflict,
            "该 submit run 尚未登记写意图（挑战交接），不会重放写请求；请按 next 重跑原答案",
        )
        .with_next(NextStep::Fix {
            hint: "按 run 结果中的 next 命令重跑同一答案；不要直接重放旧请求".to_string(),
        }));
    };
    if let Some(result) = stored_result_if_confirmed(ctx, &intent)? {
        return Ok(result);
    }
    let (Some(target), Some(business_key), Some(course_keyword)) =
        (target, business_key.clone(), course_keyword.clone())
    else {
        return Err(KernelError::new(
            ErrorCode::Internal,
            "submit run checkpoint 缺少必需的定位字段",
        ));
    };
    let prepared = Prepared {
        target,
        business_key,
        answer_set_digest: answer_digest.unwrap_or_default(),
        question_set_digest: question_digest.unwrap_or_default(),
        questions: Vec::new(),
        request: checkpoint
            .get("request")
            .and_then(|value| serde_json::from_value(value.clone()).ok())
            .unwrap_or_else(|| request_summary_from_path("/work/addStudentWorkNewWeb", 0)),
        form: crate::proto::model::SubmitForm {
            action_url: String::new(),
            fields: Vec::new(),
            work_times_enc: String::new(),
            page_enc: String::new(),
            slots: Vec::new(),
        },
        validated: Vec::new(),
        question_set: None,
        task_url: String::new(),
    };
    reconcile_known_intent(
        ctx,
        &platform,
        profile_id,
        &course_keyword,
        &prepared.target,
        &prepared,
        intent,
    )
    .await
}

/// 别名：只读核验一个 submit run（语义与 `resume_submit_run_for_profile` 一致）。
pub async fn reconcile_submit_run(
    ctx: &mut Context,
    profile_id: i64,
    run_id: &str,
) -> Result<WriteResult, KernelError> {
    resume_submit_run_for_profile(ctx, profile_id, run_id).await
}
