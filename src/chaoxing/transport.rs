//! 带授权会话的 HTTP 传输实现与请求闸门。

use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use crate::kernel::command::BoxFuture;
use crate::kernel::gate::{AuthorizedRequest, Gate, GateClass, GateError, Permit};
use crate::proto::class::{RateClass, canonical_endpoint_id, class_of};
use crate::proto::error::ProtoError;
use crate::proto::transport::{
    BinaryRequest, BinaryResponse, HttpTransport, Method, Request, Response, Transport,
    UploadRequest,
};

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

pub const MAX_INLINE_GATE_WAIT_MS: i64 = 5_000;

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
            let (permit, _request) = request.into_parts();
            drop(permit);
            Err(ProtoError::Transport(
                "该 Transport 不支持二进制下载".to_string(),
            ))
        })
    }

    fn send_upload<'a>(
        &'a self,
        request: AuthorizedRequest<UploadRequest>,
    ) -> BoxFuture<'a, Result<Response, ProtoError>> {
        Box::pin(async move {
            let (permit, _request) = request.into_parts();
            drop(permit);
            Err(ProtoError::Transport(
                "该 Transport 不支持 multipart 上传".to_string(),
            ))
        })
    }
}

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

macro_rules! forward_authorized {
    ($self:ident, $call:ident, $request:expr) => {
        Box::pin(async move {
            let (permit, request) = $request.into_parts();
            let result = <HttpTransport as Transport>::$call(&$self.inner, request).await;
            drop(permit);
            result
        })
    };
}

impl AuthorizedTransport for HttpAuthorizedTransport {
    fn send<'a>(
        &'a self,
        request: AuthorizedRequest<Request>,
    ) -> BoxFuture<'a, Result<Response, ProtoError>> {
        forward_authorized!(self, send, request)
    }

    fn fetch_binary<'a>(
        &'a self,
        request: AuthorizedRequest<BinaryRequest>,
    ) -> BoxFuture<'a, Result<BinaryResponse, ProtoError>> {
        forward_authorized!(self, fetch_binary, request)
    }

    fn send_upload<'a>(
        &'a self,
        request: AuthorizedRequest<UploadRequest>,
    ) -> BoxFuture<'a, Result<Response, ProtoError>> {
        forward_authorized!(self, send_upload, request)
    }
}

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
    pub upload: Option<RecordedUpload>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecordedUpload {
    pub file_field: String,
    pub file_name: String,
    pub file_mime: String,
    pub file_path: PathBuf,
    pub max_bytes: u64,
}

#[derive(Debug)]
pub enum ReplayReply {
    Response(Response),
    Binary(BinaryResponse),
    BinaryBody {
        response: BinaryResponse,
        body: Vec<u8>,
    },
    Error(ProtoError),
}

struct ScriptedReply {
    delay: Option<Duration>,
    reply: ReplayReply,
}

pub struct ReplayTransport {
    script: Mutex<VecDeque<ScriptedReply>>,
    calls: Mutex<Vec<RecordedCall>>,
}

impl ReplayTransport {
    pub fn new(script: Vec<ReplayReply>) -> Self {
        Self {
            script: Mutex::new(
                script
                    .into_iter()
                    .map(|reply| ScriptedReply { delay: None, reply })
                    .collect(),
            ),
            calls: Mutex::new(Vec::new()),
        }
    }

    pub fn push(&self, reply: ReplayReply) {
        lock(&self.script).push_back(ScriptedReply { delay: None, reply });
    }

    pub fn push_delayed(&self, delay: Duration, reply: ReplayReply) {
        lock(&self.script).push_back(ScriptedReply {
            delay: Some(delay),
            reply,
        });
    }

    pub fn calls(&self) -> Vec<RecordedCall> {
        lock(&self.calls).clone()
    }

    pub fn call_count(&self) -> usize {
        lock(&self.calls).len()
    }

    fn record(&self, call: RecordedCall) {
        lock(&self.calls).push(call);
    }

    fn pop(&self) -> Result<ScriptedReply, ProtoError> {
        lock(&self.script)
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
                upload: None,
            };
            self.record(call);
            let (permit, _request) = request.into_parts();
            let scripted = self.pop()?;
            if let Some(delay) = scripted.delay {
                tokio::time::sleep(delay).await;
            }
            let result = match scripted.reply {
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
                upload: None,
            };
            self.record(call);
            let (permit, request) = request.into_parts();
            let scripted = self.pop()?;
            if let Some(delay) = scripted.delay {
                tokio::time::sleep(delay).await;
            }
            let result = match scripted.reply {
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

    fn send_upload<'a>(
        &'a self,
        request: AuthorizedRequest<UploadRequest>,
    ) -> BoxFuture<'a, Result<Response, ProtoError>> {
        Box::pin(async move {
            let upload = request.request();
            let call = RecordedCall {
                profile_id: request.permit().profile_id(),
                scope: request.permit().scope().to_string(),
                class: request.permit().class(),
                method: Method::Post,
                url: upload.url.clone(),
                query: upload.query.clone(),
                form: upload.fields.clone(),
                referer: upload.referer.clone(),
                cookies: upload.cookies.clone(),
                binary: false,
                upload: Some(RecordedUpload {
                    file_field: upload.file_field.clone(),
                    file_name: upload.file_name.clone(),
                    file_mime: upload.file_mime.clone(),
                    file_path: upload.file_path.clone(),
                    max_bytes: upload.max_bytes,
                }),
            };
            self.record(call);
            let (permit, _request) = request.into_parts();
            let scripted = self.pop()?;
            if let Some(delay) = scripted.delay {
                tokio::time::sleep(delay).await;
            }
            let result = match scripted.reply {
                ReplayReply::Response(response) => Ok(response),
                ReplayReply::Binary(_) | ReplayReply::BinaryBody { .. } => {
                    Err(ProtoError::Transport(
                        "ReplayTransport 脚本类型不匹配：send_upload 收到二进制响应".to_string(),
                    ))
                }
                ReplayReply::Error(err) => Err(err),
            };
            drop(permit);
            result
        })
    }
}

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

macro_rules! gate_call {
    ($self:ident, $request:expr, $scope:expr, $class:expr, $call:ident) => {{
        let permit = $self.acquire_permit($scope, $class).await?;
        let response = $self
            .transport
            .$call(AuthorizedRequest::new(permit, $request))
            .await?;
        if response.status == 401 {
            return Err(ProtoError::Auth);
        }
        Ok(response)
    }};
}

impl GateTransport {
    pub(crate) async fn fetch_binary_scoped(
        &self,
        request: BinaryRequest,
        scope: &str,
    ) -> Result<BinaryResponse, ProtoError> {
        gate_call!(self, request, scope, GateClass::Binary, fetch_binary)
    }
}

impl Transport for GateTransport {
    async fn send(&self, request: Request) -> Result<Response, ProtoError> {
        let (scope, class) = Self::scope_and_class(&request.url, request.method, false);
        gate_call!(self, request, &scope, class, send)
    }

    async fn fetch_binary(&self, request: BinaryRequest) -> Result<BinaryResponse, ProtoError> {
        let (scope, class) = Self::scope_and_class(&request.url, Method::Get, true);
        gate_call!(self, request, &scope, class, fetch_binary)
    }

    async fn send_upload(&self, request: UploadRequest) -> Result<Response, ProtoError> {
        let (scope, class) = Self::scope_and_class(&request.url, Method::Post, false);
        gate_call!(self, request, &scope, class, send_upload)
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
