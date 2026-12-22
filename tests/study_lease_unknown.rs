//! 第二轮真实刷课暴露的两类阻塞缺陷回归：长 discovery 租约续期与接管，
//! 以及未知/hyperlink/live 任务点不阻塞同课程其余任务点。全部离线回放，不联网。

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process;
use std::sync::atomic::{AtomicI64, AtomicU32, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{json, Value};
use xxt::chaoxing::{encode_cookies, AuthorizedTransport, Platform, ReplayReply, ReplayTransport};
use xxt::kernel::command::BoxFuture;
use xxt::kernel::config::{Config, VideoMode};
use xxt::kernel::dispatcher::{CommandRequest, Context, Dispatcher, InvocationSource};
use xxt::kernel::error::KernelError;
use xxt::kernel::gate::{AuthorizedRequest, Budget, Gate};
use xxt::kernel::registry::Registry;
use xxt::kernel::secrets::Secrets;
use xxt::kernel::services::RuntimeServices;
use xxt::kernel::solver::SolverChain;
#[rustfmt::skip]
use xxt::kernel::store::{NewProfile, Profile, RunState as StoreRunState, Store, WaitingReason as StoreWaiting};
use xxt::kernel::temp::TempRoot;
use xxt::kernel::Clock;
use xxt::packs;
use xxt::packs::control::run_worker;
#[rustfmt::skip]
use xxt::packs::study::state::{StudyPhase, StudyState, TaskBlockReason::TaskKindUnsupported as Unsupported, TaskKind, TaskKind::*, TaskPoint, TaskStatus, TaskStatus::{Passed, Pending}};
use xxt::packs::study::{run_study_with, Sleeper, StudyOptions};
use xxt::proto::parse::cards::parse_knowledge_cards;
use xxt::proto::session::CookieJar;
use xxt::proto::transport::{Request, Response};
use xxt::proto::ProtoError;
#[rustfmt::skip]
use xxt_core::contract::v2::{ErrorCode, JobStatus, PauseKind::{Manual, Rate}, RunState as ContractRunState};

const NOW: i64 = 1_760_000_000;
const RUNNING_ID_SQL: &str = "SELECT id FROM runs WHERE state = 'running' LIMIT 1";
const PROFILE_ID_SQL: &str = "UPDATE profiles SET id = ?1 WHERE id = ?2";
static NEXT_CASE: AtomicU32 = AtomicU32::new(0);
static NEXT_PROFILE: AtomicI64 = AtomicI64::new(0);

#[rustfmt::skip]
fn zero_budgets() -> [Budget; 6] {
    let budget = Budget { min_interval_ms: 0, burst: 100, jitter_ms: 0 };
    [budget; 6]
}
#[rustfmt::skip]
fn exec_at(db: &Path, sql: &str, params: impl rusqlite::Params) {
    rusqlite::Connection::open(db).unwrap().execute(sql, params).unwrap();
}
fn exec(env: &Env, sql: &str, params: impl rusqlite::Params) {
    exec_at(&env.db_path, sql, params);
}
#[rustfmt::skip]
fn exec_batch(env: &Env, sql: &str) {
    rusqlite::Connection::open(&env.db_path).unwrap().execute_batch(sql).unwrap();
}
fn query_one<T: rusqlite::types::FromSql>(env: &Env, sql: &str) -> T {
    let conn = rusqlite::Connection::open(&env.db_path).unwrap();
    conn.query_row(sql, [], |row| row.get(0)).unwrap()
}

struct TestDir(PathBuf);
#[rustfmt::skip]
impl TestDir {
    fn new(tag: &str) -> Self {
        let path = std::env::temp_dir().join(format!("xxt-study-lease-unknown-{}-{tag}-{}",
            process::id(), NEXT_CASE.fetch_add(1, Ordering::SeqCst)));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).unwrap();
        Self(path)
    }
}
#[rustfmt::skip]
impl Drop for TestDir {
    fn drop(&mut self) { let _ = std::fs::remove_dir_all(&self.0); }
}

struct TestClock(Arc<AtomicI64>);
#[rustfmt::skip]
impl Clock for TestClock {
    fn now_unix(&self) -> i64 { self.0.load(Ordering::SeqCst) }
}

/// 模拟租约被他人接管：把 running run 的 owner 改为 intruder。
fn steal_lease(db_path: &Path, until: i64) {
    exec_at(db_path, STEAL_SQL, rusqlite::params![until]);
}
const STEAL_SQL: &str =
    "UPDATE runs SET lease_owner = 'intruder', lease_until = ?1 WHERE state = 'running'";

/// 可推进时钟的回放传输：指定任务卡翻页时推进时钟或模拟租约被接管。
struct TestTransport {
    inner: Arc<ReplayTransport>,
    clock: Arc<AtomicI64>,
    card_step_secs: i64,
    steal_at_card: Option<usize>,
    slow_page_secs: i64,
    db_path: Option<PathBuf>,
    cards_seen: AtomicUsize,
}
#[rustfmt::skip]
impl AuthorizedTransport for TestTransport {
    fn send<'a>(&'a self, request: AuthorizedRequest<Request>) -> BoxFuture<'a, Result<Response, ProtoError>> {
        Box::pin(async move {
            let is_cards = request.request().url.ends_with("/mooc-ans/knowledge/cards");
            let mut seen = 0usize;
            if is_cards {
                seen = self.cards_seen.fetch_add(1, Ordering::SeqCst) + 1;
                if self.steal_at_card == Some(seen) {
                    let path = self.db_path.as_ref().expect("steal 需要 db_path");
                    steal_lease(path, self.clock.load(Ordering::SeqCst) + 60);
                }
            }
            if is_cards && seen == 1 && self.slow_page_secs > 0 {
                for _ in 0..self.slow_page_secs / 2 {
                    self.clock.fetch_add(2, Ordering::SeqCst);
                    tokio::time::sleep(Duration::from_secs(2)).await;
                }
            }
            let result = self.inner.send(request).await;
            if is_cards && self.card_step_secs > 0 {
                self.clock.fetch_add(self.card_step_secs, Ordering::SeqCst);
            }
            result
        })
    }
}

struct Env {
    db_path: PathBuf,
    secrets: Arc<Secrets>,
    replay: Arc<ReplayTransport>,
    services: Arc<RuntimeServices>,
    config: Config,
    clock: Arc<AtomicI64>,
    _dir: TestDir,
}
#[rustfmt::skip]
impl Env {
    fn new(tag: &str) -> Self { Self::with(tag, 0, None, 0) }
    fn with(tag: &str, card_step_secs: i64, steal_at_card: Option<usize>, slow_page_secs: i64) -> Self {
        let dir = TestDir::new(tag); let db_path = dir.0.join("xxt.db"); let _ = Store::open(&db_path).unwrap();
        let mut config = Config::default();
        config.study.video.mode = VideoMode::Standard;
        let gate = Arc::new(Gate::new(Store::open(&db_path).unwrap()).with_budgets(zero_budgets()));
        let secrets = Arc::new(Secrets::load_or_create(dir.0.join("master.key")).unwrap());
        let replay = Arc::new(ReplayTransport::new(Vec::new()));
        let clock = Arc::new(AtomicI64::new(NOW));
        let transport = Arc::new(TestTransport {
            inner: replay.clone(), clock: clock.clone(), card_step_secs, steal_at_card,
            slow_page_secs, db_path: steal_at_card.map(|_| db_path.clone()),
            cards_seen: AtomicUsize::new(0),
        });
        let solvers = Arc::new(SolverChain::from_global_config(&config).unwrap());
        let platform = Arc::new(Platform::new(gate.clone(), secrets.clone(), transport)); let services = Arc::new(RuntimeServices::new(gate, secrets.clone(), solvers, platform));
        Self { _dir: dir, db_path, secrets, replay, services, config, clock }
    }
    fn open_store(&self) -> Store { Store::open(&self.db_path).unwrap() }
    fn context(&self) -> Context { self.context_with_clock(Arc::new(TestClock(self.clock.clone()))) }
    fn context_with_clock(&self, clock: Arc<dyn Clock>) -> Context {
        Context::new(self.open_store(), TempRoot::new(), clock, self.config.clone())
            .with_services(self.services.clone())
    }
    fn profile(&self, phone: &str) -> Profile {
        let mut store = self.open_store();
        let map = BTreeMap::from([("_uid".to_string(), "uid-study".to_string()), ("uf".to_string(), "token-study".to_string())]);
        let cookie_blob_enc = encode_cookies(&self.secrets, phone, &CookieJar::from_map(map)).unwrap();
        let created = store.create_profile(NewProfile {
            phone: phone.to_string(), name: String::new(), uid: "100000001".to_string(),
            fid: "678".to_string(), cookie_blob_enc,
        }, NOW).unwrap();
        let unique = 8_000_000 + i64::from(process::id() % 1000) * 1000
            + NEXT_PROFILE.fetch_add(1, Ordering::SeqCst);
        exec(self, PROFILE_ID_SQL, rusqlite::params![unique, created.id]);
        self.open_store().profile(unique).unwrap().unwrap()
    }
    fn push_ok(&self, body: &str) {
        self.replay.push(ReplayReply::Response(Response { status: 200, location: None, body: body.to_string(), set_cookies: Vec::new() }));
    }
    fn push_cards_with_tail(&self, attachments: &str) {
        self.push_ok(&cards_html(attachments));
        for _ in 0..6 { self.push_ok(&cards_html("")); }
    }
}

#[rustfmt::skip]
async fn invoke(env: &Env, profile_id: i64, command: &str, args: Value) -> Result<Value, KernelError> {
    let mut ctx = env.context();
    let request = CommandRequest::new(command, args, InvocationSource::Local).with_profile(profile_id);
    let dispatcher = Dispatcher::new(Registry::builtin_with(packs::commands()).unwrap());
    dispatcher.invoke(&mut ctx, request).await
}
#[rustfmt::skip]
async fn invoke_status(env: &Env, profile_id: i64, command: &str, args: Value) -> JobStatus {
    serde_json::from_value(invoke(env, profile_id, command, args).await.unwrap()).unwrap()
}
#[rustfmt::skip]
async fn start_status(env: &Env, profile_id: i64) -> JobStatus {
    invoke_status(env, profile_id, "study.start", json!({"course": "数据结构"})).await
}
#[rustfmt::skip]
async fn resume_status(env: &Env, profile_id: i64, run_id: &str) -> JobStatus {
    invoke_status(env, profile_id, "run.resume", json!({"run": run_id})).await
}
#[rustfmt::skip]
async fn start_detached(env: &Env, profile_id: i64) -> JobStatus {
    env.push_ok(&one_course());
    invoke_status(env, profile_id, "study.start", json!({"course": "数据结构", "detach": true})).await
}
#[rustfmt::skip]
async fn worker_status(env: &Env, run_id: &str) -> JobStatus {
    let mut ctx = env.context();
    run_worker(&mut ctx, run_id).await.unwrap()
}
#[rustfmt::skip]
async fn start_card_study(tag: &str, phone: &str, attachments: &str) -> (Env, Profile, JobStatus) {
    let env = Env::new(tag);
    let profile = env.profile(phone);
    env.push_ok(&one_course());
    env.push_ok(&chapter_html(&["1001"]));
    env.push_cards_with_tail(attachments);
    env.push_ok(r#"{"status":true,"msg":"ok"}"#);
    let status = start_status(&env, profile.id).await;
    (env, profile, status)
}
#[rustfmt::skip]
async fn start_video_detached(env: &Env, profile_id: i64, object: &str, jobid: &str, dtoken: &str) -> String {
    let run_id = start_detached(env, profile_id).await.run_id;
    env.push_ok(&chapter_html(&["1001"]));
    env.push_cards_with_tail(&video_card(object, jobid, 60));
    env.push_ok(&media_status_json(dtoken, 60));
    run_id
}
#[rustfmt::skip]
async fn detach_with_checkpoint(env: &Env, profile_id: i64, checkpoint: &str) -> String {
    let run_id = start_detached(env, profile_id).await.run_id;
    exec(env, "UPDATE runs SET checkpoint = ?1 WHERE id = ?2", rusqlite::params![checkpoint, run_id]);
    run_id
}
#[rustfmt::skip]
fn assert_done(env: &Env, status: &JobStatus) {
    assert_eq!(status.state, ContractRunState::Done);
    let run = env.open_store().run(&status.run_id).unwrap().unwrap();
    assert_eq!(run.state, StoreRunState::Done);
    assert_eq!(run.lease_owner, None);
}
#[rustfmt::skip]
fn assert_waiting_result(status: &JobStatus, passed: u64, total: u64, blocked: u64) {
    assert_eq!(status.state, ContractRunState::Waiting);
    assert_eq!(status.waiting_reason, Some(Manual));
    let result = status.result.as_ref().unwrap();
    assert_eq!(result["passed"], passed);
    assert_eq!(result["total"], total);
    assert_eq!(result["blocked"], blocked);
}
fn running_run_id(env: &Env) -> String {
    query_one(env, RUNNING_ID_SQL)
}
#[rustfmt::skip]
fn event_types(env: &Env, profile_id: i64, run_id: &str) -> Vec<String> {
    env.open_store().events_after(profile_id, 0, Some(run_id), 100).unwrap().into_iter().map(|event| event.event_type).collect()
}
#[rustfmt::skip]
fn expire_lease(env: &Env, run_id: &str) {
    exec(env, "UPDATE runs SET lease_owner = 'old-worker', lease_until = ?1 WHERE id = ?2", rusqlite::params![NOW - 1, run_id]);
}

#[rustfmt::skip]
fn one_course() -> String {
    r#"<!doctype html><html><body><div class="course-card"><a href="https://mooc1.chaoxing.com/visit/stucoursemiddle?courseid=23456789&clazzid=1122334&cpi=99">课程入口</a><span class="course-name" title="数据结构"></span><p class="line2 color3" title="张老师"></p></div></body></html>"#.to_string()
}
#[rustfmt::skip]
fn chapter_html(ids: &[&str]) -> String {
    let body: String = ids.iter().map(|id| format!(r#"<div class="chapter_item"><a onclick="toOld('23456789', '{id}', '1122334',0)">章节</a></div>"#)).collect();
    format!("<!doctype html><html><body>{body}</body></html>")
}
#[rustfmt::skip]
fn cards_html(attachments: &str) -> String {
    format!(r#"<!doctype html><html><body><script>
mArg = ""; try {{ mArg = {{"attachments":[{attachments}]}}; }} catch(e) {{}}
</script></body></html>"#)
}
#[rustfmt::skip]
fn document_card(jobid: &str, jtoken: &str) -> String {
    format!(r#"{{"type":"document","job":true,"jobid":"{jobid}","jtoken":"{jtoken}","otherInfo":"nodeId_1001-cpi_99","property":{{"module":"insertdoc","objectid":"docobj-{jobid}"}}}}"#)
}
#[rustfmt::skip]
fn job_flag(job: Option<bool>) -> &'static str {
    match job { Some(true) => r#""job":true,"#, Some(false) => r#""job":false,"#, None => "" }
}
#[rustfmt::skip]
fn job_card(kind: &str, job: Option<bool>, jobid: &str, object: &str, module: &str) -> String {
    format!(r#"{{"type":"{kind}",{}"jobid":"{jobid}","objectId":"{object}","property":{{"module":"{module}"}}}}"#, job_flag(job))
}
#[rustfmt::skip]
fn hyperlink_card(job: Option<bool>) -> String { job_card("hyperlink", job, "link-1", "link-obj", "hyperlink") }
#[rustfmt::skip]
fn live_card(job: Option<bool>) -> String { job_card("live", job, "live-1", "live-obj", "insertlive") }
#[rustfmt::skip]
fn unknown_card(job: Option<bool>) -> String { job_card("future", job, "future-1", "future-obj", "future_module") }
#[rustfmt::skip]
fn call_count(env: &Env, matches: impl Fn(&str) -> bool) -> usize {
    env.replay.calls().into_iter().filter(|call| matches(&call.url)).count()
}
#[rustfmt::skip]
fn card_calls(env: &Env) -> usize { call_count(env, |url| url.ends_with("/mooc-ans/knowledge/cards")) }
#[rustfmt::skip]
fn media_report_calls(env: &Env) -> usize { call_count(env, |url| url.contains("/multimedia/log/")) }
#[rustfmt::skip]
fn video_card(object: &str, jobid: &str, duration: u32) -> String {
    format!(r#"{{"job":true,"objectId":"{object}","jobid":"{jobid}","otherInfo":"nodeId_1001-cpi_99","property":{{"module":"insertvideo","duration":{duration}}}}}"#)
}
fn media_status_json(dtoken: &str, duration: u32) -> String {
    format!(r#"{{"status":"success","dtoken":"{dtoken}","duration":{duration}}}"#)
}
#[rustfmt::skip]
fn legacy_video_checkpoint(object: &str, jobid: &str, playing: u32, reports: u32) -> String {
    json!({
        "version": 1,
        "course": {"course_id": "23456789", "clazz_id": "1122334", "cpi": "99", "name": "数据结构"},
        "phase": "run",
        "task_points": [{"key": format!("video:1001:{jobid}"), "kind": "video", "knowledge_id": "1001",
            "object_id": object, "jobid": jobid, "other_info": "nodeId_1001-cpi_99",
            "duration_secs": 60, "status": "pending", "playing_secs": playing, "reports": reports}],
        "current": 0, "quiz": null
    }).to_string()
}

/// 可推进注入时钟的 Sleeper：按秒推进测试时钟，并可在等待开始时模拟租约被他人接管。
#[rustfmt::skip]
struct AdvancingSleeper { clock: Arc<AtomicI64>, db_path: Option<PathBuf>, steal: bool, waits: Mutex<Vec<u32>> }
#[rustfmt::skip]
impl AdvancingSleeper {
    fn new(clock: Arc<AtomicI64>, db_path: Option<PathBuf>, steal: bool) -> Self {
        Self { clock, db_path, steal, waits: Mutex::new(Vec::new()) }
    }
    fn waits(&self) -> Vec<u32> { self.waits.lock().unwrap().clone() }
}
#[rustfmt::skip]
impl Sleeper for AdvancingSleeper {
    fn sleep<'a>(&'a self, secs: u32) -> BoxFuture<'a, ()> {
        self.waits.lock().unwrap().push(secs);
        let (clock, db_path, steal) = (self.clock.clone(), self.db_path.clone(), self.steal);
        Box::pin(async move {
            for step in 0..secs {
                tokio::time::sleep(Duration::from_secs(1)).await;
                let now = clock.fetch_add(1, Ordering::SeqCst) + 1;
                if steal && step == 0 { steal_lease(db_path.as_ref().unwrap(), now + 120); }
            }
        })
    }
}

/// 委托测试时钟并统计读取次数：用于断言 run 结束后没有残留心跳任务。
#[rustfmt::skip]
struct CountingClock { inner: TestClock, reads: Arc<AtomicUsize> }
#[rustfmt::skip]
impl Clock for CountingClock {
    fn now_unix(&self) -> i64 { self.reads.fetch_add(1, Ordering::SeqCst); self.inner.now_unix() }
}

/// 随 tokio 虚拟时间推进的注入时钟：配合 `start_paused` 与默认 TokioSleeper 测真实等待路径。
#[rustfmt::skip]
struct PausedClock { base: i64, start: tokio::time::Instant }
#[rustfmt::skip]
impl PausedClock {
    fn new(base: i64) -> Self { Self { base, start: tokio::time::Instant::now() } }
}
#[rustfmt::skip]
impl Clock for PausedClock {
    fn now_unix(&self) -> i64 { self.base + i64::try_from(self.start.elapsed().as_secs()).unwrap_or(0) }
}

#[tokio::test(start_paused = true)]
async fn slow_discovery_renews_lease_past_worker_ttl_and_completes() {
    // 多页慢翻页每页 4s 累计超过 15s 租约；单页慢请求首张 cards 页耗时 20s 虚拟时间。
    for (tag, phone, step, slow_page, expected_cards) in [
        ("slow-discovery", "13800010001", 4i64, 0i64, Some(7usize)),
        ("slow-single-page", "13800010010", 0, 20, None),
    ] {
        let env = Env::with(tag, step, None, slow_page);
        let profile = env.profile(phone);
        env.push_ok(&one_course());
        env.push_ok(&chapter_html(&["1001"]));
        if slow_page > 0 {
            env.push_cards_with_tail(&document_card("7001", "jt-doc"));
        } else {
            env.push_ok(&cards_html(&document_card("7001", "jt-doc")));
            for num in 1..=6 {
                env.push_ok(&cards_html(&format!(
                    r#"{{"type":"document","job":false,"jobid":"noise-{num}","property":{{"module":"insertdoc"}}}}"#
                )));
            }
        }
        env.push_ok(r#"{"status":true,"msg":"ok"}"#);
        let started = env.clock.load(Ordering::SeqCst);
        let status = start_status(&env, profile.id).await;
        assert_eq!(status.result.as_ref().unwrap()["passed"], 1, "tag={tag}");
        if let Some(cards) = expected_cards {
            assert_eq!(status.result.as_ref().unwrap()["total"], 1);
            assert_eq!(card_calls(&env), cards);
        }
        #[rustfmt::skip]
        let msg = if slow_page > 0 { "单页等待必须实际超过 15s 租约" } else { "合成慢翻页必须实际超过 15s 租约" };
        assert!(env.clock.load(Ordering::SeqCst) - started > 15, "{msg}");
        assert_done(&env, &status);
    }
}

#[tokio::test(start_paused = true)]
async fn takeover_during_discovery_or_slow_page_loses_lease() {
    for (tag, phone, at_card, slow_secs, expected_cards, elapsed_limit) in [
        ("lease-steal", "13800010002", 2usize, 0i64, 2usize, None),
        ("slow-page-steal", "13800010011", 1, 20, 0, Some(20)),
    ] {
        let env = Env::with(tag, 0, Some(at_card), slow_secs);
        let profile = env.profile(phone);
        env.push_ok(&one_course());
        env.push_ok(&chapter_html(&["1001"]));
        env.push_cards_with_tail(&document_card("7001", "jt-doc"));
        let started = env.clock.load(Ordering::SeqCst);
        #[rustfmt::skip]
        let err = invoke(&env, profile.id, "study.start", json!({"course": "数据结构"})).await.unwrap_err();
        assert_eq!(err.code(), ErrorCode::Conflict, "tag={tag}");
        let elapsed = env.clock.load(Ordering::SeqCst) - started;
        if let Some(limit) = elapsed_limit {
            #[rustfmt::skip]
            assert!(elapsed > 0 && elapsed < limit, "租约丢失后立即取消慢请求，实际推进 {elapsed}s");
        }
        #[rustfmt::skip]
        let cards_msg = if slow_secs > 0 { "慢请求被取消，未把任务卡请求发到响应层" } else { "续租失败后停止翻页，不再请求后续页" };
        assert_eq!(card_calls(&env), expected_cards, "{cards_msg} (tag={tag})");
        let run_id = running_run_id(&env);
        let run = env.open_store().run(&run_id).unwrap().unwrap();
        assert_eq!(run.state, StoreRunState::Running);
        assert_eq!(run.lease_owner.as_deref(), Some("intruder"));
        if elapsed_limit.is_none() {
            let state = StudyState::from_run(&run).unwrap();
            assert_eq!(state.phase, StudyPhase::Discover);
            assert!(state.task_points.is_empty());
        }
        let events = event_types(&env, profile.id, &run_id);
        assert!(!events.iter().any(|e| e == "run.failed"));
    }
}

#[tokio::test]
async fn detached_running_run_with_expired_lease_is_taken_over() {
    let env = Env::new("detached-takeover");
    let profile = env.profile("13800010003");
    // study.start --detach 后把租约置为过期，模拟旧 worker 遗留，run.resume 与隐藏 __worker 都应接管。
    for entry in ["resume", "worker"] {
        let detached = start_detached(&env, profile.id).await;
        assert_eq!(detached.state, ContractRunState::Running);
        expire_lease(&env, &detached.run_id);
        env.push_ok(&chapter_html(&["1001"]));
        env.push_cards_with_tail(&document_card("7001", "jt-doc"));
        env.push_ok(r#"{"status":true,"msg":"ok"}"#);
        let status = if entry == "resume" {
            resume_status(&env, profile.id, &detached.run_id).await
        } else {
            worker_status(&env, &detached.run_id).await
        };
        assert_eq!(status.state, ContractRunState::Done, "entry={entry}");
        assert_eq!(status.result.as_ref().unwrap()["passed"], 1);
    }
}

#[tokio::test]
async fn unsupported_before_document_waits_and_resume_stays_stable() {
    #[rustfmt::skip]
    let attachments = [
        hyperlink_card(Some(true)), live_card(Some(true)), unknown_card(Some(true)), document_card("7001", "jt-doc"),
    ].join(",");
    let (env, profile, status) =
        start_card_study("unsupported-before", "13800010004", &attachments).await;
    assert_waiting_result(&status, 1, 4, 3);
    let result = status.result.as_ref().unwrap();
    #[rustfmt::skip]
    assert_eq!(result["task_points"][0]["blocked_reason"], "task_kind_unsupported");

    let run = env.open_store().run(&status.run_id).unwrap().unwrap();
    let state = StudyState::from_run(&run).unwrap();
    let kinds: Vec<TaskKind> = state.task_points.iter().map(|p| p.kind).collect();
    let statuses: Vec<TaskStatus> = state.task_points.iter().map(|p| p.status).collect();
    assert_eq!(kinds, [Hyperlink, Live, Unknown, Document]);
    assert_eq!(statuses, [Pending, Pending, Pending, Passed]);
    #[rustfmt::skip]
    assert!(state.task_points[..3].iter().all(|p| p.blocked_reason == Some(Unsupported)));
    assert_eq!(state.task_points[3].blocked_reason, None);

    let events = event_types(&env, profile.id, &status.run_id);
    assert!(!events.iter().any(|e| e == "question.unsupported"));
    assert_eq!(events.iter().filter(|e| *e == "run.waiting").count(), 1);
    assert!(!events.iter().any(|e| e == "run.failed"));

    let calls_before = env.replay.call_count();
    for _ in 0..2 {
        let resumed = resume_status(&env, profile.id, &status.run_id).await;
        assert_eq!(resumed.state, ContractRunState::Waiting);
        assert_eq!(resumed.waiting_reason, Some(Manual));
        assert_eq!(resumed.attempts, 0);
        assert_eq!(resumed.result.as_ref().unwrap()["passed"], 1);
        assert_eq!(env.replay.call_count(), calls_before, "resume 不重复出网");
    }
    let events = event_types(&env, profile.id, &status.run_id);
    assert!(!events.iter().any(|e| e == "question.unsupported"));
    assert!(!events.iter().any(|e| e == "run.failed"));
}

#[tokio::test]
async fn unsupported_task_points_wait_without_faking_passed_or_failure() {
    #[rustfmt::skip]
    let after = [
        document_card("7001", "jt-doc"), hyperlink_card(Some(true)), live_card(Some(true)), unknown_card(Some(true)),
    ].join(",");
    #[rustfmt::skip]
    let only = [
        hyperlink_card(Some(true)), live_card(Some(true)), unknown_card(Some(true)),
    ].join(",");
    #[rustfmt::skip]
    let minimal = format!("{},{}", document_card("7001", "jt-doc"), r#"{"type":"future","job":true}"#);
    for (tag, phone, cards, expected) in [
        ("unsupported-after", "13800010005", after, [1u64, 4, 3]),
        ("unsupported-only", "13800010006", only, [0, 3, 3]),
        ("unknown-job-no-ids", "13800010007", minimal, [1, 2, 1]),
    ] {
        let (env, profile, status) = start_card_study(tag, phone, &cards).await;
        assert_waiting_result(&status, expected[0], expected[1], expected[2]);
        let run = env.open_store().run(&status.run_id).unwrap().unwrap();
        let state = StudyState::from_run(&run).unwrap();
        assert_eq!(run.state, StoreRunState::Waiting, "tag={tag}");
        assert!(!state.all_passed(), "tag={tag}");
        match tag {
            "unsupported-after" => {
                assert_eq!(run.waiting_reason, Some(StoreWaiting::Manual));
                assert_eq!(state.task_points[0].kind, Document);
                assert_eq!(state.task_points[0].status, Passed);
                for point in &state.task_points[1..] {
                    assert_ne!(point.status, Passed);
                    assert_eq!(point.blocked_reason, Some(Unsupported));
                }
            }
            "unsupported-only" => {
                assert!(state.task_points.iter().all(|p| p.status == Pending));
                #[rustfmt::skip]
                assert!(state.task_points.iter().all(|p| p.blocked_reason == Some(Unsupported)));
                let calls_before = env.replay.call_count();
                let resumed = resume_status(&env, profile.id, &status.run_id).await;
                assert_eq!(resumed.state, ContractRunState::Waiting);
                assert_eq!(resumed.attempts, 0);
                assert_eq!(env.replay.call_count(), calls_before);
            }
            _ => {
                let kinds: Vec<TaskKind> = state.task_points.iter().map(|p| p.kind).collect();
                assert_eq!(kinds, [Document, Unknown]);
                assert_eq!(state.task_points[0].status, Passed);
                assert_eq!(state.task_points[1].status, Pending);
                assert_eq!(state.task_points[1].blocked_reason, Some(Unsupported));
            }
        }
    }
}

#[test]
fn non_task_job_flags_are_filtered_and_workid_quiz_remains() {
    #[rustfmt::skip]
    let attachments = [
        hyperlink_card(Some(true)), live_card(Some(true)), unknown_card(Some(true)),
        hyperlink_card(Some(false)), hyperlink_card(None), live_card(Some(false)),
        live_card(None), unknown_card(None),
        r#"{"type":"workid","property":{"_jobid":"work-123","workid":"456"}}"#.to_string(),
        r#"{"jobid":"quiz-1","property":{"module":"work"}}"#.to_string(),
        r#"{"job":true,"type":"video","objectId":"v-obj","jobid":"v-1","property":{"module":"insertvideo","duration":10}}"#.to_string(),
        document_card("7001", "jt-doc"),
        r#"{"job":false,"type":"video","objectId":"nv-obj","jobid":"nv-1","property":{"module":"insertvideo","duration":10}}"#.to_string(),
        r#"{"type":"document","jobid":"nd-1","property":{"module":"insertdoc"}}"#.to_string(),
    ].join(",");
    #[rustfmt::skip]
    let parse = |html: &str| -> Vec<Option<TaskPoint>> {
        parse_knowledge_cards(html).unwrap().into_iter().enumerate()
            .map(|(index, card)| TaskPoint::from_card("1001", index, &card)).collect()
    };
    let points = parse(&cards_html(&attachments));
    let kinds: Vec<Option<TaskKind>> = points.iter().map(|p| p.as_ref().map(|p| p.kind)).collect();
    assert_eq!(&kinds[..3], &[Some(Hyperlink), Some(Live), Some(Unknown)]);
    let msg1 = "job=false 或缺 job 的 hyperlink/live/未知卡不是任务点";
    assert!(kinds[3..8].iter().all(Option::is_none), "{msg1}");
    let expected = [Some(Quiz), Some(Quiz), Some(Video), Some(Document)];
    assert_eq!(&kinds[8..12], &expected);
    let msg2 = "job=false 或缺 job 的视频/文档不是任务点";
    assert!(kinds[12..].iter().all(Option::is_none), "{msg2}");
    #[rustfmt::skip]
    assert_eq!(points[0].as_ref().unwrap().blocked_reason, Some(Unsupported));

    let html = cards_html(r#"{"type":"hyperlink","job":true},{"type":"live","job":true}"#);
    let minimal = parse(&html);
    let msg = "只有 type 的 hyperlink/live 卡片不能被解析层丢弃";
    assert_eq!(minimal.len(), 2, "{msg}");
    let minimal_points: Vec<TaskPoint> = minimal.into_iter().map(|p| p.unwrap()).collect();
    let minimal_kinds: Vec<TaskKind> = minimal_points.iter().map(|p| p.kind).collect();
    assert_eq!(minimal_kinds, [Hyperlink, Live]);
    #[rustfmt::skip]
    assert!(minimal_points.iter().all(|p| p.blocked_reason == Some(Unsupported)));
}

#[tokio::test]
async fn transient_store_fault_on_heartbeat_waits_instead_of_failing() {
    let env = Env::new("heartbeat-store-fault");
    let profile = env.profile("13800010009");
    let run_id = start_detached(&env, profile.id).await.run_id;
    let sql = "UPDATE runs SET lease_owner = 'test-owner', lease_until = ?1 WHERE id = ?2";
    exec(&env, sql, rusqlite::params![NOW + 15, run_id]);
    exec_batch(
        &env,
        "CREATE TRIGGER inject_lease_store_fault BEFORE UPDATE ON runs
         WHEN NEW.lease_until IS NOT NULL
         BEGIN SELECT RAISE(ABORT, 'injected lease storage fault'); END;",
    );
    let calls_before = env.replay.call_count();
    env.push_ok(&chapter_html(&["1001"]));
    env.push_cards_with_tail(&document_card("7001", "jt-doc"));
    let mut ctx = env.context();
    let options = StudyOptions::default();
    #[rustfmt::skip]
    let status = run_study_with(&mut ctx, profile.id, &run_id, "test-owner", &options).await.unwrap();
    assert_eq!(status.state, ContractRunState::Waiting);
    assert_eq!(status.waiting_reason, Some(Rate));
    let msg = "存储故障发生在首跳心跳，未发出章节请求";
    assert_eq!(env.replay.call_count(), calls_before, "{msg}");
    let run = env.open_store().run(&run_id).unwrap().unwrap();
    assert_eq!(run.state, StoreRunState::Waiting);
    assert_eq!(run.waiting_reason, Some(StoreWaiting::Rate));
    assert_eq!(run.lease_owner, None);
    assert_eq!(run.lease_until, None);
    let events = event_types(&env, profile.id, &run_id);
    assert!(!events.iter().any(|e| e == "run.failed"));
    assert!(events.iter().any(|e| e == "run.waiting"));
}

#[tokio::test(start_paused = true)]
async fn media_hop_wait_longer_than_lease_renews_heartbeat_and_continues() {
    let env = Env::new("media-hop-renew");
    let profile = env.profile("13800010021");
    let run_id = start_video_detached(&env, profile.id, "obj-hop", "job-hop", "dtoken-hop").await;
    env.push_ok(r#"{"isPassed":false,"playTime":0,"duration":60}"#);
    env.push_ok(r#"{"isPassed":true,"playTime":60,"duration":60}"#);
    exec_batch(
        &env,
        "CREATE TABLE lease_heartbeat_log (n INTEGER);
         CREATE TRIGGER log_lease_heartbeat AFTER UPDATE OF lease_until ON runs
         WHEN NEW.lease_until IS NOT NULL AND NEW.lease_until != COALESCE(OLD.lease_until, 0)
         BEGIN INSERT INTO lease_heartbeat_log VALUES (1); END;",
    );
    let sleeper = Arc::new(AdvancingSleeper::new(env.clock.clone(), None, false));
    let options = StudyOptions {
        sleeper: sleeper.clone(),
        hop_secs: Some(75),
        mode: VideoMode::Standard,
        ..StudyOptions::default()
    };
    let started = env.clock.load(Ordering::SeqCst);
    let reads = Arc::new(AtomicUsize::new(0));
    let clock: Arc<dyn Clock> = Arc::new(CountingClock {
        inner: TestClock(env.clock.clone()),
        reads: reads.clone(),
    });
    let mut ctx = env.context_with_clock(clock);
    #[rustfmt::skip]
    let status = run_study_with(&mut ctx, profile.id, &run_id, "hop-owner", &options).await.unwrap();
    assert_eq!(media_report_calls(&env), 2);
    assert_eq!(sleeper.waits(), vec![75]);
    assert!(
        env.clock.load(Ordering::SeqCst) - started >= 75,
        "hop 等待必须实际超过 15s 租约"
    );
    let heartbeats: i64 = query_one(&env, "SELECT COUNT(*) FROM lease_heartbeat_log");
    assert!(
        (10..=24).contains(&heartbeats),
        "75s 等待应按 5s 周期续租且无重复并发循环，实际 {heartbeats} 次"
    );
    assert_done(&env, &status);
    // 结束后等待时钟继续推进：不得有泄漏的心跳任务继续读时钟/写租约。
    let reads_after_done = reads.load(Ordering::SeqCst);
    tokio::time::sleep(Duration::from_secs(30)).await;
    assert_eq!(reads.load(Ordering::SeqCst), reads_after_done);
}

#[tokio::test(start_paused = true)]
async fn media_hop_takeover_aborts_without_writing_second_report() {
    let env = Env::new("media-hop-steal");
    let profile = env.profile("13800010022");
    let run_id =
        start_video_detached(&env, profile.id, "obj-steal", "job-steal", "dtoken-steal").await;
    env.push_ok(r#"{"isPassed":false,"playTime":0,"duration":60}"#);
    let sleeper = Arc::new(AdvancingSleeper::new(
        env.clock.clone(),
        Some(env.db_path.clone()),
        true,
    ));
    let options = StudyOptions {
        sleeper,
        hop_secs: Some(75),
        mode: VideoMode::Standard,
        ..StudyOptions::default()
    };
    let started = env.clock.load(Ordering::SeqCst);
    let mut ctx = env.context();
    #[rustfmt::skip]
    let err = run_study_with(&mut ctx, profile.id, &run_id, "hop-owner", &options).await.unwrap_err();
    assert_eq!(err.code(), ErrorCode::Conflict);
    let elapsed = env.clock.load(Ordering::SeqCst) - started;
    assert!(
        elapsed > 0 && elapsed < 75,
        "租约丢失后应在 hop 等待中立即中止，实际推进 {elapsed}s"
    );
    assert_eq!(media_report_calls(&env), 1, "租约丢失后不再上报");
    let run = env.open_store().run(&run_id).unwrap().unwrap();
    assert_eq!(run.state, StoreRunState::Running);
    assert_eq!(run.lease_owner.as_deref(), Some("intruder"));
    let state = StudyState::from_run(&run).unwrap();
    assert_eq!(state.task_points[0].reports, 1);
    assert_eq!(state.task_points[0].playing_secs, 0);
    let events = event_types(&env, profile.id, &run_id);
    assert!(!events.iter().any(|e| e == "run.failed"));
}

#[tokio::test]
async fn legacy_phase_run_checkpoint_resumes_via_run_resume_and_hidden_worker() {
    let env = Env::new("legacy-phase-run");
    let profile = env.profile("13800010023");
    // 路径一 run.resume、路径二隐藏 __worker 都应接管旧 phase=run checkpoint，且不重跑 discovery。
    for (entry, obj, job, dtoken, expected_reports) in [
        ("resume", "obj-old-1", "job-old-1", "dtoken-old-1", 1usize),
        ("worker", "obj-old-2", "job-old-2", "dtoken-old-2", 2usize),
    ] {
        let checkpoint = legacy_video_checkpoint(obj, job, 30, 1);
        let run_id = detach_with_checkpoint(&env, profile.id, &checkpoint).await;
        env.push_ok(&media_status_json(dtoken, 60));
        env.push_ok(r#"{"isPassed":true,"playTime":60,"duration":60}"#);
        let status = if entry == "resume" {
            resume_status(&env, profile.id, &run_id).await
        } else {
            worker_status(&env, &run_id).await
        };
        assert_eq!(status.state, ContractRunState::Done, "entry={entry}");
        assert_eq!(status.result.as_ref().unwrap()["passed"], 1);
        assert_eq!(media_report_calls(&env), expected_reports);
        assert_eq!(card_calls(&env), 0, "phase=run 不重跑 discovery");
    }
}

#[tokio::test(start_paused = true)]
async fn media_hop_long_wait_renews_lease_through_run_resume_and_hidden_worker() {
    let env = Env::new("media-hop-paths");
    let profile = env.profile("13800010024");
    let mut last_run_id = String::new();
    // 路径一 run.resume、路径二隐藏 __worker 走默认 TokioSleeper，hop 等待超过租约仍被周期续租。
    for (entry, obj, job, dtoken, expected_reports) in [
        (
            "resume",
            "obj-resume",
            "job-resume",
            "dtoken-resume",
            2usize,
        ),
        (
            "worker",
            "obj-worker",
            "job-worker",
            "dtoken-worker",
            4usize,
        ),
    ] {
        let checkpoint = legacy_video_checkpoint(obj, job, 0, 0);
        let run_id = detach_with_checkpoint(&env, profile.id, &checkpoint).await;
        env.push_ok(&media_status_json(dtoken, 60));
        env.push_ok(r#"{"isPassed":false,"playTime":0,"duration":60}"#);
        env.push_ok(r#"{"isPassed":true,"playTime":60,"duration":60}"#);
        let clock: Arc<dyn Clock> = Arc::new(PausedClock::new(NOW));
        let mut ctx = env.context_with_clock(clock);
        let status: JobStatus = if entry == "resume" {
            #[rustfmt::skip]
            let request = CommandRequest::new("run.resume", json!({"run": run_id}), InvocationSource::Local).with_profile(profile.id);
            let dispatcher = Dispatcher::new(Registry::builtin_with(packs::commands()).unwrap());
            serde_json::from_value(dispatcher.invoke(&mut ctx, request).await.unwrap()).unwrap()
        } else {
            run_worker(&mut ctx, &run_id).await.unwrap()
        };
        assert_eq!(status.state, ContractRunState::Done, "entry={entry}");
        assert_eq!(media_report_calls(&env), expected_reports);
        last_run_id = run_id;
    }
    let run = env.open_store().run(&last_run_id).unwrap().unwrap();
    assert_eq!(run.state, StoreRunState::Done);
    assert_eq!(run.lease_owner, None);
}
