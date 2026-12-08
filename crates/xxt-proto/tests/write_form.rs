//! A5 的八条验收：固定字段顺序、每题一对的答案位、`answerwqbid` 尾逗号、`pyFlag` 空串、
//! `version` 递增、上传凭据、`/work/validate` 四态、提交四态与「写请求只发一次」。
//!
//! fixture 是 `C:/Repos/xuexitong-submit/biz-final-quiz.html` 与 `biz-dowork.html` 的等价副本
//! （`tests/fixtures/pages/`，已登记在 `fixtures::REGISTERED_PAGES`）。`biz-final-quiz.html`
//! 是章节测验页，`biz-dowork.html` 是作业页：同一套 DOM 的两次采集，两套都要认。

use xxt_proto::model::SUBMIT_FIXED_FIELDS;
use xxt_proto::model::{SubmitForm, SubmitOutcome, UploadContext, ValidationStatus};
use xxt_proto::parse::{dowork, work_form};
use xxt_proto::session::{submit_url, Session};
use xxt_proto::transport::{FakeTransport, Method, Request, Response};

const FINAL_QUIZ: &str = include_str!("../../../tests/fixtures/pages/biz-final-quiz.html");
const DOWORK: &str = include_str!("../../../tests/fixtures/pages/biz-dowork.html");

fn parsed_form(html: &str) -> (SubmitForm, UploadContext) {
    work_form::parse_work_form(html).expect("作答页应能解析出提交表单")
}

fn position(form: &SubmitForm, name: &str) -> usize {
    form.fields
        .iter()
        .position(|field| field.name == name)
        .unwrap_or_else(|| panic!("表单里没有 {name} 字段"))
}

fn ok_response(body: &str) -> Response {
    Response {
        status: 200,
        location: None,
        body: body.to_owned(),
        set_cookies: Vec::new(),
    }
}

/// 断言 1：15 个固定字段按页面顺序出现在最前面，其后每题一对字段。
#[test]
fn fixed_fields_keep_the_page_order() {
    for html in [FINAL_QUIZ, DOWORK] {
        let (form, _) = parsed_form(html);
        let names: Vec<&str> = form
            .fields
            .iter()
            .take(SUBMIT_FIXED_FIELDS.len())
            .map(|field| field.name.as_str())
            .collect();
        assert_eq!(names, SUBMIT_FIXED_FIELDS);
        assert_eq!(form.fields.len(), 15 + 2 * 20, "15 个固定字段 + 20 题 × 2");
    }
}

/// 断言 2：每题一对 `answertype{qid}` / `answer{qid}`，前者在前，qid 顺序与题目块一致。
/// 题目块顺序取自另一个 parser（`parse::dowork`），两个 parser 对同一页的 qid 顺序必须一致。
#[test]
fn each_question_has_a_type_and_answer_field_in_page_order() {
    for html in [FINAL_QUIZ, DOWORK] {
        let (form, _) = parsed_form(html);
        let page = dowork::parse_dowork(html).expect("作答页应能解析");
        let slot_qids: Vec<&str> = form.slots.iter().map(|slot| slot.qid.as_str()).collect();
        let page_qids: Vec<&str> = page.questions.iter().map(|q| q.qid.as_str()).collect();
        assert_eq!(slot_qids, page_qids, "qid 顺序应与页面题目块一致");
        for slot in &form.slots {
            let answer_field = slot
                .answer_field
                .as_deref()
                .unwrap_or_else(|| panic!("qid {} 没有 answer 字段", slot.qid));
            assert_eq!(slot.answer_type_field, format!("answertype{}", slot.qid));
            assert_eq!(answer_field, format!("answer{}", slot.qid));
            assert!(
                position(&form, &slot.answer_type_field) < position(&form, answer_field),
                "qid {} 的 answertype 必须排在 answer 之前",
                slot.qid
            );
        }
    }
}

/// 断言 3：`answerwqbid` 是全部 qid 的逗号串，带尾随逗号（`biz-final-quiz.html:1996`）。
#[test]
fn answerwqbid_ends_with_a_comma() {
    let (form, _) = parsed_form(FINAL_QUIZ);
    let value = form.field("answerwqbid").expect("表单应有 answerwqbid");
    assert!(value.ends_with(','), "answerwqbid 应以逗号结尾：{value}");
    let expected: String = form
        .slots
        .iter()
        .map(|slot| format!("{},", slot.qid))
        .collect();
    assert_eq!(value, expected);
}

/// 断言 4：`pyFlag` 提交时是空串（暂存才填 1，本票不实现暂存）。
#[test]
fn pyflag_is_empty() {
    for html in [FINAL_QUIZ, DOWORK] {
        let (form, _) = parsed_form(html);
        assert_eq!(form.field("pyFlag"), Some(""));
    }
}

/// 断言 5：提交地址没有 `version` 时追加 1，已有 `&version=1` 时变成 2
/// （`biz-final-quiz.html:2276-2289` 的 `version()`）。
#[test]
fn submit_url_appends_or_bumps_version() {
    assert_eq!(
        submit_url("/mooc-ans/work/addStudentWorkNewWeb?token=t"),
        "https://mooc1.chaoxing.com/mooc-ans/work/addStudentWorkNewWeb?token=t\
         &ua=pc&formType=post&saveStatus=1&version=1"
    );
    assert_eq!(
        submit_url(
            "https://mooc1.chaoxing.com/mooc-ans/work/addStudentWorkNewWeb?token=t&version=1"
        ),
        "https://mooc1.chaoxing.com/mooc-ans/work/addStudentWorkNewWeb?token=t\
         &version=2&ua=pc&formType=post&saveStatus=1"
    );
    // 页面 action 现在不带 version，实际走的是追加分支。
    let (form, _) = parsed_form(FINAL_QUIZ);
    assert!(submit_url(&form.action_url).ends_with("&version=1"));
}

/// 断言 6：上传凭据从有 id 无 name 的 hidden 取到；`<form>` 之外的 hidden 与只有 id 的
/// hidden 都不进提交体。
#[test]
fn upload_context_is_read_and_out_of_form_fields_stay_out() {
    let (form, upload) = parsed_form(FINAL_QUIZ);
    assert_eq!(upload.upload_enc, "ef7c1cab76ca11046876a4dfe38f56a6");
    assert_eq!(upload.timestamp_ms, 1_796_009_290_504);
    assert_eq!(upload.user_id, "100000001");
    assert_eq!(upload.upload_type, "work");
    for name in [
        "addTimes",
        "limitWorkSubmitTimes",
        "uploadEnc",
        "userId",
        "enc",
        "submitStep",
        "matchEnc",
        "cfid",
    ] {
        assert_eq!(form.field(name), None, "{name} 不该出现在提交体里");
    }
}

/// 断言 7：`/work/validate` 的 3/2/1/0 四态，以及探测不到可判读响应时的 `Skipped`。
#[tokio::test]
async fn validate_maps_four_statuses_and_skips_unreadable_responses() {
    for (body, expected) in [
        (r#"{"status":3}"#, ValidationStatus::Ok),
        (r#"{"status":2}"#, ValidationStatus::NeedCaptcha),
        (r#"{"status":1}"#, ValidationStatus::AccountAbnormal),
        (r#"{"status":0}"#, ValidationStatus::Warning),
        // 会话失效时这个端点回的是登录页 HTML，不是 JSON。
        ("<html>请重新登录</html>", ValidationStatus::Skipped),
        ("{}", ValidationStatus::Skipped),
    ] {
        let (form, _) = parsed_form(FINAL_QUIZ);
        let mut session = Session::new(FakeTransport::new(vec![ok_response(body)]));
        let status = session
            .validate(&form)
            .await
            .expect("可判读的响应不该让 validate 报错");
        assert_eq!(status, expected, "正文 {body}");
    }
}

/// 校验请求带的是表单里的三个 id，不是猜出来的。
#[tokio::test]
async fn validate_asks_with_the_ids_from_the_form() {
    let (form, _) = parsed_form(FINAL_QUIZ);
    let mut session = Session::new(FakeTransport::new(vec![ok_response(r#"{"status":3}"#)]));
    session.validate(&form).await.expect("status=3 应正常返回");
    let seen = session.transport().requests();
    assert_eq!(seen.len(), 1);
    assert_eq!(seen[0].method, Method::Get);
    assert_eq!(
        seen[0].query,
        vec![
            ("courseId".to_owned(), "300000003".to_owned()),
            ("classId".to_owned(), "300000004".to_owned()),
            ("cpi".to_owned(), "100000002".to_owned()),
        ]
    );
}

/// 断言 8：提交响应四态，非 JSON 落 `Uncertain`，且整个过程中写请求只发一次（D6）。
#[tokio::test]
async fn submit_maps_four_outcomes_and_sends_once() {
    let cases: [(&str, u16); 5] = [
        (r#"{"status":true}"#, 200),
        (
            r#"{"status":true,"stuStatus":5,"backUrl":"https://mooc1.chaoxing.com/mooc-ans/mooc2/work/task?id=1"}"#,
            200,
        ),
        (r#"{"status":false,"msg":"作业已截止"}"#, 200),
        ("<html>502 Bad Gateway</html>", 200),
        ("", 500),
    ];
    for (body, status) in cases {
        let (form, _) = parsed_form(FINAL_QUIZ);
        let mut response = ok_response(body);
        response.status = status;
        let mut session = Session::new(FakeTransport::new(vec![response]));
        let outcome = session
            .submit(&form)
            .await
            .expect("结果不确定不是 Err：它要落 pending，由调用方决定");
        let seen: Vec<Request> = session.transport().requests();
        assert_eq!(seen.len(), 1, "写请求只发一次，正文 {body}");
        assert_eq!(seen[0].method, Method::Post);
        assert_eq!(seen[0].url, submit_url(&form.action_url));
        assert_eq!(seen[0].form.len(), form.fields.len());
        assert!(seen[0]
            .form
            .iter()
            .any(|(name, value)| name == "pyFlag" && value.is_empty()));
        assert!(seen[0]
            .form
            .iter()
            .any(|(name, value)| name == "workTimesEnc" && value.is_empty()));

        match (body, status, outcome) {
            (_, 200, SubmitOutcome::Accepted) if body == r#"{"status":true}"# => {}
            (_, 200, SubmitOutcome::BackToTask { back_url }) => {
                assert_eq!(
                    back_url,
                    "https://mooc1.chaoxing.com/mooc-ans/mooc2/work/task?id=1"
                );
            }
            (_, 200, SubmitOutcome::Rejected { msg }) => assert_eq!(msg, "作业已截止"),
            (_, _, SubmitOutcome::Uncertain { reason }) => {
                assert!(!reason.is_empty(), "不确定必须带原因");
            }
            (_, _, other) => panic!("正文 {body} 的判定不对：{other:?}"),
        }
    }
}

/// `workTimesEnc` 不是常量：验证码换来的 `enc` 要在发请求前写进字段，其余字段不动
/// （`biz-final-quiz.html:718` 初值空串、`:248-250` 写入）。
#[test]
fn work_times_enc_is_written_into_the_field_before_submit() {
    let (mut form, _) = parsed_form(FINAL_QUIZ);
    assert_eq!(form.field("workTimesEnc"), Some(""));
    assert_eq!(form.work_times_enc, "");

    form.set_work_times_enc("enc-from-verify-code");

    assert_eq!(form.field("workTimesEnc"), Some("enc-from-verify-code"));
    assert_eq!(form.work_times_enc, "enc-from-verify-code");
    assert_eq!(form.fields.len(), 55, "改写不增删字段");
    assert_eq!(form.fields[14].name, "workTimesEnc", "位置不变");
}
