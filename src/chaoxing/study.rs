//! 学习任务平台调用：知识点卡片、文档任务与章节上报。

use std::collections::BTreeSet;
use std::future::Future;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use super::require_profile;
use crate::chaoxing::platform::{Platform, proto_error_to_kernel};
use crate::kernel::error::{ErrorCode, KernelError};
use crate::kernel::store::Store;
use crate::proto::endpoints::{self, MediaLogPrefix};
use crate::proto::error::ProtoError;
use crate::proto::media::{MediaStatus, Report, ReportOptions, parse_media_status};
use crate::proto::model::{CardAttachment, ChapterEntry, Course};
use crate::proto::parse::cards::parse_knowledge_cards;
use crate::proto::parse::chapters::parse_chapter_entries;
use crate::proto::transport::{
    Method, Request, Response, Transport, is_antispider_response, is_login_location, is_login_page,
};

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

pub const MAX_KNOWLEDGE_CARDS: usize = 256;

const PAGE_HEARTBEAT_INTERVAL: Duration = Duration::from_secs(5);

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

pub fn knowledge_cards_url(course: &Course, knowledge_id: &str) -> String {
    knowledge_cards_url_page(course, knowledge_id, 0)
}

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

pub struct DocumentJobRequest<'a> {
    pub clazz_id: &'a str,
    pub course_id: &'a str,
    pub knowledge_id: &'a str,
    pub job_id: &'a str,
    pub jtoken: &'a str,
    pub now_ms: u128,
}

pub struct ReadingJobRequest<'a> {
    pub clazz_id: &'a str,
    pub course_id: &'a str,
    pub knowledge_id: &'a str,
    pub job_id: &'a str,
    pub jtoken: &'a str,
}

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
    pub rt: Option<&'a str>,
    pub att_duration: Option<&'a str>,
    pub att_duration_enc: Option<&'a str>,
    pub video_face_capture_enc: Option<&'a str>,
    pub now_ms: u128,
}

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
    let query = pairs! {
        "clazzid" => &course.clazzid, "courseid" => &course.courseid, "knowledgeid" => knowledge_id,
        "num" => num, "ut" => "s", "cpi" => &course.cpi, "v" => endpoints::KNOWLEDGE_CARDS_VERSION,
        "mooc2" => "1",
    };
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
                    let query = pairs! {
                        "courseid" => &course.courseid, "clazzid" => &course.clazzid,
                        "vc" => "1", "cpi" => &course.cpi,
                    };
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

    pub async fn media_status(
        &self,
        store: &mut Store,
        profile_id: i64,
        object_id: &str,
        referer: &str,
    ) -> Result<MediaStatus, KernelError> {
        let fid = require_profile(store, profile_id)?.fid;
        let object_id = object_id.to_owned();
        let referer = referer.to_owned();
        self.with_session(
            store,
            profile_id,
            "读取媒体元数据",
            move |session, phone| {
                Box::pin(async move {
                    let params = pairs! { "k" => fid, "flag" => "normal" };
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
                    let query = pairs! {
                        "jobid" => job_id, "knowledgeid" => knowledge_id, "courseid" => course_id,
                        "clazzid" => clazz_id, "jtoken" => jtoken, "_dc" => now_ms,
                    };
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
                    let query = pairs! {
                        "jobid" => job_id, "knowledgeid" => knowledge_id, "jtoken" => jtoken,
                        "courseid" => course_id, "clazzid" => clazz_id,
                    };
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

    pub async fn media_report(
        &self,
        store: &mut Store,
        profile_id: i64,
        report: MediaReportRequest<'_>,
    ) -> Result<Response, KernelError> {
        let uid = require_profile(store, profile_id)?.uid;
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
