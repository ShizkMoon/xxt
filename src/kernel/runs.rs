//! v2 durable run 状态机（设计 §5.1、§5.7、§5.8、§7.2）：幂等创建、条件迁移、租约、事件与
//! `xxt.job-status/v1` 输出。
//!
//! 本模块只负责 `runs` 行与事件 / outbox 的原子组合；`StudyState` / `SubmitState` /
//! `MaterializeState` 的具体结构由对应 pack 定义并序列化进 checkpoint。所有写路径都在
//! `BEGIN IMMEDIATE` 事务内，状态迁移用条件 `UPDATE`（带 state / owner / 未过期租约条件）
//! 拒绝并发丢更新；状态、checkpoint、事件与 outbox 同成同败。
//!
//! 失败不会留下半事件：事件追加失败时事务回滚到迁移前。`job-status` 的 `events_cursor`
//! 在同一个读事务里取该 profile 的 `MAX(events.seq)`（无事件为 0）。

use rusqlite::params;
use serde_json::Value;
use sha2::{Digest, Sha256};
use xxt_core::contract::v2::events::{RunEventData, RunWaitingData, WaitingCause};
use xxt_core::contract::v2::manifest::PauseKind;
use xxt_core::contract::v2::{
    CheckpointSummary, JobStatus, JobStatusVersion, NextStep, RunKind as ContractRunKind,
    RunState as ContractRunState,
};

use crate::kernel::config::NotifyConfig;
use crate::kernel::error::{ErrorCode, KernelError};
use crate::kernel::events::{append_in_tx, EventError, EventPayload};
use crate::kernel::random_hex;
use crate::kernel::store::runs::{
    acquire_lease_in, find_active_run_in, insert_run_in, release_lease_in, renew_lease_in,
    run_for_profile_in, run_in, update_run_if_leased_in, update_run_if_state_in,
    update_waiting_resume_in, RunUpdate,
};
use crate::kernel::store::{NewRun, Run, RunKind, RunState, Store, StoreError, WaitingReason};

/// worker 租约 TTL（秒）：设计 §5.1 / §5.7。
pub const WORKER_LEASE_SECS: i64 = 15;
/// worker 心跳间隔（秒）：设计 §5.1 / §5.7。
pub const WORKER_HEARTBEAT_SECS: i64 = 5;
/// checkpoint 原始 JSON 文本的有效上限。超限在写入前拒绝。
pub const CHECKPOINT_MAX_BYTES: usize = 1024 * 1024;

/// checkpoint 中禁止出现的键名（大小写不敏感，递归检查）；错误只回显键名，不回显值。
pub const SENSITIVE_CHECKPOINT_KEYS: [&str; 13] = [
    "password",
    "passwd",
    "pwd",
    "cookie",
    "cookies",
    "token",
    "claim_token",
    "secret",
    "answer",
    "answers",
    "options",
    "stem",
    "text",
];

/// `runs` 内核错误。映射到 `KernelError`：参数 400、checkpoint 422、找不到 404、
/// 状态/租约/未到期冲突 409（未到期带 `NextStep::Retry`）。
#[derive(Debug, thiserror::Error)]
pub enum RunError {
    #[error("非法 run 参数：{0}")]
    InvalidInput(String),
    #[error("checkpoint 不合法：{0}")]
    InvalidCheckpoint(String),
    #[error("checkpoint 超过大小上限：{bytes} > {max} 字节")]
    CheckpointTooLarge { bytes: usize, max: usize },
    #[error("找不到 {entity}：{id}")]
    NotFound { entity: &'static str, id: String },
    #[error("run {run_id} 当前状态 {state} 不允许操作 {action}")]
    InvalidTransition {
        run_id: String,
        state: &'static str,
        action: &'static str,
    },
    #[error("run {run_id} 租约已被占用")]
    LeaseHeld {
        run_id: String,
        lease_until: Option<i64>,
    },
    #[error("run {run_id} 租约已失效或持有者不匹配")]
    LeaseLost { run_id: String },
    #[error("run {run_id} 尚未到期：not_before={not_before} now={now}")]
    NotDue {
        run_id: String,
        not_before: i64,
        now: i64,
    },
    #[error("run {run_id} 并发冲突：{detail}")]
    Conflict { run_id: String, detail: String },
    #[error("run {run_id} 存储数据损坏：{detail}")]
    CorruptData { run_id: String, detail: String },
    #[error(transparent)]
    Event(#[from] EventError),
    #[error(transparent)]
    Store(#[from] StoreError),
    #[error(transparent)]
    Sqlite(#[from] rusqlite::Error),
}

impl From<RunError> for KernelError {
    fn from(err: RunError) -> Self {
        match err {
            RunError::InvalidInput(message) => KernelError::new(ErrorCode::InvalidArgs, message),
            RunError::InvalidCheckpoint(message) => {
                KernelError::new(ErrorCode::ValidationFailed, message)
            }
            RunError::CheckpointTooLarge { bytes, max } => KernelError::new(
                ErrorCode::ValidationFailed,
                format!("checkpoint 超过大小上限：{bytes} > {max} 字节"),
            ),
            RunError::NotFound { entity, id } => {
                KernelError::new(ErrorCode::NotFound, format!("找不到 {entity}：{id}"))
            }
            RunError::InvalidTransition {
                run_id,
                state,
                action,
            } => KernelError::new(
                ErrorCode::Conflict,
                format!("run {run_id} 当前状态 {state} 不允许操作 {action}"),
            )
            .with_details(serde_json::json!({
                "run_id": run_id,
                "state": state,
                "action": action,
            })),
            RunError::LeaseHeld {
                run_id,
                lease_until,
            } => KernelError::new(ErrorCode::Conflict, format!("run {run_id} 租约已被占用"))
                .with_details(serde_json::json!({
                    "run_id": run_id,
                    "lease_until": lease_until,
                })),
            RunError::LeaseLost { run_id } => KernelError::new(
                ErrorCode::Conflict,
                format!("run {run_id} 租约已失效或持有者不匹配"),
            )
            .with_details(serde_json::json!({ "run_id": run_id })),
            RunError::NotDue {
                run_id,
                not_before,
                now,
            } => {
                let wait = (not_before - now).max(1);
                let after_s = u32::try_from(wait).unwrap_or(u32::MAX);
                KernelError::new(
                    ErrorCode::Conflict,
                    format!("run {run_id} 尚未到期：not_before={not_before} now={now}"),
                )
                .with_next(NextStep::Retry { after_s })
                .with_details(serde_json::json!({
                    "run_id": run_id,
                    "not_before": not_before,
                    "now": now,
                }))
            }
            RunError::Conflict { run_id, detail } => KernelError::new(
                ErrorCode::Conflict,
                format!("run {run_id} 并发冲突：{detail}"),
            )
            .with_details(serde_json::json!({ "run_id": run_id })),
            RunError::CorruptData { run_id, detail } => {
                KernelError::internal(format!("run {run_id} 存储数据损坏：{detail}"))
            }
            RunError::Event(err) => err.into(),
            RunError::Store(err) => err.into(),
            RunError::Sqlite(err) => KernelError::internal(format!("数据库错误：{err}")),
        }
    }
}

/// 把一行 run（已加载）加事件游标拼成 `xxt.job-status/v1`。checkpoint 只输出字节摘要。
pub fn job_status_from_run(run: &Run, events_cursor: i64) -> Result<JobStatus, RunError> {
    let result = match run.result.as_deref() {
        Some(raw) => {
            Some(
                serde_json::from_str::<Value>(raw).map_err(|err| RunError::CorruptData {
                    run_id: run.id.clone(),
                    detail: format!("result 不是合法 JSON：{err}"),
                })?,
            )
        }
        None => None,
    };
    let attempts = u32::try_from(run.attempts).map_err(|_| RunError::CorruptData {
        run_id: run.id.clone(),
        detail: format!("attempts 超出范围：{}", run.attempts),
    })?;
    let checkpoint_bytes =
        u64::try_from(run.checkpoint.len()).map_err(|_| RunError::CorruptData {
            run_id: run.id.clone(),
            detail: "checkpoint 长度超出范围".to_string(),
        })?;
    Ok(JobStatus {
        schema_version: JobStatusVersion,
        run_id: run.id.clone(),
        kind: to_contract_kind(run.kind),
        state: to_contract_state(run.state),
        waiting_reason: run.waiting_reason.map(to_contract_reason),
        not_before: run.not_before,
        progress: CheckpointSummary {
            bytes: checkpoint_bytes,
        },
        result,
        attempts,
        events_cursor,
        created_at: run.created_at,
        updated_at: run.updated_at,
    })
}

/// 计算规范 JSON：对象键按字典序递归排序、无多余空白，字符串按 JSON 规则转义。
pub fn canonical_json(value: &Value) -> Result<String, RunError> {
    let mut out = String::new();
    write_canonical(value, &mut out)?;
    Ok(out)
}

fn write_canonical(value: &Value, out: &mut String) -> Result<(), RunError> {
    match value {
        Value::Null => out.push_str("null"),
        Value::Bool(true) => out.push_str("true"),
        Value::Bool(false) => out.push_str("false"),
        Value::Number(number) => out.push_str(&number.to_string()),
        Value::String(text) => {
            let encoded = serde_json::to_string(text)
                .map_err(|err| RunError::InvalidInput(format!("无法规范化 JSON 字符串：{err}")))?;
            out.push_str(&encoded);
        }
        Value::Array(items) => {
            out.push('[');
            for (index, item) in items.iter().enumerate() {
                if index > 0 {
                    out.push(',');
                }
                write_canonical(item, out)?;
            }
            out.push(']');
        }
        Value::Object(map) => {
            let mut keys: Vec<&String> = map.keys().collect();
            keys.sort();
            out.push('{');
            for (index, key) in keys.into_iter().enumerate() {
                if index > 0 {
                    out.push(',');
                }
                let encoded = serde_json::to_string(key).map_err(|err| {
                    RunError::InvalidInput(format!("无法规范化 JSON 键名：{err}"))
                })?;
                out.push_str(&encoded);
                out.push(':');
                write_canonical(&map[key], out)?;
            }
            out.push('}');
        }
    }
    Ok(())
}

/// 字节的 sha256 小写 hex。
pub fn sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    let mut out = String::with_capacity(digest.len() * 2);
    for byte in digest {
        use std::fmt::Write as _;
        let _ = write!(out, "{byte:02x}");
    }
    out
}

/// 业务输入的稳定摘要：规范 JSON 的 sha256。调用方传入业务输入（不含答案字节）。
pub fn input_digest(value: &Value) -> Result<String, RunError> {
    Ok(sha256_hex(canonical_json(value)?.as_bytes()))
}

/// 校验 checkpoint 文本：必须是合法 JSON、不超过大小上限、递归不含敏感键。
/// 返回解析后的 JSON 值；错误消息不回显 checkpoint 内容或敏感值。
pub fn validate_checkpoint(raw: &str) -> Result<Value, RunError> {
    if raw.len() > CHECKPOINT_MAX_BYTES {
        return Err(RunError::CheckpointTooLarge {
            bytes: raw.len(),
            max: CHECKPOINT_MAX_BYTES,
        });
    }
    let value: Value = serde_json::from_str(raw)
        .map_err(|err| RunError::InvalidCheckpoint(format!("不是合法 JSON：{err}")))?;
    if let Some(key) = find_sensitive_checkpoint_key(&value) {
        return Err(RunError::InvalidCheckpoint(format!("包含敏感字段 {key:?}")));
    }
    Ok(value)
}

fn find_sensitive_checkpoint_key(value: &Value) -> Option<String> {
    match value {
        Value::Object(map) => {
            for (key, child) in map {
                let lowered = key.to_ascii_lowercase();
                if SENSITIVE_CHECKPOINT_KEYS.contains(&lowered.as_str()) {
                    return Some(key.clone());
                }
                if let Some(found) = find_sensitive_checkpoint_key(child) {
                    return Some(found);
                }
            }
            None
        }
        Value::Array(items) => items.iter().find_map(find_sensitive_checkpoint_key),
        _ => None,
    }
}

/// 显式状态机迁移表（正常路径；`failed(WriteUnknown)` 回查走
/// [`Runs::reconcile_failed_write_unknown`]，不在此表内）。
pub fn can_transition(from: ContractRunState, to: ContractRunState) -> bool {
    use ContractRunState as S;
    matches!(
        (from, to),
        (S::Running, S::Waiting | S::Done | S::Failed | S::Cancelled)
            | (S::Waiting, S::Running | S::Failed | S::Cancelled)
            | (S::Failed, S::Dead)
    )
}

fn to_store_kind(kind: ContractRunKind) -> RunKind {
    match kind {
        ContractRunKind::Study => RunKind::Study,
        ContractRunKind::Submit => RunKind::Submit,
        ContractRunKind::Materialize => RunKind::Materialize,
    }
}

fn to_contract_kind(kind: RunKind) -> ContractRunKind {
    match kind {
        RunKind::Study => ContractRunKind::Study,
        RunKind::Submit => ContractRunKind::Submit,
        RunKind::Materialize => ContractRunKind::Materialize,
    }
}

fn to_store_state(state: ContractRunState) -> RunState {
    match state {
        ContractRunState::Running => RunState::Running,
        ContractRunState::Waiting => RunState::Waiting,
        ContractRunState::Done => RunState::Done,
        ContractRunState::Failed => RunState::Failed,
        ContractRunState::Dead => RunState::Dead,
        ContractRunState::Cancelled => RunState::Cancelled,
    }
}

fn to_contract_state(state: RunState) -> ContractRunState {
    match state {
        RunState::Running => ContractRunState::Running,
        RunState::Waiting => ContractRunState::Waiting,
        RunState::Done => ContractRunState::Done,
        RunState::Failed => ContractRunState::Failed,
        RunState::Dead => ContractRunState::Dead,
        RunState::Cancelled => ContractRunState::Cancelled,
    }
}

fn to_store_reason(reason: PauseKind) -> WaitingReason {
    match reason {
        PauseKind::Answer => WaitingReason::Answer,
        PauseKind::Captcha => WaitingReason::Captcha,
        PauseKind::Rate => WaitingReason::Rate,
        PauseKind::Window => WaitingReason::Window,
        PauseKind::Manual => WaitingReason::Manual,
        PauseKind::Auth => WaitingReason::Auth,
    }
}

fn to_contract_reason(reason: WaitingReason) -> PauseKind {
    match reason {
        WaitingReason::Answer => PauseKind::Answer,
        WaitingReason::Captcha => PauseKind::Captcha,
        WaitingReason::Rate => PauseKind::Rate,
        WaitingReason::Window => PauseKind::Window,
        WaitingReason::Manual => PauseKind::Manual,
        WaitingReason::Auth => PauseKind::Auth,
    }
}

/// 新建（或复用）run 的请求。`input_digest` 由 [`input_digest`] 从业务输入计算；
/// `checkpoint` 是该 kind 的状态 JSON 文本。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CreateRun {
    pub profile_id: i64,
    pub kind: ContractRunKind,
    pub input_digest: String,
    pub checkpoint: String,
}

/// 幂等创建结果：`created=false` 表示复用了已有的活跃 run。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CreateOutcome {
    pub run: Run,
    pub created: bool,
}

/// `running -> waiting` 的迁移请求。`rate|window` 必须给 `not_before`；`answer|manual|auth`
/// 不得给 `not_before`；`captcha` 可选。`checkpoint` 为 `None` 时保留原值。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WaitRequest {
    pub run_id: String,
    pub owner: String,
    pub reason: PauseKind,
    pub not_before: Option<i64>,
    pub checkpoint: Option<String>,
    pub cause: Option<WaitingCause>,
}

impl WaitRequest {
    pub fn new(run_id: impl Into<String>, owner: impl Into<String>, reason: PauseKind) -> Self {
        Self {
            run_id: run_id.into(),
            owner: owner.into(),
            reason,
            not_before: None,
            checkpoint: None,
            cause: None,
        }
    }

    pub fn with_not_before(mut self, not_before: i64) -> Self {
        self.not_before = Some(not_before);
        self
    }

    pub fn with_checkpoint(mut self, checkpoint: impl Into<String>) -> Self {
        self.checkpoint = Some(checkpoint.into());
        self
    }

    pub fn with_cause(mut self, cause: WaitingCause) -> Self {
        self.cause = Some(cause);
        self
    }
}

/// `failed(WriteUnknown)` 只读回查后的处理结果。
#[derive(Debug, Clone, PartialEq)]
pub enum WriteUnknownResolution {
    /// 平台已确认完成：转 `done`。
    Done {
        result: Option<Value>,
        next: Option<NextStep>,
    },
    /// 平台确认未提交或判错：回 `waiting(answer)`，发 `run.waiting`（默认 cause=reconciled）。
    WaitingAnswer {
        checkpoint: Option<String>,
        cause: Option<WaitingCause>,
    },
    /// 平台确认已通过但还有后续任务点：清租约回 `running`，不发事件。
    Running { checkpoint: Option<String> },
    /// 无法判定：保持 `failed(WriteUnknown)`，不改行、不发事件。
    StillFailed,
}

/// 可由 supervisor / `run resume` 自动唤醒的等待 run：`waiting(rate|window|captcha)` 且
/// `not_before` 为空或 `<= now`。`answer|manual|auth` 不自动唤醒（分别由 study answer /
/// `run resume` 推进）。
pub fn wake_due(run: &Run, now: i64) -> bool {
    run.state == RunState::Waiting
        && matches!(
            run.waiting_reason,
            Some(WaitingReason::Rate | WaitingReason::Window | WaitingReason::Captcha)
        )
        && run.not_before.is_none_or(|t| t <= now)
}

/// `running` 的租约是否为空或已过期（supervisor 可接管）。
pub fn is_stale_running(run: &Run, now: i64) -> bool {
    run.state == RunState::Running && lease_is_free(run, now)
}

/// 租约是否为空或已过期（空租约、缺 `lease_until` 或 `lease_until <= now`）。
pub fn lease_is_free(run: &Run, now: i64) -> bool {
    run.lease_owner.is_none() || run.lease_until.is_none_or(|until| until <= now)
}

/// `owner` 是否持有该 run 当前有效的租约。
pub fn has_valid_lease(run: &Run, owner: &str, now: i64) -> bool {
    run.lease_owner.as_deref() == Some(owner) && run.lease_until.is_some_and(|until| until > now)
}

fn validate_owner(owner: &str) -> Result<(), RunError> {
    if owner.trim().is_empty() {
        return Err(RunError::InvalidInput("lease owner 不能为空".to_string()));
    }
    Ok(())
}

fn validate_lease_secs(lease_secs: i64) -> Result<(), RunError> {
    if lease_secs <= 0 {
        return Err(RunError::InvalidInput(format!(
            "lease_secs 必须为正整数：{lease_secs}"
        )));
    }
    Ok(())
}

fn lease_until(now: i64, lease_secs: i64) -> Result<i64, RunError> {
    now.checked_add(lease_secs)
        .ok_or_else(|| RunError::InvalidInput("now + lease_secs 溢出".to_string()))
}

fn new_run_id() -> String {
    format!("run_{}", random_hex(16))
}

fn ensure_profile_exists_in(conn: &rusqlite::Connection, profile_id: i64) -> Result<(), RunError> {
    let exists: bool = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM profiles WHERE id = ?1)",
        params![profile_id],
        |row| row.get(0),
    )?;
    if exists {
        Ok(())
    } else {
        Err(RunError::NotFound {
            entity: "profiles",
            id: profile_id.to_string(),
        })
    }
}

fn record_event_in_tx(
    tx: &rusqlite::Transaction<'_>,
    profile_id: i64,
    run_id: &str,
    payload: &EventPayload,
    notify: &NotifyConfig,
    now: i64,
) -> Result<(), RunError> {
    append_in_tx(tx, profile_id, Some(run_id), payload, notify, now)?;
    Ok(())
}

fn serialize_result(result: &Option<Value>) -> Result<Option<String>, RunError> {
    result
        .as_ref()
        .map(serde_json::to_string)
        .transpose()
        .map_err(|err| RunError::InvalidInput(format!("result 无法序列化：{err}")))
}

/// runs 内核状态机入口：持有可变 `Store` 与通知配置。每次调用自开事务，不跨调用持锁。
pub struct Runs<'a> {
    store: &'a mut Store,
    notify: &'a NotifyConfig,
}

mod ops;
mod transitions;
