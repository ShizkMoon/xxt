//! 课程列表页（`mooc2-ans/visit/courselistdata`）解析。
//!
//! 每门课的卡片以 `stucoursemiddle?courseid=…&clazzid=…&cpi=…` 链接为锚点，课名在
//! 卡片内的 `.course-name[title]`，老师在同卡片的 `p.line2.color3[title]`（旧读侧
//! `client.py::parse_courses` 的取值口径，那里用「链接后 2500 字符」近似卡片范围，
//! 这里改用最近的祖先节点，等价且不受正文长度影响）。

use scraper::ElementRef;

use super::{parse_html, selector, text};
use crate::proto::endpoints;
use crate::proto::error::ProtoError;
use crate::proto::model::Course;

pub fn parse_courses(html: &str) -> Result<Vec<Course>, ProtoError> {
    let doc = parse_html(html, endpoints::COURSE_LIST.id)?;
    let mut courses: Vec<Course> = Vec::new();
    for link in doc.select(&selector("a[href*=\"stucoursemiddle\"]")) {
        let Some(href) = link.value().attr("href") else {
            continue;
        };
        let Some((courseid, clazzid, cpi)) = course_ids(href) else {
            continue;
        };
        if courses
            .iter()
            .any(|c| c.courseid == courseid && c.clazzid == clazzid && c.cpi == cpi)
        {
            continue;
        }
        let card = link
            .ancestors()
            .filter_map(ElementRef::wrap)
            .take(6)
            .find(|node| node.select(&selector(".course-name")).next().is_some());
        let name = card
            .and_then(|node| node.select(&selector(".course-name")).next())
            .map(|node| attr_or_text(node, "title"))
            .unwrap_or_default();
        let teacher = card
            .map(|node| {
                node.select(&selector("p.line2.color3"))
                    .next()
                    .map(|node| attr_or_text(node, "title"))
                    .or_else(|| {
                        node.select(&selector("p.overHidden2"))
                            .next()
                            .map(|n| text(n))
                    })
                    .unwrap_or_default()
            })
            .unwrap_or_default();
        courses.push(Course {
            name,
            teacher,
            courseid,
            clazzid,
            cpi,
        });
    }
    Ok(courses)
}

/// 从链接里取三件套。参数顺序在不同页面版本里会变，所以按名取值。
fn course_ids(href: &str) -> Option<(String, String, String)> {
    let query = href.split_once('?')?.1;
    let mut courseid = None;
    let mut clazzid = None;
    let mut cpi = None;
    for pair in query.split('&') {
        let Some((k, v)) = pair.split_once('=') else {
            continue;
        };
        match k {
            "courseid" => courseid = Some(v.to_owned()),
            "clazzid" => clazzid = Some(v.to_owned()),
            "cpi" => cpi = Some(v.to_owned()),
            _ => {}
        }
    }
    Some((courseid?, clazzid?, cpi?))
}

fn attr_or_text(node: ElementRef<'_>, attr: &str) -> String {
    node.value()
        .attr(attr)
        .map(str::trim)
        .filter(|v| !v.is_empty())
        .map(str::to_owned)
        .unwrap_or_else(|| text(node))
}
