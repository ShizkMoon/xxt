//! v2 控制面离线集成测试：`run.status` / `run.resume` / `events.wait` / `temp.clean` 与隐藏 `__worker`。
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process;
use std::sync::atomic::{AtomicI64, AtomicU32, Ordering};
use std::sync::{Arc, Barrier, Mutex};
use std::time::Duration;
use xxt::chaoxing::{encode_cookies, Platform, ReplayReply, ReplayTransport};
use xxt::kernel::cas::Cas;
use xxt::kernel::challenge::{Challenges, NewChallenge};
use xxt::kernel::command::BoxFuture;
use xxt::kernel::config::Config;
use xxt::kernel::dispatcher::{CommandRequest, Context, InvocationSource};
use xxt::kernel::error::{ErrorCode, KernelError};
use xxt::kernel::events::{append, EventPayload};
use xxt::kernel::gate::{Budget, Gate};
use xxt::kernel::metrics::{metrics_for_path, RunStateCounts};
use xxt::kernel::registry::Registry;
use xxt::kernel::runs::{CreateRun, Runs};
use xxt::kernel::secrets::Secrets;
use xxt::kernel::services::RuntimeServices;
use xxt::kernel::solver::SolverChain;
use xxt::kernel::store::{
    CaptchaPurpose, NewCaptcha, NewProfile, NewRun, NewWriteIntent, Profile, Run, RunKind,
    RunState, Store, WaitingReason, WriteIntentState,
};
use xxt::kernel::temp::TempRoot;
use xxt::kernel::waiter::{RecordingWaiter, TokioWaiter, Waiter};
use xxt::kernel::FixedClock;
use xxt::packs;
use xxt::packs::control::{
    run_worker_with, spawn_detached_worker, KindExecutor, PackExecutor, WorkerOptions,
    EVENTS_RETENTION_ROWS,
};
use xxt::packs::library::{run_materialize, MaterializeTask};
use xxt::proto::transport::{BinaryResponse, Method, Response};
use xxt::proto::ProtoError;
use xxt_core::contract::v2::events::{RunEventData, RunWaitingData};
use xxt_core::contract::v2::write::{WriteResult, WriteStatus};
use xxt_core::contract::v2::{
    AnswerSet, AssetManifest, ChallengeAsset, ChallengePayload, ChallengePurpose,
    CheckpointSummary, EventType, EventVersion, EventsPage, JobStatus, JobStatusVersion, NextStep,
    PauseKind, RunKind as VKind, RunList, RunState as RunStateView, RunStatusOutput, TempCleanData,
};
static NEXT_CASE: AtomicU32 = AtomicU32::new(0);
static NEXT_PROFILE: AtomicI64 = AtomicI64::new(0);
const NOW: i64 = 1_760_000_000;
const COURSE_PAGE: &str = include_str!("fixtures/pages/mooc1_visit_stucoursemiddle.html");
const WORK_LIST: &str = include_str!("fixtures/pages/mooc1_mooc2_work_list.html");
const FINAL_QUIZ: &str = include_str!("fixtures/pages/biz-final-quiz.html");
static TEMP_CLEAN_LOCK: Mutex<()> = Mutex::new(());

#[rustfmt::skip] struct Env { dir: PathBuf, db: PathBuf, keys: Arc<Secrets>, replay: Arc<ReplayTransport>, svc: Arc<RuntimeServices>, cfg: Config, clean: Mutex<Vec<i64>> }

#[rustfmt::skip] impl Env {
    fn new(tag: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("xxt-control-pack-test-{}-{}-{}", process::id(), tag, NEXT_CASE.fetch_add(1, Ordering::SeqCst)));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let db = dir.join("xxt.db");
        let _ = Store::open(&db).unwrap();
        let gate = Arc::new(Gate::new(Store::open(&db).unwrap()).with_budgets([Budget { min_interval_ms: 0, burst: 1, jitter_ms: 0 }; 6]));
        let (keys, replay, cfg) = (Arc::new(Secrets::load_or_create(dir.join("master.key")).unwrap()), Arc::new(ReplayTransport::new(Vec::new())), Config::default());
        let solvers = Arc::new(SolverChain::from_global_config(&cfg).unwrap());
        let platform = Arc::new(Platform::new(gate.clone(), keys.clone(), replay.clone()));
        let svc = Arc::new(RuntimeServices::new(gate, keys.clone(), solvers, platform));
        Self { dir, db, keys, replay, svc, cfg, clean: Mutex::new(Vec::new()) }
    }
    fn store(&self) -> Store { Store::open(&self.db).unwrap() }
    fn ctx(&self, now: i64) -> Context { Context::new(self.store(), TempRoot::new(), Arc::new(FixedClock::new(now)), self.cfg.clone()).with_services(self.svc.clone()) }
    fn ctx_wait(&self, now: i64, w: Arc<dyn Waiter>) -> Context { self.ctx(now).with_waiter(w) }
    fn push(&self, reply: ReplayReply) { self.replay.push(reply); }
    fn push_ok(&self, body: &str) { self.push(resp(200, None, body)); }
    fn push_redirect(&self, loc: &str) { self.push(resp(302, Some(loc.to_string()), String::new())); }
    fn push_binary(&self, body: Vec<u8>) { self.push(ReplayReply::BinaryBody { response: BinaryResponse { status: 200, location: None, content_disposition: None, bytes: 0 }, body }); }
    fn profile(&self, phone: &str, now: i64) -> Profile {
        let map = BTreeMap::from([("_uid".to_string(), "uid-control".to_string()), ("uf".to_string(), "token-control".to_string())]);
        let enc = encode_cookies(&self.keys, phone, &xxt::proto::session::CookieJar::from_map(map)).unwrap();
        let info = NewProfile { phone: phone.to_string(), name: String::new(), uid: "100000001".to_string(), fid: "678".to_string(), cookie_blob_enc: enc };
        let created = self.store().create_profile(info, now).unwrap();
        let unique = 9_000_000 + i64::from(process::id() % 1000) * 1000 + NEXT_PROFILE.fetch_add(1, Ordering::SeqCst);
        let conn = rusqlite::Connection::open(&self.db).unwrap();
        conn.execute("UPDATE profiles SET id = ?1 WHERE id = ?2", rusqlite::params![unique, created.id]).unwrap();
        drop(conn);
        self.clean.lock().unwrap().push(unique);
        self.store().profile(unique).unwrap().unwrap()
    }
    fn posts(&self) -> usize { self.replay.calls().iter().filter(|c| matches!(c.method, Method::Post)).count() }
    fn count(&self, sql: &str) -> i64 { rusqlite::Connection::open(&self.db).unwrap().query_row(sql, [], |r| r.get(0)).unwrap() }
}

#[rustfmt::skip] impl Drop for Env {
    fn drop(&mut self) {
        let root = TempRoot::new().root().to_path_buf();
        for id in self.clean.lock().unwrap().iter() {
            for sub in ["assets", "staging", "agent"] {
                let path = root.join(sub).join(id.to_string());
                let _ = std::fs::remove_dir_all(&path);
                let _ = std::fs::remove_file(&path);
            }
        }
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}
#[rustfmt::skip] fn resp(status: u16, location: Option<String>, body: impl Into<String>) -> ReplayReply {
    ReplayReply::Response(Response { status, location, body: body.into(), set_cookies: Vec::new() })
}
#[rustfmt::skip] async fn invoke_ctx(ctx: &mut Context, pid: Option<i64>, cmd: &str, args: Value) -> Result<Value, KernelError> {
    let mut req = CommandRequest::new(cmd, args, InvocationSource::Local);
    if let Some(id) = pid { req = req.with_profile(id); }
    xxt::kernel::dispatcher::Dispatcher::new(Registry::builtin_with(packs::commands()).unwrap()).invoke(ctx, req).await
}
#[rustfmt::skip] async fn invoke_at(env: &Env, pid: Option<i64>, cmd: &str, args: Value, now: i64) -> Result<Value, KernelError> {
    let mut ctx = env.ctx(now);
    invoke_ctx(&mut ctx, pid, cmd, args).await
}
#[rustfmt::skip] async fn status(env: &Env, pid: i64, args: Value, now: i64) -> Value { invoke_at(env, Some(pid), "run.status", args, now).await.unwrap() }
#[rustfmt::skip] async fn status_err(env: &Env, pid: i64, args: Value, now: i64) -> KernelError { invoke_at(env, Some(pid), "run.status", args, now).await.unwrap_err() }
#[rustfmt::skip] async fn resume(env: &Env, pid: i64, run: &str, now: i64) -> Value { invoke_at(env, Some(pid), "run.resume", json!({"run": run}), now).await.unwrap() }
#[rustfmt::skip] async fn resume_err(env: &Env, pid: i64, run: &str, now: i64) -> KernelError { invoke_at(env, Some(pid), "run.resume", json!({"run": run}), now).await.unwrap_err() }
#[rustfmt::skip] async fn clean(env: &Env, args: Value, now: i64) -> Value { invoke_at(env, None, "temp.clean", args, now).await.unwrap() }
#[rustfmt::skip] async fn clean_err(env: &Env, args: Value, now: i64) -> KernelError { invoke_at(env, None, "temp.clean", args, now).await.unwrap_err() }
#[rustfmt::skip] fn job(v: Value) -> JobStatus { serde_json::from_value(v).unwrap() }
#[rustfmt::skip] fn run_list(v: Value) -> RunList { serde_json::from_value(v).unwrap() }
#[rustfmt::skip] fn events_page(v: Value) -> EventsPage { serde_json::from_value(v).unwrap() }
#[rustfmt::skip] fn cp_all() -> String {
    r#"{"version":1,"course":{"course_id":"23456789","clazz_id":"1122334","cpi":"99","name":"数据结构"},"phase":"run","task_points":[{"key":"quiz:k1:q1","kind":"quiz","knowledge_id":"k1","jobid":"5001","status":"passed"}],"current":0}"#.to_string()
}
#[rustfmt::skip] fn run(env: &Env, pid: i64, kind: RunKind, digest: &str, cp: &str, now: i64) -> String {
    let kind = match kind { RunKind::Study => VKind::Study, RunKind::Submit => VKind::Submit, RunKind::Materialize => VKind::Materialize };
    Runs::new(&mut env.store(), &env.cfg.notify).create_or_reuse(CreateRun { profile_id: pid, kind, input_digest: digest.to_string(), checkpoint: cp.to_string() }, now).unwrap().run.id
}
#[rustfmt::skip] fn event(env: &Env, pid: i64, run_id: Option<&str>, now: i64, waiting: bool) -> i64 {
    let payload = if waiting { EventPayload::RunWaiting(RunWaitingData { reason: PauseKind::Answer, cause: None }) } else { EventPayload::RunDone(RunEventData { next: None }) };
    append(&mut env.store(), pid, run_id, &payload, &env.cfg.notify, now).unwrap().seq
}
#[rustfmt::skip] fn challenge(env: &Env, pid: i64, run_id: &str, expires_at: i64, now: i64) -> String {
    let spec = NewChallenge { profile_id: Some(pid), run_id: Some(run_id.to_string()), purpose: ChallengePurpose::Platform, kind: "image".to_string(), scope: "test".to_string(), payload: ChallengePayload::default(), context: None, expires_at };
    Challenges::new(&mut env.store(), &env.keys).create(spec, now).unwrap().id
}
#[rustfmt::skip] fn ev_count(env: &Env, run_id: &str, types: &str) -> i64 { env.count(&format!("SELECT COUNT(*) FROM events WHERE run_id = '{run_id}' AND type IN ({types})")) }
#[rustfmt::skip] fn lease(env: &Env, run_id: &str, owner: &str, ttl: i64, now: i64) { Runs::new(&mut env.store(), &env.cfg.notify).acquire_lease(run_id, owner, ttl, now).unwrap(); }
#[rustfmt::skip] fn one_course() -> String {
    r#"<!doctype html><html><body>
<div class="course-card">
<a href="https://mooc1.chaoxing.com/visit/stucoursemiddle?courseid=23456789&clazzid=1122334&cpi=99">课程入口</a>
<span class="course-name" title="数据结构"></span>
<p class="line2 color3" title="张老师"></p>
</div></body></html>"#.to_string()
}
#[rustfmt::skip] fn audio_datalist() -> String {
    r#"<!doctype html><html><body><dl class="datalist">
<dt onclick="toOpen('sample.mp3','mp3',3394101,'','','',1,2,'','enc-audio')">sample.mp3</dt>
</dl></body></html>"#.to_string()
}
#[rustfmt::skip] fn work_list_pending() -> String { WORK_LIST.replace("待批阅", "未交").replace("已完成", "未交") }
#[rustfmt::skip] fn work_list_done() -> String { WORK_LIST.replace("待批阅", "已完成").replace("未交", "已完成") }
#[rustfmt::skip] fn answers_for(html: &str) -> AnswerSet {
    use xxt_core::contract::v2::{Answer, AnswerResponse, AnswerSetVersion, BlankAnswer, ChoiceAnswer, FillBlankAnswer, JudgeAnswer, MultiChoiceAnswer, QuestionResponse, TextAnswer};
    let page = xxt::chaoxing::dowork::parse_dowork(html).unwrap();
    let set = packs::library::build_question_set(Some(&page)).unwrap();
    let answers = set.questions.iter().map(|q| {
        let response = match &q.response {
            QuestionResponse::Choice { options } => AnswerResponse::Choice(ChoiceAnswer { option_keys: vec![options[0].key.clone()] }),
            QuestionResponse::MultiChoice { options } => AnswerResponse::MultiChoice(MultiChoiceAnswer { option_keys: vec![options[0].key.clone()] }),
            QuestionResponse::FillBlank { blanks } => AnswerResponse::FillBlank(FillBlankAnswer { blanks: blanks.iter().enumerate().map(|(i, b)| BlankAnswer { index: b.index, text: format!("填空{i}") }).collect() }),
            QuestionResponse::Judge {} => AnswerResponse::Judge(JudgeAnswer { value: true }),
            QuestionResponse::Text { .. } => AnswerResponse::Text(TextAnswer { text: "SECRET_ANSWER_TOKEN_9f3a".to_string(), artifacts: None }),
            QuestionResponse::Unsupported { .. } => panic!("fixture 不应含 unsupported 题"),
            QuestionResponse::Composite {} => panic!("fixture 不应含组合题"),
        };
        Answer { qid: q.qid.clone(), response }
    }).collect();
    AnswerSet { schema_version: AnswerSetVersion, answers }
}
#[rustfmt::skip] async fn wait_raw(env: &Env, pid: i64, args: Value, now: i64, w: Arc<RecordingWaiter>) -> Result<Value, KernelError> {
    let mut ctx = env.ctx_wait(now, w); invoke_ctx(&mut ctx, Some(pid), "events.wait", args).await
}
#[rustfmt::skip] async fn wait_rec(env: &Env, pid: i64, args: Value, now: i64) -> (EventsPage, Arc<RecordingWaiter>) {
    let w = Arc::new(RecordingWaiter::new()); let v = wait_raw(env, pid, args, now, w.clone()).await.unwrap(); (events_page(v), w)
}
#[rustfmt::skip] async fn wait_page(env: &Env, pid: i64, args: Value, now: i64) -> EventsPage { wait_rec(env, pid, args, now).await.0 }
#[rustfmt::skip] async fn wait_err(env: &Env, pid: i64, args: Value, now: i64) -> KernelError { wait_raw(env, pid, args, now, Arc::new(RecordingWaiter::new())).await.unwrap_err() }

#[rustfmt::skip] struct TempFixture { env: Env, p: Profile, temp: TempRoot, cas: Cas, real: i64, clock: i64, old: i64 }
#[rustfmt::skip] fn temp_fixture(tag: &str, phone: &str) -> TempFixture {
    let env = Env::new(tag); let real = xxt::kernel::unix_now(); let p = env.profile(phone, real); let temp = TempRoot::new(); let cas = Cas::new(temp.clone());
    TempFixture { env, p, temp, cas, real, clock: real + 25 * 3600, old: real - 200 * 3600 }
}
#[rustfmt::skip] fn set_mtime(path: &Path, secs: i64) {
    let t = std::time::UNIX_EPOCH + Duration::from_secs(secs as u64); std::fs::OpenOptions::new().write(true).open(path).unwrap().set_modified(t).unwrap();
}

#[tokio::test]
#[rustfmt::skip] async fn run_status_single_and_page_list_are_profile_isolated() {
    let env = Env::new("status");
    let (a, b) = (env.profile("13900000001", NOW), env.profile("13900000002", NOW));
    let cp = cp_all();
    let a1 = run(&env, a.id, RunKind::Study, "d1", &cp, NOW);
    let a2 = run(&env, a.id, RunKind::Materialize, "d2", r#"{"version":1}"#, NOW + 10);
    let b1 = run(&env, b.id, RunKind::Study, "d3", &cp, NOW + 20);
    let one = status(&env, a.id, json!({"run": a1}), NOW + 30).await;
    assert_eq!(one["schema_version"], "xxt.job-status/v1");
    let parsed = job(one.clone());
    assert_eq!(parsed.run_id, a1);
    assert_eq!(parsed.state, RunStateView::Running);
    assert!(parsed.events_cursor >= 0);
    assert_eq!(one, serde_json::to_value(RunStatusOutput::Run(parsed)).unwrap());
    let cross = status_err(&env, a.id, json!({"run": b1}), NOW + 30).await;
    assert_eq!(cross.code(), ErrorCode::NotFound);
    assert_eq!(cross.http_status(), 404);
    let missing = status_err(&env, a.id, json!({"run": "run_missing"}), NOW + 30).await;
    assert_eq!(missing.code(), ErrorCode::NotFound);
    let list = status(&env, a.id, json!({}), NOW + 30).await;
    assert_eq!(list["schema_version"], "xxt.run-list/v1");
    let parsed = run_list(list);
    assert_eq!(parsed.runs.len(), 2);
    assert!(parsed.runs.iter().all(|row| row.run_id == a1 || row.run_id == a2));
    assert_eq!(parsed.runs[0].run_id, a2, "最近更新的在前");
    assert!(parsed.next_cursor.is_none());
    let page1 = run_list(status(&env, a.id, json!({"limit": 1}), NOW + 30).await);
    assert_eq!(page1.runs.len(), 1);
    assert_eq!(page1.runs[0].run_id, a2);
    let cursor = page1.next_cursor.expect("还有下一页");
    let page2 = run_list(status(&env, a.id, json!({"limit": 1, "cursor": cursor}), NOW + 30).await);
    assert_eq!(page2.runs.len(), 1);
    assert_eq!(page2.runs[0].run_id, a1);
    assert!(page2.next_cursor.is_none());
    for args in [json!({"limit": 51}), json!({"cursor": "bogus"}), json!({"run": a1, "limit": 1}), json!({"run": "  "})] {
        let bad = status_err(&env, a.id, args, NOW + 30).await;
        assert_eq!(bad.code(), ErrorCode::InvalidArgs);
    }
    let mut ctx = env.ctx(NOW + 30);
    let nop = invoke_ctx(&mut ctx, None, "run.status", json!({})).await.unwrap_err();
    assert_eq!(nop.code(), ErrorCode::ProfileRequired);
}

#[tokio::test]
#[rustfmt::skip] async fn run_resume_rejects_waiting_answer_and_terminal_runs() {
    let env = Env::new("resume-reject");
    let p = env.profile("13900000003", NOW);
    let cp = cp_all();
    let waiting = run(&env, p.id, RunKind::Study, "answer", &cp, NOW);
    env.store().update_run_state(&waiting, RunState::Waiting, Some(WaitingReason::Answer), None, NOW).unwrap();
    let err = resume_err(&env, p.id, &waiting, NOW).await;
    assert_eq!(err.code(), ErrorCode::Conflict);
    assert_eq!(err.http_status(), 409);
    match err.next() {
        Some(NextStep::Command { command }) => assert_eq!(command.as_slice(), ["study", "answer", waiting.as_str()]),
        other => panic!("waiting(answer) 必须给出 study.answer，收到 {other:?}"),
    }
    let run_row = env.store().run(&waiting).unwrap().unwrap();
    assert_eq!(run_row.state, RunState::Waiting);
    assert_eq!(run_row.waiting_reason, Some(WaitingReason::Answer));
    for (state, digest) in [(RunState::Done, "done"), (RunState::Dead, "dead"), (RunState::Cancelled, "cancelled")] {
        let id = run(&env, p.id, RunKind::Study, digest, &cp, NOW);
        env.store().update_run_state(&id, state, None, None, NOW).unwrap();
        let err = resume_err(&env, p.id, &id, NOW).await;
        assert_eq!(err.code(), ErrorCode::Conflict, "state={}", state.as_str());
    }
    let failed = run(&env, p.id, RunKind::Study, "failed", &cp, NOW);
    env.store().update_run_state(&failed, RunState::Failed, None, None, NOW).unwrap();
    let err = resume_err(&env, p.id, &failed, NOW).await;
    assert_eq!(err.code(), ErrorCode::Conflict);
    assert!(err.message().contains("WriteUnknown"));
    let missing = resume_err(&env, p.id, "run_nope", NOW).await;
    assert_eq!(missing.code(), ErrorCode::NotFound);
}

#[tokio::test]
#[rustfmt::skip] async fn run_resume_window_not_due_then_due_completes_study() {
    let env = Env::new("resume-window");
    let p = env.profile("13900000004", NOW);
    let cp = cp_all();
    let run_id = run(&env, p.id, RunKind::Study, "window", &cp, NOW);
    env.store().update_run_state(&run_id, RunState::Waiting, Some(WaitingReason::Window), Some(NOW + 60), NOW).unwrap();
    let err = resume_err(&env, p.id, &run_id, NOW).await;
    assert_eq!(err.code(), ErrorCode::Conflict);
    assert_eq!(err.http_status(), 409);
    match err.next() {
        Some(NextStep::Retry { after_s }) => assert!((59u32..=61u32).contains(after_s)),
        other => panic!("未到期应给 retry，收到 {other:?}"),
    }
    assert_eq!(err.details().unwrap()["not_before"], json!(NOW + 60));
    let row = env.store().run(&run_id).unwrap().unwrap();
    assert_eq!(row.state, RunState::Waiting);
    assert!(row.lease_owner.is_none());
    let done = job(resume(&env, p.id, &run_id, NOW + 61).await);
    assert_eq!(done.run_id, run_id);
    assert_eq!(done.state, RunStateView::Done);
    assert!(done.result.is_some());
    assert!(done.events_cursor > 0);
    assert_eq!(ev_count(&env, &run_id, "'run.done'"), 1);
}

#[tokio::test]
#[rustfmt::skip] async fn run_resume_running_lease_held_is_busy_and_expired_lease_is_taken_over() {
    let env = Env::new("resume-running");
    let p = env.profile("13900000005", NOW);
    let cp = cp_all();
    let held = run(&env, p.id, RunKind::Study, "held", &cp, NOW);
    lease(&env, &held, "other-owner", 15, NOW);
    let err = resume_err(&env, p.id, &held, NOW + 1).await;
    assert_eq!(err.code(), ErrorCode::RunBusy);
    assert_eq!(err.http_status(), 409);
    let row = env.store().run(&held).unwrap().unwrap();
    assert_eq!(row.state, RunState::Running);
    assert_eq!(row.lease_owner.as_deref(), Some("other-owner"));
    assert!(row.result.is_none());
    let stale = run(&env, p.id, RunKind::Study, "stale", &cp, NOW - 30);
    lease(&env, &stale, "dead-owner", 15, NOW - 30);
    let done = job(resume(&env, p.id, &stale, NOW).await);
    assert_eq!(done.state, RunStateView::Done);
    let row = env.store().run(&stale).unwrap().unwrap();
    assert_eq!(row.state, RunState::Done);
    assert!(row.lease_owner.is_none());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[rustfmt::skip] async fn run_resume_concurrent_callers_only_one_succeeds() {
    let env = Arc::new(Env::new("resume-race"));
    let p = env.profile("13900000006", NOW);
    let cp = cp_all();
    let run_id = run(&env, p.id, RunKind::Study, "race", &cp, NOW);
    env.store().update_run_state(&run_id, RunState::Waiting, Some(WaitingReason::Window), Some(NOW), NOW).unwrap();
    let barrier = Arc::new(Barrier::new(2));
    let mut handles = Vec::new();
    for _ in 0..2 {
        let (barrier, env_ref) = (Arc::clone(&barrier), Arc::clone(&env));
        let run_id = run_id.clone();
        let profile_id = p.id;
        handles.push(std::thread::spawn(move || {
            barrier.wait();
            let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
            rt.block_on(async move {
                let mut ctx = env_ref.ctx(NOW);
                invoke_ctx(&mut ctx, Some(profile_id), "run.resume", json!({"run": run_id})).await
            })
        }));
    }
    let mut ok_count = 0;
    let mut errors = Vec::new();
    for handle in handles {
        match handle.join().unwrap() {
            Ok(value) => { ok_count += 1; assert_eq!(value["state"], "done"); }
            Err(err) => errors.push(err.code()),
        }
    }
    assert_eq!(ok_count, 1, "并发 resume 只能一个成功");
    assert_eq!(errors.len(), 1);
    assert!(matches!(errors[0], ErrorCode::Conflict | ErrorCode::RunBusy));
    let row = env.store().run(&run_id).unwrap().unwrap();
    assert_eq!(row.state, RunState::Done);
    assert_eq!(ev_count(&env, &run_id, "'run.done'"), 1);
}

#[tokio::test]
#[rustfmt::skip] async fn run_resume_materialize_rate_wait_not_due_then_completes_from_checkpoint() {
    let env = Env::new("resume-materialize");
    let p = env.profile("13900000007", NOW);
    env.push_ok(&one_course());
    env.push_ok(&audio_datalist());
    env.push(ReplayReply::Error(ProtoError::Risk { endpoint: "mooc2-ans/coursedata/stu-datalist".to_string(), until: Some((NOW + 60) * 1000) }));
    let task = MaterializeTask::CourseDownload { course: "数据结构".to_string(), clazzid: None, material: Some(3394101) };
    let mut ctx = env.ctx(NOW);
    let created = packs::library::create_materialize_run(&mut ctx, p.id, task).await.unwrap();
    let run_id = created.run_id.clone();
    let mut ctx = env.ctx(NOW);
    let waiting = run_materialize(&mut ctx, p.id, &run_id, "setup").await.unwrap();
    assert_eq!(waiting.state, RunStateView::Waiting);
    assert_eq!(waiting.waiting_reason, Some(PauseKind::Rate));
    let err = resume_err(&env, p.id, &run_id, NOW).await;
    assert_eq!(err.code(), ErrorCode::Conflict);
    assert!(matches!(err.next(), Some(NextStep::Retry { .. })));
    env.push_ok(&one_course());
    env.push_ok(&audio_datalist());
    env.push_redirect("https://pan-yz.chaoxingcdn.com/media/retry.mp3");
    env.push_binary(b"ID3\x04\x00\x00\x00\x00\x00\x00control-pack-mp3-fixture-body".to_vec());
    let done = job(resume(&env, p.id, &run_id, NOW + 70).await);
    assert_eq!(done.state, RunStateView::Done);
    let manifest: AssetManifest = serde_json::from_value(done.result.unwrap()).unwrap();
    assert_eq!(manifest.stats.materialized, 1);
}

#[tokio::test]
#[rustfmt::skip] async fn run_resume_captcha_requires_consumed_or_expired_challenge() {
    let env = Env::new("resume-captcha");
    let p = env.profile("13900000008", NOW);
    let cp = cp_all();
    let waiting_run = |digest: &str, not_before: Option<i64>| {
        let id = run(&env, p.id, RunKind::Study, digest, &cp, NOW);
        env.store().update_run_state(&id, RunState::Waiting, Some(WaitingReason::Captcha), not_before, NOW).unwrap();
        id
    };
    let pending_run = waiting_run("cap-pending", None);
    let _pending_challenge = challenge(&env, p.id, &pending_run, NOW + 300, NOW);
    let err = resume_err(&env, p.id, &pending_run, NOW + 1).await;
    assert_eq!(err.code(), ErrorCode::Conflict);
    assert_eq!(err.details().unwrap()["challenge_state"], "pending");
    let row = env.store().run(&pending_run).unwrap().unwrap();
    assert_eq!(row.state, RunState::Waiting);
    assert_eq!(row.waiting_reason, Some(WaitingReason::Captcha));
    let consumed_run = waiting_run("cap-consumed", None);
    let consumed_challenge = challenge(&env, p.id, &consumed_run, NOW + 300, NOW);
    {
        let mut store = env.store();
        let mut ch = Challenges::new(&mut store, &env.keys);
        ch.claim(&consumed_challenge, "agent", NOW).unwrap();
        ch.complete(&consumed_challenge, "agent", NOW).unwrap();
    }
    assert_eq!(job(resume(&env, p.id, &consumed_run, NOW + 1).await).state, RunStateView::Done);
    let expired_run = waiting_run("cap-expired", None);
    let _expired_challenge = challenge(&env, p.id, &expired_run, NOW + 5, NOW);
    {
        let mut store = env.store();
        let mut ch = Challenges::new(&mut store, &env.keys);
        ch.reap(NOW + 10).unwrap();
    }
    assert_eq!(job(resume(&env, p.id, &expired_run, NOW + 10).await).state, RunStateView::Done);
    let not_due = waiting_run("cap-notdue", Some(NOW + 30));
    let not_due_challenge = challenge(&env, p.id, &not_due, NOW + 300, NOW);
    {
        let mut store = env.store();
        let mut ch = Challenges::new(&mut store, &env.keys);
        ch.claim(&not_due_challenge, "agent", NOW).unwrap();
        ch.complete(&not_due_challenge, "agent", NOW).unwrap();
    }
    let err = resume_err(&env, p.id, &not_due, NOW).await;
    assert_eq!(err.code(), ErrorCode::Conflict);
    assert!(matches!(err.next(), Some(NextStep::Retry { .. })));
}

#[tokio::test]
#[rustfmt::skip] async fn run_resume_captcha_failed_challenge_is_cleared_and_study_advances() {
    let env = Env::new("resume-captcha-failed");
    let p = env.profile("13900000010", NOW);
    let cp = cp_all();
    let run_id = run(&env, p.id, RunKind::Study, "cap-failed", &cp, NOW);
    env.store().update_run_state(&run_id, RunState::Waiting, Some(WaitingReason::Captcha), None, NOW).unwrap();
    let challenge_id = challenge(&env, p.id, &run_id, NOW + 300, NOW);
    {
        let mut store = env.store();
        let mut ch = Challenges::new(&mut store, &env.keys);
        ch.claim(&challenge_id, "agent", NOW).unwrap();
        ch.reject(&challenge_id, "agent", NOW, 1).unwrap();
    }
    let row = env.store().captcha(&challenge_id).unwrap().unwrap();
    assert_eq!(row.state.as_str(), "failed");
    assert_eq!(job(resume(&env, p.id, &run_id, NOW + 1).await).state, RunStateView::Done);
}

#[tokio::test]
#[rustfmt::skip] async fn run_resume_failed_write_unknown_reconciles_readonly_and_never_reposts() {
    let env = Env::new("resume-unknown");
    let p = env.profile("13900000009", NOW);
    let answers = answers_for(FINAL_QUIZ);
    let pending = work_list_pending();
    let one = one_course();
    for body in [one.as_str(), COURSE_PAGE, pending.as_str(), FINAL_QUIZ, r#"{"status":3}"#] { env.push_ok(body); }
    env.push(ReplayReply::Error(ProtoError::Transport("connection reset".to_string())));
    let args = json!({"course": "数据结构", "n": 1, "answers": serde_json::to_value(&answers).unwrap(), "dry_run": false, "yes": true});
    let first = invoke_at(&env, Some(p.id), "homework.submit", args, NOW).await.unwrap();
    assert_eq!(first["status"], "unknown");
    let run_id = first["run_id"].as_str().unwrap().to_string();
    assert_eq!(env.posts(), 1);
    let row = env.store().run(&run_id).unwrap().unwrap();
    assert_eq!(row.state, RunState::Failed);
    let result: WriteResult = serde_json::from_str(row.result.as_deref().unwrap()).unwrap();
    assert_eq!(result.status, WriteStatus::Unknown);
    env.push_ok(&one_course());
    env.push_ok(&pending);
    let calls_before = env.replay.calls().len();
    let still = job(resume(&env, p.id, &run_id, NOW + 1).await);
    assert_eq!(still.state, RunStateView::Failed);
    assert_eq!(env.posts(), 1);
    let new_calls = &env.replay.calls()[calls_before..];
    assert!(new_calls.iter().all(|call| !matches!(call.method, Method::Post)), "只读回查不能发 POST");
    env.push_ok(&one_course());
    env.push_ok(&work_list_done());
    let done = job(resume(&env, p.id, &run_id, NOW + 2).await);
    assert_eq!(done.state, RunStateView::Done);
    assert_eq!(env.posts(), 1);
    let intent = env.store().write_intent(p.id, first["business_key"].as_str().unwrap()).unwrap().unwrap();
    assert_eq!(intent.state, WriteIntentState::Confirmed);
}

#[tokio::test]
#[rustfmt::skip] async fn events_wait_replays_after_cursor_and_filters_run_and_profile() {
    let env = Env::new("events-replay");
    let (a, b) = (env.profile("13900000020", NOW), env.profile("13900000021", NOW));
    let s1 = event(&env, a.id, Some("run_a1"), NOW, true);
    let s2 = event(&env, a.id, Some("run_a2"), NOW + 1, false);
    let s3 = event(&env, b.id, Some("run_b1"), NOW + 1, true);
    let w = Arc::new(RecordingWaiter::new());
    let raw = wait_raw(&env, a.id, json!({"after": 0, "timeout": 5}), NOW + 2, w.clone()).await.unwrap();
    assert_eq!(raw["schema_version"], "xxt.events/v1");
    let page = events_page(raw);
    assert_eq!(page.events.len(), 2);
    assert_eq!(page.events[0].seq, s1);
    assert_eq!(page.events[0].schema_version, EventVersion);
    assert_eq!(page.events[0].event_type, EventType::RunWaiting);
    assert_eq!(page.events[0].run_id.as_deref(), Some("run_a1"));
    assert_eq!(page.events[0].data["reason"], "answer");
    assert_eq!(page.events[0].profile_id, a.id);
    assert_eq!(page.events[1].seq, s2);
    assert_eq!(page.events[1].event_type, EventType::RunDone);
    assert_eq!(page.next_cursor, s2);
    assert!(w.waits().is_empty(), "有事件时不等待");
    assert!(page.events.iter().all(|event| event.seq != s3), "profile 隔离");
    let page = wait_page(&env, a.id, json!({"after": s1, "run": "run_a2", "timeout": 5}), NOW + 2).await;
    assert_eq!(page.events.len(), 1);
    assert_eq!(page.events[0].seq, s2);
    assert_eq!(page.next_cursor, s2);
    let page = wait_page(&env, a.id, json!({"run": "run_a1", "timeout": 0}), NOW + 2).await;
    assert_eq!(page.events.len(), 1);
    assert_eq!(page.events[0].seq, s1);
    assert_eq!(page.next_cursor, s1);
    let page = wait_page(&env, b.id, json!({"after": 0, "timeout": 0}), NOW + 2).await;
    assert_eq!(page.events.len(), 1);
    assert_eq!(page.events[0].seq, s3);
    assert_eq!(page.next_cursor, s3);
}

#[tokio::test]
#[rustfmt::skip] async fn events_wait_times_out_with_empty_page_and_waits_from_latest_without_cursor() {
    let env = Env::new("events-timeout");
    let p = env.profile("13900000022", NOW);
    let s1 = event(&env, p.id, Some("run_x"), NOW, true);
    let (page, w) = wait_rec(&env, p.id, json!({"timeout": 2}), NOW + 1).await;
    assert!(page.events.is_empty());
    assert_eq!(page.next_cursor, s1);
    assert_eq!(w.waits(), vec![Duration::from_secs(1), Duration::from_secs(1)]);
    let (page, w) = wait_rec(&env, p.id, json!({"after": s1, "timeout": 0}), NOW + 1).await;
    assert!(page.events.is_empty());
    assert_eq!(page.next_cursor, s1);
    assert!(w.waits().is_empty());
    let s2 = event(&env, p.id, Some("run_x"), NOW + 2, false);
    let (page, w) = wait_rec(&env, p.id, json!({"after": s1, "timeout": 5}), NOW + 2).await;
    assert_eq!(page.events.len(), 1);
    assert_eq!(page.events[0].seq, s2);
    assert_eq!(page.next_cursor, s2);
    assert!(w.waits().is_empty());
    let page = wait_page(&env, p.id, json!({"run": "run_without_events", "timeout": 0}), NOW + 2).await;
    assert!(page.events.is_empty());
    assert_eq!(page.next_cursor, s2);
    let (page, w) = wait_rec(&env, p.id, json!({"after": s2, "timeout": 2}), NOW + 3).await;
    assert!(page.events.is_empty());
    assert_eq!(page.next_cursor, s2);
    assert_eq!(w.waits(), vec![Duration::from_secs(1), Duration::from_secs(1)]);
}

#[tokio::test]
#[rustfmt::skip] async fn events_wait_retention_truncates_old_cursors_and_run_replay_skips_old_events() {
    let env = Env::new("events-retention");
    let p = env.profile("13900000023", NOW);
    let old_seq = event(&env, p.id, Some("run_r"), NOW - 8 * 24 * 3600, true);
    let new_seq = event(&env, p.id, Some("run_r"), NOW, false);
    let err = wait_err(&env, p.id, json!({"after": 0, "timeout": 0}), NOW + 1).await;
    assert_eq!(err.code(), ErrorCode::EventsTruncated);
    assert_eq!(err.http_status(), 409);
    let details = err.details().unwrap();
    assert_eq!(details["latest_cursor"], json!(new_seq));
    assert_eq!(details["retention_secs"], json!(7 * 24 * 3600));
    let page = wait_page(&env, p.id, json!({"after": old_seq, "timeout": 0}), NOW + 1).await;
    assert_eq!(page.events.len(), 1);
    assert_eq!(page.events[0].seq, new_seq);
    assert_eq!(page.next_cursor, new_seq);
    let page = wait_page(&env, p.id, json!({"run": "run_r", "timeout": 0}), NOW + 1).await;
    assert_eq!(page.events.len(), 1);
    assert_eq!(page.events[0].seq, new_seq);
    assert_eq!(page.next_cursor, new_seq);
}

#[tokio::test]
#[rustfmt::skip] async fn events_wait_row_window_truncates_beyond_retention_rows() {
    let env = Env::new("events-rows");
    let p = env.profile("13900000024", NOW);
    let mut conn = rusqlite::Connection::open(&env.db).unwrap();
    let tx = conn.transaction().unwrap();
    {
        let mut stmt = tx.prepare("INSERT INTO events (profile_id, run_id, type, payload, created_at) VALUES (?1, NULL, 'run.waiting', '{\"reason\":\"answer\"}', ?2)").unwrap();
        for _ in 0..(EVENTS_RETENTION_ROWS + 5) { stmt.execute(rusqlite::params![p.id, NOW]).unwrap(); }
    }
    tx.commit().unwrap();
    drop(conn);
    let err = wait_err(&env, p.id, json!({"after": 0, "timeout": 0}), NOW + 1).await;
    assert_eq!(err.code(), ErrorCode::EventsTruncated);
    let latest = err.details().unwrap()["latest_cursor"].as_i64().unwrap();
    assert!(latest > EVENTS_RETENTION_ROWS);
    let page = wait_page(&env, p.id, json!({"after": latest - 1, "timeout": 0}), NOW + 1).await;
    assert_eq!(page.events.len(), 1);
    assert_eq!(page.events[0].seq, latest);
    assert_eq!(page.next_cursor, latest);
}

#[tokio::test]
#[rustfmt::skip] async fn events_wait_validates_arguments_and_requires_profile() {
    let env = Env::new("events-args");
    let p = env.profile("13900000025", NOW);
    for args in [json!({"timeout": 61}), json!({"timeout": 100}), json!({"after": -1}), json!({"run": "   "})] {
        let err = invoke_at(&env, Some(p.id), "events.wait", args.clone(), NOW).await.unwrap_err();
        assert_eq!(err.code(), ErrorCode::InvalidArgs, "args={args}");
    }
    let mut ctx = env.ctx(NOW);
    let err = invoke_ctx(&mut ctx, None, "events.wait", json!({"timeout": 0})).await.unwrap_err();
    assert_eq!(err.code(), ErrorCode::ProfileRequired);
}

#[tokio::test]
#[allow(clippy::await_holding_lock)]
#[rustfmt::skip] async fn temp_clean_dry_run_reports_without_deleting_and_real_clean_frees_quota() {
    let _guard = TEMP_CLEAN_LOCK.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    let TempFixture { env, p, cas, clock, old, .. } = temp_fixture("temp-dry", "13900000030");
    let put_old = |body: &[u8]| {
        let blob = cas.put_bytes(Some(p.id), body, None).unwrap().blob;
        set_mtime(&blob.path, old);
        blob
    };
    let bytes = b"temp-clean-fixture-body-001".to_vec();
    let blob = put_old(&bytes);
    let out = clean(&env, json!({"dry_run": true}), clock).await;
    assert_eq!(out["schema_version"], "xxt.result/v1");
    assert_eq!(out["command"], "temp.clean");
    assert_eq!(out["ok"], true);
    let data: TempCleanData = serde_json::from_value(out["data"].clone()).unwrap();
    assert!(data.would_delete);
    assert!(data.files >= 1);
    assert!(data.bytes >= bytes.len() as u64);
    assert!(blob.path.exists(), "dry-run 不删除文件");
    assert!(cas.usage(Some(p.id)).unwrap() >= bytes.len() as u64);
    let out = clean(&env, json!({}), clock).await;
    let data: TempCleanData = serde_json::from_value(out["data"].clone()).unwrap();
    assert!(!data.would_delete);
    assert!(data.files >= 1);
    assert!(!blob.path.exists());
    assert_eq!(cas.usage(Some(p.id)).unwrap(), 0);
    for bad in ["7", "d", "0d", "7x", "-1d", "7D", "7天", " "] {
        let err = clean_err(&env, json!({"older_than": bad, "dry_run": true}), clock).await;
        assert_eq!(err.code(), ErrorCode::InvalidArgs, "older_than={bad:?}");
    }
}

#[tokio::test]
#[allow(clippy::await_holding_lock)]
#[rustfmt::skip] async fn temp_clean_protects_challenge_run_intent_and_valid_claim_workspace() {
    let _guard = TEMP_CLEAN_LOCK.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    let TempFixture { env, p, temp, cas, real, clock, old } = temp_fixture("temp-protect", "13900000031");
    let put_old = |body: &[u8]| {
        let blob = cas.put_bytes(Some(p.id), body, None).unwrap().blob;
        set_mtime(&blob.path, old);
        blob
    };
    let challenge_blob = put_old(b"challenge-blob-body");
    {
        let mut store = env.store();
        let mut ch = Challenges::new(&mut store, &env.keys);
        ch.create(NewChallenge {
            profile_id: Some(p.id), run_id: None, purpose: ChallengePurpose::Platform, kind: "image".to_string(),
            scope: "test".to_string(),
            payload: ChallengePayload { prompt: None, context: None, assets: vec![ChallengeAsset {
                sha256: challenge_blob.sha256.clone(), mime: "image/png".to_string(), bytes: 20, role: Some("challenge".to_string()),
            }] },
            context: None, expires_at: clock + 300,
        }, real).unwrap();
    }
    let checkpoint_blob = put_old(b"checkpoint-blob-body");
    let checkpoint = json!({"version": 1, "refs": [format!("blob:{}", checkpoint_blob.sha256)]}).to_string();
    let active_run = run(&env, p.id, RunKind::Materialize, "active", &checkpoint, real);
    let intent_blob = put_old(b"write-intent-blob-body");
    {
        let mut store = env.store();
        store.record_write_intent(NewWriteIntent {
            profile_id: p.id, business_key: "bk-temp-clean".to_string(), run_id: active_run.clone(),
            step_key: "step-1".to_string(), request_digest: intent_blob.sha256.clone(),
        }, real).unwrap();
    }
    let claim_run = run(&env, p.id, RunKind::Study, "claim", &cp_all(), real);
    {
        let mut store = env.store();
        store.update_run_state(&claim_run, RunState::Waiting, Some(WaitingReason::Answer), None, real).unwrap();
        let conn = rusqlite::Connection::open(&env.db).unwrap();
        conn.execute("UPDATE runs SET lease_owner = ?1, lease_until = ?2 WHERE id = ?3",
            rusqlite::params![format!("claim:{}", "a".repeat(64)), clock + 600, claim_run]).unwrap();
    }
    let claim_workspace = temp.agent_workspace(p.id, &claim_run, "attempt-1").unwrap();
    let claim_file = claim_workspace.join("answers.json");
    std::fs::write(&claim_file, b"{}").unwrap();
    let residual_workspace = temp.agent_workspace(p.id, "run_residual", "attempt-old").unwrap();
    std::fs::write(residual_workspace.join("answers.json"), b"{}").unwrap();
    let residual_run_dir = residual_workspace.parent().unwrap().to_path_buf();
    let fresh_workspace = temp.agent_workspace(p.id, "run_fresh", "attempt-fresh").unwrap();
    let fresh_file = fresh_workspace.join("answers.json");
    std::fs::write(&fresh_file, b"{}").unwrap();
    set_mtime(&fresh_file, clock);
    let leftover_blob = put_old(b"leftover-blob-body");
    let staging_file = temp.staging_scope_dir(p.id).unwrap().join("upload-old.bin");
    std::fs::write(&staging_file, b"staging-old").unwrap();
    set_mtime(&staging_file, old);
    let out = clean(&env, json!({}), clock).await;
    let data: TempCleanData = serde_json::from_value(out["data"].clone()).unwrap();
    assert!(!data.would_delete);
    assert!(data.files >= 3, "至少删掉 leftover blob、staging 文件与残留工作区");
    for (path, expected, msg) in [
        (&challenge_blob.path, true, "未消费 challenge 的 blob 受保护"),
        (&checkpoint_blob.path, true, "非终态 run checkpoint 的 blob 受保护"),
        (&intent_blob.path, true, "活跃 write_intent 的 blob 受保护"),
        (&claim_file, true, "有效 study claim 的工作区受保护"),
        (&residual_workspace, false, "Agent 残留工作区按 24h TTL 删除"),
        (&residual_run_dir, false, "空的 run 目录一并清理"),
        (&fresh_file, true, "未过 24h 的 Agent 工作区保留"),
        (&leftover_blob.path, false, "无引用旧 blob 删除"),
        (&staging_file, false, "staging 旧文件删除"),
    ] {
        assert_eq!(path.exists(), expected, "{msg}");
    }
    let row = env.store().run(&active_run).unwrap().unwrap();
    assert_eq!(row.state, RunState::Running);
    assert_eq!(env.count("SELECT COUNT(*) FROM write_intents WHERE state = 'intent'"), 1);
}

#[tokio::test]
#[allow(clippy::await_holding_lock)]
#[rustfmt::skip] async fn temp_clean_protects_whole_scope_on_malformed_challenge_and_stays_inside_temp_root() {
    let _guard = TEMP_CLEAN_LOCK.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    let TempFixture { env, p, cas, real, clock, old, .. } = temp_fixture("temp-malformed", "13900000032");
    let blob = cas.put_bytes(Some(p.id), b"malformed-challenge-protected", None).unwrap().blob;
    set_mtime(&blob.path, old);
    {
        let mut store = env.store();
        store.create_captcha(NewCaptcha {
            id: "cap_malformed_shape".to_string(), profile_id: Some(p.id), run_id: None, purpose: CaptchaPurpose::Platform,
            kind: "image".to_string(), scope: "test".to_string(), payload: r#"{"assets":"not-a-list"}"#.to_string(),
            context_enc: None, expires_at: clock + 300,
        }, real).unwrap();
    }
    {
        let mut store = env.store();
        store.create_run(NewRun {
            id: "../escape".to_string(), profile_id: p.id, kind: RunKind::Study,
            input_digest: "escape".to_string(), checkpoint: "{}".to_string(),
        }, real).unwrap();
        store.update_run_state("../escape", RunState::Waiting, Some(WaitingReason::Answer), None, real).unwrap();
        let conn = rusqlite::Connection::open(&env.db).unwrap();
        conn.execute("UPDATE runs SET lease_owner = ?1, lease_until = ?2 WHERE id = '../escape'",
            rusqlite::params![format!("claim:{}", "b".repeat(64)), clock + 600]).unwrap();
    }
    let outside = std::env::temp_dir().join(format!("xxt-outside-control-{}-{}.tmp", process::id(), NEXT_CASE.fetch_add(1, Ordering::SeqCst)));
    std::fs::write(&outside, b"outside-temp-root").unwrap();
    set_mtime(&outside, old);
    let out = clean(&env, json!({}), clock).await;
    assert_eq!(out["schema_version"], "xxt.result/v1");
    assert!(blob.path.exists(), "畸形 challenge payload 时保守保护整个 scope");
    assert!(outside.exists(), "TempRoot 之外的文件不碰");
    let _ = std::fs::remove_file(&outside);
}

#[tokio::test]
#[allow(clippy::await_holding_lock)]
#[rustfmt::skip] async fn temp_clean_skips_active_workspace_on_sharing_conflict_and_succeeds() {
    let _guard = TEMP_CLEAN_LOCK.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    let TempFixture { env, p, temp, clock, old, .. } = temp_fixture("temp-busy", "13900000033");
    let workspace = temp.agent_workspace(p.id, "run_busy_cleanup", "attempt-busy").unwrap();
    let answers = workspace.join("answers.json");
    std::fs::write(&answers, b"{}").unwrap();
    set_mtime(&answers, old);
    let held = {
        #[cfg(windows)]
        {
            use std::os::windows::fs::OpenOptionsExt as _;
            std::fs::OpenOptions::new().read(true).share_mode(0).open(&answers).unwrap()
        }
        #[cfg(not(windows))]
        {
            std::fs::File::open(&answers).unwrap()
        }
    };
    let out = clean(&env, json!({}), clock).await;
    assert_eq!(out["schema_version"], "xxt.result/v1");
    assert_eq!(out["ok"], true);
    assert!(answers.exists(), "被活跃句柄占用的工作区应跳过");
    assert!(workspace.exists(), "被活跃句柄占用的工作区目录不应被半删");
    drop(held);
    let out = clean(&env, json!({}), clock).await;
    assert_eq!(out["ok"], true);
    assert!(!workspace.exists(), "句柄释放后再次清理应删除工作区");
    assert!(!answers.exists());
}

#[rustfmt::skip] struct Rec(Mutex<Vec<String>>);

#[rustfmt::skip] impl Rec { fn kinds(&self) -> Vec<String> { self.0.lock().unwrap().clone() } }

#[rustfmt::skip] impl KindExecutor for Rec {
    fn execute<'a>(&'a self, _ctx: &'a mut Context, _pid: i64, run: &'a Run, _owner: &'a str) -> BoxFuture<'a, Result<JobStatus, KernelError>> {
        self.0.lock().unwrap().push(run.kind.as_str().to_string());
        Box::pin(async move { Ok(dummy_status(run)) })
    }
}

#[rustfmt::skip] struct Hang;

#[rustfmt::skip] impl KindExecutor for Hang {
    fn execute<'a>(&'a self, _ctx: &'a mut Context, _pid: i64, _run: &'a Run, _owner: &'a str) -> BoxFuture<'a, Result<JobStatus, KernelError>> {
        Box::pin(async move { std::future::pending::<Result<JobStatus, KernelError>>().await })
    }
}
#[rustfmt::skip] fn dummy_status(run: &Run) -> JobStatus {
    let kind = match run.kind { RunKind::Study => VKind::Study, RunKind::Submit => VKind::Submit, RunKind::Materialize => VKind::Materialize };
    let state = match run.state {
        RunState::Running => RunStateView::Running, RunState::Waiting => RunStateView::Waiting, RunState::Done => RunStateView::Done,
        RunState::Failed => RunStateView::Failed, RunState::Dead => RunStateView::Dead, RunState::Cancelled => RunStateView::Cancelled,
    };
    JobStatus {
        schema_version: JobStatusVersion, run_id: run.id.clone(), kind, state, waiting_reason: None, not_before: None,
        progress: CheckpointSummary { bytes: 0 }, result: None, attempts: 0, events_cursor: 0, created_at: 0, updated_at: 0,
    }
}
#[rustfmt::skip] fn options_with(ex: Arc<dyn KindExecutor>) -> WorkerOptions { WorkerOptions { heartbeat_interval: Duration::from_secs(3600), executor: ex, waiter: Arc::new(TokioWaiter) } }

#[tokio::test]
#[rustfmt::skip] async fn worker_dispatches_each_kind_and_guards_reentry() {
    let env = Env::new("worker-dispatch");
    let p = env.profile("13900000040", NOW);
    let cp = cp_all();
    let study = run(&env, p.id, RunKind::Study, "w-study", &cp, NOW);
    let submit = run(&env, p.id, RunKind::Submit, "w-submit", "{}", NOW);
    let materialize = run(&env, p.id, RunKind::Materialize, "w-materialize", r#"{"version":1}"#, NOW);
    let ex = Arc::new(Rec(Mutex::new(Vec::new())));
    for run_id in [&study, &submit, &materialize] {
        let mut ctx = env.ctx(NOW);
        let status = run_worker_with(&mut ctx, run_id, options_with(ex.clone())).await.unwrap();
        assert_eq!(&status.run_id, run_id);
        assert_eq!(status.state, RunStateView::Running);
    }
    let kinds = ex.kinds();
    assert_eq!(kinds.len(), 3);
    for expected in ["study", "submit", "materialize"] {
        assert!(kinds.iter().any(|kind| kind == expected), "缺 {expected}: {kinds:?}");
    }
    let mut ctx = env.ctx(NOW + 1);
    let err = run_worker_with(&mut ctx, &study, options_with(ex.clone())).await.unwrap_err();
    assert_eq!(err.code(), ErrorCode::RunBusy);
    assert_eq!(ex.kinds().len(), 3);
    let row = env.store().run(&study).unwrap().unwrap();
    assert!(row.lease_owner.as_deref().is_some_and(|owner| owner.starts_with("worker:")));
    assert_eq!(row.state, RunState::Running);
    let ex2 = Arc::new(Rec(Mutex::new(Vec::new())));
    let mut ctx = env.ctx(NOW + 16);
    let status = run_worker_with(&mut ctx, &study, options_with(ex2.clone())).await.unwrap();
    assert_eq!(status.run_id, study);
    assert_eq!(ex2.kinds(), vec!["study".to_string()]);
}

#[tokio::test]
#[rustfmt::skip] async fn worker_real_study_run_completes_and_rejects_terminal_or_waiting_answer() {
    let env = Env::new("worker-real");
    let p = env.profile("13900000041", NOW);
    let cp = cp_all();
    let due = run(&env, p.id, RunKind::Study, "w-due", &cp, NOW);
    env.store().update_run_state(&due, RunState::Waiting, Some(WaitingReason::Window), Some(NOW), NOW).unwrap();
    let pack = || options_with(Arc::new(PackExecutor));
    let mut ctx = env.ctx(NOW);
    let status = run_worker_with(&mut ctx, &due, pack()).await.unwrap();
    assert_eq!(status.state, RunStateView::Done);
    let mut ctx = env.ctx(NOW + 1);
    let done_err = run_worker_with(&mut ctx, &due, pack()).await.unwrap_err();
    assert_eq!(done_err.code(), ErrorCode::Conflict);
    let waiting = run(&env, p.id, RunKind::Study, "w-answer", &cp, NOW);
    env.store().update_run_state(&waiting, RunState::Waiting, Some(WaitingReason::Answer), None, NOW).unwrap();
    let mut ctx = env.ctx(NOW + 1);
    let answer_err = run_worker_with(&mut ctx, &waiting, pack()).await.unwrap_err();
    assert_eq!(answer_err.code(), ErrorCode::Conflict);
    assert!(matches!(answer_err.next(), Some(NextStep::Command { command }) if command.first().map(String::as_str) == Some("study")));
    let mut ctx = env.ctx(NOW + 1);
    let missing = run_worker_with(&mut ctx, "run_absent", pack()).await.unwrap_err();
    assert_eq!(missing.code(), ErrorCode::NotFound);
    let bad = spawn_detached_worker("-evil").unwrap_err();
    assert_eq!(bad.kind(), std::io::ErrorKind::InvalidInput);
}

#[tokio::test]
#[rustfmt::skip] async fn worker_stops_without_overwriting_when_heartbeat_loses_lease() {
    let env = Env::new("worker-heartbeat");
    let p = env.profile("13900000042", NOW);
    let run_id = run(&env, p.id, RunKind::Study, "w-heartbeat", &cp_all(), NOW);
    let mut ctx = env.ctx(NOW);
    let db = env.db.clone();
    let steal_run = run_id.clone();
    let steal = async move {
        tokio::time::sleep(Duration::from_millis(40)).await;
        let conn = rusqlite::Connection::open(&db).unwrap();
        conn.execute("UPDATE runs SET lease_owner = 'intruder', lease_until = ?1 WHERE id = ?2", rusqlite::params![NOW + 30, steal_run]).unwrap();
    };
    let options = WorkerOptions { heartbeat_interval: Duration::from_millis(5), executor: Arc::new(Hang), waiter: Arc::new(TokioWaiter) };
    let (result, _) = tokio::join!(run_worker_with(&mut ctx, &run_id, options), steal);
    let err = result.unwrap_err();
    assert_eq!(err.code(), ErrorCode::RunBusy);
    assert_eq!(err.details().unwrap()["lease_lost"], true);
    let row = env.store().run(&run_id).unwrap().unwrap();
    assert_eq!(row.state, RunState::Running, "租约丢失时不能写终态");
    assert_eq!(row.lease_owner.as_deref(), Some("intruder"));
    assert!(row.result.is_none());
    assert_eq!(ev_count(&env, &run_id, "'run.done','run.failed','run.waiting'"), 0, "租约丢失时不写事件");
}

#[test]
#[rustfmt::skip] fn control_pack_registers_four_commands() {
    let commands = packs::control::commands();
    let ids: Vec<&'static str> = commands.iter().map(|c| c.spec().id()).collect();
    assert_eq!(ids, ["events.wait", "run.resume", "run.status", "temp.clean"]);
    let registry = Registry::builtin_with(packs::commands()).unwrap();
    let manifest = registry.manifest();
    for id in ["events.wait", "run.resume", "run.status", "temp.clean"] {
        assert!(manifest.commands.iter().any(|row| row.id == id), "manifest 缺 {id}");
        assert!(registry.schema(id).is_some(), "schema 缺 {id}");
    }
    assert!(registry.schema("__worker").is_none(), "__worker 不进 manifest / schema");
    for (id, required) in [("temp.clean", false), ("run.status", true)] {
        let row = manifest.commands.iter().find(|row| row.id == id).unwrap();
        assert_eq!(row.requires_profile, required);
    }
}

#[tokio::test]
#[rustfmt::skip] async fn run_resume_auth_and_manual_waits_wake_study_and_recheck_checkpoint() {
    let env = Env::new("resume-auth-manual");
    let p = env.profile("13900000011", NOW);
    let cp = cp_all();
    for (reason, digest) in [(WaitingReason::Auth, "auth-wait"), (WaitingReason::Manual, "manual-wait")] {
        let run_id = run(&env, p.id, RunKind::Study, digest, &cp, NOW);
        env.store().update_run_state(&run_id, RunState::Waiting, Some(reason), None, NOW).unwrap();
        let done = job(resume(&env, p.id, &run_id, NOW + 1).await);
        assert_eq!(done.state, RunStateView::Done, "waiting({}) 应被唤醒", reason.as_str());
    }
}

#[tokio::test]
#[rustfmt::skip] async fn run_resume_failed_write_unknown_study_is_readonly_and_keeps_failed() {
    let env = Env::new("resume-study-unknown");
    let p = env.profile("13900000012", NOW);
    let run_id = run(&env, p.id, RunKind::Study, "study-unknown", &cp_all(), NOW);
    env.store().update_run_state(&run_id, RunState::Failed, None, None, NOW).unwrap();
    {
        let mut store = env.store();
        store.record_write_intent(NewWriteIntent {
            profile_id: p.id, business_key: "study:23456789:quiz:k1:q1:1".to_string(), run_id: run_id.clone(),
            step_key: "quiz_submit".to_string(), request_digest: "d".repeat(64),
        }, NOW).unwrap();
        store.resolve_write_intent(p.id, "study:23456789:quiz:k1:q1:1", WriteIntentState::Unknown, Some("submit:unknown"), NOW).unwrap();
    }
    let calls_before = env.replay.call_count();
    let out = job(resume(&env, p.id, &run_id, NOW + 1).await);
    assert_eq!(out.state, RunStateView::Failed, "无法判定时保持 failed，不发写");
    assert_eq!(env.replay.call_count(), calls_before, "study 只读回查未发网络请求");
    let intent = env.store().write_intent(p.id, "study:23456789:quiz:k1:q1:1").unwrap().unwrap();
    assert_eq!(intent.state, WriteIntentState::Unknown);
}

#[tokio::test]
#[rustfmt::skip] async fn events_wait_dispatcher_records_wait_metrics() {
    let env = Env::new("events-metrics");
    let p = env.profile("13900000024", NOW);
    let first = event(&env, p.id, Some("run_metric"), NOW, true);
    let page = wait_page(&env, p.id, json!({"after": 0, "timeout": 0}), NOW + 1).await;
    assert_eq!(page.events[0].seq, first);
    let metrics = metrics_for_path(&env.db).expect("Gate 已登记指标实例");
    let text = metrics.render(false, &RunStateCounts::default());
    assert!(text.contains("xxt_events_waits_total{outcome=\"event\"} 1"), "events wait counter missing:\n{text}");
    assert!(text.contains("xxt_events_wait_seconds_count{outcome=\"event\"} 1"), "events wait histogram missing:\n{text}");
    let page = wait_page(&env, p.id, json!({"after": first, "timeout": 0}), NOW + 1).await;
    assert!(page.events.is_empty());
    let text = metrics.render(false, &RunStateCounts::default());
    assert!(text.contains("xxt_events_waits_total{outcome=\"timeout\"} 1"), "events wait timeout counter missing:\n{text}");
    assert!(text.contains("xxt_events_wait_seconds_count{outcome=\"timeout\"} 1"), "events wait timeout histogram missing:\n{text}");
    assert!(text.contains("xxt_events_waits_total{outcome=\"event\"} 1"));
}
