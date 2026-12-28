//! 答案集校验、摘要与纯文本规则。

use super::*;

pub(super) fn hex_encode(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        let _ = write!(out, "{byte:02x}");
    }
    out
}

/// `artifacts` 省略与显式空数组语义相同：摘要前统一折叠为 `None`，保持旧答案摘要不变。
pub(super) fn normalize_empty_artifacts(text: &mut TextAnswer) {
    if text.artifacts.as_ref().is_some_and(Vec::is_empty) {
        text.artifacts = None;
    }
}

/// 答案包摘要：按 qid 排序、多选 option_keys 排序后取规范 JSON 的 sha256。
///
/// 同一组答案不因文件条目顺序、多选选项顺序、空 artifacts 的两种写法不同而改变业务键。
pub fn answer_set_digest(answer_set: &AnswerSet) -> String {
    let mut normalized = answer_set.clone();
    normalized
        .answers
        .sort_by(|left, right| left.qid.cmp(&right.qid));
    for answer in &mut normalized.answers {
        match &mut answer.response {
            AnswerResponse::Choice(choice) => choice.option_keys.sort(),
            AnswerResponse::MultiChoice(choice) => choice.option_keys.sort(),
            AnswerResponse::FillBlank(blank) => blank.blanks.sort_by_key(|item| item.index),
            AnswerResponse::Text(text) => normalize_empty_artifacts(text),
            AnswerResponse::Composite(composite) => {
                for child in composite.answers.values_mut() {
                    match child {
                        CompositeChildAnswer::MultiChoice(option_keys) => option_keys.sort(),
                        CompositeChildAnswer::FillBlank(blank) => {
                            blank.blanks.sort_by_key(|item| item.index);
                        }
                        CompositeChildAnswer::Text(text) => normalize_empty_artifacts(text),
                        CompositeChildAnswer::Choice(_) | CompositeChildAnswer::Judge(_) => {}
                    }
                }
            }
            AnswerResponse::Judge(_) => {}
        }
    }
    let canonical = crate::contract::v2::question_set::canonical_json(&normalized)
        .expect("AnswerSet must serialize to JSON");
    hex_encode(&Sha256::digest(canonical.as_bytes()))
}

macro_rules! qid_error {
    ($fn_name:ident, $variant:ident $(, $field:ident: $ty:ty)*) => {
        pub(super) fn $fn_name(qid: &str $(, $field: $ty)*) -> AnswerError {
            AnswerError::$variant { qid: qid.into() $(, $field)* }
        }
    };
}

qid_error!(duplicate_qid, DuplicateQid);
qid_error!(unknown_qid, UnknownQid);
qid_error!(missing_qid, MissingQid);
qid_error!(invalid_question, InvalidQuestion, reason: &'static str);
qid_error!(artifact_missing, ArtifactMissing, field: &'static str);
qid_error!(invalid_answer, InvalidAnswer, field: &'static str, reason: &'static str);

/// 校验答案包：unsupported 题集优先拦下；随后检查 qid 完整性并逐题强类型校验。
///
/// 返回的 `Vec<ValidatedAnswer>` 按题集题目顺序排列；任何错误都不回显答案文本。
pub fn validate_answers(
    question_set: &QuestionSet,
    answer_set: &AnswerSet,
) -> Result<Vec<ValidatedAnswer>, AnswerError> {
    validate_answers_with(question_set, answer_set, &LocalArtifactResolver)
}

/// 用指定解析器校验答案包：附件来源解析与来源隔离由解析器负责。
pub fn validate_answers_with(
    question_set: &QuestionSet,
    answer_set: &AnswerSet,
    resolver: &dyn ArtifactResolver,
) -> Result<Vec<ValidatedAnswer>, AnswerError> {
    if let Some(summary) = unsupported_summary(question_set) {
        return Err(AnswerError::QuestionUnsupported {
            unsupported_count: summary.unsupported_count,
            raw_types: summary.raw_types,
            qids: summary.qids,
            truncated: summary.truncated,
        });
    }

    let mut questions_by_qid: HashMap<&str, &Question> = HashMap::new();
    for question in &question_set.questions {
        if questions_by_qid
            .insert(question.qid.as_str(), question)
            .is_some()
        {
            return Err(invalid_question(
                question.qid.as_str(),
                "duplicate question qid",
            ));
        }
    }

    let mut seen_answers: HashSet<&str> = HashSet::new();
    for answer in &answer_set.answers {
        if !seen_answers.insert(answer.qid.as_str()) {
            return Err(duplicate_qid(&answer.qid));
        }
    }

    let mut answers_by_qid: HashMap<&str, &Answer> = HashMap::new();
    for answer in &answer_set.answers {
        if !questions_by_qid.contains_key(answer.qid.as_str()) {
            return Err(unknown_qid(&answer.qid));
        }
        answers_by_qid.insert(answer.qid.as_str(), answer);
    }

    for question in &question_set.questions {
        if !answers_by_qid.contains_key(question.qid.as_str()) {
            return Err(missing_qid(&question.qid));
        }
    }

    let mut validated = Vec::with_capacity(question_set.questions.len());
    for question in &question_set.questions {
        let answer = answers_by_qid
            .get(question.qid.as_str())
            .expect("missing qid checked above");
        validated.push(validate_one(question, answer, resolver)?);
    }
    Ok(validated)
}

pub(super) fn validate_one(
    question: &Question,
    answer: &Answer,
    resolver: &dyn ArtifactResolver,
) -> Result<ValidatedAnswer, AnswerError> {
    let qid = question.qid.as_str();
    let invalid = |reason| invalid_question(qid, reason);
    if response_kind_for_raw_answer_type(question.raw_answer_type).is_some() {
        if !response_matches_raw_answer_type(question.raw_answer_type, &question.response) {
            return Err(invalid("response does not match raw_answer_type"));
        }
    } else if !is_enabled_raw_answer_type(question.raw_answer_type) {
        return Err(invalid("unsupported question was not rejected"));
    }

    match (&question.response, &answer.response) {
        (QuestionResponse::Choice { options }, AnswerResponse::Choice(payload)) => {
            validate_option_keys(qid, options, &payload.option_keys, true)?;
            Ok(ValidatedAnswer::Choice {
                qid: qid.to_owned(),
                option_keys: payload.option_keys.clone(),
            })
        }
        (QuestionResponse::MultiChoice { options }, AnswerResponse::MultiChoice(payload)) => {
            validate_option_keys(qid, options, &payload.option_keys, false)?;
            Ok(ValidatedAnswer::MultiChoice {
                qid: qid.to_owned(),
                option_keys: payload.option_keys.clone(),
            })
        }
        (QuestionResponse::FillBlank { blanks }, AnswerResponse::FillBlank(payload)) => {
            validate_fill_blank(qid, blanks, payload)?;
            Ok(ValidatedAnswer::FillBlank {
                qid: qid.to_owned(),
                blanks: payload.blanks.clone(),
            })
        }
        (QuestionResponse::Judge {}, AnswerResponse::Judge(payload)) => {
            Ok(ValidatedAnswer::Judge {
                qid: qid.to_owned(),
                value: payload.value,
            })
        }
        (QuestionResponse::Text { .. }, AnswerResponse::Text(payload)) => {
            validate_plain_text(&payload.text)
                .map_err(|err| invalid_answer(qid, "text.text", err.reason()))?;
            let artifacts = validate_artifacts(qid, payload.artifacts.as_deref(), resolver)?;
            Ok(ValidatedAnswer::Text {
                qid: qid.to_owned(),
                text: payload.text.clone(),
                artifacts,
            })
        }
        (QuestionResponse::Composite {}, AnswerResponse::Composite(payload)) => {
            validate_composite(qid, question, payload, resolver)
        }
        (response, answer_response) => Err(AnswerError::KindMismatch {
            qid: qid.to_owned(),
            expected: response.kind(),
            actual: answer_response.kind(),
        }),
    }
}

pub(super) fn validate_composite(
    qid: &str,
    question: &Question,
    payload: &CompositeAnswer,
    resolver: &dyn ArtifactResolver,
) -> Result<ValidatedAnswer, AnswerError> {
    if !composite_children_supported(&question.children) {
        return Err(invalid_question(
            qid,
            "composite children are missing or invalid",
        ));
    }
    let child_qids: HashSet<&str> = question
        .children
        .iter()
        .map(|child| child.qid.as_str())
        .collect();
    for child_qid in payload.answers.keys() {
        if !child_qids.contains(child_qid.as_str()) {
            return Err(unknown_qid(child_qid));
        }
    }
    for child in &question.children {
        if !payload.answers.contains_key(&child.qid) {
            return Err(missing_qid(&child.qid));
        }
    }
    for child in &question.children {
        validate_composite_child(child, &payload.answers[&child.qid], resolver)?;
    }
    Ok(ValidatedAnswer::Composite {
        qid: qid.to_owned(),
        answers: payload.answers.clone(),
    })
}

pub(super) fn validate_composite_child(
    child: &Question,
    value: &CompositeChildAnswer,
    resolver: &dyn ArtifactResolver,
) -> Result<(), AnswerError> {
    let qid = child.qid.as_str();
    match (&child.response, value) {
        (QuestionResponse::Choice { options }, CompositeChildAnswer::Choice(option_key)) => {
            validate_option_keys(qid, options, std::slice::from_ref(option_key), true)
        }
        (
            QuestionResponse::MultiChoice { options },
            CompositeChildAnswer::MultiChoice(option_keys),
        ) => validate_option_keys(qid, options, option_keys, false),
        (QuestionResponse::FillBlank { blanks }, CompositeChildAnswer::FillBlank(payload)) => {
            validate_fill_blank(qid, blanks, payload)
        }
        (QuestionResponse::Judge {}, CompositeChildAnswer::Judge(_)) => Ok(()),
        (QuestionResponse::Text { .. }, CompositeChildAnswer::Text(payload)) => {
            validate_plain_text(&payload.text)
                .map_err(|err| invalid_answer(qid, "text.text", err.reason()))?;
            validate_artifacts(qid, payload.artifacts.as_deref(), resolver)?;
            Ok(())
        }
        (response, value) => Err(AnswerError::KindMismatch {
            qid: qid.to_owned(),
            expected: response.kind(),
            actual: value.kind(),
        }),
    }
}

pub(super) fn validate_option_keys(
    qid: &str,
    options: &[QuestionOption],
    option_keys: &[String],
    exactly_one: bool,
) -> Result<(), AnswerError> {
    let field = if exactly_one {
        "choice.option_keys"
    } else {
        "multi_choice.option_keys"
    };
    let invalid = |reason| invalid_answer(qid, field, reason);
    if exactly_one {
        if option_keys.len() != 1 {
            return Err(invalid("must contain exactly one option key"));
        }
    } else {
        if option_keys.is_empty() {
            return Err(invalid("must contain at least one option key"));
        }
        let unique: HashSet<&str> = option_keys.iter().map(String::as_str).collect();
        if unique.len() != option_keys.len() {
            return Err(invalid("option keys must be unique"));
        }
    }

    let known: HashSet<&str> = options.iter().map(|option| option.key.as_str()).collect();
    for key in option_keys {
        if !known.contains(key.as_str()) {
            return Err(invalid("option key is not in the question options"));
        }
    }
    Ok(())
}

pub(super) fn validate_fill_blank(
    qid: &str,
    slots: &[BlankSlot],
    payload: &FillBlankAnswer,
) -> Result<(), AnswerError> {
    let invalid_q = |reason| invalid_question(qid, reason);
    let invalid = |reason| invalid_answer(qid, "fill_blank.blanks", reason);
    if slots.is_empty() {
        return Err(invalid_q("fill_blank question has no blank slots"));
    }
    if slots.len() > MAX_BLANK_SLOTS as usize {
        return Err(invalid_q("fill_blank question has too many blank slots"));
    }
    if !valid_blank_slots(slots) {
        return Err(invalid_q("blank slots must be contiguous from 1"));
    }
    if payload.blanks.len() != slots.len() {
        return Err(invalid("blank count does not match the question slots"));
    }
    for (slot, blank) in slots.iter().zip(&payload.blanks) {
        if blank.index != slot.index {
            return Err(invalid(
                "blank indices must match the question slots in order",
            ));
        }
        validate_plain_text(&blank.text).map_err(|err| invalid(err.reason()))?;
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// 附件校验（D59）
// ---------------------------------------------------------------------------
