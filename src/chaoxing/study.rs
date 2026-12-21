//! `Platform` 的 study 侧出网方法：章节目录 → 任务卡 → 媒体元数据 → 进度上报。
//!
//! 全部走 `Platform::with_session`（Gate Permit 在 `GateTransport` 里取），packs 拿不到
//! 裸 HTTP 客户端。请求形状只复用已取证链：
//! - 章节目录 `mooc2-ans/mycourse/studentcourse?courseid&clazzid&vc=1&cpi`（探针同口径）；
//! - 任务卡 `mooc-ans/knowledge/cards?clazzid&courseid&knowledgeid&num=0&ut=s&cpi&v=20160407-3&mooc2=1`；
//! - 媒体元数据 `ananas/status/{objectid}?k={fid}&flag=normal`，必须带任务卡 Referer；
//! - 进度上报 `multimedia/log/a/{cpi}/{dtoken}` 单发不重放（`send_once`）；
//! - 文档/阅读任务点完成上报 `ananas/job/document`、`ananas/job/readv2` 单发不重放。

use crate::chaoxing::platform::{proto_error_to_kernel, Platform};
use crate::kernel::error::KernelError;
use crate::kernel::store::Store;
use crate::proto::endpoints::{self, MediaLogPrefix};
use crate::proto::error::ProtoError;
use crate::proto::media::{parse_media_status, MediaStatus, Report};
use crate::proto::model::{CardAttachment, Course};
use crate::proto::parse::cards::parse_knowledge_cards;
use crate::proto::parse::chapters::parse_knowledge_ids;
use crate::proto::transport::{Method, Request, Response};

/// 任务卡地址（同时作为 `ananas/status` 的 Referer）。参数顺序照探针已取证调用。
pub fn knowledge_cards_url(course: &Course, knowledge_id: &str) -> String {
    format!(
        "{}?clazzid={}&courseid={}&knowledgeid={}&num=0&ut=s&cpi={}&v=20160407-3&mooc2=1",
        endpoints::KNOWLEDGE_CARDS.url,
        course.clazzid,
        course.courseid,
        knowledge_id,
        course.cpi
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
    /// `_t` 毫秒时间戳，由调用方从时钟传入（测试可注入）。
    pub now_ms: u128,
}

impl Platform {
    /// 章节目录页里的全部 `knowledgeid`（按页面顺序去重）。
    pub async fn chapter_knowledge_ids(
        &self,
        store: &mut Store,
        profile_id: i64,
        course: &Course,
    ) -> Result<Vec<String>, KernelError> {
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
                    Ok(parse_knowledge_ids(&response.body))
                })
            },
        )
        .await
    }

    /// 拉一页任务卡并解析 `mArg.attachments[]`。
    pub async fn knowledge_cards(
        &self,
        store: &mut Store,
        profile_id: i64,
        course: &Course,
        knowledge_id: &str,
    ) -> Result<Vec<CardAttachment>, KernelError> {
        let course = course.clone();
        let knowledge_id = knowledge_id.to_owned();
        let referer = knowledge_cards_url(&course, &knowledge_id);
        self.with_session(
            store,
            profile_id,
            "读取任务卡",
            move |session, phone| {
                Box::pin(async move {
                    let query = vec![
                        ("clazzid".to_string(), course.clazzid.clone()),
                        ("courseid".to_string(), course.courseid.clone()),
                        ("knowledgeid".to_string(), knowledge_id.clone()),
                        ("num".to_string(), "0".to_string()),
                        ("ut".to_string(), "s".to_string()),
                        ("cpi".to_string(), course.cpi.clone()),
                        ("v".to_string(), "20160407-3".to_string()),
                        ("mooc2".to_string(), "1".to_string()),
                    ];
                    let response = session
                        .call_url(
                            Method::Get,
                            endpoints::KNOWLEDGE_CARDS.url.to_owned(),
                            query,
                            Some(referer),
                        )
                        .await
                        .map_err(|err| {
                            proto_error_to_kernel(err, "读取任务卡", Some(phone), None)
                        })?;
                    parse_knowledge_cards(&response.body)
                        .map_err(|err| proto_error_to_kernel(err, "解析任务卡", Some(phone), None))
                })
            },
        )
        .await
    }

    /// `ananas/status/{objectid}?k={fid}&flag=normal`，带任务卡 Referer。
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
                    let response = session
                        .call_url(
                            Method::Get,
                            endpoints::media_status_url(&object_id),
                            vec![
                                ("k".to_string(), fid.clone()),
                                ("flag".to_string(), "normal".to_string()),
                            ],
                            Some(referer),
                        )
                        .await
                        .map_err(|err| {
                            proto_error_to_kernel(err, "读取媒体元数据", Some(phone), None)
                        })?;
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
                        query: report.params_with_dtype(now_ms, &dtype),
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
