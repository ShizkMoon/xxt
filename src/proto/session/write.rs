//! 写侧会话方法：提交前校验、提交、回跳页、验证码校验与验证码图片。
//!
//! 与 `session::read` 的两条区别：
//!
//! 1. 提交走 `Session::send_once`，只发一次，不套 4/15/45s 的读请求阶梯（D6）。写请求
//!    5xx 或断连时服务端到底落没落库无法确认，重放会把「可能已经交上」变成两次提交。
//! 2. 校验与验证码是 GET，但它们决定「要不要继续写」，所以失败一律降级成可判读的结论
//!    （`ValidationStatus::Skipped`）或明确错误，不把网络抖动当成提交失败的证据。
//!
//! 这里不发任何 body 以外的状态变更：`workTimesEnc` 由调用方在 `SubmitForm` 上写好
//! （`SubmitForm::set_work_times_enc`），本模块只读表单。

use super::{head, params, Session};
use crate::proto::endpoints::{
    Endpoint, WORK_PROMPT, WORK_SUBMIT, WORK_UPLOAD, WORK_VALIDATE, WORK_VERIFY_CODE,
};
use crate::proto::error::ProtoError;
use crate::proto::model::civil::{Date, CN_OFFSET_SECS};
use crate::proto::model::{
    PromptPage, SubmitForm, SubmitOutcome, UploadContext, ValidationStatus, VerifyCodeOutcome,
};
use crate::proto::parse;
use crate::proto::transport::{
    classify, is_antispider, is_antispider_response, is_login_location, is_login_page,
    BinaryRequest, BinaryResponse, Method, Request, Response, Transport, UploadRequest, Verdict,
};
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};
const SUBMIT_QUERY: &str = "ua=pc&formType=post&saveStatus=1";
const DOWORK_HOST: &str = "https://mooc1.chaoxing.com";
const PROMPT_REDIRECTS_MAX: usize = 3;
/// 单次附件上传的客户端超时（秒），与参考实现 `upload.py` 的 120s 一致。
const UPLOAD_TIMEOUT_SECS: u64 = 120;
impl<T: Transport> Session<T> {
    pub async fn validate(&mut self, form: &SubmitForm) -> Result<ValidationStatus, ProtoError> {
        let query: Vec<(&str, &str)> = ["courseId", "classId", "cpi"]
            .into_iter()
            .filter_map(|name| form.field(name).map(|value| (name, value)))
            .collect();
        let response = match self.call(&WORK_VALIDATE, params(&query)).await {
            Ok(response) => response,
            Err(
                err @ (ProtoError::Auth | ProtoError::Captcha { .. } | ProtoError::Risk { .. }),
            ) => return Err(err),
            Err(err) => {
                tracing::debug!(error = %err, "提交前校验探测失败，按跳过处理");
                return Ok(ValidationStatus::Skipped);
            }
        };
        validation_status(&response.body)
    }
    pub async fn submit(&mut self, form: &SubmitForm) -> Result<SubmitOutcome, ProtoError> {
        let request = Request {
            method: Method::Post,
            url: submit_url(&form.action_url),
            query: Vec::new(),
            form: form
                .fields
                .iter()
                .map(|field| (field.name.clone(), field.value.clone()))
                .collect(),
            // 这一点未验证，不编造一个地址。
            referer: None,
            cookies: Vec::new(),
        };
        let response = match self.send_once(request).await {
            Ok(response) => response,
            Err(err @ ProtoError::Captcha { .. })
            | Err(err @ ProtoError::Risk { .. })
            | Err(err @ ProtoError::Auth) => {
                return Err(err);
            }
            Err(err) => {
                tracing::warn!(error = %err, "提交请求没有拿到响应，结果不确定");
                return Ok(SubmitOutcome::Uncertain {
                    reason: format!("提交请求没有拿到响应：{err}"),
                });
            }
        };
        if is_antispider_response(&response) {
            // 9010 拦截页发生在写入之前（设计 §5.4）；写路径不重放，交 challenge 流程。
            fail! { ProtoError::Captcha {endpoint: WORK_SUBMIT.id.to_owned(),} };
        }
        match classify(
            WORK_SUBMIT.id,
            Method::Post,
            0,
            Some(response.status),
            response.location.as_deref(),
            &response.body,
        ) {
            Verdict::LoginPage => return Err(ProtoError::Auth),
            // POST 不是幂等请求，`classify` 不会给写请求判 Captcha；这一臂只为穷尽。
            Verdict::Captcha { .. } => {
                fail! { ProtoError::Captcha {endpoint: WORK_SUBMIT.id.to_owned(),} };
            }
            Verdict::Ok => {}
            // 写请求的 5xx、429 与 9010 都落在这里：结果不确定，不重放。后三臂 POST 到
            // 不了：`classify` 不给非幂等请求判 `Fatal`/`Retry`，`Risk` 由闸门产出。
            Verdict::Uncertain | Verdict::Fatal | Verdict::Retry { .. } | Verdict::Risk { .. } => {
                return Ok(SubmitOutcome::Uncertain {
                    reason: format!("提交返回 HTTP {}", response.status),
                });
            }
        }
        submit_outcome(&response.body)
    }
    pub async fn upload_attachment(
        &mut self,
        context: &UploadContext,
        referer: &str,
        path: &Path,
        filename: &str,
        mime: &str,
    ) -> Result<String, ProtoError> {
        if context.upload_enc.trim().is_empty()
            || context.user_id.trim().is_empty()
            || context.upload_type.trim().is_empty()
            || context.timestamp_ms <= 0
        {
            fail! { ProtoError::drift(WORK_UPLOAD.id, "附件上传凭据不完整（缺少 uploadEnc/timestamp/userId/uploadtype）",) };
        }
        if referer.trim().is_empty() {
            fail! { ProtoError::drift(WORK_UPLOAD.id, "附件上传缺少作答页 Referer",) };
        }
        let metadata = std::fs::symlink_metadata(path)
            .map_err(|_| ProtoError::drift(WORK_UPLOAD.id, "附件文件不存在或不可访问"))?;
        if metadata.file_type().is_symlink() || !metadata.file_type().is_file() {
            fail! { ProtoError::drift(WORK_UPLOAD.id, "附件必须是非 symlink 的普通文件",) };
        }
        if metadata.len() == 0 || metadata.len() > xxt_core::contract::v2::MAX_ARTIFACT_BYTES {
            fail! { ProtoError::drift(WORK_UPLOAD.id, "附件为空或超过 200 MiB 上限",) };
        }
        let last_modified_date = last_modified_date(path)?;
        let request = UploadRequest {
            url: WORK_UPLOAD.url.to_owned(),
            query: vec![
                ("uploadtype".to_owned(), context.upload_type.clone()),
                ("source".to_owned(), "1".to_owned()),
                ("enc2".to_owned(), context.upload_enc.clone()),
                ("t".to_owned(), context.timestamp_ms.to_string()),
                ("uid".to_owned(), context.user_id.clone()),
            ],
            fields: vec![
                ("name".to_owned(), filename.to_owned()),
                ("type".to_owned(), mime.to_owned()),
                ("lastModifiedDate".to_owned(), last_modified_date),
            ],
            file_field: "upfile".to_owned(),
            file_path: path.to_path_buf(),
            file_name: filename.to_owned(),
            file_mime: mime.to_owned(),
            referer: Some(referer.to_owned()),
            cookies: Vec::new(),
            max_bytes: xxt_core::contract::v2::MAX_ARTIFACT_BYTES,
            timeout_secs: UPLOAD_TIMEOUT_SECS,
        };
        let response = match self.send_upload_once(request).await {
            Ok(response) => response,
            Err(err @ ProtoError::Auth)
            | Err(err @ ProtoError::Captcha { .. })
            | Err(err @ ProtoError::Risk { .. })
            | Err(err @ ProtoError::ParseDrift { .. }) => return Err(err),
            Err(err) => {
                fail! { ProtoError::UncertainWrite(format! ("上传附件请求没有拿到响应：{err}"),) };
            }
        };
        parse_upload_response(&response)
    }
    /// 真页样本为零（未验证），所以只回最终地址与 `<title>`，不解析页面上的按钮与链接。
    pub async fn prompt(&mut self, form: &SubmitForm) -> Result<PromptPage, ProtoError> {
        let course_id = required(form, "courseId", WORK_PROMPT.id)?;
        let class_id = required(form, "classId", WORK_PROMPT.id)?;
        let cpi = required(form, "cpi", WORK_PROMPT.id)?;
        let work_id = required(form, "workRelationId", WORK_PROMPT.id)?;
        let answer_id = required(form, "workAnswerId", WORK_PROMPT.id)?;
        let enc = form.page_enc.clone();
        if enc.is_empty() {
            fail! { ProtoError::drift(WORK_PROMPT.id, "作答页没有 #enc hidden，回跳页拼不出参数",) };
        }
        let mut response = self
            .call(
                &WORK_PROMPT,
                form! { "courseId", &course_id, "classId", &class_id, "cpi", &cpi, "workId", &work_id, "answerId", &answer_id, "enc", &enc },
            )
            .await?;
        let mut url = WORK_PROMPT.url.to_owned();
        for _ in 0..PROMPT_REDIRECTS_MAX {
            if response.status != 302 {
                break;
            }
            let Some(location) = response
                .location
                .clone()
                .filter(|location| location.starts_with("http"))
            else {
                break;
            };
            let next = location.replacen("http://", "https://", 1);
            url = next.clone();
            response = self.call_url(Method::Get, next, Vec::new(), None).await?;
        }
        let doc = parse::parse_html(&response.body, WORK_PROMPT.id)?;
        let title = parse::first_text(doc.root_element(), "title").filter(|t| !t.is_empty());
        Ok(PromptPage { url, title })
    }
    pub async fn verify_code(
        &mut self,
        form: &SubmitForm,
        input: &str,
    ) -> Result<VerifyCodeOutcome, ProtoError> {
        let course_id = required(form, "courseId", WORK_VERIFY_CODE.id)?;
        let class_id = required(form, "classId", WORK_VERIFY_CODE.id)?;
        let cpi = required(form, "cpi", WORK_VERIFY_CODE.id)?;
        let work_id = required(form, "workRelationId", WORK_VERIFY_CODE.id)?;
        let answer_id = required(form, "workAnswerId", WORK_VERIFY_CODE.id)?;
        let response = self
            .call(
                &WORK_VERIFY_CODE,
                form! { "courseId", &course_id, "classId", &class_id, "cpi", &cpi, "workId", &work_id, "answerId", &answer_id, "inputCode", input },
            )
            .await?;
        let value: serde_json::Value = serde_json::from_str(&response.body).map_err(|_| {
            ProtoError::drift(
                WORK_VERIFY_CODE.id,
                format!(
                    "响应不是 JSON（HTTP {}）：{}",
                    response.status,
                    head(&response.body, 120)
                ),
            )
        })?;
        let verified = js_truthy(value.get("status"));
        Ok(VerifyCodeOutcome {
            verified,
            enc: value
                .get("enc")
                .and_then(serde_json::Value::as_str)
                .map(str::to_owned),
            msg: value
                .get("msg")
                .and_then(serde_json::Value::as_str)
                .map(str::to_owned),
        })
    }
    pub async fn captcha_image(
        &self,
        endpoint: &Endpoint,
        path: &Path,
    ) -> Result<BinaryResponse, ProtoError> {
        self.transport()
            .fetch_binary(BinaryRequest {
                url: captcha_url(endpoint.url, epoch_ms()),
                referer: None,
                cookies: self.jar().pairs(),
                path: path.to_path_buf(),
                max_bytes: None,
            })
            .await
    }
    pub async fn antispider_captcha_image(
        &mut self,
        host: &str,
        path: &Path,
        stamp_ms: u128,
    ) -> Result<BinaryResponse, ProtoError> {
        self.transport()
            .fetch_binary(BinaryRequest {
                url: crate::proto::endpoints::antispider_captcha_url(host, stamp_ms),
                referer: Some(crate::proto::endpoints::ANTISPIDER_REFERER.to_owned()),
                cookies: self.jar().pairs(),
                path: path.to_path_buf(),
                max_bytes: Some(crate::proto::endpoints::ANTISPIDER_IMAGE_MAX_BYTES),
            })
            .await
    }
    /// 通用返爬交码：只发一次（`send_once`），不跟随 3xx、不重放；调用方按 302/202
    pub async fn antispider_verify(
        &mut self,
        endpoint: &crate::proto::endpoints::AntispiderVerifyEndpoint,
        input: &str,
    ) -> Result<Response, ProtoError> {
        let (query, form) = match endpoint.method {
            Method::Get => (form! { "ucode", input, "app", "0" }, Vec::new()),
            Method::Post => (Vec::new(), form! { "app", "0", "ucode", input }),
        };
        self.send_once(Request {
            method: endpoint.method,
            url: endpoint.url.to_owned(),
            query,
            form,
            referer: Some(crate::proto::endpoints::ANTISPIDER_REFERER.to_owned()),
            cookies: Vec::new(),
        })
        .await
    }
}
fn last_modified_date(path: &Path) -> Result<String, ProtoError> {
    let modified = std::fs::metadata(path)
        .and_then(|metadata| metadata.modified())
        .map_err(|_| ProtoError::drift(WORK_UPLOAD.id, "无法读取附件修改时间"))?;
    let secs = match modified.duration_since(UNIX_EPOCH) {
        Ok(duration) => i64::try_from(duration.as_secs()).unwrap_or(i64::MAX),
        Err(err) => -(i64::try_from(err.duration().as_secs()).unwrap_or(i64::MAX)),
    };
    let local = secs.saturating_add(CN_OFFSET_SECS);
    let days = local.div_euclid(86_400);
    let seconds_of_day = local.rem_euclid(86_400);
    let date = Date::from_days(days);
    let weekday = ["Mon", "Tue", "Wed", "Thu", "Fri", "Sat", "Sun"]
        [(date.weekday().saturating_sub(1) as usize).min(6)];
    let month = [
        "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
    ][(date.month.saturating_sub(1) as usize).min(11)];
    Ok(format!(
        "{weekday} {month} {:02} {:04} {:02}:{:02}:{:02} GMT+0800 (China Standard Time)",
        date.day,
        date.year,
        seconds_of_day / 3600,
        (seconds_of_day % 3600) / 60,
        seconds_of_day % 60
    ))
}
fn parse_upload_response(response: &Response) -> Result<String, ProtoError> {
    if response.status == 401 || is_login_location(response.location.as_deref()) {
        return Err(ProtoError::Auth);
    }
    if (300..400).contains(&response.status) {
        fail! { ProtoError::UncertainWrite(format! ("上传返回 HTTP {} 重定向，未登录判定不成立", response.status),) };
    }
    if response.status == 429 || response.status >= 500 {
        fail! { ProtoError::UncertainWrite(format! ("上传返回 HTTP {}", response.status),) };
    }
    // 不能触发 HTML 登录页或反爬页判定。只有非 JSON 响应才做页面文本判定。
    let value: serde_json::Value = match serde_json::from_str(&response.body) {
        Ok(value) => value,
        Err(_) => {
            if is_antispider_response(response) {
                fail! { ProtoError::Captcha {endpoint: WORK_UPLOAD.id.to_owned(),} };
            }
            if is_login_page(&response.body) {
                return Err(ProtoError::Auth);
            }
            fail! { ProtoError::drift(WORK_UPLOAD.id, format! ("上传响应不是 JSON（HTTP {}）：{}", response.status, head(&response.body, 120)),) };
        }
    };
    let state = value
        .get("state")
        .and_then(serde_json::Value::as_str)
        .ok_or_else(|| ProtoError::drift(WORK_UPLOAD.id, "上传响应缺少 state"))?;
    if !state.eq_ignore_ascii_case("SUCCESS") {
        fail! { ProtoError::drift(WORK_UPLOAD.id, format!("上传状态不是 SUCCESS：{}", head(state, 80)),) };
    }
    extract_objectid(&value).ok_or_else(|| {
        ProtoError::drift(
            WORK_UPLOAD.id,
            "上传响应缺少合法 objectid（字段与 url 均未取到）",
        )
    })
}
fn valid_objectid(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 128
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
}
fn extract_objectid(value: &serde_json::Value) -> Option<String> {
    if let Some(direct) = value
        .get("objectid")
        .and_then(serde_json::Value::as_str)
        .map(str::trim)
        .filter(|objectid| valid_objectid(objectid))
    {
        return Some(direct.to_owned());
    }
    let url = value.get("url").and_then(serde_json::Value::as_str)?;
    for marker in ["/star4/", "objectId="] {
        if let Some((_, rest)) = url.split_once(marker) {
            let candidate = rest
                .split(['/', '&', '?', '#'])
                .next()
                .unwrap_or_default()
                .trim();
            if valid_objectid(candidate) {
                return Some(candidate.to_owned());
            }
        }
    }
    None
}
pub fn submit_url(action_url: &str) -> String {
    let mut url = if action_url.trim().is_empty() {
        WORK_SUBMIT.url.to_owned()
    } else {
        absolute(action_url)
    };
    append_query(&mut url, SUBMIT_QUERY);
    bump_version(url)
}
fn append_query(url: &mut String, query: &str) {
    url.push(if url.contains('?') { '&' } else { '?' });
    url.push_str(query);
}
pub fn captcha_url(endpoint_url: &str, stamp_ms: u128) -> String {
    format!("{endpoint_url}?{stamp_ms}")
}
fn epoch_ms() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_millis())
        .unwrap_or_default()
}
fn js_truthy(value: Option<&serde_json::Value>) -> bool {
    match value {
        None | Some(serde_json::Value::Null) => false,
        Some(serde_json::Value::Bool(flag)) => *flag,
        Some(serde_json::Value::Number(number)) => number.as_f64().is_some_and(|n| n != 0.0),
        Some(serde_json::Value::String(text)) => !text.is_empty(),
        Some(serde_json::Value::Array(_) | serde_json::Value::Object(_)) => true,
    }
}
fn absolute(action_url: &str) -> String {
    if action_url.starts_with("http") {
        action_url.to_owned()
    } else if action_url.starts_with("//") {
        format!("https:{action_url}")
    } else if action_url.starts_with('/') {
        format!("{DOWORK_HOST}{action_url}")
    } else {
        format!("{DOWORK_HOST}/{action_url}")
    }
}
/// （`xuexitong_submit/submit.py:30-33`），两者不一致，服务端是否接受 N>1 未验证。
fn bump_version(url: String) -> String {
    match version_slot(&url) {
        Some((prefix, current, rest)) => format!("{prefix}{}{rest}", current.saturating_add(1)),
        None => format!("{url}&version=1"),
    }
}
fn version_slot(url: &str) -> Option<(&str, u32, &str)> {
    const MARKER: &str = "&version=";
    let start = url.find(MARKER)?;
    let digits_start = start + MARKER.len();
    let digits: String = url[digits_start..]
        .chars()
        .take_while(char::is_ascii_digit)
        .collect();
    let current = digits.parse::<u32>().ok()?;
    Some((
        &url[..digits_start],
        current,
        &url[digits_start + digits.len()..],
    ))
}
fn validation_status(body: &str) -> Result<ValidationStatus, ProtoError> {
    let Ok(value) = serde_json::from_str::<serde_json::Value>(body) else {
        if is_login_page(body) {
            return Err(ProtoError::Auth);
        }
        if is_antispider(None, body) {
            fail! { ProtoError::Captcha {endpoint: WORK_VALIDATE.id.to_owned(),} };
        }
        tracing::debug!(body = %head(body, 120), "/work/validate 返回非 JSON，按跳过处理");
        return Ok(ValidationStatus::Skipped);
    };
    let status = match value.get("status") {
        Some(serde_json::Value::Number(number)) => number.as_i64(),
        Some(serde_json::Value::String(text)) => text.parse::<i64>().ok(),
        _ => None,
    };
    Ok(match status {
        Some(3) => ValidationStatus::Ok,
        Some(2) => ValidationStatus::NeedCaptcha,
        Some(1) => ValidationStatus::AccountAbnormal,
        Some(0) => ValidationStatus::Warning,
        _ => ValidationStatus::Skipped,
    })
}
fn submit_outcome(body: &str) -> Result<SubmitOutcome, ProtoError> {
    let Ok(value) = serde_json::from_str::<serde_json::Value>(body) else {
        return Ok(SubmitOutcome::Uncertain {
            reason: format!("提交响应不是 JSON：{}", head(body, 120)),
        });
    };
    let accepted = match value.get("status") {
        Some(serde_json::Value::Bool(flag)) => *flag,
        Some(serde_json::Value::Number(number)) => number.as_i64() == Some(1),
        _ => {
            return Ok(SubmitOutcome::Uncertain {
                reason: format!("提交响应没有可判读的 status：{}", head(body, 120)),
            });
        }
    };
    if !accepted {
        let msg = value
            .get("msg")
            .or_else(|| value.get("message"))
            .and_then(serde_json::Value::as_str)
            .unwrap_or("提交被拒绝，响应没有 msg");
        return Ok(SubmitOutcome::Rejected {
            msg: msg.to_owned(),
        });
    }
    if value.get("stuStatus").and_then(serde_json::Value::as_i64) == Some(5) {
        // 回跳分支真站无样本（未验证）；有地址就带出去，没有地址仍按成功处理。
        if let Some(back_url) = value
            .get("backUrl")
            .and_then(serde_json::Value::as_str)
            .filter(|url| !url.is_empty())
        {
            return Ok(SubmitOutcome::BackToTask {
                back_url: back_url.to_owned(),
            });
        }
    }
    Ok(SubmitOutcome::Accepted)
}
/// 表单里必须有这个字段，否则拼不出参数。字段名字与端点 id 一起进错误消息。
fn required(form: &SubmitForm, name: &str, endpoint: &'static str) -> Result<String, ProtoError> {
    form.field(name)
        .map(str::to_owned)
        .ok_or_else(|| ProtoError::drift(endpoint, format!("提交表单缺少 {name} 字段")))
}
