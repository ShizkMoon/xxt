//! 端点注册表：一行一个端点。M2 起每行补上必需参数与 parser 绑定，
//! 现在只登记 M0 命令面用到的请求端点，以及已有 parser 的三个页面端点。

use crate::transport::Method;

pub struct Endpoint {
    /// `ParseDrift` 与日志里用的稳定标识。
    pub id: &'static str,
    pub method: Method,
    /// 不含查询串的绝对地址。
    pub url: &'static str,
    /// 采集页登记名（`tests/fixtures/pages/` 下的文件名）；纯请求端点没有页面。
    pub fixture: Option<&'static str>,
}

/// 账号密码登录。参数构造在 `session::login`。
pub const LOGIN: Endpoint = Endpoint {
    id: "passport2/fanyalogin",
    method: Method::Post,
    url: "https://passport2.chaoxing.com/fanyalogin",
    fixture: None,
};

/// 登录态探测与个人资料同页。
pub const BASE: Endpoint = Endpoint {
    id: "i/base",
    method: Method::Get,
    url: "https://i.chaoxing.com/base",
    fixture: None,
};

/// 我学的课程列表。
pub const COURSE_LIST: Endpoint = Endpoint {
    id: "mooc2-ans/courselistdata",
    method: Method::Get,
    url: "https://mooc2-ans.chaoxing.com/mooc2-ans/visit/courselistdata",
    fixture: None,
};

/// 作答页（作业与章节测验同页）。
pub const DOWORK: Endpoint = Endpoint {
    id: "mooc-ans/work/dowork",
    method: Method::Get,
    url: "https://mooc1.chaoxing.com/mooc-ans/mooc2/work/dowork",
    fixture: Some("biz-dowork.html"),
};

/// 作业详情结果页（交卷后的分数与逐题对照）。
pub const HW_RESULT: Endpoint = Endpoint {
    id: "mooc-ans/work/task",
    method: Method::Get,
    url: "https://mooc1.chaoxing.com/mooc-ans/mooc2/work/task",
    fixture: Some("biz-u6-result.html"),
};

/// 考试结果页（look）。考后查看权限由页面正文决定。
pub const EXAM_LOOK: Endpoint = Endpoint {
    id: "exam-ans/exam/test/look",
    method: Method::Get,
    url: "https://mooc1-api.chaoxing.com/exam-ans/exam/test/look",
    fixture: Some("exam-look.html"),
};
