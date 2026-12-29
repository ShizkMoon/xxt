//! `Session` 读路径的 3xx 跟随：课程中间页与作业 task 链接实测都会先 302。

use xxt::proto::endpoints::COURSE_PAGE;
use xxt::proto::error::ProtoError;
use xxt::proto::model::Course;
use xxt::proto::session::{CookieJar, Session};
use xxt::proto::transport::{FakeTransport, Response};

const COURSE_PAGE_REFERER: &str = "https://mooc1.chaoxing.com/visit/interaction";

fn response(status: u16, location: Option<&str>, body: &str) -> Response {
    Response {
        status,
        location: location.map(str::to_owned),
        body: body.to_owned(),
        set_cookies: Vec::new(),
    }
}

fn course() -> Course {
    Course {
        name: "数据结构".to_owned(),
        teacher: "张老师".to_owned(),
        courseid: "23456789".to_owned(),
        clazzid: "1122334".to_owned(),
        cpi: "99".to_owned(),
    }
}

fn course_page_body() -> &'static str {
    r#"<html><body>
        <input type="hidden" id="workEnc" value="w-enc"/>
        <input type="hidden" id="openc" value="o-pen"/>
        <input type="hidden" id="enc" value="p-enc"/>
    </body></html>"#
}

#[tokio::test]
async fn course_page_follows_redirect_with_referer_and_updates_cookies() {
    let mut redirect = response(
        302,
        Some("//mooc2-ans.chaoxing.com/mooc2-ans/mycourse/stu?courseid=23456789&clazzid=1122334"),
        "",
    );
    redirect.set_cookies = vec!["_uid=session-next; Path=/".to_owned()];
    let transport = FakeTransport::new(vec![redirect, response(200, None, course_page_body())]);
    let mut session = Session::with_jar(transport, CookieJar::default());

    let keys = session
        .course_page(&course())
        .await
        .expect("应跟随 302 后解析");
    assert_eq!(keys.work_enc, "w-enc");
    assert_eq!(keys.openc, "o-pen");
    assert_eq!(keys.page_enc, "p-enc");

    let requests = session.transport().requests();
    assert_eq!(requests.len(), 2);
    assert_eq!(requests[0].url, COURSE_PAGE.url);
    assert_eq!(requests[0].referer.as_deref(), Some(COURSE_PAGE_REFERER));
    assert!(
        requests[0]
            .query
            .iter()
            .any(|(key, value)| key == "courseid" && value == "23456789")
    );
    assert_eq!(
        requests[1].url,
        "https://mooc2-ans.chaoxing.com/mooc2-ans/mycourse/stu?courseid=23456789&clazzid=1122334"
    );
    assert_eq!(requests[1].referer.as_deref(), Some(COURSE_PAGE_REFERER));
    assert!(
        requests[1]
            .cookies
            .iter()
            .any(|(name, value)| name == "_uid" && value == "session-next")
    );
}

#[tokio::test]
async fn course_page_redirect_upgrades_plain_http_location_to_https() {
    let transport = FakeTransport::new(vec![
        response(
            302,
            Some("http://mooc2-ans.chaoxing.com/mooc2-ans/mycourse/stu?courseid=1"),
            "",
        ),
        response(200, None, course_page_body()),
    ]);
    let mut session = Session::with_jar(transport, CookieJar::default());

    session.course_page(&course()).await.expect("应跟随 302");
    let requests = session.transport().requests();
    assert_eq!(
        requests[1].url,
        "https://mooc2-ans.chaoxing.com/mooc2-ans/mycourse/stu?courseid=1"
    );
}

#[tokio::test]
async fn course_page_login_redirect_surfaces_auth_and_does_not_follow() {
    let transport = FakeTransport::new(vec![response(
        302,
        Some("https://passport2.chaoxing.com/login?fid=-1"),
        "",
    )]);
    let mut session = Session::with_jar(transport, CookieJar::default());

    let error = session.course_page(&course()).await.expect_err("登录失效");
    assert!(matches!(error, ProtoError::Auth));
    assert_eq!(session.transport().requests().len(), 1);
}

#[tokio::test]
async fn homework_meta_follows_task_redirect_and_ignores_question_text_score() {
    let task_url = "https://mooc1.chaoxing.com/mooc-ans/mooc2/work/task?workId=201";
    let dowork_url = "https://mooc1.chaoxing.com/mooc-ans/mooc2/work/dowork?workId=201";
    let body = r#"<html><body>
        <h2 class="mark_title">单选题</h2>
        <span>题量: 100</span><span>满分: 100</span>
        <p>学生成绩必须在0-100分之间，这属于（ ）。</p>
    </body></html>"#;
    let transport = FakeTransport::new(vec![
        response(302, Some(dowork_url), ""),
        response(200, None, body),
    ]);
    let mut session = Session::with_jar(transport, CookieJar::default());

    let meta = session.homework_meta(task_url).await.expect("应跟到作答页");
    assert_eq!(meta.question_count, Some(100));
    assert_eq!(meta.full_score, Some(100));
    assert_eq!(meta.score, None, "题干里的成绩不能当得分");

    let requests = session.transport().requests();
    assert_eq!(requests[0].url, task_url);
    assert_eq!(requests[1].url, dowork_url);
}

#[tokio::test]
async fn homework_meta_rejects_redirect_loop_with_parse_drift_not_silent_empty() {
    let url = "https://mooc1.chaoxing.com/mooc-ans/mooc2/work/task?workId=201";
    let mut script = Vec::new();
    for _ in 0..8 {
        script.push(response(302, Some(url), ""));
    }
    let transport = FakeTransport::new(script);
    let mut session = Session::with_jar(transport, CookieJar::default());

    let error = session
        .homework_meta(url)
        .await
        .expect_err("循环跳转不能成功");
    assert!(matches!(error, ProtoError::ParseDrift { .. }));
    assert_eq!(session.transport().requests().len(), 6);
}
