//! 签到命令契约（`xxt.checkin-*/v1`）。
//!
//! 列表只输出签到活动的稳定字段，不回传平台原文、uid、fid 或 cookie。
//! 提交结果只给稳定状态；位置只属于当前 profile，错误中不回显坐标与地址。

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use super::{wire_enum, CheckinAnswerVersion, CheckinListVersion, CheckinLocationVersion};

wire_enum!(plain
    /// 签到类型映射：平台 `otherId` 0/2/3/4/5，未知值一律 `unknown`。
    #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
    pub enum CheckinKind {
        Click => "click", Location => "location", QrCode => "qr_code", Gesture => "gesture", Password => "password", Unknown => "unknown",
    }
);

wire_enum!(plain
    /// 服务端提交后的稳定结果状态。
    #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
    pub enum CheckinAnswerStatus {
        Signed => "signed", AlreadySigned => "already_signed",
    }
);

/// 列表中的一条进行中签到活动。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CheckinActivity {
    pub active_id: String,
    pub kind: CheckinKind,
    #[serde(default)]
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub start_time: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub end_time: Option<i64>,
}

/// `checkin.list` 输出。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CheckinList {
    pub schema_version: CheckinListVersion,
    pub course_id: String,
    pub class_id: String,
    pub items: Vec<CheckinActivity>,
}

/// `checkin.answer` 输出。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CheckinAnswer {
    pub schema_version: CheckinAnswerVersion,
    pub active_id: String,
    pub kind: CheckinKind,
    pub status: CheckinAnswerStatus,
}

/// `checkin.location` 输出：当前 profile 保存的位置。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CheckinLocation {
    pub schema_version: CheckinLocationVersion,
    pub latitude: f64,
    pub longitude: f64,
    pub address: String,
    pub updated_at: i64,
}
