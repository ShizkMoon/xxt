//! Runner 的端口边界：`CommandPort` 是唯一的命令/资产传输缝，`AgentPort` 是类型化视图。
//!
//! 本机 dispatcher 与远程 HTTP 各实现 [`CommandPort`]，runner 只依赖 [`AgentPort`]；
//! 命令 id 与参数形状沿用现有 `study.*` 实现。端口不记录参数或返回值，秘密只留在内存。

use super::error::{AgentError, PortError};
use super::workspace::{MAX_ASSET_BYTES, is_sha256_hex, sha256_hex as digest_hex};
use crate::kernel::artifact::validate_artifact;
use crate::kernel::dispatcher::{CommandRequest, Context, Dispatcher, InvocationSource};
use crate::kernel::temp::TempRoot;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use std::fmt;
use std::future::Future;
use std::path::Path as FsPath;
use std::pin::Pin;
use std::time::Duration;
use tokio::sync::Mutex;
use xxt_core::contract::v2::{
    AgentClaim, AnswerResponse, AnswerSet, Artifact, ArtifactSource, AssetManifest,
    CompositeChildAnswer, JobStatus, ManifestAsset, StudyPending, parse_artifact_source,
};
const MAX_COMMAND_RESPONSE_BYTES: usize = 16 * 1024 * 1024;
const MAX_ERROR_BODY_BYTES: usize = 256 * 1024;
const REMOTE_CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const REMOTE_REQUEST_TIMEOUT: Duration = Duration::from_secs(60);
const BLOB_UPLOAD_TIMEOUT: Duration = Duration::from_secs(300);
pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;
pub trait CommandPort: Send {
    fn invoke(
        &mut self,
        command: &'static str,
        args: Value,
    ) -> BoxFuture<'_, Result<Value, PortError>>;
    fn fetch_blob(&mut self, _sha256: String) -> BoxFuture<'_, Result<Vec<u8>, PortError>> {
        Box::pin(async move {
            Err(PortError::new(
                "Unsupported",
                "当前端口不支持读取 blob".to_string(),
            ))
        })
    }
    fn put_blob(
        &mut self,
        _sha256: String,
        _bytes: Vec<u8>,
    ) -> BoxFuture<'_, Result<(), PortError>> {
        Box::pin(async move {
            Err(PortError::new(
                "Unsupported",
                "当前端口不支持上传 blob".to_string(),
            ))
        })
    }
    /// 远程端口必须始终忽略 manifest 中的 `path`，只经 [`CommandPort::fetch_blob`] 读取。
    fn trusts_local_asset_paths(&self) -> bool {
        false
    }
}
pub trait AgentPort: Send {
    fn pending(&mut self) -> BoxFuture<'_, Result<StudyPending, AgentError>>;
    fn claim(
        &mut self,
        run: Option<String>,
        lease: u32,
    ) -> BoxFuture<'_, Result<AgentClaim, AgentError>>;
    fn release(
        &mut self,
        run: String,
        claim_token: String,
    ) -> BoxFuture<'_, Result<(), AgentError>>;
    fn files(&mut self, run: String) -> BoxFuture<'_, Result<AssetManifest, AgentError>>;
    fn read_asset(&mut self, asset: ManifestAsset) -> BoxFuture<'_, Result<Vec<u8>, AgentError>>;
    fn answer(
        &mut self,
        run: String,
        claim_token: String,
        answers: AnswerSet,
    ) -> BoxFuture<'_, Result<JobStatus, AgentError>>;
}
pub struct CommandPortAgent<P> {
    port: P,
}
impl<P> CommandPortAgent<P> {
    pub fn new(port: P) -> Self {
        Self { port }
    }
    pub fn into_inner(self) -> P {
        self.port
    }
    pub fn inner(&self) -> &P {
        &self.port
    }
}
impl<P: CommandPort> CommandPortAgent<P> {
    fn call<'a, T: DeserializeOwned + Send + 'a>(
        &'a mut self,
        command: &'static str,
        args: Value,
    ) -> BoxFuture<'a, Result<T, AgentError>> {
        Box::pin(async move {
            let value =
                self.port
                    .invoke(command, args)
                    .await
                    .map_err(|error| AgentError::Port {
                        command: command.to_string(),
                        error,
                    })?;
            serde_json::from_value(value).map_err(|_| AgentError::Port {
                command: command.to_string(),
                error: PortError::new("ParseDrift", format!("{command} 的返回值不符合契约")),
            })
        })
    }
}
impl<P: CommandPort> AgentPort for CommandPortAgent<P> {
    fn pending(&mut self) -> BoxFuture<'_, Result<StudyPending, AgentError>> {
        Box::pin(async move { self.call("study.pending", json!({})).await })
    }
    fn claim(
        &mut self,
        run: Option<String>,
        lease: u32,
    ) -> BoxFuture<'_, Result<AgentClaim, AgentError>> {
        Box::pin(async move {
            let mut args = json!({ "lease": lease });
            if let Some(run) = run {
                args["run"] = Value::String(run);
            }
            self.call("study.claim", args).await
        })
    }
    fn release(
        &mut self,
        run: String,
        claim_token: String,
    ) -> BoxFuture<'_, Result<(), AgentError>> {
        Box::pin(async move {
            let _: AgentClaim = self
                .call("study.claim", json!({ "run": run, "release": claim_token }))
                .await?;
            Ok(())
        })
    }
    fn files(&mut self, run: String) -> BoxFuture<'_, Result<AssetManifest, AgentError>> {
        Box::pin(async move {
            self.call::<AssetManifest>("study.files", json!({ "run": run }))
                .await
        })
    }
    fn read_asset(&mut self, asset: ManifestAsset) -> BoxFuture<'_, Result<Vec<u8>, AgentError>> {
        Box::pin(async move {
            let sha256 = asset
                .sha256
                .clone()
                .ok_or_else(|| AgentError::asset("asset-manifest 缺少 sha256"))?;
            if !is_sha256_hex(&sha256) {
                fail! { AgentError::asset("asset-manifest 的 sha256 不是 64 位小写十六进制",) };
            }
            let expected = asset
                .bytes
                .ok_or_else(|| AgentError::asset("asset-manifest 缺少 bytes"))?;
            if expected > MAX_ASSET_BYTES {
                return Err(AgentError::asset("资产超过 200 MiB 上限"));
            }
            if self.port.trusts_local_asset_paths()
                && let Some(path) = asset.path.as_deref()
            {
                let bytes = read_local_asset(path, &sha256, expected).await?;
                return Ok(bytes);
            }
            let bytes = self
                .port
                .fetch_blob(sha256.clone())
                .await
                .map_err(|error| AgentError::port("GET /v1/blobs/{sha256}", error))?;
            if bytes.len() as u64 != expected {
                return Err(AgentError::asset("资产字节数与 asset-manifest 不一致"));
            }
            verify_digest(&bytes, &sha256)?;
            Ok(bytes)
        })
    }
    fn answer(
        &mut self,
        run: String,
        claim_token: String,
        mut answers: AnswerSet,
    ) -> BoxFuture<'_, Result<JobStatus, AgentError>> {
        Box::pin(async move {
            prepare_answer_artifacts(&mut self.port, &mut answers).await?;
            self.call::<JobStatus>(
                "study.answer",
                ojson! ( "run": run, "answers": answers, "claim_token": claim_token, ),
            )
            .await
        })
    }
}
async fn prepare_answer_artifacts<P: CommandPort>(
    port: &mut P,
    answers: &mut AnswerSet,
) -> Result<(), AgentError> {
    for answer in &mut answers.answers {
        let qid = answer.qid.clone();
        match &mut answer.response {
            AnswerResponse::Text(text) => {
                rewrite_artifacts(port, &qid, &mut text.artifacts).await?;
            }
            AnswerResponse::Composite(composite) => {
                for (child_qid, child) in &mut composite.answers {
                    if let CompositeChildAnswer::Text(text) = child {
                        rewrite_artifacts(port, child_qid, &mut text.artifacts).await?;
                    }
                }
            }
            _ => {}
        }
    }
    Ok(())
}
async fn rewrite_artifacts<P: CommandPort>(
    port: &mut P,
    qid: &str,
    artifacts: &mut Option<Vec<Artifact>>,
) -> Result<(), AgentError> {
    let Some(list) = artifacts.as_mut() else {
        return Ok(());
    };
    for artifact in list {
        let source = parse_artifact_source(&artifact.path)
            .map_err(|err| AgentError::invalid(format!("附件路径无效：{}", err.reason())))?;
        match source {
            ArtifactSource::Blob(sha256) => {
                artifact.path = format!("blob:{sha256}");
            }
            ArtifactSource::Local(path) => {
                let validated = validate_artifact(qid, artifact)
                    .map_err(|err| AgentError::invalid(err.to_string()))?;
                let bytes = tokio::fs::read(&path)
                    .await
                    .map_err(|_| AgentError::invalid("附件无法读取"))?;
                if bytes.len() as u64 != validated.bytes || digest_hex(&bytes) != validated.sha256 {
                    return Err(AgentError::invalid("附件在校验后发生变化"));
                }
                let sha256 = validated.sha256.clone();
                port.put_blob(sha256.clone(), bytes)
                    .await
                    .map_err(|error| AgentError::port("PUT /v1/blobs/{sha256}", error))?;
                artifact.path = format!("blob:{sha256}");
            }
        }
    }
    Ok(())
}
/// 不会并发进入。
pub struct LocalDispatcherPort {
    dispatcher: Dispatcher,
    ctx: Mutex<Context>,
    profile_id: i64,
}
impl LocalDispatcherPort {
    pub fn new(dispatcher: Dispatcher, ctx: Context, profile_id: i64) -> Self {
        Self {
            dispatcher,
            ctx: Mutex::new(ctx),
            profile_id,
        }
    }
}
impl CommandPort for LocalDispatcherPort {
    fn trusts_local_asset_paths(&self) -> bool {
        true
    }
    fn put_blob(&mut self, sha256: String, bytes: Vec<u8>) -> BoxFuture<'_, Result<(), PortError>> {
        Box::pin(async move {
            ensure_blob_sha(&sha256)?;
            let ctx = self.ctx.lock().await;
            let cas = crate::kernel::cas::Cas::new(ctx.temp.clone());
            let outcome = cas
                .put_bytes(Some(self.profile_id), &bytes, Some(&sha256))
                .map_err(|err| {
                    port_error_from_kernel(crate::kernel::error::KernelError::from(err))
                })?;
            if outcome.blob.sha256 != sha256 || outcome.blob.bytes != bytes.len() as u64 {
                fail! { PortError::new("BlobDigestMismatch", "blob 写入 CAS 后摘要不一致".to_string(),) };
            }
            Ok(())
        })
    }
    fn invoke(
        &mut self,
        command: &'static str,
        args: Value,
    ) -> BoxFuture<'_, Result<Value, PortError>> {
        Box::pin(async move {
            let mut ctx = self.ctx.lock().await;
            let request = CommandRequest::new(command, args, InvocationSource::Agent)
                .with_profile(self.profile_id);
            self.dispatcher
                .invoke(&mut ctx, request)
                .await
                .map_err(port_error_from_kernel)
        })
    }
}
fn port_error_from_kernel(error: crate::kernel::error::KernelError) -> PortError {
    let code = error_code(error.code());
    PortError {
        message: format!("内核返回错误（{code}）"),
        code,
        retryable: error.retryable(),
    }
}
pub struct RemoteHttpPort {
    client: reqwest::Client,
    base_url: String,
    api_key: String,
    profile: Option<String>,
}
impl fmt::Debug for RemoteHttpPort {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RemoteHttpPort")
            .field("base_url", &"<redacted>")
            .field("api_key", &"<redacted>")
            .field("profile", &self.profile)
            .finish()
    }
}
impl RemoteHttpPort {
    pub fn new(
        base_url: impl Into<String>,
        api_key: impl Into<String>,
        profile: Option<String>,
    ) -> Result<Self, AgentError> {
        #[allow(deprecated)]
        let _ = rustls::crypto::ring::default_provider().install_default();
        let client = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .connect_timeout(REMOTE_CONNECT_TIMEOUT)
            .timeout(REMOTE_REQUEST_TIMEOUT)
            .build()
            .map_err(|_| AgentError::config("无法创建远程 HTTP 客户端"))?;
        let base_url = base_url.into().trim_end_matches('/').to_string();
        if base_url.is_empty() {
            return Err(AgentError::config("远程 server 地址为空"));
        }
        if base_url.contains('?') || base_url.contains('#') {
            return Err(AgentError::config("远程 server 地址不能包含查询串或片段"));
        }
        Ok(Self {
            client,
            base_url,
            api_key: api_key.into(),
            profile,
        })
    }
    fn with_auth(&self, request: reqwest::RequestBuilder) -> reqwest::RequestBuilder {
        let request = request.bearer_auth(&self.api_key);
        match &self.profile {
            Some(profile) => request.header("X-XXT-Profile", profile),
            None => request,
        }
    }
}
impl CommandPort for RemoteHttpPort {
    fn invoke(
        &mut self,
        command: &'static str,
        args: Value,
    ) -> BoxFuture<'_, Result<Value, PortError>> {
        Box::pin(async move {
            let url = format!("{}/v1/commands/{command}", self.base_url);
            let body = serde_json::to_vec(&args)
                .map_err(|_| PortError::new("InvalidArgs", "无法序列化命令参数".to_string()))?;
            let request = self.with_auth(
                self.client
                    .post(&url)
                    .header(reqwest::header::CONTENT_TYPE, "application/json")
                    .body(body),
            );
            let response = request.send().await.map_err(|err| transport_error(&err))?;
            let status = response.status();
            if status.is_success() {
                let bytes = read_limited(
                    response,
                    MAX_COMMAND_RESPONSE_BYTES,
                    "命令响应",
                    "PayloadTooLarge",
                )
                .await?;
                let mut value = serde_json::from_slice::<Value>(&bytes).map_err(|_| {
                    PortError::new("ParseDrift", format!("{command} 的 HTTP 响应不是 JSON"))
                })?;
                if command == "study.files" {
                    strip_asset_paths(&mut value);
                }
                Ok(value)
            } else {
                Err(response_port_error(response, command).await)
            }
        })
    }
    fn fetch_blob(&mut self, sha256: String) -> BoxFuture<'_, Result<Vec<u8>, PortError>> {
        Box::pin(async move {
            ensure_blob_sha(&sha256)?;
            let url = format!("{}/v1/blobs/{sha256}", self.base_url);
            let request = self.with_auth(self.client.get(&url));
            let response = request.send().await.map_err(|err| transport_error(&err))?;
            let status = response.status();
            if !status.is_success() {
                fail! { PortError::new("Transport", "下载 blob 失败".to_string()) .retryable(status.is_server_error()) };
            }
            let bytes =
                read_limited(response, MAX_ASSET_BYTES as usize, "blob", "BlobTooLarge").await?;
            let actual = digest_hex(&bytes);
            if actual != sha256 {
                fail! { PortError::new("BlobDigestMismatch", "下载的 blob 与声明 sha256 不一致".to_string(),) };
            }
            Ok(bytes)
        })
    }
    fn put_blob(&mut self, sha256: String, bytes: Vec<u8>) -> BoxFuture<'_, Result<(), PortError>> {
        Box::pin(async move {
            ensure_blob_sha(&sha256)?;
            let url = format!("{}/v1/blobs/{sha256}", self.base_url);
            let request = self.with_auth(
                self.client
                    .put(&url)
                    .timeout(BLOB_UPLOAD_TIMEOUT)
                    .header(reqwest::header::CONTENT_TYPE, "application/octet-stream")
                    .body(bytes),
            );
            let response = request.send().await.map_err(|err| transport_error(&err))?;
            let status = response.status();
            if status.is_success() {
                return Ok(());
            }
            Err(response_port_error(response, "blob put").await)
        })
    }
}
fn envelope_error(bytes: &[u8], status: reqwest::StatusCode, command: &str) -> PortError {
    let Some(envelope) =
        serde_json::from_slice::<xxt_core::contract::v2::ErrorEnvelope>(bytes).ok()
    else {
        return PortError::new(
            "Transport",
            format!("{command} 返回 HTTP {}", status.as_u16()),
        )
        .retryable(status.is_server_error());
    };
    let code = error_code(envelope.error.code);
    PortError {
        code: code.clone(),
        message: format!("服务端返回错误（{code}）"),
        retryable: envelope.error.retryable,
    }
}
fn error_code(code: impl serde::Serialize) -> String {
    serde_json::to_value(code)
        .ok()
        .and_then(|value| value.as_str().map(str::to_string))
        .unwrap_or_else(|| "Internal".to_string())
}
fn ensure_blob_sha(sha256: &str) -> Result<(), PortError> {
    if is_sha256_hex(sha256) {
        Ok(())
    } else {
        Err(PortError::new(
            "InvalidArgs",
            "blob sha256 必须是 64 位小写十六进制".to_string(),
        ))
    }
}
async fn response_port_error(response: reqwest::Response, command: &str) -> PortError {
    let status = response.status();
    let bytes = read_limited(
        response,
        MAX_ERROR_BODY_BYTES,
        "错误响应",
        "PayloadTooLarge",
    )
    .await
    .unwrap_or_default();
    envelope_error(&bytes, status, command)
}
fn transport_error(error: &reqwest::Error) -> PortError {
    let message = if error.is_timeout() {
        "HTTP 请求超时"
    } else if error.is_connect() {
        "无法连接服务端"
    } else {
        "HTTP 请求失败"
    };
    PortError::new("Transport", message.to_string()).retryable(true)
}
async fn read_limited(
    mut response: reqwest::Response,
    limit: usize,
    label: &str,
    oversize_code: &str,
) -> Result<Vec<u8>, PortError> {
    let oversize = || PortError::new(oversize_code, format!("{label}超过大小上限"));
    if response
        .content_length()
        .is_some_and(|length| length > limit as u64)
    {
        return Err(oversize());
    }
    let mut out = Vec::new();
    loop {
        match response.chunk().await {
            Ok(Some(chunk)) => {
                if out.len().saturating_add(chunk.len()) > limit {
                    return Err(oversize());
                }
                out.extend_from_slice(&chunk);
            }
            Ok(None) => break,
            Err(_) => {
                return Err(PortError::new("Transport", format!("读取{label}失败")).retryable(true));
            }
        }
    }
    Ok(out)
}
fn strip_asset_paths(value: &mut Value) {
    if let Some(assets) = value.get_mut("assets").and_then(Value::as_array_mut) {
        for asset in assets {
            if let Some(object) = asset.as_object_mut() {
                object.remove("path");
            }
        }
    }
}
fn verify_digest(bytes: &[u8], expected: &str) -> Result<(), AgentError> {
    if digest_hex(bytes) != expected {
        fail! { AgentError::asset("资产内容与 asset-manifest 的 sha256 不一致",) };
    }
    Ok(())
}
async fn read_local_asset(path: &str, sha256: &str, expected: u64) -> Result<Vec<u8>, AgentError> {
    use tokio::io::AsyncReadExt as _;
    let path = FsPath::new(path);
    if !path.is_absolute() {
        return Err(AgentError::asset("资产本地路径必须是绝对路径"));
    }
    let assets_root = TempRoot::new()
        .assets_dir()
        .map_err(|_| AgentError::asset("资产目录不可用"))?
        .canonicalize()
        .map_err(|_| AgentError::asset("资产目录不可用"))?;
    if expected > MAX_ASSET_BYTES {
        return Err(AgentError::asset("资产超过 200 MiB 上限"));
    }
    let meta = tokio::fs::symlink_metadata(path)
        .await
        .map_err(|_| AgentError::asset("资产本地文件不可读"))?;
    check_local_meta(&meta, expected)?;
    let canonical = tokio::fs::canonicalize(path)
        .await
        .map_err(|_| AgentError::asset("资产本地路径无法解析"))?;
    if !canonical.starts_with(&assets_root) {
        return Err(AgentError::asset("资产本地路径不在资产目录内"));
    }
    let canonical_meta = tokio::fs::symlink_metadata(&canonical)
        .await
        .map_err(|_| AgentError::asset("资产本地文件不可读"))?;
    check_local_meta(&canonical_meta, expected)?;
    let file = tokio::fs::File::open(&canonical)
        .await
        .map_err(|_| AgentError::asset("读取资产本地文件失败"))?;
    let mut limited = file.take(expected + 1);
    let mut bytes = Vec::with_capacity(expected as usize);
    limited
        .read_to_end(&mut bytes)
        .await
        .map_err(|_| AgentError::asset("读取资产本地文件失败"))?;
    if bytes.len() as u64 != expected {
        return Err(AgentError::asset("资产字节数与 asset-manifest 不一致"));
    }
    verify_digest(&bytes, sha256)?;
    Ok(bytes)
}
fn check_local_meta(meta: &std::fs::Metadata, expected: u64) -> Result<(), AgentError> {
    if meta.file_type().is_symlink() || !meta.is_file() {
        return Err(AgentError::asset("资产本地路径不是常规文件或为符号链接"));
    }
    if meta.len() != expected {
        return Err(AgentError::asset("资产字节数与 asset-manifest 不一致"));
    }
    Ok(())
}
pub fn local_port(
    dispatcher: Dispatcher,
    ctx: Context,
    profile_id: i64,
) -> CommandPortAgent<LocalDispatcherPort> {
    CommandPortAgent::new(LocalDispatcherPort::new(dispatcher, ctx, profile_id))
}
pub fn remote_port(
    base_url: impl Into<String>,
    api_key: impl Into<String>,
    profile: Option<String>,
) -> Result<CommandPortAgent<RemoteHttpPort>, AgentError> {
    Ok(CommandPortAgent::new(RemoteHttpPort::new(
        base_url, api_key, profile,
    )?))
}
