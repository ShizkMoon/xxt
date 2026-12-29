//! 会话：cookie jar、登录态探测、登录。协议层的 HTTP 出口都从这里走。
//!
//! cookie 的持久化不在这里做（D2：proto 不落盘）。`CookiePersist` 是注入缝，
//! 实现在根 package，密钥与 SQLite 都归它管。

macro_rules! form {
    ($($key:expr, $value:expr),* $(,)?) => { params(&[$(($key, $value)),*]) };
}
macro_rules! fail {
    ($e:expr $(,)?) => {
        return Err($e)
    };
}
pub mod cache;
pub mod download;
pub mod login;
pub mod read;
pub mod write;
use crate::proto::endpoints::{BASE, COURSE_LIST, Endpoint, LOGIN};
use crate::proto::error::ProtoError;
use crate::proto::model::Course;
use crate::proto::parse;
use crate::proto::transport::{
    Method, Request, Response, Transport, Verdict, classify, is_login_page,
};
pub use read::{NoticeQuery, PanIndex};
use std::collections::BTreeMap;
use std::time::Duration;
pub use write::{captcha_url, submit_url};
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Profile {
    pub name: Option<String>,
    pub school: Option<String>,
    pub uid: String,
    pub fid: String,
}
fn build_request(
    method: Method,
    url: String,
    params: Vec<(String, String)>,
    referer: Option<String>,
) -> Request {
    let (query, form) = match method {
        Method::Get => (params, Vec::new()),
        Method::Post => (Vec::new(), params),
    };
    Request {
        method,
        url,
        query,
        form,
        referer,
        cookies: Vec::new(),
    }
}
const BASE_REDIRECTS_MAX: usize = 3;
pub const READ_REDIRECTS_MAX: usize = 5;
#[derive(Debug, Clone, Default)]
pub struct CookieJar {
    cookies: BTreeMap<String, String>,
    revision: u64,
}
impl PartialEq for CookieJar {
    fn eq(&self, other: &Self) -> bool {
        self.cookies == other.cookies
    }
}
impl Eq for CookieJar {}
impl CookieJar {
    pub fn from_map(cookies: BTreeMap<String, String>) -> Self {
        Self {
            cookies,
            revision: 0,
        }
    }
    pub fn to_map(&self) -> BTreeMap<String, String> {
        self.cookies.clone()
    }
    pub fn get(&self, name: &str) -> Option<&str> {
        self.cookies.get(name).map(String::as_str)
    }
    pub fn len(&self) -> usize {
        self.cookies.len()
    }
    pub fn pairs(&self) -> Vec<(String, String)> {
        self.cookies
            .iter()
            .map(|(name, value)| (name.clone(), value.clone()))
            .collect()
    }
    pub fn is_empty(&self) -> bool {
        self.cookies.is_empty()
    }
    pub fn revision(&self) -> u64 {
        self.revision
    }
    fn absorb(&mut self, set_cookies: &[String]) {
        for header in set_cookies {
            let pair = header.split(';').next().unwrap_or_default();
            let Some((name, value)) = pair.split_once('=') else {
                continue;
            };
            let name = name.trim();
            let value = value.trim();
            if name.is_empty() || self.cookies.get(name).is_some_and(|old| old == value) {
                continue;
            }
            self.cookies.insert(name.to_owned(), value.to_owned());
            self.revision = self.revision.wrapping_add(1);
        }
    }
}
pub trait CookiePersist: Send + Sync {
    fn load(&self) -> Result<Option<BTreeMap<String, String>>, ProtoError>;
    fn save(&self, cookies: &BTreeMap<String, String>) -> Result<(), ProtoError>;
}
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LoginState {
    LoggedIn(Profile),
    LoggedOut,
}
pub struct Session<T: Transport> {
    transport: T,
    jar: CookieJar,
    course_pages: cache::CoursePageCache,
}
impl<T: Transport> Session<T> {
    pub fn new(transport: T) -> Self {
        Self {
            transport,
            jar: CookieJar::default(),
            course_pages: cache::CoursePageCache::default(),
        }
    }
    pub fn with_jar(transport: T, jar: CookieJar) -> Self {
        Self {
            transport,
            jar,
            course_pages: cache::CoursePageCache::default(),
        }
    }
    pub fn jar(&self) -> &CookieJar {
        &self.jar
    }
    pub fn transport(&self) -> &T {
        &self.transport
    }
    pub async fn call(
        &mut self,
        endpoint: &Endpoint,
        params: Vec<(String, String)>,
    ) -> Result<Response, ProtoError> {
        self.call_with_referer(endpoint, params, None).await
    }
    pub async fn call_with_referer(
        &mut self,
        endpoint: &Endpoint,
        params: Vec<(String, String)>,
        referer: Option<String>,
    ) -> Result<Response, ProtoError> {
        let request = build_request(endpoint.method, endpoint.url.to_owned(), params, referer);
        let response = self.send_with_policy(request, endpoint.id).await?;
        self.jar.absorb(&response.set_cookies);
        Ok(response)
    }
    pub async fn call_url(
        &mut self,
        method: Method,
        url: String,
        params: Vec<(String, String)>,
        referer: Option<String>,
    ) -> Result<Response, ProtoError> {
        let endpoint_id = url.clone();
        let request = build_request(method, url, params, referer);
        let response = self.send_with_policy(request, &endpoint_id).await?;
        self.jar.absorb(&response.set_cookies);
        Ok(response)
    }
    pub async fn get_following(
        &mut self,
        endpoint: &Endpoint,
        params: Vec<(String, String)>,
        referer: Option<String>,
    ) -> Result<Response, ProtoError> {
        let url = endpoint.url.to_owned();
        let response = self
            .call_with_referer(endpoint, params, referer.clone())
            .await?;
        self.follow_redirects(response, url, referer).await
    }
    pub async fn get_url_following(
        &mut self,
        url: String,
        referer: Option<String>,
    ) -> Result<Response, ProtoError> {
        let response = self
            .call_url(Method::Get, url.clone(), Vec::new(), referer.clone())
            .await?;
        self.follow_redirects(response, url, referer).await
    }
    async fn follow_redirects(
        &mut self,
        mut response: Response,
        mut url: String,
        referer: Option<String>,
    ) -> Result<Response, ProtoError> {
        for _ in 0..READ_REDIRECTS_MAX {
            if !matches!(response.status, 301 | 302 | 303 | 307 | 308) {
                break;
            }
            let Some(location) = response.location.as_deref() else {
                break;
            };
            let Some(next) = redirect_target(&url, location) else {
                break;
            };
            url = next.clone();
            response = self
                .call_url(Method::Get, next, Vec::new(), referer.clone())
                .await?;
        }
        Ok(response)
    }
    /// 单发一次，不套策略：写请求不重放（D6），结果由调用方自己判定。
    /// M1 的上报探针专用：撞上 9010 必须立刻停手，而读请求的 4/15/45s 退避会把
    pub async fn send_once(&mut self, request: Request) -> Result<Response, ProtoError> {
        let mut request = request;
        request.cookies = self.jar.pairs();
        let response = self.transport.send(request).await?;
        self.jar.absorb(&response.set_cookies);
        Ok(response)
    }
    pub(super) async fn send_upload_once(
        &mut self,
        request: crate::proto::transport::UploadRequest,
    ) -> Result<Response, ProtoError> {
        let mut request = request;
        request.cookies = self.jar.pairs();
        let response = self.transport.send_upload(request).await?;
        self.jar.absorb(&response.set_cookies);
        Ok(response)
    }
    async fn send_with_policy(
        &mut self,
        request: Request,
        endpoint: &str,
    ) -> Result<Response, ProtoError> {
        let mut request = request;
        request.cookies = self.jar.pairs();
        let method = request.method;
        let mut attempt = 0usize;
        loop {
            let outcome = self.transport.send(request.clone()).await;
            if matches!(
                &outcome,
                Err(ProtoError::Auth) | Err(ProtoError::Risk { .. })
            ) {
                return outcome;
            }
            let (status, location, body) = match &outcome {
                Ok(resp) => (
                    Some(resp.status),
                    resp.location.as_deref(),
                    resp.body.as_str(),
                ),
                Err(_) => (None, None, ""),
            };
            match classify(endpoint, method, attempt, status, location, body) {
                Verdict::Ok => return outcome,
                Verdict::LoginPage => return Err(ProtoError::Auth),
                Verdict::Captcha { endpoint } => return Err(ProtoError::Captcha { endpoint }),
                Verdict::Risk { endpoint, until } => {
                    return Err(ProtoError::Risk { endpoint, until });
                }
                Verdict::Uncertain if request.url == LOGIN.url => {
                    // 登录不是业务写：撞 9010 是账号被风控暂停（D8：Captcha=3），5xx/超时是
                    fail! { if crate::proto::transport::is_antispider(location, body) {ProtoError::Captcha {endpoint: LOGIN.id.to_owned(),}} else {ProtoError::Transport(format! ("登录请求未完成（HTTP {}）", status .map(|s| s.to_string()) .unwrap_or_else(|| "无响应".into())),)} };
                }
                Verdict::Uncertain => {
                    fail! { ProtoError::UncertainWrite(format! ("{} {} 结果不确定（HTTP {}）", if method == Method::Get {"GET"} else {"POST"}, request.url, status .map(|s| s.to_string()) .unwrap_or_else(|| "无响应".into())),) };
                }
                Verdict::Fatal => {
                    fail! { match outcome {Err(err) => err, Ok(resp) => ProtoError::Transport(format! ("{} 返回 HTTP {}", request.url, resp.status),),} };
                }
                Verdict::Retry { delay_secs } => {
                    tracing::debug!(
                        url = %request.url,
                        attempt,
                        delay_secs,
                        "请求失败，退避后重试"
                    );
                    tokio::time::sleep(Duration::from_secs(delay_secs)).await;
                    attempt += 1;
                }
            }
        }
    }
    pub async fn probe(&mut self) -> Result<LoginState, ProtoError> {
        let mut response = match self.call(&BASE, Vec::new()).await {
            Ok(response) => response,
            Err(ProtoError::Auth) => return Ok(LoginState::LoggedOut),
            Err(err) => return Err(err),
        };
        for _ in 0..BASE_REDIRECTS_MAX {
            if response.status != 302 {
                break;
            }
            let Some(location) = response.location.clone().filter(|l| l.starts_with("http")) else {
                break;
            };
            let url = location.replacen("http://", "https://", 1);
            response = match self
                .send_with_policy(
                    Request {
                        method: Method::Get,
                        url,
                        query: Vec::new(),
                        form: Vec::new(),
                        referer: None,
                        cookies: Vec::new(),
                    },
                    BASE.id,
                )
                .await
            {
                Ok(response) => {
                    self.jar.absorb(&response.set_cookies);
                    response
                }
                Err(ProtoError::Auth) => return Ok(LoginState::LoggedOut),
                Err(err) => return Err(err),
            };
        }
        if response.status != 200 || is_login_page(&response.body) {
            return Ok(LoginState::LoggedOut);
        }
        Ok(LoginState::LoggedIn(parse::profile::parse_profile(
            &response.body,
        )?))
    }
    pub async fn login(&mut self, phone: &str, password: &str) -> Result<(), ProtoError> {
        let response = self
            .call(&LOGIN, login::form_params(phone, password))
            .await?;
        let body: serde_json::Value = serde_json::from_str(&response.body).map_err(|_| {
            ProtoError::LoginRejected(format!(
                "登录响应不是 JSON（HTTP {}）：{}",
                response.status,
                head(&response.body, 120)
            ))
        })?;
        if body.get("status").and_then(serde_json::Value::as_bool) == Some(true) {
            return Ok(());
        }
        let message = body
            .get("msg2")
            .and_then(serde_json::Value::as_str)
            .or_else(|| body.get("message").and_then(serde_json::Value::as_str))
            .unwrap_or("登录失败（账号密码错误或需要额外验证）");
        Err(ProtoError::LoginRejected(message.to_owned()))
    }
    pub async fn courses(&mut self, fid: &str) -> Result<Vec<Course>, ProtoError> {
        let response = self
            .call(
                &COURSE_LIST,
                form! { "courseType", "1", "courseFid", fid, "courseTeacherid", "0", "courseOrderBy", "0" },
            )
            .await?;
        parse::courses::parse_courses(&response.body)
    }
}
pub fn params(pairs: &[(&str, &str)]) -> Vec<(String, String)> {
    pairs
        .iter()
        .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
        .collect()
}
/// 与 `probe` 同口径：带 Cookie 跟随到明文会泄露会话。非 http(s) 协议不跟。
fn redirect_target(base: &str, location: &str) -> Option<String> {
    let base = url::Url::parse(base).ok()?;
    let mut next = base.join(location.trim()).ok()?;
    if next.scheme() == "http" {
        next.set_scheme("https").ok()?;
    }
    matches!(next.scheme(), "http" | "https").then(|| next.to_string())
}
fn head(body: &str, limit: usize) -> String {
    let head: String = body.chars().take(limit).collect();
    let head = head.trim();
    if head.is_empty() {
        "<空响应>".to_owned()
    } else {
        head.to_owned()
    }
}
