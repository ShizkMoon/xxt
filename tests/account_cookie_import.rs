//! 浏览器 cookie 导入集成测试：Netscape 解析、探测写入、uid 校验、覆盖保护、CAS 与 account.status。

macro_rules! tb { ($($t:tt)*) => { $($t)* }; }

macro_rules! hc {
    ($call:expr, $name:expr, $value:expr) => {
        $call.cookies.iter().any(|(n, v)| n == $name && v == $value)
    };
}

tb! {
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::process;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::Arc;

use serde_json::json;
use xxt::chaoxing::{decode_cookies, encode_cookies, parse_netscape_cookies, AuthorizedTransport, CookieImportInput, Platform, ReplayReply, ReplayTransport, LOGIN_GATE_PROFILE_ID};
use xxt::kernel::command::BoxFuture;
use xxt::kernel::config::Config;
use xxt::kernel::dispatcher::{CommandRequest, Context, Dispatcher, InvocationSource};
use xxt::kernel::error::ErrorCode;
use xxt::kernel::gate::AuthorizedRequest;
use xxt::kernel::gate::{Budget, Gate, GateClass};
use xxt::kernel::registry::Registry;
use xxt::kernel::secrets::Secrets;
use xxt::kernel::services::RuntimeServices;
use xxt::kernel::solver::SolverChain;
use xxt::kernel::store::{NewProfile, Profile, Store};
use xxt::kernel::temp::TempRoot;
use xxt::kernel::FixedClock;
use xxt::packs;
use xxt::proto::error::ProtoError;
use xxt::proto::session::CookieJar;
use xxt::proto::transport::{Method, Request as ProtoRequest, Response};
use xxt_core::contract::v2::AccountStatus;

static NEXT: AtomicU32 = AtomicU32::new(0);
const PROFILE_HTML: &str = r#"<span aria-label="账号：张三"></span><script>var uid = '12345';</script><script>var fid = '678';</script>"#;
const NOW: i64 = 1_000;
const EMPTY_SCHEDULE: &str = r#"{"result":1,"data":{}}"#;

struct TestDir { dir: PathBuf }
impl TestDir {
    fn new(tag: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("xxt-cookie-import-test-{}-{tag}-{}", process::id(), NEXT.fetch_add(1, Ordering::SeqCst)));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        Self { dir }
    }
}
impl Drop for TestDir { fn drop(&mut self) { let _ = std::fs::remove_dir_all(&self.dir); } }

fn zero_budgets() -> [Budget; 6] { [Budget { min_interval_ms: 0, burst: 1, jitter_ms: 0 }; 6] }

struct Env {
    _dir: TestDir, db_path: PathBuf, secrets: Arc<Secrets>, gate: Arc<Gate>, replay: Arc<ReplayTransport>,
    services: Arc<RuntimeServices>, platform: Arc<Platform>,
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
        let services = Arc::new(RuntimeServices::new(gate.clone(), secrets.clone(), solvers, platform.clone()));
        Self { _dir: dir, db_path, secrets, gate, replay, services, platform }
    }
    fn open_store(&self) -> Store { Store::open(&self.db_path).unwrap() }
    fn create_profile(&self, phone: &str) -> Profile {
        self.open_store().create_profile(NewProfile { phone: phone.to_string(), name: String::new(), uid: String::new(), fid: String::new(), cookie_blob_enc: Vec::new() }, 900).unwrap()
    }
}

fn reply(status: u16, body: &str, cookies: &[&str]) -> ReplayReply {
    ReplayReply::Response(Response { status, location: None, body: body.to_string(), set_cookies: cookies.iter().map(|v| v.to_string()).collect() })
}
fn profile_reply(cookies: &[&str]) -> ReplayReply { reply(200, PROFILE_HTML, cookies) }
fn cookie_file() -> Vec<u8> {
    ["# Netscape HTTP Cookie File", ".chaoxing.com\tTRUE\t/\tFALSE\t0\t_uid\tabc123", "#HttpOnly_mooc1.chaoxing.com\tTRUE\t/\tTRUE\t4102444800\tuf\ttokenXYZ", "example.com\tTRUE\t/\tFALSE\t0\ttrack\tskipme", "chaoxing.com\tTRUE\t/\tFALSE\t100\told\texpired"].join("\n").into_bytes()
}
fn parse_fixture() -> xxt::chaoxing::ParsedCookieFile { parse_netscape_cookies(&cookie_file(), NOW).unwrap() }
fn encoded_jar(env: &Env, phone: &str, pairs: &[(&str, &str)]) -> Vec<u8> {
    let map: BTreeMap<String, String> = pairs.iter().map(|(n, v)| (n.to_string(), v.to_string())).collect();
    encode_cookies(&env.secrets, phone, &CookieJar::from_map(map)).unwrap()
}
fn input(phone: &str, requested_profile: Option<i64>, allow_create: bool, replace: bool) -> CookieImportInput<'_> {
    CookieImportInput { phone, requested_profile, allow_create, replace }
}

#[tokio::test]
async fn import_existing_profile_filters_and_persists_probed_jar() {
    let env = Env::new("existing");
    let existing = env.create_profile("13800000011");
    env.replay.push(profile_reply(&["rot=next1; Path=/"]));
    let parsed = parse_fixture();
    assert_eq!((parsed.imported, parsed.skipped_domain, parsed.skipped_expired), (2, 1, 1));
    let mut store = env.open_store();
    let outcome = env.platform.import_cookies(&mut store, input("13800000011", Some(existing.id), true, false), parsed.jar, NOW).await.unwrap();
    assert!(!outcome.created);
    assert!(outcome.cookie_updated);
    assert_eq!(outcome.profile.id, existing.id);
    assert_eq!((outcome.profile.uid.as_str(), outcome.profile.fid.as_str(), outcome.profile.name.as_str(), outcome.profile.last_login_at), ("12345", "678", "张三", None));
    let stored = env.open_store().profile(existing.id).unwrap().unwrap();
    assert_eq!(stored.last_login_at, None);
    let raw_blob = String::from_utf8_lossy(&stored.cookie_blob_enc);
    assert!(!raw_blob.contains("abc123") && !raw_blob.contains("tokenXYZ"));
    let jar = decode_cookies(&env.secrets, "13800000011", &stored.cookie_blob_enc).unwrap();
    for (name, value) in [("_uid", "abc123"), ("uf", "tokenXYZ"), ("rot", "next1")] { assert_eq!(jar.get(name), Some(value)); }
    assert!(jar.get("track").is_none() && jar.get("old").is_none());
    let calls = env.replay.calls();
    assert_eq!(calls.len(), 1);
    assert_eq!((calls[0].profile_id, calls[0].scope.as_str(), calls[0].class, calls[0].method), (existing.id, "endpoint:i/base", GateClass::Auth, Method::Get));
    assert!(calls[0].url.contains("i.chaoxing.com/base"));
    assert!(hc!(calls[0], "_uid", "abc123") && hc!(calls[0], "uf", "tokenXYZ"));
    assert!(!calls[0].cookies.iter().any(|(n, _)| n == "track"));
    assert_eq!(env.gate.in_flight(), 0);
}

#[tokio::test]
async fn import_uid_mismatch_is_forbidden_and_keeps_existing_cookie() {
    let env = Env::new("uid-mismatch");
    let existing = env.create_profile("13800000012");
    let old_blob = encoded_jar(&env, "13800000012", &[("_uid", "old-secret")]);
    let mut store = env.open_store();
    store.update_profile_login(existing.id, "99999", "111", &old_blob, Some("原账号"), 900).unwrap();
    env.replay.push(profile_reply(&["new=1; Path=/"]));
    let err = env.platform.import_cookies(&mut store, input("13800000012", Some(existing.id), true, true), parse_fixture().jar, NOW).await.unwrap_err();
    assert_eq!(err.code(), ErrorCode::Forbidden);
    let text = err.to_string();
    for secret in ["abc123", "tokenXYZ", "old-secret"] { assert!(!text.contains(secret)); }
    let stored = env.open_store().profile(existing.id).unwrap().unwrap();
    assert_eq!((stored.uid.as_str(), stored.name.as_str(), stored.last_login_at), ("99999", "原账号", Some(900)));
    assert_eq!(stored.cookie_blob_enc, old_blob);
    let jar = decode_cookies(&env.secrets, "13800000012", &stored.cookie_blob_enc).unwrap();
    assert_eq!(jar.get("_uid"), Some("old-secret"));
    assert!(jar.get("new").is_none());
}

#[tokio::test]
async fn import_conflict_without_replace_and_replace_replaces() {
    let env = Env::new("replace");
    let existing = env.create_profile("13800000013");
    let old_blob = encoded_jar(&env, "13800000013", &[("_uid", "old-session")]);
    env.open_store().update_profile_cookies(existing.id, &old_blob).unwrap();
    let mut store = env.open_store();
    let err = env.platform.import_cookies(&mut store, input("13800000013", Some(existing.id), true, false), parse_fixture().jar, NOW).await.unwrap_err();
    assert_eq!(err.code(), ErrorCode::Conflict);
    assert_eq!(env.replay.call_count(), 0, "覆盖保护应在探测前拒绝");
    let unchanged = env.open_store().profile(existing.id).unwrap().unwrap();
    assert_eq!((unchanged.cookie_blob_enc.as_slice(), unchanged.last_login_at), (old_blob.as_slice(), None));
    env.replay.push(profile_reply(&[]));
    let outcome = env.platform.import_cookies(&mut store, input("13800000013", Some(existing.id), true, true), parse_fixture().jar, NOW).await.unwrap();
    assert!(outcome.cookie_updated);
    let replaced = env.open_store().profile(existing.id).unwrap().unwrap();
    assert_ne!(replaced.cookie_blob_enc, old_blob);
    assert_eq!((replaced.last_login_at, replaced.uid.as_str()), (None, "12345"));
    let jar = decode_cookies(&env.secrets, "13800000013", &replaced.cookie_blob_enc).unwrap();
    assert_eq!(jar.get("_uid"), Some("abc123"));
    assert!(jar.get("old-session").is_none());
    assert_eq!(env.replay.call_count(), 1);
}

#[tokio::test]
async fn import_new_profile_requires_local_create_after_probe() {
    let env = Env::new("create");
    let mut store = env.open_store();
    let err = env.platform.import_cookies(&mut store, input("13800000014", None, false, false), parse_fixture().jar, NOW).await.unwrap_err();
    assert_eq!(err.code(), ErrorCode::Forbidden);
    assert_eq!(env.replay.call_count(), 0);
    assert!(env.open_store().profile_by_phone("13800000014").unwrap().is_none());
    env.replay.push(profile_reply(&["created=1; Path=/"]));
    let outcome = env.platform.import_cookies(&mut store, input("13800000014", None, true, false), parse_fixture().jar, NOW).await.unwrap();
    assert!(outcome.created && outcome.cookie_updated);
    assert_eq!((outcome.profile.uid.as_str(), outcome.profile.fid.as_str(), outcome.profile.name.as_str(), outcome.profile.last_login_at), ("12345", "678", "张三", None));
    let stored = env.open_store().profile(outcome.profile.id).unwrap().unwrap();
    assert_eq!((stored.last_login_at, stored.created_at), (None, NOW));
    let jar = decode_cookies(&env.secrets, "13800000014", &stored.cookie_blob_enc).unwrap();
    assert_eq!(jar.get("_uid"), Some("abc123"));
    assert_eq!(jar.get("created"), Some("1"));
    let calls = env.replay.calls();
    assert_eq!((calls.len(), calls[0].profile_id, calls[0].scope.as_str()), (1, LOGIN_GATE_PROFILE_ID, "endpoint:i/base"));
}

#[tokio::test]
async fn import_logged_out_and_probe_errors_do_not_write() {
    let env = Env::new("logged-out");
    let existing = env.create_profile("13800000015");
    let old_blob = encoded_jar(&env, "13800000015", &[("_uid", "keep")]);
    env.open_store().update_profile_cookies(existing.id, &old_blob).unwrap();
    let mut store = env.open_store();
    env.replay.push(reply(200, "<html>用户登录</html>", &["ghost=1; Path=/"]));
    let err = env.platform.import_cookies(&mut store, input("13800000015", Some(existing.id), true, true), parse_fixture().jar, NOW).await.unwrap_err();
    assert_eq!(err.code(), ErrorCode::Auth);
    assert!(err.message().contains("未登录"));
    let unchanged = env.open_store().profile(existing.id).unwrap().unwrap();
    assert_eq!((unchanged.cookie_blob_enc.as_slice(), unchanged.uid.as_str()), (old_blob.as_slice(), ""));
    let new_env = Env::new("logged-out-new");
    new_env.replay.push(xxt::chaoxing::ReplayReply::Error(ProtoError::Risk { endpoint: "i/base".to_string(), until: None }));
    let mut new_store = new_env.open_store();
    let err = new_env.platform.import_cookies(&mut new_store, input("13800000016", None, true, false), parse_fixture().jar, NOW).await.unwrap_err();
    assert_eq!(err.code(), ErrorCode::RiskControl);
    assert!(new_env.open_store().profile_by_phone("13800000016").unwrap().is_none());
}

#[tokio::test]
async fn import_target_phone_mismatch_is_forbidden() {
    let env = Env::new("mismatch");
    let existing = env.create_profile("13800000017");
    let mut store = env.open_store();
    let err = env.platform.import_cookies(&mut store, input("13800000018", Some(existing.id), true, false), parse_fixture().jar, NOW).await.unwrap_err();
    assert_eq!(err.code(), ErrorCode::Forbidden);
    assert_eq!(env.replay.call_count(), 0);
}

#[tokio::test]
async fn import_then_account_status_probe_reuses_imported_session() {
    let env = Env::new("status");
    let existing = env.create_profile("13800000019");
    env.replay.push(profile_reply(&[]));
    let mut store = env.open_store();
    env.platform.import_cookies(&mut store, input("13800000019", Some(existing.id), true, false), parse_fixture().jar, NOW).await.unwrap();
    env.replay.push(profile_reply(&[]));
    let mut ctx = Context::new(env.open_store(), TempRoot::new(), Arc::new(FixedClock::new(NOW)), Config::default()).with_services(env.services.clone());
    let dispatcher = Dispatcher::new(Registry::builtin_with(packs::commands()).unwrap());
    let value = dispatcher.invoke(&mut ctx, CommandRequest::new("account.status", json!({"probe": true}), InvocationSource::Local).with_profile(existing.id)).await.unwrap();
    let status: AccountStatus = serde_json::from_value(value).unwrap();
    let profile = &status.profiles[0];
    assert!(profile.session_present);
    let probe = profile.probe.as_ref().unwrap();
    assert!(probe.logged_in);
    assert_eq!(probe.name.as_deref(), Some("张三"));
    let calls = env.replay.calls();
    assert_eq!(calls.len(), 2);
    assert!(hc!(calls[1], "_uid", "abc123"));
}

#[tokio::test]
async fn platform_reloads_session_when_db_cookie_blob_changes() {
    let env = Env::new("fingerprint");
    let existing = env.create_profile("13800000020");
    let first = encoded_jar(&env, "13800000020", &[("_uid", "first")]);
    env.open_store().update_profile_cookies(existing.id, &first).unwrap();
    let mut store = env.open_store();
    let profile = store.profile(existing.id).unwrap().unwrap();
    env.replay.push(profile_reply(&[]));
    env.platform.probe(&mut store, &profile).await.unwrap();
    let second = encoded_jar(&env, "13800000020", &[("_uid", "second")]);
    store.update_profile_cookies(existing.id, &second).unwrap();
    env.replay.push(profile_reply(&[]));
    env.platform.probe(&mut store, &profile).await.unwrap();
    let calls = env.replay.calls();
    assert_eq!(calls.len(), 2);
    assert!(hc!(calls[0], "_uid", "first"));
    assert!(hc!(calls[1], "_uid", "second") && !hc!(calls[1], "_uid", "first"));
}

struct PausedTransport {
    inner: Arc<ReplayTransport>, started: Arc<tokio::sync::Notify>, release: Arc<tokio::sync::Notify>, paused: AtomicBool,
}
impl AuthorizedTransport for PausedTransport {
    fn send<'a>(&'a self, request: AuthorizedRequest<ProtoRequest>) -> BoxFuture<'a, Result<Response, ProtoError>> {
        Box::pin(async move {
            if !self.paused.swap(true, Ordering::SeqCst) { self.started.notify_one(); self.release.notified().await; }
            self.inner.send(request).await
        })
    }
}
fn paused_platform(gate: Arc<Gate>, secrets: Arc<Secrets>, replies: Vec<ReplayReply>) -> (Arc<Platform>, Arc<ReplayTransport>, Arc<tokio::sync::Notify>, Arc<tokio::sync::Notify>) {
    let replay = Arc::new(ReplayTransport::new(Vec::new()));
    for reply in replies { replay.push(reply); }
    let (started, release) = (Arc::new(tokio::sync::Notify::new()), Arc::new(tokio::sync::Notify::new()));
    let transport = Arc::new(PausedTransport { inner: replay.clone(), started: started.clone(), release: release.clone(), paused: AtomicBool::new(false) });
    (Arc::new(Platform::new(gate, secrets, transport)), replay, started, release)
}

#[tokio::test]
async fn with_session_reloads_cookie_blob_updated_by_import() {
    let env = Env::new("with-session-reload");
    let existing = env.create_profile("13800000021");
    let first = encoded_jar(&env, "13800000021", &[("_uid", "first")]);
    env.open_store().update_profile_cookies(existing.id, &first).unwrap();
    let mut store = env.open_store();
    env.replay.push(reply(200, EMPTY_SCHEDULE, &[]));
    env.platform.schedule(&mut store, existing.id).await.unwrap();
    let second = encoded_jar(&env, "13800000021", &[("_uid", "second")]);
    env.open_store().update_profile_imported_cookies(existing.id, "uid-new", "fid-new", &second, None).unwrap();
    env.replay.push(reply(200, EMPTY_SCHEDULE, &[]));
    env.platform.schedule(&mut store, existing.id).await.unwrap();
    let calls = env.replay.calls();
    assert_eq!(calls.len(), 2);
    assert!(hc!(calls[0], "_uid", "first"));
    assert!(hc!(calls[1], "_uid", "second") && !hc!(calls[1], "_uid", "first"));
}

#[tokio::test]
async fn rotation_write_back_refreshes_slot_fingerprint_for_next_cas() {
    let env = Env::new("slot-fingerprint");
    let existing = env.create_profile("13800000022");
    let first = encoded_jar(&env, "13800000022", &[("_uid", "session")]);
    env.open_store().update_profile_cookies(existing.id, &first).unwrap();
    let profile = env.open_store().profile(existing.id).unwrap().unwrap();
    let mut store = env.open_store();
    env.replay.push(reply(200, PROFILE_HTML, &["rot=one; Path=/"]));
    assert!(env.platform.probe(&mut store, &profile).await.unwrap().cookie_updated);
    let after_first = env.open_store().profile(existing.id).unwrap().unwrap();
    assert_eq!(decode_cookies(&env.secrets, "13800000022", &after_first.cookie_blob_enc).unwrap().get("rot"), Some("one"));
    env.replay.push(reply(200, PROFILE_HTML, &["rot=two; Path=/"]));
    let second_probe = env.platform.probe(&mut store, &profile).await.unwrap();
    assert!(second_probe.cookie_updated, "槽指纹应在首次写回后更新，下一次 CAS 才能命中");
    let after_second = env.open_store().profile(existing.id).unwrap().unwrap();
    assert_ne!(after_second.cookie_blob_enc, after_first.cookie_blob_enc);
    assert_eq!(decode_cookies(&env.secrets, "13800000022", &after_second.cookie_blob_enc).unwrap().get("rot"), Some("two"));
}

#[tokio::test]
async fn in_flight_rotation_write_back_does_not_overwrite_concurrent_import() {
    let env = Env::new("cas-race");
    let existing = env.create_profile("13800000023");
    let old_blob = encoded_jar(&env, "13800000023", &[("_uid", "old-session")]);
    env.open_store().update_profile_cookies(existing.id, &old_blob).unwrap();
    let (platform_a, replay_a, started, release) = paused_platform(env.gate.clone(), env.secrets.clone(), vec![reply(200, EMPTY_SCHEDULE, &["rot=stale; Path=/"]), reply(200, EMPTY_SCHEDULE, &[])]);
    let mut store_a = env.open_store();
    let mut store_a_task = env.open_store();
    let profile_id = existing.id;
    let handle = tokio::spawn({ let platform_a = platform_a.clone(); async move { platform_a.schedule(&mut store_a_task, profile_id).await } });
    started.notified().await;
    let platform_b = Platform::new(env.gate.clone(), env.secrets.clone(), Arc::new(ReplayTransport::new(vec![profile_reply(&[])])));
    let mut store_b = env.open_store();
    let outcome = platform_b.import_cookies(&mut store_b, input("13800000023", Some(profile_id), true, true), parse_fixture().jar, NOW).await.unwrap();
    assert!(outcome.cookie_updated);
    let imported_blob = env.open_store().profile(profile_id).unwrap().unwrap().cookie_blob_enc;
    assert_ne!(imported_blob, old_blob);
    let imported_jar = decode_cookies(&env.secrets, "13800000023", &imported_blob).unwrap();
    assert_eq!(imported_jar.get("_uid"), Some("abc123"));
    assert!(imported_jar.get("rot").is_none());
    release.notify_one();
    handle.await.unwrap().unwrap();
    let after_race = env.open_store().profile(profile_id).unwrap().unwrap().cookie_blob_enc;
    assert_eq!(after_race, imported_blob, "在途轮换写回不得覆盖并发导入的新密文");
    let after_jar = decode_cookies(&env.secrets, "13800000023", &after_race).unwrap();
    assert_eq!(after_jar.get("_uid"), Some("abc123"));
    assert!(after_jar.get("rot").is_none());
    platform_a.schedule(&mut store_a, profile_id).await.unwrap();
    let calls = replay_a.calls();
    assert_eq!(calls.len(), 2);
    assert!(hc!(calls[0], "_uid", "old-session"));
    assert!(hc!(calls[1], "_uid", "abc123") && hc!(calls[1], "uf", "tokenXYZ"));
    assert!(!hc!(calls[1], "_uid", "old-session") && !calls[1].cookies.iter().any(|(n, _)| n == "rot"));
}

#[tokio::test]
async fn in_flight_probe_write_back_does_not_overwrite_concurrent_import() {
    let env = Env::new("cas-race-probe");
    let existing = env.create_profile("13800000024");
    let old_blob = encoded_jar(&env, "13800000024", &[("_uid", "old-probe")]);
    env.open_store().update_profile_cookies(existing.id, &old_blob).unwrap();
    let profile = env.open_store().profile(existing.id).unwrap().unwrap();
    let (platform_a, replay_a, started, release) = paused_platform(env.gate.clone(), env.secrets.clone(), vec![profile_reply(&["rot=stale; Path=/"]), profile_reply(&[])]);
    let mut store_a = env.open_store();
    let mut store_a_task = env.open_store();
    let profile_id = existing.id;
    let handle = tokio::spawn({ let platform_a = platform_a.clone(); let profile = profile.clone(); async move { platform_a.probe(&mut store_a_task, &profile).await } });
    started.notified().await;
    let platform_b = Platform::new(env.gate.clone(), env.secrets.clone(), Arc::new(ReplayTransport::new(vec![profile_reply(&[])])));
    let mut store_b = env.open_store();
    platform_b.import_cookies(&mut store_b, input("13800000024", Some(profile_id), true, true), parse_fixture().jar, NOW).await.unwrap();
    let imported_blob = env.open_store().profile(profile_id).unwrap().unwrap().cookie_blob_enc;
    release.notify_one();
    let raced_probe = handle.await.unwrap().unwrap();
    assert!(raced_probe.logged_in);
    assert!(!raced_probe.cookie_updated, "CAS 未命中时不得报告本次 probe 写回了密文");
    assert_eq!(env.open_store().profile(profile_id).unwrap().unwrap().cookie_blob_enc, imported_blob, "在途 probe 轮换不得覆盖并发导入的新密文");
    let next_probe = platform_a.probe(&mut store_a, &profile).await.unwrap();
    assert!(next_probe.logged_in);
    assert!(!next_probe.cookie_updated);
    let calls = replay_a.calls();
    assert_eq!(calls.len(), 2);
    assert!(hc!(calls[0], "_uid", "old-probe"));
    assert!(hc!(calls[1], "_uid", "abc123") && !calls[1].cookies.iter().any(|(n, _)| n == "rot"));
}

#[tokio::test]
async fn in_flight_import_does_not_overwrite_concurrent_import() {
    let env = Env::new("cas-import-race");
    let existing = env.create_profile("13800000026");
    let old_blob = encoded_jar(&env, "13800000026", &[("_uid", "old-session")]);
    env.open_store().update_profile_cookies(existing.id, &old_blob).unwrap();
    let (platform_a, _replay_a, started, release) = paused_platform(env.gate.clone(), env.secrets.clone(), vec![profile_reply(&[])]);
    let profile_id = existing.id;
    let mut store_a_task = env.open_store();
    let handle = tokio::spawn({ let platform_a = platform_a.clone(); async move { platform_a.import_cookies(&mut store_a_task, input("13800000026", Some(profile_id), true, true), parse_fixture().jar, NOW).await } });
    started.notified().await;
    let platform_b = Platform::new(env.gate.clone(), env.secrets.clone(), Arc::new(ReplayTransport::new(vec![profile_reply(&[])])));
    let mut store_b = env.open_store();
    let second_jar = CookieJar::from_map(BTreeMap::from([("_uid".to_string(), "second-session".to_string())]));
    let outcome_b = platform_b.import_cookies(&mut store_b, input("13800000026", Some(profile_id), true, true), second_jar, NOW).await.unwrap();
    assert!(outcome_b.cookie_updated);
    let blob_b = env.open_store().profile(profile_id).unwrap().unwrap().cookie_blob_enc;
    assert_ne!(blob_b, old_blob);
    release.notify_one();
    let err = handle.await.unwrap().unwrap_err();
    assert_eq!(err.code(), ErrorCode::Conflict);
    let message = err.to_string();
    assert!(!message.contains("second-session") && !message.contains("abc123"));
    let after = env.open_store().profile(profile_id).unwrap().unwrap();
    assert_eq!(after.cookie_blob_enc, blob_b, "旧值已变的在途导入不得覆盖并发导入的新密文");
    assert_eq!((after.uid.as_str(), after.fid.as_str(), after.name.as_str(), after.last_login_at), ("12345", "678", "张三", None));
    assert_eq!(decode_cookies(&env.secrets, "13800000026", &after.cookie_blob_enc).unwrap().get("_uid"), Some("second-session"));
}
}
