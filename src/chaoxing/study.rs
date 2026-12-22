//! `Platform` 的 study 侧出网方法：章节目录 → 任务卡 → 媒体元数据 → 进度上报。
//!
//! 全部走 `Platform::with_session`（Gate Permit 在 `GateTransport` 里取），packs 拿不到
//! 裸 HTTP 客户端。请求形状只复用已取证链：
//! - 章节目录 `mooc2-ans/mycourse/studentcourse?courseid&clazzid&vc=1&cpi`（探针同口径）；
//! - 任务卡 `mooc-ans/knowledge/cards?clazzid&courseid&knowledgeid&num&ut=s&cpi&v=2025-0424-1038-3&mooc2=1`
//!   （参考 `chaoxing/api/base.py:616-640`：`num` 0..6 累加、按卡去重；响应「章节未开放」fail-closed）；
//! - 媒体元数据 `ananas/status/{objectid}?k={fid}&flag=normal`，必须带任务卡 Referer；
//!   仅主 host 明确不可用时改试 `mooc1-api` 备选（带 `_dc`）；
//! - 进度上报 `multimedia/log/a/{cpi}/{dtoken}` 单发不重放（`send_once`）；
//! - 文档/阅读任务点完成上报 `ananas/job/document`、`ananas/job/readv2` 单发不重放。

use std::collections::BTreeSet;
use std::future::Future;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use crate::chaoxing::platform::{proto_error_to_kernel, Platform};
use crate::kernel::error::{ErrorCode, KernelError};
use crate::kernel::store::Store;
use crate::proto::endpoints::{self, MediaLogPrefix};
use crate::proto::error::ProtoError;
use crate::proto::media::{parse_media_status, MediaStatus, Report, ReportOptions};
use crate::proto::model::{CardAttachment, ChapterEntry, Course};
use crate::proto::parse::cards::parse_knowledge_cards;
use crate::proto::parse::chapters::parse_chapter_entries;
use crate::proto::transport::{
    is_antispider_response, is_login_location, is_login_page, Method, Request, Response, Transport,
};

/// 单次状态查询（不带读退避）：只用于只读 `ananas/status` 主备切换。
async fn media_status_once<T: Transport>(
    session: &mut crate::proto::session::Session<T>,
    url: &str,
    query: Vec<(String, String)>,
    referer: &str,
) -> Result<Response, ProtoError> {
    let request = Request {
        method: Method::Get,
        url: url.to_owned(),
        query,
        form: Vec::new(),
        referer: Some(referer.to_owned()),
        cookies: Vec::new(),
    };
    let response = session.send_once(request).await?;
    if is_antispider_response(&response) {
        return Err(ProtoError::Captcha {
            endpoint: url.to_owned(),
        });
    }
    if is_login_location(response.location.as_deref())
        || ((response.status == 200 || response.status == 403) && is_login_page(&response.body))
    {
        return Err(ProtoError::Auth);
    }
    Ok(response)
}

/// 明确的连接层主机不可用；超时/重置等不确定失败不在此列（不重试、不切备选）。
fn host_unavailable_error(message: &str) -> bool {
    let lower = message.to_ascii_lowercase();
    if lower.contains("timed out") || lower.contains("timeout") || lower.contains("超时") {
        return false;
    }
    [
        "refused",
        "拒绝",
        "unreachable",
        "failed to lookup",
        "dns",
        "resolve",
        "no route",
        "connect error",
        "无法连接",
    ]
    .iter()
    .any(|marker| lower.contains(marker))
}

fn epoch_ms() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis())
        .unwrap_or(0)
}

/// 单章节任务卡聚合上限。超过上限时发现阶段返回 `Conflict`，不截断。
pub const MAX_KNOWLEDGE_CARDS: usize = 256;

/// 单个任务卡页面等待期间的续租间隔；必须明显小于 worker 租约 15 s。
const PAGE_HEARTBEAT_INTERVAL: Duration = Duration::from_secs(5);

/// 在等待一次请求完成期间周期性调用 `heartbeat`；请求完成/出错/被取消时
/// 立即返回并释放 ticker，不派生后台任务。心跳失败会取消请求并原样返回错误。
async fn await_with_heartbeat<T, E, F>(
    request: impl Future<Output = Result<T, E>>,
    heartbeat: &mut F,
) -> Result<Result<T, E>, KernelError>
where
    F: FnMut() -> Result<(), KernelError>,
{
    let mut request = std::pin::pin!(request);
    let mut ticker = tokio::time::interval_at(
        tokio::time::Instant::now() + PAGE_HEARTBEAT_INTERVAL,
        PAGE_HEARTBEAT_INTERVAL,
    );
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        tokio::select! {
            result = &mut request => return Ok(result),
            _ = ticker.tick() => heartbeat()?,
        }
    }
}

/// 任务卡地址（同时作为 `ananas/status` 的 Referer）。参数顺序照探针已取证调用。
pub fn knowledge_cards_url(course: &Course, knowledge_id: &str) -> String {
    knowledge_cards_url_page(course, knowledge_id, 0)
}

/// 指定页 `num` 的任务卡地址；`num` 取 `0..=KNOWLEDGE_CARDS_MAX_NUM`。
pub fn knowledge_cards_url_page(course: &Course, knowledge_id: &str, num: u8) -> String {
    format!(
        "{}?clazzid={}&courseid={}&knowledgeid={}&num={}&ut=s&cpi={}&v={}&mooc2=1",
        endpoints::KNOWLEDGE_CARDS.url,
        course.clazzid,
        course.courseid,
        knowledge_id,
        num,
        course.cpi,
        endpoints::KNOWLEDGE_CARDS_VERSION
    )
}

/// 一次文档任务点完成上报的输入。`knowledge_id` 是章节节点 id（`nodeId_<id>-`）。
pub struct DocumentJobRequest<'a> {
    pub clazz_id: &'a str,
    pub course_id: &'a str,
    pub knowledge_id: &'a str,
    pub job_id: &'a str,
    pub jtoken: &'a str,
    /// `_dc` 毫秒时间戳，由调用方从时钟传入（测试可注入）。
    pub now_ms: u128,
}

/// 一次阅读任务点完成上报的输入。
pub struct ReadingJobRequest<'a> {
    pub clazz_id: &'a str,
    pub course_id: &'a str,
    pub knowledge_id: &'a str,
    pub job_id: &'a str,
    pub jtoken: &'a str,
}

/// 一次媒体进度上报的全部输入。`user_id` 由平台从 profile 读取，不经过调用方。
pub struct MediaReportRequest<'a> {
    pub prefix: MediaLogPrefix,
    pub cpi: &'a str,
    pub dtoken: &'a str,
    pub referer: &'a str,
    pub clazz_id: &'a str,
    pub course_id: &'a str,
    pub job_id: &'a str,
    pub object_id: &'a str,
    pub playing_secs: u32,
    pub duration_secs: u32,
    pub isdrag: u8,
    pub other_info: &'a str,
    pub dtype: &'a str,
    /// 卡片 `rt`（`property.rt` / `otherInfo -rt_d|-rt_1`）；`None` 回落 0.9。
    pub rt: Option<&'a str>,
    /// 卡片 `attDuration`；有值才发。
    pub att_duration: Option<&'a str>,
    /// 卡片 `attDurationEnc`；有值才发。
    pub att_duration_enc: Option<&'a str>,
    /// 卡片 `videoFaceCaptureEnc`；为空也发空值参数。
    pub video_face_capture_enc: Option<&'a str>,
    /// `_t` 毫秒时间戳，由调用方从时钟传入（测试可注入）。
    pub now_ms: u128,
}

/// 请求单页任务卡并完成解析；每页请求前与请求等待期间都续租。
async fn fetch_knowledge_cards_page<F>(
    session: &mut crate::proto::session::Session<crate::chaoxing::transport::GateTransport>,
    course: &Course,
    knowledge_id: &str,
    referer: &str,
    num: u8,
    phone: &str,
    heartbeat: &mut F,
) -> Result<Vec<CardAttachment>, KernelError>
where
    F: FnMut() -> Result<(), KernelError>,
{
    heartbeat()?;
    let query = vec![
        ("clazzid".to_string(), course.clazzid.clone()),
        ("courseid".to_string(), course.courseid.clone()),
        ("knowledgeid".to_string(), knowledge_id.to_owned()),
        ("num".to_string(), num.to_string()),
        ("ut".to_string(), "s".to_string()),
        ("cpi".to_string(), course.cpi.clone()),
        (
            "v".to_string(),
            endpoints::KNOWLEDGE_CARDS_VERSION.to_string(),
        ),
        ("mooc2".to_string(), "1".to_string()),
    ];
    let response = await_with_heartbeat(
        session.call_url(
            Method::Get,
            endpoints::KNOWLEDGE_CARDS.url.to_owned(),
            query,
            Some(referer.to_owned()),
        ),
        heartbeat,
    )
    .await?
    .map_err(|err| proto_error_to_kernel(err, "读取任务卡", Some(phone), None))?;
    parse_knowledge_cards(&response.body)
        .map_err(|err| proto_error_to_kernel(err, "解析任务卡", Some(phone), None))
}

impl Platform {
    /// 章节目录页里的全部 `knowledgeid`（按页面顺序去重）。
    pub async fn chapter_knowledge_ids(
        &self,
        store: &mut Store,
        profile_id: i64,
        course: &Course,
    ) -> Result<Vec<String>, KernelError> {
        Ok(self
            .chapter_entries(store, profile_id, course)
            .await?
            .into_iter()
            .map(|entry| entry.knowledge_id)
            .collect())
    }

    /// 章节目录条目及其完成状态；只采信页面明确标记，未见标记保持 `Unknown`。
    pub async fn chapter_entries(
        &self,
        store: &mut Store,
        profile_id: i64,
        course: &Course,
    ) -> Result<Vec<ChapterEntry>, KernelError> {
        let course = course.clone();
        self.with_session(
            store,
            profile_id,
            "读取章节目录",
            move |session, phone| {
                Box::pin(async move {
                    let query = vec![
                        ("courseid".to_string(), course.courseid.clone()),
                        ("clazzid".to_string(), course.clazzid.clone()),
                        ("vc".to_string(), "1".to_string()),
                        ("cpi".to_string(), course.cpi.clone()),
                    ];
                    let response = session
                        .call_url(Method::Get, endpoints::CHAPTER.url.to_owned(), query, None)
                        .await
                        .map_err(|err| {
                            proto_error_to_kernel(err, "读取章节目录", Some(phone), None)
                        })?;
                    Ok(parse_chapter_entries(&response.body))
                })
            },
        )
        .await
    }

    /// 拉取一个章节的完整任务卡：`num` 0..=6 全量逐页请求，按卡片唯一键去重；
    /// 连续空页/占位页/重复页都不作为结束信号，平台没有可靠的结束信号。
    /// 唯一卡超过 [`MAX_KNOWLEDGE_CARDS`] 时返回 `Conflict`，不截断；响应「章节未开放」
    /// 由解析层 fail-closed 成错误，立即停止翻页。
    pub async fn knowledge_cards(
        &self,
        store: &mut Store,
        profile_id: i64,
        course: &Course,
        knowledge_id: &str,
    ) -> Result<Vec<CardAttachment>, KernelError> {
        self.knowledge_cards_with_heartbeat(store, profile_id, course, knowledge_id, || Ok(()))
            .await
    }

    /// 同 [`Self::knowledge_cards`]，但每页请求前后调用 `heartbeat`（用于长翻页期间续租）。
    /// `heartbeat` 返回错误时立即停止翻页并把错误带回调用方，不继续请求后续页。
    pub async fn knowledge_cards_with_heartbeat<F>(
        &self,
        store: &mut Store,
        profile_id: i64,
        course: &Course,
        knowledge_id: &str,
        heartbeat: F,
    ) -> Result<Vec<CardAttachment>, KernelError>
    where
        F: FnMut() -> Result<(), KernelError> + Send + 'static,
    {
        let pages = self
            .knowledge_cards_with_pages(store, profile_id, course, knowledge_id, heartbeat)
            .await?;
        Ok(pages.into_iter().map(|(card, _)| card).collect())
    }

    /// 同 [`Self::knowledge_cards_with_heartbeat`]，但保留每张卡来自的页号 `num`，
    /// 供后续回查直接命中来源页，避免整章重扫。
    pub async fn knowledge_cards_with_pages<F>(
        &self,
        store: &mut Store,
        profile_id: i64,
        course: &Course,
        knowledge_id: &str,
        mut heartbeat: F,
    ) -> Result<Vec<(CardAttachment, u8)>, KernelError>
    where
        F: FnMut() -> Result<(), KernelError> + Send + 'static,
    {
        let course = course.clone();
        let knowledge_id = knowledge_id.to_owned();
        let referer = knowledge_cards_url(&course, &knowledge_id);
        self.with_session(
            store,
            profile_id,
            "读取任务卡",
            move |session, phone| {
                Box::pin(async move {
                    let mut cards: Vec<(CardAttachment, u8)> = Vec::new();
                    let mut seen = BTreeSet::new();
                    for num in 0..=endpoints::KNOWLEDGE_CARDS_MAX_NUM {
                        let page = fetch_knowledge_cards_page(
                            session,
                            &course,
                            &knowledge_id,
                            &referer,
                            num,
                            phone,
                            &mut heartbeat,
                        )
                        .await?;
                        for card in page {
                            if !seen.insert(card.dedupe_key()) {
                                continue;
                            }
                            if cards.len() >= MAX_KNOWLEDGE_CARDS {
                                return Err(KernelError::new(
                                    ErrorCode::Conflict,
                                    format!(
                                        "章节 {knowledge_id} 任务卡超过 {} 张上限，拒绝截断",
                                        MAX_KNOWLEDGE_CARDS
                                    ),
                                )
                                .with_details(serde_json::json!({
                                    "knowledge_id": knowledge_id,
                                    "limit": MAX_KNOWLEDGE_CARDS,
                                    "page": num,
                                })));
                            }
                            cards.push((card, num));
                        }
                        heartbeat()?;
                    }
                    Ok(cards)
                })
            },
        )
        .await
    }

    /// 只请求一个任务卡页面（无语义化续租），用于已记录来源页的定向回查。
    pub async fn knowledge_cards_page(
        &self,
        store: &mut Store,
        profile_id: i64,
        course: &Course,
        knowledge_id: &str,
        num: u8,
    ) -> Result<Vec<CardAttachment>, KernelError> {
        self.knowledge_cards_page_with_heartbeat(
            store,
            profile_id,
            course,
            knowledge_id,
            num,
            || Ok(()),
        )
        .await
    }

    /// 只请求一个任务卡页面，并在请求等待期间续租。
    pub async fn knowledge_cards_page_with_heartbeat<F>(
        &self,
        store: &mut Store,
        profile_id: i64,
        course: &Course,
        knowledge_id: &str,
        num: u8,
        mut heartbeat: F,
    ) -> Result<Vec<CardAttachment>, KernelError>
    where
        F: FnMut() -> Result<(), KernelError> + Send + 'static,
    {
        if num > endpoints::KNOWLEDGE_CARDS_MAX_NUM {
            return Err(KernelError::invalid_args(format!(
                "任务卡页号 {num} 超出上限 {}",
                endpoints::KNOWLEDGE_CARDS_MAX_NUM
            )));
        }
        let course = course.clone();
        let knowledge_id = knowledge_id.to_owned();
        let referer = knowledge_cards_url(&course, &knowledge_id);
        self.with_session(
            store,
            profile_id,
            "读取任务卡",
            move |session, phone| {
                Box::pin(async move {
                    fetch_knowledge_cards_page(
                        session,
                        &course,
                        &knowledge_id,
                        &referer,
                        num,
                        phone,
                        &mut heartbeat,
                    )
                    .await
                })
            },
        )
        .await
    }

    /// `ananas/status/{objectid}?k={fid}&flag=normal`，带任务卡 Referer。
    /// 主 host 明确不可用（404/405/连接拒绝）时改试 `mooc1-api` 备选（附 `_dc`）；
    /// 只读单次尝试，不因超时/5xx 等不确定失败重试或切主机。
    pub async fn media_status(
        &self,
        store: &mut Store,
        profile_id: i64,
        object_id: &str,
        referer: &str,
    ) -> Result<MediaStatus, KernelError> {
        let fid = store
            .profile(profile_id)?
            .ok_or_else(|| {
                KernelError::new(
                    crate::kernel::error::ErrorCode::NotFound,
                    format!("找不到 profile：{profile_id}"),
                )
            })?
            .fid;
        let object_id = object_id.to_owned();
        let referer = referer.to_owned();
        self.with_session(
            store,
            profile_id,
            "读取媒体元数据",
            move |session, phone| {
                Box::pin(async move {
                    let params = vec![
                        ("k".to_string(), fid),
                        ("flag".to_string(), "normal".to_string()),
                    ];
                    let primary_url = endpoints::media_status_url(&object_id);
                    let primary =
                        media_status_once(session, &primary_url, params.clone(), &referer).await;
                    let unavailable = match &primary {
                        Ok(response) => matches!(response.status, 404 | 405),
                        Err(ProtoError::Transport(message)) => host_unavailable_error(message),
                        Err(_) => false,
                    };
                    let response = if unavailable {
                        let alt_url = endpoints::media_status_alt_url(&object_id);
                        let mut alt_params = params;
                        alt_params.push(("_dc".to_string(), epoch_ms().to_string()));
                        media_status_once(session, &alt_url, alt_params, &referer)
                            .await
                            .map_err(|err| {
                                proto_error_to_kernel(err, "读取媒体元数据", Some(phone), None)
                            })?
                    } else {
                        primary.map_err(|err| {
                            proto_error_to_kernel(err, "读取媒体元数据", Some(phone), None)
                        })?
                    };
                    parse_media_status(&response.body).map_err(|err| {
                        proto_error_to_kernel(err, "解析媒体元数据", Some(phone), None)
                    })
                })
            },
        )
        .await
    }

    /// 发一次文档任务点完成上报（单发，不重放）。返回原始响应，状态分类留给 worker。
    pub async fn document_job(
        &self,
        store: &mut Store,
        profile_id: i64,
        request: DocumentJobRequest<'_>,
    ) -> Result<Response, KernelError> {
        let clazz_id = request.clazz_id.to_owned();
        let course_id = request.course_id.to_owned();
        let knowledge_id = request.knowledge_id.to_owned();
        let job_id = request.job_id.to_owned();
        let jtoken = request.jtoken.to_owned();
        let now_ms = request.now_ms;
        self.with_session(
            store,
            profile_id,
            "上报文档任务点",
            move |session, phone| {
                Box::pin(async move {
                    let query = vec![
                        ("jobid".to_string(), job_id),
                        ("knowledgeid".to_string(), knowledge_id),
                        ("courseid".to_string(), course_id),
                        ("clazzid".to_string(), clazz_id),
                        ("jtoken".to_string(), jtoken),
                        ("_dc".to_string(), now_ms.to_string()),
                    ];
                    let request = Request {
                        method: Method::Get,
                        url: endpoints::DOCUMENT_JOB.url.to_owned(),
                        query,
                        form: Vec::new(),
                        referer: None,
                        cookies: Vec::new(),
                    };
                    session.send_once(request).await.map_err(|err: ProtoError| {
                        proto_error_to_kernel(err, "上报文档任务点", Some(phone), None)
                    })
                })
            },
        )
        .await
    }

    /// 发一次阅读任务点完成上报（单发，不重放）。返回原始响应，状态分类留给 worker。
    pub async fn reading_job(
        &self,
        store: &mut Store,
        profile_id: i64,
        request: ReadingJobRequest<'_>,
    ) -> Result<Response, KernelError> {
        let clazz_id = request.clazz_id.to_owned();
        let course_id = request.course_id.to_owned();
        let knowledge_id = request.knowledge_id.to_owned();
        let job_id = request.job_id.to_owned();
        let jtoken = request.jtoken.to_owned();
        self.with_session(
            store,
            profile_id,
            "上报阅读任务点",
            move |session, phone| {
                Box::pin(async move {
                    let query = vec![
                        ("jobid".to_string(), job_id),
                        ("knowledgeid".to_string(), knowledge_id),
                        ("jtoken".to_string(), jtoken),
                        ("courseid".to_string(), course_id),
                        ("clazzid".to_string(), clazz_id),
                    ];
                    let request = Request {
                        method: Method::Get,
                        url: endpoints::READ_JOB.url.to_owned(),
                        query,
                        form: Vec::new(),
                        referer: None,
                        cookies: Vec::new(),
                    };
                    session.send_once(request).await.map_err(|err: ProtoError| {
                        proto_error_to_kernel(err, "上报阅读任务点", Some(phone), None)
                    })
                })
            },
        )
        .await
    }

    /// 发一次媒体进度上报（单发，不重放）。返回原始响应，状态分类留给 worker。
    pub async fn media_report(
        &self,
        store: &mut Store,
        profile_id: i64,
        report: MediaReportRequest<'_>,
    ) -> Result<Response, KernelError> {
        let uid = store
            .profile(profile_id)?
            .ok_or_else(|| {
                KernelError::new(
                    crate::kernel::error::ErrorCode::NotFound,
                    format!("找不到 profile：{profile_id}"),
                )
            })?
            .uid;
        let prefix = report.prefix;
        let cpi = report.cpi.to_owned();
        let dtoken = report.dtoken.to_owned();
        let referer = report.referer.to_owned();
        let clazz_id = report.clazz_id.to_owned();
        let course_id = report.course_id.to_owned();
        let job_id = report.job_id.to_owned();
        let object_id = report.object_id.to_owned();
        let other_info = report.other_info.to_owned();
        let playing_secs = report.playing_secs;
        let duration_secs = report.duration_secs;
        let isdrag = report.isdrag;
        let dtype = report.dtype.to_owned();
        let rt = report.rt.map(str::to_owned);
        let att_duration = report.att_duration.map(str::to_owned);
        let att_duration_enc = report.att_duration_enc.map(str::to_owned);
        let video_face_capture_enc = report.video_face_capture_enc.map(str::to_owned);
        let now_ms = report.now_ms;
        self.with_session(
            store,
            profile_id,
            "上报媒体进度",
            move |session, phone| {
                Box::pin(async move {
                    let report = Report {
                        clazz_id: &clazz_id,
                        course_id: &course_id,
                        job_id: &job_id,
                        object_id: &object_id,
                        user_id: &uid,
                        playing_secs,
                        duration_secs,
                        isdrag,
                        other_info: &other_info,
                    };
                    let request = Request {
                        method: Method::Get,
                        url: prefix.url(&cpi, &dtoken),
                        query: report.params_with_options(
                            now_ms,
                            &ReportOptions {
                                dtype: &dtype,
                                rt: rt.as_deref(),
                                att_duration: att_duration.as_deref(),
                                att_duration_enc: att_duration_enc.as_deref(),
                                video_face_capture_enc: video_face_capture_enc.as_deref(),
                            },
                        ),
                        form: Vec::new(),
                        referer: Some(referer),
                        cookies: Vec::new(),
                    };
                    session.send_once(request).await.map_err(|err: ProtoError| {
                        proto_error_to_kernel(err, "上报媒体进度", Some(phone), None)
                    })
                })
            },
        )
        .await
    }
}
