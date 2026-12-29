//! 任务卡全量翻页的离线回归：用 `ReplayTransport` / 可控传输验证
//! 0..=6 全量请求、空页与占位页不提前停、去重/上限/心跳/取消语义。

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::process;
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, AtomicUsize, Ordering};
use std::time::Duration;

use xxt::chaoxing::{AuthorizedTransport, Platform, ReplayReply, ReplayTransport, encode_cookies};
use xxt::kernel::command::BoxFuture;
use xxt::kernel::error::{ErrorCode, KernelError};
use xxt::kernel::gate::{AuthorizedRequest, Budget, Gate};
use xxt::kernel::secrets::Secrets;
use xxt::kernel::store::{NewProfile, Store};
use xxt::proto::model::{CardAttachment, Course};
use xxt::proto::parse::cards::parse_knowledge_cards;
use xxt::proto::session::CookieJar;
use xxt::proto::transport::{Request, Response};

// 宏花括号内保留紧凑手写排版，避免 rustfmt 拆散 fixture 与表格。
macro_rules! compact { ($($t:tt)*) => { $($t)* }; }
macro_rules! p { ($($t:tt)*) => { assert_pages($($t)*).await }; }
static NEXT_CASE: AtomicU32 = AtomicU32::new(0);

struct CaseDir(PathBuf);

impl Drop for CaseDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

struct Env {
    db_path: PathBuf,
    replay: Arc<ReplayTransport>,
    platform: Arc<Platform>,
    profile_id: i64,
    _dir: CaseDir,
}

compact! {
impl Env {
    fn new(tag: &str) -> Self {
        let replay = Arc::new(ReplayTransport::new(Vec::new()));
        Self::with_transport(tag, replay.clone(), replay)
    }
    fn with_transport(tag: &str, replay: Arc<ReplayTransport>, transport: Arc<dyn AuthorizedTransport>) -> Self {
        let dir = std::env::temp_dir().join(format!(
            "xxt-study-discovery-speed-{}-{tag}-{}", process::id(), NEXT_CASE.fetch_add(1, Ordering::SeqCst)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let db_path = dir.join("xxt.db");
        let secrets = Arc::new(Secrets::load_or_create(dir.join("master.key")).unwrap());
        let mut store = Store::open(&db_path).unwrap();
        let mut map = BTreeMap::new();
        map.insert("_uid".to_string(), "uid-study".to_string());
        map.insert("uf".to_string(), "token-study".to_string());
        let cookie_blob_enc = encode_cookies(&secrets, "13800008000", &CookieJar::from_map(map)).unwrap();
        let profile = NewProfile {
            phone: "13800008000".into(), name: String::new(), uid: "100000001".into(), fid: "678".into(), cookie_blob_enc,
        };
        let profile_id = store.create_profile(profile, 1_760_000_000).unwrap().id;
        let budgets = [Budget { min_interval_ms: 0, burst: 1, jitter_ms: 0 }; 6];
        let gate = Arc::new(Gate::new(store).with_budgets(budgets));
        let platform = Arc::new(Platform::new(gate, secrets, transport));
        Self { db_path, replay, platform, profile_id, _dir: CaseDir(dir) }
    }
    fn status(&self, status: u16, body: &str) {
        let reply = Response { status, location: None, body: body.to_string(), set_cookies: Vec::new() };
        self.replay.push(ReplayReply::Response(reply));
    }
    fn ok(&self, body: &str) { self.status(200, body); }
    fn card_nums(&self) -> Vec<String> {
        self.replay.calls().into_iter()
            .filter(|call| call.url.ends_with("/mooc-ans/knowledge/cards"))
            .map(|call| call.query.iter().find(|(key, _)| key == "num")
                .map(|(_, value)| value.clone()).expect("任务卡请求必须带 num"))
            .collect()
    }
}
}

fn course() -> Course {
    compact! { Course { name: "数据结构".to_string(), teacher: "张老师".to_string(), courseid: "23456789".to_string(),
    clazzid: "1122334".to_string(), cpi: "99".to_string() } }
}

async fn fetch(env: &Env) -> Result<Vec<CardAttachment>, KernelError> {
    let mut store = Store::open(&env.db_path).unwrap();
    env.platform
        .knowledge_cards(&mut store, env.profile_id, &course(), "1001")
        .await
}

compact! {
async fn fetch_hb<F: FnMut() -> Result<(), KernelError> + Send + 'static>(env: &Env, heartbeat: F) -> Result<Vec<CardAttachment>, KernelError> {
    let mut store = Store::open(&env.db_path).unwrap();
    env.platform.knowledge_cards_with_heartbeat(&mut store, env.profile_id, &course(), "1001", heartbeat).await
}
}

fn cards_html(attachments: &str) -> String {
    compact! { format!(r#"<!doctype html><html><body><script>
mArg = ""; try {{ mArg = {{"attachments":[{attachments}]}}; }} catch(e) {{}}
</script></body></html>"#) }
}

fn card(jobid: &str) -> String {
    format!(
        r#"{{"type":"document","job":true,"jobid":"{jobid}","jtoken":"jt-{jobid}","otherInfo":"nodeId_1001-cpi_99","property":{{"module":"insertdoc","objectid":"doc-{jobid}"}}}}"#
    )
}

fn cards(ids: &[&str]) -> String {
    cards_html(&ids.iter().map(|id| card(id)).collect::<Vec<_>>().join(","))
}

fn cards_of(parts: &[(&str, usize)]) -> String {
    compact! { let mut cards = Vec::new();
    for (prefix, count) in parts { cards.extend((0..*count).map(|index| card(&format!("{prefix}-{index}")))); }
    cards_html(&cards.join(",")) }
}

// "-" 空响应；"$" 模板占位；"|" 空 attachments；其余为 "+" 连接的 jobid。
fn page(spec: &str) -> String {
    compact! { match spec {
    "-" => String::new(), "$" => "mArg = $mArg".to_string(), "|" => cards(&[]), _ => cards(&spec.split('+').collect::<Vec<_>>()) } }
}

fn jobids(cards: &[CardAttachment]) -> Vec<&str> {
    compact! { cards.iter().map(|card| card.jobid.as_deref().expect("测试卡片都带 jobid")).collect() }
}

fn nums_0_to_6() -> Vec<String> {
    (0..=6).map(|num| num.to_string()).collect()
}

async fn assert_pages(tag: &str, specs: &str, expected: &str) {
    let env = Env::new(tag);
    let page_specs: Vec<&str> = specs.split_whitespace().collect();
    assert_eq!(page_specs.len(), 7, "{tag}: 必须提供 7 页");
    for spec in page_specs {
        env.ok(&page(spec));
    }
    let cards = fetch(&env).await.unwrap();
    let expected: Vec<&str> = expected.split_whitespace().collect();
    assert_eq!(jobids(&cards), expected, "{tag}: jobid 顺序");
    assert_eq!(env.card_nums(), nums_0_to_6(), "{tag}: 请求 num 序列");
}

#[tokio::test]
async fn all_seven_pages_are_requested_across_empty_duplicate_and_placeholder_pages() {
    assert!(parse_knowledge_cards("mArg = $mArg").unwrap().is_empty());
    p! { "empty-first-then-card", "- job-1 - | job-late-1 job-late-2 job-late-3", "job-1 job-late-1 job-late-2 job-late-3" };
    p! { "duplicate-pages", "job-a job-a+job-b job-c job-a+job-b job-c job-late-1 job-late-2", "job-a job-b job-c job-late-1 job-late-2" };
    p! { "seven-new-pages", "job-0 job-1 job-2 job-3 job-4 job-5 job-6", "job-0 job-1 job-2 job-3 job-4 job-5 job-6" };
    p! { "placeholder-pages", "$ job-1 $ $ job-late-1 $ job-late-2", "job-1 job-late-1 job-late-2" };
}

#[tokio::test]
async fn discovery_parse_auth_and_unopened_fail_closed() {
    let unopened = "<html><body>该章节未开放</body></html>";
    let env = Env::new("unopened-chapter");
    env.ok(&cards(&["job-1"]));
    env.ok(unopened);
    env.ok(&cards(&["job-late"]));
    let err = fetch(&env).await.unwrap_err();
    assert_eq!(err.code(), ErrorCode::ParseDrift);
    let direct = parse_knowledge_cards(unopened).unwrap_err();
    assert!(
        matches!(direct, xxt::proto::ProtoError::ParseDrift { ref detail, .. } if detail.contains("章节未开放")),
        "章节未开放必须保留原因：{direct:?}"
    );
    assert_eq!(env.card_nums(), vec!["0", "1"]);
    let env = Env::new("missing-marg");
    env.ok("<html><body>改版后的页面</body></html>");
    let err = fetch(&env).await.unwrap_err();
    assert_eq!(err.code(), ErrorCode::ParseDrift);
    assert_eq!(env.card_nums(), vec!["0"]);
    let env = Env::new("http-error");
    env.status(401, "");
    let err = fetch(&env).await.unwrap_err();
    assert_eq!(err.code(), ErrorCode::Auth);
    assert_eq!(env.card_nums(), vec!["0"]);
}

#[tokio::test]
async fn card_cap_256_preserves_unique_cards_and_rejects_overflow() {
    let env = Env::new("cap-256");
    env.ok(&cards_of(&[("a", 200)]));
    env.ok(&cards_of(&[("a", 200), ("b", 56)]));
    env.ok(&cards_of(&[("a", 200)]));
    env.ok(&cards(&[]));
    env.ok("mArg = $mArg");
    env.ok(&cards_of(&[("b", 56)]));
    env.ok(&cards(&[]));
    let got = fetch(&env).await.unwrap();
    assert_eq!(got.len(), 256);
    assert_eq!(env.card_nums(), nums_0_to_6());
    let keys: BTreeSet<String> = got.iter().map(CardAttachment::dedupe_key).collect();
    assert_eq!(keys.len(), 256, "上限内每张卡唯一");
    let ids = jobids(&got);
    assert_eq!(ids.first().copied(), Some("a-0"));
    assert_eq!(ids.last().copied(), Some("b-55"));
    let env = Env::new("over-256");
    env.ok(&cards_of(&[("a", 200)]));
    env.ok(&cards_of(&[("b", 100)]));
    env.ok(&cards(&[]));
    let err = fetch(&env).await.unwrap_err();
    assert_eq!(err.code(), ErrorCode::Conflict);
    let message = err.message();
    compact! { assert!(message.contains("256") && message.contains("拒绝截断"), "上限错误未说明拒绝截断：{message}"); }
    assert_eq!(env.card_nums(), vec!["0", "1"], "超过上限立即失败");
}

#[tokio::test]
async fn heartbeat_failure_stops_paging_and_propagates_error() {
    let env = Env::new("heartbeat-failure");
    env.ok(&cards(&["job-1"]));
    env.ok(&cards(&["job-2"]));
    env.ok(&cards(&["job-3"]));

    let calls = Arc::new(AtomicUsize::new(0));
    let counter = calls.clone();
    let err = fetch_hb(&env, move || {
        let call = counter.fetch_add(1, Ordering::SeqCst) + 1;
        if call == 3 {
            Err(KernelError::new(ErrorCode::Conflict, "lease lost"))
        } else {
            Ok(())
        }
    })
    .await
    .unwrap_err();

    assert_eq!(err.code(), ErrorCode::Conflict);
    assert_eq!(calls.load(Ordering::SeqCst), 3);
    let message = "心跳失败发生在 num=1 请求前，不得继续翻页";
    assert_eq!(env.card_nums(), vec!["0"], "{message}");
}

#[tokio::test]
async fn heartbeat_runs_before_and_after_each_fetched_page() {
    let env = Env::new("heartbeat-cadence");
    env.ok(&cards(&["job-1"]));
    for _ in 0..6 {
        env.ok(&cards(&[]));
    }

    let calls = Arc::new(AtomicUsize::new(0));
    let counter = calls.clone();
    let cards = fetch_hb(&env, move || {
        counter.fetch_add(1, Ordering::SeqCst);
        Ok(())
    })
    .await
    .unwrap();

    assert_eq!(jobids(&cards), vec!["job-1"]);
    assert_eq!(env.card_nums(), nums_0_to_6());
    assert_eq!(calls.load(Ordering::SeqCst), 14);
}

struct SlowTransport(AtomicUsize);

impl AuthorizedTransport for SlowTransport {
    fn send<'a>(
        &'a self,
        request: AuthorizedRequest<Request>,
    ) -> BoxFuture<'a, Result<Response, xxt::proto::ProtoError>> {
        Box::pin(async move {
            let (_permit, _request) = request.into_parts();
            self.0.fetch_add(1, Ordering::SeqCst);
            std::future::pending::<Result<Response, xxt::proto::ProtoError>>().await
        })
    }
}

#[tokio::test]
async fn cancelling_discovery_stops_without_requesting_later_pages() {
    let slow = Arc::new(SlowTransport(AtomicUsize::new(0)));
    let replay = Arc::new(ReplayTransport::new(Vec::new()));
    let env = Env::with_transport("cancel-discovery", replay, slow.clone());
    let mut store = Store::open(&env.db_path).unwrap();

    let result = tokio::time::timeout(
        Duration::from_millis(50),
        env.platform
            .knowledge_cards(&mut store, env.profile_id, &course(), "1001"),
    )
    .await;

    assert!(result.is_err(), "取消后等待应立即结束");
    assert_eq!(slow.0.load(Ordering::SeqCst), 1, "取消后不得发起后续页请求");
    assert!(env.card_nums().is_empty(), "慢传输未经过 ReplayTransport");
}
