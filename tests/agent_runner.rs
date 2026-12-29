#![cfg_attr(rustfmt, rustfmt::skip)]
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
    AnswerSetVersion, Artifact, ArtifactKind, AssetManifest, AssetManifestVersion, AssetRole,
    AssetStats, AssetStatus, BlankAnswer, BlankSlot, CheckpointSummary, ChoiceAnswer, Claim,
    ContentFormat, FillBlankAnswer, JobStatus, JobStatusVersion, ManifestAsset, ManifestSource,
    PauseKind, PendingQuiz, Question, QuestionAsset, QuestionOption, QuestionResponse, QuestionSet,
    QuestionSetVersion, RunKind, RunState, StudyPending, StudyPendingVersion, TextAnswer, TextMode,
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

const HELPER_SRC: &str = r##"
use std::{env, fs, io::Write as _, path::{Path, PathBuf}, process::{Command, Stdio}, thread, time::Duration};

fn list_dir(path: &Path) -> Vec<PathBuf> {
    fs::read_dir(path).map(|iter| iter.filter_map(|item| item.ok().map(|e| e.path())).collect()).unwrap_or_default()
}

fn main() {
    let args: Vec<String> = env::args().collect();
    let mode = args.get(1).map(String::as_str).unwrap_or("");
    let workspace = PathBuf::from(args.get(2).map(String::as_str).unwrap_or(""));
    let (arg, arg2, arg3) = (
        args.get(3).cloned().unwrap_or_default(),
        args.get(4).cloned().unwrap_or_default(),
        args.get(5).cloned().unwrap_or_default(),
    );
    let spawn = |mode: &str, target: &str| {
        Command::new(env::current_exe().unwrap()).arg(mode).arg(&workspace).arg(target)
            .stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).spawn().unwrap();
    };
    match mode {
        "solve" => {
            fs::create_dir_all(workspace.join("out")).unwrap();
            fs::write(workspace.join("out/answers.json"), fs::read(&arg).expect("read source answers")).unwrap();
            if !arg3.is_empty() {
                let prompt = fs::read_to_string(workspace.join("prompt.md")).unwrap_or_default();
                fs::write(&arg3, prompt).unwrap();
            }
            if !arg2.is_empty() { dump_state(&workspace, &PathBuf::from(&arg2)); }
        }
        "transcribe" => {
            let audio = fs::read(&workspace).expect("read audio");
            if !arg.is_empty() {
                let out = format!("CWD {}\nARGV {}\nAUDIO {}\n", env::current_dir().unwrap().display(), env::args().collect::<Vec<_>>().join("|"), workspace.display());
                let mut file = fs::OpenOptions::new().create(true).append(true).open(&arg).unwrap();
                file.write_all(out.as_bytes()).unwrap();
            }
            print!("{}", String::from_utf8_lossy(&audio));
        }
        "transcribe-trim" => print!("  trimmed transcript  \n\n"),
        "transcribe-empty" => print!("  \n\t\n"),
        "transcribe-fail" => { eprintln!("transcription failed with SECRET-STDERR"); std::process::exit(3); }
        "transcribe-sleep" => thread::sleep(Duration::from_secs(60)),
        "transcribe-oversize" => print!("{}", "A".repeat(4096)),
        "hold" => {
            fs::create_dir_all(workspace.join("out")).unwrap();
            fs::write(workspace.join("out/answers.json"), fs::read(&arg).expect("read source answers")).unwrap();
            fs::write(&arg2, b"answers-written").unwrap();
            for _ in 0..1000 {
                if Path::new(&arg3).exists() { return; }
                thread::sleep(Duration::from_millis(10));
            }
            std::process::exit(9);
        }
        "--help" => {
            if let Ok(marker) = env::var("AGENT_TEST_PROBE_TREE_MARKER") {
                if let Ok(started) = env::var("AGENT_TEST_PROBE_TREE_STARTED") {
                    if !started.is_empty() { let _ = fs::write(started, b"started"); }
                }
                spawn("grandchild-short", &marker);
                thread::sleep(Duration::from_secs(60));
                return;
            }
            if let Ok(counter) = env::var("AGENT_TEST_PROBE_COUNT") {
                let mut file = fs::OpenOptions::new().create(true).append(true).open(counter).unwrap();
                writeln!(file, "probe").unwrap();
                print!("--mode --no-session --no-extensions --no-mcp --no-skills --no-context-files");
                return;
            }
            if let Ok(marker) = env::var("AGENT_TEST_MARKER") { let _ = fs::write(marker, b"probe-started"); }
            thread::sleep(Duration::from_secs(60));
        }
        "nonzero" | "-p" => std::process::exit(7),
        "transcribe-tree" => {
            fs::write(PathBuf::from(&arg2), b"started").unwrap();
            spawn("grandchild-short", &arg3);
            thread::sleep(Duration::from_secs(60));
        }
        "grandchild-short" => { thread::sleep(Duration::from_millis(700)); let _ = fs::write(&arg, b"alive"); }
        "timeout" => {
            fs::write(PathBuf::from(&arg), b"started").unwrap();
            spawn("grandchild", &arg2);
            thread::sleep(Duration::from_secs(60));
        }
        "grandchild" => {
            thread::sleep(Duration::from_secs(4));
            let _ = fs::write(&arg, b"grandchild-alive");
            thread::sleep(Duration::from_secs(1));
        }
        "symlink" => {
            fs::create_dir_all(workspace.join("out")).unwrap();
            let link = workspace.join("out/answers.json");
            let target = PathBuf::from(&arg);
            #[cfg(unix)] std::os::unix::fs::symlink(&target, &link).unwrap();
            #[cfg(windows)] std::os::windows::fs::symlink_file(&target, &link).unwrap();
        }
        "extra" => {
            fs::create_dir_all(workspace.join("out")).unwrap();
            fs::write(workspace.join("out/answers.json"), fs::read(&arg).expect("read source answers")).unwrap();
            fs::write(workspace.join("out/notes.txt"), b"extra").unwrap();
        }
        "attachment" => {
            fs::create_dir_all(workspace.join("out/attachments")).unwrap();
            fs::write(workspace.join("out/answers.json"), fs::read(&arg).expect("read source answers")).unwrap();
            fs::write(workspace.join("out/attachments/blob.bin"), b"blob").unwrap();
        }
        "oversize" => {
            let mut data = fs::read(&arg).expect("read source answers");
            fs::create_dir_all(workspace.join("out")).unwrap();
            data.resize(8 * 1024 * 1024 + 1024, b' ');
            fs::write(workspace.join("out/answers.json"), data).unwrap();
        }
        other => { eprintln!("unknown helper mode: {other}"); std::process::exit(2); }
    }
}

fn dump_state(workspace: &Path, dump: &Path) {
    let mut out = format!("ARGV {}\n", env::args().collect::<Vec<_>>().join("|"));
    if let Ok(cwd) = env::current_dir() { out.push_str(&format!("CWD {}\n", cwd.display())); }
    let mut vars: Vec<(String, String)> = env::vars().collect();
    vars.sort();
    for (key, value) in vars { out.push_str(&format!("ENV {key}={value}\n")); }
    #[cfg(unix)] {
        use std::os::unix::fs::PermissionsExt as _;
        if let Ok(meta) = fs::symlink_metadata(workspace) {
            out.push_str(&format!("DIRMODE {:o}\n", meta.permissions().mode() & 0o777));
        }
    }
    let mut entries = list_dir(workspace);
    entries.sort();
    for entry in entries { walk_entry(workspace, &entry, &mut out); }
    fs::write(dump, out).unwrap();
}

fn walk_entry(root: &Path, path: &Path, out: &mut String) {
    let rel = path.strip_prefix(root).unwrap_or(path).to_string_lossy().replace('\\', "/");
    let meta = match fs::symlink_metadata(path) { Ok(meta) => meta, Err(_) => return };
    if meta.file_type().is_symlink() { out.push_str(&format!("LINK {rel}\n")); return; }
    if meta.is_dir() {
        out.push_str(&format!("DIR {rel}\n"));
        let mut children = list_dir(path);
        children.sort();
        for child in children { walk_entry(root, &child, out); }
        return;
    }
    if meta.is_file() {
        #[cfg(unix)] {
            use std::os::unix::fs::PermissionsExt as _;
            out.push_str(&format!("MODE {:o} {rel}\n", meta.permissions().mode() & 0o777));
        }
        out.push_str(&format!("FILE {rel}\n{}\n", String::from_utf8_lossy(&fs::read(path).unwrap_or_default())));
    }
}
"##;


fn helper_exe(_dir: &TestDir) -> PathBuf {
    use std::sync::OnceLock;
    static EXE: OnceLock<PathBuf> = OnceLock::new();
    EXE.get_or_init(|| {
        let dir = std::env::temp_dir().join(format!("xxt-agent-helper-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let exe = dir.join(format!("helper{}", std::env::consts::EXE_SUFFIX));
        let source = dir.join("helper.rs");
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
    })
    .clone()
}

fn path_str(path: &Path) -> String { path.to_string_lossy().into_owned() }

fn relative_to_current_dir(target: &Path) -> PathBuf {
    let cwd = std::env::current_dir().unwrap();
    let cwd = cwd.canonicalize().unwrap_or(cwd);
    let target = target.canonicalize().unwrap_or_else(|_| target.to_path_buf());
    let (cwd, target): (Vec<_>, Vec<_>) = (cwd.components().collect(), target.components().collect());
    let common = cwd.iter().zip(&target).take_while(|(a, b)| a == b).count();
    let mut result = PathBuf::new();
    for _ in common..cwd.len() { result.push(".."); }
    for part in &target[common..] { result.push(part.as_os_str()); }
    result
}

fn sha256_hex(bytes: &[u8]) -> String {
    Sha256::digest(bytes).iter().map(|byte| format!("{byte:02x}")).collect()
}

fn option(key: &str, text: &str) -> QuestionOption {
    QuestionOption { key: key.into(), label: key.into(), text: text.into() }
}

fn question(qid: &str, number: u32, stem: &str, response: QuestionResponse) -> Question {
    let (raw_answer_type, type_name) = match &response {
        QuestionResponse::Choice { .. } => (0, "单选题"),
        QuestionResponse::MultiChoice { .. } => (1, "多选题"),
        QuestionResponse::FillBlank { .. } => (2, "填空题"),
        QuestionResponse::Judge {} => (3, "判断题"),
        QuestionResponse::Text { .. } => (4, "简答题"),
        QuestionResponse::Composite {} => (14, "组合题"),
        QuestionResponse::Unsupported { raw_answer_type, type_name, .. } => (*raw_answer_type, type_name.as_str()),
    };
    Question {
        qid: qid.into(), number, raw_answer_type, type_name: type_name.into(), stem: stem.into(),
        response, assets: vec![], children: vec![],
    }
}

fn question_set() -> QuestionSet {
    QuestionSet {
        schema_version: QuestionSetVersion, run_id: None, task_point_key: Some("tp-1".into()),
        content_format: ContentFormat::PlainTextAssetRefsV1,
        questions: vec![
            question("q-choice", 1, "请选择选项甲。", QuestionResponse::Choice {
                options: vec![option("A", "选项甲"), option("B", "选项乙")],
            }),
            question("q-fill", 2, "填写两个空。", QuestionResponse::FillBlank {
                blanks: vec![BlankSlot { index: 1 }, BlankSlot { index: 2 }],
            }),
            question("q-text", 3, "简述答案。", QuestionResponse::Text { mode: TextMode::Short }),
        ],
    }
}

fn answer(qid: &str, response: AnswerResponse) -> Answer { Answer { qid: qid.into(), response } }

fn text_response(text: &str) -> AnswerResponse {
    AnswerResponse::Text(TextAnswer { text: text.into(), artifacts: None })
}

fn valid_answer_set() -> AnswerSet {
    AnswerSet {
        schema_version: AnswerSetVersion,
        answers: vec![
            answer("q-choice", AnswerResponse::Choice(ChoiceAnswer { option_keys: vec!["A".into()] })),
            answer("q-fill", AnswerResponse::FillBlank(FillBlankAnswer {
                blanks: vec![
                    BlankAnswer { index: 1, text: "甲".into() },
                    BlankAnswer { index: 2, text: "乙".into() },
                ],
            })),
            answer("q-text", text_response("这是纯文本答案")),
        ],
    }
}

fn html_answer_set() -> AnswerSet {
    let mut set = valid_answer_set();
    set.answers[2].response = text_response("<b>HTML 答案</b>");
    set
}

fn empty_manifest() -> AssetManifest {
    AssetManifest {
        schema_version: AssetManifestVersion, assets: vec![],
        stats: AssetStats { requested: 0, materialized: 0, failed: 0, bytes: 0 },
    }
}

fn manifest_of(assets: Vec<ManifestAsset>) -> AssetManifest {
    let bytes = assets.iter().filter_map(|asset| asset.bytes).sum();
    AssetManifest {
        schema_version: AssetManifestVersion,
        stats: AssetStats { requested: assets.len() as u32, materialized: assets.len() as u32, failed: 0, bytes },
        assets,
    }
}

fn make_claim(run: &str, token: &str, set: &QuestionSet, server_time: i64, lease_until: i64) -> Claim {
    Claim {
        run: run.into(), claim_token: token.into(), lease: (lease_until - server_time).max(0) as u32,
        server_time, lease_until, auto_attempts: 1, auto_attempts_limit: 3,
        question_set: set.clone(), answer_schema: answer_schema(set),
    }
}

fn job_status(run_id: &str) -> JobStatus {
    JobStatus {
        schema_version: JobStatusVersion, run_id: run_id.into(), kind: RunKind::Study, state: RunState::Done,
        waiting_reason: None, not_before: None, progress: CheckpointSummary { bytes: 0 }, result: None,
        attempts: 1, events_cursor: 1, created_at: 0, updated_at: 0,
    }
}

fn pending_with(run: &str, set: &QuestionSet, claimable: bool) -> StudyPending {
    let blocked_reason = if claimable { None } else { Some(xxt_core::contract::v2::BlockedReason::Unsupported) };
    StudyPending {
        schema_version: StudyPendingVersion,
        runs: vec![PendingQuiz {
            run_id: run.into(), task_point_key: "tp-1".into(), question_set: set.clone(), claimable, blocked_reason,
            auto_attempts: 0, auto_attempts_limit: 3, events_cursor: 1,
        }],
        events_cursor: 1,
    }
}

fn empty_pending() -> StudyPending {
    StudyPending { schema_version: StudyPendingVersion, runs: vec![], events_cursor: 1 }
}


struct FakeState {
    pending: StudyPending, claim: Option<Claim>, expected_token: Option<String>, manifest: AssetManifest,
    answer_error: Option<PortError>, answer_status: Option<JobStatus>,
    answer_delay: Duration, pending_delay: Duration, pending_errors: Vec<PortError>,
    queued_claims: Vec<(StudyPending, Claim)>, release_errors: Vec<PortError>, release_attempts: usize,
    blob: Option<Vec<u8>>, blob_put_error: Option<PortError>, blobs: Vec<(String, Vec<u8>)>,
    trust_local: bool, calls: Vec<(&'static str, Value)>, claim_requests: Vec<Value>,
    released: Vec<(String, String)>, submitted: Option<(String, String, AnswerSet)>,
}

struct FakePort { state: Arc<Mutex<FakeState>> }

impl FakePort {
    fn new(state: Arc<Mutex<FakeState>>) -> Self { Self { state } }
}

fn advance_queue(g: &mut FakeState) {
    if !g.queued_claims.is_empty() {
        let (pending, claim) = g.queued_claims.remove(0);
        g.expected_token = Some(claim.claim_token.clone());
        g.pending = pending;
        g.claim = Some(claim);
    }
}

impl CommandPort for FakePort {
    fn trusts_local_asset_paths(&self) -> bool { self.state.lock().unwrap().trust_local }

    fn invoke(&mut self, command: &'static str, args: Value) -> PortFuture<'_, Result<Value, PortError>> {
        let state = Arc::clone(&self.state);
        Box::pin(async move {
            if command == "study.pending" {
                let (pending, delay, err) = {
                    let mut g = state.lock().unwrap();
                    g.calls.push((command, args.clone()));
                    let err = if g.pending_errors.is_empty() { None } else { Some(g.pending_errors.remove(0)) };
                    (g.pending.clone(), g.pending_delay, err)
                };
                if let Some(err) = err { return Err(err); }
                if !delay.is_zero() { tokio::time::sleep(delay).await; }
                return Ok(serde_json::to_value(&pending).unwrap());
            }
            if command == "study.answer" {
                let (delay, status_override, run, token, answers) = {
                    let mut g = state.lock().unwrap();
                    g.calls.push((command, args.clone()));
                    if let Some(err) = &g.answer_error { return Err(err.clone()); }
                    let field = |key: &str| args.get(key).and_then(Value::as_str).unwrap_or("").to_string();
                    let answers = serde_json::from_value::<AnswerSet>(args.get("answers").cloned().unwrap_or(Value::Null))
                        .map_err(|_| PortError::new("ValidationFailed", "bad answers payload"))?;
                    (g.answer_delay, g.answer_status.clone(), field("run"), field("claim_token"), answers)
                };
                let status = status_override.unwrap_or_else(|| job_status(&run));
                if !delay.is_zero() { tokio::time::sleep(delay).await; }
                let mut g = state.lock().unwrap();
                g.submitted = Some((run, token, answers));
                if status.state == RunState::Done { advance_queue(&mut g); }
                return Ok(serde_json::to_value(status).unwrap());
            }
            let mut g = state.lock().unwrap();
            g.calls.push((command, args.clone()));
            match command {
                "study.claim" => {
                    let Some(release) = args.get("release").and_then(Value::as_str) else {
                        g.claim_requests.push(args.clone());
                        let claim = g.claim.take();
                        return Ok(serde_json::to_value(AgentClaim {
                            schema_version: AgentClaimVersion, claim, events_cursor: 1,
                        }).unwrap());
                    };
                    let run = args.get("run").and_then(Value::as_str).unwrap_or("").to_string();
                    g.release_attempts += 1;
                    if !g.release_errors.is_empty() { return Err(g.release_errors.remove(0)); }
                    g.released.push((run, release.to_string()));
                    if g.expected_token.as_deref() != Some(release) {
                        return Err(PortError::new("ClaimExpired", "token mismatch"));
                    }
                    advance_queue(&mut g);
                    Ok(serde_json::to_value(AgentClaim {
                        schema_version: AgentClaimVersion, claim: None, events_cursor: 1,
                    }).unwrap())
                }
                "study.files" => Ok(serde_json::to_value(&g.manifest).unwrap()),
                _ => Err(PortError::new("UnknownCommand", command)),
            }
        })
    }

    fn fetch_blob(&mut self, sha256: String) -> PortFuture<'_, Result<Vec<u8>, PortError>> {
        let state = Arc::clone(&self.state);
        Box::pin(async move {
            let Some(bytes) = state.lock().unwrap().blob.clone() else {
                return Err(PortError::new("Unsupported", "blob disabled"));
            };
            if sha256_hex(&bytes) != sha256 {
                return Err(PortError::new("BlobDigestMismatch", "blob digest mismatch"));
            }
            Ok(bytes)
        })
    }

    fn put_blob(&mut self, sha256: String, bytes: Vec<u8>) -> PortFuture<'_, Result<(), PortError>> {
        let state = Arc::clone(&self.state);
        Box::pin(async move {
            let mut guard = state.lock().unwrap();
            if let Some(err) = guard.blob_put_error.clone() { return Err(err); }
            if sha256_hex(&bytes) != sha256 {
                return Err(PortError::new("BlobDigestMismatch", "blob digest mismatch"));
            }
            guard.blobs.push((sha256, bytes));
            Ok(())
        })
    }
}

fn make_state(pending: StudyPending, claim: Option<Claim>, manifest: AssetManifest) -> Arc<Mutex<FakeState>> {
    let expected_token = claim.as_ref().map(|claim| claim.claim_token.clone());
    Arc::new(Mutex::new(FakeState {
        pending, claim, expected_token, manifest, answer_error: None, answer_status: None,
        answer_delay: Duration::ZERO, pending_delay: Duration::ZERO, pending_errors: vec![],
        queued_claims: vec![], release_errors: vec![], release_attempts: 0, blob: None,
        blob_put_error: None, blobs: vec![], trust_local: true, calls: vec![], claim_requests: vec![],
        released: vec![], submitted: None,
    }))
}


/// 并行测试进程共享 `assets/<profile>` 与 `agent/<profile>`，按进程号错开 profile。
fn test_profile(base: i64) -> i64 { base + (i64::from(std::process::id()) + 1) * 100_000 }

fn test_run_id(base: &str) -> &'static str {
    use std::sync::OnceLock;
    static SALT: OnceLock<String> = OnceLock::new();
    let salt = SALT.get_or_init(|| {
        let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0);
        format!("p{}-{nanos:x}", std::process::id())
    });
    Box::leak(format!("{base}-{salt}").into_boxed_str())
}

fn command_options(profile_id: i64, argv: Vec<String>) -> AgentOptions {
    let mut options = AgentOptions::new(AgentDriver::Command, format!("test-{profile_id}"), profile_id);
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
    TempRoot::new().root().join("agent").join(profile_id.to_string()).join(run_id)
}

fn assert_cleaned(profile_id: i64, run_id: &str) {
    let path = workspace_run_dir(profile_id, run_id);
    assert!(!path.exists(), "工作区/run 目录应被清理：{}", path.display());
}

const CALLS_PENDING: &[&str] = &["study.pending"];
const CALLS_FILES_RELEASE: &[&str] = &["study.pending", "study.claim", "study.files", "study.claim"];
const CALLS_SUBMIT: &[&str] = &["study.pending", "study.claim", "study.files", "study.answer"];
const CALLS_ANSWER_RELEASE: &[&str] = &["study.pending", "study.claim", "study.files", "study.answer", "study.claim"];

/// 以换行分隔多个 needle：每个 needle 必须出现（`has`）或不得出现（`lacks`）。
trait TextCheck { fn has(&self, lines: &str); fn has_exact(&self, needle: &str); fn lacks(&self, lines: &str); }
impl TextCheck for str {
    fn has(&self, lines: &str) {
        for needle in lines.lines() { assert!(self.contains(needle), "缺少 {needle:?}：{self}"); }
    }
    fn has_exact(&self, needle: &str) { assert!(self.contains(needle), "缺少 {needle:?}：{self}"); }
    fn lacks(&self, lines: &str) {
        for needle in lines.lines() { assert!(!self.contains(needle), "不应出现 {needle:?}：{self}"); }
    }
}

async fn wait_until(mut cond: impl FnMut() -> bool + Send, within: Duration) {
    let started = Instant::now();
    while !cond() {
        assert!(started.elapsed() < within, "等待条件超时");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}
async fn wait_file(path: &Path) { wait_until(|| path.exists(), Duration::from_secs(5)).await; }
async fn wait_call(state: Arc<Mutex<FakeState>>, name: &'static str, within: Duration) {
    wait_until(|| state.lock().unwrap().calls.iter().any(|(call, _)| *call == name), within).await;
}

/// 一个已认领任务的公共夹具：临时目录、测试驱动、唯一 profile/run/token 与默认 claim。
struct Fixture {
    dir: Arc<TestDir>, helper: PathBuf, profile_id: i64, run_id: &'static str, token: String,
    set: QuestionSet, state: Arc<Mutex<FakeState>>,
}

impl Fixture {
    fn new(tag: &str, base: i64) -> Self {
        let dir = Arc::new(TestDir::new(tag));
        let helper = helper_exe(&dir);
        Self::in_dir(dir, helper, tag, base)
    }

    fn in_dir(dir: Arc<TestDir>, helper: PathBuf, tag: &str, base: i64) -> Self {
        let run_id = test_run_id(tag);
        let token = format!("claim-token-{tag}");
        let profile_id = test_profile(base);
        let set = question_set();
        let claim = make_claim(run_id, &token, &set, 1_000, 1_600);
        let state = make_state(pending_with(run_id, &set, true), Some(claim), empty_manifest());
        Self { dir, helper, profile_id, run_id, token, set, state }
    }

    fn audio(tag: &str, base: i64) -> Self { Self::new(tag, base).with_question_set(audio_question_set()) }
    fn in_dir_audio(dir: Arc<TestDir>, helper: PathBuf, tag: &str, base: i64) -> Self {
        Self::in_dir(dir, helper, tag, base).with_question_set(audio_question_set())
    }

    fn with_question_set(mut self, set: QuestionSet) -> Self {
        self.set = set;
        let claim = make_claim(self.run_id, &self.token, &self.set, 1_000, 1_600);
        self.reset_claim(claim);
        self
    }

    fn claim(&self, server_time: i64, lease_until: i64) -> Claim {
        make_claim(self.run_id, &self.token, &self.set, server_time, lease_until)
    }
    fn reset_claim(&mut self, claim: Claim) {
        self.state = make_state(pending_with(self.run_id, &self.set, true), Some(claim), empty_manifest());
    }
    fn set_manifest(&self, manifest: AssetManifest) { self.state.lock().unwrap().manifest = manifest; }
    fn st(&self) -> std::sync::MutexGuard<'_, FakeState> { self.state.lock().unwrap() }
    fn valid_answers(&self) -> PathBuf { write_answers_file(&self.dir, "answers.json", &valid_answer_set()) }
    fn dump(&self, name: &str) -> PathBuf { self.dir.path().join(name) }
    fn dump_path(&self) -> PathBuf { self.dump("dump.txt") }

    fn argv(&self, mode: &str, args: &[String]) -> Vec<String> {
        let mut argv = vec![path_str(&self.helper), mode.into(), "{workspace}".into()];
        argv.extend(args.iter().cloned());
        argv
    }

    fn solve_argv(&self, answers: &Path, dump: &Path, prompt_copy: Option<&Path>) -> Vec<String> {
        let mut argv = vec![path_str(&self.helper), "solve".into(), "{workspace}".into(), path_str(answers), path_str(dump)];
        if let Some(path) = prompt_copy { argv.push(path_str(path)); }
        argv
    }

    fn options(&self, argv: Vec<String>) -> AgentOptions { command_options(self.profile_id, argv) }
    fn solve_with(&self, dump: &Path, prompt_copy: Option<&Path>) -> AgentOptions {
        let answers = self.valid_answers();
        self.options(self.solve_argv(&answers, dump, prompt_copy))
    }
    fn solve_options(&self) -> AgentOptions {
        let dump = self.dump_path();
        self.solve_with(&dump, None)
    }
    fn loop_options(&self, answers: &Path) -> AgentOptions {
        let mut options = AgentOptions::new(AgentDriver::Command, format!("test-{}", self.profile_id), self.profile_id);
        options.command_argv = self.solve_argv(answers, &self.dump_path(), None);
        options
    }
    fn transcribe_options(&self, dump: &Path, prompt_copy: Option<&Path>, transcribe: TranscribeConfig) -> AgentOptions {
        let mut options = self.solve_with(dump, prompt_copy);
        options.transcribe = transcribe;
        options
    }

    async fn run(&self, options: AgentOptions) -> AgentPass {
        run_once(Arc::clone(&self.state), options).await.unwrap().expect("claimed one task")
    }
    async fn run_solve(&self, answers: &Path, dump: &Path) -> AgentPass {
        let options = self.options(self.solve_argv(answers, dump, None));
        self.run(options).await
    }
    async fn run_mode(&self, mode: &str, args: &[String]) -> AgentPass {
        let options = self.options(self.argv(mode, args));
        self.run(options).await
    }
    fn assert_cleaned(&self) { assert_cleaned(self.profile_id, self.run_id); }
    fn assert_released(&self) { assert_released(&self.state, self.run_id, &self.token); }
    fn assert_failed_clean(&self, pass: &AgentPass, code: &str) {
        assert_failed(pass, code);
        self.assert_released();
        self.assert_cleaned();
    }
}

fn assert_calls(state: &Arc<Mutex<FakeState>>, expected: &[&str]) {
    let names: Vec<&str> = state.lock().unwrap().calls.iter().map(|(name, _)| *name).collect();
    assert_eq!(names, expected);
}
fn count_calls(state: &Arc<Mutex<FakeState>>, name: &str) -> usize {
    state.lock().unwrap().calls.iter().filter(|(call, _)| *call == name).count()
}
fn assert_failed(pass: &AgentPass, code: &str) {
    assert_eq!(pass.outcome, AgentOutcome::Failed, "pass: {pass:?}");
    assert_eq!(pass.error_code.as_deref(), Some(code), "pass: {pass:?}");
}
fn assert_released(state: &Arc<Mutex<FakeState>>, run_id: &str, token: &str) {
    let st = state.lock().unwrap();
    assert!(st.submitted.is_none(), "失败不得提交答案");
    assert_eq!(st.released, vec![(run_id.to_string(), token.to_string())]);
}

static ENV_LOCK: Mutex<()> = Mutex::new(());
struct EnvGuard(&'static [&'static str]);
impl Drop for EnvGuard {
    fn drop(&mut self) { for name in self.0 { unsafe { std::env::remove_var(name); } } }
}

type PassSink = Arc<Mutex<Vec<AgentPass>>>;
struct Running {
    passes: PassSink,
    cancel: Option<tokio::sync::oneshot::Sender<()>>,
    task: tokio::task::JoinHandle<Result<(), AgentError>>,
}

fn spawn_runner(options: AgentOptions, state: Arc<Mutex<FakeState>>) -> Running {
    let (cancel_tx, cancel_rx) = tokio::sync::oneshot::channel::<()>();
    let mut running = spawn_runner_with(options, state, async move { let _ = cancel_rx.await; });
    running.cancel = Some(cancel_tx);
    running
}

fn spawn_runner_with<F>(options: AgentOptions, state: Arc<Mutex<FakeState>>, cancel: F) -> Running
where
    F: Future<Output = ()> + Send + 'static,
{
    let passes: PassSink = Arc::new(Mutex::new(Vec::new()));
    let sink = Arc::clone(&passes);
    let port = CommandPortAgent::new(FakePort::new(state));
    let task = tokio::spawn(async move {
        let mut runner = AgentRunner::new(options, port);
        runner.run(cancel, move |pass| sink.lock().unwrap().push(pass)).await
    });
    Running { passes, cancel: None, task }
}

async fn run_once(
    state: Arc<Mutex<FakeState>>,
    options: AgentOptions,
) -> Result<Option<AgentPass>, AgentError> {
    let port = CommandPortAgent::new(FakePort::new(state));
    let mut runner = AgentRunner::new(options, port);
    runner.run_once().await
}

impl Running {
    fn pass_count(&self) -> usize { self.passes.lock().unwrap().len() }
    fn take_passes(&self) -> Vec<AgentPass> { std::mem::take(&mut *self.passes.lock().unwrap()) }
    async fn wait_for(&self, count: usize, within: Duration) -> Duration {
        let started = Instant::now();
        while self.pass_count() < count {
            assert!(started.elapsed() < within, "等待 {count} 个 pass 超时");
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        started.elapsed()
    }
    async fn stop(mut self, within: Duration) -> Vec<AgentPass> {
        if let Some(cancel) = self.cancel.take() { let _ = cancel.send(()); }
        let result = tokio::time::timeout(within, &mut self.task).await.expect("cancel 后 run() 应及时返回").unwrap();
        result.unwrap();
        self.take_passes()
    }
}


fn http_response(status: &str, content_type: &str, body: &[u8]) -> Vec<u8> {
    let head = format!("HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", body.len());
    let mut response = head.into_bytes();
    response.extend_from_slice(body);
    response
}

fn find_bytes(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack.windows(needle.len()).position(|window| window == needle)
}

/// 读到一个完整 HTTP 请求（头 + Content-Length 指定的 body）后返回原始字节。
async fn read_http_request(socket: &mut tokio::net::TcpStream) -> Vec<u8> {
    use tokio::io::AsyncReadExt as _;
    let (mut request, mut need, mut buf) = (Vec::new(), usize::MAX, [0u8; 4096]);
    loop {
        let n = socket.read(&mut buf).await.unwrap_or(0);
        if n == 0 { break; }
        request.extend_from_slice(&buf[..n]);
        if need == usize::MAX
            && let Some(pos) = find_bytes(&request, b"\r\n\r\n") {
                let head = String::from_utf8_lossy(&request[..pos]).to_ascii_lowercase();
                let len = head.lines().find_map(|line| line.strip_prefix("content-length:"))
                    .and_then(|value| value.trim().parse().ok()).unwrap_or(0usize);
                need = pos + 4 + len;
            }
        if request.len() >= need || request.len() > 4 * 1024 * 1024 { break; }
    }
    request
}

enum Reply { Fixed(Vec<u8>), Delayed(Duration, Vec<u8>) }

/// 通用本地 mock HTTP 服务：每个连接读完整请求并记录，按 `Reply` 回应，可选在
/// 回应前等待屏障；`max_active` 记录同时处理的最大连接数。
struct MockHttp {
    addr: String, requests: Arc<Mutex<Vec<Vec<u8>>>>, max_active: Arc<AtomicUsize>,
    handle: tokio::task::JoinHandle<()>,
}

impl MockHttp {
    async fn start(replies: Vec<Reply>, barrier: Option<Arc<tokio::sync::Barrier>>) -> Self {
        use tokio::io::AsyncWriteExt as _;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (requests, max_active, active) = (
            Arc::new(Mutex::new(Vec::new())), Arc::new(AtomicUsize::new(0)), Arc::new(AtomicUsize::new(0)),
        );
        let (req_s, max_s, active_s) = (Arc::clone(&requests), Arc::clone(&max_active), Arc::clone(&active));
        let handle = tokio::spawn(async move {
            let mut tasks = Vec::new();
            for reply in replies {
                let (mut socket, _) = listener.accept().await.unwrap();
                let (requests, max_active, active, barrier) =
                    (Arc::clone(&req_s), Arc::clone(&max_s), Arc::clone(&active_s), barrier.clone());
                tasks.push(tokio::spawn(async move {
                    let request = read_http_request(&mut socket).await;
                    requests.lock().unwrap().push(request);
                    let current = active.fetch_add(1, Ordering::SeqCst) + 1;
                    max_active.fetch_max(current, Ordering::SeqCst);
                    if let Some(barrier) = barrier { barrier.wait().await; }
                    match reply {
                        Reply::Fixed(response) => { let _ = socket.write_all(&response).await; }
                        Reply::Delayed(delay, response) => {
                            tokio::time::sleep(delay).await;
                            let _ = socket.write_all(&response).await;
                        }
                    }
                    let _ = socket.shutdown().await;
                    active.fetch_sub(1, Ordering::SeqCst);
                }));
            }
            for task in tasks { let _ = task.await; }
        });
        Self { addr: format!("http://{addr}"), requests, max_active, handle }
    }

    fn url(&self, path: &str) -> String { format!("{}{path}", self.addr) }
    fn transcription_url(&self) -> String { self.url("/v1/audio/transcriptions") }
    fn body(&self) -> String {
        String::from_utf8_lossy(&self.requests.lock().unwrap()[0]).into_owned()
    }
    async fn finish(self) { let _ = tokio::time::timeout(Duration::from_secs(2), self.handle).await; }
    fn abort(self) { self.handle.abort(); }
}

fn manifest_asset(id: &str, qid: Option<&str>, role: AssetRole, bytes: &[u8], filename: &str, mime: &str, path: Option<String>) -> ManifestAsset {
    ManifestAsset {
        id: id.into(), qid: qid.map(str::to_string), child_id: None, material_id: None, role, option_key: None,
        source: ManifestSource::DirectUrl, status: AssetStatus::Materialized,
        filename: Some(filename.into()), mime: Some(mime.into()), bytes: Some(bytes.len() as u64),
        sha256: Some(sha256_hex(bytes)), path, error: None,
    }
}

fn test_asset(id: &str, bytes: &[u8], path: Option<String>) -> ManifestAsset {
    manifest_asset(id, Some("q-choice"), AssetRole::StemImage, bytes, "secret-original-name.png", "image/png", path)
}

fn audio_question_set() -> QuestionSet {
    let mut set = question_set();
    set.questions[0].assets = vec![QuestionAsset {
        id: "a1".into(), role: AssetRole::Audio, qid: "q-choice".into(), child_id: None, option_key: None,
    }];
    set
}

fn audio_asset(id: &str, qid: Option<&str>, bytes: &[u8], mime: &str, filename: &str, path: Option<String>) -> ManifestAsset {
    manifest_asset(id, qid, AssetRole::Audio, bytes, filename, mime, path)
}

/// 在 TempRoot/assets/<profile> 写一份本机资产文件，绕开单 blob 的假端口限制。
fn local_audio_asset(profile_id: i64, id: &str, qid: Option<&str>, bytes: &[u8], filename: &str) -> ManifestAsset {
    let sha = sha256_hex(bytes);
    let path = TempRoot::new().asset_path(Some(profile_id), &sha, "mp3").unwrap();
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(&path, bytes).unwrap();
    audio_asset(id, qid, bytes, "audio/mpeg", filename, Some(path.to_string_lossy().to_string()))
}

fn audio_manifest(fx: &Fixture, assets: &[(&str, Option<&str>, &[u8], &str)]) -> AssetManifest {
    let assets = assets.iter().map(|(id, qid, bytes, name)| local_audio_asset(fx.profile_id, id, *qid, bytes, name)).collect();
    manifest_of(assets)
}

fn audio1(fx: &Fixture, bytes: &[u8], name: &str) -> AssetManifest { audio_manifest(fx, &[("a1", Some("q-choice"), bytes, name)]) }

fn command_transcribe(argv: Vec<String>, timeout_ms: u64, max_output_bytes: u64) -> TranscribeConfig {
    TranscribeConfig {
        provider: TranscribeProvider::Command, url: String::new(), model: String::new(), language: None,
        timeout_ms, max_output_bytes, api_key_env: None, api_key_file: None, argv,
    }
}

fn command_transcribe_config(helper: &Path, dump: &Path) -> TranscribeConfig {
    let argv = vec![path_str(helper), "transcribe".into(), "{audio}".into(), path_str(dump), "{workspace}".into()];
    command_transcribe(argv, 5_000, 1024)
}

fn command_transcribe_mode(helper: &Path, mode: &str, timeout_ms: u64, max_output_bytes: u64) -> TranscribeConfig {
    command_transcribe(vec![path_str(helper), mode.into(), "{audio}".into()], timeout_ms, max_output_bytes)
}

fn http_transcribe_config(url: &str, key_file: Option<&Path>, timeout_ms: u64, max_output_bytes: u64) -> TranscribeConfig {
    TranscribeConfig {
        provider: TranscribeProvider::Http, url: url.into(), model: "whisper-test".into(), language: Some("zh".into()),
        timeout_ms, max_output_bytes, api_key_env: None, api_key_file: key_file.map(Path::to_path_buf), argv: vec![],
    }
}

fn artifact_answer_set(artifact_path: &Path) -> AnswerSet {
    let mut set = valid_answer_set();
    let AnswerResponse::Text(text) = &mut set.answers[2].response else { panic!("fixture 第三题应为文本题"); };
    text.artifacts = Some(vec![Artifact {
        kind: ArtifactKind::Image, path: artifact_path.to_string_lossy().into_owned(),
        filename: Some("agent.png".into()), mime: "image/png".into(), sha256: None,
    }]);
    set
}

fn open_answers_exclusive(path: &Path) -> fs::File {
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt as _;
        fs::OpenOptions::new().read(true).share_mode(0).open(path).unwrap()
    }
    #[cfg(not(windows))]
    { fs::File::open(path).unwrap() }
}

#[tokio::test]
async fn success_submits_answer_emits_clean_pass_and_cleans_workspace() {
    let fx = Fixture::new("run-success-1", 9101); let dump_path = fx.dump_path(); let asset_bytes = b"PNGDATA";
    let asset_sha = sha256_hex(asset_bytes);
    let asset_source = TempRoot::new().asset_path(Some(fx.profile_id), &asset_sha, "png").unwrap();
    fs::create_dir_all(asset_source.parent().unwrap()).unwrap();
    fs::write(&asset_source, asset_bytes).unwrap();
    let asset = test_asset("objectid-secret-asset-1", asset_bytes, Some(path_str(&asset_source)));
    fx.set_manifest(manifest_of(vec![asset])); let pass = fx.run(fx.solve_options()).await;
    assert_eq!(pass.schema_version, AGENT_PASS_VERSION); assert_eq!(pass.profile_id, fx.profile_id);
    assert_eq!(pass.run_id, fx.run_id); assert_eq!(pass.outcome, AgentOutcome::Submitted, "pass: {pass:?}");
    assert_eq!(pass.error_code, None); let line = pass.to_ndjson_line(); assert!(line.ends_with('\n'));
    let parsed: Value = serde_json::from_str(line.trim()).unwrap();
    let mut keys: Vec<&str> = parsed.as_object().unwrap().keys().map(String::as_str).collect();
    keys.sort_unstable(); assert_eq!(keys.join(","), "error_code,outcome,profile_id,run_id,schema_version");
    assert_eq!(parsed["schema_version"], json!(AGENT_PASS_VERSION)); assert!(parsed["error_code"].is_null());
    line.lacks(&fx.token);
    line.lacks("这是纯文本答案\nclaim_token\nquestion_set");
    {
        let st = fx.st(); let names: Vec<&str> = st.calls.iter().map(|(name, _)| *name).collect();
        assert_eq!(names, CALLS_SUBMIT); assert_eq!(st.claim_requests.len(), 1);
        assert_eq!(st.claim_requests[0]["lease"], json!(600)); assert!(st.claim_requests[0].get("run").is_none());
        assert!(st.released.is_empty());
        let expected = (fx.run_id.to_string(), fx.token.clone(), valid_answer_set());
        assert_eq!(st.submitted.as_ref(), Some(&expected));
    }
    let dump = fs::read_to_string(&dump_path).unwrap(); let asset_rel = format!("assets/{asset_sha}.png");
    let asset_file = format!("FILE {asset_rel}");
    dump.has("FILE task.json\nFILE question-set.json\nFILE answer.schema.json");
    dump.has("FILE prompt.md\nxxt.agent-task/v1\nARGV\nasset-1");
    dump.has(&asset_file);
    dump.has(&asset_rel);
    dump.lacks("claim_token\nobjectid\nobjectid-secret-asset-1");
    dump.lacks(&fx.token);
    dump.lacks("secret-original-name.png\n{workspace}");
    #[cfg(unix)] dump.has("DIRMODE 700"); fx.assert_cleaned();
}

#[tokio::test]
async fn validation_and_driver_failures_release_claim_and_clean_workspace() {
    let dir = Arc::new(TestDir::new("validation-failures")); let helper = helper_exe(&dir);
    let fx = Fixture::in_dir(Arc::clone(&dir), helper.clone(), "run-invalid-1", 9102);
    let invalid = write_answers_file(&dir, "invalid.json", &html_answer_set()); let dump = fx.dump_path();
    let pass = fx.run_solve(&invalid, &dump).await; fx.assert_failed_clean(&pass, "ValidationFailed");
    assert_calls(&fx.state, CALLS_FILES_RELEASE);
    let valid = write_answers_file(&dir, "valid.json", &valid_answer_set());
    for (offset, mode) in ["symlink", "extra", "attachment", "oversize"].into_iter().enumerate() {
        let tag = format!("run-reject-{mode}");
        let fx = Fixture::in_dir(Arc::clone(&dir), helper.clone(), &tag, 9110 + offset as i64);
        let pass = fx.run_mode(mode, &[path_str(&valid)]).await; fx.assert_failed_clean(&pass, "ValidationFailed");
    }
    let fx = Fixture::in_dir(Arc::clone(&dir), helper, "run-nonzero-1", 9140); let unused = fx.dump("unused");
    let pass = fx.run_mode("nonzero", &[path_str(&unused)]).await; fx.assert_failed_clean(&pass, "DriverFailed");
}

#[tokio::test]
async fn timeout_kills_process_tree_releases_claim_and_cleans_workspace() {
    let mut fx = Fixture::new("run-timeout-1", 9120); let claim = fx.claim(1_000, 1_032); fx.reset_claim(claim);
    let started = fx.dump("started.txt"); let grandchild = fx.dump("grandchild-alive.txt");
    let options = fx.options(fx.argv("timeout", &[path_str(&started), path_str(&grandchild)]));
    let began = Instant::now(); let pass = fx.run(options).await; let elapsed = began.elapsed();
    assert!(elapsed >= Duration::from_millis(1_500), "应等待到截止时间：{elapsed:?}");
    assert!(started.exists(), "测试驱动应已启动"); fx.assert_failed_clean(&pass, "Timeout");
    tokio::time::sleep(Duration::from_millis(2_800)).await;
    assert!(!grandchild.exists(), "超时后子进程/孙进程必须被杀掉");
}

#[tokio::test]
#[allow(clippy::await_holding_lock)]
async fn env_whitelist_hides_parent_secrets_and_passes_listed_vars() {
    let _env_lock = ENV_LOCK.lock().unwrap(); let fx = Fixture::new("run-env-1", 9130);
    let _guard = EnvGuard(&["AGENT_TEST_ALLOWED", "AGENT_TEST_BLOCKED", "XXT_PARENT_SECRET", "CHAOXING_COOKIE"]);
    unsafe { std::env::set_var("AGENT_TEST_ALLOWED", "allowed-value"); }
    unsafe { std::env::set_var("AGENT_TEST_BLOCKED", "blocked-value"); }
    unsafe { std::env::set_var("XXT_PARENT_SECRET", "xxt-secret-value"); }
    unsafe { std::env::set_var("CHAOXING_COOKIE", "chaoxing-cookie-value"); } let dump_path = fx.dump("env-dump.txt");
    let mut options = fx.solve_with(&dump_path, None);
    options.pass_env = vec!["AGENT_TEST_ALLOWED".to_string()]; let pass = fx.run(options).await;
    assert_eq!(pass.outcome, AgentOutcome::Submitted); let dump = fs::read_to_string(&dump_path).unwrap();
    dump.has("ENV AGENT_TEST_ALLOWED=allowed-value\nENV PATH=");
    dump.lacks("ENV AGENT_TEST_BLOCKED=\nXXT_PARENT_SECRET\nCHAOXING_COOKIE");
    dump.lacks("blocked-value\nxxt-secret-value\nchaoxing-cookie-value");
    dump.lacks(&fx.token); fx.assert_cleaned();
}

#[tokio::test]
async fn once_without_claimable_task_exits_without_claim() {
    let dir = TestDir::new("once"); let helper = helper_exe(&dir);
    let argv = vec![path_str(&helper), "nonzero".into(), "{workspace}".into()];
    let state = make_state(empty_pending(), None, empty_manifest());
    assert!(run_once(Arc::clone(&state), command_options(9150, argv.clone())).await.unwrap().is_none());
    assert_calls(&state, CALLS_PENDING); assert!(state.lock().unwrap().claim_requests.is_empty());
    let set = question_set(); let run_id = test_run_id("run-blocked-1");
    let claim = make_claim(run_id, "token-blocked", &set, 1_000, 1_600);
    let state = make_state(pending_with(run_id, &set, false), Some(claim), empty_manifest());
    assert!(run_once(Arc::clone(&state), command_options(9151, argv)).await.unwrap().is_none());
    assert_calls(&state, CALLS_PENDING);
}

#[tokio::test]
async fn missing_pi_and_codex_report_config_error_before_claiming() {
    let dir = TestDir::new("missing-drivers"); let state = make_state(empty_pending(), None, empty_manifest());
    for (offset, (driver, needle)) in [(AgentDriver::Pi, "pi"), (AgentDriver::Codex, "codex")].into_iter().enumerate() {
        let profile_id = 9160 + offset as i64;
        let mut options = AgentOptions::new(driver, format!("test-{needle}"), profile_id);
        options.once = true;
        options.driver_path = Some(dir.path().join(format!("missing-{needle}-binary")));
        let err = run_once(Arc::clone(&state), options).await.unwrap_err();
        assert!(matches!(&err, AgentError::Config(message) if message.contains(needle)), "{err}");
        assert_eq!(err.error_code(), "ConfigInvalid");
    }
    assert!(state.lock().unwrap().calls.is_empty(), "driver 不可用时不得发起 study 调用");
}

#[tokio::test]
async fn answer_port_failure_releases_and_reports_port_code() {
    let fx = Fixture::new("run-answer-fail-1", 9170); fx.st().answer_error = Some(PortError::new("Conflict", "busy"));
    let pass = fx.run(fx.solve_options()).await; fx.assert_failed_clean(&pass, "Conflict");
    assert_calls(&fx.state, CALLS_ANSWER_RELEASE);
}

#[tokio::test]
async fn local_asset_path_must_stay_in_temp_assets_and_match_bytes_digest() {
    let dir = Arc::new(TestDir::new("asset-local")); let helper = helper_exe(&dir); let asset_bytes = b"ASSET-DATA-1";
    let external = dir.path().join("outside.png");
    fs::write(&external, asset_bytes).unwrap(); let mut big = test_asset("objectid-asset-big", asset_bytes, None);
    big.bytes = Some(200 * 1024 * 1024 + 1); let cases = [
        ("escape", test_asset("objectid-asset-escape", asset_bytes, Some(path_str(&external)))),
        ("over-limit", big),
    ];
    for (offset, (tag, asset)) in cases.into_iter().enumerate() {
        let name = format!("run-asset-{tag}");
        let fx = Fixture::in_dir(Arc::clone(&dir), helper.clone(), &name, 9200 + offset as i64);
        fx.set_manifest(manifest_of(vec![asset])); let pass = fx.run(fx.solve_options()).await;
        fx.assert_failed_clean(&pass, "InputMissing");
    }
    let sha_expected = sha256_hex(asset_bytes);
    let cas_path = TempRoot::new().asset_path(Some(test_profile(9202)), &sha_expected, "png").unwrap();
    fs::create_dir_all(cas_path.parent().unwrap()).unwrap();
    fs::write(&cas_path, b"ASSET-DATA-2").unwrap();
    let mut mismatch = test_asset("objectid-asset-digest", asset_bytes, Some(path_str(&cas_path)));
    mismatch.sha256 = Some(sha_expected); let fx = Fixture::in_dir(Arc::clone(&dir), helper, "run-asset-digest", 9202);
    fx.set_manifest(manifest_of(vec![mismatch])); let pass = fx.run(fx.solve_options()).await;
    fx.assert_failed_clean(&pass, "InputMissing");
}

#[tokio::test]
async fn remote_port_ignores_manifest_path_and_uses_fetch_blob() {
    let fx = Fixture::new("run-asset-remote", 9210); let dump_path = fx.dump_path(); let asset_bytes = b"REMOTE-ASSET";
    let external = fx.dump("outside.bin");
    fs::write(&external, b"WRONG-LOCAL-FILE").unwrap();
    fx.set_manifest(manifest_of(vec![test_asset("objectid-remote", asset_bytes, Some(path_str(&external)))]));
    {
        let mut st = fx.st();
        st.trust_local = false;
        st.blob = Some(asset_bytes.to_vec());
    }
    let pass = fx.run(fx.solve_with(&dump_path, None)).await;
    assert_eq!(pass.outcome, AgentOutcome::Submitted, "pass: {pass:?}");
    let dump = fs::read_to_string(&dump_path).unwrap();
    let asset_file = format!("FILE assets/{}.png", sha256_hex(asset_bytes));
    dump.has(&asset_file);
    dump.lacks("WRONG-LOCAL-FILE\nobjectid-remote"); fx.assert_cleaned();
}

#[tokio::test]
async fn job_status_failed_or_waiting_is_never_reported_as_submitted() {
    let dir = Arc::new(TestDir::new("status")); let helper = helper_exe(&dir); let cases = [
        (RunState::Failed, None, "AnswerFailed"),
        (RunState::Dead, None, "AnswerFailed"),
        (RunState::Waiting, Some(PauseKind::Answer), "AnswerRejected"),
        (RunState::Waiting, Some(PauseKind::Captcha), "Captcha"),
        (RunState::Waiting, None, "AnswerPending"),
    ];
    for (offset, (run_state, waiting_reason, expected_code)) in cases.into_iter().enumerate() {
        let tag = format!("run-status-{}", offset + 1);
        let fx = Fixture::in_dir(Arc::clone(&dir), helper.clone(), &tag, 9220 + offset as i64);
        {
            let mut st = fx.st(); let mut status = job_status(fx.run_id);
            status.state = run_state;
            status.waiting_reason = waiting_reason;
            status.result = Some(json!({ "secret": "题干答案-result-secret" }));
            st.answer_status = Some(status);
        }
        let pass = fx.run(fx.solve_options()).await; assert_failed(&pass, expected_code);
        let line = pass.to_ndjson_line();
        line.lacks("result-secret");
        line.lacks(&fx.token); assert!(fx.st().submitted.is_some(), "answer 应已调用，case {offset}");
        assert_eq!(fx.st().released, vec![(fx.run_id.to_string(), fx.token.clone())]); fx.assert_cleaned();
    }
}

#[tokio::test]
async fn release_failures_are_bounded_and_never_turn_failure_into_success() {
    let dir = Arc::new(TestDir::new("release-failure")); let helper = helper_exe(&dir);
    let valid = write_answers_file(&dir, "valid.json", &valid_answer_set());

    let fx = Fixture::in_dir(Arc::clone(&dir), helper.clone(), "run-release-consumed", 9230); let dump = fx.dump_path();
    {
        let mut st = fx.st(); let mut status = job_status(fx.run_id);
        status.state = RunState::Failed;
        st.answer_status = Some(status);
        st.release_errors = vec![PortError::new("ClaimExpired", "already consumed")];
    }
    let pass = fx.run_solve(&valid, &dump).await; assert_failed(&pass, "AnswerFailed");
    {
        let st = fx.st(); assert!(st.submitted.is_some()); assert!(st.released.is_empty());
        assert_eq!(st.release_attempts, 1, "非 transient 失败不重试");
    }
    fx.assert_cleaned();

    let fx = Fixture::in_dir(Arc::clone(&dir), helper.clone(), "run-release-bounded", 9231); let dump = fx.dump_path();
    let invalid = write_answers_file(&dir, "invalid-bounded.json", &html_answer_set()); fx.st().release_errors = vec![
        PortError::new("Transport", "temporary").retryable(true),
        PortError::new("Transport", "temporary").retryable(true),
        PortError::new("Transport", "temporary").retryable(true),
    ]; let pass = fx.run_solve(&invalid, &dump).await; assert_failed(&pass, "ValidationFailed");
    {
        let st = fx.st(); assert!(st.submitted.is_none()); assert!(st.released.is_empty());
        assert_eq!(st.release_attempts, 3, "初始尝试 + 2 次重试");
    }
    fx.assert_cleaned();

    let fx = Fixture::in_dir(Arc::clone(&dir), helper, "run-release-retry-ok", 9232); let dump = fx.dump_path();
    let invalid = write_answers_file(&dir, "invalid-retry.json", &html_answer_set());
    fx.st().release_errors = vec![PortError::new("Transport", "temporary").retryable(true)];
    let pass = fx.run_solve(&invalid, &dump).await; assert_eq!(pass.outcome, AgentOutcome::Failed);
    {
        let st = fx.st(); assert_eq!(st.release_attempts, 2, "一次失败后重试成功");
        assert_eq!(st.released, vec![(fx.run_id.to_string(), fx.token.clone())]);
    }
    fx.assert_cleaned();
}

#[tokio::test]
async fn lease_bounds_and_30s_margin_are_enforced() {
    let dir = Arc::new(TestDir::new("lease-bounds")); let helper = helper_exe(&dir);
    let marker = dir.path().join("unused-marker"); let cases: Vec<(&str, u32, i64, i64, usize)> = vec![
        ("lease-over-config", 700, 1_000, 1_600, 0),
        ("span-over-config", 600, 1_000, 100_000, 0),
        ("lease-zero", 0, 1_000, 1_600, 0),
        ("until-not-after-server", 600, 1_000, 1_000, 0),
        ("exact-30", 30, 1_000, 1_030, 0),
        ("exact-31-accepted", 31, 1_000, 1_031, 1),
    ];
    for (offset, (tag, lease, server_time, lease_until, expected_driver)) in cases.into_iter().enumerate() {
        let name = format!("run-lease-{tag}");
        let mut fx = Fixture::in_dir(Arc::clone(&dir), helper.clone(), &name, 9240 + offset as i64);
        let mut claim = fx.claim(server_time, lease_until);
        claim.lease = lease; fx.reset_claim(claim); let pass = fx.run_mode("nonzero", &[path_str(&marker)]).await;
        assert_failed(&pass, if expected_driver == 1 { "DriverFailed" } else { "ClaimExpired" });
        {
            let st = fx.st(); assert!(st.submitted.is_none(), "case {tag}");
            assert_eq!(st.released, vec![(fx.run_id.to_string(), fx.token.clone())], "case {tag}");
            let files = st.calls.iter().filter(|(name, _)| *name == "study.files").count();
            assert_eq!(files, expected_driver, "case {tag}");
        }
        fx.assert_cleaned();
    }
}

#[tokio::test]
async fn cancel_during_pending_stops_without_claiming() {
    let fx = Fixture::new("run-cancel-pending", 9250);
    {
        let mut st = fx.st();
        st.pending = empty_pending();
        st.claim = None;
        st.expected_token = None;
        st.pending_delay = Duration::from_secs(5);
    }
    let options = fx.options(fx.argv("nonzero", &[]));
    let running = spawn_runner_with(options, Arc::clone(&fx.state), async {
        tokio::time::sleep(Duration::from_millis(80)).await;
    }); let began = Instant::now(); let passes = running.stop(Duration::from_secs(3)).await;
    assert!(began.elapsed() < Duration::from_secs(2)); assert!(passes.is_empty());
    assert_calls(&fx.state, CALLS_PENDING);
}

#[tokio::test]
async fn cancel_during_answer_releases_claim_and_cleans_workspace() {
    let fx = Fixture::new("run-cancel-answer", 9260); fx.st().answer_delay = Duration::from_secs(5);
    let cancel_state = Arc::clone(&fx.state);
    let cancel = async move { wait_call(cancel_state, "study.answer", Duration::from_secs(4)).await; };
    let running = spawn_runner_with(fx.solve_options(), Arc::clone(&fx.state), cancel); let began = Instant::now();
    let passes = running.stop(Duration::from_secs(8)).await; assert!(began.elapsed() < Duration::from_secs(4));
    assert_eq!(passes.len(), 1); fx.assert_failed_clean(&passes[0], "Cancelled");
}

#[tokio::test]
async fn cancel_during_driver_releases_claim_and_cleans_workspace() {
    let fx = Fixture::new("run-cancel-driver", 9270); let started = fx.dump("started.txt");
    let grandchild = fx.dump("grandchild-alive.txt");
    let options = fx.options(fx.argv("timeout", &[path_str(&started), path_str(&grandchild)]));
    let marker = started.clone(); let cancel = async move { wait_file(&marker).await; };
    let running = spawn_runner_with(options, Arc::clone(&fx.state), cancel); let began = Instant::now();
    let passes = running.stop(Duration::from_secs(8)).await; assert!(began.elapsed() < Duration::from_secs(4));
    assert!(started.exists(), "驱动应已启动"); assert_eq!(passes.len(), 1);
    fx.assert_failed_clean(&passes[0], "Cancelled");
}

#[tokio::test]
async fn command_driver_path_override_uses_absolute_path_without_duplicate_argv0() {
    let fx = Fixture::new("run-command-path", 9290); let dump_path = fx.dump_path();
    let relative = relative_to_current_dir(&fx.helper);
    assert!(relative.is_relative(), "应构造相对 driver_path：{relative:?}");
    let mut options = fx.solve_with(&dump_path, None);
    options.driver_path = Some(relative); let pass = fx.run(options).await;
    assert_eq!(pass.outcome, AgentOutcome::Submitted, "pass: {pass:?}");
    let dump = fs::read_to_string(&dump_path).unwrap();
    let argv_line = dump.lines().find(|line| line.starts_with("ARGV ")).expect("helper 应写入 ARGV");
    let argv: Vec<&str> = argv_line.trim_start_matches("ARGV ").split('|').collect();
    assert!(argv.len() >= 5, "argv: {argv:?}"); assert!(argv[0].to_ascii_lowercase().contains("helper"));
    assert_eq!(argv[1], "solve"); assert!(!argv[1..].iter().any(|arg| arg.to_ascii_lowercase().contains("helper")),
        "driver_path 覆盖时不得把模板 argv[0] 再当作参数：{argv:?}");
    assert!(argv[2].contains(fx.run_id), "workspace 占位符应展开：{argv:?}");
    assert!(!argv.iter().any(|arg| arg.contains("{workspace}"))); fx.assert_cleaned();
}

#[tokio::test]
async fn remote_http_port_strips_paths_sanitizes_errors_and_bounds_responses() {
    let manifest = manifest_of(vec![test_asset("objectid-remote-http", b"REMOTE", Some("/etc/passwd".to_string()))]);
    let body = serde_json::to_vec(&manifest).unwrap();
    let server = MockHttp::start(vec![Reply::Fixed(http_response("200 OK", "application/json", &body))], None).await;
    let mut agent = CommandPortAgent::new(RemoteHttpPort::new(server.url(""), "api-key-secret", None).unwrap());
    let parsed = AgentPort::files(&mut agent, "run-1".to_string()).await.unwrap();
    assert!(parsed.assets[0].path.is_none(), "远程 manifest 的 path 必须剥离"); server.finish().await;

    let error_body = serde_json::to_vec(&json!({
        "schema_version": "xxt.error/v1", "ok": false,
        "error": { "code": "Conflict", "message": "objectid=SECRET-OBJ cookie=SESSION-123 https://example.test/quiz?token=SECRET-TOKEN", "retryable": true }
    })).unwrap();
    let server = MockHttp::start(vec![Reply::Fixed(http_response("409 Conflict", "application/json", &error_body))], None).await;
    let mut port = RemoteHttpPort::new(server.url(""), "api-key-secret", None).unwrap();
    assert!(!format!("{port:?}").contains("api-key-secret"), "Debug 必须打码 API key");
    let err = CommandPort::invoke(&mut port, "study.pending", json!({})).await.unwrap_err();
    assert_eq!(err.code, "Conflict"); assert!(err.retryable);
    err.message.lacks("SECRET-OBJ\nSESSION-123\nSECRET-TOKEN");
    let wrapped = AgentError::Port { command: "study.pending".to_string(), error: err };
    wrapped.to_string().lacks("SECRET-OBJ\nSESSION-123\nSECRET-TOKEN"); server.finish().await;

    let oversized = b"HTTP/1.1 200 OK\r\nContent-Length: 16777217\r\nConnection: close\r\n\r\n".to_vec();
    let server = MockHttp::start(vec![Reply::Fixed(oversized)], None).await;
    let mut port = RemoteHttpPort::new(server.url(""), "api-key-secret", None).unwrap();
    let err = CommandPort::invoke(&mut port, "study.pending", json!({})).await.unwrap_err();
    assert_eq!(err.code, "PayloadTooLarge", "err={err:?}"); server.finish().await;

    let oversized_blob = b"HTTP/1.1 200 OK\r\nContent-Length: 209715201\r\nConnection: close\r\n\r\n".to_vec();
    let server = MockHttp::start(vec![Reply::Fixed(oversized_blob)], None).await;
    let mut port = RemoteHttpPort::new(server.url(""), "api-key-secret", None).unwrap();
    let err = CommandPort::fetch_blob(&mut port, "0".repeat(64)).await.unwrap_err();
    assert_eq!(err.code, "BlobTooLarge"); server.finish().await;
}

#[tokio::test]
async fn explicit_cleanup_retries_while_workspace_file_is_held_open() {
    let fx = Fixture::new("run-cleanup-retry", 9310); let answers = fx.valid_answers();
    let started = fx.dump("answers-written.txt"); let release = fx.dump("release-driver.txt");
    let options = fx.options(fx.argv("hold", &[path_str(&answers), path_str(&started), path_str(&release)]));
    let task_state = Arc::clone(&fx.state); let task = tokio::spawn(async move { run_once(task_state, options).await });
    wait_file(&started).await; let run_dir = workspace_run_dir(fx.profile_id, fx.run_id);
    let attempt_dir = fs::read_dir(&run_dir).unwrap().filter_map(|entry| entry.ok().map(|entry| entry.path()))
        .find(|path| path.is_dir()).expect("应存在 attempt 工作区");
    let held = open_answers_exclusive(&attempt_dir.join("out").join("answers.json"));
    fs::write(&release, b"release").unwrap();
    std::thread::sleep(Duration::from_millis(180)); drop(held);
    let pass = tokio::time::timeout(Duration::from_secs(6), task).await.expect("清理重试应在预算内完成")
        .unwrap().unwrap().expect("claimed one task");
    assert_eq!(pass.outcome, AgentOutcome::Submitted, "pass: {pass:?}"); fx.assert_cleaned();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn repeated_concurrent_runs_leave_no_workspace_behind() {
    let dir = Arc::new(TestDir::new("stress")); let helper = helper_exe(&dir);
    let valid_path = write_answers_file(&dir, "valid.json", &valid_answer_set());
    let invalid_path = write_answers_file(&dir, "invalid.json", &html_answer_set()); let set = question_set();
    for round in 0..2u32 {
        let mut tasks = Vec::new();
        for index in 0..8u32 {
            let profile_id = test_profile(9400 + i64::from(round) * 20 + i64::from(index));
            let base_id = format!("run-stress-{round}-{index}"); let run_id = test_run_id(&base_id);
            let token = format!("claim-token-stress-{round}-{index}"); let mode = index % 4;
            let claim = make_claim(run_id, &token, &set, 1_000, if mode == 3 { 1_032 } else { 1_600 });
            let state = make_state(pending_with(run_id, &set, true), Some(claim), empty_manifest());
            if mode == 2 {
                let mut status = job_status(run_id);
                status.state = RunState::Failed;
                state.lock().unwrap().answer_status = Some(status);
            }
            let mut argv = vec![path_str(&helper), if mode == 3 { "timeout" } else { "solve" }.to_string(), "{workspace}".to_string()];
            match mode {
                3 => {
                    argv.push(path_str(&dir.path().join(format!("started-{round}-{index}"))));
                    argv.push(path_str(&dir.path().join(format!("grand-{round}-{index}"))));
                }
                1 => argv.push(path_str(&invalid_path)),
                _ => argv.push(path_str(&valid_path)),
            }
            let options = command_options(profile_id, argv);
            tasks.push(tokio::spawn(async move {
                let result = run_once(state, options).await;
                (profile_id, run_id, mode, result)
            }));
        }
        for task in tasks {
            let (profile_id, run_id, mode, result) = task.await.expect("task join");
            let pass = tokio::time::timeout(Duration::from_secs(10), async { result }).await.expect("run_once 应返回")
                .unwrap().expect("claimed one task");
            match mode {
                0 => { assert_eq!(pass.outcome, AgentOutcome::Submitted, "pass: {pass:?}"); assert_eq!(pass.error_code, None); }
                1 => assert_failed(&pass, "ValidationFailed"),
                2 => assert_failed(&pass, "AnswerFailed"),
                _ => assert_failed(&pass, "Timeout"),
            }
            assert!(!workspace_run_dir(profile_id, run_id).exists(), "run_once 返回后工作区必须立即消失：mode {mode} run {run_id}");
        }
    }
}

#[tokio::test]
#[allow(clippy::await_holding_lock)]
async fn env_whitelist_repeated_runs_clean_workspace_immediately() {
    let _env_lock = ENV_LOCK.lock().unwrap(); let dir = Arc::new(TestDir::new("env-stress"));
    let helper = helper_exe(&dir); let _guard = EnvGuard(&["AGENT_TEST_REPEAT"]);
    unsafe { std::env::set_var("AGENT_TEST_REPEAT", "repeat-value"); }
    let answers = write_answers_file(&dir, "answers.json", &valid_answer_set());
    for index in 0..6u32 {
        let tag = format!("run-env-repeat-{index}");
        let fx = Fixture::in_dir(Arc::clone(&dir), helper.clone(), &tag, 9500 + i64::from(index));
        let dump_path = fx.dump(&format!("env-repeat-{index}.txt"));
        let mut options = fx.options(fx.solve_argv(&answers, &dump_path, None));
        options.pass_env = vec!["AGENT_TEST_REPEAT".to_string()]; let pass = fx.run(options).await;
        assert_eq!(pass.outcome, AgentOutcome::Submitted, "pass: {pass:?}");
        assert!(!workspace_run_dir(fx.profile_id, fx.run_id).exists(), "env run_once 返回后工作区必须立即消失：{}", fx.run_id);
        let dump = fs::read_to_string(&dump_path).unwrap();
        dump.has("ENV AGENT_TEST_REPEAT=repeat-value");
        dump.lacks(&fx.token);
    }
}

#[tokio::test]
async fn audio_selection_and_provider_none_fail_closed() {
    let dir = Arc::new(TestDir::new("audio-filter")); let helper = helper_exe(&dir);
    let fx = Fixture::in_dir_audio(Arc::clone(&dir), helper.clone(), "run-audio-none", 9500);
    let dump_path = fx.dump("none-driver-dump.txt");
    fx.set_manifest(audio1(&fx, b"ID3-NONE-AUDIO", "secret-original-name.mp3"));
    let pass = fx.run(fx.solve_with(&dump_path, None)).await; fx.assert_failed_clean(&pass, "TranscriptionUnavailable");
    assert!(!dump_path.exists(), "provider = none 时音频题不得调用 driver");
    assert_calls(&fx.state, CALLS_FILES_RELEASE);

    let fx = Fixture::in_dir(Arc::clone(&dir), helper.clone(), "run-audio-unrelated", 9510);
    let dump_path = fx.dump("unrelated-dump.txt"); let prompt_copy = fx.dump("unrelated-prompt.md");
    fx.set_manifest(audio_manifest(&fx, &[("other-audio", Some("other-qid"), b"OTHER-AUDIO", "other.mp3")]));
    let pass = fx.run(fx.solve_with(&dump_path, Some(&prompt_copy))).await;
    assert_eq!(pass.outcome, AgentOutcome::Submitted, "pass: {pass:?}");
    let dump = fs::read_to_string(&dump_path).unwrap();
    dump.lacks("transcripts/\n\"transcript\"");
    dump.has("FILE prompt.md"); fx.assert_cleaned();

    let fx = Fixture::in_dir_audio(Arc::clone(&dir), helper, "run-audio-selected", 9511);
    let dump_path = fx.dump("selected-dump.txt"); let prompt_copy = fx.dump("selected-prompt.md");
    let transcribe_dump = fx.dump("transcribe-selected-dump.txt"); let audio_bytes = b"ID3-RELEVANT-AUDIO";
    let local = local_audio_asset(fx.profile_id, "unused", None, audio_bytes, "relevant.mp3");
    let relevant = audio_asset("a1", None, audio_bytes, "audio/mpeg", "relevant.mp3", local.path);
    let unrelated = local_audio_asset(fx.profile_id, "other-audio", Some("other-qid"), b"ID3-UNRELATED-AUDIO", "unrelated.mp3");
    fx.set_manifest(manifest_of(vec![unrelated, relevant]));
    let options = fx.transcribe_options(&dump_path, Some(&prompt_copy), command_transcribe_config(&fx.helper, &transcribe_dump));
    let pass = fx.run(options).await; assert_eq!(pass.outcome, AgentOutcome::Submitted, "pass: {pass:?}");
    let captured = fs::read_to_string(&transcribe_dump).unwrap();
    let audio_lines: Vec<&str> = captured.lines().filter(|line| line.starts_with("AUDIO ")).collect();
    assert_eq!(audio_lines.len(), 1, "只应转写当前题相关的一条音频：{captured}");
    assert!(audio_lines[0].contains(&sha256_hex(audio_bytes)), "应转写关联资产：{captured}");
    assert!(!captured.contains(&sha256_hex(b"ID3-UNRELATED-AUDIO"))); fx.assert_cleaned();
}

#[tokio::test]
async fn command_transcription_writes_private_transcript_updates_task_and_prompt() {
    let fx = Fixture::audio("run-audio-command-ok", 9520); let dump_path = fx.dump("driver-dump.txt");
    let prompt_copy = fx.dump("prompt-copy.md"); let transcribe_dump = fx.dump("transcribe-dump.txt");
    let audio_bytes = b"ID3-COMMAND-AUDIO-TEXT"; let sha = sha256_hex(audio_bytes);
    fx.set_manifest(audio1(&fx, audio_bytes, "secret-original-name.mp3"));
    let transcribe = command_transcribe_config(&fx.helper, &transcribe_dump);
    let options = fx.transcribe_options(&dump_path, Some(&prompt_copy), transcribe); let pass = fx.run(options).await;
    assert_eq!(pass.outcome, AgentOutcome::Submitted, "pass: {pass:?}");
    let dump = fs::read_to_string(&dump_path).unwrap(); let relative = format!("transcripts/{sha}.txt");
    let transcript_key = format!("\"transcript\": \"{relative}\"");
    let transcript_file = format!("FILE {relative}\nID3-COMMAND-AUDIO-TEXT\n");
    dump.has(&format!("FILE task.json\n{transcript_key}"));
    dump.has_exact(&transcript_file);
    #[cfg(unix)] dump.has_exact(&format!("MODE 600 {relative}\n"));
    dump.lacks("secret-original-name.mp3");
    dump.lacks(&fx.token); let prompt = fs::read_to_string(&prompt_copy).unwrap();
    prompt.has(&format!("## 听力音频\n{relative}\nasset-1"));
    prompt.lacks(&path_str(TempRoot::new().root())); let captured = fs::read_to_string(&transcribe_dump).unwrap();
    captured.lacks("{audio}\n{workspace}");
    let workspace_line = captured.lines().find_map(|line| line.strip_prefix("CWD ")).expect("转写命令 dump 应包含 CWD");
    captured.has(&format!("|{workspace_line}"));
    let audio_line = captured.lines().find_map(|line| line.strip_prefix("AUDIO ")).expect("转写命令 dump 应包含 AUDIO");
    assert!(audio_line.starts_with(workspace_line), "{{audio}} 应指向工作区内资产：{captured}");
    assert!(audio_line.replace('\\', "/").ends_with(&format!("/assets/{sha}.mp3")), "{{audio}} 应指向转写目标资产：{captured}");
    let st = fx.st(); assert!(st.submitted.is_some());
    let names: Vec<&str> = st.calls.iter().map(|(name, _)| *name).collect(); assert_eq!(names, CALLS_SUBMIT);
    assert!(st.released.is_empty()); drop(st); fx.assert_cleaned();
}

#[tokio::test]
async fn command_transcription_trims_output_and_rejects_empty_nonzero_oversize() {
    let dir = Arc::new(TestDir::new("audio-command-errors")); let helper = helper_exe(&dir);
    let audio_bytes = b"ID3-ERR-AUDIO"; let sha = sha256_hex(audio_bytes);
    let fx = Fixture::in_dir_audio(Arc::clone(&dir), helper.clone(), "run-audio-trim", 9530);
    let dump_path = fx.dump("trim-driver-dump.txt"); fx.set_manifest(audio1(&fx, audio_bytes, "sample.mp3"));
    let mut options = fx.solve_with(&dump_path, None);
    options.transcribe.provider = TranscribeProvider::Command;
    options.transcribe.argv = vec![path_str(&fx.helper), "transcribe-trim".into(), "{audio}".into()];
    let pass = fx.run(options).await; assert_eq!(pass.outcome, AgentOutcome::Submitted, "pass: {pass:?}");
    let dump = fs::read_to_string(&dump_path).unwrap();
    dump.has_exact(&format!("FILE transcripts/{sha}.txt\ntrimmed transcript\n")); fx.assert_cleaned();

    let cases = [("empty", "transcribe-empty", 1024u64), ("nonzero", "transcribe-fail", 1024), ("oversize", "transcribe-oversize", 64)];
    for (offset, (tag, mode, max_output_bytes)) in cases.into_iter().enumerate() {
        let name = format!("run-audio-cmd-{tag}");
        let fx = Fixture::in_dir_audio(Arc::clone(&dir), helper.clone(), &name, 9531 + offset as i64);
        let dump_path = fx.dump(&format!("{tag}-driver-dump.txt"));
        fx.set_manifest(audio1(&fx, audio_bytes, "sample.mp3"));
        let transcribe = command_transcribe_mode(&fx.helper, mode, 10_000, max_output_bytes);
        let pass = fx.run(fx.transcribe_options(&dump_path, None, transcribe)).await;
        fx.assert_failed_clean(&pass, "TranscriptionFailed");
        assert!(!dump_path.exists(), "case {tag}: driver 不得被调用");
        assert!(!fx.st().calls.iter().any(|(name, _)| *name == "study.answer"), "case {tag}");
    }
}

#[tokio::test]
async fn transcription_timeout_is_killed_and_truncated_by_claim_deadline() {
    let dir = Arc::new(TestDir::new("audio-command-timeout")); let helper = helper_exe(&dir);
    let audio_bytes = b"ID3-TIMEOUT-AUDIO";
    let cases = [("configured", 600u32, 1_000i64, 1_600i64, 100u64), ("deadline", 31, 1_000, 1_031, 60_000)];
    for (offset, (tag, lease, server_time, lease_until, timeout_ms)) in cases.into_iter().enumerate() {
        let name = format!("run-audio-timeout-{tag}");
        let mut fx = Fixture::in_dir_audio(Arc::clone(&dir), helper.clone(), &name, 9540 + offset as i64);
        let mut claim = fx.claim(server_time, lease_until);
        claim.lease = lease; fx.reset_claim(claim); let dump_path = fx.dump(&format!("{tag}-driver-dump.txt"));
        fx.set_manifest(audio1(&fx, audio_bytes, "sample.mp3"));
        let transcribe = command_transcribe_mode(&fx.helper, "transcribe-sleep", timeout_ms, 1024);
        let started = Instant::now(); let pass = fx.run(fx.transcribe_options(&dump_path, None, transcribe)).await;
        let elapsed = started.elapsed(); fx.assert_failed_clean(&pass, "TranscriptionFailed");
        assert!(elapsed < Duration::from_secs(5), "case {tag}: 转写超时应迅速失败，实际 {elapsed:?}");
        if tag == "deadline" {
            assert!(elapsed >= Duration::from_millis(500), "case {tag}: 应等待到接近 1 s 的租约窗口，实际 {elapsed:?}");
        }
        assert!(!dump_path.exists(), "case {tag}: driver 不得被调用");
    }
}

#[tokio::test]
async fn http_transcription_sends_multipart_auth_and_writes_transcript() {
    let fx = Fixture::audio("run-audio-http-ok", 9550); let dump_path = fx.dump("driver-dump.txt");
    let prompt_copy = fx.dump("prompt-copy.md"); let key_file = fx.dump("asr.key"); let secret = "asr-secret-value-42";
    fs::write(&key_file, format!("{secret}\n")).unwrap(); let audio_bytes = b"ID3-HTTP-AUDIO-BYTES";
    let sha = sha256_hex(audio_bytes);
    let server = MockHttp::start(vec![Reply::Fixed(http_response("200 OK", "text/plain", b"  HTTP-TRANSCRIPT-TEXT  \n"))], None).await;
    fx.set_manifest(audio1(&fx, audio_bytes, "secret-original-name.mp3"));
    let transcribe = http_transcribe_config(&server.transcription_url(), Some(&key_file), 5_000, 1024);
    let pass = fx.run(fx.transcribe_options(&dump_path, Some(&prompt_copy), transcribe)).await;
    assert_eq!(pass.outcome, AgentOutcome::Submitted, "pass: {pass:?}"); let raw = server.body();
    let lower = raw.to_ascii_lowercase(); let auth = format!("authorization: bearer {secret}");
    lower.has(&format!("{auth}\ncontent-type: multipart/form-data; boundary="));
    raw.has("name=\"model\"\nwhisper-test\nname=\"response_format\"\nname=\"language\"");
    raw.has("name=\"file\"; filename=\"audio.mp3\"\nContent-Type: audio/mpeg\nID3-HTTP-AUDIO-BYTES");
    raw.has_exact("\r\n\r\ntext\r\n");
    raw.has_exact("\r\n\r\nzh\r\n");
    raw.lacks("secret-original-name.mp3"); let dump = fs::read_to_string(&dump_path).unwrap();
    let relative = format!("transcripts/{sha}.txt");
    dump.has_exact(&format!("FILE {relative}\nHTTP-TRANSCRIPT-TEXT\n"));
    dump.lacks(secret);
    dump.lacks("secret-original-name.mp3"); let prompt = fs::read_to_string(&prompt_copy).unwrap();
    prompt.has(&relative);
    prompt.lacks(secret); fx.assert_cleaned(); server.finish().await;
}

#[tokio::test]
async fn http_transcription_failures_release_claim_and_do_not_call_driver() {
    let dir = Arc::new(TestDir::new("audio-http-errors")); let helper = helper_exe(&dir);
    let audio_bytes = b"ID3-HTTP-ERR-AUDIO"; let cases = [
        ("non-2xx", Some(Reply::Fixed(http_response("500 Internal Server Error", "text/plain", b"SECRET-BODY-LEAK"))), 1024u64),
        ("empty", Some(Reply::Fixed(http_response("200 OK", "text/plain", b"  \n"))), 1024),
        ("oversize", Some(Reply::Fixed(http_response("200 OK", "text/plain", &[b'B'; 128]))), 32),
        ("timeout", Some(Reply::Delayed(Duration::from_secs(2), http_response("200 OK", "text/plain", b"late"))), 1024),
        ("missing-key", None, 1024),
    ];
    for (offset, (tag, reply, max_output_bytes)) in cases.into_iter().enumerate() {
        let name = format!("run-audio-http-{tag}");
        let fx = Fixture::in_dir_audio(Arc::clone(&dir), helper.clone(), &name, 9560 + offset as i64);
        let dump_path = fx.dump(&format!("{tag}-driver-dump.txt")); let key_file = if tag == "missing-key" {
            fx.dump("does-not-exist-asr.key")
        } else {
            let path = fx.dump(&format!("{tag}.key"));
            fs::write(&path, "http-error-secret\n").unwrap();
            path
        }; let server = match reply {
            Some(reply) => Some(MockHttp::start(vec![reply], None).await),
            None => None,
        };
        let url = server.as_ref().map_or_else(|| "http://127.0.0.1:1/v1/audio/transcriptions".to_string(), MockHttp::transcription_url);
        fx.set_manifest(audio1(&fx, audio_bytes, "sample.mp3"));
        let timeout_ms = if tag == "timeout" { 100 } else { 5_000 };
        let transcribe = http_transcribe_config(&url, Some(&key_file), timeout_ms, max_output_bytes);
        let pass = fx.run(fx.transcribe_options(&dump_path, None, transcribe)).await;
        fx.assert_failed_clean(&pass, "TranscriptionFailed");
        assert!(!dump_path.exists(), "case {tag}: driver 不得被调用");
        pass.to_ndjson_line().lacks("SECRET-BODY-LEAK\nhttp-error-secret");
        if let Some(server) = server {
            if tag == "timeout" { server.abort(); } else { server.finish().await; }
        }
    }
}

#[tokio::test]
async fn native_audio_and_listening_auto_preflight_fail_closed() {
    for (offset, driver) in [AgentDriver::Pi, AgentDriver::Codex, AgentDriver::Command].into_iter().enumerate() {
        let profile_id = test_profile(9570 + offset as i64);
        let state = make_state(empty_pending(), None, empty_manifest());
        let mut options = AgentOptions::new(driver, format!("native-{profile_id}"), profile_id);
        options.once = true;
        options.audio_mode = AudioMode::Native;
        if driver == AgentDriver::Command { options.command_argv = vec![path_str(&std::env::current_exe().unwrap())]; }
        let err = run_once(Arc::clone(&state), options).await.unwrap_err();
        assert!(matches!(&err, AgentError::Config(message) if message.contains("native")), "driver {driver:?}: {err}");
        assert_eq!(err.error_code(), "ConfigInvalid");
        assert!(state.lock().unwrap().calls.is_empty(), "不得发起认领");
    }
    let enabled = Config::from_toml("[study]\nlistening_auto = true\n").unwrap();
    let err = AgentOptions::from_agent_config(&enabled, 1, true).validate().unwrap_err();
    assert!(matches!(&err, AgentError::Config(message) if message.contains("listening_auto") && message.contains("transcribe")), "{err}");
    let disabled = Config::from_toml("[study]\nlistening_auto = false\n").unwrap();
    AgentOptions::from_agent_config(&disabled, 1, true).validate().unwrap();
    let configured = Config::from_toml("[study]\nlistening_auto = true\n[agent.transcribe]\nprovider = \"http\"\nurl = \"https://asr.example/v1/audio/transcriptions\"\nmodel = \"whisper-1\"\n").unwrap();
    AgentOptions::from_agent_config(&configured, 1, true).validate().unwrap();
}

#[tokio::test]
#[allow(clippy::await_holding_lock)]
async fn driver_probe_cache_reused_and_invalidated_after_failure() {
    let _env_lock = ENV_LOCK.lock().unwrap(); let dir = TestDir::new("probe-cache"); let helper = helper_exe(&dir);
    let counter = dir.path().join("probe-count.txt"); let _guard = EnvGuard(&["AGENT_TEST_PROBE_COUNT"]);
    unsafe { std::env::set_var("AGENT_TEST_PROBE_COUNT", &counter); } let make_options = |profile_id: i64| {
        let mut options = AgentOptions::new(AgentDriver::Pi, format!("test-{profile_id}"), profile_id);
        options.once = true;
        options.poll_interval = Duration::from_millis(10);
        options.driver_path = Some(helper.clone());
        options.pass_env = vec!["AGENT_TEST_PROBE_COUNT".to_string()];
        options
    }; let probe_count = || fs::read_to_string(&counter).unwrap().lines().count(); let profile_id = test_profile(9150);
    let state = make_state(empty_pending(), None, empty_manifest());
    let port = CommandPortAgent::new(FakePort::new(Arc::clone(&state)));
    let mut runner = AgentRunner::new(make_options(profile_id), port);
    assert!(runner.run_once().await.unwrap().is_none()); assert!(runner.run_once().await.unwrap().is_none());
    assert_eq!(probe_count(), 1, "--help 探测应只执行一次");
    runner.run(async {}, |_| {}).await.unwrap();
    assert_eq!(probe_count(), 1, "run() 应复用已缓存的驱动校验结果"); let before = probe_count();
    let (run1, run2) = (test_run_id("run-reprobe-1"), test_run_id("run-reprobe-2")); let set = question_set();
    let claim1 = make_claim(run1, "claim-reprobe-1", &set, 1_000, 1_600);
    let claim2 = make_claim(run2, "claim-reprobe-2", &set, 1_000, 1_600);
    let state = make_state(pending_with(run1, &set, true), Some(claim1), empty_manifest());
    state.lock().unwrap().queued_claims.push((pending_with(run2, &set, true), claim2));
    let mut options = make_options(test_profile(9164));
    options.once = false;
    options.poll_interval = Duration::from_millis(100); let running = spawn_runner(options, Arc::clone(&state));
    running.wait_for(2, Duration::from_secs(4)).await; let passes = running.stop(Duration::from_secs(2)).await;
    assert_eq!(passes.len(), 2);
    for pass in &passes { assert_failed(pass, "DriverFailed"); }
    let probes = probe_count() - before;
    assert!(probes >= 2, "驱动运行失败后应清缓存并重探测，探测次数实际 {probes}");
}

#[tokio::test]
async fn default_poll_interval_picks_up_new_claim_within_seconds() {
    assert!(DEFAULT_AGENT_POLL_INTERVAL <= Duration::from_secs(2), "默认 poll 间隔应降至 2s 以内，实际 {:?}", DEFAULT_AGENT_POLL_INTERVAL);
    let fx = Fixture::new("run-poll-1", 9151);
    {
        let mut st = fx.st();
        st.pending = empty_pending();
        st.claim = None;
        st.expected_token = None;
    }
    let answers = fx.valid_answers(); let options = fx.loop_options(&answers);
    let (trigger_state, trigger_set, trigger_run, trigger_token) =
        (Arc::clone(&fx.state), fx.set.clone(), fx.run_id.to_string(), fx.token.clone());
    let trigger = tokio::spawn(async move {
        wait_call(Arc::clone(&trigger_state), "study.pending", Duration::from_secs(5)).await;
        let mut guard = trigger_state.lock().unwrap();
        guard.pending = pending_with(&trigger_run, &trigger_set, true);
        guard.claim = Some(make_claim(&trigger_run, &trigger_token, &trigger_set, 1_000, 1_600));
        guard.expected_token = Some(trigger_token.clone());
    }); let running = spawn_runner(options, Arc::clone(&fx.state)); trigger.await.unwrap();
    let waited = running.wait_for(1, Duration::from_secs(5)).await;
    let passes = running.stop(Duration::from_secs(5)).await; assert_eq!(passes.len(), 1);
    assert_eq!(passes[0].outcome, AgentOutcome::Submitted);
    assert!(waited < Duration::from_secs(4), "等待新 claim 延迟应显著低于默认间隔的倍数，实际 {waited:?}");
}

#[tokio::test]
async fn run_loop_requeries_immediately_after_success() {
    let fx = Fixture::new("run-fast-1", 9160); let run2 = test_run_id("run-fast-2"); let answers = fx.valid_answers();
    let claim2 = make_claim(run2, "claim-fast-2", &fx.set, 1_000, 1_600);
    fx.st().queued_claims.push((pending_with(run2, &fx.set, true), claim2)); let mut options = fx.loop_options(&answers);
    options.poll_interval = Duration::from_secs(5); let running = spawn_runner(options, Arc::clone(&fx.state));
    let elapsed = running.wait_for(2, Duration::from_secs(3)).await;
    assert!(elapsed < Duration::from_secs(3), "连续处理两单耗时 {elapsed:?}，不应卡在 5s 轮询间隔");
    let passes = running.stop(Duration::from_secs(3)).await; assert_eq!(passes.len(), 2);
    assert!(passes.iter().all(|pass| pass.outcome == AgentOutcome::Submitted)); assert_eq!(passes[1].run_id, run2);
    assert_cleaned(fx.profile_id, fx.run_id); assert_cleaned(fx.profile_id, run2);
}

#[tokio::test]
async fn backoff_empty_queue_sleeps_and_transient_failure_retries() {
    let fx = Fixture::new("run-empty-sleep", 9161); let answers = fx.valid_answers();
    {
        let mut st = fx.st();
        st.pending = empty_pending();
        st.claim = None;
        st.expected_token = None;
    }
    let mut options = fx.loop_options(&answers);
    options.poll_interval = Duration::from_secs(10); let running = spawn_runner(options, Arc::clone(&fx.state));
    tokio::time::sleep(Duration::from_millis(250)).await;
    assert_eq!(count_calls(&fx.state, "study.pending"), 1, "空队列应按 poll_interval 休眠而非忙轮询");
    assert!(running.stop(Duration::from_secs(2)).await.is_empty());

    let fx = Fixture::new("run-backoff", 9162); let answers = fx.valid_answers();
    {
        let mut st = fx.st();
        st.pending = empty_pending();
        st.claim = None;
        st.expected_token = None;
        st.pending_errors = vec![
            PortError::new("Unavailable", "temporary-1").retryable(true),
            PortError::new("Unavailable", "temporary-2").retryable(true),
        ];
    }
    let mut options = fx.loop_options(&answers);
    options.poll_interval = Duration::from_secs(10); let running = spawn_runner(options, Arc::clone(&fx.state));
    tokio::time::sleep(Duration::from_millis(800)).await; let pending_calls = count_calls(&fx.state, "study.pending");
    assert!(pending_calls >= 3, "两次瞬时失败后应按短退避重试，实际只调用 {pending_calls} 次");
    assert!(running.stop(Duration::from_secs(2)).await.is_empty());
}

#[tokio::test]
async fn http_transcription_concurrency_and_sibling_abort() {
    let fx = Fixture::audio("run-audio-http-concurrent", 9580); let dump_path = fx.dump("driver-dump.txt");
    let prompt_copy = fx.dump("prompt-copy.md"); let key_file = fx.dump("asr.key");
    fs::write(&key_file, "asr-concurrent-secret\n").unwrap();
    let (audio_a, audio_b) = (b"ID3-HTTP-AUDIO-A", b"ID3-HTTP-AUDIO-B"); let server = MockHttp::start(
        vec![Reply::Fixed(http_response("200 OK", "text/plain", b"TRANSCRIPT-A")), Reply::Fixed(http_response("200 OK", "text/plain", b"TRANSCRIPT-B"))],
        Some(Arc::new(tokio::sync::Barrier::new(2))),
    ).await;
    fx.set_manifest(audio_manifest(&fx, &[("a1", Some("q-choice"), audio_a, "a.mp3"), ("a2", Some("q-choice"), audio_b, "b.mp3")]));
    let transcribe = http_transcribe_config(&server.transcription_url(), Some(&key_file), 5_000, 1024);
    let options = fx.transcribe_options(&dump_path, Some(&prompt_copy), transcribe); let started = Instant::now();
    let pass = tokio::time::timeout(Duration::from_secs(5), run_once(Arc::clone(&fx.state), options)).await
        .expect("两条音频应并发到达屏障，串行会导致等待超时").unwrap().expect("claimed one task");
    let elapsed = started.elapsed(); assert_eq!(pass.outcome, AgentOutcome::Submitted, "pass: {pass:?}");
    let max_active = server.max_active.load(Ordering::SeqCst);
    assert!(max_active >= 2, "两条音频应并发转写，最大并发 {max_active}");
    assert!(elapsed < Duration::from_secs(3), "屏障放行后两条并发转写应快速完成，实际 {elapsed:?}");
    let prompt = fs::read_to_string(&prompt_copy).unwrap();
    let (a_rel, b_rel) = (format!("transcripts/{}.txt", sha256_hex(audio_a)), format!("transcripts/{}.txt", sha256_hex(audio_b)));
    prompt.has(&format!("{a_rel}\n{b_rel}")); fx.assert_cleaned(); server.finish().await;

    let fx = Fixture::audio("run-audio-http-abort", 9581); let dump_path = fx.dump("driver-dump.txt");
    let key_file = fx.dump("asr.key");
    fs::write(&key_file, "asr-abort-secret\n").unwrap(); let server = MockHttp::start(
        vec![
            Reply::Fixed(http_response("500 Internal Server Error", "text/plain", b"SECRET-ASR-BODY")),
            Reply::Delayed(Duration::from_secs(5), http_response("200 OK", "text/plain", b"late")),
        ],
        None,
    ).await;
    fx.set_manifest(audio_manifest(&fx, &[("a1", Some("q-choice"), b"ID3-HTTP-ABORT-A", "a.mp3"), ("a2", Some("q-choice"), b"ID3-HTTP-ABORT-B", "b.mp3")]));
    let transcribe = http_transcribe_config(&server.transcription_url(), Some(&key_file), 5_000, 1024);
    let options = fx.transcribe_options(&dump_path, None, transcribe); let started = Instant::now();
    let pass = fx.run(options).await; fx.assert_failed_clean(&pass, "TranscriptionFailed");
    assert!(started.elapsed() < Duration::from_secs(3), "同批错误应立即中止挂起的兄弟请求，实际 {:?}", started.elapsed());
    assert!(!dump_path.exists(), "转写失败不得调用 driver");
    assert!(!pass.to_ndjson_line().contains("SECRET-ASR-BODY")); server.abort();
}

#[tokio::test]
async fn duplicate_audio_sha_is_transcribed_once_and_reused() {
    let fx = Fixture::audio("run-audio-dup-sha", 9582); let dump_path = fx.dump("driver-dump.txt");
    let prompt_copy = fx.dump("prompt-copy.md"); let transcribe_dump = fx.dump("transcribe-dup-dump.txt");
    let audio_bytes = b"ID3-DUP-SAME-AUDIO"; let sha = sha256_hex(audio_bytes);
    fx.set_manifest(audio_manifest(&fx, &[("a1", Some("q-choice"), audio_bytes, "a.mp3"), ("a2", Some("q-choice"), audio_bytes, "b.mp3")]));
    let transcribe = command_transcribe_config(&fx.helper, &transcribe_dump);
    let pass = fx.run(fx.transcribe_options(&dump_path, Some(&prompt_copy), transcribe)).await;
    assert_eq!(pass.outcome, AgentOutcome::Submitted, "pass: {pass:?}");
    let captured = fs::read_to_string(&transcribe_dump).unwrap();
    assert_eq!(captured.lines().filter(|line| line.starts_with("AUDIO ")).count(), 1, "同 sha 音频只应转写一次：{captured}");
    let dump = fs::read_to_string(&dump_path).unwrap();
    let needle = format!("\"transcript\": \"transcripts/{sha}.txt\"");
    assert_eq!(dump.matches(&needle).count(), 2, "两个资产应复用同一 transcript：{dump}"); fx.assert_cleaned();
}

#[tokio::test]
async fn failed_claim_backs_off_without_hot_loop_and_cancel_exits() {
    let fx = Fixture::new("run-failed-backoff", 9163); let answers = fx.valid_answers();
    let mut bad_asset = audio_asset("bad", Some("q-choice"), b"bad", "audio/mpeg", "bad.mp3", None);
    bad_asset.status = AssetStatus::Failed; fx.set_manifest(manifest_of(vec![bad_asset]));
    {
        let mut st = fx.st();
        for _ in 0..50 {
            let next_claim = make_claim(fx.run_id, &fx.token, &fx.set, 1_000, 1_600);
            st.queued_claims.push((pending_with(fx.run_id, &fx.set, true), next_claim));
        }
    }
    let mut options = fx.loop_options(&answers);
    options.poll_interval = Duration::from_secs(5); let running = spawn_runner(options, Arc::clone(&fx.state));
    tokio::time::sleep(Duration::from_millis(900)).await;
    {
        let st = fx.st(); let claims = st.claim_requests.len();
        assert!((2..=5).contains(&claims), "失败 claim 必须退避，900ms 内 claim 次数应约 2–3 次，实际 {claims}");
        assert_eq!(st.released.len(), claims, "每次失败都应释放认领");
    }
    let _ = running.stop(Duration::from_secs(2)).await;
}

#[tokio::test]
async fn http_transcription_second_wave_is_truncated_by_remaining_lease_deadline() {
    let mut fx = Fixture::audio("run-audio-second-wave", 9583); let dump_path = fx.dump("driver-dump.txt");
    let key_file = fx.dump("asr.key");
    fs::write(&key_file, "asr-second-wave-secret\n").unwrap(); let replies: Vec<Reply> = (0..5).map(|index| {
        Reply::Delayed(Duration::from_millis(800), http_response("200 OK", "text/plain", format!("T{index}").as_bytes()))
    }).collect(); let server = MockHttp::start(replies, None).await; let claim = fx.claim(1_000, 1_031);
    fx.reset_claim(claim); let assets: Vec<_> = (0..5u8).map(|index| {
        let bytes = vec![b'A' + index; 8 + index as usize];
        local_audio_asset(fx.profile_id, &format!("a{index}"), Some("q-choice"), &bytes, &format!("a{index}.mp3"))
    }).collect(); fx.set_manifest(manifest_of(assets));
    let transcribe = http_transcribe_config(&server.transcription_url(), Some(&key_file), 5_000, 1024);
    let started = Instant::now(); let pass = fx.run(fx.transcribe_options(&dump_path, None, transcribe)).await;
    let elapsed = started.elapsed(); fx.assert_failed_clean(&pass, "TranscriptionFailed");
    assert!(elapsed < Duration::from_millis(1_500), "第二波应按剩余租约 deadline 截断，实际 {elapsed:?}");
    assert!(!dump_path.exists(), "转写失败不得调用 driver"); server.abort();
}

#[tokio::test]
async fn command_transcription_timeout_kills_grandchild_tree_and_cleans_workspace() {
    let fx = Fixture::audio("run-audio-command-tree", 9584); let dump_path = fx.dump("driver-dump.txt");
    let started = fx.dump("transcribe-started.txt"); let alive = fx.dump("grandchild-alive.txt");
    fx.set_manifest(audio1(&fx, b"ID3-TREE-AUDIO", "a.mp3"));
    let argv = vec![path_str(&fx.helper), "transcribe-tree".into(), "{workspace}".into(), "{audio}".into(), path_str(&started), path_str(&alive)];
    let pass = fx.run(fx.transcribe_options(&dump_path, None, command_transcribe(argv, 500, 1024))).await;
    fx.assert_failed_clean(&pass, "TranscriptionFailed"); assert!(started.exists(), "转写命令应已启动");
    assert!(!dump_path.exists(), "转写失败不得调用 driver");
    tokio::time::sleep(Duration::from_millis(1_000)).await;
    assert!(!alive.exists(), "转写命令超时必须终止孙进程，不允许其继续写标记");
}

#[tokio::test]
#[allow(clippy::await_holding_lock)]
async fn cancel_during_driver_probe_kills_grandchild_tree() {
    let _env_lock = ENV_LOCK.lock().unwrap(); let dir = TestDir::new("probe-tree"); let helper = helper_exe(&dir);
    let started = dir.path().join("probe-started.txt"); let marker = dir.path().join("probe-grandchild-alive.txt");
    let _guard = EnvGuard(&["AGENT_TEST_PROBE_TREE_MARKER", "AGENT_TEST_PROBE_TREE_STARTED"]);
    unsafe { std::env::set_var("AGENT_TEST_PROBE_TREE_MARKER", &marker); }
    unsafe { std::env::set_var("AGENT_TEST_PROBE_TREE_STARTED", &started); } let profile_id = test_profile(9165);
    let mut options = AgentOptions::new(AgentDriver::Pi, format!("test-{profile_id}"), profile_id);
    options.once = false;
    options.driver_path = Some(helper);
    options.pass_env = vec!["AGENT_TEST_PROBE_TREE_MARKER".to_string(), "AGENT_TEST_PROBE_TREE_STARTED".to_string()];
    let state = make_state(empty_pending(), None, empty_manifest()); let marker_started = started.clone();
    let cancel = async move { wait_file(&marker_started).await; };
    let running = spawn_runner_with(options, Arc::clone(&state), cancel);
    let passes = running.stop(Duration::from_secs(3)).await; assert!(passes.is_empty());
    assert!(started.exists(), "探测进程应已启动");
    assert!(state.lock().unwrap().calls.is_empty(), "探测取消前不得认领");
    tokio::time::sleep(Duration::from_millis(1_000)).await;
    assert!(!marker.exists(), "探测取消必须终止子进程树，孙进程不得继续运行");
}

#[tokio::test]
async fn agent_blob_upload_rewrites_path_and_failure_does_not_submit() {
    let fx = Fixture::new("run-artifact-blob", 9102); let artifact_bytes = b"\x89PNG\r\n\x1a\nagent-artifact";
    let artifact_path = fx.dump("agent.png");
    fs::write(&artifact_path, artifact_bytes).unwrap(); let sha = sha256_hex(artifact_bytes);
    let answers_path = write_answers_file(&fx.dir, "answers.json", &artifact_answer_set(&artifact_path));
    let dump = fx.dump_path(); let pass = fx.run_solve(&answers_path, &dump).await;
    assert_eq!(pass.outcome, AgentOutcome::Submitted, "pass: {pass:?}");
    {
        let st = fx.st(); assert_eq!(st.blobs.len(), 1, "本地附件应上传为 blob");
        assert_eq!(st.blobs[0].0, sha); assert_eq!(st.blobs[0].1, artifact_bytes.to_vec());
        let (_, _, submitted) = st.submitted.as_ref().expect("应提交 study.answer");
        let AnswerResponse::Text(text) = &submitted.answers[2].response else { panic!("提交的第三题应为文本题"); };
        let artifacts = text.artifacts.as_ref().expect("附件应保留");
        assert_eq!(artifacts[0].path, format!("blob:{sha}"));
        assert_eq!(artifacts[0].filename.as_deref(), Some("agent.png"));
        assert!(!serde_json::to_string(submitted).unwrap().contains(&path_str(&artifact_path)));
    }
    fx.assert_cleaned();

    let fx = Fixture::new("run-artifact-blob-fail", 9103); let artifact_path = fx.dump("agent.png");
    fs::write(&artifact_path, b"\x89PNG\r\n\x1a\nagent-artifact").unwrap();
    let answers_path = write_answers_file(&fx.dir, "answers.json", &artifact_answer_set(&artifact_path));
    fx.st().blob_put_error = Some(PortError::new("Transport", "blob 上传失败")); let dump = fx.dump_path();
    let pass = fx.run_solve(&answers_path, &dump).await; fx.assert_failed_clean(&pass, "Transport"); let st = fx.st();
    assert!(st.submitted.is_none(), "上传失败不得提交答案");
    assert!(st.calls.iter().all(|(name, _)| *name != "study.answer"), "上传失败不得调用 study.answer");
    assert!(st.blobs.is_empty());
}
