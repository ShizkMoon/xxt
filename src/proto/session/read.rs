//! 读侧会话方法：课表、课程页签名、作业、章节、通知、考试、资料、云盘、下载。
//!
//! 每个方法只做两件事：拼参数、把正文交给对应 parser。重试与 9010 判定全部在
//! `Session::call` 的策略里，这里不重复；唯一的例外是课程页的课程级 4 秒间隔，
//! 它属于「什么时候发」而不是「发出去之后怎么办」。
//!
//! 课程页缓存挂在 `Session` 上，所以一个进程里同一门课只打一次 `stucoursemiddle`
//! （`hw list` 一部课一次列表 + 一次详情也只用一次签名）。

use super::Session;
use super::cache::CourseKey;
use super::download::{self, Download};
use super::params;
use crate::proto::endpoints::{
    CHAPTER, COURSE_PAGE, DATALIST, DOWNLOAD, EXAM_LIST, NOTICE_LIST, PAN_INDEX, PAN_LIST,
    SCHEDULE, WORK_LIST,
};
use crate::proto::error::ProtoError;
use crate::proto::model::{
    ChapterTree, Course, CoursePageKeys, ExamRow, HomeworkList, HomeworkMeta, HwResultPage,
    Material, Notice, PanListing, Schedule,
};
use crate::proto::parse;
use crate::proto::transport::{BinaryRequest, Method, Transport};
use std::path::Path;
use std::time::{Instant, SystemTime, UNIX_EPOCH};
pub const TERM_MAX_WEEKS: u32 = 30;
pub const TERM_EMPTY_RUN: u32 = 4;
pub const NOTICE_MAX_PAGES: usize = 5;
const CDN_REFERER: &str = "https://pan-yz.chaoxing.com/";
const COURSE_PAGE_REFERER: &str = "https://mooc1.chaoxing.com/visit/interaction";
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PanIndex {
    pub enc: String,
    pub root: String,
    pub puid: String,
}
#[derive(Clone, Debug, Default)]
pub struct NoticeQuery {
    pub limit: usize,
    pub unread_only: bool,
    pub keyword: Option<String>,
}
impl<T: Transport> Session<T> {
    pub async fn schedule(&mut self, week: Option<u32>) -> Result<Schedule, ProtoError> {
        let params = match week {
            Some(week) => form! { "week", &week.to_string() },
            None => form! {},
        };
        let response = self.call(&SCHEDULE, params).await?;
        parse::schedule::parse_schedule(&response.body)
    }
    pub async fn schedule_term(&mut self) -> Result<Schedule, ProtoError> {
        let mut schedule = self.schedule(None).await?;
        let max = schedule
            .curriculum
            .max_week
            .unwrap_or(0)
            .min(TERM_MAX_WEEKS);
        if max == 0 {
            return Ok(schedule);
        }
        let mut empty_run = 0u32;
        for week in 1..=max {
            let page = self.schedule(Some(week)).await?;
            if page.lessons.is_empty() {
                empty_run += 1;
                if empty_run >= TERM_EMPTY_RUN {
                    break;
                }
            } else {
                empty_run = 0;
            }
            schedule.absorb_week(week, page.lessons);
        }
        Ok(schedule)
    }
    pub async fn course_page(&mut self, course: &Course) -> Result<CoursePageKeys, ProtoError> {
        let key = CourseKey::of(course);
        if let Some(keys) = self.course_pages.get(&key) {
            return Ok(keys.clone());
        }
        let wait = self.course_pages.wait(&key, Instant::now());
        if !wait.is_zero() {
            tokio::time::sleep(wait).await;
        }
        let response = self
            .get_following(
                &COURSE_PAGE,
                form! { "courseid", &course.courseid, "clazzid", &course.clazzid, "cpi", &course.cpi, "ismooc2", "1", "v", "2" },
                Some(COURSE_PAGE_REFERER.to_owned()),
            )
            .await?;
        let keys = parse::course_page::parse_course_page(&response.body)?;
        self.course_pages
            .remember(key, keys.clone(), Instant::now());
        Ok(keys)
    }
    pub async fn homework_list(&mut self, course: &Course) -> Result<HomeworkList, ProtoError> {
        let keys = self.course_page(course).await?;
        if keys.work_enc.is_empty() {
            fail! { ProtoError::drift(COURSE_PAGE.id, "课程页没有 workEnc（这门课可能未开放作业功能）",) };
        }
        let stamp = now_millis();
        let response = self
            .call(
                &WORK_LIST,
                form! { "courseId", &course.courseid, "classId", &course.clazzid, "cpi", &course.cpi, "ut", "s", "openc", &keys.openc, "enc", &keys.work_enc, "t", &stamp, "stuenc", &keys.page_enc, "isdisplaytable", "2" },
            )
            .await?;
        let mut list = parse::homework_list::parse_homework_list(&response.body)?;
        for item in &mut list.items {
            if item.course_id.is_empty() {
                item.course_id = course.courseid.clone();
            }
            if item.class_id.is_empty() {
                item.class_id = course.clazzid.clone();
            }
        }
        Ok(list)
    }
    pub async fn homework_meta(&mut self, url: &str) -> Result<HomeworkMeta, ProtoError> {
        let response = self.get_url_following(url.to_owned(), None).await?;
        parse::hw_meta::parse_homework_meta(&response.body)
    }
    pub async fn homework_result(&mut self, url: &str) -> Result<Option<HwResultPage>, ProtoError> {
        let response = self.get_url_following(url.to_owned(), None).await?;
        // 302 到作答页时不能把作答页题干当成结果页：没有交卷结果就不报成功。
        if response.body.contains("submitForm") {
            return Ok(None);
        }
        match parse::hw_result::parse_hw_result(&response.body) {
            Ok(page) => Ok(page),
            Err(err) => {
                if response.body.contains("questionLi") {
                    return Err(err);
                }
                match parse::hw_meta::parse_homework_meta(&response.body) {
                    Ok(meta) if meta.score.is_none() => Ok(None),
                    _ => Err(err),
                }
            }
        }
    }
    pub async fn chapters(&mut self, course: &Course) -> Result<ChapterTree, ProtoError> {
        let keys = self.course_page(course).await?;
        let stamp = now_millis();
        let response = self
            .call(
                &CHAPTER,
                form! { "courseid", &course.courseid, "clazzid", &course.clazzid, "cpi", &course.cpi, "enc", &keys.page_enc, "openc", &keys.openc, "fromMiddle", "1", "ut", "s", "t", &stamp },
            )
            .await?;
        parse::chapters::parse_chapters(&response.body)
    }
    pub async fn notices(&mut self, query: &NoticeQuery) -> Result<Vec<Notice>, ProtoError> {
        let mut out: Vec<Notice> = Vec::new();
        let mut last_id = String::new();
        for _ in 0..NOTICE_MAX_PAGES {
            let response = self
                .call(
                    &NOTICE_LIST,
                    vec![
                        ("type".to_owned(), "0".to_owned()),
                        ("notice_type".to_owned(), "0".to_owned()),
                        ("lastValue".to_owned(), last_id.clone()),
                        ("sort".to_owned(), "0".to_owned()),
                        ("folderUUID".to_owned(), String::new()),
                        ("kw".to_owned(), String::new()),
                        ("startTime".to_owned(), String::new()),
                        ("endTime".to_owned(), String::new()),
                        ("gKw".to_owned(), String::new()),
                        ("gName".to_owned(), String::new()),
                        ("year".to_owned(), String::new()),
                        ("tag".to_owned(), String::new()),
                        ("fidsCode".to_owned(), String::new()),
                        ("filterSenderPuids".to_owned(), String::new()),
                        ("filterTags".to_owned(), String::new()),
                    ],
                )
                .await?;
            let page = parse::notice::parse_notice_page(&response.body)?;
            if page.notices.is_empty() {
                break;
            }
            last_id = page.last_id;
            for notice in page.notices {
                if query.unread_only && !notice.unread {
                    continue;
                }
                if let Some(keyword) = &query.keyword
                    && !notice.title.contains(keyword)
                    && !notice.content.contains(keyword)
                {
                    continue;
                }
                out.push(notice);
                if out.len() >= query.limit {
                    return Ok(out);
                }
            }
            if page.last_page || last_id.is_empty() {
                break;
            }
        }
        Ok(out)
    }
    pub async fn exams(&mut self) -> Result<Vec<ExamRow>, ProtoError> {
        let response = self.call(&EXAM_LIST, Vec::new()).await?;
        parse::exam_list::parse_exam_list(&response.body)
    }
    pub async fn materials(
        &mut self,
        course: &Course,
        folder: Option<&Material>,
    ) -> Result<Vec<Material>, ProtoError> {
        let mut query = form! { "courseid", &course.courseid, "clazzid", &course.clazzid, "cpi", &course.cpi, "ut", "s" };
        if let Some(folder) = folder {
            query.push(("dataId".to_owned(), folder.data_id.to_string()));
            query.push(("enc".to_owned(), folder.enc.clone()));
        }
        let response = self.call(&DATALIST, query).await?;
        parse::materials::parse_materials(&response.body)
    }
    pub async fn pan_index(&mut self) -> Result<PanIndex, ProtoError> {
        let response = self.call(&PAN_INDEX, Vec::new()).await?;
        let enc = js_const(&response.body, "encstr")
            .ok_or_else(|| ProtoError::drift(PAN_INDEX.id, "没有 const encstr"))?;
        let root = js_const(&response.body, "rootdir")
            .ok_or_else(|| ProtoError::drift(PAN_INDEX.id, "没有 const rootdir"))?;
        Ok(PanIndex {
            enc,
            root,
            puid: js_const(&response.body, "currentPuid").unwrap_or_default(),
        })
    }
    pub async fn pan_list(&mut self, folder: Option<&str>) -> Result<PanListing, ProtoError> {
        let index = self.pan_index().await?;
        let parent = folder.unwrap_or(&index.root).to_owned();
        let response = self
            .call_url(
                Method::Get,
                PAN_LIST.url.to_owned(),
                form! { "puid", &index.puid, "shareid", "0", "parentId", &parent, "page", "1", "size", "100", "enc", &index.enc, "filterType", "", "orderField", "", "orderType", "" },
                Some(PAN_INDEX.url.to_owned()),
            )
            .await?;
        parse::pan::parse_pan_listing(&response.body, folder)
    }
    pub async fn download_material(
        &mut self,
        course: &Course,
        data_id: i64,
        path: &Path,
    ) -> Result<Download, ProtoError> {
        let response = self
            .call(
                &DOWNLOAD,
                form! { "dataId", &data_id.to_string(), "classId", &course.clazzid, "cpi", &course.cpi, "courseId", &course.courseid, "ut", "s" },
            )
            .await?;
        let Some(location) = response.location.clone() else {
            fail! { ProtoError::Transport(format! ("下载入口没有 302 到 CDN（HTTP {}）", response.status),) };
        };
        if location.to_ascii_lowercase().contains("antispider") {
            fail! { ProtoError::Captcha {endpoint: DOWNLOAD.id.to_owned(),} };
        }
        let mut fetched = self
            .transport()
            .fetch_binary(BinaryRequest {
                url: location.clone(),
                referer: Some(CDN_REFERER.to_owned()),
                cookies: self.jar.pairs(),
                path: path.to_path_buf(),
                max_bytes: None,
            })
            .await?;
        if fetched.status == 202 {
            tokio::time::sleep(std::time::Duration::from_millis(1500)).await;
            fetched = self
                .transport()
                .fetch_binary(BinaryRequest {
                    url: location,
                    referer: Some(CDN_REFERER.to_owned()),
                    cookies: self.jar.pairs(),
                    path: path.to_path_buf(),
                    max_bytes: None,
                })
                .await?;
        }
        if fetched.status >= 400 || fetched.bytes == 0 {
            fail! { ProtoError::Transport(format! ("CDN 下载失败（HTTP {}，{} 字节）", fetched.status, fetched.bytes),) };
        }
        Ok(Download {
            filename: fetched
                .content_disposition
                .as_deref()
                .and_then(download::filename_from_disposition),
            bytes: fetched.bytes,
        })
    }
}
fn js_const(html: &str, name: &str) -> Option<String> {
    let needle = format!("const {name} = \"");
    let start = html.find(&needle)? + needle.len();
    let value = html[start..].split('"').next()?;
    (!value.is_empty()).then(|| value.to_owned())
}
fn now_millis() -> String {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis().to_string())
        .unwrap_or_else(|_| "0".to_owned())
}
