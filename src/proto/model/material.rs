//! 课程资料模型：资料条目字段。

use serde::Serialize;

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Material {
    #[serde(rename = "type")]
    pub kind: String,
    pub name: String,
    pub data_id: i64,
    pub enc: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
}
