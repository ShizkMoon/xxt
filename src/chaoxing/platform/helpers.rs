//! 反爬校验辅助、Cookie 编解码与错误映射。

use super::*;

pub(super) fn antispider_status_error(
    endpoint: &endpoints::AntispiderVerifyEndpoint,
    status: u16,
) -> KernelError {
    err_fix(
        ErrorCode::Captcha,
        format!("平台安全校验响应状态 {status} 不是 302/202，不视为通过"),
        "稍后重试；若持续异常请更新 xxt 以适配平台安全校验协议",
    )
    .with_details(ojson! ( "antispider": true, "endpoint": endpoint.id, "status": status, ))
}
pub(super) fn is_antispider_verify_request(request: &VerifyRequest) -> bool {
    request
        .context
        .as_deref()
        .and_then(|bytes| serde_json::from_slice::<Value>(bytes).ok())
        .is_some_and(|value| value.get("verifier").and_then(Value::as_str) == Some("antispider"))
}
pub(super) const PNG_SIGNATURE: [u8; 8] = [0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A];
pub(super) fn read_antispider_png(path: &Path, reported_bytes: u64) -> Result<Vec<u8>, String> {
    if reported_bytes > endpoints::ANTISPIDER_IMAGE_MAX_BYTES {
        fail! { format! ("图片超过 {} 字节上限（{} 字节）", endpoints::ANTISPIDER_IMAGE_MAX_BYTES, reported_bytes), };
    }
    let file = std::fs::File::open(path).map_err(|err| format!("读取暂存文件失败：{err}"))?;
    let limit = endpoints::ANTISPIDER_IMAGE_MAX_BYTES.saturating_add(1);
    let mut bytes = Vec::new();
    file.take(limit)
        .read_to_end(&mut bytes)
        .map_err(|err| format!("读取图片字节失败：{err}"))?;
    if bytes.is_empty() {
        return Err("图片为空".to_string());
    }
    if bytes.len() as u64 > endpoints::ANTISPIDER_IMAGE_MAX_BYTES {
        return Err(format!(
            "图片超过 {} 字节上限",
            endpoints::ANTISPIDER_IMAGE_MAX_BYTES
        ));
    }
    if !bytes.starts_with(&PNG_SIGNATURE) {
        return Err("响应不是 PNG 图片".to_string());
    }
    Ok(bytes)
}
pub(super) fn work_verify_form(
    context: Option<&Value>,
) -> Result<crate::proto::model::SubmitForm, KernelError> {
    let missing = |message: String| {
        err_fix(
            ErrorCode::ValidationFailed,
            message,
            "重新获取挑战后再提交答案",
        )
    };
    let context = context
        .and_then(Value::as_object)
        .ok_or_else(|| missing("图形验证码 challenge 缺少 context 字段".to_string()))?;
    let mut fields = Vec::with_capacity(5);
    for name in [
        "courseId",
        "classId",
        "cpi",
        "workRelationId",
        "workAnswerId",
    ] {
        let value = match context.get(name) {
            Some(Value::String(raw)) if !raw.trim().is_empty() => raw.clone(),
            Some(Value::Number(number)) => number.to_string(),
            _ => {
                return Err(missing(format!("图形验证码 challenge 缺少 context.{name}")));
            }
        };
        fields.push(crate::proto::model::FormField {
            name: name.to_string(),
            value,
        });
    }
    Ok(crate::proto::model::SubmitForm {
        action_url: String::new(),
        fields,
        work_times_enc: String::new(),
        page_enc: String::new(),
        slots: Vec::new(),
    })
}
pub fn encode_cookies(
    secrets: &Secrets,
    phone: &str,
    jar: &CookieJar,
) -> Result<Vec<u8>, KernelError> {
    let plaintext = serde_json::to_vec(&jar.to_map())
        .map_err(|err| KernelError::internal(format!("cookie jar 序列化失败：{err}")))?;
    let aad = cookie_aad(phone);
    secrets
        .encrypt(&plaintext, aad.as_bytes())
        .map_err(|err| KernelError::internal(format!("cookie 加密失败：{err}")))
}
pub fn decode_cookies(
    secrets: &Secrets,
    phone: &str,
    blob: &[u8],
) -> Result<CookieJar, KernelError> {
    if blob.is_empty() {
        return Ok(CookieJar::default());
    }
    let aad = cookie_aad(phone);
    let plaintext = secrets.decrypt(blob, aad.as_bytes()).map_err(|err| {
        fix(
            KernelError::internal(format!(
                "profile cookie 解密失败（主密钥不匹配或密文损坏）：{err}"
            )),
            "恢复原主密钥，或删除该 profile 后用该手机号重新登录",
        )
    })?;
    let map: BTreeMap<String, String> = serde_json::from_slice(&plaintext)
        .map_err(|_| KernelError::internal("profile cookie 解密后不是有效的 JSON 映射"))?;
    Ok(CookieJar::from_map(map))
}
pub(super) fn cookie_aad(phone: &str) -> String {
    format!("{COOKIE_AAD_PREFIX}{phone}")
}
/// 手机号脱敏：保留前 3 后 4，短号全部遮住。
pub fn mask_phone(phone: &str) -> String {
    let chars: Vec<char> = phone.chars().collect();
    if chars.len() <= 4 {
        return "****".to_string();
    }
    let head: String = chars[..3.min(chars.len())].iter().collect();
    let tail: String = chars[chars.len() - 4..].iter().collect();
    format!("{head}****{tail}")
}
pub(super) fn sanitize_text(text: &str, phone: Option<&str>, password: Option<&str>) -> String {
    let mut out = text.to_string();
    if let Some(password) = password {
        if !password.is_empty() {
            out = out.replace(password, "***");
        }
    }
    if let Some(phone) = phone {
        if !phone.is_empty() {
            let masked = mask_phone(phone);
            out = out.replace(phone, &masked);
        }
    }
    out
}
pub fn not_logged_in(action: &str) -> KernelError {
    err_fix(
        ErrorCode::Auth,
        format!("{action}失败：尚未登录"),
        "先运行 xxt login 登录该 profile",
    )
    .with_details(json!({ "logged_in": false }))
}
pub fn proto_error_to_kernel(
    err: ProtoError,
    action: &str,
    phone: Option<&str>,
    password: Option<&str>,
) -> KernelError {
    let sanitize = |text: &str| sanitize_text(text, phone, password);
    match err {
        ProtoError::Transport(message) => KernelError::new(
            ErrorCode::Transport,
            sanitize(&format!("{action}失败：{message}")),
        ),
        ProtoError::Auth => err_fix(
            ErrorCode::Auth,
            format!("{action}失败：登录态已失效"),
            "重新运行 xxt login 更新会话",
        )
        .with_details(json!({ "session_expired": true })),
        ProtoError::LoginRejected(message) => err_fix(
            ErrorCode::Auth,
            sanitize(&format! ( "登录失败：{message}（若平台要求二次校验或图形验证码，该登录协议尚未取证，xxt 暂时无法自动处理）" )),
            "核对手机号与密码；二次校验 / 验证码登录暂标记为未验证",
        )
        .with_details(json!({ "login_second_factor": "unverified" })),
        ProtoError::Captcha { endpoint } => err_fix(
            ErrorCode::Captcha,
            format!("{action}触发平台安全校验：{endpoint}"),
            "登录 / 验证码校验协议尚未取证，稍后重试或在浏览器完成验证",
        )
        .with_details(ojson! ( "endpoint": endpoint, "protocol": "unverified", )),
        ProtoError::Risk { endpoint, until } => KernelError::new(
            ErrorCode::RiskControl,
            format!("{action}触发平台限流或风控：{endpoint}"),
        )
        .with_details(ojson! ( "endpoint": endpoint, "until": until, )),
        ProtoError::ParseDrift { endpoint, .. } => err_fix(
            ErrorCode::ParseDrift,
            format!("{action}失败：平台响应结构变化（{endpoint}）"),
            "稍后重试；若持续出现请更新 xxt 以适配平台页面",
        )
        .with_details(json!({ "endpoint": endpoint })),
        ProtoError::UncertainWrite(message) => KernelError::new(
            ErrorCode::WriteUnknown,
            sanitize(&format!("{action}结果不确定：{message}")),
        ),
        ProtoError::Unconfirmed => {
            KernelError::new(ErrorCode::WriteUnknown, format!("{action}未获平台确认"))
        }
    }
}
