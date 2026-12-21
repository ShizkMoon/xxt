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

use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use super::{head, params, Session};
use crate::proto::endpoints::{
    Endpoint, WORK_PROMPT, WORK_SUBMIT, WORK_VALIDATE, WORK_VERIFY_CODE,
};
use crate::proto::error::ProtoError;
use crate::proto::model::{
    PromptPage, SubmitForm, SubmitOutcome, ValidationStatus, VerifyCodeOutcome,
};
use crate::proto::parse;
use crate::proto::transport::{
    classify, is_antispider_response, BinaryRequest, BinaryResponse, Method, Request, Response,
    Transport, Verdict,
};

/// 页面 `version()` 里固定追加的查询参数（`biz-final-quiz.html:2276-2282`）：
/// `clientType()` 是 `pc`、`getformType()` 是 `post`、`saveStatus` 硬编码 1。
/// 本串不带前导分隔符：action 自带 `?` 时页面直接接 `&`，而退回注册表地址时
/// 还没有 `?`，分隔符由 [`append_query`] 决定。
const SUBMIT_QUERY: &str = "ua=pc&formType=post&saveStatus=1";

/// 提交 action 是页内相对地址（`/mooc-ans/work/addStudentWorkNewWeb?...`），
/// 补主机时用作答页的 host。
const DOWORK_HOST: &str = "https://mooc1.chaoxing.com";

/// 回跳页最多跟 3 次 3xx，与 `probe` 同口径：实测一跳就到。
const PROMPT_REDIRECTS_MAX: usize = 3;

impl<T: Transport> Session<T> {
    /// `GET /work/validate`。四种 `status` 的语义见 `ValidationStatus`。
    ///
    /// 拿不到可判读的响应（非 JSON、没有 `status`、传输失败）返回 `Skipped`：探测失败
    /// 不等于校验不通过，把「跳过」和「账号异常」分开是这张票的目的之一。`Auth` 与
    /// `Captcha` 照样往上抛：cookie 死了或者账号被拦下来的话，跳过校验只会让提交
    /// 在下一步白白撞墙。
    pub async fn validate(&mut self, form: &SubmitForm) -> Result<ValidationStatus, ProtoError> {
        // 页面 `submitValidate()` 直接把 `$("#courseId").val()` 等三个值交给 `$.ajax`
        // （`biz-final-quiz.html:1939-1948`）。控件不存在时取到 `undefined`，jQuery 不会
        // 把它拼进查询串；所以缺字段就省略这个参数，只有字段在而值为空时才发空串。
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
        Ok(validation_status(&response.body))
    }

    /// `POST addStudentWorkNewWeb`。写请求只发一次（D6）：`send_once` 不重试、不套策略，
    /// 结果按响应分成 `SubmitOutcome` 四态。
    ///
    /// 调用方负责在发请求前把 `SubmitForm` 填完整：`answer{qid}` 的值、
    /// `workTimesEnc`（走过验证码的话）、`pyFlag` 与 `answerwqbid`（解析时已填）。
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
            // 页面提交时带 Referer 与 Origin，但作答页地址不在表单里；服务端是否校验
            // 这一点未验证，不编造一个地址。
            referer: None,
            cookies: Vec::new(),
        };
        let response = match self.send_once(request).await {
            Ok(response) => response,
            Err(err @ ProtoError::Captcha { .. })
            | Err(err @ ProtoError::Risk { .. })
            | Err(err @ ProtoError::Auth) => {
                // 挑战、风控退避与未登录都在业务写入之前被拦下：交给上层按各状态机处理，
                // 不用 Uncertain 抹掉可判读的原因。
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
            return Err(ProtoError::Captcha {
                endpoint: WORK_SUBMIT.id.to_owned(),
            });
        }
        // 端点名用注册表 id：提交的 URL 虽由页面 action 拼出，退避与限速仍按注册表
        // 里的那一条认（`class_of` 只认注册表 id）。
        match classify(
            WORK_SUBMIT.id,
            Method::Post,
            0,
            Some(response.status),
            response.location.as_deref(),
            &response.body,
        ) {
            // 302 到登录页 = 确定没写进去，不是「不确定」。
            Verdict::LoginPage => return Err(ProtoError::Auth),
            // POST 不是幂等请求，`classify` 不会给写请求判 Captcha；这一臂只为穷尽。
            Verdict::Captcha { .. } => {
                return Err(ProtoError::Captcha {
                    endpoint: WORK_SUBMIT.id.to_owned(),
                })
            }
            Verdict::Ok => {}
            // 写请求的 5xx、429 与 9010 都落在这里：结果不确定，不重放。后三臂 POST 到
            // 不了：`classify` 不给非幂等请求判 `Fatal`/`Retry`，`Risk` 由闸门产出。
            Verdict::Uncertain | Verdict::Fatal | Verdict::Retry { .. } | Verdict::Risk { .. } => {
                return Ok(SubmitOutcome::Uncertain {
                    reason: format!("提交返回 HTTP {}", response.status),
                })
            }
        }
        submit_outcome(&response.body)
    }

    /// `GET /mooc-ans/mooc2/work/prompt`：交卷后的回跳页（`biz-final-quiz.html:2335-2343`）。
    ///
    /// 真页样本为零（未验证），所以只回最终地址与 `<title>`，不解析页面上的按钮与链接。
    pub async fn prompt(&mut self, form: &SubmitForm) -> Result<PromptPage, ProtoError> {
        let course_id = required(form, "courseId", WORK_PROMPT.id)?;
        let class_id = required(form, "classId", WORK_PROMPT.id)?;
        let cpi = required(form, "cpi", WORK_PROMPT.id)?;
        let work_id = required(form, "workRelationId", WORK_PROMPT.id)?;
        let answer_id = required(form, "workAnswerId", WORK_PROMPT.id)?;
        let enc = form.page_enc.clone();
        if enc.is_empty() {
            return Err(ProtoError::drift(
                WORK_PROMPT.id,
                "作答页没有 #enc hidden，回跳页拼不出参数",
            ));
        }
        let mut response = self
            .call(
                &WORK_PROMPT,
                params(&[
                    ("courseId", &course_id),
                    ("classId", &class_id),
                    ("cpi", &cpi),
                    ("workId", &work_id),
                    ("answerId", &answer_id),
                    ("enc", &enc),
                ]),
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
            // 与 `probe` 同口径：明文那跳提回 https，不真的走明文。
            let next = location.replacen("http://", "https://", 1);
            url = next.clone();
            response = self.call_url(Method::Get, next, Vec::new(), None).await?;
        }
        let doc = parse::parse_html(&response.body, WORK_PROMPT.id)?;
        let title = parse::first_text(doc.root_element(), "title").filter(|t| !t.is_empty());
        Ok(PromptPage { url, title })
    }

    /// `GET /work/verify/code`。参数见 `biz-final-quiz.html:227-238`：`inputCode` 是人看的
    /// 那四个字符，其余五个从表单来。验证通过时服务端回 `enc`，页面把它写进
    /// `workTimesEnc` 再提交（`:248-250`）。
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
                params(&[
                    ("courseId", &course_id),
                    ("classId", &class_id),
                    ("cpi", &cpi),
                    ("workId", &work_id),
                    ("answerId", &answer_id),
                    ("inputCode", input),
                ]),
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
        // 页面判的是 `if (!data.status)`（`biz-final-quiz.html:240`），也就是 JS 真假值。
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

    /// 验证码图片（`biz-final-quiz.html:212-213`）。图片是二进制，正文按 `String` 读会被
    /// 洗成 U+FFFD，所以走 `Transport::fetch_binary`；落盘路径由调用方给，proto 不落盘。
    ///
    /// 地址取传入端点的 `url`，再拼当前毫秒时间戳：页面的 `workVerifyCode()` 每次都
    /// `_HOST_CP2_ + "/verifyCode/stuWork?" + new Date().getTime()`（`:212-213`），
    /// 不给浏览器留缓存旧图的余地。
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

    /// 通用返爬图形验证码图片：`GET <host>/processVerifyPng.ac?t=<epoch_ms>`。
    /// 用当前 profile 的同一 cookie jar，带合法 Referer；不跟随重定向（只读原始状态）。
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
    /// 与 Location/正文判定接受、拒绝或登录失效，其余状态一律视为异常。
    pub async fn antispider_verify(
        &mut self,
        endpoint: &crate::proto::endpoints::AntispiderVerifyEndpoint,
        input: &str,
    ) -> Result<Response, ProtoError> {
        let (query, form) = match endpoint.method {
            Method::Get => (params(&[("ucode", input), ("app", "0")]), Vec::new()),
            Method::Post => (Vec::new(), params(&[("app", "0"), ("ucode", input)])),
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

/// 提交地址 = 页面 action（补 host）+ `version()` 追加的查询串 + `version` 递增。
///
/// 顺序照 `biz-final-quiz.html:2276-2289`：先 `ua`/`formType`/`saveStatus`，再动 `version`。
/// 优先用解析出的 action：它带着这份作业自己的 `_classId`、`courseid`、`token` 与
/// `totalQuestionNum`（`:692`），注册表里的地址补不出来。action 为空时退回
/// [`WORK_SUBMIT`] 的地址：同一主机同一路径，缺的只是每份作业不同的查询参数。
pub fn submit_url(action_url: &str) -> String {
    let mut url = if action_url.trim().is_empty() {
        WORK_SUBMIT.url.to_owned()
    } else {
        absolute(action_url)
    };
    append_query(&mut url, SUBMIT_QUERY);
    bump_version(url)
}

/// 往地址后接一段查询串：地址里已有 `?` 就用 `&`，没有就用 `?`。
fn append_query(url: &mut String, query: &str) {
    url.push(if url.contains('?') { '&' } else { '?' });
    url.push_str(query);
}

/// 验证码图片地址：端点地址 + `?<毫秒时间戳>`，与页面 `workVerifyCode()` 同形
/// （`biz-final-quiz.html:212-213`：查询串只有 epoch 毫秒，没有键名）。
pub fn captcha_url(endpoint_url: &str, stamp_ms: u128) -> String {
    format!("{endpoint_url}?{stamp_ms}")
}

/// 缓存破除用的毫秒时间戳。时钟早于 epoch 时给 0：地址仍带查询串，不会退回原始地址。
fn epoch_ms() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_millis())
        .unwrap_or_default()
}

/// 页面 `if (!data.status)` 的真假值（`biz-final-quiz.html:240`）。JSON 到 JS 是逐值
/// 对应，所以 `false`、`0`、`""`、`null` 为假，其余为真；`"0"`、`"false"` 这类非空
/// 字符串在 JS 里是真，照抄不另立字符串白名单。
fn js_truthy(value: Option<&serde_json::Value>) -> bool {
    match value {
        None | Some(serde_json::Value::Null) => false,
        Some(serde_json::Value::Bool(flag)) => *flag,
        Some(serde_json::Value::Number(number)) => number.as_f64().is_some_and(|n| n != 0.0),
        Some(serde_json::Value::String(text)) => !text.is_empty(),
        Some(serde_json::Value::Array(_) | serde_json::Value::Object(_)) => true,
    }
}

/// 页内相对 action 补成绝对地址。`dowork` 的 action 现在是 `/mooc-ans/...` 形态。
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

/// 页面 `version()`：地址里已有 `&version=N` 就换成 N+1，没有就追加 1
/// （`biz-final-quiz.html:2283-2289`）。递增是页面自己的行为；参考实现恒发 1
/// （`xuexitong_submit/submit.py:30-33`），两者不一致，服务端是否接受 N>1 未验证。
fn bump_version(url: String) -> String {
    match version_slot(&url) {
        Some((prefix, current, rest)) => format!("{prefix}{}{rest}", current.saturating_add(1)),
        None => format!("{url}&version=1"),
    }
}

/// 把地址切成「`&version=` 之前」「版本号」「版本号之后」。页面的正则
/// `/&version=(\d+)/` 只认数字，所以 `&version=abc` 也按「没有」处理。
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

/// `/work/validate` 的正文 → 四态。非 JSON、没有 `status`、`status` 不是数字都是
/// `Skipped`：探测不到就说探测不到。
fn validation_status(body: &str) -> ValidationStatus {
    let Ok(value) = serde_json::from_str::<serde_json::Value>(body) else {
        tracing::debug!(body = %head(body, 120), "/work/validate 返回非 JSON，按跳过处理");
        return ValidationStatus::Skipped;
    };
    let status = match value.get("status") {
        Some(serde_json::Value::Number(number)) => number.as_i64(),
        Some(serde_json::Value::String(text)) => text.parse::<i64>().ok(),
        _ => None,
    };
    match status {
        Some(3) => ValidationStatus::Ok,
        Some(2) => ValidationStatus::NeedCaptcha,
        Some(1) => ValidationStatus::AccountAbnormal,
        Some(0) => ValidationStatus::Warning,
        _ => ValidationStatus::Skipped,
    }
}

/// 提交正文 → 四态（`biz-final-quiz.html:2291-2329`）。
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
            })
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
