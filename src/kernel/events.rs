//! 事件与事务 outbox（设计 §5.8）：追加事件并在同一事务里按通道订阅入队 outbox。
//!
//! `events` 是全局递增 `seq` 的日志，`outbox` 每个「事件 × 匹配通道」一行。这里保证
//! 两件事：写前按事件类型校验负载 schema，拒绝未知 / 敏感字段；事件行与 outbox 行在
//! 同一个 `BEGIN IMMEDIATE` 事务里插入，要么都成、要么都回滚（不会出现「有事件无投递」
//! 或「有投递无事件」）。outbox 的实际 HTTP 投递、重试与死信留给 serve 的 dispatcher。
//!
//! 时间口径是 Unix 整秒；outbox 行的 `next_at` 初始为写入时刻（立即可投递）。
//!
//! 事件提交后经 [`global_event_notify`] 唤醒同进程长轮询等待者；通知必须在事务提交后发出，
//! 等待者则在首次查询前订阅（generation 语义），因此不会丢唤醒。

use std::sync::{Arc, OnceLock};

use rusqlite::{params, Connection, Transaction, TransactionBehavior};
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

/// Webhook 通道在 `outbox.channel` 里的前缀：`webhook:<config 名>`。
pub const WEBHOOK_CHANNEL_PREFIX: &str = "webhook:";

/// 事件写入失败归类。消息只带事件类型与 schema 错误，不回显敏感字段值。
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

/// 类型化的事件负载：每种事件对应契约里的一个数据类型，序列化后即为 `events.payload`。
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

/// 匹配 `event_type` 的通道名（按 webhook 名升序，v1 只有 webhook；profile 过滤留给通道扩展）。
pub fn channels_for(notify: &NotifyConfig, event_type: EventType) -> Vec<String> {
    notify
        .webhooks
        .iter()
        .filter(|(_, webhook)| webhook.events.contains(&event_type))
        .map(|(name, _)| format!("{WEBHOOK_CHANNEL_PREFIX}{name}"))
        .collect()
}

/// 校验一段 `events.payload` JSON 是否符合 `event_type` 的负载 schema，并拒绝敏感字段。
pub fn validate_payload(event_type: EventType, payload_json: &str) -> Result<(), EventError> {
    let value: Value =
        serde_json::from_str(payload_json).map_err(|err| EventError::InvalidPayload {
            event_type: event_type.as_str(),
            message: format!("不是合法 JSON：{err}"),
        })?;
    validate_value(event_type, &value)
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
        EventType::RunWaiting => {
            serde_json::from_value::<RunWaitingData>(value.clone())
                .map_err(|err| schema_error(err.to_string()))?;
        }
        EventType::RunDone
        | EventType::RunFailed
        | EventType::RunDead
        | EventType::RunCancelled => {
            serde_json::from_value::<RunEventData>(value.clone())
                .map_err(|err| schema_error(err.to_string()))?;
        }
        EventType::ChallengePending => {
            serde_json::from_value::<ChallengePendingData>(value.clone())
                .map_err(|err| schema_error(err.to_string()))?;
        }
        EventType::ChallengeExpired => {
            serde_json::from_value::<ChallengeExpiredData>(value.clone())
                .map_err(|err| schema_error(err.to_string()))?;
        }
        EventType::SessionExpired => {
            serde_json::from_value::<SessionExpiredData>(value.clone())
                .map_err(|err| schema_error(err.to_string()))?;
        }
        EventType::QuestionUnsupported => {
            let data = serde_json::from_value::<QuestionUnsupportedData>(value.clone())
                .map_err(|err| schema_error(err.to_string()))?;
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
            let data = serde_json::from_value::<StudyClaimExhaustedData>(value.clone())
                .map_err(|err| schema_error(err.to_string()))?;
            if data.limit == 0 || data.attempts == 0 {
                return Err(schema_error("attempts 与 limit 必须为正整数".to_string()));
            }
        }
    }
    Ok(())
}

/// 递归查找敏感键名（只返回键名，不回显值）。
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
                // `question.unsupported.raw_types` 的键是平台原始题型码，不是字段名；
                // schema 已把它限定为「字符串 → 计数」，这里不按敏感字段名拦截。
                if key == "raw_types" {
                    if let Value::Object(entries) = child {
                        if entries.values().all(Value::is_u64) {
                            continue;
                        }
                    }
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

/// 在当前连接 / 已开启的事务里追加事件并插入匹配的 outbox 行（不提交，由调用方控制事务）。
///
/// 供「run 状态 + 事件 + outbox 同事务」的调用方使用；独立调用走 [`append`]。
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

/// 独立事务追加一条事件：事件行与匹配通道的 outbox 行同成同败。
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

/// 该 profile 当前最新事件 `seq`（无事件为 0）。
pub fn latest_seq(store: &Store, profile_id: i64) -> Result<i64, EventError> {
    Ok(store.latest_event_seq(profile_id)?)
}

/// 进程内事件写入唤醒器：写入事件后递增代数，长轮询等待者被唤醒后回库查询。
/// 仅用于减少轮询延迟；漏掉通知时接收方仍按小间隔回库兜底，不依赖代数精确计数。
#[derive(Debug, Clone)]
pub struct EventNotify {
    tx: Arc<watch::Sender<u64>>,
}

impl EventNotify {
    pub fn new() -> Self {
        let (tx, _rx) = watch::channel(0u64);
        Self { tx: Arc::new(tx) }
    }

    /// 通知所有等待者：有事件写入（或调用方希望等待者重新查库）。
    pub fn notify(&self) {
        self.tx
            .send_modify(|generation| *generation = generation.wrapping_add(1));
    }

    /// 订阅后续变化；等待者应使用 `changed().await` 并在返回后回库查询。
    pub fn subscribe(&self) -> watch::Receiver<u64> {
        self.tx.subscribe()
    }

    /// 当前活跃订阅者数量（用于测试确认长轮询/流式等待者已注册；不承载业务语义）。
    pub fn receiver_count(&self) -> usize {
        self.tx.receiver_count()
    }
}

impl Default for EventNotify {
    fn default() -> Self {
        Self::new()
    }
}

/// 进程内共享的事件唤醒器：serve 的长轮询、`events.wait` 与内核写路径共用同一实例。
pub fn global_event_notify() -> Arc<EventNotify> {
    static GLOBAL: OnceLock<Arc<EventNotify>> = OnceLock::new();
    Arc::clone(GLOBAL.get_or_init(|| Arc::new(EventNotify::new())))
}

/// 提交事件后调用（必须在事务提交之后）：唤醒同一进程内所有长轮询等待者。
pub fn notify_event_written() {
    global_event_notify().notify();
}

/// 库里的 `events` 行 → 安全的事件记录：负载再校验一次 schema / 敏感键，畸形行不输出。
pub fn event_record(event: &Event) -> Result<EventRecord, KernelError> {
    let event_type = EventType::parse(&event.event_type).ok_or_else(|| {
        KernelError::internal(format!(
            "事件 {} 的类型未知：{}",
            event.seq, event.event_type
        ))
    })?;
    validate_payload(event_type, &event.payload)
        .map_err(|err| KernelError::internal(format!("事件 {} 负载校验失败：{err}", event.seq)))?;
    let data: Value = serde_json::from_str(&event.payload).map_err(|err| {
        KernelError::internal(format!("事件 {} 负载不是合法 JSON：{err}", event.seq))
    })?;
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
    use std::collections::BTreeMap;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU32, Ordering};

    use xxt_core::contract::v2::events::WaitingCause;
    use xxt_core::contract::v2::manifest::PauseKind;

    use super::*;
    use crate::kernel::config::WebhookConfig;
    use crate::kernel::store::OutboxState;

    static NEXT: AtomicU32 = AtomicU32::new(0);

    struct TestDb {
        dir: PathBuf,
        path: PathBuf,
    }

    impl TestDb {
        fn new(tag: &str) -> Self {
            let dir = std::env::temp_dir().join(format!(
                "xxt-kernel-events-test-{}-{}-{}",
                std::process::id(),
                tag,
                NEXT.fetch_add(1, Ordering::SeqCst)
            ));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            let path = dir.join("xxt.db");
            let store = Store::open(&path).unwrap();
            drop(store);
            Self { dir, path }
        }

        fn open(&self) -> Store {
            Store::open(&self.path).unwrap()
        }
    }

    impl Drop for TestDb {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    fn notify_with_ops() -> NotifyConfig {
        let mut webhooks = BTreeMap::new();
        webhooks.insert(
            "ops".to_string(),
            WebhookConfig {
                url: "https://example.test/hook".to_string(),
                secret_file: None,
                secret_env: None,
                events: vec![EventType::ChallengePending, EventType::RunWaiting],
            },
        );
        NotifyConfig {
            max_attempts: 8,
            webhooks,
        }
    }

    fn challenge_pending(challenge_id: &str) -> EventPayload {
        EventPayload::ChallengePending(ChallengePendingData {
            challenge_id: challenge_id.to_string(),
            purpose: xxt_core::contract::v2::ChallengePurpose::Platform,
            kind: "image".to_string(),
            expires_at: 1_900,
            next: None,
        })
    }

    #[test]
    fn append_writes_event_and_matching_outbox_in_one_transaction() {
        let db = TestDb::new("append");
        let mut store = db.open();
        let notify = notify_with_ops();

        let event = append(
            &mut store,
            7,
            Some("run-1"),
            &challenge_pending("c-1"),
            &notify,
            1_000,
        )
        .unwrap();
        assert_eq!(event.seq, 1);
        assert_eq!(event.event_type, "challenge.pending");
        assert_eq!(latest_seq(&store, 7).unwrap(), 1);

        let outbox = store.outbox_for_event(event.seq).unwrap();
        assert_eq!(outbox.len(), 1);
        assert_eq!(outbox[0].channel, "webhook:ops");
        assert_eq!(outbox[0].state, OutboxState::Pending);
        assert_eq!(outbox[0].attempts, 0);
        assert_eq!(outbox[0].next_at, 1_000);
        assert_eq!(outbox[0].profile_id, 7);

        let page = store.events_after(7, 0, Some("run-1"), 10).unwrap();
        assert_eq!(page.len(), 1);
        assert_eq!(page[0].payload, event.payload);
        validate_payload(EventType::ChallengePending, &event.payload).unwrap();

        // 未订阅的事件只写事件行，不产生 outbox。
        let expired = EventPayload::ChallengeExpired(ChallengeExpiredData {
            challenge_id: "c-1".to_string(),
            purpose: xxt_core::contract::v2::ChallengePurpose::Platform,
            kind: "image".to_string(),
        });
        let event = append(&mut store, 7, Some("run-1"), &expired, &notify, 1_010).unwrap();
        assert_eq!(event.seq, 2);
        assert_eq!(latest_seq(&store, 7).unwrap(), 2);
        assert!(store.outbox_for_event(2).unwrap().is_empty());
    }

    #[test]
    fn schema_validation_rejects_unknown_and_sensitive_fields() {
        assert!(validate_payload(
            EventType::ChallengePending,
            r#"{"challenge_id":"c1","purpose":"platform","kind":"image","expires_at":1900}"#,
        )
        .is_ok());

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

        let wrong_type = validate_payload(EventType::ChallengePending, r#"{"challenge_id":1}"#);
        assert!(wrong_type.is_err());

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

        assert!(EventPayload::RunWaiting(RunWaitingData {
            reason: PauseKind::Captcha,
            cause: Some(WaitingCause::Rejected),
        })
        .data_value()
        .is_ok());
    }

    #[test]
    fn events_and_outbox_commit_or_roll_back_together() {
        let db = TestDb::new("atomic");
        let mut store = db.open();
        let notify = notify_with_ops();

        // 预置一条与下一个事件 seq 冲突的 outbox 行：event INSERT 成功、outbox INSERT 撞
        // UNIQUE(event_seq, channel)，整个事务必须回滚，不能留下孤立事件。
        store
            .conn()
            .execute(
                "INSERT INTO outbox (profile_id, event_seq, channel, state, attempts, next_at,
                                     lease_until, last_error, created_at, delivered_at)
                 VALUES (7, 1, 'webhook:ops', 'pending', 0, 1000, NULL, NULL, 1000, NULL)",
                [],
            )
            .unwrap();

        let err = append(
            &mut store,
            7,
            Some("run-1"),
            &challenge_pending("c-atomic"),
            &notify,
            1_000,
        )
        .unwrap_err();
        assert!(matches!(err, EventError::Sqlite(_)));

        assert_eq!(latest_seq(&store, 7).unwrap(), 0, "失败后不得留下事件行");
        assert!(store.events_after(7, 0, None, 10).unwrap().is_empty());
        let rows = store.outbox_for_event(1).unwrap();
        assert_eq!(rows.len(), 1, "只应剩预置的那一行");
        assert_eq!(rows[0].channel, "webhook:ops");

        // 去掉冲突后同一调用成功，事件与 outbox 同时出现。
        store
            .conn()
            .execute("DELETE FROM outbox WHERE event_seq = 1", [])
            .unwrap();
        let event = append(
            &mut store,
            7,
            Some("run-1"),
            &challenge_pending("c-atomic"),
            &notify,
            1_000,
        )
        .unwrap();
        assert_eq!(event.seq, 1);
        assert_eq!(store.outbox_for_event(1).unwrap().len(), 1);
        assert_eq!(latest_seq(&store, 7).unwrap(), 1);
    }

    #[test]
    fn append_rejects_invalid_profile_and_unsubscribed_channels_have_no_rows() {
        let db = TestDb::new("invalid");
        let mut store = db.open();
        let notify = NotifyConfig::default();
        assert!(matches!(
            append(&mut store, 0, None, &challenge_pending("c"), &notify, 1_000),
            Err(EventError::InvalidInput(_))
        ));
        let event = append(&mut store, 7, None, &challenge_pending("c"), &notify, 1_000).unwrap();
        assert!(store.outbox_for_event(event.seq).unwrap().is_empty());
        assert_eq!(
            channels_for(&notify, EventType::ChallengePending),
            Vec::<String>::new()
        );
    }
}
