#![cfg_attr(rustfmt, rustfmt::skip)]
//! v2 CLI 命令面与远程 CLI 的端到端测试：编译后的 xxt 二进制 + 独立 XXT_HOME，
//! 远程用例使用进程内 fake HTTP server，不访问外网。
use std::collections::HashMap;
use std::fs::File;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Output, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use xxt::kernel::config::Locations;
use xxt::kernel::registry::Registry;
use xxt::kernel::store::{NewProfile, Store};
use xxt::packs;
const EXE: &str = env!("CARGO_BIN_EXE_xxt");
const FAKE_KEY: &str = "xxt_test_fake_key_123456";
const ASSET_BYTES: &[u8] = b"xxt-cli-surface-asset-bytes";
const MISMATCH_ASSET_BYTES: &[u8] = b"xxt-cli-surface-mismatch-asset-bytes";
const OVERWRITE_ASSET_BYTES: &[u8] = b"xxt-cli-surface-overwrite-asset-bytes";
const CORRUPT_ASSET_BYTES: &[u8] = b"xxt-cli-surface-corrupt-asset-bytes";
const ALL_COMMANDS: &str = "account.doctor account.login account.status captcha.answer captcha.pending checkin.answer checkin.list checkin.location course.download course.list course.materials course.show events.wait homework.files homework.list homework.questions homework.result homework.show homework.submit manifest run.resume run.status schema study.answer study.claim study.files study.pause study.pending study.start temp.clean";
macro_rules! assert_err { ($out:expr, $code:expr, $exit:expr) => { assert_error(&$out, $code, $exit) }; }
macro_rules! err_msg { ($out:expr, $code:expr, $exit:expr, $needle:expr) => { check_err_msg(&$out, $code, $exit, $needle) }; }
macro_rules! ok_json { ($($tt:tt)*) => { json_response(200, &json!($($tt)*)) }; }
fn split_args(line: &str) -> Vec<&str> {
    line.split_whitespace().collect()
}
/// 按空白切分模板，`@` 依次替换为 values 中的原始参数（可含空格）。
fn fill<'a>(template: &'a str, values: &[&'a str]) -> Vec<&'a str> {
    let mut it = values.iter();
    template.split_whitespace().map(|t| if t == "@" { *it.next().expect("占位符不足") } else { t }).collect()
}
struct TempHome { path: PathBuf }
impl TempHome {
    fn new(tag: &str) -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let id = NEXT.fetch_add(1, Ordering::SeqCst);
        let name = format!("xxt-cli-surface-{}-{tag}-{id}", std::process::id());
        let path = std::env::temp_dir().join(name);
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).expect("创建临时 XXT_HOME 失败");
        Self { path }
    }
    fn path_str(&self) -> String { self.path.to_string_lossy().to_string() }
    fn command(&self, args: &[&str]) -> Command {
        let mut c = Command::new(EXE);
        c.args(args).env("XXT_HOME", &self.path).env_remove("XXT_API_KEY").stdin(Stdio::null());
        c
    }
    fn run(&self, args: &[&str]) -> Output { self.command(args).output().expect("执行 xxt 失败") }
    fn run_str(&self, line: &str) -> Output { self.run(&split_args(line)) }
    fn run_tpl<'a>(&self, template: &'a str, values: &[&'a str]) -> Output { self.run(&fill(template, values)) }
    fn write_file(&self, name: &str, content: &[u8]) -> PathBuf {
        let path = self.path.join(name);
        std::fs::write(&path, content).expect("写测试文件失败");
        path
    }
    fn write_str(&self, name: &str, content: &str) -> String {
        self.write_file(name, content.as_bytes()).to_string_lossy().to_string()
    }
    fn write_json(&self, name: &str, value: &Value) -> String {
        let text = serde_json::to_string(value).expect("序列化测试 JSON 失败");
        self.write_str(name, &text)
    }
    fn key_file(&self) -> String { self.write_str("key.txt", FAKE_KEY) }
    fn open_store(&self) -> Store {
        let locations = Locations::discover(Some(&self.path), None).expect("解析测试数据目录失败");
        Store::open(locations.db_file()).expect("打开测试 Store 失败")
    }
    fn seed_profile(&self, phone: &str, name: &str) -> i64 {
        let p = NewProfile { phone: phone.into(), name: name.into(), uid: "u1".into(),
            fid: "f1".into(), cookie_blob_enc: Vec::new() };
        self.open_store().create_profile(p, 1).expect("写入测试 profile 失败").id
    }
}
impl Drop for TempHome {
    fn drop(&mut self) { let _ = std::fs::remove_dir_all(&self.path); }
}
fn parse_single_json(text: &str) -> Value {
    let trimmed = text.trim();
    assert!(!trimmed.is_empty(), "JSON 输出为空");
    assert_eq!(trimmed.lines().count(), 1, "输出必须只有一个 JSON 对象：{trimmed}");
    serde_json::from_str(trimmed).unwrap_or_else(|err| panic!("非法 JSON：{err}；{trimmed}"))
}
fn assert_exit(output: &Output, code: i32) {
    let err = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(code), "{err}");
}
fn assert_ok(output: &Output) -> Value {
    assert_exit(output, 0);
    parse_single_json(&String::from_utf8_lossy(&output.stdout))
}
fn assert_error(output: &Output, expected_code: &str, expected_exit: i32) -> Value {
    assert_exit(output, expected_exit);
    let value = parse_single_json(&String::from_utf8_lossy(&output.stdout));
    assert_eq!(value["schema_version"], "xxt.error/v1", "{value}");
    assert_eq!(value["ok"], false, "{value}");
    assert_eq!(value["error"]["code"], expected_code, "{value}");
    assert!(value["error"]["message"].is_string(), "{value}");
    value
}
fn error_message(value: &Value) -> &str { value["error"]["message"].as_str().expect("message") }
fn cli_ok(home: &TempHome, line: &str) -> Value { assert_ok(&home.run_str(line)) }
fn invalid(home: &TempHome, line: &str) -> Value { assert_error(&home.run_str(line), "InvalidArgs", 2) }
fn not_found(home: &TempHome, line: &str) -> Value { assert_error(&home.run_str(line), "NotFound", 2) }
fn check_err_msg(output: &Output, code: &str, exit: i32, needle: &str) -> Value {
    let value = assert_error(output, code, exit);
    assert!(error_message(&value).contains(needle), "{value}");
    value
}
fn output_text(output: &Output) -> String {
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    format!("{stdout}{stderr}")
}
fn sha256_hex(bytes: &[u8]) -> String {
    Sha256::digest(bytes).iter().map(|b| format!("{b:02x}")).collect()
}
fn asset_sha256() -> String { sha256_hex(ASSET_BYTES) }
fn mismatch_asset_sha256() -> String { sha256_hex(MISMATCH_ASSET_BYTES) }
fn overwrite_asset_sha256() -> String { sha256_hex(OVERWRITE_ASSET_BYTES) }
/// 远程 CLI 调用前缀（extra + server + key-file + profile）。
struct Remote<'a> { home: &'a TempHome, prefix: Vec<String> }
impl<'a> Remote<'a> {
    fn new(home: &'a TempHome, base: &str, key: &str, profile: &str) -> Self {
        let prefix = ["--server", base, "--key-file", key, "--profile", profile].map(String::from).to_vec();
        Self { home, prefix }
    }
    fn from_server(home: &'a TempHome, server: &FakeServer) -> Self {
        Self::new(home, &server.base_url(), &home.key_file(), "1")
    }
    fn with_extra(mut self, extra: &[&str]) -> Self {
        let _ = self.prefix.splice(0..0, extra.iter().map(|v| v.to_string()));
        self
    }
    fn args(&self, a: &[&str]) -> Vec<String> {
        self.prefix.iter().cloned().chain(a.iter().map(|v| v.to_string())).collect()
    }
    fn run(&self, a: &[&str]) -> Output {
        let full = self.args(a);
        self.home.run(&full.iter().map(String::as_str).collect::<Vec<_>>())
    }
    fn run_str(&self, line: &str) -> Output { self.run(&split_args(line)) }
    fn command(&self, a: &[&str]) -> Command {
        let full = self.args(a);
        self.home.command(&full.iter().map(String::as_str).collect::<Vec<_>>())
    }
    fn submit(&self, input: &str, flag: Option<&str>) -> Output {
        let mut args = vec!["homework", "submit", "1", "1", "--input", input];
        args.extend(flag);
        self.run(&args)
    }
    fn study_answer(&self, run_id: &str, input: &str) -> Output {
        self.run(&["study", "answer", run_id, "--input", input])
    }
    fn agent_run(&self, once: bool) -> Output { self.run(&agent_args(once)) }
    fn agent_command(&self, once: bool) -> Command { self.command(&agent_args(once)) }
}
fn agent_args(once: bool) -> Vec<&'static str> {
    let mut a = vec!["agent", "run", "--driver", "command", "--driver-path", EXE];
    if once { a.push("--once"); }
    a
}
fn wait_until(timeout: Duration, mut ready: impl FnMut() -> bool) -> bool {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline { if ready() { return true; }
        thread::sleep(Duration::from_millis(10)); }
    ready()
}
fn wait_tcp(addr: SocketAddr, timeout: Duration) {
    let ready = || TcpStream::connect_timeout(&addr, Duration::from_millis(200)).is_ok();
    assert!(wait_until(timeout, ready), "等待 serve 监听 {addr} 超时");
}
/// 测试用 serve 子进程：stdout/stderr 重定向到文件，Drop 负责清理，避免留下孤儿进程。
struct ServeProcess { child: Child, stdout_path: PathBuf, stderr_path: PathBuf, stopped: bool }
impl ServeProcess {
    fn spawn(home: &TempHome, args: &[&str]) -> Self {
        let stdout = home.path.join("serve.stdout");
        let stderr = home.path.join("serve.stderr");
        let out = File::create(&stdout).expect("创建 serve stdout 失败");
        let err = File::create(&stderr).expect("创建 serve stderr 失败");
        let mut c = home.command(args);
        c.stdout(Stdio::from(out)).stderr(Stdio::from(err));
        let child = c.spawn().expect("启动 xxt serve 失败");
        Self { child, stdout_path: stdout, stderr_path: stderr, stopped: false }
    }
    fn stdout_text(&self) -> String { std::fs::read_to_string(&self.stdout_path).unwrap_or_default() }
    fn stderr_text(&self) -> String { std::fs::read_to_string(&self.stderr_path).unwrap_or_default() }
    fn ready(&mut self, timeout: Duration) -> String {
        let deadline = Instant::now() + timeout;
        loop {
            if let Some(line) = self.stdout_text().lines().map(str::trim).find(|l| !l.is_empty()) {
                return line.to_string();
            }
            if let Ok(Some(status)) = self.child.try_wait() {
                panic!("serve 未就绪即退出（{status}）；stderr={}", self.stderr_text());
            }
            assert!(Instant::now() < deadline, "等待 serve 就绪超时；stderr={}", self.stderr_text());
            thread::sleep(Duration::from_millis(20));
        }
    }
    fn wait_exit(&mut self, timeout: Duration) -> ExitStatus {
        let status = wait_child_timeout(&mut self.child, timeout).expect("等待 serve 退出超时");
        self.stopped = true;
        status
    }
    fn stop_graceful(&mut self) {
        if self.stopped { return; }
        #[cfg(unix)]
        {
            let pid = self.child.id().to_string();
            let _ = Command::new("kill").args(["-INT", &pid]).status();
            let status = self.wait_exit(Duration::from_secs(10));
            assert!(status.success(), "serve 收到 SIGINT 后退出码非 0：{status}");
        }
        #[cfg(not(unix))]
        self.kill();
    }
    fn kill(&mut self) {
        if self.stopped { return; }
        let _ = self.child.kill();
        let _ = self.child.wait();
        self.stopped = true;
    }
}
impl Drop for ServeProcess {
    fn drop(&mut self) { self.kill(); }
}
fn spawn_serve(home: &TempHome, config: &str) -> ServeProcess {
    let data = home.path_str();
    ServeProcess::spawn(home, &["--data-dir", data.as_str(), "--config", config, "serve", "--metrics", "off"])
}
fn spawn_piped(mut command: Command) -> Child {
    command.stdout(Stdio::piped()).stderr(Stdio::piped());
    command.spawn().expect("启动子进程失败")
}
fn wait_child_timeout(child: &mut Child, timeout: Duration) -> Option<ExitStatus> {
    let mut status = None;
    wait_until(timeout, || { status = child.try_wait().expect("等待子进程失败"); status.is_some() });
    status
}
fn collect_child_output(child: &mut Child, status: ExitStatus) -> Output {
    let mut stdout = Vec::new();
    let mut stderr = Vec::new();
    if let Some(mut r) = child.stdout.take() { let _ = r.read_to_end(&mut stdout); }
    if let Some(mut r) = child.stderr.take() { let _ = r.read_to_end(&mut stderr); }
    Output { status, stdout, stderr }
}
fn write_agent_config(home: &TempHome) -> String {
    home.write_str("config.toml", "[agent.command]\nargv = [\"placeholder\"]\n")
}
fn agent_remote<'a>(home: &'a TempHome, server: &FakeServer, config: &str) -> Remote<'a> {
    let data = home.path_str();
    Remote::from_server(home, server).with_extra(&["--data-dir", data.as_str(), "--config", config])
}
fn local_agent_run(home: &TempHome, config: &str, profile: Option<&str>) -> Output {
    let data = home.path_str();
    let mut args = vec!["--data-dir", data.as_str(), "--config", config];
    if let Some(profile) = profile { args.extend(["--profile", profile]); }
    args.extend(agent_args(true));
    home.run(&args)
}
struct ArtifactFixture { answers_arg: String, artifact_path: String, sha: String }
fn artifact_fixture(home: &TempHome, bytes: &[u8], keep_filename: bool) -> ArtifactFixture {
    let artifact_path = home.write_file("artifact.png", bytes).to_string_lossy().to_string();
    let mut answers = remote_artifact_answers(Path::new(&artifact_path));
    if !keep_filename {
        let a = answers["answers"][0]["text"]["artifacts"][0].as_object_mut().expect("artifact 对象");
        a.remove("filename");
    }
    ArtifactFixture { answers_arg: home.write_json("answers.json", &answers), artifact_path, sha: sha256_hex(bytes) }
}
#[test]
fn manifest_lists_30_commands_and_hides_worker_entry() {
    let home = TempHome::new("manifest");
    let manifest = cli_ok(&home, "manifest");
    assert_eq!(manifest["schema_version"], "xxt.manifest/v1");
    let commands = manifest["commands"].as_array().expect("commands");
    assert_eq!(commands.len(), 30);
    let mut ids: Vec<&str> = commands.iter().map(|c| c["id"].as_str().expect("id")).collect();
    ids.sort_unstable();
    assert_eq!(ids, ALL_COMMANDS.split(' ').collect::<Vec<_>>());
    for c in commands {
        assert!(!c["cli"].to_string().contains("__worker"));
        assert!(matches!(c["scope"].as_str(), Some("read" | "act")));
    }
    let mtext = manifest.to_string();
    assert!(!mtext.contains("__worker"));
    assert!(!mtext.contains("account.login.cookie"));
    let help = home.run_str("--help");
    assert_exit(&help, 0);
    let text = String::from_utf8_lossy(&help.stdout);
    assert!(text.contains("homework"), "{text}");
    let hw = home.run_str("homework --help");
    assert_exit(&hw, 0);
    let hw_text = String::from_utf8_lossy(&hw.stdout);
    assert!(hw_text.contains("result"), "{hw_text}");
    for old in "whoami __worker courses progress chapters hw-ls brush".split(' ').chain(["xxt ui", "--json"]) {
        assert!(!text.contains(old), "help 暴露旧入口 {old}");
    }
    assert_eq!(cli_ok(&home, "--json manifest")["schema_version"], "xxt.manifest/v1");
    not_found(&home, "__worker missing-run");
}

#[test]
fn schema_returns_valid_json_and_unknown_command_is_v2_error() {
    let home = TempHome::new("schema");
    let doc = cli_ok(&home, "schema temp.clean");
    assert_eq!(doc["schema_version"], "xxt.schema/v1");
    assert_eq!(doc["id"], "temp.clean");
    assert!(doc["args"].is_object() && doc["output"].is_object());
    let read = cli_ok(&home, "schema course.list");
    let any_of = read["output"]["anyOf"].as_array().expect("anyOf");
    assert!(any_of.iter().any(|arm| arm["$ref"] == "#/$defs/ChallengeResponse"));
    assert!(any_of.iter().any(|arm| arm["$ref"] == "#/$defs/CourseList"));
    let download = cli_ok(&home, "schema course.download");
    assert!(!download["output"].to_string().contains("ChallengeResponse"));
    let start = cli_ok(&home, "schema study.start");
    let props = start["args"]["properties"].as_object().expect("properties");
    for key in ["course", "course_id", "clazzid", "answers", "detach"] {
        assert!(props.contains_key(key), "schema 缺少 {key}");
    }
    let help = home.run_str("study start --help");
    assert_exit(&help, 0);
    let help = String::from_utf8_lossy(&help.stdout);
    assert!(help.contains("--course-id") && help.contains("--clazzid"));
    assert_err!(home.run_str("schema __worker"), "UnknownCommand", 2);
    assert_err!(home.run_str("schema nope"), "UnknownCommand", 2);
    // 远程 schema 不再用本地白名单拦截：缺 key 时在请求 manifest 前返回 InputMissing。
    let missing = home.run_str("--server http://127.0.0.1:9 --key-file missing schema __worker");
    assert_err!(missing, "InputMissing", 2);
}

#[test]
fn key_lifecycle_only_reveals_plaintext_once() {
    let home = TempHome::new("keys");
    home.seed_profile("13800000000", "测试用户");
    let created = cli_ok(&home, "--profile 1 key create --label laptop --scope read,act");
    let key = created["key"].as_str().expect("明文 key").to_string();
    let key_id = created["id"].as_str().expect("key id").to_string();
    assert!(!key.is_empty());
    assert_eq!(created["label"], "laptop");
    assert_eq!(created["profile_id"], 1);
    assert!(created.get("key_hash").is_none() && created.get("hash").is_none());
    let listed = cli_ok(&home, "key list");
    assert_eq!(listed["schema_version"], "xxt.key-list/v1");
    let keys = listed["keys"].as_array().expect("keys");
    assert_eq!(keys.len(), 1);
    assert_eq!(keys[0]["id"], key_id);
    assert_eq!(keys[0]["key_prefix"], created["key_prefix"]);
    assert!(keys[0].get("key").is_none());
    assert!(keys[0].get("key_hash").is_none() && keys[0].get("hash").is_none());
    assert!(!listed.to_string().contains(&key), "key list 泄露明文 key");
    let revoked = cli_ok(&home, &format!("key revoke {key_id}"));
    assert_eq!(revoked["id"], key_id);
    assert!(revoked["revoked_at"].is_i64());
    assert!(revoked.get("key").is_none());
    let after = cli_ok(&home, "key list");
    assert!(after["keys"][0]["revoked_at"].is_i64());
    assert!(!after.to_string().contains(&key));
    invalid(&home, "key create --label bad --scope root");
    assert_err!(home.run_str("--profile 99 key create --label missing --scope read"), "NotFound", 2);
}

#[test]
fn profile_resolution_accepts_id_name_and_phone_and_rejects_ambiguity() {
    let home = TempHome::new("profiles");
    let first = home.seed_profile("13800000000", "张三");
    let _second = home.seed_profile("13900000001", "dup");
    let _third = home.seed_profile("13900000002", "dup");
    assert!(first > 0);
    for selector in ["1", "张三", "13800000000"] {
        let status = assert_ok(&home.run_str(&format!("--profile {selector} run status")));
        assert_eq!(status["schema_version"], "xxt.run-list/v1");
        assert_eq!(status["runs"].as_array().expect("runs").len(), 0);
    }
    not_found(&home, "--profile 99 run status");
    let out = home.run_str("--profile dup run status");
    let value = err_msg!(out, "AmbiguousTarget", 6, "多个");
    assert!(!value.to_string().contains("13900000001"));
    let pending = cli_ok(&home, "--profile 张三 study pending");
    assert_eq!(pending["schema_version"], "xxt.study-pending/v1");
    assert_eq!(pending["runs"].as_array().expect("runs").len(), 0);
}

#[test]
fn input_errors_are_error_values_and_answers_never_leak() {
    let home = TempHome::new("inputs");
    home.seed_profile("13800000000", "测试用户");
    let secret = "SECRET_ANSWER_SHOULD_NOT_LEAK";
    let out = home.run_str("--profile 1 homework submit 1 1 --input no-such-answers.json");
    let value = assert_error(&out, "InputMissing", 2);
    assert!(!value.to_string().contains(secret));
    let bad = home.write_str("bad.json", "{not-json");
    let out = home.run_tpl("--profile 1 homework submit 1 1 --input @", &[bad.as_str()]);
    let value = assert_error(&out, "ValidationFailed", 2);
    assert!(!value.to_string().contains(secret));
    let out = home.run_str("--profile 1 homework submit 1 1 --input no-such-answers.json --dry-run --yes");
    err_msg!(out, "InvalidArgs", 2, "互斥");
    let out = home.run_str("--profile 1 study start 1 --input no-such-answers.json --detach");
    err_msg!(out, "InvalidArgs", 2, "互斥");
    invalid(&home, "--profile 1 study pause --reason other");
    assert_err!(home.run_tpl("--profile 1 run status @", &[""]), "InvalidArgs", 2);
    assert_err!(home.run_str("--profile 1 captcha answer c1 --input no-such-answer.json"), "InputMissing", 2);
    invalid(&home, "--key-file key.txt manifest");
    invalid(&home, "notify test bogus");
}

#[test]
fn login_without_password_is_an_error_and_never_echoes_phone() {
    let home = TempHome::new("login");
    let out = home.run_str("login --phone 13800000000");
    err_msg!(out, "InvalidArgs", 2, "密码");
    assert!(!output_text(&out).contains("13800000000"));
    let missing = home.run_str("login");
    assert_exit(&missing, 2);
    assert!(missing.stdout.is_empty());
}

#[test]
fn login_cookie_file_rejects_server_and_parse_errors_without_leaking() {
    let home = TempHome::new("cookie-server");
    let server = FakeServer::start();
    let remote = Remote::new(&home, &server.base_url(), &home.key_file(), "1");
    let line = "login --cookie-file no-such-cookies.txt --phone 13800000000";
    let out = remote.run_str(line);
    err_msg!(out, "Forbidden", 3, "本机");
    assert!(server.log().is_empty(), "远程 cookie 导入不应发任何请求");
    assert!(!output_text(&out).contains("13800000000"));
    let bad = home.write_str("bad.txt", "chaoxing.com\tTRUE\t/\tFALSE\t0\tbad name\tSECRET_COOKIE_VALUE");
    let out = home.run_tpl("login --cookie-file @ --phone 13800000000", &[bad.as_str()]);
    err_msg!(out, "ValidationFailed", 2, "第 1 行");
    assert!(!output_text(&out).contains("SECRET_COOKIE_VALUE"));
    let foreign = home.write_str("foreign.txt", "example.com\tTRUE\t/\tFALSE\t0\tsid\tSECRET_COOKIE_VALUE");
    let out = home.run_tpl("login --cookie-file @ --phone 13800000000", &[foreign.as_str()]);
    err_msg!(out, "ValidationFailed", 2, "没有可导入的 chaoxing cookie");
    assert!(!output_text(&out).contains("SECRET_COOKIE_VALUE"));
    assert_err!(home.run_str(line), "InputMissing", 2);
}

#[test]
fn login_cookie_file_checks_target_profile_conflict_without_network() {
    let home = TempHome::new("cookie-target");
    let cookies = home.write_str("cookies.txt", "chaoxing.com\tTRUE\t/\tFALSE\t0\t_uid\tSECRET_COOKIE_OK");
    let out = home.run_tpl("login --cookie-file @", &[cookies.as_str()]);
    err_msg!(out, "InvalidArgs", 2, "--profile");
    assert!(!output_text(&out).contains("SECRET_COOKIE_OK"));
    assert_err!(home.run_tpl("login --cookie-file @ --profile 999", &[cookies.as_str()]), "NotFound", 2);
    let profile_id = home.seed_profile("13800000000", "测试用户");
    let profile = profile_id.to_string();
    let out = home.run_tpl("--profile @ login --cookie-file @ --phone 13900000000", &[profile.as_str(), cookies.as_str()]);
    err_msg!(out, "Forbidden", 3, "不一致");
    assert!(!output_text(&out).contains("SECRET_COOKIE_OK"));
    home.open_store().update_profile_cookies(profile_id, b"existing-ciphertext").expect("写入旧密文失败");
    let out = home.run_tpl("--profile @ login --cookie-file @", &[profile.as_str(), cookies.as_str()]);
    err_msg!(out, "Conflict", 6, "--replace");
    assert!(!output_text(&out).contains("SECRET_COOKIE_OK"));
    let store = home.open_store();
    let stored = store.profile(profile_id).unwrap().unwrap();
    assert_eq!(stored.cookie_blob_enc, b"existing-ciphertext");
}

#[test]
fn login_cookie_file_stdin_and_file_type_guards() {
    let home = TempHome::new("cookie-stdin");
    let out = home.run_str("--profile 1 login --phone 13800000000 --replace");
    err_msg!(out, "InvalidArgs", 2, "--replace");
    assert!(!output_text(&out).contains("13800000000"));
    let mut command = home.command(&["--profile", "999", "login", "--cookie-file", "-"]);
    command.stdin(Stdio::piped());
    let mut child = spawn_piped(command);
    {
        let mut stdin = child.stdin.take().expect("取得 stdin");
        stdin.write_all(b"chaoxing.com\tTRUE\t/\tFALSE\t0\t_uid\tSECRET_COOKIE_STDIN\n").expect("写 stdin 失败");
    }
    let out = child.wait_with_output().expect("等待 login 失败");
    assert_error(&out, "NotFound", 2);
    assert!(!output_text(&out).contains("SECRET_COOKIE_STDIN"));
    let profile = home.seed_profile("13800000000", "测试用户").to_string();
    let tpl = "--profile @ login --cookie-file @";
    let dir = home.path.join("cookie-dir");
    std::fs::create_dir_all(&dir).unwrap();
    let out = home.run_tpl(tpl, &[profile.as_str(), dir.to_str().unwrap()]);
    err_msg!(out, "InputMissing", 2, "普通文件");
    let big = vec![b'a'; xxt::chaoxing::MAX_COOKIE_FILE_BYTES + 1];
    let oversized = home.write_file("oversized.txt", &big);
    let out = home.run_tpl(tpl, &[profile.as_str(), oversized.to_str().unwrap()]);
    err_msg!(out, "ValidationFailed", 2, "上限");
    #[cfg(unix)]
    {
        let target = home.write_file("target-cookies.txt", b"chaoxing.com\tTRUE\t/\tFALSE\t0\t_uid\tSECRET_COOKIE_LINK\n");
        let link = home.path.join("linked-cookies.txt");
        std::os::unix::fs::symlink(&target, &link).unwrap();
        let out = home.run_tpl(tpl, &[profile.as_str(), link.to_str().unwrap()]);
        err_msg!(out, "InputMissing", 2, "符号链接");
        assert!(!output_text(&out).contains("SECRET_COOKIE_LINK"));
    }
}

#[test]
fn local_read_commands_return_contract_json_without_network() {
    let home = TempHome::new("local-read");
    let profile = home.seed_profile("13800000000", "测试用户").to_string();
    assert_eq!(cli_ok(&home, "doctor")["schema_version"], "xxt.diagnostic/v1");
    let status = assert_ok(&home.run_tpl("--profile @ account status", &[profile.as_str()]));
    assert_eq!(status["schema_version"], "xxt.account-status/v1");
    assert_eq!(status["profiles"].as_array().expect("profiles").len(), 1);
    assert!(!status.to_string().contains("13800000000"));
    let pending = assert_ok(&home.run_tpl("--profile @ captcha pending", &[profile.as_str()]));
    assert_eq!(pending["schema_version"], "xxt.challenge-list/v1");
    let events = assert_ok(&home.run_tpl("--profile @ events wait --timeout 0", &[profile.as_str()]));
    assert_eq!(events["schema_version"], "xxt.events/v1");
    assert_eq!(cli_ok(&home, "temp clean --dry-run")["schema_version"], "xxt.result/v1");
}

#[test]
fn serve_remote_end_to_end_manifest_status_events_schema_and_auth() {
    let home = TempHome::new("serve");
    let profile_id = home.seed_profile("13800000000", "测试用户");
    let profile = profile_id.to_string();
    let created = assert_ok(&home.run_tpl("--profile @ key create --label serve --scope read,act", &[profile.as_str()]));
    let key = created["key"].as_str().expect("key").to_string();
    let key_id = created["id"].as_str().expect("key id").to_string();
    let key_path = home.write_str("key.txt", &key);
    let config = home.write_str("config.toml", "[server]\nlisten = \"127.0.0.1:0\"\n");
    let mut serve = spawn_serve(&home, &config);
    let ready = parse_single_json(&serve.ready(Duration::from_secs(15)));
    assert_eq!(ready["schema_version"], "xxt.serve/v1");
    assert_eq!(ready["ok"], true);
    let base_url = ready["base_url"].as_str().expect("base_url").to_string();
    let addr: SocketAddr = ready["addr"].as_str().expect("addr").parse().expect("addr");
    wait_tcp(addr, Duration::from_secs(5));
    let remote = Remote::new(&home, &base_url, &key_path, &profile);
    let manifest = assert_ok(&remote.run_str("manifest"));
    assert_eq!(manifest["schema_version"], "xxt.manifest/v1");
    assert_eq!(manifest["commands"].as_array().expect("commands").len(), 30);
    assert!(!manifest.to_string().contains("__worker"));
    let status = assert_ok(&remote.run_str("account status"));
    assert_eq!(status["schema_version"], "xxt.account-status/v1");
    assert_eq!(status["selected_profile"], profile_id);
    assert_eq!(status["profiles"].as_array().expect("profiles").len(), 1);
    assert_eq!(status["profiles"][0]["profile_id"], profile_id);
    assert_eq!(status["profiles"][0]["session_present"], false);
    let status_text = status.to_string();
    assert!(!status_text.contains("13800000000"));
    assert!(!status_text.contains(&key));
    let runs = assert_ok(&remote.run_str("run status"));
    assert_eq!(runs["schema_version"], "xxt.run-list/v1");
    assert_eq!(runs["runs"].as_array().expect("runs").len(), 0);
    assert_error(&remote.run_str("run status missing-run"), "NotFound", 2);
    let events = assert_ok(&remote.run_str("events wait --timeout 0"));
    assert_eq!(events["schema_version"], "xxt.events/v1");
    assert_eq!(events["events"].as_array().expect("events").len(), 0);
    assert!(events["next_cursor"].is_i64());
    let schema = assert_ok(&remote.run_str("schema course.list"));
    assert_eq!(schema["schema_version"], "xxt.schema/v1");
    assert_eq!(schema["id"], "course.list");
    assert_error(&remote.run_str("schema __worker"), "UnknownCommand", 2);
    let ro = assert_ok(&home.run_tpl("--profile @ key create --label read-only --scope read", &[profile.as_str()]));
    let ro_key = ro["key"].as_str().expect("ro key").to_string();
    let ro_path = home.write_str("ro.txt", &ro_key);
    let ro_manifest = assert_ok(&home.run_tpl("--server @ --key-file @ manifest", &[base_url.as_str(), ro_path.as_str()]));
    let ro_commands = ro_manifest["commands"].as_array().expect("commands");
    assert!(ro_commands.len() < 30);
    assert!(ro_commands.iter().any(|c| c["id"] == "course.download"));
    assert!(!ro_commands.iter().any(|c| c["id"] == "homework.submit"));
    // read key 允许 course.download：manifest 预检放行，空课程关键词由服务端参数校验拒绝。
    let tpl = "--server @ --key-file @ --profile @ course download @";
    let out = home.run_tpl(tpl, &[base_url.as_str(), ro_path.as_str(), profile.as_str(), " "]);
    assert_err!(out, "InvalidArgs", 2);
    assert_ok(&home.run_str(&format!("key revoke {key_id}")));
    assert_error(&remote.run_str("manifest"), "Auth", 3);
    serve.stop_graceful();
    let agent_home = TempHome::new("serve-agent");
    let config = "[server]\nlisten = \"127.0.0.1:0\"\n[agent]\nenabled = true\nprofile = \"no-such-profile\"\n";
    let config_file = agent_home.write_str("config.toml", config);
    let mut agent_serve = spawn_serve(&agent_home, &config_file);
    let status = agent_serve.wait_exit(Duration::from_secs(10));
    assert!(!status.success(), "serve 应失败退出");
    let value = parse_single_json(&agent_serve.stdout_text());
    assert_eq!(value["schema_version"], "xxt.error/v1");
    assert_eq!(value["ok"], false);
    let code = value["error"]["code"].as_str().expect("error code");
    assert!(code == "ConfigInvalid" || code == "Unsupported", "{value}");
    assert!(!error_message(&value).is_empty());
}

#[test]
fn remote_routes_and_asset_localization_download_blobs() {
    let home = TempHome::new("remote-routes");
    let server = FakeServer::start();
    let remote = Remote::from_server(&home, &server);
    let manifest = assert_ok(&remote.run_str("manifest"));
    assert_eq!(manifest["schema_version"], "xxt.manifest/v1");
    assert_eq!(manifest["commands"].as_array().expect("commands").len(), 30);
    let schema = assert_ok(&remote.run_str("schema homework.files"));
    assert_eq!(schema["schema_version"], "xxt.schema/v1");
    assert_eq!(schema["id"], "homework.files");
    let checkin_list = assert_ok(&remote.run_str("checkin list 23456789 1122334"));
    assert_eq!(checkin_list["schema_version"], "xxt.checkin-list/v1");
    assert_eq!(checkin_list["items"][0]["active_id"], "900100001");
    let answer = assert_ok(&remote.run_str("checkin answer 23456789 1122334 900100001"));
    assert_eq!(answer["schema_version"], "xxt.checkin-answer/v1");
    assert_eq!(answer["status"], "signed");
    let location = assert_ok(&remote.run_str("checkin location --latitude 31.25 --longitude 121.5 --address 合成地址"));
    assert_eq!(location["schema_version"], "xxt.checkin-location/v1");
    assert_error(&remote.run_str("run status missing-run"), "NotFound", 2);
    let events = assert_ok(&remote.run_str("events wait --timeout 0"));
    assert_eq!(events["schema_version"], "xxt.events/v1");
    assert_eq!(events["events"].as_array().expect("events").len(), 0);
    let files = assert_ok(&remote.run_str("homework files 1 1"));
    assert_eq!(files["schema_version"], "xxt.asset-manifest/v1");
    let assets = files["assets"].as_array().expect("assets");
    assert_eq!(assets.len(), 2);
    let sha = asset_sha256();
    let local_path = assets[0]["path"].as_str().expect("本地化 path");
    let local = Path::new(local_path);
    assert!(local.is_absolute(), "path 必须绝对：{local_path}");
    assert_eq!(local.file_name().and_then(|n| n.to_str()), Some(sha.as_str()));
    assert_eq!(std::fs::read(local).expect("读取本地 blob 失败"), ASSET_BYTES);
    assert!(assets[1].get("path").is_none());
    assert_eq!(assets[1]["status"], "failed");
    let text = files.to_string();
    assert!(!text.contains(FAKE_KEY));
    assert!(!text.contains("http://") && !text.contains("https://"));
    let result = assert_ok(&remote.run_str("homework result 1 1"));
    assert_eq!(result["schema_version"], "xxt.homework-result/v1");
    assert_eq!(result["questions"][0]["qid"], "9001");
    assert!(!result.to_string().contains("secret-cookie-value"));
    assert!(server.has("GET", "/v1/manifest"));
    assert!(server.has("GET", "/v1/schema/homework.files"));
    assert!(server.has("GET", "/v1/runs/missing-run"));
    assert!(server.has_prefix("GET", "/v1/events"));
    assert!(server.has("POST", "/v1/commands/homework.files"));
    for id in "homework.result checkin.list checkin.answer checkin.location".split(' ') {
        let target = format!("/v1/commands/{id}");
        assert!(server.has("POST", &target), "缺少 {target}");
    }
    let blob = format!("/v1/blobs/{sha}");
    assert!(server.has("GET", &blob));
    assert!(server.profile_seen("1"));
    let _ = std::fs::remove_file(local);
}

#[test]
fn remote_rejects_unknown_fields_non_loopback_and_missing_key() {
    let home = TempHome::new("remote-strict");
    let server = FakeServer::start();
    let out = Remote::from_server(&home, &server).run_str("homework show 1 1");
    let value = assert_error(&out, "ParseDrift", 4);
    assert!(!value.to_string().contains("secret-cookie-value"));
    assert!(!value.to_string().contains("remote-object-secret"));
    let key = home.key_file();
    let out = home.run_tpl("--server http://example.com --key-file @ manifest", &[key.as_str()]);
    let value = err_msg!(out, "ConfigInvalid", 2, "allow-insecure");
    assert!(!value.to_string().contains(FAKE_KEY));
    invalid(&home, "--server http://127.0.0.1:9 manifest");
    assert_err!(home.run_str("--server http://127.0.0.1:9 --key-file no-such-key.txt manifest"), "InputMissing", 2);
}

#[test]
fn agent_run_once_local_and_remote_without_tasks_outputs_nothing() {
    let home = TempHome::new("agent-local");
    let profile = home.seed_profile("13800000000", "测试用户").to_string();
    let config = write_agent_config(&home);
    let output = local_agent_run(&home, &config, Some(&profile));
    assert_exit(&output, 0);
    assert!(String::from_utf8_lossy(&output.stdout).trim().is_empty());
    let no_profile = TempHome::new("agent-local-noprofile");
    let config = write_agent_config(&no_profile);
    let failure = local_agent_run(&no_profile, &config, None);
    assert_exit(&failure, 2);
    assert!(failure.stdout.is_empty(), "agent run 错误不应写 stdout");
    assert!(String::from_utf8_lossy(&failure.stderr).contains("NotFound"));
    let home = TempHome::new("agent-remote");
    let config = write_agent_config(&home);
    let server = FakeServer::start();
    let output = agent_remote(&home, &server, &config).agent_run(true);
    assert_exit(&output, 0);
    assert!(String::from_utf8_lossy(&output.stdout).trim().is_empty());
    assert!(server.has("POST", "/v1/commands/account.status"));
    assert!(server.has("POST", "/v1/commands/study.pending"));
    let key = home.key_file();
    let out = home.run_tpl("--server http://example.com --key-file @ agent run --once", &[key.as_str()]);
    assert_exit(&out, 2);
    assert!(out.stdout.is_empty());
    assert!(String::from_utf8_lossy(&out.stderr).contains("ConfigInvalid"));
    let out = home.run_str("--server http://127.0.0.1:9 agent run --once");
    assert_exit(&out, 2);
    assert!(out.stdout.is_empty());
    assert!(String::from_utf8_lossy(&out.stderr).contains("InvalidArgs"));
}

#[test]
fn login_password_reads_pipe_first_line_without_waiting_for_eof() {
    let home = TempHome::new("password-pipe");
    let server = FakeServer::start();
    let remote = Remote::new(&home, &server.base_url(), &home.key_file(), "1");
    let mut command = remote.command(&["login", "--phone", "13800000000"]);
    command.stdin(Stdio::piped());
    let mut child = spawn_piped(command);
    let mut stdin = child.stdin.take().expect("取得 stdin");
    stdin.write_all(b"pipe-secret-password\n").expect("写密码首行失败");
    stdin.flush().expect("刷新 stdin 失败");
    // 写端保持打开：读取不能等到 EOF。
    let Some(status) = wait_child_timeout(&mut child, Duration::from_secs(10)) else {
        let _ = child.kill();
        let _ = child.wait();
        drop(stdin);
        panic!("login 在首行后仍未返回（疑似等待 EOF）");
    };
    drop(stdin);
    let output = collect_child_output(&mut child, status);
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(!stdout.contains("pipe-secret-password"), "stdout 泄露密码：{stdout}");
    assert!(!stderr.contains("pipe-secret-password"), "stderr 泄露密码：{stderr}");
    assert!(!stderr.contains("密码: "), "非 TTY 不应输出 TTY 密码提示：{stderr}");
    assert!(server.has("POST", "/v1/commands/account.login"));
}

#[test]
fn remote_agent_run_prechecks_manifest_exposure_before_account_status() {
    let home = TempHome::new("agent-precheck");
    let config = write_agent_config(&home);
    let server = FakeServer::start();
    let output = agent_remote(&home, &server, &config).agent_run(true);
    assert_exit(&output, 0);
    let manifest = server.position("GET", "/v1/manifest").expect("应先 GET /v1/manifest");
    let status = server.position("POST", "/v1/commands/account.status").expect("应调用 account.status");
    assert!(manifest < status, "manifest 预检必须先于 account.status");
    let hidden = FakeServer::start_with(FakeMode::ManifestWithoutAccountStatus);
    let denied = agent_remote(&home, &hidden, &config).agent_run(true);
    assert_exit(&denied, 3);
    assert!(denied.stdout.is_empty(), "agent run 诊断只写 stderr");
    let stderr = String::from_utf8_lossy(&denied.stderr);
    assert!(stderr.contains("未暴露命令：account.status"), "stderr={stderr}");
    assert!(hidden.has("GET", "/v1/manifest"));
    assert!(!hidden.has("POST", "/v1/commands/account.status"));
}

#[test]
fn agent_run_long_living_exits_nonzero_when_stdout_write_fails() {
    let home = TempHome::new("agent-stdout-fail");
    let config = write_agent_config(&home);
    let server = FakeServer::start_with(FakeMode::AgentTask);
    let mut child = spawn_piped(agent_remote(&home, &server, &config).agent_command(false));
    drop(child.stdout.take());
    let Some(status) = wait_child_timeout(&mut child, Duration::from_secs(15)) else {
        let _ = child.kill();
        let _ = child.wait();
        panic!("stdout 写失败后常驻 agent run 未退出");
    };
    let output = collect_child_output(&mut child, status);
    assert!(!output.status.success(), "stdout 写失败必须非零退出");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("写 stdout 失败"), "stderr={stderr}");
}

#[cfg(unix)]
#[test]
fn agent_run_long_living_exits_130_on_interrupt() {
    let home = TempHome::new("agent-interrupt");
    let config = write_agent_config(&home);
    let server = FakeServer::start();
    let mut child = spawn_piped(agent_remote(&home, &server, &config).agent_command(false));
    let pending = || server.has("POST", "/v1/commands/study.pending");
    if !wait_until(Duration::from_secs(10), pending) {
        let _ = child.kill();
        let _ = child.wait();
        panic!("等待 study.pending 超时");
    }
    let pid = child.id().to_string();
    let killed = Command::new("kill").args(["-INT", &pid]).status().expect("发送 SIGINT 失败");
    assert!(killed.success());
    let exited = wait_child_timeout(&mut child, Duration::from_secs(10));
    assert!(exited.is_some(), "SIGINT 后常驻 agent run 未退出");
    let output = collect_child_output(&mut child, exited.expect("已退出"));
    assert_eq!(output.status.code(), Some(130));
}

#[test]
fn remote_asset_download_replaces_existing_cache_and_failure_keeps_old() {
    let home = TempHome::new("remote-asset-overwrite");
    let target = std::env::temp_dir().join("xxt/assets/remote").join(overwrite_asset_sha256());
    std::fs::create_dir_all(target.parent().expect("资产目录")).expect("创建共享资产目录失败");
    std::fs::write(&target, b"stale-cache").expect("预置旧缓存失败");
    let server = FakeServer::start_with(FakeMode::OverwriteAsset);
    assert_ok(&Remote::from_server(&home, &server).run_str("homework files 1 1"));
    assert_eq!(std::fs::read(&target).expect("读取新缓存失败"), OVERWRITE_ASSET_BYTES);
    std::fs::write(&target, b"valid-old-cache").expect("重置旧缓存失败");
    let corrupt = FakeServer::start_with(FakeMode::CorruptBlob);
    let failed = Remote::from_server(&home, &corrupt).run_str("homework files 1 1");
    assert_error(&failed, "BlobDigestMismatch", 2);
    assert_eq!(std::fs::read(&target).expect("读取旧缓存失败"), b"valid-old-cache");
    let _ = std::fs::remove_file(&target);
}

#[test]
fn remote_agent_rejects_userinfo_and_rate_limit_keeps_retry_after() {
    let home = TempHome::new("remote-client-nits");
    let key = home.key_file();
    let out = home.run_tpl("--server http://user:super-secret@127.0.0.1:9 --key-file @ manifest", &[key.as_str()]);
    err_msg!(out, "InvalidArgs", 2, "userinfo");
    assert!(!output_text(&out).contains("super-secret"));
    assert!(!String::from_utf8_lossy(&out.stderr).contains("super-secret"));
    let server = FakeServer::start_with(FakeMode::RateLimitEnvelope);
    let remote = Remote::new(&home, &server.base_url(), &key, "1");
    let out = remote.run_str("account status");
    let value = assert_error(&out, "RateLimited", 10);
    assert_eq!(value["error"]["next"]["kind"], "retry");
    assert_eq!(value["error"]["next"]["after_s"], 7);
}

#[test]
fn remote_asset_declared_bytes_mismatch_cleans_downloaded_blob() {
    let home = TempHome::new("remote-asset-bytes");
    let server = FakeServer::start_with(FakeMode::AssetBytesMismatch);
    let out = Remote::from_server(&home, &server).run_str("homework files 1 1");
    err_msg!(out, "ParseDrift", 4, "字节数不一致");
    let expected = std::env::temp_dir().join("xxt/assets/remote").join(mismatch_asset_sha256());
    assert!(!expected.exists(), "必须清理已下载文件：{}", expected.display());
}

#[test]
fn remote_cli_uploads_artifacts_as_blobs_and_rewrites_paths() {
    let home = TempHome::new("remote-artifact-blob");
    let server = FakeServer::start();
    let remote = Remote::from_server(&home, &server);
    let fixture = artifact_fixture(&home, b"\x89PNG\r\n\x1a\nremote-cli-artifact", true);
    let blob = format!("blob:{}", fixture.sha);
    let preview = assert_ok(&remote.submit(&fixture.answers_arg, Some("--dry-run")));
    assert_eq!(preview["will_write"], true);
    assert!(!server.has_prefix("PUT", "/v1/blobs/"), "dry-run 不应上传附件字节");
    let post = server.command_request("homework.submit", 0);
    let sent: Value = serde_json::from_slice(&post.body).unwrap();
    assert_eq!(sent["dry_run"], true);
    let artifact = &sent["answers"]["answers"][0]["text"]["artifacts"][0];
    assert_eq!(artifact["path"], blob);
    assert_eq!(artifact["filename"], "a.png");
    assert!(!String::from_utf8_lossy(&post.body).contains(&fixture.artifact_path));
    assert_ok(&remote.submit(&fixture.answers_arg, Some("--yes")));
    let target = format!("/v1/blobs/{}", fixture.sha);
    let put = server.body("PUT", &target).expect("--yes 应上传附件 blob");
    assert_eq!(put, b"\x89PNG\r\n\x1a\nremote-cli-artifact".to_vec());
    assert_eq!(server.count("PUT", &target), 1);
    let post = server.command_request("homework.submit", 1);
    let sent: Value = serde_json::from_slice(&post.body).unwrap();
    assert_eq!(sent["yes"], true);
    let artifact = &sent["answers"]["answers"][0]["text"]["artifacts"][0];
    assert_eq!(artifact["path"], blob);
    assert!(!String::from_utf8_lossy(&post.body).contains(&fixture.artifact_path));
    assert_ok(&remote.study_answer("run-remote-1", &fixture.answers_arg));
    assert_eq!(server.count("PUT", &target), 2);
    let post = server.command_request("study.answer", 0);
    let sent: Value = serde_json::from_slice(&post.body).unwrap();
    let artifact = &sent["answers"]["answers"][0]["text"]["artifacts"][0];
    assert_eq!(artifact["path"], blob);
    assert!(!String::from_utf8_lossy(&post.body).contains(&fixture.artifact_path));
}

#[test]
fn remote_cli_upload_failures_abort_without_retry() {
    let home = TempHome::new("remote-artifact-fail");
    let server = FakeServer::start_with(FakeMode::BlobPutFail);
    let remote = Remote::from_server(&home, &server);
    let fixture = artifact_fixture(&home, b"\x89PNG\r\n\x1a\nfail-artifact", true);
    let out = remote.submit(&fixture.answers_arg, Some("--yes"));
    assert_error(&out, "Internal", 1);
    assert!(!output_text(&out).contains(&fixture.artifact_path));
    assert!(server.has_prefix("PUT", "/v1/blobs/"));
    assert!(!server.has("POST", "/v1/commands/homework.submit"));
    let home = TempHome::new("remote-artifact-command-reject");
    let server = FakeServer::start_with(FakeMode::CommandRejectAfterPut);
    let remote = Remote::from_server(&home, &server);
    let fixture = artifact_fixture(&home, b"\x89PNG\r\n\x1a\nreject", true);
    let out = remote.submit(&fixture.answers_arg, Some("--yes"));
    let value = assert_error(&out, "ValidationFailed", 2);
    assert!(!value.to_string().contains(&fixture.artifact_path));
    assert_eq!(server.count_prefix("PUT", "/v1/blobs/"), 1);
    assert_eq!(server.count("POST", "/v1/commands/homework.submit"), 1);
}

#[test]
fn remote_cli_preview_modes_never_upload_and_fill_filename() {
    let home = TempHome::new("remote-artifact-preview");
    let server = FakeServer::start();
    let remote = Remote::from_server(&home, &server);
    let fixture = artifact_fixture(&home, b"\x89PNG\r\n\x1a\npreview", false);
    let blob = format!("blob:{}", fixture.sha);
    let preview = assert_ok(&remote.submit(&fixture.answers_arg, Some("--dry-run")));
    assert_eq!(preview["will_write"], true);
    assert!(!server.has_prefix("PUT", "/v1/blobs/"));
    let post = server.command_request("homework.submit", 0);
    let sent: Value = serde_json::from_slice(&post.body).unwrap();
    assert_eq!(sent["dry_run"], true);
    let artifact = &sent["answers"]["answers"][0]["text"]["artifacts"][0];
    assert_eq!(artifact["filename"], "artifact.png");
    assert_eq!(artifact["path"], blob);
    assert!(!String::from_utf8_lossy(&post.body).contains(&fixture.artifact_path));
    let server = FakeServer::start();
    let remote = Remote::from_server(&home, &server);
    assert_ok(&remote.submit(&fixture.answers_arg, None));
    assert!(!server.has_prefix("PUT", "/v1/blobs/"), "默认预览不得上传附件字节");
    let post = server.command_request("homework.submit", 0);
    let sent: Value = serde_json::from_slice(&post.body).unwrap();
    assert_eq!(sent["dry_run"], false);
    assert_eq!(sent["yes"], false);
    let artifact = &sent["answers"]["answers"][0]["text"]["artifacts"][0];
    assert_eq!(artifact["path"], blob);
    assert!(!String::from_utf8_lossy(&post.body).contains(&fixture.artifact_path));
}

#[test]
fn remote_cli_redacts_temp_root_path_on_asset_localization_failure() {
    let home = TempHome::new("remote-asset-temp-error");
    let server = FakeServer::start();
    let remote = Remote::from_server(&home, &server);
    let broken = home.path.join("broken-tmp");
    std::fs::create_dir_all(&broken).unwrap();
    std::fs::write(broken.join("xxt"), b"not a directory").unwrap();
    let tmp = broken.to_string_lossy().to_string();
    let mut command = remote.command(&["homework", "files", "1", "1"]);
    command.env("TMP", &tmp).env("TEMP", &tmp).env("TMPDIR", &tmp);
    let out = command.output().expect("执行 xxt 失败");
    let value = assert_error(&out, "Internal", 1);
    let message = error_message(&value);
    assert!(message.contains("准备本机临时目录失败"), "{message}");
    assert!(!message.contains(&tmp), "错误消息不得含 TEMP 路径：{message}");
    assert!(!output_text(&out).contains(&tmp));
}
// ---------------------------------------------------------------------------
// 进程内 fake HTTP server：只服务测试需要的路由，所有响应都要求 Bearer key。
// ---------------------------------------------------------------------------
#[derive(Clone)]
struct LoggedRequest { method: String, target: String, profile: Option<String>, body: Vec<u8> }
#[derive(Clone, Copy, PartialEq, Eq)]
enum FakeMode {
    Default,
    ManifestWithoutAccountStatus,
    AgentTask,
    AssetBytesMismatch,
    OverwriteAsset,
    CorruptBlob,
    RateLimitEnvelope,
    BlobPutFail,
    CommandRejectAfterPut,
}
struct FakeServer { addr: SocketAddr, stop: Arc<AtomicBool>, log: Arc<Mutex<Vec<LoggedRequest>>>, join: Option<JoinHandle<()>> }
impl FakeServer {
    fn start() -> Self { Self::start_with(FakeMode::Default) }
    fn start_with(mode: FakeMode) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("绑定 fake server 失败");
        listener.set_nonblocking(true).expect("设置非阻塞失败");
        let addr = listener.local_addr().expect("读取 fake server 地址失败");
        let stop = Arc::new(AtomicBool::new(false));
        let log = Arc::new(Mutex::new(Vec::new()));
        let registry = Registry::builtin_with(packs::commands()).expect("构造测试注册表失败");
        let manifest = serde_json::to_value(registry.manifest()).expect("序列化 manifest 失败");
        let stop_t = Arc::clone(&stop);
        let log_t = Arc::clone(&log);
        let join = thread::spawn(move || {
            while !stop_t.load(Ordering::SeqCst) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let _ = stream.set_nonblocking(false);
                        let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
                        let Some(request) = read_request(&mut stream) else { continue; };
                        log_t.lock().expect("log 锁").push(LoggedRequest {
                            method: request.method.clone(), target: request.target.clone(),
                            profile: request.headers.get("x-xxt-profile").cloned(), body: request.body.clone(),
                        });
                        let (status, ty, body, headers) = route(&registry, &manifest, &request, mode);
                        write_response(&mut stream, status, ty, &body, &headers);
                    }
                    Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => thread::sleep(Duration::from_millis(5)),
                    Err(_) => break,
                }
            }
        });
        Self { addr, stop, log, join: Some(join) }
    }
    fn base_url(&self) -> String { format!("http://{}", self.addr) }
    fn log(&self) -> Vec<LoggedRequest> { self.with_log(|l| l.to_vec()) }
    fn with_log<T>(&self, f: impl FnOnce(&[LoggedRequest]) -> T) -> T { f(&self.log.lock().expect("log 锁")) }
    fn has(&self, m: &str, t: &str) -> bool { self.count(m, t) > 0 }
    fn has_prefix(&self, m: &str, p: &str) -> bool { self.count_prefix(m, p) > 0 }
    fn count(&self, m: &str, t: &str) -> usize { self.with_log(|l| l.iter().filter(|r| hit(r, m, t)).count()) }
    fn count_prefix(&self, m: &str, p: &str) -> usize { self.with_log(|l| l.iter().filter(|r| hit_prefix(r, m, p)).count()) }
    fn position(&self, m: &str, t: &str) -> Option<usize> { self.with_log(|l| l.iter().position(|r| hit(r, m, t))) }
    fn profile_seen(&self, profile: &str) -> bool { self.with_log(|l| l.iter().any(|r| r.profile.as_deref() == Some(profile))) }
    fn command_request(&self, id: &str, n: usize) -> LoggedRequest {
        let target = format!("/v1/commands/{id}");
        self.with_log(|l| l.iter().filter(|r| hit(r, "POST", &target)).nth(n).cloned())
            .unwrap_or_else(|| panic!("缺少第 {} 次 POST {target}", n + 1))
    }
    fn body(&self, m: &str, t: &str) -> Option<Vec<u8>> {
        self.with_log(|l| l.iter().find(|r| hit(r, m, t)).map(|r| r.body.clone()))
    }
}
fn hit(r: &LoggedRequest, m: &str, t: &str) -> bool { r.method == m && r.target == t }
fn hit_prefix(r: &LoggedRequest, m: &str, p: &str) -> bool { r.method == m && r.target.starts_with(p) }
impl Drop for FakeServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(join) = self.join.take() { let _ = join.join(); }
    }
}
struct Request { method: String, target: String, headers: HashMap<String, String>, body: Vec<u8> }
fn read_request(stream: &mut TcpStream) -> Option<Request> {
    let mut buf = Vec::new();
    let mut chunk = [0u8; 4096];
    let header_end = loop {
        let read = stream.read(&mut chunk).ok()?;
        if read == 0 { return None; }
        buf.extend_from_slice(&chunk[..read]);
        if let Some(pos) = find_subslice(&buf, b"\r\n\r\n") { break pos + 4; }
        if buf.len() > 64 * 1024 { return None; }
    };
    let header_text = String::from_utf8_lossy(&buf[..header_end - 4]).to_string();
    let mut lines = header_text.split("\r\n");
    let mut first = lines.next()?.split_whitespace();
    let method = first.next()?.to_string();
    let target = first.next()?.to_string();
    let mut headers = HashMap::new();
    for line in lines {
        if let Some((name, value)) = line.split_once(':') {
            headers.insert(name.trim().to_ascii_lowercase(), value.trim().to_string());
        }
    }
    let len = headers.get("content-length").and_then(|v| v.parse::<usize>().ok()).unwrap_or(0);
    while buf.len() < header_end + len {
        let read = stream.read(&mut chunk).ok()?;
        if read == 0 { break; }
        buf.extend_from_slice(&chunk[..read]);
    }
    let end = (header_end + len).min(buf.len());
    Some(Request { method, target, headers, body: buf[header_end..end].to_vec() })
}
fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack.windows(needle.len()).position(|w| w == needle)
}
type Response = (u16, &'static str, Vec<u8>, Vec<(&'static str, String)>);
fn write_response(stream: &mut TcpStream, status: u16, content_type: &str, body: &[u8], headers: &[(&str, String)]) {
    let reason = match status { 200 => "OK", 401 => "Unauthorized", 404 => "Not Found", 429 => "Too Many Requests", _ => "Error" };
    let extra: String = headers.iter().map(|(k, v)| format!("{k}: {v}\r\n")).collect();
    let head = format!("HTTP/1.1 {status} {reason}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\n{extra}Connection: close\r\n\r\n", body.len());
    let _ = stream.write_all(head.as_bytes());
    let _ = stream.write_all(body);
    let _ = stream.flush();
}
fn json_response(status: u16, value: &Value) -> Response {
    (status, "application/json", serde_json::to_vec(value).expect("序列化 fake 响应失败"), Vec::new())
}
fn error_response(status: u16, code: &str, message: &str) -> Response {
    json_response(status, &json!({"schema_version": "xxt.error/v1", "ok": false, "error": {"code": code, "message": message, "retryable": false}}))
}
fn bytes_response(body: Vec<u8>) -> Response { (200, "application/octet-stream", body, Vec::new()) }
fn route(registry: &Registry, manifest: &Value, request: &Request, mode: FakeMode) -> Response {
    if request.headers.get("authorization").map(String::as_str) != Some(&format!("Bearer {FAKE_KEY}")) {
        return error_response(401, "Auth", "无效的 API key");
    }
    let (path, _query) = request.target.split_once('?').unwrap_or((request.target.as_str(), ""));
    match (request.method.as_str(), path) {
        ("GET", "/v1/manifest") => {
            let mut filtered = manifest.clone();
            if mode == FakeMode::ManifestWithoutAccountStatus {
                if let Some(commands) = filtered["commands"].as_array_mut() {
                    commands.retain(|c| c["id"] != "account.status");
                }
            }
            json_response(200, &filtered)
        }
        ("GET", "/v1/events") => ok_json!({"schema_version": "xxt.events/v1", "events": [], "next_cursor": 0}),
        ("GET", path) if path.starts_with("/v1/schema/") => {
            let id = &path["/v1/schema/".len()..];
            match registry.schema(id) {
                Some(doc) => json_response(200, &serde_json::to_value(doc).expect("schema")),
                None => error_response(404, "UnknownCommand", "未知命令"),
            }
        }
        ("GET", path) if path.starts_with("/v1/runs/") => error_response(404, "NotFound", "run 不存在"),
        ("PUT", path) if path.starts_with("/v1/blobs/") => {
            let sha = &path["/v1/blobs/".len()..];
            if mode == FakeMode::BlobPutFail {
                error_response(500, "Internal", "blob 上传失败")
            } else if sha256_hex(&request.body) != sha {
                error_response(400, "BlobDigestMismatch", "blob 摘要不一致")
            } else {
                ok_json!({"schema_version": "xxt.blob/v1", "sha256": sha, "bytes": request.body.len(),
                    "mime": "application/octet-stream", "reused": false})
            }
        }
        ("GET", path) if path.starts_with("/v1/blobs/") => {
            let sha = &path["/v1/blobs/".len()..];
            let blob = match mode {
                FakeMode::AssetBytesMismatch if sha == mismatch_asset_sha256() => Some(MISMATCH_ASSET_BYTES),
                FakeMode::OverwriteAsset if sha == overwrite_asset_sha256() => Some(OVERWRITE_ASSET_BYTES),
                FakeMode::CorruptBlob if sha == overwrite_asset_sha256() => Some(CORRUPT_ASSET_BYTES),
                _ if sha == asset_sha256() => Some(ASSET_BYTES),
                _ => None,
            };
            blob.map(|bytes| bytes_response(bytes.to_vec())).unwrap_or_else(|| error_response(404, "NotFound", "blob 不存在"))
        }
        ("POST", path) if path.starts_with("/v1/commands/") => {
            let id = &path["/v1/commands/".len()..];
            if id == "account.status" && mode == FakeMode::RateLimitEnvelope {
                let raw = serde_json::to_vec(&json!({"schema_version": "xxt.error/v1", "ok": false,
                    "error": {"code": "RateLimited", "message": "稍后重试", "retryable": true}}))
                    .expect("序列化限流响应失败");
                return (429, "application/json", raw, vec![("Retry-After", "7".to_string())]);
            }
            command_response(id, request, mode)
        }
        _ => error_response(404, "NotFound", "未找到"),
    }
}
fn command_response(id: &str, request: &Request, mode: FakeMode) -> Response {
    match id {
        "account.status" => json_response(200, &account_status_json()),
        "study.pending" if mode == FakeMode::AgentTask => json_response(200, &agent_pending_json()),
        "study.pending" => ok_json!({"schema_version": "xxt.study-pending/v1", "runs": [], "events_cursor": 0}),
        "study.claim" if mode == FakeMode::AgentTask => {
            let args: Value = serde_json::from_slice(&request.body).unwrap_or(Value::Null);
            json_response(200, &agent_claim_json(args.get("release").is_some()))
        }
        "study.files" if mode == FakeMode::AgentTask => ok_json!({"schema_version": "xxt.asset-manifest/v1",
            "assets": [], "stats": {"requested": 0, "materialized": 0, "failed": 0, "bytes": 0}}),
        "run.status" => ok_json!({"schema_version": "xxt.run-list/v1", "runs": []}),
        "checkin.list" => ok_json!({"schema_version": "xxt.checkin-list/v1", "course_id": "23456789", "class_id": "1122334",
            "items": [{"active_id": "900100001", "kind": "click", "name": "合成点击签到", "start_time": 1700000000000i64, "end_time": 1700003600000i64}]}),
        "checkin.answer" => ok_json!({"schema_version": "xxt.checkin-answer/v1", "active_id": "900100001", "kind": "click", "status": "signed"}),
        "checkin.location" => ok_json!({"schema_version": "xxt.checkin-location/v1", "latitude": 31.25,
            "longitude": 121.5, "address": "合成地址", "updated_at": 1700000000}),
        "homework.submit" if mode == FakeMode::CommandRejectAfterPut => error_response(422, "ValidationFailed", "模拟命令校验失败"),
        "homework.submit" => ok_json!({"schema_version": "xxt.write-preview/v1", "will_write": true}),
        "study.answer" => ok_json!({"schema_version": "xxt.job-status/v1", "run_id": "run-remote-1", "state": "done"}),
        "homework.files" => json_response(200, &homework_files_json(mode)),
        "homework.result" => json_response(200, &homework_result_json()),
        "homework.show" => json_response(200, &homework_show_json()),
        _ => error_response(404, "UnknownCommand", "未知命令"),
    }
}
fn account_status_json() -> Value {
    json!({"schema_version": "xxt.account-status/v1", "selected_profile": 1,
        "profiles": [{"profile_id": 1, "phone_masked": "138****0000", "name": "测试用户", "uid": "u1", "fid": "f1",
            "session_present": false, "gates": [], "active_runs": []}]})
}
fn homework_files_json(mode: FakeMode) -> Value {
    let (bytes, sha) = match mode {
        FakeMode::AssetBytesMismatch => (MISMATCH_ASSET_BYTES.len(), mismatch_asset_sha256()),
        FakeMode::OverwriteAsset | FakeMode::CorruptBlob => (OVERWRITE_ASSET_BYTES.len(), overwrite_asset_sha256()),
        _ => (ASSET_BYTES.len(), asset_sha256()),
    };
    let declared = if mode == FakeMode::AssetBytesMismatch { bytes + 1 } else { bytes };
    json!({"schema_version": "xxt.asset-manifest/v1",
        "assets": [
            {"id": "a1", "role": "stem_image", "source": "objectid", "status": "materialized", "filename": "q.png",
                "mime": "image/png", "bytes": declared, "sha256": sha},
            {"id": "a2", "role": "other", "source": "direct_url", "status": "failed", "error": "远端物化失败"}
        ],
        "stats": {"requested": 2, "materialized": 1, "failed": 1, "bytes": bytes}})
}
fn homework_result_json() -> Value {
    json!({"schema_version": "xxt.homework-result/v1", "course": "数据结构", "index": 1, "status": "已完成",
        "title": "第一章 函数与极限 作业", "declared_count": 1, "full_score": "100", "window": null,
        "score": "88", "sections": [{"title": "一. 单选题（共1题，100分）", "count": 1, "full_score": "100"}],
        "questions": [{"number": 1, "qid": "9001", "kind": "单选题", "stem": "测试题",
            "options": [{"key": "A", "label": "A", "text": "甲"}, {"key": "B", "label": "B", "text": "乙"}],
            "my_answer": "A", "correct_answer": "A", "score": "100"}]})
}
fn homework_show_json() -> Value {
    json!({"schema_version": "xxt.asset-manifest/v1",
        "assets": [{"id": "a1", "role": "stem_image", "source": "objectid", "status": "materialized",
            "bytes": ASSET_BYTES.len(), "sha256": asset_sha256(), "cookie": "secret-cookie-value", "objectid": "remote-object-secret"}],
        "stats": {"requested": 1, "materialized": 1, "failed": 0, "bytes": ASSET_BYTES.len()}})
}
fn agent_pending_json() -> Value {
    json!({"schema_version": "xxt.study-pending/v1",
        "runs": [{"run_id": "agent-run-1", "task_point_key": "tp-1", "question_set": agent_question_set_json(),
            "claimable": true, "blocked_reason": null, "auto_attempts": 0, "auto_attempts_limit": 3, "events_cursor": 1}],
        "events_cursor": 1})
}
fn agent_claim_json(released: bool) -> Value {
    if released { return json!({"schema_version": "xxt.agent-claim/v1", "claim": null, "events_cursor": 1}); }
    let now = unix_now_secs();
    json!({"schema_version": "xxt.agent-claim/v1",
        "claim": {"run": "agent-run-1", "claim_token": "agent-claim-token-1", "lease": 300, "server_time": now,
            "lease_until": now + 300, "auto_attempts": 1, "auto_attempts_limit": 3,
            "question_set": agent_question_set_json(), "answer_schema": {}},
        "events_cursor": 1})
}
fn agent_question_set_json() -> Value {
    json!({"schema_version": "xxt.question-set/v1", "content_format": "plain_text_asset_refs_v1", "questions": []})
}
fn unix_now_secs() -> i64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs() as i64).unwrap_or(0)
}
fn remote_artifact_answers(path: &Path) -> Value {
    json!({"schema_version": "xxt.answer-set/v1",
        "answers": [{"qid": "601", "text": {"text": "答案", "artifacts": [{"kind": "image", "path": path.to_string_lossy(),
            "filename": "a.png", "mime": "image/png", "sha256": null}]}}]})
}
