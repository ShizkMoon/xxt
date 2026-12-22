//! checkin pack 集成测试：列表解析、允许签到、手机专属 fail-closed、位置隔离与写不重放。

macro_rules! tb { ($($t:tt)*) => { $($t)* }; }

tb! {
use std::collections::BTreeMap;
use std::io::{Read as _, Write as _};
use std::net::TcpListener;
use std::path::PathBuf;
use std::process;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;

use serde_json::{json, Value};
use xxt::chaoxing::{encode_cookies, AuthorizedTransport, Platform, ReplayReply, ReplayTransport};
use xxt::kernel::cas::Cas;
use xxt::kernel::command::BoxFuture;
use xxt::kernel::config::{Config, HttpSolverConfig, SolverConfig};
use xxt::kernel::dispatcher::{CommandRequest, Context, Dispatcher, InvocationSource};
use xxt::kernel::error::{ErrorCode, KernelError};
use xxt::kernel::gate::{AuthorizedRequest, Budget, Gate};
use xxt::kernel::registry::Registry;
use xxt::kernel::secrets::Secrets;
use xxt::kernel::services::RuntimeServices;
use xxt::kernel::solver::SolverChain;
use xxt::kernel::store::{CaptchaPurpose, CaptchaState, NewProfile, Profile, Store};
use xxt::kernel::temp::TempRoot;
use xxt::kernel::FixedClock;
use xxt::packs;
use xxt::proto::endpoints;
use xxt::proto::session::CookieJar;
use xxt::proto::transport::{BinaryRequest, BinaryResponse, Method, Request as ProtoRequest, Response};
use xxt::proto::ProtoError;

const ACTIVELIST: &str = include_str!("fixtures/checkin/activelist.json");
const ACTIVELIST_MISSING_ID: &str = include_str!("fixtures/checkin/activelist_missing_id.json");
const ACTIVELIST_ID_FALLBACK: &str = include_str!("fixtures/checkin/activelist_missing_active_id_fallback.json");
const SIGN_INFO_CLICK: &str = include_str!("fixtures/checkin/sign_info_click.json");
const SIGN_INFO_PHOTO: &str = include_str!("fixtures/checkin/sign_info_photo.json");
const SIGN_INFO_MISSING: &str = include_str!("fixtures/checkin/sign_info_missing_ifphoto.json");
const PRESIGN_CLICK: &str = include_str!("fixtures/checkin/presign_click.html");
const PRESIGN_LOCATION: &str = include_str!("fixtures/checkin/presign_location.html");
const PRESIGN_ALREADY: &str = include_str!("fixtures/checkin/presign_already.html");
const PRESIGN_OLD: &str = include_str!("fixtures/checkin/presign_old.html");
const COURSE: &str = "23456789";
const CLASS: &str = "1122334";
const CLICK_ID: &str = "900100001";
const LOCATION_ID: &str = "900100002";
const QR_ID: &str = "900100003";
const GESTURE_ID: &str = "900100004";
const PASSWORD_ID: &str = "900100005";
const UNKNOWN_ID: &str = "900100006";
const ENDED_ID: &str = "900100007";
const NON_SIGN_ID: &str = "900100008";
const UID: &str = "uid-checkin-fixture";
const FID: &str = "fid-checkin-fixture";
const NAME: &str = "测试用户";
const CAPTCHA_BODY: &str = "<html><body>错误码 9010：请完成验证码校验</body></html>";

static NEXT_CASE: AtomicU32 = AtomicU32::new(0);
static NEXT_PROFILE: AtomicI64 = AtomicI64::new(0);

fn zero_budgets() -> [Budget; 6] { [Budget { min_interval_ms: 0, burst: 1, jitter_ms: 0 }; 6] }
struct TestDir { dir: PathBuf }
impl TestDir {
    fn new(tag: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("xxt-checkin-pack-test-{}-{tag}-{}", process::id(), NEXT_CASE.fetch_add(1, Ordering::SeqCst)));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        Self { dir }
    }
}
impl Drop for TestDir { fn drop(&mut self) { let _ = std::fs::remove_dir_all(&self.dir); } }

struct TimeControlTransport { inner: Arc<ReplayTransport>, resumed: Arc<AtomicBool> }
impl AuthorizedTransport for TimeControlTransport {
    fn send<'a>(&'a self, request: AuthorizedRequest<ProtoRequest>) -> BoxFuture<'a, Result<Response, ProtoError>> { self.inner.send(request) }
    fn fetch_binary<'a>(&'a self, request: AuthorizedRequest<BinaryRequest>) -> BoxFuture<'a, Result<BinaryResponse, ProtoError>> {
        Box::pin(async move {
            if !self.resumed.swap(true, Ordering::SeqCst) { tokio::time::resume(); }
            self.inner.fetch_binary(request).await
        })
    }
}

struct Env { _dir: TestDir, db_path: PathBuf, secrets: Arc<Secrets>, replay: Arc<ReplayTransport>, services: Arc<RuntimeServices>, config: Config }
impl Env {
    fn new(tag: &str) -> Self { Self::with_config(tag, Config::default()) }
    fn with_config(tag: &str, config: Config) -> Self {
        let dir = TestDir::new(tag);
        let db_path = dir.dir.join("xxt.db");
        let _ = Store::open(&db_path).unwrap();
        let gate = Arc::new(Gate::new(Store::open(&db_path).unwrap()).with_budgets(zero_budgets()));
        let secrets = Arc::new(Secrets::load_or_create(dir.dir.join("master.key")).unwrap());
        let replay = Arc::new(ReplayTransport::new(Vec::new()));
        let solvers = Arc::new(SolverChain::from_global_config(&config).unwrap());
        let auto_solver = config.solver.chain.first().is_some_and(|name| name != "agent");
        let transport: Arc<dyn AuthorizedTransport> = if auto_solver { Arc::new(TimeControlTransport { inner: replay.clone(), resumed: Arc::new(AtomicBool::new(false)) }) } else { replay.clone() };
        let platform = Arc::new(Platform::new(gate.clone(), secrets.clone(), transport));
        let services = Arc::new(RuntimeServices::new(gate.clone(), secrets.clone(), solvers, platform));
        Self { _dir: dir, db_path, secrets, replay, services, config }
    }
    fn open_store(&self) -> Store { Store::open(&self.db_path).unwrap() }
    fn context(&self, now: i64) -> Context { Context::new(self.open_store(), TempRoot::new(), Arc::new(FixedClock::new(now)), self.config.clone()).with_services(self.services.clone()) }
    fn push(&self, reply: ReplayReply) { self.replay.push(reply); }
    fn push_ok(&self, body: &str) { self.push(resp(200, body)); }
    fn push_status(&self, status: u16, body: &str) { self.push(resp(status, body)); }
    fn create_profile(&self, phone: &str, logged_in: bool, now: i64) -> Profile {
        let mut store = self.open_store();
        let cookie_blob_enc = if logged_in {
            let map = BTreeMap::from([("_uid".to_string(), "uid-checkin-cookie".to_string()), ("uf".to_string(), "token-checkin-secret".to_string())]);
            encode_cookies(&self.secrets, phone, &CookieJar::from_map(map)).unwrap()
        } else { Vec::new() };
        let created = store.create_profile(NewProfile { phone: phone.to_string(), name: NAME.to_string(), uid: UID.to_string(), fid: FID.to_string(), cookie_blob_enc }, now).unwrap();
        let unique = 8_000_000 + i64::from(process::id() % 1000) * 1000 + NEXT_PROFILE.fetch_add(1, Ordering::SeqCst);
        let conn = rusqlite::Connection::open(&self.db_path).unwrap();
        conn.execute("UPDATE profiles SET id = ?1 WHERE id = ?2", rusqlite::params![unique, created.id]).unwrap();
        drop(conn);
        store.profile(unique).unwrap().unwrap()
    }
    fn count(&self, sql: &str) -> i64 {
        rusqlite::Connection::open(&self.db_path).unwrap().query_row(sql, [], |row| row.get(0)).unwrap()
    }
}

fn resp(status: u16, body: &str) -> ReplayReply { ReplayReply::Response(Response { status, location: None, body: body.to_string(), set_cookies: Vec::new() }) }
async fn invoke(env: &Env, profile_id: Option<i64>, command: &str, args: Value) -> Result<Value, KernelError> {
    let mut ctx = env.context(1_760_000_000);
    let mut request = CommandRequest::new(command, args, InvocationSource::Local);
    if let Some(id) = profile_id { request = request.with_profile(id); }
    Dispatcher::new(Registry::builtin_with(packs::commands()).unwrap()).invoke(&mut ctx, request).await
}
fn list_args() -> Value { json!({ "course_id": COURSE, "class_id": CLASS }) }
fn answer_args(active_id: &str) -> Value { json!({ "course_id": COURSE, "class_id": CLASS, "active_id": active_id }) }
fn form_value<'a>(pairs: &'a [(String, String)], key: &str) -> Option<&'a str> { pairs.iter().find(|(name, _)| name == key).map(|(_, value)| value.as_str()) }
fn query_value<'a>(pairs: &'a [(String, String)], key: &str) -> Option<&'a str> { form_value(pairs, key) }
fn assert_safe_error(err: &KernelError) {
    let text = format!("{} {} {:?}", err.code().as_str(), err.message(), err.details());
    for secret in [UID, FID, "token-checkin-secret", "uid-checkin-cookie", "31.1234567", "121.7654321", "合成地址", "weird-platform-secret"] {
        assert!(!text.contains(secret), "错误泄露敏感值 {secret}：{text}");
    }
}
fn assert_no_submit(env: &Env, expected_calls: usize, tag: &str) {
    assert_eq!(env.replay.call_count(), expected_calls, "case={tag}");
    assert!(env.replay.calls().iter().all(|call| call.url != endpoints::CHECKIN_SUBMIT.url), "case={tag}：不得提交");
}
fn assert_submit_once_no_events(env: &Env, tag: &str) {
    assert_eq!(env.replay.calls().iter().filter(|call| call.url == endpoints::CHECKIN_SUBMIT.url).count(), 1, "case={tag}：提交只允许发出一次");
    assert_eq!(env.count("SELECT COUNT(*) FROM events"), 0, "case={tag}");
    assert_eq!(env.count("SELECT COUNT(*) FROM outbox"), 0, "case={tag}");
}

#[tokio::test]
async fn list_returns_only_active_signin_activities_and_never_caches() {
    let env = Env::new("list-ok");
    let profile = env.create_profile("13800009001", true, 1_000);
    env.push_ok(ACTIVELIST);
    env.push_ok(ACTIVELIST);
    let first = invoke(&env, Some(profile.id), "checkin.list", list_args()).await.unwrap();
    assert_eq!((first["schema_version"].as_str(), first["course_id"].as_str(), first["class_id"].as_str()), (Some("xxt.checkin-list/v1"), Some(COURSE), Some(CLASS)));
    let items = first["items"].as_array().unwrap();
    assert_eq!(items.len(), 6);
    assert_eq!(items.iter().map(|i| i["active_id"].as_str().unwrap()).collect::<Vec<_>>(), vec![CLICK_ID, LOCATION_ID, QR_ID, GESTURE_ID, PASSWORD_ID, UNKNOWN_ID]);
    assert_eq!(items.iter().map(|i| i["kind"].as_str().unwrap()).collect::<Vec<_>>(), vec!["click", "location", "qr_code", "gesture", "password", "unknown"]);
    assert_eq!((items[0]["name"].as_str(), items[0]["start_time"].as_i64(), items[0]["end_time"].as_i64()), (Some("合成点击签到"), Some(1_700_000_000_000), Some(1_700_003_600_000)));
    assert_eq!(items[1]["name"], "合成定位签到");
    for secret in [UID, FID, "token-checkin-secret"] { assert!(!first.to_string().contains(secret)); }
    assert_eq!(invoke(&env, Some(profile.id), "checkin.list", list_args()).await.unwrap(), first);
    let calls = env.replay.calls();
    assert_eq!(calls.len(), 2, "每次 list 都实时拉取，不缓存");
    for call in &calls {
        assert_eq!((call.method, call.url.as_str()), (Method::Get, endpoints::CHECKIN_ACTIVELIST.url));
        for (key, value) in [("fid", FID), ("courseId", COURSE), ("classId", CLASS), ("showNotStartedActive", "0"), ("_", "1760000000000")] {
            assert_eq!(query_value(&call.query, key), Some(value));
        }
    }
}

#[tokio::test]
async fn list_rejects_bad_root_data_and_ambiguous_ids() {
    let env = Env::new("list-drift");
    let profile = env.create_profile("13800009002", true, 1_000);
    for body in [
        r#"{"result":0,"data":{"activeList":[]}}"#, r#"{"result":"0","data":{"activeList":[]}}"#, r#"{"result":1}"#, r#"{"result":1,"data":{}}"#,
        r#"{"result":1,"data":{"activeList":{}}}"#, r#"{"result":1,"data":{"activeList":[{"activeId":"1","activeType":2,"otherId":"0"}]}}"#,
        ACTIVELIST_MISSING_ID, r#"{"result":1,"data":{"activeList":[{"activeId":true,"id":1,"activeType":2,"status":1,"otherId":"0"}]}}"#,
        r#"{"result":1,"data":{"activeList":[{"activeId":"1","activeType":[],"status":1,"otherId":"0"}]}}"#, r#"{"result":1,"data":{"activeList":[{"activeId":"1","activeType":2,"status":{},"otherId":"0"}]}}"#,
    ] {
        env.push_ok(body);
        let err = invoke(&env, Some(profile.id), "checkin.list", list_args()).await.unwrap_err();
        assert_eq!(err.code(), ErrorCode::ParseDrift, "body={body}");
        assert_safe_error(&err);
    }
    env.push_ok(ACTIVELIST_ID_FALLBACK);
    let fallback = invoke(&env, Some(profile.id), "checkin.list", list_args()).await.unwrap();
    assert_eq!(fallback["items"][0]["active_id"], "900100012");
}

#[tokio::test]
async fn answer_click_success_uses_single_submit_without_object_id() {
    let env = Env::new("click-ok");
    let profile = env.create_profile("13800009003", true, 1_000);
    for reply in [ACTIVELIST, PRESIGN_CLICK, SIGN_INFO_CLICK, "success"] { env.push_ok(reply); }
    let out = invoke(&env, Some(profile.id), "checkin.answer", answer_args(CLICK_ID)).await.unwrap();
    assert_eq!(out["schema_version"], "xxt.checkin-answer/v1");
    assert_eq!((out["active_id"].as_str(), out["kind"].as_str(), out["status"].as_str()), (Some(CLICK_ID), Some("click"), Some("signed")));
    let text = out.to_string();
    for secret in [UID, FID, "token-checkin-secret", NAME] { assert!(!text.contains(secret), "输出泄露 {secret}：{text}"); }
    let calls = env.replay.calls();
    assert_eq!(calls.len(), 4);
    assert_eq!(calls[0].url, endpoints::CHECKIN_ACTIVELIST.url);
    assert_eq!((calls[1].url.as_str(), calls[1].method), (endpoints::CHECKIN_PRE_SIGN.url, Method::Get));
    for (key, value) in [("uid", UID), ("activePrimaryId", CLICK_ID), ("activeId", CLICK_ID), ("courseId", COURSE), ("classId", CLASS), ("appType", "15")] { assert_eq!(query_value(&calls[1].query, key), Some(value)); }
    assert_eq!(calls[2].url, endpoints::CHECKIN_SIGN_INFO.url);
    assert_eq!(query_value(&calls[2].query, "activeId"), Some(CLICK_ID));
    let submit = &calls[3];
    assert_eq!((submit.method, submit.url.as_str()), (Method::Post, endpoints::CHECKIN_SUBMIT.url));
    assert!(submit.query.is_empty());
    let form = &submit.form;
    assert_eq!(form.iter().map(|(key, _)| key.as_str()).collect::<Vec<_>>(), vec!["activeId", "courseId", "uid", "clientip", "useragent", "latitude", "longitude", "appType", "fid", "name", "validate", "deviceCode"]);
    for (key, value) in [("activeId", CLICK_ID), ("courseId", COURSE), ("uid", UID), ("fid", FID), ("name", NAME), ("latitude", "-1"), ("longitude", "-1"), ("appType", "15"), ("clientip", ""), ("useragent", ""), ("validate", "")] { assert_eq!(form_value(form, key), Some(value)); }
    assert!(form_value(form, "deviceCode").is_some_and(|code| code.len() >= 64));
    assert!(form_value(form, "objectId").is_none());
}

#[tokio::test]
async fn answer_photo_requirement_or_missing_info_is_phone_only_without_submit() {
    for (tag, status, info_body) in [("photo-flag", 200, SIGN_INFO_PHOTO), ("missing-flag", 200, SIGN_INFO_MISSING), ("invalid-json", 200, "not-json"), ("not-found", 404, "")] {
        let env = Env::new(tag);
        let profile = env.create_profile("13800009004", true, 1_000);
        env.push_ok(ACTIVELIST); env.push_ok(PRESIGN_CLICK); env.push_status(status, info_body); env.push_ok("success");
        let err = invoke(&env, Some(profile.id), "checkin.answer", answer_args(CLICK_ID)).await.unwrap_err();
        assert_eq!(err.code(), ErrorCode::PhoneOnly, "case={tag}");
        assert_safe_error(&err);
        assert_no_submit(&env, 3, tag);
    }
}

#[tokio::test]
async fn answer_sign_info_uncertain_failures_are_phone_only_without_submit() {
    for (tag, reply) in [
        ("sign-info-timeout", ReplayReply::Error(ProtoError::Transport("timeout".to_string()))), ("sign-info-connection", ReplayReply::Error(ProtoError::Transport("connection refused".to_string()))),
        ("sign-info-malformed", resp(200, "<html>not-json")), ("sign-info-empty-object", resp(200, "{}")),
        ("sign-info-risk", ReplayReply::Error(ProtoError::Risk { endpoint: endpoints::CHECKIN_SIGN_INFO.id.to_string(), until: Some(1_760_000_999_000) })),
        ("sign-info-captcha", ReplayReply::Error(ProtoError::Captcha { endpoint: endpoints::CHECKIN_SIGN_INFO.id.to_string() })),
    ] {
        let env = Env::new(tag);
        let profile = env.create_profile("13800009019", true, 1_000);
        env.push_ok(ACTIVELIST); env.push_ok(PRESIGN_CLICK); env.push(reply); env.push_ok("success");
        let err = invoke(&env, Some(profile.id), "checkin.answer", answer_args(CLICK_ID)).await.unwrap_err();
        assert_eq!(err.code(), ErrorCode::PhoneOnly, "case={tag}");
        assert_safe_error(&err);
        assert_no_submit(&env, 3, tag);
        assert_eq!(env.count("SELECT COUNT(*) FROM events"), 0, "case={tag}");
        assert_eq!(env.count("SELECT COUNT(*) FROM outbox"), 0, "case={tag}");
    }
}

#[tokio::test]
async fn answer_sign_info_auth_failures_remain_auth_without_submit() {
    for (tag, reply) in [
        ("sign-info-401", resp(401, "")), ("sign-info-403", resp(403, "")),
        ("sign-info-login-redirect", ReplayReply::Response(Response { status: 302, location: Some("https://passport2.chaoxing.com/login".to_string()), body: String::new(), set_cookies: Vec::new() })),
        ("sign-info-login-page", resp(200, "<html>用户登录</html>")),
    ] {
        let env = Env::new(tag);
        let profile = env.create_profile("13800009020", true, 1_000);
        env.push_ok(ACTIVELIST); env.push_ok(PRESIGN_CLICK); env.push(reply); env.push_ok("success");
        let err = invoke(&env, Some(profile.id), "checkin.answer", answer_args(CLICK_ID)).await.unwrap_err();
        assert_eq!(err.code(), ErrorCode::Auth, "case={tag}");
        assert_safe_error(&err);
        assert_no_submit(&env, 3, tag);
    }
}

#[tokio::test]
async fn answer_location_success_uses_saved_profile_location() {
    let env = Env::new("location-ok");
    let profile = env.create_profile("13800009005", true, 1_000);
    let saved = invoke(&env, Some(profile.id), "checkin.location", json!({ "latitude": 31.1234567, "longitude": 121.7654321, "address": "合成地址甲" })).await.unwrap();
    assert_eq!((saved["schema_version"].as_str(), saved["latitude"].as_f64(), saved["longitude"].as_f64(), saved["address"].as_str(), saved["updated_at"].as_i64()), (Some("xxt.checkin-location/v1"), Some(31.1234567), Some(121.7654321), Some("合成地址甲"), Some(1_760_000_000)));
    assert_eq!(env.replay.call_count(), 0);
    env.push_ok(ACTIVELIST); env.push_ok(PRESIGN_LOCATION); env.push_ok("签到成功");
    let out = invoke(&env, Some(profile.id), "checkin.answer", answer_args(LOCATION_ID)).await.unwrap();
    assert_eq!((out["kind"].as_str(), out["status"].as_str()), (Some("location"), Some("signed")));
    assert!(!out.to_string().contains("合成地址甲"));
    let calls = env.replay.calls();
    assert_eq!((calls.len(), calls[1].url.as_str()), (3, endpoints::CHECKIN_PRE_SIGN.url));
    let submit = &calls[2];
    assert_eq!((submit.method, submit.url.as_str()), (Method::Post, endpoints::CHECKIN_SUBMIT.url));
    let form = &submit.form;
    assert_eq!(form.iter().map(|(key, _)| key.as_str()).collect::<Vec<_>>(), vec!["name", "address", "activeId", "courseId", "uid", "clientip", "latitude", "longitude", "fid", "appType", "ifTiJiao", "validate", "deviceCode", "vpProbability", "vpStrategy", "locationResult"]);
    for (key, value) in [("name", NAME), ("address", "合成地址甲"), ("latitude", "31.123457"), ("longitude", "121.765432"), ("appType", "15"), ("ifTiJiao", "1"), ("vpProbability", "-1"), ("vpStrategy", "")] { assert_eq!(form_value(form, key), Some(value)); }
    let location_result: Value = serde_json::from_str(form_value(form, "locationResult").unwrap()).unwrap();
    assert_eq!((location_result["result"].as_i64(), location_result["latitude"].as_f64(), location_result["longitude"].as_f64(), location_result["address"].as_str()), (Some(1), Some(31.123457), Some(121.765432), Some("合成地址甲")));
    assert_eq!((location_result["mockData"]["strategy"].as_i64(), location_result["mockData"]["probability"].as_i64()), (Some(0), Some(-1)));
}

#[tokio::test]
async fn answer_location_without_saved_location_is_location_required() {
    let env = Env::new("location-required");
    let profile = env.create_profile("13800009006", true, 1_000);
    let err = invoke(&env, Some(profile.id), "checkin.location", json!({})).await.unwrap_err();
    assert_eq!(err.code(), ErrorCode::LocationRequired);
    assert_safe_error(&err);
    assert_eq!(env.replay.call_count(), 0);
    env.push_ok(ACTIVELIST);
    let err = invoke(&env, Some(profile.id), "checkin.answer", answer_args(LOCATION_ID)).await.unwrap_err();
    assert_eq!(err.code(), ErrorCode::LocationRequired);
    assert_safe_error(&err);
    assert_no_submit(&env, 1, "location-required");
}

#[tokio::test]
async fn answer_qr_gesture_password_and_unknown_are_phone_only_without_pre_sign() {
    for (active_id, kind) in [(QR_ID, "qr_code"), (GESTURE_ID, "gesture"), (PASSWORD_ID, "password"), (UNKNOWN_ID, "unknown")] {
        let env = Env::new("phone-only");
        let profile = env.create_profile("13800009007", true, 1_000);
        env.push_ok(ACTIVELIST);
        let err = invoke(&env, Some(profile.id), "checkin.answer", answer_args(active_id)).await.unwrap_err();
        assert_eq!(err.code(), ErrorCode::PhoneOnly);
        assert_eq!(err.details().unwrap()["kind"], kind);
        assert_eq!(env.replay.call_count(), 1, "{kind} 不得进入预检或提交");
        assert_safe_error(&err);
    }
}

#[tokio::test]
async fn answer_missing_ended_or_non_sign_activity_is_not_found() {
    let env = Env::new("not-found");
    let profile = env.create_profile("13800009009", true, 1_000);
    for active_id in ["999999999", ENDED_ID, NON_SIGN_ID] {
        env.push_ok(ACTIVELIST);
        let err = invoke(&env, Some(profile.id), "checkin.answer", answer_args(active_id)).await.unwrap_err();
        assert_eq!(err.code(), ErrorCode::NotFound, "{active_id}");
        assert_safe_error(&err);
    }
    assert_eq!(env.replay.call_count(), 3);
}

#[tokio::test]
async fn answer_pre_sign_states_are_strictly_classified() {
    let env = Env::new("presign-stages");
    let profile = env.create_profile("13800009010", true, 1_000);
    env.push_ok(ACTIVELIST); env.push_ok(PRESIGN_ALREADY);
    let already = invoke(&env, Some(profile.id), "checkin.answer", answer_args(CLICK_ID)).await.unwrap();
    assert_eq!((already["status"].as_str(), already["kind"].as_str()), (Some("already_signed"), Some("click")));
    assert_eq!(env.replay.call_count(), 2);
    let cases: [(&str, ReplayReply, ErrorCode, &str); 4] = [
        ("expired", resp(200, "<div>下次早点哦</div>"), ErrorCode::Conflict, "checkin_expired"),
        ("no-permission-redirect", ReplayReply::Response(Response { status: 302, location: Some("https://mobilelearn.chaoxing.com/".to_string()), body: String::new(), set_cookies: Vec::new() }), ErrorCode::Forbidden, "checkin_no_permission"),
        ("no-permission-body", resp(200, "校验失败，未查询到活动数据"), ErrorCode::Forbidden, "checkin_no_permission"),
        ("validation", resp(200, "校验失败"), ErrorCode::ValidationFailed, "checkin_precheck_failed"),
    ];
    for (tag, reply, code, reason) in cases {
        let env = Env::new(tag);
        let profile = env.create_profile("13800009011", true, 1_000);
        env.push_ok(ACTIVELIST); env.push(reply);
        let err = invoke(&env, Some(profile.id), "checkin.answer", answer_args(CLICK_ID)).await.unwrap_err();
        assert_eq!(err.code(), code, "{tag}");
        assert_eq!(err.details().unwrap()["reason"], reason, "{tag}");
        assert_safe_error(&err);
        assert_no_submit(&env, 2, tag);
    }
    let env = Env::new("presign-unknown");
    let profile = env.create_profile("13800009012", true, 1_000);
    env.push_ok(ACTIVELIST); env.push_ok("<div>weird-platform-secret</div>");
    let err = invoke(&env, Some(profile.id), "checkin.answer", answer_args(CLICK_ID)).await.unwrap_err();
    assert_eq!(err.code(), ErrorCode::ParseDrift);
    assert_safe_error(&err);
    assert_no_submit(&env, 2, "presign-unknown");
}

#[tokio::test]
async fn answer_old_pre_sign_fallback_and_unknown_submit_text() {
    let env = Env::new("old-presign");
    let profile = env.create_profile("13800009013", true, 1_000);
    env.push_ok(ACTIVELIST); env.push_status(404, ""); env.push_ok(PRESIGN_OLD); env.push_ok(SIGN_INFO_CLICK); env.push_ok("success");
    let out = invoke(&env, Some(profile.id), "checkin.answer", answer_args(CLICK_ID)).await.unwrap();
    assert_eq!(out["status"], "signed");
    let calls = env.replay.calls();
    assert_eq!(calls.len(), 5);
    assert_eq!((calls[1].url.as_str(), calls[2].url.as_str()), (endpoints::CHECKIN_PRE_SIGN.url, endpoints::CHECKIN_PRE_SIGN_OLD.url));
    for (key, value) in [("activeId", CLICK_ID), ("uid", UID), ("general", "0")] { assert_eq!(query_value(&calls[2].query, key), Some(value)); }
    for (tag, submit_body) in [("unknown-submit", "weird-platform-secret"), ("malformed-submit-json", r#"{"unexpected":true}"#), ("malformed-submit-html", "<html><body>changed</body></html>")] {
        let env = Env::new(tag);
        let profile = env.create_profile("13800009014", true, 1_000);
        env.push_ok(ACTIVELIST); env.push_ok(PRESIGN_CLICK); env.push_ok(SIGN_INFO_CLICK); env.push_ok(submit_body); env.push_ok("success");
        let err = invoke(&env, Some(profile.id), "checkin.answer", answer_args(CLICK_ID)).await.unwrap_err();
        assert_eq!(err.code(), ErrorCode::WriteUnknown, "case={tag}");
        assert_eq!(err.details().unwrap()["reason"], "write_unknown");
        assert_safe_error(&err);
        assert_eq!(env.replay.call_count(), 4, "case={tag}：未知提交文本不得重放或继续消费");
        assert_submit_once_no_events(&env, tag);
    }
}

#[tokio::test]
async fn answer_write_timeout_and_5xx_are_write_unknown_without_retry() {
    let env = Env::new("write-timeout");
    let profile = env.create_profile("13800009015", true, 1_000);
    env.push_ok(ACTIVELIST); env.push_ok(PRESIGN_CLICK); env.push_ok(SIGN_INFO_CLICK); env.push(ReplayReply::Error(ProtoError::Transport("weird-platform-secret".to_string()))); env.push_ok("success");
    let err = invoke(&env, Some(profile.id), "checkin.answer", answer_args(CLICK_ID)).await.unwrap_err();
    assert_eq!(err.code(), ErrorCode::WriteUnknown);
    assert_safe_error(&err);
    assert_eq!(env.replay.call_count(), 4, "超时不得重试提交");
    let env = Env::new("write-5xx");
    let profile = env.create_profile("13800009016", true, 1_000);
    env.push_ok(ACTIVELIST); env.push_ok(PRESIGN_CLICK); env.push_ok(SIGN_INFO_CLICK); env.push_status(503, "weird-platform-secret"); env.push_ok("success");
    let err = invoke(&env, Some(profile.id), "checkin.answer", answer_args(CLICK_ID)).await.unwrap_err();
    assert_eq!(err.code(), ErrorCode::WriteUnknown);
    assert_safe_error(&err);
    assert_eq!(env.replay.call_count(), 4, "5xx 不得重试提交");
    let env = Env::new("write-location-5xx");
    let profile = env.create_profile("13800009017", true, 1_000);
    invoke(&env, Some(profile.id), "checkin.location", json!({ "latitude": 1.5, "longitude": 2.5, "address": "合成地址乙" })).await.unwrap();
    env.push_ok(ACTIVELIST); env.push_ok(PRESIGN_LOCATION); env.push_status(500, ""); env.push_ok("success");
    let err = invoke(&env, Some(profile.id), "checkin.answer", answer_args(LOCATION_ID)).await.unwrap_err();
    assert_eq!(err.code(), ErrorCode::WriteUnknown);
    assert_eq!(env.replay.call_count(), 3, "定位提交 5xx 不得重试");
}

#[tokio::test]
async fn answer_platform_text_outcomes_are_stable() {
    for (text, expected_status, expected_error) in [
        ("errorLocation-x", "signed", Some(ErrorCode::ValidationFailed)), ("success2", "signed", Some(ErrorCode::Conflict)),
        ("您已签到过了", "already_signed", None), ("validate_abc", "signed", Some(ErrorCode::PhoneOnly)),
        ("checkFace_x", "signed", Some(ErrorCode::PhoneOnly)), ("签到环境异常，请重新进入签到页", "signed", Some(ErrorCode::Conflict)),
    ] {
        let env = Env::new("submit-text");
        let profile = env.create_profile("13800009018", true, 1_000);
        env.push_ok(ACTIVELIST); env.push_ok(PRESIGN_LOCATION);
        invoke(&env, Some(profile.id), "checkin.location", json!({ "latitude": 1.0, "longitude": 2.0, "address": "合成地址丙" })).await.unwrap();
        env.push_ok(text);
        let result = invoke(&env, Some(profile.id), "checkin.answer", answer_args(LOCATION_ID)).await;
        match expected_error {
            Some(code) => { let err = result.unwrap_err(); assert_eq!(err.code(), code, "text={text}"); assert_safe_error(&err); }
            None => assert_eq!(result.unwrap()["status"], expected_status, "text={text}"),
        }
        assert_eq!(env.replay.call_count(), 3, "text={text}");
    }
}

#[tokio::test]
async fn location_validates_ranges_lengths_and_isolates_profiles() {
    let env = Env::new("location-isolation");
    let first = env.create_profile("13800009019", true, 1_000);
    let second = env.create_profile("13800009020", true, 1_000);
    for args in [
        json!({ "latitude": 1.0 }), json!({ "longitude": 2.0 }), json!({ "address": "只有地址" }),
        json!({ "latitude": 90.0001, "longitude": 2.0, "address": "合成地址" }), json!({ "latitude": -90.0001, "longitude": 2.0, "address": "合成地址" }),
        json!({ "latitude": 1.0, "longitude": 180.0001, "address": "合成地址" }), json!({ "latitude": 1.0, "longitude": -180.0001, "address": "合成地址" }),
        json!({ "latitude": 1.0, "longitude": 2.0, "address": "   " }), json!({ "latitude": 1.0, "longitude": 2.0, "address": "a".repeat(201) }), json!({ "latitude": 1.0, "longitude": 2.0, "address": "a\nb" }),
    ] {
        let err = invoke(&env, Some(first.id), "checkin.location", args).await.unwrap_err();
        assert_eq!(err.code(), ErrorCode::InvalidArgs);
        assert_safe_error(&err);
    }
    let saved = invoke(&env, Some(first.id), "checkin.location", json!({ "latitude": -12.3456789, "longitude": 98.7654321, "address": "合成地址丁" })).await.unwrap();
    assert_eq!(invoke(&env, Some(first.id), "checkin.location", json!({})).await.unwrap(), saved);
    let err = invoke(&env, Some(second.id), "checkin.location", json!({})).await.unwrap_err();
    assert_eq!(err.code(), ErrorCode::LocationRequired);
    assert_safe_error(&err);
    let saved_second = invoke(&env, Some(second.id), "checkin.location", json!({ "latitude": 10.0, "longitude": 20.0, "address": "合成地址戊" })).await.unwrap();
    assert_ne!(saved_second["latitude"], saved["latitude"]);
    assert_eq!(invoke(&env, Some(first.id), "checkin.location", json!({})).await.unwrap(), saved);
    assert_eq!(env.count("SELECT COUNT(*) FROM events"), 0, "位置读写不得写事件");
    assert_eq!(env.count("SELECT COUNT(*) FROM outbox"), 0, "位置读写不得写 outbox");
    assert_eq!(env.replay.call_count(), 0, "位置命令不得访问网络");
}

fn png_bytes() -> Vec<u8> {
    let mut png = vec![0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A];
    png.extend_from_slice(b"\x00\x00\x00\rIHDRread-challenge-test");
    png
}
fn binary_png_reply(png: Vec<u8>) -> ReplayReply {
    ReplayReply::BinaryBody { response: BinaryResponse { status: 200, location: None, content_disposition: None, bytes: 0 }, body: png }
}

#[tokio::test(start_paused = true)]
async fn list_9010_returns_runless_challenge_and_reruns_after_answer() {
    let env = Env::new("checkin-read-captcha");
    let profile = env.create_profile("13800009101", true, 1_760_000_000);
    for _ in 0..4 { env.push_ok(CAPTCHA_BODY); }
    let png = png_bytes();
    env.push(binary_png_reply(png.clone()));
    env.push_status(302, "");
    let challenge = invoke(&env, Some(profile.id), "checkin.list", list_args()).await.unwrap();
    assert_eq!((challenge["schema_version"].as_str(), challenge["kind"].as_str()), (Some("xxt.challenge/v1"), Some("image")));
    let challenge_id = challenge["id"].as_str().unwrap().to_string();
    assert_eq!(challenge["next"], json!({ "kind": "command", "command": ["captcha", "answer", challenge_id, "--input", "answer.json"] }));
    let prompt = challenge["payload"]["prompt"].as_str().unwrap();
    assert!(prompt.contains("checkin.list") && prompt.contains("captcha answer"), "{prompt}");
    let asset = &challenge["payload"]["assets"][0];
    let sha256 = asset["sha256"].as_str().unwrap().to_string();
    assert_eq!((asset["mime"].as_str(), asset["bytes"].as_u64(), asset["role"].as_str()), (Some("image/png"), Some(png.len() as u64), Some("image")));
    let row = env.open_store().captcha(&challenge_id).unwrap().unwrap();
    assert_eq!((row.profile_id, row.run_id, row.purpose, row.kind.as_str(), row.scope.as_str(), row.expires_at), (Some(profile.id), None, CaptchaPurpose::Platform, "image", "read.antispider:checkin.list", 1_760_000_300));
    assert!(row.context_enc.is_some());
    assert_eq!(env.count("SELECT COUNT(*) FROM captchas"), 1);
    let pending = invoke(&env, Some(profile.id), "captcha.pending", json!({})).await.unwrap();
    assert_eq!(pending["schema_version"], "xxt.challenge-list/v1");
    let entries = pending["challenges"].as_array().unwrap();
    assert_eq!(entries.len(), 1);
    assert_eq!((entries[0]["id"].as_str(), entries[0]["scope"].as_str()), (Some(challenge_id.as_str()), Some("read.antispider:checkin.list")));
    assert!(entries[0]["run_id"].is_null());
    let events = env.open_store().events_after(profile.id, 0, None, 50).unwrap();
    assert!(events.iter().all(|event| event.event_type != "challenge.pending"), "无 run 的读命令 challenge 不应发 challenge.pending 事件");
    let cas = Cas::new(TempRoot::new());
    let (blob, mut file) = cas.open(Some(profile.id), &sha256).unwrap();
    let mut stored = Vec::new();
    file.read_to_end(&mut stored).unwrap();
    assert_eq!((stored.as_slice(), blob.mime.as_str()), (png.as_slice(), "image/png"));
    let consumed = invoke(&env, Some(profile.id), "captcha.answer", json!({ "id": challenge_id, "input": { "schema_version": "xxt.solver-answer/v1", "challenge_id": challenge_id, "answer": "W3X8" } })).await.unwrap();
    assert_eq!((consumed["schema_version"].as_str(), consumed["id"].as_str(), consumed["state"].as_str()), (Some("xxt.challenge-result/v1"), Some(challenge_id.as_str()), Some("consumed")));
    assert!(env.open_store().captcha(&challenge_id).unwrap().unwrap().context_enc.is_none());
    env.push_ok(ACTIVELIST);
    let rerun = invoke(&env, Some(profile.id), "checkin.list", list_args()).await.unwrap();
    assert_eq!(rerun["schema_version"], "xxt.checkin-list/v1");
    assert_eq!(rerun["items"].as_array().unwrap().len(), 6);
}

fn read_http_request(stream: &mut std::net::TcpStream) -> Vec<u8> {
    let mut data = Vec::new();
    let mut buffer = [0u8; 4096];
    loop {
        let read = match stream.read(&mut buffer) { Ok(0) | Err(_) => break, Ok(read) => read };
        data.extend_from_slice(&buffer[..read]);
        if let Some(pos) = data.windows(4).position(|window| window == b"\r\n\r\n") {
            let header_end = pos + 4;
            let headers = String::from_utf8_lossy(&data[..header_end]);
            let content_length = headers.lines().find_map(|line| line.to_ascii_lowercase().strip_prefix("content-length:").and_then(|value| value.trim().parse::<usize>().ok())).unwrap_or(0);
            while data.len() < header_end + content_length {
                match stream.read(&mut buffer) { Ok(0) | Err(_) => break, Ok(read) => data.extend_from_slice(&buffer[..read]) }
            }
            break;
        }
    }
    data
}

struct SolverMock { url: String, requests: Arc<Mutex<Vec<Value>>> }
impl SolverMock {
    fn spawn(status: u16, answer: Option<&'static str>) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let requests = Arc::new(Mutex::new(Vec::new()));
        let captured = Arc::clone(&requests);
        thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { break };
                let raw = read_http_request(&mut stream);
                let body_start = raw.windows(4).position(|window| window == b"\r\n\r\n").map_or(raw.len(), |pos| pos + 4);
                let parsed: Value = serde_json::from_slice(&raw[body_start..]).unwrap_or(Value::Null);
                captured.lock().unwrap().push(parsed.clone());
                let response_body = match answer { Some(answer) => json!({ "schema_version": "xxt.solver-answer/v1", "challenge_id": parsed["challenge_id"], "answer": answer }).to_string(), None => "{\"error\":\"solver failed\"}".to_string() };
                let reason = if status == 200 { "OK" } else { "Internal Server Error" };
                let response = format!("HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{response_body}", response_body.len());
                let _ = stream.write_all(response.as_bytes());
                let _ = stream.flush();
            }
        });
        Self { url: format!("http://{addr}/solve"), requests }
    }
}
fn http_solver_chain(name: &str, url: String, timeout_ms: u64) -> SolverConfig {
    SolverConfig { chain: vec![format!("http:{name}"), "agent".to_string()], http: BTreeMap::from([(name.to_string(), HttpSolverConfig { url, timeout_ms, secret_file: None, secret_env: None })]), command: BTreeMap::new() }
}

#[tokio::test(start_paused = true)]
async fn list_auto_http_solver_consumes_challenge_and_returns_data() {
    let solver = SolverMock::spawn(200, Some("A7B2"));
    let config = Config { solver: http_solver_chain("vision", solver.url.clone(), 2_000), ..Config::default() };
    let env = Env::with_config("checkin-auto-http-ok", config);
    let profile = env.create_profile("13800009102", true, 1_760_000_000);
    for _ in 0..4 { env.push_ok(CAPTCHA_BODY); }
    let png = png_bytes();
    env.push(binary_png_reply(png));
    env.push_status(302, "");
    env.push_ok(ACTIVELIST);
    let value = invoke(&env, Some(profile.id), "checkin.list", list_args()).await.unwrap();
    assert_eq!(value["schema_version"], "xxt.checkin-list/v1");
    assert_eq!(value["items"].as_array().unwrap().len(), 6);
    let requests = solver.requests.lock().unwrap();
    assert_eq!(requests.len(), 1);
    let id = requests[0]["challenge_id"].as_str().unwrap().to_string();
    assert_eq!(requests[0]["scope"], "read.antispider:checkin.list");
    drop(requests);
    let row = env.open_store().captcha(&id).unwrap().unwrap();
    assert_eq!((row.state, row.solver.as_str()), (CaptchaState::Consumed, "read.auto"));
    assert!(row.context_enc.is_none());
    assert!(!row.payload.contains("A7B2"));
    assert_eq!(env.count("SELECT COUNT(*) FROM captchas"), 1);
    assert_eq!(env.count("SELECT COUNT(*) FROM events WHERE payload LIKE '%A7B2%'"), 0);
    assert_eq!(env.replay.call_count(), 7);
    assert_eq!(env.replay.calls().iter().filter(|call| call.binary).count(), 1);
}
}
