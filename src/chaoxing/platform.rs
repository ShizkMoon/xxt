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

mod commands;
mod helpers;
mod login;
mod session;
mod verify;
mod work;

use helpers::*;
use work::*;

pub use helpers::{
    decode_cookies, encode_cookies, mask_phone, not_logged_in, proto_error_to_kernel,
};
