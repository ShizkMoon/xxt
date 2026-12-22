//! v2 控制面离线集成测试：`run.status` / `run.resume` / `events.wait` / `temp.clean` 与隐藏
//! `__worker`。全部使用内存 / 回放平台与注入等待器，不访问网络、不真睡。

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process;
use std::sync::atomic::{AtomicI64, AtomicU32, Ordering};
use std::sync::{Arc, Barrier, Mutex};
use std::time::Duration;

use serde_json::{json, Value};
use xxt::chaoxing::{encode_cookies, Platform, ReplayReply, ReplayTransport};
use xxt::kernel::cas::Cas;
use xxt::kernel::challenge::{Challenges, NewChallenge};
use xxt::kernel::command::BoxFuture;
use xxt::kernel::config::Config;
use xxt::kernel::dispatcher::{CommandRequest, Context, Dispatcher, InvocationSource};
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
use xxt::packs::study::state::{
    StudyCourse, StudyPhase, StudyState, TaskKind, TaskPoint, TaskStatus, STUDY_STATE_VERSION,
};
use xxt::proto::transport::{BinaryResponse, Method, Response};
use xxt::proto::ProtoError;
use xxt_core::contract::v2::events::{EventRecord, RunEventData, RunWaitingData};
use xxt_core::contract::v2::write::WriteResult;
use xxt_core::contract::v2::{
    AssetManifest, ChallengeAsset, ChallengePayload, ChallengePurpose, CheckpointSummary,
    EventType, EventsPage, JobStatus, JobStatusVersion, NextStep, PauseKind, RunList,
    RunState as RunStateView, RunStatusOutput, TempCleanData,
};

static NEXT_CASE: AtomicU32 = AtomicU32::new(0);
static NEXT_PROFILE: AtomicI64 = AtomicI64::new(0);

const NOW: i64 = 1_760_000_000;
const COURSE_PAGE: &str = include_str!("fixtures/pages/mooc1_visit_stucoursemiddle.html");
const WORK_LIST: &str = include_str!("fixtures/pages/mooc1_mooc2_work_list.html");
const FINAL_QUIZ: &str = include_str!("fixtures/pages/biz-final-quiz.html");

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
            "xxt-control-pack-test-{}-{}-{}",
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
        let dir = TestDir::new(tag);
        let db_path = dir.dir.join("xxt.db");
        let _ = Store::open(&db_path).unwrap();
        let gate = Arc::new(Gate::new(Store::open(&db_path).unwrap()).with_budgets(zero_budgets()));
        let secrets = Arc::new(Secrets::load_or_create(dir.dir.join("master.key")).unwrap());
        let replay = Arc::new(ReplayTransport::new(Vec::new()));
        let config = Config::default();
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

    fn context_with_waiter(&self, now: i64, waiter: Arc<dyn Waiter>) -> Context {
        self.context(now).with_waiter(waiter)
    }

    fn push(&self, reply: ReplayReply) {
        self.replay.push(reply);
    }

    fn push_ok(&self, body: &str) {
        self.push(ok(body));
    }

    fn push_redirect(&self, location: &str) {
        self.push(ReplayReply::Response(Response {
            status: 302,
            location: Some(location.to_string()),
            body: String::new(),
            set_cookies: Vec::new(),
        }));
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
        map.insert("_uid".to_string(), "uid-control".to_string());
        map.insert("uf".to_string(), "token-control".to_string());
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
        let unique = 9_000_000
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

    fn post_count(&self) -> usize {
        self.replay
            .calls()
            .iter()
            .filter(|call| matches!(call.method, Method::Post))
            .count()
    }

    fn count(&self, sql: &str) -> i64 {
        let conn = rusqlite::Connection::open(&self.db_path).unwrap();
        conn.query_row(sql, [], |row| row.get(0)).unwrap()
    }
}

impl Drop for Env {
    fn drop(&mut self) {
        let temp = TempRoot::new();
        let root = temp.root().to_path_buf();
        for id in self.clean_profiles.lock().unwrap().iter() {
            let name = id.to_string();
            for sub in ["assets", "staging", "agent"] {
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

fn err(reply: ProtoError) -> ReplayReply {
    ReplayReply::Error(reply)
}

fn dispatcher() -> Dispatcher {
    Dispatcher::new(Registry::builtin_with(packs::commands()).unwrap())
}

async fn invoke_ctx(
    ctx: &mut Context,
    profile_id: Option<i64>,
    command: &str,
    args: Value,
) -> Result<Value, KernelError> {
    let mut request = CommandRequest::new(command, args, InvocationSource::Local);
    if let Some(id) = profile_id {
        request = request.with_profile(id);
    }
    dispatcher().invoke(ctx, request).await
}

async fn invoke_at(
    env: &Env,
    profile_id: Option<i64>,
    command: &str,
    args: Value,
    now: i64,
) -> Result<Value, KernelError> {
    let mut ctx = env.context(now);
    invoke_ctx(&mut ctx, profile_id, command, args).await
}

fn all_passed_checkpoint() -> String {
    let state = StudyState {
        version: STUDY_STATE_VERSION,
        course: StudyCourse {
            course_id: "23456789".to_string(),
            clazz_id: "1122334".to_string(),
            cpi: "99".to_string(),
            name: "数据结构".to_string(),
        },
        phase: StudyPhase::Run,
        task_points: vec![TaskPoint {
            key: "quiz:k1:q1".to_string(),
            kind: TaskKind::Quiz,
            knowledge_id: "k1".to_string(),
            object_id: None,
            jobid: Some("5001".to_string()),
            other_info: None,
            jtoken: None,
            duration_secs: 0,
            status: TaskStatus::Passed,
            blocked_reason: None,
            playing_secs: 0,
            reports: 0,
            recoveries: 0,
            instant_probed: false,
            rejected_observation: None,
            rt: None,
            att_duration: None,
            att_duration_enc: None,
            video_face_capture_enc: None,
            card_page: None,
        }],
        current: 0,
        quiz: None,
    };
    state.encode().unwrap()
}

fn create_run(
    env: &Env,
    profile_id: i64,
    kind: RunKind,
    digest: &str,
    checkpoint: &str,
    now: i64,
) -> String {
    let mut store = env.open_store();
    let contract_kind = match kind {
        RunKind::Study => xxt_core::contract::v2::RunKind::Study,
        RunKind::Submit => xxt_core::contract::v2::RunKind::Submit,
        RunKind::Materialize => xxt_core::contract::v2::RunKind::Materialize,
    };
    Runs::new(&mut store, &env.config.notify)
        .create_or_reuse(
            CreateRun {
                profile_id,
                kind: contract_kind,
                input_digest: digest.to_string(),
                checkpoint: checkpoint.to_string(),
            },
            now,
        )
        .unwrap()
        .run
        .id
}

fn append_waiting_event(env: &Env, profile_id: i64, run_id: Option<&str>, now: i64) -> i64 {
    let mut store = env.open_store();
    append(
        &mut store,
        profile_id,
        run_id,
        &EventPayload::RunWaiting(RunWaitingData {
            reason: PauseKind::Answer,
            cause: None,
        }),
        &env.config.notify,
        now,
    )
    .unwrap()
    .seq
}

fn append_done_event(env: &Env, profile_id: i64, run_id: Option<&str>, now: i64) -> i64 {
    let mut store = env.open_store();
    append(
        &mut store,
        profile_id,
        run_id,
        &EventPayload::RunDone(RunEventData { next: None }),
        &env.config.notify,
        now,
    )
    .unwrap()
    .seq
}

fn create_challenge(env: &Env, profile_id: i64, run_id: &str, expires_at: i64, now: i64) -> String {
    let mut store = env.open_store();
    let mut challenges = Challenges::new(&mut store, &env.secrets);
    challenges
        .create(
            NewChallenge {
                profile_id: Some(profile_id),
                run_id: Some(run_id.to_string()),
                purpose: ChallengePurpose::Platform,
                kind: "image".to_string(),
                scope: "test".to_string(),
                payload: ChallengePayload::default(),
                context: None,
                expires_at,
            },
            now,
        )
        .unwrap()
        .id
}

// ---- run.status ----

#[tokio::test]
async fn run_status_single_and_page_list_are_profile_isolated() {
    let env = Env::new("status");
    let a = env.create_profile("13900000001", NOW);
    let b = env.create_profile("13900000002", NOW);
    let checkpoint = all_passed_checkpoint();
    let a1 = create_run(&env, a.id, RunKind::Study, "d1", &checkpoint, NOW);
    let a2 = create_run(
        &env,
        a.id,
        RunKind::Materialize,
        "d2",
        r#"{"version":1}"#,
        NOW + 10,
    );
    let b1 = create_run(&env, b.id, RunKind::Study, "d3", &checkpoint, NOW + 20);

    let one = invoke_at(&env, Some(a.id), "run.status", json!({"run": a1}), NOW + 30)
        .await
        .unwrap();
    assert_eq!(one["schema_version"], "xxt.job-status/v1");
    let parsed: JobStatus = serde_json::from_value(one.clone()).unwrap();
    assert_eq!(parsed.run_id, a1);
    assert_eq!(parsed.state, RunStateView::Running);
    assert!(parsed.events_cursor >= 0);
    assert_eq!(
        one,
        serde_json::to_value(RunStatusOutput::Run(parsed)).unwrap()
    );

    let cross = invoke_at(&env, Some(a.id), "run.status", json!({"run": b1}), NOW + 30)
        .await
        .unwrap_err();
    assert_eq!(cross.code(), ErrorCode::NotFound);
    assert_eq!(cross.http_status(), 404);
    let missing = invoke_at(
        &env,
        Some(a.id),
        "run.status",
        json!({"run": "run_missing"}),
        NOW + 30,
    )
    .await
    .unwrap_err();
    assert_eq!(missing.code(), ErrorCode::NotFound);

    let list = invoke_at(&env, Some(a.id), "run.status", json!({}), NOW + 30)
        .await
        .unwrap();
    assert_eq!(list["schema_version"], "xxt.run-list/v1");
    let parsed: RunList = serde_json::from_value(list.clone()).unwrap();
    assert_eq!(parsed.runs.len(), 2);
    assert!(parsed
        .runs
        .iter()
        .all(|row| row.run_id == a1 || row.run_id == a2));
    assert_eq!(parsed.runs[0].run_id, a2, "最近更新的在前");
    assert!(parsed.next_cursor.is_none());

    let page1 = invoke_at(
        &env,
        Some(a.id),
        "run.status",
        json!({"limit": 1}),
        NOW + 30,
    )
    .await
    .unwrap();
    let parsed1: RunList = serde_json::from_value(page1).unwrap();
    assert_eq!(parsed1.runs.len(), 1);
    assert_eq!(parsed1.runs[0].run_id, a2);
    let cursor = parsed1.next_cursor.expect("还有下一页");
    let page2 = invoke_at(
        &env,
        Some(a.id),
        "run.status",
        json!({"limit": 1, "cursor": cursor}),
        NOW + 30,
    )
    .await
    .unwrap();
    let parsed2: RunList = serde_json::from_value(page2).unwrap();
    assert_eq!(parsed2.runs.len(), 1);
    assert_eq!(parsed2.runs[0].run_id, a1);
    assert!(parsed2.next_cursor.is_none());

    for args in [
        json!({"limit": 51}),
        json!({"cursor": "bogus"}),
        json!({"run": a1, "limit": 1}),
        json!({"run": "  "}),
    ] {
        let bad = invoke_at(&env, Some(a.id), "run.status", args, NOW + 30)
            .await
            .unwrap_err();
        assert_eq!(bad.code(), ErrorCode::InvalidArgs);
    }

    let mut ctx = env.context(NOW + 30);
    let no_profile = invoke_ctx(&mut ctx, None, "run.status", json!({}))
        .await
        .unwrap_err();
    assert_eq!(no_profile.code(), ErrorCode::ProfileRequired);
}

// ---- run.resume ----

#[tokio::test]
async fn run_resume_rejects_waiting_answer_and_terminal_runs() {
    let env = Env::new("resume-reject");
    let p = env.create_profile("13900000003", NOW);
    let checkpoint = all_passed_checkpoint();
    let waiting = create_run(&env, p.id, RunKind::Study, "answer", &checkpoint, NOW);
    env.open_store()
        .update_run_state(
            &waiting,
            RunState::Waiting,
            Some(WaitingReason::Answer),
            None,
            NOW,
        )
        .unwrap();
    let err = invoke_at(&env, Some(p.id), "run.resume", json!({"run": waiting}), NOW)
        .await
        .unwrap_err();
    assert_eq!(err.code(), ErrorCode::Conflict);
    assert_eq!(err.http_status(), 409);
    match err.next() {
        Some(NextStep::Command { command }) => {
            assert_eq!(command.as_slice(), ["study", "answer", waiting.as_str()]);
        }
        other => panic!("waiting(answer) 必须给出 study.answer，收到 {other:?}"),
    }
    let run = env.open_store().run(&waiting).unwrap().unwrap();
    assert_eq!(run.state, RunState::Waiting);
    assert_eq!(run.waiting_reason, Some(WaitingReason::Answer));

    for (state, digest) in [
        (RunState::Done, "done"),
        (RunState::Dead, "dead"),
        (RunState::Cancelled, "cancelled"),
    ] {
        let id = create_run(&env, p.id, RunKind::Study, digest, &checkpoint, NOW);
        env.open_store()
            .update_run_state(&id, state, None, None, NOW)
            .unwrap();
        let err = invoke_at(&env, Some(p.id), "run.resume", json!({"run": id}), NOW)
            .await
            .unwrap_err();
        assert_eq!(err.code(), ErrorCode::Conflict, "state={}", state.as_str());
    }

    // 非 WriteUnknown 的 failed 不可恢复。
    let failed = create_run(&env, p.id, RunKind::Study, "failed", &checkpoint, NOW);
    env.open_store()
        .update_run_state(&failed, RunState::Failed, None, None, NOW)
        .unwrap();
    let err = invoke_at(&env, Some(p.id), "run.resume", json!({"run": failed}), NOW)
        .await
        .unwrap_err();
    assert_eq!(err.code(), ErrorCode::Conflict);
    assert!(err.message().contains("WriteUnknown"));

    let missing = invoke_at(
        &env,
        Some(p.id),
        "run.resume",
        json!({"run": "run_nope"}),
        NOW,
    )
    .await
    .unwrap_err();
    assert_eq!(missing.code(), ErrorCode::NotFound);
}

#[tokio::test]
async fn run_resume_window_not_due_then_due_completes_study() {
    let env = Env::new("resume-window");
    let p = env.create_profile("13900000004", NOW);
    let checkpoint = all_passed_checkpoint();
    let run_id = create_run(&env, p.id, RunKind::Study, "window", &checkpoint, NOW);
    env.open_store()
        .update_run_state(
            &run_id,
            RunState::Waiting,
            Some(WaitingReason::Window),
            Some(NOW + 60),
            NOW,
        )
        .unwrap();

    let err = invoke_at(&env, Some(p.id), "run.resume", json!({"run": run_id}), NOW)
        .await
        .unwrap_err();
    assert_eq!(err.code(), ErrorCode::Conflict);
    assert_eq!(err.http_status(), 409);
    match err.next() {
        Some(NextStep::Retry { after_s }) => assert!((59u32..=61u32).contains(after_s)),
        other => panic!("未到期应给 retry，收到 {other:?}"),
    }
    assert_eq!(err.details().unwrap()["not_before"], json!(NOW + 60));
    let run = env.open_store().run(&run_id).unwrap().unwrap();
    assert_eq!(run.state, RunState::Waiting);
    assert!(run.lease_owner.is_none());

    let done = invoke_at(
        &env,
        Some(p.id),
        "run.resume",
        json!({"run": run_id}),
        NOW + 61,
    )
    .await
    .unwrap();
    let job: JobStatus = serde_json::from_value(done).unwrap();
    assert_eq!(job.state, RunStateView::Done);
    assert_eq!(job.run_id, run_id);
    assert!(job.result.is_some());
    assert!(job.events_cursor > 0);
    assert_eq!(
        env.count(&format!(
            "SELECT COUNT(*) FROM events WHERE run_id = '{run_id}' AND type = 'run.done'"
        )),
        1
    );
}

#[tokio::test]
async fn run_resume_running_lease_held_is_busy_and_expired_lease_is_taken_over() {
    let env = Env::new("resume-running");
    let p = env.create_profile("13900000005", NOW);
    let checkpoint = all_passed_checkpoint();

    let held = create_run(&env, p.id, RunKind::Study, "held", &checkpoint, NOW);
    {
        let mut store = env.open_store();
        Runs::new(&mut store, &env.config.notify)
            .acquire_lease(&held, "other-owner", 15, NOW)
            .unwrap();
    }
    let err = invoke_at(
        &env,
        Some(p.id),
        "run.resume",
        json!({"run": held}),
        NOW + 1,
    )
    .await
    .unwrap_err();
    assert_eq!(err.code(), ErrorCode::RunBusy);
    assert_eq!(err.http_status(), 409);
    let run = env.open_store().run(&held).unwrap().unwrap();
    assert_eq!(run.state, RunState::Running);
    assert_eq!(run.lease_owner.as_deref(), Some("other-owner"));
    assert!(run.result.is_none());

    let stale = create_run(&env, p.id, RunKind::Study, "stale", &checkpoint, NOW - 30);
    {
        let mut store = env.open_store();
        Runs::new(&mut store, &env.config.notify)
            .acquire_lease(&stale, "dead-owner", 15, NOW - 30)
            .unwrap();
    }
    let done = invoke_at(&env, Some(p.id), "run.resume", json!({"run": stale}), NOW)
        .await
        .unwrap();
    let job: JobStatus = serde_json::from_value(done).unwrap();
    assert_eq!(job.state, RunStateView::Done);
    let run = env.open_store().run(&stale).unwrap().unwrap();
    assert_eq!(run.state, RunState::Done);
    assert!(run.lease_owner.is_none());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn run_resume_concurrent_callers_only_one_succeeds() {
    let env = Arc::new(Env::new("resume-race"));
    let p = env.create_profile("13900000006", NOW);
    let checkpoint = all_passed_checkpoint();
    let run_id = create_run(&env, p.id, RunKind::Study, "race", &checkpoint, NOW);
    env.open_store()
        .update_run_state(
            &run_id,
            RunState::Waiting,
            Some(WaitingReason::Window),
            Some(NOW),
            NOW,
        )
        .unwrap();

    let barrier = Arc::new(Barrier::new(2));
    let mut handles = Vec::new();
    for _ in 0..2 {
        let barrier = Arc::clone(&barrier);
        let env_ref = Arc::clone(&env);
        let run_id = run_id.clone();
        let profile_id = p.id;
        handles.push(std::thread::spawn(move || {
            barrier.wait();
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            runtime.block_on(async move {
                let mut ctx = env_ref.context(NOW);
                invoke_ctx(
                    &mut ctx,
                    Some(profile_id),
                    "run.resume",
                    json!({"run": run_id}),
                )
                .await
            })
        }));
    }
    let mut ok_count = 0;
    let mut errors = Vec::new();
    for handle in handles {
        match handle.join().unwrap() {
            Ok(value) => {
                ok_count += 1;
                assert_eq!(value["state"], "done");
            }
            Err(err) => errors.push(err.code()),
        }
    }
    assert_eq!(ok_count, 1, "并发 resume 只能一个成功");
    assert_eq!(errors.len(), 1);
    assert!(matches!(
        errors[0],
        ErrorCode::Conflict | ErrorCode::RunBusy
    ));
    let run = env.open_store().run(&run_id).unwrap().unwrap();
    assert_eq!(run.state, RunState::Done);
    assert_eq!(
        env.count(&format!(
            "SELECT COUNT(*) FROM events WHERE run_id = '{run_id}' AND type = 'run.done'"
        )),
        1
    );
}

#[tokio::test]
async fn run_resume_materialize_rate_wait_not_due_then_completes_from_checkpoint() {
    let env = Env::new("resume-materialize");
    let p = env.create_profile("13900000007", NOW);
    env.push_ok(&one_course());
    env.push_ok(&audio_datalist());
    env.push(err(ProtoError::Risk {
        endpoint: "mooc2-ans/coursedata/stu-datalist".to_string(),
        until: Some((NOW + 60) * 1000),
    }));

    let task = MaterializeTask::CourseDownload {
        course: "数据结构".to_string(),
        clazzid: None,
        material: Some(3394101),
    };
    let mut ctx = env.context(NOW);
    let job = packs::library::create_materialize_run(&mut ctx, p.id, task)
        .await
        .unwrap();
    let run_id = job.run_id.clone();
    let mut ctx = env.context(NOW);
    let waiting = run_materialize(&mut ctx, p.id, &run_id, "setup")
        .await
        .unwrap();
    assert_eq!(waiting.state, RunStateView::Waiting);
    assert_eq!(waiting.waiting_reason, Some(PauseKind::Rate));

    let err = invoke_at(&env, Some(p.id), "run.resume", json!({"run": run_id}), NOW)
        .await
        .unwrap_err();
    assert_eq!(err.code(), ErrorCode::Conflict);
    assert!(matches!(err.next(), Some(NextStep::Retry { .. })));

    env.push_ok(&one_course());
    env.push_ok(&audio_datalist());
    env.push_redirect("https://pan-yz.chaoxingcdn.com/media/retry.mp3");
    env.push_binary(mp3_bytes(), None);
    let done = invoke_at(
        &env,
        Some(p.id),
        "run.resume",
        json!({"run": run_id}),
        NOW + 70,
    )
    .await
    .unwrap();
    let job: JobStatus = serde_json::from_value(done).unwrap();
    assert_eq!(job.state, RunStateView::Done);
    let manifest: AssetManifest = serde_json::from_value(job.result.unwrap()).unwrap();
    assert_eq!(manifest.stats.materialized, 1);
}

#[tokio::test]
async fn run_resume_captcha_requires_consumed_or_expired_challenge() {
    let env = Env::new("resume-captcha");
    let p = env.create_profile("13900000008", NOW);
    let checkpoint = all_passed_checkpoint();

    // (a) pending：拒绝并保持等待。
    let pending_run = create_run(&env, p.id, RunKind::Study, "cap-pending", &checkpoint, NOW);
    env.open_store()
        .update_run_state(
            &pending_run,
            RunState::Waiting,
            Some(WaitingReason::Captcha),
            None,
            NOW,
        )
        .unwrap();
    let _pending_challenge = create_challenge(&env, p.id, &pending_run, NOW + 300, NOW);
    let err = invoke_at(
        &env,
        Some(p.id),
        "run.resume",
        json!({"run": pending_run}),
        NOW + 1,
    )
    .await
    .unwrap_err();
    assert_eq!(err.code(), ErrorCode::Conflict);
    assert_eq!(err.details().unwrap()["challenge_state"], "pending");
    let run = env.open_store().run(&pending_run).unwrap().unwrap();
    assert_eq!(run.state, RunState::Waiting);
    assert_eq!(run.waiting_reason, Some(WaitingReason::Captcha));

    // (b) consumed：唤醒并按 checkpoint 完成。
    let consumed_run = create_run(&env, p.id, RunKind::Study, "cap-consumed", &checkpoint, NOW);
    env.open_store()
        .update_run_state(
            &consumed_run,
            RunState::Waiting,
            Some(WaitingReason::Captcha),
            None,
            NOW,
        )
        .unwrap();
    let consumed_challenge = create_challenge(&env, p.id, &consumed_run, NOW + 300, NOW);
    {
        let mut store = env.open_store();
        let mut challenges = Challenges::new(&mut store, &env.secrets);
        challenges.claim(&consumed_challenge, "agent", NOW).unwrap();
        challenges
            .complete(&consumed_challenge, "agent", NOW)
            .unwrap();
    }
    let done = invoke_at(
        &env,
        Some(p.id),
        "run.resume",
        json!({"run": consumed_run}),
        NOW + 1,
    )
    .await
    .unwrap();
    let job: JobStatus = serde_json::from_value(done).unwrap();
    assert_eq!(job.state, RunStateView::Done);

    // (c) expired（reap 置 expired）：同样唤醒。
    let expired_run = create_run(&env, p.id, RunKind::Study, "cap-expired", &checkpoint, NOW);
    env.open_store()
        .update_run_state(
            &expired_run,
            RunState::Waiting,
            Some(WaitingReason::Captcha),
            None,
            NOW,
        )
        .unwrap();
    let _expired_challenge = create_challenge(&env, p.id, &expired_run, NOW + 5, NOW);
    {
        let mut store = env.open_store();
        let mut challenges = Challenges::new(&mut store, &env.secrets);
        challenges.reap(NOW + 10).unwrap();
    }
    let done = invoke_at(
        &env,
        Some(p.id),
        "run.resume",
        json!({"run": expired_run}),
        NOW + 10,
    )
    .await
    .unwrap();
    let job: JobStatus = serde_json::from_value(done).unwrap();
    assert_eq!(job.state, RunStateView::Done);

    // (d) 挑战已消费但 not_before 未到：仍按 not_before 拒绝。
    let not_due = create_run(&env, p.id, RunKind::Study, "cap-notdue", &checkpoint, NOW);
    env.open_store()
        .update_run_state(
            &not_due,
            RunState::Waiting,
            Some(WaitingReason::Captcha),
            Some(NOW + 30),
            NOW,
        )
        .unwrap();
    let not_due_challenge = create_challenge(&env, p.id, &not_due, NOW + 300, NOW);
    {
        let mut store = env.open_store();
        let mut challenges = Challenges::new(&mut store, &env.secrets);
        challenges.claim(&not_due_challenge, "agent", NOW).unwrap();
        challenges
            .complete(&not_due_challenge, "agent", NOW)
            .unwrap();
    }
    let err = invoke_at(&env, Some(p.id), "run.resume", json!({"run": not_due}), NOW)
        .await
        .unwrap_err();
    assert_eq!(err.code(), ErrorCode::Conflict);
    assert!(matches!(err.next(), Some(NextStep::Retry { .. })));
}

#[tokio::test]
async fn run_resume_failed_write_unknown_reconciles_readonly_and_never_reposts() {
    let env = Env::new("resume-unknown");
    let p = env.create_profile("13900000009", NOW);
    let answers = answers_for(FINAL_QUIZ);
    let pending = work_list_pending();
    push_commit_sequence(
        &env,
        &pending,
        r#"{"status":3}"#,
        ReplayReply::Error(ProtoError::Transport("connection reset".to_string())),
    );
    let first = invoke_at(
        &env,
        Some(p.id),
        "homework.submit",
        submit_args(&answers, false, true),
        NOW,
    )
    .await
    .unwrap();
    assert_eq!(first["status"], "unknown");
    let run_id = first["run_id"].as_str().unwrap().to_string();
    assert_eq!(env.post_count(), 1);
    let run = env.open_store().run(&run_id).unwrap().unwrap();
    assert_eq!(run.state, RunState::Failed);
    let result: WriteResult = serde_json::from_str(run.result.as_deref().unwrap()).unwrap();
    assert_eq!(
        result.status,
        xxt_core::contract::v2::write::WriteStatus::Unknown
    );

    // 平台仍显示未交：只读回查，保持 failed，不重发 POST。
    env.push_ok(&course_list_html());
    env.push_ok(&pending);
    let calls_before = env.replay.calls().len();
    let still = invoke_at(
        &env,
        Some(p.id),
        "run.resume",
        json!({"run": run_id}),
        NOW + 1,
    )
    .await
    .unwrap();
    let job: JobStatus = serde_json::from_value(still).unwrap();
    assert_eq!(job.state, RunStateView::Failed);
    assert_eq!(env.post_count(), 1);
    let new_calls = &env.replay.calls()[calls_before..];
    assert!(
        new_calls
            .iter()
            .all(|call| !matches!(call.method, Method::Post)),
        "只读回查不能发 POST"
    );

    // 平台显示已完成：只读确认并转 done，仍不重发 POST。
    env.push_ok(&course_list_html());
    env.push_ok(&work_list_done());
    let done = invoke_at(
        &env,
        Some(p.id),
        "run.resume",
        json!({"run": run_id}),
        NOW + 2,
    )
    .await
    .unwrap();
    let job: JobStatus = serde_json::from_value(done).unwrap();
    assert_eq!(job.state, RunStateView::Done);
    assert_eq!(env.post_count(), 1);
    let intent = env
        .open_store()
        .write_intent(p.id, first["business_key"].as_str().unwrap())
        .unwrap()
        .unwrap();
    assert_eq!(intent.state, WriteIntentState::Confirmed);
}

// ---- fixtures for answer/submit tests ----

fn one_course() -> String {
    r#"<!doctype html><html><body>
<div class="course-card">
<a href="https://mooc1.chaoxing.com/visit/stucoursemiddle?courseid=23456789&clazzid=1122334&cpi=99">课程入口</a>
<span class="course-name" title="数据结构"></span>
<p class="line2 color3" title="张老师"></p>
</div></body></html>"#
        .to_string()
}

fn course_list_html() -> String {
    one_course()
}

fn mp3_bytes() -> Vec<u8> {
    let mut bytes = b"ID3\x04\x00\x00\x00\x00\x00\x00".to_vec();
    bytes.extend_from_slice(b"control-pack-mp3-fixture-body");
    bytes
}

fn audio_datalist() -> String {
    r#"<!doctype html><html><body><dl class="datalist">
<dt onclick="toOpen('sample.mp3','mp3',3394101,'','','',1,2,'','enc-audio')">sample.mp3</dt>
</dl></body></html>"#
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

fn answers_for(html: &str) -> xxt_core::contract::v2::AnswerSet {
    use xxt_core::contract::v2::{
        Answer, AnswerResponse, AnswerSetVersion, BlankAnswer, ChoiceAnswer, FillBlankAnswer,
        JudgeAnswer, MultiChoiceAnswer, QuestionResponse, TextAnswer,
    };
    let page = xxt::chaoxing::dowork::parse_dowork(html).unwrap();
    let question_set = packs::library::build_question_set(Some(&page)).unwrap();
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
                    panic!("fixture 不应含组合题，组合题用例单独构造答案")
                }
            };
            Answer {
                qid: question.qid.clone(),
                response,
            }
        })
        .collect();
    xxt_core::contract::v2::AnswerSet {
        schema_version: AnswerSetVersion,
        answers,
    }
}

fn submit_args(answers: &xxt_core::contract::v2::AnswerSet, dry_run: bool, yes: bool) -> Value {
    json!({
        "course": "数据结构",
        "n": 1,
        "answers": serde_json::to_value(answers).unwrap(),
        "dry_run": dry_run,
        "yes": yes,
    })
}

fn push_commit_sequence(env: &Env, list: &str, validate: &str, submit: ReplayReply) {
    env.push_ok(&course_list_html());
    env.push_ok(COURSE_PAGE);
    env.push_ok(list);
    env.push_ok(FINAL_QUIZ);
    env.push_ok(validate);
    env.push(submit);
}

// ---- events.wait ----

#[tokio::test]
async fn events_wait_replays_after_cursor_and_filters_run_and_profile() {
    let env = Env::new("events-replay");
    let a = env.create_profile("13900000020", NOW);
    let b = env.create_profile("13900000021", NOW);
    let s1 = append_waiting_event(&env, a.id, Some("run_a1"), NOW);
    let s2 = append_done_event(&env, a.id, Some("run_a2"), NOW + 1);
    let s3 = append_waiting_event(&env, b.id, Some("run_b1"), NOW + 1);

    let waiter = Arc::new(RecordingWaiter::new());
    let mut ctx = env.context_with_waiter(NOW + 2, waiter.clone());
    let page = invoke_ctx(
        &mut ctx,
        Some(a.id),
        "events.wait",
        json!({"after": 0, "timeout": 5}),
    )
    .await
    .unwrap();
    assert_eq!(page["schema_version"], "xxt.events/v1");
    let parsed: EventsPage = serde_json::from_value(page.clone()).unwrap();
    assert_eq!(parsed.events.len(), 2);
    assert_eq!(parsed.events[0].seq, s1);
    assert_eq!(
        parsed.events[0].schema_version,
        xxt_core::contract::v2::EventVersion
    );
    assert_eq!(parsed.events[0].event_type, EventType::RunWaiting);
    assert_eq!(parsed.events[0].run_id.as_deref(), Some("run_a1"));
    assert_eq!(parsed.events[0].data["reason"], "answer");
    assert_eq!(parsed.events[1].seq, s2);
    assert_eq!(parsed.events[1].event_type, EventType::RunDone);
    assert_eq!(parsed.next_cursor, s2);
    assert!(waiter.waits().is_empty(), "有事件时不等待");
    let raw: EventRecord = serde_json::from_value(page["events"][0].clone()).unwrap();
    assert_eq!(raw.profile_id, a.id);
    assert!(
        parsed.events.iter().all(|event| event.seq != s3),
        "profile 隔离"
    );

    // after + run 过滤：只回放该 run。
    let mut ctx = env.context_with_waiter(NOW + 2, Arc::new(RecordingWaiter::new()));
    let page = invoke_ctx(
        &mut ctx,
        Some(a.id),
        "events.wait",
        json!({"after": s1, "run": "run_a2", "timeout": 5}),
    )
    .await
    .unwrap();
    let parsed: EventsPage = serde_json::from_value(page).unwrap();
    assert_eq!(parsed.events.len(), 1);
    assert_eq!(parsed.events[0].seq, s2);
    assert_eq!(parsed.next_cursor, s2);

    // 只带 run、不给 after：从该 run 保留窗口最早事件回放。
    let mut ctx = env.context_with_waiter(NOW + 2, Arc::new(RecordingWaiter::new()));
    let page = invoke_ctx(
        &mut ctx,
        Some(a.id),
        "events.wait",
        json!({"run": "run_a1", "timeout": 0}),
    )
    .await
    .unwrap();
    let parsed: EventsPage = serde_json::from_value(page).unwrap();
    assert_eq!(parsed.events.len(), 1);
    assert_eq!(parsed.events[0].seq, s1);
    assert_eq!(parsed.next_cursor, s1);

    // 另一个 profile 只看到自己的事件。
    let mut ctx = env.context_with_waiter(NOW + 2, Arc::new(RecordingWaiter::new()));
    let page = invoke_ctx(
        &mut ctx,
        Some(b.id),
        "events.wait",
        json!({"after": 0, "timeout": 0}),
    )
    .await
    .unwrap();
    let parsed: EventsPage = serde_json::from_value(page).unwrap();
    assert_eq!(parsed.events.len(), 1);
    assert_eq!(parsed.events[0].seq, s3);
    assert_eq!(parsed.next_cursor, s3);
}

#[tokio::test]
async fn events_wait_times_out_with_empty_page_and_waits_from_latest_without_cursor() {
    let env = Env::new("events-timeout");
    let p = env.create_profile("13900000022", NOW);
    let s1 = append_waiting_event(&env, p.id, Some("run_x"), NOW);

    // 无 after、无 run：从当前最新游标起只等新事件；假等待器记录 [1s, 1s]。
    let waiter = Arc::new(RecordingWaiter::new());
    let mut ctx = env.context_with_waiter(NOW + 1, waiter.clone());
    let page = invoke_ctx(&mut ctx, Some(p.id), "events.wait", json!({"timeout": 2}))
        .await
        .unwrap();
    let parsed: EventsPage = serde_json::from_value(page).unwrap();
    assert!(parsed.events.is_empty());
    assert_eq!(parsed.next_cursor, s1);
    assert_eq!(
        waiter.waits(),
        vec![Duration::from_secs(1), Duration::from_secs(1)]
    );

    // after 指向最新、timeout 0：无新事件，空页 + next_cursor，不等待。
    let waiter = Arc::new(RecordingWaiter::new());
    let mut ctx = env.context_with_waiter(NOW + 1, waiter.clone());
    let page = invoke_ctx(
        &mut ctx,
        Some(p.id),
        "events.wait",
        json!({"after": s1, "timeout": 0}),
    )
    .await
    .unwrap();
    let parsed: EventsPage = serde_json::from_value(page).unwrap();
    assert!(parsed.events.is_empty());
    assert_eq!(parsed.next_cursor, s1);
    assert!(waiter.waits().is_empty());

    // 新事件出现后，after=s1 立刻返回它，不等待。
    let s2 = append_done_event(&env, p.id, Some("run_x"), NOW + 2);
    let waiter = Arc::new(RecordingWaiter::new());
    let mut ctx = env.context_with_waiter(NOW + 2, waiter.clone());
    let page = invoke_ctx(
        &mut ctx,
        Some(p.id),
        "events.wait",
        json!({"after": s1, "timeout": 5}),
    )
    .await
    .unwrap();
    let parsed: EventsPage = serde_json::from_value(page).unwrap();
    assert_eq!(parsed.events.len(), 1);
    assert_eq!(parsed.events[0].seq, s2);
    assert_eq!(parsed.next_cursor, s2);
    assert!(waiter.waits().is_empty());

    // 只带 run 且该 run 窗口内没有事件：从最新游标起等新事件；timeout 0 立即空页。
    let mut ctx = env.context_with_waiter(NOW + 2, Arc::new(RecordingWaiter::new()));
    let page = invoke_ctx(
        &mut ctx,
        Some(p.id),
        "events.wait",
        json!({"run": "run_without_events", "timeout": 0}),
    )
    .await
    .unwrap();
    let parsed: EventsPage = serde_json::from_value(page).unwrap();
    assert!(parsed.events.is_empty());
    assert_eq!(parsed.next_cursor, s2);

    // with after 且无新事件：长轮询到超时。
    let waiter = Arc::new(RecordingWaiter::new());
    let mut ctx = env.context_with_waiter(NOW + 3, waiter.clone());
    let page = invoke_ctx(
        &mut ctx,
        Some(p.id),
        "events.wait",
        json!({"after": s2, "timeout": 2}),
    )
    .await
    .unwrap();
    let parsed: EventsPage = serde_json::from_value(page).unwrap();
    assert!(parsed.events.is_empty());
    assert_eq!(parsed.next_cursor, s2);
    assert_eq!(
        waiter.waits(),
        vec![Duration::from_secs(1), Duration::from_secs(1)]
    );
}

#[tokio::test]
async fn events_wait_retention_truncates_old_cursors_and_run_replay_skips_old_events() {
    let env = Env::new("events-retention");
    let p = env.create_profile("13900000023", NOW);
    let old_time = NOW - 8 * 24 * 3600;
    let old_seq = append_waiting_event(&env, p.id, Some("run_r"), old_time);
    let new_seq = append_done_event(&env, p.id, Some("run_r"), NOW);

    // after=0 早于 7 天保留窗口 → EventsTruncated + 最新游标。
    let mut ctx = env.context_with_waiter(NOW + 1, Arc::new(RecordingWaiter::new()));
    let err = invoke_ctx(
        &mut ctx,
        Some(p.id),
        "events.wait",
        json!({"after": 0, "timeout": 0}),
    )
    .await
    .unwrap_err();
    assert_eq!(err.code(), ErrorCode::EventsTruncated);
    assert_eq!(err.http_status(), 409);
    let details = err.details().unwrap();
    assert_eq!(details["latest_cursor"], json!(new_seq));
    assert_eq!(details["retention_secs"], json!(7 * 24 * 3600));

    // after 正好等于被丢弃的最大 seq：不算截断，只回放保留窗口内的新事件。
    let mut ctx = env.context_with_waiter(NOW + 1, Arc::new(RecordingWaiter::new()));
    let page = invoke_ctx(
        &mut ctx,
        Some(p.id),
        "events.wait",
        json!({"after": old_seq, "timeout": 0}),
    )
    .await
    .unwrap();
    let parsed: EventsPage = serde_json::from_value(page).unwrap();
    assert_eq!(parsed.events.len(), 1);
    assert_eq!(parsed.events[0].seq, new_seq);
    assert_eq!(parsed.next_cursor, new_seq);

    // 只带 run 不给 after：从保留窗口内最早事件回放（跳过已过期的旧事件）。
    let mut ctx = env.context_with_waiter(NOW + 1, Arc::new(RecordingWaiter::new()));
    let page = invoke_ctx(
        &mut ctx,
        Some(p.id),
        "events.wait",
        json!({"run": "run_r", "timeout": 0}),
    )
    .await
    .unwrap();
    let parsed: EventsPage = serde_json::from_value(page).unwrap();
    assert_eq!(parsed.events.len(), 1);
    assert_eq!(parsed.events[0].seq, new_seq);
    assert_eq!(parsed.next_cursor, new_seq);
}

#[tokio::test]
async fn events_wait_row_window_truncates_beyond_retention_rows() {
    let env = Env::new("events-rows");
    let p = env.create_profile("13900000024", NOW);
    let mut conn = rusqlite::Connection::open(&env.db_path).unwrap();
    let tx = conn.transaction().unwrap();
    {
        let mut stmt = tx
            .prepare(
                "INSERT INTO events (profile_id, run_id, type, payload, created_at)
                 VALUES (?1, NULL, 'run.waiting', '{\"reason\":\"answer\"}', ?2)",
            )
            .unwrap();
        for _ in 0..(EVENTS_RETENTION_ROWS + 5) {
            stmt.execute(rusqlite::params![p.id, NOW]).unwrap();
        }
    }
    tx.commit().unwrap();
    drop(conn);

    let mut ctx = env.context_with_waiter(NOW + 1, Arc::new(RecordingWaiter::new()));
    let err = invoke_ctx(
        &mut ctx,
        Some(p.id),
        "events.wait",
        json!({"after": 0, "timeout": 0}),
    )
    .await
    .unwrap_err();
    assert_eq!(err.code(), ErrorCode::EventsTruncated);
    let latest = err.details().unwrap()["latest_cursor"].as_i64().unwrap();
    assert!(latest > EVENTS_RETENTION_ROWS);

    let mut ctx = env.context_with_waiter(NOW + 1, Arc::new(RecordingWaiter::new()));
    let page = invoke_ctx(
        &mut ctx,
        Some(p.id),
        "events.wait",
        json!({"after": latest - 1, "timeout": 0}),
    )
    .await
    .unwrap();
    let parsed: EventsPage = serde_json::from_value(page).unwrap();
    assert_eq!(parsed.events.len(), 1);
    assert_eq!(parsed.events[0].seq, latest);
    assert_eq!(parsed.next_cursor, latest);
}

#[tokio::test]
async fn events_wait_validates_arguments_and_requires_profile() {
    let env = Env::new("events-args");
    let p = env.create_profile("13900000025", NOW);
    for args in [
        json!({"timeout": 61}),
        json!({"timeout": 100}),
        json!({"after": -1}),
        json!({"run": "   "}),
    ] {
        let err = invoke_at(&env, Some(p.id), "events.wait", args.clone(), NOW)
            .await
            .unwrap_err();
        assert_eq!(err.code(), ErrorCode::InvalidArgs, "args={args}");
    }
    let mut ctx = env.context(NOW);
    let err = invoke_ctx(&mut ctx, None, "events.wait", json!({"timeout": 0}))
        .await
        .unwrap_err();
    assert_eq!(err.code(), ErrorCode::ProfileRequired);
}

// ---- temp.clean ----

/// temp.clean 扫的是真实 TempRoot的全局目录树；本文件的清理测试串行执行，避免互相删对方的工作区。
static TEMP_CLEAN_LOCK: Mutex<()> = Mutex::new(());

fn set_mtime(path: &Path, secs: i64) {
    let file = std::fs::OpenOptions::new().write(true).open(path).unwrap();
    let time = std::time::UNIX_EPOCH + Duration::from_secs(secs as u64);
    file.set_modified(time).unwrap();
}

#[tokio::test]
#[allow(clippy::await_holding_lock)]
async fn temp_clean_dry_run_reports_without_deleting_and_real_clean_frees_quota() {
    let _guard = TEMP_CLEAN_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let env = Env::new("temp-dry");
    let real = xxt::kernel::unix_now();
    let p = env.create_profile("13900000030", real);
    let temp = TempRoot::new();
    let cas = Cas::new(temp.clone());
    let bytes = b"temp-clean-fixture-body-001".to_vec();
    let blob = cas.put_bytes(Some(p.id), &bytes, None).unwrap().blob;
    let old_mtime = real - 200 * 3600;
    set_mtime(&blob.path, old_mtime);
    let clock_now = real + 25 * 3600;

    let out = invoke_at(
        &env,
        None,
        "temp.clean",
        json!({"dry_run": true}),
        clock_now,
    )
    .await
    .unwrap();
    assert_eq!(out["schema_version"], "xxt.result/v1");
    assert_eq!(out["command"], "temp.clean");
    assert_eq!(out["ok"], true);
    let data: TempCleanData = serde_json::from_value(out["data"].clone()).unwrap();
    assert!(data.would_delete);
    assert!(data.files >= 1);
    assert!(data.bytes >= bytes.len() as u64);
    assert!(blob.path.exists(), "dry-run 不删除文件");
    assert!(cas.usage(Some(p.id)).unwrap() >= bytes.len() as u64);

    let out = invoke_at(&env, None, "temp.clean", json!({}), clock_now)
        .await
        .unwrap();
    let data: TempCleanData = serde_json::from_value(out["data"].clone()).unwrap();
    assert!(!data.would_delete);
    assert!(data.files >= 1);
    assert!(!blob.path.exists());
    assert_eq!(cas.usage(Some(p.id)).unwrap(), 0);

    for bad in ["7", "d", "0d", "7x", "-1d", "7D", "7天", " "] {
        let err = invoke_at(
            &env,
            None,
            "temp.clean",
            json!({"older_than": bad, "dry_run": true}),
            clock_now,
        )
        .await
        .unwrap_err();
        assert_eq!(err.code(), ErrorCode::InvalidArgs, "older_than={bad:?}");
    }
}

#[tokio::test]
#[allow(clippy::await_holding_lock)]
async fn temp_clean_protects_challenge_run_intent_and_valid_claim_workspace() {
    let _guard = TEMP_CLEAN_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let env = Env::new("temp-protect");
    let real = xxt::kernel::unix_now();
    let p = env.create_profile("13900000031", real);
    let temp = TempRoot::new();
    let cas = Cas::new(temp.clone());
    let clock_now = real + 25 * 3600;
    let old_mtime = real - 200 * 3600;

    // 1) 未消费未过期 challenge 引用的 blob。
    let challenge_blob = cas
        .put_bytes(Some(p.id), b"challenge-blob-body", None)
        .unwrap()
        .blob;
    set_mtime(&challenge_blob.path, old_mtime);
    {
        let mut store = env.open_store();
        let mut challenges = Challenges::new(&mut store, &env.secrets);
        challenges
            .create(
                NewChallenge {
                    profile_id: Some(p.id),
                    run_id: None,
                    purpose: ChallengePurpose::Platform,
                    kind: "image".to_string(),
                    scope: "test".to_string(),
                    payload: ChallengePayload {
                        prompt: None,
                        context: None,
                        assets: vec![ChallengeAsset {
                            sha256: challenge_blob.sha256.clone(),
                            mime: "image/png".to_string(),
                            bytes: 20,
                            role: Some("challenge".to_string()),
                        }],
                    },
                    context: None,
                    expires_at: clock_now + 300,
                },
                real,
            )
            .unwrap();
    }

    // 2) 非终态 run checkpoint 引用的 blob。
    let checkpoint_blob = cas
        .put_bytes(Some(p.id), b"checkpoint-blob-body", None)
        .unwrap()
        .blob;
    set_mtime(&checkpoint_blob.path, old_mtime);
    let checkpoint = json!({
        "version": 1,
        "refs": [format!("blob:{}", checkpoint_blob.sha256)],
    })
    .to_string();
    let active_run = create_run(
        &env,
        p.id,
        RunKind::Materialize,
        "active",
        &checkpoint,
        real,
    );

    // 3) 活跃 write_intents 引用的 blob。
    let intent_blob = cas
        .put_bytes(Some(p.id), b"write-intent-blob-body", None)
        .unwrap()
        .blob;
    set_mtime(&intent_blob.path, old_mtime);
    {
        let mut store = env.open_store();
        store
            .record_write_intent(
                NewWriteIntent {
                    profile_id: p.id,
                    business_key: "bk-temp-clean".to_string(),
                    run_id: active_run.clone(),
                    step_key: "step-1".to_string(),
                    request_digest: intent_blob.sha256.clone(),
                },
                real,
            )
            .unwrap();
    }

    // 4) 有效 study claim 的工作区受保护；无 claim 的残留工作区按固定 24h TTL 删除。
    let claim_run = create_run(
        &env,
        p.id,
        RunKind::Study,
        "claim",
        &all_passed_checkpoint(),
        real,
    );
    {
        let mut store = env.open_store();
        store
            .update_run_state(
                &claim_run,
                RunState::Waiting,
                Some(WaitingReason::Answer),
                None,
                real,
            )
            .unwrap();
        let conn = rusqlite::Connection::open(&env.db_path).unwrap();
        conn.execute(
            "UPDATE runs SET lease_owner = ?1, lease_until = ?2 WHERE id = ?3",
            rusqlite::params![
                format!("claim:{}", "a".repeat(64)),
                clock_now + 600,
                claim_run
            ],
        )
        .unwrap();
    }
    let claim_workspace = temp.agent_workspace(p.id, &claim_run, "attempt-1").unwrap();
    let claim_file = claim_workspace.join("answers.json");
    std::fs::write(&claim_file, b"{}").unwrap();

    let residual_workspace = temp
        .agent_workspace(p.id, "run_residual", "attempt-old")
        .unwrap();
    std::fs::write(residual_workspace.join("answers.json"), b"{}").unwrap();
    let residual_run_dir = residual_workspace.parent().unwrap().to_path_buf();

    let fresh_workspace = temp
        .agent_workspace(p.id, "run_fresh", "attempt-fresh")
        .unwrap();
    let fresh_file = fresh_workspace.join("answers.json");
    std::fs::write(&fresh_file, b"{}").unwrap();
    // 让工作区内文件 mtime 晚于 24h cutoff（目录 mtime 为现在）。
    set_mtime(&fresh_file, clock_now);

    // 无引用的 blob 与 staging 旧文件应被删除。
    let leftover_blob = cas
        .put_bytes(Some(p.id), b"leftover-blob-body", None)
        .unwrap()
        .blob;
    set_mtime(&leftover_blob.path, old_mtime);
    let staging_dir = temp.staging_scope_dir(p.id).unwrap();
    let staging_file = staging_dir.join("upload-old.bin");
    std::fs::write(&staging_file, b"staging-old").unwrap();
    set_mtime(&staging_file, old_mtime);

    let out = invoke_at(&env, None, "temp.clean", json!({}), clock_now)
        .await
        .unwrap();
    let data: TempCleanData = serde_json::from_value(out["data"].clone()).unwrap();
    assert!(!data.would_delete);
    assert!(
        data.files >= 3,
        "至少删掉 leftover blob、staging 文件与残留工作区"
    );

    assert!(
        challenge_blob.path.exists(),
        "未消费 challenge 的 blob 受保护"
    );
    assert!(
        checkpoint_blob.path.exists(),
        "非终态 run checkpoint 的 blob 受保护"
    );
    assert!(
        intent_blob.path.exists(),
        "活跃 write_intent 的 blob 受保护"
    );
    assert!(claim_file.exists(), "有效 study claim 的工作区受保护");
    assert!(
        !residual_workspace.exists(),
        "Agent 残留工作区按 24h TTL 删除"
    );
    assert!(!residual_run_dir.exists(), "空的 run 目录一并清理");
    assert!(fresh_file.exists(), "未过 24h 的 Agent 工作区保留");
    assert!(!leftover_blob.path.exists(), "无引用旧 blob 删除");
    assert!(!staging_file.exists(), "staging 旧文件删除");

    // 保护集没有改动 run / intent 本身。
    let run = env.open_store().run(&active_run).unwrap().unwrap();
    assert_eq!(run.state, RunState::Running);
    assert_eq!(
        env.count("SELECT COUNT(*) FROM write_intents WHERE state = 'intent'"),
        1
    );
}

#[tokio::test]
#[allow(clippy::await_holding_lock)]
async fn temp_clean_protects_whole_scope_on_malformed_challenge_and_stays_inside_temp_root() {
    let _guard = TEMP_CLEAN_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let env = Env::new("temp-malformed");
    let real = xxt::kernel::unix_now();
    let p = env.create_profile("13900000032", real);
    let temp = TempRoot::new();
    let cas = Cas::new(temp.clone());
    let clock_now = real + 25 * 3600;
    let old_mtime = real - 200 * 3600;

    // 形状不合法的 challenge payload：保守保护整个 scope。
    let blob = cas
        .put_bytes(Some(p.id), b"malformed-challenge-protected", None)
        .unwrap()
        .blob;
    set_mtime(&blob.path, old_mtime);
    {
        let mut store = env.open_store();
        store
            .create_captcha(
                NewCaptcha {
                    id: "cap_malformed_shape".to_string(),
                    profile_id: Some(p.id),
                    run_id: None,
                    purpose: CaptchaPurpose::Platform,
                    kind: "image".to_string(),
                    scope: "test".to_string(),
                    payload: r#"{"assets":"not-a-list"}"#.to_string(),
                    context_enc: None,
                    expires_at: clock_now + 300,
                },
                real,
            )
            .unwrap();
    }

    // 不安全的 run id 不会被拼进 agent 工作区保护路径（路径穿透防护）。
    {
        let mut store = env.open_store();
        store
            .create_run(
                NewRun {
                    id: "../escape".to_string(),
                    profile_id: p.id,
                    kind: RunKind::Study,
                    input_digest: "escape".to_string(),
                    checkpoint: "{}".to_string(),
                },
                real,
            )
            .unwrap();
        store
            .update_run_state(
                "../escape",
                RunState::Waiting,
                Some(WaitingReason::Answer),
                None,
                real,
            )
            .unwrap();
        let conn = rusqlite::Connection::open(&env.db_path).unwrap();
        conn.execute(
            "UPDATE runs SET lease_owner = ?1, lease_until = ?2 WHERE id = '../escape'",
            rusqlite::params![format!("claim:{}", "b".repeat(64)), clock_now + 600],
        )
        .unwrap();
    }

    let outside = std::env::temp_dir().join(format!(
        "xxt-outside-control-{}-{}.tmp",
        process::id(),
        NEXT_CASE.fetch_add(1, Ordering::SeqCst)
    ));
    std::fs::write(&outside, b"outside-temp-root").unwrap();
    set_mtime(&outside, old_mtime);

    let out = invoke_at(&env, None, "temp.clean", json!({}), clock_now)
        .await
        .unwrap();
    assert_eq!(out["schema_version"], "xxt.result/v1");
    assert!(
        blob.path.exists(),
        "畸形 challenge payload 时保守保护整个 scope"
    );
    assert!(outside.exists(), "TempRoot 之外的文件不碰");

    let _ = std::fs::remove_file(&outside);
}

#[tokio::test]
#[allow(clippy::await_holding_lock)]
async fn temp_clean_skips_active_workspace_on_sharing_conflict_and_succeeds() {
    let _guard = TEMP_CLEAN_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let env = Env::new("temp-busy");
    let real = xxt::kernel::unix_now();
    let p = env.create_profile("13900000033", real);
    let temp = TempRoot::new();
    let clock_now = real + 25 * 3600;
    let workspace = temp
        .agent_workspace(p.id, "run_busy_cleanup", "attempt-busy")
        .unwrap();
    let answers = workspace.join("answers.json");
    std::fs::write(&answers, b"{}").unwrap();
    set_mtime(&answers, real - 200 * 3600);

    let held = {
        #[cfg(windows)]
        {
            use std::os::windows::fs::OpenOptionsExt as _;
            std::fs::OpenOptions::new()
                .read(true)
                .share_mode(0)
                .open(&answers)
                .unwrap()
        }
        #[cfg(not(windows))]
        {
            std::fs::File::open(&answers).unwrap()
        }
    };

    // 被活跃句柄占用：清理命令必须成功并跳过该工作区，而不是整条命令报错。
    let out = invoke_at(&env, None, "temp.clean", json!({}), clock_now)
        .await
        .unwrap();
    assert_eq!(out["schema_version"], "xxt.result/v1");
    assert_eq!(out["ok"], true);
    assert!(answers.exists(), "被活跃句柄占用的工作区应跳过");
    assert!(workspace.exists(), "被活跃句柄占用的工作区目录不应被半删");

    drop(held);
    let out = invoke_at(&env, None, "temp.clean", json!({}), clock_now)
        .await
        .unwrap();
    assert_eq!(out["ok"], true);
    assert!(!workspace.exists(), "句柄释放后再次清理应删除工作区");
    assert!(!answers.exists());
}

// ---- __worker ----

struct RecordingExecutor {
    kinds: Mutex<Vec<String>>,
}

impl RecordingExecutor {
    fn new() -> Self {
        Self {
            kinds: Mutex::new(Vec::new()),
        }
    }

    fn kinds(&self) -> Vec<String> {
        self.kinds.lock().unwrap().clone()
    }
}

impl KindExecutor for RecordingExecutor {
    fn execute<'a>(
        &'a self,
        _ctx: &'a mut Context,
        _profile_id: i64,
        run: &'a Run,
        _owner: &'a str,
    ) -> BoxFuture<'a, Result<JobStatus, KernelError>> {
        self.kinds
            .lock()
            .unwrap()
            .push(run.kind.as_str().to_string());
        Box::pin(async move { Ok(dummy_status(run)) })
    }
}

struct HangingExecutor;

impl KindExecutor for HangingExecutor {
    fn execute<'a>(
        &'a self,
        _ctx: &'a mut Context,
        _profile_id: i64,
        _run: &'a Run,
        _owner: &'a str,
    ) -> BoxFuture<'a, Result<JobStatus, KernelError>> {
        Box::pin(async move { std::future::pending::<Result<JobStatus, KernelError>>().await })
    }
}

fn dummy_status(run: &Run) -> JobStatus {
    let kind = match run.kind {
        RunKind::Study => xxt_core::contract::v2::RunKind::Study,
        RunKind::Submit => xxt_core::contract::v2::RunKind::Submit,
        RunKind::Materialize => xxt_core::contract::v2::RunKind::Materialize,
    };
    let state = match run.state {
        RunState::Running => RunStateView::Running,
        RunState::Waiting => RunStateView::Waiting,
        RunState::Done => RunStateView::Done,
        RunState::Failed => RunStateView::Failed,
        RunState::Dead => RunStateView::Dead,
        RunState::Cancelled => RunStateView::Cancelled,
    };
    JobStatus {
        schema_version: JobStatusVersion,
        run_id: run.id.clone(),
        kind,
        state,
        waiting_reason: None,
        not_before: None,
        progress: CheckpointSummary { bytes: 0 },
        result: None,
        attempts: 0,
        events_cursor: 0,
        created_at: 0,
        updated_at: 0,
    }
}

fn options_with(executor: Arc<dyn KindExecutor>) -> WorkerOptions {
    WorkerOptions {
        heartbeat_interval: Duration::from_secs(3600),
        executor,
        waiter: Arc::new(TokioWaiter),
    }
}

#[tokio::test]
async fn worker_dispatches_each_kind_and_guards_reentry() {
    let env = Env::new("worker-dispatch");
    let p = env.create_profile("13900000040", NOW);
    let checkpoint = all_passed_checkpoint();
    let study = create_run(&env, p.id, RunKind::Study, "w-study", &checkpoint, NOW);
    let submit = create_run(&env, p.id, RunKind::Submit, "w-submit", "{}", NOW);
    let materialize = create_run(
        &env,
        p.id,
        RunKind::Materialize,
        "w-materialize",
        r#"{"version":1}"#,
        NOW,
    );

    let executor = Arc::new(RecordingExecutor::new());
    for run_id in [&study, &submit, &materialize] {
        let mut ctx = env.context(NOW);
        let status = run_worker_with(&mut ctx, run_id, options_with(executor.clone()))
            .await
            .unwrap();
        assert_eq!(&status.run_id, run_id);
        assert_eq!(status.state, RunStateView::Running);
    }
    let kinds = executor.kinds();
    assert_eq!(kinds.len(), 3);
    for expected in ["study", "submit", "materialize"] {
        assert!(
            kinds.iter().any(|kind| kind == expected),
            "缺 {expected}: {kinds:?}"
        );
    }

    // 有效租约仍在：重入直接 409 RunBusy，不再调度。
    let mut ctx = env.context(NOW + 1);
    let err = run_worker_with(&mut ctx, &study, options_with(executor.clone()))
        .await
        .unwrap_err();
    assert_eq!(err.code(), ErrorCode::RunBusy);
    assert_eq!(executor.kinds().len(), 3);
    let run = env.open_store().run(&study).unwrap().unwrap();
    assert!(run
        .lease_owner
        .as_deref()
        .is_some_and(|owner| owner.starts_with("worker:")));
    assert_eq!(run.state, RunState::Running);

    // 租约过期后可以接管再执行。
    let executor2 = Arc::new(RecordingExecutor::new());
    let mut ctx = env.context(NOW + 16);
    let status = run_worker_with(&mut ctx, &study, options_with(executor2.clone()))
        .await
        .unwrap();
    assert_eq!(status.run_id, study);
    assert_eq!(executor2.kinds(), vec!["study".to_string()]);
}

#[tokio::test]
async fn worker_real_study_run_completes_and_rejects_terminal_or_waiting_answer() {
    let env = Env::new("worker-real");
    let p = env.create_profile("13900000041", NOW);
    let checkpoint = all_passed_checkpoint();

    let due = create_run(&env, p.id, RunKind::Study, "w-due", &checkpoint, NOW);
    env.open_store()
        .update_run_state(
            &due,
            RunState::Waiting,
            Some(WaitingReason::Window),
            Some(NOW),
            NOW,
        )
        .unwrap();
    let mut ctx = env.context(NOW);
    let status = run_worker_with(&mut ctx, &due, options_with(Arc::new(PackExecutor)))
        .await
        .unwrap();
    assert_eq!(status.state, RunStateView::Done);

    // 终态 / waiting(answer) / 缺失 id 的清晰错误。
    let mut ctx = env.context(NOW + 1);
    let done_err = run_worker_with(&mut ctx, &due, options_with(Arc::new(PackExecutor)))
        .await
        .unwrap_err();
    assert_eq!(done_err.code(), ErrorCode::Conflict);

    let waiting = create_run(&env, p.id, RunKind::Study, "w-answer", &checkpoint, NOW);
    env.open_store()
        .update_run_state(
            &waiting,
            RunState::Waiting,
            Some(WaitingReason::Answer),
            None,
            NOW,
        )
        .unwrap();
    let mut ctx = env.context(NOW + 1);
    let answer_err = run_worker_with(&mut ctx, &waiting, options_with(Arc::new(PackExecutor)))
        .await
        .unwrap_err();
    assert_eq!(answer_err.code(), ErrorCode::Conflict);
    assert!(matches!(
        answer_err.next(),
        Some(NextStep::Command { command }) if command.first().map(String::as_str) == Some("study")
    ));

    let mut ctx = env.context(NOW + 1);
    let missing = run_worker_with(&mut ctx, "run_absent", options_with(Arc::new(PackExecutor)))
        .await
        .unwrap_err();
    assert_eq!(missing.code(), ErrorCode::NotFound);

    // 拉起 detached worker 时拒绝非法 run id（不真正启动进程）。
    let bad = spawn_detached_worker("-evil").unwrap_err();
    assert_eq!(bad.kind(), std::io::ErrorKind::InvalidInput);
}

#[tokio::test]
async fn worker_stops_without_overwriting_when_heartbeat_loses_lease() {
    let env = Env::new("worker-heartbeat");
    let p = env.create_profile("13900000042", NOW);
    let run_id = create_run(
        &env,
        p.id,
        RunKind::Study,
        "w-heartbeat",
        &all_passed_checkpoint(),
        NOW,
    );
    let mut ctx = env.context(NOW);
    let db_path = env.db_path.clone();
    let steal_run = run_id.clone();

    let steal = async move {
        tokio::time::sleep(Duration::from_millis(40)).await;
        let conn = rusqlite::Connection::open(&db_path).unwrap();
        conn.execute(
            "UPDATE runs SET lease_owner = 'intruder', lease_until = ?1 WHERE id = ?2",
            rusqlite::params![NOW + 30, steal_run],
        )
        .unwrap();
    };
    let options = WorkerOptions {
        heartbeat_interval: Duration::from_millis(5),
        executor: Arc::new(HangingExecutor),
        waiter: Arc::new(TokioWaiter),
    };
    let (result, _) = tokio::join!(run_worker_with(&mut ctx, &run_id, options), steal);
    let err = result.unwrap_err();
    assert_eq!(err.code(), ErrorCode::RunBusy);
    assert_eq!(err.details().unwrap()["lease_lost"], true);

    let run = env.open_store().run(&run_id).unwrap().unwrap();
    assert_eq!(run.state, RunState::Running, "租约丢失时不能写终态");
    assert_eq!(run.lease_owner.as_deref(), Some("intruder"));
    assert!(run.result.is_none());
    assert_eq!(
        env.count(&format!(
            "SELECT COUNT(*) FROM events WHERE run_id = '{run_id}' AND type IN ('run.done','run.failed','run.waiting')"
        )),
        0,
        "租约丢失时不写事件"
    );
}

#[test]
fn control_pack_registers_four_commands() {
    let commands = packs::control::commands();
    let ids: Vec<String> = commands
        .iter()
        .map(|command| command.spec().id().to_string())
        .collect();
    assert_eq!(
        ids,
        vec![
            "events.wait".to_string(),
            "run.resume".to_string(),
            "run.status".to_string(),
            "temp.clean".to_string(),
        ]
    );
    let registry = Registry::builtin_with(packs::commands()).unwrap();
    let manifest = registry.manifest();
    for id in ["events.wait", "run.resume", "run.status", "temp.clean"] {
        assert!(
            manifest.commands.iter().any(|row| row.id == id),
            "manifest 缺 {id}"
        );
        assert!(registry.schema(id).is_some(), "schema 缺 {id}");
    }
    assert!(
        registry.schema("__worker").is_none(),
        "__worker 不进 manifest / schema"
    );
    let temp_row = manifest
        .commands
        .iter()
        .find(|row| row.id == "temp.clean")
        .unwrap();
    assert!(!temp_row.requires_profile);
    let status_row = manifest
        .commands
        .iter()
        .find(|row| row.id == "run.status")
        .unwrap();
    assert!(status_row.requires_profile);
}

#[tokio::test]
async fn run_resume_auth_and_manual_waits_wake_study_and_recheck_checkpoint() {
    let env = Env::new("resume-auth-manual");
    let p = env.create_profile("13900000011", NOW);
    let checkpoint = all_passed_checkpoint();
    for (reason, digest) in [
        (WaitingReason::Auth, "auth-wait"),
        (WaitingReason::Manual, "manual-wait"),
    ] {
        let run_id = create_run(&env, p.id, RunKind::Study, digest, &checkpoint, NOW);
        env.open_store()
            .update_run_state(&run_id, RunState::Waiting, Some(reason), None, NOW)
            .unwrap();
        let done = invoke_at(
            &env,
            Some(p.id),
            "run.resume",
            json!({"run": run_id}),
            NOW + 1,
        )
        .await
        .unwrap();
        let job: JobStatus = serde_json::from_value(done).unwrap();
        assert_eq!(
            job.state,
            RunStateView::Done,
            "waiting({}) 应被唤醒",
            reason.as_str()
        );
    }
}

#[tokio::test]
async fn run_resume_failed_write_unknown_study_is_readonly_and_keeps_failed() {
    let env = Env::new("resume-study-unknown");
    let p = env.create_profile("13900000012", NOW);
    let run_id = create_run(
        &env,
        p.id,
        RunKind::Study,
        "study-unknown",
        &all_passed_checkpoint(),
        NOW,
    );
    env.open_store()
        .update_run_state(&run_id, RunState::Failed, None, None, NOW)
        .unwrap();
    {
        let mut store = env.open_store();
        store
            .record_write_intent(
                NewWriteIntent {
                    profile_id: p.id,
                    business_key: "study:23456789:quiz:k1:q1:1".to_string(),
                    run_id: run_id.clone(),
                    step_key: "quiz_submit".to_string(),
                    request_digest: "d".repeat(64),
                },
                NOW,
            )
            .unwrap();
        store
            .resolve_write_intent(
                p.id,
                "study:23456789:quiz:k1:q1:1",
                WriteIntentState::Unknown,
                Some("submit:unknown"),
                NOW,
            )
            .unwrap();
    }
    let calls_before = env.replay.call_count();
    let out = invoke_at(
        &env,
        Some(p.id),
        "run.resume",
        json!({"run": run_id}),
        NOW + 1,
    )
    .await
    .unwrap();
    let job: JobStatus = serde_json::from_value(out).unwrap();
    assert_eq!(
        job.state,
        RunStateView::Failed,
        "无法判定时保持 failed，不发写"
    );
    assert_eq!(
        env.replay.call_count(),
        calls_before,
        "study 只读回查未发网络请求"
    );
    let intent = env
        .open_store()
        .write_intent(p.id, "study:23456789:quiz:k1:q1:1")
        .unwrap()
        .unwrap();
    assert_eq!(intent.state, WriteIntentState::Unknown);
}

#[tokio::test]
async fn events_wait_dispatcher_records_wait_metrics() {
    let env = Env::new("events-metrics");
    let p = env.create_profile("13900000024", NOW);
    let first = append_waiting_event(&env, p.id, Some("run_metric"), NOW);

    // dispatcher 命中事件：outcome=event。
    let mut ctx = env.context_with_waiter(NOW + 1, Arc::new(RecordingWaiter::new()));
    let page = invoke_ctx(
        &mut ctx,
        Some(p.id),
        "events.wait",
        json!({"after": 0, "timeout": 0}),
    )
    .await
    .unwrap();
    let parsed: EventsPage = serde_json::from_value(page).unwrap();
    assert_eq!(parsed.events[0].seq, first);

    let metrics = metrics_for_path(&env.db_path).expect("Gate 已登记指标实例");
    let text = metrics.render(false, &RunStateCounts::default());
    assert!(
        text.contains("xxt_events_waits_total{outcome=\"event\"} 1"),
        "events wait counter missing:\n{text}"
    );
    assert!(
        text.contains("xxt_events_wait_seconds_count{outcome=\"event\"} 1"),
        "events wait histogram missing:\n{text}"
    );

    // dispatcher 超时且无新事件：outcome=timeout。
    let mut ctx = env.context_with_waiter(NOW + 1, Arc::new(RecordingWaiter::new()));
    let page = invoke_ctx(
        &mut ctx,
        Some(p.id),
        "events.wait",
        json!({"after": first, "timeout": 0}),
    )
    .await
    .unwrap();
    let parsed: EventsPage = serde_json::from_value(page).unwrap();
    assert!(parsed.events.is_empty());
    let text = metrics.render(false, &RunStateCounts::default());
    assert!(
        text.contains("xxt_events_waits_total{outcome=\"timeout\"} 1"),
        "events wait timeout counter missing:\n{text}"
    );
    assert!(
        text.contains("xxt_events_wait_seconds_count{outcome=\"timeout\"} 1"),
        "events wait timeout histogram missing:\n{text}"
    );
    assert!(text.contains("xxt_events_waits_total{outcome=\"event\"} 1"));
}
