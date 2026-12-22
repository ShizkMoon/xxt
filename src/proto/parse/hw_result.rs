//! 作业详情结果页（`mooc-ans/mooc2/work/task`）解析。

use scraper::{ElementRef, Html};

use super::{
    answer_window, clean_stem, decimal_after, first_text, info_fields, inline_text,
    lettered_option, parse_html, question_qid, selector, strip_score_suffix, text,
};
use crate::proto::endpoints;
use crate::proto::error::ProtoError;
use crate::proto::model::{HwResultPage, OptionItem, ResultQuestion, Section};

pub fn parse_hw_result(html: &str) -> Result<Option<HwResultPage>, ProtoError> {
    let doc = parse_html(html, endpoints::HW_RESULT.id)?;
    let title = first_text(doc.root_element(), "h2.mark_title")
        .ok_or_else(|| ProtoError::drift(endpoints::HW_RESULT.id, "没有 h2.mark_title 标题"))?;

    let question_nodes: Vec<ElementRef<'_>> = doc.select(selector("div.questionLi")).collect();
    if question_nodes.is_empty() {
        return Err(ProtoError::drift(
            endpoints::HW_RESULT.id,
            "没有 div.questionLi 题目块",
        ));
    }
    let questions: Vec<ResultQuestion> = question_nodes
        .into_iter()
        .enumerate()
        .map(|(index, node)| result_question(node, index as u32 + 1))
        .collect::<Result<_, _>>()?;
    if !has_grading_marks(&doc) {
        return Ok(None);
    }

    let (declared_count, full_score) = info_fields(&doc, |raw| decimal_after(raw, "满分"));
    let sections = doc
        .select(selector("h2.type_tit"))
        .map(|node| {
            let title = text(node);
            let (count, full_score) = super::section_numbers(&title);
            Section {
                title,
                count,
                full_score,
            }
        })
        .collect();

    Ok(Some(HwResultPage {
        title,
        declared_count,
        full_score,
        window: answer_window(&doc),
        score: first_text(doc.root_element(), "span.resultNum").map(strip_score_suffix),
        sections,
        questions,
    }))
}

fn has_grading_marks(doc: &Html) -> bool {
    doc.select(selector("div.totalScore"))
        .any(|node| !text(node).is_empty())
        || doc
            .select(selector(".rightAnswerContent"))
            .any(|node| !text(node).is_empty())
}

fn result_question(node: ElementRef<'_>, number: u32) -> Result<ResultQuestion, ProtoError> {
    let qid = question_qid(node)
        .ok_or_else(|| ProtoError::drift(endpoints::HW_RESULT.id, "题目块没有 id=questionNNN"))?
        .to_owned();
    let h3 = super::find(node, "h3.mark_name").ok_or_else(|| {
        ProtoError::drift(endpoints::HW_RESULT.id, format!("题目 {qid} 没有题干"))
    })?;
    let kind = first_text(h3, "span.colorShallow")
        .map(|raw| {
            raw.trim_matches(|c: char| c == '(' || c == ')' || c.is_whitespace())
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

fn answer_text(
    node: ElementRef<'_>,
    primary: &'static str,
    fallback: &'static str,
) -> Option<String> {
    let mut values: Vec<String> = node.select(selector(primary)).map(inline_text).collect();
    if values.is_empty() {
        values = node.select(selector(fallback)).map(inline_text).collect();
    }
    if values.is_empty() || values.iter().all(String::is_empty) {
        return None;
    }
    if values.len() == 1 {
        return values.pop();
    }
    Some(values.join("\n"))
}

fn lettered_options(node: ElementRef<'_>) -> Vec<OptionItem> {
    node.select(selector("ul.mark_letter li"))
        .map(|li| lettered_option(&inline_text(li)))
        .collect()
}
