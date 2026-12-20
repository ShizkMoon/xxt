//! 行类型与枚举：字段名与 §5.7 的列一一对应。
//!
//! 敏感字段（加密 cookie、加密登录上下文、API key 明文与哈希、手机号）在 `Debug` 里一律打码，
//! 不让它们随日志、断言失败信息或 panic 输出漏出去。

use std::fmt;

use rusqlite::types::{FromSql, FromSqlError, FromSqlResult, ToSql, ToSqlOutput, ValueRef};

/// 把 SQLite 的 TEXT 列映射成受约束的枚举：写出 `as_str` 用同一个字面量。
macro_rules! string_enum {
    ($(#[$meta:meta])* $vis:vis enum $name:ident { $($variant:ident => $text:literal),+ $(,)? }) => {
        $(#[$meta])*
        #[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
        $vis enum $name {
            $($variant),+
        }

        impl $name {
            /// 全部取值，按声明顺序（也是 encode 的规范顺序）。
            pub const ALL: &'static [$name] = &[$($name::$variant),+];

            pub const fn as_str(self) -> &'static str {
                match self {
                    $($name::$variant => $text),+
                }
            }

            pub fn parse(raw: &str) -> Option<Self> {
                match raw {
                    $($text => Some($name::$variant),)+
                    _ => None,
                }
            }
        }

        impl fmt::Display for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str(self.as_str())
            }
        }

        impl ToSql for $name {
            fn to_sql(&self) -> rusqlite::Result<ToSqlOutput<'_>> {
                Ok(self.as_str().into())
            }
        }

        impl FromSql for $name {
            fn column_result(value: ValueRef<'_>) -> FromSqlResult<Self> {
                let raw = value.as_str()?;
                Self::parse(raw).ok_or_else(|| {
                    FromSqlError::Other(Box::new(std::io::Error::new(
                        std::io::ErrorKind::InvalidData,
                        format!("未知的 {} 值：{raw}", stringify!($name)),
                    )))
                })
            }
        }
    };
}

string_enum!(
    /// `runs.kind`：一切 durable 执行。
    pub enum RunKind {
        Study => "study",
        Submit => "submit",
        Materialize => "materialize",
    }
);

string_enum!(
    /// `runs.state`
    pub enum RunState {
        Running => "running",
        Waiting => "waiting",
        Done => "done",
        Failed => "failed",
        Dead => "dead",
        Cancelled => "cancelled",
    }
);

impl RunState {
    /// 占住 `runs_active` 部分唯一索引的两个状态。
    pub fn is_active(self) -> bool {
        matches!(self, Self::Running | Self::Waiting)
    }
}

string_enum!(
    /// `runs.waiting_reason`
    pub enum WaitingReason {
        Answer => "answer",
        Captcha => "captcha",
        Rate => "rate",
        Window => "window",
        Manual => "manual",
        Auth => "auth",
    }
);

string_enum!(
    /// `captchas.purpose`
    pub enum CaptchaPurpose {
        Platform => "platform",
        Login => "login",
    }
);

string_enum!(
    /// `captchas.state`
    pub enum CaptchaState {
        Pending => "pending",
        Solving => "solving",
        Consumed => "consumed",
        Failed => "failed",
        Expired => "expired",
    }
);

string_enum!(
    /// `write_intents.state`
    pub enum WriteIntentState {
        Intent => "intent",
        Confirmed => "confirmed",
        Unknown => "unknown",
        Failed => "failed",
    }
);

string_enum!(
    /// `outbox.state`
    pub enum OutboxState {
        Pending => "pending",
        Delivering => "delivering",
        Delivered => "delivered",
        Dead => "dead",
    }
);

string_enum!(
    /// API key 作用域，与 manifest 的 `scope` 同词表。
    pub enum ApiScope {
        Read => "read",
        Act => "act",
        Admin => "admin",
    }
);

fn redacted_bytes(bytes: &[u8]) -> String {
    format!("<{} bytes redacted>", bytes.len())
}

fn redacted_option_bytes(bytes: &Option<Vec<u8>>) -> String {
    match bytes {
        Some(bytes) => redacted_bytes(bytes),
        None => "None".to_string(),
    }
}

/// `profiles` 一行。
#[derive(Clone, PartialEq, Eq)]
pub struct Profile {
    pub id: i64,
    pub phone: String,
    pub name: String,
    pub uid: String,
    pub fid: String,
    pub cookie_blob_enc: Vec<u8>,
    pub created_at: i64,
    pub last_login_at: Option<i64>,
}

impl fmt::Debug for Profile {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Profile")
            .field("id", &self.id)
            .field("phone", &"<redacted>")
            .field("name", &self.name)
            .field("uid", &self.uid)
            .field("fid", &self.fid)
            .field("cookie_blob_enc", &redacted_bytes(&self.cookie_blob_enc))
            .field("created_at", &self.created_at)
            .field("last_login_at", &self.last_login_at)
            .finish()
    }
}

/// 新增 profile 的入参（登录成功时写入）。
#[derive(Clone, PartialEq, Eq)]
pub struct NewProfile {
    pub phone: String,
    pub name: String,
    pub uid: String,
    pub fid: String,
    pub cookie_blob_enc: Vec<u8>,
}

impl fmt::Debug for NewProfile {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("NewProfile")
            .field("phone", &"<redacted>")
            .field("name", &self.name)
            .field("uid", &self.uid)
            .field("fid", &self.fid)
            .field("cookie_blob_enc", &redacted_bytes(&self.cookie_blob_enc))
            .finish()
    }
}

/// `runs` 一行。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Run {
    pub id: String,
    pub profile_id: i64,
    pub kind: RunKind,
    pub state: RunState,
    pub waiting_reason: Option<WaitingReason>,
    pub not_before: Option<i64>,
    pub checkpoint: String,
    pub result: Option<String>,
    pub input_digest: String,
    pub attempts: i64,
    pub lease_owner: Option<String>,
    pub lease_until: Option<i64>,
    pub created_at: i64,
    pub updated_at: i64,
}

/// 新建 run 的入参。初始状态固定为 `running`。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NewRun {
    pub id: String,
    pub profile_id: i64,
    pub kind: RunKind,
    pub input_digest: String,
    pub checkpoint: String,
}

/// `captchas` 一行（统一 challenge）。
#[derive(Clone, PartialEq, Eq)]
pub struct Captcha {
    pub id: String,
    pub profile_id: Option<i64>,
    pub run_id: Option<String>,
    pub purpose: CaptchaPurpose,
    pub kind: String,
    pub scope: String,
    pub state: CaptchaState,
    pub payload: String,
    pub context_enc: Option<Vec<u8>>,
    pub solver: String,
    pub attempts: i64,
    pub expires_at: i64,
    pub lease_until: Option<i64>,
    pub created_at: i64,
    pub consumed_at: Option<i64>,
    pub failed_at: Option<i64>,
}

impl fmt::Debug for Captcha {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Captcha")
            .field("id", &self.id)
            .field("profile_id", &self.profile_id)
            .field("run_id", &self.run_id)
            .field("purpose", &self.purpose)
            .field("kind", &self.kind)
            .field("scope", &self.scope)
            .field("state", &self.state)
            .field("payload", &self.payload)
            .field("context_enc", &redacted_option_bytes(&self.context_enc))
            .field("solver", &self.solver)
            .field("attempts", &self.attempts)
            .field("expires_at", &self.expires_at)
            .field("lease_until", &self.lease_until)
            .field("created_at", &self.created_at)
            .field("consumed_at", &self.consumed_at)
            .field("failed_at", &self.failed_at)
            .finish()
    }
}

/// 新建 challenge 的入参。初始状态 `pending`、`solver` 为空、`attempts = 0`。
#[derive(Clone, PartialEq, Eq)]
pub struct NewCaptcha {
    pub id: String,
    pub profile_id: Option<i64>,
    pub run_id: Option<String>,
    pub purpose: CaptchaPurpose,
    pub kind: String,
    pub scope: String,
    pub payload: String,
    pub context_enc: Option<Vec<u8>>,
    pub expires_at: i64,
}

impl fmt::Debug for NewCaptcha {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("NewCaptcha")
            .field("id", &self.id)
            .field("profile_id", &self.profile_id)
            .field("run_id", &self.run_id)
            .field("purpose", &self.purpose)
            .field("kind", &self.kind)
            .field("scope", &self.scope)
            .field("payload", &self.payload)
            .field("context_enc", &redacted_option_bytes(&self.context_enc))
            .field("expires_at", &self.expires_at)
            .finish()
    }
}

/// `write_intents` 一行：跨 run 的写幂等账本。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WriteIntent {
    pub profile_id: i64,
    pub business_key: String,
    pub run_id: String,
    pub step_key: String,
    pub request_digest: String,
    pub state: WriteIntentState,
    pub response_ref: Option<String>,
    pub created_at: i64,
    pub confirmed_at: Option<i64>,
}

/// 登记写意图的入参。主键是 `(profile_id, business_key)`。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NewWriteIntent {
    pub profile_id: i64,
    pub business_key: String,
    pub run_id: String,
    pub step_key: String,
    pub request_digest: String,
}

/// `record_write_intent` 的结果：`created = false` 表示同一业务键已登记过且摘要一致。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WriteIntentOutcome {
    pub intent: WriteIntent,
    pub created: bool,
}

/// `events` 一行。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Event {
    pub seq: i64,
    pub profile_id: i64,
    pub run_id: Option<String>,
    pub event_type: String,
    pub payload: String,
    pub created_at: i64,
}

/// 追加事件的入参。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NewEvent {
    pub profile_id: i64,
    pub run_id: Option<String>,
    pub event_type: String,
    pub payload: String,
}

/// `outbox` 一行：每个事件 × 匹配通道一条。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OutboxEntry {
    pub id: i64,
    pub profile_id: i64,
    pub event_seq: i64,
    pub channel: String,
    pub state: OutboxState,
    pub attempts: i64,
    pub next_at: i64,
    pub lease_until: Option<i64>,
    pub last_error: Option<String>,
    pub created_at: i64,
    pub delivered_at: Option<i64>,
}

/// 入队 outbox 的入参。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NewOutbox {
    pub profile_id: i64,
    pub event_seq: i64,
    pub channel: String,
    pub next_at: i64,
}

/// 一次认领的结局。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum OutboxOutcome {
    Delivered,
    Retry { next_at: i64, error: String },
    Dead { error: String },
}

/// `api_keys` 一行。库里只有哈希与前缀，没有明文 key。
#[derive(Clone, PartialEq, Eq)]
pub struct ApiKey {
    pub id: String,
    pub label: String,
    pub key_prefix: String,
    pub key_hash: String,
    pub profile_id: Option<i64>,
    pub scopes: Vec<ApiScope>,
    pub created_at: i64,
    pub last_used_at: Option<i64>,
    pub revoked_at: Option<i64>,
}

impl ApiKey {
    pub fn is_revoked(&self) -> bool {
        self.revoked_at.is_some()
    }
}

impl fmt::Debug for ApiKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ApiKey")
            .field("id", &self.id)
            .field("label", &self.label)
            .field("key_prefix", &self.key_prefix)
            .field("key_hash", &"<redacted>")
            .field("profile_id", &self.profile_id)
            .field("scopes", &self.scopes)
            .field("created_at", &self.created_at)
            .field("last_used_at", &self.last_used_at)
            .field("revoked_at", &self.revoked_at)
            .finish()
    }
}

/// 创建 key 的入参。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NewApiKey {
    pub label: String,
    pub profile_id: Option<i64>,
    pub scopes: Vec<ApiScope>,
}

/// 创建 key 的结果：`key` 明文只在这里出现一次，`Debug` 打码。
#[derive(Clone, PartialEq, Eq)]
pub struct IssuedApiKey {
    pub key: String,
    pub api_key: ApiKey,
}

impl fmt::Debug for IssuedApiKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("IssuedApiKey")
            .field("key", &"<redacted>")
            .field("api_key", &self.api_key)
            .finish()
    }
}
