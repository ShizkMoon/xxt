//! 资源模型：素材引用、角色与来源。

use serde::Serialize;

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct AssetRef {
    pub id: String,
    pub qid: String,
    pub child_id: Option<String>,
    pub role: AssetRole,
    pub option_key: Option<String>,
    pub source: AssetSource,
    pub filename: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum AssetRole {
    StemImage,
    OptionImage,
    Audio,
    Attachment,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "kind")]
pub enum AssetSource {
    #[serde(rename = "objectid")]
    ObjectId { objectid: String },
    #[serde(rename = "direct_url")]
    DirectUrl { url: String },
}
