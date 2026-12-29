//! study 的写事务辅助：状态迁移与事件同事务、写意图账本查询。
//!
//! 内核 `Runs` 已覆盖普通迁移；这里只补两件它没有提供的能力：
//! 1. `waiting` 迁移同时带 `result`（文档/阅读阻断说明）与额外事件（`question.unsupported`）；
//! 2. 在调用方已开启的 `BEGIN IMMEDIATE` 事务里读写 `write_intents` / 估计生成号。

use rusqlite::{Connection, Transaction, params};
use serde_json::Value;
use xxt_core::contract::v2::{
    ChallengeAsset, ChallengePayload, ChallengePurpose, NextStep, PauseKind,
};

use crate::chaoxing::Platform;
use crate::kernel::cas::Cas;
use crate::kernel::challenge::{
    self, ANTISPIDER_KIND, ANTISPIDER_TTL_SECS, ANTISPIDER_VERIFIER_CONTEXT, Challenge, Challenges,
    NewChallenge,
};
use crate::kernel::config::NotifyConfig;
use crate::kernel::dispatcher::Context;
use crate::kernel::error::{ErrorCode, KernelError};
use crate::kernel::events::{EventPayload, append_in_tx};
use crate::kernel::runs::has_valid_lease;
use crate::kernel::secrets::Secrets;
use crate::kernel::store::runs::{RunUpdate, run_in, update_run_if_leased_in};
use crate::kernel::store::{Run, RunState, Store, WaitingReason, WriteIntentState};
use xxt_core::contract::v2::events::{ChallengePendingData, RunWaitingData};

pub(crate) fn db_err(err: rusqlite::Error) -> KernelError {
    KernelError::internal(format!("数据库错误：{err}"))
}

pub(crate) fn load_run(conn: &Connection, run_id: &str) -> Result<Run, KernelError> {
    run_in(conn, run_id)?.ok_or_else(|| KernelError::internal("找不到 run"))
}

pub(crate) fn lease_lost(run_id: &str) -> KernelError {
    KernelError::new(
        ErrorCode::Conflict,
        format!("run {run_id} 租约已失效或持有者不匹配"),
    )
    .with_details(serde_json::json!({
        "run_id": run_id,
        "lease_heartbeat": "lost",
    }))
}

pub(crate) fn require_leased(
    run: &Run,
    run_id: &str,
    owner: &str,
    now: i64,
) -> Result<(), KernelError> {
    if run.state != RunState::Running || !has_valid_lease(run, owner, now) {
        return Err(lease_lost(run_id));
    }
    Ok(())
}

pub(crate) fn update_leased(
    conn: &Connection,
    run_id: &str,
    owner: &str,
    values: &RunUpdate<'_>,
    now: i64,
) -> Result<(), KernelError> {
    if update_run_if_leased_in(conn, run_id, RunState::Running, owner, values, now)? {
        Ok(())
    } else {
        Err(lease_lost(run_id))
    }
}

pub(crate) fn commit(tx: Transaction<'_>) -> Result<(), KernelError> {
    tx.commit().map_err(db_err)
}

pub(crate) fn commit_notify(tx: Transaction<'_>) -> Result<(), KernelError> {
    commit(tx)?;
    crate::kernel::events::notify_event_written();
    Ok(())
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

/// `running -> waiting` 的参数。`cause` 在现有调用路径全部为空，不再暴露。
pub(crate) struct WaitRun<'a> {
    pub run_id: &'a str,
    pub owner: &'a str,
    pub checkpoint: &'a str,
    pub reason: PauseKind,
    pub now: i64,
    pub not_before: Option<i64>,
    pub result: Option<&'a str>,
    pub extra_events: &'a [EventPayload],
    pub challenge: Option<&'a AntispiderPlan>,
    pub require_challenge: bool,
}

impl<'a> WaitRun<'a> {
    pub fn new(
        run_id: &'a str,
        owner: &'a str,
        checkpoint: &'a str,
        reason: PauseKind,
        now: i64,
    ) -> Self {
        Self {
            run_id,
            owner,
            checkpoint,
            reason,
            now,
            not_before: None,
            result: None,
            extra_events: &[],
            challenge: None,
            require_challenge: false,
        }
    }

    pub fn with_not_before(mut self, not_before: Option<i64>) -> Self {
        self.not_before = not_before;
        self
    }

    pub fn with_result(mut self, result: &'a str) -> Self {
        self.result = Some(result);
        self
    }

    pub fn with_events(mut self, extra_events: &'a [EventPayload]) -> Self {
        self.extra_events = extra_events;
        self
    }

    pub fn with_challenge(
        mut self,
        challenge: &'a AntispiderPlan,
        require_challenge: bool,
    ) -> Self {
        self.challenge = Some(challenge);
        self.require_challenge = require_challenge;
        self
    }
}

/// 在单个 `BEGIN IMMEDIATE` 事务里更新 run、清租约，追加 `run.waiting` 与额外事件。
/// 调用方必须持有有效租约。
pub(crate) fn wait_run(
    store: &mut Store,
    notify: &NotifyConfig,
    secrets: &Secrets,
    spec: WaitRun<'_>,
) -> Result<Run, KernelError> {
    let WaitRun {
        run_id,
        owner,
        checkpoint,
        reason,
        now,
        not_before,
        result,
        extra_events,
        challenge,
        require_challenge,
    } = spec;
    crate::kernel::runs::validate_checkpoint(checkpoint)?;
    let tx = store.begin_immediate()?;
    let run = load_run(&tx, run_id)?;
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
    let pending_challenge = if reason == PauseKind::Captcha {
        ensure_bound_challenge_in_tx(store, &tx, secrets, run.profile_id, run_id, challenge, now)?
    } else {
        None
    };
    if require_challenge && pending_challenge.is_none() {
        return Err(KernelError::new(
            ErrorCode::Conflict,
            "平台安全校验 challenge 未建立，拒绝进入空 waiting(captcha)",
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
    let waiting = EventPayload::RunWaiting(RunWaitingData {
        reason,
        cause: None,
    });
    append_in_tx(&tx, run.profile_id, Some(run_id), &waiting, notify, now)?;
    for payload in extra_events {
        append_in_tx(&tx, run.profile_id, Some(run_id), payload, notify, now)?;
    }
    if let Some(challenge) = pending_challenge {
        let event = challenge_pending_event(&challenge);
        append_in_tx(&tx, run.profile_id, Some(run_id), &event, notify, now)?;
    }
    let updated = load_run(&tx, run_id)?;
    commit_notify(tx)?;
    Ok(updated)
}

/// 自动过验证未成功时把已恢复 `running` 的 run 静默放回 `waiting(captcha)`：
/// 首次暂停事务已写 `run.waiting`/`challenge.pending`，这里不重复追加事件，保留现有上下文。
pub(crate) fn wait_captcha_quiet(
    store: &mut Store,
    run_id: &str,
    owner: &str,
    now: i64,
) -> Result<Run, KernelError> {
    let tx = store.begin_immediate()?;
    let run = load_run(&tx, run_id)?;
    if run.state != RunState::Running {
        return Err(KernelError::new(
            ErrorCode::Conflict,
            format!(
                "run {run_id} 当前状态 {} 不能回到 waiting(captcha)",
                run.state.as_str()
            ),
        ));
    }
    if !has_valid_lease(&run, owner, now) {
        return Err(KernelError::new(
            ErrorCode::Conflict,
            format!("run {run_id} 的租约已失效"),
        ));
    }
    let mut values = RunUpdate::from_run(&run);
    values.state = RunState::Waiting;
    values.waiting_reason = Some(WaitingReason::Captcha);
    values.not_before = None;
    values.lease_owner = None;
    values.lease_until = None;
    let changed = update_run_if_leased_in(&tx, run_id, RunState::Running, owner, &values, now)?;
    if !changed {
        return Err(KernelError::new(
            ErrorCode::Conflict,
            format!("run {run_id} 的租约已失效"),
        ));
    }
    let updated = load_run(&tx, run_id)?;
    commit(tx)?;
    Ok(updated)
}

/// 绑定 study run 的 antispider challenge 规划。
///
/// `asset = Some` 表示本次取图并写入 CAS 成功，事务内无开放 challenge 时新建；
/// `asset = None` 表示该 run 已有开放 challenge，事务内直接复用（不重复取图/建行）。
pub(crate) struct AntispiderPlan {
    pub scope: String,
    pub asset: Option<ChallengeAsset>,
}

/// challenge 绑定标识：`study.antispider:<run_id>:<task_point_key>`，同一 run 的
/// 重复 worker 不会因任务点切换而多建开放 challenge（事务内按 run 去重）。
pub(crate) fn antispider_scope(run_id: &str, task_point_key: &str) -> String {
    format!("study.antispider:{run_id}:{task_point_key}")
}

/// 取图并写入 CAS，或发现该 run 已有开放 challenge 时改为复用。
///
/// 取图失败返回 Err（绝不返回空 bytes 或伪造 challenge），由调用方决定保持等待/报错。
pub(crate) async fn plan_antispider_challenge(
    ctx: &mut Context,
    platform: &Platform,
    profile_id: i64,
    run_id: &str,
    task_point_key: &str,
) -> Result<AntispiderPlan, KernelError> {
    let scope = antispider_scope(run_id, task_point_key);
    let now = ctx.now();
    let existing = {
        let services = crate::services::require_services(ctx)?;
        let mut challenges = Challenges::new(&mut ctx.store, &services.secrets);
        challenges.reap(now)?;
        challenges.list_open(Some(profile_id), Some(run_id), now)?
    };
    if !existing.is_empty() {
        return Ok(AntispiderPlan { scope, asset: None });
    }
    let name = format!("antispider-{}.png", crate::kernel::random_hex(8));
    ctx.temp.staging_scope_dir(profile_id).map_err(temp_error)?;
    let path = ctx
        .temp
        .staging_path(profile_id, &name)
        .map_err(temp_error)?;
    let bytes = platform
        .antispider_captcha_image(&mut ctx.store, profile_id, &path)
        .await?;
    let cas = Cas::new(ctx.temp.clone());
    let outcome = cas.put_bytes(Some(profile_id), &bytes, None)?;
    if outcome.blob.mime != "image/png" {
        return Err(KernelError::new(
            ErrorCode::Captcha,
            format!("平台安全校验图片类型异常：{}", outcome.blob.mime),
        )
        .with_details(serde_json::json!({
            "antispider": "captcha_image",
            "mime": outcome.blob.mime,
        })));
    }
    Ok(AntispiderPlan {
        scope,
        asset: Some(ChallengeAsset {
            sha256: outcome.blob.sha256,
            mime: outcome.blob.mime,
            bytes: outcome.blob.bytes,
            role: Some("image".to_string()),
        }),
    })
}

/// 在等待事务内保证该 run 至多一条开放 challenge，返回本次要写 `challenge.pending`
/// 事件的那一条：已有开放则复用；否则用新取到的 PNG 引用创建。
pub(crate) fn ensure_bound_challenge_in_tx(
    store: &Store,
    tx: &Transaction<'_>,
    secrets: &Secrets,
    profile_id: i64,
    run_id: &str,
    plan: Option<&AntispiderPlan>,
    now: i64,
) -> Result<Option<Challenge>, KernelError> {
    if let Some(existing) =
        challenge::open_challenge_for_run_in_tx(store, tx, profile_id, run_id, now)?
    {
        return Ok(Some(existing));
    }
    let Some(plan) = plan else {
        return Ok(None);
    };
    let Some(asset) = plan.asset.as_ref() else {
        // 规划阶段看到开放 challenge，但事务里它已到期/消失：不拿旧图重建，等待重试。
        return Ok(None);
    };
    let created = challenge::create_challenge_in_tx(
        tx,
        store,
        secrets,
        NewChallenge {
            profile_id: Some(profile_id),
            run_id: Some(run_id.to_string()),
            purpose: ChallengePurpose::Platform,
            kind: ANTISPIDER_KIND.to_string(),
            scope: plan.scope.clone(),
            payload: ChallengePayload {
                prompt: Some(
                    "平台触发安全校验：请识别图片中的验证码后执行 captcha answer".to_string(),
                ),
                context: None,
                assets: vec![asset.clone()],
            },
            context: Some(ANTISPIDER_VERIFIER_CONTEXT.to_vec()),
            expires_at: now.saturating_add(ANTISPIDER_TTL_SECS),
        },
        now,
    )?;
    Ok(Some(created))
}

/// 构造 `challenge.pending` 事件负载。
pub(crate) fn challenge_pending_event(challenge: &Challenge) -> EventPayload {
    EventPayload::ChallengePending(ChallengePendingData {
        challenge_id: challenge.id.clone(),
        purpose: ChallengePurpose::Platform,
        kind: challenge.kind.clone(),
        expires_at: challenge.expires_at,
        next: Some(NextStep::Command {
            command: vec![
                "captcha".to_string(),
                "answer".to_string(),
                challenge.id.clone(),
            ],
        }),
    })
}

pub(crate) fn temp_error(err: crate::kernel::temp::TempError) -> KernelError {
    use crate::kernel::temp::TempError;
    match err {
        TempError::InvalidArgument(message) => KernelError::new(ErrorCode::InvalidArgs, message),
        TempError::UnsafeComponent(_) => KernelError::internal("临时文件名校验失败"),
        TempError::Io { .. } => KernelError::internal("临时目录操作失败"),
    }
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
        let Some(generation) = key
            .rsplit(':')
            .next()
            .and_then(|part| part.parse::<u32>().ok())
        else {
            continue;
        };
        let state = WriteIntentState::parse(&state)
            .ok_or_else(|| KernelError::internal("写意图状态无法识别"))?;
        out.push((generation, key, state, digest));
    }
    out.sort_by_key(|(generation, _, _, _)| *generation);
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
