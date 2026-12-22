//! 远程客户端库（设计 §5.9）：`RemoteClient` 经 `/v1` HTTP API 使用 manifest / schema /
//! command / events / runs / blobs。Bearer key 只在请求头出现，不进 Debug / 错误消息。
//!
//! 响应错误体是 `xxt.error/v1` 时还原为同一 [`KernelError`]（保留 code / next / details），
//! 因此调用方可直接按 CLI 同一退出码与 HTTP 状态映射处理。NDJSON 事件流按行解析；
//! `get_blob` 把响应流式写入调用方给出的本地路径（通常由调用方放在本机 TempRoot 下）。

use std::fmt;
use std::path::{Path, PathBuf};
use std::time::Duration;

use reqwest::Method;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest as _, Sha256};
use xxt_core::contract::v2::{
    ErrorCode, ErrorEnvelope, EventRecord, EventsPage, JobStatus, Manifest, SchemaDoc,
};

use crate::kernel::error::{KernelError, NextStep};
use crate::kernel::random_hex;

/// `PUT /v1/blobs/{sha256}` 响应的 schema 版本。
pub const BLOB_SCHEMA_VERSION: &str = "xxt.blob/v1";

/// 普通请求（manifest / schema / command / run）的总超时（秒）。
const REQUEST_TIMEOUT_SECS: u64 = 60;
/// 事件长轮询在服务端 wait 之外的总超时余量（秒）。
const EVENTS_GRACE_SECS: u64 = 10;
/// 服务端事件等待缺省与上限（秒）。
const EVENTS_DEFAULT_WAIT_SECS: u32 = 30;
const EVENTS_MAX_WAIT_SECS: u32 = 60;
/// blob 传输总超时（秒），覆盖 200 MiB 上传/下载。
const BLOB_TIMEOUT_SECS: u64 = 300;
/// JSON 成功响应体上限（字节）。
const MAX_JSON_RESPONSE_BYTES: usize = 8 * 1024 * 1024;
/// 错误响应体读取上限（字节）。
const MAX_ERROR_RESPONSE_BYTES: usize = 64 * 1024;
/// NDJSON 单行与未断行累计缓冲上限（字节）。
const MAX_NDJSON_LINE_BYTES: usize = 1024 * 1024;
const MAX_NDJSON_BUFFER_BYTES: usize = 2 * 1024 * 1024;

/// 远程客户端。`api_key` 不实现 Display，`Debug` 打码。
pub struct RemoteClient {
    base_url: String,
    api_key: String,
    profile: Option<String>,
    http: reqwest::Client,
}

impl fmt::Debug for RemoteClient {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RemoteClient")
            .field("base_url", &redacted_base_url(&self.base_url))
            .field("api_key", &"<redacted>")
            .field("profile", &self.profile)
            .finish()
    }
}

/// Debug 输出只保留 scheme/host/path；userinfo、query、fragment 一律去掉。
fn redacted_base_url(base_url: &str) -> String {
    match url::Url::parse(base_url) {
        Ok(mut url) => {
            let _ = url.set_username("");
            let _ = url.set_password(None);
            url.set_query(None);
            url.set_fragment(None);
            url.to_string()
        }
        Err(_) => "<redacted>".to_string(),
    }
}

/// `PUT /v1/blobs/{sha256}` 的输出（`xxt.blob/v1`）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BlobPutReply {
    pub schema_version: String,
    pub sha256: String,
    pub bytes: u64,
    pub mime: String,
    pub reused: bool,
}

impl RemoteClient {
    /// 构造客户端；`base_url` 形如 `https://host`（`http://127.0.0.1:7777` 用于测试），
    /// `profile` 传入时作为 `X-XXT-Profile` 头（绑定 key 可省略）。
    pub fn new(
        base_url: impl Into<String>,
        api_key: impl Into<String>,
        profile: Option<String>,
    ) -> Result<Self, KernelError> {
        let base_url = base_url.into().trim_end_matches('/').to_string();
        if base_url.is_empty() {
            return Err(KernelError::invalid_args("base_url 不能为空"));
        }
        let parsed = url::Url::parse(&base_url)
            .map_err(|err| KernelError::invalid_args(format!("base_url 不是合法 URL：{err}")))?;
        if !matches!(parsed.scheme(), "http" | "https") || parsed.host_str().is_none() {
            return Err(KernelError::invalid_args(
                "base_url 只支持 http / https 且必须有主机名",
            ));
        }
        if !parsed.username().is_empty() || parsed.password().is_some() {
            return Err(KernelError::invalid_args("base_url 不能包含 userinfo"));
        }
        let api_key = api_key.into();
        if api_key.trim().is_empty() {
            return Err(KernelError::invalid_args("api_key 不能为空"));
        }
        #[allow(deprecated)]
        let _ = rustls::crypto::ring::default_provider().install_default();
        let http = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(10))
            .timeout(Duration::from_secs(REQUEST_TIMEOUT_SECS))
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .map_err(|err| KernelError::internal(format!("初始化远程 HTTP 客户端失败：{err}")))?;
        Ok(Self {
            base_url,
            api_key,
            profile,
            http,
        })
    }

    fn request(
        &self,
        method: Method,
        path: &str,
        query: &[(String, String)],
    ) -> reqwest::RequestBuilder {
        let url = format!("{}{}", self.base_url, path);
        let mut builder = self.http.request(method, url).bearer_auth(&self.api_key);
        if let Some(profile) = &self.profile {
            builder = builder.header("X-XXT-Profile", profile);
        }
        if !query.is_empty() {
            builder = builder.query(query);
        }
        builder
    }

    async fn send_checked(
        &self,
        builder: reqwest::RequestBuilder,
        action: &str,
    ) -> Result<reqwest::Response, KernelError> {
        let response = builder
            .send()
            .await
            .map_err(|err| transport_error(action, &err))?;
        if response.status().is_success() {
            Ok(response)
        } else {
            Err(parse_error_response(response).await)
        }
    }

    async fn send_json<T: DeserializeOwned>(
        &self,
        builder: reqwest::RequestBuilder,
        action: &str,
    ) -> Result<T, KernelError> {
        let response = self.send_checked(builder, action).await?;
        let bytes = read_response_limited(response, MAX_JSON_RESPONSE_BYTES, action).await?;
        serde_json::from_slice(&bytes).map_err(|err| {
            KernelError::new(
                ErrorCode::ParseDrift,
                format!("{action} 响应 JSON 解析失败：{err}"),
            )
        })
    }

    /// `GET /v1/manifest`（按 key scope 过滤后的 manifest）。
    pub async fn manifest(&self) -> Result<Manifest, KernelError> {
        let builder = self.request(Method::GET, "/v1/manifest", &[]);
        self.send_json(builder, "manifest").await
    }

    /// `GET /v1/schema/{id}`。
    pub async fn schema(&self, id: &str) -> Result<SchemaDoc, KernelError> {
        let path = format!("/v1/schema/{}", encode_segment(id));
        let builder = self.request(Method::GET, &path, &[]);
        self.send_json(builder, "schema").await
    }

    /// `POST /v1/commands/{id}`；返回命令 JSON 输出（与 CLI 同一形状）。
    pub async fn command(&self, id: &str, args: Value) -> Result<Value, KernelError> {
        let path = format!("/v1/commands/{}", encode_segment(id));
        let body = serde_json::to_vec(&args)
            .map_err(|err| KernelError::invalid_args(format!("参数序列化失败：{err}")))?;
        let builder = self
            .request(Method::POST, &path, &[])
            .header("Content-Type", "application/json")
            .body(body);
        self.send_json(builder, "command").await
    }

    fn events_query(
        after: Option<i64>,
        run: Option<&str>,
        wait: Option<u32>,
        stream: bool,
    ) -> Vec<(String, String)> {
        let mut query = Vec::new();
        if let Some(after) = after {
            query.push(("after".to_string(), after.to_string()));
        }
        if let Some(run) = run {
            query.push(("run".to_string(), run.to_string()));
        }
        if let Some(wait) = wait {
            query.push(("wait".to_string(), wait.to_string()));
        }
        if stream {
            query.push(("stream".to_string(), "1".to_string()));
        }
        query
    }

    fn events_timeout(wait: Option<u32>) -> Duration {
        let wait_secs = wait
            .unwrap_or(EVENTS_DEFAULT_WAIT_SECS)
            .min(EVENTS_MAX_WAIT_SECS);
        Duration::from_secs(u64::from(wait_secs).saturating_add(EVENTS_GRACE_SECS))
    }

    /// `GET /v1/events` 长轮询一页（`xxt.events/v1`）。
    pub async fn events(
        &self,
        after: Option<i64>,
        run: Option<&str>,
        wait: Option<u32>,
    ) -> Result<EventsPage, KernelError> {
        let query = Self::events_query(after, run, wait, false);
        let builder = self
            .request(Method::GET, "/v1/events", &query)
            .timeout(Self::events_timeout(wait));
        self.send_json(builder, "events").await
    }

    /// `GET /v1/events?...&stream=1`：读取 NDJSON 直到服务端在 `wait` 秒后结束流。
    pub async fn events_stream(
        &self,
        after: Option<i64>,
        run: Option<&str>,
        wait: Option<u32>,
    ) -> Result<Vec<EventRecord>, KernelError> {
        let mut collected = Vec::new();
        self.events_stream_with(after, run, wait, |record| {
            collected.push(record);
            Ok(())
        })
        .await?;
        Ok(collected)
    }

    /// 同 [`events_stream`](Self::events_stream)，逐条回调，不在内存累积全部事件。
    pub async fn events_stream_with<F>(
        &self,
        after: Option<i64>,
        run: Option<&str>,
        wait: Option<u32>,
        mut on_event: F,
    ) -> Result<(), KernelError>
    where
        F: FnMut(EventRecord) -> Result<(), KernelError>,
    {
        let query = Self::events_query(after, run, wait, true);
        let builder = self
            .request(Method::GET, "/v1/events", &query)
            .timeout(Self::events_timeout(wait));
        let mut response = self.send_checked(builder, "events stream").await?;
        let mut buffer: Vec<u8> = Vec::new();
        loop {
            let chunk = response
                .chunk()
                .await
                .map_err(|err| transport_error("events stream", &err))?;
            let Some(chunk) = chunk else {
                break;
            };
            if buffer.len().saturating_add(chunk.len()) > MAX_NDJSON_BUFFER_BYTES {
                return Err(KernelError::new(
                    ErrorCode::ParseDrift,
                    "NDJSON 事件流缓冲超过上限",
                ));
            }
            buffer.extend_from_slice(&chunk);
            while let Some(pos) = buffer.iter().position(|byte| *byte == b'\n') {
                if pos > MAX_NDJSON_LINE_BYTES {
                    return Err(KernelError::new(
                        ErrorCode::ParseDrift,
                        "NDJSON 事件行超过上限",
                    ));
                }
                let mut line: Vec<u8> = buffer.drain(..=pos).collect();
                if line.last() == Some(&b'\n') {
                    line.pop();
                }
                if line.last() == Some(&b'\r') {
                    line.pop();
                }
                if line.iter().all(|byte| byte.is_ascii_whitespace()) {
                    continue;
                }
                let record: EventRecord = serde_json::from_slice(&line).map_err(|err| {
                    KernelError::new(
                        ErrorCode::ParseDrift,
                        format!("NDJSON 事件行解析失败：{err}"),
                    )
                })?;
                on_event(record)?;
            }
        }
        if !buffer.iter().all(|byte| byte.is_ascii_whitespace()) {
            if buffer.len() > MAX_NDJSON_LINE_BYTES {
                return Err(KernelError::new(
                    ErrorCode::ParseDrift,
                    "NDJSON 事件行超过上限",
                ));
            }
            let record: EventRecord = serde_json::from_slice(&buffer).map_err(|err| {
                KernelError::new(
                    ErrorCode::ParseDrift,
                    format!("NDJSON 事件行解析失败：{err}"),
                )
            })?;
            on_event(record)?;
        }
        Ok(())
    }

    /// `GET /v1/runs/{id}`（与 `run status <run>` 同 `xxt.job-status/v1`；跨 profile 404）。
    pub async fn get_run(&self, run_id: &str) -> Result<JobStatus, KernelError> {
        let path = format!("/v1/runs/{}", encode_segment(run_id));
        let builder = self.request(Method::GET, &path, &[]);
        self.send_json(builder, "run status").await
    }

    /// `GET /v1/blobs/{sha256}`：流式写到调用方指定的本地路径（调用方负责放在本机
    /// TempRoot 下），落盘前后复算 sha256 一致才以最终名发布；失败/取消清理临时文件。
    pub async fn get_blob(&self, sha256: &str, dest: &Path) -> Result<u64, KernelError> {
        self.get_blob_limited(sha256, dest, u64::MAX).await
    }

    /// 同 [`get_blob`]，但流式写入时限制总字节数，超过 `max_bytes` 立即失败并清理临时文件。
    pub async fn get_blob_limited(
        &self,
        sha256: &str,
        dest: &Path,
        max_bytes: u64,
    ) -> Result<u64, KernelError> {
        validate_blob_sha(sha256)?;
        let file_name = dest
            .file_name()
            .and_then(|name| name.to_str())
            .filter(|name| !name.is_empty() && *name != "." && *name != "..")
            .ok_or_else(|| KernelError::invalid_args("dest 必须包含安全文件名"))?;
        if dest.as_os_str().is_empty() {
            return Err(KernelError::invalid_args("dest 不能为空"));
        }
        match tokio::fs::symlink_metadata(dest).await {
            Ok(meta) => {
                if meta.file_type().is_symlink() || !meta.is_file() {
                    return Err(KernelError::invalid_args(
                        "dest 必须是普通文件路径（拒绝目录或符号链接）",
                    ));
                }
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            Err(err) => return Err(KernelError::internal(format!("检查下载目标失败：{err}"))),
        }
        if let Some(parent) = dest.parent() {
            if !parent.as_os_str().is_empty() {
                tokio::fs::create_dir_all(parent)
                    .await
                    .map_err(|err| KernelError::internal(format!("创建下载目录失败：{err}")))?;
            }
        }
        let temp_name = format!(".{file_name}.part-{}", random_hex(8));
        let temp_path = dest.with_file_name(temp_name);
        let path = format!("/v1/blobs/{}", encode_segment(sha256));
        let builder = self
            .request(Method::GET, &path, &[])
            .timeout(Duration::from_secs(BLOB_TIMEOUT_SECS));
        let mut response = match self.send_checked(builder, "blob get").await {
            Ok(response) => response,
            Err(err) => return Err(err),
        };
        // 守卫覆盖取消/超时路径：future 被 drop 时也清理临时文件。
        let mut temp_guard = DownloadTempGuard::new(temp_path.clone());

        let write_result = async {
            use tokio::io::AsyncWriteExt as _;
            let mut file = tokio::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&temp_path)
                .await
                .map_err(|err| KernelError::internal(format!("创建下载临时文件失败：{err}")))?;
            let mut hasher = Sha256::new();
            let mut total: u64 = 0;
            loop {
                let chunk = response
                    .chunk()
                    .await
                    .map_err(|err| transport_error("blob get", &err))?;
                let Some(chunk) = chunk else {
                    break;
                };
                hasher.update(&chunk);
                total = total.saturating_add(chunk.len() as u64);
                if total > max_bytes {
                    return Err(KernelError::new(
                        ErrorCode::BlobTooLarge,
                        format!("下载 blob 超过大小上限：{max_bytes} 字节"),
                    ));
                }
                file.write_all(&chunk)
                    .await
                    .map_err(|err| KernelError::internal(format!("写下载文件失败：{err}")))?;
            }
            file.flush()
                .await
                .map_err(|err| KernelError::internal(format!("刷新下载文件失败：{err}")))?;
            drop(file);
            let digest = hasher.finalize();
            let mut hex = String::with_capacity(64);
            for byte in digest {
                use std::fmt::Write as _;
                let _ = write!(hex, "{byte:02x}");
            }
            if hex != sha256 {
                return Err(KernelError::new(
                    ErrorCode::BlobDigestMismatch,
                    format!("下载 blob 的 sha256 不匹配：期望 {sha256}，实际 {hex}"),
                ));
            }
            match tokio::fs::symlink_metadata(dest).await {
                Ok(meta) => {
                    if meta.file_type().is_symlink() || !meta.is_file() {
                        return Err(KernelError::invalid_args("dest 在下载期间变成了非普通文件"));
                    }
                }
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
                Err(err) => return Err(KernelError::internal(format!("检查下载目标失败：{err}"))),
            }
            // 原子覆盖：Unix 直接 rename 即替换；Windows 目标已存在时先备份旧文件，
            // 换入失败则恢复旧文件，避免发布失败丢掉有效旧缓存。
            if let Err(first_err) = tokio::fs::rename(&temp_path, dest).await {
                let backup_path =
                    dest.with_file_name(format!(".{file_name}.old-{}", random_hex(8)));
                match tokio::fs::rename(dest, &backup_path).await {
                    Ok(()) => {
                        if let Err(second_err) = tokio::fs::rename(&temp_path, dest).await {
                            let _ = tokio::fs::rename(&backup_path, dest).await;
                            return Err(KernelError::internal(format!(
                                "发布下载文件失败：{second_err}"
                            )));
                        }
                        let _ = tokio::fs::remove_file(&backup_path).await;
                    }
                    Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                        return Err(KernelError::internal(format!(
                            "发布下载文件失败：{first_err}"
                        )));
                    }
                    Err(err) => {
                        return Err(KernelError::internal(format!("备份旧下载文件失败：{err}")));
                    }
                }
            }
            temp_guard.disarm();
            Ok::<u64, KernelError>(total)
        }
        .await;
        write_result
    }

    /// `PUT /v1/blobs/{sha256}`：上传字节到当前 profile 命名空间（CAS 幂等、计入配额）。
    pub async fn put_blob(&self, sha256: &str, bytes: &[u8]) -> Result<BlobPutReply, KernelError> {
        validate_blob_sha(sha256)?;
        let path = format!("/v1/blobs/{}", encode_segment(sha256));
        let builder = self
            .request(Method::PUT, &path, &[])
            .timeout(Duration::from_secs(BLOB_TIMEOUT_SECS))
            .header("Content-Type", "application/octet-stream")
            .body(bytes.to_vec());
        let reply: BlobPutReply = self.send_json(builder, "blob put").await?;
        if reply.schema_version != BLOB_SCHEMA_VERSION {
            return Err(KernelError::new(
                ErrorCode::ParseDrift,
                format!(
                    "blob put 响应 schema_version 不符：期望 {BLOB_SCHEMA_VERSION}，实际 {}",
                    reply.schema_version
                ),
            ));
        }
        Ok(reply)
    }
}

struct DownloadTempGuard {
    path: PathBuf,
    armed: bool,
}

impl DownloadTempGuard {
    fn new(path: PathBuf) -> Self {
        Self { path, armed: true }
    }

    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for DownloadTempGuard {
    fn drop(&mut self) {
        if self.armed {
            let _ = std::fs::remove_file(&self.path);
        }
    }
}

async fn read_response_limited(
    mut response: reqwest::Response,
    limit: usize,
    action: &str,
) -> Result<Vec<u8>, KernelError> {
    let mut bytes = Vec::new();
    loop {
        let chunk = response
            .chunk()
            .await
            .map_err(|err| transport_error(action, &err))?;
        let Some(chunk) = chunk else {
            break;
        };
        if bytes.len().saturating_add(chunk.len()) > limit {
            return Err(KernelError::new(
                ErrorCode::ParseDrift,
                format!("{action} 响应体超过上限 {limit} 字节"),
            ));
        }
        bytes.extend_from_slice(&chunk);
    }
    Ok(bytes)
}

fn transport_error(action: &str, err: &reqwest::Error) -> KernelError {
    let summary = if err.is_timeout() {
        "请求超时"
    } else if err.is_connect() {
        "连接失败"
    } else if err.is_redirect() {
        "收到重定向且不跟随"
    } else if err.is_decode() {
        "响应解码失败"
    } else {
        "请求失败"
    };
    KernelError::new(ErrorCode::Transport, format!("{action}：{summary}"))
}

async fn parse_error_response(mut response: reqwest::Response) -> KernelError {
    let status = response.status();
    let retry_after = response
        .headers()
        .get("retry-after")
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.trim().parse::<u32>().ok());
    let mut bytes = Vec::new();
    while bytes.len() <= MAX_ERROR_RESPONSE_BYTES {
        match response.chunk().await {
            Ok(Some(chunk)) => {
                let remaining = MAX_ERROR_RESPONSE_BYTES.saturating_sub(bytes.len());
                if chunk.len() > remaining {
                    break;
                }
                bytes.extend_from_slice(&chunk);
            }
            _ => break,
        }
    }
    if let Ok(envelope) = serde_json::from_slice::<ErrorEnvelope>(&bytes) {
        let body = envelope.error;
        let mut err = KernelError::new(body.code, body.message);
        match body.next {
            Some(next) => err = err.with_next(next),
            None => {
                if let Some(after_s) = retry_after {
                    err = err.with_next(NextStep::Retry { after_s });
                }
            }
        }
        if let Some(details) = body.details {
            err = err.with_details(details);
        }
        return err;
    }
    let code = match status.as_u16() {
        400 => ErrorCode::Usage,
        401 => ErrorCode::Auth,
        403 => ErrorCode::Forbidden,
        404 => ErrorCode::NotFound,
        409 => ErrorCode::Conflict,
        422 => ErrorCode::ValidationFailed,
        429 => ErrorCode::RateLimited,
        _ if status.is_server_error() => ErrorCode::Transport,
        _ => ErrorCode::Internal,
    };
    let mut err = KernelError::new(code, format!("HTTP {}", status.as_u16()));
    if let Some(after_s) = retry_after {
        err = err.with_next(NextStep::Retry { after_s });
    }
    err
}

fn validate_blob_sha(sha256: &str) -> Result<(), KernelError> {
    let valid = sha256.len() == 64
        && sha256
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte));
    if valid {
        Ok(())
    } else {
        Err(KernelError::invalid_args(format!(
            "sha256 必须是 64 位小写 hex：{sha256}"
        )))
    }
}

fn encode_segment(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for byte in raw.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~') {
            out.push(byte as char);
        } else {
            use std::fmt::Write as _;
            let _ = write!(out, "%{byte:02X}");
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn base_url_rejects_userinfo_without_leaking_secret() {
        let error = RemoteClient::new("https://user:super-secret@example.com", "api-key", None)
            .expect_err("userinfo 必须拒绝");
        assert!(error.message().contains("userinfo"));
        assert!(!error.message().contains("super-secret"));
    }

    #[test]
    fn debug_redacts_api_key_and_base_url_secrets() {
        let client = RemoteClient::new(
            "https://example.com/prefix?token=query-secret",
            "api-key-secret",
            Some("1".to_string()),
        )
        .expect("构造客户端");
        let debug = format!("{client:?}");
        assert!(!debug.contains("api-key-secret"), "{debug}");
        assert!(!debug.contains("query-secret"), "{debug}");
        assert!(debug.contains("https://example.com/prefix"), "{debug}");
    }
}
