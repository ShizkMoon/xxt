//! 通知模型：通知条目与通知分页。

use serde::Serialize;

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Notice {
    pub title: String,
    pub sender: String,
    pub time: String,
    pub unread: bool,
    pub content: String,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct NoticePage {
    pub notices: Vec<Notice>,
    pub last_id: String,
    pub last_page: bool,
}
