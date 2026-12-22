//! study 三项缺口的离线集成测试：文档 9010 严格恢复、quiz 直链素材入 CAS、quiz 自动 solver。
//! 覆盖：9010 摘要/恢复上限/取图失败失败关闭/只读 isPassed 确认；直链下载成功、非可信域与坏载荷
//! 失败、URL 不入库、旧 checkpoint 字段默认；自动 solver 成功只重做提交前校验并只 POST 一次、
//! HTTP 失败回退人工 challenge、默认 agent 不自动、POST 后未知不调用 solver 也不重放。

use std::collections::{BTreeMap, VecDeque};
use std::io::{Read as _, Write as _};
use std::net::{SocketAddr, TcpListener};
use std::path::PathBuf;
use std::process;
use std::sync::atomic::{AtomicI64, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use serde_json::{json, Value};
use xxt::chaoxing::{encode_cookies, Platform, ReplayReply, ReplayTransport};
use xxt::kernel::config::{Config, HttpSolverConfig, VideoMode};
use xxt::kernel::dispatcher::{CommandRequest, Context, Dispatcher, InvocationSource};
use xxt::kernel::error::KernelError;
use xxt::kernel::gate::{Budget, Gate};
use xxt::kernel::registry::Registry;
use xxt::kernel::secrets::Secrets;
use xxt::kernel::services::RuntimeServices;
use xxt::kernel::solver::SolverChain;
use xxt::kernel::store::{NewProfile, Profile, RunState, Store};
use xxt::kernel::temp::TempRoot;
use xxt::kernel::FixedClock;
use xxt::packs;
use xxt::packs::study::state::{QuizAssetSource, MAX_TASK_RECOVERIES};
use xxt::proto::transport::{BinaryResponse, Response};
use xxt_core::contract::v2::{
    ErrorCode as ContractErrorCode, JobStatus, PauseKind, RunState as ContractRunState,
    SolverAnswerVersion,
};

static NEXT_CASE: AtomicU32 = AtomicU32::new(0);
static NEXT_PROFILE: AtomicI64 = AtomicI64::new(0);
const DOC_OBJECT: &str = "22222222222222222222222222222222";

// 测试壳与 fixture 放在宏内保持紧凑：rustfmt 不重排宏体，行为与逐行展开完全一致。
macro_rules! support {
    () => {
        fn zero_budgets() -> [Budget; 6] {
            [Budget { min_interval_ms: 0, burst: 100, jitter_ms: 0 }; 6]
        }
        struct TestDir { dir: PathBuf }
        impl TestDir {
            fn new(tag: &str) -> Self {
                let dir = std::env::temp_dir().join(format!("xxt-study-media-recovery-{}-{}-{}", process::id(), tag, NEXT_CASE.fetch_add(1, Ordering::SeqCst)));
                let _ = std::fs::remove_dir_all(&dir);
                std::fs::create_dir_all(&dir).unwrap();
                Self { dir }
            }
        }
        impl Drop for TestDir {
            fn drop(&mut self) { let _ = std::fs::remove_dir_all(&self.dir); }
        }
        struct Env { db_path: PathBuf, secrets: Arc<Secrets>, replay: Arc<ReplayTransport>, services: Arc<RuntimeServices>, config: Config, clean_profiles: Mutex<Vec<i64>>, _dir: TestDir }
        impl Env {
            fn new(tag: &str) -> Self { Self::with_config(tag, |_| {}) }
            fn with_config(tag: &str, configure: impl FnOnce(&mut Config)) -> Self {
                let dir = TestDir::new(tag);
                let db_path = dir.dir.join("xxt.db");
                let gate = Arc::new(Gate::new(Store::open(&db_path).unwrap()).with_budgets(zero_budgets()));
                let secrets = Arc::new(Secrets::load_or_create(dir.dir.join("master.key")).unwrap());
                let replay = Arc::new(ReplayTransport::new(Vec::new()));
                let mut config = Config::default();
                config.study.video.mode = VideoMode::Standard;
                configure(&mut config);
                let solvers = Arc::new(SolverChain::from_global_config(&config).unwrap());
                let platform = Arc::new(Platform::new(gate.clone(), secrets.clone(), replay.clone()));
                let services = Arc::new(RuntimeServices::new(gate.clone(), secrets.clone(), solvers, platform));
                Self { _dir: dir, db_path, secrets, replay, services, config, clean_profiles: Mutex::new(Vec::new()) }
            }
            fn open_store(&self) -> Store { Store::open(&self.db_path).unwrap() }
            fn context(&self, now: i64) -> Context {
                Context::new(self.open_store(), TempRoot::new(), Arc::new(FixedClock::new(now)), self.config.clone()).with_services(self.services.clone())
            }
            fn push(&self, reply: ReplayReply) { self.replay.push(reply); }
            fn push_ok(&self, body: &str) {
                self.push(ok(body));
                // 任务卡翻页固定请求 0..=6 共 7 页：合成任务卡后补 6 页空 attachments。
                if body.contains("mArg") { for _ in 0..6 { self.push(ok(&cards_html(""))); } }
            }
            fn push_binary(&self, body: Vec<u8>, content_disposition: Option<&str>) {
                self.push(ReplayReply::BinaryBody { response: BinaryResponse { status: 200, location: None, content_disposition: content_disposition.map(str::to_owned), bytes: 0 }, body });
            }
            fn create_profile(&self, phone: &str, now: i64) -> Profile {
                let mut store = self.open_store();
                let map = BTreeMap::from([("_uid".to_string(), "uid-study".to_string()), ("uf".to_string(), "token-study".to_string())]);
                let cookie_blob_enc = encode_cookies(&self.secrets, phone, &xxt::proto::session::CookieJar::from_map(map)).unwrap();
                let created = store.create_profile(NewProfile { phone: phone.to_string(), name: String::new(), uid: "100000001".to_string(), fid: "678".to_string(), cookie_blob_enc }, now).unwrap();
                let unique = 7_000_000 + i64::from(process::id() % 1000) * 1000 + NEXT_PROFILE.fetch_add(1, Ordering::SeqCst);
                let conn = rusqlite::Connection::open(&self.db_path).unwrap();
                conn.execute("UPDATE profiles SET id = ?1 WHERE id = ?2", rusqlite::params![unique, created.id]).unwrap();
                drop(conn);
                self.clean_profiles.lock().unwrap().push(unique);
                store.profile(unique).unwrap().unwrap()
            }
            fn count(&self, sql: &str) -> i64 { rusqlite::Connection::open(&self.db_path).unwrap().query_row(sql, [], |row| row.get(0)).unwrap() }
            fn event_types(&self, profile_id: i64, run_id: &str, event_type: &str) -> usize {
                self.open_store().events_after(profile_id, 0, Some(run_id), 500).unwrap().iter().filter(|event| event.event_type == event_type).count()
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
        fn ok(body: &str) -> ReplayReply { ReplayReply::Response(Response { status: 200, location: None, body: body.to_string(), set_cookies: Vec::new() }) }
        fn redirect(location: &str) -> ReplayReply { ReplayReply::Response(Response { status: 302, location: Some(location.to_string()), body: String::new(), set_cookies: Vec::new() }) }
        async fn invoke_at(env: &Env, profile_id: Option<i64>, command: &str, args: Value, now: i64) -> Result<Value, KernelError> {
            let mut ctx = env.context(now);
            let mut request = CommandRequest::new(command, args, InvocationSource::Local);
            if let Some(id) = profile_id { request = request.with_profile(id); }
            let dispatcher = Dispatcher::new(Registry::builtin_with(packs::commands()).unwrap());
            dispatcher.invoke(&mut ctx, request).await
        }
        async fn invoke(env: &Env, profile_id: i64, command: &str, args: Value) -> Result<Value, KernelError> {
            invoke_at(env, Some(profile_id), command, args, 1_760_000_000).await
        }
        fn one_course() -> String {
            r#"<!doctype html><html><body><div class="course-card"><a href="https://mooc1.chaoxing.com/visit/stucoursemiddle?courseid=23456789&clazzid=1122334&cpi=99">课程入口</a><span class="course-name" title="数据结构"></span><p class="line2 color3" title="张老师"></p></div></body></html>"#.to_string()
        }
        fn chapter_html(knowledge_ids: &[&str]) -> String {
            let mut html = String::from("<!doctype html><html><body>");
            for id in knowledge_ids { html.push_str(&format!(r#"<div class="chapter_item"><a onclick="toOld('23456789', '{id}', '1122334',0)">章节</a></div>"#)); }
            html.push_str("</body></html>");
            html
        }
        fn cards_html(attachments: &str) -> String {
            format!(r#"<!doctype html><html><body><script>
mArg = ""; try {{ mArg = {{"attachments":[{attachments}]}}; }} catch(e) {{}}
</script></body></html>"#)
        }
        fn push_course_and_chapter(env: &Env) { env.push_ok(&one_course()); env.push_ok(&chapter_html(&["1001"])); }
        fn antispider_png() -> Vec<u8> {
            let mut bytes = vec![0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A];
            bytes.extend_from_slice(b"\x00\x00\x00\rIHDRantispider-test-body");
            bytes
        }
        fn captcha_answer_args(id: &str, answer: &str) -> Value {
            json!({"id": id, "input": {"schema_version": SolverAnswerVersion::AS_STR, "challenge_id": id, "answer": answer}})
        }
        async fn answer_captcha(env: &Env, profile_id: i64, challenge_id: &str, now: i64) {
            env.push(redirect("https://mooc1.chaoxing.com/after-verify"));
            let accepted = invoke_at(env, Some(profile_id), "captcha.answer", captcha_answer_args(challenge_id, "Z9Q7"), now).await.unwrap();
            assert_eq!(accepted["state"], "consumed");
        }
        fn doc_9010_body() -> String { "<html><body>错误码 9010 请完成验证码</body></html>".to_string() }
        fn document_card(jobid: &str, jtoken: &str, passed: Option<bool>) -> String {
            let passed = passed.map(|passed| format!(r#","isPassed":{passed}"#)).unwrap_or_default();
            format!(r#"{{"type":"document","job":true,"jobid":"{jobid}","jtoken":"{jtoken}"{passed},"otherInfo":"nodeId_1001-cpi_100000002","property":{{"module":"insertdoc","objectid":"{DOC_OBJECT}","name":"文档任务点"}}}}"#)
        }
        fn document_job_calls(env: &Env) -> usize {
            env.replay.calls().iter().filter(|call| call.url.contains("/ananas/job/document")).count()
        }
        fn quiz_card(jobid: &str, passed: Option<bool>) -> String {
            let passed = passed.map(|passed| format!(r#","isPassed":{passed}"#)).unwrap_or_default();
            format!(r#"{{"jobid":"{jobid}"{passed},"property":{{"module":"work"}}}}"#)
        }
        fn quiz_choice_html() -> String {
            r#"<!doctype html><html><body>
<form id="submitForm" name="submitForm" action="/mooc-ans/work/addStudentWorkNewWeb" method="post">
<input type="hidden" id="courseId" name="courseId" value="23456789" /><input type="hidden" id="classId" name="classId" value="1122334" /><input type="hidden" id="cpi" name="cpi" value="99" /><input type="hidden" id="workId" name="workRelationId" value="5001" /><input type="hidden" id="answerId" name="workAnswerId" value="0" /><input type="hidden" id="userId" value="1" /><input type="hidden" id="uploadEnc" value="u" /><input type="hidden" id="uploadTimeStamp" value="1" /><input type="hidden" id="uploadtype" value="work" /><input type="hidden" id="enc" value="e" /><input type="hidden" id="workTimesEnc" name="workTimesEnc" value="" /><input type="hidden" id="answerwqbid" name="answerwqbid" value="" /><input type="hidden" id="answertype501" name="answertype501" value="0" /><input type="hidden" id="answer501" name="answer501" value="" />
<h2 class="mark_title">章节测验</h2>
<div class="questionLi" id="question501" typeName="单选题"><h3 class="mark_name"><p>测试题干</p></h3><div class="answerBg"><span data="A" class="num_option">A</span><div class="answer_p"><p>甲</p></div></div><div class="answerBg"><span data="B" class="num_option">B</span><div class="answer_p"><p>乙</p></div></div></div>
</form></body></html>"#.to_string()
        }
        fn choice_answers() -> Value {
            json!({"schema_version": "xxt.answer-set/v1", "answers": [{"qid": "501", "choice": {"option_keys": ["A"]}}]})
        }
        fn quiz_direct_image_html(url: &str) -> String {
            quiz_choice_html().replace("测试题干", &format!(r#"看图选答案 <img src="{url}" alt="figure" />"#))
        }
        fn db_bytes_contains(db_path: &std::path::Path, needle: &str) -> bool {
            let conn = rusqlite::Connection::open(db_path).unwrap();
            let mut find = conn.prepare("SELECT name FROM sqlite_master WHERE type='table'").unwrap();
            let tables: Vec<String> = find.query_map([], |row| row.get(0)).unwrap().map(|row| row.unwrap()).collect();
            for table in tables {
                let mut stmt = conn.prepare(&format!("SELECT * FROM {table}")).unwrap();
                let columns = stmt.column_count();
                let mut rows = stmt.query([]).unwrap();
                while let Some(row) = rows.next().unwrap() {
                    for index in 0..columns {
                        let Ok(value) = row.get_ref(index) else { continue };
                        let text = match value {
                            rusqlite::types::ValueRef::Text(bytes) | rusqlite::types::ValueRef::Blob(bytes) => String::from_utf8_lossy(bytes).into_owned(),
                            _ => continue,
                        };
                        if text.contains(needle) { return true; }
                    }
                }
            }
            false
        }
        fn push_doc(env: &Env, passed: Option<bool>, with_png: bool) {
            env.push_ok(&one_course()); env.push_ok(&chapter_html(&["1001"]));
            env.push_ok(&cards_html(&document_card("7001", "jt-doc", passed))); env.push_ok(&doc_9010_body());
            if with_png { env.push_binary(antispider_png(), None); }
        }
        async fn start_study(env: &Env, profile_id: i64) -> Result<Value, KernelError> {
            invoke(env, profile_id, "study.start", json!({"course": "数据结构"})).await
        }
        async fn resume(env: &Env, profile_id: i64, run_id: &str, now: i64) -> Result<Value, KernelError> {
            invoke_at(env, Some(profile_id), "run.resume", json!({"run": run_id}), now).await
        }
        async fn pending_challenges(env: &Env, profile_id: i64, run_id: &str) -> Value {
            invoke(env, profile_id, "captcha.pending", json!({"run": run_id})).await.unwrap()
        }
        fn challenge_id(pending: &Value) -> String { pending["challenges"][0]["id"].as_str().unwrap().to_string() }
        fn job_status(value: Value) -> JobStatus { serde_json::from_value(value).unwrap() }
        fn submit_calls(env: &Env) -> usize {
            env.replay.calls().iter().filter(|call| call.url.contains("addStudentWorkNewWeb")).count()
        }
        async fn start_quiz_env_with_page(env: &Env, profile_id: i64, page: &str) -> String {
            push_course_and_chapter(env);
            env.push_ok(&cards_html(&quiz_card("5001", None)));
            env.push_ok(page);
            let out = start_study(env, profile_id).await.unwrap();
            let run_id = out["run_id"].as_str().expect("quiz 准备完成返回题目集，其中带 run_id").to_string();
            let run = env.open_store().run(&run_id).unwrap().unwrap();
            assert_eq!(run.state, RunState::Waiting);
            run_id
        }
        async fn answer_quiz(env: &Env, profile_id: i64, run_id: &str, now: i64) -> Value {
            invoke_at(env, Some(profile_id), "study.answer", json!({"run": run_id, "answers": choice_answers()}), now).await.unwrap()
        }
        #[derive(Clone)]
        enum SolverReply { Answer(String), Status(u16) }
        struct MockSolver { addr: SocketAddr, requests: Arc<AtomicU32> }
        impl MockSolver {
            fn start(replies: Vec<SolverReply>) -> Self {
                let listener = TcpListener::bind("127.0.0.1:0").unwrap();
                let addr = listener.local_addr().unwrap();
                let replies = Arc::new(Mutex::new(VecDeque::from(replies)));
                let requests = Arc::new(AtomicU32::new(0));
                let (replies_thread, requests_thread) = (Arc::clone(&replies), Arc::clone(&requests));
                thread::spawn(move || {
                    for stream in listener.incoming() {
                        let Ok(mut stream) = stream else { break };
                        let raw = read_http_request(&mut stream);
                        let body_start = raw.windows(4).position(|window| window == b"\r\n\r\n").map(|pos| pos + 4).unwrap_or(raw.len());
                        let body = String::from_utf8_lossy(&raw[body_start..]).to_string();
                        let request: Value = serde_json::from_str(&body).unwrap_or(Value::Null);
                        requests_thread.fetch_add(1, Ordering::SeqCst);
                        let reply = replies_thread.lock().unwrap().pop_front().unwrap_or_else(|| SolverReply::Answer("DEFAULT1".to_string()));
                        let (status, payload) = match reply {
                            SolverReply::Answer(answer) => (200, json!({"schema_version": "xxt.solver-answer/v1", "challenge_id": request["challenge_id"].as_str().unwrap_or(""), "answer": answer}).to_string()),
                            SolverReply::Status(code) => (code, "{\"error\":\"mock\"}".to_string()),
                        };
                        let response = format!("HTTP/1.1 {status} X\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{payload}", payload.len());
                        let _ = stream.write_all(response.as_bytes());
                        let _ = stream.flush();
                    }
                });
                let _ = replies;
                Self { addr, requests }
            }
            fn url(&self) -> String { format!("http://{}/solve", self.addr) }
            fn request_count(&self) -> usize { self.requests.load(Ordering::SeqCst) as usize }
        }
        fn read_http_request(stream: &mut std::net::TcpStream) -> Vec<u8> {
            stream.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
            let mut data = Vec::new();
            let mut buffer = [0u8; 4096];
            loop {
                match stream.read(&mut buffer) {
                    Ok(0) | Err(_) => break,
                    Ok(read) => data.extend_from_slice(&buffer[..read]),
                }
                if let Some(pos) = data.windows(4).position(|window| window == b"\r\n\r\n") {
                    let header_end = pos + 4;
                    let headers = String::from_utf8_lossy(&data[..header_end]).to_ascii_lowercase();
                    let content_length = headers.lines().find_map(|line| line.strip_prefix("content-length:").and_then(|value| value.trim().parse::<usize>().ok())).unwrap_or(0);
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
        fn configure_http_solver(config: &mut Config, url: String) {
            config.solver.chain = vec!["http:mock".to_string(), "agent".to_string()];
            config.solver.http.insert("mock".to_string(), HttpSolverConfig { url, timeout_ms: 5000, ..HttpSolverConfig::default() });
        }
        struct Harness { env: Env, mock: MockSolver }
        fn solver_harness(tag: &str, replies: Vec<SolverReply>) -> Harness {
            let mock = MockSolver::start(replies);
            let url = mock.url();
            Harness { env: Env::with_config(tag, move |config| configure_http_solver(config, url)), mock }
        }
    };
}
support!();

#[tokio::test]
async fn document_9010_uses_strict_recovery_and_never_replays_same_observation() {
    let env = Env::new("doc-9010-strict");
    let profile = env.create_profile("13800009001", 1_760_000_000);
    push_doc(&env, None, true);
    let status = job_status(start_study(&env, profile.id).await.unwrap());
    assert_eq!(status.state, ContractRunState::Waiting);
    assert_eq!(status.waiting_reason, Some(PauseKind::Captcha));
    assert_eq!(document_job_calls(&env), 1);
    let run = env.open_store().run(&status.run_id).unwrap().unwrap();
    let checkpoint: Value = serde_json::from_str(&run.checkpoint).unwrap();
    assert_eq!(checkpoint["task_points"][0]["recoveries"], 1);
    assert!(checkpoint["task_points"][0]["rejected_observation"].is_string());

    let pending = pending_challenges(&env, profile.id, &status.run_id).await;
    answer_captcha(&env, profile.id, &challenge_id(&pending), 1_760_000_001).await;

    env.push_ok(&cards_html(&document_card("7001", "jt-doc", None)));
    let still = job_status(
        resume(&env, profile.id, &status.run_id, 1_760_000_002)
            .await
            .unwrap(),
    );
    assert_eq!(still.state, ContractRunState::Waiting);
    assert_eq!(still.waiting_reason, Some(PauseKind::Rate));
    assert_eq!(still.not_before, Some(1_760_000_062));
    assert_eq!(document_job_calls(&env), 1);

    env.push_ok(&cards_html(&document_card("7001", "jt-doc", None)));
    let err = resume(&env, profile.id, &status.run_id, 1_760_000_063)
        .await
        .unwrap_err();
    assert_eq!(err.code(), ContractErrorCode::Conflict);
    assert_eq!(document_job_calls(&env), 1);
    let run = env.open_store().run(&status.run_id).unwrap().unwrap();
    assert_eq!(run.state, RunState::Failed);
    let checkpoint: Value = serde_json::from_str(&run.checkpoint).unwrap();
    assert_eq!(checkpoint["task_points"][0]["status"], "pending");
    assert_eq!(
        checkpoint["task_points"][0]["recoveries"],
        MAX_TASK_RECOVERIES
    );
}

#[tokio::test]
async fn document_captcha_image_failure_is_fail_closed_and_passed_card_is_read_only() {
    let failed = Env::new("doc-image-fail");
    let fail_profile = failed.create_profile("13800009002", 1_760_000_000);
    push_doc(&failed, None, false);
    let err = start_study(&failed, fail_profile.id).await.unwrap_err();
    assert_eq!(err.code(), ContractErrorCode::Conflict);
    let run = failed
        .open_store()
        .recent_runs(fail_profile.id, 10)
        .unwrap()
        .into_iter()
        .next()
        .unwrap();
    assert_eq!(run.state, RunState::Failed);
    assert_eq!(document_job_calls(&failed), 1);
    assert_eq!(failed.count("SELECT COUNT(*) FROM captchas"), 0);
    assert_eq!(
        failed.event_types(fail_profile.id, &run.id, "challenge.pending"),
        0
    );

    let env = Env::new("doc-readonly-passed");
    let profile = env.create_profile("13800009003", 1_760_000_000);
    push_doc(&env, None, true);
    let status = job_status(start_study(&env, profile.id).await.unwrap());
    let pending = pending_challenges(&env, profile.id, &status.run_id).await;
    answer_captcha(&env, profile.id, &challenge_id(&pending), 1_760_000_001).await;
    env.push_ok(&cards_html(&document_card("7001", "jt-doc", Some(true))));
    let done = job_status(
        resume(&env, profile.id, &status.run_id, 1_760_000_002)
            .await
            .unwrap(),
    );
    assert_eq!(done.state, ContractRunState::Done);
    assert_eq!(
        document_job_calls(&env),
        1,
        "通过卡片只读确认，不重发完成上报"
    );
    assert_eq!(done.result.as_ref().unwrap()["passed"], 1);
}

#[tokio::test]
async fn quiz_direct_url_asset_is_downloaded_to_cas_and_materialized_without_url_leak() {
    let env = Env::new("quiz-direct-url");
    let profile = env.create_profile("13800009004", 1_760_000_000);
    let secret = "SIGNEDSECRET_quiz_direct";
    let url = format!("https://mooc1.chaoxing.com/mooc-ans/img?token={secret}&x=1");
    let bytes = antispider_png();
    push_course_and_chapter(&env);
    env.push_ok(&cards_html(&quiz_card("5001", None)));
    env.push_ok(&quiz_direct_image_html(&url));
    env.push_binary(bytes.clone(), Some("figure.png"));

    let out = start_study(&env, profile.id).await.unwrap();
    let run_id = out["run_id"]
        .as_str()
        .expect("quiz 准备完成返回题目集，其中带 run_id")
        .to_string();
    let run = env.open_store().run(&run_id).unwrap().unwrap();
    assert_eq!(run.state, RunState::Waiting);
    let checkpoint: Value = serde_json::from_str(&run.checkpoint).unwrap();
    let asset = &checkpoint["quiz"]["assets"][0];
    assert!(asset.get("objectid").is_none());
    assert!(asset["sha256"].is_string());
    assert_eq!(asset["bytes"], bytes.len() as u64);
    assert_eq!(asset["mime"], "image/png");
    assert!(!run.checkpoint.contains(secret));
    assert!(!db_bytes_contains(&env.db_path, secret));

    let calls_before = env.replay.calls().len();
    let manifest = invoke(&env, profile.id, "study.files", json!({"run": run_id}))
        .await
        .unwrap();
    assert!(!manifest.to_string().contains(secret));
    assert_eq!(manifest["stats"]["requested"], 1);
    assert_eq!(manifest["stats"]["materialized"], 1);
    let item = &manifest["assets"][0];
    assert_eq!(item["source"], "direct_url");
    assert_eq!(item["status"], "materialized");
    assert_eq!(item["mime"], "image/png");
    assert_eq!(item["bytes"], bytes.len() as u64);
    assert_eq!(item["sha256"], asset["sha256"]);
    let path = item["path"].as_str().expect("本地 CLI 输出 CAS 路径");
    assert_eq!(std::fs::read(path).unwrap(), bytes);
    assert_eq!(env.replay.calls().len(), calls_before, "物化不再下载直链");

    let again = invoke(&env, profile.id, "study.files", json!({"run": run_id}))
        .await
        .unwrap();
    assert_eq!(again["assets"][0]["sha256"], item["sha256"]);
    assert_eq!(env.replay.calls().len(), calls_before);
}

type RejectCase<'a> = (
    &'a str,
    &'a str,
    &'a str,
    &'a str,
    Option<&'a [u8]>,
    ContractErrorCode,
);

#[tokio::test]
async fn direct_quiz_asset_rejects_untrusted_url_and_bad_payload_without_leak() {
    let cases: [RejectCase; 2] = [
        (
            "quiz-direct-url-reject",
            "13800009005",
            "https://evil.example/asset.png?token=SIGNEDSECRET_badurl",
            "SIGNEDSECRET_badurl",
            None,
            ContractErrorCode::ValidationFailed,
        ),
        (
            "quiz-direct-url-bad-payload",
            "13800009006",
            "https://mooc1.chaoxing.com/mooc-ans/img?token=SIGNEDSECRET_badpayload",
            "SIGNEDSECRET_badpayload",
            Some(b"<html>not an image</html>"),
            ContractErrorCode::Transport,
        ),
    ];
    for (tag, phone, url, secret, payload, code) in cases {
        let env = Env::new(tag);
        let profile = env.create_profile(phone, 1_760_000_000);
        push_course_and_chapter(&env);
        env.push_ok(&cards_html(&quiz_card("5001", None)));
        env.push_ok(&quiz_direct_image_html(url));
        if let Some(payload) = payload {
            env.push_binary(payload.to_vec(), None);
        }
        let err = start_study(&env, profile.id).await.unwrap_err();
        assert_eq!(err.code(), code, "{tag}");
        assert!(!err.to_string().contains(secret), "{tag}");
        assert!(!err.to_string().contains("evil.example"), "{tag}");
        assert!(!db_bytes_contains(&env.db_path, secret), "{tag}");
    }
}

#[test]
fn legacy_asset_checkpoint_fields_default_and_direct_asset_roundtrip() {
    let old: QuizAssetSource = serde_json::from_str(&format!(
        r#"{{"id":"a1","qid":"501","role":"stem_image","objectid":"{DOC_OBJECT}","filename":"q.png"}}"#
    ))
    .unwrap();
    assert_eq!(old.objectid.as_deref(), Some(DOC_OBJECT));
    assert!(old.sha256.is_none());
    assert!(old.bytes.is_none());
    assert!(old.mime.is_none());

    let direct = QuizAssetSource {
        id: "a2".to_string(),
        qid: "502".to_string(),
        child_id: None,
        option_key: None,
        role: old.role,
        objectid: None,
        sha256: Some("ab".repeat(32)),
        bytes: Some(123),
        mime: Some("image/png".to_string()),
        filename: Some("figure.png".to_string()),
    };
    let value = serde_json::to_value(&direct).unwrap();
    assert!(value.get("objectid").is_none());
    let back: QuizAssetSource = serde_json::from_value(value).unwrap();
    assert_eq!(back.sha256, direct.sha256);
    assert_eq!(back.bytes, Some(123));
    assert_eq!(back.mime.as_deref(), Some("image/png"));
}

#[tokio::test]
async fn quiz_auto_solver_success_consumes_and_retries_validate_once_without_replaying_post() {
    let harness = solver_harness(
        "quiz-auto-success",
        vec![SolverReply::Answer("ANSQUIZ1".to_string())],
    );
    let (env, mock) = (&harness.env, &harness.mock);
    let profile = env.create_profile("13800009007", 1_760_000_000);
    let run_id = start_quiz_env_with_page(env, profile.id, &quiz_choice_html()).await;
    env.push_ok(&quiz_choice_html());
    env.push_ok(r#"{"status":2}"#);
    env.push_binary(antispider_png(), None);
    env.push(redirect("https://mooc1.chaoxing.com/after-verify"));
    env.push_ok(&quiz_choice_html());
    env.push_ok(r#"{"status":3}"#);
    env.push_ok(r#"{"status":true}"#);
    env.push_ok(&cards_html(&quiz_card("5001", Some(true))));

    let status = job_status(answer_quiz(env, profile.id, &run_id, 1_760_000_002).await);
    assert_eq!(status.state, ContractRunState::Done);
    assert_eq!(mock.request_count(), 1);
    assert_eq!(
        submit_calls(env),
        1,
        "自动过验证只重试提交前校验，只 POST 一次"
    );
    assert_eq!(env.event_types(profile.id, &run_id, "challenge.pending"), 1);
    assert!(!db_bytes_contains(&env.db_path, "ANSQUIZ1"));
    assert!(!db_bytes_contains(&env.db_path, "Z9Q7"));
}

#[tokio::test]
async fn quiz_auto_solver_http_failure_falls_back_to_manual_challenge() {
    let harness = solver_harness("quiz-auto-fallback", vec![SolverReply::Status(500)]);
    let (env, mock) = (&harness.env, &harness.mock);
    let profile = env.create_profile("13800009008", 1_760_000_000);
    let run_id = start_quiz_env_with_page(env, profile.id, &quiz_choice_html()).await;
    env.push_ok(&quiz_choice_html());
    env.push_ok(r#"{"status":2}"#);
    env.push_binary(antispider_png(), None);

    let status = job_status(answer_quiz(env, profile.id, &run_id, 1_760_000_002).await);
    assert_eq!(status.state, ContractRunState::Waiting);
    assert_eq!(status.waiting_reason, Some(PauseKind::Captcha));
    assert_eq!(mock.request_count(), 1);
    assert_eq!(env.count("SELECT COUNT(*) FROM captchas"), 1);
    let pending = pending_challenges(env, profile.id, &run_id).await;
    assert_eq!(pending["challenges"].as_array().unwrap().len(), 1);
    assert_eq!(submit_calls(env), 0);
}

#[tokio::test]
async fn quiz_default_agent_solver_does_not_auto_solve() {
    let env = Env::new("quiz-default-agent");
    let profile = env.create_profile("13800009009", 1_760_000_000);
    let run_id = start_quiz_env_with_page(&env, profile.id, &quiz_choice_html()).await;
    env.push_ok(&quiz_choice_html());
    env.push_ok(r#"{"status":2}"#);
    env.push_binary(antispider_png(), None);

    let status = job_status(answer_quiz(&env, profile.id, &run_id, 1_760_000_002).await);
    assert_eq!(status.state, ContractRunState::Waiting);
    assert_eq!(status.waiting_reason, Some(PauseKind::Captcha));
    assert_eq!(env.count("SELECT COUNT(*) FROM captchas"), 1);
    let pending = pending_challenges(&env, profile.id, &run_id).await;
    assert_eq!(pending["challenges"][0]["state"], "pending");
    assert_eq!(env.count("SELECT COUNT(*) FROM write_intents"), 0);
}

#[tokio::test]
async fn quiz_post_submit_unknown_never_invokes_solver_or_replays() {
    let harness = solver_harness(
        "quiz-post-unknown",
        vec![SolverReply::Answer("ANSQUIZ2".to_string())],
    );
    let (env, mock) = (&harness.env, &harness.mock);
    let profile = env.create_profile("13800009010", 1_760_000_000);
    let run_id = start_quiz_env_with_page(env, profile.id, &quiz_choice_html()).await;
    env.push_ok(&quiz_choice_html());
    env.push_ok(r#"{"status":3}"#);
    env.push_ok("oops not json");

    let status = job_status(answer_quiz(env, profile.id, &run_id, 1_760_000_002).await);
    assert_eq!(status.state, ContractRunState::Failed);
    assert_eq!(mock.request_count(), 0, "POST 后不得自动调用 solver");
    assert_eq!(submit_calls(env), 1, "已发出的 POST 不得重放");
    assert_eq!(env.count("SELECT COUNT(*) FROM write_intents"), 1);
    assert_eq!(
        env.count("SELECT COUNT(*) FROM write_intents WHERE state = 'unknown'"),
        1
    );
    assert!(!db_bytes_contains(&env.db_path, "ANSQUIZ2"));
}
