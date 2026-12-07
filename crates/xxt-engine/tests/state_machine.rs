//! 10 条合法边逐条、3 条非法边、矩阵完备性（architecture.md §5.3，D7）。

use xxt_engine::{after_failure, EngineError, JobState, MAX_ATTEMPTS};

fn assert_legal(from: JobState, to: JobState) {
    assert_eq!(
        from.transition(to).unwrap(),
        to,
        "{from} → {to} 应当是合法边"
    );
    assert!(
        from.can_transition_to(to),
        "{from} → {to} 应当在 LEGAL_EDGES 里"
    );
}

fn assert_illegal(from: JobState, to: JobState) {
    assert!(
        matches!(
            from.transition(to),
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
    assert_legal(JobState::Queued, JobState::Running);
}

#[test]
fn queued_to_skipped_is_legal() {
    assert_legal(JobState::Queued, JobState::Skipped);
}

#[test]
fn running_to_paused_is_legal() {
    assert_legal(JobState::Running, JobState::Paused);
}

#[test]
fn running_to_unconfirmed_is_legal() {
    assert_legal(JobState::Running, JobState::Unconfirmed);
}

#[test]
fn running_to_done_is_legal() {
    assert_legal(JobState::Running, JobState::Done);
}

#[test]
fn running_to_failed_is_legal() {
    assert_legal(JobState::Running, JobState::Failed);
}

#[test]
fn paused_to_queued_is_legal() {
    assert_legal(JobState::Paused, JobState::Queued);
}

#[test]
fn unconfirmed_to_queued_is_legal() {
    assert_legal(JobState::Unconfirmed, JobState::Queued);
}

#[test]
fn failed_to_queued_is_legal() {
    assert_legal(JobState::Failed, JobState::Queued);
}

#[test]
fn failed_to_dead_is_legal() {
    assert_legal(JobState::Failed, JobState::Dead);
}

#[test]
fn paused_to_running_is_illegal() {
    assert_illegal(JobState::Paused, JobState::Running);
}

#[test]
fn unconfirmed_to_running_is_illegal() {
    assert_illegal(JobState::Unconfirmed, JobState::Running);
}

#[test]
fn terminal_states_have_no_outgoing_edges() {
    for from in [JobState::Done, JobState::Dead, JobState::Skipped] {
        for to in JobState::ALL {
            assert_illegal(from, to);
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
                from.transition(to).is_ok(),
                expected,
                "{from} → {to} 与 LEGAL_EDGES 不一致"
            );
        }
        // 自环也不在矩阵里：重复写同一状态说明调用方逻辑出错。
        assert_illegal(from, from);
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
