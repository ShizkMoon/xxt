//! 真实课程离线扫描暴露的四类缺陷回归：
//! cards 翻页空页/模板占位、study.start 同名课程消歧、course.show 空课程章节降级、
//! 非任务点视频/链接过滤。全部走离线 ReplayTransport，不联网。

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::process;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::Arc;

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
use xxt::kernel::store::{NewProfile, Profile, Store};
use xxt::kernel::temp::TempRoot;
use xxt::kernel::FixedClock;
use xxt::packs;
use xxt::packs::study::state::{StudyState, TaskKind, TaskPoint};
use xxt::proto::parse::cards::parse_knowledge_cards;
use xxt::proto::transport::{Method, Response};
use xxt_core::contract::v2::{CourseDetail, ErrorCode, JobStatus, RunState as ContractRunState};

static NEXT_CASE: AtomicU32 = AtomicU32::new(0);

fn zero_budgets() -> [Budget; 6] {
    [Budget {
        min_interval_ms: 0,
        burst: 1,
        jitter_ms: 0,
    }; 6]
}

struct CaseDir(PathBuf);

impl CaseDir {
    fn new(tag: &str) -> Self {
        let path = std::env::temp_dir().join(format!(
            "xxt-study-real-fixes-{}-{tag}-{}",
            process::id(),
            NEXT_CASE.fetch_add(1, Ordering::SeqCst)
        ));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).unwrap();
        Self(path)
    }
}

impl Drop for CaseDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

struct Env {
    _dir: CaseDir,
    db_path: PathBuf,
    secrets: Arc<Secrets>,
    replay: Arc<ReplayTransport>,
    services: Arc<RuntimeServices>,
    config: Config,
}

impl Env {
    fn new(tag: &str) -> Self {
        let dir = CaseDir::new(tag);
        let db_path = dir.0.join("xxt.db");
        let _ = Store::open(&db_path).unwrap();
        let mut config = Config::default();
        config.study.video.mode = VideoMode::Standard;
        let gate = Arc::new(Gate::new(Store::open(&db_path).unwrap()).with_budgets(zero_budgets()));
        let secrets = Arc::new(Secrets::load_or_create(dir.0.join("master.key")).unwrap());
        let replay = Arc::new(ReplayTransport::new(Vec::new()));
        let solvers = Arc::new(SolverChain::from_global_config(&config).unwrap());
        let platform = Arc::new(Platform::new(gate.clone(), secrets.clone(), replay.clone()));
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
        }
    }

    fn profile(&self, phone: &str) -> Profile {
        let mut store = Store::open(&self.db_path).unwrap();
        let mut map = BTreeMap::new();
        map.insert("_uid".to_string(), "uid-study".to_string());
        map.insert("uf".to_string(), "token-study".to_string());
        let cookie_blob_enc = encode_cookies(
            &self.secrets,
            phone,
            &xxt::proto::session::CookieJar::from_map(map),
        )
        .unwrap();
        store
            .create_profile(
                NewProfile {
                    phone: phone.to_string(),
                    name: String::new(),
                    uid: "100000001".to_string(),
                    fid: "678".to_string(),
                    cookie_blob_enc,
                },
                1_760_000_000,
            )
            .unwrap()
    }

    fn context(&self, now: i64) -> Context {
        Context::new(
            Store::open(&self.db_path).unwrap(),
            TempRoot::new(),
            Arc::new(FixedClock::new(now)),
            self.config.clone(),
        )
        .with_services(self.services.clone())
    }

    fn push_ok(&self, body: &str) {
        self.push(ReplayReply::Response(Response {
            status: 200,
            location: None,
            body: body.to_string(),
            set_cookies: Vec::new(),
        }));
        if body.contains("mArg") {
            for _ in 0..6 {
                self.push_ok_raw(&cards_html(""));
            }
        }
    }

    fn push_ok_raw(&self, body: &str) {
        self.push(ReplayReply::Response(Response {
            status: 200,
            location: None,
            body: body.to_string(),
            set_cookies: Vec::new(),
        }));
    }

    fn push(&self, reply: ReplayReply) {
        self.replay.push(reply);
    }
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

const COURSE_PAGE: &str = r#"<html><body><input type="hidden" id="workEnc" value="we-test"/><input id="openc" type="hidden" value="107"/><input id="enc" type="hidden" value="pe-test"/></body></html>"#;
const PLACEHOLDER_FIXTURE: &str =
    include_str!("fixtures/synthetic/knowledge-cards-placeholder.html");
const EMPTY_COURSE_FIXTURE: &str = include_str!("fixtures/synthetic/studentcourse-empty.html");
const SHELL_ONLY_COURSE_FIXTURE: &str =
    include_str!("fixtures/synthetic/studentcourse-shell-only.html");
const NONTASK_CARDS_FIXTURE: &str = include_str!("fixtures/synthetic/knowledge-cards-nontask.html");

fn one_course() -> String {
    r#"<!doctype html><html><body>
<div class="course-card">
<a href="https://mooc1.chaoxing.com/visit/stucoursemiddle?courseid=23456789&clazzid=1122334&cpi=99">课程入口</a>
<span class="course-name" title="数据结构"></span>
<p class="line2 color3" title="张老师"></p>
</div></body></html>"#
        .to_string()
}

fn duplicate_courses() -> String {
    r#"<!doctype html><html><body>
<div class="course-card">
<a href="https://mooc1.chaoxing.com/visit/stucoursemiddle?courseid=1001&clazzid=2001&cpi=99">入口</a>
<span class="course-name" title="重复课程"></span>
<p class="line2 color3" title="张老师"></p>
</div>
<div class="course-card">
<a href="https://mooc1.chaoxing.com/visit/stucoursemiddle?courseid=1002&clazzid=2002&cpi=99">入口</a>
<span class="course-name" title="重复课程"></span>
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

fn video_card(job: Option<bool>, object: &str, jobid: &str) -> String {
    let job = match job {
        Some(true) => r#""job":true,"#,
        Some(false) => r#""job":false,"#,
        None => "",
    };
    format!(
        r#"{{{job}"objectId":"{object}","jobid":"{jobid}","otherInfo":"nodeId_1-cpi_100000002&courseId=300000001","property":{{"module":"insertvideo","duration":60}}}}"#
    )
}

fn media_status_json() -> &'static str {
    r#"{"status":"success","dtoken":"dtoken-study","duration":60}"#
}

fn card_calls(env: &Env) -> Vec<xxt::chaoxing::RecordedCall> {
    env.replay
        .calls()
        .into_iter()
        .filter(|call| call.url.ends_with("/mooc-ans/knowledge/cards"))
        .collect()
}

#[test]
fn cards_template_placeholder_and_empty_response_parse_as_zero_cards() {
    assert!(parse_knowledge_cards("").unwrap().is_empty());
    assert!(parse_knowledge_cards("   \n").unwrap().is_empty());
    assert!(parse_knowledge_cards("mArg = $mArg").unwrap().is_empty());
    assert!(parse_knowledge_cards(PLACEHOLDER_FIXTURE)
        .unwrap()
        .is_empty());
    assert!(parse_knowledge_cards("mArg=$mArg;").unwrap().is_empty());
    assert!(parse_knowledge_cards(&cards_html("")).unwrap().is_empty());
    for body in [
        "<html><body>改版后的页面</body></html>",
        r#"<script>mArg = {"noAttachments": []};</script>"#,
        r#"<script>mArg = {"attachments": "bad"};</script>"#,
    ] {
        let err = parse_knowledge_cards(body).unwrap_err();
        assert!(
            matches!(err, xxt::proto::ProtoError::ParseDrift { .. }),
            "{body} 应继续 fail-closed，实际 {err:?}"
        );
    }
    let err = parse_knowledge_cards("<html><body>该章节未开放</body></html>").unwrap_err();
    assert!(matches!(
        err,
        xxt::proto::ProtoError::ParseDrift { ref detail, .. } if detail.contains("章节未开放")
    ));
}

#[tokio::test]
async fn pagination_continues_past_empty_and_placeholder_pages_to_seventh_page() {
    let env = Env::new("pagination-placeholder");
    let profile = env.profile("13800009001");
    env.push_ok(&one_course());
    env.push_ok(&chapter_html(&["1001"]));
    env.push_ok_raw(""); // num=0 空响应，单页空不能停
    env.push_ok_raw(&cards_html(&video_card(Some(true), "obj-v", "job-v"))); // num=1 有卡
    env.push_ok_raw("mArg = $mArg"); // num=2 模板占位
    env.push_ok_raw("mArg = $mArg"); // num=3 模板占位
    env.push_ok_raw(""); // num=4 空响应
    env.push_ok_raw(&cards_html("")); // num=5 空 attachments
    env.push_ok_raw("mArg = $mArg"); // num=6 模板占位
    env.push_ok_raw(media_status_json());
    env.push_ok_raw(r#"{"isPassed":true,"playTime":60,"duration":60}"#);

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
    let result = status.result.unwrap();
    assert_eq!(result["total"], 1);
    assert_eq!(result["passed"], 1);

    let calls = card_calls(&env);
    assert_eq!(calls.len(), 7, "空页与占位页都不提前停，固定请求 num=0..=6");
    for (index, call) in calls.iter().enumerate() {
        let num = call
            .query
            .iter()
            .find(|(key, _)| key == "num")
            .map(|(_, value)| value.as_str());
        assert_eq!(num, Some(index.to_string().as_str()));
    }
}

#[tokio::test]
async fn all_empty_card_responses_do_not_turn_into_parse_drift() {
    let env = Env::new("pagination-all-empty");
    let profile = env.profile("13800009002");
    env.push_ok(&one_course());
    env.push_ok(&chapter_html(&["1001"]));
    env.push_ok_raw("");
    for num in 1..=6 {
        if num % 2 == 1 {
            env.push_ok_raw("mArg = $mArg");
        } else {
            env.push_ok_raw(&cards_html(""));
        }
    }
    let err = invoke(
        &env,
        profile.id,
        "study.start",
        json!({"course": "数据结构"}),
    )
    .await
    .unwrap_err();
    assert_eq!(err.code(), ErrorCode::Conflict, "全空响应应报无任务点冲突");
    assert_eq!(
        card_calls(&env).len(),
        7,
        "全部 7 页都请求完才报无任务点，不提前停止"
    );
}

#[tokio::test]
async fn study_start_resolves_same_name_courses_by_id_and_returns_safe_candidates() {
    let env = Env::new("same-name-selector");
    let profile = env.profile("13800009003");

    env.push_ok(&duplicate_courses());
    let err = invoke(
        &env,
        profile.id,
        "study.start",
        json!({"course": "重复课程", "detach": true}),
    )
    .await
    .unwrap_err();
    assert_eq!(err.code(), ErrorCode::AmbiguousTarget);
    let details = err.details().expect("歧义应带候选");
    let candidates = details["candidates"].as_array().expect("candidates 数组");
    assert_eq!(candidates.len(), 2);
    let ids: Vec<(&str, &str)> = candidates
        .iter()
        .map(|candidate| {
            (
                candidate["courseid"].as_str().expect("courseid"),
                candidate["clazzid"].as_str().expect("clazzid"),
            )
        })
        .collect();
    assert!(ids.contains(&("1001", "2001")));
    assert!(ids.contains(&("1002", "2002")));
    assert!(!err.to_string().contains("13800009003"));
    assert!(!details.to_string().contains("13800009003"));

    env.push_ok(&duplicate_courses());
    let created = invoke(
        &env,
        profile.id,
        "study.start",
        json!({"course": "重复课程", "course_id": "1002", "clazzid": "2002", "detach": true}),
    )
    .await
    .unwrap();
    let run_id = created["run_id"].as_str().unwrap();
    let store = Store::open(&env.db_path).unwrap();
    let run = store.run(run_id).unwrap().unwrap();
    let state = StudyState::from_run(&run).unwrap();
    assert_eq!(state.course.course_id, "1002");
    assert_eq!(state.course.clazz_id, "2002");

    env.push_ok(&duplicate_courses());
    let created = invoke(
        &env,
        profile.id,
        "study.start",
        json!({"clazzid": "2001", "detach": true}),
    )
    .await
    .unwrap();
    let run_id = created["run_id"].as_str().unwrap();
    let run = store.run(run_id).unwrap().unwrap();
    let state = StudyState::from_run(&run).unwrap();
    assert_eq!(state.course.course_id, "1001");
    assert_eq!(state.course.clazz_id, "2001");
}

#[test]
fn empty_course_requires_explicit_copy_and_shell_alone_is_parse_drift() {
    let explicit =
        xxt::proto::parse::chapters::parse_chapters("<html><body><p>暂无章节</p></body></html>")
            .unwrap();
    assert!(explicit.nodes.is_empty());
    let progress = explicit.progress.expect("显式空课程文案应降级 0/0");
    assert_eq!((progress.done, progress.total), (0, 0));

    let err = xxt::proto::parse::chapters::parse_chapters(SHELL_ONLY_COURSE_FIXTURE).unwrap_err();
    assert!(
        matches!(err, xxt::proto::ProtoError::ParseDrift { .. }),
        "仅外壳缺章节行且无进度必须 ParseDrift，实际 {err:?}"
    );

    let page = include_str!("fixtures/pages/mooc2-ans_mycourse_studentcourse.html");
    let non_empty = xxt::proto::parse::chapters::parse_chapters(page).unwrap();
    assert!(!non_empty.nodes.is_empty(), "非空章节页不得回归");
    assert!(non_empty.progress.is_some());
    assert!(non_empty.nodes.iter().any(|node| node.level == 1));
}

#[tokio::test]
async fn course_show_degrades_recognizable_empty_course_but_not_drift() {
    let env = Env::new("empty-course");
    let profile = env.profile("13800009004");

    env.push_ok(&one_course());
    env.push_ok(COURSE_PAGE);
    env.push_ok(EMPTY_COURSE_FIXTURE);
    let detail: CourseDetail = serde_json::from_value(
        invoke(
            &env,
            profile.id,
            "course.show",
            json!({"course": "数据结构"}),
        )
        .await
        .unwrap(),
    )
    .unwrap();
    assert!(detail.chapters.is_empty());
    assert!(detail.plan.task_points.is_empty());
    let progress = detail.progress.expect("空课程应返回 0 进度");
    assert_eq!((progress.done, progress.total), (0, 0));

    env.push_ok(&one_course());
    env.push_ok(COURSE_PAGE);
    env.push_ok(r#"<html><body><div>页面改版后的占位内容</div></body></html>"#);
    let err = invoke(
        &env,
        profile.id,
        "course.show",
        json!({"course": "数据结构"}),
    )
    .await
    .unwrap_err();
    assert_eq!(err.code(), ErrorCode::ParseDrift);
}

#[tokio::test]
async fn course_show_shell_only_chapter_page_is_parse_drift() {
    let env = Env::new("shell-only-course");
    let profile = env.profile("13800009006");
    env.push_ok(&one_course());
    env.push_ok(COURSE_PAGE);
    env.push_ok(SHELL_ONLY_COURSE_FIXTURE);
    let err = invoke(
        &env,
        profile.id,
        "course.show",
        json!({"course": "数据结构"}),
    )
    .await
    .unwrap_err();
    assert_eq!(err.code(), ErrorCode::ParseDrift);
}

#[test]
fn non_task_video_and_hyperlink_are_filtered_but_workid_remains() {
    let cards = parse_knowledge_cards(NONTASK_CARDS_FIXTURE).unwrap();
    let points: Vec<Option<TaskPoint>> = cards
        .iter()
        .enumerate()
        .map(|(index, card)| TaskPoint::from_card("1001", index, card))
        .collect();
    assert!(points[0].is_none(), "job=false 的视频不是任务点");
    assert!(points[1].is_none(), "无 job 的 hyperlink 不是任务点");
    assert!(points[2].is_none(), "job=false 的 hyperlink 不是任务点");
    let work = points[3].as_ref().expect("无 job 的 workid 必须保留");
    assert_eq!(work.kind, TaskKind::Quiz);
    assert_eq!(work.jobid.as_deref(), Some("work-123"));
    assert_eq!(points[4].as_ref().unwrap().kind, TaskKind::Video);
    assert_eq!(points[5].as_ref().unwrap().kind, TaskKind::Quiz);
}

#[tokio::test]
async fn study_start_ignores_non_task_video_and_hyperlink_without_unsupported_or_extra_report() {
    let env = Env::new("nontask-filter");
    let profile = env.profile("13800009005");
    env.push_ok(&one_course());
    env.push_ok(&chapter_html(&["1001"]));
    let attachments = format!(
        "{},{},{}",
        r#"{"job":false,"type":"video","objectId":"nontask-v","jobid":"nv1","property":{"module":"insertvideo","duration":60}}"#,
        r#"{"type":"hyperlink","objectId":"link-1","jobid":"link-job","property":{"module":"insertlink"}}"#,
        video_card(Some(true), "obj-task", "job-task")
    );
    env.push_ok(&cards_html(&attachments));
    env.push_ok_raw(media_status_json());
    env.push_ok_raw(r#"{"isPassed":true,"playTime":60,"duration":60}"#);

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
    let result = status.result.unwrap();
    assert_eq!(result["total"], 1, "只收真实任务点");
    let report_calls: Vec<_> = env
        .replay
        .calls()
        .into_iter()
        .filter(|call| call.url.contains("/mooc-ans/multimedia/log/a/"))
        .collect();
    assert_eq!(report_calls.len(), 1, "不对非任务点视频多报");
    assert!(env
        .replay
        .calls()
        .iter()
        .all(|call| call.method == Method::Get));
}
