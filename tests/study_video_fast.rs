//! 视频快进（instant/fast/standard）、随机 hop/jitter、instant 单次探针与媒体 403/9010
//! 自动过验证闭环的离线集成测试。全部使用本地回放平台与回环 mock solver，不访问外网、
//! 不接触真实账号或数据目录。

use std::collections::{BTreeMap, VecDeque};
use std::io::{Read as _, Write as _};
use std::net::TcpListener;
use std::path::PathBuf;
use std::process;
use std::sync::atomic::{AtomicI64, AtomicU32, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use serde_json::{json, Value};
use xxt::chaoxing::{encode_cookies, Platform, RecordedCall, ReplayReply, ReplayTransport};
use xxt::kernel::config::{Config, HttpSolverConfig, VideoConfig, VideoMode};
use xxt::kernel::dispatcher::{CommandRequest, Context, Dispatcher, InvocationSource};
use xxt::kernel::error::{ErrorCode, KernelError};
use xxt::kernel::gate::{Budget, Gate};
use xxt::kernel::registry::Registry;
use xxt::kernel::secrets::Secrets;
use xxt::kernel::services::RuntimeServices;
use xxt::kernel::solver::SolverChain;
use xxt::kernel::store::{CaptchaState, NewProfile, Profile, RunState, Store};
use xxt::kernel::temp::TempRoot;
use xxt::kernel::FixedClock;
use xxt::packs;
use xxt::packs::study::state::{TaskPoint, TaskStatus};
use xxt::packs::study::{run_study_with, RandomSource, RecordingSleeper, StudyOptions};
use xxt::proto::transport::{BinaryResponse, Response};
use xxt_core::contract::v2::{JobStatus, PauseKind, RunState as ContractRunState};

const VIDEO_OBJECT: &str = "a0b1c2d3e4f5061728394a5b6c7d8e9f";
const VIDEO_JOB: &str = "1700000000000001";
const VIDEO_OTHER: &str = "nodeId_1-cpi_100000002&courseId=300000001";
const AUDIO_OBJECT: &str = "623f51133ef1586ee22726e5a46f3dd";
const AUDIO_JOB: &str = "1757474476564758";
const AUDIO_OTHER: &str = "nodeId_2-cpi_100000002&courseId=300000001";
const NOW: i64 = 1_760_000_000;

static NEXT_CASE: AtomicU32 = AtomicU32::new(0);
static NEXT_PROFILE: AtomicI64 = AtomicI64::new(0);

fn zero_budgets() -> [Budget; 6] {
    [Budget {
        min_interval_ms: 0,
        burst: 100,
        jitter_ms: 0,
    }; 6]
}

struct TestDir {
    dir: PathBuf,
}

impl TestDir {
    fn new(tag: &str) -> Self {
        let dir = std::env::temp_dir().join(format!(
            "xxt-study-video-fast-{}-{}-{}",
            process::id(),
            tag,
            NEXT_CASE.fetch_add(1, Ordering::SeqCst)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        Self { dir }
    }
}

impl Drop for TestDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

struct Env {
    _dir: TestDir,
    db_path: PathBuf,
    secrets: Arc<Secrets>,
    replay: Arc<ReplayTransport>,
    services: Arc<RuntimeServices>,
    config: Config,
    clean_profiles: Mutex<Vec<i64>>,
}

impl Env {
    fn new(tag: &str) -> Self {
        let mut config = Config::default();
        config.study.video.mode = VideoMode::Standard;
        Self::with_config(tag, config)
    }

    fn with_config(tag: &str, config: Config) -> Self {
        let dir = TestDir::new(tag);
        let db_path = dir.dir.join("xxt.db");
        let _ = Store::open(&db_path).unwrap();
        let gate = Arc::new(Gate::new(Store::open(&db_path).unwrap()).with_budgets(zero_budgets()));
        let secrets = Arc::new(Secrets::load_or_create(dir.dir.join("master.key")).unwrap());
        let replay = Arc::new(ReplayTransport::new(Vec::new()));
        let solvers = Arc::new(SolverChain::from_global_config(&config).unwrap());
        let platform = Arc::new(Platform::new(gate.clone(), secrets.clone(), replay.clone()));
        let services = Arc::new(RuntimeServices::new(
            gate,
            secrets.clone(),
            solvers,
            platform,
        ));
        Self {
            _dir: dir,
            db_path,
            secrets,
            replay,
            services,
            config,
            clean_profiles: Mutex::new(Vec::new()),
        }
    }

    fn open_store(&self) -> Store {
        Store::open(&self.db_path).unwrap()
    }

    fn context(&self, now: i64) -> Context {
        Context::new(
            self.open_store(),
            TempRoot::new(),
            Arc::new(FixedClock::new(now)),
            self.config.clone(),
        )
        .with_services(self.services.clone())
    }

    fn push(&self, reply: ReplayReply) {
        self.replay.push(reply);
    }

    fn push_ok(&self, body: &str) {
        self.push(ok(body));
    }

    fn push_binary(&self, body: Vec<u8>, content_disposition: Option<&str>) {
        self.push(ReplayReply::BinaryBody {
            response: BinaryResponse {
                status: 200,
                location: None,
                content_disposition: content_disposition.map(str::to_owned),
                bytes: 0,
            },
            body,
        });
    }

    fn create_profile(&self, phone: &str, now: i64) -> Profile {
        let mut store = self.open_store();
        let mut map = BTreeMap::new();
        map.insert("_uid".to_string(), "uid-study".to_string());
        map.insert("uf".to_string(), "token-study".to_string());
        let cookie_blob_enc = encode_cookies(
            &self.secrets,
            phone,
            &xxt::proto::session::CookieJar::from_map(map),
        )
        .unwrap();
        let created = store
            .create_profile(
                NewProfile {
                    phone: phone.to_string(),
                    name: String::new(),
                    uid: "100000001".to_string(),
                    fid: "678".to_string(),
                    cookie_blob_enc,
                },
                now,
            )
            .unwrap();
        let unique = 8_000_000
            + i64::from(process::id() % 1000) * 1000
            + NEXT_PROFILE.fetch_add(1, Ordering::SeqCst);
        let conn = rusqlite::Connection::open(&self.db_path).unwrap();
        conn.execute(
            "UPDATE profiles SET id = ?1 WHERE id = ?2",
            rusqlite::params![unique, created.id],
        )
        .unwrap();
        drop(conn);
        self.clean_profiles.lock().unwrap().push(unique);
        store.profile(unique).unwrap().unwrap()
    }

    fn count(&self, sql: &str) -> i64 {
        let conn = rusqlite::Connection::open(&self.db_path).unwrap();
        conn.query_row(sql, [], |row| row.get(0)).unwrap()
    }

    fn media_report_calls(&self) -> Vec<RecordedCall> {
        self.replay
            .calls()
            .into_iter()
            .filter(|call| call.url.contains("multimedia/log"))
            .collect()
    }

    fn verify_calls(&self) -> Vec<RecordedCall> {
        self.replay
            .calls()
            .into_iter()
            .filter(|call| call.url.contains("processVerify.ac"))
            .collect()
    }

    fn status_calls(&self) -> usize {
        self.replay
            .calls()
            .iter()
            .filter(|call| call.url.contains("/ananas/status/"))
            .count()
    }

    fn challenge_row(&self, id: &str) -> xxt::kernel::store::Captcha {
        self.open_store().captcha(id).unwrap().unwrap()
    }

    fn first_challenge_id(&self) -> String {
        let conn = rusqlite::Connection::open(&self.db_path).unwrap();
        conn.query_row("SELECT id FROM captchas LIMIT 1", [], |row| row.get(0))
            .unwrap()
    }

    fn run_checkpoint(&self, run_id: &str) -> Value {
        let run = self.open_store().run(run_id).unwrap().unwrap();
        serde_json::from_str(&run.checkpoint).unwrap()
    }

    fn assert_db_has_no_secret(&self, needle: &str) {
        let mut blobs = vec![self.db_path.clone()];
        let wal = self.db_path.with_extension("db-wal");
        if wal.exists() {
            blobs.push(wal);
        }
        for path in blobs {
            if let Ok(bytes) = std::fs::read(&path) {
                assert!(
                    !String::from_utf8_lossy(&bytes).contains(needle),
                    "答案不得写入数据库文件 {}",
                    path.display()
                );
            }
        }
    }
}

impl Drop for Env {
    fn drop(&mut self) {
        let temp = TempRoot::new();
        let root = temp.root().to_path_buf();
        for id in self.clean_profiles.lock().unwrap().iter() {
            let name = id.to_string();
            for sub in ["assets", "staging"] {
                let path = root.join(sub).join(&name);
                let _ = std::fs::remove_dir_all(&path);
                let _ = std::fs::remove_file(&path);
            }
        }
    }
}

fn ok(body: &str) -> ReplayReply {
    ReplayReply::Response(Response {
        status: 200,
        location: None,
        body: body.to_string(),
        set_cookies: Vec::new(),
    })
}

fn status_reply(code: u16, body: &str) -> ReplayReply {
    ReplayReply::Response(Response {
        status: code,
        location: None,
        body: body.to_string(),
        set_cookies: Vec::new(),
    })
}

fn redirect(location: &str) -> ReplayReply {
    ReplayReply::Response(Response {
        status: 302,
        location: Some(location.to_string()),
        body: String::new(),
        set_cookies: Vec::new(),
    })
}

async fn invoke_at(
    env: &Env,
    profile_id: Option<i64>,
    command: &str,
    args: Value,
    now: i64,
) -> Result<Value, KernelError> {
    let mut ctx = env.context(now);
    let mut request = CommandRequest::new(command, args, InvocationSource::Local);
    if let Some(id) = profile_id {
        request = request.with_profile(id);
    }
    let dispatcher = Dispatcher::new(Registry::builtin_with(packs::commands()).unwrap());
    dispatcher.invoke(&mut ctx, request).await
}

async fn invoke(
    env: &Env,
    profile_id: i64,
    command: &str,
    args: Value,
) -> Result<Value, KernelError> {
    invoke_at(env, Some(profile_id), command, args, NOW).await
}

fn one_course() -> String {
    r#"<!doctype html><html><body>
<div class="course-card">
<a href="https://mooc1.chaoxing.com/visit/stucoursemiddle?courseid=23456789&clazzid=1122334&cpi=99">课程入口</a>
<span class="course-name" title="数据结构"></span>
<p class="line2 color3" title="张老师"></p>
</div></body></html>"#
        .to_string()
}

fn chapter_html(knowledge_ids: &[&str]) -> String {
    let mut html = String::from("<!doctype html><html><body>");
    for id in knowledge_ids {
        html.push_str(&format!(
            r#"<div class="chapter_item"><a onclick="toOld('23456789', '{id}', '1122334',0)">章节</a></div>"#
        ));
    }
    html.push_str("</body></html>");
    html
}

fn cards_html(attachments: &str) -> String {
    format!(
        r#"<!doctype html><html><body><script>
mArg = ""; try {{ mArg = {{"attachments":[{attachments}]}}; }} catch(e) {{}}
</script></body></html>"#
    )
}

/// 当前任务卡发现固定请求 0..=6 共 7 页：带卡页之后补 6 页空卡。
fn push_card_page(env: &Env, attachments: &str) {
    env.push_ok(&cards_html(attachments));
    for _ in 1..=6 {
        env.push_ok(&cards_html(""));
    }
}

fn video_card(object: &str, jobid: &str, duration: u32) -> String {
    format!(
        r#"{{"job":true,"objectId":"{object}","jobid":"{jobid}","otherInfo":"{VIDEO_OTHER}","property":{{"module":"insertvideo","duration":{duration}}}}}"#
    )
}

fn audio_card(object: &str, jobid: &str, duration: u32) -> String {
    format!(
        r#"{{"job":true,"objectId":"{object}","jobid":"{jobid}","otherInfo":"{AUDIO_OTHER}","property":{{"module":"insertaudio","duration":{duration}}}}}"#
    )
}

fn media_status_json(dtoken: &str, duration: u32) -> String {
    format!(r#"{{"status":"success","dtoken":"{dtoken}","duration":{duration}}}"#)
}

fn false_report() -> String {
    r#"{"isPassed":false,"videoTimeLimit":false,"hasJobLimit":false}"#.to_string()
}

fn passed_report(play_time: u32, duration: u32) -> String {
    format!(r#"{{"isPassed":true,"playTime":{play_time},"duration":{duration}}}"#)
}

fn antispider_png() -> Vec<u8> {
    let mut bytes = vec![0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A];
    bytes.extend_from_slice(b"\x00\x00\x00\rIHDRantispider-test-body");
    bytes
}

fn marked_403_body() -> String {
    "<html><body>操作异常，请完成图片验证码</body></html>".to_string()
}

fn body_9010() -> String {
    "<html><body>错误码 9010 请完成验证码</body></html>".to_string()
}

fn captcha_answer_args(id: &str, answer: &str) -> Value {
    json!({
        "id": id,
        "input": {
            "schema_version": "xxt.solver-answer/v1",
            "challenge_id": id,
            "answer": answer,
        }
    })
}

fn form_value<'a>(call: &'a RecordedCall, key: &str) -> &'a str {
    call.query
        .iter()
        .chain(call.form.iter())
        .find(|(name, _)| name == key)
        .map(|(_, value)| value.as_str())
        .unwrap_or("")
}

fn report_playing(call: &RecordedCall) -> u32 {
    form_value(call, "playingTime").parse().unwrap()
}

fn report_isdrag(call: &RecordedCall) -> u32 {
    form_value(call, "isdrag").parse().unwrap()
}

/// 可注入的确定性随机源：顺序弹出，耗尽后重复最后一个值。
struct SeqRandom {
    values: Mutex<VecDeque<f64>>,
    last: f64,
}

impl SeqRandom {
    fn new(values: &[f64]) -> Arc<Self> {
        let mut queue = VecDeque::from(values.to_vec());
        let last = queue.back().copied().unwrap_or(0.0);
        if queue.is_empty() {
            queue.push_back(last);
        }
        Arc::new(Self {
            values: Mutex::new(queue),
            last,
        })
    }

    fn constant(value: f64) -> Arc<Self> {
        Self::new(&[value])
    }
}

impl RandomSource for SeqRandom {
    fn unit(&self) -> f64 {
        let mut values = self.values.lock().unwrap();
        match values.pop_front() {
            Some(value) => {
                if values.is_empty() {
                    values.push_back(self.last);
                }
                value
            }
            None => self.last,
        }
    }
}

fn options_for(
    config: &Config,
    sleeper: Arc<RecordingSleeper>,
    random: Arc<dyn RandomSource>,
) -> StudyOptions {
    let mut options = StudyOptions::from_config(&config.study.video);
    options.sleeper = sleeper;
    options.random = random;
    options
}

async fn start_detached(env: &Env, profile_id: i64) -> String {
    env.push_ok(&one_course());
    let created = invoke(
        env,
        profile_id,
        "study.start",
        json!({"course": "数据结构", "detach": true}),
    )
    .await
    .unwrap();
    created["run_id"].as_str().unwrap().to_string()
}

fn push_chapter_and_video(env: &Env, duration: u32) {
    env.push_ok(&chapter_html(&["1001"]));
    push_card_page(env, &video_card(VIDEO_OBJECT, VIDEO_JOB, duration));
}

fn http_solver_config(mode: VideoMode, url: String, timeout_ms: u64, auto_solve: bool) -> Config {
    let mut config = Config::default();
    config.study.video.mode = mode;
    config.study.video.jitter_ms = 0;
    config.study.video.auto_solve = auto_solve;
    config.solver.chain = vec!["http:mock".to_string(), "agent".to_string()];
    config.solver.http.insert(
        "mock".to_string(),
        HttpSolverConfig {
            url,
            timeout_ms,
            ..HttpSolverConfig::default()
        },
    );
    config
}

/// 回环 HTTP Solver mock：按脚本返回答案、HTTP 错误或延迟响应，并记录收到的请求。
#[derive(Clone)]
enum SolverReply {
    Answer(String),
    Status(u16),
    Delay(Duration, String),
}

struct MockSolver {
    addr: std::net::SocketAddr,
    requests: Arc<Mutex<Vec<Value>>>,
}

impl MockSolver {
    fn start(replies: Vec<SolverReply>) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let replies = Arc::new(Mutex::new(VecDeque::from(replies)));
        let requests = Arc::new(Mutex::new(Vec::new()));
        let replies_thread = Arc::clone(&replies);
        let requests_thread = Arc::clone(&requests);
        thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { break };
                let raw = read_http_request(&mut stream);
                let body_start = raw
                    .windows(4)
                    .position(|window| window == b"\r\n\r\n")
                    .map(|pos| pos + 4)
                    .unwrap_or(raw.len());
                let body = String::from_utf8_lossy(&raw[body_start..]).to_string();
                let request: Value = serde_json::from_str(&body).unwrap_or(Value::Null);
                requests_thread.lock().unwrap().push(request.clone());
                let reply = replies_thread
                    .lock()
                    .unwrap()
                    .pop_front()
                    .unwrap_or_else(|| SolverReply::Answer("DEFAULT1".to_string()));
                let (status, payload) = match reply {
                    SolverReply::Answer(answer) => (
                        200,
                        json!({
                            "schema_version": "xxt.solver-answer/v1",
                            "challenge_id": request["challenge_id"].as_str().unwrap_or(""),
                            "answer": answer,
                        })
                        .to_string(),
                    ),
                    SolverReply::Status(code) => (code, "{\"error\":\"mock\"}".to_string()),
                    SolverReply::Delay(delay, answer) => {
                        thread::sleep(delay);
                        (
                            200,
                            json!({
                                "schema_version": "xxt.solver-answer/v1",
                                "challenge_id": request["challenge_id"].as_str().unwrap_or(""),
                                "answer": answer,
                            })
                            .to_string(),
                        )
                    }
                };
                let response = format!(
                    "HTTP/1.1 {status} X\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{payload}",
                    payload.len()
                );
                let _ = stream.write_all(response.as_bytes());
                let _ = stream.flush();
            }
        });
        let _ = replies;
        Self { addr, requests }
    }

    fn url(&self) -> String {
        format!("http://{}/solve", self.addr)
    }

    fn request_count(&self) -> usize {
        self.requests.lock().unwrap().len()
    }
}

fn read_http_request(stream: &mut std::net::TcpStream) -> Vec<u8> {
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    let mut data = Vec::new();
    let mut buffer = [0u8; 4096];
    loop {
        match stream.read(&mut buffer) {
            Ok(0) | Err(_) => break,
            Ok(read) => data.extend_from_slice(&buffer[..read]),
        }
        if let Some(pos) = data.windows(4).position(|window| window == b"\r\n\r\n") {
            let header_end = pos + 4;
            let headers = String::from_utf8_lossy(&data[..header_end]);
            let content_length = headers
                .lines()
                .find_map(|line| {
                    line.to_ascii_lowercase()
                        .strip_prefix("content-length:")
                        .and_then(|value| value.trim().parse::<usize>().ok())
                })
                .unwrap_or(0);
            while data.len() < header_end + content_length {
                match stream.read(&mut buffer) {
                    Ok(0) | Err(_) => break,
                    Ok(read) => data.extend_from_slice(&buffer[..read]),
                }
            }
            break;
        }
    }
    data
}

#[test]
fn video_config_defaults_are_conservative_fast_and_from_config_maps_every_field() {
    let defaults = VideoConfig::default();
    assert_eq!(VideoMode::default(), VideoMode::Fast);
    assert_eq!(defaults.mode, VideoMode::Fast);
    assert_eq!(defaults.speed_min, 1.6);
    assert_eq!(defaults.speed_max, 2.0);
    assert_eq!(defaults.hop_min_secs, 30);
    assert_eq!(defaults.hop_max_secs, 90);
    assert_eq!(defaults.jitter_ms, 2000);
    assert!(defaults.auto_solve);
    assert!(!defaults.instant_probe);

    let worker_defaults = StudyOptions::default();
    assert_eq!(worker_defaults.mode, VideoMode::Fast);
    assert_eq!(worker_defaults.speed_min, 1.6);
    assert_eq!(worker_defaults.speed_max, 2.0);
    assert_eq!(worker_defaults.hop_min_secs, 30);
    assert_eq!(worker_defaults.hop_max_secs, 90);
    assert_eq!(worker_defaults.jitter_ms, 2000);
    assert!(worker_defaults.auto_solve);
    assert!(!worker_defaults.instant_probe);

    let options = StudyOptions::from_config(&defaults);
    assert_eq!(options.mode, VideoMode::Fast);
    assert_eq!(options.speed_min, 1.6);
    assert_eq!(options.speed_max, 2.0);
    assert_eq!(options.hop_min_secs, 30);
    assert_eq!(options.hop_max_secs, 90);
    assert_eq!(options.jitter_ms, 2000);
    assert!(options.auto_solve);
    assert!(!options.instant_probe);

    // 旧配置只写部分字段时沿用安全默认；缺省 instant_probe 为 false，不意外探测。
    let legacy = Config::from_toml("[study.video]\nmode = \"instant\"\n").unwrap();
    assert_eq!(legacy.study.video.mode, VideoMode::Instant);
    assert!(!legacy.study.video.instant_probe);
    assert_eq!(legacy.study.video.speed_min, 1.6);
    assert_eq!(legacy.study.video.speed_max, 2.0);
    assert_eq!(legacy.study.video.hop_min_secs, 30);
    assert_eq!(legacy.study.video.hop_max_secs, 90);
    assert!(!StudyOptions::from_config(&legacy.study.video).instant_probe);
    let partial = Config::from_toml("[study.video]\nmode = \"fast\"\n").unwrap();
    assert_eq!(partial.study.video, VideoConfig::default());

    // 显式 instant + instant_probe=true 才启用探针；显式 false 映射到 worker 选项。
    let enabled =
        Config::from_toml("[study.video]\nmode = \"instant\"\ninstant_probe = true\n").unwrap();
    assert!(enabled.study.video.instant_probe);
    assert!(StudyOptions::from_config(&enabled.study.video).instant_probe);
    let disabled =
        Config::from_toml("[study.video]\nmode = \"instant\"\ninstant_probe = false\n").unwrap();
    assert!(!disabled.study.video.instant_probe);
    assert!(!StudyOptions::from_config(&disabled.study.video).instant_probe);

    // 显式实验高倍速仍在配置范围内允许，但不是默认。
    let bounds = Config::from_toml(
        "[study.video]\nspeed_min = 1.0\nspeed_max = 64.0\nhop_min_secs = 1\nhop_max_secs = 90\njitter_ms = 3000\n",
    )
    .unwrap();
    assert_eq!(bounds.study.video.speed_min, 1.0);
    assert_eq!(bounds.study.video.speed_max, 64.0);
    assert_eq!(bounds.study.video.hop_min_secs, 1);
    assert_eq!(bounds.study.video.hop_max_secs, 90);
    assert_eq!(bounds.study.video.jitter_ms, 3000);

    for bad in [
        "[study.video]\nspeed_min = 0.9\n",
        "[study.video]\nspeed_max = 65\n",
        "[study.video]\nspeed_min = 20\nspeed_max = 10\n",
        "[study.video]\nhop_min_secs = 0\n",
        "[study.video]\nhop_max_secs = 91\n",
        "[study.video]\nhop_min_secs = 20\nhop_max_secs = 10\n",
        "[study.video]\njitter_ms = 3001\n",
    ] {
        let err = Config::from_toml(bad).unwrap_err();
        assert!(
            matches!(err, xxt::kernel::config::ConfigError::Invalid { .. }),
            "非法视频配置必须报 Config 错误：{bad} -> {err}"
        );
    }
}

#[test]
fn old_checkpoint_without_instant_probed_decodes_as_unprobed() {
    let legacy = r#"{
        "key": "video-1",
        "kind": "video",
        "knowledge_id": "1001",
        "object_id": "obj",
        "jobid": "job",
        "other_info": "nodeId_1",
        "status": "pending"
    }"#;
    let point: TaskPoint = serde_json::from_str(legacy).unwrap();
    assert!(!point.instant_probed);
    assert_eq!(point.reports, 0);
    assert_eq!(point.status, TaskStatus::Pending);
}

#[test]
fn production_study_start_reads_configured_standard_mode() {
    // 配置 standard 时生产 study.start 必须走 1x/默认 isdrag=3，而不是代码默认 instant。
    let env = Env::new("wiring-start-standard");
    let profile = env.create_profile("13800005101", NOW);
    env.push_ok(&one_course());
    env.push_ok(&chapter_html(&["1001"]));
    push_card_page(&env, &video_card(VIDEO_OBJECT, VIDEO_JOB, 60));
    env.push_ok(&media_status_json("dtoken-old", 60));
    env.push_ok(&passed_report(0, 60));
    let out = tokio::runtime::Runtime::new()
        .unwrap()
        .block_on(invoke(
            &env,
            profile.id,
            "study.start",
            json!({"course": "数据结构"}),
        ))
        .unwrap();
    let status: JobStatus = serde_json::from_value(out).unwrap();
    assert_eq!(status.state, ContractRunState::Done);
    let reports = env.media_report_calls();
    assert_eq!(reports.len(), 1);
    assert_eq!(report_isdrag(&reports[0]), 3);
    assert_eq!(report_playing(&reports[0]), 0);
}

#[test]
fn production_run_resume_reads_configured_standard_mode() {
    let env = Env::new("wiring-resume-standard");
    let profile = env.create_profile("13800005102", NOW);
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let run_id = runtime.block_on(start_detached(&env, profile.id));
    env.push_ok(&chapter_html(&["1001"]));
    push_card_page(&env, &video_card(VIDEO_OBJECT, VIDEO_JOB, 60));
    env.push_ok(&media_status_json("dtoken-old", 60));
    env.push_ok(&passed_report(0, 60));
    let out = runtime
        .block_on(invoke(
            &env,
            profile.id,
            "run.resume",
            json!({"run": run_id}),
        ))
        .unwrap();
    let status: JobStatus = serde_json::from_value(out).unwrap();
    assert_eq!(status.state, ContractRunState::Done);
    let reports = env.media_report_calls();
    assert_eq!(reports.len(), 1);
    assert_eq!(report_isdrag(&reports[0]), 3);
    assert_eq!(report_playing(&reports[0]), 0);
}

#[test]
fn standard_mode_is_fixed_1x_without_instant_or_jitter() {
    let env = Env::new("standard-1x");
    let profile = env.create_profile("13800005103", NOW);
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let run_id = runtime.block_on(start_detached(&env, profile.id));
    push_chapter_and_video(&env, 100);
    env.push_ok(&media_status_json("dtoken-old", 100));
    env.push_ok(&false_report());
    env.push_ok(&passed_report(15, 100));
    let sleeper = Arc::new(RecordingSleeper::new());
    // 随机源即使取最大值，standard 也只能固定 1x、无 jitter、无 instant。
    let options = options_for(&env.config, sleeper.clone(), SeqRandom::constant(0.999));
    let result = runtime.block_on(async {
        let mut ctx = env.context(NOW);
        run_study_with(&mut ctx, profile.id, &run_id, "standard-worker", &options).await
    });
    let status = result.unwrap();
    assert_eq!(status.state, ContractRunState::Done);
    let reports = env.media_report_calls();
    assert_eq!(reports.len(), 2);
    assert!(reports.iter().all(|call| report_isdrag(call) == 3));
    assert_eq!(report_playing(&reports[0]), 0);
    assert_eq!(
        report_playing(&reports[1]),
        90,
        "standard 固定 1x，默认 hop 上限 90s 只推进 90s"
    );
    assert!(sleeper.ms_waits().is_empty(), "standard 不注入毫秒抖动");
    assert_eq!(sleeper.waits(), vec![90]);
}

#[test]
fn fast_mode_honors_random_speed_hop_and_jitter_ranges() {
    let mut config = Config::default();
    config.study.video.mode = VideoMode::Fast;
    config.study.video.speed_min = 8.0;
    config.study.video.speed_max = 16.0;
    config.study.video.hop_min_secs = 5;
    config.study.video.hop_max_secs = 15;
    config.study.video.jitter_ms = 1000;
    let env = Env::with_config("fast-ranges", config.clone());
    let profile = env.create_profile("13800005104", NOW);
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let run_id = runtime.block_on(start_detached(&env, profile.id));
    push_chapter_and_video(&env, 2000);
    env.push_ok(&media_status_json("dtoken-old", 2000));
    env.push_ok(&false_report());
    env.push_ok(&false_report());
    env.push_ok(&false_report());
    env.push_ok(&passed_report(1200, 2000));
    let sleeper = Arc::new(RecordingSleeper::new());
    let units: Vec<f64> = (0..20).map(|i| f64::from((i * 37) % 10) / 10.0).collect();
    let random = SeqRandom::new(&units);
    let options = options_for(&config, sleeper.clone(), random);
    let result = runtime.block_on(async {
        let mut ctx = env.context(NOW);
        run_study_with(&mut ctx, profile.id, &run_id, "fast-worker", &options).await
    });
    let status = result.unwrap();
    assert_eq!(status.state, ContractRunState::Done);
    let reports = env.media_report_calls();
    assert_eq!(reports.len(), 4);
    assert!(reports.iter().all(|call| report_isdrag(call) == 3));

    let waits = sleeper.waits();
    assert_eq!(waits.len(), 3);
    assert!(waits.iter().all(|hop| (5..=15).contains(hop)));
    assert!(
        waits.iter().any(|hop| *hop != waits[0]),
        "hop 必须随随机源变化"
    );

    let ms_waits = sleeper.ms_waits();
    assert!(!ms_waits.is_empty());
    assert!(ms_waits.iter().all(|ms| *ms <= 1000));
    assert!(
        ms_waits.iter().any(|ms| *ms != ms_waits[0]),
        "jitter 必须在 0..=jitter_ms 内变化"
    );

    let mut expected = 0u32;
    assert_eq!(report_playing(&reports[0]), 0);
    for (index, call) in reports.iter().enumerate().skip(1) {
        let hop_unit = units[(index - 1) * 4 + 2];
        let speed_unit = units[(index - 1) * 4 + 3];
        let hop = 5 + (hop_unit * 11.0).floor() as u32;
        let speed = 8.0 + speed_unit * 8.0;
        assert_eq!(waits[index - 1], hop);
        assert!((8.0..=16.0).contains(&speed));
        expected += (f64::from(hop) * speed).round() as u32;
        assert_eq!(report_playing(call), expected.min(2000));
    }
    assert!(expected > 0);
}

#[test]
fn instant_mode_sends_single_full_duration_probe_after_delay() {
    let mut config = Config::default();
    config.study.video.mode = VideoMode::Instant;
    config.study.video.instant_probe = true;
    config.study.video.jitter_ms = 0;
    let env = Env::with_config("instant-success", config.clone());
    let profile = env.create_profile("13800005105", NOW);
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let run_id = runtime.block_on(start_detached(&env, profile.id));
    push_chapter_and_video(&env, 60);
    env.push_ok(&media_status_json("dtoken-old", 60));
    env.push_ok(&passed_report(60, 60));
    let sleeper = Arc::new(RecordingSleeper::new());
    let options = options_for(&config, sleeper.clone(), SeqRandom::constant(0.0));
    let result = runtime.block_on(async {
        let mut ctx = env.context(NOW);
        run_study_with(&mut ctx, profile.id, &run_id, "instant-worker", &options).await
    });
    let status = result.unwrap();
    assert_eq!(status.state, ContractRunState::Done);
    let reports = env.media_report_calls();
    assert_eq!(reports.len(), 1);
    assert_eq!(report_isdrag(&reports[0]), 4);
    assert_eq!(report_playing(&reports[0]), 60);
    assert_eq!(
        sleeper.ms_waits(),
        vec![500],
        "0.0 映射到 500ms 随机延迟下界"
    );
    let checkpoint = env.run_checkpoint(&run_id);
    assert_eq!(checkpoint["task_points"][0]["instant_probed"], true);
}

#[test]
fn explicit_instant_with_probe_disabled_uses_fast_without_isdrag_4() {
    let mut config = Config::default();
    config.study.video.mode = VideoMode::Instant;
    config.study.video.instant_probe = false;
    config.study.video.jitter_ms = 0;
    let env = Env::with_config("instant-probe-off", config.clone());
    let profile = env.create_profile("13800005111", NOW);
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let run_id = runtime.block_on(start_detached(&env, profile.id));
    push_chapter_and_video(&env, 60);
    env.push_ok(&media_status_json("dtoken-old", 60));
    env.push_ok(&passed_report(0, 60));
    let sleeper = Arc::new(RecordingSleeper::new());
    let options = options_for(&config, sleeper.clone(), SeqRandom::constant(0.0));
    let result = runtime.block_on(async {
        let mut ctx = env.context(NOW);
        run_study_with(&mut ctx, profile.id, &run_id, "probe-off-worker", &options).await
    });
    let status = result.unwrap();
    assert_eq!(status.state, ContractRunState::Done);
    let reports = env.media_report_calls();
    assert_eq!(reports.len(), 1);
    assert_eq!(report_isdrag(&reports[0]), 3, "禁用探针不得发 isdrag=4");
    assert_eq!(report_playing(&reports[0]), 0);
    assert!(
        sleeper.ms_waits().is_empty(),
        "直接走 fast，不做 instant 探针前延迟"
    );
    let checkpoint = env.run_checkpoint(&run_id);
    assert_ne!(checkpoint["task_points"][0]["instant_probed"], true);
}

#[test]
fn explicit_instant_with_probe_enabled_probes_once_then_falls_back_to_fast() {
    let mut config = Config::default();
    config.study.video.mode = VideoMode::Instant;
    config.study.video.instant_probe = true;
    config.study.video.jitter_ms = 0;
    let env = Env::with_config("instant-fallback", config.clone());
    let profile = env.create_profile("13800005106", NOW);
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let run_id = runtime.block_on(start_detached(&env, profile.id));
    env.push_ok(&chapter_html(&["1001"]));
    push_card_page(&env, &video_card(VIDEO_OBJECT, VIDEO_JOB, 100));
    env.push_ok(&media_status_json("dtoken-old", 100));
    env.push_ok(&false_report());
    env.push_ok(&false_report());
    env.push_ok(&passed_report(80, 100));
    let sleeper = Arc::new(RecordingSleeper::new());
    let options = options_for(&config, sleeper.clone(), SeqRandom::constant(0.0));
    let result = runtime.block_on(async {
        let mut ctx = env.context(NOW);
        run_study_with(
            &mut ctx,
            profile.id,
            &run_id,
            "instant-fallback-worker",
            &options,
        )
        .await
    });
    let status = result.unwrap();
    assert_eq!(status.state, ContractRunState::Done);
    let reports = env.media_report_calls();
    assert_eq!(reports.len(), 3);
    assert_eq!(report_isdrag(&reports[0]), 4);
    assert_eq!(report_playing(&reports[0]), 100);
    assert_eq!(
        report_isdrag(&reports[1]),
        3,
        "instant 失败后回退 fast，不二次探针"
    );
    assert_eq!(report_playing(&reports[1]), 48);
    assert_eq!(report_isdrag(&reports[2]), 3);
    assert_eq!(report_playing(&reports[2]), 96);
    assert_eq!(sleeper.ms_waits(), vec![500], "仅 instant 探针前有延迟");
    assert_eq!(sleeper.waits(), vec![30, 30], "默认 hop 30s、倍速 1.6x");

    assert_eq!(reports.iter().filter(|c| report_isdrag(c) == 4).count(), 1);
}

#[test]
fn instant_mode_is_video_only_audio_uses_fast_report() {
    let mut config = Config::default();
    config.study.video.mode = VideoMode::Instant;
    config.study.video.instant_probe = true;
    config.study.video.jitter_ms = 0;
    let env = Env::with_config("instant-audio", config.clone());
    let profile = env.create_profile("13800005107", NOW);
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let run_id = runtime.block_on(start_detached(&env, profile.id));
    env.push_ok(&chapter_html(&["1001"]));
    push_card_page(&env, &audio_card(AUDIO_OBJECT, AUDIO_JOB, 100));
    env.push_ok(&media_status_json("dtoken-audio", 100));
    env.push_ok(&passed_report(0, 100));
    let sleeper = Arc::new(RecordingSleeper::new());
    let options = options_for(&config, sleeper.clone(), SeqRandom::constant(0.0));
    let result = runtime.block_on(async {
        let mut ctx = env.context(NOW);
        run_study_with(&mut ctx, profile.id, &run_id, "audio-worker", &options).await
    });
    let status = result.unwrap();
    assert_eq!(status.state, ContractRunState::Done);
    let reports = env.media_report_calls();
    assert_eq!(reports.len(), 1);
    assert_eq!(report_isdrag(&reports[0]), 3);
    assert_eq!(report_playing(&reports[0]), 0);
    assert_eq!(form_value(&reports[0], "dtype"), "Audio");
    assert!(sleeper.ms_waits().is_empty());
}

#[test]
fn instant_probe_fails_closed_only_when_ispassed_true() {
    let mut config = Config::default();
    config.study.video.mode = VideoMode::Instant;
    config.study.video.instant_probe = true;
    config.study.video.jitter_ms = 0;
    let env = Env::with_config("instant-not-passed", config.clone());
    let profile = env.create_profile("13800005108", NOW);
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let run_id = runtime.block_on(start_detached(&env, profile.id));
    push_chapter_and_video(&env, 60);
    env.push_ok(&media_status_json("dtoken-old", 60));
    // instant 探针返回 isPassed=false 且 playTime 伪装为满时长：不得通过。
    env.push_ok(&false_report());
    // 回退 fast 后，用完 duration 时 isPassed 仍为 false，必须 fail-closed。
    env.push_ok(&false_report());
    let sleeper = Arc::new(RecordingSleeper::new());
    let options = options_for(&config, sleeper.clone(), SeqRandom::constant(0.999));
    let result = runtime.block_on(async {
        let mut ctx = env.context(NOW);
        run_study_with(
            &mut ctx,
            profile.id,
            &run_id,
            "instant-fail-worker",
            &options,
        )
        .await
    });
    let err = result.unwrap_err();
    assert_eq!(err.code(), ErrorCode::Conflict);
    let reports = env.media_report_calls();
    assert!(reports.len() >= 2);
    assert_eq!(reports.iter().filter(|c| report_isdrag(c) == 4).count(), 1);
    let checkpoint = env.run_checkpoint(&run_id);
    assert_eq!(checkpoint["task_points"][0]["status"], "pending");
}

#[test]
fn default_fast_reaching_duration_without_ispassed_fails_closed() {
    let config = Config::default();
    assert_eq!(config.study.video.mode, VideoMode::Fast);
    assert!(!config.study.video.instant_probe);
    let env = Env::with_config("default-fast-not-passed", config.clone());
    let profile = env.create_profile("13800005120", NOW);
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let run_id = runtime.block_on(start_detached(&env, profile.id));
    push_chapter_and_video(&env, 100);
    env.push_ok(&media_status_json("dtoken-old", 100));
    env.push_ok(&false_report());
    // 默认 fast 推进到 duration 边界，平台仍未返回 isPassed=true：必须 fail-closed。
    env.push_ok(&false_report());
    let sleeper = Arc::new(RecordingSleeper::new());
    let options = options_for(&config, sleeper.clone(), SeqRandom::constant(0.999));
    let result = runtime.block_on(async {
        let mut ctx = env.context(NOW);
        run_study_with(&mut ctx, profile.id, &run_id, "default-fast-fail", &options).await
    });
    let err = result.unwrap_err();
    assert_eq!(err.code(), ErrorCode::Conflict);
    let reports = env.media_report_calls();
    assert_eq!(reports.len(), 2);
    assert!(
        reports.iter().all(|call| report_isdrag(call) == 3),
        "默认 fast 不发 isdrag=4"
    );
    assert_eq!(report_playing(&reports[0]), 0);
    assert_eq!(report_playing(&reports[1]), 100, "fast 达到 duration");
    assert_eq!(
        sleeper.waits(),
        vec![90],
        "默认 hop 上限 90s、倍速上限 2.0x"
    );
    let run = env.open_store().run(&run_id).unwrap().unwrap();
    assert_eq!(run.state, RunState::Failed);
    let checkpoint = env.run_checkpoint(&run_id);
    assert_eq!(checkpoint["task_points"][0]["status"], "pending");
    assert_ne!(checkpoint["task_points"][0]["instant_probed"], true);
}

#[test]
fn instant_probe_403_and_9010_recovery_does_not_probe_again() {
    for (tag, reject_403) in [("403", true), ("9010", false)] {
        let mut config = Config::default();
        config.study.video.mode = VideoMode::Instant;
        config.study.video.instant_probe = true;
        config.study.video.jitter_ms = 0;
        config.study.video.auto_solve = false;
        let env = Env::with_config(&format!("instant-recovery-{tag}"), config.clone());
        let profile = env.create_profile("13800005109", NOW);
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let run_id = runtime.block_on(start_detached(&env, profile.id));
        push_chapter_and_video(&env, 60);
        env.push_ok(&media_status_json("dtoken-old", 60));
        if reject_403 {
            env.push(status_reply(403, &marked_403_body()));
        } else {
            env.push_ok(&body_9010());
        }
        env.push_binary(antispider_png(), None);
        let sleeper = Arc::new(RecordingSleeper::new());
        let options = options_for(&config, sleeper.clone(), SeqRandom::constant(0.0));
        let first = runtime.block_on(async {
            let mut ctx = env.context(NOW);
            run_study_with(&mut ctx, profile.id, &run_id, "instant-recover", &options).await
        });
        let waiting = first.unwrap();
        assert_eq!(waiting.state, ContractRunState::Waiting);
        assert_eq!(waiting.waiting_reason, Some(PauseKind::Captcha));
        let reports = env.media_report_calls();
        assert_eq!(reports.len(), 1);
        assert_eq!(report_isdrag(&reports[0]), 4);
        assert_eq!(report_playing(&reports[0]), 60);

        let challenge_id = env.first_challenge_id();
        env.push(redirect("https://mooc1.chaoxing.com/after-verify"));
        let answered = runtime
            .block_on(invoke_at(
                &env,
                Some(profile.id),
                "captcha.answer",
                captcha_answer_args(&challenge_id, "Z9Q7"),
                NOW + 1,
            ))
            .unwrap();
        assert_eq!(answered["state"], "consumed");

        env.push_ok(&media_status_json("dtoken-new", 60));
        env.push_ok(&passed_report(0, 60));
        let resumed = runtime
            .block_on(invoke_at(
                &env,
                Some(profile.id),
                "run.resume",
                json!({"run": run_id}),
                NOW + 2,
            ))
            .unwrap();
        let resumed: JobStatus = serde_json::from_value(resumed).unwrap();
        assert_eq!(resumed.state, ContractRunState::Done, "{tag}");
        let reports = env.media_report_calls();
        assert_eq!(reports.len(), 2, "{tag}");
        assert_eq!(report_isdrag(&reports[0]), 4);
        assert_eq!(report_isdrag(&reports[1]), 3, "恢复后不得再次 instant");
        assert_eq!(report_playing(&reports[1]), 0);
        assert!(reports[0].url.ends_with("/dtoken-old"));
        assert!(reports[1].url.ends_with("/dtoken-new"));
    }
}

#[test]
fn auto_solve_http_success_consumes_challenge_refreshes_dtoken_and_reports_once() {
    let mock = MockSolver::start(vec![SolverReply::Answer("ANS7K3Q".to_string())]);
    let config = http_solver_config(VideoMode::Standard, mock.url(), 5000, true);
    let env = Env::with_config("auto-success", config);
    let profile = env.create_profile("13800005110", NOW);
    env.push_ok(&one_course());
    env.push_ok(&chapter_html(&["1001"]));
    push_card_page(&env, &video_card(VIDEO_OBJECT, VIDEO_JOB, 60));
    env.push_ok(&media_status_json("dtoken-old", 60));
    env.push(status_reply(403, &marked_403_body()));
    env.push_binary(antispider_png(), None);
    env.push(redirect("https://mooc1.chaoxing.com/after-verify"));
    env.push_ok(&media_status_json("dtoken-new", 60));
    env.push_ok(&passed_report(0, 60));
    let out = tokio::runtime::Runtime::new()
        .unwrap()
        .block_on(invoke(
            &env,
            profile.id,
            "study.start",
            json!({"course": "数据结构"}),
        ))
        .unwrap();
    let status: JobStatus = serde_json::from_value(out).unwrap();
    assert_eq!(status.state, ContractRunState::Done);
    assert_eq!(mock.request_count(), 1);
    let challenge_id = env.first_challenge_id();
    let row = env.challenge_row(&challenge_id);
    assert_eq!(row.state, CaptchaState::Consumed);
    assert_eq!(row.attempts, 0);
    let verify = env.verify_calls();
    assert_eq!(verify.len(), 1);
    assert_eq!(form_value(&verify[0], "ucode"), "ANS7K3Q");
    let reports = env.media_report_calls();
    assert_eq!(
        reports.len(),
        2,
        "刷新 dtoken 后只新报一次，不重放旧 payload"
    );
    assert!(reports[0].url.ends_with("/dtoken-old"));
    assert!(reports[1].url.ends_with("/dtoken-new"));
    assert_eq!(env.status_calls(), 2, "恢复后必须重新取 ananas/status");
    assert_eq!(env.count("SELECT COUNT(*) FROM captchas"), 1);
    let events: String = {
        let conn = rusqlite::Connection::open(&env.db_path).unwrap();
        conn.query_row(
            "SELECT COALESCE(group_concat(payload, ''), '') FROM events",
            [],
            |row| row.get(0),
        )
        .unwrap()
    };
    assert!(!events.contains("ANS7K3Q"));
    assert!(!env
        .open_store()
        .run(&status.run_id)
        .unwrap()
        .unwrap()
        .checkpoint
        .contains("ANS7K3Q"));
    env.assert_db_has_no_secret("ANS7K3Q");
}

#[test]
fn auto_solve_rejected_answer_increments_attempts_then_retry_passes() {
    let mock = MockSolver::start(vec![
        SolverReply::Answer("BAD1".to_string()),
        SolverReply::Answer("ANS7K3Q".to_string()),
    ]);
    let config = http_solver_config(VideoMode::Standard, mock.url(), 5000, true);
    let env = Env::with_config("auto-retry-pass", config.clone());
    let profile = env.create_profile("13800005111", NOW);
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let run_id = runtime.block_on(start_detached(&env, profile.id));
    push_chapter_and_video(&env, 60);
    env.push_ok(&media_status_json("dtoken-old", 60));
    env.push(status_reply(403, &marked_403_body()));
    env.push_binary(antispider_png(), None);
    env.push(status_reply(202, ""));
    env.push(redirect("https://mooc1.chaoxing.com/after-verify"));
    env.push_ok(&media_status_json("dtoken-new", 60));
    env.push_ok(&passed_report(0, 60));
    let sleeper = Arc::new(RecordingSleeper::new());
    let options = options_for(&config, sleeper.clone(), SeqRandom::constant(0.0));
    let result = runtime.block_on(async {
        let mut ctx = env.context(NOW);
        run_study_with(&mut ctx, profile.id, &run_id, "auto-retry", &options).await
    });
    let status = result.unwrap();
    assert_eq!(status.state, ContractRunState::Done);
    assert_eq!(
        mock.request_count(),
        2,
        "错答后重试同一 challenge，只再调用一次 solver"
    );
    let challenge_id = env.first_challenge_id();
    let row = env.challenge_row(&challenge_id);
    assert_eq!(row.state, CaptchaState::Consumed);
    assert_eq!(row.attempts, 1, "一次错答只增加一次 attempts");
    let verify = env.verify_calls();
    assert_eq!(verify.len(), 2);
    assert_eq!(form_value(&verify[0], "ucode"), "BAD1");
    assert_eq!(form_value(&verify[1], "ucode"), "ANS7K3Q");
    let waits = sleeper.waits();
    assert_eq!(waits.len(), 1);
    assert!((1..=3).contains(&waits[0]), "错答间随机等待 1-3s");
    assert_eq!(env.media_report_calls().len(), 2);
    env.assert_db_has_no_secret("BAD1");
    env.assert_db_has_no_secret("ANS7K3Q");
}

#[test]
fn auto_solve_wrong_answers_exhaust_attempts_and_never_mark_passed() {
    let mock = MockSolver::start(vec![
        SolverReply::Answer("BAD1".to_string()),
        SolverReply::Answer("BAD2".to_string()),
        SolverReply::Answer("BAD3".to_string()),
    ]);
    let config = http_solver_config(VideoMode::Standard, mock.url(), 5000, true);
    let env = Env::with_config("auto-exhaust", config.clone());
    let profile = env.create_profile("13800005112", NOW);
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let run_id = runtime.block_on(start_detached(&env, profile.id));
    push_chapter_and_video(&env, 60);
    env.push_ok(&media_status_json("dtoken-old", 60));
    env.push(status_reply(403, &marked_403_body()));
    env.push_binary(antispider_png(), None);
    for _ in 0..3 {
        env.push(status_reply(202, ""));
    }
    let sleeper = Arc::new(RecordingSleeper::new());
    let options = options_for(&config, sleeper.clone(), SeqRandom::constant(0.0));
    let result = runtime.block_on(async {
        let mut ctx = env.context(NOW);
        run_study_with(&mut ctx, profile.id, &run_id, "auto-exhaust", &options).await
    });
    let err = result.unwrap_err();
    assert_eq!(err.code(), ErrorCode::Conflict);
    assert_eq!(mock.request_count(), 3, "最多自动尝试剩余次数 3");
    let challenge_id = env.first_challenge_id();
    let row = env.challenge_row(&challenge_id);
    assert_eq!(row.state, CaptchaState::Failed);
    assert_eq!(row.attempts, 3);
    let verify = env.verify_calls();
    assert_eq!(verify.len(), 3);
    assert!(verify.iter().all(|call| call
        .form
        .iter()
        .any(|(k, v)| k == "ucode" && v.starts_with("BAD"))));
    let waits = sleeper.waits();
    assert_eq!(waits.len(), 2);
    assert!(waits.iter().all(|secs| (1..=3).contains(secs)));
    let run = env.open_store().run(&run_id).unwrap().unwrap();
    assert_eq!(run.state, RunState::Failed);
    let checkpoint = env.run_checkpoint(&run_id);
    assert_eq!(checkpoint["task_points"][0]["status"], "pending");
    assert_eq!(
        env.media_report_calls().len(),
        1,
        "耗尽后不刷新 dtoken、不重报"
    );
    env.assert_db_has_no_secret("BAD1");
    env.assert_db_has_no_secret("BAD2");
    env.assert_db_has_no_secret("BAD3");
}

#[test]
fn auto_solve_http_failure_releases_lease_and_keeps_waiting_without_spin() {
    let mock = MockSolver::start(vec![SolverReply::Status(500)]);
    let config = http_solver_config(VideoMode::Standard, mock.url(), 5000, true);
    let env = Env::with_config("auto-failure-wait", config.clone());
    let profile = env.create_profile("13800005113", NOW);
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let run_id = runtime.block_on(start_detached(&env, profile.id));
    push_chapter_and_video(&env, 60);
    env.push_ok(&media_status_json("dtoken-old", 60));
    env.push(status_reply(403, &marked_403_body()));
    env.push_binary(antispider_png(), None);
    let sleeper = Arc::new(RecordingSleeper::new());
    let options = options_for(&config, sleeper.clone(), SeqRandom::constant(0.0));
    let result = runtime.block_on(async {
        let mut ctx = env.context(NOW);
        run_study_with(&mut ctx, profile.id, &run_id, "auto-fail", &options).await
    });
    let status = result.unwrap();
    assert_eq!(status.state, ContractRunState::Waiting);
    assert_eq!(status.waiting_reason, Some(PauseKind::Captcha));
    assert_eq!(mock.request_count(), 1, "失败后不 spin 重试 solver");
    assert!(env.verify_calls().is_empty());
    let row = env.challenge_row(&env.first_challenge_id());
    assert_eq!(row.state, CaptchaState::Pending);
    assert_eq!(row.attempts, 0, "传输/策略失败不消耗答案次数");
    assert_eq!(row.lease_until, None, "立即释放 challenge solving 租约");
    assert_eq!(row.solver, "");
    let run = env.open_store().run(&run_id).unwrap().unwrap();
    assert_eq!(run.state, RunState::Waiting);
    assert_eq!(run.lease_owner, None);
}

#[test]
fn auto_solve_timeout_releases_lease_and_keeps_waiting_without_spin() {
    let mock = MockSolver::start(vec![SolverReply::Delay(
        Duration::from_millis(3_000),
        "ANS7K3Q".to_string(),
    )]);
    // 超时值留足余量，避免全量测试并行负载下 mock 线程尚未接收请求就触发客户端超时。
    let config = http_solver_config(VideoMode::Standard, mock.url(), 800, true);
    let env = Env::with_config("auto-timeout-wait", config.clone());
    let profile = env.create_profile("13800005114", NOW);
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let run_id = runtime.block_on(start_detached(&env, profile.id));
    push_chapter_and_video(&env, 60);
    env.push_ok(&media_status_json("dtoken-old", 60));
    env.push(status_reply(403, &marked_403_body()));
    env.push_binary(antispider_png(), None);
    let sleeper = Arc::new(RecordingSleeper::new());
    let options = options_for(&config, sleeper.clone(), SeqRandom::constant(0.0));
    let result = runtime.block_on(async {
        let mut ctx = env.context(NOW);
        run_study_with(&mut ctx, profile.id, &run_id, "auto-timeout", &options).await
    });
    let status = result.unwrap();
    assert_eq!(status.state, ContractRunState::Waiting);
    assert_eq!(status.waiting_reason, Some(PauseKind::Captcha));
    assert_eq!(mock.request_count(), 1);
    assert!(env.verify_calls().is_empty());
    let row = env.challenge_row(&env.first_challenge_id());
    assert_eq!(row.state, CaptchaState::Pending);
    assert_eq!(row.attempts, 0);
    assert_eq!(row.lease_until, None);
    assert_eq!(row.solver, "");
}

#[test]
fn auto_solve_disabled_skips_solver_and_keeps_manual_handoff() {
    let mock = MockSolver::start(vec![SolverReply::Answer("ANS7K3Q".to_string())]);
    let config = http_solver_config(VideoMode::Standard, mock.url(), 5000, false);
    let env = Env::with_config("auto-disabled", config.clone());
    let profile = env.create_profile("13800005115", NOW);
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let run_id = runtime.block_on(start_detached(&env, profile.id));
    push_chapter_and_video(&env, 60);
    env.push_ok(&media_status_json("dtoken-old", 60));
    env.push(status_reply(403, &marked_403_body()));
    env.push_binary(antispider_png(), None);
    let sleeper = Arc::new(RecordingSleeper::new());
    let options = options_for(&config, sleeper, SeqRandom::constant(0.0));
    let result = runtime.block_on(async {
        let mut ctx = env.context(NOW);
        run_study_with(&mut ctx, profile.id, &run_id, "auto-off", &options).await
    });
    let status = result.unwrap();
    assert_eq!(status.state, ContractRunState::Waiting);
    assert_eq!(status.waiting_reason, Some(PauseKind::Captcha));
    assert_eq!(mock.request_count(), 0, "auto_solve=false 不得调用 solver");
    assert!(env.verify_calls().is_empty());
    let row = env.challenge_row(&env.first_challenge_id());
    assert_eq!(row.state, CaptchaState::Pending);
    assert_eq!(row.lease_until, None);
}

#[test]
fn default_agent_solver_chain_hands_off_without_auto_verify() {
    let env = Env::new("default-agent-chain");
    let profile = env.create_profile("13800005116", NOW);
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let run_id = runtime.block_on(start_detached(&env, profile.id));
    push_chapter_and_video(&env, 60);
    env.push_ok(&media_status_json("dtoken-old", 60));
    env.push(status_reply(403, &marked_403_body()));
    env.push_binary(antispider_png(), None);
    let sleeper = Arc::new(RecordingSleeper::new());
    let options = options_for(&env.config, sleeper, SeqRandom::constant(0.0));
    let result = runtime.block_on(async {
        let mut ctx = env.context(NOW);
        run_study_with(&mut ctx, profile.id, &run_id, "agent-handoff", &options).await
    });
    let status = result.unwrap();
    assert_eq!(status.state, ContractRunState::Waiting);
    assert_eq!(status.waiting_reason, Some(PauseKind::Captcha));
    assert!(
        env.verify_calls().is_empty(),
        "默认 agent 链无外部 solver 调用"
    );
    let row = env.challenge_row(&env.first_challenge_id());
    assert_eq!(row.state, CaptchaState::Pending);
    assert_eq!(row.attempts, 0);
    assert_eq!(row.lease_until, None);
}

#[test]
fn auto_solve_lease_lost_after_solver_response_never_verifies_or_completes_real() {
    let mock = MockSolver::start(vec![SolverReply::Delay(
        Duration::from_millis(400),
        "ANS7K3Q".to_string(),
    )]);
    let config = http_solver_config(VideoMode::Standard, mock.url(), 5000, true);
    let env = Arc::new(Env::with_config("auto-lease-lost-real", config));
    let profile = env.create_profile("13800005118", NOW);
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let run_id = runtime.block_on(start_detached(&env, profile.id));
    push_chapter_and_video(&env, 60);
    env.push_ok(&media_status_json("dtoken-old", 60));
    env.push(status_reply(403, &marked_403_body()));
    env.push_binary(antispider_png(), None);
    let (sender, receiver) = mpsc::channel();
    let worker_env = Arc::clone(&env);
    let worker_run = run_id.clone();
    let profile_id = profile.id;
    thread::spawn(move || {
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let result = runtime.block_on(async {
            let mut ctx = worker_env.context(NOW);
            let sleeper = Arc::new(RecordingSleeper::new());
            let options = options_for(&worker_env.config, sleeper, SeqRandom::constant(0.0));
            run_study_with(&mut ctx, profile_id, &worker_run, "lease-worker", &options).await
        });
        let _ = sender.send(result);
    });
    let deadline = Instant::now() + Duration::from_secs(3);
    while mock.request_count() == 0 && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(mock.request_count(), 1, "solver 请求应已发出");
    let conn = rusqlite::Connection::open(&env.db_path).unwrap();
    conn.execute("UPDATE runs SET lease_until = 0 WHERE id = ?1", [&run_id])
        .unwrap();
    drop(conn);
    let result = receiver
        .recv_timeout(Duration::from_secs(5))
        .expect("worker 不得死锁");
    let err = result.unwrap_err();
    assert_eq!(err.code(), ErrorCode::Conflict);
    assert!(env.verify_calls().is_empty(), "租约丢失后不得 verify");
    assert_eq!(
        env.count("SELECT COUNT(*) FROM captchas WHERE state = 'consumed'"),
        0,
        "租约丢失后不得 complete"
    );
    assert_eq!(
        env.count("SELECT COUNT(*) FROM captchas WHERE state = 'failed'"),
        0
    );
    assert_eq!(env.count("SELECT COUNT(*) FROM captchas"), 1);
}
