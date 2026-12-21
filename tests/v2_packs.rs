//! v2 Chaoxing Platform、account pack 与 captcha pack 集成测试。
//!
//! 全部使用 `ReplayTransport` 与可注入的 mock 验证器，不访问真实网络。

use std::path::PathBuf;
use std::process;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{json, Value};
use xxt::chaoxing::{
    decode_cookies, encode_cookies, ChallengeVerifier, Platform, ReplayReply, ReplayTransport,
    VerifyDecision, VerifyRequest, LOGIN_GATE_PROFILE_ID,
};
use xxt::kernel::challenge::{Challenge, Challenges, NewChallenge};
use xxt::kernel::command::BoxFuture;
use xxt::kernel::config::Config;
use xxt::kernel::dispatcher::{CommandRequest, Context, Dispatcher, InvocationSource};
use xxt::kernel::error::{ErrorCode, KernelError};
use xxt::kernel::gate::{Budget, Gate, GateClass};
use xxt::kernel::registry::Registry;
use xxt::kernel::secrets::Secrets;
use xxt::kernel::services::RuntimeServices;
use xxt::kernel::solver::SolverChain;
use xxt::kernel::store::{NewProfile, NewRun, Profile, RunKind, RunState, Store, WaitingReason};
use xxt::kernel::temp::TempRoot;
use xxt::kernel::FixedClock;
use xxt::packs;
use xxt::proto::transport::{Method, Response};
use xxt_core::contract::v2::{
    AccountStatus, AccountStatusVersion, ChallengeList, ChallengeListVersion, ChallengePayload,
    ChallengePurpose, ChallengeResult, ChallengeResultVersion, ChallengeState, CommandResult,
    Diagnostic, DiagnosticVersion, ErrorCode as ContractErrorCode, NextStep, ResultVersion,
    SolverAnswerVersion,
};

static NEXT: AtomicU32 = AtomicU32::new(0);

const PROFILE_HTML: &str = r#"<span aria-label="账号：张三"></span><script>var uid = '12345';</script><script>var fid = '678';</script>"#;
const PASSWORD: &str = "S3cret-Passw0rd!";

fn zero_budgets() -> [Budget; 6] {
    [Budget {
        min_interval_ms: 0,
        burst: 1,
        jitter_ms: 0,
    }; 6]
}

struct TestDir {
    dir: PathBuf,
}

impl TestDir {
    fn new(tag: &str) -> Self {
        let dir = std::env::temp_dir().join(format!(
            "xxt-v2-packs-test-{}-{}-{}",
            process::id(),
            tag,
            NEXT.fetch_add(1, Ordering::SeqCst)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        Self { dir }
    }
}

impl Drop for TestDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

struct Env {
    dir: TestDir,
    db_path: PathBuf,
    secrets: Arc<Secrets>,
    gate: Arc<Gate>,
    replay: Arc<ReplayTransport>,
    solvers: Arc<SolverChain>,
    platform: Arc<Platform>,
    services: Arc<RuntimeServices>,
}

impl Env {
    fn new(tag: &str) -> Self {
        let dir = TestDir::new(tag);
        let db_path = dir.dir.join("xxt.db");
        let _ = Store::open(&db_path).unwrap();
        let gate = Arc::new(Gate::new(Store::open(&db_path).unwrap()).with_budgets(zero_budgets()));
        let secrets = Arc::new(Secrets::load_or_create(dir.dir.join("master.key")).unwrap());
        let replay = Arc::new(ReplayTransport::new(Vec::new()));
        let solvers = Arc::new(SolverChain::from_global_config(&Config::default()).unwrap());
        let platform = Arc::new(Platform::new(gate.clone(), secrets.clone(), replay.clone()));
        let services = Arc::new(RuntimeServices::new(
            gate.clone(),
            secrets.clone(),
            solvers.clone(),
            platform.clone(),
        ));
        Self {
            dir,
            db_path,
            secrets,
            gate,
            replay,
            solvers,
            platform,
            services,
        }
    }

    fn open_store(&self) -> Store {
        Store::open(&self.db_path).unwrap()
    }

    fn context(&self, now: i64) -> Context {
        self.context_with(now, self.services.clone())
    }

    fn context_with(&self, now: i64, services: Arc<RuntimeServices>) -> Context {
        Context::new(
            self.open_store(),
            TempRoot::new(),
            Arc::new(FixedClock::new(now)),
            Config::default(),
        )
        .with_services(services)
    }

    fn services_with(&self, verifier: Arc<dyn ChallengeVerifier>) -> Arc<RuntimeServices> {
        let platform = Arc::new(
            Platform::new(self.gate.clone(), self.secrets.clone(), self.replay.clone())
                .with_verifier(verifier),
        );
        Arc::new(RuntimeServices::new(
            self.gate.clone(),
            self.secrets.clone(),
            self.solvers.clone(),
            platform,
        ))
    }

    fn create_profile(&self, phone: &str, now: i64) -> Profile {
        let mut store = self.open_store();
        store
            .create_profile(
                NewProfile {
                    phone: phone.to_string(),
                    name: String::new(),
                    uid: String::new(),
                    fid: String::new(),
                    cookie_blob_enc: Vec::new(),
                },
                now,
            )
            .unwrap()
    }

    #[allow(clippy::too_many_arguments)]
    fn create_challenge(
        &self,
        profile_id: Option<i64>,
        run_id: Option<&str>,
        purpose: ChallengePurpose,
        kind: &str,
        scope: &str,
        payload: ChallengePayload,
        context: Option<Vec<u8>>,
        expires_at: i64,
        now: i64,
    ) -> Challenge {
        let mut store = self.open_store();
        let mut challenges = Challenges::new(&mut store, &self.secrets);
        challenges
            .create(
                NewChallenge {
                    profile_id,
                    run_id: run_id.map(str::to_string),
                    purpose,
                    kind: kind.to_string(),
                    scope: scope.to_string(),
                    payload,
                    context,
                    expires_at,
                },
                now,
            )
            .unwrap()
    }

    fn captcha(&self, id: &str) -> Challenge {
        let mut store = self.open_store();
        let challenges = Challenges::new(&mut store, &self.secrets);
        challenges.get(id).unwrap().unwrap()
    }
}

fn reply(status: u16, body: &str, cookies: &[&str]) -> ReplayReply {
    ReplayReply::Response(Response {
        status,
        location: None,
        body: body.to_string(),
        set_cookies: cookies.iter().map(|value| value.to_string()).collect(),
    })
}

fn login_ok(cookies: &[&str]) -> ReplayReply {
    reply(200, r#"{"status":true}"#, cookies)
}

fn login_rejected(message: &str) -> ReplayReply {
    reply(
        200,
        &json!({"status": false, "msg2": message}).to_string(),
        &["_uid=should-not-persist; Path=/"],
    )
}

fn profile_reply(cookies: &[&str]) -> ReplayReply {
    reply(200, PROFILE_HTML, cookies)
}

fn platform_payload(course_id: &str) -> ChallengePayload {
    ChallengePayload {
        prompt: Some("请输入图形验证码".to_string()),
        context: Some(json!({
            "courseId": course_id,
            "classId": "2",
            "cpi": "3",
            "workRelationId": "4",
            "workAnswerId": "5"
        })),
        assets: Vec::new(),
    }
}

fn answer_args(id: &str, answer: &str) -> Value {
    json!({
        "id": id,
        "input": {
            "schema_version": SolverAnswerVersion::AS_STR,
            "challenge_id": id,
            "answer": answer
        }
    })
}

async fn invoke(ctx: &mut Context, request: CommandRequest) -> Result<Value, KernelError> {
    let dispatcher = Dispatcher::new(Registry::builtin_with(packs::commands()).unwrap());
    dispatcher.invoke(ctx, request).await
}

fn raw_context_enc(db_path: &PathBuf, id: &str) -> Option<Vec<u8>> {
    let conn = rusqlite::Connection::open(db_path).unwrap();
    conn.query_row(
        "SELECT context_enc FROM captchas WHERE id = ?1",
        [id],
        |row| row.get::<_, Option<Vec<u8>>>(0),
    )
    .unwrap()
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct SeenVerify {
    profile_id: i64,
    purpose: ChallengePurpose,
    kind: String,
    scope: String,
    answer: Value,
    context: Option<Vec<u8>>,
}

struct RecordingVerifier {
    decision: VerifyDecision,
    delay_ms: u64,
    seen: Mutex<Vec<SeenVerify>>,
}

impl RecordingVerifier {
    fn new(decision: VerifyDecision, delay_ms: u64) -> Self {
        Self {
            decision,
            delay_ms,
            seen: Mutex::new(Vec::new()),
        }
    }

    fn calls(&self) -> usize {
        self.seen.lock().unwrap().len()
    }

    fn seen(&self) -> Vec<SeenVerify> {
        self.seen.lock().unwrap().clone()
    }
}

impl ChallengeVerifier for RecordingVerifier {
    fn verify<'a>(
        &'a self,
        _platform: &'a Platform,
        _store: &'a mut Store,
        request: &'a VerifyRequest,
    ) -> BoxFuture<'a, Result<VerifyDecision, KernelError>> {
        let decision = self.decision;
        let delay_ms = self.delay_ms;
        let seen = SeenVerify {
            profile_id: request.profile_id,
            purpose: request.purpose,
            kind: request.kind.clone(),
            scope: request.scope.clone(),
            answer: request.answer.clone(),
            context: request.context.clone(),
        };
        self.seen.lock().unwrap().push(seen);
        Box::pin(async move {
            if delay_ms > 0 {
                tokio::time::sleep(Duration::from_millis(delay_ms)).await;
            }
            Ok(decision)
        })
    }
}

#[tokio::test]
async fn login_existing_profile_saves_encrypted_cookie_and_uses_gate() {
    let env = Env::new("login-existing");
    let existing = env.create_profile("13800000001", 900);
    env.replay
        .push(login_ok(&["_uid=abc123; Path=/", "uf=tokenXYZ; Path=/"]));
    env.replay.push(profile_reply(&["rot=next1; Path=/"]));
    let mut ctx = env.context(1_000);

    let value = invoke(
        &mut ctx,
        CommandRequest::new(
            "account.login",
            json!({"phone": "13800000001", "password": PASSWORD}),
            InvocationSource::Local,
        ),
    )
    .await
    .unwrap();

    let result: CommandResult = serde_json::from_value(value.clone()).unwrap();
    assert_eq!(result.schema_version, ResultVersion);
    assert!(result.ok);
    assert_eq!(result.command, "account.login");
    let profile = result.profile.as_ref().unwrap();
    assert_eq!(profile.id, existing.id);
    assert_eq!(profile.phone_masked, "138****0001");
    assert_eq!(profile.name, "张三");
    assert_eq!(profile.uid, "12345");
    assert_eq!(profile.fid, "678");
    assert_eq!(profile.last_login_at, Some(1_000));
    let session = result.session.as_ref().unwrap();
    assert!(session.logged_in);
    assert!(session.cookie_updated);
    assert!(!session.created);

    let serialized = value.to_string();
    assert!(!serialized.contains(PASSWORD));
    assert!(!serialized.contains("abc123"));
    assert!(!serialized.contains("tokenXYZ"));
    assert!(!serialized.contains("13800000001"));

    let store = env.open_store();
    let stored = store.profile(existing.id).unwrap().unwrap();
    assert_eq!(stored.uid, "12345");
    assert_eq!(stored.fid, "678");
    assert_eq!(stored.name, "张三");
    assert_eq!(stored.last_login_at, Some(1_000));
    assert!(!stored.cookie_blob_enc.is_empty());
    let raw_blob = String::from_utf8_lossy(&stored.cookie_blob_enc);
    assert!(!raw_blob.contains("abc123"));
    assert!(!raw_blob.contains("tokenXYZ"));
    let jar = decode_cookies(&env.secrets, "13800000001", &stored.cookie_blob_enc).unwrap();
    assert_eq!(jar.get("_uid"), Some("abc123"));
    assert_eq!(jar.get("uf"), Some("tokenXYZ"));
    assert_eq!(jar.get("rot"), Some("next1"));

    let calls = env.replay.calls();
    assert_eq!(calls.len(), 2);
    assert_eq!(calls[0].profile_id, existing.id);
    assert_eq!(calls[0].scope, "endpoint:passport2/fanyalogin");
    assert_eq!(calls[0].class, GateClass::Auth);
    assert_eq!(calls[0].method, Method::Post);
    assert!(calls[0].url.contains("passport2.chaoxing.com/fanyalogin"));
    let login_form = calls[0]
        .form
        .iter()
        .map(|(key, value)| (key.as_str(), value.as_str()))
        .collect::<Vec<_>>();
    assert!(login_form.iter().any(|(key, _)| *key == "uname"));
    assert!(login_form.iter().any(|(key, _)| *key == "password"));
    assert!(!login_form
        .iter()
        .any(|(_, value)| *value == PASSWORD || *value == "13800000001"));
    assert_eq!(calls[1].profile_id, existing.id);
    assert_eq!(calls[1].scope, "endpoint:i/base");
    assert_eq!(calls[1].class, GateClass::Auth);
    assert_eq!(calls[1].method, Method::Get);
    assert_eq!(env.gate.in_flight(), 0);
}

#[tokio::test]
async fn first_login_new_profile_requires_local_and_creates_after_probe() {
    let env = Env::new("login-new");

    let mut http_ctx = env.context(1_000);
    let err = invoke(
        &mut http_ctx,
        CommandRequest::new(
            "account.login",
            json!({"phone": "13800000002", "password": PASSWORD}),
            InvocationSource::Http,
        ),
    )
    .await
    .unwrap_err();
    assert_eq!(err.code(), ErrorCode::Forbidden);
    assert_eq!(env.replay.call_count(), 0);
    assert!(env
        .open_store()
        .profile_by_phone("13800000002")
        .unwrap()
        .is_none());
    assert!(!err.message().contains(PASSWORD));
    assert!(!err.message().contains("13800000002"));
    assert!(!err.to_string().contains(PASSWORD));
    assert!(!err.to_string().contains("13800000002"));

    env.replay
        .push(login_ok(&["_uid=newuser; Path=/", "uf=newuf; Path=/"]));
    env.replay.push(profile_reply(&["rot=newrot; Path=/"]));
    let mut local_ctx = env.context(1_000);
    let value = invoke(
        &mut local_ctx,
        CommandRequest::new(
            "account.login",
            json!({"phone": "13800000002", "password": PASSWORD}),
            InvocationSource::Local,
        ),
    )
    .await
    .unwrap();
    let result: CommandResult = serde_json::from_value(value).unwrap();
    let profile = result.profile.unwrap();
    assert_eq!(profile.phone_masked, "138****0002");
    assert_eq!(profile.name, "张三");
    assert_eq!(profile.uid, "12345");
    assert_eq!(profile.fid, "678");
    let session = result.session.unwrap();
    assert!(session.logged_in);
    assert!(session.created);
    assert!(session.cookie_updated);

    let stored = env
        .open_store()
        .profile_by_phone("13800000002")
        .unwrap()
        .unwrap();
    assert_eq!(stored.id, profile.id);
    assert_eq!(stored.last_login_at, Some(1_000));
    let jar = decode_cookies(&env.secrets, "13800000002", &stored.cookie_blob_enc).unwrap();
    assert_eq!(jar.get("_uid"), Some("newuser"));
    assert_eq!(jar.get("uf"), Some("newuf"));
    assert_eq!(jar.get("rot"), Some("newrot"));

    let calls = env.replay.calls();
    assert_eq!(calls.len(), 2);
    assert!(calls
        .iter()
        .all(|call| call.profile_id == LOGIN_GATE_PROFILE_ID));
    assert_eq!(calls[0].class, GateClass::Auth);
    assert_eq!(calls[1].scope, "endpoint:i/base");
    assert_eq!(env.gate.in_flight(), 0);
}

#[tokio::test]
async fn login_rejection_does_not_create_or_modify_profile_and_hides_secrets() {
    let env = Env::new("login-rejected");
    env.replay.push(login_rejected("用户名或密码错误"));
    let mut ctx = env.context(1_000);
    let err = invoke(
        &mut ctx,
        CommandRequest::new(
            "account.login",
            json!({"phone": "13800000003", "password": PASSWORD}),
            InvocationSource::Local,
        ),
    )
    .await
    .unwrap_err();
    assert_eq!(err.code(), ErrorCode::Auth);
    let text = format!("{err} {err:?}");
    assert!(text.contains("用户名或密码错误"));
    assert!(!text.contains(PASSWORD));
    assert!(!text.contains("13800000003"));
    assert_eq!(env.replay.call_count(), 1);
    assert!(env
        .open_store()
        .profile_by_phone("13800000003")
        .unwrap()
        .is_none());

    let existing = env.create_profile("13800000004", 900);
    env.replay.push(login_rejected("账号被锁定"));
    let mut ctx = env.context(1_000);
    let err = invoke(
        &mut ctx,
        CommandRequest::new(
            "account.login",
            json!({"phone": "13800000004", "password": PASSWORD}),
            InvocationSource::Local,
        ),
    )
    .await
    .unwrap_err();
    assert_eq!(err.code(), ErrorCode::Auth);
    let stored = env.open_store().profile(existing.id).unwrap().unwrap();
    assert!(stored.cookie_blob_enc.is_empty());
    assert_eq!(stored.last_login_at, None);
    assert_eq!(env.replay.call_count(), 2);
}

#[tokio::test]
async fn login_second_factor_is_explicitly_unverified_without_fabricating_challenge() {
    let env = Env::new("login-2fa");
    let existing = env.create_profile("13800000005", 900);
    env.replay.push(login_rejected("需要二次校验"));
    let mut ctx = env.context(1_000);
    let err = invoke(
        &mut ctx,
        CommandRequest::new(
            "account.login",
            json!({"phone": "13800000005", "password": PASSWORD}),
            InvocationSource::Local,
        )
        .with_profile(existing.id),
    )
    .await
    .unwrap_err();
    assert_eq!(err.code(), ErrorCode::Auth);
    assert!(err.message().contains("需要二次校验"));
    assert!(err.message().contains("未取证"));
    let details = err.details().unwrap();
    assert_eq!(details["login_second_factor"], "unverified");
    assert!(!err.to_string().contains(PASSWORD));

    let mut store = env.open_store();
    let challenges = Challenges::new(&mut store, &env.secrets);
    assert!(challenges
        .list_open(Some(existing.id), None, 1_000)
        .unwrap()
        .is_empty());
    assert!(challenges.list_open(None, None, 1_000).unwrap().is_empty());
    let stored = env.open_store().profile(existing.id).unwrap().unwrap();
    assert!(stored.cookie_blob_enc.is_empty());
    assert_eq!(env.replay.call_count(), 1);
}

#[tokio::test]
async fn cookie_ciphertext_is_bound_and_rotation_is_persisted() {
    let env = Env::new("cookie-aead");
    let profile = env.create_profile("13800000006", 900);
    env.replay.push(login_ok(&["_uid=cookie-secret; Path=/"]));
    env.replay.push(profile_reply(&[]));
    let mut store = env.open_store();
    let login = env
        .platform
        .login(
            &mut store,
            xxt::chaoxing::LoginInput {
                phone: "13800000006",
                password: PASSWORD,
                allow_create: false,
                requested_profile: Some(profile.id),
            },
            1_000,
        )
        .await
        .unwrap();
    assert_eq!(login.profile.id, profile.id);
    assert!(login.cookie_updated);

    let blob = login.profile.cookie_blob_enc.clone();
    assert!(!blob.is_empty());
    let raw = String::from_utf8_lossy(&blob);
    assert!(!raw.contains("cookie-secret"));
    let jar = decode_cookies(&env.secrets, "13800000006", &blob).unwrap();
    assert_eq!(jar.get("_uid"), Some("cookie-secret"));
    assert_eq!(jar.get("rot"), None);

    let other_key = env.dir.dir.join("other.key");
    let wrong_secrets = Secrets::load_or_create(&other_key).unwrap();
    let err = decode_cookies(&wrong_secrets, "13800000006", &blob).unwrap_err();
    assert_eq!(err.code(), ErrorCode::Internal);
    assert!(!err.to_string().contains("cookie-secret"));
    let err = decode_cookies(&env.secrets, "13900000006", &blob).unwrap_err();
    assert_eq!(err.code(), ErrorCode::Internal);

    env.replay.push(profile_reply(&["rot=rotated-1; Path=/"]));
    let outcome = env.platform.probe(&mut store, &profile).await.unwrap();
    assert!(outcome.logged_in);
    assert_eq!(outcome.name.as_deref(), Some("张三"));
    assert!(outcome.cookie_updated);
    let after_rotation = store.profile(profile.id).unwrap().unwrap();
    assert_ne!(after_rotation.cookie_blob_enc, blob);
    assert_eq!(after_rotation.last_login_at, Some(1_000));
    let jar = decode_cookies(&env.secrets, "13800000006", &after_rotation.cookie_blob_enc).unwrap();
    assert_eq!(jar.get("_uid"), Some("cookie-secret"));
    assert_eq!(jar.get("rot"), Some("rotated-1"));

    env.replay.push(profile_reply(&[]));
    let outcome = env.platform.probe(&mut store, &profile).await.unwrap();
    assert!(outcome.logged_in);
    assert!(!outcome.cookie_updated);
    let unchanged = store.profile(profile.id).unwrap().unwrap();
    assert_eq!(unchanged.cookie_blob_enc, after_rotation.cookie_blob_enc);
    assert_eq!(env.replay.call_count(), 4);
}

#[tokio::test]
async fn concurrent_probes_share_profile_session_without_clobbering_cookies() {
    let env = Env::new("cookie-concurrent");
    let profile = env.create_profile("13800000007", 900);
    env.replay.push(profile_reply(&["a=1; Path=/"]));
    env.replay.push(profile_reply(&["b=2; Path=/"]));
    let platform = env.platform.clone();
    let profile_id = profile.id;
    let mut stores = Vec::new();
    for _ in 0..2 {
        stores.push(env.open_store());
    }
    let mut tasks = Vec::new();
    for mut store in stores {
        let platform = platform.clone();
        tasks.push(tokio::spawn(async move {
            let current = {
                // 每次任务按 id 读取 profile 快照，模拟两个并发调用。
                let _ = &mut store;
                store.profile(profile_id).unwrap().unwrap()
            };
            platform.probe(&mut store, &current).await
        }));
    }
    for task in tasks {
        let outcome = task.await.unwrap().unwrap();
        assert!(outcome.logged_in);
    }
    let stored = env.open_store().profile(profile.id).unwrap().unwrap();
    let jar = decode_cookies(&env.secrets, "13800000007", &stored.cookie_blob_enc).unwrap();
    assert_eq!(jar.get("a"), Some("1"));
    assert_eq!(jar.get("b"), Some("2"));
    assert_eq!(env.replay.call_count(), 2);
}

#[tokio::test]
async fn gate_backoff_blocks_before_transport_without_consuming_cookie() {
    let env = Env::new("gate-backoff");
    let profile = env.create_profile("13800000008", 900);
    let backoff = env
        .gate
        .note_hit(profile.id, "endpoint:i/base", GateClass::Auth)
        .unwrap();
    assert!(backoff.backoff_until_ms > 0);
    let mut store = env.open_store();
    let err = env.platform.probe(&mut store, &profile).await.unwrap_err();
    assert_eq!(err.code(), ErrorCode::RiskControl);
    assert_eq!(err.details().unwrap()["endpoint"], "endpoint:i/base");
    assert_eq!(env.replay.call_count(), 0);
    assert_eq!(env.gate.in_flight(), 0);
    let stored = store.profile(profile.id).unwrap().unwrap();
    assert!(stored.cookie_blob_enc.is_empty());
}

#[tokio::test]
async fn default_verifier_reuses_work_verify_code_and_persists_rotated_cookie() {
    let env = Env::new("verify-work");
    let profile = env.create_profile("13800000009", 900);
    let challenge = env.create_challenge(
        Some(profile.id),
        Some("run-1"),
        ChallengePurpose::Platform,
        "image",
        "work:42",
        platform_payload("course-1"),
        None,
        5_000,
        1_000,
    );
    env.replay.push(reply(
        200,
        r#"{"status":true,"enc":"enc-value","msg":"ok"}"#,
        &["rot=verify1; Path=/"],
    ));
    let mut ctx = env.context(1_000);
    let value = invoke(
        &mut ctx,
        CommandRequest::new(
            "captcha.answer",
            answer_args(&challenge.id, "ab12"),
            InvocationSource::Local,
        )
        .with_profile(profile.id),
    )
    .await
    .unwrap();
    let result: ChallengeResult = serde_json::from_value(value).unwrap();
    assert_eq!(result.schema_version, ChallengeResultVersion);
    assert_eq!(result.id, challenge.id);
    assert_eq!(result.purpose, ChallengePurpose::Platform);
    assert_eq!(result.kind, "image");
    assert_eq!(result.state, ChallengeState::Consumed);
    assert_eq!(result.attempts, 0);
    assert_eq!(
        result.next,
        Some(NextStep::Command {
            command: vec!["run".to_string(), "resume".to_string(), "run-1".to_string()]
        })
    );

    let calls = env.replay.calls();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].profile_id, profile.id);
    assert_eq!(calls[0].scope, "endpoint:mooc-ans/work/verify/code");
    assert_eq!(calls[0].class, GateClass::Write);
    assert_eq!(calls[0].method, Method::Get);
    assert!(calls[0].url.contains("mooc-ans/work/verify/code"));
    let query = |name: &str| {
        calls[0]
            .query
            .iter()
            .find(|(key, _)| key == name)
            .map(|(_, value)| value.as_str())
    };
    assert_eq!(query("courseId"), Some("course-1"));
    assert_eq!(query("classId"), Some("2"));
    assert_eq!(query("cpi"), Some("3"));
    assert_eq!(query("workId"), Some("4"));
    assert_eq!(query("answerId"), Some("5"));
    assert_eq!(query("inputCode"), Some("ab12"));

    let stored = env.open_store().profile(profile.id).unwrap().unwrap();
    assert_eq!(stored.last_login_at, None);
    let jar = decode_cookies(&env.secrets, "13800000009", &stored.cookie_blob_enc).unwrap();
    assert_eq!(jar.get("rot"), Some("verify1"));
    let done = env.captcha(&challenge.id);
    assert_eq!(done.state, ChallengeState::Consumed);
    assert_eq!(raw_context_enc(&env.db_path, &challenge.id), None);
}

#[tokio::test]
async fn pending_filters_by_profile_run_and_ownership_without_leaking_context() {
    let env = Env::new("pending");
    let a = env.create_profile("13800000010", 900);
    let b = env.create_profile("13800000011", 900);
    let run_a = env.create_challenge(
        Some(a.id),
        Some("run-a"),
        ChallengePurpose::Platform,
        "image",
        "work:1",
        platform_payload("c1"),
        None,
        5_000,
        1_000,
    );
    let run_b = env.create_challenge(
        Some(a.id),
        Some("run-b"),
        ChallengePurpose::Platform,
        "image",
        "work:2",
        platform_payload("c2"),
        None,
        5_000,
        1_000,
    );
    let expired = env.create_challenge(
        Some(a.id),
        Some("run-old"),
        ChallengePurpose::Platform,
        "image",
        "work:3",
        platform_payload("c3"),
        None,
        1_500,
        1_000,
    );
    let login = env.create_challenge(
        None,
        None,
        ChallengePurpose::Login,
        "image",
        "login",
        ChallengePayload {
            prompt: Some("登录验证".to_string()),
            context: None,
            assets: Vec::new(),
        },
        Some(b"SECRET_CTX_NO_LEAK".to_vec()),
        5_000,
        1_000,
    );
    let b_challenge = env.create_challenge(
        Some(b.id),
        None,
        ChallengePurpose::Platform,
        "image",
        "work:4",
        platform_payload("c4"),
        None,
        5_000,
        1_000,
    );

    let mut ctx = env.context_with(2_000, env.services.clone());
    let value = invoke(
        &mut ctx,
        CommandRequest::new(
            "captcha.pending",
            json!({"run": "run-a"}),
            InvocationSource::Local,
        )
        .with_profile(a.id),
    )
    .await
    .unwrap();
    let list: ChallengeList = serde_json::from_value(value.clone()).unwrap();
    assert_eq!(list.schema_version, ChallengeListVersion);
    assert_eq!(list.challenges.len(), 1);
    assert_eq!(list.challenges[0].id, run_a.id);
    assert_eq!(list.challenges[0].state, ChallengeState::Pending);
    assert_eq!(list.challenges[0].purpose, ChallengePurpose::Platform);
    assert!(!value.to_string().contains("SECRET_CTX"));

    let mut ctx = env.context_with(2_000, env.services.clone());
    let value = invoke(
        &mut ctx,
        CommandRequest::new("captcha.pending", json!({}), InvocationSource::Local)
            .with_profile(a.id),
    )
    .await
    .unwrap();
    let list: ChallengeList = serde_json::from_value(value).unwrap();
    let ids = list
        .challenges
        .iter()
        .map(|challenge| challenge.id.as_str())
        .collect::<Vec<_>>();
    assert!(ids.contains(&run_a.id.as_str()));
    assert!(ids.contains(&run_b.id.as_str()));
    assert!(!ids.contains(&expired.id.as_str()));
    assert!(!ids.contains(&login.id.as_str()));
    assert_eq!(env.captcha(&expired.id).state, ChallengeState::Expired);
    assert_eq!(raw_context_enc(&env.db_path, &expired.id), None);

    let mut ctx = env.context_with(2_000, env.services.clone());
    let value = invoke(
        &mut ctx,
        CommandRequest::new("captcha.pending", json!({}), InvocationSource::Local)
            .with_profile(b.id),
    )
    .await
    .unwrap();
    let list: ChallengeList = serde_json::from_value(value).unwrap();
    assert_eq!(list.challenges.len(), 1);
    assert_eq!(list.challenges[0].id, b_challenge.id);

    let mut ctx = env.context_with(2_000, env.services.clone());
    let value = invoke(
        &mut ctx,
        CommandRequest::new("captcha.pending", json!({}), InvocationSource::Local),
    )
    .await
    .unwrap();
    let list: ChallengeList = serde_json::from_value(value).unwrap();
    assert_eq!(list.challenges.len(), 1);
    assert_eq!(list.challenges[0].id, login.id);
    assert_eq!(list.challenges[0].purpose, ChallengePurpose::Login);
    let serialized = serde_json::to_string(&list).unwrap();
    assert!(!serialized.contains("SECRET_CTX_NO_LEAK"));
    assert!(!serialized.contains("context_enc"));

    let mut ctx = env.context_with(2_000, env.services.clone());
    let err = invoke(
        &mut ctx,
        CommandRequest::new("captcha.pending", json!({}), InvocationSource::Http),
    )
    .await
    .unwrap_err();
    assert_eq!(err.code(), ErrorCode::ProfileRequired);

    let mut ctx = env.context_with(2_000, env.services.clone());
    let err = invoke(
        &mut ctx,
        CommandRequest::new("captcha.pending", json!({}), InvocationSource::Local)
            .with_profile(9_999),
    )
    .await
    .unwrap_err();
    assert_eq!(err.code(), ErrorCode::NotFound);
}

#[tokio::test]
async fn answer_claim_is_one_shot_under_concurrency() {
    let env = Env::new("answer-concurrent");
    let profile = env.create_profile("13800000012", 900);
    let challenge = env.create_challenge(
        Some(profile.id),
        Some("run-c"),
        ChallengePurpose::Platform,
        "image",
        "work:9",
        platform_payload("c9"),
        None,
        5_000,
        1_000,
    );
    let mock = Arc::new(RecordingVerifier::new(VerifyDecision::Accepted, 120));
    let services = env.services_with(mock.clone());
    let profile_id = profile.id;

    let first = {
        let mut ctx = env.context_with(1_000, services.clone());
        let request = CommandRequest::new(
            "captcha.answer",
            answer_args(&challenge.id, "first"),
            InvocationSource::Local,
        )
        .with_profile(profile_id);
        tokio::spawn(async move {
            let _ = &mut ctx;
            invoke(&mut ctx, request).await
        })
    };
    for _ in 0..200 {
        if mock.calls() == 1 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(2)).await;
    }
    assert_eq!(mock.calls(), 1);

    let mut second_ctx = env.context_with(1_000, services.clone());
    let err = invoke(
        &mut second_ctx,
        CommandRequest::new(
            "captcha.answer",
            answer_args(&challenge.id, "second"),
            InvocationSource::Local,
        )
        .with_profile(profile_id),
    )
    .await
    .unwrap_err();
    assert_eq!(err.code(), ErrorCode::Conflict);
    assert_eq!(mock.calls(), 1);

    let first_value = first.await.unwrap().unwrap();
    let result: ChallengeResult = serde_json::from_value(first_value).unwrap();
    assert_eq!(result.state, ChallengeState::Consumed);
    assert_eq!(env.captcha(&challenge.id).state, ChallengeState::Consumed);
    assert_eq!(mock.calls(), 1);

    let mut third_ctx = env.context_with(1_000, services.clone());
    let err = invoke(
        &mut third_ctx,
        CommandRequest::new(
            "captcha.answer",
            answer_args(&challenge.id, "third"),
            InvocationSource::Local,
        )
        .with_profile(profile_id),
    )
    .await
    .unwrap_err();
    assert_eq!(err.code(), ErrorCode::Conflict);
    assert_eq!(mock.calls(), 1);
}

#[tokio::test]
async fn wrong_answers_return_to_pending_until_failed() {
    let env = Env::new("answer-wrong");
    let profile = env.create_profile("13800000013", 900);
    let challenge = env.create_challenge(
        Some(profile.id),
        None,
        ChallengePurpose::Platform,
        "image",
        "work:10",
        platform_payload("c10"),
        None,
        5_000,
        1_000,
    );
    let mock = Arc::new(RecordingVerifier::new(VerifyDecision::Rejected, 0));
    let services = env.services_with(mock.clone());
    for attempt in 1..=3u32 {
        let mut ctx = env.context_with(1_000, services.clone());
        let value = invoke(
            &mut ctx,
            CommandRequest::new(
                "captcha.answer",
                answer_args(&challenge.id, "wrong"),
                InvocationSource::Local,
            )
            .with_profile(profile.id),
        )
        .await
        .unwrap();
        let result: ChallengeResult = serde_json::from_value(value).unwrap();
        assert_eq!(result.attempts, attempt);
        if attempt < 3 {
            assert_eq!(result.state, ChallengeState::Pending);
            assert!(matches!(result.next, Some(NextStep::Fix { .. })));
        } else {
            assert_eq!(result.state, ChallengeState::Failed);
            assert!(matches!(result.next, Some(NextStep::Fix { .. })));
        }
    }
    assert_eq!(mock.calls(), 3);
    let failed = env.captcha(&challenge.id);
    assert_eq!(failed.state, ChallengeState::Failed);
    assert_eq!(failed.attempts, 3);

    let mut ctx = env.context_with(1_000, services.clone());
    let err = invoke(
        &mut ctx,
        CommandRequest::new(
            "captcha.answer",
            answer_args(&challenge.id, "again"),
            InvocationSource::Local,
        )
        .with_profile(profile.id),
    )
    .await
    .unwrap_err();
    assert_eq!(err.code(), ErrorCode::Conflict);
    assert_eq!(mock.calls(), 3);

    let mut ctx = env.context_with(1_000, services.clone());
    let err = invoke(
        &mut ctx,
        CommandRequest::new(
            "captcha.answer",
            json!({
                "id": challenge.id,
                "input": {
                    "schema_version": SolverAnswerVersion::AS_STR,
                    "challenge_id": "someone-else",
                    "answer": "x"
                }
            }),
            InvocationSource::Local,
        )
        .with_profile(profile.id),
    )
    .await
    .unwrap_err();
    assert_eq!(err.code(), ErrorCode::ValidationFailed);
    assert_eq!(mock.calls(), 3);
}

#[tokio::test]
async fn login_challenge_requires_local_and_clears_context_after_consumption() {
    let env = Env::new("answer-login");
    let context_bytes = b"resume-context-without-password".to_vec();
    let challenge = env.create_challenge(
        None,
        None,
        ChallengePurpose::Login,
        "image",
        "login",
        ChallengePayload {
            prompt: Some("登录验证".to_string()),
            context: None,
            assets: Vec::new(),
        },
        Some(context_bytes.clone()),
        5_000,
        1_000,
    );
    let mock = Arc::new(RecordingVerifier::new(VerifyDecision::Accepted, 0));
    let services = env.services_with(mock.clone());

    let owner = env.create_profile("13800000099", 900);
    for source in [InvocationSource::Http, InvocationSource::Agent] {
        let mut ctx = env.context_with(1_000, services.clone());
        let err = invoke(
            &mut ctx,
            CommandRequest::new("captcha.answer", answer_args(&challenge.id, "ok"), source),
        )
        .await
        .unwrap_err();
        assert_eq!(err.code(), ErrorCode::Forbidden);

        let mut ctx = env.context_with(1_000, services.clone());
        let err = invoke(
            &mut ctx,
            CommandRequest::new("captcha.answer", answer_args(&challenge.id, "ok"), source)
                .with_profile(owner.id),
        )
        .await
        .unwrap_err();
        assert_eq!(err.code(), ErrorCode::Forbidden);
    }
    assert_eq!(mock.calls(), 0);
    assert_eq!(env.captcha(&challenge.id).state, ChallengeState::Pending);

    let mut ctx = env.context_with(1_000, services.clone());
    let value = invoke(
        &mut ctx,
        CommandRequest::new(
            "captcha.answer",
            answer_args(&challenge.id, "ok"),
            InvocationSource::Local,
        ),
    )
    .await
    .unwrap();
    let result: ChallengeResult = serde_json::from_value(value).unwrap();
    assert_eq!(result.purpose, ChallengePurpose::Login);
    assert_eq!(result.state, ChallengeState::Consumed);
    assert!(matches!(result.next, Some(NextStep::Fix { .. })));
    let seen = mock.seen();
    assert_eq!(seen.len(), 1);
    assert_eq!(seen[0].profile_id, LOGIN_GATE_PROFILE_ID);
    assert_eq!(seen[0].purpose, ChallengePurpose::Login);
    assert_eq!(seen[0].context.as_deref(), Some(context_bytes.as_slice()));
    assert_eq!(raw_context_enc(&env.db_path, &challenge.id), None);
    assert_eq!(env.replay.call_count(), 0);
}

#[tokio::test]
async fn expired_challenge_returns_expired_result_without_verifier_or_context() {
    let env = Env::new("answer-expired");
    let challenge = env.create_challenge(
        None,
        None,
        ChallengePurpose::Login,
        "image",
        "login",
        ChallengePayload {
            prompt: None,
            context: None,
            assets: Vec::new(),
        },
        Some(b"expiring-context".to_vec()),
        1_500,
        1_000,
    );
    let mock = Arc::new(RecordingVerifier::new(VerifyDecision::Accepted, 0));
    let services = env.services_with(mock.clone());
    let mut ctx = env.context_with(2_000, services);
    let value = invoke(
        &mut ctx,
        CommandRequest::new(
            "captcha.answer",
            answer_args(&challenge.id, "late"),
            InvocationSource::Local,
        ),
    )
    .await
    .unwrap();
    let result: ChallengeResult = serde_json::from_value(value).unwrap();
    assert_eq!(result.state, ChallengeState::Expired);
    assert!(matches!(result.next, Some(NextStep::Fix { .. })));
    assert_eq!(mock.calls(), 0);
    assert_eq!(raw_context_enc(&env.db_path, &challenge.id), None);
    assert_eq!(env.replay.call_count(), 0);
}

#[tokio::test]
async fn answer_enforces_profile_ownership() {
    let env = Env::new("answer-ownership");
    let a = env.create_profile("13800000014", 900);
    let b = env.create_profile("13800000015", 900);
    let challenge = env.create_challenge(
        Some(a.id),
        None,
        ChallengePurpose::Platform,
        "image",
        "work:11",
        platform_payload("c11"),
        None,
        5_000,
        1_000,
    );
    let mock = Arc::new(RecordingVerifier::new(VerifyDecision::Accepted, 0));
    let services = env.services_with(mock.clone());

    let mut ctx = env.context_with(1_000, services.clone());
    let err = invoke(
        &mut ctx,
        CommandRequest::new(
            "captcha.answer",
            answer_args(&challenge.id, "ok"),
            InvocationSource::Local,
        )
        .with_profile(b.id),
    )
    .await
    .unwrap_err();
    assert_eq!(err.code(), ErrorCode::Forbidden);
    let mut ctx = env.context_with(1_000, services.clone());
    let err = invoke(
        &mut ctx,
        CommandRequest::new(
            "captcha.answer",
            answer_args(&challenge.id, "ok"),
            InvocationSource::Local,
        ),
    )
    .await
    .unwrap_err();
    assert_eq!(err.code(), ErrorCode::ProfileRequired);
    assert_eq!(mock.calls(), 0);

    let mut ctx = env.context_with(1_000, services.clone());
    let value = invoke(
        &mut ctx,
        CommandRequest::new(
            "captcha.answer",
            answer_args(&challenge.id, "ok"),
            InvocationSource::Http,
        )
        .with_profile(a.id),
    )
    .await
    .unwrap();
    let result: ChallengeResult = serde_json::from_value(value).unwrap();
    assert_eq!(result.state, ChallengeState::Consumed);
    assert_eq!(mock.calls(), 1);
}

#[tokio::test]
async fn default_verifier_reports_login_protocol_as_unverified_without_network() {
    let env = Env::new("verify-login-unverified");
    let challenge = env.create_challenge(
        None,
        None,
        ChallengePurpose::Login,
        "image",
        "login",
        ChallengePayload {
            prompt: None,
            context: None,
            assets: Vec::new(),
        },
        Some(b"login-context".to_vec()),
        5_000,
        1_000,
    );
    let mut ctx = env.context(1_000);
    let err = invoke(
        &mut ctx,
        CommandRequest::new(
            "captcha.answer",
            answer_args(&challenge.id, "ok"),
            InvocationSource::Local,
        ),
    )
    .await
    .unwrap_err();
    assert_eq!(err.code(), ErrorCode::Unsupported);
    assert_eq!(err.details().unwrap()["protocol"], "unverified");
    assert_eq!(env.replay.call_count(), 0);
    let after = env.captcha(&challenge.id);
    assert_eq!(after.state, ChallengeState::Pending);
    assert_eq!(after.attempts, 0);
}

#[tokio::test]
async fn status_local_is_offline_and_scopes_profiles() {
    let env = Env::new("status-local");
    let a = env.create_profile("13800000016", 900);
    let b = env.create_profile("13900000017", 900);
    let mut store = env.open_store();
    store
        .create_run(
            NewRun {
                id: "run-a".to_string(),
                profile_id: a.id,
                kind: RunKind::Study,
                input_digest: "digest-a".to_string(),
                checkpoint: "{}".to_string(),
            },
            1_000,
        )
        .unwrap();
    store
        .create_run(
            NewRun {
                id: "run-b".to_string(),
                profile_id: b.id,
                kind: RunKind::Study,
                input_digest: "digest-b".to_string(),
                checkpoint: "{}".to_string(),
            },
            1_000,
        )
        .unwrap();
    store
        .update_run_state(
            "run-b",
            RunState::Waiting,
            Some(WaitingReason::Manual),
            Some(2_000),
            1_000,
        )
        .unwrap();
    store
        .create_run(
            NewRun {
                id: "run-done".to_string(),
                profile_id: b.id,
                kind: RunKind::Study,
                input_digest: "digest-d".to_string(),
                checkpoint: "{}".to_string(),
            },
            1_000,
        )
        .unwrap();
    store
        .update_run_state("run-done", RunState::Done, None, None, 1_000)
        .unwrap();
    env.gate
        .note_hit(a.id, "endpoint:i/base", GateClass::Auth)
        .unwrap();

    let mut ctx = env.context(1_100);
    let value = invoke(
        &mut ctx,
        CommandRequest::new("account.status", json!({}), InvocationSource::Local),
    )
    .await
    .unwrap();
    let status: AccountStatus = serde_json::from_value(value.clone()).unwrap();
    assert_eq!(status.schema_version, AccountStatusVersion);
    assert_eq!(status.selected_profile, None);
    assert_eq!(status.profiles.len(), 2);
    let pa = status
        .profiles
        .iter()
        .find(|p| p.profile_id == a.id)
        .unwrap();
    assert_eq!(pa.phone_masked, "138****0016");
    assert!(!pa.session_present);
    assert_eq!(pa.gates.len(), 1);
    assert_eq!(pa.gates[0].class, "Auth");
    assert!(pa.gates[0].backoff_until_ms.is_some());
    let runs_a = pa
        .active_runs
        .iter()
        .map(|run| run.id.as_str())
        .collect::<Vec<_>>();
    assert_eq!(runs_a, vec!["run-a"]);
    let pb = status
        .profiles
        .iter()
        .find(|p| p.profile_id == b.id)
        .unwrap();
    assert_eq!(pb.phone_masked, "139****0017");
    assert!(pb.gates.is_empty());
    let runs_b = pb
        .active_runs
        .iter()
        .map(|run| (run.id.as_str(), run.state.as_str()))
        .collect::<Vec<_>>();
    assert_eq!(runs_b, vec![("run-b", "waiting")]);
    let serialized = value.to_string();
    assert!(!serialized.contains("13800000016"));
    assert!(!serialized.contains("13900000017"));
    assert_eq!(env.replay.call_count(), 0);

    let mut ctx = env.context(1_100);
    let value = invoke(
        &mut ctx,
        CommandRequest::new("account.status", json!({}), InvocationSource::Http).with_profile(a.id),
    )
    .await
    .unwrap();
    let scoped: AccountStatus = serde_json::from_value(value).unwrap();
    assert_eq!(scoped.selected_profile, Some(a.id));
    assert_eq!(scoped.profiles.len(), 1);
    assert_eq!(scoped.profiles[0].profile_id, a.id);

    let mut ctx = env.context(1_100);
    let err = invoke(
        &mut ctx,
        CommandRequest::new("account.status", json!({}), InvocationSource::Http),
    )
    .await
    .unwrap_err();
    assert_eq!(err.code(), ErrorCode::ProfileRequired);

    let mut ctx = env.context(1_100);
    let err = invoke(
        &mut ctx,
        CommandRequest::new("account.status", json!({}), InvocationSource::Local)
            .with_profile(9_999),
    )
    .await
    .unwrap_err();
    assert_eq!(err.code(), ErrorCode::NotFound);
    assert_eq!(env.replay.call_count(), 0);
}

#[tokio::test]
async fn status_probe_uses_platform_and_rotates_cookie() {
    let env = Env::new("status-probe");
    let profile = env.create_profile("13800000018", 900);
    env.replay.push(profile_reply(&["p=1; Path=/"]));
    let mut ctx = env.context(1_100);
    let value = invoke(
        &mut ctx,
        CommandRequest::new(
            "account.status",
            json!({"probe": true}),
            InvocationSource::Http,
        )
        .with_profile(profile.id),
    )
    .await
    .unwrap();
    let status: AccountStatus = serde_json::from_value(value).unwrap();
    assert_eq!(status.profiles.len(), 1);
    let probe = status.profiles[0].probe.as_ref().unwrap();
    assert!(probe.logged_in);
    assert_eq!(probe.name.as_deref(), Some("张三"));
    assert!(probe.cookie_updated);
    assert!(status.profiles[0].session_present);
    assert_eq!(env.replay.call_count(), 1);
    let stored = env.open_store().profile(profile.id).unwrap().unwrap();
    let jar = decode_cookies(&env.secrets, "13800000018", &stored.cookie_blob_enc).unwrap();
    assert_eq!(jar.get("p"), Some("1"));
}

#[tokio::test]
async fn doctor_checks_local_components_and_only_probes_on_request() {
    let env = Env::new("doctor");
    let mut ctx = env.context(1_100);
    let value = invoke(
        &mut ctx,
        CommandRequest::new("account.doctor", json!({}), InvocationSource::Local),
    )
    .await
    .unwrap();
    let diagnostic: Diagnostic = serde_json::from_value(value).unwrap();
    assert_eq!(diagnostic.schema_version, DiagnosticVersion);
    assert!(diagnostic.ok);
    let names = diagnostic
        .checks
        .iter()
        .map(|check| check.name.as_str())
        .collect::<Vec<_>>();
    assert_eq!(names, vec!["db", "temp", "key"]);
    assert!(diagnostic.checks.iter().all(|check| check.ok));
    assert!(diagnostic.checks.iter().all(|check| check.code.is_none()));
    assert_eq!(env.replay.call_count(), 0);

    let mut ctx = env.context(1_100);
    let value = invoke(
        &mut ctx,
        CommandRequest::new(
            "account.doctor",
            json!({"probe": true}),
            InvocationSource::Local,
        ),
    )
    .await
    .unwrap();
    let diagnostic: Diagnostic = serde_json::from_value(value).unwrap();
    assert!(!diagnostic.ok);
    let probe = diagnostic
        .checks
        .iter()
        .find(|check| check.name == "probe")
        .unwrap();
    assert!(!probe.ok);
    assert_eq!(probe.code, Some(ContractErrorCode::NotFound));
    assert!(probe.next.is_some());
    assert_eq!(env.replay.call_count(), 0);

    let profile = env.create_profile("13800000019", 900);
    env.replay.push(profile_reply(&["d=1; Path=/"]));
    let mut ctx = env.context(1_100);
    let value = invoke(
        &mut ctx,
        CommandRequest::new(
            "account.doctor",
            json!({"probe": true}),
            InvocationSource::Local,
        )
        .with_profile(profile.id),
    )
    .await
    .unwrap();
    let diagnostic: Diagnostic = serde_json::from_value(value).unwrap();
    assert!(diagnostic.ok);
    let probe = diagnostic
        .checks
        .iter()
        .find(|check| check.name == "probe")
        .unwrap();
    assert!(probe.ok);
    assert!(probe.message.contains("张三"));
    assert_eq!(env.replay.call_count(), 1);

    let mut ctx = env.context(1_100);
    let value = invoke(
        &mut ctx,
        CommandRequest::new(
            "account.doctor",
            json!({"probe": true}),
            InvocationSource::Http,
        ),
    )
    .await
    .unwrap();
    let diagnostic: Diagnostic = serde_json::from_value(value).unwrap();
    assert!(!diagnostic.ok);
    let probe = diagnostic
        .checks
        .iter()
        .find(|check| check.name == "probe")
        .unwrap();
    assert_eq!(probe.code, Some(ContractErrorCode::ProfileRequired));
    assert_eq!(env.replay.call_count(), 1);
}

#[tokio::test]
async fn dispatcher_sets_profile_and_source_and_restores_context() {
    let env = Env::new("context-wiring");
    let a = env.create_profile("13800000020", 900);
    let mut ctx = env.context(1_100);
    assert_eq!(ctx.profile_id(), None);
    assert_eq!(ctx.source(), InvocationSource::Local);
    let _ = invoke(
        &mut ctx,
        CommandRequest::new("account.status", json!({}), InvocationSource::Http).with_profile(a.id),
    )
    .await
    .unwrap();
    assert_eq!(ctx.profile_id(), None);
    assert_eq!(ctx.source(), InvocationSource::Local);

    let err = invoke(
        &mut ctx,
        CommandRequest::new("account.status", json!({}), InvocationSource::Http),
    )
    .await
    .unwrap_err();
    assert_eq!(err.code(), ErrorCode::ProfileRequired);
    assert_eq!(ctx.profile_id(), None);
    assert_eq!(ctx.source(), InvocationSource::Local);

    let list: ChallengeList = serde_json::from_value(
        invoke(
            &mut ctx,
            CommandRequest::new("captcha.pending", json!({}), InvocationSource::Local),
        )
        .await
        .unwrap(),
    )
    .unwrap();
    assert!(list.challenges.is_empty());
    assert!(env.open_store().profile(a.id).unwrap().is_some());
}

#[test]
fn cookie_encode_roundtrip_uses_phone_aad() {
    let env = Env::new("cookie-unit");
    let jar = xxt::proto::session::CookieJar::from_map(
        [("k".to_string(), "v".to_string())].into_iter().collect(),
    );
    let blob = encode_cookies(&env.secrets, "13800000021", &jar).unwrap();
    let decoded = decode_cookies(&env.secrets, "13800000021", &blob).unwrap();
    assert_eq!(decoded.get("k"), Some("v"));
    assert!(decode_cookies(&env.secrets, "13800000022", &blob).is_err());
    assert!(decode_cookies(&env.secrets, "13800000021", &[])
        .unwrap()
        .is_empty());
}
