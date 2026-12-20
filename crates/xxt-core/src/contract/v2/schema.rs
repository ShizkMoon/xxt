//! `xxt.schema/v1`：`xxt schema <id>` 的输出（设计 §5.6）。
//!
//! `args` / `output` 都是 `schemars` 从命令类型派生的 JSON Schema 原文，不在这里改写。

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::SchemaDocVersion;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SchemaDoc {
    pub schema_version: SchemaDocVersion,
    /// 命令 id（manifest 的 `id`）。
    pub id: String,
    /// 命令输入 JSON Schema。
    pub args: Value,
    /// 命令输出 JSON Schema。
    pub output: Value,
}
