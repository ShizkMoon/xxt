//! 本机 API key 管理入口（设计 §5.6、§5.9）：create / list / revoke / authenticate。
//!
//! 明文 `xxt_<prefix>_<secret>` 只在 [`create_key`] 的返回值里出现一次；列表与审计输出
//! 使用 [`KeySummary`]，不含明文与哈希。认证由 [`Store::verify_api_key`] 常量时间比较哈希
//! 并拒绝已吊销 key。

use std::fmt;

use serde::ser::SerializeStruct as _;
use serde::{Serialize, Serializer};

use crate::kernel::error::{ErrorCode, KernelError};
use crate::kernel::store::{ApiKey, ApiScope, NewApiKey, Store};
use xxt_core::contract::v2::manifest::Scope;

/// key 明文前缀，与设计 `xxt_<prefix>_<secret>` 一致。
pub const KEY_PREFIX: &str = "xxt_";

/// 对外安全展示的 key 行（无 `key_hash`、无明文）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KeySummary {
    pub id: String,
    pub label: String,
    pub key_prefix: String,
    pub profile_id: Option<i64>,
    pub scopes: Vec<ApiScope>,
    pub created_at: i64,
    pub last_used_at: Option<i64>,
    pub revoked_at: Option<i64>,
}

impl From<ApiKey> for KeySummary {
    fn from(key: ApiKey) -> Self {
        Self {
            id: key.id,
            label: key.label,
            key_prefix: key.key_prefix,
            profile_id: key.profile_id,
            scopes: key.scopes,
            created_at: key.created_at,
            last_used_at: key.last_used_at,
            revoked_at: key.revoked_at,
        }
    }
}

impl Serialize for KeySummary {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut state = serializer.serialize_struct("KeySummary", 8)?;
        state.serialize_field("id", &self.id)?;
        state.serialize_field("label", &self.label)?;
        state.serialize_field("key_prefix", &self.key_prefix)?;
        state.serialize_field("profile_id", &self.profile_id)?;
        let scopes: Vec<&'static str> = self.scopes.iter().map(|scope| scope.as_str()).collect();
        state.serialize_field("scopes", &scopes)?;
        state.serialize_field("created_at", &self.created_at)?;
        state.serialize_field("last_used_at", &self.last_used_at)?;
        state.serialize_field("revoked_at", &self.revoked_at)?;
        state.end()
    }
}

/// 创建结果：`key` 明文只在这里出现一次（`Debug` 打码）；序列化给 CLI 打印一次。
#[derive(Clone, PartialEq, Eq, Serialize)]
pub struct CreatedKey {
    pub key: String,
    #[serde(flatten)]
    pub summary: KeySummary,
}

impl fmt::Debug for CreatedKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CreatedKey")
            .field("key", &"<redacted>")
            .field("summary", &self.summary)
            .finish()
    }
}

/// 解析 `--scope read,act` 形式的 scope 列表：逗号分隔，支持 `read` / `act` / `admin`，
/// 去空白；至少一个且不重复（重复合法但只保留一次）。
pub fn parse_scopes(raw: &str) -> Result<Vec<ApiScope>, KernelError> {
    let mut scopes = Vec::new();
    for part in raw.split(',') {
        let part = part.trim();
        if part.is_empty() {
            continue;
        }
        let scope = ApiScope::parse(part).ok_or_else(|| {
            KernelError::new(
                ErrorCode::InvalidArgs,
                format!("未知的 scope：{part}（可用 read / act / admin）"),
            )
        })?;
        if !scopes.contains(&scope) {
            scopes.push(scope);
        }
    }
    if scopes.is_empty() {
        return Err(KernelError::new(
            ErrorCode::InvalidArgs,
            "至少需要一个 scope（read / act / admin）",
        ));
    }
    Ok(scopes)
}

/// 创建 API key；传入 `profile_id` 时校验 profile 存在。返回明文 key 一次。
pub fn create_key(
    store: &mut Store,
    label: &str,
    scopes: &[ApiScope],
    profile_id: Option<i64>,
    now: i64,
) -> Result<CreatedKey, KernelError> {
    let label = label.trim();
    if label.is_empty() {
        return Err(KernelError::new(ErrorCode::InvalidArgs, "label 不能为空"));
    }
    if scopes.is_empty() {
        return Err(KernelError::new(
            ErrorCode::InvalidArgs,
            "至少需要一个 scope（read / act / admin）",
        ));
    }
    if let Some(profile_id) = profile_id {
        if profile_id <= 0 {
            return Err(KernelError::new(
                ErrorCode::InvalidArgs,
                "profile_id 必须为正整数",
            ));
        }
        let exists = store.profile(profile_id).map_err(KernelError::from)?;
        if exists.is_none() {
            return Err(KernelError::new(
                ErrorCode::NotFound,
                format!("找不到 profile：{profile_id}"),
            ));
        }
    }
    let issued = store
        .create_api_key(
            NewApiKey {
                label: label.to_string(),
                profile_id,
                scopes: scopes.to_vec(),
            },
            now,
        )
        .map_err(KernelError::from)?;
    Ok(CreatedKey {
        key: issued.key,
        summary: KeySummary::from(issued.api_key),
    })
}

/// 列出全部 key（含已吊销），按创建时间升序；不含明文与哈希。
pub fn list_keys(store: &Store) -> Result<Vec<KeySummary>, KernelError> {
    let rows = store.list_api_keys().map_err(KernelError::from)?;
    Ok(rows.into_iter().map(KeySummary::from).collect())
}

/// 吊销 key（幂等，保留首次 `revoked_at`）；找不到返回 `NotFound`。
pub fn revoke_key(store: &mut Store, id: &str, now: i64) -> Result<KeySummary, KernelError> {
    let key = store.revoke_api_key(id, now).map_err(KernelError::from)?;
    Ok(KeySummary::from(key))
}

/// 认证 Bearer key 明文：常量时间哈希比较、刷新 `last_used_at`、拒绝已吊销。
pub fn authenticate_key(
    store: &mut Store,
    presented: &str,
    now: i64,
) -> Result<Option<ApiKey>, KernelError> {
    store
        .verify_api_key(presented, now)
        .map_err(KernelError::from)
}

/// manifest / 命令的 scope 与 key 的 `scopes` 精确匹配（不隐含继承：`act` 不自动带 `read`）。
pub fn allows_scope(key: &ApiKey, scope: Scope) -> bool {
    let wanted = api_scope_for(scope);
    key.scopes.contains(&wanted)
}

pub const fn api_scope_for(scope: Scope) -> ApiScope {
    match scope {
        Scope::Read => ApiScope::Read,
        Scope::Act => ApiScope::Act,
        Scope::Admin => ApiScope::Admin,
    }
}
