//! 本机二进制级服务化端到端验证：真实 `xxt` 进程、真实回环 HTTP、真实 CLI 与 MCP stdio。
//!
//! 全部运行在独立临时 `XXT_HOME` 与 `127.0.0.1` 随机端口上，不接触真实账号、外网或真实数据目录。

use std::ffi::OsStr;
use std::fs::File;
use std::io::Write;
use std::net::{SocketAddr, TcpListener};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, ExitStatus, Output, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use reqwest::header::{HeaderMap, CONTENT_TYPE};
use reqwest::{Client, Method, StatusCode};
const BAD_REQUEST: StatusCode = StatusCode::BAD_REQUEST;
const FORBIDDEN: StatusCode = StatusCode::FORBIDDEN;
const NOT_FOUND: StatusCode = StatusCode::NOT_FOUND;
const OK: StatusCode = StatusCode::OK;
const PARTIAL_CONTENT: StatusCode = StatusCode::PARTIAL_CONTENT;
const SERVICE_UNAVAILABLE: StatusCode = StatusCode::SERVICE_UNAVAILABLE;
const TOO_MANY_REQUESTS: StatusCode = StatusCode::TOO_MANY_REQUESTS;
const UNAUTHORIZED: StatusCode = StatusCode::UNAUTHORIZED;
const UNPROCESSABLE_ENTITY: StatusCode = StatusCode::UNPROCESSABLE_ENTITY;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

use xxt::kernel::config::{Locations, NotifyConfig};
use xxt::kernel::error::ErrorCode;
use xxt::kernel::events::{append, EventPayload};
use xxt::kernel::store::{schema::SCHEMA_VERSION, NewProfile, Store};
use xxt::kernel::unix_now;
use xxt::serve::RemoteClient;
use xxt_core::contract::v2::events::{EventRecord, RunEventData};
use xxt_core::contract::v2::{EventType, EventsPage};

const EXE: &str = env!("CARGO_BIN_EXE_xxt");
const SERVE_DEFAULT: &str = "[server]\nlisten = \"127.0.0.1:0\"\n";
const TIMEOUT: Duration = Duration::from_secs(10);
const MCP_TIMEOUT: Duration = Duration::from_secs(20);
static NEXT_ID: AtomicU64 = AtomicU64::new(0);

// helpers 采用紧凑排版；断言宏用 `;`/`=>` 分隔，避免 rustfmt 按 60 列拆行。
#[rustfmt::skip] fn next_id() -> String { let seq = NEXT_ID.fetch_add(1, Ordering::SeqCst); format!("{}-{seq}", std::process::id()) }
#[rustfmt::skip] macro_rules! assert_fields { ($value:expr, $($key:literal => $expected:expr),+ $(,)?) => { $(assert_eq!($value[$key], $expected, "{}: {}", $key, $value);)+ }; }
#[rustfmt::skip] macro_rules! eq { ($left:expr; $right:expr $(; $msg:expr)?) => { assert_eq!($left, $right $(, "{}", $msg)?) }; }
#[rustfmt::skip] macro_rules! check { ($cond:expr;) => { assert!($cond) }; ($cond:expr $(; $msg:expr)?) => { assert!($cond $(, "{}", $msg)?) }; }
#[rustfmt::skip] macro_rules! row { ($($item:expr);+ $(;)?) => { ($($item),+) }; }
#[rustfmt::skip] macro_rules! arr { ($($item:expr);+ $(;)?) => { [$($item),+] }; }
#[rustfmt::skip] macro_rules! err { ($out:expr; $code:expr; $exit:expr) => { assert_error(&$out, $code, $exit) }; }
#[rustfmt::skip] macro_rules! get_err { ($api:expr; $path:expr; $key:expr; $status:expr; $code:expr) => {{ let (actual, _, body) = get_full(&$api, $path, $key).await; assert_eq!(actual, $status, "{}: {}", $path, body); assert_envelope(&body, $code); }}; }
#[rustfmt::skip] macro_rules! post_err { ($api:expr; $path:expr; $key:expr; $profile:expr; $status:expr; $code:expr) => {{ let (actual, _, value) = send(&$api, Method::POST, $path, $key, $profile, Some(json!({"dry_run": true}))).await; assert_eq!(actual, $status, "{}: {}", $path, value); assert_envelope(&value, $code); }}; }

#[rustfmt::skip]
struct TempHome { path: PathBuf }

#[rustfmt::skip]
impl TempHome {
    fn new(tag: &str) -> Self {
        let name = format!("xxt-e2e-{tag}-{}", next_id());
        let path = std::env::temp_dir().join(name);
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).expect("创建临时 XXT_HOME 失败");
        Self { path }
    }
    fn command(&self, args: &[impl AsRef<OsStr>]) -> Command {
        let mut cmd = Command::new(EXE);
        cmd.args(args).env("XXT_HOME", &self.path).env_remove("XXT_API_KEY").stdin(Stdio::null());
        cmd
    }
    fn run(&self, args: &[impl AsRef<OsStr>]) -> Output { self.command(args).output().expect("执行 xxt 失败") }
    fn write_str(&self, name: &str, content: &str) -> String {
        let path = self.path.join(name);
        std::fs::write(&path, content).expect("写测试文件失败");
        path.to_string_lossy().to_string()
    }
    fn seed_profile(&self, phone: &str, name: &str) -> i64 {
        let locations = Locations::discover(Some(&self.path), None).expect("数据目录");
        let mut store = Store::open(locations.db_file()).expect("打开测试 Store 失败");
        let profile = NewProfile { phone: phone.to_string(), name: name.to_string(), uid: "uid-binary-e2e".to_string(), fid: "fid-binary-e2e".to_string(), cookie_blob_enc: Vec::new() };
        store.create_profile(profile, unix_now()).expect("写入测试 profile 失败").id
    }
    fn create_key(&self, profile: Option<i64>, label: &str, scope: &str) -> String {
        let mut args: Vec<String> = Vec::new();
        if let Some(id) = profile { args.extend(["--profile".to_string(), id.to_string()]); }
        args.extend(["key", "create", "--label", label, "--scope", scope].map(String::from));
        assert_ok(&self.run(&args))["key"].as_str().expect("key create 缺少明文 key").to_string()
    }
    fn serve_args(&self, config: &str, extra: &[&str]) -> Vec<String> {
        let mut args = vec!["--data-dir".to_string(), self.path.to_string_lossy().to_string(), "--config".to_string(), config.to_string(), "serve".to_string()];
        args.extend(extra.iter().map(|arg| arg.to_string()));
        args
    }
    fn start_serve(&self, config: &str, extra: &[&str]) -> (ServeProcess, Value, String) {
        let args = self.serve_args(config, extra);
        let mut serve = ServeProcess::spawn(self, &args);
        let ready = serve.ready(Duration::from_secs(20));
        let base = ServeProcess::base_url(&ready);
        (serve, ready, base)
    }
    fn start_default_serve(&self, extra: &[&str]) -> (ServeProcess, Value, String) {
        let config = self.write_str("serve.toml", SERVE_DEFAULT);
        self.start_serve(&config, extra)
    }
}

#[rustfmt::skip] impl Drop for TempHome { fn drop(&mut self) { let _ = std::fs::remove_dir_all(&self.path); } }

#[rustfmt::skip] fn read_text(path: &Path) -> String { std::fs::read_to_string(path).unwrap_or_default() }
#[rustfmt::skip] fn header<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> { headers.get(name).and_then(|value| value.to_str().ok()) }

#[rustfmt::skip]
fn stdout_json(output: &Output) -> Value {
    let text = String::from_utf8_lossy(&output.stdout);
    let trimmed = text.trim();
    check!(!trimmed.is_empty(); format!("stdout 为空：{}", output.status));
    eq!(trimmed.lines().count(); 1; format!("stdout 需要单个 JSON：{trimmed}"));
    serde_json::from_str(trimmed).unwrap_or_else(|err| panic!("stdout 非法 JSON：{err}；{trimmed}"))
}

#[rustfmt::skip] fn assert_ok(output: &Output) -> Value { check!(output.status.success(); format!("命令失败：{}", output.status)); stdout_json(output) }
#[rustfmt::skip] fn assert_envelope(value: &Value, code: &str) { assert_fields!(value, "schema_version" => "xxt.error/v1", "ok" => false); eq!(value["error"]["code"]; code; value); check!(value["error"]["message"].as_str().is_some_and(|m| !m.is_empty()); value); }
#[rustfmt::skip] fn assert_error(output: &Output, code: &str, exit: i32) -> Value { eq!(output.status.code(); Some(exit); format!("退出码不符：{}", output.status)); let value = stdout_json(output); assert_envelope(&value, code); value }
#[rustfmt::skip] fn assert_msg(value: &Value, needles: &[&str]) { let message = value["error"]["message"].as_str().unwrap_or_default(); for needle in needles { check!(message.contains(needle); format!("缺少 {needle}：{value}")); } }

#[rustfmt::skip]
struct ServeProcess { child: Child, stdout_path: PathBuf, stderr_path: PathBuf }

#[rustfmt::skip]
impl ServeProcess {
    fn spawn(home: &TempHome, args: &[impl AsRef<OsStr>]) -> Self {
        let id = next_id();
        let stdout_path = home.path.join(format!("serve-{id}.stdout"));
        let stderr_path = home.path.join(format!("serve-{id}.stderr"));
        let stdout = File::create(&stdout_path).expect("创建 serve stdout 失败");
        let stderr = File::create(&stderr_path).expect("创建 serve stderr 失败");
        let mut cmd = home.command(args);
        cmd.stdout(Stdio::from(stdout)).stderr(Stdio::from(stderr));
        Self { child: cmd.spawn().expect("启动 xxt serve 失败"), stdout_path, stderr_path }
    }
    fn ready(&mut self, timeout: Duration) -> Value {
        let deadline = Instant::now() + timeout;
        loop {
            let text = read_text(&self.stdout_path);
            if let Some(line) = text.lines().map(str::trim).find(|line| !line.is_empty()) { return serde_json::from_str(line).expect("ready JSON"); }
            if let Ok(Some(status)) = self.child.try_wait() { panic!("serve 未就绪即退出（{status}）：{}", read_text(&self.stderr_path)); }
            check!(Instant::now() < deadline; format!("等待 serve 就绪超时：{}", read_text(&self.stderr_path)));
            thread::sleep(Duration::from_millis(20));
        }
    }
    fn base_url(ready: &Value) -> String {
        assert_fields!(ready, "schema_version" => "xxt.serve/v1", "ok" => true);
        let addr_text = ready["addr"].as_str().expect("ready.addr");
        let addr: SocketAddr = addr_text.parse().expect("addr 解析失败");
        check!(addr.ip().is_loopback(); format!("serve 只应监听回环：{addr}"));
        let base = ready["base_url"].as_str().expect("ready.base_url").to_string();
        eq!(base; format!("http://{addr}"));
        base
    }
    fn kill(&mut self) { let _ = self.child.kill(); let _ = self.child.wait(); }
}

#[rustfmt::skip] impl Drop for ServeProcess { fn drop(&mut self) { self.kill(); } }

#[rustfmt::skip]
fn http_client() -> Client {
    #[allow(deprecated)]
    let _ = rustls::crypto::ring::default_provider().install_default();
    let builder = Client::builder().no_proxy();
    builder.timeout(TIMEOUT).build().expect("构建 HTTP 客户端失败")
}

#[rustfmt::skip] struct Api { client: Client, base: String }
#[rustfmt::skip] fn make_api(base: &str) -> Api { Api { client: http_client(), base: base.to_string() } }
#[rustfmt::skip] impl Api { fn url(&self, path: &str) -> String { format!("{}{}", self.base, path) } }

#[rustfmt::skip]
async fn send(api: &Api, method: Method, path: &str, key: Option<&str>, profile: Option<&str>, body: Option<Value>) -> (StatusCode, HeaderMap, Value) {
    let mut builder = api.client.request(method, api.url(path));
    if let Some(key) = key { builder = builder.bearer_auth(key); }
    if let Some(profile) = profile { builder = builder.header("x-xxt-profile", profile); }
    if let Some(body) = body {
        let bytes = serde_json::to_vec(&body).expect("序列化请求体失败");
        builder = builder.header(CONTENT_TYPE, "application/json").body(bytes);
    }
    let response = builder.send().await.expect("HTTP 请求失败");
    let status = response.status();
    let headers = response.headers().clone();
    let value = serde_json::from_str(&response.text().await.expect("读取 HTTP 响应失败")).expect("响应不是 JSON");
    (status, headers, value)
}

#[rustfmt::skip] async fn get_full(api: &Api, path: &str, key: Option<&str>) -> (StatusCode, HeaderMap, Value) { send(api, Method::GET, path, key, None, None).await }
#[rustfmt::skip] async fn get(api: &Api, path: &str, key: Option<&str>) -> (StatusCode, Value) { let (status, _, body) = get_full(api, path, key).await; (status, body) }
#[rustfmt::skip] async fn post(api: &Api, path: &str, key: &str, body: Value) -> (StatusCode, Value) { let (status, _, value) = send(api, Method::POST, path, Some(key), None, Some(body)).await; (status, value) }
#[rustfmt::skip] async fn get_raw(api: &Api, path: &str, key: Option<&str>) -> reqwest::Response { let mut builder = api.client.get(api.url(path)); if let Some(key) = key { builder = builder.bearer_auth(key); } builder.send().await.expect("HTTP GET 失败") }
#[rustfmt::skip] async fn put_blob(api: &Api, path: &str, key: &str, body: &[u8]) -> reqwest::Response { api.client.put(api.url(path)).bearer_auth(key).body(body.to_vec()).send().await.expect("PUT blob 失败") }
#[rustfmt::skip] async fn expect_ok(api: &Api, path: &str, expected: Value) -> HeaderMap { let (status, headers, body) = get_full(api, path, None).await; eq!(status; OK; format!("{path}: {body}")); eq!(body; expected; format!("{path}: {body}")); headers }
#[rustfmt::skip] async fn manifest_commands(api: &Api, key: &str, expected: usize) -> Value { let (status, manifest) = get(api, "/v1/manifest", Some(key)).await; eq!(status; OK; manifest); eq!(toolbox_manifest_commands(&manifest).len(); expected; manifest); manifest }
#[rustfmt::skip] async fn response_json(response: reqwest::Response) -> Value { let text = response.text().await.expect("读取 HTTP 响应失败"); serde_json::from_str(&text).unwrap_or_else(|err| panic!("响应非法 JSON：{err}；{text}")) }
#[rustfmt::skip] async fn get_text_on(client: Client, url: String, key: String) -> (StatusCode, String) { let response = client.get(url).bearer_auth(key).send().await.expect("流请求失败"); (response.status(), response.text().await.expect("读取流响应失败")) }
#[rustfmt::skip] fn parse_stream_records(text: &str) -> Vec<EventRecord> { text.lines().filter(|line| !line.trim().is_empty()).map(|line| serde_json::from_str(line).expect("NDJSON 非法")).collect() }
#[rustfmt::skip] fn append_run_done(home: &TempHome, profile_id: i64, run_id: Option<&str>) -> i64 { let locations = Locations::discover(Some(&home.path), None).expect("数据目录"); let mut store = Store::open(locations.db_file()).expect("打开测试 Store 失败"); let payload = EventPayload::RunDone(RunEventData::default()); let notify = NotifyConfig::default(); append(&mut store, profile_id, run_id, &payload, &notify, unix_now()).expect("写入测试事件失败").seq }
#[rustfmt::skip] fn toolbox_manifest_commands(value: &Value) -> &Vec<Value> { eq!(value["schema_version"]; "xxt.manifest/v1"; value); value["commands"].as_array().expect("manifest.commands") }
#[rustfmt::skip] fn seqs(events: &[EventRecord]) -> Vec<i64> { events.iter().map(|event| event.seq).collect() }
#[rustfmt::skip] fn hex_sha(bytes: &[u8]) -> String { Sha256::digest(bytes).iter().map(|byte| format!("{byte:02x}")).collect() }

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn binary_serve_http_surface_auth_scopes_errors_and_events() {
    let home = TempHome::new("http");
    let profile_id = home.seed_profile("13800000001", "二进制测试用户");
    let first_event = append_run_done(&home, profile_id, Some("seed-run"));
    let read_key = home.create_key(Some(profile_id), "read-bound", "read");
    let read_act_key = home.create_key(Some(profile_id), "read-act-bound", "read,act");
    let unbound_key = home.create_key(None, "read-act-unbound", "read,act");
    let admin_key = home.create_key(None, "admin-only", "admin");
    let rb = read_key.as_str();
    let rab = read_act_key.as_str();
    let rau = unbound_key.as_str();
    let (mut serve, ready, base) = home.start_default_serve(&[]);
    assert_fields!(ready, "metrics" => true);
    let api = make_api(&base);

    let h = expect_ok(&api, "/healthz", json!({"ok": true, "status": "ok"})).await;
    check!(h.contains_key("x-xxt-request-id"););
    let h = expect_ok(&api, "/readyz", json!({"ok": true, "ready": true})).await;
    check!(h.contains_key("x-xxt-request-id"););

    let metrics = get_raw(&api, "/metrics", None).await;
    eq!(metrics.status(); OK);
    let h = metrics.headers();
    eq!(header(h, "content-type"); Some("text/plain; version=0.0.4; charset=utf-8"));
    eq!(header(h, "cache-control"); Some("no-store"));
    check!(h.contains_key("x-xxt-request-id"););
    let metrics_text = metrics.text().await.expect("读取 metrics 失败");
    for needle in ["xxt_ready 1", "xxt_requests_total", "xxt_commands_total"] {
        check!(metrics_text.contains(needle); format!("{needle}: {metrics_text}"));
    }

    get_err!(api; "/v1/manifest"; None; UNAUTHORIZED; "Auth");
    get_err!(api; "/v1/manifest"; Some("xxt_not_a_real_key"); UNAUTHORIZED; "Auth");
    let read_manifest = manifest_commands(&api, rb, 19).await;
    let commands = toolbox_manifest_commands(&read_manifest);
    check!(commands.iter().any(|c| c["id"] == "course.download") && !commands.iter().any(|c| c["id"] == "temp.clean" || c["id"] == "homework.submit"););
    manifest_commands(&api, rab, 30).await;
    let admin_manifest = manifest_commands(&api, &admin_key, 0).await;
    check!(toolbox_manifest_commands(&admin_manifest).is_empty(); "admin 不隐含 read/act");

    let (status, schema) = get(&api, "/v1/schema/temp.clean", Some(rab)).await;
    eq!(status; OK);
    assert_fields!(schema, "schema_version" => "xxt.schema/v1", "id" => "temp.clean");

    let other = (profile_id + 100).to_string();
    let op = other.as_str();
    let get_cases = [
        row!("/v1/schema/__no_such_command"; rb; NOT_FOUND; "UnknownCommand"),
        row!("/v1/schema/temp.clean"; rb; FORBIDDEN; "Forbidden"),
        row!("/nope"; rab; NOT_FOUND; "NotFound"),
        row!("/v1/commands/temp.clean"; rab; BAD_REQUEST; "Usage"),
        row!("/v1/runs/no-such-run"; rb; NOT_FOUND; "NotFound"),
        row!("/v1/runs/no-such-run"; rau; BAD_REQUEST; "ProfileRequired"),
        row!("/v1/events?wait=0"; rau; BAD_REQUEST; "ProfileRequired"),
        row!("/v1/events?after=-1&wait=0"; rb; BAD_REQUEST; "InvalidArgs"),
    ];
    for &(path, key, status, code) in &get_cases {
        get_err!(api; path; Some(key); status; code);
    }
    let post_cases = [
        row!("/v1/manifest"; rab; None; BAD_REQUEST; "Usage"),
        row!("/v1/commands/temp.clean"; rb; None; FORBIDDEN; "Forbidden"),
        row!("/v1/commands/temp.clean"; rau; None; BAD_REQUEST; "ProfileRequired"),
        row!("/v1/commands/temp.clean"; rab; Some(op); FORBIDDEN; "Forbidden"),
    ];
    for &(path, key, profile, status, code) in &post_cases {
        post_err!(api; path; Some(key); profile; status; code);
    }

    let req_body = json!({"dry_run": true});
    let (status, result) = post(&api, "/v1/commands/temp.clean", rab, req_body).await;
    eq!(status; OK);
    assert_fields!(result, "schema_version" => "xxt.result/v1", "ok" => true, "command" => "temp.clean");
    check!(result["data"]["would_delete"].is_boolean(); result);

    let req = api
        .client
        .post(api.url("/v1/commands/temp.clean"))
        .bearer_auth(rab)
        .header(CONTENT_TYPE, "application/json");
    let malformed = req.body("{").send().await.expect("发送非法 JSON 失败");
    eq!(malformed.status(); BAD_REQUEST);
    assert_envelope(&response_json(malformed).await, "InvalidArgs");

    let (status, page) = get(&api, "/v1/events?after=0&wait=0", Some(rb)).await;
    eq!(status; OK);
    let page: EventsPage = serde_json::from_value(page).expect("解析 EventsPage 失败");
    eq!(serde_json::to_value(page.schema_version).unwrap(); "xxt.events/v1");
    eq!(seqs(&page.events); vec![first_event]);
    eq!(page.next_cursor; first_event);
    let replay = get_raw(&api, "/v1/events?after=0&stream=1&wait=0", Some(rb)).await;
    eq!(replay.status(); OK);
    let h = replay.headers();
    eq!(header(h, "content-type"); Some("application/x-ndjson"));
    eq!(header(h, "cache-control"); Some("no-cache"));
    eq!(header(h, "x-accel-buffering"); Some("no"));
    check!(h.contains_key("x-xxt-request-id"););
    let replay_text = replay.text().await.expect("读取 NDJSON 回放失败");
    let replay_records = parse_stream_records(&replay_text);
    eq!(seqs(&replay_records); vec![first_event]);
    eq!(replay_records[0].event_type; EventType::RunDone);

    let url = format!("{base}/v1/events?after={first_event}&wait=3");
    let task = tokio::spawn(get_text_on(api.client.clone(), url, read_key.clone()));
    tokio::time::sleep(Duration::from_millis(200)).await;
    let second_event = append_run_done(&home, profile_id, Some("poll-run"));
    let waited = tokio::time::timeout(Duration::from_secs(6), task).await;
    let (status, text) = waited.expect("长轮询超时").expect("长轮询任务失败");
    eq!(status; OK);
    let page: EventsPage = serde_json::from_str(&text).expect("解析长轮询页失败");
    eq!(seqs(&page.events); vec![second_event]);
    eq!(page.events[0].run_id.as_deref(); Some("poll-run"));
    eq!(page.next_cursor; second_event);

    let url = format!("{base}/v1/events?after={second_event}&stream=1&wait=1");
    let task = tokio::spawn(get_text_on(api.client.clone(), url, read_key));
    tokio::time::sleep(Duration::from_millis(200)).await;
    let third_event = append_run_done(&home, profile_id, Some("stream-run"));
    let waited = tokio::time::timeout(Duration::from_secs(6), task).await;
    let (status, text) = waited.expect("实时流超时").expect("实时流任务失败");
    eq!(status; OK);
    let records = parse_stream_records(&text);
    eq!(seqs(&records); vec![third_event]);
    eq!(records[0].event_type; EventType::RunDone);
    eq!(records[0].run_id.as_deref(); Some("stream-run"));
    serve.kill();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn binary_serve_blobs_and_remote_client_against_real_process() {
    let home = TempHome::new("blobs");
    let profile_id = home.seed_profile("13800000002", "Blob 用户");
    let read_key = home.create_key(Some(profile_id), "blob-read", "read");
    let read_act_key = home.create_key(Some(profile_id), "blob-ract", "read,act");
    let (mut serve, _ready, base) = home.start_default_serve(&[]);
    let api = make_api(&base);
    let unique = next_id();
    let mut payload = format!("xxt binary serve blob payload {unique}").into_bytes();
    payload.extend_from_slice(&[0, 1, 2]);
    let sha = hex_sha(&payload);
    let blob_path = format!("/v1/blobs/{sha}");

    let response = put_blob(&api, &blob_path, &read_key, &payload).await;
    eq!(response.status(); FORBIDDEN);
    assert_envelope(&response_json(response).await, "Forbidden");
    for (reused, label) in [(false, "PUT blob"), (true, "重复 PUT blob")] {
        let response = put_blob(&api, &blob_path, &read_act_key, &payload).await;
        eq!(response.status(); OK; label);
        let body = response_json(response).await;
        assert_fields!(body, "schema_version" => "xxt.blob/v1", "sha256" => sha, "bytes" => payload.len(), "reused" => reused);
        check!(body["mime"].is_string(); body);
    }

    let response = get_raw(&api, &blob_path, Some(&read_key)).await;
    eq!(response.status(); OK);
    let h = response.headers();
    eq!(header(h, "accept-ranges"); Some("bytes"));
    let etag = format!("\"{sha}\"");
    eq!(header(h, "etag"); Some(etag.as_str()));
    let blob = response.bytes().await.expect("读取 blob 失败");
    eq!(blob.as_ref(); payload.as_slice());

    let req = api
        .client
        .get(api.url(&blob_path))
        .bearer_auth(&read_key)
        .header("range", "bytes=0-4");
    let response = req.send().await.expect("Range GET blob 失败");
    eq!(response.status(); PARTIAL_CONTENT);
    let content_range = format!("bytes 0-4/{}", payload.len());
    eq!(header(response.headers(), "content-range"); Some(content_range.as_str()));
    let range = response.bytes().await.expect("读取 Range 失败");
    eq!(range.as_ref(); &payload[..5]);

    let missing = format!("/v1/blobs/{}", "0".repeat(64));
    get_err!(api; &missing; Some(&read_key); NOT_FOUND; "NotFound");
    get_err!(api; "/v1/blobs/not-a-sha"; Some(&read_key); BAD_REQUEST; "InvalidArgs");
    let response = put_blob(&api, &blob_path, &read_act_key, b"different payload").await;
    eq!(response.status(); UNPROCESSABLE_ENTITY);
    assert_envelope(&response_json(response).await, "BlobDigestMismatch");

    let remote = RemoteClient::new(base.clone(), read_act_key, None).expect("构造 RemoteClient");
    let client_payload = format!("remote blob {unique}").into_bytes();
    let client_sha = hex_sha(&client_payload);
    let put = remote
        .put_blob(&client_sha, &client_payload)
        .await
        .expect("RemoteClient put_blob 失败");
    eq!(put.sha256; client_sha);
    eq!(put.bytes; client_payload.len() as u64);
    check!(!put.reused;);

    let dest = home.path.join("downloaded.bin");
    let written = remote
        .get_blob_limited(&client_sha, &dest, 1024)
        .await
        .expect("RemoteClient get_blob_limited 失败");
    eq!(written; client_payload.len() as u64);
    eq!(std::fs::read(&dest).expect("读取下载文件失败"); client_payload);

    let bad = RemoteClient::new(base, "xxt_invalid_client_key", None).expect("构造错误 key 客户端");
    let err = bad.manifest().await.expect_err("错误 key 应失败");
    eq!(err.code(); ErrorCode::Auth);

    serve.kill();
    let root = xxt::kernel::temp::TempRoot::new();
    let assets = root.asset_scope_dir(Some(profile_id)).expect("资产目录");
    for entry in std::fs::read_dir(&assets).into_iter().flatten().flatten() {
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if name.starts_with(&sha) || name.starts_with(&client_sha) {
            let _ = std::fs::remove_file(entry.path());
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn binary_remote_cli_against_real_serve_restores_errors_and_exit_codes() {
    let home = TempHome::new("remote-cli");
    let profile_id = home.seed_profile("13800000003", "远程 CLI 用户");
    let bound_key = home.create_key(Some(profile_id), "cli-bound", "read,act");
    let unbound_key = home.create_key(None, "cli-unbound", "read,act");
    let read_key = home.create_key(Some(profile_id), "cli-read", "read");
    let bound_file = home.write_str("bound.key", &bound_key);
    let unbound_file = home.write_str("unbound.key", &unbound_key);
    let read_file = home.write_str("read.key", &read_key);
    let bad_file = home.write_str("bad.key", "xxt_invalid_cli_key");
    let (mut serve, _ready, base) = home.start_default_serve(&[]);

    let remote = |key_file: &str, extra: &[&str]| -> Output {
        let mut args = vec!["--server", base.as_str(), "--key-file", key_file];
        args.extend_from_slice(extra);
        home.run(&args)
    };
    let manifest = assert_ok(&remote(&bound_file, &["manifest"]));
    eq!(toolbox_manifest_commands(&manifest).len(); 30);
    let schema = assert_ok(&remote(&bound_file, &["schema", "temp.clean"]));
    assert_fields!(schema, "schema_version" => "xxt.schema/v1", "id" => "temp.clean");
    let cleaned = assert_ok(&remote(&bound_file, &["temp", "clean", "--dry-run"]));
    assert_fields!(cleaned, "schema_version" => "xxt.result/v1", "ok" => true);
    check!(cleaned["data"]["would_delete"].is_boolean(); cleaned);
    let captchas = assert_ok(&remote(&bound_file, &["captcha", "pending"]));
    assert_fields!(captchas, "schema_version" => "xxt.challenge-list/v1", "challenges" => json!([]));
    let events = assert_ok(&remote(&bound_file, &["events", "wait", "--timeout", "0"]));
    assert_fields!(events, "schema_version" => "xxt.events/v1", "events" => json!([]));
    let runs = assert_ok(&remote(&bound_file, &["run", "status"]));
    assert_fields!(runs, "schema_version" => "xxt.run-list/v1", "runs" => json!([]));

    err!(remote(&bound_file, &["run", "status", "missing-run"]); "NotFound"; 2);
    err!(remote(&bound_file, &["schema", "__no_such_command"]); "UnknownCommand"; 2);
    err!(remote(&unbound_file, &["events", "wait", "--timeout", "0"]); "ProfileRequired"; 2);
    err!(remote(&unbound_file, &["temp", "clean", "--dry-run"]); "ProfileRequired"; 2);
    let forbidden = err!(remote(&read_file, &["temp", "clean", "--dry-run"]); "Forbidden"; 3);
    assert_msg(&forbidden, &["temp.clean"]);
    err!(remote(&bad_file, &["manifest"]); "Auth"; 3);

    let conflicting = (profile_id + 100).to_string();
    let args = arr!("--profile"; conflicting.as_str(); "events"; "wait"; "--timeout"; "0");
    err!(remote(&bound_file, &args); "Forbidden"; 3);

    let insecure_args =
        arr!("--server"; "http://example.com"; "--key-file"; &bound_file; "manifest");
    let insecure = err!(home.run(&insecure_args); "ConfigInvalid"; 2);
    assert_msg(&insecure, &["allow-insecure"]);
    serve.kill();
}

#[rustfmt::skip]
struct McpSession { child: Child, stdin: Option<ChildStdin>, stdout_path: PathBuf, stderr_path: PathBuf, received: Vec<Value> }

#[rustfmt::skip]
impl McpSession {
    fn start(home: &TempHome, args: &[&str]) -> Self {
        let id = next_id();
        let stdout_path = home.path.join(format!("mcp-{id}.stdout"));
        let stderr_path = home.path.join(format!("mcp-{id}.stderr"));
        let stdout = File::create(&stdout_path).expect("创建 mcp stdout 失败");
        let stderr = File::create(&stderr_path).expect("创建 mcp stderr 失败");
        let mut cmd = home.command(args);
        cmd.stdin(Stdio::piped()).stdout(Stdio::from(stdout)).stderr(Stdio::from(stderr));
        let mut child = cmd.spawn().expect("启动 xxt mcp 失败");
        Self { stdin: Some(child.stdin.take().expect("stdin pipe")), child, stdout_path, stderr_path, received: Vec::new() }
    }
    fn send_line(&mut self, line: &str) {
        let stdin = self.stdin.as_mut().expect("MCP stdin 已关闭");
        writeln!(stdin, "{line}").expect("写 MCP stdin 失败");
        stdin.flush().expect("刷新 MCP stdin 失败");
    }
    fn send_json(&mut self, value: &Value) { self.send_line(&value.to_string()); }
    fn read_available(&mut self) {
        let text = read_text(&self.stdout_path);
        let complete = &text[..text.rfind('\n').map_or(0, |idx| idx + 1)];
        for line in complete.lines().skip(self.received.len()) {
            let value: Value = serde_json::from_str(line).expect("MCP 行非法");
            eq!(value["jsonrpc"]; "2.0"; format!("不是 JSON-RPC 2.0：{value}"));
            self.received.push(value);
        }
    }
    fn wait_ids(&mut self, ids: &[i64]) {
        let deadline = Instant::now() + MCP_TIMEOUT;
        loop {
            self.read_available();
            if ids.iter().all(|id| self.received.iter().any(|v| v["id"] == json!(*id))) { break; }
            check!(Instant::now() < deadline; format!("等待 MCP 响应超时：{:?}", self.received));
            thread::sleep(Duration::from_millis(10));
        }
    }
    fn finish(mut self, timeout: Duration) -> (ExitStatus, Vec<Value>, String) {
        drop(self.stdin.take());
        let deadline = Instant::now() + timeout;
        let status = loop {
            match self.child.try_wait().expect("等待 xxt mcp 退出失败") {
                Some(status) => break status,
                None if Instant::now() >= deadline => { let _ = self.child.kill(); let _ = self.child.wait(); panic!("等待 xxt mcp 退出超时：{}", read_text(&self.stderr_path)); }
                None => thread::sleep(Duration::from_millis(10)),
            }
        };
        self.read_available();
        let received = std::mem::take(&mut self.received);
        (status, received, read_text(&self.stderr_path))
    }
}

#[rustfmt::skip] impl Drop for McpSession { fn drop(&mut self) { let _ = self.child.kill(); let _ = self.child.wait(); } }

#[rustfmt::skip] fn rpc_request(id: i64, method: &str, params: Value) -> Value { json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}) }
#[rustfmt::skip] fn init_request() -> Value { rpc_request(1, "initialize", json!({"protocolVersion": "2025-06-18"})) }
#[rustfmt::skip] macro_rules! tool_call_request { ($id:expr; $name:expr; $arguments:expr) => {{ let arguments: Value = $arguments; rpc_request($id, "tools/call", json!({"name": $name, "arguments": arguments})) }}; }
#[rustfmt::skip] fn by_id(values: &[Value], id: i64) -> &Value { values.iter().find(|v| v["id"] == json!(id)).unwrap_or_else(|| panic!("找不到 id={id}：{values:?}")) }

#[rustfmt::skip]
fn tool_payload(response: &Value) -> (bool, Value) {
    let result = &response["result"];
    check!(result["isError"].is_boolean(); format!("tools/call 缺少 isError：{response}"));
    let content = result["content"].as_array().expect("tools/call content");
    eq!(content[0]["type"]; "text"; response);
    let text = content[0]["text"].as_str().expect("tools/call text");
    let payload: Value = serde_json::from_str(text).expect("tool text 非法");
    (result["isError"] == json!(true), payload)
}

#[rustfmt::skip] fn tool_names(response: &Value) -> Vec<String> { response["result"]["tools"].as_array().expect("缺少 tools").iter().map(|tool| tool["name"].as_str().expect("tool.name").to_string()).collect() }

#[rustfmt::skip]
fn finish_ok(mcp: McpSession, expected_lines: usize) -> Vec<Value> {
    let (status, values, stderr) = mcp.finish(MCP_TIMEOUT);
    check!(status.success(); format!("mcp 应正常退出：{status} {stderr}"));
    eq!(values.len(); expected_lines; format!("响应行数不符：{values:?}"));
    check!(!stderr.contains("\"jsonrpc\""); format!("stderr 出现协议 JSON：{stderr}"));
    values
}

#[rustfmt::skip]
fn mcp_remote(home: &TempHome, base: &str, key_file: &str, requests: &[Value]) -> Vec<Value> {
    let args = ["--server", base, "--key-file", key_file, "mcp"];
    let mut mcp = McpSession::start(home, &args);
    for request in requests { mcp.send_json(request); }
    let ids: Vec<i64> = requests.iter().filter_map(|r| r["id"].as_i64()).collect();
    mcp.wait_ids(&ids);
    finish_ok(mcp, requests.len())
}

#[rustfmt::skip] macro_rules! mcp_remote { ($home:ident; $base:ident; $key_file:ident; $($req:expr),+ $(,)?) => { mcp_remote(&$home, &$base, &$key_file, &[$($req),+]) }; }

#[test]
fn binary_mcp_local_and_remote_against_real_serve() {
    let local_home = TempHome::new("mcp-local");
    let mut mcp = McpSession::start(&local_home, &["mcp"]);
    mcp.send_json(&init_request());
    mcp.send_json(&json!({"jsonrpc": "2.0", "method": "notifications/initialized"}));
    mcp.wait_ids(&[1]);
    mcp.send_json(&rpc_request(2, "tools/list", json!({})));
    mcp.wait_ids(&[2]);
    mcp.send_json(&tool_call_request!(3; "xxt_temp_clean"; json!({"dry_run": true})));
    mcp.send_json(&tool_call_request!(4; "xxt_manifest"; json!({})));
    mcp.send_line("{not valid json");
    mcp.send_json(&tool_call_request!(5; "xxt_no_such_tool"; json!({})));
    mcp.wait_ids(&[1, 2, 3, 4, 5]);
    let values = finish_ok(mcp, 6);

    let init = by_id(&values, 1);
    eq!(init["result"]["protocolVersion"]; "2025-06-18");
    eq!(init["result"]["serverInfo"]["name"]; "xxt");
    let names = tool_names(by_id(&values, 2));
    eq!(names.len(); 30);
    check!(names.iter().all(|name| name.starts_with("xxt_")) && names.iter().any(|name| name == "xxt_temp_clean") && names.iter().any(|name| name == "xxt_manifest"););
    let (is_error, cleaned) = tool_payload(by_id(&values, 3));
    check!(!is_error;);
    assert_fields!(cleaned, "schema_version" => "xxt.result/v1", "ok" => true);
    check!(cleaned["data"]["would_delete"].is_boolean(); cleaned);
    let (is_error, manifest) = tool_payload(by_id(&values, 4));
    check!(!is_error;);
    eq!(toolbox_manifest_commands(&manifest).len(); 30);
    let unknown = by_id(&values, 5);
    eq!(unknown["error"]["code"]; -32602; unknown);
    assert_msg(unknown, &["Unknown tool: xxt_no_such_tool"]);
    let parse_error = values
        .iter()
        .find(|v| v["error"]["code"] == json!(-32700))
        .expect("缺少 -32700");
    eq!(parse_error["id"]; Value::Null; parse_error);

    let home = TempHome::new("mcp-remote");
    let profile_id = home.seed_profile("13800000004", "MCP 远程用户");
    let bound_key = home.create_key(Some(profile_id), "mcp-bound", "read,act");
    let read_key = home.create_key(Some(profile_id), "mcp-read", "read");
    let unbound_key = home.create_key(None, "mcp-unbound", "read,act");
    let bound_file = home.write_str("bound.key", &bound_key);
    let read_file = home.write_str("read.key", &read_key);
    let unbound_file = home.write_str("unbound.key", &unbound_key);
    let (mut serve, _ready, base) = home.start_default_serve(&[]);

    let values = mcp_remote!(home; base; bound_file; init_request(), rpc_request(2, "tools/list", json!({})), tool_call_request!(3; "xxt_manifest"; json!({})), tool_call_request!(4; "xxt_temp_clean"; json!({"dry_run": true})));
    eq!(tool_names(by_id(&values, 2)).len(); 30);
    let (is_error, manifest) = tool_payload(by_id(&values, 3));
    check!(!is_error;);
    eq!(toolbox_manifest_commands(&manifest).len(); 30);
    let (is_error, cleaned) = tool_payload(by_id(&values, 4));
    check!(!is_error;);
    assert_fields!(cleaned, "schema_version" => "xxt.result/v1", "ok" => true);

    let values = mcp_remote!(home; base; read_file; rpc_request(1, "tools/list", json!({})), tool_call_request!(2; "xxt_temp_clean"; json!({"dry_run": true})));
    let names = tool_names(by_id(&values, 1));
    eq!(names.len(); 19; format!("{names:?}"));
    check!(!names.iter().any(|name| name == "xxt_temp_clean"););
    let response = by_id(&values, 2);
    eq!(response["error"]["code"]; -32602; response);
    assert_msg(response, &["Unknown tool: xxt_temp_clean"]);

    let values = mcp_remote!(home; base; unbound_file; init_request(), tool_call_request!(2; "xxt_temp_clean"; json!({"dry_run": true})));
    let (is_error, envelope) = tool_payload(by_id(&values, 2));
    check!(is_error; format!("缺少 profile 应返回 isError=true：{envelope}"));
    assert_envelope(&envelope, "ProfileRequired");
    serve.kill();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn binary_serve_rate_limit_per_key_and_metrics() {
    let home = TempHome::new("rate");
    let key_a = home.create_key(None, "rate-a", "read");
    let key_b = home.create_key(None, "rate-b", "read");
    let config = home.write_str(
        "serve.toml",
        &format!("{SERVE_DEFAULT}[limits]\napi_rate_per_min = 2\n"),
    );
    let (mut serve, _ready, base) = home.start_serve(&config, &[]);
    let api = make_api(&base);

    for attempt in 0..2 {
        let (status, headers, body) = get_full(&api, "/v1/manifest", Some(&key_a)).await;
        eq!(status; OK; format!("第 {attempt} 次应放行：{body}"));
        check!(headers.contains_key("x-xxt-request-id"););
    }
    let (status, headers, body) = get_full(&api, "/v1/manifest", Some(&key_a)).await;
    eq!(status; TOO_MANY_REQUESTS);
    assert_envelope(&body, "RateLimited");
    eq!(body["error"]["retryable"]; true; body);
    let retry = header(&headers, "retry-after").expect("429 缺少 Retry-After");
    let retry_after: u32 = retry.parse().expect("Retry-After 非数字");
    check!(retry_after >= 1; format!("Retry-After 至少 1 秒：{retry_after}"));
    check!(headers.contains_key("x-xxt-request-id"););

    let (status, body) = get(&api, "/v1/manifest", Some(&key_b)).await;
    eq!(status; OK; body);
    get_err!(api; "/v1/manifest"; Some(&key_a); TOO_MANY_REQUESTS; "RateLimited");
    let metrics_text = get_raw(&api, "/metrics", None)
        .await
        .text()
        .await
        .expect("读取 metrics 失败");
    check!(metrics_text.contains("xxt_rate_limited_total 2"); metrics_text);
    check!(metrics_text.contains("xxt_requests_total"); metrics_text);
    serve.kill();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn binary_serve_startup_failures_readyz_metrics_off_and_lock_cleanup() {
    let run_serve = |home: &TempHome, config: &str| home.run(&home.serve_args(config, &[]));

    let bad_home = TempHome::new("bad-config");
    let bad_config = bad_home.write_str("bad.toml", "[server]\nlisten = \"nope\"\n");
    let bad = err!(run_serve(&bad_home, &bad_config); "ConfigInvalid"; 2);
    assert_msg(&bad, &["server.listen"]);

    let nl_home = TempHome::new("non-loopback");
    let nl_config = nl_home.write_str("serve.toml", "[server]\nlisten = \"0.0.0.0:0\"\n");
    let refused = err!(run_serve(&nl_home, &nl_config); "ConfigInvalid"; 2);
    assert_msg(&refused, &["allow-insecure"]);

    let args =
        arr!("--profile"; "999999"; "key"; "create"; "--label"; "missing"; "--scope"; "read");
    let missing = err!(bad_home.run(&args); "NotFound"; 2);
    eq!(missing["schema_version"]; "xxt.error/v1");

    let port_home = TempHome::new("port-taken");
    let listener = TcpListener::bind("127.0.0.1:0").expect("占用测试端口失败");
    let port = listener.local_addr().expect("读取端口失败").port();
    let port_text = port.to_string();
    let port_body = format!("[server]\nlisten = \"127.0.0.1:{port}\"\n");
    let port_config = port_home.write_str("serve.toml", &port_body);
    let bind_failed = err!(run_serve(&port_home, &port_config); "Internal"; 1);
    assert_msg(&bind_failed, &["监听", port_text.as_str()]);
    drop(listener);
    let (mut port_serve, ready, _base) = port_home.start_serve(&port_config, &[]);
    check!(ready["addr"].as_str().is_some_and(|addr| addr.ends_with(&port_text)););
    port_serve.kill();

    let home = TempHome::new("main");
    let _profile_id = home.seed_profile("13800000005", "主实例用户");
    let config = home.write_str("serve.toml", SERVE_DEFAULT);
    let serve_args = home.serve_args(&config, &[]);
    let (mut serve, _ready, base) = home.start_serve(&config, &[]);
    let conflict = err!(home.run(&serve_args); "Conflict"; 6);
    assert_msg(&conflict, &["已有另一个"]);
    check!(conflict["error"]["details"]["lock_file"].is_string(); format!("缺少 lock_file：{conflict}"));

    let api = make_api(&base);
    let conn = rusqlite::Connection::open(home.path.join("xxt.db")).expect("打开测试 DB 失败");
    conn.busy_timeout(Duration::from_secs(5))
        .expect("busy_timeout 失败");
    conn.pragma_update(None, "user_version", 0)
        .expect("破坏 schema 版本失败");
    let (status, _, readyz) = get_full(&api, "/readyz", None).await;
    eq!(status; SERVICE_UNAVAILABLE);
    eq!(readyz; json!({"ok": false, "ready": false}));
    expect_ok(&api, "/healthz", json!({"ok": true, "status": "ok"})).await;

    conn.pragma_update(None, "user_version", SCHEMA_VERSION)
        .expect("恢复 schema 版本失败");
    drop(conn);
    let (status, _, readyz) = get_full(&api, "/readyz", None).await;
    eq!(status; OK);
    eq!(readyz; json!({"ok": true, "ready": true}));
    serve.kill();

    let (mut restarted, _ready, _base) = home.start_serve(&config, &[]);
    restarted.kill();

    let off_home = TempHome::new("metrics-off");
    let off_config = off_home.write_str("serve.toml", SERVE_DEFAULT);
    let (mut off_serve, off_ready, off_base) =
        off_home.start_serve(&off_config, &["--metrics", "off"]);
    assert_fields!(off_ready, "metrics" => false);
    let off_api = make_api(&off_base);
    get_err!(off_api; "/metrics"; None; NOT_FOUND; "NotFound");
    expect_ok(&off_api, "/healthz", json!({"ok": true, "status": "ok"})).await;
    off_serve.kill();
}
