use serde::Serialize;

/// 个人云盘目录列表。`where` 是给人看的位置文案（旧读侧同名字段）。
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct PanListing {
    #[serde(rename = "where")]
    pub location: String,
    pub total: u64,
    pub items: Vec<PanItem>,
}

/// 云盘一项。文件夹没有大小，`size` 给 null（不是 0：0 字节的文件与文件夹得能分开）。
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct PanItem {
    pub kind: String,
    pub name: String,
    pub size: Option<String>,
    pub id: String,
}
