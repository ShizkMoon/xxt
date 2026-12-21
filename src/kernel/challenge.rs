//! 统一 challenge 生命周期（设计 §5.2）：基于 `Store` 的 `captchas` 表。
//!
//! 一个 `Challenges` 借用 `Store` 与 `Secrets`，只暴露安全视图 [`Challenge`]（不含
//! `context_enc`）；答案从不进入这一层，也不写库或日志。状态迁移全走条件 `UPDATE`：
//! - 创建：`pending`，128 位随机 id；`purpose=login` 的续跑上下文用主密钥 AEAD 加密，
//!   AAD 绑定 `id + purpose`，`platform` 不接受登录上下文。
//! - 认领：`pending` 或 `solving` 且租约过期 → `solving`，取 30 s 尝试租约；并发只有一个成功。
//! - 错答：`attempts + 1`，未达上限回 `pending` 并清空 `solver` / 租约，达上限置 `failed`。
//! - 成功：`consumed`；终态（`consumed` / `failed` / `expired`）清空 `context_enc`。
//! - 回收：`reap` 把已到期行置 `expired`，把租约过期的 `solving` 行放回 `pending`。
//! - 释放租约：持有未过期租约的调用方主动放回 `pending`，不计一次错答。
//!
//! `context_enc` 只在持有有效租约的 `solving` 行上经 [`Challenges::open_context`] 解密；
//! 调用方拿到的明文字节只在内存使用，不得写库或日志。登录 challenge 存续跑上下文，
//! 平台 antispider challenge 存验证器标记（如 `{"verifier":"antispider"}`）。

use std::fmt;

use rusqlite::{params, OptionalExtension, Transaction, TransactionBehavior};
use serde_json::json;

use xxt_core::contract::v2::{
    ChallengePayload, ChallengePending, ChallengePurpose, ChallengeResponse, ChallengeResult,
    ChallengeResultVersion, ChallengeState, ChallengeVersion, NextStep,
};

use crate::kernel::error::{ErrorCode, KernelError};
use crate::kernel::secrets::{Secrets, SecretsError};
use crate::kernel::store::{
    Captcha, CaptchaPurpose, CaptchaState, NewCaptcha, Store, StoreError, CAPTCHA_LEASE_SECS,
};

/// 本地默认错答上限（设计未固定数值；调用方应以 profile 策略传入自己的上限）。
pub const DEFAULT_MAX_ATTEMPTS: i64 = 3;

/// challenge 操作失败归类。错误消息不带上下文明文、答案或主密钥。
#[derive(Debug, thiserror::Error)]
pub enum ChallengeError {
    #[error("非法 challenge 参数：{0}")]
    InvalidInput(String),
    #[error("找不到 challenge：{id}")]
    NotFound { id: String },
    #[error("challenge {id} 当前不可操作（状态 {state}）")]
    Unavailable { id: String, state: String },
    #[error("challenge {id} 的 payload 不符合契约：{message}")]
    InvalidPayload { id: String, message: String },
    #[error("challenge {id} 的登录上下文无法解密")]
    ContextUnavailable { id: String },
    #[error(transparent)]
    Secrets(#[from] SecretsError),
    #[error(transparent)]
    Store(StoreError),
    #[error("读写 captchas 失败：{0}")]
    Sqlite(#[from] rusqlite::Error),
}

impl From<StoreError> for ChallengeError {
    fn from(err: StoreError) -> Self {
        match err {
            StoreError::CaptchaUnavailable { id, state } => {
                ChallengeError::Unavailable { id, state }
            }
            StoreError::NotFound {
                entity: "captchas",
                id,
            } => ChallengeError::NotFound { id },
            other => ChallengeError::Store(other),
        }
    }
}

impl From<ChallengeError> for KernelError {
    fn from(err: ChallengeError) -> Self {
        match err {
            ChallengeError::InvalidInput(message) => {
                KernelError::new(ErrorCode::InvalidArgs, message)
            }
            ChallengeError::InvalidPayload { id, message } => KernelError::new(
                ErrorCode::ValidationFailed,
                format!("challenge {id} 的 payload 不符合契约：{message}"),
            ),
            ChallengeError::NotFound { id } => {
                KernelError::new(ErrorCode::NotFound, format!("找不到 challenge：{id}"))
            }
            ChallengeError::Unavailable { id, state } => KernelError::new(
                ErrorCode::Conflict,
                format!("challenge {id} 当前不可操作（状态 {state}）"),
            )
            .with_details(json!({ "state": state })),
            ChallengeError::ContextUnavailable { id } => {
                KernelError::internal(format!("challenge {id} 的登录上下文不可用"))
            }
            ChallengeError::Secrets(err) => err.into(),
            ChallengeError::Store(err) => match err {
                StoreError::NotFound { entity, id } => {
                    KernelError::new(ErrorCode::NotFound, format!("找不到 {entity}：{id}"))
                }
                StoreError::CaptchaUnavailable { id, state } => KernelError::new(
                    ErrorCode::Conflict,
                    format!("challenge {id} 当前不可操作（状态 {state}）"),
                )
                .with_details(json!({ "state": state })),
                StoreError::InvalidInput(message) => {
                    KernelError::new(ErrorCode::InvalidArgs, message)
                }
                other => KernelError::internal(other.to_string()),
            },
            ChallengeError::Sqlite(err) => {
                KernelError::internal(format!("读写 captchas 失败：{err}"))
            }
        }
    }
}

/// 新建一条 challenge 的入参。`context` 明文只在内存停留到加密；登录 challenge 存续跑上下文，
/// 平台 antispider challenge 存验证器标记。
pub struct NewChallenge {
    pub profile_id: Option<i64>,
    pub run_id: Option<String>,
    pub purpose: ChallengePurpose,
    pub kind: String,
    pub scope: String,
    pub payload: ChallengePayload,
    pub context: Option<Vec<u8>>,
    pub expires_at: i64,
}

impl fmt::Debug for NewChallenge {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("NewChallenge")
            .field("profile_id", &self.profile_id)
            .field("run_id", &self.run_id)
            .field("purpose", &self.purpose)
            .field("kind", &self.kind)
            .field("scope", &self.scope)
            .field("payload", &self.payload)
            .field(
                "context",
                &self
                    .context
                    .as_ref()
                    .map(|bytes| format!("<{} bytes redacted>", bytes.len())),
            )
            .field("expires_at", &self.expires_at)
            .finish()
    }
}

/// challenge 的安全视图：字段与 `captchas` 行一致，但绝不含 `context_enc`。
#[derive(Debug, Clone, PartialEq)]
pub struct Challenge {
    pub id: String,
    pub profile_id: Option<i64>,
    pub run_id: Option<String>,
    pub purpose: ChallengePurpose,
    pub kind: String,
    pub scope: String,
    pub state: ChallengeState,
    pub payload: ChallengePayload,
    pub solver: String,
    pub attempts: i64,
    pub expires_at: i64,
    pub lease_until: Option<i64>,
    pub created_at: i64,
    pub consumed_at: Option<i64>,
    pub failed_at: Option<i64>,
}

/// 一次扫描回收的结果。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ReapReport {
    pub expired: Vec<String>,
    pub reclaimed: Vec<String>,
}

impl Challenge {
    /// 转成 `captcha pending` 列表里的一条安全记录（不含 `context_enc`）。
    pub fn to_pending(&self) -> ChallengePending {
        ChallengePending {
            id: self.id.clone(),
            run_id: self.run_id.clone(),
            purpose: self.purpose,
            kind: self.kind.clone(),
            scope: self.scope.clone(),
            state: self.state,
            payload: self.payload.clone(),
            solver: self.solver.clone(),
            attempts: u32::try_from(self.attempts).unwrap_or(u32::MAX),
            expires_at: self.expires_at,
            lease_until: self.lease_until,
            created_at: self.created_at,
        }
    }

    /// 转成 `xxt.challenge/v1`（读命令或登录遇挑战时的交接对象）。
    pub fn to_response(&self, next: NextStep) -> ChallengeResponse {
        ChallengeResponse {
            schema_version: ChallengeVersion,
            id: self.id.clone(),
            kind: self.kind.clone(),
            payload: self.payload.clone(),
            next,
        }
    }

    /// 转成 `xxt.challenge-result/v1`（`captcha answer` 一次性消费的结果）。
    pub fn to_result(&self, next: Option<NextStep>) -> ChallengeResult {
        ChallengeResult {
            schema_version: ChallengeResultVersion,
            id: self.id.clone(),
            purpose: self.purpose,
            kind: self.kind.clone(),
            state: self.state,
            attempts: u32::try_from(self.attempts).unwrap_or(u32::MAX),
            expires_at: self.expires_at,
            next,
        }
    }
}

/// challenge 仓储：借用 `Store` 与 `Secrets`，不持有答案。
pub struct Challenges<'a> {
    store: &'a mut Store,
    secrets: &'a Secrets,
}

impl<'a> Challenges<'a> {
    pub fn new(store: &'a mut Store, secrets: &'a Secrets) -> Self {
        Self { store, secrets }
    }

    /// 创建一条 `pending` challenge，返回安全视图。id 为 128 位随机小写 hex。
    pub fn create(&mut self, new: NewChallenge, now: i64) -> Result<Challenge, ChallengeError> {
        let prepared = prepare_new_challenge(self.secrets, new, now)?;
        let row = self.store.create_captcha(prepared, now)?;
        row_to_view(row)
    }

    /// 按 id 读安全视图；不存在返回 `None`。
    pub fn get(&self, id: &str) -> Result<Option<Challenge>, ChallengeError> {
        self.store.captcha(id)?.map(row_to_view).transpose()
    }

    /// 列出待解 challenge（`pending` / `solving` 且未过期）。
    ///
    /// `profile_id = Some(p)` 只列该 profile；`None` 只列尚未归属 profile 的首登登录挑战
    /// （`profile_id IS NULL`），避免把别人的挑战混进结果。`run_id` 给出时只列该 run。
    pub fn list_open(
        &self,
        profile_id: Option<i64>,
        run_id: Option<&str>,
        now: i64,
    ) -> Result<Vec<Challenge>, ChallengeError> {
        let mut stmt = self.store.conn().prepare(
            "SELECT id FROM captchas
             WHERE ((?1 IS NULL AND profile_id IS NULL) OR (?1 IS NOT NULL AND profile_id = ?1))
               AND (?2 IS NULL OR run_id = ?2)
               AND state IN ('pending', 'solving')
               AND expires_at > ?3
             ORDER BY created_at ASC, id ASC",
        )?;
        let rows = stmt.query_map(params![profile_id, run_id, now], |row| {
            row.get::<_, String>(0)
        })?;
        let mut ids = Vec::new();
        for row in rows {
            ids.push(row?);
        }
        drop(stmt);
        let mut challenges = Vec::with_capacity(ids.len());
        for id in ids {
            if let Some(row) = self.store.captcha(&id)? {
                challenges.push(row_to_view(row)?);
            }
        }
        Ok(challenges)
    }

    /// 原子认领：`pending` 或租约过期的 `solving` → `solving`，取 30 s 尝试租约。
    pub fn claim(&mut self, id: &str, solver: &str, now: i64) -> Result<Challenge, ChallengeError> {
        let row = self
            .store
            .claim_captcha(id, solver, now, CAPTCHA_LEASE_SECS)?;
        row_to_view(row)
    }

    /// 错答：`attempts + 1`，未达 `max_attempts` 回 `pending`，达到上限置 `failed`。
    pub fn reject(
        &mut self,
        id: &str,
        solver: &str,
        now: i64,
        max_attempts: i64,
    ) -> Result<Challenge, ChallengeError> {
        let row = self.store.release_captcha(id, solver, now, max_attempts)?;
        row_to_view(row)
    }

    /// 平台校验成功：置 `consumed` 并清空 `context_enc`。
    pub fn complete(
        &mut self,
        id: &str,
        solver: &str,
        now: i64,
    ) -> Result<Challenge, ChallengeError> {
        let row = self.store.complete_captcha(id, solver, now)?;
        row_to_view(row)
    }

    /// 不可恢复失败：置 `failed` 并清空 `context_enc`。
    pub fn fail(&mut self, id: &str, solver: &str, now: i64) -> Result<Challenge, ChallengeError> {
        let row = self.store.fail_captcha(id, solver, now)?;
        row_to_view(row)
    }

    /// 主动释放租约：持有未过期租约的调用方把 `solving` 放回 `pending`，不增加 `attempts`。
    pub fn release_lease(
        &mut self,
        id: &str,
        solver: &str,
        now: i64,
    ) -> Result<Challenge, ChallengeError> {
        let tx = Transaction::new_unchecked(self.store.conn(), TransactionBehavior::Immediate)?;
        let changed = tx.execute(
            "UPDATE captchas
             SET state = 'pending', solver = '', lease_until = NULL
             WHERE id = ?1 AND state = 'solving' AND solver = ?2
               AND lease_until IS NOT NULL AND lease_until > ?3 AND expires_at > ?3",
            params![id, solver, now],
        )?;
        if changed == 1 {
            tx.commit()?;
            return self.require_view(id);
        }
        let expired = tx.execute(
            "UPDATE captchas SET state = 'expired', lease_until = NULL, context_enc = NULL
             WHERE id = ?1 AND state IN ('pending', 'solving') AND expires_at <= ?2",
            params![id, now],
        )?;
        let state: Option<String> = tx
            .query_row(
                "SELECT state FROM captchas WHERE id = ?1",
                params![id],
                |row| row.get(0),
            )
            .optional()?;
        tx.commit()?;
        match state {
            None => Err(ChallengeError::NotFound { id: id.to_string() }),
            Some(state) => Err(ChallengeError::Unavailable {
                id: id.to_string(),
                state: if expired == 1 {
                    CaptchaState::Expired.as_str().to_string()
                } else {
                    state
                },
            }),
        }
    }

    /// 扫描回收：到期行置 `expired`（清 `context_enc`）；租约过期的 `solving` 行放回
    /// `pending`（不计 attempts，保留上下文直到终态）。
    pub fn reap(&mut self, now: i64) -> Result<ReapReport, ChallengeError> {
        let tx = Transaction::new_unchecked(self.store.conn(), TransactionBehavior::Immediate)?;
        let mut expired = Vec::new();
        {
            let mut stmt = tx.prepare(
                "SELECT id FROM captchas
                 WHERE state IN ('pending', 'solving') AND expires_at <= ?1
                 ORDER BY id ASC",
            )?;
            let rows = stmt.query_map(params![now], |row| row.get::<_, String>(0))?;
            let mut ids = Vec::new();
            for row in rows {
                ids.push(row?);
            }
            drop(stmt);
            for id in ids {
                let changed = tx.execute(
                    "UPDATE captchas
                     SET state = 'expired', lease_until = NULL, context_enc = NULL
                     WHERE id = ?1 AND state IN ('pending', 'solving') AND expires_at <= ?2",
                    params![id, now],
                )?;
                if changed == 1 {
                    expired.push(id);
                }
            }
        }
        let mut reclaimed = Vec::new();
        {
            let mut stmt = tx.prepare(
                "SELECT id FROM captchas
                 WHERE state = 'solving' AND (lease_until IS NULL OR lease_until <= ?1)
                   AND expires_at > ?1
                 ORDER BY id ASC",
            )?;
            let rows = stmt.query_map(params![now], |row| row.get::<_, String>(0))?;
            let mut ids = Vec::new();
            for row in rows {
                ids.push(row?);
            }
            drop(stmt);
            for id in ids {
                let changed = tx.execute(
                    "UPDATE captchas
                     SET state = 'pending', solver = '', lease_until = NULL
                     WHERE id = ?1 AND state = 'solving'
                       AND (lease_until IS NULL OR lease_until <= ?2)
                       AND expires_at > ?2",
                    params![id, now],
                )?;
                if changed == 1 {
                    reclaimed.push(id);
                }
            }
        }
        tx.commit()?;
        Ok(ReapReport { expired, reclaimed })
    }

    /// 在持有有效租约时解密 `context_enc`。没有上下文返回 `None`。
    pub fn open_context(
        &self,
        id: &str,
        solver: &str,
        now: i64,
    ) -> Result<Option<Vec<u8>>, ChallengeError> {
        let Some(row) = self.store.captcha(id)? else {
            return Err(ChallengeError::NotFound { id: id.to_string() });
        };
        let holds_lease = row.state == CaptchaState::Solving
            && row.solver == solver
            && row.lease_until.is_some_and(|until| until > now)
            && row.expires_at > now;
        if !holds_lease {
            let state = if matches!(row.state, CaptchaState::Pending | CaptchaState::Solving)
                && row.expires_at <= now
            {
                CaptchaState::Expired
            } else {
                row.state
            };
            return Err(ChallengeError::Unavailable {
                id: id.to_string(),
                state: state.as_str().to_string(),
            });
        }
        let Some(ciphertext) = row.context_enc else {
            return Ok(None);
        };
        let aad = context_aad(id, purpose_from_store(row.purpose));
        let plaintext = self
            .secrets
            .decrypt(&ciphertext, aad.as_bytes())
            .map_err(|_| ChallengeError::ContextUnavailable { id: id.to_string() })?;
        Ok(Some(plaintext))
    }

    fn require_view(&self, id: &str) -> Result<Challenge, ChallengeError> {
        let row = self
            .store
            .captcha(id)?
            .ok_or_else(|| ChallengeError::NotFound { id: id.to_string() })?;
        row_to_view(row)
    }
}

/// 校验参数、生成 id 并把 `context` 加密成待入库行；`create` 与事务内建行共用。
fn prepare_new_challenge(
    secrets: &Secrets,
    new: NewChallenge,
    now: i64,
) -> Result<NewCaptcha, ChallengeError> {
    if new.kind.trim().is_empty() {
        return Err(ChallengeError::InvalidInput("kind 不能为空".to_string()));
    }
    if new.scope.trim().is_empty() {
        return Err(ChallengeError::InvalidInput("scope 不能为空".to_string()));
    }
    if let Some(profile_id) = new.profile_id {
        if profile_id <= 0 {
            return Err(ChallengeError::InvalidInput(format!(
                "profile_id 必须为正整数：{profile_id}"
            )));
        }
    }
    if matches!(new.purpose, ChallengePurpose::Platform) && new.profile_id.is_none() {
        return Err(ChallengeError::InvalidInput(
            "platform challenge 必须绑定 profile_id".to_string(),
        ));
    }
    if new.expires_at <= now {
        return Err(ChallengeError::InvalidInput(
            "expires_at 必须晚于创建时间".to_string(),
        ));
    }
    let id = crate::kernel::random_hex(16);
    let context_enc = match &new.context {
        Some(plaintext) => {
            let aad = context_aad(&id, new.purpose);
            Some(secrets.encrypt(plaintext, aad.as_bytes())?)
        }
        None => None,
    };
    let payload = serde_json::to_string(&new.payload)
        .map_err(|err| ChallengeError::InvalidInput(format!("payload 无法序列化：{err}")))?;
    Ok(NewCaptcha {
        id,
        profile_id: new.profile_id,
        run_id: new.run_id,
        purpose: purpose_to_store(new.purpose),
        kind: new.kind,
        scope: new.scope,
        payload,
        context_enc,
        expires_at: new.expires_at,
    })
}

/// 在调用方已开启的事务里创建 challenge（study 写路径用同一事务把 challenge 与
/// `challenge.pending` 事件、run `waiting(captcha)` 一起提交）。
pub(crate) fn create_challenge_in_tx(
    tx: &Transaction<'_>,
    store: &Store,
    secrets: &Secrets,
    new: NewChallenge,
    now: i64,
) -> Result<Challenge, ChallengeError> {
    let prepared = prepare_new_challenge(secrets, new, now)?;
    let row = store.insert_captcha_in(tx, prepared, now)?;
    row_to_view(row)
}

/// 在调用方事务里查该 run 最早一条仍开放的 challenge（pending/solving 且未过期）。
pub(crate) fn open_challenge_for_run_in_tx(
    store: &Store,
    tx: &Transaction<'_>,
    profile_id: i64,
    run_id: &str,
    now: i64,
) -> Result<Option<Challenge>, ChallengeError> {
    let row = store.open_captcha_for_run_in(tx, profile_id, run_id, now)?;
    row.map(row_to_view).transpose()
}

/// 查 profile 下指定用途与 scope 最早一条开放、不绑 run 的 challenge。
pub(crate) fn open_challenge_for_scope(
    store: &Store,
    profile_id: i64,
    purpose: ChallengePurpose,
    scope: &str,
    now: i64,
) -> Result<Option<Challenge>, ChallengeError> {
    let row = store.open_captcha_for_scope(profile_id, purpose_to_store(purpose), scope, now)?;
    row.map(row_to_view).transpose()
}

/// 在调用方事务里查无 run、同 profile+purpose+scope 的开放 challenge。
pub(crate) fn open_challenge_for_scope_in_tx(
    store: &Store,
    tx: &Transaction<'_>,
    profile_id: i64,
    purpose: ChallengePurpose,
    scope: &str,
    now: i64,
) -> Result<Option<Challenge>, ChallengeError> {
    let row =
        store.open_captcha_for_scope_in(tx, profile_id, purpose_to_store(purpose), scope, now)?;
    row.map(row_to_view).transpose()
}

/// antispider 图形验证码 challenge 的共享常量：读命令与 study 写路径用同一套 kind / TTL /
/// 加密 context 标记。
pub(crate) const ANTISPIDER_KIND: &str = "image";
pub(crate) const ANTISPIDER_TTL_SECS: i64 = 5 * 60;
pub(crate) const ANTISPIDER_VERIFIER_CONTEXT: &[u8] = br#"{"verifier":"antispider"}"#;

/// 上下文加密的 AAD：绑定 challenge id 与 purpose，换行或换用途都解不开。
fn context_aad(id: &str, purpose: ChallengePurpose) -> String {
    format!("xxt.challenge.context/v1/{}/{id}", purpose.as_str())
}

fn purpose_to_store(purpose: ChallengePurpose) -> CaptchaPurpose {
    match purpose {
        ChallengePurpose::Platform => CaptchaPurpose::Platform,
        ChallengePurpose::Login => CaptchaPurpose::Login,
    }
}

fn purpose_from_store(purpose: CaptchaPurpose) -> ChallengePurpose {
    match purpose {
        CaptchaPurpose::Platform => ChallengePurpose::Platform,
        CaptchaPurpose::Login => ChallengePurpose::Login,
    }
}

fn state_from_store(state: CaptchaState) -> ChallengeState {
    match state {
        CaptchaState::Pending => ChallengeState::Pending,
        CaptchaState::Solving => ChallengeState::Solving,
        CaptchaState::Consumed => ChallengeState::Consumed,
        CaptchaState::Failed => ChallengeState::Failed,
        CaptchaState::Expired => ChallengeState::Expired,
    }
}

fn row_to_view(row: Captcha) -> Result<Challenge, ChallengeError> {
    let payload: ChallengePayload =
        serde_json::from_str(&row.payload).map_err(|err| ChallengeError::InvalidPayload {
            id: row.id.clone(),
            message: err.to_string(),
        })?;
    Ok(Challenge {
        id: row.id,
        profile_id: row.profile_id,
        run_id: row.run_id,
        purpose: purpose_from_store(row.purpose),
        kind: row.kind,
        scope: row.scope,
        state: state_from_store(row.state),
        payload,
        solver: row.solver,
        attempts: row.attempts,
        expires_at: row.expires_at,
        lease_until: row.lease_until,
        created_at: row.created_at,
        consumed_at: row.consumed_at,
        failed_at: row.failed_at,
    })
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU32, Ordering};
    use std::sync::{Arc, Barrier};
    use std::thread;

    use serde_json::Value;
    use xxt_core::contract::v2::ChallengeAsset;

    use super::*;
    use crate::kernel::store::NewProfile;

    static NEXT: AtomicU32 = AtomicU32::new(0);

    struct TestEnv {
        dir: PathBuf,
        db_path: PathBuf,
        key_path: PathBuf,
    }

    impl TestEnv {
        fn new(tag: &str) -> Self {
            let dir = std::env::temp_dir().join(format!(
                "xxt-kernel-challenge-test-{}-{}-{}",
                std::process::id(),
                tag,
                NEXT.fetch_add(1, Ordering::SeqCst)
            ));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            Self {
                db_path: dir.join("xxt.db"),
                key_path: dir.join("master.key"),
                dir,
            }
        }

        fn store(&self) -> Store {
            Store::open(&self.db_path).unwrap()
        }

        fn secrets(&self) -> Secrets {
            Secrets::load_or_create(&self.key_path).unwrap()
        }

        fn profile(&self, store: &mut Store, phone: &str) -> i64 {
            store
                .create_profile(
                    NewProfile {
                        phone: phone.to_string(),
                        name: String::new(),
                        uid: "u".to_string(),
                        fid: "f".to_string(),
                        cookie_blob_enc: vec![1, 2, 3],
                    },
                    1_000,
                )
                .unwrap()
                .id
        }

        fn raw_captcha(&self, id: &str) -> crate::kernel::store::Captcha {
            self.store().captcha(id).unwrap().unwrap()
        }
    }

    impl Drop for TestEnv {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    fn payload() -> ChallengePayload {
        ChallengePayload {
            prompt: Some("选择图片".to_string()),
            context: Some(Value::String("ctx".to_string())),
            assets: vec![ChallengeAsset {
                sha256: "a".repeat(64),
                mime: "image/png".to_string(),
                bytes: 32,
                role: Some("image".to_string()),
            }],
        }
    }

    fn platform_challenge(profile_id: i64) -> NewChallenge {
        NewChallenge {
            profile_id: Some(profile_id),
            run_id: Some("run-1".to_string()),
            purpose: ChallengePurpose::Platform,
            kind: "image".to_string(),
            scope: "endpoint:mooc1/x".to_string(),
            payload: payload(),
            context: None,
            expires_at: 1_900,
        }
    }

    fn login_challenge(profile_id: Option<i64>) -> NewChallenge {
        NewChallenge {
            profile_id,
            run_id: None,
            purpose: ChallengePurpose::Login,
            kind: "sms".to_string(),
            scope: "endpoint:passport2/fanyalogin".to_string(),
            payload: ChallengePayload::default(),
            context: Some(b"cookie=login-state; form=step2".to_vec()),
            expires_at: 1_900,
        }
    }

    #[test]
    fn create_platform_and_login_shapes_and_validation() {
        let env = TestEnv::new("create");
        let secrets = env.secrets();
        let mut store = env.store();
        let profile = env.profile(&mut store, "13800000101");
        let mut challenges = Challenges::new(&mut store, &secrets);

        let created = challenges
            .create(platform_challenge(profile), 1_000)
            .unwrap();
        assert_eq!(created.id.len(), 32);
        assert!(created.id.chars().all(|c| c.is_ascii_hexdigit()));
        assert_eq!(created.state, ChallengeState::Pending);
        assert_eq!(created.purpose, ChallengePurpose::Platform);
        assert_eq!(created.attempts, 0);
        assert!(created.solver.is_empty());
        assert_eq!(created.payload, payload());
        assert!(format!("{created:?}").find("context_enc").is_none());

        // 首登登录挑战 profile 可为空，上下文加密入库且不含明文。
        let login = challenges.create(login_challenge(None), 1_000).unwrap();
        assert_eq!(login.profile_id, None);
        let raw = env.raw_captcha(&login.id);
        let context_enc = raw.context_enc.clone().expect("登录上下文必须加密");
        assert!(!context_enc.is_empty());
        assert!(!context_enc
            .windows(b"cookie=login-state".len())
            .any(|window| window == b"cookie=login-state"));

        let mut with_context = platform_challenge(profile);
        with_context.context = Some(b"{\"verifier\":\"antispider\"}".to_vec());
        let marked = challenges
            .create(with_context, 1_000)
            .expect("平台挑战可使用加密 context 存验证器标记");
        let raw_marked = env.raw_captcha(&marked.id);
        let marked_enc = raw_marked.context_enc.expect("平台验证器标记必须加密入库");
        assert!(!marked_enc
            .windows(b"antispider".len())
            .any(|window| window == b"antispider"));
        let mut no_profile = platform_challenge(profile);
        no_profile.profile_id = None;
        assert!(matches!(
            challenges.create(no_profile, 1_000),
            Err(ChallengeError::InvalidInput(_))
        ));
        let mut expired = platform_challenge(profile);
        expired.expires_at = 1_000;
        assert!(matches!(
            challenges.create(expired, 1_000),
            Err(ChallengeError::InvalidInput(_))
        ));
        let mut empty_kind = platform_challenge(profile);
        empty_kind.kind = " ".to_string();
        assert!(matches!(
            challenges.create(empty_kind, 1_000),
            Err(ChallengeError::InvalidInput(_))
        ));
        let debug_input = login_challenge(None);
        let debug = format!("{debug_input:?}");
        assert!(!debug.contains("login-state"));

        assert!(
            challenges
                .create(
                    NewChallenge {
                        profile_id: Some(profile),
                        run_id: None,
                        purpose: ChallengePurpose::Login,
                        kind: "image".to_string(),
                        scope: "s".to_string(),
                        payload: ChallengePayload::default(),
                        context: None,
                        expires_at: 1_900,
                    },
                    1_000,
                )
                .unwrap()
                .id
                .len()
                == 32
        );
    }

    #[test]
    fn claim_takes_thirty_second_lease_and_rejects_second_call() {
        let env = TestEnv::new("lease");
        let secrets = env.secrets();
        let mut store = env.store();
        let profile = env.profile(&mut store, "13800000102");
        let mut challenges = Challenges::new(&mut store, &secrets);
        let created = challenges
            .create(platform_challenge(profile), 1_000)
            .unwrap();

        let claimed = challenges.claim(&created.id, "agent", 1_000).unwrap();
        assert_eq!(claimed.state, ChallengeState::Solving);
        assert_eq!(claimed.solver, "agent");
        assert_eq!(claimed.lease_until, Some(1_000 + CAPTCHA_LEASE_SECS));

        let err = challenges.claim(&created.id, "other", 1_001).unwrap_err();
        assert!(matches!(err, ChallengeError::Unavailable { ref state, .. } if state == "solving"));

        // 租约过期后可被重新认领。
        let reclaimed = challenges.claim(&created.id, "other", 1_031).unwrap();
        assert_eq!(reclaimed.solver, "other");
        assert_eq!(reclaimed.state, ChallengeState::Solving);
    }

    #[test]
    fn concurrent_claim_has_single_winner() {
        let env = TestEnv::new("concurrent");
        let secrets = env.secrets();
        let mut store = env.store();
        let profile = env.profile(&mut store, "13800000103");
        let mut challenges = Challenges::new(&mut store, &secrets);
        let created = challenges
            .create(platform_challenge(profile), 1_000)
            .unwrap();

        let workers = 6;
        let barrier = Arc::new(Barrier::new(workers));
        let mut handles = Vec::new();
        for index in 0..workers {
            let db_path = env.db_path.clone();
            let key_path = env.key_path.clone();
            let barrier = Arc::clone(&barrier);
            let id = created.id.clone();
            handles.push(thread::spawn(move || {
                let secrets = Secrets::load_or_create(&key_path).unwrap();
                let mut store = Store::open(&db_path).unwrap();
                let mut challenges = Challenges::new(&mut store, &secrets);
                barrier.wait();
                challenges.claim(&id, &format!("solver-{index}"), 1_010)
            }));
        }
        let mut granted = 0;
        let mut rejected = 0;
        for handle in handles {
            match handle.join().unwrap() {
                Ok(challenge) => {
                    assert_eq!(challenge.state, ChallengeState::Solving);
                    granted += 1;
                }
                Err(ChallengeError::Unavailable { .. }) => rejected += 1,
                Err(other) => panic!("意外错误：{other:?}"),
            }
        }
        assert_eq!(granted, 1);
        assert_eq!(rejected, workers - 1);
    }

    #[test]
    fn concurrent_runless_scope_create_has_single_winner() {
        let env = TestEnv::new("concurrent-scope");
        let mut store = env.store();
        let profile = env.profile(&mut store, "13800000109");
        drop(store);
        let asset = payload().assets[0].clone();

        let workers = 6;
        let barrier = Arc::new(Barrier::new(workers));
        let mut handles = Vec::new();
        for _ in 0..workers {
            let db_path = env.db_path.clone();
            let key_path = env.key_path.clone();
            let barrier = Arc::clone(&barrier);
            let asset = asset.clone();
            handles.push(thread::spawn(move || {
                let secrets = Secrets::load_or_create(&key_path).unwrap();
                let store = Store::open(&db_path).unwrap();
                barrier.wait();
                let tx = store.begin_immediate().unwrap();
                let created =
                    crate::kernel::read_challenge::ensure_runless_platform_challenge_in_tx(
                        &tx,
                        &store,
                        &secrets,
                        crate::kernel::read_challenge::ReadChallengeSpec {
                            profile_id: profile,
                            command_id: "course.list",
                            scope: "read.antispider:course.list",
                            asset,
                            now: 1_000,
                        },
                    )
                    .unwrap();
                tx.commit().unwrap();
                created.id
            }));
        }
        let ids: Vec<String> = handles
            .into_iter()
            .map(|handle| handle.join().unwrap())
            .collect();
        let first_id = &ids[0];
        assert!(
            ids.iter().all(|id| id == first_id),
            "并发创建应全部返回同一条 challenge"
        );
        let store = Store::open(&env.db_path).unwrap();
        let total: i64 = store
            .conn()
            .query_row("SELECT COUNT(*) FROM captchas", [], |row| row.get(0))
            .unwrap();
        assert_eq!(total, 1, "并发创建只能落一行");
        let rows = store
            .open_captcha_for_scope(
                profile,
                CaptchaPurpose::Platform,
                "read.antispider:course.list",
                1_000,
            )
            .unwrap();
        assert_eq!(rows.map(|row| row.id), Some(first_id.clone()));
    }

    #[test]
    fn wrong_answer_returns_pending_then_fails_and_clears_context() {
        let env = TestEnv::new("wrong");
        let secrets = env.secrets();
        let mut store = env.store();
        let mut challenges = Challenges::new(&mut store, &secrets);
        let created = challenges.create(login_challenge(None), 1_000).unwrap();
        assert_eq!(created.state, ChallengeState::Pending);

        challenges.claim(&created.id, "agent", 1_000).unwrap();
        let first = challenges.reject(&created.id, "agent", 1_001, 2).unwrap();
        assert_eq!(first.state, ChallengeState::Pending);
        assert_eq!(first.attempts, 1);
        assert!(first.solver.is_empty());
        assert_eq!(first.lease_until, None);
        let raw = env.raw_captcha(&created.id);
        assert!(raw.context_enc.is_some(), "回到 pending 时保留登录上下文");

        challenges.claim(&created.id, "http:vision", 1_002).unwrap();
        let failed = challenges
            .reject(&created.id, "http:vision", 1_003, 2)
            .unwrap();
        assert_eq!(failed.state, ChallengeState::Failed);
        assert_eq!(failed.attempts, 2);
        assert_eq!(failed.failed_at, Some(1_003));
        let raw = env.raw_captcha(&created.id);
        assert!(raw.context_enc.is_none(), "终态必须清空 context_enc");

        // 终态之后任何认领都被拒。
        let err = challenges.claim(&created.id, "agent", 1_004).unwrap_err();
        assert!(matches!(err, ChallengeError::Unavailable { ref state, .. } if state == "failed"));
    }

    #[test]
    fn complete_consumes_and_open_context_requires_lease() {
        let env = TestEnv::new("complete");
        let secrets = env.secrets();
        let mut store = env.store();
        let profile = env.profile(&mut store, "13800000104");
        let mut challenges = Challenges::new(&mut store, &secrets);
        let created = challenges.create(login_challenge(None), 1_000).unwrap();

        assert!(matches!(
            challenges.open_context(&created.id, "agent", 1_000),
            Err(ChallengeError::Unavailable { .. })
        ));
        challenges.claim(&created.id, "agent", 1_000).unwrap();
        assert!(matches!(
            challenges.open_context(&created.id, "other", 1_000),
            Err(ChallengeError::Unavailable { .. })
        ));
        let context = challenges
            .open_context(&created.id, "agent", 1_010)
            .unwrap()
            .expect("登录上下文");
        assert_eq!(context, b"cookie=login-state; form=step2");

        let consumed = challenges.complete(&created.id, "agent", 1_011).unwrap();
        assert_eq!(consumed.state, ChallengeState::Consumed);
        assert_eq!(consumed.consumed_at, Some(1_011));
        let raw = env.raw_captcha(&created.id);
        assert!(raw.context_enc.is_none(), "consumed 后清空 context_enc");

        // 非登录挑战没有上下文。
        let platform = challenges
            .create(platform_challenge(profile), 1_000)
            .unwrap();
        challenges.claim(&platform.id, "agent", 1_000).unwrap();
        assert_eq!(
            challenges
                .open_context(&platform.id, "agent", 1_000)
                .unwrap(),
            None
        );
    }

    #[test]
    fn release_lease_does_not_count_an_attempt() {
        let env = TestEnv::new("release");
        let secrets = env.secrets();
        let mut store = env.store();
        let profile = env.profile(&mut store, "13800000105");
        let mut challenges = Challenges::new(&mut store, &secrets);
        let created = challenges
            .create(platform_challenge(profile), 1_000)
            .unwrap();

        challenges.claim(&created.id, "http:vision", 1_000).unwrap();
        let released = challenges
            .release_lease(&created.id, "http:vision", 1_005)
            .unwrap();
        assert_eq!(released.state, ChallengeState::Pending);
        assert_eq!(released.attempts, 0);
        assert!(released.solver.is_empty());

        // 非持有者不能释放。
        challenges.claim(&created.id, "agent", 1_006).unwrap();
        assert!(matches!(
            challenges.release_lease(&created.id, "other", 1_007),
            Err(ChallengeError::Unavailable { .. })
        ));

        // 过期行在释放/认领时落为 expired。
        let expiring = challenges
            .create(
                NewChallenge {
                    expires_at: 1_050,
                    ..platform_challenge(profile)
                },
                1_000,
            )
            .unwrap();
        challenges.claim(&expiring.id, "agent", 1_010).unwrap();
        assert_eq!(
            challenges.get(&expiring.id).unwrap().unwrap().state,
            ChallengeState::Solving
        );
        let err = challenges
            .release_lease(&expiring.id, "agent", 1_050)
            .unwrap_err();
        assert!(matches!(err, ChallengeError::Unavailable { ref state, .. } if state == "expired"));
        let raw = env.raw_captcha(&expiring.id);
        assert_eq!(raw.state, CaptchaState::Expired);
        assert!(raw.context_enc.is_none());
    }

    #[test]
    fn reap_reclaims_expired_leases_and_expires_due_rows() {
        let env = TestEnv::new("reap");
        let secrets = env.secrets();
        let mut store = env.store();
        let profile = env.profile(&mut store, "13800000106");
        let mut challenges = Challenges::new(&mut store, &secrets);

        let solving = challenges
            .create(platform_challenge(profile), 1_000)
            .unwrap();
        challenges.claim(&solving.id, "agent", 1_000).unwrap();

        let expiring = challenges
            .create(
                NewChallenge {
                    expires_at: 1_020,
                    ..platform_challenge(profile)
                },
                1_000,
            )
            .unwrap();
        challenges.claim(&expiring.id, "agent", 1_000).unwrap();

        let fresh = challenges
            .create(platform_challenge(profile), 1_000)
            .unwrap();

        let report = challenges.reap(1_035).unwrap();
        assert!(report.expired.contains(&expiring.id));
        assert!(!report.expired.contains(&solving.id));
        assert!(report.reclaimed.contains(&solving.id));
        assert!(!report.reclaimed.contains(&fresh.id));

        let reclaimed = challenges.get(&solving.id).unwrap().unwrap();
        assert_eq!(reclaimed.state, ChallengeState::Pending);
        assert!(reclaimed.solver.is_empty());
        assert_eq!(reclaimed.lease_until, None);

        let expired = challenges.get(&expiring.id).unwrap().unwrap();
        assert_eq!(expired.state, ChallengeState::Expired);
        let raw = env.raw_captcha(&expiring.id);
        assert!(raw.context_enc.is_none());

        // 回收后可重新认领。
        let again = challenges.claim(&solving.id, "human", 1_036).unwrap();
        assert_eq!(again.solver, "human");

        // 全部空闲时报告为空。
        let empty = challenges.reap(1_037).unwrap();
        assert!(empty.expired.is_empty());
        assert!(empty.reclaimed.is_empty());
    }

    #[test]
    fn list_open_filters_profile_run_and_unbound_login() {
        let env = TestEnv::new("list");
        let secrets = env.secrets();
        let mut store = env.store();
        let first = env.profile(&mut store, "13800000107");
        let second = env.profile(&mut store, "13800000108");
        let mut challenges = Challenges::new(&mut store, &secrets);

        let a = challenges.create(platform_challenge(first), 1_000).unwrap();
        let b = challenges
            .create(platform_challenge(second), 1_000)
            .unwrap();
        let login = challenges.create(login_challenge(None), 1_000).unwrap();

        let first_open = challenges.list_open(Some(first), None, 1_010).unwrap();
        let first_ids: Vec<&str> = first_open.iter().map(|c| c.id.as_str()).collect();
        assert_eq!(first_ids, vec![a.id.as_str()]);
        let second_open = challenges.list_open(Some(second), None, 1_010).unwrap();
        assert_eq!(second_open.len(), 1);
        assert_eq!(second_open[0].id, b.id);
        let login_open = challenges.list_open(None, None, 1_010).unwrap();
        assert_eq!(login_open.len(), 1);
        assert_eq!(login_open[0].id, login.id);

        let run_open = challenges
            .list_open(Some(first), Some("run-1"), 1_010)
            .unwrap();
        assert_eq!(run_open.len(), 1);
        let other_run = challenges
            .list_open(Some(first), Some("run-2"), 1_010)
            .unwrap();
        assert!(other_run.is_empty());

        // 过期行不出现在待解列表里。
        let later = challenges.list_open(Some(first), None, 2_000).unwrap();
        assert!(later.is_empty());
    }

    #[test]
    fn safe_view_converts_to_contracts_without_context() {
        let env = TestEnv::new("contracts");
        let secrets = env.secrets();
        let mut store = env.store();
        let mut challenges = Challenges::new(&mut store, &secrets);
        let login = challenges.create(login_challenge(None), 1_000).unwrap();

        let pending = login.to_pending();
        assert_eq!(pending.id, login.id);
        assert_eq!(pending.purpose, ChallengePurpose::Login);
        assert_eq!(pending.attempts, 0);
        assert!(!format!("{pending:?}").contains("login-state"));

        let response = login.to_response(NextStep::Retry { after_s: 5 });
        assert_eq!(response.schema_version, ChallengeVersion);
        assert_eq!(response.id, login.id);
        assert_eq!(response.next, NextStep::Retry { after_s: 5 });

        let result = login.to_result(Some(NextStep::Retry { after_s: 1 }));
        assert_eq!(result.schema_version, ChallengeResultVersion);
        assert_eq!(result.state, ChallengeState::Pending);
        assert_eq!(result.purpose, ChallengePurpose::Login);
    }

    #[test]
    fn errors_map_to_kernel_error_without_leaking_context() {
        let env = TestEnv::new("errors");
        let secrets = env.secrets();
        let mut store = env.store();
        let mut challenges = Challenges::new(&mut store, &secrets);
        let login = challenges.create(login_challenge(None), 1_000).unwrap();

        let err = KernelError::from(ChallengeError::Unavailable {
            id: login.id.clone(),
            state: "pending".to_string(),
        });
        assert_eq!(err.code(), ErrorCode::Conflict);
        let err = KernelError::from(ChallengeError::NotFound {
            id: "missing".to_string(),
        });
        assert_eq!(err.code(), ErrorCode::NotFound);
        let err = KernelError::from(ChallengeError::InvalidPayload {
            id: login.id.clone(),
            message: "bad".to_string(),
        });
        assert_eq!(err.code(), ErrorCode::ValidationFailed);

        // 用一个错误密钥解密另一个密钥创建的上下文必须报 ContextUnavailable。
        let other_key = env.dir.join("other.key");
        let other_secrets = Secrets::load_or_create(&other_key).unwrap();
        challenges.claim(&login.id, "agent", 1_000).unwrap();
        let other_challenges = Challenges::new(&mut store, &other_secrets);
        assert!(matches!(
            other_challenges.open_context(&login.id, "agent", 1_000),
            Err(ChallengeError::ContextUnavailable { .. })
        ));
    }
}
