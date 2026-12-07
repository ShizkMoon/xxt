//! 作答页（`mooc-ans/work/dowork`）解析。作业、章节测验、实验提交页共用这一个 parser。

use std::collections::HashMap;

use scraper::{ElementRef, Html};

use super::{clean_stem, collapse, first_text, number_after, parse_html, selector, text};
use crate::endpoints;
use crate::error::ProtoError;
use crate::model::{Attachment, DoworkPage, OptionItem, Question};

pub fn parse_dowork(html: &str) -> Result<DoworkPage, ProtoError> {
    let doc = parse_html(html, endpoints::DOWORK.id)?;
    let form = doc
        .select(&selector("form#submitForm"))
        .next()
        .ok_or_else(|| {
            ProtoError::drift(
                endpoints::DOWORK.id,
                "页面里没有 submitForm 表单（只读页或已截止）",
            )
        })?;
    let action = form
        .value()
        .attr("action")
        .filter(|v| !v.trim().is_empty())
        .ok_or_else(|| ProtoError::drift(endpoints::DOWORK.id, "submitForm 没有 action"))?;
    let title = first_text(doc.root_element(), "h2.mark_title")
        .ok_or_else(|| ProtoError::drift(endpoints::DOWORK.id, "没有 h2.mark_title 标题"))?;

    let answer_types = answer_type_hidden_inputs(&doc);
    let questions: Vec<Question> = doc
        .select(&selector("div.questionLi"))
        .enumerate()
        .map(|(i, node)| question(node, i as u32 + 1, &answer_types))
        .collect::<Result<_, _>>()?;
    if questions.is_empty() {
        return Err(ProtoError::drift(
            endpoints::DOWORK.id,
            "没有 div.questionLi 题目块",
        ));
    }

    let (declared_count, full_score) = info_numbers(&doc);
    Ok(DoworkPage {
        title,
        action_url: action.to_owned(),
        declared_count,
        full_score,
        window: answer_window(&doc),
        form_fields: form.select(&selector("input[name]")).count(),
        questions,
    })
}

fn question(
    node: ElementRef<'_>,
    number: u32,
    answer_types: &HashMap<String, String>,
) -> Result<Question, ProtoError> {
    let qid = node
        .value()
        .attr("id")
        .and_then(|id| id.strip_prefix("question"))
        .ok_or_else(|| ProtoError::drift(endpoints::DOWORK.id, "题目块没有 id=questionNNN"))?
        .to_owned();
    let h3 = node
        .select(&selector("h3.mark_name"))
        .next()
        .ok_or_else(|| ProtoError::drift(endpoints::DOWORK.id, format!("题目 {qid} 没有题干")))?;
    // 属性名在 HTML 解析后统一小写，所以查 `typename`；题干里的 span.colorShallow 作兜底。
    let kind = node
        .value()
        .attr("typename")
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
        .or_else(|| {
            first_text(node, "span.colorShallow")
                .map(|text| text.trim_matches(['(', ')', '（', '）']).trim().to_owned())
                .filter(|text| !text.is_empty())
        })
        .unwrap_or_default();
    Ok(Question {
        number,
        qid: qid.clone(),
        answer_type: answer_types.get(&qid).cloned().unwrap_or_default(),
        kind,
        stem: clean_stem(&text(h3)),
        options: choice_options(node),
        attachment: attachment(node),
    })
}

/// `input#answertype{qid}` 的 value，按 qid 建表。页面用隐藏域给题型代码，
/// 比题干里的题型名可靠（题型名有「其它, 30分」这类带分值的变体）。
fn answer_type_hidden_inputs(doc: &Html) -> HashMap<String, String> {
    doc.select(&selector("input[id^=answertype]"))
        .filter_map(|input| {
            let id = input.value().attr("id")?;
            let qid = id.strip_prefix("answertype")?;
            Some((qid.to_owned(), input.value().attr("value")?.to_owned()))
        })
        .collect()
}

/// 选择题的选项：`div.answerBg > span.num_option`（字母）+ `div.answer_p`（正文）。
fn choice_options(node: ElementRef<'_>) -> Vec<OptionItem> {
    node.select(&selector("div.answerBg"))
        .map(|option| OptionItem {
            letter: first_text(option, "span.num_option").unwrap_or_default(),
            text: first_text(option, "div.answer_p").unwrap_or_default(),
        })
        .collect()
}

fn attachment(node: ElementRef<'_>) -> Option<Attachment> {
    let iframe = node.select(&selector("iframe.attach-iframe")).next()?;
    let attr = iframe.value();
    Some(Attachment {
        objectid: attr.attr("objectid").unwrap_or_default().to_owned(),
        filename: attr.attr("filename").unwrap_or_default().to_owned(),
    })
}

fn info_numbers(doc: &Html) -> (Option<u32>, Option<u32>) {
    let mut count = None;
    let mut score = None;
    for span in doc.select(&selector("div.infoHead span")) {
        let t = text(span);
        count = count.or_else(|| number_after(&t, "题量"));
        score = score.or_else(|| number_after(&t, "满分"));
    }
    (count, score)
}

/// 作答时间窗。页面有两种写法：`作答时间: … 至 …`（限时作业）与
/// `作答开始时间: …`（不限时）。
fn answer_window(doc: &Html) -> Option<String> {
    doc.select(&selector("div.infoHead p"))
        .map(|p| collapse(text(p)))
        .find(|t| t.contains("作答"))
}
