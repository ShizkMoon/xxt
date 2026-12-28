//! `xxt serve` 核心集成测试：API key、HTTP API、events / blobs / runs、outbox / webhook、锁与停机、远程客户端；全部 loopback 临时目录与 127.0.0.1:0。
use hmac::{Hmac, Mac};
use reqwest::{Client, Method, Response};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::process;
use std::sync::atomic::{AtomicI64, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use xxt::control::EVENTS_RETENTION_SECS;
use xxt::kernel::cas::CasLimits;
use xxt::kernel::challenge::{Challenges, NewChallenge};
use xxt::kernel::config::{AgentDriver, Config, Locations, NotifyConfig, WebhookConfig};
use xxt::kernel::error::{ErrorCode, KernelError};
use xxt::kernel::events::{append, EventPayload};
use xxt::kernel::notify::{
    dispatch_due, notify_test, retry_delay_secs, sanitize_error, sign_webhook,
};
use xxt::kernel::runs::{CreateRun, Runs};
use xxt::kernel::secrets::Secrets;
use xxt::kernel::store::{
    ApiScope, OutboxState, Run, RunState as StoreRunState, Store, WaitingReason,
};
use xxt::kernel::temp::TempRoot;
use xxt::kernel::unix_now;
use xxt::serve::{
    authenticate_key, create_key, list_keys, parse_scopes, revoke_key, serve_with_shutdown,
    start_serve, RemoteClient, ServeHandle, ServeOptions,
};
use xxt_core::contract::v2::events::{ChallengePendingData, RunEventData, RunWaitingData};
use xxt_core::contract::v2::manifest::{PauseKind, Scope};
use xxt_core::contract::v2::{
    ChallengePayload, ChallengePurpose, EventRecord, EventType, EventsPage, JobStatus, Manifest,
    RunKind,
};
static NEXT_CASE: AtomicU32 = AtomicU32::new(0);
static NEXT_PROFILE: AtomicI64 = AtomicI64::new(0);
fn unique_profile_id() -> i64 {
    6_000_000 + i64::from(process::id() % 1000) * 1000 + NEXT_PROFILE.fetch_add(1, Ordering::SeqCst)
}
fn test_dir(tag: &str) -> PathBuf {
    let path = std::env::temp_dir().join(format!(
        "xxt-serve-test-{}-{tag}-{}",
        process::id(),
        NEXT_CASE.fetch_add(1, Ordering::SeqCst)
    ));
    let _ = std::fs::remove_dir_all(&path);
    std::fs::create_dir_all(&path).unwrap();
    path
}
fn hex(bytes: &[u8]) -> String {
    use std::fmt::Write as _;
    bytes.iter().fold(String::new(), |mut out, byte| {
        let _ = write!(out, "{byte:02x}");
        out
    })
}
fn sha256_hex(bytes: &[u8]) -> String {
    hex(Sha256::digest(bytes).as_slice())
}
fn ev(query: &str) -> String {
    format!("/v1/events?{query}")
}
fn run_path(id: &str) -> String {
    format!("/v1/runs/{id}")
}
fn blob_path(sha: &str) -> String {
    format!("/v1/blobs/{sha}")
}
fn key_err(st: &mut Store, label: &str, scopes: &[ApiScope], profile: Option<i64>) -> ErrorCode {
    create_key(st, label, scopes, profile, 1)
        .unwrap_err()
        .code()
}
struct TestEnv {
    dir: PathBuf,
    locations: Locations,
    metrics: bool,
    cas_limits: CasLimits,
    profiles: Vec<i64>,
}
impl TestEnv {
    fn new(tag: &str) -> Self {
        let dir = test_dir(tag);
        let locations = Locations {
            data_dir: dir.clone(),
            config_file: dir.join("config.toml"),
            config: Config::default(),
        };
        Self {
            dir,
            locations,
            metrics: true,
            cas_limits: CasLimits::default(),
            profiles: Vec::new(),
        }
    }
    fn options(&self) -> ServeOptions {
        let mut options = ServeOptions::from_locations(self.locations.clone());
        options.listen = Some("127.0.0.1:0".parse().unwrap());
        options.allow_insecure = false;
        options.metrics = self.metrics;
        options.cas_limits = self.cas_limits;
        options
    }
    async fn start(&self) -> ServeHandle {
        start_serve(self.options()).await.expect("start serve")
    }
    fn open_store(&self) -> Store {
        Store::open(self.locations.db_file()).unwrap()
    }
    fn seed_profile(&mut self, phone: &str, name: &str) -> i64 {
        let _ = self.open_store();
        let id = unique_profile_id();
        let conn = rusqlite::Connection::open(self.locations.db_file()).unwrap();
        conn.execute(
            "INSERT INTO profiles (id, phone, name, uid, fid, cookie_blob_enc, created_at) \
             VALUES (?1, ?2, ?3, 'uid', 'fid', x'', ?4)",
            rusqlite::params![id, phone, name, unix_now()],
        )
        .unwrap();
        self.profiles.push(id);
        id
    }
    fn issue_key(&self, label: &str, scopes: &[ApiScope], profile_id: Option<i64>) -> String {
        create_key(
            &mut self.open_store(),
            label,
            scopes,
            profile_id,
            unix_now(),
        )
        .unwrap()
        .key
    }
    fn run(&self, profile_id: i64, kind: RunKind, digest: &str) -> Run {
        Runs::new(&mut self.open_store(), &self.locations.config.notify)
            .create_or_reuse(
                CreateRun {
                    profile_id,
                    kind,
                    input_digest: digest.to_string(),
                    checkpoint: "{}".to_string(),
                },
                unix_now(),
            )
            .unwrap()
            .run
    }
    fn webhook(&mut self, url: &str, events: &[EventType], max_attempts: u32) {
        let secret_path = self.dir.join("webhook.secret");
        std::fs::write(&secret_path, b"whsec_test_secret\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            std::fs::set_permissions(&secret_path, std::fs::Permissions::from_mode(0o600)).unwrap();
        }
        let config = WebhookConfig {
            url: url.to_string(),
            secret_file: Some(secret_path),
            secret_env: None,
            events: events.to_vec(),
        };
        self.locations.config.notify = NotifyConfig {
            max_attempts,
            webhooks: BTreeMap::from([("ops".to_string(), config)]),
        };
    }
}
impl Drop for TestEnv {
    fn drop(&mut self) {
        let temp = TempRoot::new();
        for id in &self.profiles {
            for sub in ["assets", "staging", "agent"] {
                let _ = std::fs::remove_dir_all(temp.root().join(sub).join(id.to_string()));
            }
        }
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}
struct Api {
    client: Client,
    base: String,
}
#[rustfmt::skip]
impl Api {
    fn new(handle: &ServeHandle) -> Self {
        let client = Client::builder().redirect(reqwest::redirect::Policy::none()).build().unwrap();
        Self { client, base: handle.base_url() }
    }
    fn req(&self, method: Method, path: &str) -> reqwest::RequestBuilder { self.client.request(method, format!("{}{path}", self.base)) }
    fn bearer(&self, method: Method, path: &str, key: &str) -> reqwest::RequestBuilder { self.req(method, path).header("Authorization", format!("Bearer {key}")) }
    async fn get_anon(&self, path: &str) -> Response { self.req(Method::GET, path).send().await.unwrap() }
    async fn get(&self, path: &str, key: &str) -> Response { self.bearer(Method::GET, path, key).send().await.unwrap() }
    async fn get_as(&self, path: &str, key: &str, profile: &str) -> Response { self.bearer(Method::GET, path, key).header("X-XXT-Profile", profile).send().await.unwrap() }
    async fn post(&self, path: &str, key: &str, body: &Value) -> Response { self.bearer(Method::POST, path, key).header("Content-Type", "application/json").body(serde_json::to_vec(body).unwrap()).send().await.unwrap() }
    async fn post_as(&self, path: &str, key: &str, profile: &str, body: &Value) -> Response { self.bearer(Method::POST, path, key).header("X-XXT-Profile", profile).header("Content-Type", "application/json").body(serde_json::to_vec(body).unwrap()).send().await.unwrap() }
    async fn post_raw(&self, path: &str, key: &str, body: &str) -> Response { self.bearer(Method::POST, path, key).header("Content-Type", "application/json").body(body.to_string()).send().await.unwrap() }
    async fn put(&self, path: &str, key: &str, bytes: Vec<u8>) -> Response { self.bearer(Method::PUT, path, key).body(bytes).send().await.unwrap() }
    async fn range(&self, path: &str, key: &str, range: &str) -> Response { self.bearer(Method::GET, path, key).header("Range", range).send().await.unwrap() }
    async fn spawn_get(&self, handle: &ServeHandle, path: String, key: String) -> tokio::task::JoinHandle<(u16, String)> {
        let baseline = handle.event_notify().receiver_count();
        let (client, base) = (self.client.clone(), self.base.clone());
        let task = tokio::spawn(async move {
            let resp = client.get(format!("{base}{path}")).header("Authorization", format!("Bearer {key}")).send().await.unwrap();
            (resp.status().as_u16(), resp.text().await.unwrap())
        });
        wait_event_waiters(handle, baseline + 1).await;
        task
    }
}
fn header(resp: &Response, name: &str) -> String {
    resp.headers()
        .get(name)
        .unwrap()
        .to_str()
        .unwrap()
        .to_string()
}
fn rid(resp: &Response) -> String {
    header(resp, "x-xxt-request-id")
}
fn has_rid(resp: &Response) -> bool {
    resp.headers().get("x-xxt-request-id").is_some()
}
async fn body_json(resp: Response) -> Value {
    serde_json::from_slice(&resp.bytes().await.unwrap()).unwrap()
}
fn parse<T: serde::de::DeserializeOwned>(value: Value) -> T {
    serde_json::from_value(value).unwrap()
}
fn error_code(body: &Value) -> &str {
    body["error"]["code"].as_str().unwrap_or("<missing>")
}
macro_rules! ok {
    ($future:expr, $status:expr) => {{
        let resp = ($future).await;
        assert_eq!(resp.status().as_u16(), $status);
        resp
    }};
}
macro_rules! ok_json {
    ($future:expr, $status:expr) => {{
        let resp = ok!($future, $status);
        body_json(resp).await
    }};
}
macro_rules! err {
    ($future:expr, $status:expr, $code:expr) => {{
        let body = ok_json!($future, $status);
        assert_eq!(error_code(&body), $code, "body={body}");
        body
    }};
}
macro_rules! emit {
    ($store:expr, $profile:expr, $run:expr, $payload:expr, $notify:expr, $at:expr) => {
        append(&mut $store, $profile, $run, &$payload, $notify, $at).unwrap()
    };
}
async fn start_refused(options: ServeOptions) -> KernelError {
    match start_serve(options).await {
        Ok(handle) => {
            let _ = handle.shutdown_and_wait().await;
            panic!("serve should have failed");
        }
        Err(err) => err,
    }
}
fn waiting(reason: PauseKind) -> EventPayload {
    EventPayload::RunWaiting(RunWaitingData {
        reason,
        cause: None,
    })
}
fn done() -> EventPayload {
    EventPayload::RunDone(RunEventData::default())
}
fn has_cmd(manifest: &Manifest, id: &str) -> bool {
    manifest.commands.iter().any(|c| c.id == id)
}
fn all_scope(manifest: &Manifest, scope: Scope) -> bool {
    manifest.commands.iter().all(|c| c.scope == scope)
}
fn seqs(page: &EventsPage) -> Vec<i64> {
    page.events.iter().map(|e| e.seq).collect()
}
async fn wait_event_waiters(handle: &ServeHandle, at_least: usize) {
    tokio::time::timeout(Duration::from_secs(2), async {
        while handle.event_notify().receiver_count() < at_least {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("事件等待者未在期限内注册");
}
fn ndjson_seqs(text: &str) -> Vec<i64> {
    text.lines()
        .filter(|line| !line.trim().is_empty())
        .map(|line| serde_json::from_str::<EventRecord>(line).unwrap().seq)
        .collect()
}
async fn wait_run_state(api: &Api, key: &str, run_id: &str, expected: &str) -> String {
    let deadline = std::time::Instant::now() + Duration::from_secs(4);
    loop {
        let resp = api.get(&run_path(run_id), key).await;
        let state = if resp.status().as_u16() == 200 {
            body_json(resp).await["state"]
                .as_str()
                .unwrap_or_default()
                .to_string()
        } else {
            String::new()
        };
        if state == expected || std::time::Instant::now() >= deadline {
            return state;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}
fn set_mtime(path: &Path, epoch: i64) {
    use std::time::{Duration as StdDuration, SystemTime};
    let file = std::fs::OpenOptions::new().write(true).open(path).unwrap();
    file.set_modified(SystemTime::UNIX_EPOCH + StdDuration::from_secs(epoch as u64))
        .unwrap();
}
struct ReceivedRequest {
    method: String,
    path: String,
    headers: HashMap<String, String>,
    body: Vec<u8>,
}
struct WebhookReceiver {
    addr: SocketAddr,
    requests: Arc<Mutex<Vec<ReceivedRequest>>>,
    statuses: Arc<Mutex<VecDeque<u16>>>,
    task: tokio::task::JoinHandle<()>,
}
impl WebhookReceiver {
    async fn start(statuses: &[u16]) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let requests = Arc::new(Mutex::new(Vec::new()));
        let statuses = Arc::new(Mutex::new(
            statuses.iter().copied().collect::<VecDeque<_>>(),
        ));
        let (reqs, stats) = (Arc::clone(&requests), Arc::clone(&statuses));
        let task = tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                let (reqs, stats) = (Arc::clone(&reqs), Arc::clone(&stats));
                tokio::spawn(async move {
                    let mut buf = Vec::new();
                    let mut chunk = [0u8; 4096];
                    let head_end = loop {
                        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                            break pos;
                        }
                        match stream.read(&mut chunk).await {
                            Ok(0) | Err(_) => return,
                            Ok(n) => buf.extend_from_slice(&chunk[..n]),
                        }
                        if buf.len() > 1024 * 1024 {
                            return;
                        }
                    };
                    let text = String::from_utf8_lossy(&buf[..head_end]).to_string();
                    let mut lines = text.split("\r\n");
                    let mut parts = lines.next().unwrap_or("").split_whitespace();
                    let method = parts.next().unwrap_or("").to_string();
                    let path = parts.next().unwrap_or("").to_string();
                    let headers: HashMap<String, String> = lines
                        .filter_map(|line| line.split_once(':'))
                        .map(|(k, v)| (k.trim().to_ascii_lowercase(), v.trim().to_string()))
                        .collect();
                    let length: usize = headers
                        .get("content-length")
                        .and_then(|v| v.parse().ok())
                        .unwrap_or(0);
                    let body_start = head_end + 4;
                    while buf.len() < body_start + length {
                        match stream.read(&mut chunk).await {
                            Ok(0) | Err(_) => return,
                            Ok(n) => buf.extend_from_slice(&chunk[..n]),
                        }
                    }
                    let body = buf[body_start..body_start + length].to_vec();
                    reqs.lock().unwrap().push(ReceivedRequest {
                        method,
                        path,
                        headers,
                        body,
                    });
                    let status = stats.lock().unwrap().pop_front().unwrap_or(200);
                    let reason = match status {
                        200 => "OK",
                        500 => "Internal Server Error",
                        _ => "Status",
                    };
                    let resp = format!(
                        "HTTP/1.1 {status} {reason}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                    );
                    let _ = stream.write_all(resp.as_bytes()).await;
                });
            }
        });
        Self {
            addr,
            requests,
            statuses,
            task,
        }
    }
    fn url(&self, path: &str) -> String {
        format!("http://{}{path}", self.addr)
    }
    fn push_statuses(&self, statuses: &[u16]) {
        self.statuses
            .lock()
            .unwrap()
            .extend(statuses.iter().copied());
    }
    fn take_requests(&self) -> Vec<ReceivedRequest> {
        std::mem::take(&mut *self.requests.lock().unwrap())
    }
}
impl Drop for WebhookReceiver {
    fn drop(&mut self) {
        self.task.abort();
    }
}
fn hmac_signature(secret: &[u8], timestamp: i64, delivery_id: &str, raw_body: &[u8]) -> String {
    let mut mac = <Hmac<Sha256> as hmac::KeyInit>::new_from_slice(secret).unwrap();
    mac.update(format!("{timestamp}.{delivery_id}.").as_bytes());
    mac.update(raw_body);
    format!("v1={}", hex(mac.finalize().into_bytes().as_slice()))
}
async fn raw_command_response(
    addr: SocketAddr,
    path: &str,
    key: &str,
    profile: Option<&str>,
    content_length: usize,
    initial_body: &[u8],
) -> String {
    let mut stream = tokio::net::TcpStream::connect(addr).await.unwrap();
    let mut head = format!(
        "POST {path} HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\nAuthorization: Bearer {key}\r\n"
    );
    if let Some(profile) = profile {
        head.push_str(&format!("X-XXT-Profile: {profile}\r\n"));
    }
    head.push_str(&format!(
        "Content-Type: application/json\r\nContent-Length: {content_length}\r\n\r\n"
    ));
    let mut request = head.into_bytes();
    request.extend_from_slice(initial_body);
    stream.write_all(&request).await.unwrap();
    let read = tokio::time::timeout(Duration::from_secs(3), async {
        let mut buf = Vec::new();
        let mut chunk = [0u8; 4096];
        loop {
            let n = stream.read(&mut chunk).await.unwrap();
            if n == 0 {
                break;
            }
            buf.extend_from_slice(&chunk[..n]);
            if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                let head = String::from_utf8_lossy(&buf[..pos]).to_ascii_lowercase();
                let len = head
                    .split("\r\n")
                    .find_map(|l| l.strip_prefix("content-length:"))
                    .and_then(|v| v.trim().parse::<usize>().ok())
                    .unwrap_or(0);
                if buf.len() >= pos + 4 + len {
                    break;
                }
            }
        }
        buf
    })
    .await
    .expect("profile 错误应在读取慢/超限 body 前返回");
    String::from_utf8_lossy(&read).to_string()
}
#[test] #[rustfmt::skip]
fn api_key_lifecycle_scopes_hash_and_revoke() {
    let mut env = TestEnv::new("keys");
    let profile = env.seed_profile("13800000001", "main");
    let mut st = env.open_store();
assert_eq!(parse_scopes("read,act,read").unwrap(), vec![ApiScope::Read, ApiScope::Act] );
    assert_eq!(parse_scopes(" admin ").unwrap(), vec![ApiScope::Admin]);
    for bad in ["bogus", " , "] {
assert_eq!(parse_scopes(bad).unwrap_err().code(), ErrorCode::InvalidArgs );
    }
    let scopes = [ApiScope::Read, ApiScope::Act];
    let created = create_key(&mut st, "laptop", &scopes, Some(profile), 1_000).unwrap();
    assert!(created.key.starts_with("xxt_"));
    let parts: Vec<&str> = created.key.split('_').collect();
    assert_eq!(parts.len(), 3);
    assert_eq!(parts[1], created.summary.key_prefix);
    assert_eq!(created.summary.profile_id, Some(profile));
    assert_eq!(created.summary.scopes, scopes);
    assert_eq!(created.summary.created_at, 1_000);
    let id = created.summary.id.as_str();
    let raw = st.api_key(id).unwrap().unwrap();
    assert_eq!(raw.key_prefix, parts[1]);
    assert_ne!(raw.key_hash, created.key);
    assert_eq!(raw.key_hash.len(), 64);
    assert_eq!(raw.last_used_at, None);
    let listed = list_keys(&st).unwrap();
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].id, id);
    let listed_json = serde_json::to_value(&listed[0]).unwrap();
    assert!(listed_json.get("key_hash").is_none());
    assert!(listed_json.get("key").is_none());
    assert!(!listed_json.to_string().contains(&created.key));
    let authed = authenticate_key(&mut st, &created.key, 2_000)
        .unwrap()
        .expect("valid key");
    assert_eq!(authed.id, id);
    assert_eq!(st.api_key(id).unwrap().unwrap().last_used_at, Some(2_000));
assert!(authenticate_key(&mut st, "xxt_dead_beef", 2_001) .unwrap() .is_none());
    let appended = format!("{}x", created.key);
assert!(authenticate_key(&mut st, &appended, 2_002) .unwrap() .is_none());
assert_eq!(revoke_key(&mut st, id, 3_000).unwrap().revoked_at, Some(3_000) );
assert!(authenticate_key(&mut st, &created.key, 3_001) .unwrap() .is_none());
assert_eq!(revoke_key(&mut st, id, 4_000).unwrap().revoked_at, Some(3_000) );
assert_eq!(revoke_key(&mut st, "missing", 4_001).unwrap_err().code(), ErrorCode::NotFound );
assert_eq!(key_err(&mut st, "", &[ApiScope::Read], None), ErrorCode::InvalidArgs );
assert_eq!(key_err(&mut st, "no-scope", &[], None), ErrorCode::InvalidArgs );
assert_eq!(key_err(&mut st, "ghost", &[ApiScope::Read], Some(999_999_999)), ErrorCode::NotFound );
    let admin_scopes = [ApiScope::Admin];
    let admin = create_key(&mut st, "local-admin", &admin_scopes, None, 5_000).unwrap();
    assert_eq!(admin.summary.scopes, admin_scopes);
}
#[tokio::test(flavor = "multi_thread", worker_threads = 2)] #[rustfmt::skip]
async fn http_auth_scope_profile_and_remote_source_checks() {
    const EVENTS0: &str = "/v1/events?wait=0"; const LOGIN: &str = "/v1/commands/account.login";
    let mut env = TestEnv::new("http-auth");
    let pa = env.seed_profile("13800000011", "alpha");
    let pb = env.seed_profile("13800000012", "beta");
    let (as_, bs) = (pa.to_string(), pb.to_string());
    let handle = env.start().await;
    let api = Api::new(&handle);
    let rb = env.issue_key("read-bound", &[ApiScope::Read], Some(pa));
    let ru = env.issue_key("read-unbound", &[ApiScope::Read], None);
    let ab = env.issue_key("act-bound", &[ApiScope::Act], Some(pa));
    let au = env.issue_key("act-unbound", &[ApiScope::Act], None);
    let health = ok!(api.get_anon("/healthz"), 200);
    assert!(has_rid(&health));
    let hb = body_json(health).await;
    assert_eq!(hb["ok"], true);
    assert!(hb.get("profiles").is_none());
    assert!(has_rid(&ok!(api.get_anon("/readyz"), 200)));
    let unauth = ok!(api.get_anon("/v1/manifest"), 401);
    assert!(has_rid(&unauth));
    let ub = body_json(unauth).await;
    assert_eq!(ub["schema_version"], "xxt.error/v1");
    assert_eq!(ub["ok"], false);
    assert_eq!(error_code(&ub), "Auth");
    err!(api.get("/v1/manifest", "xxt_bad_key"), 401, "Auth");
    let manifest: Manifest = parse(ok_json!(api.get("/v1/manifest", &rb), 200));
    assert!(!manifest.commands.is_empty());
    assert!(all_scope(&manifest, Scope::Read));
    assert!(has_cmd(&manifest, "manifest"));
    assert!(has_cmd(&manifest, "run.status"));
    assert!(has_cmd(&manifest, "course.download"));
    assert!(has_cmd(&manifest, "homework.files"));
    assert!(!has_cmd(&manifest, "account.login"));
    let act_manifest: Manifest = parse(ok_json!(api.get("/v1/manifest", &au), 200));
    assert!(!act_manifest.commands.is_empty());
    assert!(all_scope(&act_manifest, Scope::Act));
    assert!(has_cmd(&act_manifest, "account.login"));
    assert!(!has_cmd(&act_manifest, "manifest"));
    let schema = ok_json!(api.get("/v1/schema/run.status", &rb), 200);
    assert_eq!(schema["schema_version"], "xxt.schema/v1");
    assert_eq!(schema["id"], "run.status");
    assert!(schema.get("args").is_some() && schema.get("output").is_some());
    err!(api.get("/v1/schema/account.login", &rb), 403, "Forbidden");
    let act_schema = ok_json!(api.get("/v1/schema/account.login", &au), 200);
    assert_eq!(act_schema["id"], "account.login");
    err!(api.get("/v1/schema/no.such", &rb), 404, "UnknownCommand");
    for id in ["course.download", "homework.files"] {
        let path = format!("/v1/commands/{id}");
        let body = err!(api.post(&path, &rb, &json!({})), 400, "InvalidArgs");
        assert_eq!(body["ok"], false, "id={id}");
    }
    ok!(api.get(EVENTS0, &rb), 200);
    ok!(api.get_as(EVENTS0, &rb, &as_), 200);
    ok!(api.get_as(EVENTS0, &rb, "alpha"), 200);
    err!(api.get_as(EVENTS0, &rb, &bs), 403, "Forbidden");
    err!(api.get(EVENTS0, &ru), 400, "ProfileRequired");
    ok!(api.get_as(EVENTS0, &ru, &bs), 200);
    err!(api.get_as(EVENTS0, &ru, "no-such-profile"), 404, "NotFound");
    err!(api.get(EVENTS0, &ab), 403, "Forbidden");
    let (p1, s1) = ("13800000011", "Password!123");
    let (p2, s2) = ("13900000099", "SuperSecret!456");
    let (p3, s3) = ("13800000012", "AnotherSecret!789");
    let body1 = json!({"phone": p1, "password": s1});
    err!(api.post(LOGIN, &rb, &body1), 403, "Forbidden");
    let body2 = json!({"phone": p2, "password": s2});
    err!(api.post(LOGIN, &au, &body2), 400, "ProfileRequired");
    let created = err!(api.post_as(LOGIN, &au, "alpha", &body2), 403, "Forbidden");
    assert!(!created.to_string().contains(s2));
    let body3 = json!({"phone": p3, "password": s3});
    let takeover = err!(api.post(LOGIN, &ab, &body3), 403, "Forbidden");
    assert!(!takeover.to_string().contains(s3));
assert!(!env .open_store() .list_profiles() .unwrap() .iter() .any(|p| p.phone == p2));
    let clean = "/v1/commands/temp.clean";
    let clean_body = json!({"older_than": "1d"});
    err!(api.post(clean, &au, &clean_body), 400, "ProfileRequired");
    let temp = TempRoot::new();
    let dir_a = temp.root().join("assets").join(&as_);
    let dir_b = temp.root().join("assets").join(&bs);
    std::fs::create_dir_all(&dir_a).unwrap();
    std::fs::create_dir_all(&dir_b).unwrap();
    let (file_a, file_b) = (dir_a.join("old-a.bin"), dir_b.join("old-b.bin"));
    std::fs::write(&file_a, b"old-a").unwrap();
    std::fs::write(&file_b, b"old-b").unwrap();
    let old = unix_now() - 8 * 24 * 3600;
    set_mtime(&file_a, old);
    set_mtime(&file_b, old);
    let cleaned = ok_json!(api.post_as(clean, &au, &as_, &clean_body), 200);
    assert!(cleaned["data"]["files"].as_u64().unwrap() >= 1);
    assert!(!file_a.exists() && file_b.exists());
    handle.shutdown_and_wait().await.unwrap();
}
#[tokio::test(flavor = "multi_thread", worker_threads = 2)] #[rustfmt::skip]
async fn http_rate_limit_per_key_returns_429_and_retry_after() {
    let mut env = TestEnv::new("http-rate");
    env.locations.config.limits.api_rate_per_min = 2;
    let handle = env.start().await;
    let api = Api::new(&handle);
    let k1 = env.issue_key("rate-one", &[ApiScope::Read], None);
    let k2 = env.issue_key("rate-two", &[ApiScope::Read], None);
    let mut request_ids = HashSet::new();
    for _ in 0..2 {
        request_ids.insert(rid(&ok!(api.get("/v1/manifest", &k1), 200)));
    }
    let limited = ok!(api.get("/v1/manifest", &k1), 429);
    request_ids.insert(rid(&limited));
    let retry_after: u32 = header(&limited, "retry-after").parse().unwrap();
    assert!(retry_after >= 1);
    let body = body_json(limited).await;
    assert_eq!(error_code(&body), "RateLimited");
    assert_eq!(body["error"]["retryable"], true);
    assert_eq!(body["error"]["next"]["kind"], "retry");
    assert_eq!(body["error"]["next"]["after_s"], retry_after);
    assert_eq!(request_ids.len(), 3);
    ok!(api.get("/v1/manifest", &k2), 200);
    ok!(api.get_anon("/healthz"), 200);
    handle.shutdown_and_wait().await.unwrap();
}
#[tokio::test(flavor = "multi_thread", worker_threads = 2)] #[rustfmt::skip]
async fn http_commands_runs_and_error_mapping() {
    let mut env = TestEnv::new("http-commands");
    let pp = env.seed_profile("13800000021", "alice");
    let op = env.seed_profile("13800000022", "bob");
    let ps = pp.to_string();
    let run = env.run(pp, RunKind::Materialize, "serve-test-run-digest");
    {
        // 避免后台 worker supervisor 在两次请求之间推进该 run，保证状态对比稳定。
        let conn = rusqlite::Connection::open(env.locations.data_dir.join("xxt.db")).unwrap();
        conn.execute(
            "UPDATE runs SET state = 'waiting', waiting_reason = 'answer' WHERE id = ?1",
            rusqlite::params![run.id],
        )
        .unwrap();
    }
    let handle = env.start().await;
    let api = Api::new(&handle);
    let rb = env.issue_key("read-bound", &[ApiScope::Read], Some(pp));
    let ru = env.issue_key("read-unbound", &[ApiScope::Read], None);
    let ro = env.issue_key("read-other", &[ApiScope::Read], Some(op));
    let rs = "/v1/commands/run.status";
    let list_resp = ok!(api.post(rs, &rb, &json!({})), 200);
    assert!(has_rid(&list_resp));
    let list_body = body_json(list_resp).await;
    assert_eq!(list_body["schema_version"], "xxt.run-list/v1");
    assert!(list_body["runs"].is_array());
    let status_body = ok_json!(api.post(rs, &rb, &json!({"run": run.id})), 200);
    assert_eq!(status_body["schema_version"], "xxt.job-status/v1");
    assert_eq!(status_body["run_id"], run.id);
    assert_eq!(status_body["kind"], "materialize");
    assert!(status_body["events_cursor"].is_i64());
    let rp = run_path(&run.id);
    let get_body = ok_json!(api.get(&rp, &rb), 200);
    assert_eq!(get_body, status_body);
    let parsed: JobStatus = parse(get_body);
    assert_eq!(parsed.run_id, run.id);
    err!(api.get(&rp, &ro), 404, "NotFound");
    ok!(api.get("/v1/runs/not-a-run", &rb), 404);
    err!(
        api.post(rs, &ru, &json!({"run": run.id})),
        400,
        "ProfileRequired"
    );
    ok!(api.get_as(&rp, &ru, &ps), 200);
    err!(
        api.post("/v1/commands/no.such", &rb, &json!({})),
        404,
        "UnknownCommand"
    );
    let bad = err!(api.post(rs, &rb, &json!({"run": 123})), 400, "InvalidArgs");
    assert!(bad["error"].get("details").is_some());
    err!(api.post_raw(rs, &rb, "not-json"), 400, "InvalidArgs");
    err!(api.get(rs, &rb), 400, "Usage");
    handle.shutdown_and_wait().await.unwrap();
}
#[tokio::test(flavor = "multi_thread", worker_threads = 2)] #[rustfmt::skip]
async fn http_events_replay_filter_truncation_long_poll_and_stream() {
    let mut env = TestEnv::new("http-events");
    let pp = env.seed_profile("13800000031", "events");
    let op = env.seed_profile("13800000032", "other");
    env.webhook("http://127.0.0.1:1/hook", &[EventType::RunWaiting], 8);
    let handle = env.start().await;
    let api = Api::new(&handle);
    let rb = env.issue_key("read-events", &[ApiScope::Read], Some(pp));
    let nt = env.locations.config.notify.clone();
    let now = unix_now();
    let old_now = now - EVENTS_RETENTION_SECS - 60;
    let (old_event, e1, e2, e3, q_event) = {
        let mut st = env.open_store();
        let old = emit!(st, pp, None, waiting(PauseKind::Manual), &nt, old_now);
        let e1 = emit!(st, pp, Some("run-x"), waiting(PauseKind::Manual), &nt, now);
        let e2 = emit!(
            st,
            pp,
            None,
            EventPayload::ChallengePending(ChallengePendingData {
                challenge_id: "challenge-1".to_string(),
                purpose: ChallengePurpose::Platform,
                kind: "image".to_string(),
                expires_at: now + 300,
                next: None,
            }),
            &nt,
            now
        );
        let e3 = emit!(st, pp, Some("run-x"), done(), &nt, now);
        let q = emit!(st, op, None, done(), &nt, now);
        (old, e1, e2, e3, q)
    };
    assert!(old_event.seq >= 1 && e1.seq < e2.seq && e2.seq < e3.seq && e3.seq < q_event.seq);
    let truncated = err!(api.get(&ev("after=0&wait=0"), &rb), 409, "EventsTruncated");
    assert_eq!(truncated["error"]["details"]["latest_cursor"], e3.seq);
    let page: EventsPage = parse(ok_json!(
        api.get(&ev(&format!("after={}&wait=0", e1.seq)), &rb),
        200
    ));
assert_eq!(serde_json::to_value(page.schema_version).unwrap(), "xxt.events/v1" );
    assert_eq!(seqs(&page), vec![e2.seq, e3.seq]);
    assert_eq!(page.next_cursor, e3.seq);
    let empty_page: EventsPage = parse(ok_json!(
        api.get(&ev(&format!("after={}&wait=0", e3.seq)), &rb),
        200
    ));
    assert!(empty_page.events.is_empty());
    assert_eq!(empty_page.next_cursor, e3.seq);
    let run_page: EventsPage = parse(ok_json!(api.get(&ev("run=run-x&wait=0"), &rb), 200));
    assert_eq!(seqs(&run_page), vec![e1.seq, e3.seq]);
assert!(run_page .events .iter() .all(|e| e.run_id.as_deref() == Some("run-x")));
    ok!(api.get(&ev("after=-1"), &rb), 400);
    ok!(api.get(&ev("wait=9999"), &rb), 400);
    let spawn = |path: String| api.spawn_get(&handle, path, rb.clone());
    let wait_task = spawn(ev(&format!("after={}&wait=5", e3.seq))).await;
    let live = emit!(env.open_store(), pp, None, done(), &nt, unix_now());
    handle.event_notify().notify();
    let (status, waited_text) = tokio::time::timeout(Duration::from_secs(3), wait_task)
        .await
        .expect("long poll notified")
        .unwrap();
    assert_eq!(status, 200);
    let waited: EventsPage = serde_json::from_str(&waited_text).unwrap();
    assert_eq!(seqs(&waited), vec![live.seq]);
    let wait_task2 = spawn(ev(&format!("after={}&wait=4", live.seq))).await;
    let started = std::time::Instant::now();
    let polled_seq = {
        let conn = rusqlite::Connection::open(env.locations.data_dir.join("xxt.db")).unwrap();
        let payload = serde_json::to_string(&RunEventData::default()).unwrap();
        conn.execute(
            "INSERT INTO events (profile_id, run_id, type, payload, created_at)
             VALUES (?1, NULL, 'run.done', ?2, ?3)",
            rusqlite::params![pp, payload, unix_now()],
        )
        .unwrap();
        conn.last_insert_rowid()
    };
    let (status2, polled_text) = tokio::time::timeout(Duration::from_secs(2), wait_task2)
        .await
        .expect("long poll DB fallback")
        .unwrap();
assert!(started.elapsed() <= Duration::from_millis(200), "无通知兜底唤醒耗时 {:?}，应接近 100 ms 轮询上限", started.elapsed() );
    assert_eq!(status2, 200);
    let polled: EventsPage = serde_json::from_str(&polled_text).unwrap();
    assert_eq!(polled.events[0].seq, polled_seq);
    let stream_resp = ok!(
        api.get(
            &ev(&format!(
                "after={}&run=run-x&stream=1&wait=0",
                old_event.seq
            )),
            &rb
        ),
        200
    );
    assert_eq!(header(&stream_resp, "content-type"), "application/x-ndjson");
assert_eq!(ndjson_seqs(&stream_resp.text().await.unwrap()), vec![e1.seq, e3.seq] );
    let stream_task = spawn(ev(&format!("after={polled_seq}&stream=1&wait=1"))).await;
    let streamed = emit!(env.open_store(), pp, None, done(), &nt, unix_now());
    handle.event_notify().notify();
    let (stream_status, streamed_text) = tokio::time::timeout(Duration::from_secs(3), stream_task)
        .await
        .expect("stream finished")
        .unwrap();
    assert_eq!(stream_status, 200);
    assert_eq!(ndjson_seqs(&streamed_text), vec![streamed.seq]);
    handle.shutdown_and_wait().await.unwrap();
}
#[tokio::test(flavor = "multi_thread", worker_threads = 2)] #[rustfmt::skip]
async fn http_blobs_put_get_range_quota_and_cross_profile() {
    let mut env = TestEnv::new("http-blobs");
    env.cas_limits = CasLimits {
        max_blob_bytes: 1024,
        profile_quota_bytes: 100,
    };
    let pa = env.seed_profile("13800000041", "blob-a");
    let pb = env.seed_profile("13800000042", "blob-b");
    let pq = env.seed_profile("13800000043", "quota");
    let handle = env.start().await;
    let api = Api::new(&handle);
    let aa = env.issue_key("act-a", &[ApiScope::Act], Some(pa));
    let ra = env.issue_key("read-a", &[ApiScope::Read], Some(pa));
    let rb = env.issue_key("read-b", &[ApiScope::Read], Some(pb));
    let ru = env.issue_key("read-unbound", &[ApiScope::Read], None);
    let data = b"hello xxt blob range test payload";
    let sha = sha256_hex(data);
    let path = blob_path(&sha);
    let put_body = ok_json!(api.put(&path, &aa, data.to_vec()), 200);
    assert_eq!(put_body["schema_version"], "xxt.blob/v1");
    assert_eq!(put_body["sha256"], sha);
    assert_eq!(put_body["bytes"], data.len() as u64);
    assert_eq!(put_body["reused"], false);
    assert!(put_body["mime"].as_str().is_some());
assert_eq!(ok_json!(api.put(&path, &aa, data.to_vec()), 200)["reused"], true );
    ok!(api.get_anon(&path), 401);
    ok!(api.get(&path, &aa), 403);
    err!(api.get(&path, &rb), 404, "NotFound");
    ok!(api.put(&path, &ra, data.to_vec()), 403);
    let full = ok!(api.get(&path, &ra), 200);
    assert_eq!(header(&full, "accept-ranges"), "bytes");
    assert_eq!(header(&full, "etag"), format!("\"{sha}\""));
    assert_eq!(header(&full, "content-length"), data.len().to_string());
    assert_eq!(full.bytes().await.unwrap().as_ref(), data);
    let partial = ok!(api.range(&path, &ra, "bytes=0-4"), 206);
assert_eq!(header(&partial, "content-range"), format!("bytes 0-4/{}", data.len()) );
    assert_eq!(header(&partial, "content-length"), "5");
    assert_eq!(partial.bytes().await.unwrap().as_ref(), &data[..5]);
    let suffix = ok!(api.range(&path, &ra, "bytes=-4"), 206);
assert_eq!(suffix.bytes().await.unwrap().as_ref(), &data[data.len() - 4..] );
    let open = ok!(api.range(&path, &ra, "bytes=6-"), 206);
    assert_eq!(open.bytes().await.unwrap().as_ref(), &data[6..]);
    let unsat = ok!(api.range(&path, &ra, "bytes=99999-"), 416);
assert_eq!(header(&unsat, "content-range"), format!("bytes */{}", data.len()) );
    ok!(api.get(&path, &ru), 400);
    let ab = env.issue_key("act-b", &[ApiScope::Act], Some(pb));
assert_eq!(ok_json!(api.put(&path, &ab, data.to_vec()), 200)["reused"], false );
    ok!(api.get(&path, &rb), 200);
    let wpath = blob_path(&sha256_hex(b"different"));
    err!(
        api.put(&wpath, &aa, data.to_vec()),
        422,
        "BlobDigestMismatch"
    );
    err!(api.get(&wpath, &ra), 404, "NotFound");
    let too_large = vec![b'a'; 1025];
    let lpath = blob_path(&sha256_hex(&too_large));
    err!(api.put(&lpath, &aa, too_large), 422, "BlobTooLarge");
    let leftovers = std::fs::read_dir(TempRoot::new().staging_scope_dir(pa).unwrap())
        .map(|entries| entries.count())
        .unwrap_or(0);
    assert_eq!(leftovers, 0, "上传失败后暂存目录应清理干净");
    let qk = env.issue_key("act-quota", &[ApiScope::Act], Some(pq));
    let first = vec![b'x'; 60];
    let fpath = blob_path(&sha256_hex(&first));
assert_eq!(ok_json!(api.put(&fpath, &qk, first.clone()), 200)["reused"], false );
assert_eq!(ok_json!(api.put(&fpath, &qk, first.clone()), 200)["reused"], true );
    let second = vec![b'y'; 60];
    let spath = blob_path(&sha256_hex(&second));
    err!(api.put(&spath, &qk, second), 409, "QuotaExceeded");
    let third = vec![b'p'; 30];
    let fourth = vec![b'q'; 30];
    let tpath = blob_path(&sha256_hex(&third));
    let qpath = blob_path(&sha256_hex(&fourth));
    let (resp_a, resp_b) = tokio::join!(
        async {
            let resp = api.put(&tpath, &qk, third).await;
            (resp.status().as_u16(), body_json(resp).await)
        },
        async {
            let resp = api.put(&qpath, &qk, fourth).await;
            (resp.status().as_u16(), body_json(resp).await)
        }
    );
    let mut statuses = vec![resp_a.0, resp_b.0];
    statuses.sort_unstable();
    assert_eq!(statuses, vec![200, 409], "a={resp_a:?} b={resp_b:?}");
    let rejected = if resp_a.0 == 409 {
        &resp_a.1
    } else {
        &resp_b.1
    };
    assert_eq!(error_code(rejected), "QuotaExceeded");
    let assets = TempRoot::new().root().join("assets").join(pq.to_string());
    let used: u64 = std::fs::read_dir(&assets)
        .map(|entries| {
            entries
                .flatten()
                .map(|entry| entry.metadata().unwrap().len())
                .sum()
        })
        .unwrap_or(0);
    assert!(used <= 100, "并发 PUT 后配额超限：{used}");
    handle.shutdown_and_wait().await.unwrap();
}
#[tokio::test(flavor = "multi_thread", worker_threads = 2)] #[rustfmt::skip]
async fn remote_client_manifest_commands_events_runs_and_blobs() {
    let mut env = TestEnv::new("remote-client");
    let pp = env.seed_profile("13800000051", "remote");
    let run = env.run(pp, RunKind::Study, "remote-client-run");
    let handle = env.start().await;
    let base = handle.base_url();
    let key = env.issue_key("remote-both", &[ApiScope::Read, ApiScope::Act], Some(pp));
    let client = RemoteClient::new(&base, &key, None).unwrap();
    let debug = format!("{client:?}");
    assert!(!debug.contains(&key) && debug.contains("<redacted>"));
    let manifest = client.manifest().await.unwrap();
    assert!(has_cmd(&manifest, "account.login"));
    assert!(has_cmd(&manifest, "run.status"));
    assert!(manifest.commands.iter().any(|c| c.scope == Scope::Read));
    assert!(manifest.commands.iter().any(|c| c.scope == Scope::Act));
    assert_eq!(client.schema("run.status").await.unwrap().id, "run.status");
    let list = client.command("run.status", json!({})).await.unwrap();
    assert_eq!(list["schema_version"], "xxt.run-list/v1");
    let status = client
        .command("run.status", json!({"run": run.id}))
        .await
        .unwrap();
    assert_eq!(status["run_id"], run.id);
    assert_eq!(status["schema_version"], "xxt.job-status/v1");
    assert_eq!(client.get_run(&run.id).await.unwrap().run_id, run.id);
    let missing_run = client.get_run("missing-run").await.unwrap_err();
    assert_eq!(missing_run.code(), ErrorCode::NotFound);
    assert_eq!(missing_run.http_status(), 404);
    let unknown = client.command("no.such", json!({})).await.unwrap_err();
    assert_eq!(unknown.code(), ErrorCode::UnknownCommand);
    assert_eq!(unknown.http_status(), 404);
    let nt = env.locations.config.notify.clone();
    let mut st = env.open_store();
    let start_cursor = st.latest_event_seq(pp).unwrap();
    let event = emit!(st, pp, Some(run.id.as_str()), done(), &nt, unix_now());
    let page = client
        .events(Some(start_cursor), None, Some(0))
        .await
        .unwrap();
    assert_eq!(seqs(&page), vec![event.seq]);
    let streamed = client
        .events_stream(Some(start_cursor), None, Some(0))
        .await
        .unwrap();
assert_eq!(streamed.iter().map(|e| e.seq).collect::<Vec<_>>(), vec![event.seq] );
    let data = b"remote client blob bytes";
    let sha = sha256_hex(data);
    let put = client.put_blob(&sha, data).await.unwrap();
    assert_eq!(put.sha256, sha);
    assert_eq!(put.bytes, data.len() as u64);
    assert!(!put.reused);
    let downloads = env.dir.join("downloads");
    let dest = downloads.join("blob.bin");
assert_eq!(client.get_blob(&sha, &dest).await.unwrap(), data.len() as u64 );
    assert_eq!(std::fs::read(&dest).unwrap(), data);
    let missing_path = downloads.join("missing.bin");
    let missing_blob = client
        .get_blob(&sha256_hex(b"not uploaded"), &missing_path)
        .await
        .unwrap_err();
    assert_eq!(missing_blob.code(), ErrorCode::NotFound);
    assert!(!missing_path.exists());
    let unauthorized = RemoteClient::new(&base, "xxt_bad_key", None).unwrap();
    let err = unauthorized.manifest().await.unwrap_err();
    assert_eq!(err.code(), ErrorCode::Auth);
    assert_eq!(err.http_status(), 401);
    let unbound = env.issue_key("unbound-read", &[ApiScope::Read], None);
    let err = RemoteClient::new(&base, &unbound, None)
        .unwrap()
        .events(None, None, Some(0))
        .await
        .unwrap_err();
    assert_eq!(err.code(), ErrorCode::ProfileRequired);
    assert_eq!(err.http_status(), 400);
    let scoped = RemoteClient::new(&base, &unbound, Some(pp.to_string())).unwrap();
    assert!(scoped.events(None, None, Some(0)).await.is_ok());
    handle.shutdown_and_wait().await.unwrap();
}
#[tokio::test(flavor = "multi_thread", worker_threads = 2)] #[rustfmt::skip]
async fn http_metrics_text_toggle_histogram_and_runs_gauge() {
    let mut env = TestEnv::new("http-metrics");
    let pp = env.seed_profile("13800000045", "obs-metrics");
    let run = env.run(pp, RunKind::Study, "serve-obs-digest");
    assert_eq!(run.state, StoreRunState::Running);
    let handle = env.start().await;
    let api = Api::new(&handle);
    let key = env.issue_key("metrics-admin", &[ApiScope::Admin], None);
    ok!(api.get_anon("/healthz"), 200);
    ok!(api.get_anon("/nope"), 404);
    let metrics = ok!(api.get_anon("/metrics"), 200);
    assert!(has_rid(&metrics));
    assert!(header(&metrics, "content-type").starts_with("text/plain"));
    let text = metrics.text().await.unwrap();
    for needle in [
        "xxt_uptime_seconds ",
        "# TYPE xxt_requests_total counter",
        "xxt_ready 1",
        "xxt_active_connections ",
        "# TYPE xxt_http_request_duration_seconds histogram",
        "xxt_http_request_duration_seconds_bucket{method=\"GET\",route=\"healthz\",status_class=\"2xx\",le=\"+Inf\"}",
        "xxt_http_request_duration_seconds_sum{method=\"GET\",route=\"healthz\",status_class=\"2xx\"}",
        "xxt_http_request_duration_seconds_count{method=\"GET\",route=\"healthz\",status_class=\"2xx\"}",
        "xxt_http_requests_total{method=\"GET\",route=\"healthz\",status_class=\"2xx\"}",
        "xxt_http_request_duration_seconds_count{method=\"GET\",route=\"other\",status_class=\"4xx\"}",
        "# TYPE xxt_runs gauge",
        "xxt_runs{state=\"running\"} 1",
        "xxt_runs{state=\"waiting\"} 0",
        "xxt_runs{state=\"done\"} 0",
        "xxt_runs{state=\"failed\"} 0",
    ] {
        assert!(text.contains(needle), "missing {needle}");
    }
    assert!(!text.contains("13800000045"));
    let buckets: Vec<&str> = text
        .lines()
        .filter(|line| line.starts_with("xxt_http_request_duration_seconds_bucket{"))
        .collect();
    assert!(!buckets.is_empty());
    for line in &buckets {
        assert!(line.contains("le=\""), "桶缺 le 标签：{line}");
        assert!(line.split(' ').next_back().unwrap().parse::<u64>().is_ok());
    }
    let admin_metrics = ok!(api.get("/metrics", &key), 200);
    assert!(admin_metrics.text().await.unwrap().contains("xxt_ready "));
    handle.shutdown_and_wait().await.unwrap();
    env.metrics = false;
    let h2 = env.start().await;
    let disabled = Api::new(&h2);
    err!(disabled.get_anon("/metrics"), 404, "NotFound");
    ok!(disabled.get_anon("/healthz"), 200);
    h2.shutdown_and_wait().await.unwrap();
}
#[tokio::test(flavor = "multi_thread", worker_threads = 2)] #[rustfmt::skip]
async fn serve_single_instance_lock_conflict_release_and_graceful_shutdown() {
    let env = TestEnv::new("serve-lock");
    let first = env.start().await;
    let api = Api::new(&first);
    ok!(api.get_anon("/healthz"), 200);
    let conflict = start_refused(env.options()).await;
    assert_eq!(conflict.code(), ErrorCode::Conflict);
    ok!(api.get_anon("/healthz"), 200);
    first.shutdown_and_wait().await.unwrap();
    let second = env.start().await;
    ok!(Api::new(&second).get_anon("/healthz"), 200);
    second.shutdown_and_wait().await.unwrap();
    let options = env.options();
    let (shutdown_tx, shutdown_rx) = tokio::sync::oneshot::channel::<()>();
    let shutdown_task = tokio::spawn(async move {
        serve_with_shutdown(options, async {
            let _ = shutdown_rx.await;
        })
        .await
    });
    tokio::task::yield_now().await;
    let _ = shutdown_tx.send(());
    tokio::time::timeout(Duration::from_secs(5), shutdown_task)
        .await
        .expect("优雅停机超时")
        .unwrap()
        .unwrap();
    env.start().await.shutdown_and_wait().await.unwrap();
}
#[tokio::test(flavor = "multi_thread", worker_threads = 2)] #[rustfmt::skip]
async fn serve_startup_refuses_non_loopback_and_embeds_agent_runner() {
    let env = TestEnv::new("serve-startup");
    let mut options = env.options();
    options.listen = Some("0.0.0.0:0".parse().unwrap());
    let err = start_refused(options).await;
    assert_eq!(err.code(), ErrorCode::ConfigInvalid);
    let mut env = TestEnv::new("serve-agent");
    let pp = env.seed_profile("13800000077", "agent-profile");
    env.locations.config.agent.enabled = true;
    env.locations.config.agent.driver = AgentDriver::Command;
    env.locations.config.agent.profile = "agent-profile".to_string();
    env.locations.config.agent.command.argv =
        vec![format!("xxt-missing-agent-driver-{}", process::id())];
    let err = start_refused(env.options()).await;
    assert_eq!(err.code(), ErrorCode::ConfigInvalid);
    assert!(err.message().contains("driver 可执行文件"));
    let exe = std::env::current_exe().unwrap();
    env.locations.config.agent.command.argv = vec![exe.to_string_lossy().to_string()];
    let handle = env.start().await;
    ok!(Api::new(&handle).get_anon("/readyz"), 200);
    let stored = env.open_store().profile(pp).unwrap().unwrap();
    assert_eq!(stored.name, "agent-profile");
    tokio::time::timeout(Duration::from_secs(5), handle.shutdown_and_wait())
        .await
        .expect("内嵌 agent runner 未随 shutdown 退出")
        .unwrap();
    env.locations.config.agent.enabled = false;
    env.start().await.shutdown_and_wait().await.unwrap();
}
#[tokio::test(flavor = "multi_thread", worker_threads = 2)] #[rustfmt::skip]
async fn webhook_outbox_signature_retry_dead_filter_and_notify_test() {
    let rx = WebhookReceiver::start(&[500, 500]).await;
    let mut env = TestEnv::new("webhook");
    let pp = env.seed_profile("13800000061", "hook");
    let evs = [EventType::RunWaiting, EventType::ChallengePending];
    env.webhook(&rx.url("/hook"), &evs, 2);
    let nt = env.locations.config.notify.clone();
    let now = 1_700_000_000i64;
    let mut st = env.open_store();
    let ignored = emit!(st, pp, None, done(), &nt, now);
    assert!(st.outbox_for_event(ignored.seq).unwrap().is_empty());
    let event = emit!(
        st,
        pp,
        Some("run-hook"),
        waiting(PauseKind::Manual),
        &nt,
        now
    );
    let rows = st.outbox_for_event(event.seq).unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].channel, "webhook:ops");
    let oid = rows[0].id;
    let report = dispatch_due(&nt, &mut st, now).await.unwrap();
    assert_eq!((report.claimed, report.retried), (1, 1));
    let pending = st.outbox_entry(oid).unwrap().unwrap();
    assert_eq!(pending.attempts, 1);
    assert_eq!(pending.lease_until, None);
    assert!(pending.next_at > now && pending.next_at <= now + 3);
    assert_eq!(pending.last_error.as_deref(), Some("HTTP 500"));
    {
        let requests = rx.take_requests();
        assert_eq!(requests.len(), 1);
        let req = &requests[0];
        assert_eq!((req.method.as_str(), req.path.as_str()), ("POST", "/hook"));
        assert_eq!(req.headers["x-xxt-event"], "run.waiting");
        assert_eq!(req.headers["x-xxt-delivery"], oid.to_string());
        assert_eq!(req.headers["x-xxt-timestamp"], now.to_string());
        let id = oid.to_string();
        let expected = hmac_signature(b"whsec_test_secret\n", now, &id, &req.body);
        assert_eq!(req.headers["x-xxt-signature"], expected);
assert_eq!(sign_webhook(b"whsec_test_secret\n", now, &id, &req.body).unwrap(), expected );
        let body: Value = serde_json::from_slice(&req.body).unwrap();
        assert_eq!(body["schema_version"], "xxt.webhook/v1");
        assert_eq!(body["type"], "run.waiting");
        assert_eq!(body["seq"], event.seq);
        assert_eq!(body["created_at"], now);
        assert_eq!(body["profile"], pp);
        assert_eq!(body["run_id"], "run-hook");
        assert_eq!(body["data"]["reason"], "manual");
        assert!(body.get("id").is_none());
    }
    let now2 = pending.next_at;
    let report2 = dispatch_due(&nt, &mut st, now2).await.unwrap();
    assert_eq!((report2.claimed, report2.dead), (1, 1));
    let dead = st.outbox_entry(oid).unwrap().unwrap();
    assert_eq!(dead.attempts, 2);
    assert_eq!(dead.last_error.as_deref(), Some("HTTP 500"));
    assert_eq!(dead.lease_until, None);
    assert_eq!(rx.take_requests().len(), 1);
    let report3 = dispatch_due(&nt, &mut st, now2 + 10_000).await.unwrap();
    assert_eq!(report3.claimed, 0);
    assert!(rx.take_requests().is_empty());
    let orphan = emit!(st, pp, None, waiting(PauseKind::Manual), &nt, now);
    let oid2 = st.outbox_for_event(orphan.seq).unwrap()[0].id;
    let empty = NotifyConfig::default();
    assert_eq!(dispatch_due(&empty, &mut st, now).await.unwrap().dead, 1);
    let orphan_row = st.outbox_entry(oid2).unwrap().unwrap();
    assert_eq!(orphan_row.last_error.as_deref(), Some("通道未配置"));
    assert_eq!(orphan_row.attempts, 1);
    assert!((1..=2).contains(&retry_delay_secs(1, 0)));
    assert!((1..=2).contains(&retry_delay_secs(1, i64::MAX)));
    assert!(retry_delay_secs(10, i64::MAX) <= 3600);
    assert!(retry_delay_secs(100, i64::MAX) <= 3600);
    assert!(retry_delay_secs(12, 0) >= 2048);
    let clean = sanitize_error(&format!("line1\r\n\t{}", "x".repeat(1000)));
    assert!(clean.chars().count() <= 240);
    assert!(!clean.chars().any(char::is_control) && !clean.contains('\n'));
    let before = st.latest_event_seq(pp).unwrap();
    rx.push_statuses(&[200]);
    let sent = notify_test(&nt, Some("ops"), now2).await.unwrap();
    assert!(sent.delivered);
    assert_eq!(sent.status, Some(200));
    assert_eq!(sent.channel, "ops");
    assert!(sent.delivery_id.starts_with("test-"));
    assert_eq!(sent.error, None);
    let test_requests = rx.take_requests();
    assert_eq!(test_requests.len(), 1);
    let req = &test_requests[0];
    assert_eq!(req.headers["x-xxt-delivery"], sent.delivery_id);
    assert_eq!(req.headers["x-xxt-event"], sent.event_type);
assert_eq!(req.headers["x-xxt-signature"], hmac_signature(b"whsec_test_secret\n", now2, &sent.delivery_id, &req.body) );
    let test_body: Value = serde_json::from_slice(&req.body).unwrap();
    assert_eq!(test_body["schema_version"], "xxt.webhook/v1");
    assert!(test_body.get("id").is_none() && test_body["profile"].is_i64());
    assert_eq!(st.latest_event_seq(pp).unwrap(), before);
    rx.push_statuses(&[500]);
    let failed = notify_test(&nt, Some("ops"), now2).await.unwrap();
    assert!(!failed.delivered);
    assert_eq!(failed.status, Some(500));
    assert_eq!(failed.error.as_deref(), Some("HTTP 500"));
    assert_eq!(rx.take_requests().len(), 1);
assert_eq!(notify_test(&nt, Some("missing"), now2) .await .unwrap_err() .code(), ErrorCode::InvalidArgs );
    rx.push_statuses(&[500, 200]);
    let retry = emit!(st, pp, None, waiting(PauseKind::Rate), &nt, now);
    let rid2 = st.outbox_for_event(retry.seq).unwrap()[0].id;
    let first = dispatch_due(&nt, &mut st, now).await.unwrap();
    assert_eq!((first.claimed, first.retried), (1, 1));
    let rp = st.outbox_entry(rid2).unwrap().unwrap();
    assert_eq!(rp.attempts, 1);
    assert_eq!(rx.take_requests().len(), 1);
    let second = dispatch_due(&nt, &mut st, rp.next_at).await.unwrap();
    assert_eq!((second.claimed, second.delivered), (1, 1));
    let delivered = st.outbox_entry(rid2).unwrap().unwrap();
    assert_eq!(delivered.attempts, 2);
    assert_eq!(delivered.last_error, None);
    assert_eq!(rx.take_requests().len(), 1);
    rx.push_statuses(&[200]);
    let lease_now = 1_700_000_300i64;
    let lease = emit!(st, pp, None, waiting(PauseKind::Manual), &nt, lease_now);
    let lid = st.outbox_for_event(lease.seq).unwrap()[0].id;
    let claimed = st.claim_outbox(lease_now, 30, 1).unwrap();
    assert_eq!(claimed.len(), 1);
    assert_eq!(claimed[0].id, lid);
    assert_eq!(claimed[0].state, OutboxState::Delivering);
    assert_eq!(claimed[0].attempts, 1);
    let none = dispatch_due(&nt, &mut st, lease_now + 1).await.unwrap();
    assert_eq!(none.claimed, 0);
    let recovered = dispatch_due(&nt, &mut st, lease_now + 31).await.unwrap();
    assert_eq!((recovered.claimed, recovered.delivered), (1, 1));
    let entry = st.outbox_entry(lid).unwrap().unwrap();
    assert_eq!((entry.state, entry.attempts), (OutboxState::Delivered, 2));
    assert_eq!(rx.take_requests().len(), 1);
}
#[tokio::test(flavor = "multi_thread", worker_threads = 2)] #[rustfmt::skip]
async fn background_outbox_dispatcher_delivers_pending_event() {
    let rx = WebhookReceiver::start(&[200]).await;
    let mut env = TestEnv::new("outbox-bg");
    let pp = env.seed_profile("13800000065", "bg");
    env.webhook(&rx.url("/hook"), &[EventType::RunWaiting], 8);
    let handle = env.start().await;
    let nt = env.locations.config.notify.clone();
    let event = emit!(
        env.open_store(),
        pp,
        None,
        waiting(PauseKind::Manual),
        &nt,
        unix_now()
    );
    let oid = env.open_store().outbox_for_event(event.seq).unwrap()[0].id;
    let deadline = std::time::Instant::now() + Duration::from_secs(3);
    while rx.requests.lock().unwrap().is_empty() {
assert!(std::time::Instant::now() < deadline, "serve outbox dispatcher 未在期限内投递" );
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    let deadline2 = std::time::Instant::now() + Duration::from_secs(2);
    let entry = loop {
        let entry = env.open_store().outbox_entry(oid).unwrap().unwrap();
        if entry.state == OutboxState::Delivered || std::time::Instant::now() >= deadline2 {
            break entry;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    };
    assert_eq!(entry.state, OutboxState::Delivered);
    assert_eq!(entry.attempts, 1);
    assert_eq!(entry.last_error, None);
    let requests = rx.take_requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].path, "/hook");
    handle.shutdown_and_wait().await.unwrap();
}
#[tokio::test(flavor = "multi_thread", worker_threads = 2)] #[rustfmt::skip]
async fn worker_supervisor_recovers_runs_and_skips_open_captcha_challenge() {
    let mut env = TestEnv::new("worker-supervisor");
    let rp = env.seed_profile("13800000067", "recover");
    let cp = env.seed_profile("13800000068", "captcha");
    let now = unix_now();
    let stale = env.run(rp, RunKind::Materialize, "stale-run-digest");
    let waiting = env.run(rp, RunKind::Materialize, "waiting-run-digest");
    let captcha = env.run(cp, RunKind::Materialize, "captcha-run-digest");
    let cid = {
        let conn = rusqlite::Connection::open(env.locations.db_file()).unwrap();
        conn.execute(
            "UPDATE runs SET lease_owner = 'dead-worker', lease_until = ?1 WHERE id = ?2",
            rusqlite::params![now - 10, stale.id],
        )
        .unwrap();
        conn.execute(
            "UPDATE runs SET state = 'waiting', waiting_reason = 'window', not_before = ?1,
                              lease_owner = NULL, lease_until = NULL
             WHERE id = ?2",
            rusqlite::params![now - 5, waiting.id],
        )
        .unwrap();
        drop(conn);
        let mut st = env.open_store();
        st.update_run_state(
            &captcha.id,
            StoreRunState::Waiting,
            Some(WaitingReason::Captcha),
            None,
            now,
        )
        .unwrap();
        let secrets = Secrets::load_or_create(env.locations.master_key_file()).unwrap();
        Challenges::new(&mut st, &secrets)
            .create(
                NewChallenge {
                    profile_id: Some(cp),
                    run_id: Some(captcha.id.clone()),
                    purpose: ChallengePurpose::Platform,
                    kind: "image".to_string(),
                    scope: format!("materialize.antispider:{}", captcha.id),
                    payload: ChallengePayload::default(),
                    context: None,
                    expires_at: now + 300,
                },
                now,
            )
            .unwrap()
            .id
    };
    let rk = env.issue_key("worker-read", &[ApiScope::Read], Some(rp));
    let ck = env.issue_key("captcha-read", &[ApiScope::Read], Some(cp));
    let handle = env.start().await;
    let api = Api::new(&handle);
assert_eq!(wait_run_state(&api, &rk, &stale.id, "failed").await, "failed" );
assert_eq!(wait_run_state(&api, &rk, &waiting.id, "failed").await, "failed" );
    tokio::time::sleep(Duration::from_millis(700)).await;
    let body = ok_json!(api.get(&run_path(&captcha.id), &ck), 200);
    assert_eq!(body["state"], "waiting");
    assert_eq!(body["waiting_reason"], "captcha");
    {
        let mut st = env.open_store();
        let secrets = Secrets::load_or_create(env.locations.master_key_file()).unwrap();
        let mut challenges = Challenges::new(&mut st, &secrets);
        challenges.claim(&cid, "solver", unix_now()).unwrap();
        challenges.complete(&cid, "solver", unix_now()).unwrap();
    }
assert_eq!(wait_run_state(&api, &ck, &captcha.id, "failed").await, "failed" );
    handle.shutdown_and_wait().await.unwrap();
}
#[tokio::test(flavor = "multi_thread", worker_threads = 2)] #[rustfmt::skip]
async fn http_events_stream_wait_zero_replays_every_page_without_gaps() {
    let mut env = TestEnv::new("http-events-stream-pages");
    let pp = env.seed_profile("13800000033", "events-pages");
    let handle = env.start().await;
    let api = Api::new(&handle);
    let rb = env.issue_key("read-events-pages", &[ApiScope::Read], Some(pp));
    let nt = env.locations.config.notify.clone();
    let now = unix_now();
    let (all_seqs, matching) = {
        let mut st = env.open_store();
        let (mut all, mut hit) = (Vec::new(), Vec::new());
        for index in 0..150 {
            let run_id = Some(if index % 3 == 0 {
                "run_page"
            } else {
                "run_other"
            });
            let event = emit!(st, pp, run_id, done(), &nt, now);
            all.push(event.seq);
            if run_id == Some("run_page") {
                hit.push(event.seq);
            }
        }
        (all, hit)
    };
    assert_eq!((all_seqs.len(), matching.len()), (150, 50));
    let response = ok!(api.get(&ev("after=0&stream=1&wait=0"), &rb), 200);
assert_eq!(ndjson_seqs(&response.text().await.unwrap()), all_seqs, "wait=0 流式回放应无遗漏无重复" );
    let filtered = ok!(
        api.get(&ev("after=0&run=run_page&stream=1&wait=0"), &rb),
        200
    );
assert_eq!(ndjson_seqs(&filtered.text().await.unwrap()), matching, "run 过滤分页应完整" );
    handle.shutdown_and_wait().await.unwrap();
}
#[tokio::test] #[rustfmt::skip]
async fn raw_body_slow_and_profile_error_precedence() {
    let mut env = TestEnv::new("profile-before-body");
    let pa = env.seed_profile("13800001202", "alpha");
    env.seed_profile("13800001203", "dup-name");
    env.seed_profile("13800001204", "dup-name");
    let rb = env.issue_key("bound", &[ApiScope::Read], Some(pa));
    let ru = env.issue_key("unbound", &[ApiScope::Read], None);
    let au = env.issue_key("act-unbound", &[ApiScope::Act], None);
    let handle = env.start().await;
    let (addr, api) = (handle.addr(), Api::new(&handle));
    let mut stream = tokio::net::TcpStream::connect(addr).await.unwrap();
    let head = format!(
        "POST /v1/commands/course.download HTTP/1.1\r\nHost: {addr}\r\nAuthorization: Bearer {rb}\r\nContent-Type: application/json\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{{"
    );
    stream.write_all(head.as_bytes()).await.unwrap();
    let started = std::time::Instant::now();
    let concurrent = tokio::time::timeout(
        Duration::from_secs(2),
        api.post("/v1/commands/course.download", &rb, &json!({})),
    )
    .await
    .expect("慢 body 不应阻塞其他命令请求");
    assert_eq!(concurrent.status().as_u16(), 400);
    assert!(started.elapsed() < Duration::from_secs(2));
    stream.write_all(b"}").await.unwrap();
    let mut response = Vec::new();
    tokio::time::timeout(Duration::from_secs(2), stream.read_to_end(&mut response))
        .await
        .expect("补全 body 后应完成响应")
        .unwrap();
    let text = String::from_utf8_lossy(&response);
    assert!(text.starts_with("HTTP/1.1 400"), "{text}");
    let path = "/v1/commands/course.download";
    let cases: [(&str, Option<&str>, &str, &str); 3] = [
        (&rb, Some("wrong-name"), "403", "Forbidden"),
        (&ru, Some("missing-name"), "404", "NotFound"),
        (&ru, Some("dup-name"), "409", "AmbiguousTarget"),
    ];
    for (key, profile, status, code) in cases {
        let response = raw_command_response(addr, path, key, profile, 100, b"").await;
        assert!(
            response.starts_with(&format!("HTTP/1.1 {status}")),
            "{response}"
        );
        assert!(response.contains(code), "{response}");
    }
    let oversized_body = vec![b'{'; 1024 * 1024 + 1];
    let oversized = raw_command_response(
        addr,
        path,
        &rb,
        Some("wrong-name"),
        oversized_body.len(),
        &oversized_body,
    )
    .await;
    assert!(oversized.starts_with("HTTP/1.1 403"), "{oversized}");
    assert!(!oversized.contains("InvalidArgs"), "{oversized}");
    let required =
        raw_command_response(addr, "/v1/commands/account.login", &au, None, 100, b"").await;
    assert!(required.starts_with("HTTP/1.1 400"), "{required}");
    assert!(required.contains("ProfileRequired"), "{required}");
    handle.shutdown_and_wait().await.unwrap();
}
