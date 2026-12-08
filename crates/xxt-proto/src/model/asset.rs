use serde::Serialize;

/// 题干或选项里一处媒体的位置。正文把该位置写成 `[asset:aN]`，`id` 就是 `aN`。
///
/// 编号按整页累加，不按题重来：`[asset:a7]` 在一页里只有一种解释，调用方拿到占位
/// 不必先知道它属于哪道题。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct AssetRef {
    pub id: String,
    /// 占位所在题的 `qid`。组合题子题的媒体填父题，子题 id 见 `child_id`。
    pub qid: String,
    /// 组合题子题的 `itemId`（uuid）；非组合题是 null。
    pub child_id: Option<String>,
    pub role: AssetRole,
    /// 选项里那张图属于哪个选项（用 `key`）；题干媒体、音频、附件是 null。
    pub option_key: Option<String>,
    pub source: AssetSource,
    /// 页面写的文件名：图片取 `title`/`alt`，iframe 取 `filename`。可能带 `../` 前缀
    /// 或就是下载名（`实验9(1).pdf`）；页面上没写就是 null。
    pub filename: Option<String>,
}

/// 媒体在题里占的位置。四值之外不新增：调用方按它决定展示、播放还是下载。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum AssetRole {
    StemImage,
    OptionImage,
    Audio,
    Attachment,
}

/// 媒体出处。`ObjectId` 是页面属性给的 32 位十六进制对象 id（音频、附件），
/// `DirectUrl` 是页面直接写出来的地址（题干与选项图片的 `img src`）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "kind")]
pub enum AssetSource {
    #[serde(rename = "objectid")]
    ObjectId { objectid: String },
    #[serde(rename = "direct_url")]
    DirectUrl { url: String },
}
