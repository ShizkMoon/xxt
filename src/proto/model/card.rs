//! 章节任务卡（`mooc-ans/knowledge/cards`）里 `mArg.attachments[]` 的一项。

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CardAttachment {
    pub object_id: Option<String>,
    pub jobid: Option<String>,
    pub other_info: Option<String>,
    pub module: Option<String>,
    pub duration_secs: Option<u32>,
    pub is_passed: Option<bool>,
    pub card_type: Option<String>,
    pub jtoken: Option<String>,
    pub job: Option<bool>,
    pub property_read: Option<bool>,
    pub play_time_ms: Option<u64>,
    pub rt: Option<String>,
    pub att_duration: Option<String>,
    pub att_duration_enc: Option<String>,
    pub video_face_capture_enc: Option<String>,
    pub raw_fingerprint: String,
}

impl CardAttachment {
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

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum JobOutcome {
    Confirmed,
    Rejected { reason: String },
}
