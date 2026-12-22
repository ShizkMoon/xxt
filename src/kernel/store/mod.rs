//! 新一代 SQLite 存储（设计 §5.7）：8 张表、显式 `IMMEDIATE` 事务与条件更新。
//!
//! 打开 `xxt.db` 设置 `journal_mode=WAL`、`synchronous=NORMAL`、`temp_store=MEMORY`、
//! `busy_timeout=5000`、`foreign_keys=ON`，并用 `PRAGMA user_version` 做前向迁移。
//!
//! 这一层只管「库里的行」：所有时间参数是 Unix 整秒，由调用方传入 `now`（测试注入固定值）；
//! 状态机决策、保护集与网络副作用留给上层。写路径用 `BEGIN IMMEDIATE` 或条件 `UPDATE`
//! 让并发认领只有一个成功，读路径走 WAL 不加锁。

macro_rules! fail {
    ($e:expr $(,)?) => {
        return Err($e)
    };
}
mod api_keys;
mod captchas;
mod checkin_locations;
mod events;
mod outbox;
mod profiles;
pub(crate) mod runs;
pub mod schema;
mod types;
pub(crate) mod write_intents;
pub use captchas::CAPTCHA_LEASE_SECS;
pub use checkin_locations::CheckinLocation as StoredCheckinLocation;
use rusqlite::{Connection, ErrorCode, Transaction, TransactionBehavior};
use std::path::{Path, PathBuf};
pub use types::{
    ApiKey, ApiScope, Captcha, CaptchaPurpose, CaptchaState, Event, IssuedApiKey, NewApiKey,
    NewCaptcha, NewEvent, NewOutbox, NewProfile, NewRun, NewWriteIntent, OutboxEntry,
    OutboxOutcome, OutboxState, Profile, Run, RunKind, RunState, WaitingReason, WriteIntent,
    WriteIntentOutcome, WriteIntentState,
};
#[derive(Debug, thiserror::Error)]
pub enum StoreError {
    #[error("数据库错误：{0}")]
    Sqlite(#[from] rusqlite::Error),
    #[error("数据目录 IO 错误（{path}）：{source}")]
    Io {
        path: String,
        #[source]
        source: std::io::Error,
    },
    #[error("库 schema 版本 {found} 高于程序支持的 {supported}：请升级 xxt")]
    SchemaTooNew { found: i32, supported: i32 },
    #[error("找不到 {entity}：{id}")]
    NotFound { entity: &'static str, id: String },
    #[error("{entity} 冲突：{detail}")]
    Conflict {
        entity: &'static str,
        detail: String,
    },
    #[error("验证码 {id} 当前不可操作（状态 {state}）")]
    CaptchaUnavailable { id: String, state: String },
    #[error("{entity} 租约已失效：{id}")]
    LeaseLost { entity: &'static str, id: String },
    #[error("输入不合法：{0}")]
    InvalidInput(String),
}
impl From<StoreError> for crate::kernel::error::KernelError {
    fn from(err: StoreError) -> Self {
        use crate::kernel::error::{ErrorCode, KernelError};
        match err {
            StoreError::NotFound { entity, id } => {
                KernelError::new(ErrorCode::NotFound, format!("找不到 {entity}：{id}"))
            }
            StoreError::Conflict { entity, detail } => {
                KernelError::new(ErrorCode::Conflict, format!("{entity} 冲突：{detail}"))
            }
            StoreError::CaptchaUnavailable { id, state } => KernelError::new(
                ErrorCode::Conflict,
                format!("验证码 {id} 当前不可操作（状态 {state}）"),
            )
            .with_details(serde_json::json!({ "state": state })),
            StoreError::LeaseLost { entity, id } => {
                KernelError::new(ErrorCode::Conflict, format!("{entity} 租约已失效：{id}"))
            }
            StoreError::InvalidInput(message) => KernelError::new(ErrorCode::InvalidArgs, message),
            StoreError::SchemaTooNew { found, supported } => KernelError::internal(format!(
                "库 schema 版本 {found} 高于程序支持的 {supported}：请升级 xxt"
            )),
            StoreError::Io { path, source } => {
                KernelError::internal(format!("数据目录 IO 错误（{path}）：{source}"))
            }
            StoreError::Sqlite(err) => KernelError::internal(format!("数据库错误：{err}")),
        }
    }
}
/// 一个打开的库连接。`Connection` 不是 `Sync`，并发场景下每个线程各开一个 `Store`；
/// `Store` 记住打开时的路径，供后台心跳 / 并发任务用 [`Store::reopen`] 另开连接。
pub struct Store {
    conn: Connection,
    path: PathBuf,
}
impl Store {
    /// 打开（或创建）`path`，设置连接级 PRAGMA 并跑前向迁移。重复打开幂等。
    pub fn open(path: impl AsRef<Path>) -> Result<Self, StoreError> {
        let path = path.as_ref();
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent).map_err(|source| StoreError::Io {
                    path: parent.display().to_string(),
                    source,
                })?;
            }
        }
        let mut conn = Connection::open(path)?;
        schema::initialize(&mut conn)?;
        Ok(Self {
            conn,
            path: path.to_path_buf(),
        })
    }
    pub fn path(&self) -> &Path {
        &self.path
    }
    /// 用同一路径另开一条独立连接（WAL 下读写互不阻塞）；供后台心跳等并发任务使用。
    pub fn reopen(&self) -> Result<Self, StoreError> {
        Self::open(&self.path)
    }
    pub(super) fn conn(&self) -> &Connection {
        &self.conn
    }
    pub(crate) fn begin_immediate(&self) -> Result<Transaction<'_>, StoreError> {
        Ok(Transaction::new_unchecked(
            &self.conn,
            TransactionBehavior::Immediate,
        )?)
    }
    pub(crate) fn begin_deferred(&self) -> Result<Transaction<'_>, StoreError> {
        Ok(Transaction::new_unchecked(
            &self.conn,
            TransactionBehavior::Deferred,
        )?)
    }
    pub fn check_health(&self) -> Result<(), StoreError> {
        self.conn
            .query_row("SELECT 1", [], |row| row.get::<_, i64>(0))?;
        let version: i32 = self
            .conn
            .query_row("PRAGMA user_version", [], |row| row.get(0))?;
        if version != schema::SCHEMA_VERSION {
            fail! { StoreError::SchemaTooNew {found: version, supported: schema::SCHEMA_VERSION,} };
        }
        Ok(())
    }
}
pub(super) fn map_write_error(entity: &'static str, err: rusqlite::Error) -> StoreError {
    match &err {
        rusqlite::Error::SqliteFailure(failure, _)
            if failure.code == ErrorCode::ConstraintViolation =>
        {
            StoreError::Conflict {
                entity,
                detail: err.to_string(),
            }
        }
        _ => StoreError::Sqlite(err),
    }
}
pub(super) fn ensure_json(column: &str, raw: &str) -> Result<(), StoreError> {
    if serde_json::from_str::<serde_json::Value>(raw).is_err() {
        return Err(StoreError::InvalidInput(format!("{column} 不是合法 JSON")));
    }
    Ok(())
}
