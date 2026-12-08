//! `xxt.asset-manifest/v1`（architecture.md §6.3）：物化结果。target 与 question-set 同一类型。

use serde::{Deserialize, Serialize};

use super::question_set::{AssetRole, AssetSource, Target};
use super::{required_nullable, AssetManifestVersion};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssetManifest {
    pub schema_version: AssetManifestVersion,
    pub target: Target,
    /// 顺序与 question-set 的 `assets` 一致。
    pub assets: Vec<ManifestAsset>,
    pub stats: Stats,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AssetStatus {
    Materialized,
    Failed,
}

/// 与 question-set 的 `AssetRef` 差一处：这里描述字节已经落到临时根下，多了 `path`/`error`。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ManifestAsset {
    pub id: String,
    pub qid: String,
    #[serde(deserialize_with = "required_nullable")]
    pub child_id: Option<String>,
    pub role: AssetRole,
    #[serde(deserialize_with = "required_nullable")]
    pub option_key: Option<String>,
    pub source: AssetSource,
    pub status: AssetStatus,
    /// 绝对路径，必须位于临时根下；`failed` 时为 null。键必填，值可为 null。
    #[serde(deserialize_with = "required_nullable")]
    pub path: Option<String>,
    #[serde(deserialize_with = "required_nullable")]
    pub filename: Option<String>,
    #[serde(deserialize_with = "required_nullable")]
    pub mime: Option<String>,
    #[serde(deserialize_with = "required_nullable")]
    pub bytes: Option<u64>,
    #[serde(deserialize_with = "required_nullable")]
    pub sha256: Option<String>,
    /// `failed` 时的原因，`materialized` 时为 null。键必填，值可为 null。
    #[serde(deserialize_with = "required_nullable")]
    pub error: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Stats {
    pub requested: u32,
    pub materialized: u32,
    pub failed: u32,
    /// 成功物化的字节总和。
    pub bytes: u64,
}
