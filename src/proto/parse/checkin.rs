//! 签到响应解析与严格分类。未知形态一律失败关闭，不猜、不把平台原文带出。

use serde_json::Value;

use crate::proto::endpoints;
use crate::proto::error::ProtoError;
use crate::proto::model::checkin::{
    CheckinActivity, CheckinKind, PreSignState, SignInfoState, SignOutcome,
};

fn drift(endpoint: &'static str, detail: &str) -> ProtoError {
    ProtoError::drift(endpoint, detail)
}

fn result_is_one(value: Option<&Value>) -> bool {
    match value {
        Some(Value::Number(number)) => number.as_i64() == Some(1),
        Some(Value::String(text)) => text.trim() == "1",
        _ => false,
    }
}

fn scalar_i64(value: &Value) -> Option<i64> {
    match value {
        Value::Number(number) => number.as_i64(),
        Value::String(text) => text.trim().parse::<i64>().ok(),
        _ => None,
    }
}

fn is_signin_type(value: Option<&Value>) -> Result<bool, ProtoError> {
    match value {
        None => Ok(false),
        Some(Value::Number(number)) => Ok(number.as_i64() == Some(2)),
        Some(Value::String(text)) => {
            let text = text.trim();
            Ok(text == "2" || text == "sign")
        }
        Some(Value::Bool(_)) | Some(Value::Array(_)) | Some(Value::Object(_)) => {
            Err(drift("activelist", "activeType 类型不明"))
        }
        Some(Value::Null) => Ok(false),
    }
}

fn activity_id(
    item: &serde_json::Map<String, Value>,
    endpoint: &'static str,
) -> Result<String, ProtoError> {
    for key in ["activeId", "id"] {
        match item.get(key) {
            None | Some(Value::Null) => continue,
            Some(Value::String(text)) => {
                let trimmed = text.trim();
                if !trimmed.is_empty() {
                    return Ok(trimmed.to_string());
                }
            }
            Some(Value::Number(number)) => return Ok(number.to_string()),
            Some(_) => return Err(drift(endpoint, "activeId 类型不明")),
        }
    }
    Err(drift(endpoint, "缺少 activeId/id"))
}

fn kind_from_other_id(value: Option<&Value>) -> CheckinKind {
    let raw = match value {
        Some(Value::String(text)) => Some(text.trim()),
        Some(Value::Number(number)) => {
            return match number.as_i64() {
                Some(0) => CheckinKind::Click,
                Some(2) => CheckinKind::QrCode,
                Some(3) => CheckinKind::Gesture,
                Some(4) => CheckinKind::Location,
                Some(5) => CheckinKind::Password,
                _ => CheckinKind::Unknown,
            }
        }
        _ => None,
    };
    match raw {
        Some("0") => CheckinKind::Click,
        Some("2") => CheckinKind::QrCode,
        Some("3") => CheckinKind::Gesture,
        Some("4") => CheckinKind::Location,
        Some("5") => CheckinKind::Password,
        _ => CheckinKind::Unknown,
    }
}

fn display_name(item: &serde_json::Map<String, Value>) -> String {
    for key in ["nameOne", "nameFour", "name"] {
        if let Some(Value::String(text)) = item.get(key) {
            let trimmed = text.trim();
            if !trimmed.is_empty() {
                return trimmed.to_string();
            }
        }
    }
    String::new()
}

fn optional_time(item: &serde_json::Map<String, Value>, key: &str) -> Option<i64> {
    item.get(key).and_then(scalar_i64)
}

/// 解析 `v2/apis/active/student/activelist` 响应。
///
/// 只返回 `activeType` 为签到类且 `status == 1` 的活动；`activeId` 与 `id` 二选一兼容，
/// 两者都缺失或字段类型不明时报 `ParseDrift`。
pub fn parse_activelist(body: &str) -> Result<Vec<CheckinActivity>, ProtoError> {
    const ENDPOINT: &str = "v2/apis/active/student/activelist";
    let root: Value = serde_json::from_str(body).map_err(|_| drift(ENDPOINT, "响应不是 JSON"))?;
    let object = root
        .as_object()
        .ok_or_else(|| drift(ENDPOINT, "响应根不是对象"))?;
    if !result_is_one(object.get("result")) {
        return Err(drift(ENDPOINT, "result 不为 1"));
    }
    let data = object
        .get("data")
        .and_then(Value::as_object)
        .ok_or_else(|| drift(ENDPOINT, "缺少 data"))?;
    let list = data
        .get("activeList")
        .and_then(Value::as_array)
        .ok_or_else(|| drift(ENDPOINT, "缺少 data.activeList"))?;

    let mut activities = Vec::new();
    for item in list {
        let item = item
            .as_object()
            .ok_or_else(|| drift(ENDPOINT, "activeList 条目不是对象"))?;
        if !is_signin_type(item.get("activeType"))? {
            continue;
        }
        let status = item
            .get("status")
            .ok_or_else(|| drift(ENDPOINT, "签到活动缺少 status"))?;
        let status = scalar_i64(status).ok_or_else(|| drift(ENDPOINT, "status 类型不明"))?;
        if status != 1 {
            continue;
        }
        let active_id = activity_id(item, ENDPOINT)?;
        activities.push(CheckinActivity {
            active_id,
            kind: kind_from_other_id(item.get("otherId")),
            name: display_name(item),
            start_time: optional_time(item, "startTime"),
            end_time: optional_time(item, "endTime"),
        });
    }
    Ok(activities)
}

/// 解析 `getPPTActiveInfo` 响应。只有明确 `ifphoto == 0` 且无人脸/验证码/地址开关时才
/// 允许点击；任何缺失、类型不明或解析失败都返回 `PhoneOnly`。
pub fn parse_sign_info(body: &str) -> SignInfoState {
    let Ok(root) = serde_json::from_str::<Value>(body) else {
        return SignInfoState::PhoneOnly;
    };
    let Some(data) = root.get("data").and_then(Value::as_object) else {
        return SignInfoState::PhoneOnly;
    };
    let photo = data.get("ifphoto").and_then(Value::as_i64);
    if photo != Some(0) {
        return SignInfoState::PhoneOnly;
    }
    for key in ["ifNeedVCode", "openCheckFaceFlag", "ifopenAddress"] {
        if let Some(value) = data.get(key) {
            if value.as_i64() != Some(0) {
                return SignInfoState::PhoneOnly;
            }
        }
    }
    SignInfoState::DirectClick
}

fn skip_spaces(bytes: &[u8], mut index: usize) -> usize {
    while index < bytes.len() && bytes[index].is_ascii_whitespace() {
        index += 1;
    }
    index
}

fn parse_digits(bytes: &[u8], index: usize) -> Option<(i64, usize)> {
    let mut end = index;
    while end < bytes.len() && bytes[end].is_ascii_digit() {
        end += 1;
    }
    if end == index {
        return None;
    }
    let text = std::str::from_utf8(&bytes[index..end]).ok()?;
    let number = text.parse::<i64>().ok()?;
    Some((number, end))
}

/// 从 JSON 片段 `{..."status": N...}` 中取 `status`。
fn json_status_in_object(fragment: &str) -> Result<Option<i64>, ProtoError> {
    let bytes = fragment.as_bytes();
    let needle = b"\"status\"";
    let Some(position) = fragment.find("\"status\"") else {
        return Ok(None);
    };
    let mut index = skip_spaces(bytes, position + needle.len());
    if bytes.get(index) != Some(&b':') {
        return Err(drift("preSign", "status 字段格式不明"));
    }
    index = skip_spaces(bytes, index + 1);
    let (number, _) =
        parse_digits(bytes, index).ok_or_else(|| drift("preSign", "status 字段值不明"))?;
    Ok(Some(number))
}

fn find_primary_attend_status(body: &str) -> Result<Option<i64>, ProtoError> {
    let Some(position) = body.find("\"primaryAttend\"") else {
        return Ok(None);
    };
    let rest = &body[position..];
    let bytes = rest.as_bytes();
    let Some(colon) = rest.find(':') else {
        return Ok(None);
    };
    let brace = skip_spaces(bytes, colon + 1);
    if bytes.get(brace) != Some(&b'{') {
        return Ok(None);
    }
    let Some(close) = rest[brace + 1..].find('}').map(|offset| brace + 1 + offset) else {
        return Err(drift("preSign", "primaryAttend 对象未闭合"));
    };
    json_status_in_object(&rest[brace + 1..close])
}

fn find_signstatus(body: &str) -> Result<Option<i64>, ProtoError> {
    let Some(position) = body.find("signstatus") else {
        return Ok(None);
    };
    let bytes = body.as_bytes();
    let mut index = skip_spaces(bytes, position + "signstatus".len());
    match bytes.get(index) {
        Some(b'=') | Some(b':') => index += 1,
        _ => return Ok(None),
    }
    index = skip_spaces(bytes, index);
    let (number, _) =
        parse_digits(bytes, index).ok_or_else(|| drift("preSign", "signstatus 字段值不明"))?;
    Ok(Some(number))
}

fn signed_status(status: i64) -> Result<bool, ProtoError> {
    match status {
        1 | 2 | 3 | 9 => Ok(true),
        0 => Ok(false),
        _ => Err(drift("preSign", "未知签到状态")),
    }
}

fn presign_ready_marker(kind: CheckinKind, endpoint: &'static str, body: &str) -> bool {
    let old = endpoint == endpoints::CHECKIN_PRE_SIGN_OLD.id;
    match kind {
        CheckinKind::Click => {
            body.contains("请先拍照")
                || body.contains("zactives-btn")
                || (old && body.contains("立即签到"))
        }
        CheckinKind::Location => {
            body.contains("恭喜你已完成签")
                || (old && (body.contains("位置") || body.contains("立即签到")))
        }
        _ => false,
    }
}

/// 分类签到预检页响应。
///
/// 状态码由调用方先排除 404/405（用于旧接口回退）；403 视为登录失效，3xx 视为无权限。
/// 已签状态集合 `{1,2,3,9}`；其余文本必须命中已知标记否则 `ParseDrift`。
pub fn classify_pre_sign(
    kind: CheckinKind,
    endpoint: &'static str,
    status: u16,
    body: &str,
) -> Result<PreSignState, ProtoError> {
    if status == 401 || status == 403 {
        return Err(ProtoError::Auth);
    }
    if (300..400).contains(&status) {
        return Ok(PreSignState::NoPermission);
    }
    if status != 200 {
        return Err(drift(endpoint, "预定签到页状态码异常"));
    }
    if body.contains("校验失败，未查询到活动数据") {
        return Ok(PreSignState::NoPermission);
    }
    if body.contains("下次早点哦") {
        return Ok(PreSignState::Expired);
    }
    if let Some(value) = find_primary_attend_status(body)? {
        if signed_status(value)? {
            return Ok(PreSignState::AlreadySigned);
        }
    }
    if let Some(value) = find_signstatus(body)? {
        if signed_status(value)? {
            return Ok(PreSignState::AlreadySigned);
        }
    }
    if body.contains("校验失败") {
        return Ok(PreSignState::ValidationFailed);
    }
    if presign_ready_marker(kind, endpoint, body) {
        return Ok(PreSignState::Ready);
    }
    Err(drift(endpoint, "预检页无已知标记"))
}

fn normalize_sign_text(body: &str) -> String {
    body.trim()
        .trim_matches(|ch: char| {
            ch.is_whitespace() || matches!(ch, '.' | '!' | '。' | '！' | ',' | '，' | ';' | '；')
        })
        .to_ascii_lowercase()
}

/// 分类提交接口的纯文本响应。成功只认固定白名单，禁止模糊包含判断。
pub fn classify_sign_response(
    endpoint: &'static str,
    body: &str,
) -> Result<SignOutcome, ProtoError> {
    let trimmed = body.trim();
    if trimmed == "签到环境异常，请重新进入签到页" {
        return Ok(SignOutcome::Rejected);
    }
    if trimmed.starts_with("[face]") {
        return Ok(SignOutcome::PhoneOnly);
    }
    if trimmed == "success2" {
        return Ok(SignOutcome::Expired);
    }
    if trimmed == "fail-need-qrcode" || trimmed == "签到失败，请重新扫描。" {
        return Ok(SignOutcome::PhoneOnly);
    }
    if trimmed.starts_with("checkFace_") {
        return Ok(SignOutcome::PhoneOnly);
    }
    if trimmed.starts_with("errorLocation") {
        return Ok(SignOutcome::LocationRejected);
    }
    if trimmed == "您已签到过了" {
        return Ok(SignOutcome::AlreadySigned);
    }
    if trimmed.contains("同一设备不允许重复签到") {
        return Ok(SignOutcome::Rejected);
    }
    if trimmed == "validate" || trimmed.starts_with("validate_") {
        return Ok(SignOutcome::PhoneOnly);
    }
    if trimmed.starts_with("faceFail_") {
        return Ok(SignOutcome::PhoneOnly);
    }
    if trimmed == "下次早点哦" {
        return Ok(SignOutcome::Expired);
    }
    let normalized = normalize_sign_text(trimmed);
    if matches!(
        normalized.as_str(),
        "success" | "successful" | "签到成功" | "已经签到" | "您已经签到" | "已签到"
    ) {
        return Ok(SignOutcome::Signed);
    }
    Err(drift(endpoint, "提交响应文本未知"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn activelist_requires_result_one_and_active_list() {
        assert!(matches!(
            parse_activelist(r#"{"result":0,"data":{"activeList":[]}}"#),
            Err(ProtoError::ParseDrift { .. })
        ));
        assert!(matches!(
            parse_activelist(r#"{"result":1}"#),
            Err(ProtoError::ParseDrift { .. })
        ));
    }

    #[test]
    fn sign_response_whitelist_is_exact() {
        assert!(matches!(
            classify_sign_response("pptSign/stuSignajax", " success! "),
            Ok(SignOutcome::Signed)
        ));
        assert!(matches!(
            classify_sign_response("pptSign/stuSignajax", "success2"),
            Ok(SignOutcome::Expired)
        ));
        assert!(matches!(
            classify_sign_response("pptSign/stuSignajax", "success because yes"),
            Err(ProtoError::ParseDrift { .. })
        ));
    }

    #[test]
    fn presign_statuses_are_strictly_classified() {
        assert!(matches!(
            classify_pre_sign(
                CheckinKind::Click,
                "newsign/preSign",
                200,
                r#"{"primaryAttend":{"status":1}}"#
            ),
            Ok(PreSignState::AlreadySigned)
        ));
        assert!(matches!(
            classify_pre_sign(
                CheckinKind::Location,
                "newsign/preSign",
                200,
                "<div>恭喜你已完成签到</div>"
            ),
            Ok(PreSignState::Ready)
        ));
        assert!(matches!(
            classify_pre_sign(CheckinKind::Click, "newsign/preSign", 200, "nonsense"),
            Err(ProtoError::ParseDrift { .. })
        ));
        assert!(matches!(
            classify_pre_sign(
                CheckinKind::Location,
                "newsign/preSign",
                200,
                "未知位置提示"
            ),
            Err(ProtoError::ParseDrift { .. })
        ));
        assert!(matches!(
            classify_pre_sign(CheckinKind::Location, "sign/preStuSign", 200, "位置"),
            Ok(PreSignState::Ready)
        ));
        assert!(matches!(
            parse_sign_info(r#"{"data":{"ifphoto":0,"openCheckFaceFlag":"1"}}"#),
            SignInfoState::PhoneOnly
        ));
        assert!(matches!(
            parse_sign_info(r#"{"data":{"ifphoto":0}}"#),
            SignInfoState::DirectClick
        ));
    }
}
