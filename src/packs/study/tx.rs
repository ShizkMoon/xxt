//! study 的写事务辅助：状态迁移与事件同事务、写意图账本查询。
//!
//! 内核 `Runs` 已覆盖普通迁移；这里只补两件它没有提供的能力：
//! 1. `waiting` 迁移同时带 `result`（文档/阅读阻断说明）与额外事件（`question.unsupported`）；
//! 2. 在调用方已开启的 `BEGIN IMMEDIATE` 事务里读写 `write_intents` / 估计生成号。

use rusqlite::{params, Connection};
use serde_json::Value;
use xxt_core::contract::v2::events::WaitingCause;
use xxt_core::contract::v2::PauseKind;

use crate::kernel::config::NotifyConfig;
use crate::kernel::error::KernelError;
use crate::kernel::events::{append_in_tx, EventPayload};
use crate::kernel::runs::has_valid_lease;
use crate::kernel::store::runs::{run_in, update_run_if_leased_in, RunUpdate};
use crate::kernel::store::{Run, RunState, Store, WaitingReason, WriteIntentState};
use xxt_core::contract::v2::events::RunWaitingData;

pub(crate) fn db_err(err: rusqlite::Error) -> KernelError {
    KernelError::internal(format!("数据库错误：{err}"))
}

pub(crate) fn reason_to_store(reason: PauseKind) -> WaitingReason {
    match reason {
        PauseKind::Answer => WaitingReason::Answer,
        PauseKind::Captcha => WaitingReason::Captcha,
        PauseKind::Rate => WaitingReason::Rate,
        PauseKind::Window => WaitingReason::Window,
        PauseKind::Manual => WaitingReason::Manual,
        PauseKind::Auth => WaitingReason::Auth,
    }
}

/// `running -> waiting`：在单个 `BEGIN IMMEDIATE` 事务里更新 run（可选 result）、清租约、
/// 追加 `run.waiting` 与额外事件。调用方必须持有有效租约。
#[allow(clippy::too_many_arguments)]
pub(crate) fn wait_run(
    store: &mut Store,
    notify: &NotifyConfig,
    run_id: &str,
    owner: &str,
    checkpoint: &str,
    reason: PauseKind,
    not_before: Option<i64>,
    result: Option<&str>,
    cause: Option<WaitingCause>,
    extra_events: &[EventPayload],
    now: i64,
) -> Result<Run, KernelError> {
    crate::kernel::runs::validate_checkpoint(checkpoint)?;
    let tx = store.begin_immediate()?;
    let run = run_in(&tx, run_id)?.ok_or_else(|| KernelError::internal("找不到 run"))?;
    if run.state != RunState::Running {
        return Err(KernelError::new(
            crate::kernel::error::ErrorCode::Conflict,
            format!(
                "run {run_id} 当前状态 {} 不能进入 waiting",
                run.state.as_str()
            ),
        ));
    }
    if !has_valid_lease(&run, owner, now) {
        return Err(KernelError::new(
            crate::kernel::error::ErrorCode::Conflict,
            format!("run {run_id} 的租约已失效"),
        ));
    }
    let mut values = RunUpdate::from_run(&run);
    values.state = RunState::Waiting;
    values.waiting_reason = Some(reason_to_store(reason));
    values.not_before = not_before;
    values.checkpoint = checkpoint;
    values.result = result;
    values.lease_owner = None;
    values.lease_until = None;
    let changed = update_run_if_leased_in(&tx, run_id, RunState::Running, owner, &values, now)?;
    if !changed {
        return Err(KernelError::new(
            crate::kernel::error::ErrorCode::Conflict,
            format!("run {run_id} 的租约已失效"),
        ));
    }
    let waiting = EventPayload::RunWaiting(RunWaitingData { reason, cause });
    append_in_tx(&tx, run.profile_id, Some(run_id), &waiting, notify, now)?;
    for payload in extra_events {
        append_in_tx(&tx, run.profile_id, Some(run_id), payload, notify, now)?;
    }
    let updated = run_in(&tx, run_id)?.ok_or_else(|| KernelError::internal("找不到 run"))?;
    tx.commit().map_err(db_err)?;
    crate::kernel::events::notify_event_written();
    Ok(updated)
}

/// 在已开启的事务里迁移写意图状态：`intent` 可迁到任意结论；`unknown` 经只读回查后
/// 可落到 `confirmed` / `failed`。
///
/// 已是同一状态视为幂等；其余已定案状态返回冲突，不覆盖既有结论。
pub(crate) fn resolve_intent_in_tx(
    conn: &Connection,
    profile_id: i64,
    business_key: &str,
    state: WriteIntentState,
    response_ref: Option<&str>,
    now: i64,
) -> Result<(), KernelError> {
    let current: Option<String> = conn
        .query_row(
            "SELECT state FROM write_intents WHERE profile_id = ?1 AND business_key = ?2",
            params![profile_id, business_key],
            |row| row.get(0),
        )
        .map(Some)
        .or_else(|err| match err {
            rusqlite::Error::QueryReturnedNoRows => Ok(None),
            other => Err(db_err(other)),
        })?;
    let Some(current) = current else {
        return Err(KernelError::new(
            crate::kernel::error::ErrorCode::Conflict,
            format!("写意图不存在：{business_key}"),
        ));
    };
    let parsed = WriteIntentState::parse(&current)
        .ok_or_else(|| KernelError::internal(format!("写意图状态无法识别：{current}")))?;
    if parsed == state {
        return Ok(());
    }
    let allowed = parsed == WriteIntentState::Intent
        || (parsed == WriteIntentState::Unknown
            && matches!(
                state,
                WriteIntentState::Confirmed | WriteIntentState::Failed
            ));
    if !allowed {
        return Err(KernelError::new(
            crate::kernel::error::ErrorCode::Conflict,
            format!(
                "写意图 {business_key} 已处于 {}，不能改为 {}",
                parsed.as_str(),
                state.as_str()
            ),
        ));
    }
    let confirmed_at = (state == WriteIntentState::Confirmed).then_some(now);
    conn.execute(
        "UPDATE write_intents SET state = ?3, response_ref = ?4, confirmed_at = ?5
         WHERE profile_id = ?1 AND business_key = ?2 AND state IN ('intent', 'unknown')",
        params![profile_id, business_key, state, response_ref, confirmed_at],
    )
    .map_err(db_err)?;
    Ok(())
}

/// `write_intents` 中该前缀（`study:<course>:<key>:`）的全部行，按 gen 数值升序。
pub(crate) fn prefix_intents_in_tx(
    conn: &Connection,
    profile_id: i64,
    prefix: &str,
) -> Result<Vec<(u32, String, WriteIntentState, String)>, KernelError> {
    let escaped = format!(
        "{}%",
        prefix
            .replace('\\', "\\\\")
            .replace('%', "\\%")
            .replace('_', "\\_")
    );
    let mut statement = conn
        .prepare(
            "SELECT business_key, state, request_digest FROM write_intents
             WHERE profile_id = ?1 AND business_key LIKE ?2 ESCAPE '\\'",
        )
        .map_err(db_err)?;
    let rows = statement
        .query_map(params![profile_id, escaped], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
            ))
        })
        .map_err(db_err)?;
    let mut out = Vec::new();
    for row in rows {
        let (key, state, digest) = row.map_err(db_err)?;
        let Some(gen) = crate::packs::study::state::parse_gen(&key) else {
            continue;
        };
        let state = WriteIntentState::parse(&state)
            .ok_or_else(|| KernelError::internal("写意图状态无法识别"))?;
        out.push((gen, key, state, digest));
    }
    out.sort_by_key(|(gen, _, _, _)| *gen);
    Ok(out)
}

/// 事务内的 profile 最新事件游标（无事件为 0）。
pub(crate) fn latest_seq_in_tx(conn: &Connection, profile_id: i64) -> Result<i64, KernelError> {
    let seq: i64 = conn
        .query_row(
            "SELECT COALESCE(MAX(seq), 0) FROM events WHERE profile_id = ?1",
            params![profile_id],
            |row| row.get(0),
        )
        .map_err(db_err)?;
    Ok(seq)
}

/// 把阻断说明序列化成 `runs.result` 的 JSON 字符串。
pub(crate) fn result_json(value: &Value) -> Result<String, KernelError> {
    serde_json::to_string(value)
        .map_err(|err| KernelError::internal(format!("result 序列化失败：{err}")))
}
