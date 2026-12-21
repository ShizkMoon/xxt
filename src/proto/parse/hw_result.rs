//! 作业详情结果页（`mooc-ans/mooc2/work/task`）解析。

use scraper::{ElementRef, Html};

use super::{
    clean_stem, collapse, decimal_after, first_text, inline_text, number_after, parse_html,
    section_numbers, selector, split_option_letter, text,
};
use crate::proto::endpoints;
use crate::proto::error::ProtoError;
use crate::proto::model::{HwResultPage, OptionItem, ResultQuestion, Section};

/// 已批阅结果页才返回 `Some`。待批阅页（`evalview`）与只读题目页（`biz2`）有标题和
/// 题目块，却没有逐题得分或答案标记，返回 `Ok(None)`，由调用方报「尚未批阅」。
pub fn parse_hw_result(html: &str) -> Result<Option<HwResultPage>, ProtoError> {
    let doc = parse_html(html, endpoints::HW_RESULT.id)?;
    let title = first_text(doc.root_element(), "h2.mark_title")
        .ok_or_else(|| ProtoError::drift(endpoints::HW_RESULT.id, "没有 h2.mark_title 标题"))?;

    let question_nodes: Vec<ElementRef<'_>> = doc.select(&selector("div.questionLi")).collect();
    if question_nodes.is_empty() {
        return Err(ProtoError::drift(
            endpoints::HW_RESULT.id,
            "没有 div.questionLi 题目块",
        ));
    }
    // 先逐题解析以保留结构漂移检测，再判断页面是否带批阅标记。
    let questions: Vec<ResultQuestion> = question_nodes
        .into_iter()
        .enumerate()
        .map(|(i, node)| result_question(node, i as u32 + 1))
        .collect::<Result<_, _>>()?;
    if !has_grading_marks(&doc) {
        return Ok(None);
    }

    let mut declared_count = None;
    let mut full_score = None;
    for span in doc.select(&selector("div.infoHead span")) {
        let t = text(span);
        declared_count = declared_count.or_else(|| number_after(&t, "题量"));
        full_score = full_score.or_else(|| decimal_after(&t, "满分"));
    }
    let window = doc
        .select(&selector("div.infoHead p"))
        .map(|p| collapse(text(p)))
        .find(|t| t.contains("作答"));
    let sections = doc
        .select(&selector("h2.type_tit"))
        .map(|node| {
            let t = text(node);
            let (count, full_score) = section_numbers(&t);
            Section {
                title: t,
                count,
                full_score,
            }
        })
        .collect();

    Ok(Some(HwResultPage {
        title,
        declared_count,
        full_score,
        window,
        score: first_text(doc.root_element(), "span.resultNum").map(strip_score_suffix),
        sections,
        questions,
    }))
}

/// 至少一处逐题得分或非空正确答案才算已批阅；学生答案在批阅前就存在，不能当批阅标记。
fn has_grading_marks(doc: &Html) -> bool {
    doc.select(&selector("div.totalScore"))
        .any(|node| !text(node).is_empty())
        || doc
            .select(&selector(".rightAnswerContent"))
            .any(|node| !text(node).is_empty())
}

fn result_question(node: ElementRef<'_>, number: u32) -> Result<ResultQuestion, ProtoError> {
    let qid = node
        .value()
        .attr("id")
        .and_then(|id| id.strip_prefix("question"))
        .ok_or_else(|| ProtoError::drift(endpoints::HW_RESULT.id, "题目块没有 id=questionNNN"))?
        .to_owned();
    let h3 = node
        .select(&selector("h3.mark_name"))
        .next()
        .ok_or_else(|| {
            ProtoError::drift(endpoints::HW_RESULT.id, format!("题目 {qid} 没有题干"))
        })?;
    // 结果页没有 typeName 属性，题型只在 `(单选题)` 括注里。
    let kind = first_text(h3, "span.colorShallow")
        .map(|t| {
            t.trim_matches(|c: char| c == '(' || c == ')' || c.is_whitespace())
                .split(',')
                .next()
                .unwrap_or_default()
                .trim()
                .to_owned()
        })
        .unwrap_or_default();
    Ok(ResultQuestion {
        number,
        qid,
        kind,
        stem: clean_stem(&inline_text(h3)),
        options: lettered_options(node),
        my_answer: answer_text(
            node,
            ".stuAnswerContent",
            "dl.mark_fill:not(.colorGreen) dd",
        ),
        correct_answer: answer_text(node, ".rightAnswerContent", "dl.mark_fill.colorGreen dd"),
        score: first_text(node, "div.totalScore").map(strip_score_suffix),
    })
}

/// 题块内全部答案按文档顺序收集；多空以换行分隔，空位保留，不合并成一段。
///
/// 选择题答案在 `span.stuAnswerContent` / `span.rightAnswerContent`；
/// 填空题每空一个 `span.stuAnswerContent` / `dd.rightAnswerContent`；
/// 简答题没有这两个 class 时退回 `dl.mark_fill` 的 `dd`（学生答案在 colorDeep，
/// 正确答案在 colorGreen）。
fn answer_text(
    node: ElementRef<'_>,
    primary: &'static str,
    fallback: &'static str,
) -> Option<String> {
    let mut values: Vec<String> = node.select(&selector(primary)).map(inline_text).collect();
    if values.is_empty() {
        values = node.select(&selector(fallback)).map(inline_text).collect();
    }
    if values.is_empty() || values.iter().all(String::is_empty) {
        return None;
    }
    if values.len() == 1 {
        return values.pop();
    }
    Some(values.join("\n"))
}

/// `ul.mark_letter > li` 的条目形如 `A. irregularities`。
fn lettered_options(node: ElementRef<'_>) -> Vec<OptionItem> {
    node.select(&selector("ul.mark_letter li"))
        .map(|li| split_letter(&collapse(inline_text(li))))
        .collect()
}

fn split_letter(raw: &str) -> OptionItem {
    let (letter, text) = split_option_letter(raw);
    let label = letter.map(|letter| letter.to_string()).unwrap_or_default();
    OptionItem {
        key: label.clone(),
        label,
        text: text.trim().to_owned(),
    }
}

/// `4.3 分` / `65.1 分` → `4.3` / `65.1`。
fn strip_score_suffix(raw: String) -> String {
    raw.trim()
        .strip_suffix('分')
        .map(|s| s.trim().to_owned())
        .unwrap_or(raw.trim().to_owned())
}
