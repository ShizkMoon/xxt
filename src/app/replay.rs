//! `--replay <dir>`：把网络换成读目录里的采集页（D18 的调试开关，仅 debug 构建）。
//!
//! 文件名 = 端点 id 的 `/` 换成 `_` 加 `.html`（例：`i_base.html`）。收一个目录而不是
//! 收一串脚本，是因为解析问题的复现材料本来就是「某次真实响应的正文」，不是请求序列。
//! 目录里没有的端点返回 404 空体：调用方按「服务端没给页面」处理，与真实 404 同路。

use std::path::{Path, PathBuf};

use xxt_proto::endpoints::{Endpoint, BASE, COURSE_LIST, DOWORK, EXAM_LOOK, HW_RESULT, LOGIN};
use xxt_proto::error::ProtoError;
use xxt_proto::transport::{Request, Response, Transport};

/// 回放能识别的端点：注册表里已有的全部。
const ENDPOINTS: [&Endpoint; 6] = [&LOGIN, &BASE, &COURSE_LIST, &DOWORK, &HW_RESULT, &EXAM_LOOK];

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
                    xxt_proto::transport::Method::Get => "GET",
                    xxt_proto::transport::Method::Post => "POST",
                },
                request.url
            )));
        };
        let file = self
            .dir
            .join(format!("{}.html", endpoint.id.replace('/', "_")));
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
