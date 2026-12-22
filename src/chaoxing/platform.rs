//! Chaoxing Platform：在 `proto::Session` 之上加会话池、加密 cookie 持久化与挑战校验。
//!
//! - 每个 profile 一个 `tokio::sync::Mutex<SessionSlot>`：同一 profile 的登录、探测、验证码
//!   校验串行执行，避免并发请求用旧 cookie 互相覆盖；不同 profile 可并行。
//! - cookie jar 序列化为 JSON 后经 `Secrets` 的 AES-GCM 加密，AAD 绑定手机号
//!   （`xxt.profile.cookies/v1/<phone>`），写入 `profiles.cookie_blob_enc`。换主密钥或换手机号
//!   都无法解密旧密文。
//! - 登录 / 探测只复用 `proto::session::Session` 的已取证协议，不重写登录加密。
//! - 登录二次校验（短信 / 图形验证码后的续跑）没有取证协议：`ProtoChallengeVerifier` 对
//!   `purpose=login` 明确返回 `Unsupported` 并标记未验证，不伪造 challenge 响应。

macro_rules! ojson {
    ($($tt:tt)*) => { serde_json::json!({ $($tt)* }) };
}
macro_rules! fail {
    ($e:expr $(,)?) => {
        return Err($e)
    };
}
use super::assets::resolve_location;
use super::dowork::{parse_dowork, parse_dowork_doc, DoworkPage};
use super::transport::{AuthorizedTransport, GateTransport};
use crate::kernel::command::BoxFuture;
use crate::kernel::error::{ErrorCode, KernelError, NextStep};
use crate::kernel::gate::Gate;
use crate::kernel::secrets::Secrets;
use crate::kernel::store::{NewProfile, Profile, Store};
use crate::proto::endpoints;
use crate::proto::error::ProtoError;
use crate::proto::model::{
    ChapterTree, Course, HomeworkList, HomeworkMeta, HwResultPage, Material, Schedule, SubmitForm,
    SubmitOutcome, UploadContext, ValidationStatus, VerifyCodeOutcome,
};
use crate::proto::parse::parse_html;
use crate::proto::parse::work_form::parse_work_form_doc;
use crate::proto::session::{CookieJar, LoginState, Session};
use crate::proto::transport::{is_antispider, is_login_location, is_login_page, Method};
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashMap};
use std::io::Read;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};
use xxt_core::contract::v2::{ChallengePayload, ChallengePurpose, ValidatedArtifact};
fn invalid(msg: impl Into<String>) -> KernelError {
    KernelError::invalid_args(msg)
}
fn not_found(msg: impl Into<String>) -> KernelError {
    KernelError::new(ErrorCode::NotFound, msg)
}
fn forbidden(msg: impl Into<String>) -> KernelError {
    KernelError::new(ErrorCode::Forbidden, msg)
}
fn fix(err: KernelError, hint: impl Into<String>) -> KernelError {
    err.with_next(NextStep::Fix { hint: hint.into() })
}
fn err_fix(code: ErrorCode, msg: impl Into<String>, hint: impl Into<String>) -> KernelError {
    fix(KernelError::new(code, msg), hint)
}
fn profile_missing(profile_id: i64) -> KernelError {
    not_found(format!("找不到 profile：{profile_id}"))
}
macro_rules! reload_slot {
    ($self:expr, $store:expr, $guard:expr, $current:expr) => {
        if needs_reload(&$guard, $current) {
            match $self.load_ready_session($store, $current.id) {
                Ok(slot) => *$guard = slot,
                Err(err) => {
                    *$guard = SessionSlot::Empty;
                    return Err(err);
                }
            }
        }
    };
}
pub const LOGIN_GATE_PROFILE_ID: i64 = i64::MAX;
pub const COOKIE_AAD_PREFIX: &str = "xxt.profile.cookies/v1/";
enum SessionSlot {
    Empty,
    Ready {
        phone: String,
        cookie_blob: Vec<u8>,
        session: Session<GateTransport>,
    },
}
pub struct LoginInput<'a> {
    pub phone: &'a str,
    pub password: &'a str,
    pub allow_create: bool,
    pub requested_profile: Option<i64>,
}
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlatformLogin {
    pub profile: Profile,
    pub created: bool,
    pub cookie_updated: bool,
}
pub struct CookieImportInput<'a> {
    pub phone: &'a str,
    pub requested_profile: Option<i64>,
    pub allow_create: bool,
    pub replace: bool,
}
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CookieImportOutcome {
    pub profile: Profile,
    pub created: bool,
    pub cookie_updated: bool,
}
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProbeOutcome {
    pub logged_in: bool,
    pub name: Option<String>,
    pub cookie_updated: bool,
}
struct ProbeSlotOutcome {
    state: LoginState,
    rotated: bool,
}
pub struct WorkPage {
    pub page: DoworkPage,
    pub form: SubmitForm,
    pub upload: UploadContext,
    pub url: String,
}
pub struct VerifyRequest {
    pub profile_id: i64,
    pub purpose: ChallengePurpose,
    pub kind: String,
    pub scope: String,
    pub payload: ChallengePayload,
    pub answer: Value,
    pub context: Option<Vec<u8>>,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VerifyDecision {
    Accepted,
    Rejected,
}
pub trait ChallengeVerifier: Send + Sync {
    fn verify<'a>(
        &'a self,
        platform: &'a Platform,
        store: &'a mut Store,
        request: &'a VerifyRequest,
    ) -> BoxFuture<'a, Result<VerifyDecision, KernelError>>;
}
pub struct ProtoChallengeVerifier;
impl ChallengeVerifier for ProtoChallengeVerifier {
    fn verify<'a>(
        &'a self,
        platform: &'a Platform,
        store: &'a mut Store,
        request: &'a VerifyRequest,
    ) -> BoxFuture<'a, Result<VerifyDecision, KernelError>> {
        Box::pin(async move {
            if request.purpose == ChallengePurpose::Login {
                fail! { err_fix(ErrorCode::Unsupported, "登录二次校验协议尚未取证，xxt 无法自动校验该 challenge", "请在浏览器完成登录二次校验；该能力标记为未验证",) .with_details(json!({"protocol": "unverified"})) };
            }
            if request.kind != "image" {
                fail! { KernelError::new(ErrorCode::Unsupported, format!("暂不支持校验该类型的平台挑战：{}", request.kind),) .with_details(json!({"kind": request.kind})) };
            }
            if is_antispider_verify_request(request) {
                platform.verify_antispider(store, request).await
            } else {
                platform.verify_work_code(store, request).await
            }
        })
    }
}
pub struct Platform {
    gate: Arc<Gate>,
    secrets: Arc<Secrets>,
    transport: Arc<dyn AuthorizedTransport>,
    sessions: Mutex<HashMap<i64, Arc<tokio::sync::Mutex<SessionSlot>>>>,
    verifier: Arc<dyn ChallengeVerifier>,
}
fn resolve_login_target(
    store: &Store,
    phone: &str,
    allow_create: bool,
    requested: Option<i64>,
    hint: &str,
) -> Result<Option<Profile>, KernelError> {
    let existing = store.profile_by_phone(phone)?;
    if existing.is_none() && !allow_create {
        fail! { err_fix(ErrorCode::Forbidden, "新增手机号 profile 仅允许本机 CLI 执行", hint,) };
    }
    if let Some(requested) = requested {
        match &existing {
            Some(profile) if profile.id != requested => {
                return Err(forbidden("请求指定的 profile 与手机号不匹配"));
            }
            None => {
                if store.profile(requested)?.is_some() {
                    return Err(forbidden("请求指定的 profile 与手机号不匹配"));
                }
                return Err(not_found(format!("找不到 profile：{requested}")));
            }
            Some(_) => {}
        }
    }
    Ok(existing)
}
pub(super) fn require_profile(store: &Store, profile_id: i64) -> Result<Profile, KernelError> {
    store
        .profile(profile_id)?
        .ok_or_else(|| profile_missing(profile_id))
}
fn verify_answer(request: &VerifyRequest) -> Result<&str, KernelError> {
    let answer = request
        .answer
        .as_str()
        .ok_or_else(|| {
            err_fix(
                ErrorCode::ValidationFailed,
                "验证码答案必须是字符串",
                "在 answer.json 的 answer 字段提供字符串答案",
            )
        })?
        .trim();
    if answer.is_empty() || answer.chars().count() > 8 {
        fail! { KernelError::new(ErrorCode::ValidationFailed, "验证码答案长度应为 1 到 8 个字符",) };
    }
    Ok(answer)
}
fn needs_reload(slot: &SessionSlot, current: &Profile) -> bool {
    match slot {
        SessionSlot::Ready {
            phone, cookie_blob, ..
        } => phone != &current.phone || cookie_blob != &current.cookie_blob_enc,
        SessionSlot::Empty => true,
    }
}
impl Platform {
    pub fn new(
        gate: Arc<Gate>,
        secrets: Arc<Secrets>,
        transport: Arc<dyn AuthorizedTransport>,
    ) -> Self {
        Self {
            gate,
            secrets,
            transport,
            sessions: Mutex::new(HashMap::new()),
            verifier: Arc::new(ProtoChallengeVerifier),
        }
    }
    pub fn http(gate: Arc<Gate>, secrets: Arc<Secrets>) -> Result<Self, KernelError> {
        let transport = super::transport::HttpAuthorizedTransport::new()
            .map_err(|err| KernelError::internal(format!("初始化 HTTP 传输失败：{err}")))?;
        Ok(Self::new(gate, secrets, Arc::new(transport)))
    }
    pub fn with_verifier(mut self, verifier: Arc<dyn ChallengeVerifier>) -> Self {
        self.verifier = verifier;
        self
    }
    fn slot(&self, key: i64) -> Arc<tokio::sync::Mutex<SessionSlot>> {
        let mut sessions = self
            .sessions
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        Arc::clone(
            sessions
                .entry(key)
                .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(SessionSlot::Empty))),
        )
    }
    fn gate_transport(&self, profile_id: i64) -> GateTransport {
        GateTransport::new(
            Arc::clone(&self.gate),
            Arc::clone(&self.transport),
            profile_id,
        )
    }
    fn new_session(&self, profile_id: i64, jar: CookieJar) -> Session<GateTransport> {
        Session::with_jar(self.gate_transport(profile_id), jar)
    }
    pub(crate) async fn with_session<T, E, F>(
        &self,
        store: &mut Store,
        profile_id: i64,
        action: &str,
        f: F,
    ) -> Result<T, E>
    where
        E: From<KernelError>,
        F: for<'a> FnOnce(&'a mut Session<GateTransport>, &'a str) -> BoxFuture<'a, Result<T, E>>,
    {
        let current = require_profile(store, profile_id)?;
        let slot_mutex = self.slot(current.id);
        let mut guard = slot_mutex.lock().await;
        if needs_reload(&guard, &current) {
            *guard = self
                .load_ready_session(store, current.id)
                .map_err(E::from)?;
        }
        let revision = match &*guard {
            SessionSlot::Ready { session, .. } => {
                if session.jar().is_empty() {
                    return Err(E::from(not_logged_in(action)));
                }
                session.jar().revision()
            }
            SessionSlot::Empty => {
                return Err(E::from(KernelError::internal("会话槽未初始化")));
            }
        };
        let result = {
            let SessionSlot::Ready { session, phone, .. } = &mut *guard else {
                unreachable!("上方已确认会话槽已初始化");
            };
            f(session, phone.as_str()).await
        };
        let rotated = match &*guard {
            SessionSlot::Ready { session, .. } => session.jar().revision() != revision,
            SessionSlot::Empty => false,
        };
        let persisted = if rotated {
            self.persist_rotated_session(store, &mut guard, current.id)
                .map(|_| ())
        } else {
            Ok(())
        };
        let value = result?;
        persisted?;
        Ok(value)
    }
    pub(crate) fn binary_parts(&self) -> (Arc<Gate>, Arc<dyn AuthorizedTransport>) {
        (Arc::clone(&self.gate), Arc::clone(&self.transport))
    }
    fn encode_session_blob(
        &self,
        slot: &mut SessionSlot,
        phone: &str,
    ) -> Result<Vec<u8>, KernelError> {
        let SessionSlot::Ready { session, .. } = &mut *slot else {
            return Err(KernelError::internal("会话槽未初始化"));
        };
        let encoded = encode_cookies(&self.secrets, phone, session.jar());
        if encoded.is_err() {
            *slot = SessionSlot::Empty;
        }
        encoded
    }
    fn persist_rotated_session(
        &self,
        store: &mut Store,
        slot: &mut SessionSlot,
        profile_id: i64,
    ) -> Result<bool, KernelError> {
        let blob = match &*slot {
            SessionSlot::Ready { phone, session, .. } => {
                encode_cookies(&self.secrets, phone, session.jar())
            }
            SessionSlot::Empty => {
                return Err(KernelError::internal("会话槽未初始化，无法写回 cookie"));
            }
        };
        let blob = match blob {
            Ok(blob) => blob,
            Err(err) => {
                *slot = SessionSlot::Empty;
                return Err(err);
            }
        };
        let updated = match &*slot {
            SessionSlot::Ready { cookie_blob, .. } => {
                store.update_profile_cookies_if_unchanged(profile_id, cookie_blob, &blob)
            }
            SessionSlot::Empty => unreachable!("上方已确认会话槽已初始化"),
        };
        match updated {
            Ok(true) => {
                if let SessionSlot::Ready { cookie_blob, .. } = slot {
                    *cookie_blob = blob;
                }
                Ok(true)
            }
            Ok(false) => {
                *slot = SessionSlot::Empty;
                Ok(false)
            }
            Err(err) => {
                *slot = SessionSlot::Empty;
                Err(err.into())
            }
        }
    }
    fn persist_if_changed(
        &self,
        store: &mut Store,
        slot: &mut SessionSlot,
        profile_id: i64,
        revision: u64,
    ) -> Result<bool, KernelError> {
        let rotated = match &*slot {
            SessionSlot::Ready { session, .. } => session.jar().revision() != revision,
            SessionSlot::Empty => false,
        };
        if !rotated {
            return Ok(false);
        }
        self.persist_rotated_session(store, slot, profile_id)
    }
    fn load_ready_session(
        &self,
        store: &Store,
        profile_id: i64,
    ) -> Result<SessionSlot, KernelError> {
        let current = require_profile(store, profile_id)?;
        let jar = decode_cookies(&self.secrets, &current.phone, &current.cookie_blob_enc)?;
        let session = self.new_session(current.id, jar);
        Ok(SessionSlot::Ready {
            phone: current.phone,
            cookie_blob: current.cookie_blob_enc,
            session,
        })
    }
    async fn probe_slot(
        &self,
        store: &mut Store,
        slot: &mut SessionSlot,
        action: &str,
        persist_profile: Option<i64>,
        password_for_errors: Option<&str>,
    ) -> Result<ProbeSlotOutcome, KernelError> {
        let revision = match &*slot {
            SessionSlot::Ready { session, .. } => session.jar().revision(),
            SessionSlot::Empty => {
                return Err(KernelError::internal("会话槽未初始化，无法探测"));
            }
        };
        let state = {
            let SessionSlot::Ready { session, phone, .. } = slot else {
                unreachable!("上方已确认会话槽已初始化");
            };
            session.probe().await.map_err(|err| {
                proto_error_to_kernel(err, action, Some(phone.as_str()), password_for_errors)
            })
        };
        let mut rotated = match &*slot {
            SessionSlot::Ready { session, .. } => session.jar().revision() != revision,
            SessionSlot::Empty => false,
        };
        let mut persist_error = None;
        if rotated {
            if let Some(profile_id) = persist_profile {
                match self.persist_rotated_session(store, slot, profile_id) {
                    Ok(true) => {}
                    Ok(false) => rotated = false,
                    Err(err) => persist_error = Some(err),
                }
            }
        }
        let state = state?;
        if let Some(err) = persist_error {
            return Err(err);
        }
        Ok(ProbeSlotOutcome { state, rotated })
    }
    pub async fn login(
        &self,
        store: &mut Store,
        input: LoginInput<'_>,
        now: i64,
    ) -> Result<PlatformLogin, KernelError> {
        let phone = input.phone.trim();
        if phone.is_empty() {
            return Err(invalid("手机号不能为空"));
        }
        if input.password.is_empty() {
            return Err(invalid("密码不能为空"));
        }
        let existing = resolve_login_target(
            store,
            phone,
            input.allow_create,
            input.requested_profile,
            "在运行 xxt 的本机终端执行 xxt login，或先为该手机号建立 profile",
        )?;
        let slot_key = existing
            .as_ref()
            .map(|profile| profile.id)
            .unwrap_or(LOGIN_GATE_PROFILE_ID);
        let slot_mutex = self.slot(slot_key);
        let mut guard = slot_mutex.lock().await;
        let existing_profile = match &existing {
            Some(profile) => {
                let current = require_profile(store, profile.id)?;
                reload_slot! { self, store, guard, &current };
                Some(current)
            }
            None => {
                let session = Session::with_jar(
                    self.gate_transport(LOGIN_GATE_PROFILE_ID),
                    CookieJar::default(),
                );
                *guard = SessionSlot::Ready {
                    phone: phone.to_string(),
                    cookie_blob: Vec::new(),
                    session,
                };
                None
            }
        };
        let login_result = {
            let SessionSlot::Ready { session, .. } = &mut *guard else {
                unreachable!("登录前已初始化会话槽");
            };
            session.login(phone, input.password).await
        };
        if let Err(err) = login_result {
            *guard = SessionSlot::Empty;
            fail! { proto_error_to_kernel(err, "登录", Some(phone), Some(input.password),) };
        }
        let probe = self
            .probe_slot(store, &mut guard, "登录", None, Some(input.password))
            .await;
        let probe = match probe {
            Ok(probe) => probe,
            Err(err) => {
                *guard = SessionSlot::Empty;
                return Err(err);
            }
        };
        let proto_profile = match probe.state {
            LoginState::LoggedIn(profile) => profile,
            LoginState::LoggedOut => {
                *guard = SessionSlot::Empty;
                fail! { err_fix(ErrorCode::Auth, "登录响应成功，但会话探测未登录", "检查网络与平台风控状态后重新执行 xxt login",) .with_details(json!({"session_expired": true})) };
            }
        };
        let blob = self.encode_session_blob(&mut guard, phone)?;
        match existing_profile {
            Some(current) => {
                let updated = match store.update_profile_login(
                    current.id,
                    &proto_profile.uid,
                    &proto_profile.fid,
                    &blob,
                    proto_profile.name.as_deref(),
                    now,
                ) {
                    Ok(profile) => profile,
                    Err(err) => {
                        *guard = SessionSlot::Empty;
                        return Err(err.into());
                    }
                };
                if let SessionSlot::Ready { cookie_blob, .. } = &mut *guard {
                    *cookie_blob = blob;
                }
                Ok(PlatformLogin {
                    profile: updated,
                    created: false,
                    cookie_updated: true,
                })
            }
            None => {
                let new = NewProfile {
                    phone: phone.to_string(),
                    name: proto_profile.name.clone().unwrap_or_default(),
                    uid: proto_profile.uid,
                    fid: proto_profile.fid,
                    cookie_blob_enc: blob,
                };
                let created = match store.create_profile_logged_in(new, now) {
                    Ok(profile) => profile,
                    Err(err) => {
                        *guard = SessionSlot::Empty;
                        return Err(err.into());
                    }
                };
                *guard = SessionSlot::Empty;
                Ok(PlatformLogin {
                    profile: created,
                    created: true,
                    cookie_updated: true,
                })
            }
        }
    }
    pub async fn import_cookies(
        &self,
        store: &mut Store,
        input: CookieImportInput<'_>,
        jar: CookieJar,
        now: i64,
    ) -> Result<CookieImportOutcome, KernelError> {
        let phone = input.phone.trim();
        if phone.is_empty() {
            return Err(invalid("手机号不能为空"));
        }
        let existing = resolve_login_target(
            store,
            phone,
            input.allow_create,
            input.requested_profile,
            "在运行 xxt 的本机终端执行 xxt login --cookie-file，或先为该手机号建立 profile",
        )?;
        let slot_key = existing
            .as_ref()
            .map(|profile| profile.id)
            .unwrap_or(LOGIN_GATE_PROFILE_ID);
        let slot_mutex = self.slot(slot_key);
        let mut guard = slot_mutex.lock().await;
        let current = match &existing {
            Some(profile) => Some(require_profile(store, profile.id)?),
            None => None,
        };
        if let Some(profile) = &current {
            if !profile.cookie_blob_enc.is_empty() && !input.replace {
                fail! { err_fix(ErrorCode::Conflict, format! ("profile {} 已有会话 cookie，覆盖需要显式 --replace", profile.id), "确认要替换该 profile 的会话后重新执行并加 --replace",) };
            }
        }
        let session = self.new_session(slot_key, jar);
        *guard = SessionSlot::Ready {
            phone: phone.to_string(),
            cookie_blob: Vec::new(),
            session,
        };
        let probe_result = {
            let SessionSlot::Ready { session, .. } = &mut *guard else {
                unreachable!("导入前已初始化会话槽");
            };
            session.probe().await
        };
        let state = match probe_result {
            Ok(state) => state,
            Err(err) => {
                *guard = SessionSlot::Empty;
                return Err(proto_error_to_kernel(err, "cookie 导入", Some(phone), None));
            }
        };
        let proto_profile = match state {
            LoginState::LoggedIn(profile) => profile,
            LoginState::LoggedOut => {
                *guard = SessionSlot::Empty;
                fail! { err_fix(ErrorCode::Auth, "导入的 cookie 未登录或已失效", "在浏览器重新登录学习通，导出 chaoxing 域 cookies.txt 后再导入",) .with_details(json!({"logged_in": false})) };
            }
        };
        if let Some(profile) = &current {
            if !profile.uid.is_empty() && profile.uid != proto_profile.uid {
                *guard = SessionSlot::Empty;
                fail! { err_fix(ErrorCode::Forbidden, "导入 cookie 的账号 uid 与目标 profile 不一致，未写入", "确认导出的是目标账号的 cookie，或用 --profile 指定正确账号",) };
            }
        }
        let blob = self.encode_session_blob(&mut guard, phone)?;
        match current {
            Some(current) => {
                let updated = match store.update_profile_imported_cookies_if_unchanged(
                    current.id,
                    &current.cookie_blob_enc,
                    &proto_profile.uid,
                    &proto_profile.fid,
                    &blob,
                    proto_profile.name.as_deref(),
                ) {
                    Ok(profile) => profile,
                    Err(err) => {
                        *guard = SessionSlot::Empty;
                        let kernel: KernelError = err.into();
                        fail! { if kernel.code() == ErrorCode::Conflict {fix(kernel, "profile 会话已被其他操作更新，请重新执行导入")} else {kernel} };
                    }
                };
                if let SessionSlot::Ready { cookie_blob, .. } = &mut *guard {
                    *cookie_blob = blob;
                }
                Ok(CookieImportOutcome {
                    profile: updated,
                    created: false,
                    cookie_updated: true,
                })
            }
            None => {
                let new = NewProfile {
                    phone: phone.to_string(),
                    name: proto_profile.name.unwrap_or_default(),
                    uid: proto_profile.uid,
                    fid: proto_profile.fid,
                    cookie_blob_enc: blob,
                };
                let created = match store.create_profile(new, now) {
                    Ok(profile) => profile,
                    Err(err) => {
                        *guard = SessionSlot::Empty;
                        return Err(err.into());
                    }
                };
                *guard = SessionSlot::Empty;
                Ok(CookieImportOutcome {
                    profile: created,
                    created: true,
                    cookie_updated: true,
                })
            }
        }
    }
    pub async fn probe(
        &self,
        store: &mut Store,
        profile: &Profile,
    ) -> Result<ProbeOutcome, KernelError> {
        let current = require_profile(store, profile.id)?;
        let slot_mutex = self.slot(current.id);
        let mut guard = slot_mutex.lock().await;
        reload_slot! { self, store, guard, &current };
        let probe = self
            .probe_slot(store, &mut guard, "会话探测", Some(current.id), None)
            .await?;
        match probe.state {
            LoginState::LoggedIn(profile) => Ok(ProbeOutcome {
                logged_in: true,
                name: profile.name,
                cookie_updated: probe.rotated,
            }),
            LoginState::LoggedOut => Ok(ProbeOutcome {
                logged_in: false,
                name: None,
                cookie_updated: probe.rotated,
            }),
        }
    }
    /// 通过注入的验证器校验 challenge；默认验证器对登录 challenge 明确返回未验证错误。
    pub async fn verify_challenge(
        &self,
        store: &mut Store,
        request: VerifyRequest,
    ) -> Result<VerifyDecision, KernelError> {
        let verifier = Arc::clone(&self.verifier);
        verifier.verify(self, store, &request).await
    }
    async fn verify_work_code(
        &self,
        store: &mut Store,
        request: &VerifyRequest,
    ) -> Result<VerifyDecision, KernelError> {
        if request.profile_id <= 0 || request.profile_id == LOGIN_GATE_PROFILE_ID {
            fail! { KernelError::new(ErrorCode::ValidationFailed, "平台挑战缺少有效的 profile 绑定",) };
        }
        let form = work_verify_form(request.payload.context.as_ref())?;
        let answer = verify_answer(request)?;
        let current = require_profile(store, request.profile_id)?;
        let slot_mutex = self.slot(current.id);
        let mut guard = slot_mutex.lock().await;
        reload_slot! { self, store, guard, &current };
        let revision = match &*guard {
            SessionSlot::Ready { session, .. } => session.jar().revision(),
            SessionSlot::Empty => unreachable!("验证码校验前已初始化会话槽"),
        };
        let outcome = {
            let SessionSlot::Ready { session, phone, .. } = &mut *guard else {
                unreachable!("验证码校验前已初始化会话槽");
            };
            session
                .verify_code(&form, answer)
                .await
                .map_err(|err| proto_error_to_kernel(err, "验证码校验", Some(phone.as_str()), None))
        };
        let persisted = self
            .persist_if_changed(store, &mut guard, current.id, revision)
            .map(|_| ());
        let outcome = outcome?;
        persisted?;
        if outcome.verified {
            Ok(VerifyDecision::Accepted)
        } else {
            Ok(VerifyDecision::Rejected)
        }
    }
    async fn verify_antispider(
        &self,
        store: &mut Store,
        request: &VerifyRequest,
    ) -> Result<VerifyDecision, KernelError> {
        if request.profile_id <= 0 || request.profile_id == LOGIN_GATE_PROFILE_ID {
            fail! { KernelError::new(ErrorCode::ValidationFailed, "平台挑战缺少有效的 profile 绑定",) };
        }
        let answer = verify_answer(request)?;
        self.antispider_verify(store, request.profile_id, answer)
            .await
    }
    pub async fn antispider_verify(
        &self,
        store: &mut Store,
        profile_id: i64,
        answer: &str,
    ) -> Result<VerifyDecision, KernelError> {
        let answer = answer.to_owned();
        self.with_session(
            store,
            profile_id,
            "平台安全校验",
            move |session, phone| {
                Box::pin(async move {
                    let mut last_error: Option<KernelError> = None;
                    for endpoint in endpoints::ANTISPIDER_VERIFY_ENDPOINTS {
                        match session.antispider_verify(&endpoint, &answer).await {
                            Ok(response) => match response.status {
                                endpoints::ANTISPIDER_VERIFY_ACCEPTED_STATUS => {
                                    if is_login_location(response.location.as_deref())
                                        || is_login_page(&response.body)
                                    {
                                        fail! { proto_error_to_kernel(ProtoError::Auth, "平台安全校验", Some(phone), None,) };
                                    }
                                    if is_antispider(response.location.as_deref(), &response.body) {
                                        fail! { KernelError::new(ErrorCode::Captcha, "平台安全校验被重定向到验证码页，不视为通过",) .with_details(ojson! ("antispider": true, "endpoint": endpoint.id, "status": response.status,)) };
                                    }
                                    return Ok(VerifyDecision::Accepted);
                                }
                                endpoints::ANTISPIDER_VERIFY_REJECTED_STATUS => {
                                    return Ok(VerifyDecision::Rejected);
                                }
                                status if status == 404 || status == 405 || status >= 500 => {
                                    last_error = Some(antispider_status_error(&endpoint, status));
                                }
                                status => {
                                    return Err(antispider_status_error(&endpoint, status));
                                }
                            },
                            Err(err) => {
                                fail! { proto_error_to_kernel(err, "平台安全校验", Some(phone), None,) };
                            }
                        }
                    }
                    Err(last_error.unwrap_or_else(|| {
                        KernelError::new(
                            ErrorCode::Captcha,
                            "平台安全校验没有可用的端点，无法取得明确结论",
                        )
                    }))
                })
            },
        )
        .await
    }
    pub async fn antispider_captcha_image(
        &self,
        store: &mut Store,
        profile_id: i64,
        path: &Path,
    ) -> Result<Vec<u8>, KernelError> {
        let path = path.to_path_buf();
        self.with_session(
            store,
            profile_id,
            "获取平台安全校验图片",
            move |session, phone| {
                Box::pin(async move {
                    let mut last_error: Option<KernelError> = None;
                    for host in endpoints::ANTISPIDER_IMAGE_HOSTS {
                        let _ = std::fs::remove_file(&path);
                        let stamp_ms = SystemTime::now()
                            .duration_since(UNIX_EPOCH)
                            .map(|elapsed| elapsed.as_millis())
                            .unwrap_or_default();
                        match session
                            .antispider_captcha_image(host, &path, stamp_ms)
                            .await
                        {
                            Ok(response) if response.status == 401 => {
                                let _ = std::fs::remove_file(&path);
                                fail! { proto_error_to_kernel(ProtoError::Auth, "获取平台安全校验图片", Some(phone), None,) };
                            }
                            Ok(response) if response.status == 200 => {
                                match read_antispider_png(&path, response.bytes) {
                                    Ok(bytes) => {
                                        let _ = std::fs::remove_file(&path);
                                        return Ok(bytes);
                                    }
                                    Err(reason) => {
                                        let _ = std::fs::remove_file(&path);
                                        fail! { err_fix(ErrorCode::Captcha, format!("平台安全校验图片无效：{reason}"), "稍后重试；确认 profile 登录态有效且平台未改版",) .with_details(ojson! ("antispider": "captcha_image", "reason": reason,)) };
                                    }
                                }
                            }
                            Ok(response)
                                if matches!(response.status, 301 | 302 | 303 | 307 | 308) =>
                            {
                                let _ = std::fs::remove_file(&path);
                                fail! { err_fix(ErrorCode::Captcha, format! ("获取平台安全校验图片被重定向（HTTP {}），不跟随", response.status), "稍后重试；确认 profile 登录态与平台入口地址",) .with_details(ojson! ("antispider": "captcha_image", "status": response.status,)) };
                            }
                            Ok(response) => {
                                let status = response.status;
                                last_error = Some(
                                    err_fix(
                                        ErrorCode::Captcha,
                                        format!("获取平台安全校验图片失败（HTTP {status}）"),
                                        "稍后重试；确认 profile 登录态与平台入口地址",
                                    )
                                    .with_details(ojson! ( "antispider": "captcha_image", "status": status, )),
                                );
                                if status >= 500 {
                                    continue;
                                }
                                fail! { last_error.unwrap_or_else(|| {KernelError::internal("平台安全校验图片失败但无错误详情")}) };
                            }
                            Err(err) => match err {
                                ProtoError::Auth | ProtoError::Risk { .. } => {
                                    fail! { proto_error_to_kernel(err, "获取平台安全校验图片", Some(phone), None,) };
                                }
                                other => {
                                    if last_error.is_none() {
                                        last_error = Some(proto_error_to_kernel(
                                            other,
                                            "获取平台安全校验图片",
                                            Some(phone),
                                            None,
                                        ));
                                    }
                                }
                            },
                        }
                    }
                    let _ = std::fs::remove_file(&path);
                    Err(last_error.unwrap_or_else(|| {
                        KernelError::new(ErrorCode::Captcha, "没有可用的平台安全校验图片端点")
                    }))
                })
            },
        )
        .await
    }
}
fn antispider_status_error(
    endpoint: &endpoints::AntispiderVerifyEndpoint,
    status: u16,
) -> KernelError {
    err_fix(
        ErrorCode::Captcha,
        format!("平台安全校验响应状态 {status} 不是 302/202，不视为通过"),
        "稍后重试；若持续异常请更新 xxt 以适配平台安全校验协议",
    )
    .with_details(ojson! ( "antispider": true, "endpoint": endpoint.id, "status": status, ))
}
fn is_antispider_verify_request(request: &VerifyRequest) -> bool {
    request
        .context
        .as_deref()
        .and_then(|bytes| serde_json::from_slice::<Value>(bytes).ok())
        .is_some_and(|value| value.get("verifier").and_then(Value::as_str) == Some("antispider"))
}
const PNG_SIGNATURE: [u8; 8] = [0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A];
fn read_antispider_png(path: &Path, reported_bytes: u64) -> Result<Vec<u8>, String> {
    if reported_bytes > endpoints::ANTISPIDER_IMAGE_MAX_BYTES {
        fail! { format! ("图片超过 {} 字节上限（{} 字节）", endpoints::ANTISPIDER_IMAGE_MAX_BYTES, reported_bytes), };
    }
    let file = std::fs::File::open(path).map_err(|err| format!("读取暂存文件失败：{err}"))?;
    let limit = endpoints::ANTISPIDER_IMAGE_MAX_BYTES.saturating_add(1);
    let mut bytes = Vec::new();
    file.take(limit)
        .read_to_end(&mut bytes)
        .map_err(|err| format!("读取图片字节失败：{err}"))?;
    if bytes.is_empty() {
        return Err("图片为空".to_string());
    }
    if bytes.len() as u64 > endpoints::ANTISPIDER_IMAGE_MAX_BYTES {
        return Err(format!(
            "图片超过 {} 字节上限",
            endpoints::ANTISPIDER_IMAGE_MAX_BYTES
        ));
    }
    if !bytes.starts_with(&PNG_SIGNATURE) {
        return Err("响应不是 PNG 图片".to_string());
    }
    Ok(bytes)
}
fn work_verify_form(
    context: Option<&Value>,
) -> Result<crate::proto::model::SubmitForm, KernelError> {
    let missing = |message: String| {
        err_fix(
            ErrorCode::ValidationFailed,
            message,
            "重新获取挑战后再提交答案",
        )
    };
    let context = context
        .and_then(Value::as_object)
        .ok_or_else(|| missing("图形验证码 challenge 缺少 context 字段".to_string()))?;
    let mut fields = Vec::with_capacity(5);
    for name in [
        "courseId",
        "classId",
        "cpi",
        "workRelationId",
        "workAnswerId",
    ] {
        let value = match context.get(name) {
            Some(Value::String(raw)) if !raw.trim().is_empty() => raw.clone(),
            Some(Value::Number(number)) => number.to_string(),
            _ => {
                return Err(missing(format!("图形验证码 challenge 缺少 context.{name}")));
            }
        };
        fields.push(crate::proto::model::FormField {
            name: name.to_string(),
            value,
        });
    }
    Ok(crate::proto::model::SubmitForm {
        action_url: String::new(),
        fields,
        work_times_enc: String::new(),
        page_enc: String::new(),
        slots: Vec::new(),
    })
}
pub fn encode_cookies(
    secrets: &Secrets,
    phone: &str,
    jar: &CookieJar,
) -> Result<Vec<u8>, KernelError> {
    let plaintext = serde_json::to_vec(&jar.to_map())
        .map_err(|err| KernelError::internal(format!("cookie jar 序列化失败：{err}")))?;
    let aad = cookie_aad(phone);
    secrets
        .encrypt(&plaintext, aad.as_bytes())
        .map_err(|err| KernelError::internal(format!("cookie 加密失败：{err}")))
}
pub fn decode_cookies(
    secrets: &Secrets,
    phone: &str,
    blob: &[u8],
) -> Result<CookieJar, KernelError> {
    if blob.is_empty() {
        return Ok(CookieJar::default());
    }
    let aad = cookie_aad(phone);
    let plaintext = secrets.decrypt(blob, aad.as_bytes()).map_err(|err| {
        fix(
            KernelError::internal(format!(
                "profile cookie 解密失败（主密钥不匹配或密文损坏）：{err}"
            )),
            "恢复原主密钥，或删除该 profile 后用该手机号重新登录",
        )
    })?;
    let map: BTreeMap<String, String> = serde_json::from_slice(&plaintext)
        .map_err(|_| KernelError::internal("profile cookie 解密后不是有效的 JSON 映射"))?;
    Ok(CookieJar::from_map(map))
}
fn cookie_aad(phone: &str) -> String {
    format!("{COOKIE_AAD_PREFIX}{phone}")
}
/// 手机号脱敏：保留前 3 后 4，短号全部遮住。
pub fn mask_phone(phone: &str) -> String {
    let chars: Vec<char> = phone.chars().collect();
    if chars.len() <= 4 {
        return "****".to_string();
    }
    let head: String = chars[..3.min(chars.len())].iter().collect();
    let tail: String = chars[chars.len() - 4..].iter().collect();
    format!("{head}****{tail}")
}
fn sanitize_text(text: &str, phone: Option<&str>, password: Option<&str>) -> String {
    let mut out = text.to_string();
    if let Some(password) = password {
        if !password.is_empty() {
            out = out.replace(password, "***");
        }
    }
    if let Some(phone) = phone {
        if !phone.is_empty() {
            let masked = mask_phone(phone);
            out = out.replace(phone, &masked);
        }
    }
    out
}
pub fn not_logged_in(action: &str) -> KernelError {
    err_fix(
        ErrorCode::Auth,
        format!("{action}失败：尚未登录"),
        "先运行 xxt login 登录该 profile",
    )
    .with_details(json!({ "logged_in": false }))
}
pub fn proto_error_to_kernel(
    err: ProtoError,
    action: &str,
    phone: Option<&str>,
    password: Option<&str>,
) -> KernelError {
    let sanitize = |text: &str| sanitize_text(text, phone, password);
    match err {
        ProtoError::Transport(message) => KernelError::new(
            ErrorCode::Transport,
            sanitize(&format!("{action}失败：{message}")),
        ),
        ProtoError::Auth => err_fix(
            ErrorCode::Auth,
            format!("{action}失败：登录态已失效"),
            "重新运行 xxt login 更新会话",
        )
        .with_details(json!({ "session_expired": true })),
        ProtoError::LoginRejected(message) => err_fix(
            ErrorCode::Auth,
            sanitize(&format! ( "登录失败：{message}（若平台要求二次校验或图形验证码，该登录协议尚未取证，xxt 暂时无法自动处理）" )),
            "核对手机号与密码；二次校验 / 验证码登录暂标记为未验证",
        )
        .with_details(json!({ "login_second_factor": "unverified" })),
        ProtoError::Captcha { endpoint } => err_fix(
            ErrorCode::Captcha,
            format!("{action}触发平台安全校验：{endpoint}"),
            "登录 / 验证码校验协议尚未取证，稍后重试或在浏览器完成验证",
        )
        .with_details(ojson! ( "endpoint": endpoint, "protocol": "unverified", )),
        ProtoError::Risk { endpoint, until } => KernelError::new(
            ErrorCode::RiskControl,
            format!("{action}触发平台限流或风控：{endpoint}"),
        )
        .with_details(ojson! ( "endpoint": endpoint, "until": until, )),
        ProtoError::ParseDrift { endpoint, .. } => err_fix(
            ErrorCode::ParseDrift,
            format!("{action}失败：平台响应结构变化（{endpoint}）"),
            "稍后重试；若持续出现请更新 xxt 以适配平台页面",
        )
        .with_details(json!({ "endpoint": endpoint })),
        ProtoError::UncertainWrite(message) => KernelError::new(
            ErrorCode::WriteUnknown,
            sanitize(&format!("{action}结果不确定：{message}")),
        ),
        ProtoError::Unconfirmed => {
            KernelError::new(ErrorCode::WriteUnknown, format!("{action}未获平台确认"))
        }
    }
}
macro_rules! sop {
    ($self:expr, $store:expr, $profile:expr, $action:expr, $method:ident($($arg:expr),*)) => {
        $self
            .with_session($store, $profile, $action, move |session, phone| {
                Box::pin(async move {
                    session
                        .$method($($arg),*)
                        .await
                        .map_err(|err| proto_error_to_kernel(err, $action, Some(phone), None))
                })
            })
            .await
    };
}
impl Platform {
    pub async fn courses(
        &self,
        store: &mut Store,
        profile_id: i64,
    ) -> Result<Vec<Course>, KernelError> {
        let fid = require_profile(store, profile_id)?.fid;
        sop! { self, store, profile_id, "读取课程列表", courses(&fid) }
    }
    pub async fn schedule(
        &self,
        store: &mut Store,
        profile_id: i64,
    ) -> Result<Schedule, KernelError> {
        sop! { self, store, profile_id, "读取课表", schedule(None) }
    }
    pub async fn chapters(
        &self,
        store: &mut Store,
        profile_id: i64,
        course: Course,
    ) -> Result<ChapterTree, KernelError> {
        sop! { self, store, profile_id, "读取章节", chapters(&course) }
    }
    pub async fn materials(
        &self,
        store: &mut Store,
        profile_id: i64,
        course: Course,
        folder: Option<Material>,
    ) -> Result<Vec<Material>, KernelError> {
        sop! { self, store, profile_id, "读取课程资料", materials(&course, folder.as_ref()) }
    }
    pub async fn homework_list(
        &self,
        store: &mut Store,
        profile_id: i64,
        course: Course,
    ) -> Result<HomeworkList, KernelError> {
        sop! { self, store, profile_id, "读取作业列表", homework_list(&course) }
    }
    pub async fn homework_meta(
        &self,
        store: &mut Store,
        profile_id: i64,
        url: String,
    ) -> Result<HomeworkMeta, KernelError> {
        sop! { self, store, profile_id, "读取作业详情", homework_meta(&url) }
    }
    pub async fn homework_result(
        &self,
        store: &mut Store,
        profile_id: i64,
        url: String,
    ) -> Result<Option<HwResultPage>, KernelError> {
        sop! { self, store, profile_id, "读取作业结果", homework_result(&url) }
    }
    /// 表单与题目必须来自同一次响应，避免两次读取之间页面版本不一致。
    pub async fn homework_work_page(
        &self,
        store: &mut Store,
        profile_id: i64,
        task_url: String,
    ) -> Result<Option<WorkPage>, KernelError> {
        validate_work_task_url(&task_url)?;
        self.with_session(store, profile_id, "读取作业", move |session, phone| {
            Box::pin(async move {
                let Some(fetched) = fetch_work_document(session, phone, &task_url).await? else {
                    return Ok(None);
                };
                let doc = parse_html(&fetched.body, endpoints::DOWORK.id)
                    .map_err(|err| proto_error_to_kernel(err, "解析作答页", Some(phone), None))?;
                let page = match parse_dowork_doc(&doc) {
                    Ok(page) => page,
                    Err(err) => {
                        if is_read_only_work(&fetched.body) {
                            return Ok(None);
                        }
                        return Err(proto_error_to_kernel(err, "解析作答页", Some(phone), None));
                    }
                };
                let (form, upload) = parse_work_form_doc(&doc)
                    .map_err(|err| proto_error_to_kernel(err, "解析提交表单", Some(phone), None))?;
                Ok(Some(WorkPage {
                    page,
                    form,
                    upload,
                    url: fetched.url,
                }))
            })
        })
        .await
    }
    pub async fn homework_upload_attachment(
        &self,
        store: &mut Store,
        profile_id: i64,
        upload: &UploadContext,
        referer: &str,
        artifact: &ValidatedArtifact,
        path: &Path,
    ) -> Result<String, KernelError> {
        let upload = upload.clone();
        let referer = referer.to_owned();
        let path = path.to_path_buf();
        let filename = artifact.filename.clone();
        let mime = artifact.mime.clone();
        self.with_session(store, profile_id, "上传附件", move |session, phone| {
            Box::pin(async move {
                session
                    .upload_attachment(&upload, &referer, &path, &filename, &mime)
                    .await
                    .map_err(|err| proto_error_to_kernel(err, "上传附件", Some(phone), None))
            })
        })
        .await
    }
    pub async fn homework_dowork(
        &self,
        store: &mut Store,
        profile_id: i64,
        task_url: String,
    ) -> Result<Option<DoworkPage>, KernelError> {
        validate_work_task_url(&task_url)?;
        self.with_session(store, profile_id, "读取作业", move |session, phone| {
            Box::pin(async move {
                let Some(fetched) = fetch_work_document(session, phone, &task_url).await? else {
                    return Ok(None);
                };
                let parsed = parse_dowork(&fetched.body);
                let Some(status) = fetched.direct_status else {
                    return match parsed {
                        Ok(page) => Ok(Some(page)),
                        Err(err) => {
                            if is_read_only_work(&fetched.body) {
                                Ok(None)
                            } else {
                                Err(proto_error_to_kernel(err, "解析作答页", Some(phone), None))
                            }
                        }
                    };
                };
                match parsed {
                    Ok(page) => Ok(Some(page)),
                    Err(_) if is_read_only_work(&fetched.body) => Ok(None),
                    Err(_) => Err(proto_error_to_kernel(
                        ProtoError::drift(
                            endpoints::HW_RESULT.id,
                            format!(
                                "task 链接没有跳转，HTTP {status} 的正文既不是作答页也不是只读页"
                            ),
                        ),
                        "读取作业",
                        Some(phone),
                        None,
                    )),
                }
            })
        })
        .await
    }
    pub async fn homework_validate(
        &self,
        store: &mut Store,
        profile_id: i64,
        form: SubmitForm,
    ) -> Result<ValidationStatus, KernelError> {
        sop! { self, store, profile_id, "提交前校验", validate(&form) }
    }
    pub async fn homework_submit(
        &self,
        store: &mut Store,
        profile_id: i64,
        form: SubmitForm,
    ) -> Result<SubmitOutcome, KernelError> {
        sop! { self, store, profile_id, "提交作业", submit(&form) }
    }
    pub async fn homework_verify_code(
        &self,
        store: &mut Store,
        profile_id: i64,
        form: SubmitForm,
        answer: String,
    ) -> Result<VerifyCodeOutcome, KernelError> {
        sop! { self, store, profile_id, "验证码校验", verify_code(&form, &answer) }
    }
    pub async fn homework_captcha_image(
        &self,
        store: &mut Store,
        profile_id: i64,
        path: &Path,
    ) -> Result<Vec<u8>, KernelError> {
        let path = path.to_path_buf();
        self.with_session(
            store,
            profile_id,
            "获取验证码",
            move |session, phone| {
                Box::pin(async move {
                    let path_for_fetch = path.clone();
                    session
                        .captcha_image(&endpoints::WORK_CAPTCHA, &path_for_fetch)
                        .await
                        .map_err(|err| {
                            proto_error_to_kernel(err, "获取验证码", Some(phone), None)
                        })?;
                    let bytes = std::fs::read(&path).map_err(|err| {
                        KernelError::internal(format!("读取验证码图片失败：{err}"))
                    })?;
                    let _ = std::fs::remove_file(&path);
                    Ok(bytes)
                })
            },
        )
        .await
    }
}
fn is_read_only_work(body: &str) -> bool {
    body.contains("mark_title") && !body.contains("submitForm")
}
fn validate_work_task_url(task_url: &str) -> Result<(), KernelError> {
    if task_url.starts_with("http") {
        return Ok(());
    }
    Err(proto_error_to_kernel(
        ProtoError::drift(endpoints::WORK_LIST.id, "作业列表项没有 http 地址"),
        "读取作业",
        None,
        None,
    ))
}
struct FetchedWork {
    body: String,
    url: String,
    direct_status: Option<u16>,
}
async fn fetch_work_document(
    session: &mut Session<GateTransport>,
    phone: &str,
    task_url: &str,
) -> Result<Option<FetchedWork>, KernelError> {
    let response = session
        .call_url(
            Method::Get,
            task_url.to_owned(),
            Vec::new(),
            Some(endpoints::WORK_LIST.url.to_owned()),
        )
        .await
        .map_err(|err| proto_error_to_kernel(err, "读取作业", Some(phone), None))?;
    let location = response
        .location
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned);
    let Some(location) = location else {
        if response.status >= 400 {
            fail! { proto_error_to_kernel(ProtoError::drift(endpoints::HW_RESULT.id, format! ("task 链接返回 HTTP {}，既没有跳转也没有正文", response.status),), "读取作业", Some(phone), None,) };
        }
        return Ok(Some(FetchedWork {
            body: response.body,
            url: task_url.to_owned(),
            direct_status: Some(response.status),
        }));
    };
    let target = resolve_location(task_url, &location);
    if target.contains("/work/preview") {
        return Ok(None);
    }
    let body = session
        .call_url(
            Method::Get,
            target.clone(),
            Vec::new(),
            Some(task_url.to_owned()),
        )
        .await
        .map_err(|err| proto_error_to_kernel(err, "读取作答页", Some(phone), None))?
        .body;
    Ok(Some(FetchedWork {
        body,
        url: target,
        direct_status: None,
    }))
}
