//! 作业详情页（`mooc-ans/mooc2/work/task`）上的标量：题量、满分、作答时间窗、得分。

use super::{body_text, parse_html};
use crate::proto::endpoints;
use crate::proto::error::ProtoError;
use crate::proto::model::HomeworkMeta;

fn is_time_char(c: char) -> bool {
    c.is_ascii_digit() || c == '-' || c == ':' || c == ' ' || c == '至'
}

pub fn parse_homework_meta(html: &str) -> Result<HomeworkMeta, ProtoError> {
    let doc = parse_html(html, endpoints::HW_RESULT.id)?;
    let body = body_text(&doc);
    let question_count = super::number_after(&body, "题量");
    let full_score = super::number_after(&body, "满分");
    if question_count.is_none() && full_score.is_none() {
        return Err(ProtoError::drift(
            endpoints::HW_RESULT.id,
            "页面没有「题量」或「满分」，不是作业详情页",
        ));
    }
    let (start_time, deadline) = time_window(&body);
    Ok(HomeworkMeta {
        title: title(&body),
        question_count,
        full_score,
        start_time,
        deadline,
        score: score(&body),
    })
}

fn time_window(body: &str) -> (Option<String>, Option<String>) {
    let Some(rest) = body.split_once("作答时间").map(|(_, rest)| rest) else {
        return (None, None);
    };
    let raw: String = rest
        .trim_start_matches(|c: char| !c.is_ascii_digit())
        .chars()
        .take_while(|c| is_time_char(*c))
        .collect();
    let raw = raw.trim();
    if raw.is_empty() {
        return (None, None);
    }
    match raw.split_once('至') {
        Some((start, end)) => (
            Some(start.trim().to_owned()),
            Some(end.trim().to_owned()).filter(|end| !end.is_empty()),
        ),
        None => (Some(raw.to_owned()), None),
    }
}

fn title(body: &str) -> Option<String> {
    let before = body.rsplit_once("作业详情")?.1;
    let head = before
        .split_once("题量")
        .map(|(head, _)| head)
        .unwrap_or(before);
    let head = head
        .trim()
        .trim_matches(|c: char| c == ':' || c.is_whitespace());
    (!head.is_empty()).then(|| head.to_owned())
}

fn score(body: &str) -> Option<String> {
    for label in ["智能分析", "得分", "成绩", "总评"] {
        let mut rest = body;
        while let Some(pos) = rest.find(label) {
            let after = &rest[pos + label.len()..];
            let after =
                after.trim_start_matches(|c: char| c == ':' || c == '：' || c.is_whitespace());
            let digits: String = after
                .chars()
                .take_while(|c| c.is_ascii_digit() || *c == '.')
                .collect();
            if !digits.is_empty() && after[digits.len()..].trim_start().starts_with('分') {
                return Some(digits);
            }
            rest = after;
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    const PAGE: &str = r#"<html><body>
        <h2 class="mark_title">作业详情</h2>
        <div class="infoHead"><span>题量: 1</span><span>满分: 100</span>
        <p>作答时间: 06-21 18:51 至 07-01 18:51</p></div>
        <div class="resultNum">智能分析 12.5 分</div>
    </body></html>"#;

    #[test]
    fn meta_comes_from_the_head_line() {
        let meta = parse_homework_meta(PAGE).expect("可解析");
        assert_eq!(meta.question_count, Some(1));
        assert_eq!(meta.full_score, Some(100));
        assert_eq!(meta.start_time.as_deref(), Some("06-21 18:51"));
        assert_eq!(meta.deadline.as_deref(), Some("07-01 18:51"));
        assert_eq!(meta.score.as_deref(), Some("12.5"));
    }

    #[test]
    fn page_without_the_head_line_is_drift() {
        let error = parse_homework_meta("<html><body><p>未登录</p></body></html>")
            .expect_err("不是作业详情页");
        assert!(matches!(error, ProtoError::ParseDrift { .. }));
    }
}
