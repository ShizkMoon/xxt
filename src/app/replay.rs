//! `--replay <dir>`：把网络换成读目录里的采集页（D18 的调试开关，仅 debug 构建）。
//!
//! 文件名优先取端点注册表里的 `fixture`（`tests/fixtures/pages/` 下的采集页原名），
//! 没有登记的端点退回「端点 id 的 `/` 换成 `_`」加 `.html`（`.json` 作为第二候选）。
//! 收一个目录而不是收一串脚本，是因为解析问题的复现材料本来就是「某次真实响应的
//! 正文」，不是请求序列。目录里没有的端点返回 404 空体：调用方按「服务端没给页面」
//! 处理，与真实 404 同路。

use std::path::{Path, PathBuf};

use crate::proto::endpoints::{
    Endpoint, BASE, CHAPTER, COURSE_LIST, COURSE_PAGE, DATALIST, DOWNLOAD, DOWORK, EXAM_LIST,
    EXAM_LOOK, HW_RESULT, LOGIN, NOTICE_LIST, PAN_INDEX, PAN_LIST, SCHEDULE, WORK_LIST,
};
use crate::proto::error::ProtoError;
use crate::proto::transport::{Request, Response, Transport};

/// 回放能识别的端点：注册表里已有的全部。
const ENDPOINTS: [&Endpoint; 16] = [
    &LOGIN,
    &BASE,
    &COURSE_LIST,
    &DOWORK,
    &HW_RESULT,
    &EXAM_LOOK,
    &SCHEDULE,
    &COURSE_PAGE,
    &WORK_LIST,
    &EXAM_LIST,
    &CHAPTER,
    &DATALIST,
    &DOWNLOAD,
    &PAN_INDEX,
    &PAN_LIST,
    &NOTICE_LIST,
];

pub struct ReplayTransport {
    dir: PathBuf,
}

impl ReplayTransport {
    pub fn new(dir: impl Into<PathBuf>) -> Self {
        Self { dir: dir.into() }
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    fn lookup(&self, url: &str) -> Option<&'static Endpoint> {
        ENDPOINTS
            .iter()
            .copied()
            .find(|endpoint| endpoint.url == url)
    }
}

impl Transport for ReplayTransport {
    async fn send(&self, request: Request) -> Result<Response, ProtoError> {
        let Some(endpoint) = self.lookup(&request.url) else {
            return Err(ProtoError::Transport(format!(
                "replay 不认识的端点：{} {}",
                match request.method {
                    crate::proto::transport::Method::Get => "GET",
                    crate::proto::transport::Method::Post => "POST",
                },
                request.url
            )));
        };
        // 采集页名不一定能从端点 id 拼出来：考试列表的 id 是 `exam-ans/exam/test/examcode/examlist`，
        // 采集页叫 `mooc1-api_exam-ans_exam_test_examcode_examlist.html`（加载它的域名进了文件名）。
        // 所以先认注册表里登记的 `fixture`，没登记的端点再按 id 拼名。
        let stem = self.dir.join(endpoint.id.replace('/', "_"));
        let mut candidates: Vec<PathBuf> = Vec::with_capacity(3);
        if let Some(name) = endpoint.fixture {
            candidates.push(self.dir.join(name));
        }
        candidates.push(stem.with_extension("html"));
        candidates.push(stem.with_extension("json"));
        let file = candidates
            .iter()
            .find(|path| path.exists())
            .unwrap_or(&candidates[0])
            .clone();
        match std::fs::read_to_string(&file) {
            Ok(body) => Ok(Response {
                status: 200,
                location: None,
                body,
                set_cookies: Vec::new(),
            }),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                tracing::debug!(endpoint = endpoint.id, path = %file.display(), "回放目录缺这个端点，按 404 处理");
                Ok(Response {
                    status: 404,
                    location: None,
                    body: String::new(),
                    set_cookies: Vec::new(),
                })
            }
            Err(err) => Err(ProtoError::Transport(format!(
                "读回放文件失败 {}：{err}",
                file.display()
            ))),
        }
    }
}
