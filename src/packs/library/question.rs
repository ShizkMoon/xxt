//! 作答页 → `xxt.question-set/v1` 契约。
//!
//! 复用 B1 页面解析：隐藏 `answertype`、选项提交 `key` 与显示 `label` 分离、填空位、
//! 复合题子题与素材占位。只把 v2 启用的原码 `{0,1,2,3,4,6,19}` 归一为强类型响应
//! （19 为组合题，子题结构不合法的父题由契约判 `unsupported`）；其余一律 `unsupported`，
//! 保留子题结构但不猜测答案。
//! 输出不含 objectid、URL、字节、cookie 或隐藏表单。

use xxt_core::contract::v2::{
    candidate_for_raw_answer_type, normalize_response, AssetRole, ContentFormat, Question,
    QuestionAsset, QuestionOption, QuestionResponse, QuestionSet, QuestionSetVersion,
    RAW_ANSWER_TYPE_MISSING,
};

use crate::chaoxing::dowork::{DoworkPage, SkippedQuestion};
use crate::kernel::error::{ErrorCode, KernelError, NextStep};
use crate::proto::model::{
    kind_name, AssetRef as ProtoAsset, AssetRole as ProtoRole, OptionItem,
    Question as ProtoQuestion, Response as ProtoResponse,
};

pub fn build_question_set(page: Option<&DoworkPage>) -> Result<QuestionSet, KernelError> {
    let Some(page) = page else {
        return Ok(empty_set());
    };

    enum Slot<'a> {
        Parsed(&'a ProtoQuestion),
        Skipped(&'a SkippedQuestion),
    }

    impl Slot<'_> {
        fn number(&self) -> u32 {
            match self {
                Self::Parsed(question) => question.number,
                Self::Skipped(question) => question.number,
            }
        }
    }

    let mut slots: Vec<Slot<'_>> = page
        .questions
        .iter()
        .map(Slot::Parsed)
        .chain(page.skipped.iter().map(Slot::Skipped))
        .collect();
    slots.sort_by_key(Slot::number);

    let mut questions = Vec::with_capacity(slots.len());
    for slot in slots {
        match slot {
            Slot::Parsed(question) => {
                questions.push(convert_question(question, &page.assets)?);
            }
            Slot::Skipped(skipped) => {
                let raw = raw_code(&skipped.answer_type, &skipped.qid)?;
                let type_name = kind_name_of(&skipped.answer_type);
                let response = QuestionResponse::Unsupported {
                    raw_answer_type: raw,
                    type_name: type_name.clone(),
                    candidate: candidate_for_raw_answer_type(raw),
                };
                questions.push(Question {
                    qid: skipped.qid.clone(),
                    number: skipped.number,
                    raw_answer_type: raw,
                    type_name,
                    stem: String::new(),
                    response,
                    assets: assets_for(&page.assets, &skipped.qid),
                    children: Vec::new(),
                });
            }
        }
    }

    Ok(QuestionSet {
        schema_version: QuestionSetVersion,
        run_id: None,
        task_point_key: None,
        content_format: ContentFormat::PlainTextAssetRefsV1,
        questions,
    })
}

pub fn empty_set() -> QuestionSet {
    QuestionSet {
        schema_version: QuestionSetVersion,
        run_id: None,
        task_point_key: None,
        content_format: ContentFormat::PlainTextAssetRefsV1,
        questions: Vec::new(),
    }
}

fn convert_question(
    question: &ProtoQuestion,
    assets: &[ProtoAsset],
) -> Result<Question, KernelError> {
    let raw = raw_code(&question.answer_type, &question.qid)?;
    let type_name = type_name_of(question);
    let options = convert_options(&question.options);
    let blank_indices = blank_indices(raw, &question.response, &question.stem);
    let response = normalize_response(raw, &type_name, &options, &blank_indices);
    let children = question
        .children
        .iter()
        .map(convert_child)
        .collect::<Result<Vec<_>, _>>()?;
    Ok(Question {
        qid: question.qid.clone(),
        number: question.number,
        raw_answer_type: raw,
        type_name,
        stem: question.stem.clone(),
        response,
        assets: assets_for(assets, &question.qid),
        children,
    })
}

fn convert_child(question: &ProtoQuestion) -> Result<Question, KernelError> {
    let raw = raw_code(&question.answer_type, &question.qid)?;
    let type_name = type_name_of(question);
    let options = convert_options(&question.options);
    let blank_indices = blank_indices(raw, &question.response, &question.stem);
    let response = normalize_response(raw, &type_name, &options, &blank_indices);
    Ok(Question {
        qid: question.qid.clone(),
        number: question.number,
        raw_answer_type: raw,
        type_name,
        stem: question.stem.clone(),
        response,
        assets: Vec::new(),
        children: Vec::new(),
    })
}

fn raw_code(raw: &str, qid: &str) -> Result<i64, KernelError> {
    let cleaned = raw.trim();
    if cleaned.is_empty() {
        return Ok(RAW_ANSWER_TYPE_MISSING);
    }
    if !cleaned.bytes().all(|byte| byte.is_ascii_digit()) {
        return Err(KernelError::new(
            ErrorCode::ParseDrift,
            format!("题目 {qid} 的 answertype 不是数字码"),
        )
        .with_next(NextStep::Fix {
            hint: "稍后重试；若持续出现请更新 xxt 以适配平台页面".to_string(),
        }));
    }
    cleaned.parse::<i64>().map_err(|_| {
        KernelError::new(
            ErrorCode::ParseDrift,
            format!("题目 {qid} 的 answertype 超出整数范围"),
        )
    })
}

fn type_name_of(question: &ProtoQuestion) -> String {
    let name = question.kind.trim();
    if !name.is_empty() {
        return name.to_owned();
    }
    kind_name_of(&question.answer_type)
}

fn kind_name_of(raw: &str) -> String {
    kind_name(raw).unwrap_or("其它题").to_owned()
}

fn convert_options(options: &[OptionItem]) -> Vec<QuestionOption> {
    options
        .iter()
        .map(|option| QuestionOption {
            key: option.key.clone(),
            label: option.label.clone(),
            text: option.text.clone(),
        })
        .collect()
}

fn blank_indices(raw: i64, response: &ProtoResponse, stem: &str) -> Vec<u32> {
    if raw != 2 {
        return Vec::new();
    }
    let declared = match response {
        ProtoResponse::FillBlank { blanks } => *blanks,
        _ => None,
    };
    let count = declared.unwrap_or_else(|| max_blank_marker(stem));
    (1..=count).collect()
}

/// 页面的空位占位是 `【n】`；没有显式计数时从题面可见占位取最大编号。
fn max_blank_marker(stem: &str) -> u32 {
    let mut max = 0u32;
    let mut rest = stem;
    while let Some(start) = rest.find('【') {
        rest = &rest[start + '【'.len_utf8()..];
        let Some(end) = rest.find('】') else {
            break;
        };
        if let Ok(index) = rest[..end].trim().parse::<u32>() {
            max = max.max(index);
        }
        rest = &rest[end + '】'.len_utf8()..];
    }
    max
}

fn assets_for(assets: &[ProtoAsset], qid: &str) -> Vec<QuestionAsset> {
    assets
        .iter()
        .filter(|asset| asset.qid == qid)
        .map(|asset| QuestionAsset {
            id: asset.id.clone(),
            role: role_of(asset.role),
            qid: asset.qid.clone(),
            child_id: asset.child_id.clone(),
            option_key: asset.option_key.clone(),
        })
        .collect()
}

fn role_of(role: ProtoRole) -> AssetRole {
    match role {
        ProtoRole::StemImage => AssetRole::StemImage,
        ProtoRole::OptionImage => AssetRole::OptionImage,
        ProtoRole::Audio => AssetRole::Audio,
        ProtoRole::Attachment => AssetRole::Attachment,
    }
}
