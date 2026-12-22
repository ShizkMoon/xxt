//! 一门课的作业列表（`mooc1/mooc2/work/list`）解析。

use scraper::ElementRef;

use super::{body_text, find, parse_html, percent_decode, selector, text};
use crate::proto::endpoints;
use crate::proto::error::ProtoError;
use crate::proto::model::{HomeworkItem, HomeworkList, Progress};

const NO_ACCESS: &str = "没有此页面访问权限";

pub fn parse_homework_list(html: &str) -> Result<HomeworkList, ProtoError> {
    let doc = parse_html(html, endpoints::WORK_LIST.id)?;
    if body_text(&doc).contains(NO_ACCESS) {
        return Err(ProtoError::drift(
            endpoints::WORK_LIST.id,
            "签名失效：页面提示「没有此页面访问权限」",
        ));
    }
    let items = doc
        .select(selector("li[onclick*=\"goTask\"]"))
        .filter_map(item)
        .enumerate()
        .map(|(index, mut item)| {
            item.index = index as u32 + 1;
            item
        })
        .collect();
    Ok(HomeworkList {
        progress: progress(&doc),
        items,
    })
}

fn item(node: ElementRef<'_>) -> Option<HomeworkItem> {
    let url = percent_decode(node.value().attr("data")?.trim());
    if !url.starts_with("http") {
        return None;
    }
    Some(HomeworkItem {
        index: 0,
        title: find(node, "p.overHidden2").map(text).unwrap_or_default(),
        status: find(node, "p.status").map(text).unwrap_or_default(),
        course_id: query_param(&url, "courseid").unwrap_or_default(),
        class_id: query_param(&url, "classid").unwrap_or_default(),
        work_id: query_param(&url, "workid")
            .or_else(|| query_param(&url, "workId"))
            .unwrap_or_default(),
        url,
    })
}

fn progress(doc: &scraper::Html) -> Option<Progress> {
    let scope = find(doc, "div.workCount")?;
    for span in scope.select(selector("span")) {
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
