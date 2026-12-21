//! `xxt mcp` MCP stdio 服务端测试：协议握手、错误映射、并发与本地 / 远程命令分发。
//! 全部使用独立临时 XXT_HOME 与 loopback，不访问真实账号或外网。

use std::collections::HashMap;
use std::io::{BufRead as _, BufReader, ErrorKind, Read as _, Write as _};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::PathBuf;
use std::process::{Child, ChildStdin, Command, Output, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicUsize, Ordering};
use std::sync::{mpsc, Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use serde_json::{json, Value};

use xxt::kernel::config::{Config, Locations};
use xxt::kernel::registry::Registry;
use xxt::kernel::store::{ApiScope, NewProfile, Store};
use xxt::kernel::unix_now;
use xxt::packs;
use xxt::serve::{create_key, start_serve, ServeOptions};

const EXE: &str = env!("CARGO_BIN_EXE_xxt");
static NEXT_CASE: AtomicU32 = AtomicU32::new(0);

struct TempHome {
    path: PathBuf,
}

impl TempHome {
    fn new(tag: &str) -> Self {
        let path = std::env::temp_dir().join(format!(
            "xxt-mcp-test-{}-{}-{}",
            std::process::id(),
            tag,
            NEXT_CASE.fetch_add(1, Ordering::SeqCst)
        ));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).expect("创建临时目录失败");
        Self { path }
    }

    fn seed_profile(&self, phone: &str, name: &str) -> i64 {
        let locations = Locations::discover(Some(&self.path), None).expect("解析测试数据目录失败");
        let mut store = Store::open(locations.db_file()).expect("打开测试 Store 失败");
        store
            .create_profile(
                NewProfile {
                    phone: phone.to_string(),
                    name: name.to_string(),
                    uid: "u1".to_string(),
                    fid: "f1".to_string(),
                    cookie_blob_enc: Vec::new(),
                },
                unix_now(),
            )
            .expect("写入测试 profile 失败")
            .id
    }

    fn run_mcp(&self, args: &[&str], input: &str) -> Output {
        self.run_mcp_bytes(args, input.as_bytes())
    }

    fn run_mcp_bytes(&self, args: &[&str], input: &[u8]) -> Output {
        let mut command = Command::new(EXE);
        command
            .args(args)
            .env("XXT_HOME", &self.path)
            .env_remove("XXT_API_KEY")
            .env("XXT_LOG", "info")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut child = command.spawn().expect("启动 xxt mcp 失败");
        {
            let mut stdin = child.stdin.take().expect("stdin pipe");
            stdin.write_all(input).expect("写 MCP stdin 失败");
            stdin.flush().expect("刷新 MCP stdin 失败");
        }
        child.wait_with_output().expect("等待 xxt mcp 退出失败")
    }
}

impl Drop for TempHome {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

/// 保持 stdin 打开的 MCP 子进程，用于读取部分响应后再关闭输入。
struct LiveMcp {
    child: Child,
    stdin: Option<ChildStdin>,
    lines: mpsc::Receiver<String>,
    stdout_reader: Option<JoinHandle<()>>,
    stderr_reader: Option<JoinHandle<()>>,
    stderr: Arc<Mutex<Vec<u8>>>,
    received: Vec<Value>,
}

impl LiveMcp {
    fn start(home: &TempHome, args: &[&str], input: &str) -> Self {
        let mut command = Command::new(EXE);
        command
            .args(args)
            .env("XXT_HOME", &home.path)
            .env_remove("XXT_API_KEY")
            .env("XXT_LOG", "info")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut child = command.spawn().expect("启动 xxt mcp 失败");
        let mut stdin = child.stdin.take().expect("stdin pipe");
        stdin
            .write_all(input.as_bytes())
            .expect("写 MCP stdin 失败");
        stdin.flush().expect("刷新 MCP stdin 失败");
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
            lines: rx,
            stdout_reader: Some(stdout_reader),
            stderr_reader: Some(stderr_reader),
            stderr,
            received: Vec::new(),
        }
    }

    fn recv_value(&mut self, timeout: Duration) -> Value {
        let line = self
            .lines
            .recv_timeout(timeout)
            .unwrap_or_else(|err| panic!("等待 MCP 响应超时：{err}"));
        let value: Value = serde_json::from_str(&line)
            .unwrap_or_else(|err| panic!("stdout 行不是合法 JSON：{err}；原文：{line}"));
        self.received.push(value.clone());
        value
    }

    fn read_until_ids(&mut self, ids: &[i64], timeout: Duration) {
        let deadline = Instant::now() + timeout;
        while !ids.iter().all(|id| {
            self.received
                .iter()
                .any(|response| response["id"] == json!(*id))
        }) {
            let remaining = deadline.saturating_duration_since(Instant::now());
            assert!(
                !remaining.is_zero(),
                "等待响应 id={ids:?} 超时；已收到：{:?}",
                self.received
            );
            let _ = self.recv_value(remaining);
        }
    }

    fn close_stdin(&mut self) {
        drop(self.stdin.take());
    }

    fn wait(mut self) -> Output {
        drop(self.stdin.take());
        let status = self.child.wait().expect("等待 xxt mcp 退出失败");
        if let Some(reader) = self.stdout_reader.take() {
            let _ = reader.join();
        }
        if let Some(reader) = self.stderr_reader.take() {
            let _ = reader.join();
        }
        while let Ok(line) = self.lines.try_recv() {
            if let Ok(value) = serde_json::from_str(&line) {
                self.received.push(value);
            }
        }
        let stdout = self
            .received
            .iter()
            .map(Value::to_string)
            .collect::<Vec<_>>()
            .join("\n");
        let stdout = if stdout.is_empty() {
            Vec::new()
        } else {
            format!("{stdout}\n").into_bytes()
        };
        let stderr = self.stderr.lock().expect("stderr 锁").clone();
        Output {
            status,
            stdout,
            stderr,
        }
    }
}

fn write_remote_key(home: &TempHome) -> PathBuf {
    let key_path = home.path.join("api-key.txt");
    std::fs::write(&key_path, "mcp-mock-key").expect("写 key 文件失败");
    key_path
}

fn request(id: i64, method: &str, params: Value) -> String {
    json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}).to_string()
}

fn tool_call_request(id: i64, tool: &str, arguments: Value) -> String {
    request(
        id,
        "tools/call",
        json!({"name": tool, "arguments": arguments}),
    )
}

fn parse_protocol_lines(output: &Output) -> Vec<Value> {
    assert_eq!(
        output.status.code(),
        Some(0),
        "xxt mcp 应正常退出；stderr={}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8(output.stdout.clone()).expect("stdout 必须是 UTF-8");
    let mut responses = Vec::new();
    for line in stdout.lines() {
        assert!(!line.trim().is_empty(), "stdout 不应有空行");
        let value: Value = serde_json::from_str(line)
            .unwrap_or_else(|err| panic!("stdout 行不是合法 JSON：{err}；原文：{line}"));
        match &value {
            Value::Array(items) => {
                assert!(!items.is_empty(), "batch 响应不应为空数组");
                for item in items {
                    assert_eq!(item["jsonrpc"], "2.0", "batch 项应是 JSON-RPC 响应：{item}");
                }
            }
            _ => assert_eq!(value["jsonrpc"], "2.0", "每行都应是 JSON-RPC 响应：{value}"),
        }
        responses.push(value);
    }
    responses
}

fn find_id(responses: &[Value], id: i64) -> &Value {
    responses
        .iter()
        .find(|response| response["id"] == json!(id))
        .unwrap_or_else(|| panic!("找不到 id={id} 的响应：{responses:?}"))
}

fn tool_text(response: &Value) -> (&str, Value) {
    let result = &response["result"];
    assert!(result["isError"].is_boolean(), "缺少 isError：{response}");
    let text = result["content"][0]["text"]
        .as_str()
        .unwrap_or_else(|| panic!("缺少 text 内容：{response}"));
    (
        if result["isError"] == json!(true) {
            "error"
        } else {
            "ok"
        },
        serde_json::from_str(text).expect("tool text 应是 JSON"),
    )
}

fn assert_tools_list(response: &Value) {
    let tools = response["result"]["tools"]
        .as_array()
        .unwrap_or_else(|| panic!("tools/list 缺少 tools 数组：{response}"));
    assert_eq!(tools.len(), 30);
    let mut names = Vec::with_capacity(tools.len());
    for tool in tools {
        let name = tool["name"].as_str().expect("工具名");
        assert!(name.starts_with("xxt_"), "工具名应带 xxt_ 前缀：{name}");
        assert!(!name.contains('.'), "工具名不应含点：{name}");
        assert!(
            name.chars()
                .all(|ch| ch.is_ascii_lowercase() || ch.is_ascii_digit() || ch == '_'),
            "工具名含非法字符：{name}"
        );
        names.push(name.to_string());
        let schema = &tool["inputSchema"];
        assert_eq!(schema["type"], "object", "{name} 的 inputSchema：{schema}");
        assert_eq!(
            schema["additionalProperties"],
            json!(false),
            "{name} 的 inputSchema 必须关闭额外字段：{schema}"
        );
        let annotations = &tool["annotations"];
        for key in ["readOnlyHint", "destructiveHint", "idempotentHint"] {
            assert!(
                annotations[key].is_boolean(),
                "{name} 缺 {key}：{annotations}"
            );
        }
        assert!(tool.get("outputSchema").is_none(), "不应声称 outputSchema");
        let description = tool["description"].as_str().expect("description");
        assert!(
            description.contains("命令 id:"),
            "{name} 描述：{description}"
        );
    }
    names.sort_unstable();
    names.dedup();
    assert_eq!(names.len(), 30, "工具名必须唯一");
    for expected in [
        "xxt_manifest",
        "xxt_schema",
        "xxt_account_login",
        "xxt_account_status",
        "xxt_temp_clean",
        "xxt_events_wait",
        "xxt_homework_result",
    ] {
        assert!(
            names.contains(&expected.to_string()),
            "缺少工具：{expected}"
        );
    }
    assert!(!response.to_string().contains("__worker"));
}

#[test]
fn stdio_handshake_errors_batch_and_local_manifest() {
    let home = TempHome::new("handshake");
    let batch = json!([
        {"jsonrpc": "2.0", "id": 8, "method": "ping"},
        {"jsonrpc": "2.0", "method": "notifications/initialized"}
    ])
    .to_string();
    let input = [
        request(
            1,
            "initialize",
            json!({
                "protocolVersion": "2025-06-18",
                "capabilities": {},
                "clientInfo": {"name": "test", "version": "1"}
            }),
        ),
        json!({"jsonrpc": "2.0", "method": "notifications/initialized"}).to_string(),
        request(2, "ping", json!({})),
        request(3, "tools/list", json!({})),
        tool_call_request(4, "xxt_manifest", json!({})),
        request(5, "vendored/unknown", json!({})),
        tool_call_request(6, "xxt_unknown_tool", json!({})),
        request(7, "tools/call", json!({"name": 123})),
        "{not valid json".to_string(),
        json!({"jsonrpc": "2.0", "method": "unknown/notification"}).to_string(),
        batch,
        "[]".to_string(),
        json!({"jsonrpc": "2.0", "id": 9, "method": 5}).to_string(),
        tool_call_request(10, "xxt_account_status", json!({"probe": false})),
        tool_call_request(11, "xxt_events_wait", json!({"timeout": 0})),
    ]
    .join("\n");
    let output = home.run_mcp(&["mcp"], &format!("{input}\n"));
    let responses = parse_protocol_lines(&output);

    let init = find_id(&responses, 1);
    assert_eq!(init["result"]["protocolVersion"], "2025-06-18");
    assert_eq!(init["result"]["serverInfo"]["name"], "xxt");
    assert!(init["result"]["serverInfo"]["version"].is_string());
    assert_eq!(
        init["result"]["capabilities"]["tools"]["listChanged"],
        json!(false)
    );
    assert!(init["result"]["instructions"].is_string());

    assert_eq!(find_id(&responses, 2)["result"], json!({}));

    let list = find_id(&responses, 3);
    assert_tools_list(list);

    let (status, manifest) = tool_text(find_id(&responses, 4));
    assert_eq!(status, "ok");
    assert_eq!(manifest["schema_version"], "xxt.manifest/v1");
    assert_eq!(manifest["commands"].as_array().unwrap().len(), 30);
    assert!(!manifest.to_string().contains("__worker"));

    assert_eq!(find_id(&responses, 5)["error"]["code"], json!(-32601));
    assert_eq!(find_id(&responses, 6)["error"]["code"], json!(-32602));
    assert_eq!(find_id(&responses, 7)["error"]["code"], json!(-32602));
    assert_eq!(find_id(&responses, 9)["error"]["code"], json!(-32602));

    let batch_response = responses
        .iter()
        .find(|response| response.is_array())
        .unwrap_or_else(|| panic!("缺少 batch 响应：{responses:?}"));
    let batch_items = batch_response.as_array().unwrap();
    assert_eq!(
        batch_items.len(),
        1,
        "notification 不应产生响应：{batch_items:?}"
    );
    assert_eq!(batch_items[0]["id"], json!(8));
    assert_eq!(batch_items[0]["result"], json!({}));

    let parse_errors: Vec<&Value> = responses
        .iter()
        .filter(|response| response["error"]["code"] == json!(-32700))
        .collect();
    assert_eq!(
        parse_errors.len(),
        1,
        "坏 JSON 应只报一次 -32700：{responses:?}"
    );
    assert_eq!(parse_errors[0]["id"], Value::Null);

    let empty_batch = responses
        .iter()
        .find(|response| {
            response["error"]["code"] == json!(-32602) && response["id"] == Value::Null
        })
        .expect("空 batch 应返回 -32602");
    assert!(empty_batch["error"]["message"].is_string());

    let (status, value) = tool_text(find_id(&responses, 10));
    assert_eq!(status, "ok");
    assert_eq!(value["schema_version"], "xxt.account-status/v1");
    assert_eq!(value["profiles"], json!([]));

    let (status, envelope) = tool_text(find_id(&responses, 11));
    assert_eq!(status, "error");
    assert_eq!(envelope["schema_version"], "xxt.error/v1");
    assert_eq!(envelope["ok"], json!(false));
    assert_eq!(envelope["error"]["code"], json!("ProfileRequired"));

    // notifications/initialized 与未知通知均无响应：15 条输入行对应 13 条响应行。
    assert_eq!(responses.len(), 13);
    assert!(
        String::from_utf8_lossy(&output.stderr).trim().is_empty()
            || !String::from_utf8_lossy(&output.stderr).contains("not valid json"),
        "stderr 不应承载协议输出"
    );
}

#[test]
fn initialize_negotiates_supported_versions_and_defaults_to_latest() {
    let home = TempHome::new("versions");
    let input = [
        request(1, "initialize", json!({"protocolVersion": "2025-11-25"})),
        request(2, "initialize", json!({"protocolVersion": "2025-06-18"})),
        request(3, "initialize", json!({"protocolVersion": "2025-03-26"})),
        request(4, "initialize", json!({"protocolVersion": "2024-11-05"})),
        request(5, "initialize", json!({"protocolVersion": "1999-01-01"})),
    ]
    .join("\n");
    let output = home.run_mcp(&["mcp"], &format!("{input}\n"));
    let responses = parse_protocol_lines(&output);
    assert_eq!(
        find_id(&responses, 1)["result"]["protocolVersion"],
        "2025-11-25"
    );
    assert_eq!(
        find_id(&responses, 2)["result"]["protocolVersion"],
        "2025-06-18"
    );
    assert_eq!(
        find_id(&responses, 3)["result"]["protocolVersion"],
        "2025-03-26"
    );
    assert_eq!(
        find_id(&responses, 4)["result"]["protocolVersion"],
        "2024-11-05"
    );
    assert_eq!(
        find_id(&responses, 5)["result"]["protocolVersion"],
        "2025-11-25"
    );
}

#[test]
fn invalid_utf8_and_oversized_lines_do_not_crash_server() {
    let home = TempHome::new("bytes");
    let mut input = Vec::new();
    input.extend_from_slice(b"\xff\xfe\n");
    input.extend(std::iter::repeat_n(b'a', 8 * 1024 * 1024 + 8));
    input.extend_from_slice(b"\n");
    input.extend_from_slice(request(1, "ping", json!({})).as_bytes());
    input.push(b'\n');
    let output = home.run_mcp_bytes(&["mcp"], &input);
    let responses = parse_protocol_lines(&output);
    let parse_errors: Vec<&Value> = responses
        .iter()
        .filter(|response| response["error"]["code"] == json!(-32700))
        .collect();
    assert_eq!(parse_errors.len(), 2, "无效 UTF-8 与超长行都应报 -32700");
    assert!(parse_errors
        .iter()
        .all(|response| response["id"] == Value::Null));
    assert_eq!(find_id(&responses, 1)["result"], json!({}));
}

#[test]
fn local_tools_call_with_profile_and_sensitive_argument_masking() {
    let home = TempHome::new("local-profile");
    let profile_id = home.seed_profile("13800000000", "测试用户");
    let profile = profile_id.to_string();
    let input = [
        tool_call_request(1, "xxt_account_status", json!({"probe": false})),
        tool_call_request(2, "xxt_temp_clean", json!({"dry_run": true})),
        tool_call_request(3, "xxt_schema", json!({"id": "temp.clean"})),
        tool_call_request(
            4,
            "xxt_account_login",
            json!({
                "phone": "13800000000",
                "password": "SENTINEL-PASSWORD-123",
                "bogus": 1
            }),
        ),
    ]
    .join("\n");
    let mut live = LiveMcp::start(
        &home,
        &["--profile", &profile, "mcp"],
        &format!("{input}\n"),
    );
    live.read_until_ids(&[1, 2, 3, 4], Duration::from_secs(10));
    let output = live.wait();
    let responses = parse_protocol_lines(&output);

    let (status, value) = tool_text(find_id(&responses, 1));
    assert_eq!(status, "ok");
    assert_eq!(value["schema_version"], "xxt.account-status/v1");
    assert_eq!(value["profiles"].as_array().unwrap().len(), 1);
    assert!(!value.to_string().contains("13800000000"));

    let (status, value) = tool_text(find_id(&responses, 2));
    assert_eq!(status, "ok");
    assert_eq!(value["schema_version"], "xxt.result/v1");
    assert_eq!(value["ok"], json!(true));

    let (status, value) = tool_text(find_id(&responses, 3));
    assert_eq!(status, "ok");
    assert_eq!(value["schema_version"], "xxt.schema/v1");
    assert_eq!(value["id"], "temp.clean");

    let (status, envelope) = tool_text(find_id(&responses, 4));
    assert_eq!(status, "error");
    assert_eq!(envelope["schema_version"], "xxt.error/v1");
    assert_eq!(envelope["error"]["code"], json!("InvalidArgs"));

    let combined = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(!combined.contains("SENTINEL-PASSWORD-123"));
    assert!(!combined.contains("13800000000"));
}

#[test]
fn tools_call_is_concurrent_and_does_not_block_ping_while_events_wait_runs() {
    let home = TempHome::new("concurrency");
    let profile_id = home.seed_profile("13800000000", "测试用户");
    let profile = profile_id.to_string();
    let input = [
        tool_call_request(1, "xxt_events_wait", json!({"timeout": 1})),
        request(2, "ping", json!({})),
    ]
    .join("\n");
    let mut live = LiveMcp::start(
        &home,
        &["--profile", &profile, "mcp"],
        &format!("{input}\n"),
    );
    live.read_until_ids(&[1, 2], Duration::from_secs(10));
    let output = live.wait();
    let responses = parse_protocol_lines(&output);
    let ping_index = responses
        .iter()
        .position(|response| response["id"] == json!(2))
        .expect("缺少 ping 响应");
    let wait_index = responses
        .iter()
        .position(|response| response["id"] == json!(1))
        .expect("缺少 events.wait 响应");
    assert!(
        ping_index < wait_index,
        "ping 不应被 events.wait 长调用阻塞：{responses:?}"
    );
    let (status, value) = tool_text(&responses[wait_index]);
    assert_eq!(status, "ok");
    assert_eq!(value["schema_version"], "xxt.events/v1");
}

struct RemoteServer {
    _dir: TempHome,
    handle: xxt::serve::ServeHandle,
    runtime: tokio::runtime::Runtime,
    key_path: PathBuf,
    profile_id: i64,
}

impl RemoteServer {
    fn start() -> Self {
        let dir = TempHome::new("remote-server");
        let locations = Locations {
            data_dir: dir.path.clone(),
            config_file: dir.path.join("config.toml"),
            config: Config::default(),
        };
        let mut options = ServeOptions::from_locations(locations.clone());
        options.listen = Some("127.0.0.1:0".parse().expect("监听地址"));
        options.metrics = false;
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .expect("构造测试运行时失败");
        let handle = runtime
            .block_on(start_serve(options))
            .expect("启动测试 serve 失败");
        let mut store = Store::open(locations.db_file()).expect("打开服务端 Store 失败");
        let profile_id = store
            .create_profile(
                NewProfile {
                    phone: "13800000000".to_string(),
                    name: "测试用户".to_string(),
                    uid: "u1".to_string(),
                    fid: "f1".to_string(),
                    cookie_blob_enc: Vec::new(),
                },
                unix_now(),
            )
            .expect("写入服务端 profile 失败")
            .id;
        let key = create_key(
            &mut store,
            "mcp-test",
            &[ApiScope::Read, ApiScope::Act],
            None,
            unix_now(),
        )
        .expect("创建测试 key 失败")
        .key;
        let key_path = dir.path.join("api-key.txt");
        std::fs::write(&key_path, key).expect("写 key 文件失败");
        Self {
            _dir: dir,
            handle,
            runtime,
            key_path,
            profile_id,
        }
    }

    fn base_url(&self) -> String {
        self.handle.base_url()
    }

    fn shutdown(self) {
        self.runtime
            .block_on(self.handle.shutdown_and_wait())
            .expect("关闭测试 serve 失败");
    }
}

#[derive(Clone, Default)]
struct MockOptions {
    gate: Option<Arc<Gate>>,
    command_delay: Duration,
    events_delay: Duration,
}

struct Gate {
    released: Mutex<bool>,
    ready: Condvar,
}

impl Gate {
    fn new() -> Self {
        Self {
            released: Mutex::new(false),
            ready: Condvar::new(),
        }
    }

    fn release(&self) {
        *self.released.lock().expect("gate 锁") = true;
        self.ready.notify_all();
    }

    fn wait(&self) {
        let mut released = self.released.lock().expect("gate 锁");
        while !*released {
            released = self.ready.wait(released).expect("gate 等待失败");
        }
    }
}

struct LoggedMockRequest {
    method: String,
    path: String,
}

struct MockState {
    manifest: Value,
    requests: Mutex<Vec<LoggedMockRequest>>,
    command_started: AtomicUsize,
    active_commands: AtomicUsize,
    max_active_commands: AtomicUsize,
    gate: Option<Arc<Gate>>,
    command_delay: Duration,
    events_delay: Duration,
}

impl MockState {
    fn request_count(&self) -> usize {
        self.requests.lock().expect("请求锁").len()
    }

    fn saw_request(&self, method: &str, path: &str) -> bool {
        self.requests
            .lock()
            .expect("请求锁")
            .iter()
            .any(|request| request.method == method && request.path == path)
    }

    fn command_started(&self) -> usize {
        self.command_started.load(Ordering::SeqCst)
    }

    fn active_commands(&self) -> usize {
        self.active_commands.load(Ordering::SeqCst)
    }

    fn max_active_commands(&self) -> usize {
        self.max_active_commands.load(Ordering::SeqCst)
    }

    fn wait_for_active(&self, expected: usize, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            if self.active_commands() >= expected {
                return true;
            }
            thread::sleep(Duration::from_millis(10));
        }
        self.active_commands() >= expected
    }
}

struct MockServer {
    addr: SocketAddr,
    stop: Arc<AtomicBool>,
    join: Option<JoinHandle<()>>,
    state: Arc<MockState>,
}

impl MockServer {
    fn start(options: MockOptions) -> Self {
        let registry = Registry::builtin_with(packs::commands()).expect("构造测试注册表失败");
        let mut manifest = serde_json::to_value(registry.manifest()).expect("序列化 manifest 失败");
        let commands = manifest["commands"]
            .as_array_mut()
            .expect("manifest commands");
        let mut extra = commands[0].clone();
        extra["id"] = json!("remote.echo");
        extra["cli"] = json!(["remote", "echo"]);
        extra["summary"] = json!("远程独有命令（mock）");
        extra["requires_profile"] = json!(false);
        extra["args"]["command"] = json!("remote.echo");
        extra["output"]["command"] = json!("remote.echo");
        commands.push(extra);

        let state = Arc::new(MockState {
            manifest,
            requests: Mutex::new(Vec::new()),
            command_started: AtomicUsize::new(0),
            active_commands: AtomicUsize::new(0),
            max_active_commands: AtomicUsize::new(0),
            gate: options.gate,
            command_delay: options.command_delay,
            events_delay: options.events_delay,
        });
        let listener = TcpListener::bind("127.0.0.1:0").expect("绑定 mock server 失败");
        listener.set_nonblocking(true).expect("设置非阻塞失败");
        let addr = listener.local_addr().expect("读取 mock server 地址失败");
        let stop = Arc::new(AtomicBool::new(false));
        let stop_thread = Arc::clone(&stop);
        let state_thread = Arc::clone(&state);
        let join = thread::spawn(move || {
            while !stop_thread.load(Ordering::SeqCst) {
                match listener.accept() {
                    Ok((stream, _)) => {
                        let _ = stream.set_nonblocking(false);
                        let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
                        let state = Arc::clone(&state_thread);
                        thread::spawn(move || handle_mock_connection(stream, state));
                    }
                    Err(err) if err.kind() == ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
        });
        Self {
            addr,
            stop,
            join: Some(join),
            state,
        }
    }

    fn base_url(&self) -> String {
        format!("http://{}", self.addr)
    }
}

impl Drop for MockServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(join) = self.join.take() {
            let _ = join.join();
        }
    }
}

fn read_mock_request(stream: &mut TcpStream) -> Option<(String, String, Vec<u8>)> {
    let mut buffer = Vec::new();
    let mut chunk = [0u8; 4096];
    let header_end;
    loop {
        let read = stream.read(&mut chunk).ok()?;
        if read == 0 {
            return None;
        }
        buffer.extend_from_slice(&chunk[..read]);
        if let Some(position) = buffer.windows(4).position(|window| window == b"\r\n\r\n") {
            header_end = position + 4;
            break;
        }
        if buffer.len() > 64 * 1024 {
            return None;
        }
    }
    let header_text = String::from_utf8_lossy(&buffer[..header_end - 4]).to_string();
    let mut lines = header_text.split("\r\n");
    let first = lines.next()?;
    let mut parts = first.split_whitespace();
    let method = parts.next()?.to_string();
    let target = parts.next()?.to_string();
    let mut headers = HashMap::new();
    for line in lines {
        if let Some((name, value)) = line.split_once(':') {
            headers.insert(name.trim().to_ascii_lowercase(), value.trim().to_string());
        }
    }
    let content_length = headers
        .get("content-length")
        .and_then(|value| value.parse::<usize>().ok())
        .unwrap_or(0);
    while buffer.len() < header_end + content_length {
        let read = stream.read(&mut chunk).ok()?;
        if read == 0 {
            break;
        }
        buffer.extend_from_slice(&chunk[..read]);
    }
    let end = (header_end + content_length).min(buffer.len());
    Some((method, target, buffer[header_end..end].to_vec()))
}

fn write_mock_response(stream: &mut TcpStream, status: u16, body: &Value) {
    let reason = if status == 200 { "OK" } else { "Not Found" };
    let bytes = serde_json::to_vec(body).expect("序列化 mock 响应失败");
    let head = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        bytes.len()
    );
    let _ = stream.write_all(head.as_bytes());
    let _ = stream.write_all(&bytes);
    let _ = stream.flush();
}

fn handle_mock_connection(mut stream: TcpStream, state: Arc<MockState>) {
    let Some((method, target, body)) = read_mock_request(&mut stream) else {
        return;
    };
    let path = target
        .split('?')
        .next()
        .unwrap_or(target.as_str())
        .to_string();
    state
        .requests
        .lock()
        .expect("请求锁")
        .push(LoggedMockRequest {
            method: method.clone(),
            path: path.clone(),
        });
    let (status, response) = match (method.as_str(), path.as_str()) {
        ("GET", "/v1/manifest") => (200, state.manifest.clone()),
        ("GET", "/v1/schema/remote.echo") => (
            200,
            json!({
                "schema_version": "xxt.schema/v1",
                "id": "remote.echo",
                "args": {
                    "type": "object",
                    "properties": {"value": {"type": "string"}},
                    "additionalProperties": false
                },
                "output": {"type": "object"}
            }),
        ),
        ("POST", "/v1/commands/remote.echo") => {
            state.command_started.fetch_add(1, Ordering::SeqCst);
            let active = state.active_commands.fetch_add(1, Ordering::SeqCst) + 1;
            state
                .max_active_commands
                .fetch_max(active, Ordering::SeqCst);
            if let Some(gate) = &state.gate {
                gate.wait();
            } else if !state.command_delay.is_zero() {
                thread::sleep(state.command_delay);
            }
            state.active_commands.fetch_sub(1, Ordering::SeqCst);
            let value = serde_json::from_slice::<Value>(&body)
                .ok()
                .and_then(|body| body.get("value").cloned())
                .unwrap_or(Value::Null);
            (
                200,
                json!({
                    "schema_version": "xxt.result/v1",
                    "ok": true,
                    "command": "remote.echo",
                    "data": {"value": value}
                }),
            )
        }
        ("GET", "/v1/events") => {
            if !state.events_delay.is_zero() {
                thread::sleep(state.events_delay);
            }
            (
                200,
                json!({
                    "schema_version": "xxt.events/v1",
                    "events": [],
                    "next_cursor": 0
                }),
            )
        }
        _ => (
            404,
            json!({
                "schema_version": "xxt.error/v1",
                "ok": false,
                "error": {
                    "code": "UnknownCommand",
                    "message": "mock 路由不存在",
                    "retryable": false
                }
            }),
        ),
    };
    write_mock_response(&mut stream, status, &response);
}

#[test]
fn remote_mcp_uses_existing_client_routes_and_restores_errors() {
    let server = RemoteServer::start();
    let home = TempHome::new("remote-client");
    let key_path = server.key_path.to_string_lossy().to_string();
    let base = server.base_url();
    let profile = server.profile_id.to_string();

    let input = [
        request(1, "initialize", json!({"protocolVersion": "2025-06-18"})),
        request(2, "tools/list", json!({})),
        tool_call_request(3, "xxt_manifest", json!({})),
        tool_call_request(4, "xxt_account_status", json!({"probe": false})),
        tool_call_request(5, "xxt_schema", json!({"id": "temp.clean"})),
    ]
    .join("\n");
    let output = home.run_mcp(
        &[
            "--profile",
            &profile,
            "--server",
            &base,
            "--key-file",
            &key_path,
            "mcp",
        ],
        &format!("{input}\n"),
    );
    let responses = parse_protocol_lines(&output);
    assert_tools_list(find_id(&responses, 2));

    let (status, manifest) = tool_text(find_id(&responses, 3));
    assert_eq!(status, "ok");
    assert_eq!(manifest["schema_version"], "xxt.manifest/v1");
    assert_eq!(manifest["commands"].as_array().unwrap().len(), 30);

    let (status, value) = tool_text(find_id(&responses, 4));
    assert_eq!(status, "ok");
    assert_eq!(value["schema_version"], "xxt.account-status/v1");
    assert_eq!(value["profiles"].as_array().unwrap().len(), 1);
    assert!(!value.to_string().contains("13800000000"));

    let (status, value) = tool_text(find_id(&responses, 5));
    assert_eq!(status, "ok");
    assert_eq!(value["schema_version"], "xxt.schema/v1");
    assert_eq!(value["id"], "temp.clean");

    // 不传 --profile：服务端 account.status 以 HTTP 来源要求 profile，远程错误信封被还原。
    let error_home = TempHome::new("remote-error");
    let output = error_home.run_mcp(
        &["--server", &base, "--key-file", &key_path, "mcp"],
        &format!(
            "{}\n",
            tool_call_request(1, "xxt_account_status", json!({"probe": false}))
        ),
    );
    let responses = parse_protocol_lines(&output);
    let (status, envelope) = tool_text(find_id(&responses, 1));
    assert_eq!(status, "error");
    assert_eq!(envelope["schema_version"], "xxt.error/v1");
    assert_eq!(envelope["ok"], json!(false));
    assert_eq!(envelope["error"]["code"], json!("ProfileRequired"));

    server.shutdown();
}

#[test]
fn cli_help_lists_mcp_without_changing_agent_manifest() {
    let home = TempHome::new("help");
    let mut help = Command::new(EXE);
    help.args(["--help"])
        .env("XXT_HOME", &home.path)
        .stdin(Stdio::null());
    let help = help.output().expect("执行 xxt --help 失败");
    assert_eq!(help.status.code(), Some(0));
    assert!(String::from_utf8_lossy(&help.stdout).contains("mcp"));

    let mut subhelp = Command::new(EXE);
    subhelp
        .args(["mcp", "--help"])
        .env("XXT_HOME", &home.path)
        .stdin(Stdio::null());
    let subhelp = subhelp.output().expect("执行 xxt mcp --help 失败");
    assert_eq!(subhelp.status.code(), Some(0));
    let text = String::from_utf8_lossy(&subhelp.stdout);
    for flag in [
        "--profile",
        "--data-dir",
        "--config",
        "--server",
        "--key-file",
        "--allow-insecure",
    ] {
        assert!(
            text.contains(flag),
            "mcp --help 缺少全局选项 {flag}：{text}"
        );
    }

    let mut manifest = Command::new(EXE);
    manifest
        .args(["manifest"])
        .env("XXT_HOME", &home.path)
        .stdin(Stdio::null());
    let manifest = manifest.output().expect("执行 xxt manifest 失败");
    assert_eq!(manifest.status.code(), Some(0));
    let value: Value = serde_json::from_slice(&manifest.stdout).expect("manifest stdout 应为 JSON");
    assert_eq!(value["commands"].as_array().unwrap().len(), 30);
    assert_eq!(
        String::from_utf8_lossy(&manifest.stdout)
            .trim()
            .lines()
            .count(),
        1
    );
    assert!(!home.path.join("__worker").exists());
}

#[test]
fn startup_failures_keep_stdout_empty_and_report_stderr() {
    let cases: Vec<(TempHome, Vec<String>, &[&str])> = vec![
        (
            TempHome::new("startup-remote-no-key"),
            vec![
                "--server".to_string(),
                "http://127.0.0.1:1".to_string(),
                "mcp".to_string(),
            ],
            &["XXT_API_KEY", "--key-file", "密钥"],
        ),
        (
            TempHome::new("startup-clap"),
            vec![
                "--json".to_string(),
                "mcp".to_string(),
                "--definitely-unknown".to_string(),
            ],
            &["--json", "mcp"],
        ),
    ];
    for (home, args, expected_stderr) in cases {
        let args_refs: Vec<&str> = args.iter().map(String::as_str).collect();
        let output = home.run_mcp(&args_refs, "");
        assert!(
            output.stdout.is_empty(),
            "启动失败不得写 stdout：{}",
            String::from_utf8_lossy(&output.stdout)
        );
        assert!(!output.status.success(), "启动失败应非零退出");
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(!stderr.trim().is_empty(), "stderr 应有可读错误");
        assert!(
            expected_stderr.iter().any(|needle| stderr.contains(needle)),
            "stderr 缺少预期错误文本：{stderr}"
        );
    }

    let home = TempHome::new("startup-key-without-server");
    let key = write_remote_key(&home);
    let key_text = key.to_string_lossy().to_string();
    let output = home.run_mcp(&["--key-file", &key_text, "mcp"], "");
    assert!(output.stdout.is_empty(), "缺 --server 不得写 stdout");
    assert!(!output.status.success(), "缺 --server 应非零退出");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("--server"),
        "stderr 缺少 --server 错误：{stderr}"
    );

    let home = TempHome::new("startup-store-fail");
    std::fs::create_dir(home.path.join("xxt.db")).expect("创建冲突目录失败");
    let output = home.run_mcp(&["mcp"], "");
    assert!(output.stdout.is_empty(), "Store 初始化失败不得写 stdout");
    assert!(!output.status.success(), "Store 初始化失败应非零退出");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("数据库") || stderr.contains("xxt.db"),
        "stderr 缺少 Store 初始化错误：{stderr}"
    );
}

#[test]
fn remote_manifest_extra_tool_is_listed_and_callable() {
    let server = MockServer::start(MockOptions::default());
    let home = TempHome::new("remote-extra-tool");
    let key = write_remote_key(&home);
    let key_text = key.to_string_lossy().to_string();
    let base = server.base_url();
    let input = [
        request(1, "tools/list", json!({})),
        tool_call_request(2, "xxt_remote_echo", json!({"value": "hi"})),
        tool_call_request(3, "xxt_schema", json!({"id": "remote.echo"})),
        tool_call_request(4, "xxt_schema", json!({"id": "remote.unknown"})),
    ]
    .join("\n");
    let mut live = LiveMcp::start(
        &home,
        &["--server", &base, "--key-file", &key_text, "mcp"],
        &format!("{input}\n"),
    );
    live.read_until_ids(&[1, 2, 3, 4], Duration::from_secs(10));
    let output = live.wait();
    let responses = parse_protocol_lines(&output);

    let tools = find_id(&responses, 1)["result"]["tools"]
        .as_array()
        .expect("tools 数组");
    assert_eq!(
        tools.len(),
        31,
        "远程 manifest 工具应全部列出（30 条内置 + 1 个远程独有）"
    );
    let extra = tools
        .iter()
        .find(|tool| tool["name"] == "xxt_remote_echo")
        .expect("远程独有工具应被列出");
    assert!(extra["description"]
        .as_str()
        .unwrap()
        .contains("remote.echo"));

    let (status, value) = tool_text(find_id(&responses, 2));
    assert_eq!(status, "ok");
    assert_eq!(value["schema_version"], "xxt.result/v1");
    assert_eq!(value["command"], "remote.echo");
    assert_eq!(value["data"]["value"], "hi");
    assert!(
        server.state.saw_request("POST", "/v1/commands/remote.echo"),
        "远程独有命令应走通用命令 POST 路由"
    );

    let (status, value) = tool_text(find_id(&responses, 3));
    assert_eq!(status, "ok", "远程独有命令的 schema 应可读取");
    assert_eq!(value["schema_version"], "xxt.schema/v1");
    assert_eq!(value["id"], "remote.echo");
    assert!(
        server.state.saw_request("GET", "/v1/schema/remote.echo"),
        "远程独有命令 schema 应走 GET /v1/schema/{{id}}"
    );

    let (status, envelope) = tool_text(find_id(&responses, 4));
    assert_eq!(status, "error", "manifest 未暴露的 id 应报错");
    assert_eq!(envelope["error"]["code"], json!("UnknownCommand"));
    assert!(
        !server.state.saw_request("GET", "/v1/schema/remote.unknown"),
        "未知或未暴露的 id 不应发 schema 请求"
    );
}

#[test]
fn remote_route_args_are_strictly_validated_before_http() {
    let server = MockServer::start(MockOptions::default());
    let home = TempHome::new("remote-invalid-args");
    let key = write_remote_key(&home);
    let key_text = key.to_string_lossy().to_string();
    let base = server.base_url();
    let input = [
        tool_call_request(1, "xxt_events_wait", json!({"after": "SENTINEL-AFTER"})),
        tool_call_request(2, "xxt_events_wait", json!({"after": 1, "bogus": true})),
        tool_call_request(3, "xxt_events_wait", json!({"timeout": 61})),
        tool_call_request(4, "xxt_events_wait", json!({"timeout": 4_294_967_296_u64})),
        tool_call_request(5, "xxt_events_wait", json!({"after": -1})),
        tool_call_request(6, "xxt_run_status", json!({"bogus": 1})),
        tool_call_request(7, "xxt_run_status", json!({"run": 987_654_321})),
        tool_call_request(8, "xxt_run_status", json!({"run": "r", "limit": 10})),
        tool_call_request(9, "xxt_run_status", json!({"limit": 0})),
        tool_call_request(10, "xxt_run_status", json!({"limit": 51})),
        tool_call_request(11, "xxt_run_status", json!({"cursor": "SENTINEL-CURSOR"})),
    ]
    .join("\n");
    let mut live = LiveMcp::start(
        &home,
        &["--server", &base, "--key-file", &key_text, "mcp"],
        &format!("{input}\n"),
    );
    live.read_until_ids(
        &[1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11],
        Duration::from_secs(10),
    );
    let output = live.wait();
    let responses = parse_protocol_lines(&output);
    for id in 1..=11 {
        let (status, envelope) = tool_text(find_id(&responses, id));
        assert_eq!(status, "error", "id={id} 应返回工具错误");
        assert_eq!(envelope["schema_version"], "xxt.error/v1", "id={id}");
        assert_eq!(envelope["ok"], json!(false), "id={id}");
        assert_eq!(envelope["error"]["code"], json!("InvalidArgs"), "id={id}");
    }
    assert_eq!(
        server.state.request_count(),
        0,
        "参数非法时不得向远程服务发任何请求"
    );
    let combined = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(!combined.contains("SENTINEL"), "错误输出不得回显实参原值");
    assert!(
        !combined.contains("987654321"),
        "错误输出不得回显数字实参原值"
    );
    assert!(
        combined.contains("仅接受 after、run、timeout"),
        "events.wait 应为固定字段级提示：{combined}"
    );
    assert!(
        combined.contains("仅接受 run、limit、cursor"),
        "run.status 应为固定字段级提示：{combined}"
    );
}

#[test]
fn stdin_eof_aborts_hanging_long_calls_quickly() {
    let home = TempHome::new("eof-local-hang");
    let profile_id = home.seed_profile("13800000000", "测试用户");
    let profile = profile_id.to_string();
    let input = format!(
        "{}\n",
        tool_call_request(1, "xxt_events_wait", json!({"timeout": 30}))
    );
    let started = Instant::now();
    let output = home.run_mcp(&["--profile", &profile, "mcp"], &input);
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "EOF 后长调用应快速中止，实际 {:?}",
        started.elapsed()
    );
    let responses = parse_protocol_lines(&output);
    assert!(
        responses.is_empty(),
        "被中止的长调用不应写出响应：{responses:?}"
    );

    let server = MockServer::start(MockOptions {
        events_delay: Duration::from_secs(3),
        ..Default::default()
    });
    let remote_home = TempHome::new("eof-remote-hang");
    let key = write_remote_key(&remote_home);
    let key_text = key.to_string_lossy().to_string();
    let base = server.base_url();
    let input = format!(
        "{}\n",
        tool_call_request(1, "xxt_events_wait", json!({"timeout": 30}))
    );
    let started = Instant::now();
    let output = remote_home.run_mcp(&["--server", &base, "--key-file", &key_text, "mcp"], &input);
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "EOF 后远程长调用应快速中止，实际 {:?}",
        started.elapsed()
    );
    let responses = parse_protocol_lines(&output);
    assert!(
        responses.is_empty(),
        "被中止的远程长调用不应写出响应：{responses:?}"
    );
}

#[test]
fn tool_calls_are_bounded_and_control_requests_stay_responsive() {
    let gate = Arc::new(Gate::new());
    let server = MockServer::start(MockOptions {
        gate: Some(Arc::clone(&gate)),
        ..Default::default()
    });
    let home = TempHome::new("bounded-remote");
    let key = write_remote_key(&home);
    let key_text = key.to_string_lossy().to_string();
    let base = server.base_url();
    let mut lines: Vec<String> = (1..=24)
        .map(|id| tool_call_request(id, "xxt_remote_echo", json!({"value": id})))
        .collect();
    lines.push(request(100, "ping", json!({})));
    lines.push(request(101, "tools/list", json!({})));
    let input = format!("{}\n", lines.join("\n"));
    let mut live = LiveMcp::start(
        &home,
        &["--server", &base, "--key-file", &key_text, "mcp"],
        &input,
    );
    live.read_until_ids(&[100, 101], Duration::from_secs(5));
    assert!(
        !live
            .received
            .iter()
            .any(|response| (1..=24).contains(&response["id"].as_i64().unwrap_or(-1))),
        "门未放行前不应有 tools/call 响应：{:?}",
        live.received
    );
    assert!(
        server.state.wait_for_active(16, Duration::from_secs(5)),
        "应达到 16 个在途 tools/call，实际 {}",
        server.state.active_commands()
    );
    assert_eq!(server.state.active_commands(), 16);
    assert_eq!(server.state.command_started(), 16);
    assert!(server.state.max_active_commands() <= 16);

    gate.release();
    let mut expected: Vec<i64> = (1..=24).collect();
    expected.extend([100, 101]);
    live.read_until_ids(&expected, Duration::from_secs(10));
    let output = live.wait();
    let responses = parse_protocol_lines(&output);
    assert_eq!(responses.len(), 26);
    for id in 1..=24 {
        let (status, value) = tool_text(find_id(&responses, id));
        assert_eq!(status, "ok", "id={id}");
        assert_eq!(value["command"], "remote.echo");
    }
    assert_eq!(server.state.command_started(), 24);
    assert!(server.state.max_active_commands() <= 16);

    let overflow_home = TempHome::new("bounded-local-overflow");
    let profile_id = overflow_home.seed_profile("13800000000", "测试用户");
    let profile = profile_id.to_string();
    let mut lines: Vec<String> = (1..=300)
        .map(|id| tool_call_request(id, "xxt_events_wait", json!({"timeout": 30})))
        .collect();
    lines.push(request(1000, "ping", json!({})));
    let input = format!("{}\n", lines.join("\n"));
    let mut live = LiveMcp::start(&overflow_home, &["--profile", &profile, "mcp"], &input);
    let mut busy_ids: Vec<i64> = (273..=300).collect();
    busy_ids.push(1000);
    live.read_until_ids(&busy_ids, Duration::from_secs(10));
    for id in 273..=300 {
        let response = live
            .received
            .iter()
            .find(|response| response["id"] == json!(id))
            .unwrap_or_else(|| panic!("缺少繁忙响应 id={id}"));
        assert_eq!(response["error"]["code"], json!(-32603), "id={id}");
        assert!(
            response["error"]["message"]
                .as_str()
                .unwrap_or_default()
                .contains("繁忙"),
            "id={id} 应为繁忙错误：{response}"
        );
    }
    assert_eq!(
        live.received
            .iter()
            .find(|response| response["id"] == json!(1000))
            .expect("缺少 ping 响应")["result"],
        json!({})
    );
    assert!(
        !live.received.iter().any(|response| {
            response["id"]
                .as_i64()
                .is_some_and(|id| (1..=272).contains(&id))
        }),
        "长调用在 EOF 前不应完成"
    );
    let started = Instant::now();
    live.close_stdin();
    let output = live.wait();
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "EOF 后排队与在途长调用应快速中止，实际 {:?}",
        started.elapsed()
    );
    assert_eq!(output.status.code(), Some(0));
}
