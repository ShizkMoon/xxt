//! quiz 上传记录落盘、失败等待与意图登记。

use super::*;

pub(super) fn upload_record_from_state(record: &QuizUploadedArtifact) -> UploadedArtifactRecord {
    UploadedArtifactRecord {
        owner: record.owner.clone(),
        slot: record.slot,
        kind: record.kind,
        sha256: record.sha256.clone(),
        objectid: record.objectid.clone(),
        embed_digest: record.embed_digest.clone(),
    }
}

pub(super) fn sync_upload_records(state: &mut StudyState, records: &[UploadedArtifactRecord]) {
    if let Some(quiz) = state.quiz.as_mut() {
        quiz.uploaded_artifacts = records
            .iter()
            .map(|record| QuizUploadedArtifact {
                owner: record.owner.clone(),
                slot: record.slot,
                kind: record.kind,
                sha256: record.sha256.clone(),
                objectid: record.objectid.clone(),
                embed_digest: record.embed_digest.clone(),
            })
            .collect();
    }
}

/// 每成功上传一项就落 checkpoint；记录不含本地路径、文件名或答案。
pub(super) fn persist_quiz_uploads(
    ctx: &mut Context,
    run_id: &str,
    owner: &str,
    state: &StudyState,
) -> Result<(), KernelError> {
    let text = state.encode()?;
    let now = ctx.now();
    let tx = ctx.store.begin_immediate()?;
    let run = run_in(&tx, run_id)?
        .ok_or_else(|| KernelError::new(ErrorCode::NotFound, format!("找不到 run：{run_id}")))?;
    if run.state != StoreRunState::Running {
        return Err(KernelError::new(
            ErrorCode::Conflict,
            "study run 当前状态不允许写入附件上传记录",
        ));
    }
    let mut values = RunUpdate::from_run(&run);
    values.checkpoint = &text;
    let changed =
        update_run_if_leased_in(&tx, run_id, StoreRunState::Running, owner, &values, now)?;
    if !changed {
        return Err(KernelError::new(
            ErrorCode::WriteUnknown,
            "测验附件上传记录落库时租约已失效；请用 run resume 只读对账",
        ));
    }
    study_tx::commit(tx)?;
    Ok(())
}

/// 附件上传失败（尚未登记写意图）：回到 waiting(answer) 保留已上传记录，返回原错误。
pub(super) fn wait_after_upload_failure(
    ctx: &mut Context,
    run_id: &str,
    prepared: &PreparedAnswer,
    err: KernelError,
) -> Result<JobStatus, KernelError> {
    if is_lease_lost(&err) {
        return Err(err);
    }
    if is_lease_storage_unavailable(&err) {
        return lease_storage_wait(ctx, run_id, prepared);
    }
    let _ = wait_quiz(
        ctx,
        run_id,
        prepared,
        PauseKind::Answer,
        StudyPhase::QuizWait,
    )?;
    Err(err)
}

/// 附件上传完成后、POST 前才登记写意图，避免上传失败留下不可重试的 failed 意图。
pub(super) fn insert_quiz_intent(
    ctx: &mut Context,
    run_id: &str,
    prepared: &PreparedAnswer,
) -> Result<(), KernelError> {
    let now = ctx.now();
    let tx = ctx.store.begin_immediate()?;
    let run = run_in(&tx, run_id)?
        .ok_or_else(|| KernelError::new(ErrorCode::NotFound, format!("找不到 run：{run_id}")))?;
    study_tx::require_leased(&run, run_id, &prepared.owner, now)?;
    let outcome = crate::kernel::store::write_intents::insert_in(
        &tx,
        &NewWriteIntent {
            profile_id: prepared.profile_id,
            business_key: prepared.business_key.clone(),
            run_id: run_id.to_string(),
            step_key: prepared.step_key.clone(),
            request_digest: prepared.request_digest.clone(),
        },
        now,
    )?;
    if !outcome.created {
        tx.rollback().map_err(study_tx::db_err)?;
        return Err(KernelError::new(
            ErrorCode::Conflict,
            format!("同业务键写意图已存在（{}）", prepared.business_key),
        ));
    }
    study_tx::commit(tx)?;
    Ok(())
}
