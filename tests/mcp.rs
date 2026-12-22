//! `xxt mcp` MCP stdio 服务端测试：协议握手、错误映射、并发与本地 / 远程命令分发。
//! 全部使用独立临时 XXT_HOME 与 loopback，不访问真实账号或外网。

use std::io::{BufRead as _, BufReader, ErrorKind, Read as _, Write as _};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::PathBuf;
use std::process::{Child, ChildStdin, Command, Output, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicUsize, Ordering};
use std::sync::{mpsc, Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use serde_json::{json, Value};

use xxt::kernel::config::Locations;
use xxt::kernel::registry::Registry;
use xxt::kernel::store::{ApiScope, NewProfile, Store};
use xxt::kernel::unix_now;
use xxt::packs;
use xxt::serve::{create_key, start_serve, ServeOptions};

const EXE: &str = env!("CARGO_BIN_EXE_xxt");
static NEXT_CASE: AtomicU32 = AtomicU32::new(0);

macro_rules! check {
    ($($cond:expr);+ $(;)?) => { $(assert!($cond);)+ };
}

// 测试基础设施集中在此宏体，保留手工紧凑排版。
macro_rules! items { ($($item:item)*) => { $($item)* }; }

items! {
struct TempHome { path: PathBuf }

impl TempHome {
    fn new(tag: &str) -> Self {
        let id = NEXT_CASE.fetch_add(1, Ordering::SeqCst);
        let path = std::env::temp_dir().join(format!("xxt-mcp-{}-{tag}-{id}", std::process::id()));
        let _ = std::fs::remove_dir_all(&path); std::fs::create_dir_all(&path).expect("temp dir");
        Self { path }
    }
    fn seed_profile(&self, phone: &str, name: &str) -> i64 {
        let dir = Locations::discover(Some(&self.path), None).expect("dir");
        let mut store = Store::open(dir.db_file()).expect("store");
        let profile = NewProfile { phone: phone.into(), name: name.into(), uid: "u1".into(),
            fid: "f1".into(), cookie_blob_enc: Vec::new() };
        store.create_profile(profile, unix_now()).expect("seed").id
    }
    fn command(&self, args: &[&str]) -> Command {
        let mut command = Command::new(EXE);
        command.args(args).env("XXT_HOME", &self.path);
        command.env_remove("XXT_API_KEY").env("XXT_LOG", "info");
        command
    }
    fn run_mcp(&self, args: &[&str], input: &str) -> Output { self.run_mcp_bytes(args, input.as_bytes()) }
    fn run_mcp_bytes(&self, args: &[&str], input: &[u8]) -> Output {
        let mut command = self.command(args);
        command.stdin(Stdio::piped()).stdout(Stdio::piped()); command.stderr(Stdio::piped());
        let mut child = command.spawn().expect("spawn mcp");
        let mut stdin = child.stdin.take().expect("stdin pipe");
        stdin.write_all(input).expect("write stdin"); stdin.flush().expect("flush stdin");
        drop(stdin); child.wait_with_output().expect("wait mcp")
    }
}

impl Drop for TempHome {
    fn drop(&mut self) { let _ = std::fs::remove_dir_all(&self.path); }
}

/// 保持 stdin 打开的 MCP 子进程，用于读取部分响应后再关闭输入。
struct LiveMcp {
    child: Child, stdin: Option<ChildStdin>, lines: mpsc::Receiver<String>,
    stdout_reader: JoinHandle<()>, stderr_path: PathBuf, received: Vec<Value>,
}

impl LiveMcp {
    fn start(home: &TempHome, args: &[&str], input: &str) -> Self {
        let stderr_path = home.path.join("mcp-stderr.log");
        let stderr = std::fs::File::create(&stderr_path).expect("stderr file");
        let mut command = home.command(args);
        command.stdin(Stdio::piped()).stdout(Stdio::piped()); command.stderr(Stdio::from(stderr));
        let mut child = command.spawn().expect("spawn mcp");
        let mut stdin = child.stdin.take().expect("stdin pipe");
        stdin.write_all(input.as_bytes()).expect("write stdin"); stdin.flush().expect("flush stdin");
        let (tx, rx) = mpsc::channel();
        let stdout = child.stdout.take().expect("stdout pipe");
        let stdout_reader = thread::spawn(move || {
            for line in BufReader::new(stdout).lines().map_while(Result::ok) {
                if tx.send(line).is_err() { break; }
            }
        });
        let stdin = Some(stdin);
        Self { child, stdin, lines: rx, stdout_reader, stderr_path, received: Vec::new() }
    }
    fn read_until_ids(&mut self, ids: &[i64], timeout: Duration) {
        let deadline = Instant::now() + timeout;
        while !has_ids(&self.received, ids) {
            let left = deadline.saturating_duration_since(Instant::now());
            assert!(!left.is_zero(), "timeout waiting id={ids:?}");
            let line = self.lines.recv_timeout(left).expect("recv response");
            self.received.push(serde_json::from_str(&line).expect("json line"));
        }
    }
    fn wait(mut self) -> Output {
        self.stdin = None;
        let status = self.child.wait().expect("wait mcp");
        let _ = self.stdout_reader.join();
        while let Ok(line) = self.lines.try_recv() {
            if let Ok(value) = serde_json::from_str(&line) { self.received.push(value); }
        }
        let mut stdout = String::new();
        for value in &self.received { stdout.push_str(&value.to_string()); stdout.push('\n'); }
        let stderr = std::fs::read(&self.stderr_path).unwrap_or_default();
        Output { status, stdout: stdout.into_bytes(), stderr }
    }
}

fn has_id(received: &[Value], id: i64) -> bool { received.iter().any(|r| r["id"] == id) }
fn has_ids(received: &[Value], ids: &[i64]) -> bool { ids.iter().all(|id| has_id(received, *id)) }

fn write_remote_key(home: &TempHome) -> String {
    let path = home.path.join("api-key.txt");
    std::fs::write(&path, "mcp-mock-key").expect("write key");
    path.to_string_lossy().to_string()
}

fn request(id: i64, method: &str, params: Value) -> String {
    json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}).to_string()
}
fn tool_call_request(id: i64, tool: &str, arguments: Value) -> String {
    request(id, "tools/call", json!({"name": tool, "arguments": arguments}))
}
fn init_request(id: i64, version: &str) -> String {
    let params = json!({"protocolVersion": version, "capabilities": {}, "clientInfo": {"name": "test", "version": "1"}});
    request(id, "initialize", params)
}
fn remote_args<'a>(base: &'a str, key: &'a str) -> [&'a str; 5] { ["--server", base, "--key-file", key, "mcp"] }
fn script(lines: &[String]) -> String { format!("{}\n", lines.join("\n")) }
fn run_cli(home: &TempHome, args: &[&str]) -> Output {
    let mut command = home.command(args);
    command.stdin(Stdio::null()); command.output().expect("run cli")
}
fn parse_protocol_lines(output: &Output) -> Vec<Value> {
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(0), "mcp exit: {stderr}");
    let stdout = std::str::from_utf8(&output.stdout).expect("stdout UTF-8");
    let mut values = Vec::new();
    for line in stdout.lines() {
        assert!(!line.trim().is_empty(), "empty stdout line");
        let value: Value = serde_json::from_str(line).expect("json line");
        if let Value::Array(items) = &value {
            check! { !items.is_empty(); items.iter().all(|item| item["jsonrpc"] == "2.0") }
        } else { assert_eq!(value["jsonrpc"], "2.0", "response line"); }
        values.push(value);
    }
    values
}
fn find_id(responses: &[Value], id: i64) -> &Value {
    responses.iter().find(|r| r["id"] == id).unwrap_or_else(|| panic!("missing id={id}"))
}
fn parse_error_ids(responses: &[Value]) -> Vec<Value> {
    let is_parse = |r: &&Value| r["error"]["code"] == -32700;
    responses.iter().filter(is_parse).map(|r| r["id"].clone()).collect()
}
fn tool_payload(response: &Value) -> (bool, Value) {
    let result = &response["result"];
    assert!(result["isError"].is_boolean(), "missing isError: {response}");
    let text = result["content"][0]["text"].as_str().expect("text");
    (result["isError"] == true, serde_json::from_str(text).expect("text json"))
}
fn tool_ok(response: &Value) -> Value {
    let (is_error, value) = tool_payload(response);
    assert!(!is_error, "expected ok: {response}"); value
}
fn tool_err(response: &Value) -> Value {
    let (is_error, value) = tool_payload(response);
    assert!(is_error, "expected error: {response}"); value
}
fn assert_tool_error(response: &Value, code: &str) {
    let err = tool_err(response);
    check! { err["schema_version"] == "xxt.error/v1"; err["ok"] == false; err["error"]["code"] == code }
}
fn assert_initialize(response: &Value, version: &str) {
    let init = &response["result"];
    check! {
        init["protocolVersion"] == version; init["serverInfo"]["name"] == "xxt";
        init["serverInfo"]["version"].is_string(); init["instructions"].is_string();
        init["capabilities"]["tools"]["listChanged"] == false
    }
}
fn assert_tools_list(response: &Value) {
    let tools = response["result"]["tools"].as_array().expect("tools");
    assert_eq!(tools.len(), 30);
    let mut names = Vec::new();
    for tool in tools {
        let name = tool["name"].as_str().expect("name");
        names.push(name.to_string());
        let schema = &tool["inputSchema"];
        check! {
            name.starts_with("xxt_") && !name.contains('.');
            name.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_');
            schema["type"] == "object" && schema["additionalProperties"] == false;
            tool["annotations"]["readOnlyHint"].is_boolean(); tool["annotations"]["destructiveHint"].is_boolean();
            tool["annotations"]["idempotentHint"].is_boolean(); tool.get("outputSchema").is_none();
            tool["description"].as_str().expect("description").contains("命令 id:")
        }
    }
    names.sort_unstable(); names.dedup();
    assert_eq!(names.len(), 30, "duplicate tools");
    let expected = ["xxt_manifest", "xxt_schema", "xxt_account_login", "xxt_account_status",
        "xxt_temp_clean", "xxt_events_wait", "xxt_homework_result"];
    for name in expected { assert!(names.iter().any(|n| n == name), "missing {name}"); }
    assert!(!response.to_string().contains("__worker"));
}
fn output_text(output: &Output) -> String {
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    format!("{stdout}{stderr}")
}

#[derive(Clone, Default)]
struct MockOptions { gate: Option<Arc<Gate>>, events_delay: Duration }

#[derive(Default)]
struct Gate { released: Mutex<bool>, ready: Condvar }

impl Gate {
    fn release(&self) { *self.released.lock().expect("gate") = true; self.ready.notify_all(); }
    fn wait(&self) {
        let released = self.released.lock().expect("gate");
        let _guard = self.ready.wait_while(released, |r| !*r).expect("gate");
    }
}

struct MockState {
    manifest: Value, requests: Mutex<Vec<(String, String)>>,
    command_started: AtomicUsize, active_commands: AtomicUsize, max_active_commands: AtomicUsize,
    gate: Option<Arc<Gate>>, events_delay: Duration,
}

impl MockState {
    fn request_count(&self) -> usize { self.requests.lock().expect("requests").len() }
    fn saw_request(&self, method: &str, path: &str) -> bool {
        let reqs = self.requests.lock().expect("requests");
        reqs.iter().any(|(m, p)| m == method && p == path)
    }
    fn wait_for_active(&self, expected: usize, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        let active = || self.active_commands.load(Ordering::SeqCst);
        while active() < expected && Instant::now() < deadline { thread::sleep(Duration::from_millis(10)); }
        active() >= expected
    }
}

struct MockServer { addr: SocketAddr, stop: Arc<AtomicBool>, join: Option<JoinHandle<()>>, state: Arc<MockState> }

impl MockServer {
    fn start(options: MockOptions) -> Self {
        let registry = Registry::builtin_with(packs::commands()).expect("registry");
        let mut manifest = serde_json::to_value(registry.manifest()).expect("manifest");
        let mut extra = manifest["commands"][0].clone();
        extra["id"] = json!("remote.echo"); extra["cli"] = json!(["remote", "echo"]);
        extra["summary"] = json!("远程独有命令（mock）"); extra["requires_profile"] = json!(false);
        extra["args"]["command"] = json!("remote.echo"); extra["output"]["command"] = json!("remote.echo");
        manifest["commands"].as_array_mut().expect("commands").push(extra);
        let state = Arc::new(MockState {
            manifest, requests: Mutex::new(Vec::new()), command_started: AtomicUsize::new(0),
            active_commands: AtomicUsize::new(0), max_active_commands: AtomicUsize::new(0),
            gate: options.gate, events_delay: options.events_delay,
        });
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind mock");
        listener.set_nonblocking(true).expect("nonblocking");
        let addr = listener.local_addr().expect("mock addr");
        let stop = Arc::new(AtomicBool::new(false));
        let (stop_thread, state_thread) = (Arc::clone(&stop), Arc::clone(&state));
        let join = thread::spawn(move || {
            while !stop_thread.load(Ordering::SeqCst) {
                match listener.accept() {
                    Ok((stream, _)) => {
                        let _ = stream.set_nonblocking(false);
                        let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
                        let state = Arc::clone(&state_thread);
                        thread::spawn(move || handle_mock_connection(stream, state));
                    }
                    Err(e) if e.kind() == ErrorKind::WouldBlock => thread::sleep(Duration::from_millis(5)),
                    Err(_) => break,
                }
            }
        });
        Self { addr, stop, join: Some(join), state }
    }
    fn base_url(&self) -> String { format!("http://{}", self.addr) }
}

impl Drop for MockServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(join) = self.join.take() { let _ = join.join(); }
    }
}

fn start_mock_with_key(tag: &str, options: MockOptions) -> (MockServer, TempHome, String) {
    let server = MockServer::start(options);
    let home = TempHome::new(tag);
    let key = write_remote_key(&home);
    (server, home, key)
}

fn read_mock_request(stream: &mut TcpStream) -> Option<(String, String, Vec<u8>)> {
    let mut reader = BufReader::new(stream);
    let mut line = String::new();
    reader.read_line(&mut line).ok()?;
    let mut parts = line.split_whitespace();
    let method = parts.next()?.to_string(); let target = parts.next()?.to_string();
    let mut len = 0usize;
    loop {
        line.clear(); reader.read_line(&mut line).ok()?;
        if line == "\r\n" || line.is_empty() { break; }
        if let Some((k, v)) = line.split_once(':') {
            if k.trim().eq_ignore_ascii_case("content-length") { len = v.trim().parse().ok()?; }
        }
    }
    let mut body = vec![0u8; len];
    reader.read_exact(&mut body).ok()?;
    Some((method, target, body))
}

fn write_mock_response(stream: &mut TcpStream, status: u16, body: &Value) {
    let body = body.to_string();
    let reason = if status == 200 { "OK" } else { "Not Found" };
    let head = format!("HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", body.len());
    let _ = write!(stream, "{head}{body}"); let _ = stream.flush();
}

fn handle_mock_connection(mut stream: TcpStream, state: Arc<MockState>) {
    let Some((method, target, body)) = read_mock_request(&mut stream) else { return; };
    let path = target.split('?').next().unwrap().to_string();
    let req = (method.clone(), path.clone());
    state.requests.lock().expect("requests").push(req);
    let schema = json!({"schema_version": "xxt.schema/v1", "id": "remote.echo", "output": {"type": "object"}, "args": {"type": "object", "properties": {"value": {"type": "string"}}, "additionalProperties": false}});
    let events = json!({"schema_version": "xxt.events/v1", "events": [], "next_cursor": 0});
    let not_found = json!({"schema_version": "xxt.error/v1", "ok": false, "error": {"code": "UnknownCommand", "message": "mock 路由不存在", "retryable": false}});
    let (status, response) = match (method.as_str(), path.as_str()) {
        ("GET", "/v1/manifest") => (200, state.manifest.clone()),
        ("GET", "/v1/schema/remote.echo") => (200, schema),
        ("POST", "/v1/commands/remote.echo") => {
            state.command_started.fetch_add(1, Ordering::SeqCst);
            let active = state.active_commands.fetch_add(1, Ordering::SeqCst) + 1;
            state.max_active_commands.fetch_max(active, Ordering::SeqCst);
            let _ = state.gate.as_deref().map(Gate::wait);
            state.active_commands.fetch_sub(1, Ordering::SeqCst);
            let parsed: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
            let value = parsed.get("value").cloned().unwrap_or(Value::Null);
            let result = json!({"schema_version": "xxt.result/v1", "ok": true, "command": "remote.echo", "data": {"value": value}});
            (200, result)
        }
        ("GET", "/v1/events") => {
            if !state.events_delay.is_zero() { thread::sleep(state.events_delay); }
            (200, events)
        }
        _ => (404, not_found),
    };
    write_mock_response(&mut stream, status, &response);
}
}

#[test]
#[rustfmt::skip]
fn stdio_handshake_errors_batch_local_manifest_and_version_negotiation() {
    let home = TempHome::new("handshake");
    let batch = json!([{"jsonrpc": "2.0", "id": 8, "method": "ping"},
        {"jsonrpc": "2.0", "method": "notifications/initialized"}]);
    let lines = [
        init_request(1, "2025-06-18"), json!({"jsonrpc": "2.0", "method": "notifications/initialized"}).to_string(),
        request(2, "ping", json!({})), request(3, "tools/list", json!({})),
        tool_call_request(4, "xxt_manifest", json!({})), request(5, "vendored/unknown", json!({})),
        tool_call_request(6, "xxt_unknown_tool", json!({})), request(7, "tools/call", json!({"name": 123})),
        "{not valid json".to_string(), json!({"jsonrpc": "2.0", "method": "unknown/notification"}).to_string(),
        batch.to_string(), "[]".to_string(), json!({"jsonrpc": "2.0", "id": 9, "method": 5}).to_string(),
        tool_call_request(10, "xxt_account_status", json!({"probe": false})), tool_call_request(11, "xxt_events_wait", json!({"timeout": 0})),
        init_request(12, "2025-11-25"), init_request(13, "2025-06-18"), init_request(14, "2025-03-26"),
        init_request(15, "2024-11-05"), init_request(16, "1999-01-01"),
        request(17, "initialize", json!({"protocolVersion": "2025-06-18"})),
    ];
    let output = home.run_mcp(&["mcp"], &script(&lines));
    let responses = parse_protocol_lines(&output);
    assert_initialize(find_id(&responses, 1), "2025-06-18");
    assert_eq!(find_id(&responses, 2)["result"], json!({}));
    assert_tools_list(find_id(&responses, 3));
    let manifest = tool_ok(find_id(&responses, 4));
    check! {
        manifest["schema_version"] == "xxt.manifest/v1"; manifest["commands"].as_array().unwrap().len() == 30;
        !manifest.to_string().contains("__worker")
    }
    let err_code = |id: i64| find_id(&responses, id)["error"]["code"].clone();
    check! { err_code(5) == -32601; err_code(6) == -32602; err_code(7) == -32602; err_code(9) == -32602 }
    let batch_items = responses.iter().find_map(Value::as_array).expect("batch");
    check! { batch_items.len() == 1; batch_items[0]["id"] == 8; batch_items[0]["result"] == json!({}) }
    assert_eq!(parse_error_ids(&responses), vec![Value::Null]);
    let nulls: Vec<&Value> = responses.iter().filter(|r| r["id"].is_null()).collect();
    let empty = *nulls.iter().find(|r| r["error"]["code"] == -32602).expect("empty batch");
    assert!(empty["error"]["message"].is_string());
    let status = tool_ok(find_id(&responses, 10));
    check! { status["schema_version"] == "xxt.account-status/v1"; status["profiles"] == json!([]) }
    assert_tool_error(find_id(&responses, 11), "ProfileRequired");
    let versions = ["2025-11-25", "2025-06-18", "2025-03-26", "2024-11-05"];
    for (i, v) in versions.iter().enumerate() { assert_initialize(find_id(&responses, 12 + i as i64), v); }
    assert_initialize(find_id(&responses, 16), "2025-11-25");
    assert_initialize(find_id(&responses, 17), "2025-06-18");
    assert_eq!(responses.len(), 19); // notifications/initialized 与未知通知无响应
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.trim().is_empty() || !stderr.contains("not valid json"));
}

#[test]
#[rustfmt::skip]
fn invalid_utf8_and_oversized_lines_do_not_crash_server() {
    let home = TempHome::new("bytes");
    let mut input = b"\xff\xfe\n".to_vec();
    input.extend(std::iter::repeat_n(b'a', 8 * 1024 * 1024 + 8));
    input.extend_from_slice(b"\n"); input.extend_from_slice(request(1, "ping", json!({})).as_bytes()); input.extend_from_slice(b"\n");
    let responses = parse_protocol_lines(&home.run_mcp_bytes(&["mcp"], &input));
    assert_eq!(parse_error_ids(&responses), vec![Value::Null, Value::Null]);
    assert_eq!(find_id(&responses, 1)["result"], json!({}));
}

#[test]
#[rustfmt::skip]
fn local_tools_call_with_profile_masking_and_concurrent_ping() {
    let home = TempHome::new("local-profile");
    let profile = home.seed_profile("13800000000", "测试用户").to_string();
    let login = json!({"phone": "13800000000", "password": "SENTINEL-PASSWORD-123", "bogus": 1});
    let lines = [
        tool_call_request(1, "xxt_account_status", json!({"probe": false})),
        tool_call_request(2, "xxt_temp_clean", json!({"dry_run": true})),
        tool_call_request(3, "xxt_schema", json!({"id": "temp.clean"})),
        tool_call_request(4, "xxt_account_login", login),
        tool_call_request(5, "xxt_events_wait", json!({"timeout": 1})), request(6, "ping", json!({})),
    ];
    let args = ["--profile", &profile, "mcp"];
    let mut live = LiveMcp::start(&home, &args, &script(&lines));
    live.read_until_ids(&[1, 2, 3, 4, 5, 6], Duration::from_secs(10));
    let output = live.wait(); let responses = parse_protocol_lines(&output);
    let pos = |id: i64| responses.iter().position(|r| r["id"] == id).unwrap();
    assert!(pos(6) < pos(5), "ping blocked: {responses:?}");
    let status = tool_ok(find_id(&responses, 1));
    check! { status["schema_version"] == "xxt.account-status/v1"; status["profiles"].as_array().unwrap().len() == 1;
        !status.to_string().contains("13800000000") }
    let clean = tool_ok(find_id(&responses, 2));
    check! { clean["schema_version"] == "xxt.result/v1"; clean["ok"] == true }
    let schema = tool_ok(find_id(&responses, 3));
    check! { schema["schema_version"] == "xxt.schema/v1"; schema["id"] == "temp.clean" }
    assert_tool_error(find_id(&responses, 4), "InvalidArgs");
    let events = tool_ok(find_id(&responses, 5));
    assert_eq!(events["schema_version"], "xxt.events/v1");
    let combined = output_text(&output);
    check! { !combined.contains("SENTINEL-PASSWORD-123"); !combined.contains("13800000000") }
}

#[test]
#[rustfmt::skip]
fn remote_mcp_uses_existing_client_routes_and_restores_errors() {
    let dir = TempHome::new("remote-server");
    let locations = Locations::discover(Some(&dir.path), None).expect("dir");
    let mut options = ServeOptions::from_locations(locations.clone());
    options.listen = Some("127.0.0.1:0".parse().expect("listen")); options.metrics = false;
    let runtime = tokio::runtime::Builder::new_multi_thread().enable_all().build().expect("runtime");
    let handle = runtime.block_on(start_serve(options)).expect("serve");
    let profile = dir.seed_profile("13800000000", "测试用户").to_string();
    let mut store = Store::open(locations.db_file()).expect("store");
    let scopes = [ApiScope::Read, ApiScope::Act];
    let key = create_key(&mut store, "mcp-test", &scopes, None, unix_now()).expect("key").key;
    let key_path = dir.path.join("api-key.txt");
    std::fs::write(&key_path, key).expect("write key"); let key = key_path.to_string_lossy().to_string();
    let base = handle.base_url();
    let home = TempHome::new("remote-client");
    let lines = [
        init_request(1, "2025-06-18"), request(2, "tools/list", json!({})),
        tool_call_request(3, "xxt_manifest", json!({})),
        tool_call_request(4, "xxt_account_status", json!({"probe": false})),
        tool_call_request(5, "xxt_schema", json!({"id": "temp.clean"})),
    ];
    let args = ["--profile", &profile, "--server", &base, "--key-file", &key, "mcp"];
    let responses = parse_protocol_lines(&home.run_mcp(&args, &script(&lines)));
    assert_tools_list(find_id(&responses, 2));
    let manifest = tool_ok(find_id(&responses, 3));
    check! { manifest["schema_version"] == "xxt.manifest/v1"; manifest["commands"].as_array().unwrap().len() == 30 }
    let status = tool_ok(find_id(&responses, 4));
    check! { status["schema_version"] == "xxt.account-status/v1"; status["profiles"].as_array().unwrap().len() == 1;
        !status.to_string().contains("13800000000") }
    let schema = tool_ok(find_id(&responses, 5));
    check! { schema["schema_version"] == "xxt.schema/v1"; schema["id"] == "temp.clean" }
    // 不传 --profile：服务端 account.status 以 HTTP 来源要求 profile，远程错误信封被还原。
    let error_home = TempHome::new("remote-error");
    let line = tool_call_request(1, "xxt_account_status", json!({"probe": false}));
    let out = error_home.run_mcp(&remote_args(&base, &key), &script(&[line]));
    let error_responses = parse_protocol_lines(&out);
    assert_tool_error(find_id(&error_responses, 1), "ProfileRequired");
    runtime.block_on(handle.shutdown_and_wait()).expect("serve");
}

#[test]
#[rustfmt::skip]
fn cli_help_lists_mcp_without_changing_agent_manifest() {
    let home = TempHome::new("help");
    let help = run_cli(&home, &["--help"]);
    assert_eq!(help.status.code(), Some(0));
    assert!(String::from_utf8_lossy(&help.stdout).contains("mcp"));
    let subhelp = run_cli(&home, &["mcp", "--help"]);
    assert_eq!(subhelp.status.code(), Some(0));
    let text = String::from_utf8_lossy(&subhelp.stdout);
    for flag in ["--profile", "--data-dir", "--config", "--server", "--key-file", "--allow-insecure"] {
        assert!(text.contains(flag), "missing {flag}");
    }
    let manifest = run_cli(&home, &["manifest"]);
    assert_eq!(manifest.status.code(), Some(0));
    let value: Value = serde_json::from_slice(&manifest.stdout).expect("manifest");
    let stdout = String::from_utf8_lossy(&manifest.stdout);
    check! { value["commands"].as_array().unwrap().len() == 30; stdout.trim().lines().count() == 1;
        !home.path.join("__worker").exists() }
}

#[rustfmt::skip]
fn assert_startup_failure(home: &TempHome, args: &[&str], needles: &[&str]) {
    let output = home.run_mcp(args, "");
    let stderr = String::from_utf8_lossy(&output.stderr);
    check! { output.stdout.is_empty(); !output.status.success(); !stderr.trim().is_empty();
        needles.iter().any(|needle| stderr.contains(needle)) }
}

#[test]
#[rustfmt::skip]
fn startup_failures_keep_stdout_empty_and_report_stderr() {
    let no_key = TempHome::new("startup-remote-no-key");
    assert_startup_failure(&no_key, &["--server", "http://127.0.0.1:1", "mcp"], &["XXT_API_KEY", "--key-file", "密钥"]);
    let clap = TempHome::new("startup-clap");
    assert_startup_failure(&clap, &["--json", "mcp", "--definitely-unknown"], &["--json", "mcp"]);
    let key_only = TempHome::new("startup-key-without-server");
    let key = write_remote_key(&key_only);
    assert_startup_failure(&key_only, &["--key-file", &key, "mcp"], &["--server"]);
    let store = TempHome::new("startup-store-fail");
    std::fs::create_dir(store.path.join("xxt.db")).expect("xxt.db dir");
    assert_startup_failure(&store, &["mcp"], &["数据库", "xxt.db"]);
}

#[test]
#[rustfmt::skip]
fn remote_manifest_extra_tool_and_strict_arg_validation() {
    let (server, home, key) = start_mock_with_key("remote-extra-tool", MockOptions::default());
    let base = server.base_url(); let args = remote_args(&base, &key);
    let invalid = [
        tool_call_request(1, "xxt_events_wait", json!({"after": "SENTINEL-AFTER"})),
        tool_call_request(2, "xxt_events_wait", json!({"after": 1, "bogus": true})),
        tool_call_request(3, "xxt_events_wait", json!({"timeout": 61})), tool_call_request(4, "xxt_events_wait", json!({"timeout": 4_294_967_296_u64})),
        tool_call_request(5, "xxt_events_wait", json!({"after": -1})), tool_call_request(6, "xxt_run_status", json!({"bogus": 1})),
        tool_call_request(7, "xxt_run_status", json!({"run": 987_654_321})), tool_call_request(8, "xxt_run_status", json!({"run": "r", "limit": 10})),
        tool_call_request(9, "xxt_run_status", json!({"limit": 0})), tool_call_request(10, "xxt_run_status", json!({"limit": 51})),
        tool_call_request(11, "xxt_run_status", json!({"cursor": "SENTINEL-CURSOR"})),
    ];
    let ids: Vec<i64> = (1..=11).collect();
    let mut live = LiveMcp::start(&home, &args, &script(&invalid));
    live.read_until_ids(&ids, Duration::from_secs(10));
    let output = live.wait(); let responses = parse_protocol_lines(&output);
    for id in 1..=11 { assert_tool_error(find_id(&responses, id), "InvalidArgs"); }
    assert_eq!(server.state.request_count(), 0, "HTTP before validation");
    let combined = output_text(&output);
    check! { !combined.contains("SENTINEL"); !combined.contains("987654321");
        combined.contains("仅接受 after、run、timeout"); combined.contains("仅接受 run、limit、cursor") }
    let lines = [
        request(12, "tools/list", json!({})), tool_call_request(13, "xxt_remote_echo", json!({"value": "hi"})),
        tool_call_request(14, "xxt_schema", json!({"id": "remote.echo"})), tool_call_request(15, "xxt_schema", json!({"id": "remote.unknown"})),
    ];
    let mut live = LiveMcp::start(&home, &args, &script(&lines));
    live.read_until_ids(&[12, 13, 14, 15], Duration::from_secs(10));
    let output = live.wait(); let responses = parse_protocol_lines(&output);
    let list = find_id(&responses, 12); let tools = list["result"]["tools"].as_array().expect("tools");
    assert_eq!(tools.len(), 31, "remote tools");
    let is_echo = |tool: &&Value| tool["name"] == "xxt_remote_echo";
    let extra = tools.iter().find(is_echo).expect("remote tool");
    assert!(extra["description"].as_str().expect("desc").contains("remote.echo"));
    let value = tool_ok(find_id(&responses, 13));
    check! { value["schema_version"] == "xxt.result/v1"; value["command"] == "remote.echo"; value["data"]["value"] == "hi" }
    assert!(server.state.saw_request("POST", "/v1/commands/remote.echo"));
    let schema = tool_ok(find_id(&responses, 14));
    check! { schema["schema_version"] == "xxt.schema/v1"; schema["id"] == "remote.echo" }
    assert!(server.state.saw_request("GET", "/v1/schema/remote.echo"));
    let envelope = tool_err(find_id(&responses, 15));
    assert_eq!(envelope["error"]["code"], "UnknownCommand");
    assert!(!server.state.saw_request("GET", "/v1/schema/remote.unknown"));
}

#[test]
#[rustfmt::skip]
fn stdin_eof_aborts_hanging_long_calls_quickly() {
    let line = tool_call_request(1, "xxt_events_wait", json!({"timeout": 30}));
    let input = script(&[line]);
    let home = TempHome::new("eof-local-hang");
    let profile = home.seed_profile("13800000000", "测试用户").to_string();
    let args = ["--profile", &profile, "mcp"];
    let started = Instant::now();
    let output = home.run_mcp(&args, &input);
    assert!(started.elapsed() < Duration::from_secs(2), "local EOF slow");
    assert!(parse_protocol_lines(&output).is_empty(), "local EOF output");
    let opts = MockOptions { events_delay: Duration::from_secs(3), ..Default::default() };
    let server = MockServer::start(opts);
    let remote = TempHome::new("eof-remote-hang");
    let key = write_remote_key(&remote); let base = server.base_url();
    let args = remote_args(&base, &key);
    let started = Instant::now();
    let output = remote.run_mcp(&args, &input);
    assert!(started.elapsed() < Duration::from_secs(2), "remote EOF slow");
    assert!(parse_protocol_lines(&output).is_empty(), "remote EOF output");
}

#[test]
#[rustfmt::skip]
fn tool_calls_are_bounded_and_control_requests_stay_responsive() {
    let gate = Arc::new(Gate::default());
    let opts = MockOptions { gate: Some(Arc::clone(&gate)), ..Default::default() };
    let server = MockServer::start(opts);
    let home = TempHome::new("bounded-remote");
    let key = write_remote_key(&home); let base = server.base_url();
    let args = remote_args(&base, &key);
    let mut lines: Vec<String> = (1..=24)
        .map(|id| tool_call_request(id, "xxt_remote_echo", json!({"value": id}))).collect();
    lines.push(request(100, "ping", json!({}))); lines.push(request(101, "tools/list", json!({})));
    let mut live = LiveMcp::start(&home, &args, &script(&lines));
    live.read_until_ids(&[100, 101], Duration::from_secs(5));
    check! { !live.received.iter().any(|r| r["id"].as_i64().is_some_and(|id| (1..=24).contains(&id))) }
    assert!(server.state.wait_for_active(16, Duration::from_secs(5)), "active < 16");
    check! {
        server.state.active_commands.load(Ordering::SeqCst) == 16;
        server.state.command_started.load(Ordering::SeqCst) == 16;
        server.state.max_active_commands.load(Ordering::SeqCst) <= 16
    }
    gate.release();
    let mut expected: Vec<i64> = (1..=24).collect(); expected.extend([100, 101]);
    live.read_until_ids(&expected, Duration::from_secs(10));
    let output = live.wait(); let responses = parse_protocol_lines(&output);
    assert_eq!(responses.len(), 26);
    for id in 1..=24 { assert_eq!(tool_ok(find_id(&responses, id))["command"], "remote.echo", "id={id}"); }
    check! { server.state.command_started.load(Ordering::SeqCst) == 24;
        server.state.max_active_commands.load(Ordering::SeqCst) <= 16 }
    let overflow = TempHome::new("bounded-local-overflow");
    let profile = overflow.seed_profile("13800000000", "测试用户").to_string();
    let mut lines: Vec<String> = (1..=300)
        .map(|id| tool_call_request(id, "xxt_events_wait", json!({"timeout": 30}))).collect();
    lines.push(request(1000, "ping", json!({})));
    let args = ["--profile", &profile, "mcp"];
    let mut live = LiveMcp::start(&overflow, &args, &script(&lines));
    let mut busy_ids: Vec<i64> = (273..=300).collect(); busy_ids.push(1000);
    live.read_until_ids(&busy_ids, Duration::from_secs(10));
    for id in 273..=300 {
        let err = &find_id(&live.received, id)["error"];
        check! { err["code"] == -32603; err["message"].as_str().unwrap_or_default().contains("繁忙") }
    }
    assert_eq!(find_id(&live.received, 1000)["result"], json!({}));
    check! { !live.received.iter().any(|r| r["id"].as_i64().is_some_and(|id| (1..=272).contains(&id))) }
    let started = Instant::now(); live.stdin = None;
    let output = live.wait();
    assert!(started.elapsed() < Duration::from_secs(2), "EOF slow");
    assert_eq!(output.status.code(), Some(0));
}
