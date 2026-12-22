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
use xxt::kernel::store::{NewProfile, Profile, RunState, Store};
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

const VIDEO_OBJECT: &str = "a0b1c2d3e4f5061728394a5b6c7d8e9f";
const VIDEO_JOB: &str = "1700000000000001";
const VIDEO_OTHER: &str = "nodeId_1-cpi_100000002&courseId=300000001";

static NEXT_CASE: AtomicU32 = AtomicU32::new(0);
static NEXT_PROFILE: AtomicI64 = AtomicI64::new(0);

fn zero_budgets() -> [Budget; 6] {
    [Budget {
        min_interval_ms: 0,
        burst: 100,
        jitter_ms: 0,
    }; 6]
}

struct TestDir {
    dir: PathBuf,
}

impl TestDir {
    fn new(tag: &str) -> Self {
        let dir = std::env::temp_dir().join(format!(
            "xxt-study-media-recovery-{}-{}-{}",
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
        let unique = 7_000_000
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

    fn event_types(&self, profile_id: i64, run_id: &str, event_type: &str) -> usize {
        self.open_store()
            .events_after(profile_id, 0, Some(run_id), 500)
            .unwrap()
            .iter()
            .filter(|event| event.event_type == event_type)
            .count()
    }

    fn media_report_calls(&self) -> Vec<xxt::chaoxing::RecordedCall> {
        self.replay
            .calls()
            .into_iter()
            .filter(|call| call.url.contains("multimedia/log"))
            .collect()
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

fn redirect(location: &str) -> ReplayReply {
    ReplayReply::Response(Response {
        status: 302,
        location: Some(location.to_string()),
        body: String::new(),
        set_cookies: Vec::new(),
    })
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
    let dispatcher = Dispatcher::new(Registry::builtin_with(packs::commands()).unwrap());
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

fn media_status_json(dtoken: &str, duration: u32) -> String {
    format!(r#"{{"status":"success","dtoken":"{dtoken}","duration":{duration}}}"#)
}

fn push_course_and_chapter(env: &Env) {
    env.push_ok(&one_course());
    env.push_ok(&chapter_html(&["1001"]));
}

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

fn marked_403_body() -> String {
    "<html><body>操作异常，请完成图片验证码</body></html>".to_string()
}

/// 起一个视频任务点并让它撞上给定风控拒绝响应，停在 waiting(captcha)。
async fn start_rejected_media(
    env: &Env,
    profile_id: i64,
    rejection: ReplayReply,
) -> (String, String) {
    push_course_and_chapter(env);
    env.push_ok(&cards_html(&video_card(VIDEO_OBJECT, VIDEO_JOB, 60)));
    env.push_ok(&media_status_json("dtoken-old", 60));
    env.push(rejection);
    env.push_binary(antispider_png(), None);
    let out = invoke(
        env,
        profile_id,
        "study.start",
        json!({"course": "数据结构"}),
    )
    .await
    .unwrap();
    let status: JobStatus = serde_json::from_value(out).unwrap();
    assert_eq!(status.state, ContractRunState::Waiting);
    assert_eq!(status.waiting_reason, Some(PauseKind::Captcha));
    let run_id = status.run_id.clone();
    let pending = invoke(env, profile_id, "captcha.pending", json!({"run": run_id}))
        .await
        .unwrap();
    let challenge_id = pending["challenges"][0]["id"].as_str().unwrap().to_string();
    (run_id, challenge_id)
}

/// 起一个视频任务点并让它撞上标记 403，停在 waiting(captcha)。
async fn start_marked_403(env: &Env, profile_id: i64) -> (String, String) {
    start_rejected_media(env, profile_id, env.status(403, &marked_403_body())).await
}

fn body_9010() -> String {
    "<html><body>错误码 9010 请完成验证码</body></html>".to_string()
}

async fn answer_captcha(env: &Env, profile_id: i64, challenge_id: &str, now: i64) {
    env.push(redirect("https://mooc1.chaoxing.com/after-verify"));
    let accepted = invoke_at(
        env,
        Some(profile_id),
        "captcha.answer",
        captcha_answer_args(challenge_id, "Z9Q7"),
        now,
    )
    .await
    .unwrap();
    assert_eq!(accepted["state"], "consumed");
}

#[tokio::test]
async fn body_9010_uses_same_strict_recovery_as_marked_403() {
    let env = Env::new("body-9010-strict");
    let profile = env.create_profile("13800003101", 1_760_000_000);
    let (run_id, challenge_id) = start_rejected_media(&env, profile.id, ok(&body_9010())).await;

    // 单 challenge、单 challenge.pending、单 run.waiting；上报只发过一次。
    assert_eq!(env.count("SELECT COUNT(*) FROM captchas"), 1);
    assert_eq!(env.event_types(profile.id, &run_id, "challenge.pending"), 1);
    assert_eq!(env.event_types(profile.id, &run_id, "run.waiting"), 1);
    assert_eq!(env.media_report_calls().len(), 1);

    // checkpoint 记录恢复计数与拒绝观测摘要（不存原始 dtoken），不冒充通过。
    let run = env.open_store().run(&run_id).unwrap().unwrap();
    let checkpoint: Value = serde_json::from_str(&run.checkpoint).unwrap();
    let point = &checkpoint["task_points"][0];
    assert_eq!(point["status"], "pending");
    assert_eq!(point["reports"], 0);
    assert_eq!(point["recoveries"], 1);
    let rejected = point["rejected_observation"].as_str().unwrap();
    assert!(rejected.len() >= 32);
    assert!(!run.checkpoint.contains("dtoken-old"));

    answer_captcha(&env, profile.id, &challenge_id, 1_760_000_001).await;

    // 重新观察仍是同一 dtoken/时长：不重报，转 waiting(rate) 稍后再观察。
    env.push_ok(&media_status_json("dtoken-old", 60));
    let still = invoke_at(
        &env,
        Some(profile.id),
        "run.resume",
        json!({"run": run_id}),
        1_760_000_002,
    )
    .await
    .unwrap();
    let still: JobStatus = serde_json::from_value(still).unwrap();
    assert_eq!(still.state, ContractRunState::Waiting);
    assert_eq!(still.waiting_reason, Some(PauseKind::Rate));
    assert_eq!(still.not_before, Some(1_760_000_062));
    assert_eq!(env.media_report_calls().len(), 1, "无新状态不得重发旧上报");

    // 观察到新 dtoken 后才新报一次并完成。
    env.push_ok(&media_status_json("dtoken-new", 60));
    env.push_ok(r#"{"isPassed":true,"playTime":60,"duration":60}"#);
    let resumed = invoke_at(
        &env,
        Some(profile.id),
        "run.resume",
        json!({"run": run_id}),
        1_760_000_062,
    )
    .await
    .unwrap();
    let resumed: JobStatus = serde_json::from_value(resumed).unwrap();
    assert_eq!(resumed.state, ContractRunState::Done);
    assert_eq!(resumed.result.as_ref().unwrap()["passed"], 1);
    let reports = env.media_report_calls();
    assert_eq!(reports.len(), 2);
    assert!(reports[0].url.ends_with("/dtoken-old"));
    assert!(reports[1].url.ends_with("/dtoken-new"));
    assert_eq!(
        env.replay
            .calls()
            .iter()
            .filter(|call| call.url.contains("/ananas/status/"))
            .count(),
        3,
        "resume 重报前必须重新请求 ananas/status"
    );
}

#[tokio::test]
async fn body_9010_image_fetch_failure_does_not_leave_empty_captcha_wait() {
    let env = Env::new("9010-image-non-png");
    let profile = env.create_profile("13800003102", 1_760_000_000);
    push_course_and_chapter(&env);
    env.push_ok(&cards_html(&video_card(VIDEO_OBJECT, VIDEO_JOB, 60)));
    env.push_ok(&media_status_json("dtoken-study", 60));
    env.push_ok(&body_9010());
    env.push_ok("<html>not png</html>");
    let err = invoke(
        &env,
        profile.id,
        "study.start",
        json!({"course": "数据结构"}),
    )
    .await
    .unwrap_err();
    assert_eq!(err.code(), ContractErrorCode::Conflict);
    assert_eq!(env.count("SELECT COUNT(*) FROM captchas"), 0);
    let run_id: String = rusqlite::Connection::open(&env.db_path)
        .unwrap()
        .query_row("SELECT id FROM runs LIMIT 1", [], |row| row.get(0))
        .unwrap();
    assert_eq!(env.event_types(profile.id, &run_id, "challenge.pending"), 0);
    let run = env.open_store().run(&run_id).unwrap().unwrap();
    assert_eq!(run.state, RunState::Failed);
    assert_ne!(
        run.waiting_reason,
        Some(xxt::kernel::store::WaitingReason::Captcha)
    );
    assert_eq!(env.media_report_calls().len(), 1, "取图失败不得重放上报");
}

#[tokio::test]
async fn marked_403_creates_one_challenge_and_resumes_with_fresh_dtoken_single_report() {
    let env = Env::new("marked-403-fresh-dtoken");
    let profile = env.create_profile("13800003001", 1_760_000_000);
    let (run_id, challenge_id) = start_marked_403(&env, profile.id).await;

    // 单 challenge、单 challenge.pending、单 run.waiting；上报只发过一次。
    assert_eq!(env.count("SELECT COUNT(*) FROM captchas"), 1);
    assert_eq!(env.event_types(profile.id, &run_id, "challenge.pending"), 1);
    assert_eq!(env.event_types(profile.id, &run_id, "run.waiting"), 1);
    assert_eq!(env.media_report_calls().len(), 1);

    // checkpoint 记录恢复计数与拒绝观测摘要（不存原始 dtoken），不冒充通过、不消耗 playTime。
    let run = env.open_store().run(&run_id).unwrap().unwrap();
    let checkpoint: Value = serde_json::from_str(&run.checkpoint).unwrap();
    let point = &checkpoint["task_points"][0];
    assert_eq!(point["status"], "pending");
    assert_eq!(point["reports"], 0);
    assert_eq!(point["playing_secs"], 0);
    assert_eq!(point["recoveries"], 1);
    let rejected = point["rejected_observation"].as_str().unwrap();
    assert!(rejected.len() >= 32);
    assert!(!run.checkpoint.contains("dtoken-old"));

    answer_captcha(&env, profile.id, &challenge_id, 1_760_000_001).await;

    // resume 必须重取 ananas/status：拿到新 dtoken 后才允许新报一次。
    env.push_ok(&media_status_json("dtoken-new", 60));
    env.push_ok(r#"{"isPassed":true,"playTime":60,"duration":60}"#);
    let resumed = invoke_at(
        &env,
        Some(profile.id),
        "run.resume",
        json!({"run": run_id}),
        1_760_000_002,
    )
    .await
    .unwrap();
    let resumed: JobStatus = serde_json::from_value(resumed).unwrap();
    assert_eq!(resumed.state, ContractRunState::Done);
    assert_eq!(resumed.result.as_ref().unwrap()["passed"], 1);

    let reports = env.media_report_calls();
    assert_eq!(reports.len(), 2);
    assert!(reports[0].url.ends_with("/dtoken-old"));
    assert!(reports[1].url.ends_with("/dtoken-new"));
    assert_eq!(
        env.replay
            .calls()
            .iter()
            .filter(|call| call.url.contains("/ananas/status/"))
            .count(),
        2,
        "resume 重报前必须重新请求 ananas/status"
    );
    assert_eq!(env.event_types(profile.id, &run_id, "challenge.pending"), 1);
}

#[tokio::test]
async fn marked_403_resume_without_new_observation_never_replays_old_report() {
    let env = Env::new("marked-403-no-new-observation");
    let profile = env.create_profile("13800003002", 1_760_000_000);
    let (run_id, challenge_id) = start_marked_403(&env, profile.id).await;
    answer_captcha(&env, profile.id, &challenge_id, 1_760_000_001).await;

    // 重新观察仍是同一 dtoken/时长/playTime：不重报，转 waiting(rate) 稍后再观察。
    env.push_ok(&media_status_json("dtoken-old", 60));
    let still = invoke_at(
        &env,
        Some(profile.id),
        "run.resume",
        json!({"run": run_id}),
        1_760_000_002,
    )
    .await
    .unwrap();
    let still: JobStatus = serde_json::from_value(still).unwrap();
    assert_eq!(still.state, ContractRunState::Waiting);
    assert_eq!(still.waiting_reason, Some(PauseKind::Rate));
    assert_eq!(still.not_before, Some(1_760_000_062));
    assert_eq!(env.media_report_calls().len(), 1, "无新状态不得重发旧上报");

    // 再次观察到同一状态且恢复计数已达上限：失败关闭，仍不重报。
    env.push_ok(&media_status_json("dtoken-old", 60));
    let err = invoke_at(
        &env,
        Some(profile.id),
        "run.resume",
        json!({"run": run_id}),
        1_760_000_063,
    )
    .await
    .unwrap_err();
    assert_eq!(err.code(), ContractErrorCode::Conflict);
    assert_eq!(env.media_report_calls().len(), 1);
    let run = env.open_store().run(&run_id).unwrap().unwrap();
    assert_eq!(run.state, RunState::Failed);
    let checkpoint: Value = serde_json::from_str(&run.checkpoint).unwrap();
    assert_eq!(checkpoint["task_points"][0]["status"], "pending");
    assert_eq!(
        checkpoint["task_points"][0]["recoveries"],
        MAX_TASK_RECOVERIES
    );
}

#[tokio::test]
async fn auth_401_and_403_login_page_pause_auth_without_challenge() {
    for (tag, reply) in [
        (
            "401",
            Response {
                status: 401,
                location: None,
                body: String::new(),
                set_cookies: Vec::new(),
            },
        ),
        (
            "403-login-page",
            Response {
                status: 403,
                location: None,
                body: r#"<html><body><a href="https://passport2.chaoxing.com/login">用户登录</a> 请输入验证码</body></html>"#.to_string(),
                set_cookies: Vec::new(),
            },
        ),
    ] {
        let env = Env::new(&format!("auth-{tag}"));
        let profile = env.create_profile("13800003003", 1_760_000_000);
        push_course_and_chapter(&env);
        env.push_ok(&cards_html(&video_card(VIDEO_OBJECT, VIDEO_JOB, 60)));
        env.push_ok(&media_status_json("dtoken-study", 60));
        env.push(ReplayReply::Response(reply));
        let out = invoke(
            &env,
            profile.id,
            "study.start",
            json!({"course": "数据结构"}),
        )
        .await
        .unwrap();
        let status: JobStatus = serde_json::from_value(out).unwrap();
        assert_eq!(status.state, ContractRunState::Waiting, "{tag}");
        assert_eq!(status.waiting_reason, Some(PauseKind::Auth), "{tag}");
        let run_id = status.run_id.clone();
        assert_eq!(env.count("SELECT COUNT(*) FROM captchas"), 0, "{tag}");
        assert_eq!(
            env.event_types(profile.id, &run_id, "challenge.pending"),
            0,
            "{tag}"
        );
        assert_eq!(env.media_report_calls().len(), 1, "{tag}");
        let run = env.open_store().run(&run_id).unwrap().unwrap();
        assert_eq!(run.state, RunState::Waiting);
        let checkpoint: Value = serde_json::from_str(&run.checkpoint).unwrap();
        assert_eq!(checkpoint["task_points"][0]["status"], "pending");
        assert_eq!(checkpoint["task_points"][0]["reports"], 0);
    }
}

#[tokio::test]
async fn ordinary_403_without_markers_fails_transport_without_challenge() {
    let env = Env::new("ordinary-403");
    let profile = env.create_profile("13800003004", 1_760_000_000);
    push_course_and_chapter(&env);
    env.push_ok(&cards_html(&video_card(VIDEO_OBJECT, VIDEO_JOB, 60)));
    env.push_ok(&media_status_json("dtoken-study", 60));
    env.push(env.status(403, "<html><body>403 没有权限</body></html>"));
    let err = invoke(
        &env,
        profile.id,
        "study.start",
        json!({"course": "数据结构"}),
    )
    .await
    .unwrap_err();
    assert_eq!(err.code(), ContractErrorCode::Transport);
    assert_eq!(env.count("SELECT COUNT(*) FROM captchas"), 0);
    assert_eq!(env.media_report_calls().len(), 1);
    let conn = rusqlite::Connection::open(&env.db_path).unwrap();
    let (run_id, state): (String, String) = conn
        .query_row("SELECT id, state FROM runs LIMIT 1", [], |row| {
            Ok((row.get(0)?, row.get(1)?))
        })
        .unwrap();
    assert_eq!(state, "failed");
    assert_eq!(env.event_types(profile.id, &run_id, "challenge.pending"), 0);
}

#[tokio::test]
async fn marked_403_image_fetch_failure_does_not_leave_empty_captcha_wait() {
    // 取图非 PNG：失败关闭，不进入空 waiting(captcha)。
    let env = Env::new("403-image-non-png");
    let profile = env.create_profile("13800003005", 1_760_000_000);
    push_course_and_chapter(&env);
    env.push_ok(&cards_html(&video_card(VIDEO_OBJECT, VIDEO_JOB, 60)));
    env.push_ok(&media_status_json("dtoken-study", 60));
    env.push(env.status(403, &marked_403_body()));
    env.push_ok("<html>not png</html>");
    let err = invoke(
        &env,
        profile.id,
        "study.start",
        json!({"course": "数据结构"}),
    )
    .await
    .unwrap_err();
    assert_eq!(err.code(), ContractErrorCode::Conflict);
    assert_eq!(env.count("SELECT COUNT(*) FROM captchas"), 0);
    let run_id: String = rusqlite::Connection::open(&env.db_path)
        .unwrap()
        .query_row("SELECT id FROM runs LIMIT 1", [], |row| row.get(0))
        .unwrap();
    assert_eq!(env.event_types(profile.id, &run_id, "challenge.pending"), 0);
    let run = env.open_store().run(&run_id).unwrap().unwrap();
    assert_eq!(run.state, RunState::Failed);
    assert_ne!(
        run.waiting_reason,
        Some(xxt::kernel::store::WaitingReason::Captcha)
    );

    // 取图 401：转 waiting(auth)，不建空 challenge。
    let env = Env::new("403-image-401");
    let profile = env.create_profile("13800003006", 1_760_000_000);
    push_course_and_chapter(&env);
    env.push_ok(&cards_html(&video_card(VIDEO_OBJECT, VIDEO_JOB, 60)));
    env.push_ok(&media_status_json("dtoken-study", 60));
    env.push(env.status(403, &marked_403_body()));
    env.push(env.status(401, "login required"));
    let out = invoke(
        &env,
        profile.id,
        "study.start",
        json!({"course": "数据结构"}),
    )
    .await
    .unwrap();
    let status: JobStatus = serde_json::from_value(out).unwrap();
    assert_eq!(status.waiting_reason, Some(PauseKind::Auth));
    assert_eq!(env.count("SELECT COUNT(*) FROM captchas"), 0);
    assert_eq!(
        env.event_types(profile.id, &status.run_id, "challenge.pending"),
        0
    );

    // 取图遇 Gate 风控退避：转 waiting(rate)，not_before 取 until 向上取整。
    let env = Env::new("403-image-risk");
    let profile = env.create_profile("13800003007", 1_760_000_000);
    push_course_and_chapter(&env);
    env.push_ok(&cards_html(&video_card(VIDEO_OBJECT, VIDEO_JOB, 60)));
    env.push_ok(&media_status_json("dtoken-study", 60));
    env.push(env.status(403, &marked_403_body()));
    let until_ms = (1_760_000_000i64 + 120) * 1_000;
    env.push(ReplayReply::Error(ProtoError::Risk {
        endpoint: "antispider".to_string(),
        until: Some(until_ms),
    }));
    let out = invoke(
        &env,
        profile.id,
        "study.start",
        json!({"course": "数据结构"}),
    )
    .await
    .unwrap();
    let status: JobStatus = serde_json::from_value(out).unwrap();
    assert_eq!(status.waiting_reason, Some(PauseKind::Rate));
    assert_eq!(status.not_before, Some(1_760_000_120));
    assert_eq!(env.count("SELECT COUNT(*) FROM captchas"), 0);
    assert_eq!(
        env.event_types(profile.id, &status.run_id, "challenge.pending"),
        0
    );
}

#[tokio::test]
async fn rate_limit_server_error_timeout_do_not_immediately_replay_media_report() {
    // 429 → waiting(rate) 且不重放；到期 resume 前重查状态后才新报一次。
    let env = Env::new("media-429");
    let profile = env.create_profile("13800003008", 1_760_000_000);
    push_course_and_chapter(&env);
    env.push_ok(&cards_html(&video_card(VIDEO_OBJECT, VIDEO_JOB, 60)));
    env.push_ok(&media_status_json("dtoken-study", 60));
    env.push(env.status(429, "too many requests"));
    let out = invoke(
        &env,
        profile.id,
        "study.start",
        json!({"course": "数据结构"}),
    )
    .await
    .unwrap();
    let status: JobStatus = serde_json::from_value(out).unwrap();
    assert_eq!(status.waiting_reason, Some(PauseKind::Rate));
    assert_eq!(status.not_before, Some(1_760_000_060));
    assert_eq!(env.media_report_calls().len(), 1);
    assert_eq!(env.count("SELECT COUNT(*) FROM captchas"), 0);
    env.push_ok(&media_status_json("dtoken-next", 60));
    env.push_ok(r#"{"isPassed":true,"playTime":60,"duration":60}"#);
    let resumed = invoke_at(
        &env,
        Some(profile.id),
        "run.resume",
        json!({"run": status.run_id}),
        1_760_000_061,
    )
    .await
    .unwrap();
    let resumed: JobStatus = serde_json::from_value(resumed).unwrap();
    assert_eq!(resumed.state, ContractRunState::Done);
    assert_eq!(env.media_report_calls().len(), 2);
    assert!(env.media_report_calls()[1].url.ends_with("/dtoken-next"));

    // 5xx → waiting(rate)，不立即重发。
    let env = Env::new("media-500");
    let profile = env.create_profile("13800003009", 1_760_000_000);
    push_course_and_chapter(&env);
    env.push_ok(&cards_html(&video_card(VIDEO_OBJECT, VIDEO_JOB, 60)));
    env.push_ok(&media_status_json("dtoken-study", 60));
    env.push(env.status(503, "unavailable"));
    let out = invoke(
        &env,
        profile.id,
        "study.start",
        json!({"course": "数据结构"}),
    )
    .await
    .unwrap();
    let status: JobStatus = serde_json::from_value(out).unwrap();
    assert_eq!(status.waiting_reason, Some(PauseKind::Rate));
    assert_eq!(env.media_report_calls().len(), 1);

    // 明确限流（Gate Risk）→ waiting(rate)，not_before 取 until 秒级向上取整。
    let env = Env::new("media-risk");
    let profile = env.create_profile("13800003010", 1_760_000_000);
    push_course_and_chapter(&env);
    env.push_ok(&cards_html(&video_card(VIDEO_OBJECT, VIDEO_JOB, 60)));
    env.push_ok(&media_status_json("dtoken-study", 60));
    let until_ms = (1_760_000_000i64 + 90) * 1_000 + 1;
    env.push(ReplayReply::Error(ProtoError::Risk {
        endpoint: "multimedia/log".to_string(),
        until: Some(until_ms),
    }));
    let out = invoke(
        &env,
        profile.id,
        "study.start",
        json!({"course": "数据结构"}),
    )
    .await
    .unwrap();
    let status: JobStatus = serde_json::from_value(out).unwrap();
    assert_eq!(status.waiting_reason, Some(PauseKind::Rate));
    assert_eq!(status.not_before, Some(1_760_000_091));
    assert_eq!(env.media_report_calls().len(), 1);

    // 已发送后超时：写请求不重放，失败关闭，不伪造通过。
    let env = Env::new("media-timeout");
    let profile = env.create_profile("13800003011", 1_760_000_000);
    push_course_and_chapter(&env);
    env.push_ok(&cards_html(&video_card(VIDEO_OBJECT, VIDEO_JOB, 60)));
    env.push_ok(&media_status_json("dtoken-study", 60));
    env.push(ReplayReply::Error(ProtoError::Transport(
        "request timed out".to_string(),
    )));
    let err = invoke(
        &env,
        profile.id,
        "study.start",
        json!({"course": "数据结构"}),
    )
    .await
    .unwrap_err();
    assert_eq!(err.code(), ContractErrorCode::Transport);
    assert_eq!(env.media_report_calls().len(), 1);
    let conn = rusqlite::Connection::open(&env.db_path).unwrap();
    let state: String = conn
        .query_row("SELECT state FROM runs LIMIT 1", [], |row| row.get(0))
        .unwrap();
    assert_eq!(state, "failed");
}

#[tokio::test]
async fn marked_403_only_ispassed_marks_passed() {
    let env = Env::new("marked-403-not-passed");
    let profile = env.create_profile("13800003012", 1_760_000_000);
    let (run_id, challenge_id) = start_marked_403(&env, profile.id).await;
    answer_captcha(&env, profile.id, &challenge_id, 1_760_000_001).await;

    env.push_ok(&media_status_json("dtoken-new", 60));
    env.push_ok(r#"{"isPassed":false,"videoTimeLimit":false,"hasJobLimit":false}"#);
    let sleeper = Arc::new(RecordingSleeper::new());
    let options = StudyOptions {
        sleeper,
        max_reports: 1,
        hop_secs: Some(30),
        mode: VideoMode::Standard,
        ..StudyOptions::default()
    };
    let mut ctx = env.context(1_760_000_002);
    let err = run_study_with(&mut ctx, profile.id, &run_id, "media-worker", &options)
        .await
        .unwrap_err();
    assert_eq!(err.code(), ContractErrorCode::Conflict);
    assert_eq!(env.media_report_calls().len(), 2);
    let run = env.open_store().run(&run_id).unwrap().unwrap();
    assert_eq!(run.state, RunState::Failed);
    let checkpoint: Value = serde_json::from_str(&run.checkpoint).unwrap();
    assert_eq!(checkpoint["task_points"][0]["status"], "pending");
    assert_eq!(checkpoint["task_points"][0]["reports"], 1);
}

#[tokio::test]
async fn recovery_limit_fails_closed_after_two_403_recoveries() {
    let env = Env::new("403-recovery-limit");
    let profile = env.create_profile("13800003013", 1_760_000_000);
    let (run_id, challenge1) = start_marked_403(&env, profile.id).await;
    assert_eq!(env.count("SELECT COUNT(*) FROM captchas"), 1);

    answer_captcha(&env, profile.id, &challenge1, 1_760_000_001).await;
    env.push_ok(&media_status_json("dtoken-1", 60));
    env.push(env.status(403, &marked_403_body()));
    env.push_binary(antispider_png(), None);
    let second = invoke_at(
        &env,
        Some(profile.id),
        "run.resume",
        json!({"run": run_id}),
        1_760_000_002,
    )
    .await
    .unwrap();
    let second: JobStatus = serde_json::from_value(second).unwrap();
    assert_eq!(second.waiting_reason, Some(PauseKind::Captcha));
    assert_eq!(env.count("SELECT COUNT(*) FROM captchas"), 2);
    assert_eq!(env.event_types(profile.id, &run_id, "challenge.pending"), 2);
    let pending = invoke(&env, profile.id, "captcha.pending", json!({"run": run_id}))
        .await
        .unwrap();
    let challenge2 = pending["challenges"][0]["id"].as_str().unwrap().to_string();

    answer_captcha(&env, profile.id, &challenge2, 1_760_000_003).await;
    env.push_ok(&media_status_json("dtoken-2", 60));
    env.push(env.status(403, &marked_403_body()));
    let err = invoke_at(
        &env,
        Some(profile.id),
        "run.resume",
        json!({"run": run_id}),
        1_760_000_004,
    )
    .await
    .unwrap_err();
    assert_eq!(err.code(), ContractErrorCode::Conflict);
    assert_eq!(env.media_report_calls().len(), 3);
    assert_eq!(
        env.count("SELECT COUNT(*) FROM captchas"),
        2,
        "达到上限后不得再建第三个 challenge"
    );
    assert_eq!(env.event_types(profile.id, &run_id, "challenge.pending"), 2);
    let run = env.open_store().run(&run_id).unwrap().unwrap();
    assert_eq!(run.state, RunState::Failed);
    let checkpoint: Value = serde_json::from_str(&run.checkpoint).unwrap();
    assert_eq!(checkpoint["task_points"][0]["status"], "pending");
    assert_eq!(
        checkpoint["task_points"][0]["recoveries"],
        MAX_TASK_RECOVERIES
    );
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

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn concurrent_workers_with_marked_403_create_one_challenge_and_one_report() {
    let env = Arc::new(Env::new("403-concurrent"));
    let profile = env.create_profile("13800003014", 1_760_000_000);
    let run_id =
        start_detached_cards(&env, profile.id, &video_card(VIDEO_OBJECT, VIDEO_JOB, 60)).await;
    env.push_ok(&media_status_json("dtoken-old", 60));
    env.push(env.status(403, &marked_403_body()));
    env.push_binary(antispider_png(), None);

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
    for _ in 0..2 {
        let (owner, result) = receiver
            .recv_timeout(Duration::from_secs(30))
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
    assert_eq!(env.count("SELECT COUNT(*) FROM captchas"), 1);
    assert_eq!(env.media_report_calls().len(), 1);
    assert_eq!(
        env.replay.calls().iter().filter(|call| call.binary).count(),
        1
    );
    assert_eq!(env.event_types(profile.id, &run_id, "challenge.pending"), 1);
}

#[test]
fn legacy_checkpoint_without_recovery_fields_still_decodes() {
    let legacy = json!({
        "version": 1,
        "course": {
            "course_id": "23456789",
            "clazz_id": "1122334",
            "cpi": "99",
            "name": "数据结构"
        },
        "phase": "run",
        "task_points": [{
            "key": "video:1001:1700000000000001",
            "kind": "video",
            "knowledge_id": "1001",
            "object_id": VIDEO_OBJECT,
            "jobid": VIDEO_JOB,
            "other_info": VIDEO_OTHER,
            "duration_secs": 60,
            "status": "blocked",
            "playing_secs": 5,
            "reports": 1
        }],
        "current": 0,
        "quiz": null,
        "blocked": {
            "reason": "legacy",
            "task_point_key": "video:1001:1700000000000001"
        }
    });
    let decoded = StudyState::decode(&legacy.to_string()).unwrap();
    assert_eq!(decoded.task_points[0].status, TaskStatus::Pending);
    assert_eq!(decoded.task_points[0].recoveries, 0);
    assert_eq!(decoded.task_points[0].rejected_observation, None);
    assert_eq!(decoded.task_points[0].playing_secs, 5);
    assert_eq!(decoded.task_points[0].reports, 1);
    let encoded: Value = serde_json::from_str(&decoded.encode().unwrap()).unwrap();
    assert!(encoded.get("blocked").is_none());
    assert!(encoded["task_points"][0].get("recoveries").is_none());
    assert!(encoded["task_points"][0]
        .get("rejected_observation")
        .is_none());
    assert_eq!(encoded["task_points"][0]["status"], "pending");
}
