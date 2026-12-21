//! 传输层与请求策略。
//!
//! `Transport` 是唯一换成网络的缝（D6）：`HttpTransport` 是 reqwest 实现，
//! `FakeTransport` 供测试按脚本吐响应。退避、写不重放、3xx 跳登录页、9010 识别
//! 全是纯函数 `classify`，`Session` 只按它的判定执行，策略因此可以离线单测。

use std::collections::VecDeque;
use std::io::Write;
use std::path::PathBuf;
use std::sync::{Mutex, Once};

use crate::proto::error::ProtoError;

/// 读请求退避阶梯：旧实现 `session.py` 的 9010 退避值（4/15/45s）。
/// 网络错误与 9010 共用一条阶梯——两套不同数值在旧实现里没有实测依据区分。
pub const READ_BACKOFF_SECS: [u64; 3] = [4, 15, 45];

/// 登录页判定标记，取自旧读侧 `client.py` 的 `LOGIN_MARKERS`。
const LOGIN_MARKERS: [&str; 2] = ["passport2.chaoxing.com/login", "用户登录"];

/// 写请求被 302 到这些地址 = 结果确定（没写进去），取自旧写侧 `session.py` `LOGIN_REDIRECT_MARKERS`。
const LOGIN_REDIRECT_MARKERS: [&str; 3] =
    ["passport2.chaoxing.com", "/login", "passport.chaoxing.com"];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Method {
    Get,
    Post,
}

impl Method {
    /// 幂等方法才允许重放。POST 一律单次发出（D6）。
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
    /// `Referer`。多数读接口不校验它，但 `ananas/status` 与任务是上报会把没有它
    /// 的请求直接 403（2026-12-07 实测，见 docs/design/m1-spike.md）。
    pub referer: Option<String>,
    /// 请求要带的 `Cookie` 头，`name=value` 对；空表示不带。
    /// 由 `session::Session` 从 jar 填进来：jar 是唯一真源，transport 不认识会话。
    pub cookies: Vec<(String, String)>,
}

#[derive(Clone, Debug, Default)]
pub struct Response {
    pub status: u16,
    /// 3xx 的 Location，未跟随重定向时才有。
    pub location: Option<String>,
    pub body: String,
    /// 原样保留的 Set-Cookie 头，由 `session::CookieJar` 解析。
    pub set_cookies: Vec<String>,
}

/// 网络缝。故意用泛型静态分发，不做 dyn：只有两种实现，异步 trait 对象的装箱没有收益。
#[allow(async_fn_in_trait)]
pub trait Transport: Send + Sync {
    async fn send(&self, request: Request) -> Result<Response, ProtoError>;

    /// 二进制取回，正文逐块写进 `request.path`。资料下载走 CDN，正文是 PDF/ZIP，
    /// 按 `text()` 读会把非 UTF-8 字节洗成一串 U+FFFD，落盘的文件就废了。
    /// 默认实现报「不支持」：只有真网实现需要它。
    async fn fetch_binary(&self, request: BinaryRequest) -> Result<BinaryResponse, ProtoError> {
        Err(ProtoError::Transport(format!(
            "该 Transport 不支持二进制下载：{}",
            request.url
        )))
    }
}

/// 二进制请求：一次 GET，正文按块写进 `path`，不在内存里攒整个文件。
///
/// 不经过 `classify` 的退避阶梯：下载是 GET，中途断掉重试一次是安全的，重试次数由
/// 调用方（`Session::download_material` 的 202 重试）决定。
#[derive(Clone, Debug)]
pub struct BinaryRequest {
    pub url: String,
    pub referer: Option<String>,
    /// 与 `Request::cookies` 同源，由 `Session` 从 jar 填：CDN 与下载入口共享同一个
    /// 会话（旧读侧 `client.py:768-783` 用的是同一个 `requests.Session`）。
    pub cookies: Vec<(String, String)>,
    /// 落盘目标。文件由传输层创建并截断，调用方负责目录存在与重名。
    pub path: PathBuf,
    /// 响应正文大小上限（字节）；超限时流式读取立即中止并删掉半文件。
    /// `None` 表示调用方不设上限。
    pub max_bytes: Option<u64>,
}

#[derive(Clone, Debug, Default)]
pub struct BinaryResponse {
    pub status: u16,
    pub location: Option<String>,
    /// `Content-Disposition` 原文；文件名（含 UTF-8 编码版）从这里取。
    pub content_disposition: Option<String>,
    /// 已写进 `BinaryRequest::path` 的字节数。非 200 时是 0：那种响应没有落盘。
    pub bytes: u64,
}

/// reqwest 实现。故意关闭自动跟随重定向：写请求的「3xx 跳登录页 = 确定未写入」
/// 判定必须先看到 3xx 本身（D6）。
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

/// reqwest 用 `rustls-no-provider` 构建（aws-lc-rs 要 cmake + nasm），进程默认 provider
/// 由这里装入。失败：进程里已装过，忽略。
///
/// 用 ring 的 reason：它是唯一只依赖 C 编译器、不要 cmake 的 provider。rustls 0.23.48 起
/// 给 ring 的默认 provider 标了「无后量子算法」的 deprecation，而这个端点只走经典 TLS，
/// post-quantum 混合组与它无关，所以这里显式接受这条 deprecation。
#[allow(deprecated)]
fn install_crypto_provider() {
    static INSTALL: Once = Once::new();
    INSTALL.call_once(|| {
        let _ = rustls::crypto::ring::default_provider().install_default();
    });
}

/// `name=value; name2=value2`。空列表返回 `None`，不发明一个空 `Cookie` 头。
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

/// 把响应正文逐块写进 `sink`，返回写了几字节。峰值内存只有当前这一块。
///
/// `max_bytes` 给出时在写每块之前检查总字节数：超限立刻中止，不把超限块写盘。
/// 用 std 的文件 IO：协议层只需要 `time` feature，为一次下载给整个
/// 协议层加 `fs`/`io-util` 不划算，而这里的写是 CLI 单条命令的串行小追加。
async fn write_body(
    resp: &mut reqwest::Response,
    sink: &mut impl Write,
    max_bytes: Option<u64>,
) -> Result<u64, ProtoError> {
    let mut written = 0u64;
    while let Some(chunk) = resp
        .chunk()
        .await
        .map_err(|e| ProtoError::Transport(format!("下载中断（已写 {written} 字节）：{e}")))?
    {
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

impl Transport for HttpTransport {
    async fn send(&self, request: Request) -> Result<Response, ProtoError> {
        let builder = match request.method {
            Method::Get => self.client.get(&request.url).query(&request.query),
            Method::Post => self.client.post(&request.url).form(&request.form),
        };
        let builder = match &request.referer {
            Some(referer) => builder.header(reqwest::header::REFERER, referer),
            None => builder,
        };
        let builder = match cookie_header(&request.cookies) {
            Some(value) => builder.header(reqwest::header::COOKIE, value),
            None => builder,
        };
        let resp = builder
            .send()
            .await
            .map_err(|e| ProtoError::Transport(e.to_string()))?;
        let status = resp.status().as_u16();
        let location = resp
            .headers()
            .get(reqwest::header::LOCATION)
            .and_then(|v| v.to_str().ok())
            .map(str::to_owned);
        let set_cookies = resp
            .headers()
            .get_all(reqwest::header::SET_COOKIE)
            .iter()
            .filter_map(|v| v.to_str().ok())
            .map(str::to_owned)
            .collect();
        let body = resp
            .text()
            .await
            .map_err(|e| ProtoError::Transport(e.to_string()))?;
        Ok(Response {
            status,
            location,
            body,
            set_cookies,
        })
    }

    async fn fetch_binary(&self, request: BinaryRequest) -> Result<BinaryResponse, ProtoError> {
        let builder = self.client.get(&request.url);
        let builder = match &request.referer {
            Some(referer) => builder.header(reqwest::header::REFERER, referer),
            None => builder,
        };
        let builder = match cookie_header(&request.cookies) {
            Some(value) => builder.header(reqwest::header::COOKIE, value),
            None => builder,
        };
        let mut resp = builder
            .send()
            .await
            .map_err(|e| ProtoError::Transport(e.to_string()))?;
        let status = resp.status().as_u16();
        let location = resp
            .headers()
            .get(reqwest::header::LOCATION)
            .and_then(|v| v.to_str().ok())
            .map(str::to_owned);
        let content_disposition = resp
            .headers()
            .get(reqwest::header::CONTENT_DISPOSITION)
            .and_then(|v| v.to_str().ok())
            .map(str::to_owned);
        // 只有 200 的正文是文件：202（CDN 还在打包）与 4xx/5xx 的正文是提示页，
        // 落盘只会把错误页写成用户要的文件。
        if status != 200 {
            return Ok(BinaryResponse {
                status,
                location,
                content_disposition,
                bytes: 0,
            });
        }
        // Content-Length 声明的长度超限时在落盘前拒绝，连空文件都不建。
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
        // 先释放句柄再删：Windows 上打开着的文件删不掉。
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
                // 半截文件不能留在下载目录里冒充完整文件。
                let _ = std::fs::remove_file(&request.path);
                Err(err)
            }
        }
    }
}

/// 策略判定结果。`Session` 对每种结果只做一件事。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Verdict {
    /// 可以交给调用方。
    Ok,
    /// 换一次请求再试，先睡这么久。
    Retry { delay_secs: u64 },
    /// 被 9010 拦住且重试阶梯用尽：把端点交给人过验证码。
    Captcha { endpoint: String },
    /// 端点级退避未到期。`classify` 不产出它：一条响应给不出到期时刻，`until` 由
    /// 内核闸门（`kernel::gate`）填。
    Risk {
        endpoint: String,
        until: Option<i64>,
    },
    /// 跳到登录页。对写请求而言这是「确定没写进去」（D6）。
    LoginPage,
    /// 写请求 5xx/超时：结果不确定，落 pending_writes，不重放。
    Uncertain,
    /// 重试用尽或其他不可重试的失败。读请求的 4/15/45s 阶梯走完就是这里。
    Fatal,
}

/// 一次响应的归类。
///
/// `endpoint` 是注册表 id，随 `Captcha` 一起交出去。带路径参数、没有注册表 id 的
/// 路由（`multimedia/log`）传完整 URL：退避与报错都按这个字符串认端点。
/// `attempt` 是已经用掉的退避次数（0 表示首次尝试），`status` 为 None 表示连接层失败。
pub fn classify(
    endpoint: &str,
    method: Method,
    attempt: usize,
    status: Option<u16>,
    location: Option<&str>,
    body: &str,
) -> Verdict {
    if is_antispider(location, body) {
        return match retry_delay(method, attempt) {
            Some(delay_secs) => Verdict::Retry { delay_secs },
            None if method.is_idempotent() => Verdict::Captcha {
                endpoint: endpoint.to_owned(),
            },
            // 写请求撞上 9010：拦截发生在业务写入之前，但服务端是否落库无法确认。
            None => Verdict::Uncertain,
        };
    }
    if is_login_location(location) {
        return Verdict::LoginPage;
    }
    match status {
        Some(code) if code < 500 && code != 429 => Verdict::Ok,
        _ => match retry_delay(method, attempt) {
            Some(delay_secs) => Verdict::Retry { delay_secs },
            None if method.is_idempotent() => Verdict::Fatal,
            None => Verdict::Uncertain,
        },
    }
}

fn retry_delay(method: Method, attempt: usize) -> Option<u64> {
    if !method.is_idempotent() {
        return None;
    }
    READ_BACKOFF_SECS.get(attempt).copied()
}

/// 9010 判定，照旧写侧 `session.py::looks_like_antispider`：Location 含 antispider，或正文
/// 同时含「9010」与「验证码」。正文单出现 antispider 字样不判定：正常页面的脚本引用里就有它。
pub(crate) fn is_antispider(location: Option<&str>, body: &str) -> bool {
    if let Some(loc) = location {
        if loc.to_ascii_lowercase().contains("antispider") {
            return true;
        }
    }
    body.contains("9010") && body.contains("验证码")
}

/// 9010 判定的对外版本：上报探针必须把「撞验证码，当天停跑」与普通失败分开，
/// 而 `is_antispider` 原本只在 `Session` 内部用。
pub fn is_antispider_response(response: &Response) -> bool {
    is_antispider(response.location.as_deref(), &response.body)
}

/// Location 是否指向登录页（写请求 3xx 跳登录 = 确定未写入）。
pub fn is_login_location(location: Option<&str>) -> bool {
    let Some(loc) = location else {
        return false;
    };
    let loc = loc.to_ascii_lowercase();
    LOGIN_REDIRECT_MARKERS.iter().any(|m| loc.contains(m))
}

/// 正文是否登录页（200 而非 3xx 的登录页形态，旧读侧 `_is_login_redirect`）。
pub fn is_login_page(body: &str) -> bool {
    LOGIN_MARKERS.iter().any(|m| body.contains(m))
}

/// 按脚本返回响应的 Transport，测试与 `--replay` 之外的所有离线路径共用。
pub struct FakeTransport {
    script: Mutex<VecDeque<Response>>,
    seen: Mutex<Vec<Request>>,
}

impl FakeTransport {
    pub fn new(script: Vec<Response>) -> Self {
        Self {
            script: Mutex::new(script.into()),
            seen: Mutex::new(Vec::new()),
        }
    }

    /// 已发出的请求，按顺序；用来断言「写请求只发了一次」。
    pub fn requests(&self) -> Vec<Request> {
        self.seen.lock().expect("seen lock").clone()
    }
}

impl Transport for FakeTransport {
    async fn send(&self, request: Request) -> Result<Response, ProtoError> {
        self.seen.lock().expect("seen lock").push(request);
        let next = self.script.lock().expect("script lock").pop_front();
        // 脚本耗尽当作连接失败：比伪造一个 200 更容易暴露测试脚本写漏。
        next.ok_or_else(|| ProtoError::Transport("FakeTransport 脚本已用尽".into()))
    }
}
