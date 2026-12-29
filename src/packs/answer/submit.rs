//! `homework.submit` 的写路径：写意图事务、单次 POST、挑战重规划与只读回查。

use std::future::Future;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::json;
use xxt_core::contract::v2::events::{ChallengePendingData, RunEventData};
use xxt_core::contract::v2::{
    ChallengePayload, ChallengePurpose, ErrorCode, NextStep, WriteIntentStateView, WriteResult,
    WriteResultVersion, WriteStatus, WriteTarget, WriteVerification, WriteVerificationState,
    question_set_digest,
};

use crate::chaoxing::Platform;
use crate::kernel::Clock;
use crate::kernel::cas::Cas;
use crate::kernel::challenge::{Challenge, Challenges, DEFAULT_MAX_ATTEMPTS, NewChallenge};
use crate::kernel::config::NotifyConfig;
use crate::kernel::dispatcher::Context;
use crate::kernel::error::KernelError;
use crate::kernel::events::{self, EventPayload};
use crate::kernel::runs::{RunError, Runs, input_digest, sha256_hex};
use crate::kernel::store::runs::{
    RunUpdate, acquire_lease_in, find_active_run_in, insert_run_in, renew_lease_in,
    run_for_profile_in, run_in, update_run_if_leased_in, update_run_if_state_in,
};
use crate::kernel::store::write_intents::{insert_in, load_in, resolve_reconcile_in};
use crate::kernel::store::{
    NewRun, NewWriteIntent, Run, RunKind, RunState, Store, WriteIntent, WriteIntentState,
};
use crate::proto::model::{Course, HomeworkItem, SubmitOutcome, ValidationStatus};

use crate::packs::shared::artifact::{
    ArtifactAccess, UploadTarget, UploadedArtifactRecord, pending_artifacts,
    resolve_or_upload_artifact,
};
use crate::packs::shared::form::fill_form_with_embeds;
use crate::packs::shared::question::build_question_set;

use super::{
    HomeworkSubmitArgs, PrepareSubmit, Prepared, ReadonlyVerdict, prepare_submit, readonly_verify,
    request_summary_from_path, serialize_result,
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

mod challenge;
mod outcome;
mod reconcile;
mod run_state;
mod send;

use challenge::*;
use outcome::*;
use reconcile::*;
use run_state::*;
use send::*;

pub(super) use reconcile::reconcile_existing_intent;
pub use reconcile::{reconcile_submit_run, resume_submit_run, resume_submit_run_for_profile};
