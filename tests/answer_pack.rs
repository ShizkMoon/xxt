//! v2 answer pack 离线集成测试：预览、单次写入、幂等、unknown 回查、挑战、事务与附件/秘密边界。
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::net::TcpListener;
use std::path::PathBuf;
use std::process;
use std::sync::atomic::{AtomicI64, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use xxt::chaoxing::dowork::parse_dowork;
use xxt::chaoxing::{encode_cookies, Platform, ReplayReply, ReplayTransport};
use xxt::kernel::cas::Cas;
use xxt::kernel::config::Config;
use xxt::kernel::dispatcher::{CommandRequest, Context, Dispatcher, InvocationSource};
use xxt::kernel::error::KernelError;
use xxt::kernel::gate::{Budget, Gate};
use xxt::kernel::registry::Registry;
use xxt::kernel::secrets::Secrets;
use xxt::kernel::services::RuntimeServices;
use xxt::kernel::solver::SolverChain;
use xxt::kernel::store::{NewProfile, Profile, RunState, Store, WriteIntentState};
use xxt::kernel::temp::TempRoot;
use xxt::kernel::{Clock, FixedClock};
use xxt::packs;
use xxt::packs::answer::resume_submit_run_for_profile;
use xxt::packs::library::build_question_set;
use xxt::proto::transport::Response;
use xxt::proto::ProtoError;
use xxt_core::contract::v2::{
    Answer, AnswerResponse, AnswerSet, AnswerSetVersion, Artifact, ArtifactKind, BlankAnswer,
    ChoiceAnswer, CompositeAnswer, CompositeChildAnswer, ErrorCode, FillBlankAnswer, JudgeAnswer,
    MultiChoiceAnswer, QuestionResponse, TextAnswer,
};

const COURSE_PAGE: &str = include_str!("fixtures/pages/mooc1_visit_stucoursemiddle.html");
const WORK_LIST: &str = include_str!("fixtures/pages/mooc1_mooc2_work_list.html");
const FINAL_QUIZ: &str = include_str!("fixtures/pages/biz-final-quiz.html");
const LISTENING: &str = include_str!("fixtures/pages/synthetic-dowork-listening.html");
const ANSWER_TYPES: &str = r#"<!DOCTYPE html><html><head><meta charset="utf-8"></head><body>
<form id="submitForm" action="/mooc-ans/work/addStudentWorkNewWeb" method="post">
<input type="hidden" id="courseId" name="courseId" value="23456789" /><input type="hidden" id="classId" name="classId" value="1122334" />
<input type="hidden" id="cpi" name="cpi" value="99" /><input type="hidden" id="workId" name="workRelationId" value="301" />
<input type="hidden" id="answerId" name="workAnswerId" value="0" /><input type="hidden" id="userId" value="1" />
<input type="hidden" id="uploadEnc" value="u" /><input type="hidden" id="uploadTimeStamp" value="1" />
<input type="hidden" id="uploadtype" value="work" /><input type="hidden" id="enc" value="e" />
<input type="hidden" id="workTimesEnc" name="workTimesEnc" value="" /><input type="hidden" id="answerwqbid" name="answerwqbid" value="" />
<input type="hidden" id="answertype601" name="answertype601" value="6" /><input type="hidden" id="answer601" name="answer601" value="" />
<input type="hidden" id="answertype602" name="answertype602" value="2" /><input type="hidden" id="answer602" name="answer602" value="" />
<input type="hidden" id="answertype603" name="answertype603" value="2" /><input type="hidden" id="answer603" name="answer603" value="" />
<input type="hidden" id="answertype604" name="answertype604" value="3" /><input type="hidden" id="answer604" name="answer604" value="" />
<input type="hidden" id="answertype605" name="answertype605" value="0" /><input type="hidden" id="answer605" name="answer605" value="" />
<input type="hidden" id="answertype606" name="answertype606" value="1" /><input type="hidden" id="answer606" name="answer606" value="" />
<h2 class="mark_title">合成题型作业</h2>
<div class="questionLi" id="question601" typeName="论述题"><h3 class="mark_name"><span class="colorShallow">(论述题)</span><p>论述题题干</p></h3></div>
<div class="questionLi" id="question602" typeName="填空题"><h3 class="mark_name"><p>甲<input type="text" name="answerEditor6021" value="" />乙<input type="text" name="answerEditor6022" value="" />丙</p></h3></div>
<div class="questionLi" id="question603" typeName="填空题"><h3 class="mark_name"><p>甲【1】乙【2】丙</p></h3></div>
<div class="questionLi" id="question604" typeName="判断题"><h3 class="mark_name"><p>判断题</p></h3>
<div class="answerBg workTextWrap"><span class="choice604 num_option" data="true">A</span><div class="answer_p"><p>正确</p></div></div>
<div class="answerBg workTextWrap"><span class="choice604 num_option" data="false">B</span><div class="answer_p"><p>错误</p></div></div></div>
<div class="questionLi" id="question605" typeName="单选题"><h3 class="mark_name"><p>选项 key 与 label 不同</p></h3>
<div class="answerBg workTextWrap"><span class="choice605 num_option" data="K2">A</span><div class="answer_p"><p>第一项</p></div></div>
<div class="answerBg workTextWrap"><span class="choice605 num_option" data="K1">B</span><div class="answer_p"><p>第二项</p></div></div></div>
<div class="questionLi" id="question606" typeName="多选题"><h3 class="mark_name"><p>多选 data key</p></h3>
<div class="answerBg workTextWrap"><span class="choice606 num_option_dx" data="M2">A</span><div class="answer_p"><p>红</p></div></div>
<div class="answerBg workTextWrap"><span class="choice606 num_option_dx" data="M1">B</span><div class="answer_p"><p>蓝</p></div></div></div>
</form></body></html>"#;
const EXPANDED_TYPES: &str = r#"<!doctype html><html><body>
<form id="submitForm" action="/mooc-ans/work/addStudentWorkNewWeb" method="post">
<input type="hidden" id="courseId" name="courseId" value="23456789" /><input type="hidden" id="classId" name="classId" value="1122334" />
<input type="hidden" id="cpi" name="cpi" value="99" /><input type="hidden" id="workId" name="workRelationId" value="301" />
<input type="hidden" id="answerId" name="workAnswerId" value="0" /><input type="hidden" id="userId" value="1" />
<input type="hidden" id="uploadEnc" value="u" /><input type="hidden" id="uploadTimeStamp" value="1" />
<input type="hidden" id="uploadtype" value="work" /><input type="hidden" id="enc" value="e" />
<input type="hidden" id="workTimesEnc" name="workTimesEnc" value="" /><input type="hidden" id="answerwqbid" name="answerwqbid" value="" />
<input type="hidden" id="answertype701" name="answertype701" value="5" /><input type="hidden" id="answer701" name="answer701" value="" />
<input type="hidden" id="answertype702" name="answertype702" value="7" /><input type="hidden" id="answer702" name="answer702" value="" />
<input type="hidden" id="answertype703" name="answertype703" value="8" /><input type="hidden" id="answer703" name="answer703" value="" />
<input type="hidden" id="answertype704" name="answertype704" value="18" /><input type="hidden" id="answer704" name="answer704" value="" />
<input type="hidden" id="answertype705" name="answertype705" value="9" /><input type="hidden" id="answer705" name="answer705" value="" /><input type="hidden" id="tiankongsize705" name="tiankongsize705" value="2" />
<input type="hidden" id="answertype706" name="answertype706" value="10" /><input type="hidden" id="answer706" name="answer706" value="" /><input type="hidden" id="tiankongsize706" name="tiankongsize706" value="2" />
<input type="hidden" id="answertype707" name="answertype707" value="14" /><input type="hidden" id="answer707" name="answer707" value="" />
<h2 class="mark_title">扩展题型合成页</h2>
<div class="questionLi" id="question701" typeName="简答题"><h3 class="mark_name"><p>五题</p></h3></div>
<div class="questionLi" id="question702" typeName="简答题"><h3 class="mark_name"><p>七题</p></h3></div>
<div class="questionLi" id="question703" typeName="简答题"><h3 class="mark_name"><p>八题</p></h3></div>
<div class="questionLi" id="question704" typeName="简答题"><h3 class="mark_name"><p>十八题</p></h3></div>
<div class="questionLi" id="question705" typeName="编程题"><h3 class="mark_name"><p>多空九：甲<input type="text" name="answerEditor7051" value="" />乙<input type="text" name="answerEditor7052" value="" />丙</p></h3></div>
<div class="questionLi" id="question706" typeName="其它题"><h3 class="mark_name"><p>多空十</p></h3><textarea name="answerEditor7061"></textarea><textarea name="answerEditor7062"></textarea></div>
<div class="questionLi" id="question707" typeName="听力题"><h3 class="mark_name"><p>组合十四</p></h3>
<div class="reading_answer" itemId="aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa" qtype="0"><div class="reader_answer_tit"><p>单选子题</p></div>
<div class="answer"><span class="num_option" data="A">A</span><div class="answer_p"><p>甲</p></div></div><div class="answer"><span class="num_option" data="B">B</span><div class="answer_p"><p>乙</p></div></div></div>
<div class="reading_answer" itemId="bbbbbbbb-bbbb-4bbb-8bbb-bbbbbbbbbbbb" qtype="1"><div class="reader_answer_tit"><p>多选子题</p></div>
<ul class="mark_letter"><li>A. <p>甲</p></li><li>B. <p>乙</p></li></ul></div>
<div class="reading_answer" itemId="cccccccc-cccc-4ccc-8ccc-cccccccccccc" qtype="2"><div class="reader_answer_tit"><p>填空子题</p></div>
<input type="hidden" id="blankNumcccccccc-cccc-4ccc-8ccc-cccccccccccc" value="2" /><input type="text" name="answerEditorcccccccc-cccc-4ccc-8ccc-cccccccccccc1" value="" /><input type="text" name="answerEditorcccccccc-cccc-4ccc-8ccc-cccccccccccc2" value="" /></div>
<div class="reading_answer" itemId="dddddddd-dddd-4ddd-8ddd-dddddddddddd" qtype="3"><div class="reader_answer_tit"><p>判断子题</p></div></div>
<div class="reading_answer" itemId="eeeeeeee-eeee-4eee-8eee-eeeeeeeeeeee" qtype="4"><div class="reader_answer_tit"><p>文本子题</p></div></div>
</div></form></body></html>"#;

static NEXT_CASE: AtomicU32 = AtomicU32::new(0);
static NEXT_PROFILE: AtomicI64 = AtomicI64::new(0);

macro_rules! tb { ($($t:tt)*) => { $($t)* }; }
tb! {
fn zero_budgets() -> [Budget; 6] { [Budget { min_interval_ms: 0, burst: 1, jitter_ms: 0 }; 6] }
struct TestDir { dir: PathBuf }
impl TestDir {
    fn new(tag: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("xxt-answer-pack-test-{}-{}-{}", process::id(), tag, NEXT_CASE.fetch_add(1, Ordering::SeqCst)));
        let _ = std::fs::remove_dir_all(&dir); std::fs::create_dir_all(&dir).unwrap(); Self { dir }
    }
}
impl Drop for TestDir { fn drop(&mut self) { let _ = std::fs::remove_dir_all(&self.dir); } }
struct Env { _dir: TestDir, db_path: PathBuf, secrets: Arc<Secrets>, replay: Arc<ReplayTransport>, services: Arc<RuntimeServices>, config: Config, clean_profiles: Mutex<Vec<i64>> }
impl Env {
    fn new(tag: &str) -> Self { Self::with_config(tag, Config::default()) }
    fn with_config(tag: &str, config: Config) -> Self {
        let dir = TestDir::new(tag); let db_path = dir.dir.join("xxt.db"); let _ = Store::open(&db_path).unwrap();
        let gate = Arc::new(Gate::new(Store::open(&db_path).unwrap()).with_budgets(zero_budgets()));
        let secrets = Arc::new(Secrets::load_or_create(dir.dir.join("master.key")).unwrap());
        let replay = Arc::new(ReplayTransport::new(Vec::new()));
        let solvers = Arc::new(SolverChain::from_global_config(&config).unwrap());
        let platform = Arc::new(Platform::new(gate.clone(), secrets.clone(), replay.clone()));
        let services = Arc::new(RuntimeServices::new(gate.clone(), secrets.clone(), solvers, platform));
        Self { _dir: dir, db_path, secrets, replay, services, config, clean_profiles: Mutex::new(Vec::new()) }
    }
    fn open_store(&self) -> Store { Store::open(&self.db_path).unwrap() }
    fn context(&self, now: i64) -> Context { Context::new(self.open_store(), TempRoot::new(), Arc::new(FixedClock::new(now)), self.config.clone()).with_services(self.services.clone()) }
    fn push(&self, reply: ReplayReply) { self.replay.push(reply); }
    fn push_ok(&self, body: &str) { self.push(ok(body)); }
    fn create_profile(&self, phone: &str, now: i64) -> Profile {
        let mut store = self.open_store(); let mut map = BTreeMap::new();
        map.insert("_uid".to_string(), "uid-answer".to_string()); map.insert("uf".to_string(), "token-answer".to_string());
        let cookie_blob_enc = encode_cookies(&self.secrets, phone, &xxt::proto::session::CookieJar::from_map(map)).unwrap();
        let created = store.create_profile(NewProfile { phone: phone.to_string(), name: String::new(), uid: String::new(), fid: "678".to_string(), cookie_blob_enc }, now).unwrap();
        let unique = 8_000_000 + i64::from(process::id() % 1000) * 1000 + NEXT_PROFILE.fetch_add(1, Ordering::SeqCst);
        let conn = rusqlite::Connection::open(&self.db_path).unwrap();
        conn.execute("UPDATE profiles SET id = ?1 WHERE id = ?2", rusqlite::params![unique, created.id]).unwrap();
        drop(conn); self.clean_profiles.lock().unwrap().push(unique); store.profile(unique).unwrap().unwrap()
    }
    fn count(&self, sql: &str) -> i64 { let conn = rusqlite::Connection::open(&self.db_path).unwrap(); conn.query_row(sql, [], |row| row.get(0)).unwrap() }
    fn post_count(&self) -> usize { self.replay.calls().iter().filter(|c| matches!(c.method, xxt::proto::transport::Method::Post)).count() }
}
impl Drop for Env {
    fn drop(&mut self) {
        let temp = TempRoot::new(); let root = temp.root().to_path_buf();
        for id in self.clean_profiles.lock().unwrap().iter() {
            let name = id.to_string();
            for sub in ["assets", "staging"] { let p = root.join(sub).join(&name); let _ = std::fs::remove_dir_all(&p); let _ = std::fs::remove_file(&p); }
        }
    }
}
fn ok(body: &str) -> ReplayReply { ReplayReply::Response(Response { status: 200, location: None, body: body.to_string(), set_cookies: Vec::new() }) }
fn redirect(status: u16, location: &str) -> ReplayReply { ReplayReply::Response(Response { status, location: Some(location.to_string()), body: String::new(), set_cookies: Vec::new() }) }
async fn invoke(env: &Env, profile_id: i64, command: &str, args: Value) -> Result<Value, KernelError> { invoke_with_source(env, profile_id, command, args, InvocationSource::Local).await }
async fn invoke_with_source(env: &Env, profile_id: i64, command: &str, args: Value, source: InvocationSource) -> Result<Value, KernelError> {
    let mut ctx = env.context(1_760_000_000);
    let request = CommandRequest::new(command, args, source).with_profile(profile_id);
    let dispatcher = Dispatcher::new(Registry::builtin_with(packs::commands()).unwrap());
    dispatcher.invoke(&mut ctx, request).await
}
async fn invoke_with_clock(env: &Env, profile_id: i64, command: &str, args: Value, clock: Arc<dyn Clock>) -> Result<Value, KernelError> {
    let platform = Arc::new(Platform::new(env.services.gate.clone(), env.secrets.clone(), env.replay.clone()));
    let services = Arc::new(RuntimeServices::new(env.services.gate.clone(), env.secrets.clone(), env.services.solvers.clone(), platform));
    let mut ctx = Context::new(env.open_store(), TempRoot::new(), clock, env.config.clone()).with_services(services);
    let request = CommandRequest::new(command, args, InvocationSource::Local).with_profile(profile_id);
    Dispatcher::new(Registry::builtin_with(packs::commands()).unwrap()).invoke(&mut ctx, request).await
}
struct PausedClock { base: i64, start: tokio::time::Instant }
impl PausedClock { fn new(base: i64) -> Self { Self { base, start: tokio::time::Instant::now() } } }
impl Clock for PausedClock { fn now_unix(&self) -> i64 { self.base.saturating_add(i64::try_from(self.start.elapsed().as_secs()).unwrap_or(i64::MAX)) } }
fn course_list_html() -> String { r#"<!doctype html><html><body><div class="course-card"><a href="https://mooc1.chaoxing.com/visit/stucoursemiddle?courseid=23456789&clazzid=1122334&cpi=99">课程入口</a><span class="course-name" title="数据结构"></span><p class="line2 color3" title="张老师"></p></div></body></html>"#.to_string() }
fn duplicate_course_list_html() -> String { r#"<!doctype html><html><body><div class="course-card"><a href="https://mooc1.chaoxing.com/visit/stucoursemiddle?courseid=23456789&clazzid=1122334&cpi=99">课程入口</a><span class="course-name" title="数据结构"></span><p class="line2 color3" title="张老师"></p></div><div class="course-card"><a href="https://mooc1.chaoxing.com/visit/stucoursemiddle?courseid=23456789&clazzid=9988776&cpi=98">课程入口</a><span class="course-name" title="数据结构"></span><p class="line2 color3" title="张老师"></p></div></body></html>"#.to_string() }
fn work_list_pending() -> String { WORK_LIST.replace("待批阅", "未交").replace("已完成", "未交") }
fn work_list_done() -> String { WORK_LIST.replace("待批阅", "已完成").replace("未交", "已完成") }
fn answers_for(html: &str) -> AnswerSet {
    let page = parse_dowork(html).unwrap(); let question_set = build_question_set(Some(&page)).unwrap();
    let answers = question_set.questions.iter().map(|question| {
        let response = match &question.response {
            QuestionResponse::Choice { options } => AnswerResponse::Choice(ChoiceAnswer { option_keys: vec![options[0].key.clone()] }),
            QuestionResponse::MultiChoice { options } => AnswerResponse::MultiChoice(MultiChoiceAnswer { option_keys: vec![options[0].key.clone()] }),
            QuestionResponse::FillBlank { blanks } => AnswerResponse::FillBlank(FillBlankAnswer { blanks: blanks.iter().enumerate().map(|(position, blank)| BlankAnswer { index: blank.index, text: format!("填空{position}") }).collect() }),
            QuestionResponse::Judge {} => AnswerResponse::Judge(JudgeAnswer { value: true }),
            QuestionResponse::Text { .. } => AnswerResponse::Text(TextAnswer { text: "SECRET_ANSWER_TOKEN_9f3a".to_string(), artifacts: None }),
            QuestionResponse::Unsupported { .. } => panic!("fixture 不应含 unsupported 题"),
            QuestionResponse::Composite {} => panic!("answers_for 旧 fixture 不含组合题"),
        };
        Answer { qid: question.qid.clone(), response }
    }).collect();
    AnswerSet { schema_version: AnswerSetVersion, answers }
}
fn submit_args(answers: &AnswerSet, dry_run: bool, yes: bool) -> Value { json!({"course": "数据结构", "n": 1, "answers": serde_json::to_value(answers).unwrap(), "dry_run": dry_run, "yes": yes}) }
fn push_preview_sequence(env: &Env) { env.push_ok(&course_list_html()); env.push_ok(COURSE_PAGE); env.push_ok(WORK_LIST); env.push_ok(FINAL_QUIZ); env.push_ok(r#"{"status":3}"#); }
fn push_commit_sequence(env: &Env, list: &str, validate: &str, submit: ReplayReply) { env.push_ok(&course_list_html()); env.push_ok(COURSE_PAGE); env.push_ok(list); env.push_ok(FINAL_QUIZ); env.push_ok(validate); env.push(submit); }
fn push_readback_done(env: &Env) { env.push_ok(&course_list_html()); env.push_ok(&work_list_done()); }
fn scan_db_for(env: &Env, needle: &str) -> bool {
    let conn = rusqlite::Connection::open(&env.db_path).unwrap(); let mut tables = Vec::new();
    { let mut stmt = conn.prepare("SELECT name FROM sqlite_master WHERE type='table'").unwrap(); let rows = stmt.query_map([], |row| row.get::<_, String>(0)).unwrap(); for row in rows { tables.push(row.unwrap()); } }
    for table in tables {
        let mut stmt = conn.prepare(&format!("SELECT * FROM {table}")).unwrap(); let columns = stmt.column_count(); let mut rows = stmt.query([]).unwrap();
        while let Some(row) = rows.next().unwrap() {
            for index in 0..columns {
                let value = row.get_ref(index).unwrap();
                let text = match value { rusqlite::types::ValueRef::Null | rusqlite::types::ValueRef::Integer(_) | rusqlite::types::ValueRef::Real(_) => continue, rusqlite::types::ValueRef::Text(bytes) | rusqlite::types::ValueRef::Blob(bytes) => String::from_utf8_lossy(bytes).into_owned() };
                if text.contains(needle) { return true; }
            }
        }
    }
    false
}

#[tokio::test]
async fn preview_does_not_write_or_create_state() {
    let env = Env::new("preview"); let profile = env.create_profile("13800000001", 1_760_000_000);
    let answers = answers_for(FINAL_QUIZ); push_preview_sequence(&env);
    let out = invoke(&env, profile.id, "homework.submit", submit_args(&answers, true, false)).await.unwrap();
    assert_eq!(out["schema_version"], "xxt.write-preview/v1"); assert_eq!(out["command"], "homework.submit");
    assert_eq!(out["will_write"], true); assert_eq!(out["already_confirmed"], false);
    assert_eq!(out["questions"].as_array().unwrap().len(), 20);
    assert_eq!(out["request"]["mode"], "submit"); assert!(!out["request"]["endpoint_path"].as_str().unwrap().contains('?'));
    assert_eq!(env.post_count(), 0); assert_eq!(env.count("SELECT COUNT(*) FROM runs"), 0);
    assert_eq!(env.count("SELECT COUNT(*) FROM write_intents"), 0); assert_eq!(env.count("SELECT COUNT(*) FROM captchas"), 0);
    let calls = env.replay.calls();
    assert!(calls.iter().any(|c| c.url.contains("/work/validate")), "dry-run 必须调用 /work/validate");
    assert!(calls.iter().all(|c| c.upload.is_none() && !c.url.contains("addStudentWorkNewWeb") && !c.url.contains("ueditorupload")));
}

#[tokio::test]
async fn preview_rejects_unsupported_question_before_writing() {
    let env = Env::new("unsupported"); let profile = env.create_profile("13800000002", 1_760_000_000);
    let html = r#"<!doctype html><html><body><h2 class="mark_title">含不支持题型</h2>
<form action="/mooc-ans/work/addStudentWorkNewWeb" method="post" id="submitForm" name="submitForm">
<input type="hidden" id="courseId" name="courseId" value="23456789" /><input type="hidden" id="classId" name="classId" value="1122334" />
<input type="hidden" id="cpi" name="cpi" value="99" /><input type="hidden" id="workId" name="workRelationId" value="201" />
<input type="hidden" id="answerId" name="workAnswerId" value="0" /><input type="hidden" id="userId" value="1" />
<input type="hidden" id="uploadEnc" value="u" /><input type="hidden" id="uploadTimeStamp" value="1" />
<input type="hidden" id="uploadtype" value="work" /><input type="hidden" id="enc" value="e" />
<input type="hidden" id="workTimesEnc" name="workTimesEnc" value="" /><input type="hidden" id="answerwqbid" name="answerwqbid" value="" />
<input type="hidden" id="answertype777" name="answertype777" value="17" />
<div class="questionLi" id="question777" typeName="编程题"><h3 class="mark_name"><p>不支持题型</p></h3></div></form></body></html>"#;
    env.push_ok(&course_list_html()); env.push_ok(COURSE_PAGE); env.push_ok(WORK_LIST); env.push_ok(html);
    let args = json!({"course": "数据结构", "n": 1, "answers": {"schema_version": "xxt.answer-set/v1", "answers": []}, "dry_run": true});
    let err = invoke(&env, profile.id, "homework.submit", args).await.unwrap_err();
    assert_eq!(err.code(), ErrorCode::Unsupported); assert_eq!(env.post_count(), 0);
    assert_eq!(env.count("SELECT COUNT(*) FROM runs"), 0); assert_eq!(env.count("SELECT COUNT(*) FROM write_intents"), 0);
}

#[tokio::test]
async fn preview_rejects_invalid_option_key_without_echoing_answers() {
    let env = Env::new("invalid"); let profile = env.create_profile("13800000003", 1_760_000_000);
    let mut answers = answers_for(FINAL_QUIZ);
    if let AnswerResponse::Choice(choice) = &mut answers.answers[0].response { choice.option_keys = vec!["ZZZ_SECRET_KEY".to_string()]; }
    push_preview_sequence(&env);
    let err = invoke(&env, profile.id, "homework.submit", submit_args(&answers, false, false)).await.unwrap_err();
    assert_eq!(err.code(), ErrorCode::ValidationFailed);
    assert!(!err.to_string().contains("ZZZ_SECRET_KEY")); assert_eq!(env.post_count(), 0);
}

#[tokio::test]
async fn duplicate_course_requires_clazzid_and_readback_stays_unambiguous() {
    let env = Env::new("clazzid"); let profile = env.create_profile("13800000003", 1_760_000_000);
    let answers = answers_for(FINAL_QUIZ);
    env.push_ok(&duplicate_course_list_html());
    let err = invoke(&env, profile.id, "homework.submit", submit_args(&answers, true, false)).await.unwrap_err();
    assert_eq!(err.code(), ErrorCode::AmbiguousTarget);
    assert_eq!(env.post_count(), 0);

    env.push_ok(&duplicate_course_list_html()); env.push_ok(COURSE_PAGE); env.push_ok(WORK_LIST); env.push_ok(FINAL_QUIZ); env.push_ok(r#"{"status":3}"#);
    let mut preview_args = submit_args(&answers, true, false); preview_args["clazzid"] = json!("1122334");
    let preview = invoke(&env, profile.id, "homework.submit", preview_args).await.unwrap();
    assert_eq!(preview["target"]["class_id"], "1122334");
    let command = preview["next"]["command"].as_array().unwrap();
    assert!(command.windows(2).any(|pair| pair[0] == "--clazzid" && pair[1] == "1122334"), "{preview}");

    let commit_env = Env::new("clazzid-commit"); let commit_profile = commit_env.create_profile("13800000004", 1_760_000_000);
    commit_env.push_ok(&duplicate_course_list_html()); commit_env.push_ok(COURSE_PAGE); commit_env.push_ok(WORK_LIST); commit_env.push_ok(FINAL_QUIZ); commit_env.push_ok(r#"{"status":3}"#); commit_env.push(ok(r#"{"status":true}"#));
    commit_env.push_ok(&duplicate_course_list_html()); commit_env.push_ok(&work_list_done());
    let mut commit_args = submit_args(&answers, false, true); commit_args["clazzid"] = json!("1122334");
    let committed = invoke(&commit_env, commit_profile.id, "homework.submit", commit_args).await.unwrap();
    assert_eq!(committed["status"], "submitted"); assert_eq!(committed["write_intent_state"], "confirmed"); assert_eq!(commit_env.post_count(), 1);
}

#[tokio::test]
async fn commit_yes_posts_once_then_same_business_key_returns_original() {
    let env = Env::new("commit"); let profile = env.create_profile("13800000004", 1_760_000_000);
    let answers = answers_for(FINAL_QUIZ);
    push_commit_sequence(&env, WORK_LIST, r#"{"status":3}"#, ok(r#"{"status":true}"#)); push_readback_done(&env);
    let first = invoke(&env, profile.id, "homework.submit", submit_args(&answers, false, true)).await.unwrap();
    assert_eq!(first["schema_version"], "xxt.write-result/v1"); assert_eq!(first["status"], "submitted");
    assert_eq!(first["write_intent_state"], "confirmed"); assert_eq!(first["verification"]["state"], "submitted");
    assert_eq!(env.post_count(), 1); assert_eq!(env.count("SELECT COUNT(*) FROM write_intents WHERE state = 'confirmed'"), 1);
    assert_eq!(env.count("SELECT COUNT(*) FROM runs WHERE state = 'done'"), 1); assert!(first["events_cursor"].as_i64().unwrap() > 0);
    let calls = env.replay.calls();
    let post = calls.iter().find(|c| matches!(c.method, xxt::proto::transport::Method::Post)).unwrap();
    assert!(post.url.contains("addStudentWorkNewWeb")); assert!(post.form.iter().any(|(name, _)| name == "answer406606705"));
    env.push_ok(&course_list_html());
    let second = invoke(&env, profile.id, "homework.submit", submit_args(&answers, false, true)).await.unwrap();
    assert_eq!(second, first); assert_eq!(env.post_count(), 1);
    { let conn = rusqlite::Connection::open(&env.db_path).unwrap(); conn.execute("UPDATE runs SET state = 'failed' WHERE state = 'done'", []).unwrap(); }
    env.push_ok(&course_list_html());
    let third = invoke(&env, profile.id, "homework.submit", submit_args(&answers, false, true)).await.unwrap();
    assert_eq!(third, first); assert_eq!(env.post_count(), 1); assert_eq!(env.count("SELECT COUNT(*) FROM runs"), 1);
}

#[tokio::test]
async fn unknown_submit_only_reconciles_readonly_and_never_reposts() {
    let env = Env::new("unknown"); let profile = env.create_profile("13800000005", 1_760_000_000);
    let answers = answers_for(FINAL_QUIZ); let pending = work_list_pending();
    push_commit_sequence(&env, &pending, r#"{"status":3}"#, ReplayReply::Error(ProtoError::Transport("connection reset".to_string())));
    let first = invoke(&env, profile.id, "homework.submit", submit_args(&answers, false, true)).await.unwrap();
    assert_eq!(first["status"], "unknown"); assert_eq!(first["write_intent_state"], "unknown");
    assert_eq!(first["verification"]["state"], "unknown"); assert_eq!(first["next"]["kind"], "command"); assert_eq!(env.post_count(), 1);
    let run_id = first["run_id"].as_str().unwrap().to_string();
    assert_eq!(env.open_store().run(&run_id).unwrap().unwrap().state, RunState::Failed);
    assert_eq!(env.open_store().write_intent(profile.id, first["business_key"].as_str().unwrap()).unwrap().unwrap().state, WriteIntentState::Unknown);
    env.push_ok(&course_list_html()); env.push_ok(&pending);
    let mut ctx = env.context(1_760_000_001);
    let still = resume_submit_run_for_profile(&mut ctx, profile.id, &run_id).await.unwrap();
    assert_eq!(still.status, xxt_core::contract::v2::WriteStatus::Unknown);
    assert_eq!(still.write_intent_state, xxt_core::contract::v2::WriteIntentStateView::Unknown); assert_eq!(env.post_count(), 1);
    env.push_ok(&course_list_html()); env.push_ok(&work_list_done());
    let mut ctx = env.context(1_760_000_002);
    let done = resume_submit_run_for_profile(&mut ctx, profile.id, &run_id).await.unwrap();
    assert_eq!(done.status, xxt_core::contract::v2::WriteStatus::AlreadySubmitted);
    assert_eq!(done.write_intent_state, xxt_core::contract::v2::WriteIntentStateView::Confirmed);
    assert_eq!(done.verification.state, xxt_core::contract::v2::WriteVerificationState::Submitted);
    assert_eq!(env.post_count(), 1); assert_eq!(env.open_store().run(&run_id).unwrap().unwrap().state, RunState::Done);
    let calls_before = env.replay.calls().len();
    let mut ctx = env.context(1_760_000_003);
    let again = resume_submit_run_for_profile(&mut ctx, profile.id, &run_id).await.unwrap();
    assert_eq!(again, done); assert_eq!(env.replay.calls().len(), calls_before); assert_eq!(env.post_count(), 1);
}

#[tokio::test]
async fn challenge_handoff_marks_run_failed_without_posting() {
    let env = Env::new("challenge"); let profile = env.create_profile("13800000006", 1_760_000_000);
    let answers = answers_for(FINAL_QUIZ); push_commit_sequence(&env, WORK_LIST, r#"{"status":2}"#, ok("unused"));
    let out = invoke(&env, profile.id, "homework.submit", submit_args(&answers, false, true)).await.unwrap();
    assert_eq!(out["status"], "challenge_required"); assert_eq!(out["verification"]["state"], "pending");
    assert_eq!(out["next"]["kind"], "command"); assert_eq!(out["next"]["command"][0], "homework");
    let run_id = out["run_id"].as_str().unwrap();
    assert_eq!(out["challenge"]["kind"], "image"); assert!(out["challenge"]["id"].as_str().is_some_and(|id| !id.is_empty()));
    assert_eq!(out["challenge"]["payload"]["context"]["workRelationId"], "58999232"); assert_eq!(env.post_count(), 0);
    assert_eq!(env.open_store().run(run_id).unwrap().unwrap().state, RunState::Failed);
    assert_eq!(env.count(&format!("SELECT COUNT(*) FROM captchas WHERE run_id = '{run_id}' AND purpose = 'platform' AND state = 'pending'")), 1);
    assert_eq!(env.count("SELECT COUNT(*) FROM write_intents"), 0);
    let events = env.open_store().events_after(profile.id, 0, None, 100).unwrap();
    let types: Vec<String> = events.iter().map(|e| e.event_type.clone()).collect();
    assert!(types.contains(&"challenge.pending".to_string())); assert!(types.contains(&"run.failed".to_string()));
}

#[tokio::test]
async fn intent_insert_failure_rolls_back_created_run_and_never_posts() {
    let env = Env::new("tx"); let profile = env.create_profile("13800000007", 1_760_000_000);
    let answers = answers_for(FINAL_QUIZ); push_commit_sequence(&env, WORK_LIST, r#"{"status":3}"#, ok(r#"{"status":true}"#));
    { let conn = rusqlite::Connection::open(&env.db_path).unwrap(); conn.execute("CREATE TRIGGER fail_intent BEFORE INSERT ON write_intents BEGIN SELECT RAISE(ABORT, 'boom'); END;", []).unwrap(); }
    let err = invoke(&env, profile.id, "homework.submit", submit_args(&answers, false, true)).await.unwrap_err();
    assert!(matches!(err.code(), ErrorCode::Internal | ErrorCode::Conflict));
    assert_eq!(env.count("SELECT COUNT(*) FROM runs WHERE state = 'failed'"), 1);
    assert_eq!(env.count("SELECT COUNT(*) FROM write_intents"), 0); assert_eq!(env.post_count(), 0);
}

#[tokio::test]
async fn secret_answer_never_enters_db_events_or_errors() {
    let env = Env::new("secret"); let profile = env.create_profile("13800000008", 1_760_000_000);
    let html = r#"<!doctype html><html><body><h2 class="mark_title">简答作业</h2>
<form action="/mooc-ans/work/addStudentWorkNewWeb?token=FORM_SECRET_TOKEN" method="post" id="submitForm" name="submitForm">
<input type="hidden" id="courseId" name="courseId" value="23456789" /><input type="hidden" id="classId" name="classId" value="1122334" />
<input type="hidden" id="cpi" name="cpi" value="99" /><input type="hidden" id="workId" name="workRelationId" value="201" />
<input type="hidden" id="answerId" name="workAnswerId" value="0" /><input type="hidden" id="userId" value="1" />
<input type="hidden" id="uploadEnc" value="UPLOAD_SECRET" /><input type="hidden" id="uploadTimeStamp" value="1796009290504" />
<input type="hidden" id="uploadtype" value="work" /><input type="hidden" id="enc" value="PAGE_SECRET" />
<input type="hidden" id="workTimesEnc" name="workTimesEnc" value="" /><input type="hidden" id="answerwqbid" name="answerwqbid" value="" />
<input type="hidden" id="answertype777" name="answertype777" value="4" /><input type="hidden" id="answer777" name="answer777" value="" />
<div class="questionLi" id="question777" typeName="简答题"><h3 class="mark_name"><p>请简述测试流程</p></h3><textarea id="answerEditor7771" name="answerEditor7771"></textarea></div>
</form></body></html>"#;
    let answers = answers_for(html);
    env.push_ok(&course_list_html()); env.push_ok(COURSE_PAGE); env.push_ok(WORK_LIST); env.push_ok(html); env.push_ok(r#"{"status":3}"#);
    let preview = invoke(&env, profile.id, "homework.submit", submit_args(&answers, true, false)).await.unwrap();
    assert_eq!(preview["schema_version"], "xxt.write-preview/v1");
    let preview_text = serde_json::to_string(&preview).unwrap();
    for secret in ["SECRET_ANSWER_TOKEN_9f3a", "FORM_SECRET_TOKEN", "UPLOAD_SECRET", "PAGE_SECRET"] { assert!(!preview_text.contains(secret)); }
    assert!(!scan_db_for(&env, "SECRET_ANSWER_TOKEN_9f3a")); assert!(!scan_db_for(&env, "FORM_SECRET_TOKEN"));
    env.push_ok(&course_list_html()); env.push_ok(WORK_LIST); env.push_ok(html); env.push_ok(r#"{"status":3}"#); env.push_ok(r#"{"status":true}"#); push_readback_done(&env);
    let result = invoke(&env, profile.id, "homework.submit", submit_args(&answers, false, true)).await.unwrap();
    assert_eq!(result["status"], "submitted");
    let result_text = serde_json::to_string(&result).unwrap();
    for secret in ["SECRET_ANSWER_TOKEN_9f3a", "FORM_SECRET_TOKEN"] { assert!(!result_text.contains(secret)); }
    for secret in ["SECRET_ANSWER_TOKEN_9f3a", "FORM_SECRET_TOKEN", "UPLOAD_SECRET", "PAGE_SECRET"] { assert!(!scan_db_for(&env, secret)); }
    assert_eq!(env.post_count(), 1);
}

fn http_solver_once(answer: &str) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap(); let addr = listener.local_addr().unwrap(); let answer = answer.to_string();
    std::thread::spawn(move || {
        for stream in listener.incoming().take(1) {
            let mut stream = stream.unwrap(); let mut buf = Vec::new(); let mut chunk = [0u8; 1024]; let header_end;
            loop {
                let n = stream.read(&mut chunk).unwrap(); if n == 0 { return; }
                buf.extend_from_slice(&chunk[..n]);
                if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") { header_end = pos + 4; break; }
            }
            let headers = String::from_utf8_lossy(&buf[..header_end]).to_string();
            let length = headers.lines().find_map(|line| { let (name, value) = line.split_once(':')?; if name.eq_ignore_ascii_case("content-length") { value.trim().parse::<usize>().ok() } else { None } }).unwrap_or(0);
            while buf.len() < header_end + length { let n = stream.read(&mut chunk).unwrap(); if n == 0 { break; } buf.extend_from_slice(&chunk[..n]); }
            let body: Value = serde_json::from_slice(&buf[header_end..header_end + length]).unwrap();
            let response = json!({"schema_version": "xxt.solver-answer/v1", "challenge_id": body["challenge_id"].as_str().unwrap(), "answer": answer});
            let payload = serde_json::to_string(&response).unwrap();
            write!(stream, "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}", payload.len(), payload).unwrap();
        }
    });
    format!("http://{addr}/solve")
}

#[tokio::test]
async fn in_call_solver_replans_verifies_and_posts_once_with_new_enc() {
    let url = http_solver_once("1234");
    let mut config = Config::default(); config.solver.chain = vec!["http:test".to_string()];
    let mut http = BTreeMap::new();
    http.insert("test".to_string(), xxt::kernel::config::HttpSolverConfig { url, timeout_ms: 5_000, secret_file: None, secret_env: None });
    config.solver.http = http;
    let env = Env::with_config("in-call-solver", config); let profile = env.create_profile("13800000009", 1_760_000_000);
    let answers = answers_for(FINAL_QUIZ);
    for body in [course_list_html(), COURSE_PAGE.to_string(), WORK_LIST.to_string(), FINAL_QUIZ.to_string(), r#"{"status":2}"#.to_string(), r#"{"status":true,"enc":"NEW_ENC","msg":"ok"}"#.to_string(), FINAL_QUIZ.to_string(), r#"{"status":3}"#.to_string(), r#"{"status":true}"#.to_string()] { env.push_ok(&body); }
    push_readback_done(&env);
    let out = invoke(&env, profile.id, "homework.submit", submit_args(&answers, false, true)).await.unwrap();
    assert_eq!(out["status"], "submitted"); assert_eq!(out["write_intent_state"], "confirmed"); assert_eq!(env.post_count(), 1);
    let calls = env.replay.calls();
    let verify_calls: Vec<_> = calls.iter().filter(|c| c.url.contains("/work/verify/code")).collect();
    assert_eq!(verify_calls.len(), 1); assert!(verify_calls[0].query.iter().any(|(k, v)| k == "inputCode" && v == "1234"));
    let post = calls.iter().find(|c| matches!(c.method, xxt::proto::transport::Method::Post)).unwrap();
    assert!(post.form.iter().any(|(n, v)| n == "workTimesEnc" && v == "NEW_ENC"));
    assert_eq!(env.count("SELECT COUNT(*) FROM captchas WHERE state = 'consumed'"), 1);
    assert_eq!(env.count("SELECT COUNT(*) FROM write_intents WHERE state = 'confirmed'"), 1);
    assert_eq!(env.count("SELECT COUNT(*) FROM runs WHERE state = 'done'"), 1);
    assert!(!scan_db_for(&env, "1234"), "验证码答案不应落库");
}

fn listening_answers() -> AnswerSet {
    let mut children = BTreeMap::new();
    children.insert("11111111-1111-4111-8111-111111111111".to_string(), CompositeChildAnswer::Choice("A".to_string()));
    children.insert("22222222-2222-4222-8222-222222222222".to_string(), CompositeChildAnswer::MultiChoice(vec!["B".to_string(), "A".to_string()]));
    AnswerSet { schema_version: AnswerSetVersion, answers: vec![
        Answer { qid: "99".to_string(), response: AnswerResponse::Composite(CompositeAnswer { answers: children }) },
        Answer { qid: "100".to_string(), response: AnswerResponse::Choice(ChoiceAnswer { option_keys: vec!["A".to_string()] }) },
    ] }
}
fn post_form(env: &Env) -> Vec<(String, String)> { env.replay.calls().into_iter().find(|c| matches!(c.method, xxt::proto::transport::Method::Post)).expect("应发出一次提交 POST").form }

#[tokio::test]
async fn type_19_preview_and_commit_share_encoding_and_form_fields() {
    let env = Env::new("composite-preview-commit"); let profile = env.create_profile("13800000009", 1_760_000_000);
    let answers = listening_answers();
    let encoded = r#"[{"11111111-1111-4111-8111-111111111111":{"type":0,"answer":"A"},"22222222-2222-4222-8222-222222222222":{"type":1,"answer":"AB"}}]"#;
    env.push_ok(&course_list_html()); env.push_ok(COURSE_PAGE); env.push_ok(WORK_LIST); env.push_ok(LISTENING); env.push_ok(r#"{"status":3}"#);
    let preview = invoke(&env, profile.id, "homework.submit", submit_args(&answers, true, false)).await.unwrap();
    assert_eq!(preview["schema_version"], "xxt.write-preview/v1");
    assert_eq!(preview["questions"][0]["qid"], "99"); assert_eq!(preview["questions"][0]["kind"], "composite"); assert_eq!(preview["questions"][0]["fields"], json!(["answer99"]));
    assert_eq!(preview["questions"][1]["qid"], "100"); assert_eq!(preview["questions"][1]["kind"], "choice"); assert_eq!(preview["questions"][1]["fields"], json!(["answer100"]));
    assert!(!serde_json::to_string(&preview).unwrap().contains(encoded), "预览不得回显答案编码"); assert_eq!(env.post_count(), 0);
    env.push_ok(&course_list_html()); env.push_ok(WORK_LIST); env.push_ok(LISTENING); env.push_ok(r#"{"status":3}"#); env.push_ok(r#"{"status":true}"#); push_readback_done(&env);
    let result = invoke(&env, profile.id, "homework.submit", submit_args(&answers, false, true)).await.unwrap();
    assert_eq!(result["schema_version"], "xxt.write-result/v1"); assert_eq!(result["status"], "submitted");
    assert_eq!(preview["business_key"], result["business_key"]); assert_eq!(preview["answer_set_digest"], result["answer_set_digest"]); assert_eq!(preview["request"], result["request"]);
    let form = post_form(&env);
    let value_of = |name: &str| form.iter().find(|(f, _)| f == name).map(|(_, v)| v.as_str()).unwrap_or_else(|| panic!("表单缺少字段 {name}"));
    assert_eq!(value_of("answer99"), encoded); assert_eq!(value_of("answertype99"), "19"); assert_eq!(value_of("answer100"), "A"); assert_eq!(value_of("answertype100"), "0");
}

#[tokio::test]
async fn type_19_encode_mixed_children_in_page_order_with_escaped_qids() {
    let env = Env::new("composite-mixed-order"); let profile = env.create_profile("13800000010", 1_760_000_000);
    let html = r#"<!doctype html><html><body><form id="submitForm" action="/mooc-ans/work/addStudentWorkNewWeb" method="post">
<input type="hidden" id="courseId" name="courseId" value="23456789" /><input type="hidden" id="classId" name="classId" value="1122334" />
<input type="hidden" id="cpi" name="cpi" value="99" /><input type="hidden" id="workId" name="workRelationId" value="201" />
<input type="hidden" id="answerId" name="workAnswerId" value="0" /><input type="hidden" id="userId" value="1" />
<input type="hidden" id="uploadEnc" value="u" /><input type="hidden" id="uploadTimeStamp" value="1" />
<input type="hidden" id="uploadtype" value="work" /><input type="hidden" id="enc" value="e" />
<input type="hidden" id="workTimesEnc" name="workTimesEnc" value="" /><input type="hidden" id="answerwqbid" name="answerwqbid" value="" />
<input type="hidden" id="answertype88" name="answertype88" value="19" /><input type="hidden" id="answer88" name="answer88" value="" />
<input type="hidden" id="answertype89" name="answertype89" value="0" /><input type="hidden" id="answer89" name="answer89" value="" />
<h2 class="mark_title">合成页：混合子题与特殊字符 qid</h2>
<div class="questionLi" id="question88" typeName="听力题"><h3 class="mark_name"><p>Parent stem</p></h3>
<div class="reading_answer" itemid='c"1\z' qtype="0"><div class="reader_answer_tit">One</div>
<div class="answer"><span class="num_option" data="K1">A</span><div class="answer_p"><p>first</p></div></div>
<div class="answer"><span class="num_option" data="K2">B</span><div class="answer_p"><p>second</p></div></div></div>
<div class="reading_answer" itemid="c&lt;2&gt;" qtype="1"><div class="reader_answer_tit">Two</div><ul class="mark_letter"><li>A. <p>red</p></li><li>B. <p>blue</p></li></ul></div>
<div class="reading_answer" itemid="c3" qtype="3"><div class="reader_answer_tit">Three</div>
<div class="answer"><span class="num_option" data="T">A</span><div class="answer_p"><p>true</p></div></div>
<div class="answer"><span class="num_option" data="F">B</span><div class="answer_p"><p>false</p></div></div></div></div>
<div class="questionLi" id="question89" typeName="单选题"><h3 class="mark_name"><p>Separate</p></h3><ul class="mark_letter"><li>A. <p>only</p></li></ul></div>
</form></body></html>"#;
    let mut children = BTreeMap::new();
    children.insert("c\"1\\z".to_string(), CompositeChildAnswer::Choice("K2".to_string()));
    children.insert("c<2>".to_string(), CompositeChildAnswer::MultiChoice(vec!["B".to_string(), "A".to_string()]));
    children.insert("c3".to_string(), CompositeChildAnswer::Judge(false));
    let answers = AnswerSet { schema_version: AnswerSetVersion, answers: vec![
        Answer { qid: "88".to_string(), response: AnswerResponse::Composite(CompositeAnswer { answers: children }) },
        Answer { qid: "89".to_string(), response: AnswerResponse::Choice(ChoiceAnswer { option_keys: vec!["A".to_string()] }) },
    ] };
    env.push_ok(&course_list_html()); env.push_ok(COURSE_PAGE); env.push_ok(WORK_LIST); env.push_ok(html); env.push_ok(r#"{"status":3}"#); env.push_ok(r#"{"status":true}"#); push_readback_done(&env);
    let result = invoke(&env, profile.id, "homework.submit", submit_args(&answers, false, true)).await.unwrap();
    assert_eq!(result["status"], "submitted");
    let form = post_form(&env);
    let value_of = |name: &str| form.iter().find(|(f, _)| f == name).map(|(_, v)| v.as_str()).unwrap_or_else(|| panic!("表单缺少字段 {name}"));
    let expected = r#"[{"c\"1\\z":{"type":0,"answer":"K2"},"c<2>":{"type":1,"answer":"AB"},"c3":{"type":3,"answer":false}}]"#;
    assert_eq!(value_of("answer88"), expected); assert_eq!(value_of("answertype88"), "19");
    let parsed: Value = serde_json::from_str(value_of("answer88")).expect("答案应是合法 JSON");
    assert!(parsed[0].get("c\"1\\z").is_some()); assert!(parsed[0].get("c<2>").is_some());
    assert_eq!(parsed[0]["c\"1\\z"]["answer"], "K2"); assert_eq!(parsed[0]["c3"]["answer"], false); assert_eq!(value_of("answer89"), "A");
}

#[tokio::test]
async fn form_encodes_essay_html_blanks_judge_and_option_keys() {
    let env = Env::new("answer-types-form"); let profile = env.create_profile("13800000011", 1_760_000_000);
    let text = |qid: &str, s: &str| Answer { qid: qid.to_string(), response: AnswerResponse::Text(TextAnswer { text: s.to_string(), artifacts: None }) };
    let blanks = |qid: &str, a: &str, b: &str| Answer { qid: qid.to_string(), response: AnswerResponse::FillBlank(FillBlankAnswer { blanks: vec![BlankAnswer { index: 1, text: a.to_string() }, BlankAnswer { index: 2, text: b.to_string() }] }) };
    let answers = AnswerSet { schema_version: AnswerSetVersion, answers: vec![
        text("601", "第一行 & < 3\n\n第二行 \"引号\""), blanks("602", "main", "argv"), blanks("603", "甲", "乙"),
        Answer { qid: "604".to_string(), response: AnswerResponse::Judge(JudgeAnswer { value: false }) },
        Answer { qid: "605".to_string(), response: AnswerResponse::Choice(ChoiceAnswer { option_keys: vec!["K2".to_string()] }) },
        Answer { qid: "606".to_string(), response: AnswerResponse::MultiChoice(MultiChoiceAnswer { option_keys: vec!["M2".to_string(), "M1".to_string()] }) },
    ] };
    env.push_ok(&course_list_html()); env.push_ok(COURSE_PAGE); env.push_ok(WORK_LIST); env.push_ok(ANSWER_TYPES); env.push_ok(r#"{"status":3}"#); env.push_ok(r#"{"status":true}"#); push_readback_done(&env);
    let result = invoke(&env, profile.id, "homework.submit", submit_args(&answers, false, true)).await.unwrap();
    assert_eq!(result["status"], "submitted");
    let form = post_form(&env);
    let value_of = |name: &str| form.iter().find(|(f, _)| f == name).map(|(_, v)| v.as_str()).unwrap_or_else(|| panic!("表单缺少字段 {name}"));
    assert_eq!(value_of("answer601"), "<p>第一行 &amp; &lt; 3</p><p>第二行 &quot;引号&quot;</p>");
    assert_eq!(value_of("answerEditor6021"), "main"); assert_eq!(value_of("answerEditor6022"), "argv"); assert_eq!(value_of("answer602"), "");
    assert_eq!(value_of("answer603"), "<p>甲</p><p>乙</p>"); assert_eq!(value_of("answer604"), "false");
    assert_eq!(value_of("answer605"), "K2"); assert_eq!(value_of("answer606"), "M1M2");
}

#[tokio::test]
async fn form_encodes_enabled_text_multi_blank_and_composite_children() {
    let env = Env::new("expanded-types-form"); let profile = env.create_profile("13800000012", 1_760_000_000);
    let c0 = "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa"; let c1 = "bbbbbbbb-bbbb-4bbb-8bbb-bbbbbbbbbbbb";
    let c2 = "cccccccc-cccc-4ccc-8ccc-cccccccccccc"; let c3 = "dddddddd-dddd-4ddd-8ddd-dddddddddddd"; let c4 = "eeeeeeee-eeee-4eee-8eee-eeeeeeeeeeee";
    let mut children = BTreeMap::new();
    children.insert(c0.to_string(), CompositeChildAnswer::Choice("B".to_string()));
    children.insert(c1.to_string(), CompositeChildAnswer::MultiChoice(vec!["B".to_string(), "A".to_string()]));
    children.insert(c2.to_string(), CompositeChildAnswer::FillBlank(FillBlankAnswer { blanks: vec![BlankAnswer { index: 1, text: "子甲 & <".to_string() }, BlankAnswer { index: 2, text: "子乙".to_string() }] }));
    children.insert(c3.to_string(), CompositeChildAnswer::Judge(false));
    children.insert(c4.to_string(), CompositeChildAnswer::Text(TextAnswer { text: "说明 & <文>".to_string(), artifacts: None }));
    let text = |qid: &str, s: &str| Answer { qid: qid.to_string(), response: AnswerResponse::Text(TextAnswer { text: s.to_string(), artifacts: None }) };
    let blanks = |qid: &str, a: &str, b: &str| Answer { qid: qid.to_string(), response: AnswerResponse::FillBlank(FillBlankAnswer { blanks: vec![BlankAnswer { index: 1, text: a.to_string() }, BlankAnswer { index: 2, text: b.to_string() }] }) };
    let answers = AnswerSet { schema_version: AnswerSetVersion, answers: vec![
        text("701", "五 & <文>"), text("702", "七"), text("703", "八"), text("704", "十八"),
        blanks("705", "甲 & <1>", "乙"), blanks("706", "丙", "丁"),
        Answer { qid: "707".to_string(), response: AnswerResponse::Composite(CompositeAnswer { answers: children }) },
    ] };
    env.push_ok(&course_list_html()); env.push_ok(COURSE_PAGE); env.push_ok(WORK_LIST); env.push_ok(EXPANDED_TYPES); env.push_ok(r#"{"status":3}"#);
    let preview = invoke(&env, profile.id, "homework.submit", submit_args(&answers, true, false)).await.unwrap();
    let preview_questions = preview["questions"].as_array().expect("预览应含 questions");
    let preview_by_qid = |qid: &str| preview_questions.iter().find(|q| q["qid"] == qid).unwrap_or_else(|| panic!("预览缺少 {qid}"));
    for qid in ["701", "702", "703", "704"] { assert_eq!(preview_by_qid(qid)["kind"], "text"); assert_eq!(preview_by_qid(qid)["fields"], json!([format!("answer{qid}")])); }
    for qid in ["705", "706"] { assert_eq!(preview_by_qid(qid)["kind"], "fill_blank"); assert_eq!(preview_by_qid(qid)["fields"], json!([format!("answerEditor{qid}1"), format!("answerEditor{qid}2")])); }
    assert_eq!(preview_by_qid("707")["kind"], "composite"); assert_eq!(preview_by_qid("707")["fields"], json!(["answer707"]));
    let preview_text = serde_json::to_string(&preview).unwrap();
    for secret in ["五 &", "子甲", "说明"] { assert!(!preview_text.contains(secret), "预览不得回显答案 {secret}"); }
    assert_eq!(env.post_count(), 0);
    env.push_ok(&course_list_html()); env.push_ok(WORK_LIST); env.push_ok(EXPANDED_TYPES); env.push_ok(r#"{"status":3}"#); env.push_ok(r#"{"status":true}"#); push_readback_done(&env);
    let result = invoke(&env, profile.id, "homework.submit", submit_args(&answers, false, true)).await.unwrap();
    assert_eq!(result["status"], "submitted");
    let form = post_form(&env);
    let value_of = |name: &str| form.iter().find(|(f, _)| f == name).map(|(_, v)| v.as_str()).unwrap_or_else(|| panic!("表单缺少字段 {name}"));
    assert_eq!(value_of("answer701"), "<p>五 &amp; &lt;文&gt;</p>"); assert_eq!(value_of("answer702"), "<p>七</p>");
    assert_eq!(value_of("answer703"), "<p>八</p>"); assert_eq!(value_of("answer704"), "<p>十八</p>");
    assert_eq!(value_of("answerEditor7051"), "甲 & <1>"); assert_eq!(value_of("answerEditor7052"), "乙"); assert_eq!(value_of("answer705"), "");
    assert_eq!(value_of("answerEditor7061"), "丙"); assert_eq!(value_of("answerEditor7062"), "丁"); assert_eq!(value_of("answer706"), "");
    let expected_composite = format!(concat!(r#"[{{"{}":{{"type":0,"answer":"B"}},"#,
        r#""{}":{{"type":1,"answer":"AB"}},"#,
        r#""{}":{{"type":2,"answer":[{{"content":"<p>子甲 &amp; &lt;</p>","name":"1"}},{{"content":"<p>子乙</p>","name":"2"}}]}},"#,
        r#""{}":{{"type":3,"answer":false}},"#,
        r#""{}":{{"type":4,"answer":"<p>说明 &amp; &lt;文&gt;</p>"}}}}]"#), c0, c1, c2, c3, c4);
    assert_eq!(value_of("answer707"), expected_composite);
    let parsed: Value = serde_json::from_str(value_of("answer707")).expect("组合答案应是合法 JSON");
    assert_eq!(parsed[0][c2]["answer"][0]["name"], "1"); assert_eq!(parsed[0][c4]["answer"], "<p>说明 &amp; &lt;文&gt;</p>");
}

fn artifact_page_html() -> String {
    r#"<!doctype html><html><body><form id="submitForm" name="submitForm" action="/mooc-ans/work/addStudentWorkNewWeb" method="post">
<input type="hidden" id="courseId" name="courseId" value="23456789" /><input type="hidden" id="classId" name="classId" value="1122334" />
<input type="hidden" id="cpi" name="cpi" value="99" /><input type="hidden" id="workId" name="workRelationId" value="601" />
<input type="hidden" id="answerId" name="workAnswerId" value="0" /><input type="hidden" id="userId" value="1" />
<input type="hidden" id="uploadEnc" value="u" /><input type="hidden" id="uploadTimeStamp" value="1" />
<input type="hidden" id="uploadtype" value="work" /><input type="hidden" id="enc" value="e" />
<input type="hidden" id="workTimesEnc" name="workTimesEnc" value="" /><input type="hidden" id="answerwqbid" name="answerwqbid" value="" />
<input type="hidden" id="answertype601" name="answertype601" value="6" /><input type="hidden" id="answer601" name="answer601" value="" />
<h2 class="mark_title">附件简答</h2><div class="questionLi" id="question601" typeName="论述题"><h3 class="mark_name"><p>请上传附件</p></h3></div>
</form></body></html>"#.to_string()
}
fn artifact_file(env: &Env, name: &str, bytes: &[u8]) -> PathBuf {
    let dir = env._dir.dir.join("artifacts"); std::fs::create_dir_all(&dir).unwrap(); let path = dir.join(name); std::fs::write(&path, bytes).unwrap(); path
}
fn answers_with_artifacts(html: &str, artifacts: Vec<Artifact>) -> AnswerSet {
    let mut answers = answers_for(html); let mut found = false;
    for answer in &mut answers.answers {
        if let AnswerResponse::Text(text) = &mut answer.response { text.artifacts = Some(artifacts.clone()); found = true; break; }
    }
    assert!(found, "fixture 应含文本题"); answers
}
fn upload_ok(objectid: &str) -> ReplayReply { ok(&json!({"state": "SUCCESS", "objectid": objectid}).to_string()) }
fn upload_call_count(env: &Env) -> usize { env.replay.calls().iter().filter(|c| c.upload.is_some()).count() }
fn submit_call_count(env: &Env) -> usize { env.replay.calls().iter().filter(|c| c.url.contains("addStudentWorkNewWeb")).count() }
fn artifact(kind: ArtifactKind, path: String, filename: &str, mime: &str, sha256: Option<String>) -> Artifact {
    Artifact { kind, path, filename: Some(filename.to_string()), mime: mime.to_string(), sha256 }
}
fn push_preview_until_artifact_page(env: &Env) { env.push_ok(&course_list_html()); env.push_ok(COURSE_PAGE); env.push_ok(WORK_LIST); env.push_ok(&artifact_page_html()); }
fn push_artifact_commit(env: &Env) { push_preview_until_artifact_page(env); env.push_ok(r#"{"status":3}"#); env.push_ok(&artifact_page_html()); }
fn seed_cas_blob(profile_id: i64, bytes: &[u8]) -> (String, PathBuf) { let cas = Cas::new(TempRoot::new()); let outcome = cas.put_bytes(Some(profile_id), bytes, None).expect("写入 CAS blob 失败"); (outcome.blob.sha256, outcome.blob.path) }

#[tokio::test]
async fn artifact_upload_embeds_html_and_checkpoint_has_no_path_or_answer() {
    let env = Env::new("artifact-upload"); let profile = env.create_profile("13800000061", 1_760_000_000);
    let image_path = artifact_file(&env, "photo.png", b"\x89PNG\r\n\x1a\nfake");
    let file_path = artifact_file(&env, "notes.txt", b"attachment body");
    let answers = answers_with_artifacts(&artifact_page_html(), vec![
        artifact(ArtifactKind::Image, image_path.to_string_lossy().into_owned(), "照片.png", "image/png", None),
        artifact(ArtifactKind::File, file_path.to_string_lossy().into_owned(), "a&b\"<x>.txt", "text/plain", None),
    ]);
    env.push_ok(&course_list_html()); env.push_ok(COURSE_PAGE); env.push_ok(WORK_LIST); env.push_ok(&artifact_page_html()); env.push_ok(r#"{"status":3}"#);
    env.push_ok(&artifact_page_html()); env.push(upload_ok("objimg123")); env.push(upload_ok("objfile456")); env.push_ok(r#"{"status":true}"#); push_readback_done(&env);
    let out = invoke(&env, profile.id, "homework.submit", submit_args(&answers, false, true)).await.unwrap();
    assert_eq!(out["status"], "submitted");
    let calls = env.replay.calls();
    let uploads: Vec<_> = calls.iter().filter(|c| c.upload.is_some()).collect(); assert_eq!(uploads.len(), 2);
    for upload in &uploads {
        let meta = upload.upload.as_ref().unwrap();
        assert_eq!(meta.file_field, "upfile"); assert_eq!(meta.max_bytes, 200 * 1024 * 1024);
        assert!(upload.referer.as_deref().is_some_and(|r| r.contains("mooc2/work")));
        for (key, value) in [("uploadtype", "work"), ("source", "1"), ("enc2", "u"), ("t", "1"), ("uid", "1")] { assert!(upload.query.iter().any(|(k, v)| k == key && v == value), "上传 query 缺少 {key}={value}"); }
        assert!(upload.form.iter().any(|(k, v)| k == "name" && !v.is_empty()));
        assert!(upload.form.iter().any(|(k, v)| k == "type" && !v.is_empty()));
        assert!(upload.form.iter().any(|(k, _)| k == "lastModifiedDate"));
    }
    assert_eq!(uploads[0].upload.as_ref().unwrap().file_name, "照片.png"); assert_eq!(uploads[0].upload.as_ref().unwrap().file_mime, "image/png");
    assert_eq!(uploads[1].upload.as_ref().unwrap().file_name, "a&b\"<x>.txt"); assert_eq!(uploads[1].upload.as_ref().unwrap().file_mime, "text/plain");
    let submit = calls.iter().find(|c| c.url.contains("addStudentWorkNewWeb")).unwrap();
    let answer_value = submit.form.iter().find(|(_, v)| v.contains("ans-ued-img")).map(|(_, v)| v.as_str()).expect("提交表单应含附件嵌入");
    assert!(answer_value.contains(r#"<img class="ans-ued-img" src="https://p.ananas.chaoxing.com/star4/objimg123/origin.png">"#));
    assert!(answer_value.contains(r#"<a href="/mooc-ans/ueditorupload/read?objectId=objfile456">a&amp;b&quot;&lt;x&gt;.txt</a>"#));
    assert!(answer_value.find("<p>").unwrap() < answer_value.find("<img").unwrap(), "正文应排在附件之前");
    let run_id = out["run_id"].as_str().unwrap(); let run = env.open_store().run(run_id).unwrap().unwrap();
    assert!(run.checkpoint.contains("objimg123")); assert!(run.checkpoint.contains("objfile456")); assert!(run.checkpoint.contains("embed_digest"));
    assert!(!run.checkpoint.contains("photo.png")); assert!(!run.checkpoint.contains("notes.txt")); assert!(!run.checkpoint.contains("a&b"));
    assert!(!run.checkpoint.contains(&image_path.to_string_lossy().to_string())); assert!(!run.checkpoint.contains("SECRET_ANSWER_TOKEN_9f3a"));
    assert!(!scan_db_for(&env, &image_path.to_string_lossy())); assert!(!scan_db_for(&env, "SECRET_ANSWER_TOKEN_9f3a"));
    assert_eq!(env.count("SELECT COUNT(*) FROM write_intents"), 1);
}

#[tokio::test(start_paused = true)]
async fn slow_artifact_upload_renews_lease_and_blocks_concurrent_submit() {
    let env = Env::new("artifact-slow-upload"); let profile = env.create_profile("13800002120", 1_760_000_000);
    let path = artifact_file(&env, "slow.png", b"slow upload png");
    let answers = answers_with_artifacts(&artifact_page_html(), vec![artifact(ArtifactKind::Image, path.to_string_lossy().into_owned(), "慢图.png", "image/png", None)]);
    env.push_ok(&course_list_html()); env.push_ok(COURSE_PAGE); env.push_ok(WORK_LIST); env.push_ok(&artifact_page_html()); env.push_ok(r#"{"status":3}"#); env.push_ok(&artifact_page_html());
    env.replay.push_delayed(Duration::from_secs(130), upload_ok("slowobj123"));
    let clock: Arc<dyn Clock> = Arc::new(PausedClock::new(1_760_000_000));
    let first = invoke_with_clock(&env, profile.id, "homework.submit", submit_args(&answers, false, true), Arc::clone(&clock));
    let second = async {
        tokio::time::sleep(Duration::from_secs(121)).await;
        env.push_ok(&course_list_html()); env.push_ok(COURSE_PAGE); env.push_ok(WORK_LIST); env.push_ok(&artifact_page_html()); env.push_ok(r#"{"status":3}"#);
        let result = invoke_with_clock(&env, profile.id, "homework.submit", submit_args(&answers, false, true), Arc::clone(&clock)).await;
        env.push_ok(r#"{"status":true}"#); push_readback_done(&env); result
    };
    let (first, second) = tokio::join!(first, second);
    assert_eq!(second.unwrap_err().code(), ErrorCode::Conflict);
    let first = first.unwrap(); assert_eq!(first["status"], "submitted");
    assert_eq!(upload_call_count(&env), 1, "慢上传期间不能重复上传附件"); assert_eq!(submit_call_count(&env), 1, "不能重复提交");
    assert_eq!(env.count("SELECT COUNT(*) FROM write_intents WHERE state = 'confirmed'"), 1);
}

#[tokio::test(start_paused = true)]
async fn artifact_upload_lease_lost_aborts_without_intent_or_submit() {
    let env = Env::new("artifact-upload-lease-lost"); let profile = env.create_profile("13800002121", 1_760_000_000);
    let path = artifact_file(&env, "lost.png", b"lost upload png");
    let answers = answers_with_artifacts(&artifact_page_html(), vec![artifact(ArtifactKind::Image, path.to_string_lossy().into_owned(), "丢租约.png", "image/png", None)]);
    env.push_ok(&course_list_html()); env.push_ok(COURSE_PAGE); env.push_ok(WORK_LIST); env.push_ok(&artifact_page_html()); env.push_ok(r#"{"status":3}"#); env.push_ok(&artifact_page_html());
    env.replay.push_delayed(Duration::from_secs(130), upload_ok("lostobj123"));
    let clock: Arc<dyn Clock> = Arc::new(PausedClock::new(1_760_000_000));
    let thief = async { tokio::time::sleep(Duration::from_secs(6)).await; rusqlite::Connection::open(&env.db_path).unwrap().execute("UPDATE runs SET lease_owner = 'other-worker'", []).unwrap(); };
    let (result, ()) = tokio::join!(invoke_with_clock(&env, profile.id, "homework.submit", submit_args(&answers, false, true), Arc::clone(&clock)), thief);
    let err = result.unwrap_err(); assert_eq!(err.code(), ErrorCode::Conflict);
    assert_eq!(err.details().and_then(|d| d.get("lease_heartbeat")).and_then(Value::as_str), Some("lost"));
    assert!(clock.now_unix() < 1_760_000_100, "租约丢失后应立即中止上传 future，不等待慢响应");
    assert_eq!(upload_call_count(&env), 1); assert_eq!(submit_call_count(&env), 0);
    assert_eq!(env.count("SELECT COUNT(*) FROM write_intents"), 0, "租约丢失不得写入失败意图");
}

#[tokio::test]
async fn artifact_dry_run_preview_does_not_upload_or_leak_path() {
    let env = Env::new("artifact-preview"); let profile = env.create_profile("13800000062", 1_760_000_000);
    let image_path = artifact_file(&env, "preview.png", b"not really png");
    let answers = answers_with_artifacts(&artifact_page_html(), vec![artifact(ArtifactKind::Image, image_path.to_string_lossy().into_owned(), "预览图.png", "image/png", None)]);
    push_preview_until_artifact_page(&env); env.push_ok(r#"{"status":3}"#);
    let out = invoke(&env, profile.id, "homework.submit", submit_args(&answers, true, false)).await.unwrap();
    assert_eq!(out["will_write"], true); assert_eq!(upload_call_count(&env), 0); assert_eq!(submit_call_count(&env), 0);
    assert!(env.replay.calls().iter().any(|c| c.url.contains("/work/validate")), "dry-run 预览前必须调用 /work/validate");
    assert_eq!(env.post_count(), 0);
    let rendered = out.to_string();
    assert!(!rendered.contains(&image_path.to_string_lossy().to_string())); assert!(!rendered.contains("预览图.png"));
}

async fn run_artifact_upload_rejection(body: &str) {
    let env = Env::new("artifact-reject"); let profile = env.create_profile("13800000063", 1_760_000_000);
    let path = artifact_file(&env, "reject.png", b"bad upload");
    let answers = answers_with_artifacts(&artifact_page_html(), vec![artifact(ArtifactKind::Image, path.to_string_lossy().into_owned(), "reject.png", "image/png", None)]);
    push_artifact_commit(&env); env.push_ok(body);
    let err = invoke(&env, profile.id, "homework.submit", submit_args(&answers, false, true)).await.unwrap_err();
    assert_eq!(err.code(), ErrorCode::ParseDrift); assert_eq!(upload_call_count(&env), 1); assert_eq!(submit_call_count(&env), 0);
    assert_eq!(env.count("SELECT COUNT(*) FROM runs WHERE state = 'failed'"), 1);
    assert_eq!(env.count("SELECT COUNT(*) FROM write_intents WHERE state = 'failed'"), 0);
}

#[tokio::test]
async fn artifact_upload_non_success_missing_objectid_and_malformed_fail_closed() {
    for body in [r#"{"state":"FAIL","objectid":"obj1"}"#, r#"{"state":"SUCCESS"}"#, "not-json", r#"{"state":"SUCCESS","objectid":"../evil"}"#] { run_artifact_upload_rejection(body).await; }
}

#[tokio::test]
async fn artifact_upload_uses_objectid_from_star4_url() {
    let env = Env::new("artifact-url-objectid"); let profile = env.create_profile("13800000064", 1_760_000_000);
    let path = artifact_file(&env, "url.png", b"url objectid");
    let answers = answers_with_artifacts(&artifact_page_html(), vec![artifact(ArtifactKind::Image, path.to_string_lossy().into_owned(), "url.png", "image/png", None)]);
    push_artifact_commit(&env);
    env.push_ok(r#"{"state":"SuCcEsS","url":"https://p.ananas.chaoxing.com/star4/objfromurl/origin.png?x=1"}"#); env.push_ok(r#"{"status":true}"#); push_readback_done(&env);
    let out = invoke(&env, profile.id, "homework.submit", submit_args(&answers, false, true)).await.unwrap();
    assert_eq!(out["status"], "submitted");
    let submit = env.replay.calls().into_iter().find(|c| c.url.contains("addStudentWorkNewWeb")).unwrap();
    assert!(submit.form.iter().any(|(_, v)| v.contains("star4/objfromurl/origin.png")));
}

#[tokio::test]
async fn artifact_upload_fails_closed_when_refreshed_page_misses_upload_context() {
    let env = Env::new("artifact-drift"); let profile = env.create_profile("13800000065", 1_760_000_000);
    let path = artifact_file(&env, "drift.png", b"drift");
    let answers = answers_with_artifacts(&artifact_page_html(), vec![artifact(ArtifactKind::Image, path.to_string_lossy().into_owned(), "drift.png", "image/png", None)]);
    let page = artifact_page_html(); let broken = page.replace("id=\"uploadEnc\"", "id=\"uploadDisabled\""); assert_ne!(broken, page);
    env.push_ok(&course_list_html()); env.push_ok(COURSE_PAGE); env.push_ok(WORK_LIST); env.push_ok(&artifact_page_html()); env.push_ok(r#"{"status":3}"#); env.push_ok(&broken);
    let err = invoke(&env, profile.id, "homework.submit", submit_args(&answers, false, true)).await.unwrap_err();
    assert_eq!(err.code(), ErrorCode::ParseDrift); assert_eq!(upload_call_count(&env), 0); assert_eq!(submit_call_count(&env), 0);
}

async fn preview_artifact_error(artifact: Artifact) -> ErrorCode {
    let env = Env::new("artifact-invalid"); let profile = env.create_profile("13800000066", 1_760_000_000);
    let page = artifact_page_html(); let answers = answers_with_artifacts(&page, vec![artifact]);
    env.push_ok(&course_list_html()); env.push_ok(COURSE_PAGE); env.push_ok(WORK_LIST); env.push_ok(&page);
    let err = invoke(&env, profile.id, "homework.submit", submit_args(&answers, true, false)).await.unwrap_err();
    assert_eq!(upload_call_count(&env), 0); assert_eq!(submit_call_count(&env), 0); err.code()
}

#[tokio::test]
async fn artifact_file_validation_failures_are_rejected_before_upload() {
    let env = Env::new("artifact-files"); let base = env._dir.dir.join("files"); std::fs::create_dir_all(&base).unwrap();
    let missing = base.join("missing.png").to_string_lossy().into_owned();
    assert_eq!(preview_artifact_error(artifact(ArtifactKind::Image, missing, "missing.png", "image/png", None)).await, ErrorCode::ValidationFailed);
    assert_eq!(preview_artifact_error(artifact(ArtifactKind::Image, "relative.png".to_string(), "relative.png", "image/png", None)).await, ErrorCode::ValidationFailed);
    let text_path = base.join("mismatch.txt"); std::fs::write(&text_path, b"hello").unwrap();
    let text = text_path.to_string_lossy().into_owned();
    assert_eq!(preview_artifact_error(artifact(ArtifactKind::Image, text.clone(), "mismatch.png", "image/png", Some("0".repeat(64)))).await, ErrorCode::ValidationFailed);
    assert_eq!(preview_artifact_error(artifact(ArtifactKind::File, text, "mismatch.txt", "image/png", None)).await, ErrorCode::ValidationFailed);
    let big_path = base.join("too-big.bin"); let big = std::fs::File::create(&big_path).unwrap(); big.set_len(200 * 1024 * 1024 + 1).unwrap(); drop(big);
    assert_eq!(preview_artifact_error(artifact(ArtifactKind::File, big_path.to_string_lossy().into_owned(), "too-big.bin", "application/octet-stream", None)).await, ErrorCode::ValidationFailed);
}

#[tokio::test]
async fn unknown_submit_with_artifact_resume_does_not_reupload() {
    let env = Env::new("artifact-unknown"); let profile = env.create_profile("13800000067", 1_760_000_000);
    let path = artifact_file(&env, "unknown.png", b"unknown upload");
    let answers = answers_with_artifacts(&artifact_page_html(), vec![artifact(ArtifactKind::Image, path.to_string_lossy().into_owned(), "unknown.png", "image/png", None)]);
    let pending = work_list_pending();
    env.push_ok(&course_list_html()); env.push_ok(COURSE_PAGE); env.push_ok(&pending); env.push_ok(&artifact_page_html()); env.push_ok(r#"{"status":3}"#);
    env.push_ok(&artifact_page_html()); env.push(upload_ok("objunknown")); env.push(ReplayReply::Error(ProtoError::Transport("connection reset".to_string())));
    let first = invoke(&env, profile.id, "homework.submit", submit_args(&answers, false, true)).await.unwrap();
    assert_eq!(first["status"], "unknown"); assert_eq!(upload_call_count(&env), 1); assert_eq!(submit_call_count(&env), 1);
    let run_id = first["run_id"].as_str().unwrap().to_string(); let run = env.open_store().run(&run_id).unwrap().unwrap();
    assert!(run.checkpoint.contains("objunknown")); assert!(!run.checkpoint.contains(&path.to_string_lossy().to_string()));
    env.push_ok(&course_list_html()); env.push_ok(&pending);
    let mut ctx = env.context(1_760_000_001);
    let still = resume_submit_run_for_profile(&mut ctx, profile.id, &run_id).await.unwrap();
    assert_eq!(still.status, xxt_core::contract::v2::WriteStatus::Unknown); assert_eq!(upload_call_count(&env), 1); assert_eq!(submit_call_count(&env), 1);
}

#[tokio::test]
async fn artifact_upload_failure_then_same_answer_retry_succeeds() {
    let env = Env::new("artifact-retry"); let profile = env.create_profile("13800000071", 1_760_000_000);
    let path = artifact_file(&env, "retry.png", b"retry upload"); let page = artifact_page_html();
    let answers = answers_with_artifacts(&page, vec![artifact(ArtifactKind::Image, path.to_string_lossy().into_owned(), "retry.png", "image/png", None)]);
    push_artifact_commit(&env); env.push(ok(r#"{"state":"FAIL","objectid":"x"}"#));
    let err = invoke(&env, profile.id, "homework.submit", submit_args(&answers, false, true)).await.unwrap_err();
    assert_eq!(err.code(), ErrorCode::ParseDrift); assert_eq!(upload_call_count(&env), 1); assert_eq!(submit_call_count(&env), 0);
    assert_eq!(env.count("SELECT COUNT(*) FROM write_intents"), 0); assert_eq!(env.count("SELECT COUNT(*) FROM runs WHERE state = 'failed'"), 1);
    env.push_ok(&course_list_html()); env.push_ok(WORK_LIST); env.push_ok(&page); env.push_ok(r#"{"status":3}"#); env.push_ok(&page); env.push(upload_ok("objretry")); env.push_ok(r#"{"status":true}"#); push_readback_done(&env);
    let out = invoke(&env, profile.id, "homework.submit", submit_args(&answers, false, true)).await.unwrap();
    assert_eq!(out["status"], "submitted"); assert_eq!(out["write_intent_state"], "confirmed");
    assert_eq!(upload_call_count(&env), 2); assert_eq!(submit_call_count(&env), 1);
    assert_eq!(env.count("SELECT COUNT(*) FROM write_intents WHERE state = 'confirmed'"), 1);
    assert_eq!(env.count("SELECT COUNT(*) FROM runs WHERE state = 'failed'"), 1); assert_eq!(env.count("SELECT COUNT(*) FROM runs WHERE state = 'done'"), 1);
    assert!(!scan_db_for(&env, &path.to_string_lossy()));
}

#[tokio::test]
async fn submit_login_redirect_is_definite_failure_and_retry_is_allowed() {
    let env = Env::new("submit-auth"); let profile = env.create_profile("13800000072", 1_760_000_000);
    let answers = answers_for(FINAL_QUIZ);
    push_commit_sequence(&env, WORK_LIST, r#"{"status":3}"#, redirect(302, "https://passport2.chaoxing.com/login?redirect=work"));
    let first = invoke(&env, profile.id, "homework.submit", submit_args(&answers, false, true)).await.unwrap();
    assert_eq!(first["status"], "failed"); assert_eq!(first["write_intent_state"], "failed");
    assert_eq!(first["verification"]["state"], "pending"); assert_eq!(first["verification"]["source"], "platform:submit_auth");
    assert_eq!(first["next"]["kind"], "command"); assert_eq!(first["next"]["command"][0], "homework"); assert_eq!(env.post_count(), 1);
    assert_eq!(env.count("SELECT COUNT(*) FROM write_intents WHERE state = 'failed'"), 1);
    let run_id = first["run_id"].as_str().unwrap().to_string(); assert_eq!(env.open_store().run(&run_id).unwrap().unwrap().state, RunState::Failed);
    env.push_ok(&course_list_html()); env.push_ok(WORK_LIST); env.push_ok(FINAL_QUIZ); env.push_ok(r#"{"status":3}"#); env.push_ok(r#"{"status":true}"#); push_readback_done(&env);
    let second = invoke(&env, profile.id, "homework.submit", submit_args(&answers, false, true)).await.unwrap();
    assert_eq!(second["status"], "submitted"); assert_eq!(second["write_intent_state"], "confirmed"); assert_eq!(env.post_count(), 2);
    assert_eq!(env.count("SELECT COUNT(*) FROM write_intents WHERE state = 'confirmed'"), 1); assert_eq!(env.count("SELECT COUNT(*) FROM write_intents WHERE state = 'failed'"), 0);
}

#[tokio::test]
async fn legacy_upload_failed_intent_is_discarded_and_same_answer_retries() {
    let env = Env::new("legacy-upload-failed"); let profile = env.create_profile("13800000073", 1_760_000_000);
    let answers = answers_for(FINAL_QUIZ);
    push_commit_sequence(&env, WORK_LIST, r#"{"status":3}"#, redirect(302, "https://passport2.chaoxing.com/login?redirect=work"));
    let first = invoke(&env, profile.id, "homework.submit", submit_args(&answers, false, true)).await.unwrap();
    let run_id = first["run_id"].as_str().unwrap().to_string();
    { let run = env.open_store().run(&run_id).unwrap().unwrap(); let mut result: Value = serde_json::from_str(&run.result.expect("failed run 应有结果")).unwrap(); result["verification"]["source"] = json!("artifact:upload_failed");
      rusqlite::Connection::open(&env.db_path).unwrap().execute("UPDATE runs SET result = ?1 WHERE id = ?2", rusqlite::params![result.to_string(), run_id]).unwrap(); }
    env.push_ok(&course_list_html()); env.push_ok(WORK_LIST); env.push_ok(FINAL_QUIZ); env.push_ok(r#"{"status":3}"#); env.push_ok(r#"{"status":true}"#); push_readback_done(&env);
    let second = invoke(&env, profile.id, "homework.submit", submit_args(&answers, false, true)).await.unwrap();
    assert_eq!(second["status"], "submitted"); assert_eq!(env.post_count(), 2);
    assert_eq!(env.count("SELECT COUNT(*) FROM write_intents WHERE state = 'confirmed'"), 1); assert_eq!(env.count("SELECT COUNT(*) FROM write_intents WHERE state = 'failed'"), 0);
}

#[tokio::test]
async fn accepted_submit_requires_read_only_confirmation_before_submitted() {
    let env = Env::new("accepted-unverified"); let profile = env.create_profile("13800000074", 1_760_000_000);
    let answers = answers_for(FINAL_QUIZ);
    push_commit_sequence(&env, &work_list_pending(), r#"{"status":3}"#, ok(r#"{"status":true}"#));
    env.push_ok(&course_list_html()); env.push_ok(&work_list_pending());
    let out = invoke(&env, profile.id, "homework.submit", submit_args(&answers, false, true)).await.unwrap();
    assert_eq!(out["status"], "unknown"); assert_eq!(out["write_intent_state"], "unknown");
    assert_eq!(out["verification"]["state"], "unknown"); assert_eq!(out["verification"]["source"], "platform:submit_unverified");
    assert_eq!(out["next"]["kind"], "command"); assert_eq!(env.post_count(), 1);
    let run_id = out["run_id"].as_str().unwrap().to_string();
    assert_eq!(env.open_store().run(&run_id).unwrap().unwrap().state, RunState::Failed);
    assert_eq!(env.open_store().write_intent(profile.id, out["business_key"].as_str().unwrap()).unwrap().unwrap().state, WriteIntentState::Unknown);
    env.push_ok(&course_list_html()); env.push_ok(&work_list_done());
    let mut ctx = env.context(1_760_000_001);
    let done = resume_submit_run_for_profile(&mut ctx, profile.id, &run_id).await.unwrap();
    assert_eq!(done.status, xxt_core::contract::v2::WriteStatus::AlreadySubmitted);
    assert_eq!(done.write_intent_state, xxt_core::contract::v2::WriteIntentStateView::Confirmed);
    assert_eq!(env.post_count(), 1, "回查确认不得重放 POST"); assert_eq!(env.open_store().run(&run_id).unwrap().unwrap().state, RunState::Done);
}

#[tokio::test]
async fn accepted_submit_readback_failure_stays_unknown_without_replay() {
    let env = Env::new("accepted-readback-error"); let profile = env.create_profile("13800000075", 1_760_000_000);
    let answers = answers_for(FINAL_QUIZ);
    push_commit_sequence(&env, &work_list_pending(), r#"{"status":3}"#, ok(r#"{"status":true}"#));
    env.push(ReplayReply::Response(Response { status: 401, location: None, body: "login required".to_string(), set_cookies: Vec::new() }));
    let out = invoke(&env, profile.id, "homework.submit", submit_args(&answers, false, true)).await.unwrap();
    assert_eq!(out["status"], "unknown"); assert_eq!(out["write_intent_state"], "unknown");
    assert_eq!(out["verification"]["source"], "readonly:unavailable"); assert_eq!(env.post_count(), 1);
}

#[tokio::test]
async fn dry_run_validate_captcha_errors_without_writes_or_challenge() {
    let env = Env::new("preview-validate-captcha"); let profile = env.create_profile("13800000076", 1_760_000_000);
    let answers = answers_for(FINAL_QUIZ);
    env.push_ok(&course_list_html()); env.push_ok(COURSE_PAGE); env.push_ok(WORK_LIST); env.push_ok(FINAL_QUIZ); env.push_ok(r#"{"status":2}"#);
    let err = invoke(&env, profile.id, "homework.submit", submit_args(&answers, true, false)).await.unwrap_err();
    assert_eq!(err.code(), ErrorCode::Captcha); assert_eq!(upload_call_count(&env), 0); assert_eq!(submit_call_count(&env), 0); assert_eq!(env.post_count(), 0);
    assert_eq!(env.count("SELECT COUNT(*) FROM runs"), 0); assert_eq!(env.count("SELECT COUNT(*) FROM write_intents"), 0); assert_eq!(env.count("SELECT COUNT(*) FROM captchas"), 0);
    let calls = env.replay.calls();
    assert!(calls.iter().any(|c| c.url.contains("/work/validate")));
    assert!(calls.iter().all(|c| c.upload.is_none() && !c.url.contains("addStudentWorkNewWeb")));
}

#[tokio::test]
async fn http_source_rejects_filesystem_artifact_without_touching_file() {
    let env = Env::new("artifact-http-reject"); let profile = env.create_profile("13800000081", 1_760_000_000);
    let trap = env._dir.dir.join("trap-not-exists.png");
    let answers = answers_with_artifacts(&artifact_page_html(), vec![artifact(ArtifactKind::Image, trap.to_string_lossy().into_owned(), "trap.png", "image/png", None)]);
    push_preview_until_artifact_page(&env);
    let err = invoke_with_source(&env, profile.id, "homework.submit", submit_args(&answers, true, false), InvocationSource::Http).await.unwrap_err();
    assert_eq!(err.code(), ErrorCode::ValidationFailed);
    assert!(err.to_string().contains("filesystem artifact paths are only allowed for local invocation"), "应因来源拒绝而非读取失败：{err}");
    assert!(!err.to_string().contains(&trap.to_string_lossy().to_string()));
    assert_eq!(env.post_count(), 0); assert_eq!(upload_call_count(&env), 0); assert_eq!(submit_call_count(&env), 0);
}

#[tokio::test]
async fn blob_artifact_dry_run_and_yes_use_profile_cas() {
    let bytes = b"\x89PNG\r\n\x1a\nblob-homework"; let page = artifact_page_html();
    let dry_env = Env::new("artifact-blob-preview"); let dry_profile = dry_env.create_profile("13800000082", 1_760_000_000);
    let (dry_sha, dry_cas_path) = seed_cas_blob(dry_profile.id, bytes);
    let dry_answers = answers_with_artifacts(&page, vec![artifact(ArtifactKind::Image, format!("blob:{}", dry_sha.to_ascii_uppercase()), "blob.png", "image/png", Some(dry_sha.to_ascii_uppercase()))]);
    push_preview_until_artifact_page(&dry_env); dry_env.push_ok(r#"{"status":3}"#);
    let preview = invoke(&dry_env, dry_profile.id, "homework.submit", submit_args(&dry_answers, true, false)).await.unwrap();
    assert_eq!(preview["will_write"], true); assert_eq!(upload_call_count(&dry_env), 0); assert_eq!(submit_call_count(&dry_env), 0);
    assert!(!preview.to_string().contains(&dry_cas_path.to_string_lossy().to_string()));
    let env = Env::new("artifact-blob-submit"); let profile = env.create_profile("13800000083", 1_760_000_000);
    let (sha, cas_path) = seed_cas_blob(profile.id, bytes);
    let answers = answers_with_artifacts(&page, vec![artifact(ArtifactKind::Image, format!("blob:{}", sha.to_ascii_uppercase()), "blob.png", "image/png", Some(sha.to_ascii_uppercase()))]);
    push_artifact_commit(&env); env.push(upload_ok("objblob123")); env.push_ok(r#"{"status":true}"#); push_readback_done(&env);
    let out = invoke(&env, profile.id, "homework.submit", submit_args(&answers, false, true)).await.unwrap();
    assert_eq!(out["status"], "submitted"); assert_eq!(upload_call_count(&env), 1); assert_eq!(submit_call_count(&env), 1);
    let calls = env.replay.calls();
    let upload = calls.iter().find(|c| c.upload.is_some()).and_then(|c| c.upload.as_ref()).expect("应有附件上传");
    assert_eq!(upload.file_path, cas_path); assert_eq!(upload.file_name, "blob.png"); assert_eq!(std::fs::read(&upload.file_path).unwrap(), bytes);
    let submit = calls.iter().find(|c| c.url.contains("addStudentWorkNewWeb")).expect("应提交作业");
    let value = submit.form.iter().find(|(n, _)| n == "answer601").map(|(_, v)| v.as_str()).unwrap();
    assert!(value.contains("objblob123"), "表单应嵌入上传对象：{value}"); assert!(!scan_db_for(&env, cas_path.to_string_lossy().as_ref()));
}

#[tokio::test]
async fn blob_artifact_missing_is_input_missing_and_corrupt_is_invalid() {
    let missing_env = Env::new("artifact-blob-missing"); let missing_profile = missing_env.create_profile("13800000084", 1_760_000_000);
    let missing_answers = answers_with_artifacts(&artifact_page_html(), vec![artifact(ArtifactKind::Image, format!("blob:{}", "1".repeat(64)), "missing.png", "image/png", None)]);
    push_preview_until_artifact_page(&missing_env);
    let err = invoke(&missing_env, missing_profile.id, "homework.submit", submit_args(&missing_answers, true, false)).await.unwrap_err();
    assert_eq!(err.code(), ErrorCode::InputMissing); assert!(!err.to_string().contains(&missing_env._dir.dir.to_string_lossy().to_string()));
    let env = Env::new("artifact-blob-corrupt"); let profile = env.create_profile("13800000085", 1_760_000_000);
    let (sha, cas_path) = seed_cas_blob(profile.id, b"\x89PNG\r\n\x1a\nblob-corrupt"); std::fs::write(&cas_path, b"tampered").unwrap();
    let corrupt_answers = answers_with_artifacts(&artifact_page_html(), vec![artifact(ArtifactKind::Image, format!("blob:{sha}"), "corrupt.png", "image/png", None)]);
    push_preview_until_artifact_page(&env);
    let err = invoke(&env, profile.id, "homework.submit", submit_args(&corrupt_answers, true, false)).await.unwrap_err();
    assert_eq!(err.code(), ErrorCode::ValidationFailed); assert!(err.to_string().contains("artifact blob is corrupt"), "{err}");
    assert!(!err.to_string().contains(&cas_path.to_string_lossy().to_string())); assert_eq!(env.post_count(), 0);
}

#[tokio::test]
async fn blob_artifact_is_isolated_by_profile() {
    let env = Env::new("artifact-blob-profile"); let owner = env.create_profile("13800000084", 1_760_000_000); let other = env.create_profile("13800000086", 1_760_000_000);
    let (sha, _) = seed_cas_blob(owner.id, b"\x89PNG\r\n\x1a\nblob-profile");
    let answers = answers_with_artifacts(&artifact_page_html(), vec![artifact(ArtifactKind::Image, format!("blob:{sha}"), "profile.png", "image/png", None)]);
    push_preview_until_artifact_page(&env);
    let err = invoke(&env, other.id, "homework.submit", submit_args(&answers, true, false)).await.unwrap_err();
    assert_eq!(err.code(), ErrorCode::InputMissing); assert_eq!(env.post_count(), 0);
}

#[tokio::test]
async fn http_dry_run_accepts_unmaterialized_blob_declaration_with_warning() {
    let env = Env::new("artifact-http-preview-declared"); let profile = env.create_profile("13800000087", 1_760_000_000);
    let sha = "a".repeat(64);
    let answers = answers_with_artifacts(&artifact_page_html(), vec![artifact(ArtifactKind::Image, format!("blob:{sha}"), "preview.png", "image/png", Some(sha.to_ascii_uppercase()))]);
    env.push_ok(&course_list_html()); env.push_ok(COURSE_PAGE); env.push_ok(WORK_LIST); env.push_ok(&artifact_page_html()); env.push_ok(r#"{"status":3}"#);
    let preview = invoke_with_source(&env, profile.id, "homework.submit", submit_args(&answers, true, false), InvocationSource::Http).await.unwrap();
    assert_eq!(preview["will_write"], true);
    let warnings = preview["warnings"].as_array().expect("warnings 应为数组");
    assert!(warnings.iter().any(|w| w.as_str().is_some_and(|t| t.contains("附件 blob 仅按声明元数据预览，未核对字节"))), "{preview}");
    for table in ["runs", "write_intents", "captchas"] { assert_eq!(env.count(&format!("SELECT COUNT(*) FROM {table}")), 0); }
    assert_eq!(env.post_count(), 0); assert_eq!(upload_call_count(&env), 0); assert_eq!(submit_call_count(&env), 0);
    assert!(!preview.to_string().contains(&env._dir.dir.to_string_lossy().to_string()));
}

#[tokio::test]
async fn http_preview_rejects_invalid_blob_metadata() {
    let sha = "a".repeat(64);
    let cases = [
        ("artifact-http-preview-no-filename", artifact(ArtifactKind::Image, format!("blob:{sha}"), "preview.png", "image/png", None), "artifact filename is missing"),
        ("artifact-http-preview-sha-mismatch", artifact(ArtifactKind::Image, format!("blob:{sha}"), "preview.png", "image/png", Some("b".repeat(64))), "sha256 does not match file contents"),
        ("artifact-http-preview-kind-conflict", artifact(ArtifactKind::File, format!("blob:{sha}"), "preview.png", "image/png", None), "artifact extension conflicts with file kind"),
    ];
    for (index, (tag, base, expected)) in cases.into_iter().enumerate() {
        let mut art = base; if index == 0 { art.filename = None; }
        let env = Env::new(tag); let profile = env.create_profile("13800000088", 1_760_000_000);
        let answers = answers_with_artifacts(&artifact_page_html(), vec![art]);
        push_preview_until_artifact_page(&env);
        let err = invoke_with_source(&env, profile.id, "homework.submit", submit_args(&answers, true, false), InvocationSource::Http).await.unwrap_err();
        assert_eq!(err.code(), ErrorCode::ValidationFailed, "{tag}: {err}"); assert!(err.to_string().contains(expected), "{tag}: {err}");
        assert_eq!(env.count("SELECT COUNT(*) FROM runs"), 0, "{tag}"); assert_eq!(env.count("SELECT COUNT(*) FROM write_intents"), 0, "{tag}");
        assert_eq!(env.post_count(), 0, "{tag}"); assert_eq!(upload_call_count(&env), 0, "{tag}"); assert_eq!(submit_call_count(&env), 0, "{tag}");
    }
}

#[tokio::test]
async fn http_yes_rejects_missing_or_corrupt_blob_without_writes() {
    let page = artifact_page_html(); let missing_sha = "1".repeat(64);
    let missing_env = Env::new("artifact-http-yes-missing"); let missing_profile = missing_env.create_profile("13800000089", 1_760_000_000);
    let missing_answers = answers_with_artifacts(&page, vec![artifact(ArtifactKind::Image, format!("blob:{missing_sha}"), "missing.png", "image/png", None)]);
    push_preview_until_artifact_page(&missing_env);
    let err = invoke_with_source(&missing_env, missing_profile.id, "homework.submit", submit_args(&missing_answers, false, true), InvocationSource::Http).await.unwrap_err();
    assert_eq!(err.code(), ErrorCode::InputMissing);
    for table in ["runs", "write_intents"] { assert_eq!(missing_env.count(&format!("SELECT COUNT(*) FROM {table}")), 0); }
    assert_eq!(missing_env.post_count(), 0); assert_eq!(upload_call_count(&missing_env), 0); assert_eq!(submit_call_count(&missing_env), 0);
    let env = Env::new("artifact-http-yes-corrupt"); let profile = env.create_profile("13800000090", 1_760_000_000);
    let (sha, cas_path) = seed_cas_blob(profile.id, b"\x89PNG\r\n\x1a\nhttp-corrupt"); std::fs::write(&cas_path, b"tampered").unwrap();
    let corrupt_answers = answers_with_artifacts(&page, vec![artifact(ArtifactKind::Image, format!("blob:{sha}"), "corrupt.png", "image/png", None)]);
    push_preview_until_artifact_page(&env);
    let err = invoke_with_source(&env, profile.id, "homework.submit", submit_args(&corrupt_answers, false, true), InvocationSource::Http).await.unwrap_err();
    assert_eq!(err.code(), ErrorCode::ValidationFailed); assert!(err.to_string().contains("artifact blob is corrupt"), "{err}");
    assert!(!err.to_string().contains(&cas_path.to_string_lossy().to_string()));
    for table in ["runs", "write_intents"] { assert_eq!(env.count(&format!("SELECT COUNT(*) FROM {table}")), 0); }
    assert_eq!(env.post_count(), 0); assert_eq!(upload_call_count(&env), 0); assert_eq!(submit_call_count(&env), 0);
}

#[tokio::test]
async fn agent_source_rejects_local_path_and_unmaterialized_blob() {
    let page = artifact_page_html();
    let local_env = Env::new("artifact-agent-local"); let local_profile = local_env.create_profile("13800000091", 1_760_000_000);
    let trap = local_env._dir.dir.join("agent-trap.png");
    let local_answers = answers_with_artifacts(&page, vec![artifact(ArtifactKind::Image, trap.to_string_lossy().into_owned(), "trap.png", "image/png", None)]);
    push_preview_until_artifact_page(&local_env);
    let err = invoke_with_source(&local_env, local_profile.id, "homework.submit", submit_args(&local_answers, true, false), InvocationSource::Agent).await.unwrap_err();
    assert_eq!(err.code(), ErrorCode::ValidationFailed);
    assert!(err.to_string().contains("filesystem artifact paths are only allowed for local invocation"), "{err}");
    assert!(!err.to_string().contains(&trap.to_string_lossy().to_string()));
    for table in ["runs", "write_intents"] { assert_eq!(local_env.count(&format!("SELECT COUNT(*) FROM {table}")), 0); }
    assert_eq!(local_env.post_count(), 0); assert_eq!(upload_call_count(&local_env), 0); assert_eq!(submit_call_count(&local_env), 0);
    let blob_env = Env::new("artifact-agent-missing-blob"); let blob_profile = blob_env.create_profile("13800000092", 1_760_000_000);
    let blob_answers = answers_with_artifacts(&page, vec![artifact(ArtifactKind::Image, format!("blob:{}", "2".repeat(64)), "missing.png", "image/png", None)]);
    push_preview_until_artifact_page(&blob_env);
    let err = invoke_with_source(&blob_env, blob_profile.id, "homework.submit", submit_args(&blob_answers, true, false), InvocationSource::Agent).await.unwrap_err();
    assert_eq!(err.code(), ErrorCode::InputMissing);
    for table in ["runs", "write_intents"] { assert_eq!(blob_env.count(&format!("SELECT COUNT(*) FROM {table}")), 0); }
    assert_eq!(blob_env.post_count(), 0); assert_eq!(upload_call_count(&blob_env), 0); assert_eq!(submit_call_count(&blob_env), 0);
}
}
