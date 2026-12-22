//! v2 `answer` pack 离线集成测试：两段式 `homework.submit` 的预览、单次写入、
//! 同业务键幂等、unknown 只读回查、挑战不重放、事务回滚与答案/秘密不落库。
//!
//! 全部使用离线 fixture 与 `ReplayTransport`，不访问真实网络。

use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::net::TcpListener;
use std::path::PathBuf;
use std::process;
use std::sync::atomic::{AtomicI64, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};

use serde_json::{json, Value};
use xxt::chaoxing::dowork::parse_dowork;
use xxt::chaoxing::{encode_cookies, Platform, ReplayReply, ReplayTransport};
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
use xxt::kernel::FixedClock;
use xxt::packs;
use xxt::packs::answer::resume_submit_run_for_profile;
use xxt::packs::library::build_question_set;
use xxt::proto::transport::Response;
use xxt::proto::ProtoError;
use xxt_core::contract::v2::{
    Answer, AnswerResponse, AnswerSet, AnswerSetVersion, BlankAnswer, ChoiceAnswer,
    CompositeAnswer, CompositeChildAnswer, FillBlankAnswer, JudgeAnswer, MultiChoiceAnswer,
    QuestionResponse, TextAnswer,
};

const COURSE_PAGE: &str = include_str!("fixtures/pages/mooc1_visit_stucoursemiddle.html");
const WORK_LIST: &str = include_str!("fixtures/pages/mooc1_mooc2_work_list.html");
const FINAL_QUIZ: &str = include_str!("fixtures/pages/biz-final-quiz.html");
const LISTENING: &str = include_str!("fixtures/pages/synthetic-dowork-listening.html");
const ANSWER_TYPES: &str = r#"<!DOCTYPE html>
<html lang="zh">
<head><meta charset="utf-8"><title>合成页：题型与表单编码</title></head>
<body>
<!-- 合成页：覆盖 raw 6 论述、raw 2 多空（有/无 editor 字段）、raw 3 判断、
     raw 0/1 选项 data key 与显示字母不同。仅用于离线测试，不含真实账号数据。 -->
<form id="submitForm" action="/mooc-ans/work/addStudentWorkNewWeb" method="post">
<input type="hidden" id="courseId" name="courseId" value="23456789" />
<input type="hidden" id="classId" name="classId" value="1122334" />
<input type="hidden" id="cpi" name="cpi" value="99" />
<input type="hidden" id="workId" name="workRelationId" value="301" />
<input type="hidden" id="answerId" name="workAnswerId" value="0" />
<input type="hidden" id="userId" value="1" />
<input type="hidden" id="uploadEnc" value="u" />
<input type="hidden" id="uploadTimeStamp" value="1" />
<input type="hidden" id="uploadtype" value="work" />
<input type="hidden" id="enc" value="e" />
<input type="hidden" id="workTimesEnc" name="workTimesEnc" value="" />
<input type="hidden" id="answerwqbid" name="answerwqbid" value="" />
<input type="hidden" id="answertype601" name="answertype601" value="6" />
<input type="hidden" id="answer601" name="answer601" value="" />
<input type="hidden" id="answertype602" name="answertype602" value="2" />
<input type="hidden" id="answer602" name="answer602" value="" />
<input type="hidden" id="answertype603" name="answertype603" value="2" />
<input type="hidden" id="answer603" name="answer603" value="" />
<input type="hidden" id="answertype604" name="answertype604" value="3" />
<input type="hidden" id="answer604" name="answer604" value="" />
<input type="hidden" id="answertype605" name="answertype605" value="0" />
<input type="hidden" id="answer605" name="answer605" value="" />
<input type="hidden" id="answertype606" name="answertype606" value="1" />
<input type="hidden" id="answer606" name="answer606" value="" />
<h2 class="mark_title">合成题型作业</h2>

<div class="questionLi" id="question601" typeName="论述题">
  <h3 class="mark_name"><span class="colorShallow">(论述题)</span><p>论述题题干</p></h3>
</div>

<div class="questionLi" id="question602" typeName="填空题">
  <h3 class="mark_name"><span class="colorShallow">(填空题)</span><p>甲<input type="text" name="answerEditor6021" value="" />乙<input type="text" name="answerEditor6022" value="" />丙</p></h3>
</div>

<div class="questionLi" id="question603" typeName="填空题">
  <h3 class="mark_name"><span class="colorShallow">(填空题)</span><p>甲【1】乙【2】丙</p></h3>
</div>

<div class="questionLi" id="question604" typeName="判断题">
  <h3 class="mark_name"><span class="colorShallow">(判断题)</span><p>判断题</p></h3>
  <div class="answerBg workTextWrap">
    <span class="choice604 num_option" data="true">A</span>
    <div class="answer_p"><p>正确</p></div>
  </div>
  <div class="answerBg workTextWrap">
    <span class="choice604 num_option" data="false">B</span>
    <div class="answer_p"><p>错误</p></div>
  </div>
</div>

<div class="questionLi" id="question605" typeName="单选题">
  <h3 class="mark_name"><span class="colorShallow">(单选题)</span><p>选项 key 与 label 不同</p></h3>
  <div class="answerBg workTextWrap">
    <span class="choice605 num_option" data="K2">A</span>
    <div class="answer_p"><p>第一项</p></div>
  </div>
  <div class="answerBg workTextWrap">
    <span class="choice605 num_option" data="K1">B</span>
    <div class="answer_p"><p>第二项</p></div>
  </div>
</div>

<div class="questionLi" id="question606" typeName="多选题">
  <h3 class="mark_name"><span class="colorShallow">(多选题)</span><p>多选 data key</p></h3>
  <div class="answerBg workTextWrap">
    <span class="choice606 num_option_dx" data="M2">A</span>
    <div class="answer_p"><p>红</p></div>
  </div>
  <div class="answerBg workTextWrap">
    <span class="choice606 num_option_dx" data="M1">B</span>
    <div class="answer_p"><p>蓝</p></div>
  </div>
</div>

</form>
</body>
</html>"#;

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
            "xxt-answer-pack-test-{}-{}-{}",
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
        Self::with_config(tag, Config::default())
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
    }

    fn create_profile(&self, phone: &str, now: i64) -> Profile {
        let mut store = self.open_store();
        let mut map = BTreeMap::new();
        map.insert("_uid".to_string(), "uid-answer".to_string());
        map.insert("uf".to_string(), "token-answer".to_string());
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
                    uid: String::new(),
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

    fn post_count(&self) -> usize {
        self.replay
            .calls()
            .iter()
            .filter(|call| matches!(call.method, xxt::proto::transport::Method::Post))
            .count()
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

async fn invoke(
    env: &Env,
    profile_id: i64,
    command: &str,
    args: Value,
) -> Result<Value, KernelError> {
    let mut ctx = env.context(1_760_000_000);
    let request =
        CommandRequest::new(command, args, InvocationSource::Local).with_profile(profile_id);
    let dispatcher = Dispatcher::new(Registry::builtin_with(packs::commands()).unwrap());
    dispatcher.invoke(&mut ctx, request).await
}

fn course_list_html() -> String {
    r#"<!doctype html><html><body>
<div class="course-card">
<a href="https://mooc1.chaoxing.com/visit/stucoursemiddle?courseid=23456789&clazzid=1122334&cpi=99">课程入口</a>
<span class="course-name" title="数据结构"></span>
<p class="line2 color3" title="张老师"></p>
</div></body></html>"#
        .to_string()
}

fn work_list_pending() -> String {
    WORK_LIST
        .replace("待批阅", "未交")
        .replace("已完成", "未交")
}

fn work_list_done() -> String {
    WORK_LIST
        .replace("待批阅", "已完成")
        .replace("未交", "已完成")
}

fn answers_for(html: &str) -> AnswerSet {
    let page = parse_dowork(html).unwrap();
    let question_set = build_question_set(Some(&page)).unwrap();
    let answers = question_set
        .questions
        .iter()
        .map(|question| {
            let response = match &question.response {
                QuestionResponse::Choice { options } => AnswerResponse::Choice(ChoiceAnswer {
                    option_keys: vec![options[0].key.clone()],
                }),
                QuestionResponse::MultiChoice { options } => {
                    AnswerResponse::MultiChoice(MultiChoiceAnswer {
                        option_keys: vec![options[0].key.clone()],
                    })
                }
                QuestionResponse::FillBlank { blanks } => {
                    AnswerResponse::FillBlank(FillBlankAnswer {
                        blanks: blanks
                            .iter()
                            .enumerate()
                            .map(|(position, blank)| BlankAnswer {
                                index: blank.index,
                                text: format!("填空{position}"),
                            })
                            .collect(),
                    })
                }
                QuestionResponse::Judge {} => AnswerResponse::Judge(JudgeAnswer { value: true }),
                QuestionResponse::Text { .. } => AnswerResponse::Text(TextAnswer {
                    text: "SECRET_ANSWER_TOKEN_9f3a".to_string(),
                }),
                QuestionResponse::Unsupported { .. } => panic!("fixture 不应含 unsupported 题"),
                QuestionResponse::Composite {} => {
                    panic!("answers_for 旧 fixture 不含组合题，组合题用例单独构造答案")
                }
            };
            Answer {
                qid: question.qid.clone(),
                response,
            }
        })
        .collect();
    AnswerSet {
        schema_version: AnswerSetVersion,
        answers,
    }
}

fn submit_args(answers: &AnswerSet, dry_run: bool, yes: bool) -> Value {
    json!({
        "course": "数据结构",
        "n": 1,
        "answers": serde_json::to_value(answers).unwrap(),
        "dry_run": dry_run,
        "yes": yes,
    })
}

fn push_preview_sequence(env: &Env) {
    env.push_ok(&course_list_html());
    env.push_ok(COURSE_PAGE);
    env.push_ok(WORK_LIST);
    env.push_ok(FINAL_QUIZ);
}

fn push_commit_sequence(env: &Env, list: &str, validate: &str, submit: ReplayReply) {
    env.push_ok(&course_list_html());
    env.push_ok(COURSE_PAGE);
    env.push_ok(list);
    env.push_ok(FINAL_QUIZ);
    env.push_ok(validate);
    env.push(submit);
}

fn scan_db_for(env: &Env, needle: &str) -> bool {
    let conn = rusqlite::Connection::open(&env.db_path).unwrap();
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

#[tokio::test]
async fn preview_does_not_write_or_create_state() {
    let env = Env::new("preview");
    let profile = env.create_profile("13800000001", 1_760_000_000);
    let answers = answers_for(FINAL_QUIZ);
    push_preview_sequence(&env);

    let out = invoke(
        &env,
        profile.id,
        "homework.submit",
        submit_args(&answers, true, false),
    )
    .await
    .unwrap();

    assert_eq!(out["schema_version"], "xxt.write-preview/v1");
    assert_eq!(out["command"], "homework.submit");
    assert_eq!(out["will_write"], true);
    assert_eq!(out["already_confirmed"], false);
    assert_eq!(out["questions"].as_array().unwrap().len(), 20);
    assert_eq!(out["request"]["mode"], "submit");
    assert!(!out["request"]["endpoint_path"]
        .as_str()
        .unwrap()
        .contains('?'));
    assert_eq!(env.post_count(), 0);
    assert_eq!(env.count("SELECT COUNT(*) FROM runs"), 0);
    assert_eq!(env.count("SELECT COUNT(*) FROM write_intents"), 0);
    assert_eq!(env.count("SELECT COUNT(*) FROM captchas"), 0);
}

#[tokio::test]
async fn preview_rejects_unsupported_question_before_writing() {
    let env = Env::new("unsupported");
    let profile = env.create_profile("13800000002", 1_760_000_000);
    let html = r#"<!doctype html><html><body>
<h2 class="mark_title">含不支持题型</h2>
<form action="/mooc-ans/work/addStudentWorkNewWeb" method="post" id="submitForm" name="submitForm">
<input type="hidden" id="courseId" name="courseId" value="23456789" />
<input type="hidden" id="classId" name="classId" value="1122334" />
<input type="hidden" id="cpi" name="cpi" value="99" />
<input type="hidden" id="workId" name="workRelationId" value="201" />
<input type="hidden" id="answerId" name="workAnswerId" value="0" />
<input type="hidden" id="userId" value="1" />
<input type="hidden" id="uploadEnc" value="u" />
<input type="hidden" id="uploadTimeStamp" value="1" />
<input type="hidden" id="uploadtype" value="work" />
<input type="hidden" id="enc" value="e" />
<input type="hidden" id="workTimesEnc" name="workTimesEnc" value="" />
<input type="hidden" id="answerwqbid" name="answerwqbid" value="" />
<input type="hidden" id="answertype777" name="answertype777" value="17" />
<div class="questionLi" id="question777" typeName="编程题">
<h3 class="mark_name"><p>不支持题型</p></h3>
</div>
</form></body></html>"#;
    env.push_ok(&course_list_html());
    env.push_ok(COURSE_PAGE);
    env.push_ok(WORK_LIST);
    env.push_ok(html);

    let args = json!({
        "course": "数据结构",
        "n": 1,
        "answers": {"schema_version": "xxt.answer-set/v1", "answers": []},
        "dry_run": true
    });
    let err = invoke(&env, profile.id, "homework.submit", args)
        .await
        .unwrap_err();
    assert_eq!(err.code(), xxt_core::contract::v2::ErrorCode::Unsupported);
    assert_eq!(env.post_count(), 0);
    assert_eq!(env.count("SELECT COUNT(*) FROM runs"), 0);
    assert_eq!(env.count("SELECT COUNT(*) FROM write_intents"), 0);
}

#[tokio::test]
async fn preview_rejects_invalid_option_key_without_echoing_answers() {
    let env = Env::new("invalid");
    let profile = env.create_profile("13800000003", 1_760_000_000);
    let mut answers = answers_for(FINAL_QUIZ);
    if let AnswerResponse::Choice(choice) = &mut answers.answers[0].response {
        choice.option_keys = vec!["ZZZ_SECRET_KEY".to_string()];
    }
    push_preview_sequence(&env);
    let err = invoke(
        &env,
        profile.id,
        "homework.submit",
        submit_args(&answers, false, false),
    )
    .await
    .unwrap_err();
    assert_eq!(
        err.code(),
        xxt_core::contract::v2::ErrorCode::ValidationFailed
    );
    let message = err.to_string();
    assert!(
        !message.contains("ZZZ_SECRET_KEY"),
        "错误不能回显答案：{message}"
    );
    assert_eq!(env.post_count(), 0);
}

#[tokio::test]
async fn commit_yes_posts_once_then_same_business_key_returns_original() {
    let env = Env::new("commit");
    let profile = env.create_profile("13800000004", 1_760_000_000);
    let answers = answers_for(FINAL_QUIZ);
    push_commit_sequence(&env, WORK_LIST, r#"{"status":3}"#, ok(r#"{"status":true}"#));

    let first = invoke(
        &env,
        profile.id,
        "homework.submit",
        submit_args(&answers, false, true),
    )
    .await
    .unwrap();
    assert_eq!(first["schema_version"], "xxt.write-result/v1");
    assert_eq!(first["status"], "submitted");
    assert_eq!(first["write_intent_state"], "confirmed");
    assert_eq!(first["verification"]["state"], "submitted");
    assert_eq!(env.post_count(), 1);
    assert_eq!(
        env.count("SELECT COUNT(*) FROM write_intents WHERE state = 'confirmed'"),
        1
    );
    assert_eq!(
        env.count("SELECT COUNT(*) FROM runs WHERE state = 'done'"),
        1
    );
    assert!(first["events_cursor"].as_i64().unwrap() > 0);

    let calls = env.replay.calls();
    let post = calls
        .iter()
        .find(|call| matches!(call.method, xxt::proto::transport::Method::Post))
        .unwrap();
    assert!(post.url.contains("addStudentWorkNewWeb"));
    assert!(post.form.iter().any(|(name, _)| name == "answer406606705"));

    // 同业务键再次提交：只读课程列表即命中已 confirmed 的写意图，不再发送 POST，返回原结果。
    env.push_ok(&course_list_html());
    let second = invoke(
        &env,
        profile.id,
        "homework.submit",
        submit_args(&answers, false, true),
    )
    .await
    .unwrap();
    assert_eq!(second, first);
    assert_eq!(env.post_count(), 1);

    // 同业务键跨 run：即使把旧 run 留在失败态，新调用仍命中 confirmed 写意图并返回原结果。
    {
        let conn = rusqlite::Connection::open(&env.db_path).unwrap();
        conn.execute("UPDATE runs SET state = 'failed' WHERE state = 'done'", [])
            .unwrap();
    }
    env.push_ok(&course_list_html());
    let third = invoke(
        &env,
        profile.id,
        "homework.submit",
        submit_args(&answers, false, true),
    )
    .await
    .unwrap();
    assert_eq!(third, first);
    assert_eq!(env.post_count(), 1);
    assert_eq!(env.count("SELECT COUNT(*) FROM runs"), 1);
}

#[tokio::test]
async fn unknown_submit_only_reconciles_readonly_and_never_reposts() {
    let env = Env::new("unknown");
    let profile = env.create_profile("13800000005", 1_760_000_000);
    let answers = answers_for(FINAL_QUIZ);
    let pending = work_list_pending();
    push_commit_sequence(
        &env,
        &pending,
        r#"{"status":3}"#,
        ReplayReply::Error(ProtoError::Transport("connection reset".to_string())),
    );

    let first = invoke(
        &env,
        profile.id,
        "homework.submit",
        submit_args(&answers, false, true),
    )
    .await
    .unwrap();
    assert_eq!(first["status"], "unknown");
    assert_eq!(first["write_intent_state"], "unknown");
    assert_eq!(first["verification"]["state"], "unknown");
    assert_eq!(first["next"]["kind"], "command");
    assert_eq!(env.post_count(), 1);
    let run_id = first["run_id"].as_str().unwrap().to_string();
    assert_eq!(
        env.open_store().run(&run_id).unwrap().unwrap().state,
        RunState::Failed
    );
    assert_eq!(
        env.open_store()
            .write_intent(profile.id, first["business_key"].as_str().unwrap())
            .unwrap()
            .unwrap()
            .state,
        WriteIntentState::Unknown
    );

    // 回查时平台仍显示未交：保持 unknown，不发 POST。
    env.push_ok(&course_list_html());
    env.push_ok(&pending);
    let mut ctx = env.context(1_760_000_001);
    let still = resume_submit_run_for_profile(&mut ctx, profile.id, &run_id)
        .await
        .unwrap();
    assert_eq!(still.status, xxt_core::contract::v2::WriteStatus::Unknown);
    assert_eq!(
        still.write_intent_state,
        xxt_core::contract::v2::WriteIntentStateView::Unknown
    );
    assert_eq!(env.post_count(), 1);

    // 回查时平台显示已完成：只读确认写意图并结束 run，不发 POST。
    env.push_ok(&course_list_html());
    env.push_ok(&work_list_done());
    let mut ctx = env.context(1_760_000_002);
    let done = resume_submit_run_for_profile(&mut ctx, profile.id, &run_id)
        .await
        .unwrap();
    assert_eq!(
        done.status,
        xxt_core::contract::v2::WriteStatus::AlreadySubmitted
    );
    assert_eq!(
        done.write_intent_state,
        xxt_core::contract::v2::WriteIntentStateView::Confirmed
    );
    assert_eq!(
        done.verification.state,
        xxt_core::contract::v2::WriteVerificationState::Submitted
    );
    assert_eq!(env.post_count(), 1);
    assert_eq!(
        env.open_store().run(&run_id).unwrap().unwrap().state,
        RunState::Done
    );
    let calls_before = env.replay.calls().len();

    // 再次 resume：confirmed 直接返回存储结果，不访问网络也不需要平台响应。
    let mut ctx = env.context(1_760_000_003);
    let again = resume_submit_run_for_profile(&mut ctx, profile.id, &run_id)
        .await
        .unwrap();
    assert_eq!(again, done);
    assert_eq!(env.replay.calls().len(), calls_before);
    assert_eq!(env.post_count(), 1);
}

#[tokio::test]
async fn challenge_handoff_marks_run_failed_without_posting() {
    let env = Env::new("challenge");
    let profile = env.create_profile("13800000006", 1_760_000_000);
    let answers = answers_for(FINAL_QUIZ);
    push_commit_sequence(&env, WORK_LIST, r#"{"status":2}"#, ok("unused"));

    let out = invoke(
        &env,
        profile.id,
        "homework.submit",
        submit_args(&answers, false, true),
    )
    .await
    .unwrap();
    assert_eq!(out["status"], "challenge_required");
    assert_eq!(out["verification"]["state"], "pending");
    assert_eq!(out["next"]["kind"], "command");
    assert_eq!(out["next"]["command"][0], "homework");
    let run_id = out["run_id"].as_str().unwrap();
    assert_eq!(out["challenge"]["kind"], "image");
    assert!(out["challenge"]["id"]
        .as_str()
        .is_some_and(|id| !id.is_empty()));
    assert_eq!(
        out["challenge"]["payload"]["context"]["workRelationId"],
        "58999232"
    );
    assert_eq!(env.post_count(), 0);
    assert_eq!(
        env.open_store().run(run_id).unwrap().unwrap().state,
        RunState::Failed
    );
    assert_eq!(
        env.count(&format!(
            "SELECT COUNT(*) FROM captchas WHERE run_id = '{run_id}' AND purpose = 'platform' AND state = 'pending'"
        )),
        1
    );
    assert_eq!(env.count("SELECT COUNT(*) FROM write_intents"), 0);
    let store = env.open_store();
    let events = store.events_after(profile.id, 0, None, 100).unwrap();
    let types: Vec<String> = events
        .iter()
        .map(|event| event.event_type.clone())
        .collect();
    assert!(types.contains(&"challenge.pending".to_string()));
    assert!(types.contains(&"run.failed".to_string()));
}

#[tokio::test]
async fn intent_insert_failure_rolls_back_created_run_and_never_posts() {
    let env = Env::new("tx");
    let profile = env.create_profile("13800000007", 1_760_000_000);
    let answers = answers_for(FINAL_QUIZ);
    push_commit_sequence(&env, WORK_LIST, r#"{"status":3}"#, ok(r#"{"status":true}"#));
    {
        let conn = rusqlite::Connection::open(&env.db_path).unwrap();
        conn.execute(
            "CREATE TRIGGER fail_intent BEFORE INSERT ON write_intents BEGIN SELECT RAISE(ABORT, 'boom'); END;",
            [],
        )
        .unwrap();
    }
    let err = invoke(
        &env,
        profile.id,
        "homework.submit",
        submit_args(&answers, false, true),
    )
    .await
    .unwrap_err();
    assert!(matches!(
        err.code(),
        xxt_core::contract::v2::ErrorCode::Internal | xxt_core::contract::v2::ErrorCode::Conflict
    ));
    assert_eq!(env.count("SELECT COUNT(*) FROM runs"), 0);
    assert_eq!(env.count("SELECT COUNT(*) FROM write_intents"), 0);
    assert_eq!(env.post_count(), 0);
}

#[tokio::test]
async fn secret_answer_never_enters_db_events_or_errors() {
    let env = Env::new("secret");
    let profile = env.create_profile("13800000008", 1_760_000_000);
    let html = r#"<!doctype html><html><body>
<h2 class="mark_title">简答作业</h2>
<form action="/mooc-ans/work/addStudentWorkNewWeb?token=FORM_SECRET_TOKEN" method="post" id="submitForm" name="submitForm">
<input type="hidden" id="courseId" name="courseId" value="23456789" />
<input type="hidden" id="classId" name="classId" value="1122334" />
<input type="hidden" id="cpi" name="cpi" value="99" />
<input type="hidden" id="workId" name="workRelationId" value="201" />
<input type="hidden" id="answerId" name="workAnswerId" value="0" />
<input type="hidden" id="userId" value="1" />
<input type="hidden" id="uploadEnc" value="UPLOAD_SECRET" />
<input type="hidden" id="uploadTimeStamp" value="1796009290504" />
<input type="hidden" id="uploadtype" value="work" />
<input type="hidden" id="enc" value="PAGE_SECRET" />
<input type="hidden" id="workTimesEnc" name="workTimesEnc" value="" />
<input type="hidden" id="answerwqbid" name="answerwqbid" value="" />
<input type="hidden" id="answertype777" name="answertype777" value="4" />
<input type="hidden" id="answer777" name="answer777" value="" />
<div class="questionLi" id="question777" typeName="简答题">
<h3 class="mark_name"><p>请简述测试流程</p></h3>
<textarea id="answerEditor7771" name="answerEditor7771"></textarea>
</div>
</form></body></html>"#;
    let answers = answers_for(html);
    env.push_ok(&course_list_html());
    env.push_ok(COURSE_PAGE);
    env.push_ok(WORK_LIST);
    env.push_ok(html);
    let preview = invoke(
        &env,
        profile.id,
        "homework.submit",
        submit_args(&answers, true, false),
    )
    .await
    .unwrap();
    assert_eq!(preview["schema_version"], "xxt.write-preview/v1");
    let preview_text = serde_json::to_string(&preview).unwrap();
    assert!(!preview_text.contains("SECRET_ANSWER_TOKEN_9f3a"));
    assert!(!preview_text.contains("FORM_SECRET_TOKEN"));
    assert!(!preview_text.contains("UPLOAD_SECRET"));
    assert!(!preview_text.contains("PAGE_SECRET"));
    assert!(!scan_db_for(&env, "SECRET_ANSWER_TOKEN_9f3a"));
    assert!(!scan_db_for(&env, "FORM_SECRET_TOKEN"));

    env.push_ok(&course_list_html());
    env.push_ok(WORK_LIST);
    env.push_ok(html);
    env.push_ok(r#"{"status":3}"#);
    env.push(ok(r#"{"status":true}"#));
    let result = invoke(
        &env,
        profile.id,
        "homework.submit",
        submit_args(&answers, false, true),
    )
    .await
    .unwrap();
    assert_eq!(result["status"], "submitted");
    let result_text = serde_json::to_string(&result).unwrap();
    assert!(!result_text.contains("SECRET_ANSWER_TOKEN_9f3a"));
    assert!(!result_text.contains("FORM_SECRET_TOKEN"));
    assert!(!scan_db_for(&env, "SECRET_ANSWER_TOKEN_9f3a"));
    assert!(!scan_db_for(&env, "FORM_SECRET_TOKEN"));
    assert!(!scan_db_for(&env, "UPLOAD_SECRET"));
    assert!(!scan_db_for(&env, "PAGE_SECRET"));
    assert_eq!(env.post_count(), 1);
}

fn http_solver_once(answer: &str) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let answer = answer.to_string();
    std::thread::spawn(move || {
        for stream in listener.incoming().take(1) {
            let mut stream = stream.unwrap();
            let mut buf = Vec::new();
            let mut chunk = [0u8; 1024];
            let header_end;
            loop {
                let n = stream.read(&mut chunk).unwrap();
                if n == 0 {
                    return;
                }
                buf.extend_from_slice(&chunk[..n]);
                if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                    header_end = pos + 4;
                    break;
                }
            }
            let headers = String::from_utf8_lossy(&buf[..header_end]).to_string();
            let length = headers
                .lines()
                .find_map(|line| {
                    let (name, value) = line.split_once(':')?;
                    if name.eq_ignore_ascii_case("content-length") {
                        value.trim().parse::<usize>().ok()
                    } else {
                        None
                    }
                })
                .unwrap_or(0);
            while buf.len() < header_end + length {
                let n = stream.read(&mut chunk).unwrap();
                if n == 0 {
                    break;
                }
                buf.extend_from_slice(&chunk[..n]);
            }
            let body: Value =
                serde_json::from_slice(&buf[header_end..header_end + length]).unwrap();
            let response = json!({
                "schema_version": "xxt.solver-answer/v1",
                "challenge_id": body["challenge_id"].as_str().unwrap(),
                "answer": answer,
            });
            let payload = serde_json::to_string(&response).unwrap();
            write!(
                stream,
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                payload.len(),
                payload
            )
            .unwrap();
        }
    });
    format!("http://{addr}/solve")
}

#[tokio::test]
async fn in_call_solver_replans_verifies_and_posts_once_with_new_enc() {
    let url = http_solver_once("1234");
    let mut config = Config::default();
    config.solver.chain = vec!["http:test".to_string()];
    let mut http = BTreeMap::new();
    http.insert(
        "test".to_string(),
        xxt::kernel::config::HttpSolverConfig {
            url,
            timeout_ms: 5_000,
            secret_file: None,
            secret_env: None,
        },
    );
    config.solver.http = http;
    let env = Env::with_config("in-call-solver", config);
    let profile = env.create_profile("13800000009", 1_760_000_000);
    let answers = answers_for(FINAL_QUIZ);
    env.push_ok(&course_list_html());
    env.push_ok(COURSE_PAGE);
    env.push_ok(WORK_LIST);
    env.push_ok(FINAL_QUIZ);
    env.push_ok(r#"{"status":2}"#);
    env.push_ok(r#"{"status":true,"enc":"NEW_ENC","msg":"ok"}"#);
    env.push_ok(FINAL_QUIZ);
    env.push_ok(r#"{"status":3}"#);
    env.push_ok(r#"{"status":true}"#);

    let out = invoke(
        &env,
        profile.id,
        "homework.submit",
        submit_args(&answers, false, true),
    )
    .await
    .unwrap();
    assert_eq!(out["status"], "submitted");
    assert_eq!(out["write_intent_state"], "confirmed");
    assert_eq!(env.post_count(), 1);
    let calls = env.replay.calls();
    let verify_calls: Vec<_> = calls
        .iter()
        .filter(|call| call.url.contains("/work/verify/code"))
        .collect();
    assert_eq!(verify_calls.len(), 1);
    assert!(verify_calls[0]
        .query
        .iter()
        .any(|(key, value)| key == "inputCode" && value == "1234"));
    let post = calls
        .iter()
        .find(|call| matches!(call.method, xxt::proto::transport::Method::Post))
        .unwrap();
    assert!(post
        .form
        .iter()
        .any(|(name, value)| name == "workTimesEnc" && value == "NEW_ENC"));
    assert_eq!(
        env.count("SELECT COUNT(*) FROM captchas WHERE state = 'consumed'"),
        1
    );
    assert_eq!(
        env.count("SELECT COUNT(*) FROM write_intents WHERE state = 'confirmed'"),
        1
    );
    assert_eq!(
        env.count("SELECT COUNT(*) FROM runs WHERE state = 'done'"),
        1
    );
    assert!(!scan_db_for(&env, "1234"), "验证码答案不应落库");
}

fn listening_answers() -> AnswerSet {
    let mut children = BTreeMap::new();
    children.insert(
        "11111111-1111-4111-8111-111111111111".to_string(),
        CompositeChildAnswer::Choice("A".to_string()),
    );
    children.insert(
        "22222222-2222-4222-8222-222222222222".to_string(),
        CompositeChildAnswer::MultiChoice(vec!["B".to_string(), "A".to_string()]),
    );
    AnswerSet {
        schema_version: AnswerSetVersion,
        answers: vec![
            Answer {
                qid: "99".to_string(),
                response: AnswerResponse::Composite(CompositeAnswer { answers: children }),
            },
            Answer {
                qid: "100".to_string(),
                response: AnswerResponse::Choice(ChoiceAnswer {
                    option_keys: vec!["A".to_string()],
                }),
            },
        ],
    }
}

fn post_form(env: &Env) -> Vec<(String, String)> {
    env.replay
        .calls()
        .into_iter()
        .find(|call| matches!(call.method, xxt::proto::transport::Method::Post))
        .expect("应发出一次提交 POST")
        .form
}

#[tokio::test]
async fn type_19_preview_and_commit_share_encoding_and_form_fields() {
    let env = Env::new("composite-preview-commit");
    let profile = env.create_profile("13800000009", 1_760_000_000);
    let answers = listening_answers();
    let encoded = r#"[{"11111111-1111-4111-8111-111111111111":{"type":0,"answer":"A"},"22222222-2222-4222-8222-222222222222":{"type":1,"answer":"AB"}}]"#;

    env.push_ok(&course_list_html());
    env.push_ok(COURSE_PAGE);
    env.push_ok(WORK_LIST);
    env.push_ok(LISTENING);
    let preview = invoke(
        &env,
        profile.id,
        "homework.submit",
        submit_args(&answers, true, false),
    )
    .await
    .unwrap();
    assert_eq!(preview["schema_version"], "xxt.write-preview/v1");
    assert_eq!(preview["questions"][0]["qid"], "99");
    assert_eq!(preview["questions"][0]["kind"], "composite");
    assert_eq!(preview["questions"][0]["fields"], json!(["answer99"]));
    assert_eq!(preview["questions"][1]["qid"], "100");
    assert_eq!(preview["questions"][1]["kind"], "choice");
    assert_eq!(preview["questions"][1]["fields"], json!(["answer100"]));
    let preview_text = serde_json::to_string(&preview).unwrap();
    assert!(
        !preview_text.contains(encoded),
        "预览不得回显答案编码：{preview_text}"
    );
    assert_eq!(env.post_count(), 0);

    env.push_ok(&course_list_html());
    env.push_ok(WORK_LIST);
    env.push_ok(LISTENING);
    env.push_ok(r#"{"status":3}"#);
    env.push(ok(r#"{"status":true}"#));
    let result = invoke(
        &env,
        profile.id,
        "homework.submit",
        submit_args(&answers, false, true),
    )
    .await
    .unwrap();
    assert_eq!(result["schema_version"], "xxt.write-result/v1");
    assert_eq!(result["status"], "submitted");
    assert_eq!(preview["business_key"], result["business_key"]);
    assert_eq!(preview["answer_set_digest"], result["answer_set_digest"]);
    assert_eq!(preview["request"], result["request"]);

    let form = post_form(&env);
    let value_of = |name: &str| {
        form.iter()
            .find(|(field, _)| field == name)
            .map(|(_, value)| value.as_str())
            .unwrap_or_else(|| panic!("表单缺少字段 {name}"))
    };
    assert_eq!(value_of("answer99"), encoded);
    assert_eq!(value_of("answertype99"), "19");
    assert_eq!(value_of("answer100"), "A");
    assert_eq!(value_of("answertype100"), "0");
}

#[tokio::test]
async fn type_19_encode_mixed_children_in_page_order_with_escaped_qids() {
    let env = Env::new("composite-mixed-order");
    let profile = env.create_profile("13800000010", 1_760_000_000);
    let html = r#"<!doctype html><html><body>
<form id="submitForm" action="/mooc-ans/work/addStudentWorkNewWeb" method="post">
<input type="hidden" id="courseId" name="courseId" value="23456789" />
<input type="hidden" id="classId" name="classId" value="1122334" />
<input type="hidden" id="cpi" name="cpi" value="99" />
<input type="hidden" id="workId" name="workRelationId" value="201" />
<input type="hidden" id="answerId" name="workAnswerId" value="0" />
<input type="hidden" id="userId" value="1" />
<input type="hidden" id="uploadEnc" value="u" />
<input type="hidden" id="uploadTimeStamp" value="1" />
<input type="hidden" id="uploadtype" value="work" />
<input type="hidden" id="enc" value="e" />
<input type="hidden" id="workTimesEnc" name="workTimesEnc" value="" />
<input type="hidden" id="answerwqbid" name="answerwqbid" value="" />
<input type="hidden" id="answertype88" name="answertype88" value="19" />
<input type="hidden" id="answer88" name="answer88" value="" />
<input type="hidden" id="answertype89" name="answertype89" value="0" />
<input type="hidden" id="answer89" name="answer89" value="" />
<h2 class="mark_title">合成页：混合子题与特殊字符 qid</h2>
<div class="questionLi" id="question88" typeName="听力题">
<h3 class="mark_name"><p>Parent stem</p></h3>
<div class="reading_answer" itemid='c"1\z' qtype="0">
<div class="reader_answer_tit">One</div>
<div class="answer"><span class="num_option" data="K1">A</span><div class="answer_p"><p>first</p></div></div>
<div class="answer"><span class="num_option" data="K2">B</span><div class="answer_p"><p>second</p></div></div>
</div>
<div class="reading_answer" itemid="c&lt;2&gt;" qtype="1">
<div class="reader_answer_tit">Two</div>
<ul class="mark_letter"><li>A. <p>red</p></li><li>B. <p>blue</p></li></ul>
</div>
<div class="reading_answer" itemid="c3" qtype="3">
<div class="reader_answer_tit">Three</div>
<div class="answer"><span class="num_option" data="T">A</span><div class="answer_p"><p>true</p></div></div>
<div class="answer"><span class="num_option" data="F">B</span><div class="answer_p"><p>false</p></div></div>
</div>
</div>
<div class="questionLi" id="question89" typeName="单选题">
<h3 class="mark_name"><p>Separate</p></h3>
<ul class="mark_letter"><li>A. <p>only</p></li></ul>
</div>
</form></body></html>"#;

    let mut children = BTreeMap::new();
    children.insert(
        "c\"1\\z".to_string(),
        CompositeChildAnswer::Choice("K2".to_string()),
    );
    children.insert(
        "c<2>".to_string(),
        CompositeChildAnswer::MultiChoice(vec!["B".to_string(), "A".to_string()]),
    );
    children.insert("c3".to_string(), CompositeChildAnswer::Judge(false));
    let answers = AnswerSet {
        schema_version: AnswerSetVersion,
        answers: vec![
            Answer {
                qid: "88".to_string(),
                response: AnswerResponse::Composite(CompositeAnswer { answers: children }),
            },
            Answer {
                qid: "89".to_string(),
                response: AnswerResponse::Choice(ChoiceAnswer {
                    option_keys: vec!["A".to_string()],
                }),
            },
        ],
    };

    env.push_ok(&course_list_html());
    env.push_ok(COURSE_PAGE);
    env.push_ok(WORK_LIST);
    env.push_ok(html);
    env.push_ok(r#"{"status":3}"#);
    env.push(ok(r#"{"status":true}"#));
    let result = invoke(
        &env,
        profile.id,
        "homework.submit",
        submit_args(&answers, false, true),
    )
    .await
    .unwrap();
    assert_eq!(result["status"], "submitted");

    let form = post_form(&env);
    let value_of = |name: &str| {
        form.iter()
            .find(|(field, _)| field == name)
            .map(|(_, value)| value.as_str())
            .unwrap_or_else(|| panic!("表单缺少字段 {name}"))
    };
    let expected = r#"[{"c\"1\\z":{"type":0,"answer":"K2"},"c<2>":{"type":1,"answer":"AB"},"c3":{"type":3,"answer":false}}]"#;
    assert_eq!(value_of("answer88"), expected);
    assert_eq!(value_of("answertype88"), "19");
    let parsed: Value = serde_json::from_str(value_of("answer88")).expect("答案应是合法 JSON");
    assert!(parsed[0].get("c\"1\\z").is_some());
    assert!(parsed[0].get("c<2>").is_some());
    assert_eq!(parsed[0]["c\"1\\z"]["answer"], "K2");
    assert_eq!(parsed[0]["c3"]["answer"], false);
    assert_eq!(value_of("answer89"), "A");
}

#[tokio::test]
async fn form_encodes_essay_html_blanks_judge_and_option_keys() {
    let env = Env::new("answer-types-form");
    let profile = env.create_profile("13800000011", 1_760_000_000);
    let answers = AnswerSet {
        schema_version: AnswerSetVersion,
        answers: vec![
            Answer {
                qid: "601".to_string(),
                response: AnswerResponse::Text(TextAnswer {
                    text: "第一行 & < 3\n\n第二行 \"引号\"".to_string(),
                }),
            },
            Answer {
                qid: "602".to_string(),
                response: AnswerResponse::FillBlank(FillBlankAnswer {
                    blanks: vec![
                        BlankAnswer {
                            index: 1,
                            text: "main".to_string(),
                        },
                        BlankAnswer {
                            index: 2,
                            text: "argv".to_string(),
                        },
                    ],
                }),
            },
            Answer {
                qid: "603".to_string(),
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
                qid: "604".to_string(),
                response: AnswerResponse::Judge(JudgeAnswer { value: false }),
            },
            Answer {
                qid: "605".to_string(),
                response: AnswerResponse::Choice(ChoiceAnswer {
                    option_keys: vec!["K2".to_string()],
                }),
            },
            Answer {
                qid: "606".to_string(),
                response: AnswerResponse::MultiChoice(MultiChoiceAnswer {
                    option_keys: vec!["M2".to_string(), "M1".to_string()],
                }),
            },
        ],
    };

    env.push_ok(&course_list_html());
    env.push_ok(COURSE_PAGE);
    env.push_ok(WORK_LIST);
    env.push_ok(ANSWER_TYPES);
    env.push_ok(r#"{"status":3}"#);
    env.push(ok(r#"{"status":true}"#));
    let result = invoke(
        &env,
        profile.id,
        "homework.submit",
        submit_args(&answers, false, true),
    )
    .await
    .unwrap();
    assert_eq!(result["status"], "submitted");

    let form = post_form(&env);
    let value_of = |name: &str| {
        form.iter()
            .find(|(field, _)| field == name)
            .map(|(_, value)| value.as_str())
            .unwrap_or_else(|| panic!("表单缺少字段 {name}"))
    };
    assert_eq!(
        value_of("answer601"),
        "<p>第一行 &amp; &lt; 3</p><p>第二行 &quot;引号&quot;</p>"
    );
    assert_eq!(value_of("answerEditor6021"), "main");
    assert_eq!(value_of("answerEditor6022"), "argv");
    assert_eq!(value_of("answer602"), "");
    assert_eq!(value_of("answer603"), "<p>甲</p><p>乙</p>");
    assert_eq!(value_of("answer604"), "false");
    assert_eq!(value_of("answer605"), "K2");
    assert_eq!(value_of("answer606"), "M1M2");
}

const EXPANDED_TYPES: &str = r#"<!doctype html><html><body>
<form id="submitForm" action="/mooc-ans/work/addStudentWorkNewWeb" method="post">
<input type="hidden" id="courseId" name="courseId" value="23456789" />
<input type="hidden" id="classId" name="classId" value="1122334" />
<input type="hidden" id="cpi" name="cpi" value="99" />
<input type="hidden" id="workId" name="workRelationId" value="301" />
<input type="hidden" id="answerId" name="workAnswerId" value="0" />
<input type="hidden" id="userId" value="1" />
<input type="hidden" id="uploadEnc" value="u" />
<input type="hidden" id="uploadTimeStamp" value="1" />
<input type="hidden" id="uploadtype" value="work" />
<input type="hidden" id="enc" value="e" />
<input type="hidden" id="workTimesEnc" name="workTimesEnc" value="" />
<input type="hidden" id="answerwqbid" name="answerwqbid" value="" />
<input type="hidden" id="answertype701" name="answertype701" value="5" />
<input type="hidden" id="answer701" name="answer701" value="" />
<input type="hidden" id="answertype702" name="answertype702" value="7" />
<input type="hidden" id="answer702" name="answer702" value="" />
<input type="hidden" id="answertype703" name="answertype703" value="8" />
<input type="hidden" id="answer703" name="answer703" value="" />
<input type="hidden" id="answertype704" name="answertype704" value="18" />
<input type="hidden" id="answer704" name="answer704" value="" />
<input type="hidden" id="answertype705" name="answertype705" value="9" />
<input type="hidden" id="answer705" name="answer705" value="" />
<input type="hidden" id="tiankongsize705" name="tiankongsize705" value="2" />
<input type="hidden" id="answertype706" name="answertype706" value="10" />
<input type="hidden" id="answer706" name="answer706" value="" />
<input type="hidden" id="tiankongsize706" name="tiankongsize706" value="2" />
<input type="hidden" id="answertype707" name="answertype707" value="14" />
<input type="hidden" id="answer707" name="answer707" value="" />
<h2 class="mark_title">扩展题型合成页</h2>
<div class="questionLi" id="question701" typeName="简答题">
<h3 class="mark_name"><p>五题</p></h3>
</div>
<div class="questionLi" id="question702" typeName="简答题">
<h3 class="mark_name"><p>七题</p></h3>
</div>
<div class="questionLi" id="question703" typeName="简答题">
<h3 class="mark_name"><p>八题</p></h3>
</div>
<div class="questionLi" id="question704" typeName="简答题">
<h3 class="mark_name"><p>十八题</p></h3>
</div>
<div class="questionLi" id="question705" typeName="编程题">
<h3 class="mark_name"><p>多空九：甲<input type="text" name="answerEditor7051" value="" />乙<input type="text" name="answerEditor7052" value="" />丙</p></h3>
</div>
<div class="questionLi" id="question706" typeName="其它题">
<h3 class="mark_name"><p>多空十</p></h3>
<textarea name="answerEditor7061"></textarea>
<textarea name="answerEditor7062"></textarea>
</div>
<div class="questionLi" id="question707" typeName="听力题">
<h3 class="mark_name"><p>组合十四</p></h3>
<div class="reading_answer" itemId="aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa" qtype="0">
<div class="reader_answer_tit"><p>单选子题</p></div>
<div class="answer"><span class="num_option" data="A">A</span><div class="answer_p"><p>甲</p></div></div>
<div class="answer"><span class="num_option" data="B">B</span><div class="answer_p"><p>乙</p></div></div>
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
<div class="reading_answer" itemId="dddddddd-dddd-4ddd-8ddd-dddddddddddd" qtype="3">
<div class="reader_answer_tit"><p>判断子题</p></div>
</div>
<div class="reading_answer" itemId="eeeeeeee-eeee-4eee-8eee-eeeeeeeeeeee" qtype="4">
<div class="reader_answer_tit"><p>文本子题</p></div>
</div>
</div>
</form></body></html>"#;

#[tokio::test]
async fn form_encodes_enabled_text_multi_blank_and_composite_children() {
    let env = Env::new("expanded-types-form");
    let profile = env.create_profile("13800000012", 1_760_000_000);
    let c0 = "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa";
    let c1 = "bbbbbbbb-bbbb-4bbb-8bbb-bbbbbbbbbbbb";
    let c2 = "cccccccc-cccc-4ccc-8ccc-cccccccccccc";
    let c3 = "dddddddd-dddd-4ddd-8ddd-dddddddddddd";
    let c4 = "eeeeeeee-eeee-4eee-8eee-eeeeeeeeeeee";
    let mut children = BTreeMap::new();
    children.insert(
        c0.to_string(),
        CompositeChildAnswer::Choice("B".to_string()),
    );
    children.insert(
        c1.to_string(),
        CompositeChildAnswer::MultiChoice(vec!["B".to_string(), "A".to_string()]),
    );
    children.insert(
        c2.to_string(),
        CompositeChildAnswer::FillBlank(FillBlankAnswer {
            blanks: vec![
                BlankAnswer {
                    index: 1,
                    text: "子甲 & <".to_string(),
                },
                BlankAnswer {
                    index: 2,
                    text: "子乙".to_string(),
                },
            ],
        }),
    );
    children.insert(c3.to_string(), CompositeChildAnswer::Judge(false));
    children.insert(
        c4.to_string(),
        CompositeChildAnswer::Text(TextAnswer {
            text: "说明 & <文>".to_string(),
        }),
    );
    let answers = AnswerSet {
        schema_version: AnswerSetVersion,
        answers: vec![
            Answer {
                qid: "701".to_string(),
                response: AnswerResponse::Text(TextAnswer {
                    text: "五 & <文>".to_string(),
                }),
            },
            Answer {
                qid: "702".to_string(),
                response: AnswerResponse::Text(TextAnswer {
                    text: "七".to_string(),
                }),
            },
            Answer {
                qid: "703".to_string(),
                response: AnswerResponse::Text(TextAnswer {
                    text: "八".to_string(),
                }),
            },
            Answer {
                qid: "704".to_string(),
                response: AnswerResponse::Text(TextAnswer {
                    text: "十八".to_string(),
                }),
            },
            Answer {
                qid: "705".to_string(),
                response: AnswerResponse::FillBlank(FillBlankAnswer {
                    blanks: vec![
                        BlankAnswer {
                            index: 1,
                            text: "甲 & <1>".to_string(),
                        },
                        BlankAnswer {
                            index: 2,
                            text: "乙".to_string(),
                        },
                    ],
                }),
            },
            Answer {
                qid: "706".to_string(),
                response: AnswerResponse::FillBlank(FillBlankAnswer {
                    blanks: vec![
                        BlankAnswer {
                            index: 1,
                            text: "丙".to_string(),
                        },
                        BlankAnswer {
                            index: 2,
                            text: "丁".to_string(),
                        },
                    ],
                }),
            },
            Answer {
                qid: "707".to_string(),
                response: AnswerResponse::Composite(CompositeAnswer { answers: children }),
            },
        ],
    };

    env.push_ok(&course_list_html());
    env.push_ok(COURSE_PAGE);
    env.push_ok(WORK_LIST);
    env.push_ok(EXPANDED_TYPES);
    let preview = invoke(
        &env,
        profile.id,
        "homework.submit",
        submit_args(&answers, true, false),
    )
    .await
    .unwrap();
    let preview_questions = preview["questions"].as_array().expect("预览应含 questions");
    let preview_by_qid = |qid: &str| {
        preview_questions
            .iter()
            .find(|question| question["qid"] == qid)
            .unwrap_or_else(|| panic!("预览缺少 {qid}"))
    };
    for qid in ["701", "702", "703", "704"] {
        assert_eq!(preview_by_qid(qid)["kind"], "text");
        assert_eq!(
            preview_by_qid(qid)["fields"],
            json!([format!("answer{qid}")])
        );
    }
    for qid in ["705", "706"] {
        assert_eq!(preview_by_qid(qid)["kind"], "fill_blank");
        assert_eq!(
            preview_by_qid(qid)["fields"],
            json!([format!("answerEditor{qid}1"), format!("answerEditor{qid}2")])
        );
    }
    assert_eq!(preview_by_qid("707")["kind"], "composite");
    assert_eq!(preview_by_qid("707")["fields"], json!(["answer707"]));
    let preview_text = serde_json::to_string(&preview).unwrap();
    for secret in ["五 &", "子甲", "说明"] {
        assert!(!preview_text.contains(secret), "预览不得回显答案 {secret}");
    }
    assert_eq!(env.post_count(), 0);

    env.push_ok(&course_list_html());
    env.push_ok(WORK_LIST);
    env.push_ok(EXPANDED_TYPES);
    env.push_ok(r#"{"status":3}"#);
    env.push(ok(r#"{"status":true}"#));
    let result = invoke(
        &env,
        profile.id,
        "homework.submit",
        submit_args(&answers, false, true),
    )
    .await
    .unwrap();
    assert_eq!(result["status"], "submitted");
    let form = post_form(&env);
    let value_of = |name: &str| {
        form.iter()
            .find(|(field, _)| field == name)
            .map(|(_, value)| value.as_str())
            .unwrap_or_else(|| panic!("表单缺少字段 {name}"))
    };
    assert_eq!(value_of("answer701"), "<p>五 &amp; &lt;文&gt;</p>");
    assert_eq!(value_of("answer702"), "<p>七</p>");
    assert_eq!(value_of("answer703"), "<p>八</p>");
    assert_eq!(value_of("answer704"), "<p>十八</p>");
    assert_eq!(value_of("answerEditor7051"), "甲 & <1>");
    assert_eq!(value_of("answerEditor7052"), "乙");
    assert_eq!(value_of("answer705"), "");
    assert_eq!(value_of("answerEditor7061"), "丙");
    assert_eq!(value_of("answerEditor7062"), "丁");
    assert_eq!(value_of("answer706"), "");

    let expected_composite = format!(
        concat!(
            r#"[{{"{}":{{"type":0,"answer":"B"}},"#,
            r#""{}":{{"type":1,"answer":"AB"}},"#,
            r#""{}":{{"type":2,"answer":[{{"content":"<p>子甲 &amp; &lt;</p>","name":"1"}},{{"content":"<p>子乙</p>","name":"2"}}]}},"#,
            r#""{}":{{"type":3,"answer":false}},"#,
            r#""{}":{{"type":4,"answer":"<p>说明 &amp; &lt;文&gt;</p>"}}}}]"#
        ),
        c0, c1, c2, c3, c4
    );
    assert_eq!(value_of("answer707"), expected_composite);
    let parsed: Value = serde_json::from_str(value_of("answer707")).expect("组合答案应是合法 JSON");
    assert_eq!(parsed[0][c2]["answer"][0]["name"], "1");
    assert_eq!(parsed[0][c4]["answer"], "<p>说明 &amp; &lt;文&gt;</p>");
}
