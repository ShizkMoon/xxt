//! 传输层与请求策略。
//!
//! `Transport` 是唯一换成网络的缝（D6）：`HttpTransport` 是 reqwest 实现，
//! `FakeTransport` 供测试按脚本吐响应。退避、写不重放、3xx 跳登录页、9010 识别
//! 全是纯函数 `classify`，`Session` 只按它的判定执行，策略因此可以离线单测。

use std::collections::VecDeque;
use std::sync::{Mutex, Once};

use crate::error::ProtoError;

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

impl Transport for HttpTransport {
    async fn send(&self, request: Request) -> Result<Response, ProtoError> {
        let builder = match request.method {
            Method::Get => self.client.get(&request.url).query(&request.query),
            Method::Post => self.client.post(&request.url).form(&request.form),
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
}

/// 策略判定结果。`Session` 对每种结果只做一件事。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Verdict {
    /// 可以交给调用方。
    Ok,
    /// 换一次请求再试，先睡这么久。
    Retry { delay_secs: u64 },
    /// 被 9010 拦住且重试阶梯用尽：账号暂停等人工。
    Captcha,
    /// 跳到登录页。对写请求而言这是「确定没写进去」（D6）。
    LoginPage,
    /// 写请求 5xx/超时：结果不确定，落 pending_writes，不重放。
    Uncertain,
    /// 读请求重试用尽或其他失败。
    Failed,
}

/// 一次响应的归类。
///
/// `attempt` 是已经用掉的退避次数（0 表示首次尝试），`status` 为 None 表示连接层失败。
pub fn classify(
    method: Method,
    attempt: usize,
    status: Option<u16>,
    location: Option<&str>,
    body: &str,
) -> Verdict {
    if is_antispider(location, body) {
        return match retry_delay(method, attempt) {
            Some(delay_secs) => Verdict::Retry { delay_secs },
            None if method.is_idempotent() => Verdict::Captcha,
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
            None if method.is_idempotent() => Verdict::Failed,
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

fn is_login_location(location: Option<&str>) -> bool {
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
