//! 作答页提交表单解析：`#submitForm` 的 `name` 控件、每题一对的答案位、上传凭据。

use scraper::{ElementRef, Html};

use super::{attr, find, longest_qid_prefix, parse_html, selector, submit_form};
use crate::proto::endpoints;
use crate::proto::error::ProtoError;
use crate::proto::model::{AnswerSlot, FormField, SubmitForm, UploadContext};

pub fn parse_work_form(html: &str) -> Result<(SubmitForm, UploadContext), ProtoError> {
    let doc = parse_html(html, endpoints::DOWORK.id)?;
    parse_work_form_doc(&doc)
}

pub fn parse_work_form_doc(doc: &Html) -> Result<(SubmitForm, UploadContext), ProtoError> {
    let form = submit_form(doc)?;
    let action_url = attr(form, "action")
        .ok_or_else(|| ProtoError::drift(endpoints::DOWORK.id, "submitForm 没有 action"))?
        .to_owned();

    let mut fields = named_controls(form);
    let qids = answer_qids(&fields);
    let slots = answer_slots(&fields, &qids);
    let answerwqbid: String = qids.iter().flat_map(|qid| [qid.as_str(), ","]).collect();
    set_field(&mut fields, "answerwqbid", &answerwqbid)?;

    let work_times_enc = field_value(&fields, "workTimesEnc")
        .ok_or_else(|| ProtoError::drift(endpoints::DOWORK.id, "表单没有 workTimesEnc 字段"))?
        .to_owned();
    let page_enc = find(doc, "input#enc")
        .and_then(|input| input.value().attr("value"))
        .unwrap_or_default()
        .to_owned();
    let upload = upload_context(doc)?;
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

fn named_controls(form: ElementRef<'_>) -> Vec<FormField> {
    form.select(selector("input[name], textarea[name]"))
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

fn answer_qids(fields: &[FormField]) -> Vec<String> {
    fields
        .iter()
        .filter_map(|field| field.name.strip_prefix("answertype"))
        .filter(|qid| !qid.is_empty() && qid.bytes().all(|byte| byte.is_ascii_digit()))
        .map(str::to_owned)
        .collect()
}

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
            if let Some((index, _)) = longest_qid_prefix(rest, qids) {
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

fn upload_context(doc: &Html) -> Result<UploadContext, ProtoError> {
    let upload_enc = required_hidden(doc, "uploadEnc", "input#uploadEnc")?;
    let timestamp = required_hidden(doc, "uploadTimeStamp", "input#uploadTimeStamp")?;
    let timestamp_ms = timestamp.parse::<i64>().map_err(|_| {
        ProtoError::drift(
            endpoints::DOWORK.id,
            format!("uploadTimeStamp 不是毫秒整数：{timestamp}"),
        )
    })?;
    if timestamp_ms <= 0 {
        return Err(ProtoError::drift(
            endpoints::DOWORK.id,
            "uploadTimeStamp 不是正的毫秒时间戳",
        ));
    }
    let user_id = required_hidden(doc, "userId", "input#userId")?;
    let upload_type = required_hidden(doc, "uploadtype", "input#uploadtype")?;
    Ok(UploadContext {
        upload_enc,
        timestamp_ms,
        user_id,
        upload_type,
    })
}

fn required_hidden(doc: &Html, id: &str, css: &'static str) -> Result<String, ProtoError> {
    let value = find(doc, css)
        .map(|input| input.value().attr("value").unwrap_or_default().to_owned())
        .ok_or_else(|| {
            ProtoError::drift(
                endpoints::DOWORK.id,
                format!("页面没有 #{id} hidden（上传凭据缺失）"),
            )
        })?;
    if value.trim().is_empty() {
        return Err(ProtoError::drift(
            endpoints::DOWORK.id,
            format!("页面 #{id} hidden 值为空（上传凭据缺失）"),
        ));
    }
    Ok(value)
}
