//! 读侧用例（D12 读组 15 条）：课程进度、章节任务点、作业、通知、课表三视图、
//! 日历导出、资料与下载、云盘、考试安排。
//!
//! 每个用例形状一致：带库内 cookie 开会话 → 探一次登录态 → 干活 → 把轮换后
//! 的 cookie 写回。`Read` 只为省掉这四步的重复，不持有任何跨命令状态。
//!
//! 服务端是真源（D3）：这里不缓存课程/章节/作业/资料，每次命令现场拉。
//! 唯一被缓存的是课程页签名，且缓存在 proto 的 `Session` 里（进程内），
//! 因为 `workEnc`/`openc`/`enc` 对同一门课稳定、重复取只会多撞一次 9010。
//!
//! 两个口径按旧实现（`xuexitong_mcp/cli.py`）照抄，不自行发明：
//! - `courses --json` 的 `active` = 本周课表里有没有这门课（`cli.py:288-293`）；
//!   旧实现读学期缓存，这里没有缓存表，用服务端当前周，定义因此在报告里写明。
//! - 截止看板只对「未交」的作业取详情页要截止时间（`client.py:858-940`）。

use std::collections::{BTreeSet, HashSet};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use crate::proto::error::ProtoError;
use crate::proto::model::{
    Date, DateTime, ExamRow, Material, Notice, PanListing, Progress, Schedule,
};
use crate::proto::session::download::sanitize_filename;
use crate::proto::session::{NoticeQuery, Profile, Session};
use anyhow::{anyhow, bail, Context, Result};
use serde::Serialize;

use crate::app::{account, App, TransportChoice};

/// 资料递归搜索的命中上限（`client.py:682-715`）。
const MATERIAL_HITS_CAP: usize = 50;
/// 资料递归默认下钻层数，与 `client.py` 的默认值一致（1 = 只看第一层）。
pub const MATERIAL_DEFAULT_DEPTH: u32 = 2;
/// 下载时按关键词定位文件用的层数（`cli.py:989`）。
const DOWNLOAD_FIND_DEPTH: u32 = 4;
/// 截止看板的未来窗口（`client.py:858`，horizon_days 默认 90）。
const DEADLINE_HORIZON_DAYS: i64 = 90;

pub struct Read<'a> {
    app: &'a App,
    phone: String,
    profile: Profile,
    session: Session<TransportChoice>,
}

impl<'a> Read<'a> {
    async fn open(app: &'a App) -> Result<Self> {
        let (phone, mut session) = account::open_session(app)?;
        let profile = account::expect_logged_in(&mut session).await?;
        Ok(Self {
            app,
            phone,
            profile,
            session,
        })
    }

    /// 请求过程中服务端会轮换 cookie，与 `whoami` 一样写回，下一次命令才不用重新登录。
    fn finish(&self) -> Result<()> {
        account::persist_session(self.app, &self.phone, &self.profile, &self.session)
    }

    async fn courses(&mut self) -> Result<Vec<crate::proto::model::Course>> {
        let fid = self.profile.fid.clone();
        Ok(self.session.courses(&fid).await?)
    }

    /// 本周有课的课程名。`courses --json` 的 `active` 判据。
    async fn active_names(&mut self) -> Result<BTreeSet<String>> {
        let schedule = self.session.schedule(None).await?;
        Ok(schedule
            .active_names()
            .into_iter()
            .map(str::to_owned)
            .collect())
    }
}

// ---------------------------------------------------------------- courses

/// `courses --json` 的一行。键集与旧 `xxt courses --json` 一致（`cli.py:288-293`）。
#[derive(Debug, Clone, Serialize)]
pub struct CourseRow {
    pub name: String,
    pub teacher: String,
    pub courseid: String,
    pub clazzid: String,
    pub active: bool,
}

pub async fn courses(app: &App) -> Result<Vec<CourseRow>> {
    let mut read = Read::open(app).await?;
    let active = read.active_names().await?;
    let rows: Vec<CourseRow> = read
        .courses()
        .await?
        .into_iter()
        .map(|course| {
            let active = active.contains(course.name.trim());
            CourseRow {
                name: course.name,
                teacher: course.teacher,
                courseid: course.courseid,
                clazzid: course.clazzid,
                active,
            }
        })
        .collect();
    read.finish()?;
    Ok(rows)
}

// ---------------------------------------------------------------- progress

/// `progress --json` 的一行（`cli.py:804-838`）。
#[derive(Debug, Clone, Serialize)]
pub struct ProgressRow {
    pub course: String,
    pub done: u32,
    pub total: u32,
    pub left: u32,
}

pub struct ProgressView {
    pub rows: Vec<ProgressRow>,
    /// 章节页拉取失败的课名。静默丢掉等于假阴性：用户会以为这门课没有任务点。
    pub failed: Vec<String>,
}

/// 任务点进度。只列还有未完成任务的课，按「还差几个」降序。
pub async fn progress(app: &App, all_courses: bool) -> Result<ProgressView> {
    let mut read = Read::open(app).await?;
    let filter = if all_courses {
        None
    } else {
        Some(read.active_names().await?)
    };
    let mut rows: Vec<(String, Progress)> = Vec::new();
    let mut failed = Vec::new();
    let mut attempted = 0usize;
    for course in read.courses().await? {
        if let Some(names) = &filter {
            if !names.is_empty() && !matches_any(&course.name, names) {
                continue;
            }
        }
        attempted += 1;
        match read.session.chapters(&course).await {
            Ok(tree) => {
                if let Some(progress) = tree.progress {
                    rows.push((course.name, progress));
                }
            }
            Err(error) if fatal_for_account(&error) => {
                read.finish()?;
                return Err(error.into());
            }
            Err(_) => failed.push(course.name),
        }
    }
    read.finish()?;
    // 一门也没拉到就不能交一张空表：下面只留 `total > done` 的课，全失败时那张表也是空的，
    // 用户会看到「任务点全部完成」并且退出码 0（与 `hw_list` 的全失败口径对齐）。
    if attempted > 0 && failed.len() == attempted {
        bail!("所有课程的任务点查询都失败：{}", failed.join("、"));
    }

    // 同一门课的两个班取 total 大的那个：10/10 已完成的班不该压掉 3/20 还差 17 个的班。
    let mut best: Vec<(String, Progress)> = Vec::new();
    for (name, progress) in rows {
        match best.iter_mut().find(|(known, _)| *known == name) {
            Some((_, known)) => {
                if (progress.total, progress.done) > (known.total, known.done) {
                    *known = progress;
                }
            }
            None => best.push((name, progress)),
        }
    }
    let mut out: Vec<ProgressRow> = best
        .into_iter()
        .filter(|(_, progress)| progress.total > progress.done)
        .map(|(course, progress)| ProgressRow {
            course,
            done: progress.done,
            total: progress.total,
            left: progress.left(),
        })
        .collect();
    out.sort_by_key(|row| std::cmp::Reverse(row.left));
    Ok(ProgressView { rows: out, failed })
}

// ---------------------------------------------------------------- chapters

#[derive(Debug, Clone, Serialize)]
pub struct ChapterView {
    pub course: String,
    pub progress: Option<Progress>,
    pub nodes: Vec<crate::proto::model::ChapterNode>,
}

pub async fn chapters(app: &App, course: &str, clazzid: Option<&str>) -> Result<ChapterView> {
    let mut read = Read::open(app).await?;
    let courses = read.courses().await?;
    let course = find_course(&courses, course, clazzid)?;
    let tree = read.session.chapters(&course).await?;
    read.finish()?;
    Ok(ChapterView {
        course: course.name,
        progress: tree.progress,
        nodes: tree.nodes,
    })
}

// ---------------------------------------------------------------- homework

/// `hw list --json` 的一行：旧读侧看板五键（`cli.py:549-553`）与旧写侧列表七键
/// （`xuexitong_submit/cli.py:281-286`）的并集。
#[derive(Debug, Clone, Serialize)]
pub struct HwListRow {
    #[serde(rename = "classId")]
    pub class_id: String,
    pub course: String,
    #[serde(rename = "courseId")]
    pub course_id: String,
    /// `2026-07-01 18:51`；未交但详情页没给截止时间时为 null。
    pub deadline: Option<String>,
    pub index: u32,
    pub status: String,
    pub title: String,
    pub url: String,
    #[serde(rename = "workId")]
    pub work_id: String,
}

/// 一门课的计数，「共 N 份作业（M 未交）」那行用它。行里只有筛过的作业，
/// 数不出来总数。
#[derive(Debug, Clone, Serialize)]
pub struct CourseTally {
    pub course: String,
    pub total: u32,
    pub pending: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub progress: Option<Progress>,
}

pub struct HwList {
    pub rows: Vec<HwListRow>,
    pub tallies: Vec<CourseTally>,
    /// 没有作业功能（课程页缺 `workEnc`）或列表页打不开的课。
    pub failed: Vec<String>,
}

pub struct HwQuery<'q> {
    pub course: Option<&'q str>,
    pub clazzid: Option<&'q str>,
    /// 关掉「只扫本周有课的课」，与旧 `--all-courses` 同一含义。
    pub all_courses: bool,
    /// 连已交/已批阅的作业一起列，与旧写侧 `hw list --all` 同一含义。
    pub include_finished: bool,
}

/// 作业列表。默认只列未交的（两个旧实现都这么筛），`include_finished` 才带上已交。
pub async fn hw_list(app: &App, query: &HwQuery<'_>) -> Result<HwList> {
    let mut read = Read::open(app).await?;
    let filter = if query.all_courses || query.course.is_some() {
        None
    } else {
        Some(read.active_names().await?)
    };
    let courses = read.courses().await?;
    let selected: Vec<crate::proto::model::Course> = match query.course {
        Some(keyword) => vec![find_course(&courses, keyword, query.clazzid)?],
        None => courses
            .into_iter()
            .filter(|course| match &filter {
                Some(names) if !names.is_empty() => matches_any(&course.name, names),
                _ => true,
            })
            .collect(),
    };

    let today = today_local();
    let mut rows = Vec::new();
    let mut tallies = Vec::new();
    let mut failed = Vec::new();
    for course in &selected {
        match collect_course_hw(&mut read.session, course, query.include_finished, today).await? {
            Some((course_rows, tally)) => {
                rows.extend(course_rows);
                tallies.push(tally);
            }
            None => failed.push(course.name.clone()),
        }
    }
    read.finish()?;

    if !selected.is_empty() && failed.len() == selected.len() {
        bail!("所有课程的作业查询都失败：{}", failed.join("、"));
    }
    // 未来（近→远）→ 已过期 → 截止未知（`client.py:930-936` 的排序口径）。
    rows.sort_by(|left, right| {
        let key = |row: &HwListRow| -> (u8, i64) {
            match row
                .deadline
                .as_deref()
                .and_then(|text| parse_deadline(text, today))
            {
                Some(when) if when.date >= today => (0, when.total_minutes()),
                Some(when) => (1, when.total_minutes()),
                None => (2, 0),
            }
        };
        key(left).cmp(&key(right))
    });
    Ok(HwList {
        rows,
        tallies,
        failed,
    })
}

/// 一门课的作业行 + 计数。列表页拉不到就回 `Ok(None)`，由调用方记入 `failed`；
/// 未登录与 9010 不是「这门课没拉到」，整条命令就此停下（`Err`）。
async fn collect_course_hw(
    session: &mut Session<TransportChoice>,
    course: &crate::proto::model::Course,
    include_finished: bool,
    today: Date,
) -> Result<Option<(Vec<HwListRow>, CourseTally)>> {
    let list = match session.homework_list(course).await {
        Ok(list) => list,
        Err(error) if fatal_for_account(&error) => return Err(error.into()),
        Err(_) => return Ok(None),
    };
    let tally = CourseTally {
        course: course.name.clone(),
        total: list.items.len() as u32,
        pending: list
            .items
            .iter()
            .filter(|item| is_pending(&item.status))
            .count() as u32,
        progress: list.progress,
    };
    let mut rows = Vec::new();
    for item in list.items {
        let pending = is_pending(&item.status);
        if !pending && !include_finished {
            continue;
        }
        // 截止时间只在详情页上；只对未交的取，已交的不值得为它多打一次请求。
        let deadline = if pending {
            pending_deadline(session, &item.url).await?
        } else {
            None
        };
        if in_horizon(&deadline, today) {
            rows.push(HwListRow {
                class_id: course.clazzid.clone(),
                course: course.name.clone(),
                course_id: course.courseid.clone(),
                deadline: deadline.map(|text| format_deadline(&text, today)),
                index: item.index,
                status: item.status,
                title: item.title,
                url: item.url,
                work_id: item.work_id,
            });
        }
    }
    Ok(Some((rows, tally)))
}

/// 截止日期在 90 天窗口内（或补不出年份）时保留。补得出且超窗的丢掉：
/// 一学期只上 20 周，90 天外的截止要么是下学期，要么是页面给了错的年份。
fn in_horizon(deadline: &Option<String>, today: Date) -> bool {
    match deadline
        .as_deref()
        .and_then(|text| nearest_datetime(text, today))
    {
        Some(when) => when.date <= today.add_days(DEADLINE_HORIZON_DAYS),
        None => true,
    }
}

/// `hw show` / `hw info --json` 的九个键，与旧 `xxt hw-info --json` 完全一致
/// （`cli.py:696-700`）。两个命令共用这一份输出：`hw-info` 是它的弃用别名。
#[derive(Debug, Clone, Serialize)]
pub struct HwDetail {
    pub course: String,
    pub index: u32,
    pub status: String,
    pub title: Option<String>,
    #[serde(rename = "questionCount")]
    pub question_count: Option<u32>,
    #[serde(rename = "fullScore")]
    pub full_score: Option<u32>,
    #[serde(rename = "startTime")]
    pub start_time: Option<String>,
    pub deadline: Option<String>,
    pub score: Option<String>,
}

pub async fn hw_show(
    app: &App,
    course: &str,
    index: u32,
    clazzid: Option<&str>,
) -> Result<HwDetail> {
    if index < 1 {
        bail!("序号从 1 开始");
    }
    let mut read = Read::open(app).await?;
    let courses = read.courses().await?;
    let course = find_course(&courses, course, clazzid)?;
    let list = read.session.homework_list(&course).await?;
    let item = list
        .items
        .iter()
        .find(|item| item.index == index)
        .ok_or_else(|| {
            anyhow!(
                "「{}」共 {} 份作业，序号 {} 越界",
                course.name,
                list.items.len(),
                index
            )
        })?;
    if !item.url.starts_with("http") {
        bail!("第 {index} 份作业没有详情页地址（列表页可能改版）");
    }
    let url = item.url.clone();
    let status = item.status.clone();
    let meta = read.session.homework_meta(&url).await?;
    read.finish()?;
    Ok(HwDetail {
        course: course.name,
        index,
        status: if status.trim().is_empty() {
            "未知".to_owned()
        } else {
            status
        },
        title: meta.title,
        question_count: meta.question_count,
        full_score: meta.full_score,
        start_time: meta.start_time,
        deadline: meta.deadline,
        score: meta.score,
    })
}

// ---------------------------------------------------------------- notice

pub struct NoticeView {
    pub notices: Vec<Notice>,
}

pub struct NoticeArgs<'q> {
    pub limit: usize,
    pub unread_only: bool,
    pub keyword: Option<&'q str>,
}

pub async fn notice(app: &App, args: &NoticeArgs<'_>) -> Result<NoticeView> {
    if args.limit < 1 {
        bail!("--limit 至少为 1");
    }
    let mut read = Read::open(app).await?;
    let notices = read
        .session
        .notices(&NoticeQuery {
            limit: args.limit,
            unread_only: args.unread_only,
            keyword: args.keyword.map(str::to_owned),
        })
        .await?;
    read.finish()?;
    Ok(NoticeView { notices })
}

// ---------------------------------------------------------------- schedule

/// `today --json` 的一行（`cli.py:346-356`）。
#[derive(Debug, Clone, Serialize)]
pub struct TodayRow {
    pub start: String,
    pub end: String,
    pub name: String,
    pub location: String,
    pub teacher: String,
    pub state: String,
}

pub async fn today(app: &App) -> Result<Vec<TodayRow>> {
    let mut read = Read::open(app).await?;
    let schedule = read.session.schedule(None).await?;
    read.finish()?;
    let now = now_local();
    let day = now.date;
    let week = schedule.week_of(day);
    let rows = schedule
        .occurrences(week)
        .into_iter()
        .filter(|slot| slot.start.date == day)
        .map(|slot| TodayRow {
            start: slot.start.iso_minute(),
            end: slot.end.iso_minute(),
            name: slot.lesson.name,
            location: slot.lesson.location,
            teacher: slot.lesson.teacher,
            state: if slot.start > now {
                "未开始"
            } else if slot.end < now {
                "已结束"
            } else {
                "进行中"
            }
            .to_owned(),
        })
        .collect();
    Ok(rows)
}

/// `next --json` 的对象（`cli.py:424-432`）；没有课时是 `null`。
#[derive(Debug, Clone, Serialize)]
pub struct NextRow {
    pub name: String,
    pub start: String,
    pub end: String,
    pub location: String,
    pub teacher: String,
    #[serde(rename = "daysAhead")]
    pub days_ahead: i64,
    #[serde(rename = "minutesLeft")]
    pub minutes_left: i64,
}

/// 下一节课：先看本周剩余，再看下周。两周足够覆盖旧实现的 14 天窗口。
pub async fn next(app: &App) -> Result<Option<NextRow>> {
    let mut read = Read::open(app).await?;
    let now = now_local();
    let today = now.date;
    let first = read.session.schedule(None).await?;
    let base_week = first.week_of(today).max(1);
    let mut found = None;
    for week in [base_week, base_week + 1] {
        let schedule = if week == base_week {
            first.clone()
        } else {
            read.session.schedule(Some(week)).await?
        };
        if let Some(slot) = schedule
            .occurrences(week)
            .into_iter()
            .find(|slot| slot.start > now)
        {
            found = Some(slot);
            break;
        }
    }
    read.finish()?;
    Ok(found.map(|slot| NextRow {
        name: slot.lesson.name,
        start: slot.start.iso_minute(),
        end: slot.end.iso_minute(),
        location: slot.lesson.location,
        teacher: slot.lesson.teacher,
        days_ahead: slot.start.date.to_days() - today.to_days(),
        minutes_left: slot.start.total_minutes() - now.total_minutes(),
    }))
}

/// `week --json` 的一行（`cli.py:488-492`）。`start`/`end` 只有钟点，日期在 `date` 上。
#[derive(Debug, Clone, Serialize)]
pub struct WeekRow {
    pub date: String,
    pub start: String,
    pub end: String,
    pub name: String,
    pub location: String,
    pub teacher: String,
}

pub struct WeekView {
    pub week: u32,
    pub monday: Option<Date>,
    pub rows: Vec<WeekRow>,
}

pub async fn week(app: &App, week: Option<u32>) -> Result<WeekView> {
    let mut read = Read::open(app).await?;
    let today = today_local();
    let (schedule, number) = match week {
        Some(number) => {
            if number < 1 {
                bail!("周数从 1 开始");
            }
            (read.session.schedule(Some(number)).await?, number)
        }
        None => {
            let schedule = read.session.schedule(None).await?;
            let number = schedule.week_of(today).max(1);
            (schedule, number)
        }
    };
    if let Some(max) = schedule.curriculum.max_week {
        if week.is_some() && number > max {
            bail!("这个学期只有 {max} 周");
        }
    }
    read.finish()?;
    let monday = schedule.week_monday(number);
    let rows = schedule
        .occurrences(number)
        .into_iter()
        .map(|slot| WeekRow {
            date: slot.start.date.iso(),
            start: slot.start.clock(),
            end: slot.end.clock(),
            name: slot.lesson.name,
            location: slot.lesson.location,
            teacher: slot.lesson.teacher,
        })
        .collect();
    Ok(WeekView {
        week: number,
        monday,
        rows,
    })
}

// ---------------------------------------------------------------- ics

/// iCalendar 里 `Asia/Shanghai` 的固定偏移定义。没有这一块，带 `TZID=` 的
/// `DTSTART` 在多数客户端里会被当成 UTC 以外的未知时区，课表整体偏 8 小时。
const CN_VTIMEZONE: [&str; 9] = [
    "BEGIN:VTIMEZONE",
    "TZID:Asia/Shanghai",
    "BEGIN:STANDARD",
    "DTSTART:19700101T000000",
    "TZOFFSETFROM:+0800",
    "TZOFFSETTO:+0800",
    "TZNAME:CST",
    "END:STANDARD",
    "END:VTIMEZONE",
];

/// 导出结果。`--json` 时回这两个字段，`ics` 本身没有别的 JSON 形态（PRD §4）。
#[derive(Debug, Clone, Serialize)]
pub struct IcsExport {
    pub path: String,
    pub events: usize,
}
/// 导出全学期课表。课表本身要逐周拉（单周响应不带周次列表），这是唯一一条
/// 需要 >10 次请求的读命令，旧实现把结果存盘来省掉它，我们没有缓存表（D3）。
pub async fn ics(app: &App, out: &Path, cal_name: Option<&str>) -> Result<IcsExport> {
    let mut read = Read::open(app).await?;
    let schedule = read.session.schedule_term().await?;
    read.finish()?;
    let name = cal_name.map(str::to_owned).unwrap_or_else(|| {
        format!(
            "课表-{}",
            schedule.curriculum.school_year.clone().unwrap_or_default()
        )
    });
    let (text, events) = build_ics(&schedule, &name)?;
    if let Some(parent) = out.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent)
                .with_context(|| format!("建不了导出目录：{}", parent.display()))?;
        }
    }
    std::fs::write(out, text).with_context(|| format!("写不了 {}", out.display()))?;
    Ok(IcsExport {
        path: out.display().to_string(),
        events,
    })
}

/// 课表 → RFC 5545 文本（CRLF 行尾）。日期来自 `firstWeekDate`，钟点来自学校
/// 的节次表，两者都是服务端数据，不本地猜。
pub fn build_ics(schedule: &Schedule, cal_name: &str) -> Result<(String, usize)> {
    if schedule.curriculum.first_week_ms.is_none() {
        bail!("课表缺少 firstWeekDate，无法确定学期起始日期");
    }
    if schedule.curriculum.sections.is_empty() {
        bail!("课表缺少 lessonTimeConfigArray（节次时间表），无法确定上下课时间");
    }
    let mut lines: Vec<String> = vec![
        "BEGIN:VCALENDAR".to_owned(),
        "VERSION:2.0".to_owned(),
        "PRODID:-//xxt//schedule//CN".to_owned(),
        format!("X-WR-CALNAME:{}", escape_ics(cal_name)),
    ];
    lines.extend(CN_VTIMEZONE.iter().map(|line| (*line).to_owned()));
    let mut events = 0usize;
    for lesson in &schedule.lessons {
        let weeks = if lesson.weeks.is_empty() {
            (1..=schedule.curriculum.max_week.unwrap_or(1)).collect::<Vec<_>>()
        } else {
            lesson.weeks.clone()
        };
        let begin = lesson.begin_number.max(1);
        let span = lesson.length.max(1);
        // 钟点与周次无关，算一次就够。节次表非空（函数开头已 bail），越界只可能是
        // `begin + span - 1` 超出末节：截到末节收尾，与旧读侧 `client.py:365` 的
        // `min(begin + length - 2, len - 1)` 同口径，不能整节课从日历里消失。
        let sections = &schedule.curriculum.sections;
        let last_index = sections.len() - 1;
        let first_index = (begin as usize - 1).min(last_index);
        let end_index = (begin as usize + span as usize - 2).min(last_index);
        let start_minutes = sections[first_index].start;
        let end_minutes = sections[end_index].end;
        for week in weeks {
            let Some(monday) = schedule.week_monday(week) else {
                continue;
            };
            if !(1..=7).contains(&lesson.day_of_week) {
                continue;
            }
            let day = monday.add_days(lesson.day_of_week as i64 - 1);
            let start = DateTime::new(day, start_minutes);
            let end = DateTime::new(day, end_minutes);
            let location = if lesson.location.is_empty() {
                "待定"
            } else {
                lesson.location.as_str()
            };
            let last = begin + span - 1;
            lines.extend([
                "BEGIN:VEVENT".to_owned(),
                format!(
                    "UID:{}-{}-{}@xxt",
                    if lesson.lesson_id.is_empty() {
                        "lesson"
                    } else {
                        lesson.lesson_id.as_str()
                    },
                    begin,
                    week
                ),
                format!("SUMMARY:{}", escape_ics(&lesson.name)),
                format!("DTSTART;TZID=Asia/Shanghai:{}", start.ics()),
                format!("DTEND;TZID=Asia/Shanghai:{}", end.ics()),
                format!("LOCATION:{}", escape_ics(location)),
                format!(
                    "DESCRIPTION:{} 第{}-{}节 第{}周",
                    escape_ics(&lesson.teacher),
                    begin,
                    last,
                    week
                ),
                "BEGIN:VALARM".to_owned(),
                "TRIGGER:-PT30M".to_owned(),
                "ACTION:DISPLAY".to_owned(),
                "DESCRIPTION:30分钟后上课".to_owned(),
                "END:VALARM".to_owned(),
                "END:VEVENT".to_owned(),
            ]);
            events += 1;
        }
    }
    lines.push("END:VCALENDAR".to_owned());
    Ok((lines.join("\r\n") + "\r\n", events))
}

fn escape_ics(text: &str) -> String {
    text.replace('\\', "\\\\")
        .replace(';', "\\;")
        .replace(',', "\\,")
        .replace('\n', "\\n")
}

// ---------------------------------------------------------------- materials

pub struct MaterialSearch<'q> {
    pub course: &'q str,
    pub clazzid: Option<&'q str>,
    /// 关键词；给了就递归搜索，没给只列当前层。
    pub find: Option<&'q str>,
    pub depth: u32,
}

pub async fn materials(app: &App, search: &MaterialSearch<'_>) -> Result<Vec<Material>> {
    let mut read = Read::open(app).await?;
    let courses = read.courses().await?;
    let course = find_course(&courses, search.course, search.clazzid)?;
    let items = match search.find {
        Some(keyword) => {
            let mut hits = Vec::new();
            let mut visited = HashSet::new();
            let depth = search.depth.max(1);
            walk_materials(
                &mut read.session,
                &course,
                None,
                "",
                1,
                depth,
                keyword,
                &mut visited,
                &mut hits,
            )
            .await?;
            hits
        }
        None => read.session.materials(&course, None).await?,
    };
    read.finish()?;
    Ok(items)
}

/// 资料区 DFS。命中 50 条即停；文件夹拉不到就跳过这一支，不影响整体搜索。
///
/// 未登录与 9010 例外：跳过它们等于把 DFS 剩下的每一条文件夹都再撞一次，
/// 所以直接中断搜索并把错误抛给调用方。
#[allow(clippy::too_many_arguments)]
async fn walk_materials(
    session: &mut Session<TransportChoice>,
    course: &crate::proto::model::Course,
    folder: Option<&Material>,
    prefix: &str,
    depth: u32,
    max_depth: u32,
    keyword: &str,
    visited: &mut HashSet<(i64, String)>,
    hits: &mut Vec<Material>,
) -> std::result::Result<(), ProtoError> {
    if depth > max_depth || hits.len() >= MATERIAL_HITS_CAP {
        return Ok(());
    }
    let key = (
        folder.map(|item| item.data_id).unwrap_or(0),
        folder.map(|item| item.enc.clone()).unwrap_or_default(),
    );
    if !visited.insert(key) {
        return Ok(());
    }
    let items = match session.materials(course, folder).await {
        Ok(items) => items,
        Err(error) if fatal_for_account(&error) => return Err(error),
        Err(_) => return Ok(()),
    };
    let needle = keyword.to_lowercase();
    for item in items {
        let path = format!("{prefix}{}", item.name);
        if hits.len() < MATERIAL_HITS_CAP && path.to_lowercase().contains(&needle) {
            let mut hit = item.clone();
            hit.path = Some(path.clone());
            hits.push(hit);
        }
        if item.kind == "afolder" && hits.len() < MATERIAL_HITS_CAP {
            let folder = item;
            let prefix = format!("{path}/");
            Box::pin(walk_materials(
                session,
                course,
                Some(&folder),
                &prefix,
                depth + 1,
                max_depth,
                keyword,
                visited,
                hits,
            ))
            .await?;
        }
    }
    Ok(())
}

// ---------------------------------------------------------------- download

pub struct DownloadArgs<'q> {
    pub course: &'q str,
    pub clazzid: Option<&'q str>,
    pub data_id: Option<i64>,
    pub find: Option<&'q str>,
    pub out_dir: &'q Path,
}

#[derive(Debug, Clone, Serialize)]
pub struct DownloadOutcome {
    pub path: String,
    pub name: String,
    pub bytes: u64,
}

pub async fn download(app: &App, args: &DownloadArgs<'_>) -> Result<DownloadOutcome> {
    if args.data_id.is_none() && args.find.is_none() {
        bail!("要 --id 编号或 --find 关键词（先 xxt materials 看看）");
    }
    let mut read = Read::open(app).await?;
    let courses = read.courses().await?;
    let course = find_course(&courses, args.course, args.clazzid)?;
    let target = locate_material(&mut read.session, &course, args).await?;

    let dir = args.out_dir;
    std::fs::create_dir_all(dir).with_context(|| format!("建不了下载目录：{}", dir.display()))?;
    // 列表页给的标题优先；没有就先用 `<dataId>.bin` 占位，等服务端回的
    // `Content-Disposition` 名字到了再改名（旧实现的取名优先级：标题 → 响应头 → dataId）。
    let hint = target.name.trim().to_owned();
    let placeholder = if hint.is_empty() {
        format!("{}.bin", target.data_id)
    } else {
        sanitize_filename(&hint)
    };
    // 路径必须在下载前定下：正文是逐块直写进这个文件的，不再过一遍内存。
    let written = unique_path(dir, &placeholder);
    let fetched = read
        .session
        .download_material(&course, target.data_id, &written)
        .await?;
    read.finish()?;

    let path = match (hint.is_empty(), fetched.filename) {
        (true, Some(name)) => {
            let wanted = unique_path(dir, &name);
            std::fs::rename(&written, &wanted)
                .with_context(|| format!("改不了文件名：{}", written.display()))?;
            wanted
        }
        _ => written,
    };
    Ok(DownloadOutcome {
        name: path
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_default(),
        path: path.display().to_string(),
        bytes: fetched.bytes,
    })
}

/// `--id` 先扫顶层（一个请求就够），没有再递归；`--find` 直接按关键词递归。
async fn locate_material(
    session: &mut Session<TransportChoice>,
    course: &crate::proto::model::Course,
    args: &DownloadArgs<'_>,
) -> Result<Material> {
    if let Some(id) = args.data_id {
        if let Ok(items) = session.materials(course, None).await {
            if let Some(hit) = items.into_iter().find(|item| item.data_id == id) {
                return Ok(hit);
            }
        }
    }
    let keyword = args.find.unwrap_or_default();
    let mut hits = Vec::new();
    let mut visited = HashSet::new();
    walk_materials(
        session,
        course,
        None,
        "",
        1,
        DOWNLOAD_FIND_DEPTH,
        keyword,
        &mut visited,
        &mut hits,
    )
    .await?;
    hits.into_iter()
        .find(|item| match args.data_id {
            Some(id) => item.data_id == id,
            None => true,
        })
        .ok_or_else(|| anyhow!("没找到匹配的文件（先 xxt materials 看看）"))
}

/// 重名加序号：`a.pdf` → `a (1).pdf`。不覆盖已存在的文件。
fn unique_path(dir: &Path, name: &str) -> PathBuf {
    let candidate = dir.join(name);
    if !candidate.exists() {
        return candidate;
    }
    let path = Path::new(name);
    let stem = path
        .file_stem()
        .map(|stem| stem.to_string_lossy().into_owned())
        .unwrap_or_else(|| name.to_owned());
    let ext = path
        .extension()
        .map(|ext| format!(".{}", ext.to_string_lossy()))
        .unwrap_or_default();
    for index in 1..10_000u32 {
        let candidate = dir.join(format!("{stem} ({index}){ext}"));
        if !candidate.exists() {
            return candidate;
        }
    }
    dir.join(format!("{stem} (10000){ext}"))
}

// ---------------------------------------------------------------- pan / exam

pub async fn pan(app: &App, folder: Option<&str>) -> Result<PanListing> {
    let mut read = Read::open(app).await?;
    let listing = read.session.pan_list(folder).await?;
    read.finish()?;
    Ok(listing)
}

/// 考试安排。默认只留开学（第 1 周周一）以后的，`--all` 看全部（`cli.py:713-716`）。
pub async fn exam_list(app: &App, all: bool) -> Result<Vec<ExamRow>> {
    let mut read = Read::open(app).await?;
    let rows = read.session.exams().await?;
    let term_start = if all {
        None
    } else {
        match read.session.schedule(None).await {
            Ok(schedule) => schedule.first_monday(),
            // 与逐课循环同一条纪律：9010/未登录致命，其余（解析漂移等）降级为不过滤。
            Err(error) if fatal_for_account(&error) => return Err(error.into()),
            Err(_) => None,
        }
    };
    read.finish()?;
    Ok(match term_start {
        Some(start) => rows
            .into_iter()
            .filter(|row| row.start.date >= start)
            .collect(),
        None => rows,
    })
}

// ---------------------------------------------------------------- helpers

/// 9010 与未登录不是「这一门课没拉到」：当成单课失败循环会把剩下的课再打一遍，
/// 账号只会更糟。这两类直接抛出去，退出码由 `cli::exit::ExitCode::of` 映射成 3/2。
fn fatal_for_account(error: &ProtoError) -> bool {
    matches!(error, ProtoError::Captcha { .. } | ProtoError::Auth)
}

/// 课名匹配：先精确同名，再取第一个包含者（`client.py:561-579`）。
/// 空关键词返回 None：空串包含匹配永真，会静默选中第一门课。
fn find_course(
    courses: &[crate::proto::model::Course],
    keyword: &str,
    clazzid: Option<&str>,
) -> Result<crate::proto::model::Course> {
    let keyword = keyword.trim();
    if keyword.is_empty() {
        bail!("课程关键词不能为空");
    }
    if let Some(clazzid) = clazzid {
        return courses
            .iter()
            .find(|course| course.clazzid == clazzid)
            .cloned()
            .ok_or_else(|| anyhow!("没有班号 {clazzid} 的课程"));
    }
    if let Some(course) = courses.iter().find(|course| course.name == keyword) {
        return Ok(course.clone());
    }
    courses
        .iter()
        .find(|course| course.name.contains(keyword))
        .cloned()
        .ok_or_else(|| anyhow!("未找到包含「{keyword}」的课程"))
}

/// 课名集合的双向包含匹配：`only_courses` 的语义（`client.py:882-884`）。
fn matches_any(name: &str, names: &BTreeSet<String>) -> bool {
    names
        .iter()
        .any(|known| known.contains(name) || name.contains(known.as_str()))
}

/// 未交判据：状态里出现这些词就是已交（`client.py` 的 `is_homework_pending`）。
fn is_pending(status: &str) -> bool {
    const DONE: [&str; 5] = ["已完成", "已提交", "待批阅", "已批阅", "已批改"];
    if status.trim().is_empty() {
        return true;
    }
    !DONE.iter().any(|mark| status.contains(mark))
}

async fn pending_deadline(
    session: &mut Session<TransportChoice>,
    url: &str,
) -> Result<Option<String>> {
    if !url.starts_with("http") {
        return Ok(None);
    }
    let meta = match session.homework_meta(url).await {
        Ok(meta) => meta,
        Err(error) if fatal_for_account(&error) => return Err(error.into()),
        // 单份作业的详情页拉不到只丢它的截止时间，不影响列表本身。
        Err(_) => return Ok(None),
    };
    let Some(text) = meta.deadline else {
        return Ok(None);
    };
    let text = text.trim().to_owned();
    Ok((!text.is_empty()).then_some(text))
}

/// `06-21 18:51` 补年份：去年/今年/明年里离今天最近的那个（`client.py` 的
/// `nearest_datetime_for`）。解析不了就 None，调用方当「截止未知」处理。
fn nearest_datetime(text: &str, today: Date) -> Option<DateTime> {
    let (month, day, minute) = parse_month_day_clock(text)?;
    let mut best: Option<DateTime> = None;
    for year in [today.year - 1, today.year, today.year + 1] {
        let date = Date::new(year, month, day);
        // 补全出的日期必须能原样回来：2 月 30 日这类不存在的日期会被归一成 3 月 2 日，丢掉。
        let normalized = Date::from_days(date.to_days());
        if normalized.month != month || normalized.day != day {
            continue;
        }
        let when = DateTime::new(date, minute);
        let distance = (when.date.to_days() - today.to_days()).abs();
        if best.map(|known| distance < (known.date.to_days() - today.to_days()).abs())
            != Some(false)
        {
            best = Some(when);
        }
    }
    best
}

/// `--json` 里的截止时间统一成 `2026-07-01 18:51`（旧实现 `_jdt` 的格式）；
/// 补不出年份时保留页面原文。
fn format_deadline(text: &str, today: Date) -> String {
    match nearest_datetime(text, today) {
        Some(when) => when.iso_minute(),
        None => text.to_owned(),
    }
}

fn parse_deadline(text: &str, today: Date) -> Option<DateTime> {
    DateTime::parse(text).or_else(|| nearest_datetime(text, today))
}

fn parse_month_day_clock(text: &str) -> Option<(u32, u32, u32)> {
    let text = text.trim();
    let time_part = text.split_once(' ').map(|(_, time)| time).unwrap_or("");
    let date_part = text.split_whitespace().next().unwrap_or("");
    let mut date = date_part.split('-');
    let month: u32 = date.next()?.parse().ok()?;
    let day: u32 = date.next()?.parse().ok()?;
    if date.next().is_some() {
        // 已经带年份（`2026-07-01 18:51`）就不该走这条路径。
        return None;
    }
    let minute = DateTime::parse_clock(time_part)?;
    Some((month, day, minute))
}

fn now_local() -> DateTime {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|delta| delta.as_secs() as i64)
        .unwrap_or_default();
    DateTime::from_unix_secs(secs)
}

fn today_local() -> Date {
    now_local().date
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::proto::model::{Curriculum, Lesson, SectionTime};

    fn course(name: &str, courseid: &str) -> crate::proto::model::Course {
        crate::proto::model::Course {
            name: name.to_owned(),
            teacher: "张老师".to_owned(),
            courseid: courseid.to_owned(),
            clazzid: "1".to_owned(),
            cpi: "9".to_owned(),
        }
    }

    fn schedule() -> Schedule {
        // 2026-09-07 是周一（第 1 周）。
        let first_week_ms = (Date::new(2026, 9, 7).to_days() * 86_400 - 8 * 3600) * 1000;
        Schedule {
            curriculum: Curriculum {
                first_week_ms: Some(first_week_ms),
                max_week: Some(18),
                current_week: Some(1),
                real_current_week: Some(1),
                school_year: Some("2026-2027".to_owned()),
                semester: Some("1".to_owned()),
                sections: vec![
                    SectionTime {
                        start: 8 * 60,
                        end: 8 * 60 + 45,
                    },
                    SectionTime {
                        start: 8 * 60 + 55,
                        end: 9 * 60 + 40,
                    },
                ],
            },
            lessons: vec![Lesson {
                lesson_id: "l-1".to_owned(),
                name: "高等数学(二)".to_owned(),
                teacher: "张老师".to_owned(),
                location: "教一 101".to_owned(),
                day_of_week: 1,
                begin_number: 1,
                length: 2,
                weeks: vec![1, 2],
            }],
        }
    }

    #[test]
    fn only_captcha_and_logout_stop_the_whole_loop() {
        // 这两个错误重试剩下来的课只会把账号推得更糟，必须直接抛出（退出码 3/2）；
        // 其余错误仍按「这门课没拉到」聚合，不整条命令停摆。
        assert!(fatal_for_account(&ProtoError::Captcha {
            endpoint: "mooc1/visit/stucoursemiddle".into()
        }));
        assert!(fatal_for_account(&ProtoError::Auth));
        for other in [
            ProtoError::Transport("超时".into()),
            ProtoError::Risk {
                endpoint: "滑块".into(),
                until: None,
            },
            ProtoError::drift("mooc-ans/work/dowork", "缺字段"),
            ProtoError::UncertainWrite("提交 502".into()),
            ProtoError::Unconfirmed,
            ProtoError::LoginRejected("密码错误".into()),
        ] {
            assert!(!fatal_for_account(&other), "{other:?} 不该中断逐课循环");
        }
    }

    #[test]
    fn pending_status_follows_the_old_definition() {
        for pending in ["未交", "待提交", "已截止", ""] {
            assert!(is_pending(pending), "{pending:?} 应算未交");
        }
        for done in ["已完成", "已提交", "待批阅", "已批阅", "已批改"] {
            assert!(!is_pending(done), "{done:?} 不该算未交");
        }
    }

    #[test]
    fn nearest_year_is_the_one_closest_to_today() {
        let today = Date::new(2026, 1, 5);
        // 06-21 距 1 月 5 日 167 天，去年那次距 198 天：选今年。
        let when = nearest_datetime("06-21 18:51", today).expect("应能补出年份");
        assert_eq!(when.date, Date::new(2026, 6, 21));
        assert_eq!(when.minute, 18 * 60 + 51);
        // 12-30 距 1 月 5 日 359 天，去年那次距 6 天：选去年。
        let when = nearest_datetime("12-30 09:00", today).expect("应能补出年份");
        assert_eq!(when.date, Date::new(2025, 12, 30));
    }

    #[test]
    fn impossible_dates_and_garbage_stay_unknown() {
        let today = Date::new(2026, 1, 5);
        assert!(nearest_datetime("02-30 10:00", today).is_none());
        assert!(nearest_datetime("待定", today).is_none());
        assert_eq!(format_deadline("待定", today), "待定");
        assert_eq!(format_deadline("07-01 18:51", today), "2026-07-01 18:51");
    }

    #[test]
    fn horizon_drops_only_far_future_deadlines() {
        // 05-01 补到今年是 116 天后，超出 90 天窗口。
        let far = Date::new(2026, 1, 5);
        assert!(!in_horizon(&Some("05-01 09:00".to_owned()), far));
        let today = Date::new(2026, 6, 1);
        assert!(in_horizon(&Some("06-20 09:00".to_owned()), today));
        // 补不出年份的（过期原文/未知）一律保留：丢掉等于漏交。
        assert!(in_horizon(&Some("待定".to_owned()), today));
        assert!(in_horizon(&None, today));
    }

    #[test]
    fn find_course_prefers_exact_name_then_contains() {
        let courses = vec![
            course("高等数学(二)", "23456789"),
            course("高等数学", "23456788"),
        ];
        assert_eq!(
            find_course(&courses, "高等数学", None)
                .expect("应能找到")
                .courseid,
            "23456788"
        );
        assert_eq!(
            find_course(&courses, "数学(二)", None)
                .expect("应能找到")
                .courseid,
            "23456789"
        );
        assert!(find_course(&courses, "  ", None).is_err());
        assert!(find_course(&courses, "物理", None).is_err());
    }

    #[test]
    fn active_filter_matches_both_directions() {
        let names: BTreeSet<String> = ["高等数学(二)".to_owned()].into_iter().collect();
        assert!(matches_any("高等数学(二)", &names));
        assert!(matches_any("高等数学", &names), "课名是课表名的子串也算");
        assert!(!matches_any("大学物理", &names));
    }

    #[test]
    fn duplicate_download_names_get_an_index() {
        let dir = std::env::temp_dir().join(format!("xxt-dl-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("建临时目录");
        std::fs::write(dir.join("讲义.pdf"), b"x").expect("写文件");
        assert_eq!(unique_path(&dir, "讲义.pdf"), dir.join("讲义 (1).pdf"));
        std::fs::write(dir.join("讲义 (1).pdf"), b"x").expect("写文件");
        assert_eq!(unique_path(&dir, "讲义.pdf"), dir.join("讲义 (2).pdf"));
        assert_eq!(unique_path(&dir, "新文件.pdf"), dir.join("新文件.pdf"));
        std::fs::remove_dir_all(&dir).ok();
    }

    /// `--json` 的键集在离线就锁死：PRD §4 的 parity 检查是 `jq keys`，
    /// 这里用同一个排序（serde_json 的 Map 默认按 key 排序）把它提前断言掉。
    #[test]
    fn json_key_sets_match_the_old_surface() {
        fn keys(value: &serde_json::Value) -> Vec<String> {
            value
                .as_object()
                .expect("字段集应是对象")
                .keys()
                .cloned()
                .collect()
        }
        use crate::proto::model::{ChapterNode, ExamRow, Material, Notice, PanListing, Progress};

        let course_row = CourseRow {
            name: "高等数学(二)".to_owned(),
            teacher: "张老师".to_owned(),
            courseid: "23456789".to_owned(),
            clazzid: "1122334".to_owned(),
            active: true,
        };
        assert_eq!(
            keys(&serde_json::to_value(course_row).unwrap()),
            ["active", "clazzid", "courseid", "name", "teacher"]
        );

        let progress_row = ProgressRow {
            course: "高等数学(二)".to_owned(),
            done: 3,
            total: 20,
            left: 17,
        };
        assert_eq!(
            keys(&serde_json::to_value(progress_row).unwrap()),
            ["course", "done", "left", "total"]
        );

        let hw_row = HwListRow {
            class_id: "1122334".to_owned(),
            course: "高等数学(二)".to_owned(),
            course_id: "23456789".to_owned(),
            deadline: None,
            index: 1,
            status: "未交".to_owned(),
            title: "第一章 习题".to_owned(),
            url: String::new(),
            work_id: "201".to_owned(),
        };
        assert_eq!(
            keys(&serde_json::to_value(hw_row).unwrap()),
            [
                "classId", "course", "courseId", "deadline", "index", "status", "title", "url",
                "workId"
            ]
        );

        let detail = HwDetail {
            course: "高等数学(二)".to_owned(),
            index: 1,
            status: "未交".to_owned(),
            title: None,
            question_count: Some(10),
            full_score: Some(100),
            start_time: None,
            deadline: None,
            score: None,
        };
        assert_eq!(
            keys(&serde_json::to_value(detail).unwrap()),
            [
                "course",
                "deadline",
                "fullScore",
                "index",
                "questionCount",
                "score",
                "startTime",
                "status",
                "title"
            ]
        );

        let today_row = TodayRow {
            start: "2026-09-07 08:00".to_owned(),
            end: "2026-09-07 09:40".to_owned(),
            name: "高等数学(二)".to_owned(),
            location: "教一 101".to_owned(),
            teacher: "张老师".to_owned(),
            state: "未开始".to_owned(),
        };
        assert_eq!(
            keys(&serde_json::to_value(today_row).unwrap()),
            ["end", "location", "name", "start", "state", "teacher"]
        );

        let next_row = NextRow {
            name: "高等数学(二)".to_owned(),
            start: "2026-09-07 08:00".to_owned(),
            end: "2026-09-07 09:40".to_owned(),
            location: "教一 101".to_owned(),
            teacher: "张老师".to_owned(),
            days_ahead: 2,
            minutes_left: 90,
        };
        assert_eq!(
            keys(&serde_json::to_value(next_row).unwrap()),
            [
                "daysAhead",
                "end",
                "location",
                "minutesLeft",
                "name",
                "start",
                "teacher"
            ]
        );

        let week_row = WeekRow {
            date: "2026-09-07".to_owned(),
            start: "08:00".to_owned(),
            end: "09:40".to_owned(),
            name: "高等数学(二)".to_owned(),
            location: "教一 101".to_owned(),
            teacher: "张老师".to_owned(),
        };
        assert_eq!(
            keys(&serde_json::to_value(week_row).unwrap()),
            ["date", "end", "location", "name", "start", "teacher"]
        );

        let notice = Notice {
            title: "选课通知".to_owned(),
            sender: "教务处".to_owned(),
            time: "2026-09-01 10:00".to_owned(),
            unread: true,
            content: "正文".to_owned(),
        };
        assert_eq!(
            keys(&serde_json::to_value(notice).unwrap()),
            ["content", "sender", "time", "title", "unread"]
        );

        let exam = ExamRow {
            name: "期中考试".to_owned(),
            start: DateTime::new(Date::new(2026, 11, 20), 14 * 60 + 30),
            end: DateTime::new(Date::new(2026, 11, 20), 16 * 60),
            duration_min: "90".to_owned(),
            status: "已发布".to_owned(),
            answer: "未作答".to_owned(),
            score: "-".to_owned(),
            mode: "闭卷".to_owned(),
        };
        assert_eq!(
            keys(&serde_json::to_value(exam).unwrap()),
            [
                "answer",
                "durationMin",
                "end",
                "mode",
                "name",
                "score",
                "start",
                "status"
            ]
        );

        let material = Material {
            kind: "pdf".to_owned(),
            name: "讲义".to_owned(),
            data_id: 12345,
            enc: "f4c2a1".to_owned(),
            path: None,
        };
        assert_eq!(
            keys(&serde_json::to_value(material).unwrap()),
            ["data_id", "enc", "name", "type"]
        );

        let pan = PanListing {
            location: "根目录".to_owned(),
            total: 3,
            items: Vec::new(),
        };
        assert_eq!(
            keys(&serde_json::to_value(pan).unwrap()),
            ["items", "total", "where"]
        );

        let chapter = ChapterView {
            course: "高等数学(二)".to_owned(),
            progress: Some(Progress::new(12, 34)),
            nodes: vec![ChapterNode {
                level: 0,
                text: "1. 函数与极限".to_owned(),
            }],
        };
        assert_eq!(
            keys(&serde_json::to_value(chapter).unwrap()),
            ["course", "nodes", "progress"]
        );
        assert_eq!(
            keys(&serde_json::to_value(Progress::new(12, 34)).unwrap()),
            ["done", "total"]
        );
    }

    #[test]
    fn ics_expands_every_lesson_week_with_tzid_and_crlf() {
        let (text, events) = build_ics(&schedule(), "课表-2026-2027").expect("应能导出");
        assert_eq!(events, 2, "第 1、2 周各一节课");
        assert!(text.starts_with("BEGIN:VCALENDAR\r\n"));
        assert!(text.ends_with("END:VCALENDAR\r\n"));
        assert_eq!(text.matches("BEGIN:VEVENT").count(), 2);
        assert_eq!(
            text.matches("DTSTART;TZID=Asia/Shanghai:20260907T080000")
                .count(),
            1
        );
        assert_eq!(
            text.matches("DTEND;TZID=Asia/Shanghai:20260907T094000")
                .count(),
            1
        );
        assert!(text.contains("TZID:Asia/Shanghai"));
        assert!(text.contains("TRIGGER:-PT30M"));
        assert!(
            !text.replace("\r\n", "").contains('\n'),
            "行尾必须全是 CRLF"
        );
    }

    #[test]
    fn ics_clamps_a_lesson_past_the_last_section() {
        // 节次表只有 2 节：跨到第 5 节的那门课截到第 2 节收尾，不整节课丢掉。
        let mut beyond = schedule();
        beyond.lessons[0].begin_number = 2;
        beyond.lessons[0].length = 4;
        let (text, events) = build_ics(&beyond, "课表").expect("应能导出");
        assert_eq!(events, 2, "越界不能变成 0 个 VEVENT");
        assert_eq!(
            text.matches("DTSTART;TZID=Asia/Shanghai:20260907T085500")
                .count(),
            1
        );
        assert_eq!(
            text.matches("DTEND;TZID=Asia/Shanghai:20260907T094000")
                .count(),
            1
        );

        // `beginNumber` 本身就超出节次表时同样截到末节（旧读侧这里是 continue，丢课）。
        let mut off_table = schedule();
        off_table.lessons[0].begin_number = 9;
        off_table.lessons[0].length = 2;
        let (text, events) = build_ics(&off_table, "课表").expect("应能导出");
        assert_eq!(events, 2);
        assert_eq!(
            text.matches("DTSTART;TZID=Asia/Shanghai:20260907T085500")
                .count(),
            1
        );
    }
}
