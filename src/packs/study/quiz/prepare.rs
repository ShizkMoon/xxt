//! quiz 提交前校验、答案组装与 generation 分配。

use super::*;

pub(super) fn prepare_answer(
    ctx: &mut Context,
    profile_id: i64,
    run_id: &str,
    answers: &AnswerSet,
    claim_token: Option<&str>,
) -> Result<PreparedAnswer, KernelError> {
    let now = ctx.now();
    let tx = ctx.store.begin_immediate()?;
    let run = run_for_profile_in(&tx, profile_id, run_id)?
        .ok_or_else(|| KernelError::new(ErrorCode::NotFound, format!("找不到 run：{run_id}")))?;
    if run.kind != RunKind::Study {
        return Err(KernelError::invalid_args(format!(
            "run {run_id} 不是 study 类型"
        )));
    }
    let mut state = StudyState::decode(&run.checkpoint)?;
    let cas = Cas::new(ctx.temp.clone());
    let access = ArtifactAccess::new(ctx, profile_id);
    state.migrate_legacy_quiz(&cas, profile_id)?;
    let index = state.current;
    let point = state
        .task_points
        .get(index)
        .cloned()
        .ok_or_else(|| KernelError::new(ErrorCode::Conflict, "run 没有当前任务点"))?;
    if point.kind != TaskKind::Quiz {
        return Err(KernelError::new(
            ErrorCode::Conflict,
            format!("当前任务点 {} 不是 quiz", point.key),
        ));
    }
    let quiz = state
        .quiz
        .clone()
        .filter(|quiz| quiz.task_point_key == point.key)
        .ok_or_else(|| KernelError::new(ErrorCode::Conflict, "quiz 尚未物化题目集"))?;

    match run.state {
        StoreRunState::Waiting => {
            if run.waiting_reason != Some(WaitingReason::Answer) {
                return Err(KernelError::new(
                    ErrorCode::Conflict,
                    format!(
                        "run {run_id} 当前状态 waiting({})，不是 waiting(answer)",
                        run.waiting_reason
                            .map(|reason| reason.as_str())
                            .unwrap_or("unknown")
                    ),
                ));
            }
            if let Some(token) = claim_token {
                let expected = format!(
                    "claim:{}",
                    crate::kernel::runs::sha256_hex(token.as_bytes())
                );
                let valid = run.lease_owner.as_deref() == Some(expected.as_str())
                    && run.lease_until.is_some_and(|until| until > now);
                if !valid {
                    return Err(KernelError::new(
                        ErrorCode::ClaimExpired,
                        "认领令牌已过期或与当前租约不匹配",
                    ));
                }
            } else if has_valid_claim(&run, now) {
                return Err(KernelError::new(
                    ErrorCode::ClaimHeld,
                    "该 run 已被其他调用有效认领",
                ));
            } else if run.lease_owner.is_some() && run.lease_until.is_some_and(|until| until > now)
            {
                return Err(KernelError::new(
                    ErrorCode::RunBusy,
                    format!("run {run_id} 正在被 worker 处理"),
                ));
            }
        }
        StoreRunState::Running => {
            if has_valid_lease(&run, &run.lease_owner.clone().unwrap_or_default(), now) {
                return Err(KernelError::new(
                    ErrorCode::RunBusy,
                    format!("run {run_id} 正在被 worker 处理"),
                ));
            }
            return Err(KernelError::new(
                ErrorCode::Conflict,
                format!("run {run_id} 处于 running 且租约已过期，先运行 xxt run resume {run_id}"),
            )
            .with_next(NextStep::Command {
                command: vec!["run".to_string(), "resume".to_string(), run_id.to_string()],
            }));
        }
        other => {
            return Err(KernelError::new(
                ErrorCode::Conflict,
                format!("run {run_id} 当前状态 {} 不能接收答案", other.as_str()),
            ));
        }
    }

    let question_set = quiz.question_set(&cas, profile_id)?;
    let validated = access
        .validate(&question_set, answers)
        .map_err(answer_error)?;
    let set_digest = question_set_digest(&question_set);
    let prefix = business_key_prefix(&state.course.course_id, &quiz.task_point_key);
    let existing = study_tx::prefix_intents_in_tx(&tx, profile_id, &prefix)?;
    let generation = allocate_generation(&existing, run_id)?;
    let key = business_key(&state.course.course_id, &quiz.task_point_key, generation);
    let digest = request_digest(&set_digest, generation);
    let owner = format!(
        "study-answer:{}",
        crate::packs::study::state::random_token_hex()
    );
    let lease_until = now.saturating_add(WORKER_LEASE_SECS);
    state.phase = StudyPhase::QuizSubmit;
    let checkpoint = state.encode()?;
    let mut values = RunUpdate::from_run(&run);
    values.state = StoreRunState::Running;
    values.waiting_reason = None;
    values.not_before = None;
    values.checkpoint = &checkpoint;
    values.result = None;
    values.lease_owner = Some(&owner);
    values.lease_until = Some(lease_until);
    let changed = crate::kernel::store::runs::update_run_if_state_in(
        &tx,
        run_id,
        StoreRunState::Waiting,
        &values,
        now,
    )?;
    if !changed {
        return Err(KernelError::new(
            ErrorCode::Conflict,
            format!("run {run_id} 状态已变化，重试"),
        ));
    }
    study_tx::commit(tx)?;
    Ok(PreparedAnswer {
        profile_id,
        owner,
        business_key: key,
        request_digest: digest,
        step_key: format!("quiz:{}", quiz.task_point_key),
        state,
        question_set,
        validated,
    })
}

pub(super) fn allocate_generation(
    existing: &[(u32, String, StoreIntentState, String)],
    run_id: &str,
) -> Result<u32, KernelError> {
    let Some((generation, _key, state, _digest)) = existing.last() else {
        return Ok(1);
    };
    match state {
        StoreIntentState::Intent | StoreIntentState::Unknown => Err(KernelError::new(
            ErrorCode::Conflict,
            "上一生成号的写意图仍未确认，先做只读回查，不递增 gen 也不重发旧写",
        )
        .with_next(NextStep::Command {
            command: vec!["run".to_string(), "resume".to_string(), run_id.to_string()],
        })),
        StoreIntentState::Confirmed => Err(KernelError::new(
            ErrorCode::Conflict,
            "该任务点最近一次写已确认，先只读回查，不重复提交",
        )
        .with_details(json!({ "gen": generation }))
        .with_next(NextStep::Command {
            command: vec!["run".to_string(), "resume".to_string(), run_id.to_string()],
        })),
        StoreIntentState::Failed => generation
            .checked_add(1)
            .ok_or_else(|| KernelError::internal("写意图生成号溢出")),
    }
}
