//! 挑战生命周期：创建、认领、提交尝试、过期与释放。

use std::fmt;

use rusqlite::{OptionalExtension, Transaction, TransactionBehavior, params};
use serde_json::json;

use xxt_core::contract::v2::{
    ChallengePayload, ChallengePending, ChallengePurpose, ChallengeResponse, ChallengeResult,
    ChallengeResultVersion, ChallengeState, ChallengeVersion, NextStep,
};

use crate::kernel::error::{ErrorCode, KernelError};
use crate::kernel::secrets::{Secrets, SecretsError};
use crate::kernel::store::{
    CAPTCHA_LEASE_SECS, Captcha, CaptchaPurpose, CaptchaState, NewCaptcha, Store, StoreError,
};

pub const DEFAULT_MAX_ATTEMPTS: i64 = 3;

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

fn unavailable_kernel_error(id: &str, state: &str) -> KernelError {
    KernelError::new(
        ErrorCode::Conflict,
        format!("challenge {id} 当前不可操作（状态 {state}）"),
    )
    .with_details(json!({ "state": state }))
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
            ChallengeError::Unavailable { id, state } => unavailable_kernel_error(&id, &state),
            ChallengeError::ContextUnavailable { id } => {
                KernelError::internal(format!("challenge {id} 的登录上下文不可用"))
            }
            ChallengeError::Secrets(err) => err.into(),
            ChallengeError::Store(StoreError::NotFound { entity, id }) => {
                KernelError::new(ErrorCode::NotFound, format!("找不到 {entity}：{id}"))
            }
            ChallengeError::Store(StoreError::CaptchaUnavailable { id, state }) => {
                unavailable_kernel_error(&id, &state)
            }
            ChallengeError::Store(StoreError::InvalidInput(message)) => {
                KernelError::new(ErrorCode::InvalidArgs, message)
            }
            ChallengeError::Store(other) => KernelError::internal(other.to_string()),
            ChallengeError::Sqlite(err) => {
                KernelError::internal(format!("读写 captchas 失败：{err}"))
            }
        }
    }
}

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
        let context = self
            .context
            .as_ref()
            .map(|bytes| format!("<{} bytes redacted>", bytes.len()));
        f.debug_struct("NewChallenge")
            .field("profile_id", &self.profile_id)
            .field("run_id", &self.run_id)
            .field("purpose", &self.purpose)
            .field("kind", &self.kind)
            .field("scope", &self.scope)
            .field("payload", &self.payload)
            .field("context", &context)
            .field("expires_at", &self.expires_at)
            .finish()
    }
}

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

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ReapReport {
    pub expired: Vec<String>,
    pub reclaimed: Vec<String>,
}

impl Challenge {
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

    pub fn to_response(&self, next: NextStep) -> ChallengeResponse {
        ChallengeResponse {
            schema_version: ChallengeVersion,
            id: self.id.clone(),
            kind: self.kind.clone(),
            payload: self.payload.clone(),
            next,
        }
    }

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

pub struct Challenges<'a> {
    store: &'a mut Store,
    secrets: &'a Secrets,
}

impl<'a> Challenges<'a> {
    pub fn new(store: &'a mut Store, secrets: &'a Secrets) -> Self {
        Self { store, secrets }
    }

    pub fn create(&mut self, new: NewChallenge, now: i64) -> Result<Challenge, ChallengeError> {
        let prepared = prepare_new_challenge(self.secrets, new, now)?;
        let row = self.store.create_captcha(prepared, now)?;
        row_to_view(row)
    }

    pub fn get(&self, id: &str) -> Result<Option<Challenge>, ChallengeError> {
        self.store.captcha(id)?.map(row_to_view).transpose()
    }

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
        let ids = rows.collect::<Result<Vec<String>, _>>()?;
        drop(stmt);
        let mut challenges = Vec::with_capacity(ids.len());
        for id in ids {
            if let Some(row) = self.store.captcha(&id)? {
                challenges.push(row_to_view(row)?);
            }
        }
        Ok(challenges)
    }

    pub fn claim(&mut self, id: &str, solver: &str, now: i64) -> Result<Challenge, ChallengeError> {
        let row = self
            .store
            .claim_captcha(id, solver, now, CAPTCHA_LEASE_SECS)?;
        row_to_view(row)
    }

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

    pub fn complete(
        &mut self,
        id: &str,
        solver: &str,
        now: i64,
    ) -> Result<Challenge, ChallengeError> {
        let row = self.store.complete_captcha(id, solver, now)?;
        row_to_view(row)
    }

    pub fn fail(&mut self, id: &str, solver: &str, now: i64) -> Result<Challenge, ChallengeError> {
        let row = self.store.fail_captcha(id, solver, now)?;
        row_to_view(row)
    }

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
        let Some(state) = state else {
            return Err(ChallengeError::NotFound { id: id.to_string() });
        };
        let state = if expired == 1 {
            CaptchaState::Expired.as_str().to_string()
        } else {
            state
        };
        Err(ChallengeError::Unavailable {
            id: id.to_string(),
            state,
        })
    }

    pub fn reap(&mut self, now: i64) -> Result<ReapReport, ChallengeError> {
        let tx = Transaction::new_unchecked(self.store.conn(), TransactionBehavior::Immediate)?;
        let expired = sweep_captchas(
            &tx,
            now,
            "SELECT id FROM captchas
             WHERE state IN ('pending', 'solving') AND expires_at <= ?1
             ORDER BY id ASC",
            "UPDATE captchas
             SET state = 'expired', lease_until = NULL, context_enc = NULL
             WHERE id = ?1 AND state IN ('pending', 'solving') AND expires_at <= ?2",
        )?;
        let reclaimed = sweep_captchas(
            &tx,
            now,
            "SELECT id FROM captchas
             WHERE state = 'solving' AND (lease_until IS NULL OR lease_until <= ?1)
               AND expires_at > ?1
             ORDER BY id ASC",
            "UPDATE captchas
             SET state = 'pending', solver = '', lease_until = NULL
             WHERE id = ?1 AND state = 'solving'
               AND (lease_until IS NULL OR lease_until <= ?2)
               AND expires_at > ?2",
        )?;
        tx.commit()?;
        Ok(ReapReport { expired, reclaimed })
    }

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

fn sweep_captchas(
    tx: &Transaction<'_>,
    now: i64,
    select_sql: &str,
    update_sql: &str,
) -> Result<Vec<String>, rusqlite::Error> {
    let ids = {
        let mut stmt = tx.prepare(select_sql)?;
        let rows = stmt.query_map(params![now], |row| row.get::<_, String>(0))?;
        rows.collect::<Result<Vec<String>, _>>()?
    };
    let mut changed = Vec::new();
    for id in ids {
        if tx.execute(update_sql, params![id, now])? == 1 {
            changed.push(id);
        }
    }
    Ok(changed)
}

fn prepare_new_challenge(
    secrets: &Secrets,
    new: NewChallenge,
    now: i64,
) -> Result<NewCaptcha, ChallengeError> {
    for (field, value) in [("kind", &new.kind), ("scope", &new.scope)] {
        if value.trim().is_empty() {
            return Err(ChallengeError::InvalidInput(format!("{field} 不能为空")));
        }
    }
    if let Some(profile_id) = new.profile_id
        && profile_id <= 0
    {
        return Err(ChallengeError::InvalidInput(format!(
            "profile_id 必须为正整数：{profile_id}"
        )));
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

pub(crate) const ANTISPIDER_KIND: &str = "image";
pub(crate) const ANTISPIDER_TTL_SECS: i64 = 5 * 60;
pub(crate) const ANTISPIDER_VERIFIER_CONTEXT: &[u8] = br#"{"verifier":"antispider"}"#;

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
    use super::*;
    use crate::kernel::store::NewProfile;
    use serde_json::Value;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU32, Ordering};
    use xxt_core::contract::v2::ChallengeAsset;
    static NEXT: AtomicU32 = AtomicU32::new(0);
    struct TestEnv {
        dir: PathBuf,
        db_path: PathBuf,
        key_path: PathBuf,
    }
    impl TestEnv {
        fn new(tag: &str) -> Self {
            let dir = std::env::temp_dir().join(format!(
                "xxt-kernel-challenge-test-{}-{tag}-{}",
                std::process::id(),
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
        assert!(!format!("{created:?}").contains("context_enc"));
        let login = challenges.create(login_challenge(None), 1_000).unwrap();
        assert_eq!(login.profile_id, None);
        let raw = env.raw_captcha(&login.id);
        let context_enc = raw.context_enc.clone().expect("登录上下文必须加密");
        assert!(!context_enc.is_empty());
        assert!(
            !context_enc
                .windows(b"cookie=login-state".len())
                .any(|w| w == b"cookie=login-state")
        );
        let mut with_context = platform_challenge(profile);
        with_context.context = Some(b"{\"verifier\":\"antispider\"}".to_vec());
        let marked = challenges
            .create(with_context, 1_000)
            .expect("平台挑战可存加密 context");
        let marked_enc = env
            .raw_captcha(&marked.id)
            .context_enc
            .expect("验证器标记必须加密入库");
        assert!(
            !marked_enc
                .windows(b"antispider".len())
                .any(|w| w == b"antispider")
        );
        let mut unbound = platform_challenge(profile);
        unbound.profile_id = None;
        assert!(matches!(
            challenges.create(unbound, 1_000),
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
        let mut empty_scope = platform_challenge(profile);
        empty_scope.scope = String::new();
        assert!(matches!(
            challenges.create(empty_scope, 1_000),
            Err(ChallengeError::InvalidInput(_))
        ));
        assert!(matches!(
            challenges.create(login_challenge(Some(0)), 1_000),
            Err(ChallengeError::InvalidInput(_))
        ));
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
        assert!(
            env.raw_captcha(&created.id).context_enc.is_some(),
            "回到 pending 时保留登录上下文"
        );
        challenges.claim(&created.id, "http:vision", 1_002).unwrap();
        let failed = challenges
            .reject(&created.id, "http:vision", 1_003, 2)
            .unwrap();
        assert_eq!(failed.state, ChallengeState::Failed);
        assert_eq!(failed.attempts, 2);
        assert_eq!(failed.failed_at, Some(1_003));
        assert!(
            env.raw_captcha(&created.id).context_enc.is_none(),
            "终态必须清空 context_enc"
        );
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
        assert_eq!(
            challenges
                .open_context(&created.id, "agent", 1_010)
                .unwrap()
                .as_deref(),
            Some(b"cookie=login-state; form=step2".as_slice())
        );
        let consumed = challenges.complete(&created.id, "agent", 1_011).unwrap();
        assert_eq!(consumed.state, ChallengeState::Consumed);
        assert_eq!(consumed.consumed_at, Some(1_011));
        assert!(
            env.raw_captcha(&created.id).context_enc.is_none(),
            "consumed 后清空 context_enc"
        );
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
        assert!(env.raw_captcha(&expiring.id).context_enc.is_none());
        assert_eq!(
            challenges
                .claim(&solving.id, "human", 1_036)
                .unwrap()
                .solver,
            "human"
        );
        let empty = challenges.reap(1_037).unwrap();
        assert!(empty.expired.is_empty());
        assert!(empty.reclaimed.is_empty());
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
        let other_secrets = Secrets::load_or_create(env.dir.join("other.key")).unwrap();
        challenges.claim(&login.id, "agent", 1_000).unwrap();
        let other_challenges = Challenges::new(&mut store, &other_secrets);
        assert!(matches!(
            other_challenges.open_context(&login.id, "agent", 1_000),
            Err(ChallengeError::ContextUnavailable { .. })
        ));
    }
}
