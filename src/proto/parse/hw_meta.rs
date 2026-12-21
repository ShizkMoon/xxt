//! 作业详情页（`mooc-ans/mooc2/work/task`）上的标量：题量、满分、作答时间窗、得分。
//!
//! 与 `hw_result::parse_hw_result` 的分工：那个要求有题目块（交卷后的逐题结果），
//! 这个只要页面抬头那行字。**未交的作业没有作答内容**，题量/满分/时间窗照样在，
//! `hw info` 与截止看板要的正是这几项，拿「必须有题目块」的 parser 去解析未交作业
//! 只会得到漂移。
//!
//! 页面抬头是「作业详情 题量: 1 满分: 100 作答时间: 06-21 18:51 至 07-01 18:51」，
//! 全新版本里各字段之间的标签文案不稳定，所以按标签取其后一小段，而不是按位置切。

use super::{body_text, parse_html};
use crate::proto::endpoints;
use crate::proto::error::ProtoError;
use crate::proto::model::HomeworkMeta;

/// 时间窗里可能出现的字符：日期、钟点、分隔与「至」。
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

/// `作答时间: 06-21 18:51 至 07-01 18:51` → （开始，截止）。
/// 只有开始时间（还能提交但没截止）时，截止为 None。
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

/// 头顶 `作业详情` 之后的标题：取最后一个 `作业详情` 到 `题量` 之间的文字。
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

/// `智能分析 12.5 分` / `得分: 88 分`。取不到就是 None，不猜 0 分。
/// 数字必须紧跟标签（只允许冒号与空白），且后面有「分」：题干正文里的
/// 「学生成绩必须在0-100分之间」不能被当成得分。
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
