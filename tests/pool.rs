//! worker 池：并发上限与夹取、每跳重掷间隔、失败退避与达上限转 dead、暂停与中止（D9/D10）。

mod support;

use std::time::Duration;

use support::{cycler, job, quiz_job, FakeClock, HopLog, MemStore, RecordingSink};
use xxt::engine::{
    hop_wait, EngineError, Event, HopOutcome, JobKind, JobState, PauseCause, PausedReason, Pool,
    PoolConfig, RunOutcome,
};

#[test]
fn concurrency_clamps_to_one_and_four() {
    assert_eq!(PoolConfig::default().concurrency(), 2);
    assert_eq!(PoolConfig::new(0).concurrency(), 1);
    assert_eq!(PoolConfig::new(3).concurrency(), 3);
    assert_eq!(PoolConfig::new(9).concurrency(), 4);
}

#[test]
fn pool_keeps_at_most_concurrency_jobs_in_flight() {
    let mut jobs: Vec<_> = (1..=6).map(job).collect();
    let clock = FakeClock::new();
    let store = MemStore::new(&jobs);
    let sink = RecordingSink::new();
    let pool = Pool::new(PoolConfig::new(2), &clock, &store, &sink);

    let mut log = HopLog::default();
    let mut samples = cycler(&[0.5]);
    let mut hop = |row: &xxt::engine::JobRecord| {
        let count = log.record(row.id);
        if count < 2 {
            Ok(HopOutcome::Progress {
                secs: count * 30,
                total: 750,
            })
        } else {
            Ok(HopOutcome::Passed)
        }
    };

    assert_eq!(
        pool.run(&mut jobs, &mut samples, &mut hop).unwrap(),
        RunOutcome::Drained
    );

    assert_eq!(store.max_running(), 2, "同时在飞的 job 数等于并发上限");
    assert_eq!(log.jobs.len(), 12, "6 个 job 各两跳");
    assert!(jobs.iter().all(|row| row.state == JobState::Done));
    assert_eq!(store.get(1).checkpoint_secs, 30);
}

#[test]
fn every_hop_redraws_the_interval_between_thirty_and_ninety_seconds() {
    let mut jobs = vec![job(1)];
    let clock = FakeClock::new();
    let store = MemStore::new(&jobs);
    let sink = RecordingSink::new();
    let pool = Pool::new(PoolConfig::default(), &clock, &store, &sink);

    let draws = std::cell::Cell::new(0usize);
    let mut samples = {
        let draws = &draws;
        move || {
            let value = [0.0, 1.0][draws.get() % 2];
            draws.set(draws.get() + 1);
            value
        }
    };
    let mut hops = 0u32;
    let mut hop = |_: &xxt::engine::JobRecord| {
        hops += 1;
        if hops < 4 {
            Ok(HopOutcome::Progress {
                secs: hops * 30,
                total: 750,
            })
        } else {
            Ok(HopOutcome::Passed)
        }
    };

    assert_eq!(
        pool.run(&mut jobs, &mut samples, &mut hop).unwrap(),
        RunOutcome::Drained
    );

    // 首跳不等，后三跳各掷一次：30s、90s、30s。
    assert_eq!(draws.get(), 3);
    assert_eq!(
        clock.sleeps(),
        vec![
            Duration::from_secs(30),
            Duration::from_secs(120),
            Duration::from_secs(150)
        ]
    );
    let mut previous = Duration::ZERO;
    for wake in clock.sleeps() {
        let interval = wake - previous;
        assert!(
            (Duration::from_secs(30)..=Duration::from_secs(90)).contains(&interval),
            "间隔 {interval:?} 越过 [30,90]s"
        );
        previous = wake;
    }
}

#[test]
fn failed_hop_waits_one_interval_then_requeues_with_attempts_bumped() {
    let mut jobs = vec![job(1)];
    let clock = FakeClock::new();
    let store = MemStore::new(&jobs);
    let sink = RecordingSink::new();
    let pool = Pool::new(PoolConfig::default(), &clock, &store, &sink);

    let mut hops = 0u32;
    let mut samples = cycler(&[0.5]);
    let mut hop = |_: &xxt::engine::JobRecord| {
        hops += 1;
        match hops {
            1 | 2 => Ok(HopOutcome::Failed {
                message: "connection reset".to_string(),
            }),
            _ => Ok(HopOutcome::Passed),
        }
    };

    assert_eq!(
        pool.run(&mut jobs, &mut samples, &mut hop).unwrap(),
        RunOutcome::Drained
    );

    assert_eq!(hops, 3);
    assert_eq!(
        clock.sleeps(),
        vec![Duration::from_secs(60), Duration::from_secs(120)],
        "每次退避是一整个上报间隔"
    );
    assert_eq!(store.get(1).attempts, 2);
    assert_eq!(
        store.last_error(1).as_deref(),
        Some("connection reset"),
        "fail 把最后一跳的错误落库"
    );
    assert_eq!(store.get(1).state, JobState::Done);
    assert_eq!(
        store.transitions(),
        vec![
            (1, JobState::Queued, JobState::Running),
            (1, JobState::Running, JobState::Failed),
            (1, JobState::Failed, JobState::Queued),
            (1, JobState::Queued, JobState::Running),
            (1, JobState::Running, JobState::Failed),
            (1, JobState::Failed, JobState::Queued),
            (1, JobState::Queued, JobState::Running),
            (1, JobState::Running, JobState::Done),
        ]
    );
}

#[test]
fn five_failures_end_in_dead_with_no_further_hop() {
    let mut jobs = vec![job(1)];
    let clock = FakeClock::new();
    let store = MemStore::new(&jobs);
    let sink = RecordingSink::new();
    let pool = Pool::new(PoolConfig::default(), &clock, &store, &sink);

    let mut hops = 0u32;
    let mut samples = cycler(&[0.0]);
    let mut hop = |_: &xxt::engine::JobRecord| {
        hops += 1;
        Ok(HopOutcome::Failed {
            message: "408".to_string(),
        })
    };

    assert_eq!(
        pool.run(&mut jobs, &mut samples, &mut hop).unwrap(),
        RunOutcome::Drained
    );

    assert_eq!(hops, 5);
    assert_eq!(store.get(1).attempts, 5);
    assert_eq!(store.get(1).state, JobState::Dead);
    let transitions = store.transitions();
    assert_eq!(
        transitions.last().copied(),
        Some((1, JobState::Failed, JobState::Dead))
    );
    assert_eq!(
        transitions.len(),
        15,
        "5 次 running + 5 次 failed + 4 次 queued + 1 次 dead，count 不再增长"
    );
}

#[test]
fn captcha_pauses_every_in_flight_job_and_stops_the_pool() {
    let mut jobs: Vec<_> = (1..=3).map(job).collect();
    let clock = FakeClock::new();
    let store = MemStore::new(&jobs);
    let sink = RecordingSink::new();
    let pool = Pool::new(PoolConfig::new(2), &clock, &store, &sink);

    let mut hops = 0u32;
    let mut samples = cycler(&[0.5]);
    let mut hop = |_: &xxt::engine::JobRecord| {
        hops += 1;
        Ok(HopOutcome::Paused(PauseCause::Captcha))
    };

    let outcome = pool.run(&mut jobs, &mut samples, &mut hop).unwrap();

    assert_eq!(
        outcome,
        RunOutcome::AccountPaused(PauseCause::Captcha),
        "调用方靠这个值把 captcha 回放成 exit=3"
    );
    assert_eq!(hops, 1, "命中 9010 后不再发下一跳");
    assert_eq!(store.get(1).state, JobState::Paused);
    assert_eq!(store.get(1).paused_reason, Some(PausedReason::Captcha));
    assert_eq!(store.get(2).state, JobState::Paused);
    assert_eq!(store.get(2).paused_reason, Some(PausedReason::Captcha));
    assert_eq!(
        store.get(3).state,
        JobState::Queued,
        "没认领的行保持 queued"
    );
    assert_eq!(
        sink.events(),
        vec![
            Event::Paused {
                job_id: 1,
                cause: PauseCause::Captcha
            },
            Event::Paused {
                job_id: 2,
                cause: PauseCause::Captcha
            },
        ]
    );
}

#[test]
fn manual_pause_stops_only_that_job() {
    let mut jobs = vec![job(1), job(2)];
    let clock = FakeClock::new();
    let store = MemStore::new(&jobs);
    let sink = RecordingSink::new();
    let pool = Pool::new(PoolConfig::new(2), &clock, &store, &sink);

    let mut log = HopLog::default();
    let mut samples = cycler(&[0.5]);
    let mut hop = |row: &xxt::engine::JobRecord| {
        let count = log.record(row.id);
        if row.id == 1 {
            Ok(HopOutcome::Paused(PauseCause::Manual))
        } else if count < 2 {
            Ok(HopOutcome::Progress {
                secs: 30,
                total: 750,
            })
        } else {
            Ok(HopOutcome::Passed)
        }
    };

    assert_eq!(
        pool.run(&mut jobs, &mut samples, &mut hop).unwrap(),
        RunOutcome::Drained,
        "manual 只停一个 job，池把剩下的跑完"
    );

    assert_eq!(store.get(1).state, JobState::Paused);
    assert_eq!(store.get(1).paused_reason, Some(PausedReason::Manual));
    assert_eq!(store.get(2).state, JobState::Done);
}

#[test]
fn window_pause_stops_only_that_job() {
    let mut jobs = vec![job(1), job(2)];
    let clock = FakeClock::new();
    let store = MemStore::new(&jobs);
    let sink = RecordingSink::new();
    let pool = Pool::new(PoolConfig::new(2), &clock, &store, &sink);

    let mut log = HopLog::default();
    let mut samples = cycler(&[0.5]);
    let mut hop = |row: &xxt::engine::JobRecord| {
        let count = log.record(row.id);
        if row.id == 1 {
            Ok(HopOutcome::Paused(PauseCause::Window))
        } else if count < 2 {
            Ok(HopOutcome::Progress {
                secs: 30,
                total: 750,
            })
        } else {
            Ok(HopOutcome::Passed)
        }
    };

    assert_eq!(
        pool.run(&mut jobs, &mut samples, &mut hop).unwrap(),
        RunOutcome::Drained
    );

    assert_eq!(store.get(1).state, JobState::Paused);
    assert_eq!(store.get(1).paused_reason, Some(PausedReason::Window));
    assert_eq!(
        store.get(2).state,
        JobState::Done,
        "窗口暂停只停本行，别的 job 继续跑完"
    );
    assert_eq!(
        sink.events(),
        vec![
            Event::Paused {
                job_id: 1,
                cause: PauseCause::Window
            },
            Event::Progress {
                job_id: 2,
                secs: 30,
                total: 750
            },
            Event::Passed { job_id: 2 },
        ]
    );
}

/// quiz 任务点没有预载答案：只停这一个 job，同账号另一个 job 继续跑到 done。
#[test]
fn quiz_needing_an_answer_stops_only_that_job() {
    let mut jobs = vec![quiz_job(1), job(2)];
    let clock = FakeClock::new();
    let store = MemStore::new(&jobs);
    let sink = RecordingSink::new();
    let pool = Pool::new(PoolConfig::new(2), &clock, &store, &sink);

    let mut log = HopLog::default();
    let mut samples = cycler(&[0.5]);
    let mut hop = |row: &xxt::engine::JobRecord| {
        log.record(row.id);
        if row.kind == JobKind::Quiz {
            Ok(HopOutcome::NeedsAnswer)
        } else {
            Ok(HopOutcome::Passed)
        }
    };

    assert_eq!(
        pool.run(&mut jobs, &mut samples, &mut hop).unwrap(),
        RunOutcome::Drained,
        "一个 job 等答案，其它 job 继续跑完"
    );

    assert_eq!(store.get(1).state, JobState::Paused);
    assert_eq!(store.get(1).paused_reason, Some(PausedReason::Manual));
    assert_eq!(
        store.get(2).state,
        JobState::Done,
        "同账号另一个 job 跑到 done"
    );
    assert_eq!(log.counts[&1], 1, "等答案的 job 不再被认领");
    assert_eq!(
        sink.events(),
        vec![
            Event::Paused {
                job_id: 1,
                cause: PauseCause::Manual
            },
            Event::Passed { job_id: 2 },
        ]
    );
}

/// 等答案不是账号级结论：RunOutcome 仍是 Drained，退出码 9 由调用方按 job 状态决定。
#[test]
fn quiz_needing_an_answer_leaves_the_run_outcome_drained() {
    let mut jobs = vec![quiz_job(1)];
    let clock = FakeClock::new();
    let store = MemStore::new(&jobs);
    let sink = RecordingSink::new();
    let pool = Pool::new(PoolConfig::default(), &clock, &store, &sink);

    let mut samples = cycler(&[0.5]);
    let mut hop = |_: &xxt::engine::JobRecord| Ok(HopOutcome::NeedsAnswer);

    let outcome = pool.run(&mut jobs, &mut samples, &mut hop).unwrap();

    assert_eq!(outcome, RunOutcome::Drained, "quiz 暂停不改账号级结论");
    assert_eq!(store.get(1).state, JobState::Paused);
    assert_eq!(store.get(1).paused_reason, Some(PausedReason::Manual));
    assert_eq!(store.get(1).attempts, 0, "等答案不记失败");
    assert_eq!(jobs[0].state, JobState::Paused, "调用方从入参行看到停点");
    assert_eq!(jobs[0].attempts, 0);
}

#[test]
fn risk_pauses_every_in_flight_job_and_stops_the_pool() {
    let mut jobs: Vec<_> = (1..=3).map(job).collect();
    let clock = FakeClock::new();
    let store = MemStore::new(&jobs);
    let sink = RecordingSink::new();
    let pool = Pool::new(PoolConfig::new(2), &clock, &store, &sink);

    let mut hops = 0u32;
    let mut samples = cycler(&[0.5]);
    let mut hop = |_: &xxt::engine::JobRecord| {
        hops += 1;
        Ok(HopOutcome::Paused(PauseCause::Risk))
    };

    let outcome = pool.run(&mut jobs, &mut samples, &mut hop).unwrap();

    assert_eq!(outcome, RunOutcome::AccountPaused(PauseCause::Risk));
    assert_eq!(hops, 1, "风控命中后不再发下一跳");
    assert_eq!(store.get(1).state, JobState::Paused);
    // 库里落 manual：`jobs.paused_reason` 的 CHECK 没有 risk，风控真相在 rate_state。
    assert_eq!(store.get(1).paused_reason, Some(PausedReason::Manual));
    assert_eq!(store.get(2).state, JobState::Paused);
    assert_eq!(store.get(2).paused_reason, Some(PausedReason::Manual));
    assert_eq!(
        jobs[0].paused_reason,
        Some(PausedReason::Manual),
        "调用方从入参行看到的也是列值"
    );
    assert_eq!(
        store.get(3).state,
        JobState::Queued,
        "没认领的行保持 queued"
    );
    assert_eq!(
        sink.events(),
        vec![
            Event::Paused {
                job_id: 1,
                cause: PauseCause::Risk
            },
            Event::Paused {
                job_id: 2,
                cause: PauseCause::Risk
            },
        ],
        "事件带运行时原因：库里看不到 risk，流水里看得到"
    );
}

#[test]
fn unconfirmed_stops_after_one_hop_and_publishes_an_error() {
    let mut jobs = vec![job(1)];
    let clock = FakeClock::new();
    let store = MemStore::new(&jobs);
    let sink = RecordingSink::new();
    let pool = Pool::new(PoolConfig::default(), &clock, &store, &sink);

    let mut hops = 0u32;
    let mut samples = cycler(&[0.5]);
    let mut hop = |_: &xxt::engine::JobRecord| {
        hops += 1;
        Ok(HopOutcome::Unconfirmed)
    };

    assert_eq!(
        pool.run(&mut jobs, &mut samples, &mut hop).unwrap(),
        RunOutcome::Drained
    );

    assert_eq!(hops, 1);
    assert_eq!(store.get(1).state, JobState::Unconfirmed);
    assert_eq!(
        sink.events(),
        vec![Event::Error {
            job_id: Some(1),
            message: "上报后复查仍未通过".to_string()
        }]
    );
}

#[test]
fn hop_error_aborts_and_leaves_the_row_for_orphan_recovery() {
    let mut jobs = vec![job(1)];
    let clock = FakeClock::new();
    let store = MemStore::new_for_profile(&jobs, 7);
    let sink = RecordingSink::new();
    let pool = Pool::new(PoolConfig::default(), &clock, &store, &sink);

    let mut samples = cycler(&[0.5]);
    let mut hop = |_: &xxt::engine::JobRecord| Err(EngineError::Store("连接被重置".to_string()));

    let error = pool.run(&mut jobs, &mut samples, &mut hop).unwrap_err();

    assert!(matches!(error, EngineError::Store(_)));
    assert_eq!(
        store.get(1).state,
        JobState::Running,
        "中止时行留在 running"
    );
    assert!(matches!(
        sink.events().as_slice(),
        [Event::Error { job_id: None, .. }]
    ));

    assert_eq!(xxt::engine::recover_orphans(&store, 7, &[]).unwrap(), 1);
    assert_eq!(store.get(1).state, JobState::Queued);
}

#[test]
fn due_requeue_waits_for_a_free_slot_instead_of_spinning() {
    // 回归：并发 1 时 job1 失败退避到期（30s），但唯一的位被 job2 占着（90s）。
    // 若闹钟把 delayed 的 30s 也算进去，sleep_until 会在已过时刻上空转，整个账号卡死。
    let mut jobs = vec![job(1), job(2)];
    let clock = FakeClock::new();
    let store = MemStore::new(&jobs);
    let sink = RecordingSink::new();
    let pool = Pool::new(PoolConfig::new(1), &clock, &store, &sink);

    let mut log = HopLog::default();
    let mut samples = cycler(&[0.0, 1.0]);
    let mut hop = |row: &xxt::engine::JobRecord| {
        let count = log.record(row.id);
        match (row.id, count) {
            (1, 1) => Ok(HopOutcome::Failed {
                message: "408".to_string(),
            }),
            (2, 1) => Ok(HopOutcome::Progress {
                secs: 30,
                total: 750,
            }),
            _ => Ok(HopOutcome::Passed),
        }
    };

    assert_eq!(
        pool.run(&mut jobs, &mut samples, &mut hop).unwrap(),
        RunOutcome::Drained
    );

    assert!(
        jobs.iter().all(|row| row.state == JobState::Done),
        "退避的行最终要回到 running 并跑完"
    );
    assert_eq!(store.get(1).attempts, 1);
    assert_eq!(
        clock.sleeps(),
        vec![Duration::from_secs(90)],
        "满员时只等占位者的下一跳，不为 delayed 的 30s 设闹钟"
    );
}

#[test]
fn hop_wait_clamps_samples_outside_the_unit_interval() {
    assert_eq!(hop_wait(0.0), Duration::from_secs(30));
    assert_eq!(hop_wait(0.5), Duration::from_secs(60));
    assert_eq!(hop_wait(1.0), Duration::from_secs(90));
    assert_eq!(hop_wait(2.0), Duration::from_secs(90), "采样越上界夹到 90s");
    assert_eq!(hop_wait(-1.0), Duration::from_secs(30), "负数夹到 30s");
}
