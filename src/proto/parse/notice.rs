//! 通知中心（`notice/pc/notice/getNoticeList`）解析。
//!
//! 列表接口的 `content` 就是正文全文，因此没有「取详情」这一步。`sendTime` 有三形态：
//! 标准字符串、毫秒时间戳（整数）、数字字符串——统一归一成 `YYYY-MM-DD HH:MM`，
//! 旧读侧 `_notice_time` 干的就是这件事（`xuexitong_mcp/cli.py:745-757`）。

use serde_json::Value;

use crate::proto::endpoints;
use crate::proto::error::ProtoError;
use crate::proto::model::{DateTime, Notice, NoticePage};

pub fn parse_notice_page(body: &str) -> Result<NoticePage, ProtoError> {
    let root: Value = serde_json::from_str(body)
        .map_err(|_| ProtoError::drift(endpoints::NOTICE_LIST.id, "响应不是 JSON"))?;
    if root.get("status").and_then(Value::as_bool) != Some(true) {
        let message = root
            .get("msg")
            .and_then(Value::as_str)
            .unwrap_or("通知接口返回失败");
        return Err(ProtoError::Transport(format!("通知接口：{message}")));
    }
    let page = root
        .get("notices")
        .filter(|v| v.is_object())
        .ok_or_else(|| ProtoError::drift(endpoints::NOTICE_LIST.id, "缺 notices 对象"))?;
    let notices = page
        .get("list")
        .and_then(Value::as_array)
        .map(|rows| rows.iter().map(parse_notice).collect())
        .unwrap_or_default();
    Ok(NoticePage {
        notices,
        last_id: text_field(page, "lastGetId"),
        last_page: page
            .get("lastPage")
            .and_then(Value::as_bool)
            .unwrap_or(false),
    })
}

fn parse_notice(raw: &Value) -> Notice {
    Notice {
        title: text_field(raw, "title").trim().to_owned(),
        sender: match text_field(raw, "createrName") {
            sender if !sender.is_empty() => sender,
            _ => text_field(raw, "sender"),
        },
        time: notice_time(raw.get("sendTime")),
        // `isread` 缺省按已读（`"1"`）处理：列表里只有明确写 `"0"` 的才算未读，
        // 反过来的默认会让 `--unread` 把整页都算成未读。
        unread: text_field(raw, "isread") == "0",
        content: text_field(raw, "content"),
    }
}

/// `sendTime` 归一成 `YYYY-MM-DD HH:MM`：毫秒时间戳（整数或数字串）转本地时间，
/// 字符串形态直接截到分钟。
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

fn text_field(raw: &Value, key: &str) -> String {
    match raw.get(key) {
        Some(Value::String(text)) => text.clone(),
        Some(Value::Number(number)) => number.to_string(),
        _ => String::new(),
    }
}
