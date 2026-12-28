//! 文档/阅读任务点推进。

use super::*;

pub(super) async fn advance_task_job(
    ctx: &mut Context,
    run: &RunHandle<'_>,
    state: &mut StudyState,
    options: &StudyOptions,
) -> Result<JobStep, KernelError> {
    let &RunHandle {
        platform,
        profile_id,
        run_id,
        owner,
        lease,
    } = run;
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
        return match recover_from_captcha(ctx, run, state, index, observation, options).await? {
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
pub(super) fn document_node_id(point: &TaskPoint) -> String {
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
pub(super) fn is_job_auth_failure(response: &Response) -> bool {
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
