//! Runner 的端口边界：`CommandPort` 是唯一的命令/资产传输缝，`AgentPort` 是类型化视图。
//!
//! 本机 dispatcher 与远程 HTTP 各实现 [`CommandPort`]，runner 只依赖 [`AgentPort`]；
//! 命令 id 与参数形状沿用现有 `study.*` 实现。端口不记录参数或返回值，秘密只留在内存。

use std::fmt;
use std::future::Future;
use std::path::Path as FsPath;
use std::pin::Pin;
use std::time::Duration;

use serde::de::DeserializeOwned;
use serde_json::{json, Value};
use tokio::sync::Mutex;
use xxt_core::contract::v2::{
    AgentClaim, AnswerSet, AssetManifest, JobStatus, ManifestAsset, StudyPending,
};

use crate::kernel::dispatcher::{CommandRequest, Context, Dispatcher, InvocationSource};
use crate::kernel::temp::TempRoot;

use super::error::{AgentError, PortError};
use super::workspace::MAX_ASSET_BYTES;

const MAX_COMMAND_RESPONSE_BYTES: usize = 16 * 1024 * 1024;
const MAX_ERROR_BODY_BYTES: usize = 256 * 1024;
const REMOTE_CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const REMOTE_REQUEST_TIMEOUT: Duration = Duration::from_secs(60);

/// 装箱的异步 future；与本仓库其他端口接口同形（`Send` 约束可交给 `tokio::spawn`）。
pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// 最底层命令端口：JSON 进、JSON 出，只有 read/act 两类 `study.*` 调用与 blob 读取。
///
/// `fetch_blob` 给远程端口下载 `/v1/blobs/<sha256>`；本机端口在 asset-manifest 带 `path`
/// 时不需要它。默认实现返回 `Unsupported`，不静默返回空字节。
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

    /// 只有本机 dispatcher 端口返回的 `path` 才可能指向 TempRoot 的资产 CAS；
    /// 远程端口必须始终忽略 manifest 中的 `path`，只经 [`CommandPort::fetch_blob`] 读取。
    fn trusts_local_asset_paths(&self) -> bool {
        false
    }
}

/// Runner 使用的高层类型化端口；所有方法返回 [`AgentError`]，不暴露令牌以外的敏感内容。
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

/// 把 [`CommandPort`] 适配成 [`AgentPort`]：统一构造 `study.*` 参数与解析输出。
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
                .ok_or_else(|| AgentError::Asset("asset-manifest 缺少 sha256".to_string()))?;
            if !is_sha256_hex(&sha256) {
                return Err(AgentError::Asset(
                    "asset-manifest 的 sha256 不是 64 位小写十六进制".to_string(),
                ));
            }
            let expected = asset
                .bytes
                .ok_or_else(|| AgentError::Asset("asset-manifest 缺少 bytes".to_string()))?;
            if expected > MAX_ASSET_BYTES {
                return Err(AgentError::Asset("资产超过 200 MiB 上限".to_string()));
            }
            if self.port.trusts_local_asset_paths() {
                if let Some(path) = asset.path.as_deref() {
                    let bytes = read_local_asset(path, &sha256, expected).await?;
                    return Ok(bytes);
                }
            }
            let bytes = self
                .port
                .fetch_blob(sha256.clone())
                .await
                .map_err(|error| AgentError::Port {
                    command: "GET /v1/blobs/{sha256}".to_string(),
                    error,
                })?;
            if bytes.len() as u64 != expected {
                return Err(AgentError::Asset(
                    "资产字节数与 asset-manifest 不一致".to_string(),
                ));
            }
            verify_digest(&bytes, &sha256)?;
            Ok(bytes)
        })
    }

    fn answer(
        &mut self,
        run: String,
        claim_token: String,
        answers: AnswerSet,
    ) -> BoxFuture<'_, Result<JobStatus, AgentError>> {
        Box::pin(async move {
            self.call::<JobStatus>(
                "study.answer",
                json!({
                    "run": run,
                    "answers": answers,
                    "claim_token": claim_token,
                }),
            )
            .await
        })
    }
}

/// 本机 dispatcher 端口：与 `xxt agent run` 同机共享 `Context`（Store、TempRoot、配置）。
///
/// `Context` 内的 `Store` 是单连接，因此用异步互斥串行化调用；runner 自身顺序执行，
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
    let code = serde_json::to_value(error.code())
        .ok()
        .and_then(|value| value.as_str().map(str::to_string))
        .unwrap_or_else(|| "Internal".to_string());
    PortError {
        message: format!("内核返回错误（{code}）"),
        code,
        retryable: error.retryable(),
    }
}

/// 远程 HTTP 端口：`POST /v1/commands/{id}` 与 `GET /v1/blobs/{sha256}`。
///
/// API key 只在内存与 `Authorization` 头里，不写日志、不写工作区；`Debug` 打码。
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
            .map_err(|_| AgentError::Config("无法创建远程 HTTP 客户端".to_string()))?;
        let base_url = base_url.into().trim_end_matches('/').to_string();
        if base_url.is_empty() {
            return Err(AgentError::Config("远程 server 地址为空".to_string()));
        }
        if base_url.contains('?') || base_url.contains('#') {
            return Err(AgentError::Config(
                "远程 server 地址不能包含查询串或片段".to_string(),
            ));
        }
        Ok(Self {
            client,
            base_url,
            api_key: api_key.into(),
            profile,
        })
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
            let mut request = self
                .client
                .post(&url)
                .header(reqwest::header::CONTENT_TYPE, "application/json")
                .body(body)
                .bearer_auth(&self.api_key);
            if let Some(profile) = &self.profile {
                request = request.header("X-XXT-Profile", profile);
            }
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
                let bytes = read_limited(
                    response,
                    MAX_ERROR_BODY_BYTES,
                    "错误响应",
                    "PayloadTooLarge",
                )
                .await
                .unwrap_or_default();
                let envelope =
                    serde_json::from_slice::<xxt_core::contract::v2::ErrorEnvelope>(&bytes).ok();
                match envelope {
                    Some(envelope) => {
                        let code = serde_json::to_value(envelope.error.code)
                            .ok()
                            .and_then(|value| value.as_str().map(str::to_string))
                            .unwrap_or_else(|| "Internal".to_string());
                        Err(PortError {
                            code: code.clone(),
                            // 不透出服务端自由文本，避免 objectid、URL query、cookie 或题干。
                            message: format!("服务端返回错误（{code}）"),
                            retryable: envelope.error.retryable,
                        })
                    }
                    None => Err(PortError::new(
                        "Transport",
                        format!("{command} 返回 HTTP {}", status.as_u16()),
                    )
                    .retryable(status.is_server_error())),
                }
            }
        })
    }

    fn fetch_blob(&mut self, sha256: String) -> BoxFuture<'_, Result<Vec<u8>, PortError>> {
        Box::pin(async move {
            if !is_sha256_hex(&sha256) {
                return Err(PortError::new(
                    "InvalidArgs",
                    "blob sha256 必须是 64 位小写十六进制".to_string(),
                ));
            }
            let url = format!("{}/v1/blobs/{sha256}", self.base_url);
            let mut request = self.client.get(&url).bearer_auth(&self.api_key);
            if let Some(profile) = &self.profile {
                request = request.header("X-XXT-Profile", profile);
            }
            let response = request.send().await.map_err(|err| transport_error(&err))?;
            let status = response.status();
            if !status.is_success() {
                return Err(PortError::new("Transport", "下载 blob 失败".to_string())
                    .retryable(status.is_server_error()));
            }
            let bytes =
                read_limited(response, MAX_ASSET_BYTES as usize, "blob", "BlobTooLarge").await?;
            let actual = digest_hex(&bytes);
            if actual != sha256 {
                return Err(PortError::new(
                    "BlobDigestMismatch",
                    "下载的 blob 与声明 sha256 不一致".to_string(),
                ));
            }
            Ok(bytes)
        })
    }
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
    if let Some(length) = response.content_length() {
        if length > limit as u64 {
            return Err(PortError::new(
                oversize_code,
                format!("{label}超过大小上限"),
            ));
        }
    }
    let mut out = Vec::new();
    loop {
        match response.chunk().await {
            Ok(Some(chunk)) => {
                if out.len().saturating_add(chunk.len()) > limit {
                    return Err(PortError::new(
                        oversize_code,
                        format!("{label}超过大小上限"),
                    ));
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

fn digest_hex(bytes: &[u8]) -> String {
    use sha2::{Digest as _, Sha256};
    let digest = Sha256::digest(bytes);
    let mut out = String::with_capacity(digest.len() * 2);
    for byte in digest {
        use std::fmt::Write as _;
        let _ = write!(out, "{byte:02x}");
    }
    out
}

fn verify_digest(bytes: &[u8], expected: &str) -> Result<(), AgentError> {
    if digest_hex(bytes) != expected {
        return Err(AgentError::Asset(
            "资产内容与 asset-manifest 的 sha256 不一致".to_string(),
        ));
    }
    Ok(())
}

async fn read_local_asset(path: &str, sha256: &str, expected: u64) -> Result<Vec<u8>, AgentError> {
    use tokio::io::AsyncReadExt as _;

    let path = FsPath::new(path);
    if !path.is_absolute() {
        return Err(AgentError::Asset("资产本地路径必须是绝对路径".to_string()));
    }
    let assets_root = TempRoot::new()
        .assets_dir()
        .map_err(|_| AgentError::Asset("资产目录不可用".to_string()))?
        .canonicalize()
        .map_err(|_| AgentError::Asset("资产目录不可用".to_string()))?;
    let meta = tokio::fs::symlink_metadata(path)
        .await
        .map_err(|_| AgentError::Asset("资产本地文件不可读".to_string()))?;
    if meta.file_type().is_symlink() || !meta.is_file() {
        return Err(AgentError::Asset(
            "资产本地路径不是常规文件或为符号链接".to_string(),
        ));
    }
    if meta.len() != expected {
        return Err(AgentError::Asset(
            "资产字节数与 asset-manifest 不一致".to_string(),
        ));
    }
    if expected > MAX_ASSET_BYTES {
        return Err(AgentError::Asset("资产超过 200 MiB 上限".to_string()));
    }
    let canonical = tokio::fs::canonicalize(path)
        .await
        .map_err(|_| AgentError::Asset("资产本地路径无法解析".to_string()))?;
    if !canonical.starts_with(&assets_root) {
        return Err(AgentError::Asset("资产本地路径不在资产目录内".to_string()));
    }
    let canonical_meta = tokio::fs::symlink_metadata(&canonical)
        .await
        .map_err(|_| AgentError::Asset("资产本地文件不可读".to_string()))?;
    if canonical_meta.file_type().is_symlink() || !canonical_meta.is_file() {
        return Err(AgentError::Asset(
            "资产本地路径不是常规文件或为符号链接".to_string(),
        ));
    }
    if canonical_meta.len() != expected {
        return Err(AgentError::Asset(
            "资产字节数与 asset-manifest 不一致".to_string(),
        ));
    }
    let file = tokio::fs::File::open(&canonical)
        .await
        .map_err(|_| AgentError::Asset("读取资产本地文件失败".to_string()))?;
    let mut limited = file.take(expected + 1);
    let mut bytes = Vec::with_capacity(expected as usize);
    limited
        .read_to_end(&mut bytes)
        .await
        .map_err(|_| AgentError::Asset("读取资产本地文件失败".to_string()))?;
    if bytes.len() as u64 != expected {
        return Err(AgentError::Asset(
            "资产字节数与 asset-manifest 不一致".to_string(),
        ));
    }
    verify_digest(&bytes, sha256)?;
    Ok(bytes)
}

fn is_sha256_hex(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
}

/// 供 CLI/serve 构造本机端口时的便捷函数（driver 与端口解耦，不依赖 CLI/HTTP）。
pub fn local_port(
    dispatcher: Dispatcher,
    ctx: Context,
    profile_id: i64,
) -> CommandPortAgent<LocalDispatcherPort> {
    CommandPortAgent::new(LocalDispatcherPort::new(dispatcher, ctx, profile_id))
}

/// 供 CLI 构造远程端口。
pub fn remote_port(
    base_url: impl Into<String>,
    api_key: impl Into<String>,
    profile: Option<String>,
) -> Result<CommandPortAgent<RemoteHttpPort>, AgentError> {
    Ok(CommandPortAgent::new(RemoteHttpPort::new(
        base_url, api_key, profile,
    )?))
}
