//! 通知中心（`notice/pc/notice/getNoticeList`）解析。

use serde_json::Value;

use super::json;
use crate::proto::endpoints;
use crate::proto::error::ProtoError;
use crate::proto::model::{DateTime, Notice, NoticePage};

pub fn parse_notice_page(body: &str) -> Result<NoticePage, ProtoError> {
    let root = json::parse(body, endpoints::NOTICE_LIST.id, "响应不是 JSON")?;
    if root.get("status").and_then(Value::as_bool) != Some(true) {
        let message = root
            .get("msg")
            .and_then(Value::as_str)
            .unwrap_or("通知接口返回失败");
        return Err(ProtoError::Transport(format!("通知接口：{message}")));
    }
    let page = root
        .get("notices")
        .filter(|value| value.is_object())
        .ok_or_else(|| ProtoError::drift(endpoints::NOTICE_LIST.id, "缺 notices 对象"))?;
    let notices = page
        .get("list")
        .and_then(Value::as_array)
        .map(|rows| rows.iter().map(parse_notice).collect())
        .unwrap_or_default();
    Ok(NoticePage {
        notices,
        last_id: json::text(page.get("lastGetId")),
        last_page: page
            .get("lastPage")
            .and_then(Value::as_bool)
            .unwrap_or(false),
    })
}

fn parse_notice(raw: &Value) -> Notice {
    let sender = json::text(raw.get("createrName"));
    Notice {
        title: json::text(raw.get("title")).trim().to_owned(),
        sender: if sender.is_empty() {
            json::text(raw.get("sender"))
        } else {
            sender
        },
        time: notice_time(raw.get("sendTime")),
        unread: json::text(raw.get("isread")) == "0",
        content: json::text(raw.get("content")),
    }
}

fn notice_time(value: Option<&Value>) -> String {
    match value {
        Some(Value::Number(number)) => number
            .as_i64()
            .map(from_millis)
            .unwrap_or_else(|| number.to_string()),
        Some(Value::String(text)) => {
            let digits = text.trim();
            if digits.len() >= 13 && digits.chars().all(|c| c.is_ascii_digit()) {
                digits
                    .parse()
                    .map(from_millis)
                    .unwrap_or_else(|_| digits.to_owned())
            } else {
                digits.chars().take(16).collect()
            }
        }
        _ => String::new(),
    }
}

fn from_millis(millis: i64) -> String {
    DateTime::from_unix_secs(millis.div_euclid(1000)).iso_minute()
}
