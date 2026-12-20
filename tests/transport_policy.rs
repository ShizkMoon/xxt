//! 四条传输策略的离线单测（D6）：退避阶梯、写不重放、3xx 跳登录页=确定未写入、9010 识别。

use xxt::proto::endpoints::COURSE_PAGE;
use xxt::proto::transport::{classify, Method, Verdict, READ_BACKOFF_SECS};

/// 一条普通读端点的注册表 id：`Captcha` 要把它原样带回来。
const EP: &str = COURSE_PAGE.id;

/// 9010 提示页的真实形态：状态码 200，正文带「9010」与「验证码」。
const ANTISPIDER_BODY: &str = "<html><body>错误码 9010：请完成验证码校验</body></html>";

#[test]
fn read_request_backs_off_4_15_45_then_pauses() {
    assert_eq!(READ_BACKOFF_SECS, [4, 15, 45]);

    for (attempt, expected) in READ_BACKOFF_SECS.iter().enumerate() {
        assert_eq!(
            classify(EP, Method::Get, attempt, Some(200), None, ANTISPIDER_BODY),
            Verdict::Retry {
                delay_secs: *expected
            },
            "第 {attempt} 次撞 9010 应退避 {expected}s"
        );
    }

    // 阶梯用尽：读请求把账号交给人工，写请求则连一次重试都不给。
    assert_eq!(
        classify(EP, Method::Get, 3, Some(200), None, ANTISPIDER_BODY),
        Verdict::Captcha {
            endpoint: EP.to_owned()
        }
    );
    assert_eq!(
        classify(EP, Method::Post, 0, Some(200), None, ANTISPIDER_BODY),
        Verdict::Uncertain
    );
}

#[test]
fn write_request_is_never_replayed() {
    for attempt in 0..4 {
        assert_eq!(
            classify(EP, Method::Post, attempt, Some(503), None, ""),
            Verdict::Uncertain,
            "写请求 5xx 在 attempt={attempt} 也不能重试"
        );
        assert_eq!(
            classify(EP, Method::Post, attempt, Some(429), None, ""),
            Verdict::Uncertain,
            "写请求被限流同样不重放"
        );
    }
    // 连接层失败（status=None）对写请求同样是「结果不确定」。
    assert_eq!(
        classify(EP, Method::Post, 0, None, None, ""),
        Verdict::Uncertain
    );
    // 读请求同样 5xx 才走退避。
    assert_eq!(
        classify(EP, Method::Get, 0, Some(503), None, ""),
        Verdict::Retry { delay_secs: 4 }
    );
}

#[test]
fn redirect_to_login_page_is_a_definite_non_write() {
    for method in [Method::Get, Method::Post] {
        assert_eq!(
            classify(
                EP,
                method,
                0,
                Some(302),
                Some("https://passport2.chaoxing.com/login?fid=-1"),
                ""
            ),
            Verdict::LoginPage,
            "{method:?} 被 302 到登录页应判为未登录"
        );
        assert_eq!(
            classify(
                EP,
                method,
                0,
                Some(302),
                Some("https://i.chaoxing.com/login"),
                ""
            ),
            Verdict::LoginPage
        );
    }
    // 非登录页的重定向不消耗重试预算，也不当成未登录。
    assert_eq!(
        classify(
            EP,
            Method::Get,
            0,
            Some(302),
            Some("https://i.chaoxing.com/base"),
            ""
        ),
        Verdict::Ok
    );
}

#[test]
fn antispider_is_recognised_by_location_or_body() {
    assert_eq!(
        classify(
            EP,
            Method::Get,
            0,
            Some(200),
            Some("https://mooc1.chaoxing.com/antispider/show"),
            ""
        ),
        Verdict::Retry { delay_secs: 4 }
    );
    assert_eq!(
        classify(EP, Method::Get, 0, Some(200), None, ANTISPIDER_BODY),
        Verdict::Retry { delay_secs: 4 }
    );
    // 只出现 9010 而没有验证码字样：不当成拦截，否则每个带错误码的页面都会退避。
    assert_eq!(
        classify(EP, Method::Get, 0, Some(200), None, "错误码 9010：参数缺失"),
        Verdict::Ok
    );
    // 正文单出现 antispider 字样同样不判定：正常页面的脚本引用里就有这个词，
    // 旧实现 session.py::looks_like_antispider 也只认 Location 与 9010+验证码提示页。
    assert_eq!(
        classify(
            EP,
            Method::Get,
            0,
            Some(200),
            None,
            "<script src=\"/antispider/show.js\"></script><p>课程列表</p>"
        ),
        Verdict::Ok
    );
}

/// FakeTransport 接到 Session 上的最小闭环：GET 的 params 落 query、POST 的落 form，
/// cookie 从 Set-Cookie 吸收进 jar，请求记录可用于断言「只发了一次」。
mod seam {
    use xxt::proto::endpoints::{BASE, LOGIN};
    use xxt::proto::error::ProtoError;
    use xxt::proto::session::login;
    use xxt::proto::session::Session;
    use xxt::proto::transport::{FakeTransport, Method, Response};

    fn response(status: u16) -> Response {
        Response {
            status,
            location: None,
            body: String::new(),
            set_cookies: Vec::new(),
        }
    }

    #[tokio::test]
    async fn login_redirect_surfaces_as_auth_error_and_records_one_request() {
        let mut redirect = response(302);
        redirect.location = Some("https://passport2.chaoxing.com/login?fid=-1".to_owned());
        let mut session = Session::new(FakeTransport::new(vec![redirect]));

        let err = session
            .call(&BASE, Vec::new())
            .await
            .expect_err("302 到登录页应判为未登录");
        assert!(matches!(err, ProtoError::Auth));

        let seen = session.transport().requests();
        assert_eq!(seen.len(), 1, "读请求遇登录页不该重试");
        assert_eq!(seen[0].method, Method::Get);
        assert_eq!(seen[0].url, BASE.url);
        assert!(seen[0].form.is_empty());
    }

    #[tokio::test]
    async fn post_goes_to_form_and_set_cookie_lands_in_the_jar() {
        let mut ok = response(200);
        ok.body = r#"{"status":true}"#.to_owned();
        ok.set_cookies = vec!["_uid=87344290; Path=/; HttpOnly".to_owned()];
        let mut session = Session::new(FakeTransport::new(vec![ok]));

        let response = session
            .call(&LOGIN, login::form_params("13800000000", "s3cret"))
            .await
            .expect("200 且无 9010 应直接通过");

        assert_eq!(response.status, 200);
        assert_eq!(session.jar().get("_uid"), Some("87344290"));
        assert_eq!(session.jar().len(), 1);

        let seen = session.transport().requests();
        assert_eq!(seen[0].method, Method::Post);
        assert!(seen[0].query.is_empty(), "POST 的 params 只能进 form");
        let form: Vec<&str> = seen[0].form.iter().map(|(k, _)| k.as_str()).collect();
        assert_eq!(
            form,
            [
                "fid",
                "uname",
                "password",
                "refer",
                "t",
                "forbidotherlogin",
                "validate",
                "doubleFactorLogin",
                "independentId"
            ]
        );
        assert_eq!(seen[0].form[0].1, "-1");
        assert_eq!(seen[0].form[3].1, "https%3A%2F%2Fi.chaoxing.com");
    }

    #[tokio::test]
    async fn write_request_after_5xx_is_sent_exactly_once() {
        let mut session = Session::new(FakeTransport::new(vec![response(503)]));

        // 业务写请求（不是登录）：提交端点的 POST。501/503 一视同仁。
        let err = session
            .call_url(
                Method::Post,
                "https://mooc1.chaoxing.com/mooc-ans/work/addStudentWork".to_owned(),
                vec![("courseId".to_owned(), "1".to_owned())],
                None,
            )
            .await
            .expect_err("写请求 5xx 应判结果不确定");

        assert!(
            matches!(err, ProtoError::UncertainWrite(_)),
            "写请求 5xx 应落 UncertainWrite（退出码 5），实际 {err:?}"
        );
        assert_eq!(
            session.transport().requests().len(),
            1,
            "写请求 5xx 后只发一次：闸门的节奏逻辑不许把重放加回来（D6）"
        );
    }

    #[tokio::test]
    async fn login_hitting_antispider_maps_to_captcha_not_uncertain() {
        let mut blocked = response(200);
        blocked.body = "错误码 9010：请完成验证码校验".to_owned();
        let mut session = Session::new(FakeTransport::new(vec![blocked]));

        let err = session
            .call(&LOGIN, login::form_params("13800000000", "s3cret"))
            .await
            .expect_err("登录撞 9010 应判 Captcha");

        assert!(
            matches!(err, ProtoError::Captcha { .. }),
            "登录撞 9010 应判 Captcha（D8），实际 {err:?}"
        );
        assert_eq!(session.transport().requests().len(), 1, "写请求不重放");
    }
}
