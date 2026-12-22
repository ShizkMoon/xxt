//! `xxt serve` 服务化核心集成测试：API key、HTTP API、events / blobs / runs、outbox /
//! webhook、单实例锁与优雅停机、远程客户端。全部使用 loopback 临时数据目录与 127.0.0.1:0。

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::process;
use std::sync::atomic::{AtomicI64, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use hmac::{Hmac, Mac};
use reqwest::Client;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq as _;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

use xxt::chaoxing::encode_cookies;
use xxt::kernel::cas::CasLimits;
use xxt::kernel::config::{AgentDriver, Config, Locations, NotifyConfig, WebhookConfig};
use xxt::kernel::error::ErrorCode;
use xxt::kernel::events::{append, EventPayload};
use xxt::kernel::notify::{
    dispatch_due, notify_test, retry_delay_secs, sanitize_error, sign_webhook,
};
use xxt::kernel::runs::{CreateRun, Runs};
use xxt::kernel::secrets::Secrets;
use xxt::kernel::store::{ApiScope, NewProfile, Store};
use xxt::kernel::temp::TempRoot;
use xxt::kernel::unix_now;
use xxt::packs::control::EVENTS_RETENTION_SECS;
use xxt::proto::session::CookieJar;
use xxt::serve::{
    authenticate_key, create_key, list_keys, parse_scopes, revoke_key, serve_with_shutdown,
    start_serve, RemoteClient, ServeHandle, ServeOptions,
};
use xxt_core::contract::v2::events::{ChallengePendingData, RunEventData, RunWaitingData};
use xxt_core::contract::v2::manifest::{PauseKind, Scope};
use xxt_core::contract::v2::{
    ChallengePurpose, EventRecord, EventType, EventsPage, JobStatus, Manifest, RunKind,
};

static NEXT_CASE: AtomicU32 = AtomicU32::new(0);
static NEXT_PROFILE: AtomicI64 = AtomicI64::new(0);

fn unique_profile_id() -> i64 {
    6_000_000 + i64::from(process::id() % 1000) * 1000 + NEXT_PROFILE.fetch_add(1, Ordering::SeqCst)
}

struct TestDir {
    path: PathBuf,
}

impl TestDir {
    fn new(tag: &str) -> Self {
        let path = std::env::temp_dir().join(format!(
            "xxt-serve-test-{}-{}-{}",
            process::id(),
            tag,
            NEXT_CASE.fetch_add(1, Ordering::SeqCst)
        ));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).unwrap();
        Self { path }
    }
}

impl Drop for TestDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

struct TestEnv {
    dir: TestDir,
    locations: Locations,
    listen: Option<SocketAddr>,
    allow_insecure: bool,
    metrics: bool,
    cas_limits: CasLimits,
    profiles: Vec<i64>,
}

impl TestEnv {
    fn new(tag: &str) -> Self {
        let dir = TestDir::new(tag);
        let locations = Locations {
            data_dir: dir.path.clone(),
            config_file: dir.path.join("config.toml"),
            config: Config::default(),
        };
        Self {
            dir,
            locations,
            listen: Some("127.0.0.1:0".parse().unwrap()),
            allow_insecure: false,
            metrics: true,
            cas_limits: CasLimits::default(),
            profiles: Vec::new(),
        }
    }

    fn options(&self) -> ServeOptions {
        let mut options = ServeOptions::from_locations(self.locations.clone());
        options.listen = self.listen;
        options.allow_insecure = self.allow_insecure;
        options.metrics = self.metrics;
        options.cas_limits = self.cas_limits;
        options
    }

    async fn start(&self) -> ServeHandle {
        start_serve(self.options()).await.expect("start serve")
    }

    fn open_store(&self) -> Store {
        Store::open(self.locations.db_file()).unwrap()
    }

    fn seed_profile(&mut self, phone: &str, name: &str) -> i64 {
        let secrets = Secrets::load_or_create(self.locations.master_key_file()).unwrap();
        let mut store = self.open_store();
        let mut map = BTreeMap::new();
        map.insert("_uid".to_string(), "uid-serve-test".to_string());
        map.insert("uf".to_string(), "token-serve-test".to_string());
        let blob = encode_cookies(&secrets, phone, &CookieJar::from_map(map)).unwrap();
        let created = store
            .create_profile(
                NewProfile {
                    phone: phone.to_string(),
                    name: name.to_string(),
                    uid: "uid-serve-1".to_string(),
                    fid: "fid-serve-1".to_string(),
                    cookie_blob_enc: blob,
                },
                unix_now(),
            )
            .unwrap();
        let id = unique_profile_id();
        let conn = rusqlite::Connection::open(self.locations.db_file()).unwrap();
        conn.execute(
            "UPDATE profiles SET id = ?1 WHERE id = ?2",
            rusqlite::params![id, created.id],
        )
        .unwrap();
        self.profiles.push(id);
        id
    }

    fn issue_key(&self, label: &str, scopes: &[ApiScope], profile_id: Option<i64>) -> String {
        let mut store = self.open_store();
        create_key(&mut store, label, scopes, profile_id, unix_now())
            .unwrap()
            .key
    }
}

impl Drop for TestEnv {
    fn drop(&mut self) {
        let temp = TempRoot::new();
        for id in &self.profiles {
            let name = id.to_string();
            for sub in ["assets", "staging", "agent"] {
                let _ = std::fs::remove_dir_all(temp.root().join(sub).join(&name));
            }
        }
    }
}

fn http_client() -> Client {
    Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .unwrap()
}

async fn get(
    client: &Client,
    url: &str,
    key: Option<&str>,
    profile: Option<&str>,
) -> reqwest::Response {
    let mut builder = client.get(url);
    if let Some(key) = key {
        builder = builder.header("Authorization", format!("Bearer {key}"));
    }
    if let Some(profile) = profile {
        builder = builder.header("X-XXT-Profile", profile);
    }
    builder.send().await.unwrap()
}

async fn post_json(
    client: &Client,
    url: &str,
    key: Option<&str>,
    profile: Option<&str>,
    body: &Value,
) -> reqwest::Response {
    let mut builder = client
        .post(url)
        .header("Content-Type", "application/json")
        .body(serde_json::to_vec(body).unwrap());
    if let Some(key) = key {
        builder = builder.header("Authorization", format!("Bearer {key}"));
    }
    if let Some(profile) = profile {
        builder = builder.header("X-XXT-Profile", profile);
    }
    builder.send().await.unwrap()
}

async fn response_json(response: reqwest::Response) -> Value {
    let bytes = response.bytes().await.unwrap();
    serde_json::from_slice(&bytes).unwrap()
}

fn error_code(body: &Value) -> &str {
    body["error"]["code"].as_str().unwrap_or("<missing>")
}

async fn wait_event_waiters(handle: &ServeHandle, at_least: usize) {
    tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            if handle.event_notify().receiver_count() >= at_least {
                return;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("事件等待者未在期限内注册");
}

fn set_mtime(path: &Path, epoch: i64) {
    use std::time::{Duration as StdDuration, SystemTime};
    let file = std::fs::OpenOptions::new().write(true).open(path).unwrap();
    file.set_modified(SystemTime::UNIX_EPOCH + StdDuration::from_secs(epoch as u64))
        .unwrap();
}

fn sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    let mut hex = String::with_capacity(64);
    for byte in digest {
        use std::fmt::Write as _;
        let _ = write!(hex, "{byte:02x}");
    }
    hex
}

#[test]
fn api_key_lifecycle_scopes_hash_and_revoke() {
    let mut env = TestEnv::new("keys");
    let profile = env.seed_profile("13800000001", "main");
    let mut store = env.open_store();

    assert_eq!(
        parse_scopes("read,act,read").unwrap(),
        vec![ApiScope::Read, ApiScope::Act]
    );
    assert_eq!(parse_scopes(" admin ").unwrap(), vec![ApiScope::Admin]);
    assert_eq!(
        parse_scopes("bogus").unwrap_err().code(),
        ErrorCode::InvalidArgs
    );
    assert_eq!(
        parse_scopes(" , ").unwrap_err().code(),
        ErrorCode::InvalidArgs
    );

    let created = create_key(
        &mut store,
        "laptop",
        &[ApiScope::Read, ApiScope::Act],
        Some(profile),
        1_000,
    )
    .unwrap();
    assert!(created.key.starts_with("xxt_"));
    let parts: Vec<&str> = created.key.split('_').collect();
    assert_eq!(parts.len(), 3);
    assert_eq!(parts[1], created.summary.key_prefix);
    assert_eq!(created.summary.profile_id, Some(profile));
    assert_eq!(created.summary.scopes, vec![ApiScope::Read, ApiScope::Act]);
    assert_eq!(created.summary.created_at, 1_000);

    let raw = store.api_key(&created.summary.id).unwrap().unwrap();
    assert_eq!(raw.key_prefix, parts[1]);
    assert_ne!(raw.key_hash, created.key);
    assert_eq!(raw.key_hash.len(), 64);
    assert_eq!(raw.last_used_at, None);

    let listed = list_keys(&store).unwrap();
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].id, created.summary.id);
    let listed_json = serde_json::to_value(&listed[0]).unwrap();
    assert!(listed_json.get("key_hash").is_none());
    assert!(listed_json.get("key").is_none());
    assert!(!listed_json.to_string().contains(&created.key));

    let authenticated = authenticate_key(&mut store, &created.key, 2_000)
        .unwrap()
        .expect("valid key");
    assert_eq!(authenticated.id, created.summary.id);
    assert_eq!(
        store
            .api_key(&created.summary.id)
            .unwrap()
            .unwrap()
            .last_used_at,
        Some(2_000)
    );
    assert!(authenticate_key(&mut store, "xxt_dead_beef", 2_001)
        .unwrap()
        .is_none());
    assert!(
        authenticate_key(&mut store, &format!("{}x", created.key), 2_002)
            .unwrap()
            .is_none()
    );

    let revoked = revoke_key(&mut store, &created.summary.id, 3_000).unwrap();
    assert_eq!(revoked.revoked_at, Some(3_000));
    assert!(authenticate_key(&mut store, &created.key, 3_001)
        .unwrap()
        .is_none());
    let revoked_again = revoke_key(&mut store, &created.summary.id, 4_000).unwrap();
    assert_eq!(revoked_again.revoked_at, Some(3_000));
    assert_eq!(
        revoke_key(&mut store, "missing", 4_001).unwrap_err().code(),
        ErrorCode::NotFound
    );

    assert_eq!(
        create_key(&mut store, "", &[ApiScope::Read], None, 1)
            .unwrap_err()
            .code(),
        ErrorCode::InvalidArgs
    );
    assert_eq!(
        create_key(&mut store, "no-scope", &[], None, 1)
            .unwrap_err()
            .code(),
        ErrorCode::InvalidArgs
    );
    assert_eq!(
        create_key(&mut store, "ghost", &[ApiScope::Read], Some(999_999_999), 1)
            .unwrap_err()
            .code(),
        ErrorCode::NotFound
    );

    let admin = create_key(&mut store, "local-admin", &[ApiScope::Admin], None, 5_000).unwrap();
    assert_eq!(admin.summary.scopes, vec![ApiScope::Admin]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn http_auth_scope_profile_and_remote_source_checks() {
    let mut env = TestEnv::new("http-auth");
    let profile_a = env.seed_profile("13800000011", "alpha");
    let profile_b = env.seed_profile("13800000012", "beta");
    let handle = env.start().await;
    let base = handle.base_url();
    let client = http_client();

    let read_bound = env.issue_key("read-bound", &[ApiScope::Read], Some(profile_a));
    let read_unbound = env.issue_key("read-unbound", &[ApiScope::Read], None);
    let act_bound = env.issue_key("act-bound", &[ApiScope::Act], Some(profile_a));
    let act_unbound = env.issue_key("act-unbound", &[ApiScope::Act], None);

    // 健康检查无鉴权、不泄漏 profile 数据、附 request id。
    let health = get(&client, &format!("{base}/healthz"), None, None).await;
    assert_eq!(health.status().as_u16(), 200);
    assert!(health.headers().get("x-xxt-request-id").is_some());
    let health_body = response_json(health).await;
    assert_eq!(health_body["ok"], true);
    assert!(health_body.get("profiles").is_none());
    let ready = get(&client, &format!("{base}/readyz"), None, None).await;
    assert_eq!(ready.status().as_u16(), 200);
    assert!(ready.headers().get("x-xxt-request-id").is_some());

    // 无 / 错误 Bearer -> 401 + 同一错误信封。
    let unauth = get(&client, &format!("{base}/v1/manifest"), None, None).await;
    assert_eq!(unauth.status().as_u16(), 401);
    assert!(unauth.headers().get("x-xxt-request-id").is_some());
    let body = response_json(unauth).await;
    assert_eq!(body["schema_version"], "xxt.error/v1");
    assert_eq!(body["ok"], false);
    assert_eq!(error_code(&body), "Auth");
    let bad_key = get(
        &client,
        &format!("{base}/v1/manifest"),
        Some("xxt_bad_key"),
        None,
    )
    .await;
    assert_eq!(bad_key.status().as_u16(), 401);
    assert_eq!(error_code(&response_json(bad_key).await), "Auth");

    // manifest 按 key scope 精确过滤。
    let manifest_resp = get(
        &client,
        &format!("{base}/v1/manifest"),
        Some(&read_bound),
        None,
    )
    .await;
    assert_eq!(manifest_resp.status().as_u16(), 200);
    let manifest: Manifest = serde_json::from_value(response_json(manifest_resp).await).unwrap();
    assert!(!manifest.commands.is_empty());
    assert!(manifest.commands.iter().all(|cmd| cmd.scope == Scope::Read));
    assert!(manifest.commands.iter().any(|cmd| cmd.id == "manifest"));
    assert!(manifest.commands.iter().any(|cmd| cmd.id == "run.status"));
    assert!(manifest
        .commands
        .iter()
        .any(|cmd| cmd.id == "course.download"));
    assert!(manifest
        .commands
        .iter()
        .any(|cmd| cmd.id == "homework.files"));
    assert!(!manifest
        .commands
        .iter()
        .any(|cmd| cmd.id == "account.login"));

    let act_manifest_resp = get(
        &client,
        &format!("{base}/v1/manifest"),
        Some(&act_unbound),
        None,
    )
    .await;
    let act_manifest: Manifest =
        serde_json::from_value(response_json(act_manifest_resp).await).unwrap();
    assert!(!act_manifest.commands.is_empty());
    assert!(act_manifest
        .commands
        .iter()
        .all(|cmd| cmd.scope == Scope::Act));
    assert!(act_manifest
        .commands
        .iter()
        .any(|cmd| cmd.id == "account.login"));
    assert!(!act_manifest.commands.iter().any(|cmd| cmd.id == "manifest"));

    // schema：scope 检查 + 未知命令映射。
    let schema_resp = get(
        &client,
        &format!("{base}/v1/schema/run.status"),
        Some(&read_bound),
        None,
    )
    .await;
    assert_eq!(schema_resp.status().as_u16(), 200);
    let schema_body = response_json(schema_resp).await;
    assert_eq!(schema_body["schema_version"], "xxt.schema/v1");
    assert_eq!(schema_body["id"], "run.status");
    assert!(schema_body.get("args").is_some());
    assert!(schema_body.get("output").is_some());

    let schema_denied = get(
        &client,
        &format!("{base}/v1/schema/account.login"),
        Some(&read_bound),
        None,
    )
    .await;
    assert_eq!(schema_denied.status().as_u16(), 403);
    assert_eq!(error_code(&response_json(schema_denied).await), "Forbidden");
    let schema_act = get(
        &client,
        &format!("{base}/v1/schema/account.login"),
        Some(&act_unbound),
        None,
    )
    .await;
    assert_eq!(schema_act.status().as_u16(), 200);
    assert_eq!(response_json(schema_act).await["id"], "account.login");

    // read key 可 POST 物化命令（scope 已改为 Read）；空参数只触发 schema 校验错误，不触网。
    for id in ["course.download", "homework.files"] {
        let resp = post_json(
            &client,
            &format!("{base}/v1/commands/{id}"),
            Some(&read_bound),
            Some("alpha"),
            &json!({}),
        )
        .await;
        assert_eq!(resp.status().as_u16(), 400, "id={id}");
        let body = response_json(resp).await;
        assert_eq!(error_code(&body), "InvalidArgs", "id={id} body={body}");
    }

    let schema_unknown = get(
        &client,
        &format!("{base}/v1/schema/no.such"),
        Some(&read_bound),
        None,
    )
    .await;
    assert_eq!(schema_unknown.status().as_u16(), 404);
    assert_eq!(
        error_code(&response_json(schema_unknown).await),
        "UnknownCommand"
    );

    // profile 解析：绑定 key 忽略别的选择并校验一致；未绑定 key 必须显式 header。
    let ok = get(
        &client,
        &format!("{base}/v1/events?wait=0"),
        Some(&read_bound),
        None,
    )
    .await;
    assert_eq!(ok.status().as_u16(), 200);
    let ok_by_id = get(
        &client,
        &format!("{base}/v1/events?wait=0"),
        Some(&read_bound),
        Some(&profile_a.to_string()),
    )
    .await;
    assert_eq!(ok_by_id.status().as_u16(), 200);
    let ok_by_name = get(
        &client,
        &format!("{base}/v1/events?wait=0"),
        Some(&read_bound),
        Some("alpha"),
    )
    .await;
    assert_eq!(ok_by_name.status().as_u16(), 200);
    let mismatch = get(
        &client,
        &format!("{base}/v1/events?wait=0"),
        Some(&read_bound),
        Some(&profile_b.to_string()),
    )
    .await;
    assert_eq!(mismatch.status().as_u16(), 403);
    assert_eq!(error_code(&response_json(mismatch).await), "Forbidden");

    let missing_profile = get(
        &client,
        &format!("{base}/v1/events?wait=0"),
        Some(&read_unbound),
        None,
    )
    .await;
    assert_eq!(missing_profile.status().as_u16(), 400);
    assert_eq!(
        error_code(&response_json(missing_profile).await),
        "ProfileRequired"
    );
    let unbound_with_header = get(
        &client,
        &format!("{base}/v1/events?wait=0"),
        Some(&read_unbound),
        Some(&profile_b.to_string()),
    )
    .await;
    assert_eq!(unbound_with_header.status().as_u16(), 200);
    let unbound_unknown = get(
        &client,
        &format!("{base}/v1/events?wait=0"),
        Some(&read_unbound),
        Some("no-such-profile"),
    )
    .await;
    assert_eq!(unbound_unknown.status().as_u16(), 404);
    assert_eq!(
        error_code(&response_json(unbound_unknown).await),
        "NotFound"
    );

    // scope 不匹配 403（act key 不能读事件；read key 不能调 act 命令）。
    let act_events = get(
        &client,
        &format!("{base}/v1/events?wait=0"),
        Some(&act_bound),
        None,
    )
    .await;
    assert_eq!(act_events.status().as_u16(), 403);
    let read_act_command = post_json(
        &client,
        &format!("{base}/v1/commands/account.login"),
        Some(&read_bound),
        None,
        &json!({"phone": "13800000011", "password": "Password!123"}),
    )
    .await;
    assert_eq!(read_act_command.status().as_u16(), 403);
    assert_eq!(
        error_code(&response_json(read_act_command).await),
        "Forbidden"
    );

    // HTTP 上未绑定 key 调 account.login 必须显式 profile，不能自动选择/新建。
    let unbound_login_no_profile = post_json(
        &client,
        &format!("{base}/v1/commands/account.login"),
        Some(&act_unbound),
        None,
        &json!({"phone": "13900000099", "password": "SuperSecret!456"}),
    )
    .await;
    assert_eq!(unbound_login_no_profile.status().as_u16(), 400);
    assert_eq!(
        error_code(&response_json(unbound_login_no_profile).await),
        "ProfileRequired"
    );

    // HTTP 来源（Remote）的 act key 不能创建新手机号 profile。
    let new_phone = "13900000099";
    let create_attempt = post_json(
        &client,
        &format!("{base}/v1/commands/account.login"),
        Some(&act_unbound),
        Some("alpha"),
        &json!({"phone": new_phone, "password": "SuperSecret!456"}),
    )
    .await;
    assert_eq!(create_attempt.status().as_u16(), 403);
    let create_body = response_json(create_attempt).await;
    assert_eq!(error_code(&create_body), "Forbidden");
    assert!(!create_body.to_string().contains("SuperSecret!456"));
    let profiles = env.open_store().list_profiles().unwrap();
    assert!(!profiles.iter().any(|profile| profile.phone == new_phone));

    // 绑定 key 不能借 login 接管别的 profile（手机号与绑定 profile 不符）。
    let takeover = post_json(
        &client,
        &format!("{base}/v1/commands/account.login"),
        Some(&act_bound),
        None,
        &json!({"phone": "13800000012", "password": "AnotherSecret!789"}),
    )
    .await;
    assert_eq!(takeover.status().as_u16(), 403);
    let takeover_body = response_json(takeover).await;
    assert_eq!(error_code(&takeover_body), "Forbidden");
    assert!(!takeover_body.to_string().contains("AnotherSecret!789"));

    handle.shutdown_and_wait().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn http_rate_limit_per_key_returns_429_and_retry_after() {
    let mut env = TestEnv::new("http-rate");
    env.locations.config.limits.api_rate_per_min = 2;
    let handle = env.start().await;
    let base = handle.base_url();
    let client = http_client();
    let key_one = env.issue_key("rate-one", &[ApiScope::Read], None);
    let key_two = env.issue_key("rate-two", &[ApiScope::Read], None);

    let mut request_ids = std::collections::HashSet::new();
    for _ in 0..2 {
        let resp = get(
            &client,
            &format!("{base}/v1/manifest"),
            Some(&key_one),
            None,
        )
        .await;
        assert_eq!(resp.status().as_u16(), 200);
        request_ids.insert(
            resp.headers()
                .get("x-xxt-request-id")
                .unwrap()
                .to_str()
                .unwrap()
                .to_string(),
        );
    }
    let limited = get(
        &client,
        &format!("{base}/v1/manifest"),
        Some(&key_one),
        None,
    )
    .await;
    assert_eq!(limited.status().as_u16(), 429);
    let retry_after: u32 = limited
        .headers()
        .get("retry-after")
        .expect("Retry-After")
        .to_str()
        .unwrap()
        .parse()
        .unwrap();
    assert!(retry_after >= 1);
    request_ids.insert(
        limited
            .headers()
            .get("x-xxt-request-id")
            .unwrap()
            .to_str()
            .unwrap()
            .to_string(),
    );
    let body = response_json(limited).await;
    assert_eq!(error_code(&body), "RateLimited");
    assert_eq!(body["error"]["retryable"], true);
    assert_eq!(body["error"]["next"]["kind"], "retry");
    assert_eq!(body["error"]["next"]["after_s"], retry_after);
    assert_eq!(request_ids.len(), 3);

    // 另一个 key 独立桶；健康检查不鉴权不限流。
    let other = get(
        &client,
        &format!("{base}/v1/manifest"),
        Some(&key_two),
        None,
    )
    .await;
    assert_eq!(other.status().as_u16(), 200);
    let health = get(&client, &format!("{base}/healthz"), None, None).await;
    assert_eq!(health.status().as_u16(), 200);

    handle.shutdown_and_wait().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn http_commands_runs_and_error_mapping() {
    let mut env = TestEnv::new("http-commands");
    let profile = env.seed_profile("13800000021", "alice");
    let other_profile = env.seed_profile("13800000022", "bob");
    let run = {
        let mut store = env.open_store();
        Runs::new(&mut store, &env.locations.config.notify)
            .create_or_reuse(
                CreateRun {
                    profile_id: profile,
                    kind: RunKind::Materialize,
                    input_digest: "serve-test-run-digest".to_string(),
                    checkpoint: "{}".to_string(),
                },
                unix_now(),
            )
            .unwrap()
            .run
    };
    let handle = env.start().await;
    let base = handle.base_url();
    let client = http_client();
    let read_bound = env.issue_key("read-bound", &[ApiScope::Read], Some(profile));
    let read_unbound = env.issue_key("read-unbound", &[ApiScope::Read], None);
    let read_other = env.issue_key("read-other", &[ApiScope::Read], Some(other_profile));

    // POST 命令成功：run.status 无 run 参数 -> run list。
    let list_resp = post_json(
        &client,
        &format!("{base}/v1/commands/run.status"),
        Some(&read_bound),
        None,
        &json!({}),
    )
    .await;
    assert_eq!(list_resp.status().as_u16(), 200);
    assert!(list_resp.headers().get("x-xxt-request-id").is_some());
    let list_body = response_json(list_resp).await;
    assert_eq!(list_body["schema_version"], "xxt.run-list/v1");
    assert!(list_body["runs"].is_array());

    // POST 命令成功：run.status <run> -> 与 GET /v1/runs 同 job-status。
    let status_resp = post_json(
        &client,
        &format!("{base}/v1/commands/run.status"),
        Some(&read_bound),
        None,
        &json!({"run": run.id}),
    )
    .await;
    assert_eq!(status_resp.status().as_u16(), 200);
    let status_body = response_json(status_resp).await;
    assert_eq!(status_body["schema_version"], "xxt.job-status/v1");
    assert_eq!(status_body["run_id"], run.id);
    assert_eq!(status_body["kind"], "materialize");
    assert!(status_body["events_cursor"].is_i64());

    // GET /v1/runs/{id} 与命令输出一致；跨 profile 404。
    let get_resp = get(
        &client,
        &format!("{base}/v1/runs/{}", run.id),
        Some(&read_bound),
        None,
    )
    .await;
    assert_eq!(get_resp.status().as_u16(), 200);
    let get_body = response_json(get_resp).await;
    assert_eq!(get_body, status_body);
    let parsed: JobStatus = serde_json::from_value(get_body).unwrap();
    assert_eq!(parsed.run_id, run.id);

    let cross = get(
        &client,
        &format!("{base}/v1/runs/{}", run.id),
        Some(&read_other),
        None,
    )
    .await;
    assert_eq!(cross.status().as_u16(), 404);
    assert_eq!(error_code(&response_json(cross).await), "NotFound");
    let unknown_run = get(
        &client,
        &format!("{base}/v1/runs/not-a-run"),
        Some(&read_bound),
        None,
    )
    .await;
    assert_eq!(unknown_run.status().as_u16(), 404);

    // 未绑定 key 缺 profile -> 400 ProfileRequired；给 header 成功。
    let no_profile = post_json(
        &client,
        &format!("{base}/v1/commands/run.status"),
        Some(&read_unbound),
        None,
        &json!({"run": run.id}),
    )
    .await;
    assert_eq!(no_profile.status().as_u16(), 400);
    assert_eq!(
        error_code(&response_json(no_profile).await),
        "ProfileRequired"
    );
    let with_profile = get(
        &client,
        &format!("{base}/v1/runs/{}", run.id),
        Some(&read_unbound),
        Some(&profile.to_string()),
    )
    .await;
    assert_eq!(with_profile.status().as_u16(), 200);

    // 未知命令 404 UnknownCommand；参数不符合 schema -> 400 InvalidArgs；坏 JSON -> 400。
    let unknown = post_json(
        &client,
        &format!("{base}/v1/commands/no.such"),
        Some(&read_bound),
        None,
        &json!({}),
    )
    .await;
    assert_eq!(unknown.status().as_u16(), 404);
    assert_eq!(error_code(&response_json(unknown).await), "UnknownCommand");

    let invalid_args = post_json(
        &client,
        &format!("{base}/v1/commands/run.status"),
        Some(&read_bound),
        None,
        &json!({"run": 123}),
    )
    .await;
    assert_eq!(invalid_args.status().as_u16(), 400);
    let invalid_body = response_json(invalid_args).await;
    assert_eq!(error_code(&invalid_body), "InvalidArgs");
    assert!(invalid_body["error"].get("details").is_some());

    let bad_json = client
        .post(format!("{base}/v1/commands/run.status"))
        .header("Authorization", format!("Bearer {read_bound}"))
        .header("Content-Type", "application/json")
        .body("not-json")
        .send()
        .await
        .unwrap();
    assert_eq!(bad_json.status().as_u16(), 400);
    assert_eq!(error_code(&response_json(bad_json).await), "InvalidArgs");

    let not_allowed = get(
        &client,
        &format!("{base}/v1/commands/run.status"),
        Some(&read_bound),
        None,
    )
    .await;
    assert_eq!(not_allowed.status().as_u16(), 400);
    assert_eq!(error_code(&response_json(not_allowed).await), "Usage");

    handle.shutdown_and_wait().await.unwrap();
}

fn write_webhook_config(env: &mut TestEnv, url: &str, events: Vec<EventType>, max_attempts: u32) {
    let secret_path = env.dir.path.join("webhook.secret");
    std::fs::write(&secret_path, b"whsec_test_secret\n").unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(&secret_path, std::fs::Permissions::from_mode(0o600)).unwrap();
    }
    let mut webhooks = BTreeMap::new();
    webhooks.insert(
        "ops".to_string(),
        WebhookConfig {
            url: url.to_string(),
            secret_file: Some(secret_path),
            secret_env: None,
            events,
        },
    );
    env.locations.config.notify = NotifyConfig {
        max_attempts,
        webhooks,
    };
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn http_events_replay_filter_truncation_long_poll_and_stream() {
    let mut env = TestEnv::new("http-events");
    let profile = env.seed_profile("13800000031", "events");
    let other_profile = env.seed_profile("13800000032", "other");
    // 配置一个不可达回环 webhook 使旧事件有 pending outbox 保护，避免启动 GC 删除它导致截断断言不稳定。
    write_webhook_config(
        &mut env,
        "http://127.0.0.1:1/hook",
        vec![EventType::RunWaiting],
        8,
    );
    let handle = env.start().await;
    let base = handle.base_url();
    let client = http_client();
    let read_bound = env.issue_key("read-events", &[ApiScope::Read], Some(profile));

    let notify = env.locations.config.notify.clone();
    let now = unix_now();
    let old_now = now - EVENTS_RETENTION_SECS - 60;
    let (old_event, e1, e2, e3, q_event) = {
        let mut store = env.open_store();
        let old = append(
            &mut store,
            profile,
            None,
            &EventPayload::RunWaiting(RunWaitingData {
                reason: PauseKind::Manual,
                cause: None,
            }),
            &notify,
            old_now,
        )
        .unwrap();
        let e1 = append(
            &mut store,
            profile,
            Some("run-x"),
            &EventPayload::RunWaiting(RunWaitingData {
                reason: PauseKind::Manual,
                cause: None,
            }),
            &notify,
            now,
        )
        .unwrap();
        let e2 = append(
            &mut store,
            profile,
            None,
            &EventPayload::ChallengePending(ChallengePendingData {
                challenge_id: "challenge-1".to_string(),
                purpose: ChallengePurpose::Platform,
                kind: "image".to_string(),
                expires_at: now + 300,
                next: None,
            }),
            &notify,
            now,
        )
        .unwrap();
        let e3 = append(
            &mut store,
            profile,
            Some("run-x"),
            &EventPayload::RunDone(RunEventData::default()),
            &notify,
            now,
        )
        .unwrap();
        let q = append(
            &mut store,
            other_profile,
            None,
            &EventPayload::RunDone(RunEventData::default()),
            &notify,
            now,
        )
        .unwrap();
        (old, e1, e2, e3, q)
    };
    assert!(old_event.seq >= 1);
    assert!(e1.seq < e2.seq && e2.seq < e3.seq && e3.seq < q_event.seq);

    // 游标早于保留窗口 -> 409 EventsTruncated + 最新游标。
    let truncated = get(
        &client,
        &format!("{base}/v1/events?after=0&wait=0"),
        Some(&read_bound),
        None,
    )
    .await;
    assert_eq!(truncated.status().as_u16(), 409);
    let truncated_body = response_json(truncated).await;
    assert_eq!(error_code(&truncated_body), "EventsTruncated");
    assert_eq!(truncated_body["error"]["details"]["latest_cursor"], e3.seq);

    // after 回放与合并游标，不跨 profile。
    let replay = get(
        &client,
        &format!("{base}/v1/events?after={}&wait=0", e1.seq),
        Some(&read_bound),
        None,
    )
    .await;
    assert_eq!(replay.status().as_u16(), 200);
    let replay_body = response_json(replay).await;
    let page: EventsPage = serde_json::from_value(replay_body).unwrap();
    assert_eq!(
        serde_json::to_value(page.schema_version).unwrap(),
        "xxt.events/v1"
    );
    let seqs: Vec<i64> = page.events.iter().map(|event| event.seq).collect();
    assert_eq!(seqs, vec![e2.seq, e3.seq]);
    assert_eq!(page.next_cursor, e3.seq);

    let empty = get(
        &client,
        &format!("{base}/v1/events?after={}&wait=0", e3.seq),
        Some(&read_bound),
        None,
    )
    .await;
    let empty_page: EventsPage = serde_json::from_value(response_json(empty).await).unwrap();
    assert!(empty_page.events.is_empty());
    assert_eq!(empty_page.next_cursor, e3.seq);

    // 省略 after 且带 run：只回放该 run 保留窗口内事件。
    let run_filtered = get(
        &client,
        &format!("{base}/v1/events?run=run-x&wait=0"),
        Some(&read_bound),
        None,
    )
    .await;
    assert_eq!(run_filtered.status().as_u16(), 200);
    let run_page: EventsPage = serde_json::from_value(response_json(run_filtered).await).unwrap();
    let run_seqs: Vec<i64> = run_page.events.iter().map(|event| event.seq).collect();
    assert_eq!(run_seqs, vec![e1.seq, e3.seq]);
    assert!(run_page
        .events
        .iter()
        .all(|event| event.run_id.as_deref() == Some("run-x")));

    // 负游标 / 超长 wait -> 400。
    let negative = get(
        &client,
        &format!("{base}/v1/events?after=-1"),
        Some(&read_bound),
        None,
    )
    .await;
    assert_eq!(negative.status().as_u16(), 400);
    let too_long = get(
        &client,
        &format!("{base}/v1/events?wait=9999"),
        Some(&read_bound),
        None,
    )
    .await;
    assert_eq!(too_long.status().as_u16(), 400);

    // 长轮询唤醒：共享 Notify 通知，新事件回库后被立即返回。
    let cursor = e3.seq;
    let wait_url = format!("{base}/v1/events?after={cursor}&wait=5");
    let wait_client = client.clone();
    let wait_key = read_bound.clone();
    let baseline_waiters = handle.event_notify().receiver_count();
    let wait_future = tokio::spawn(async move {
        let resp = get(&wait_client, &wait_url, Some(&wait_key), None).await;
        (resp.status().as_u16(), response_json(resp).await)
    });
    wait_event_waiters(&handle, baseline_waiters + 1).await;
    let live_event = {
        let mut store = env.open_store();
        append(
            &mut store,
            profile,
            None,
            &EventPayload::RunDone(RunEventData::default()),
            &notify,
            unix_now(),
        )
        .unwrap()
    };
    handle.event_notify().notify();
    let (status, waited_body) = tokio::time::timeout(Duration::from_secs(3), wait_future)
        .await
        .expect("long poll notified")
        .unwrap();
    assert_eq!(status, 200);
    let waited_page: EventsPage = serde_json::from_value(waited_body).unwrap();
    assert_eq!(
        waited_page
            .events
            .iter()
            .map(|event| event.seq)
            .collect::<Vec<_>>(),
        vec![live_event.seq]
    );

    // 长轮询兜底：绕过通知直接写 events 表，靠 DB 100 ms 小间隔轮询也能在 ≤200 ms 内返回。
    let cursor2 = live_event.seq;
    let wait_url2 = format!("{base}/v1/events?after={cursor2}&wait=4");
    let wait_client2 = client.clone();
    let wait_key2 = read_bound.clone();
    let baseline_waiters2 = handle.event_notify().receiver_count();
    let wait_future2 = tokio::spawn(async move {
        let resp = get(&wait_client2, &wait_url2, Some(&wait_key2), None).await;
        (resp.status().as_u16(), response_json(resp).await)
    });
    wait_event_waiters(&handle, baseline_waiters2 + 1).await;
    let started_fallback = std::time::Instant::now();
    let polled_seq = {
        let db_path = env.locations.data_dir.join("xxt.db");
        let conn = rusqlite::Connection::open(db_path).unwrap();
        let payload = serde_json::to_string(&RunEventData::default()).unwrap();
        conn.execute(
            "INSERT INTO events (profile_id, run_id, type, payload, created_at)\n             VALUES (?1, NULL, 'run.done', ?2, ?3)",
            rusqlite::params![profile, payload, unix_now()],
        )
        .unwrap();
        conn.last_insert_rowid()
    };
    let (status2, polled_body) = tokio::time::timeout(Duration::from_secs(2), wait_future2)
        .await
        .expect("long poll DB fallback")
        .unwrap();
    let fallback_elapsed = started_fallback.elapsed();
    assert!(
        fallback_elapsed <= Duration::from_millis(200),
        "无通知兜底唤醒耗时 {:?}，应接近 100 ms 轮询上限",
        fallback_elapsed
    );
    assert_eq!(status2, 200);
    let polled_page: EventsPage = serde_json::from_value(polled_body).unwrap();
    assert_eq!(polled_page.events[0].seq, polled_seq);

    // stream=1 NDJSON 回放：after 游标 + run 过滤，wait=0 读完即断流。
    let stream_resp = get(
        &client,
        &format!(
            "{base}/v1/events?after={}&run=run-x&stream=1&wait=0",
            old_event.seq
        ),
        Some(&read_bound),
        None,
    )
    .await;
    assert_eq!(stream_resp.status().as_u16(), 200);
    assert_eq!(
        stream_resp.headers().get("content-type").unwrap(),
        "application/x-ndjson"
    );
    let stream_text = stream_resp.text().await.unwrap();
    let stream_records: Vec<EventRecord> = stream_text
        .lines()
        .filter(|line| !line.trim().is_empty())
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(
        stream_records
            .iter()
            .map(|record| record.seq)
            .collect::<Vec<_>>(),
        vec![e1.seq, e3.seq]
    );

    // stream=1 实时 NDJSON：等待期间 append + notify，客户端逐行收到后到 wait 结束关闭。
    let cursor3 = polled_seq;
    let stream_url = format!("{base}/v1/events?after={cursor3}&stream=1&wait=1");
    let stream_client = client.clone();
    let stream_key = read_bound.clone();
    let baseline_stream_waiters = handle.event_notify().receiver_count();
    let stream_handle = tokio::spawn(async move {
        let resp = get(&stream_client, &stream_url, Some(&stream_key), None).await;
        let status = resp.status().as_u16();
        let text = resp.text().await.unwrap();
        (status, text)
    });
    wait_event_waiters(&handle, baseline_stream_waiters + 1).await;
    let streamed_event = {
        let mut store = env.open_store();
        append(
            &mut store,
            profile,
            None,
            &EventPayload::RunDone(RunEventData::default()),
            &notify,
            unix_now(),
        )
        .unwrap()
    };
    handle.event_notify().notify();
    let (stream_status, streamed_text) =
        tokio::time::timeout(Duration::from_secs(3), stream_handle)
            .await
            .expect("stream finished")
            .unwrap();
    assert_eq!(stream_status, 200);
    let streamed_records: Vec<EventRecord> = streamed_text
        .lines()
        .filter(|line| !line.trim().is_empty())
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(streamed_records.len(), 1);
    assert_eq!(streamed_records[0].seq, streamed_event.seq);

    handle.shutdown_and_wait().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn http_blobs_put_get_range_idempotent_and_cross_profile() {
    let mut env = TestEnv::new("http-blobs");
    env.cas_limits = CasLimits {
        max_blob_bytes: 1024,
        profile_quota_bytes: 10 * 1024,
    };
    let profile_a = env.seed_profile("13800000041", "blob-a");
    let profile_b = env.seed_profile("13800000042", "blob-b");
    let handle = env.start().await;
    let base = handle.base_url();
    let client = http_client();
    let act_a = env.issue_key("act-a", &[ApiScope::Act], Some(profile_a));
    let read_a = env.issue_key("read-a", &[ApiScope::Read], Some(profile_a));
    let read_b = env.issue_key("read-b", &[ApiScope::Read], Some(profile_b));
    let read_unbound = env.issue_key("read-unbound", &[ApiScope::Read], None);

    let data = b"hello xxt blob range test payload";
    let sha = sha256_hex(data);
    let put_url = format!("{base}/v1/blobs/{sha}");

    let put = client
        .put(&put_url)
        .header("Authorization", format!("Bearer {act_a}"))
        .header("Content-Type", "application/octet-stream")
        .body(data.to_vec())
        .send()
        .await
        .unwrap();
    assert_eq!(put.status().as_u16(), 200);
    let put_body = response_json(put).await;
    assert_eq!(put_body["schema_version"], "xxt.blob/v1");
    assert_eq!(put_body["sha256"], sha);
    assert_eq!(put_body["bytes"], data.len() as u64);
    assert_eq!(put_body["reused"], false);
    assert!(put_body["mime"].as_str().is_some());

    let put_again = client
        .put(&put_url)
        .header("Authorization", format!("Bearer {act_a}"))
        .body(data.to_vec())
        .send()
        .await
        .unwrap();
    assert_eq!(put_again.status().as_u16(), 200);
    assert_eq!(response_json(put_again).await["reused"], true);

    // scope / 鉴权 / 跨 profile。
    let no_auth = get(&client, &put_url, None, None).await;
    assert_eq!(no_auth.status().as_u16(), 401);
    let act_get = get(&client, &put_url, Some(&act_a), None).await;
    assert_eq!(act_get.status().as_u16(), 403);
    let cross_read = get(&client, &put_url, Some(&read_b), None).await;
    assert_eq!(cross_read.status().as_u16(), 404);
    assert_eq!(error_code(&response_json(cross_read).await), "NotFound");
    let read_put = client
        .put(&put_url)
        .header("Authorization", format!("Bearer {read_a}"))
        .body(data.to_vec())
        .send()
        .await
        .unwrap();
    assert_eq!(read_put.status().as_u16(), 403);

    let full = get(&client, &put_url, Some(&read_a), None).await;
    assert_eq!(full.status().as_u16(), 200);
    assert_eq!(full.headers().get("accept-ranges").unwrap(), "bytes");
    assert_eq!(
        full.headers()
            .get("content-length")
            .unwrap()
            .to_str()
            .unwrap(),
        data.len().to_string()
    );
    assert_eq!(
        full.headers().get("etag").unwrap().to_str().unwrap(),
        format!("\"{sha}\"")
    );
    assert_eq!(full.bytes().await.unwrap().as_ref(), data);

    let (status, headers, bytes) = {
        let resp = client
            .get(&put_url)
            .header("Authorization", format!("Bearer {read_a}"))
            .header("Range", "bytes=0-4")
            .send()
            .await
            .unwrap();
        let status = resp.status().as_u16();
        let headers = resp.headers().clone();
        let bytes = resp.bytes().await.unwrap();
        (status, headers, bytes)
    };
    assert_eq!(status, 206);
    assert_eq!(
        headers.get("content-range").unwrap().to_str().unwrap(),
        format!("bytes 0-4/{}", data.len())
    );
    assert_eq!(headers.get("content-length").unwrap(), "5");
    assert_eq!(bytes.as_ref(), &data[..5]);

    let suffix = client
        .get(&put_url)
        .header("Authorization", format!("Bearer {read_a}"))
        .header("Range", "bytes=-4")
        .send()
        .await
        .unwrap();
    assert_eq!(suffix.status().as_u16(), 206);
    assert_eq!(
        suffix.bytes().await.unwrap().as_ref(),
        &data[data.len() - 4..]
    );

    let open_ended = client
        .get(&put_url)
        .header("Authorization", format!("Bearer {read_a}"))
        .header("Range", "bytes=6-")
        .send()
        .await
        .unwrap();
    assert_eq!(open_ended.status().as_u16(), 206);
    assert_eq!(open_ended.bytes().await.unwrap().as_ref(), &data[6..]);

    let unsat = client
        .get(&put_url)
        .header("Authorization", format!("Bearer {read_a}"))
        .header("Range", "bytes=99999-")
        .send()
        .await
        .unwrap();
    assert_eq!(unsat.status().as_u16(), 416);
    assert_eq!(
        unsat
            .headers()
            .get("content-range")
            .unwrap()
            .to_str()
            .unwrap(),
        format!("bytes */{}", data.len())
    );

    // 未绑定 key 缺 profile -> 400；跨 profile 的 PUT 独立命名空间。
    let missing_profile = get(&client, &put_url, Some(&read_unbound), None).await;
    assert_eq!(missing_profile.status().as_u16(), 400);
    let act_b = env.issue_key("act-b", &[ApiScope::Act], Some(profile_b));
    let put_b = client
        .put(&put_url)
        .header("Authorization", format!("Bearer {act_b}"))
        .body(data.to_vec())
        .send()
        .await
        .unwrap();
    assert_eq!(put_b.status().as_u16(), 200);
    assert_eq!(response_json(put_b).await["reused"], false);
    let b_read = get(&client, &put_url, Some(&read_b), None).await;
    assert_eq!(b_read.status().as_u16(), 200);

    // 摘要不匹配 -> 422 且不落 CAS；超单文件上限 -> 422 且清理暂存。
    let wrong_sha = sha256_hex(b"different");
    let mismatch = client
        .put(format!("{base}/v1/blobs/{wrong_sha}"))
        .header("Authorization", format!("Bearer {act_a}"))
        .body(data.to_vec())
        .send()
        .await
        .unwrap();
    assert_eq!(mismatch.status().as_u16(), 422);
    let mismatch_body = response_json(mismatch).await;
    assert_eq!(error_code(&mismatch_body), "BlobDigestMismatch");
    let missing_after = get(
        &client,
        &format!("{base}/v1/blobs/{wrong_sha}"),
        Some(&read_a),
        None,
    )
    .await;
    assert_eq!(missing_after.status().as_u16(), 404);

    let too_large_bytes = vec![b'a'; 1025];
    let too_large_sha = sha256_hex(&too_large_bytes);
    let too_large = client
        .put(format!("{base}/v1/blobs/{too_large_sha}"))
        .header("Authorization", format!("Bearer {act_a}"))
        .body(too_large_bytes)
        .send()
        .await
        .unwrap();
    assert_eq!(too_large.status().as_u16(), 422);
    assert_eq!(error_code(&response_json(too_large).await), "BlobTooLarge");

    let staging = TempRoot::new().staging_scope_dir(profile_a).unwrap();
    let leftovers: Vec<String> = std::fs::read_dir(staging)
        .map(|entries| {
            entries
                .flatten()
                .map(|entry| entry.file_name().to_string_lossy().to_string())
                .collect()
        })
        .unwrap_or_default();
    assert!(
        leftovers.is_empty(),
        "上传失败后暂存目录应清理干净：{leftovers:?}"
    );

    handle.shutdown_and_wait().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn http_blob_quota_and_idempotent_reuse() {
    let mut env = TestEnv::new("http-quota");
    env.cas_limits = CasLimits {
        max_blob_bytes: 1024,
        profile_quota_bytes: 100,
    };
    let profile = env.seed_profile("13800000043", "quota");
    let handle = env.start().await;
    let base = handle.base_url();
    let client = http_client();
    let act = env.issue_key("act", &[ApiScope::Act], Some(profile));

    let first = vec![b'x'; 60];
    let first_sha = sha256_hex(&first);
    let resp = client
        .put(format!("{base}/v1/blobs/{first_sha}"))
        .header("Authorization", format!("Bearer {act}"))
        .body(first.clone())
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status().as_u16(), 200);
    assert_eq!(response_json(resp).await["reused"], false);

    // 同一内容重传幂等，不重复计入配额。
    let reuse = client
        .put(format!("{base}/v1/blobs/{first_sha}"))
        .header("Authorization", format!("Bearer {act}"))
        .body(first.clone())
        .send()
        .await
        .unwrap();
    assert_eq!(reuse.status().as_u16(), 200);
    assert_eq!(response_json(reuse).await["reused"], true);

    let second = vec![b'y'; 60];
    let second_sha = sha256_hex(&second);
    let over = client
        .put(format!("{base}/v1/blobs/{second_sha}"))
        .header("Authorization", format!("Bearer {act}"))
        .body(second)
        .send()
        .await
        .unwrap();
    let over_status = over.status().as_u16();
    let over_body = response_json(over).await;
    assert_eq!(over_status, 409, "body={over_body}");
    assert_eq!(error_code(&over_body), "QuotaExceeded", "body={over_body}");

    // 并发 PUT 竞争剩余 40 字节：两个 30 字节并发只能成功一个，配额不得超限。
    let third = vec![b'p'; 30];
    let fourth = vec![b'q'; 30];
    let third_sha = sha256_hex(&third);
    let fourth_sha = sha256_hex(&fourth);
    let third_path = format!("{base}/v1/blobs/{third_sha}");
    let fourth_path = format!("{base}/v1/blobs/{fourth_sha}");
    let request = |path: String, bytes: Vec<u8>, key: String| async move {
        let response = http_client()
            .put(path)
            .header("Authorization", format!("Bearer {key}"))
            .body(bytes)
            .send()
            .await
            .unwrap();
        (response.status().as_u16(), response_json(response).await)
    };
    let (resp_a, resp_b) = tokio::join!(
        request(third_path, third, act.clone()),
        request(fourth_path, fourth, act.clone())
    );
    let mut statuses = vec![resp_a.0, resp_b.0];
    statuses.sort_unstable();
    assert_eq!(statuses, vec![200, 409], "a={:?} b={:?}", resp_a, resp_b);
    let rejected = if resp_a.0 == 409 {
        &resp_a.1
    } else {
        &resp_b.1
    };
    assert_eq!(error_code(rejected), "QuotaExceeded");
    let assets = TempRoot::new()
        .root()
        .join("assets")
        .join(profile.to_string());
    let mut used = 0u64;
    if let Ok(entries) = std::fs::read_dir(&assets) {
        for entry in entries.flatten() {
            used += entry.metadata().unwrap().len();
        }
    }
    assert!(used <= 100, "并发 PUT 后配额超限：{used}");

    handle.shutdown_and_wait().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn remote_client_manifest_commands_events_runs_and_blobs() {
    let mut env = TestEnv::new("remote-client");
    let profile = env.seed_profile("13800000051", "remote");
    let run = {
        let mut store = env.open_store();
        Runs::new(&mut store, &env.locations.config.notify)
            .create_or_reuse(
                CreateRun {
                    profile_id: profile,
                    kind: RunKind::Study,
                    input_digest: "remote-client-run".to_string(),
                    checkpoint: "{}".to_string(),
                },
                unix_now(),
            )
            .unwrap()
            .run
    };
    let handle = env.start().await;
    let base = handle.base_url();
    let key = env.issue_key(
        "remote-both",
        &[ApiScope::Read, ApiScope::Act],
        Some(profile),
    );

    let client = RemoteClient::new(&base, &key, None).unwrap();
    let debug = format!("{client:?}");
    assert!(!debug.contains(&key));
    assert!(debug.contains("<redacted>"));

    let manifest = client.manifest().await.unwrap();
    assert!(manifest
        .commands
        .iter()
        .any(|cmd| cmd.id == "account.login"));
    assert!(manifest.commands.iter().any(|cmd| cmd.id == "run.status"));
    // scope 精确：同时持 read+act 的 key 能看到两类命令。
    assert!(manifest.commands.iter().any(|cmd| cmd.scope == Scope::Read));
    assert!(manifest.commands.iter().any(|cmd| cmd.scope == Scope::Act));

    let schema = client.schema("run.status").await.unwrap();
    assert_eq!(schema.id, "run.status");

    let list = client.command("run.status", json!({})).await.unwrap();
    assert_eq!(list["schema_version"], "xxt.run-list/v1");
    let status = client
        .command("run.status", json!({"run": run.id}))
        .await
        .unwrap();
    assert_eq!(status["run_id"], run.id);
    assert_eq!(status["schema_version"], "xxt.job-status/v1");

    let job = client.get_run(&run.id).await.unwrap();
    assert_eq!(job.run_id, run.id);
    let missing_run = client.get_run("missing-run").await.unwrap_err();
    assert_eq!(missing_run.code(), ErrorCode::NotFound);
    assert_eq!(missing_run.http_status(), 404);

    let unknown = client.command("no.such", json!({})).await.unwrap_err();
    assert_eq!(unknown.code(), ErrorCode::UnknownCommand);
    assert_eq!(unknown.http_status(), 404);

    // events 长轮询 + NDJSON 读取。
    let now = unix_now();
    let (start_cursor, event) = {
        let mut store = env.open_store();
        let start = store.latest_event_seq(profile).unwrap();
        let event = append(
            &mut store,
            profile,
            Some(&run.id),
            &EventPayload::RunDone(RunEventData::default()),
            &env.locations.config.notify,
            now,
        )
        .unwrap();
        (start, event)
    };
    let page = client
        .events(Some(start_cursor), None, Some(0))
        .await
        .unwrap();
    assert_eq!(page.events.len(), 1);
    assert_eq!(page.events[0].seq, event.seq);
    let streamed = client
        .events_stream(Some(start_cursor), None, Some(0))
        .await
        .unwrap();
    assert_eq!(streamed.len(), 1);
    assert_eq!(streamed[0].seq, event.seq);

    // blobs：PUT -> GET 流式落盘（调用方给路径）。
    let data = b"remote client blob bytes";
    let sha = sha256_hex(data);
    let put = client.put_blob(&sha, data).await.unwrap();
    assert_eq!(put.sha256, sha);
    assert_eq!(put.bytes, data.len() as u64);
    assert!(!put.reused);
    let dest = env.dir.path.join("downloads").join("blob.bin");
    let bytes = client.get_blob(&sha, &dest).await.unwrap();
    assert_eq!(bytes, data.len() as u64);
    assert_eq!(std::fs::read(&dest).unwrap(), data);
    let missing_blob = sha256_hex(b"not uploaded");
    let err = client
        .get_blob(
            &missing_blob,
            &env.dir.path.join("downloads").join("missing.bin"),
        )
        .await
        .unwrap_err();
    assert_eq!(err.code(), ErrorCode::NotFound);
    assert!(!env.dir.path.join("downloads").join("missing.bin").exists());

    // 错误 key 还原 Auth；未绑定 key 缺 profile 还原 ProfileRequired。
    let unauthorized = RemoteClient::new(&base, "xxt_bad_key", None).unwrap();
    let err = unauthorized.manifest().await.unwrap_err();
    assert_eq!(err.code(), ErrorCode::Auth);
    assert_eq!(err.http_status(), 401);

    let unbound_key = env.issue_key("unbound-read", &[ApiScope::Read], None);
    let no_profile = RemoteClient::new(&base, &unbound_key, None).unwrap();
    let err = no_profile.events(None, None, Some(0)).await.unwrap_err();
    assert_eq!(err.code(), ErrorCode::ProfileRequired);
    assert_eq!(err.http_status(), 400);
    let with_profile = RemoteClient::new(&base, &unbound_key, Some(profile.to_string())).unwrap();
    assert!(with_profile.events(None, None, Some(0)).await.is_ok());

    handle.shutdown_and_wait().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn http_metrics_text_and_disabled_toggle() {
    let mut env = TestEnv::new("http-metrics");
    let _profile = env.seed_profile("13800000045", "metrics");
    let handle = env.start().await;
    let base = handle.base_url();
    let client = http_client();
    let key = env.issue_key("metrics-admin", &[ApiScope::Admin], None);

    // 本机回环可无鉴权读取 Prometheus 文本。
    let metrics = get(&client, &format!("{base}/metrics"), None, None).await;
    assert_eq!(metrics.status().as_u16(), 200);
    assert!(metrics.headers().get("x-xxt-request-id").is_some());
    let content_type = metrics
        .headers()
        .get("content-type")
        .unwrap()
        .to_str()
        .unwrap()
        .to_string();
    assert!(content_type.starts_with("text/plain"));
    let text = metrics.text().await.unwrap();
    assert!(text.contains("xxt_uptime_seconds "));
    assert!(text.contains("# TYPE xxt_requests_total counter"));
    assert!(text.contains("xxt_ready 1"));
    assert!(text.contains("xxt_active_connections "));
    assert!(!text.contains("13800000045"));

    // 带 admin key 同样可读。
    let metrics_admin = get(&client, &format!("{base}/metrics"), Some(&key), None).await;
    assert_eq!(metrics_admin.status().as_u16(), 200);
    assert!(metrics_admin.text().await.unwrap().contains("xxt_ready "));

    handle.shutdown_and_wait().await.unwrap();

    // metrics 关闭 -> 404 错误信封，/healthz 仍可用。
    env.metrics = false;
    let disabled_handle = env.start().await;
    let disabled_base = disabled_handle.base_url();
    let disabled = get(&client, &format!("{disabled_base}/metrics"), None, None).await;
    assert_eq!(disabled.status().as_u16(), 404);
    assert_eq!(error_code(&response_json(disabled).await), "NotFound");
    let health = get(&client, &format!("{disabled_base}/healthz"), None, None).await;
    assert_eq!(health.status().as_u16(), 200);
    disabled_handle.shutdown_and_wait().await.unwrap();
}
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn serve_single_instance_lock_conflict_release_and_graceful_shutdown() {
    let env = TestEnv::new("serve-lock");
    let first = env.start().await;
    let base = first.base_url();
    let client = http_client();
    let health = get(&client, &format!("{base}/healthz"), None, None).await;
    assert_eq!(health.status().as_u16(), 200);

    let conflict = start_serve(env.options()).await;
    let err = match conflict {
        Ok(handle) => {
            let _ = handle.shutdown_and_wait().await;
            panic!("second serve must fail while lock held");
        }
        Err(err) => err,
    };
    assert_eq!(err.code(), ErrorCode::Conflict);
    let still_alive = get(&client, &format!("{base}/healthz"), None, None).await;
    assert_eq!(still_alive.status().as_u16(), 200);

    first.shutdown_and_wait().await.unwrap();
    let second = env.start().await;
    let base2 = second.base_url();
    let health2 = get(&client, &format!("{base2}/healthz"), None, None).await;
    assert_eq!(health2.status().as_u16(), 200);
    second.shutdown_and_wait().await.unwrap();

    // 外部 shutdown future 触发优雅停机并释放锁（用信号而非固定等待）。
    let options = env.options();
    let (shutdown_tx, shutdown_rx) = tokio::sync::oneshot::channel::<()>();
    let shutdown_task = tokio::spawn(async move {
        serve_with_shutdown(options, async {
            let _ = shutdown_rx.await;
        })
        .await
    });
    tokio::task::yield_now().await;
    let _ = shutdown_tx.send(());
    tokio::time::timeout(Duration::from_secs(5), shutdown_task)
        .await
        .expect("优雅停机超时")
        .unwrap()
        .unwrap();

    let third = env.start().await;
    third.shutdown_and_wait().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn serve_startup_refuses_non_loopback_and_embeds_agent_runner() {
    let env = TestEnv::new("serve-startup");
    let mut options = env.options();
    options.listen = Some("0.0.0.0:0".parse().unwrap());
    let err = match start_serve(options).await {
        Ok(handle) => {
            let _ = handle.shutdown_and_wait().await;
            panic!("non-loopback plaintext must be refused");
        }
        Err(err) => err,
    };
    assert_eq!(err.code(), ErrorCode::ConfigInvalid);

    let mut env_agent = TestEnv::new("serve-agent");
    let profile = env_agent.seed_profile("13800000077", "agent-profile");
    env_agent.locations.config.agent.enabled = true;
    env_agent.locations.config.agent.driver = AgentDriver::Command;
    env_agent.locations.config.agent.profile = "agent-profile".to_string();
    env_agent.locations.config.agent.command.argv =
        vec![format!("xxt-missing-agent-driver-{}", process::id())];
    let err = match start_serve(env_agent.options()).await {
        Ok(handle) => {
            let _ = handle.shutdown_and_wait().await;
            panic!("missing agent driver must fail fast");
        }
        Err(err) => err,
    };
    assert_eq!(err.code(), ErrorCode::ConfigInvalid);
    assert!(err.message().contains("driver 可执行文件"));

    // 配置有效 driver：内嵌 runner 启动并在无任务环境常驻，关闭时随 shutdown 取消。
    let exe = std::env::current_exe().unwrap();
    env_agent.locations.config.agent.command.argv = vec![exe.to_string_lossy().to_string()];
    let handle = env_agent.start().await;
    let client = http_client();
    let ready = get(
        &client,
        &format!("{}/readyz", handle.base_url()),
        None,
        None,
    )
    .await;
    assert_eq!(ready.status().as_u16(), 200);
    let profile_id = profile;
    assert_eq!(
        env_agent
            .open_store()
            .profile(profile_id)
            .unwrap()
            .unwrap()
            .name,
        "agent-profile"
    );
    tokio::time::timeout(Duration::from_secs(5), handle.shutdown_and_wait())
        .await
        .expect("内嵌 agent runner 未随 shutdown 退出")
        .unwrap();

    // 锁已释放，可再次启动。
    env_agent.locations.config.agent.enabled = false;
    let again = env_agent.start().await;
    again.shutdown_and_wait().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn http_temp_clean_is_profile_scoped_and_requires_profile() {
    let mut env = TestEnv::new("temp-clean-profile");
    let profile_a = env.seed_profile("13800000081", "clean-a");
    let profile_b = env.seed_profile("13800000082", "clean-b");
    let handle = env.start().await;
    let base = handle.base_url();
    let client = http_client();
    let act = env.issue_key("act-clean", &[ApiScope::Act], None);

    let missing = post_json(
        &client,
        &format!("{base}/v1/commands/temp.clean"),
        Some(&act),
        None,
        &json!({"older_than": "1d"}),
    )
    .await;
    assert_eq!(missing.status().as_u16(), 400);
    assert_eq!(error_code(&response_json(missing).await), "ProfileRequired");

    let temp = TempRoot::new();
    let dir_a = temp.root().join("assets").join(profile_a.to_string());
    let dir_b = temp.root().join("assets").join(profile_b.to_string());
    std::fs::create_dir_all(&dir_a).unwrap();
    std::fs::create_dir_all(&dir_b).unwrap();
    let file_a = dir_a.join("old-a.bin");
    let file_b = dir_b.join("old-b.bin");
    std::fs::write(&file_a, b"old-a").unwrap();
    std::fs::write(&file_b, b"old-b").unwrap();
    let old = unix_now() - 8 * 24 * 3600;
    set_mtime(&file_a, old);
    set_mtime(&file_b, old);

    let cleaned = post_json(
        &client,
        &format!("{base}/v1/commands/temp.clean"),
        Some(&act),
        Some(&profile_a.to_string()),
        &json!({"older_than": "1d"}),
    )
    .await;
    assert_eq!(cleaned.status().as_u16(), 200);
    let body = response_json(cleaned).await;
    assert!(body["data"]["files"].as_u64().unwrap() >= 1);
    assert!(!file_a.exists(), "目标 profile 旧文件应被清理");
    assert!(file_b.exists(), "其他 profile 不得被 HTTP temp.clean 影响");

    handle.shutdown_and_wait().await.unwrap();
}

struct ReceivedRequest {
    method: String,
    path: String,
    headers: HashMap<String, String>,
    body: Vec<u8>,
}

struct WebhookReceiver {
    addr: SocketAddr,
    requests: Arc<Mutex<Vec<ReceivedRequest>>>,
    statuses: Arc<Mutex<VecDeque<u16>>>,
    task: tokio::task::JoinHandle<()>,
}

impl WebhookReceiver {
    async fn start(statuses: Vec<u16>) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let requests = Arc::new(Mutex::new(Vec::new()));
        let status_queue = Arc::new(Mutex::new(statuses.into_iter().collect::<VecDeque<u16>>()));
        let requests_task = Arc::clone(&requests);
        let statuses_task = Arc::clone(&status_queue);
        let task = tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    break;
                };
                let requests = Arc::clone(&requests_task);
                let statuses = Arc::clone(&statuses_task);
                tokio::spawn(async move {
                    let mut buffer = Vec::new();
                    let mut chunk = [0u8; 4096];
                    let header_end = loop {
                        if let Some(pos) = buffer.windows(4).position(|w| w == b"\r\n\r\n") {
                            break pos;
                        }
                        match stream.read(&mut chunk).await {
                            Ok(0) | Err(_) => return,
                            Ok(n) => buffer.extend_from_slice(&chunk[..n]),
                        }
                        if buffer.len() > 1024 * 1024 {
                            return;
                        }
                    };
                    let header_text = String::from_utf8_lossy(&buffer[..header_end]).to_string();
                    let mut lines = header_text.split("\r\n");
                    let request_line = lines.next().unwrap_or("");
                    let mut parts = request_line.split_whitespace();
                    let method = parts.next().unwrap_or("").to_string();
                    let path = parts.next().unwrap_or("").to_string();
                    let mut headers = HashMap::new();
                    for line in lines {
                        if let Some((name, value)) = line.split_once(':') {
                            headers
                                .insert(name.trim().to_ascii_lowercase(), value.trim().to_string());
                        }
                    }
                    let content_length: usize = headers
                        .get("content-length")
                        .and_then(|value| value.parse().ok())
                        .unwrap_or(0);
                    let body_start = header_end + 4;
                    while buffer.len() < body_start + content_length {
                        match stream.read(&mut chunk).await {
                            Ok(0) | Err(_) => return,
                            Ok(n) => buffer.extend_from_slice(&chunk[..n]),
                        }
                    }
                    let body = buffer[body_start..body_start + content_length].to_vec();
                    requests.lock().unwrap().push(ReceivedRequest {
                        method,
                        path,
                        headers,
                        body,
                    });
                    let status = statuses.lock().unwrap().pop_front().unwrap_or(200);
                    let reason = match status {
                        200 => "OK",
                        500 => "Internal Server Error",
                        _ => "Status",
                    };
                    let response = format!(
                        "HTTP/1.1 {status} {reason}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                    );
                    let _ = stream.write_all(response.as_bytes()).await;
                    let _ = stream.shutdown().await;
                });
            }
        });
        Self {
            addr,
            requests,
            statuses: status_queue,
            task,
        }
    }

    fn url(&self, path: &str) -> String {
        format!("http://{}{}", self.addr, path)
    }

    fn push_statuses(&self, statuses: &[u16]) {
        self.statuses
            .lock()
            .unwrap()
            .extend(statuses.iter().copied());
    }

    fn take_requests(&self) -> Vec<ReceivedRequest> {
        std::mem::take(&mut *self.requests.lock().unwrap())
    }
}

impl Drop for WebhookReceiver {
    fn drop(&mut self) {
        self.task.abort();
    }
}

fn hmac_signature(secret: &[u8], timestamp: i64, delivery_id: &str, raw_body: &[u8]) -> String {
    let mut mac = <Hmac<Sha256> as hmac::KeyInit>::new_from_slice(secret).unwrap();
    mac.update(format!("{timestamp}.{delivery_id}.").as_bytes());
    mac.update(raw_body);
    let digest = mac.finalize().into_bytes();
    let mut out = String::from("v1=");
    for byte in digest {
        use std::fmt::Write as _;
        let _ = write!(out, "{byte:02x}");
    }
    out
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn webhook_outbox_signature_retry_dead_filter_and_notify_test() {
    let receiver = WebhookReceiver::start(vec![500, 500]).await;
    let mut env = TestEnv::new("webhook");
    let profile = env.seed_profile("13800000061", "hook");
    write_webhook_config(
        &mut env,
        &receiver.url("/hook"),
        vec![EventType::RunWaiting, EventType::ChallengePending],
        2,
    );
    let notify = env.locations.config.notify.clone();
    let now = 1_700_000_000i64;
    let mut store = env.open_store();

    // 未订阅事件不入 outbox。
    let ignored = append(
        &mut store,
        profile,
        None,
        &EventPayload::RunDone(RunEventData::default()),
        &notify,
        now,
    )
    .unwrap();
    assert!(store.outbox_for_event(ignored.seq).unwrap().is_empty());

    // 订阅事件入队；一次 dispatcher 只认领一条并投递。
    let event = append(
        &mut store,
        profile,
        Some("run-hook"),
        &EventPayload::RunWaiting(RunWaitingData {
            reason: PauseKind::Manual,
            cause: None,
        }),
        &notify,
        now,
    )
    .unwrap();
    let outbox_rows = store.outbox_for_event(event.seq).unwrap();
    assert_eq!(outbox_rows.len(), 1);
    assert_eq!(outbox_rows[0].channel, "webhook:ops");
    let outbox_id = outbox_rows[0].id;

    // 第一次投递 500 -> pending 退避（初始约 1 s + 抖动，上限 1 h）。
    let report = dispatch_due(&notify, &mut store, now).await.unwrap();
    assert_eq!(report.claimed, 1);
    assert_eq!(report.retried, 1);
    let pending = store.outbox_entry(outbox_id).unwrap().unwrap();
    assert_eq!(pending.attempts, 1);
    assert_eq!(pending.lease_until, None);
    assert!(pending.next_at > now);
    assert!(pending.next_at <= now + 3);
    let error_summary = pending.last_error.clone().unwrap();
    assert_eq!(error_summary, "HTTP 500");
    assert!(error_summary.chars().count() <= 240);
    let first_signature = {
        let requests = receiver.take_requests();
        assert_eq!(requests.len(), 1);
        let request = &requests[0];
        assert_eq!(request.method, "POST");
        assert_eq!(request.path, "/hook");
        assert_eq!(request.headers["x-xxt-event"], "run.waiting");
        assert_eq!(request.headers["x-xxt-delivery"], outbox_id.to_string());
        assert_eq!(request.headers["x-xxt-timestamp"], now.to_string());
        let raw_signature = request.headers["x-xxt-signature"].clone();
        let expected = hmac_signature(
            b"whsec_test_secret\n",
            now,
            &outbox_id.to_string(),
            &request.body,
        );
        assert_eq!(raw_signature, expected);
        assert_eq!(
            raw_signature
                .as_bytes()
                .ct_eq(expected.as_bytes())
                .unwrap_u8(),
            1
        );
        // 本地签名 helper 与接收端独立复算一致。
        assert_eq!(
            sign_webhook(
                b"whsec_test_secret\n",
                now,
                &outbox_id.to_string(),
                &request.body
            )
            .unwrap(),
            expected
        );
        let body: Value = serde_json::from_slice(&request.body).unwrap();
        assert_eq!(body["schema_version"], "xxt.webhook/v1");
        assert_eq!(body["type"], "run.waiting");
        assert_eq!(body["seq"], event.seq);
        assert_eq!(body["created_at"], now);
        assert_eq!(body["profile"], profile);
        assert!(body["profile"].is_i64());
        assert_eq!(body["profile"].as_f64().unwrap().fract(), 0.0);
        assert_eq!(body["run_id"], "run-hook");
        assert_eq!(body["data"]["reason"], "manual");
        assert!(body.get("id").is_none());
        raw_signature
    };
    let _ = first_signature;

    // 到达 next_at 后第二次失败 -> 尝试次数耗尽 dead，不再重试。
    let now2 = pending.next_at;
    let report2 = dispatch_due(&notify, &mut store, now2).await.unwrap();
    assert_eq!(report2.claimed, 1);
    assert_eq!(report2.dead, 1);
    let dead = store.outbox_entry(outbox_id).unwrap().unwrap();
    assert_eq!(dead.attempts, 2);
    assert_eq!(dead.last_error.as_deref(), Some("HTTP 500"));
    assert_eq!(dead.lease_until, None);
    assert_eq!(receiver.take_requests().len(), 1);
    let report3 = dispatch_due(&notify, &mut store, now2 + 10_000)
        .await
        .unwrap();
    assert_eq!(report3.claimed, 0);
    assert!(receiver.take_requests().is_empty());

    // 通道配置被移除：事件存在但通道缺失 -> 直接 dead（不重试）。
    let orphan = append(
        &mut store,
        profile,
        None,
        &EventPayload::RunWaiting(RunWaitingData {
            reason: PauseKind::Manual,
            cause: None,
        }),
        &notify,
        now,
    )
    .unwrap();
    let orphan_id = store.outbox_for_event(orphan.seq).unwrap()[0].id;
    let empty_notify = NotifyConfig::default();
    let report = dispatch_due(&empty_notify, &mut store, now).await.unwrap();
    assert_eq!(report.dead, 1);
    let orphan_row = store.outbox_entry(orphan_id).unwrap().unwrap();
    assert_eq!(orphan_row.last_error.as_deref(), Some("通道未配置"));
    assert_eq!(orphan_row.attempts, 1);

    // 退避函数：指数、上限 1 h、带抖动；错误摘要脱敏限长。
    assert!((1..=2).contains(&retry_delay_secs(1, 0)));
    assert!((1..=2).contains(&retry_delay_secs(1, i64::MAX)));
    assert!(retry_delay_secs(10, i64::MAX) <= 3600);
    assert!(retry_delay_secs(100, i64::MAX) <= 3600);
    assert!(retry_delay_secs(12, 0) >= 2048);
    let dirty = format!("line1\r\n\t{}", "x".repeat(1000));
    let clean = sanitize_error(&dirty);
    assert!(clean.chars().count() <= 240);
    assert!(!clean.chars().any(char::is_control));
    assert!(!clean.contains('\n'));

    // notify test：直接投递一次并返回结果（不入 outbox，不重试）。
    let before_events = store.latest_event_seq(profile).unwrap();
    receiver.push_statuses(&[200]);
    let test_result = notify_test(&notify, Some("ops"), now2).await.unwrap();
    assert!(test_result.delivered);
    assert_eq!(test_result.status, Some(200));
    assert_eq!(test_result.channel, "ops");
    assert!(test_result.delivery_id.starts_with("test-"));
    assert_eq!(test_result.error, None);
    let test_requests = receiver.take_requests();
    assert_eq!(test_requests.len(), 1);
    let test_request = &test_requests[0];
    assert_eq!(
        test_request.headers["x-xxt-delivery"],
        test_result.delivery_id
    );
    assert_eq!(test_request.headers["x-xxt-event"], test_result.event_type);
    assert_eq!(
        test_request.headers["x-xxt-signature"],
        hmac_signature(
            b"whsec_test_secret\n",
            now2,
            &test_result.delivery_id,
            &test_request.body
        )
    );
    let test_body: Value = serde_json::from_slice(&test_request.body).unwrap();
    assert_eq!(test_body["schema_version"], "xxt.webhook/v1");
    assert!(test_body.get("id").is_none());
    assert!(test_body["profile"].is_i64());
    assert_eq!(store.latest_event_seq(profile).unwrap(), before_events);

    // notify test 失败只投一次并返回结果；未知通道错误。
    receiver.push_statuses(&[500]);
    let failed_test = notify_test(&notify, Some("ops"), now2).await.unwrap();
    assert!(!failed_test.delivered);
    assert_eq!(failed_test.status, Some(500));
    assert_eq!(failed_test.error.as_deref(), Some("HTTP 500"));
    assert_eq!(receiver.take_requests().len(), 1);
    assert_eq!(
        notify_test(&notify, Some("missing"), now2)
            .await
            .unwrap_err()
            .code(),
        ErrorCode::InvalidArgs
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn webhook_dispatch_retry_then_success_and_event_filter() {
    let receiver = WebhookReceiver::start(vec![500, 200]).await;
    let mut env = TestEnv::new("webhook-retry");
    let profile = env.seed_profile("13800000062", "retry");
    write_webhook_config(
        &mut env,
        &receiver.url("/hook"),
        vec![EventType::RunWaiting],
        3,
    );
    let notify = env.locations.config.notify.clone();
    let now = 1_700_000_100i64;
    let mut store = env.open_store();

    let event = append(
        &mut store,
        profile,
        None,
        &EventPayload::RunWaiting(RunWaitingData {
            reason: PauseKind::Rate,
            cause: None,
        }),
        &notify,
        now,
    )
    .unwrap();
    let outbox_id = store.outbox_for_event(event.seq).unwrap()[0].id;

    let first = dispatch_due(&notify, &mut store, now).await.unwrap();
    assert_eq!(first.claimed, 1);
    assert_eq!(first.retried, 1);
    let pending = store.outbox_entry(outbox_id).unwrap().unwrap();
    assert_eq!(pending.attempts, 1);
    assert_eq!(receiver.take_requests().len(), 1);

    let retry_at = pending.next_at;
    let second = dispatch_due(&notify, &mut store, retry_at).await.unwrap();
    assert_eq!(second.claimed, 1);
    assert_eq!(second.delivered, 1);
    let delivered = store.outbox_entry(outbox_id).unwrap().unwrap();
    assert_eq!(delivered.attempts, 2);
    assert_eq!(delivered.last_error, None);
    assert_eq!(receiver.take_requests().len(), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn background_outbox_dispatcher_delivers_pending_event() {
    let receiver = WebhookReceiver::start(vec![200]).await;
    let mut env = TestEnv::new("outbox-bg");
    let profile = env.seed_profile("13800000065", "bg");
    write_webhook_config(
        &mut env,
        &receiver.url("/hook"),
        vec![EventType::RunWaiting],
        8,
    );
    let handle = env.start().await;
    let notify = env.locations.config.notify.clone();
    let event = {
        let mut store = env.open_store();
        append(
            &mut store,
            profile,
            None,
            &EventPayload::RunWaiting(RunWaitingData {
                reason: PauseKind::Manual,
                cause: None,
            }),
            &notify,
            unix_now(),
        )
        .unwrap()
    };
    let outbox_id = env.open_store().outbox_for_event(event.seq).unwrap()[0].id;

    let deadline = std::time::Instant::now() + Duration::from_secs(3);
    loop {
        if !receiver.requests.lock().unwrap().is_empty() {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "serve outbox dispatcher 未在期限内投递"
        );
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    let delivered_deadline = std::time::Instant::now() + Duration::from_secs(2);
    loop {
        let entry = env.open_store().outbox_entry(outbox_id).unwrap().unwrap();
        if entry.state == xxt::kernel::store::OutboxState::Delivered {
            assert_eq!(entry.attempts, 1);
            assert_eq!(entry.last_error, None);
            break;
        }
        assert!(
            std::time::Instant::now() < delivered_deadline,
            "outbox 行未标记 delivered"
        );
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    let requests = receiver.take_requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].path, "/hook");
    handle.shutdown_and_wait().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn expired_delivering_outbox_lease_is_reclaimed() {
    let receiver = WebhookReceiver::start(vec![200]).await;
    let mut env = TestEnv::new("outbox-lease");
    let profile = env.seed_profile("13800000066", "lease");
    write_webhook_config(
        &mut env,
        &receiver.url("/hook"),
        vec![EventType::RunWaiting],
        4,
    );
    let notify = env.locations.config.notify.clone();
    let now = 1_700_000_200i64;
    let mut store = env.open_store();
    let event = append(
        &mut store,
        profile,
        None,
        &EventPayload::RunWaiting(RunWaitingData {
            reason: PauseKind::Manual,
            cause: None,
        }),
        &notify,
        now,
    )
    .unwrap();
    let outbox_id = store.outbox_for_event(event.seq).unwrap()[0].id;

    // 模拟崩溃时留下的 delivering 租约。
    let claimed = store.claim_outbox(now, 30, 1).unwrap();
    assert_eq!(claimed.len(), 1);
    assert_eq!(claimed[0].id, outbox_id);
    assert_eq!(
        claimed[0].state,
        xxt::kernel::store::OutboxState::Delivering
    );
    assert_eq!(claimed[0].attempts, 1);

    // 租约未过期：不能重领。
    let none = dispatch_due(&notify, &mut store, now + 1).await.unwrap();
    assert_eq!(none.claimed, 0);
    assert!(receiver.take_requests().is_empty());

    // 租约过期：启动/下一轮 claim 回收并重投成功。
    let recovered = dispatch_due(&notify, &mut store, now + 31).await.unwrap();
    assert_eq!(recovered.claimed, 1);
    assert_eq!(recovered.delivered, 1);
    let entry = store.outbox_entry(outbox_id).unwrap().unwrap();
    assert_eq!(entry.state, xxt::kernel::store::OutboxState::Delivered);
    assert_eq!(entry.attempts, 2);
    assert_eq!(receiver.take_requests().len(), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn worker_supervisor_recovers_stale_running_and_due_waiting_runs() {
    let mut env = TestEnv::new("worker-recovery");
    let profile = env.seed_profile("13800000067", "recover");
    let now = unix_now();
    let (stale_run, waiting_run) = {
        let mut store = env.open_store();
        let mut runs = Runs::new(&mut store, &env.locations.config.notify);
        let stale = runs
            .create_or_reuse(
                CreateRun {
                    profile_id: profile,
                    kind: RunKind::Materialize,
                    input_digest: "stale-run-digest".to_string(),
                    checkpoint: "{}".to_string(),
                },
                now,
            )
            .unwrap()
            .run;
        let waiting = runs
            .create_or_reuse(
                CreateRun {
                    profile_id: profile,
                    kind: RunKind::Materialize,
                    input_digest: "waiting-run-digest".to_string(),
                    checkpoint: "{}".to_string(),
                },
                now,
            )
            .unwrap()
            .run;
        (stale, waiting)
    };
    {
        let conn = rusqlite::Connection::open(env.locations.db_file()).unwrap();
        conn.execute(
            "UPDATE runs SET lease_owner = 'dead-worker', lease_until = ?1 WHERE id = ?2",
            rusqlite::params![now - 10, stale_run.id],
        )
        .unwrap();
        conn.execute(
            "UPDATE runs SET state = 'waiting', waiting_reason = 'window', not_before = ?1,
                              lease_owner = NULL, lease_until = NULL
             WHERE id = ?2",
            rusqlite::params![now - 5, waiting_run.id],
        )
        .unwrap();
    }
    let read_key = env.issue_key("worker-read", &[ApiScope::Read], Some(profile));
    let handle = env.start().await;
    let base = handle.base_url();
    let client = http_client();

    let deadline = std::time::Instant::now() + Duration::from_secs(4);
    let mut stale_state = String::new();
    let mut waiting_state = String::new();
    loop {
        for (run_id, slot) in [
            (&stale_run.id, &mut stale_state),
            (&waiting_run.id, &mut waiting_state),
        ] {
            let resp = get(
                &client,
                &format!("{base}/v1/runs/{run_id}"),
                Some(&read_key),
                None,
            )
            .await;
            if resp.status().as_u16() == 200 {
                let body = response_json(resp).await;
                *slot = body["state"].as_str().unwrap_or_default().to_string();
            }
        }
        if stale_state == "failed" && waiting_state == "failed" {
            break;
        }
        if std::time::Instant::now() >= deadline {
            panic!(
                "supervisor 未在期限内恢复 run：stale={stale_state:?}, waiting={waiting_state:?}"
            );
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    handle.shutdown_and_wait().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn http_metrics_include_latency_histogram_and_runs_gauge() {
    let mut env = TestEnv::new("http-metrics-obs");
    let profile = env.seed_profile("13800000077", "obs-metrics");
    let handle = env.start().await;
    let base = handle.base_url();
    let client = http_client();

    // 造一个 running run，验证 scrape 时按状态统计。
    {
        let mut store = env.open_store();
        let created = Runs::new(&mut store, &env.locations.config.notify)
            .create_or_reuse(
                CreateRun {
                    profile_id: profile,
                    kind: RunKind::Study,
                    input_digest: "serve-obs-digest".to_string(),
                    checkpoint: "{}".to_string(),
                },
                unix_now(),
            )
            .unwrap();
        assert!(created.created);
    }

    let health = get(&client, &format!("{base}/healthz"), None, None).await;
    assert_eq!(health.status().as_u16(), 200);
    let missing = get(&client, &format!("{base}/nope"), None, None).await;
    assert_eq!(missing.status().as_u16(), 404);

    let metrics = get(&client, &format!("{base}/metrics"), None, None).await;
    assert_eq!(metrics.status().as_u16(), 200);
    let text = metrics.text().await.unwrap();

    // 既有固定计数器保持兼容。
    assert!(text.contains("# TYPE xxt_requests_total counter"));
    assert!(text.contains("xxt_ready 1"));

    // HTTP 延迟直方图：固定低基数标签 + 桶/和/计数。
    assert!(text.contains("# TYPE xxt_http_request_duration_seconds histogram"));
    assert!(text.contains("xxt_http_request_duration_seconds_bucket{method=\"GET\",route=\"healthz\",status_class=\"2xx\",le=\"+Inf\"}"));
    assert!(text.contains("xxt_http_request_duration_seconds_sum{method=\"GET\",route=\"healthz\",status_class=\"2xx\"}"));
    assert!(text.contains("xxt_http_request_duration_seconds_count{method=\"GET\",route=\"healthz\",status_class=\"2xx\"}"));
    assert!(text.contains(
        "xxt_http_requests_total{method=\"GET\",route=\"healthz\",status_class=\"2xx\"}"
    ));
    assert!(text.contains("xxt_http_request_duration_seconds_count{method=\"GET\",route=\"other\",status_class=\"4xx\"}"));

    // Prometheus 文本结构校验：每个直方图桶都有 le 标签，且存在 +Inf 桶。
    let bucket_lines: Vec<&str> = text
        .lines()
        .filter(|line| line.starts_with("xxt_http_request_duration_seconds_bucket{"))
        .collect();
    assert!(!bucket_lines.is_empty());
    for line in &bucket_lines {
        assert!(line.contains("le=\""), "桶缺 le 标签：{line}");
        assert!(line.split(' ').next_back().unwrap().parse::<u64>().is_ok());
    }

    // runs 状态 gauge 在 scrape 时由 Store 计算，不漂移。
    assert!(text.contains("# TYPE xxt_runs gauge"));
    assert!(text.contains("xxt_runs{state=\"running\"} 1"));
    assert!(text.contains("xxt_runs{state=\"waiting\"} 0"));
    assert!(text.contains("xxt_runs{state=\"done\"} 0"));
    assert!(text.contains("xxt_runs{state=\"failed\"} 0"));
    assert!(!text.contains("13800000077"));

    handle.shutdown_and_wait().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn http_events_stream_wait_zero_replays_every_page_without_gaps() {
    let mut env = TestEnv::new("http-events-stream-pages");
    let profile = env.seed_profile("13800000033", "events-pages");
    let handle = env.start().await;
    let base = handle.base_url();
    let client = http_client();
    let read_bound = env.issue_key("read-events-pages", &[ApiScope::Read], Some(profile));
    let notify = env.locations.config.notify.clone();
    let now = unix_now();

    let (all_seqs, matching_seqs) = {
        let mut store = env.open_store();
        let mut all = Vec::new();
        let mut matching = Vec::new();
        for index in 0..150 {
            let run_id = if index % 3 == 0 {
                Some("run_page")
            } else {
                Some("run_other")
            };
            let event = append(
                &mut store,
                profile,
                run_id,
                &EventPayload::RunDone(RunEventData::default()),
                &notify,
                now,
            )
            .unwrap();
            all.push(event.seq);
            if run_id == Some("run_page") {
                matching.push(event.seq);
            }
        }
        (all, matching)
    };
    assert_eq!(all_seqs.len(), 150);
    assert_eq!(matching_seqs.len(), 50);

    let parse_seqs = |text: &str| -> Vec<i64> {
        text.lines()
            .filter(|line| !line.trim().is_empty())
            .map(|line| {
                let record: EventRecord = serde_json::from_str(line).unwrap();
                record.seq
            })
            .collect()
    };

    let response = get(
        &client,
        &format!("{base}/v1/events?after=0&stream=1&wait=0"),
        Some(&read_bound),
        None,
    )
    .await;
    assert_eq!(response.status().as_u16(), 200);
    let seqs = parse_seqs(&response.text().await.unwrap());
    assert_eq!(seqs, all_seqs, "wait=0 流式回放应无遗漏无重复");

    let filtered = get(
        &client,
        &format!("{base}/v1/events?after=0&run=run_page&stream=1&wait=0"),
        Some(&read_bound),
        None,
    )
    .await;
    assert_eq!(filtered.status().as_u16(), 200);
    let filtered_seqs = parse_seqs(&filtered.text().await.unwrap());
    assert_eq!(filtered_seqs, matching_seqs, "run 过滤分页应完整");

    handle.shutdown_and_wait().await.unwrap();
}

#[tokio::test]
async fn slow_command_body_does_not_block_concurrent_requests_or_hold_store() {
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
    let mut env = TestEnv::new("slow-body");
    let profile_id = env.seed_profile("13800001201", "slow-body");
    let read_key = env.issue_key("slow-read", &[ApiScope::Read], Some(profile_id));
    let handle = env.start().await;
    let addr = handle.addr();
    let base = format!("http://{addr}");
    let mut stream = tokio::net::TcpStream::connect(addr).await.unwrap();
    let head = format!(
        "POST /v1/commands/course.download HTTP/1.1\r\nHost: {addr}\r\nAuthorization: Bearer {read_key}\r\nContent-Type: application/json\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{{"
    );
    stream.write_all(head.as_bytes()).await.unwrap();
    stream.flush().await.unwrap();

    // 慢 body 尚未结束时，其他请求仍应立即得到响应。
    let client = http_client();
    let started = tokio::time::Instant::now();
    let concurrent = tokio::time::timeout(
        Duration::from_secs(2),
        post_json(
            &client,
            &format!("{base}/v1/commands/course.download"),
            Some(&read_key),
            None,
            &json!({}),
        ),
    )
    .await
    .expect("慢 body 不应阻塞其他命令请求");
    assert_eq!(concurrent.status().as_u16(), 400);
    assert!(started.elapsed() < Duration::from_secs(2));

    stream.write_all(b"}").await.unwrap();
    stream.flush().await.unwrap();
    let mut response = Vec::new();
    tokio::time::timeout(Duration::from_secs(2), stream.read_to_end(&mut response))
        .await
        .expect("补全 body 后应完成响应")
        .unwrap();
    let text = String::from_utf8_lossy(&response);
    assert!(text.starts_with("HTTP/1.1 400"), "{text}");
    handle.shutdown_and_wait().await.unwrap();
}

async fn raw_command_response(
    addr: std::net::SocketAddr,
    path: &str,
    key: &str,
    profile: Option<&str>,
    content_length: usize,
    initial_body: &[u8],
) -> String {
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
    let stream = tokio::net::TcpStream::connect(addr).await.unwrap();
    let (mut reader, mut writer) = stream.into_split();
    let reader_task = tokio::spawn(async move {
        let mut response = Vec::new();
        let mut buf = [0u8; 4096];
        loop {
            let read = tokio::time::timeout(Duration::from_secs(3), reader.read(&mut buf))
                .await
                .expect("profile 错误应在读取慢/超限 body 前返回");
            let read = match read {
                Ok(read) => read,
                Err(_) if !response.is_empty() => break,
                Err(err) => panic!("读取响应失败：{err}"),
            };
            if read == 0 {
                break;
            }
            response.extend_from_slice(&buf[..read]);
            let text = String::from_utf8_lossy(&response);
            if let Some((head, body)) = text.split_once("\r\n\r\n") {
                let content_length = head
                    .lines()
                    .find_map(|line| {
                        let lower = line.to_ascii_lowercase();
                        lower
                            .strip_prefix("content-length:")
                            .and_then(|value| value.trim().parse::<usize>().ok())
                    })
                    .unwrap_or(0);
                if body.len() >= content_length && content_length > 0 {
                    break;
                }
            }
        }
        response
    });
    tokio::task::yield_now().await;
    let mut head =
        format!("POST {path} HTTP/1.1\r\nHost: {addr}\r\nAuthorization: Bearer {key}\r\n");
    if let Some(profile) = profile {
        head.push_str(&format!("X-XXT-Profile: {profile}\r\n"));
    }
    head.push_str(&format!(
        "Content-Type: application/json\r\nContent-Length: {content_length}\r\n\r\n"
    ));
    let mut request = head.into_bytes();
    request.extend_from_slice(initial_body);
    writer.write_all(&request).await.unwrap();
    writer.flush().await.unwrap();
    let response = reader_task.await.unwrap();
    String::from_utf8_lossy(&response).to_string()
}

#[tokio::test]
async fn profile_errors_return_before_slow_or_oversized_body() {
    let mut env = TestEnv::new("profile-before-body");
    let profile_a = env.seed_profile("13800001202", "alpha");
    let _dup_a = env.seed_profile("13800001203", "dup-name");
    let _dup_b = env.seed_profile("13800001204", "dup-name");
    let read_bound = env.issue_key("bound", &[ApiScope::Read], Some(profile_a));
    let read_unbound = env.issue_key("unbound", &[ApiScope::Read], None);
    let act_unbound = env.issue_key("act-unbound", &[ApiScope::Act], None);
    let handle = env.start().await;
    let addr = handle.addr();

    // 绑定 key 的非数字 header 不匹配：Forbidden 且不等待慢 body（仅声明 Content-Length 而不发送）。
    let forbidden = raw_command_response(
        addr,
        "/v1/commands/course.download",
        &read_bound,
        Some("wrong-name"),
        100,
        b"",
    )
    .await;
    assert!(forbidden.starts_with("HTTP/1.1 403"), "{forbidden}");
    assert!(forbidden.contains("Forbidden"), "{forbidden}");

    // 未绑定 key 指向不存在的 profile：NotFound 且不等待慢 body。
    let missing = raw_command_response(
        addr,
        "/v1/commands/course.download",
        &read_unbound,
        Some("missing-name"),
        100,
        b"",
    )
    .await;
    assert!(missing.starts_with("HTTP/1.1 404"), "{missing}");
    assert!(missing.contains("NotFound"), "{missing}");

    // 未绑定 key 指向重名 profile：AmbiguousTarget 且不等待慢 body。
    let ambiguous = raw_command_response(
        addr,
        "/v1/commands/course.download",
        &read_unbound,
        Some("dup-name"),
        100,
        b"",
    )
    .await;
    assert!(ambiguous.contains("AmbiguousTarget"), "{ambiguous}");

    // 超限 body 同时 profile 不匹配时，仍先返回 profile 错误而非 InvalidArgs。
    let oversized_body = vec![b'{'; 1024 * 1024 + 1];
    let oversized = raw_command_response(
        addr,
        "/v1/commands/course.download",
        &read_bound,
        Some("wrong-name"),
        oversized_body.len(),
        &oversized_body,
    )
    .await;
    assert!(oversized.starts_with("HTTP/1.1 403"), "{oversized}");
    assert!(!oversized.contains("InvalidArgs"), "{oversized}");

    // 不依赖数据库即可判定的错误（未绑定 key 缺少必填 profile）同样先于慢 body 返回。
    let required = raw_command_response(
        addr,
        "/v1/commands/account.login",
        &act_unbound,
        None,
        100,
        b"",
    )
    .await;
    assert!(required.starts_with("HTTP/1.1 400"), "{required}");
    assert!(required.contains("ProfileRequired"), "{required}");

    handle.shutdown_and_wait().await.unwrap();
}
