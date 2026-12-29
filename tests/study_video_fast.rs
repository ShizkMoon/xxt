//! 视频快进（instant/fast/standard）、随机 hop/jitter、instant 单次探针与媒体 403/9010 自动过验证离线集成测试。
use serde_json::{Value, json};
use std::collections::{BTreeMap, VecDeque};
use std::io::{Read as _, Write as _};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::PathBuf;
use std::process;
use std::sync::atomic::{AtomicI64, AtomicU32, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::thread;
use std::time::{Duration, Instant};
use xxt::chaoxing::{Platform, RecordedCall, ReplayReply, ReplayTransport, encode_cookies};
use xxt::kernel::FixedClock;
use xxt::kernel::config::{Config, ConfigError, HttpSolverConfig, VideoConfig, VideoMode};
use xxt::kernel::dispatcher::{CommandRequest, Context, Dispatcher, InvocationSource};
use xxt::kernel::error::{ErrorCode, KernelError};
use xxt::kernel::gate::{Budget, Gate};
use xxt::kernel::registry::Registry;
use xxt::kernel::secrets::Secrets;
use xxt::kernel::solver::SolverChain;
use xxt::kernel::store::{Captcha, CaptchaState, NewProfile, Profile, RunState, Store};
use xxt::kernel::temp::TempRoot;
use xxt::packs::study::state::{TaskPoint, TaskStatus};
use xxt::packs::study::{RandomSource, RecordingSleeper, StudyOptions, run_study_with};
use xxt::proto::session::CookieJar;
use xxt::proto::transport::{BinaryResponse, Response};
use xxt::services::RuntimeServices;
use xxt_core::contract::v2::{JobStatus, PauseKind, RunState as ContractRunState};
const VIDEO_OBJECT: &str = "a0b1c2d3e4f5061728394a5b6c7d8e9f";
const VIDEO_JOB: &str = "1700000000000001";
const VIDEO_OTHER: &str = "nodeId_1-cpi_100000002&courseId=300000001";
const AUDIO_OBJECT: &str = "623f51133ef1586ee22726e5a46f3dd";
const AUDIO_JOB: &str = "1757474476564758";
const AUDIO_OTHER: &str = "nodeId_2-cpi_100000002&courseId=300000001";
const NOW: i64 = 1_760_000_000;
const PHONE: &str = "13800005101";
const BODY_403: &str = "<html><body>操作异常，请完成图片验证码</body></html>";
const BODY_9010: &str = "<html><body>错误码 9010 请完成验证码</body></html>";
const AFTER_VERIFY: &str = "https://mooc1.chaoxing.com/after-verify";
const FALSE_REPORT: &str = r#"{"isPassed":false,"videoTimeLimit":false,"hasJobLimit":false}"#;
const COURSE_HTML: &str = r#"<!doctype html><html><body><div class="course-card"><a href="https://mooc1.chaoxing.com/visit/stucoursemiddle?courseid=23456789&clazzid=1122334&cpi=99">课程入口</a><span class="course-name" title="数据结构"></span><p class="line2 color3" title="张老师"></p></div></body></html>"#;
static NEXT_CASE: AtomicU32 = AtomicU32::new(0);
static NEXT_PROFILE: AtomicI64 = AtomicI64::new(0);
fn zero_budgets() -> [Budget; 6] {
    [Budget {
        min_interval_ms: 0,
        burst: 100,
        jitter_ms: 0,
    }; 6]
}
fn fresh_dir(tag: &str) -> PathBuf {
    let n = NEXT_CASE.fetch_add(1, Ordering::SeqCst);
    let dir = std::env::temp_dir().join(format!("xxt-sv-{}-{tag}-{n}", process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}
struct CaseDir(PathBuf);
impl Drop for CaseDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}
struct Env {
    db_path: PathBuf,
    secrets: Arc<Secrets>,
    replay: Arc<ReplayTransport>,
    services: Arc<RuntimeServices>,
    config: Config,
    cleaned: Mutex<Vec<i64>>,
    _dir: CaseDir,
}
impl Env {
    fn with_config(tag: &str, config: Config) -> Self {
        let dir = fresh_dir(tag);
        let db_path = dir.join("xxt.db");
        Store::open(&db_path).unwrap();
        let gate = Arc::new(Gate::new(Store::open(&db_path).unwrap()).with_budgets(zero_budgets()));
        let secrets = Arc::new(Secrets::load_or_create(dir.join("master.key")).unwrap());
        let replay = Arc::new(ReplayTransport::new(Vec::new()));
        let solvers = Arc::new(SolverChain::from_global_config(&config).unwrap());
        let platform = Arc::new(Platform::new(gate.clone(), secrets.clone(), replay.clone()));
        let services = RuntimeServices::new(gate, secrets.clone(), solvers, platform);
        let services = Arc::new(services);
        Self {
            db_path,
            secrets,
            replay,
            services,
            config,
            cleaned: Mutex::default(),
            _dir: CaseDir(dir),
        }
    }
    fn open_store(&self) -> Store {
        Store::open(&self.db_path).unwrap()
    }
    fn context(&self, now: i64) -> Context {
        let clock = Arc::new(FixedClock::new(now));
        let store = self.open_store();
        let root = TempRoot::new();
        let ctx = Context::new(store, root, clock, self.config.clone());
        ctx.with_services(self.services.clone())
    }
    fn push(&self, reply: ReplayReply) {
        self.replay.push(reply);
    }
    fn push_ok(&self, body: &str) {
        self.push(response(200, None, body));
    }
    fn push_binary(&self, body: Vec<u8>) {
        let response = BinaryResponse {
            status: 200,
            ..BinaryResponse::default()
        };
        self.push(ReplayReply::BinaryBody { response, body });
    }
    /// 推入章节页 + 视频任务卡页 + 旧 dtoken 的 ananas/status。
    fn push_lesson(&self, duration: u32) {
        self.push_ok(&chapter_html("1001"));
        push_card_page(self, &video_card(duration));
        self.push_ok(&media_status_json("dtoken-old", duration));
    }
    /// 媒体上报被 403 打码页拒绝，附验证码图片。
    fn push_403(&self) {
        self.push(status_reply(403, BODY_403));
        self.push_binary(antispider_png());
    }
    fn push_captcha(&self, duration: u32) {
        self.push_lesson(duration);
        self.push_403();
    }
    fn create_profile(&self, phone: &str, now: i64) -> Profile {
        let mut store = self.open_store();
        let map: BTreeMap<String, String> = [("_uid", "uid-study"), ("uf", "token-study")]
            .into_iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        let jar = CookieJar::from_map(map);
        let cookie_blob_enc = encode_cookies(&self.secrets, phone, &jar).unwrap();
        let new_profile = NewProfile {
            phone: phone.to_string(),
            name: String::new(),
            uid: "100000001".to_string(),
            fid: "678".to_string(),
            cookie_blob_enc,
        };
        let created = store.create_profile(new_profile, now).unwrap();
        let unique = 8_000_000
            + i64::from(process::id() % 1000) * 1000
            + NEXT_PROFILE.fetch_add(1, Ordering::SeqCst);
        let conn = rusqlite::Connection::open(&self.db_path).unwrap();
        conn.execute(
            "UPDATE profiles SET id=?1 WHERE id=?2",
            rusqlite::params![unique, created.id],
        )
        .unwrap();
        drop(conn);
        self.cleaned.lock().unwrap().push(unique);
        store.profile(unique).unwrap().unwrap()
    }
    fn query<T: rusqlite::types::FromSql>(&self, sql: &str) -> T {
        let conn = rusqlite::Connection::open(&self.db_path).unwrap();
        conn.query_row(sql, [], |row| row.get(0)).unwrap()
    }
    fn calls_matching(&self, needle: &str) -> Vec<RecordedCall> {
        let calls = self.replay.calls();
        calls
            .into_iter()
            .filter(|call| call.url.contains(needle))
            .collect()
    }
    fn media_report_calls(&self) -> Vec<RecordedCall> {
        self.calls_matching("multimedia/log")
    }
    fn verify_calls(&self) -> Vec<RecordedCall> {
        self.calls_matching("processVerify.ac")
    }
    fn status_calls(&self) -> usize {
        self.calls_matching("/ananas/status/").len()
    }
    fn challenge_row(&self, id: &str) -> Captcha {
        self.open_store().captcha(id).unwrap().unwrap()
    }
    fn first_challenge_id(&self) -> String {
        self.query("SELECT id FROM captchas LIMIT 1")
    }
    fn run_checkpoint(&self, run_id: &str) -> Value {
        let run = self.open_store().run(run_id).unwrap().unwrap();
        serde_json::from_str(&run.checkpoint).unwrap()
    }
    fn assert_db_has_no_secret(&self, needle: &str) {
        for path in [self.db_path.clone(), self.db_path.with_extension("db-wal")] {
            let leaked = std::fs::read(&path)
                .is_ok_and(|bytes| String::from_utf8_lossy(&bytes).contains(needle));
            assert!(!leaked, "答案不得写入数据库文件 {}", path.display());
        }
    }
}
impl Drop for Env {
    fn drop(&mut self) {
        let root = TempRoot::new().root().to_path_buf();
        for id in self.cleaned.lock().unwrap().iter() {
            for sub in ["assets", "staging"] {
                let path = root.join(sub).join(id.to_string());
                let _ = std::fs::remove_dir_all(&path);
                let _ = std::fs::remove_file(&path);
            }
        }
    }
}
fn response(status: u16, location: Option<&str>, body: &str) -> ReplayReply {
    ReplayReply::Response(Response {
        status,
        location: location.map(str::to_owned),
        body: body.to_string(),
        ..Default::default()
    })
}
fn status_reply(code: u16, body: &str) -> ReplayReply {
    response(code, None, body)
}
fn redirect(location: &str) -> ReplayReply {
    response(302, Some(location), "")
}
type CmdResult = Result<Value, KernelError>;
async fn invoke_at(env: &Env, id: Option<i64>, command: &str, args: Value, now: i64) -> CmdResult {
    let mut ctx = env.context(now);
    let mut request = CommandRequest::new(command, args, InvocationSource::Local);
    if let Some(id) = id {
        request = request.with_profile(id);
    }
    let dispatcher = Dispatcher::new(Registry::builtin_with(xxt::commands()).unwrap());
    dispatcher.invoke(&mut ctx, request).await
}
async fn invoke(env: &Env, id: i64, command: &str, args: Value) -> CmdResult {
    invoke_at(env, Some(id), command, args, NOW).await
}
fn run_cmd(env: &Env, profile_id: i64, command: &str, args: Value) -> CmdResult {
    let rt = tokio::runtime::Runtime::new().unwrap();
    rt.block_on(invoke(env, profile_id, command, args))
}
fn chapter_html(id: &str) -> String {
    format!(
        "<!doctype html><html><body><div class=\"chapter_item\"><a onclick=\"toOld('23456789', '{id}', '1122334',0)\">章节</a></div></body></html>"
    )
}
fn cards_html(attachments: &str) -> String {
    format!(
        "<!doctype html><html><body><script>mArg = \"\"; try {{ mArg = {{\"attachments\":[{attachments}]}}; }} catch(e) {{}}</script></body></html>"
    )
}
/// 当前任务卡发现固定请求 0..=6 共 7 页：带卡页之后补 6 页空卡。
fn push_card_page(env: &Env, attachments: &str) {
    env.push_ok(&cards_html(attachments));
    (1..=6).for_each(|_| env.push_ok(&cards_html("")));
}
fn video_card(duration: u32) -> String {
    format!(
        "{{\"job\":true,\"objectId\":\"{VIDEO_OBJECT}\",\"jobid\":\"{VIDEO_JOB}\",\"otherInfo\":\"{VIDEO_OTHER}\",\"property\":{{\"module\":\"insertvideo\",\"duration\":{duration}}}}}"
    )
}
fn audio_card(duration: u32) -> String {
    format!(
        "{{\"job\":true,\"objectId\":\"{AUDIO_OBJECT}\",\"jobid\":\"{AUDIO_JOB}\",\"otherInfo\":\"{AUDIO_OTHER}\",\"property\":{{\"module\":\"insertaudio\",\"duration\":{duration}}}}}"
    )
}
fn media_status_json(dtoken: &str, duration: u32) -> String {
    format!(r#"{{"status":"success","dtoken":"{dtoken}","duration":{duration}}}"#)
}
fn passed_report(play_time: u32, duration: u32) -> String {
    format!(r#"{{"isPassed":true,"playTime":{play_time},"duration":{duration}}}"#)
}
fn antispider_png() -> Vec<u8> {
    b"\x89PNG\r\n\x1a\n\x00\x00\x00\rIHDRantispider-test-body".to_vec()
}
fn captcha_answer_args(id: &str, answer: &str) -> Value {
    json!({"id": id, "input": {"schema_version": "xxt.solver-answer/v1", "challenge_id": id, "answer": answer}})
}
fn form_value<'a>(call: &'a RecordedCall, key: &str) -> &'a str {
    let pair = call
        .query
        .iter()
        .chain(call.form.iter())
        .find(|(k, _)| k == key);
    pair.map_or("", |(_, value)| value.as_str())
}
fn report_playing(call: &RecordedCall) -> u32 {
    form_value(call, "playingTime").parse().unwrap()
}
fn report_isdrag(call: &RecordedCall) -> u32 {
    form_value(call, "isdrag").parse().unwrap()
}
/// 可注入的确定性随机源：顺序弹出，耗尽后重复最后一个值。
struct SeqRandom(Mutex<VecDeque<f64>>, f64);
impl SeqRandom {
    fn new(values: &[f64]) -> Arc<Self> {
        let mut values = VecDeque::from(values.to_vec());
        let last = values.back().copied().unwrap_or(0.0);
        values.push_back(last);
        Arc::new(Self(Mutex::new(values), last))
    }
    fn constant(value: f64) -> Arc<Self> {
        Self::new(&[value])
    }
}
impl RandomSource for SeqRandom {
    fn unit(&self) -> f64 {
        let mut values = self.0.lock().unwrap();
        values.pop_front().unwrap_or(self.1)
    }
}
type Random = Arc<dyn RandomSource>;
fn options_for(config: &Config, sleeper: Arc<RecordingSleeper>, random: Random) -> StudyOptions {
    let mut options = StudyOptions::from_config(&config.study.video);
    options.sleeper = sleeper;
    options.random = random;
    options
}
async fn start_detached(env: &Env, profile_id: i64) -> String {
    env.push_ok(COURSE_HTML);
    let args = json!({"course": "数据结构", "detach": true});
    let created = invoke(env, profile_id, "study.start", args).await.unwrap();
    created["run_id"].as_str().unwrap().to_string()
}
fn standard_config() -> Config {
    let mut config = Config::default();
    config.study.video.mode = VideoMode::Standard;
    config
}
fn instant(probe: bool) -> Config {
    let mut config = Config::default();
    config.study.video.mode = VideoMode::Instant;
    config.study.video.instant_probe = probe;
    config.study.video.jitter_ms = 0;
    config
}
fn auto_config(mock: &MockSolver, timeout_ms: u64, auto_solve: bool) -> Config {
    let mut config = standard_config();
    config.study.video.jitter_ms = 0;
    config.study.video.auto_solve = auto_solve;
    config.solver.chain = vec!["http:mock".to_string(), "agent".to_string()];
    let http = HttpSolverConfig {
        url: mock.url(),
        timeout_ms,
        ..Default::default()
    };
    config.solver.http.insert("mock".to_string(), http);
    config
}
/// 回环 HTTP Solver mock：按脚本返回答案、HTTP 错误或延迟响应，并记录收到的请求。
enum SolverReply {
    Answer(String),
    Status(u16),
    Delay(Duration, String),
}
struct MockSolver {
    addr: SocketAddr,
    requests: Arc<Mutex<Vec<Value>>>,
}
fn answers(values: &[&str]) -> Vec<SolverReply> {
    values
        .iter()
        .map(|a| SolverReply::Answer(a.to_string()))
        .collect()
}
fn answer_payload(request: &Value, answer: &str) -> String {
    let id = request["challenge_id"].as_str().unwrap_or("");
    let payload =
        json!({"schema_version": "xxt.solver-answer/v1", "challenge_id": id, "answer": answer});
    payload.to_string()
}
impl MockSolver {
    fn start(replies: Vec<SolverReply>) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let replies = Arc::new(Mutex::new(VecDeque::from(replies)));
        let requests = Arc::new(Mutex::new(Vec::new()));
        let requests_q = Arc::clone(&requests);
        thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { break };
                let raw = read_http_request(&mut stream);
                let split = raw.windows(4).position(|w| w == b"\r\n\r\n");
                let body = &raw[split.unwrap_or(raw.len())..];
                let req: Value = serde_json::from_slice(body).unwrap_or(Value::Null);
                requests_q.lock().unwrap().push(req.clone());
                let reply = replies.lock().unwrap().pop_front();
                let reply = reply.unwrap_or_else(|| SolverReply::Answer("DEFAULT1".into()));
                let (status, payload) = match reply {
                    SolverReply::Answer(a) => (200, answer_payload(&req, &a)),
                    SolverReply::Status(code) => (code, "{\"error\":\"mock\"}".into()),
                    SolverReply::Delay(d, a) => {
                        thread::sleep(d);
                        (200, answer_payload(&req, &a))
                    }
                };
                let head = format!(
                    "HTTP/1.1 {status} X\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    payload.len()
                );
                let _ = stream.write_all(format!("{head}{payload}").as_bytes());
                let _ = stream.flush();
            }
        });
        Self { addr, requests }
    }
    fn url(&self) -> String {
        format!("http://{}/solve", self.addr)
    }
    fn request_count(&self) -> usize {
        self.requests.lock().unwrap().len()
    }
}
fn read_http_request(stream: &mut TcpStream) -> Vec<u8> {
    let timeout = Some(Duration::from_secs(5));
    stream.set_read_timeout(timeout).unwrap();
    let (mut data, mut buf) = (Vec::new(), [0u8; 4096]);
    loop {
        match stream.read(&mut buf) {
            Ok(0) | Err(_) => break,
            Ok(n) => data.extend_from_slice(&buf[..n]),
        }
        let Some(pos) = data.windows(4).position(|w| w == b"\r\n\r\n") else {
            continue;
        };
        let end = pos + 4;
        let head = String::from_utf8_lossy(&data[..end]).to_ascii_lowercase();
        let len = head
            .lines()
            .find_map(|l| {
                l.strip_prefix("content-length:")
                    .and_then(|v| v.trim().parse().ok())
            })
            .unwrap_or(0usize);
        while data.len() < end + len {
            match stream.read(&mut buf) {
                Ok(0) | Err(_) => break,
                Ok(n) => data.extend_from_slice(&buf[..n]),
            }
        }
        break;
    }
    data
}
/// 一次 detached 运行：回放平台 + 独立 profile + runtime + 注入 sleeper/random 的 worker 选项。
struct Case {
    env: Arc<Env>,
    profile: i64,
    rt: tokio::runtime::Runtime,
    run: String,
    sleep: Arc<RecordingSleeper>,
    opts: StudyOptions,
}
impl Case {
    fn new(tag: &str, config: &Config, random: Random) -> Self {
        let env = Arc::new(Env::with_config(tag, config.clone()));
        let profile = env.create_profile(PHONE, NOW).id;
        let rt = tokio::runtime::Runtime::new().unwrap();
        let run = rt.block_on(start_detached(&env, profile));
        let sleep = Arc::new(RecordingSleeper::new());
        let opts = options_for(config, sleep.clone(), random);
        Self {
            env,
            profile,
            rt,
            run,
            sleep,
            opts,
        }
    }
    fn go(&self) -> Result<JobStatus, KernelError> {
        let mut ctx = self.env.context(NOW);
        let fut = run_study_with(&mut ctx, self.profile, &self.run, "worker", &self.opts);
        self.rt.block_on(fut)
    }
    fn done(&self) -> JobStatus {
        let status = self.go().unwrap();
        assert_eq!(status.state, ContractRunState::Done);
        status
    }
    fn cmd(&self, cmd: &str, args: Value, now: i64) -> Value {
        let p = Some(self.profile);
        let out = self.rt.block_on(invoke_at(&self.env, p, cmd, args, now));
        out.unwrap()
    }
    fn reports(&self) -> Vec<RecordedCall> {
        self.env.media_report_calls()
    }
    fn challenge(&self) -> Captcha {
        self.env.challenge_row(&self.env.first_challenge_id())
    }
}
fn case(tag: &str, config: &Config, unit: f64) -> Case {
    Case::new(tag, config, SeqRandom::constant(unit))
}
macro_rules! same {
    ($($l:expr => $r:expr),+ $(,)?) => {
        $(assert_eq!($l, $r, stringify!($l));)+
    };
}
macro_rules! holds {
    ($($c:expr),+ $(,)?) => {
        $(assert!($c, stringify!($c));)+
    };
}
macro_rules! same_msg {
    ($($l:expr => $r:expr),+ ; $msg:literal) => {
        $(assert_eq!($l, $r, $msg);)+
    };
}
macro_rules! eq_msg {
    ($l:expr => $r:expr, $m:expr) => {
        assert_eq!($l, $r, "{}", $m);
    };
}
macro_rules! assert_defaults {
    ($v:expr, $mode:expr, $probe:expr) => {
        same!($v.mode => $mode, $v.speed_min => 1.6, $v.speed_max => 2.0, $v.hop_min_secs => 30);
        same!($v.hop_max_secs => 90, $v.jitter_ms => 2000, $v.auto_solve => true, $v.instant_probe => $probe);
    };
}
fn assert_reports(reports: &[RecordedCall], expected: &[(u32, u32)]) {
    assert_eq!(reports.len(), expected.len(), "媒体上报条数");
    for (index, (call, (drag, play))) in reports.iter().zip(expected).enumerate() {
        assert_eq!(report_isdrag(call), *drag, "reports[{index}] isdrag");
        assert_eq!(report_playing(call), *play, "reports[{index}] playingTime");
    }
}
fn assert_waiting_captcha(status: &JobStatus) {
    same!(status.state => ContractRunState::Waiting, status.waiting_reason => Some(PauseKind::Captcha));
}

#[test]
fn video_config_defaults_are_conservative_fast_and_from_config_maps_every_field() {
    assert_eq!(VideoMode::default(), VideoMode::Fast);
    let defaults = VideoConfig::default();
    assert_defaults!(defaults, VideoMode::Fast, false);
    assert_defaults!(StudyOptions::default(), VideoMode::Fast, false);
    assert_defaults!(StudyOptions::from_config(&defaults), VideoMode::Fast, false);
    let legacy = Config::from_toml("[study.video]\nmode = \"instant\"\n").unwrap();
    assert_defaults!(legacy.study.video, VideoMode::Instant, false);
    assert!(!StudyOptions::from_config(&legacy.study.video).instant_probe);
    let partial = Config::from_toml("[study.video]\nmode = \"fast\"\n").unwrap();
    assert_eq!(partial.study.video, VideoConfig::default());
    for probe in [true, false] {
        let text = format!("[study.video]\nmode = \"instant\"\ninstant_probe = {probe}\n");
        let cfg = Config::from_toml(&text).unwrap();
        same!(cfg.study.video.instant_probe => probe, StudyOptions::from_config(&cfg.study.video).instant_probe => probe);
    }
    let high = "[study.video]\nspeed_min=1.0\nspeed_max=64.0\nhop_min_secs=1\nhop_max_secs=90\njitter_ms=3000\n";
    let bounds = Config::from_toml(high).unwrap();
    let v = &bounds.study.video;
    same!(v.speed_min => 1.0, v.speed_max => 64.0, v.hop_min_secs => 1, v.hop_max_secs => 90, v.jitter_ms => 3000);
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
        same_msg!(matches!(err, ConfigError::Invalid { .. }) => true; "非法视频配置必须报 Config 错误：{bad} -> {err}");
    }
}
#[test]
fn old_checkpoint_without_instant_probed_decodes_as_unprobed() {
    let legacy = r#"{"key":"video-1","kind":"video","knowledge_id":"1001","object_id":"obj","jobid":"job","other_info":"nodeId_1","status":"pending"}"#;
    let point: TaskPoint = serde_json::from_str(legacy).unwrap();
    holds!(!point.instant_probed);
    same!(point.reports => 0, point.status => TaskStatus::Pending);
}
#[test]
fn production_study_start_reads_configured_standard_mode() {
    for entry in ["start", "resume"] {
        let env = Env::with_config(&format!("wiring-standard-{entry}"), standard_config());
        let profile = env.create_profile(PHONE, NOW);
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let start = entry == "start";
        let run_id = (!start).then(|| runtime.block_on(start_detached(&env, profile.id)));
        if start {
            env.push_ok(COURSE_HTML);
        }
        env.push_lesson(60);
        env.push_ok(&passed_report(0, 60));
        let (command, args) = match &run_id {
            Some(id) => ("run.resume", json!({"run": id})),
            None => ("study.start", json!({"course": "数据结构"})),
        };
        let out = run_cmd(&env, profile.id, command, args).unwrap();
        let status: JobStatus = serde_json::from_value(out).unwrap();
        assert_eq!(status.state, ContractRunState::Done, "{entry}");
        assert_reports(&env.media_report_calls(), &[(3, 0)]);
    }
}
#[test]
fn standard_mode_is_fixed_1x_without_instant_or_jitter() {
    let w = case("standard-1x", &standard_config(), 0.999);
    w.env.push_lesson(100);
    w.env.push_ok(FALSE_REPORT);
    w.env.push_ok(&passed_report(15, 100));
    w.done();
    same_msg!(report_playing(&w.reports()[1]) => 90; "standard 固定 1x，默认 hop 上限 90s 只推进 90s");
    assert_reports(&w.reports(), &[(3, 0), (3, 90)]);
    assert!(w.sleep.ms_waits().is_empty(), "standard 不注入毫秒抖动");
    assert_eq!(w.sleep.waits(), vec![90]);
}
#[test]
fn fast_mode_honors_random_speed_hop_and_jitter_ranges() {
    let toml = "[study.video]\nmode = \"fast\"\nspeed_min = 8.0\nspeed_max = 16.0\nhop_min_secs = 5\nhop_max_secs = 15\njitter_ms = 1000\n";
    let config = Config::from_toml(toml).unwrap();
    let units: Vec<f64> = (0..20).map(|i| f64::from((i * 37) % 10) / 10.0).collect();
    let w = Case::new("fast-ranges", &config, SeqRandom::new(&units));
    w.env.push_lesson(2000);
    (0..3).for_each(|_| w.env.push_ok(FALSE_REPORT));
    w.env.push_ok(&passed_report(1200, 2000));
    w.done();
    let reports = w.reports();
    let hops = w.sleep.waits();
    let jits = w.sleep.ms_waits();
    same!(reports.len() => 4, hops.len() => 3);
    holds!(reports.iter().all(|call| report_isdrag(call) == 3));
    holds!(hops.iter().all(|hop| (5..=15).contains(hop)));
    assert!(hops.iter().any(|h| *h != hops[0]), "hop 必须随随机源变化");
    holds!(!jits.is_empty(), jits.iter().all(|ms| *ms <= 1000));
    same_msg!(jits.iter().any(|j| *j != jits[0]) => true; "jitter 必须在 0..=jitter_ms 内变化");
    let mut expected = 0u32;
    same!(report_playing(&reports[0]) => 0);
    for (index, call) in reports.iter().enumerate().skip(1) {
        let hop_unit = units[(index - 1) * 4 + 2];
        let speed_unit = units[(index - 1) * 4 + 3];
        let hop = 5 + (hop_unit * 11.0).floor() as u32;
        let speed = 8.0 + speed_unit * 8.0;
        same!(hops[index - 1] => hop, (8.0..=16.0).contains(&speed) => true);
        expected += (f64::from(hop) * speed).round() as u32;
        same!(report_playing(call) => expected.min(2000));
    }
    holds!(expected > 0);
}
#[test]
fn instant_probe_modes_cover_success_disabled_and_fast_fallback() {
    for (tag, probe, play, expected, ms) in [
        ("instant-success", true, 60, vec![(4, 60)], vec![500]),
        ("instant-probe-off", false, 0, vec![(3, 0)], vec![]),
    ] {
        let w = case(tag, &instant(probe), 0.0);
        w.env.push_lesson(60);
        w.env.push_ok(&passed_report(play, 60));
        w.done();
        assert_reports(&w.reports(), &expected);
        let ms_msg = [
            "直接走 fast，不做 instant 探针前延迟",
            "0.0 映射到 500ms 随机延迟下界",
        ];
        assert_eq!(w.sleep.ms_waits(), ms, "{}", ms_msg[usize::from(probe)]);
        if !probe {
            assert_eq!(report_isdrag(&w.reports()[0]), 3, "禁用探针不得发 isdrag=4");
        }
        let checkpoint = w.env.run_checkpoint(&w.run);
        same!(checkpoint["task_points"][0]["instant_probed"] == true => probe);
    }
    let w = case("instant-fallback", &instant(true), 0.0);
    w.env.push_lesson(100);
    w.env.push_ok(FALSE_REPORT);
    w.env.push_ok(FALSE_REPORT);
    w.env.push_ok(&passed_report(80, 100));
    w.done();
    let reports = w.reports();
    same_msg!(report_isdrag(&reports[1]) => 3; "instant 失败后回退 fast，不二次探针");
    assert_reports(&reports, &[(4, 100), (3, 48), (3, 96)]);
    same!(reports.iter().filter(|c| report_isdrag(c) == 4).count() => 1);
    assert_eq!(w.sleep.ms_waits(), vec![500], "仅 instant 探针前有延迟");
    assert_eq!(w.sleep.waits(), vec![30, 30], "默认 hop 30s、倍速 1.6x");
}
#[test]
fn instant_mode_is_video_only_audio_uses_fast_report() {
    let w = case("instant-audio", &instant(true), 0.0);
    w.env.push_ok(&chapter_html("1001"));
    push_card_page(&w.env, &audio_card(100));
    w.env.push_ok(&media_status_json("dtoken-audio", 100));
    w.env.push_ok(&passed_report(0, 100));
    w.done();
    let reports = w.reports();
    assert_reports(&reports, &[(3, 0)]);
    same!(form_value(&reports[0], "dtype") => "Audio");
    holds!(w.sleep.ms_waits().is_empty());
}
#[test]
fn instant_and_default_fast_fail_closed_without_ispassed() {
    let w = case("instant-not-passed", &instant(true), 0.999);
    w.env.push_lesson(60);
    (0..2).for_each(|_| w.env.push_ok(FALSE_REPORT));
    let err = w.go().unwrap_err();
    same!(err.code() => ErrorCode::Conflict);
    let reports = w.reports();
    holds!(reports.len() >= 2);
    same!(reports.iter().filter(|c| report_isdrag(c) == 4).count() => 1);
    let checkpoint = w.env.run_checkpoint(&w.run);
    same!(checkpoint["task_points"][0]["status"] => "pending");
    let config = Config::default();
    same!(config.study.video.mode => VideoMode::Fast, config.study.video.instant_probe => false);
    let w = case("default-fast-not-passed", &config, 0.999);
    w.env.push_lesson(100);
    (0..2).for_each(|_| w.env.push_ok(FALSE_REPORT));
    let err = w.go().unwrap_err();
    same!(err.code() => ErrorCode::Conflict);
    let reports = w.reports();
    same!(reports.len() => 2, report_playing(&reports[0]) => 0);
    same_msg!(reports.iter().all(|call| report_isdrag(call) == 3) => true; "默认 fast 不发 isdrag=4");
    assert_eq!(report_playing(&reports[1]), 100, "fast 达到 duration");
    same_msg!(w.sleep.waits() => vec![90]; "默认 hop 上限 90s、倍速上限 2.0x");
    let run = w.env.open_store().run(&w.run).unwrap().unwrap();
    let checkpoint = w.env.run_checkpoint(&w.run);
    same!(run.state => RunState::Failed, checkpoint["task_points"][0]["status"] => "pending");
    assert_ne!(checkpoint["task_points"][0]["instant_probed"], true);
}

#[test]
fn instant_probe_403_and_9010_recovery_does_not_probe_again() {
    for (tag, reject_403) in [("403", true), ("9010", false)] {
        let mut config = instant(true);
        config.study.video.auto_solve = false;
        let w = case(&format!("instant-recovery-{tag}"), &config, 0.0);
        w.env.push_lesson(60);
        if reject_403 {
            w.env.push(status_reply(403, BODY_403));
        } else {
            w.env.push_ok(BODY_9010);
        }
        w.env.push_binary(antispider_png());
        assert_waiting_captcha(&w.go().unwrap());
        assert_reports(&w.reports(), &[(4, 60)]);
        let challenge_id = w.env.first_challenge_id();
        w.env.push(redirect(AFTER_VERIFY));
        let args = captcha_answer_args(&challenge_id, "Z9Q7");
        let answered = w.cmd("captcha.answer", args, NOW + 1);
        same!(answered["state"] => "consumed");
        w.env.push_ok(&media_status_json("dtoken-new", 60));
        w.env.push_ok(&passed_report(0, 60));
        let resumed = w.cmd("run.resume", json!({"run": &w.run}), NOW + 2);
        let resumed: JobStatus = serde_json::from_value(resumed).unwrap();
        assert_eq!(resumed.state, ContractRunState::Done, "{tag}");
        let reports = w.reports();
        same_msg!(reports.len() => 2; "{tag}");
        assert_eq!(report_isdrag(&reports[1]), 3, "恢复后不得再次 instant");
        assert_reports(&reports, &[(4, 60), (3, 0)]);
        assert!(reports[0].url.ends_with("/dtoken-old"));
        assert!(reports[1].url.ends_with("/dtoken-new"));
    }
}
#[test]
fn auto_solve_http_success_consumes_challenge_refreshes_dtoken_and_reports_once() {
    let mock = MockSolver::start(answers(&["ANS7K3Q"]));
    let env = Env::with_config("auto-success", auto_config(&mock, 5000, true));
    let profile = env.create_profile(PHONE, NOW);
    env.push_ok(COURSE_HTML);
    env.push_lesson(60);
    env.push_403();
    env.push(redirect(AFTER_VERIFY));
    env.push_ok(&media_status_json("dtoken-new", 60));
    env.push_ok(&passed_report(0, 60));
    let args = json!({"course": "数据结构"});
    let out = run_cmd(&env, profile.id, "study.start", args).unwrap();
    let status: JobStatus = serde_json::from_value(out).unwrap();
    same!(status.state => ContractRunState::Done, mock.request_count() => 1);
    let row = env.challenge_row(&env.first_challenge_id());
    same!(row.state => CaptchaState::Consumed, row.attempts => 0);
    let verify = env.verify_calls();
    same!(verify.len() => 1, form_value(&verify[0], "ucode") => "ANS7K3Q");
    let reports = env.media_report_calls();
    same_msg!(reports.len() => 2; "刷新 dtoken 后只新报一次，不重放旧 payload");
    assert!(reports[0].url.ends_with("/dtoken-old"));
    assert!(reports[1].url.ends_with("/dtoken-new"));
    assert_eq!(env.status_calls(), 2, "恢复后必须重新取 ananas/status");
    assert_eq!(env.query::<i64>("SELECT COUNT(*) FROM captchas"), 1);
    let events = env.query::<String>("SELECT COALESCE(group_concat(payload,''),'') FROM events");
    holds!(!events.contains("ANS7K3Q"));
    let run = env.open_store().run(&status.run_id).unwrap().unwrap();
    holds!(!run.checkpoint.contains("ANS7K3Q"));
    env.assert_db_has_no_secret("ANS7K3Q");
}
#[test]
fn auto_solve_rejected_answer_increments_attempts_then_retry_passes() {
    let mock = MockSolver::start(answers(&["BAD1", "ANS7K3Q"]));
    let w = case("auto-retry-pass", &auto_config(&mock, 5000, true), 0.0);
    w.env.push_captcha(60);
    w.env.push(status_reply(202, ""));
    w.env.push(redirect(AFTER_VERIFY));
    w.env.push_ok(&media_status_json("dtoken-new", 60));
    w.env.push_ok(&passed_report(0, 60));
    w.done();
    same_msg!(mock.request_count() => 2; "错答后重试同一 challenge，只再调用一次 solver");
    let row = w.challenge();
    assert_eq!(row.attempts, 1, "一次错答只增加一次 attempts");
    same!(row.state => CaptchaState::Consumed);
    let verify = w.env.verify_calls();
    same!(verify.len() => 2);
    same!(form_value(&verify[0], "ucode") => "BAD1", form_value(&verify[1], "ucode") => "ANS7K3Q");
    let waits = w.sleep.waits();
    same!(waits.len() => 1, w.reports().len() => 2);
    assert!((1..=3).contains(&waits[0]), "错答间随机等待 1-3s");
    w.env.assert_db_has_no_secret("BAD1");
    w.env.assert_db_has_no_secret("ANS7K3Q");
}
#[test]
fn auto_solve_wrong_answers_exhaust_attempts_and_never_mark_passed() {
    let mock = MockSolver::start(answers(&["BAD1", "BAD2", "BAD3"]));
    let w = case("auto-exhaust", &auto_config(&mock, 5000, true), 0.0);
    w.env.push_captcha(60);
    (0..3).for_each(|_| w.env.push(status_reply(202, "")));
    let err = w.go().unwrap_err();
    same!(err.code() => ErrorCode::Conflict);
    assert_eq!(mock.request_count(), 3, "最多自动尝试剩余次数 3");
    let row = w.challenge();
    same!(row.state => CaptchaState::Failed, row.attempts => 3);
    let verify = w.env.verify_calls();
    same!(verify.len() => 3);
    holds!(
        verify
            .iter()
            .all(|c| form_value(c, "ucode").starts_with("BAD"))
    );
    let waits = w.sleep.waits();
    same!(waits.len() => 2);
    holds!(waits.iter().all(|secs| (1..=3).contains(secs)));
    let run = w.env.open_store().run(&w.run).unwrap().unwrap();
    let checkpoint = w.env.run_checkpoint(&w.run);
    same!(run.state => RunState::Failed, checkpoint["task_points"][0]["status"] => "pending");
    assert_eq!(w.reports().len(), 1, "耗尽后不刷新 dtoken、不重报");
    for secret in ["BAD1", "BAD2", "BAD3"] {
        w.env.assert_db_has_no_secret(secret);
    }
}
#[test]
fn auto_solve_http_failure_releases_lease_and_keeps_waiting_without_spin() {
    for (tag, reply, timeout_ms) in [
        ("auto-fail", SolverReply::Status(500), 5000),
        (
            "auto-timeout",
            SolverReply::Delay(Duration::from_secs(3), "ANS7K3Q".into()),
            800,
        ),
    ] {
        let mock = MockSolver::start(vec![reply]);
        let w = case(tag, &auto_config(&mock, timeout_ms, true), 0.0);
        w.env.push_captcha(60);
        assert_waiting_captcha(&w.go().unwrap());
        let msg = |fail: &'static str| if tag == "auto-fail" { fail } else { "" };
        eq_msg!(mock.request_count() => 1, msg("失败后不 spin 重试 solver"));
        let row = w.challenge();
        same_msg!(w.env.verify_calls().is_empty() => true, row.state => CaptchaState::Pending, row.solver => ""; "{tag}");
        eq_msg!(row.attempts => 0, msg("传输/策略失败不消耗答案次数"));
        eq_msg!(row.lease_until => None, msg("立即释放 challenge solving 租约"));
        let run = w.env.open_store().run(&w.run).unwrap().unwrap();
        same_msg!(run.state => RunState::Waiting, run.lease_owner => None; "{tag}");
    }
}
#[test]
fn auto_solve_disabled_and_default_agent_chain_hand_off_to_manual() {
    let mock = MockSolver::start(answers(&["ANS7K3Q"]));
    let w = case("auto-disabled", &auto_config(&mock, 5000, false), 0.0);
    w.env.push_captcha(60);
    assert_waiting_captcha(&w.go().unwrap());
    assert_eq!(mock.request_count(), 0, "auto_solve=false 不得调用 solver");
    holds!(w.env.verify_calls().is_empty());
    let row = w.challenge();
    same!(row.state => CaptchaState::Pending, row.lease_until => None);
    let w = case("default-agent-chain", &standard_config(), 0.0);
    w.env.push_captcha(60);
    assert_waiting_captcha(&w.go().unwrap());
    let verify = w.env.verify_calls();
    assert!(verify.is_empty(), "默认 agent 链无外部 solver 调用");
    let row = w.challenge();
    same!(row.state => CaptchaState::Pending, row.attempts => 0, row.lease_until => None);
}

#[test]
fn auto_solve_lease_lost_after_solver_response_never_verifies_or_completes_real() {
    let slow = SolverReply::Delay(Duration::from_millis(400), "ANS7K3Q".into());
    let mock = MockSolver::start(vec![slow]);
    let w = case("auto-lease-lost-real", &auto_config(&mock, 5000, true), 0.0);
    w.env.push_captcha(60);
    let (sender, receiver) = mpsc::channel();
    let env = Arc::clone(&w.env);
    let (profile, run) = (w.profile, w.run.clone());
    thread::spawn(move || {
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let result = runtime.block_on(async {
            let mut ctx = env.context(NOW);
            let sleeper = Arc::new(RecordingSleeper::new());
            let options = options_for(&env.config, sleeper, SeqRandom::constant(0.0));
            run_study_with(&mut ctx, profile, &run, "lease-worker", &options).await
        });
        let _ = sender.send(result);
    });
    let deadline = Instant::now() + Duration::from_secs(3);
    while mock.request_count() == 0 && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(mock.request_count(), 1, "solver 请求应已发出");
    let conn = rusqlite::Connection::open(&w.env.db_path).unwrap();
    conn.execute("UPDATE runs SET lease_until = 0 WHERE id = ?1", [&w.run])
        .unwrap();
    drop(conn);
    let recv = receiver.recv_timeout(Duration::from_secs(5));
    let err = recv.expect("worker 不得死锁").unwrap_err();
    same!(err.code() => ErrorCode::Conflict);
    same_msg!(w.env.verify_calls().is_empty() => true; "租约丢失后不得 verify");
    for (sql, expected) in [
        ("SELECT COUNT(*) FROM captchas WHERE state = 'consumed'", 0),
        ("SELECT COUNT(*) FROM captchas WHERE state = 'failed'", 0),
        ("SELECT COUNT(*) FROM captchas", 1),
    ] {
        let msg = ["", "租约丢失后不得 complete"][sql.contains("consumed") as usize];
        assert_eq!(w.env.query::<i64>(sql), expected, "{msg}");
    }
}
