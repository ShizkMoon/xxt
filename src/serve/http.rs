//! `xxt serve` 的 HTTP/1 服务面（设计 §5.9）：hyper 1 直接实现，不引入 web 框架。
//!
//! 鉴权使用 `Authorization: Bearer <key>`，scope 与 key 的 `scopes` 精确匹配；每 key
//! 令牌桶限流；所有响应附 `X-XXT-Request-Id`；错误统一为 `xxt.error/v1` 信封与 §5.6
//! 的 HTTP 状态映射。请求 body 不写日志；`/v1/blobs` 上传流式落临时文件后入 CAS。

macro_rules! ojson {
    ($($tt:tt)*) => { serde_json::json!({ $($tt)* }) };
}
macro_rules! fail {
    ($e:expr $(,)?) => {
        return Err($e)
    };
}
use crate::control::{
    EVENTS_PAGE_LIMIT, EVENTS_RETENTION_DAYS, EVENTS_RETENTION_ROWS, EVENTS_RETENTION_SECS,
    EVENTS_WAIT_DEFAULT_SECS, EVENTS_WAIT_MAX_SECS,
};
use crate::kernel::cas::{Cas, CasLimits};
use crate::kernel::config::Config;
use crate::kernel::dispatcher::{CommandRequest, Context, Dispatcher, InvocationSource};
use crate::kernel::error::KernelError;
use crate::kernel::events::{EventNotify, event_record};
use crate::kernel::metrics::{Metrics, RunStateCounts};
use crate::kernel::runs::Runs;
use crate::kernel::store::{ApiKey, ApiScope, Store};
use crate::kernel::temp::TempRoot;
use crate::kernel::{SystemClock, random_hex, unix_now};
use crate::serve::body::{ServeBody, byte_channel, file_stream};
use crate::serve::keys::{allows_scope, authenticate_key};
use crate::services::RuntimeServices;
use http_body_util::BodyExt as _;
use hyper::body::Bytes;
use hyper::service::service_fn;
use hyper::{Method, Request, Response, StatusCode};
use hyper_util::rt::{TokioIo, TokioTimer};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::convert::Infallible;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::net::TcpListener;
use tokio::sync::{Semaphore, watch};
use xxt_core::contract::v2::manifest::{Manifest, ManifestCommand, Scope};
use xxt_core::contract::v2::{ErrorCode, EventsPage, EventsVersion, ManifestVersion, NextStep};
mod blobs;
mod commands;
mod events;
use blobs::*;
use commands::*;
use events::*;
pub const MAX_COMMAND_BODY_BYTES: usize = 1024 * 1024;
const EVENTS_POLL_MILLIS: u64 = 100;
const CONNECTION_DRAIN_SECS: u64 = 2;
const MAX_CONCURRENT_CONNECTIONS: usize = 64;
/// 读取完整请求头的超时（秒），防慢连接长期占用。
const HEADER_READ_TIMEOUT_SECS: u64 = 10;
/// 命令 JSON 请求体读取总超时（秒）。
const COMMAND_BODY_TIMEOUT_SECS: u64 = 15;
/// blob 上传请求体读取总超时（秒）。
const UPLOAD_TOTAL_TIMEOUT_SECS: u64 = 300;
fn forbidden(msg: impl Into<String>) -> KernelError {
    KernelError::new(ErrorCode::Forbidden, msg)
}
fn usage(msg: impl Into<String>) -> KernelError {
    KernelError::new(ErrorCode::Usage, msg)
}
fn not_found(msg: impl Into<String>) -> KernelError {
    KernelError::new(ErrorCode::NotFound, msg)
}
fn invalid_arg(msg: impl Into<String>) -> KernelError {
    KernelError::invalid_args(msg)
}
fn transport_err(msg: impl Into<String>) -> KernelError {
    KernelError::new(ErrorCode::Transport, msg)
}
fn internal_err(msg: impl Into<String>) -> KernelError {
    KernelError::internal(msg)
}
fn auth_err(msg: impl Into<String>) -> KernelError {
    KernelError::new(ErrorCode::Auth, msg)
}
fn read_scope_err() -> KernelError {
    forbidden("API key 缺少 read scope")
}
fn require_method(method: &Method, expected: Method, msg: &str) -> Result<(), KernelError> {
    if method == expected {
        Ok(())
    } else {
        Err(usage(msg))
    }
}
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
pub(crate) struct HttpStateParts {
    pub(crate) db_path: PathBuf,
    pub(crate) temp: TempRoot,
    pub(crate) config: Config,
    pub(crate) services: Arc<RuntimeServices>,
    pub(crate) dispatcher: Arc<Dispatcher>,
    pub(crate) cas_limits: CasLimits,
    pub(crate) events: Arc<EventNotify>,
    pub(crate) ready: Arc<AtomicBool>,
    pub(crate) metrics_enabled: bool,
}

impl HttpState {
    pub(crate) fn new(parts: HttpStateParts) -> Self {
        let HttpStateParts {
            db_path,
            temp,
            config,
            services,
            dispatcher,
            cas_limits,
            events,
            ready,
            metrics_enabled,
        } = parts;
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
            fail! { KernelError::new(ErrorCode::RateLimited, "请求超过该 API key 的速率上限") .with_next(NextStep::Retry {after_s}) .with_details(json!({"retry_after_s": after_s})), };
        }
        Ok(())
    }
}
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
    match path {
        "/healthz" => "healthz",
        "/readyz" => "readyz",
        "/metrics" => "metrics",
        "/v1/manifest" => "manifest",
        "/v1/events" => "events",
        _ if path.starts_with("/v1/schema/") => "schema",
        _ if path.starts_with("/v1/commands/") => "command",
        _ if path.starts_with("/v1/runs/") => "run",
        _ if path.starts_with("/v1/blobs/") => "blob",
        _ => "other",
    }
}
const RUN_STATE_READ_BUSY_TIMEOUT_MS: u64 = 5000;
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
        fail! { KernelError::internal(format! ("数据库 schema 版本不匹配：{version}"),) };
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
        let ready =
            state.ready.load(Ordering::SeqCst) && check_db_health_readonly(&state.db_path).is_ok();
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
        return Err(not_found("未知路径"));
    }
    let (key, mut store) = authenticate_request(state, req.headers())?;
    state.check_rate(&key)?;
    if path == "/v1/manifest" {
        require_method(method, Method::GET, "manifest 只支持 GET")?;
        let commands: Vec<ManifestCommand> = state
            .dispatcher
            .registry()
            .manifest()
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
        require_method(method, Method::GET, "schema 只支持 GET")?;
        if id.is_empty() || id.contains('/') {
            return Err(KernelError::unknown_command(id));
        }
        let registry = state.dispatcher.registry();
        let Some(spec) = registry.lookup(id) else {
            return Err(KernelError::unknown_command(id));
        };
        if !allows_scope(&key, spec.meta().scope) {
            fail! { forbidden(format! ("API key 的作用域不能查看命令 {id} 的 schema"),) };
        }
        let doc = registry
            .schema(id)
            .ok_or_else(|| KernelError::unknown_command(id))?;
        return json_response(StatusCode::OK, &doc);
    }
    if let Some(id) = path.strip_prefix("/v1/commands/") {
        require_method(method, Method::POST, "命令端点只支持 POST")?;
        return command_route(state, req, &key, id, store).await;
    }
    if path == "/v1/events" {
        require_method(method, Method::GET, "events 只支持 GET")?;
        return events_route(state, req, &key, query, store).await;
    }
    if let Some(run_id) = path.strip_prefix("/v1/runs/") {
        require_method(method, Method::GET, "runs 只支持 GET")?;
        return run_route(state, req, &key, run_id, &mut store);
    }
    if let Some(sha256) = path.strip_prefix("/v1/blobs/") {
        match *method {
            Method::GET => return blob_get_route(state, req, &key, sha256, &mut store).await,
            Method::PUT => return blob_put_route(state, req, &key, sha256, &mut store).await,
            _ => return Err(usage("blobs 只支持 GET / PUT")),
        }
    }
    Err(not_found("未知路径"))
}
fn authenticate_request(
    state: &HttpState,
    headers: &hyper::HeaderMap,
) -> Result<(ApiKey, Store), KernelError> {
    let raw = headers
        .get("authorization")
        .ok_or_else(|| auth_err("缺少 Authorization: Bearer API key"))?
        .to_str()
        .map_err(|_| auth_err("Authorization 头不是合法 ASCII"))?;
    let (scheme, token) = raw
        .split_once(' ')
        .ok_or_else(|| auth_err("Authorization 头格式无效"))?;
    if !scheme.eq_ignore_ascii_case("bearer") {
        return Err(auth_err("仅支持 Bearer API key"));
    }
    let token = token.trim();
    if token.is_empty() {
        return Err(auth_err("Bearer API key 不能为空"));
    }
    let mut store = Store::open(&state.db_path).map_err(KernelError::from)?;
    let key = authenticate_key(&mut store, token, unix_now())?
        .ok_or_else(|| auth_err("API key 无效或已吊销"))?;
    Ok((key, store))
}
async fn metrics_route(
    state: &Arc<HttpState>,
    req: &Request<hyper::body::Incoming>,
    peer: SocketAddr,
    method: &Method,
) -> Result<Response<ServeBody>, KernelError> {
    if !state.metrics_enabled {
        return Err(not_found("metrics 已关闭"));
    }
    if method != Method::GET {
        return Ok(method_not_allowed());
    }
    if !peer.ip().is_loopback() {
        let (key, _store) = authenticate_request(state, req.headers())?;
        state.check_rate(&key)?;
        if !key.scopes.contains(&ApiScope::Admin) {
            return Err(forbidden("metrics 需要 admin key 或本机回环访问"));
        }
    }
    let ready = state.ready.load(Ordering::SeqCst);
    let run_counts = cached_run_state_counts(&state.run_state_counts, &state.db_path);
    let text = state.metrics.render(ready, &run_counts);
    let mut response = Response::builder()
        .status(StatusCode::OK)
        .header("content-type", "text/plain; version=0.0.4; charset=utf-8")
        .body(ServeBody::full(text))
        .map_err(|err| internal_err(format!("构造 metrics 响应失败：{err}")))?;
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
        return Err(not_found(format!("找不到 profile：{raw}")));
    }
    let profiles = store.list_profiles().map_err(KernelError::from)?;
    let matches: Vec<i64> = profiles
        .into_iter()
        .filter(|profile| !profile.name.is_empty() && profile.name == raw)
        .map(|profile| profile.id)
        .collect();
    match matches.as_slice() {
        [id] => Ok(*id),
        [] => Err(not_found(format!("找不到 profile：{raw}"))),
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
            .ok_or_else(|| not_found(format!("API key 绑定的 profile 不存在：{bound_id}")))?;
        if let Some(raw) = header {
            let matches =
                raw == bound_id.to_string() || (!profile.name.is_empty() && raw == profile.name);
            if !matches {
                return Err(forbidden("API key 绑定的 profile 与 X-XXT-Profile 不一致"));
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
fn require_profile(
    store: &Store,
    key: &ApiKey,
    req: &Request<hyper::body::Incoming>,
    command_id: &str,
) -> Result<i64, KernelError> {
    let header = profile_header(req)?;
    resolve_profile(store, key, header.as_deref(), true, command_id)?
        .ok_or_else(|| KernelError::profile_required(command_id))
}
fn json_response<T: serde::Serialize>(
    status: StatusCode,
    value: &T,
) -> Result<Response<ServeBody>, KernelError> {
    let bytes =
        serde_json::to_vec(value).map_err(|err| internal_err(format!("序列化响应失败：{err}")))?;
    Response::builder()
        .status(status)
        .header("content-type", "application/json")
        .body(ServeBody::full(bytes))
        .map_err(|err| internal_err(format!("构造 HTTP 响应失败：{err}")))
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
