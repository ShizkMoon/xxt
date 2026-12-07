use serde::Serialize;

/// 课程资料区的一项。`kind` 是服务端给的 `toOpen` 第二个参数：文件夹是 `afolder`，
/// 文件是 `doc`/`pdf`/`ppt` 这类类型名。`enc` 只在文件夹下钻时有用。
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Material {
    #[serde(rename = "type")]
    pub kind: String,
    pub name: String,
    pub data_id: i64,
    pub enc: String,
    /// 递归搜索命中时的 `子目录/文件名`；平铺列表不带这个键（旧读侧两种形状同此）。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
}
