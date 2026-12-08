//! 验证码三份 schema（architecture.md §10.1）：挑战、答案、回执。
//!
//! xxt 不识别验证码，只把挑战物化成图片交出去，再把人的答案原样交回平台。

use serde::{Deserialize, Serialize};

use super::SchemaVersion;

/// 挑战页的三种来源。不做自动识别、不做 OCR、不做滑块。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum CaptchaReason {
    #[serde(rename = "antispider")]
    Antispider,
    #[serde(rename = "9010")]
    Code9010,
    #[serde(rename = "work_validate")]
    WorkValidate,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CaptchaChallenge {
    pub schema_version: SchemaVersion,
    /// `captcha answer` 必须回贴同一个 challenge_id。
    pub challenge_id: String,
    /// 命中的端点 id，例如 `visit/stucoursemiddle`。
    pub endpoint: String,
    pub reason: CaptchaReason,
    pub image: CaptchaImage,
    /// 挑战页自身的有效期（unix 秒）；页面没给时按 120 秒。
    pub expires_at: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CaptchaImage {
    /// 位于 `<temp>/xxt/captcha/` 下，命令收尾不删，留给外部 Agent 读。
    pub path: String,
    pub mime: String,
    pub bytes: u64,
    pub sha256: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CaptchaAnswer {
    pub schema_version: SchemaVersion,
    pub challenge_id: String,
    /// 1 到 8 个字符，去空白后非空。
    pub text: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CaptchaResult {
    pub schema_version: SchemaVersion,
    pub challenge_id: String,
    /// 被拦的端点 id。
    pub endpoint: String,
    pub verified: bool,
    pub notes: Vec<String>,
    /// 失败时的下一步提示。
    pub hint: Option<String>,
}
