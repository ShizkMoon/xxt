//! `xxt.account-status/v1`：`account status` 的本地状态（设计 §6）。
//!
//! 输出只含 profile 摘要、gates 摘要与活跃 run 摘要；默认不访问网络，`--probe` 才附加登录态
//! 探测结果。手机号一律脱敏，不含 cookie / 令牌。

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use super::AccountStatusVersion;

/// `xxt.account-status/v1`。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct AccountStatus {
    pub schema_version: AccountStatusVersion,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub selected_profile: Option<i64>,
    pub profiles: Vec<AccountProfileStatus>,
}

/// 单个 profile 的状态摘要。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct AccountProfileStatus {
    pub profile_id: i64,
    pub phone_masked: String,
    pub name: String,
    pub uid: String,
    pub fid: String,
    /// 库里是否存有非空加密 cookie。
    pub session_present: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_login_at: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub probe: Option<AccountProbeStatus>,
    pub gates: Vec<AccountGateStatus>,
    pub active_runs: Vec<AccountRunStatus>,
}

/// `account status --probe` 的单 profile 结果。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct AccountProbeStatus {
    pub logged_in: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    pub cookie_updated: bool,
}

/// gates 行摘要；时间是 Unix 毫秒（Gate 的毫秒口径）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct AccountGateStatus {
    pub scope: String,
    pub class: String,
    pub next_at_ms: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub backoff_until_ms: Option<i64>,
    pub strikes: i64,
}

/// 活跃（`running` / `waiting`）run 摘要。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct AccountRunStatus {
    pub id: String,
    pub kind: String,
    pub state: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub waiting_reason: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub not_before: Option<i64>,
    pub updated_at: i64,
}
