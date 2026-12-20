//! 一门课的作业列表（`mooc1/mooc2/work/list`）解析。
//!
//! 每条作业是一个 `<li onclick="goTask(this);" data="详情页地址">`，标题在
//! `p.overHidden2`、状态在 `p.status`。列表页的签名（`workEnc`）与课程页的 `enc`
//! 不通用，签名失效时页面正文会明确写「没有此页面访问权限」——这一条必须当漂移报出来，
//! 否则用户看到的是一张空列表，而真正的原因是签名过期。
//!
//! 详情页地址自带课程/班级/作业三件套：`hw list` 的九键行要用 `workId`，
//! 从地址里取比再请求一次列表接口便宜。

use scraper::ElementRef;

use super::{parse_html, percent_decode, selector, text};
use crate::proto::endpoints;
use crate::proto::error::ProtoError;
use crate::proto::model::{HomeworkItem, HomeworkList, Progress};

const NO_ACCESS: &str = "没有此页面访问权限";

pub fn parse_homework_list(html: &str) -> Result<HomeworkList, ProtoError> {
    let doc = parse_html(html, endpoints::WORK_LIST.id)?;
    let body = super::body_text(&doc);
    if body.contains(NO_ACCESS) {
        return Err(ProtoError::drift(
            endpoints::WORK_LIST.id,
            "签名失效：页面提示「没有此页面访问权限」",
        ));
    }
    let items: Vec<HomeworkItem> = doc
        .select(&selector("li[onclick*=\"goTask\"]"))
        .filter_map(item)
        .collect();
    Ok(HomeworkList {
        progress: progress(&doc),
        items: items
            .into_iter()
            .enumerate()
            .map(|(i, mut item)| {
                item.index = i as u32 + 1;
                item
            })
            .collect(),
    })
}

fn item(node: ElementRef<'_>) -> Option<HomeworkItem> {
    let url = percent_decode(node.value().attr("data")?.trim());
    if !url.starts_with("http") {
        // 空地址或 javascript: 是「本次不开放」的占位行，取不了详情。
        return None;
    }
    let title = node
        .select(&selector("p.overHidden2"))
        .next()
        .map(text)
        .unwrap_or_default();
    let status = node
        .select(&selector("p.status"))
        .next()
        .map(text)
        .unwrap_or_default();
    Some(HomeworkItem {
        index: 0,
        title,
        status,
        course_id: query_param(&url, "courseid").unwrap_or_default(),
        class_id: query_param(&url, "classid").unwrap_or_default(),
        work_id: query_param(&url, "workid")
            .or_else(|| query_param(&url, "workId"))
            .unwrap_or_default(),
        url,
    })
}

/// `已完成任务点` 之外，列表页顶部还有一个 `N/M` 的进度：`<div class="workCount"><span>3/6</span></div>`。
/// 只认 `div.workCount` 里的 span：整页扫会把 `2026/9` 这类日期当成进度（旧读侧的
/// 正则靠 `</div></div>` 尾巴锁定同一个位置，选择器版的容器限定做同一件事）。
fn progress(doc: &scraper::Html) -> Option<Progress> {
    let scope = doc.select(&selector("div.workCount")).next()?;
    for span in scope.select(&selector("span")) {
        let raw = text(span);
        let Some((done, total)) = raw.split_once('/') else {
            continue;
        };
        let (Ok(done), Ok(total)) = (done.trim().parse::<u32>(), total.trim().parse::<u32>())
        else {
            continue;
        };
        return Some(Progress::new(done, total));
    }
    None
}

fn query_param(url: &str, key: &str) -> Option<String> {
    let query = url.split_once('?')?.1.split('#').next()?;
    for pair in query.split('&') {
        let Some((name, value)) = pair.split_once('=') else {
            continue;
        };
        if name.eq_ignore_ascii_case(key) {
            return Some(value.to_owned());
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn query_params_are_case_insensitive() {
        let url = "https://mooc1.chaoxing.com/mooc-ans/mooc2/work/task?courseId=23456789&classId=1122334&cpi=99&workId=777&answerId=0&enc=abc";
        assert_eq!(query_param(url, "courseid").as_deref(), Some("23456789"));
        assert_eq!(query_param(url, "classid").as_deref(), Some("1122334"));
        assert_eq!(query_param(url, "workid").as_deref(), Some("777"));
        assert_eq!(query_param(url, "missing"), None);
    }

    #[test]
    fn progress_comes_from_work_count_not_a_date_span() {
        // 日期在前也能对：`2026/9` 两边都是数字，只按 span 扫会先命中它。
        let page = r#"<html><body>
            <span>2026/9</span>
            <div class="workCount"><span>2/5</span></div>
        </body></html>"#;
        let list = parse_homework_list(page).expect("可解析");
        assert_eq!(list.progress, Some(Progress::new(2, 5)));
    }

    #[test]
    fn a_ratio_outside_work_count_is_not_progress() {
        let page = r#"<html><body><span>2026/9</span><span>3/6</span></body></html>"#;
        let list = parse_homework_list(page).expect("可解析");
        assert_eq!(list.progress, None);
    }
}
