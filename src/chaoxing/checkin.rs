//! 签到平台调用：活动列表、预签到、签到信息与定位提交。

use std::sync::Arc;

use base64::Engine as _;
use serde_json::json;
use sha2::{Digest, Sha256};

use crate::kernel::error::{ErrorCode, KernelError, NextStep};
use crate::kernel::store::{Store, StoredCheckinLocation};
use crate::proto::endpoints;
use crate::proto::error::ProtoError;
use crate::proto::model::checkin::{
    CheckinActivity, CheckinKind, PreSignState, SignInfoState, SignOutcome,
};
use crate::proto::parse::checkin::{
    classify_pre_sign, classify_sign_response, parse_activelist, parse_sign_info,
};
use crate::proto::transport::{Method, Request, Response, is_antispider_response, is_login_page};

use super::platform::Platform;
use super::require_profile;

const ACTION_LIST: &str = "读取签到活动";
const ACTION_PRE_SIGN: &str = "读取签到预检";
const ACTION_SIGN_INFO: &str = "读取签到信息";
const ACTION_SUBMIT_CLICK: &str = "提交点击签到";
const ACTION_SUBMIT_LOCATION: &str = "提交定位签到";

fn auth_failure(action: &str) -> KernelError {
    KernelError::new(ErrorCode::Auth, format!("{action}失败：登录态已失效"))
        .with_next(NextStep::Fix {
            hint: "重新运行 xxt login 更新会话".to_string(),
        })
        .with_details(json!({ "session_expired": true }))
}

fn captcha_failure(action: &str, endpoint: &str) -> KernelError {
    KernelError::new(
        ErrorCode::Captcha,
        format!("{action}触发平台安全校验：{endpoint}"),
    )
    .with_details(json!({ "endpoint": endpoint }))
    .with_next(NextStep::Fix {
        hint: "稍后重试或在手机端完成验证".to_string(),
    })
}

fn risk_failure(action: &str, endpoint: &str, until: Option<i64>) -> KernelError {
    KernelError::new(
        ErrorCode::RiskControl,
        format!("{action}触发平台限流或风控：{endpoint}"),
    )
    .with_details(json!({ "endpoint": endpoint, "until": until }))
}

fn parse_failure(action: &str, endpoint: &str) -> KernelError {
    KernelError::new(
        ErrorCode::ParseDrift,
        format!("{action}失败：平台响应结构变化（{endpoint}）"),
    )
    .with_details(json!({ "endpoint": endpoint }))
    .with_next(NextStep::Fix {
        hint: "稍后重试；若持续出现请更新 xxt 以适配平台响应".to_string(),
    })
}

fn read_failure(err: ProtoError, action: &str) -> KernelError {
    match err {
        ProtoError::Transport(_) => KernelError::new(
            ErrorCode::Transport,
            format!("{action}失败：网络请求失败或超时"),
        ),
        ProtoError::Auth | ProtoError::LoginRejected(_) => auth_failure(action),
        ProtoError::Captcha { endpoint } => captcha_failure(action, &endpoint),
        ProtoError::Risk { endpoint, until } => risk_failure(action, &endpoint, until),
        ProtoError::ParseDrift { endpoint, .. } => parse_failure(action, endpoint),
        ProtoError::UncertainWrite(_) | ProtoError::Unconfirmed => {
            KernelError::new(ErrorCode::WriteUnknown, format!("{action}结果不确定"))
        }
    }
}

fn write_failure(err: ProtoError, action: &str) -> KernelError {
    match err {
        ProtoError::Auth | ProtoError::LoginRejected(_) => auth_failure(action),
        ProtoError::Risk { endpoint, until } => risk_failure(action, &endpoint, until),
        ProtoError::Captcha { endpoint } => captcha_failure(action, &endpoint),
        ProtoError::Transport(_)
        | ProtoError::ParseDrift { .. }
        | ProtoError::UncertainWrite(_)
        | ProtoError::Unconfirmed => KernelError::new(
            ErrorCode::WriteUnknown,
            format!("{action}结果不确定：未获得平台明确确认"),
        )
        .with_details(json!({ "reason": "write_unknown" })),
    }
}

fn status_failure(status: u16, action: &str) -> KernelError {
    if status == 401 || status == 403 {
        auth_failure(action)
    } else {
        KernelError::new(
            ErrorCode::Transport,
            format!("{action}失败：平台返回 HTTP {status}"),
        )
    }
}

fn round6(value: f64) -> f64 {
    (value * 1_000_000.0).round() / 1_000_000.0
}

fn device_code(uid: &str, fid: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(b"xxt-checkin-device-v1\0");
    hasher.update(uid.as_bytes());
    hasher.update(b"\0");
    hasher.update(fid.as_bytes());
    let digest = hasher.finalize();
    let encoded = base64::engine::general_purpose::STANDARD.encode(digest);
    format!("{encoded}{encoded}")
}

fn presign_query(uid: &str, active_id: &str, course_id: &str, class_id: &str) -> String {
    let mut serializer = url::form_urlencoded::Serializer::new(String::new());
    let params = pairs! {
        "general" => "1", "sys" => "1", "ls" => "1", "appType" => "15", "tid" => "",
        "ut" => "s", "uid" => uid, "activePrimaryId" => active_id, "activeId" => active_id,
        "courseId" => course_id, "classId" => class_id,
    };
    for (key, value) in params {
        serializer.append_pair(&key, &value);
    }
    serializer.finish()
}

fn write_unknown_failure(action: &str, http_status: u16) -> KernelError {
    KernelError::new(
        ErrorCode::WriteUnknown,
        format!("{action}结果不确定：未获得平台明确确认"),
    )
    .with_details(json!({
        "reason": "write_unknown",
        "http_status": http_status,
    }))
}

fn submit_response(response: Response, action: &str) -> Result<SignOutcome, KernelError> {
    if response.status == 200 && !is_antispider_response(&response) {
        return classify_sign_response(endpoints::CHECKIN_SUBMIT.id, &response.body).map_err(
            |err| match err {
                ProtoError::Auth | ProtoError::LoginRejected(_) => read_failure(err, action),
                ProtoError::ParseDrift { .. }
                | ProtoError::Transport(_)
                | ProtoError::Captcha { .. }
                | ProtoError::Risk { .. }
                | ProtoError::UncertainWrite(_)
                | ProtoError::Unconfirmed => write_unknown_failure(action, response.status),
            },
        );
    }
    Err(write_unknown_failure(action, response.status))
}

/// 定位签到的目标与当前位置。
pub struct LocationSubmission<'a> {
    pub course_id: &'a str,
    pub class_id: &'a str,
    pub active_id: &'a str,
    pub location: Arc<StoredCheckinLocation>,
}

impl Platform {
    pub async fn checkin_activities(
        &self,
        store: &mut Store,
        profile_id: i64,
        course_id: &str,
        class_id: &str,
        now_ms: i64,
    ) -> Result<Vec<CheckinActivity>, KernelError> {
        let fid = require_profile(store, profile_id)?.fid;
        let course_id = course_id.to_owned();
        let class_id = class_id.to_owned();
        self.with_session(store, profile_id, ACTION_LIST, move |session, _phone| {
            Box::pin(async move {
                let params = pairs! {
                    "fid" => fid, "courseId" => course_id, "classId" => class_id,
                    "showNotStartedActive" => "0", "_" => now_ms,
                };
                let response = session
                    .call(&endpoints::CHECKIN_ACTIVELIST, params)
                    .await
                    .map_err(|err| read_failure(err, ACTION_LIST))?;
                if response.status != 200 {
                    return Err(status_failure(response.status, ACTION_LIST));
                }
                parse_activelist(&response.body).map_err(|err| read_failure(err, ACTION_LIST))
            })
        })
        .await
    }

    pub async fn checkin_pre_sign(
        &self,
        store: &mut Store,
        profile_id: i64,
        course_id: &str,
        class_id: &str,
        active_id: &str,
        kind: CheckinKind,
    ) -> Result<PreSignState, KernelError> {
        let uid = require_profile(store, profile_id)?.uid;
        let course_id = course_id.to_owned();
        let class_id = class_id.to_owned();
        let active_id = active_id.to_owned();
        self.with_session(
            store,
            profile_id,
            ACTION_PRE_SIGN,
            move |session, _phone| {
                Box::pin(async move {
                    let new_params = pairs! {
                        "general" => "1", "sys" => "1", "ls" => "1", "appType" => "15", "tid" => "",
                        "ut" => "s", "uid" => uid, "activePrimaryId" => active_id, "activeId" => active_id,
                        "courseId" => course_id, "classId" => class_id,
                    };
                    let response = session
                        .call(&endpoints::CHECKIN_PRE_SIGN, new_params)
                        .await
                        .map_err(|err| read_failure(err, ACTION_PRE_SIGN))?;
                    let (endpoint, response) = if response.status == 404 || response.status == 405 {
                        let old_params = pairs! {
                            "activeId" => active_id, "code" => "", "uid" => uid, "courseId" => course_id,
                            "classId" => class_id, "general" => "0", "chatId" => "0", "appType" => "0",
                            "tid" => "null", "atype" => "null", "sys" => "0",
                        };
                        let fallback = session
                            .call(&endpoints::CHECKIN_PRE_SIGN_OLD, old_params)
                            .await
                            .map_err(|err| read_failure(err, ACTION_PRE_SIGN))?;
                        (endpoints::CHECKIN_PRE_SIGN_OLD.id, fallback)
                    } else {
                        (endpoints::CHECKIN_PRE_SIGN.id, response)
                    };
                    classify_pre_sign(kind, endpoint, response.status, &response.body).map_err(
                        |err| match err {
                            ProtoError::Auth => auth_failure(ACTION_PRE_SIGN),
                            other => read_failure(other, ACTION_PRE_SIGN),
                        },
                    )
                })
            },
        )
        .await
    }

    pub async fn checkin_sign_info(
        &self,
        store: &mut Store,
        profile_id: i64,
        active_id: &str,
    ) -> Result<SignInfoState, KernelError> {
        let active_id = active_id.to_owned();
        self.with_session(
            store,
            profile_id,
            ACTION_SIGN_INFO,
            move |session, _phone| {
                Box::pin(async move {
                    let request = Request {
                        method: Method::Get,
                        url: endpoints::CHECKIN_SIGN_INFO.url.to_owned(),
                        query: pairs! { "activeId" => active_id },
                        form: Vec::new(),
                        referer: None,
                        cookies: Vec::new(),
                    };
                    let response = match session.send_once(request).await {
                        Ok(response) => response,
                        Err(ProtoError::Auth | ProtoError::LoginRejected(_)) => {
                            return Err(auth_failure(ACTION_SIGN_INFO));
                        }
                        Err(_) => return Ok(SignInfoState::PhoneOnly),
                    };
                    let login_redirect = response.location.as_deref().is_some_and(|location| {
                        let location = location.to_ascii_lowercase();
                        ["passport2.chaoxing.com", "/login", "passport.chaoxing.com"]
                            .iter()
                            .any(|marker| location.contains(marker))
                    });
                    if response.status == 401
                        || response.status == 403
                        || (response.status != 200 && login_redirect)
                        || (response.status == 200 && is_login_page(&response.body))
                    {
                        return Err(auth_failure(ACTION_SIGN_INFO));
                    }
                    match response.status {
                        200 => Ok(parse_sign_info(&response.body)),
                        _ => Ok(SignInfoState::PhoneOnly),
                    }
                })
            },
        )
        .await
    }

    pub async fn checkin_submit_click(
        &self,
        store: &mut Store,
        profile_id: i64,
        course_id: &str,
        class_id: &str,
        active_id: &str,
    ) -> Result<SignOutcome, KernelError> {
        let profile = require_profile(store, profile_id)?;
        let (uid, fid, name) = (profile.uid, profile.fid, profile.name);
        let course_id = course_id.to_owned();
        let class_id = class_id.to_owned();
        let active_id = active_id.to_owned();
        self.with_session(
            store,
            profile_id,
            ACTION_SUBMIT_CLICK,
            move |session, _phone| {
                Box::pin(async move {
                    let referer = format!(
                        "{}?{}",
                        endpoints::CHECKIN_PRE_SIGN.url,
                        presign_query(&uid, &active_id, &course_id, &class_id)
                    );
                    let form = pairs! {
                        "activeId" => active_id, "courseId" => course_id, "uid" => uid,
                        "clientip" => "", "useragent" => "", "latitude" => "-1", "longitude" => "-1",
                        "appType" => "15", "fid" => fid, "name" => name, "validate" => "",
                        "deviceCode" => device_code(&uid, &fid),
                    };
                    let request = form_request!(endpoints::CHECKIN_SUBMIT.url, form, Some(referer));
                    let response = session
                        .send_once(request)
                        .await
                        .map_err(|err| write_failure(err, ACTION_SUBMIT_CLICK))?;
                    submit_response(response, ACTION_SUBMIT_CLICK)
                })
            },
        )
        .await
    }

    pub async fn checkin_submit_location(
        &self,
        store: &mut Store,
        profile_id: i64,
        target: LocationSubmission<'_>,
    ) -> Result<SignOutcome, KernelError> {
        let LocationSubmission {
            course_id,
            class_id,
            active_id,
            location,
        } = target;
        let profile = require_profile(store, profile_id)?;
        let (uid, fid, name) = (profile.uid, profile.fid, profile.name);
        let course_id = course_id.to_owned();
        let class_id = class_id.to_owned();
        let active_id = active_id.to_owned();
        self.with_session(
            store,
            profile_id,
            ACTION_SUBMIT_LOCATION,
            move |session, _phone| {
                Box::pin(async move {
                    let referer = format!(
                        "{}?{}",
                        endpoints::CHECKIN_PRE_SIGN.url,
                        presign_query(&uid, &active_id, &course_id, &class_id)
                    );
                    let latitude = round6(location.latitude);
                    let longitude = round6(location.longitude);
                    let latitude_text = format!("{latitude:.6}");
                    let longitude_text = format!("{longitude:.6}");
                    let location_result = json!({
                        "result": 1,
                        "latitude": latitude,
                        "longitude": longitude,
                        "address": location.address,
                        "mockData": { "strategy": 0, "probability": -1 }
                    })
                    .to_string();
                    let form = pairs! {
                        "name" => name, "address" => &location.address, "activeId" => active_id,
                        "courseId" => course_id, "uid" => uid, "clientip" => "",
                        "latitude" => latitude_text, "longitude" => longitude_text, "fid" => fid,
                        "appType" => "15", "ifTiJiao" => "1", "validate" => "",
                        "deviceCode" => device_code(&uid, &fid), "vpProbability" => "-1", "vpStrategy" => "",
                        "locationResult" => location_result,
                    };
                    let request = form_request!(endpoints::CHECKIN_SUBMIT.url, form, Some(referer));
                    let response = session
                        .send_once(request)
                        .await
                        .map_err(|err| write_failure(err, ACTION_SUBMIT_LOCATION))?;
                    submit_response(response, ACTION_SUBMIT_LOCATION)
                })
            },
        )
        .await
    }
}
