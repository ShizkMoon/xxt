//! 本机二进制级服务化端到端验证：真实 `xxt` 进程、真实回环 HTTP、真实 CLI 与 MCP stdio。
//!
//! 全部运行在独立临时 `XXT_HOME` 与 `127.0.0.1` 随机端口上，不接触真实账号、外网或真实数据目录。

use std::fs::File;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpListener};
use std::path::PathBuf;
use std::process::{Child, ChildStdin, Command, ExitStatus, Output, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use reqwest::header::{CONTENT_RANGE, CONTENT_TYPE};
use reqwest::{Client, Method, StatusCode};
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
const HTTP_TIMEOUT: Duration = Duration::from_secs(10);
const MCP_TIMEOUT: Duration = Duration::from_secs(10);
static NEXT_HOME: AtomicU64 = AtomicU64::new(0);
static NEXT_LOG: AtomicU64 = AtomicU64::new(0);

struct TempHome {
    path: PathBuf,
}

impl TempHome {
    fn new(tag: &str) -> Self {
        let path = std::env::temp_dir().join(format!(
            "xxt-binary-e2e-{}-{}-{}",
            std::process::id(),
            tag,
            NEXT_HOME.fetch_add(1, Ordering::SeqCst)
        ));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).expect("创建临时 XXT_HOME 失败");
        Self { path }
    }

    fn path_str(&self) -> String {
        self.path.to_string_lossy().to_string()
    }

    fn command(&self, args: &[&str]) -> Command {
        let mut command = Command::new(EXE);
        command
            .args(args)
            .env("XXT_HOME", &self.path)
            .env_remove("XXT_API_KEY")
            .stdin(Stdio::null());
        command
    }

    fn run(&self, args: &[&str]) -> Output {
        self.command(args).output().expect("执行 xxt 失败")
    }

    fn write_file(&self, name: &str, content: &[u8]) -> PathBuf {
        let path = self.path.join(name);
        std::fs::write(&path, content).expect("写测试文件失败");
        path
    }

    fn write_config(&self, name: &str, content: &str) -> String {
        self.write_file(name, content.as_bytes())
            .to_string_lossy()
            .to_string()
    }

    fn seed_profile(&self, phone: &str, name: &str) -> i64 {
        let locations = Locations::discover(Some(&self.path), None).expect("解析测试数据目录失败");
        let mut store = Store::open(locations.db_file()).expect("打开测试 Store 失败");
        store
            .create_profile(
                NewProfile {
                    phone: phone.to_string(),
                    name: name.to_string(),
                    uid: "uid-binary-e2e".to_string(),
                    fid: "fid-binary-e2e".to_string(),
                    cookie_blob_enc: Vec::new(),
                },
                unix_now(),
            )
            .expect("写入测试 profile 失败")
            .id
    }

    fn create_key(&self, profile: Option<i64>, label: &str, scope: &str) -> String {
        let profile_text = profile.map(|id| id.to_string());
        let mut args = Vec::new();
        if let Some(text) = profile_text.as_deref() {
            args.push("--profile");
            args.push(text);
        }
        args.extend(["key", "create", "--label", label, "--scope", scope]);
        let value = assert_ok(&self.run(&args));
        value["key"]
            .as_str()
            .unwrap_or_else(|| panic!("key create 缺少明文 key：{value}"))
            .to_string()
    }

    fn db_path(&self) -> PathBuf {
        self.path.join("xxt.db")
    }
}

impl Drop for TempHome {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

fn stdout_json(output: &Output) -> Value {
    let text = String::from_utf8_lossy(&output.stdout);
    let trimmed = text.trim();
    assert!(
        !trimmed.is_empty(),
        "stdout 为空；exit={:?} stderr={}",
        output.status.code(),
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        trimmed.lines().count(),
        1,
        "stdout 必须只有一个 JSON 对象：{trimmed}"
    );
    serde_json::from_str(trimmed)
        .unwrap_or_else(|err| panic!("stdout 不是合法 JSON：{err}；原文：{trimmed}"))
}

fn parse_single_json(text: &str) -> Value {
    let trimmed = text.trim();
    assert!(!trimmed.is_empty(), "JSON 输出为空");
    assert_eq!(
        trimmed.lines().count(),
        1,
        "输出必须只有一个 JSON 对象：{trimmed}"
    );
    serde_json::from_str(trimmed)
        .unwrap_or_else(|err| panic!("输出不是合法 JSON：{err}；原文：{trimmed}"))
}

fn assert_ok(output: &Output) -> Value {
    assert_eq!(
        output.status.code(),
        Some(0),
        "命令失败；stdout={} stderr={}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    stdout_json(output)
}

fn assert_error(output: &Output, expected_code: &str, expected_exit: i32) -> Value {
    assert_eq!(
        output.status.code(),
        Some(expected_exit),
        "退出码不符；stdout={} stderr={}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let value = stdout_json(output);
    assert_eq!(value["schema_version"], "xxt.error/v1", "{value}");
    assert_eq!(value["ok"], false, "{value}");
    assert_eq!(value["error"]["code"], expected_code, "{value}");
    assert!(value["error"]["message"]
        .as_str()
        .is_some_and(|message| !message.is_empty()));
    value
}

fn assert_envelope(value: &Value, code: &str) {
    assert_eq!(value["schema_version"], "xxt.error/v1", "{value}");
    assert_eq!(value["ok"], false, "{value}");
    assert_eq!(value["error"]["code"], code, "{value}");
    assert!(value["error"]["message"]
        .as_str()
        .is_some_and(|message| !message.is_empty()));
}

struct ServeProcess {
    child: Child,
    stdout_path: PathBuf,
    stderr_path: PathBuf,
    stopped: bool,
}

impl ServeProcess {
    fn spawn(home: &TempHome, args: &[&str]) -> Self {
        let log_id = NEXT_LOG.fetch_add(1, Ordering::SeqCst);
        let stdout_path = home.path.join(format!("serve-{log_id}.stdout"));
        let stderr_path = home.path.join(format!("serve-{log_id}.stderr"));
        let stdout = File::create(&stdout_path).expect("创建 serve stdout 文件失败");
        let stderr = File::create(&stderr_path).expect("创建 serve stderr 文件失败");
        let child = home
            .command(args)
            .stdout(Stdio::from(stdout))
            .stderr(Stdio::from(stderr))
            .spawn()
            .expect("启动 xxt serve 失败");
        Self {
            child,
            stdout_path,
            stderr_path,
            stopped: false,
        }
    }

    fn stdout_text(&self) -> String {
        std::fs::read_to_string(&self.stdout_path).unwrap_or_default()
    }

    fn stderr_text(&self) -> String {
        std::fs::read_to_string(&self.stderr_path).unwrap_or_default()
    }

    fn ready(&mut self, timeout: Duration) -> Value {
        let deadline = Instant::now() + timeout;
        loop {
            if let Some(line) = self
                .stdout_text()
                .lines()
                .map(str::trim)
                .find(|line| !line.is_empty())
            {
                return parse_single_json(line);
            }
            if let Ok(Some(status)) = self.child.try_wait() {
                self.stopped = true;
                panic!(
                    "serve 未输出就绪对象即退出（{status}）；stderr={}",
                    self.stderr_text()
                );
            }
            if Instant::now() >= deadline {
                panic!("等待 serve 就绪对象超时；stderr={}", self.stderr_text());
            }
            thread::sleep(Duration::from_millis(20));
        }
    }

    fn base_url(ready: &Value) -> String {
        assert_eq!(ready["schema_version"], "xxt.serve/v1", "{ready}");
        assert_eq!(ready["ok"], true, "{ready}");
        let addr: SocketAddr = ready["addr"]
            .as_str()
            .expect("ready.addr")
            .parse()
            .expect("ready.addr 应是 socket 地址");
        assert!(addr.ip().is_loopback(), "serve 必须只监听回环：{addr}");
        let base_url = ready["base_url"]
            .as_str()
            .expect("ready.base_url")
            .to_string();
        assert_eq!(base_url, format!("http://{addr}"));
        base_url
    }

    fn kill(&mut self) {
        if self.stopped {
            return;
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
        self.stopped = true;
    }
}

impl Drop for ServeProcess {
    fn drop(&mut self) {
        self.kill();
    }
}

fn start_ready(home: &TempHome, args: &[&str]) -> (ServeProcess, Value, String) {
    let mut serve = ServeProcess::spawn(home, args);
    let ready = serve.ready(Duration::from_secs(20));
    let base = ServeProcess::base_url(&ready);
    (serve, ready, base)
}

fn http_client() -> Client {
    #[allow(deprecated)]
    let _ = rustls::crypto::ring::default_provider().install_default();
    Client::builder()
        .no_proxy()
        .timeout(HTTP_TIMEOUT)
        .build()
        .expect("构建测试 HTTP 客户端失败")
}

fn request_builder(
    client: &Client,
    method: Method,
    url: &str,
    key: Option<&str>,
    profile: Option<&str>,
) -> reqwest::RequestBuilder {
    let mut builder = client.request(method, url);
    if let Some(key) = key {
        builder = builder.bearer_auth(key);
    }
    if let Some(profile) = profile {
        builder = builder.header("x-xxt-profile", profile);
    }
    builder
}

async fn send_json(
    client: &Client,
    method: Method,
    url: &str,
    key: Option<&str>,
    profile: Option<&str>,
    body: Option<Value>,
) -> (StatusCode, reqwest::header::HeaderMap, Value) {
    let builder = request_builder(client, method, url, key, profile);
    let builder = match body {
        Some(body) => builder
            .header(CONTENT_TYPE, "application/json")
            .body(serde_json::to_vec(&body).expect("序列化请求体失败")),
        None => builder,
    };
    let response = builder.send().await.expect("HTTP 请求失败");
    let status = response.status();
    let headers = response.headers().clone();
    let text = response.text().await.expect("读取 HTTP 响应失败");
    let value: Value = serde_json::from_str(&text)
        .unwrap_or_else(|err| panic!("响应不是合法 JSON：{err}；status={status}；body={text}"));
    (status, headers, value)
}

async fn response_json(response: reqwest::Response) -> Value {
    let status = response.status();
    let text = response.text().await.expect("读取 HTTP 响应失败");
    serde_json::from_str(&text)
        .unwrap_or_else(|err| panic!("响应不是合法 JSON：{err}；status={status}；body={text}"))
}

fn parse_stream_records(text: &str) -> Vec<EventRecord> {
    text.lines()
        .filter(|line| !line.trim().is_empty())
        .map(|line| {
            serde_json::from_str(line)
                .unwrap_or_else(|err| panic!("NDJSON 行无法解析：{err}；原文：{line}"))
        })
        .collect()
}

fn append_run_done(home: &TempHome, profile_id: i64, run_id: Option<&str>) -> i64 {
    let locations = Locations::discover(Some(&home.path), None).expect("解析测试数据目录失败");
    let mut store = Store::open(locations.db_file()).expect("打开测试 Store 失败");
    append(
        &mut store,
        profile_id,
        run_id,
        &EventPayload::RunDone(RunEventData::default()),
        &NotifyConfig::default(),
        unix_now(),
    )
    .expect("写入测试事件失败")
    .seq
}

fn toolbox_manifest_commands(value: &Value) -> &Vec<Value> {
    assert_eq!(value["schema_version"], "xxt.manifest/v1", "{value}");
    value["commands"]
        .as_array()
        .unwrap_or_else(|| panic!("manifest 缺少 commands 数组：{value}"))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn binary_serve_http_surface_auth_scopes_errors_and_events() {
    let home = TempHome::new("http");
    let profile_id = home.seed_profile("13800000001", "二进制测试用户");
    let first_event = append_run_done(&home, profile_id, Some("seed-run"));

    let read_bound = home.create_key(Some(profile_id), "read-bound", "read");
    let read_act_bound = home.create_key(Some(profile_id), "read-act-bound", "read,act");
    let read_act_unbound = home.create_key(None, "read-act-unbound", "read,act");
    let admin_only = home.create_key(None, "admin-only", "admin");

    let config = home.write_config("serve.toml", "[server]\nlisten = \"127.0.0.1:0\"\n");
    let args = ["--data-dir", &home.path_str(), "--config", &config, "serve"];
    let (mut serve, ready, base) = start_ready(&home, &args);
    assert_eq!(ready["metrics"], true, "{ready}");
    let client = http_client();

    let (status, headers, health) = send_json(
        &client,
        Method::GET,
        &format!("{base}/healthz"),
        None,
        None,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(health, json!({"ok": true, "status": "ok"}));
    assert!(
        headers.get("x-xxt-request-id").is_some(),
        "healthz 响应应带 x-xxt-request-id"
    );

    let (status, headers, readyz) = send_json(
        &client,
        Method::GET,
        &format!("{base}/readyz"),
        None,
        None,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(readyz, json!({"ok": true, "ready": true}));
    assert!(headers.get("x-xxt-request-id").is_some());

    let metrics = client
        .get(format!("{base}/metrics"))
        .send()
        .await
        .expect("GET /metrics 失败");
    assert_eq!(metrics.status(), StatusCode::OK);
    assert_eq!(
        metrics
            .headers()
            .get(CONTENT_TYPE)
            .and_then(|value| value.to_str().ok()),
        Some("text/plain; version=0.0.4; charset=utf-8")
    );
    assert_eq!(
        metrics
            .headers()
            .get("cache-control")
            .and_then(|value| value.to_str().ok()),
        Some("no-store")
    );
    assert!(metrics.headers().get("x-xxt-request-id").is_some());
    let metrics_text = metrics.text().await.expect("读取 metrics 失败");
    assert!(metrics_text.contains("xxt_ready 1"), "{metrics_text}");
    assert!(
        metrics_text.contains("xxt_requests_total"),
        "{metrics_text}"
    );
    assert!(
        metrics_text.contains("xxt_commands_total"),
        "{metrics_text}"
    );

    // 无 key / 错 key -> 401 Auth。
    let (status, _, body) = send_json(
        &client,
        Method::GET,
        &format!("{base}/v1/manifest"),
        None,
        None,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert_envelope(&body, "Auth");

    let (status, _, body) = send_json(
        &client,
        Method::GET,
        &format!("{base}/v1/manifest"),
        Some("xxt_not_a_real_key"),
        None,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert_envelope(&body, "Auth");

    // manifest 按 scope 精确过滤：read=19、read,act=30、admin=0。
    let (status, _, manifest) = send_json(
        &client,
        Method::GET,
        &format!("{base}/v1/manifest"),
        Some(&read_bound),
        None,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let read_commands = toolbox_manifest_commands(&manifest);
    assert_eq!(read_commands.len(), 19, "{manifest}");
    assert!(read_commands.iter().any(|c| c["id"] == "course.download"));
    assert!(!read_commands.iter().any(|c| c["id"] == "temp.clean"));
    assert!(!read_commands.iter().any(|c| c["id"] == "homework.submit"));

    let (status, _, manifest) = send_json(
        &client,
        Method::GET,
        &format!("{base}/v1/manifest"),
        Some(&read_act_bound),
        None,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(toolbox_manifest_commands(&manifest).len(), 30);

    let (status, _, manifest) = send_json(
        &client,
        Method::GET,
        &format!("{base}/v1/manifest"),
        Some(&admin_only),
        None,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(
        toolbox_manifest_commands(&manifest).is_empty(),
        "admin scope 不隐含包含 read/act 命令：{manifest}"
    );

    // schema：未知 id -> 404 UnknownCommand；缺 scope -> 403；有 scope -> 200。
    let (status, _, body) = send_json(
        &client,
        Method::GET,
        &format!("{base}/v1/schema/__no_such_command"),
        Some(&read_bound),
        None,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_envelope(&body, "UnknownCommand");

    let (status, _, body) = send_json(
        &client,
        Method::GET,
        &format!("{base}/v1/schema/temp.clean"),
        Some(&read_bound),
        None,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_envelope(&body, "Forbidden");

    let (status, _, schema) = send_json(
        &client,
        Method::GET,
        &format!("{base}/v1/schema/temp.clean"),
        Some(&read_act_bound),
        None,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(schema["schema_version"], "xxt.schema/v1", "{schema}");
    assert_eq!(schema["id"], "temp.clean", "{schema}");

    // 未知路径 / 方法错误。
    let (status, _, body) = send_json(
        &client,
        Method::GET,
        &format!("{base}/nope"),
        Some(&read_act_bound),
        None,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_envelope(&body, "NotFound");

    let (status, _, body) = send_json(
        &client,
        Method::GET,
        &format!("{base}/v1/commands/temp.clean"),
        Some(&read_act_bound),
        None,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_envelope(&body, "Usage");

    let (status, _, body) = send_json(
        &client,
        Method::POST,
        &format!("{base}/v1/manifest"),
        Some(&read_act_bound),
        None,
        Some(json!({})),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_envelope(&body, "Usage");

    // 命令 scope 与 profile 校验。
    let (status, _, body) = send_json(
        &client,
        Method::POST,
        &format!("{base}/v1/commands/temp.clean"),
        Some(&read_bound),
        None,
        Some(json!({"dry_run": true})),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_envelope(&body, "Forbidden");

    let (status, _, body) = send_json(
        &client,
        Method::POST,
        &format!("{base}/v1/commands/temp.clean"),
        Some(&read_act_unbound),
        None,
        Some(json!({"dry_run": true})),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_envelope(&body, "ProfileRequired");

    let other_profile = (profile_id + 100).to_string();
    let (status, _, body) = send_json(
        &client,
        Method::POST,
        &format!("{base}/v1/commands/temp.clean"),
        Some(&read_act_bound),
        Some(&other_profile),
        Some(json!({"dry_run": true})),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_envelope(&body, "Forbidden");

    let (status, _, result) = send_json(
        &client,
        Method::POST,
        &format!("{base}/v1/commands/temp.clean"),
        Some(&read_act_bound),
        None,
        Some(json!({"dry_run": true})),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(result["schema_version"], "xxt.result/v1", "{result}");
    assert_eq!(result["ok"], true, "{result}");
    assert_eq!(result["command"], "temp.clean", "{result}");
    assert!(result["data"]["would_delete"].is_boolean(), "{result}");

    let malformed = client
        .post(format!("{base}/v1/commands/temp.clean"))
        .bearer_auth(&read_act_bound)
        .header(CONTENT_TYPE, "application/json")
        .body("{")
        .send()
        .await
        .expect("发送非法 JSON 失败");
    assert_eq!(malformed.status(), StatusCode::BAD_REQUEST);
    let malformed_text = malformed.text().await.expect("读取非法 JSON 响应失败");
    let malformed_json: Value = serde_json::from_str(&malformed_text).expect("错误信封 JSON");
    assert_envelope(&malformed_json, "InvalidArgs");

    // run status：找不到 run -> 404 NotFound；缺 profile -> 400 ProfileRequired。
    let (status, _, body) = send_json(
        &client,
        Method::GET,
        &format!("{base}/v1/runs/no-such-run"),
        Some(&read_bound),
        None,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_envelope(&body, "NotFound");

    let (status, _, body) = send_json(
        &client,
        Method::GET,
        &format!("{base}/v1/runs/no-such-run"),
        Some(&read_act_unbound),
        None,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_envelope(&body, "ProfileRequired");

    // events：profile 校验、参数校验、回放、NDJSON 回放、真实长轮询与实时流。
    let (status, _, body) = send_json(
        &client,
        Method::GET,
        &format!("{base}/v1/events?wait=0"),
        Some(&read_act_unbound),
        None,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_envelope(&body, "ProfileRequired");

    let (status, _, body) = send_json(
        &client,
        Method::GET,
        &format!("{base}/v1/events?after=-1&wait=0"),
        Some(&read_bound),
        None,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_envelope(&body, "InvalidArgs");

    let (status, _, page) = send_json(
        &client,
        Method::GET,
        &format!("{base}/v1/events?after=0&wait=0"),
        Some(&read_bound),
        None,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let page: EventsPage = serde_json::from_value(page).expect("解析 EventsPage 失败");
    assert_eq!(
        serde_json::to_value(page.schema_version).unwrap(),
        "xxt.events/v1"
    );
    assert_eq!(
        page.events
            .iter()
            .map(|event| event.seq)
            .collect::<Vec<_>>(),
        vec![first_event]
    );
    assert_eq!(page.next_cursor, first_event);

    let replay = client
        .get(format!("{base}/v1/events?after=0&stream=1&wait=0"))
        .bearer_auth(&read_bound)
        .send()
        .await
        .expect("GET /v1/events stream 失败");
    assert_eq!(replay.status(), StatusCode::OK);
    assert_eq!(
        replay
            .headers()
            .get(CONTENT_TYPE)
            .and_then(|value| value.to_str().ok()),
        Some("application/x-ndjson")
    );
    assert_eq!(
        replay
            .headers()
            .get("cache-control")
            .and_then(|value| value.to_str().ok()),
        Some("no-cache")
    );
    assert_eq!(
        replay
            .headers()
            .get("x-accel-buffering")
            .and_then(|value| value.to_str().ok()),
        Some("no")
    );
    assert!(replay.headers().get("x-xxt-request-id").is_some());
    let replay_text = replay.text().await.expect("读取 NDJSON 回放失败");
    let replay_records = parse_stream_records(&replay_text);
    assert_eq!(
        replay_records
            .iter()
            .map(|record| record.seq)
            .collect::<Vec<_>>(),
        vec![first_event]
    );
    assert_eq!(replay_records[0].event_type, EventType::RunDone);

    // 真实长轮询：先发起 HTTP 请求，再由测试进程从外部追加事件，等到轮询返回。
    let long_url = format!("{base}/v1/events?after={first_event}&wait=3");
    let long_client = client.clone();
    let long_key = read_bound.clone();
    let long_task = tokio::spawn(async move {
        let response = long_client
            .get(long_url)
            .bearer_auth(long_key)
            .send()
            .await
            .expect("长轮询请求失败");
        let status = response.status();
        let text = response.text().await.expect("读取长轮询响应失败");
        (status, text)
    });
    tokio::time::sleep(Duration::from_millis(200)).await;
    let second_event = append_run_done(&home, profile_id, Some("poll-run"));
    let (status, text) = tokio::time::timeout(Duration::from_secs(6), long_task)
        .await
        .expect("长轮询等待超时")
        .expect("长轮询任务 join 失败");
    assert_eq!(status, StatusCode::OK);
    let page: EventsPage = serde_json::from_str(&text).expect("解析长轮询 EventsPage 失败");
    assert_eq!(
        page.events
            .iter()
            .map(|event| event.seq)
            .collect::<Vec<_>>(),
        vec![second_event]
    );
    assert_eq!(page.events[0].run_id.as_deref(), Some("poll-run"));
    assert_eq!(page.next_cursor, second_event);

    // 实时 NDJSON：监听流期间追加事件，逐行收到后到 wait 截止断流。
    let stream_url = format!("{base}/v1/events?after={second_event}&stream=1&wait=1");
    let stream_client = client.clone();
    let stream_key = read_bound.clone();
    let stream_task = tokio::spawn(async move {
        let response = stream_client
            .get(stream_url)
            .bearer_auth(stream_key)
            .send()
            .await
            .expect("实时流请求失败");
        let status = response.status();
        let text = response.text().await.expect("读取实时流响应失败");
        (status, text)
    });
    tokio::time::sleep(Duration::from_millis(200)).await;
    let third_event = append_run_done(&home, profile_id, Some("stream-run"));
    let (status, text) = tokio::time::timeout(Duration::from_secs(6), stream_task)
        .await
        .expect("实时流等待超时")
        .expect("实时流任务 join 失败");
    assert_eq!(status, StatusCode::OK);
    let records = parse_stream_records(&text);
    assert_eq!(
        records.iter().map(|record| record.seq).collect::<Vec<_>>(),
        vec![third_event]
    );
    assert_eq!(records[0].event_type, EventType::RunDone);
    assert_eq!(records[0].run_id.as_deref(), Some("stream-run"));

    serve.kill();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn binary_serve_blobs_and_remote_client_against_real_process() {
    let home = TempHome::new("blobs");
    let profile_id = home.seed_profile("13800000002", "Blob 用户");
    let read_bound = home.create_key(Some(profile_id), "blob-read", "read");
    let read_act_bound = home.create_key(Some(profile_id), "blob-ract", "read,act");

    let config = home.write_config("serve.toml", "[server]\nlisten = \"127.0.0.1:0\"\n");
    let args = ["--data-dir", &home.path_str(), "--config", &config, "serve"];
    let (mut serve, _ready, base) = start_ready(&home, &args);
    let client = http_client();

    let unique = format!(
        "{}-{}",
        std::process::id(),
        NEXT_LOG.fetch_add(1, Ordering::SeqCst)
    );
    let mut payload = format!("xxt binary serve blob payload {unique}").into_bytes();
    payload.extend_from_slice(&[0, 1, 2]);
    let sha = hex_sha(&payload);
    let blob_url = format!("{base}/v1/blobs/{sha}");

    let response = client
        .put(&blob_url)
        .bearer_auth(&read_bound)
        .body(payload.to_vec())
        .send()
        .await
        .expect("read key PUT blob 失败");
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    let body = response_json(response).await;
    assert_envelope(&body, "Forbidden");

    let response = client
        .put(&blob_url)
        .bearer_auth(&read_act_bound)
        .body(payload.to_vec())
        .send()
        .await
        .expect("PUT blob 失败");
    assert_eq!(response.status(), StatusCode::OK);
    let body = response_json(response).await;
    assert_eq!(body["schema_version"], "xxt.blob/v1", "{body}");
    assert_eq!(body["sha256"], sha, "{body}");
    assert_eq!(body["bytes"], payload.len(), "{body}");
    assert_eq!(body["reused"], false, "{body}");
    assert!(body["mime"].is_string(), "{body}");

    let response = client
        .put(&blob_url)
        .bearer_auth(&read_act_bound)
        .body(payload.to_vec())
        .send()
        .await
        .expect("重复 PUT blob 失败");
    assert_eq!(response.status(), StatusCode::OK);
    let body = response_json(response).await;
    assert_eq!(body["reused"], true, "{body}");

    let response = client
        .get(&blob_url)
        .bearer_auth(&read_bound)
        .send()
        .await
        .expect("GET blob 失败");
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        response
            .headers()
            .get("accept-ranges")
            .and_then(|value| value.to_str().ok()),
        Some("bytes")
    );
    assert_eq!(
        response
            .headers()
            .get("etag")
            .and_then(|value| value.to_str().ok()),
        Some(format!("\"{sha}\"").as_str())
    );
    let downloaded = response.bytes().await.expect("读取 blob 失败");
    assert_eq!(downloaded.as_ref(), payload.as_slice());

    let response = client
        .get(&blob_url)
        .bearer_auth(&read_bound)
        .header("range", "bytes=0-4")
        .send()
        .await
        .expect("Range GET blob 失败");
    assert_eq!(response.status(), StatusCode::PARTIAL_CONTENT);
    assert_eq!(
        response
            .headers()
            .get(CONTENT_RANGE)
            .and_then(|value| value.to_str().ok()),
        Some(format!("bytes 0-4/{}", payload.len()).as_str())
    );
    let partial = response.bytes().await.expect("读取 Range blob 失败");
    assert_eq!(partial.as_ref(), &payload[..5]);

    let missing_sha = "0".repeat(64);
    let (status, _, body) = send_json(
        &client,
        Method::GET,
        &format!("{base}/v1/blobs/{missing_sha}"),
        Some(&read_bound),
        None,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_envelope(&body, "NotFound");

    let (status, _, body) = send_json(
        &client,
        Method::GET,
        &format!("{base}/v1/blobs/not-a-sha"),
        Some(&read_bound),
        None,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_envelope(&body, "InvalidArgs");

    let wrong_bytes = b"different payload";
    let response = client
        .put(format!("{base}/v1/blobs/{sha}"))
        .bearer_auth(&read_act_bound)
        .body(wrong_bytes.to_vec())
        .send()
        .await
        .expect("PUT 错 sha blob 失败");
    assert_eq!(response.status(), StatusCode::UNPROCESSABLE_ENTITY);
    let body = response_json(response).await;
    assert_envelope(&body, "BlobDigestMismatch");

    // RemoteClient 流式对真实 serve：上传、下载、鉴权错误还原。
    let remote =
        RemoteClient::new(base.clone(), read_act_bound.clone(), None).expect("构造 RemoteClient");
    let client_payload =
        format!("remote-client blob bytes for real serve process {unique}").into_bytes();
    let client_sha = hex_sha(&client_payload);
    let put = remote
        .put_blob(&client_sha, &client_payload)
        .await
        .expect("RemoteClient put_blob 失败");
    assert_eq!(put.sha256, client_sha);
    assert_eq!(put.bytes, client_payload.len() as u64);
    assert!(!put.reused);

    let dest = home.path.join("downloaded.bin");
    let written = remote
        .get_blob_limited(&client_sha, &dest, 1024)
        .await
        .expect("RemoteClient get_blob_limited 失败");
    assert_eq!(written, client_payload.len() as u64);
    assert_eq!(
        std::fs::read(&dest).expect("读取下载文件失败"),
        client_payload
    );

    let bad = RemoteClient::new(base.clone(), "xxt_invalid_client_key", None)
        .expect("构造错误 key 客户端");
    let err = bad.manifest().await.expect_err("错误 key 应失败");
    assert_eq!(err.code(), ErrorCode::Auth);

    serve.kill();
    // TempRoot 固定使用系统临时目录，清理本用例按 profile 写入的两个唯一 blob。
    let assets = xxt::kernel::temp::TempRoot::new()
        .asset_scope_dir(Some(profile_id))
        .expect("解析临时资产目录失败");
    if let Ok(entries) = std::fs::read_dir(&assets) {
        for entry in entries.flatten() {
            let name = entry.file_name();
            let name = name.to_string_lossy();
            if name.starts_with(&sha) || name.starts_with(&client_sha) {
                let _ = std::fs::remove_file(entry.path());
            }
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn binary_remote_cli_against_real_serve_restores_errors_and_exit_codes() {
    let home = TempHome::new("remote-cli");
    let profile_id = home.seed_profile("13800000003", "远程 CLI 用户");
    let bound = home.create_key(Some(profile_id), "cli-bound", "read,act");
    let unbound = home.create_key(None, "cli-unbound", "read,act");
    let read_only = home.create_key(Some(profile_id), "cli-read", "read");
    let bound_file = home
        .write_file("bound.key", bound.as_bytes())
        .to_string_lossy()
        .to_string();
    let unbound_file = home
        .write_file("unbound.key", unbound.as_bytes())
        .to_string_lossy()
        .to_string();
    let read_file = home
        .write_file("read.key", read_only.as_bytes())
        .to_string_lossy()
        .to_string();
    let bad_file = home
        .write_file("bad.key", b"xxt_invalid_cli_key")
        .to_string_lossy()
        .to_string();

    let config = home.write_config("serve.toml", "[server]\nlisten = \"127.0.0.1:0\"\n");
    let args = ["--data-dir", &home.path_str(), "--config", &config, "serve"];
    let (mut serve, _ready, base) = start_ready(&home, &args);

    let remote = |key_file: &str, extra: &[&str]| -> Output {
        let mut args = vec!["--server", base.as_str(), "--key-file", key_file];
        args.extend_from_slice(extra);
        home.run(&args)
    };

    let manifest = assert_ok(&remote(&bound_file, &["manifest"]));
    assert_eq!(toolbox_manifest_commands(&manifest).len(), 30);

    let schema = assert_ok(&remote(&bound_file, &["schema", "temp.clean"]));
    assert_eq!(schema["schema_version"], "xxt.schema/v1", "{schema}");
    assert_eq!(schema["id"], "temp.clean", "{schema}");

    let cleaned = assert_ok(&remote(&bound_file, &["temp", "clean", "--dry-run"]));
    assert_eq!(cleaned["schema_version"], "xxt.result/v1", "{cleaned}");
    assert_eq!(cleaned["ok"], true, "{cleaned}");
    assert!(cleaned["data"]["would_delete"].is_boolean(), "{cleaned}");

    let captchas = assert_ok(&remote(&bound_file, &["captcha", "pending"]));
    assert_eq!(
        captchas["schema_version"], "xxt.challenge-list/v1",
        "{captchas}"
    );
    assert_eq!(captchas["challenges"], json!([]), "{captchas}");

    let events = assert_ok(&remote(&bound_file, &["events", "wait", "--timeout", "0"]));
    assert_eq!(events["schema_version"], "xxt.events/v1", "{events}");
    assert_eq!(events["events"], json!([]), "{events}");

    let runs = assert_ok(&remote(&bound_file, &["run", "status"]));
    assert_eq!(runs["schema_version"], "xxt.run-list/v1", "{runs}");
    assert_eq!(runs["runs"], json!([]), "{runs}");

    let missing_run = assert_error(
        &remote(&bound_file, &["run", "status", "missing-run"]),
        "NotFound",
        2,
    );
    assert_eq!(missing_run["schema_version"], "xxt.error/v1");

    let missing_profile = assert_error(
        &remote(&unbound_file, &["events", "wait", "--timeout", "0"]),
        "ProfileRequired",
        2,
    );
    assert_eq!(missing_profile["schema_version"], "xxt.error/v1");

    let unbound_temp = assert_error(
        &remote(&unbound_file, &["temp", "clean", "--dry-run"]),
        "ProfileRequired",
        2,
    );
    assert_eq!(unbound_temp["schema_version"], "xxt.error/v1");

    let forbidden = assert_error(
        &remote(&read_file, &["temp", "clean", "--dry-run"]),
        "Forbidden",
        3,
    );
    assert!(forbidden["error"]["message"]
        .as_str()
        .unwrap()
        .contains("temp.clean"));

    let auth = assert_error(&remote(&bad_file, &["manifest"]), "Auth", 3);
    assert!(
        auth["error"]["message"].as_str().unwrap().contains("key")
            || !auth["error"]["message"].as_str().unwrap().is_empty()
    );

    let unknown_schema = assert_error(
        &remote(&bound_file, &["schema", "__no_such_command"]),
        "UnknownCommand",
        2,
    );
    assert_eq!(unknown_schema["schema_version"], "xxt.error/v1");

    // 服务端 403（绑定 key 与 --profile 不一致）经 HTTP 错误信封还原到 CLI 退出码 3。
    let conflicting = (profile_id + 100).to_string();
    let conflict = home.run(&[
        "--server",
        base.as_str(),
        "--key-file",
        bound_file.as_str(),
        "--profile",
        conflicting.as_str(),
        "events",
        "wait",
        "--timeout",
        "0",
    ]);
    assert_error(&conflict, "Forbidden", 3);

    // 非回环明文 HTTP 在发请求前拒绝。
    let insecure = home.run(&[
        "--server",
        "http://example.com",
        "--key-file",
        bound_file.as_str(),
        "manifest",
    ]);
    let insecure = assert_error(&insecure, "ConfigInvalid", 2);
    assert!(insecure["error"]["message"]
        .as_str()
        .unwrap()
        .contains("allow-insecure"));

    serve.kill();
}

struct McpSession {
    child: Child,
    stdin: Option<ChildStdin>,
    rx: mpsc::Receiver<String>,
    stdout_reader: Option<JoinHandle<()>>,
    stderr_reader: Option<JoinHandle<()>>,
    stderr: Arc<Mutex<Vec<u8>>>,
    received: Vec<Value>,
    stopped: bool,
}

impl McpSession {
    fn start(home: &TempHome, args: &[&str]) -> Self {
        let mut child = home
            .command(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("启动 xxt mcp 失败");
        let stdin = child.stdin.take().expect("stdin pipe");
        let stdout = child.stdout.take().expect("stdout pipe");
        let (tx, rx) = mpsc::channel();
        let stdout_reader = thread::spawn(move || {
            let reader = BufReader::new(stdout);
            for line in reader.lines() {
                match line {
                    Ok(line) => {
                        if tx.send(line).is_err() {
                            break;
                        }
                    }
                    Err(_) => break,
                }
            }
        });
        let stderr = Arc::new(Mutex::new(Vec::new()));
        let stderr_copy = Arc::clone(&stderr);
        let mut stderr_pipe = child.stderr.take().expect("stderr pipe");
        let stderr_reader = thread::spawn(move || {
            let mut buffer = Vec::new();
            let _ = stderr_pipe.read_to_end(&mut buffer);
            if let Ok(mut guard) = stderr_copy.lock() {
                guard.extend_from_slice(&buffer);
            }
        });
        Self {
            child,
            stdin: Some(stdin),
            rx,
            stdout_reader: Some(stdout_reader),
            stderr_reader: Some(stderr_reader),
            stderr,
            received: Vec::new(),
            stopped: false,
        }
    }

    fn send_line(&mut self, line: &str) {
        let stdin = self.stdin.as_mut().expect("MCP stdin 已关闭");
        stdin.write_all(line.as_bytes()).expect("写 MCP stdin 失败");
        stdin.write_all(b"\n").expect("写 MCP stdin 换行失败");
        stdin.flush().expect("刷新 MCP stdin 失败");
    }

    fn send_json(&mut self, value: &Value) {
        self.send_line(&value.to_string());
    }

    fn recv_value(&mut self, timeout: Duration) -> Value {
        let line = self.rx.recv_timeout(timeout).unwrap_or_else(|err| {
            panic!("等待 MCP stdout 超时：{err}；已收到：{:?}", self.received)
        });
        assert!(!line.trim().is_empty(), "MCP stdout 出现空行");
        let value: Value = serde_json::from_str(&line)
            .unwrap_or_else(|err| panic!("MCP stdout 行不是合法 JSON：{err}；原文：{line}"));
        assert_eq!(
            value["jsonrpc"], "2.0",
            "MCP stdout 行不是 JSON-RPC 2.0：{value}"
        );
        self.received.push(value.clone());
        value
    }

    fn wait_for<F>(&mut self, timeout: Duration, what: &str, predicate: F)
    where
        F: Fn(&[Value]) -> bool,
    {
        let deadline = Instant::now() + timeout;
        while !predicate(&self.received) {
            let remaining = deadline.saturating_duration_since(Instant::now());
            assert!(
                !remaining.is_zero(),
                "等待 {what} 超时；已收到：{:?}",
                self.received
            );
            self.recv_value(remaining);
        }
    }

    fn stderr_text(&self) -> String {
        self.stderr
            .lock()
            .map(|buffer| String::from_utf8_lossy(&buffer).to_string())
            .unwrap_or_default()
    }

    fn finish(mut self, timeout: Duration) -> (ExitStatus, Vec<Value>, String) {
        drop(self.stdin.take());
        let deadline = Instant::now() + timeout;
        let status = loop {
            match self.child.try_wait().expect("等待 xxt mcp 退出失败") {
                Some(status) => break status,
                None if Instant::now() >= deadline => {
                    let _ = self.child.kill();
                    let _ = self.child.wait();
                    panic!("等待 xxt mcp 退出超时；stderr={}", self.stderr_text());
                }
                None => thread::sleep(Duration::from_millis(10)),
            }
        };
        self.stopped = true;
        if let Some(reader) = self.stdout_reader.take() {
            let _ = reader.join();
        }
        if let Some(reader) = self.stderr_reader.take() {
            let _ = reader.join();
        }
        while let Ok(line) = self.rx.try_recv() {
            assert!(!line.trim().is_empty(), "MCP stdout 出现空行");
            let value: Value = serde_json::from_str(&line)
                .unwrap_or_else(|err| panic!("MCP stdout 行不是合法 JSON：{err}；原文：{line}"));
            assert_eq!(
                value["jsonrpc"], "2.0",
                "MCP stdout 行不是 JSON-RPC 2.0：{value}"
            );
            self.received.push(value);
        }
        (
            status,
            std::mem::take(&mut self.received),
            self.stderr_text(),
        )
    }
}

impl Drop for McpSession {
    fn drop(&mut self) {
        if !self.stopped {
            let _ = self.child.kill();
            let _ = self.child.wait();
            self.stopped = true;
        }
    }
}

fn rpc_request(id: i64, method: &str, params: Value) -> Value {
    json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params})
}

fn tool_call_request(id: i64, name: &str, arguments: Value) -> Value {
    rpc_request(
        id,
        "tools/call",
        json!({"name": name, "arguments": arguments}),
    )
}

fn by_id(values: &[Value], id: i64) -> &Value {
    values
        .iter()
        .find(|value| value["id"] == json!(id))
        .unwrap_or_else(|| panic!("找不到 id={id} 的响应：{values:?}"))
}

fn has_id(id: i64) -> impl Fn(&[Value]) -> bool {
    move |values| values.iter().any(|value| value["id"] == json!(id))
}

fn tool_payload(response: &Value) -> (bool, Value) {
    let result = &response["result"];
    assert!(
        result["isError"].is_boolean(),
        "tools/call 缺少 isError：{response}"
    );
    let content = result["content"]
        .as_array()
        .unwrap_or_else(|| panic!("tools/call 缺少 content：{response}"));
    assert_eq!(content[0]["type"], "text", "{response}");
    let text = content[0]["text"]
        .as_str()
        .unwrap_or_else(|| panic!("tools/call 缺少 text：{response}"));
    let payload: Value = serde_json::from_str(text)
        .unwrap_or_else(|err| panic!("tool text 不是 JSON：{err}；原文：{text}"));
    (result["isError"] == json!(true), payload)
}

fn tool_names(response: &Value) -> Vec<String> {
    let tools = response["result"]["tools"]
        .as_array()
        .unwrap_or_else(|| panic!("tools/list 缺少 tools 数组：{response}"));
    tools
        .iter()
        .map(|tool| {
            tool["name"]
                .as_str()
                .unwrap_or_else(|| panic!("工具缺少 name：{tool}"))
                .to_string()
        })
        .collect()
}

fn assert_stdout_pure(stderr: &str, values: &[Value], expected_lines: usize) {
    assert_eq!(values.len(), expected_lines, "响应行数不符：{values:?}");
    assert!(
        !stderr.contains("\"jsonrpc\""),
        "stderr 不应出现协议 JSON：{stderr}"
    );
}

#[test]
fn binary_mcp_local_and_remote_against_real_serve() {
    // 本地 stdio MCP：保持 stdin 打开，逐条读取；验证 stdout 纯净、坏请求与未知工具不污染。
    let local_home = TempHome::new("mcp-local");
    let mut mcp = McpSession::start(&local_home, &["mcp"]);
    mcp.send_json(&rpc_request(
        1,
        "initialize",
        json!({"protocolVersion": "2025-06-18"}),
    ));
    mcp.send_json(&json!({"jsonrpc": "2.0", "method": "notifications/initialized"}));
    mcp.wait_for(MCP_TIMEOUT, "initialize", has_id(1));
    mcp.send_json(&rpc_request(2, "tools/list", json!({})));
    mcp.wait_for(MCP_TIMEOUT, "tools/list", has_id(2));
    mcp.send_json(&tool_call_request(
        3,
        "xxt_temp_clean",
        json!({"dry_run": true}),
    ));
    mcp.send_json(&tool_call_request(4, "xxt_manifest", json!({})));
    mcp.send_line("{not valid json");
    mcp.send_json(&tool_call_request(5, "xxt_no_such_tool", json!({})));
    mcp.wait_for(MCP_TIMEOUT, "5 条请求响应", |values| {
        [1, 2, 3, 4, 5]
            .iter()
            .all(|id| values.iter().any(|value| value["id"] == json!(*id)))
            && values
                .iter()
                .any(|value| value["error"]["code"] == json!(-32700))
    });
    let (status, values, stderr) = mcp.finish(MCP_TIMEOUT);
    assert!(
        status.success(),
        "本地 xxt mcp 应正常退出；status={status} stderr={stderr}"
    );
    assert_stdout_pure(&stderr, &values, 6);

    let init = by_id(&values, 1);
    assert_eq!(init["result"]["protocolVersion"], "2025-06-18");
    assert_eq!(init["result"]["serverInfo"]["name"], "xxt");

    let names = tool_names(by_id(&values, 2));
    assert_eq!(names.len(), 30);
    assert!(names.iter().all(|name| name.starts_with("xxt_")));
    assert!(names.iter().any(|name| name == "xxt_temp_clean"));
    assert!(names.iter().any(|name| name == "xxt_manifest"));

    let (is_error, cleaned) = tool_payload(by_id(&values, 3));
    assert!(!is_error);
    assert_eq!(cleaned["schema_version"], "xxt.result/v1", "{cleaned}");
    assert_eq!(cleaned["ok"], true, "{cleaned}");
    assert!(cleaned["data"]["would_delete"].is_boolean(), "{cleaned}");

    let (is_error, manifest) = tool_payload(by_id(&values, 4));
    assert!(!is_error);
    assert_eq!(toolbox_manifest_commands(&manifest).len(), 30);

    let unknown = by_id(&values, 5);
    assert_eq!(unknown["error"]["code"], json!(-32602), "{unknown}");
    assert!(unknown["error"]["message"]
        .as_str()
        .is_some_and(|message| message.contains("Unknown tool: xxt_no_such_tool")));

    let parse_error = values
        .iter()
        .find(|value| value["error"]["code"] == json!(-32700))
        .expect("坏 JSON 应返回 -32700");
    assert_eq!(parse_error["id"], Value::Null, "{parse_error}");

    // 远程 MCP：真实 serve 二进制 + 不同 scope/绑定状态的 key。
    let home = TempHome::new("mcp-remote");
    let profile_id = home.seed_profile("13800000004", "MCP 远程用户");
    let bound = home.create_key(Some(profile_id), "mcp-bound", "read,act");
    let read_only = home.create_key(Some(profile_id), "mcp-read", "read");
    let unbound = home.create_key(None, "mcp-unbound", "read,act");
    let bound_file = home
        .write_file("bound.key", bound.as_bytes())
        .to_string_lossy()
        .to_string();
    let read_file = home
        .write_file("read.key", read_only.as_bytes())
        .to_string_lossy()
        .to_string();
    let unbound_file = home
        .write_file("unbound.key", unbound.as_bytes())
        .to_string_lossy()
        .to_string();

    let config = home.write_config("serve.toml", "[server]\nlisten = \"127.0.0.1:0\"\n");
    let serve_args = ["--data-dir", &home.path_str(), "--config", &config, "serve"];
    let (mut serve, _ready, base) = start_ready(&home, &serve_args);

    // 绑定 read,act key：catalog 30、manifest 成功、temp.clean 成功。
    let remote_args = [
        "--server",
        base.as_str(),
        "--key-file",
        bound_file.as_str(),
        "mcp",
    ];
    let mut mcp = McpSession::start(&home, &remote_args);
    mcp.send_json(&rpc_request(
        1,
        "initialize",
        json!({"protocolVersion": "2025-06-18"}),
    ));
    mcp.wait_for(MCP_TIMEOUT, "远程 initialize", has_id(1));
    mcp.send_json(&rpc_request(2, "tools/list", json!({})));
    mcp.send_json(&tool_call_request(3, "xxt_manifest", json!({})));
    mcp.send_json(&tool_call_request(
        4,
        "xxt_temp_clean",
        json!({"dry_run": true}),
    ));
    mcp.wait_for(MCP_TIMEOUT, "远程 MCP 响应", |values| {
        [1, 2, 3, 4]
            .iter()
            .all(|id| values.iter().any(|value| value["id"] == json!(*id)))
    });
    let (status, values, stderr) = mcp.finish(MCP_TIMEOUT);
    assert!(status.success(), "远程 mcp 应正常退出；stderr={stderr}");
    assert_stdout_pure(&stderr, &values, 4);
    assert_eq!(tool_names(by_id(&values, 2)).len(), 30);
    let (is_error, manifest) = tool_payload(by_id(&values, 3));
    assert!(!is_error);
    assert_eq!(toolbox_manifest_commands(&manifest).len(), 30);
    let (is_error, cleaned) = tool_payload(by_id(&values, 4));
    assert!(!is_error);
    assert_eq!(cleaned["schema_version"], "xxt.result/v1", "{cleaned}");
    assert_eq!(cleaned["ok"], true, "{cleaned}");

    // 只读绑定 key：catalog 19，不含 act 工具；调用 xxt_temp_clean 返回 -32602 Unknown tool。
    let read_args = [
        "--server",
        base.as_str(),
        "--key-file",
        read_file.as_str(),
        "mcp",
    ];
    let mut mcp = McpSession::start(&home, &read_args);
    mcp.send_json(&rpc_request(1, "tools/list", json!({})));
    mcp.wait_for(MCP_TIMEOUT, "只读 tools/list", has_id(1));
    mcp.send_json(&tool_call_request(
        2,
        "xxt_temp_clean",
        json!({"dry_run": true}),
    ));
    mcp.wait_for(MCP_TIMEOUT, "只读调用响应", has_id(2));
    let (status, values, stderr) = mcp.finish(MCP_TIMEOUT);
    assert!(status.success(), "只读远程 mcp 应正常退出；stderr={stderr}");
    assert_stdout_pure(&stderr, &values, 2);
    let names = tool_names(by_id(&values, 1));
    assert_eq!(names.len(), 19, "{names:?}");
    assert!(!names.iter().any(|name| name == "xxt_temp_clean"));
    let response = by_id(&values, 2);
    assert_eq!(response["error"]["code"], json!(-32602), "{response}");
    assert!(response["error"]["message"]
        .as_str()
        .is_some_and(|message| message.contains("Unknown tool: xxt_temp_clean")));

    // 未绑定 key 且未传 --profile：远程执行错误以 isError 工具结果返回 ProfileRequired 信封。
    let unbound_args = [
        "--server",
        base.as_str(),
        "--key-file",
        unbound_file.as_str(),
        "mcp",
    ];
    let mut mcp = McpSession::start(&home, &unbound_args);
    mcp.send_json(&rpc_request(
        1,
        "initialize",
        json!({"protocolVersion": "2025-06-18"}),
    ));
    mcp.wait_for(MCP_TIMEOUT, "未绑定 initialize", has_id(1));
    mcp.send_json(&tool_call_request(
        2,
        "xxt_temp_clean",
        json!({"dry_run": true}),
    ));
    mcp.wait_for(MCP_TIMEOUT, "未绑定调用响应", has_id(2));
    let (status, values, stderr) = mcp.finish(MCP_TIMEOUT);
    assert!(
        status.success(),
        "未绑定远程 mcp 应正常退出；stderr={stderr}"
    );
    assert_stdout_pure(&stderr, &values, 2);
    let (is_error, envelope) = tool_payload(by_id(&values, 2));
    assert!(is_error, "缺少 profile 应返回 isError=true：{envelope}");
    assert_envelope(&envelope, "ProfileRequired");

    serve.kill();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn binary_serve_rate_limit_per_key_and_metrics() {
    let home = TempHome::new("rate");
    let key_a = home.create_key(None, "rate-a", "read");
    let key_b = home.create_key(None, "rate-b", "read");
    let config = home.write_config(
        "serve.toml",
        "[server]\nlisten = \"127.0.0.1:0\"\n[limits]\napi_rate_per_min = 2\n",
    );
    let args = ["--data-dir", &home.path_str(), "--config", &config, "serve"];
    let (mut serve, _ready, base) = start_ready(&home, &args);
    let client = http_client();
    let url = format!("{base}/v1/manifest");

    for attempt in 0..2 {
        let (status, headers, body) =
            send_json(&client, Method::GET, &url, Some(&key_a), None, None).await;
        assert_eq!(status, StatusCode::OK, "第 {attempt} 次应放行：{body}");
        assert!(headers.get("x-xxt-request-id").is_some());
    }
    let (status, headers, body) =
        send_json(&client, Method::GET, &url, Some(&key_a), None, None).await;
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS);
    assert_envelope(&body, "RateLimited");
    assert_eq!(body["error"]["retryable"], true, "{body}");
    let retry_after = headers
        .get("retry-after")
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.parse::<u32>().ok())
        .unwrap_or_else(|| panic!("429 缺少合法 Retry-After 头：{headers:?}"));
    assert!(retry_after >= 1, "Retry-After 应至少 1 秒：{retry_after}");
    assert!(headers.get("x-xxt-request-id").is_some());

    // 不同 key 使用独立令牌桶。
    let (status, _, body) = send_json(&client, Method::GET, &url, Some(&key_b), None, None).await;
    assert_eq!(status, StatusCode::OK, "{body}");

    // key A 仍被限流，metrics 记录两次限流。
    let (status, _, body) = send_json(&client, Method::GET, &url, Some(&key_a), None, None).await;
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS);
    assert_envelope(&body, "RateLimited");

    let metrics_text = client
        .get(format!("{base}/metrics"))
        .send()
        .await
        .expect("GET /metrics 失败")
        .text()
        .await
        .expect("读取 metrics 失败");
    assert!(
        metrics_text.contains("xxt_rate_limited_total 2"),
        "{metrics_text}"
    );
    assert!(
        metrics_text.contains("xxt_requests_total"),
        "{metrics_text}"
    );

    serve.kill();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn binary_serve_startup_failures_readyz_metrics_off_and_lock_cleanup() {
    // 坏配置：serve 干净退出，只输出一个错误信封。
    let bad_home = TempHome::new("bad-config");
    let bad_config = bad_home.write_config("bad.toml", "[server]\nlisten = \"nope\"\n");
    let bad = bad_home.run(&[
        "--data-dir",
        bad_home.path_str().as_str(),
        "--config",
        bad_config.as_str(),
        "serve",
    ]);
    let bad = assert_error(&bad, "ConfigInvalid", 2);
    assert!(bad["error"]["message"]
        .as_str()
        .is_some_and(|message| message.contains("server.listen")));

    // 非回环明文监听默认拒绝，且在建监听前 fail fast。
    let non_loopback = TempHome::new("non-loopback");
    let non_loopback_config =
        non_loopback.write_config("serve.toml", "[server]\nlisten = \"0.0.0.0:0\"\n");
    let non_loopback_path = non_loopback.path_str();
    let refused = non_loopback.run(&[
        "--data-dir",
        non_loopback_path.as_str(),
        "--config",
        non_loopback_config.as_str(),
        "serve",
    ]);
    let refused = assert_error(&refused, "ConfigInvalid", 2);
    assert!(refused["error"]["message"]
        .as_str()
        .is_some_and(|message| message.contains("allow-insecure")));

    // key create 指向不存在的 profile。
    let missing_profile = bad_home.run(&[
        "--profile",
        "999999",
        "key",
        "create",
        "--label",
        "missing",
        "--scope",
        "read",
    ]);
    let missing_profile = assert_error(&missing_profile, "NotFound", 2);
    assert_eq!(missing_profile["schema_version"], "xxt.error/v1");

    // 端口被占用：启动失败并报告内部错误，锁不残留。
    let port_home = TempHome::new("port-taken");
    let listener = TcpListener::bind("127.0.0.1:0").expect("占用测试端口失败");
    let port = listener.local_addr().expect("读取占用端口失败").port();
    let port_config = port_home.write_config(
        "serve.toml",
        &format!("[server]\nlisten = \"127.0.0.1:{port}\"\n"),
    );
    let bind_failed = port_home.run(&[
        "--data-dir",
        port_home.path_str().as_str(),
        "--config",
        port_config.as_str(),
        "serve",
    ]);
    let bind_failed = assert_error(&bind_failed, "Internal", 1);
    assert!(bind_failed["error"]["message"]
        .as_str()
        .is_some_and(|message| message.contains("监听") && message.contains(&port.to_string())));

    // 释放占用端口后，同一数据目录可以立即启动（失败时持有的锁已释放）。
    drop(listener);
    let port_args = [
        "--data-dir",
        &port_home.path_str(),
        "--config",
        &port_config,
        "serve",
    ];
    let (mut port_serve, ready, _base) = start_ready(&port_home, &port_args);
    assert!(ready["addr"]
        .as_str()
        .is_some_and(|addr| addr.ends_with(&port.to_string())));
    port_serve.kill();

    // 主实例：单实例锁、readyz 失败与恢复、杀进程后锁释放。
    let home = TempHome::new("main");
    let _profile_id = home.seed_profile("13800000005", "主实例用户");
    let config = home.write_config("serve.toml", "[server]\nlisten = \"127.0.0.1:0\"\n");
    let home_path = home.path_str();
    let args = [
        "--data-dir",
        home_path.as_str(),
        "--config",
        config.as_str(),
        "serve",
    ];
    let (mut serve, _ready, base) = start_ready(&home, &args);

    let conflict = home.run(&args);
    let conflict = assert_error(&conflict, "Conflict", 6);
    assert!(conflict["error"]["message"]
        .as_str()
        .is_some_and(|message| message.contains("已有另一个")));
    assert!(
        conflict["error"]["details"]["lock_file"].is_string(),
        "Conflict 应报告 lock_file：{conflict}"
    );

    let client = http_client();
    let conn = rusqlite::Connection::open(home.db_path()).expect("打开测试 DB 失败");
    conn.busy_timeout(Duration::from_secs(5))
        .expect("设置 busy_timeout 失败");
    conn.pragma_update(None, "user_version", 0)
        .expect("破坏 schema 版本失败");

    let (status, _, readyz) = send_json(
        &client,
        Method::GET,
        &format!("{base}/readyz"),
        None,
        None,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(readyz, json!({"ok": false, "ready": false}));

    let (status, _, health) = send_json(
        &client,
        Method::GET,
        &format!("{base}/healthz"),
        None,
        None,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(health, json!({"ok": true, "status": "ok"}));

    conn.pragma_update(None, "user_version", SCHEMA_VERSION)
        .expect("恢复 schema 版本失败");
    drop(conn);

    let (status, _, readyz) = send_json(
        &client,
        Method::GET,
        &format!("{base}/readyz"),
        None,
        None,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(readyz, json!({"ok": true, "ready": true}));

    serve.kill();

    // 进程被强杀后再次启动：单实例锁已随进程释放。
    let (mut restarted, _ready, _base) = start_ready(&home, &args);
    restarted.kill();

    // --metrics off：就绪对象标记 false，/metrics 返回 404 NotFound 信封，健康检查仍可用。
    let off_home = TempHome::new("metrics-off");
    let off_config = off_home.write_config("serve.toml", "[server]\nlisten = \"127.0.0.1:0\"\n");
    let off_path = off_home.path_str();
    let off_args = [
        "--data-dir",
        off_path.as_str(),
        "--config",
        off_config.as_str(),
        "serve",
        "--metrics",
        "off",
    ];
    let (mut off_serve, off_ready, off_base) = start_ready(&off_home, &off_args);
    assert_eq!(off_ready["metrics"], false, "{off_ready}");
    let (status, _, body) = send_json(
        &client,
        Method::GET,
        &format!("{off_base}/metrics"),
        None,
        None,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_envelope(&body, "NotFound");
    let (status, _, health) = send_json(
        &client,
        Method::GET,
        &format!("{off_base}/healthz"),
        None,
        None,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(health, json!({"ok": true, "status": "ok"}));
    off_serve.kill();
}

fn hex_sha(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    let mut out = String::with_capacity(digest.len() * 2);
    for byte in digest {
        out.push_str(&format!("{byte:02x}"));
    }
    out
}
