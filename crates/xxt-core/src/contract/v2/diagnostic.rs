//! `xxt.diagnostic/v1`：`account doctor` 的自检结果（设计 §6）。
//!
//! 每项检查独立给出 `ok`；失败项带稳定 `code`、可读 `message` 与可执行的 `next`，不因某一项
//! 失败而丢掉其余检查结果。检查项不含手机号、cookie、密钥或密码。

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use super::{DiagnosticVersion, ErrorCode, NextStep};

/// `xxt.diagnostic/v1`。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Diagnostic {
    pub schema_version: DiagnosticVersion,
    pub ok: bool,
    pub checks: Vec<DiagnosticCheck>,
}

/// 单项自检结果。`code` / `next` 只在失败时给出。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct DiagnosticCheck {
    pub name: String,
    pub ok: bool,
    pub message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub code: Option<ErrorCode>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next: Option<NextStep>,
}
