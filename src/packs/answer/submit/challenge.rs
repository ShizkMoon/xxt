//! 提交中的挑战处理与重规划。

use super::*;

pub(super) async fn handle_challenge(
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
                                "验证码答案形状不符合平台协议要求，未重放旧请求".to_string(),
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
                                            "验证码已通过但重新规划失败，未重放旧请求".to_string(),
                                        ],
                                        now: ctx.now(),
                                    },
                                );
                                return Err(err);
                            }
                        };
                        let mut refreshed = refreshed;
                        if let Some(enc) = outcome.enc.as_deref()
                            && !enc.trim().is_empty()
                        {
                            refreshed.form.set_work_times_enc(enc.trim());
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
                                            "重新校验返回账号异常，未重放旧请求".to_string(),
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
                                            "验证码已通过但重新校验失败，未重放旧请求".to_string(),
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
                                warnings: vec![
                                    "验证码答案未通过平台校验，未重放旧请求".to_string(),
                                ],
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

pub(super) fn solver_answer_text(value: &serde_json::Value) -> Option<String> {
    let text = value.as_str()?.trim();
    if text.is_empty() || text.chars().count() > 8 {
        return None;
    }
    if text.chars().any(char::is_control) {
        return None;
    }
    Some(text.to_string())
}

pub(super) fn create_work_challenge(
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

pub(super) fn release_and_get(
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

pub(super) fn reject_and_get(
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

pub(super) fn complete_challenge(
    ctx: &mut Context,
    challenge_id: &str,
    now: i64,
) -> Result<(), KernelError> {
    let services = crate::services::require_services(ctx)?;
    let secrets = std::sync::Arc::clone(&services.secrets);
    let mut challenges = Challenges::new(&mut ctx.store, &secrets);
    challenges.complete(challenge_id, SOLVER_NAME, now)?;
    Ok(())
}

pub(super) fn current_challenge_for_run(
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
