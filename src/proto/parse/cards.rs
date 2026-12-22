//! 章节任务卡（`mooc-ans/knowledge/cards`）解析：`mArg = {...}` 里的 `attachments[]`。

use serde_json::Value;

use super::json;
use crate::proto::endpoints;
use crate::proto::error::ProtoError;
use crate::proto::model::{CardAttachment, JobOutcome};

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

pub fn cards_page_unopened(html: &str) -> bool {
    html.contains("章节未开放")
}

fn m_arg_values(html: &str) -> impl Iterator<Item = &str> {
    html.match_indices("mArg").filter_map(move |(pos, _)| {
        html[pos + "mArg".len()..]
            .trim_start()
            .strip_prefix('=')
            .map(|after_eq| after_eq.trim_start())
    })
}

fn cards_page_placeholder(html: &str) -> bool {
    m_arg_values(html).any(|after_eq| {
        let value = after_eq
            .strip_prefix('"')
            .or_else(|| after_eq.strip_prefix('\''))
            .unwrap_or(after_eq);
        value.strip_prefix("$mArg").is_some_and(|after| {
            after
                .chars()
                .next()
                .is_none_or(|ch| !(ch.is_alphanumeric() || ch == '_' || ch == '$'))
        })
    })
}

pub fn extract_m_arg(html: &str) -> Option<&str> {
    for after_eq in m_arg_values(html) {
        if !after_eq.starts_with('{') {
            continue;
        }
        let bytes = after_eq.as_bytes();
        let mut depth = 0usize;
        let mut in_string = false;
        let mut escaped = false;
        for (offset, &byte) in bytes.iter().enumerate() {
            if in_string {
                if escaped {
                    escaped = false;
                } else if byte == b'\\' {
                    escaped = true;
                } else if byte == b'"' {
                    in_string = false;
                }
                continue;
            }
            match byte {
                b'"' => in_string = true,
                b'{' => depth += 1,
                b'}' => {
                    depth = depth.saturating_sub(1);
                    if depth == 0 {
                        return Some(&after_eq[..=offset]);
                    }
                }
                _ => {}
            }
        }
    }
    None
}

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
        Value::String(text) => match text.trim().to_ascii_lowercase().as_str() {
            "true" | "1" | "yes" | "ok" | "success" => Some(true),
            "false" | "0" | "no" => Some(false),
            _ => None,
        },
        _ => json::bool_strict(Some(value)),
    }
}

fn short_value(value: &Value) -> String {
    let text = match value {
        Value::String(text) => text.trim().to_owned(),
        other => other.to_string(),
    };
    text.chars().take(120).collect()
}

fn truthy_scalar(value: Option<&Value>) -> Option<String> {
    match value? {
        Value::Number(number) => {
            let truthy = number
                .as_i64()
                .map_or_else(|| number.as_f64().is_some_and(|n| n != 0.0), |n| n != 0);
            truthy.then(|| number.to_string())
        }
        other => json::trimmed_string(Some(other)),
    }
}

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

fn attachment(item: &Value) -> Option<CardAttachment> {
    let object = item.as_object()?;
    let raw_fingerprint = item.to_string();
    let string = |key: &str| json::trimmed_string(object.get(key));
    let prop = |key: &str| object.get("property").and_then(|value| value.get(key));
    let jobid = json::scalar_string(object.get("jobid"))
        .or_else(|| json::scalar_string(prop("_jobid")))
        .or_else(|| json::scalar_string(prop("workid")));
    let attachment = CardAttachment {
        object_id: string("objectId").or_else(|| json::scalar_string(prop("objectid"))),
        jobid,
        other_info: string("otherInfo"),
        module: json::trimmed_string(prop("module")).map(|value| value.to_ascii_lowercase()),
        duration_secs: json::u64(object.get("attDuration"))
            .filter(|secs| *secs > 0)
            .or_else(|| json::u64(prop("duration")))
            .map(|secs| u32::try_from(secs).unwrap_or(u32::MAX)),
        is_passed: json::bool_strict(object.get("isPassed")),
        card_type: string("type").map(|value| value.to_ascii_lowercase()),
        jtoken: json::scalar_string(object.get("jtoken")),
        job: json::bool_strict(object.get("job")),
        property_read: json::bool_strict(prop("read")),
        play_time_ms: json::u64(object.get("playTime")),
        rt: json::scalar_string(prop("rt"))
            .or_else(|| string("otherInfo").as_deref().and_then(rt_from_other_info)),
        att_duration: truthy_scalar(object.get("attDuration")),
        att_duration_enc: truthy_scalar(object.get("attDurationEnc")),
        video_face_capture_enc: json::scalar_string(object.get("videoFaceCaptureEnc")),
        raw_fingerprint,
    };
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
            let result = parse_job_response(body, endpoint).unwrap();
            assert_eq!(result, JobOutcome::Confirmed, "应确认成功：{body}");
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
            let result = parse_job_response(body, endpoint).unwrap();
            assert!(
                matches!(result, JobOutcome::Rejected { .. }),
                "{body} 实际 {result:?}"
            );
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
                "{body} 实际 {err:?}"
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
