//! study 热路径优化回归：章节完成标记跳扫、目标页回查、素材去重与已通过点合并持久化。

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::process;
use std::sync::atomic::{AtomicI64, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};

use serde_json::{json, Value};
use xxt::chaoxing::{encode_cookies, Platform, ReplayReply, ReplayTransport};
use xxt::kernel::config::{Config, VideoMode};
use xxt::kernel::dispatcher::{CommandRequest, Context, Dispatcher, InvocationSource};
use xxt::kernel::error::KernelError;
use xxt::kernel::gate::{Budget, Gate};
use xxt::kernel::registry::Registry;
use xxt::kernel::secrets::Secrets;
use xxt::kernel::services::RuntimeServices;
use xxt::kernel::solver::SolverChain;
use xxt::kernel::store::{NewProfile, NewRun, Profile, RunKind, Store};
use xxt::kernel::temp::TempRoot;
use xxt::kernel::FixedClock;
use xxt::packs;
use xxt::packs::study::state::{StudyPhase, StudyState, TaskKind, TaskPoint, TaskStatus};
use xxt::packs::study::{run_study_with, RecordingSleeper, StudyOptions};
use xxt::proto::model::{ChapterCompletion, Course};
use xxt::proto::parse::cards::parse_knowledge_cards;
use xxt::proto::parse::chapters::parse_chapter_entries;
use xxt::proto::transport::{BinaryResponse, Response};
use xxt::proto::ProtoError;
use xxt_core::contract::v2::{
    AssetManifest, AssetRole, ErrorCode, JobStatus, PauseKind, RunState as ContractRunState,
    StudyStartOutput,
};

const NOW: i64 = 1_760_000_000;
const VIDEO_OTHER: &str = "nodeId_1-cpi_100000002&courseId=300000001";

static NEXT_CASE: AtomicU32 = AtomicU32::new(0);
static NEXT_PROFILE: AtomicI64 = AtomicI64::new(0);

#[rustfmt::skip]
fn zero_budgets() -> [Budget; 6] {
    [Budget { min_interval_ms: 0, burst: 100, jitter_ms: 0 }; 6]
}

#[rustfmt::skip]
struct TestDir { dir: PathBuf }

#[rustfmt::skip]
impl TestDir {
    fn new(tag: &str) -> Self {
        let dir = std::env::temp_dir().join(format!(
            "xxt-study-optimizations-{}-{}-{}", process::id(), tag, NEXT_CASE.fetch_add(1, Ordering::SeqCst)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        Self { dir }
    }
}

#[rustfmt::skip]
impl Drop for TestDir {
    fn drop(&mut self) { let _ = std::fs::remove_dir_all(&self.dir); }
}

#[rustfmt::skip]
struct Env {
    db_path: PathBuf, secrets: Arc<Secrets>, replay: Arc<ReplayTransport>,
    services: Arc<RuntimeServices>, config: Config, clean_profiles: Mutex<Vec<i64>>, _dir: TestDir,
}

#[rustfmt::skip]
impl Env {
    fn new(tag: &str) -> Self {
        let dir = TestDir::new(tag);
        let db_path = dir.dir.join("xxt.db");
        let _ = Store::open(&db_path).unwrap();
        let gate = Arc::new(Gate::new(Store::open(&db_path).unwrap()).with_budgets(zero_budgets()));
        let secrets = Arc::new(Secrets::load_or_create(dir.dir.join("master.key")).unwrap());
        let replay = Arc::new(ReplayTransport::new(Vec::new()));
        let mut config = Config::default();
        config.study.video.mode = VideoMode::Standard;
        let solvers = Arc::new(SolverChain::from_global_config(&config).unwrap());
        let platform = Arc::new(Platform::new(gate.clone(), secrets.clone(), replay.clone()));
        let services = Arc::new(RuntimeServices::new(gate.clone(), secrets.clone(), solvers, platform));
        Self { _dir: dir, db_path, secrets, replay, services, config, clean_profiles: Mutex::new(Vec::new()) }
    }

    fn open_store(&self) -> Store { Store::open(&self.db_path).unwrap() }

    fn context(&self, now: i64) -> Context {
        Context::new(self.open_store(), TempRoot::new(), Arc::new(FixedClock::new(now)), self.config.clone())
            .with_services(self.services.clone())
    }

    fn push(&self, reply: ReplayReply) { self.replay.push(reply); }

    fn push_ok(&self, body: &str) { self.push(ok(body)); }

    fn push_cards_tail(&self, attachments: &str) {
        self.push_ok(&cards_html(attachments));
        for _ in 0..6 { self.push_ok(&cards_html("")); }
    }

    fn create_profile(&self, phone: &str, now: i64) -> Profile {
        let mut store = self.open_store();
        let mut map = BTreeMap::new();
        map.insert("_uid".to_string(), "uid-study".to_string());
        map.insert("uf".to_string(), "token-study".to_string());
        let cookie_blob_enc = encode_cookies(&self.secrets, phone, &xxt::proto::session::CookieJar::from_map(map)).unwrap();
        let created = store.create_profile(NewProfile {
            phone: phone.to_string(), name: String::new(), uid: "100000001".to_string(),
            fid: "678".to_string(), cookie_blob_enc,
        }, now).unwrap();
        let unique = 6_000_000 + i64::from(process::id() % 1000) * 1000 + NEXT_PROFILE.fetch_add(1, Ordering::SeqCst);
        let conn = rusqlite::Connection::open(&self.db_path).unwrap();
        conn.execute("UPDATE profiles SET id = ?1 WHERE id = ?2", rusqlite::params![unique, created.id]).unwrap();
        drop(conn);
        self.clean_profiles.lock().unwrap().push(unique);
        store.profile(unique).unwrap().unwrap()
    }

    fn card_calls(&self) -> Vec<xxt::chaoxing::RecordedCall> {
        self.replay.calls().into_iter().filter(|call| call.url.ends_with("/mooc-ans/knowledge/cards")).collect()
    }
}

#[rustfmt::skip]
impl Drop for Env {
    fn drop(&mut self) {
        let root = TempRoot::new().root().to_path_buf();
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

#[rustfmt::skip]
fn reply(status: u16, body: &str) -> ReplayReply {
    ReplayReply::Response(Response { status, location: None, body: body.to_string(), set_cookies: Vec::new() })
}

#[rustfmt::skip]
fn ok(body: &str) -> ReplayReply { reply(200, body) }

#[rustfmt::skip]
async fn invoke(env: &Env, profile_id: i64, command: &str, args: Value) -> Result<Value, KernelError> {
    let mut ctx = env.context(NOW);
    let request = CommandRequest::new(command, args, InvocationSource::Local).with_profile(profile_id);
    let dispatcher = Dispatcher::new(Registry::builtin_with(packs::commands()).unwrap());
    dispatcher.invoke(&mut ctx, request).await
}

#[rustfmt::skip]
fn one_course() -> String {
    r#"<!doctype html><html><body><div class="course-card">
<a href="https://mooc1.chaoxing.com/visit/stucoursemiddle?courseid=23456789&clazzid=1122334&cpi=99">课程入口</a>
<span class="course-name" title="数据结构"></span><p class="line2 color3" title="张老师"></p>
</div></body></html>"#.to_string()
}

#[rustfmt::skip]
fn course_model() -> Course {
    Course {
        name: "数据结构".to_string(), teacher: "张老师".to_string(), courseid: "23456789".to_string(),
        clazzid: "1122334".to_string(), cpi: "99".to_string(),
    }
}

#[rustfmt::skip]
fn chapter_html(ids: &[&str]) -> String {
    let items: Vec<(&str, &str)> = ids.iter().map(|id| (*id, "")).collect();
    chapter_with_markers(&items)
}

#[rustfmt::skip]
fn chapter_with_markers(items: &[(&str, &str)]) -> String {
    let mut html = String::from("<!doctype html><html><body>");
    for (index, (id, marker)) in items.iter().enumerate() {
        html.push_str(&format!(r#"<div class="chapter_item"><span class="catalog_sbar">1.{index}</span><a onclick="toOld('23456789', '{id}', '1122334',0)">章节</a>{marker}</div>"#));
    }
    html.push_str("</body></html>");
    html
}

#[rustfmt::skip]
fn cards_html(attachments: &str) -> String {
    format!(r#"<!doctype html><html><body><script>
mArg = ""; try {{ mArg = {{"attachments":[{attachments}]}}; }} catch(e) {{}}
</script></body></html>"#)
}

#[rustfmt::skip]
fn document_card(jobid: &str, jtoken: Option<&str>) -> String {
    document_card_with_object(jobid, &format!("doc-{jobid}"), jtoken)
}

#[rustfmt::skip]
fn document_card_with_object(jobid: &str, objectid: &str, jtoken: Option<&str>) -> String {
    let token = jtoken.map(|token| format!(r#","jtoken":"{token}""#)).unwrap_or_default();
    format!(r#"{{"type":"document","job":true,"jobid":"{jobid}"{token},"otherInfo":"nodeId_1001-cpi_100000002","property":{{"module":"insertdoc","objectid":"{objectid}","name":"文档任务点"}}}}"#)
}

#[rustfmt::skip]
fn quiz_card(jobid: &str, passed: Option<bool>) -> String {
    let passed = passed.map(|passed| format!(r#","isPassed":{passed}"#)).unwrap_or_default();
    format!(r#"{{"jobid":"{jobid}"{passed},"property":{{"module":"work"}}}}"#)
}

#[rustfmt::skip]
fn quiz_choice_html() -> String {
    r#"<!doctype html><html><body><form id="submitForm" name="submitForm" action="/mooc-ans/work/addStudentWorkNewWeb" method="post">
<input type="hidden" id="courseId" name="courseId" value="23456789" /><input type="hidden" id="classId" name="classId" value="1122334" /><input type="hidden" id="cpi" name="cpi" value="99" /><input type="hidden" id="workId" name="workRelationId" value="5001" /><input type="hidden" id="answerId" name="workAnswerId" value="0" /><input type="hidden" id="userId" value="1" /><input type="hidden" id="uploadEnc" value="u" /><input type="hidden" id="uploadTimeStamp" value="1" /><input type="hidden" id="uploadtype" value="work" /><input type="hidden" id="enc" value="e" />
<input type="hidden" id="workTimesEnc" name="workTimesEnc" value="" /><input type="hidden" id="answerwqbid" name="answerwqbid" value="" /><input type="hidden" id="answertype501" name="answertype501" value="0" /><input type="hidden" id="answer501" name="answer501" value="" />
<h2 class="mark_title">章节测验</h2><div class="questionLi" id="question501" typeName="单选题"><h3 class="mark_name"><p>测试题干</p></h3>
<div class="answerBg"><span data="A" class="num_option">A</span><div class="answer_p"><p>甲</p></div></div><div class="answerBg"><span data="B" class="num_option">B</span><div class="answer_p"><p>乙</p></div></div></div>
</form></body></html>"#.to_string()
}

#[rustfmt::skip]
fn test_options() -> StudyOptions {
    StudyOptions {
        sleeper: Arc::new(RecordingSleeper::new()), hop_secs: None, mode: VideoMode::Standard,
        jitter_ms: 0, ..StudyOptions::default()
    }
}

#[rustfmt::skip]
fn card_query(env: &Env, key: &str) -> Vec<String> {
    env.card_calls().iter().map(|call| query_value(call, key)).collect()
}

#[rustfmt::skip]
fn query_value(call: &xxt::chaoxing::RecordedCall, key: &str) -> String {
    call.query.iter().find(|(name, _)| name == key).map(|(_, value)| value.clone()).unwrap_or_default()
}

#[rustfmt::skip]
fn task_point(key: &str, kind: TaskKind, status: TaskStatus) -> TaskPoint {
    let video = kind == TaskKind::Video;
    serde_json::from_value(json!({
        "key": key, "kind": kind, "knowledge_id": "1001", "status": status,
        "object_id": video.then_some("obj-v"), "jobid": video.then_some("job-v"),
        "other_info": video.then_some(VIDEO_OTHER), "duration_secs": if video { 60 } else { 0 },
    })).unwrap()
}

#[rustfmt::skip]
fn run_state() -> StudyState {
    let mut state = StudyState::initial(&course_model());
    state.phase = StudyPhase::Run;
    state
}

#[rustfmt::skip]
async fn start_quiz(env: &Env, profile_id: i64) -> String {
    env.push_ok(&one_course());
    env.push_ok(&chapter_html(&["1001"]));
    env.push_cards_tail(&quiz_card("5001", None));
    env.push_ok(&quiz_choice_html());
    let out = invoke(env, profile_id, "study.start", json!({"course": "数据结构"})).await.unwrap();
    let StudyStartOutput::QuestionSet(set) = serde_json::from_value(out).unwrap() else {
        panic!("quiz 应返回 question-set");
    };
    set.run_id.unwrap()
}

#[rustfmt::skip]
async fn submit_quiz(env: &Env, profile_id: i64, run_id: &str, recheck: Vec<ReplayReply>) -> Result<Value, KernelError> {
    env.push_ok(&quiz_choice_html());
    env.push_ok(r#"{"status":3}"#);
    env.push_ok(r#"{"status":true}"#);
    for reply in recheck { env.push(reply); }
    let answers = json!({
        "schema_version": "xxt.answer-set/v1",
        "answers": [{"qid": "501", "choice": {"option_keys": ["A"]}}]
    });
    invoke(env, profile_id, "study.answer", json!({"run": run_id, "answers": answers})).await
}

#[test]
#[rustfmt::skip]
fn chapter_entries_extract_only_explicit_unconflicted_markers() {
    use ChapterCompletion::{Completed, Unfinished, Unknown};
    let html = chapter_with_markers(&[
        ("1001", r#"<span class="icon_yiwanc"></span>"#),
        ("1002", r#"<span class="catalog_points_yi">3</span>"#),
        ("1003", ""),
        ("1004", r#"<span class="icon_yiwanc"></span><span class="catalog_points_yi">1</span>"#),
        ("1005", r#"<span class="icon_yiwanc"></span><span class="catalog_points_none">暂未开放</span>"#),
        ("1006", r#"<span class="catalog_points_yi">0</span>"#),
        ("1007", r#"<span class="catalog_points_yi">未知</span>"#),
        ("1008", r#"<span class="icon_yiwanc"></span><span class="catalog_points_yi">0</span>"#),
        ("1009", r#"<span class="catalog_points_yi">0</span><span class="catalog_points_yi">1</span>"#),
    ]);
    let entries = parse_chapter_entries(&html);
    let states: Vec<(&str, ChapterCompletion)> = entries.iter()
        .map(|e| (e.knowledge_id.as_str(), e.completion)).collect();
    assert_eq!(states, vec![
        ("1001", Completed), ("1002", Unfinished), ("1003", Unknown), ("1004", Unfinished),
        ("1005", Unfinished), ("1006", Completed), ("1007", Unfinished), ("1008", Completed),
        ("1009", Unfinished),
    ]);

    // 一个条目含多个 knowledgeid → Unknown；同 id 合并按未完成优先，Completed+Unfinished
    // 判 Unfinished（不跳过），其余无法归类的冲突保持 Unknown。
    let html = r#"<!doctype html><html><body>
<div class="chapter_item"><a onclick="toOld('23456789', '2001', '1122334',0)">A</a><span class="icon_yiwanc"></span>
<a onclick="toOld('23456789', '2002', '1122334',0)">B</a></div>
<div class="chapter_item"><a onclick="toOld('23456789', '2003', '1122334',0)">C</a><span class="icon_yiwanc"></span></div>
<div class="chapter_item"><a onclick="toOld('23456789', '2003', '1122334',0)">C</a></div>
<div class="chapter_item"><a onclick="toOld('23456789', '2004', '1122334',0)">D</a><span class="icon_yiwanc"></span></div>
<div class="chapter_item"><a onclick="toOld('23456789', '2004', '1122334',0)">D</a><span class="catalog_points_yi">1</span></div>
</body></html>"#;
    let entries = parse_chapter_entries(html);
    let states: Vec<(&str, ChapterCompletion)> = entries.iter()
        .map(|e| (e.knowledge_id.as_str(), e.completion)).collect();
    assert_eq!(states, vec![("2001", Unknown), ("2002", Unknown), ("2003", Unknown), ("2004", Unfinished)]);

    // 旧真实 fixture 不含 toOld 链接：保持原解析结果，不凭空判完成。
    assert!(parse_chapter_entries(include_str!("fixtures/pages/mooc2-ans_mycourse_studentcourse.html")).is_empty());
}

#[test]
#[rustfmt::skip]
fn card_page_defaults_for_legacy_checkpoint_and_roundtrips_new_field() {
    let card = parse_knowledge_cards(&cards_html(&document_card("job", Some("jt")))).unwrap().remove(0);
    let with_page = TaskPoint::from_card_at_page("1001", 0, &card, Some(2)).unwrap();
    assert_eq!(with_page.card_page, Some(2));
    let encoded = serde_json::to_value(&with_page).unwrap();
    assert_eq!(encoded["card_page"], 2);
    assert_eq!(serde_json::from_value::<TaskPoint>(encoded).unwrap().card_page, Some(2));

    let mut legacy_value = serde_json::to_value(TaskPoint::from_card("1001", 0, &card).unwrap()).unwrap();
    legacy_value.as_object_mut().unwrap().remove("card_page");
    assert_eq!(serde_json::from_value::<TaskPoint>(legacy_value).unwrap().card_page, None);
}

type MarkerCase<'a> = (
    &'a str,
    &'a str,
    &'a [(&'a str, &'a str)],
    &'a [&'a str],
    &'a [(&'a str, usize)],
);

#[tokio::test]
#[rustfmt::skip]
async fn discover_chapter_markers_skip_only_unambiguously_completed() {
    let cases: [MarkerCase; 2] = [
        ("chapter-skip", "13800004001", &[
            ("1001", r#"<span class="icon_yiwanc"></span>"#), ("1002", ""),
            ("1003", r#"<span class="catalog_points_yi">2</span>"#),
            ("1004", r#"<span class="catalog_points_yi">0</span>"#),
        ], &["7002", "7003"], &[("1002", 7), ("1003", 7)]),
        ("chapter-conflict-scan", "13800004005", &[
            ("3001", r#"<span class="catalog_points_yi">0</span><span class="catalog_points_yi">1</span>"#),
            ("3002", r#"<span class="icon_yiwanc"></span><span class="catalog_points_yi">1</span>"#),
            ("3003", r#"<span class="icon_yiwanc"></span>"#),
            ("3003", r#"<span class="catalog_points_yi">1</span>"#),
        ], &["8001", "8002", "8003"], &[("3001", 7), ("3002", 7), ("3003", 7)]),
    ];
    for (tag, phone, items, docs, expected) in cases {
        let env = Env::new(tag);
        let profile = env.create_profile(phone, NOW);
        env.push_ok(&one_course());
        env.push_ok(&chapter_with_markers(items));
        for jobid in docs { env.push_cards_tail(&document_card(jobid, Some("jt"))); }
        for _ in docs { env.push_ok(r#"{"status":true,"msg":"ok"}"#); }
        let out = invoke(&env, profile.id, "study.start", json!({"course": "数据结构"})).await.unwrap();
        let status: JobStatus = serde_json::from_value(out).unwrap();
        assert_eq!(status.state, ContractRunState::Done, "{tag}");
        assert_eq!(status.result.as_ref().unwrap()["total"], docs.len(), "{tag}");
        assert_eq!(status.result.as_ref().unwrap()["passed"], docs.len(), "{tag}");
        let expected_ids: Vec<String> = expected.iter()
            .flat_map(|(id, n)| std::iter::repeat_n(id.to_string(), *n)).collect();
        assert_eq!(card_query(&env, "knowledgeid"), expected_ids,
            "{tag}: 明确已完成章节不请求任务卡；无状态、未完成与冲突章节全量扫描 0..=6 共 7 页");
    }
}

#[tokio::test]
#[rustfmt::skip]
async fn discover_all_completed_fails_closed_without_requesting_cards() {
    let env = Env::new("chapter-all-completed");
    let profile = env.create_profile("13800004002", NOW);
    env.push_ok(&one_course());
    env.push_ok(&chapter_with_markers(&[("1001", r#"<span class="icon_yiwanc"></span>"#)]));
    let err = invoke(&env, profile.id, "study.start", json!({"course": "数据结构"})).await.unwrap_err();
    assert_eq!(err.code(), ErrorCode::Conflict);
    assert!(env.card_calls().is_empty(), "全部明确已完成也不猜通过");
}

#[tokio::test]
#[rustfmt::skip]
async fn quiz_recheck_target_page_hits_in_one_request() {
    let env = Env::new("recheck-target-hit");
    let profile = env.create_profile("13800004003", NOW);
    let run_id = start_quiz(&env, profile.id).await;
    assert_eq!(card_query(&env, "num"), ["0", "1", "2", "3", "4", "5", "6"]);

    let out = submit_quiz(&env, profile.id, &run_id, vec![ok(&cards_html(&quiz_card("5001", Some(true))))]).await.unwrap();
    let done: JobStatus = serde_json::from_value(out).unwrap();
    assert_eq!(done.state, ContractRunState::Done);
    assert_eq!(done.result.as_ref().unwrap()["passed"], 1);
    assert_eq!(card_query(&env, "num"), ["0", "1", "2", "3", "4", "5", "6", "0"], "提交后只回查来源页 1 次，不整章重扫");
}

#[tokio::test]
#[rustfmt::skip]
async fn quiz_recheck_target_page_miss_or_placeholder_falls_back_to_full_scan() {
    let full = ["0", "1", "2", "3", "4", "5", "6", "0", "0", "1", "2", "3", "4", "5", "6"];
    for (tag, phone, target) in [
        ("recheck-target-miss", "13800004004", ok(&cards_html(&quiz_card("9999", Some(true))))),
        ("recheck-target-placeholder", "13800004005", ok("mArg = $mArg")),
    ] {
        let env = Env::new(tag);
        let profile = env.create_profile(phone, NOW);
        let run_id = start_quiz(&env, profile.id).await;
        let mut recheck = vec![target, ok(&cards_html(&quiz_card("5001", Some(true))))];
        for _ in 0..6 { recheck.push(ok(&cards_html(""))); }
        let out = submit_quiz(&env, profile.id, &run_id, recheck).await.unwrap();
        let done: JobStatus = serde_json::from_value(out).unwrap();
        assert_eq!(done.state, ContractRunState::Done, "{tag}");
        assert_eq!(card_query(&env, "num"), full, "{tag}: 先请求来源页，未命中后整章兜底");
    }
}

#[tokio::test]
#[rustfmt::skip]
async fn legacy_checkpoint_without_card_page_scans_full_chapter_on_recheck() {
    let env = Env::new("recheck-legacy-no-page");
    let profile = env.create_profile("13800004006", NOW);
    let run_id = start_quiz(&env, profile.id).await;
    {
        let store = env.open_store();
        let run = store.run(&run_id).unwrap().unwrap();
        let mut checkpoint: Value = serde_json::from_str(&run.checkpoint).unwrap();
        checkpoint["task_points"][0].as_object_mut().unwrap().remove("card_page");
        let conn = rusqlite::Connection::open(&env.db_path).unwrap();
        conn.execute("UPDATE runs SET checkpoint = ?1 WHERE id = ?2",
            rusqlite::params![serde_json::to_string(&checkpoint).unwrap(), run_id]).unwrap();
    }
    let mut recheck = vec![ok(&cards_html(&quiz_card("5001", Some(true))))];
    for _ in 0..6 { recheck.push(ok(&cards_html(""))); }
    let out = submit_quiz(&env, profile.id, &run_id, recheck).await.unwrap();
    let done: JobStatus = serde_json::from_value(out).unwrap();
    assert_eq!(done.state, ContractRunState::Done);
    assert_eq!(card_query(&env, "num"), ["0", "1", "2", "3", "4", "5", "6", "0", "1", "2", "3", "4", "5", "6"],
        "旧 state 无 page 字段时直接走整章扫描兜底");
}

#[tokio::test]
#[rustfmt::skip]
async fn missing_jtoken_locates_target_page_once_and_sends_completion() {
    let env = Env::new("jtoken-target-hit");
    let profile = env.create_profile("13800004007", NOW);
    env.push_ok(&one_course());
    env.push_ok(&chapter_html(&["1001"]));
    env.push_cards_tail(&document_card("7001", None));
    env.push_ok(&cards_html(&document_card("7001", Some("jt-target"))));
    env.push_ok(r#"{"status":true,"msg":"ok"}"#);

    let out = invoke(&env, profile.id, "study.start", json!({"course": "数据结构"})).await.unwrap();
    let status: JobStatus = serde_json::from_value(out).unwrap();
    assert_eq!(status.state, ContractRunState::Done);
    assert_eq!(card_query(&env, "num"), ["0", "1", "2", "3", "4", "5", "6", "0"]);
    let job = env.replay.calls().into_iter()
        .find(|call| call.url.ends_with("/ananas/job/document")).expect("应发出文档完成上报");
    assert_eq!(query_value(&job, "jtoken"), "jt-target");
}

#[tokio::test]
#[rustfmt::skip]
async fn card_matching_rejects_same_object_with_different_or_missing_jobid() {
    let env = Env::new("card-jobid-safety");
    let profile = env.create_profile("13800004013", NOW);
    let object_id = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    env.push_ok(&one_course());
    env.push_ok(&chapter_html(&["1001"]));
    env.push_cards_tail(&document_card_with_object("7001", object_id, None));
    // 目标页同 objectId 但 jobid 不同、或卡片缺 jobid：都不得命中，也不能取错 jtoken。
    let wrong_jobid = document_card_with_object("7002", object_id, Some("jt-wrong-jobid"));
    let no_jobid = format!(
        r#"{{"type":"document","job":true,"jtoken":"jt-wrong-null","otherInfo":"nodeId_1001-cpi_100000002","property":{{"module":"insertdoc","objectid":"{object_id}","name":"无 jobid 文档"}}}}"#
    );
    env.push_ok(&cards_html(&format!("{wrong_jobid},{no_jobid}")));
    // 未命中后退回整章扫描 0..=6，命中真正 jobid 并取到正确 jtoken。
    env.push_cards_tail(&document_card_with_object("7001", object_id, Some("jt-right")));
    env.push_ok(r#"{"status":true,"msg":"ok"}"#);

    let out = invoke(&env, profile.id, "study.start", json!({"course": "数据结构"})).await.unwrap();
    let status: JobStatus = serde_json::from_value(out).unwrap();
    assert_eq!(status.state, ContractRunState::Done);
    assert_eq!(card_query(&env, "num"), ["0", "1", "2", "3", "4", "5", "6", "0", "0", "1", "2", "3", "4", "5", "6"]);
    let job = env.replay.calls().into_iter()
        .find(|call| call.url.ends_with("/ananas/job/document")).expect("应发出文档完成上报");
    assert_eq!(query_value(&job, "jtoken"), "jt-right", "不得凭相同 objectId 误取其他作业或缺失 jobid 卡片的 jtoken");
}

#[tokio::test]
#[rustfmt::skip]
async fn target_page_errors_propagate_without_full_scan_fallback() {
    // 401 → Waiting(Auth)，不把目标页错误当作未命中再整章扫描。
    let env = Env::new("target-page-auth");
    let profile = env.create_profile("13800004008", NOW);
    env.push_ok(&one_course());
    env.push_ok(&chapter_html(&["1001"]));
    env.push_cards_tail(&document_card("7001", None));
    env.push(reply(401, ""));
    let out = invoke(&env, profile.id, "study.start", json!({"course": "数据结构"})).await.unwrap();
    let status: JobStatus = serde_json::from_value(out).unwrap();
    assert_eq!(status.state, ContractRunState::Waiting);
    assert_eq!(status.waiting_reason, Some(PauseKind::Auth));
    assert_eq!(card_query(&env, "num"), ["0", "1", "2", "3", "4", "5", "6", "0"],
        "目标页认证错误直接传播，不当作未命中再整章扫描");

    // 解析漂移 → ParseDrift，同样不整章重扫。
    let env = Env::new("target-page-parse");
    let profile = env.create_profile("13800004009", NOW);
    env.push_ok(&one_course());
    env.push_ok(&chapter_html(&["1001"]));
    env.push_cards_tail(&document_card("7001", None));
    env.push_ok("<html><body>改版后的页面</body></html>");
    let err = invoke(&env, profile.id, "study.start", json!({"course": "数据结构"})).await.unwrap_err();
    assert_eq!(err.code(), ErrorCode::ParseDrift);
    assert_eq!(card_query(&env, "num"), ["0", "1", "2", "3", "4", "5", "6", "0"]);
}

#[tokio::test(start_paused = true)]
#[rustfmt::skip]
async fn target_page_preserves_auth_captcha_risk_transport_parse_errors() {
    let endpoint = || "mooc-ans/knowledge/cards".to_string();
    let cases: Vec<(Vec<ReplayReply>, ErrorCode)> = vec![
        (vec![ReplayReply::Error(ProtoError::Auth)], ErrorCode::Auth),
        ((0..4).map(|_| ReplayReply::Error(ProtoError::Captcha { endpoint: endpoint() })).collect(), ErrorCode::Captcha),
        (vec![ReplayReply::Error(ProtoError::Risk { endpoint: endpoint(), until: None })], ErrorCode::RiskControl),
        ((0..4).map(|_| ReplayReply::Error(ProtoError::Transport("boom".to_string()))).collect(), ErrorCode::Transport),
        (vec![ok("<html><body>改版后的页面</body></html>")], ErrorCode::ParseDrift),
    ];
    let course = course_model();
    for (index, (replies, expected)) in cases.into_iter().enumerate() {
        let env = Env::new(&format!("target-page-errors-{index}"));
        let profile = env.create_profile("13800004010", NOW);
        let mut store = env.open_store();
        for reply in replies { env.push(reply); }
        let err = env.services.platform.knowledge_cards_page(&mut store, profile.id, &course, "1001", 0)
            .await.unwrap_err();
        assert_eq!(err.code(), expected, "err={err:?}");
    }
}

#[tokio::test]
#[rustfmt::skip]
async fn study_files_reuses_materialization_for_duplicate_objectid() {
    let env = Env::new("files-dedupe");
    let profile = env.create_profile("13800004011", NOW);
    let mut state = run_state();
    let object_id = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    state.quiz = Some(serde_json::from_value(json!({
        "task_point_key": "quiz:1001:5001",
        "assets": [
            {"id": "a1", "qid": "501", "role": "stem_image", "objectid": object_id},
            {"id": "a2", "qid": "502", "child_id": "c2", "option_key": "A", "role": "option_image", "objectid": object_id},
        ],
    })).unwrap());
    let run_id = "files-dup-run";
    create_run(&env, profile.id, run_id, state.encode().unwrap());

    let bytes = b"shared-image-bytes".to_vec();
    env.push_ok(r#"{"http":"https://pan-yz.chaoxingcdn.com/media/sample.jpg?sig=s"}"#);
    env.push(ReplayReply::BinaryBody {
        response: BinaryResponse {
            status: 200, location: None,
            content_disposition: Some("attachment; filename=\"sample.jpg\"".to_string()), bytes: 0,
        },
        body: bytes.clone(),
    });

    let out = invoke(&env, profile.id, "study.files", json!({"run": run_id})).await.unwrap();
    let manifest: AssetManifest = serde_json::from_value(out).unwrap();
    assert_eq!(manifest.assets.len(), 2);
    assert_eq!(manifest.stats.requested, 2);
    assert_eq!(manifest.stats.materialized, 2);
    assert_eq!(manifest.stats.bytes, bytes.len() as u64 * 2);
    assert_eq!(manifest.assets[0].id, "a1");
    assert_eq!(manifest.assets[0].qid.as_deref(), Some("501"));
    assert_eq!(manifest.assets[0].role, AssetRole::StemImage);
    assert_eq!(manifest.assets[1].id, "a2");
    assert_eq!(manifest.assets[1].qid.as_deref(), Some("502"));
    assert_eq!(manifest.assets[1].role, AssetRole::OptionImage);
    assert_eq!(manifest.assets[1].child_id.as_deref(), Some("c2"));
    assert_eq!(manifest.assets[1].option_key.as_deref(), Some("A"));
    assert_eq!(manifest.assets[0].sha256, manifest.assets[1].sha256);
    let calls = env.replay.calls();
    assert_eq!(calls.len(), 2, "同一 objectid 只取一次元数据与一次二进制");
}

#[rustfmt::skip]
fn create_run(env: &Env, profile_id: i64, run_id: &str, checkpoint: String) {
    let mut store = env.open_store();
    store.create_run(NewRun {
        id: run_id.to_string(), profile_id, kind: RunKind::Study,
        input_digest: "digest".to_string(), checkpoint,
    }, NOW).unwrap();
}

#[rustfmt::skip]
fn checkpoint_writes(env: &Env) -> i64 {
    let conn = rusqlite::Connection::open(&env.db_path).unwrap();
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS checkpoint_writes (n INTEGER NOT NULL);
         DELETE FROM checkpoint_writes;
         INSERT INTO checkpoint_writes (n) VALUES (0);
         CREATE TRIGGER IF NOT EXISTS count_checkpoint_writes AFTER UPDATE OF checkpoint ON runs
         WHEN NEW.checkpoint IS NOT OLD.checkpoint
         BEGIN UPDATE checkpoint_writes SET n = n + 1; END;",
    ).unwrap();
    read_checkpoint_writes(env)
}

#[rustfmt::skip]
fn read_checkpoint_writes(env: &Env) -> i64 {
    let conn = rusqlite::Connection::open(&env.db_path).unwrap();
    conn.query_row("SELECT n FROM checkpoint_writes", [], |row| row.get(0)).unwrap()
}

#[rustfmt::skip]
fn create_study_run(env: &Env, profile_id: i64, state: &StudyState, run_id: &str) {
    create_run(env, profile_id, run_id, state.encode().unwrap());
    let conn = rusqlite::Connection::open(&env.db_path).unwrap();
    conn.execute(
        "UPDATE runs SET state = 'running', lease_owner = 'test-worker', lease_until = ?1 WHERE id = ?2",
        rusqlite::params![NOW + 600, run_id],
    ).unwrap();
}

#[rustfmt::skip]
async fn run_study(env: &Env, profile_id: i64, run_id: &str) -> JobStatus {
    let mut ctx = env.context(NOW + 1);
    run_study_with(&mut ctx, profile_id, run_id, "test-worker", &test_options()).await.unwrap()
}

#[tokio::test]
#[rustfmt::skip]
async fn consecutive_passed_points_persist_once_at_run_end() {
    let env = Env::new("persist-all-passed");
    let profile = env.create_profile("13800004012", NOW);
    let mut state = run_state();
    state.task_points = vec![
        task_point("document:1001:p1", TaskKind::Document, TaskStatus::Passed),
        task_point("document:1001:p2", TaskKind::Document, TaskStatus::Passed),
        task_point("document:1001:p3", TaskKind::Document, TaskStatus::Passed),
    ];
    let run_id = "persist-all-passed-run";
    create_study_run(&env, profile.id, &state, run_id);
    let _ = checkpoint_writes(&env);

    let status = run_study(&env, profile.id, run_id).await;
    assert_eq!(status.state, ContractRunState::Done);
    assert_eq!(read_checkpoint_writes(&env), 1, "连续已通过点只在结束落一次 checkpoint");
    let run = env.open_store().run(run_id).unwrap().unwrap();
    assert_eq!(StudyState::decode(&run.checkpoint).unwrap().current, 3);
}

#[tokio::test]
#[rustfmt::skip]
async fn consecutive_passed_points_persist_once_before_next_executable_point() {
    let env = Env::new("persist-before-pending");
    let profile = env.create_profile("13800004013", NOW);
    let mut state = run_state();
    state.task_points = vec![
        task_point("document:1001:p1", TaskKind::Document, TaskStatus::Passed),
        task_point("document:1001:p2", TaskKind::Document, TaskStatus::Passed),
        task_point("video:1001:v1", TaskKind::Video, TaskStatus::Pending),
    ];
    let run_id = "persist-before-pending-run";
    create_study_run(&env, profile.id, &state, run_id);
    let _ = checkpoint_writes(&env);
    env.push_ok(&format!(r#"{{"status":"success","dtoken":"dtoken-study","duration":{}}}"#, 60));
    env.push_ok(r#"{"isPassed":true,"playTime":60,"duration":60}"#);

    let status = run_study(&env, profile.id, run_id).await;
    assert_eq!(status.state, ContractRunState::Done);
    assert_eq!(read_checkpoint_writes(&env), 2,
        "进入下一可执行点前合并落一次，媒体通过落一次；终点状态已落盘不重复写 checkpoint");
    let run = env.open_store().run(run_id).unwrap().unwrap();
    let checkpoint = StudyState::decode(&run.checkpoint).unwrap();
    assert_eq!(checkpoint.current, 3);
    assert_eq!(checkpoint.task_points[0].status, TaskStatus::Passed);
    assert_eq!(checkpoint.task_points[1].status, TaskStatus::Passed);
    assert_eq!(checkpoint.task_points[2].status, TaskStatus::Passed);
}
