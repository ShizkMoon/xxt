//! 签到协议模型：类型映射、活动条目、预检状态与提交结果。

/// 平台 `otherId` 的稳定类型映射；未知值归 `Unknown`，调用方按手机专属 fail-closed。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CheckinKind {
    Click,
    Location,
    QrCode,
    Gesture,
    Password,
    Unknown,
}

impl CheckinKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Click => "click",
            Self::Location => "location",
            Self::QrCode => "qr_code",
            Self::Gesture => "gesture",
            Self::Password => "password",
            Self::Unknown => "unknown",
        }
    }
}

/// `activelist` 中一条进行中的签到活动。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CheckinActivity {
    pub active_id: String,
    pub kind: CheckinKind,
    pub name: String,
    pub start_time: Option<i64>,
    pub end_time: Option<i64>,
}

/// 预检页（preSign / preStuSign）的严格分类结果。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PreSignState {
    Ready,
    AlreadySigned,
    Expired,
    NoPermission,
    ValidationFailed,
}

/// 签到信息接口的分类结果：只有明确无需拍照才允许点击提交。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SignInfoState {
    DirectClick,
    PhoneOnly,
}

/// 提交接口响应文本的严格分类结果。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SignOutcome {
    Signed,
    AlreadySigned,
    Expired,
    PhoneOnly,
    LocationRejected,
    Rejected,
}
