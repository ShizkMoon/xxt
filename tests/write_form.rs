//! A5 验收与上传/提交边界。

macro_rules! tb { ($($t:tt)*) => { $($t)* }; }

tb! {
use std::io::Read;
use std::time::{SystemTime, UNIX_EPOCH};

use xxt::chaoxing::AuthorizedTransport;
use xxt::kernel::command::BoxFuture;
use xxt::kernel::gate::{AuthorizedRequest, Gate, GateClass};
use xxt::kernel::store::Store;
use xxt::proto::endpoints::WORK_CAPTCHA;
use xxt::proto::model::{SubmitForm, SubmitOutcome, UploadContext, ValidationStatus, SUBMIT_FIXED_FIELDS};
use xxt::proto::parse::{dowork, work_form};
use xxt::proto::session::{captcha_url, submit_url, Session};
use xxt::proto::transport::{BinaryRequest, FakeTransport, HttpTransport, Method, Request, Response, Transport, UploadRequest};
use xxt::proto::ProtoError;

const FINAL_QUIZ: &str = include_str!("fixtures/pages/biz-final-quiz.html");
const DOWORK: &str = include_str!("fixtures/pages/biz-dowork.html");
const UPLOAD_URL: &str = "https://mooc1.chaoxing.com/mooc-ans/mooc2/work/view";

fn parsed_form(html: &str) -> (SubmitForm, UploadContext) { work_form::parse_work_form(html).expect("作答页应能解析出提交表单") }
fn position(form: &SubmitForm, name: &str) -> usize { form.fields.iter().position(|field| field.name == name).unwrap_or_else(|| panic!("表单里没有 {name} 字段")) }
fn ok_response(body: &str) -> Response { Response { status: 200, location: None, body: body.to_owned(), set_cookies: Vec::new() } }
fn temp_artifact_file(tag: &str, bytes: &[u8]) -> std::path::PathBuf {
    let stamp = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
    let path = std::env::temp_dir().join(format!("xxt-write-form-{}-{stamp}-{tag}.png", std::process::id()));
    std::fs::write(&path, bytes).unwrap();
    path
}

#[test]
fn fixed_fields_keep_the_page_order() {
    for html in [FINAL_QUIZ, DOWORK] {
        let (form, _) = parsed_form(html);
        let names: Vec<&str> = form.fields.iter().take(SUBMIT_FIXED_FIELDS.len()).map(|field| field.name.as_str()).collect();
        assert_eq!(names, SUBMIT_FIXED_FIELDS);
        assert_eq!(form.fields.len(), 15 + 2 * 20, "15 个固定字段 + 20 题 × 2");
    }
}

#[test]
fn each_question_has_a_type_and_answer_field_in_page_order() {
    for html in [FINAL_QUIZ, DOWORK] {
        let (form, _) = parsed_form(html);
        let page = dowork::parse_dowork(html).expect("作答页应能解析");
        let slot_qids: Vec<&str> = form.slots.iter().map(|slot| slot.qid.as_str()).collect();
        let page_qids: Vec<&str> = page.questions.iter().map(|q| q.qid.as_str()).collect();
        assert_eq!(slot_qids, page_qids, "qid 顺序应与页面题目块一致");
        for slot in &form.slots {
            let answer_field = slot.answer_field.as_deref().unwrap_or_else(|| panic!("qid {} 没有 answer 字段", slot.qid));
            assert_eq!(slot.answer_type_field, format!("answertype{}", slot.qid));
            assert_eq!(answer_field, format!("answer{}", slot.qid));
            assert!(position(&form, &slot.answer_type_field) < position(&form, answer_field), "qid {} 的 answertype 必须排在 answer 之前", slot.qid);
        }
    }
}

#[test]
fn answerwqbid_ends_with_a_comma() {
    let (form, _) = parsed_form(FINAL_QUIZ);
    let value = form.field("answerwqbid").expect("表单应有 answerwqbid");
    assert!(value.ends_with(','), "answerwqbid 应以逗号结尾：{value}");
    let expected: String = form.slots.iter().map(|slot| format!("{},", slot.qid)).collect();
    assert_eq!(value, expected);
}

#[test]
fn pyflag_is_empty() {
    for html in [FINAL_QUIZ, DOWORK] { let (form, _) = parsed_form(html); assert_eq!(form.field("pyFlag"), Some("")); }
}

#[test]
fn submit_url_appends_or_bumps_version() {
    assert_eq!(submit_url("/mooc-ans/work/addStudentWorkNewWeb?token=t"), "https://mooc1.chaoxing.com/mooc-ans/work/addStudentWorkNewWeb?token=t&ua=pc&formType=post&saveStatus=1&version=1");
    assert_eq!(submit_url("https://mooc1.chaoxing.com/mooc-ans/work/addStudentWorkNewWeb?token=t&version=1"), "https://mooc1.chaoxing.com/mooc-ans/work/addStudentWorkNewWeb?token=t&version=2&ua=pc&formType=post&saveStatus=1");
    let (form, _) = parsed_form(FINAL_QUIZ);
    assert!(submit_url(&form.action_url).ends_with("&version=1"));
}

#[test]
fn upload_context_is_read_and_out_of_form_fields_stay_out() {
    let (form, upload) = parsed_form(FINAL_QUIZ);
    assert_eq!(upload.upload_enc, "ef7c1cab76ca11046876a4dfe38f56a6");
    assert_eq!(upload.timestamp_ms, 1_796_009_290_504);
    assert_eq!((upload.user_id.as_str(), upload.upload_type.as_str()), ("100000001", "work"));
    for name in ["addTimes", "limitWorkSubmitTimes", "uploadEnc", "userId", "enc", "submitStep", "matchEnc", "cfid"] {
        assert_eq!(form.field(name), None, "{name} 不该出现在提交体里");
    }
}

#[tokio::test]
async fn validate_maps_four_statuses_and_skips_unreadable_responses() {
    for (body, expected) in [
        (r#"{"status":3}"#, ValidationStatus::Ok), (r#"{"status":2}"#, ValidationStatus::NeedCaptcha),
        (r#"{"status":1}"#, ValidationStatus::AccountAbnormal), (r#"{"status":0}"#, ValidationStatus::Warning),
        ("<html>请重新登录</html>", ValidationStatus::Skipped), ("{}", ValidationStatus::Skipped),
    ] {
        let (form, _) = parsed_form(FINAL_QUIZ);
        let mut session = Session::new(FakeTransport::new(vec![ok_response(body)]));
        assert_eq!(session.validate(&form).await.expect("可判读的响应不该让 validate 报错"), expected, "正文 {body}");
    }
}

#[tokio::test]
async fn validate_asks_with_the_ids_from_the_form() {
    let (form, _) = parsed_form(FINAL_QUIZ);
    let mut session = Session::new(FakeTransport::new(vec![ok_response(r#"{"status":3}"#)]));
    session.validate(&form).await.expect("status=3 应正常返回");
    let seen = session.transport().requests();
    assert_eq!(seen.len(), 1);
    assert_eq!(seen[0].method, Method::Get);
    assert_eq!(seen[0].query, vec![("courseId".to_owned(), "300000003".to_owned()), ("classId".to_owned(), "300000004".to_owned()), ("cpi".to_owned(), "100000002".to_owned())]);
}

#[tokio::test]
async fn submit_maps_four_outcomes_and_sends_once() {
    let cases: [(&str, u16); 5] = [
        (r#"{"status":true}"#, 200),
        (r#"{"status":true,"stuStatus":5,"backUrl":"https://mooc1.chaoxing.com/mooc-ans/mooc2/work/task?id=1"}"#, 200),
        (r#"{"status":false,"msg":"作业已截止"}"#, 200),
        ("<html>502 Bad Gateway</html>", 200), ("", 500),
    ];
    for (body, status) in cases {
        let (form, _) = parsed_form(FINAL_QUIZ);
        let mut response = ok_response(body);
        response.status = status;
        let mut session = Session::new(FakeTransport::new(vec![response]));
        let outcome = session.submit(&form).await.expect("结果不确定不是 Err：它要落 pending，由调用方决定");
        let seen: Vec<Request> = session.transport().requests();
        assert_eq!(seen.len(), 1, "写请求只发一次，正文 {body}");
        assert_eq!(seen[0].method, Method::Post);
        assert_eq!(seen[0].url, submit_url(&form.action_url));
        assert_eq!(seen[0].form.len(), form.fields.len());
        for name in ["pyFlag", "workTimesEnc"] {
            assert!(seen[0].form.iter().any(|(n, v)| n == name && v.is_empty()));
        }
        match (body, status, outcome) {
            (_, 200, SubmitOutcome::Accepted) if body == r#"{"status":true}"# => {}
            (_, 200, SubmitOutcome::BackToTask { back_url }) => assert_eq!(back_url, "https://mooc1.chaoxing.com/mooc-ans/mooc2/work/task?id=1"),
            (_, 200, SubmitOutcome::Rejected { msg }) => assert_eq!(msg, "作业已截止"),
            (_, _, SubmitOutcome::Uncertain { reason }) => assert!(!reason.is_empty(), "不确定必须带原因"),
            (_, _, other) => panic!("正文 {body} 的判定不对：{other:?}"),
        }
    }
}

#[test]
fn work_times_enc_is_written_into_the_field_before_submit() {
    let (mut form, _) = parsed_form(FINAL_QUIZ);
    assert_eq!((form.field("workTimesEnc"), form.work_times_enc.as_str()), (Some(""), ""));
    form.set_work_times_enc("enc-from-verify-code");
    assert_eq!((form.field("workTimesEnc"), form.work_times_enc.as_str()), (Some("enc-from-verify-code"), "enc-from-verify-code"));
    assert_eq!((form.fields.len(), form.fields[14].name.as_str()), (55, "workTimesEnc"), "改写不增删字段且位置不变");
}

#[test]
fn submit_url_falls_back_to_the_registry_path_without_an_action() {
    let expected = "https://mooc1.chaoxing.com/mooc-ans/work/addStudentWorkNewWeb?ua=pc&formType=post&saveStatus=1&version=1";
    for action in ["", "   "] { assert_eq!(submit_url(action), expected, "action 为 {action:?}"); }
    assert!(submit_url("/mooc-ans/work/addStudentWorkNewWeb?token=t").contains("addStudentWorkNewWeb?token=t&ua=pc"));
}

#[test]
fn captcha_url_appends_a_cache_buster_to_the_given_endpoint() {
    assert_eq!(captcha_url(WORK_CAPTCHA.url, 1_796_009_290_504), "https://mooc1.chaoxing.com/mooc-ans/verifyCode/stuWork?1796009290504");
    assert_eq!(captcha_url("https://example.test/captcha", 7), "https://example.test/captcha?7");
}

#[tokio::test]
async fn validate_omits_missing_ids_instead_of_sending_empty_ones() {
    let (mut form, _) = parsed_form(FINAL_QUIZ);
    form.fields.retain(|field| field.name != "courseId");
    for field in form.fields.iter_mut().filter(|field| field.name == "classId") { field.value.clear(); }
    let mut session = Session::new(FakeTransport::new(vec![ok_response(r#"{"status":3}"#)]));
    session.validate(&form).await.expect("status=3 应正常返回");
    let seen = session.transport().requests();
    assert_eq!(seen[0].query, vec![("classId".to_owned(), String::new()), ("cpi".to_owned(), "100000002".to_owned())], "缺 courseId 就不发，空 classId 照发");
}

#[tokio::test]
async fn verify_code_reads_status_by_js_truthiness() {
    let cases = [
        (r#"{"status":true,"enc":"e"}"#, true), (r#"{"status":1,"enc":"e"}"#, true), (r#"{"status":"0","enc":"e"}"#, true),
        (r#"{"status":"success","enc":"e"}"#, true), (r#"{"status":false}"#, false), (r#"{"status":0}"#, false),
        (r#"{"status":""}"#, false), (r#"{"status":null}"#, false), ("{}", false),
    ];
    for (body, expected) in cases {
        let (form, _) = parsed_form(FINAL_QUIZ);
        let mut session = Session::new(FakeTransport::new(vec![ok_response(body)]));
        let outcome = session.verify_code(&form, "abcd").await.unwrap_or_else(|err| panic!("正文 {body} 不该报错：{err}"));
        assert_eq!(outcome.verified, expected, "正文 {body}");
        if expected { assert!(outcome.enc.is_some(), "响应带 enc 时要透传，正文 {body}"); }
    }
}

async fn upload_once(session: &mut Session<impl Transport>, upload: &UploadContext, path: &std::path::Path, filename: &str) -> Result<String, ProtoError> {
    session.upload_attachment(upload, UPLOAD_URL, path, filename, "image/png").await
}

#[tokio::test]
async fn upload_json_echo_containing_page_keywords_is_success() {
    let (_form, upload) = parsed_form(FINAL_QUIZ);
    let path = temp_artifact_file("echo", b"echo-png");
    let filename = "用户登录 9010 验证码.png";
    let body = serde_json::json!({ "state": "SUCCESS", "objectid": "obj-echo-1", "filename": filename }).to_string();
    let mut session = Session::new(FakeTransport::new(vec![ok_response(&body)]));
    let objectid = upload_once(&mut session, &upload, &path, filename).await.expect("JSON 回显文件名含页面关键词不得误判为登录/反爬");
    assert_eq!(objectid, "obj-echo-1");
    let uploads = session.transport().upload_requests();
    assert_eq!(uploads.len(), 1);
    assert!(uploads[0].fields.iter().any(|(key, value)| key == "name" && value == filename));
    let _ = std::fs::remove_file(&path);
}

#[tokio::test]
async fn upload_non_json_login_and_antispider_are_classified() {
    let (_form, upload) = parsed_form(FINAL_QUIZ);
    let path = temp_artifact_file("classify", b"classify-png");
    let mut login_session = Session::new(FakeTransport::new(vec![ok_response("<html>用户登录</html>")]));
    assert!(matches!(upload_once(&mut login_session, &upload, &path, "page.png").await.unwrap_err(), ProtoError::Auth));
    let mut captcha_session = Session::new(FakeTransport::new(vec![ok_response("<html>9010 请输入验证码</html>")]));
    assert!(matches!(upload_once(&mut captcha_session, &upload, &path, "page.png").await.unwrap_err(), ProtoError::Captcha { .. }));
    let mut redirect_session = Session::new(FakeTransport::new(vec![Response { status: 302, location: Some("https://example.test/elsewhere".to_string()), body: String::new(), set_cookies: Vec::new() }]));
    assert!(matches!(upload_once(&mut redirect_session, &upload, &path, "page.png").await.unwrap_err(), ProtoError::UncertainWrite(_)));
    let _ = std::fs::remove_file(&path);
}

#[tokio::test]
async fn submit_login_redirect_is_auth_not_uncertain() {
    let (form, _) = parsed_form(FINAL_QUIZ);
    let mut response = ok_response("");
    response.status = 302;
    response.location = Some("https://passport2.chaoxing.com/login?redirect=work".to_string());
    let mut session = Session::new(FakeTransport::new(vec![response]));
    let err = session.submit(&form).await.unwrap_err();
    assert!(matches!(err, ProtoError::Auth), "3xx 登录跳转确定未写入：{err:?}");
    assert_eq!(session.transport().requests().len(), 1, "写请求只发一次");
}

#[tokio::test(start_paused = true)]
async fn validate_classifies_login_and_antispider_html_and_skips_other_non_json() {
    let (form, _) = parsed_form(FINAL_QUIZ);
    let mut login_session = Session::new(FakeTransport::new(vec![ok_response("<html>用户登录</html>")]));
    assert!(matches!(login_session.validate(&form).await.unwrap_err(), ProtoError::Auth), "HTTP 200 登录页应判为会话失效");
    let antispider = ok_response("<html>9010 请输入验证码</html>");
    let mut captcha_session = Session::new(FakeTransport::new(vec![antispider.clone(), antispider.clone(), antispider.clone(), antispider]));
    assert!(matches!(captcha_session.validate(&form).await.unwrap_err(), ProtoError::Captcha { .. }), "HTTP 200 antispider 拦截页应判为验证码");
    let mut other_session = Session::new(FakeTransport::new(vec![ok_response("<html>proxy error</html>")]));
    assert_eq!(other_session.validate(&form).await.expect("其他非 JSON 仍按跳过处理"), ValidationStatus::Skipped);
}

#[tokio::test]
async fn submit_http_200_login_html_is_uncertain_and_posts_once() {
    let (form, _) = parsed_form(FINAL_QUIZ);
    let mut session = Session::new(FakeTransport::new(vec![ok_response("<html>用户登录</html>")]));
    let outcome = session.submit(&form).await.expect("200 登录页保守落 Uncertain，不抛 Auth 也不重放");
    assert!(matches!(outcome, SubmitOutcome::Uncertain { .. }), "200 HTML 登录页当前按 Uncertain：{outcome:?}");
    assert_eq!(session.transport().requests().len(), 1, "写请求只发一次");
}

#[tokio::test]
async fn upload_transport_error_does_not_leak_query_secrets() {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let server = std::thread::spawn(move || { if let Ok((mut stream, _)) = listener.accept() { let mut byte = [0u8; 1]; let _ = stream.read(&mut byte); drop(stream); } });
    let path = temp_artifact_file("transport-error", b"upload leak test");
    let transport = HttpTransport::new().unwrap();
    let request = UploadRequest {
        url: format!("http://{addr}/mooc-ans/work/upload"),
        query: vec![("uploadtype".to_string(), "work".to_string()), ("source".to_string(), "1".to_string()), ("enc2".to_string(), "SECRET_UPLOAD_ENC_7c1d".to_string()), ("t".to_string(), "1760000000000".to_string()), ("uid".to_string(), "SECRET_UID_42".to_string())],
        fields: vec![("name".to_string(), "page.png".to_string())],
        file_field: "upfile".to_string(), file_path: path.clone(), file_name: "page.png".to_string(), file_mime: "image/png".to_string(),
        referer: Some(UPLOAD_URL.to_string()), cookies: Vec::new(), max_bytes: 1024 * 1024, timeout_secs: 5,
    };
    let err = transport.send_upload(request).await.unwrap_err();
    let text = err.to_string();
    assert!(matches!(err, ProtoError::Transport(_)));
    for secret in ["SECRET_UPLOAD_ENC_7c1d", "SECRET_UID_42", "enc2=", "uid=", "127.0.0.1"] {
        assert!(!text.contains(secret), "传输错误不得泄露 URL/查询参数 {secret:?}：{text}");
    }
    server.join().unwrap();
    let _ = std::fs::remove_file(&path);
}

struct DefaultUploadTransport;
impl Transport for DefaultUploadTransport {
    async fn send(&self, _request: Request) -> Result<Response, ProtoError> { Err(ProtoError::Transport("unused".to_string())) }
}
struct DefaultAuthorizedUploadTransport;
impl AuthorizedTransport for DefaultAuthorizedUploadTransport {
    fn send<'a>(&'a self, _request: AuthorizedRequest<Request>) -> BoxFuture<'a, Result<Response, ProtoError>> { Box::pin(async { Err(ProtoError::Transport("unused".to_string())) }) }
}

fn secret_default_upload_request() -> UploadRequest {
    UploadRequest {
        url: "https://mooc1.chaoxing.com/mooc-ans/work/upload?enc2=SECRET_UPLOAD_ENC_7c1d&uid=SECRET_UID_42&t=1760000000000".to_string(),
        query: vec![("enc2".to_string(), "SECRET_UPLOAD_ENC_7c1d".to_string()), ("uid".to_string(), "SECRET_UID_42".to_string()), ("t".to_string(), "1760000000000".to_string())],
        fields: vec![("name".to_string(), "page.png".to_string())], file_field: "upfile".to_string(), file_path: std::path::PathBuf::from("missing-default-upload.png"), file_name: "page.png".to_string(), file_mime: "image/png".to_string(),
        referer: Some(UPLOAD_URL.to_string()), cookies: Vec::new(), max_bytes: 1024 * 1024, timeout_secs: 5,
    }
}
fn assert_no_default_secrets(err: &ProtoError, label: &str, expected_message: &str) {
    let text = err.to_string();
    assert!(matches!(err, ProtoError::Transport(_)));
    assert!(text.contains(expected_message), "{label} 应仍报不支持：{text}");
    for secret in ["SECRET_UPLOAD_ENC_7c1d", "SECRET_UID_42", "enc2=", "uid=", "?t=", "mooc1.chaoxing.com"] {
        assert!(!text.contains(secret), "{label} 的默认错误不得泄露 URL/查询参数 {secret:?}：{text}");
    }
}
fn secret_default_binary_request() -> BinaryRequest {
    BinaryRequest { url: secret_default_upload_request().url, referer: Some(UPLOAD_URL.to_string()), cookies: Vec::new(), path: std::path::PathBuf::from("missing-default-download.bin"), max_bytes: None }
}

#[tokio::test]
async fn default_upload_transports_do_not_leak_url_in_errors() {
    let transport = DefaultUploadTransport;
    let err = transport.send_upload(secret_default_upload_request()).await.unwrap_err();
    assert_no_default_secrets(&err, "Transport::send_upload", "该 Transport 不支持 multipart 上传");
    let err = transport.fetch_binary(secret_default_binary_request()).await.unwrap_err();
    assert_no_default_secrets(&err, "Transport::fetch_binary", "该 Transport 不支持二进制下载");
    let stamp = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
    let db_path = std::env::temp_dir().join(format!("xxt-write-form-gate-{}-{stamp}.db", std::process::id()));
    let gate = Gate::new(Store::open(&db_path).unwrap());
    let upload_permit = gate.reserve(1, "write-form-default-upload", GateClass::Write).unwrap();
    let binary_permit = gate.reserve(1, "write-form-default-binary", GateClass::Binary).unwrap();
    drop(gate);
    let transport = DefaultAuthorizedUploadTransport;
    let err = transport.send_upload(AuthorizedRequest::new(upload_permit, secret_default_upload_request())).await.unwrap_err();
    assert_no_default_secrets(&err, "AuthorizedTransport::send_upload", "该 Transport 不支持 multipart 上传");
    let err = transport.fetch_binary(AuthorizedRequest::new(binary_permit, secret_default_binary_request())).await.unwrap_err();
    assert_no_default_secrets(&err, "AuthorizedTransport::fetch_binary", "该 Transport 不支持二进制下载");
    for suffix in ["", "-wal", "-shm"] { let _ = std::fs::remove_file(format!("{}{suffix}", db_path.display())); }
}
}
