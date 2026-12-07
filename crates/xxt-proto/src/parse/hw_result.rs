//! 作业详情结果页（`mooc-ans/mooc2/work/task`）解析。

use scraper::ElementRef;

use super::{
    clean_stem, collapse, first_text, number_after, parse_html, section_numbers, selector, text,
};
use crate::endpoints;
use crate::error::ProtoError;
use crate::model::{HwResultPage, OptionItem, ResultQuestion, Section};

pub fn parse_hw_result(html: &str) -> Result<HwResultPage, ProtoError> {
    let doc = parse_html(html, endpoints::HW_RESULT.id)?;
    let title = first_text(doc.root_element(), "h2.mark_title")
        .ok_or_else(|| ProtoError::drift(endpoints::HW_RESULT.id, "没有 h2.mark_title 标题"))?;

    let questions: Vec<ResultQuestion> = doc
        .select(&selector("div.questionLi"))
        .enumerate()
        .map(|(i, node)| result_question(node, i as u32 + 1))
        .collect::<Result<_, _>>()?;
    if questions.is_empty() {
        return Err(ProtoError::drift(
            endpoints::HW_RESULT.id,
            "没有 div.questionLi 题目块",
        ));
    }

    let mut declared_count = None;
    let mut full_score = None;
    for span in doc.select(&selector("div.infoHead span")) {
        let t = text(span);
        declared_count = declared_count.or_else(|| number_after(&t, "题量"));
        full_score = full_score.or_else(|| number_after(&t, "满分"));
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

    Ok(HwResultPage {
        title,
        declared_count,
        full_score,
        window,
        score: first_text(doc.root_element(), "span.resultNum").map(strip_score_suffix),
        sections,
        questions,
    })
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
        stem: clean_stem(&text(h3)),
        options: lettered_options(node),
        my_answer: first_text(node, "span.stuAnswerContent"),
        correct_answer: first_text(node, "span.rightAnswerContent"),
        score: first_text(node, "div.totalScore").map(strip_score_suffix),
    })
}

/// `ul.mark_letter > li` 的条目形如 `A. irregularities`。
fn lettered_options(node: ElementRef<'_>) -> Vec<OptionItem> {
    node.select(&selector("ul.mark_letter li"))
        .map(|li| split_letter(&collapse(text(li))))
        .collect()
}

fn split_letter(raw: &str) -> OptionItem {
    let mut chars = raw.chars();
    if let Some(first) = chars.next() {
        if first.is_ascii_uppercase() {
            let rest = chars.as_str();
            let rest = rest
                .strip_prefix('.')
                .or_else(|| rest.strip_prefix('、'))
                .or_else(|| rest.strip_prefix('．'));
            if let Some(rest) = rest {
                return OptionItem {
                    letter: first.to_string(),
                    text: rest.trim().to_owned(),
                };
            }
        }
    }
    OptionItem {
        letter: String::new(),
        text: raw.to_owned(),
    }
}

/// `4.3 分` / `65.1 分` → `4.3` / `65.1`。
fn strip_score_suffix(raw: String) -> String {
    raw.trim()
        .strip_suffix('分')
        .map(|s| s.trim().to_owned())
        .unwrap_or(raw.trim().to_owned())
}
