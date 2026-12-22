//! `xxt.asset-manifest/v1`（v2，设计 §5.5、§7.1）：资产物化结果。
//!
//! 只包含内容寻址结果与定位字段；不包含 cookie、令牌、objectid、签名 URL 或页面字节。
//! `path` 只在本机 CLI 的 manifest 中出现；HTTP/远程响应会省略该字段，由远程 CLI 按
//! blob 引用本地化。`source` 只记录来源种类，不记录实际地址。

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use super::job::JobStatus;
use super::question_set::AssetRole;
use super::{wire_enum, AssetManifestVersion};

wire_enum!(plain
    /// 素材来源种类（只给种类，不给 objectid 或 URL）。
    #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
    pub enum ManifestSource {
        ObjectId => "objectid", DirectUrl => "direct_url", Material => "material",
    }
);

wire_enum!(plain
    #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
    pub enum AssetStatus {
        Materialized => "materialized", Failed => "failed",
    }
);

/// 一条已物化或失败的资产。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ManifestAsset {
    pub id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub qid: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub child_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub material_id: Option<i64>,
    pub role: AssetRole,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub option_key: Option<String>,
    pub source: ManifestSource,
    pub status: AssetStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub filename: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mime: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bytes: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sha256: Option<String>,
    /// 本机 TempRoot 内 CAS 绝对路径；仅 Local CLI 输出，远程 manifest 不出现。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct AssetStats {
    pub requested: u32,
    pub materialized: u32,
    pub failed: u32,
    pub bytes: u64,
}

/// `xxt.asset-manifest/v1`：一次物化的完整结果。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct AssetManifest {
    pub schema_version: AssetManifestVersion,
    pub assets: Vec<ManifestAsset>,
    pub stats: AssetStats,
}

/// `course.download` / `homework.files` 的输出：同步物化给 manifest，detach 给 job-status。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(untagged)]
pub enum MaterializeOutput {
    Manifest(AssetManifest),
    Job(JobStatus),
}
