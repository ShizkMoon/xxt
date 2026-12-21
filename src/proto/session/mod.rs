//! 会话：cookie jar、登录态探测、登录。协议层的 HTTP 出口都从这里走。
//!
//! cookie 的持久化不在这里做（D2：proto 不落盘）。`CookiePersist` 是注入缝，
//! 实现在根 package，密钥与 SQLite 都归它管。

pub mod cache;
pub mod download;
pub mod login;
pub mod read;
pub mod write;

pub use read::{NoticeQuery, PanIndex};
pub use write::{captcha_url, submit_url};

use std::collections::BTreeMap;
use std::time::Duration;

use crate::proto::endpoints::{Endpoint, BASE, COURSE_LIST, LOGIN};
use crate::proto::error::ProtoError;
use crate::proto::model::Course;
use crate::proto::parse;
use crate::proto::transport::{
    classify, is_login_page, Method, Request, Response, Transport, Verdict,
};

/// 个人资料。`uid`/`fid` 是登录态的标志字段，缺了就是没登录或页面改版；
/// `name`/`school` 只用于展示，取不到就给 null，不编造。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Profile {
    pub name: Option<String>,
    pub school: Option<String>,
    pub uid: String,
    pub fid: String,
}

/// `probe` 跟随 3xx 的上限：实测一跳就够（`?ws=1`），留余量不追环。
const BASE_REDIRECTS_MAX: usize = 3;

/// 读接口跟随 3xx 的上限：`stucoursemiddle` 实测一跳，留余量防跳转环。
pub const READ_REDIRECTS_MAX: usize = 5;

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CookieJar {
    cookies: BTreeMap<String, String>,
}

impl CookieJar {
    pub fn from_map(cookies: BTreeMap<String, String>) -> Self {
        Self { cookies }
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

    /// 整份 jar，给请求填 `Cookie` 头用。
    pub fn pairs(&self) -> Vec<(String, String)> {
        self.cookies
            .iter()
            .map(|(name, value)| (name.clone(), value.clone()))
            .collect()
    }

    pub fn is_empty(&self) -> bool {
        self.cookies.is_empty()
    }

    /// 只取 `name=value`，属性（Path/Expires）丢弃——与旧读侧 `_save_cookies`
    /// 的持久化口径一致，会话靠服务端每次下发的 cookie 自我维持。
    fn absorb(&mut self, set_cookies: &[String]) {
        for header in set_cookies {
            // 无属性的 Set-Cookie（name=value）也要收：split_once(';') 会把整条丢弃。
            let pair = header.split(';').next().unwrap_or_default();
            let Some((name, value)) = pair.split_once('=') else {
                continue;
            };
            let name = name.trim();
            if name.is_empty() {
                continue;
            }
            self.cookies
                .insert(name.to_owned(), value.trim().to_owned());
        }
    }
}

/// cookie 持久化缝。实现方决定加密、落哪张表、密钥从哪来（根 package 的 `store::cookies`）。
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
    /// 课程页签名缓存 + 课程级最小间隔（D9）。同一进程内同一门课只打一次课程页。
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

    /// 发一个端点请求，按 `transport::classify` 的判定重试或失败。
    /// params 在 GET 上拼查询串，在 POST 上作表单体。
    pub async fn call(
        &mut self,
        endpoint: &Endpoint,
        params: Vec<(String, String)>,
    ) -> Result<Response, ProtoError> {
        self.call_with_referer(endpoint, params, None).await
    }

    /// 同 [`Session::call`]，但带上 `Referer`：课程中间页实测需要
    /// `https://mooc1.chaoxing.com/visit/interaction` 作为来源页。
    pub async fn call_with_referer(
        &mut self,
        endpoint: &Endpoint,
        params: Vec<(String, String)>,
        referer: Option<String>,
    ) -> Result<Response, ProtoError> {
        let request = Request {
            method: endpoint.method,
            url: endpoint.url.to_owned(),
            query: match endpoint.method {
                Method::Get => params.clone(),
                Method::Post => Vec::new(),
            },
            form: match endpoint.method {
                Method::Post => params,
                Method::Get => Vec::new(),
            },
            referer,
            cookies: Vec::new(),
        };
        let response = self.send_with_policy(request, endpoint.id).await?;
        self.jar.absorb(&response.set_cookies);
        Ok(response)
    }

    /// 按完整 URL 发请求：给 URL 里带路径参数、装不进 `Endpoint.url` 的端点用
    /// （`multimedia/log/a/{cpi}/{dtoken}`）。策略与 `call` 完全一致。
    pub async fn call_url(
        &mut self,
        method: Method,
        url: String,
        params: Vec<(String, String)>,
        referer: Option<String>,
    ) -> Result<Response, ProtoError> {
        // 没有注册表 id 的端点用完整 URL 当端点名：退避与报错都按它认端点。
        let endpoint_id = url.clone();
        let request = Request {
            method,
            url,
            query: match method {
                Method::Get => params.clone(),
                Method::Post => Vec::new(),
            },
            form: match method {
                Method::Post => params,
                Method::Get => Vec::new(),
            },
            referer,
            cookies: Vec::new(),
        };
        let response = self.send_with_policy(request, &endpoint_id).await?;
        self.jar.absorb(&response.set_cookies);
        Ok(response)
    }

    /// 发一个 GET 端点并跟随 3xx 的 `Location`。只给需要跟跳的读接口用：
    /// 全局自动跟随会吃掉下载入口自己要读的 302。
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

    /// 发一个完整 URL 的 GET 并跟随 3xx 的 `Location`（作业 task 链接实测 302 到作答/查看页）。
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
    ///
    /// M1 的上报探针专用：撞上 9010 必须立刻停手，而读请求的 4/15/45s 退避会把
    /// 「总预算 ≤10 跳」直接打穿。
    pub async fn send_once(&mut self, request: Request) -> Result<Response, ProtoError> {
        let mut request = request;
        request.cookies = self.jar.pairs();
        let response = self.transport.send(request).await?;
        self.jar.absorb(&response.set_cookies);
        Ok(response)
    }

    /// `endpoint` 是注册表 id（带路径参数的路由传完整 URL），随 `Verdict::Captcha`
    /// 一起交出去，上层据此决定写哪一行 `rate_state`。
    async fn send_with_policy(
        &mut self,
        request: Request,
        endpoint: &str,
    ) -> Result<Response, ProtoError> {
        // jar 是 cookie 的唯一真源：每条出网请求都从它取一次，调用方不必关心。
        let mut request = request;
        request.cookies = self.jar.pairs();
        let method = request.method;
        let mut attempt = 0usize;
        loop {
            let outcome = self.transport.send(request.clone()).await;
            // Gate / 包装层把限流与 401 直接编码成 Risk / Auth：立即上抛，避免按读退避
            // 4/15/45 s 重试或把 401 当成可重试的传输失败。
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
                    return Err(ProtoError::Risk { endpoint, until })
                }
                Verdict::Uncertain if request.url == LOGIN.url => {
                    // 登录不是业务写：撞 9010 是账号被风控暂停（D8：Captcha=3），5xx/超时是
                    // 会话没建立起来的传输失败。两条都不进 pending_writes。
                    return Err(if crate::proto::transport::is_antispider(location, body) {
                        ProtoError::Captcha {
                            endpoint: LOGIN.id.to_owned(),
                        }
                    } else {
                        ProtoError::Transport(format!(
                            "登录请求未完成（HTTP {}）",
                            status
                                .map(|s| s.to_string())
                                .unwrap_or_else(|| "无响应".into())
                        ))
                    });
                }
                Verdict::Uncertain => {
                    return Err(ProtoError::UncertainWrite(format!(
                        "{} {} 结果不确定（HTTP {}）",
                        if method == Method::Get { "GET" } else { "POST" },
                        request.url,
                        status
                            .map(|s| s.to_string())
                            .unwrap_or_else(|| "无响应".into())
                    )))
                }
                Verdict::Fatal => {
                    return Err(match outcome {
                        Err(err) => err,
                        Ok(resp) => ProtoError::Transport(format!(
                            "{} 返回 HTTP {}",
                            request.url, resp.status
                        )),
                    })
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

    /// 登录态探测：拉 `i.chaoxing.com/base`，正文是登录页就算未登录，否则按资料页解析。
    pub async fn probe(&mut self) -> Result<LoginState, ProtoError> {
        let mut response = match self.call(&BASE, Vec::new()).await {
            Ok(response) => response,
            // 被 302 到登录页等价于「未登录」，不是错误。
            Err(ProtoError::Auth) => return Ok(LoginState::LoggedOut),
            Err(err) => return Err(err),
        };
        // 登录态下 `i/base` 仍会 302 到 `http://i.chaoxing.com/base?ws=1`（2026-12-07 实测），
        // 跟到落地页才拿得到资料。只跟 3xx 且把 scheme 提回 https：明文那跳没必要真的走明文。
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
                Ok(response) => response,
                Err(ProtoError::Auth) => return Ok(LoginState::LoggedOut),
                Err(err) => return Err(err),
            };
        }
        // 非 200 一律按未登录：登录态下这个端点只会 200，其余（302 到登录页之外的 4xx/5xx
        // 已被 classify 拦下）说明该账号在这台机器上没有有效会话。空响应回放也走这条。
        if response.status != 200 || is_login_page(&response.body) {
            return Ok(LoginState::LoggedOut);
        }
        Ok(LoginState::LoggedIn(parse::profile::parse_profile(
            &response.body,
        )?))
    }

    /// 账号密码登录。成功与否看 `status` 字段；cookie 由响应头吸收进 jar。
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

    /// 我学的课程列表。`fid` 来自登录态资料页，课表相关的 `active` 由调用方叠加。
    pub async fn courses(&mut self, fid: &str) -> Result<Vec<Course>, ProtoError> {
        let response = self
            .call(
                &COURSE_LIST,
                params(&[
                    ("courseType", "1"),
                    ("courseFid", fid),
                    ("courseTeacherid", "0"),
                    ("courseOrderBy", "0"),
                ]),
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

/// 把 `Location` 按 RFC 3986 相对基准地址解开；明文 `http` 提回 `https`，
/// 与 `probe` 同口径：带 Cookie 跟随到明文会泄露会话。非 http(s) 协议不跟。
fn redirect_target(base: &str, location: &str) -> Option<String> {
    let base = url::Url::parse(base).ok()?;
    let mut next = base.join(location.trim()).ok()?;
    if next.scheme() == "http" {
        next.set_scheme("https").ok()?;
    }
    matches!(next.scheme(), "http" | "https").then(|| next.to_string())
}

/// 错误里带响应体片段，但空体要显式说「空」：否则消息以冒号收尾，看不出是没内容还是没取到。
fn head(body: &str, limit: usize) -> String {
    let head: String = body.chars().take(limit).collect();
    let head = head.trim();
    if head.is_empty() {
        "<空响应>".to_owned()
    } else {
        head.to_owned()
    }
}
