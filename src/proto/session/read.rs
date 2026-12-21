//! 读侧会话方法：课表、课程页签名、作业、章节、通知、考试、资料、云盘、下载。
//!
//! 每个方法只做两件事：拼参数、把正文交给对应 parser。重试与 9010 判定全部在
//! `Session::call` 的策略里，这里不重复；唯一的例外是课程页的课程级 4 秒间隔，
//! 它属于「什么时候发」而不是「发出去之后怎么办」。
//!
//! 课程页缓存挂在 `Session` 上，所以一个进程里同一门课只打一次 `stucoursemiddle`
//! （`hw list` 一部课一次列表 + 一次详情也只用一次签名）。

use std::path::Path;
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use super::cache::CourseKey;
use super::download::{self, Download};
use super::params;
use super::Session;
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

/// 全学期课表最多扫到第几周。服务端 `maxWeek` 正常是 16-20，30 是防御一个离谱的值。
pub const TERM_MAX_WEEKS: u32 = 30;
/// 连续这么多周没课就认为学期结束，不再继续取（`client.py` 的 `fetch_schedule_full` 同口径）。
pub const TERM_EMPTY_RUN: u32 = 4;

/// 通知最多翻 5 页：再多也不是「最近通知」，而且每页都是一次 POST。
pub const NOTICE_MAX_PAGES: usize = 5;

/// 资料下载入口不带 Referer 会 403 的是 CDN 那一段，不是入口本身；入口只回 302。
const CDN_REFERER: &str = "https://pan-yz.chaoxing.com/";

/// 课程中间页的来源页（旧读侧 `session.py::course_page` 同值）。
const COURSE_PAGE_REFERER: &str = "https://mooc1.chaoxing.com/visit/interaction";

/// 云盘首页的会话常量。`encstr` 每次进页面都变，`rootdir` 是根目录 id。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PanIndex {
    pub enc: String,
    pub root: String,
    pub puid: String,
}

/// 通知查询条件。关掉过滤就是「最近 N 条」，与旧命令面一致。
#[derive(Clone, Debug, Default)]
pub struct NoticeQuery {
    pub limit: usize,
    pub unread_only: bool,
    pub keyword: Option<String>,
}

impl<T: Transport> Session<T> {
    /// 某一周的课表。`week` 为空时由服务端回「当前周」。
    pub async fn schedule(&mut self, week: Option<u32>) -> Result<Schedule, ProtoError> {
        let params = match week {
            Some(week) => params(&[("week", &week.to_string())]),
            None => params(&[]),
        };
        let response = self.call(&SCHEDULE, params).await?;
        parse::schedule::parse_schedule(&response.body)
    }

    /// 全学期课表：逐周拉并合并周次。单周响应不带「这课上到第几周」，而 `ics` 要按周
    /// 展开，所以只能逐周取。代价是这条命令是全读侧唯一一条 >10 次请求的——旧实现靠
    /// 存盘缓存省掉它，我们没有课表缓存表（D3）。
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

    /// 课程页的三个签名。命中缓存不再请求；未命中时若距上次请求本门课不足 4 秒，
    /// 先睡够再打——`stucoursemiddle` 连打是 9010 的典型触发方式。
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
                params(&[
                    ("courseid", &course.courseid),
                    ("clazzid", &course.clazzid),
                    ("cpi", &course.cpi),
                    ("ismooc2", "1"),
                    ("v", "2"),
                ]),
                Some(COURSE_PAGE_REFERER.to_owned()),
            )
            .await?;
        let keys = parse::course_page::parse_course_page(&response.body)?;
        self.course_pages
            .remember(key, keys.clone(), Instant::now());
        Ok(keys)
    }

    /// 一门课的作业列表。签名缺失是业务结论（这门课没开作业），按漂移报出来：
    /// 空列表会让用户以为作业交了，实际是签名没拿到。
    pub async fn homework_list(&mut self, course: &Course) -> Result<HomeworkList, ProtoError> {
        let keys = self.course_page(course).await?;
        if keys.work_enc.is_empty() {
            return Err(ProtoError::drift(
                COURSE_PAGE.id,
                "课程页没有 workEnc（这门课可能未开放作业功能）",
            ));
        }
        let stamp = now_millis();
        let response = self
            .call(
                &WORK_LIST,
                params(&[
                    ("courseId", &course.courseid),
                    ("classId", &course.clazzid),
                    ("cpi", &course.cpi),
                    ("ut", "s"),
                    ("openc", &keys.openc),
                    ("enc", &keys.work_enc),
                    ("t", &stamp),
                    ("stuenc", &keys.page_enc),
                    ("isdisplaytable", "2"),
                ]),
            )
            .await?;
        let mut list = parse::homework_list::parse_homework_list(&response.body)?;
        // 页码只对本次会话有意义：详情页地址里没带课程上下文时，用当前课补上。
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

    /// 作业详情页的标量（题量/满分/时间窗/得分）。地址来自列表项的 `data` 属性。
    /// 真实链接是 `work/task`，服务端 302 到作答页或已交查看页，要跟完再解析。
    pub async fn homework_meta(&mut self, url: &str) -> Result<HomeworkMeta, ProtoError> {
        let response = self.get_url_following(url.to_owned(), None).await?;
        parse::hw_meta::parse_homework_meta(&response.body)
    }

    /// 已批阅作业的结果页。未批阅、待批阅或只读查看页没有批阅标记，按 `Ok(None)` 返回；
    /// 有题目块或得分却解析失败时照常报漂移。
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
                params(&[
                    ("courseid", &course.courseid),
                    ("clazzid", &course.clazzid),
                    ("cpi", &course.cpi),
                    ("enc", &keys.page_enc),
                    ("openc", &keys.openc),
                    ("fromMiddle", "1"),
                    ("ut", "s"),
                    ("t", &stamp),
                ]),
            )
            .await?;
        parse::chapters::parse_chapters(&response.body)
    }

    /// 通知列表。关键词在客户端过滤：服务端的 `kw` 字段实测无效
    /// （`xuexitong_mcp/client.py:1042-1048` 的注释与实现都这么写）。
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
                if let Some(keyword) = &query.keyword {
                    if !notice.title.contains(keyword) && !notice.content.contains(keyword) {
                        continue;
                    }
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

    /// 课程资料区。`folder` 是下钻的子文件夹（用它的 `data_id` 与 `enc`）。
    pub async fn materials(
        &mut self,
        course: &Course,
        folder: Option<&Material>,
    ) -> Result<Vec<Material>, ProtoError> {
        let mut query = params(&[
            ("courseid", &course.courseid),
            ("clazzid", &course.clazzid),
            ("cpi", &course.cpi),
            ("ut", "s"),
        ]);
        if let Some(folder) = folder {
            query.push(("dataId".to_owned(), folder.data_id.to_string()));
            query.push(("enc".to_owned(), folder.enc.clone()));
        }
        let response = self.call(&DATALIST, query).await?;
        parse::materials::parse_materials(&response.body)
    }

    /// 云盘首页的三个会话常量。每次列目录都要先取它：`encstr` 变了旧值就失效。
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

    /// 云盘目录列表。`folder` 为空表示根目录（用首页下发的 `rootdir`）。
    pub async fn pan_list(&mut self, folder: Option<&str>) -> Result<PanListing, ProtoError> {
        let index = self.pan_index().await?;
        let parent = folder.unwrap_or(&index.root).to_owned();
        let response = self
            .call_url(
                Method::Get,
                PAN_LIST.url.to_owned(),
                params(&[
                    ("puid", &index.puid),
                    ("shareid", "0"),
                    ("parentId", &parent),
                    ("page", "1"),
                    ("size", "100"),
                    ("enc", &index.enc),
                    ("filterType", ""),
                    ("orderField", ""),
                    ("orderType", ""),
                ]),
                Some(PAN_INDEX.url.to_owned()),
            )
            .await?;
        parse::pan::parse_pan_listing(&response.body, folder)
    }

    /// 资料下载：入口只回 302，正文在 CDN；CDN 缺 `Referer` 会 403。
    ///
    /// 正文逐块写进 `path`：下载的文件就是这个路径，峰值内存只有一块 chunk。
    /// 建目录、选名字、处理重名都是调用方的事，proto 只往里写。
    pub async fn download_material(
        &mut self,
        course: &Course,
        data_id: i64,
        path: &Path,
    ) -> Result<Download, ProtoError> {
        let response = self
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
            .await?;
        let Some(location) = response.location.clone() else {
            return Err(ProtoError::Transport(format!(
                "下载入口没有 302 到 CDN（HTTP {}）",
                response.status
            )));
        };
        if location.to_ascii_lowercase().contains("antispider") {
            return Err(ProtoError::Captcha {
                endpoint: DOWNLOAD.id.to_owned(),
            });
        }
        let mut fetched = self
            .transport()
            .fetch_binary(BinaryRequest {
                url: location.clone(),
                referer: Some(CDN_REFERER.to_owned()),
                // CDN 与下载入口共享同一个会话，cookie 从 jar 取（旧读侧同 Session）。
                cookies: self.jar.pairs(),
                path: path.to_path_buf(),
                max_bytes: None,
            })
            .await?;
        // 202 = CDN 还在准备文件，隔 1.5s 再取一次（旧读侧同策略）。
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
            return Err(ProtoError::Transport(format!(
                "CDN 下载失败（HTTP {}，{} 字节）",
                fetched.status, fetched.bytes
            )));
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

/// `const name = "……"` 里的值。云盘首页把签名写在脚本常量里，没有 DOM 可依。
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
