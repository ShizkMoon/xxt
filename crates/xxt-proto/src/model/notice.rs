use serde::Serialize;

/// 通知中心的一条通知。列表接口的 `content` 就是正文全文，不必再取详情页。
///
/// `unread` 由服务端的 `isread`（`"0"` 未读 / `"1"` 已读）归一成布尔，归一在 parser 里
/// 做一次：裸真值判断会把未读的 `"0"` 当成「有值」全部滤掉，旧读侧为此打过补丁
/// （`xuexitong_mcp/client.py:1026-1034`）。
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Notice {
    pub title: String,
    pub sender: String,
    /// `YYYY-MM-DD HH:MM`。源字段三形态（字符串 / 毫秒数 / 数字字符串）在 parser 归一。
    pub time: String,
    pub unread: bool,
    pub content: String,
}

/// 一页通知：列表 + 翻页游标。`last_page` 为真时不用再取下一页。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct NoticePage {
    pub notices: Vec<Notice>,
    pub last_id: String,
    pub last_page: bool,
}
