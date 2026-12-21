//! 资产解析与下载（B2/B4 已取证规则）：objectid → `/ananas/status/` → 官方 CDN 白名单逐跳。
//!
//! 所有请求仍经 `Gate`：status 走会话 `call_url`（Media 类），二进制走 Binary 类且 CDN 按
//! origin 归一个 scope。这里只把字节落到调用方给的暂存路径；内容寻址、嗅探与配额由 CAS 管。

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use serde::Deserialize;

use crate::kernel::error::{ErrorCode, KernelError};
use crate::proto::class::{canonical_endpoint_id, scope_for};
use crate::proto::endpoints::{media_status_url, DOWNLOAD};
use crate::proto::error::ProtoError;
use crate::proto::model::{AssetSource, Course};
use crate::proto::session::{params, Session};
use crate::proto::transport::{BinaryRequest, BinaryResponse, Method};

use super::platform::{proto_error_to_kernel, Platform};
use super::transport::GateTransport;

const CDN_REFERER: &str = "https://pan-yz.chaoxing.com/";
const STATUS_REFERER: &str = "https://mooc1.chaoxing.com/";
const OFFICIAL_DOMAINS: [&str; 2] = ["chaoxing.com", "chaoxingcdn.com"];
const MAX_REDIRECT_HOPS: usize = 6;
const RETRY_WAIT: Duration = Duration::from_millis(1500);

/// 一项资产下载的失败：`Item` 写进 manifest 失败项，`Fatal` 让整条命令/run 停下。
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

/// 成功落到暂存路径的字节摘要；mime/sha256 由 CAS 嗅探与计算。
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
    /// 把一条题目素材引用（objectid 或页面直链）下载到 `dest`。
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
                        if response.status != 200 {
                            return Err(Failure::Item(classify_error(
                                response.status,
                                "ananas/status",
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

    /// 把课程资料项通过 `coursedata/downloadData` 302 地址下载到 `dest`。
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
                    if location.to_ascii_lowercase().contains("antispider") {
                        return Err(Failure::Fatal(KernelError::new(
                            ErrorCode::Captcha,
                            "下载课程资料触发平台安全校验",
                        ))
                        .into());
                    }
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
    let mut retry_kind: Option<&'static str> = None;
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
        if matches!(response.status, 202 | 429) && retry_kind.is_none() {
            retry_kind = Some(if response.status == 202 {
                "CDN 下载（202 后重试）"
            } else {
                "CDN 下载（429 退避后重试）"
            });
            tokio::time::sleep(RETRY_WAIT).await;
            response = fetch_once(
                platform, session, profile_id, dest, &current, referer, phone,
            )
            .await?;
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
            202 | 429 => {
                let kind = retry_kind.unwrap_or("CDN 下载（重试）");
                return Err(Failure::Item(status_error(
                    response.status,
                    kind,
                    referer_retried,
                )));
            }
            300..=399 => {
                let Some(location) = response.location.take() else {
                    return Err(Failure::Item(AssetError::RedirectWithoutLocation));
                };
                hops += 1;
                if hops > MAX_REDIRECT_HOPS {
                    return Err(Failure::Item(AssetError::TooManyRedirects));
                }
                current = join_url(&current, &location);
            }
            status => {
                return Err(Failure::Item(status_error(
                    status,
                    "CDN 下载",
                    referer_retried,
                )))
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

fn proto_failure(err: ProtoError, action: &str, phone: &str) -> Failure {
    match &err {
        ProtoError::Auth | ProtoError::Captcha { .. } | ProtoError::Risk { .. } => {
            Failure::Fatal(proto_error_to_kernel(err, action, Some(phone), None))
        }
        ProtoError::ParseDrift { .. } => {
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

fn classify_error(status: u16, kind: &str) -> AssetError {
    status_error(status, kind, false)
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
    let mut file = match std::fs::File::open(dest) {
        Ok(file) => file,
        Err(_) => return false,
    };
    let mut head = [0u8; 64];
    let n = match file.read(&mut head) {
        Ok(n) => n,
        Err(_) => return false,
    };
    let bytes = head[..n]
        .iter()
        .copied()
        .skip_while(|b| b.is_ascii_whitespace())
        .collect::<Vec<_>>();
    matches!(bytes.first(), Some(b'<') | Some(b'{') | Some(b'['))
}

fn official_url(url: &str) -> bool {
    let Some((_, authority, _)) = split_origin(url) else {
        return false;
    };
    if authority.contains('@') {
        return false;
    }
    let (host, port) = match authority.rsplit_once(':') {
        Some((host, port)) if !port.is_empty() && port.bytes().all(|b| b.is_ascii_digit()) => {
            (host, Some(port))
        }
        _ => (authority, None),
    };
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
    match authority.rsplit_once(':') {
        Some((host, port)) if !port.is_empty() && port.bytes().all(|b| b.is_ascii_digit()) => {
            Some(host)
        }
        _ => Some(authority),
    }
}

fn join_url(base: &str, location: &str) -> String {
    if location.starts_with("http://") || location.starts_with("https://") {
        return location.to_owned();
    }
    let scheme = base.split_once("://").map_or("https", |(scheme, _)| scheme);
    if let Some(rest) = location.strip_prefix("//") {
        return format!("{scheme}://{rest}");
    }
    let Some(origin) = origin_of(base) else {
        return location.to_owned();
    };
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

fn resolve_location(base: &str, location: &str) -> String {
    if location.starts_with("http://") || location.starts_with("https://") {
        return location.to_owned();
    }
    let scheme = base.split_once("://").map_or("https", |(scheme, _)| scheme);
    if let Some(rest) = location.strip_prefix("//") {
        return format!("{scheme}://{rest}");
    }
    let Some(origin) = origin_of(base) else {
        return location.to_owned();
    };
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
