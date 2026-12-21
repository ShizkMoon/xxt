//! `api_keys`：创建、按 id 查、按明文校验、吊销。
//!
//! key 形如 `xxt_<prefix>_<secret>`，明文只在创建时返回一次；库里只存 `key_prefix` 与
//! `sha256(明文 key)`。`scopes` 列存逗号分隔的规范顺序（`read,act,admin`），读出时解析回枚举。

use rusqlite::{params, OptionalExtension, Row};
use subtle::ConstantTimeEq as _;

use super::{map_write_error, ApiKey, ApiScope, IssuedApiKey, NewApiKey, Store, StoreError};
use crate::kernel::random_hex;

const COLUMNS: &str = "id, label, key_prefix, key_hash, profile_id, scopes, created_at, \
                       last_used_at, revoked_at";

pub(super) fn sha256_hex(bytes: &[u8]) -> String {
    use sha2::Digest as _;
    use std::fmt::Write as _;

    let digest = sha2::Sha256::digest(bytes);
    let mut hex = String::with_capacity(64);
    for byte in digest {
        let _ = write!(hex, "{byte:02x}");
    }
    hex
}

fn canonical_scopes(scopes: &[ApiScope]) -> Vec<ApiScope> {
    ApiScope::ALL
        .iter()
        .copied()
        .filter(|scope| scopes.contains(scope))
        .collect()
}

fn encode_scopes(scopes: &[ApiScope]) -> String {
    scopes
        .iter()
        .map(|scope| scope.as_str())
        .collect::<Vec<_>>()
        .join(",")
}

fn decode_scopes(raw: &str) -> Result<Vec<ApiScope>, String> {
    let mut scopes = Vec::new();
    for part in raw.split(',').filter(|part| !part.is_empty()) {
        let scope = ApiScope::parse(part).ok_or_else(|| format!("未知的 scope：{part}"))?;
        scopes.push(scope);
    }
    if scopes.is_empty() {
        return Err("scopes 为空".to_string());
    }
    Ok(scopes)
}

fn api_key_row(row: &Row<'_>) -> rusqlite::Result<ApiKey> {
    let raw_scopes: String = row.get(5)?;
    let scopes = decode_scopes(&raw_scopes).map_err(|msg| {
        rusqlite::Error::FromSqlConversionFailure(
            5,
            rusqlite::types::Type::Text,
            Box::new(std::io::Error::new(std::io::ErrorKind::InvalidData, msg)),
        )
    })?;
    Ok(ApiKey {
        id: row.get(0)?,
        label: row.get(1)?,
        key_prefix: row.get(2)?,
        key_hash: row.get(3)?,
        profile_id: row.get(4)?,
        scopes,
        created_at: row.get(6)?,
        last_used_at: row.get(7)?,
        revoked_at: row.get(8)?,
    })
}

impl Store {
    /// 新建 API key。生成 `xxt_<prefix>_<secret>`，只存前缀与 SHA-256；明文放在返回值的
    /// `key` 字段里，仅此一次。`scopes` 至少一个，按 `read,act,admin` 规范顺序去重存储。
    pub fn create_api_key(&mut self, new: NewApiKey, now: i64) -> Result<IssuedApiKey, StoreError> {
        if new.scopes.is_empty() {
            return Err(StoreError::InvalidInput(
                "api key 至少需要一个 scope".to_string(),
            ));
        }
        let scopes = canonical_scopes(&new.scopes);
        let id = random_hex(16);
        let prefix = random_hex(4);
        let key = format!("xxt_{prefix}_{}", random_hex(32));
        let key_hash = sha256_hex(key.as_bytes());
        self.conn()
            .execute(
                "INSERT INTO api_keys (id, label, key_prefix, key_hash, profile_id, scopes,
                                       created_at, last_used_at, revoked_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, NULL, NULL)",
                params![
                    id,
                    new.label,
                    prefix,
                    key_hash,
                    new.profile_id,
                    encode_scopes(&scopes),
                    now
                ],
            )
            .map_err(|err| map_write_error("api_keys", err))?;
        let api_key = self.api_key(&id)?.ok_or_else(|| StoreError::NotFound {
            entity: "api_keys",
            id: id.clone(),
        })?;
        Ok(IssuedApiKey { key, api_key })
    }

    /// 按 id 读一行（包含已吊销的）；没有返回 `None`。
    pub fn api_key(&self, id: &str) -> Result<Option<ApiKey>, StoreError> {
        Ok(self
            .conn()
            .query_row(
                &format!("SELECT {COLUMNS} FROM api_keys WHERE id = ?1"),
                params![id],
                api_key_row,
            )
            .optional()?)
    }

    /// 列出全部 key（含已吊销，按创建时间、id 升序）。行内仍含 `key_hash`，仅限本地管理；
    /// HTTP / CLI 输出用 [`crate::serve::keys::KeySummary`] 脱敏。
    pub fn list_api_keys(&self) -> Result<Vec<ApiKey>, StoreError> {
        let mut stmt = self.conn().prepare(&format!(
            "SELECT {COLUMNS} FROM api_keys ORDER BY created_at ASC, id ASC"
        ))?;
        let rows = stmt.query_map([], api_key_row)?;
        let mut keys = Vec::new();
        for row in rows {
            keys.push(row?);
        }
        Ok(keys)
    }

    /// 用明文 key 校验：算 SHA-256 后与库中每条 hash 做常量时间比较，未吊销时刷新
    /// `last_used_at` 并返回该行。未知或已吊销返回 `None`。
    pub fn verify_api_key(
        &mut self,
        presented: &str,
        now: i64,
    ) -> Result<Option<ApiKey>, StoreError> {
        let key_hash = sha256_hex(presented.as_bytes());
        let mut stmt = self
            .conn()
            .prepare(&format!("SELECT {COLUMNS} FROM api_keys ORDER BY id ASC"))?;
        let rows = stmt.query_map([], api_key_row)?;
        let mut matched: Option<ApiKey> = None;
        for row in rows {
            let record = row?;
            let same = record.key_hash.as_bytes().ct_eq(key_hash.as_bytes()).into();
            if same && matched.is_none() {
                matched = Some(record);
            }
        }
        let Some(mut record) = matched else {
            return Ok(None);
        };
        if record.revoked_at.is_some() {
            return Ok(None);
        }
        let changed = self.conn().execute(
            "UPDATE api_keys SET last_used_at = ?2 WHERE id = ?1 AND revoked_at IS NULL",
            params![record.id, now],
        )?;
        if changed == 0 {
            // 查询与刷新之间被并发吊销：按已吊销处理。
            return Ok(None);
        }
        record.last_used_at = Some(now);
        Ok(Some(record))
    }

    /// 吊销 key；`revoked_at` 只写第一次的值，重复吊销幂等。找不到返回 `NotFound`。
    pub fn revoke_api_key(&mut self, id: &str, now: i64) -> Result<ApiKey, StoreError> {
        let changed = self.conn().execute(
            "UPDATE api_keys SET revoked_at = COALESCE(revoked_at, ?2) WHERE id = ?1",
            params![id, now],
        )?;
        if changed == 0 {
            return Err(StoreError::NotFound {
                entity: "api_keys",
                id: id.to_string(),
            });
        }
        self.api_key(id)?.ok_or_else(|| StoreError::NotFound {
            entity: "api_keys",
            id: id.to_string(),
        })
    }
}
