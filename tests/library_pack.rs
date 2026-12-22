//! v2 `library` pack 集成测试：9 条命令、分页、题型契约、资产物化与 materialize run。
//!
//! 全部使用离线 fixture 与 `ReplayTransport`，不访问真实网络，也不写 profile 临时目录之外的位置。

use std::collections::BTreeMap;
use std::io::{Read as _, Write as _};
use std::net::TcpListener;
use std::path::PathBuf;
use std::process;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use serde_json::{json, Value};
use sha2::{Digest as _, Sha256};
use xxt::chaoxing::{encode_cookies, AuthorizedTransport, Platform, ReplayReply, ReplayTransport};
use xxt::kernel::cas::Cas;
use xxt::kernel::challenge::{Challenges, NewChallenge};
use xxt::kernel::command::BoxFuture;
use xxt::kernel::config::{CommandSolverConfig, Config, HttpSolverConfig, SolverConfig};
use xxt::kernel::dispatcher::{CommandRequest, Context, Dispatcher, InvocationSource};
use xxt::kernel::error::{ErrorCode, KernelError};
use xxt::kernel::gate::{AuthorizedRequest, Budget, Gate};
use xxt::kernel::registry::Registry;
use xxt::kernel::runs::Runs;
use xxt::kernel::secrets::Secrets;
use xxt::kernel::services::RuntimeServices;
use xxt::kernel::solver::SolverChain;
use xxt::kernel::store::{CaptchaState, NewProfile, Profile, Store};
use xxt::kernel::temp::TempRoot;
use xxt::kernel::{Clock, FixedClock};
use xxt::packs;
use xxt::packs::library::{run_materialize, MaterializeTask};
use xxt::proto::session::CookieJar;
use xxt::proto::transport::{BinaryRequest, BinaryResponse, Request as ProtoRequest, Response};
use xxt::proto::ProtoError;
use xxt_core::contract::v2::{
    AssetManifest, AssetRole, AssetStatus, ChallengePayload, ChallengePurpose, CourseDetail,
    CourseList, CourseTaskPoint, HomeworkDetail, HomeworkList, HomeworkResult,
    HomeworkResultVersion, JobStatus, ListView, MaterialList, MaterializeOutput, QuestionResponse,
    QuestionSet, ReadOutput, RunState, SolverAnswerVersion,
};

const COURSE_PAGE: &str = include_str!("fixtures/pages/mooc1_visit_stucoursemiddle.html");
const CHAPTERS: &str = include_str!("fixtures/pages/mooc2-ans_mycourse_studentcourse.html");
const CHAPTERS_DRIFT: &str = "<html><body>没有此页面访问权限</body></html>";
const WORK_LIST: &str = include_str!("fixtures/pages/mooc1_mooc2_work_list.html");
const WORK_LIST_DRIFT: &str = "<html><body>没有此页面访问权限</body></html>";
const RESULT_HTML: &str = include_str!("fixtures/pages/biz-u6-result.html");
const EVALVIEW_PENDING: &str = include_str!("fixtures/pages/evalview-3394078.html");
const BIZ2_HTML: &str = include_str!("fixtures/pages/biz2.html");
const DB1_HTML: &str = include_str!("fixtures/pages/db1.html");
const HP1_HTML: &str = include_str!("fixtures/pages/hp1.html");
/// 待批阅页有学生作答，但没有 `totalScore` 或 `rightAnswerContent`。
const PENDING_STU_ANSWER_HTML: &str = r#"<html><body>
<h2 class="mark_title">待批阅合成页</h2>
<div class="infoHead"><span>题量: 1</span><span>满分: 100</span></div>
<h2 class="type_tit">一. 单选题（共1题，100分）</h2>
<div class="questionLi" id="question950001">
  <h3 class="mark_name">1. <span class="colorShallow">(单选题)</span><p>题干</p></h3>
  <ul class="mark_letter"><li>A. 甲</li><li>B. 乙</li></ul>
  <span class="stuAnswerContent">A</span>
</div>
</body></html>"#;
const DATALIST: &str = include_str!("fixtures/pages/mooc2-ans_coursedata_stu-datalist.html");
const META_HTML: &str = r#"<html><body>
<h2 class="mark_title">作业详情</h2>
<div class="infoHead">大作业 <span>题量: 1</span><span>满分: 100</span>
<p>作答时间: 11-02 10:00 至 11-24 00:00</p></div>
</body></html>"#;
const FINAL_QUIZ: &str = include_str!("fixtures/pages/biz-final-quiz.html");
const LISTENING: &str = include_str!("fixtures/pages/synthetic-dowork-listening.html");
const SCHEDULE: &str = include_str!("fixtures/pages/kb_curriculum_getMyLessons.json");

macro_rules! tb { ($($t:tt)*) => { $($t)* }; }
tb! {
static NEXT_CASE: AtomicU32 = AtomicU32::new(0);
static NEXT_PROFILE: AtomicI64 = AtomicI64::new(0);
fn zero_budgets() -> [Budget; 6] { [Budget { min_interval_ms: 0, burst: 1, jitter_ms: 0 }; 6] }
struct TestDir { dir: PathBuf }
impl TestDir {
    fn new(tag: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("xxt-library-pack-test-{}-{}-{}", process::id(), tag, NEXT_CASE.fetch_add(1, Ordering::SeqCst)));
        let _ = std::fs::remove_dir_all(&dir); std::fs::create_dir_all(&dir).unwrap(); Self { dir }
    }
}
impl Drop for TestDir { fn drop(&mut self) { let _ = std::fs::remove_dir_all(&self.dir); } }
/// 读路径 9010 退避在 start_paused 测试里靠自动推进时间压缩；真实 Solver 需要真实时钟，因此拉取验证码图片时恢复时间流动，或在指定调用前暂停。
#[derive(Clone, Copy, Default)] struct TimeControl { resume_on_binary: bool, pause_on_send: Option<usize> }
struct TimeControlTransport { inner: Arc<ReplayTransport>, control: TimeControl, resumed: Arc<AtomicBool> }
impl AuthorizedTransport for TimeControlTransport {
    fn send<'a>(&'a self, request: AuthorizedRequest<ProtoRequest>) -> BoxFuture<'a, Result<Response, ProtoError>> {
        Box::pin(async move { if self.control.pause_on_send == Some(self.inner.call_count() + 1) { tokio::time::pause(); } self.inner.send(request).await })
    }
    fn fetch_binary<'a>(&'a self, request: AuthorizedRequest<BinaryRequest>) -> BoxFuture<'a, Result<BinaryResponse, ProtoError>> {
        Box::pin(async move { if self.control.resume_on_binary && !self.resumed.swap(true, Ordering::SeqCst) { tokio::time::resume(); } self.inner.fetch_binary(request).await })
    }
}
struct Env { _dir: TestDir, db_path: PathBuf, secrets: Arc<Secrets>, replay: Arc<ReplayTransport>, services: Arc<RuntimeServices>, config: Config, clean_profiles: Mutex<Vec<i64>> }
impl Env {
    fn new(tag: &str) -> Self { Self::with_config(tag, Config::default()) }
    fn with_config(tag: &str, config: Config) -> Self {
        let auto_solver = config.solver.chain.first().is_some_and(|name| name != "agent");
        Self::with_config_and_control(tag, config, TimeControl { resume_on_binary: auto_solver, pause_on_send: None })
    }
    fn with_config_and_control(tag: &str, config: Config, control: TimeControl) -> Self {
        let dir = TestDir::new(tag); let db_path = dir.dir.join("xxt.db");
        let _ = Store::open(&db_path).unwrap();
        let gate = Arc::new(Gate::new(Store::open(&db_path).unwrap()).with_budgets(zero_budgets()));
        let secrets = Arc::new(Secrets::load_or_create(dir.dir.join("master.key")).unwrap());
        let replay = Arc::new(ReplayTransport::new(Vec::new()));
        let solvers = Arc::new(SolverChain::from_global_config(&config).unwrap());
        let transport: Arc<dyn AuthorizedTransport> = if control.resume_on_binary || control.pause_on_send.is_some() {
            Arc::new(TimeControlTransport { inner: replay.clone(), control, resumed: Arc::new(AtomicBool::new(false)) })
        } else { replay.clone() };
        let platform = Arc::new(Platform::new(gate.clone(), secrets.clone(), transport));
        let services = Arc::new(RuntimeServices::new(gate, secrets.clone(), solvers, platform));
        Self { _dir: dir, db_path, secrets, replay, services, config, clean_profiles: Mutex::new(Vec::new()) }
    }
    fn open_store(&self) -> Store { Store::open(&self.db_path).unwrap() }
    fn context(&self, now: i64) -> Context { Context::new(self.open_store(), TempRoot::new(), Arc::new(FixedClock::new(now)), self.config.clone()).with_services(self.services.clone()) }
    fn push(&self, reply: ReplayReply) { self.replay.push(reply); }
    fn push_ok(&self, body: &str) { self.push(ok(body)); }
    fn push_redirect(&self, location: &str) { self.push(ReplayReply::Response(Response { status: 302, location: Some(location.to_string()), body: String::new(), set_cookies: Vec::new() })); }
    fn push_binary(&self, body: Vec<u8>, content_disposition: Option<&str>) { self.push(ReplayReply::BinaryBody { response: BinaryResponse { status: 200, location: None, content_disposition: content_disposition.map(str::to_owned), bytes: 0 }, body }); }
    fn push_status(&self, status: u16, body: &str) { self.push(ReplayReply::Response(Response { status, location: None, body: body.to_string(), set_cookies: Vec::new() })); }
    fn push_binary_status(&self, status: u16, location: Option<&str>) { self.push(ReplayReply::Binary(BinaryResponse { status, location: location.map(str::to_owned), content_disposition: None, bytes: 0 })); }
    fn count(&self, sql: &str) -> i64 { let conn = rusqlite::Connection::open(&self.db_path).unwrap(); conn.query_row(sql, [], |row| row.get(0)).unwrap() }
    fn create_profile(&self, phone: &str, logged_in: bool, now: i64) -> Profile {
        let mut store = self.open_store();
        let cookie_blob_enc = if logged_in {
            let mut map = BTreeMap::new(); map.insert("_uid".to_string(), "uid-library".to_string()); map.insert("uf".to_string(), "token-library".to_string());
            encode_cookies(&self.secrets, phone, &CookieJar::from_map(map)).unwrap()
        } else { Vec::new() };
        let created = store.create_profile(NewProfile { phone: phone.to_string(), name: String::new(), uid: String::new(), fid: "678".to_string(), cookie_blob_enc }, now).unwrap();
        let unique = 7_000_000 + i64::from(process::id() % 1000) * 1000 + NEXT_PROFILE.fetch_add(1, Ordering::SeqCst);
        let conn = rusqlite::Connection::open(&self.db_path).unwrap();
        conn.execute("UPDATE profiles SET id = ?1 WHERE id = ?2", rusqlite::params![unique, created.id]).unwrap(); drop(conn);
        self.clean_profiles.lock().unwrap().push(unique); store.profile(unique).unwrap().unwrap()
    }
}
impl Drop for Env {
    fn drop(&mut self) {
        let temp = TempRoot::new(); let root = temp.root().to_path_buf();
        for id in self.clean_profiles.lock().unwrap().iter() {
            let name = id.to_string();
            for sub in ["assets", "staging"] { let path = root.join(sub).join(&name); let _ = std::fs::remove_dir_all(&path); let _ = std::fs::remove_file(&path); }
        }
    }
}
fn ok(body: &str) -> ReplayReply { ReplayReply::Response(Response { status: 200, location: None, body: body.to_string(), set_cookies: Vec::new() }) }
fn err(reply: xxt::proto::ProtoError) -> ReplayReply { ReplayReply::Error(reply) }
async fn invoke(env: &Env, profile_id: Option<i64>, source: InvocationSource, command: &str, args: Value) -> Result<Value, KernelError> { invoke_at(env, profile_id, source, command, args, 1_760_000_000).await }
async fn invoke_at(env: &Env, profile_id: Option<i64>, source: InvocationSource, command: &str, args: Value, now: i64) -> Result<Value, KernelError> {
    let mut ctx = env.context(now); let mut request = CommandRequest::new(command, args, source);
    if let Some(id) = profile_id { request = request.with_profile(id); }
    let dispatcher = Dispatcher::new(Registry::builtin_with(packs::commands()).unwrap()); dispatcher.invoke(&mut ctx, request).await
}
fn sha256_hex(bytes: &[u8]) -> String { Sha256::digest(bytes).iter().map(|byte| format!("{byte:02x}")).collect() }
const ANTISPIDER_9010: &str = "<html><body>错误码 9010：请完成验证码校验</body></html>";
fn antispider_png() -> Vec<u8> { let mut bytes = vec![0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A]; bytes.extend_from_slice(b"\x00\x00\x00\rIHDRread-challenge-test"); bytes }
fn push_antispider_9010(env: &Env, times: usize) { for _ in 0..times { env.push_ok(ANTISPIDER_9010); } }
const ANTISPIDER_CONTEXT: &[u8] = br#"{"verifier":"antispider"}"#;
fn push_course_list_captcha(env: &Env, png: &[u8]) { env.push_ok(SCHEDULE); push_antispider_9010(env, 4); env.push_binary(png.to_vec(), None); }
fn seed_read_challenge(env: &Env, profile_id: i64, kind: &str, scope: &str, context: Option<&[u8]>, created_at: i64, expires_at: i64) -> String {
    let mut store = env.open_store(); let mut challenges = Challenges::new(&mut store, env.secrets.as_ref());
    challenges.create(NewChallenge { profile_id: Some(profile_id), run_id: None, purpose: ChallengePurpose::Platform, kind: kind.to_string(), scope: scope.to_string(), payload: ChallengePayload { prompt: Some("已有验证码".to_string()), context: None, assets: Vec::new() }, context: context.map(<[u8]>::to_vec), expires_at }, created_at).unwrap().id
}
fn read_http_request(stream: &mut std::net::TcpStream) -> Vec<u8> {
    let mut data = Vec::new(); let mut buffer = [0u8; 4096];
    loop {
        let read = match stream.read(&mut buffer) { Ok(0) | Err(_) => break, Ok(read) => read };
        data.extend_from_slice(&buffer[..read]);
        if let Some(pos) = data.windows(4).position(|window| window == b"\r\n\r\n") {
            let header_end = pos + 4; let headers = String::from_utf8_lossy(&data[..header_end]);
            let content_length = headers.lines().find_map(|line| line.to_ascii_lowercase().strip_prefix("content-length:").and_then(|value| value.trim().parse::<usize>().ok())).unwrap_or(0);
            while data.len() < header_end + content_length { match stream.read(&mut buffer) { Ok(0) | Err(_) => break, Ok(read) => data.extend_from_slice(&buffer[..read]) } }
            break;
        }
    }
    data
}
struct SolverMock { url: String, requests: Arc<Mutex<Vec<Value>>> }
impl SolverMock {
    fn spawn(status: u16, answer: Option<&'static str>, delay: Duration) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap(); let addr = listener.local_addr().unwrap();
        let requests = Arc::new(Mutex::new(Vec::new())); let captured = Arc::clone(&requests);
        thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { break };
                let raw = read_http_request(&mut stream);
                let body_start = raw.windows(4).position(|window| window == b"\r\n\r\n").map_or(raw.len(), |pos| pos + 4);
                let parsed: Value = serde_json::from_slice(&raw[body_start..]).unwrap_or(Value::Null);
                captured.lock().unwrap().push(parsed.clone()); if !delay.is_zero() { thread::sleep(delay); }
                let response_body = match answer {
                    Some(answer) => json!({ "schema_version": "xxt.solver-answer/v1", "challenge_id": parsed["challenge_id"], "answer": answer }).to_string(),
                    None => "{\"error\":\"solver failed\"}".to_string(),
                };
                let reason = match status { 200 => "OK", 500 => "Internal Server Error", _ => "Error" };
                let response = format!("HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{response_body}", response_body.len());
                let _ = stream.write_all(response.as_bytes()); let _ = stream.flush();
            }
        });
        Self { url: format!("http://{addr}/solve"), requests }
    }
    fn request_count(&self) -> usize { self.requests.lock().unwrap().len() }
}
fn http_solver_chain(name: &str, url: String, timeout_ms: u64) -> SolverConfig {
    SolverConfig { chain: vec![format!("http:{name}"), "agent".to_string()], http: BTreeMap::from([(name.to_string(), HttpSolverConfig { url, timeout_ms, secret_file: None, secret_env: None })]), command: BTreeMap::new() }
}
fn command_solver_chain(name: &str, argv: Vec<String>, timeout_ms: u64) -> SolverConfig {
    SolverConfig { chain: vec![format!("command:{name}"), "agent".to_string()], http: BTreeMap::new(), command: BTreeMap::from([(name.to_string(), CommandSolverConfig { argv, timeout_ms, max_output_bytes: 64 * 1024 })]) }
}
fn command_solver_success_argv(dir: &std::path::Path, answer: &str) -> Vec<String> {
    #[cfg(windows)]
    {
        let path = dir.join("read-solver.ps1");
        let body = format!("$req = [Console]::In.ReadToEnd() | ConvertFrom-Json; @{{ schema_version = 'xxt.solver-answer/v1'; challenge_id = $req.challenge_id; answer = '{answer}' }} | ConvertTo-Json -Compress");
        std::fs::write(&path, body).unwrap();
        vec!["powershell".to_string(), "-NoProfile".to_string(), "-ExecutionPolicy".to_string(), "Bypass".to_string(), "-File".to_string(), path.display().to_string()]
    }
    #[cfg(not(windows))]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let path = dir.join("read-solver.sh");
        let body = format!("id=$(sed -n 's/.*\"challenge_id\":\"\\([^\"]*\\)\".*/\\1/p' | head -n 1)\nprintf '{{\"schema_version\":\"xxt.solver-answer/v1\",\"challenge_id\":\"%s\",\"answer\":\"{answer}\"}}\\n' \"$id\"");
        std::fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap(); std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        vec![path.display().to_string()]
    }
}
fn command_solver_failing_argv(dir: &std::path::Path) -> Vec<String> {
    #[cfg(windows)]
    {
        let path = dir.join("read-solver-fail.cmd"); std::fs::write(&path, "@echo off\r\nexit /b 1\r\n").unwrap();
        vec!["cmd".to_string(), "/C".to_string(), path.display().to_string()]
    }
    #[cfg(not(windows))]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let path = dir.join("read-solver-fail.sh"); std::fs::write(&path, "#!/bin/sh\nexit 1\n").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap(); vec![path.display().to_string()]
    }
}
/// 在 fetch_binary 处等所有并发请求都完成预检查，再用真实 ReplayTransport 回放。
struct BarrierTransport { inner: Arc<ReplayTransport>, barrier: Arc<tokio::sync::Barrier>, resume_on_binary: bool, resumed: Arc<AtomicBool> }
impl AuthorizedTransport for BarrierTransport {
    fn send<'a>(&'a self, request: AuthorizedRequest<ProtoRequest>) -> BoxFuture<'a, Result<Response, ProtoError>> { self.inner.send(request) }
    fn fetch_binary<'a>(&'a self, request: AuthorizedRequest<BinaryRequest>) -> BoxFuture<'a, Result<BinaryResponse, ProtoError>> {
        Box::pin(async move {
            if self.resume_on_binary && !self.resumed.swap(true, Ordering::SeqCst) { tokio::time::resume(); }
            self.barrier.wait().await; self.inner.fetch_binary(request).await
        })
    }
}
struct StepClock { calls: AtomicU32 }
impl Clock for StepClock { fn now_unix(&self) -> i64 { if self.calls.fetch_add(1, Ordering::SeqCst) == 0 { 1_760_000_000 } else { 1_760_000_100 } } }
fn read_answer_args(id: &str, answer: &str) -> Value { json!({ "id": id, "input": { "schema_version": SolverAnswerVersion::AS_STR, "challenge_id": id, "answer": answer } }) }
async fn assert_captcha_answer_consumed(env: &Env, profile_id: i64, challenge_id: &str) {
    let consumed = invoke(env, Some(profile_id), InvocationSource::Local, "captcha.answer", read_answer_args(challenge_id, "W3X8")).await.unwrap();
    assert_eq!(consumed["schema_version"], "xxt.challenge-result/v1"); assert_eq!(consumed["id"], challenge_id); assert_eq!(consumed["state"], "consumed");
    let row = env.open_store().captcha(challenge_id).unwrap().unwrap(); assert_eq!(row.state, CaptchaState::Consumed); assert!(row.context_enc.is_none());
}
async fn assert_no_challenge_pending_event(env: &Env, profile_id: i64) {
    let events = env.open_store().events_after(profile_id, 0, None, 50).unwrap();
    assert!(events.iter().all(|event| event.event_type != "challenge.pending"), "无 run 的读命令 challenge 不应发 challenge.pending 事件");
}
fn course_list_html(courses: &[(&str, &str, &str)]) -> String {
    let mut html = String::from("<!doctype html><html><body>");
    for (name, courseid, clazzid) in courses {
        html.push_str(&format!(r#"<div class="course-card">
<a href="https://mooc1.chaoxing.com/visit/stucoursemiddle?courseid={courseid}&clazzid={clazzid}&cpi=99">课程入口</a>
<span class="course-name" title="{name}"></span>
<p class="line2 color3" title="张老师"></p>
</div>"#));
    }
    html.push_str("</body></html>"); html
}
fn one_course() -> String { course_list_html(&[("数据结构", "23456789", "1122334")]) }
fn mp3_bytes() -> Vec<u8> { let mut bytes = b"ID3\x04\x00\x00\x00\x00\x00\x00".to_vec(); bytes.extend_from_slice(b"library-pack-mp3-fixture-body"); bytes }
fn dowork_with_audio() -> String {
    r#"<!doctype html><html><body>
<form id="submitForm" action="/mooc-ans/work/addStudentWorkNewWeb">
<input type="hidden" id="answertype501" value="0" />
<h2 class="mark_title">听力练习</h2>
<div class="questionLi" id="question501" typeName="单选题">
<h3 class="mark_name"><p>Listen and choose [asset:a1]</p></h3>
<iframe class="ans-insertaudio-module audio" data="bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb" filename="sample.mp3"></iframe>
<div class="answerBg"><span data="C" class="num_option">A</span><div class="answer_p"><p>alpha</p></div></div>
<div class="answerBg"><span data="D" class="num_option">B</span><div class="answer_p"><p>beta</p></div></div>
</div>
</form></body></html>"#.to_string()
}
fn dowork_with_direct_image(url: &str) -> String {
    format!(r#"<!doctype html><html><body>
<form id="submitForm" action="/mooc-ans/work/addStudentWorkNewWeb">
<input type="hidden" id="answertype701" value="0" />
<h2 class="mark_title">图片题</h2>
<div class="questionLi" id="question701" typeName="单选题">
<h3 class="mark_name"><p>看图选答案 <img src="{url}" alt="figure" /></p></h3>
<div class="answerBg"><span data="A" class="num_option">A</span><div class="answer_p"><p>alpha</p></div></div>
</div>
</form></body></html>"#)
}
fn audio_datalist() -> String {
    r#"<!doctype html><html><body><dl class="datalist">
<dt onclick="toOpen('sample.mp3','mp3',3394101,'','','',1,2,'','enc-audio')">sample.mp3</dt>
</dl></body></html>"#.to_string()
}
fn course_download_script(env: &Env, body: &[u8], location: &str) {
    env.push_ok(&one_course()); env.push_ok(&audio_datalist()); env.push_redirect(location); env.push_binary(body.to_vec(), Some("attachment; filename=\"audio.mp3\""));
}
#[test]
fn registry_exposes_all_nine_library_commands() {
    let commands = packs::library::commands();
    let ids: Vec<String> = commands
        .iter()
        .map(|command| command.spec().id().to_string())
        .collect();
    for expected in [
        "course.list",
        "course.show",
        "course.materials",
        "course.download",
        "homework.list",
        "homework.show",
        "homework.result",
        "homework.questions",
        "homework.files",
    ] {
        assert!(ids.iter().any(|id| id == expected), "缺少命令 {expected}");
    }
    assert_eq!(ids.len(), 9);
}

#[tokio::test]
async fn course_list_paginates_brief_and_full_with_field_diff() {
    let env = Env::new("course-list");
    let profile = env.create_profile("13800001001", true, 1_760_000_000);
    let mut courses: Vec<(String, String, String)> = vec![
        (
            "高等数学(二)".to_string(),
            "1001".to_string(),
            "2001".to_string(),
        ),
        (
            "大学物理".to_string(),
            "1002".to_string(),
            "2002".to_string(),
        ),
        (
            "程序设计基础".to_string(),
            "1003".to_string(),
            "2003".to_string(),
        ),
    ];
    for index in 3..55 {
        courses.push((
            format!("课程{index}"),
            format!("cid{index}"),
            format!("clz{index}"),
        ));
    }
    let refs: Vec<(&str, &str, &str)> = courses
        .iter()
        .map(|(name, courseid, clazzid)| (name.as_str(), courseid.as_str(), clazzid.as_str()))
        .collect();
    let html = course_list_html(&refs);

    for _ in 0..3 {
        env.push_ok(SCHEDULE);
        env.push_ok(&html);
    }

    let first = invoke(
        &env,
        Some(profile.id),
        InvocationSource::Local,
        "course.list",
        json!({}),
    )
    .await
    .unwrap();
    let first_typed: CourseList = serde_json::from_value(first.clone()).unwrap();
    assert_eq!(
        xxt_core::contract::v2::CourseListVersion::AS_STR,
        "xxt.course-list/v1"
    );
    assert_eq!(first_typed.view, ListView::Brief);
    assert_eq!(first_typed.items.len(), 50);
    let cursor = first_typed
        .next_cursor
        .clone()
        .expect("第一页应有 next_cursor");
    assert!(!first["items"][0]
        .as_object()
        .unwrap()
        .contains_key("clazzid"));
    assert_eq!(first_typed.items[0].name, "高等数学(二)");
    assert!(first_typed.items[0].active);
    assert!(!first_typed.items[10].active);

    let second = invoke(
        &env,
        Some(profile.id),
        InvocationSource::Local,
        "course.list",
        json!({"cursor": cursor, "limit": 50}),
    )
    .await
    .unwrap();
    let second_typed: CourseList = serde_json::from_value(second).unwrap();
    assert_eq!(second_typed.items.len(), 5);
    assert!(second_typed.next_cursor.is_none());

    let full = invoke(
        &env,
        Some(profile.id),
        InvocationSource::Local,
        "course.list",
        json!({"view": "full", "limit": 3}),
    )
    .await
    .unwrap();
    let full_typed: CourseList = serde_json::from_value(full.clone()).unwrap();
    assert_eq!(full_typed.view, ListView::Full);
    assert_eq!(full_typed.items.len(), 3);
    assert_eq!(full_typed.items[0].clazzid.as_deref(), Some("2001"));
    assert!(full["items"][0]
        .as_object()
        .unwrap()
        .contains_key("clazzid"));
    assert!(full_typed.next_cursor.is_some());
}

#[tokio::test]
async fn course_show_merges_progress_chapters_and_task_points() {
    let env = Env::new("course-show");
    let profile = env.create_profile("13800001002", true, 1_760_000_000);
    env.push_ok(&one_course());
    env.push_ok(COURSE_PAGE);
    env.push_ok(CHAPTERS);

    let value = invoke(
        &env,
        Some(profile.id),
        InvocationSource::Local,
        "course.show",
        json!({"course": "数据结构"}),
    )
    .await
    .unwrap();
    let detail: CourseDetail = serde_json::from_value(value).unwrap();
    assert_eq!(
        xxt_core::contract::v2::CourseDetailVersion::AS_STR,
        "xxt.course-detail/v1"
    );
    assert_eq!(detail.course, "数据结构");
    assert_eq!(detail.teacher, "张老师");
    assert_eq!(detail.courseid, "23456789");
    assert_eq!(detail.clazzid, "1122334");
    let progress = detail.progress.expect("应有进度");
    assert_eq!((progress.done, progress.total), (12, 34));
    assert_eq!(detail.chapters, detail.nodes);
    assert!(detail
        .chapters
        .iter()
        .any(|node| node.level == 0 && node.text.contains("函数与极限")));
    assert_eq!(detail.chapters.len(), 6);
    let task_points: Vec<CourseTaskPoint> = detail.plan.task_points;
    assert!(task_points
        .iter()
        .any(|point| { point.text == "1.1 数列的极限" && point.status == "未开放" }));
    assert!(task_points.iter().any(|point| {
        point.text == "1.2 函数的连续性" && point.status == "3个待完成"
    }));
    assert!(task_points.iter().all(|point| !point.text.contains(" | ")));
}

#[tokio::test]
async fn course_materials_lists_and_paginates() {
    let env = Env::new("course-materials");
    let profile = env.create_profile("13800001003", true, 1_760_000_000);
    env.push_ok(&one_course());
    env.push_ok(DATALIST);

    let value = invoke(
        &env,
        Some(profile.id),
        InvocationSource::Local,
        "course.materials",
        json!({"course": "数据结构"}),
    )
    .await
    .unwrap();
    let list: MaterialList = serde_json::from_value(value).unwrap();
    assert_eq!(
        xxt_core::contract::v2::MaterialListVersion::AS_STR,
        "xxt.material-list/v1"
    );
    assert_eq!(list.view, ListView::Brief);
    assert_eq!(list.items.len(), 3);
    assert_eq!(list.items[0].kind, "pdf");
    assert_eq!(list.items[0].name, "实验指导书.pdf");
    assert_eq!(list.items[0].data_id, 3394079);
    assert!(list.items[0].path.is_none());
    assert_eq!(list.items[2].kind, "afolder");
    assert!(list.next_cursor.is_none());

    env.push_ok(&one_course());
    env.push_ok(DATALIST);
    let paged = invoke(
        &env,
        Some(profile.id),
        InvocationSource::Local,
        "course.materials",
        json!({"course": "数据结构", "view": "full", "limit": 2}),
    )
    .await
    .unwrap();
    let paged_typed: MaterialList = serde_json::from_value(paged).unwrap();
    assert_eq!(paged_typed.items.len(), 2);
    assert!(paged_typed.next_cursor.is_some());
}

#[tokio::test]
async fn course_download_materializes_mp3_into_cas_and_is_idempotent() {
    let env = Env::new("course-download");
    let profile = env.create_profile("13800001004", true, 1_760_000_000);
    let body = mp3_bytes();
    let expected_sha = sha256_hex(&body);
    let location = "https://pan-yz.chaoxingcdn.com/media/signed?token=secret";

    course_download_script(&env, &body, location);
    let first = invoke(
        &env,
        Some(profile.id),
        InvocationSource::Local,
        "course.download",
        json!({"course": "数据结构", "material": 3394101}),
    )
    .await
    .unwrap();
    let manifest: AssetManifest = serde_json::from_value(first.clone()).unwrap();
    assert_eq!(
        xxt_core::contract::v2::AssetManifestVersion::AS_STR,
        "xxt.asset-manifest/v1"
    );
    assert_eq!(manifest.stats.requested, 1);
    assert_eq!(manifest.stats.materialized, 1);
    assert_eq!(manifest.stats.failed, 0);
    assert_eq!(manifest.stats.bytes, body.len() as u64);
    let asset = &manifest.assets[0];
    assert_eq!(asset.id, "3394101");
    assert_eq!(asset.material_id, Some(3394101));
    assert_eq!(asset.role, AssetRole::Audio);
    assert_eq!(asset.status, AssetStatus::Materialized);
    assert_eq!(asset.sha256.as_deref(), Some(expected_sha.as_str()));
    assert_eq!(asset.bytes, Some(body.len() as u64));
    assert_eq!(asset.mime.as_deref(), Some("audio/mpeg"));
    assert_eq!(asset.filename.as_deref(), Some("sample.mp3"));
    let path = PathBuf::from(asset.path.clone().expect("本地命令返回 path"));
    assert!(path.exists());
    assert_eq!(
        path.file_name().unwrap().to_string_lossy(),
        format!("{expected_sha}.mp3")
    );
    assert_eq!(std::fs::read(&path).unwrap(), body);
    let text = first.to_string();
    assert!(!text.contains("chaoxingcdn"));
    assert!(!text.contains("token=secret"));
    assert!(!text.contains("http://") && !text.contains("https://"));

    course_download_script(&env, &body, location);
    let second = invoke(
        &env,
        Some(profile.id),
        InvocationSource::Http,
        "course.download",
        json!({"course": "数据结构", "material": 3394101}),
    )
    .await
    .unwrap();
    let reused: AssetManifest = serde_json::from_value(second.clone()).unwrap();
    assert_eq!(
        reused.assets[0].sha256.as_deref(),
        Some(expected_sha.as_str())
    );
    assert!(reused.assets[0].path.is_none(), "远程来源不返回本机路径");
    assert!(second.get("path").is_none());
    assert!(path.exists(), "第二次应复用 CAS 文件");
}

#[tokio::test]
async fn course_download_rejects_non_official_cdn_location() {
    let env = Env::new("course-download-whitelist");
    let profile = env.create_profile("13800001005", true, 1_760_000_000);
    env.push_ok(&one_course());
    env.push_ok(&audio_datalist());
    env.push_redirect("https://evil.example.invalid/download/file.mp3");

    let value = invoke(
        &env,
        Some(profile.id),
        InvocationSource::Local,
        "course.download",
        json!({"course": "数据结构", "material": 3394101}),
    )
    .await
    .unwrap();
    let manifest: AssetManifest = serde_json::from_value(value.clone()).unwrap();
    assert_eq!(manifest.assets.len(), 1);
    assert_eq!(manifest.assets[0].status, AssetStatus::Failed);
    assert_eq!(manifest.stats.failed, 1);
    assert_eq!(manifest.assets[0].sha256, None);
    let text = value.to_string();
    assert!(!text.contains("evil.example.invalid/download"));
    assert!(!text.contains("secure"));
    let calls = env.replay.calls();
    assert_eq!(calls.len(), 3, "被拒绝的 CDN 地址不应发二进制请求");
    assert!(calls
        .iter()
        .all(|call| !call.url.contains("evil.example.invalid")));
}

#[tokio::test]
async fn course_download_reports_cas_write_failure_and_cleans_staging() {
    let env = Env::new("course-cas-fail");
    let profile = env.create_profile("13800001006", true, 1_760_000_000);
    let temp = TempRoot::new();
    temp.ensure().unwrap();
    let blocker = temp.root().join("assets").join(profile.id.to_string());
    let _ = std::fs::remove_dir_all(&blocker);
    std::fs::write(&blocker, b"block CAS scope").unwrap();

    course_download_script(
        &env,
        &mp3_bytes(),
        "https://pan-yz.chaoxingcdn.com/media/file.mp3",
    );
    let error = invoke(
        &env,
        Some(profile.id),
        InvocationSource::Local,
        "course.download",
        json!({"course": "数据结构", "material": 3394101}),
    )
    .await
    .unwrap_err();
    assert_eq!(error.code(), xxt::kernel::error::ErrorCode::Internal);
    assert!(error.message().contains("CAS 写入失败"));
    let staging = temp.staging_scope_dir(profile.id).unwrap();
    let leftovers: Vec<_> = std::fs::read_dir(&staging)
        .unwrap()
        .filter_map(Result::ok)
        .collect();
    assert!(leftovers.is_empty(), "CAS 写失败后暂存文件应清理");
    let _ = std::fs::remove_file(&blocker);
}

#[tokio::test]
async fn homework_list_and_show_and_pagination() {
    let env = Env::new("homework-list");
    let profile = env.create_profile("13800001007", true, 1_760_000_000);
    env.push_ok(&one_course());
    env.push_ok(COURSE_PAGE);
    env.push_ok(WORK_LIST);
    env.push_ok(META_HTML);

    let list_value = invoke(
        &env,
        Some(profile.id),
        InvocationSource::Local,
        "homework.list",
        json!({"course": "数据结构", "view": "full"}),
    )
    .await
    .unwrap();
    let list: HomeworkList = serde_json::from_value(list_value.clone()).unwrap();
    assert_eq!(
        xxt_core::contract::v2::HomeworkListVersion::AS_STR,
        "xxt.homework-list/v1"
    );
    assert_eq!(list.view, ListView::Full);
    assert_eq!(list.tallies[0].total, 3);
    assert_eq!(list.tallies[0].pending, 1);
    assert_eq!(
        list.tallies[0].progress.as_ref().map(|p| (p.done, p.total)),
        Some((3, 6))
    );
    assert_eq!(list.rows.len(), 1);
    assert_eq!(list.rows[0].index, 2);
    assert_eq!(list.rows[0].status, "未交");
    assert_eq!(list.rows[0].work_id.as_deref(), Some("202"));
    assert_eq!(list.rows[0].course_id.as_deref(), Some("23456789"));
    assert_eq!(list.rows[0].class_id.as_deref(), Some("1122334"));
    assert!(list.rows[0]
        .deadline
        .as_deref()
        .is_some_and(|d| d.contains("11-24")));
    assert!(list.failed.is_empty());
    assert!(list.next_cursor.is_none());

    env.push_ok(&one_course());
    env.push_ok(WORK_LIST);
    env.push_ok(META_HTML);
    let detail_value = invoke(
        &env,
        Some(profile.id),
        InvocationSource::Local,
        "homework.show",
        json!({"course": "数据结构", "n": 2}),
    )
    .await
    .unwrap();
    let detail: HomeworkDetail = serde_json::from_value(detail_value).unwrap();
    assert_eq!(
        xxt_core::contract::v2::HomeworkDetailVersion::AS_STR,
        "xxt.homework-detail/v1"
    );
    assert_eq!(detail.index, 2);
    assert_eq!(detail.status, "未交");
    assert_eq!(detail.title.as_deref(), Some("大作业"));
    assert_eq!(detail.question_count, Some(1));
    assert_eq!(detail.full_score, Some(100));
    assert!(detail.start_time.is_some());
    assert!(detail.deadline.is_some());
}

#[tokio::test]
async fn homework_list_full_brief_pagination_and_finished_filter() {
    let env = Env::new("homework-list-page");
    let profile = env.create_profile("13800001008", true, 1_760_000_000);
    env.push_ok(&one_course());
    env.push_ok(COURSE_PAGE);
    env.push_ok(WORK_LIST);
    env.push_ok(META_HTML);

    let value = invoke(
        &env,
        Some(profile.id),
        InvocationSource::Local,
        "homework.list",
        json!({"course": "数据结构", "include_finished": true, "limit": 2}),
    )
    .await
    .unwrap();
    let list: HomeworkList = serde_json::from_value(value.clone()).unwrap();
    assert_eq!(list.rows.len(), 2);
    assert!(list.next_cursor.is_some());
    assert!(!value["rows"][0].as_object().unwrap().contains_key("workId"));
    assert!(!value["rows"][0]
        .as_object()
        .unwrap()
        .contains_key("classId"));
    assert!(!value["rows"][0]
        .as_object()
        .unwrap()
        .contains_key("courseId"));
}

#[tokio::test]
async fn homework_questions_final_quiz_keeps_submit_key_separate_from_label() {
    let env = Env::new("homework-questions-final");
    let profile = env.create_profile("13800001009", true, 1_760_000_000);
    env.push_ok(&one_course());
    env.push_ok(COURSE_PAGE);
    env.push_ok(WORK_LIST);
    env.push_ok(FINAL_QUIZ);

    let value = invoke(
        &env,
        Some(profile.id),
        InvocationSource::Local,
        "homework.questions",
        json!({"course": "数据结构", "index": 1}),
    )
    .await
    .unwrap();
    let set: QuestionSet = serde_json::from_value(value.clone()).unwrap();
    assert_eq!(
        xxt_core::contract::v2::QuestionSetVersion::AS_STR,
        "xxt.question-set/v1"
    );
    assert_eq!(set.questions.len(), 20);
    let question = set
        .questions
        .iter()
        .find(|question| question.qid == "406606706")
        .expect("应有 qid 406606706");
    assert_eq!(question.raw_answer_type, 0);
    assert_eq!(question.type_name, "单选题");
    let QuestionResponse::Choice { options } = &question.response else {
        panic!("单选题应归一为 choice: {:?}", question.response);
    };
    let keys: Vec<&str> = options.iter().map(|o| o.key.as_str()).collect();
    let labels: Vec<&str> = options.iter().map(|o| o.label.as_str()).collect();
    assert_eq!(keys, ["C", "D", "A", "B"]);
    assert_eq!(labels, ["A", "B", "C", "D"]);
    assert!(question.stem.contains("__") || !question.stem.is_empty());
    assert!(!question.stem.contains("<"));
    let text = value.to_string();
    assert!(!text.contains("cookie"));
    assert!(!text.contains("token"));
    assert!(!text.contains("objectid"));
    assert!(!text.contains("http://") && !text.contains("https://"));
}

#[tokio::test]
async fn homework_questions_listening_type_19_with_valid_children_is_composite_and_asset_is_placeholder_only(
) {
    let env = Env::new("homework-questions-listening");
    let profile = env.create_profile("13800001010", true, 1_760_000_000);
    env.push_ok(&one_course());
    env.push_ok(COURSE_PAGE);
    env.push_ok(WORK_LIST);
    env.push_ok(LISTENING);

    let value = invoke(
        &env,
        Some(profile.id),
        InvocationSource::Local,
        "homework.questions",
        json!({"course": "数据结构", "n": 1}),
    )
    .await
    .unwrap();
    let set: QuestionSet = serde_json::from_value(value.clone()).unwrap();
    let parent = set
        .questions
        .iter()
        .find(|question| question.qid == "99")
        .expect("应有听力组合题 qid 99");
    assert_eq!(parent.raw_answer_type, 19);
    assert!(!parent.is_unsupported());
    assert!(matches!(parent.response, QuestionResponse::Composite {}));
    assert_eq!(parent.children.len(), 2);
    assert_eq!(
        parent.children[0].qid,
        "11111111-1111-4111-8111-111111111111"
    );
    assert_eq!(parent.children[0].raw_answer_type, 0);
    let QuestionResponse::Choice { options } = &parent.children[0].response else {
        panic!("子题 0 应归一为 choice");
    };
    let keys: Vec<&str> = options.iter().map(|option| option.key.as_str()).collect();
    let labels: Vec<&str> = options.iter().map(|option| option.label.as_str()).collect();
    assert_eq!(keys, ["A", "B"]);
    assert_eq!(labels, ["A", "B"]);
    assert!(parent.children[0].stem.contains("First & question?"));
    assert_eq!(
        parent.children[1].qid,
        "22222222-2222-4222-8222-222222222222"
    );
    assert_eq!(parent.children[1].raw_answer_type, 1);
    let QuestionResponse::MultiChoice { options } = &parent.children[1].response else {
        panic!("子题 1 应归一为 multi_choice");
    };
    let keys: Vec<&str> = options.iter().map(|option| option.key.as_str()).collect();
    assert_eq!(keys, ["A", "B"]);
    assert!(parent.children[1].stem.contains("Second question?"));
    for leaked in ["alpha", "beta", "red", "blue"] {
        assert!(
            !parent.stem.contains(leaked),
            "父题题干不得泄漏子题选项：{leaked}"
        );
    }
    let audio: Vec<_> = parent
        .assets
        .iter()
        .filter(|asset| asset.role == AssetRole::Audio)
        .collect();
    assert_eq!(audio.len(), 1);
    assert_eq!(audio[0].qid, "99");
    let text = value.to_string();
    assert!(!text.contains("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"));
    assert!(!text.contains("sample.mp3"));
    assert!(!text.contains("objectid"));
    assert!(!text.contains("http://") && !text.contains("https://"));
    assert!(!text.contains("submitForm"));
    assert!(!text.contains("section"));
}

#[tokio::test]
async fn homework_questions_normalizes_enabled_types_and_marks_other_codes_unsupported() {
    let env = Env::new("homework-questions-types");
    let profile = env.create_profile("13800001016", true, 1_760_000_000);
    let page = r#"<!doctype html><html><body>
<form id="submitForm" action="/mooc-ans/work/addStudentWorkNewWeb">
<input type="hidden" id="answertype201" value="2" />
<input type="hidden" id="answertype202" value="3" />
<input type="hidden" id="answertype203" value="4" />
<input type="hidden" id="answertype204" value="6" />
<input type="hidden" id="answertype205" value="10" />
<input type="hidden" id="answertype206" value="" />
<input type="hidden" id="answertype207" value="11" />
<input type="hidden" id="tiankongsize205" name="tiankongsize205" value="2" />
<input type="text" name="answerEditor2051" />
<input type="text" name="answerEditor2052" />
<h2 class="mark_title">合成题型</h2>
<div class="questionLi" id="question201" typeName="填空题">
<h3 class="mark_name">甲<input type="text" name="answerEditor2011" />乙<input type="text" name="answerEditor2012" />丙</h3>
</div>
<div class="questionLi" id="question202" typeName="判断题">
<h3 class="mark_name">地球是圆的</h3>
<div class="answerBg"><span data="true" class="num_option">A</span><div class="answer_p"><p>正确</p></div></div>
<div class="answerBg"><span data="false" class="num_option">B</span><div class="answer_p"><p>错误</p></div></div>
</div>
<div class="questionLi" id="question203" typeName="简答题">
<h3 class="mark_name"><p>简述题意</p></h3>
</div>
<div class="questionLi" id="question204" typeName="论述题">
<h3 class="mark_name"><p>论述题题干</p></h3>
</div>
<div class="questionLi" id="question205" typeName="其它题">
<h3 class="mark_name"><p>其它题型</p></h3>
</div>
<div class="questionLi" id="question206" typeName="单选题">
<h3 class="mark_name"><p>隐藏题型码为空</p></h3>
<div class="answerBg"><span data="B" class="num_option">A</span><div class="answer_p"><p>x</p></div></div>
</div>
<div class="questionLi" id="question207" typeName="其它题">
<h3 class="mark_name"><p>未启用题型</p></h3>
</div>
</form></body></html>"#;
    env.push_ok(&one_course());
    env.push_ok(COURSE_PAGE);
    env.push_ok(WORK_LIST);
    env.push_ok(page);

    let value = invoke(
        &env,
        Some(profile.id),
        InvocationSource::Local,
        "homework.questions",
        json!({"course": "数据结构", "index": 1}),
    )
    .await
    .unwrap();
    let set: QuestionSet = serde_json::from_value(value.clone()).unwrap();
    assert_eq!(set.questions.len(), 7);
    let by_qid = |qid: &str| {
        set.questions
            .iter()
            .find(|question| question.qid == qid)
            .unwrap_or_else(|| panic!("缺少题目 {qid}"))
    };

    let fill = by_qid("201");
    assert_eq!(fill.raw_answer_type, 2);
    let QuestionResponse::FillBlank { blanks } = &fill.response else {
        panic!("填空题应归一为 fill_blank");
    };
    assert_eq!(
        blanks.iter().map(|slot| slot.index).collect::<Vec<_>>(),
        vec![1, 2]
    );
    assert!(fill.stem.contains("【1】") && fill.stem.contains("【2】"));

    let judge = by_qid("202");
    assert_eq!(judge.raw_answer_type, 3);
    assert!(matches!(judge.response, QuestionResponse::Judge {}));

    let short = by_qid("203");
    assert_eq!(short.raw_answer_type, 4);
    assert!(matches!(
        short.response,
        QuestionResponse::Text {
            mode: xxt_core::contract::v2::TextMode::Short
        }
    ));

    let essay = by_qid("204");
    assert_eq!(essay.raw_answer_type, 6);
    assert!(!essay.is_unsupported());
    assert!(matches!(
        essay.response,
        QuestionResponse::Text {
            mode: xxt_core::contract::v2::TextMode::Long
        }
    ));

    let multi_blank = by_qid("205");
    assert_eq!(multi_blank.raw_answer_type, 10);
    assert!(!multi_blank.is_unsupported());
    assert!(matches!(
        &multi_blank.response,
        QuestionResponse::FillBlank { blanks }
            if blanks.iter().map(|slot| slot.index).collect::<Vec<_>>() == vec![1, 2]
    ));

    let missing = by_qid("206");
    assert_eq!(
        missing.raw_answer_type,
        xxt_core::contract::v2::RAW_ANSWER_TYPE_MISSING
    );
    assert!(missing.is_unsupported());
    assert!(matches!(
        missing.response,
        QuestionResponse::Unsupported {
            candidate: None,
            ..
        }
    ));

    let unsupported = by_qid("207");
    assert_eq!(unsupported.raw_answer_type, 11);
    assert!(unsupported.is_unsupported());
    assert!(matches!(
        unsupported.response,
        QuestionResponse::Unsupported {
            candidate: Some(xxt_core::contract::v2::UnsupportedCandidate::NativeJson),
            ..
        }
    ));

    let text = value.to_string();
    assert!(!text.contains("<p>") && !text.contains("<input"));
    assert!(!text.contains("answerEditor"));
    assert!(!text.contains("submitForm"));
}

#[tokio::test]
async fn homework_files_materializes_attachment_from_objectid_and_reuses_cas() {
    let env = Env::new("homework-files");
    let profile = env.create_profile("13800001011", true, 1_760_000_000);
    let pdf = b"%PDF-1.7\nlibrary-pack-attachment-fixture\n".to_vec();
    let expected_sha = sha256_hex(&pdf);
    let dowork = r#"<!doctype html><html><body>
<form id="submitForm" action="/mooc-ans/work/addStudentWorkNewWeb">
<input type="hidden" id="answertype501" value="4" />
<h2 class="mark_title">附件题</h2>
<div class="questionLi" id="question501" typeName="简答题">
<h3 class="mark_name"><p>请查看附件 [asset:a1]</p></h3>
<iframe class="attach-iframe" src="/ananas/common-modules/attachment/insertCloud.html" objectid="cccccccccccccccccccccccccccccccc" filename="report.pdf"></iframe>
</div>
</form></body></html>"#;

    let push_script = |env: &Env, with_course_page: bool| {
        env.push_ok(&one_course());
        if with_course_page {
            env.push_ok(COURSE_PAGE);
        }
        env.push_ok(WORK_LIST);
        env.push_ok(dowork);
        env.push_ok(r#"{"http":"https://pan-yz.chaoxingcdn.com/media/report.pdf?sig=secret"}"#);
        env.push_binary(pdf.clone(), Some("attachment; filename=\"report.pdf\""));
    };

    push_script(&env, true);
    let value = invoke(
        &env,
        Some(profile.id),
        InvocationSource::Local,
        "homework.files",
        json!({"course": "数据结构", "index": 1}),
    )
    .await
    .unwrap();
    let manifest: AssetManifest = serde_json::from_value(value.clone()).unwrap();
    assert_eq!(
        xxt_core::contract::v2::AssetManifestVersion::AS_STR,
        "xxt.asset-manifest/v1"
    );
    assert_eq!(manifest.stats.requested, 1);
    assert_eq!(manifest.stats.materialized, 1);
    let asset = &manifest.assets[0];
    assert_eq!(asset.qid.as_deref(), Some("501"));
    assert_eq!(asset.role, AssetRole::Attachment);
    assert_eq!(asset.status, AssetStatus::Materialized);
    assert_eq!(asset.sha256.as_deref(), Some(expected_sha.as_str()));
    assert_eq!(asset.mime.as_deref(), Some("application/pdf"));
    assert_eq!(asset.bytes, Some(pdf.len() as u64));
    assert_eq!(asset.filename.as_deref(), Some("report.pdf"));
    let path = PathBuf::from(asset.path.clone().unwrap());
    assert!(path.exists());
    assert_eq!(std::fs::read(&path).unwrap(), pdf);
    let text = value.to_string();
    assert!(!text.contains("cccccccccccccccccccccccccccccccc"));
    assert!(!text.contains("sig=secret"));
    assert!(!text.contains("chaoxingcdn"));
    assert!(!text.contains("http://") && !text.contains("https://"));

    push_script(&env, false);
    let second = invoke(
        &env,
        Some(profile.id),
        InvocationSource::Local,
        "homework.files",
        json!({"course": "数据结构", "index": 1}),
    )
    .await
    .unwrap();
    let reused: AssetManifest = serde_json::from_value(second).unwrap();
    assert_eq!(
        reused.assets[0].sha256.as_deref(),
        Some(expected_sha.as_str())
    );
    assert_eq!(reused.assets[0].bytes, Some(pdf.len() as u64));
}

#[tokio::test]
async fn homework_files_rejects_non_official_direct_url_without_fetching() {
    let env = Env::new("homework-files-whitelist");
    let profile = env.create_profile("13800001012", true, 1_760_000_000);
    env.push_ok(&one_course());
    env.push_ok(COURSE_PAGE);
    env.push_ok(WORK_LIST);
    env.push_ok(&dowork_with_direct_image("https://evil.example/img.png"));

    let value = invoke(
        &env,
        Some(profile.id),
        InvocationSource::Local,
        "homework.files",
        json!({"course": "数据结构", "index": 1}),
    )
    .await
    .unwrap();
    let manifest: AssetManifest = serde_json::from_value(value.clone()).unwrap();
    assert_eq!(manifest.assets[0].status, AssetStatus::Failed);
    assert_eq!(manifest.assets[0].role, AssetRole::StemImage);
    assert_eq!(manifest.stats.failed, 1);
    assert!(manifest.assets[0]
        .error
        .as_deref()
        .is_some_and(|e| e.contains("官方")));
    assert_eq!(env.replay.call_count(), 4);
    assert!(env
        .replay
        .calls()
        .iter()
        .all(|call| !call.url.contains("evil.example")));
    let text = value.to_string();
    assert!(!text.contains("https://evil.example/img.png"));
}

#[tokio::test]
async fn homework_files_detach_creates_reuses_checkpoint_and_executor_completes() {
    let env = Env::new("homework-files-detach");
    let profile = env.create_profile("13800001013", true, 1_760_000_000);
    let body = mp3_bytes();
    let expected_sha = sha256_hex(&body);

    let first = invoke(
        &env,
        Some(profile.id),
        InvocationSource::Local,
        "homework.files",
        json!({"course": "数据结构", "index": 1, "detach": true}),
    )
    .await
    .unwrap();
    let job: JobStatus = serde_json::from_value(first.clone()).unwrap();
    assert_eq!(
        xxt_core::contract::v2::JobStatusVersion::AS_STR,
        "xxt.job-status/v1"
    );
    assert_eq!(job.kind.as_str(), "materialize");
    assert_eq!(job.state, RunState::Running);
    assert!(job.result.is_none());
    assert!(job.events_cursor >= 0);
    assert_eq!(env.replay.call_count(), 0, "detach 不访问网络");

    let reused_value = invoke(
        &env,
        Some(profile.id),
        InvocationSource::Local,
        "homework.files",
        json!({"course": "数据结构", "index": 1, "detach": true}),
    )
    .await
    .unwrap();
    let reused: JobStatus = serde_json::from_value(reused_value).unwrap();
    assert_eq!(reused.run_id, job.run_id, "同业务输入复用活跃 run");
    assert_eq!(reused.state, RunState::Running);

    let checkpoint = {
        let config = Config::default();
        let mut store = env.open_store();
        let runs = Runs::new(&mut store, &config.notify);
        runs.read_checkpoint(&job.run_id).unwrap()
    };
    assert_eq!(checkpoint["version"], 1);
    assert_eq!(checkpoint["task"]["kind"], "homework_files");
    assert_eq!(checkpoint["task"]["course"], "数据结构");
    assert_eq!(checkpoint["task"]["index"], 1);
    let checkpoint_text = checkpoint.to_string();
    assert!(!checkpoint_text.contains("objectid"));
    assert!(!checkpoint_text.contains("answer"));
    assert!(!checkpoint_text.contains("http"));

    env.push_ok(&one_course());
    env.push_ok(COURSE_PAGE);
    env.push_ok(WORK_LIST);
    env.push_ok(&dowork_with_audio());
    env.push_ok(r#"{"http":"https://pan-yz.chaoxingcdn.com/media/sample.mp3"}"#);
    env.push_binary(body.clone(), None);

    let mut ctx = env.context(1_760_000_000);
    let done = run_materialize(&mut ctx, profile.id, &job.run_id, "worker-test")
        .await
        .unwrap();
    assert_eq!(done.state, RunState::Done);
    let result = done.result.clone().expect("done 应带 asset-manifest");
    let manifest: AssetManifest = serde_json::from_value(result).unwrap();
    assert_eq!(
        xxt_core::contract::v2::AssetManifestVersion::AS_STR,
        "xxt.asset-manifest/v1"
    );
    assert_eq!(manifest.stats.materialized, 1);
    assert_eq!(manifest.assets[0].role, AssetRole::Audio);
    assert_eq!(
        manifest.assets[0].sha256.as_deref(),
        Some(expected_sha.as_str())
    );
    assert_eq!(manifest.assets[0].mime.as_deref(), Some("audio/mpeg"));
    assert_eq!(manifest.assets[0].qid.as_deref(), Some("501"));
    let manifest_path = PathBuf::from(manifest.assets[0].path.clone().unwrap());
    assert!(manifest_path.exists());

    let again = {
        let mut ctx = env.context(1_760_000_100);
        run_materialize(&mut ctx, profile.id, &job.run_id, "worker-test-2")
            .await
            .unwrap()
    };
    assert_eq!(again.state, RunState::Done);
    assert_eq!(again.result, done.result);
    assert_eq!(env.replay.call_count(), 6, "已完成 run 再次执行不重复请求");
}

#[tokio::test]
async fn run_materialize_rate_limit_waits_then_resumes_from_checkpoint() {
    let env = Env::new("materialize-wait");
    let profile = env.create_profile("13800001014", true, 1_760_000_000);
    env.push_ok(&one_course());
    env.push_ok(&audio_datalist());
    env.push(err(xxt::proto::ProtoError::Risk {
        endpoint: "mooc2-ans/coursedata/stu-datalist".to_string(),
        until: Some(1_760_000_060_000),
    }));

    let task = MaterializeTask::CourseDownload {
        course: "数据结构".to_string(),
        clazzid: None,
        material: Some(3394101),
    };
    let mut ctx = env.context(1_760_000_000);
    let job = packs::library::create_materialize_run(&mut ctx, profile.id, task.clone())
        .await
        .unwrap();
    assert_eq!(job.state, RunState::Running);

    let mut ctx = env.context(1_760_000_000);
    let waiting = run_materialize(&mut ctx, profile.id, &job.run_id, "worker-wait")
        .await
        .unwrap();
    assert_eq!(waiting.state, RunState::Waiting);
    assert_eq!(
        waiting.waiting_reason,
        Some(xxt_core::contract::v2::manifest::PauseKind::Rate)
    );
    assert!(waiting.not_before.is_some_and(|at| at >= 1_760_000_001));
    assert!(waiting.result.is_none());

    let before_due = {
        let mut ctx = env.context(1_760_000_000);
        run_materialize(&mut ctx, profile.id, &job.run_id, "worker-wait")
            .await
            .unwrap()
    };
    assert_eq!(before_due.state, RunState::Waiting);

    env.push_ok(&one_course());
    env.push_ok(&audio_datalist());
    env.push_redirect("https://pan-yz.chaoxingcdn.com/media/retry.mp3");
    env.push_binary(mp3_bytes(), None);
    let mut ctx = env.context(1_760_000_070);
    let resumed = run_materialize(&mut ctx, profile.id, &job.run_id, "worker-resume")
        .await
        .unwrap();
    assert_eq!(resumed.state, RunState::Done);
    let manifest: AssetManifest = serde_json::from_value(resumed.result.unwrap()).unwrap();
    assert_eq!(manifest.stats.materialized, 1);
    assert_eq!(manifest.assets[0].mime.as_deref(), Some("audio/mpeg"));
}

fn course_download_task() -> MaterializeTask {
    MaterializeTask::CourseDownload {
        course: "数据结构".to_string(),
        clazzid: None,
        material: Some(3394101),
    }
}

fn event_payload(env: &Env, profile_id: i64, event_type: &str, run_id: &str) -> Option<Value> {
    let events = env
        .open_store()
        .events_after(profile_id, 0, Some(run_id), 50)
        .unwrap();
    events
        .into_iter()
        .find(|event| event.event_type == event_type)
        .map(|event| serde_json::from_str(&event.payload).unwrap())
}

#[tokio::test(start_paused = true)]
async fn run_materialize_captcha_binds_challenge_and_resumes_after_answer() {
    let env = Env::new("materialize-captcha");
    let now = 1_760_000_000;
    let profile = env.create_profile("13800001015", true, now);
    let task = course_download_task();
    let mut ctx = env.context(now);
    let job = packs::library::create_materialize_run(&mut ctx, profile.id, task)
        .await
        .unwrap();
    let run_id = job.run_id.clone();

    push_antispider_9010(&env, 4);
    let png = antispider_png();
    env.push_binary(png.clone(), None);

    let mut ctx = env.context(now);
    let waiting = run_materialize(&mut ctx, profile.id, &run_id, "worker-captcha")
        .await
        .unwrap();
    assert_eq!(waiting.state, RunState::Waiting);
    assert_eq!(
        waiting.waiting_reason,
        Some(xxt_core::contract::v2::manifest::PauseKind::Captcha)
    );
    let run = env.open_store().run(&run_id).unwrap().unwrap();
    assert_eq!(run.lease_owner, None);
    assert_eq!(run.lease_until, None);

    let challenge = env
        .open_store()
        .open_challenge_for_run(profile.id, &run_id, now)
        .unwrap()
        .expect("materialize 等待必须绑定开放 challenge");
    assert_eq!(challenge.state, CaptchaState::Pending);
    assert_eq!(
        challenge.purpose,
        xxt::kernel::store::CaptchaPurpose::Platform
    );
    assert_eq!(challenge.kind, "image");
    assert_eq!(challenge.scope, format!("materialize.antispider:{run_id}"));
    assert_eq!(challenge.expires_at, now + 300);
    assert!(challenge.context_enc.is_some());
    assert_eq!(challenge.run_id.as_deref(), Some(run_id.as_str()));
    assert_eq!(challenge.profile_id, Some(profile.id));
    assert!(challenge.payload.contains(&sha256_hex(&png)));
    assert_eq!(
        env.count(&format!(
            "SELECT COUNT(*) FROM captchas WHERE run_id = '{run_id}'"
        )),
        1
    );
    let pending = event_payload(&env, profile.id, "challenge.pending", &run_id)
        .expect("materialize 等待必须写 challenge.pending 事件");
    assert_eq!(pending["challenge_id"], challenge.id);
    assert_eq!(pending["kind"], "image");
    let waiting_event = event_payload(&env, profile.id, "run.waiting", &run_id)
        .expect("materialize 等待必须写 run.waiting 事件");
    assert_eq!(waiting_event["reason"], "captcha");

    env.push_status(302, "");
    assert_captcha_answer_consumed(&env, profile.id, &challenge.id).await;
    let posts_after_answer = env
        .replay
        .calls()
        .iter()
        .filter(|call| matches!(call.method, xxt::proto::transport::Method::Post))
        .count();

    env.push_ok(&one_course());
    env.push_ok(&audio_datalist());
    env.push_redirect("https://pan-yz.chaoxingcdn.com/media/retry.mp3");
    env.push_binary(mp3_bytes(), None);
    let done = invoke_at(
        &env,
        Some(profile.id),
        InvocationSource::Local,
        "run.resume",
        json!({"run": run_id}),
        now + 1,
    )
    .await
    .unwrap();
    let job: JobStatus = serde_json::from_value(done).unwrap();
    assert_eq!(job.state, RunState::Done);
    let manifest: AssetManifest = serde_json::from_value(job.result.unwrap()).unwrap();
    assert_eq!(manifest.stats.materialized, 1);
    let posts_after_resume = env
        .replay
        .calls()
        .iter()
        .filter(|call| matches!(call.method, xxt::proto::transport::Method::Post))
        .count();
    assert_eq!(
        posts_after_resume, posts_after_answer,
        "resume 只读重试，不重放写"
    );
    assert_eq!(env.count("SELECT COUNT(*) FROM write_intents"), 0);
}

#[tokio::test(start_paused = true)]
async fn run_materialize_captcha_image_error_fails_closed_without_challenge_or_waiting() {
    let env = Env::new("materialize-captcha-fail-closed");
    let now = 1_760_000_000;
    let profile = env.create_profile("13800001016", true, now);
    let mut ctx = env.context(now);
    let job = packs::library::create_materialize_run(&mut ctx, profile.id, course_download_task())
        .await
        .unwrap();
    let run_id = job.run_id.clone();

    push_antispider_9010(&env, 4);
    env.push_status(302, "");

    let mut ctx = env.context(now);
    let err = run_materialize(&mut ctx, profile.id, &run_id, "worker-bad-image")
        .await
        .unwrap_err();
    assert_eq!(err.code(), ErrorCode::Captcha);
    let run = env.open_store().run(&run_id).unwrap().unwrap();
    assert_eq!(run.state, xxt::kernel::store::RunState::Failed);
    assert_eq!(run.waiting_reason, None);
    assert_eq!(run.lease_owner, None);
    assert_eq!(run.lease_until, None);
    assert_eq!(env.count("SELECT COUNT(*) FROM captchas"), 0);
    assert!(event_payload(&env, profile.id, "challenge.pending", &run_id).is_none());
    assert!(event_payload(&env, profile.id, "run.waiting", &run_id).is_none());
    assert!(event_payload(&env, profile.id, "run.failed", &run_id).is_some());
}

#[tokio::test(start_paused = true)]
async fn run_materialize_captcha_image_auth_or_risk_waits_without_challenge() {
    let env = Env::new("materialize-captcha-auth-risk");
    let now = 1_760_000_000;
    let profile = env.create_profile("13800001017", true, now);
    let mut ctx = env.context(now);
    let auth_job =
        packs::library::create_materialize_run(&mut ctx, profile.id, course_download_task())
            .await
            .unwrap();
    push_antispider_9010(&env, 4);
    env.push_status(401, "");
    let mut ctx = env.context(now);
    let waiting = run_materialize(&mut ctx, profile.id, &auth_job.run_id, "worker-auth")
        .await
        .unwrap();
    assert_eq!(waiting.state, RunState::Waiting);
    assert_eq!(
        waiting.waiting_reason,
        Some(xxt_core::contract::v2::manifest::PauseKind::Auth)
    );
    assert_eq!(env.count("SELECT COUNT(*) FROM captchas"), 0);
    assert_eq!(
        env.count(&format!(
            "SELECT COUNT(*) FROM events WHERE run_id = '{}' AND type = 'challenge.pending'",
            auth_job.run_id
        )),
        0
    );

    let risk_profile = env.create_profile("13800001020", true, now + 10);
    let mut ctx = env.context(now + 10);
    let risk_job =
        packs::library::create_materialize_run(&mut ctx, risk_profile.id, course_download_task())
            .await
            .unwrap();
    push_antispider_9010(&env, 4);
    env.push(err(ProtoError::Risk {
        endpoint: "processVerifyPng.ac".to_string(),
        until: Some((now + 70) * 1000),
    }));
    let mut ctx = env.context(now + 10);
    let waiting = run_materialize(&mut ctx, risk_profile.id, &risk_job.run_id, "worker-risk")
        .await
        .unwrap();
    assert_eq!(waiting.state, RunState::Waiting);
    assert_eq!(
        waiting.waiting_reason,
        Some(xxt_core::contract::v2::manifest::PauseKind::Rate)
    );
    assert!(waiting.not_before.is_some_and(|at| at >= now + 11));
    assert_eq!(env.count("SELECT COUNT(*) FROM captchas"), 0);
    let risk_run = env.open_store().run(&risk_job.run_id).unwrap().unwrap();
    assert_eq!(risk_run.lease_owner, None);
}

#[tokio::test(start_paused = true)]
async fn run_materialize_captcha_reuses_open_challenge_without_second_image_or_row() {
    let env = Env::new("materialize-captcha-reuse");
    let now = 1_760_000_000;
    let profile = env.create_profile("13800001018", true, now);
    let mut ctx = env.context(now);
    let job = packs::library::create_materialize_run(&mut ctx, profile.id, course_download_task())
        .await
        .unwrap();
    let existing_id = {
        let mut store = env.open_store();
        let mut challenges = Challenges::new(&mut store, env.secrets.as_ref());
        challenges
            .create(
                NewChallenge {
                    profile_id: Some(profile.id),
                    run_id: Some(job.run_id.clone()),
                    purpose: ChallengePurpose::Platform,
                    kind: "image".to_string(),
                    scope: format!("materialize.antispider:{}", job.run_id),
                    payload: ChallengePayload {
                        prompt: Some("已有待解验证码".to_string()),
                        context: None,
                        assets: Vec::new(),
                    },
                    context: Some(ANTISPIDER_CONTEXT.to_vec()),
                    expires_at: now + 300,
                },
                now,
            )
            .unwrap()
            .id
    };

    push_antispider_9010(&env, 4);
    let mut ctx = env.context(now);
    let waiting = run_materialize(&mut ctx, profile.id, &job.run_id, "worker-reuse")
        .await
        .unwrap();
    assert_eq!(waiting.state, RunState::Waiting);
    let reused = env
        .open_store()
        .open_challenge_for_run(profile.id, &job.run_id, now)
        .unwrap()
        .expect("应复用开放 challenge");
    assert_eq!(reused.id, existing_id);
    assert_eq!(env.count("SELECT COUNT(*) FROM captchas"), 1);
    let pending = event_payload(&env, profile.id, "challenge.pending", &job.run_id)
        .expect("复用后仍发 challenge.pending 事件");
    assert_eq!(pending["challenge_id"], existing_id);
}

#[tokio::test(start_paused = true)]
async fn run_materialize_captcha_concurrent_claims_create_only_one_challenge() {
    let env = Env::new("materialize-captcha-concurrent");
    let now = 1_760_000_000;
    let profile = env.create_profile("13800001019", true, now);
    let mut ctx = env.context(now);
    let job = packs::library::create_materialize_run(&mut ctx, profile.id, course_download_task())
        .await
        .unwrap();
    let run_id = job.run_id.clone();
    push_antispider_9010(&env, 4);
    env.push_binary(antispider_png(), None);

    let mut first = env.context(now);
    let mut second = env.context(now);
    let (a, b) = tokio::join!(
        run_materialize(&mut first, profile.id, &run_id, "worker-a"),
        run_materialize(&mut second, profile.id, &run_id, "worker-b"),
    );
    let statuses = [a, b];
    assert!(
        statuses.iter().any(|result| result
            .as_ref()
            .is_ok_and(|status| status.state == RunState::Waiting)),
        "至少一个调用进入 waiting: {statuses:?}"
    );
    for result in &statuses {
        if let Err(err) = result {
            assert_eq!(err.code(), ErrorCode::RunBusy);
        }
    }
    let run = env.open_store().run(&run_id).unwrap().unwrap();
    assert_eq!(run.state, xxt::kernel::store::RunState::Waiting);
    assert_eq!(
        run.waiting_reason,
        Some(xxt::kernel::store::WaitingReason::Captcha)
    );
    assert_eq!(env.count("SELECT COUNT(*) FROM captchas"), 1);
    assert!(env
        .open_store()
        .open_challenge_for_run(profile.id, &run_id, now)
        .unwrap()
        .is_some());
}

#[tokio::test]
async fn errors_are_stable_and_safe() {
    let env = Env::new("errors");
    let profile = env.create_profile("13800001111", true, 1_760_000_000);

    let no_profile = invoke(
        &env,
        None,
        InvocationSource::Local,
        "course.list",
        json!({}),
    )
    .await
    .unwrap_err();
    assert_eq!(
        no_profile.code(),
        xxt::kernel::error::ErrorCode::ProfileRequired
    );

    let no_login = env.create_profile("13800001112", false, 1_760_000_000);
    let unauth = invoke(
        &env,
        Some(no_login.id),
        InvocationSource::Local,
        "course.list",
        json!({}),
    )
    .await
    .unwrap_err();
    assert_eq!(unauth.code(), xxt::kernel::error::ErrorCode::Auth);

    env.push(err(xxt::proto::ProtoError::Risk {
        endpoint: "mooc2-ans/courselistdata".to_string(),
        until: None,
    }));
    let risk = invoke(
        &env,
        Some(profile.id),
        InvocationSource::Local,
        "course.list",
        json!({}),
    )
    .await
    .unwrap_err();
    assert_eq!(risk.code(), xxt::kernel::error::ErrorCode::RiskControl);
    assert!(risk.message().contains("风控") || risk.message().contains("退避"));

    env.push_ok(&one_course());
    env.push_ok(COURSE_PAGE);
    env.push_ok(CHAPTERS_DRIFT);
    let drift = invoke(
        &env,
        Some(profile.id),
        InvocationSource::Local,
        "course.show",
        json!({"course": "数据结构"}),
    )
    .await
    .unwrap_err();
    assert_eq!(drift.code(), xxt::kernel::error::ErrorCode::ParseDrift);

    env.push_ok(&one_course());
    env.push_ok(WORK_LIST_DRIFT);
    let list_drift = invoke(
        &env,
        Some(profile.id),
        InvocationSource::Local,
        "homework.list",
        json!({"course": "数据结构"}),
    )
    .await
    .unwrap_err();
    assert_eq!(list_drift.code(), xxt::kernel::error::ErrorCode::ParseDrift);

    env.push_ok(&one_course());
    env.push_ok(WORK_LIST);
    env.push_ok("<html><body>not a dowork page</body></html>");
    let question_drift = invoke(
        &env,
        Some(profile.id),
        InvocationSource::Local,
        "homework.questions",
        json!({"course": "数据结构", "index": 1}),
    )
    .await
    .unwrap_err();
    assert_eq!(
        question_drift.code(),
        xxt::kernel::error::ErrorCode::ParseDrift
    );
    let serialized = serde_json::to_string(&question_drift.envelope()).unwrap();
    assert!(!serialized.contains("token-library"));
    assert!(!serialized.contains("13800001111"));
}

#[tokio::test]
async fn pagination_rejects_invalid_limit_and_cursor() {
    let env = Env::new("pagination-errors");
    let profile = env.create_profile("13800001113", true, 1_760_000_000);
    env.push_ok(SCHEDULE);
    env.push_ok(&one_course());
    let too_many = invoke(
        &env,
        Some(profile.id),
        InvocationSource::Local,
        "course.list",
        json!({"limit": 51}),
    )
    .await
    .unwrap_err();
    assert_eq!(too_many.code(), xxt::kernel::error::ErrorCode::InvalidArgs);

    env.push_ok(SCHEDULE);
    env.push_ok(&one_course());
    let bad_cursor = invoke(
        &env,
        Some(profile.id),
        InvocationSource::Local,
        "course.list",
        json!({"cursor": "not-a-cursor"}),
    )
    .await
    .unwrap_err();
    assert_eq!(
        bad_cursor.code(),
        xxt::kernel::error::ErrorCode::InvalidArgs
    );
}

#[tokio::test]
async fn course_show_and_homework_questions_drift_errors_are_parse_drift() {
    let env = Env::new("drift-questions");
    let profile = env.create_profile("13800001114", true, 1_760_000_000);
    env.push_ok(&one_course());
    env.push_ok(COURSE_PAGE);
    env.push_ok(WORK_LIST);
    env.push_ok("<html><body>not a dowork page</body></html>");
    let question_drift = invoke(
        &env,
        Some(profile.id),
        InvocationSource::Local,
        "homework.questions",
        json!({"course": "数据结构", "index": 1}),
    )
    .await
    .unwrap_err();
    assert_eq!(
        question_drift.code(),
        xxt::kernel::error::ErrorCode::ParseDrift
    );
}

#[tokio::test]
async fn homework_files_sync_empty_assets_returns_empty_manifest() {
    let env = Env::new("homework-files-empty");
    let profile = env.create_profile("13800001115", true, 1_760_000_000);
    env.push_ok(&one_course());
    env.push_ok(COURSE_PAGE);
    env.push_ok(WORK_LIST);
    env.push_ok(
        &dowork_with_direct_image("https://mooc1.chaoxing.com/fake.png").replace(
            "<img src=\"https://mooc1.chaoxing.com/fake.png\" alt=\"figure\" />",
            "",
        ),
    );

    let value = invoke(
        &env,
        Some(profile.id),
        InvocationSource::Local,
        "homework.files",
        json!({"course": "数据结构", "index": 1}),
    )
    .await
    .unwrap();
    let manifest: AssetManifest = serde_json::from_value(value).unwrap();
    assert_eq!(manifest.stats.requested, 0);
    assert!(manifest.assets.is_empty());
    assert_eq!(manifest.stats.bytes, 0);
}

#[tokio::test]
async fn materialize_output_untagged_shape_parses_both_variants() {
    let job = json!({
        "schema_version": "xxt.job-status/v1",
        "run_id": "run_abc",
        "kind": "materialize",
        "state": "running",
        "progress": {"bytes": 42},
        "attempts": 0,
        "events_cursor": 0,
        "created_at": 1,
        "updated_at": 1
    });
    let parsed: MaterializeOutput = serde_json::from_value(job).unwrap();
    assert!(matches!(parsed, MaterializeOutput::Job(_)));
}

#[tokio::test]
async fn course_materials_dedupes_nested_li_and_dt_and_cursor_continues() {
    let env = Env::new("course-materials-dedupe");
    let profile = env.create_profile("13800001116", true, 1_760_000_000);
    let html = r#"<html><body><dl class="datalist">
        <li class="dataBody_file" onclick="toOpen('alpha','afolder',101,'','','',1,2,'clz','enc-101','','0','')"></li>
        <dt onclick="toOpen('alpha','afolder',101,'','','',1,2,'clz','enc-101','','0','',1)">alpha</dt>
        <li class="dataBody_file" onclick="toOpen('beta.pdf','pdf',102,'','','',1,2,'clz','enc-102','','0','')"></li>
        <dt onclick="toOpen('beta.pdf','pdf',102,'','','',1,2,'clz','enc-102','','0','',1)">beta.pdf</dt>
        <dt onclick="toOpen('gamma.pdf','pdf',103,'','','',1,2,'clz','enc-103','','0','')">gamma.pdf</dt>
    </dl></body></html>"#;

    env.push_ok(&one_course());
    env.push_ok(html);
    let first = invoke(
        &env,
        Some(profile.id),
        InvocationSource::Local,
        "course.materials",
        json!({"course": "数据结构", "limit": 2}),
    )
    .await
    .unwrap();
    let first_list: MaterialList = serde_json::from_value(first).unwrap();
    let first_ids: Vec<i64> = first_list.items.iter().map(|item| item.data_id).collect();
    assert_eq!(
        first_ids,
        vec![101, 102],
        "嵌套 li/dt 的同一 data_id 只出现一次"
    );
    let cursor = first_list.next_cursor.expect("还有下一页");

    env.push_ok(&one_course());
    env.push_ok(html);
    let second = invoke(
        &env,
        Some(profile.id),
        InvocationSource::Local,
        "course.materials",
        json!({"course": "数据结构", "limit": 2, "cursor": cursor}),
    )
    .await
    .unwrap();
    let second_list: MaterialList = serde_json::from_value(second).unwrap();
    let second_ids: Vec<i64> = second_list.items.iter().map(|item| item.data_id).collect();
    assert_eq!(second_ids, vec![103], "游标从未去重的页偏移续页");
    assert!(second_list.next_cursor.is_none());
}

#[tokio::test]
async fn homework_show_follows_task_redirect_before_parsing_meta() {
    let env = Env::new("homework-show-redirect");
    let profile = env.create_profile("13800001117", true, 1_760_000_000);
    env.push_ok(&one_course());
    env.push_ok(COURSE_PAGE);
    env.push_ok(WORK_LIST);
    env.push_redirect("https://mooc1.chaoxing.com/mooc-ans/mooc2/work/dowork?workId=202");
    env.push_ok(META_HTML);

    let value = invoke(
        &env,
        Some(profile.id),
        InvocationSource::Local,
        "homework.show",
        json!({"course": "数据结构", "n": 2}),
    )
    .await
    .unwrap();
    let detail: HomeworkDetail = serde_json::from_value(value).unwrap();
    assert_eq!(detail.title.as_deref(), Some("大作业"));
    assert_eq!(detail.question_count, Some(1));
    assert_eq!(detail.full_score, Some(100));
    assert!(detail
        .deadline
        .as_deref()
        .is_some_and(|d| d.contains("11-24")));
}

#[tokio::test]
async fn homework_show_ignores_question_text_score_and_falls_back_to_list_title() {
    let env = Env::new("homework-show-fallback");
    let profile = env.create_profile("13800001118", true, 1_760_000_000);
    env.push_ok(&one_course());
    env.push_ok(COURSE_PAGE);
    env.push_ok(WORK_LIST);
    env.push_ok(
        r#"<html><body><h2 class="mark_title">单选题</h2>
        <span>题量: 100</span><span>满分: 100</span>
        <p>学生成绩必须在0-100分之间，这属于（ ）。</p></body></html>"#,
    );

    let value = invoke(
        &env,
        Some(profile.id),
        InvocationSource::Local,
        "homework.show",
        json!({"course": "数据结构", "n": 2}),
    )
    .await
    .unwrap();
    let detail: HomeworkDetail = serde_json::from_value(value).unwrap();
    assert_eq!(detail.title.as_deref(), Some("第二章 导数与微分 作业"));
    assert_eq!(detail.question_count, Some(100));
    assert_eq!(detail.full_score, Some(100));
    assert_eq!(detail.score, None);
}

#[tokio::test]
async fn homework_questions_and_files_treat_view_page_as_read_only() {
    let env = Env::new("homework-view-read-only");
    let profile = env.create_profile("13800001119", true, 1_760_000_000);
    let view_url = "https://mooc1.chaoxing.com/mooc-ans/mooc2/work/view?workId=202";
    let view_page = r#"<html><body><h2 class="mark_title">第四章小测</h2>
        <span>题量: 10</span><span>满分: 100</span></body></html>"#;

    env.push_ok(&one_course());
    env.push_ok(COURSE_PAGE);
    env.push_ok(WORK_LIST);
    env.push_redirect(view_url);
    env.push_ok(view_page);
    let value = invoke(
        &env,
        Some(profile.id),
        InvocationSource::Local,
        "homework.questions",
        json!({"course": "数据结构", "index": 2}),
    )
    .await
    .unwrap();
    let set: QuestionSet = serde_json::from_value(value).unwrap();
    assert!(set.questions.is_empty(), "只读查看页没有作答题目");

    env.push_ok(&one_course());
    env.push_ok(WORK_LIST);
    env.push_redirect(view_url);
    env.push_ok(view_page);
    let value = invoke(
        &env,
        Some(profile.id),
        InvocationSource::Local,
        "homework.files",
        json!({"course": "数据结构", "index": 2}),
    )
    .await
    .unwrap();
    let manifest: AssetManifest = serde_json::from_value(value).unwrap();
    assert_eq!(manifest.stats.requested, 0);
    assert!(manifest.assets.is_empty());
}

#[tokio::test]
async fn homework_result_returns_graded_result_and_follows_redirect() {
    let env = Env::new("homework-result-graded");
    let profile = env.create_profile("13800001120", true, 1_760_000_000);
    env.push_ok(&one_course());
    env.push_ok(COURSE_PAGE);
    env.push_ok(WORK_LIST);
    env.push_redirect("https://mooc1.chaoxing.com/mooc-ans/mooc2/work/task?workId=203&enc=w-203");
    env.push_ok(RESULT_HTML);

    let value = invoke(
        &env,
        Some(profile.id),
        InvocationSource::Local,
        "homework.result",
        json!({"course": "数据结构", "n": 3}),
    )
    .await
    .unwrap();
    let result: HomeworkResult = serde_json::from_value(value.clone()).unwrap();
    assert_eq!(HomeworkResultVersion::AS_STR, "xxt.homework-result/v1");
    assert_eq!(result.course, "数据结构");
    assert_eq!(result.index, 3);
    assert_eq!(result.status, "已完成");
    assert_eq!(result.title, "Unit 6 期末复习（线上打卡6+加分）结束篇");
    assert_eq!(result.declared_count, Some(23));
    assert_eq!(result.full_score.as_deref(), Some("100"));
    assert_eq!(result.score.as_deref(), Some("65.1"));
    assert_eq!(result.sections.len(), 1);
    assert_eq!(result.sections[0].title, "一. 单选题（共23题，100分）");
    assert_eq!(result.sections[0].count, Some(23));
    assert_eq!(result.sections[0].full_score.as_deref(), Some("100"));
    assert_eq!(result.questions.len(), 23);
    let first = &result.questions[0];
    assert_eq!(first.number, 1);
    assert_eq!(first.qid, "406563186");
    assert_eq!(first.kind, "单选题");
    assert!(!first.stem.is_empty());
    assert_eq!(first.options.len(), 4);
    assert_eq!(first.options[0].key, "A");
    assert_eq!(first.options[0].label, "A");
    assert!(!first.options[0].text.is_empty());
    assert_eq!(first.my_answer.as_deref(), Some("C"));
    assert_eq!(first.correct_answer.as_deref(), Some("C"));
    assert_eq!(first.score.as_deref(), Some("4.3"));
    let wrong = &result.questions[4];
    assert_eq!(wrong.my_answer.as_deref(), Some("B"));
    assert_eq!(wrong.correct_answer.as_deref(), Some("A"));
    assert_eq!(wrong.score.as_deref(), Some("0"));

    let text = value.to_string();
    for forbidden in [
        "uid-library",
        "token-library",
        "13800001120",
        "https://",
        "enc=w-203",
    ] {
        assert!(!text.contains(forbidden), "结果泄露了 {forbidden}：{text}");
    }
    for field in ["url", "cookie", "token", "phone", "uid", "fid", "enc"] {
        assert!(value.get(field).is_none(), "结果不应包含 {field} 字段");
    }
    let mut with_extra = value;
    with_extra.as_object_mut().unwrap().insert(
        "url".to_string(),
        json!("https://mooc1.chaoxing.com/secret"),
    );
    assert!(
        serde_json::from_value::<HomeworkResult>(with_extra).is_err(),
        "契约必须拒绝未知字段"
    );
}

#[tokio::test]
async fn homework_result_rejects_unsubmitted_and_ungraded_work() {
    let env = Env::new("homework-result-pending");
    let profile = env.create_profile("13800001121", true, 1_760_000_000);

    env.push_ok(&one_course());
    env.push_ok(COURSE_PAGE);
    env.push_ok(WORK_LIST);
    let unsubmitted = invoke(
        &env,
        Some(profile.id),
        InvocationSource::Local,
        "homework.result",
        json!({"course": "数据结构", "index": 2}),
    )
    .await
    .unwrap_err();
    assert_eq!(unsubmitted.code(), ErrorCode::Conflict);
    assert!(
        unsubmitted.message().contains("尚未提交"),
        "{}",
        unsubmitted.message()
    );
    assert_eq!(env.replay.call_count(), 3, "未交作业不得请求结果页");

    env.push_ok(&one_course());
    env.push_ok(WORK_LIST);
    env.push_ok(META_HTML);
    let ungraded = invoke(
        &env,
        Some(profile.id),
        InvocationSource::Local,
        "homework.result",
        json!({"course": "数据结构", "index": 1}),
    )
    .await
    .unwrap_err();
    assert_eq!(
        ungraded.code(),
        ErrorCode::Conflict,
        "{}",
        ungraded.message()
    );
    assert!(
        ungraded.message().contains("尚未批阅"),
        "{}",
        ungraded.message()
    );
}

/// 待批阅（`evalview`）与只读题目页（`biz2`）即使有 mark_title 和 questionLi，
/// 也不能当成功结果输出 0 分、空答案。
#[tokio::test]
async fn homework_result_rejects_pending_and_readonly_pages_as_conflict() {
    let env = Env::new("homework-result-ungraded");
    let profile = env.create_profile("13800001126", true, 1_760_000_000);
    for (i, (tag, body)) in [
        ("evalview", EVALVIEW_PENDING),
        ("biz2", BIZ2_HTML),
        ("pending-stu-answer", PENDING_STU_ANSWER_HTML),
    ]
    .into_iter()
    .enumerate()
    {
        env.push_ok(&one_course());
        if i == 0 {
            env.push_ok(COURSE_PAGE);
        }
        env.push_ok(WORK_LIST);
        env.push_redirect(
            "https://mooc1.chaoxing.com/mooc-ans/mooc2/work/task?workId=203&enc=w-203",
        );
        env.push_ok(body);
        let error = invoke(
            &env,
            Some(profile.id),
            InvocationSource::Local,
            "homework.result",
            json!({"course": "数据结构", "index": 3}),
        )
        .await
        .unwrap_err();
        assert_eq!(
            error.code(),
            ErrorCode::Conflict,
            "{tag}: {}",
            error.message()
        );
        assert!(
            error.message().contains("尚未批阅"),
            "{tag}: {}",
            error.message()
        );
    }
}

/// db1 的分区满分 87.5/12.5 不能截成 87/12；hp1 的多空答案按换行保留每一空。
#[tokio::test]
async fn homework_result_keeps_decimal_scores_and_multi_blank_answers() {
    let env = Env::new("homework-result-decimal");
    let profile = env.create_profile("13800001127", true, 1_760_000_000);

    env.push_ok(&one_course());
    env.push_ok(COURSE_PAGE);
    env.push_ok(WORK_LIST);
    env.push_redirect("https://mooc1.chaoxing.com/mooc-ans/mooc2/work/task?workId=203&enc=w-203");
    env.push_ok(DB1_HTML);
    let value = invoke(
        &env,
        Some(profile.id),
        InvocationSource::Local,
        "homework.result",
        json!({"course": "数据结构", "index": 3}),
    )
    .await
    .unwrap();
    let result: HomeworkResult = serde_json::from_value(value).unwrap();
    assert_eq!(result.sections.len(), 2);
    assert_eq!(result.sections[0].full_score.as_deref(), Some("87.5"));
    assert_eq!(result.sections[1].full_score.as_deref(), Some("12.5"));

    env.push_ok(&one_course());
    env.push_ok(WORK_LIST);
    env.push_redirect("https://mooc1.chaoxing.com/mooc-ans/mooc2/work/task?workId=203&enc=w-203");
    env.push_ok(HP1_HTML);
    let value = invoke(
        &env,
        Some(profile.id),
        InvocationSource::Local,
        "homework.result",
        json!({"course": "数据结构", "index": 3}),
    )
    .await
    .unwrap();
    let result: HomeworkResult = serde_json::from_value(value).unwrap();
    let first = result
        .questions
        .iter()
        .find(|question| question.qid == "405242412")
        .expect("应有填空题 405242412");
    assert_eq!(
        first.my_answer.as_deref(),
        Some("(1) implements\n(2) ActionEvent\n(3) extendsFrame\n(4) quit\n(5) newMonitor()")
    );
    assert_eq!(
        first.correct_answer.as_deref(),
        Some("(1) implements\n(2) ActionEvent\n(3) extends Frame\n(4) quit\n(5) new Monitor()")
    );
    assert!(
        first.stem.contains("import java.awt.event.*;"),
        "{}",
        first.stem
    );
}

#[tokio::test]
async fn homework_result_treats_old_view_page_as_conflict_not_drift() {
    let env = Env::new("homework-result-view");
    let profile = env.create_profile("13800001122", true, 1_760_000_000);
    let view_url = "https://mooc1.chaoxing.com/mooc-ans/mooc2/work/view?workId=203";
    let view_page = r#"<html><body><h2 class="mark_title">第三章 不定积分 作业</h2>
        <div class="infoHead"><span>题量: 10</span><span>满分: 100</span></div></body></html>"#;
    env.push_ok(&one_course());
    env.push_ok(COURSE_PAGE);
    env.push_ok(WORK_LIST);
    env.push_redirect(view_url);
    env.push_ok(view_page);

    let error = invoke(
        &env,
        Some(profile.id),
        InvocationSource::Local,
        "homework.result",
        json!({"course": "数据结构", "index": 3}),
    )
    .await
    .unwrap_err();
    assert_eq!(error.code(), ErrorCode::Conflict);
    assert!(error.message().contains("尚未批阅"), "{}", error.message());
}

#[tokio::test]
async fn homework_result_reports_parse_drift_on_broken_result_page() {
    let env = Env::new("homework-result-drift");
    let profile = env.create_profile("13800001123", true, 1_760_000_000);

    env.push_ok(&one_course());
    env.push_ok(COURSE_PAGE);
    env.push_ok(WORK_LIST);
    env.push_ok(
        r#"<html><body><h2 class="mark_title">Unit 6 期末复习</h2>
        <div class="infoHead"><span>题量: 23</span><span>满分: 100</span></div>
        <div class="resultNum">智能分析 65.1 分</div></body></html>"#,
    );
    let drift = invoke(
        &env,
        Some(profile.id),
        InvocationSource::Local,
        "homework.result",
        json!({"course": "数据结构", "index": 3}),
    )
    .await
    .unwrap_err();
    assert_eq!(drift.code(), ErrorCode::ParseDrift);
    assert_eq!(
        drift.details(),
        Some(&json!({"endpoint": "mooc-ans/work/task"}))
    );

    env.push_ok(&one_course());
    env.push_ok(WORK_LIST);
    env.push_ok(
        r#"<html><body><h2 class="mark_title">Unit 6 期末复习</h2>
        <div class="infoHead"><span>题量: 1</span><span>满分: 100</span></div>
        <div class="questionLi" id="question1"></div></body></html>"#,
    );
    let broken_question = invoke(
        &env,
        Some(profile.id),
        InvocationSource::Local,
        "homework.result",
        json!({"course": "数据结构", "index": 3}),
    )
    .await
    .unwrap_err();
    assert_eq!(
        broken_question.code(),
        ErrorCode::ParseDrift,
        "{}",
        broken_question.message()
    );

    env.push_ok(&one_course());
    env.push_ok(WORK_LIST);
    env.push_ok("");
    let empty = invoke(
        &env,
        Some(profile.id),
        InvocationSource::Local,
        "homework.result",
        json!({"course": "数据结构", "index": 3}),
    )
    .await
    .unwrap_err();
    assert_eq!(empty.code(), ErrorCode::ParseDrift);

    env.push_ok(&one_course());
    env.push_ok(WORK_LIST);
    env.push_ok(
        r#"<html><body><div class="infoHead"><span>题量: 1</span><span>满分: 100</span></div>
        <div class="questionLi" id="question1"><h3 class="mark_name">no title</h3></div></body></html>"#,
    );
    let missing_title = invoke(
        &env,
        Some(profile.id),
        InvocationSource::Local,
        "homework.result",
        json!({"course": "数据结构", "index": 3}),
    )
    .await
    .unwrap_err();
    assert_eq!(missing_title.code(), ErrorCode::ParseDrift);
}

#[tokio::test]
async fn homework_result_treats_answering_page_redirect_as_unavailable() {
    let env = Env::new("homework-result-dowork");
    let profile = env.create_profile("13800001125", true, 1_760_000_000);
    env.push_ok(&one_course());
    env.push_ok(COURSE_PAGE);
    env.push_ok(WORK_LIST);
    env.push_redirect("https://mooc1.chaoxing.com/mooc-ans/mooc2/work/dowork?workId=203");
    env.push_ok(FINAL_QUIZ);

    let error = invoke(
        &env,
        Some(profile.id),
        InvocationSource::Local,
        "homework.result",
        json!({"course": "数据结构", "index": 3}),
    )
    .await
    .unwrap_err();
    assert_eq!(error.code(), ErrorCode::Conflict);
    assert!(
        error.message().contains("不提供批阅结果"),
        "{}",
        error.message()
    );
}

#[tokio::test]
async fn homework_result_validates_profile_and_index() {
    let env = Env::new("homework-result-args");
    let profile = env.create_profile("13800001124", true, 1_760_000_000);

    let no_profile = invoke(
        &env,
        None,
        InvocationSource::Local,
        "homework.result",
        json!({"course": "数据结构", "n": 1}),
    )
    .await
    .unwrap_err();
    assert_eq!(no_profile.code(), ErrorCode::ProfileRequired);

    for (args, message) in [
        (json!({"course": "数据结构"}), "缺少作业序号 index"),
        (json!({"course": "数据结构", "n": 0}), "作业序号从 1 开始"),
        (
            json!({"course": "数据结构", "index": 1, "n": 2}),
            "index 与 n 不一致",
        ),
    ] {
        let error = invoke(
            &env,
            Some(profile.id),
            InvocationSource::Local,
            "homework.result",
            args,
        )
        .await
        .unwrap_err();
        assert_eq!(error.code(), ErrorCode::InvalidArgs);
        assert!(error.message().contains(message), "{}", error.message());
    }
}

#[tokio::test(start_paused = true)]
async fn course_list_9010_returns_runless_challenge_and_reruns_after_answer() {
    let env = Env::new("read-course-captcha");
    let profile = env.create_profile("13800001201", true, 1_760_000_000);
    env.push_ok(SCHEDULE);
    push_antispider_9010(&env, 4);
    let png = antispider_png();
    env.push_binary(png.clone(), None);
    env.push_status(302, "");

    let challenge = invoke(
        &env,
        Some(profile.id),
        InvocationSource::Agent,
        "course.list",
        json!({}),
    )
    .await
    .unwrap();
    assert_eq!(challenge["schema_version"], "xxt.challenge/v1");
    assert_eq!(challenge["kind"], "image");
    let challenge_id = challenge["id"].as_str().unwrap().to_string();
    assert_eq!(
        challenge["next"],
        json!({
            "kind": "command",
            "command": ["captcha", "answer", challenge_id, "--input", "answer.json"],
        })
    );
    let prompt = challenge["payload"]["prompt"].as_str().unwrap();
    assert!(prompt.contains("course.list"), "{prompt}");
    assert!(prompt.contains("captcha answer"), "{prompt}");
    let asset = &challenge["payload"]["assets"][0];
    let sha256 = sha256_hex(&png);
    assert_eq!(asset["sha256"], sha256);
    assert_eq!(asset["mime"], "image/png");
    assert_eq!(asset["bytes"], png.len() as u64);
    assert_eq!(asset["role"], "image");

    let row = env.open_store().captcha(&challenge_id).unwrap().unwrap();
    assert_eq!(row.profile_id, Some(profile.id));
    assert_eq!(row.run_id, None);
    assert_eq!(row.purpose, xxt::kernel::store::CaptchaPurpose::Platform);
    assert_eq!(row.kind, "image");
    assert_eq!(row.scope, "read.antispider:course.list");
    assert_eq!(row.expires_at, 1_760_000_300);
    assert!(row.context_enc.is_some());
    assert_eq!(env.count("SELECT COUNT(*) FROM captchas"), 1);

    let pending = invoke(
        &env,
        Some(profile.id),
        InvocationSource::Agent,
        "captcha.pending",
        json!({}),
    )
    .await
    .unwrap();
    assert_eq!(pending["schema_version"], "xxt.challenge-list/v1");
    let entries = pending["challenges"].as_array().unwrap();
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0]["id"], challenge_id);
    assert!(entries[0]["run_id"].is_null());
    assert_eq!(entries[0]["purpose"], "platform");
    assert_eq!(entries[0]["kind"], "image");
    assert_eq!(entries[0]["scope"], "read.antispider:course.list");
    assert_eq!(entries[0]["payload"]["assets"][0]["role"], "image");

    assert_no_challenge_pending_event(&env, profile.id).await;

    let cas = Cas::new(TempRoot::new());
    let (blob, mut file) = cas.open(Some(profile.id), &sha256).unwrap();
    let mut stored = Vec::new();
    file.read_to_end(&mut stored).unwrap();
    assert_eq!(stored, png);
    assert_eq!(blob.mime, "image/png");

    let calls = env.replay.calls();
    let binary_calls: Vec<_> = calls.iter().filter(|call| call.binary).collect();
    assert_eq!(binary_calls.len(), 1);
    assert_eq!(binary_calls[0].profile_id, profile.id);
    assert_eq!(
        binary_calls[0].referer.as_deref(),
        Some("https://mooc1.chaoxing.com/")
    );
    assert!(binary_calls[0]
        .cookies
        .contains(&("_uid".to_string(), "uid-library".to_string())));

    assert_captcha_answer_consumed(&env, profile.id, &challenge_id).await;

    env.push_ok(SCHEDULE);
    env.push_ok(&one_course());
    let rerun = invoke(
        &env,
        Some(profile.id),
        InvocationSource::Agent,
        "course.list",
        json!({}),
    )
    .await
    .unwrap();
    assert_eq!(rerun["schema_version"], "xxt.course-list/v1");
    assert_eq!(rerun["items"][0]["name"], "数据结构");
}

#[tokio::test(start_paused = true)]
async fn repeat_course_list_read_reuses_open_runless_challenge_without_new_row() {
    let env = Env::new("read-course-captcha-reuse");
    let profile = env.create_profile("13800001202", true, 1_760_000_000);
    let decoy_scope = {
        let mut store = env.open_store();
        let mut challenges = Challenges::new(&mut store, env.secrets.as_ref());
        challenges
            .create(
                NewChallenge {
                    profile_id: Some(profile.id),
                    run_id: Some("decoy-run".to_string()),
                    purpose: ChallengePurpose::Platform,
                    kind: "image".to_string(),
                    scope: "read.antispider:course.list".to_string(),
                    payload: ChallengePayload {
                        prompt: Some("decoy-run".to_string()),
                        context: None,
                        assets: Vec::new(),
                    },
                    context: None,
                    expires_at: 1_760_000_300,
                },
                1_759_999_980,
            )
            .unwrap();
        challenges
            .create(
                NewChallenge {
                    profile_id: Some(profile.id),
                    run_id: None,
                    purpose: ChallengePurpose::Platform,
                    kind: "image".to_string(),
                    scope: "read.antispider:homework.result".to_string(),
                    payload: ChallengePayload {
                        prompt: Some("decoy-scope".to_string()),
                        context: None,
                        assets: Vec::new(),
                    },
                    context: None,
                    expires_at: 1_760_000_300,
                },
                1_759_999_990,
            )
            .unwrap();
        let existing = challenges
            .create(
                NewChallenge {
                    profile_id: Some(profile.id),
                    run_id: None,
                    purpose: ChallengePurpose::Platform,
                    kind: "image".to_string(),
                    scope: "read.antispider:course.list".to_string(),
                    payload: ChallengePayload {
                        prompt: Some("已有待解验证码".to_string()),
                        context: None,
                        assets: Vec::new(),
                    },
                    context: Some(ANTISPIDER_CONTEXT.to_vec()),
                    expires_at: 1_760_000_300,
                },
                1_760_000_000,
            )
            .unwrap();
        existing.id
    };
    assert_eq!(env.count("SELECT COUNT(*) FROM captchas"), 3);
    env.push_ok(SCHEDULE);
    push_antispider_9010(&env, 4);

    let challenge = invoke(
        &env,
        Some(profile.id),
        InvocationSource::Agent,
        "course.list",
        json!({}),
    )
    .await
    .unwrap();
    assert_eq!(challenge["schema_version"], "xxt.challenge/v1");
    assert_eq!(challenge["id"], decoy_scope);
    assert_eq!(challenge["payload"]["prompt"], "已有待解验证码");
    assert_eq!(env.count("SELECT COUNT(*) FROM captchas"), 3);
    assert_eq!(env.replay.call_count(), 5);
    assert!(env.replay.calls().iter().all(|call| !call.binary));

    let pending = invoke(
        &env,
        Some(profile.id),
        InvocationSource::Agent,
        "captcha.pending",
        json!({}),
    )
    .await
    .unwrap();
    let entries = pending["challenges"].as_array().unwrap();
    assert_eq!(entries.len(), 3);
    let reused = entries
        .iter()
        .find(|entry| entry["id"] == decoy_scope)
        .unwrap();
    assert!(reused["run_id"].is_null());
    assert_eq!(reused["scope"], "read.antispider:course.list");
}

#[tokio::test(start_paused = true)]
async fn read_captcha_image_failure_falls_back_to_original_error_without_challenge_row() {
    let env = Env::new("read-course-captcha-image-fail");
    let profile = env.create_profile("13800001203", true, 1_760_000_000);
    env.push_ok(SCHEDULE);
    push_antispider_9010(&env, 4);
    env.push_status(401, "login required");

    let error = invoke(
        &env,
        Some(profile.id),
        InvocationSource::Agent,
        "course.list",
        json!({}),
    )
    .await
    .unwrap_err();
    assert_eq!(error.code(), ErrorCode::Captcha);
    let endpoint = error
        .details()
        .and_then(|details| details.get("endpoint"))
        .and_then(Value::as_str)
        .unwrap();
    assert!(!endpoint.is_empty());
    assert!(
        error.message().contains("触发平台安全校验"),
        "{}",
        error.message()
    );
    assert_eq!(env.count("SELECT COUNT(*) FROM captchas"), 0);

    let pending = invoke(
        &env,
        Some(profile.id),
        InvocationSource::Agent,
        "captcha.pending",
        json!({}),
    )
    .await
    .unwrap();
    assert_eq!(pending["challenges"].as_array().unwrap().len(), 0);
    assert_no_challenge_pending_event(&env, profile.id).await;
    let calls = env.replay.calls();
    assert_eq!(calls.len(), 6);
    assert_eq!(calls.iter().filter(|call| call.binary).count(), 1);
}

#[tokio::test(start_paused = true)]
async fn homework_result_9010_returns_runless_challenge_and_reruns_after_answer() {
    let env = Env::new("read-homework-captcha");
    let profile = env.create_profile("13800001204", true, 1_760_000_000);
    push_antispider_9010(&env, 4);
    let png = antispider_png();
    env.push_binary(png.clone(), None);
    env.push_status(302, "");

    let args = json!({"course": "数据结构", "n": 3});
    let challenge = invoke(
        &env,
        Some(profile.id),
        InvocationSource::Agent,
        "homework.result",
        args.clone(),
    )
    .await
    .unwrap();
    assert_eq!(challenge["schema_version"], "xxt.challenge/v1");
    assert_eq!(challenge["kind"], "image");
    let challenge_id = challenge["id"].as_str().unwrap().to_string();
    assert_eq!(
        challenge["next"],
        json!({
            "kind": "command",
            "command": ["captcha", "answer", challenge_id, "--input", "answer.json"],
        })
    );
    assert!(challenge["payload"]["prompt"]
        .as_str()
        .unwrap()
        .contains("homework.result"));
    assert_eq!(
        challenge["payload"]["assets"][0]["sha256"],
        sha256_hex(&png)
    );
    let row = env.open_store().captcha(&challenge_id).unwrap().unwrap();
    assert_eq!(row.profile_id, Some(profile.id));
    assert_eq!(row.run_id, None);
    assert_eq!(row.scope, "read.antispider:homework.result");
    assert_eq!(row.expires_at, 1_760_000_300);
    assert_no_challenge_pending_event(&env, profile.id).await;

    assert_captcha_answer_consumed(&env, profile.id, &challenge_id).await;

    env.push_ok(&one_course());
    env.push_ok(COURSE_PAGE);
    env.push_ok(WORK_LIST);
    env.push_redirect("https://mooc1.chaoxing.com/mooc-ans/mooc2/work/task?workId=203&enc=w-203");
    env.push_ok(RESULT_HTML);
    let result = invoke(
        &env,
        Some(profile.id),
        InvocationSource::Agent,
        "homework.result",
        args,
    )
    .await
    .unwrap();
    assert_eq!(result["schema_version"], "xxt.homework-result/v1");
    assert_eq!(result["course"], "数据结构");
    assert_eq!(result["score"], "65.1");
}

fn seed_scope(env: &Env, pid: i64, kind: &str, ctx: Option<&[u8]>, created: i64, expires: i64) -> String { seed_read_challenge(env, pid, kind, "read.antispider:course.list", ctx, created, expires) }
async fn read_course_list(env: &Env, pid: i64) -> Result<Value, KernelError> { invoke(env, Some(pid), InvocationSource::Agent, "course.list", json!({})).await }
fn challenge_id(value: &Value) -> String { value["id"].as_str().unwrap().to_string() }

#[tokio::test(start_paused = true)]
async fn read_challenge_reaps_expired_scope_row_and_creates_new() {
    let env = Env::new("read-captcha-expired"); let profile = env.create_profile("13800001205", true, 1_760_000_000);
    let old = seed_scope(&env, profile.id, "image", Some(ANTISPIDER_CONTEXT), 1_759_999_900, 1_760_000_000);
    let png = antispider_png(); push_course_list_captcha(&env, &png);
    let challenge = read_course_list(&env, profile.id).await.unwrap(); let new_id = challenge_id(&challenge);
    assert_ne!(new_id, old);
    let old_row = env.open_store().captcha(&old).unwrap().unwrap(); assert_eq!(old_row.state, CaptchaState::Expired); assert!(old_row.context_enc.is_none());
    let new_row = env.open_store().captcha(&new_id).unwrap().unwrap(); assert_eq!(new_row.state, CaptchaState::Pending); assert_eq!(new_row.expires_at, 1_760_000_300);
    assert_eq!(env.count("SELECT COUNT(*) FROM captchas"), 2);
}

#[tokio::test(start_paused = true)]
async fn read_challenge_does_not_reuse_consumed_scope_row() {
    let env = Env::new("read-captcha-consumed"); let profile = env.create_profile("13800001206", true, 1_760_000_000);
    let old = seed_scope(&env, profile.id, "image", Some(ANTISPIDER_CONTEXT), 1_759_999_990, 1_760_000_300);
    { let mut store = env.open_store(); let mut challenges = Challenges::new(&mut store, env.secrets.as_ref()); challenges.claim(&old, "other-solver", 1_759_999_990).unwrap(); challenges.complete(&old, "other-solver", 1_759_999_995).unwrap(); }
    let png = antispider_png(); push_course_list_captcha(&env, &png);
    let challenge = read_course_list(&env, profile.id).await.unwrap(); let new_id = challenge_id(&challenge);
    assert_ne!(new_id, old);
    let old_row = env.open_store().captcha(&old).unwrap().unwrap(); assert_eq!(old_row.state, CaptchaState::Consumed);
    let new_row = env.open_store().captcha(&new_id).unwrap().unwrap(); assert_eq!(new_row.state, CaptchaState::Pending); assert_eq!(new_row.expires_at, 1_760_000_300);
    assert_eq!(env.count("SELECT COUNT(*) FROM captchas"), 2);
}

#[tokio::test(start_paused = true)]
async fn read_challenge_solving_row_is_not_reused_and_falls_back() {
    let env = Env::new("read-captcha-solving"); let profile = env.create_profile("13800001207", true, 1_760_000_000);
    let existing = seed_scope(&env, profile.id, "image", Some(ANTISPIDER_CONTEXT), 1_759_999_990, 1_760_000_300);
    { let mut store = env.open_store(); let mut challenges = Challenges::new(&mut store, env.secrets.as_ref()); challenges.claim(&existing, "other-solver", 1_760_000_000).unwrap(); }
    env.push_ok(SCHEDULE); push_antispider_9010(&env, 4);
    let error = read_course_list(&env, profile.id).await.unwrap_err();
    assert_eq!(error.code(), ErrorCode::Captcha); assert!(error.message().contains("触发平台安全校验"), "{}", error.message());
    let row = env.open_store().captcha(&existing).unwrap().unwrap(); assert_eq!(row.state, CaptchaState::Solving); assert_eq!(row.solver, "other-solver");
    assert_eq!(env.count("SELECT COUNT(*) FROM captchas"), 1); assert_eq!(env.replay.call_count(), 5);
    assert!(env.replay.calls().iter().all(|call| !call.binary));
}

#[tokio::test(start_paused = true)]
async fn read_challenge_scope_is_isolated_between_profiles() {
    let env = Env::new("read-captcha-profile-scope"); let profile_a = env.create_profile("13800001208", true, 1_760_000_000); let profile_b = env.create_profile("13800001209", true, 1_760_000_000);
    let existing_a = seed_scope(&env, profile_a.id, "image", Some(ANTISPIDER_CONTEXT), 1_759_999_990, 1_760_000_300);
    let png = antispider_png(); push_course_list_captcha(&env, &png);
    let challenge = read_course_list(&env, profile_b.id).await.unwrap(); let new_id = challenge_id(&challenge);
    assert_ne!(new_id, existing_a);
    let new_row = env.open_store().captcha(&new_id).unwrap().unwrap(); assert_eq!(new_row.profile_id, Some(profile_b.id));
    let row_a = env.open_store().captcha(&existing_a).unwrap().unwrap(); assert_eq!(row_a.profile_id, Some(profile_a.id)); assert_eq!(row_a.state, CaptchaState::Pending);
    assert_eq!(env.count("SELECT COUNT(*) FROM captchas"), 2);
}

#[tokio::test(start_paused = true)]
async fn read_challenge_requires_image_kind_and_encrypted_context_for_reuse() {
    let env = Env::new("read-captcha-filter"); let profile = env.create_profile("13800001210", true, 1_760_000_000);
    let wrong_kind = seed_scope(&env, profile.id, "text", Some(ANTISPIDER_CONTEXT), 1_759_999_990, 1_760_000_300);
    let missing_context = seed_scope(&env, profile.id, "image", None, 1_759_999_995, 1_760_000_300);
    let png = antispider_png(); push_course_list_captcha(&env, &png);
    let challenge = read_course_list(&env, profile.id).await.unwrap(); let new_id = challenge_id(&challenge);
    assert_ne!(new_id, wrong_kind); assert_ne!(new_id, missing_context);
    let new_row = env.open_store().captcha(&new_id).unwrap().unwrap(); assert_eq!(new_row.kind, "image"); assert!(new_row.context_enc.is_some());
    let wrong_row = env.open_store().captcha(&wrong_kind).unwrap().unwrap(); assert_eq!(wrong_row.state, CaptchaState::Pending);
    let no_context_row = env.open_store().captcha(&missing_context).unwrap().unwrap(); assert_eq!(no_context_row.state, CaptchaState::Pending);
    assert_eq!(env.count("SELECT COUNT(*) FROM captchas"), 3);
}

#[tokio::test(start_paused = true)]
async fn read_challenge_cas_failure_falls_back_without_challenge_row() {
    let env = Env::new("read-captcha-cas-fail"); let profile = env.create_profile("13800001211", true, 1_760_000_000);
    let blocked = TempRoot::new().root().join("assets").join(profile.id.to_string());
    std::fs::create_dir_all(blocked.parent().unwrap()).unwrap(); std::fs::write(&blocked, b"blocked").unwrap();
    let png = antispider_png(); push_course_list_captcha(&env, &png);
    let error = read_course_list(&env, profile.id).await.unwrap_err();
    assert_eq!(error.code(), ErrorCode::Captcha); assert!(error.message().contains("触发平台安全校验"), "{}", error.message());
    assert_eq!(env.count("SELECT COUNT(*) FROM captchas"), 0);
    let pending = invoke(&env, Some(profile.id), InvocationSource::Agent, "captcha.pending", json!({})).await.unwrap();
    assert_eq!(pending["challenges"].as_array().unwrap().len(), 0);
    assert_no_challenge_pending_event(&env, profile.id).await;
    assert_eq!(env.replay.call_count(), 6);
    let _ = std::fs::remove_file(&blocked);
}

#[tokio::test(start_paused = true)]
async fn read_challenge_commit_failure_falls_back_without_challenge_row() {
    let env = Env::new("read-captcha-commit-fail"); let profile = env.create_profile("13800001212", true, 1_760_000_000);
    let conn = rusqlite::Connection::open(&env.db_path).unwrap();
    conn.execute_batch("CREATE TABLE commit_guard(x INTEGER REFERENCES profiles(id) DEFERRABLE INITIALLY DEFERRED);
        CREATE TRIGGER fail_captcha_commit AFTER INSERT ON captchas BEGIN INSERT INTO commit_guard(x) VALUES (999999999); END;").unwrap();
    let png = antispider_png(); push_course_list_captcha(&env, &png);
    let error = read_course_list(&env, profile.id).await.unwrap_err();
    assert_eq!(error.code(), ErrorCode::Captcha); assert!(error.message().contains("触发平台安全校验"), "{}", error.message());
    assert_eq!(env.count("SELECT COUNT(*) FROM captchas"), 0); assert_eq!(env.count("SELECT COUNT(*) FROM commit_guard"), 0);
    assert_no_challenge_pending_event(&env, profile.id).await;
}

#[tokio::test(start_paused = true)]
async fn read_challenge_uses_post_fetch_clock_for_expiry() {
    let env = Env::new("read-captcha-clock"); let profile = env.create_profile("13800001213", true, 1_760_000_000);
    let png = antispider_png(); push_course_list_captcha(&env, &png);
    let clock = Arc::new(StepClock { calls: AtomicU32::new(0) });
    let mut ctx = Context::new(env.open_store(), TempRoot::new(), clock, Config::default()).with_services(env.services.clone());
    let request = CommandRequest::new("course.list", json!({}), InvocationSource::Agent).with_profile(profile.id);
    let dispatcher = Dispatcher::new(Registry::builtin_with(packs::commands()).unwrap());
    let challenge = dispatcher.invoke(&mut ctx, request).await.unwrap();
    let id = challenge["id"].as_str().unwrap(); let row = env.open_store().captcha(id).unwrap().unwrap();
    assert_eq!(row.created_at, 1_760_000_100); assert_eq!(row.expires_at, 1_760_000_400);
}

#[tokio::test(start_paused = true)]
async fn concurrent_read_requests_create_one_challenge_and_referenced_image() {
    let env = Env::new("read-captcha-concurrent");
    let profile = env.create_profile("13800001214", true, 1_760_000_000);
    let png = antispider_png();
    let sha = sha256_hex(&png);
    let asset_dir = TempRoot::new()
        .root()
        .join("assets")
        .join(profile.id.to_string());
    let _ = std::fs::remove_dir_all(&asset_dir);
    let workers = 6;
    let barrier = Arc::new(tokio::sync::Barrier::new(workers));
    let mut handles = Vec::new();
    for _ in 0..workers {
        let db_path = env.db_path.clone();
        let secrets = env.secrets.clone();
        let barrier = Arc::clone(&barrier);
        let png = png.clone();
        handles.push(tokio::spawn(async move {
            let replay = Arc::new(ReplayTransport::new(vec![
                ok(SCHEDULE),
                ok(ANTISPIDER_9010),
                ok(ANTISPIDER_9010),
                ok(ANTISPIDER_9010),
                ok(ANTISPIDER_9010),
                ReplayReply::BinaryBody {
                    response: BinaryResponse {
                        status: 200,
                        location: None,
                        content_disposition: None,
                        bytes: 0,
                    },
                    body: png,
                },
            ]));
            let transport = Arc::new(BarrierTransport {
                inner: replay.clone(),
                barrier,
                resume_on_binary: false,
                resumed: Arc::new(AtomicBool::new(false)),
            });
            let gate =
                Arc::new(Gate::new(Store::open(&db_path).unwrap()).with_budgets(zero_budgets()));
            let solvers = Arc::new(SolverChain::from_global_config(&Config::default()).unwrap());
            let platform = Arc::new(Platform::new(gate.clone(), secrets.clone(), transport));
            let services = Arc::new(RuntimeServices::new(
                gate,
                secrets.clone(),
                solvers,
                platform,
            ));
            let mut ctx = Context::new(
                Store::open(&db_path).unwrap(),
                TempRoot::new(),
                Arc::new(FixedClock::new(1_760_000_000)),
                Config::default(),
            )
            .with_services(services);
            let request = CommandRequest::new("course.list", json!({}), InvocationSource::Agent)
                .with_profile(profile.id);
            let dispatcher = Dispatcher::new(Registry::builtin_with(packs::commands()).unwrap());
            let result = dispatcher.invoke(&mut ctx, request).await;
            (result, replay)
        }));
    }
    let mut ids = Vec::new();
    for handle in handles {
        let (result, replay) = handle.await.unwrap();
        let value = result.unwrap();
        assert_eq!(value["schema_version"], "xxt.challenge/v1");
        ids.push(value["id"].as_str().unwrap().to_string());
        assert_eq!(replay.call_count(), 6);
        assert_eq!(replay.calls().iter().filter(|call| call.binary).count(), 1);
    }
    assert!(ids.iter().all(|id| id == &ids[0]));
    assert_eq!(env.count("SELECT COUNT(*) FROM captchas"), 1);
    let row = env.open_store().captcha(&ids[0]).unwrap().unwrap();
    assert_eq!(row.run_id, None);
    assert_eq!(row.scope, "read.antispider:course.list");
    let payload: ChallengePayload = serde_json::from_str(&row.payload).unwrap();
    assert_eq!(payload.assets.len(), 1);
    assert_eq!(payload.assets[0].sha256, sha);
    assert_eq!(payload.assets[0].mime, "image/png");
    let entries: Vec<String> = std::fs::read_dir(&asset_dir)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .collect();
    assert_eq!(entries, vec![format!("{sha}.png")]);
    assert_eq!(
        std::fs::read(asset_dir.join(format!("{sha}.png"))).unwrap(),
        png
    );
    assert_no_challenge_pending_event(&env, profile.id).await;
}

#[tokio::test]
async fn read_output_deserializes_data_and_challenge_arms() {
    let env = Env::new("read-output-arms");
    let profile = env.create_profile("13800001215", true, 1_760_000_000);
    env.push_ok(SCHEDULE);
    env.push_ok(&one_course());
    let data = invoke(
        &env,
        Some(profile.id),
        InvocationSource::Local,
        "course.list",
        json!({}),
    )
    .await
    .unwrap();
    let parsed: ReadOutput<CourseList> = serde_json::from_value(data).unwrap();
    assert!(matches!(parsed, ReadOutput::Data(_)));

    let challenge = json!({
        "schema_version": "xxt.challenge/v1",
        "id": "0123456789abcdef0123456789abcdef",
        "kind": "image",
        "payload": {"prompt": "识别验证码", "assets": []},
        "next": {
            "kind": "command",
            "command": [
                "captcha", "answer", "0123456789abcdef0123456789abcdef",
                "--input", "answer.json"
            ]
        }
    });
    let parsed: ReadOutput<CourseList> = serde_json::from_value(challenge).unwrap();
    assert!(matches!(parsed, ReadOutput::Challenge(_)));
}

#[tokio::test]
async fn read_commands_expose_data_or_challenge_union_in_schema() {
    let env = Env::new("read-schema-union");
    for id in [
        "course.list",
        "course.show",
        "course.materials",
        "homework.list",
        "homework.show",
        "homework.questions",
        "homework.result",
        "checkin.list",
    ] {
        let doc = invoke(
            &env,
            None,
            InvocationSource::Local,
            "schema",
            json!({"id": id}),
        )
        .await
        .unwrap();
        let output = &doc["output"];
        let any_of = output["anyOf"]
            .as_array()
            .unwrap_or_else(|| panic!("{id} 的输出 schema 应为 Data/Challenge 联合：{output}"));
        assert!(
            any_of
                .iter()
                .any(|arm| arm["$ref"] == "#/$defs/ChallengeResponse"),
            "{id} 联合缺少 ChallengeResponse：{output}"
        );
        let data_arm = any_of
            .iter()
            .find(|arm| arm["$ref"] != "#/$defs/ChallengeResponse")
            .expect("联合应包含成功数据臂");
        if let Some(reference) = data_arm["$ref"].as_str() {
            let name = reference.strip_prefix("#/$defs/").unwrap();
            assert!(
                output["$defs"].get(name).is_some(),
                "{id} 缺数据定义 {name}"
            );
        } else {
            assert!(
                data_arm.get("properties").is_some(),
                "{id} 数据臂无结构：{data_arm}"
            );
        }
    }
    for id in ["course.download", "homework.files", "events.wait"] {
        let doc = invoke(
            &env,
            None,
            InvocationSource::Local,
            "schema",
            json!({"id": id}),
        )
        .await
        .unwrap();
        assert!(
            !doc["output"].to_string().contains("ChallengeResponse"),
            "{id} 不应自动包成 Data/Challenge 联合"
        );
    }
}

#[tokio::test]
async fn homework_list_dedupes_deadline_fetch_for_repeated_pending_url() {
    let env = Env::new("homework-list-dedupe");
    let profile = env.create_profile("13800001991", true, 1_760_000_000);
    let duplicate_li = r#"    <li onclick="goTask(this);" data="https://mooc1.chaoxing.com/mooc-ans/mooc2/work/task?courseId=23456789&amp;classId=1122334&amp;cpi=99&amp;workId=202&amp;answerId=0&amp;enc=w-202">
        <p class="overHidden2 fl">第二章 导数与微分 作业（重复条目）</p>
        <p class="status fl">未交</p>
    </li>
"#;
    let duplicated = WORK_LIST.replacen("</ul>", &format!("{duplicate_li}</ul>"), 1);
    env.push_ok(&one_course());
    env.push_ok(COURSE_PAGE);
    env.push_ok(&duplicated);
    env.push_ok(META_HTML);

    let value = invoke(
        &env,
        Some(profile.id),
        InvocationSource::Local,
        "homework.list",
        json!({"course": "数据结构", "view": "full"}),
    )
    .await
    .unwrap();
    let list: HomeworkList = serde_json::from_value(value).unwrap();
    assert_eq!(list.rows.len(), 2);
    assert_eq!(list.tallies[0].pending, 2);
    assert!(list.rows.iter().all(|row| {
        row.deadline
            .as_deref()
            .is_some_and(|deadline| deadline.contains("11-24"))
    }));
    assert_eq!(
        env.replay.call_count(),
        4,
        "重复 pending URL 应复用同一次详情页请求"
    );
}

#[tokio::test(start_paused = true)]
async fn course_list_auto_http_solver_consumes_challenge_and_returns_data() {
    let solver = SolverMock::spawn(200, Some("A7B2"), Duration::ZERO);
    let config = Config {
        solver: http_solver_chain("vision", solver.url.clone(), 2_000),
        ..Config::default()
    };
    let env = Env::with_config("read-auto-http-ok", config);
    let profile = env.create_profile("13800002001", true, 1_760_000_000);
    env.push_ok(SCHEDULE);
    push_antispider_9010(&env, 4);
    env.push_binary(antispider_png(), None);
    env.push_status(302, "");
    env.push_ok(SCHEDULE);
    env.push_ok(&one_course());

    let value = invoke(
        &env,
        Some(profile.id),
        InvocationSource::Agent,
        "course.list",
        json!({}),
    )
    .await
    .unwrap();

    assert_eq!(value["schema_version"], "xxt.course-list/v1");
    assert_eq!(value["items"][0]["name"], "数据结构");

    let id = {
        let requests = solver.requests.lock().unwrap();
        assert_eq!(requests.len(), 1);
        let id = requests[0]["challenge_id"].as_str().unwrap().to_string();
        assert_eq!(requests[0]["scope"], "read.antispider:course.list");
        id
    };

    let row = env.open_store().captcha(&id).unwrap().unwrap();
    assert_eq!(row.state, CaptchaState::Consumed);
    assert_eq!(row.solver, "read.auto");
    assert!(row.context_enc.is_none());
    assert_eq!(row.run_id, None);
    assert!(!row.payload.contains("A7B2"));
    assert_eq!(env.count("SELECT COUNT(*) FROM captchas"), 1);
    assert_eq!(
        env.count("SELECT COUNT(*) FROM events WHERE payload LIKE '%A7B2%'"),
        0
    );
    assert_eq!(env.replay.call_count(), 9);
    assert_eq!(
        env.replay.calls().iter().filter(|call| call.binary).count(),
        1
    );
    assert_no_challenge_pending_event(&env, profile.id).await;
}

#[tokio::test(start_paused = true)]
async fn course_list_auto_command_solver_consumes_challenge_and_returns_data() {
    let script_dir = TestDir::new("read-auto-command-script");
    let argv = command_solver_success_argv(&script_dir.dir, "B8C3");
    let config = Config {
        solver: command_solver_chain("local", argv, 10_000),
        ..Config::default()
    };
    let env = Env::with_config("read-auto-command-ok", config);
    let profile = env.create_profile("13800002003", true, 1_760_000_000);
    env.push_ok(SCHEDULE);
    push_antispider_9010(&env, 4);
    env.push_binary(antispider_png(), None);
    env.push_status(302, "");
    env.push_ok(SCHEDULE);
    env.push_ok(&one_course());

    let value = invoke(
        &env,
        Some(profile.id),
        InvocationSource::Agent,
        "course.list",
        json!({}),
    )
    .await
    .unwrap();

    assert_eq!(value["schema_version"], "xxt.course-list/v1");
    assert_eq!(value["items"][0]["name"], "数据结构");
    assert_eq!(env.count("SELECT COUNT(*) FROM captchas"), 1);
    assert_eq!(
        env.count("SELECT COUNT(*) FROM events WHERE payload LIKE '%B8C3%'"),
        0
    );
    assert_eq!(env.replay.call_count(), 9);
    let conn = rusqlite::Connection::open(&env.db_path).unwrap();
    let id: String = conn
        .query_row("SELECT id FROM captchas", [], |row| row.get(0))
        .unwrap();
    drop(conn);
    let row = env.open_store().captcha(&id).unwrap().unwrap();
    assert_eq!(row.state, CaptchaState::Consumed);
    assert_eq!(row.solver, "read.auto");
    assert!(row.context_enc.is_none());
    assert!(!row.payload.contains("B8C3"));
}

#[tokio::test(start_paused = true)]
async fn course_list_auto_command_solver_failure_falls_back_to_challenge_without_replay() {
    let script_dir = TestDir::new("read-auto-command-fail-script");
    let argv = command_solver_failing_argv(&script_dir.dir);
    let config = Config {
        solver: command_solver_chain("local", argv, 5_000),
        ..Config::default()
    };
    let env = Env::with_config("read-auto-command-fail", config);
    let profile = env.create_profile("13800002011", true, 1_760_000_000);
    push_course_list_captcha(&env, &antispider_png());

    let value = invoke(
        &env,
        Some(profile.id),
        InvocationSource::Agent,
        "course.list",
        json!({}),
    )
    .await
    .unwrap();

    assert_eq!(value["schema_version"], "xxt.challenge/v1");
    let id = value["id"].as_str().unwrap();
    let row = env.open_store().captcha(id).unwrap().unwrap();
    assert_eq!(row.state, CaptchaState::Pending);
    assert_eq!(row.attempts, 0);
    assert_eq!(row.solver, "");
    assert!(row.lease_until.is_none());
    assert_eq!(env.replay.call_count(), 6);
    assert_eq!(
        env.replay.calls().iter().filter(|call| call.binary).count(),
        1
    );
}

#[tokio::test(start_paused = true)]
async fn course_list_auto_solver_failure_falls_back_to_challenge_without_replay() {
    let solver = SolverMock::spawn(500, None, Duration::ZERO);
    let config = Config {
        solver: http_solver_chain("broken", solver.url.clone(), 2_000),
        ..Config::default()
    };
    let env = Env::with_config("read-auto-http-fail", config);
    let profile = env.create_profile("13800002004", true, 1_760_000_000);
    push_course_list_captcha(&env, &antispider_png());

    let value = invoke(
        &env,
        Some(profile.id),
        InvocationSource::Agent,
        "course.list",
        json!({}),
    )
    .await
    .unwrap();

    assert_eq!(value["schema_version"], "xxt.challenge/v1");
    let id = value["id"].as_str().unwrap();
    let row = env.open_store().captcha(id).unwrap().unwrap();
    assert_eq!(row.state, CaptchaState::Pending);
    assert_eq!(row.attempts, 0);
    assert_eq!(row.solver, "");
    assert!(row.lease_until.is_none());
    assert!(row.context_enc.is_some());
    assert_eq!(solver.request_count(), 1);
    assert_eq!(env.replay.call_count(), 6);
    assert_eq!(
        env.replay.calls().iter().filter(|call| call.binary).count(),
        1
    );
    assert_eq!(env.count("SELECT COUNT(*) FROM captchas"), 1);
    assert_no_challenge_pending_event(&env, profile.id).await;
}

#[tokio::test(start_paused = true)]
async fn course_list_auto_solver_timeout_falls_back_to_challenge_without_replay() {
    let solver = SolverMock::spawn(200, Some("C9D4"), Duration::from_millis(300));
    let config = Config {
        solver: http_solver_chain("slow", solver.url.clone(), 50),
        ..Config::default()
    };
    let env = Env::with_config("read-auto-http-timeout", config);
    let profile = env.create_profile("13800002005", true, 1_760_000_000);
    push_course_list_captcha(&env, &antispider_png());

    let value = invoke(
        &env,
        Some(profile.id),
        InvocationSource::Agent,
        "course.list",
        json!({}),
    )
    .await
    .unwrap();

    assert_eq!(value["schema_version"], "xxt.challenge/v1");
    let id = value["id"].as_str().unwrap();
    let row = env.open_store().captcha(id).unwrap().unwrap();
    assert_eq!(row.state, CaptchaState::Pending);
    assert_eq!(row.attempts, 0);
    assert_eq!(row.solver, "");
    assert_eq!(solver.request_count(), 1);
    assert_eq!(env.replay.call_count(), 6);
    assert_eq!(
        env.count("SELECT COUNT(*) FROM events WHERE payload LIKE '%C9D4%'"),
        0
    );
}

#[tokio::test(start_paused = true)]
async fn course_list_auto_solver_rejected_answer_falls_back_and_counts_attempt() {
    let solver = SolverMock::spawn(200, Some("D1E5"), Duration::ZERO);
    let config = Config {
        solver: http_solver_chain("vision", solver.url.clone(), 2_000),
        ..Config::default()
    };
    let env = Env::with_config("read-auto-verify-reject", config);
    let profile = env.create_profile("13800002006", true, 1_760_000_000);
    env.push_ok(SCHEDULE);
    push_antispider_9010(&env, 4);
    env.push_binary(antispider_png(), None);
    env.push_status(202, "");

    let value = invoke(
        &env,
        Some(profile.id),
        InvocationSource::Agent,
        "course.list",
        json!({}),
    )
    .await
    .unwrap();

    assert_eq!(value["schema_version"], "xxt.challenge/v1");
    let id = value["id"].as_str().unwrap();
    let row = env.open_store().captcha(id).unwrap().unwrap();
    assert_eq!(row.state, CaptchaState::Pending);
    assert_eq!(row.attempts, 1);
    assert_eq!(row.solver, "");
    assert_eq!(solver.request_count(), 1);
    assert_eq!(env.replay.call_count(), 7);
    assert_eq!(
        env.count("SELECT COUNT(*) FROM events WHERE payload LIKE '%D1E5%'"),
        0
    );
}

#[tokio::test(start_paused = true)]
async fn course_list_auto_solver_replay_captcha_returns_new_challenge_without_loop() {
    let solver = SolverMock::spawn(200, Some("E2F6"), Duration::ZERO);
    let config = Config {
        solver: http_solver_chain("vision", solver.url.clone(), 2_000),
        ..Config::default()
    };
    let env = Env::with_config_and_control(
        "read-auto-replay-captcha",
        config,
        TimeControl {
            resume_on_binary: true,
            pause_on_send: Some(8),
        },
    );
    let profile = env.create_profile("13800002007", true, 1_760_000_000);
    env.push_ok(SCHEDULE);
    push_antispider_9010(&env, 4);
    env.push_binary(antispider_png(), None);
    env.push_status(302, "");
    env.push_ok(SCHEDULE);
    push_antispider_9010(&env, 4);
    env.push_binary(antispider_png(), None);

    let value = invoke(
        &env,
        Some(profile.id),
        InvocationSource::Agent,
        "course.list",
        json!({}),
    )
    .await
    .unwrap();

    assert_eq!(value["schema_version"], "xxt.challenge/v1");
    let second_id = value["id"].as_str().unwrap().to_string();
    let requests = solver.requests.lock().unwrap();
    assert_eq!(requests.len(), 1);
    let first_id = requests[0]["challenge_id"].as_str().unwrap().to_string();
    assert_ne!(first_id, second_id);
    drop(requests);

    let first = env.open_store().captcha(&first_id).unwrap().unwrap();
    let second = env.open_store().captcha(&second_id).unwrap().unwrap();
    assert_eq!(first.state, CaptchaState::Consumed);
    assert_eq!(second.state, CaptchaState::Pending);
    assert_eq!(second.attempts, 0);
    assert_eq!(second.solver, "");
    assert_eq!(second.scope, "read.antispider:course.list");
    assert_eq!(env.count("SELECT COUNT(*) FROM captchas"), 2);
    assert_eq!(env.replay.call_count(), 13);
    assert_eq!(
        env.replay.calls().iter().filter(|call| call.binary).count(),
        2
    );
    assert_eq!(
        env.count("SELECT COUNT(*) FROM events WHERE payload LIKE '%E2F6%'"),
        0
    );
}

#[tokio::test(start_paused = true)]
async fn course_list_agent_first_chain_does_not_auto_solve() {
    let solver = SolverMock::spawn(200, Some("F3A7"), Duration::ZERO);
    let config = Config {
        solver: SolverConfig {
            chain: vec!["agent".to_string(), "http:vision".to_string()],
            http: BTreeMap::from([(
                "vision".to_string(),
                HttpSolverConfig {
                    url: solver.url.clone(),
                    timeout_ms: 2_000,
                    secret_file: None,
                    secret_env: None,
                },
            )]),
            command: BTreeMap::new(),
        },
        ..Config::default()
    };
    let env = Env::with_config("read-auto-agent-first", config);
    let profile = env.create_profile("13800002008", true, 1_760_000_000);
    push_course_list_captcha(&env, &antispider_png());

    let value = invoke(
        &env,
        Some(profile.id),
        InvocationSource::Agent,
        "course.list",
        json!({}),
    )
    .await
    .unwrap();

    assert_eq!(value["schema_version"], "xxt.challenge/v1");
    let id = value["id"].as_str().unwrap();
    let row = env.open_store().captcha(id).unwrap().unwrap();
    assert_eq!(row.state, CaptchaState::Pending);
    assert_eq!(row.attempts, 0);
    assert_eq!(solver.request_count(), 0);
    assert_eq!(env.replay.call_count(), 6);
    assert_eq!(
        env.replay.calls().iter().filter(|call| call.binary).count(),
        1
    );
    assert_no_challenge_pending_event(&env, profile.id).await;
}

#[tokio::test(start_paused = true)]
async fn concurrent_course_list_auto_solver_runs_once_and_retries_once() {
    let solver = SolverMock::spawn(200, Some("A4B8"), Duration::from_millis(200));
    let config = Arc::new(Config {
        solver: http_solver_chain("vision", solver.url.clone(), 5_000),
        ..Config::default()
    });
    let env = Env::new("read-auto-concurrent");
    let profile = env.create_profile("13800002009", true, 1_760_000_000);
    let png = antispider_png();
    let barrier = Arc::new(tokio::sync::Barrier::new(2));
    let resumed = Arc::new(AtomicBool::new(false));
    let mut handles = Vec::new();
    for _ in 0..2 {
        let db_path = env.db_path.clone();
        let secrets = env.secrets.clone();
        let barrier = Arc::clone(&barrier);
        let resumed = Arc::clone(&resumed);
        let png = png.clone();
        let config = Arc::clone(&config);
        handles.push(tokio::spawn(async move {
            let replay = Arc::new(ReplayTransport::new(vec![
                ok(SCHEDULE),
                ok(ANTISPIDER_9010),
                ok(ANTISPIDER_9010),
                ok(ANTISPIDER_9010),
                ok(ANTISPIDER_9010),
                ReplayReply::BinaryBody {
                    response: BinaryResponse {
                        status: 200,
                        location: None,
                        content_disposition: None,
                        bytes: 0,
                    },
                    body: png,
                },
                ReplayReply::Response(Response {
                    status: 302,
                    location: None,
                    body: String::new(),
                    set_cookies: Vec::new(),
                }),
                ok(SCHEDULE),
                ok(&one_course()),
            ]));
            let transport = Arc::new(BarrierTransport {
                inner: replay.clone(),
                barrier,
                resume_on_binary: true,
                resumed,
            });
            let gate =
                Arc::new(Gate::new(Store::open(&db_path).unwrap()).with_budgets(zero_budgets()));
            let solvers = Arc::new(SolverChain::from_global_config(&config).unwrap());
            let platform = Arc::new(Platform::new(gate.clone(), secrets.clone(), transport));
            let services = Arc::new(RuntimeServices::new(
                gate,
                secrets.clone(),
                solvers,
                platform,
            ));
            let mut ctx = Context::new(
                Store::open(&db_path).unwrap(),
                TempRoot::new(),
                Arc::new(FixedClock::new(1_760_000_000)),
                config.as_ref().clone(),
            )
            .with_services(services);
            let request = CommandRequest::new("course.list", json!({}), InvocationSource::Agent)
                .with_profile(profile.id);
            let dispatcher = Dispatcher::new(Registry::builtin_with(packs::commands()).unwrap());
            let result = dispatcher.invoke(&mut ctx, request).await;
            (result, replay)
        }));
    }
    let mut data = 0;
    let mut challenges = 0;
    let mut challenge_id = None;
    let mut calls = Vec::new();
    for handle in handles {
        let (result, replay) = handle.await.unwrap();
        let value = result.unwrap();
        if value["schema_version"] == "xxt.course-list/v1" {
            data += 1;
            assert_eq!(value["items"].as_array().unwrap().len(), 1);
        } else {
            assert_eq!(value["schema_version"], "xxt.challenge/v1");
            challenges += 1;
            challenge_id = Some(value["id"].as_str().unwrap().to_string());
        }
        calls.push(replay.call_count());
    }
    assert_eq!(data, 1);
    assert_eq!(challenges, 1);
    calls.sort_unstable();
    assert_eq!(calls, vec![6, 9]);
    assert_eq!(solver.request_count(), 1);
    let id = {
        let requests = solver.requests.lock().unwrap();
        let id = requests[0]["challenge_id"].as_str().unwrap().to_string();
        assert_eq!(challenge_id.as_deref(), Some(id.as_str()));
        id
    };
    let row = env.open_store().captcha(&id).unwrap().unwrap();
    assert_eq!(row.state, CaptchaState::Consumed);
    assert_eq!(row.solver, "read.auto");
    assert_eq!(env.count("SELECT COUNT(*) FROM captchas"), 1);
    assert_eq!(
        env.count("SELECT COUNT(*) FROM events WHERE payload LIKE '%A4B8%'"),
        0
    );
    assert_no_challenge_pending_event(&env, profile.id).await;
}

#[tokio::test(start_paused = true)]
async fn course_list_auto_solver_leaves_other_command_scope_untouched() {
    let solver = SolverMock::spawn(200, Some("F3A7"), Duration::ZERO);
    let config = Config {
        solver: http_solver_chain("vision", solver.url.clone(), 2_000),
        ..Config::default()
    };
    let env = Env::with_config("read-auto-scope", config);
    let profile = env.create_profile("13800002010", true, 1_760_000_000);
    let other_id = seed_read_challenge(
        &env,
        profile.id,
        "image",
        "read.antispider:homework.result",
        Some(ANTISPIDER_CONTEXT),
        1_760_000_000,
        1_760_000_300,
    );
    env.push_ok(SCHEDULE);
    push_antispider_9010(&env, 4);
    env.push_binary(antispider_png(), None);
    env.push_status(302, "");
    env.push_ok(SCHEDULE);
    env.push_ok(&one_course());

    let value = invoke(
        &env,
        Some(profile.id),
        InvocationSource::Agent,
        "course.list",
        json!({}),
    )
    .await
    .unwrap();

    assert_eq!(value["schema_version"], "xxt.course-list/v1");
    let requests = solver.requests.lock().unwrap();
    assert_eq!(requests.len(), 1);
    let solved_id = requests[0]["challenge_id"].as_str().unwrap().to_string();
    assert_ne!(solved_id, other_id);
    assert_eq!(requests[0]["scope"], "read.antispider:course.list");
    drop(requests);

    let other = env.open_store().captcha(&other_id).unwrap().unwrap();
    assert_eq!(other.state, CaptchaState::Pending);
    assert_eq!(other.scope, "read.antispider:homework.result");
    let solved = env.open_store().captcha(&solved_id).unwrap().unwrap();
    assert_eq!(solved.state, CaptchaState::Consumed);
    assert_eq!(solved.scope, "read.antispider:course.list");
    assert_eq!(env.count("SELECT COUNT(*) FROM captchas"), 2);
}

fn work_list_with_four_items() -> String {
    let item = |work_id: &str, title: &str, status: &str| {
        format!(
            r#"    <li onclick="goTask(this);" data="https://mooc1.chaoxing.com/mooc-ans/mooc2/work/task?courseId=23456789&amp;classId=1122334&amp;cpi=99&amp;workId={work_id}&amp;answerId=0&amp;enc=w-{work_id}">
        <p class="overHidden2 fl">{title}</p>
        <p class="status fl">{status}</p>
    </li>
"#
        )
    };
    format!(
        r#"<!doctype html><html><body>
<div class="workCount"><span>2/4</span></div>
<ul class="workList">
{}{}{}{}</ul></body></html>"#,
        item("301", "第一章", "已完成"),
        item("302", "第二章", "未交"),
        item("303", "第三章", "未交"),
        item("304", "第四章", "已提交"),
    )
}

fn meta_call_urls(env: &Env) -> Vec<String> {
    env.replay
        .calls()
        .into_iter()
        .filter(|call| call.url.contains("/work/task"))
        .map(|call| call.url)
        .collect()
}

#[tokio::test]
async fn homework_list_fetches_deadline_only_for_current_page() {
    let env = Env::new("homework-list-page-meta");
    let profile = env.create_profile("13800001992", true, 1_760_000_000);
    let long_list = work_list_with_four_items();

    // 第一页 limit=1：只应请求当前页 pending 行（index=2, workId=302）的 meta。
    env.push_ok(&one_course());
    env.push_ok(COURSE_PAGE);
    env.push_ok(&long_list);
    env.push_ok(META_HTML);
    let first = invoke(
        &env,
        Some(profile.id),
        InvocationSource::Local,
        "homework.list",
        json!({"course": "数据结构", "limit": 1}),
    )
    .await
    .unwrap();
    let list: HomeworkList = serde_json::from_value(first).unwrap();
    assert_eq!(list.rows.len(), 1);
    assert_eq!(list.rows[0].index, 2);
    assert_eq!(list.rows[0].status, "未交");
    assert!(list.rows[0]
        .deadline
        .as_deref()
        .is_some_and(|deadline| deadline.contains("11-24")));
    assert_eq!(list.tallies[0].total, 4);
    assert_eq!(list.tallies[0].pending, 2);
    let next_cursor = list.next_cursor.clone().expect("还有下一页");
    let metas = meta_call_urls(&env);
    assert_eq!(metas.len(), 1, "limit=1 不应为未展示行请求 meta");
    assert!(metas[0].contains("workId=302"));

    // 第二页用 next_cursor 续页：只请求 workId=303 的 meta，且无下一页。
    env.push_ok(&one_course());
    env.push_ok(&long_list);
    env.push_ok(META_HTML);
    let second = invoke(
        &env,
        Some(profile.id),
        InvocationSource::Local,
        "homework.list",
        json!({"course": "数据结构", "limit": 1, "cursor": next_cursor}),
    )
    .await
    .unwrap();
    let list: HomeworkList = serde_json::from_value(second).unwrap();
    assert_eq!(list.rows.len(), 1);
    assert_eq!(list.rows[0].index, 3);
    assert!(list.rows[0].deadline.is_some());
    assert!(list.next_cursor.is_none());
    let metas = meta_call_urls(&env);
    assert_eq!(metas.len(), 2);
    assert!(metas[1].contains("workId=303"));

    // include_finished=true 时已提交行照常保留；第一页 3 行里只有两条 pending 需要 meta，
    // 未展示的 workId=304 不请求。
    env.push_ok(&one_course());
    env.push_ok(&long_list);
    env.push_ok(META_HTML);
    env.push_ok(META_HTML);
    let with_finished = invoke(
        &env,
        Some(profile.id),
        InvocationSource::Local,
        "homework.list",
        json!({"course": "数据结构", "include_finished": true, "limit": 3}),
    )
    .await
    .unwrap();
    let list: HomeworkList = serde_json::from_value(with_finished).unwrap();
    let statuses: Vec<&str> = list.rows.iter().map(|row| row.status.as_str()).collect();
    assert_eq!(statuses, ["已完成", "未交", "未交"]);
    assert!(list.rows[0].deadline.is_none());
    assert!(list.rows[1].deadline.is_some());
    assert!(list.rows[2].deadline.is_some());
    assert!(list.next_cursor.is_some());
    let metas = meta_call_urls(&env);
    assert_eq!(metas.len(), 4, "只补当前页两条 pending 的 meta");
    assert!(metas.iter().all(|url| !url.contains("workId=304")));
}

async fn start_download_run(env: &Env, profile_id: i64, now: i64) -> String {
    let mut ctx = env.context(now);
    packs::library::create_materialize_run(&mut ctx, profile_id, course_download_task()).await.unwrap().run_id
}
fn push_audio_download(env: &Env, location: &str) { env.push_ok(&one_course()); env.push_ok(&audio_datalist()); env.push_redirect(location); }
const RETRY_MP3: &str = "https://pan-yz.chaoxingcdn.com/media/retry.mp3";
fn assert_no_lease(env: &Env, run_id: &str) { let run = env.open_store().run(run_id).unwrap().unwrap(); assert_eq!(run.lease_owner, None); assert_eq!(run.lease_until, None); }

#[tokio::test(start_paused = true)]
async fn run_materialize_401_waits_auth_keeps_checkpoint_and_clears_lease() {
    let env = Env::new("materialize-401-auth"); let now = 1_760_000_000;
    let profile = env.create_profile("13800001101", true, now); let run_id = start_download_run(&env, profile.id, now).await;
    let before = { let mut store = env.open_store(); Runs::new(&mut store, &Config::default().notify).read_checkpoint(&run_id).unwrap() };
    push_audio_download(&env, RETRY_MP3); env.push_binary_status(401, None);
    let waiting = run_materialize(&mut env.context(now), profile.id, &run_id, "worker-auth").await.unwrap();
    assert_eq!(waiting.state, RunState::Waiting);
    assert_eq!(waiting.waiting_reason, Some(xxt_core::contract::v2::manifest::PauseKind::Auth));
    assert!(waiting.not_before.is_none()); assert_no_lease(&env, &run_id);
    let after = { let mut store = env.open_store(); Runs::new(&mut store, &Config::default().notify).read_checkpoint(&run_id).unwrap() };
    assert_eq!(after, before, "等待 auth 时 checkpoint 必须保留");
    let waiting_event = event_payload(&env, profile.id, "run.waiting", &run_id).expect("401 必须写 run.waiting 事件");
    assert_eq!(waiting_event["reason"], "auth"); assert!(event_payload(&env, profile.id, "run.failed", &run_id).is_none());
}

#[tokio::test(start_paused = true)]
async fn run_materialize_429_waits_rate_and_preserves_retry_after() {
    let env = Env::new("materialize-429-rate"); let now = 1_760_000_000;
    let profile = env.create_profile("13800001102", true, now); let run_id = start_download_run(&env, profile.id, now).await;
    push_audio_download(&env, RETRY_MP3); env.push_binary_status(429, None);
    let waiting = run_materialize(&mut env.context(now), profile.id, &run_id, "worker-rate").await.unwrap();
    assert_eq!(waiting.state, RunState::Waiting);
    assert_eq!(waiting.waiting_reason, Some(xxt_core::contract::v2::manifest::PauseKind::Rate));
    assert_eq!(waiting.not_before, Some(now + 60)); assert_no_lease(&env, &run_id);
    let waiting_event = event_payload(&env, profile.id, "run.waiting", &run_id).expect("429 必须写 run.waiting 事件");
    assert_eq!(waiting_event["reason"], "rate");
    assert_eq!(env.replay.calls().iter().filter(|call| call.binary).count(), 1, "明确 429 不在循环内重试，直接进入等待");
    let sync_env = Env::new("materialize-429-sync"); let sync_profile = sync_env.create_profile("13800001103", true, now);
    push_audio_download(&sync_env, RETRY_MP3); sync_env.push_binary_status(429, None);
    let err = invoke(&sync_env, Some(sync_profile.id), InvocationSource::Local, "course.download", json!({"course": "数据结构", "material": 3394101})).await.unwrap_err();
    assert_eq!(err.code(), ErrorCode::RateLimited); assert_eq!(err.retry_after_s(), Some(60), "429 保留 Retry-After 语义");
}

#[tokio::test(start_paused = true)]
async fn run_materialize_500_retries_twice_then_waits_rate() {
    let env = Env::new("materialize-500-exhausted"); let now = 1_760_000_000;
    let profile = env.create_profile("13800001104", true, now); let run_id = start_download_run(&env, profile.id, now).await;
    push_audio_download(&env, RETRY_MP3); for _ in 0..3 { env.push_binary_status(500, None); }
    let waiting = run_materialize(&mut env.context(now), profile.id, &run_id, "worker-500").await.unwrap();
    assert_eq!(waiting.state, RunState::Waiting);
    assert_eq!(waiting.waiting_reason, Some(xxt_core::contract::v2::manifest::PauseKind::Rate));
    assert_eq!(waiting.not_before, Some(now + 60)); assert_no_lease(&env, &run_id);
    assert_eq!(event_payload(&env, profile.id, "run.waiting", &run_id).expect("5xx 重试耗尽必须写 run.waiting 事件")["reason"], "rate");
    let calls = env.replay.calls(); assert_eq!(calls.iter().filter(|call| call.binary).count(), 3, "首次 + 2 次退避重试后停止");
    assert!(calls.iter().all(|call| matches!(call.method, xxt::proto::transport::Method::Get)), "下载重试只发只读 GET");
}

#[tokio::test]
async fn run_materialize_404_stays_item_failed_and_completes() {
    let env = Env::new("materialize-404-item"); let now = 1_760_000_000;
    let profile = env.create_profile("13800001105", true, now); let run_id = start_download_run(&env, profile.id, now).await;
    push_audio_download(&env, RETRY_MP3); env.push_binary_status(404, None);
    let done = run_materialize(&mut env.context(now), profile.id, &run_id, "worker-404").await.unwrap();
    assert_eq!(done.state, RunState::Done);
    let manifest: AssetManifest = serde_json::from_value(done.result.unwrap()).unwrap();
    assert_eq!((manifest.stats.requested, manifest.stats.materialized, manifest.stats.failed), (1, 0, 1));
    assert_eq!(manifest.assets[0].status, AssetStatus::Failed);
    assert!(manifest.assets[0].error.as_deref().is_some_and(|error| error.contains("404")));
    assert!(event_payload(&env, profile.id, "run.waiting", &run_id).is_none());
    assert_eq!(env.replay.calls().iter().filter(|call| call.binary).count(), 1, "404 属于单项失败，不重试");
}

#[tokio::test(start_paused = true)]
async fn run_materialize_403_login_page_and_antispider_branches() {
    let now = 1_760_000_000;
    let env = Env::new("materialize-403-login"); let profile = env.create_profile("13800001106", true, now);
    let run_id = start_download_run(&env, profile.id, now).await;
    env.push_ok(&one_course()); env.push_ok(&audio_datalist()); env.push_status(403, "<html><body>passport2.chaoxing.com/login 用户登录</body></html>");
    let waiting = run_materialize(&mut env.context(now), profile.id, &run_id, "worker-login").await.unwrap();
    assert_eq!(waiting.state, RunState::Waiting);
    assert_eq!(waiting.waiting_reason, Some(xxt_core::contract::v2::manifest::PauseKind::Auth)); assert_no_lease(&env, &run_id);
    assert_eq!(event_payload(&env, profile.id, "run.waiting", &run_id).unwrap()["reason"], "auth");

    let env = Env::new("materialize-403-antispider"); let profile = env.create_profile("13800001107", true, now);
    let run_id = start_download_run(&env, profile.id, now).await;
    push_audio_download(&env, RETRY_MP3); env.push_binary_status(403, Some("https://mooc1.chaoxing.com/antispider/index?error=9010")); env.push_binary(antispider_png(), None);
    let waiting = run_materialize(&mut env.context(now), profile.id, &run_id, "worker-antispider").await.unwrap();
    assert_eq!(waiting.state, RunState::Waiting);
    assert_eq!(waiting.waiting_reason, Some(xxt_core::contract::v2::manifest::PauseKind::Captcha));
    assert!(env.open_store().open_challenge_for_run(profile.id, &run_id, now).unwrap().is_some());
    assert_eq!(event_payload(&env, profile.id, "run.waiting", &run_id).unwrap()["reason"], "captcha");
}

#[tokio::test(start_paused = true)]
async fn run_materialize_418_antispider_waits_captcha_with_bound_challenge() {
    let env = Env::new("materialize-418-antispider"); let now = 1_760_000_000;
    let profile = env.create_profile("13800001108", true, now); let run_id = start_download_run(&env, profile.id, now).await;
    push_audio_download(&env, RETRY_MP3); env.push_binary_status(418, None); env.push_binary(antispider_png(), None);
    let waiting = run_materialize(&mut env.context(now), profile.id, &run_id, "worker-418").await.unwrap();
    assert_eq!(waiting.state, RunState::Waiting);
    assert_eq!(waiting.waiting_reason, Some(xxt_core::contract::v2::manifest::PauseKind::Captcha)); assert_no_lease(&env, &run_id);
    let challenge = env.open_store().open_challenge_for_run(profile.id, &run_id, now).unwrap().expect("418 必须绑定开放 challenge");
    assert_eq!(challenge.scope, format!("materialize.antispider:{run_id}")); assert_eq!(challenge.state, CaptchaState::Pending);
    assert_eq!(event_payload(&env, profile.id, "run.waiting", &run_id).unwrap()["reason"], "captcha");
    assert!(event_payload(&env, profile.id, "challenge.pending", &run_id).is_some());
}

}
