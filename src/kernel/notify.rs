//! Webhook outbox 投递（设计 §5.8）：租约认领、HMAC-SHA256 签名、指数退避与死信。
//!
//! dispatcher 每次只认领一条（`claim_outbox(..., 1)`），成功后写 `delivered`，失败按
//! `attempts` 指数退避（初始约 1 s，上限 1 h，带抖动，次数取 `notify.max_attempts`），
//! 耗尽写 `dead` 并保存脱敏且限长的错误摘要。启动时 `claim_outbox` 自动回收租约过期的
//! `delivering` 行。`notify_test` 只直接投递一条测试事件一次，不写事件 / outbox。

use std::path::PathBuf;
use std::sync::OnceLock;
use std::time::Duration;

use hmac::{Hmac, Mac};
use rand::Rng as _;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::Sha256;
use tokio::sync::watch;
use xxt_core::contract::v2::EventType;

use crate::kernel::config::{NotifyConfig, SecretRef, WebhookConfig};
use crate::kernel::error::{ErrorCode, KernelError};
use crate::kernel::events::{event_record, WEBHOOK_CHANNEL_PREFIX};
use crate::kernel::store::{OutboxEntry, OutboxOutcome, OutboxState, Store};
use crate::kernel::unix_now;

/// outbox 投递租约（秒）：投递超时 10 s，租约 30 s 足够在单次投递期间不被重领。
pub const OUTBOX_LEASE_SECS: i64 = 30;
/// 单次 webhook 请求超时（秒）。
pub const WEBHOOK_TIMEOUT_SECS: u64 = 10;
/// 退避的初始基数（秒）。
pub const RETRY_INITIAL_SECS: i64 = 1;
/// 退避上限（秒，1 小时）。
pub const RETRY_MAX_SECS: i64 = 3600;
/// 错误摘要最大字符数。
pub const ERROR_SUMMARY_MAX_CHARS: usize = 240;
/// 空闲轮询间隔（毫秒）。
pub const OUTBOX_POLL_MILLIS: u64 = 200;
/// 停机排空 outbox 的最长等待（秒）。
pub const OUTBOX_SHUTDOWN_DRAIN_SECS: u64 = 2;

const WEBHOOK_SCHEMA_VERSION: &str = "xxt.webhook/v1";

/// `xxt notify test` 的直接投递结果（不含密钥、密钥路径或响应体）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NotifyTestResult {
    pub channel: String,
    pub delivery_id: String,
    pub event_type: String,
    pub delivered: bool,
    pub status: Option<u16>,
    pub error: Option<String>,
}

/// 一轮 `dispatch_due` 的计数。
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct DispatchReport {
    pub claimed: u64,
    pub delivered: u64,
    pub retried: u64,
    pub dead: u64,
}

/// 签名头值：`v1=<hex HMAC-SHA256(secret, "{timestamp}.{delivery_id}.{raw_body}")>`。
/// `secret` 是配置引用文件的原始字节（保留末尾换行）。
pub fn sign_webhook(
    secret: &[u8],
    timestamp: i64,
    delivery_id: &str,
    raw_body: &[u8],
) -> Result<String, KernelError> {
    let mut mac = <Hmac<Sha256> as hmac::KeyInit>::new_from_slice(secret)
        .map_err(|_| KernelError::internal("webhook HMAC 初始化失败"))?;
    mac.update(timestamp.to_string().as_bytes());
    mac.update(b".");
    mac.update(delivery_id.as_bytes());
    mac.update(b".");
    mac.update(raw_body);
    let digest = mac.finalize().into_bytes();
    let mut out = String::with_capacity(3 + digest.len() * 2);
    out.push_str("v1=");
    for byte in digest {
        use std::fmt::Write as _;
        let _ = write!(out, "{byte:02x}");
    }
    Ok(out)
}

/// webhook 请求体（设计 §5.8）：`profile` 是整数 profile id，没有 `id` 字段。
#[derive(Serialize)]
struct WebhookBody<'a> {
    schema_version: &'static str,
    #[serde(rename = "type")]
    event_type: &'a str,
    seq: i64,
    created_at: i64,
    profile: i64,
    run_id: Option<&'a str>,
    data: Value,
}

fn webhook_body(
    event_type: &str,
    seq: i64,
    created_at: i64,
    profile: i64,
    run_id: Option<&str>,
    data: Value,
) -> Result<Vec<u8>, String> {
    let body = WebhookBody {
        schema_version: WEBHOOK_SCHEMA_VERSION,
        event_type,
        seq,
        created_at,
        profile,
        run_id,
        data,
    };
    serde_json::to_vec(&body).map_err(|err| format!("序列化 webhook body 失败：{err}"))
}

/// 脱敏并限制长度的错误摘要：去掉控制字符、压缩空白；不接收响应体或密钥内容。
pub fn sanitize_error(message: &str) -> String {
    let mut out = String::new();
    let mut last_space = false;
    for ch in message.chars() {
        if ch.is_control() || ch.is_whitespace() {
            if !last_space && !out.is_empty() {
                out.push(' ');
            }
            last_space = true;
        } else {
            out.push(ch);
            last_space = false;
        }
        if out.chars().count() >= ERROR_SUMMARY_MAX_CHARS {
            break;
        }
    }
    let trimmed = out.trim_end();
    if trimmed.chars().count() > ERROR_SUMMARY_MAX_CHARS {
        let shortened: String = trimmed.chars().take(ERROR_SUMMARY_MAX_CHARS).collect();
        shortened
    } else {
        trimmed.to_string()
    }
}

/// 第 `attempts` 次失败后的退避秒数：`min(1h, 2^(attempts-1))` 加 `[0, max(1, base/4)]`
/// 的抖动，整体不超过 `RETRY_MAX_SECS`。
pub fn retry_delay_secs(attempts: i64, jitter: i64) -> i64 {
    let shift = attempts.saturating_sub(1).clamp(0, 12) as u32;
    let base = RETRY_INITIAL_SECS
        .saturating_mul(1_i64 << shift)
        .min(RETRY_MAX_SECS);
    let jitter_max = (base / 4).max(1);
    let jitter = jitter.rem_euclid(jitter_max + 1);
    base.saturating_add(jitter).min(RETRY_MAX_SECS)
}

fn random_jitter() -> i64 {
    let mut rng = rand::rng();
    rng.random_range(0..=i64::from(i32::MAX))
}

fn build_webhook_client() -> Result<reqwest::Client, KernelError> {
    // reqwest 用 rustls-no-provider；装入 ring provider，重复安装忽略。
    #[allow(deprecated)]
    let _ = rustls::crypto::ring::default_provider().install_default();
    reqwest::Client::builder()
        .timeout(Duration::from_secs(WEBHOOK_TIMEOUT_SECS))
        .connect_timeout(Duration::from_secs(5))
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .map_err(|err| KernelError::internal(format!("初始化 webhook HTTP 客户端失败：{err}")))
}

/// 进程内共享 webhook HTTP 客户端：超时、重定向策略都是常量，复用连接池与 TLS 配置，
/// 避免每条投递都重建客户端。
fn shared_webhook_client() -> Result<reqwest::Client, KernelError> {
    static CLIENT: OnceLock<Result<reqwest::Client, String>> = OnceLock::new();
    CLIENT
        .get_or_init(|| build_webhook_client().map_err(|err| err.message().to_string()))
        .clone()
        .map_err(KernelError::internal)
}

struct DeliveryReply {
    delivered: bool,
    status: Option<u16>,
    error: Option<String>,
}

async fn post_webhook(
    client: &reqwest::Client,
    url: &str,
    secret: &[u8],
    delivery_id: &str,
    event_type: &str,
    raw_body: &[u8],
    timestamp: i64,
) -> DeliveryReply {
    let signature = match sign_webhook(secret, timestamp, delivery_id, raw_body) {
        Ok(signature) => signature,
        Err(err) => {
            return DeliveryReply {
                delivered: false,
                status: None,
                error: Some(sanitize_error(err.message())),
            };
        }
    };
    let request = client
        .post(url)
        .header("Content-Type", "application/json")
        .header("X-XXT-Event", event_type)
        .header("X-XXT-Delivery", delivery_id)
        .header("X-XXT-Timestamp", timestamp.to_string())
        .header("X-XXT-Signature", signature)
        .body(raw_body.to_vec());
    match request.send().await {
        Ok(response) => {
            let status = response.status();
            if status.is_success() {
                DeliveryReply {
                    delivered: true,
                    status: Some(status.as_u16()),
                    error: None,
                }
            } else {
                DeliveryReply {
                    delivered: false,
                    status: Some(status.as_u16()),
                    error: Some(format!("HTTP {}", status.as_u16())),
                }
            }
        }
        Err(err) => {
            let summary = if err.is_timeout() {
                "请求超时".to_string()
            } else if err.is_connect() {
                "连接失败".to_string()
            } else if err.is_redirect() {
                "收到重定向且不跟随".to_string()
            } else {
                "请求失败".to_string()
            };
            DeliveryReply {
                delivered: false,
                status: err.status().map(|status| status.as_u16()),
                error: Some(sanitize_error(&summary)),
            }
        }
    }
}

enum DeliveryFailure {
    Permanent(String),
    Retryable(String),
}

fn load_webhook_secret(webhook: &WebhookConfig) -> Result<crate::kernel::config::Secret, String> {
    let source: SecretRef = webhook
        .secret()
        .ok_or_else(|| "webhook 密钥未配置".to_string())?;
    source
        .load()
        .map_err(|err| sanitize_error(&format!("webhook 密钥不可用：{err}")))
}

struct PreparedDelivery {
    url: String,
    secret: crate::kernel::config::Secret,
    delivery_id: String,
    event_type: String,
    raw_body: Vec<u8>,
    timestamp: i64,
}

fn prepare_delivery(
    notify: &NotifyConfig,
    store: &Store,
    entry: &OutboxEntry,
    now: i64,
) -> Result<PreparedDelivery, DeliveryFailure> {
    let Some(name) = entry.channel.strip_prefix(WEBHOOK_CHANNEL_PREFIX) else {
        return Err(DeliveryFailure::Permanent(format!(
            "未知通道：{}",
            sanitize_error(&entry.channel)
        )));
    };
    let Some(webhook) = notify.webhooks.get(name) else {
        return Err(DeliveryFailure::Permanent("通道未配置".to_string()));
    };
    if entry.event_seq <= 0 {
        return Err(DeliveryFailure::Permanent("事件不存在".to_string()));
    }
    let events = store
        .events_after(entry.profile_id, entry.event_seq - 1, None, 1)
        .map_err(|err| DeliveryFailure::Permanent(sanitize_error(&err.to_string())))?;
    let Some(event) = events
        .into_iter()
        .next()
        .filter(|e| e.seq == entry.event_seq)
    else {
        return Err(DeliveryFailure::Permanent("事件不存在".to_string()));
    };
    let event_type = EventType::parse(&event.event_type)
        .ok_or_else(|| DeliveryFailure::Permanent("未知事件类型".to_string()))?;
    if !webhook.events.contains(&event_type) {
        return Err(DeliveryFailure::Permanent("通道未订阅该事件".to_string()));
    }
    let record = event_record(&event)
        .map_err(|err| DeliveryFailure::Permanent(sanitize_error(err.message())))?;
    let raw_body = webhook_body(
        record.event_type.as_str(),
        record.seq,
        record.created_at,
        record.profile_id,
        record.run_id.as_deref(),
        record.data,
    )
    .map_err(DeliveryFailure::Permanent)?;
    let secret = load_webhook_secret(webhook).map_err(DeliveryFailure::Permanent)?;
    Ok(PreparedDelivery {
        url: webhook.url.clone(),
        secret,
        delivery_id: entry.id.to_string(),
        event_type: record.event_type.as_str().to_string(),
        raw_body,
        timestamp: now,
    })
}

/// 认领并投递至多一条到期的 outbox 行；没有可认领行返回 `None`。
pub async fn dispatch_once(
    notify: &NotifyConfig,
    store: &mut Store,
    now: i64,
) -> Result<Option<OutboxEntry>, KernelError> {
    let claimed = store
        .claim_outbox(now, OUTBOX_LEASE_SECS, 1)
        .map_err(KernelError::from)?;
    let Some(entry) = claimed.into_iter().next() else {
        return Ok(None);
    };
    let attempt = entry.attempts;
    let prepared = prepare_delivery(notify, store, &entry, now);
    let delivery_started = std::time::Instant::now();
    let delivery = match prepared {
        Ok(prepared) => match shared_webhook_client() {
            Ok(client) => {
                let reply = post_webhook(
                    &client,
                    &prepared.url,
                    prepared.secret.expose(),
                    &prepared.delivery_id,
                    &prepared.event_type,
                    &prepared.raw_body,
                    prepared.timestamp,
                )
                .await;
                if reply.delivered {
                    Ok(())
                } else {
                    Err(DeliveryFailure::Retryable(
                        reply
                            .error
                            .unwrap_or_else(|| "webhook 投递失败".to_string()),
                    ))
                }
            }
            Err(err) => Err(DeliveryFailure::Retryable(sanitize_error(err.message()))),
        },
        Err(failure) => Err(failure),
    };
    let finish_now = now.saturating_add(delivery_started.elapsed().as_secs() as i64);
    let outcome = match delivery {
        Ok(()) => OutboxOutcome::Delivered,
        Err(DeliveryFailure::Permanent(error)) => OutboxOutcome::Dead {
            error: sanitize_error(&error),
        },
        Err(DeliveryFailure::Retryable(error)) => {
            let max_attempts = i64::from(notify.max_attempts.max(1));
            if attempt >= max_attempts {
                OutboxOutcome::Dead {
                    error: sanitize_error(&error),
                }
            } else {
                let delay = retry_delay_secs(attempt, random_jitter());
                OutboxOutcome::Retry {
                    next_at: finish_now.saturating_add(delay),
                    error: sanitize_error(&error),
                }
            }
        }
    };
    let outcome_label = match &outcome {
        OutboxOutcome::Delivered => "delivered",
        OutboxOutcome::Retry { .. } => "retry",
        OutboxOutcome::Dead { .. } => "dead",
    };
    if let Some(metrics) = crate::kernel::metrics::metrics_for_path(store.path()) {
        metrics.record_outbox_delivery(outcome_label, delivery_started.elapsed().as_secs_f64());
    }
    let finished = store
        .finish_outbox(entry.id, attempt, outcome, finish_now)
        .map_err(KernelError::from)?;
    Ok(Some(finished))
}

/// 处理当前全部到期 outbox 行（逐条认领，成功后重查直到没有到期行）。
pub async fn dispatch_due(
    notify: &NotifyConfig,
    store: &mut Store,
    now: i64,
) -> Result<DispatchReport, KernelError> {
    let mut report = DispatchReport::default();
    loop {
        let Some(entry) = dispatch_once(notify, store, now).await? else {
            break;
        };
        report.claimed += 1;
        match entry.state {
            OutboxState::Delivered => report.delivered += 1,
            OutboxState::Pending => report.retried += 1,
            OutboxState::Dead => report.dead += 1,
            OutboxState::Delivering => {}
        }
    }
    Ok(report)
}

fn sample_event_payload(event_type: EventType, now: i64) -> Value {
    match event_type {
        EventType::RunWaiting => json!({ "reason": "manual" }),
        EventType::RunDone
        | EventType::RunFailed
        | EventType::RunDead
        | EventType::RunCancelled
        | EventType::SessionExpired => json!({}),
        EventType::ChallengePending => json!({
            "challenge_id": "notify-test-challenge",
            "purpose": "platform",
            "kind": "image",
            "expires_at": now.saturating_add(300),
        }),
        EventType::ChallengeExpired => json!({
            "challenge_id": "notify-test-challenge",
            "purpose": "platform",
            "kind": "image",
        }),
        EventType::QuestionUnsupported => json!({
            "run_id": "notify-test-run",
            "task_point_key": "notify-test-point",
            "unsupported_count": 1,
            "raw_types": { "test": 1 },
            "qids": ["notify-test-qid"],
            "truncated": false,
        }),
        EventType::StudyClaimExhausted => json!({
            "run_id": "notify-test-run",
            "task_point_key": "notify-test-point",
            "attempts": 1,
            "limit": 1,
        }),
    }
}

/// 本地管理 `xxt notify test [<channel>]`：立刻构造一条测试事件并直接投递一次，返回结果。
/// 不写事件表 / outbox，不进入重试循环。`channel` 省略时要求仅配置了一个 webhook。
pub async fn notify_test(
    notify: &NotifyConfig,
    channel: Option<&str>,
    now: i64,
) -> Result<NotifyTestResult, KernelError> {
    let name = match channel.map(str::trim).filter(|name| !name.is_empty()) {
        Some(raw) => raw
            .strip_prefix(WEBHOOK_CHANNEL_PREFIX)
            .unwrap_or(raw)
            .to_string(),
        None => {
            let names: Vec<&str> = notify.webhooks.keys().map(String::as_str).collect();
            match names.as_slice() {
                [only] => (*only).to_string(),
                [] => {
                    return Err(KernelError::new(
                        ErrorCode::InvalidArgs,
                        "未配置任何 webhook 通道",
                    ))
                }
                _ => {
                    return Err(KernelError::new(
                        ErrorCode::InvalidArgs,
                        "配置了多个 webhook 通道，请指定 channel",
                    ))
                }
            }
        }
    };
    let Some(webhook) = notify.webhooks.get(&name) else {
        return Err(KernelError::new(
            ErrorCode::InvalidArgs,
            format!("未知的 webhook 通道：{name}"),
        ));
    };
    let event_type = webhook
        .events
        .first()
        .copied()
        .unwrap_or(EventType::RunWaiting);
    let delivery_id = format!("test-{}", crate::kernel::random_hex(12));
    let body = webhook_body(
        event_type.as_str(),
        0,
        now,
        0,
        None,
        sample_event_payload(event_type, now),
    )
    .map_err(KernelError::internal)?;
    let secret = match load_webhook_secret(webhook) {
        Ok(secret) => secret,
        Err(error) => {
            return Ok(NotifyTestResult {
                channel: name,
                delivery_id,
                event_type: event_type.as_str().to_string(),
                delivered: false,
                status: None,
                error: Some(sanitize_error(&error)),
            })
        }
    };
    let client = match shared_webhook_client() {
        Ok(client) => client,
        Err(err) => {
            return Ok(NotifyTestResult {
                channel: name,
                delivery_id,
                event_type: event_type.as_str().to_string(),
                delivered: false,
                status: None,
                error: Some(sanitize_error(err.message())),
            })
        }
    };
    let reply = post_webhook(
        &client,
        &webhook.url,
        secret.expose(),
        &delivery_id,
        event_type.as_str(),
        &body,
        now,
    )
    .await;
    Ok(NotifyTestResult {
        channel: name,
        delivery_id,
        event_type: event_type.as_str().to_string(),
        delivered: reply.delivered,
        status: reply.status,
        error: reply.error.map(|err| sanitize_error(&err)),
    })
}

async fn wait_shutdown(rx: &mut watch::Receiver<bool>) {
    if *rx.borrow() {
        return;
    }
    loop {
        if rx.changed().await.is_err() {
            return;
        }
        if *rx.borrow() {
            return;
        }
    }
}

async fn drain_for_shutdown(notify: &NotifyConfig, store: &mut Store) -> Result<(), KernelError> {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(OUTBOX_SHUTDOWN_DRAIN_SECS);
    let mut backoff_ms = 50u64;
    loop {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            break;
        }
        match tokio::time::timeout(remaining, dispatch_once(notify, store, unix_now())).await {
            Ok(Ok(Some(_))) => {
                backoff_ms = 50;
                continue;
            }
            Ok(Ok(None)) => break,
            Ok(Err(err)) => {
                tracing::warn!(
                    code = err.code().as_str(),
                    "outbox 停机排空单轮失败，退避重试"
                );
                let sleep = Duration::from_millis(backoff_ms).min(remaining);
                tokio::time::sleep(sleep).await;
                backoff_ms = (backoff_ms * 2).min(500);
            }
            Err(_) => break,
        }
    }
    Ok(())
}

async fn sleep_or_shutdown(shutdown: &mut watch::Receiver<bool>, delay: Duration) -> bool {
    if *shutdown.borrow() {
        return true;
    }
    tokio::select! {
        _ = tokio::time::sleep(delay) => *shutdown.borrow(),
        _ = wait_shutdown(shutdown) => true,
    }
}

/// 空闲等待：定时兜底与事件唤醒二者先到者生效；事件写入在本进程内立即投递 outbox。
async fn sleep_or_wake(
    shutdown: &mut watch::Receiver<bool>,
    wake: &mut watch::Receiver<u64>,
    delay: Duration,
) -> bool {
    if *shutdown.borrow() {
        return true;
    }
    tokio::select! {
        _ = tokio::time::sleep(delay) => *shutdown.borrow(),
        _ = wait_shutdown(shutdown) => true,
        changed = wake.changed() => {
            if changed.is_err() {
                // 唤醒器已关闭时退回纯定时等待，避免空转。
                tokio::select! {
                    _ = tokio::time::sleep(delay) => *shutdown.borrow(),
                    _ = wait_shutdown(shutdown) => true,
                }
            } else {
                *shutdown.borrow()
            }
        }
    }
}

/// serve 进程内的 outbox dispatcher 循环：启动即处理到期行，空闲时短间隔轮询；
/// 单轮 DB/客户端错误做有界退避重试而不退出；收到 shutdown 后停止领取新行并在限时内排空。
pub async fn run_outbox_dispatcher(
    db_path: PathBuf,
    notify: NotifyConfig,
    mut shutdown: watch::Receiver<bool>,
) -> Result<(), KernelError> {
    let mut store: Option<Store> = None;
    let mut backoff_ms = 100u64;
    // 订阅事件写入通知：事务提交后的 outbox 行立即被认领，不等下一轮 200 ms 轮询。
    let mut wake = crate::kernel::events::global_event_notify().subscribe();
    loop {
        if *shutdown.borrow() {
            if let Some(store) = store.as_mut() {
                let _ = drain_for_shutdown(&notify, store).await;
            }
            return Ok(());
        }
        if store.is_none() {
            match Store::open(&db_path) {
                Ok(opened) => {
                    store = Some(opened);
                    backoff_ms = 100;
                }
                Err(err) => {
                    let code = KernelError::from(err).code();
                    tracing::warn!(
                        code = code.as_str(),
                        "outbox dispatcher 打开数据库失败，退避重试"
                    );
                    let delay = Duration::from_millis(backoff_ms);
                    backoff_ms = (backoff_ms * 2).min(5_000);
                    let _ = sleep_or_shutdown(&mut shutdown, delay).await;
                    continue;
                }
            }
        }
        let result = match store.as_mut() {
            Some(store) => dispatch_due(&notify, store, unix_now()).await,
            None => continue,
        };
        match result {
            Ok(report) => {
                backoff_ms = 100;
                if report.claimed == 0 {
                    let _ = sleep_or_wake(
                        &mut shutdown,
                        &mut wake,
                        Duration::from_millis(OUTBOX_POLL_MILLIS),
                    )
                    .await;
                }
            }
            Err(err) => {
                tracing::warn!(
                    code = err.code().as_str(),
                    "outbox dispatcher 单轮失败，退避重试"
                );
                // 丢弃连接并在退避后重开，避免复用处于错误状态的连接。
                store = None;
                let delay = Duration::from_millis(backoff_ms);
                backoff_ms = (backoff_ms * 2).min(5_000);
                let _ = sleep_or_shutdown(&mut shutdown, delay).await;
            }
        }
    }
}
