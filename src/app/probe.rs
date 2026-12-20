//! M1 刷课协议探针（roadmap §3）：一次调用一行 JSONL，一行一次上报。
//!
//! 两条路径共用一个形状：
//! - 回放（`--replay <dir>`）：从 `tests/fixtures/multimedia_log/` 读采集响应，零网络。
//! - 真账号：读课程目录与任务卡定位 `objectId`（读请求不限），只往 `multimedia/log`
//!   一个端点写；撞 9010 或非 200 立刻停手并交 `ProbeHalt`（退出码 3，§12.3）。
//!
//! 预算与节奏都在这里：`MAX_JUMPS` 是单次调用的硬上限（当日总预算 10 跳由操作者
//! 按 `--variants` 分批控制），相邻两跳之间按 `uniform(30,90)s` 重掷（D9）。

use std::fmt;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use crate::proto::endpoints::{self, media_status_url, MediaLogPrefix};
use crate::proto::media::{parse_media_status, parse_report, Report};
use crate::proto::model::Course;
use crate::proto::session::{params as query, Session};
use crate::proto::transport::{is_antispider_response, Method, Request};
use anyhow::{bail, Context, Result};
use serde::Serialize;

use crate::app::{account, App, TransportChoice};

/// 单次调用的跳数上限（§12.3：真账号探针总预算 10 跳，一次调用不许把它一次性打光）。
pub const MAX_JUMPS: usize = 10;

/// 默认报告路径：`--report` 缺省时读写这里，`--resume-check` 也从这里取服务端 playTime。
pub const DEFAULT_REPORT: &str = "out/m1-isdrag.jsonl";

/// 一行 JSONL。字段顺序与 roadmap §3 的示例一致。
#[derive(Debug, Clone, Serialize)]
pub struct Row {
    /// 回显输入组合，`isdrag=N,prefix=<前缀名>`。
    pub variant: String,
    pub status: u16,
    #[serde(rename = "isPassed")]
    pub is_passed: bool,
    #[serde(rename = "playTime")]
    pub play_time: u32,
    pub dur: u32,
    pub enc: String,
}

/// 探针停跑：非 200 或响应含 9010。退出码 3（映射在 src/cli/exit.rs 的 `ExitCode::of`），
/// 当天不再跑真账号（§12.3）。
#[derive(Debug)]
pub struct ProbeHalt {
    pub status: u16,
    pub detail: String,
}

impl fmt::Display for ProbeHalt {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "探针停跑（HTTP {}）：{}", self.status, self.detail)
    }
}

impl std::error::Error for ProbeHalt {}

/// 探针的全部开关。CLI 负责把字符串解析成这里的两组枚举值。
#[derive(Debug, Clone)]
pub struct ProbeOptions {
    pub variants: Vec<u8>,
    pub prefixes: Vec<MediaLogPrefix>,
    pub once: bool,
    pub jumps: u8,
    pub report: Option<PathBuf>,
    pub course: Option<CourseRef>,
    pub object: Option<String>,
    pub job: Option<String>,
    pub knowledge: Option<String>,
    pub scan_max: u8,
    /// 首跳 playingTime 覆盖值；`None` 时续报告最后一行的服务端 playTime。
    pub start: Option<u32>,
    /// 回放的时长兜底：采集响应里没有 `duration` 时用它。
    pub duration: Option<u32>,
}

impl ProbeOptions {
    /// 本次调用要打的跳数。`--once` 每个组合只打一跳。
    pub fn planned_jumps(&self) -> usize {
        let per_combo = if self.once {
            1
        } else {
            usize::from(self.jumps)
        };
        self.variants.len() * self.prefixes.len() * per_combo
    }

    fn per_combo(&self) -> u8 {
        if self.once {
            1
        } else {
            self.jumps.max(1)
        }
    }

    /// 报告落点：`--report` 优先，缺省 `out/m1-isdrag.jsonl`。
    pub fn report_path(&self) -> PathBuf {
        self.report
            .clone()
            .unwrap_or_else(|| PathBuf::from(DEFAULT_REPORT))
    }
}

/// `--course <courseid>:<clazzid>`。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CourseRef {
    pub courseid: String,
    pub clazzid: String,
}

impl CourseRef {
    pub fn parse(text: &str) -> Result<Self> {
        let Some((courseid, clazzid)) = text.split_once(':') else {
            bail!("--course 写成 <courseid>:<clazzid>：{text}");
        };
        if courseid.is_empty() || clazzid.is_empty() {
            bail!("--course 的 courseid 与 clazzid 都不能为空：{text}");
        }
        Ok(Self {
            courseid: courseid.to_owned(),
            clazzid: clazzid.to_owned(),
        })
    }
}

/// `--variants isdrag=0,3,4`。
pub fn parse_variants(text: &str) -> Result<Vec<u8>> {
    let mut variants = Vec::new();
    for item in text.split(',') {
        let item = item.trim();
        // 列表只在第一项带 `isdrag=`（`--variants isdrag=0,3,4`），后面的裸数字同样收。
        let value = item.strip_prefix("isdrag=").unwrap_or(item);
        let isdrag: u8 = value
            .parse()
            .with_context(|| format!("--variants 里的 isdrag 不是数字：{item}"))?;
        if !variants.contains(&isdrag) {
            variants.push(isdrag);
        }
    }
    if variants.is_empty() {
        bail!("--variants 至少要有一个取值");
    }
    Ok(variants)
}

/// `--prefix mooc-ans,legacy`。
pub fn parse_prefixes(text: &str) -> Result<Vec<MediaLogPrefix>> {
    let mut prefixes = Vec::new();
    for item in text.split(',') {
        let item = item.trim();
        let prefix = MediaLogPrefix::parse(item).with_context(|| {
            format!(
                "--prefix 只认 {}：{item}",
                endpoints::MEDIA_LOG_PREFIXES
                    .iter()
                    .map(|p| p.name())
                    .collect::<Vec<_>>()
                    .join(",")
            )
        })?;
        if !prefixes.contains(&prefix) {
            prefixes.push(prefix);
        }
    }
    if prefixes.is_empty() {
        bail!("--prefix 至少要有一个取值");
    }
    Ok(prefixes)
}

/// 回放：按 `<前缀>__isdrag=<n>__jump=<k>__<status>.json` 读采集响应，零网络。
///
/// 回放没有账号，`enc` 用调用方给的 id（缺省全 `0`）对服务端回显的 playTime / duration
/// 复算，作用是锁住编码路径与字段形态；真值以真跳记录为准（docs/design/m1-spike.md）。
pub fn replay(dir: &Path, options: &ProbeOptions) -> Result<Vec<Row>> {
    let ids = ReplayIds::from(options);
    let mut rows = Vec::new();
    for &isdrag in &options.variants {
        for &prefix in &options.prefixes {
            for jump in 1..=options.per_combo() {
                let (status, body) = read_fixture(dir, prefix, isdrag, jump)?;
                let parsed = parse_report(&body, ids.duration_hint)?;
                // 服务端可以不回显进度：回放里没有「本轮发出去的秒数」，缺省记 0，
                // 并在 m1-spike.md 里写明这 6 行的 playTime 不代表真实播放位置。
                let play_time = parsed.play_time.unwrap_or(0);
                let report = Report {
                    clazz_id: &ids.clazzid,
                    course_id: &ids.courseid,
                    job_id: &ids.job,
                    object_id: &ids.object,
                    user_id: &ids.userid,
                    playing_secs: play_time,
                    duration_secs: parsed.duration,
                    isdrag,
                    other_info: "",
                };
                rows.push(Row {
                    variant: variant_name(isdrag, prefix),
                    status,
                    is_passed: parsed.is_passed,
                    play_time,
                    dur: parsed.duration,
                    enc: report.enc(),
                });
            }
        }
    }
    Ok(rows)
}

/// 回放用的 id 集合。给了 `--course/--object/--job` 就用真值，否则全 `0`。
struct ReplayIds {
    courseid: String,
    clazzid: String,
    job: String,
    object: String,
    userid: String,
    duration_hint: u32,
}

impl From<&ProbeOptions> for ReplayIds {
    fn from(options: &ProbeOptions) -> Self {
        let placeholder = || "0".to_owned();
        Self {
            courseid: options
                .course
                .as_ref()
                .map(|c| c.courseid.clone())
                .unwrap_or_else(placeholder),
            clazzid: options
                .course
                .as_ref()
                .map(|c| c.clazzid.clone())
                .unwrap_or_else(placeholder),
            job: options.job.clone().unwrap_or_else(placeholder),
            object: options.object.clone().unwrap_or_else(placeholder),
            userid: placeholder(),
            duration_hint: options.duration.unwrap_or(0),
        }
    }
}

/// 一个组合的一次采集：`<前缀>__isdrag=<n>__jump=<k>__<status>.json`。
/// 文件名里带状态码，body 保持服务端原文，两个事实都不丢。
fn read_fixture(dir: &Path, prefix: MediaLogPrefix, isdrag: u8, jump: u8) -> Result<(u16, String)> {
    let stem = format!("{}__isdrag={isdrag}__jump={jump}__", prefix.name());
    let mut found: Vec<PathBuf> = Vec::new();
    for entry in
        std::fs::read_dir(dir).with_context(|| format!("读采集目录失败：{}", dir.display()))?
    {
        let entry = entry?;
        let name = entry.file_name().to_string_lossy().into_owned();
        if name.starts_with(&stem) && name.ends_with(".json") {
            found.push(entry.path());
        }
    }
    found.sort();
    let path = match found.len() {
        0 => bail!(
            "采集目录里没有 {stem}*.json（回放要求每个组合都有采集响应）：{}",
            dir.display()
        ),
        1 => found.pop().expect("len == 1"),
        _ => bail!("采集文件重名，{stem}*.json 匹配到 {} 个", found.len()),
    };
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let status_text = name
        .rsplit("__")
        .next()
        .unwrap_or_default()
        .trim_end_matches(".json");
    let status: u16 = status_text
        .parse()
        .with_context(|| format!("采集文件名末尾不是状态码：{name}"))?;
    let body = std::fs::read_to_string(&path)
        .with_context(|| format!("读采集响应失败：{}", path.display()))?;
    Ok((status, body))
}

fn variant_name(isdrag: u8, prefix: MediaLogPrefix) -> String {
    format!("isdrag={isdrag},prefix={}", prefix.name())
}

/// 真账号探针：读请求定位任务卡，写请求只打 `multimedia/log`。
pub async fn live(app: &App, options: &ProbeOptions) -> Result<Vec<Row>> {
    let planned = options.planned_jumps();
    if planned == 0 {
        bail!("本次计划 0 跳：--jumps 至少 1");
    }
    if planned > MAX_JUMPS {
        bail!(
            "本次计划 {planned} 跳，超过单次上限 {MAX_JUMPS}（§12.3 总预算 10 跳），请拆成多次调用"
        );
    }
    let course = options
        .course
        .clone()
        .context("真账号模式需要 --course <courseid>:<clazzid>")?;
    let object = options
        .object
        .clone()
        .context("真账号模式需要 --object <objectid>")?;
    let job = options
        .job
        .clone()
        .context("真账号模式需要 --job <jobid>")?;

    let (_phone, mut session) = account::open_session(app)?;
    let profile = account::expect_logged_in(&mut session).await?;
    let cpi = resolve_cpi(&mut session, &profile, &course).await?;
    let attachment = locate(
        &mut session,
        &course,
        &cpi,
        &object,
        &job,
        options.knowledge.as_deref(),
        options.scan_max,
    )
    .await?;

    let referer = cards_url(&course, &cpi, &attachment.knowledge);
    let response = session
        .call_url(
            Method::Get,
            media_status_url(&object),
            query(&[("k", profile.fid.as_str()), ("flag", "normal")]),
            Some(referer.clone()),
        )
        .await?;
    let media = parse_media_status(&response.body)?;
    if media.status != "success" {
        bail!(
            "媒体元数据状态不是 success（{}），该任务点当前不可上报：{}",
            media.status,
            object
        );
    }
    let duration = if media.duration_secs > 0 {
        media.duration_secs
    } else {
        attachment.duration_secs
    };
    if duration == 0 {
        bail!("时长取不到（ananas/status 与任务卡都是 0），无法构造 enc：{object}");
    }

    let mut next_play = match options.start {
        Some(start) => start,
        None => resume_play_time(&options.report_path())?.unwrap_or(0),
    };
    let mut rows = Vec::new();
    let mut sent_any = false;
    for &isdrag in &options.variants {
        for &prefix in &options.prefixes {
            for jump in 1..=options.per_combo() {
                if sent_any {
                    // 每跳重掷一次 uniform(30,90)s（D9），等待的长度同时是下一跳的进度增量。
                    let wait = crate::engine::hop_wait(rand::random::<f64>());
                    tokio::time::sleep(wait).await;
                    next_play += u32::try_from(wait.as_secs()).unwrap_or(u32::MAX);
                }
                let report = Report {
                    clazz_id: &course.clazzid,
                    course_id: &course.courseid,
                    job_id: &job,
                    object_id: &object,
                    user_id: &profile.uid,
                    playing_secs: next_play,
                    duration_secs: duration,
                    isdrag,
                    other_info: &attachment.other_info,
                };
                let enc = report.enc();
                let request = Request {
                    method: Method::Get,
                    url: prefix.url(&cpi, &media.dtoken),
                    query: report.params(now_ms()),
                    form: Vec::new(),
                    referer: Some(referer.clone()),
                    cookies: Vec::new(),
                };
                let response = session.send_once(request).await?;
                if response.status != 200 {
                    return Err(halt(
                        &response,
                        &format!("第 {jump} 跳 HTTP {}", response.status),
                    ));
                }
                if is_antispider_response(&response) {
                    return Err(halt(&response, "响应命中 9010 / antispider"));
                }
                let parsed = parse_report(&response.body, duration)?;
                // 服务端不回显进度时以本轮发出的秒数为准（resume 与「严格递增」都靠它）。
                let play_time = parsed.play_time.unwrap_or(next_play);
                sent_any = true;
                tracing::info!(
                    isdrag,
                    prefix = prefix.name(),
                    playing = next_play,
                    play_time,
                    is_passed = parsed.is_passed,
                    "上报成功"
                );
                rows.push(Row {
                    variant: variant_name(isdrag, prefix),
                    status: response.status,
                    is_passed: parsed.is_passed,
                    play_time,
                    dur: parsed.duration,
                    enc,
                });
                append_row(&options.report_path(), rows.last().expect("刚推入"))?;
                // 服务端回声优先：它比本地计数更可信，下一跳从两者较大者继续。
                next_play = next_play.max(play_time);
            }
        }
    }
    Ok(rows)
}

fn halt(response: &crate::proto::transport::Response, detail: &str) -> anyhow::Error {
    // 正文原样落盘：403/9010 页面只有全文才看得出是哪一层拦的，终端里留 200 字
    // 事后什么都查不到（2026-12-07 就吃了这个亏，见 docs/design/m1-spike.md）。
    let path = PathBuf::from(format!("out/halt-{}.html", response.status));
    let landed = std::fs::create_dir_all("out")
        .and_then(|()| std::fs::write(&path, &response.body))
        .map(|()| format!("全文 {}", path.display()))
        .unwrap_or_else(|err| format!("正文落盘失败：{err}"));
    let body: String = response.body.chars().take(200).collect();
    anyhow::Error::new(ProbeHalt {
        status: response.status,
        detail: format!("{detail}：{}（{landed}）", body.trim()),
    })
}

fn now_ms() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or_default()
}

/// `--resume-check` 的结果。`localCheckpoint` 在 M1 恒为 null：spike 不落 jobs 行，
/// 本地 checkpoint 的唯一来源 `jobs.checkpoint_secs` 由 M4 的引擎写入。
#[derive(Debug, Clone, Serialize)]
pub struct ResumeCheck {
    #[serde(rename = "serverPlayTime")]
    pub server_play_time: u32,
    #[serde(rename = "localCheckpoint")]
    pub local_checkpoint: Option<u32>,
    #[serde(rename = "startFrom")]
    pub start_from: u32,
}

pub fn resume_check(report: &Path) -> Result<ResumeCheck> {
    let server_play_time = resume_play_time(report)?.unwrap_or(0);
    let local_checkpoint: Option<u32> = None;
    let start_from = match local_checkpoint {
        Some(local) => server_play_time.max(local),
        None => server_play_time,
    };
    Ok(ResumeCheck {
        server_play_time,
        local_checkpoint,
        start_from,
    })
}

/// 报告里最后一行的 `playTime`，就是服务端最近一次回报的播放位置。
/// 文件不存在或一行都没有时返回 None（不是错误：第一次跑本来就没有报告）。
fn resume_play_time(report: &Path) -> Result<Option<u32>> {
    let text = match std::fs::read_to_string(report) {
        Ok(text) => text,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(err).with_context(|| format!("读报告失败：{}", report.display())),
    };
    let Some(last) = text.lines().rev().find(|line| !line.trim().is_empty()) else {
        return Ok(None);
    };
    let value: serde_json::Value =
        serde_json::from_str(last).with_context(|| format!("报告最后一行不是 JSON：{last}"))?;
    Ok(value
        .get("playTime")
        .and_then(serde_json::Value::as_u64)
        .map(|secs| u32::try_from(secs).unwrap_or(u32::MAX)))
}

/// 逐行追加到报告。父目录按需创建，`--report` 缺省时落 `out/m1-isdrag.jsonl`。
fn append_row(path: &Path, row: &Row) -> Result<()> {
    use std::io::Write as _;

    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent)
                .with_context(|| format!("建报告目录失败：{}", parent.display()))?;
        }
    }
    let mut file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .with_context(|| format!("打开报告失败：{}", path.display()))?;
    let line = serde_json::to_string(row).context("序列化报告行失败")?;
    writeln!(file, "{line}").with_context(|| format!("写报告失败：{}", path.display()))?;
    Ok(())
}

/// 覆盖写：回放模式一次给出全部行。
pub fn write_rows(path: &Path, rows: &[Row]) -> Result<()> {
    use std::io::Write as _;

    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent)
                .with_context(|| format!("建报告目录失败：{}", parent.display()))?;
        }
    }
    let mut file =
        std::fs::File::create(path).with_context(|| format!("创建报告失败：{}", path.display()))?;
    for row in rows {
        let line = serde_json::to_string(row).context("序列化报告行失败")?;
        writeln!(file, "{line}").with_context(|| format!("写报告失败：{}", path.display()))?;
    }
    Ok(())
}

/// 课程列表里找 `courseid + clazzid` 对应的 `cpi`。读请求不限（§12.3），
/// 顺带把 M0 的 courses 解析路径在真账号上跑了一遍。
async fn resolve_cpi(
    session: &mut Session<TransportChoice>,
    profile: &crate::proto::session::Profile,
    course: &CourseRef,
) -> Result<String> {
    let courses: Vec<Course> = session.courses(&profile.fid).await?;
    let found = courses.iter().find(|candidate| {
        candidate.courseid == course.courseid && candidate.clazzid == course.clazzid
    });
    match found {
        Some(found) => Ok(found.cpi.clone()),
        None => bail!(
            "课程列表里没有 {}:{}（共 {} 门）",
            course.courseid,
            course.clazzid,
            courses.len()
        ),
    }
}

/// 任务卡上的媒体条目：`otherInfo` 与总时长都取自这里，不自己拼。
#[derive(Debug, Clone, PartialEq, Eq)]
struct Attachment {
    knowledge: String,
    other_info: String,
    duration_secs: u32,
}

fn cards_url(course: &CourseRef, cpi: &str, knowledge: &str) -> String {
    format!(
        "{}?clazzid={}&courseid={}&knowledgeid={}&num=0&ut=s&cpi={}&v=20160407-3&mooc2=1",
        endpoints::KNOWLEDGE_CARDS.url,
        course.clazzid,
        course.courseid,
        knowledge,
        cpi
    )
}

async fn locate(
    session: &mut Session<TransportChoice>,
    course: &CourseRef,
    cpi: &str,
    object: &str,
    job: &str,
    knowledge: Option<&str>,
    scan_max: u8,
) -> Result<Attachment> {
    let candidates: Vec<String> = match knowledge {
        Some(knowledge) => vec![knowledge.to_owned()],
        None => {
            let response = session
                .call_url(
                    Method::Get,
                    endpoints::CHAPTER.url.to_owned(),
                    query(&[
                        ("courseid", course.courseid.as_str()),
                        ("clazzid", course.clazzid.as_str()),
                        ("vc", "1"),
                        ("cpi", cpi),
                    ]),
                    None,
                )
                .await?;
            chapter_knowledge_ids(&response.body)
                .into_iter()
                .take(usize::from(scan_max.max(1)))
                .collect()
        }
    };
    if candidates.is_empty() {
        bail!(
            "课程目录里没读到章节 id：{}:{}",
            course.courseid,
            course.clazzid
        );
    }
    for knowledge in candidates {
        let referer = cards_url(course, cpi, &knowledge);
        let response = session
            .call_url(
                Method::Get,
                endpoints::KNOWLEDGE_CARDS.url.to_owned(),
                query(&[
                    ("clazzid", course.clazzid.as_str()),
                    ("courseid", course.courseid.as_str()),
                    ("knowledgeid", knowledge.as_str()),
                    ("num", "0"),
                    ("ut", "s"),
                    ("cpi", cpi),
                    ("v", "20160407-3"),
                    ("mooc2", "1"),
                ]),
                Some(referer),
            )
            .await?;
        if let Some(attachment) = attachment_in_cards(&response.body, &knowledge, object, job)? {
            return Ok(attachment);
        }
    }
    bail!("前 {scan_max} 个章节的任务卡里没有 objectId {object}；用 --knowledge <id> 直接指定章节",)
}

/// 任务卡里找 `objectId` 匹配的媒体条目。`job` 必须与卡上一致：不一致说明调用方
/// 拿错了任务点，继续打只会污染另一条播放记录。
fn attachment_in_cards(
    html: &str,
    knowledge: &str,
    object: &str,
    job: &str,
) -> Result<Option<Attachment>> {
    let Some(json) = js_object_after(html, "mArg = ") else {
        return Ok(None);
    };
    let value: serde_json::Value = serde_json::from_str(json)
        .with_context(|| format!("任务卡 mArg 不是 JSON（knowledgeid {knowledge}）"))?;
    let Some(items) = value.get("attachments").and_then(|v| v.as_array()) else {
        return Ok(None);
    };
    for item in items {
        let Some(card_object) = item.get("objectId").and_then(|v| v.as_str()) else {
            continue;
        };
        if !card_object.eq_ignore_ascii_case(object) {
            continue;
        }
        let card_job = item
            .get("jobid")
            .and_then(|v| v.as_str())
            .unwrap_or_default();
        if !card_job.is_empty() && card_job != job {
            bail!("任务卡上的 jobid 是 {card_job}，与 --job {job} 不一致");
        }
        let other_info = item
            .get("otherInfo")
            .and_then(|v| v.as_str())
            .unwrap_or_default();
        if other_info.is_empty() {
            bail!("任务卡缺 otherInfo（knowledgeid {knowledge}），上报串构造不出来");
        }
        let duration_secs = item
            .get("attDuration")
            .and_then(|v| v.as_u64())
            .or_else(|| {
                item.get("property")
                    .and_then(|p| p.get("duration"))
                    .and_then(|v| v.as_u64())
            })
            .unwrap_or_default();
        return Ok(Some(Attachment {
            knowledge: knowledge.to_owned(),
            other_info: other_info.to_owned(),
            duration_secs: u32::try_from(duration_secs).unwrap_or(u32::MAX),
        }));
    }
    Ok(None)
}

/// 章节目录页里 `toOld('courseid', 'knowledgeid', 'clazzid', 0)` 的第二个引号串。
fn chapter_knowledge_ids(html: &str) -> Vec<String> {
    let mut ids: Vec<String> = Vec::new();
    for call in html.split("toOld('").skip(1) {
        let head = match call.find(')') {
            Some(end) => &call[..end],
            None => continue,
        };
        let tokens: Vec<&str> = head.split('\'').map(str::trim).collect();
        // tokens = [courseid, ", ", knowledgeid, ", ", clazzid, ",0"]
        let Some(knowledge) = tokens.get(2) else {
            continue;
        };
        if knowledge.is_empty() || !knowledge.bytes().all(|b| b.is_ascii_digit()) {
            continue;
        }
        if !ids.iter().any(|seen| seen == knowledge) {
            ids.push((*knowledge).to_owned());
        }
    }
    ids
}

/// 从 `html` 里截出 `marker` 之后的第一个 JSON 对象（花括号配平，认字符串转义）。
/// 任务卡把 `mArg` 直接写成页面里的对象字面量，serde 只能吃它的截取结果。
fn js_object_after<'a>(html: &'a str, marker: &str) -> Option<&'a str> {
    // 页面里 `mArg` 先被写成空串再在 `try{}` 里赋值（`mArg = ""; try { mArg = {...} }`），
    // 所以只认「标记后面（可隔空白）紧跟 `{`」的那一次出现，否则会截到 try 的块。
    let (rest, open) = html.match_indices(marker).find_map(|(pos, pattern)| {
        let rest = &html[pos + pattern.len()..];
        let trimmed = rest.trim_start();
        trimmed
            .starts_with('{')
            .then(|| (rest, rest.len() - trimmed.len()))
    })?;
    let bytes = rest.as_bytes();
    let mut depth = 0usize;
    let mut in_string = false;
    let mut escaped = false;
    for (offset, byte) in bytes.iter().enumerate().skip(open) {
        let ch = *byte;
        if in_string {
            if escaped {
                escaped = false;
            } else if ch == b'\\' {
                escaped = true;
            } else if ch == b'"' {
                in_string = false;
            }
            continue;
        }
        match ch {
            b'"' => in_string = true,
            b'{' => depth += 1,
            b'}' => {
                depth = depth.saturating_sub(1);
                if depth == 0 {
                    return Some(&rest[open..=offset]);
                }
            }
            _ => {}
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn variants_parse_to_isdrag_list() {
        assert_eq!(parse_variants("isdrag=0,3,4").unwrap(), vec![0, 3, 4]);
        assert_eq!(parse_variants("isdrag=3,isdrag=3").unwrap(), vec![3]);
        // 只有首项带 `isdrag=` 也收，裸数字等价。
        assert_eq!(parse_variants("3").unwrap(), vec![3]);
        assert!(parse_variants("drag3").is_err());
        assert!(parse_variants("isdrag=").is_err());
    }

    #[test]
    fn prefixes_parse_to_two_forms_and_reject_unknown() {
        assert_eq!(
            parse_prefixes("mooc-ans,legacy").unwrap(),
            vec![MediaLogPrefix::MoocAns, MediaLogPrefix::Legacy]
        );
        assert!(parse_prefixes("mooc2").is_err());
    }

    #[test]
    fn chapter_ids_come_from_the_catalog_calls() {
        let html = r#"
            onclick="toOld('300000001', '1251125365', '300000002',0)"
            onclick="toOld('300000001', '1251125368', '300000002',0)"
            onclick="toOld('300000001', '1251125365', '300000002',0)"
            onclick="searchChapterListByName()"
        "#;
        assert_eq!(
            chapter_knowledge_ids(html),
            vec!["1251125365".to_owned(), "1251125368".to_owned()]
        );
    }

    #[test]
    fn cards_attachment_is_found_by_object_id() {
        let html = r#"<script>mArg = ""; try { mArg = {"attachments":[{"jobid":"j1","objectId":"ABC","otherInfo":"nodeId_1-cpi_2","attDuration":750}]}; } catch(e) {}</script>"#;
        let found = attachment_in_cards(html, "k1", "abc", "j1")
            .unwrap()
            .unwrap();
        assert_eq!(found.other_info, "nodeId_1-cpi_2");
        assert_eq!(found.duration_secs, 750);
        assert!(attachment_in_cards(html, "k1", "abc", "j2").is_err());
    }

    #[test]
    fn resume_check_reads_the_last_reported_play_time() {
        let dir = std::env::temp_dir().join(format!("xxt-probe-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("report.jsonl");
        std::fs::write(
            &path,
            "{\"variant\":\"isdrag=3,prefix=mooc-ans\",\"status\":200,\"isPassed\":false,\"playTime\":0,\"dur\":750,\"enc\":\"00\"}\n\
             {\"variant\":\"isdrag=3,prefix=mooc-ans\",\"status\":200,\"isPassed\":true,\"playTime\":58,\"dur\":750,\"enc\":\"00\"}\n",
        )
        .unwrap();
        let check = resume_check(&path).unwrap();
        assert_eq!(check.server_play_time, 58);
        assert_eq!(check.local_checkpoint, None);
        assert_eq!(check.start_from, 58);
        std::fs::remove_dir_all(&dir).ok();
    }
}
