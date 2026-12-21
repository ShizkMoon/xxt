//! 章节任务卡（`mooc-ans/knowledge/cards`）解析：`mArg = {...}` 里的 `attachments[]`。
//!
//! 页面把 `mArg` 先写成空串再在 `try{}` 里赋值（`mArg = ""; try { mArg = {...} }`），
//! 所以只认「标记后（可隔空白）紧跟 `{`」的那一次出现。字段读取照已取证的任务卡
//! 探针口径：`objectId`、`jobid`、`otherInfo`、`attDuration` /
//! `property.duration`；`property.module` 与 `isPassed` 作为可选判别/回查字段保留。

use serde_json::Value;

use crate::proto::endpoints;
use crate::proto::error::ProtoError;
use crate::proto::model::{CardAttachment, JobOutcome};

/// 解析任务卡页面。缺 `mArg`、JSON 非法或缺少 `attachments` 数组都按漂移报错：
/// 静默成空列表会把「页面改版 / 签名失效」伪装成「本章没有任务点」。
pub fn parse_knowledge_cards(html: &str) -> Result<Vec<CardAttachment>, ProtoError> {
    let endpoint = endpoints::KNOWLEDGE_CARDS.id;
    if html.trim().is_empty() {
        return Err(ProtoError::drift(endpoint, "空响应体"));
    }
    let Some(json) = extract_m_arg(html) else {
        return Err(ProtoError::drift(endpoint, "页面没有任务卡 mArg JSON"));
    };
    let value: Value = serde_json::from_str(json)
        .map_err(|err| ProtoError::drift(endpoint, format!("任务卡 mArg 不是合法 JSON：{err}")))?;
    let items = value
        .get("attachments")
        .and_then(Value::as_array)
        .ok_or_else(|| ProtoError::drift(endpoint, "任务卡 mArg 缺 attachments 数组"))?;
    Ok(items.iter().filter_map(attachment).collect())
}

/// 从页面截出 `marker` 之后第一个配平的 JSON 对象（认字符串转义）。
pub fn extract_m_arg(html: &str) -> Option<&str> {
    let marker = "mArg = ";
    let (rest, open) = html.match_indices(marker).find_map(|(pos, pattern)| {
        let rest = &html[pos + pattern.len()..];
        let trimmed = rest.trim_start();
        trimmed
            .starts_with('{')
            .then(|| (rest, rest.len() - trimmed.len()))
    })?;
    let bytes = rest.as_bytes();
    let mut depth = 0usize;
    let mut in_string = false;
    let mut escaped = false;
    for (offset, byte) in bytes.iter().enumerate().skip(open) {
        let ch = *byte;
        if in_string {
            if escaped {
                escaped = false;
            } else if ch == b'\\' {
                escaped = true;
            } else if ch == b'"' {
                in_string = false;
            }
            continue;
        }
        match ch {
            b'"' => in_string = true,
            b'{' => depth += 1,
            b'}' => {
                depth = depth.saturating_sub(1);
                if depth == 0 {
                    return Some(&rest[open..=offset]);
                }
            }
            _ => {}
        }
    }
    None
}

/// 解析文档/阅读任务点的完成上报响应。只有显式正向标志（`status`/`success`/`isPassed`
/// 为真或 `code` 为成功码）才返回 [`JobOutcome::Confirmed`]；`error` 非空、成功标志为假
/// 或 `code` 非成功码都按业务失败；非 JSON、非对象或没有正向标志（仅有 `msg`/`message`
/// 也一样）按响应漂移报错。
pub fn parse_job_response(body: &str, endpoint: &'static str) -> Result<JobOutcome, ProtoError> {
    let trimmed = body.trim();
    if trimmed.is_empty() {
        return Err(ProtoError::drift(endpoint, "空响应体"));
    }
    let value: Value = serde_json::from_str(trimmed).map_err(|err| {
        ProtoError::drift(endpoint, format!("任务点完成响应不是合法 JSON：{err}"))
    })?;
    let object = value
        .as_object()
        .ok_or_else(|| ProtoError::drift(endpoint, "任务点完成响应不是 JSON 对象"))?;

    if let Some(error) = object.get("error").filter(|value| truthy(value)) {
        return Ok(JobOutcome::Rejected {
            reason: format!("error={}", short_value(error)),
        });
    }

    let mut confirmed = false;
    for key in ["status", "success", "isPassed"] {
        let Some(value) = object.get(key) else {
            continue;
        };
        match truthiness(value) {
            Some(true) => confirmed = true,
            Some(false) => {
                return Ok(JobOutcome::Rejected {
                    reason: format!("{key}={}", short_value(value)),
                });
            }
            None => {
                return Err(ProtoError::drift(
                    endpoint,
                    format!("任务点完成响应的 {key} 不是可判定真假的值"),
                ));
            }
        }
    }
    if let Some(code) = object.get("code") {
        match code {
            Value::Number(number) if number.as_i64() == Some(0) || number.as_i64() == Some(200) => {
                confirmed = true;
            }
            Value::String(text) if matches!(text.trim(), "0" | "200" | "success" | "ok") => {
                confirmed = true
            }
            _ => {
                return Ok(JobOutcome::Rejected {
                    reason: format!("code={}", short_value(code)),
                });
            }
        }
    }

    if confirmed {
        return Ok(JobOutcome::Confirmed);
    }
    Err(ProtoError::drift(
        endpoint,
        "任务点完成响应缺少显式成功标志",
    ))
}

fn truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(flag) => *flag,
        Value::Number(number) => !matches!(number.as_i64(), Some(0)),
        Value::String(text) => {
            let trimmed = text.trim();
            !trimmed.is_empty()
                && !matches!(
                    trimmed.to_ascii_lowercase().as_str(),
                    "false" | "0" | "null"
                )
        }
        Value::Array(items) => !items.is_empty(),
        Value::Object(map) => !map.is_empty(),
    }
}

fn truthiness(value: &Value) -> Option<bool> {
    match value {
        Value::Bool(flag) => Some(*flag),
        Value::Number(number) => number.as_i64().map(|n| n != 0),
        Value::String(text) => match text.trim().to_ascii_lowercase().as_str() {
            "true" | "1" | "yes" | "ok" | "success" => Some(true),
            "false" | "0" | "no" => Some(false),
            _ => None,
        },
        _ => None,
    }
}

fn short_value(value: &Value) -> String {
    let text = match value {
        Value::String(text) => text.trim().to_owned(),
        other => other.to_string(),
    };
    text.chars().take(120).collect()
}

fn scalar_string(value: &Value) -> Option<String> {
    match value {
        Value::String(text) => {
            let trimmed = text.trim();
            (!trimmed.is_empty()).then(|| trimmed.to_owned())
        }
        Value::Number(number) => Some(number.to_string()),
        _ => None,
    }
}

fn bool_value(value: &Value) -> Option<bool> {
    match value {
        Value::Bool(flag) => Some(*flag),
        Value::Number(number) => number.as_i64().map(|n| n != 0),
        Value::String(text) => match text.trim().to_ascii_lowercase().as_str() {
            "true" | "1" => Some(true),
            "false" | "0" => Some(false),
            _ => None,
        },
        _ => None,
    }
}

fn attachment(item: &Value) -> Option<CardAttachment> {
    let object = item.as_object()?;
    let string = |key: &str| {
        object
            .get(key)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_owned)
    };
    let jobid = object.get("jobid").and_then(scalar_string);
    let jtoken = object.get("jtoken").and_then(scalar_string);
    let card_type = string("type").map(|value| value.to_ascii_lowercase());
    let job = object.get("job").and_then(bool_value);
    let property = object.get("property");
    let object_id = string("objectId").or_else(|| {
        property
            .and_then(|value| value.get("objectid"))
            .and_then(scalar_string)
    });
    let module = property
        .and_then(|value| value.get("module"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_ascii_lowercase);
    let property_read = property
        .and_then(|value| value.get("read"))
        .and_then(bool_value);
    let duration = object
        .get("attDuration")
        .and_then(Value::as_u64)
        .or_else(|| {
            property
                .and_then(|value| value.get("duration"))
                .and_then(Value::as_u64)
        })
        .map(|secs| u32::try_from(secs).unwrap_or(u32::MAX));
    let is_passed = object.get("isPassed").and_then(bool_value);
    let attachment = CardAttachment {
        object_id,
        jobid,
        other_info: string("otherInfo"),
        module,
        duration_secs: duration,
        is_passed,
        card_type,
        jtoken,
        job,
        property_read,
    };
    // 既没有 objectId/jobid 也没有 module 的条目不是任务点（例如纯文本附件占位）。
    if attachment.object_id.is_none() && attachment.jobid.is_none() && attachment.module.is_none() {
        return None;
    }
    Some(attachment)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cards_html(attachments: &str) -> String {
        format!(
            r#"<html><body><script>mArg = ""; try {{ mArg = {{"attachments":[{attachments}]}}; }} catch(e) {{}}</script></body></html>"#
        )
    }

    #[test]
    fn parses_document_reading_card_protocol_fields() {
        let html = cards_html(
            r#"{"type":"DOCUMENT","job":true,"jobid":"7001","jtoken":"jt-doc","otherInfo":"nodeId_1001-cpi_1","isPassed":false,"property":{"module":"insertdoc","objectid":"obj-doc","read":true}},
               {"type":"read","job":1,"jobid":7002,"jtoken":"jt-read","property":{"read":false,"id":"888"}}"#,
        );
        let cards = parse_knowledge_cards(&html).unwrap();
        assert_eq!(cards.len(), 2);
        let doc = &cards[0];
        assert_eq!(doc.object_id.as_deref(), Some("obj-doc"));
        assert_eq!(doc.jobid.as_deref(), Some("7001"));
        assert_eq!(doc.jtoken.as_deref(), Some("jt-doc"));
        assert_eq!(doc.card_type.as_deref(), Some("document"));
        assert_eq!(doc.job, Some(true));
        assert_eq!(doc.property_read, Some(true));
        assert_eq!(doc.is_passed, Some(false));
        let read = &cards[1];
        assert_eq!(read.object_id, None);
        assert_eq!(read.jobid.as_deref(), Some("7002"));
        assert_eq!(read.jtoken.as_deref(), Some("jt-read"));
        assert_eq!(read.card_type.as_deref(), Some("read"));
        assert_eq!(read.job, Some(true));
        assert_eq!(read.property_read, Some(false));
    }

    #[test]
    fn job_response_confirms_only_explicit_positive_signals() {
        let endpoint = endpoints::DOCUMENT_JOB.id;
        for body in [
            r#"{"msg":"操作成功","status":true}"#,
            r#"{"status":true,"msg":"ok"}"#,
            r#"{"success":1}"#,
            r#"{"isPassed":true}"#,
            r#"{"code":0,"msg":"ok"}"#,
            r#"{"code":"200"}"#,
            r#"{"error":false,"status":1}"#,
        ] {
            assert_eq!(
                parse_job_response(body, endpoint).unwrap(),
                JobOutcome::Confirmed,
                "应确认成功：{body}"
            );
        }
    }

    #[test]
    fn job_response_business_failures_are_rejected() {
        let endpoint = endpoints::DOCUMENT_JOB.id;
        for body in [
            r#"{"error":"任务点未开放"}"#,
            r#"{"error":{"code":1}}"#,
            r#"{"status":false}"#,
            r#"{"isPassed":0}"#,
            r#"{"success":"false"}"#,
            r#"{"code":500,"msg":"fail"}"#,
        ] {
            match parse_job_response(body, endpoint).unwrap() {
                JobOutcome::Rejected { .. } => {}
                other => panic!("{body} 应判业务失败，实际 {other:?}"),
            }
        }
    }

    #[test]
    fn job_response_drift_is_parse_drift() {
        let endpoint = endpoints::DOCUMENT_JOB.id;
        for body in [
            "",
            "<html>changed</html>",
            "[]",
            r#"{"unexpected":true}"#,
            r#"{"msg":"操作成功"}"#,
            r#"{"message":"ok"}"#,
            r#"{"error":false,"msg":"ok"}"#,
            r#"{"error":null}"#,
            r#"{"msg":"任务点未开放"}"#,
        ] {
            let err = parse_job_response(body, endpoint).unwrap_err();
            assert!(
                matches!(err, ProtoError::ParseDrift { .. }),
                "{body} 应报漂移，实际 {err:?}"
            );
        }
    }
}
