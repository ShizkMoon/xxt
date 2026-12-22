//! 章节任务卡（`mooc-ans/knowledge/cards`）解析：`mArg = {...}` 里的 `attachments[]`。
//!
//! 页面把 `mArg` 先写成空串再在 `try{}` 里赋值（`mArg = ""; try { mArg = {...} }`），
//! 所以只认「标记后（可隔空白）紧跟 `{`」的那一次出现。字段读取照已取证的任务卡
//! 探针口径：`objectId`、`jobid`、`otherInfo`、`attDuration` /
//! `property.duration`；`property.module` 与 `isPassed` 作为可选判别/回查字段保留。
//! 另按 `chaoxing/api/decode.py:239-241,381-382` 从 `property._jobid` / `property.workid`
//! 识作业卡 job id，并按 `base.py:699-769` 透传播放起点与上报可选参数。
//!
//! 「章节未开放」响应（`decode.py:159-161`）是独立的 fail-closed 信号，不能当作空任务卡。

use serde_json::Value;

use crate::proto::endpoints;
use crate::proto::error::ProtoError;
use crate::proto::model::{CardAttachment, JobOutcome};

/// 解析任务卡页面。空响应体与 `mArg = $mArg` 模板占位按 0 张卡处理（翻页继续到上限）；
/// 缺 `mArg`、JSON 非法或缺少 `attachments` 数组仍按漂移报错：静默成空列表会把
/// 「页面改版 / 签名失效」伪装成「本章没有任务点」。
pub fn parse_knowledge_cards(html: &str) -> Result<Vec<CardAttachment>, ProtoError> {
    let endpoint = endpoints::KNOWLEDGE_CARDS.id;
    if html.trim().is_empty() {
        return Ok(Vec::new());
    }
    if cards_page_unopened(html) {
        return Err(ProtoError::drift(endpoint, "章节未开放"));
    }
    let Some(json) = extract_m_arg(html) else {
        if cards_page_placeholder(html) {
            return Ok(Vec::new());
        }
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

/// 响应是否声明「章节未开放」（`chaoxing/api/decode.py:159-161`）。
pub fn cards_page_unopened(html: &str) -> bool {
    html.contains("章节未开放")
}

/// 响应是否是 `mArg = $mArg` 这类未替换模板占位（无 JSON 对象时按 0 张卡）。
fn cards_page_placeholder(html: &str) -> bool {
    for (pos, _) in html.match_indices("mArg") {
        let rest = &html[pos + "mArg".len()..];
        let after_name = rest.trim_start();
        let Some(after_eq) = after_name.strip_prefix('=') else {
            continue;
        };
        let after_eq = after_eq.trim_start();
        let value = after_eq
            .strip_prefix('"')
            .or_else(|| after_eq.strip_prefix('\''))
            .unwrap_or(after_eq);
        let Some(after_placeholder) = value.strip_prefix("$mArg") else {
            continue;
        };
        let next = after_placeholder.chars().next();
        if next.is_none_or(|ch| !(ch.is_alphanumeric() || ch == '_' || ch == '$')) {
            return true;
        }
    }
    false
}

/// 从页面截出 `mArg` 赋值后第一个配平的 JSON 对象（认字符串转义）。
/// 兼容 `mArg = {` 与压缩页面常见的 `mArg={` 两种写法。
pub fn extract_m_arg(html: &str) -> Option<&str> {
    for (pos, _) in html.match_indices("mArg") {
        let rest = &html[pos + "mArg".len()..];
        let after_name = rest.trim_start();
        let Some(after_eq) = after_name.strip_prefix('=') else {
            continue;
        };
        let after_eq = after_eq.trim_start();
        if !after_eq.starts_with('{') {
            continue;
        }
        let open = rest.len() - after_eq.len();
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

/// `base.py:710-717` 的 Python 真值口径：数值 0、空串、null 不发，其余按原值转串。
fn truthy_scalar(value: &Value) -> Option<String> {
    match value {
        Value::Number(number) => {
            let truthy = number
                .as_i64()
                .map_or_else(|| number.as_f64().is_some_and(|n| n != 0.0), |n| n != 0);
            truthy.then(|| number.to_string())
        }
        Value::String(text) => {
            let trimmed = text.trim();
            (!trimmed.is_empty()).then(|| trimmed.to_owned())
        }
        _ => None,
    }
}

/// `playTime` 毫秒：数字或数字字符串。
fn scalar_u64(value: &Value) -> Option<u64> {
    match value {
        Value::Number(number) => number
            .as_u64()
            .or_else(|| number.as_f64().filter(|n| *n >= 0.0).map(|n| n as u64)),
        Value::String(text) => text.trim().parse::<u64>().ok(),
        _ => None,
    }
}

/// `otherInfo` 里的 `-rt_d` / `-rt_1`（`base.py:756-760`）：d→`0.9`，1→`1`。
fn rt_from_other_info(other_info: &str) -> Option<String> {
    other_info
        .match_indices("-rt_")
        .find_map(
            |(index, marker)| match other_info.as_bytes().get(index + marker.len()) {
                Some(b'd') => Some("0.9".to_owned()),
                Some(b'1') => Some("1".to_owned()),
                _ => None,
            },
        )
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
    let raw_fingerprint = item.to_string();
    let string = |key: &str| {
        object
            .get(key)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_owned)
    };
    let jtoken = object.get("jtoken").and_then(scalar_string);
    let card_type = string("type").map(|value| value.to_ascii_lowercase());
    let job = object.get("job").and_then(bool_value);
    let property = object.get("property");
    let jobid = object.get("jobid").and_then(scalar_string).or_else(|| {
        property.and_then(|value| {
            value
                .get("_jobid")
                .and_then(scalar_string)
                .or_else(|| value.get("workid").and_then(scalar_string))
        })
    });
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
        .and_then(scalar_u64)
        .filter(|secs| *secs > 0)
        .or_else(|| {
            property
                .and_then(|value| value.get("duration"))
                .and_then(scalar_u64)
        })
        .map(|secs| u32::try_from(secs).unwrap_or(u32::MAX));
    let is_passed = object.get("isPassed").and_then(bool_value);
    let other_info = string("otherInfo");
    let play_time_ms = object.get("playTime").and_then(scalar_u64);
    let rt = property
        .and_then(|value| value.get("rt"))
        .and_then(scalar_string)
        .or_else(|| other_info.as_deref().and_then(rt_from_other_info));
    let att_duration = object.get("attDuration").and_then(truthy_scalar);
    let att_duration_enc = object.get("attDurationEnc").and_then(truthy_scalar);
    let video_face_capture_enc = object.get("videoFaceCaptureEnc").and_then(scalar_string);
    let attachment = CardAttachment {
        object_id,
        jobid,
        other_info,
        module,
        duration_secs: duration,
        is_passed,
        card_type,
        jtoken,
        job,
        property_read,
        play_time_ms,
        rt,
        att_duration,
        att_duration_enc,
        video_face_capture_enc,
        raw_fingerprint,
    };
    // 既没有 objectId/jobid 也没有 module 的条目不是任务点（例如纯文本附件占位）；
    // workid 作业卡、hyperlink/live 卡片及显式 `job=true` 的未知类型卡即使这些字段全无
    // 也保留，后续由 `TaskPoint::from_card` 判定是否任务点（未知类型只阻断、不冒充完成）。
    let explicit_card_type = matches!(
        attachment.card_type.as_deref(),
        Some("workid" | "hyperlink" | "insertlink" | "link" | "live" | "insertlive")
    );
    if attachment.object_id.is_none()
        && attachment.jobid.is_none()
        && attachment.module.is_none()
        && !explicit_card_type
        && attachment.job != Some(true)
    {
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
    fn parses_media_report_fields_and_workid_cards() {
        let html = cards_html(
            r#"{"type":"video","objectId":"obj-v","jobid":"9001","otherInfo":"nodeId_1-cpi_x-rt_1&courseId=267","playTime":30000,"attDuration":60,"attDurationEnc":"ad-enc","videoFaceCaptureEnc":"face-1","property":{"module":"insertvideo","duration":60,"rt":"1"}},
               {"type":"audio","objectId":"obj-a","jobid":"9002","otherInfo":"nodeId_2-cpi_x-rt_d&courseId=267","attDuration":0,"attDurationEnc":"","property":{"module":"insertaudio","duration":30}},
               {"type":"workid","property":{"_jobid":"work-123","workid":"456","name":"作业"}},
               {"type":"workid","property":{"workid":789}}"#,
        );
        let cards = parse_knowledge_cards(&html).unwrap();
        assert_eq!(cards.len(), 4);
        let video = &cards[0];
        assert_eq!(video.play_time_ms, Some(30_000));
        assert_eq!(video.rt.as_deref(), Some("1"));
        assert_eq!(video.att_duration.as_deref(), Some("60"));
        assert_eq!(video.att_duration_enc.as_deref(), Some("ad-enc"));
        assert_eq!(video.video_face_capture_enc.as_deref(), Some("face-1"));
        assert_eq!(video.duration_secs, Some(60));
        let audio = &cards[1];
        assert_eq!(audio.rt.as_deref(), Some("0.9"), "-rt_d 参考值是 0.9");
        assert_eq!(
            audio.duration_secs,
            Some(30),
            "attDuration=0 回退 property.duration"
        );
        assert_eq!(audio.att_duration, None, "数值 0 不进入可选上报参数");
        assert_eq!(audio.att_duration_enc, None, "空串不进入可选上报参数");
        assert_eq!(audio.module.as_deref(), Some("insertaudio"));
        assert_eq!(cards[2].jobid.as_deref(), Some("work-123"));
        assert_eq!(cards[2].card_type.as_deref(), Some("workid"));
        assert_eq!(cards[3].jobid.as_deref(), Some("789"));
    }

    #[test]
    fn att_duration_zero_without_fallback_is_absent() {
        let html = cards_html(
            r#"{"type":"video","objectId":"obj-z","jobid":"9003","attDuration":0,"property":{"module":"insertvideo"}}"#,
        );
        let cards = parse_knowledge_cards(&html).unwrap();
        assert_eq!(cards[0].duration_secs, None);
    }

    #[test]
    fn property_rt_wins_over_other_info_and_other_info_rt_parses_both_values() {
        assert_eq!(
            rt_from_other_info("x-rt_d&courseId=1").as_deref(),
            Some("0.9")
        );
        assert_eq!(
            rt_from_other_info("x-rt_1&courseId=1").as_deref(),
            Some("1")
        );
        assert_eq!(rt_from_other_info("x-rt_x"), None);
        let html = cards_html(
            r#"{"jobid":"1","otherInfo":"x-rt_d","property":{"module":"insertvideo","rt":0.95}}"#,
        );
        let cards = parse_knowledge_cards(&html).unwrap();
        assert_eq!(cards[0].rt.as_deref(), Some("0.95"));
    }

    #[test]
    fn unopened_chapter_is_parse_drift_not_empty_cards() {
        let html = r#"<html><body>该章节未开放</body></html>"#;
        assert!(cards_page_unopened(html));
        let err = parse_knowledge_cards(html).unwrap_err();
        assert!(
            matches!(err, ProtoError::ParseDrift { ref detail, .. } if detail.contains("章节未开放")),
            "未开放不能伪装成空任务卡：{err:?}"
        );
    }

    #[test]
    fn compressed_marg_assignment_keeps_old_fixture_shape() {
        let html = r#"<html><script>mArg="";try{mArg={"attachments":[{"objectId":"o1","jobid":"j1","property":{"module":"insertdoc","duration":5}}]};}catch(e){}</script></html>"#;
        let cards = parse_knowledge_cards(html).unwrap();
        assert_eq!(cards.len(), 1);
        assert_eq!(cards[0].object_id.as_deref(), Some("o1"));
        assert_eq!(cards[0].dedupe_key(), "job:j1");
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

    #[test]
    fn job_true_unknown_card_without_ids_is_retained_but_job_false_is_dropped() {
        let html = cards_html(
            r#"{"type":"future","job":true},
               {"type":"future","job":false},
               {"type":"future"},
               {"type":"workid","property":{"_jobid":"work-9"}},
               {"type":"quiz","job":true,"jobid":"q-1"}"#,
        );
        let cards = parse_knowledge_cards(&html).unwrap();
        assert_eq!(cards.len(), 3);
        assert_eq!(cards[0].card_type.as_deref(), Some("future"));
        assert_eq!(cards[0].job, Some(true));
        assert_eq!(cards[1].card_type.as_deref(), Some("workid"));
        assert_eq!(cards[1].jobid.as_deref(), Some("work-9"));
        assert_eq!(cards[2].card_type.as_deref(), Some("quiz"));
        assert_eq!(cards[2].dedupe_key(), "job:q-1");
    }

    #[test]
    fn anonymous_dedupe_key_distinguishes_different_cards_with_same_metadata() {
        let html = cards_html(
            r#"{"type":"future","job":true,"otherInfo":"same","property":{"module":"future_module"},"jtoken":"a"},
               {"type":"future","job":true,"otherInfo":"same","property":{"module":"future_module"},"jtoken":"b"},
               {"type":"future","job":true,"otherInfo":"same","property":{"module":"future_module"},"jtoken":"a"}"#,
        );
        let cards = parse_knowledge_cards(&html).unwrap();
        assert_eq!(cards.len(), 3);
        assert_ne!(cards[0].dedupe_key(), cards[1].dedupe_key());
        assert_eq!(
            cards[0].dedupe_key(),
            cards[2].dedupe_key(),
            "完全相同的匿名卡仍按同一键去重"
        );
    }
}
