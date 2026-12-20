//! 10 条合法边逐条、3 条非法边、两条恢复边与矩阵完备性（architecture.md §5.3、§9.2，D7）。

use xxt::engine::{
    after_failure, EngineError, JobState, PauseCause, PausedReason, TransitionCause, MAX_ATTEMPTS,
};

/// 每条边的触发因。矩阵里需要原因的边只有三处：running → paused 与两条 paused → queued。
fn cause_for(from: JobState, to: JobState) -> Option<TransitionCause> {
    match (from, to) {
        (JobState::Running, JobState::Paused) => Some(TransitionCause::Pause(PauseCause::Manual)),
        (JobState::Paused, JobState::Queued) => Some(TransitionCause::ManualRelease),
        _ => None,
    }
}

fn assert_legal(from: JobState, to: JobState, cause: Option<TransitionCause>) {
    assert_eq!(
        from.transition(to, cause).unwrap(),
        to,
        "{from} → {to} 应当是合法边"
    );
    assert!(
        from.can_transition_to(to),
        "{from} → {to} 应当在 LEGAL_EDGES 里"
    );
}

fn assert_illegal(from: JobState, to: JobState, cause: Option<TransitionCause>) {
    assert!(
        matches!(
            from.transition(to, cause),
            Err(EngineError::IllegalTransition {
                from: actual_from,
                to: actual_to,
            }) if actual_from == from && actual_to == to
        ),
        "{from} → {to} 应当返回 IllegalTransition"
    );
    assert!(
        !from.can_transition_to(to),
        "{from} → {to} 不应当在 LEGAL_EDGES 里"
    );
}

#[test]
fn queued_to_running_is_legal() {
    assert_legal(JobState::Queued, JobState::Running, None);
}

#[test]
fn queued_to_skipped_is_legal() {
    assert_legal(JobState::Queued, JobState::Skipped, None);
}

#[test]
fn running_to_paused_is_legal() {
    assert_legal(
        JobState::Running,
        JobState::Paused,
        cause_for(JobState::Running, JobState::Paused),
    );
}

#[test]
fn running_to_unconfirmed_is_legal() {
    assert_legal(JobState::Running, JobState::Unconfirmed, None);
}

#[test]
fn running_to_done_is_legal() {
    assert_legal(JobState::Running, JobState::Done, None);
}

#[test]
fn running_to_failed_is_legal() {
    assert_legal(JobState::Running, JobState::Failed, None);
}

/// quiz 任务点没有预载答案：running → paused(manual)。
#[test]
fn quiz_without_an_answer_pauses_the_job_with_manual() {
    let cause = TransitionCause::Pause(PauseCause::Manual);

    assert_eq!(
        JobState::Running
            .transition(JobState::Paused, Some(cause))
            .unwrap(),
        JobState::Paused
    );
    assert_eq!(
        cause.paused_reason(),
        Some(PausedReason::Manual),
        "落库的 paused_reason 是 manual，等外部答案不新增原因值"
    );
}

#[test]
fn unconfirmed_to_queued_is_legal() {
    assert_legal(JobState::Unconfirmed, JobState::Queued, None);
}

#[test]
fn failed_to_queued_is_legal() {
    assert_legal(JobState::Failed, JobState::Queued, None);
}

#[test]
fn failed_to_dead_is_legal() {
    assert_legal(JobState::Failed, JobState::Dead, None);
}

/// paused → queued 的第一条边：`study answer` 写入答案后恢复。
#[test]
fn paused_to_queued_after_writing_an_answer_is_legal() {
    let cause = Some(TransitionCause::AnswerWritten);

    assert_eq!(
        JobState::Paused
            .transition(JobState::Queued, cause)
            .unwrap(),
        JobState::Queued
    );
    assert_eq!(
        cause.and_then(|cause| cause.paused_reason()),
        None,
        "恢复边把 paused_reason 清空"
    );
    assert!(
        JobState::Paused.can_transition_to(JobState::Queued),
        "两条恢复边在 LEGAL_EDGES 里只占一对 (from, to)"
    );
}

/// paused → queued 的第二条边：`study resume` 人工解除，不带新答案。
#[test]
fn paused_to_queued_after_manual_release_is_legal() {
    assert_eq!(
        JobState::Paused
            .transition(JobState::Queued, Some(TransitionCause::ManualRelease))
            .unwrap(),
        JobState::Queued
    );
}

/// 恢复边需要触发因：不给原因就不是合法转移，否则两条边会退化成一个带参数的边。
#[test]
fn paused_to_queued_without_a_cause_is_illegal() {
    assert!(matches!(
        JobState::Paused.transition(JobState::Queued, None),
        Err(EngineError::IllegalTransition { .. })
    ));
    assert!(matches!(
        JobState::Paused.transition(
            JobState::Queued,
            Some(TransitionCause::Pause(PauseCause::Manual))
        ),
        Err(EngineError::IllegalTransition { .. })
    ));
}

/// 反例：paused(manual) → done 是非法边，等答案的 job 不能直接落终态。
#[test]
fn paused_to_done_is_illegal() {
    assert!(matches!(
        JobState::Paused.transition(JobState::Done, None),
        Err(EngineError::IllegalTransition {
            from: JobState::Paused,
            to: JobState::Done,
        })
    ));
    assert!(!JobState::Paused.can_transition_to(JobState::Done));
}

#[test]
fn paused_to_running_is_illegal() {
    assert_illegal(JobState::Paused, JobState::Running, None);
}

#[test]
fn unconfirmed_to_running_is_illegal() {
    assert_illegal(JobState::Unconfirmed, JobState::Running, None);
}

#[test]
fn terminal_states_have_no_outgoing_edges() {
    for from in [JobState::Done, JobState::Dead, JobState::Skipped] {
        for to in JobState::ALL {
            assert_illegal(from, to, cause_for(from, to));
        }
    }
}

#[test]
fn legal_edge_set_is_exactly_the_matrix() {
    assert_eq!(JobState::LEGAL_EDGES.len(), 10);
    for from in JobState::ALL {
        for to in JobState::ALL {
            let expected = JobState::LEGAL_EDGES.contains(&(from, to));
            assert_eq!(
                from.transition(to, cause_for(from, to)).is_ok(),
                expected,
                "{from} → {to} 与 LEGAL_EDGES 不一致"
            );
        }
        // 自环也不在矩阵里：重复写同一状态说明调用方逻辑出错。
        assert_illegal(from, from, None);
    }
}

#[test]
fn failure_below_the_cap_requeues_and_at_the_cap_dies() {
    for attempts in 1..MAX_ATTEMPTS {
        assert_eq!(
            after_failure(attempts),
            JobState::Queued,
            "attempts={attempts}"
        );
    }
    assert_eq!(after_failure(MAX_ATTEMPTS), JobState::Dead);
    assert_eq!(after_failure(MAX_ATTEMPTS + 7), JobState::Dead);
}
