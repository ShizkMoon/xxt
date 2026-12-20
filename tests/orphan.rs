//! orphan 检测：纯判定与经端口的修复写（roadmap M4 交付物 8，architecture.md §5.4）。

mod support;

use support::{job_in, MemStore};
use xxt::engine::{find_orphans, recover_orphans, CheckpointStore, JobState};

#[test]
fn find_orphans_returns_running_rows_without_an_owner() {
    let rows = vec![
        job_in(1, JobState::Running),
        job_in(2, JobState::Running),
        job_in(3, JobState::Queued),
        job_in(4, JobState::Running),
    ];

    assert_eq!(find_orphans(&rows, &[2]), vec![1, 4]);
    assert_eq!(find_orphans(&rows, &[1, 2, 4]), Vec::<i64>::new());
}

#[test]
fn recover_orphans_resets_unowned_running_rows_to_queued() {
    let rows = vec![
        job_in(1, JobState::Running),
        job_in(2, JobState::Running),
        job_in(3, JobState::Paused),
    ];
    let store = MemStore::new_for_profile(&rows, 7);

    let recovered = recover_orphans(&store, 7, &[2]).unwrap();

    assert_eq!(recovered, 1);
    assert_eq!(store.resets(), vec![1]);
    assert_eq!(store.get(1).state, JobState::Queued);
    assert_eq!(store.get(2).state, JobState::Running, "活进程持有的行不动");
    assert_eq!(store.get(3).state, JobState::Paused);
    assert!(
        store.transitions().is_empty(),
        "修复写不走状态机，不产生转移流水"
    );
}

#[test]
fn recover_orphans_is_a_no_op_when_every_running_row_is_owned() {
    let rows = vec![job_in(1, JobState::Running), job_in(2, JobState::Running)];
    let store = MemStore::new_for_profile(&rows, 7);

    assert_eq!(recover_orphans(&store, 7, &[1, 2]).unwrap(), 0);
    assert!(store.resets().is_empty());
    assert_eq!(store.get(1).state, JobState::Running);
    assert_eq!(store.get(2).state, JobState::Running);
}

#[test]
fn running_only_returns_rows_of_the_scanned_profile() {
    let rows = vec![job_in(1, JobState::Running), job_in(2, JobState::Running)];
    let store = MemStore::new_for_profile(&rows, 7);

    assert_eq!(store.running(7).unwrap().len(), 2);
    assert!(
        store.running(8).unwrap().is_empty(),
        "别的账号的行不进这次扫描"
    );
}

#[test]
fn reset_orphans_leaves_rows_that_are_not_running_alone() {
    let rows = vec![job_in(1, JobState::Running), job_in(3, JobState::Paused)];
    let store = MemStore::new_for_profile(&rows, 7);

    assert_eq!(store.reset_orphans(&[1, 3]).unwrap(), 1);

    assert_eq!(store.resets(), vec![1]);
    assert_eq!(store.get(1).state, JobState::Queued);
    assert_eq!(store.get(3).state, JobState::Paused, "非 running 的行不动");
}

/// 复位是「这一跳没发生过」的修复，不是失败：连崩 10 次、连复位 10 次，attempts 还是原值。
#[test]
fn recovery_never_bumps_attempts() {
    let mut row = job_in(1, JobState::Running);
    row.attempts = 2;
    let store = MemStore::new_for_profile(&[row], 7);

    for round in 1..=10 {
        assert_eq!(recover_orphans(&store, 7, &[]).unwrap(), 1, "第 {round} 次");
        assert_eq!(store.get(1).state, JobState::Queued);
        assert_eq!(
            store.get(1).attempts,
            2,
            "第 {round} 次复位后 attempts 仍为原值"
        );
        // 模拟下一次崩溃：行又在 running 上躺着。
        store.transition(1, JobState::Running, None).unwrap();
    }

    assert_eq!(store.resets().len(), 10);
    assert_eq!(store.get(1).attempts, 2);
    assert!(
        store
            .transitions()
            .iter()
            .all(|(_, to, _)| *to != JobState::Failed),
        "崩溃与复位都不走 failed，attempts 只由 fail 加"
    );
}
