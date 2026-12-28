//! quiz 任务点推进与地址构造。

use super::*;

pub(super) async fn advance_quiz(
    ctx: &mut Context,
    run: &RunHandle<'_>,
    state: &mut StudyState,
) -> Result<QuizStep, KernelError> {
    let &RunHandle {
        platform,
        profile_id,
        run_id,
        owner,
        lease,
    } = run;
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
    let services = crate::services::require_services(ctx)?;
    let secrets = Arc::clone(&services.secrets);
    let spec = tx::WaitRun::new(run_id, owner, &checkpoint, PauseKind::Answer, now)
        .with_events(&extra_events);
    tx::wait_run(&mut ctx.store, &ctx.config.notify, &secrets, spec)?;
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

pub(super) fn contract_role(role: crate::proto::model::AssetRole) -> AssetRole {
    match role {
        crate::proto::model::AssetRole::StemImage => AssetRole::StemImage,
        crate::proto::model::AssetRole::OptionImage => AssetRole::OptionImage,
        crate::proto::model::AssetRole::Audio => AssetRole::Audio,
        crate::proto::model::AssetRole::Attachment => AssetRole::Attachment,
    }
}
