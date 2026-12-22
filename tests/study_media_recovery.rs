//! `multimedia/log` 403/9010/风控恢复闭环的离线集成测试。
//!
//! 覆盖：明确标记 403 与 9010 正文形态 → 单绑定 challenge/单事件 → 解后 resume 重取 dtoken 只新报一次；
//! 重观察无变化不重报；401/登录 403 → Auth；普通无标记 403 → Transport；取图失败不
//! 造空 waiting(captcha)；429/5xx/超时无立即重放；并发 worker 不重复建/报；恢复次数
//! 达上限失败关闭；只有 isPassed 才通过；旧 checkpoint 缺新字段可正常反序列化。

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::process;
use std::sync::atomic::{AtomicI64, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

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
use xxt::kernel::store::{NewProfile, Profile, Run, RunState, Store, WaitingReason};
use xxt::kernel::temp::TempRoot;
use xxt::kernel::FixedClock;
use xxt::packs;
use xxt::packs::study::state::{StudyState, TaskStatus, MAX_TASK_RECOVERIES};
use xxt::packs::study::{run_study_with, RecordingSleeper, StudyOptions};
use xxt::proto::transport::{BinaryResponse, Response};
use xxt::proto::ProtoError;
use xxt_core::contract::v2::{
    ErrorCode as ContractErrorCode, JobStatus, PauseKind, RunState as ContractRunState,
    SolverAnswerVersion,
};

type CallResult = Result<Value, KernelError>;

const VIDEO_OBJECT: &str = "a0b1c2d3e4f5061728394a5b6c7d8e9f";
const VIDEO_JOB: &str = "1700000000000001";
const VIDEO_OTHER: &str = "nodeId_1-cpi_100000002&courseId=300000001";
const COURSE_HTML: &str = r#"<!doctype html><html><body>
<div class="course-card">
<a href="https://mooc1.chaoxing.com/visit/stucoursemiddle?courseid=23456789&clazzid=1122334&cpi=99">课程入口</a>
<span class="course-name" title="数据结构"></span>
<p class="line2 color3" title="张老师"></p>
</div></body></html>"#;
const MARKED_403_BODY: &str = "<html><body>操作异常，请完成图片验证码</body></html>";
const BODY_9010: &str = "<html><body>错误码 9010 请完成验证码</body></html>";

static NEXT_CASE: AtomicU32 = AtomicU32::new(0);
static NEXT_PROFILE: AtomicI64 = AtomicI64::new(0);

fn zero_budgets() -> [Budget; 6] {
    let budget = Budget {
        min_interval_ms: 0,
        burst: 100,
        jitter_ms: 0,
    };
    [budget; 6]
}

struct TestDir {
    dir: PathBuf,
}

impl TestDir {
    fn new(tag: &str) -> Self {
        let case = NEXT_CASE.fetch_add(1, Ordering::SeqCst);
        let name = format!("xxt-study-media-recovery-{}-{tag}-{case}", process::id());
        let dir = std::env::temp_dir().join(name);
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
        let dir = TestDir::new(tag);
        let db_path = dir.dir.join("xxt.db");
        let gate = Arc::new(Gate::new(Store::open(&db_path).unwrap()).with_budgets(zero_budgets()));
        let secrets = Arc::new(Secrets::load_or_create(dir.dir.join("master.key")).unwrap());
        let replay = Arc::new(ReplayTransport::new(Vec::new()));
        let mut config = Config::default();
        config.study.video.mode = VideoMode::Standard;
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
        // 任务卡翻页固定请求 0..=6 共 7 页：合成任务卡后补 6 页空 attachments。
        if body.contains("mArg") {
            for _ in 0..6 {
                self.push(ok(&cards_html("")));
            }
        }
    }

    fn create_profile(&self, phone: &str, now: i64) -> Profile {
        let mut store = self.open_store();
        let map = BTreeMap::from([
            ("_uid".to_string(), "uid-study".to_string()),
            ("uf".to_string(), "token-study".to_string()),
        ]);
        let jar = xxt::proto::session::CookieJar::from_map(map);
        let cookie_blob_enc = encode_cookies(&self.secrets, phone, &jar).unwrap();
        let new = NewProfile {
            phone: phone.to_string(),
            name: String::new(),
            uid: "100000001".to_string(),
            fid: "678".to_string(),
            cookie_blob_enc,
        };
        let created = store.create_profile(new, now).unwrap();
        let unique = 7_000_000
            + i64::from(process::id() % 1000) * 1000
            + NEXT_PROFILE.fetch_add(1, Ordering::SeqCst);
        let conn = rusqlite::Connection::open(&self.db_path).unwrap();
        let sql = "UPDATE profiles SET id = ?1 WHERE id = ?2";
        let params = rusqlite::params![unique, created.id];
        conn.execute(sql, params).unwrap();
        drop(conn);
        self.clean_profiles.lock().unwrap().push(unique);
        store.profile(unique).unwrap().unwrap()
    }

    fn count(&self, sql: &str) -> i64 {
        let conn = rusqlite::Connection::open(&self.db_path).unwrap();
        conn.query_row(sql, [], |row| row.get(0)).unwrap()
    }

    fn event_types(&self, profile_id: i64, run_id: &str, event_type: &str) -> usize {
        let store = self.open_store();
        let events = store.events_after(profile_id, 0, Some(run_id), 500);
        let events = events.unwrap();
        let hit = |e: &&xxt::kernel::store::Event| e.event_type == event_type;
        events.iter().filter(hit).count()
    }

    fn media_report_calls(&self) -> Vec<xxt::chaoxing::RecordedCall> {
        let calls = self.replay.calls();
        let hit = |c: &&xxt::chaoxing::RecordedCall| c.url.contains("multimedia/log");
        calls.into_iter().filter(|c| hit(&c)).collect()
    }
}

impl Drop for Env {
    fn drop(&mut self) {
        let temp = TempRoot::new();
        let root = temp.root().to_path_buf();
        for id in self.clean_profiles.lock().unwrap().iter() {
            for sub in ["assets", "staging"] {
                let path = root.join(sub).join(id.to_string());
                let _ = std::fs::remove_dir_all(&path);
                let _ = std::fs::remove_file(&path);
            }
        }
    }
}

fn http_reply(code: u16, location: Option<&str>, body: &str) -> ReplayReply {
    ReplayReply::Response(Response {
        status: code,
        location: location.map(str::to_owned),
        body: body.to_string(),
        set_cookies: Vec::new(),
    })
}

fn http(code: u16, body: &str) -> ReplayReply {
    http_reply(code, None, body)
}

fn ok(body: &str) -> ReplayReply {
    http(200, body)
}

fn binary_reply(body: Vec<u8>, disposition: Option<&str>) -> ReplayReply {
    let response = BinaryResponse {
        status: 200,
        location: None,
        content_disposition: disposition.map(str::to_owned),
        bytes: 0,
    };
    ReplayReply::BinaryBody { response, body }
}

fn risk_error(endpoint: &str, until: i64) -> ReplayReply {
    let risk = ProtoError::Risk {
        endpoint: endpoint.into(),
        until: Some(until),
    };
    ReplayReply::Error(risk)
}

async fn invoke_at(env: &Env, profile: Option<i64>, op: &str, args: Value, now: i64) -> CallResult {
    let mut ctx = env.context(now);
    let mut request = CommandRequest::new(op, args, InvocationSource::Local);
    if let Some(id) = profile {
        request = request.with_profile(id);
    }
    let dispatcher = Dispatcher::new(Registry::builtin_with(packs::commands()).unwrap());
    dispatcher.invoke(&mut ctx, request).await
}

async fn invoke(env: &Env, profile: i64, op: &str, args: Value) -> CallResult {
    invoke_at(env, Some(profile), op, args, 1_760_000_000).await
}

fn job_status(value: Value) -> JobStatus {
    serde_json::from_value(value).unwrap()
}

async fn resume_job(env: &Env, profile: i64, run_id: &str, now: i64) -> JobStatus {
    let args = json!({"run": run_id});
    let out = invoke_at(env, Some(profile), "run.resume", args, now).await;
    job_status(out.unwrap())
}

async fn resume_err(env: &Env, profile: i64, run_id: &str, now: i64) -> KernelError {
    let args = json!({"run": run_id});
    let out = invoke_at(env, Some(profile), "run.resume", args, now).await;
    out.unwrap_err()
}

async fn pending_challenge(env: &Env, profile: i64, run_id: &str) -> String {
    let out = invoke(env, profile, "captcha.pending", json!({"run": run_id})).await;
    let id = &out.unwrap()["challenges"][0]["id"];
    id.as_str().unwrap().to_string()
}

fn chapter_html(knowledge_id: &str) -> String {
    format!(
        r#"<!doctype html><html><body><div class="chapter_item"><a onclick="toOld('23456789', '{knowledge_id}', '1122334',0)">章节</a></div></body></html>"#
    )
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

fn media_status_json(dtoken: &str, duration: u32) -> String {
    format!(r#"{{"status":"success","dtoken":"{dtoken}","duration":{duration}}}"#)
}

fn push_course_and_chapter(env: &Env) {
    env.push_ok(COURSE_HTML);
    env.push_ok(&chapter_html("1001"));
}

fn antispider_png() -> Vec<u8> {
    let mut bytes = vec![0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A];
    bytes.extend_from_slice(b"\x00\x00\x00\rIHDRantispider-test-body");
    bytes
}

fn rejection_reply(marked: bool) -> ReplayReply {
    if marked {
        http(403, MARKED_403_BODY)
    } else {
        ok(BODY_9010)
    }
}

fn captcha_count(env: &Env) -> i64 {
    env.count("SELECT COUNT(*) FROM captchas")
}

fn stored_run(env: &Env, run_id: &str) -> Run {
    env.open_store().run(run_id).unwrap().unwrap()
}

fn checkpoint_of(run: &Run) -> Value {
    serde_json::from_str(&run.checkpoint).unwrap()
}

fn only_run(env: &Env) -> Run {
    let conn = rusqlite::Connection::open(&env.db_path).unwrap();
    let sql = "SELECT id FROM runs LIMIT 1";
    let id: String = conn.query_row(sql, [], |row| row.get(0)).unwrap();
    stored_run(env, &id)
}

fn ananas_calls(env: &Env) -> usize {
    let calls = env.replay.calls();
    let calls = calls.iter().filter(|c| c.url.contains("/ananas/status/"));
    calls.count()
}

/// 推课程页、章节页、视频卡片、初始 dtoken 与给定响应序列，再调 `study.start`。
async fn start_with(env: &Env, profile: i64, extra: Vec<ReplayReply>) -> CallResult {
    push_course_and_chapter(env);
    env.push_ok(&cards_html(&video_card(VIDEO_OBJECT, VIDEO_JOB, 60)));
    env.push_ok(&media_status_json("dtoken-old", 60));
    extra.into_iter().for_each(|reply| env.push(reply));
    invoke(env, profile, "study.start", json!({"course": "数据结构"})).await
}

async fn start_job(env: &Env, profile: i64, reply: ReplayReply) -> JobStatus {
    let out = start_with(env, profile, vec![reply]).await.unwrap();
    job_status(out)
}

async fn start_job_err(env: &Env, profile: i64, reply: ReplayReply) -> KernelError {
    let out = start_with(env, profile, vec![reply]).await;
    out.unwrap_err()
}

/// 起一个视频任务点并让它撞上给定风控拒绝响应，停在 waiting(captcha)。
async fn start_rejected_media(env: &Env, profile: i64, reply: ReplayReply) -> (String, String) {
    let extra = vec![reply, binary_reply(antispider_png(), None)];
    let status = job_status(start_with(env, profile, extra).await.unwrap());
    assert_eq!(status.state, ContractRunState::Waiting);
    assert_eq!(status.waiting_reason, Some(PauseKind::Captcha));
    let run_id = status.run_id.clone();
    let challenge_id = pending_challenge(env, profile, &run_id).await;
    (run_id, challenge_id)
}

/// 起一个视频任务点并让它撞上标记 403，停在 waiting(captcha)。
async fn start_marked_403(env: &Env, profile: i64) -> (String, String) {
    start_rejected_media(env, profile, http(403, MARKED_403_BODY)).await
}

async fn answer_captcha(env: &Env, profile: i64, challenge_id: &str, now: i64) {
    env.push(http_reply(
        302,
        Some("https://mooc1.chaoxing.com/after-verify"),
        "",
    ));
    let sig = json!({
        "schema_version": SolverAnswerVersion::AS_STR, "challenge_id": challenge_id, "answer": "Z9Q7"
    });
    let args = json!({"id": challenge_id, "input": sig});
    let accepted = invoke_at(env, Some(profile), "captcha.answer", args, now).await;
    assert_eq!(accepted.unwrap()["state"], "consumed");
}

#[tokio::test]
async fn body_9010_and_marked_403_use_same_strict_recovery() {
    for (tag, marked) in [("9010", false), ("marked-403", true)] {
        let env = Env::new(&format!("strict-{tag}"));
        let profile = env.create_profile("13800003001", 1_760_000_000);
        let (run_id, challenge_id) =
            start_rejected_media(&env, profile.id, rejection_reply(marked)).await;
        let ev = |kind: &str| env.event_types(profile.id, &run_id, kind);
        let captchas = || captcha_count(&env);
        let reports = || env.media_report_calls();

        // 单 challenge、单 challenge.pending、单 run.waiting；上报只发过一次。
        assert_eq!(captchas(), 1, "{tag}");
        assert_eq!(ev("challenge.pending"), 1, "{tag}");
        assert_eq!(ev("run.waiting"), 1, "{tag}");
        assert_eq!(reports().len(), 1, "{tag}");

        // checkpoint 记录恢复计数与拒绝观测摘要（不存原始 dtoken），不冒充通过、不消耗 playTime。
        let run = stored_run(&env, &run_id);
        let checkpoint = checkpoint_of(&run);
        let point = &checkpoint["task_points"][0];
        assert_eq!(point["status"], "pending", "{tag}");
        assert_eq!(point["reports"], 0, "{tag}");
        assert_eq!(point["playing_secs"], 0, "{tag}");
        assert_eq!(point["recoveries"], 1, "{tag}");
        let rejected = point["rejected_observation"].as_str().unwrap();
        assert!(rejected.len() >= 32, "{tag}");
        assert!(!run.checkpoint.contains("dtoken-old"), "{tag}");
        answer_captcha(&env, profile.id, &challenge_id, 1_760_000_001).await;
        // resume 必须重取 ananas/status：拿到新 dtoken 后才允许新报一次。
        env.push_ok(&media_status_json("dtoken-new", 60));
        env.push_ok(r#"{"isPassed":true,"playTime":60,"duration":60}"#);
        let resumed = resume_job(&env, profile.id, &run_id, 1_760_000_002).await;
        assert_eq!(resumed.state, ContractRunState::Done, "{tag}");
        let result = resumed.result.clone().unwrap();
        assert_eq!(result["passed"], 1, "{tag}");
        assert_eq!(reports().len(), 2, "{tag}");
        assert!(reports()[0].url.ends_with("/dtoken-old"), "{tag}");
        assert!(reports()[1].url.ends_with("/dtoken-new"), "{tag}");
        let why = format!("{tag}: resume 重报前必须重新请求 ananas/status");
        assert_eq!(ananas_calls(&env), 2, "{why}");
        assert_eq!(ev("challenge.pending"), 1, "{tag}");
    }
}

#[tokio::test]
async fn image_fetch_failure_fails_closed_without_empty_captcha_wait() {
    // 取图非 PNG → 失败关闭；取图 401 → waiting(auth)；取图风控退避 → waiting(rate)。
    for (tag, marked, failure, expect) in [
        ("9010-image-non-png", false, "non-png", None),
        ("403-image-non-png", true, "non-png", None),
        ("403-image-401", true, "401", Some(PauseKind::Auth)),
        ("403-image-risk", true, "risk", Some(PauseKind::Rate)),
    ] {
        let env = Env::new(tag);
        let profile = env.create_profile("13800003002", 1_760_000_000);
        let image = match failure {
            "non-png" => ok("<html>not png</html>"),
            "401" => http(401, "login required"),
            _ => {
                let until = (1_760_000_000i64 + 120) * 1_000;
                risk_error("antispider", until)
            }
        };
        let result = start_with(&env, profile.id, vec![rejection_reply(marked), image]).await;
        let captchas = || captcha_count(&env);
        match expect {
            None => {
                let err = result.unwrap_err();
                assert_eq!(err.code(), ContractErrorCode::Conflict, "{tag}");
                assert_eq!(captchas(), 0, "{tag}");
                let run = only_run(&env);
                let ev = |kind: &str| env.event_types(profile.id, &run.id, kind);
                assert_eq!(ev("challenge.pending"), 0, "{tag}");
                assert_eq!(run.state, RunState::Failed, "{tag}");
                assert_ne!(run.waiting_reason, Some(WaitingReason::Captcha), "{tag}");
                let why = format!("{tag}: 取图失败不得重放上报");
                assert_eq!(env.media_report_calls().len(), 1, "{why}");
            }
            Some(kind) => {
                let status = job_status(result.unwrap());
                assert_eq!(status.waiting_reason, Some(kind), "{tag}");
                if kind == PauseKind::Rate {
                    assert_eq!(status.not_before, Some(1_760_000_120), "{tag}");
                }
                assert_eq!(captchas(), 0, "{tag}");
                let ev = |k: &str| env.event_types(profile.id, &status.run_id, k);
                assert_eq!(ev("challenge.pending"), 0, "{tag}");
            }
        }
    }
}

#[tokio::test]
async fn marked_403_resume_without_new_observation_never_replays_old_report() {
    let env = Env::new("marked-403-no-new-observation");
    let profile = env.create_profile("13800003002", 1_760_000_000);
    let (run_id, challenge_id) = start_marked_403(&env, profile.id).await;
    answer_captcha(&env, profile.id, &challenge_id, 1_760_000_001).await;
    // 重新观察仍是同一 dtoken：不重报，转 waiting(rate)。
    env.push_ok(&media_status_json("dtoken-old", 60));
    let still = resume_job(&env, profile.id, &run_id, 1_760_000_002).await;
    assert_eq!(still.state, ContractRunState::Waiting);
    assert_eq!(still.waiting_reason, Some(PauseKind::Rate));
    assert_eq!(still.not_before, Some(1_760_000_062));
    assert_eq!(env.media_report_calls().len(), 1, "无新状态不得重发旧上报");
    // 再次观察到同一状态且恢复计数已达上限：失败关闭，仍不重报。
    env.push_ok(&media_status_json("dtoken-old", 60));
    let err = resume_err(&env, profile.id, &run_id, 1_760_000_063).await;
    assert_eq!(err.code(), ContractErrorCode::Conflict);
    assert_eq!(env.media_report_calls().len(), 1);
    let run = stored_run(&env, &run_id);
    assert_eq!(run.state, RunState::Failed);
    let checkpoint = checkpoint_of(&run);
    assert_eq!(checkpoint["task_points"][0]["status"], "pending");
    assert_eq!(
        checkpoint["task_points"][0]["recoveries"],
        MAX_TASK_RECOVERIES
    );
}

#[tokio::test]
async fn auth_401_and_403_login_page_pause_auth_without_challenge() {
    let login = r#"<html><body><a href="https://passport2.chaoxing.com/login">用户登录</a> 请输入验证码</body></html>"#;
    for (tag, reply) in [("401", http(401, "")), ("403-login", http(403, login))] {
        let env = Env::new(&format!("auth-{tag}"));
        let profile = env.create_profile("13800003003", 1_760_000_000);
        let status = start_job(&env, profile.id, reply).await;
        let ev = |kind: &str| env.event_types(profile.id, &status.run_id, kind);
        assert_eq!(status.state, ContractRunState::Waiting, "{tag}");
        assert_eq!(status.waiting_reason, Some(PauseKind::Auth), "{tag}");
        assert_eq!(captcha_count(&env), 0, "{tag}");
        assert_eq!(ev("challenge.pending"), 0, "{tag}");
        assert_eq!(env.media_report_calls().len(), 1, "{tag}");
        let run = stored_run(&env, &status.run_id);
        assert_eq!(run.state, RunState::Waiting, "{tag}");
        let checkpoint = checkpoint_of(&run);
        assert_eq!(checkpoint["task_points"][0]["status"], "pending");
        assert_eq!(checkpoint["task_points"][0]["reports"], 0);
    }
}

#[tokio::test]
async fn ordinary_403_without_markers_fails_transport_without_challenge() {
    let env = Env::new("ordinary-403");
    let profile = env.create_profile("13800003004", 1_760_000_000);
    let body = "<html><body>403 没有权限</body></html>";
    let err = start_job_err(&env, profile.id, http(403, body)).await;
    assert_eq!(err.code(), ContractErrorCode::Transport);
    assert_eq!(captcha_count(&env), 0);
    assert_eq!(env.media_report_calls().len(), 1);
    let run = only_run(&env);
    assert_eq!(run.state, RunState::Failed);
    let ev = |kind: &str| env.event_types(profile.id, &run.id, kind);
    assert_eq!(ev("challenge.pending"), 0);
}

#[tokio::test]
async fn rate_limit_server_error_timeout_do_not_immediately_replay_media_report() {
    // 429 → waiting(rate) 且不重放；到期 resume 前重查状态后才新报一次。
    let env = Env::new("media-429");
    let profile = env.create_profile("13800003008", 1_760_000_000);
    let status = start_job(&env, profile.id, http(429, "too many requests")).await;
    assert_eq!(status.waiting_reason, Some(PauseKind::Rate));
    assert_eq!(status.not_before, Some(1_760_000_060));
    assert_eq!(env.media_report_calls().len(), 1);
    assert_eq!(captcha_count(&env), 0);
    env.push_ok(&media_status_json("dtoken-next", 60));
    env.push_ok(r#"{"isPassed":true,"playTime":60,"duration":60}"#);
    let resumed = resume_job(&env, profile.id, &status.run_id, 1_760_000_061).await;
    assert_eq!(resumed.state, ContractRunState::Done);
    assert_eq!(env.media_report_calls().len(), 2);
    assert!(env.media_report_calls()[1].url.ends_with("/dtoken-next"));
    // 5xx → waiting(rate)，不立即重发。
    let env = Env::new("media-500");
    let profile = env.create_profile("13800003009", 1_760_000_000);
    let status = start_job(&env, profile.id, http(503, "unavailable")).await;
    assert_eq!(status.waiting_reason, Some(PauseKind::Rate));
    assert_eq!(env.media_report_calls().len(), 1);
    // 明确限流（Gate Risk）→ waiting(rate)，not_before 取 until 秒级向上取整。
    let env = Env::new("media-risk");
    let profile = env.create_profile("13800003010", 1_760_000_000);
    let until = (1_760_000_000i64 + 90) * 1_000 + 1;
    let risk = risk_error("multimedia/log", until);
    let status = start_job(&env, profile.id, risk).await;
    assert_eq!(status.waiting_reason, Some(PauseKind::Rate));
    assert_eq!(status.not_before, Some(1_760_000_091));
    assert_eq!(env.media_report_calls().len(), 1);
    // 已发送后超时：写请求不重放，失败关闭，不伪造通过。
    let env = Env::new("media-timeout");
    let profile = env.create_profile("13800003011", 1_760_000_000);
    let lost = ReplayReply::Error(ProtoError::Transport("request timed out".into()));
    let err = start_job_err(&env, profile.id, lost).await;
    assert_eq!(err.code(), ContractErrorCode::Transport);
    assert_eq!(env.media_report_calls().len(), 1);
    assert_eq!(only_run(&env).state, RunState::Failed);
}

#[tokio::test]
async fn marked_403_only_ispassed_marks_passed() {
    let env = Env::new("marked-403-not-passed");
    let profile = env.create_profile("13800003012", 1_760_000_000);
    let (run_id, challenge_id) = start_marked_403(&env, profile.id).await;
    answer_captcha(&env, profile.id, &challenge_id, 1_760_000_001).await;
    env.push_ok(&media_status_json("dtoken-new", 60));
    env.push_ok(r#"{"isPassed":false,"videoTimeLimit":false,"hasJobLimit":false}"#);
    let options = StudyOptions {
        sleeper: Arc::new(RecordingSleeper::new()),
        max_reports: 1,
        hop_secs: Some(30),
        mode: VideoMode::Standard,
        ..StudyOptions::default()
    };
    let mut ctx = env.context(1_760_000_002);
    let study = run_study_with(&mut ctx, profile.id, &run_id, "media-worker", &options);
    let err = study.await.unwrap_err();
    assert_eq!(err.code(), ContractErrorCode::Conflict);
    assert_eq!(env.media_report_calls().len(), 2);
    let run = stored_run(&env, &run_id);
    assert_eq!(run.state, RunState::Failed);
    let checkpoint = checkpoint_of(&run);
    assert_eq!(checkpoint["task_points"][0]["status"], "pending");
    assert_eq!(checkpoint["task_points"][0]["reports"], 1);
}

#[tokio::test]
async fn recovery_limit_fails_closed_after_two_403_recoveries() {
    let env = Env::new("403-recovery-limit");
    let profile = env.create_profile("13800003013", 1_760_000_000);
    let (run_id, challenge1) = start_marked_403(&env, profile.id).await;
    let pending_events = || env.event_types(profile.id, &run_id, "challenge.pending");
    assert_eq!(captcha_count(&env), 1);
    answer_captcha(&env, profile.id, &challenge1, 1_760_000_001).await;
    env.push_ok(&media_status_json("dtoken-1", 60));
    env.push(http(403, MARKED_403_BODY));
    env.push(binary_reply(antispider_png(), None));
    let second = resume_job(&env, profile.id, &run_id, 1_760_000_002).await;
    assert_eq!(second.waiting_reason, Some(PauseKind::Captcha));
    assert_eq!(captcha_count(&env), 2);
    assert_eq!(pending_events(), 2);
    let challenge2 = pending_challenge(&env, profile.id, &run_id).await;
    answer_captcha(&env, profile.id, &challenge2, 1_760_000_003).await;
    env.push_ok(&media_status_json("dtoken-2", 60));
    env.push(http(403, MARKED_403_BODY));
    let err = resume_err(&env, profile.id, &run_id, 1_760_000_004).await;
    assert_eq!(err.code(), ContractErrorCode::Conflict);
    assert_eq!(env.media_report_calls().len(), 3);
    let why = "达到上限后不得再建第三个 challenge";
    assert_eq!(captcha_count(&env), 2, "{why}");
    assert_eq!(pending_events(), 2);
    let run = stored_run(&env, &run_id);
    assert_eq!(run.state, RunState::Failed);
    let checkpoint = checkpoint_of(&run);
    assert_eq!(checkpoint["task_points"][0]["status"], "pending");
    assert_eq!(
        checkpoint["task_points"][0]["recoveries"],
        MAX_TASK_RECOVERIES
    );
}

async fn start_detached_cards(env: &Env, profile: i64, attachments: &str) -> String {
    env.push_ok(COURSE_HTML);
    let mut args = json!({"course": "数据结构"});
    args["detach"] = json!(true);
    let created = invoke(env, profile, "study.start", args).await.unwrap();
    let run_id = created["run_id"].as_str().unwrap().to_string();
    env.push_ok(&chapter_html("1001"));
    env.push_ok(&cards_html(attachments));
    run_id
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn concurrent_workers_with_marked_403_create_one_challenge_and_one_report() {
    let env = Arc::new(Env::new("403-concurrent"));
    let profile = env.create_profile("13800003014", 1_760_000_000);
    let cards = video_card(VIDEO_OBJECT, VIDEO_JOB, 60);
    let run_id = start_detached_cards(&env, profile.id, &cards).await;
    env.push_ok(&media_status_json("dtoken-old", 60));
    env.push(http(403, MARKED_403_BODY));
    env.push(binary_reply(antispider_png(), None));

    let barrier = Arc::new(std::sync::Barrier::new(2));
    let (sender, receiver) = std::sync::mpsc::channel();
    for owner in ["race-worker-a", "race-worker-b"] {
        let env = Arc::clone(&env);
        let barrier = Arc::clone(&barrier);
        let sender = sender.clone();
        let run_id = run_id.clone();
        std::thread::spawn(move || {
            barrier.wait();
            let runtime = tokio::runtime::Runtime::new().unwrap();
            let result = runtime.block_on(async {
                let mut ctx = env.context(1_760_000_000);
                let options = StudyOptions {
                    mode: VideoMode::Standard,
                    sleeper: Arc::new(RecordingSleeper::new()),
                    ..StudyOptions::default()
                };
                run_study_with(&mut ctx, profile.id, &run_id, owner, &options).await
            });
            let _ = sender.send((owner, result));
        });
    }

    let mut completed = 0;
    let timeout = Duration::from_secs(30);
    for _ in 0..2 {
        let (owner, result) = receiver
            .recv_timeout(timeout)
            .expect("并发 worker 不应死锁");
        match result {
            Ok(status) => {
                completed += 1;
                assert_eq!(status.state, ContractRunState::Waiting, "{owner}");
                assert_eq!(status.waiting_reason, Some(PauseKind::Captcha), "{owner}");
            }
            Err(err) => {
                assert_eq!(
                    err.code(),
                    ContractErrorCode::RunBusy,
                    "{owner}: 只允许抢租约失败"
                );
            }
        }
    }
    assert!(completed >= 1, "至少一个 worker 应完成暂停");
    assert_eq!(captcha_count(&env), 1);
    assert_eq!(env.media_report_calls().len(), 1);
    let binaries = env.replay.calls().iter().filter(|c| c.binary).count();
    assert_eq!(binaries, 1);
    assert_eq!(env.event_types(profile.id, &run_id, "challenge.pending"), 1);
}

#[test]
fn legacy_checkpoint_without_recovery_fields_still_decodes() {
    let legacy = json!({
        "version": 1, "phase": "run", "current": 0, "quiz": null,
        "course": {"course_id": "23456789", "clazz_id": "1122334", "cpi": "99", "name": "数据结构"},
        "task_points": [{
            "key": "video:1001:1700000000000001", "kind": "video", "knowledge_id": "1001",
            "object_id": VIDEO_OBJECT, "jobid": VIDEO_JOB, "other_info": VIDEO_OTHER,
            "duration_secs": 60, "status": "blocked", "playing_secs": 5, "reports": 1
        }],
        "blocked": {"reason": "legacy", "task_point_key": "video:1001:1700000000000001"}
    });
    let decoded = StudyState::decode(&legacy.to_string()).unwrap();
    assert_eq!(decoded.task_points[0].status, TaskStatus::Pending);
    assert_eq!(decoded.task_points[0].recoveries, 0);
    assert_eq!(decoded.task_points[0].rejected_observation, None);
    assert_eq!(decoded.task_points[0].playing_secs, 5);
    assert_eq!(decoded.task_points[0].reports, 1);
    let encoded: Value = serde_json::from_str(&decoded.encode().unwrap()).unwrap();
    let point = &encoded["task_points"][0];
    assert!(encoded.get("blocked").is_none());
    assert!(point.get("recoveries").is_none());
    assert!(point.get("rejected_observation").is_none());
    assert_eq!(point["status"], "pending");
}
