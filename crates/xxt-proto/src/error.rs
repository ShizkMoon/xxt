//! 协议层错误。七类与 architecture.md §7 一一对应，退出码由根 package 的 `ExitCode` 映射，
//! 这里只负责携带分类与人类可读的消息。

use thiserror::Error;

#[derive(Debug, Error)]
pub enum ProtoError {
    /// 网络、5xx、超时。读请求已按 4/15/45s 退避重试过，写请求不重放。
    #[error("传输失败：{0}")]
    Transport(String),
    /// cookie 失效，需要重新登录。消息固定为「未登录」，CLI 的 `--json` 直接透传。
    #[error("未登录")]
    Auth,
    /// 账号密码登录被服务端拒绝（密码错、需要额外验证等），同属 Auth 类。
    #[error("{0}")]
    LoginRejected(String),
    /// 9010 / antispider 拦截，需人工过验证码。`endpoint` 是注册表 id；带路径参数的
    /// 路由（`multimedia/log`）用完整 URL。退避按它写 `rate_state` 的 scope（§12.5）。
    #[error("触发 9010 人机验证（端点 {endpoint}）")]
    Captcha { endpoint: String },
    /// 风控标记：端点级退避未到期。`until` 是到期时刻（Unix 毫秒，None 表示未知），
    /// 给「退避 端点:x 到 18:02:41」那种人话行用（§12.4）；消息本身只说端点。
    #[error("风控退避：端点 {endpoint} 的退避未到期")]
    Risk {
        endpoint: String,
        until: Option<i64>,
    },
    /// 端点改版导致字段缺失。endpoint 是注册表 id，detail 说明哪一项没对上。
    #[error("端点 {endpoint} 解析漂移：{detail}")]
    ParseDrift {
        endpoint: &'static str,
        detail: String,
    },
    /// 写请求结果不确定（5xx、超时、非 JSON），不重放，交 pending_writes。
    #[error("写结果不确定：{0}")]
    UncertainWrite(String),
    /// 上报到位但复查未通过。
    #[error("上报到位但复查未通过")]
    Unconfirmed,
}

impl ProtoError {
    /// 缺字段时的统一构造：把端点 id 与缺失字段名一起交给 ParseDrift。
    pub fn drift(endpoint: &'static str, detail: impl Into<String>) -> Self {
        Self::ParseDrift {
            endpoint,
            detail: detail.into(),
        }
    }
}
