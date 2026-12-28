//! 写意图对账、恢复与只读回查入口。

use super::*;

/// 对已存在的写意图做只读处理：confirmed 直接返回原结果；其它状态不发写请求。
pub(crate) async fn reconcile_existing_intent(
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

pub(super) fn stored_result_if_confirmed(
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

pub(super) fn prepared_from_checkpoint(run: &Run) -> Result<Prepared, KernelError> {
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

pub(super) fn checkpoint_course(run: &Run) -> Option<String> {
    let checkpoint = checkpoint_fields(run).ok()?;
    checkpoint
        .get("course")
        .and_then(|value| value.as_str())
        .map(str::to_owned)
}

pub(super) fn checkpoint_fields(
    run: &Run,
) -> Result<serde_json::Map<String, serde_json::Value>, KernelError> {
    let value: serde_json::Value = serde_json::from_str(&run.checkpoint).map_err(|err| {
        KernelError::new(ErrorCode::Internal, format!("checkpoint 无法解析：{err}"))
    })?;
    value
        .as_object()
        .cloned()
        .ok_or_else(|| KernelError::new(ErrorCode::Internal, "checkpoint 不是 JSON 对象"))
}

pub(super) async fn reconcile_known_intent(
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

pub(super) fn confirm_reconciled(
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

pub(super) fn unknown_reconciled(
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
