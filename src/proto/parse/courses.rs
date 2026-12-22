//! 课程列表页（`mooc2-ans/visit/courselistdata`）解析。

use scraper::ElementRef;

use super::{attr_or_text, parse_html, selector, text};
use crate::proto::endpoints;
use crate::proto::error::ProtoError;
use crate::proto::model::Course;

pub fn parse_courses(html: &str) -> Result<Vec<Course>, ProtoError> {
    let doc = parse_html(html, endpoints::COURSE_LIST.id)?;
    let mut courses: Vec<Course> = Vec::new();
    for link in doc.select(selector("a[href*=\"stucoursemiddle\"]")) {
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
            .find(|node| node.select(selector(".course-name")).next().is_some());
        let name = card
            .and_then(|node| node.select(selector(".course-name")).next())
            .map(|node| attr_or_text(node, "title"))
            .unwrap_or_default();
        let teacher = card
            .and_then(|node| node.select(selector("p.line2.color3")).next())
            .map(|node| attr_or_text(node, "title"))
            .or_else(|| {
                card.and_then(|node| node.select(selector("p.overHidden2")).next())
                    .map(text)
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

fn course_ids(href: &str) -> Option<(String, String, String)> {
    let query = href.split_once('?')?.1;
    let mut courseid = None;
    let mut clazzid = None;
    let mut cpi = None;
    for pair in query.split('&') {
        let Some((key, value)) = pair.split_once('=') else {
            continue;
        };
        match key {
            "courseid" => courseid = Some(value.to_owned()),
            "clazzid" => clazzid = Some(value.to_owned()),
            "cpi" => cpi = Some(value.to_owned()),
            _ => {}
        }
    }
    Some((courseid?, clazzid?, cpi?))
}
