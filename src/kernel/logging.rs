//! 极简结构化日志：不依赖 `tracing-subscriber`，每条事件向 stderr 写一行 JSON。
//!
//! 输出字段固定为 `ts`（Unix 毫秒整数）、`level`、`target`、`message`，以及白名单内的
//! 安全字段（`fields` 对象：`code`、`error_code`、`driver`、`attempt`、`delay_secs`、
//! `error`、`run`、`challenge_id`、`path`）。其余字段不输出；所有字段值与消息文本中的
//! URL 凭据 / 查询串与敏感键值会被打码。stdout 不写日志。
//!
//! 默认级别 `warn`；用环境变量 `XXT_LOG=off|error|warn|info|debug|trace` 调整（启动时读取）。

use std::io::Write;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, Once};
use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::{Map, Value};
use tracing::field::{Field, Visit};
use tracing::level_filters::LevelFilter;
use tracing::span;
use tracing::subscriber::Subscriber;
use tracing::{Event, Metadata};

/// 可安全输出的字段白名单（值仍会做敏感信息打码）。
const SAFE_FIELDS: &[&str] = &[
    "code",
    "error_code",
    "driver",
    "attempt",
    "delay_secs",
    "error",
    "run",
    "challenge_id",
    "path",
];

/// 敏感字段名片段（大小写不敏感）：这些字段的值永不进入日志。
const SENSITIVE_KEY_PARTS: &[&str] = &[
    "password",
    "passwd",
    "pwd",
    "cookie",
    "token",
    "secret",
    "authorization",
    "api_key",
    "apikey",
    "answer",
    "phone",
    "mobile",
    "latitude",
    "longitude",
    "address",
    "context",
];

/// 环境变量名：日志级别开关。
pub const LOG_LEVEL_ENV: &str = "XXT_LOG";

/// 解析日志级别字符串；未知值返回 `None`。
pub fn parse_level(raw: &str) -> Option<LevelFilter> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "off" => Some(LevelFilter::OFF),
        "error" => Some(LevelFilter::ERROR),
        "warn" | "warning" => Some(LevelFilter::WARN),
        "info" => Some(LevelFilter::INFO),
        "debug" => Some(LevelFilter::DEBUG),
        "trace" => Some(LevelFilter::TRACE),
        _ => None,
    }
}

/// 从 `XXT_LOG` 读取级别，缺省或非法时用 `warn`。
pub fn level_from_env() -> LevelFilter {
    std::env::var(LOG_LEVEL_ENV)
        .ok()
        .and_then(|raw| parse_level(&raw))
        .unwrap_or(LevelFilter::WARN)
}

/// 全局安装一次结构化 stderr 日志订阅器。
pub fn init() {
    static INIT: Once = Once::new();
    INIT.call_once(|| {
        let subscriber = JsonSubscriber::stderr(level_from_env());
        let _ = tracing::subscriber::set_global_default(subscriber);
    });
}

/// 一行一个 JSON 的 stderr 订阅器；测试可用 [`JsonSubscriber::with_writer`] 注入缓冲。
pub struct JsonSubscriber {
    level: LevelFilter,
    writer: Mutex<Box<dyn Write + Send>>,
    next_span_id: AtomicU64,
}

impl std::fmt::Debug for JsonSubscriber {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("JsonSubscriber")
            .field("level", &self.level)
            .finish_non_exhaustive()
    }
}

impl JsonSubscriber {
    /// 写 stderr 的订阅器。
    pub fn stderr(level: LevelFilter) -> Self {
        Self {
            level,
            writer: Mutex::new(Box::new(std::io::stderr())),
            next_span_id: AtomicU64::new(1),
        }
    }

    /// 写任意 `Write` 的订阅器（测试捕获输出）。
    pub fn with_writer(level: LevelFilter, writer: Box<dyn Write + Send>) -> Self {
        Self {
            level,
            writer: Mutex::new(writer),
            next_span_id: AtomicU64::new(1),
        }
    }

    fn write_line(&self, event: &Event<'_>) {
        let mut fields = FieldCollector::default();
        event.record(&mut fields);
        let message = sanitize_text(&fields.message.unwrap_or_default());
        let metadata = event.metadata();
        let mut line = Map::new();
        let now_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|elapsed| elapsed.as_millis() as u64)
            .unwrap_or(0);
        line.insert("ts".to_string(), Value::from(now_ms));
        line.insert(
            "level".to_string(),
            Value::String(metadata.level().as_str().to_string()),
        );
        line.insert(
            "target".to_string(),
            Value::String(metadata.target().to_string()),
        );
        line.insert("message".to_string(), Value::String(message));
        if !fields.safe.is_empty() {
            let mut map = Map::new();
            for (name, value) in fields.safe {
                map.insert(name.to_string(), Value::String(sanitize_text(&value)));
            }
            line.insert("fields".to_string(), Value::Object(map));
        }
        let text = serde_json::to_string(&Value::Object(line))
            .unwrap_or_else(|_| "{\"message\":\"log serialization failed\"}".to_string());
        if let Ok(mut writer) = self.writer.lock() {
            let _ = writer.write_all(text.as_bytes());
            let _ = writer.write_all(b"\n");
            let _ = writer.flush();
        }
    }
}

impl Subscriber for JsonSubscriber {
    fn enabled(&self, metadata: &Metadata<'_>) -> bool {
        self.level >= *metadata.level()
    }

    fn max_level_hint(&self) -> Option<LevelFilter> {
        Some(self.level)
    }

    fn new_span(&self, _span: &span::Attributes<'_>) -> span::Id {
        span::Id::from_u64(self.next_span_id.fetch_add(1, Ordering::Relaxed))
    }

    fn record(&self, _span: &span::Id, _values: &span::Record<'_>) {}

    fn record_follows_from(&self, _span: &span::Id, _follows: &span::Id) {}

    fn event(&self, event: &Event<'_>) {
        if self.level >= *event.metadata().level() {
            self.write_line(event);
        }
    }

    fn enter(&self, _span: &span::Id) {}

    fn exit(&self, _span: &span::Id) {}
}

#[derive(Default)]
struct FieldCollector {
    message: Option<String>,
    safe: Vec<(&'static str, String)>,
}

impl FieldCollector {
    fn record(&mut self, field: &Field, rendered: String) {
        let name = field.name();
        if name == "message" {
            self.message = Some(rendered);
            return;
        }
        if is_safe_field(name) {
            self.safe.push((name, rendered));
        }
    }
}

impl Visit for FieldCollector {
    fn record_debug(&mut self, field: &Field, value: &dyn std::fmt::Debug) {
        self.record(field, format!("{value:?}"));
    }

    fn record_str(&mut self, field: &Field, value: &str) {
        self.record(field, value.to_string());
    }
}

fn is_safe_field(name: &str) -> bool {
    SAFE_FIELDS.contains(&name)
}

/// 字段名是否包含敏感片段（用于消息文本中的键值打码）。
fn is_sensitive_key(name: &str) -> bool {
    let lowered = name.to_ascii_lowercase();
    if lowered == "key" || lowered.ends_with("_key") || lowered.contains("secret") {
        return true;
    }
    SENSITIVE_KEY_PARTS
        .iter()
        .any(|part| lowered.contains(part))
}

/// 对将要输出的文本做脱敏：URL 凭据/查询串、Bearer 令牌、敏感键值。
pub fn sanitize_text(raw: &str) -> String {
    let redacted = redact_urls(raw);
    let redacted = redact_bearer(&redacted);
    let redacted = redact_key_values(&redacted);
    truncate_chars(&redacted, 1024)
}

fn truncate_chars(input: &str, max: usize) -> String {
    if input.chars().count() <= max {
        input.to_string()
    } else {
        let mut out: String = input.chars().take(max).collect();
        out.push_str("...");
        out
    }
}

fn redact_urls(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    loop {
        let Some((start, _)) = find_url_start(rest) else {
            out.push_str(rest);
            break;
        };
        out.push_str(&rest[..start]);
        let tail = &rest[start..];
        let end = tail
            .char_indices()
            .find(|(_, ch)| {
                ch.is_whitespace() || matches!(ch, '"' | '\'' | '<' | '>' | ')' | ']' | '}')
            })
            .map(|(index, _)| index)
            .unwrap_or(tail.len());
        let url = &tail[..end];
        out.push_str(&redact_url(url));
        rest = &tail[end..];
    }
    out
}

fn find_url_start(input: &str) -> Option<(usize, usize)> {
    let lower = input.to_ascii_lowercase();
    let http = lower.find("http://").map(|index| (index, 7));
    let https = lower.find("https://").map(|index| (index, 8));
    match (http, https) {
        (Some(a), Some(b)) => Some(if a.0 <= b.0 { a } else { b }),
        (Some(a), None) => Some(a),
        (None, Some(b)) => Some(b),
        (None, None) => None,
    }
}

fn redact_url(url: &str) -> String {
    let Some((scheme, after_scheme)) = url.split_once("://") else {
        return url.to_string();
    };
    let authority_end = after_scheme
        .find(['/', '?', '#'])
        .unwrap_or(after_scheme.len());
    let authority = &after_scheme[..authority_end];
    let remainder = &after_scheme[authority_end..];
    let redacted_authority = match authority.rsplit_once('@') {
        Some((_, host)) => format!("[redacted]@{host}"),
        None => authority.to_string(),
    };
    let trimmed = match remainder.find(['?', '#']) {
        Some(index) => format!("{}?[redacted]", &remainder[..index]),
        None => remainder.to_string(),
    };
    format!("{scheme}://{redacted_authority}{trimmed}")
}

fn redact_bearer(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    loop {
        let lower = rest.to_ascii_lowercase();
        let Some(index) = lower.find("bearer ") else {
            out.push_str(rest);
            break;
        };
        out.push_str(&rest[..index]);
        out.push_str("Bearer [redacted]");
        let after = &rest[index + "bearer ".len()..];
        let end = after
            .char_indices()
            .find(|(_, ch)| ch.is_whitespace() || matches!(ch, ',' | ';' | '"' | '\'' | '}'))
            .map(|(index, _)| index)
            .unwrap_or(after.len());
        rest = &after[end..];
    }
    out
}

fn redact_key_values(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    while let Some((key_start, key_end, sep_index)) = find_sensitive_kv(rest) {
        out.push_str(&rest[..key_end]);
        let mut cursor = sep_index + 1;
        let bytes = rest.as_bytes();
        while cursor < bytes.len() && (bytes[cursor] == b' ' || bytes[cursor] == b'\t') {
            cursor += 1;
        }
        let quoted = if cursor < bytes.len() && (bytes[cursor] == b'"' || bytes[cursor] == b'\'') {
            Some(bytes[cursor])
        } else {
            None
        };
        if let Some(quote) = quoted {
            cursor += 1;
            while cursor < bytes.len() && bytes[cursor] != quote {
                cursor += 1;
            }
            if cursor < bytes.len() {
                cursor += 1;
            }
        } else {
            while cursor < bytes.len()
                && !bytes[cursor].is_ascii_whitespace()
                && !matches!(bytes[cursor], b',' | b';' | b'&' | b')' | b']' | b'}')
            {
                cursor += 1;
            }
        }
        out.push_str("[redacted]");
        rest = &rest[cursor..];
        let _ = key_start;
    }
    out.push_str(rest);
    out
}

/// 找到第一个 `敏感键` 后跟（可选空格）`=` 或 `:` 的位置并返回 (键起点, 键终点, 分隔符位置)。
fn find_sensitive_kv(input: &str) -> Option<(usize, usize, usize)> {
    let lower = input.to_ascii_lowercase();
    let bytes = lower.as_bytes();
    let mut index = 0;
    while index < bytes.len() {
        if !(bytes[index].is_ascii_alphanumeric() || bytes[index] == b'_') {
            index += 1;
            continue;
        }
        let start = index;
        while index < bytes.len()
            && (bytes[index].is_ascii_alphanumeric()
                || bytes[index] == b'_'
                || bytes[index] == b'-')
        {
            index += 1;
        }
        let key = &lower[start..index];
        if !is_sensitive_key(key) {
            continue;
        }
        let mut cursor = index;
        while cursor < bytes.len() && (bytes[cursor] == b' ' || bytes[cursor] == b'\t') {
            cursor += 1;
        }
        if cursor < bytes.len() && (bytes[cursor] == b'=' || bytes[cursor] == b':') {
            // `://` 不是键值分隔。
            if bytes[cursor] == b':' && cursor + 1 < bytes.len() && bytes[cursor + 1] == b'/' {
                continue;
            }
            return Some((start, index, cursor));
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    #[derive(Clone, Default)]
    struct SharedBuffer(Arc<Mutex<Vec<u8>>>);

    impl Write for SharedBuffer {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(buf);
            Ok(buf.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn subscriber_writes_json_and_drops_sensitive_fields() {
        let buffer = SharedBuffer::default();
        let subscriber = JsonSubscriber::with_writer(LevelFilter::WARN, Box::new(buffer.clone()));
        tracing::subscriber::with_default(subscriber, || {
            tracing::warn!(
                token = "tok-secret-123",
                phone = "13800000000",
                answer = "A",
                code = "RateLimited",
                "请求失败"
            );
            tracing::debug!(token = "hidden-debug", "不应输出");
            tracing::warn!("访问 https://user:pass@example.com/a?cookie=abc 失败");
        });
        let text = String::from_utf8(buffer.0.lock().unwrap().clone()).unwrap();
        assert!(text.contains("\"level\":\"WARN\""));
        assert!(text.contains("\"message\":\"请求失败\""));
        assert!(text.contains("\"code\":\"RateLimited\""));
        assert!(!text.contains("tok-secret-123"));
        assert!(!text.contains("13800000000"));
        assert!(!text.contains("hidden-debug"));
        assert!(!text.contains("user:pass"));
        assert!(!text.contains("cookie=abc"));
        assert_eq!(text.lines().count(), 2);
        for line in text.lines() {
            let value: Value = serde_json::from_str(line).unwrap();
            assert!(value["ts"].is_u64());
            assert!(value["level"].is_string());
            assert!(value["target"].is_string());
            assert!(value["message"].is_string());
        }
    }

    #[test]
    fn parse_level_and_sanitize_edge_cases() {
        assert_eq!(parse_level("DEBUG"), Some(LevelFilter::DEBUG));
        assert_eq!(parse_level("unknown"), None);
        let sanitized = sanitize_text("token=abc&phone=13800000001 Bearer xyz");
        assert!(!sanitized.contains("abc"));
        assert!(!sanitized.contains("13800000001"));
        assert!(!sanitized.contains("xyz"));
    }

    #[test]
    fn span_ids_are_unique_and_span_ops_are_noops() {
        let buffer = SharedBuffer::default();
        let subscriber = JsonSubscriber::with_writer(LevelFilter::WARN, Box::new(buffer));
        tracing::subscriber::with_default(subscriber, || {
            let first = tracing::span!(tracing::Level::WARN, "first");
            let second = tracing::span!(tracing::Level::WARN, "second");
            let first_id = first.id().expect("持有 span id");
            let second_id = second.id().expect("持有 span id");
            assert_ne!(first_id, second_id, "span id 应自增且唯一");
            let _entered = first.enter();
            first.record("sample", "value");
        });
    }
}
