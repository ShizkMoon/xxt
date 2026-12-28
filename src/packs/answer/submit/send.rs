//! 提交请求发送、挑战后只读回查与上传落盘。

use super::*;

pub(super) async fn send_reserved(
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
pub(super) async fn finish_after_accept_readback(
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

pub(super) fn checkpoint_uploads(run: &Run) -> Result<Vec<UploadedArtifactRecord>, KernelError> {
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

pub(super) fn persist_upload_records(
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
pub(super) async fn prepare_artifact_form(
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

pub(super) fn looks_already_submitted(msg: &str) -> bool {
    ["已提交", "已经提交", "已交", "已完成", "已批阅"]
        .iter()
        .any(|mark| msg.contains(mark))
}
