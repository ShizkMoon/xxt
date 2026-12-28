//! 作答表单填充：原生题与组合题编码、文本转 HTML 与附件嵌入占位。
//!
//! 答案只在本模块内转成平台表单字段，函数不写库、不发请求、不记日志。

use std::collections::BTreeMap;

use xxt_core::contract::v2::{
    CompositeChildAnswer, ErrorCode, Question, QuestionSet, ValidatedAnswer, WriteQuestionSummary,
};

use crate::kernel::error::KernelError;
use crate::proto::model::SubmitForm;

pub(crate) fn fill_form(
    form: &SubmitForm,
    validated: &[ValidatedAnswer],
    question_set: &QuestionSet,
) -> Result<(SubmitForm, Vec<WriteQuestionSummary>), KernelError> {
    fill_form_inner(form, validated, question_set, &BTreeMap::new(), false)
}

/// 提交前填入答案并附加已完成上传的附件嵌入 HTML；缺少任一附件嵌入时失败关闭。
pub(crate) fn fill_form_with_embeds(
    form: &SubmitForm,
    validated: &[ValidatedAnswer],
    question_set: &QuestionSet,
    embeds: &BTreeMap<(String, u32), String>,
) -> Result<(SubmitForm, Vec<WriteQuestionSummary>), KernelError> {
    fill_form_inner(form, validated, question_set, embeds, true)
}

fn fill_form_inner(
    form: &SubmitForm,
    validated: &[ValidatedAnswer],
    question_set: &QuestionSet,
    embeds: &BTreeMap<(String, u32), String>,
    require_embeds: bool,
) -> Result<(SubmitForm, Vec<WriteQuestionSummary>), KernelError> {
    let mut form = form.clone();
    let mut summaries = Vec::with_capacity(validated.len());
    for answer in validated {
        let qid = answer.qid();
        let slot = form
            .slots
            .iter()
            .find(|slot| slot.qid == qid)
            .cloned()
            .ok_or_else(|| {
                KernelError::new(
                    ErrorCode::ParseDrift,
                    format!("作答页缺少题 {qid} 的提交槽位"),
                )
            })?;
        let mut fields = Vec::new();
        match answer {
            ValidatedAnswer::Choice { option_keys, .. } => {
                let key = option_keys.first().ok_or_else(|| {
                    KernelError::new(
                        ErrorCode::ValidationFailed,
                        format!("题 {qid} 的单选题答案为空"),
                    )
                })?;
                let field = require_answer_field(&slot, qid)?;
                set_field(&mut form, &field, key)?;
                fields.push(field);
            }
            ValidatedAnswer::MultiChoice { option_keys, .. } => {
                let field = require_answer_field(&slot, qid)?;
                let mut keys = option_keys.clone();
                keys.sort();
                set_field(&mut form, &field, &keys.concat())?;
                fields.push(field);
            }
            ValidatedAnswer::Judge { value, .. } => {
                let field = require_answer_field(&slot, qid)?;
                set_field(&mut form, &field, if *value { "true" } else { "false" })?;
                fields.push(field);
            }
            ValidatedAnswer::Text {
                text, artifacts, ..
            } => {
                let field = require_answer_field(&slot, qid)?;
                let html =
                    render_text_with_artifacts(text, artifacts.len(), qid, embeds, require_embeds)?;
                set_field(&mut form, &field, &html)?;
                fields.push(field);
            }
            ValidatedAnswer::FillBlank { blanks, .. } => {
                let mut blanks = blanks.clone();
                blanks.sort_by_key(|blank| blank.index);
                if slot.editor_fields.is_empty() {
                    let raw = question_set
                        .questions
                        .iter()
                        .find(|question| question.qid == qid)
                        .map(|question| question.raw_answer_type);
                    if matches!(raw, Some(9 | 10)) {
                        return Err(KernelError::new(
                            ErrorCode::ParseDrift,
                            format!("作答页缺少题 {qid} 的多空编辑器字段"),
                        ));
                    }
                    let joined = blanks
                        .iter()
                        .map(|blank| blank.text.as_str())
                        .collect::<Vec<_>>()
                        .join("\n");
                    let field = require_answer_field(&slot, qid)?;
                    set_field(&mut form, &field, &render_text_html(&joined))?;
                    fields.push(field);
                } else {
                    for blank in &blanks {
                        let expected = format!("answerEditor{}{}", qid, blank.index);
                        let field = if slot.editor_fields.iter().any(|name| name == &expected) {
                            expected
                        } else {
                            return Err(KernelError::new(
                                ErrorCode::ParseDrift,
                                format!("作答页缺少题 {qid} 第 {} 空的提交字段", blank.index),
                            ));
                        };
                        set_field(&mut form, &field, &blank.text)?;
                        fields.push(field);
                    }
                }
            }
            ValidatedAnswer::Composite { answers, .. } => {
                let question = question_set
                    .questions
                    .iter()
                    .find(|question| question.qid == qid)
                    .ok_or_else(|| {
                        KernelError::new(
                            ErrorCode::ValidationFailed,
                            format!("题 {qid} 不在题目集中"),
                        )
                    })?;
                let encoded = encode_composite_answer(question, answers, embeds, require_embeds)?;
                let field = require_answer_field(&slot, qid)?;
                set_field(&mut form, &field, &encoded)?;
                fields.push(field);
            }
        }
        let number = question_set
            .questions
            .iter()
            .find(|question| question.qid == qid)
            .map(|question| question.number)
            .unwrap_or(1);
        summaries.push(WriteQuestionSummary {
            qid: qid.to_string(),
            number,
            kind: answer.kind().to_string(),
            fields,
        });
    }
    Ok((form, summaries))
}

/// 组合题 14/15/16/19：生成 `answer{父qid}` 的原生 JSON 字符串。
///
/// 形状与页面 `setReadComprehensionAnswer`（`biz-final-quiz.html:1873-1935`）一致：
/// 单个数组、单个对象，对象按页面子题顺序插入子题 qid，每项为
/// `{"type":<子题原码>,"answer":<编码>}`；0 为提交值字符串、1 为按字母序拼接的字符串、
/// 2 为 `[{"content":"<p>…</p>","name":"1"},…]`、3 为 JSON bool、4 为富文本 HTML
/// 字符串。JSON 由本函数按插入顺序拼装，不依赖 `serde_json::Map` 的键顺序；qid 与
/// 字符串值用 JSON 转义，表单 URL 编码交给提交层。
fn encode_composite_answer(
    question: &Question,
    answers: &std::collections::BTreeMap<String, CompositeChildAnswer>,
    embeds: &BTreeMap<(String, u32), String>,
    require_embeds: bool,
) -> Result<String, KernelError> {
    let mut out = String::from("[{");
    for (index, child) in question.children.iter().enumerate() {
        let value = answers.get(&child.qid).ok_or_else(|| {
            KernelError::new(
                ErrorCode::ValidationFailed,
                format!("组合题 {} 缺少子题 {} 的答案", question.qid, child.qid),
            )
        })?;
        if index > 0 {
            out.push(',');
        }
        let key = serde_json::to_string(&child.qid)
            .map_err(|err| KernelError::internal(format!("组合题子题 qid JSON 编码失败：{err}")))?;
        out.push_str(&key);
        out.push_str(":{\"type\":");
        out.push_str(&child.raw_answer_type.to_string());
        out.push_str(",\"answer\":");
        match (child.raw_answer_type, value) {
            (0, CompositeChildAnswer::Choice(option_key)) => {
                let encoded = serde_json::to_string(option_key).map_err(|err| {
                    KernelError::internal(format!("组合题选项 JSON 编码失败：{err}"))
                })?;
                out.push_str(&encoded);
            }
            (1, CompositeChildAnswer::MultiChoice(option_keys)) => {
                let mut keys = option_keys.clone();
                keys.sort();
                let joined = keys.concat();
                let encoded = serde_json::to_string(&joined).map_err(|err| {
                    KernelError::internal(format!("组合题多选 JSON 编码失败：{err}"))
                })?;
                out.push_str(&encoded);
            }
            (2, CompositeChildAnswer::FillBlank(answer)) => {
                let blanks: Vec<serde_json::Value> = answer
                    .blanks
                    .iter()
                    .map(|blank| {
                        serde_json::json!({
                            "content": render_text_html(&blank.text),
                            "name": blank.index.to_string(),
                        })
                    })
                    .collect();
                let encoded = serde_json::to_string(&blanks).map_err(|err| {
                    KernelError::internal(format!("组合题填空 JSON 编码失败：{err}"))
                })?;
                out.push_str(&encoded);
            }
            (3, CompositeChildAnswer::Judge(value)) => {
                out.push_str(if *value { "true" } else { "false" });
            }
            (4, CompositeChildAnswer::Text(answer)) => {
                let artifact_count = answer.artifacts.as_deref().map_or(0, <[_]>::len);
                let owner = format!("{}/{}", question.qid, child.qid);
                let html = render_text_with_artifacts(
                    &answer.text,
                    artifact_count,
                    &owner,
                    embeds,
                    require_embeds,
                )?;
                let encoded = serde_json::to_string(&html).map_err(|err| {
                    KernelError::internal(format!("组合题文本 JSON 编码失败：{err}"))
                })?;
                out.push_str(&encoded);
            }
            _ => {
                return Err(KernelError::new(
                    ErrorCode::ValidationFailed,
                    format!(
                        "组合题 {} 子题 {} 的答案类型与原码 {} 不匹配",
                        question.qid, child.qid, child.raw_answer_type
                    ),
                ));
            }
        }
        out.push('}');
    }
    out.push_str("}]");
    Ok(out)
}

/// 文本答案按编辑器的 HTML 形状提交：每行一个 `<p>`，HTML 特殊字符转义。
/// 与参考 `wrap_text_answer` 一致；契约层仍只接受纯文本。
fn render_text_with_artifacts(
    text: &str,
    artifact_count: usize,
    owner: &str,
    embeds: &BTreeMap<(String, u32), String>,
    require_embeds: bool,
) -> Result<String, KernelError> {
    let mut out = render_text_html(text);
    for slot in 0..artifact_count {
        let key = (owner.to_string(), u32::try_from(slot).unwrap_or(u32::MAX));
        match embeds.get(&key) {
            Some(embed) => out.push_str(embed),
            None if require_embeds => {
                return Err(KernelError::new(
                    ErrorCode::Internal,
                    format!("题 {owner} 的附件 {slot} 缺少上传嵌入结果"),
                ));
            }
            None => {}
        }
    }
    Ok(out)
}

pub(super) fn render_text_html(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for line in text.split(['\n', '\r']) {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        out.push_str("<p>");
        escape_html_into(line, &mut out);
        out.push_str("</p>");
    }
    out
}

pub(super) fn escape_html_into(text: &str, out: &mut String) {
    for ch in text.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#x27;"),
            _ => out.push(ch),
        }
    }
}

fn require_answer_field(
    slot: &crate::proto::model::AnswerSlot,
    qid: &str,
) -> Result<String, KernelError> {
    slot.answer_field.clone().ok_or_else(|| {
        KernelError::new(
            ErrorCode::ParseDrift,
            format!("作答页缺少题 {qid} 的 answer 字段"),
        )
    })
}

fn set_field(form: &mut SubmitForm, name: &str, value: &str) -> Result<(), KernelError> {
    let field = form
        .fields
        .iter_mut()
        .find(|field| field.name == name)
        .ok_or_else(|| {
            KernelError::new(ErrorCode::ParseDrift, format!("作答页表单缺少字段 {name}"))
        })?;
    field.value = value.to_string();
    Ok(())
}
