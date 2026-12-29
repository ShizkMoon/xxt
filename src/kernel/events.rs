//! 运行事件模型：事件类型、载荷、追加与订阅唤醒。

use std::sync::{Arc, OnceLock};

use rusqlite::{Connection, Transaction, TransactionBehavior, params};
use serde::de::DeserializeOwned;
use serde_json::Value;
use tokio::sync::watch;

use xxt_core::contract::v2::events::{
    ChallengeExpiredData, ChallengePendingData, QuestionUnsupportedData, RunEventData,
    RunWaitingData, SessionExpiredData, StudyClaimExhaustedData,
};
use xxt_core::contract::v2::{EventRecord, EventType, EventVersion};

use crate::kernel::config::NotifyConfig;
use crate::kernel::error::{ErrorCode, KernelError};
use crate::kernel::store::{Event, Store, StoreError};

pub const WEBHOOK_CHANNEL_PREFIX: &str = "webhook:";

#[derive(Debug, thiserror::Error)]
pub enum EventError {
    #[error("事件负载不符合 {event_type} 的 schema：{message}")]
    InvalidPayload {
        event_type: &'static str,
        message: String,
    },
    #[error("非法事件参数：{0}")]
    InvalidInput(String),
    #[error(transparent)]
    Store(#[from] StoreError),
    #[error("写入事件 / outbox 失败：{0}")]
    Sqlite(#[from] rusqlite::Error),
}

impl From<EventError> for KernelError {
    fn from(err: EventError) -> Self {
        match err {
            EventError::InvalidPayload {
                event_type,
                message,
            } => KernelError::new(
                ErrorCode::ValidationFailed,
                format!("事件负载不符合 {event_type} 的 schema：{message}"),
            ),
            EventError::InvalidInput(message) => KernelError::new(ErrorCode::InvalidArgs, message),
            EventError::Store(err) => KernelError::internal(err.to_string()),
            EventError::Sqlite(err) => KernelError::internal(format!("写入事件失败：{err}")),
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum EventPayload {
    RunWaiting(RunWaitingData),
    RunDone(RunEventData),
    RunFailed(RunEventData),
    RunDead(RunEventData),
    RunCancelled(RunEventData),
    ChallengePending(ChallengePendingData),
    ChallengeExpired(ChallengeExpiredData),
    SessionExpired(SessionExpiredData),
    QuestionUnsupported(QuestionUnsupportedData),
    StudyClaimExhausted(StudyClaimExhaustedData),
}

impl EventPayload {
    pub fn event_type(&self) -> EventType {
        match self {
            EventPayload::RunWaiting(_) => EventType::RunWaiting,
            EventPayload::RunDone(_) => EventType::RunDone,
            EventPayload::RunFailed(_) => EventType::RunFailed,
            EventPayload::RunDead(_) => EventType::RunDead,
            EventPayload::RunCancelled(_) => EventType::RunCancelled,
            EventPayload::ChallengePending(_) => EventType::ChallengePending,
            EventPayload::ChallengeExpired(_) => EventType::ChallengeExpired,
            EventPayload::SessionExpired(_) => EventType::SessionExpired,
            EventPayload::QuestionUnsupported(_) => EventType::QuestionUnsupported,
            EventPayload::StudyClaimExhausted(_) => EventType::StudyClaimExhausted,
        }
    }

    fn data_value(&self) -> Result<Value, EventError> {
        let value = match self {
            EventPayload::RunWaiting(data) => serde_json::to_value(data),
            EventPayload::RunDone(data) => serde_json::to_value(data),
            EventPayload::RunFailed(data) => serde_json::to_value(data),
            EventPayload::RunDead(data) => serde_json::to_value(data),
            EventPayload::RunCancelled(data) => serde_json::to_value(data),
            EventPayload::ChallengePending(data) => serde_json::to_value(data),
            EventPayload::ChallengeExpired(data) => serde_json::to_value(data),
            EventPayload::SessionExpired(data) => serde_json::to_value(data),
            EventPayload::QuestionUnsupported(data) => serde_json::to_value(data),
            EventPayload::StudyClaimExhausted(data) => serde_json::to_value(data),
        };
        value.map_err(|err| EventError::InvalidPayload {
            event_type: self.event_type().as_str(),
            message: err.to_string(),
        })
    }
}

pub fn channels_for(notify: &NotifyConfig, event_type: EventType) -> Vec<String> {
    notify
        .webhooks
        .iter()
        .filter(|(_, webhook)| webhook.events.contains(&event_type))
        .map(|(name, _)| format!("{WEBHOOK_CHANNEL_PREFIX}{name}"))
        .collect()
}

fn parse_value(event_type: EventType, payload_json: &str) -> Result<Value, EventError> {
    serde_json::from_str(payload_json).map_err(|err| EventError::InvalidPayload {
        event_type: event_type.as_str(),
        message: format!("不是合法 JSON：{err}"),
    })
}

fn parse_event<T: DeserializeOwned>(event_type: EventType, value: &Value) -> Result<T, EventError> {
    T::deserialize(value).map_err(|err| EventError::InvalidPayload {
        event_type: event_type.as_str(),
        message: err.to_string(),
    })
}

fn validate_typed<T: DeserializeOwned>(
    event_type: EventType,
    value: &Value,
) -> Result<(), EventError> {
    parse_event::<T>(event_type, value).map(|_| ())
}

pub fn validate_payload(event_type: EventType, payload_json: &str) -> Result<(), EventError> {
    validate_value(event_type, &parse_value(event_type, payload_json)?)
}

fn validate_value(event_type: EventType, value: &Value) -> Result<(), EventError> {
    if !value.is_object() {
        return Err(EventError::InvalidPayload {
            event_type: event_type.as_str(),
            message: "负载必须是 JSON 对象".to_string(),
        });
    }
    if let Some(key) = find_sensitive_key(value) {
        return Err(EventError::InvalidPayload {
            event_type: event_type.as_str(),
            message: format!("负载包含敏感字段 {key:?}"),
        });
    }
    let schema_error = |message: String| EventError::InvalidPayload {
        event_type: event_type.as_str(),
        message,
    };
    match event_type {
        EventType::RunWaiting => validate_typed::<RunWaitingData>(event_type, value)?,
        EventType::RunDone
        | EventType::RunFailed
        | EventType::RunDead
        | EventType::RunCancelled => validate_typed::<RunEventData>(event_type, value)?,
        EventType::ChallengePending => validate_typed::<ChallengePendingData>(event_type, value)?,
        EventType::ChallengeExpired => validate_typed::<ChallengeExpiredData>(event_type, value)?,
        EventType::SessionExpired => validate_typed::<SessionExpiredData>(event_type, value)?,
        EventType::QuestionUnsupported => {
            let data: QuestionUnsupportedData = parse_event(event_type, value)?;
            if data.qids.len() > 20 {
                return Err(schema_error(format!(
                    "qids 最多 20 条，收到 {} 条",
                    data.qids.len()
                )));
            }
            if u64::from(data.unsupported_count) < data.qids.len() as u64 {
                return Err(schema_error(
                    "unsupported_count 不能小于 qids 条数".to_string(),
                ));
            }
        }
        EventType::StudyClaimExhausted => {
            let data: StudyClaimExhaustedData = parse_event(event_type, value)?;
            if data.limit == 0 || data.attempts == 0 {
                return Err(schema_error("attempts 与 limit 必须为正整数".to_string()));
            }
        }
    }
    Ok(())
}

fn find_sensitive_key(value: &Value) -> Option<String> {
    const SENSITIVE: [&str; 12] = [
        "password",
        "passwd",
        "cookie",
        "cookies",
        "token",
        "claim_token",
        "secret",
        "answer",
        "answers",
        "options",
        "stem",
        "text",
    ];
    match value {
        Value::Object(map) => {
            for (key, child) in map {
                if key == "raw_types"
                    && let Value::Object(entries) = child
                    && entries.values().all(Value::is_u64)
                {
                    continue;
                }
                let lowered = key.to_ascii_lowercase();
                if SENSITIVE.contains(&lowered.as_str()) {
                    return Some(key.clone());
                }
                if let Some(found) = find_sensitive_key(child) {
                    return Some(found);
                }
            }
            None
        }
        Value::Array(items) => items.iter().find_map(find_sensitive_key),
        _ => None,
    }
}

pub fn append_in_tx(
    conn: &Connection,
    profile_id: i64,
    run_id: Option<&str>,
    payload: &EventPayload,
    notify: &NotifyConfig,
    now: i64,
) -> Result<Event, EventError> {
    if profile_id <= 0 {
        return Err(EventError::InvalidInput(format!(
            "profile_id 必须为正整数：{profile_id}"
        )));
    }
    let event_type = payload.event_type();
    let data = payload.data_value()?;
    validate_value(event_type, &data)?;
    let payload_json = serde_json::to_string(&data).map_err(|err| EventError::InvalidPayload {
        event_type: event_type.as_str(),
        message: err.to_string(),
    })?;
    conn.execute(
        "INSERT INTO events (profile_id, run_id, type, payload, created_at)
         VALUES (?1, ?2, ?3, ?4, ?5)",
        params![profile_id, run_id, event_type.as_str(), payload_json, now],
    )?;
    let seq = conn.last_insert_rowid();
    for channel in channels_for(notify, event_type) {
        conn.execute(
            "INSERT INTO outbox (profile_id, event_seq, channel, state, attempts, next_at,
                                 lease_until, last_error, created_at, delivered_at)
             VALUES (?1, ?2, ?3, 'pending', 0, ?4, NULL, NULL, ?5, NULL)",
            params![profile_id, seq, channel, now, now],
        )?;
    }
    Ok(Event {
        seq,
        profile_id,
        run_id: run_id.map(str::to_string),
        event_type: event_type.as_str().to_string(),
        payload: payload_json,
        created_at: now,
    })
}

pub fn append(
    store: &mut Store,
    profile_id: i64,
    run_id: Option<&str>,
    payload: &EventPayload,
    notify: &NotifyConfig,
    now: i64,
) -> Result<Event, EventError> {
    let tx = Transaction::new_unchecked(store.conn(), TransactionBehavior::Immediate)?;
    let event = append_in_tx(&tx, profile_id, run_id, payload, notify, now)?;
    tx.commit()?;
    notify_event_written();
    Ok(event)
}

pub fn latest_seq(store: &Store, profile_id: i64) -> Result<i64, EventError> {
    Ok(store.latest_event_seq(profile_id)?)
}

#[derive(Debug, Clone)]
pub struct EventNotify {
    tx: Arc<watch::Sender<u64>>,
}

impl EventNotify {
    pub fn new() -> Self {
        let (tx, _rx) = watch::channel(0u64);
        Self { tx: Arc::new(tx) }
    }

    pub fn notify(&self) {
        self.tx
            .send_modify(|generation| *generation = generation.wrapping_add(1));
    }

    pub fn subscribe(&self) -> watch::Receiver<u64> {
        self.tx.subscribe()
    }

    pub fn receiver_count(&self) -> usize {
        self.tx.receiver_count()
    }
}

impl Default for EventNotify {
    fn default() -> Self {
        Self::new()
    }
}

pub fn global_event_notify() -> Arc<EventNotify> {
    static GLOBAL: OnceLock<Arc<EventNotify>> = OnceLock::new();
    Arc::clone(GLOBAL.get_or_init(|| Arc::new(EventNotify::new())))
}

pub fn notify_event_written() {
    global_event_notify().notify();
}

pub fn event_record(event: &Event) -> Result<EventRecord, KernelError> {
    let event_type = EventType::parse(&event.event_type).ok_or_else(|| {
        KernelError::internal(format!(
            "事件 {} 的类型未知：{}",
            event.seq, event.event_type
        ))
    })?;
    let data = parse_value(event_type, &event.payload)
        .and_then(|value| validate_value(event_type, &value).map(|()| value))
        .map_err(|err| KernelError::internal(format!("事件 {} 负载校验失败：{err}", event.seq)))?;
    Ok(EventRecord {
        schema_version: EventVersion,
        seq: event.seq,
        profile_id: event.profile_id,
        run_id: event.run_id.clone(),
        event_type,
        created_at: event.created_at,
        data,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use xxt_core::contract::v2::events::WaitingCause;
    use xxt_core::contract::v2::manifest::PauseKind;
    #[test]
    fn schema_validation_rejects_unknown_and_sensitive_fields() {
        let pending =
            r#"{"challenge_id":"c1","purpose":"platform","kind":"image","expires_at":1900}"#;
        assert!(validate_payload(EventType::ChallengePending, pending).is_ok());
        let unknown = validate_payload(
            EventType::ChallengePending,
            r#"{"challenge_id":"c1","purpose":"platform","kind":"image","expires_at":1900,"answer":"secret"}"#,
        )
        .unwrap_err();
        assert!(unknown.to_string().contains("answer"));
        assert!(!unknown.to_string().contains("secret"));
        let nested = validate_payload(
            EventType::RunDone,
            r#"{"next":{"kind":"command","command":["x"],"password":"p"}}"#,
        )
        .unwrap_err();
        assert!(nested.to_string().contains("password"));
        assert!(!nested.to_string().contains("\"p\""));
        assert!(validate_payload(EventType::ChallengePending, r#"{"challenge_id":1}"#).is_err());
        let too_many_qids = serde_json::json!({
            "run_id": "run-1",
            "task_point_key": "tp-1",
            "unsupported_count": 21,
            "raw_types": {"19": 21},
            "qids": (0..21).map(|i| format!("q-{i}")).collect::<Vec<_>>(),
            "truncated": true,
        });
        assert!(
            validate_payload(EventType::QuestionUnsupported, &too_many_qids.to_string()).is_err()
        );
        // raw_types 的键是平台原始题型码，即使叫 text / options 也不是敏感字段名。
        let raw_type_codes = serde_json::json!({
            "run_id": "run-1",
            "task_point_key": "tp-1",
            "unsupported_count": 2,
            "raw_types": {"text": 1, "options": 1},
            "qids": ["q-1"],
            "truncated": false,
        });
        assert!(
            validate_payload(EventType::QuestionUnsupported, &raw_type_codes.to_string()).is_ok()
        );
        assert!(
            EventPayload::RunWaiting(RunWaitingData {
                reason: PauseKind::Captcha,
                cause: Some(WaitingCause::Rejected),
            })
            .data_value()
            .is_ok()
        );
    }
}
