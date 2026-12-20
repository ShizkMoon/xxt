//! A6 P1-1 的证据：`risk` 暂停不可能进 `jobs.paused_reason`。
//!
//! 三层，从类型到真库：
//!
//! 1. 类型层：`PauseCause` 是运行时原因（四值，含 `risk`），`PausedReason` 是列值（三值）。
//!    后者的 `ALL`/`as_str`/serde 全按三个字面量穷尽，没有一条路径能产出 `"risk"`。
//! 2. 映射层：`PauseCause::persisted` 把四个运行时原因全射进列值，`risk` 落 `manual`，
//!    与 v5 迁移改写旧 `risk` 行同口径（`src/store/schema.rs:200`）。
//! 3. 存储层：用 §13.1 的 jobs DDL 建内存库，把交出的每个值插进去，三个字面量都过，
//!    `'risk'` 被 CHECK 拒。

use rusqlite::Connection;
use xxt::engine::{JobKind, JobRecord, JobState, PauseCause, PausedReason, TransitionCause};

/// `jobs.paused_reason` 的列定义，逐字取自 `src/store/schema.rs:188`（v5 的目标 DDL；
/// `docs/design/architecture.md:1290` 是同一行）。根 package 侧 `tests/store_migrate.rs:230`
/// 从迁移后的库读出这一列的允许集合，两边对得上才算一致。
const PAUSED_REASON_COLUMN: &str =
    "paused_reason TEXT CHECK (paused_reason IN ('captcha','manual','window'))";

/// 只带 `state` 与 `paused_reason` 两列的 jobs 替身，CHECK 与真表逐字相同。
fn jobs_table() -> Connection {
    let conn = Connection::open_in_memory().expect("内存库");
    conn.execute_batch(&format!(
        "CREATE TABLE jobs (
            id     INTEGER PRIMARY KEY,
            state  TEXT NOT NULL CHECK (state IN ('queued','running','paused','unconfirmed',
                                                  'done','failed','dead','skipped')),
            {PAUSED_REASON_COLUMN}
        );"
    ))
    .expect("建表");
    conn
}

fn insert(conn: &Connection, state: &str, reason: Option<&str>) -> rusqlite::Result<usize> {
    conn.execute(
        "INSERT INTO jobs (state, paused_reason) VALUES (?1, ?2)",
        rusqlite::params![state, reason],
    )
}

#[test]
fn paused_reason_column_accepts_exactly_the_three_literals() {
    assert_eq!(
        PausedReason::ALL.map(PausedReason::as_str),
        ["captcha", "manual", "window"],
        "列值集合与 src/store/schema.rs:188 的 CHECK 逐字一致"
    );

    let conn = jobs_table();
    for reason in PausedReason::ALL {
        insert(&conn, "paused", Some(reason.as_str()))
            .unwrap_or_else(|error| panic!("{reason:?} 应当过 CHECK：{error}"));
        assert_eq!(
            PausedReason::parse(reason.as_str()),
            Some(reason),
            "写出去的字面量读得回来"
        );
    }

    let rejected = insert(&conn, "paused", Some("risk"));
    let error = rejected.expect_err("risk 不是列值，CHECK 必须拒");
    assert!(
        error.to_string().contains("CHECK constraint failed"),
        "拒得掉的是这一列的 CHECK，不是别的约束：{error}"
    );
    assert_eq!(
        PausedReason::parse("risk"),
        None,
        "读回 risk 说明库被外部改过，交给调用方报 Store 错，不猜原因"
    );
}

#[test]
fn every_runtime_cause_maps_to_a_column_value() {
    assert_eq!(PauseCause::ALL.len(), 4, "运行时比列值多出的那个就是 risk");

    let conn = jobs_table();
    for cause in PauseCause::ALL {
        let reason = cause.persisted();
        assert!(
            PausedReason::ALL.contains(&reason),
            "{cause:?} 映射到了列外值 {reason:?}"
        );
        insert(&conn, "paused", Some(reason.as_str()))
            .unwrap_or_else(|error| panic!("{cause:?} → {reason:?} 应当过 CHECK：{error}"));
    }

    assert_eq!(PauseCause::Captcha.persisted(), PausedReason::Captcha);
    assert_eq!(PauseCause::Manual.persisted(), PausedReason::Manual);
    assert_eq!(PauseCause::Window.persisted(), PausedReason::Window);
    assert_eq!(
        PauseCause::Risk.persisted(),
        PausedReason::Manual,
        "9010 的账号级暂停在行上只表示「等人处理」，退避与解除在 rate_state"
    );
}

/// 端口交出去的就是能落库的值：B7 把 `paused_reason()` 的返回值绑进 UPDATE 即可。
#[test]
fn transition_cause_hands_the_store_a_value_the_check_accepts() {
    let conn = jobs_table();
    for cause in PauseCause::ALL {
        let reason = TransitionCause::Pause(cause)
            .paused_reason()
            .expect("running → paused 一定有可落库的原因");
        insert(&conn, "paused", Some(reason.as_str()))
            .unwrap_or_else(|error| panic!("{cause:?} 的端口值被 CHECK 拒：{error}"));
    }

    assert_eq!(
        TransitionCause::Pause(PauseCause::Risk).paused_reason(),
        Some(PausedReason::Manual)
    );
    assert_eq!(
        TransitionCause::ManualRelease.paused_reason(),
        None,
        "恢复边清空这一列"
    );
    insert(&conn, "queued", None).expect("非 paused 行是 NULL");
}

/// 一行风险暂停经由 `JobRecord` 走 JSON（checkpoint 的形状）也只有列值。
#[test]
fn risk_pause_serializes_as_a_column_value() {
    let record = JobRecord {
        id: 1,
        course_id: "course-1".to_string(),
        course_name: "高等数学".to_string(),
        knowledge_id: "knowledge-1".to_string(),
        jobid: "jobid-1".to_string(),
        kind: JobKind::Video,
        state: JobState::Paused,
        paused_reason: Some(PauseCause::Risk.persisted()),
        checkpoint_secs: 30,
        attempts: 0,
    };

    let json = serde_json::to_string(&record).expect("JobRecord 可序列化");

    assert!(
        json.contains("\"paused_reason\":\"manual\""),
        "风险暂停落 manual：{json}"
    );
    assert!(!json.contains("risk"), "JSON 里不出现 risk：{json}");
    assert_eq!(
        serde_json::from_str::<JobRecord>(&json).expect("读得回来"),
        record
    );
}
