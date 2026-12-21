//! v2 `library` pack 集成测试：9 条命令、分页、题型契约、资产物化与 materialize run。
//!
//! 全部使用离线 fixture 与 `ReplayTransport`，不访问真实网络，也不写 profile 临时目录之外的位置。

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::process;
use std::sync::atomic::{AtomicI64, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};

use serde_json::{json, Value};
use sha2::{Digest as _, Sha256};
use xxt::chaoxing::{encode_cookies, Platform, ReplayReply, ReplayTransport};
use xxt::kernel::config::Config;
use xxt::kernel::dispatcher::{CommandRequest, Context, Dispatcher, InvocationSource};
use xxt::kernel::error::{ErrorCode, KernelError};
use xxt::kernel::gate::{Budget, Gate};
use xxt::kernel::registry::Registry;
use xxt::kernel::runs::Runs;
use xxt::kernel::secrets::Secrets;
use xxt::kernel::services::RuntimeServices;
use xxt::kernel::solver::SolverChain;
use xxt::kernel::store::{NewProfile, Profile, Store};
use xxt::kernel::temp::TempRoot;
use xxt::kernel::FixedClock;
use xxt::packs;
use xxt::packs::library::{run_materialize, MaterializeTask};
use xxt::proto::session::CookieJar;
use xxt::proto::transport::{BinaryResponse, Response};
use xxt_core::contract::v2::{
    AssetManifest, AssetRole, AssetStatus, CourseDetail, CourseList, CourseTaskPoint,
    HomeworkDetail, HomeworkList, HomeworkResult, HomeworkResultVersion, JobStatus, ListView,
    MaterialList, MaterializeOutput, QuestionResponse, QuestionSet, RunState,
};

const COURSE_PAGE: &str = include_str!("fixtures/pages/mooc1_visit_stucoursemiddle.html");
const CHAPTERS: &str = include_str!("fixtures/pages/mooc2-ans_mycourse_studentcourse.html");
const CHAPTERS_DRIFT: &str = "<html><body>没有此页面访问权限</body></html>";
const WORK_LIST: &str = include_str!("fixtures/pages/mooc1_mooc2_work_list.html");
const WORK_LIST_DRIFT: &str = "<html><body>没有此页面访问权限</body></html>";
const RESULT_HTML: &str = include_str!("fixtures/pages/biz-u6-result.html");
const EVALVIEW_PENDING: &str = include_str!("fixtures/pages/evalview-3394078.html");
const BIZ2_HTML: &str = include_str!("fixtures/pages/biz2.html");
const DB1_HTML: &str = include_str!("fixtures/pages/db1.html");
const HP1_HTML: &str = include_str!("fixtures/pages/hp1.html");
/// 待批阅页有学生作答，但没有 `totalScore` 或 `rightAnswerContent`。
const PENDING_STU_ANSWER_HTML: &str = r#"<html><body>
<h2 class="mark_title">待批阅合成页</h2>
<div class="infoHead"><span>题量: 1</span><span>满分: 100</span></div>
<h2 class="type_tit">一. 单选题（共1题，100分）</h2>
<div class="questionLi" id="question950001">
  <h3 class="mark_name">1. <span class="colorShallow">(单选题)</span><p>题干</p></h3>
  <ul class="mark_letter"><li>A. 甲</li><li>B. 乙</li></ul>
  <span class="stuAnswerContent">A</span>
</div>
</body></html>"#;
const DATALIST: &str = include_str!("fixtures/pages/mooc2-ans_coursedata_stu-datalist.html");
const META_HTML: &str = r#"<html><body>
<h2 class="mark_title">作业详情</h2>
<div class="infoHead">大作业 <span>题量: 1</span><span>满分: 100</span>
<p>作答时间: 11-02 10:00 至 11-24 00:00</p></div>
</body></html>"#;
const FINAL_QUIZ: &str = include_str!("fixtures/pages/biz-final-quiz.html");
const LISTENING: &str = include_str!("fixtures/pages/synthetic-dowork-listening.html");
const SCHEDULE: &str = include_str!("fixtures/pages/kb_curriculum_getMyLessons.json");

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
            "xxt-library-pack-test-{}-{}-{}",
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
        let solvers = Arc::new(SolverChain::from_global_config(&Config::default()).unwrap());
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
            Config::default(),
        )
        .with_services(self.services.clone())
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

    fn create_profile(&self, phone: &str, logged_in: bool, now: i64) -> Profile {
        let mut store = self.open_store();
        let cookie_blob_enc = if logged_in {
            let mut map = BTreeMap::new();
            map.insert("_uid".to_string(), "uid-library".to_string());
            map.insert("uf".to_string(), "token-library".to_string());
            encode_cookies(&self.secrets, phone, &CookieJar::from_map(map)).unwrap()
        } else {
            Vec::new()
        };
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

fn err(reply: xxt::proto::ProtoError) -> ReplayReply {
    ReplayReply::Error(reply)
}

async fn invoke(
    env: &Env,
    profile_id: Option<i64>,
    source: InvocationSource,
    command: &str,
    args: Value,
) -> Result<Value, KernelError> {
    invoke_at(env, profile_id, source, command, args, 1_760_000_000).await
}

async fn invoke_at(
    env: &Env,
    profile_id: Option<i64>,
    source: InvocationSource,
    command: &str,
    args: Value,
    now: i64,
) -> Result<Value, KernelError> {
    let mut ctx = env.context(now);
    let mut request = CommandRequest::new(command, args, source);
    if let Some(id) = profile_id {
        request = request.with_profile(id);
    }
    let dispatcher = Dispatcher::new(Registry::builtin_with(packs::commands()).unwrap());
    dispatcher.invoke(&mut ctx, request).await
}

fn sha256_hex(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

fn course_list_html(courses: &[(&str, &str, &str)]) -> String {
    let mut html = String::from("<!doctype html><html><body>");
    for (name, courseid, clazzid) in courses {
        html.push_str(&format!(
            r#"<div class="course-card">
<a href="https://mooc1.chaoxing.com/visit/stucoursemiddle?courseid={courseid}&clazzid={clazzid}&cpi=99">课程入口</a>
<span class="course-name" title="{name}"></span>
<p class="line2 color3" title="张老师"></p>
</div>"#
        ));
    }
    html.push_str("</body></html>");
    html
}

fn one_course() -> String {
    course_list_html(&[("数据结构", "23456789", "1122334")])
}

fn mp3_bytes() -> Vec<u8> {
    let mut bytes = b"ID3\x04\x00\x00\x00\x00\x00\x00".to_vec();
    bytes.extend_from_slice(b"library-pack-mp3-fixture-body");
    bytes
}

fn dowork_with_audio() -> String {
    r#"<!doctype html><html><body>
<form id="submitForm" action="/mooc-ans/work/addStudentWorkNewWeb">
<input type="hidden" id="answertype501" value="0" />
<h2 class="mark_title">听力练习</h2>
<div class="questionLi" id="question501" typeName="单选题">
<h3 class="mark_name"><p>Listen and choose [asset:a1]</p></h3>
<iframe class="ans-insertaudio-module audio" data="bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb" filename="sample.mp3"></iframe>
<div class="answerBg"><span data="C" class="num_option">A</span><div class="answer_p"><p>alpha</p></div></div>
<div class="answerBg"><span data="D" class="num_option">B</span><div class="answer_p"><p>beta</p></div></div>
</div>
</form></body></html>"#
        .to_string()
}

fn dowork_with_direct_image(url: &str) -> String {
    format!(
        r#"<!doctype html><html><body>
<form id="submitForm" action="/mooc-ans/work/addStudentWorkNewWeb">
<input type="hidden" id="answertype701" value="0" />
<h2 class="mark_title">图片题</h2>
<div class="questionLi" id="question701" typeName="单选题">
<h3 class="mark_name"><p>看图选答案 <img src="{url}" alt="figure" /></p></h3>
<div class="answerBg"><span data="A" class="num_option">A</span><div class="answer_p"><p>alpha</p></div></div>
</div>
</form></body></html>"#
    )
}

fn audio_datalist() -> String {
    r#"<!doctype html><html><body><dl class="datalist">
<dt onclick="toOpen('sample.mp3','mp3',3394101,'','','',1,2,'','enc-audio')">sample.mp3</dt>
</dl></body></html>"#
        .to_string()
}

fn course_download_script(env: &Env, body: &[u8], location: &str) {
    env.push_ok(&one_course());
    env.push_ok(&audio_datalist());
    env.push_redirect(location);
    env.push_binary(body.to_vec(), Some("attachment; filename=\"audio.mp3\""));
}

#[test]
fn registry_exposes_all_nine_library_commands() {
    let commands = packs::library::commands();
    let ids: Vec<String> = commands
        .iter()
        .map(|command| command.spec().id().to_string())
        .collect();
    for expected in [
        "course.list",
        "course.show",
        "course.materials",
        "course.download",
        "homework.list",
        "homework.show",
        "homework.result",
        "homework.questions",
        "homework.files",
    ] {
        assert!(ids.iter().any(|id| id == expected), "缺少命令 {expected}");
    }
    assert_eq!(ids.len(), 9);
}

#[tokio::test]
async fn course_list_paginates_brief_and_full_with_field_diff() {
    let env = Env::new("course-list");
    let profile = env.create_profile("13800001001", true, 1_760_000_000);
    let mut courses: Vec<(String, String, String)> = vec![
        (
            "高等数学(二)".to_string(),
            "1001".to_string(),
            "2001".to_string(),
        ),
        (
            "大学物理".to_string(),
            "1002".to_string(),
            "2002".to_string(),
        ),
        (
            "程序设计基础".to_string(),
            "1003".to_string(),
            "2003".to_string(),
        ),
    ];
    for index in 3..55 {
        courses.push((
            format!("课程{index}"),
            format!("cid{index}"),
            format!("clz{index}"),
        ));
    }
    let refs: Vec<(&str, &str, &str)> = courses
        .iter()
        .map(|(name, courseid, clazzid)| (name.as_str(), courseid.as_str(), clazzid.as_str()))
        .collect();
    let html = course_list_html(&refs);

    for _ in 0..3 {
        env.push_ok(SCHEDULE);
        env.push_ok(&html);
    }

    let first = invoke(
        &env,
        Some(profile.id),
        InvocationSource::Local,
        "course.list",
        json!({}),
    )
    .await
    .unwrap();
    let first_typed: CourseList = serde_json::from_value(first.clone()).unwrap();
    assert_eq!(
        xxt_core::contract::v2::CourseListVersion::AS_STR,
        "xxt.course-list/v1"
    );
    assert_eq!(first_typed.view, ListView::Brief);
    assert_eq!(first_typed.items.len(), 50);
    let cursor = first_typed
        .next_cursor
        .clone()
        .expect("第一页应有 next_cursor");
    assert!(!first["items"][0]
        .as_object()
        .unwrap()
        .contains_key("clazzid"));
    assert_eq!(first_typed.items[0].name, "高等数学(二)");
    assert!(first_typed.items[0].active);
    assert!(!first_typed.items[10].active);

    let second = invoke(
        &env,
        Some(profile.id),
        InvocationSource::Local,
        "course.list",
        json!({"cursor": cursor, "limit": 50}),
    )
    .await
    .unwrap();
    let second_typed: CourseList = serde_json::from_value(second).unwrap();
    assert_eq!(second_typed.items.len(), 5);
    assert!(second_typed.next_cursor.is_none());

    let full = invoke(
        &env,
        Some(profile.id),
        InvocationSource::Local,
        "course.list",
        json!({"view": "full", "limit": 3}),
    )
    .await
    .unwrap();
    let full_typed: CourseList = serde_json::from_value(full.clone()).unwrap();
    assert_eq!(full_typed.view, ListView::Full);
    assert_eq!(full_typed.items.len(), 3);
    assert_eq!(full_typed.items[0].clazzid.as_deref(), Some("2001"));
    assert!(full["items"][0]
        .as_object()
        .unwrap()
        .contains_key("clazzid"));
    assert!(full_typed.next_cursor.is_some());
}

#[tokio::test]
async fn course_show_merges_progress_chapters_and_task_points() {
    let env = Env::new("course-show");
    let profile = env.create_profile("13800001002", true, 1_760_000_000);
    env.push_ok(&one_course());
    env.push_ok(COURSE_PAGE);
    env.push_ok(CHAPTERS);

    let value = invoke(
        &env,
        Some(profile.id),
        InvocationSource::Local,
        "course.show",
        json!({"course": "数据结构"}),
    )
    .await
    .unwrap();
    let detail: CourseDetail = serde_json::from_value(value).unwrap();
    assert_eq!(
        xxt_core::contract::v2::CourseDetailVersion::AS_STR,
        "xxt.course-detail/v1"
    );
    assert_eq!(detail.course, "数据结构");
    assert_eq!(detail.teacher, "张老师");
    assert_eq!(detail.courseid, "23456789");
    assert_eq!(detail.clazzid, "1122334");
    let progress = detail.progress.expect("应有进度");
    assert_eq!((progress.done, progress.total), (12, 34));
    assert_eq!(detail.chapters, detail.nodes);
    assert!(detail
        .chapters
        .iter()
        .any(|node| node.level == 0 && node.text.contains("函数与极限")));
    assert_eq!(detail.chapters.len(), 6);
    let task_points: Vec<CourseTaskPoint> = detail.plan.task_points;
    assert!(task_points
        .iter()
        .any(|point| { point.text == "1.1 数列的极限" && point.status == "未开放" }));
    assert!(task_points.iter().any(|point| {
        point.text == "1.2 函数的连续性" && point.status == "3个待完成"
    }));
    assert!(task_points.iter().all(|point| !point.text.contains(" | ")));
}

#[tokio::test]
async fn course_materials_lists_and_paginates() {
    let env = Env::new("course-materials");
    let profile = env.create_profile("13800001003", true, 1_760_000_000);
    env.push_ok(&one_course());
    env.push_ok(DATALIST);

    let value = invoke(
        &env,
        Some(profile.id),
        InvocationSource::Local,
        "course.materials",
        json!({"course": "数据结构"}),
    )
    .await
    .unwrap();
    let list: MaterialList = serde_json::from_value(value).unwrap();
    assert_eq!(
        xxt_core::contract::v2::MaterialListVersion::AS_STR,
        "xxt.material-list/v1"
    );
    assert_eq!(list.view, ListView::Brief);
    assert_eq!(list.items.len(), 3);
    assert_eq!(list.items[0].kind, "pdf");
    assert_eq!(list.items[0].name, "实验指导书.pdf");
    assert_eq!(list.items[0].data_id, 3394079);
    assert!(list.items[0].path.is_none());
    assert_eq!(list.items[2].kind, "afolder");
    assert!(list.next_cursor.is_none());

    env.push_ok(&one_course());
    env.push_ok(DATALIST);
    let paged = invoke(
        &env,
        Some(profile.id),
        InvocationSource::Local,
        "course.materials",
        json!({"course": "数据结构", "view": "full", "limit": 2}),
    )
    .await
    .unwrap();
    let paged_typed: MaterialList = serde_json::from_value(paged).unwrap();
    assert_eq!(paged_typed.items.len(), 2);
    assert!(paged_typed.next_cursor.is_some());
}

#[tokio::test]
async fn course_download_materializes_mp3_into_cas_and_is_idempotent() {
    let env = Env::new("course-download");
    let profile = env.create_profile("13800001004", true, 1_760_000_000);
    let body = mp3_bytes();
    let expected_sha = sha256_hex(&body);
    let location = "https://pan-yz.chaoxingcdn.com/media/signed?token=secret";

    course_download_script(&env, &body, location);
    let first = invoke(
        &env,
        Some(profile.id),
        InvocationSource::Local,
        "course.download",
        json!({"course": "数据结构", "material": 3394101}),
    )
    .await
    .unwrap();
    let manifest: AssetManifest = serde_json::from_value(first.clone()).unwrap();
    assert_eq!(
        xxt_core::contract::v2::AssetManifestVersion::AS_STR,
        "xxt.asset-manifest/v1"
    );
    assert_eq!(manifest.stats.requested, 1);
    assert_eq!(manifest.stats.materialized, 1);
    assert_eq!(manifest.stats.failed, 0);
    assert_eq!(manifest.stats.bytes, body.len() as u64);
    let asset = &manifest.assets[0];
    assert_eq!(asset.id, "3394101");
    assert_eq!(asset.material_id, Some(3394101));
    assert_eq!(asset.role, AssetRole::Audio);
    assert_eq!(asset.status, AssetStatus::Materialized);
    assert_eq!(asset.sha256.as_deref(), Some(expected_sha.as_str()));
    assert_eq!(asset.bytes, Some(body.len() as u64));
    assert_eq!(asset.mime.as_deref(), Some("audio/mpeg"));
    assert_eq!(asset.filename.as_deref(), Some("sample.mp3"));
    let path = PathBuf::from(asset.path.clone().expect("本地命令返回 path"));
    assert!(path.exists());
    assert_eq!(
        path.file_name().unwrap().to_string_lossy(),
        format!("{expected_sha}.mp3")
    );
    assert_eq!(std::fs::read(&path).unwrap(), body);
    let text = first.to_string();
    assert!(!text.contains("chaoxingcdn"));
    assert!(!text.contains("token=secret"));
    assert!(!text.contains("http://") && !text.contains("https://"));

    course_download_script(&env, &body, location);
    let second = invoke(
        &env,
        Some(profile.id),
        InvocationSource::Http,
        "course.download",
        json!({"course": "数据结构", "material": 3394101}),
    )
    .await
    .unwrap();
    let reused: AssetManifest = serde_json::from_value(second.clone()).unwrap();
    assert_eq!(
        reused.assets[0].sha256.as_deref(),
        Some(expected_sha.as_str())
    );
    assert!(reused.assets[0].path.is_none(), "远程来源不返回本机路径");
    assert!(second.get("path").is_none());
    assert!(path.exists(), "第二次应复用 CAS 文件");
}

#[tokio::test]
async fn course_download_rejects_non_official_cdn_location() {
    let env = Env::new("course-download-whitelist");
    let profile = env.create_profile("13800001005", true, 1_760_000_000);
    env.push_ok(&one_course());
    env.push_ok(&audio_datalist());
    env.push_redirect("https://evil.example.invalid/download/file.mp3");

    let value = invoke(
        &env,
        Some(profile.id),
        InvocationSource::Local,
        "course.download",
        json!({"course": "数据结构", "material": 3394101}),
    )
    .await
    .unwrap();
    let manifest: AssetManifest = serde_json::from_value(value.clone()).unwrap();
    assert_eq!(manifest.assets.len(), 1);
    assert_eq!(manifest.assets[0].status, AssetStatus::Failed);
    assert_eq!(manifest.stats.failed, 1);
    assert_eq!(manifest.assets[0].sha256, None);
    let text = value.to_string();
    assert!(!text.contains("evil.example.invalid/download"));
    assert!(!text.contains("secure"));
    let calls = env.replay.calls();
    assert_eq!(calls.len(), 3, "被拒绝的 CDN 地址不应发二进制请求");
    assert!(calls
        .iter()
        .all(|call| !call.url.contains("evil.example.invalid")));
}

#[tokio::test]
async fn course_download_reports_cas_write_failure_and_cleans_staging() {
    let env = Env::new("course-cas-fail");
    let profile = env.create_profile("13800001006", true, 1_760_000_000);
    let temp = TempRoot::new();
    temp.ensure().unwrap();
    let blocker = temp.root().join("assets").join(profile.id.to_string());
    let _ = std::fs::remove_dir_all(&blocker);
    std::fs::write(&blocker, b"block CAS scope").unwrap();

    course_download_script(
        &env,
        &mp3_bytes(),
        "https://pan-yz.chaoxingcdn.com/media/file.mp3",
    );
    let error = invoke(
        &env,
        Some(profile.id),
        InvocationSource::Local,
        "course.download",
        json!({"course": "数据结构", "material": 3394101}),
    )
    .await
    .unwrap_err();
    assert_eq!(error.code(), xxt::kernel::error::ErrorCode::Internal);
    assert!(error.message().contains("CAS 写入失败"));
    let staging = temp.staging_scope_dir(profile.id).unwrap();
    let leftovers: Vec<_> = std::fs::read_dir(&staging)
        .unwrap()
        .filter_map(Result::ok)
        .collect();
    assert!(leftovers.is_empty(), "CAS 写失败后暂存文件应清理");
    let _ = std::fs::remove_file(&blocker);
}

#[tokio::test]
async fn homework_list_and_show_and_pagination() {
    let env = Env::new("homework-list");
    let profile = env.create_profile("13800001007", true, 1_760_000_000);
    env.push_ok(&one_course());
    env.push_ok(COURSE_PAGE);
    env.push_ok(WORK_LIST);
    env.push_ok(META_HTML);

    let list_value = invoke(
        &env,
        Some(profile.id),
        InvocationSource::Local,
        "homework.list",
        json!({"course": "数据结构", "view": "full"}),
    )
    .await
    .unwrap();
    let list: HomeworkList = serde_json::from_value(list_value.clone()).unwrap();
    assert_eq!(
        xxt_core::contract::v2::HomeworkListVersion::AS_STR,
        "xxt.homework-list/v1"
    );
    assert_eq!(list.view, ListView::Full);
    assert_eq!(list.tallies[0].total, 3);
    assert_eq!(list.tallies[0].pending, 1);
    assert_eq!(
        list.tallies[0].progress.as_ref().map(|p| (p.done, p.total)),
        Some((3, 6))
    );
    assert_eq!(list.rows.len(), 1);
    assert_eq!(list.rows[0].index, 2);
    assert_eq!(list.rows[0].status, "未交");
    assert_eq!(list.rows[0].work_id.as_deref(), Some("202"));
    assert_eq!(list.rows[0].course_id.as_deref(), Some("23456789"));
    assert_eq!(list.rows[0].class_id.as_deref(), Some("1122334"));
    assert!(list.rows[0]
        .deadline
        .as_deref()
        .is_some_and(|d| d.contains("11-24")));
    assert!(list.failed.is_empty());
    assert!(list.next_cursor.is_none());

    env.push_ok(&one_course());
    env.push_ok(WORK_LIST);
    env.push_ok(META_HTML);
    let detail_value = invoke(
        &env,
        Some(profile.id),
        InvocationSource::Local,
        "homework.show",
        json!({"course": "数据结构", "n": 2}),
    )
    .await
    .unwrap();
    let detail: HomeworkDetail = serde_json::from_value(detail_value).unwrap();
    assert_eq!(
        xxt_core::contract::v2::HomeworkDetailVersion::AS_STR,
        "xxt.homework-detail/v1"
    );
    assert_eq!(detail.index, 2);
    assert_eq!(detail.status, "未交");
    assert_eq!(detail.title.as_deref(), Some("大作业"));
    assert_eq!(detail.question_count, Some(1));
    assert_eq!(detail.full_score, Some(100));
    assert!(detail.start_time.is_some());
    assert!(detail.deadline.is_some());
}

#[tokio::test]
async fn homework_list_full_brief_pagination_and_finished_filter() {
    let env = Env::new("homework-list-page");
    let profile = env.create_profile("13800001008", true, 1_760_000_000);
    env.push_ok(&one_course());
    env.push_ok(COURSE_PAGE);
    env.push_ok(WORK_LIST);
    env.push_ok(META_HTML);

    let value = invoke(
        &env,
        Some(profile.id),
        InvocationSource::Local,
        "homework.list",
        json!({"course": "数据结构", "include_finished": true, "limit": 2}),
    )
    .await
    .unwrap();
    let list: HomeworkList = serde_json::from_value(value.clone()).unwrap();
    assert_eq!(list.rows.len(), 2);
    assert!(list.next_cursor.is_some());
    assert!(!value["rows"][0].as_object().unwrap().contains_key("workId"));
    assert!(!value["rows"][0]
        .as_object()
        .unwrap()
        .contains_key("classId"));
    assert!(!value["rows"][0]
        .as_object()
        .unwrap()
        .contains_key("courseId"));
}

#[tokio::test]
async fn homework_questions_final_quiz_keeps_submit_key_separate_from_label() {
    let env = Env::new("homework-questions-final");
    let profile = env.create_profile("13800001009", true, 1_760_000_000);
    env.push_ok(&one_course());
    env.push_ok(COURSE_PAGE);
    env.push_ok(WORK_LIST);
    env.push_ok(FINAL_QUIZ);

    let value = invoke(
        &env,
        Some(profile.id),
        InvocationSource::Local,
        "homework.questions",
        json!({"course": "数据结构", "index": 1}),
    )
    .await
    .unwrap();
    let set: QuestionSet = serde_json::from_value(value.clone()).unwrap();
    assert_eq!(
        xxt_core::contract::v2::QuestionSetVersion::AS_STR,
        "xxt.question-set/v1"
    );
    assert_eq!(set.questions.len(), 20);
    let question = set
        .questions
        .iter()
        .find(|question| question.qid == "406606706")
        .expect("应有 qid 406606706");
    assert_eq!(question.raw_answer_type, 0);
    assert_eq!(question.type_name, "单选题");
    let QuestionResponse::Choice { options } = &question.response else {
        panic!("单选题应归一为 choice: {:?}", question.response);
    };
    let keys: Vec<&str> = options.iter().map(|o| o.key.as_str()).collect();
    let labels: Vec<&str> = options.iter().map(|o| o.label.as_str()).collect();
    assert_eq!(keys, ["C", "D", "A", "B"]);
    assert_eq!(labels, ["A", "B", "C", "D"]);
    assert!(question.stem.contains("__") || !question.stem.is_empty());
    assert!(!question.stem.contains("<"));
    let text = value.to_string();
    assert!(!text.contains("cookie"));
    assert!(!text.contains("token"));
    assert!(!text.contains("objectid"));
    assert!(!text.contains("http://") && !text.contains("https://"));
}

#[tokio::test]
async fn homework_questions_listening_type_19_with_valid_children_is_composite_and_asset_is_placeholder_only(
) {
    let env = Env::new("homework-questions-listening");
    let profile = env.create_profile("13800001010", true, 1_760_000_000);
    env.push_ok(&one_course());
    env.push_ok(COURSE_PAGE);
    env.push_ok(WORK_LIST);
    env.push_ok(LISTENING);

    let value = invoke(
        &env,
        Some(profile.id),
        InvocationSource::Local,
        "homework.questions",
        json!({"course": "数据结构", "n": 1}),
    )
    .await
    .unwrap();
    let set: QuestionSet = serde_json::from_value(value.clone()).unwrap();
    let parent = set
        .questions
        .iter()
        .find(|question| question.qid == "99")
        .expect("应有听力组合题 qid 99");
    assert_eq!(parent.raw_answer_type, 19);
    assert!(!parent.is_unsupported());
    assert!(matches!(parent.response, QuestionResponse::Composite {}));
    assert_eq!(parent.children.len(), 2);
    assert_eq!(
        parent.children[0].qid,
        "11111111-1111-4111-8111-111111111111"
    );
    assert_eq!(parent.children[0].raw_answer_type, 0);
    let QuestionResponse::Choice { options } = &parent.children[0].response else {
        panic!("子题 0 应归一为 choice");
    };
    let keys: Vec<&str> = options.iter().map(|option| option.key.as_str()).collect();
    let labels: Vec<&str> = options.iter().map(|option| option.label.as_str()).collect();
    assert_eq!(keys, ["A", "B"]);
    assert_eq!(labels, ["A", "B"]);
    assert!(parent.children[0].stem.contains("First & question?"));
    assert_eq!(
        parent.children[1].qid,
        "22222222-2222-4222-8222-222222222222"
    );
    assert_eq!(parent.children[1].raw_answer_type, 1);
    let QuestionResponse::MultiChoice { options } = &parent.children[1].response else {
        panic!("子题 1 应归一为 multi_choice");
    };
    let keys: Vec<&str> = options.iter().map(|option| option.key.as_str()).collect();
    assert_eq!(keys, ["A", "B"]);
    assert!(parent.children[1].stem.contains("Second question?"));
    for leaked in ["alpha", "beta", "red", "blue"] {
        assert!(
            !parent.stem.contains(leaked),
            "父题题干不得泄漏子题选项：{leaked}"
        );
    }
    let audio: Vec<_> = parent
        .assets
        .iter()
        .filter(|asset| asset.role == AssetRole::Audio)
        .collect();
    assert_eq!(audio.len(), 1);
    assert_eq!(audio[0].qid, "99");
    let text = value.to_string();
    assert!(!text.contains("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"));
    assert!(!text.contains("sample.mp3"));
    assert!(!text.contains("objectid"));
    assert!(!text.contains("http://") && !text.contains("https://"));
    assert!(!text.contains("submitForm"));
    assert!(!text.contains("section"));
}

#[tokio::test]
async fn homework_questions_normalizes_enabled_types_and_marks_other_codes_unsupported() {
    let env = Env::new("homework-questions-types");
    let profile = env.create_profile("13800001016", true, 1_760_000_000);
    let page = r#"<!doctype html><html><body>
<form id="submitForm" action="/mooc-ans/work/addStudentWorkNewWeb">
<input type="hidden" id="answertype201" value="2" />
<input type="hidden" id="answertype202" value="3" />
<input type="hidden" id="answertype203" value="4" />
<input type="hidden" id="answertype204" value="6" />
<input type="hidden" id="answertype205" value="10" />
<h2 class="mark_title">合成题型</h2>
<div class="questionLi" id="question201" typeName="填空题">
<h3 class="mark_name">甲<input type="text" name="answerEditor2011" />乙<input type="text" name="answerEditor2012" />丙</h3>
</div>
<div class="questionLi" id="question202" typeName="判断题">
<h3 class="mark_name">地球是圆的</h3>
<div class="answerBg"><span data="true" class="num_option">A</span><div class="answer_p"><p>正确</p></div></div>
<div class="answerBg"><span data="false" class="num_option">B</span><div class="answer_p"><p>错误</p></div></div>
</div>
<div class="questionLi" id="question203" typeName="简答题">
<h3 class="mark_name"><p>简述题意</p></h3>
</div>
<div class="questionLi" id="question204" typeName="论述题">
<h3 class="mark_name"><p>论述题题干</p></h3>
</div>
<div class="questionLi" id="question205" typeName="其它题">
<h3 class="mark_name"><p>其它题型</p></h3>
</div>
<div class="questionLi" id="question206" typeName="单选题">
<h3 class="mark_name"><p>缺隐藏题型</p></h3>
<div class="answerBg"><span data="B" class="num_option">A</span><div class="answer_p"><p>x</p></div></div>
</div>
</form></body></html>"#;
    env.push_ok(&one_course());
    env.push_ok(COURSE_PAGE);
    env.push_ok(WORK_LIST);
    env.push_ok(page);

    let value = invoke(
        &env,
        Some(profile.id),
        InvocationSource::Local,
        "homework.questions",
        json!({"course": "数据结构", "index": 1}),
    )
    .await
    .unwrap();
    let set: QuestionSet = serde_json::from_value(value.clone()).unwrap();
    assert_eq!(set.questions.len(), 6);
    let by_qid = |qid: &str| {
        set.questions
            .iter()
            .find(|question| question.qid == qid)
            .unwrap_or_else(|| panic!("缺少题目 {qid}"))
    };

    let fill = by_qid("201");
    assert_eq!(fill.raw_answer_type, 2);
    let QuestionResponse::FillBlank { blanks } = &fill.response else {
        panic!("填空题应归一为 fill_blank");
    };
    assert_eq!(
        blanks.iter().map(|slot| slot.index).collect::<Vec<_>>(),
        vec![1, 2]
    );
    assert!(fill.stem.contains("【1】") && fill.stem.contains("【2】"));

    let judge = by_qid("202");
    assert_eq!(judge.raw_answer_type, 3);
    assert!(matches!(judge.response, QuestionResponse::Judge {}));

    let short = by_qid("203");
    assert_eq!(short.raw_answer_type, 4);
    assert!(matches!(
        short.response,
        QuestionResponse::Text {
            mode: xxt_core::contract::v2::TextMode::Short
        }
    ));

    let essay = by_qid("204");
    assert_eq!(essay.raw_answer_type, 6);
    assert!(essay.is_unsupported());
    assert!(matches!(
        essay.response,
        QuestionResponse::Unsupported {
            candidate: Some(xxt_core::contract::v2::UnsupportedCandidate::TextLong),
            ..
        }
    ));

    let multi_blank = by_qid("205");
    assert_eq!(multi_blank.raw_answer_type, 10);
    assert!(matches!(
        multi_blank.response,
        QuestionResponse::Unsupported {
            candidate: Some(xxt_core::contract::v2::UnsupportedCandidate::FillBlank),
            ..
        }
    ));

    let missing = by_qid("206");
    assert_eq!(
        missing.raw_answer_type,
        xxt_core::contract::v2::RAW_ANSWER_TYPE_MISSING
    );
    assert!(missing.is_unsupported());
    assert!(matches!(
        missing.response,
        QuestionResponse::Unsupported {
            candidate: None,
            ..
        }
    ));

    let text = value.to_string();
    assert!(!text.contains("<p>") && !text.contains("<input"));
    assert!(!text.contains("answerEditor"));
    assert!(!text.contains("submitForm"));
}

#[tokio::test]
async fn homework_files_materializes_attachment_from_objectid_and_reuses_cas() {
    let env = Env::new("homework-files");
    let profile = env.create_profile("13800001011", true, 1_760_000_000);
    let pdf = b"%PDF-1.7\nlibrary-pack-attachment-fixture\n".to_vec();
    let expected_sha = sha256_hex(&pdf);
    let dowork = r#"<!doctype html><html><body>
<form id="submitForm" action="/mooc-ans/work/addStudentWorkNewWeb">
<input type="hidden" id="answertype501" value="4" />
<h2 class="mark_title">附件题</h2>
<div class="questionLi" id="question501" typeName="简答题">
<h3 class="mark_name"><p>请查看附件 [asset:a1]</p></h3>
<iframe class="attach-iframe" src="/ananas/common-modules/attachment/insertCloud.html" objectid="cccccccccccccccccccccccccccccccc" filename="report.pdf"></iframe>
</div>
</form></body></html>"#;

    let push_script = |env: &Env, with_course_page: bool| {
        env.push_ok(&one_course());
        if with_course_page {
            env.push_ok(COURSE_PAGE);
        }
        env.push_ok(WORK_LIST);
        env.push_ok(dowork);
        env.push_ok(r#"{"http":"https://pan-yz.chaoxingcdn.com/media/report.pdf?sig=secret"}"#);
        env.push_binary(pdf.clone(), Some("attachment; filename=\"report.pdf\""));
    };

    push_script(&env, true);
    let value = invoke(
        &env,
        Some(profile.id),
        InvocationSource::Local,
        "homework.files",
        json!({"course": "数据结构", "index": 1}),
    )
    .await
    .unwrap();
    let manifest: AssetManifest = serde_json::from_value(value.clone()).unwrap();
    assert_eq!(
        xxt_core::contract::v2::AssetManifestVersion::AS_STR,
        "xxt.asset-manifest/v1"
    );
    assert_eq!(manifest.stats.requested, 1);
    assert_eq!(manifest.stats.materialized, 1);
    let asset = &manifest.assets[0];
    assert_eq!(asset.qid.as_deref(), Some("501"));
    assert_eq!(asset.role, AssetRole::Attachment);
    assert_eq!(asset.status, AssetStatus::Materialized);
    assert_eq!(asset.sha256.as_deref(), Some(expected_sha.as_str()));
    assert_eq!(asset.mime.as_deref(), Some("application/pdf"));
    assert_eq!(asset.bytes, Some(pdf.len() as u64));
    assert_eq!(asset.filename.as_deref(), Some("report.pdf"));
    let path = PathBuf::from(asset.path.clone().unwrap());
    assert!(path.exists());
    assert_eq!(std::fs::read(&path).unwrap(), pdf);
    let text = value.to_string();
    assert!(!text.contains("cccccccccccccccccccccccccccccccc"));
    assert!(!text.contains("sig=secret"));
    assert!(!text.contains("chaoxingcdn"));
    assert!(!text.contains("http://") && !text.contains("https://"));

    push_script(&env, false);
    let second = invoke(
        &env,
        Some(profile.id),
        InvocationSource::Local,
        "homework.files",
        json!({"course": "数据结构", "index": 1}),
    )
    .await
    .unwrap();
    let reused: AssetManifest = serde_json::from_value(second).unwrap();
    assert_eq!(
        reused.assets[0].sha256.as_deref(),
        Some(expected_sha.as_str())
    );
    assert_eq!(reused.assets[0].bytes, Some(pdf.len() as u64));
}

#[tokio::test]
async fn homework_files_rejects_non_official_direct_url_without_fetching() {
    let env = Env::new("homework-files-whitelist");
    let profile = env.create_profile("13800001012", true, 1_760_000_000);
    env.push_ok(&one_course());
    env.push_ok(COURSE_PAGE);
    env.push_ok(WORK_LIST);
    env.push_ok(&dowork_with_direct_image("https://evil.example/img.png"));

    let value = invoke(
        &env,
        Some(profile.id),
        InvocationSource::Local,
        "homework.files",
        json!({"course": "数据结构", "index": 1}),
    )
    .await
    .unwrap();
    let manifest: AssetManifest = serde_json::from_value(value.clone()).unwrap();
    assert_eq!(manifest.assets[0].status, AssetStatus::Failed);
    assert_eq!(manifest.assets[0].role, AssetRole::StemImage);
    assert_eq!(manifest.stats.failed, 1);
    assert!(manifest.assets[0]
        .error
        .as_deref()
        .is_some_and(|e| e.contains("官方")));
    assert_eq!(env.replay.call_count(), 4);
    assert!(env
        .replay
        .calls()
        .iter()
        .all(|call| !call.url.contains("evil.example")));
    let text = value.to_string();
    assert!(!text.contains("https://evil.example/img.png"));
}

#[tokio::test]
async fn homework_files_detach_creates_reuses_checkpoint_and_executor_completes() {
    let env = Env::new("homework-files-detach");
    let profile = env.create_profile("13800001013", true, 1_760_000_000);
    let body = mp3_bytes();
    let expected_sha = sha256_hex(&body);

    let first = invoke(
        &env,
        Some(profile.id),
        InvocationSource::Local,
        "homework.files",
        json!({"course": "数据结构", "index": 1, "detach": true}),
    )
    .await
    .unwrap();
    let job: JobStatus = serde_json::from_value(first.clone()).unwrap();
    assert_eq!(
        xxt_core::contract::v2::JobStatusVersion::AS_STR,
        "xxt.job-status/v1"
    );
    assert_eq!(job.kind.as_str(), "materialize");
    assert_eq!(job.state, RunState::Running);
    assert!(job.result.is_none());
    assert!(job.events_cursor >= 0);
    assert_eq!(env.replay.call_count(), 0, "detach 不访问网络");

    let reused_value = invoke(
        &env,
        Some(profile.id),
        InvocationSource::Local,
        "homework.files",
        json!({"course": "数据结构", "index": 1, "detach": true}),
    )
    .await
    .unwrap();
    let reused: JobStatus = serde_json::from_value(reused_value).unwrap();
    assert_eq!(reused.run_id, job.run_id, "同业务输入复用活跃 run");
    assert_eq!(reused.state, RunState::Running);

    let checkpoint = {
        let config = Config::default();
        let mut store = env.open_store();
        let runs = Runs::new(&mut store, &config.notify);
        runs.read_checkpoint(&job.run_id).unwrap()
    };
    assert_eq!(checkpoint["version"], 1);
    assert_eq!(checkpoint["task"]["kind"], "homework_files");
    assert_eq!(checkpoint["task"]["course"], "数据结构");
    assert_eq!(checkpoint["task"]["index"], 1);
    let checkpoint_text = checkpoint.to_string();
    assert!(!checkpoint_text.contains("objectid"));
    assert!(!checkpoint_text.contains("answer"));
    assert!(!checkpoint_text.contains("http"));

    env.push_ok(&one_course());
    env.push_ok(COURSE_PAGE);
    env.push_ok(WORK_LIST);
    env.push_ok(&dowork_with_audio());
    env.push_ok(r#"{"http":"https://pan-yz.chaoxingcdn.com/media/sample.mp3"}"#);
    env.push_binary(body.clone(), None);

    let mut ctx = env.context(1_760_000_000);
    let done = run_materialize(&mut ctx, profile.id, &job.run_id, "worker-test")
        .await
        .unwrap();
    assert_eq!(done.state, RunState::Done);
    let result = done.result.clone().expect("done 应带 asset-manifest");
    let manifest: AssetManifest = serde_json::from_value(result).unwrap();
    assert_eq!(
        xxt_core::contract::v2::AssetManifestVersion::AS_STR,
        "xxt.asset-manifest/v1"
    );
    assert_eq!(manifest.stats.materialized, 1);
    assert_eq!(manifest.assets[0].role, AssetRole::Audio);
    assert_eq!(
        manifest.assets[0].sha256.as_deref(),
        Some(expected_sha.as_str())
    );
    assert_eq!(manifest.assets[0].mime.as_deref(), Some("audio/mpeg"));
    assert_eq!(manifest.assets[0].qid.as_deref(), Some("501"));
    let manifest_path = PathBuf::from(manifest.assets[0].path.clone().unwrap());
    assert!(manifest_path.exists());

    let again = {
        let mut ctx = env.context(1_760_000_100);
        run_materialize(&mut ctx, profile.id, &job.run_id, "worker-test-2")
            .await
            .unwrap()
    };
    assert_eq!(again.state, RunState::Done);
    assert_eq!(again.result, done.result);
    assert_eq!(env.replay.call_count(), 6, "已完成 run 再次执行不重复请求");
}

#[tokio::test]
async fn run_materialize_rate_limit_waits_then_resumes_from_checkpoint() {
    let env = Env::new("materialize-wait");
    let profile = env.create_profile("13800001014", true, 1_760_000_000);
    env.push_ok(&one_course());
    env.push_ok(&audio_datalist());
    env.push(err(xxt::proto::ProtoError::Risk {
        endpoint: "mooc2-ans/coursedata/stu-datalist".to_string(),
        until: Some(1_760_000_060_000),
    }));

    let task = MaterializeTask::CourseDownload {
        course: "数据结构".to_string(),
        clazzid: None,
        material: Some(3394101),
    };
    let mut ctx = env.context(1_760_000_000);
    let job = packs::library::create_materialize_run(&mut ctx, profile.id, task.clone())
        .await
        .unwrap();
    assert_eq!(job.state, RunState::Running);

    let mut ctx = env.context(1_760_000_000);
    let waiting = run_materialize(&mut ctx, profile.id, &job.run_id, "worker-wait")
        .await
        .unwrap();
    assert_eq!(waiting.state, RunState::Waiting);
    assert_eq!(
        waiting.waiting_reason,
        Some(xxt_core::contract::v2::manifest::PauseKind::Rate)
    );
    assert!(waiting.not_before.is_some_and(|at| at >= 1_760_000_001));
    assert!(waiting.result.is_none());

    let before_due = {
        let mut ctx = env.context(1_760_000_000);
        run_materialize(&mut ctx, profile.id, &job.run_id, "worker-wait")
            .await
            .unwrap()
    };
    assert_eq!(before_due.state, RunState::Waiting);

    env.push_ok(&one_course());
    env.push_ok(&audio_datalist());
    env.push_redirect("https://pan-yz.chaoxingcdn.com/media/retry.mp3");
    env.push_binary(mp3_bytes(), None);
    let mut ctx = env.context(1_760_000_070);
    let resumed = run_materialize(&mut ctx, profile.id, &job.run_id, "worker-resume")
        .await
        .unwrap();
    assert_eq!(resumed.state, RunState::Done);
    let manifest: AssetManifest = serde_json::from_value(resumed.result.unwrap()).unwrap();
    assert_eq!(manifest.stats.materialized, 1);
    assert_eq!(manifest.assets[0].mime.as_deref(), Some("audio/mpeg"));
}

#[tokio::test]
async fn errors_are_stable_and_safe() {
    let env = Env::new("errors");
    let profile = env.create_profile("13800001111", true, 1_760_000_000);

    let no_profile = invoke(
        &env,
        None,
        InvocationSource::Local,
        "course.list",
        json!({}),
    )
    .await
    .unwrap_err();
    assert_eq!(
        no_profile.code(),
        xxt::kernel::error::ErrorCode::ProfileRequired
    );

    let no_login = env.create_profile("13800001112", false, 1_760_000_000);
    let unauth = invoke(
        &env,
        Some(no_login.id),
        InvocationSource::Local,
        "course.list",
        json!({}),
    )
    .await
    .unwrap_err();
    assert_eq!(unauth.code(), xxt::kernel::error::ErrorCode::Auth);

    env.push(err(xxt::proto::ProtoError::Risk {
        endpoint: "mooc2-ans/courselistdata".to_string(),
        until: None,
    }));
    let risk = invoke(
        &env,
        Some(profile.id),
        InvocationSource::Local,
        "course.list",
        json!({}),
    )
    .await
    .unwrap_err();
    assert_eq!(risk.code(), xxt::kernel::error::ErrorCode::RiskControl);
    assert!(risk.message().contains("风控") || risk.message().contains("退避"));

    env.push_ok(&one_course());
    env.push_ok(COURSE_PAGE);
    env.push_ok(CHAPTERS_DRIFT);
    let drift = invoke(
        &env,
        Some(profile.id),
        InvocationSource::Local,
        "course.show",
        json!({"course": "数据结构"}),
    )
    .await
    .unwrap_err();
    assert_eq!(drift.code(), xxt::kernel::error::ErrorCode::ParseDrift);

    env.push_ok(&one_course());
    env.push_ok(WORK_LIST_DRIFT);
    let list_drift = invoke(
        &env,
        Some(profile.id),
        InvocationSource::Local,
        "homework.list",
        json!({"course": "数据结构"}),
    )
    .await
    .unwrap_err();
    assert_eq!(list_drift.code(), xxt::kernel::error::ErrorCode::ParseDrift);

    env.push_ok(&one_course());
    env.push_ok(WORK_LIST);
    env.push_ok("<html><body>not a dowork page</body></html>");
    let question_drift = invoke(
        &env,
        Some(profile.id),
        InvocationSource::Local,
        "homework.questions",
        json!({"course": "数据结构", "index": 1}),
    )
    .await
    .unwrap_err();
    assert_eq!(
        question_drift.code(),
        xxt::kernel::error::ErrorCode::ParseDrift
    );
    let serialized = serde_json::to_string(&question_drift.envelope()).unwrap();
    assert!(!serialized.contains("token-library"));
    assert!(!serialized.contains("13800001111"));
}

#[tokio::test]
async fn pagination_rejects_invalid_limit_and_cursor() {
    let env = Env::new("pagination-errors");
    let profile = env.create_profile("13800001113", true, 1_760_000_000);
    env.push_ok(SCHEDULE);
    env.push_ok(&one_course());
    let too_many = invoke(
        &env,
        Some(profile.id),
        InvocationSource::Local,
        "course.list",
        json!({"limit": 51}),
    )
    .await
    .unwrap_err();
    assert_eq!(too_many.code(), xxt::kernel::error::ErrorCode::InvalidArgs);

    env.push_ok(SCHEDULE);
    env.push_ok(&one_course());
    let bad_cursor = invoke(
        &env,
        Some(profile.id),
        InvocationSource::Local,
        "course.list",
        json!({"cursor": "not-a-cursor"}),
    )
    .await
    .unwrap_err();
    assert_eq!(
        bad_cursor.code(),
        xxt::kernel::error::ErrorCode::InvalidArgs
    );
}

#[tokio::test]
async fn course_show_and_homework_questions_drift_errors_are_parse_drift() {
    let env = Env::new("drift-questions");
    let profile = env.create_profile("13800001114", true, 1_760_000_000);
    env.push_ok(&one_course());
    env.push_ok(COURSE_PAGE);
    env.push_ok(WORK_LIST);
    env.push_ok("<html><body>not a dowork page</body></html>");
    let question_drift = invoke(
        &env,
        Some(profile.id),
        InvocationSource::Local,
        "homework.questions",
        json!({"course": "数据结构", "index": 1}),
    )
    .await
    .unwrap_err();
    assert_eq!(
        question_drift.code(),
        xxt::kernel::error::ErrorCode::ParseDrift
    );
}

#[tokio::test]
async fn homework_files_sync_empty_assets_returns_empty_manifest() {
    let env = Env::new("homework-files-empty");
    let profile = env.create_profile("13800001115", true, 1_760_000_000);
    env.push_ok(&one_course());
    env.push_ok(COURSE_PAGE);
    env.push_ok(WORK_LIST);
    env.push_ok(
        &dowork_with_direct_image("https://mooc1.chaoxing.com/fake.png").replace(
            "<img src=\"https://mooc1.chaoxing.com/fake.png\" alt=\"figure\" />",
            "",
        ),
    );

    let value = invoke(
        &env,
        Some(profile.id),
        InvocationSource::Local,
        "homework.files",
        json!({"course": "数据结构", "index": 1}),
    )
    .await
    .unwrap();
    let manifest: AssetManifest = serde_json::from_value(value).unwrap();
    assert_eq!(manifest.stats.requested, 0);
    assert!(manifest.assets.is_empty());
    assert_eq!(manifest.stats.bytes, 0);
}

#[tokio::test]
async fn materialize_output_untagged_shape_parses_both_variants() {
    let job = json!({
        "schema_version": "xxt.job-status/v1",
        "run_id": "run_abc",
        "kind": "materialize",
        "state": "running",
        "progress": {"bytes": 42},
        "attempts": 0,
        "events_cursor": 0,
        "created_at": 1,
        "updated_at": 1
    });
    let parsed: MaterializeOutput = serde_json::from_value(job).unwrap();
    assert!(matches!(parsed, MaterializeOutput::Job(_)));
}

#[tokio::test]
async fn course_materials_dedupes_nested_li_and_dt_and_cursor_continues() {
    let env = Env::new("course-materials-dedupe");
    let profile = env.create_profile("13800001116", true, 1_760_000_000);
    let html = r#"<html><body><dl class="datalist">
        <li class="dataBody_file" onclick="toOpen('alpha','afolder',101,'','','',1,2,'clz','enc-101','','0','')"></li>
        <dt onclick="toOpen('alpha','afolder',101,'','','',1,2,'clz','enc-101','','0','',1)">alpha</dt>
        <li class="dataBody_file" onclick="toOpen('beta.pdf','pdf',102,'','','',1,2,'clz','enc-102','','0','')"></li>
        <dt onclick="toOpen('beta.pdf','pdf',102,'','','',1,2,'clz','enc-102','','0','',1)">beta.pdf</dt>
        <dt onclick="toOpen('gamma.pdf','pdf',103,'','','',1,2,'clz','enc-103','','0','')">gamma.pdf</dt>
    </dl></body></html>"#;

    env.push_ok(&one_course());
    env.push_ok(html);
    let first = invoke(
        &env,
        Some(profile.id),
        InvocationSource::Local,
        "course.materials",
        json!({"course": "数据结构", "limit": 2}),
    )
    .await
    .unwrap();
    let first_list: MaterialList = serde_json::from_value(first).unwrap();
    let first_ids: Vec<i64> = first_list.items.iter().map(|item| item.data_id).collect();
    assert_eq!(
        first_ids,
        vec![101, 102],
        "嵌套 li/dt 的同一 data_id 只出现一次"
    );
    let cursor = first_list.next_cursor.expect("还有下一页");

    env.push_ok(&one_course());
    env.push_ok(html);
    let second = invoke(
        &env,
        Some(profile.id),
        InvocationSource::Local,
        "course.materials",
        json!({"course": "数据结构", "limit": 2, "cursor": cursor}),
    )
    .await
    .unwrap();
    let second_list: MaterialList = serde_json::from_value(second).unwrap();
    let second_ids: Vec<i64> = second_list.items.iter().map(|item| item.data_id).collect();
    assert_eq!(second_ids, vec![103], "游标从未去重的页偏移续页");
    assert!(second_list.next_cursor.is_none());
}

#[tokio::test]
async fn homework_show_follows_task_redirect_before_parsing_meta() {
    let env = Env::new("homework-show-redirect");
    let profile = env.create_profile("13800001117", true, 1_760_000_000);
    env.push_ok(&one_course());
    env.push_ok(COURSE_PAGE);
    env.push_ok(WORK_LIST);
    env.push_redirect("https://mooc1.chaoxing.com/mooc-ans/mooc2/work/dowork?workId=202");
    env.push_ok(META_HTML);

    let value = invoke(
        &env,
        Some(profile.id),
        InvocationSource::Local,
        "homework.show",
        json!({"course": "数据结构", "n": 2}),
    )
    .await
    .unwrap();
    let detail: HomeworkDetail = serde_json::from_value(value).unwrap();
    assert_eq!(detail.title.as_deref(), Some("大作业"));
    assert_eq!(detail.question_count, Some(1));
    assert_eq!(detail.full_score, Some(100));
    assert!(detail
        .deadline
        .as_deref()
        .is_some_and(|d| d.contains("11-24")));
}

#[tokio::test]
async fn homework_show_ignores_question_text_score_and_falls_back_to_list_title() {
    let env = Env::new("homework-show-fallback");
    let profile = env.create_profile("13800001118", true, 1_760_000_000);
    env.push_ok(&one_course());
    env.push_ok(COURSE_PAGE);
    env.push_ok(WORK_LIST);
    env.push_ok(
        r#"<html><body><h2 class="mark_title">单选题</h2>
        <span>题量: 100</span><span>满分: 100</span>
        <p>学生成绩必须在0-100分之间，这属于（ ）。</p></body></html>"#,
    );

    let value = invoke(
        &env,
        Some(profile.id),
        InvocationSource::Local,
        "homework.show",
        json!({"course": "数据结构", "n": 2}),
    )
    .await
    .unwrap();
    let detail: HomeworkDetail = serde_json::from_value(value).unwrap();
    assert_eq!(detail.title.as_deref(), Some("第二章 导数与微分 作业"));
    assert_eq!(detail.question_count, Some(100));
    assert_eq!(detail.full_score, Some(100));
    assert_eq!(detail.score, None);
}

#[tokio::test]
async fn homework_questions_and_files_treat_view_page_as_read_only() {
    let env = Env::new("homework-view-read-only");
    let profile = env.create_profile("13800001119", true, 1_760_000_000);
    let view_url = "https://mooc1.chaoxing.com/mooc-ans/mooc2/work/view?workId=202";
    let view_page = r#"<html><body><h2 class="mark_title">第四章小测</h2>
        <span>题量: 10</span><span>满分: 100</span></body></html>"#;

    env.push_ok(&one_course());
    env.push_ok(COURSE_PAGE);
    env.push_ok(WORK_LIST);
    env.push_redirect(view_url);
    env.push_ok(view_page);
    let value = invoke(
        &env,
        Some(profile.id),
        InvocationSource::Local,
        "homework.questions",
        json!({"course": "数据结构", "index": 2}),
    )
    .await
    .unwrap();
    let set: QuestionSet = serde_json::from_value(value).unwrap();
    assert!(set.questions.is_empty(), "只读查看页没有作答题目");

    env.push_ok(&one_course());
    env.push_ok(WORK_LIST);
    env.push_redirect(view_url);
    env.push_ok(view_page);
    let value = invoke(
        &env,
        Some(profile.id),
        InvocationSource::Local,
        "homework.files",
        json!({"course": "数据结构", "index": 2}),
    )
    .await
    .unwrap();
    let manifest: AssetManifest = serde_json::from_value(value).unwrap();
    assert_eq!(manifest.stats.requested, 0);
    assert!(manifest.assets.is_empty());
}

#[tokio::test]
async fn homework_result_returns_graded_result_and_follows_redirect() {
    let env = Env::new("homework-result-graded");
    let profile = env.create_profile("13800001120", true, 1_760_000_000);
    env.push_ok(&one_course());
    env.push_ok(COURSE_PAGE);
    env.push_ok(WORK_LIST);
    env.push_redirect("https://mooc1.chaoxing.com/mooc-ans/mooc2/work/task?workId=203&enc=w-203");
    env.push_ok(RESULT_HTML);

    let value = invoke(
        &env,
        Some(profile.id),
        InvocationSource::Local,
        "homework.result",
        json!({"course": "数据结构", "n": 3}),
    )
    .await
    .unwrap();
    let result: HomeworkResult = serde_json::from_value(value.clone()).unwrap();
    assert_eq!(HomeworkResultVersion::AS_STR, "xxt.homework-result/v1");
    assert_eq!(result.course, "数据结构");
    assert_eq!(result.index, 3);
    assert_eq!(result.status, "已完成");
    assert_eq!(result.title, "Unit 6 期末复习（线上打卡6+加分）结束篇");
    assert_eq!(result.declared_count, Some(23));
    assert_eq!(result.full_score.as_deref(), Some("100"));
    assert_eq!(result.score.as_deref(), Some("65.1"));
    assert_eq!(result.sections.len(), 1);
    assert_eq!(result.sections[0].title, "一. 单选题（共23题，100分）");
    assert_eq!(result.sections[0].count, Some(23));
    assert_eq!(result.sections[0].full_score.as_deref(), Some("100"));
    assert_eq!(result.questions.len(), 23);
    let first = &result.questions[0];
    assert_eq!(first.number, 1);
    assert_eq!(first.qid, "406563186");
    assert_eq!(first.kind, "单选题");
    assert!(!first.stem.is_empty());
    assert_eq!(first.options.len(), 4);
    assert_eq!(first.options[0].key, "A");
    assert_eq!(first.options[0].label, "A");
    assert!(!first.options[0].text.is_empty());
    assert_eq!(first.my_answer.as_deref(), Some("C"));
    assert_eq!(first.correct_answer.as_deref(), Some("C"));
    assert_eq!(first.score.as_deref(), Some("4.3"));
    let wrong = &result.questions[4];
    assert_eq!(wrong.my_answer.as_deref(), Some("B"));
    assert_eq!(wrong.correct_answer.as_deref(), Some("A"));
    assert_eq!(wrong.score.as_deref(), Some("0"));

    let text = value.to_string();
    for forbidden in [
        "uid-library",
        "token-library",
        "13800001120",
        "https://",
        "enc=w-203",
    ] {
        assert!(!text.contains(forbidden), "结果泄露了 {forbidden}：{text}");
    }
    for field in ["url", "cookie", "token", "phone", "uid", "fid", "enc"] {
        assert!(value.get(field).is_none(), "结果不应包含 {field} 字段");
    }
    let mut with_extra = value;
    with_extra.as_object_mut().unwrap().insert(
        "url".to_string(),
        json!("https://mooc1.chaoxing.com/secret"),
    );
    assert!(
        serde_json::from_value::<HomeworkResult>(with_extra).is_err(),
        "契约必须拒绝未知字段"
    );
}

#[tokio::test]
async fn homework_result_rejects_unsubmitted_and_ungraded_work() {
    let env = Env::new("homework-result-pending");
    let profile = env.create_profile("13800001121", true, 1_760_000_000);

    env.push_ok(&one_course());
    env.push_ok(COURSE_PAGE);
    env.push_ok(WORK_LIST);
    let unsubmitted = invoke(
        &env,
        Some(profile.id),
        InvocationSource::Local,
        "homework.result",
        json!({"course": "数据结构", "index": 2}),
    )
    .await
    .unwrap_err();
    assert_eq!(unsubmitted.code(), ErrorCode::Conflict);
    assert!(
        unsubmitted.message().contains("尚未提交"),
        "{}",
        unsubmitted.message()
    );
    assert_eq!(env.replay.call_count(), 3, "未交作业不得请求结果页");

    env.push_ok(&one_course());
    env.push_ok(WORK_LIST);
    env.push_ok(META_HTML);
    let ungraded = invoke(
        &env,
        Some(profile.id),
        InvocationSource::Local,
        "homework.result",
        json!({"course": "数据结构", "index": 1}),
    )
    .await
    .unwrap_err();
    assert_eq!(
        ungraded.code(),
        ErrorCode::Conflict,
        "{}",
        ungraded.message()
    );
    assert!(
        ungraded.message().contains("尚未批阅"),
        "{}",
        ungraded.message()
    );
}

/// 待批阅（`evalview`）与只读题目页（`biz2`）即使有 mark_title 和 questionLi，
/// 也不能当成功结果输出 0 分、空答案。
#[tokio::test]
async fn homework_result_rejects_pending_and_readonly_pages_as_conflict() {
    let env = Env::new("homework-result-ungraded");
    let profile = env.create_profile("13800001126", true, 1_760_000_000);
    for (i, (tag, body)) in [
        ("evalview", EVALVIEW_PENDING),
        ("biz2", BIZ2_HTML),
        ("pending-stu-answer", PENDING_STU_ANSWER_HTML),
    ]
    .into_iter()
    .enumerate()
    {
        env.push_ok(&one_course());
        if i == 0 {
            env.push_ok(COURSE_PAGE);
        }
        env.push_ok(WORK_LIST);
        env.push_redirect(
            "https://mooc1.chaoxing.com/mooc-ans/mooc2/work/task?workId=203&enc=w-203",
        );
        env.push_ok(body);
        let error = invoke(
            &env,
            Some(profile.id),
            InvocationSource::Local,
            "homework.result",
            json!({"course": "数据结构", "index": 3}),
        )
        .await
        .unwrap_err();
        assert_eq!(
            error.code(),
            ErrorCode::Conflict,
            "{tag}: {}",
            error.message()
        );
        assert!(
            error.message().contains("尚未批阅"),
            "{tag}: {}",
            error.message()
        );
    }
}

/// db1 的分区满分 87.5/12.5 不能截成 87/12；hp1 的多空答案按换行保留每一空。
#[tokio::test]
async fn homework_result_keeps_decimal_scores_and_multi_blank_answers() {
    let env = Env::new("homework-result-decimal");
    let profile = env.create_profile("13800001127", true, 1_760_000_000);

    env.push_ok(&one_course());
    env.push_ok(COURSE_PAGE);
    env.push_ok(WORK_LIST);
    env.push_redirect("https://mooc1.chaoxing.com/mooc-ans/mooc2/work/task?workId=203&enc=w-203");
    env.push_ok(DB1_HTML);
    let value = invoke(
        &env,
        Some(profile.id),
        InvocationSource::Local,
        "homework.result",
        json!({"course": "数据结构", "index": 3}),
    )
    .await
    .unwrap();
    let result: HomeworkResult = serde_json::from_value(value).unwrap();
    assert_eq!(result.sections.len(), 2);
    assert_eq!(result.sections[0].full_score.as_deref(), Some("87.5"));
    assert_eq!(result.sections[1].full_score.as_deref(), Some("12.5"));

    env.push_ok(&one_course());
    env.push_ok(WORK_LIST);
    env.push_redirect("https://mooc1.chaoxing.com/mooc-ans/mooc2/work/task?workId=203&enc=w-203");
    env.push_ok(HP1_HTML);
    let value = invoke(
        &env,
        Some(profile.id),
        InvocationSource::Local,
        "homework.result",
        json!({"course": "数据结构", "index": 3}),
    )
    .await
    .unwrap();
    let result: HomeworkResult = serde_json::from_value(value).unwrap();
    let first = result
        .questions
        .iter()
        .find(|question| question.qid == "405242412")
        .expect("应有填空题 405242412");
    assert_eq!(
        first.my_answer.as_deref(),
        Some("(1) implements\n(2) ActionEvent\n(3) extendsFrame\n(4) quit\n(5) newMonitor()")
    );
    assert_eq!(
        first.correct_answer.as_deref(),
        Some("(1) implements\n(2) ActionEvent\n(3) extends Frame\n(4) quit\n(5) new Monitor()")
    );
    assert!(
        first.stem.contains("import java.awt.event.*;"),
        "{}",
        first.stem
    );
}

#[tokio::test]
async fn homework_result_treats_old_view_page_as_conflict_not_drift() {
    let env = Env::new("homework-result-view");
    let profile = env.create_profile("13800001122", true, 1_760_000_000);
    let view_url = "https://mooc1.chaoxing.com/mooc-ans/mooc2/work/view?workId=203";
    let view_page = r#"<html><body><h2 class="mark_title">第三章 不定积分 作业</h2>
        <div class="infoHead"><span>题量: 10</span><span>满分: 100</span></div></body></html>"#;
    env.push_ok(&one_course());
    env.push_ok(COURSE_PAGE);
    env.push_ok(WORK_LIST);
    env.push_redirect(view_url);
    env.push_ok(view_page);

    let error = invoke(
        &env,
        Some(profile.id),
        InvocationSource::Local,
        "homework.result",
        json!({"course": "数据结构", "index": 3}),
    )
    .await
    .unwrap_err();
    assert_eq!(error.code(), ErrorCode::Conflict);
    assert!(error.message().contains("尚未批阅"), "{}", error.message());
}

#[tokio::test]
async fn homework_result_reports_parse_drift_on_broken_result_page() {
    let env = Env::new("homework-result-drift");
    let profile = env.create_profile("13800001123", true, 1_760_000_000);

    env.push_ok(&one_course());
    env.push_ok(COURSE_PAGE);
    env.push_ok(WORK_LIST);
    env.push_ok(
        r#"<html><body><h2 class="mark_title">Unit 6 期末复习</h2>
        <div class="infoHead"><span>题量: 23</span><span>满分: 100</span></div>
        <div class="resultNum">智能分析 65.1 分</div></body></html>"#,
    );
    let drift = invoke(
        &env,
        Some(profile.id),
        InvocationSource::Local,
        "homework.result",
        json!({"course": "数据结构", "index": 3}),
    )
    .await
    .unwrap_err();
    assert_eq!(drift.code(), ErrorCode::ParseDrift);
    assert_eq!(
        drift.details(),
        Some(&json!({"endpoint": "mooc-ans/work/task"}))
    );

    env.push_ok(&one_course());
    env.push_ok(WORK_LIST);
    env.push_ok(
        r#"<html><body><h2 class="mark_title">Unit 6 期末复习</h2>
        <div class="infoHead"><span>题量: 1</span><span>满分: 100</span></div>
        <div class="questionLi" id="question1"></div></body></html>"#,
    );
    let broken_question = invoke(
        &env,
        Some(profile.id),
        InvocationSource::Local,
        "homework.result",
        json!({"course": "数据结构", "index": 3}),
    )
    .await
    .unwrap_err();
    assert_eq!(
        broken_question.code(),
        ErrorCode::ParseDrift,
        "{}",
        broken_question.message()
    );

    env.push_ok(&one_course());
    env.push_ok(WORK_LIST);
    env.push_ok("");
    let empty = invoke(
        &env,
        Some(profile.id),
        InvocationSource::Local,
        "homework.result",
        json!({"course": "数据结构", "index": 3}),
    )
    .await
    .unwrap_err();
    assert_eq!(empty.code(), ErrorCode::ParseDrift);

    env.push_ok(&one_course());
    env.push_ok(WORK_LIST);
    env.push_ok(
        r#"<html><body><div class="infoHead"><span>题量: 1</span><span>满分: 100</span></div>
        <div class="questionLi" id="question1"><h3 class="mark_name">no title</h3></div></body></html>"#,
    );
    let missing_title = invoke(
        &env,
        Some(profile.id),
        InvocationSource::Local,
        "homework.result",
        json!({"course": "数据结构", "index": 3}),
    )
    .await
    .unwrap_err();
    assert_eq!(missing_title.code(), ErrorCode::ParseDrift);
}

#[tokio::test]
async fn homework_result_treats_answering_page_redirect_as_unavailable() {
    let env = Env::new("homework-result-dowork");
    let profile = env.create_profile("13800001125", true, 1_760_000_000);
    env.push_ok(&one_course());
    env.push_ok(COURSE_PAGE);
    env.push_ok(WORK_LIST);
    env.push_redirect("https://mooc1.chaoxing.com/mooc-ans/mooc2/work/dowork?workId=203");
    env.push_ok(FINAL_QUIZ);

    let error = invoke(
        &env,
        Some(profile.id),
        InvocationSource::Local,
        "homework.result",
        json!({"course": "数据结构", "index": 3}),
    )
    .await
    .unwrap_err();
    assert_eq!(error.code(), ErrorCode::Conflict);
    assert!(
        error.message().contains("不提供批阅结果"),
        "{}",
        error.message()
    );
}

#[tokio::test]
async fn homework_result_validates_profile_and_index() {
    let env = Env::new("homework-result-args");
    let profile = env.create_profile("13800001124", true, 1_760_000_000);

    let no_profile = invoke(
        &env,
        None,
        InvocationSource::Local,
        "homework.result",
        json!({"course": "数据结构", "n": 1}),
    )
    .await
    .unwrap_err();
    assert_eq!(no_profile.code(), ErrorCode::ProfileRequired);

    for (args, message) in [
        (json!({"course": "数据结构"}), "缺少作业序号 index"),
        (json!({"course": "数据结构", "n": 0}), "作业序号从 1 开始"),
        (
            json!({"course": "数据结构", "index": 1, "n": 2}),
            "index 与 n 不一致",
        ),
    ] {
        let error = invoke(
            &env,
            Some(profile.id),
            InvocationSource::Local,
            "homework.result",
            args,
        )
        .await
        .unwrap_err();
        assert_eq!(error.code(), ErrorCode::InvalidArgs);
        assert!(error.message().contains(message), "{}", error.message());
    }
}
