//! `src/agent/**` 的端到端测试：假 `CommandPort` + 临时编译的跨平台测试驱动。
//!
//! 不访问网络、不依赖本机 pi/codex；驱动由测试用 rustc 编译到系统临时目录。

use std::fs;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::{json, Value};
use sha2::{Digest as _, Sha256};
use xxt::agent::{
    AgentDriver, AgentError, AgentOptions, AgentOutcome, AgentPass, AgentPort, AgentRunner,
    CommandPort, CommandPortAgent, PortError, RemoteHttpPort, AGENT_PASS_VERSION,
};
use xxt::kernel::temp::TempRoot;
use xxt_core::contract::v2::{
    answer_schema, AgentClaim, AgentClaimVersion, Answer, AnswerResponse, AnswerSet,
    AnswerSetVersion, AssetManifest, AssetManifestVersion, AssetRole, AssetStats, AssetStatus,
    BlankAnswer, BlankSlot, CheckpointSummary, ChoiceAnswer, Claim, ContentFormat, FillBlankAnswer,
    JobStatus, JobStatusVersion, ManifestAsset, ManifestSource, PauseKind, PendingQuiz, Question,
    QuestionOption, QuestionResponse, QuestionSet, QuestionSetVersion, RunKind, RunState,
    StudyPending, StudyPendingVersion, TextAnswer, TextMode,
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
use std::path::{Path, PathBuf};
use std::process::Command;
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
            if !arg2.is_empty() {
                dump_state(&workspace, &PathBuf::from(&arg2));
            }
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
                let (pending, delay) = {
                    let mut guard = state.lock().unwrap();
                    guard.calls.push((command.clone(), args.clone()));
                    (guard.pending.clone(), guard.pending_delay)
                };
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
