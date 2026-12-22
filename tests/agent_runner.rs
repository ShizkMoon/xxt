//! `src/agent/**` 的端到端测试：假 `CommandPort` + 临时编译的跨平台测试驱动。
//!
//! 不访问网络、不依赖本机 pi/codex；驱动由测试用 rustc 编译到系统临时目录。

use std::fs;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::{json, Value};
use sha2::{Digest as _, Sha256};
use xxt::agent::{
    AgentDriver, AgentError, AgentOptions, AgentOutcome, AgentPass, AgentPort, AgentRunner,
    CommandPort, CommandPortAgent, PortError, RemoteHttpPort, AGENT_PASS_VERSION,
    DEFAULT_AGENT_POLL_INTERVAL,
};
use xxt::kernel::config::{AudioMode, Config, TranscribeConfig, TranscribeProvider};
use xxt::kernel::temp::TempRoot;
use xxt_core::contract::v2::{
    answer_schema, AgentClaim, AgentClaimVersion, Answer, AnswerResponse, AnswerSet,
    AnswerSetVersion, AssetManifest, AssetManifestVersion, AssetRole, AssetStats, AssetStatus,
    BlankAnswer, BlankSlot, CheckpointSummary, ChoiceAnswer, Claim, ContentFormat, FillBlankAnswer,
    JobStatus, JobStatusVersion, ManifestAsset, ManifestSource, PauseKind, PendingQuiz, Question,
    QuestionAsset, QuestionOption, QuestionResponse, QuestionSet, QuestionSetVersion, RunKind,
    RunState, StudyPending, StudyPendingVersion, TextAnswer, TextMode,
};

type PortFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

static NEXT_TEST: AtomicU64 = AtomicU64::new(0);

struct TestDir {
    path: PathBuf,
}

impl TestDir {
    fn new(tag: &str) -> Self {
        let path = std::env::temp_dir().join(format!(
            "xxt-agent-test-{}-{}-{}",
            std::process::id(),
            tag,
            NEXT_TEST.fetch_add(1, Ordering::SeqCst)
        ));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).unwrap();
        Self { path }
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TestDir {
    fn drop(&mut self) {
        for _ in 0..20 {
            if fs::remove_dir_all(&self.path).is_ok() {
                return;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    }
}

const HELPER_SRC: &str = r#"
use std::env;
use std::fs;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::thread;
use std::time::Duration;

fn main() {
    let args: Vec<String> = env::args().collect();
    let mode = args.get(1).map(String::as_str).unwrap_or("");
    let workspace = PathBuf::from(args.get(2).map(String::as_str).unwrap_or(""));
    let arg = args.get(3).cloned().unwrap_or_default();
    let arg2 = args.get(4).cloned().unwrap_or_default();
    let arg3 = args.get(5).cloned().unwrap_or_default();

    match mode {
        "solve" => {
            let source = fs::read(&arg).expect("read source answers");
            fs::create_dir_all(workspace.join("out")).unwrap();
            fs::write(workspace.join("out/answers.json"), source).unwrap();
            if !arg3.is_empty() {
                let prompt = fs::read_to_string(workspace.join("prompt.md")).unwrap_or_default();
                fs::write(&arg3, prompt).unwrap();
            }
            if !arg2.is_empty() {
                dump_state(&workspace, &PathBuf::from(&arg2));
            }
        }
        "transcribe" => {
            let audio = fs::read(&workspace).expect("read audio");
            if !arg.is_empty() {
                let out = format!(
                    "CWD {}\nARGV {}\nAUDIO {}\n",
                    env::current_dir().unwrap().display(),
                    env::args().collect::<Vec<_>>().join("|"),
                    workspace.display()
                );
                let mut file = fs::OpenOptions::new()
                    .create(true)
                    .append(true)
                    .open(&arg)
                    .unwrap();
                file.write_all(out.as_bytes()).unwrap();
            }
            print!("{}", String::from_utf8_lossy(&audio));
        }
        "transcribe-trim" => {
            print!("  trimmed transcript  \n\n");
        }
        "transcribe-empty" => {
            print!("  \n\t\n");
        }
        "transcribe-fail" => {
            eprintln!("transcription failed with SECRET-STDERR");
            std::process::exit(3);
        }
        "transcribe-sleep" => {
            thread::sleep(Duration::from_secs(60));
        }
        "transcribe-oversize" => {
            print!("{}", "A".repeat(4096));
        }
        "hold" => {
            let source = fs::read(&arg).expect("read source answers");
            fs::create_dir_all(workspace.join("out")).unwrap();
            fs::write(workspace.join("out/answers.json"), source).unwrap();
            fs::write(&arg2, b"answers-written").unwrap();
            for _ in 0..1000 {
                if Path::new(&arg3).exists() {
                    return;
                }
                thread::sleep(Duration::from_millis(10));
            }
            std::process::exit(9);
        }
        "--help" => {
            if let Ok(marker) = env::var("AGENT_TEST_PROBE_TREE_MARKER") {
                if let Ok(started) = env::var("AGENT_TEST_PROBE_TREE_STARTED") {
                    if !started.is_empty() {
                        let _ = fs::write(started, b"started");
                    }
                }
                let exe = env::current_exe().unwrap();
                Command::new(exe)
                    .arg("grandchild-short")
                    .arg(&workspace)
                    .arg(&marker)
                    .stdin(Stdio::null())
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .spawn()
                    .unwrap();
                thread::sleep(Duration::from_secs(60));
                return;
            }
            if let Ok(counter) = env::var("AGENT_TEST_PROBE_COUNT") {
                let mut file = fs::OpenOptions::new()
                    .create(true)
                    .append(true)
                    .open(counter)
                    .unwrap();
                writeln!(file, "probe").unwrap();
                print!(
                    "--mode --no-session --no-extensions --no-mcp --no-skills --no-context-files"
                );
                return;
            }
            if let Ok(marker) = env::var("AGENT_TEST_MARKER") {
                let _ = fs::write(marker, b"probe-started");
            }
            thread::sleep(Duration::from_secs(60));
        }
        "nonzero" => {
            if !arg.is_empty() {
                // arg is dump path when provided; not used in this mode normally.
            }
            std::process::exit(7);
        }
        "-p" => {
            std::process::exit(7);
        }
        "transcribe-tree" => {
            let started = PathBuf::from(&arg2);
            let marker = PathBuf::from(&arg3);
            fs::write(&started, b"started").unwrap();
            let exe = env::current_exe().unwrap();
            Command::new(exe)
                .arg("grandchild-short")
                .arg(&workspace)
                .arg(&marker)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .unwrap();
            thread::sleep(Duration::from_secs(60));
        }
        "grandchild-short" => {
            thread::sleep(Duration::from_millis(700));
            let _ = fs::write(&arg, b"alive");
        }
        "timeout" => {
            let started = PathBuf::from(&arg);
            let marker = PathBuf::from(&arg2);
            fs::write(&started, b"started").unwrap();
            let exe = env::current_exe().unwrap();
            Command::new(exe)
                .arg("grandchild")
                .arg(&workspace)
                .arg(&marker)
                .spawn()
                .unwrap();
            thread::sleep(Duration::from_secs(60));
        }
        "grandchild" => {
            thread::sleep(Duration::from_secs(4));
            let _ = fs::write(&arg, b"grandchild-alive");
            thread::sleep(Duration::from_secs(1));
        }
        "symlink" => {
            let target = PathBuf::from(&arg);
            fs::create_dir_all(workspace.join("out")).unwrap();
            let link = workspace.join("out").join("answers.json");
            #[cfg(unix)]
            std::os::unix::fs::symlink(&target, &link).unwrap();
            #[cfg(windows)]
            std::os::windows::fs::symlink_file(&target, &link).unwrap();
        }
        "extra" => {
            let source = fs::read(&arg).expect("read source answers");
            fs::create_dir_all(workspace.join("out")).unwrap();
            fs::write(workspace.join("out/answers.json"), source).unwrap();
            fs::write(workspace.join("out/notes.txt"), b"extra").unwrap();
        }
        "attachment" => {
            let source = fs::read(&arg).expect("read source answers");
            fs::create_dir_all(workspace.join("out/attachments")).unwrap();
            fs::write(workspace.join("out/answers.json"), source).unwrap();
            fs::write(workspace.join("out/attachments/blob.bin"), b"blob").unwrap();
        }
        "oversize" => {
            let source = fs::read(&arg).expect("read source answers");
            fs::create_dir_all(workspace.join("out")).unwrap();
            let mut data = source;
            let target = 8 * 1024 * 1024 + 1024;
            data.resize(target, b' ');
            fs::write(workspace.join("out/answers.json"), data).unwrap();
        }
        other => {
            eprintln!("unknown helper mode: {other}");
            std::process::exit(2);
        }
    }
}

fn dump_state(workspace: &Path, dump: &Path) {
    let mut out = String::new();
    out.push_str(&format!("ARGV {}\n", env::args().collect::<Vec<_>>().join("|")));
    if let Ok(cwd) = env::current_dir() {
        out.push_str(&format!("CWD {}\n", cwd.display()));
    }
    let mut vars: Vec<(String, String)> = env::vars().collect();
    vars.sort();
    for (key, value) in vars {
        out.push_str(&format!("ENV {key}={value}\n"));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        if let Ok(meta) = fs::symlink_metadata(workspace) {
            out.push_str(&format!("DIRMODE {:o}\n", meta.permissions().mode() & 0o777));
        }
    }
    let mut entries: Vec<PathBuf> = fs::read_dir(workspace)
        .map(|iter| iter.filter_map(|item| item.ok().map(|e| e.path())).collect())
        .unwrap_or_default();
    entries.sort();
    for entry in entries {
        walk_entry(workspace, &entry, &mut out);
    }
    fs::write(dump, out).unwrap();
}

fn walk_entry(root: &Path, path: &Path, out: &mut String) {
    let rel = path
        .strip_prefix(root)
        .unwrap_or(path)
        .to_string_lossy()
        .replace('\\', "/");
    let meta = match fs::symlink_metadata(path) {
        Ok(meta) => meta,
        Err(_) => return,
    };
    if meta.file_type().is_symlink() {
        out.push_str(&format!("LINK {rel}\n"));
        return;
    }
    if meta.is_dir() {
        out.push_str(&format!("DIR {rel}\n"));
        let mut children: Vec<PathBuf> = fs::read_dir(path)
            .map(|iter| iter.filter_map(|item| item.ok().map(|e| e.path())).collect())
            .unwrap_or_default();
        children.sort();
        for child in children {
            walk_entry(root, &child, out);
        }
        return;
    }
    if meta.is_file() {
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            out.push_str(&format!(
                "MODE {:o} {rel}\n",
                meta.permissions().mode() & 0o777
            ));
        }
        out.push_str(&format!("FILE {rel}\n"));
        let bytes = fs::read(path).unwrap_or_default();
        out.push_str(&String::from_utf8_lossy(&bytes));
        out.push('\n');
    }
}
"#;

fn helper_exe(dir: &TestDir) -> PathBuf {
    let build_dir = dir.path().join("helper-bin");
    fs::create_dir_all(&build_dir).unwrap();
    let exe = build_dir.join(format!("helper{}", std::env::consts::EXE_SUFFIX));
    if exe.is_file() {
        return exe;
    }
    let source = dir.path().join("helper.rs");
    fs::write(&source, HELPER_SRC).unwrap();
    let rustc = std::env::var_os("RUSTC").unwrap_or_else(|| "rustc".into());
    let output = std::process::Command::new(rustc)
        .arg("--edition=2021")
        .arg(&source)
        .arg("-o")
        .arg(&exe)
        .output()
        .expect("run rustc for test helper");
    assert!(
        output.status.success(),
        "compile test helper failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let _ = fs::remove_file(&source);
    exe
}

fn relative_to_current_dir(target: &Path) -> PathBuf {
    let cwd = std::env::current_dir().unwrap();
    let cwd_abs = cwd.canonicalize().unwrap_or(cwd);
    let target_abs = target
        .canonicalize()
        .unwrap_or_else(|_| target.to_path_buf());
    let mut cwd_parts = cwd_abs.components();
    let mut target_parts = target_abs.components();
    let mut common = 0;
    let cwd_vec: Vec<_> = cwd_abs.components().collect();
    let target_vec: Vec<_> = target_abs.components().collect();
    while common < cwd_vec.len()
        && common < target_vec.len()
        && cwd_vec[common] == target_vec[common]
    {
        common += 1;
    }
    let mut result = PathBuf::new();
    for _ in common..cwd_vec.len() {
        result.push("..");
    }
    for part in &target_vec[common..] {
        result.push(part.as_os_str());
    }
    let _ = (&mut cwd_parts, &mut target_parts);
    result
}

fn sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    digest.iter().map(|byte| format!("{byte:02x}")).collect()
}

fn question_set() -> QuestionSet {
    QuestionSet {
        schema_version: QuestionSetVersion,
        run_id: None,
        task_point_key: Some("tp-1".to_string()),
        content_format: ContentFormat::PlainTextAssetRefsV1,
        questions: vec![
            Question {
                qid: "q-choice".to_string(),
                number: 1,
                raw_answer_type: 0,
                type_name: "单选题".to_string(),
                stem: "请选择选项甲。".to_string(),
                response: QuestionResponse::Choice {
                    options: vec![
                        QuestionOption {
                            key: "A".to_string(),
                            label: "A".to_string(),
                            text: "选项甲".to_string(),
                        },
                        QuestionOption {
                            key: "B".to_string(),
                            label: "B".to_string(),
                            text: "选项乙".to_string(),
                        },
                    ],
                },
                assets: vec![],
                children: vec![],
            },
            Question {
                qid: "q-fill".to_string(),
                number: 2,
                raw_answer_type: 2,
                type_name: "填空题".to_string(),
                stem: "填写两个空。".to_string(),
                response: QuestionResponse::FillBlank {
                    blanks: vec![BlankSlot { index: 1 }, BlankSlot { index: 2 }],
                },
                assets: vec![],
                children: vec![],
            },
            Question {
                qid: "q-text".to_string(),
                number: 3,
                raw_answer_type: 4,
                type_name: "简答题".to_string(),
                stem: "简述答案。".to_string(),
                response: QuestionResponse::Text {
                    mode: TextMode::Short,
                },
                assets: vec![],
                children: vec![],
            },
        ],
    }
}

fn valid_answer_set() -> AnswerSet {
    AnswerSet {
        schema_version: AnswerSetVersion,
        answers: vec![
            Answer {
                qid: "q-choice".to_string(),
                response: AnswerResponse::Choice(ChoiceAnswer {
                    option_keys: vec!["A".to_string()],
                }),
            },
            Answer {
                qid: "q-fill".to_string(),
                response: AnswerResponse::FillBlank(FillBlankAnswer {
                    blanks: vec![
                        BlankAnswer {
                            index: 1,
                            text: "甲".to_string(),
                        },
                        BlankAnswer {
                            index: 2,
                            text: "乙".to_string(),
                        },
                    ],
                }),
            },
            Answer {
                qid: "q-text".to_string(),
                response: AnswerResponse::Text(TextAnswer {
                    text: "这是纯文本答案".to_string(),
                }),
            },
        ],
    }
}

fn html_answer_set() -> AnswerSet {
    let mut set = valid_answer_set();
    set.answers[2].response = AnswerResponse::Text(TextAnswer {
        text: "<b>HTML 答案</b>".to_string(),
    });
    set
}

fn empty_manifest() -> AssetManifest {
    AssetManifest {
        schema_version: AssetManifestVersion,
        assets: vec![],
        stats: AssetStats {
            requested: 0,
            materialized: 0,
            failed: 0,
            bytes: 0,
        },
    }
}

fn make_claim(
    run: &str,
    token: &str,
    set: &QuestionSet,
    server_time: i64,
    lease_until: i64,
) -> Claim {
    Claim {
        run: run.to_string(),
        claim_token: token.to_string(),
        lease: (lease_until - server_time).max(0) as u32,
        server_time,
        lease_until,
        auto_attempts: 1,
        auto_attempts_limit: 3,
        question_set: set.clone(),
        answer_schema: answer_schema(set),
    }
}

fn job_status(run_id: &str) -> JobStatus {
    JobStatus {
        schema_version: JobStatusVersion,
        run_id: run_id.to_string(),
        kind: RunKind::Study,
        state: RunState::Done,
        waiting_reason: None,
        not_before: None,
        progress: CheckpointSummary { bytes: 0 },
        result: None,
        attempts: 1,
        events_cursor: 1,
        created_at: 0,
        updated_at: 0,
    }
}

struct FakeState {
    pending: StudyPending,
    claim: Option<Claim>,
    expected_token: Option<String>,
    manifest: AssetManifest,
    answer_error: Option<PortError>,
    answer_status: Option<JobStatus>,
    answer_delay: Duration,
    pending_delay: Duration,
    pending_errors: Vec<PortError>,
    queued_claims: Vec<(StudyPending, Claim)>,
    release_errors: Vec<PortError>,
    blob: Option<Vec<u8>>,
    trust_local: bool,
    calls: Vec<(String, Value)>,
    claim_requests: Vec<Value>,
    released: Vec<(String, String)>,
    submitted: Option<(String, String, AnswerSet)>,
}

struct FakePort {
    state: Arc<Mutex<FakeState>>,
}

impl FakePort {
    fn new(state: Arc<Mutex<FakeState>>) -> Self {
        Self { state }
    }
}

impl CommandPort for FakePort {
    fn trusts_local_asset_paths(&self) -> bool {
        self.state.lock().unwrap().trust_local
    }

    fn invoke(
        &mut self,
        command: &'static str,
        args: Value,
    ) -> PortFuture<'_, Result<Value, PortError>> {
        let state = Arc::clone(&self.state);
        let command = command.to_string();
        Box::pin(async move {
            if command == "study.pending" {
                let (pending, delay, pending_error) = {
                    let mut guard = state.lock().unwrap();
                    guard.calls.push((command.clone(), args.clone()));
                    let error = if guard.pending_errors.is_empty() {
                        None
                    } else {
                        Some(guard.pending_errors.remove(0))
                    };
                    (guard.pending.clone(), guard.pending_delay, error)
                };
                if let Some(err) = pending_error {
                    return Err(err);
                }
                if !delay.is_zero() {
                    tokio::time::sleep(delay).await;
                }
                return serde_json::to_value(&pending)
                    .map_err(|_| PortError::new("Internal", "serialize pending"));
            }
            if command == "study.answer" {
                let (delay, status_override, run, token, answers) = {
                    let mut guard = state.lock().unwrap();
                    guard.calls.push((command.clone(), args.clone()));
                    if let Some(err) = &guard.answer_error {
                        return Err(err.clone());
                    }
                    let run = args
                        .get("run")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string();
                    let token = args
                        .get("claim_token")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string();
                    let answers = serde_json::from_value::<AnswerSet>(
                        args.get("answers").cloned().unwrap_or(Value::Null),
                    )
                    .map_err(|_| PortError::new("ValidationFailed", "bad answers payload"))?;
                    (
                        guard.answer_delay,
                        guard.answer_status.clone(),
                        run,
                        token,
                        answers,
                    )
                };
                let status = status_override.unwrap_or_else(|| job_status(&run));
                if !delay.is_zero() {
                    tokio::time::sleep(delay).await;
                }
                let mut guard = state.lock().unwrap();
                guard.submitted = Some((run, token, answers));
                if status.state == RunState::Done && !guard.queued_claims.is_empty() {
                    let (pending, claim) = guard.queued_claims.remove(0);
                    guard.expected_token = Some(claim.claim_token.clone());
                    guard.pending = pending;
                    guard.claim = Some(claim);
                }
                return serde_json::to_value(status)
                    .map_err(|_| PortError::new("Internal", "serialize status"));
            }
            let mut guard = state.lock().unwrap();
            guard.calls.push((command.clone(), args.clone()));
            match command.as_str() {
                "study.claim" => {
                    if let Some(release) = args.get("release").and_then(Value::as_str) {
                        let run = args
                            .get("run")
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .to_string();
                        if !guard.release_errors.is_empty() {
                            return Err(guard.release_errors.remove(0));
                        }
                        guard.released.push((run, release.to_string()));
                        if guard.expected_token.as_deref() != Some(release) {
                            return Err(PortError::new("ClaimExpired", "token mismatch"));
                        }
                        if !guard.queued_claims.is_empty() {
                            let (pending, claim) = guard.queued_claims.remove(0);
                            guard.expected_token = Some(claim.claim_token.clone());
                            guard.pending = pending;
                            guard.claim = Some(claim);
                        }
                        Ok(serde_json::to_value(AgentClaim {
                            schema_version: AgentClaimVersion,
                            claim: None,
                            events_cursor: 1,
                        })
                        .unwrap())
                    } else {
                        guard.claim_requests.push(args.clone());
                        let claim = guard.claim.take();
                        Ok(serde_json::to_value(AgentClaim {
                            schema_version: AgentClaimVersion,
                            claim,
                            events_cursor: 1,
                        })
                        .unwrap())
                    }
                }
                "study.files" => serde_json::to_value(&guard.manifest)
                    .map_err(|_| PortError::new("Internal", "serialize manifest")),
                _ => Err(PortError::new("UnknownCommand", command)),
            }
        })
    }

    fn fetch_blob(&mut self, sha256: String) -> PortFuture<'_, Result<Vec<u8>, PortError>> {
        let state = Arc::clone(&self.state);
        Box::pin(async move {
            let guard = state.lock().unwrap();
            let Some(bytes) = guard.blob.clone() else {
                return Err(PortError::new("Unsupported", "blob disabled"));
            };
            if sha256_hex(&bytes) != sha256 {
                return Err(PortError::new("BlobDigestMismatch", "blob digest mismatch"));
            }
            Ok(bytes)
        })
    }
}

fn pending_with(run: &str, set: &QuestionSet, claimable: bool) -> StudyPending {
    StudyPending {
        schema_version: StudyPendingVersion,
        runs: vec![PendingQuiz {
            run_id: run.to_string(),
            task_point_key: "tp-1".to_string(),
            question_set: set.clone(),
            claimable,
            blocked_reason: if claimable {
                None
            } else {
                Some(xxt_core::contract::v2::BlockedReason::Unsupported)
            },
            auto_attempts: 0,
            auto_attempts_limit: 3,
            events_cursor: 1,
        }],
        events_cursor: 1,
    }
}

fn empty_pending() -> StudyPending {
    StudyPending {
        schema_version: StudyPendingVersion,
        runs: vec![],
        events_cursor: 1,
    }
}

fn make_state(
    pending: StudyPending,
    claim: Option<Claim>,
    manifest: AssetManifest,
) -> Arc<Mutex<FakeState>> {
    let expected_token = claim.as_ref().map(|claim| claim.claim_token.clone());
    Arc::new(Mutex::new(FakeState {
        pending,
        claim,
        expected_token,
        manifest,
        answer_error: None,
        answer_status: None,
        answer_delay: Duration::ZERO,
        pending_delay: Duration::ZERO,
        pending_errors: vec![],
        queued_claims: vec![],
        release_errors: vec![],
        blob: None,
        trust_local: true,
        calls: vec![],
        claim_requests: vec![],
        released: vec![],
        submitted: None,
    }))
}

async fn run_once(
    state: Arc<Mutex<FakeState>>,
    options: AgentOptions,
) -> Result<Option<AgentPass>, AgentError> {
    let port = CommandPortAgent::new(FakePort::new(state));
    let mut runner = AgentRunner::new(options, port);
    runner.run_once().await
}

/// 基准 profile id 均小于 100_000；叠加按进程号错开的空间，避免并行测试进程
/// 共享 `assets/<profile>` 与 `agent/<profile>` 下的目录和 CAS 文件。
fn test_profile(base: i64) -> i64 {
    const SPAN: i64 = 100_000;
    base + (i64::from(std::process::id()) + 1) * SPAN
}

/// 同一测试二进制内各用例的 run_id 已互不相同；再附加进程级盐，避免并行运行
/// 多个测试进程时在共享的 `%TEMP%/xxt/agent` 下落到同一工作区目录、互删对方 attempt。
fn test_run_id(base: &str) -> &'static str {
    use std::sync::OnceLock;
    static SALT: OnceLock<String> = OnceLock::new();
    let salt = SALT.get_or_init(|| {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        format!("p{}-{nanos:x}", std::process::id())
    });
    // 每次调用只泄漏几十字节，测试进程生命周期内总量有界。
    Box::leak(format!("{base}-{salt}").into_boxed_str())
}

fn command_options(profile_id: i64, argv: Vec<String>) -> AgentOptions {
    let mut options = AgentOptions::new(
        AgentDriver::Command,
        format!("test-{profile_id}"),
        profile_id,
    );
    options.once = true;
    options.poll_interval = Duration::from_millis(10);
    options.command_argv = argv;
    options
}

fn write_answers_file(dir: &TestDir, name: &str, set: &AnswerSet) -> PathBuf {
    let path = dir.path().join(name);
    fs::write(&path, serde_json::to_vec(set).unwrap()).unwrap();
    path
}

fn workspace_run_dir(profile_id: i64, run_id: &str) -> PathBuf {
    TempRoot::new()
        .root()
        .join("agent")
        .join(profile_id.to_string())
        .join(run_id)
}

fn assert_cleaned(profile_id: i64, run_id: &str) {
    let path = workspace_run_dir(profile_id, run_id);
    assert!(
        !path.exists(),
        "工作区/run 目录应被清理：{}",
        path.display()
    );
}

fn write_dump_source(dir: &TestDir) -> PathBuf {
    write_answers_file(dir, "answers.json", &valid_answer_set())
}

#[tokio::test]
async fn success_submits_answer_emits_clean_pass_and_cleans_workspace() {
    let dir = TestDir::new("success");
    let helper = helper_exe(&dir);
    let answers_path = write_dump_source(&dir);
    let dump_path = dir.path().join("dump.txt");
    let run_id = test_run_id("run-success-1");
    let token = "claim-secret-token-9f3a7c";
    let profile_id = test_profile(9101);
    let set = question_set();

    let asset_bytes = b"PNGDATA";
    let asset_sha = sha256_hex(asset_bytes);
    let asset_source = TempRoot::new()
        .asset_path(Some(profile_id), &asset_sha, "png")
        .unwrap();
    fs::create_dir_all(asset_source.parent().unwrap()).unwrap();
    fs::write(&asset_source, asset_bytes).unwrap();
    let manifest = AssetManifest {
        schema_version: AssetManifestVersion,
        assets: vec![ManifestAsset {
            id: "objectid-secret-asset-1".to_string(),
            qid: Some("q-choice".to_string()),
            child_id: None,
            material_id: None,
            role: AssetRole::StemImage,
            option_key: None,
            source: ManifestSource::DirectUrl,
            status: AssetStatus::Materialized,
            filename: Some("secret-original-name.png".to_string()),
            mime: Some("image/png".to_string()),
            bytes: Some(asset_bytes.len() as u64),
            sha256: Some(asset_sha.clone()),
            path: Some(asset_source.to_string_lossy().to_string()),
            error: None,
        }],
        stats: AssetStats {
            requested: 1,
            materialized: 1,
            failed: 0,
            bytes: asset_bytes.len() as u64,
        },
    };

    let claim = make_claim(run_id, token, &set, 1_000, 1_600);
    let state = make_state(pending_with(run_id, &set, true), Some(claim), manifest);
    let options = command_options(
        profile_id,
        vec![
            helper.to_string_lossy().to_string(),
            "solve".to_string(),
            "{workspace}".to_string(),
            answers_path.to_string_lossy().to_string(),
            dump_path.to_string_lossy().to_string(),
        ],
    );

    let pass = run_once(Arc::clone(&state), options)
        .await
        .expect("run_once succeeds")
        .expect("claimed one task");
    assert_eq!(pass.schema_version, AGENT_PASS_VERSION);
    assert_eq!(pass.profile_id, profile_id);
    assert_eq!(pass.run_id, run_id);
    assert_eq!(
        pass.outcome,
        AgentOutcome::Submitted,
        "unexpected pass: {pass:?}"
    );
    assert_eq!(pass.error_code, None);

    let line = pass.to_ndjson_line();
    assert!(line.ends_with('\n'));
    let parsed: Value = serde_json::from_str(line.trim()).unwrap();
    let keys: Vec<&str> = parsed
        .as_object()
        .unwrap()
        .keys()
        .map(String::as_str)
        .collect();
    assert_eq!(
        keys,
        vec![
            "error_code",
            "outcome",
            "profile_id",
            "run_id",
            "schema_version"
        ]
    );
    assert_eq!(parsed["schema_version"], json!(AGENT_PASS_VERSION));
    assert!(parsed["error_code"].is_null());
    assert!(!line.contains(token));
    assert!(!line.contains("这是纯文本答案"));
    assert!(!line.contains("claim_token"));
    assert!(!line.contains("question_set"));

    let st = state.lock().unwrap();
    let names: Vec<&str> = st.calls.iter().map(|(name, _)| name.as_str()).collect();
    assert_eq!(
        names,
        vec![
            "study.pending",
            "study.claim",
            "study.files",
            "study.answer"
        ]
    );
    assert_eq!(st.claim_requests.len(), 1);
    assert_eq!(st.claim_requests[0]["lease"], json!(600));
    assert!(st.claim_requests[0].get("run").is_none());
    assert!(st.released.is_empty());
    let (submitted_run, submitted_token, submitted_answers) =
        st.submitted.as_ref().expect("study.answer called");
    assert_eq!(submitted_run, run_id);
    assert_eq!(submitted_token, token);
    assert_eq!(submitted_answers, &valid_answer_set());
    drop(st);

    let dump = fs::read_to_string(&dump_path).unwrap();
    assert!(dump.contains("FILE task.json"));
    assert!(dump.contains("FILE question-set.json"));
    assert!(dump.contains("FILE answer.schema.json"));
    assert!(dump.contains("FILE prompt.md"));
    assert!(dump.contains(&format!("FILE assets/{asset_sha}.png")));
    assert!(dump.contains("xxt.agent-task/v1"));
    assert!(dump.contains(&format!("assets/{asset_sha}.png")));
    assert!(!dump.contains(token), "claim_token 不得写入工作区或 env");
    assert!(!dump.contains("claim_token"));
    assert!(!dump.contains("objectid"));
    assert!(!dump.contains("objectid-secret-asset-1"));
    assert!(!dump.contains("secret-original-name.png"));
    assert!(dump.contains("ARGV"));
    assert!(!dump.contains("{workspace}"), "argv 模板应已展开工作区路径");
    assert!(dump.contains("asset-1"));
    #[cfg(unix)]
    assert!(dump.contains("DIRMODE 700"), "工作区目录应为 0700");
    assert_cleaned(profile_id, run_id);
}

#[tokio::test]
async fn invalid_answer_is_not_submitted_releases_claim_and_cleans_workspace() {
    let dir = TestDir::new("invalid-answer");
    let helper = helper_exe(&dir);
    let invalid_path = write_answers_file(&dir, "invalid.json", &html_answer_set());
    let run_id = test_run_id("run-invalid-1");
    let token = "claim-token-invalid-1234";
    let profile_id = test_profile(9102);
    let set = question_set();
    let claim = make_claim(run_id, token, &set, 1_000, 1_600);
    let state = make_state(
        pending_with(run_id, &set, true),
        Some(claim),
        empty_manifest(),
    );
    let options = command_options(
        profile_id,
        vec![
            helper.to_string_lossy().to_string(),
            "solve".to_string(),
            "{workspace}".to_string(),
            invalid_path.to_string_lossy().to_string(),
        ],
    );

    let pass = run_once(Arc::clone(&state), options)
        .await
        .unwrap()
        .expect("claimed one task");
    assert_eq!(pass.outcome, AgentOutcome::Failed);
    assert_eq!(pass.error_code.as_deref(), Some("ValidationFailed"));

    let st = state.lock().unwrap();
    let names: Vec<&str> = st.calls.iter().map(|(name, _)| name.as_str()).collect();
    assert_eq!(
        names,
        vec!["study.pending", "study.claim", "study.files", "study.claim"]
    );
    assert!(st.submitted.is_none(), "校验失败不得调用 study.answer");
    assert_eq!(st.released, vec![(run_id.to_string(), token.to_string())]);
    drop(st);
    assert_cleaned(profile_id, run_id);
}

#[tokio::test]
async fn rejection_cases_symlink_extra_attachment_oversize() {
    let dir = TestDir::new("reject-cases");
    let helper = helper_exe(&dir);
    let valid_path = write_dump_source(&dir);
    let set = question_set();
    for (offset, mode) in ["symlink", "extra", "attachment", "oversize"]
        .iter()
        .enumerate()
    {
        let run_id = test_run_id(&format!("run-reject-{mode}"));
        let token = format!("claim-token-reject-{mode}");
        let profile_id = test_profile(9110 + offset as i64);
        let claim = make_claim(run_id, &token, &set, 1_000, 1_600);
        let state = make_state(
            pending_with(run_id, &set, true),
            Some(claim),
            empty_manifest(),
        );
        let options = command_options(
            profile_id,
            vec![
                helper.to_string_lossy().to_string(),
                mode.to_string(),
                "{workspace}".to_string(),
                valid_path.to_string_lossy().to_string(),
            ],
        );
        let pass = run_once(Arc::clone(&state), options)
            .await
            .unwrap()
            .expect("claimed one task");
        assert_eq!(pass.outcome, AgentOutcome::Failed, "mode {mode}");
        assert_eq!(
            pass.error_code.as_deref(),
            Some("ValidationFailed"),
            "mode {mode}"
        );
        let st = state.lock().unwrap();
        assert!(st.submitted.is_none(), "mode {mode} 不得提交");
        assert_eq!(
            st.released,
            vec![(run_id.to_string(), token.clone())],
            "mode {mode} 应释放认领"
        );
        drop(st);
        assert_cleaned(profile_id, run_id);
    }
}

#[tokio::test]
async fn timeout_kills_process_tree_releases_claim_and_cleans_workspace() {
    let dir = TestDir::new("timeout");
    let helper = helper_exe(&dir);
    let started_marker = dir.path().join("started.txt");
    let grandchild_marker = dir.path().join("grandchild-alive.txt");
    let run_id = test_run_id("run-timeout-1");
    let token = "claim-token-timeout-1234";
    let profile_id = test_profile(9120);
    let set = question_set();
    // server_time=1000, lease_until=1032 → 执行窗口 = 32 - 30 = 2 s。
    let claim = make_claim(run_id, token, &set, 1_000, 1_032);
    let state = make_state(
        pending_with(run_id, &set, true),
        Some(claim),
        empty_manifest(),
    );
    let options = command_options(
        profile_id,
        vec![
            helper.to_string_lossy().to_string(),
            "timeout".to_string(),
            "{workspace}".to_string(),
            started_marker.to_string_lossy().to_string(),
            grandchild_marker.to_string_lossy().to_string(),
        ],
    );

    let began = Instant::now();
    let pass = run_once(Arc::clone(&state), options)
        .await
        .unwrap()
        .expect("claimed one task");
    let elapsed = began.elapsed();
    assert!(
        elapsed >= Duration::from_millis(1_500),
        "应等待到截止时间：{elapsed:?}"
    );
    assert_eq!(pass.outcome, AgentOutcome::Failed);
    assert_eq!(pass.error_code.as_deref(), Some("Timeout"));
    assert!(started_marker.exists(), "测试驱动应已启动");

    {
        let st = state.lock().unwrap();
        assert!(st.submitted.is_none());
        assert_eq!(st.released, vec![(run_id.to_string(), token.to_string())]);
    }
    assert_cleaned(profile_id, run_id);

    // 孙进程本应在 4 s 后写 marker；若整棵进程树被杀则不会出现。
    tokio::time::sleep(Duration::from_millis(2_800)).await;
    assert!(!grandchild_marker.exists(), "超时后子进程/孙进程必须被杀掉");
}

#[tokio::test]
async fn insufficient_lease_releases_without_running_driver() {
    let dir = TestDir::new("lease");
    let helper = helper_exe(&dir);
    let marker = dir.path().join("should-not-exist");
    let run_id = test_run_id("run-lease-1");
    let token = "claim-token-lease-1234";
    let profile_id = test_profile(9125);
    let set = question_set();
    // 剩余恰好 30 s：视为认领无效，直接释放且不建工作区/不启动驱动。
    let claim = make_claim(run_id, token, &set, 1_000, 1_030);
    let state = make_state(
        pending_with(run_id, &set, true),
        Some(claim),
        empty_manifest(),
    );
    let options = command_options(
        profile_id,
        vec![
            helper.to_string_lossy().to_string(),
            "nonzero".to_string(),
            "{workspace}".to_string(),
            marker.to_string_lossy().to_string(),
        ],
    );
    let pass = run_once(Arc::clone(&state), options)
        .await
        .unwrap()
        .expect("claimed one task");
    assert_eq!(pass.outcome, AgentOutcome::Failed);
    assert_eq!(pass.error_code.as_deref(), Some("ClaimExpired"));
    let st = state.lock().unwrap();
    assert_eq!(
        st.calls
            .iter()
            .map(|(name, _)| name.as_str())
            .collect::<Vec<_>>(),
        vec!["study.pending", "study.claim", "study.claim"]
    );
    assert_eq!(st.released, vec![(run_id.to_string(), token.to_string())]);
    drop(st);
    assert!(!marker.exists());
    assert_cleaned(profile_id, run_id);
}

static ENV_LOCK: Mutex<()> = Mutex::new(());

#[tokio::test]
#[allow(clippy::await_holding_lock)]
async fn env_whitelist_hides_parent_secrets_and_passes_listed_vars() {
    let _env_lock = ENV_LOCK.lock().unwrap();
    let dir = TestDir::new("env");
    let helper = helper_exe(&dir);
    let answers_path = write_dump_source(&dir);
    let dump_path = dir.path().join("env-dump.txt");
    let run_id = test_run_id("run-env-1");
    let token = "claim-token-env-1234";
    let profile_id = test_profile(9130);
    let set = question_set();
    let claim = make_claim(run_id, token, &set, 1_000, 1_600);
    let state = make_state(
        pending_with(run_id, &set, true),
        Some(claim),
        empty_manifest(),
    );

    struct EnvGuard(&'static [&'static str]);
    impl Drop for EnvGuard {
        fn drop(&mut self) {
            for name in self.0 {
                std::env::remove_var(name);
            }
        }
    }
    const NAMES: &[&str] = &[
        "AGENT_TEST_ALLOWED",
        "AGENT_TEST_BLOCKED",
        "XXT_PARENT_SECRET",
        "CHAOXING_COOKIE",
    ];
    let _guard = EnvGuard(NAMES);
    std::env::set_var("AGENT_TEST_ALLOWED", "allowed-value");
    std::env::set_var("AGENT_TEST_BLOCKED", "blocked-value");
    std::env::set_var("XXT_PARENT_SECRET", "xxt-secret-value");
    std::env::set_var("CHAOXING_COOKIE", "chaoxing-cookie-value");

    let mut options = command_options(
        profile_id,
        vec![
            helper.to_string_lossy().to_string(),
            "solve".to_string(),
            "{workspace}".to_string(),
            answers_path.to_string_lossy().to_string(),
            dump_path.to_string_lossy().to_string(),
        ],
    );
    options.pass_env = vec!["AGENT_TEST_ALLOWED".to_string()];

    let pass = run_once(Arc::clone(&state), options)
        .await
        .unwrap()
        .expect("claimed one task");
    assert_eq!(pass.outcome, AgentOutcome::Submitted);

    let dump = fs::read_to_string(&dump_path).unwrap();
    assert!(dump.contains("ENV AGENT_TEST_ALLOWED=allowed-value"));
    assert!(dump.contains("ENV PATH="));
    assert!(!dump.contains("ENV AGENT_TEST_BLOCKED="));
    assert!(!dump.contains("XXT_PARENT_SECRET"));
    assert!(!dump.contains("CHAOXING_COOKIE"));
    assert!(!dump.contains("blocked-value"));
    assert!(!dump.contains("xxt-secret-value"));
    assert!(!dump.contains("chaoxing-cookie-value"));
    assert!(!dump.contains(token));
    assert_cleaned(profile_id, run_id);
}

#[tokio::test]
async fn driver_nonzero_exit_releases_and_cleans_workspace() {
    let dir = TestDir::new("nonzero");
    let helper = helper_exe(&dir);
    let run_id = test_run_id("run-nonzero-1");
    let token = "claim-token-nonzero-1234";
    let profile_id = test_profile(9140);
    let set = question_set();
    let claim = make_claim(run_id, token, &set, 1_000, 1_600);
    let state = make_state(
        pending_with(run_id, &set, true),
        Some(claim),
        empty_manifest(),
    );
    let options = command_options(
        profile_id,
        vec![
            helper.to_string_lossy().to_string(),
            "nonzero".to_string(),
            "{workspace}".to_string(),
            dir.path().join("unused").to_string_lossy().to_string(),
        ],
    );
    let pass = run_once(Arc::clone(&state), options)
        .await
        .unwrap()
        .expect("claimed one task");
    assert_eq!(pass.outcome, AgentOutcome::Failed);
    assert_eq!(pass.error_code.as_deref(), Some("DriverFailed"));
    let st = state.lock().unwrap();
    assert!(st.submitted.is_none());
    assert_eq!(st.released, vec![(run_id.to_string(), token.to_string())]);
    drop(st);
    assert_cleaned(profile_id, run_id);
}

#[tokio::test]
async fn once_without_claimable_task_exits_without_claim() {
    let dir = TestDir::new("once");
    let helper = helper_exe(&dir);
    let set = question_set();

    let state = make_state(empty_pending(), None, empty_manifest());
    let options = command_options(
        9150,
        vec![
            helper.to_string_lossy().to_string(),
            "nonzero".to_string(),
            "{workspace}".to_string(),
        ],
    );
    let pass = run_once(Arc::clone(&state), options).await.unwrap();
    assert!(pass.is_none());
    {
        let st = state.lock().unwrap();
        assert_eq!(
            st.calls
                .iter()
                .map(|(name, _)| name.as_str())
                .collect::<Vec<_>>(),
            vec!["study.pending"]
        );
        assert!(st.claim_requests.is_empty());
    }

    let run_id = test_run_id("run-blocked-1");
    let claim = make_claim(run_id, "token-blocked", &set, 1_000, 1_600);
    let state = make_state(
        pending_with(run_id, &set, false),
        Some(claim),
        empty_manifest(),
    );
    let options = command_options(
        9151,
        vec![
            helper.to_string_lossy().to_string(),
            "nonzero".to_string(),
            "{workspace}".to_string(),
        ],
    );
    let pass = run_once(Arc::clone(&state), options).await.unwrap();
    assert!(pass.is_none());
    let st = state.lock().unwrap();
    assert_eq!(
        st.calls
            .iter()
            .map(|(name, _)| name.as_str())
            .collect::<Vec<_>>(),
        vec!["study.pending"]
    );
}

#[tokio::test]
async fn missing_pi_and_codex_report_config_error_before_claiming() {
    let dir = TestDir::new("missing-drivers");
    let state = make_state(empty_pending(), None, empty_manifest());

    let mut pi_options = AgentOptions::new(AgentDriver::Pi, "test-pi", 9160);
    pi_options.once = true;
    pi_options.driver_path = Some(dir.path().join("missing-pi-binary"));
    let err = run_once(Arc::clone(&state), pi_options).await.unwrap_err();
    assert!(
        matches!(&err, AgentError::Config(message) if message.contains("pi")),
        "{err}"
    );
    assert_eq!(err.error_code(), "ConfigInvalid");

    let mut codex_options = AgentOptions::new(AgentDriver::Codex, "test-codex", 9161);
    codex_options.once = true;
    codex_options.driver_path = Some(dir.path().join("missing-codex-binary"));
    let err = run_once(Arc::clone(&state), codex_options)
        .await
        .unwrap_err();
    assert!(
        matches!(&err, AgentError::Config(message) if message.contains("codex")),
        "{err}"
    );
    assert_eq!(err.error_code(), "ConfigInvalid");

    let st = state.lock().unwrap();
    assert!(st.calls.is_empty(), "driver 不可用时不得发起 study 调用");
}

#[tokio::test]
async fn answer_port_failure_releases_and_reports_port_code() {
    let dir = TestDir::new("answer-failure");
    let helper = helper_exe(&dir);
    let answers_path = write_dump_source(&dir);
    let run_id = test_run_id("run-answer-fail-1");
    let token = "claim-token-answer-fail-1234";
    let profile_id = test_profile(9170);
    let set = question_set();
    let claim = make_claim(run_id, token, &set, 1_000, 1_600);
    let state = make_state(
        pending_with(run_id, &set, true),
        Some(claim),
        empty_manifest(),
    );
    state.lock().unwrap().answer_error = Some(PortError::new("Conflict", "busy"));
    let options = command_options(
        profile_id,
        vec![
            helper.to_string_lossy().to_string(),
            "solve".to_string(),
            "{workspace}".to_string(),
            answers_path.to_string_lossy().to_string(),
        ],
    );
    let pass = run_once(Arc::clone(&state), options)
        .await
        .unwrap()
        .expect("claimed one task");
    assert_eq!(pass.outcome, AgentOutcome::Failed);
    assert_eq!(pass.error_code.as_deref(), Some("Conflict"));
    let st = state.lock().unwrap();
    let names: Vec<&str> = st.calls.iter().map(|(name, _)| name.as_str()).collect();
    assert_eq!(
        names,
        vec![
            "study.pending",
            "study.claim",
            "study.files",
            "study.answer",
            "study.claim"
        ]
    );
    assert_eq!(st.released, vec![(run_id.to_string(), token.to_string())]);
    drop(st);
    assert_cleaned(profile_id, run_id);
}

fn manifest_with(asset: ManifestAsset) -> AssetManifest {
    let bytes = asset.bytes.unwrap_or(0);
    AssetManifest {
        schema_version: AssetManifestVersion,
        assets: vec![asset],
        stats: AssetStats {
            requested: 1,
            materialized: 1,
            failed: 0,
            bytes,
        },
    }
}

fn test_asset(id: &str, bytes: &[u8], path: Option<String>) -> ManifestAsset {
    ManifestAsset {
        id: id.to_string(),
        qid: Some("q-choice".to_string()),
        child_id: None,
        material_id: None,
        role: AssetRole::StemImage,
        option_key: None,
        source: ManifestSource::DirectUrl,
        status: AssetStatus::Materialized,
        filename: Some("secret-original-name.png".to_string()),
        mime: Some("image/png".to_string()),
        bytes: Some(bytes.len() as u64),
        sha256: Some(sha256_hex(bytes)),
        path,
        error: None,
    }
}

#[tokio::test]
async fn local_asset_path_must_stay_in_temp_assets_and_match_bytes_digest() {
    let dir = TestDir::new("asset-local");
    let helper = helper_exe(&dir);
    let set = question_set();
    let asset_bytes = b"ASSET-DATA-1";

    // 1) 本机 path 指向 TempRoot/assets 之外，即使字节与摘要完全正确也必须拒绝。
    let external = dir.path().join("outside.png");
    fs::write(&external, asset_bytes).unwrap();
    let cases: Vec<(&str, ManifestAsset, bool)> = vec![
        (
            "escape",
            test_asset(
                "objectid-asset-escape",
                asset_bytes,
                Some(external.to_string_lossy().to_string()),
            ),
            true,
        ),
        (
            "over-limit",
            ManifestAsset {
                bytes: Some(200 * 1024 * 1024 + 1),
                path: None,
                ..test_asset("objectid-asset-big", asset_bytes, None)
            },
            true,
        ),
    ];
    for (offset, (tag, asset, trust_local)) in cases.into_iter().enumerate() {
        let run_id = test_run_id(&format!("run-asset-{tag}"));
        let token = format!("claim-token-asset-{tag}");
        let profile_id = test_profile(9200 + offset as i64);
        let claim = make_claim(run_id, &token, &set, 1_000, 1_600);
        let state = make_state(
            pending_with(run_id, &set, true),
            Some(claim),
            manifest_with(asset),
        );
        state.lock().unwrap().trust_local = trust_local;
        let answers_path = write_dump_source(&dir);
        let options = command_options(
            profile_id,
            vec![
                helper.to_string_lossy().to_string(),
                "solve".to_string(),
                "{workspace}".to_string(),
                answers_path.to_string_lossy().to_string(),
            ],
        );
        let pass = run_once(Arc::clone(&state), options)
            .await
            .unwrap()
            .expect("claimed one task");
        assert_eq!(pass.outcome, AgentOutcome::Failed, "case {tag}");
        assert_eq!(
            pass.error_code.as_deref(),
            Some("InputMissing"),
            "case {tag}"
        );
        let st = state.lock().unwrap();
        assert!(st.submitted.is_none(), "case {tag}");
        assert_eq!(
            st.released,
            vec![(run_id.to_string(), token.clone())],
            "case {tag}"
        );
        drop(st);
        assert_cleaned(profile_id, run_id);
    }

    // 2) CAS 内文件字节与 manifest 声明不一致（长度相同）也必须拒绝。
    let sha_expected = sha256_hex(asset_bytes);
    let cas_path = TempRoot::new()
        .asset_path(Some(test_profile(9202)), &sha_expected, "png")
        .unwrap();
    fs::create_dir_all(cas_path.parent().unwrap()).unwrap();
    fs::write(&cas_path, b"ASSET-DATA-2").unwrap();
    let mut mismatch_asset = test_asset(
        "objectid-asset-digest",
        asset_bytes,
        Some(cas_path.to_string_lossy().to_string()),
    );
    mismatch_asset.sha256 = Some(sha_expected);
    let run_id = test_run_id("run-asset-digest");
    let token = "claim-token-asset-digest";
    let profile_id = test_profile(9202);
    let claim = make_claim(run_id, token, &set, 1_000, 1_600);
    let state = make_state(
        pending_with(run_id, &set, true),
        Some(claim),
        manifest_with(mismatch_asset),
    );
    let answers_path = write_dump_source(&dir);
    let options = command_options(
        profile_id,
        vec![
            helper.to_string_lossy().to_string(),
            "solve".to_string(),
            "{workspace}".to_string(),
            answers_path.to_string_lossy().to_string(),
        ],
    );
    let pass = run_once(Arc::clone(&state), options)
        .await
        .unwrap()
        .expect("claimed one task");
    assert_eq!(pass.outcome, AgentOutcome::Failed);
    assert_eq!(pass.error_code.as_deref(), Some("InputMissing"));
    assert!(state.lock().unwrap().submitted.is_none());
    assert_cleaned(profile_id, run_id);
}

#[tokio::test]
async fn remote_port_ignores_manifest_path_and_uses_fetch_blob() {
    let dir = TestDir::new("asset-remote");
    let helper = helper_exe(&dir);
    let answers_path = write_dump_source(&dir);
    let dump_path = dir.path().join("dump.txt");
    let run_id = test_run_id("run-asset-remote");
    let token = "claim-token-asset-remote";
    let profile_id = test_profile(9210);
    let set = question_set();
    let asset_bytes = b"REMOTE-ASSET";
    let external = dir.path().join("outside.bin");
    // path 指向内容错误的本地文件；远程端口必须完全忽略 path，只走 fetch_blob。
    fs::write(&external, b"WRONG-LOCAL-FILE").unwrap();
    let manifest = manifest_with(test_asset(
        "objectid-remote",
        asset_bytes,
        Some(external.to_string_lossy().to_string()),
    ));
    let claim = make_claim(run_id, token, &set, 1_000, 1_600);
    let state = make_state(pending_with(run_id, &set, true), Some(claim), manifest);
    {
        let mut st = state.lock().unwrap();
        st.trust_local = false;
        st.blob = Some(asset_bytes.to_vec());
    }
    let options = command_options(
        profile_id,
        vec![
            helper.to_string_lossy().to_string(),
            "solve".to_string(),
            "{workspace}".to_string(),
            answers_path.to_string_lossy().to_string(),
            dump_path.to_string_lossy().to_string(),
        ],
    );
    let pass = run_once(Arc::clone(&state), options)
        .await
        .unwrap()
        .expect("claimed one task");
    assert_eq!(pass.outcome, AgentOutcome::Submitted, "pass: {pass:?}");
    let dump = fs::read_to_string(&dump_path).unwrap();
    assert!(dump.contains(&format!("FILE assets/{}.png", sha256_hex(asset_bytes))));
    assert!(!dump.contains("WRONG-LOCAL-FILE"));
    assert!(!dump.contains("objectid-remote"));
    assert_cleaned(profile_id, run_id);
}

#[tokio::test]
async fn job_status_failed_or_waiting_is_never_reported_as_submitted() {
    let dir = TestDir::new("status");
    let helper = helper_exe(&dir);
    let answers_path = write_dump_source(&dir);
    let set = question_set();
    let cases = [
        (RunState::Failed, None, "AnswerFailed"),
        (RunState::Dead, None, "AnswerFailed"),
        (RunState::Waiting, Some(PauseKind::Answer), "AnswerRejected"),
        (RunState::Waiting, Some(PauseKind::Captcha), "Captcha"),
        (RunState::Waiting, None, "AnswerPending"),
    ];
    for (offset, (run_state, waiting_reason, expected_code)) in cases.into_iter().enumerate() {
        let run_id = test_run_id(&format!("run-status-{}", offset + 1));
        let token = format!("claim-token-status-{}", offset + 1);
        let profile_id = test_profile(9220 + offset as i64);
        let claim = make_claim(run_id, &token, &set, 1_000, 1_600);
        let state = make_state(
            pending_with(run_id, &set, true),
            Some(claim),
            empty_manifest(),
        );
        let mut status = job_status(run_id);
        status.state = run_state;
        status.waiting_reason = waiting_reason;
        status.result = Some(json!({ "secret": "题干答案-result-secret" }));
        state.lock().unwrap().answer_status = Some(status);

        let options = command_options(
            profile_id,
            vec![
                helper.to_string_lossy().to_string(),
                "solve".to_string(),
                "{workspace}".to_string(),
                answers_path.to_string_lossy().to_string(),
            ],
        );
        let pass = run_once(Arc::clone(&state), options)
            .await
            .unwrap()
            .expect("claimed one task");
        assert_eq!(pass.outcome, AgentOutcome::Failed, "case {offset}");
        assert_eq!(
            pass.error_code.as_deref(),
            Some(expected_code),
            "case {offset}"
        );
        let line = pass.to_ndjson_line();
        assert!(!line.contains("result-secret"));
        assert!(!line.contains(&token));
        let st = state.lock().unwrap();
        assert!(st.submitted.is_some(), "answer 应已调用，case {offset}");
        assert_eq!(
            st.released,
            vec![(run_id.to_string(), token.clone())],
            "case {offset}"
        );
        drop(st);
        assert_cleaned(profile_id, run_id);
    }
}

#[tokio::test]
async fn release_failures_are_bounded_and_never_turn_failure_into_success() {
    let dir = TestDir::new("release-failure");
    let helper = helper_exe(&dir);
    let valid_path = write_dump_source(&dir);
    let set = question_set();

    // 1) 答案状态 failed 且已消费 claim：release 返回 ClaimExpired 仅诊断，结果保持失败。
    {
        let run_id = test_run_id("run-release-consumed");
        let token = "claim-token-release-consumed";
        let profile_id = test_profile(9230);
        let claim = make_claim(run_id, token, &set, 1_000, 1_600);
        let state = make_state(
            pending_with(run_id, &set, true),
            Some(claim),
            empty_manifest(),
        );
        {
            let mut st = state.lock().unwrap();
            let mut status = job_status(run_id);
            status.state = RunState::Failed;
            st.answer_status = Some(status);
            st.release_errors = vec![PortError::new("ClaimExpired", "already consumed")];
        }
        let options = command_options(
            profile_id,
            vec![
                helper.to_string_lossy().to_string(),
                "solve".to_string(),
                "{workspace}".to_string(),
                valid_path.to_string_lossy().to_string(),
            ],
        );
        let pass = run_once(Arc::clone(&state), options)
            .await
            .unwrap()
            .expect("claimed one task");
        assert_eq!(pass.outcome, AgentOutcome::Failed);
        assert_eq!(pass.error_code.as_deref(), Some("AnswerFailed"));
        let st = state.lock().unwrap();
        assert!(st.submitted.is_some());
        assert!(st.released.is_empty());
        let release_calls = st
            .calls
            .iter()
            .filter(|(name, args)| name == "study.claim" && args.get("release").is_some())
            .count();
        assert_eq!(release_calls, 1, "非 transient 失败不重试");
        drop(st);
        assert_cleaned(profile_id, run_id);
    }

    // 2) transient release 连续失败：有界重试后仍保持失败，不误报成功。
    {
        let run_id = test_run_id("run-release-bounded");
        let token = "claim-token-release-bounded";
        let profile_id = test_profile(9231);
        let claim = make_claim(run_id, token, &set, 1_000, 1_600);
        let state = make_state(
            pending_with(run_id, &set, true),
            Some(claim),
            empty_manifest(),
        );
        let invalid_path = write_answers_file(&dir, "invalid-bounded.json", &html_answer_set());
        {
            let mut st = state.lock().unwrap();
            st.release_errors = vec![
                PortError::new("Transport", "temporary").retryable(true),
                PortError::new("Transport", "temporary").retryable(true),
                PortError::new("Transport", "temporary").retryable(true),
            ];
        }
        let options = command_options(
            profile_id,
            vec![
                helper.to_string_lossy().to_string(),
                "solve".to_string(),
                "{workspace}".to_string(),
                invalid_path.to_string_lossy().to_string(),
            ],
        );
        let pass = run_once(Arc::clone(&state), options)
            .await
            .unwrap()
            .expect("claimed one task");
        assert_eq!(pass.outcome, AgentOutcome::Failed);
        assert_eq!(pass.error_code.as_deref(), Some("ValidationFailed"));
        let st = state.lock().unwrap();
        assert!(st.submitted.is_none());
        assert!(st.released.is_empty());
        let release_calls = st
            .calls
            .iter()
            .filter(|(name, args)| name == "study.claim" && args.get("release").is_some())
            .count();
        assert_eq!(release_calls, 3, "初始尝试 + 2 次重试");
        drop(st);
        assert_cleaned(profile_id, run_id);
    }

    // 3) transient release 一次失败后重试成功。
    {
        let run_id = test_run_id("run-release-retry-ok");
        let token = "claim-token-release-retry-ok";
        let profile_id = test_profile(9232);
        let claim = make_claim(run_id, token, &set, 1_000, 1_600);
        let state = make_state(
            pending_with(run_id, &set, true),
            Some(claim),
            empty_manifest(),
        );
        let invalid_path = write_answers_file(&dir, "invalid-retry.json", &html_answer_set());
        state.lock().unwrap().release_errors =
            vec![PortError::new("Transport", "temporary").retryable(true)];
        let options = command_options(
            profile_id,
            vec![
                helper.to_string_lossy().to_string(),
                "solve".to_string(),
                "{workspace}".to_string(),
                invalid_path.to_string_lossy().to_string(),
            ],
        );
        let pass = run_once(Arc::clone(&state), options)
            .await
            .unwrap()
            .expect("claimed one task");
        assert_eq!(pass.outcome, AgentOutcome::Failed);
        let st = state.lock().unwrap();
        assert_eq!(st.released, vec![(run_id.to_string(), token.to_string())]);
        drop(st);
        assert_cleaned(profile_id, run_id);
    }
}

#[tokio::test]
async fn lease_bounds_and_30s_margin_are_enforced() {
    let dir = TestDir::new("lease-bounds");
    let helper = helper_exe(&dir);
    let set = question_set();
    let marker = dir.path().join("unused-marker");
    let cases: Vec<(&str, u32, i64, i64, i64)> = vec![
        ("lease-over-config", 700, 1_000, 1_600, 0),
        ("span-over-config", 600, 1_000, 100_000, 0),
        ("lease-zero", 0, 1_000, 1_600, 0),
        ("until-not-after-server", 600, 1_000, 1_000, 0),
        // 恰好剩 30 s：拒绝；31 s（执行窗口 1 s）进入驱动并很快以 DriverFailed 结束。
        ("exact-30", 30, 1_000, 1_030, 0),
        ("exact-31-accepted", 31, 1_000, 1_031, 1),
    ];
    for (offset, (tag, lease, server_time, lease_until, expected_driver)) in
        cases.into_iter().enumerate()
    {
        let run_id = test_run_id(&format!("run-lease-{tag}"));
        let token = format!("claim-token-lease-{tag}");
        let profile_id = test_profile(9240 + offset as i64);
        let mut claim = make_claim(run_id, &token, &set, server_time, lease_until);
        claim.lease = lease;
        let state = make_state(
            pending_with(run_id, &set, true),
            Some(claim),
            empty_manifest(),
        );
        let options = command_options(
            profile_id,
            vec![
                helper.to_string_lossy().to_string(),
                "nonzero".to_string(),
                "{workspace}".to_string(),
                marker.to_string_lossy().to_string(),
            ],
        );
        let pass = run_once(Arc::clone(&state), options)
            .await
            .unwrap()
            .expect("claimed one task");
        assert_eq!(pass.outcome, AgentOutcome::Failed, "case {tag}");
        if expected_driver == 1 {
            assert_eq!(
                pass.error_code.as_deref(),
                Some("DriverFailed"),
                "case {tag}"
            );
        } else {
            assert_eq!(
                pass.error_code.as_deref(),
                Some("ClaimExpired"),
                "case {tag}"
            );
        }
        let st = state.lock().unwrap();
        assert!(st.submitted.is_none(), "case {tag}");
        assert_eq!(
            st.released,
            vec![(run_id.to_string(), token.clone())],
            "case {tag}"
        );
        let files_calls = st
            .calls
            .iter()
            .filter(|(name, _)| name == "study.files")
            .count();
        if expected_driver == 1 {
            assert_eq!(files_calls, 1, "case {tag}");
        } else {
            assert_eq!(files_calls, 0, "case {tag}");
        }
        drop(st);
        assert_cleaned(profile_id, run_id);
    }
}

#[tokio::test]
async fn cancel_during_pending_stops_without_claiming() {
    let dir = TestDir::new("cancel-pending");
    let helper = helper_exe(&dir);
    let state = make_state(empty_pending(), None, empty_manifest());
    state.lock().unwrap().pending_delay = Duration::from_secs(5);
    let options = command_options(
        9250,
        vec![
            helper.to_string_lossy().to_string(),
            "nonzero".to_string(),
            "{workspace}".to_string(),
        ],
    );
    let port = CommandPortAgent::new(FakePort::new(Arc::clone(&state)));
    let mut runner = AgentRunner::new(options, port);
    let passes = Arc::new(Mutex::new(Vec::new()));
    let sink = Arc::clone(&passes);
    let began = Instant::now();
    tokio::time::timeout(
        Duration::from_secs(3),
        runner.run(
            async {
                tokio::time::sleep(Duration::from_millis(80)).await;
            },
            move |pass| sink.lock().unwrap().push(pass),
        ),
    )
    .await
    .expect("取消应中断 pending 等待")
    .unwrap();
    assert!(began.elapsed() < Duration::from_secs(2));
    assert!(passes.lock().unwrap().is_empty());
    let st = state.lock().unwrap();
    assert_eq!(
        st.calls
            .iter()
            .map(|(name, _)| name.as_str())
            .collect::<Vec<_>>(),
        vec!["study.pending"]
    );
}

#[tokio::test]
async fn cancel_during_answer_releases_claim_and_cleans_workspace() {
    let dir = TestDir::new("cancel-answer");
    let helper = helper_exe(&dir);
    let answers_path = write_dump_source(&dir);
    let set = question_set();
    let run_id = test_run_id("run-cancel-answer");
    let token = "claim-token-cancel-answer";
    let profile_id = test_profile(9260);
    let claim = make_claim(run_id, token, &set, 1_000, 1_600);
    let state = make_state(
        pending_with(run_id, &set, true),
        Some(claim),
        empty_manifest(),
    );
    state.lock().unwrap().answer_delay = Duration::from_secs(5);
    let options = command_options(
        profile_id,
        vec![
            helper.to_string_lossy().to_string(),
            "solve".to_string(),
            "{workspace}".to_string(),
            answers_path.to_string_lossy().to_string(),
        ],
    );
    let port = CommandPortAgent::new(FakePort::new(Arc::clone(&state)));
    let mut runner = AgentRunner::new(options, port);
    let passes = Arc::new(Mutex::new(Vec::new()));
    let sink = Arc::clone(&passes);
    let cancel_state = Arc::clone(&state);
    let cancel = async move {
        for _ in 0..200 {
            if cancel_state
                .lock()
                .unwrap()
                .calls
                .iter()
                .any(|(name, _)| name == "study.answer")
            {
                return;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    };
    let began = Instant::now();
    tokio::time::timeout(
        Duration::from_secs(8),
        runner.run(cancel, move |pass| sink.lock().unwrap().push(pass)),
    )
    .await
    .expect("取消应中断 answer 等待")
    .unwrap();
    assert!(began.elapsed() < Duration::from_secs(4));
    let passes = passes.lock().unwrap();
    assert_eq!(passes.len(), 1);
    assert_eq!(passes[0].outcome, AgentOutcome::Failed);
    assert_eq!(passes[0].error_code.as_deref(), Some("Cancelled"));
    drop(passes);
    let st = state.lock().unwrap();
    assert!(st.submitted.is_none(), "取消后不得记录为已提交");
    assert_eq!(st.released, vec![(run_id.to_string(), token.to_string())]);
    drop(st);
    assert_cleaned(profile_id, run_id);
}

#[tokio::test]
async fn cancel_during_driver_kills_child_releases_claim_and_cleans_workspace() {
    let dir = TestDir::new("cancel-driver");
    let helper = helper_exe(&dir);
    let started_marker = dir.path().join("started.txt");
    let grandchild_marker = dir.path().join("grandchild-alive.txt");
    let set = question_set();
    let run_id = test_run_id("run-cancel-driver");
    let token = "claim-token-cancel-driver";
    let profile_id = test_profile(9270);
    let claim = make_claim(run_id, token, &set, 1_000, 1_600);
    let state = make_state(
        pending_with(run_id, &set, true),
        Some(claim),
        empty_manifest(),
    );
    let options = command_options(
        profile_id,
        vec![
            helper.to_string_lossy().to_string(),
            "timeout".to_string(),
            "{workspace}".to_string(),
            started_marker.to_string_lossy().to_string(),
            grandchild_marker.to_string_lossy().to_string(),
        ],
    );
    let port = CommandPortAgent::new(FakePort::new(Arc::clone(&state)));
    let mut runner = AgentRunner::new(options, port);
    let passes = Arc::new(Mutex::new(Vec::new()));
    let sink = Arc::clone(&passes);
    let marker = started_marker.clone();
    let cancel = async move {
        for _ in 0..250 {
            if marker.exists() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    };
    let began = Instant::now();
    tokio::time::timeout(
        Duration::from_secs(8),
        runner.run(cancel, move |pass| sink.lock().unwrap().push(pass)),
    )
    .await
    .expect("取消应中断驱动")
    .unwrap();
    assert!(began.elapsed() < Duration::from_secs(4));
    assert!(started_marker.exists(), "驱动应已启动");
    let passes = passes.lock().unwrap();
    assert_eq!(passes.len(), 1);
    assert_eq!(passes[0].outcome, AgentOutcome::Failed);
    assert_eq!(passes[0].error_code.as_deref(), Some("Cancelled"));
    drop(passes);
    {
        let st = state.lock().unwrap();
        assert!(st.submitted.is_none());
        assert_eq!(st.released, vec![(run_id.to_string(), token.to_string())]);
    }
    assert_cleaned(profile_id, run_id);
}

#[tokio::test]
#[allow(clippy::await_holding_lock)]
async fn cancel_during_driver_validation_probe_stops_before_claim() {
    let _env_lock = ENV_LOCK.lock().unwrap();
    let dir = TestDir::new("cancel-probe");
    let helper = helper_exe(&dir);
    let marker = dir.path().join("probe-started");
    std::env::set_var("AGENT_TEST_MARKER", &marker);
    struct Cleanup;
    impl Drop for Cleanup {
        fn drop(&mut self) {
            std::env::remove_var("AGENT_TEST_MARKER");
        }
    }
    let _cleanup = Cleanup;

    let mut options = AgentOptions::new(AgentDriver::Pi, "test-cancel-pi", 9280);
    options.driver_path = Some(helper);
    options.pass_env = vec!["AGENT_TEST_MARKER".to_string()];
    options.poll_interval = Duration::from_millis(10);
    let state = make_state(empty_pending(), None, empty_manifest());
    let port = CommandPortAgent::new(FakePort::new(Arc::clone(&state)));
    let mut runner = AgentRunner::new(options, port);
    let marker_clone = marker.clone();
    let cancel = async move {
        for _ in 0..250 {
            if marker_clone.exists() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    };
    let began = Instant::now();
    tokio::time::timeout(Duration::from_secs(8), runner.run(cancel, |_| {}))
        .await
        .expect("取消应中断 driver 探测")
        .unwrap();
    assert!(began.elapsed() < Duration::from_secs(4));
    assert!(marker.exists(), "探测进程应已启动");
    assert!(
        state.lock().unwrap().calls.is_empty(),
        "取消后不得发起 study 调用"
    );
}

#[tokio::test]
async fn command_driver_path_override_uses_absolute_path_without_duplicate_argv0() {
    let dir = TestDir::new("command-path");
    let helper = helper_exe(&dir);
    let answers_path = write_dump_source(&dir);
    let dump_path = dir.path().join("argv-dump.txt");
    let set = question_set();
    let run_id = test_run_id("run-command-path");
    let token = "claim-token-command-path";
    let profile_id = test_profile(9290);
    let claim = make_claim(run_id, token, &set, 1_000, 1_600);
    let state = make_state(
        pending_with(run_id, &set, true),
        Some(claim),
        empty_manifest(),
    );
    let relative = relative_to_current_dir(&helper);
    assert!(
        relative.is_relative(),
        "应构造相对 driver_path：{relative:?}"
    );
    let mut options = command_options(
        profile_id,
        vec![
            helper.to_string_lossy().to_string(),
            "solve".to_string(),
            "{workspace}".to_string(),
            answers_path.to_string_lossy().to_string(),
            dump_path.to_string_lossy().to_string(),
        ],
    );
    options.driver_path = Some(relative);
    let pass = run_once(Arc::clone(&state), options)
        .await
        .unwrap()
        .expect("claimed one task");
    assert_eq!(pass.outcome, AgentOutcome::Submitted, "pass: {pass:?}");
    let dump = fs::read_to_string(&dump_path).unwrap();
    let argv_line = dump
        .lines()
        .find(|line| line.starts_with("ARGV "))
        .expect("helper 应写入 ARGV");
    let argv: Vec<&str> = argv_line.trim_start_matches("ARGV ").split('|').collect();
    assert!(argv.len() >= 5, "argv: {argv:?}");
    assert!(argv[0].to_ascii_lowercase().contains("helper"));
    assert_eq!(argv[1], "solve");
    assert!(
        !argv[1..]
            .iter()
            .any(|arg| arg.to_ascii_lowercase().contains("helper")),
        "driver_path 覆盖时不得把模板 argv[0] 再当作参数：{argv:?}"
    );
    assert!(argv[2].contains(run_id), "workspace 占位符应展开：{argv:?}");
    assert!(!argv.iter().any(|arg| arg.contains("{workspace}")));
    assert_cleaned(profile_id, run_id);
}

async fn serve_http_once(response: Vec<u8>) -> (String, tokio::task::JoinHandle<()>) {
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let handle = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.unwrap();
        let mut buf = [0u8; 1024];
        let mut request = Vec::new();
        loop {
            let n = socket.read(&mut buf).await.unwrap_or(0);
            if n == 0 {
                break;
            }
            request.extend_from_slice(&buf[..n]);
            if request.windows(4).any(|window| window == b"\r\n\r\n") {
                break;
            }
        }
        let _ = socket.write_all(&response).await;
        let _ = socket.shutdown().await;
    });
    (format!("http://{addr}"), handle)
}

fn http_json_response(status: &str, body: &[u8]) -> Vec<u8> {
    let mut response = format!(
        "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    )
    .into_bytes();
    response.extend_from_slice(body);
    response
}

#[tokio::test]
async fn remote_http_port_strips_paths_sanitizes_errors_and_bounds_responses() {
    // 1) study.files 响应中的 path 必须被移除。
    let manifest = manifest_with(test_asset(
        "objectid-remote-http",
        b"REMOTE",
        Some("/etc/passwd".to_string()),
    ));
    let body = serde_json::to_vec(&manifest).unwrap();
    let (url, handle) = serve_http_once(http_json_response("200 OK", &body)).await;
    let mut agent =
        CommandPortAgent::new(RemoteHttpPort::new(url, "api-key-secret", None).unwrap());
    let parsed = AgentPort::files(&mut agent, "run-1".to_string())
        .await
        .unwrap();
    assert!(
        parsed.assets[0].path.is_none(),
        "远程 manifest 的 path 必须剥离"
    );
    handle.await.unwrap();

    // 2) 服务端错误自由文本不得进入 PortError/Display。
    let error_body = serde_json::to_vec(&json!({
        "schema_version": "xxt.error/v1",
        "ok": false,
        "error": {
            "code": "Conflict",
            "message": "objectid=SECRET-OBJ cookie=SESSION-123 https://example.test/quiz?token=SECRET-TOKEN",
            "retryable": true
        }
    }))
    .unwrap();
    let (url, handle) = serve_http_once(http_json_response("409 Conflict", &error_body)).await;
    let mut port = RemoteHttpPort::new(url, "api-key-secret", None).unwrap();
    let debug = format!("{port:?}");
    assert!(!debug.contains("api-key-secret"), "Debug 必须打码 API key");
    let err = CommandPort::invoke(&mut port, "study.pending", json!({}))
        .await
        .unwrap_err();
    assert_eq!(err.code, "Conflict");
    assert!(err.retryable);
    assert!(!err.message.contains("SECRET-OBJ"));
    assert!(!err.message.contains("SESSION-123"));
    assert!(!err.message.contains("SECRET-TOKEN"));
    let wrapped = AgentError::Port {
        command: "study.pending".to_string(),
        error: err,
    };
    let display = wrapped.to_string();
    assert!(!display.contains("SECRET-OBJ"));
    assert!(!display.contains("SESSION-123"));
    assert!(!display.contains("SECRET-TOKEN"));
    handle.await.unwrap();

    // 3) 超大命令响应按 Content-Length 立即拒绝。
    let oversized =
        b"HTTP/1.1 200 OK\r\nContent-Length: 16777217\r\nConnection: close\r\n\r\n".to_vec();
    let (url, handle) = serve_http_once(oversized).await;
    let mut port = RemoteHttpPort::new(url, "api-key-secret", None).unwrap();
    let err = CommandPort::invoke(&mut port, "study.pending", json!({}))
        .await
        .unwrap_err();
    assert_eq!(err.code, "PayloadTooLarge", "err={err:?}");
    handle.await.unwrap();

    // 4) 超大 blob 按 Content-Length 立即拒绝（不把 200 MiB 读进内存）。
    let oversized_blob =
        b"HTTP/1.1 200 OK\r\nContent-Length: 209715201\r\nConnection: close\r\n\r\n".to_vec();
    let (url, handle) = serve_http_once(oversized_blob).await;
    let mut port = RemoteHttpPort::new(url, "api-key-secret", None).unwrap();
    let sha = "0".repeat(64);
    let err = CommandPort::fetch_blob(&mut port, sha).await.unwrap_err();
    assert_eq!(err.code, "BlobTooLarge");
    handle.await.unwrap();
}

fn open_answers_exclusive(path: &Path) -> fs::File {
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt as _;
        fs::OpenOptions::new()
            .read(true)
            .share_mode(0)
            .open(path)
            .unwrap()
    }
    #[cfg(not(windows))]
    {
        fs::File::open(path).unwrap()
    }
}

#[tokio::test]
async fn explicit_cleanup_retries_while_workspace_file_is_held_open() {
    let dir = TestDir::new("cleanup-retry");
    let helper = helper_exe(&dir);
    let answers_path = write_dump_source(&dir);
    let started_marker = dir.path().join("answers-written.txt");
    let release_marker = dir.path().join("release-driver.txt");
    let set = question_set();
    let run_id = test_run_id("run-cleanup-retry");
    let token = "claim-token-cleanup-retry";
    let profile_id = test_profile(9310);
    let claim = make_claim(run_id, token, &set, 1_000, 1_600);
    let state = make_state(
        pending_with(run_id, &set, true),
        Some(claim),
        empty_manifest(),
    );
    let options = command_options(
        profile_id,
        vec![
            helper.to_string_lossy().to_string(),
            "hold".to_string(),
            "{workspace}".to_string(),
            answers_path.to_string_lossy().to_string(),
            started_marker.to_string_lossy().to_string(),
            release_marker.to_string_lossy().to_string(),
        ],
    );
    let task_state = Arc::clone(&state);
    let task = tokio::spawn(async move { run_once(task_state, options).await });

    tokio::time::timeout(Duration::from_secs(5), async {
        while !started_marker.exists() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("helper 应写出 answers.json 并发出信号");

    let run_dir = workspace_run_dir(profile_id, run_id);
    let attempt_dir = fs::read_dir(&run_dir)
        .unwrap()
        .filter_map(|entry| entry.ok().map(|entry| entry.path()))
        .find(|path| path.is_dir())
        .expect("应存在 attempt 工作区");
    let answers_file = attempt_dir.join("out").join("answers.json");
    let held = open_answers_exclusive(&answers_file);

    // 让驱动正常退出，runner 进入显式清理；此时测试仍占用 answers.json 触发 Windows 共享冲突。
    fs::write(&release_marker, b"release").unwrap();
    std::thread::sleep(Duration::from_millis(180));
    drop(held);

    let pass = tokio::time::timeout(Duration::from_secs(6), task)
        .await
        .expect("清理重试应在预算内完成")
        .unwrap()
        .unwrap()
        .expect("claimed one task");
    assert_eq!(pass.outcome, AgentOutcome::Submitted, "pass: {pass:?}");
    assert_cleaned(profile_id, run_id);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn repeated_concurrent_runs_leave_no_workspace_behind() {
    let dir = Arc::new(TestDir::new("stress"));
    let helper = helper_exe(&dir);
    let valid_path = write_answers_file(&dir, "valid.json", &valid_answer_set());
    let invalid_path = write_answers_file(&dir, "invalid.json", &html_answer_set());
    let set = question_set();

    for round in 0..2u32 {
        let mut tasks = Vec::new();
        for index in 0..8u32 {
            let profile_id = test_profile(9400 + i64::from(round) * 20 + i64::from(index));
            let run_id = test_run_id(&format!("run-stress-{round}-{index}"));
            let token = format!("claim-token-stress-{round}-{index}");
            let mode = index % 4;
            let claim_server = 1_000i64;
            let lease_until = if mode == 3 { 1_032 } else { 1_600 };
            let claim = make_claim(run_id, &token, &set, claim_server, lease_until);
            let state = make_state(
                pending_with(run_id, &set, true),
                Some(claim),
                empty_manifest(),
            );
            if mode == 2 {
                let mut status = job_status(run_id);
                status.state = RunState::Failed;
                state.lock().unwrap().answer_status = Some(status);
            }
            let marker_started = dir.path().join(format!("started-{round}-{index}"));
            let marker_grand = dir.path().join(format!("grand-{round}-{index}"));
            let options = command_options(
                profile_id,
                match mode {
                    0 => vec![
                        helper.to_string_lossy().to_string(),
                        "solve".to_string(),
                        "{workspace}".to_string(),
                        valid_path.to_string_lossy().to_string(),
                    ],
                    1 => vec![
                        helper.to_string_lossy().to_string(),
                        "solve".to_string(),
                        "{workspace}".to_string(),
                        invalid_path.to_string_lossy().to_string(),
                    ],
                    2 => vec![
                        helper.to_string_lossy().to_string(),
                        "solve".to_string(),
                        "{workspace}".to_string(),
                        valid_path.to_string_lossy().to_string(),
                    ],
                    _ => vec![
                        helper.to_string_lossy().to_string(),
                        "timeout".to_string(),
                        "{workspace}".to_string(),
                        marker_started.to_string_lossy().to_string(),
                        marker_grand.to_string_lossy().to_string(),
                    ],
                },
            );
            tasks.push(tokio::spawn(async move {
                let result = run_once(state, options).await;
                (profile_id, run_id, mode, result)
            }));
        }
        for task in tasks {
            let (profile_id, run_id, mode, result) = task.await.expect("task join");
            let pass = tokio::time::timeout(Duration::from_secs(10), async { result })
                .await
                .expect("run_once 应返回")
                .unwrap()
                .expect("claimed one task");
            expected_stress_outcome(mode, &pass);
            assert!(
                !workspace_run_dir(profile_id, run_id).exists(),
                "run_once 返回后工作区必须立即消失：mode {mode} run {run_id}"
            );
        }
    }
}

fn expected_stress_outcome(mode: u32, pass: &AgentPass) {
    match mode {
        0 => {
            assert_eq!(pass.outcome, AgentOutcome::Submitted, "pass: {pass:?}");
            assert_eq!(pass.error_code, None);
        }
        1 => {
            assert_eq!(pass.outcome, AgentOutcome::Failed);
            assert_eq!(pass.error_code.as_deref(), Some("ValidationFailed"));
        }
        2 => {
            assert_eq!(pass.outcome, AgentOutcome::Failed);
            assert_eq!(pass.error_code.as_deref(), Some("AnswerFailed"));
        }
        _ => {
            assert_eq!(pass.outcome, AgentOutcome::Failed);
            assert_eq!(pass.error_code.as_deref(), Some("Timeout"));
        }
    }
}

#[tokio::test]
#[allow(clippy::await_holding_lock)]
async fn env_whitelist_repeated_runs_clean_workspace_immediately() {
    let _env_lock = ENV_LOCK.lock().unwrap();
    let dir = TestDir::new("env-stress");
    let helper = helper_exe(&dir);
    let answers_path = write_dump_source(&dir);
    let set = question_set();
    std::env::set_var("AGENT_TEST_REPEAT", "repeat-value");
    struct Cleanup;
    impl Drop for Cleanup {
        fn drop(&mut self) {
            std::env::remove_var("AGENT_TEST_REPEAT");
        }
    }
    let _cleanup = Cleanup;
    for index in 0..6u32 {
        let profile_id = test_profile(9500 + i64::from(index));
        let run_id = test_run_id(&format!("run-env-repeat-{index}"));
        let token = format!("claim-token-env-repeat-{index}");
        let claim = make_claim(run_id, &token, &set, 1_000, 1_600);
        let state = make_state(
            pending_with(run_id, &set, true),
            Some(claim),
            empty_manifest(),
        );
        let dump_path = dir.path().join(format!("env-repeat-{index}.txt"));
        let mut options = command_options(
            profile_id,
            vec![
                helper.to_string_lossy().to_string(),
                "solve".to_string(),
                "{workspace}".to_string(),
                answers_path.to_string_lossy().to_string(),
                dump_path.to_string_lossy().to_string(),
            ],
        );
        options.pass_env = vec!["AGENT_TEST_REPEAT".to_string()];
        let pass = run_once(Arc::clone(&state), options)
            .await
            .unwrap()
            .expect("claimed one task");
        assert_eq!(pass.outcome, AgentOutcome::Submitted, "pass: {pass:?}");
        assert!(
            !workspace_run_dir(profile_id, run_id).exists(),
            "env run_once 返回后工作区必须立即消失：{run_id}"
        );
        let dump = fs::read_to_string(&dump_path).unwrap();
        assert!(dump.contains("ENV AGENT_TEST_REPEAT=repeat-value"));
        assert!(!dump.contains(&token));
    }
}

fn audio_question_set() -> QuestionSet {
    let mut set = question_set();
    set.questions[0].assets = vec![QuestionAsset {
        id: "a1".to_string(),
        role: AssetRole::Audio,
        qid: "q-choice".to_string(),
        child_id: None,
        option_key: None,
    }];
    set
}

fn audio_asset(
    id: &str,
    qid: Option<&str>,
    bytes: &[u8],
    mime: &str,
    filename: &str,
    path: Option<String>,
) -> ManifestAsset {
    ManifestAsset {
        id: id.to_string(),
        qid: qid.map(str::to_string),
        child_id: None,
        material_id: None,
        role: AssetRole::Audio,
        option_key: None,
        source: ManifestSource::DirectUrl,
        status: AssetStatus::Materialized,
        filename: Some(filename.to_string()),
        mime: Some(mime.to_string()),
        bytes: Some(bytes.len() as u64),
        sha256: Some(sha256_hex(bytes)),
        path,
        error: None,
    }
}

fn manifest_of(assets: Vec<ManifestAsset>) -> AssetManifest {
    let bytes = assets.iter().filter_map(|asset| asset.bytes).sum();
    AssetManifest {
        schema_version: AssetManifestVersion,
        stats: AssetStats {
            requested: assets.len() as u32,
            materialized: assets.len() as u32,
            failed: 0,
            bytes,
        },
        assets,
    }
}

/// 在 TempRoot/assets/<profile> 写一份本机资产文件，绕开单 blob 的假端口限制。
fn local_audio_asset(
    profile_id: i64,
    id: &str,
    qid: Option<&str>,
    bytes: &[u8],
    filename: &str,
) -> ManifestAsset {
    let sha = sha256_hex(bytes);
    let path = TempRoot::new()
        .asset_path(Some(profile_id), &sha, "mp3")
        .unwrap();
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(&path, bytes).unwrap();
    audio_asset(
        id,
        qid,
        bytes,
        "audio/mpeg",
        filename,
        Some(path.to_string_lossy().to_string()),
    )
}

fn command_transcribe_config(helper: &Path, dump: &Path) -> TranscribeConfig {
    TranscribeConfig {
        provider: TranscribeProvider::Command,
        url: String::new(),
        model: String::new(),
        language: None,
        timeout_ms: 5_000,
        max_output_bytes: 1024,
        api_key_env: None,
        api_key_file: None,
        argv: vec![
            helper.to_string_lossy().to_string(),
            "transcribe".to_string(),
            "{audio}".to_string(),
            dump.to_string_lossy().to_string(),
            "{workspace}".to_string(),
        ],
    }
}

fn http_transcribe_config(
    url: &str,
    key_file: Option<&Path>,
    timeout_ms: u64,
    max_output_bytes: u64,
) -> TranscribeConfig {
    TranscribeConfig {
        provider: TranscribeProvider::Http,
        url: url.to_string(),
        model: "whisper-test".to_string(),
        language: Some("zh".to_string()),
        timeout_ms,
        max_output_bytes,
        api_key_env: None,
        api_key_file: key_file.map(Path::to_path_buf),
        argv: vec![],
    }
}

fn solve_driver_argv(
    helper: &Path,
    answers_path: &Path,
    dump_path: &Path,
    prompt_copy: Option<&Path>,
) -> Vec<String> {
    let mut argv = vec![
        helper.to_string_lossy().to_string(),
        "solve".to_string(),
        "{workspace}".to_string(),
        answers_path.to_string_lossy().to_string(),
        dump_path.to_string_lossy().to_string(),
    ];
    if let Some(path) = prompt_copy {
        argv.push(path.to_string_lossy().to_string());
    }
    argv
}

fn find_bytes(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack
        .windows(needle.len())
        .position(|window| window == needle)
}

fn http_text_response(status: &str, body: &[u8]) -> Vec<u8> {
    let mut response = format!(
        "HTTP/1.1 {status}\r\nContent-Type: text/plain; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    )
    .into_bytes();
    response.extend_from_slice(body);
    response
}

/// 接受一个 HTTP 请求并完整读出头与 Content-Length 指定的 body，再写回响应。
async fn serve_http_capture(response: Vec<u8>) -> (String, tokio::task::JoinHandle<Vec<u8>>) {
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let handle = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.unwrap();
        let mut request = Vec::new();
        let mut header_end: Option<usize> = None;
        let mut content_length = 0usize;
        let mut buf = [0u8; 4096];
        loop {
            let n = socket.read(&mut buf).await.unwrap_or(0);
            if n == 0 {
                break;
            }
            request.extend_from_slice(&buf[..n]);
            if header_end.is_none() {
                if let Some(pos) = find_bytes(&request, b"\r\n\r\n") {
                    header_end = Some(pos + 4);
                    let head = String::from_utf8_lossy(&request[..pos]).to_ascii_lowercase();
                    for line in head.lines() {
                        if let Some(rest) = line.strip_prefix("content-length:") {
                            content_length = rest.trim().parse().unwrap_or(0);
                        }
                    }
                }
            }
            if let Some(start) = header_end {
                if request.len() >= start + content_length {
                    break;
                }
            }
            if request.len() > 4 * 1024 * 1024 {
                break;
            }
        }
        let _ = socket.write_all(&response).await;
        let _ = socket.shutdown().await;
        request
    });
    (format!("http://{addr}/v1/audio/transcriptions"), handle)
}

async fn serve_http_delayed(
    delay: Duration,
    response: Vec<u8>,
) -> (String, tokio::task::JoinHandle<()>) {
    use tokio::io::AsyncWriteExt as _;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let handle = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.unwrap();
        tokio::time::sleep(delay).await;
        let _ = socket.write_all(&response).await;
        let _ = socket.shutdown().await;
    });
    (format!("http://{addr}/v1/audio/transcriptions"), handle)
}

#[tokio::test]
async fn audio_provider_none_fails_closed_before_driver_and_releases_claim() {
    let dir = TestDir::new("audio-none");
    let helper = helper_exe(&dir);
    let run_id = test_run_id("run-audio-none");
    let token = "claim-token-audio-none";
    let profile_id = test_profile(9500);
    let answers_path = write_dump_source(&dir);
    let dump_path = dir.path().join("driver-dump.txt");
    let audio_bytes = b"ID3-NONE-AUDIO";
    let set = audio_question_set();
    let claim = make_claim(run_id, token, &set, 1_000, 1_600);
    let manifest = manifest_of(vec![local_audio_asset(
        profile_id,
        "a1",
        Some("q-choice"),
        audio_bytes,
        "secret-original-name.mp3",
    )]);
    let state = make_state(pending_with(run_id, &set, true), Some(claim), manifest);
    let options = command_options(
        profile_id,
        solve_driver_argv(&helper, &answers_path, &dump_path, None),
    );

    let pass = run_once(Arc::clone(&state), options)
        .await
        .unwrap()
        .expect("claimed one task");
    assert_eq!(pass.outcome, AgentOutcome::Failed);
    assert_eq!(pass.error_code.as_deref(), Some("TranscriptionUnavailable"));
    assert!(
        !dump_path.exists(),
        "provider = none 时音频题不得调用 driver"
    );
    let st = state.lock().unwrap();
    assert!(st.submitted.is_none(), "未转写不得提交答案");
    assert_eq!(st.released, vec![(run_id.to_string(), token.to_string())]);
    let names: Vec<&str> = st.calls.iter().map(|(name, _)| name.as_str()).collect();
    assert_eq!(
        names,
        vec!["study.pending", "study.claim", "study.files", "study.claim"]
    );
    drop(st);
    assert_cleaned(profile_id, run_id);
}

#[tokio::test]
async fn audio_selection_skips_unrelated_audio_and_normalizes_flow_without_audio() {
    let dir = TestDir::new("audio-filter");
    let helper = helper_exe(&dir);
    let answers_path = write_dump_source(&dir);
    let set = question_set();

    // 1) 题集没有任何音频引用：清单里的无关音频不触发转写，行为与无音频完全一致。
    let run_id = test_run_id("run-audio-unrelated");
    let token = "claim-token-audio-unrelated";
    let profile_id = test_profile(9510);
    let dump_path = dir.path().join("unrelated-dump.txt");
    let prompt_copy = dir.path().join("unrelated-prompt.md");
    let claim = make_claim(run_id, token, &set, 1_000, 1_600);
    let manifest = manifest_of(vec![local_audio_asset(
        profile_id,
        "other-audio",
        Some("other-qid"),
        b"OTHER-AUDIO",
        "other.mp3",
    )]);
    let state = make_state(pending_with(run_id, &set, true), Some(claim), manifest);
    let options = command_options(
        profile_id,
        solve_driver_argv(&helper, &answers_path, &dump_path, Some(&prompt_copy)),
    );
    let pass = run_once(Arc::clone(&state), options)
        .await
        .unwrap()
        .expect("claimed one task");
    assert_eq!(pass.outcome, AgentOutcome::Submitted, "pass: {pass:?}");
    let dump = fs::read_to_string(&dump_path).unwrap();
    assert!(!dump.contains("transcripts/"), "无关音频不得产生转写");
    assert!(dump.contains("FILE prompt.md"));
    assert!(!dump.contains("\"transcript\""));
    assert_cleaned(profile_id, run_id);

    // 2) 当前题含音频：只转写关联项（qid 命中或 id 命中题集资产引用）。
    let run_id = test_run_id("run-audio-selected");
    let token = "claim-token-audio-selected";
    let profile_id = test_profile(9511);
    let dump_path = dir.path().join("selected-dump.txt");
    let prompt_copy = dir.path().join("selected-prompt.md");
    let transcribe_dump = dir.path().join("transcribe-selected-dump.txt");
    let audio_bytes = b"ID3-RELEVANT-AUDIO";
    let relevant = audio_asset(
        "a1",
        None,
        audio_bytes,
        "audio/mpeg",
        "relevant.mp3",
        Some(
            local_audio_asset(profile_id, "unused", None, audio_bytes, "relevant.mp3")
                .path
                .unwrap(),
        ),
    );
    let unrelated = local_audio_asset(
        profile_id,
        "other-audio",
        Some("other-qid"),
        b"ID3-UNRELATED-AUDIO",
        "unrelated.mp3",
    );
    let set = audio_question_set();
    let claim = make_claim(run_id, token, &set, 1_000, 1_600);
    let state = make_state(
        pending_with(run_id, &set, true),
        Some(claim),
        manifest_of(vec![unrelated, relevant]),
    );
    let mut options = command_options(
        profile_id,
        solve_driver_argv(&helper, &answers_path, &dump_path, Some(&prompt_copy)),
    );
    options.transcribe = command_transcribe_config(&helper, &transcribe_dump);
    let pass = run_once(Arc::clone(&state), options)
        .await
        .unwrap()
        .expect("claimed one task");
    assert_eq!(pass.outcome, AgentOutcome::Submitted, "pass: {pass:?}");
    let captured = fs::read_to_string(&transcribe_dump).unwrap();
    let audio_lines: Vec<&str> = captured
        .lines()
        .filter(|line| line.starts_with("AUDIO "))
        .collect();
    assert_eq!(
        audio_lines.len(),
        1,
        "只应转写当前题相关的一条音频：{captured}"
    );
    assert!(
        audio_lines[0].contains(&sha256_hex(audio_bytes)),
        "应转写关联资产：{captured}"
    );
    assert!(!captured.contains(&sha256_hex(b"ID3-UNRELATED-AUDIO")));
    assert_cleaned(profile_id, run_id);
}

#[tokio::test]
async fn command_transcription_writes_private_transcript_updates_task_and_prompt() {
    let dir = TestDir::new("audio-command-ok");
    let helper = helper_exe(&dir);
    let run_id = test_run_id("run-audio-command-ok");
    let token = "claim-token-audio-command-ok";
    let profile_id = test_profile(9520);
    let answers_path = write_dump_source(&dir);
    let dump_path = dir.path().join("driver-dump.txt");
    let prompt_copy = dir.path().join("prompt-copy.md");
    let transcribe_dump = dir.path().join("transcribe-dump.txt");
    let audio_bytes = b"ID3-COMMAND-AUDIO-TEXT";
    let sha = sha256_hex(audio_bytes);
    let set = audio_question_set();
    let claim = make_claim(run_id, token, &set, 1_000, 1_600);
    let manifest = manifest_of(vec![local_audio_asset(
        profile_id,
        "a1",
        Some("q-choice"),
        audio_bytes,
        "secret-original-name.mp3",
    )]);
    let state = make_state(pending_with(run_id, &set, true), Some(claim), manifest);
    let mut options = command_options(
        profile_id,
        solve_driver_argv(&helper, &answers_path, &dump_path, Some(&prompt_copy)),
    );
    options.transcribe = command_transcribe_config(&helper, &transcribe_dump);

    let pass = run_once(Arc::clone(&state), options)
        .await
        .unwrap()
        .expect("claimed one task");
    assert_eq!(pass.outcome, AgentOutcome::Submitted, "pass: {pass:?}");

    let dump = fs::read_to_string(&dump_path).unwrap();
    let relative = format!("transcripts/{sha}.txt");
    assert!(dump.contains("FILE task.json"));
    assert!(dump.contains(&format!("\"transcript\": \"{relative}\"")));
    assert!(
        dump.contains(&format!("FILE {relative}\nID3-COMMAND-AUDIO-TEXT\n")),
        "转写文本应只写入工作区 transcripts/<sha>.txt：{dump}"
    );
    #[cfg(unix)]
    assert!(
        dump.contains(&format!("MODE 600 {relative}\n")),
        "转写文件权限应为 0600：{dump}"
    );
    assert!(!dump.contains("secret-original-name.mp3"));
    assert!(!dump.contains("claim-token-audio-command-ok"));

    let prompt = fs::read_to_string(&prompt_copy).unwrap();
    assert!(prompt.contains("## 听力音频"), "prompt 应说明转写文本");
    assert!(prompt.contains(&relative));
    assert!(prompt.contains("asset-1"));
    assert!(
        !prompt.contains(&TempRoot::new().root().to_string_lossy().to_string()),
        "prompt 不得含工作区绝对路径：{prompt}"
    );

    let captured = fs::read_to_string(&transcribe_dump).unwrap();
    assert!(!captured.contains("{audio}"));
    assert!(!captured.contains("{workspace}"));
    let workspace_line = captured
        .lines()
        .find_map(|line| line.strip_prefix("CWD "))
        .expect("转写命令 dump 应包含 CWD");
    assert!(
        captured.contains(&format!("|{workspace_line}")),
        "{{workspace}} 应展开为工作区路径：{captured}"
    );
    let audio_line = captured
        .lines()
        .find_map(|line| line.strip_prefix("AUDIO "))
        .expect("转写命令 dump 应包含 AUDIO");
    assert!(
        audio_line.starts_with(workspace_line),
        "{{audio}} 应指向工作区内资产：{captured}"
    );
    assert!(
        audio_line
            .replace('\\', "/")
            .ends_with(&format!("/assets/{sha}.mp3")),
        "{{audio}} 应指向转写目标资产：{captured}"
    );

    let st = state.lock().unwrap();
    assert!(st.submitted.is_some());
    let names: Vec<&str> = st.calls.iter().map(|(name, _)| name.as_str()).collect();
    assert_eq!(
        names,
        vec![
            "study.pending",
            "study.claim",
            "study.files",
            "study.answer"
        ]
    );
    assert!(st.released.is_empty());
    drop(st);
    assert_cleaned(profile_id, run_id);
}

#[tokio::test]
async fn command_transcription_trims_output_and_rejects_empty_nonzero_oversize() {
    let dir = TestDir::new("audio-command-errors");
    let helper = helper_exe(&dir);
    let answers_path = write_dump_source(&dir);
    let audio_bytes = b"ID3-ERR-AUDIO";
    let sha = sha256_hex(audio_bytes);

    // 1) 成功路径裁剪首尾空白。
    {
        let run_id = test_run_id("run-audio-trim");
        let token = "claim-token-audio-trim";
        let profile_id = test_profile(9530);
        let dump_path = dir.path().join("trim-driver-dump.txt");
        let set = audio_question_set();
        let claim = make_claim(run_id, token, &set, 1_000, 1_600);
        let manifest = manifest_of(vec![local_audio_asset(
            profile_id,
            "a1",
            Some("q-choice"),
            audio_bytes,
            "sample.mp3",
        )]);
        let state = make_state(pending_with(run_id, &set, true), Some(claim), manifest);
        let mut options = command_options(
            profile_id,
            solve_driver_argv(&helper, &answers_path, &dump_path, None),
        );
        options.transcribe.provider = TranscribeProvider::Command;
        options.transcribe.argv = vec![
            helper.to_string_lossy().to_string(),
            "transcribe-trim".to_string(),
            "{audio}".to_string(),
        ];
        let pass = run_once(Arc::clone(&state), options)
            .await
            .unwrap()
            .expect("claimed one task");
        assert_eq!(pass.outcome, AgentOutcome::Submitted, "pass: {pass:?}");
        let dump = fs::read_to_string(&dump_path).unwrap();
        assert!(
            dump.contains(&format!("FILE transcripts/{sha}.txt\ntrimmed transcript\n")),
            "转写输出应裁剪首尾空白：{dump}"
        );
        assert_cleaned(profile_id, run_id);
    }

    // 2) 空输出 / 非零退出 / 超限：调用 driver 前失败、释放 claim、清理工作区。
    let cases: Vec<(&str, &str, u64)> = vec![
        ("empty", "transcribe-empty", 1024),
        ("nonzero", "transcribe-fail", 1024),
        ("oversize", "transcribe-oversize", 64),
    ];
    for (offset, (tag, mode, max_output_bytes)) in cases.into_iter().enumerate() {
        let run_id = test_run_id(&format!("run-audio-cmd-{tag}"));
        let token = format!("claim-token-audio-cmd-{tag}");
        let profile_id = test_profile(9531 + offset as i64);
        let dump_path = dir.path().join(format!("{tag}-driver-dump.txt"));
        let set = audio_question_set();
        let claim = make_claim(run_id, &token, &set, 1_000, 1_600);
        let manifest = manifest_of(vec![local_audio_asset(
            profile_id,
            "a1",
            Some("q-choice"),
            audio_bytes,
            "sample.mp3",
        )]);
        let state = make_state(pending_with(run_id, &set, true), Some(claim), manifest);
        let mut options = command_options(
            profile_id,
            solve_driver_argv(&helper, &answers_path, &dump_path, None),
        );
        options.transcribe.provider = TranscribeProvider::Command;
        options.transcribe.max_output_bytes = max_output_bytes;
        options.transcribe.timeout_ms = 10_000;
        options.transcribe.argv = vec![
            helper.to_string_lossy().to_string(),
            mode.to_string(),
            "{audio}".to_string(),
        ];
        let pass = run_once(Arc::clone(&state), options)
            .await
            .unwrap()
            .expect("claimed one task");
        assert_eq!(pass.outcome, AgentOutcome::Failed, "case {tag}");
        assert_eq!(
            pass.error_code.as_deref(),
            Some("TranscriptionFailed"),
            "case {tag}"
        );
        assert!(!dump_path.exists(), "case {tag}: driver 不得被调用");
        let st = state.lock().unwrap();
        assert!(st.submitted.is_none(), "case {tag}");
        assert_eq!(
            st.released,
            vec![(run_id.to_string(), token.clone())],
            "case {tag}"
        );
        assert!(
            !st.calls.iter().any(|(name, _)| name == "study.answer"),
            "case {tag}"
        );
        drop(st);
        assert_cleaned(profile_id, run_id);
    }
}

#[tokio::test]
async fn transcription_timeout_is_killed_and_truncated_by_claim_deadline() {
    let dir = TestDir::new("audio-command-timeout");
    let helper = helper_exe(&dir);
    let answers_path = write_dump_source(&dir);
    let audio_bytes = b"ID3-TIMEOUT-AUDIO";
    let cases: Vec<(&str, u32, i64, i64, u64)> = vec![
        // 配置的 timeout_ms 生效（5 分钟租约，100 ms 超时）。
        ("configured", 600, 1_000, 1_600, 100),
        // 配置 60 s 超时，但 31 s 租约只剩 1 s 执行窗口：必须被 deadline 截断。
        ("deadline", 31, 1_000, 1_031, 60_000),
    ];
    for (offset, (tag, lease, server_time, lease_until, timeout_ms)) in
        cases.into_iter().enumerate()
    {
        let run_id = test_run_id(&format!("run-audio-timeout-{tag}"));
        let token = format!("claim-token-audio-timeout-{tag}");
        let profile_id = test_profile(9540 + offset as i64);
        let dump_path = dir.path().join(format!("{tag}-driver-dump.txt"));
        let set = audio_question_set();
        let mut claim = make_claim(run_id, &token, &set, server_time, lease_until);
        claim.lease = lease;
        let manifest = manifest_of(vec![local_audio_asset(
            profile_id,
            "a1",
            Some("q-choice"),
            audio_bytes,
            "sample.mp3",
        )]);
        let state = make_state(pending_with(run_id, &set, true), Some(claim), manifest);
        let mut options = command_options(
            profile_id,
            solve_driver_argv(&helper, &answers_path, &dump_path, None),
        );
        options.transcribe.provider = TranscribeProvider::Command;
        options.transcribe.timeout_ms = timeout_ms;
        options.transcribe.argv = vec![
            helper.to_string_lossy().to_string(),
            "transcribe-sleep".to_string(),
            "{audio}".to_string(),
        ];
        let started = Instant::now();
        let pass = run_once(Arc::clone(&state), options)
            .await
            .unwrap()
            .expect("claimed one task");
        let elapsed = started.elapsed();
        assert_eq!(pass.outcome, AgentOutcome::Failed, "case {tag}");
        assert_eq!(
            pass.error_code.as_deref(),
            Some("TranscriptionFailed"),
            "case {tag}"
        );
        assert!(
            elapsed < Duration::from_secs(5),
            "case {tag}: 转写超时应迅速失败，实际 {elapsed:?}"
        );
        if tag == "deadline" {
            assert!(
                elapsed >= Duration::from_millis(500),
                "case {tag}: 应等待到接近 1 s 的租约窗口，实际 {elapsed:?}"
            );
        }
        assert!(!dump_path.exists(), "case {tag}: driver 不得被调用");
        let st = state.lock().unwrap();
        assert!(st.submitted.is_none(), "case {tag}");
        assert_eq!(
            st.released,
            vec![(run_id.to_string(), token.clone())],
            "case {tag}"
        );
        drop(st);
        assert_cleaned(profile_id, run_id);
    }
}

#[tokio::test]
async fn http_transcription_sends_multipart_auth_and_writes_transcript() {
    let dir = TestDir::new("audio-http-ok");
    let helper = helper_exe(&dir);
    let run_id = test_run_id("run-audio-http-ok");
    let token = "claim-token-audio-http-ok";
    let profile_id = test_profile(9550);
    let answers_path = write_dump_source(&dir);
    let dump_path = dir.path().join("driver-dump.txt");
    let prompt_copy = dir.path().join("prompt-copy.md");
    let key_file = dir.path().join("asr.key");
    let secret = "asr-secret-value-42";
    fs::write(&key_file, format!("{secret}\n")).unwrap();
    let audio_bytes = b"ID3-HTTP-AUDIO-BYTES";
    let sha = sha256_hex(audio_bytes);
    let (url, handle) =
        serve_http_capture(http_text_response("200 OK", b"  HTTP-TRANSCRIPT-TEXT  \n")).await;
    let set = audio_question_set();
    let claim = make_claim(run_id, token, &set, 1_000, 1_600);
    let manifest = manifest_of(vec![local_audio_asset(
        profile_id,
        "a1",
        Some("q-choice"),
        audio_bytes,
        "secret-original-name.mp3",
    )]);
    let state = make_state(pending_with(run_id, &set, true), Some(claim), manifest);
    let mut options = command_options(
        profile_id,
        solve_driver_argv(&helper, &answers_path, &dump_path, Some(&prompt_copy)),
    );
    options.transcribe = http_transcribe_config(&url, Some(&key_file), 5_000, 1024);

    let pass = run_once(Arc::clone(&state), options)
        .await
        .unwrap()
        .expect("claimed one task");
    assert_eq!(pass.outcome, AgentOutcome::Submitted, "pass: {pass:?}");
    let captured = handle.await.unwrap();
    let raw = String::from_utf8_lossy(&captured).to_string();
    let lower = raw.to_ascii_lowercase();
    assert!(
        lower.contains(&format!("authorization: bearer {secret}")),
        "应发送 Authorization Bearer：{raw}"
    );
    assert!(
        lower.contains("content-type: multipart/form-data; boundary="),
        "应为 multipart/form-data：{raw}"
    );
    assert!(raw.contains("name=\"model\""), "{raw}");
    assert!(raw.contains("whisper-test"), "{raw}");
    assert!(raw.contains("name=\"response_format\""), "{raw}");
    assert!(
        raw.contains("\r\n\r\ntext\r\n"),
        "response_format 应为 text：{raw}"
    );
    assert!(raw.contains("name=\"language\""), "{raw}");
    assert!(raw.contains("\r\n\r\nzh\r\n"), "应透传 language：{raw}");
    assert!(
        raw.contains("name=\"file\"; filename=\"audio.mp3\""),
        "上传安全文件名：{raw}"
    );
    assert!(raw.contains("Content-Type: audio/mpeg"), "{raw}");
    assert!(raw.contains("ID3-HTTP-AUDIO-BYTES"), "{raw}");
    assert!(!raw.contains("secret-original-name.mp3"));

    let dump = fs::read_to_string(&dump_path).unwrap();
    let relative = format!("transcripts/{sha}.txt");
    assert!(
        dump.contains(&format!("FILE {relative}\nHTTP-TRANSCRIPT-TEXT\n")),
        "响应文本应裁剪后写入转写文件：{dump}"
    );
    assert!(!dump.contains(secret));
    assert!(!dump.contains("secret-original-name.mp3"));
    let prompt = fs::read_to_string(&prompt_copy).unwrap();
    assert!(prompt.contains(&relative));
    assert!(!prompt.contains(secret));
    assert_cleaned(profile_id, run_id);
}

#[tokio::test]
async fn http_transcription_failures_release_claim_and_do_not_call_driver() {
    let dir = TestDir::new("audio-http-errors");
    let helper = helper_exe(&dir);
    let answers_path = write_dump_source(&dir);
    let audio_bytes = b"ID3-HTTP-ERR-AUDIO";
    type Case = (&'static str, Vec<u8>, Duration, u64, Option<&'static str>);
    let cases: Vec<Case> = vec![
        (
            "non-2xx",
            http_text_response("500 Internal Server Error", b"SECRET-BODY-LEAK"),
            Duration::ZERO,
            1024,
            None,
        ),
        (
            "empty",
            http_text_response("200 OK", b"  \n"),
            Duration::ZERO,
            1024,
            None,
        ),
        (
            "oversize",
            http_text_response("200 OK", &[b'B'; 128]),
            Duration::ZERO,
            32,
            None,
        ),
        (
            "timeout",
            http_text_response("200 OK", b"late"),
            Duration::from_secs(2),
            1024,
            None,
        ),
        (
            "missing-key",
            http_text_response("200 OK", b"unused"),
            Duration::ZERO,
            1024,
            Some("missing-key"),
        ),
    ];
    for (offset, (tag, response, delay, max_output_bytes, missing_key)) in
        cases.into_iter().enumerate()
    {
        let run_id = test_run_id(&format!("run-audio-http-{tag}"));
        let token = format!("claim-token-audio-http-{tag}");
        let profile_id = test_profile(9560 + offset as i64);
        let dump_path = dir.path().join(format!("{tag}-driver-dump.txt"));
        let key_file = if missing_key.is_some() {
            dir.path().join("does-not-exist-asr.key")
        } else {
            let path = dir.path().join(format!("{tag}.key"));
            fs::write(&path, "http-error-secret\n").unwrap();
            path
        };
        let (url, handle): (String, Option<tokio::task::JoinHandle<()>>) = if missing_key.is_some()
        {
            // 缺少密钥时在发请求前失败，不需要启动 mock 服务。
            (
                "http://127.0.0.1:1/v1/audio/transcriptions".to_string(),
                None,
            )
        } else if delay.is_zero() {
            // 非延迟场景使用 capture 服务以完整消费请求体，随后丢弃捕获结果。
            let (url, capture) = serve_http_capture(response).await;
            let handle = tokio::spawn(async move {
                let _ = capture.await;
            });
            (url, Some(handle))
        } else {
            let (url, handle) = serve_http_delayed(delay, response).await;
            (url, Some(handle))
        };
        let set = audio_question_set();
        let claim = make_claim(run_id, &token, &set, 1_000, 1_600);
        let manifest = manifest_of(vec![local_audio_asset(
            profile_id,
            "a1",
            Some("q-choice"),
            audio_bytes,
            "sample.mp3",
        )]);
        let state = make_state(pending_with(run_id, &set, true), Some(claim), manifest);
        let mut options = command_options(
            profile_id,
            solve_driver_argv(&helper, &answers_path, &dump_path, None),
        );
        options.transcribe = http_transcribe_config(
            &url,
            Some(&key_file),
            if tag == "timeout" { 100 } else { 5_000 },
            max_output_bytes,
        );
        let pass = run_once(Arc::clone(&state), options)
            .await
            .unwrap()
            .expect("claimed one task");
        assert_eq!(pass.outcome, AgentOutcome::Failed, "case {tag}");
        assert_eq!(
            pass.error_code.as_deref(),
            Some("TranscriptionFailed"),
            "case {tag}"
        );
        assert!(!dump_path.exists(), "case {tag}: driver 不得被调用");
        let line = pass.to_ndjson_line();
        assert!(!line.contains("SECRET-BODY-LEAK"), "case {tag}");
        assert!(!line.contains("http-error-secret"), "case {tag}");
        {
            let st = state.lock().unwrap();
            assert!(st.submitted.is_none(), "case {tag}");
            assert_eq!(
                st.released,
                vec![(run_id.to_string(), token.clone())],
                "case {tag}"
            );
        }
        if let Some(handle) = handle {
            if tag == "timeout" {
                handle.abort();
            } else {
                let _ = tokio::time::timeout(Duration::from_secs(2), handle).await;
            }
        }
        assert_cleaned(profile_id, run_id);
    }
}

#[tokio::test]
async fn native_audio_and_listening_auto_preflight_fail_closed() {
    // 1) 当前 Pi/codex/command 都没有原生音频通道：native 在认领前拒绝。
    for (offset, driver) in [AgentDriver::Pi, AgentDriver::Codex, AgentDriver::Command]
        .into_iter()
        .enumerate()
    {
        let profile_id = test_profile(9570 + offset as i64);
        let state = make_state(empty_pending(), None, empty_manifest());
        let mut options = AgentOptions::new(driver, format!("native-{profile_id}"), profile_id);
        options.once = true;
        options.audio_mode = AudioMode::Native;
        if driver == AgentDriver::Command {
            options.command_argv = vec![std::env::current_exe()
                .unwrap()
                .to_string_lossy()
                .to_string()];
        }
        let err = run_once(Arc::clone(&state), options).await.unwrap_err();
        assert!(
            matches!(&err, AgentError::Config(message) if message.contains("native")),
            "driver {driver:?}: {err}"
        );
        assert_eq!(err.error_code(), "ConfigInvalid");
        assert!(state.lock().unwrap().calls.is_empty(), "不得发起认领");
    }

    // 2) listening_auto=true 且 provider=none：启动校验失败提示配置转写。
    let enabled = Config::from_toml("[study]\nlistening_auto = true\n").unwrap();
    let err = AgentOptions::from_agent_config(&enabled, 1, true)
        .validate()
        .unwrap_err();
    assert!(
        matches!(&err, AgentError::Config(message) if message.contains("listening_auto") && message.contains("transcribe")),
        "{err}"
    );

    // 3) listening_auto=false 时 provider=none 不阻塞启动。
    let disabled = Config::from_toml("[study]\nlistening_auto = false\n").unwrap();
    AgentOptions::from_agent_config(&disabled, 1, true)
        .validate()
        .unwrap();

    // 4) 配好转写后 listening_auto=true 可通过启动校验。
    let configured = Config::from_toml(
        "[study]\nlistening_auto = true\n[agent.transcribe]\nprovider = \"http\"\nurl = \"https://asr.example/v1/audio/transcriptions\"\nmodel = \"whisper-1\"\n",
    )
    .unwrap();
    AgentOptions::from_agent_config(&configured, 1, true)
        .validate()
        .unwrap();
}

#[tokio::test]
#[allow(clippy::await_holding_lock)]
async fn driver_probe_runs_once_and_is_reused_by_run_loop() {
    let _env_lock = ENV_LOCK.lock().unwrap();
    let dir = TestDir::new("probe-cache");
    let helper = helper_exe(&dir);
    let counter = dir.path().join("probe-count.txt");
    std::env::set_var("AGENT_TEST_PROBE_COUNT", &counter);
    struct Guard;
    impl Drop for Guard {
        fn drop(&mut self) {
            std::env::remove_var("AGENT_TEST_PROBE_COUNT");
        }
    }
    let _guard = Guard;

    let profile_id = test_profile(9150);
    let mut options = AgentOptions::new(AgentDriver::Pi, format!("test-{profile_id}"), profile_id);
    options.once = true;
    options.poll_interval = Duration::from_millis(10);
    options.driver_path = Some(helper);
    options.pass_env = vec!["AGENT_TEST_PROBE_COUNT".to_string()];

    let state = make_state(empty_pending(), None, empty_manifest());
    let port = CommandPortAgent::new(FakePort::new(Arc::clone(&state)));
    let mut runner = AgentRunner::new(options, port);

    assert!(runner.run_once().await.unwrap().is_none());
    assert!(runner.run_once().await.unwrap().is_none());
    let probes = fs::read_to_string(&counter).unwrap().lines().count();
    assert_eq!(probes, 1, "--help 探测应只执行一次");

    runner.run(async {}, |_| {}).await.unwrap();
    let probes = fs::read_to_string(&counter).unwrap().lines().count();
    assert_eq!(probes, 1, "run() 应复用已缓存的驱动校验结果");
}

#[tokio::test]
async fn default_poll_interval_picks_up_new_claim_within_seconds() {
    assert!(
        DEFAULT_AGENT_POLL_INTERVAL <= Duration::from_secs(2),
        "默认 poll 间隔应降至 2s 以内，实际 {:?}",
        DEFAULT_AGENT_POLL_INTERVAL
    );
    let dir = TestDir::new("poll-latency");
    let helper = helper_exe(&dir);
    let answers_path = write_dump_source(&dir);
    let dump_path = dir.path().join("dump.txt");
    let run_id = test_run_id("run-poll-1");
    let token = "claim-token-poll-1234";
    let set = question_set();
    let profile_id = test_profile(9151);

    let mut options = AgentOptions::new(
        AgentDriver::Command,
        format!("test-{profile_id}"),
        profile_id,
    );
    options.once = false;
    options.command_argv = vec![
        helper.to_string_lossy().to_string(),
        "solve".to_string(),
        "{workspace}".to_string(),
        answers_path.to_string_lossy().to_string(),
        dump_path.to_string_lossy().to_string(),
    ];

    let state = make_state(empty_pending(), None, empty_manifest());
    let trigger_state = Arc::clone(&state);
    let trigger_set = set.clone();
    let trigger_run = run_id.to_string();
    let trigger_token = token.to_string();
    let triggered = Arc::new(Mutex::new(None::<Instant>));
    let triggered_inner = Arc::clone(&triggered);
    let trigger = tokio::spawn(async move {
        loop {
            {
                let guard = trigger_state.lock().unwrap();
                if guard.calls.iter().any(|(name, _)| name == "study.pending") {
                    break;
                }
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        let mut guard = trigger_state.lock().unwrap();
        guard.pending = pending_with(&trigger_run, &trigger_set, true);
        let claim = make_claim(&trigger_run, &trigger_token, &trigger_set, 1_000, 1_600);
        guard.expected_token = Some(trigger_token.clone());
        guard.claim = Some(claim);
        drop(guard);
        *triggered_inner.lock().unwrap() = Some(Instant::now());
    });

    let sink: Arc<Mutex<Vec<AgentPass>>> = Arc::new(Mutex::new(Vec::new()));
    let sink_task = Arc::clone(&sink);
    let (cancel_tx, cancel_rx) = tokio::sync::oneshot::channel::<()>();
    let port = CommandPortAgent::new(FakePort::new(Arc::clone(&state)));
    let runner_task = tokio::spawn(async move {
        let mut runner = AgentRunner::new(options, port);
        runner
            .run(
                async {
                    let _ = cancel_rx.await;
                },
                move |pass| sink_task.lock().unwrap().push(pass),
            )
            .await
    });

    trigger.await.unwrap();
    let wait_start = Instant::now();
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        if !sink.lock().unwrap().is_empty() {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "新 claim 应在默认 poll 间隔后的数秒内被发现"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let waited = wait_start.elapsed();
    let passes = std::mem::take(&mut *sink.lock().unwrap());
    cancel_tx.send(()).unwrap();
    let result = tokio::time::timeout(Duration::from_secs(5), runner_task)
        .await
        .expect("cancel 后 run() 应及时返回")
        .unwrap();
    result.unwrap();
    assert_eq!(passes.len(), 1);
    assert_eq!(passes[0].outcome, AgentOutcome::Submitted);
    assert!(
        waited < Duration::from_secs(4),
        "等待新 claim 延迟应显著低于默认间隔的倍数，实际 {:?}",
        waited
    );
}

#[tokio::test]
async fn run_loop_requeries_immediately_after_success() {
    let dir = TestDir::new("run-fast-next");
    let helper = helper_exe(&dir);
    let answers_path = write_dump_source(&dir);
    let dump_path = dir.path().join("dump.txt");
    let run1 = test_run_id("run-fast-1");
    let run2 = test_run_id("run-fast-2");
    let token1 = "claim-fast-1";
    let token2 = "claim-fast-2";
    let profile_id = test_profile(9160);
    let set = question_set();
    let claim1 = make_claim(run1, token1, &set, 1_000, 1_600);
    let claim2 = make_claim(run2, token2, &set, 1_000, 1_600);
    let state = make_state(
        pending_with(run1, &set, true),
        Some(claim1),
        empty_manifest(),
    );
    state
        .lock()
        .unwrap()
        .queued_claims
        .push((pending_with(run2, &set, true), claim2));

    let mut options = AgentOptions::new(
        AgentDriver::Command,
        format!("test-{profile_id}"),
        profile_id,
    );
    options.poll_interval = Duration::from_secs(5);
    options.command_argv = solve_driver_argv(&helper, &answers_path, &dump_path, None);

    let sink: Arc<Mutex<Vec<AgentPass>>> = Arc::new(Mutex::new(Vec::new()));
    let sink_task = Arc::clone(&sink);
    let (cancel_tx, cancel_rx) = tokio::sync::oneshot::channel::<()>();
    let port = CommandPortAgent::new(FakePort::new(Arc::clone(&state)));
    let runner_task = tokio::spawn(async move {
        let mut runner = AgentRunner::new(options, port);
        runner
            .run(
                async {
                    let _ = cancel_rx.await;
                },
                move |pass| sink_task.lock().unwrap().push(pass),
            )
            .await
    });

    let started = Instant::now();
    let deadline = started + Duration::from_secs(3);
    loop {
        if sink.lock().unwrap().len() >= 2 {
            break;
        }
        assert!(Instant::now() < deadline, "连续两单不得等待 poll_interval");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(
        started.elapsed() < Duration::from_secs(3),
        "连续处理两单耗时 {:?}，不应卡在 5s 轮询间隔",
        started.elapsed()
    );
    let passes = std::mem::take(&mut *sink.lock().unwrap());
    cancel_tx.send(()).unwrap();
    let result = tokio::time::timeout(Duration::from_secs(3), runner_task)
        .await
        .expect("cancel 后应及时退出")
        .unwrap();
    result.unwrap();
    assert_eq!(passes.len(), 2);
    assert!(passes
        .iter()
        .all(|pass| pass.outcome == AgentOutcome::Submitted));
    assert_eq!(passes[1].run_id, run2);
    assert_cleaned(profile_id, run1);
    assert_cleaned(profile_id, run2);
}

#[tokio::test]
async fn empty_queue_sleeps_and_cancel_exits_promptly() {
    let dir = TestDir::new("run-empty-sleep");
    let helper = helper_exe(&dir);
    let answers_path = write_dump_source(&dir);
    let dump_path = dir.path().join("dump.txt");
    let profile_id = test_profile(9161);
    let state = make_state(empty_pending(), None, empty_manifest());
    let mut options = AgentOptions::new(
        AgentDriver::Command,
        format!("test-{profile_id}"),
        profile_id,
    );
    options.poll_interval = Duration::from_secs(10);
    options.command_argv = solve_driver_argv(&helper, &answers_path, &dump_path, None);

    let (cancel_tx, cancel_rx) = tokio::sync::oneshot::channel::<()>();
    let port = CommandPortAgent::new(FakePort::new(Arc::clone(&state)));
    let runner_task = tokio::spawn(async move {
        let mut runner = AgentRunner::new(options, port);
        runner
            .run(
                async {
                    let _ = cancel_rx.await;
                },
                |_| {},
            )
            .await
    });
    tokio::time::sleep(Duration::from_millis(250)).await;
    {
        let st = state.lock().unwrap();
        let pending_calls = st
            .calls
            .iter()
            .filter(|(name, _)| name == "study.pending")
            .count();
        assert_eq!(pending_calls, 1, "空队列应按 poll_interval 休眠而非忙轮询");
    }
    cancel_tx.send(()).unwrap();
    let result = tokio::time::timeout(Duration::from_secs(2), runner_task)
        .await
        .expect("空队列休眠中收到 cancel 应立即退出")
        .unwrap();
    result.unwrap();
}

#[tokio::test]
async fn transient_failure_uses_short_backoff_not_poll_interval() {
    let dir = TestDir::new("run-backoff");
    let helper = helper_exe(&dir);
    let answers_path = write_dump_source(&dir);
    let dump_path = dir.path().join("dump.txt");
    let profile_id = test_profile(9162);
    let state = make_state(empty_pending(), None, empty_manifest());
    state.lock().unwrap().pending_errors = vec![
        PortError::new("Unavailable", "temporary-1").retryable(true),
        PortError::new("Unavailable", "temporary-2").retryable(true),
    ];
    let mut options = AgentOptions::new(
        AgentDriver::Command,
        format!("test-{profile_id}"),
        profile_id,
    );
    options.poll_interval = Duration::from_secs(10);
    options.command_argv = solve_driver_argv(&helper, &answers_path, &dump_path, None);

    let (cancel_tx, cancel_rx) = tokio::sync::oneshot::channel::<()>();
    let port = CommandPortAgent::new(FakePort::new(Arc::clone(&state)));
    let runner_task = tokio::spawn(async move {
        let mut runner = AgentRunner::new(options, port);
        runner
            .run(
                async {
                    let _ = cancel_rx.await;
                },
                |_| {},
            )
            .await
    });
    tokio::time::sleep(Duration::from_millis(800)).await;
    {
        let st = state.lock().unwrap();
        let pending_calls = st
            .calls
            .iter()
            .filter(|(name, _)| name == "study.pending")
            .count();
        assert!(
            pending_calls >= 3,
            "两次瞬时失败后应按短退避重试，实际只调用 {pending_calls} 次"
        );
    }
    cancel_tx.send(()).unwrap();
    let result = tokio::time::timeout(Duration::from_secs(2), runner_task)
        .await
        .expect("应能及时退出")
        .unwrap();
    result.unwrap();
}

async fn read_http_request(socket: &mut tokio::net::TcpStream) {
    use tokio::io::AsyncReadExt as _;
    let mut request = Vec::new();
    let mut header_end: Option<usize> = None;
    let mut content_length = 0usize;
    let mut buf = [0u8; 4096];
    loop {
        let n = socket.read(&mut buf).await.unwrap_or(0);
        if n == 0 {
            break;
        }
        request.extend_from_slice(&buf[..n]);
        if header_end.is_none() {
            if let Some(pos) = find_bytes(&request, b"\r\n\r\n") {
                header_end = Some(pos + 4);
                let head = String::from_utf8_lossy(&request[..pos]).to_ascii_lowercase();
                for line in head.lines() {
                    if let Some(rest) = line.strip_prefix("content-length:") {
                        content_length = rest.trim().parse().unwrap_or(0);
                    }
                }
            }
        }
        if let Some(start) = header_end {
            if request.len() >= start + content_length {
                break;
            }
        }
        if request.len() > 4 * 1024 * 1024 {
            break;
        }
    }
}

async fn serve_http_concurrent(
    delay: Duration,
    bodies: Vec<Vec<u8>>,
) -> (String, Arc<AtomicUsize>, tokio::task::JoinHandle<()>) {
    use tokio::io::AsyncWriteExt as _;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let active = Arc::new(AtomicUsize::new(0));
    let max_active = Arc::new(AtomicUsize::new(0));
    let active_server = Arc::clone(&active);
    let max_server = Arc::clone(&max_active);
    let handle = tokio::spawn(async move {
        let mut tasks = Vec::new();
        for body in &bodies {
            let (mut socket, _) = listener.accept().await.unwrap();
            let active = Arc::clone(&active_server);
            let max_active = Arc::clone(&max_server);
            let response = http_text_response("200 OK", body);
            tasks.push(tokio::spawn(async move {
                read_http_request(&mut socket).await;
                let current = active.fetch_add(1, Ordering::SeqCst) + 1;
                max_active.fetch_max(current, Ordering::SeqCst);
                tokio::time::sleep(delay).await;
                let _ = socket.write_all(&response).await;
                let _ = socket.shutdown().await;
                active.fetch_sub(1, Ordering::SeqCst);
            }));
        }
        for task in tasks {
            let _ = task.await;
        }
    });
    (
        format!("http://{addr}/v1/audio/transcriptions"),
        max_active,
        handle,
    )
}

async fn serve_http_barrier(
    bodies: Vec<Vec<u8>>,
) -> (String, Arc<AtomicUsize>, tokio::task::JoinHandle<()>) {
    use tokio::io::AsyncWriteExt as _;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let active = Arc::new(AtomicUsize::new(0));
    let max_active = Arc::new(AtomicUsize::new(0));
    let barrier = Arc::new(tokio::sync::Barrier::new(bodies.len()));
    let active_server = Arc::clone(&active);
    let max_server = Arc::clone(&max_active);
    let handle = tokio::spawn(async move {
        let mut tasks = Vec::new();
        for body in &bodies {
            let (mut socket, _) = listener.accept().await.unwrap();
            let active = Arc::clone(&active_server);
            let max_active = Arc::clone(&max_server);
            let barrier = Arc::clone(&barrier);
            let response = http_text_response("200 OK", body);
            tasks.push(tokio::spawn(async move {
                read_http_request(&mut socket).await;
                let current = active.fetch_add(1, Ordering::SeqCst) + 1;
                max_active.fetch_max(current, Ordering::SeqCst);
                barrier.wait().await;
                let _ = socket.write_all(&response).await;
                let _ = socket.shutdown().await;
                active.fetch_sub(1, Ordering::SeqCst);
            }));
        }
        for task in tasks {
            let _ = task.await;
        }
    });
    (
        format!("http://{addr}/v1/audio/transcriptions"),
        max_active,
        handle,
    )
}

async fn serve_http_error_and_hang() -> (String, tokio::task::JoinHandle<()>) {
    use tokio::io::AsyncWriteExt as _;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let handle = tokio::spawn(async move {
        for index in 0..2 {
            let (mut socket, _) = listener.accept().await.unwrap();
            tokio::spawn(async move {
                read_http_request(&mut socket).await;
                if index == 0 {
                    let response =
                        http_text_response("500 Internal Server Error", b"SECRET-ASR-BODY");
                    let _ = socket.write_all(&response).await;
                } else {
                    tokio::time::sleep(Duration::from_secs(5)).await;
                    let response = http_text_response("200 OK", b"late");
                    let _ = socket.write_all(&response).await;
                }
                let _ = socket.shutdown().await;
            });
        }
    });
    (format!("http://{addr}/v1/audio/transcriptions"), handle)
}

#[tokio::test]
async fn http_transcription_runs_bounded_concurrently_and_keeps_distinct_transcripts() {
    let dir = TestDir::new("audio-http-concurrent");
    let helper = helper_exe(&dir);
    let run_id = test_run_id("run-audio-http-concurrent");
    let token = "claim-token-audio-http-concurrent";
    let profile_id = test_profile(9580);
    let answers_path = write_dump_source(&dir);
    let dump_path = dir.path().join("driver-dump.txt");
    let prompt_copy = dir.path().join("prompt-copy.md");
    let key_file = dir.path().join("asr.key");
    fs::write(&key_file, "asr-concurrent-secret\n").unwrap();
    let audio_a = b"ID3-HTTP-AUDIO-A";
    let audio_b = b"ID3-HTTP-AUDIO-B";
    let sha_a = sha256_hex(audio_a);
    let sha_b = sha256_hex(audio_b);
    let (url, max_active, handle) =
        serve_http_barrier(vec![b"TRANSCRIPT-A".to_vec(), b"TRANSCRIPT-B".to_vec()]).await;
    let set = audio_question_set();
    let claim = make_claim(run_id, token, &set, 1_000, 1_600);
    let manifest = manifest_of(vec![
        local_audio_asset(profile_id, "a1", Some("q-choice"), audio_a, "a.mp3"),
        local_audio_asset(profile_id, "a2", Some("q-choice"), audio_b, "b.mp3"),
    ]);
    let state = make_state(pending_with(run_id, &set, true), Some(claim), manifest);
    let mut options = command_options(
        profile_id,
        solve_driver_argv(&helper, &answers_path, &dump_path, Some(&prompt_copy)),
    );
    options.transcribe = http_transcribe_config(&url, Some(&key_file), 5_000, 1024);

    let started = Instant::now();
    let pass = tokio::time::timeout(
        Duration::from_secs(5),
        run_once(Arc::clone(&state), options),
    )
    .await
    .expect("两条音频应并发到达屏障，串行会导致等待超时")
    .unwrap()
    .expect("claimed one task");
    let elapsed = started.elapsed();
    assert_eq!(pass.outcome, AgentOutcome::Submitted, "pass: {pass:?}");
    assert!(
        max_active.load(Ordering::SeqCst) >= 2,
        "两条音频应并发转写，最大并发 {}",
        max_active.load(Ordering::SeqCst)
    );
    assert!(
        elapsed < Duration::from_secs(3),
        "屏障放行后两条并发转写应快速完成，实际 {elapsed:?}"
    );
    let prompt = fs::read_to_string(&prompt_copy).unwrap();
    assert!(prompt.contains(&format!("transcripts/{sha_a}.txt")));
    assert!(prompt.contains(&format!("transcripts/{sha_b}.txt")));
    assert_cleaned(profile_id, run_id);
    let _ = tokio::time::timeout(Duration::from_secs(2), handle).await;
}

#[tokio::test]
async fn http_transcription_sibling_error_aborts_batch_and_cleans_workspace() {
    let dir = TestDir::new("audio-http-abort");
    let helper = helper_exe(&dir);
    let run_id = test_run_id("run-audio-http-abort");
    let token = "claim-token-audio-http-abort";
    let profile_id = test_profile(9581);
    let answers_path = write_dump_source(&dir);
    let dump_path = dir.path().join("driver-dump.txt");
    let key_file = dir.path().join("asr.key");
    fs::write(&key_file, "asr-abort-secret\n").unwrap();
    let (url, handle) = serve_http_error_and_hang().await;
    let set = audio_question_set();
    let claim = make_claim(run_id, token, &set, 1_000, 1_600);
    let manifest = manifest_of(vec![
        local_audio_asset(
            profile_id,
            "a1",
            Some("q-choice"),
            b"ID3-HTTP-ABORT-A",
            "a.mp3",
        ),
        local_audio_asset(
            profile_id,
            "a2",
            Some("q-choice"),
            b"ID3-HTTP-ABORT-B",
            "b.mp3",
        ),
    ]);
    let state = make_state(pending_with(run_id, &set, true), Some(claim), manifest);
    let mut options = command_options(
        profile_id,
        solve_driver_argv(&helper, &answers_path, &dump_path, None),
    );
    options.transcribe = http_transcribe_config(&url, Some(&key_file), 5_000, 1024);

    let started = Instant::now();
    let pass = run_once(Arc::clone(&state), options)
        .await
        .unwrap()
        .expect("claimed one task");
    assert_eq!(pass.outcome, AgentOutcome::Failed);
    assert_eq!(pass.error_code.as_deref(), Some("TranscriptionFailed"));
    assert!(
        started.elapsed() < Duration::from_secs(3),
        "同批错误应立即中止挂起的兄弟请求，实际 {:?}",
        started.elapsed()
    );
    assert!(!dump_path.exists(), "转写失败不得调用 driver");
    let line = pass.to_ndjson_line();
    assert!(!line.contains("SECRET-ASR-BODY"));
    {
        let st = state.lock().unwrap();
        assert!(st.submitted.is_none());
        assert_eq!(st.released, vec![(run_id.to_string(), token.to_string())]);
    }
    assert_cleaned(profile_id, run_id);
    handle.abort();
}

#[tokio::test]
async fn duplicate_audio_sha_is_transcribed_once_and_reused() {
    let dir = TestDir::new("audio-dup-sha");
    let helper = helper_exe(&dir);
    let run_id = test_run_id("run-audio-dup-sha");
    let token = "claim-token-audio-dup-sha";
    let profile_id = test_profile(9582);
    let answers_path = write_dump_source(&dir);
    let dump_path = dir.path().join("driver-dump.txt");
    let prompt_copy = dir.path().join("prompt-copy.md");
    let transcribe_dump = dir.path().join("transcribe-dup-dump.txt");
    let audio_bytes = b"ID3-DUP-SAME-AUDIO";
    let sha = sha256_hex(audio_bytes);
    let set = audio_question_set();
    let claim = make_claim(run_id, token, &set, 1_000, 1_600);
    let manifest = manifest_of(vec![
        local_audio_asset(profile_id, "a1", Some("q-choice"), audio_bytes, "a.mp3"),
        local_audio_asset(profile_id, "a2", Some("q-choice"), audio_bytes, "b.mp3"),
    ]);
    let state = make_state(pending_with(run_id, &set, true), Some(claim), manifest);
    let mut options = command_options(
        profile_id,
        solve_driver_argv(&helper, &answers_path, &dump_path, Some(&prompt_copy)),
    );
    options.transcribe = command_transcribe_config(&helper, &transcribe_dump);

    let pass = run_once(Arc::clone(&state), options)
        .await
        .unwrap()
        .expect("claimed one task");
    assert_eq!(pass.outcome, AgentOutcome::Submitted, "pass: {pass:?}");
    let captured = fs::read_to_string(&transcribe_dump).unwrap();
    let audio_lines: Vec<&str> = captured
        .lines()
        .filter(|line| line.starts_with("AUDIO "))
        .collect();
    assert_eq!(audio_lines.len(), 1, "同 sha 音频只应转写一次：{captured}");
    let dump = fs::read_to_string(&dump_path).unwrap();
    let needle = format!("\"transcript\": \"transcripts/{sha}.txt\"");
    assert_eq!(
        dump.matches(&needle).count(),
        2,
        "两个资产应复用同一 transcript：{dump}"
    );
    assert_cleaned(profile_id, run_id);
}

#[tokio::test]
async fn failed_claim_backs_off_without_hot_loop_and_cancel_exits() {
    let dir = TestDir::new("failed-claim-backoff");
    let helper = helper_exe(&dir);
    let answers_path = write_dump_source(&dir);
    let dump_path = dir.path().join("dump.txt");
    let run_id = test_run_id("run-failed-backoff");
    let token = "claim-failed-backoff";
    let profile_id = test_profile(9163);
    let set = question_set();
    let claim = make_claim(run_id, token, &set, 1_000, 1_600);
    let mut bad_asset = audio_asset(
        "bad",
        Some("q-choice"),
        b"bad",
        "audio/mpeg",
        "bad.mp3",
        None,
    );
    bad_asset.status = AssetStatus::Failed;
    let state = make_state(
        pending_with(run_id, &set, true),
        Some(claim),
        manifest_of(vec![bad_asset]),
    );
    {
        let mut st = state.lock().unwrap();
        for _ in 0..50 {
            let next_claim = make_claim(run_id, token, &set, 1_000, 1_600);
            st.queued_claims
                .push((pending_with(run_id, &set, true), next_claim));
        }
    }
    let mut options = AgentOptions::new(
        AgentDriver::Command,
        format!("test-{profile_id}"),
        profile_id,
    );
    options.poll_interval = Duration::from_secs(5);
    options.command_argv = solve_driver_argv(&helper, &answers_path, &dump_path, None);

    let (cancel_tx, cancel_rx) = tokio::sync::oneshot::channel::<()>();
    let port = CommandPortAgent::new(FakePort::new(Arc::clone(&state)));
    let runner_task = tokio::spawn(async move {
        let mut runner = AgentRunner::new(options, port);
        runner
            .run(
                async {
                    let _ = cancel_rx.await;
                },
                |_| {},
            )
            .await
    });
    tokio::time::sleep(Duration::from_millis(900)).await;
    {
        let st = state.lock().unwrap();
        let claims = st.claim_requests.len();
        assert!(
            (2..=5).contains(&claims),
            "失败 claim 必须退避，900ms 内 claim 次数应约 2–3 次，实际 {claims}"
        );
        assert_eq!(st.released.len(), claims, "每次失败都应释放认领");
    }
    cancel_tx.send(()).unwrap();
    let result = tokio::time::timeout(Duration::from_secs(2), runner_task)
        .await
        .expect("失败退避期间收到 cancel 应立即退出")
        .unwrap();
    result.unwrap();
}

#[tokio::test]
#[allow(clippy::await_holding_lock)]
async fn driver_failure_invalidates_probe_cache_and_revalidates() {
    let _env_lock = ENV_LOCK.lock().unwrap();
    let dir = TestDir::new("driver-reprobe");
    let helper = helper_exe(&dir);
    let counter = dir.path().join("probe-count.txt");
    std::env::set_var("AGENT_TEST_PROBE_COUNT", &counter);
    struct Guard;
    impl Drop for Guard {
        fn drop(&mut self) {
            std::env::remove_var("AGENT_TEST_PROBE_COUNT");
        }
    }
    let _guard = Guard;

    let run1 = test_run_id("run-reprobe-1");
    let run2 = test_run_id("run-reprobe-2");
    let token1 = "claim-reprobe-1";
    let token2 = "claim-reprobe-2";
    let profile_id = test_profile(9164);
    let set = question_set();
    let claim1 = make_claim(run1, token1, &set, 1_000, 1_600);
    let claim2 = make_claim(run2, token2, &set, 1_000, 1_600);
    let state = make_state(
        pending_with(run1, &set, true),
        Some(claim1),
        empty_manifest(),
    );
    state
        .lock()
        .unwrap()
        .queued_claims
        .push((pending_with(run2, &set, true), claim2));

    let mut options = AgentOptions::new(AgentDriver::Pi, format!("test-{profile_id}"), profile_id);
    options.poll_interval = Duration::from_millis(100);
    options.driver_path = Some(helper);
    options.pass_env = vec!["AGENT_TEST_PROBE_COUNT".to_string()];

    let sink: Arc<Mutex<Vec<AgentPass>>> = Arc::new(Mutex::new(Vec::new()));
    let sink_task = Arc::clone(&sink);
    let (cancel_tx, cancel_rx) = tokio::sync::oneshot::channel::<()>();
    let port = CommandPortAgent::new(FakePort::new(Arc::clone(&state)));
    let runner_task = tokio::spawn(async move {
        let mut runner = AgentRunner::new(options, port);
        runner
            .run(
                async {
                    let _ = cancel_rx.await;
                },
                move |pass| sink_task.lock().unwrap().push(pass),
            )
            .await
    });
    let deadline = Instant::now() + Duration::from_secs(4);
    loop {
        if sink.lock().unwrap().len() >= 2 {
            break;
        }
        assert!(Instant::now() < deadline, "两次驱动失败应在数秒内处理完");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let passes = std::mem::take(&mut *sink.lock().unwrap());
    cancel_tx.send(()).unwrap();
    let result = tokio::time::timeout(Duration::from_secs(2), runner_task)
        .await
        .expect("应能及时退出")
        .unwrap();
    result.unwrap();
    assert_eq!(passes.len(), 2);
    assert!(passes
        .iter()
        .all(|pass| pass.outcome == AgentOutcome::Failed
            && pass.error_code.as_deref() == Some("DriverFailed")));
    let probes = fs::read_to_string(&counter).unwrap().lines().count();
    assert!(
        probes >= 2,
        "驱动运行失败后应清缓存并重探测，探测次数实际 {probes}"
    );
}

#[tokio::test]
async fn http_transcription_second_wave_is_truncated_by_remaining_lease_deadline() {
    let dir = TestDir::new("audio-second-wave-deadline");
    let helper = helper_exe(&dir);
    let run_id = test_run_id("run-audio-second-wave");
    let token = "claim-token-audio-second-wave";
    let profile_id = test_profile(9583);
    let answers_path = write_dump_source(&dir);
    let dump_path = dir.path().join("driver-dump.txt");
    let key_file = dir.path().join("asr.key");
    fs::write(&key_file, "asr-second-wave-secret\n").unwrap();
    let (url, _max_active, handle) = serve_http_concurrent(
        Duration::from_millis(800),
        vec![
            b"T1".to_vec(),
            b"T2".to_vec(),
            b"T3".to_vec(),
            b"T4".to_vec(),
            b"T5".to_vec(),
        ],
    )
    .await;
    let set = audio_question_set();
    // server_time=1000, lease_until=1031 -> 执行窗口 31 - 30 = 1 s。
    let claim = make_claim(run_id, token, &set, 1_000, 1_031);
    let mut assets = Vec::new();
    for index in 0..5u8 {
        let bytes = vec![b'A' + index; 8 + index as usize];
        assets.push(local_audio_asset(
            profile_id,
            &format!("a{index}"),
            Some("q-choice"),
            &bytes,
            &format!("a{index}.mp3"),
        ));
    }
    let state = make_state(
        pending_with(run_id, &set, true),
        Some(claim),
        manifest_of(assets),
    );
    let mut options = command_options(
        profile_id,
        solve_driver_argv(&helper, &answers_path, &dump_path, None),
    );
    options.transcribe = http_transcribe_config(&url, Some(&key_file), 5_000, 1024);

    let started = Instant::now();
    let pass = run_once(Arc::clone(&state), options)
        .await
        .unwrap()
        .expect("claimed one task");
    let elapsed = started.elapsed();
    assert_eq!(pass.outcome, AgentOutcome::Failed);
    assert_eq!(pass.error_code.as_deref(), Some("TranscriptionFailed"));
    assert!(
        elapsed < Duration::from_millis(1_500),
        "第二波应按剩余租约 deadline 截断，实际 {elapsed:?}"
    );
    assert!(!dump_path.exists(), "转写失败不得调用 driver");
    {
        let st = state.lock().unwrap();
        assert!(st.submitted.is_none());
        assert_eq!(st.released, vec![(run_id.to_string(), token.to_string())]);
    }
    assert_cleaned(profile_id, run_id);
    handle.abort();
}

#[tokio::test]
async fn command_transcription_timeout_kills_grandchild_tree_and_cleans_workspace() {
    let dir = TestDir::new("audio-command-tree");
    let helper = helper_exe(&dir);
    let run_id = test_run_id("run-audio-command-tree");
    let token = "claim-token-audio-command-tree";
    let profile_id = test_profile(9584);
    let answers_path = write_dump_source(&dir);
    let dump_path = dir.path().join("driver-dump.txt");
    let started_marker = dir.path().join("transcribe-started.txt");
    let alive_marker = dir.path().join("grandchild-alive.txt");
    let audio_bytes = b"ID3-TREE-AUDIO";
    let set = audio_question_set();
    let claim = make_claim(run_id, token, &set, 1_000, 1_600);
    let manifest = manifest_of(vec![local_audio_asset(
        profile_id,
        "a1",
        Some("q-choice"),
        audio_bytes,
        "a.mp3",
    )]);
    let state = make_state(pending_with(run_id, &set, true), Some(claim), manifest);
    let mut options = command_options(
        profile_id,
        solve_driver_argv(&helper, &answers_path, &dump_path, None),
    );
    options.transcribe = TranscribeConfig {
        provider: TranscribeProvider::Command,
        url: String::new(),
        model: String::new(),
        language: None,
        timeout_ms: 500,
        max_output_bytes: 1024,
        api_key_env: None,
        api_key_file: None,
        argv: vec![
            helper.to_string_lossy().to_string(),
            "transcribe-tree".to_string(),
            "{workspace}".to_string(),
            "{audio}".to_string(),
            started_marker.to_string_lossy().to_string(),
            alive_marker.to_string_lossy().to_string(),
        ],
    };

    let pass = run_once(Arc::clone(&state), options)
        .await
        .unwrap()
        .expect("claimed one task");
    assert_eq!(pass.outcome, AgentOutcome::Failed);
    assert_eq!(pass.error_code.as_deref(), Some("TranscriptionFailed"));
    assert!(started_marker.exists(), "转写命令应已启动");
    assert!(!dump_path.exists(), "转写失败不得调用 driver");
    {
        let st = state.lock().unwrap();
        assert!(st.submitted.is_none());
        assert_eq!(st.released, vec![(run_id.to_string(), token.to_string())]);
    }
    assert_cleaned(profile_id, run_id);
    tokio::time::sleep(Duration::from_millis(1_000)).await;
    assert!(
        !alive_marker.exists(),
        "转写命令超时必须终止孙进程，不允许其继续写标记"
    );
}

#[tokio::test]
#[allow(clippy::await_holding_lock)]
async fn cancel_during_driver_probe_kills_grandchild_tree() {
    let _env_lock = ENV_LOCK.lock().unwrap();
    let dir = TestDir::new("probe-tree");
    let helper = helper_exe(&dir);
    let started = dir.path().join("probe-started.txt");
    let marker = dir.path().join("probe-grandchild-alive.txt");
    std::env::set_var("AGENT_TEST_PROBE_TREE_MARKER", &marker);
    std::env::set_var("AGENT_TEST_PROBE_TREE_STARTED", &started);
    struct Guard;
    impl Drop for Guard {
        fn drop(&mut self) {
            std::env::remove_var("AGENT_TEST_PROBE_TREE_MARKER");
            std::env::remove_var("AGENT_TEST_PROBE_TREE_STARTED");
        }
    }
    let _guard = Guard;
    let profile_id = test_profile(9165);
    let mut options = AgentOptions::new(AgentDriver::Pi, format!("test-{profile_id}"), profile_id);
    options.once = false;
    options.driver_path = Some(helper);
    options.pass_env = vec![
        "AGENT_TEST_PROBE_TREE_MARKER".to_string(),
        "AGENT_TEST_PROBE_TREE_STARTED".to_string(),
    ];
    let state = make_state(empty_pending(), None, empty_manifest());
    let port = CommandPortAgent::new(FakePort::new(Arc::clone(&state)));
    let mut runner = AgentRunner::new(options, port);
    let cancel = async {
        loop {
            if started.exists() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    };
    tokio::time::timeout(Duration::from_secs(3), runner.run(cancel, |_| {}))
        .await
        .expect("取消探测应尽快退出")
        .unwrap();
    assert!(started.exists(), "探测进程应已启动");
    assert!(state.lock().unwrap().calls.is_empty(), "探测取消前不得认领");
    tokio::time::sleep(Duration::from_millis(1_000)).await;
    assert!(
        !marker.exists(),
        "探测取消必须终止子进程树，孙进程不得继续运行"
    );
}
