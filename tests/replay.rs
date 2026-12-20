//! `--replay` 读哪个文件（D18）：端点注册表里的 `fixture` 优先，缺登记时才按 id 拼名。
//!
//! 采集页名不一定能从端点 id 拼出来：考试列表的 id 是 `exam-ans/exam/test/examcode/examlist`，
//! 采集页叫 `mooc1-api_exam-ans_exam_test_examcode_examlist.html`（加载它的域名进了文件名）。
//! 只按 id 拼名的话，考试安排在回放里永远 404，而 404 被调用方当成「服务端没给页面」，
//! 失败看上去就像一张空表。

use std::path::Path;

use xxt::app::replay::ReplayTransport;
use xxt::proto::endpoints::{COURSE_LIST, EXAM_LIST, EXAM_LOOK, SCHEDULE};
use xxt::proto::transport::{Method, Request, Transport};

fn pages() -> &'static Path {
    Path::new(concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/pages"))
}

fn get(url: &str) -> Request {
    Request {
        method: Method::Get,
        url: url.to_owned(),
        query: Vec::new(),
        form: Vec::new(),
        referer: None,
        cookies: Vec::new(),
    }
}

#[tokio::test]
async fn a_registered_fixture_name_beats_the_generated_one() {
    let transport = ReplayTransport::new(pages());

    let response = transport
        .send(get(EXAM_LIST.url))
        .await
        .expect("考试列表在注册表里");
    assert_eq!(response.status, 200, "{} 的采集页要能被找到", EXAM_LIST.id);
    assert_eq!(
        xxt::proto::parse::exam_list::parse_exam_list(&response.body)
            .expect("采集页可解析")
            .len(),
        2,
        "拿到的是考试安排表，不是空体"
    );

    let response = transport
        .send(get(EXAM_LOOK.url))
        .await
        .expect("考试结果页在注册表里");
    assert_eq!(response.status, 200, "{} 的采集页要能被找到", EXAM_LOOK.id);
}

#[tokio::test]
async fn json_fixtures_resolve_through_the_same_lookup() {
    let transport = ReplayTransport::new(pages());
    let response = transport
        .send(get(SCHEDULE.url))
        .await
        .expect("课表在注册表里");
    assert_eq!(response.status, 200);
    assert!(
        response.body.trim_start().starts_with('{'),
        "课表是 JSON 响应"
    );
}

#[tokio::test]
async fn an_endpoint_without_a_fixture_still_404s() {
    // 课程列表没有登记采集页，id 拼名也拼不出文件：回 404 空体，
    // 调用方按「服务端没给页面」处理，与真实 404 同路。
    let transport = ReplayTransport::new(pages());
    let response = transport
        .send(get(COURSE_LIST.url))
        .await
        .expect("课程列表在注册表里");
    assert_eq!(response.status, 404);
    assert!(response.body.is_empty());
}
