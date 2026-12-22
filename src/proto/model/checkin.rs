//! 签到协议模型：类型映射、活动条目、预检状态与提交结果。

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

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CheckinActivity {
    pub active_id: String,
    pub kind: CheckinKind,
    pub name: String,
    pub start_time: Option<i64>,
    pub end_time: Option<i64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PreSignState {
    Ready,
    AlreadySigned,
    Expired,
    NoPermission,
    ValidationFailed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SignInfoState {
    DirectClick,
    PhoneOnly,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SignOutcome {
    Signed,
    AlreadySigned,
    Expired,
    PhoneOnly,
    LocationRejected,
    Rejected,
}
