//! `study.*` 六条命令（设计 §6 行 13–18）：start / pending / claim / answer / files / pause。

use std::collections::HashMap;
use std::sync::Arc;

use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::json;
use xxt_core::contract::v2::events::{RunWaitingData, StudyClaimExhaustedData};
use xxt_core::contract::v2::manifest::{Effect, Scope};
use xxt_core::contract::v2::{
    answer_schema, AgentClaim, AgentClaimVersion, AssetManifest, AssetManifestVersion, AssetRole,
    AssetStats, AssetStatus, Claim, JobStatus, ManifestAsset, ManifestSource, PauseKind,
    PendingQuiz, StudyPause, StudyPauseOutput, StudyPauseReason, StudyPauseVersion, StudyPending,
    StudyPendingVersion, StudyStartOutput,
};

use crate::kernel::cas::Cas;
use crate::kernel::command::{BoxFuture, Command, CommandMeta, TypedCommand};
use crate::kernel::dispatcher::{Context, InvocationSource};
use crate::kernel::error::{ErrorCode, KernelError};
use crate::kernel::events::{append_in_tx, EventPayload};
use crate::kernel::registry::Registry;
use crate::kernel::runs::{input_digest, sha256_hex, CreateRun, Runs};
use crate::kernel::store::runs::{run_for_profile_in, run_in, update_run_if_state_in, RunUpdate};
use crate::kernel::store::{
    Run, RunKind as StoreRunKind, RunState as StoreRunState, WaitingReason,
};
use crate::packs::shared::course::resolve_course_selector;

use super::quiz::{resume_study_run, submit_study_answer};
use super::state::{has_valid_claim, quiz_policy, random_token_hex, QuizAssetSource, StudyState};
use super::worker::{job_status, map_run_error, run_study_with, StudyOptions};
use crate::packs::shared::tx as study_tx;

/// `xxt study start [course] [--course-id id] [--clazzid id] [--input answers.json|--detach]` 的参数。
///
/// 课程名向后兼容；同名课程用 `course_id` / `clazzid`（沿用 `course list --view full` 与
/// `course show` 暴露的 id）唯一选择。
#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct StudyStartArgs {
    #[serde(default)]
    pub course: Option<String>,
    #[serde(default, alias = "courseid")]
    pub course_id: Option<String>,
    #[serde(default, alias = "class_id")]
    pub clazzid: Option<String>,
    #[serde(default)]
    #[schemars(extend("sensitive" = true))]
    pub answers: Option<xxt_core::contract::v2::AnswerSet>,
    #[serde(default)]
    pub detach: bool,
}

/// `study.pending` 无参数。
#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct StudyPendingArgs {}

/// `xxt study claim [--run <id>] [--lease <s>] [--release <token>]` 的参数。
#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct StudyClaimArgs {
    #[serde(default)]
    pub run: Option<String>,
    #[serde(default)]
    pub lease: Option<u32>,
    #[serde(default)]
    #[schemars(extend("sensitive" = true))]
    pub release: Option<String>,
}

/// `xxt study answer <run> --input answers.json [--claim-token <token>]` 的参数。
#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct StudyAnswerArgs {
    pub run: String,
    #[schemars(extend("sensitive" = true))]
    pub answers: xxt_core::contract::v2::AnswerSet,
    #[serde(default)]
    #[schemars(extend("sensitive" = true))]
    pub claim_token: Option<String>,
}

/// `xxt study files <run>` 的参数。
#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct StudyFilesArgs {
    pub run: String,
}

/// `xxt study pause [<run>] --reason manual` 的参数。
#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct StudyPauseArgs {
    #[serde(default)]
    pub run: Option<String>,
    pub reason: StudyPauseReason,
}

pub fn commands() -> Vec<Box<dyn Command>> {
    vec![
        Box::new(TypedCommand::new(
            CommandMeta {
                id: "study.start",
                cli: &["study", "start"],
                summary: "创建或复用 study run 并推进（xxt.job-status/v1 或 xxt.question-set/v1）",
                scope: Scope::Act,
                requires_profile: true,
                effect: Effect::Write,
                idempotent: false,
                durable: true,
                pauses: &[
                    PauseKind::Answer,
                    PauseKind::Captcha,
                    PauseKind::Rate,
                    PauseKind::Window,
                    PauseKind::Manual,
                    PauseKind::Auth,
                ],
            },
            start_handler,
        )),
        Box::new(TypedCommand::new(
            CommandMeta {
                id: "study.pending",
                cli: &["study", "pending"],
                summary: "列出等待外部答案的 quiz（xxt.study-pending/v1）",
                scope: Scope::Read,
                requires_profile: true,
                effect: Effect::Read,
                idempotent: true,
                durable: false,
                pauses: &[],
            },
            pending_handler,
        )),
        Box::new(TypedCommand::new(
            CommandMeta {
                id: "study.claim",
                cli: &["study", "claim"],
                summary: "原子认领一个 waiting(answer) quiz（xxt.agent-claim/v1）",
                scope: Scope::Act,
                requires_profile: true,
                effect: Effect::Write,
                idempotent: false,
                durable: true,
                pauses: &[],
            },
            claim_handler,
        )),
        Box::new(TypedCommand::new(
            CommandMeta {
                id: "study.answer",
                cli: &["study", "answer"],
                summary: "校验答案并同步提交 quiz，回查 isPassed（xxt.job-status/v1）",
                scope: Scope::Act,
                requires_profile: true,
                effect: Effect::Write,
                idempotent: false,
                durable: true,
                pauses: &[PauseKind::Captcha, PauseKind::Rate, PauseKind::Auth],
            },
            answer_handler,
        )),
        Box::new(TypedCommand::new(
            CommandMeta {
                id: "study.files",
                cli: &["study", "files"],
                summary: "把 quiz 题目的音频/图片/附件物化到 CAS（xxt.asset-manifest/v1）",
                scope: Scope::Read,
                requires_profile: true,
                effect: Effect::Materialize,
                idempotent: true,
                durable: false,
                pauses: &[],
            },
            files_handler,
        )),
        Box::new(TypedCommand::new(
            CommandMeta {
                id: "study.pause",
                cli: &["study", "pause"],
                summary: "暂停一个或全部 study run 到 waiting(manual)（xxt.job-status/v1 或 xxt.study-pause/v1）",
                scope: Scope::Act,
                requires_profile: true,
                effect: Effect::Write,
                idempotent: true,
                durable: true,
                pauses: &[PauseKind::Manual],
            },
            pause_handler,
        )),
    ]
}

/// 供表面层（`run resume`）调用的 study 恢复入口。
pub async fn resume_run(
    ctx: &mut Context,
    profile_id: i64,
    run_id: &str,
) -> Result<JobStatus, KernelError> {
    resume_study_run(ctx, profile_id, run_id).await
}

fn start_handler<'a>(
    ctx: &'a mut Context,
    _registry: &'a Registry,
    args: StudyStartArgs,
) -> BoxFuture<'a, Result<StudyStartOutput, KernelError>> {
    Box::pin(async move { start_async(ctx, args).await })
}

async fn start_async(
    ctx: &mut Context,
    args: StudyStartArgs,
) -> Result<StudyStartOutput, KernelError> {
    if args.answers.is_some() && args.detach {
        return Err(KernelError::invalid_args(
            "--input 与 --detach 互斥，不能同时给出",
        ));
    }
    let profile_id = ctx
        .profile_id()
        .ok_or_else(|| KernelError::profile_required("study.start"))?;
    let services = crate::services::require_services(ctx)?;
    let platform = Arc::clone(&services.platform);
    let course = resolve_course_selector(
        &platform,
        &mut ctx.store,
        profile_id,
        args.course.as_deref(),
        args.course_id.as_deref(),
        args.clazzid.as_deref(),
    )
    .await?;
    let digest = input_digest(&json!({
        "kind": "study",
        "course_id": course.courseid,
        "clazz_id": course.clazzid,
    }))?;
    let state = StudyState::initial(&course);
    let checkpoint = state.encode()?;
    let now = ctx.now();
    let outcome = Runs::new(&mut ctx.store, &ctx.config.notify)
        .create_or_reuse(
            CreateRun {
                profile_id,
                kind: xxt_core::contract::v2::RunKind::Study,
                input_digest: digest,
                checkpoint,
            },
            now,
        )
        .map_err(map_run_error)?;
    let run_id = outcome.run.id.clone();
    if args.detach {
        let status = job_status(ctx, profile_id, &run_id)?;
        return Ok(StudyStartOutput::JobStatus(status));
    }
    let owner = format!("study-start:{}", random_token_hex());
    let video = ctx.config.study.video.clone();
    let options = StudyOptions {
        answers: args.answers,
        ..StudyOptions::from_config(&video)
    };
    let status = run_study_with(ctx, profile_id, &run_id, &owner, &options).await?;
    if status.state == xxt_core::contract::v2::RunState::Waiting
        && status.waiting_reason == Some(PauseKind::Answer)
    {
        let run = Runs::new(&mut ctx.store, &ctx.config.notify)
            .get_for_profile(profile_id, &run_id)
            .map_err(map_run_error)?;
        let state = StudyState::from_run(&run)?;
        let cas = Cas::new(ctx.temp.clone());
        if let Some((_, set)) = state.quiz_question_set(&cas, profile_id)? {
            return Ok(StudyStartOutput::QuestionSet(set));
        }
    }
    Ok(StudyStartOutput::JobStatus(status))
}

fn pending_handler<'a>(
    ctx: &'a mut Context,
    _registry: &'a Registry,
    _args: StudyPendingArgs,
) -> BoxFuture<'a, Result<StudyPending, KernelError>> {
    Box::pin(async move { pending_async(ctx).await })
}

async fn pending_async(ctx: &mut Context) -> Result<StudyPending, KernelError> {
    let profile_id = ctx
        .profile_id()
        .ok_or_else(|| KernelError::profile_required("study.pending"))?;
    let now = ctx.now();
    let runs = ctx
        .store
        .list_runs(profile_id, Some(StoreRunState::Waiting))?;
    let events_cursor = ctx.store.latest_event_seq(profile_id)?;
    let cas = Cas::new(ctx.temp.clone());
    let mut items = Vec::new();
    for run in runs {
        if run.kind != StoreRunKind::Study || run.waiting_reason != Some(WaitingReason::Answer) {
            continue;
        }
        let state = StudyState::from_run(&run)?;
        let Some(quiz) = state.quiz.as_ref() else {
            continue;
        };
        let Some(point) = state.current_task() else {
            continue;
        };
        if point.kind != super::state::TaskKind::Quiz || point.key != quiz.task_point_key {
            continue;
        }
        let set = quiz.question_set(&cas, profile_id)?;
        let policy = quiz_policy(quiz, &set, &ctx.config);
        let claimable = policy.claimable() && !has_valid_claim(&run, now);
        items.push(PendingQuiz {
            run_id: run.id.clone(),
            task_point_key: quiz.task_point_key.clone(),
            question_set: set,
            claimable,
            blocked_reason: policy.blocked_reason,
            auto_attempts: quiz.auto_attempts,
            auto_attempts_limit: quiz.effective_limit(&ctx.config),
            events_cursor,
        });
    }
    Ok(StudyPending {
        schema_version: StudyPendingVersion,
        runs: items,
        events_cursor,
    })
}

fn claim_handler<'a>(
    ctx: &'a mut Context,
    _registry: &'a Registry,
    args: StudyClaimArgs,
) -> BoxFuture<'a, Result<AgentClaim, KernelError>> {
    Box::pin(async move { claim_async(ctx, args).await })
}

async fn claim_async(ctx: &mut Context, args: StudyClaimArgs) -> Result<AgentClaim, KernelError> {
    let profile_id = ctx
        .profile_id()
        .ok_or_else(|| KernelError::profile_required("study.claim"))?;
    if let Some(token) = args.release.as_deref() {
        let run_id = args
            .run
            .as_deref()
            .ok_or_else(|| KernelError::invalid_args("--release 必须同时给出 --run <id>"))?;
        return release_claim(ctx, profile_id, run_id, token);
    }
    let lease_secs = match args.lease {
        Some(seconds) if (60..=3600).contains(&seconds) => seconds,
        Some(seconds) => {
            return Err(KernelError::invalid_args(format!(
                "--lease 必须在 60–3600 秒之间，收到 {seconds}"
            )));
        }
        None => ctx.config.agent.claim_lease_s as u32,
    };
    claim_next(ctx, profile_id, args.run.as_deref(), lease_secs)
}

fn release_claim(
    ctx: &mut Context,
    profile_id: i64,
    run_id: &str,
    token: &str,
) -> Result<AgentClaim, KernelError> {
    let now = ctx.now();
    let tx = ctx.store.begin_immediate()?;
    let run = run_for_profile_in(&tx, profile_id, run_id)?
        .ok_or_else(|| KernelError::new(ErrorCode::NotFound, format!("找不到 run：{run_id}")))?;
    if run.kind != StoreRunKind::Study {
        return Err(KernelError::invalid_args(format!(
            "run {run_id} 不是 study 类型"
        )));
    }
    let expected = format!("claim:{}", sha256_hex(token.as_bytes()));
    let valid = run.lease_owner.as_deref() == Some(expected.as_str())
        && run.lease_until.is_some_and(|until| until > now);
    if !valid {
        return Err(KernelError::new(
            ErrorCode::ClaimExpired,
            "认领令牌不匹配或租约已过期",
        ));
    }
    let mut values = RunUpdate::from_run(&run);
    values.lease_owner = None;
    values.lease_until = None;
    let changed = update_run_if_state_in(&tx, run_id, run.state, &values, now)?;
    if !changed {
        return Err(KernelError::new(
            ErrorCode::Conflict,
            format!("run {run_id} 状态已变化"),
        ));
    }
    let events_cursor = study_tx::latest_seq_in_tx(&tx, profile_id)?;
    study_tx::commit(tx)?;
    Ok(AgentClaim {
        schema_version: AgentClaimVersion,
        claim: None,
        events_cursor,
    })
}

fn persist_migrated_waiting_checkpoint(
    tx: &rusqlite::Connection,
    run_id: &str,
    run: &Run,
    state: &StudyState,
    now: i64,
) -> Result<(), KernelError> {
    let checkpoint = state.encode()?;
    let mut values = RunUpdate::from_run(run);
    values.checkpoint = &checkpoint;
    update_run_if_state_in(tx, run_id, StoreRunState::Waiting, &values, now)?;
    Ok(())
}

fn claim_next(
    ctx: &mut Context,
    profile_id: i64,
    only_run: Option<&str>,
    lease_secs: u32,
) -> Result<AgentClaim, KernelError> {
    let now = ctx.now();
    let cas = Cas::new(ctx.temp.clone());
    let tx = ctx.store.begin_immediate()?;
    let ids: Vec<String> = if let Some(run_id) = only_run {
        let run = run_for_profile_in(&tx, profile_id, run_id)?.ok_or_else(|| {
            KernelError::new(ErrorCode::NotFound, format!("找不到 run：{run_id}"))
        })?;
        if run.kind != StoreRunKind::Study {
            return Err(KernelError::invalid_args(format!(
                "run {run_id} 不是 study 类型"
            )));
        }
        vec![run_id.to_string()]
    } else {
        let mut statement = tx
            .prepare(
                "SELECT id FROM runs
             WHERE profile_id = ?1 AND kind = 'study' AND state = 'waiting'
               AND waiting_reason = 'answer'
             ORDER BY created_at ASC, id ASC",
            )
            .map_err(study_tx::db_err)?;
        let rows = statement
            .query_map([profile_id], |row| row.get::<_, String>(0))
            .map_err(study_tx::db_err)?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row.map_err(study_tx::db_err)?);
        }
        out
    };
    let mut claimed: Option<Claim> = None;
    let mut wrote_event = false;
    for run_id in &ids {
        let Some(run) = run_in(&tx, run_id)? else {
            continue;
        };
        if run.state != StoreRunState::Waiting || run.waiting_reason != Some(WaitingReason::Answer)
        {
            continue;
        }
        let mut state = StudyState::from_run(&run)?;
        let migrated_legacy = state
            .quiz
            .as_ref()
            .is_some_and(|quiz| quiz.legacy_question_set.is_some());
        state.migrate_legacy_quiz(&cas, profile_id)?;
        let Some(quiz) = state.quiz.as_ref() else {
            if migrated_legacy {
                persist_migrated_waiting_checkpoint(&tx, run_id, &run, &state, now)?;
            }
            continue;
        };
        let Some(point) = state.current_task() else {
            if migrated_legacy {
                persist_migrated_waiting_checkpoint(&tx, run_id, &run, &state, now)?;
            }
            continue;
        };
        if point.kind != super::state::TaskKind::Quiz || point.key != quiz.task_point_key {
            if migrated_legacy {
                persist_migrated_waiting_checkpoint(&tx, run_id, &run, &state, now)?;
            }
            continue;
        }
        let set = quiz.question_set(&cas, profile_id)?;
        let policy = quiz_policy(quiz, &set, &ctx.config);
        match policy.blocked_reason {
            Some(xxt_core::contract::v2::BlockedReason::Unsupported)
            | Some(xxt_core::contract::v2::BlockedReason::ListeningAutoDisabled) => {
                if migrated_legacy {
                    let checkpoint = state.encode()?;
                    let mut values = RunUpdate::from_run(&run);
                    values.checkpoint = &checkpoint;
                    let changed =
                        update_run_if_state_in(&tx, run_id, StoreRunState::Waiting, &values, now)?;
                    if !changed {
                        continue;
                    }
                }
                continue;
            }
            Some(xxt_core::contract::v2::BlockedReason::Exhausted) => {
                // 次数耗尽：首次发 study.claim_exhausted（每任务点一次），不改租约。
                if !quiz.exhausted_notified {
                    let limit = quiz.effective_limit(&ctx.config);
                    let mut updated_state = state.clone();
                    if let Some(slot) = updated_state.quiz.as_mut() {
                        slot.auto_attempts_limit = Some(limit);
                        slot.exhausted_notified = true;
                    }
                    let checkpoint = updated_state.encode()?;
                    let mut values = RunUpdate::from_run(&run);
                    values.checkpoint = &checkpoint;
                    let changed =
                        update_run_if_state_in(&tx, run_id, StoreRunState::Waiting, &values, now)?;
                    if !changed {
                        continue;
                    }
                    let event = EventPayload::StudyClaimExhausted(StudyClaimExhaustedData {
                        run_id: run_id.clone(),
                        task_point_key: quiz.task_point_key.clone(),
                        attempts: quiz.auto_attempts,
                        limit,
                    });
                    append_in_tx(
                        &tx,
                        profile_id,
                        Some(run_id),
                        &event,
                        &ctx.config.notify,
                        now,
                    )?;
                    wrote_event = true;
                } else if migrated_legacy {
                    let checkpoint = state.encode()?;
                    let mut values = RunUpdate::from_run(&run);
                    values.checkpoint = &checkpoint;
                    let changed =
                        update_run_if_state_in(&tx, run_id, StoreRunState::Waiting, &values, now)?;
                    if !changed {
                        continue;
                    }
                }
                continue;
            }
            None => {}
        }
        if run.lease_owner.is_some() && run.lease_until.is_some_and(|until| until > now) {
            if migrated_legacy {
                persist_migrated_waiting_checkpoint(&tx, run_id, &run, &state, now)?;
            }
            continue;
        }
        let limit = quiz.effective_limit(&ctx.config);
        let token = random_token_hex();
        let owner = format!("claim:{}", sha256_hex(token.as_bytes()));
        let lease_until = now.saturating_add(i64::from(lease_secs));
        let mut updated_state = state.clone();
        let Some(slot) = updated_state.quiz.as_mut() else {
            continue;
        };
        slot.auto_attempts = slot.auto_attempts.saturating_add(1);
        slot.auto_attempts_limit = Some(limit);
        let auto_attempts = slot.auto_attempts;
        let checkpoint = updated_state.encode()?;
        let mut values = RunUpdate::from_run(&run);
        values.checkpoint = &checkpoint;
        values.waiting_reason = Some(WaitingReason::Answer);
        values.not_before = None;
        values.lease_owner = Some(&owner);
        values.lease_until = Some(lease_until);
        let changed = update_run_if_state_in(&tx, run_id, StoreRunState::Waiting, &values, now)?;
        if !changed {
            continue;
        }
        claimed = Some(Claim {
            run: run_id.clone(),
            claim_token: token,
            lease: lease_secs,
            server_time: now,
            lease_until,
            auto_attempts,
            auto_attempts_limit: limit,
            answer_schema: answer_schema(&set),
            question_set: set.clone(),
        });
        break;
    }
    let events_cursor = study_tx::latest_seq_in_tx(&tx, profile_id)?;
    study_tx::commit(tx)?;
    if wrote_event {
        crate::kernel::events::notify_event_written();
    }
    Ok(AgentClaim {
        schema_version: AgentClaimVersion,
        claim: claimed,
        events_cursor,
    })
}

fn answer_handler<'a>(
    ctx: &'a mut Context,
    _registry: &'a Registry,
    args: StudyAnswerArgs,
) -> BoxFuture<'a, Result<JobStatus, KernelError>> {
    Box::pin(async move {
        let profile_id = ctx
            .profile_id()
            .ok_or_else(|| KernelError::profile_required("study.answer"))?;
        submit_study_answer(
            ctx,
            profile_id,
            &args.run,
            &args.answers,
            args.claim_token.as_deref(),
        )
        .await
    })
}

fn files_handler<'a>(
    ctx: &'a mut Context,
    _registry: &'a Registry,
    args: StudyFilesArgs,
) -> BoxFuture<'a, Result<AssetManifest, KernelError>> {
    Box::pin(async move { files_async(ctx, args).await })
}

async fn files_async(
    ctx: &mut Context,
    args: StudyFilesArgs,
) -> Result<AssetManifest, KernelError> {
    let profile_id = ctx
        .profile_id()
        .ok_or_else(|| KernelError::profile_required("study.files"))?;
    let services = crate::services::require_services(ctx)?;
    let platform = Arc::clone(&services.platform);
    let run = Runs::new(&mut ctx.store, &ctx.config.notify)
        .get_for_profile(profile_id, &args.run)
        .map_err(map_run_error)?;
    if run.kind != StoreRunKind::Study {
        return Err(KernelError::invalid_args(format!(
            "run {} 不是 study 类型",
            args.run
        )));
    }
    let state = StudyState::from_run(&run)?;
    let local = ctx.source() == InvocationSource::Local;
    let mut assets = Vec::new();
    let mut materialized_by_object: HashMap<String, ManifestAsset> = HashMap::new();
    let mut materialized_by_sha: HashMap<String, ManifestAsset> = HashMap::new();
    let cas = Cas::new(ctx.temp.clone());
    if let Some(quiz) = state.quiz.as_ref() {
        for source in &quiz.assets {
            let role = proto_role(source.role);
            let manifest_role = match source.role {
                AssetRole::StemImage => AssetRole::StemImage,
                AssetRole::OptionImage => AssetRole::OptionImage,
                AssetRole::Audio => AssetRole::Audio,
                _ => AssetRole::Attachment,
            };
            let apply_ref = |mut asset: ManifestAsset| -> ManifestAsset {
                asset.id = source.id.clone();
                asset.qid = Some(source.qid.clone());
                asset.child_id = source.child_id.clone();
                asset.role = manifest_role;
                asset.option_key = source.option_key.clone();
                asset.filename = source.filename.clone();
                asset
            };
            if let Some(objectid) = source.objectid.as_deref() {
                let asset = if let Some(cached) = materialized_by_object.get(objectid) {
                    // 同一 objectid 只物化一次；每个引用仍保留自己的 role/qid/子题位置语义。
                    apply_ref(cached.clone())
                } else {
                    let asset_ref = crate::proto::model::AssetRef {
                        id: source.id.clone(),
                        qid: source.qid.clone(),
                        child_id: source.child_id.clone(),
                        role,
                        option_key: source.option_key.clone(),
                        source: crate::proto::model::AssetSource::ObjectId {
                            objectid: objectid.to_string(),
                        },
                        filename: source.filename.clone(),
                    };
                    let asset = crate::packs::shared::media::materialize_asset(
                        ctx, &platform, profile_id, &asset_ref, local,
                    )
                    .await?;
                    materialized_by_object.insert(objectid.to_string(), asset.clone());
                    asset
                };
                assets.push(asset);
                continue;
            }
            // 直链素材在准备 quiz 时已入 CAS：这里只校验并物化摘要，不保存或回显 URL。
            let asset = match source.sha256.as_deref() {
                Some(sha) => {
                    if let Some(cached) = materialized_by_sha.get(sha) {
                        apply_ref(cached.clone())
                    } else {
                        match cas.verify(Some(profile_id), sha) {
                            Ok(blob) => {
                                let asset = ManifestAsset {
                                    id: source.id.clone(),
                                    qid: Some(source.qid.clone()),
                                    child_id: source.child_id.clone(),
                                    material_id: None,
                                    role: manifest_role,
                                    option_key: source.option_key.clone(),
                                    source: ManifestSource::DirectUrl,
                                    status: AssetStatus::Materialized,
                                    filename: source.filename.clone(),
                                    mime: Some(blob.mime.clone()),
                                    bytes: Some(blob.bytes),
                                    sha256: Some(blob.sha256.clone()),
                                    path: local.then(|| blob.path.display().to_string()),
                                    error: None,
                                };
                                materialized_by_sha.insert(sha.to_string(), asset.clone());
                                asset
                            }
                            Err(_) => direct_asset_failure(source, manifest_role),
                        }
                    }
                }
                None => direct_asset_failure(source, manifest_role),
            };
            assets.push(asset);
        }
    }
    let materialized = assets
        .iter()
        .filter(|asset| asset.status == xxt_core::contract::v2::AssetStatus::Materialized)
        .count() as u32;
    let failed = assets.len() as u32 - materialized;
    let bytes = assets.iter().filter_map(|asset| asset.bytes).sum();
    Ok(AssetManifest {
        schema_version: AssetManifestVersion,
        stats: AssetStats {
            requested: assets.len() as u32,
            materialized,
            failed,
            bytes,
        },
        assets,
    })
}

fn direct_asset_failure(source: &QuizAssetSource, role: AssetRole) -> ManifestAsset {
    ManifestAsset {
        id: source.id.clone(),
        qid: Some(source.qid.clone()),
        child_id: source.child_id.clone(),
        material_id: None,
        role,
        option_key: source.option_key.clone(),
        source: ManifestSource::DirectUrl,
        status: AssetStatus::Failed,
        filename: source.filename.clone(),
        mime: None,
        bytes: None,
        sha256: None,
        path: None,
        error: Some("直链素材未在 CAS 中物化或校验失败".to_string()),
    }
}

fn proto_role(role: AssetRole) -> crate::proto::model::AssetRole {
    match role {
        AssetRole::StemImage => crate::proto::model::AssetRole::StemImage,
        AssetRole::OptionImage => crate::proto::model::AssetRole::OptionImage,
        AssetRole::Audio => crate::proto::model::AssetRole::Audio,
        AssetRole::Attachment
        | AssetRole::Video
        | AssetRole::Instructions
        | AssetRole::Captcha
        | AssetRole::Other => crate::proto::model::AssetRole::Attachment,
    }
}

fn pause_handler<'a>(
    ctx: &'a mut Context,
    _registry: &'a Registry,
    args: StudyPauseArgs,
) -> BoxFuture<'a, Result<StudyPauseOutput, KernelError>> {
    Box::pin(async move { pause_async(ctx, args).await })
}

async fn pause_async(
    ctx: &mut Context,
    args: StudyPauseArgs,
) -> Result<StudyPauseOutput, KernelError> {
    let profile_id = ctx
        .profile_id()
        .ok_or_else(|| KernelError::profile_required("study.pause"))?;
    let now = ctx.now();
    if let Some(run_id) = args.run.as_deref() {
        let run = Runs::new(&mut ctx.store, &ctx.config.notify)
            .get_for_profile(profile_id, run_id)
            .map_err(map_run_error)?;
        if run.kind != StoreRunKind::Study {
            return Err(KernelError::invalid_args(format!(
                "run {run_id} 不是 study 类型"
            )));
        }
        let status = pause_one(ctx, profile_id, &run.id, now)?;
        return Ok(StudyPauseOutput::Status(status));
    }
    let active = ctx.store.active_runs(profile_id)?;
    let mut statuses = Vec::new();
    for run in active {
        if run.kind != StoreRunKind::Study {
            continue;
        }
        statuses.push(pause_one(ctx, profile_id, &run.id, now)?);
    }
    Ok(StudyPauseOutput::Paused(StudyPause {
        schema_version: StudyPauseVersion,
        runs: statuses,
    }))
}

fn pause_one(
    ctx: &mut Context,
    profile_id: i64,
    run_id: &str,
    now: i64,
) -> Result<JobStatus, KernelError> {
    let tx = ctx.store.begin_immediate()?;
    let run = run_in(&tx, run_id)?;
    let Some(run) = run else {
        return Err(KernelError::new(
            ErrorCode::NotFound,
            format!("找不到 run：{run_id}"),
        ));
    };
    if !run.state.is_active() {
        return Err(KernelError::new(
            ErrorCode::Conflict,
            format!("run {run_id} 已处于终态 {}", run.state.as_str()),
        ));
    }
    if run.state == StoreRunState::Waiting && run.waiting_reason == Some(WaitingReason::Manual) {
        drop(tx);
        return job_status(ctx, profile_id, run_id);
    }
    let mut values = RunUpdate::from_run(&run);
    values.state = StoreRunState::Waiting;
    values.waiting_reason = Some(WaitingReason::Manual);
    values.not_before = None;
    values.lease_owner = None;
    values.lease_until = None;
    let changed = update_run_if_state_in(&tx, run_id, run.state, &values, now)?;
    if !changed {
        return Err(KernelError::new(
            ErrorCode::Conflict,
            format!("run {run_id} 状态已变化"),
        ));
    }
    let event = EventPayload::RunWaiting(RunWaitingData {
        reason: PauseKind::Manual,
        cause: None,
    });
    append_in_tx(
        &tx,
        profile_id,
        Some(run_id),
        &event,
        &ctx.config.notify,
        now,
    )?;
    study_tx::commit_notify(tx)?;
    job_status(ctx, profile_id, run_id)
}
