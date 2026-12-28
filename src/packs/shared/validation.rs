//! 契约校验错误到运行时 KernelError 的统一映射。

use xxt_core::contract::v2::{AnswerError, ErrorCode, NextStep};

use crate::kernel::error::KernelError;

pub(crate) fn answer_error(err: AnswerError) -> KernelError {
    let code = err.code();
    let message = err.to_string();
    let details = match &err {
        AnswerError::DuplicateQid { qid }
        | AnswerError::UnknownQid { qid }
        | AnswerError::MissingQid { qid } => {
            serde_json::json!({ "qid": qid })
        }
        AnswerError::QuestionUnsupported {
            unsupported_count,
            raw_types,
            qids,
            truncated,
        } => serde_json::json!({
            "unsupported_count": unsupported_count,
            "raw_types": raw_types,
            "qids": qids,
            "truncated": truncated,
        }),
        AnswerError::InvalidQuestion { qid, reason } => {
            serde_json::json!({ "qid": qid, "reason": reason })
        }
        AnswerError::KindMismatch {
            qid,
            expected,
            actual,
        } => serde_json::json!({
            "qid": qid,
            "expected": expected,
            "actual": actual,
        }),
        AnswerError::InvalidAnswer { qid, field, reason } => {
            serde_json::json!({ "qid": qid, "field": field, "reason": reason })
        }
        AnswerError::ArtifactMissing { qid, field } => {
            serde_json::json!({ "qid": qid, "field": field })
        }
    };
    let hint = if code == ErrorCode::Unsupported {
        "题集含 v1 未支持的题型；不支持题无法提交，请移除后重试或等待后续版本"
    } else {
        "按 answer-set 契约修正 answers.json 中的缺失、重复、越界或非法项后重试"
    };
    KernelError::new(code, message)
        .with_details(details)
        .with_next(NextStep::Fix {
            hint: hint.to_string(),
        })
}
