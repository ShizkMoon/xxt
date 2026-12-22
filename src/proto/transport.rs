use std::collections::VecDeque;
use std::io::{Read, Write};
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::{Mutex, Once};
use std::task::{Context, Poll};
use std::time::Duration;

use crate::proto::error::ProtoError;

pub const READ_BACKOFF_SECS: [u64; 3] = [4, 15, 45];

const LOGIN_MARKERS: [&str; 2] = ["passport2.chaoxing.com/login", "用户登录"];

const LOGIN_REDIRECT_MARKERS: [&str; 3] =
    ["passport2.chaoxing.com", "/login", "passport.chaoxing.com"];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Method {
    Get,
    Post,
}

impl Method {
    fn is_idempotent(self) -> bool {
        matches!(self, Method::Get)
    }
}

#[derive(Clone, Debug)]
pub struct Request {
    pub method: Method,
    pub url: String,
    pub query: Vec<(String, String)>,
    pub form: Vec<(String, String)>,
    pub referer: Option<String>,
    pub cookies: Vec<(String, String)>,
}

#[derive(Clone, Debug, Default)]
pub struct Response {
    pub status: u16,
    pub location: Option<String>,
    pub body: String,
    pub set_cookies: Vec<String>,
}

#[allow(async_fn_in_trait)]
pub trait Transport: Send + Sync {
    async fn send(&self, request: Request) -> Result<Response, ProtoError>;

    async fn fetch_binary(&self, _request: BinaryRequest) -> Result<BinaryResponse, ProtoError> {
        Err(ProtoError::Transport(
            "该 Transport 不支持二进制下载".to_string(),
        ))
    }

    async fn send_upload(&self, _request: UploadRequest) -> Result<Response, ProtoError> {
        Err(ProtoError::Transport(
            "该 Transport 不支持 multipart 上传".to_string(),
        ))
    }
}

#[derive(Clone, Debug)]
pub struct BinaryRequest {
    pub url: String,
    pub referer: Option<String>,
    pub cookies: Vec<(String, String)>,
    pub path: PathBuf,
    pub max_bytes: Option<u64>,
}

#[derive(Clone, Debug)]
pub struct UploadRequest {
    pub url: String,
    pub query: Vec<(String, String)>,
    pub fields: Vec<(String, String)>,
    pub file_field: String,
    pub file_path: PathBuf,
    pub file_name: String,
    pub file_mime: String,
    pub referer: Option<String>,
    pub cookies: Vec<(String, String)>,
    pub max_bytes: u64,
    pub timeout_secs: u64,
}

#[derive(Clone, Debug, Default)]
pub struct BinaryResponse {
    pub status: u16,
    pub location: Option<String>,
    pub content_disposition: Option<String>,
    pub bytes: u64,
}

fn transport_error(err: reqwest::Error) -> ProtoError {
    ProtoError::Transport(err.without_url().to_string())
}

pub struct HttpTransport {
    client: reqwest::Client,
}

impl HttpTransport {
    pub fn new() -> Result<Self, ProtoError> {
        install_crypto_provider();
        let client = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .user_agent(concat!(
                "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 ",
                "(KHTML, like Gecko) Chrome/118.0.0.0 Safari/537.36"
            ))
            .build()
            .map_err(|e| ProtoError::Transport(format!("构造 HTTP 客户端失败：{e}")))?;
        Ok(Self { client })
    }
}

#[allow(deprecated)]
fn install_crypto_provider() {
    static INSTALL: Once = Once::new();
    INSTALL.call_once(|| {
        let _ = rustls::crypto::ring::default_provider().install_default();
    });
}

fn cookie_header(cookies: &[(String, String)]) -> Option<String> {
    if cookies.is_empty() {
        return None;
    }
    Some(
        cookies
            .iter()
            .map(|(name, value)| format!("{name}={value}"))
            .collect::<Vec<_>>()
            .join("; "),
    )
}

fn header_str(resp: &reqwest::Response, name: &reqwest::header::HeaderName) -> Option<String> {
    resp.headers()
        .get(name)
        .and_then(|v| v.to_str().ok())
        .map(str::to_owned)
}

fn with_headers(
    builder: reqwest::RequestBuilder,
    referer: Option<&str>,
    cookies: &[(String, String)],
) -> reqwest::RequestBuilder {
    let builder = match referer {
        Some(referer) => builder.header(reqwest::header::REFERER, referer),
        None => builder,
    };
    match cookie_header(cookies) {
        Some(value) => builder.header(reqwest::header::COOKIE, value),
        None => builder,
    }
}

async fn read_response(resp: reqwest::Response) -> Result<Response, ProtoError> {
    let status = resp.status().as_u16();
    let location = header_str(&resp, &reqwest::header::LOCATION);
    let set_cookies = resp
        .headers()
        .get_all(reqwest::header::SET_COOKIE)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .map(str::to_owned)
        .collect();
    let body = resp.text().await.map_err(transport_error)?;
    Ok(Response {
        status,
        location,
        body,
        set_cookies,
    })
}

async fn write_body(
    resp: &mut reqwest::Response,
    sink: &mut impl Write,
    max_bytes: Option<u64>,
) -> Result<u64, ProtoError> {
    let mut written = 0u64;
    while let Some(chunk) = resp.chunk().await.map_err(|e| {
        ProtoError::Transport(format!(
            "下载中断（已写 {written} 字节）：{}",
            e.without_url()
        ))
    })? {
        if let Some(limit) = max_bytes {
            if written.saturating_add(chunk.len() as u64) > limit {
                return Err(ProtoError::Transport(format!(
                    "下载响应超过大小上限 {limit} 字节（已写 {written} 字节），已中止"
                )));
            }
        }
        sink.write_all(&chunk)
            .map_err(|e| ProtoError::Transport(format!("写下载文件失败：{e}")))?;
        written += chunk.len() as u64;
    }
    sink.flush()
        .map_err(|e| ProtoError::Transport(format!("写下载文件失败：{e}")))?;
    Ok(written)
}

struct FileBody {
    file: std::fs::File,
    remaining: u64,
}

impl hyper::body::Body for FileBody {
    type Data = hyper::body::Bytes;
    type Error = std::io::Error;

    fn poll_frame(
        self: Pin<&mut Self>,
        _cx: &mut Context<'_>,
    ) -> Poll<Option<Result<hyper::body::Frame<Self::Data>, Self::Error>>> {
        let this = self.get_mut();
        if this.remaining == 0 {
            return Poll::Ready(None);
        }
        let limit = usize::try_from(this.remaining.min(64 * 1024)).unwrap_or(64 * 1024);
        loop {
            let mut buffer = vec![0u8; limit];
            match this.file.read(&mut buffer) {
                Ok(0) => {
                    return Poll::Ready(Some(Err(std::io::Error::new(
                        std::io::ErrorKind::UnexpectedEof,
                        "上传文件在发送前变短",
                    ))));
                }
                Ok(read) => {
                    this.remaining -= read as u64;
                    buffer.truncate(read);
                    return Poll::Ready(Some(Ok(hyper::body::Frame::data(
                        hyper::body::Bytes::from(buffer),
                    ))));
                }
                Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(err) => return Poll::Ready(Some(Err(err))),
            }
        }
    }

    fn is_end_stream(&self) -> bool {
        self.remaining == 0
    }

    fn size_hint(&self) -> hyper::body::SizeHint {
        let mut hint = hyper::body::SizeHint::default();
        hint.set_exact(self.remaining);
        hint
    }
}

impl Transport for HttpTransport {
    async fn send(&self, request: Request) -> Result<Response, ProtoError> {
        let builder = match request.method {
            Method::Get => self.client.get(&request.url).query(&request.query),
            Method::Post => self.client.post(&request.url).form(&request.form),
        };
        let builder = with_headers(builder, request.referer.as_deref(), &request.cookies);
        let resp = builder.send().await.map_err(transport_error)?;
        read_response(resp).await
    }

    async fn send_upload(&self, request: UploadRequest) -> Result<Response, ProtoError> {
        let metadata = std::fs::metadata(&request.file_path)
            .map_err(|e| ProtoError::Transport(format!("读取上传附件失败：{e}")))?;
        let length = metadata.len();
        if length == 0 || length > request.max_bytes {
            return Err(ProtoError::Transport(format!(
                "上传附件大小 {} 不在 1..={} 字节范围内",
                length, request.max_bytes
            )));
        }
        let file = std::fs::File::open(&request.file_path)
            .map_err(|e| ProtoError::Transport(format!("打开上传附件失败：{e}")))?;
        let body = reqwest::Body::wrap(FileBody {
            file,
            remaining: length,
        });
        let part = reqwest::multipart::Part::stream_with_length(body, length)
            .file_name(request.file_name)
            .mime_str(&request.file_mime)
            .map_err(|e| ProtoError::Transport(format!("附件 MIME 无效：{e}")))?;
        let mut form = reqwest::multipart::Form::new();
        for (name, value) in request.fields {
            form = form.text(name, value);
        }
        let form = form.part(request.file_field, part);
        let builder = self
            .client
            .post(&request.url)
            .query(&request.query)
            .multipart(form)
            .timeout(Duration::from_secs(request.timeout_secs))
            .header(reqwest::header::ORIGIN, "https://mooc1.chaoxing.com");
        let builder = with_headers(builder, request.referer.as_deref(), &request.cookies);
        let resp = builder.send().await.map_err(transport_error)?;
        read_response(resp).await
    }

    async fn fetch_binary(&self, request: BinaryRequest) -> Result<BinaryResponse, ProtoError> {
        let builder = with_headers(
            self.client.get(&request.url),
            request.referer.as_deref(),
            &request.cookies,
        );
        let mut resp = builder.send().await.map_err(transport_error)?;
        let status = resp.status().as_u16();
        let location = header_str(&resp, &reqwest::header::LOCATION);
        let content_disposition = header_str(&resp, &reqwest::header::CONTENT_DISPOSITION);
        if status != 200 {
            return Ok(BinaryResponse {
                status,
                location,
                content_disposition,
                bytes: 0,
            });
        }
        if let (Some(limit), Some(length)) = (request.max_bytes, resp.content_length()) {
            if length > limit {
                return Err(ProtoError::Transport(format!(
                    "下载响应 Content-Length {length} 超过大小上限 {limit} 字节"
                )));
            }
        }
        let mut file = std::fs::File::create(&request.path).map_err(|err| {
            ProtoError::Transport(format!("建不了下载文件 {}：{err}", request.path.display()))
        })?;
        let mut sink = std::io::BufWriter::with_capacity(64 * 1024, &mut file);
        let written = write_body(&mut resp, &mut sink, request.max_bytes).await;
        drop(sink);
        drop(file);
        match written {
            Ok(bytes) => Ok(BinaryResponse {
                status,
                location,
                content_disposition,
                bytes,
            }),
            Err(err) => {
                let _ = std::fs::remove_file(&request.path);
                Err(err)
            }
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Verdict {
    Ok,
    Retry {
        delay_secs: u64,
    },
    Captcha {
        endpoint: String,
    },
    Risk {
        endpoint: String,
        until: Option<i64>,
    },
    LoginPage,
    Uncertain,
    Fatal,
}

pub fn classify(
    endpoint: &str,
    method: Method,
    attempt: usize,
    status: Option<u16>,
    location: Option<&str>,
    body: &str,
) -> Verdict {
    let retry_or = |idempotent: Verdict, other: Verdict| match retry_delay(method, attempt) {
        Some(delay_secs) => Verdict::Retry { delay_secs },
        None if method.is_idempotent() => idempotent,
        None => other,
    };
    if is_antispider(location, body) {
        return retry_or(
            Verdict::Captcha {
                endpoint: endpoint.to_owned(),
            },
            Verdict::Uncertain,
        );
    }
    if is_login_location(location) {
        return Verdict::LoginPage;
    }
    if status.is_some_and(|code| code < 500 && code != 429) {
        return Verdict::Ok;
    }
    retry_or(Verdict::Fatal, Verdict::Uncertain)
}

fn retry_delay(method: Method, attempt: usize) -> Option<u64> {
    if !method.is_idempotent() {
        return None;
    }
    READ_BACKOFF_SECS.get(attempt).copied()
}

pub(crate) fn is_antispider(location: Option<&str>, body: &str) -> bool {
    if let Some(loc) = location {
        if loc.to_ascii_lowercase().contains("antispider") {
            return true;
        }
    }
    body.contains("9010") && body.contains("验证码")
}

pub fn is_antispider_response(response: &Response) -> bool {
    is_antispider(response.location.as_deref(), &response.body)
}

pub fn is_login_location(location: Option<&str>) -> bool {
    location.is_some_and(|loc| {
        let loc = loc.to_ascii_lowercase();
        LOGIN_REDIRECT_MARKERS.iter().any(|m| loc.contains(m))
    })
}

pub fn is_login_page(body: &str) -> bool {
    LOGIN_MARKERS.iter().any(|m| body.contains(m))
}

pub struct FakeTransport {
    script: Mutex<VecDeque<Response>>,
    seen: Mutex<Vec<Request>>,
    uploads: Mutex<Vec<UploadRequest>>,
}

impl FakeTransport {
    pub fn new(script: Vec<Response>) -> Self {
        Self {
            script: Mutex::new(script.into()),
            seen: Mutex::new(Vec::new()),
            uploads: Mutex::new(Vec::new()),
        }
    }

    pub fn requests(&self) -> Vec<Request> {
        self.seen.lock().expect("seen lock").clone()
    }

    pub fn upload_requests(&self) -> Vec<UploadRequest> {
        self.uploads.lock().expect("uploads lock").clone()
    }
}

impl FakeTransport {
    fn next(&self) -> Result<Response, ProtoError> {
        self.script
            .lock()
            .expect("script lock")
            .pop_front()
            .ok_or_else(|| ProtoError::Transport("FakeTransport 脚本已用尽".into()))
    }
}

impl Transport for FakeTransport {
    async fn send(&self, request: Request) -> Result<Response, ProtoError> {
        self.seen.lock().expect("seen lock").push(request);
        self.next()
    }

    async fn send_upload(&self, request: UploadRequest) -> Result<Response, ProtoError> {
        self.uploads.lock().expect("uploads lock").push(request);
        self.next()
    }
}
