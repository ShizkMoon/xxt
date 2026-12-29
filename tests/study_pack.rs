//! v2 `study` pack 离线集成测试：任务点推进、媒体上报、quiz 认领/提交状态机、
//! 素材物化、事件与事务一致性。
//!
//! 全部使用离线 fixture 与 `ReplayTransport`，不访问真实网络。

use std::collections::BTreeMap;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process;
use std::sync::atomic::{AtomicI64, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{Value, json};
use sha2::{Digest as _, Sha256};
use xxt::chaoxing::{Platform, ReplayReply, ReplayTransport, VerifyDecision, encode_cookies};
use xxt::kernel::Clock;
use xxt::kernel::FixedClock;
use xxt::kernel::cas::Cas;
use xxt::kernel::config::{Config, VideoMode};
use xxt::kernel::dispatcher::{CommandRequest, Context, Dispatcher, InvocationSource};
use xxt::kernel::error::KernelError;
use xxt::kernel::gate::{Budget, Gate, GateClass};
use xxt::kernel::registry::Registry;
use xxt::kernel::secrets::Secrets;
use xxt::kernel::solver::SolverChain;
use xxt::kernel::store::{
    Captcha, CaptchaState, Event, NewProfile, NewRun, Profile, Run, RunKind, RunState, Store,
    WaitingReason,
};
use xxt::kernel::temp::TempRoot;
use xxt::packs;
use xxt::packs::study::state::{StudyPhase, StudyState, TaskKind, TaskPoint, TaskStatus};
use xxt::packs::study::{RecordingSleeper, StudyOptions, resume_study_run, run_study_with};
use xxt::proto::ProtoError;
use xxt::proto::endpoints::ANTISPIDER_IMAGE_MAX_BYTES;
use xxt::proto::media::Report;
use xxt::proto::transport::{BinaryResponse, Method, Response};
use xxt::services::RuntimeServices;
use xxt_core::contract::v2::{
    AgentClaim, Artifact, ArtifactKind, AssetManifest, BlockedReason, ErrorCode, JobStatus,
    PauseKind, QuestionResponse, RunState as ContractRunState, SolverAnswerVersion,
    StudyPauseOutput, StudyPending, StudyStartOutput,
};

macro_rules! stmts {
    ($($t:tt)*) => {{
        $($t)*
    }};
}

const VIDEO_OBJECT: &str = "a0b1c2d3e4f5061728394a5b6c7d8e9f";
const VIDEO_JOB: &str = "1700000000000001";
const VIDEO_OTHER: &str = "nodeId_1-cpi_100000002&courseId=300000001";
const AUDIO_OBJECT: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
const QUIZ_JOB: &str = "5001";

static NEXT_CASE: AtomicU32 = AtomicU32::new(0);
static NEXT_PROFILE: AtomicI64 = AtomicI64::new(0);

fn zero_budgets() -> [Budget; 6] {
    [Budget {
        min_interval_ms: 0,
        burst: 1,
        jitter_ms: 0,
    }; 6]
}

struct TestDir {
    dir: PathBuf,
}

impl TestDir {
    fn new(tag: &str) -> Self {
        let dir = std::env::temp_dir().join(format!(
            "xxt-study-pack-test-{}-{}-{}",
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
    db_path: PathBuf,
    secrets: Arc<Secrets>,
    replay: Arc<ReplayTransport>,
    services: Arc<RuntimeServices>,
    config: Config,
    clean_profiles: Mutex<Vec<i64>>,
    _dir: TestDir,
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
            gate.clone(),
            secrets.clone(),
            solvers,
            platform.clone(),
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
        // 任务卡翻页固定请求 0..=6 共 7 页：合成任务卡后补 6 页空 attachments，
        // 让单页脚本正好覆盖全量翻页（多页用例直接用 push 逐页排脚本）。
        if body.contains("mArg") {
            for _ in 0..6 {
                self.push(ok(&cards_html("")));
            }
        }
    }

    fn status(&self, code: u16, body: &str) -> ReplayReply {
        ReplayReply::Response(Response {
            status: code,
            location: None,
            body: body.to_string(),
            set_cookies: Vec::new(),
        })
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
        let unique = 6_000_000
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

    fn scan_db_for(&self, needle: &str) -> bool {
        let conn = rusqlite::Connection::open(&self.db_path).unwrap();
        let mut tables = Vec::new();
        {
            let mut stmt = conn
                .prepare("SELECT name FROM sqlite_master WHERE type='table'")
                .unwrap();
            let rows = stmt.query_map([], |row| row.get::<_, String>(0)).unwrap();
            for row in rows {
                tables.push(row.unwrap());
            }
        }
        for table in tables {
            let sql = format!("SELECT * FROM {table}");
            let mut stmt = conn.prepare(&sql).unwrap();
            let columns = stmt.column_count();
            let mut rows = stmt.query([]).unwrap();
            while let Some(row) = rows.next().unwrap() {
                for index in 0..columns {
                    let value = row.get_ref(index).unwrap();
                    let text = match value {
                        rusqlite::types::ValueRef::Null
                        | rusqlite::types::ValueRef::Integer(_)
                        | rusqlite::types::ValueRef::Real(_) => continue,
                        rusqlite::types::ValueRef::Text(bytes)
                        | rusqlite::types::ValueRef::Blob(bytes) => {
                            String::from_utf8_lossy(bytes).into_owned()
                        }
                    };
                    if text.contains(needle) {
                        return true;
                    }
                }
            }
        }
        false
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

fn sha256_hex(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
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
    let dispatcher = Dispatcher::new(Registry::builtin_with(xxt::commands()).unwrap());
    dispatcher.invoke(&mut ctx, request).await
}

struct PausedClock {
    base: i64,
    start: tokio::time::Instant,
}

impl PausedClock {
    fn new(base: i64) -> Self {
        Self {
            base,
            start: tokio::time::Instant::now(),
        }
    }
}

impl Clock for PausedClock {
    fn now_unix(&self) -> i64 {
        let elapsed = i64::try_from(self.start.elapsed().as_secs()).unwrap_or(i64::MAX);
        self.base.saturating_add(elapsed)
    }
}

async fn invoke_with_clock(
    env: &Env,
    profile_id: i64,
    command: &str,
    args: Value,
    clock: Arc<dyn Clock>,
) -> Result<Value, KernelError> {
    // 每次调用用独立 Platform/会话槽，贴近两个进程共享数据库的真实并发；Gate 仍共享同一套预算。
    let platform = Arc::new(Platform::new(
        env.services.gate.clone(),
        env.secrets.clone(),
        env.replay.clone(),
    ));
    let services = Arc::new(RuntimeServices::new(
        env.services.gate.clone(),
        env.secrets.clone(),
        env.services.solvers.clone(),
        platform,
    ));
    let mut ctx = Context::new(env.open_store(), TempRoot::new(), clock, env.config.clone())
        .with_services(services);
    let request =
        CommandRequest::new(command, args, InvocationSource::Local).with_profile(profile_id);
    let dispatcher = Dispatcher::new(Registry::builtin_with(xxt::commands()).unwrap());
    dispatcher.invoke(&mut ctx, request).await
}

async fn invoke(
    env: &Env,
    profile_id: i64,
    command: &str,
    args: Value,
) -> Result<Value, KernelError> {
    invoke_at(env, Some(profile_id), command, args, 1_760_000_000).await
}

async fn call(env: &Env, profile_id: i64, command: &str, args: Value) -> Value {
    invoke(env, profile_id, command, args).await.unwrap()
}

async fn call_err(env: &Env, profile_id: i64, command: &str, args: Value) -> KernelError {
    invoke(env, profile_id, command, args).await.unwrap_err()
}

async fn call_at(
    env: &Env,
    profile_id: Option<i64>,
    command: &str,
    args: Value,
    now: i64,
) -> Value {
    invoke_at(env, profile_id, command, args, now)
        .await
        .unwrap()
}

async fn call_at_err(
    env: &Env,
    profile_id: Option<i64>,
    command: &str,
    args: Value,
    now: i64,
) -> KernelError {
    invoke_at(env, profile_id, command, args, now)
        .await
        .unwrap_err()
}

async fn call_as<T: serde::de::DeserializeOwned>(
    env: &Env,
    profile_id: i64,
    command: &str,
    args: Value,
) -> T {
    serde_json::from_value(call(env, profile_id, command, args).await).unwrap()
}

async fn call_at_as<T: serde::de::DeserializeOwned>(
    env: &Env,
    profile_id: Option<i64>,
    command: &str,
    args: Value,
    now: i64,
) -> T {
    serde_json::from_value(call_at(env, profile_id, command, args, now).await).unwrap()
}

fn query(call: &xxt::chaoxing::RecordedCall, name: &str) -> String {
    call.query
        .iter()
        .find(|(key, _)| key == name)
        .map(|(_, value)| value.clone())
        .unwrap_or_default()
}

fn post_count(env: &Env) -> usize {
    env.replay
        .calls()
        .iter()
        .filter(|call| call.url.contains("addStudentWorkNewWeb"))
        .count()
}

fn card_calls(env: &Env) -> usize {
    env.replay
        .calls()
        .iter()
        .filter(|call| call.url.ends_with("/mooc-ans/knowledge/cards"))
        .count()
}

fn binary_calls(env: &Env) -> usize {
    env.replay.calls().iter().filter(|call| call.binary).count()
}

fn media_log_count(env: &Env) -> usize {
    env.replay
        .calls()
        .iter()
        .filter(|call| call.url.contains("multimedia/log"))
        .count()
}

fn event_types(env: &Env, profile_id: i64, run_id: &str) -> Vec<String> {
    env.open_store()
        .events_after(profile_id, 0, Some(run_id), 100)
        .unwrap()
        .into_iter()
        .map(|event| event.event_type)
        .collect()
}

fn event_count(env: &Env, profile_id: i64, run_id: &str) -> usize {
    env.open_store()
        .events_after(profile_id, 0, Some(run_id), 100)
        .unwrap()
        .len()
}

fn intent_row(env: &Env) -> (String, Option<String>) {
    rusqlite::Connection::open(&env.db_path)
        .unwrap()
        .query_row("SELECT state, response_ref FROM write_intents", [], |row| {
            Ok((row.get(0)?, row.get(1)?))
        })
        .unwrap()
}

fn assert_intent(env: &Env, state: &str, response_ref: Option<&str>) {
    let (actual_state, actual_ref) = intent_row(env);
    assert_eq!(actual_state, state);
    assert_eq!(actual_ref.as_deref(), response_ref);
}

fn run_row(env: &Env, run_id: &str) -> Run {
    env.open_store().run(run_id).unwrap().unwrap()
}

fn assert_intent_state(env: &Env, state: &str) {
    assert_eq!(intent_row(env).0, state);
}

fn event_rows(env: &Env, profile_id: i64, run_id: &str) -> Vec<Event> {
    env.open_store()
        .events_after(profile_id, 0, Some(run_id), 100)
        .unwrap()
}

fn last_payload(env: &Env, profile_id: i64, run_id: &str) -> Value {
    let events = event_rows(env, profile_id, run_id);
    serde_json::from_str(&events.last().unwrap().payload).unwrap()
}

fn captcha_row(env: &Env, id: &str) -> Captcha {
    env.open_store().captcha(id).unwrap().unwrap()
}

fn assert_pending_captcha(row: &Captcha, attempts: i64) {
    assert_eq!(row.state, CaptchaState::Pending);
    assert_eq!(row.attempts, attempts);
    assert_eq!(row.solver, "");
    assert_eq!(row.lease_until, None);
}

fn no_captcha(env: &Env) {
    assert_eq!(env.count("SELECT COUNT(*) FROM captchas"), 0);
}

fn intent_count(env: &Env) -> i64 {
    env.count("SELECT COUNT(*) FROM write_intents")
}

fn cards_missing_5001(env: &Env) {
    check_cards(env, r#"{"jobid":"5001","property":{"module":"work"}}"#);
}

fn assert_wait(status: &JobStatus, reason: PauseKind) {
    assert_eq!(status.state, ContractRunState::Waiting);
    assert_eq!(status.waiting_reason, Some(reason));
}

fn assert_done(status: &JobStatus, passed: u64) {
    assert_eq!(status.state, ContractRunState::Done);
    assert_eq!(status.result.as_ref().unwrap()["passed"], passed);
}

fn assert_failed(status: &JobStatus) {
    assert_eq!(status.state, ContractRunState::Failed);
}

fn cp(env: &Env, run_id: &str) -> Value {
    let run = env.open_store().run(run_id).unwrap().unwrap();
    serde_json::from_str(&run.checkpoint).unwrap()
}

fn check_cards(env: &Env, cards: &str) {
    env.push(ok(&cards_html(cards)));
}

fn pass_5001(env: &Env) {
    check_cards(
        env,
        r#"{"jobid":"5001","isPassed":true,"property":{"module":"work"}}"#,
    );
}

fn fail_5001(env: &Env) {
    check_cards(
        env,
        r#"{"jobid":"5001","isPassed":false,"property":{"module":"work"}}"#,
    );
}

fn pre_submit(env: &Env, page: &str) {
    env.push_ok(page);
    env.push_ok(r#"{"status":3}"#);
}

fn submit_script(env: &Env, page: &str) {
    env.push_ok(page);
    env.push_ok(r#"{"status":3}"#);
    env.push_ok(r#"{"status":true}"#);
}

async fn drive(
    env: &Env,
    profile_id: i64,
    run_id: &str,
    now: i64,
    hop_secs: Option<u32>,
) -> Result<JobStatus, KernelError> {
    let mut ctx = env.context(now);
    run_study_with(
        &mut ctx,
        profile_id,
        run_id,
        "test-worker",
        &wait_options(Arc::new(RecordingSleeper::new()), hop_secs),
    )
    .await
}

async fn drive_err(env: &Env, profile_id: i64, run_id: &str, now: i64) -> KernelError {
    drive(env, profile_id, run_id, now, None).await.unwrap_err()
}

async fn drive_ok(env: &Env, profile_id: i64, run_id: &str, now: i64) -> JobStatus {
    drive(env, profile_id, run_id, now, None).await.unwrap()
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

fn video_card(object: &str, jobid: &str, duration: u32) -> String {
    format!(
        r#"{{"job":true,"objectId":"{object}","jobid":"{jobid}","otherInfo":"{VIDEO_OTHER}","property":{{"module":"insertvideo","duration":{duration}}}}}"#
    )
}

fn quiz_card(jobid: &str) -> String {
    format!(r#"{{"jobid":"{jobid}","property":{{"module":"work"}}}}"#)
}

fn media_status_json(duration: u32) -> String {
    media_status_json_dtoken("dtoken-study", duration)
}

fn media_status_json_dtoken(dtoken: &str, duration: u32) -> String {
    format!(r#"{{"status":"success","dtoken":"{dtoken}","duration":{duration}}}"#)
}

fn quiz_form_html(extra: &str, body: &str) -> String {
    format!(
        r#"<!doctype html><html><body>
<form id="submitForm" name="submitForm" action="/mooc-ans/work/addStudentWorkNewWeb" method="post">
<input type="hidden" id="courseId" name="courseId" value="23456789" />
<input type="hidden" id="classId" name="classId" value="1122334" />
<input type="hidden" id="cpi" name="cpi" value="99" />
<input type="hidden" id="workId" name="workRelationId" value="5001" />
<input type="hidden" id="answerId" name="workAnswerId" value="0" />
<input type="hidden" id="userId" value="1" />
<input type="hidden" id="uploadEnc" value="u" />
<input type="hidden" id="uploadTimeStamp" value="1" />
<input type="hidden" id="uploadtype" value="work" />
<input type="hidden" id="enc" value="e" />
<input type="hidden" id="workTimesEnc" name="workTimesEnc" value="" />
<input type="hidden" id="answerwqbid" name="answerwqbid" value="" />
{extra}
{body}
</form></body></html>"#
    )
}

fn quiz_choice_html() -> String {
    quiz_form_html(
        r#"<input type="hidden" id="answertype501" name="answertype501" value="0" />
<input type="hidden" id="answer501" name="answer501" value="" />"#,
        r#"<h2 class="mark_title">章节测验</h2>
<div class="questionLi" id="question501" typeName="单选题">
<h3 class="mark_name"><p>测试题干</p></h3>
<div class="answerBg"><span data="A" class="num_option">A</span><div class="answer_p"><p>甲</p></div></div>
<div class="answerBg"><span data="B" class="num_option">B</span><div class="answer_p"><p>乙</p></div></div>
</div>"#,
    )
}

fn quiz_audio_html() -> String {
    quiz_form_html(
        r#"<input type="hidden" id="answertype501" name="answertype501" value="0" />
<input type="hidden" id="answer501" name="answer501" value="" />"#,
        r#"<h2 class="mark_title">听力章节测验</h2>
<div class="questionLi" id="question501" typeName="单选题">
<h3 class="mark_name"><p>听音选择 [asset:a1]</p>
<iframe class="ans-insertaudio-module audio" data="bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb" filename="sample.mp3"></iframe></h3>
<div class="answerBg"><span data="A" class="num_option">A</span><div class="answer_p"><p>alpha</p></div></div>
<div class="answerBg"><span data="B" class="num_option">B</span><div class="answer_p"><p>beta</p></div></div>
</div>"#,
    )
}

fn quiz_listening_19_html() -> String {
    quiz_form_html(
        r#"<input type="hidden" id="answertype501" name="answertype501" value="19" />
<input type="hidden" id="answer501" name="answer501" value="" />"#,
        r#"<h2 class="mark_title">听力组合题测验</h2>
<div class="questionLi" id="question501" typeName="听力题">
<h3 class="mark_name"><p>听音频后完成三道小题</p></h3>
<iframe class="ans-insertaudio-module audio" data="dddddddddddddddddddddddddddddddd" filename="sample.mp3"></iframe>
<div class="reading_answer" itemId="11111111-1111-4111-8111-111111111111" qtype="0">
<div class="reader_answer_tit"><p>第一小题</p></div>
<div class="answer"><span class="num_option" data="A">A</span><div class="answer_p"><p>alpha</p></div></div>
<div class="answer"><span class="num_option" data="B">B</span><div class="answer_p"><p>beta</p></div></div>
</div>
<div class="reading_answer" itemId="22222222-2222-4222-8222-222222222222" qtype="1">
<div class="reader_answer_tit"><p>第二小题</p></div>
<ul class="mark_letter"><li>A. <p>red</p></li><li>B. <p>blue</p></li></ul>
</div>
<div class="reading_answer" itemId="33333333-3333-4333-8333-333333333333" qtype="3">
<div class="reader_answer_tit"><p>第三小题</p></div>
<div class="answer"><span class="num_option" data="T">A</span><div class="answer_p"><p>对</p></div></div>
<div class="answer"><span class="num_option" data="F">B</span><div class="answer_p"><p>错</p></div></div>
</div>
</div>"#,
    )
}

fn listening_19_answers() -> Value {
    json!({
        "schema_version": "xxt.answer-set/v1",
        "answers": [{
            "qid": "501",
            "composite": {
                "answers": {
                    "11111111-1111-4111-8111-111111111111": "B",
                    "22222222-2222-4222-8222-222222222222": ["B", "A"],
                    "33333333-3333-4333-8333-333333333333": false
                }
            }
        }]
    })
}

fn unsupported_quiz_html() -> String {
    quiz_form_html(
        r#"<input type="hidden" id="answertype601" name="answertype601" value="19" />"#,
        r#"<h2 class="mark_title">不支持题型</h2>
<div class="questionLi" id="question601" typeName="听力题">
<h3 class="mark_name"><p>未取证听力复合题</p></h3>
</div>"#,
    )
}

fn quiz_text_html() -> String {
    quiz_form_html(
        r#"<input type="hidden" id="answertype502" name="answertype502" value="4" />
<input type="hidden" id="answer502" name="answer502" value="" />"#,
        r#"<h2 class="mark_title">章节简答题</h2>
<div class="questionLi" id="question502" typeName="简答题">
<h3 class="mark_name"><p>请简述本章要点</p></h3>
</div>"#,
    )
}

fn quiz_choice_html_for_second() -> String {
    quiz_choice_html()
        .replace("501", "502")
        .replace("5001", "5002")
}

fn text_answers() -> Value {
    json!({
        "schema_version": "xxt.answer-set/v1",
        "answers": [{"qid": "502", "text": {"text": "SECRET_ANSWER_VALUE_9f3a"}}]
    })
}

fn choice_answers() -> Value {
    json!({
        "schema_version": "xxt.answer-set/v1",
        "answers": [{"qid": "501", "choice": {"option_keys": ["A"]}}]
    })
}

fn push_course_and_chapter(env: &Env) {
    env.push_ok(&one_course());
    env.push_ok(&chapter_html(&["1001"]));
}

async fn start_quiz_env(env: &Env, profile_id: i64, page: &str) -> String {
    push_course_and_chapter(env);
    env.push_ok(&cards_html(&quiz_card(QUIZ_JOB)));
    env.push_ok(page);
    let value = invoke(
        env,
        profile_id,
        "study.start",
        json!({"course": "数据结构"}),
    )
    .await
    .unwrap();
    value["run_id"].as_str().unwrap().to_string()
}

fn wait_options(sleeper: Arc<RecordingSleeper>, hop_secs: Option<u32>) -> StudyOptions {
    StudyOptions {
        sleeper,
        hop_secs,
        mode: VideoMode::Standard,
        ..StudyOptions::default()
    }
}

async fn start_quiz_unknown_failed(env: &Env, profile_id: i64, page: &str) -> String {
    let run_id = start_quiz_env(env, profile_id, page).await;
    env.push_ok(page);
    env.push_ok(r#"{"status":3}"#);
    env.push_ok("oops not json");
    let out = invoke(
        env,
        profile_id,
        "study.answer",
        json!({"run": run_id, "answers": choice_answers()}),
    )
    .await
    .unwrap();
    let status: JobStatus = serde_json::from_value(out).unwrap();
    assert_eq!(status.state, ContractRunState::Failed);
    run_id
}

fn force_legacy_quiz_state(
    env: &Env,
    run_id: &str,
    run_state: &str,
    waiting_reason: Option<&str>,
    phase: &str,
    strip_uploaded_artifacts: bool,
) {
    let store = env.open_store();
    let run = store.run(run_id).unwrap().unwrap();
    let mut checkpoint: Value = serde_json::from_str(&run.checkpoint).unwrap();
    checkpoint["phase"] = json!(phase);
    if strip_uploaded_artifacts
        && let Some(quiz) = checkpoint.get_mut("quiz").and_then(Value::as_object_mut)
    {
        quiz.remove("uploaded_artifacts");
    }
    let text = serde_json::to_string(&checkpoint).unwrap();
    let conn = rusqlite::Connection::open(&env.db_path).unwrap();
    conn.execute(
        "UPDATE runs SET state = ?1, waiting_reason = ?2, not_before = NULL,
         lease_owner = NULL, lease_until = NULL, checkpoint = ?3 WHERE id = ?4",
        rusqlite::params![run_state, waiting_reason, text, run_id],
    )
    .unwrap();
}

#[test]
fn registry_exposes_six_study_commands_and_versions() {
    const IDS: [&str; 6] = [
        "study.start",
        "study.pending",
        "study.claim",
        "study.answer",
        "study.files",
        "study.pause",
    ];
    let commands = packs::study::commands();
    let ids: Vec<String> = commands
        .iter()
        .map(|command| command.spec().id().to_string())
        .collect();
    for expected in IDS {
        assert!(ids.iter().any(|id| id == expected), "缺少命令 {expected}");
    }
    assert_eq!(ids.len(), 6);
    let registry = Registry::builtin_with(xxt::commands()).unwrap();
    let manifest = registry.manifest();
    let names: Vec<&str> = manifest.commands.iter().map(|c| c.id.as_str()).collect();
    for expected in IDS {
        assert!(names.contains(&expected));
    }
    assert_eq!(commands.len(), 6);
    assert_eq!(
        xxt_core::contract::v2::StudyPendingVersion::AS_STR,
        "xxt.study-pending/v1"
    );
    assert_eq!(
        xxt_core::contract::v2::AgentClaimVersion::AS_STR,
        "xxt.agent-claim/v1"
    );
    assert_eq!(
        xxt_core::contract::v2::StudyPauseVersion::AS_STR,
        "xxt.study-pause/v1"
    );
}

#[tokio::test]
async fn video_pass_is_decided_by_server_ispassed_and_report_has_all_16_params() {
    stmts!(
        const KEYS: [&str;
        16] = [ "clazzId", "playingTime", "duration", "clipTime", "objectId", "otherInfo", "courseId", "jobid", "userid", "isdrag", "view", "enc", "rt", "videoFaceCaptureEnc", "dtype", "_t", ];
        let env = Env::new("video-pass"); let profile = env.create_profile("13800002001", 1_760_000_000); push_course_and_chapter(&env);
        env.push_ok(&cards_html(&video_card(VIDEO_OBJECT, VIDEO_JOB, 60))); env.push_ok(&media_status_json(60));
        env.push_ok(r#"{"isPassed":true,"playTime":60,"duration":60}"#);
        let status: JobStatus = call_as( &env, profile.id, "study.start", json!({"course": "数据结构"}), ) .await;
        assert_eq!(status.state, ContractRunState::Done); assert!(status.result.is_some()); assert_eq!(env.replay.call_count(), 11);
        let calls = env.replay.calls(); let report = calls .iter() .find(|call| call.url.contains("/mooc-ans/multimedia/log/a/")) .expect("应发出多媒体上报");
        assert_eq!(report.method, Method::Get); assert!(report .url .ends_with("/mooc-ans/multimedia/log/a/99/dtoken-study"));
        let keys: Vec<&str> = report.query.iter().map(|(key, _)| key.as_str()).collect(); assert_eq!(keys, KEYS);
        for (name, expected) in [ ("clazzId", "1122334"), ("courseId", "23456789"), ("objectId", VIDEO_OBJECT), ("jobid", VIDEO_JOB), ("otherInfo", "nodeId_1-cpi_100000002"), ("playingTime", "0"), ("duration", "60"), ("clipTime", "0_60"), ("userid", "100000001"), ("isdrag", "3"), ("view", "pc"), ("rt", "0.9"), ("videoFaceCaptureEnc", ""), ("dtype", "Video"), ("_t", "1760000000000"), ] { assert_eq!(query(report, name), expected, "{name}");
        } let model = Report { clazz_id: "1122334", course_id: "23456789", job_id: VIDEO_JOB, object_id: VIDEO_OBJECT, user_id: "100000001", playing_secs: 0, duration_secs: 60, isdrag: 3, other_info: VIDEO_OTHER, };
        assert_eq!(query(report, "enc"), model.enc()); let store = env.open_store(); let run = store.run(&status.run_id).unwrap().unwrap();
        let checkpoint: Value = serde_json::from_str(&run.checkpoint).unwrap(); assert_eq!(checkpoint["task_points"][0]["status"], "passed");
        assert_eq!(run.state, RunState::Done); assert_eq!(event_types(&env, profile.id, &status.run_id), ["run.done"]);
    );
}

#[tokio::test]
async fn video_false_continues_with_hop_wait_and_checkpoint_resume_after_rate_pause() {
    stmts!(
        let env = Env::new("video-continue"); let profile = env.create_profile("13800002002", 1_760_000_000); env.push_ok(&one_course());
        let run_id = call( &env, profile.id, "study.start", json!({"course": "数据结构", "detach": true}), ) .await["run_id"] .as_str() .unwrap() .to_string();
        assert_eq!( env.open_store().run(&run_id).unwrap().unwrap().state, RunState::Running ); env.push_ok(&chapter_html(&["1001"]));
        env.push_ok(&cards_html(&video_card(VIDEO_OBJECT, VIDEO_JOB, 60))); env.push_ok(&media_status_json(60));
        env.push_ok(r#"{"isPassed":false,"videoTimeLimit":false,"hasJobLimit":false}"#); env.push_ok(r#"{"isPassed":false,"playTime":45}"#);
        env.push_ok(r#"{"isPassed":true,"playTime":60,"duration":60}"#); let sleeper = Arc::new(RecordingSleeper::new());
        let mut ctx = env.context(1_760_000_100);
        let done = run_study_with( &mut ctx, profile.id, &run_id, "test-worker", &wait_options(sleeper.clone(), Some(30)), ) .await .unwrap();
        assert_done(&done, 1); assert_eq!(sleeper.waits(), vec![30, 30]);
        let reports: Vec<_> = env .replay .calls() .into_iter() .filter(|call| call.url.contains("multimedia/log")) .collect();
        assert_eq!(reports.len(), 3); let playing: Vec<String> = reports.iter().map(|c| query(c, "playingTime")).collect();
        assert_eq!(playing, ["0", "30", "60"]);
        // 第二段：500 → waiting(rate)，提前 resume 原样等待，到期只重取状态并新报一次。
        let env2 = Env::new("video-resume"); let profile2 = env2.create_profile("13800002003", 1_760_000_000); env2.push_ok(&one_course());
        let run2: JobStatus = call_as( &env2, profile2.id, "study.start", json!({"course": "数据结构", "detach": true}), ) .await; let run2 = run2.run_id;
        env2.push_ok(&chapter_html(&["1001"])); env2.push_ok(&cards_html(&video_card(VIDEO_OBJECT, VIDEO_JOB, 60)));
        env2.push_ok(&media_status_json(60)); env2.push(env2.status(500, "server error")); let sleeper = Arc::new(RecordingSleeper::new());
        let mut ctx = env2.context(1_760_000_200);
        let paused = run_study_with( &mut ctx, profile2.id, &run2, "test-worker", &wait_options(sleeper.clone(), Some(30)), ) .await .unwrap();
        assert_wait(&paused, PauseKind::Rate); assert_eq!(paused.not_before, Some(1_760_000_260)); assert!(sleeper.waits().is_empty());
        let run = env2.open_store().run(&run2).unwrap().unwrap(); let checkpoint: Value = serde_json::from_str(&run.checkpoint).unwrap();
        assert_eq!(checkpoint["task_points"][0]["status"], "pending"); assert_eq!(checkpoint["task_points"][0]["reports"], 0);
        let mut early = env2.context(1_760_000_201);
        let still = run_study_with( &mut early, profile2.id, &run2, "test-worker", &wait_options(Arc::new(RecordingSleeper::new()), Some(30)), ) .await .unwrap();
        assert_wait(&still, PauseKind::Rate); env2.push_ok(&media_status_json(60)); env2.push_ok(r#"{"isPassed":true,"playTime":0,"duration":60}"#);
        let mut due = env2.context(1_760_000_261);
        let done = run_study_with( &mut due, profile2.id, &run2, "test-worker", &wait_options(Arc::new(RecordingSleeper::new()), Some(30)), ) .await .unwrap();
        assert_done(&done, 1); assert_eq!(media_log_count(&env2), 2);
    );
}

#[tokio::test]
async fn media_9010_challenge_waits_for_captcha_and_never_marks_passed() {
    let env = Env::new("video-9010");
    let profile = env.create_profile("13800002004", 1_760_000_000);
    push_course_and_chapter(&env);
    env.push_ok(&cards_html(&video_card(VIDEO_OBJECT, VIDEO_JOB, 60)));
    env.push_ok(&media_status_json(60));
    env.push_ok("<html><body>9010 请完成验证码</body></html>");
    env.push_binary(antispider_png(), None);
    let status: JobStatus = call_as(
        &env,
        profile.id,
        "study.start",
        json!({"course": "数据结构"}),
    )
    .await;
    assert_wait(&status, PauseKind::Captcha);
    assert_eq!(env.count("SELECT COUNT(*) FROM captchas"), 1);
    let checkpoint = cp(&env, &status.run_id);
    assert_eq!(checkpoint["task_points"][0]["status"], "pending");
    assert_eq!(checkpoint["task_points"][0]["recoveries"], 1);
    assert!(checkpoint["task_points"][0]["rejected_observation"].is_string());
}

#[tokio::test]
async fn detach_reuses_active_run_and_pause_handles_single_and_all() {
    stmts!(
        let env = Env::new("pause"); let profile = env.create_profile("13800002005", 1_760_000_000);
        let courses = r#"<!doctype html><html><body> <div class="course-card"><a href="https://mooc1.chaoxing.com/visit/stucoursemiddle?courseid=23456789&clazzid=1122334&cpi=99">入口</a><span class="course-name" title="数据结构"></span></div> <div class="course-card"><a href="https://mooc1.chaoxing.com/visit/stucoursemiddle?courseid=23456780&clazzid=1122335&cpi=99">入口</a><span class="course-name" title="操作系统"></span></div> </body></html>"#;
        env.push_ok(courses); let run1: JobStatus = call_as( &env, profile.id, "study.start", json!({"course": "数据结构", "detach": true}), ) .await;
        assert_eq!(run1.state, ContractRunState::Running); assert_eq!(run1.events_cursor, 0); env.push_ok(courses);
        let again = call( &env, profile.id, "study.start", json!({"course": "数据结构", "detach": true}), ) .await;
        assert_eq!(again["run_id"], run1.run_id); assert_eq!(env.count("SELECT COUNT(*) FROM runs"), 1);
        let err = call_err( &env, profile.id, "study.start", json!({"course": "数据结构", "detach": true, "answers": choice_answers()}), ) .await;
        assert_eq!(err.code(), ErrorCode::InvalidArgs); env.push_ok(courses);
        let run2: JobStatus = call_as( &env, profile.id, "study.start", json!({"course": "操作系统", "detach": true}), ) .await;
        assert_ne!(run1.run_id, run2.run_id); assert_eq!(env.count("SELECT COUNT(*) FROM runs"), 2);
        let paused: JobStatus = call_as( &env, profile.id, "study.pause", json!({"run": run1.run_id, "reason": "manual"}), ) .await;
        assert_wait(&paused, PauseKind::Manual); assert_eq!( env.open_store().run(&run2.run_id).unwrap().unwrap().state, RunState::Running );
        let paused_all: StudyPauseOutput = call_as(&env, profile.id, "study.pause", json!({"reason": "manual"})).await;
        let StudyPauseOutput::Paused(batch) = paused_all else { panic!("不带 run 应返回 xxt.study-pause/v1"); }; assert_eq!(batch.runs.len(), 2);
        assert!(batch .runs .iter() .all(|status| status.state == ContractRunState::Waiting && status.waiting_reason == Some(PauseKind::Manual)));
        env.push_ok(courses); let reused: JobStatus = call_as( &env, profile.id, "study.start", json!({"course": "数据结构", "detach": true}), ) .await;
        assert_eq!(reused.run_id, run1.run_id); assert_eq!(reused.state, ContractRunState::Waiting);
        assert_eq!(reused.waiting_reason, Some(PauseKind::Manual));
        let bad = call_err(&env, profile.id, "study.pause", json!({"reason": "window"})).await;
        assert!(matches!( bad.code(), ErrorCode::InvalidArgs | ErrorCode::ValidationFailed ));
    );
}

const DOC_OBJECT: &str = "cccccccccccccccccccccccccccccccc";
const DOC_JOB: &str = "7001";
const DOC_JTOKEN: &str = "jtoken-document-7001";
const READ_CARD_JOB: &str = "7002";
const READ_JTOKEN: &str = "jtoken-reading-7002";

fn document_task_card(jobid: &str, jtoken: &str) -> String {
    format!(
        r#"{{"type":"document","job":true,"jobid":"{jobid}","jtoken":"{jtoken}","otherInfo":"nodeId_1001-cpi_100000002","property":{{"module":"insertdoc","objectid":"{DOC_OBJECT}","name":"文档任务点"}}}}"#
    )
}

fn document_non_task_card() -> String {
    format!(
        r#"{{"type":"document","jtoken":"jtoken-nontask","property":{{"module":"insertdoc","objectid":"{DOC_OBJECT}","name":"普通文档"}}}}"#
    )
}

fn reading_task_card(jobid: &str, jtoken: &str) -> String {
    format!(
        r#"{{"type":"read","job":true,"jobid":"{jobid}","jtoken":"{jtoken}","property":{{"read":false,"id":"888","name":"阅读任务点"}}}}"#
    )
}

async fn start_detached_cards(env: &Env, profile_id: i64, attachments: &str) -> String {
    env.push_ok(&one_course());
    let created = invoke(
        env,
        profile_id,
        "study.start",
        json!({"course": "数据结构", "detach": true}),
    )
    .await
    .unwrap();
    let run_id = created["run_id"].as_str().unwrap().to_string();
    env.push_ok(&chapter_html(&["1001"]));
    env.push_ok(&cards_html(attachments));
    run_id
}

fn job_call(env: &Env, path: &str) -> xxt::chaoxing::RecordedCall {
    env.replay
        .calls()
        .into_iter()
        .find(|call| call.url.ends_with(path))
        .unwrap_or_else(|| panic!("缺少对 {path} 的请求"))
}

#[tokio::test]
async fn document_and_reading_job_completion_send_exact_params_and_mark_passed() {
    stmts!(
        let doc_cards = format!( "{},{}", document_non_task_card(), document_task_card(DOC_JOB, DOC_JTOKEN) );
        let doc_keys: &[&str] = &[ "jobid", "knowledgeid", "courseid", "clazzid", "jtoken", "_dc", ];
        let doc_vals: &[(&str, &str)] = &[ ("jobid", DOC_JOB), ("knowledgeid", "1001"), ("courseid", "23456789"), ("clazzid", "1122334"), ("jtoken", DOC_JTOKEN), ("_dc", "1760000000000"), ];
        let read_keys: &[&str] = &["jobid", "knowledgeid", "jtoken", "courseid", "clazzid"];
        let read_vals: &[(&str, &str)] = &[ ("jobid", READ_CARD_JOB), ("knowledgeid", "1001"), ("jtoken", READ_JTOKEN), ("courseid", "23456789"), ("clazzid", "1122334"), ];
        let read_card = reading_task_card(READ_CARD_JOB, READ_JTOKEN);
        let cases = [ ( "doc-job-pass", "13800002061", &doc_cards, "/ananas/job/document", "document", "document:1001:7001", doc_keys, doc_vals, ), ( "read-job-pass", "13800002062", &read_card, "/ananas/job/readv2", "reading", "reading:1001:7002", read_keys, read_vals, ), ];
        for (tag, phone, cards, path, kind, key, keys, vals) in cases { let env = Env::new(tag);
        let profile = env.create_profile(phone, 1_760_000_000); push_course_and_chapter(&env); env.push_ok(&cards_html(cards));
        env.push_ok(r#"{"status":true,"msg":"ok"}"#);
        let status: JobStatus = call_as( &env, profile.id, "study.start", json!({"course": "数据结构"}), ) .await;
        assert_eq!(status.state, ContractRunState::Done); let result = status.result.expect("完成应返回安全摘要"); assert_eq!(result["passed"], 1);
        assert_eq!(result["total"], 1); assert_eq!(result["task_points"][0]["kind"], kind); assert_eq!(result["task_points"][0]["status"], "passed");
        assert_eq!( env.replay.call_count(), 10, "课程+章节+任务卡(7 页全量)+一次完成上报" ); let job = job_call(&env, path); assert_eq!(job.method, Method::Get);
        assert_eq!(job.url, format!("https://mooc1.chaoxing.com{path}")); assert_eq!(job.scope, format!("endpoint:{}", &path[1..]));
        assert_eq!(job.class, GateClass::Media); let actual_keys: Vec<&str> = job.query.iter().map(|(key, _)| key.as_str()).collect();
        assert_eq!(actual_keys, keys); for (name, expected) in vals { assert_eq!(query(&job, name), *expected, "{name}");
        } let checkpoint = cp(&env, &status.run_id); assert_eq!(checkpoint["current"], 1);
        assert_eq!(checkpoint["task_points"][0]["status"], "passed"); assert_eq!(checkpoint["task_points"][0]["key"], key);
        assert!(checkpoint.get("blocked").is_none());
        if kind == "document" { assert_eq!( checkpoint["task_points"].as_array().unwrap().len(), 1, "非任务点文档不得进入任务点列表" );
        } assert_eq!(env.count("SELECT COUNT(*) FROM write_intents"), 0); }
    );
}

#[tokio::test]
async fn document_and_reading_business_failure_never_mark_passed() {
    stmts!(for (tag, card, body) in [
        (
            "doc-rejected",
            document_task_card(DOC_JOB, DOC_JTOKEN),
            r#"{"error":"任务点未开放"}"#,
        ),
        (
            "read-rejected",
            reading_task_card(READ_CARD_JOB, READ_JTOKEN),
            r#"{"status":false,"msg":"阅读任务点未开放"}"#,
        ),
    ] {
        let env = Env::new(tag);
        let profile = env.create_profile("13800002063", 1_760_000_000);
        let run_id = start_detached_cards(&env, profile.id, &card).await;
        env.push_ok(body);
        let err = drive_err(&env, profile.id, &run_id, 1_760_000_000).await;
        assert_eq!(err.code(), ErrorCode::Conflict);
        let run = env.open_store().run(&run_id).unwrap().unwrap();
        assert_eq!(run.state, RunState::Failed);
        let checkpoint: Value = serde_json::from_str(&run.checkpoint).unwrap();
        assert_eq!(checkpoint["task_points"][0]["status"], "pending");
        let jobs = env
            .replay
            .calls()
            .into_iter()
            .filter(|call| call.url.contains("/ananas/job/"))
            .count();
        assert_eq!(jobs, 1, "业务失败不重试");
        assert_eq!(env.count("SELECT COUNT(*) FROM write_intents"), 0);
    });
}

#[tokio::test]
async fn document_login_expiry_pauses_auth_and_never_marks_passed() {
    for (tag, phone, mode) in [
        ("doc-login-page", "13800002064", 0),
        ("doc-login-redirect", "13800002065", 1),
        ("doc-login-401", "13800002066", 2),
    ] {
        let env = Env::new(tag);
        let profile = env.create_profile(phone, 1_760_000_000);
        let run_id =
            start_detached_cards(&env, profile.id, &document_task_card(DOC_JOB, DOC_JTOKEN)).await;
        let reply = match mode {
            0 => env.status(403, r#"<html><body><a href="https://passport2.chaoxing.com/login">用户登录</a></body></html>"#),
            1 => ReplayReply::Response(Response {
                status: 302,
                location: Some("https://passport2.chaoxing.com/login?refer=x".to_string()),
                body: String::new(),
                set_cookies: Vec::new(),
            }),
            _ => env.status(401, ""),
        };
        env.push(reply);
        let status = drive_ok(&env, profile.id, &run_id, 1_760_000_000).await;
        assert_eq!(status.waiting_reason, Some(PauseKind::Auth));
        let run = env.open_store().run(&run_id).unwrap().unwrap();
        assert_eq!(run.state, RunState::Waiting);
        let checkpoint: Value = serde_json::from_str(&run.checkpoint).unwrap();
        assert_eq!(checkpoint["task_points"][0]["status"], "pending");
    }
}

#[tokio::test]
async fn document_9010_challenge_and_rate_never_mark_passed() {
    stmts!(
        let env = Env::new("doc-9010"); let profile = env.create_profile("13800002067", 1_760_000_000);
        let run_id = start_detached_cards(&env, profile.id, &document_task_card(DOC_JOB, DOC_JTOKEN)).await;
        env.push_ok("<html><body>9010 请完成验证码</body></html>"); env.push_binary(antispider_png(), None);
        let status = drive_ok(&env, profile.id, &run_id, 1_760_000_000).await; assert_eq!(status.waiting_reason, Some(PauseKind::Captcha));
        let run = env.open_store().run(&run_id).unwrap().unwrap(); assert_eq!(run.state, RunState::Waiting);
        let checkpoint: Value = serde_json::from_str(&run.checkpoint).unwrap(); assert_eq!(checkpoint["task_points"][0]["status"], "pending");
        assert_eq!(checkpoint["task_points"][0]["recoveries"], 1); assert!(checkpoint["task_points"][0]["rejected_observation"].is_string());
        assert_eq!(env.count("SELECT COUNT(*) FROM captchas"), 1);
        let pending = call(&env, profile.id, "captcha.pending", json!({"run": run_id})).await;
        assert_eq!(pending["challenges"].as_array().unwrap().len(), 1); let env2 = Env::new("read-rate");
        let profile2 = env2.create_profile("13800002068", 1_760_000_000);
        let run2 = start_detached_cards( &env2, profile2.id, &reading_task_card(READ_CARD_JOB, READ_JTOKEN), ) .await;
        env2.push(env2.status(503, "unavailable")); let status2 = drive_ok(&env2, profile2.id, &run2, 1_760_000_000).await;
        assert_eq!(status2.waiting_reason, Some(PauseKind::Rate));
        let checkpoint2: Value = serde_json::from_str(&env2.open_store().run(&run2).unwrap().unwrap().checkpoint).unwrap();
        assert_eq!(checkpoint2["task_points"][0]["status"], "pending");
    );
}

#[tokio::test]
async fn document_response_drift_fails_closed_and_never_marks_passed() {
    for (tag, body) in [
        ("doc-drift-html", "<html><body>changed</body></html>"),
        ("doc-drift-empty-object", "{}"),
        ("doc-drift-array", "[]"),
        ("doc-drift-msg-only", r#"{"msg":"操作成功"}"#),
        ("doc-drift-error-false-msg", r#"{"error":false,"msg":"ok"}"#),
        ("doc-drift-msg-failure-text", r#"{"msg":"任务点未开放"}"#),
    ] {
        let env = Env::new(tag);
        let profile = env.create_profile("13800002069", 1_760_000_000);
        let run_id =
            start_detached_cards(&env, profile.id, &document_task_card(DOC_JOB, DOC_JTOKEN)).await;
        env.push_ok(body);
        let err = drive_err(&env, profile.id, &run_id, 1_760_000_000).await;
        assert_eq!(err.code(), ErrorCode::ParseDrift, "响应漂移不能当成成功");
        let run = env.open_store().run(&run_id).unwrap().unwrap();
        assert_eq!(run.state, RunState::Failed);
        let checkpoint: Value = serde_json::from_str(&run.checkpoint).unwrap();
        assert_eq!(checkpoint["task_points"][0]["status"], "pending");
    }
}

#[tokio::test]
async fn document_missing_jtoken_fails_before_sending_request() {
    let env = Env::new("doc-missing-jtoken");
    let profile = env.create_profile("13800002070", 1_760_000_000);
    let card = format!(
        r#"{{"type":"document","job":true,"jobid":"{DOC_JOB}","otherInfo":"nodeId_1001-cpi_100000002","property":{{"module":"insertdoc","objectid":"{DOC_OBJECT}"}}}}"#
    );
    let run_id = start_detached_cards(&env, profile.id, &card).await;
    env.push_ok(&cards_html(&card));
    let err = drive_err(&env, profile.id, &run_id, 1_760_000_000).await;
    assert_eq!(
        err.code(),
        ErrorCode::ValidationFailed,
        "缺 jtoken 不能发出完成上报"
    );
    assert_eq!(
        env.replay.call_count(),
        10,
        "课程+章节+任务卡(发现 7 页 + 缺 jtoken 定点回查 1 页)，不发完成上报"
    );
    let run = env.open_store().run(&run_id).unwrap().unwrap();
    assert_eq!(run.state, RunState::Failed);
    let checkpoint: Value = serde_json::from_str(&run.checkpoint).unwrap();
    assert_eq!(checkpoint["task_points"][0]["status"], "pending");
}

#[tokio::test]
async fn legacy_blocked_checkpoint_decodes_and_resumes_through_document_job() {
    stmts!(
        let env = Env::new("legacy-blocked-doc"); let profile = env.create_profile("13800002072", 1_760_000_000);
        let legacy_text = r#"{"version":1,"course":{"course_id":"23456789","clazz_id":"1122334","cpi":"99","name":"数据结构"},"phase":"run","task_points":[{"key":"document:1001:7001","kind":"document","knowledge_id":"1001","object_id":"cccccccccccccccccccccccccccccccc","jobid":"7001","other_info":"nodeId_1001-cpi_100000002","duration_secs":0,"status":"blocked","playing_secs":0,"reports":0}],"current":0,"quiz":null,"blocked":{"reason":"no_verified_progress_endpoint","task_point_key":"document:1001:7001","kind":"document","hint":"缺少已取证的进度上报端点"}}"#;
        let decoded = StudyState::decode(legacy_text).unwrap(); assert_eq!(decoded.task_points[0].status, TaskStatus::Pending);
        assert_eq!( decoded.task_points[0].jtoken, None, "旧 checkpoint 缺 jtoken 不得注入空串哨兵" ); assert!(!decoded.all_passed(), "旧 blocked 任务不得当成已通过");
        assert_eq!(decoded.passed_count(), 0); assert_eq!( decoded.result_value()["task_points"][0]["status"], "pending" );
        let encoded: Value = serde_json::from_str(&decoded.encode().unwrap()).unwrap();
        assert!( encoded.get("blocked").is_none(), "新 checkpoint 不再输出 blocked" ); assert_eq!(encoded["task_points"][0]["status"], "pending");
        assert!(encoded["task_points"][0].get("jtoken").is_none()); let run_id = format!("legacy-doc-{}", profile.id);
        env.open_store() .create_run( NewRun { id: run_id.clone(), profile_id: profile.id, kind: RunKind::Study, input_digest: "legacy-doc-digest".to_string(), checkpoint: legacy_text.to_string(), }, 1_760_000_000, ) .unwrap();
        rusqlite::Connection::open(&env.db_path) .unwrap() .execute( "UPDATE runs SET state='waiting', waiting_reason='manual' WHERE id=?1", rusqlite::params![run_id], ) .unwrap();
        env.push_ok(&cards_html(&document_task_card(DOC_JOB, DOC_JTOKEN))); env.push_ok(r#"{"status":true,"msg":"ok"}"#);
        let mut ctx = env.context(1_760_000_010); let status = resume_study_run(&mut ctx, profile.id, &run_id) .await .unwrap();
        assert_done(&status, 1); assert_eq!(status.result.as_ref().unwrap()["total"], 1); assert_eq!(env.replay.call_count(), 8, "刷新任务卡(7 页全量)并上报一次");
        let job = job_call(&env, "/ananas/job/document"); assert_eq!(query(&job, "jobid"), DOC_JOB); assert_eq!(query(&job, "jtoken"), DOC_JTOKEN);
        assert_eq!(query(&job, "knowledgeid"), "1001"); let checkpoint = cp(&env, &run_id); assert!(checkpoint.get("blocked").is_none());
        assert_eq!(checkpoint["current"], 1); assert_eq!(checkpoint["task_points"][0]["status"], "passed");
        assert_eq!(checkpoint["task_points"][0]["jtoken"], DOC_JTOKEN);
    );
}

#[tokio::test]
async fn legacy_pending_jobs_checkpoint_without_blocked_refreshes_each_jtoken() {
    stmts!(
        let env = Env::new("legacy-pending-jobs"); let profile = env.create_profile("13800002073", 1_760_000_000);
        let legacy_text = r#"{"version":1,"course":{"course_id":"23456789","clazz_id":"1122334","cpi":"99","name":"数据结构"},"phase":"run","task_points":[{"key":"video:1001:1700000000000001","kind":"video","knowledge_id":"1001","object_id":"a0b1c2d3e4f5061728394a5b6c7d8e9f","jobid":"1700000000000001","other_info":"nodeId_1-cpi_100000002&courseId=300000001","duration_secs":60,"status":"pending","playing_secs":0,"reports":0},{"key":"document:1001:7001","kind":"document","knowledge_id":"1001","object_id":"cccccccccccccccccccccccccccccccc","jobid":"7001","other_info":"nodeId_1001-cpi_100000002","duration_secs":0,"status":"pending","playing_secs":0,"reports":0},{"key":"reading:1001:7002","kind":"reading","knowledge_id":"1001","jobid":"7002","duration_secs":0,"status":"pending","playing_secs":0,"reports":0,"jtoken":""}],"current":0,"quiz":null}"#;
        let decoded = StudyState::decode(legacy_text).unwrap();
        assert!(decoded .task_points .iter() .all(|point| point.status == TaskStatus::Pending));
        assert_eq!( decoded.task_points[1].jtoken, None, "缺 jtoken 不得注入空串哨兵" ); assert_eq!(decoded.task_points[2].jtoken, None, "旧空串哨兵解码为缺失");
        let encoded: Value = serde_json::from_str(&decoded.encode().unwrap()).unwrap(); assert!(encoded.get("blocked").is_none());
        assert!( encoded["task_points"] .as_array() .unwrap() .iter() .all(|point| point.get("jtoken").is_none()), "解码后 checkpoint 不得保留空串 jtoken" );
        let run_id = format!("legacy-pending-{}", profile.id);
        env.open_store() .create_run( NewRun { id: run_id.clone(), profile_id: profile.id, kind: RunKind::Study, input_digest: "legacy-pending-digest".to_string(), checkpoint: legacy_text.to_string(), }, 1_760_000_000, ) .unwrap();
        rusqlite::Connection::open(&env.db_path) .unwrap() .execute( "UPDATE runs SET state='waiting', waiting_reason='manual' WHERE id=?1", rusqlite::params![run_id], ) .unwrap();
        let cards = format!( "{},{}", document_task_card(DOC_JOB, DOC_JTOKEN), reading_task_card(READ_CARD_JOB, READ_JTOKEN) );
        env.push_ok(&media_status_json(60)); env.push_ok(r#"{"isPassed":true,"playTime":60,"duration":60}"#); env.push_ok(&cards_html(&cards));
        env.push_ok(r#"{"status":true,"msg":"ok"}"#); env.push_ok(&cards_html(&cards)); env.push_ok(r#"{"status":true,"msg":"ok"}"#);
        let mut ctx = env.context(1_760_000_020); let status = resume_study_run(&mut ctx, profile.id, &run_id) .await .unwrap();
        assert_eq!(status.state, ContractRunState::Done); let result = status.result.expect("续跑完成应返回安全摘要"); assert_eq!(result["passed"], 3);
        assert_eq!(result["total"], 3); assert_eq!( env.replay.call_count(), 18, "媒体状态+媒体上报+两次任务卡刷新(各 7 页)+两次完成上报" );
        let doc_job = job_call(&env, "/ananas/job/document"); assert_eq!(query(&doc_job, "jobid"), DOC_JOB);
        assert_eq!(query(&doc_job, "jtoken"), DOC_JTOKEN); let read_job = job_call(&env, "/ananas/job/readv2");
        assert_eq!(query(&read_job, "jobid"), READ_CARD_JOB); assert_eq!(query(&read_job, "jtoken"), READ_JTOKEN);
        let run = env.open_store().run(&run_id).unwrap().unwrap(); assert_eq!(run.state, RunState::Done);
        let checkpoint: Value = serde_json::from_str(&run.checkpoint).unwrap(); assert!(checkpoint.get("blocked").is_none());
        assert_eq!(checkpoint["current"], 3); let points = checkpoint["task_points"].as_array().unwrap();
        assert!(points.iter().all(|point| point["status"] == "passed")); assert_eq!(points[0].get("jtoken"), None);
        assert_eq!(points[1]["jtoken"], DOC_JTOKEN); assert_eq!(points[2]["jtoken"], READ_JTOKEN);
        assert!( points .iter() .all(|point| point.get("jtoken").and_then(Value::as_str) != Some("")), "checkpoint 不得持久化空串 jtoken" );
    );
}

#[tokio::test]
async fn unknown_task_kind_blocks_without_failing_course() {
    let env = Env::new("unknown-blocked");
    let profile = env.create_profile("13800002071", 1_760_000_000);
    push_course_and_chapter(&env);
    let unknown_card = r#"{"objectId":"eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee","jobid":"7003","job":true,"property":{"module":"live"}}"#;
    env.push_ok(&cards_html(unknown_card));
    let status: JobStatus = call_as(
        &env,
        profile.id,
        "study.start",
        json!({"course": "数据结构"}),
    )
    .await;
    assert_wait(&status, PauseKind::Manual);
    assert_eq!(status.result.as_ref().unwrap()["passed"], 0);
    assert_eq!(status.result.as_ref().unwrap()["blocked"], 1);
    assert_eq!(
        env.count("SELECT COUNT(*) FROM runs WHERE state='waiting' AND waiting_reason='manual'"),
        1
    );
    assert_eq!(
        env.count("SELECT COUNT(*) FROM runs WHERE state='failed'"),
        0
    );
    assert_eq!(env.count("SELECT COUNT(*) FROM write_intents"), 0);
}

#[tokio::test]
async fn quiz_materializes_question_set_without_sensitive_fields_or_signed_urls() {
    stmts!(
        let env = Env::new("quiz-materialize"); let profile = env.create_profile("13800002010", 1_760_000_000); push_course_and_chapter(&env);
        env.push_ok(&cards_html(&quiz_card(QUIZ_JOB))); env.push_ok(&quiz_choice_html());
        let out = call(&env, profile.id, "study.start", json!({"course": "数据结构"})).await;
        let started: StudyStartOutput = serde_json::from_value(out.clone()).unwrap();
        let StudyStartOutput::QuestionSet(set) = started else { panic!("首个停顿是 quiz 且无输入，应返回 xxt.question-set/v1"); };
        assert_eq!( xxt_core::contract::v2::QuestionSetVersion::AS_STR, "xxt.question-set/v1" );
        assert_eq!( set.schema_version, xxt_core::contract::v2::QuestionSetVersion );
        assert_eq!(set.task_point_key.as_deref(), Some("quiz:1001:5001")); assert_eq!(set.questions.len(), 1); let question = &set.questions[0];
        assert_eq!(question.qid, "501"); assert_eq!(question.raw_answer_type, 0);
        match &question.response { QuestionResponse::Choice { options } => { let keys: Vec<&str> = options.iter().map(|option| option.key.as_str()).collect();
        assert_eq!(keys, vec!["A", "B"]); } other => panic!("应是 Choice，实际 {other:?}"), } let serialized = serde_json::to_string(&out).unwrap();
        for forbidden in [ "cookie", "chaoxing.com", "http://", "https://", "100000001", "13800002010", "token-study", "objectid", "CLAZZ", ] { assert!( !serialized.contains(forbidden), "question-set 不应泄漏 {forbidden}：{serialized}" );
        } let pending = call(&env, profile.id, "study.pending", json!({})).await; let pending_value = pending.clone();
        let pending: StudyPending = serde_json::from_value(pending).unwrap(); assert!(pending_value["runs"][0]["blocked_reason"].is_null());
        assert_eq!( xxt_core::contract::v2::StudyPendingVersion::AS_STR, "xxt.study-pending/v1" );
        assert_eq!( pending.schema_version, xxt_core::contract::v2::StudyPendingVersion ); assert_eq!(pending.runs.len(), 1);
        let item = &pending.runs[0]; assert_eq!(item.task_point_key, "quiz:1001:5001"); assert!(item.claimable);
        assert_eq!(item.blocked_reason, None); assert_eq!(item.auto_attempts, 0); assert_eq!(item.auto_attempts_limit, 3);
        assert_eq!(item.events_cursor, pending.events_cursor); assert!(!pending_json_has_claim_token(&pending)); let store = env.open_store();
        let cursor = store.latest_event_seq(profile.id).unwrap(); assert_eq!(pending.events_cursor, cursor);
        let run = store .list_runs(profile.id, None) .unwrap() .into_iter() .next() .unwrap(); assert_eq!(run.state, RunState::Waiting);
        assert_eq!(run.waiting_reason, Some(WaitingReason::Answer)); let events = store .events_after(profile.id, 0, Some(&run.id), 50) .unwrap();
        assert_eq!(events.len(), 1); assert_eq!(events[0].event_type, "run.waiting");
        let payload: Value = serde_json::from_str(&events[0].payload).unwrap(); assert_eq!(payload["reason"], "answer");
        assert!(payload.get("cause").is_none() || payload["cause"].is_null());
    );
}

fn pending_json_has_claim_token(pending: &StudyPending) -> bool {
    let value = serde_json::to_value(pending).unwrap();
    value.to_string().contains("claim_token")
}

#[tokio::test]
async fn unsupported_quiz_blocks_claim_emits_event_once_and_answer_is_rejected() {
    stmts!(
        let env = Env::new("quiz-unsupported"); let profile = env.create_profile("13800002011", 1_760_000_000);
        let run_id = start_quiz_env(&env, profile.id, &unsupported_quiz_html()).await;
        let pending: StudyPending = call_as(&env, profile.id, "study.pending", json!({})).await; let item = &pending.runs[0];
        assert!(!item.claimable); assert_eq!(item.blocked_reason, Some(BlockedReason::Unsupported)); assert_eq!(item.auto_attempts, 0);
        let store = env.open_store(); let events = store .events_after(profile.id, 0, Some(&run_id), 50) .unwrap();
        let types: Vec<&str> = events .iter() .map(|event| event.event_type.as_str()) .collect();
        assert_eq!(types, vec!["run.waiting", "question.unsupported"]); let payload: Value = serde_json::from_str(&events[1].payload).unwrap();
        assert_eq!(payload["run_id"], run_id); assert_eq!(payload["task_point_key"], "quiz:1001:5001"); assert_eq!(payload["unsupported_count"], 1);
        assert_eq!(payload["raw_types"]["19"], 1); assert_eq!(payload["qids"], json!(["601"])); assert_eq!(payload["truncated"], false);
        let text = events[1].payload.clone();
        for forbidden in ["stem", "未取证", "options", "answer"] { assert!( !text.contains(forbidden), "事件不应包含 {forbidden}：{text}" ); }
        // 认领被策略跳过：无 claim、不附加新事件；重复调用同样不重复发事件。
        for _ in 0..2 { let claim: AgentClaim = call_as(&env, profile.id, "study.claim", json!({})).await; assert!(claim.claim.is_none());
        assert_eq!(claim.events_cursor, 2); } let events = store .events_after(profile.id, 0, Some(&run_id), 50) .unwrap();
        assert_eq!(events.len(), 2);
        let err = call_err( &env, profile.id, "study.answer", json!({"run": run_id, "answers": choice_answers()}), ) .await;
        assert_eq!(err.code(), ErrorCode::Unsupported); assert_eq!(err.http_status(), 422);
        assert_eq!(env.count("SELECT COUNT(*) FROM write_intents"), 0);
    );
}

#[tokio::test]
async fn listening_auto_default_blocks_claim_but_manual_answer_still_submits() {
    stmts!(
        let env = Env::new("quiz-listening-default"); let profile = env.create_profile("13800002012", 1_760_000_000);
        let run_id = start_quiz_env(&env, profile.id, &quiz_audio_html()).await;
        let pending: StudyPending = call_as(&env, profile.id, "study.pending", json!({})).await; let item = &pending.runs[0];
        assert!(!item.claimable); assert_eq!( item.blocked_reason, Some(BlockedReason::ListeningAutoDisabled) );
        let question = &item.question_set.questions[0];
        let audio = question .assets .iter() .find(|asset| asset.role == xxt_core::contract::v2::AssetRole::Audio) .expect("题集应带音频素材占位");
        assert_eq!(audio.id, "a1"); assert_eq!(audio.qid, "501"); let serialized = serde_json::to_string(&pending).unwrap();
        assert!(!serialized.contains(AUDIO_OBJECT)); assert!(!serialized.contains("chaoxing.com")); assert!(!serialized.contains("sample.mp3"));
        assert!(!serialized.contains("question.unsupported")); let claim: AgentClaim = call_as(&env, profile.id, "study.claim", json!({})).await;
        assert!(claim.claim.is_none()); let store = env.open_store();
        let types: Vec<String> = store .events_after(profile.id, 0, Some(&run_id), 50) .unwrap() .into_iter() .map(|event| event.event_type) .collect();
        assert_eq!( types, vec!["run.waiting"], "listening block 不发 question.unsupported" );
        // 人工 answer 仍可用：DOWORK、validate、submit、cards 回查。
        env.push_ok(&quiz_audio_html()); env.push_ok(r#"{"status":3}"#); env.push_ok(r#"{"status":true}"#);
        env.push_ok(&cards_html( r#"{"jobid":"5001","isPassed":true,"property":{"module":"work"}}"#, ));
        let status: JobStatus = call_as( &env, profile.id, "study.answer", json!({"run": run_id, "answers": choice_answers()}), ) .await;
        assert_eq!(status.state, ContractRunState::Done); assert_eq!(status.result.as_ref().unwrap()["passed"], 1); let calls = env.replay.calls();
        assert_eq!( calls .iter() .filter(|call| call.url.contains("addStudentWorkNewWeb")) .count(), 1 );
    );
}

#[tokio::test]
async fn listening_auto_enabled_makes_audio_quiz_claimable() {
    let mut config = Config::default();
    config.study.listening_auto = true;
    let env = Env::with_config("quiz-listening-enabled", config);
    let profile = env.create_profile("13800002013", 1_760_000_000);
    let _run_id = start_quiz_env(&env, profile.id, &quiz_audio_html()).await;
    let pending: StudyPending = call_as(&env, profile.id, "study.pending", json!({})).await;
    assert!(pending.runs[0].claimable);
    assert_eq!(pending.runs[0].blocked_reason, None);
    let claim: AgentClaim = call_as(&env, profile.id, "study.claim", json!({})).await;
    assert!(claim.claim.is_some());
}

#[tokio::test]
async fn listening_19_default_blocks_claim_but_manual_answer_submits_encoded_children() {
    stmts!(
        let env = Env::new("quiz-listening-19-default"); let profile = env.create_profile("13800002015", 1_760_000_000);
        let run_id = start_quiz_env(&env, profile.id, &quiz_listening_19_html()).await;
        let pending: StudyPending = call_as(&env, profile.id, "study.pending", json!({})).await; let item = &pending.runs[0];
        assert!(!item.claimable); assert_eq!( item.blocked_reason, Some(BlockedReason::ListeningAutoDisabled) );
        let question = &item.question_set.questions[0]; assert_eq!(question.qid, "501"); assert_eq!(question.raw_answer_type, 19);
        assert!(!question.is_unsupported()); assert!(matches!( question.response, xxt_core::contract::v2::QuestionResponse::Composite {} ));
        assert_eq!(question.children.len(), 3);
        assert_eq!( question .children .iter() .map(|child| child.raw_answer_type) .collect::<Vec<_>>(), vec![0, 1, 3] );
        let audio = question .assets .iter() .find(|asset| asset.role == xxt_core::contract::v2::AssetRole::Audio) .expect("题集应带音频素材占位");
        assert_eq!(audio.qid, "501"); let serialized = serde_json::to_string(&pending).unwrap();
        assert!(!serialized.contains("dddddddddddddddddddddddddddddddd")); assert!(!serialized.contains("sample.mp3"));
        assert!(!question.stem.contains("alpha")); assert!(!question.stem.contains("red"));
        let claim: AgentClaim = call_as(&env, profile.id, "study.claim", json!({})).await; assert!(claim.claim.is_none());
        let store = env.open_store();
        let types: Vec<String> = store .events_after(profile.id, 0, Some(&run_id), 50) .unwrap() .into_iter() .map(|event| event.event_type) .collect();
        assert_eq!(types, vec!["run.waiting"]); env.push_ok(&quiz_listening_19_html()); env.push_ok(r#"{"status":3}"#);
        env.push_ok(r#"{"status":true}"#); env.push_ok(&cards_html( r#"{"jobid":"5001","isPassed":true,"property":{"module":"work"}}"#, ));
        let status: JobStatus = call_as( &env, profile.id, "study.answer", json!({"run": run_id, "answers": listening_19_answers()}), ) .await;
        assert_eq!(status.state, ContractRunState::Done); assert_eq!(status.result.as_ref().unwrap()["passed"], 1); let calls = env.replay.calls();
        let post = calls .iter() .find(|call| matches!(call.method, Method::Post)) .expect("应发出一次提交 POST");
        let encoded = r#"[{"11111111-1111-4111-8111-111111111111":{"type":0,"answer":"B"},"22222222-2222-4222-8222-222222222222":{"type":1,"answer":"AB"},"33333333-3333-4333-8333-333333333333":{"type":3,"answer":false}}]"#;
        assert!( post.form .iter() .any(|(name, value)| name == "answer501" && value == encoded), "表单答案编码不符：{:?}", post.form );
        assert!(post .form .iter() .any(|(name, value)| name == "answertype501" && value == "19"));
        assert_eq!( calls .iter() .filter(|call| call.url.contains("addStudentWorkNewWeb")) .count(), 1 );
    );
}

#[tokio::test]
async fn listening_19_auto_enabled_claim_and_answer_complete_with_token() {
    stmts!(
        let mut config = Config::default(); config.study.listening_auto = true; let env = Env::with_config("quiz-listening-19-auto", config);
        let profile = env.create_profile("13800002016", 1_760_000_000);
        let run_id = start_quiz_env(&env, profile.id, &quiz_listening_19_html()).await;
        let pending: StudyPending = call_as(&env, profile.id, "study.pending", json!({})).await; assert!(pending.runs[0].claimable);
        assert_eq!(pending.runs[0].blocked_reason, None);
        let claim: AgentClaim = call_as(&env, profile.id, "study.claim", json!({"run": run_id, "lease": 600})).await;
        let token = claim.claim.unwrap().claim_token; env.push_ok(&quiz_listening_19_html()); env.push_ok(r#"{"status":3}"#);
        env.push_ok(r#"{"status":true}"#); env.push_ok(&cards_html( r#"{"jobid":"5001","isPassed":true,"property":{"module":"work"}}"#, ));
        let status: JobStatus = call_as( &env, profile.id, "study.answer", json!({ "run": run_id, "answers": listening_19_answers(), "claim_token": token }), ) .await;
        assert_eq!(status.state, ContractRunState::Done); assert_eq!(status.result.as_ref().unwrap()["passed"], 1); let calls = env.replay.calls();
        let post = calls .iter() .find(|call| matches!(call.method, Method::Post)) .expect("应发出一次提交 POST");
        assert!(post.form.iter().any(|(name, value)| { name == "answer501" && value == r#"[{"11111111-1111-4111-8111-111111111111":{"type":0,"answer":"B"},"22222222-2222-4222-8222-222222222222":{"type":1,"answer":"AB"},"33333333-3333-4333-8333-333333333333":{"type":3,"answer":false}}]"# }));
    );
}

#[tokio::test]
async fn listening_19_invalid_child_blocks_claim_emits_event_once_and_rejects_answer() {
    stmts!(
        let html = quiz_listening_19_html().replace( "itemId=\"33333333-3333-4333-8333-333333333333\" qtype=\"3\"", "itemId=\"33333333-3333-4333-8333-333333333333\" qtype=\"99\"", );
        assert_ne!(html, quiz_listening_19_html()); let env = Env::new("quiz-listening-19-invalid-child");
        let profile = env.create_profile("13800002017", 1_760_000_000); let run_id = start_quiz_env(&env, profile.id, &html).await;
        let pending: StudyPending = call_as(&env, profile.id, "study.pending", json!({})).await; let item = &pending.runs[0];
        assert!(!item.claimable); assert_eq!(item.blocked_reason, Some(BlockedReason::Unsupported)); let parent = &item.question_set.questions[0];
        assert_eq!(parent.raw_answer_type, 19); assert!(parent.is_unsupported()); assert_eq!(parent.children.len(), 3);
        assert_eq!(parent.children[2].raw_answer_type, 99); assert!(parent.children[2].is_unsupported()); let store = env.open_store();
        let events = store .events_after(profile.id, 0, Some(&run_id), 50) .unwrap();
        let types: Vec<&str> = events .iter() .map(|event| event.event_type.as_str()) .collect();
        assert_eq!(types, vec!["run.waiting", "question.unsupported"]); let payload: Value = serde_json::from_str(&events[1].payload).unwrap();
        assert_eq!(payload["unsupported_count"], 1); assert_eq!(payload["raw_types"]["19"], 1); assert_eq!(payload["qids"], json!(["501"]));
        for _ in 0..2 { let claim: AgentClaim = call_as(&env, profile.id, "study.claim", json!({})).await; assert!(claim.claim.is_none());
        } let events = store .events_after(profile.id, 0, Some(&run_id), 50) .unwrap(); assert_eq!(events.len(), 2);
        let err = call_err( &env, profile.id, "study.answer", json!({"run": run_id, "answers": listening_19_answers()}), ) .await;
        assert_eq!(err.code(), ErrorCode::Unsupported); assert_eq!(err.http_status(), 422);
        assert_eq!(env.count("SELECT COUNT(*) FROM write_intents"), 0);
    );
}

#[tokio::test]
async fn study_files_materializes_cas_and_never_leaks_objectid_or_signed_url() {
    stmts!(
        let env = Env::new("files"); let profile = env.create_profile("13800002014", 1_760_000_000);
        let run_id = start_quiz_env(&env, profile.id, &quiz_audio_html()).await; let bytes = b"ID3-fake-mp3-bytes-for-study-files".to_vec();
        env.push_ok(r#"{"http":"https://pan-yz.chaoxingcdn.com/media/sample.mp3?sig=secret-sig"}"#);
        env.push_binary(bytes.clone(), Some("attachment; filename=\"sample.mp3\""));
        let out = call(&env, profile.id, "study.files", json!({"run": run_id})).await;
        let manifest: AssetManifest = serde_json::from_value(out.clone()).unwrap();
        assert_eq!( xxt_core::contract::v2::AssetManifestVersion::AS_STR, "xxt.asset-manifest/v1" );
        assert_eq!( manifest.schema_version, xxt_core::contract::v2::AssetManifestVersion ); assert_eq!(manifest.stats.requested, 1);
        assert_eq!(manifest.stats.materialized, 1); assert_eq!(manifest.stats.failed, 0); assert_eq!(manifest.stats.bytes, bytes.len() as u64);
        let asset = &manifest.assets[0]; assert_eq!(asset.id, "a1"); assert_eq!(asset.qid.as_deref(), Some("501"));
        assert_eq!(asset.role, xxt_core::contract::v2::AssetRole::Audio);
        assert_eq!( asset.source, xxt_core::contract::v2::ManifestSource::ObjectId );
        assert_eq!( asset.status, xxt_core::contract::v2::AssetStatus::Materialized );
        assert_eq!(asset.sha256.as_deref(), Some(sha256_hex(&bytes).as_str())); let path = asset.path.as_deref().expect("应落 CAS 路径");
        assert!(std::path::Path::new(path).exists()); assert_eq!(std::fs::read(path).unwrap(), bytes);
        let serialized = serde_json::to_string(&out).unwrap();
        for forbidden in [ AUDIO_OBJECT, "http://", "https://", "sig=secret-sig", "chaoxingcdn", "pan-yz", ] { assert!( !serialized.contains(forbidden), "asset-manifest 不应泄漏 {forbidden}：{serialized}" );
        }
        // 题目集只入 CAS，checkpoint 只留 sha256/摘要；CAS 里的题目集 JSON 不含 objectid。
        let run = env.open_store().run(&run_id).unwrap().unwrap(); let checkpoint: Value = serde_json::from_str(&run.checkpoint).unwrap();
        assert!(checkpoint["quiz"].get("question_set").is_none());
        assert!(checkpoint["quiz"]["question_set_sha256"] .as_str() .is_some_and(|sha| !sha.is_empty()));
        assert!(checkpoint["quiz"]["question_set_digest"] .as_str() .is_some_and(|digest| !digest.is_empty()));
        let state = StudyState::decode(&run.checkpoint).unwrap(); let cas = Cas::new(TempRoot::new());
        let set = state .quiz .as_ref() .unwrap() .question_set(&cas, profile.id) .unwrap(); let qs_text = serde_json::to_string(&set).unwrap();
        assert!(!qs_text.contains(AUDIO_OBJECT)); assert!(!qs_text.contains("chaoxing")); assert!(!qs_text.contains("http"));
    );
}

#[tokio::test]
async fn quiz_question_set_stored_in_cas_and_legacy_checkpoint_migrates_on_claim() {
    stmts!(
        let env = Env::new("quiz-cas-checkpoint"); let profile = env.create_profile("13800002099", 1_760_000_000);
        let run_id = start_quiz_env(&env, profile.id, &quiz_choice_html()).await;
        // 新 checkpoint 只在 CAS 存题干/选项，DB 里不出现题干或选项文本。
        let store = env.open_store(); let run = store.run(&run_id).unwrap().unwrap();
        let checkpoint: Value = serde_json::from_str(&run.checkpoint).unwrap(); assert!(checkpoint["quiz"].get("question_set").is_none());
        let sha256 = checkpoint["quiz"]["question_set_sha256"] .as_str() .expect("应记录题目集 CAS sha256") .to_string(); assert!(!sha256.is_empty());
        assert!(checkpoint["quiz"]["question_set_digest"] .as_str() .is_some_and(|digest| !digest.is_empty()));
        assert!(!run.checkpoint.contains("测试题干")); assert!(!run.checkpoint.contains("甲")); assert!(!env.scan_db_for("测试题干"), "题干不得落库");
        assert!(!env.scan_db_for("甲"), "选项文本不得落库"); let cas = Cas::new(TempRoot::new()); let blob = cas.verify(Some(profile.id), &sha256).unwrap();
        let set_text = String::from_utf8(std::fs::read(&blob.path).unwrap()).unwrap(); assert!(set_text.contains("测试题干"));
        // 构造旧版明文 checkpoint：解码可读，但 encode 拒绝重新写出。
        let mut legacy = checkpoint; let quiz_obj = legacy["quiz"].as_object_mut().unwrap(); quiz_obj.remove("question_set_sha256");
        quiz_obj.remove("question_set_digest"); quiz_obj.insert("question_set".to_string(), Value::String(set_text));
        let legacy_text = serde_json::to_string(&legacy).unwrap(); let decoded = StudyState::decode(&legacy_text).unwrap();
        assert!(decoded.encode().is_err(), "未迁移旧明文不得重新写回"); { let conn = rusqlite::Connection::open(&env.db_path).unwrap();
        conn.execute( "UPDATE runs SET checkpoint=?1 WHERE id=?2", rusqlite::params![legacy_text, run_id], ) .unwrap();
        } assert!(env.scan_db_for("测试题干"));
        // 只读 pending 可从旧 checkpoint 兼容解码出题目集。
        let pending: StudyPending = call_as(&env, profile.id, "study.pending", json!({})).await;
        assert_eq!(pending.runs[0].question_set.questions[0].qid, "501");
        // claim 将旧明文迁入 CAS 并重写 checkpoint，DB 不再保留题干/选项。
        let claimed: AgentClaim = call_as(&env, profile.id, "study.claim", json!({"run": run_id, "lease": 60})).await;
        let claim = claimed.claim.expect("应认领成功"); assert_eq!(claim.question_set.questions[0].qid, "501");
        let run = env.open_store().run(&run_id).unwrap().unwrap(); let checkpoint: Value = serde_json::from_str(&run.checkpoint).unwrap();
        assert!(checkpoint["quiz"].get("question_set").is_none()); let migrated_sha = checkpoint["quiz"]["question_set_sha256"].as_str().unwrap();
        assert!(!migrated_sha.is_empty()); assert!(!run.checkpoint.contains("测试题干")); assert!(!run.checkpoint.contains("甲"));
        assert!(!env.scan_db_for("测试题干")); assert!(!env.scan_db_for("甲")); let state = StudyState::decode(&run.checkpoint).unwrap();
        let set = state .quiz .as_ref() .unwrap() .question_set(&cas, profile.id) .unwrap(); assert_eq!(set.questions[0].qid, "501");
    );
}

fn install_legacy_checkpoint(env: &Env, profile_id: i64, run_id: &str) -> (String, String) {
    let run = env.open_store().run(run_id).unwrap().unwrap();
    let checkpoint: Value = serde_json::from_str(&run.checkpoint).unwrap();
    let sha = checkpoint["quiz"]["question_set_sha256"]
        .as_str()
        .expect("应记录题目集 CAS sha256")
        .to_string();
    let digest = checkpoint["quiz"]["question_set_digest"]
        .as_str()
        .expect("应记录题目集摘要")
        .to_string();
    let cas = Cas::new(TempRoot::new());
    let blob = cas.verify(Some(profile_id), &sha).unwrap();
    let set_text = String::from_utf8(std::fs::read(&blob.path).unwrap()).unwrap();
    let mut legacy = checkpoint;
    let quiz_obj = legacy["quiz"].as_object_mut().unwrap();
    quiz_obj.remove("question_set_sha256");
    quiz_obj.remove("question_set_digest");
    quiz_obj.insert("question_set".to_string(), Value::String(set_text));
    let legacy_text = serde_json::to_string(&legacy).unwrap();
    let conn = rusqlite::Connection::open(&env.db_path).unwrap();
    conn.execute(
        "UPDATE runs SET checkpoint=?1 WHERE id=?2",
        rusqlite::params![legacy_text, run_id],
    )
    .unwrap();
    (sha, digest)
}

fn assert_migrated_checkpoint(
    env: &Env,
    profile_id: i64,
    run_id: &str,
    sha: &str,
    digest: &str,
    forbidden: &[&str],
) {
    let run = env.open_store().run(run_id).unwrap().unwrap();
    let checkpoint: Value = serde_json::from_str(&run.checkpoint).unwrap();
    assert!(checkpoint["quiz"].get("question_set").is_none());
    assert_eq!(checkpoint["quiz"]["question_set_sha256"], sha);
    assert_eq!(checkpoint["quiz"]["question_set_digest"], digest);
    for needle in forbidden {
        assert!(
            !run.checkpoint.contains(needle),
            "checkpoint 仍残留 {needle}"
        );
        assert!(!env.scan_db_for(needle), "DB 仍残留 {needle}");
    }
    let state = StudyState::decode(&run.checkpoint).unwrap();
    let cas = Cas::new(TempRoot::new());
    let set = state
        .quiz
        .as_ref()
        .unwrap()
        .question_set(&cas, profile_id)
        .unwrap();
    assert!(!set.questions.is_empty());
}

fn quiz_expanded_types_html() -> String {
    quiz_form_html(
        r#"<input type="hidden" id="answertype501" name="answertype501" value="5" />
<input type="hidden" id="answer501" name="answer501" value="" />
<input type="hidden" id="answertype502" name="answertype502" value="10" />
<input type="hidden" id="answer502" name="answer502" value="" />
<input type="hidden" id="tiankongsize502" name="tiankongsize502" value="2" />
<input type="hidden" id="answertype503" name="answertype503" value="14" />
<input type="hidden" id="answer503" name="answer503" value="" />"#,
        r#"<h2 class="mark_title">扩展题型章节测验</h2>
<div class="questionLi" id="question501" typeName="简答题">
<h3 class="mark_name"><p>短文本题</p></h3>
<textarea name="answerEditor5011"></textarea>
</div>
<div class="questionLi" id="question502" typeName="其它题">
<h3 class="mark_name"><p>双空题</p></h3>
<input type="text" name="answerEditor5021" value="" />
<input type="text" name="answerEditor5022" value="" />
</div>
<div class="questionLi" id="question503" typeName="组合题">
<h3 class="mark_name"><p>组合十四</p></h3>
<div class="reading_answer" itemId="aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa" qtype="0">
<div class="reader_answer_tit"><p>单选子题</p></div>
<div class="answer"><span class="num_option" data="A">A</span><div class="answer_p"><p>甲</p></div></div>
</div>
<div class="reading_answer" itemId="bbbbbbbb-bbbb-4bbb-8bbb-bbbbbbbbbbbb" qtype="1">
<div class="reader_answer_tit"><p>多选子题</p></div>
<ul class="mark_letter"><li>A. <p>甲</p></li><li>B. <p>乙</p></li></ul>
</div>
<div class="reading_answer" itemId="cccccccc-cccc-4ccc-8ccc-cccccccccccc" qtype="2">
<div class="reader_answer_tit"><p>填空子题</p></div>
<input type="hidden" id="blankNumcccccccc-cccc-4ccc-8ccc-cccccccccccc" value="2" />
<input type="text" name="answerEditorcccccccc-cccc-4ccc-8ccc-cccccccccccc1" value="" />
<input type="text" name="answerEditorcccccccc-cccc-4ccc-8ccc-cccccccccccc2" value="" />
</div>
<div class="reading_answer" itemId="dddddddd-dddd-4ddd-8ddd-dddddddddddd" qtype="4">
<div class="reader_answer_tit"><p>文本子题</p></div>
</div>
</div>"#,
    )
}

#[tokio::test]
async fn study_claim_schema_matches_expanded_text_multi_blank_and_composite_types() {
    stmts!(
        let env = Env::new("quiz-expanded-types-claim"); let profile = env.create_profile("13800002040", 1_760_000_000);
        let run_id = start_quiz_env(&env, profile.id, &quiz_expanded_types_html()).await;
        let claim: AgentClaim = call_as(&env, profile.id, "study.claim", json!({"run": run_id, "lease": 600})).await;
        let claim = claim.claim.expect("扩展题型应可认领");
        let by_qid = |qid: &str| { claim .question_set .questions .iter() .find(|question| question.qid == qid) .unwrap_or_else(|| panic!("缺少题目 {qid}")) };
        assert_eq!(by_qid("501").raw_answer_type, 5);
        assert!(matches!( by_qid("501").response, QuestionResponse::Text { mode: xxt_core::contract::v2::TextMode::Short } ));
        assert_eq!(by_qid("502").raw_answer_type, 10);
        assert!(matches!( &by_qid("502").response, QuestionResponse::FillBlank { blanks } if blanks.iter().map(|slot| slot.index).collect::<Vec<_>>() == [1, 2] ));
        assert_eq!(by_qid("503").raw_answer_type, 14); assert_eq!(by_qid("503").children.len(), 4);
        assert!(claim .question_set .questions .iter() .all(|question| !question.is_unsupported()));
        let answers = json!({ "schema_version": "xxt.answer-set/v1", "answers": [ {"qid": "501", "text": {"text": "短答"}}, {"qid": "502", "fill_blank": {"blanks": [ {"index": 1, "text": "甲"}, {"index": 2, "text": "乙"} ]}}, {"qid": "503", "composite": {"answers": { "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa": "A", "bbbbbbbb-bbbb-4bbb-8bbb-bbbbbbbbbbbb": ["A"], "cccccccc-cccc-4ccc-8ccc-cccccccccccc": {"blanks": [ {"index": 1, "text": "子甲"}, {"index": 2, "text": "子乙"} ]}, "dddddddd-dddd-4ddd-8ddd-dddddddddddd": {"text": "子说明"} }}} ] });
        let validator = jsonschema::validator_for(&claim.answer_schema).expect("claim schema 应合法");
        assert!( validator.is_valid(&answers), "claim answer_schema 应接受启用题型的合法答案" );
        assert!(!validator.is_valid(&json!({ "schema_version": "xxt.answer-set/v1", "answers": [{"qid": "502", "fill_blank": {"blanks": [{"index": 1, "text": "甲"}]}}] })));
    );
}

#[tokio::test]
async fn legacy_checkpoint_migrates_when_claim_skips_or_sees_valid_lease() {
    stmts!(for (tag, phone, page, scan, forbidden, valid_lease) in [
        (
            "legacy-unsupported",
            "13800002091",
            unsupported_quiz_html(),
            "未取证听力复合题",
            &["未取证听力复合题"][..],
            false,
        ),
        (
            "legacy-listening-blocked",
            "13800002092",
            quiz_audio_html(),
            "听音选择",
            &["听音选择", "alpha", "beta"][..],
            false,
        ),
        (
            "legacy-valid-lease",
            "13800002098",
            quiz_choice_html(),
            "测试题干",
            &["测试题干", "甲"][..],
            true,
        ),
    ] {
        let env = Env::new(tag);
        let profile = env.create_profile(phone, 1_760_000_000);
        let run_id = start_quiz_env(&env, profile.id, &page).await;
        if valid_lease {
            let first: AgentClaim = call_as(
                &env,
                profile.id,
                "study.claim",
                json!({"run": run_id, "lease": 60}),
            )
            .await;
            assert!(first.claim.is_some());
        }
        let (sha, digest) = install_legacy_checkpoint(&env, profile.id, &run_id);
        assert!(env.scan_db_for(scan));
        let before = env.open_store().run(&run_id).unwrap().unwrap();
        if valid_lease {
            assert!(before.lease_owner.is_some());
            assert!(
                before
                    .lease_until
                    .is_some_and(|until| until > 1_760_000_000)
            );
        }
        let claim_args = if valid_lease {
            json!({"run": run_id})
        } else {
            json!({"run": run_id, "lease": 60})
        };
        let claim: AgentClaim = call_as(&env, profile.id, "study.claim", claim_args).await;
        assert!(claim.claim.is_none());
        let after = env.open_store().run(&run_id).unwrap().unwrap();
        assert_eq!(after.state, before.state);
        assert_eq!(after.waiting_reason, before.waiting_reason);
        assert_eq!(after.lease_owner, before.lease_owner);
        assert_eq!(after.lease_until, before.lease_until);
        assert_migrated_checkpoint(&env, profile.id, &run_id, &sha, &digest, forbidden);
    });
}

#[tokio::test]
async fn legacy_checkpoint_migrates_when_reconcile_has_no_verdict() {
    stmts!(
        let env = Env::new("legacy-reconcile-indeterminate"); let profile = env.create_profile("13800002093", 1_760_000_000);
        let run_id = start_quiz_env(&env, profile.id, &quiz_choice_html()).await; env.push_ok(&quiz_choice_html()); env.push_ok(r#"{"status":3}"#);
        env.push_ok("oops not json");
        let failed: JobStatus = call_as( &env, profile.id, "study.answer", json!({"run": run_id, "answers": choice_answers()}), ) .await;
        assert_failed(&failed); let (sha, digest) = install_legacy_checkpoint(&env, profile.id, &run_id); assert!(env.scan_db_for("测试题干"));
        check_cards(&env, r#"{"jobid":"5001","property":{"module":"work"}}"#); let mut ctx = env.context(1_760_000_010);
        let still = resume_study_run(&mut ctx, profile.id, &run_id) .await .unwrap(); assert_failed(&still);
        let events = env .open_store() .events_after(profile.id, 0, Some(&run_id), 50) .unwrap(); assert_eq!(events.len(), 2);
        assert_eq!(events.last().unwrap().event_type, "run.failed"); assert_eq!(intent_row(&env).0, "unknown");
        assert_migrated_checkpoint( &env, profile.id, &run_id, &sha, &digest, &["测试题干", "甲"], );
    );
}

#[tokio::test]
async fn legacy_checkpoint_migrates_when_claim_reports_exhausted_once() {
    stmts!(for (already_notified, tag, phone) in [
        (false, "legacy-exhausted-first", "13800002094"),
        (true, "legacy-exhausted-notified", "13800002095"),
    ] {
        let mut config = Config::default();
        config.agent.max_attempts = 1;
        let env = Env::with_config(tag, config);
        let profile = env.create_profile(phone, 1_760_000_000);
        let run_id = start_quiz_env(&env, profile.id, &quiz_choice_html()).await;
        let claimed: AgentClaim = call_as(
            &env,
            profile.id,
            "study.claim",
            json!({"run": run_id, "lease": 60}),
        )
        .await;
        let claim = claimed.claim.unwrap();
        let token = claim.claim_token;
        assert_eq!(claim.auto_attempts, 1);
        call(
            &env,
            profile.id,
            "study.claim",
            json!({"run": run_id, "release": token}),
        )
        .await;
        let prior_cursor = if already_notified {
            let noted: AgentClaim =
                call_as(&env, profile.id, "study.claim", json!({"run": run_id})).await;
            assert!(noted.claim.is_none());
            Some(noted.events_cursor)
        } else {
            None
        };
        let (sha, digest) = install_legacy_checkpoint(&env, profile.id, &run_id);
        assert!(env.scan_db_for("测试题干"));
        let before = env.open_store().run(&run_id).unwrap().unwrap();
        assert_eq!(before.state, RunState::Waiting);
        assert_eq!(before.waiting_reason, Some(WaitingReason::Answer));
        let events_before = env
            .open_store()
            .events_after(profile.id, 0, Some(&run_id), 50)
            .unwrap();
        let exhausted: AgentClaim =
            call_as(&env, profile.id, "study.claim", json!({"run": run_id})).await;
        assert!(exhausted.claim.is_none());
        if let Some(cursor) = prior_cursor {
            assert_eq!(exhausted.events_cursor, cursor);
        }
        let after = env.open_store().run(&run_id).unwrap().unwrap();
        assert_eq!(after.state, before.state);
        assert_eq!(after.waiting_reason, before.waiting_reason);
        assert_eq!(after.lease_owner, None);
        assert_eq!(after.lease_until, None);
        let quiz = StudyState::decode(&after.checkpoint).unwrap().quiz.unwrap();
        assert!(quiz.exhausted_notified);
        assert_eq!(quiz.auto_attempts, 1);
        assert_eq!(quiz.auto_attempts_limit, Some(1));
        let events = env
            .open_store()
            .events_after(profile.id, 0, Some(&run_id), 50)
            .unwrap();
        if already_notified {
            assert_eq!(events.len(), events_before.len());
        } else {
            assert_eq!(events.len(), events_before.len() + 1);
            assert_eq!(events.last().unwrap().event_type, "study.claim_exhausted");
            let payload: Value = serde_json::from_str(&events.last().unwrap().payload).unwrap();
            assert_eq!(payload["attempts"], 1);
            assert_eq!(payload["limit"], 1);
        }
        assert_eq!(
            events
                .iter()
                .filter(|e| e.event_type == "study.claim_exhausted")
                .count(),
            1
        );
        assert_migrated_checkpoint(
            &env,
            profile.id,
            &run_id,
            &sha,
            &digest,
            &["测试题干", "甲"],
        );
        let again: AgentClaim =
            call_as(&env, profile.id, "study.claim", json!({"run": run_id})).await;
        assert!(again.claim.is_none());
        assert_eq!(event_count(&env, profile.id, &run_id), events.len());
        let pending: StudyPending = call_as(&env, profile.id, "study.pending", json!({})).await;
        assert_eq!(
            pending.runs[0].blocked_reason,
            Some(BlockedReason::Exhausted)
        );
    });
}

#[tokio::test]
async fn claim_rejects_corrupt_cas_blob_or_digest_mismatch_without_rewriting_checkpoint() {
    stmts!(for (tag, phone, corrupt_blob) in [
        ("claim-cas-corrupt", "13800002096", true),
        ("claim-digest-mismatch", "13800002097", false),
    ] {
        let env = Env::new(tag);
        let profile = env.create_profile(phone, 1_760_000_000);
        let run_id = start_quiz_env(&env, profile.id, &quiz_choice_html()).await;
        let before = env.open_store().run(&run_id).unwrap().unwrap();
        let tampered = if corrupt_blob {
            let checkpoint: Value = serde_json::from_str(&before.checkpoint).unwrap();
            let sha = checkpoint["quiz"]["question_set_sha256"]
                .as_str()
                .unwrap()
                .to_string();
            let blob = Cas::new(TempRoot::new())
                .verify(Some(profile.id), &sha)
                .unwrap();
            std::fs::write(&blob.path, b"corrupted question set").unwrap();
            before.checkpoint.clone()
        } else {
            let mut checkpoint: Value = serde_json::from_str(&before.checkpoint).unwrap();
            checkpoint["quiz"]["question_set_digest"] = Value::String("0".repeat(64));
            let text = serde_json::to_string(&checkpoint).unwrap();
            rusqlite::Connection::open(&env.db_path)
                .unwrap()
                .execute(
                    "UPDATE runs SET checkpoint=?1 WHERE id=?2",
                    rusqlite::params![text, run_id],
                )
                .unwrap();
            text
        };
        let events_before = event_count(&env, profile.id, &run_id);
        let err = call_err(&env, profile.id, "study.claim", json!({"run": run_id})).await;
        assert_eq!(err.code(), ErrorCode::BlobCorrupt);
        let after = env.open_store().run(&run_id).unwrap().unwrap();
        assert_eq!(after.checkpoint, tampered);
        assert_eq!(after.state, RunState::Waiting);
        assert_eq!(after.waiting_reason, Some(WaitingReason::Answer));
        assert_eq!(after.lease_owner, None);
        assert_eq!(event_count(&env, profile.id, &run_id), events_before);
    });
}

#[tokio::test]
async fn claim_issues_random_token_once_and_release_and_bounds_are_enforced() {
    stmts!(
        let env = Env::new("claim-token"); let profile = env.create_profile("13800002020", 1_760_000_000);
        let run_id = start_quiz_env(&env, profile.id, &quiz_choice_html()).await; let now = 1_760_000_000;
        let pending: StudyPending = call_as(&env, profile.id, "study.pending", json!({})).await; assert!(pending.runs[0].claimable);
        let pending_text = serde_json::to_string(&pending).unwrap(); assert!(!pending_text.contains("claim_token"));
        for bad_lease in [59u32, 3601u32] { let err = call_err(&env, profile.id, "study.claim", json!({"run": run_id, "lease": bad_lease})).await;
        assert_eq!(err.code(), ErrorCode::InvalidArgs); } let err = call_err(&env, profile.id, "study.claim", json!({"release": "abc"})).await;
        assert_eq!(err.code(), ErrorCode::InvalidArgs); let claim = call(&env, profile.id, "study.claim", json!({"run": run_id, "lease": 120})).await;
        let claim_value = claim.clone(); assert_eq!(claim_value["schema_version"], "xxt.agent-claim/v1");
        let agent: AgentClaim = serde_json::from_value(claim).unwrap(); assert_eq!(agent.events_cursor, 1); let claim = agent.claim.expect("应认领成功");
        assert_eq!(claim.run, run_id); assert_eq!(claim.lease, 120); assert_eq!(claim.server_time, now); assert_eq!(claim.lease_until, now + 120);
        assert_eq!(claim.auto_attempts, 1); assert_eq!(claim.auto_attempts_limit, 3); assert!(claim.answer_schema.is_object());
        assert_eq!(claim.question_set.questions.len(), 1); assert_eq!(claim.claim_token.len(), 32);
        assert!(claim.claim_token.chars().all(|ch| ch.is_ascii_hexdigit())); assert!(!format!("{claim:?}").contains(&claim.claim_token));
        let store = env.open_store(); let run = store.run(&run_id).unwrap().unwrap();
        let expected_owner = format!("claim:{}", sha256_hex(claim.claim_token.as_bytes()));
        assert_eq!(run.lease_owner.as_deref(), Some(expected_owner.as_str())); assert_eq!(run.lease_until, Some(now + 120));
        assert_eq!(run.state, RunState::Waiting); assert!(!env.scan_db_for(&claim.claim_token), "库中不得存明文 token");
        assert_eq!(env.count("SELECT COUNT(*) FROM events"), 1);
        // 租约有效时 pending 不再可认领，第二次 claim 拿不到 lease。
        let pending: StudyPending = call_as(&env, profile.id, "study.pending", json!({})).await; assert!(!pending.runs[0].claimable);
        let second: AgentClaim = call_as(&env, profile.id, "study.claim", json!({"run": run_id})).await; assert!(second.claim.is_none());
        assert_eq!(second.events_cursor, 1);
        // release：token 错 → ClaimExpired；对 → 清租约，不改 auto_attempts。
        let err = call_err( &env, profile.id, "study.claim", json!({"run": run_id, "release": "00000000000000000000000000000000"}), ) .await;
        assert_eq!(err.code(), ErrorCode::ClaimExpired);
        let released: AgentClaim = call_as( &env, profile.id, "study.claim", json!({"run": run_id, "release": claim.claim_token}), ) .await;
        assert!(released.claim.is_none()); let run = store.run(&run_id).unwrap().unwrap(); assert_eq!(run.lease_owner, None);
        assert_eq!(run.lease_until, None); let checkpoint: Value = serde_json::from_str(&run.checkpoint).unwrap();
        assert_eq!(checkpoint["quiz"]["auto_attempts"], 1);
        // 默认 lease 来自 config（600）；认领次数递增到 2。
        let next: AgentClaim = call_at_as( &env, Some(profile.id), "study.claim", json!({"run": run_id}), now + 10, ) .await;
        let next = next.claim.expect("释放后应可再次认领"); assert_eq!(next.lease, 600); assert_eq!(next.lease_until, now + 610);
        assert_eq!(next.auto_attempts, 2); assert_ne!(next.claim_token, claim.claim_token);
        // 过期租约：旧 token 释放失败，新 claim 能重新认领且次数 +1。
        let err = call_at_err( &env, Some(profile.id), "study.claim", json!({"run": run_id, "release": next.claim_token}), now + 611, ) .await;
        assert_eq!(err.code(), ErrorCode::ClaimExpired);
        let reclaimed: AgentClaim = call_at_as( &env, Some(profile.id), "study.claim", json!({"run": run_id, "lease": 60}), now + 611, ) .await;
        let reclaimed = reclaimed .claim .expect("过期租约应可被下一次 claim 重新认领"); assert_eq!(reclaimed.auto_attempts, 3);
        assert_ne!(reclaimed.claim_token, next.claim_token);
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn concurrent_claims_only_one_wins() {
    stmts!(
        let env = Arc::new(Env::new("claim-race")); let profile = env.create_profile("13800002021", 1_760_000_000);
        let run_id = start_quiz_env(&env, profile.id, &quiz_choice_html()).await; let barrier = Arc::new(std::sync::Barrier::new(2));
        let mut handles = Vec::new(); for _ in 0..2 { let env = Arc::clone(&env); let barrier = Arc::clone(&barrier); let run_id = run_id.clone();
        handles.push(std::thread::spawn(move || { barrier.wait(); let runtime = tokio::runtime::Runtime::new().unwrap();
        runtime .block_on(invoke( &env, profile.id, "study.claim", json!({"run": run_id}), )) .unwrap() })); } let mut claimed = 0; let mut empty = 0;
        for handle in handles { let value: AgentClaim = serde_json::from_value(handle.join().unwrap()).unwrap();
        match value.claim { Some(claim) => { claimed += 1; assert_eq!(claim.auto_attempts, 1); } None => empty += 1, } } assert_eq!(claimed, 1);
        assert_eq!(empty, 1); let run = env.open_store().run(&run_id).unwrap().unwrap();
        assert!(run .lease_owner .as_deref() .is_some_and(|owner| owner.starts_with("claim:")));
        let checkpoint: Value = serde_json::from_str(&run.checkpoint).unwrap(); assert_eq!(checkpoint["quiz"]["auto_attempts"], 1);
    );
}

#[tokio::test]
async fn answer_rejects_held_and_expired_tokens_and_running_busy() {
    stmts!(
        let env = Env::new("answer-tokens"); let profile = env.create_profile("13800002022", 1_760_000_000);
        let run_id = start_quiz_env(&env, profile.id, &quiz_choice_html()).await;
        // 无有效认领时：缺 qid 的答案被 validate 拒绝，且不消耗认领。
        let err = call_err(&env, profile.id, "study.answer", json!({"run": run_id, "answers": {"schema_version": "xxt.answer-set/v1", "answers": [{"qid": "999", "choice": {"option_keys": ["A"]}}]}})).await;
        assert_eq!(err.code(), ErrorCode::ValidationFailed); assert_eq!(env.count("SELECT COUNT(*) FROM write_intents"), 0);
        assert!(env.open_store().run(&run_id).unwrap().unwrap().state == RunState::Waiting);
        let claim: AgentClaim = call_as(&env, profile.id, "study.claim", json!({"run": run_id, "lease": 60})).await;
        let token = claim.claim.unwrap().claim_token;
        // 有有效 claim 但不带 token → ClaimHeld。
        let err = call_err( &env, profile.id, "study.answer", json!({"run": run_id, "answers": choice_answers()}), ) .await;
        assert_eq!(err.code(), ErrorCode::ClaimHeld); assert_eq!(err.http_status(), 409);
        // 错误 token → ClaimExpired。
        let err = call_err(&env, profile.id, "study.answer", json!({"run": run_id, "answers": choice_answers(), "claim_token": "ffffffffffffffffffffffffffffffff"})).await;
        assert_eq!(err.code(), ErrorCode::ClaimExpired);
        // 正确 token + 错题型 → ValidationFailed，错误不回显答案。
        let err = call_err(&env, profile.id, "study.answer", json!({"run": run_id, "answers": {"schema_version": "xxt.answer-set/v1", "answers": [{"qid": "501", "text": {"text": "SECRET_WRONG_KIND"}}]}, "claim_token": token})).await;
        assert_eq!(err.code(), ErrorCode::ValidationFailed); assert!(!err.to_string().contains("SECRET_WRONG_KIND"));
        assert_eq!(env.count("SELECT COUNT(*) FROM write_intents"), 0);
        // 租约过期后旧 token → ClaimExpired；重新认领后旧 token 仍不可用。
        let expired_now = 1_760_000_061;
        let err = call_at_err( &env, Some(profile.id), "study.answer", json!({"run": run_id, "answers": choice_answers(), "claim_token": token}), expired_now, ) .await;
        assert_eq!(err.code(), ErrorCode::ClaimExpired); assert_eq!(env.count("SELECT COUNT(*) FROM write_intents"), 0);
        let reclaimed: AgentClaim = call_at_as( &env, Some(profile.id), "study.claim", json!({"run": run_id, "lease": 60}), expired_now, ) .await;
        assert_eq!(reclaimed.claim.as_ref().unwrap().auto_attempts, 2);
        let err = call_at_err( &env, Some(profile.id), "study.answer", json!({"run": run_id, "answers": choice_answers(), "claim_token": token}), expired_now, ) .await;
        assert_eq!(err.code(), ErrorCode::ClaimExpired);
        // 提交进行中的 run：有效租约 → RunBusy；租约过期 → Conflict 指向 run resume。
        let env2 = Env::new("answer-busy"); let profile2 = env2.create_profile("13800002023", 1_760_000_000);
        let run2 = start_quiz_env(&env2, profile2.id, &quiz_choice_html()).await; let now = 1_760_000_000;
        { let conn = rusqlite::Connection::open(&env2.db_path).unwrap();
        conn.execute( "UPDATE runs SET state='running', waiting_reason=NULL, lease_owner='worker:test', lease_until=?1 WHERE id=?2", rusqlite::params![now + 15, run2], ) .unwrap();
        } let err = invoke( &env2, profile2.id, "study.answer", json!({"run": run2, "answers": choice_answers()}), ) .await .unwrap_err();
        assert_eq!(err.code(), ErrorCode::RunBusy); assert_eq!(err.http_status(), 409);
        { let conn = rusqlite::Connection::open(&env2.db_path).unwrap();
        conn.execute( "UPDATE runs SET lease_until=?1 WHERE id=?2", rusqlite::params![now - 1, run2], ) .unwrap();
        } let err = invoke( &env2, profile2.id, "study.answer", json!({"run": run2, "answers": choice_answers()}), ) .await .unwrap_err();
        assert_eq!(err.code(), ErrorCode::Conflict); assert_eq!(err.http_status(), 409); let next = err.next().expect("应给出下一步");
        let next = serde_json::to_value(next).unwrap(); assert_eq!(next["kind"], "command");
        assert_eq!(next["command"], json!(["run", "resume", run2])); assert_eq!(env2.count("SELECT COUNT(*) FROM write_intents"), 0);
    );
}

#[tokio::test]
async fn answer_success_writes_intent_never_persists_answers_and_done_only_when_all_passed() {
    stmts!(
        let env = Env::new("answer-success"); let profile = env.create_profile("13800002030", 1_760_000_000);
        let run_id = start_quiz_env(&env, profile.id, &quiz_text_html()).await;
        let pending: StudyPending = call_as(&env, profile.id, "study.pending", json!({})).await;
        assert_eq!(pending.runs[0].question_set.questions[0].qid, "502"); assert_eq!(pending.runs[0].question_set.questions[0].raw_answer_type, 4);
        let claim: AgentClaim = call_as(&env, profile.id, "study.claim", json!({"run": run_id, "lease": 600})).await;
        let token = claim.claim.unwrap().claim_token; env.push_ok(&quiz_text_html()); env.push_ok(r#"{"status":3}"#);
        env.push_ok(r#"{"status":true}"#);
        // 提交后回查命中来源页，只发一页，不补空页尾巴。
        env.push(ok(&cards_html( r#"{"jobid":"5001","isPassed":true,"property":{"module":"work"}}"#, )));
        let status: JobStatus = call_as( &env, profile.id, "study.answer", json!({"run": run_id, "answers": text_answers(), "claim_token": token}), ) .await;
        assert_eq!(status.state, ContractRunState::Done); assert_eq!(status.result.as_ref().unwrap()["passed"], 1);
        assert_eq!(status.result.as_ref().unwrap()["total"], 1); assert_eq!(status.events_cursor, 2); let secret = "SECRET_ANSWER_VALUE_9f3a";
        let calls = env.replay.calls(); let post = calls .iter() .find(|call| matches!(call.method, Method::Post)) .expect("应发出一次提交 POST");
        assert!( post.form.iter().any(|(name, value)| { name == "answer502" && value == "<p>SECRET_ANSWER_VALUE_9f3a</p>" }), "提交表单应携带 HTML 包装后的文本答案" );
        assert!(!post.form.iter().any(|(_, value)| value == secret));
        assert_eq!( calls .iter() .filter(|call| call.url.contains("addStudentWorkNewWeb")) .count(), 1 ); let store = env.open_store();
        let run = store.run(&run_id).unwrap().unwrap(); assert_eq!(run.state, RunState::Done); assert!(!run.checkpoint.contains(secret));
        assert!(!run.checkpoint.contains("请简述本章要点")); assert!(!env.scan_db_for(secret), "答案字节不得落库"); assert!(!env.scan_db_for("请简述本章要点"), "题干不得落库");
        let events = store .events_after(profile.id, 0, Some(&run_id), 50) .unwrap();
        let types: Vec<&str> = events .iter() .map(|event| event.event_type.as_str()) .collect(); assert_eq!(types, vec!["run.waiting", "run.done"]);
        for event in &events { assert!(!event.payload.contains(secret)); } let conn = rusqlite::Connection::open(&env.db_path).unwrap();
        let (key, intent_state, digest, response_ref, step_key): ( String, String, String, String, String, ) = conn .query_row( "SELECT business_key, state, request_digest, response_ref, step_key FROM write_intents", [], |row| { Ok(( row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?, row.get(4)?, )) }, ) .unwrap();
        assert_eq!(key, "study:23456789:quiz:1001:5001:1"); assert_eq!(intent_state, "confirmed"); assert_eq!(response_ref, "recheck:cards_passed");
        assert_eq!(step_key, "quiz:quiz:1001:5001"); assert_eq!(digest.len(), 64);
        let answers_digest = sha256_hex(serde_json::to_string(&text_answers()).unwrap().as_bytes());
        let answer_set_digest = xxt_core::contract::v2::answer_set_digest( &serde_json::from_value::<xxt_core::contract::v2::AnswerSet>(text_answers()).unwrap(), );
        assert_ne!(digest, answers_digest); assert_ne!(digest, answer_set_digest);
        // 同 course 新 run：gen1 已 confirmed，提交被拒并指向 run resume，不重复写。
        env.push_ok(&one_course()); env.push_ok(&chapter_html(&["1001"])); env.push_ok(&cards_html(&quiz_card(QUIZ_JOB)));
        env.push_ok(&quiz_text_html()); let started: StudyStartOutput = call_as(&env, profile.id, "study.start", json!({"course": "数据结构"})).await;
        let StudyStartOutput::QuestionSet(set) = started else { panic!("新 run 的 quiz 应返回 question-set"); }; let new_run = set.run_id.clone().unwrap();
        assert_ne!(new_run, run_id);
        let submits_before = env .replay .calls() .iter() .filter(|call| call.url.contains("addStudentWorkNewWeb")) .count();
        let err = call_err( &env, profile.id, "study.answer", json!({"run": new_run, "answers": text_answers()}), ) .await;
        assert_eq!(err.code(), ErrorCode::Conflict); let next = serde_json::to_value(err.next().unwrap()).unwrap();
        assert_eq!(next["command"], json!(["run", "resume", new_run]));
        let submits_after = env .replay .calls() .iter() .filter(|call| call.url.contains("addStudentWorkNewWeb")) .count();
        assert_eq!(submits_before, submits_after, "跨 run 不应重复提交"); assert_eq!(env.count("SELECT COUNT(*) FROM write_intents"), 1);
    );
}

#[tokio::test]
async fn rejected_quiz_retries_with_next_generation_and_terminal_rejection_fails() {
    stmts!(
        let env = Env::new("quiz-rejected"); let profile = env.create_profile("13800002031", 1_760_000_000);
        let run_id = start_quiz_env(&env, profile.id, &quiz_choice_html()).await; env.push_ok(&quiz_choice_html()); env.push_ok(r#"{"status":3}"#);
        env.push_ok(r#"{"status":false,"msg":"答案错误"}"#);
        let rejected: JobStatus = call_as( &env, profile.id, "study.answer", json!({"run": run_id, "answers": choice_answers()}), ) .await;
        assert_eq!(rejected.state, ContractRunState::Waiting); assert_eq!(rejected.waiting_reason, Some(PauseKind::Answer));
        assert_eq!(rejected.result, None); let store = env.open_store(); let events = store .events_after(profile.id, 0, Some(&run_id), 50) .unwrap();
        assert_eq!(events.len(), 2); assert_eq!(events[1].event_type, "run.waiting");
        let payload: Value = serde_json::from_str(&events[1].payload).unwrap(); assert_eq!(payload["reason"], "answer");
        assert_eq!(payload["cause"], "rejected"); let conn = rusqlite::Connection::open(&env.db_path).unwrap();
        let (gen1_key, gen1_state, gen1_ref, gen1_digest): (String, String, String, String) = conn .query_row( "SELECT business_key, state, response_ref, request_digest FROM write_intents", [], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)), ) .unwrap();
        assert_eq!(gen1_key, "study:23456789:quiz:1001:5001:1"); assert_eq!(gen1_state, "failed"); assert_eq!(gen1_ref, "platform:submit_rejected");
        // 可重试：下一次人工提交走 gen2，成功后 gen2 confirmed。
        env.push_ok(&quiz_choice_html()); env.push_ok(r#"{"status":3}"#); env.push_ok(r#"{"status":true}"#);
        env.push_ok(&cards_html( r#"{"jobid":"5001","isPassed":true,"property":{"module":"work"}}"#, ));
        let done: JobStatus = call_as( &env, profile.id, "study.answer", json!({"run": run_id, "answers": choice_answers()}), ) .await;
        assert_eq!(done.state, ContractRunState::Done);
        let (gen2_key, gen2_state, gen2_digest): (String, String, String) = conn .query_row( "SELECT business_key, state, request_digest FROM write_intents WHERE business_key LIKE '%:2'", [], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)), ) .unwrap();
        assert_eq!(gen2_key, "study:23456789:quiz:1001:5001:2"); assert_eq!(gen2_state, "confirmed"); assert_ne!(gen1_digest, gen2_digest);
        // 终态拒绝（次数用完）：failed + intent=failed，不换 gen。
        let env2 = Env::new("quiz-terminal"); let profile2 = env2.create_profile("13800002032", 1_760_000_000);
        let run2 = start_quiz_env(&env2, profile2.id, &quiz_choice_html()).await; env2.push_ok(&quiz_choice_html()); env2.push_ok(r#"{"status":3}"#);
        env2.push_ok(r#"{"status":false,"msg":"提交次数已用完"}"#);
        let terminal = invoke( &env2, profile2.id, "study.answer", json!({"run": run2, "answers": choice_answers()}), ) .await .unwrap();
        let terminal: JobStatus = serde_json::from_value(terminal).unwrap(); assert_eq!(terminal.state, ContractRunState::Failed);
        let failed_events = env2 .open_store() .events_after(profile2.id, 0, Some(&run2), 50) .unwrap();
        let last: Value = serde_json::from_str(&failed_events.last().unwrap().payload).unwrap();
        assert_eq!(failed_events.last().unwrap().event_type, "run.failed"); assert_eq!(last["next"]["kind"], "fix");
        let conn2 = rusqlite::Connection::open(&env2.db_path).unwrap();
        let (state, response_ref): (String, String) = conn2 .query_row("SELECT state, response_ref FROM write_intents", [], |row| { Ok((row.get(0)?, row.get(1)?)) }) .unwrap();
        assert_eq!(state, "failed"); assert_eq!(response_ref, "submit:failed");
    );
}

#[tokio::test]
async fn captcha_and_unknown_submit_outcomes_never_replay_old_write() {
    stmts!(
        // 提交后 9010 → waiting(captcha)，intent=unknown，不重放、不回头取图。
        let env = Env::new("quiz-submit-captcha"); let profile = env.create_profile("13800002033", 1_760_000_000);
        let run_id = start_quiz_env(&env, profile.id, &quiz_choice_html()).await; pre_submit(&env, &quiz_choice_html());
        env.push(ReplayReply::Error(ProtoError::Captcha { endpoint: "mooc-ans/work/submit".to_string(), }));
        let status: JobStatus = call_as( &env, profile.id, "study.answer", json!({"run": run_id, "answers": choice_answers()}), ) .await;
        assert_wait(&status, PauseKind::Captcha); assert_intent(&env, "unknown", Some("submit:captcha")); assert_eq!(post_count(&env), 1);
        let err = call_err( &env, profile.id, "study.answer", json!({"run": run_id, "answers": choice_answers()}), ) .await;
        assert_eq!(err.code(), ErrorCode::Conflict); assert_eq!(post_count(&env), 1, "已有未知写意图不得重放"); no_captcha(&env);
        assert_eq!(binary_calls(&env), 0, "提交后 9010 不建 challenge 也不取图");
        // 提交前校验 req 验证码 → waiting(captcha)，不登记写意图，从未 POST。
        let env2 = Env::new("quiz-validate-captcha"); let profile2 = env2.create_profile("13800002034", 1_760_000_000);
        let run2 = start_quiz_env(&env2, profile2.id, &quiz_choice_html()).await; env2.push_ok(&quiz_choice_html()); env2.push_ok(r#"{"status":2}"#);
        env2.push_binary(antispider_png(), None);
        let status2: JobStatus = call_as( &env2, profile2.id, "study.answer", json!({"run": run2, "answers": choice_answers()}), ) .await;
        assert_wait(&status2, PauseKind::Captcha); assert_eq!(intent_count(&env2), 0); assert_eq!(post_count(&env2), 0);
        // 提交响应不可判读 → failed(WriteUnknown) + intent=unknown，只读回查后通过。
        let env3 = Env::new("quiz-submit-unknown"); let profile3 = env3.create_profile("13800002035", 1_760_000_000);
        let run3 = start_quiz_env(&env3, profile3.id, &quiz_choice_html()).await; pre_submit(&env3, &quiz_choice_html());
        env3.push_ok("oops not json");
        let failed: JobStatus = call_as( &env3, profile3.id, "study.answer", json!({"run": run3, "answers": choice_answers()}), ) .await;
        assert_failed(&failed); let next = last_payload(&env3, profile3.id, &run3)["next"]["command"].clone();
        assert_eq!(next, json!(["run", "resume", run3])); assert_intent(&env3, "unknown", Some("submit:unknown")); assert_eq!(post_count(&env3), 1);
        pass_5001(&env3); let reconciled: JobStatus = call_at_as(&env3, Some(profile3.id), "run.resume", json!({"run": run3}), 1_760_000_010).await;
        assert_done(&reconciled, 1); assert_eq!(post_count(&env3), 1, "只读回查不得重发旧写");
        assert_intent(&env3, "confirmed", Some("reconcile:cards_passed"));
        // 回查未通过 → waiting(answer, cause=reconciled)，intent=failed。
        let env4 = Env::new("quiz-unknown-rejected"); let profile4 = env4.create_profile("13800002036", 1_760_000_000);
        let run4 = start_quiz_env(&env4, profile4.id, &quiz_choice_html()).await; pre_submit(&env4, &quiz_choice_html());
        env4.push_ok("oops not json");
        let failed4: JobStatus = call_as( &env4, profile4.id, "study.answer", json!({"run": run4, "answers": choice_answers()}), ) .await;
        assert_failed(&failed4); fail_5001(&env4);
        let reconciled4: JobStatus = call_at_as(&env4, Some(profile4.id), "run.resume", json!({"run": run4}), 1_760_000_010).await;
        assert_wait(&reconciled4, PauseKind::Answer); let payload = last_payload(&env4, profile4.id, &run4); assert_eq!(payload["reason"], "answer");
        assert_eq!(payload["cause"], "reconciled"); assert_intent(&env4, "failed", Some("reconcile:cards_not_passed"));
        // 回查仍无法判定 → 保持 failed(WriteUnknown)，不发事件也不改 intent。
        let env5 = Env::new("quiz-unknown-indeterminate"); let profile5 = env5.create_profile("13800002037", 1_760_000_000);
        let run5 = start_quiz_env(&env5, profile5.id, &quiz_choice_html()).await; pre_submit(&env5, &quiz_choice_html());
        env5.push_ok("oops not json");
        let _: JobStatus = call_as( &env5, profile5.id, "study.answer", json!({"run": run5, "answers": choice_answers()}), ) .await;
        cards_missing_5001(&env5);
        let still: JobStatus = call_at_as(&env5, Some(profile5.id), "run.resume", json!({"run": run5}), 1_760_000_010).await; assert_failed(&still);
        assert_eq!(event_count(&env5, profile5.id, &run5), 2); let events5 = event_rows(&env5, profile5.id, &run5);
        assert_eq!(events5.last().unwrap().event_type, "run.failed"); assert_intent_state(&env5, "unknown");
        // 提交响应正文命中 9010 拦截页：同样转 waiting(captcha)，不重放。
        let env6 = Env::new("quiz-submit-9010-body"); let profile6 = env6.create_profile("13800002038", 1_760_000_000);
        let run6 = start_quiz_env(&env6, profile6.id, &quiz_choice_html()).await; pre_submit(&env6, &quiz_choice_html());
        env6.push_ok("<html><body>错误码 9010：请完成验证码校验</body></html>");
        let status6: JobStatus = call_as( &env6, profile6.id, "study.answer", json!({"run": run6, "answers": choice_answers()}), ) .await;
        assert_wait(&status6, PauseKind::Captcha); assert_intent(&env6, "unknown", Some("submit:captcha")); assert_eq!(post_count(&env6), 1);
    );
}

#[tokio::test]
async fn quiz_submit_auth_is_definite_failure_and_same_answer_retries() {
    stmts!(
        let env = Env::new("quiz-submit-auth"); let profile = env.create_profile("13800002110", 1_760_000_000);
        let run_id = start_quiz_env(&env, profile.id, &quiz_choice_html()).await; env.push_ok(&quiz_choice_html()); env.push_ok(r#"{"status":3}"#);
        env.push(ReplayReply::Response(Response { status: 302, location: Some("https://passport2.chaoxing.com/login?fid=&refer=".to_string()), body: String::new(), set_cookies: Vec::new(), }));
        let status: JobStatus = call_as( &env, profile.id, "study.answer", json!({"run": run_id, "answers": choice_answers()}), ) .await;
        assert_eq!(status.state, ContractRunState::Waiting); assert_eq!(status.waiting_reason, Some(PauseKind::Answer));
        let run = env.open_store().run(&run_id).unwrap().unwrap(); let state = StudyState::from_run(&run).unwrap();
        assert_eq!(state.phase, StudyPhase::QuizWait); assert_eq!(state.task_points[0].status, TaskStatus::Pending); assert!(state.quiz.is_some());
        let conn = rusqlite::Connection::open(&env.db_path).unwrap();
        let (intent_state, response_ref): (String, String) = conn .query_row("SELECT state, response_ref FROM write_intents", [], |row| { Ok((row.get(0)?, row.get(1)?)) }) .unwrap();
        assert_eq!(intent_state, "failed"); assert_eq!(response_ref, "submit:auth");
        assert_eq!( env.replay .calls() .iter() .filter(|call| call.url.contains("addStudentWorkNewWeb")) .count(), 1 );
        env.push_ok(&quiz_choice_html()); env.push_ok(r#"{"status":3}"#); env.push_ok(r#"{"status":true}"#);
        env.push_ok(&cards_html( r#"{"jobid":"5001","isPassed":true,"property":{"module":"work"}}"#, ));
        let done: JobStatus = call_as( &env, profile.id, "study.answer", json!({"run": run_id, "answers": choice_answers()}), ) .await;
        assert_eq!(done.state, ContractRunState::Done); assert_eq!(done.result.as_ref().unwrap()["passed"], 1);
        assert_eq!( env.replay .calls() .iter() .filter(|call| call.url.contains("addStudentWorkNewWeb")) .count(), 2, "登录后重试换新生成号提交，每次只 POST 一次" );
        let (failed, confirmed): (i64, i64) = conn .query_row( "SELECT SUM(state = 'failed'), SUM(state = 'confirmed') FROM write_intents", [], |row| Ok((row.get(0)?, row.get(1)?)), ) .unwrap();
        assert_eq!((failed, confirmed), (1, 1));
    );
}

#[tokio::test]
async fn quiz_submit_risk_waits_submit_phase_and_reconciles_readonly() {
    stmts!(
        let env = Env::new("quiz-submit-risk"); let profile = env.create_profile("13800002111", 1_760_000_000);
        let run_id = start_quiz_env(&env, profile.id, &quiz_choice_html()).await; let now = 1_760_000_000i64; env.push_ok(&quiz_choice_html());
        env.push_ok(r#"{"status":3}"#);
        env.push(ReplayReply::Error(ProtoError::Risk { endpoint: "mooc-ans/work/submit".to_string(), until: Some((now + 60) * 1_000), }));
        let status: JobStatus = call_at_as( &env, Some(profile.id), "study.answer", json!({"run": run_id, "answers": choice_answers()}), now, ) .await;
        assert_eq!(status.state, ContractRunState::Waiting); assert_eq!(status.waiting_reason, Some(PauseKind::Rate));
        assert_eq!(status.not_before, Some(now + 60)); let run = env.open_store().run(&run_id).unwrap().unwrap();
        let state = StudyState::from_run(&run).unwrap(); assert_eq!(state.phase, StudyPhase::QuizSubmit);
        assert_eq!(state.task_points[0].status, TaskStatus::Pending); assert!(state.quiz.is_some());
        let conn = rusqlite::Connection::open(&env.db_path).unwrap();
        let (intent_state, response_ref): (String, String) = conn .query_row("SELECT state, response_ref FROM write_intents", [], |row| { Ok((row.get(0)?, row.get(1)?)) }) .unwrap();
        assert_eq!(intent_state, "unknown"); assert_eq!(response_ref, "submit:risk");
        let post_count = || { env.replay .calls() .iter() .filter(|call| call.url.contains("addStudentWorkNewWeb")) .count() };
        assert_eq!(post_count(), 1); let err = call_at_err( &env, Some(profile.id), "run.resume", json!({"run": run_id}), now + 1, ) .await;
        assert_eq!(err.code(), ErrorCode::Conflict);
        assert_eq!( err.details() .and_then(|details| details.get("not_before")) .and_then(Value::as_i64), Some(now + 60) );
        assert_eq!(post_count(), 1); env.push(ok(&cards_html( r#"{"jobid":"5001","isPassed":false,"property":{"module":"work"}}"#, )));
        let reconciled: JobStatus = call_at_as( &env, Some(profile.id), "run.resume", json!({"run": run_id}), now + 60, ) .await;
        assert_eq!(reconciled.state, ContractRunState::Waiting); assert_eq!(reconciled.waiting_reason, Some(PauseKind::Answer));
        assert_eq!(post_count(), 1, "只读对账不得重发提交");
        let (intent_state, response_ref): (String, String) = conn .query_row("SELECT state, response_ref FROM write_intents", [], |row| { Ok((row.get(0)?, row.get(1)?)) }) .unwrap();
        assert_eq!(intent_state, "failed"); assert_eq!(response_ref, "reconcile:cards_not_passed"); env.push_ok(&quiz_choice_html());
        env.push_ok(r#"{"status":3}"#); env.push_ok(r#"{"status":true}"#);
        env.push(ok(&cards_html( r#"{"jobid":"5001","isPassed":true,"property":{"module":"work"}}"#, )));
        let done: JobStatus = call_at_as( &env, Some(profile.id), "study.answer", json!({"run": run_id, "answers": choice_answers()}), now + 61, ) .await;
        assert_eq!(done.state, ContractRunState::Done); assert_eq!(done.result.as_ref().unwrap()["passed"], 1); assert_eq!(post_count(), 2);
    );
}

#[tokio::test]
async fn quiz_fail_unknown_transaction_failure_leaves_no_partial_state() {
    stmts!(
        let env = Env::new("quiz-fail-unknown-atomic"); let profile = env.create_profile("13800002114", 1_760_000_000);
        let run_id = start_quiz_env(&env, profile.id, &quiz_choice_html()).await; env.push_ok(&quiz_choice_html()); env.push_ok(r#"{"status":3}"#);
        env.push_ok("oops not json"); { let conn = rusqlite::Connection::open(&env.db_path).unwrap();
        conn.execute_batch( "CREATE TRIGGER inject_fail_unknown_failure BEFORE INSERT ON events WHEN NEW.type = 'run.failed' BEGIN SELECT RAISE(ABORT, 'injected run.failed failure'); END;", ) .unwrap();
        } let err = call_err( &env, profile.id, "study.answer", json!({"run": run_id, "answers": choice_answers()}), ) .await;
        assert_ne!( err.code(), ErrorCode::WriteUnknown, "事务中途失败不能伪装成已落库的写结果未知" ); let run = env.open_store().run(&run_id).unwrap().unwrap();
        assert_eq!(run.state, RunState::Running); assert_eq!( StudyState::from_run(&run).unwrap().phase, StudyPhase::QuizSubmit );
        let conn = rusqlite::Connection::open(&env.db_path).unwrap();
        let (intent_state, response_ref): (String, Option<String>) = conn .query_row("SELECT state, response_ref FROM write_intents", [], |row| { Ok((row.get(0)?, row.get(1)?)) }) .unwrap();
        assert_eq!(intent_state, "intent", "事务回滚不得只落 unknown 意图"); assert_eq!(response_ref, None);
        let events = env .open_store() .events_after(profile.id, 0, Some(&run_id), 50) .unwrap();
        assert!(events.iter().all(|event| event.event_type != "run.failed"));
        let post_count = || { env.replay .calls() .iter() .filter(|call| call.url.contains("addStudentWorkNewWeb")) .count() };
        assert_eq!(post_count(), 1); { let conn = rusqlite::Connection::open(&env.db_path).unwrap();
        conn.execute_batch("DROP TRIGGER inject_fail_unknown_failure;") .unwrap();
        } env.push_ok(&cards_html( r#"{"jobid":"5001","isPassed":true,"property":{"module":"work"}}"#, ));
        let done: JobStatus = call_at_as( &env, Some(profile.id), "run.resume", json!({"run": run_id}), 1_760_000_020, ) .await;
        assert_eq!(done.state, ContractRunState::Done); assert_eq!(done.result.as_ref().unwrap()["passed"], 1);
        assert_eq!(post_count(), 1, "恢复只读对账不得重发旧写"); assert_eq!( env.count("SELECT COUNT(*) FROM write_intents WHERE state = 'confirmed'"), 1 );
    );
}

#[tokio::test]
async fn waiting_answer_unknown_workers_and_control_reconcile_read_only() {
    stmts!(for (mode, tag, phone, state, reason, phase, owner) in [
        (
            0,
            "quiz-legacy-running-failed",
            "13800002115",
            "running",
            None,
            "failed",
            "worker-legacy-failed",
        ),
        (
            0,
            "quiz-waiting-answer-unknown-worker",
            "13800002117",
            "waiting",
            Some("answer"),
            "quiz_wait",
            "worker-waiting-answer",
        ),
        (
            2,
            "quiz-control-worker-waiting-answer-unknown",
            "13800002118",
            "waiting",
            Some("answer"),
            "failed",
            "control",
        ),
    ] {
        let env = Env::new(tag);
        let profile = env.create_profile(phone, 1_760_000_000);
        let run_id = start_quiz_unknown_failed(&env, profile.id, &quiz_choice_html()).await;
        force_legacy_quiz_state(&env, &run_id, state, reason, phase, true);
        pass_5001(&env);
        let before_cards = card_calls(&env);
        assert_eq!(post_count(&env), 1);
        let mut ctx = env.context(1_760_000_010);
        let done: JobStatus = if mode == 2 {
            xxt::control::run_worker(&mut ctx, &run_id).await.unwrap()
        } else {
            let mut options = wait_options(Arc::new(RecordingSleeper::new()), None);
            if tag.contains("waiting-answer-unknown-worker") {
                options.answers = Some(serde_json::from_value(choice_answers()).unwrap());
            }
            run_study_with(&mut ctx, profile.id, &run_id, owner, &options)
                .await
                .unwrap()
        };
        assert_done(&done, 1);
        assert_eq!(post_count(&env), 1, "只读对账不得重放 POST");
        if mode != 2 {
            assert_eq!(card_calls(&env), before_cards + 1);
        }
        assert_intent(&env, "confirmed", Some("reconcile:cards_passed"));
    });
}

#[tokio::test]
async fn quiz_waiting_answer_unknown_resume_reconciles_then_allows_retry() {
    stmts!(
        let env = Env::new("quiz-waiting-answer-unknown-resume"); let profile = env.create_profile("13800002116", 1_760_000_000);
        let run_id = start_quiz_unknown_failed(&env, profile.id, &quiz_choice_html()).await;
        force_legacy_quiz_state(&env, &run_id, "waiting", Some("answer"), "failed", false); fail_5001(&env); assert_eq!(post_count(&env), 1);
        let waiting: JobStatus = call_at_as( &env, Some(profile.id), "run.resume", json!({"run": run_id}), 1_760_000_010, ) .await;
        assert_wait(&waiting, PauseKind::Answer); assert_eq!( post_count(&env), 1, "waiting(answer)+unknown 对账不得重发 POST" );
        assert_intent(&env, "failed", Some("reconcile:cards_not_passed")); submit_script(&env, &quiz_choice_html()); pass_5001(&env);
        let done: JobStatus = call_at_as( &env, Some(profile.id), "study.answer", json!({"run": run_id, "answers": choice_answers()}), 1_760_000_011, ) .await;
        assert_done(&done, 1); assert_eq!(post_count(&env), 2, "对账落 failed 后重试才换新生成号提交");
        assert_eq!( env.count("SELECT COUNT(*) FROM write_intents WHERE state = 'confirmed'"), 1 );
    );
}

#[tokio::test]
async fn exhausted_auto_attempts_emits_event_once_and_manual_answer_still_works() {
    stmts!(
        let mut config = Config::default(); config.agent.max_attempts = 1; let env = Env::with_config("claim-exhausted", config);
        let profile = env.create_profile("13800002040", 1_760_000_000); let run_id = start_quiz_env(&env, profile.id, &quiz_choice_html()).await;
        let claim: AgentClaim = call_as(&env, profile.id, "study.claim", json!({"run": run_id, "lease": 60})).await; let claim = claim.claim.unwrap();
        assert_eq!(claim.auto_attempts, 1); assert_eq!(claim.auto_attempts_limit, 1);
        let pending: StudyPending = call_as(&env, profile.id, "study.pending", json!({})).await; assert!(!pending.runs[0].claimable);
        assert_eq!( pending.runs[0].blocked_reason, Some(BlockedReason::Exhausted) ); assert_eq!(pending.runs[0].auto_attempts, 1);
        assert_eq!(pending.runs[0].auto_attempts_limit, 1);
        // 释放租约后再次认领：无 claim、发且只发一次 study.claim_exhausted，不改租约。
        let released: AgentClaim = call_as( &env, profile.id, "study.claim", json!({"run": run_id, "release": claim.claim_token}), ) .await;
        assert!(released.claim.is_none()); let exhausted = call(&env, profile.id, "study.claim", json!({"run": run_id})).await;
        let exhausted_value = exhausted.clone(); let exhausted: AgentClaim = serde_json::from_value(exhausted).unwrap();
        assert!(exhausted.claim.is_none()); assert_eq!(exhausted.events_cursor, 2); assert_eq!(exhausted_value["events_cursor"], 2);
        assert!(exhausted_value["claim"].is_null()); let store = env.open_store(); let run = store.run(&run_id).unwrap().unwrap();
        assert_eq!(run.lease_owner, None); assert_eq!(run.lease_until, None);
        let events = store .events_after(profile.id, 0, Some(&run_id), 50) .unwrap();
        let types: Vec<&str> = events .iter() .map(|event| event.event_type.as_str()) .collect();
        assert_eq!(types, vec!["run.waiting", "study.claim_exhausted"]); let payload: Value = serde_json::from_str(&events[1].payload).unwrap();
        assert_eq!(payload["run_id"], run_id); assert_eq!(payload["task_point_key"], "quiz:1001:5001"); assert_eq!(payload["attempts"], 1);
        assert_eq!(payload["limit"], 1);
        // 第二次认领不重复发事件。
        let again: AgentClaim = call_as(&env, profile.id, "study.claim", json!({"run": run_id})).await; assert!(again.claim.is_none());
        assert_eq!(again.events_cursor, 2); assert_eq!( store .events_after(profile.id, 0, Some(&run_id), 50) .unwrap() .len(), 2 );
        // 自动认领耗尽不挡人工 answer。
        env.push_ok(&quiz_choice_html()); env.push_ok(r#"{"status":3}"#); env.push_ok(r#"{"status":true}"#);
        env.push_ok(&cards_html( r#"{"jobid":"5001","isPassed":true,"property":{"module":"work"}}"#, ));
        let done: JobStatus = call_as( &env, profile.id, "study.answer", json!({"run": run_id, "answers": choice_answers()}), ) .await;
        assert_eq!(done.state, ContractRunState::Done); assert_eq!(done.events_cursor, 3);
    );
}

#[tokio::test]
async fn multi_task_point_quiz_pass_keeps_run_running_until_all_passed() {
    stmts!(
        let env = Env::new("quiz-multi"); let profile = env.create_profile("13800002041", 1_760_000_000);
        let cards = format!("{},{}", quiz_card("5001"), quiz_card("5002")); push_course_and_chapter(&env); env.push_ok(&cards_html(&cards));
        env.push_ok(&quiz_choice_html()); let started: StudyStartOutput = call_as(&env, profile.id, "study.start", json!({"course": "数据结构"})).await;
        let StudyStartOutput::QuestionSet(set) = started else { panic!("应返回首个 quiz 的 question-set"); };
        assert_eq!(set.task_point_key.as_deref(), Some("quiz:1001:5001")); let run_id = set.run_id.unwrap(); env.push_ok(&quiz_choice_html());
        env.push_ok(r#"{"status":3}"#); env.push_ok(r#"{"status":true}"#);
        // 提交后定点回查只请求来源页，不补空页尾巴。
        env.push(ok(&cards_html( r#"{"jobid":"5001","isPassed":true,"property":{"module":"work"}},{"jobid":"5002","isPassed":false,"property":{"module":"work"}}"#, )));
        let first: JobStatus = call_as( &env, profile.id, "study.answer", json!({"run": run_id, "answers": choice_answers()}), ) .await;
        assert_eq!(first.state, ContractRunState::Running); assert_eq!(first.waiting_reason, None); assert_eq!(first.result, None);
        let store = env.open_store(); let run = store.run(&run_id).unwrap().unwrap(); assert_eq!(run.lease_owner, None);
        let checkpoint: Value = serde_json::from_str(&run.checkpoint).unwrap(); assert_eq!(checkpoint["current"], 1);
        assert_eq!(checkpoint["task_points"][0]["status"], "passed"); assert_eq!(checkpoint["task_points"][1]["status"], "pending");
        assert_eq!( store .events_after(profile.id, 0, Some(&run_id), 50) .unwrap() .iter() .filter(|event| event.event_type == "run.done") .count(), 0 );
        // 继续推进到第二个 quiz：只物化，不提交。
        env.push_ok(&quiz_choice_html_for_second()); let sleeper = Arc::new(RecordingSleeper::new()); let mut ctx = env.context(1_760_000_010);
        let waiting = run_study_with( &mut ctx, profile.id, &run_id, "test-worker", &wait_options(sleeper, None), ) .await .unwrap();
        assert_eq!(waiting.state, ContractRunState::Waiting); assert_eq!(waiting.waiting_reason, Some(PauseKind::Answer));
        // 第二个 quiz 通过后所有任务点通过 → done。
        let second_answers = json!({ "schema_version": "xxt.answer-set/v1", "answers": [{"qid": "502", "choice": {"option_keys": ["A"]}}] });
        env.push_ok(&quiz_choice_html_for_second()); env.push_ok(r#"{"status":3}"#); env.push_ok(r#"{"status":true}"#);
        env.push_ok(&cards_html( r#"{"jobid":"5001","isPassed":true,"property":{"module":"work"}},{"jobid":"5002","isPassed":true,"property":{"module":"work"}}"#, ));
        let done: JobStatus = call_at_as( &env, Some(profile.id), "study.answer", json!({"run": run_id, "answers": second_answers}), 1_760_000_011, ) .await;
        assert_eq!(done.state, ContractRunState::Done); assert_eq!(done.result.as_ref().unwrap()["passed"], 2);
        assert_eq!(done.result.as_ref().unwrap()["total"], 2); let events = store .events_after(profile.id, 0, Some(&run_id), 50) .unwrap();
        let types: Vec<&str> = events .iter() .map(|event| event.event_type.as_str()) .collect();
        assert_eq!(types, vec!["run.waiting", "run.waiting", "run.done"]);
        assert_eq!( env.replay .calls() .iter() .filter(|call| call.url.contains("addStudentWorkNewWeb")) .count(), 2 );
        let keys: Vec<String> = { let conn = rusqlite::Connection::open(&env.db_path).unwrap();
        let mut statement = conn .prepare("SELECT business_key FROM write_intents ORDER BY business_key") .unwrap();
        let rows = statement .query_map([], |row| row.get::<_, String>(0)) .unwrap(); let mut collected = Vec::new();
        for row in rows { collected.push(row.unwrap()); } collected };
        assert_eq!( keys, vec![ "study:23456789:quiz:1001:5001:1".to_string(), "study:23456789:quiz:1001:5002:1".to_string(), ] );
    );
}

#[tokio::test]
async fn study_start_input_submits_quiz_answers_in_sync_run() {
    stmts!(
        let env = Env::new("start-input"); let profile = env.create_profile("13800002042", 1_760_000_000); push_course_and_chapter(&env);
        env.push_ok(&cards_html(&quiz_card(QUIZ_JOB))); env.push_ok(&quiz_choice_html()); env.push_ok(&quiz_choice_html());
        env.push_ok(r#"{"status":3}"#); env.push_ok(r#"{"status":true}"#);
        env.push_ok(&cards_html( r#"{"jobid":"5001","isPassed":true,"property":{"module":"work"}}"#, ));
        let started: StudyStartOutput = call_as( &env, profile.id, "study.start", json!({"course": "数据结构", "answers": choice_answers()}), ) .await;
        let StudyStartOutput::JobStatus(status) = started else { panic!("带答案同步推进到 done 应返回 job-status"); };
        assert_eq!(status.state, ContractRunState::Done); assert_eq!(status.result.as_ref().unwrap()["passed"], 1);
        assert_eq!( env.replay .calls() .iter() .filter(|call| call.url.contains("addStudentWorkNewWeb")) .count(), 1 );
        let events = env .open_store() .events_after(profile.id, 0, Some(&status.run_id), 50) .unwrap();
        let types: Vec<&str> = events .iter() .map(|event| event.event_type.as_str()) .collect(); assert_eq!(types, vec!["run.waiting", "run.done"]);
    );
}

#[tokio::test]
async fn audio_uses_same_chain_and_never_completes_without_server_ispassed() {
    stmts!(
        let env = Env::new("audio-pass"); let profile = env.create_profile("13800002043", 1_760_000_000);
        let audio_card = r#"{"job":true,"objectId":"bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb","jobid":"7001","otherInfo":"nodeId_2-cpi_100000002&courseId=300000001","attDuration":30,"property":{"module":"insertaudio","duration":30}}"#;
        env.push_ok(&one_course()); let created = call(&env, profile.id, "study.start", json!({"course": "数据结构", "detach": true})).await;
        let run_id = created["run_id"].as_str().unwrap().to_string(); env.push_ok(&chapter_html(&["1001"])); env.push_ok(&cards_html(audio_card));
        env.push_ok(&media_status_json(30)); env.push_ok(r#"{"isPassed":false}"#); env.push_ok(r#"{"isPassed":true}"#);
        let sleeper = Arc::new(RecordingSleeper::new()); let mut ctx = env.context(1_760_000_000);
        let mut options = wait_options(sleeper.clone(), Some(15)); options.max_reports = 2;
        let done = run_study_with(&mut ctx, profile.id, &run_id, "test-worker", &options) .await .unwrap();
        assert_eq!(done.state, ContractRunState::Done); assert_eq!(sleeper.waits(), vec![15]);
        let run = env.open_store().run(&run_id).unwrap().unwrap(); let checkpoint: Value = serde_json::from_str(&run.checkpoint).unwrap();
        assert_eq!(checkpoint["task_points"][0]["kind"], "audio");
        let reports: Vec<_> = env .replay .calls() .into_iter() .filter(|call| call.url.contains("multimedia/log")) .collect();
        assert_eq!(reports.len(), 2);
        for report in &reports { let dtype = report .query .iter() .find(|(key, _)| key == "dtype") .map(|(_, value)| value.as_str()) .unwrap();
        assert_eq!(dtype, "Audio", "音频 dtype 用参考证据值 Audio");
        assert_eq!( report .query .iter() .find(|(key, _)| key == "objectId") .map(|(_, value)| value.as_str()), Some(AUDIO_OBJECT) ); }
        // isPassed 一直 false 且到最大上报次数：失败而不是冒充通过。
        let env2 = Env::new("audio-never-passed"); let profile2 = env2.create_profile("13800002044", 1_760_000_000); env2.push_ok(&one_course());
        let created = invoke( &env2, profile2.id, "study.start", json!({"course": "数据结构", "detach": true}), ) .await .unwrap();
        let run2 = created["run_id"].as_str().unwrap().to_string(); env2.push_ok(&chapter_html(&["1001"])); env2.push_ok(&cards_html(audio_card));
        env2.push_ok(&media_status_json(30)); env2.push_ok(r#"{"isPassed":false}"#); let sleeper2 = Arc::new(RecordingSleeper::new());
        let mut ctx2 = env2.context(1_760_000_000); let mut options2 = wait_options(sleeper2, Some(15)); options2.max_reports = 1;
        let result = run_study_with(&mut ctx2, profile2.id, &run2, "test-worker", &options2).await; assert!(result.is_err(), "未取得 isPassed 不能成功");
        let run = env2.open_store().run(&run2).unwrap().unwrap(); assert_eq!(run.state, RunState::Failed);
        let checkpoint: Value = serde_json::from_str(&run.checkpoint).unwrap(); assert_ne!(checkpoint["task_points"][0]["status"], "passed");
    );
}

#[tokio::test]
async fn events_cursor_and_run_state_stay_consistent_across_pause_and_claim() {
    stmts!(
        let env = Env::new("events-cursor"); let profile = env.create_profile("13800002045", 1_760_000_000);
        let run_id = start_quiz_env(&env, profile.id, &quiz_choice_html()).await; let store = env.open_store();
        let pending: StudyPending = call_as(&env, profile.id, "study.pending", json!({})).await; assert_eq!(pending.events_cursor, 1);
        assert_eq!( store .events_after(profile.id, pending.events_cursor, None, 50) .unwrap() .len(), 0 );
        let paused: JobStatus = call_as(&env, profile.id, "study.pause", json!({"run": run_id, "reason": "manual"})).await;
        assert_eq!(paused.waiting_reason, Some(PauseKind::Manual)); assert_eq!(paused.events_cursor, 2);
        let new_events = store .events_after(profile.id, pending.events_cursor, Some(&run_id), 50) .unwrap(); assert_eq!(new_events.len(), 1);
        assert_eq!(new_events[0].seq, paused.events_cursor); assert_eq!(new_events[0].event_type, "run.waiting");
        let payload: Value = serde_json::from_str(&new_events[0].payload).unwrap(); assert_eq!(payload["reason"], "manual");
        assert_eq!( store .events_after(profile.id, paused.events_cursor, None, 50) .unwrap() .len(), 0 );
        // 重复暂停同一个 waiting(manual) run 幂等，不追加事件。
        let again: JobStatus = call_as(&env, profile.id, "study.pause", json!({"run": run_id, "reason": "manual"})).await;
        assert_eq!(again.events_cursor, paused.events_cursor);
        // waiting(manual) 不能被认领；返回 claim:null 且游标等于当前最大 seq。
        let claim: AgentClaim = call_as(&env, profile.id, "study.claim", json!({})).await; assert!(claim.claim.is_none());
        assert_eq!( claim.events_cursor, store.latest_event_seq(profile.id).unwrap() ); assert_eq!(claim.events_cursor, 2);
    );
}

#[tokio::test]
async fn study_pause_commit_notifies_global_event_notify() {
    let env = Env::new("pause-notify");
    let profile = env.create_profile("13800002099", 1_760_000_000);
    let run_id = start_quiz_env(&env, profile.id, &quiz_choice_html()).await;

    let notify = xxt::kernel::events::global_event_notify();
    let mut rx = notify.subscribe();
    let _ = rx.borrow_and_update();

    call(
        &env,
        profile.id,
        "study.pause",
        json!({"run": run_id, "reason": "manual"}),
    )
    .await;

    assert!(
        rx.has_changed().unwrap(),
        "study.pause 事务提交后应通知全局事件唤醒器"
    );
    tokio::time::timeout(std::time::Duration::from_millis(100), rx.changed())
        .await
        .expect("通知应在 100 ms 内到达")
        .expect("通知通道应保持打开");
}

// ---- 通用返爬（antispider / 9010）challenge 闭环 ----

fn antispider_png() -> Vec<u8> {
    let mut bytes = vec![0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A];
    bytes.extend_from_slice(b"\x00\x00\x00\rIHDRantispider-test-body");
    bytes
}

fn captcha_answer_args(id: &str, answer: &str) -> Value {
    json!({
        "id": id,
        "input": {
            "schema_version": SolverAnswerVersion::AS_STR,
            "challenge_id": id,
            "answer": answer,
        }
    })
}

#[tokio::test]
async fn antispider_platform_image_and_verify_fail_closed_with_same_profile_cookies() {
    stmts!(
        let env = Env::new("antispider-platform"); let profile = env.create_profile("13800002090", 1_760_000_000); let mut store = env.open_store();
        let platform = env.services.platform.clone(); let temp = TempRoot::new();
        let path = temp .staging_path(profile.id, "antispider-test.png") .unwrap(); let png = antispider_png();
        // 取图成功 + 主 endpoint POST 302 → Accepted。
        env.push_binary(png.clone(), None); env.push(env.status(302, ""));
        let bytes = platform .antispider_captcha_image(&mut store, profile.id, &path) .await .unwrap(); assert_eq!(bytes, png);
        let decision = platform .antispider_verify(&mut store, profile.id, "ab12") .await .unwrap(); assert_eq!(decision, VerifyDecision::Accepted);
        let calls = env.replay.calls(); let image_call = calls.iter().find(|call| call.binary).unwrap();
        assert_eq!(image_call.profile_id, profile.id); assert!(image_call .url .starts_with("https://mooc1.chaoxing.com/processVerifyPng.ac?t="));
        assert_eq!( image_call.referer.as_deref(), Some("https://mooc1.chaoxing.com/") );
        assert!(image_call .cookies .contains(&("_uid".to_string(), "uid-study".to_string())));
        assert!(image_call .cookies .contains(&("uf".to_string(), "token-study".to_string())));
        let verify_call = calls .iter() .find(|call| call.url.contains("processVerify.ac")) .unwrap(); assert_eq!(verify_call.profile_id, profile.id);
        assert_eq!(verify_call.method, Method::Post); assert_eq!( verify_call.url, "https://mooc1-api.chaoxing.com/html/processVerify.ac" );
        assert_eq!( verify_call.form, vec![ ("app".to_string(), "0".to_string()), ("ucode".to_string(), "ab12".to_string()) ] );
        assert!(verify_call.query.is_empty()); assert_eq!( verify_call.referer.as_deref(), Some("https://mooc1.chaoxing.com/") );
        assert!(verify_call .cookies .contains(&("_uid".to_string(), "uid-study".to_string())));
        // 202 → Rejected。
        env.push(env.status(202, "")); let decision = platform .antispider_verify(&mut store, profile.id, "cd34") .await .unwrap();
        assert_eq!(decision, VerifyDecision::Rejected);
        // 非 302/202 → Err(Captcha)，绝不视为通过，也不回退重发同一 ucode。
        env.push(env.status(200, "ok")); let err = platform .antispider_verify(&mut store, profile.id, "ef56") .await .unwrap_err();
        assert_eq!(err.code(), ErrorCode::Captcha);
        assert_eq!( env.replay .calls() .iter() .filter(|call| call.url.contains("processVerify.ac")) .count(), 3 );
        // 主 500 + 备 GET 302 → Accepted（有限回退，GET 带 query）。
        env.push(env.status(500, "busy")); env.push(env.status(302, ""));
        let decision = platform .antispider_verify(&mut store, profile.id, "gh78") .await .unwrap(); assert_eq!(decision, VerifyDecision::Accepted);
        let calls = env.replay.calls(); let fallback = calls.last().unwrap(); assert_eq!(fallback.method, Method::Get);
        assert_eq!( fallback.url, "https://mooc1.chaoxing.com/html/processVerify.ac" );
        assert_eq!( fallback.query, vec![ ("ucode".to_string(), "gh78".to_string()), ("app".to_string(), "0".to_string()) ] );
        assert!(fallback.form.is_empty()); assert!(fallback .cookies .contains(&("uf".to_string(), "token-study".to_string())));
        // 401 → Auth，且不再尝试备用端点。
        let before = env.replay.call_count(); env.push(env.status(401, "login"));
        let err = platform .antispider_verify(&mut store, profile.id, "ij90") .await .unwrap_err(); assert_eq!(err.code(), ErrorCode::Auth);
        assert_eq!(env.replay.call_count(), before + 1);
        // 图片 200 但非 PNG → Err(Captcha)，不返回空 bytes。
        env.push(env.status(200, "<html>not png</html>"));
        let err = platform .antispider_captcha_image(&mut store, profile.id, &path) .await .unwrap_err(); assert_eq!(err.code(), ErrorCode::Captcha);
        // 图片 302 → Err(Captcha)，不跟随 location。
        env.push(ReplayReply::Response(Response { status: 302, location: Some("https://evil.example/redirect".to_string()), body: String::new(), set_cookies: Vec::new(), }));
        let before = env.replay.call_count(); let err = platform .antispider_captcha_image(&mut store, profile.id, &path) .await .unwrap_err();
        assert_eq!(err.code(), ErrorCode::Captcha); assert_eq!(env.replay.call_count(), before + 1);
        assert!(env .replay .calls() .iter() .all(|call| !call.url.contains("evil.example")));
        // 图片超限 → Err(Captcha)。
        env.push(ReplayReply::Binary(BinaryResponse { status: 200, location: None, content_disposition: None, bytes: ANTISPIDER_IMAGE_MAX_BYTES + 1, }));
        let err = platform .antispider_captcha_image(&mut store, profile.id, &path) .await .unwrap_err(); assert_eq!(err.code(), ErrorCode::Captcha);
        // 图片空文件 → Err(Captcha)。
        env.push(ReplayReply::Binary(BinaryResponse { status: 200, location: None, content_disposition: None, bytes: 0, }));
        let err = platform .antispider_captcha_image(&mut store, profile.id, &path) .await .unwrap_err(); assert_eq!(err.code(), ErrorCode::Captcha);
        // 主 host 500 + 备用 host 200 PNG → 成功。
        env.push(env.status(500, "busy")); env.push_binary(png.clone(), None);
        let bytes = platform .antispider_captcha_image(&mut store, profile.id, &path) .await .unwrap(); assert_eq!(bytes, png);
        // 脚本耗尽（传输失败）→ Err(Transport)，绝不返回空 bytes。
        let err = platform .antispider_captcha_image(&mut store, profile.id, &path) .await .unwrap_err();
        assert_eq!(err.code(), ErrorCode::Transport);
    );
}

#[tokio::test]
async fn antispider_verify_redirects_classified_and_transport_error_never_retries_backup() {
    stmts!(
        let env = Env::new("antispider-verify-classify"); let profile = env.create_profile("13800002095", 1_760_000_000);
        let mut store = env.open_store(); let platform = env.services.platform.clone();
        // 302 正文是登录页 → Auth，不试备用端点。
        let before = env.replay.call_count();
        env.push(ReplayReply::Response(Response { status: 302, location: None, body: "<!doctype html><title>用户登录</title>".to_string(), set_cookies: Vec::new(), }));
        let err = platform .antispider_verify(&mut store, profile.id, "body-login") .await .unwrap_err(); assert_eq!(err.code(), ErrorCode::Auth);
        assert_eq!(env.replay.call_count(), before + 1);
        // 302 跳回验证码页 → Captcha，不视为通过，不试备用端点。
        let before = env.replay.call_count();
        env.push(ReplayReply::Response(Response { status: 302, location: Some("https://mooc1.chaoxing.com/mooc-ans/antispider".to_string()), body: String::new(), set_cookies: Vec::new(), }));
        let err = platform .antispider_verify(&mut store, profile.id, "to-antispider") .await .unwrap_err();
        assert_eq!(err.code(), ErrorCode::Captcha); assert_eq!(env.replay.call_count(), before + 1);
        // 主端点传输错误可能发生在请求送达之后：直接返回错误，备用端点请求计数为 0。
        let before = env.replay.call_count(); env.push(ReplayReply::Error(ProtoError::Transport( "请求超时".to_string(), )));
        let err = platform .antispider_verify(&mut store, profile.id, "transport-timeout") .await .unwrap_err();
        assert_eq!(err.code(), ErrorCode::Transport); assert_eq!(env.replay.call_count(), before + 1);
        // 主端点缺失（405，可确认未发送）→ 允许回退到备用 GET 端点。
        let before = env.replay.call_count(); env.push(env.status(405, "method not allowed")); env.push(env.status(302, ""));
        let decision = platform .antispider_verify(&mut store, profile.id, "fallback-405") .await .unwrap();
        assert_eq!(decision, VerifyDecision::Accepted); assert_eq!(env.replay.call_count(), before + 2); let calls = env.replay.calls();
        let backup = calls.last().unwrap(); assert_eq!(backup.method, Method::Get);
        assert_eq!( backup.url, "https://mooc1.chaoxing.com/html/processVerify.ac" );
    );
}

#[tokio::test]
async fn media_9010_creates_bound_challenge_and_resumes_after_captcha_answer() {
    stmts!(
        let env = Env::new("media-antispider-flow"); let profile = env.create_profile("13800002091", 1_760_000_000); push_course_and_chapter(&env);
        env.push_ok(&cards_html(&video_card(VIDEO_OBJECT, VIDEO_JOB, 60))); env.push_ok(&media_status_json(60));
        env.push_ok("<html><body>错误码 9010 请完成验证码</body></html>"); let png = antispider_png(); env.push_binary(png.clone(), None);
        let status: JobStatus = call_as(&env, profile.id, "study.start", json!({"course": "数据结构"})).await; assert_wait(&status, PauseKind::Captcha);
        let run_id = status.run_id.clone();
        // run 置 waiting(captcha)、租约释放、checkpoint 仍 pending。
        let run = run_row(&env, &run_id); assert_eq!(run.state, RunState::Waiting); assert_eq!(run.lease_owner, None);
        assert_eq!(run.lease_until, None); assert_eq!(cp(&env, &run_id)["task_points"][0]["status"], "pending");
        // 唯一开放 challenge + challenge.pending 事件（在 run.waiting 之后）。
        assert_eq!(env.count("SELECT COUNT(*) FROM captchas"), 1); let events = event_rows(&env, profile.id, &run_id);
        let waiting_index = events .iter() .position(|e| e.event_type == "run.waiting") .unwrap();
        let pending_index = events .iter() .position(|e| e.event_type == "challenge.pending") .unwrap(); assert!(pending_index > waiting_index);
        let pending_payload: Value = serde_json::from_str(&events[pending_index].payload).unwrap();
        assert_eq!(pending_payload["purpose"], "platform"); assert_eq!(pending_payload["kind"], "image");
        // captcha.pending 交付资产引用；不含 URL / cookie / 用户标识。
        let pending = call(&env, profile.id, "captcha.pending", json!({"run": run_id})).await;
        let challenges = pending["challenges"].as_array().unwrap(); assert_eq!(challenges.len(), 1); let challenge = &challenges[0];
        let challenge_id = challenge["id"].as_str().unwrap().to_string();
        assert_eq!( pending_payload["challenge_id"].as_str().unwrap(), challenge_id ); assert_eq!(challenge["purpose"], "platform");
        assert_eq!(challenge["kind"], "image"); assert!(challenge["scope"] .as_str() .unwrap() .starts_with("study.antispider:"));
        let asset = &challenge["payload"]["assets"][0]; let sha256 = sha256_hex(&png);
        assert_eq!( (&asset["sha256"], &asset["mime"], &asset["role"]), (&json!(sha256), &json!("image/png"), &json!("image")) );
        assert_eq!(asset["bytes"], png.len() as u64); assert!(!challenge["payload"]["context"].is_object());
        let serialized = serde_json::to_string(&pending).unwrap();
        for forbidden in ["http", "uid-study", "token-study"] { assert!(!serialized.contains(forbidden)); }
        // CAS 里可读回原始 PNG。
        let cas = Cas::new(TempRoot::new()); let (blob, mut file) = cas.open(Some(profile.id), &sha256).unwrap(); let mut stored = Vec::new();
        file.read_to_end(&mut stored).unwrap(); assert_eq!(stored, png); assert_eq!(blob.mime, "image/png");
        // 取图请求用同一 profile cookie + 合法 Referer。
        let image_call = env .replay .calls() .into_iter() .find(|call| call.binary) .unwrap(); assert_eq!(image_call.profile_id, profile.id);
        assert_eq!( image_call.referer.as_deref(), Some("https://mooc1.chaoxing.com/") );
        assert!(image_call .cookies .contains(&("_uid".to_string(), "uid-study".to_string())));
        // 错答 202：attempts+1，保持 pending，run 仍不可 resume，不消耗 run。
        env.push(env.status(202, ""));
        let wrong = call_at( &env, Some(profile.id), "captcha.answer", captcha_answer_args(&challenge_id, "W3X8"), 1_760_000_001, ) .await;
        assert_eq!( (&wrong["state"], &wrong["attempts"]), (&json!("pending"), &json!(1)) );
        // 验证响应异常（200 非 302/202）→ Err(Captcha)，租约释放，不计错答，不回退重发。
        env.push(env.status(200, "html"));
        let err = call_at_err( &env, Some(profile.id), "captcha.answer", captcha_answer_args(&challenge_id, "W3X8"), 1_760_000_002, ) .await;
        assert_eq!(err.code(), ErrorCode::Captcha); assert_pending_captcha(&captcha_row(&env, &challenge_id), 1);
        assert_eq!(run_row(&env, &run_id).state, RunState::Waiting);
        let conflict = call_at_err( &env, Some(profile.id), "run.resume", json!({"run": run_id}), 1_760_000_003, ) .await;
        assert_eq!(conflict.code(), ErrorCode::Conflict); assert_eq!(media_log_count(&env), 1);
        // 302 跳登录页：映射 Auth，不消耗 challenge、不增加 attempts，不回退备用端点。
        let before_login = env.replay.call_count();
        env.push(ReplayReply::Response(Response { status: 302, location: Some("https://passport2.chaoxing.com/login?fid=&refer=".to_string()), body: String::new(), set_cookies: Vec::new(), }));
        let login_err = call_at_err( &env, Some(profile.id), "captcha.answer", captcha_answer_args(&challenge_id, "L0G1N"), 1_760_000_003, ) .await;
        assert_eq!(login_err.code(), ErrorCode::Auth); assert_eq!(env.replay.call_count(), before_login + 1);
        assert_pending_captcha(&captcha_row(&env, &challenge_id), 1);
        // 对答 302：一次性消费，不跟随 Location。
        env.push(ReplayReply::Response(Response { status: 302, location: Some("https://mooc1.chaoxing.com/after-verify".to_string()), body: String::new(), set_cookies: Vec::new(), }));
        let accepted = call_at( &env, Some(profile.id), "captcha.answer", captcha_answer_args(&challenge_id, "Z9Q7"), 1_760_000_004, ) .await;
        assert_eq!(accepted["state"], "consumed"); assert_eq!( accepted["next"]["command"], json!(["run", "resume", run_id]) );
        let verify_calls: Vec<_> = env .replay .calls() .into_iter() .filter(|c| c.url.contains("processVerify.ac")) .collect();
        assert_eq!(verify_calls.len(), 4); for call in &verify_calls { assert_eq!(call.profile_id, profile.id);
        assert_eq!(call.referer.as_deref(), Some("https://mooc1.chaoxing.com/"));
        assert!(call .cookies .contains(&("_uid".to_string(), "uid-study".to_string()))); assert_eq!(call.method, Method::Post);
        assert_eq!( call.url, "https://mooc1-api.chaoxing.com/html/processVerify.ac" );
        } assert_eq!( verify_calls[3].form, vec![ ("app".to_string(), "0".to_string()), ("ucode".to_string(), "Z9Q7".to_string()) ] );
        assert!(env .replay .calls() .iter() .all(|call| !call.url.contains("after-verify")));
        // 已消费 challenge 不能再次认领/提交。
        let again = call_at_err( &env, Some(profile.id), "captcha.answer", captcha_answer_args(&challenge_id, "Z9Q7"), 1_760_000_005, ) .await;
        assert_eq!(again.code(), ErrorCode::Conflict);
        // resume 重新规划并继续：观察到新 dtoken 后才新发一次 media report，不重放旧 9010 失败历史。
        env.push_ok(&media_status_json_dtoken("dtoken-study-fresh", 60)); env.push_ok(r#"{"isPassed":true,"playTime":60,"duration":60}"#);
        let resumed: JobStatus = call_at_as( &env, Some(profile.id), "run.resume", json!({"run": run_id}), 1_760_000_006, ) .await;
        assert_done(&resumed, 1); assert_eq!(media_log_count(&env), 2);
        // 答案不进入数据库、事件或 checkpoint。
        for answer in ["Z9Q7", "W3X8"] { assert!(!env.scan_db_for(answer)); }
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn concurrent_workers_create_exactly_one_bound_open_challenge() {
    stmts!(
        let env = Arc::new(Env::new("antispider-concurrent")); let profile = env.create_profile("13800002098", 1_760_000_000);
        let run_id = start_detached_cards(&env, profile.id, &video_card(VIDEO_OBJECT, VIDEO_JOB, 60)).await; env.push_ok(&media_status_json(60));
        env.push_ok("<html><body>9010 请完成验证码</body></html>"); env.push_binary(antispider_png(), None);
        let barrier = Arc::new(std::sync::Barrier::new(2)); let (sender, receiver) = std::sync::mpsc::channel();
        for owner in ["race-worker-a", "race-worker-b"] { let env = Arc::clone(&env); let barrier = Arc::clone(&barrier); let sender = sender.clone();
        let run_id = run_id.clone(); std::thread::spawn(move || { barrier.wait(); let runtime = tokio::runtime::Runtime::new().unwrap();
        let result = runtime.block_on(async { let mut ctx = env.context(1_760_000_000);
        let options = StudyOptions { mode: VideoMode::Standard, sleeper: Arc::new(RecordingSleeper::new()), ..StudyOptions::default() };
        run_study_with(&mut ctx, profile.id, &run_id, owner, &options).await }); let _ = sender.send((owner, result)); }); } let mut completed = 0;
        for _ in 0..2 { let (owner, result) = receiver .recv_timeout(Duration::from_secs(30)) .expect("并发 worker 不应死锁");
        match result { Ok(status) => { completed += 1; assert_eq!(status.state, ContractRunState::Waiting, "{owner}");
        assert_eq!(status.waiting_reason, Some(PauseKind::Captcha), "{owner}");
        } Err(err) => { assert_eq!(err.code(), ErrorCode::RunBusy, "{owner}: 只允许抢租约失败"); } } } assert!(completed >= 1, "至少一个 worker 应完成暂停");
        assert_eq!(env.count("SELECT COUNT(*) FROM captchas"), 1);
        let events = env .open_store() .events_after(profile.id, 0, Some(&run_id), 100) .unwrap();
        assert_eq!( events .iter() .filter(|event| event.event_type == "challenge.pending") .count(), 1, "challenge.pending 不得重复" );
        assert_eq!( env.replay.calls().iter().filter(|call| call.binary).count(), 1, "验证码图片只应取一次" );
        assert_eq!( env.replay .calls() .iter() .filter(|call| call.url.contains("multimedia/log")) .count(), 1, "上报探针不应被两个 worker 重复发出" );
        let run = env.open_store().run(&run_id).unwrap().unwrap(); assert_eq!(run.state, RunState::Waiting); assert_eq!(run.lease_owner, None);
        assert_eq!(run.lease_until, None);
        let mut ctx = env.context(1_760_000_000);
        let options = StudyOptions { mode: VideoMode::Standard, sleeper: Arc::new(RecordingSleeper::new()), ..StudyOptions::default() };
        let serial = run_study_with(&mut ctx, profile.id, &run_id, "serial-worker-c", &options).await.unwrap();
        assert_eq!(serial.state, ContractRunState::Waiting, "已开放 challenge 后的串行第二 worker 仍等待");
        assert_eq!(serial.waiting_reason, Some(PauseKind::Captcha));
        assert_eq!(env.count("SELECT COUNT(*) FROM captchas"), 1);
        let events = env.open_store().events_after(profile.id, 0, Some(&run_id), 100).unwrap();
        assert_eq!(events.iter().filter(|event| event.event_type == "challenge.pending").count(), 1);
        assert_eq!(env.replay.calls().iter().filter(|call| call.binary).count(), 1);
        assert_eq!(env.replay.calls().iter().filter(|call| call.url.contains("multimedia/log")).count(), 1);
    );
}

#[tokio::test]
async fn antispider_image_fetch_failure_creates_no_challenge_and_never_passes() {
    stmts!(for (tag, reply) in [
        ("non-png", ok("<html>not png</html>")),
        (
            "redirect",
            ReplayReply::Response(Response {
                status: 302,
                location: Some("https://mooc1.chaoxing.com/redirected".to_string()),
                body: String::new(),
                set_cookies: Vec::new(),
            }),
        ),
        (
            "oversized",
            ReplayReply::Binary(BinaryResponse {
                status: 200,
                location: None,
                content_disposition: None,
                bytes: ANTISPIDER_IMAGE_MAX_BYTES + 1,
            }),
        ),
    ] {
        let env = Env::new(&format!("antispider-image-fail-{tag}"));
        let profile = env.create_profile("13800002093", 1_760_000_000);
        push_course_and_chapter(&env);
        env.push_ok(&cards_html(&video_card(VIDEO_OBJECT, VIDEO_JOB, 60)));
        env.push_ok(&media_status_json(60));
        env.push_ok("<html><body>9010 请完成验证码</body></html>");
        env.push(reply);
        let err = call_err(
            &env,
            profile.id,
            "study.start",
            json!({"course": "数据结构"}),
        )
        .await;
        assert_eq!(
            err.code(),
            ErrorCode::Conflict,
            "{tag}: 9010 取图/建 challenge 失败必须失败关闭"
        );
        assert_eq!(
            env.count("SELECT COUNT(*) FROM captchas"),
            0,
            "{tag}: 取图失败不得建空 challenge"
        );
        let conn = rusqlite::Connection::open(&env.db_path).unwrap();
        let (run_id, state): (String, String) = conn
            .query_row("SELECT id, state FROM runs LIMIT 1", [], |row| {
                Ok((row.get(0)?, row.get(1)?))
            })
            .unwrap();
        assert_eq!(state, "failed", "{tag}");
        let events = env
            .open_store()
            .events_after(profile.id, 0, Some(&run_id), 50)
            .unwrap();
        assert!(
            events
                .iter()
                .all(|event| event.event_type != "challenge.pending"),
            "{tag}"
        );
        let run = env.open_store().run(&run_id).unwrap().unwrap();
        assert_ne!(
            run.waiting_reason,
            Some(WaitingReason::Captcha),
            "{tag}: 不得停在空 waiting(captcha)"
        );
        assert_eq!(
            env.replay
                .calls()
                .iter()
                .filter(|call| call.url.contains("multimedia/log"))
                .count(),
            1,
            "{tag}: 取图失败不得重放上报"
        );
    });
}

#[tokio::test]
async fn study_image_fetch_auth_and_gate_risk_pause_with_matching_semantics() {
    stmts!(
        // 取图 401 → waiting(auth)，不建空 challenge，不落 challenge.pending。
        let env = Env::new("antispider-image-401"); let profile = env.create_profile("13800002096", 1_760_000_000); push_course_and_chapter(&env);
        env.push_ok(&cards_html(&video_card(VIDEO_OBJECT, VIDEO_JOB, 60))); env.push_ok(&media_status_json(60));
        env.push_ok("<html><body>9010 请完成验证码</body></html>"); env.push(env.status(401, "login required"));
        let status: JobStatus = call_as(&env, profile.id, "study.start", json!({"course": "数据结构"})).await;
        assert_eq!(status.state, ContractRunState::Waiting); assert_eq!(status.waiting_reason, Some(PauseKind::Auth));
        assert_eq!(env.count("SELECT COUNT(*) FROM captchas"), 0);
        let events = env .open_store() .events_after(profile.id, 0, Some(&status.run_id), 50) .unwrap();
        assert!(events .iter() .all(|event| event.event_type != "challenge.pending"));
        let run = env.open_store().run(&status.run_id).unwrap().unwrap(); assert_eq!(run.lease_owner, None); assert_eq!(run.lease_until, None);
        // 取图遇 Gate 风控退避 → waiting(rate)，not_before 取 until 秒级向上取整。
        let env = Env::new("antispider-image-risk"); let profile = env.create_profile("13800002097", 1_760_000_000); push_course_and_chapter(&env);
        env.push_ok(&cards_html(&video_card(VIDEO_OBJECT, VIDEO_JOB, 60))); env.push_ok(&media_status_json(60));
        env.push_ok("<html><body>9010 请完成验证码</body></html>"); let until_ms = (1_760_000_000i64 + 120) * 1_000;
        env.push(ReplayReply::Error(ProtoError::Risk { endpoint: "antispider".to_string(), until: Some(until_ms), }));
        let status: JobStatus = call_as(&env, profile.id, "study.start", json!({"course": "数据结构"})).await;
        assert_eq!(status.state, ContractRunState::Waiting); assert_eq!(status.waiting_reason, Some(PauseKind::Rate));
        assert_eq!(status.not_before, Some(1_760_000_120)); assert_eq!(env.count("SELECT COUNT(*) FROM captchas"), 0);
        let events = env .open_store() .events_after(profile.id, 0, Some(&status.run_id), 50) .unwrap();
        assert!(events .iter() .all(|event| event.event_type != "challenge.pending"));
        let run = env.open_store().run(&status.run_id).unwrap().unwrap(); assert_eq!(run.not_before, Some(1_760_000_120));
        assert_eq!(run.lease_owner, None); assert_eq!(run.lease_until, None);
    );
}

#[tokio::test]
async fn open_challenge_blocks_resume_until_exhausted_then_resumes() {
    stmts!(
        let env = Env::new("antispider-exhausted"); let profile = env.create_profile("13800002094", 1_760_000_000); push_course_and_chapter(&env);
        env.push_ok(&cards_html(&video_card(VIDEO_OBJECT, VIDEO_JOB, 60))); env.push_ok(&media_status_json(60));
        env.push_ok("<html><body>9010 请完成验证码</body></html>"); env.push_binary(antispider_png(), None);
        let status: JobStatus = call_as(&env, profile.id, "study.start", json!({"course": "数据结构"})).await; let run_id = status.run_id.clone();
        let pending = call(&env, profile.id, "captcha.pending", json!({"run": run_id})).await;
        let challenge_id = pending["challenges"][0]["id"].as_str().unwrap().to_string(); for attempt in 1..=2 { env.push(env.status(202, ""));
        let rejected = call_at( &env, Some(profile.id), "captcha.answer", captcha_answer_args(&challenge_id, "W3X8"), 1_760_000_000 + attempt, ) .await;
        assert_eq!(rejected["attempts"], attempt); assert_eq!(rejected["state"], "pending");
        } let pending = call_at( &env, Some(profile.id), "captcha.pending", json!({"run": run_id}), 1_760_000_003, ) .await;
        assert_eq!(pending["challenges"].as_array().unwrap().len(), 1);
        // challenge 仍开放且未过期时 resume 必须冲突，不触发新请求。
        let err = call_at_err( &env, Some(profile.id), "run.resume", json!({"run": run_id}), 1_760_000_003, ) .await;
        assert_eq!(err.code(), ErrorCode::Conflict);
        assert_eq!( env.replay .calls() .iter() .filter(|call| call.url.contains("multimedia/log")) .count(), 1 );
        // 第三次错答耗尽后 challenge 转 failed，不再属于开放 challenge；resume 只读新状态并新报一次。
        env.push(env.status(202, ""));
        let rejected = call_at( &env, Some(profile.id), "captcha.answer", captcha_answer_args(&challenge_id, "W3X8"), 1_760_000_004, ) .await;
        assert_eq!(rejected["attempts"], 3); assert_eq!(rejected["state"], "failed");
        let pending = call_at( &env, Some(profile.id), "captcha.pending", json!({"run": run_id}), 1_760_000_005, ) .await;
        assert_eq!(pending["challenges"].as_array().unwrap().len(), 0); env.push_ok(&media_status_json_dtoken("dtoken-study-fresh", 60));
        env.push_ok(r#"{"isPassed":true,"playTime":60,"duration":60}"#);
        let resumed: JobStatus = call_at_as( &env, Some(profile.id), "run.resume", json!({"run": run_id}), 1_760_000_005, ) .await;
        assert_eq!(resumed.state, ContractRunState::Done); assert_eq!(resumed.result.as_ref().unwrap()["passed"], 1);
        assert_eq!( env.replay .calls() .iter() .filter(|call| call.url.contains("multimedia/log")) .count(), 2, "旧 dtoken 不重报，观察到新 dtoken 才新报一次" );
    );
}

#[tokio::test]
async fn quiz_validate_captcha_binds_challenge_without_submit_and_resumes_to_submit() {
    stmts!(
        let env = Env::new("quiz-validate-antispider"); let profile = env.create_profile("13800002095", 1_760_000_000);
        let run_id = start_quiz_env(&env, profile.id, &quiz_choice_html()).await; env.push_ok(&quiz_choice_html()); env.push_ok(r#"{"status":2}"#);
        env.push_binary(antispider_png(), None);
        let status: JobStatus = call_as( &env, profile.id, "study.answer", json!({"run": run_id, "answers": choice_answers()}), ) .await;
        assert_eq!(status.state, ContractRunState::Waiting); assert_eq!(status.waiting_reason, Some(PauseKind::Captcha));
        assert_eq!( env.replay .calls() .iter() .filter(|call| call.url.contains("addStudentWorkNewWeb")) .count(), 0, "validate 返回 NeedCaptcha 时尚未交卷，不得 POST 提交" );
        assert_eq!(env.count("SELECT COUNT(*) FROM captchas"), 1); let run = env.open_store().run(&run_id).unwrap().unwrap();
        assert_eq!(run.state, RunState::Waiting); assert_eq!(run.lease_owner, None);
        let events = env .open_store() .events_after(profile.id, 0, Some(&run_id), 50) .unwrap();
        assert!(events .iter() .any(|event| event.event_type == "challenge.pending"));
        let pending = call(&env, profile.id, "captcha.pending", json!({"run": run_id})).await;
        let challenge_id = pending["challenges"][0]["id"].as_str().unwrap().to_string();
        assert_eq!( pending["challenges"][0]["payload"]["assets"][0]["role"], "image" );
        // 验证通过后 resume → waiting(answer)；答案未落库，重新 study.answer 才 validate+submit。
        env.push(env.status(302, ""));
        let accepted = call_at( &env, Some(profile.id), "captcha.answer", captcha_answer_args(&challenge_id, "Z9Q7"), 1_760_000_001, ) .await;
        assert_eq!(accepted["state"], "consumed");
        let resumed: JobStatus = call_at_as( &env, Some(profile.id), "run.resume", json!({"run": run_id}), 1_760_000_002, ) .await;
        assert_eq!(resumed.state, ContractRunState::Waiting); assert_eq!(resumed.waiting_reason, Some(PauseKind::Answer));
        env.push_ok(&quiz_choice_html()); env.push_ok(r#"{"status":3}"#); env.push_ok(r#"{"status":true}"#);
        env.push_ok(&cards_html( r#"{"jobid":"5001","isPassed":true,"property":{"module":"work"}}"#, ));
        let done: JobStatus = call_at_as( &env, Some(profile.id), "study.answer", json!({"run": run_id, "answers": choice_answers()}), 1_760_000_003, ) .await;
        assert_eq!(done.state, ContractRunState::Done);
        assert_eq!( env.replay .calls() .iter() .filter(|call| call.url.contains("addStudentWorkNewWeb")) .count(), 1, "整条链路只在新生成号上提交一次" );
        assert!(!env.scan_db_for("Z9Q7"));
    );
}

#[tokio::test]
async fn knowledge_cards_dedupe_and_use_reference_version() {
    let env = Env::new("cards-reference-version");
    let profile = env.create_profile("13800002051", 1_760_000_000);
    env.push_ok(&one_course());
    let created = invoke(
        &env,
        profile.id,
        "study.start",
        json!({"course": "数据结构", "detach": true}),
    )
    .await
    .unwrap();
    let run_id = created["run_id"].as_str().unwrap().to_string();
    env.push_ok(&chapter_html(&["1001"]));
    let noise = r#"{"job":false,"type":"video","objectId":"noise","jobid":"noise","property":{"module":"insertvideo","duration":60}}"#;
    let dup = video_card(VIDEO_OBJECT, VIDEO_JOB, 60);
    let second = video_card("bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb", "second-video-job", 30);
    env.push(ok(&cards_html(&format!("{noise},{dup}"))));
    env.push(ok(&cards_html(&format!("{noise},{dup},{second}"))));
    for _ in 0..5 {
        env.push(ok(&cards_html(noise)));
    }
    env.push_ok(&media_status_json(60));
    env.push_ok(r#"{"isPassed":true,"playTime":60,"duration":60}"#);
    env.push_ok(&media_status_json(30));
    env.push_ok(r#"{"isPassed":true,"playTime":30,"duration":30}"#);
    let done = drive_ok(&env, profile.id, &run_id, 1_760_000_000).await;
    assert_eq!(done.state, ContractRunState::Done);
    let result = done.result.as_ref().expect("结果");
    assert_eq!(
        (result["total"].as_u64(), result["passed"].as_u64()),
        (Some(2), Some(2)),
        "跨页重复视频卡去重后恰好两个任务点全部通过"
    );
    let calls: Vec<_> = env
        .replay
        .calls()
        .into_iter()
        .filter(|c| c.url.ends_with("/mooc-ans/knowledge/cards"))
        .collect();
    assert_eq!(calls.len(), 7);
    assert_eq!(calls[0].query_value("v"), "2025-0424-1038-3");
    for (index, call) in calls.iter().enumerate() {
        assert_eq!(call.query_value("num"), index.to_string());
    }
}

#[tokio::test]
async fn unopened_chapter_fails_closed_without_paging_and_marks_run_failed() {
    let env = Env::new("unopened-integration");
    let profile = env.create_profile("13800002052", 1_760_000_000);
    push_course_and_chapter(&env);
    env.push_ok("<html><body>该章节未开放</body></html>");
    let err = call_err(
        &env,
        profile.id,
        "study.start",
        json!({"course": "数据结构"}),
    )
    .await;
    assert_eq!(err.code(), ErrorCode::ParseDrift);
    assert_eq!(
        env.replay.call_count(),
        3,
        "只应请求课程、章节和 num=0 一页"
    );
    assert_eq!(card_calls(&env), 1);
    assert_eq!(
        env.count("SELECT COUNT(*) FROM runs WHERE state='failed'"),
        1
    );
    assert_eq!(intent_count(&env), 0);
}

#[test]
fn workid_card_jobid_from_property_and_audio_kind_distinguished() {
    let html = cards_html(
        r#"{"type":"workid","property":{"_jobid":"work-123","workid":"456"}},
           {"job":true,"type":"video","objectId":"video-obj","jobid":"v1","property":{"module":"insertvideo","duration":10}},
           {"job":true,"type":"video","objectId":"audio-obj","jobid":"a1","property":{"module":"insertaudio","duration":10}}"#,
    );
    let cards = xxt::proto::parse::cards::parse_knowledge_cards(&html).unwrap();
    assert_eq!(cards.len(), 3, "workid 无 job 不再被丢弃");
    assert_eq!(cards[0].jobid.as_deref(), Some("work-123"));
    let work_point = TaskPoint::from_card("1001", 0, &cards[0]).unwrap();
    assert_eq!(work_point.kind, TaskKind::Quiz);
    assert_eq!(work_point.jobid.as_deref(), Some("work-123"));
    assert!(work_point.key.contains("work-123"));
    let video_point = TaskPoint::from_card("1001", 1, &cards[1]).unwrap();
    let audio_point = TaskPoint::from_card("1001", 2, &cards[2]).unwrap();
    assert_eq!(video_point.kind, TaskKind::Video);
    assert_eq!(audio_point.kind, TaskKind::Audio);
}

#[tokio::test]
async fn card_parameters_passthrough_play_time_rt_and_optional_report_fields() {
    stmts!(
        let env = Env::new("card-param-passthrough"); let profile = env.create_profile("13800002053", 1_760_000_000); push_course_and_chapter(&env);
        let card = format!( r#"{{"job":true,"type":"video","objectId":"{VIDEO_OBJECT}","jobid":"{VIDEO_JOB}","otherInfo":"nodeId_1-cpi_100000002-rt_1&courseId=300000001","playTime":30000,"attDuration":60,"attDurationEnc":"att-enc","videoFaceCaptureEnc":"face-enc","property":{{"module":"insertvideo","duration":60}}}}"# );
        env.push_ok(&cards_html(&card)); env.push_ok(&media_status_json(60)); env.push_ok(r#"{"isPassed":true,"playTime":60,"duration":60}"#);
        let status: JobStatus = call_as(&env, profile.id, "study.start", json!({"course": "数据结构"})).await;
        assert_eq!(status.state, ContractRunState::Done); let calls = env.replay.calls();
        let report = calls .iter() .find(|call| call.url.contains("/mooc-ans/multimedia/log/a/")) .expect("应发出多媒体上报");
        let get = |name: &str| { report .query .iter() .find(|(key, _)| key == name) .map(|(_, value)| value.as_str()) .unwrap_or_default() };
        assert_eq!(get("playingTime"), "30", "playTime 毫秒转秒作为起点"); assert_eq!(get("rt"), "1", "otherInfo 的 -rt_1 映射 1");
        assert_eq!(get("attDuration"), "60"); assert_eq!(get("attDurationEnc"), "att-enc"); assert_eq!(get("videoFaceCaptureEnc"), "face-enc");
        assert_eq!(get("dtype"), "Video");
        let model = Report { clazz_id: "1122334", course_id: "23456789", job_id: VIDEO_JOB, object_id: VIDEO_OBJECT, user_id: "100000001", playing_secs: 30, duration_secs: 60, isdrag: 3, other_info: "nodeId_1-cpi_100000002-rt_1&courseId=300000001", };
        assert_eq!(get("enc"), model.enc(), "enc 仍按生起点 30s 计算"); let keys: Vec<&str> = report.query.iter().map(|(key, _)| key.as_str()).collect();
        assert_eq!( &keys[..16], &[ "clazzId", "playingTime", "duration", "clipTime", "objectId", "otherInfo", "courseId", "jobid", "userid", "isdrag", "view", "enc", "rt", "videoFaceCaptureEnc", "dtype", "_t" ] );
        assert_eq!(&keys[16..], &["attDuration", "attDurationEnc"]);
    );
}

async fn run_status_fallback_case(tag: &str, primary: ReplayReply) {
    let env = Env::new(tag);
    let profile = env.create_profile("13800002054", 1_760_000_000);
    push_course_and_chapter(&env);
    env.push_ok(&cards_html(&video_card(VIDEO_OBJECT, VIDEO_JOB, 60)));
    env.push(primary);
    env.push_ok(&media_status_json(60));
    env.push_ok(r#"{"isPassed":true,"playTime":60,"duration":60}"#);
    let status: JobStatus = call_as(
        &env,
        profile.id,
        "study.start",
        json!({"course": "数据结构"}),
    )
    .await;
    assert_eq!(status.state, ContractRunState::Done, "{tag}");
    let status_calls: Vec<_> = env
        .replay
        .calls()
        .into_iter()
        .filter(|call| call.url.contains("/ananas/status/"))
        .collect();
    assert_eq!(status_calls.len(), 2, "{tag}: 主 host 失败后只试一次备选");
    assert!(
        status_calls[0]
            .url
            .starts_with("https://mooc1.chaoxing.com/ananas/status/")
    );
    assert_eq!(
        status_calls[1].url,
        format!("https://mooc1-api.chaoxing.com/ananas/status/{VIDEO_OBJECT}")
    );
    let query = |call: &xxt::chaoxing::RecordedCall, name: &str| {
        call.query
            .iter()
            .find(|(key, _)| key == name)
            .map(|(_, value)| value.as_str().to_owned())
            .unwrap_or_default()
    };
    assert_eq!(query(&status_calls[1], "k"), "678");
    assert_eq!(query(&status_calls[1], "flag"), "normal");
    let dc = query(&status_calls[1], "_dc");
    assert!(
        !dc.is_empty() && dc.chars().all(|ch| ch.is_ascii_digit()),
        "_dc={dc}"
    );
    assert_eq!(
        status_calls[1].referer.as_deref(),
        Some(knowledge_cards_url_for_test().as_str()),
        "备选仍带任务卡 Referer"
    );
}

fn knowledge_cards_url_for_test() -> String {
    "https://mooc1.chaoxing.com/mooc-ans/knowledge/cards?clazzid=1122334&courseid=23456789&knowledgeid=1001&num=0&ut=s&cpi=99&v=2025-0424-1038-3&mooc2=1".to_string()
}

fn status_reply(code: u16, body: &str) -> ReplayReply {
    ReplayReply::Response(Response {
        status: code,
        location: None,
        body: body.to_string(),
        set_cookies: Vec::new(),
    })
}

#[tokio::test]
async fn ananas_status_falls_back_to_api_host_only_on_explicit_unavailability() {
    run_status_fallback_case("status-404", status_reply(404, "not found")).await;
    run_status_fallback_case("status-405", status_reply(405, "method")).await;
    run_status_fallback_case(
        "status-refused",
        ReplayReply::Error(ProtoError::Transport("连接被拒绝".to_string())),
    )
    .await;
}

#[tokio::test]
async fn ananas_status_does_not_fallback_on_uncertain_failures() {
    stmts!(for (tag, reply, expected) in [
        (
            "status-500",
            status_reply(500, "oops"),
            ErrorCode::ParseDrift,
        ),
        (
            "status-timeout",
            ReplayReply::Error(ProtoError::Transport("request timed out".to_string())),
            ErrorCode::Transport,
        ),
    ] {
        let env = Env::new(tag);
        let profile = env.create_profile("13800002055", 1_760_000_000);
        push_course_and_chapter(&env);
        env.push_ok(&cards_html(&video_card(VIDEO_OBJECT, VIDEO_JOB, 60)));
        env.push(reply);
        let err = call_err(
            &env,
            profile.id,
            "study.start",
            json!({"course": "数据结构"}),
        )
        .await;
        assert_eq!(err.code(), expected, "{tag}");
        let calls = env.replay.calls();
        assert_eq!(
            calls
                .iter()
                .filter(|call| call.url.contains("/ananas/status/"))
                .count(),
            1,
            "{tag}: 不确定失败不切备选也不重试"
        );
        assert!(
            calls
                .iter()
                .all(|call| !call.url.contains("mooc1-api.chaoxing.com"))
        );
    });
}

#[tokio::test]
async fn multimedia_log_never_switches_host_or_replays_after_uncertain_failure() {
    stmts!(for (tag, reply, expect_waiting) in [
        (
            "log-timeout",
            ReplayReply::Error(ProtoError::Transport("request timed out".to_string())),
            false,
        ),
        ("log-500", status_reply(500, "oops"), true),
        ("log-unknown-200", ok("not-json"), false),
    ] {
        let env = Env::new(tag);
        let profile = env.create_profile("13800002056", 1_760_000_000);
        push_course_and_chapter(&env);
        env.push_ok(&cards_html(&video_card(VIDEO_OBJECT, VIDEO_JOB, 60)));
        env.push_ok(&media_status_json(60));
        env.push(reply);
        let result = invoke(
            &env,
            profile.id,
            "study.start",
            json!({"course": "数据结构"}),
        )
        .await;
        if expect_waiting {
            let status: JobStatus = serde_json::from_value(result.unwrap()).unwrap();
            assert_eq!(status.waiting_reason, Some(PauseKind::Rate), "{tag}");
        } else {
            assert!(result.is_err(), "{tag}: 不确定写失败必须失败");
        }
        let calls = env.replay.calls();
        let reports: Vec<_> = calls
            .iter()
            .filter(|call| call.url.contains("multimedia/log"))
            .collect();
        assert_eq!(reports.len(), 1, "{tag}: 写请求只发一次，不重放");
        assert!(
            reports[0].url.starts_with("https://mooc1.chaoxing.com/"),
            "{tag}"
        );
        assert!(
            calls
                .iter()
                .all(|call| !call.url.contains("mooc1-api.chaoxing.com")),
            "{tag}"
        );
    });
}

trait QueryValue {
    fn query_value(&self, name: &str) -> String;
}

impl QueryValue for xxt::chaoxing::RecordedCall {
    fn query_value(&self, name: &str) -> String {
        self.query
            .iter()
            .find(|(key, _)| key == name)
            .map(|(_, value)| value.clone())
            .unwrap_or_default()
    }
}

#[tokio::test]
async fn quiz_recheck_after_accept_failure_or_missing_verdict_stays_read_only_unknown() {
    stmts!(
        // 缺 isPassed：POST Accepted 后回查无法判读 → failed(WriteUnknown) + intent=unknown，不重放。
        let env = Env::new("quiz-recheck-unknown"); let profile = env.create_profile("13800002101", 1_760_000_000);
        let run_id = start_quiz_env(&env, profile.id, &quiz_choice_html()).await; env.push_ok(&quiz_choice_html()); env.push_ok(r#"{"status":3}"#);
        env.push_ok(r#"{"status":true}"#); env.push(ok(&cards_html(&quiz_card(QUIZ_JOB))));
        let failed: JobStatus = call_as( &env, profile.id, "study.answer", json!({"run": run_id, "answers": choice_answers()}), ) .await;
        assert_eq!(failed.state, ContractRunState::Failed); let conn = rusqlite::Connection::open(&env.db_path).unwrap();
        let (state, response_ref): (String, String) = conn .query_row("SELECT state, response_ref FROM write_intents", [], |row| { Ok((row.get(0)?, row.get(1)?)) }) .unwrap();
        assert_eq!(state, "unknown"); assert_eq!(response_ref, "submit:unknown");
        let post_count = |env: &Env| { env.replay .calls() .iter() .filter(|call| call.url.contains("addStudentWorkNewWeb")) .count() };
        assert_eq!(post_count(&env), 1); assert_eq!( env.count("SELECT COUNT(*) FROM write_intents"), 1, "回查失败不得新增生成号或写意图" );
        // 新 run 对同一课程/任务点再提交：写意图未知时拒绝 gen+1，也不发第二次 POST。
        env.push_ok(&one_course()); env.push_ok(&chapter_html(&["1001"])); env.push_ok(&cards_html(&quiz_card(QUIZ_JOB)));
        env.push_ok(&quiz_choice_html()); let created = call(&env, profile.id, "study.start", json!({"course": "数据结构"})).await;
        let run2 = created["run_id"].as_str().unwrap().to_string();
        let err = call_err( &env, profile.id, "study.answer", json!({"run": run2, "answers": choice_answers()}), ) .await;
        assert_eq!(err.code(), ErrorCode::Conflict); assert_eq!(post_count(&env), 1); assert_eq!(env.count("SELECT COUNT(*) FROM write_intents"), 1);
        assert_eq!( env.count("SELECT COUNT(*) FROM write_intents WHERE business_key LIKE '%:1'"), 1 );
        // 再次 reconcile 仍缺 isPassed：保持 failed(WriteUnknown)，不重发旧写。
        env.push(ok(&cards_html(&quiz_card(QUIZ_JOB)))); let still: JobStatus = call_as(&env, profile.id, "run.resume", json!({"run": run_id})).await;
        assert_eq!(still.state, ContractRunState::Failed); assert_eq!(post_count(&env), 1);
        assert_eq!( env.count("SELECT COUNT(*) FROM write_intents WHERE state = 'unknown'"), 1 );
        // isPassed=true 后只读回查确认通过；仍无第二次 POST。
        env.push(ok(&cards_html( r#"{"jobid":"5001","isPassed":true,"property":{"module":"work"}}"#, )));
        let done: JobStatus = call_as(&env, profile.id, "run.resume", json!({"run": run_id})).await; assert_eq!(done.state, ContractRunState::Done);
        assert_eq!(done.result.as_ref().unwrap()["passed"], 1); assert_eq!(post_count(&env), 1);
        assert_eq!( env.count("SELECT COUNT(*) FROM write_intents WHERE state = 'confirmed'"), 1 );
        // 回查本身报错（Auth）：同样先落 unknown，不重发；只读回查恢复后确认通过。
        let env2 = Env::new("quiz-recheck-error"); let profile2 = env2.create_profile("13800002102", 1_760_000_000);
        let run3 = start_quiz_env(&env2, profile2.id, &quiz_choice_html()).await; env2.push_ok(&quiz_choice_html()); env2.push_ok(r#"{"status":3}"#);
        env2.push_ok(r#"{"status":true}"#); env2.push(ReplayReply::Error(ProtoError::Auth));
        let out = invoke( &env2, profile2.id, "study.answer", json!({"run": run3, "answers": choice_answers()}), ) .await .unwrap();
        let failed: JobStatus = serde_json::from_value(out).unwrap(); assert_eq!(failed.state, ContractRunState::Failed);
        let conn2 = rusqlite::Connection::open(&env2.db_path).unwrap();
        let (state, response_ref): (String, String) = conn2 .query_row("SELECT state, response_ref FROM write_intents", [], |row| { Ok((row.get(0)?, row.get(1)?)) }) .unwrap();
        assert_eq!(state, "unknown"); assert_eq!(response_ref, "submit:unknown");
        assert_eq!( env2.replay .calls() .iter() .filter(|call| call.url.contains("addStudentWorkNewWeb")) .count(), 1 );
        env2.push(ok(&cards_html( r#"{"jobid":"5001","isPassed":true,"property":{"module":"work"}}"#, )));
        let done = invoke(&env2, profile2.id, "run.resume", json!({"run": run3})) .await .unwrap();
        let done: JobStatus = serde_json::from_value(done).unwrap(); assert_eq!(done.state, ContractRunState::Done);
        assert_eq!( env2.replay .calls() .iter() .filter(|call| call.url.contains("addStudentWorkNewWeb")) .count(), 1 );
    );
}

#[tokio::test]
async fn quiz_waiting_captcha_unknown_resume_only_reconciles_cards() {
    stmts!(
        let env = Env::new("quiz-submit-captcha-resume"); let profile = env.create_profile("13800002103", 1_760_000_000);
        let run_id = start_quiz_env(&env, profile.id, &quiz_choice_html()).await; env.push_ok(&quiz_choice_html()); env.push_ok(r#"{"status":3}"#);
        env.push(ReplayReply::Error(ProtoError::Captcha { endpoint: "mooc-ans/work/submit".to_string(), }));
        let waiting: JobStatus = call_as( &env, profile.id, "study.answer", json!({"run": run_id, "answers": choice_answers()}), ) .await;
        assert_eq!(waiting.state, ContractRunState::Waiting); assert_eq!(waiting.waiting_reason, Some(PauseKind::Captcha));
        assert_eq!(env.count("SELECT COUNT(*) FROM captchas"), 0);
        let card_calls = || { env.replay .calls() .iter() .filter(|call| call.url.ends_with("/mooc-ans/knowledge/cards")) .count() };
        let before_resume = card_calls();
        let post_count = || { env.replay .calls() .iter() .filter(|call| call.url.contains("addStudentWorkNewWeb")) .count() };
        assert_eq!(post_count(), 1);
        let answer_waits = || { env.open_store() .events_after(profile.id, 0, Some(&run_id), 100) .unwrap() .iter() .filter(|event| { event.event_type == "run.waiting" && event.payload.contains("\"answer\"") }) .count() };
        let before_answer_waits = answer_waits();
        // 卡缺 isPassed：只读对账无法判定，保持 waiting(captcha)，绝不改成 waiting(answer)。
        env.push(ok(&cards_html(&quiz_card(QUIZ_JOB))));
        let still: JobStatus = call_at_as( &env, Some(profile.id), "run.resume", json!({"run": run_id}), 1_760_000_001, ) .await;
        assert_eq!(still.state, ContractRunState::Waiting); assert_eq!(still.waiting_reason, Some(PauseKind::Captcha));
        assert_eq!(card_calls(), before_resume + 1); assert_eq!(post_count(), 1);
        assert_eq!( env.count("SELECT COUNT(*) FROM write_intents WHERE state = 'unknown'"), 1 );
        assert_eq!( answer_waits(), before_answer_waits, "只读对账未确认前不得落 waiting(answer)" );
        // 回查到 isPassed=true 才确认完成，仍不重发 POST。
        env.push(ok(&cards_html( r#"{"jobid":"5001","isPassed":true,"property":{"module":"work"}}"#, )));
        let done: JobStatus = call_at_as( &env, Some(profile.id), "run.resume", json!({"run": run_id}), 1_760_000_002, ) .await;
        assert_eq!(done.state, ContractRunState::Done); assert_eq!(card_calls(), before_resume + 2); assert_eq!(post_count(), 1);
        assert_eq!( env.count("SELECT COUNT(*) FROM write_intents WHERE state = 'confirmed'"), 1 );
    );
}

#[tokio::test]
async fn quiz_worker_running_unknown_with_open_challenge_rechecks_cards_read_only() {
    stmts!(
        let env = Env::new("quiz-running-unknown-open-challenge"); let profile = env.create_profile("13800002105", 1_760_000_000);
        let run_id = start_quiz_env(&env, profile.id, &quiz_choice_html()).await; env.push_ok(&quiz_choice_html()); env.push_ok(r#"{"status":2}"#);
        env.push_binary(antispider_png(), None);
        let waiting: JobStatus = call_as( &env, profile.id, "study.answer", json!({"run": run_id, "answers": choice_answers()}), ) .await;
        assert_eq!(waiting.state, ContractRunState::Waiting); assert_eq!(waiting.waiting_reason, Some(PauseKind::Captcha));
        assert_eq!( env.count("SELECT COUNT(*) FROM captchas WHERE state = 'pending'"), 1 );
        // 模拟“提交 POST 结果未知”且 run 仍绑定开放 challenge，由 worker 直接认领 running 推进。
        { let conn = rusqlite::Connection::open(&env.db_path).unwrap(); let run = env.open_store().run(&run_id).unwrap().unwrap();
        let checkpoint: Value = serde_json::from_str(&run.checkpoint).unwrap(); let course_id = checkpoint["course"]["course_id"].as_str().unwrap();
        let task_point_key = checkpoint["quiz"]["task_point_key"].as_str().unwrap(); let key = format!("study:{course_id}:{task_point_key}:1");
        conn.execute( "INSERT INTO write_intents(profile_id, business_key, run_id, step_key, request_digest, state, response_ref, created_at, confirmed_at) VALUES (?1, ?2, ?3, ?4, 'digest', 'unknown', 'submit:captcha', 1760000000, NULL)", rusqlite::params![profile.id, key, run_id, format!("quiz:{task_point_key}")], ) .unwrap();
        } let card_calls = || { env.replay .calls() .iter() .filter(|call| call.url.ends_with("/mooc-ans/knowledge/cards")) .count() };
        let post_count = || { env.replay .calls() .iter() .filter(|call| call.url.contains("addStudentWorkNewWeb")) .count() };
        let before_cards = card_calls(); let owner = "worker-open-challenge"; let now = 1_760_000_001; let mut ctx = env.context(now);
        { let mut runs = xxt::kernel::runs::Runs::new(&mut ctx.store, &ctx.config.notify); runs.resume_waiting(&run_id, owner, 30, now).unwrap(); }
        // 目标页缺 isPassed：只读对账无法判定，保持 waiting(captcha) 与开放 challenge。
        env.push(ok(&cards_html(&quiz_card(QUIZ_JOB))));
        let still = run_study_with( &mut ctx, profile.id, &run_id, owner, &wait_options(Arc::new(RecordingSleeper::new()), None), ) .await .unwrap();
        assert_eq!(still.state, ContractRunState::Waiting); assert_eq!(still.waiting_reason, Some(PauseKind::Captcha));
        assert_eq!(card_calls(), before_cards + 1, "只请求目标页一次"); assert_eq!(post_count(), 0, "只读对账不得重放提交");
        assert_eq!( env.count("SELECT COUNT(*) FROM captchas WHERE state = 'pending'"), 1 );
        assert_eq!( env.count("SELECT COUNT(*) FROM write_intents WHERE state = 'unknown'"), 1 );
        // 再次由 worker 只读对账：目标页确认 isPassed=true 后完成，仍不重放提交。
        let now = 1_760_000_002; let mut ctx = env.context(now); { let mut runs = xxt::kernel::runs::Runs::new(&mut ctx.store, &ctx.config.notify);
        runs.resume_waiting(&run_id, owner, 30, now).unwrap();
        } env.push(ok(&cards_html( r#"{"jobid":"5001","isPassed":true,"property":{"module":"work"}}"#, )));
        let done = run_study_with( &mut ctx, profile.id, &run_id, owner, &wait_options(Arc::new(RecordingSleeper::new()), None), ) .await .unwrap();
        assert_eq!(done.state, ContractRunState::Done); assert_eq!(card_calls(), before_cards + 2); assert_eq!(post_count(), 0);
        assert_eq!( env.count("SELECT COUNT(*) FROM write_intents WHERE state = 'confirmed'"), 1 );
        assert_eq!( env.count("SELECT COUNT(*) FROM captchas WHERE state = 'pending'"), 1 );
    );
}

#[tokio::test]
async fn quiz_validate_captcha_image_failure_conflict_or_pause_without_empty_captcha() {
    stmts!(
        // 取图成功但内容非法：Conflict 上抛并失败关闭，不建空 challenge/不落空 waiting(captcha)。
        let env = Env::new("quiz-validate-image-invalid"); let profile = env.create_profile("13800002104", 1_760_000_000);
        let run_id = start_quiz_env(&env, profile.id, &quiz_choice_html()).await; env.push_ok(&quiz_choice_html()); env.push_ok(r#"{"status":2}"#);
        env.push(ok("<html>not png</html>"));
        let err = call_err( &env, profile.id, "study.answer", json!({"run": run_id, "answers": choice_answers()}), ) .await;
        assert_eq!(err.code(), ErrorCode::Conflict); assert_eq!(env.count("SELECT COUNT(*) FROM captchas"), 0);
        assert_eq!( env.replay .calls() .iter() .filter(|call| call.url.contains("addStudentWorkNewWeb")) .count(), 0, "取图失败不得提交" );
        let run = env.open_store().run(&run_id).unwrap().unwrap(); assert_eq!(run.state, RunState::Failed);
        assert_ne!(run.waiting_reason, Some(WaitingReason::Captcha));
        let events = env .open_store() .events_after(profile.id, 0, Some(&run_id), 50) .unwrap();
        assert!(events .iter() .all(|event| event.event_type != "challenge.pending"));
        assert_eq!( env.count("SELECT COUNT(*) FROM write_intents"), 0, "取图失败发生在登记写意图之前" );
        // 取图 401 → waiting(auth)，不建空 challenge。
        let env = Env::new("quiz-validate-image-401"); let profile = env.create_profile("13800002105", 1_760_000_000);
        let run_id = start_quiz_env(&env, profile.id, &quiz_choice_html()).await; env.push_ok(&quiz_choice_html()); env.push_ok(r#"{"status":2}"#);
        env.push(env.status(401, "login required"));
        let status: JobStatus = call_as( &env, profile.id, "study.answer", json!({"run": run_id, "answers": choice_answers()}), ) .await;
        assert_eq!(status.state, ContractRunState::Waiting); assert_eq!(status.waiting_reason, Some(PauseKind::Auth));
        assert_eq!(env.count("SELECT COUNT(*) FROM captchas"), 0);
        let events = env .open_store() .events_after(profile.id, 0, Some(&run_id), 50) .unwrap();
        assert!(events .iter() .all(|event| event.event_type != "challenge.pending"));
        // 取图遇风控退避 → waiting(rate)，not_before 按 until 向上取整。
        let env = Env::new("quiz-validate-image-risk"); let profile = env.create_profile("13800002106", 1_760_000_000);
        let run_id = start_quiz_env(&env, profile.id, &quiz_choice_html()).await; env.push_ok(&quiz_choice_html()); env.push_ok(r#"{"status":2}"#);
        let until_ms = (1_760_000_000i64 + 120) * 1_000;
        env.push(ReplayReply::Error(ProtoError::Risk { endpoint: "antispider".to_string(), until: Some(until_ms), }));
        let status: JobStatus = call_as( &env, profile.id, "study.answer", json!({"run": run_id, "answers": choice_answers()}), ) .await;
        assert_eq!(status.state, ContractRunState::Waiting); assert_eq!(status.waiting_reason, Some(PauseKind::Rate));
        assert_eq!(status.not_before, Some(1_760_000_120)); assert_eq!(env.count("SELECT COUNT(*) FROM captchas"), 0);
        let events = env .open_store() .events_after(profile.id, 0, Some(&run_id), 50) .unwrap();
        assert!(events .iter() .all(|event| event.event_type != "challenge.pending"));
    );
}

#[tokio::test]
async fn quiz_pass_event_failure_rolls_back_intent_and_checkpoint_together() {
    stmts!(
        let env = Env::new("quiz-atomic-done-event"); let profile = env.create_profile("13800002043", 1_760_000_000);
        let run_id = start_quiz_env(&env, profile.id, &quiz_choice_html()).await; env.push_ok(&quiz_choice_html()); env.push_ok(r#"{"status":3}"#);
        env.push_ok(r#"{"status":true}"#); env.push(ok(&cards_html( r#"{"jobid":"5001","isPassed":true,"property":{"module":"work"}}"#, )));
        // 在事务写入 run.done 时注入存储失败：确认意图、checkpoint 推进、done 状态必须一起回滚。
        let conn = rusqlite::Connection::open(&env.db_path).unwrap();
        conn.execute_batch( "CREATE TRIGGER inject_run_done_failure BEFORE INSERT ON events WHEN NEW.type = 'run.done' BEGIN SELECT RAISE(ABORT, 'injected run.done failure'); END;", ) .unwrap();
        drop(conn); let err = call_err( &env, profile.id, "study.answer", json!({"run": run_id, "answers": choice_answers()}), ) .await;
        assert_ne!( err.code(), ErrorCode::WriteUnknown, "收尾失败不能伪装成写结果未知" );
        assert_eq!( env.count("SELECT COUNT(*) FROM write_intents WHERE state = 'confirmed'"), 0, "事务回滚后不得留下 confirmed 意图" );
        let intent_state: (String, String) = rusqlite::Connection::open(&env.db_path) .unwrap() .query_row("SELECT state, response_ref FROM write_intents", [], |row| { Ok((row.get(0)?, row.get(1)?)) }) .unwrap();
        assert_eq!( intent_state.0, "unknown", "持久化事务失败后应保留可对账的未知意图" ); assert_eq!(intent_state.1, "commit:unknown"); let store = env.open_store();
        let run = store.run(&run_id).unwrap().unwrap(); assert_eq!(run.state, RunState::Running); assert_eq!(run.waiting_reason, None);
        assert_eq!(run.result, None); assert_eq!( run.lease_owner, None, "恢复后必须释放租约以便 resume/worker 接管" ); assert_eq!(run.lease_until, None);
        let checkpoint: Value = serde_json::from_str(&run.checkpoint).unwrap(); assert_eq!( checkpoint["current"], 0, "失败时不得推进 checkpoint 到下一个任务点" );
        assert_eq!(checkpoint["task_points"][0]["status"], "pending"); assert_eq!(checkpoint["phase"], "quiz_captcha");
        let events = env .open_store() .events_after(profile.id, 0, Some(&run_id), 50) .unwrap();
        assert!(events.iter().all(|event| event.event_type != "run.done"));
        let post_count = || { env.replay .calls() .iter() .filter(|call| call.url.contains("addStudentWorkNewWeb")) .count() };
        let card_calls = || { env.replay .calls() .iter() .filter(|call| call.url.ends_with("/mooc-ans/knowledge/cards")) .count() };
        assert_eq!(post_count(), 1); let before_cards = card_calls();
        // 去掉瞬时故障后：run resume 只读回查任务卡确认通过并原子提交 confirmed + Done，
        // 全程不得重发第二次 POST。
        { let conn = rusqlite::Connection::open(&env.db_path).unwrap(); conn.execute_batch("DROP TRIGGER inject_run_done_failure;") .unwrap();
        } env.push(ok(&cards_html( r#"{"jobid":"5001","isPassed":true,"property":{"module":"work"}}"#, )));
        let status: JobStatus = call_as(&env, profile.id, "run.resume", json!({"run": run_id})).await;
        assert_eq!(status.state, ContractRunState::Done); assert_eq!(status.result.as_ref().unwrap()["passed"], 1);
        assert_eq!(post_count(), 1, "只读对账不得重发旧提交"); assert!(card_calls() > before_cards, "resume 应只读请求任务卡");
        let conn = rusqlite::Connection::open(&env.db_path).unwrap();
        let (state, response_ref): (String, String) = conn .query_row("SELECT state, response_ref FROM write_intents", [], |row| { Ok((row.get(0)?, row.get(1)?)) }) .unwrap();
        assert_eq!(state, "confirmed"); assert_eq!(response_ref, "reconcile:cards_passed"); let store = env.open_store();
        let run = store.run(&run_id).unwrap().unwrap(); assert_eq!(run.state, RunState::Done);
        let checkpoint: Value = serde_json::from_str(&run.checkpoint).unwrap(); assert_eq!(checkpoint["current"], 1);
        assert_eq!(checkpoint["task_points"][0]["status"], "passed");
    );
}

#[tokio::test]
async fn quiz_pass_run_update_failure_rolls_back_confirmed_intent_and_checkpoint() {
    stmts!(
        let env = Env::new("quiz-atomic-run-update"); let profile = env.create_profile("13800002044", 1_760_000_000);
        let cards = format!("{},{}", quiz_card("5001"), quiz_card("5002")); push_course_and_chapter(&env); env.push_ok(&cards_html(&cards));
        env.push_ok(&quiz_choice_html()); let started: StudyStartOutput = call_as(&env, profile.id, "study.start", json!({"course": "数据结构"})).await;
        let StudyStartOutput::QuestionSet(set) = started else { panic!("应返回首个 quiz 的 question-set"); }; let run_id = set.run_id.unwrap();
        env.push_ok(&quiz_choice_html()); env.push_ok(r#"{"status":3}"#); env.push_ok(r#"{"status":true}"#);
        env.push(ok(&cards_html( r#"{"jobid":"5001","isPassed":true,"property":{"module":"work"}},{"jobid":"5002","isPassed":false,"property":{"module":"work"}}"#, )));
        // 多任务点路径在同一事务里确认意图并把 run 写回 running + 下一个 checkpoint；
        // 注入该 UPDATE 失败，确认意图与 checkpoint 都必须回滚。
        let conn = rusqlite::Connection::open(&env.db_path).unwrap();
        conn.execute_batch( "CREATE TRIGGER inject_commit_run_failure BEFORE UPDATE ON runs WHEN NEW.state = 'running' AND NEW.checkpoint LIKE '%\"phase\":\"run\"%' AND OLD.checkpoint LIKE '%\"phase\":\"quiz_submit\"%' BEGIN SELECT RAISE(ABORT, 'injected commit_pass run update failure'); END;", ) .unwrap();
        drop(conn); call_err( &env, profile.id, "study.answer", json!({"run": run_id, "answers": choice_answers()}), ) .await;
        assert_eq!( env.count("SELECT COUNT(*) FROM write_intents WHERE state = 'confirmed'"), 0, "run 更新失败时不得保留 confirmed 意图" );
        let conn = rusqlite::Connection::open(&env.db_path).unwrap();
        let (intent_state, response_ref): (String, String) = conn .query_row("SELECT state, response_ref FROM write_intents", [], |row| { Ok((row.get(0)?, row.get(1)?)) }) .unwrap();
        assert_eq!(intent_state, "unknown", "事务失败后不得把写意图落成 failed"); assert_eq!(response_ref, "commit:unknown"); drop(conn);
        let store = env.open_store(); let run = store.run(&run_id).unwrap().unwrap(); assert_eq!(run.state, RunState::Running);
        assert_eq!(run.result, None); assert_eq!(run.lease_owner, None); let checkpoint: Value = serde_json::from_str(&run.checkpoint).unwrap();
        assert_eq!(checkpoint["current"], 0); assert_eq!(checkpoint["task_points"][0]["status"], "pending");
        assert_eq!(checkpoint["task_points"][1]["status"], "pending"); assert_eq!(checkpoint["phase"], "quiz_captcha");
        let post_count = || { env.replay .calls() .iter() .filter(|call| call.url.contains("addStudentWorkNewWeb")) .count() };
        assert_eq!(post_count(), 1);
        // 去掉瞬时故障后只读回查显示未通过：不得伪造通过，也不得重发 POST。
        { let conn = rusqlite::Connection::open(&env.db_path).unwrap(); conn.execute_batch("DROP TRIGGER inject_commit_run_failure;") .unwrap();
        } env.push(ok(&cards_html( r#"{"jobid":"5001","isPassed":false,"property":{"module":"work"}},{"jobid":"5002","isPassed":false,"property":{"module":"work"}}"#, )));
        let status: JobStatus = call_as(&env, profile.id, "run.resume", json!({"run": run_id})).await;
        assert_eq!(status.state, ContractRunState::Waiting); assert_eq!(status.waiting_reason, Some(PauseKind::Answer));
        assert_eq!(post_count(), 1, "只读回查未通过时不得重发提交"); let conn = rusqlite::Connection::open(&env.db_path).unwrap();
        let (intent_state, response_ref): (String, String) = conn .query_row("SELECT state, response_ref FROM write_intents", [], |row| { Ok((row.get(0)?, row.get(1)?)) }) .unwrap();
        assert_eq!(intent_state, "failed"); assert_eq!(response_ref, "reconcile:cards_not_passed"); let store = env.open_store();
        let run = store.run(&run_id).unwrap().unwrap(); assert_eq!(run.state, RunState::Waiting); assert_eq!(run.result, None, "未通过不得写完成结果");
        let checkpoint: Value = serde_json::from_str(&run.checkpoint).unwrap(); assert_eq!(checkpoint["current"], 0);
        assert_eq!(checkpoint["task_points"][0]["status"], "pending"); let events = store .events_after(profile.id, 0, Some(&run_id), 50) .unwrap();
        assert!(events.iter().all(|event| event.event_type != "run.done"));
    );
}

#[tokio::test]
async fn captcha_unknown_reconcile_continues_to_next_task_point_via_resume_or_worker() {
    stmts!(for (via_resume, tag, phone) in [
        (true, "quiz-captcha-reconcile-continue", "13800002042"),
        (false, "quiz-worker-captcha-continue", "13800002048"),
    ] {
        let env = Env::new(tag);
        let profile = env.create_profile(phone, 1_760_000_000);
        let cards = format!("{},{}", quiz_card("5001"), quiz_card("5002"));
        push_course_and_chapter(&env);
        env.push_ok(&cards_html(&cards));
        env.push_ok(&quiz_choice_html());
        let started: StudyStartOutput = call_as(
            &env,
            profile.id,
            "study.start",
            json!({"course": "数据结构"}),
        )
        .await;
        let StudyStartOutput::QuestionSet(set) = started else {
            panic!("应返回首个 quiz 的 question-set");
        };
        let run_id = set.run_id.unwrap();
        env.push_ok(&quiz_choice_html());
        env.push_ok(r#"{"status":3}"#);
        env.push_ok("<html><body>错误码 9010：请完成验证码校验</body></html>");
        let waiting: JobStatus = call_as(
            &env,
            profile.id,
            "study.answer",
            json!({"run": run_id, "answers": choice_answers()}),
        )
        .await;
        assert_wait(&waiting, PauseKind::Captcha);
        assert_eq!(post_count(&env), 1);
        check_cards(
            &env,
            r#"{"jobid":"5001","isPassed":true,"property":{"module":"work"}},{"jobid":"5002","isPassed":false,"property":{"module":"work"}}"#,
        );
        env.push_ok(&quiz_choice_html_for_second());
        let status: JobStatus = if via_resume {
            call_as(&env, profile.id, "run.resume", json!({"run": run_id})).await
        } else {
            drive_ok(&env, profile.id, &run_id, 1_760_000_001).await
        };
        assert_wait(&status, PauseKind::Answer);
        assert_eq!(post_count(&env), 1, "只读对账不得重发旧提交");
        let run = run_row(&env, &run_id);
        assert_eq!(run.state, RunState::Waiting);
        assert_eq!(run.lease_owner, None);
        let checkpoint = cp(&env, &run_id);
        assert_eq!(checkpoint["current"], 1);
        assert_eq!(checkpoint["task_points"][0]["status"], "passed");
        assert_eq!(checkpoint["task_points"][1]["status"], "pending");
        assert_eq!(checkpoint["phase"], "quiz_wait");
        assert_eq!(checkpoint["quiz"]["task_point_key"], "quiz:1001:5002");
        assert_eq!(
            env.count("SELECT COUNT(*) FROM write_intents WHERE state = 'confirmed'"),
            1
        );
        assert!(
            env.replay
                .calls()
                .iter()
                .any(|call| call.url.contains("workId=5002"))
        );
    });
}

#[tokio::test]
async fn quiz_commit_pass_failure_resume_read_only_confirms_without_repost() {
    stmts!(
        let env = Env::new("quiz-commit-pass-recover"); let profile = env.create_profile("13800002047", 1_760_000_000);
        let run_id = start_quiz_env(&env, profile.id, &quiz_choice_html()).await; env.push_ok(&quiz_choice_html()); env.push_ok(r#"{"status":3}"#);
        env.push_ok(r#"{"status":true}"#); env.push(ok(&cards_html( r#"{"jobid":"5001","isPassed":true,"property":{"module":"work"}}"#, )));
        // 平台已确认通过，但 commit_pass 推进 checkpoint 时事务失败。
        let conn = rusqlite::Connection::open(&env.db_path).unwrap();
        conn.execute_batch( "CREATE TRIGGER inject_commit_pass_update_failure BEFORE UPDATE ON runs WHEN NEW.checkpoint LIKE '%\"phase\":\"run\"%' AND OLD.checkpoint LIKE '%\"phase\":\"quiz_submit\"%' BEGIN SELECT RAISE(ABORT, 'injected commit_pass update failure'); END;", ) .unwrap();
        drop(conn); let err = call_err( &env, profile.id, "study.answer", json!({"run": run_id, "answers": choice_answers()}), ) .await;
        assert_ne!( err.code(), ErrorCode::WriteUnknown, "本地事务失败不能伪装成写结果未知" );
        let post_count = || { env.replay .calls() .iter() .filter(|call| call.url.contains("addStudentWorkNewWeb")) .count() };
        let card_calls = || { env.replay .calls() .iter() .filter(|call| call.url.ends_with("/mooc-ans/knowledge/cards")) .count() };
        assert_eq!(post_count(), 1); let conn = rusqlite::Connection::open(&env.db_path).unwrap();
        let (intent_state, response_ref): (String, String) = conn .query_row("SELECT state, response_ref FROM write_intents", [], |row| { Ok((row.get(0)?, row.get(1)?)) }) .unwrap();
        assert_ne!(intent_state, "failed"); assert_eq!(intent_state, "unknown"); assert_eq!(response_ref, "commit:unknown"); drop(conn);
        let store = env.open_store(); let run = store.run(&run_id).unwrap().unwrap(); assert_ne!(run.state, RunState::Failed);
        assert_eq!(run.state, RunState::Running); assert_eq!(run.lease_owner, None);
        let checkpoint: Value = serde_json::from_str(&run.checkpoint).unwrap(); assert_eq!(checkpoint["current"], 0);
        assert_eq!(checkpoint["task_points"][0]["status"], "pending"); assert_eq!(checkpoint["phase"], "quiz_captcha");
        let before_cards = card_calls();
        // 故障消失后 run resume 只读回查任务卡：确认通过后恢复 confirmed/Done，POST 仍为一次。
        { let conn = rusqlite::Connection::open(&env.db_path).unwrap();
        conn.execute_batch("DROP TRIGGER inject_commit_pass_update_failure;") .unwrap();
        } env.push(ok(&cards_html( r#"{"jobid":"5001","isPassed":true,"property":{"module":"work"}}"#, )));
        let status: JobStatus = call_as(&env, profile.id, "run.resume", json!({"run": run_id})).await;
        assert_eq!(status.state, ContractRunState::Done); assert_eq!(status.result.as_ref().unwrap()["passed"], 1);
        assert_eq!(post_count(), 1, "只读回查不得重发第二次 POST"); assert!(card_calls() > before_cards);
        let conn = rusqlite::Connection::open(&env.db_path).unwrap();
        let (intent_state, response_ref): (String, String) = conn .query_row("SELECT state, response_ref FROM write_intents", [], |row| { Ok((row.get(0)?, row.get(1)?)) }) .unwrap();
        assert_eq!(intent_state, "confirmed"); assert_eq!(response_ref, "reconcile:cards_passed"); let run = store.run(&run_id).unwrap().unwrap();
        assert_eq!(run.state, RunState::Done); let checkpoint: Value = serde_json::from_str(&run.checkpoint).unwrap();
        assert_eq!(checkpoint["current"], 1); assert_eq!(checkpoint["task_points"][0]["status"], "passed");
    );
}

#[tokio::test]
async fn quiz_commit_pass_and_recovery_write_failure_keeps_intent_then_resume_reconciles() {
    stmts!(
        let env = Env::new("quiz-commit-pass-recovery-write-failure"); let profile = env.create_profile("13800002049", 1_760_000_000);
        let run_id = start_quiz_env(&env, profile.id, &quiz_choice_html()).await; env.push_ok(&quiz_choice_html()); env.push_ok(r#"{"status":3}"#);
        env.push_ok(r#"{"status":true}"#); env.push(ok(&cards_html( r#"{"jobid":"5001","isPassed":true,"property":{"module":"work"}}"#, )));
        // commit_pass 与随后 best-effort 恢复写 runs 都失败。
        let conn = rusqlite::Connection::open(&env.db_path).unwrap();
        conn.execute_batch( "CREATE TRIGGER inject_runs_update_failure BEFORE UPDATE ON runs WHEN OLD.checkpoint LIKE '%\"phase\":\"quiz_submit\"%' AND (NEW.checkpoint LIKE '%\"phase\":\"run\"%' OR NEW.checkpoint LIKE '%\"phase\":\"quiz_captcha\"%') BEGIN SELECT RAISE(ABORT, 'injected runs update failure'); END;", ) .unwrap();
        drop(conn); let err = call_err( &env, profile.id, "study.answer", json!({"run": run_id, "answers": choice_answers()}), ) .await;
        assert_ne!( err.code(), ErrorCode::WriteUnknown, "本地事务失败不能伪装成写结果未知" );
        let post_count = || { env.replay .calls() .iter() .filter(|call| call.url.contains("addStudentWorkNewWeb")) .count() };
        assert_eq!(post_count(), 1); let conn = rusqlite::Connection::open(&env.db_path).unwrap();
        let intent_state: String = conn .query_row("SELECT state FROM write_intents", [], |row| row.get(0)) .unwrap();
        assert_ne!(intent_state, "failed"); assert_eq!(intent_state, "intent"); drop(conn); let store = env.open_store();
        let run = store.run(&run_id).unwrap().unwrap(); assert_eq!(run.state, RunState::Running);
        let checkpoint: Value = serde_json::from_str(&run.checkpoint).unwrap(); assert_eq!(checkpoint["phase"], "quiz_submit");
        assert_eq!(checkpoint["current"], 0);
        // 存储恢复且租约过期后，run resume 仍走只读卡片对账恢复 confirmed/Done，POST 仍 1 次。
        { let conn = rusqlite::Connection::open(&env.db_path).unwrap(); conn.execute_batch("DROP TRIGGER inject_runs_update_failure;") .unwrap();
        } env.push(ok(&cards_html( r#"{"jobid":"5001","isPassed":true,"property":{"module":"work"}}"#, )));
        let status: JobStatus = call_at_as( &env, Some(profile.id), "run.resume", json!({"run": run_id}), 1_760_000_500, ) .await;
        assert_eq!(status.state, ContractRunState::Done); assert_eq!(post_count(), 1, "只读回查不得重发第二次 POST");
        let conn = rusqlite::Connection::open(&env.db_path).unwrap();
        let (state, response_ref): (String, String) = conn .query_row("SELECT state, response_ref FROM write_intents", [], |row| { Ok((row.get(0)?, row.get(1)?)) }) .unwrap();
        assert_eq!(state, "confirmed"); assert_eq!(response_ref, "reconcile:cards_passed"); let run = store.run(&run_id).unwrap().unwrap();
        assert_eq!(run.state, RunState::Done); let checkpoint: Value = serde_json::from_str(&run.checkpoint).unwrap();
        assert_eq!(checkpoint["task_points"][0]["status"], "passed");
    );
}

fn quiz_artifact_file(env: &Env, name: &str, bytes: &[u8]) -> PathBuf {
    let dir = env._dir.dir.join("artifacts");
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join(name);
    std::fs::write(&path, bytes).unwrap();
    path
}

fn quiz_answers_with_artifact(path: &Path) -> Value {
    quiz_answers_with_artifacts(&[path])
}

fn quiz_answers_with_artifacts(paths: &[&Path]) -> Value {
    let artifacts: Vec<Artifact> = paths
        .iter()
        .enumerate()
        .map(|(index, path)| Artifact {
            kind: ArtifactKind::Image,
            path: path.to_string_lossy().into_owned(),
            filename: Some(format!("quiz图{index}.png")),
            mime: "image/png".to_string(),
            sha256: None,
        })
        .collect();
    json!({
        "schema_version": "xxt.answer-set/v1",
        "answers": [{
            "qid": "502",
            "text": {
                "text": "SECRET_ANSWER_VALUE_9f3a",
                "artifacts": artifacts,
            }
        }]
    })
}

#[tokio::test]
async fn quiz_artifact_upload_embeds_html_and_marks_passed_only_after_submit() {
    stmts!(
        let env = Env::new("quiz-artifact"); let profile = env.create_profile("13800002090", 1_760_000_000);
        let run_id = start_quiz_env(&env, profile.id, &quiz_text_html()).await;
        let claim: AgentClaim = call_as(&env, profile.id, "study.claim", json!({"run": run_id, "lease": 600})).await;
        let token = claim.claim.unwrap().claim_token; let path = quiz_artifact_file(&env, "quiz.png", b"quiz png");
        let answers = quiz_answers_with_artifact(&path); env.push_ok(&quiz_text_html()); env.push_ok(r#"{"status":3}"#);
        env.push_ok(&quiz_text_html()); env.push(ok(r#"{"state":"SUCCESS","objectid":"quizobj123"}"#)); env.push_ok(r#"{"status":true}"#);
        env.push(ok(&cards_html( r#"{"jobid":"5001","isPassed":true,"property":{"module":"work"}}"#, )));
        let status: JobStatus = call_as( &env, profile.id, "study.answer", json!({"run": run_id, "answers": answers, "claim_token": token}), ) .await;
        assert_eq!(status.state, ContractRunState::Done); assert_eq!(status.result.as_ref().unwrap()["passed"], 1);
        assert_eq!(status.result.as_ref().unwrap()["total"], 1); let calls = env.replay.calls();
        let uploads: Vec<_> = calls.iter().filter(|call| call.upload.is_some()).collect(); assert_eq!(uploads.len(), 1, "每个附件在一次提交内只上传一次");
        assert!(uploads[0] .referer .as_deref() .is_some_and(|r| r.contains("mooc2/work")));
        let submit = calls .iter() .find(|call| call.url.contains("addStudentWorkNewWeb")) .unwrap();
        let value = submit .form .iter() .find(|(name, _)| name == "answer502") .map(|(_, value)| value.as_str()) .unwrap();
        assert_eq!( value, r#"<p>SECRET_ANSWER_VALUE_9f3a</p><img class="ans-ued-img" src="https://p.ananas.chaoxing.com/star4/quizobj123/origin.png">"# );
        assert!(!env.scan_db_for("SECRET_ANSWER_VALUE_9f3a")); assert!(!env.scan_db_for(path.to_string_lossy().as_ref()));
        assert!(!env.scan_db_for("quiz图.png"));
    );
}

fn quiz_blob_answers(sha: &str) -> Value {
    json!({
        "schema_version": "xxt.answer-set/v1",
        "answers": [{
            "qid": "502",
            "text": {
                "text": "SECRET_ANSWER_VALUE_9f3a",
                "artifacts": [{
                    "kind": "image",
                    "path": format!("blob:{}", sha.to_ascii_uppercase()),
                    "filename": "quiz图0.png",
                    "mime": "image/png",
                    "sha256": null,
                }],
            }
        }]
    })
}

#[tokio::test]
async fn quiz_artifact_blob_uploads_cas_content_and_marks_passed() {
    stmts!(
        let env = Env::new("quiz-artifact-blob"); let profile = env.create_profile("13800002091", 1_760_000_000);
        let run_id = start_quiz_env(&env, profile.id, &quiz_text_html()).await;
        let claim: AgentClaim = call_as(&env, profile.id, "study.claim", json!({"run": run_id, "lease": 600})).await;
        let token = claim.claim.unwrap().claim_token; let bytes = b"\x89PNG\r\n\x1a\nquiz-blob";
        let outcome = Cas::new(TempRoot::new()) .put_bytes(Some(profile.id), bytes, None) .unwrap();
        let answers = quiz_blob_answers(&outcome.blob.sha256); env.push_ok(&quiz_text_html()); env.push_ok(r#"{"status":3}"#);
        env.push_ok(&quiz_text_html()); env.push(ok(r#"{"state":"SUCCESS","objectid":"quizblob123"}"#)); env.push_ok(r#"{"status":true}"#);
        env.push(ok(&cards_html( r#"{"jobid":"5001","isPassed":true,"property":{"module":"work"}}"#, )));
        let status: JobStatus = call_as( &env, profile.id, "study.answer", json!({"run": run_id, "answers": answers, "claim_token": token}), ) .await;
        assert_eq!(status.state, ContractRunState::Done); assert_eq!(status.result.as_ref().unwrap()["passed"], 1);
        assert_eq!(status.result.as_ref().unwrap()["total"], 1); let calls = env.replay.calls();
        let uploads: Vec<_> = calls.iter().filter(|call| call.upload.is_some()).collect(); assert_eq!(uploads.len(), 1, "每个附件在一次提交内只上传一次");
        let upload = uploads[0].upload.as_ref().unwrap(); assert_eq!(upload.file_path, outcome.blob.path); assert_eq!(upload.file_name, "quiz图0.png");
        assert_eq!(std::fs::read(&upload.file_path).unwrap(), bytes);
        let submit = calls .iter() .find(|call| call.url.contains("addStudentWorkNewWeb")) .unwrap();
        let value = submit .form .iter() .find(|(name, _)| name == "answer502") .map(|(_, value)| value.as_str()) .unwrap();
        assert!(value.contains("quizblob123"), "表单应嵌入上传对象：{value}"); assert!(!env.scan_db_for(outcome.blob.path.to_string_lossy().as_ref()));
        assert!(!env.scan_db_for("SECRET_ANSWER_VALUE_9f3a")); assert!(!env.scan_db_for("quiz图0.png"));
    );
}

#[tokio::test]
async fn quiz_artifact_upload_failure_is_not_marked_passed_or_submitted() {
    stmts!(
        let env = Env::new("quiz-artifact-fail"); let profile = env.create_profile("13800002091", 1_760_000_000);
        let run_id = start_quiz_env(&env, profile.id, &quiz_text_html()).await;
        let claim: AgentClaim = call_as(&env, profile.id, "study.claim", json!({"run": run_id, "lease": 600})).await;
        let token = claim.claim.unwrap().claim_token; let path = quiz_artifact_file(&env, "quiz-fail.png", b"bad quiz png");
        let answers = quiz_answers_with_artifact(&path); env.push_ok(&quiz_text_html()); env.push_ok(r#"{"status":3}"#);
        env.push_ok(&quiz_text_html()); env.push(ok(r#"{"state":"FAIL","objectid":"x"}"#));
        let err = call_err( &env, profile.id, "study.answer", json!({"run": run_id, "answers": answers, "claim_token": token}), ) .await;
        assert_eq!(err.code(), ErrorCode::ParseDrift); let calls = env.replay.calls();
        assert_eq!(calls.iter().filter(|call| call.upload.is_some()).count(), 1);
        assert_eq!( calls .iter() .filter(|call| call.url.contains("addStudentWorkNewWeb")) .count(), 0 );
        let run = env.open_store().run(&run_id).unwrap().unwrap(); assert_eq!(run.state, RunState::Waiting);
        assert_eq!(run.waiting_reason, Some(WaitingReason::Answer)); let state = StudyState::from_run(&run).unwrap();
        assert_eq!(state.phase, StudyPhase::QuizWait); assert_eq!(state.task_points[0].status, TaskStatus::Pending); assert!(state.quiz.is_some());
        assert_eq!( env.count("SELECT COUNT(*) FROM write_intents"), 0, "上传失败不得落不可重试的写意图" );
    );
}

#[tokio::test(start_paused = true)]
async fn quiz_slow_upload_renews_lease_and_blocks_concurrent_answer() {
    stmts!(
        let env = Env::new("quiz-slow-upload"); let profile = env.create_profile("13800002112", 1_760_000_000);
        let run_id = start_quiz_env(&env, profile.id, &quiz_text_html()).await; let path = quiz_artifact_file(&env, "slow.png", b"slow quiz png");
        let answers = quiz_answers_with_artifact(&path); env.push_ok(&quiz_text_html()); env.push_ok(r#"{"status":3}"#);
        env.push_ok(&quiz_text_html()); env.replay.push_delayed( Duration::from_secs(130), ok(r#"{"state":"SUCCESS","objectid":"slowobj123"}"#), );
        let clock: Arc<dyn Clock> = Arc::new(PausedClock::new(1_760_000_000));
        let first = invoke_with_clock( &env, profile.id, "study.answer", json!({"run": run_id, "answers": answers.clone()}), Arc::clone(&clock), );
        let second = async { tokio::time::sleep(Duration::from_secs(16)).await;
        let result = invoke_with_clock( &env, profile.id, "study.answer", json!({"run": run_id, "answers": answers.clone()}), Arc::clone(&clock), ) .await;
        env.push_ok(r#"{"status":true}"#); env.push_ok(&cards_html( r#"{"jobid":"5001","isPassed":true,"property":{"module":"work"}}"#, )); result };
        let (first, second) = tokio::join!(first, second); let err = second.unwrap_err(); assert_eq!(err.code(), ErrorCode::RunBusy);
        let status: JobStatus = serde_json::from_value(first.unwrap()).unwrap(); assert_eq!(status.state, ContractRunState::Done);
        assert_eq!(status.result.as_ref().unwrap()["passed"], 1); let calls = env.replay.calls();
        assert_eq!( calls.iter().filter(|call| call.upload.is_some()).count(), 1, "慢上传期间续租，第二个调用不得接管并重复上传" );
        assert_eq!( calls .iter() .filter(|call| call.url.contains("addStudentWorkNewWeb")) .count(), 1 );
    );
}

#[tokio::test(start_paused = true)]
async fn quiz_upload_lease_lost_aborts_before_submit() {
    stmts!(
        let env = Env::new("quiz-upload-lease-lost"); let profile = env.create_profile("13800002113", 1_760_000_000);
        let run_id = start_quiz_env(&env, profile.id, &quiz_text_html()).await; let path = quiz_artifact_file(&env, "lost.png", b"lost lease png");
        let answers = quiz_answers_with_artifact(&path); env.push_ok(&quiz_text_html()); env.push_ok(r#"{"status":3}"#);
        env.push_ok(&quiz_text_html()); env.replay.push_delayed( Duration::from_secs(130), ok(r#"{"state":"SUCCESS","objectid":"lostobj123"}"#), );
        let clock: Arc<dyn Clock> = Arc::new(PausedClock::new(1_760_000_000)); let thief = async { tokio::time::sleep(Duration::from_secs(6)).await;
        let conn = rusqlite::Connection::open(&env.db_path).unwrap(); conn.execute("UPDATE runs SET lease_owner = 'other-worker'", []) .unwrap(); };
        let (result, ()) = tokio::join!( invoke_with_clock( &env, profile.id, "study.answer", json!({"run": run_id, "answers": answers}), Arc::clone(&clock), ), thief );
        let err = result.unwrap_err(); assert_eq!(err.code(), ErrorCode::Conflict);
        assert_eq!( err.details() .and_then(|details| details.get("lease_heartbeat")) .and_then(Value::as_str), Some("lost") );
        assert!( clock.now_unix() < 1_760_000_100, "租约丢失后应立即中止上传 future，不等待慢响应" );
        assert_eq!( env.replay .calls() .iter() .filter(|call| call.upload.is_some()) .count(), 1 );
        assert_eq!( env.replay .calls() .iter() .filter(|call| call.url.contains("addStudentWorkNewWeb")) .count(), 0 );
        assert_eq!( env.count("SELECT COUNT(*) FROM write_intents"), 0, "上传租约丢失不得登记写意图或提交意图" );
        let run = env.open_store().run(&run_id).unwrap().unwrap(); assert_eq!( run.state, RunState::Running, "上传租约丢失不得把 run 落成 failed" );
    );
}

#[tokio::test]
async fn quiz_partial_upload_failure_retries_without_reuploading_completed_artifacts() {
    stmts!(
        let env = Env::new("quiz-artifact-journal"); let profile = env.create_profile("13800002092", 1_760_000_000);
        let run_id = start_quiz_env(&env, profile.id, &quiz_text_html()).await;
        let claim: AgentClaim = call_as(&env, profile.id, "study.claim", json!({"run": run_id, "lease": 600})).await;
        let token = claim.claim.unwrap().claim_token; let path1 = quiz_artifact_file(&env, "part1.png", b"part one png");
        let path2 = quiz_artifact_file(&env, "part2.png", b"part two png"); let answers = quiz_answers_with_artifacts(&[&path1, &path2]);
        env.push_ok(&quiz_text_html()); env.push_ok(r#"{"status":3}"#); env.push_ok(&quiz_text_html());
        env.push(ok(r#"{"state":"SUCCESS","objectid":"quizobj-part1"}"#)); env.push(ok(r#"{"state":"FAIL","objectid":"x"}"#));
        let err = call_err( &env, profile.id, "study.answer", json!({"run": run_id, "answers": answers, "claim_token": token}), ) .await;
        assert_eq!(err.code(), ErrorCode::ParseDrift); let calls = env.replay.calls();
        assert_eq!(calls.iter().filter(|call| call.upload.is_some()).count(), 2);
        assert_eq!( calls .iter() .filter(|call| call.url.contains("addStudentWorkNewWeb")) .count(), 0 );
        assert_eq!(env.count("SELECT COUNT(*) FROM write_intents"), 0); let run = env.open_store().run(&run_id).unwrap().unwrap();
        assert_eq!(run.state, RunState::Waiting); assert_eq!(run.waiting_reason, Some(WaitingReason::Answer));
        let checkpoint: Value = serde_json::from_str(&run.checkpoint).unwrap();
        let saved = checkpoint["quiz"]["uploaded_artifacts"] .as_array() .expect("checkpoint 应记录已上传附件"); assert_eq!(saved.len(), 1);
        assert_eq!(saved[0]["owner"], "502"); assert_eq!(saved[0]["slot"], 0); assert_eq!(saved[0]["kind"], "image");
        assert_eq!(saved[0]["sha256"], sha256_hex(b"part one png")); assert_eq!(saved[0]["objectid"], "quizobj-part1");
        assert!(saved[0]["embed_digest"] .as_str() .is_some_and(|digest| !digest.is_empty()));
        let checkpoint_text = serde_json::to_string(&checkpoint).unwrap(); assert!(!checkpoint_text.contains("part1.png"));
        assert!(!checkpoint_text.contains("part2.png")); assert!(!checkpoint_text.contains("SECRET_ANSWER_VALUE_9f3a"));
        // 重新认领同一 waiting(answer) run，只上传之前失败的第二个附件。
        let claim: AgentClaim = call_as(&env, profile.id, "study.claim", json!({"run": run_id, "lease": 600})).await;
        let token = claim.claim.unwrap().claim_token; env.push_ok(&quiz_text_html()); env.push_ok(r#"{"status":3}"#); env.push_ok(&quiz_text_html());
        env.push(ok(r#"{"state":"SUCCESS","objectid":"quizobj-part2"}"#)); env.push_ok(r#"{"status":true}"#);
        env.push(ok(&cards_html( r#"{"jobid":"5001","isPassed":true,"property":{"module":"work"}}"#, )));
        let status: JobStatus = call_as( &env, profile.id, "study.answer", json!({"run": run_id, "answers": answers, "claim_token": token}), ) .await;
        assert_eq!(status.state, ContractRunState::Done); assert_eq!(status.result.as_ref().unwrap()["passed"], 1); let calls = env.replay.calls();
        assert_eq!( calls.iter().filter(|call| call.upload.is_some()).count(), 3, "重试只上传失败项，已成功项不得重传" );
        let submits: Vec<_> = calls .iter() .filter(|call| call.url.contains("addStudentWorkNewWeb")) .collect(); assert_eq!(submits.len(), 1);
        let value = submits[0] .form .iter() .find(|(name, _)| name == "answer502") .map(|(_, value)| value.as_str()) .unwrap();
        assert!(value.contains("star4/quizobj-part1/origin.png")); assert!(value.contains("star4/quizobj-part2/origin.png"));
        assert_eq!( env.count("SELECT COUNT(*) FROM write_intents WHERE state = 'confirmed'"), 1 );
        assert!(!env.scan_db_for("SECRET_ANSWER_VALUE_9f3a")); assert!(!env.scan_db_for(path1.to_string_lossy().as_ref()));
        assert!(!env.scan_db_for(path2.to_string_lossy().as_ref()));
    );
}
