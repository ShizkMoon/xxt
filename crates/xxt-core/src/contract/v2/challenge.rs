//! v2 challenge / Solver 契约（设计 §5.2、§5.6）。
//!
//! 统一 challenge 的线上对象与 Solver 的 HTTP / 命令协议都在这里定义，由 `schemars`
//! 派生 JSON Schema；`xxt-core` 不读盘、不访问网络。答案（`SolverAnswer.answer`）只在
//! 内存与 Solver 协议里出现，不进入 `ChallengePayload` 或挑战响应。

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::{
    ChallengeListVersion, ChallengeResultVersion, ChallengeVersion, NextStep, SolverAnswerVersion,
    SolverRequestVersion,
};

/// `captchas.purpose`：平台风控挑战或登录二次校验。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ChallengePurpose {
    Platform,
    Login,
}

impl ChallengePurpose {
    pub const ALL: [ChallengePurpose; 2] = [ChallengePurpose::Platform, ChallengePurpose::Login];

    pub const fn as_str(self) -> &'static str {
        match self {
            ChallengePurpose::Platform => "platform",
            ChallengePurpose::Login => "login",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        Self::ALL
            .iter()
            .copied()
            .find(|purpose| purpose.as_str() == raw)
    }
}

/// `captchas.state`：五态机。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ChallengeState {
    Pending,
    Solving,
    Consumed,
    Failed,
    Expired,
}

impl ChallengeState {
    pub const ALL: [ChallengeState; 5] = [
        ChallengeState::Pending,
        ChallengeState::Solving,
        ChallengeState::Consumed,
        ChallengeState::Failed,
        ChallengeState::Expired,
    ];

    pub const fn as_str(self) -> &'static str {
        match self {
            ChallengeState::Pending => "pending",
            ChallengeState::Solving => "solving",
            ChallengeState::Consumed => "consumed",
            ChallengeState::Failed => "failed",
            ChallengeState::Expired => "expired",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        Self::ALL
            .iter()
            .copied()
            .find(|state| state.as_str() == raw)
    }

    pub const fn is_terminal(self) -> bool {
        matches!(
            self,
            ChallengeState::Consumed | ChallengeState::Failed | ChallengeState::Expired
        )
    }
}

/// 挑战引用的一个资产 blob。字节在 CAS，不内联进 `captchas.payload`。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ChallengeAsset {
    pub sha256: String,
    pub mime: String,
    pub bytes: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub role: Option<String>,
}

/// `captchas.payload` 的 JSON 结构：只放提示、上下文与资产引用，不含答案。
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ChallengePayload {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prompt: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context: Option<Value>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub assets: Vec<ChallengeAsset>,
}

/// `xxt.challenge/v1`：读命令或登录遇到 challenge 时的交接对象（设计 §5.2）。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ChallengeResponse {
    pub schema_version: ChallengeVersion,
    pub id: String,
    pub kind: String,
    pub payload: ChallengePayload,
    pub next: NextStep,
}

/// 纯读命令的返回：成功时就是原输出 `T`，遇平台验证码时是 `xxt.challenge/v1`。
///
/// 不带版本号地包住两种形状：`Data` 的 JSON 与 `T` 逐字段相同，旧调用方无需改动。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(untagged)]
pub enum ReadOutput<T> {
    Data(T),
    Challenge(ChallengeResponse),
}

/// `captcha pending` 列表里的一条 challenge（只含安全字段，不含 `context_enc`）。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ChallengePending {
    pub id: String,
    pub run_id: Option<String>,
    pub purpose: ChallengePurpose,
    pub kind: String,
    pub scope: String,
    pub state: ChallengeState,
    pub payload: ChallengePayload,
    pub solver: String,
    pub attempts: u32,
    pub expires_at: i64,
    pub lease_until: Option<i64>,
    pub created_at: i64,
}

/// `xxt.challenge-list/v1`：`captcha pending` 的输出。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ChallengeList {
    pub schema_version: ChallengeListVersion,
    pub challenges: Vec<ChallengePending>,
}

/// `xxt.challenge-result/v1`：`captcha answer` 一次性消费的结果。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ChallengeResult {
    pub schema_version: ChallengeResultVersion,
    pub id: String,
    pub purpose: ChallengePurpose,
    pub kind: String,
    pub state: ChallengeState,
    pub attempts: u32,
    pub expires_at: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next: Option<NextStep>,
}

/// Solver 请求中的一个资产。
///
/// HTTP Solver 只带 `data`（base64 内联，总量 ≤ 1 MiB）；命令 Solver 只带 `path`
/// （本机 CAS 路径）与 `sha256`，不内联字节。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SolverAsset {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub role: Option<String>,
    pub sha256: String,
    pub mime: String,
    pub bytes: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub data: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
}

/// `xxt.solver-request/v1`：Solver 链发给 HTTP Solver 或命令 Solver stdin 的请求。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SolverRequest {
    pub schema_version: SolverRequestVersion,
    pub challenge_id: String,
    pub purpose: ChallengePurpose,
    pub kind: String,
    pub scope: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prompt: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context: Option<Value>,
    pub expires_at: i64,
    pub assets: Vec<SolverAsset>,
}

/// `xxt.solver-answer/v1`：Solver 的响应，也是 `captcha answer --input answer.json`
/// 的输入文件格式（Solver 与 `captcha answer` 同路）。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SolverAnswer {
    pub schema_version: SolverAnswerVersion,
    pub challenge_id: String,
    /// 非空答案；具体形状随 challenge kind（文本、点选坐标等）。只在内存流转，不落库。
    pub answer: Value,
}
