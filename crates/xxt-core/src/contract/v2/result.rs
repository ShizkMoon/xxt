//! `xxt.result/v1`：本机 / 写命令成功后的通用结果（设计 §6、§7.3）。
//!
//! 失败一律走 `xxt.error/v1`；成功结果里只放 profile 摘要、会话摘要与可选的结构化 `data`，
//! 不含 cookie、令牌、密码或手机号明文。

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::{ChallengeResponse, ResultVersion};

/// profile 的公开摘要：手机号只给脱敏形式。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ProfileSummary {
    pub id: i64,
    pub phone_masked: String,
    pub name: String,
    pub uid: String,
    pub fid: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_login_at: Option<i64>,
}

/// 一次登录写入的会话摘要（不暴露 cookie 内容）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SessionSummary {
    pub logged_in: bool,
    pub cookie_updated: bool,
    pub created: bool,
}

/// `xxt.result/v1` 的 `data`：`temp.clean` 的计数摘要（设计 §6 行 26）。
///
/// `files` 是删除（或 `dry_run` 时将要删除）的文件 / 工作区条目数，`bytes` 是它们的字节总和；
/// `would_delete` 为真表示刚刚只统计、没有动盘。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct TempCleanData {
    pub files: u64,
    pub bytes: u64,
    pub would_delete: bool,
}

/// `xxt.result/v1`：`account.login` 成功结果与后续命令的通用结果形状。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CommandResult {
    pub schema_version: ResultVersion,
    pub ok: bool,
    pub command: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub profile: Option<ProfileSummary>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session: Option<SessionSummary>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub data: Option<Value>,
}

/// `account.login` 的输出：普通成功为 `xxt.result/v1`；需要二次校验时可为
/// `xxt.challenge/v1`。当前登录协议没有已取证的二次校验续跑，因此不会伪造 challenge。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(untagged)]
pub enum AccountLoginOutput {
    Result(CommandResult),
    Challenge(ChallengeResponse),
}
