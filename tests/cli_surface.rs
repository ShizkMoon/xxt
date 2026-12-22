//! v2 CLI 命令面与远程 CLI 的端到端测试。
//!
//! 全部通过编译出的 `xxt` 二进制与独立临时 `XXT_HOME` 运行；远程用例使用进程内
//! fake HTTP server，不访问真实外网。`TempRoot` 固定在系统临时目录的 `xxt/`，
//! 远程资产用例只清理自己下载的那个 blob 文件。

use std::collections::HashMap;
use std::fs::File;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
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

struct TempHome {
    path: PathBuf,
}

impl TempHome {
    fn new(tag: &str) -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let path = std::env::temp_dir().join(format!(
            "xxt-cli-surface-{}-{}-{}",
            std::process::id(),
            tag,
            NEXT.fetch_add(1, Ordering::SeqCst)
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
                1,
            )
            .expect("写入测试 profile 失败")
            .id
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
    assert!(value["error"]["message"].is_string(), "{value}");
    value
}

fn hex(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        use std::fmt::Write as _;
        let _ = write!(&mut out, "{byte:02x}");
    }
    out
}

fn asset_sha256() -> String {
    let digest = Sha256::digest(ASSET_BYTES);
    hex(digest.as_ref())
}

#[test]
fn manifest_lists_30_commands_without_worker_or_old_aliases() {
    let home = TempHome::new("manifest");
    let manifest = assert_ok(&home.run(&["manifest"]));
    assert_eq!(manifest["schema_version"], "xxt.manifest/v1");
    let commands = manifest["commands"].as_array().expect("commands 数组");
    assert_eq!(commands.len(), 30);
    let mut ids: Vec<&str> = commands
        .iter()
        .map(|command| command["id"].as_str().expect("id"))
        .collect();
    ids.sort_unstable();
    ids.dedup();
    assert_eq!(ids.len(), 30);
    for required in [
        "account.login",
        "account.status",
        "account.doctor",
        "course.list",
        "course.show",
        "course.materials",
        "course.download",
        "homework.list",
        "homework.show",
        "homework.result",
        "homework.questions",
        "homework.files",
        "homework.submit",
        "study.start",
        "study.pending",
        "study.claim",
        "study.answer",
        "study.files",
        "study.pause",
        "run.status",
        "run.resume",
        "events.wait",
        "captcha.pending",
        "captcha.answer",
        "checkin.list",
        "checkin.answer",
        "checkin.location",
        "manifest",
        "schema",
        "temp.clean",
    ] {
        assert!(ids.contains(&required), "manifest 缺少 {required}");
    }
    assert!(!ids.contains(&"__worker"));
    for command in commands {
        let cli = command["cli"].to_string();
        assert!(!cli.contains("__worker"), "{command}");
        assert!(
            command["scope"] == "read" || command["scope"] == "act",
            "未知 scope：{command}"
        );
    }

    let help = home.run(&["--help"]);
    assert_eq!(help.status.code(), Some(0));
    let help_text = String::from_utf8_lossy(&help.stdout);
    assert!(
        help_text.contains("homework"),
        "help 缺少 homework 分组：{help_text}"
    );
    let homework_help = home.run(&["homework", "--help"]);
    assert_eq!(homework_help.status.code(), Some(0));
    let homework_help = String::from_utf8_lossy(&homework_help.stdout);
    assert!(
        homework_help.contains("result"),
        "homework --help 缺少 result 子命令：{homework_help}"
    );
    for old in [
        "whoami", "__worker", "courses", "progress", "chapters", "hw-ls", "brush", "xxt ui",
        "--json",
    ] {
        assert!(
            !help_text.contains(old),
            "help 不应暴露旧入口 {old}：{help_text}"
        );
    }
    let json_manifest = assert_ok(&home.run(&["--json", "manifest"]));
    assert_eq!(json_manifest["schema_version"], "xxt.manifest/v1");
}

#[test]
fn schema_returns_valid_json_and_unknown_command_is_v2_error() {
    let home = TempHome::new("schema");
    let doc = assert_ok(&home.run(&["schema", "temp.clean"]));
    assert_eq!(doc["schema_version"], "xxt.schema/v1");
    assert_eq!(doc["id"], "temp.clean");
    assert!(doc["args"].is_object());
    assert!(doc["output"].is_object());

    let read = assert_ok(&home.run(&["schema", "course.list"]));
    let any_of = read["output"]["anyOf"]
        .as_array()
        .expect("纯读命令 output 应自动包成 Data/Challenge 联合");
    assert!(any_of
        .iter()
        .any(|arm| arm["$ref"] == "#/$defs/ChallengeResponse"));
    assert!(any_of.iter().any(|arm| arm["$ref"] == "#/$defs/CourseList"));
    let download = assert_ok(&home.run(&["schema", "course.download"]));
    assert!(!download["output"].to_string().contains("ChallengeResponse"));
    let study_start = assert_ok(&home.run(&["schema", "study.start"]));
    let properties = study_start["args"]["properties"]
        .as_object()
        .expect("study.start args properties");
    for key in ["course", "course_id", "clazzid", "answers", "detach"] {
        assert!(
            properties.contains_key(key),
            "study.start schema 缺少 {key}：{study_start}"
        );
    }
    let study_help = home.run(&["study", "start", "--help"]);
    assert_eq!(study_help.status.code(), Some(0));
    let study_help = String::from_utf8_lossy(&study_help.stdout);
    assert!(
        study_help.contains("--course-id") && study_help.contains("--clazzid"),
        "study start --help 缺少课程消歧参数：{study_help}"
    );

    assert_error(&home.run(&["schema", "__worker"]), "UnknownCommand", 2);
    assert_error(&home.run(&["schema", "nope"]), "UnknownCommand", 2);
    // 远程 schema 不再用本地白名单拦截：缺 key 时在请求 manifest 前返回 InputMissing。
    assert_error(
        &home.run(&[
            "--server",
            "http://127.0.0.1:9",
            "--key-file",
            "missing",
            "schema",
            "__worker",
        ]),
        "InputMissing",
        2,
    );
}

#[test]
fn key_lifecycle_only_reveals_plaintext_once() {
    let home = TempHome::new("keys");
    home.seed_profile("13800000000", "测试用户");

    let created = assert_ok(&home.run(&[
        "--profile",
        "1",
        "key",
        "create",
        "--label",
        "laptop",
        "--scope",
        "read,act",
    ]));
    let key = created["key"]
        .as_str()
        .expect("创建时返回明文 key")
        .to_string();
    assert!(!key.is_empty());
    let key_id = created["id"].as_str().expect("key id").to_string();
    assert_eq!(created["label"], "laptop");
    assert_eq!(created["profile_id"], 1);
    assert!(created.get("key_hash").is_none());
    assert!(created.get("hash").is_none());

    let listed = assert_ok(&home.run(&["key", "list"]));
    assert_eq!(listed["schema_version"], "xxt.key-list/v1");
    let keys = listed["keys"].as_array().expect("keys 数组");
    assert_eq!(keys.len(), 1);
    assert_eq!(keys[0]["id"], key_id);
    assert_eq!(keys[0]["key_prefix"], created["key_prefix"]);
    assert!(keys[0].get("key").is_none());
    assert!(keys[0].get("key_hash").is_none());
    assert!(keys[0].get("hash").is_none());
    let list_text = String::from_utf8_lossy(&home.run(&["key", "list"]).stdout).to_string();
    assert!(!list_text.contains(&key), "key list 泄露了明文 key");

    let revoked = assert_ok(&home.run(&["key", "revoke", &key_id]));
    assert_eq!(revoked["id"], key_id);
    assert!(revoked["revoked_at"].is_i64());
    assert!(revoked.get("key").is_none());

    let listed_after = assert_ok(&home.run(&["key", "list"]));
    assert!(listed_after["keys"][0]["revoked_at"].is_i64());
    assert!(!String::from_utf8_lossy(&home.run(&["key", "list"]).stdout).contains(&key));

    assert_error(
        &home.run(&["key", "create", "--label", "bad", "--scope", "root"]),
        "InvalidArgs",
        2,
    );
    assert_error(
        &home.run(&[
            "--profile",
            "99",
            "key",
            "create",
            "--label",
            "missing-profile",
            "--scope",
            "read",
        ]),
        "NotFound",
        2,
    );
}

#[test]
fn profile_resolution_accepts_id_name_and_phone_and_rejects_ambiguity() {
    let home = TempHome::new("profiles");
    let first = home.seed_profile("13800000000", "张三");
    let _second = home.seed_profile("13900000001", "dup");
    let _third = home.seed_profile("13900000002", "dup");

    for selector in ["1", "张三", "13800000000"] {
        let out = home.run(&["--profile", selector, "run", "status"]);
        let value = assert_ok(&out);
        assert_eq!(value["schema_version"], "xxt.run-list/v1");
        assert_eq!(value["runs"].as_array().expect("runs").len(), 0);
        assert!(first > 0);
    }

    assert_error(
        &home.run(&["--profile", "99", "run", "status"]),
        "NotFound",
        2,
    );
    let ambiguous = assert_error(
        &home.run(&["--profile", "dup", "run", "status"]),
        "AmbiguousTarget",
        6,
    );
    assert!(ambiguous["error"]["message"]
        .as_str()
        .expect("message")
        .contains("多个"));
    assert!(!ambiguous.to_string().contains("13900000001"));

    let pending = assert_ok(&home.run(&["--profile", "张三", "study", "pending"]));
    assert_eq!(pending["schema_version"], "xxt.study-pending/v1");
    assert_eq!(pending["runs"].as_array().expect("runs").len(), 0);
}

#[test]
fn input_errors_are_error_values_and_answers_never_leak() {
    let home = TempHome::new("inputs");
    home.seed_profile("13800000000", "测试用户");
    let secret_answer = "SECRET_ANSWER_SHOULD_NOT_LEAK";

    let missing = home.run(&[
        "--profile",
        "1",
        "homework",
        "submit",
        "1",
        "1",
        "--input",
        "no-such-answers.json",
    ]);
    let missing_json = assert_error(&missing, "InputMissing", 2);
    assert!(!missing_json.to_string().contains(secret_answer));

    let bad_json_path = home.write_file("bad.json", b"{not-json");
    let bad = home.run(&[
        "--profile",
        "1",
        "homework",
        "submit",
        "1",
        "1",
        "--input",
        bad_json_path.to_str().expect("path"),
    ]);
    let bad_json = assert_error(&bad, "ValidationFailed", 2);
    assert!(!bad_json.to_string().contains(secret_answer));

    let both = home.run(&[
        "--profile",
        "1",
        "homework",
        "submit",
        "1",
        "1",
        "--input",
        "no-such-answers.json",
        "--dry-run",
        "--yes",
    ]);
    let both_json = assert_error(&both, "InvalidArgs", 2);
    assert!(both_json["error"]["message"]
        .as_str()
        .expect("message")
        .contains("互斥"));

    let study_both = home.run(&[
        "--profile",
        "1",
        "study",
        "start",
        "1",
        "--input",
        "no-such-answers.json",
        "--detach",
    ]);
    let study_both_json = assert_error(&study_both, "InvalidArgs", 2);
    assert!(study_both_json["error"]["message"]
        .as_str()
        .expect("message")
        .contains("互斥"));

    assert_error(
        &home.run(&["--profile", "1", "study", "pause", "--reason", "other"]),
        "InvalidArgs",
        2,
    );
    assert_error(
        &home.run(&["--profile", "1", "run", "status", ""]),
        "InvalidArgs",
        2,
    );
    assert_error(
        &home.run(&[
            "--profile",
            "1",
            "captcha",
            "answer",
            "c1",
            "--input",
            "no-such-answer.json",
        ]),
        "InputMissing",
        2,
    );
    assert_error(
        &home.run(&["--key-file", "key.txt", "manifest"]),
        "InvalidArgs",
        2,
    );
}

#[test]
fn login_without_password_is_an_error_and_never_echoes_phone() {
    let home = TempHome::new("login");
    let output = home.run(&["login", "--phone", "13800000000"]);
    let value = assert_error(&output, "InvalidArgs", 2);
    assert!(value["error"]["message"]
        .as_str()
        .expect("message")
        .contains("密码"));
    assert!(!value.to_string().contains("13800000000"));
    assert!(!String::from_utf8_lossy(&output.stderr).contains("13800000000"));

    let missing_phone = home.run(&["login"]);
    assert_eq!(missing_phone.status.code(), Some(2));
    assert!(missing_phone.stdout.is_empty());
}

#[test]
fn notify_test_rejects_invalid_channel_with_json_error() {
    let home = TempHome::new("notify");
    assert_error(&home.run(&["notify", "test", "bogus"]), "InvalidArgs", 2);
}

#[test]
fn hidden_worker_entry_is_callable_but_not_in_manifest_or_help() {
    let home = TempHome::new("worker");
    let manifest = assert_ok(&home.run(&["manifest"]));
    assert!(!manifest.to_string().contains("__worker"));
    let help = home.run(&["--help"]);
    assert!(!String::from_utf8_lossy(&help.stdout).contains("__worker"));
    assert_error(&home.run(&["__worker", "missing-run"]), "NotFound", 2);
}

#[test]
fn local_read_commands_return_contract_json_without_network() {
    let home = TempHome::new("local-read");
    let profile_id = home.seed_profile("13800000000", "测试用户");

    let doctor = assert_ok(&home.run(&["doctor"]));
    assert_eq!(doctor["schema_version"], "xxt.diagnostic/v1");

    let status = assert_ok(&home.run(&["--profile", &profile_id.to_string(), "account", "status"]));
    assert_eq!(status["schema_version"], "xxt.account-status/v1");
    assert_eq!(status["profiles"].as_array().expect("profiles").len(), 1);
    assert!(!status.to_string().contains("13800000000"));

    let pending =
        assert_ok(&home.run(&["--profile", &profile_id.to_string(), "captcha", "pending"]));
    assert_eq!(pending["schema_version"], "xxt.challenge-list/v1");

    let events = assert_ok(&home.run(&[
        "--profile",
        &profile_id.to_string(),
        "events",
        "wait",
        "--timeout",
        "0",
    ]));
    assert_eq!(events["schema_version"], "xxt.events/v1");

    let clean = assert_ok(&home.run(&["temp", "clean", "--dry-run"]));
    assert_eq!(clean["schema_version"], "xxt.result/v1");
}

#[test]
fn serve_remote_end_to_end_manifest_status_events_schema_and_auth() {
    let home = TempHome::new("serve");
    let profile_id = home.seed_profile("13800000000", "测试用户");

    let created = assert_ok(&home.run(&[
        "--profile",
        &profile_id.to_string(),
        "key",
        "create",
        "--label",
        "serve",
        "--scope",
        "read,act",
    ]));
    let key = created["key"].as_str().expect("key").to_string();
    let key_id = created["id"].as_str().expect("key id").to_string();
    let key_file = home.write_file("key.txt", key.as_bytes());

    let config = home.write_file("config.toml", b"[server]\nlisten = \"127.0.0.1:0\"\n");
    let config_str = config.to_string_lossy().to_string();
    let mut serve = ServeProcess::spawn(
        &home,
        &[
            "--data-dir",
            &home.path_str(),
            "--config",
            &config_str,
            "serve",
            "--metrics",
            "off",
        ],
    );
    let ready_line = serve.ready(Duration::from_secs(15));
    let ready = parse_single_json(&ready_line);
    assert_eq!(ready["schema_version"], "xxt.serve/v1");
    assert_eq!(ready["ok"], true);
    let base_url = ready["base_url"].as_str().expect("base_url").to_string();
    let addr: SocketAddr = ready["addr"].as_str().expect("addr").parse().expect("addr");
    wait_tcp(addr, Duration::from_secs(5));

    let key_str = key_file.to_string_lossy().to_string();
    let profile_arg = profile_id.to_string();
    let remote = |args: &[&str]| -> Output {
        let mut full = vec![
            "--server",
            base_url.as_str(),
            "--key-file",
            key_str.as_str(),
            "--profile",
            profile_arg.as_str(),
        ];
        full.extend_from_slice(args);
        home.run(&full)
    };

    let manifest = assert_ok(&remote(&["manifest"]));
    assert_eq!(manifest["schema_version"], "xxt.manifest/v1");
    assert_eq!(manifest["commands"].as_array().expect("commands").len(), 30);
    assert!(!manifest.to_string().contains("__worker"));

    let status = assert_ok(&remote(&["account", "status"]));
    assert_eq!(status["schema_version"], "xxt.account-status/v1");
    assert_eq!(status["selected_profile"], profile_id);
    assert_eq!(status["profiles"].as_array().expect("profiles").len(), 1);
    assert_eq!(status["profiles"][0]["profile_id"], profile_id);
    assert_eq!(status["profiles"][0]["session_present"], false);
    assert!(!status.to_string().contains("13800000000"));
    assert!(!status.to_string().contains(&key));

    let runs = assert_ok(&remote(&["run", "status"]));
    assert_eq!(runs["schema_version"], "xxt.run-list/v1");
    assert_eq!(runs["runs"].as_array().expect("runs").len(), 0);

    assert_error(&remote(&["run", "status", "missing-run"]), "NotFound", 2);

    let events = assert_ok(&remote(&["events", "wait", "--timeout", "0"]));
    assert_eq!(events["schema_version"], "xxt.events/v1");
    assert_eq!(events["events"].as_array().expect("events").len(), 0);
    assert!(events["next_cursor"].is_i64());

    let schema = assert_ok(&remote(&["schema", "course.list"]));
    assert_eq!(schema["schema_version"], "xxt.schema/v1");
    assert_eq!(schema["id"], "course.list");

    assert_error(&remote(&["schema", "__worker"]), "UnknownCommand", 2);

    let ro = assert_ok(&home.run(&[
        "--profile",
        &profile_id.to_string(),
        "key",
        "create",
        "--label",
        "read-only",
        "--scope",
        "read",
    ]));
    let ro_key = ro["key"].as_str().expect("ro key").to_string();
    let ro_file = home.write_file("ro.txt", ro_key.as_bytes());
    let ro_str = ro_file.to_string_lossy().to_string();
    let ro_manifest = assert_ok(&home.run(&[
        "--server",
        base_url.as_str(),
        "--key-file",
        ro_str.as_str(),
        "manifest",
    ]));
    let ro_commands = ro_manifest["commands"].as_array().expect("commands");
    assert!(ro_commands.len() < 30);
    assert!(
        ro_commands
            .iter()
            .any(|command| command["id"] == "course.download"),
        "read key 的 manifest 应包含归为 read 的 course.download"
    );
    assert!(
        !ro_commands
            .iter()
            .any(|command| command["id"] == "homework.submit"),
        "read key 的 manifest 不应包含 act 命令"
    );
    // read key 允许 course.download：manifest 预检放行，空课程关键词由服务端参数校验拒绝。
    assert_error(
        &home.run(&[
            "--server",
            base_url.as_str(),
            "--key-file",
            ro_str.as_str(),
            "--profile",
            &profile_id.to_string(),
            "course",
            "download",
            " ",
        ]),
        "InvalidArgs",
        2,
    );

    assert_ok(&home.run(&["key", "revoke", &key_id]));
    assert_error(&remote(&["manifest"]), "Auth", 3);

    serve.stop_graceful();
}

fn wait_tcp(addr: SocketAddr, timeout: Duration) {
    let deadline = Instant::now() + timeout;
    loop {
        if TcpStream::connect_timeout(&addr, Duration::from_millis(200)).is_ok() {
            return;
        }
        if Instant::now() >= deadline {
            panic!("等待 serve 监听 {addr} 超时");
        }
        thread::sleep(Duration::from_millis(20));
    }
}

/// 测试用 serve 子进程：stdout/stderr 重定向到文件，避免继承管道阻塞测试框架；
/// `Drop` 负责杀进程并等待退出，任何断言失败或 panic 都不会留下孤儿进程。
struct ServeProcess {
    child: Child,
    stdout_path: PathBuf,
    stderr_path: PathBuf,
    stopped: bool,
}

impl ServeProcess {
    fn spawn(home: &TempHome, args: &[&str]) -> Self {
        let stdout_path = home.path.join("serve.stdout");
        let stderr_path = home.path.join("serve.stderr");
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

    fn ready(&mut self, timeout: Duration) -> String {
        let deadline = Instant::now() + timeout;
        loop {
            if let Some(line) = self
                .stdout_text()
                .lines()
                .map(str::trim)
                .find(|line| !line.is_empty())
            {
                return line.to_string();
            }
            if let Ok(Some(status)) = self.child.try_wait() {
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

    fn wait_exit(&mut self, timeout: Duration) -> std::process::ExitStatus {
        let deadline = Instant::now() + timeout;
        loop {
            if let Some(status) = self.child.try_wait().expect("等待 serve 退出失败") {
                self.stopped = true;
                return status;
            }
            if Instant::now() >= deadline {
                panic!("等待 serve 退出超时；stderr={}", self.stderr_text());
            }
            thread::sleep(Duration::from_millis(20));
        }
    }

    fn stop_graceful(&mut self) {
        if self.stopped {
            return;
        }
        #[cfg(unix)]
        {
            let _ = Command::new("kill")
                .args(["-INT", &self.child.id().to_string()])
                .status();
            let status = self.wait_exit(Duration::from_secs(10));
            assert!(status.success(), "serve 收到 SIGINT 后退出码非 0：{status}");
        }
        #[cfg(not(unix))]
        {
            let _ = self.child.kill();
            let _ = self.child.wait();
            self.stopped = true;
        }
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

#[test]
fn serve_agent_enabled_fails_fast_with_explicit_error() {
    let home = TempHome::new("serve-agent");
    let config = home.write_file(
        "config.toml",
        b"[server]\nlisten = \"127.0.0.1:0\"\n[agent]\nenabled = true\nprofile = \"no-such-profile\"\n",
    );
    let config_str = config.to_string_lossy().to_string();
    let mut serve = ServeProcess::spawn(
        &home,
        &[
            "--data-dir",
            &home.path_str(),
            "--config",
            &config_str,
            "serve",
            "--metrics",
            "off",
        ],
    );
    let status = serve.wait_exit(Duration::from_secs(10));
    assert!(!status.success(), "serve 应失败退出");
    let value = parse_single_json(&serve.stdout_text());
    assert_eq!(value["schema_version"], "xxt.error/v1");
    assert_eq!(value["ok"], false);
    let code = value["error"]["code"].as_str().expect("error code");
    assert!(
        code == "ConfigInvalid" || code == "Unsupported",
        "期望明确配置错误，实际 {value}"
    );
    assert!(!value["error"]["message"]
        .as_str()
        .expect("message")
        .is_empty());
}

#[test]
fn remote_routes_and_asset_localization_download_blobs() {
    let home = TempHome::new("remote-routes");
    let key_file = home.write_file("key.txt", FAKE_KEY.as_bytes());
    let key_str = key_file.to_string_lossy().to_string();
    let server = FakeServer::start();
    let base_url = server.base_url();

    let remote = |args: &[&str]| -> Output {
        let mut full = vec![
            "--server",
            base_url.as_str(),
            "--key-file",
            key_str.as_str(),
            "--profile",
            "1",
        ];
        full.extend_from_slice(args);
        home.run(&full)
    };

    let manifest = assert_ok(&remote(&["manifest"]));
    assert_eq!(manifest["schema_version"], "xxt.manifest/v1");
    assert_eq!(manifest["commands"].as_array().expect("commands").len(), 30);

    let schema = assert_ok(&remote(&["schema", "homework.files"]));
    assert_eq!(schema["schema_version"], "xxt.schema/v1");
    assert_eq!(schema["id"], "homework.files");

    let checkin_list = assert_ok(&remote(&["checkin", "list", "23456789", "1122334"]));
    assert_eq!(checkin_list["schema_version"], "xxt.checkin-list/v1");
    assert_eq!(checkin_list["items"][0]["active_id"], "900100001");
    let checkin_answer = assert_ok(&remote(&[
        "checkin",
        "answer",
        "23456789",
        "1122334",
        "900100001",
    ]));
    assert_eq!(checkin_answer["schema_version"], "xxt.checkin-answer/v1");
    assert_eq!(checkin_answer["status"], "signed");
    let checkin_location = assert_ok(&remote(&[
        "checkin",
        "location",
        "--latitude",
        "31.25",
        "--longitude",
        "121.5",
        "--address",
        "合成地址",
    ]));
    assert_eq!(
        checkin_location["schema_version"],
        "xxt.checkin-location/v1"
    );

    assert_error(&remote(&["run", "status", "missing-run"]), "NotFound", 2);

    let events = assert_ok(&remote(&["events", "wait", "--timeout", "0"]));
    assert_eq!(events["schema_version"], "xxt.events/v1");
    assert_eq!(events["events"].as_array().expect("events").len(), 0);

    let files = assert_ok(&remote(&["homework", "files", "1", "1"]));
    assert_eq!(files["schema_version"], "xxt.asset-manifest/v1");
    let assets = files["assets"].as_array().expect("assets");
    assert_eq!(assets.len(), 2);
    let local_path = assets[0]["path"].as_str().expect("本地化 path");
    let local = Path::new(local_path);
    assert!(local.is_absolute(), "path 必须是绝对路径：{local_path}");
    assert_eq!(
        local.file_name().and_then(|name| name.to_str()),
        Some(asset_sha256().as_str())
    );
    assert_eq!(
        std::fs::read(local).expect("读取本地 blob 失败"),
        ASSET_BYTES
    );
    assert!(assets[1].get("path").is_none());
    assert_eq!(assets[1]["status"], "failed");
    let files_text = files.to_string();
    assert!(!files_text.contains(FAKE_KEY));
    assert!(!files_text.contains("http://"));
    assert!(!files_text.contains("https://"));

    let result = assert_ok(&remote(&["homework", "result", "1", "1"]));
    assert_eq!(result["schema_version"], "xxt.homework-result/v1");
    assert_eq!(result["questions"][0]["qid"], "9001");
    assert!(!result.to_string().contains("secret-cookie-value"));

    let log = server.log();
    assert!(log
        .iter()
        .any(|request| request.method == "GET" && request.target == "/v1/manifest"));
    assert!(log
        .iter()
        .any(|request| request.method == "GET" && request.target == "/v1/schema/homework.files"));
    assert!(log
        .iter()
        .any(|request| request.method == "GET" && request.target == "/v1/runs/missing-run"));
    assert!(log
        .iter()
        .any(|request| request.method == "GET" && request.target.starts_with("/v1/events")));
    assert!(
        log.iter()
            .any(|request| request.method == "POST"
                && request.target == "/v1/commands/homework.files")
    );
    for id in [
        "homework.result",
        "checkin.list",
        "checkin.answer",
        "checkin.location",
    ] {
        assert!(
            log.iter().any(|request| request.method == "POST"
                && request.target == format!("/v1/commands/{id}")),
            "远程路径缺少 {id}：{log:?}"
        );
    }
    assert!(log.iter().any(|request| request.method == "GET"
        && request.target == format!("/v1/blobs/{}", asset_sha256())));
    assert!(log
        .iter()
        .any(|request| request.profile.as_deref() == Some("1")));

    let _ = std::fs::remove_file(local);
}

#[test]
fn remote_asset_manifest_rejects_unknown_fields_without_leaking() {
    let home = TempHome::new("remote-asset-strict");
    let key_file = home.write_file("key.txt", FAKE_KEY.as_bytes());
    let key_str = key_file.to_string_lossy().to_string();
    let server = FakeServer::start();
    let output = home.run(&[
        "--server",
        server.base_url().as_str(),
        "--key-file",
        key_str.as_str(),
        "--profile",
        "1",
        "homework",
        "show",
        "1",
        "1",
    ]);
    let value = assert_error(&output, "ParseDrift", 4);
    assert!(!value.to_string().contains("secret-cookie-value"));
    assert!(!value.to_string().contains("remote-object-secret"));
}

#[test]
fn remote_rejects_non_loopback_http_and_missing_key() {
    let home = TempHome::new("remote-config");
    let key_file = home.write_file("key.txt", FAKE_KEY.as_bytes());
    let key_str = key_file.to_string_lossy().to_string();
    let insecure = home.run(&[
        "--server",
        "http://example.com",
        "--key-file",
        key_str.as_str(),
        "manifest",
    ]);
    let value = assert_error(&insecure, "ConfigInvalid", 2);
    assert!(value["error"]["message"]
        .as_str()
        .expect("message")
        .contains("allow-insecure"));
    assert!(!value.to_string().contains(FAKE_KEY));

    assert_error(
        &home.run(&["--server", "http://127.0.0.1:9", "manifest"]),
        "InvalidArgs",
        2,
    );

    let missing_key = home.run(&[
        "--server",
        "http://127.0.0.1:9",
        "--key-file",
        "no-such-key.txt",
        "manifest",
    ]);
    assert_error(&missing_key, "InputMissing", 2);
}

#[test]
fn agent_run_once_local_without_tasks_outputs_nothing() {
    let home = TempHome::new("agent-local");
    let profile_id = home.seed_profile("13800000000", "测试用户");
    let config = home.write_file(
        "config.toml",
        b"[agent.command]\nargv = [\"placeholder\"]\n",
    );
    let config_str = config.to_string_lossy().to_string();
    let output = home.run(&[
        "--data-dir",
        &home.path_str(),
        "--config",
        &config_str,
        "--profile",
        &profile_id.to_string(),
        "agent",
        "run",
        "--driver",
        "command",
        "--driver-path",
        EXE,
        "--once",
    ]);
    assert_eq!(
        output.status.code(),
        Some(0),
        "stderr={}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        String::from_utf8_lossy(&output.stdout).trim().is_empty(),
        "无任务时不应输出 NDJSON：{}",
        String::from_utf8_lossy(&output.stdout)
    );

    let no_profile_home = TempHome::new("agent-local-noprofile");
    let no_profile_config = no_profile_home.write_file(
        "config.toml",
        b"[agent.command]\nargv = [\"placeholder\"]\n",
    );
    let no_profile_config_str = no_profile_config.to_string_lossy().to_string();
    let failure = no_profile_home.run(&[
        "--data-dir",
        &no_profile_home.path_str(),
        "--config",
        &no_profile_config_str,
        "agent",
        "run",
        "--driver",
        "command",
        "--driver-path",
        EXE,
        "--once",
    ]);
    assert_eq!(failure.status.code(), Some(2));
    assert!(failure.stdout.is_empty(), "agent run 错误不应写 stdout");
    assert!(String::from_utf8_lossy(&failure.stderr).contains("NotFound"));
}

#[test]
fn agent_run_once_remote_without_tasks_outputs_nothing() {
    let home = TempHome::new("agent-remote");
    let key_file = home.write_file("key.txt", FAKE_KEY.as_bytes());
    let key_str = key_file.to_string_lossy().to_string();
    let config = home.write_file(
        "config.toml",
        b"[agent.command]\nargv = [\"placeholder\"]\n",
    );
    let config_str = config.to_string_lossy().to_string();
    let server = FakeServer::start();
    let output = home.run(&[
        "--data-dir",
        &home.path_str(),
        "--config",
        &config_str,
        "--server",
        server.base_url().as_str(),
        "--key-file",
        key_str.as_str(),
        "--profile",
        "1",
        "agent",
        "run",
        "--driver",
        "command",
        "--driver-path",
        EXE,
        "--once",
    ]);
    assert_eq!(
        output.status.code(),
        Some(0),
        "stderr={}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        String::from_utf8_lossy(&output.stdout).trim().is_empty(),
        "无任务时不应输出 NDJSON：{}",
        String::from_utf8_lossy(&output.stdout)
    );
    let log = server.log();
    assert!(
        log.iter()
            .any(|request| request.method == "POST"
                && request.target == "/v1/commands/account.status")
    );
    assert!(log
        .iter()
        .any(|request| request.method == "POST" && request.target == "/v1/commands/study.pending"));

    let insecure = home.run(&[
        "--server",
        "http://example.com",
        "--key-file",
        key_str.as_str(),
        "agent",
        "run",
        "--once",
    ]);
    assert_eq!(insecure.status.code(), Some(2));
    assert!(insecure.stdout.is_empty());
    assert!(String::from_utf8_lossy(&insecure.stderr).contains("ConfigInvalid"));

    let no_key = home.run(&["--server", "http://127.0.0.1:9", "agent", "run", "--once"]);
    assert_eq!(no_key.status.code(), Some(2));
    assert!(no_key.stdout.is_empty());
    assert!(String::from_utf8_lossy(&no_key.stderr).contains("InvalidArgs"));
}

fn wait_child_timeout(child: &mut Child, timeout: Duration) -> Option<std::process::ExitStatus> {
    let deadline = Instant::now() + timeout;
    loop {
        if let Some(status) = child.try_wait().expect("等待子进程失败") {
            return Some(status);
        }
        if Instant::now() >= deadline {
            return None;
        }
        thread::sleep(Duration::from_millis(10));
    }
}

fn collect_child_output(child: &mut Child, status: std::process::ExitStatus) -> Output {
    let mut stdout = Vec::new();
    let mut stderr = Vec::new();
    if let Some(mut reader) = child.stdout.take() {
        let _ = reader.read_to_end(&mut stdout);
    }
    if let Some(mut reader) = child.stderr.take() {
        let _ = reader.read_to_end(&mut stderr);
    }
    Output {
        status,
        stdout,
        stderr,
    }
}

#[test]
fn login_password_reads_pipe_first_line_without_waiting_for_eof() {
    let home = TempHome::new("password-pipe");
    let key_file = home.write_file("key.txt", FAKE_KEY.as_bytes());
    let key_str = key_file.to_string_lossy().to_string();
    let server = FakeServer::start();
    let base = server.base_url();
    let mut child = home
        .command(&[
            "--server",
            base.as_str(),
            "--key-file",
            key_str.as_str(),
            "--profile",
            "1",
            "login",
            "--phone",
            "13800000000",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("启动 login 失败");
    let mut stdin = child.stdin.take().expect("取得 stdin");
    stdin
        .write_all(b"pipe-secret-password\n")
        .expect("写密码首行失败");
    stdin.flush().expect("刷新 stdin 失败");
    // 写端保持打开：读取不能等到 EOF。
    let status = wait_child_timeout(&mut child, Duration::from_secs(10));
    let Some(status) = status else {
        let _ = child.kill();
        let _ = child.wait();
        drop(stdin);
        panic!("login 在首行后仍未返回（疑似等待 EOF）");
    };
    drop(stdin);
    let output = collect_child_output(&mut child, status);
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        !stdout.contains("pipe-secret-password"),
        "stdout 泄露密码：{stdout}"
    );
    assert!(
        !stderr.contains("pipe-secret-password"),
        "stderr 泄露密码：{stderr}"
    );
    assert!(
        !stderr.contains("密码: "),
        "非 TTY 不应输出 TTY 密码提示：{stderr}"
    );
    assert!(
        server
            .log()
            .iter()
            .any(|request| request.method == "POST"
                && request.target == "/v1/commands/account.login"),
        "读首行后应继续执行 account.login"
    );
}

fn write_agent_config(home: &TempHome) -> String {
    let config = home.write_file(
        "config.toml",
        b"[agent.command]\nargv = [\"placeholder\"]\n",
    );
    config.to_string_lossy().to_string()
}

#[test]
fn remote_agent_run_prechecks_manifest_exposure_before_account_status() {
    let home = TempHome::new("agent-precheck");
    let key_file = home.write_file("key.txt", FAKE_KEY.as_bytes());
    let key_str = key_file.to_string_lossy().to_string();
    let config_str = write_agent_config(&home);

    let server = FakeServer::start();
    let base = server.base_url();
    let output = home.run(&[
        "--data-dir",
        &home.path_str(),
        "--config",
        &config_str,
        "--server",
        base.as_str(),
        "--key-file",
        key_str.as_str(),
        "--profile",
        "1",
        "agent",
        "run",
        "--driver",
        "command",
        "--driver-path",
        EXE,
        "--once",
    ]);
    assert_eq!(
        output.status.code(),
        Some(0),
        "stderr={}",
        String::from_utf8_lossy(&output.stderr)
    );
    let log = server.log();
    let manifest_index = log
        .iter()
        .position(|request| request.method == "GET" && request.target == "/v1/manifest")
        .expect("agent run 应先 GET /v1/manifest");
    let status_index = log
        .iter()
        .position(|request| {
            request.method == "POST" && request.target == "/v1/commands/account.status"
        })
        .expect("agent run 应调用 account.status");
    assert!(
        manifest_index < status_index,
        "manifest 预检必须在 account.status 之前：{log:?}"
    );

    let hidden = FakeServer::start_with(FakeMode::ManifestWithoutAccountStatus);
    let hidden_base = hidden.base_url();
    let denied = home.run(&[
        "--data-dir",
        &home.path_str(),
        "--config",
        &config_str,
        "--server",
        hidden_base.as_str(),
        "--key-file",
        key_str.as_str(),
        "--profile",
        "1",
        "agent",
        "run",
        "--driver",
        "command",
        "--driver-path",
        EXE,
        "--once",
    ]);
    assert_eq!(
        denied.status.code(),
        Some(3),
        "stderr={}",
        String::from_utf8_lossy(&denied.stderr)
    );
    assert!(denied.stdout.is_empty(), "agent run 诊断只写 stderr");
    assert!(
        String::from_utf8_lossy(&denied.stderr).contains("未暴露命令：account.status"),
        "stderr={}",
        String::from_utf8_lossy(&denied.stderr)
    );
    let hidden_log = hidden.log();
    assert!(hidden_log
        .iter()
        .any(|request| request.method == "GET" && request.target == "/v1/manifest"));
    assert!(
        !hidden_log
            .iter()
            .any(|request| request.method == "POST"
                && request.target == "/v1/commands/account.status"),
        "预检失败后不应调用 account.status：{hidden_log:?}"
    );
}

#[test]
fn agent_run_long_living_exits_nonzero_when_stdout_write_fails() {
    let home = TempHome::new("agent-stdout-fail");
    let key_file = home.write_file("key.txt", FAKE_KEY.as_bytes());
    let key_str = key_file.to_string_lossy().to_string();
    let config_str = write_agent_config(&home);
    let server = FakeServer::start_with(FakeMode::AgentTask);
    let base = server.base_url();
    let mut child = home
        .command(&[
            "--data-dir",
            &home.path_str(),
            "--config",
            &config_str,
            "--server",
            base.as_str(),
            "--key-file",
            key_str.as_str(),
            "--profile",
            "1",
            "agent",
            "run",
            "--driver",
            "command",
            "--driver-path",
            EXE,
        ])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("启动常驻 agent run 失败");
    drop(child.stdout.take());
    let status = match wait_child_timeout(&mut child, Duration::from_secs(15)) {
        Some(status) => status,
        None => {
            let _ = child.kill();
            let _ = child.wait();
            panic!("stdout 写失败后常驻 agent run 未退出");
        }
    };
    let output = collect_child_output(&mut child, status);
    assert!(
        !output.status.success(),
        "stdout 写失败必须返回非零退出码，实际 {:?}",
        output.status.code()
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("写 stdout 失败"),
        "应记录 stdout 写失败；stderr={stderr}"
    );
}

#[cfg(unix)]
#[test]
fn agent_run_long_living_exits_130_on_interrupt() {
    let home = TempHome::new("agent-interrupt");
    let key_file = home.write_file("key.txt", FAKE_KEY.as_bytes());
    let key_str = key_file.to_string_lossy().to_string();
    let config_str = write_agent_config(&home);
    let server = FakeServer::start();
    let base = server.base_url();
    let mut child = home
        .command(&[
            "--data-dir",
            &home.path_str(),
            "--config",
            &config_str,
            "--server",
            base.as_str(),
            "--key-file",
            key_str.as_str(),
            "--profile",
            "1",
            "agent",
            "run",
            "--driver",
            "command",
            "--driver-path",
            EXE,
        ])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("启动常驻 agent run 失败");
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        if server.log().iter().any(|request| {
            request.method == "POST" && request.target == "/v1/commands/study.pending"
        }) {
            break;
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            panic!("等待 study.pending 超时");
        }
        thread::sleep(Duration::from_millis(20));
    }
    let status = Command::new("kill")
        .args(["-INT", &child.id().to_string()])
        .status()
        .expect("发送 SIGINT 失败");
    assert!(status.success());
    let exited = wait_child_timeout(&mut child, Duration::from_secs(10));
    assert!(exited.is_some(), "SIGINT 后常驻 agent run 未退出");
    let output = collect_child_output(&mut child, exited.expect("已退出"));
    assert_eq!(output.status.code(), Some(130));
}

#[test]
fn remote_asset_download_replaces_existing_cache_and_failure_keeps_old() {
    let home = TempHome::new("remote-asset-overwrite");
    let key_file = home.write_file("key.txt", FAKE_KEY.as_bytes());
    let key_str = key_file.to_string_lossy().to_string();
    let target = std::env::temp_dir()
        .join("xxt")
        .join("assets")
        .join("remote")
        .join(overwrite_asset_sha256());
    if let Some(parent) = target.parent() {
        std::fs::create_dir_all(parent).expect("创建共享资产目录失败");
    }
    std::fs::write(&target, b"stale-cache").expect("预置旧缓存失败");

    let server = FakeServer::start_with(FakeMode::OverwriteAsset);
    let base = server.base_url();
    let first = home.run(&[
        "--server",
        base.as_str(),
        "--key-file",
        key_str.as_str(),
        "--profile",
        "1",
        "homework",
        "files",
        "1",
        "1",
    ]);
    assert_ok(&first);
    assert_eq!(
        std::fs::read(&target).expect("读取新缓存失败"),
        OVERWRITE_ASSET_BYTES
    );

    std::fs::write(&target, b"valid-old-cache").expect("重置旧缓存失败");
    let corrupt = FakeServer::start_with(FakeMode::CorruptBlob);
    let corrupt_base = corrupt.base_url();
    let failed = home.run(&[
        "--server",
        corrupt_base.as_str(),
        "--key-file",
        key_str.as_str(),
        "--profile",
        "1",
        "homework",
        "files",
        "1",
        "1",
    ]);
    assert_error(&failed, "BlobDigestMismatch", 2);
    assert_eq!(
        std::fs::read(&target).expect("读取保留的旧缓存失败"),
        b"valid-old-cache",
        "下载摘要校验失败不得破坏旧缓存"
    );
    let _ = std::fs::remove_file(&target);
}

#[test]
fn remote_agent_rejects_userinfo_and_rate_limit_keeps_retry_after() {
    let home = TempHome::new("remote-client-nits");
    let key_file = home.write_file("key.txt", FAKE_KEY.as_bytes());
    let key_str = key_file.to_string_lossy().to_string();
    let rejected = home.run(&[
        "--server",
        "http://user:super-secret@127.0.0.1:9",
        "--key-file",
        key_str.as_str(),
        "manifest",
    ]);
    let value = assert_error(&rejected, "InvalidArgs", 2);
    assert!(value["error"]["message"]
        .as_str()
        .expect("message")
        .contains("userinfo"));
    assert!(!value.to_string().contains("super-secret"));
    assert!(!String::from_utf8_lossy(&rejected.stderr).contains("super-secret"));

    let server = FakeServer::start_with(FakeMode::RateLimitEnvelope);
    let base = server.base_url();
    let limited = home.run(&[
        "--server",
        base.as_str(),
        "--key-file",
        key_str.as_str(),
        "--profile",
        "1",
        "account",
        "status",
    ]);
    let limited_value = assert_error(&limited, "RateLimited", 10);
    assert_eq!(limited_value["error"]["next"]["kind"], "retry");
    assert_eq!(limited_value["error"]["next"]["after_s"], 7);
}

#[test]
fn remote_asset_declared_bytes_mismatch_cleans_downloaded_blob() {
    let home = TempHome::new("remote-asset-bytes");
    let key_file = home.write_file("key.txt", FAKE_KEY.as_bytes());
    let key_str = key_file.to_string_lossy().to_string();
    let server = FakeServer::start_with(FakeMode::AssetBytesMismatch);
    let base = server.base_url();
    let output = home.run(&[
        "--server",
        base.as_str(),
        "--key-file",
        key_str.as_str(),
        "--profile",
        "1",
        "homework",
        "files",
        "1",
        "1",
    ]);
    let value = assert_error(&output, "ParseDrift", 4);
    assert!(value["error"]["message"]
        .as_str()
        .expect("message")
        .contains("字节数不一致"));
    let expected_path = std::env::temp_dir()
        .join("xxt")
        .join("assets")
        .join("remote")
        .join(mismatch_asset_sha256());
    assert!(
        !expected_path.exists(),
        "字节数不一致时必须清理已下载文件：{}",
        expected_path.display()
    );
}

// ---------------------------------------------------------------------------
// 进程内 fake HTTP server：只服务测试需要的路由，所有响应都要求 Bearer key。
// ---------------------------------------------------------------------------

#[derive(Debug)]
struct LoggedRequest {
    method: String,
    target: String,
    profile: Option<String>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum FakeMode {
    Default,
    ManifestWithoutAccountStatus,
    AgentTask,
    AssetBytesMismatch,
    OverwriteAsset,
    CorruptBlob,
    RateLimitEnvelope,
}

struct FakeServer {
    addr: SocketAddr,
    stop: Arc<AtomicBool>,
    log: Arc<Mutex<Vec<LoggedRequest>>>,
    join: Option<JoinHandle<()>>,
}

impl FakeServer {
    fn start() -> Self {
        Self::start_with(FakeMode::Default)
    }

    fn start_with(mode: FakeMode) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("绑定 fake server 失败");
        listener.set_nonblocking(true).expect("设置非阻塞失败");
        let addr = listener.local_addr().expect("读取 fake server 地址失败");
        let stop = Arc::new(AtomicBool::new(false));
        let log = Arc::new(Mutex::new(Vec::new()));
        let stop_thread = Arc::clone(&stop);
        let log_thread = Arc::clone(&log);
        let join = thread::spawn(move || {
            let registry = Registry::builtin_with(packs::commands()).expect("构造测试注册表失败");
            let manifest = serde_json::to_value(registry.manifest()).expect("序列化 manifest 失败");
            while !stop_thread.load(Ordering::SeqCst) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let _ = stream.set_nonblocking(false);
                        let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
                        let Some(request) = read_request(&mut stream) else {
                            continue;
                        };
                        log_thread.lock().expect("log 锁").push(LoggedRequest {
                            method: request.method.clone(),
                            target: request.target.clone(),
                            profile: request.headers.get("x-xxt-profile").cloned(),
                        });
                        let (status, content_type, body, headers) =
                            route(&registry, &manifest, &request, mode);
                        write_response(&mut stream, status, content_type, &body, &headers);
                    }
                    Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
        });
        Self {
            addr,
            stop,
            log,
            join: Some(join),
        }
    }

    fn base_url(&self) -> String {
        format!("http://{}", self.addr)
    }

    fn log(&self) -> Vec<LoggedRequest> {
        self.log
            .lock()
            .expect("log 锁")
            .iter()
            .map(|request| LoggedRequest {
                method: request.method.clone(),
                target: request.target.clone(),
                profile: request.profile.clone(),
            })
            .collect()
    }
}

impl Drop for FakeServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(join) = self.join.take() {
            let _ = join.join();
        }
    }
}

struct Request {
    method: String,
    target: String,
    headers: HashMap<String, String>,
    #[allow(dead_code)]
    body: Vec<u8>,
}

fn read_request(stream: &mut TcpStream) -> Option<Request> {
    let mut buffer = Vec::new();
    let mut chunk = [0u8; 4096];
    let header_end;
    loop {
        let read = stream.read(&mut chunk).ok()?;
        if read == 0 {
            return None;
        }
        buffer.extend_from_slice(&chunk[..read]);
        if let Some(position) = find_subslice(&buffer, b"\r\n\r\n") {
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
    Some(Request {
        method,
        target,
        headers,
        body: buffer[header_end..end].to_vec(),
    })
}

fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack
        .windows(needle.len())
        .position(|window| window == needle)
}

fn write_response(
    stream: &mut TcpStream,
    status: u16,
    content_type: &str,
    body: &[u8],
    headers: &[(&str, String)],
) {
    let reason = match status {
        200 => "OK",
        401 => "Unauthorized",
        404 => "Not Found",
        429 => "Too Many Requests",
        _ => "Error",
    };
    let mut extra = String::new();
    for (name, value) in headers {
        extra.push_str(name);
        extra.push_str(": ");
        extra.push_str(value);
        extra.push_str("\r\n");
    }
    let head = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\n{extra}Connection: close\r\n\r\n",
        body.len()
    );
    let _ = stream.write_all(head.as_bytes());
    let _ = stream.write_all(body);
    let _ = stream.flush();
}

fn route(
    registry: &Registry,
    manifest: &Value,
    request: &Request,
    mode: FakeMode,
) -> (u16, &'static str, Vec<u8>, Vec<(&'static str, String)>) {
    if request.headers.get("authorization").map(String::as_str)
        != Some(&format!("Bearer {FAKE_KEY}"))
    {
        return error_response(401, "Auth", "无效的 API key");
    }
    let (path, _query) = request
        .target
        .split_once('?')
        .unwrap_or((request.target.as_str(), ""));
    match (request.method.as_str(), path) {
        ("GET", "/v1/manifest") => {
            if mode == FakeMode::ManifestWithoutAccountStatus {
                let mut filtered = manifest.clone();
                if let Some(commands) = filtered.get_mut("commands").and_then(Value::as_array_mut) {
                    commands.retain(|command| command["id"] != "account.status");
                }
                json_response(200, &filtered)
            } else {
                json_response(200, manifest)
            }
        }
        ("GET", "/v1/events") => json_response(
            200,
            &json!({
                "schema_version": "xxt.events/v1",
                "events": [],
                "next_cursor": 0
            }),
        ),
        ("GET", path) if path.starts_with("/v1/schema/") => {
            let id = &path["/v1/schema/".len()..];
            match registry.schema(id) {
                Some(doc) => json_response(200, &serde_json::to_value(doc).expect("schema")),
                None => error_response(404, "UnknownCommand", "未知命令"),
            }
        }
        ("GET", path) if path.starts_with("/v1/runs/") => {
            error_response(404, "NotFound", "run 不存在")
        }
        ("GET", path) if path.starts_with("/v1/blobs/") => {
            let sha = &path["/v1/blobs/".len()..];
            if sha == asset_sha256() {
                json_response_bytes(200, "application/octet-stream", ASSET_BYTES.to_vec())
            } else if mode == FakeMode::AssetBytesMismatch && sha == mismatch_asset_sha256() {
                json_response_bytes(
                    200,
                    "application/octet-stream",
                    MISMATCH_ASSET_BYTES.to_vec(),
                )
            } else if mode == FakeMode::OverwriteAsset && sha == overwrite_asset_sha256() {
                json_response_bytes(
                    200,
                    "application/octet-stream",
                    OVERWRITE_ASSET_BYTES.to_vec(),
                )
            } else if mode == FakeMode::CorruptBlob && sha == overwrite_asset_sha256() {
                json_response_bytes(
                    200,
                    "application/octet-stream",
                    CORRUPT_ASSET_BYTES.to_vec(),
                )
            } else {
                error_response(404, "NotFound", "blob 不存在")
            }
        }
        ("POST", path) if path.starts_with("/v1/commands/") => {
            let id = &path["/v1/commands/".len()..];
            match id {
                "account.status" if mode == FakeMode::RateLimitEnvelope => (
                    429,
                    "application/json",
                    serde_json::to_vec(&json!({
                        "schema_version": "xxt.error/v1",
                        "ok": false,
                        "error": {
                            "code": "RateLimited",
                            "message": "稍后重试",
                            "retryable": true
                        }
                    }))
                    .expect("序列化限流响应失败"),
                    vec![("Retry-After", "7".to_string())],
                ),
                "account.status" => json_response(
                    200,
                    &json!({
                        "schema_version": "xxt.account-status/v1",
                        "selected_profile": 1,
                        "profiles": [{
                            "profile_id": 1,
                            "phone_masked": "138****0000",
                            "name": "测试用户",
                            "uid": "u1",
                            "fid": "f1",
                            "session_present": false,
                            "gates": [],
                            "active_runs": []
                        }]
                    }),
                ),
                "study.pending" if mode == FakeMode::AgentTask => {
                    json_response(200, &agent_pending_json())
                }
                "study.pending" => json_response(
                    200,
                    &json!({
                        "schema_version": "xxt.study-pending/v1",
                        "runs": [],
                        "events_cursor": 0
                    }),
                ),
                "study.claim" if mode == FakeMode::AgentTask => {
                    let args: Value = serde_json::from_slice(&request.body).unwrap_or(Value::Null);
                    json_response(200, &agent_claim_json(args.get("release").is_some()))
                }
                "study.files" if mode == FakeMode::AgentTask => json_response(
                    200,
                    &json!({
                        "schema_version": "xxt.asset-manifest/v1",
                        "assets": [],
                        "stats": {"requested": 0, "materialized": 0, "failed": 0, "bytes": 0}
                    }),
                ),
                "run.status" => json_response(
                    200,
                    &json!({"schema_version": "xxt.run-list/v1", "runs": []}),
                ),
                "checkin.list" => json_response(
                    200,
                    &json!({
                        "schema_version": "xxt.checkin-list/v1",
                        "course_id": "23456789",
                        "class_id": "1122334",
                        "items": [{
                            "active_id": "900100001",
                            "kind": "click",
                            "name": "合成点击签到",
                            "start_time": 1700000000000i64,
                            "end_time": 1700003600000i64
                        }]
                    }),
                ),
                "checkin.answer" => json_response(
                    200,
                    &json!({
                        "schema_version": "xxt.checkin-answer/v1",
                        "active_id": "900100001",
                        "kind": "click",
                        "status": "signed"
                    }),
                ),
                "checkin.location" => json_response(
                    200,
                    &json!({
                        "schema_version": "xxt.checkin-location/v1",
                        "latitude": 31.25,
                        "longitude": 121.5,
                        "address": "合成地址",
                        "updated_at": 1700000000
                    }),
                ),
                "homework.files" => {
                    let (bytes, sha) = match mode {
                        FakeMode::AssetBytesMismatch => {
                            (MISMATCH_ASSET_BYTES.len(), mismatch_asset_sha256())
                        }
                        FakeMode::OverwriteAsset | FakeMode::CorruptBlob => {
                            (OVERWRITE_ASSET_BYTES.len(), overwrite_asset_sha256())
                        }
                        _ => (ASSET_BYTES.len(), asset_sha256()),
                    };
                    let declared = if mode == FakeMode::AssetBytesMismatch {
                        bytes + 1
                    } else {
                        bytes
                    };
                    json_response(
                        200,
                        &json!({
                            "schema_version": "xxt.asset-manifest/v1",
                            "assets": [
                                {
                                    "id": "a1",
                                    "role": "stem_image",
                                    "source": "objectid",
                                    "status": "materialized",
                                    "filename": "q.png",
                                    "mime": "image/png",
                                    "bytes": declared,
                                    "sha256": sha
                                },
                                {
                                    "id": "a2",
                                    "role": "other",
                                    "source": "direct_url",
                                    "status": "failed",
                                    "error": "远端物化失败"
                                }
                            ],
                            "stats": {
                                "requested": 2,
                                "materialized": 1,
                                "failed": 1,
                                "bytes": bytes
                            }
                        }),
                    )
                }
                "homework.result" => json_response(
                    200,
                    &json!({
                        "schema_version": "xxt.homework-result/v1",
                        "course": "数据结构",
                        "index": 1,
                        "status": "已完成",
                        "title": "第一章 函数与极限 作业",
                        "declared_count": 1,
                        "full_score": "100",
                        "window": null,
                        "score": "88",
                        "sections": [{
                            "title": "一. 单选题（共1题，100分）",
                            "count": 1,
                            "full_score": "100"
                        }],
                        "questions": [{
                            "number": 1,
                            "qid": "9001",
                            "kind": "单选题",
                            "stem": "测试题",
                            "options": [
                                {"key": "A", "label": "A", "text": "甲"},
                                {"key": "B", "label": "B", "text": "乙"}
                            ],
                            "my_answer": "A",
                            "correct_answer": "A",
                            "score": "100"
                        }]
                    }),
                ),
                "homework.show" => json_response(
                    200,
                    &json!({
                        "schema_version": "xxt.asset-manifest/v1",
                        "assets": [{
                            "id": "a1",
                            "role": "stem_image",
                            "source": "objectid",
                            "status": "materialized",
                            "bytes": ASSET_BYTES.len(),
                            "sha256": asset_sha256(),
                            "cookie": "secret-cookie-value",
                            "objectid": "remote-object-secret"
                        }],
                        "stats": {
                            "requested": 1,
                            "materialized": 1,
                            "failed": 0,
                            "bytes": ASSET_BYTES.len()
                        }
                    }),
                ),
                _ => error_response(404, "UnknownCommand", "未知命令"),
            }
        }
        _ => error_response(404, "NotFound", "未找到"),
    }
}

fn json_response(
    status: u16,
    value: &Value,
) -> (u16, &'static str, Vec<u8>, Vec<(&'static str, String)>) {
    (
        status,
        "application/json",
        serde_json::to_vec(value).expect("序列化 fake 响应失败"),
        Vec::new(),
    )
}

fn json_response_bytes(
    status: u16,
    content_type: &'static str,
    body: Vec<u8>,
) -> (u16, &'static str, Vec<u8>, Vec<(&'static str, String)>) {
    (status, content_type, body, Vec::new())
}

fn error_response(
    status: u16,
    code: &str,
    message: &str,
) -> (u16, &'static str, Vec<u8>, Vec<(&'static str, String)>) {
    json_response(
        status,
        &json!({
            "schema_version": "xxt.error/v1",
            "ok": false,
            "error": {
                "code": code,
                "message": message,
                "retryable": false
            }
        }),
    )
}

fn mismatch_asset_sha256() -> String {
    hex(Sha256::digest(MISMATCH_ASSET_BYTES).as_ref())
}

fn overwrite_asset_sha256() -> String {
    hex(Sha256::digest(OVERWRITE_ASSET_BYTES).as_ref())
}

fn agent_pending_json() -> Value {
    json!({
        "schema_version": "xxt.study-pending/v1",
        "runs": [{
            "run_id": "agent-run-1",
            "task_point_key": "tp-1",
            "question_set": agent_question_set_json(),
            "claimable": true,
            "blocked_reason": null,
            "auto_attempts": 0,
            "auto_attempts_limit": 3,
            "events_cursor": 1
        }],
        "events_cursor": 1
    })
}

fn agent_claim_json(released: bool) -> Value {
    let now = unix_now_secs();
    if released {
        return json!({
            "schema_version": "xxt.agent-claim/v1",
            "claim": null,
            "events_cursor": 1
        });
    }
    json!({
        "schema_version": "xxt.agent-claim/v1",
        "claim": {
            "run": "agent-run-1",
            "claim_token": "agent-claim-token-1",
            "lease": 300,
            "server_time": now,
            "lease_until": now + 300,
            "auto_attempts": 1,
            "auto_attempts_limit": 3,
            "question_set": agent_question_set_json(),
            "answer_schema": {}
        },
        "events_cursor": 1
    })
}

fn agent_question_set_json() -> Value {
    json!({
        "schema_version": "xxt.question-set/v1",
        "content_format": "plain_text_asset_refs_v1",
        "questions": []
    })
}

fn unix_now_secs() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_secs() as i64)
        .unwrap_or(0)
}
