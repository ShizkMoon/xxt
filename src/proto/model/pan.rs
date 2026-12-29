//! 网盘模型：目录列表与条目。

use serde::Serialize;

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct PanListing {
    #[serde(rename = "where")]
    pub location: String,
    pub total: u64,
    pub items: Vec<PanItem>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct PanItem {
    pub kind: String,
    pub name: String,
    pub size: Option<String>,
    pub id: String,
}
