//! 作答页提交表单解析：`#submitForm` 的 `name` 控件、每题一对的答案位、上传凭据。
//!
//! 两套采集都认：`biz-final-quiz.html`（章节测验，多一个 `uploadUid` hidden）与
//! `biz-dowork.html`（作业）。两者 DOM 同构，差别只在若干 extra hidden 的有无与
//! `workObj` 的值，所以这里不假设固定字段的位置，只按 DOM 顺序读 `name` 控件。
//!
//! 不解析题型、题干与选项：那是 `parse::dowork` 的事，本 parser 只回答「提交时发什么」。

use scraper::Html;

use super::{parse_html, selector};
use crate::proto::endpoints;
use crate::proto::error::ProtoError;
use crate::proto::model::{AnswerSlot, FormField, SubmitForm, UploadContext};

/// 表单与上传上下文一次解析完。两者在同一段 DOM 里，分两次解析只会多出「表单读到了、
/// `uploadEnc` 没读到」这种半成品状态。
pub fn parse_work_form(html: &str) -> Result<(SubmitForm, UploadContext), ProtoError> {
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
    let action_url = form
        .value()
        .attr("action")
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| ProtoError::drift(endpoints::DOWORK.id, "submitForm 没有 action"))?
        .to_owned();

    let mut fields = named_controls(&form);
    let qids = answer_qids(&fields);
    let slots = answer_slots(&fields, &qids);
    // 页面在提交前才把 qid 串填进 answerwqbid（`biz-final-quiz.html:2358`），这里提前填好：
    // 尾随逗号是页面原样（`:1996` 的 `"406606706,406606718,...,"`）。
    let answerwqbid = qids.iter().map(|qid| format!("{qid},")).collect::<String>();
    set_field(&mut fields, "answerwqbid", &answerwqbid)?;

    let work_times_enc = field_value(&fields, "workTimesEnc")
        .ok_or_else(|| ProtoError::drift(endpoints::DOWORK.id, "表单没有 workTimesEnc 字段"))?
        .to_owned();
    let page_enc = doc
        .select(&selector("input#enc"))
        .next()
        .and_then(|input| input.value().attr("value"))
        .unwrap_or_default()
        .to_owned();

    let upload = upload_context(&doc)?;
    Ok((
        SubmitForm {
            action_url,
            fields,
            work_times_enc,
            page_enc,
            slots,
        },
        upload,
    ))
}

/// 表单里所有带 name 的控件，按文档顺序。`input` 与 `textarea` 都在内：
/// 富文本编辑器的真实提交值在 `answerEditor{qid}{n}` 上，页面初始值由 JS 同步。
fn named_controls(form: &scraper::ElementRef<'_>) -> Vec<FormField> {
    let controls = selector("input[name], textarea[name]");
    form.select(&controls)
        .filter_map(|control| {
            let element = control.value();
            let name = element.attr("name").unwrap_or_default().trim();
            if name.is_empty() {
                return None;
            }
            Some(FormField {
                name: name.to_owned(),
                value: element.attr("value").unwrap_or_default().to_owned(),
            })
        })
        .collect()
}

/// `answertype{qid}` 的 qid，按页面顺序。qid 是纯数字（`406606706`）；其余形状的
/// `answertype*` 不算题目，字段照样透传。
fn answer_qids(fields: &[FormField]) -> Vec<String> {
    fields
        .iter()
        .filter_map(|field| field.name.strip_prefix("answertype"))
        .filter(|qid| is_qid(qid))
        .map(str::to_owned)
        .collect()
}

fn is_qid(text: &str) -> bool {
    !text.is_empty() && text.chars().all(|c| c.is_ascii_digit())
}

/// 每题一个槽位：`answertype{qid}` 定义存在性，`answer{qid}` 填答案字段，
/// `answerEditor{qid}{n}` 按 n 升序填编辑器字段。
fn answer_slots(fields: &[FormField], qids: &[String]) -> Vec<AnswerSlot> {
    let mut slots: Vec<AnswerSlot> = qids
        .iter()
        .map(|qid| AnswerSlot {
            qid: qid.clone(),
            answer_type_field: format!("answertype{qid}"),
            answer_field: None,
            editor_fields: Vec::new(),
        })
        .collect();
    for field in fields {
        if field.name.starts_with("answertype") {
            continue;
        }
        if let Some(rest) = field.name.strip_prefix("answerEditor") {
            if let Some(index) = editor_owner(rest, qids) {
                slots[index].editor_fields.push(field.name.clone());
            }
            continue;
        }
        if let Some(rest) = field.name.strip_prefix("answer") {
            if let Some(index) = qids.iter().position(|qid| qid == rest) {
                slots[index].answer_field = Some(field.name.clone());
            }
        }
    }
    for slot in &mut slots {
        let prefix = format!("answerEditor{}", slot.qid);
        slot.editor_fields.sort_by_key(|name| {
            name.trim_start_matches(prefix.as_str())
                .parse::<u32>()
                .unwrap_or(u32::MAX)
        });
    }
    slots
}

/// `answerEditor` 之后剩下的 `{qid}{n}`：qid 取最长匹配，`n` 是剩下的纯数字。
/// 最长匹配是为了 `4066067` 与 `40660670` 同时存在时不切错。
fn editor_owner(rest: &str, qids: &[String]) -> Option<usize> {
    qids.iter()
        .enumerate()
        .filter(|(_, qid)| {
            rest.strip_prefix(qid.as_str())
                .is_some_and(|tail| !tail.is_empty() && tail.chars().all(|c| c.is_ascii_digit()))
        })
        .max_by_key(|(_, qid)| qid.len())
        .map(|(index, _)| index)
}

fn field_value<'a>(fields: &'a [FormField], name: &str) -> Option<&'a str> {
    fields
        .iter()
        .find(|field| field.name == name)
        .map(|field| field.value.as_str())
}

fn set_field(fields: &mut [FormField], name: &str, value: &str) -> Result<(), ProtoError> {
    let field = fields
        .iter_mut()
        .find(|field| field.name == name)
        .ok_or_else(|| ProtoError::drift(endpoints::DOWORK.id, format!("表单没有 {name} 字段")))?;
    field.value = value.to_owned();
    Ok(())
}

/// 上传凭据来自有 id 无 name 的 hidden（`biz-final-quiz.html:707-711`）。四个缺一不可：
/// 少任何一个都装不出 multipart 请求，早点报漂移比上传到一半才发现好。
fn upload_context(doc: &Html) -> Result<UploadContext, ProtoError> {
    let upload_enc = hidden_by_id(doc, "uploadEnc", "input#uploadEnc")?;
    let timestamp = hidden_by_id(doc, "uploadTimeStamp", "input#uploadTimeStamp")?;
    let timestamp_ms = timestamp.parse::<i64>().map_err(|_| {
        ProtoError::drift(
            endpoints::DOWORK.id,
            format!("uploadTimeStamp 不是毫秒整数：{timestamp}"),
        )
    })?;
    Ok(UploadContext {
        upload_enc,
        timestamp_ms,
        user_id: hidden_by_id(doc, "userId", "input#userId")?,
        upload_type: hidden_by_id(doc, "uploadtype", "input#uploadtype")?,
    })
}

fn hidden_by_id(doc: &Html, id: &str, css: &'static str) -> Result<String, ProtoError> {
    doc.select(&selector(css))
        .next()
        .map(|input| input.value().attr("value").unwrap_or_default().to_owned())
        .ok_or_else(|| {
            ProtoError::drift(
                endpoints::DOWORK.id,
                format!("页面没有 #{id} hidden（上传凭据缺失）"),
            )
        })
}
