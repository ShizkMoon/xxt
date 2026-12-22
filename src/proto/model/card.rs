//! 章节任务卡（`mooc-ans/knowledge/cards`）里 `mArg.attachments[]` 的一项。
//!
//! 只收已取证或设计明确允许探测的字段：`objectId`（或 `property.objectid`）、`jobid`、
//! `otherInfo`、`attDuration` / `property.duration`、`attDurationEnc`、`videoFaceCaptureEnc`、
//! `property.module`、`type`、`jtoken`、`job`、`property.read`、`playTime`、`property.rt` /
//! `otherInfo` 的 `-rt_*`，以及回查用的 `isPassed`。其余字段（名称、标题等）不在这里落结构，
//! 避免把未取证取值当真。

/// 一张任务卡附件（可能对应视频、音频、文档、阅读或章节测验任务点）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CardAttachment {
    pub object_id: Option<String>,
    pub jobid: Option<String>,
    pub other_info: Option<String>,
    /// `property.module`，已 trim 并转小写；页面没写为 `None`。
    pub module: Option<String>,
    pub duration_secs: Option<u32>,
    /// 任务卡上的 `isPassed`（布尔或 0/1）；页面没写为 `None`。
    pub is_passed: Option<bool>,
    /// 卡片顶层 `type`（已 trim 并转小写，如 `document`、`read`）；页面没写为 `None`。
    pub card_type: Option<String>,
    /// 文档/阅读任务点的 `jtoken`；页面没写为 `None`。
    pub jtoken: Option<String>,
    /// 文档卡片是否任务点（`job` 布尔或 0/1）；阅读卡片可缺省此字段。
    pub job: Option<bool>,
    /// 阅读卡片 `property.read`：为真时不是待完成任务点。
    pub property_read: Option<bool>,
    /// 卡片 `playTime`（毫秒）；提供媒体上报的播放起点。
    pub play_time_ms: Option<u64>,
    /// 上报 `rt`：`property.rt`，或 `otherInfo` 的 `-rt_d`→`0.9` / `-rt_1`→`1`
    /// （参考 `chaoxing/api/base.py:754-760`）。缺省由上报层回落 `0.9`。
    pub rt: Option<String>,
    /// 卡片 `attDuration` 原始值（参考 `base.py:710,715`：有值才发）。
    pub att_duration: Option<String>,
    /// 卡片 `attDurationEnc`（参考 `base.py:711,717`：有值才发）。
    pub att_duration_enc: Option<String>,
    /// 卡片 `videoFaceCaptureEnc`；为空时上报仍必须带同名空值参数（既有 403 证据）。
    pub video_face_capture_enc: Option<String>,
    /// 解析时该附件 JSON 的规范化指纹（serde_json 对象键序稳定）；只用于匿名卡去重。
    pub raw_fingerprint: String,
}

impl CardAttachment {
    /// 跨页去重用的稳定键：优先 `jobid`，其次 `objectId`，最后退到模块/类型/otherInfo。
    pub fn dedupe_key(&self) -> String {
        if let Some(jobid) = self.jobid.as_deref() {
            return format!("job:{jobid}");
        }
        if let Some(object_id) = self.object_id.as_deref() {
            return format!("object:{object_id}");
        }
        format!(
            "anon:{}:{}:{}:{}",
            self.module.as_deref().unwrap_or_default(),
            self.card_type.as_deref().unwrap_or_default(),
            self.other_info.as_deref().unwrap_or_default(),
            self.raw_fingerprint
        )
    }
}

/// 文档/阅读任务点完成上报的判定结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum JobOutcome {
    Confirmed,
    Rejected { reason: String },
}
