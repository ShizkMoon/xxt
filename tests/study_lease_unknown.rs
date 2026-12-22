//! 第二轮真实刷课暴露的两类阻塞缺陷回归：长 discovery 租约续期与接管，
//! 以及未知/hyperlink/live 任务点不阻塞同课程其余任务点。全部离线回放，不联网。

use std::collections::BTreeMap;
use std::path::PathBuf;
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
use xxt::kernel::store::{NewProfile, Profile, RunState as StoreRunState, Store};
use xxt::kernel::temp::TempRoot;
use xxt::kernel::Clock;
use xxt::packs;
use xxt::packs::control::run_worker;
use xxt::packs::study::state::{
    StudyPhase, StudyState, TaskBlockReason, TaskKind, TaskPoint, TaskStatus,
};
use xxt::packs::study::{run_study_with, Sleeper, StudyOptions};
use xxt::proto::parse::cards::parse_knowledge_cards;
use xxt::proto::transport::{Request, Response};
use xxt::proto::ProtoError;
use xxt_core::contract::v2::{ErrorCode, JobStatus, PauseKind, RunState as ContractRunState};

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

struct TestDir(PathBuf);

impl TestDir {
    fn new(tag: &str) -> Self {
        let path = std::env::temp_dir().join(format!(
            "xxt-study-lease-unknown-{}-{tag}-{}",
            process::id(),
            NEXT_CASE.fetch_add(1, Ordering::SeqCst)
        ));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).unwrap();
        Self(path)
    }
}

impl Drop for TestDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

struct TestClock(Arc<AtomicI64>);

impl Clock for TestClock {
    fn now_unix(&self) -> i64 {
        self.0.load(Ordering::SeqCst)
    }
}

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

impl AuthorizedTransport for TestTransport {
    fn send<'a>(
        &'a self,
        request: AuthorizedRequest<Request>,
    ) -> BoxFuture<'a, Result<Response, ProtoError>> {
        Box::pin(async move {
            let is_cards = request.request().url.ends_with("/mooc-ans/knowledge/cards");
            let mut seen = 0usize;
            if is_cards {
                seen = self.cards_seen.fetch_add(1, Ordering::SeqCst) + 1;
                if self.steal_at_card == Some(seen) {
                    let path = self.db_path.as_ref().expect("steal 需要 db_path");
                    let conn = rusqlite::Connection::open(path).unwrap();
                    let until = self.clock.load(Ordering::SeqCst) + 60;
                    conn.execute(
                        "UPDATE runs SET lease_owner = 'intruder', lease_until = ?1
                         WHERE state = 'running'",
                        rusqlite::params![until],
                    )
                    .unwrap();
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
    _dir: TestDir,
    db_path: PathBuf,
    secrets: Arc<Secrets>,
    replay: Arc<ReplayTransport>,
    services: Arc<RuntimeServices>,
    config: Config,
    clock: Arc<AtomicI64>,
}

impl Env {
    fn new(tag: &str) -> Self {
        Self::new_with(tag, 0, None, 0)
    }

    fn new_slow(tag: &str, step_secs: i64) -> Self {
        Self::new_with(tag, step_secs, None, 0)
    }

    fn new_steal(tag: &str, at_card: usize) -> Self {
        Self::new_with(tag, 0, Some(at_card), 0)
    }

    fn new_slow_page(tag: &str, page_secs: i64) -> Self {
        Self::new_with(tag, 0, None, page_secs)
    }

    fn new_steal_slow(tag: &str, at_card: usize, page_secs: i64) -> Self {
        Self::new_with(tag, 0, Some(at_card), page_secs)
    }

    fn new_with(
        tag: &str,
        card_step_secs: i64,
        steal_at_card: Option<usize>,
        slow_page_secs: i64,
    ) -> Self {
        let dir = TestDir::new(tag);
        let db_path = dir.0.join("xxt.db");
        let _ = Store::open(&db_path).unwrap();
        let mut config = Config::default();
        config.study.video.mode = VideoMode::Standard;
        let gate = Arc::new(Gate::new(Store::open(&db_path).unwrap()).with_budgets(zero_budgets()));
        let secrets = Arc::new(Secrets::load_or_create(dir.0.join("master.key")).unwrap());
        let replay = Arc::new(ReplayTransport::new(Vec::new()));
        let clock = Arc::new(AtomicI64::new(NOW));
        let transport = Arc::new(TestTransport {
            inner: replay.clone(),
            clock: clock.clone(),
            card_step_secs,
            steal_at_card,
            slow_page_secs,
            db_path: steal_at_card.map(|_| db_path.clone()),
            cards_seen: AtomicUsize::new(0),
        });
        let solvers = Arc::new(SolverChain::from_global_config(&config).unwrap());
        let platform = Arc::new(Platform::new(gate.clone(), secrets.clone(), transport));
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
            clock,
        }
    }

    fn open_store(&self) -> Store {
        Store::open(&self.db_path).unwrap()
    }

    fn context(&self) -> Context {
        Context::new(
            self.open_store(),
            TempRoot::new(),
            Arc::new(TestClock(self.clock.clone())),
            self.config.clone(),
        )
        .with_services(self.services.clone())
    }

    fn context_with_clock(&self, clock: Arc<dyn Clock>) -> Context {
        Context::new(
            self.open_store(),
            TempRoot::new(),
            clock,
            self.config.clone(),
        )
        .with_services(self.services.clone())
    }

    fn profile(&self, phone: &str) -> Profile {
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
                NOW,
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
        self.open_store().profile(unique).unwrap().unwrap()
    }

    fn push_ok(&self, body: &str) {
        self.replay.push(ReplayReply::Response(Response {
            status: 200,
            location: None,
            body: body.to_string(),
            set_cookies: Vec::new(),
        }));
    }

    fn push_cards_with_tail(&self, attachments: &str) {
        self.push_ok(&cards_html(attachments));
        for _ in 1..=6 {
            self.push_ok(&cards_html(""));
        }
    }
}

async fn invoke(
    env: &Env,
    profile_id: i64,
    command: &str,
    args: Value,
) -> Result<Value, KernelError> {
    let mut ctx = env.context();
    let request =
        CommandRequest::new(command, args, InvocationSource::Local).with_profile(profile_id);
    let dispatcher = Dispatcher::new(Registry::builtin_with(packs::commands()).unwrap());
    dispatcher.invoke(&mut ctx, request).await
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

fn chapter_html(ids: &[&str]) -> String {
    let mut html = String::from("<!doctype html><html><body>");
    for id in ids {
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

fn document_card(jobid: &str, jtoken: &str) -> String {
    format!(
        r#"{{"type":"document","job":true,"jobid":"{jobid}","jtoken":"{jtoken}","otherInfo":"nodeId_1001-cpi_99","property":{{"module":"insertdoc","objectid":"docobj-{jobid}"}}}}"#
    )
}

fn hyperlink_card(job: Option<bool>) -> String {
    let job = match job {
        Some(true) => r#""job":true,"#,
        Some(false) => r#""job":false,"#,
        None => "",
    };
    format!(
        r#"{{"type":"hyperlink",{job}"jobid":"link-1","objectId":"link-obj","property":{{"module":"hyperlink"}}}}"#
    )
}

fn live_card(job: Option<bool>) -> String {
    let job = match job {
        Some(true) => r#""job":true,"#,
        Some(false) => r#""job":false,"#,
        None => "",
    };
    format!(
        r#"{{{job}"type":"live","jobid":"live-1","objectId":"live-obj","property":{{"module":"insertlive"}}}}"#
    )
}

fn unknown_card(job: Option<bool>) -> String {
    let job = match job {
        Some(true) => r#""job":true,"#,
        Some(false) => r#""job":false,"#,
        None => "",
    };
    format!(
        r#"{{{job}"type":"future","jobid":"future-1","objectId":"future-obj","property":{{"module":"future_module"}}}}"#
    )
}

fn card_calls(env: &Env) -> usize {
    env.replay
        .calls()
        .into_iter()
        .filter(|call| call.url.ends_with("/mooc-ans/knowledge/cards"))
        .count()
}

fn media_report_calls(env: &Env) -> usize {
    env.replay
        .calls()
        .into_iter()
        .filter(|call| call.url.contains("/multimedia/log/"))
        .count()
}

fn video_card(object: &str, jobid: &str, duration: u32) -> String {
    format!(
        r#"{{"job":true,"objectId":"{object}","jobid":"{jobid}","otherInfo":"nodeId_1001-cpi_99","property":{{"module":"insertvideo","duration":{duration}}}}}"#
    )
}

fn media_status_json(dtoken: &str, duration: u32) -> String {
    format!(r#"{{"status":"success","dtoken":"{dtoken}","duration":{duration}}}"#)
}

fn legacy_video_checkpoint(object: &str, jobid: &str, playing: u32, reports: u32) -> String {
    json!({
        "version": 1,
        "course": {
            "course_id": "23456789",
            "clazz_id": "1122334",
            "cpi": "99",
            "name": "数据结构"
        },
        "phase": "run",
        "task_points": [{
            "key": format!("video:1001:{jobid}"),
            "kind": "video",
            "knowledge_id": "1001",
            "object_id": object,
            "jobid": jobid,
            "other_info": "nodeId_1001-cpi_99",
            "duration_secs": 60,
            "status": "pending",
            "playing_secs": playing,
            "reports": reports
        }],
        "current": 0,
        "quiz": null
    })
    .to_string()
}

fn overwrite_checkpoint(env: &Env, run_id: &str, checkpoint: &str) {
    let conn = rusqlite::Connection::open(&env.db_path).unwrap();
    conn.execute(
        "UPDATE runs SET checkpoint = ?1 WHERE id = ?2",
        rusqlite::params![checkpoint, run_id],
    )
    .unwrap();
}

/// 可推进注入时钟的 Sleeper：按秒推进测试时钟，并可在等待开始时模拟租约被他人接管。
struct AdvancingSleeper {
    clock: Arc<AtomicI64>,
    db_path: Option<PathBuf>,
    steal: bool,
    waits: Mutex<Vec<u32>>,
}

impl AdvancingSleeper {
    fn new(clock: Arc<AtomicI64>, db_path: Option<PathBuf>, steal: bool) -> Self {
        Self {
            clock,
            db_path,
            steal,
            waits: Mutex::new(Vec::new()),
        }
    }

    fn waits(&self) -> Vec<u32> {
        self.waits.lock().unwrap().clone()
    }
}

impl Sleeper for AdvancingSleeper {
    fn sleep<'a>(&'a self, secs: u32) -> BoxFuture<'a, ()> {
        self.waits.lock().unwrap().push(secs);
        let clock = Arc::clone(&self.clock);
        let db_path = self.db_path.clone();
        let steal = self.steal;
        Box::pin(async move {
            for step in 0..secs {
                tokio::time::sleep(Duration::from_secs(1)).await;
                let now = clock.fetch_add(1, Ordering::SeqCst) + 1;
                if steal && step == 0 {
                    let conn = rusqlite::Connection::open(db_path.as_ref().unwrap()).unwrap();
                    conn.execute(
                        "UPDATE runs SET lease_owner = 'intruder', lease_until = ?1
                         WHERE state = 'running'",
                        rusqlite::params![now + 120],
                    )
                    .unwrap();
                }
            }
        })
    }
}

/// 委托测试时钟并统计读取次数：用于断言 run 结束后没有残留心跳任务。
struct CountingClock {
    inner: TestClock,
    reads: Arc<AtomicUsize>,
}

impl Clock for CountingClock {
    fn now_unix(&self) -> i64 {
        self.reads.fetch_add(1, Ordering::SeqCst);
        self.inner.now_unix()
    }
}

/// 随 tokio 虚拟时间推进的注入时钟：配合 `start_paused` 与默认 TokioSleeper 测真实等待路径。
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
        self.base + i64::try_from(self.start.elapsed().as_secs()).unwrap_or(0)
    }
}

#[tokio::test]
async fn slow_discovery_renews_lease_past_worker_ttl_and_completes() {
    let env = Env::new_slow("slow-discovery", 4);
    let profile = env.profile("13800010001");
    env.push_ok(&one_course());
    env.push_ok(&chapter_html(&["1001"]));
    // 每页都放新卡（非任务点噪声卡），让翻页跑满 7 页并跨过 15s 租约继续续租。
    env.push_ok(&cards_html(&document_card("7001", "jt-doc")));
    for num in 1..=6 {
        env.push_ok(&cards_html(&format!(
            r#"{{"type":"document","job":false,"jobid":"noise-{num}","property":{{"module":"insertdoc"}}}}"#
        )));
    }
    env.push_ok(r#"{"status":true,"msg":"ok"}"#);

    let started = env.clock.load(Ordering::SeqCst);
    let out = invoke(
        &env,
        profile.id,
        "study.start",
        json!({"course": "数据结构"}),
    )
    .await
    .unwrap();
    let status: JobStatus = serde_json::from_value(out).unwrap();
    assert_eq!(status.state, ContractRunState::Done);
    assert_eq!(status.result.as_ref().unwrap()["passed"], 1);
    assert_eq!(status.result.as_ref().unwrap()["total"], 1);
    assert_eq!(card_calls(&env), 7);
    assert!(
        env.clock.load(Ordering::SeqCst) - started > 15,
        "合成慢翻页必须实际超过 15s 租约"
    );
    let run = env.open_store().run(&status.run_id).unwrap().unwrap();
    assert_eq!(run.state, StoreRunState::Done);
    assert_eq!(run.lease_owner, None);
}

#[tokio::test]
async fn takeover_during_discovery_loses_lease_without_overwriting_new_owner() {
    let env = Env::new_steal("lease-steal", 2);
    let profile = env.profile("13800010002");
    env.push_ok(&one_course());
    env.push_ok(&chapter_html(&["1001"]));
    env.push_cards_with_tail(&document_card("7001", "jt-doc"));

    let err = invoke(
        &env,
        profile.id,
        "study.start",
        json!({"course": "数据结构"}),
    )
    .await
    .unwrap_err();
    assert_eq!(err.code(), ErrorCode::Conflict);
    assert_eq!(card_calls(&env), 2, "续租失败后停止翻页，不再请求后续页");

    let store = env.open_store();
    let run_id: String = rusqlite::Connection::open(&env.db_path)
        .unwrap()
        .query_row(
            "SELECT id FROM runs WHERE state = 'running' LIMIT 1",
            [],
            |row| row.get(0),
        )
        .unwrap();
    let run = store.run(&run_id).unwrap().unwrap();
    assert_eq!(run.state, StoreRunState::Running);
    assert_eq!(run.lease_owner.as_deref(), Some("intruder"));
    let state = StudyState::from_run(&run).unwrap();
    assert_eq!(state.phase, StudyPhase::Discover);
    assert!(state.task_points.is_empty());
}

#[tokio::test]
async fn detached_running_run_with_expired_lease_is_taken_over() {
    let env = Env::new("detached-takeover");
    let profile = env.profile("13800010003");

    // 路径一：study.start --detach 后用旧租约过期状态模拟旧 worker 遗留，run.resume 接管。
    env.push_ok(&one_course());
    let detached: JobStatus = serde_json::from_value(
        invoke(
            &env,
            profile.id,
            "study.start",
            json!({"course": "数据结构", "detach": true}),
        )
        .await
        .unwrap(),
    )
    .unwrap();
    assert_eq!(detached.state, ContractRunState::Running);
    let run_id = detached.run_id.clone();
    {
        let conn = rusqlite::Connection::open(&env.db_path).unwrap();
        conn.execute(
            "UPDATE runs SET lease_owner = 'old-worker', lease_until = ?1 WHERE id = ?2",
            rusqlite::params![NOW - 1, run_id],
        )
        .unwrap();
    }
    env.push_ok(&chapter_html(&["1001"]));
    env.push_cards_with_tail(&document_card("7001", "jt-doc"));
    env.push_ok(r#"{"status":true,"msg":"ok"}"#);
    let resumed: JobStatus = serde_json::from_value(
        invoke(&env, profile.id, "run.resume", json!({"run": run_id}))
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(resumed.state, ContractRunState::Done);
    assert_eq!(resumed.result.as_ref().unwrap()["passed"], 1);

    // 路径二：另一个 detach run 同样租约过期，隐藏 __worker 接管推进。
    env.push_ok(&one_course());
    let detached2: JobStatus = serde_json::from_value(
        invoke(
            &env,
            profile.id,
            "study.start",
            json!({"course": "数据结构", "detach": true}),
        )
        .await
        .unwrap(),
    )
    .unwrap();
    assert_eq!(detached2.state, ContractRunState::Running);
    let run_id2 = detached2.run_id.clone();
    {
        let conn = rusqlite::Connection::open(&env.db_path).unwrap();
        conn.execute(
            "UPDATE runs SET lease_owner = 'old-worker', lease_until = ?1 WHERE id = ?2",
            rusqlite::params![NOW - 1, run_id2],
        )
        .unwrap();
    }
    env.push_ok(&chapter_html(&["1001"]));
    env.push_cards_with_tail(&document_card("7001", "jt-doc"));
    env.push_ok(r#"{"status":true,"msg":"ok"}"#);
    let mut ctx = env.context();
    let worker_status = run_worker(&mut ctx, &run_id2).await.unwrap();
    assert_eq!(worker_status.state, ContractRunState::Done);
    assert_eq!(worker_status.result.as_ref().unwrap()["passed"], 1);
}

#[tokio::test]
async fn unsupported_before_document_waits_and_resume_stays_stable() {
    let env = Env::new("unsupported-before");
    let profile = env.profile("13800010004");
    env.push_ok(&one_course());
    env.push_ok(&chapter_html(&["1001"]));
    let attachments = format!(
        "{},{},{},{}",
        hyperlink_card(Some(true)),
        live_card(Some(true)),
        unknown_card(Some(true)),
        document_card("7001", "jt-doc")
    );
    env.push_cards_with_tail(&attachments);
    env.push_ok(r#"{"status":true,"msg":"ok"}"#);

    let out = invoke(
        &env,
        profile.id,
        "study.start",
        json!({"course": "数据结构"}),
    )
    .await
    .unwrap();
    let status: JobStatus = serde_json::from_value(out).unwrap();
    assert_eq!(status.state, ContractRunState::Waiting);
    assert_eq!(status.waiting_reason, Some(PauseKind::Manual));
    let result = status.result.as_ref().unwrap();
    assert_eq!(result["passed"], 1);
    assert_eq!(result["total"], 4);
    assert_eq!(result["blocked"], 3);
    assert_eq!(
        result["task_points"][0]["blocked_reason"],
        "task_kind_unsupported"
    );

    let run = env.open_store().run(&status.run_id).unwrap().unwrap();
    let state = StudyState::from_run(&run).unwrap();
    assert_eq!(
        state
            .task_points
            .iter()
            .map(|point| point.kind)
            .collect::<Vec<_>>(),
        vec![
            TaskKind::Hyperlink,
            TaskKind::Live,
            TaskKind::Unknown,
            TaskKind::Document
        ]
    );
    assert_eq!(
        state
            .task_points
            .iter()
            .map(|point| point.status)
            .collect::<Vec<_>>(),
        vec![
            TaskStatus::Pending,
            TaskStatus::Pending,
            TaskStatus::Pending,
            TaskStatus::Passed
        ]
    );
    assert!(state.task_points[..3]
        .iter()
        .all(|point| point.blocked_reason == Some(TaskBlockReason::TaskKindUnsupported)));
    assert_eq!(state.task_points[3].blocked_reason, None);

    let events = env
        .open_store()
        .events_after(profile.id, 0, Some(&status.run_id), 100)
        .unwrap();
    assert!(events
        .iter()
        .all(|event| event.event_type != "question.unsupported"));
    assert_eq!(
        events
            .iter()
            .filter(|event| event.event_type == "run.waiting")
            .count(),
        1
    );
    assert!(events.iter().all(|event| event.event_type != "run.failed"));

    let calls_before = env.replay.call_count();
    let resumed: JobStatus = serde_json::from_value(
        invoke(
            &env,
            profile.id,
            "run.resume",
            json!({"run": status.run_id}),
        )
        .await
        .unwrap(),
    )
    .unwrap();
    assert_eq!(resumed.state, ContractRunState::Waiting);
    assert_eq!(resumed.waiting_reason, Some(PauseKind::Manual));
    assert_eq!(resumed.attempts, 0);
    assert_eq!(resumed.result.as_ref().unwrap()["passed"], 1);
    assert_eq!(env.replay.call_count(), calls_before, "resume 不重复出网");

    let resumed_again: JobStatus = serde_json::from_value(
        invoke(
            &env,
            profile.id,
            "run.resume",
            json!({"run": status.run_id}),
        )
        .await
        .unwrap(),
    )
    .unwrap();
    assert_eq!(resumed_again.state, ContractRunState::Waiting);
    assert_eq!(resumed_again.attempts, 0);
    let events = env
        .open_store()
        .events_after(profile.id, 0, Some(&status.run_id), 100)
        .unwrap();
    assert!(events
        .iter()
        .all(|event| event.event_type != "question.unsupported"));
    assert!(events.iter().all(|event| event.event_type != "run.failed"));
}

#[tokio::test]
async fn unsupported_after_document_still_waits_without_faking_passed() {
    let env = Env::new("unsupported-after");
    let profile = env.profile("13800010005");
    env.push_ok(&one_course());
    env.push_ok(&chapter_html(&["1001"]));
    let attachments = format!(
        "{},{},{},{}",
        document_card("7001", "jt-doc"),
        hyperlink_card(Some(true)),
        live_card(Some(true)),
        unknown_card(Some(true))
    );
    env.push_cards_with_tail(&attachments);
    env.push_ok(r#"{"status":true,"msg":"ok"}"#);

    let status: JobStatus = serde_json::from_value(
        invoke(
            &env,
            profile.id,
            "study.start",
            json!({"course": "数据结构"}),
        )
        .await
        .unwrap(),
    )
    .unwrap();
    assert_eq!(status.state, ContractRunState::Waiting);
    assert_eq!(status.waiting_reason, Some(PauseKind::Manual));
    let result = status.result.as_ref().unwrap();
    assert_eq!(result["passed"], 1);
    assert_eq!(result["total"], 4);
    assert_eq!(result["blocked"], 3);

    let run = env.open_store().run(&status.run_id).unwrap().unwrap();
    let state = StudyState::from_run(&run).unwrap();
    assert_eq!(state.task_points[0].kind, TaskKind::Document);
    assert_eq!(state.task_points[0].status, TaskStatus::Passed);
    for point in &state.task_points[1..] {
        assert_ne!(point.status, TaskStatus::Passed);
        assert_eq!(
            point.blocked_reason,
            Some(TaskBlockReason::TaskKindUnsupported)
        );
    }
    assert_eq!(run.state, StoreRunState::Waiting);
    assert_eq!(
        run.waiting_reason,
        Some(xxt::kernel::store::WaitingReason::Manual)
    );
}

#[tokio::test]
async fn only_unsupported_task_points_wait_without_done_or_failure() {
    let env = Env::new("unsupported-only");
    let profile = env.profile("13800010006");
    env.push_ok(&one_course());
    env.push_ok(&chapter_html(&["1001"]));
    let attachments = format!(
        "{},{},{}",
        hyperlink_card(Some(true)),
        live_card(Some(true)),
        unknown_card(Some(true))
    );
    env.push_cards_with_tail(&attachments);

    let status: JobStatus = serde_json::from_value(
        invoke(
            &env,
            profile.id,
            "study.start",
            json!({"course": "数据结构"}),
        )
        .await
        .unwrap(),
    )
    .unwrap();
    assert_eq!(status.state, ContractRunState::Waiting);
    assert_eq!(status.waiting_reason, Some(PauseKind::Manual));
    let result = status.result.as_ref().unwrap();
    assert_eq!(result["passed"], 0);
    assert_eq!(result["total"], 3);
    assert_eq!(result["blocked"], 3);

    let run = env.open_store().run(&status.run_id).unwrap().unwrap();
    let state = StudyState::from_run(&run).unwrap();
    assert!(state
        .task_points
        .iter()
        .all(|point| point.status == TaskStatus::Pending));
    assert!(state
        .task_points
        .iter()
        .all(|point| point.blocked_reason == Some(TaskBlockReason::TaskKindUnsupported)));
    assert!(!state.all_passed());

    let calls_before = env.replay.call_count();
    let resumed: JobStatus = serde_json::from_value(
        invoke(
            &env,
            profile.id,
            "run.resume",
            json!({"run": status.run_id}),
        )
        .await
        .unwrap(),
    )
    .unwrap();
    assert_eq!(resumed.state, ContractRunState::Waiting);
    assert_eq!(resumed.attempts, 0);
    assert_eq!(env.replay.call_count(), calls_before);
}

#[test]
fn non_task_job_flags_are_filtered_and_workid_quiz_remains() {
    let attachments = [
        hyperlink_card(Some(true)),
        live_card(Some(true)),
        unknown_card(Some(true)),
        hyperlink_card(Some(false)),
        hyperlink_card(None),
        live_card(Some(false)),
        live_card(None),
        unknown_card(None),
        r#"{"type":"workid","property":{"_jobid":"work-123","workid":"456"}}"#.to_string(),
        r#"{"jobid":"quiz-1","property":{"module":"work"}}"#.to_string(),
        r#"{"job":true,"type":"video","objectId":"v-obj","jobid":"v-1","property":{"module":"insertvideo","duration":10}}"#.to_string(),
        document_card("7001", "jt-doc"),
        r#"{"job":false,"type":"video","objectId":"nv-obj","jobid":"nv-1","property":{"module":"insertvideo","duration":10}}"#.to_string(),
        r#"{"type":"document","jobid":"nd-1","property":{"module":"insertdoc"}}"#.to_string(),
    ]
    .join(",");
    let cards = parse_knowledge_cards(&cards_html(&attachments)).unwrap();
    let points: Vec<Option<TaskPoint>> = cards
        .iter()
        .enumerate()
        .map(|(index, card)| TaskPoint::from_card("1001", index, card))
        .collect();

    assert_eq!(points[0].as_ref().unwrap().kind, TaskKind::Hyperlink);
    assert_eq!(
        points[0].as_ref().unwrap().blocked_reason,
        Some(TaskBlockReason::TaskKindUnsupported)
    );
    assert_eq!(points[1].as_ref().unwrap().kind, TaskKind::Live);
    assert_eq!(points[2].as_ref().unwrap().kind, TaskKind::Unknown);
    assert!(points[3].is_none(), "job=false 的 hyperlink 不是任务点");
    assert!(points[4].is_none(), "缺 job 的 hyperlink 不是任务点");
    assert!(points[5].is_none(), "job=false 的 live 不是任务点");
    assert!(points[6].is_none(), "缺 job 的 live 不是任务点");
    assert!(points[7].is_none(), "缺 job 的未知类型不是任务点");
    assert_eq!(points[8].as_ref().unwrap().kind, TaskKind::Quiz);
    assert_eq!(points[9].as_ref().unwrap().kind, TaskKind::Quiz);
    assert_eq!(points[10].as_ref().unwrap().kind, TaskKind::Video);
    assert_eq!(points[11].as_ref().unwrap().kind, TaskKind::Document);
    assert!(points[12].is_none(), "job=false 的视频不是任务点");
    assert!(points[13].is_none(), "缺 job 的文档不是任务点");

    let minimal = parse_knowledge_cards(&cards_html(
        r#"{"type":"hyperlink","job":true},{"type":"live","job":true}"#,
    ))
    .unwrap();
    assert_eq!(
        minimal.len(),
        2,
        "只有 type 的 hyperlink/live 卡片不能被解析层丢弃"
    );
    let minimal_points: Vec<TaskPoint> = minimal
        .iter()
        .enumerate()
        .map(|(index, card)| TaskPoint::from_card("1001", index, card).unwrap())
        .collect();
    assert_eq!(minimal_points[0].kind, TaskKind::Hyperlink);
    assert_eq!(minimal_points[1].kind, TaskKind::Live);
    assert!(minimal_points
        .iter()
        .all(|point| { point.blocked_reason == Some(TaskBlockReason::TaskKindUnsupported) }));
}

#[tokio::test]
async fn minimal_unknown_job_card_blocks_done_after_document() {
    let env = Env::new("unknown-job-no-ids");
    let profile = env.profile("13800010007");
    env.push_ok(&one_course());
    env.push_ok(&chapter_html(&["1001"]));
    let attachments = format!(
        "{},{}",
        document_card("7001", "jt-doc"),
        r#"{"type":"future","job":true}"#
    );
    env.push_cards_with_tail(&attachments);
    env.push_ok(r#"{"status":true,"msg":"ok"}"#);

    let status: JobStatus = serde_json::from_value(
        invoke(
            &env,
            profile.id,
            "study.start",
            json!({"course": "数据结构"}),
        )
        .await
        .unwrap(),
    )
    .unwrap();
    assert_eq!(status.state, ContractRunState::Waiting);
    assert_eq!(status.waiting_reason, Some(PauseKind::Manual));
    let result = status.result.as_ref().unwrap();
    assert_eq!(result["passed"], 1);
    assert_eq!(result["total"], 2);
    assert_eq!(result["blocked"], 1);

    let run = env.open_store().run(&status.run_id).unwrap().unwrap();
    let state = StudyState::from_run(&run).unwrap();
    assert_eq!(
        state
            .task_points
            .iter()
            .map(|point| point.kind)
            .collect::<Vec<_>>(),
        vec![TaskKind::Document, TaskKind::Unknown]
    );
    assert_eq!(state.task_points[0].status, TaskStatus::Passed);
    assert_eq!(state.task_points[1].status, TaskStatus::Pending);
    assert_eq!(
        state.task_points[1].blocked_reason,
        Some(TaskBlockReason::TaskKindUnsupported)
    );
    assert!(!state.all_passed());
    assert_eq!(run.state, StoreRunState::Waiting);
}

#[tokio::test(start_paused = true)]
async fn single_card_page_slower_than_lease_keeps_renewing_heartbeat() {
    let env = Env::new_slow_page("slow-single-page", 20);
    let profile = env.profile("13800010010");
    env.push_ok(&one_course());
    env.push_ok(&chapter_html(&["1001"]));
    env.push_cards_with_tail(&document_card("7001", "jt-doc"));
    env.push_ok(r#"{"status":true,"msg":"ok"}"#);

    let started = env.clock.load(Ordering::SeqCst);
    let out = invoke(
        &env,
        profile.id,
        "study.start",
        json!({"course": "数据结构"}),
    )
    .await
    .unwrap();
    let status: JobStatus = serde_json::from_value(out).unwrap();
    assert_eq!(status.state, ContractRunState::Done);
    assert_eq!(status.result.as_ref().unwrap()["passed"], 1);
    assert!(
        env.clock.load(Ordering::SeqCst) - started > 15,
        "单页等待必须实际超过 15s 租约"
    );
    let run = env.open_store().run(&status.run_id).unwrap().unwrap();
    assert_eq!(run.state, StoreRunState::Done);
    assert_eq!(run.lease_owner, None);
}

#[tokio::test(start_paused = true)]
async fn takeover_during_slow_page_cancels_request_without_leaking() {
    let env = Env::new_steal_slow("slow-page-steal", 1, 20);
    let profile = env.profile("13800010011");
    env.push_ok(&one_course());
    env.push_ok(&chapter_html(&["1001"]));
    env.push_cards_with_tail(&document_card("7001", "jt-doc"));

    let started = env.clock.load(Ordering::SeqCst);
    let err = invoke(
        &env,
        profile.id,
        "study.start",
        json!({"course": "数据结构"}),
    )
    .await
    .unwrap_err();
    assert_eq!(err.code(), ErrorCode::Conflict);
    let elapsed = env.clock.load(Ordering::SeqCst) - started;
    assert!(
        elapsed > 0 && elapsed < 20,
        "租约丢失后立即取消慢请求，实际推进 {elapsed}s"
    );
    assert_eq!(
        card_calls(&env),
        0,
        "慢请求被取消，未把任务卡请求发到响应层"
    );

    let run_id: String = rusqlite::Connection::open(&env.db_path)
        .unwrap()
        .query_row(
            "SELECT id FROM runs WHERE state = 'running' LIMIT 1",
            [],
            |row| row.get(0),
        )
        .unwrap();
    let run = env.open_store().run(&run_id).unwrap().unwrap();
    assert_eq!(run.state, StoreRunState::Running);
    assert_eq!(run.lease_owner.as_deref(), Some("intruder"));
    let events = env
        .open_store()
        .events_after(profile.id, 0, Some(&run_id), 100)
        .unwrap();
    assert!(events.iter().all(|event| event.event_type != "run.failed"));
}

#[tokio::test]
async fn transient_store_fault_on_heartbeat_waits_instead_of_failing() {
    let env = Env::new("heartbeat-store-fault");
    let profile = env.profile("13800010009");
    env.push_ok(&one_course());
    let detached: JobStatus = serde_json::from_value(
        invoke(
            &env,
            profile.id,
            "study.start",
            json!({"course": "数据结构", "detach": true}),
        )
        .await
        .unwrap(),
    )
    .unwrap();
    let run_id = detached.run_id.clone();
    {
        let conn = rusqlite::Connection::open(&env.db_path).unwrap();
        conn.execute(
            "UPDATE runs SET lease_owner = 'test-owner', lease_until = ?1 WHERE id = ?2",
            rusqlite::params![NOW + 15, run_id],
        )
        .unwrap();
        conn.execute_batch(
            "CREATE TRIGGER inject_lease_store_fault BEFORE UPDATE ON runs
             WHEN NEW.lease_until IS NOT NULL
             BEGIN SELECT RAISE(ABORT, 'injected lease storage fault'); END;",
        )
        .unwrap();
    }
    let calls_before = env.replay.call_count();
    env.push_ok(&chapter_html(&["1001"]));
    env.push_cards_with_tail(&document_card("7001", "jt-doc"));

    let mut ctx = env.context();
    let status = run_study_with(
        &mut ctx,
        profile.id,
        &run_id,
        "test-owner",
        &StudyOptions::default(),
    )
    .await
    .unwrap();
    assert_eq!(status.state, ContractRunState::Waiting);
    assert_eq!(status.waiting_reason, Some(PauseKind::Rate));
    assert_eq!(
        env.replay.call_count(),
        calls_before,
        "存储故障发生在首跳心跳，未发出章节请求"
    );
    let run = env.open_store().run(&run_id).unwrap().unwrap();
    assert_eq!(run.state, StoreRunState::Waiting);
    assert_eq!(
        run.waiting_reason,
        Some(xxt::kernel::store::WaitingReason::Rate)
    );
    assert_eq!(run.lease_owner, None);
    assert_eq!(run.lease_until, None);
    let events = env
        .open_store()
        .events_after(profile.id, 0, Some(&run_id), 100)
        .unwrap();
    assert!(events.iter().all(|event| event.event_type != "run.failed"));
    assert!(events.iter().any(|event| event.event_type == "run.waiting"));
}

#[tokio::test(start_paused = true)]
async fn media_hop_wait_longer_than_lease_renews_heartbeat_and_continues() {
    let env = Env::new("media-hop-renew");
    let profile = env.profile("13800010021");
    env.push_ok(&one_course());
    let detached: JobStatus = serde_json::from_value(
        invoke(
            &env,
            profile.id,
            "study.start",
            json!({"course": "数据结构", "detach": true}),
        )
        .await
        .unwrap(),
    )
    .unwrap();
    let run_id = detached.run_id.clone();
    env.push_ok(&chapter_html(&["1001"]));
    env.push_cards_with_tail(&video_card("obj-hop", "job-hop", 60));
    env.push_ok(&media_status_json("dtoken-hop", 60));
    env.push_ok(r#"{"isPassed":false,"playTime":0,"duration":60}"#);
    env.push_ok(r#"{"isPassed":true,"playTime":60,"duration":60}"#);

    // 记录每次续租写（lease_until 非空）次数，验证等待期间按 ≤5s 周期续租且无重复循环。
    {
        let conn = rusqlite::Connection::open(&env.db_path).unwrap();
        conn.execute_batch(
            "CREATE TABLE lease_heartbeat_log (n INTEGER);
             CREATE TRIGGER log_lease_heartbeat AFTER UPDATE OF lease_until ON runs
             WHEN NEW.lease_until IS NOT NULL AND NEW.lease_until != COALESCE(OLD.lease_until, 0)
             BEGIN INSERT INTO lease_heartbeat_log VALUES (1); END;",
        )
        .unwrap();
    }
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
    let status = run_study_with(&mut ctx, profile.id, &run_id, "hop-owner", &options)
        .await
        .unwrap();
    assert_eq!(status.state, ContractRunState::Done);
    assert_eq!(media_report_calls(&env), 2);
    assert_eq!(sleeper.waits(), vec![75]);
    assert!(
        env.clock.load(Ordering::SeqCst) - started >= 75,
        "hop 等待必须实际超过 15s 租约"
    );
    let heartbeats: i64 = rusqlite::Connection::open(&env.db_path)
        .unwrap()
        .query_row("SELECT COUNT(*) FROM lease_heartbeat_log", [], |row| {
            row.get(0)
        })
        .unwrap();
    assert!(
        (10..=24).contains(&heartbeats),
        "75s 等待应按 5s 周期续租且无重复并发循环，实际 {heartbeats} 次"
    );
    let run = env.open_store().run(&run_id).unwrap().unwrap();
    assert_eq!(run.state, StoreRunState::Done);
    assert_eq!(run.lease_owner, None);

    // 结束后等待时钟继续推进：不得有泄漏的心跳任务继续读时钟/写租约。
    let reads_after_done = reads.load(Ordering::SeqCst);
    tokio::time::sleep(Duration::from_secs(30)).await;
    assert_eq!(reads.load(Ordering::SeqCst), reads_after_done);
}

#[tokio::test(start_paused = true)]
async fn media_hop_takeover_aborts_without_writing_second_report() {
    let env = Env::new("media-hop-steal");
    let profile = env.profile("13800010022");
    env.push_ok(&one_course());
    let detached: JobStatus = serde_json::from_value(
        invoke(
            &env,
            profile.id,
            "study.start",
            json!({"course": "数据结构", "detach": true}),
        )
        .await
        .unwrap(),
    )
    .unwrap();
    let run_id = detached.run_id.clone();
    env.push_ok(&chapter_html(&["1001"]));
    env.push_cards_with_tail(&video_card("obj-steal", "job-steal", 60));
    env.push_ok(&media_status_json("dtoken-steal", 60));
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
    let err = run_study_with(&mut ctx, profile.id, &run_id, "hop-owner", &options)
        .await
        .unwrap_err();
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
    let events = env
        .open_store()
        .events_after(profile.id, 0, Some(&run_id), 100)
        .unwrap();
    assert!(events.iter().all(|event| event.event_type != "run.failed"));
}

#[tokio::test]
async fn legacy_phase_run_checkpoint_resumes_via_run_resume_and_hidden_worker() {
    let env = Env::new("legacy-phase-run");
    let profile = env.profile("13800010023");

    // 路径一：run.resume 接管旧 checkpoint，只读状态后按服务端 isPassed 完成。
    env.push_ok(&one_course());
    let first: JobStatus = serde_json::from_value(
        invoke(
            &env,
            profile.id,
            "study.start",
            json!({"course": "数据结构", "detach": true}),
        )
        .await
        .unwrap(),
    )
    .unwrap();
    overwrite_checkpoint(
        &env,
        &first.run_id,
        &legacy_video_checkpoint("obj-old-1", "job-old-1", 30, 1),
    );
    env.push_ok(&media_status_json("dtoken-old-1", 60));
    env.push_ok(r#"{"isPassed":true,"playTime":60,"duration":60}"#);
    let resumed: JobStatus = serde_json::from_value(
        invoke(&env, profile.id, "run.resume", json!({"run": first.run_id}))
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(resumed.state, ContractRunState::Done);
    assert_eq!(resumed.result.as_ref().unwrap()["passed"], 1);
    assert_eq!(media_report_calls(&env), 1);
    assert_eq!(card_calls(&env), 0, "phase=run 不重跑 discovery");

    // 路径二：隐藏 __worker 同样接管旧 checkpoint。
    env.push_ok(&one_course());
    let second: JobStatus = serde_json::from_value(
        invoke(
            &env,
            profile.id,
            "study.start",
            json!({"course": "数据结构", "detach": true}),
        )
        .await
        .unwrap(),
    )
    .unwrap();
    overwrite_checkpoint(
        &env,
        &second.run_id,
        &legacy_video_checkpoint("obj-old-2", "job-old-2", 30, 1),
    );
    env.push_ok(&media_status_json("dtoken-old-2", 60));
    env.push_ok(r#"{"isPassed":true,"playTime":60,"duration":60}"#);
    let mut ctx = env.context();
    let worker_status = run_worker(&mut ctx, &second.run_id).await.unwrap();
    assert_eq!(worker_status.state, ContractRunState::Done);
    assert_eq!(worker_status.result.as_ref().unwrap()["passed"], 1);
    assert_eq!(media_report_calls(&env), 2);
}

#[tokio::test(start_paused = true)]
async fn media_hop_long_wait_renews_lease_through_run_resume_and_hidden_worker() {
    let env = Env::new("media-hop-paths");
    let profile = env.profile("13800010024");

    // 路径一：run.resume 走默认 TokioSleeper，hop 等待超过租约仍被周期心跳续租。
    env.push_ok(&one_course());
    let first: JobStatus = serde_json::from_value(
        invoke(
            &env,
            profile.id,
            "study.start",
            json!({"course": "数据结构", "detach": true}),
        )
        .await
        .unwrap(),
    )
    .unwrap();
    overwrite_checkpoint(
        &env,
        &first.run_id,
        &legacy_video_checkpoint("obj-resume", "job-resume", 0, 0),
    );
    env.push_ok(&media_status_json("dtoken-resume", 60));
    env.push_ok(r#"{"isPassed":false,"playTime":0,"duration":60}"#);
    env.push_ok(r#"{"isPassed":true,"playTime":60,"duration":60}"#);
    let clock: Arc<dyn Clock> = Arc::new(PausedClock::new(NOW));
    let mut ctx = env.context_with_clock(clock);
    let request = CommandRequest::new(
        "run.resume",
        json!({"run": first.run_id}),
        InvocationSource::Local,
    )
    .with_profile(profile.id);
    let dispatcher = Dispatcher::new(Registry::builtin_with(packs::commands()).unwrap());
    let status: JobStatus =
        serde_json::from_value(dispatcher.invoke(&mut ctx, request).await.unwrap()).unwrap();
    assert_eq!(status.state, ContractRunState::Done);
    assert_eq!(media_report_calls(&env), 2);

    // 路径二：隐藏 __worker 同样完成长 hop 等待。
    env.push_ok(&one_course());
    let second: JobStatus = serde_json::from_value(
        invoke(
            &env,
            profile.id,
            "study.start",
            json!({"course": "数据结构", "detach": true}),
        )
        .await
        .unwrap(),
    )
    .unwrap();
    overwrite_checkpoint(
        &env,
        &second.run_id,
        &legacy_video_checkpoint("obj-worker", "job-worker", 0, 0),
    );
    env.push_ok(&media_status_json("dtoken-worker", 60));
    env.push_ok(r#"{"isPassed":false,"playTime":0,"duration":60}"#);
    env.push_ok(r#"{"isPassed":true,"playTime":60,"duration":60}"#);
    let clock: Arc<dyn Clock> = Arc::new(PausedClock::new(NOW));
    let mut ctx = env.context_with_clock(clock);
    let worker_status = run_worker(&mut ctx, &second.run_id).await.unwrap();
    assert_eq!(worker_status.state, ContractRunState::Done);
    assert_eq!(media_report_calls(&env), 4);
    let run = env.open_store().run(&second.run_id).unwrap().unwrap();
    assert_eq!(run.state, StoreRunState::Done);
    assert_eq!(run.lease_owner, None);
}
