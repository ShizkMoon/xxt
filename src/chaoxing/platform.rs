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

use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, Mutex};

use serde_json::{json, Value};
use xxt_core::contract::v2::{ChallengePayload, ChallengePurpose};

use crate::kernel::command::BoxFuture;
use crate::kernel::error::{ErrorCode, KernelError, NextStep};
use crate::kernel::gate::Gate;
use crate::kernel::secrets::Secrets;
use crate::kernel::store::{NewProfile, Profile, Store};
use crate::proto::error::ProtoError;
use crate::proto::session::{CookieJar, LoginState, Session};

use super::transport::{AuthorizedTransport, GateTransport};

/// 新手机号首登时尚未创建 profile，Gate 需要一个正整数 profile 作用域；取 i64 上界，
/// 不会与 SQLite 自增 id 冲突。
pub const LOGIN_GATE_PROFILE_ID: i64 = i64::MAX;

/// cookie AEAD 的 AAD 前缀；完整 AAD 为 `xxt.profile.cookies/v1/<phone>`。
pub const COOKIE_AAD_PREFIX: &str = "xxt.profile.cookies/v1/";

/// 会话池里的会话；`Empty` 表示下次使用时从库里解密重建。
enum SessionSlot {
    Empty,
    Ready {
        phone: String,
        session: Session<GateTransport>,
    },
}

/// 登录动作的输入（密码只在内存里借用，不进入日志 / 数据库 / 错误）。
pub struct LoginInput<'a> {
    pub phone: &'a str,
    pub password: &'a str,
    pub allow_create: bool,
    pub requested_profile: Option<i64>,
}

/// 登录成功后的结果摘要（含 profile 最新行，cookie 已落库）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlatformLogin {
    pub profile: Profile,
    pub created: bool,
    pub cookie_updated: bool,
}

/// 会话探测结果。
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

/// 挑战校验请求（由 captcha pack 从 challenge 行组装）。
pub struct VerifyRequest {
    /// profile challenge 为绑定 profile；首登（profile_id NULL）为 [`LOGIN_GATE_PROFILE_ID`]。
    pub profile_id: i64,
    pub purpose: ChallengePurpose,
    pub kind: String,
    pub scope: String,
    pub payload: ChallengePayload,
    pub answer: Value,
    /// 登录 challenge 的 AEAD 解密后续跑上下文（已由 Challenges 校验租约后取出）。
    pub context: Option<Vec<u8>>,
}

/// 校验结论：通过才消费；拒绝回退为可重试。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VerifyDecision {
    Accepted,
    Rejected,
}

/// 挑战验证器注入缝：单测用 mock，生产默认走 [`ProtoChallengeVerifier`]。
pub trait ChallengeVerifier: Send + Sync {
    fn verify<'a>(
        &'a self,
        platform: &'a Platform,
        store: &'a mut Store,
        request: &'a VerifyRequest,
    ) -> BoxFuture<'a, Result<VerifyDecision, KernelError>>;
}

/// 生产验证器：目前只实现已取证的作业图形验证码校验（`work/verify/code`）；登录二次校验
/// 未取证，明确返回 `Unsupported` 且 details 标记 `protocol: unverified`。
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
                return Err(KernelError::new(
                    ErrorCode::Unsupported,
                    "登录二次校验协议尚未取证，xxt 无法自动校验该 challenge",
                )
                .with_next(NextStep::Fix {
                    hint: "请在浏览器完成登录二次校验；该能力标记为未验证".to_string(),
                })
                .with_details(json!({ "protocol": "unverified" })));
            }
            if request.kind != "image" {
                return Err(KernelError::new(
                    ErrorCode::Unsupported,
                    format!("暂不支持校验该类型的平台挑战：{}", request.kind),
                )
                .with_details(json!({ "kind": request.kind })));
            }
            platform.verify_work_code(store, request).await
        })
    }
}

/// Chaoxing 平台适配层。
pub struct Platform {
    gate: Arc<Gate>,
    secrets: Arc<Secrets>,
    transport: Arc<dyn AuthorizedTransport>,
    sessions: Mutex<HashMap<i64, Arc<tokio::sync::Mutex<SessionSlot>>>>,
    verifier: Arc<dyn ChallengeVerifier>,
}

impl Platform {
    /// 注入可回放 / 可授权的传输（单测使用）。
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

    /// 生产构造：使用真实 HTTP 传输（所有请求仍由 [`GateTransport`] 取 Permit）。
    pub fn http(gate: Arc<Gate>, secrets: Arc<Secrets>) -> Result<Self, KernelError> {
        let transport = super::transport::HttpAuthorizedTransport::new()
            .map_err(|err| KernelError::internal(format!("初始化 HTTP 传输失败：{err}")))?;
        Ok(Self::new(gate, secrets, Arc::new(transport)))
    }

    /// 替换挑战验证器（单测注入 mock）。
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

    fn new_session(&self, profile_id: i64, jar: CookieJar) -> Session<GateTransport> {
        let transport = GateTransport::new(
            Arc::clone(&self.gate),
            Arc::clone(&self.transport),
            profile_id,
        );
        Session::with_jar(transport, jar)
    }

    fn load_ready_session(
        &self,
        store: &Store,
        profile_id: i64,
    ) -> Result<SessionSlot, KernelError> {
        let current = store.profile(profile_id)?.ok_or_else(|| {
            KernelError::new(ErrorCode::NotFound, format!("找不到 profile：{profile_id}"))
        })?;
        let jar = decode_cookies(&self.secrets, &current.phone, &current.cookie_blob_enc)?;
        let session = self.new_session(current.id, jar);
        Ok(SessionSlot::Ready {
            phone: current.phone,
            session,
        })
    }

    /// 探测当前槽内会话；有 cookie 轮换且给出 `persist_profile` 时立即加密落库。
    async fn probe_slot(
        &self,
        store: &mut Store,
        slot: &mut SessionSlot,
        action: &str,
        persist_profile: Option<i64>,
        password_for_errors: Option<&str>,
    ) -> Result<ProbeSlotOutcome, KernelError> {
        let (phone, old_map) = match &*slot {
            SessionSlot::Ready { phone, session } => (phone.clone(), session.jar().to_map()),
            SessionSlot::Empty => {
                return Err(KernelError::internal("会话槽未初始化，无法探测"));
            }
        };
        let result = {
            let SessionSlot::Ready { session, .. } = slot else {
                unreachable!("上方已确认会话槽已初始化");
            };
            session.probe().await
        };
        let state = match result {
            Ok(state) => state,
            Err(err) => {
                return Err(proto_error_to_kernel(
                    err,
                    action,
                    Some(&phone),
                    password_for_errors,
                ));
            }
        };
        let rotated = {
            let SessionSlot::Ready { session, .. } = slot else {
                unreachable!("上方已确认会话槽已初始化");
            };
            session.jar().to_map() != old_map
        };
        if rotated {
            if let Some(profile_id) = persist_profile {
                let encoded = {
                    let SessionSlot::Ready { session, .. } = slot else {
                        unreachable!("上方已确认会话槽已初始化");
                    };
                    encode_cookies(&self.secrets, &phone, session.jar())
                };
                let blob = match encoded {
                    Ok(blob) => blob,
                    Err(err) => {
                        *slot = SessionSlot::Empty;
                        return Err(err);
                    }
                };
                if let Err(err) = store.update_profile_cookies(profile_id, &blob) {
                    *slot = SessionSlot::Empty;
                    return Err(err.into());
                }
            }
        }
        Ok(ProbeSlotOutcome { state, rotated })
    }

    /// 账号密码登录并探测登录态；成功后把加密 cookie 与 uid/fid/name 写入 profile。
    pub async fn login(
        &self,
        store: &mut Store,
        input: LoginInput<'_>,
        now: i64,
    ) -> Result<PlatformLogin, KernelError> {
        let phone = input.phone.trim();
        if phone.is_empty() {
            return Err(KernelError::invalid_args("手机号不能为空"));
        }
        if input.password.is_empty() {
            return Err(KernelError::invalid_args("密码不能为空"));
        }
        let existing = store.profile_by_phone(phone)?;
        if existing.is_none() && !input.allow_create {
            return Err(KernelError::new(
                ErrorCode::Forbidden,
                "新增手机号 profile 仅允许本机 CLI 执行",
            )
            .with_next(NextStep::Fix {
                hint: "在运行 xxt 的本机终端执行 xxt login，或先为该手机号建立 profile".to_string(),
            }));
        }
        if let Some(requested) = input.requested_profile {
            match &existing {
                Some(profile) if profile.id != requested => {
                    return Err(KernelError::new(
                        ErrorCode::Forbidden,
                        "请求指定的 profile 与手机号不匹配",
                    ));
                }
                None => {
                    if store.profile(requested)?.is_some() {
                        return Err(KernelError::new(
                            ErrorCode::Forbidden,
                            "请求指定的 profile 与手机号不匹配",
                        ));
                    }
                    return Err(KernelError::new(
                        ErrorCode::NotFound,
                        format!("找不到 profile：{requested}"),
                    ));
                }
                Some(_) => {}
            }
        }

        let slot_key = existing
            .as_ref()
            .map(|profile| profile.id)
            .unwrap_or(LOGIN_GATE_PROFILE_ID);
        let slot_mutex = self.slot(slot_key);
        let mut guard = slot_mutex.lock().await;

        let existing_profile = match &existing {
            Some(profile) => {
                let current = store.profile(profile.id)?.ok_or_else(|| {
                    KernelError::new(
                        ErrorCode::NotFound,
                        format!("找不到 profile：{}", profile.id),
                    )
                })?;
                let needs_reload = match &*guard {
                    SessionSlot::Ready { phone, .. } => phone != &current.phone,
                    SessionSlot::Empty => true,
                };
                if needs_reload {
                    match self.load_ready_session(store, current.id) {
                        Ok(slot) => *guard = slot,
                        Err(err) => {
                            *guard = SessionSlot::Empty;
                            return Err(err);
                        }
                    }
                }
                Some(current)
            }
            None => {
                // 新手机号首登：sentinel 槽位总是从空 cookie 开始，避免复用半截登录态。
                let transport = GateTransport::new(
                    Arc::clone(&self.gate),
                    Arc::clone(&self.transport),
                    LOGIN_GATE_PROFILE_ID,
                );
                *guard = SessionSlot::Ready {
                    phone: phone.to_string(),
                    session: Session::with_jar(transport, CookieJar::default()),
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
            return Err(proto_error_to_kernel(
                err,
                "登录",
                Some(phone),
                Some(input.password),
            ));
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
                return Err(
                    KernelError::new(ErrorCode::Auth, "登录响应成功，但会话探测未登录")
                        .with_details(json!({ "session_expired": true }))
                        .with_next(NextStep::Fix {
                            hint: "检查网络与平台风控状态后重新执行 xxt login".to_string(),
                        }),
                );
            }
        };

        let blob = {
            let SessionSlot::Ready { session, .. } = &mut *guard else {
                unreachable!("登录后会话槽仍在");
            };
            encode_cookies(&self.secrets, phone, session.jar())
        };
        let blob = match blob {
            Ok(blob) => blob,
            Err(err) => {
                *guard = SessionSlot::Empty;
                return Err(err);
            }
        };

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
                // 槽里就是刚登录成功的 session，保留 jar 供紧随其后的 probe / 命令复用。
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
                // sentinel 槽不保留：下一次按新 profile id 从库里解密重建。
                *guard = SessionSlot::Empty;
                Ok(PlatformLogin {
                    profile: created,
                    created: true,
                    cookie_updated: true,
                })
            }
        }
    }

    /// 用库里的加密 cookie 探测登录态；cookie 轮换时写回（不改 `last_login_at`）。
    pub async fn probe(
        &self,
        store: &mut Store,
        profile: &Profile,
    ) -> Result<ProbeOutcome, KernelError> {
        let current = store.profile(profile.id)?.ok_or_else(|| {
            KernelError::new(
                ErrorCode::NotFound,
                format!("找不到 profile：{}", profile.id),
            )
        })?;
        let slot_mutex = self.slot(current.id);
        let mut guard = slot_mutex.lock().await;
        let needs_reload = match &*guard {
            SessionSlot::Ready { phone, .. } => phone != &current.phone,
            SessionSlot::Empty => true,
        };
        if needs_reload {
            *guard = match self.load_ready_session(store, current.id) {
                Ok(slot) => slot,
                Err(err) => {
                    *guard = SessionSlot::Empty;
                    return Err(err);
                }
            };
        }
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
            return Err(KernelError::new(
                ErrorCode::ValidationFailed,
                "平台挑战缺少有效的 profile 绑定",
            ));
        }
        let form = work_verify_form(request.payload.context.as_ref())?;
        let answer = request
            .answer
            .as_str()
            .ok_or_else(|| {
                KernelError::new(ErrorCode::ValidationFailed, "验证码答案必须是字符串").with_next(
                    NextStep::Fix {
                        hint: "在 answer.json 的 answer 字段提供字符串答案".to_string(),
                    },
                )
            })?
            .trim();
        if answer.is_empty() || answer.chars().count() > 8 {
            return Err(KernelError::new(
                ErrorCode::ValidationFailed,
                "验证码答案长度应为 1 到 8 个字符",
            ));
        }

        let current = store.profile(request.profile_id)?.ok_or_else(|| {
            KernelError::new(
                ErrorCode::NotFound,
                format!("找不到 profile：{}", request.profile_id),
            )
        })?;
        let slot_mutex = self.slot(current.id);
        let mut guard = slot_mutex.lock().await;
        let needs_reload = match &*guard {
            SessionSlot::Ready { phone, .. } => phone != &current.phone,
            SessionSlot::Empty => true,
        };
        if needs_reload {
            *guard = match self.load_ready_session(store, current.id) {
                Ok(slot) => slot,
                Err(err) => {
                    *guard = SessionSlot::Empty;
                    return Err(err);
                }
            };
        }
        let old_map = match &*guard {
            SessionSlot::Ready { session, .. } => session.jar().to_map(),
            SessionSlot::Empty => unreachable!("验证码校验前已初始化会话槽"),
        };
        let outcome = {
            let SessionSlot::Ready { session, .. } = &mut *guard else {
                unreachable!("验证码校验前已初始化会话槽");
            };
            session.verify_code(&form, answer).await
        };
        let outcome = match outcome {
            Ok(outcome) => outcome,
            Err(err) => {
                return Err(proto_error_to_kernel(
                    err,
                    "验证码校验",
                    Some(&current.phone),
                    None,
                ));
            }
        };
        let rotated = {
            let SessionSlot::Ready { session, .. } = &*guard else {
                unreachable!("验证码校验后会话槽仍在");
            };
            session.jar().to_map() != old_map
        };
        if rotated {
            let encoded = {
                let SessionSlot::Ready { session, .. } = &*guard else {
                    unreachable!("验证码校验后会话槽仍在");
                };
                encode_cookies(&self.secrets, &current.phone, session.jar())
            };
            let blob = match encoded {
                Ok(blob) => blob,
                Err(err) => {
                    *guard = SessionSlot::Empty;
                    return Err(err);
                }
            };
            if let Err(err) = store.update_profile_cookies(current.id, &blob) {
                *guard = SessionSlot::Empty;
                return Err(err.into());
            }
        }
        if outcome.verified {
            Ok(VerifyDecision::Accepted)
        } else {
            Ok(VerifyDecision::Rejected)
        }
    }
}

fn work_verify_form(
    context: Option<&Value>,
) -> Result<crate::proto::model::SubmitForm, KernelError> {
    let context = context.and_then(Value::as_object).ok_or_else(|| {
        KernelError::new(
            ErrorCode::ValidationFailed,
            "图形验证码 challenge 缺少 context 字段",
        )
        .with_next(NextStep::Fix {
            hint: "重新获取挑战后再提交答案".to_string(),
        })
    })?;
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
                return Err(KernelError::new(
                    ErrorCode::ValidationFailed,
                    format!("图形验证码 challenge 缺少 context.{name}"),
                )
                .with_next(NextStep::Fix {
                    hint: "重新获取挑战后再提交答案".to_string(),
                }));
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

/// 把 cookie jar 加密为 `profiles.cookie_blob_enc` 的密文。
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

/// 解密 `profiles.cookie_blob_enc`；空 blob 视为空 jar（尚未登录）。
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
        KernelError::internal(format!(
            "profile cookie 解密失败（主密钥不匹配或密文损坏）：{err}"
        ))
        .with_next(NextStep::Fix {
            hint: "恢复原主密钥，或删除该 profile 后用该手机号重新登录".to_string(),
        })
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

/// 去掉错误文本里意外出现的手机号与密码片段。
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

/// 把 proto 错误映射成稳定 `xxt.error/v1` 错误：不携带 cookie / 密码 / 手机号明文。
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
        ProtoError::Auth => KernelError::new(ErrorCode::Auth, format!("{action}失败：登录态已失效"))
            .with_next(NextStep::Fix {
                hint: "重新运行 xxt login 更新会话".to_string(),
            })
            .with_details(json!({ "session_expired": true })),
        ProtoError::LoginRejected(message) => KernelError::new(
            ErrorCode::Auth,
            sanitize(&format!(
                "登录失败：{message}（若平台要求二次校验或图形验证码，该登录协议尚未取证，xxt 暂时无法自动处理）"
            )),
        )
        .with_details(json!({ "login_second_factor": "unverified" }))
        .with_next(NextStep::Fix {
            hint: "核对手机号与密码；二次校验 / 验证码登录暂标记为未验证".to_string(),
        }),
        ProtoError::Captcha { endpoint } => KernelError::new(
            ErrorCode::Captcha,
            format!("{action}触发平台安全校验：{endpoint}"),
        )
        .with_details(json!({
            "endpoint": endpoint,
            "protocol": "unverified",
        }))
        .with_next(NextStep::Fix {
            hint: "登录 / 验证码校验协议尚未取证，稍后重试或在浏览器完成验证".to_string(),
        }),
        ProtoError::Risk { endpoint, until } => KernelError::new(
            ErrorCode::RiskControl,
            format!("{action}触发平台限流或风控：{endpoint}"),
        )
        .with_details(json!({
            "endpoint": endpoint,
            "until": until,
        })),
        ProtoError::ParseDrift { endpoint, .. } => KernelError::new(
            ErrorCode::ParseDrift,
            format!("{action}失败：平台响应结构变化（{endpoint}）"),
        )
        .with_details(json!({ "endpoint": endpoint }))
        .with_next(NextStep::Fix {
            hint: "稍后重试；若持续出现请更新 xxt 以适配平台页面".to_string(),
        }),
        ProtoError::UncertainWrite(message) => KernelError::new(
            ErrorCode::WriteUnknown,
            sanitize(&format!("{action}结果不确定：{message}")),
        ),
        ProtoError::Unconfirmed => {
            KernelError::new(ErrorCode::WriteUnknown, format!("{action}未获平台确认"))
        }
    }
}
