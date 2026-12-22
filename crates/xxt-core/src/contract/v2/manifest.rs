//! `xxt.manifest/v1`：命令面自描述（设计 §5.6）。
//!
//! 每条命令列 `id`、`cli`、`summary`、`scope`、`requires_profile`、`args` / `output` schema
//! 引用、`effect`、`idempotent`、`durable`、`pauses`。清单由内核注册表从命令注册项派生，
//! 这里只有线上类型。

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use super::{wire_enum, ManifestVersion};

wire_enum!(all
    /// 调用所需的最小权限：`read` = 只读 / 物化 / 状态 / 事件；`act` = 写；`admin` = 本机管理。
    #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
    pub enum Scope {
        Read => "read", Act => "act", Admin => "admin",
    }
);

wire_enum!(all
    /// 命令的副作用类别：只读、物化资产或写平台状态。
    #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
    pub enum Effect {
        Read => "read", Materialize => "materialize", Write => "write",
    }
);

wire_enum!(all
    /// durable 命令可能停下来的等待原因，与 `runs.waiting_reason` 同一套取值（§5.7）。
    #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
    pub enum PauseKind {
        Answer => "answer", Captcha => "captcha", Rate => "rate", Window => "window", Manual => "manual", Auth => "auth",
    }
);

wire_enum!(plain
    /// `xxt schema <id>` 输出里 `args` / `output` 两个字段的名字。
    #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
    pub enum SchemaPart {
        Args => "args", Output => "output",
    }
);

/// 指向某条命令某一份 schema 的引用：`xxt schema <command>` 的 `<part>` 字段即该 schema。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SchemaRef {
    pub command: String,
    pub part: SchemaPart,
}

/// manifest 里的一条命令。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ManifestCommand {
    pub id: String,
    pub cli: Vec<String>,
    pub summary: String,
    pub scope: Scope,
    pub requires_profile: bool,
    pub args: SchemaRef,
    pub output: SchemaRef,
    pub effect: Effect,
    pub idempotent: bool,
    pub durable: bool,
    pub pauses: Vec<PauseKind>,
}

/// `xxt manifest` 的输出对象。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Manifest {
    pub schema_version: ManifestVersion,
    pub commands: Vec<ManifestCommand>,
}
