//! `xxt serve` 的 HTTP/1 服务面（设计 §5.9）：hyper 1 直接实现，不引入 web 框架。
//!
//! 鉴权使用 `Authorization: Bearer <key>`，scope 与 key 的 `scopes` 精确匹配；每 key
//! 令牌桶限流；所有响应附 `X-XXT-Request-Id`；错误统一为 `xxt.error/v1` 信封与 §5.6
//! 的 HTTP 状态映射。请求 body 不写日志；`/v1/blobs` 上传流式落临时文件后入 CAS。

use std::collections::HashMap;
use std::convert::Infallible;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use http_body_util::BodyExt as _;
use hyper::body::Bytes;
use hyper::service::service_fn;
use hyper::{Method, Request, Response, StatusCode};
use hyper_util::rt::{TokioIo, TokioTimer};
use serde_json::{json, Value};
use tokio::net::TcpListener;
use tokio::sync::{watch, Semaphore};

use xxt_core::contract::v2::manifest::{Manifest, ManifestCommand, Scope};
use xxt_core::contract::v2::{ErrorCode, EventsPage, EventsVersion, ManifestVersion, NextStep};

use crate::kernel::cas::{Cas, CasLimits};
use crate::kernel::config::Config;
use crate::kernel::dispatcher::{CommandRequest, Context, Dispatcher, InvocationSource};
use crate::kernel::error::KernelError;
use crate::kernel::events::{event_record, EventNotify};
use crate::kernel::metrics::{Metrics, RunStateCounts};
use crate::kernel::runs::Runs;
use crate::kernel::services::RuntimeServices;
use crate::kernel::store::{ApiKey, ApiScope, Store};
use crate::kernel::temp::TempRoot;
use crate::kernel::{random_hex, unix_now, SystemClock};
use crate::packs::control::{
    EVENTS_PAGE_LIMIT, EVENTS_RETENTION_DAYS, EVENTS_RETENTION_ROWS, EVENTS_RETENTION_SECS,
    EVENTS_WAIT_DEFAULT_SECS, EVENTS_WAIT_MAX_SECS,
};
use crate::serve::body::{byte_channel, file_stream, ServeBody};
use crate::serve::keys::{allows_scope, authenticate_key};

/// 命令 JSON 请求体上限（1 MiB）；blob 上传另按 200 MiB 流式限制。
pub const MAX_COMMAND_BODY_BYTES: usize = 1024 * 1024;
/// 事件长轮询的 DB 兜底轮询间隔（毫秒）；正常由共享 `EventNotify` 唤醒。
const EVENTS_POLL_MILLIS: u64 = 100;
/// HTTP 停机时等待在途连接的最长时间（秒）。
const CONNECTION_DRAIN_SECS: u64 = 2;
/// 同时服务的 HTTP 连接上限；超出返回 503 + Retry-After。
const MAX_CONCURRENT_CONNECTIONS: usize = 64;
/// 读取完整请求头的超时（秒），防慢连接长期占用。
const HEADER_READ_TIMEOUT_SECS: u64 = 10;
/// 命令 JSON 请求体读取总超时（秒）。
const COMMAND_BODY_TIMEOUT_SECS: u64 = 15;
/// blob 上传请求体读取总超时（秒）。
const UPLOAD_TOTAL_TIMEOUT_SECS: u64 = 300;

struct Bucket {
    tokens: f64,
    last: Instant,
}

struct RateLimiter {
    rate_per_min: f64,
    capacity: f64,
    buckets: HashMap<String, Bucket>,
}

impl RateLimiter {
    fn new(rate_per_min: u32) -> Self {
        let rate = f64::from(rate_per_min.max(1));
        Self {
            rate_per_min: rate,
            capacity: rate,
            buckets: HashMap::new(),
        }
    }

    /// 成功消费一个令牌返回 `Ok(())`；否则返回建议的 `Retry-After` 秒数。
    fn check(&mut self, key_id: &str, now: Instant) -> Result<(), u32> {
        let refill_per_sec = self.rate_per_min / 60.0;
        let bucket = self
            .buckets
            .entry(key_id.to_string())
            .or_insert_with(|| Bucket {
                tokens: self.capacity,
                last: now,
            });
        let elapsed = now.saturating_duration_since(bucket.last).as_secs_f64();
        bucket.last = now;
        bucket.tokens = (bucket.tokens + elapsed * refill_per_sec).min(self.capacity);
        if bucket.tokens >= 1.0 {
            bucket.tokens -= 1.0;
            Ok(())
        } else {
            let missing = 1.0 - bucket.tokens;
            let wait_secs = (missing / refill_per_sec).ceil().max(1.0) as u32;
            Err(wait_secs)
        }
    }
}

/// HTTP 层共享状态。
pub(crate) struct HttpState {
    pub(crate) db_path: PathBuf,
    pub(crate) temp: TempRoot,
    pub(crate) config: Config,
    pub(crate) services: Arc<RuntimeServices>,
    pub(crate) dispatcher: Arc<Dispatcher>,
    pub(crate) cas: Cas,
    pub(crate) events: Arc<EventNotify>,
    pub(crate) ready: Arc<AtomicBool>,
    pub(crate) metrics_enabled: bool,
    limiter: Mutex<RateLimiter>,
    metrics: Arc<Metrics>,
    run_state_counts: Mutex<RunStateCounts>,
}

impl HttpState {
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn new(
        db_path: PathBuf,
        temp: TempRoot,
        config: Config,
        services: Arc<RuntimeServices>,
        dispatcher: Arc<Dispatcher>,
        cas_limits: CasLimits,
        events: Arc<EventNotify>,
        ready: Arc<AtomicBool>,
        metrics_enabled: bool,
    ) -> Self {
        let rate = RateLimiter::new(config.limits.api_rate_per_min);
        let cas = Cas::with_limits(temp.clone(), cas_limits);
        let metrics = services.gate.metrics();
        Self {
            db_path,
            temp,
            config,
            services,
            dispatcher,
            cas,
            events,
            ready,
            metrics_enabled,
            limiter: Mutex::new(rate),
            metrics,
            run_state_counts: Mutex::new(RunStateCounts::default()),
        }
    }

    fn check_rate(&self, key: &ApiKey) -> Result<(), KernelError> {
        let mut limiter = self
            .limiter
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Err(after_s) = limiter.check(&key.id, Instant::now()) {
            self.metrics.inc_rate_limited();
            return Err(
                KernelError::new(ErrorCode::RateLimited, "请求超过该 API key 的速率上限")
                    .with_next(NextStep::Retry { after_s })
                    .with_details(json!({ "retry_after_s": after_s })),
            );
        }
        Ok(())
    }
}

/// 启动 HTTP 监听循环；收到 shutdown 后停止接受新连接，短暂等待在途连接后退出。
pub(crate) async fn run_http_server(
    listener: TcpListener,
    state: Arc<HttpState>,
    mut shutdown: watch::Receiver<bool>,
) -> Result<(), KernelError> {
    let mut connections: tokio::task::JoinSet<()> = tokio::task::JoinSet::new();
    let connection_limit = Arc::new(Semaphore::new(MAX_CONCURRENT_CONNECTIONS));
    loop {
        tokio::select! {
            _ = wait_shutdown(&mut shutdown) => break,
            accepted = listener.accept() => {
                match accepted {
                    Ok((stream, peer)) => {
                        let state = Arc::clone(&state);
                        let mut conn_shutdown = shutdown.clone();
                        match Arc::clone(&connection_limit).try_acquire_owned() {
                            Ok(permit) => {
                                let metrics = &state.metrics;
                                metrics.connection_opened();
                                let active = ActiveGuard {
                                    state: Arc::clone(&state),
                                };
                                connections.spawn(async move {
                                    let _permit = permit;
                                    let _active = active;
                                    let io = TokioIo::new(stream);
                                    let svc = service_fn(move |req: Request<hyper::body::Incoming>| {
                                        let state = Arc::clone(&state);
                                        async move { handle_request(state, peer, req).await }
                                    });
                                    let mut connection = Box::pin(
                                        hyper::server::conn::http1::Builder::new()
                                            .timer(TokioTimer::new())
                                            .header_read_timeout(Duration::from_secs(
                                                HEADER_READ_TIMEOUT_SECS,
                                            ))
                                            .serve_connection(io, svc),
                                    );
                                    tokio::select! {
                                        _ = connection.as_mut() => {}
                                        _ = wait_shutdown(&mut conn_shutdown) => {
                                            connection.as_mut().graceful_shutdown();
                                            let _ = connection.await;
                                        }
                                    }
                                });
                            }
                            Err(_) => {
                                state.metrics.inc_errors();
                                tokio::spawn(async move {
                                    use tokio::io::AsyncWriteExt as _;
                                    let mut stream = stream;
                                    let response = overload_http_response();
                                    let _ = tokio::time::timeout(
                                        Duration::from_secs(2),
                                        stream.write_all(response.as_bytes()),
                                    )
                                    .await;
                                    let _ = stream.shutdown().await;
                                });
                            }
                        }
                    }
                    Err(err) => {
                        tracing::warn!(error = %err, "xxt serve accept 失败");
                        tokio::time::sleep(Duration::from_millis(50)).await;
                    }
                }
            }
            Some(_) = connections.join_next(), if !connections.is_empty() => {}
        }
    }
    // 优雅停机：不立刻丢下在途响应，限时等待后中止。
    let wait = Duration::from_secs(CONNECTION_DRAIN_SECS);
    let deadline = tokio::time::Instant::now() + wait;
    loop {
        if connections.is_empty() {
            break;
        }
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            connections.abort_all();
            while connections.join_next().await.is_some() {}
            break;
        }
        match tokio::time::timeout(remaining, connections.join_next()).await {
            Ok(Some(_)) => {}
            Ok(None) => break,
            Err(_) => {
                connections.abort_all();
                while connections.join_next().await.is_some() {}
                break;
            }
        }
    }
    Ok(())
}

struct ActiveGuard {
    state: Arc<HttpState>,
}

impl Drop for ActiveGuard {
    fn drop(&mut self) {
        self.state.metrics.connection_closed();
    }
}

/// 连接数超限时的最小 HTTP/1.1 503 响应（仍带错误信封、Retry-After 与 request id）。
fn overload_http_response() -> String {
    use crate::kernel::error::NextStep;
    let err = KernelError::new(ErrorCode::Interrupted, "HTTP 连接数已达上限")
        .with_next(NextStep::Retry { after_s: 1 });
    let body = serde_json::to_vec(&err.envelope()).unwrap_or_else(|_| b"{}".to_vec());
    let mut out = format!(
        "HTTP/1.1 503 Service Unavailable\r\nContent-Type: application/json\r\nContent-Length: {}\r\nRetry-After: 1\r\nX-XXT-Request-Id: {}\r\nConnection: close\r\n\r\n",
        body.len(),
        random_hex(16)
    );
    out.push_str(&String::from_utf8_lossy(&body));
    out
}

async fn wait_shutdown(rx: &mut watch::Receiver<bool>) {
    if *rx.borrow() {
        return;
    }
    loop {
        if rx.changed().await.is_err() {
            return;
        }
        if *rx.borrow() {
            return;
        }
    }
}

fn route_label(path: &str) -> &'static str {
    if path == "/healthz" {
        return "healthz";
    }
    if path == "/readyz" {
        return "readyz";
    }
    if path == "/metrics" {
        return "metrics";
    }
    if path == "/v1/manifest" {
        return "manifest";
    }
    if path == "/v1/events" {
        return "events";
    }
    if path.starts_with("/v1/schema/") {
        return "schema";
    }
    if path.starts_with("/v1/commands/") {
        return "command";
    }
    if path.starts_with("/v1/runs/") {
        return "run";
    }
    if path.starts_with("/v1/blobs/") {
        return "blob";
    }
    "other"
}

/// scrape 时读 runs 状态计数的锁等待上限，与 Store 连接配置一致（毫秒）。
const RUN_STATE_READ_BUSY_TIMEOUT_MS: u64 = 5000;

/// scrape 时读 runs 状态计数；读失败向上传递，由调用方保留上次成功值。
fn read_run_state_counts(db_path: &Path) -> Result<RunStateCounts, rusqlite::Error> {
    let mut counts = RunStateCounts::default();
    let conn =
        rusqlite::Connection::open_with_flags(db_path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    conn.busy_timeout(Duration::from_millis(RUN_STATE_READ_BUSY_TIMEOUT_MS))?;
    let mut stmt = conn.prepare("SELECT state, COUNT(*) FROM runs GROUP BY state")?;
    let rows = stmt.query_map([], |row| {
        Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?))
    })?;
    for row in rows {
        let (state, count) = row?;
        counts.add(&state, count.max(0) as u64);
    }
    Ok(counts)
}

/// 读取 runs 状态计数并更新缓存；失败时写安全 warn 并沿用上一次成功值。
fn cached_run_state_counts(cache: &Mutex<RunStateCounts>, db_path: &Path) -> RunStateCounts {
    match read_run_state_counts(db_path) {
        Ok(counts) => {
            *cache
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner()) = counts;
            counts
        }
        Err(err) => {
            tracing::warn!(error = %err, "读取 runs 状态计数失败，沿用上次成功值");
            *cache
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
        }
    }
}

/// `/readyz` 的轻量 DB 健康探测：只读打开并检查 `SELECT 1` 与 `user_version`，
/// 不重跑 `Store::open` 的连接级 PRAGMA/迁移，也不创建缺失的库文件。
fn check_db_health_readonly(db_path: &Path) -> Result<(), KernelError> {
    const BUSY_TIMEOUT_MS: u64 = 2_000;
    let conn = rusqlite::Connection::open_with_flags(
        db_path,
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .map_err(|err| KernelError::internal(format!("打开数据库失败：{err}")))?;
    conn.busy_timeout(Duration::from_millis(BUSY_TIMEOUT_MS))
        .map_err(|err| KernelError::internal(format!("设置 busy_timeout 失败：{err}")))?;
    conn.query_row("SELECT 1", [], |row| row.get::<_, i64>(0))
        .map_err(|err| KernelError::internal(format!("数据库健康检查失败：{err}")))?;
    let version: i32 = conn
        .pragma_query_value(None, "user_version", |row| row.get(0))
        .map_err(|err| KernelError::internal(format!("读取 schema 版本失败：{err}")))?;
    if version != crate::kernel::store::schema::SCHEMA_VERSION {
        return Err(KernelError::internal(format!(
            "数据库 schema 版本不匹配：{version}"
        )));
    }
    Ok(())
}

async fn handle_request(
    state: Arc<HttpState>,
    peer: SocketAddr,
    req: Request<hyper::body::Incoming>,
) -> Result<Response<ServeBody>, Infallible> {
    let request_id = random_hex(16);
    let started = Instant::now();
    let method = req.method().clone();
    let path = req.uri().path().to_string();
    let query = req.uri().query().unwrap_or("").to_string();

    let mut response = match route(&state, req, peer, &method, &path, &query).await {
        Ok(response) => response,
        Err(err) => error_response(&err),
    };
    let status = response.status();
    state.metrics.record_http_request(
        method.as_str(),
        route_label(&path),
        status.as_u16(),
        started.elapsed(),
    );
    if let Ok(value) = hyper::header::HeaderValue::from_str(&request_id) {
        response.headers_mut().insert("x-xxt-request-id", value);
    }
    Ok(response)
}

async fn route(
    state: &Arc<HttpState>,
    req: Request<hyper::body::Incoming>,
    peer: SocketAddr,
    method: &Method,
    path: &str,
    query: &str,
) -> Result<Response<ServeBody>, KernelError> {
    if path == "/healthz" {
        if method != Method::GET {
            return Ok(method_not_allowed());
        }
        return json_response(StatusCode::OK, &json!({ "ok": true, "status": "ok" }));
    }
    if path == "/readyz" {
        if method != Method::GET {
            return Ok(method_not_allowed());
        }
        // ready 标志由后台角色监控维护；同时探测 DB 健康，避免进程存活但库不可用时仍报 200。
        let flag_ready = state.ready.load(Ordering::SeqCst);
        let db_ready = if flag_ready {
            check_db_health_readonly(&state.db_path).is_ok()
        } else {
            false
        };
        let ready = flag_ready && db_ready;
        let status = if ready {
            StatusCode::OK
        } else {
            StatusCode::SERVICE_UNAVAILABLE
        };
        return json_response(status, &json!({ "ok": ready, "ready": ready }));
    }
    if path == "/metrics" {
        return metrics_route(state, &req, peer, method).await;
    }
    if !path.starts_with("/v1/") {
        return Err(KernelError::new(ErrorCode::NotFound, "未知路径"));
    }

    let key = authenticate_request(state, req.headers())?;
    state.check_rate(&key)?;

    if path == "/v1/manifest" {
        if method != Method::GET {
            return Err(KernelError::new(ErrorCode::Usage, "manifest 只支持 GET"));
        }
        let all = state.dispatcher.registry().manifest();
        let commands: Vec<ManifestCommand> = all
            .commands
            .into_iter()
            .filter(|command| allows_scope(&key, command.scope))
            .collect();
        let manifest = Manifest {
            schema_version: ManifestVersion,
            commands,
        };
        return json_response(StatusCode::OK, &manifest);
    }

    if let Some(id) = path.strip_prefix("/v1/schema/") {
        if method != Method::GET {
            return Err(KernelError::new(ErrorCode::Usage, "schema 只支持 GET"));
        }
        if id.is_empty() || id.contains('/') {
            return Err(KernelError::unknown_command(id));
        }
        let registry = state.dispatcher.registry();
        let Some(spec) = registry.lookup(id) else {
            return Err(KernelError::unknown_command(id));
        };
        if !allows_scope(&key, spec.meta().scope) {
            return Err(KernelError::new(
                ErrorCode::Forbidden,
                format!("API key 的作用域不能查看命令 {id} 的 schema"),
            ));
        }
        let doc = registry
            .schema(id)
            .ok_or_else(|| KernelError::unknown_command(id))?;
        return json_response(StatusCode::OK, &doc);
    }

    if let Some(id) = path.strip_prefix("/v1/commands/") {
        if method != Method::POST {
            return Err(KernelError::new(ErrorCode::Usage, "命令端点只支持 POST"));
        }
        return command_route(state, req, &key, id).await;
    }

    if path == "/v1/events" {
        if method != Method::GET {
            return Err(KernelError::new(ErrorCode::Usage, "events 只支持 GET"));
        }
        return events_route(state, req, &key, query).await;
    }

    if let Some(run_id) = path.strip_prefix("/v1/runs/") {
        if method != Method::GET {
            return Err(KernelError::new(ErrorCode::Usage, "runs 只支持 GET"));
        }
        return run_route(state, req, &key, run_id);
    }

    if let Some(sha256) = path.strip_prefix("/v1/blobs/") {
        match *method {
            Method::GET => return blob_get_route(state, req, &key, sha256).await,
            Method::PUT => return blob_put_route(state, req, &key, sha256).await,
            _ => return Err(KernelError::new(ErrorCode::Usage, "blobs 只支持 GET / PUT")),
        }
    }

    Err(KernelError::new(ErrorCode::NotFound, "未知路径"))
}

fn authenticate_request(
    state: &HttpState,
    headers: &hyper::HeaderMap,
) -> Result<ApiKey, KernelError> {
    let raw = headers
        .get("authorization")
        .ok_or_else(|| KernelError::new(ErrorCode::Auth, "缺少 Authorization: Bearer API key"))?
        .to_str()
        .map_err(|_| KernelError::new(ErrorCode::Auth, "Authorization 头不是合法 ASCII"))?;
    let (scheme, token) = raw
        .split_once(' ')
        .ok_or_else(|| KernelError::new(ErrorCode::Auth, "Authorization 头格式无效"))?;
    if !scheme.eq_ignore_ascii_case("bearer") {
        return Err(KernelError::new(ErrorCode::Auth, "仅支持 Bearer API key"));
    }
    let token = token.trim();
    if token.is_empty() {
        return Err(KernelError::new(ErrorCode::Auth, "Bearer API key 不能为空"));
    }
    let mut store = Store::open(&state.db_path).map_err(KernelError::from)?;
    let key = authenticate_key(&mut store, token, unix_now())?
        .ok_or_else(|| KernelError::new(ErrorCode::Auth, "API key 无效或已吊销"))?;
    Ok(key)
}

async fn metrics_route(
    state: &Arc<HttpState>,
    req: &Request<hyper::body::Incoming>,
    peer: SocketAddr,
    method: &Method,
) -> Result<Response<ServeBody>, KernelError> {
    if !state.metrics_enabled {
        return Err(KernelError::new(ErrorCode::NotFound, "metrics 已关闭"));
    }
    if method != Method::GET {
        return Ok(method_not_allowed());
    }
    if !peer.ip().is_loopback() {
        let key = authenticate_request(state, req.headers())?;
        state.check_rate(&key)?;
        if !key.scopes.contains(&ApiScope::Admin) {
            return Err(KernelError::new(
                ErrorCode::Forbidden,
                "metrics 需要 admin key 或本机回环访问",
            ));
        }
    }
    let ready = state.ready.load(Ordering::SeqCst);
    let run_counts = cached_run_state_counts(&state.run_state_counts, &state.db_path);
    let text = state.metrics.render(ready, &run_counts);
    let mut response = Response::builder()
        .status(StatusCode::OK)
        .header("content-type", "text/plain; version=0.0.4; charset=utf-8")
        .body(ServeBody::full(text))
        .map_err(|err| KernelError::internal(format!("构造 metrics 响应失败：{err}")))?;
    response.headers_mut().insert(
        "cache-control",
        hyper::header::HeaderValue::from_static("no-store"),
    );
    Ok(response)
}

fn profile_header(req: &Request<hyper::body::Incoming>) -> Result<Option<String>, KernelError> {
    let Some(value) = req.headers().get("x-xxt-profile") else {
        return Ok(None);
    };
    let raw = value
        .to_str()
        .map_err(|_| KernelError::invalid_args("X-XXT-Profile 头不是合法 UTF-8"))?
        .trim();
    if raw.is_empty() {
        return Err(KernelError::invalid_args("X-XXT-Profile 不能为空"));
    }
    Ok(Some(raw.to_string()))
}

fn resolve_profile_ref(store: &Store, raw: &str) -> Result<i64, KernelError> {
    if let Ok(id) = raw.parse::<i64>() {
        if id > 0 && store.profile(id).map_err(KernelError::from)?.is_some() {
            return Ok(id);
        }
        return Err(KernelError::new(
            ErrorCode::NotFound,
            format!("找不到 profile：{raw}"),
        ));
    }
    let profiles = store.list_profiles().map_err(KernelError::from)?;
    let matches: Vec<i64> = profiles
        .into_iter()
        .filter(|profile| !profile.name.is_empty() && profile.name == raw)
        .map(|profile| profile.id)
        .collect();
    match matches.as_slice() {
        [id] => Ok(*id),
        [] => Err(KernelError::new(
            ErrorCode::NotFound,
            format!("找不到 profile：{raw}"),
        )),
        _ => Err(KernelError::new(
            ErrorCode::AmbiguousTarget,
            format!("profile 名称不唯一：{raw}"),
        )),
    }
}

fn resolve_profile(
    store: &Store,
    key: &ApiKey,
    header: Option<&str>,
    required: bool,
    command_id: &str,
) -> Result<Option<i64>, KernelError> {
    if let Some(bound_id) = key.profile_id {
        let profile = store
            .profile(bound_id)
            .map_err(KernelError::from)?
            .ok_or_else(|| {
                KernelError::new(
                    ErrorCode::NotFound,
                    format!("API key 绑定的 profile 不存在：{bound_id}"),
                )
            })?;
        if let Some(raw) = header {
            let matches =
                raw == bound_id.to_string() || (!profile.name.is_empty() && raw == profile.name);
            if !matches {
                return Err(KernelError::new(
                    ErrorCode::Forbidden,
                    "API key 绑定的 profile 与 X-XXT-Profile 不一致",
                ));
            }
        }
        return Ok(Some(bound_id));
    }
    match header {
        Some(raw) => Ok(Some(resolve_profile_ref(store, raw)?)),
        None if required => Err(KernelError::profile_required(command_id)),
        None => Ok(None),
    }
}

/// 只读短连接解析 profile：在读取慢 body 前完成错误顺序与 profile 校验，随后立即释放连接。
fn resolve_profile_readonly(
    db_path: &Path,
    key: &ApiKey,
    header: Option<&str>,
    required: bool,
    command_id: &str,
) -> Result<Option<i64>, KernelError> {
    use rusqlite::OptionalExtension as _;
    // 不依赖数据库即可确定的 profile 错误直接返回，不打开任何连接。
    if key.profile_id.is_none() && header.is_none() {
        return if required {
            Err(KernelError::profile_required(command_id))
        } else {
            Ok(None)
        };
    }
    if let (Some(bound), Some(raw)) = (key.profile_id, header) {
        if let Ok(parsed) = raw.parse::<i64>() {
            if parsed != bound {
                return Err(KernelError::new(
                    ErrorCode::Forbidden,
                    "API key 绑定的 profile 与 X-XXT-Profile 不一致",
                ));
            }
        }
    }
    const BUSY_TIMEOUT_MS: u64 = 2_000;
    let conn = rusqlite::Connection::open_with_flags(
        db_path,
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .map_err(|err| KernelError::internal(format!("打开数据库失败：{err}")))?;
    conn.busy_timeout(Duration::from_millis(BUSY_TIMEOUT_MS))
        .map_err(|err| KernelError::internal(format!("设置 busy_timeout 失败：{err}")))?;
    let profile_name = |id: i64| -> Result<Option<String>, KernelError> {
        conn.query_row(
            "SELECT name FROM profiles WHERE id = ?1",
            rusqlite::params![id],
            |row| row.get::<_, String>(0),
        )
        .optional()
        .map_err(|err| KernelError::internal(format!("数据库错误：{err}")))
    };
    if let Some(bound_id) = key.profile_id {
        let name = profile_name(bound_id)?.ok_or_else(|| {
            KernelError::new(
                ErrorCode::NotFound,
                format!("API key 绑定的 profile 不存在：{bound_id}"),
            )
        })?;
        if let Some(raw) = header {
            let matches = raw == bound_id.to_string() || (!name.is_empty() && raw == name);
            if !matches {
                return Err(KernelError::new(
                    ErrorCode::Forbidden,
                    "API key 绑定的 profile 与 X-XXT-Profile 不一致",
                ));
            }
        }
        return Ok(Some(bound_id));
    }
    let Some(raw) = header else {
        return if required {
            Err(KernelError::profile_required(command_id))
        } else {
            Ok(None)
        };
    };
    if let Ok(id) = raw.parse::<i64>() {
        if id > 0 && profile_name(id)?.is_some() {
            return Ok(Some(id));
        }
        return Err(KernelError::new(
            ErrorCode::NotFound,
            format!("找不到 profile：{raw}"),
        ));
    }
    let mut stmt = conn
        .prepare("SELECT id FROM profiles WHERE name <> '' AND name = ?1 ORDER BY id ASC")
        .map_err(|err| KernelError::internal(format!("数据库错误：{err}")))?;
    let rows = stmt
        .query_map(rusqlite::params![raw], |row| row.get::<_, i64>(0))
        .map_err(|err| KernelError::internal(format!("数据库错误：{err}")))?;
    let mut matches = Vec::new();
    for row in rows {
        matches.push(row.map_err(|err| KernelError::internal(format!("数据库错误：{err}")))?);
    }
    match matches.as_slice() {
        [id] => Ok(Some(*id)),
        [] => Err(KernelError::new(
            ErrorCode::NotFound,
            format!("找不到 profile：{raw}"),
        )),
        _ => Err(KernelError::new(
            ErrorCode::AmbiguousTarget,
            format!("profile 名称不唯一：{raw}"),
        )),
    }
}

async fn command_route(
    state: &Arc<HttpState>,
    req: Request<hyper::body::Incoming>,
    key: &ApiKey,
    id: &str,
) -> Result<Response<ServeBody>, KernelError> {
    if id.is_empty() || id.contains('/') {
        return Err(KernelError::unknown_command(id));
    }
    let registry = state.dispatcher.registry();
    let Some(spec) = registry.lookup(id) else {
        return Err(KernelError::unknown_command(id));
    };
    let command_scope = spec.meta().scope;
    if command_scope == Scope::Admin {
        return Err(KernelError::new(
            ErrorCode::Forbidden,
            "admin 命令默认不通过 HTTP 开放",
        ));
    }
    if !allows_scope(key, command_scope) {
        return Err(KernelError::new(
            ErrorCode::Forbidden,
            format!("API key 的作用域不能执行命令 {id}"),
        ));
    }
    // account.login / temp.clean 的 HTTP 调用必须解析出 profile：未绑定 key 必须给
    // X-XXT-Profile（不能借 HTTP 登录任意已有 profile 或全局清 TempRoot）。
    let requires_profile =
        spec.meta().requires_profile || matches!(id, "account.login" | "temp.clean");
    let header = profile_header(&req)?;
    // 先用短生命周期只读连接完成全部 profile 校验并立即释放，profile 错误顺序与旧逻辑一致；
    // 再读取受限请求体，最后才打开执行用可写连接，慢 body 不会占用 SQLite 连接。
    let profile_id = match resolve_profile_readonly(
        &state.db_path,
        key,
        header.as_deref(),
        requires_profile,
        id,
    ) {
        Ok(profile_id) => profile_id,
        Err(err) => {
            // 保持 profile 错误先于 body 错误返回；后台排空请求体，避免 HTTP/1 连接在
            // 响应写出前因未消费 body 被重置（不阻塞响应，也不持有任何 DB 连接）。
            drain_body_in_background(req.into_body());
            return Err(err);
        }
    };
    let body = read_body_limited(req.into_body(), MAX_COMMAND_BODY_BYTES).await?;
    let store = Store::open(&state.db_path).map_err(KernelError::from)?;

    let args: Value = if body.is_empty() {
        json!({})
    } else {
        serde_json::from_slice(&body)
            .map_err(|err| KernelError::invalid_args(format!("请求体不是合法 JSON：{err}")))?
    };
    state.metrics.inc_command();
    let mut ctx = Context::new(
        store,
        state.temp.clone(),
        Arc::new(SystemClock),
        state.config.clone(),
    )
    .with_services(Arc::clone(&state.services));
    let request = CommandRequest {
        profile_id,
        command: id.to_string(),
        args,
        source: InvocationSource::Http,
    };
    let outcome = state.dispatcher.invoke(&mut ctx, request).await;
    // 无论成功失败都唤醒事件等待者，让其回库确认是否有新事件。
    state.events.notify();
    let value = outcome?;
    json_response(StatusCode::OK, &value)
}

fn drain_body_in_background(mut body: hyper::body::Incoming) {
    tokio::spawn(async move {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(COMMAND_BODY_TIMEOUT_SECS);
        loop {
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            if remaining.is_zero() {
                break;
            }
            match tokio::time::timeout(remaining, body.frame()).await {
                Ok(Some(Ok(_))) => {}
                _ => break,
            }
        }
    });
}

async fn read_body_limited(
    mut body: hyper::body::Incoming,
    limit: usize,
) -> Result<Bytes, KernelError> {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(COMMAND_BODY_TIMEOUT_SECS);
    let mut collected: Vec<u8> = Vec::new();
    loop {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            return Err(KernelError::new(ErrorCode::Transport, "读取请求体超时"));
        }
        let next = tokio::time::timeout(remaining, body.frame())
            .await
            .map_err(|_| KernelError::new(ErrorCode::Transport, "读取请求体超时"))?;
        let Some(frame) = next else {
            break;
        };
        let frame = frame.map_err(|_| KernelError::new(ErrorCode::Transport, "读取请求体失败"))?;
        let Ok(data) = frame.into_data() else {
            continue;
        };
        if collected.len().saturating_add(data.len()) > limit {
            return Err(KernelError::invalid_args(format!(
                "请求体超过上限 {limit} 字节"
            )));
        }
        collected.extend_from_slice(&data);
    }
    Ok(Bytes::from(collected))
}

struct EventsParams {
    after: Option<i64>,
    run: Option<String>,
    wait: u32,
    stream: bool,
}

fn parse_events_query(query: &str) -> Result<EventsParams, KernelError> {
    let mut after: Option<i64> = None;
    let mut run: Option<String> = None;
    let mut wait: Option<u32> = None;
    let mut stream = false;
    for pair in query.split('&').filter(|part| !part.is_empty()) {
        let (raw_key, raw_value) = pair.split_once('=').unwrap_or((pair, ""));
        let key = percent_decode(raw_key)?;
        let value = percent_decode(raw_value)?;
        match key.as_str() {
            "after" => {
                let parsed: i64 = value
                    .parse()
                    .map_err(|_| KernelError::invalid_args("after 必须是非负整数游标"))?;
                if parsed < 0 {
                    return Err(KernelError::invalid_args("after 必须是非负整数游标"));
                }
                after = Some(parsed);
            }
            "run" => {
                let trimmed = value.trim();
                if trimmed.is_empty() {
                    return Err(KernelError::invalid_args("run 不能为空"));
                }
                run = Some(trimmed.to_string());
            }
            "wait" => {
                let parsed: u32 = value
                    .parse()
                    .map_err(|_| KernelError::invalid_args("wait 必须是整数秒"))?;
                if parsed > EVENTS_WAIT_MAX_SECS {
                    return Err(KernelError::invalid_args(format!(
                        "wait 不能超过 {EVENTS_WAIT_MAX_SECS} 秒"
                    )));
                }
                wait = Some(parsed);
            }
            "stream" => {
                stream = matches!(value.as_str(), "1" | "true");
            }
            _ => {}
        }
    }
    Ok(EventsParams {
        after,
        run,
        wait: wait.unwrap_or(EVENTS_WAIT_DEFAULT_SECS),
        stream,
    })
}

fn percent_decode(raw: &str) -> Result<String, KernelError> {
    let bytes = raw.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        match bytes[index] {
            b'%' => {
                if index + 2 >= bytes.len() {
                    return Err(KernelError::invalid_args(
                        "查询参数 percent-encoding 不完整",
                    ));
                }
                let hex = |byte: u8| -> Option<u8> {
                    match byte {
                        b'0'..=b'9' => Some(byte - b'0'),
                        b'a'..=b'f' => Some(byte - b'a' + 10),
                        b'A'..=b'F' => Some(byte - b'A' + 10),
                        _ => None,
                    }
                };
                let high = hex(bytes[index + 1])
                    .ok_or_else(|| KernelError::invalid_args("查询参数 percent-encoding 非法"))?;
                let low = hex(bytes[index + 2])
                    .ok_or_else(|| KernelError::invalid_args("查询参数 percent-encoding 非法"))?;
                out.push((high << 4) | low);
                index += 3;
            }
            b'+' => {
                out.push(b' ');
                index += 1;
            }
            other => {
                out.push(other);
                index += 1;
            }
        }
    }
    String::from_utf8(out).map_err(|_| KernelError::invalid_args("查询参数不是合法 UTF-8"))
}

fn check_events_not_truncated(
    store: &Store,
    profile_id: i64,
    after: i64,
    cutoff: i64,
) -> Result<(), KernelError> {
    let Some(dropped_max) = store
        .events_dropped_max_seq(profile_id, cutoff, EVENTS_RETENTION_ROWS)
        .map_err(KernelError::from)?
    else {
        return Ok(());
    };
    if after >= dropped_max {
        return Ok(());
    }
    let latest = store
        .latest_event_seq(profile_id)
        .map_err(KernelError::from)?;
    Err(KernelError::new(
        ErrorCode::EventsTruncated,
        format!(
            "事件游标 {after} 早于保留窗口（{EVENTS_RETENTION_DAYS} 天或 {EVENTS_RETENTION_ROWS} 行）；最新游标 {latest}"
        ),
    )
    .with_next(NextStep::Fix {
        hint: format!("用 after={latest} 从最新游标重新开始"),
    })
    .with_details(json!({
        "latest_cursor": latest,
        "retention_secs": EVENTS_RETENTION_SECS,
        "retention_rows": EVENTS_RETENTION_ROWS,
    })))
}

fn initial_events_cursor(
    store: &Store,
    profile_id: i64,
    after_arg: Option<i64>,
    run: Option<&str>,
    cutoff: i64,
) -> Result<i64, KernelError> {
    let latest = store
        .latest_event_seq(profile_id)
        .map_err(KernelError::from)?;
    match (after_arg, run) {
        (Some(after), _) => Ok(after),
        (None, Some(run_id)) => Ok(store
            .earliest_retained_run_seq(profile_id, run_id, cutoff, EVENTS_RETENTION_ROWS)
            .map_err(KernelError::from)?
            .map(|first| first.saturating_sub(1))
            .unwrap_or(latest)),
        (None, None) => Ok(latest),
    }
}

async fn events_route(
    state: &Arc<HttpState>,
    req: Request<hyper::body::Incoming>,
    key: &ApiKey,
    query: &str,
) -> Result<Response<ServeBody>, KernelError> {
    if !allows_scope(key, Scope::Read) {
        return Err(KernelError::new(
            ErrorCode::Forbidden,
            "API key 缺少 read scope",
        ));
    }
    let params = parse_events_query(query)?;
    let header = profile_header(&req)?;
    let store = Store::open(&state.db_path).map_err(KernelError::from)?;
    let profile_id = resolve_profile(&store, key, header.as_deref(), true, "events.wait")?
        .ok_or_else(|| KernelError::profile_required("events.wait"))?;
    // 首次回库前订阅：cursor 查询与首次等待之间写入的事件不会丢掉唤醒。
    let events_rx = state.events.subscribe();
    let now = unix_now();
    let cutoff = now.saturating_sub(EVENTS_RETENTION_SECS);
    if let Some(after) = params.after {
        check_events_not_truncated(&store, profile_id, after, cutoff)?;
    }
    let mut cursor = initial_events_cursor(
        &store,
        profile_id,
        params.after,
        params.run.as_deref(),
        cutoff,
    )?;

    if params.stream {
        let (tx, body) = byte_channel();
        let run = params.run.clone();
        let after_arg = params.after;
        let wait = params.wait;
        let stream_cutoff = cutoff;
        tokio::spawn(async move {
            let store = store;
            let mut rx = events_rx;
            let deadline = tokio::time::Instant::now() + Duration::from_secs(u64::from(wait));
            let replay_only = wait == 0;
            loop {
                if tx.is_closed() {
                    break;
                }
                if !replay_only && tokio::time::Instant::now() >= deadline {
                    break;
                }
                if let Some(after) = after_arg {
                    if check_events_not_truncated(&store, profile_id, after, stream_cutoff).is_err()
                    {
                        break;
                    }
                }
                let events = match store.retained_events_after(
                    profile_id,
                    cursor,
                    run.as_deref(),
                    stream_cutoff,
                    EVENTS_RETENTION_ROWS,
                    EVENTS_PAGE_LIMIT,
                ) {
                    Ok(events) => events,
                    Err(_) => break,
                };
                if !events.is_empty() {
                    let mut send_failed = false;
                    for event in &events {
                        if tx.is_closed()
                            || (!replay_only && tokio::time::Instant::now() >= deadline)
                        {
                            send_failed = true;
                            break;
                        }
                        let record = match event_record(event) {
                            Ok(record) => record,
                            Err(_) => {
                                send_failed = true;
                                break;
                            }
                        };
                        let mut line = match serde_json::to_vec(&record) {
                            Ok(line) => line,
                            Err(_) => {
                                send_failed = true;
                                break;
                            }
                        };
                        line.push(b'\n');
                        if tx.send(Bytes::from(line)).await.is_err() {
                            send_failed = true;
                            break;
                        }
                        cursor = record.seq;
                    }
                    if send_failed {
                        break;
                    }
                    // wait=0：继续分页取完剩余事件再结束；wait>0：继续等待后续事件。
                    continue;
                }
                if replay_only {
                    break;
                }
                let now_instant = tokio::time::Instant::now();
                if now_instant >= deadline {
                    break;
                }
                let remaining = deadline.saturating_duration_since(now_instant);
                let sleep = remaining.min(Duration::from_millis(EVENTS_POLL_MILLIS));
                tokio::select! {
                    _ = tokio::time::sleep(sleep) => {}
                    changed = rx.changed() => {
                        if changed.is_err() {
                            tokio::time::sleep(sleep).await;
                        }
                    }
                    _ = tx.closed() => break,
                }
            }
        });
        let mut response = Response::builder()
            .status(StatusCode::OK)
            .header("content-type", "application/x-ndjson")
            .header("cache-control", "no-cache")
            .body(body)
            .map_err(|err| KernelError::internal(format!("构造 events 流响应失败：{err}")))?;
        response.headers_mut().insert(
            "x-accel-buffering",
            hyper::header::HeaderValue::from_static("no"),
        );
        return Ok(response);
    }

    let deadline = tokio::time::Instant::now() + Duration::from_secs(u64::from(params.wait));
    let mut rx = events_rx;
    loop {
        if let Some(after) = params.after {
            check_events_not_truncated(&store, profile_id, after, cutoff)?;
        }
        let events = store
            .retained_events_after(
                profile_id,
                cursor,
                params.run.as_deref(),
                cutoff,
                EVENTS_RETENTION_ROWS,
                EVENTS_PAGE_LIMIT,
            )
            .map_err(KernelError::from)?;
        if !events.is_empty() {
            let next_cursor = events.last().map(|event| event.seq).unwrap_or(cursor);
            let records = events
                .iter()
                .map(event_record)
                .collect::<Result<Vec<_>, _>>()?;
            let page = EventsPage {
                schema_version: EventsVersion,
                events: records,
                next_cursor,
            };
            return json_response(StatusCode::OK, &page);
        }
        let now_instant = tokio::time::Instant::now();
        if now_instant >= deadline {
            let latest = store
                .latest_event_seq(profile_id)
                .map_err(KernelError::from)?;
            let page = EventsPage {
                schema_version: EventsVersion,
                events: Vec::new(),
                next_cursor: latest.max(cursor),
            };
            return json_response(StatusCode::OK, &page);
        }
        let remaining = deadline.saturating_duration_since(now_instant);
        let sleep = remaining.min(Duration::from_millis(EVENTS_POLL_MILLIS));
        tokio::select! {
            _ = tokio::time::sleep(sleep) => {}
            changed = rx.changed() => {
                if changed.is_err() {
                    tokio::time::sleep(sleep).await;
                }
            }
        }
    }
}

fn run_route(
    state: &Arc<HttpState>,
    req: Request<hyper::body::Incoming>,
    key: &ApiKey,
    run_id: &str,
) -> Result<Response<ServeBody>, KernelError> {
    if !allows_scope(key, Scope::Read) {
        return Err(KernelError::new(
            ErrorCode::Forbidden,
            "API key 缺少 read scope",
        ));
    }
    if run_id.is_empty() || run_id.contains('/') {
        return Err(KernelError::new(ErrorCode::NotFound, "找不到 run"));
    }
    let header = profile_header(&req)?;
    let mut store = Store::open(&state.db_path).map_err(KernelError::from)?;
    let profile_id = resolve_profile(&store, key, header.as_deref(), true, "run.status")?
        .ok_or_else(|| KernelError::profile_required("run.status"))?;
    let status = Runs::new(&mut store, &state.config.notify)
        .job_status(profile_id, run_id)
        .map_err(KernelError::from)?;
    json_response(StatusCode::OK, &status)
}

fn validate_sha(raw: &str) -> Result<(), KernelError> {
    let valid = raw.len() == 64
        && raw
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte));
    if valid {
        Ok(())
    } else {
        Err(KernelError::new(
            ErrorCode::InvalidArgs,
            format!("sha256 必须是 64 位小写 hex：{raw}"),
        ))
    }
}

enum RangeError {
    Invalid,
    Unsatisfiable,
}

fn parse_range(raw: &str, total: u64) -> Result<(u64, u64), RangeError> {
    let spec = raw
        .strip_prefix("bytes=")
        .ok_or(RangeError::Invalid)?
        .trim();
    if spec.contains(',') {
        return Err(RangeError::Invalid);
    }
    let (start_raw, end_raw) = spec.split_once('-').ok_or(RangeError::Invalid)?;
    if start_raw.is_empty() {
        let suffix: u64 = end_raw.parse().map_err(|_| RangeError::Invalid)?;
        if suffix == 0 || total == 0 {
            return Err(RangeError::Unsatisfiable);
        }
        let take = suffix.min(total);
        return Ok((total - take, total - 1));
    }
    let start: u64 = start_raw.parse().map_err(|_| RangeError::Invalid)?;
    if start >= total {
        return Err(RangeError::Unsatisfiable);
    }
    let end = if end_raw.is_empty() {
        total - 1
    } else {
        let end: u64 = end_raw.parse().map_err(|_| RangeError::Invalid)?;
        if end < start {
            return Err(RangeError::Invalid);
        }
        end.min(total - 1)
    };
    Ok((start, end))
}

fn range_not_satisfiable(total: u64) -> Response<ServeBody> {
    Response::builder()
        .status(StatusCode::RANGE_NOT_SATISFIABLE)
        .header("content-range", format!("bytes */{total}"))
        .header("content-type", "text/plain; charset=utf-8")
        .body(ServeBody::full("请求的 Range 不满足"))
        .unwrap_or_else(|_| Response::new(ServeBody::empty()))
}

async fn blob_get_route(
    state: &Arc<HttpState>,
    req: Request<hyper::body::Incoming>,
    key: &ApiKey,
    sha256: &str,
) -> Result<Response<ServeBody>, KernelError> {
    if !allows_scope(key, Scope::Read) {
        return Err(KernelError::new(
            ErrorCode::Forbidden,
            "API key 缺少 read scope",
        ));
    }
    if sha256.is_empty() || sha256.contains('/') {
        return Err(KernelError::new(ErrorCode::InvalidArgs, "非法 blob sha256"));
    }
    validate_sha(sha256)?;
    let header = profile_header(&req)?;
    let store = Store::open(&state.db_path).map_err(KernelError::from)?;
    let profile_id = resolve_profile(&store, key, header.as_deref(), true, "blob.get")?
        .ok_or_else(|| KernelError::profile_required("blob.get"))?;
    let cas = state.cas.clone();
    let expected = sha256.to_string();
    let (blob, file) = tokio::task::spawn_blocking(move || {
        cas.open(Some(profile_id), &expected)
            .map_err(KernelError::from)
    })
    .await
    .map_err(|err| KernelError::internal(format!("blob 打开任务失败：{err}")))??;
    let range_header = req.headers().get("range");
    let range_spec = match range_header {
        None => None,
        Some(value) => Some(
            value
                .to_str()
                .map_err(|_| KernelError::invalid_args("Range 头不是合法 ASCII"))?
                .to_string(),
        ),
    };
    let (status, offset, length, content_range) = match range_spec.as_deref() {
        None => (StatusCode::OK, 0u64, blob.bytes, None),
        Some(raw) => match parse_range(raw, blob.bytes) {
            Ok((start, end)) => (
                StatusCode::PARTIAL_CONTENT,
                start,
                end - start + 1,
                Some(format!("bytes {start}-{end}/{}", blob.bytes)),
            ),
            Err(RangeError::Unsatisfiable) => return Ok(range_not_satisfiable(blob.bytes)),
            Err(RangeError::Invalid) => {
                return Err(KernelError::invalid_args("Range 头格式无效"));
            }
        },
    };
    let body = file_stream(file, offset, Some(length));
    let mut builder = Response::builder()
        .status(status)
        .header("content-type", &blob.mime)
        .header("content-length", length.to_string())
        .header("accept-ranges", "bytes")
        .header("etag", format!("\"{}\"", blob.sha256));
    if let Some(content_range) = content_range {
        builder = builder.header("content-range", content_range);
    }
    builder
        .body(body)
        .map_err(|err| KernelError::internal(format!("构造 blob 响应失败：{err}")))
}

struct UploadGuard {
    path: PathBuf,
}

impl Drop for UploadGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

#[derive(serde::Serialize)]
struct BlobInfo {
    schema_version: &'static str,
    sha256: String,
    bytes: u64,
    mime: String,
    reused: bool,
}

async fn blob_put_route(
    state: &Arc<HttpState>,
    req: Request<hyper::body::Incoming>,
    key: &ApiKey,
    sha256: &str,
) -> Result<Response<ServeBody>, KernelError> {
    if !allows_scope(key, Scope::Act) {
        return Err(KernelError::new(
            ErrorCode::Forbidden,
            "API key 缺少 act scope",
        ));
    }
    if sha256.is_empty() || sha256.contains('/') {
        return Err(KernelError::new(ErrorCode::InvalidArgs, "非法 blob sha256"));
    }
    validate_sha(sha256)?;
    let header = profile_header(&req)?;
    let store = Store::open(&state.db_path).map_err(KernelError::from)?;
    let profile_id = resolve_profile(&store, key, header.as_deref(), true, "blob.put")?
        .ok_or_else(|| KernelError::profile_required("blob.put"))?;

    let max_blob = state.cas.limits().max_blob_bytes;
    if let Some(content_length) = req.headers().get("content-length") {
        if let Ok(raw) = content_length.to_str() {
            if let Ok(length) = raw.trim().parse::<u64>() {
                if length > max_blob {
                    return Err(KernelError::new(
                        ErrorCode::BlobTooLarge,
                        format!("blob 超过单文件上限 {max_blob} 字节"),
                    ));
                }
            }
        }
    }

    let name = format!("upload-{}.part", random_hex(12));
    let temp_path = state
        .temp
        .staging_path(profile_id, &name)
        .map_err(|err| KernelError::internal(format!("准备上传暂存路径失败：{err}")))?;
    let mut file = {
        let mut opened = None;
        for attempt in 0..4 {
            state
                .temp
                .staging_scope_dir(profile_id)
                .map_err(|err| KernelError::internal(format!("准备上传暂存目录失败：{err}")))?;
            match tokio::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&temp_path)
                .await
            {
                Ok(file) => {
                    opened = Some(file);
                    break;
                }
                // GC 清理空目录与创建文件竞争：重建目录后重试。
                Err(err) if err.kind() == std::io::ErrorKind::NotFound && attempt < 3 => {
                    tokio::task::yield_now().await;
                }
                Err(err) => {
                    return Err(KernelError::internal(format!(
                        "创建上传暂存文件失败：{err}"
                    )))
                }
            }
        }
        opened.ok_or_else(|| KernelError::internal("创建上传暂存文件失败"))?
    };
    let guard = UploadGuard {
        path: temp_path.clone(),
    };

    let upload_deadline =
        tokio::time::Instant::now() + Duration::from_secs(UPLOAD_TOTAL_TIMEOUT_SECS);
    let mut body = req.into_body();
    let mut total: u64 = 0;
    loop {
        let remaining = upload_deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            return Err(KernelError::new(ErrorCode::Transport, "上传请求体超时"));
        }
        let next = match tokio::time::timeout(remaining, body.frame()).await {
            Ok(next) => next,
            Err(_) => return Err(KernelError::new(ErrorCode::Transport, "上传请求体超时")),
        };
        let Some(frame) = next else {
            break;
        };
        let frame =
            frame.map_err(|_| KernelError::new(ErrorCode::Transport, "读取上传请求体失败"))?;
        let Ok(data) = frame.into_data() else {
            continue;
        };
        if data.is_empty() {
            continue;
        }
        total = total.saturating_add(data.len() as u64);
        if total > max_blob {
            return Err(KernelError::new(
                ErrorCode::BlobTooLarge,
                format!("blob 超过单文件上限 {max_blob} 字节"),
            ));
        }
        use tokio::io::AsyncWriteExt as _;
        file.write_all(&data)
            .await
            .map_err(|err| KernelError::internal(format!("写入上传暂存失败：{err}")))?;
    }
    use tokio::io::AsyncWriteExt as _;
    file.flush()
        .await
        .map_err(|err| KernelError::internal(format!("刷新上传暂存失败：{err}")))?;
    drop(file);

    let cas = state.cas.clone();
    let expected = sha256.to_string();
    let upload_path = temp_path.clone();
    let outcome = tokio::task::spawn_blocking(move || {
        let upload = std::fs::File::open(&upload_path)
            .map_err(|err| KernelError::internal(format!("打开上传暂存失败：{err}")))?;
        cas.put_reader(Some(profile_id), upload, Some(&expected))
            .map_err(KernelError::from)
    })
    .await
    .map_err(|err| KernelError::internal(format!("上传校验任务失败：{err}")))?;
    drop(guard);
    let outcome = outcome?;
    let info = BlobInfo {
        schema_version: "xxt.blob/v1",
        sha256: outcome.blob.sha256,
        bytes: outcome.blob.bytes,
        mime: outcome.blob.mime,
        reused: outcome.reused,
    };
    json_response(StatusCode::OK, &info)
}

fn json_response<T: serde::Serialize>(
    status: StatusCode,
    value: &T,
) -> Result<Response<ServeBody>, KernelError> {
    let bytes = serde_json::to_vec(value)
        .map_err(|err| KernelError::internal(format!("序列化响应失败：{err}")))?;
    Response::builder()
        .status(status)
        .header("content-type", "application/json")
        .body(ServeBody::full(bytes))
        .map_err(|err| KernelError::internal(format!("构造 HTTP 响应失败：{err}")))
}

fn error_response(err: &KernelError) -> Response<ServeBody> {
    let status =
        StatusCode::from_u16(err.http_status()).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
    let body = serde_json::to_vec(&err.envelope()).unwrap_or_else(|_| b"{}".to_vec());
    let mut builder = Response::builder()
        .status(status)
        .header("content-type", "application/json");
    if let Some(after_s) = err.retry_after_s() {
        builder = builder.header("retry-after", after_s.to_string());
    }
    builder
        .body(ServeBody::full(body))
        .unwrap_or_else(|_| Response::new(ServeBody::empty()))
}

fn method_not_allowed() -> Response<ServeBody> {
    Response::builder()
        .status(StatusCode::METHOD_NOT_ALLOWED)
        .header("content-type", "text/plain; charset=utf-8")
        .header("allow", "GET")
        .body(ServeBody::full("仅支持 GET"))
        .unwrap_or_else(|_| Response::new(ServeBody::empty()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::kernel::store::{NewProfile, NewRun, RunKind, Store};

    #[test]
    fn run_state_counts_failure_keeps_last_successful_gauge() {
        let dir = std::env::temp_dir().join(format!("xxt-http-run-counts-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let db = dir.join("xxt.db");
        {
            let mut store = Store::open(&db).unwrap();
            let profile = store
                .create_profile(
                    NewProfile {
                        phone: "13800000000".to_string(),
                        name: String::new(),
                        uid: "uid-cache".to_string(),
                        fid: "fid-cache".to_string(),
                        cookie_blob_enc: vec![1],
                    },
                    1,
                )
                .unwrap();
            store
                .create_run(
                    NewRun {
                        id: "run_cache".to_string(),
                        profile_id: profile.id,
                        kind: RunKind::Study,
                        input_digest: "digest-cache".to_string(),
                        checkpoint: "{}".to_string(),
                    },
                    1,
                )
                .unwrap();
        }
        let cache = Mutex::new(RunStateCounts::default());
        let first = cached_run_state_counts(&cache, &db);
        assert_eq!(first.running, 1);

        let missing = dir.join("missing").join("xxt.db");
        let second = cached_run_state_counts(&cache, &missing);
        assert_eq!(second, first, "读取失败时沿用上次成功值");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
