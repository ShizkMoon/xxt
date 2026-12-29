//! quiz 认领后的答案提交、回查与只读对账（设计 §5.3、§7.2）。
//!
//! 答案只在内存里过一遍：`study.answer` 在 `BEGIN IMMEDIATE` 里校验 claim 与 answer-set、
//! 登记 `write_intents`、把 run 置回 `running` 并写 worker 租约，随后才出网提交。答案字节
//! 不进入 run checkpoint、`write_intents`、事件、错误或日志；`request_digest` 只由题目集
//! 摘要与生成号派生。

use std::sync::Arc;

use serde_json::json;
use xxt_core::contract::v2::events::{RunEventData, RunWaitingData, WaitingCause};
use xxt_core::contract::v2::{
    AnswerSet, ErrorCode, JobStatus, NextStep, PauseKind, ValidatedAnswer, question_set_digest,
};

use crate::chaoxing::Platform;
use crate::kernel::cas::Cas;
use crate::kernel::dispatcher::Context;
use crate::kernel::error::KernelError;
use crate::kernel::events::{EventPayload, append_in_tx};
use crate::kernel::runs::{RunError, Runs, WORKER_LEASE_SECS, has_valid_lease};
use crate::kernel::store::runs::{
    RunUpdate, run_for_profile_in, run_in, update_run_if_leased_in, update_run_if_state_in,
};
use crate::kernel::store::{
    NewWriteIntent, RunKind, RunState as StoreRunState, WaitingReason,
    WriteIntentState as StoreIntentState,
};
use crate::packs::shared::artifact::{
    ArtifactAccess, UploadTarget, UploadedArtifactRecord, pending_artifacts,
    resolve_or_upload_artifact,
};
use crate::packs::shared::form::{fill_form, fill_form_with_embeds};
use crate::packs::shared::question::build_question_set;
use crate::packs::shared::tx as study_tx;
use crate::packs::shared::validation::answer_error;
use crate::proto::endpoints;
use crate::proto::model::{SubmitOutcome, ValidationStatus};

use super::captcha::{AutoSolveOutcome, auto_solve_bound, solver_can_auto_solve};
use super::state::{
    QuizUploadedArtifact, StudyPhase, StudyState, TaskKind, TaskStatus, business_key,
    business_key_prefix, has_valid_claim, request_digest,
};
use super::worker::{
    LeaseHeartbeat, RunHandle, StudyOptions, await_with_lease, bound_challenge_pending,
    card_matches, cards_for_task_point, is_lease_lost, is_lease_storage_unavailable, job_status,
    map_run_error, quiz_dowork_url,
};

struct PreparedAnswer {
    profile_id: i64,
    owner: String,
    business_key: String,
    request_digest: String,
    step_key: String,
    state: StudyState,
    question_set: xxt_core::contract::v2::QuestionSet,
    validated: Vec<ValidatedAnswer>,
}

/// 单次提交内自动过验证并重做预提交校验的次数上限；POST 提交后绝不自动重放。
const QUIZ_MAX_AUTO_SOLVE_ROUNDS: u32 = 1;

enum QuizFlow {
    Retry,
    Status(JobStatus),
}

/// `study.answer` 与 `study.start --input` 共用的提交入口；返回 job-status。
pub(crate) async fn submit_study_answer(
    ctx: &mut Context,
    profile_id: i64,
    run_id: &str,
    answers: &AnswerSet,
    claim_token: Option<&str>,
) -> Result<JobStatus, KernelError> {
    let prepared = prepare_answer(ctx, profile_id, run_id, answers, claim_token)?;
    let mut prepared = prepared;
    let services = match crate::services::require_services(ctx) {
        Ok(services) => services,
        Err(err) => return fail_prepared(ctx, profile_id, run_id, &prepared, err),
    };
    let platform = Arc::clone(&services.platform);
    let lease = match LeaseHeartbeat::new(ctx, run_id, &prepared.owner) {
        Ok(lease) => lease,
        Err(err) => return fail_prepared(ctx, profile_id, run_id, &prepared, err),
    };
    let index = prepared.state.current;
    let point = prepared.state.task_points[index].clone();
    let course = prepared.state.course_model();
    let url = quiz_dowork_url(&course, &point);
    let mut auto_solve_rounds = 0u32;

    'submit: loop {
        if let Err(err) = lease.heartbeat() {
            return fail_prepared(ctx, profile_id, run_id, &prepared, err);
        }
        let page_result = match await_with_lease(
            &lease,
            platform.homework_work_page(&mut ctx.store, profile_id, url.clone()),
        )
        .await
        {
            Err(err) => return fail_prepared(ctx, profile_id, run_id, &prepared, err),
            Ok(result) => result,
        };
        let page = match page_result {
            Ok(Some(page)) => page,
            Ok(None) => {
                let err = KernelError::new(
                    ErrorCode::Conflict,
                    "测验作答页不可作答（只读、已截止或已批阅）",
                );
                return fail_prepared(ctx, profile_id, run_id, &prepared, err);
            }
            Err(err) => return fail_prepared(ctx, profile_id, run_id, &prepared, err),
        };
        let fresh = match build_question_set(Some(&page.page)) {
            Ok(set) => set,
            Err(err) => return fail_prepared(ctx, profile_id, run_id, &prepared, err),
        };
        if fresh.questions != prepared.question_set.questions {
            let err = KernelError::new(
                ErrorCode::ParseDrift,
                "测验作答页的题目集与已物化题集不一致",
            );
            return fail_prepared(ctx, profile_id, run_id, &prepared, err);
        }
        let form = match fill_form(&page.form, &prepared.validated, &prepared.question_set) {
            Ok((form, _)) => form,
            Err(err) => return fail_prepared(ctx, profile_id, run_id, &prepared, err),
        };

        if let Err(err) = lease.heartbeat() {
            return fail_prepared(ctx, profile_id, run_id, &prepared, err);
        }
        let validate_result = match await_with_lease(
            &lease,
            platform.homework_validate(&mut ctx.store, profile_id, form.clone()),
        )
        .await
        {
            Err(err) => return fail_prepared(ctx, profile_id, run_id, &prepared, err),
            Ok(result) => result,
        };
        match validate_result {
            Ok(ValidationStatus::Ok | ValidationStatus::Warning | ValidationStatus::Skipped) => {}
            Ok(ValidationStatus::NeedCaptcha) => {
                match await_quiz_captcha(
                    ctx,
                    &platform,
                    profile_id,
                    run_id,
                    &prepared,
                    &lease,
                    &mut auto_solve_rounds,
                )
                .await?
                {
                    QuizFlow::Retry => continue 'submit,
                    QuizFlow::Status(status) => return Ok(status),
                }
            }
            Ok(ValidationStatus::AccountAbnormal) => {
                let err = KernelError::new(ErrorCode::Auth, "平台校验提示账号异常，未提交");
                return fail_prepared_status(ctx, profile_id, run_id, &prepared, err);
            }
            Err(err) => {
                let flow = if err.code() == ErrorCode::Captcha {
                    await_quiz_captcha(
                        ctx,
                        &platform,
                        profile_id,
                        run_id,
                        &prepared,
                        &lease,
                        &mut auto_solve_rounds,
                    )
                    .await?
                } else {
                    handle_pre_submit_error(ctx, profile_id, run_id, &prepared, err).await?
                };
                match flow {
                    QuizFlow::Retry => continue 'submit,
                    QuizFlow::Status(status) => return Ok(status),
                }
            }
        }

        let access = ArtifactAccess::new(ctx, profile_id);
        let pending = match pending_artifacts(&prepared.validated, &access) {
            Ok(pending) => pending,
            Err(err) => return fail_prepared(ctx, profile_id, run_id, &prepared, err),
        };
        let form = if pending.is_empty() {
            form
        } else {
            // 校验通过后重新拉作答页，取当前 UploadContext 上传附件并重建带嵌入的表单。
            let upload_page = match await_with_lease(
                &lease,
                platform.homework_work_page(&mut ctx.store, profile_id, url.clone()),
            )
            .await
            {
                Ok(Ok(Some(page))) => page,
                Ok(Ok(None)) => {
                    let err = KernelError::new(
                        ErrorCode::Conflict,
                        "测验作答页不可作答（只读、已截止或已批阅）",
                    );
                    return fail_prepared(ctx, profile_id, run_id, &prepared, err);
                }
                Ok(Err(err)) => return fail_prepared(ctx, profile_id, run_id, &prepared, err),
                Err(err) => return fail_prepared(ctx, profile_id, run_id, &prepared, err),
            };
            let fresh = match build_question_set(Some(&upload_page.page)) {
                Ok(set) => set,
                Err(err) => return fail_prepared(ctx, profile_id, run_id, &prepared, err),
            };
            if fresh.questions != prepared.question_set.questions {
                let err = KernelError::new(
                    ErrorCode::ParseDrift,
                    "测验作答页的题目集与已物化题集不一致",
                );
                return fail_prepared(ctx, profile_id, run_id, &prepared, err);
            }
            let mut records: Vec<UploadedArtifactRecord> = prepared
                .state
                .quiz
                .as_ref()
                .map(|quiz| {
                    quiz.uploaded_artifacts
                        .iter()
                        .map(upload_record_from_state)
                        .collect()
                })
                .unwrap_or_default();
            let mut embeds = std::collections::BTreeMap::new();
            for item in &pending {
                if let Err(err) = lease.heartbeat() {
                    return fail_prepared(ctx, profile_id, run_id, &prepared, err);
                }
                let uploaded = {
                    let mut target = UploadTarget {
                        platform: platform.as_ref(),
                        store: &mut ctx.store,
                        profile_id,
                        upload: &upload_page.upload,
                        referer: &upload_page.url,
                        access: &access,
                    };
                    await_with_lease(
                        &lease,
                        resolve_or_upload_artifact(&mut target, item, &mut records),
                    )
                    .await
                };
                match uploaded {
                    Ok(Ok(embed)) => {
                        embeds.insert((item.owner.clone(), item.slot), embed);
                        sync_upload_records(&mut prepared.state, &records);
                        if let Err(err) =
                            persist_quiz_uploads(ctx, run_id, &prepared.owner, &prepared.state)
                        {
                            return fail_prepared(ctx, profile_id, run_id, &prepared, err);
                        }
                    }
                    Ok(Err(err)) => {
                        return wait_after_upload_failure(ctx, run_id, &prepared, err);
                    }
                    Err(err) => return fail_prepared(ctx, profile_id, run_id, &prepared, err),
                }
            }
            match fill_form_with_embeds(
                &upload_page.form,
                &prepared.validated,
                &prepared.question_set,
                &embeds,
            ) {
                Ok((form, _)) => form,
                Err(err) => return fail_prepared(ctx, profile_id, run_id, &prepared, err),
            }
        };

        if let Err(err) = lease.heartbeat() {
            return fail_prepared(ctx, profile_id, run_id, &prepared, err);
        }
        if let Err(err) = insert_quiz_intent(ctx, run_id, &prepared) {
            return fail_prepared(ctx, profile_id, run_id, &prepared, err);
        }
        let submit_result = match await_with_lease(
            &lease,
            platform.homework_submit(&mut ctx.store, profile_id, form),
        )
        .await
        {
            Err(err) => return fail_prepared(ctx, profile_id, run_id, &prepared, err),
            Ok(result) => result,
        };
        return match submit_result {
            Ok(SubmitOutcome::Accepted) | Ok(SubmitOutcome::BackToTask { .. }) => {
                finish_after_submit(ctx, &platform, profile_id, run_id, &prepared, &lease).await
            }
            Ok(SubmitOutcome::Rejected { msg }) => {
                let message = head_text(&msg, 160);
                if looks_already_submitted(&msg) {
                    finish_after_submit(ctx, &platform, profile_id, run_id, &prepared, &lease).await
                } else if terminal_rejection(&msg) {
                    let err = KernelError::new(
                        ErrorCode::Conflict,
                        format!("平台拒绝且不可再交：{message}"),
                    )
                    .with_next(NextStep::Fix {
                        hint: "该测验已不能再次提交；在平台查看状态后处理".to_string(),
                    });
                    fail_prepared_status(ctx, profile_id, run_id, &prepared, err)
                } else {
                    // 确认答错可重试：intent=failed，gen+1 留给下一次换答案，回 waiting(answer)。
                    wait_rejected(ctx, run_id, &prepared, "platform:submit_rejected")
                }
            }
            Ok(SubmitOutcome::Uncertain { reason }) => {
                let err = KernelError::new(
                    ErrorCode::WriteUnknown,
                    format!(
                        "提交响应不确定（{}）；不重放写请求，需只读回查",
                        head_text(&reason, 120)
                    ),
                )
                .with_next(NextStep::Command {
                    command: vec!["run".to_string(), "resume".to_string(), run_id.to_string()],
                });
                fail_unknown_status(ctx, profile_id, run_id, &prepared, err)
            }
            Err(err) => handle_submit_error(ctx, profile_id, run_id, &prepared, err),
        };
    }
}

mod error;
mod finish;
mod prepare;
mod reconcile;
mod upload;
mod wait;

use error::*;
use finish::*;
use prepare::*;
use upload::*;
use wait::*;

pub use reconcile::resume_study_run;
pub(super) use reconcile::{
    quiz_submit_unknown, reconcile_running_unknown_quiz, reconcile_waiting_unknown_quiz,
};
