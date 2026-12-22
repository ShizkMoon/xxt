//! 签到响应解析与严格分类。未知形态一律失败关闭，不猜、不把平台原文带出。

use serde_json::Value;

use super::json;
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

fn is_signin_type(value: Option<&Value>) -> Result<bool, ProtoError> {
    match value {
        None | Some(Value::Null) => Ok(false),
        Some(Value::Number(number)) => Ok(number.as_i64() == Some(2)),
        Some(Value::String(text)) => {
            let text = text.trim();
            Ok(text == "2" || text == "sign")
        }
        _ => Err(drift("activelist", "activeType 类型不明")),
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
    let code = match value {
        Some(Value::String(text)) => Some(text.trim().to_owned()),
        Some(Value::Number(number)) => number.as_i64().map(|number| number.to_string()),
        _ => None,
    };
    match code.as_deref() {
        Some("0") => CheckinKind::Click,
        Some("2") => CheckinKind::QrCode,
        Some("3") => CheckinKind::Gesture,
        Some("4") => CheckinKind::Location,
        Some("5") => CheckinKind::Password,
        _ => CheckinKind::Unknown,
    }
}

fn display_name(item: &serde_json::Map<String, Value>) -> String {
    ["nameOne", "nameFour", "name"]
        .iter()
        .find_map(|key| json::trimmed_string(item.get(*key)))
        .unwrap_or_default()
}

pub fn parse_activelist(body: &str) -> Result<Vec<CheckinActivity>, ProtoError> {
    const ENDPOINT: &str = "v2/apis/active/student/activelist";
    let root = json::parse(body, ENDPOINT, "响应不是 JSON")?;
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
        let status = json::i64(Some(status)).ok_or_else(|| drift(ENDPOINT, "status 类型不明"))?;
        if status != 1 {
            continue;
        }
        activities.push(CheckinActivity {
            active_id: activity_id(item, ENDPOINT)?,
            kind: kind_from_other_id(item.get("otherId")),
            name: display_name(item),
            start_time: json::i64(item.get("startTime")),
            end_time: json::i64(item.get("endTime")),
        });
    }
    Ok(activities)
}

pub fn parse_sign_info(body: &str) -> SignInfoState {
    let Ok(root) = serde_json::from_str::<Value>(body) else {
        return SignInfoState::PhoneOnly;
    };
    let Some(data) = root.get("data").and_then(Value::as_object) else {
        return SignInfoState::PhoneOnly;
    };
    if data.get("ifphoto").and_then(Value::as_i64) != Some(0) {
        return SignInfoState::PhoneOnly;
    }
    if ["ifNeedVCode", "openCheckFaceFlag", "ifopenAddress"]
        .iter()
        .any(|key| {
            data.get(*key)
                .is_some_and(|value| value.as_i64() != Some(0))
        })
    {
        return SignInfoState::PhoneOnly;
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

fn json_status_in_object(fragment: &str) -> Result<Option<i64>, ProtoError> {
    let bytes = fragment.as_bytes();
    let Some(position) = fragment.find("\"status\"") else {
        return Ok(None);
    };
    let mut index = skip_spaces(bytes, position + "\"status\"".len());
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

pub fn classify_sign_response(
    endpoint: &'static str,
    body: &str,
) -> Result<SignOutcome, ProtoError> {
    let trimmed = body.trim();
    const EXACT: &[(&str, SignOutcome)] = &[
        ("签到环境异常，请重新进入签到页", SignOutcome::Rejected),
        ("success2", SignOutcome::Expired),
        ("fail-need-qrcode", SignOutcome::PhoneOnly),
        ("签到失败，请重新扫描。", SignOutcome::PhoneOnly),
        ("您已签到过了", SignOutcome::AlreadySigned),
        ("validate", SignOutcome::PhoneOnly),
        ("下次早点哦", SignOutcome::Expired),
    ];
    if let Some((_, outcome)) = EXACT.iter().find(|(text, _)| trimmed == *text) {
        return Ok(*outcome);
    }
    const PREFIX: &[(&str, SignOutcome)] = &[
        ("[face]", SignOutcome::PhoneOnly),
        ("checkFace_", SignOutcome::PhoneOnly),
        ("errorLocation", SignOutcome::LocationRejected),
    ];
    if let Some((_, outcome)) = PREFIX
        .iter()
        .find(|(prefix, _)| trimmed.starts_with(*prefix))
    {
        return Ok(*outcome);
    }
    if trimmed.contains("同一设备不允许重复签到") {
        return Ok(SignOutcome::Rejected);
    }
    if trimmed.starts_with("validate_") || trimmed.starts_with("faceFail_") {
        return Ok(SignOutcome::PhoneOnly);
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

    fn drift<T>(value: Result<T, ProtoError>) -> bool {
        matches!(value, Err(ProtoError::ParseDrift { .. }))
    }

    fn pre(
        kind: CheckinKind,
        endpoint: &'static str,
        body: &str,
    ) -> Result<PreSignState, ProtoError> {
        classify_pre_sign(kind, endpoint, 200, body)
    }

    #[test]
    fn activelist_requires_result_one_and_active_list() {
        assert!(drift(parse_activelist(
            r#"{"result":0,"data":{"activeList":[]}}"#
        )));
        assert!(drift(parse_activelist(r#"{"result":1}"#)));
    }

    #[test]
    fn sign_response_whitelist_is_exact() {
        let sign = |body| classify_sign_response("pptSign/stuSignajax", body);
        assert!(matches!(sign(" success! "), Ok(SignOutcome::Signed)));
        assert!(matches!(sign("success2"), Ok(SignOutcome::Expired)));
        assert!(drift(sign("success because yes")));
    }

    #[test]
    fn presign_statuses_are_strictly_classified() {
        use CheckinKind::{Click, Location};
        assert!(matches!(
            pre(
                Click,
                "newsign/preSign",
                r#"{"primaryAttend":{"status":1}}"#
            ),
            Ok(PreSignState::AlreadySigned)
        ));
        assert!(matches!(
            pre(Location, "newsign/preSign", "<div>恭喜你已完成签到</div>"),
            Ok(PreSignState::Ready)
        ));
        assert!(drift(pre(Click, "newsign/preSign", "nonsense")));
        assert!(drift(pre(Location, "newsign/preSign", "未知位置提示")));
        assert!(matches!(
            pre(Location, "sign/preStuSign", "位置"),
            Ok(PreSignState::Ready)
        ));
        let info = |body| parse_sign_info(body);
        assert!(matches!(
            info(r#"{"data":{"ifphoto":0,"openCheckFaceFlag":"1"}}"#),
            SignInfoState::PhoneOnly
        ));
        assert!(matches!(
            info(r#"{"data":{"ifphoto":0}}"#),
            SignInfoState::DirectClick
        ));
    }
}
