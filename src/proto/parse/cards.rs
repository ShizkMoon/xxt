//! 章节任务卡（`mooc-ans/knowledge/cards`）解析：`mArg = {...}` 里的 `attachments[]`。
//!
//! 页面把 `mArg` 先写成空串再在 `try{}` 里赋值（`mArg = ""; try { mArg = {...} }`），
//! 所以只认「标记后（可隔空白）紧跟 `{`」的那一次出现。字段读取照已取证的任务卡
//! 探针（`src/app/probe.rs`）：`objectId`、`jobid`、`otherInfo`、`attDuration` /
//! `property.duration`；`property.module` 与 `isPassed` 作为可选判别/回查字段保留。

use serde_json::Value;

use crate::proto::endpoints;
use crate::proto::error::ProtoError;
use crate::proto::model::CardAttachment;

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
    let jobid = object.get("jobid").and_then(|value| match value {
        Value::String(text) => {
            let trimmed = text.trim();
            (!trimmed.is_empty()).then(|| trimmed.to_owned())
        }
        Value::Number(number) => Some(number.to_string()),
        _ => None,
    });
    let property = object.get("property");
    let module = property
        .and_then(|value| value.get("module"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_ascii_lowercase);
    let duration = object
        .get("attDuration")
        .and_then(Value::as_u64)
        .or_else(|| {
            property
                .and_then(|value| value.get("duration"))
                .and_then(Value::as_u64)
        })
        .map(|secs| u32::try_from(secs).unwrap_or(u32::MAX));
    let is_passed = object.get("isPassed").and_then(|value| match value {
        Value::Bool(flag) => Some(*flag),
        Value::Number(number) => number.as_i64().map(|n| n != 0),
        _ => None,
    });
    let attachment = CardAttachment {
        object_id: string("objectId"),
        jobid,
        other_info: string("otherInfo"),
        module,
        duration_secs: duration,
        is_passed,
    };
    // 既没有 objectId/jobid 也没有 module 的条目不是任务点（例如纯文本附件占位）。
    if attachment.object_id.is_none() && attachment.jobid.is_none() && attachment.module.is_none() {
        return None;
    }
    Some(attachment)
}
