use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use serde::Deserialize;
use serde_json::json;

use crate::kernel::error::{ErrorCode, KernelError, NextStep};
use crate::proto::class::{canonical_endpoint_id, scope_for};
use crate::proto::endpoints::{media_status_url, DOWNLOAD};
use crate::proto::error::ProtoError;
use crate::proto::model::{AssetSource, Course};
use crate::proto::session::{params, Session};
use crate::proto::transport::{
    is_antispider_response, is_login_location, is_login_page, BinaryRequest, BinaryResponse,
    Method, Response,
};

use super::platform::{proto_error_to_kernel, Platform};
use super::transport::GateTransport;

const CDN_REFERER: &str = "https://pan-yz.chaoxing.com/";
const STATUS_REFERER: &str = "https://mooc1.chaoxing.com/";
const OFFICIAL_DOMAINS: [&str; 2] = ["chaoxing.com", "chaoxingcdn.com"];
const MAX_REDIRECT_HOPS: usize = 6;
const RETRY_WAIT: Duration = Duration::from_millis(1500);
const MAX_TRANSIENT_RETRIES: usize = 2;
const TRANSIENT_BACKOFF: Duration = Duration::from_millis(500);
const RATE_WAIT_FALLBACK_SECS: u32 = 60;

#[derive(Debug)]
pub enum MediaFetchError {
    Item(String),
    Fatal(KernelError),
}

impl From<KernelError> for MediaFetchError {
    fn from(err: KernelError) -> Self {
        Self::Fatal(err)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FetchedMedia {
    pub bytes: u64,
    pub content_disposition: Option<String>,
}

enum Failure {
    Item(AssetError),
    Fatal(KernelError),
}

impl From<KernelError> for Failure {
    fn from(err: KernelError) -> Self {
        Self::Fatal(err)
    }
}

impl From<Failure> for MediaFetchError {
    fn from(failure: Failure) -> Self {
        match failure {
            Failure::Item(err) => Self::Item(err.message()),
            Failure::Fatal(err) => Self::Fatal(err),
        }
    }
}

#[derive(Debug)]
enum AssetError {
    NonOfficialUrl(String),
    ForeignHost(String),
    RedirectWithoutLocation,
    TooManyRedirects,
    MissingMediaUrl(String),
    EmptyBody,
    Network,
    TextContent,
    InvalidObjectId,
    Status {
        status: u16,
        kind: String,
        note: String,
    },
}

impl AssetError {
    fn message(&self) -> String {
        match self {
            Self::NonOfficialUrl(host) => format!("地址不在官方域 {host}：不发请求"),
            Self::ForeignHost(host) => format!("重定向到非官方域 {host}：不跟"),
            Self::RedirectWithoutLocation => "3xx 没有 Location：不猜目标".to_owned(),
            Self::TooManyRedirects => {
                format!("重定向超过 {MAX_REDIRECT_HOPS} 跳：不跟")
            }
            Self::MissingMediaUrl(detail) => {
                format!("status 响应里没有可下载的 http 字段：{detail}")
            }
            Self::EmptyBody => "响应 200 但正文 0 字节".to_owned(),
            Self::Network => "网络请求失败".to_owned(),
            Self::TextContent => "响应是文本/HTML/JSON/XML 而不是二进制资产：拒绝".to_owned(),
            Self::InvalidObjectId => "媒体 objectid 格式无效".to_owned(),
            Self::Status { status, kind, note } => {
                format!("{kind} 返回 HTTP {status}：{note}")
            }
        }
    }
}

impl Platform {
    pub async fn fetch_asset_media(
        &self,
        store: &mut crate::kernel::store::Store,
        profile_id: i64,
        source: AssetSource,
        dest: &Path,
    ) -> Result<FetchedMedia, MediaFetchError> {
        let dest = dest.to_path_buf();
        let (gate, bearer) = self.binary_parts();
        self.with_session(store, profile_id, "下载资产", move |session, phone| {
            let gate = Arc::clone(&gate);
            let bearer = Arc::clone(&bearer);
            Box::pin(async move {
                let binary = GateTransport::new(gate, bearer, profile_id);
                let (url, referer) = match &source {
                    AssetSource::ObjectId { objectid } => {
                        let objectid = validate_objectid(objectid)?;
                        let status_url = media_status_url(&objectid);
                        let response = session
                            .call_url(
                                Method::Get,
                                status_url,
                                Vec::new(),
                                Some(STATUS_REFERER.to_owned()),
                            )
                            .await
                            .map_err(|err| proto_failure(err, "读取媒体状态", phone))?;
                        if let Some(failure) =
                            text_response_failure(&response, "读取媒体状态", "ananas/status", phone)
                        {
                            return Err(failure.into());
                        }
                        if response.status != 200 {
                            return Err(Failure::Item(status_error(
                                response.status,
                                "ananas/status",
                                false,
                            ))
                            .into());
                        }
                        let media = media_url_of(&response.body)?;
                        (media, Some(CDN_REFERER))
                    }
                    AssetSource::DirectUrl { url } => {
                        let url = normalize_direct_url(url);
                        (url, None)
                    }
                };
                fetch_with_fallback(&binary, session, profile_id, &dest, url, referer, phone).await
            })
        })
        .await
    }

    pub async fn fetch_material_media(
        &self,
        store: &mut crate::kernel::store::Store,
        profile_id: i64,
        course: Course,
        data_id: i64,
        dest: &Path,
    ) -> Result<FetchedMedia, MediaFetchError> {
        let dest = dest.to_path_buf();
        let (gate, bearer) = self.binary_parts();
        self.with_session(
            store,
            profile_id,
            "下载课程资料",
            move |session, phone| {
                let gate = Arc::clone(&gate);
                let bearer = Arc::clone(&bearer);
                Box::pin(async move {
                    let binary = GateTransport::new(gate, bearer, profile_id);
                    let response = session
                        .call(
                            &DOWNLOAD,
                            params(&[
                                ("dataId", &data_id.to_string()),
                                ("classId", &course.clazzid),
                                ("cpi", &course.cpi),
                                ("courseId", &course.courseid),
                                ("ut", "s"),
                            ]),
                        )
                        .await
                        .map_err(|err| proto_failure(err, "解析资料下载入口", phone))?;
                    if let Some(failure) =
                        text_response_failure(&response, "解析资料下载入口", DOWNLOAD.id, phone)
                    {
                        return Err(failure.into());
                    }
                    let Some(location) = response
                        .location
                        .as_deref()
                        .map(str::trim)
                        .filter(|value| !value.is_empty())
                    else {
                        return Err(Failure::Item(AssetError::Status {
                            status: response.status,
                            kind: "资料下载入口".to_owned(),
                            note: "没有返回下载地址".to_owned(),
                        })
                        .into());
                    };
                    let url = resolve_location(&format!("{}/", DOWNLOAD.url), location);
                    fetch_with_fallback(
                        &binary,
                        session,
                        profile_id,
                        &dest,
                        url,
                        Some(CDN_REFERER),
                        phone,
                    )
                    .await
                })
            },
        )
        .await
    }
}

fn validate_objectid(raw: &str) -> Result<String, Failure> {
    let value = raw.trim();
    if value.len() == 32 && value.bytes().all(|b| b.is_ascii_hexdigit()) {
        Ok(value.to_ascii_lowercase())
    } else {
        Err(Failure::Item(AssetError::InvalidObjectId))
    }
}

fn normalize_direct_url(raw: &str) -> String {
    let value = raw.trim();
    if value.starts_with("//") {
        format!("https:{value}")
    } else {
        value.to_owned()
    }
}

async fn fetch_with_fallback(
    platform: &GateTransport,
    session: &mut Session<GateTransport>,
    profile_id: i64,
    dest: &Path,
    url: String,
    referer: Option<&'static str>,
    phone: &str,
) -> Result<FetchedMedia, MediaFetchError> {
    match fetch_loop(
        platform,
        session,
        profile_id,
        dest,
        url.clone(),
        referer,
        false,
        phone,
    )
    .await
    {
        Err(Failure::Item(AssetError::Status { status: 403, .. })) if referer.is_none() => {
            fetch_loop(
                platform,
                session,
                profile_id,
                dest,
                url,
                Some(CDN_REFERER),
                true,
                phone,
            )
            .await
            .map_err(MediaFetchError::from)
        }
        other => other.map_err(MediaFetchError::from),
    }
}

#[allow(clippy::too_many_arguments)]
async fn fetch_loop(
    platform: &GateTransport,
    session: &mut Session<GateTransport>,
    profile_id: i64,
    dest: &Path,
    initial_url: String,
    referer: Option<&'static str>,
    referer_retried: bool,
    phone: &str,
) -> Result<FetchedMedia, Failure> {
    let mut current = initial_url;
    let mut hops = 0usize;
    let mut packaging_retried = false;
    let mut transient_retries = 0usize;
    loop {
        if !official_url(&current) {
            let host = host_of(&current).unwrap_or("未知主机").to_owned();
            return Err(Failure::Item(if hops == 0 {
                AssetError::NonOfficialUrl(host)
            } else {
                AssetError::ForeignHost(host)
            }));
        }
        let mut response = fetch_once(
            platform, session, profile_id, dest, &current, referer, phone,
        )
        .await?;
        if let Some(failure) = binary_response_failure(&response, phone) {
            return Err(failure);
        }
        match response.status {
            200 if response.bytes > 0 => {
                if looks_like_text_payload(dest) {
                    return Err(Failure::Item(AssetError::TextContent));
                }
                return Ok(FetchedMedia {
                    bytes: response.bytes,
                    content_disposition: response.content_disposition,
                });
            }
            200 => return Err(Failure::Item(AssetError::EmptyBody)),
            202 if !packaging_retried => {
                packaging_retried = true;
                tokio::time::sleep(RETRY_WAIT).await;
            }
            202 => {
                return Err(Failure::Item(status_error(
                    202,
                    "CDN 下载（202 后重试）",
                    referer_retried,
                )));
            }
            429 => {
                return Err(rate_failure("CDN 下载", 429, "被限流，稍后再试"));
            }
            300..=399 => {
                let Some(location) = response.location.take() else {
                    return Err(Failure::Item(AssetError::RedirectWithoutLocation));
                };
                hops += 1;
                if hops > MAX_REDIRECT_HOPS {
                    return Err(Failure::Item(AssetError::TooManyRedirects));
                }
                current = resolve_location(&current, &location);
            }
            status @ 500..=599 => {
                if transient_retries < MAX_TRANSIENT_RETRIES {
                    transient_retries += 1;
                    tokio::time::sleep(TRANSIENT_BACKOFF * transient_retries as u32).await;
                    continue;
                }
                return Err(rate_failure(
                    "CDN 下载",
                    status,
                    &format!("HTTP {status}：重试 {transient_retries} 次仍失败（服务端错误）"),
                ));
            }
            status => {
                return Err(Failure::Item(status_error(
                    status,
                    "CDN 下载",
                    referer_retried,
                )));
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn fetch_once(
    platform: &GateTransport,
    session: &mut Session<GateTransport>,
    _profile_id: i64,
    dest: &Path,
    url: &str,
    referer: Option<&str>,
    phone: &str,
) -> Result<BinaryResponse, Failure> {
    let request = BinaryRequest {
        url: url.to_owned(),
        referer: referer.map(str::to_owned),
        cookies: session.jar().pairs(),
        path: dest.to_path_buf(),
        max_bytes: None,
    };
    let scope = binary_scope(url);
    platform
        .fetch_binary_scoped(request, &scope)
        .await
        .map_err(|err| proto_failure(err, "下载资产", phone))
}

fn binary_scope(url: &str) -> String {
    match canonical_endpoint_id(url) {
        Some(id) => scope_for(id),
        None => scope_for(origin_of(url).unwrap_or(url)),
    }
}

fn auth_failure(action: &str, phone: &str) -> Failure {
    Failure::Fatal(proto_error_to_kernel(
        ProtoError::Auth,
        action,
        Some(phone),
        None,
    ))
}

fn captcha_failure(action: &str, endpoint: &str, phone: &str, status: Option<u16>) -> Failure {
    let mut err = proto_error_to_kernel(
        ProtoError::Captcha {
            endpoint: endpoint.to_owned(),
        },
        action,
        Some(phone),
        None,
    );
    if let Some(status) = status {
        err = err.with_details(json!({
            "endpoint": endpoint,
            "protocol": "unverified",
            "status": status,
            "antispider": true,
        }));
    }
    Failure::Fatal(err)
}

fn rate_failure(action: &str, status: u16, message: &str) -> Failure {
    let after_s = RATE_WAIT_FALLBACK_SECS;
    Failure::Fatal(
        KernelError::new(ErrorCode::RateLimited, format!("{action}失败：{message}"))
            .with_next(NextStep::Retry { after_s })
            .with_details(json!({
                "status": status,
                "retry_after_s": after_s,
            })),
    )
}

fn text_response_failure(
    response: &Response,
    action: &str,
    endpoint: &str,
    phone: &str,
) -> Option<Failure> {
    if is_antispider_response(response) || response.status == 418 {
        return Some(captcha_failure(
            action,
            endpoint,
            phone,
            Some(response.status),
        ));
    }
    if response.status == 401
        || is_login_location(response.location.as_deref())
        || (matches!(response.status, 200 | 403) && is_login_page(&response.body))
    {
        return Some(auth_failure(action, phone));
    }
    match response.status {
        429 => Some(rate_failure(action, 429, "被限流，稍后再试")),
        status @ 500..=599 => Some(rate_failure(
            action,
            status,
            &format!("HTTP {status}：服务端错误"),
        )),
        _ => None,
    }
}

fn binary_response_failure(response: &BinaryResponse, phone: &str) -> Option<Failure> {
    let location = response.location.as_deref();
    if response.status == 418
        || location.is_some_and(|loc| loc.to_ascii_lowercase().contains("antispider"))
    {
        return Some(captcha_failure(
            "CDN 下载",
            "ananas/download",
            phone,
            Some(response.status),
        ));
    }
    if response.status == 401 || is_login_location(location) {
        return Some(auth_failure("CDN 下载", phone));
    }
    None
}

fn proto_failure(err: ProtoError, action: &str, phone: &str) -> Failure {
    match &err {
        ProtoError::Auth
        | ProtoError::Captcha { .. }
        | ProtoError::Risk { .. }
        | ProtoError::ParseDrift { .. } => {
            Failure::Fatal(proto_error_to_kernel(err, action, Some(phone), None))
        }
        _ => Failure::Item(AssetError::Network),
    }
}

fn media_url_of(body: &str) -> Result<String, Failure> {
    #[derive(Deserialize)]
    struct Raw {
        #[serde(default)]
        http: Option<String>,
    }
    let raw: Raw = serde_json::from_str(body).map_err(|err| {
        Failure::Item(AssetError::MissingMediaUrl(format!(
            "响应不是 JSON（{err}）"
        )))
    })?;
    match raw.http {
        Some(url) if !url.trim().is_empty() => Ok(url.trim().to_owned()),
        _ => Err(Failure::Item(AssetError::MissingMediaUrl(
            "http 字段缺失或为空".to_owned(),
        ))),
    }
}

fn status_error(status: u16, kind: &str, referer_retried: bool) -> AssetError {
    let note = match status {
        403 if referer_retried => "已带 Referer 重试一次仍被拒，source 可能已过期",
        403 => "source 可能已过期",
        404 | 410 => "source 已不存在",
        429 => "被限流，稍后再试",
        500..=599 => "服务端错误",
        _ => "未预期的状态码",
    };
    AssetError::Status {
        status,
        kind: kind.to_owned(),
        note: note.to_owned(),
    }
}

fn looks_like_text_payload(dest: &Path) -> bool {
    use std::io::Read;
    let Ok(mut file) = std::fs::File::open(dest) else {
        return false;
    };
    let mut head = [0u8; 64];
    let Ok(n) = file.read(&mut head) else {
        return false;
    };
    let first = head[..n].iter().copied().find(|b| !b.is_ascii_whitespace());
    matches!(first, Some(b'<') | Some(b'{') | Some(b'['))
}

fn split_host_port(authority: &str) -> (&str, Option<&str>) {
    match authority.rsplit_once(':') {
        Some((host, port)) if !port.is_empty() && port.bytes().all(|b| b.is_ascii_digit()) => {
            (host, Some(port))
        }
        _ => (authority, None),
    }
}

fn official_url(url: &str) -> bool {
    let Some((_, authority, _)) = split_origin(url) else {
        return false;
    };
    if authority.contains('@') {
        return false;
    }
    let (host, port) = split_host_port(authority);
    if !matches!(port, None | Some("80") | Some("443")) {
        return false;
    }
    let host = host.trim_end_matches('.').to_ascii_lowercase();
    OFFICIAL_DOMAINS
        .iter()
        .any(|domain| host == *domain || host.ends_with(&format!(".{domain}")))
}

fn split_origin(url: &str) -> Option<(&str, &str, &str)> {
    let (scheme, rest) = url.split_once("://")?;
    if scheme != "https" && scheme != "http" {
        return None;
    }
    let end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let (authority, tail) = rest.split_at(end);
    if authority.is_empty() {
        return None;
    }
    Some((scheme, authority, tail))
}

fn origin_of(url: &str) -> Option<&str> {
    let (scheme, authority, _) = split_origin(url)?;
    Some(&url[..scheme.len() + 3 + authority.len()])
}

fn host_of(url: &str) -> Option<&str> {
    let (_, authority, _) = split_origin(url)?;
    Some(split_host_port(authority).0)
}

pub(crate) fn resolve_location(base: &str, location: &str) -> String {
    if location.starts_with("http://") || location.starts_with("https://") {
        return location.to_owned();
    }
    let scheme = base.split_once("://").map_or("https", |(scheme, _)| scheme);
    if let Some(rest) = location.strip_prefix("//") {
        return format!("{scheme}://{rest}");
    }
    let origin = origin_of(base).unwrap_or(base);
    if location.starts_with('/') {
        return format!("{origin}{location}");
    }
    let path = base.split(['?', '#']).next().unwrap_or(base);
    let at = path
        .rfind('/')
        .filter(|at| *at >= origin.len())
        .unwrap_or(origin.len());
    format!("{}/{}", &path[..at], location)
}
