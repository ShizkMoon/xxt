//! 任务卡全量翻页的离线回归：用 `ReplayTransport` / 可控传输验证
//! 0..=6 全量请求、空页与占位页不提前停、去重/上限/心跳/取消语义。

use std::collections::BTreeSet;
use std::path::PathBuf;
use std::process;
use std::sync::atomic::{AtomicU32, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use xxt::chaoxing::{encode_cookies, AuthorizedTransport, Platform, ReplayReply, ReplayTransport};
use xxt::kernel::command::BoxFuture;
use xxt::kernel::error::{ErrorCode, KernelError};
use xxt::kernel::gate::{AuthorizedRequest, Budget, Gate};
use xxt::kernel::secrets::Secrets;
use xxt::kernel::store::{NewProfile, Profile, Store};
use xxt::proto::model::{CardAttachment, Course};
use xxt::proto::parse::cards::parse_knowledge_cards;
use xxt::proto::session::CookieJar;
use xxt::proto::transport::{Request, Response};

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
            "xxt-study-discovery-speed-{}-{tag}-{}",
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
    platform: Arc<Platform>,
}

impl Env {
    fn new(tag: &str) -> Self {
        let replay = Arc::new(ReplayTransport::new(Vec::new()));
        Self::with_transport(tag, replay.clone(), replay)
    }

    fn with_transport(
        tag: &str,
        replay: Arc<ReplayTransport>,
        transport: Arc<dyn AuthorizedTransport>,
    ) -> Self {
        let dir = CaseDir::new(tag);
        let db_path = dir.0.join("xxt.db");
        let _ = Store::open(&db_path).unwrap();
        let gate = Arc::new(Gate::new(Store::open(&db_path).unwrap()).with_budgets(zero_budgets()));
        let secrets = Arc::new(Secrets::load_or_create(dir.0.join("master.key")).unwrap());
        let platform = Arc::new(Platform::new(gate, secrets.clone(), transport));
        Self {
            _dir: dir,
            db_path,
            secrets,
            replay,
            platform,
        }
    }

    fn profile(&self, phone: &str) -> Profile {
        let mut store = Store::open(&self.db_path).unwrap();
        let mut map = std::collections::BTreeMap::new();
        map.insert("_uid".to_string(), "uid-study".to_string());
        map.insert("uf".to_string(), "token-study".to_string());
        let cookie_blob_enc =
            encode_cookies(&self.secrets, phone, &CookieJar::from_map(map)).unwrap();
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

    fn push_body(&self, body: &str) {
        self.replay.push(ReplayReply::Response(Response {
            status: 200,
            location: None,
            body: body.to_string(),
            set_cookies: Vec::new(),
        }));
    }

    fn push_status(&self, status: u16, body: &str) {
        self.replay.push(ReplayReply::Response(Response {
            status,
            location: None,
            body: body.to_string(),
            set_cookies: Vec::new(),
        }));
    }

    fn card_nums(&self) -> Vec<String> {
        self.replay
            .calls()
            .into_iter()
            .filter(|call| call.url.ends_with("/mooc-ans/knowledge/cards"))
            .map(|call| {
                call.query
                    .iter()
                    .find(|(key, _)| key == "num")
                    .map(|(_, value)| value.clone())
                    .expect("任务卡请求必须带 num")
            })
            .collect()
    }
}

fn course() -> Course {
    Course {
        name: "数据结构".to_string(),
        teacher: "张老师".to_string(),
        courseid: "23456789".to_string(),
        clazzid: "1122334".to_string(),
        cpi: "99".to_string(),
    }
}

async fn fetch(env: &Env, profile_id: i64) -> Result<Vec<CardAttachment>, KernelError> {
    let mut store = Store::open(&env.db_path).unwrap();
    env.platform
        .knowledge_cards(&mut store, profile_id, &course(), "1001")
        .await
}

fn cards_html(attachments: &str) -> String {
    format!(
        r#"<!doctype html><html><body><script>
mArg = ""; try {{ mArg = {{"attachments":[{attachments}]}}; }} catch(e) {{}}
</script></body></html>"#
    )
}

fn card(jobid: &str) -> String {
    format!(
        r#"{{"type":"document","job":true,"jobid":"{jobid}","jtoken":"jt-{jobid}","otherInfo":"nodeId_1001-cpi_99","property":{{"module":"insertdoc","objectid":"doc-{jobid}"}}}}"#
    )
}

fn jobids(cards: &[CardAttachment]) -> Vec<&str> {
    cards
        .iter()
        .map(|card| card.jobid.as_deref().expect("测试卡片都带 jobid"))
        .collect()
}

#[tokio::test]
async fn empty_pages_do_not_stop_before_later_cards_and_all_seven_pages_are_requested() {
    let env = Env::new("empty-first-then-card");
    let profile = env.profile("13800008001");
    env.push_body(""); // num=0 空响应
    env.push_body(&cards_html(&card("job-1"))); // num=1 有卡
    env.push_body(""); // num=2 空响应
    env.push_body(&cards_html("")); // num=3 空 attachments
    env.push_body(&cards_html(&card("job-late-1"))); // num=4 空页之后的新卡
    env.push_body(&cards_html(&card("job-late-2"))); // num=5
    env.push_body(&cards_html(&card("job-late-3"))); // num=6

    let cards = fetch(&env, profile.id).await.unwrap();

    assert_eq!(
        jobids(&cards),
        vec!["job-1", "job-late-1", "job-late-2", "job-late-3"]
    );
    assert_eq!(env.card_nums(), vec!["0", "1", "2", "3", "4", "5", "6"]);
}

#[tokio::test]
async fn duplicate_only_pages_do_not_stop_and_later_new_cards_are_collected() {
    let env = Env::new("duplicate-pages");
    let profile = env.profile("13800008002");
    env.push_body(&cards_html(&card("job-a"))); // num=0 新卡
    env.push_body(&cards_html(&format!("{},{}", card("job-a"), card("job-b")))); // num=1 重复 + 新卡
    env.push_body(&cards_html(&card("job-c"))); // num=2 新卡
    env.push_body(&cards_html(&format!("{},{}", card("job-a"), card("job-b")))); // num=3 全是已见重复
    env.push_body(&cards_html(&card("job-c"))); // num=4 全是已见重复
    env.push_body(&cards_html(&card("job-late-1"))); // num=5 重复页之后的新卡
    env.push_body(&cards_html(&card("job-late-2"))); // num=6

    let cards = fetch(&env, profile.id).await.unwrap();

    assert_eq!(
        jobids(&cards),
        vec!["job-a", "job-b", "job-c", "job-late-1", "job-late-2"]
    );
    assert_eq!(env.card_nums(), vec!["0", "1", "2", "3", "4", "5", "6"]);
}

#[tokio::test]
async fn seven_pages_of_new_cards_still_fetch_all_pages() {
    let env = Env::new("seven-new-pages");
    let profile = env.profile("13800008003");
    for num in 0..=6 {
        env.push_body(&cards_html(&card(&format!("job-{num}"))));
    }

    let cards = fetch(&env, profile.id).await.unwrap();

    assert_eq!(
        jobids(&cards),
        vec!["job-0", "job-1", "job-2", "job-3", "job-4", "job-5", "job-6"]
    );
    assert_eq!(env.card_nums(), vec!["0", "1", "2", "3", "4", "5", "6"]);
}

#[tokio::test]
async fn template_placeholder_is_zero_cards_and_later_cards_are_still_collected() {
    assert!(parse_knowledge_cards("mArg = $mArg").unwrap().is_empty());

    let env = Env::new("placeholder-pages");
    let profile = env.profile("13800008004");
    env.push_body("mArg = $mArg"); // num=0 占位
    env.push_body(&cards_html(&card("job-1"))); // num=1 新卡
    env.push_body("mArg = $mArg"); // num=2 占位
    env.push_body("mArg = $mArg"); // num=3 连续第二页占位
    env.push_body(&cards_html(&card("job-late-1"))); // num=4 占位页之后的新卡
    env.push_body("mArg = $mArg"); // num=5 占位
    env.push_body(&cards_html(&card("job-late-2"))); // num=6

    let cards = fetch(&env, profile.id).await.unwrap();

    assert_eq!(jobids(&cards), vec!["job-1", "job-late-1", "job-late-2"]);
    assert_eq!(env.card_nums(), vec!["0", "1", "2", "3", "4", "5", "6"]);
}

#[tokio::test]
async fn unopened_chapter_still_fails_closed_and_stops_immediately() {
    let env = Env::new("unopened-chapter");
    let profile = env.profile("13800008005");
    env.push_body(&cards_html(&card("job-1")));
    env.push_body("<html><body>该章节未开放</body></html>");
    env.push_body(&cards_html(&card("job-late")));

    let err = fetch(&env, profile.id).await.unwrap_err();

    assert_eq!(err.code(), ErrorCode::ParseDrift);
    let direct = parse_knowledge_cards("<html><body>该章节未开放</body></html>").unwrap_err();
    assert!(
        matches!(direct, xxt::proto::ProtoError::ParseDrift { ref detail, .. } if detail.contains("章节未开放")),
        "章节未开放必须保留原因：{direct:?}"
    );
    assert_eq!(env.card_nums(), vec!["0", "1"]);
}

#[tokio::test]
async fn missing_m_arg_and_http_error_still_fail_closed() {
    let env = Env::new("missing-marg");
    let profile = env.profile("13800008006");
    env.push_body("<html><body>改版后的页面</body></html>");
    let err = fetch(&env, profile.id).await.unwrap_err();
    assert_eq!(err.code(), ErrorCode::ParseDrift);
    assert_eq!(env.card_nums(), vec!["0"]);

    let env = Env::new("http-error");
    let profile = env.profile("13800008007");
    env.push_status(401, "");
    let err = fetch(&env, profile.id).await.unwrap_err();
    assert_eq!(err.code(), ErrorCode::Auth);
    assert_eq!(env.card_nums(), vec!["0"]);
}

#[tokio::test]
async fn card_cap_256_keeps_unique_cards_when_remaining_pages_have_no_new_cards() {
    let env = Env::new("cap-256");
    let profile = env.profile("13800008008");
    let page = |prefix: &str, count: usize| {
        let cards: Vec<String> = (0..count)
            .map(|index| card(&format!("{prefix}-{index}")))
            .collect();
        cards_html(&cards.join(","))
    };
    env.push_body(&page("a", 200)); // num=0：200 张
    let duplicates: Vec<String> = (0..200).map(|index| card(&format!("a-{index}"))).collect();
    let b_cards: Vec<String> = (0..56).map(|index| card(&format!("b-{index}"))).collect();
    env.push_body(&cards_html(&format!(
        "{},{}",
        duplicates.join(","),
        b_cards.join(",")
    ))); // num=1：补到 256 张，其余是重复卡
    env.push_body(&page("a", 200)); // num=2：重复卡
    env.push_body(&cards_html("")); // num=3
    env.push_body("mArg = $mArg"); // num=4 占位页
    env.push_body(&page("b", 56)); // num=5：重复卡
    env.push_body(&cards_html("")); // num=6

    let cards = fetch(&env, profile.id).await.unwrap();

    assert_eq!(cards.len(), 256);
    assert_eq!(env.card_nums(), vec!["0", "1", "2", "3", "4", "5", "6"]);
    let keys: BTreeSet<String> = cards.iter().map(CardAttachment::dedupe_key).collect();
    assert_eq!(keys.len(), 256, "上限内每张卡唯一");
    assert_eq!(
        cards.first().and_then(|card| card.jobid.as_deref()),
        Some("a-0")
    );
    assert_eq!(
        cards.last().and_then(|card| card.jobid.as_deref()),
        Some("b-55")
    );
}

#[tokio::test]
async fn unique_cards_over_256_return_conflict_instead_of_truncating() {
    let env = Env::new("over-256");
    let profile = env.profile("13800008012");
    let page = |prefix: &str, count: usize| {
        let cards: Vec<String> = (0..count)
            .map(|index| card(&format!("{prefix}-{index}")))
            .collect();
        cards_html(&cards.join(","))
    };
    env.push_body(&page("a", 200)); // num=0：200 张
    env.push_body(&page("b", 100)); // num=1：第 257 张唯一卡触发 Conflict
    env.push_body(&cards_html(""));

    let err = fetch(&env, profile.id).await.unwrap_err();

    assert_eq!(err.code(), ErrorCode::Conflict);
    let message = err.message();
    assert!(
        message.contains("256") && message.contains("拒绝截断"),
        "上限错误未说明拒绝截断：{message}"
    );
    assert_eq!(env.card_nums(), vec!["0", "1"], "超过上限立即失败");
}

#[tokio::test]
async fn heartbeat_failure_stops_paging_and_propagates_error() {
    let env = Env::new("heartbeat-failure");
    let profile = env.profile("13800008009");
    env.push_body(&cards_html(&card("job-1")));
    env.push_body(&cards_html(&card("job-2")));
    env.push_body(&cards_html(&card("job-3")));

    let calls = Arc::new(AtomicUsize::new(0));
    let counter = calls.clone();
    let mut store = Store::open(&env.db_path).unwrap();
    let err = env
        .platform
        .knowledge_cards_with_heartbeat(&mut store, profile.id, &course(), "1001", move || {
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
    assert_eq!(
        env.card_nums(),
        vec!["0"],
        "心跳失败发生在 num=1 请求前，不得继续翻页"
    );
}

#[tokio::test]
async fn heartbeat_runs_before_and_after_each_fetched_page() {
    let env = Env::new("heartbeat-cadence");
    let profile = env.profile("13800008010");
    env.push_body(&cards_html(&card("job-1")));
    for _ in 1..=6 {
        env.push_body(&cards_html(""));
    }

    let calls = Arc::new(AtomicUsize::new(0));
    let counter = calls.clone();
    let mut store = Store::open(&env.db_path).unwrap();
    let cards = env
        .platform
        .knowledge_cards_with_heartbeat(&mut store, profile.id, &course(), "1001", move || {
            counter.fetch_add(1, Ordering::SeqCst);
            Ok(())
        })
        .await
        .unwrap();

    assert_eq!(jobids(&cards), vec!["job-1"]);
    assert_eq!(env.card_nums(), vec!["0", "1", "2", "3", "4", "5", "6"]);
    assert_eq!(calls.load(Ordering::SeqCst), 14);
}

struct SlowTransport {
    calls: AtomicUsize,
}

impl SlowTransport {
    fn new() -> Self {
        Self {
            calls: AtomicUsize::new(0),
        }
    }

    fn calls(&self) -> usize {
        self.calls.load(Ordering::SeqCst)
    }
}

impl AuthorizedTransport for SlowTransport {
    fn send<'a>(
        &'a self,
        request: AuthorizedRequest<Request>,
    ) -> BoxFuture<'a, Result<Response, xxt::proto::ProtoError>> {
        Box::pin(async move {
            let (_permit, _request) = request.into_parts();
            self.calls.fetch_add(1, Ordering::SeqCst);
            std::future::pending::<Result<Response, xxt::proto::ProtoError>>().await
        })
    }
}

#[tokio::test]
async fn cancelling_discovery_stops_without_requesting_later_pages() {
    let slow = Arc::new(SlowTransport::new());
    let replay = Arc::new(ReplayTransport::new(Vec::new()));
    let env = Env::with_transport("cancel-discovery", replay, slow.clone());
    let profile = env.profile("13800008011");
    let mut store = Store::open(&env.db_path).unwrap();

    let result = tokio::time::timeout(
        Duration::from_millis(50),
        env.platform
            .knowledge_cards(&mut store, profile.id, &course(), "1001"),
    )
    .await;

    assert!(result.is_err(), "取消后等待应立即结束");
    assert_eq!(slow.calls(), 1, "取消后不得发起后续页请求");
    assert!(env.card_nums().is_empty(), "慢传输未经过 ReplayTransport");
}
