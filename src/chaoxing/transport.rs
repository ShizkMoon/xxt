//! 平台出网包装：每一次 `proto::Transport` 调用都必须先从 `Gate` 取到 `Permit`。
//!
//! `GateTransport` 是唯一能构造 `proto::Request` 出网的路径：它按端点 id 归一化 scope、
//! 从 `proto::class` 取六类节奏，调用 `Gate::reserve` 拿到不可 Clone 的 `Permit`，再与请求
//! 一起交给 [`AuthorizedTransport`]。因此 packs 只持有 [`crate::chaoxing::Platform`]，拿不到
//! 裸 HTTP 客户端；单测注入 [`ReplayTransport`]，不访问真实网络。
//!
//! Gate 的 `Wait` 是短间隔节奏：包装层在有限时间（<= 5 s）内等待并重试一次；`Backoff`
//! （风控退避）与超过上限的等待直接映射成 `ProtoError::Risk`，由上层返回 429 / 429 错误或
//! 让 run 进入等待，绝不在这里空转。

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use crate::kernel::command::BoxFuture;
use crate::kernel::gate::{AuthorizedRequest, Gate, GateClass, GateError, Permit};
use crate::proto::class::{canonical_endpoint_id, class_of, RateClass};
use crate::proto::error::ProtoError;
use crate::proto::transport::{
    BinaryRequest, BinaryResponse, HttpTransport, Method, Request, Response, Transport,
};

/// 单次请求内允许等待 Gate `Wait` 的上限；超过即立刻返回风控 / 限流错误。
pub const MAX_INLINE_GATE_WAIT_MS: i64 = 5_000;

/// 可被 Gate 授权的底层传输缝。实现方只能收到带 `Permit` 的请求，无法被 packs 直接调用。
pub trait AuthorizedTransport: Send + Sync {
    fn send<'a>(
        &'a self,
        request: AuthorizedRequest<Request>,
    ) -> BoxFuture<'a, Result<Response, ProtoError>>;

    fn fetch_binary<'a>(
        &'a self,
        request: AuthorizedRequest<BinaryRequest>,
    ) -> BoxFuture<'a, Result<BinaryResponse, ProtoError>> {
        Box::pin(async move {
            let (permit, request) = request.into_parts();
            let url = request.url;
            drop(permit);
            Err(ProtoError::Transport(format!(
                "该 Transport 不支持二进制下载：{url}"
            )))
        })
    }
}

/// 真实 HTTP 适配器：把已授权的请求交给 `proto::transport::HttpTransport`。
pub struct HttpAuthorizedTransport {
    inner: HttpTransport,
}

impl HttpAuthorizedTransport {
    pub fn new() -> Result<Self, ProtoError> {
        Ok(Self {
            inner: HttpTransport::new()?,
        })
    }
}

impl AuthorizedTransport for HttpAuthorizedTransport {
    fn send<'a>(
        &'a self,
        request: AuthorizedRequest<Request>,
    ) -> BoxFuture<'a, Result<Response, ProtoError>> {
        Box::pin(async move {
            let (permit, request) = request.into_parts();
            let result = <HttpTransport as Transport>::send(&self.inner, request).await;
            drop(permit);
            result
        })
    }

    fn fetch_binary<'a>(
        &'a self,
        request: AuthorizedRequest<BinaryRequest>,
    ) -> BoxFuture<'a, Result<BinaryResponse, ProtoError>> {
        Box::pin(async move {
            let (permit, request) = request.into_parts();
            let result = <HttpTransport as Transport>::fetch_binary(&self.inner, request).await;
            drop(permit);
            result
        })
    }
}

/// 一次 `ReplayTransport` 调用记录：断言 Gate 发出的 profile / scope / class 与请求形状。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecordedCall {
    pub profile_id: i64,
    pub scope: String,
    pub class: GateClass,
    pub method: Method,
    pub url: String,
    pub query: Vec<(String, String)>,
    pub form: Vec<(String, String)>,
    pub referer: Option<String>,
    pub cookies: Vec<(String, String)>,
    pub binary: bool,
}

/// 脚本里的一个响应。`Error` 用于注入传输 / 风控 / 401 等失败。
#[derive(Debug)]
pub enum ReplayReply {
    Response(Response),
    Binary(BinaryResponse),
    /// 二进制响应带正文：`status == 200` 时按请求的 `path` 写入，模拟流式落盘。
    BinaryBody {
        response: BinaryResponse,
        body: Vec<u8>,
    },
    Error(ProtoError),
}

/// 离线回放 Transport：按顺序弹出脚本响应并记录每次带 Permit 的调用。
pub struct ReplayTransport {
    script: Mutex<VecDeque<ReplayReply>>,
    calls: Mutex<Vec<RecordedCall>>,
}

impl ReplayTransport {
    pub fn new(script: Vec<ReplayReply>) -> Self {
        Self {
            script: Mutex::new(script.into()),
            calls: Mutex::new(Vec::new()),
        }
    }

    /// 测试中追加后续响应（例如先完成登录，再追加下一次 probe 的响应）。
    pub fn push(&self, reply: ReplayReply) {
        self.script
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .push_back(reply);
    }

    pub fn calls(&self) -> Vec<RecordedCall> {
        self.calls
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    pub fn call_count(&self) -> usize {
        self.calls
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .len()
    }

    fn record(&self, call: RecordedCall) {
        self.calls
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .push(call);
    }

    fn pop(&self) -> Result<ReplayReply, ProtoError> {
        self.script
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .pop_front()
            .ok_or_else(|| ProtoError::Transport("ReplayTransport 脚本已用尽".to_string()))
    }
}

impl AuthorizedTransport for ReplayTransport {
    fn send<'a>(
        &'a self,
        request: AuthorizedRequest<Request>,
    ) -> BoxFuture<'a, Result<Response, ProtoError>> {
        Box::pin(async move {
            let call = RecordedCall {
                profile_id: request.permit().profile_id(),
                scope: request.permit().scope().to_string(),
                class: request.permit().class(),
                method: request.request().method,
                url: request.request().url.clone(),
                query: request.request().query.clone(),
                form: request.request().form.clone(),
                referer: request.request().referer.clone(),
                cookies: request.request().cookies.clone(),
                binary: false,
            };
            self.record(call);
            let (permit, _request) = request.into_parts();
            let result = match self.pop()? {
                ReplayReply::Response(response) => Ok(response),
                ReplayReply::Binary(_) | ReplayReply::BinaryBody { .. } => {
                    Err(ProtoError::Transport(
                        "ReplayTransport 脚本类型不匹配：send 收到二进制响应".to_string(),
                    ))
                }
                ReplayReply::Error(err) => Err(err),
            };
            drop(permit);
            result
        })
    }

    fn fetch_binary<'a>(
        &'a self,
        request: AuthorizedRequest<BinaryRequest>,
    ) -> BoxFuture<'a, Result<BinaryResponse, ProtoError>> {
        Box::pin(async move {
            let call = RecordedCall {
                profile_id: request.permit().profile_id(),
                scope: request.permit().scope().to_string(),
                class: request.permit().class(),
                method: Method::Get,
                url: request.request().url.clone(),
                query: Vec::new(),
                form: Vec::new(),
                referer: request.request().referer.clone(),
                cookies: request.request().cookies.clone(),
                binary: true,
            };
            self.record(call);
            let (permit, request) = request.into_parts();
            let result = match self.pop()? {
                ReplayReply::Binary(response) => Ok(response),
                ReplayReply::BinaryBody { mut response, body } => {
                    if response.status == 200 && !request.path.as_os_str().is_empty() {
                        if let Some(parent) = request.path.parent() {
                            let _ = std::fs::create_dir_all(parent);
                        }
                        if let Err(err) = std::fs::write(&request.path, &body) {
                            drop(permit);
                            return Err(ProtoError::Transport(format!(
                                "ReplayTransport 写暂存文件失败：{err}"
                            )));
                        }
                        response.bytes = body.len() as u64;
                    }
                    Ok(response)
                }
                ReplayReply::Response(response) => Ok(BinaryResponse {
                    status: response.status,
                    location: response.location,
                    content_disposition: None,
                    bytes: 0,
                }),
                ReplayReply::Error(err) => Err(err),
            };
            drop(permit);
            result
        })
    }
}

/// 平台侧 `proto::Transport` 实现：每次 `send` / `fetch_binary` 先取 Gate Permit。
pub struct GateTransport {
    gate: Arc<Gate>,
    transport: Arc<dyn AuthorizedTransport>,
    profile_id: i64,
}

impl GateTransport {
    pub fn new(gate: Arc<Gate>, transport: Arc<dyn AuthorizedTransport>, profile_id: i64) -> Self {
        Self {
            gate,
            transport,
            profile_id,
        }
    }

    async fn acquire_permit(&self, scope: &str, class: GateClass) -> Result<Permit, ProtoError> {
        match self.gate.reserve(self.profile_id, scope, class) {
            Ok(permit) => Ok(permit),
            Err(GateError::Wait { wait_ms, .. })
                if wait_ms > 0 && wait_ms <= MAX_INLINE_GATE_WAIT_MS =>
            {
                tokio::time::sleep(Duration::from_millis(wait_ms as u64)).await;
                self.gate
                    .reserve(self.profile_id, scope, class)
                    .map_err(|err| gate_error_to_proto(err, scope))
            }
            Err(err) => Err(gate_error_to_proto(err, scope)),
        }
    }

    fn scope_and_class(url: &str, method: Method, binary: bool) -> (String, GateClass) {
        if let Some(id) = canonical_endpoint_id(url) {
            let class = class_of(id)
                .map(rate_to_gate)
                .unwrap_or_else(|| default_class(method, binary));
            (format!("endpoint:{id}"), class)
        } else {
            let base = url.split(['?', '#']).next().unwrap_or(url);
            (format!("endpoint:{base}"), default_class(method, binary))
        }
    }
}

impl GateTransport {
    /// 带显式 Gate scope 的二进制取回：CDN 按 origin 归一个 scope，不把签名路径写进节奏行。
    pub(crate) async fn fetch_binary_scoped(
        &self,
        request: BinaryRequest,
        scope: &str,
    ) -> Result<BinaryResponse, ProtoError> {
        let permit = self.acquire_permit(scope, GateClass::Binary).await?;
        let response = self
            .transport
            .fetch_binary(AuthorizedRequest::new(permit, request))
            .await?;
        if response.status == 401 {
            return Err(ProtoError::Auth);
        }
        Ok(response)
    }
}

impl Transport for GateTransport {
    async fn send(&self, request: Request) -> Result<Response, ProtoError> {
        let (scope, class) = Self::scope_and_class(&request.url, request.method, false);
        let permit = self.acquire_permit(&scope, class).await?;
        let response = self
            .transport
            .send(AuthorizedRequest::new(permit, request))
            .await?;
        if response.status == 401 {
            return Err(ProtoError::Auth);
        }
        Ok(response)
    }

    async fn fetch_binary(&self, request: BinaryRequest) -> Result<BinaryResponse, ProtoError> {
        let (scope, class) = Self::scope_and_class(&request.url, Method::Get, true);
        let permit = self.acquire_permit(&scope, class).await?;
        let response = self
            .transport
            .fetch_binary(AuthorizedRequest::new(permit, request))
            .await?;
        if response.status == 401 {
            return Err(ProtoError::Auth);
        }
        Ok(response)
    }
}

fn gate_error_to_proto(err: GateError, scope: &str) -> ProtoError {
    match err {
        GateError::Wait { until_ms, .. } | GateError::Backoff { until_ms, .. } => {
            ProtoError::Risk {
                endpoint: scope.to_string(),
                until: Some(until_ms),
            }
        }
        GateError::InvalidInput(message) => {
            ProtoError::Transport(format!("Gate 参数错误：{message}"))
        }
        GateError::Sqlite(err) => ProtoError::Transport(format!("Gate 读写失败：{err}")),
    }
}

fn rate_to_gate(class: RateClass) -> GateClass {
    match class {
        RateClass::Auth => GateClass::Auth,
        RateClass::Page => GateClass::Page,
        RateClass::List => GateClass::List,
        RateClass::Media => GateClass::Media,
        RateClass::Binary => GateClass::Binary,
        RateClass::Write => GateClass::Write,
    }
}

fn default_class(method: Method, binary: bool) -> GateClass {
    if binary {
        GateClass::Binary
    } else {
        match method {
            Method::Get => GateClass::Page,
            Method::Post => GateClass::Write,
        }
    }
}
