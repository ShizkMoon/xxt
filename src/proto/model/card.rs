//! 章节任务卡（`mooc-ans/knowledge/cards`）里 `mArg.attachments[]` 的一项。
//!
//! 只收已取证或设计明确允许探测的字段：`objectId`、`jobid`、`otherInfo`、
//! `attDuration` / `property.duration`、`property.module`，以及回查用的 `isPassed`。
//! 其余字段（名称、标题等）不在这里落结构，避免把未取证取值当真。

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
}
