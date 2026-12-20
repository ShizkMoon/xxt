//! `xxt.manifest/v1`：命令面自描述（设计 §5.6）。
//!
//! 每条命令列 `id`、`cli`、`summary`、`scope`、`requires_profile`、`args` / `output` schema
//! 引用、`effect`、`idempotent`、`durable`、`pauses`。清单由内核注册表从命令注册项派生，
//! 这里只有线上类型。

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use super::ManifestVersion;

/// 调用所需的最小权限：`read` = 只读 / 物化 / 状态 / 事件；`act` = 写；`admin` = 本机管理。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum Scope {
    Read,
    Act,
    Admin,
}

impl Scope {
    pub const ALL: [Scope; 3] = [Scope::Read, Scope::Act, Scope::Admin];

    pub const fn as_str(self) -> &'static str {
        match self {
            Scope::Read => "read",
            Scope::Act => "act",
            Scope::Admin => "admin",
        }
    }
}

/// 命令的副作用类别：只读、物化资产或写平台状态。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum Effect {
    Read,
    Materialize,
    Write,
}

impl Effect {
    pub const ALL: [Effect; 3] = [Effect::Read, Effect::Materialize, Effect::Write];

    pub const fn as_str(self) -> &'static str {
        match self {
            Effect::Read => "read",
            Effect::Materialize => "materialize",
            Effect::Write => "write",
        }
    }
}

/// durable 命令可能停下来的等待原因，与 `runs.waiting_reason` 同一套取值（§5.7）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum PauseKind {
    Answer,
    Captcha,
    Rate,
    Window,
    Manual,
    Auth,
}

impl PauseKind {
    pub const ALL: [PauseKind; 6] = [
        PauseKind::Answer,
        PauseKind::Captcha,
        PauseKind::Rate,
        PauseKind::Window,
        PauseKind::Manual,
        PauseKind::Auth,
    ];

    pub const fn as_str(self) -> &'static str {
        match self {
            PauseKind::Answer => "answer",
            PauseKind::Captcha => "captcha",
            PauseKind::Rate => "rate",
            PauseKind::Window => "window",
            PauseKind::Manual => "manual",
            PauseKind::Auth => "auth",
        }
    }
}

/// `xxt schema <id>` 输出里 `args` / `output` 两个字段的名字。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum SchemaPart {
    Args,
    Output,
}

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
