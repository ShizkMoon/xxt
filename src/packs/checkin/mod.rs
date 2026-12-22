//! `checkin.*` 三条命令：实时列表、两类允许的服务端签到、当前 profile 位置读写。
//!
//! 服务端只处理平台确认无需拍照的点击签到与已保存位置的定位签到；其余类型一律
//! 返回 `PhoneOnly`。输出与错误不回显平台原文、坐标、地址、uid、fid 或 cookie。

use std::sync::Arc;

use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::json;
use xxt_core::contract::v2::manifest::{Effect, Scope};
use xxt_core::contract::v2::{
    CheckinActivity as CheckinActivityView, CheckinAnswer, CheckinAnswerStatus,
    CheckinAnswerVersion, CheckinKind as ContractCheckinKind, CheckinList, CheckinListVersion,
    CheckinLocation, CheckinLocationVersion, ReadOutput,
};

use crate::kernel::command::{BoxFuture, Command, CommandMeta, TypedCommand};
use crate::kernel::dispatcher::Context;
use crate::kernel::error::{ErrorCode, KernelError, NextStep};
use crate::kernel::registry::Registry;
use crate::proto::model::checkin::{CheckinKind, PreSignState, SignInfoState, SignOutcome};

#[derive(Debug, Clone, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CheckinListArgs {
    pub course_id: String,
    pub class_id: String,
}

#[derive(Debug, Clone, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CheckinAnswerArgs {
    pub course_id: String,
    pub class_id: String,
    pub active_id: String,
}

#[derive(Debug, Clone, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CheckinLocationArgs {
    #[serde(default)]
    pub latitude: Option<f64>,
    #[serde(default)]
    pub longitude: Option<f64>,
    #[serde(default)]
    pub address: Option<String>,
}

pub fn commands() -> Vec<Box<dyn Command>> {
    vec![
        Box::new(TypedCommand::new(
            CommandMeta {
                id: "checkin.list",
                cli: &["checkin", "list"],
                summary: "列出课程当前进行中的签到活动（xxt.checkin-list/v1，实时拉取不缓存）",
                scope: Scope::Read,
                requires_profile: true,
                effect: Effect::Read,
                idempotent: true,
                durable: false,
                pauses: &[],
            },
            list_handler,
        )),
        Box::new(TypedCommand::new(
            CommandMeta {
                id: "checkin.answer",
                cli: &["checkin", "answer"],
                summary: "提交无需拍照的点击签到或已保存位置的定位签到（xxt.checkin-answer/v1）",
                scope: Scope::Act,
                requires_profile: true,
                effect: Effect::Write,
                idempotent: false,
                durable: false,
                pauses: &[],
            },
            answer_handler,
        )),
        Box::new(TypedCommand::new(
            CommandMeta {
                id: "checkin.location",
                cli: &["checkin", "location"],
                summary: "读取或保存当前 profile 的签到位置（xxt.checkin-location/v1）",
                scope: Scope::Act,
                requires_profile: true,
                effect: Effect::Write,
                idempotent: true,
                durable: false,
                pauses: &[],
            },
            location_handler,
        )),
    ]
}

fn valid_id(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 128
        && value
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '_' | '-' | '.'))
}

fn check_id(field: &str, value: &str) -> Result<(), KernelError> {
    if valid_id(value) {
        Ok(())
    } else {
        Err(KernelError::invalid_args(format!("{field} 格式不合法")))
    }
}

fn phone_only_error(kind: CheckinKind) -> KernelError {
    KernelError::new(ErrorCode::PhoneOnly, "该签到仅能在手机端完成")
        .with_details(json!({
            "reason": "checkin_phone_only",
            "kind": kind.as_str(),
        }))
        .with_next(NextStep::Fix {
            hint: "请在手机端学习通完成该签到".to_string(),
        })
}

fn location_required_error() -> KernelError {
    KernelError::new(
        ErrorCode::LocationRequired,
        "当前 profile 尚未保存签到位置",
    )
    .with_details(json!({ "reason": "location_required" }))
    .with_next(NextStep::Fix {
        hint: "运行 xxt checkin location --latitude <lat> --longitude <lon> --address <addr> 保存位置"
            .to_string(),
    })
}

fn not_found_error() -> KernelError {
    KernelError::new(ErrorCode::NotFound, "签到活动不存在或已结束")
        .with_details(json!({ "reason": "checkin_not_found" }))
}

fn conflict_error(reason: &str, message: &str) -> KernelError {
    KernelError::new(ErrorCode::Conflict, message).with_details(json!({ "reason": reason }))
}

fn pre_sign_error(state: PreSignState) -> KernelError {
    match state {
        PreSignState::Expired => conflict_error("checkin_expired", "签到已截止"),
        PreSignState::NoPermission => KernelError::new(ErrorCode::Forbidden, "无权限签到这个活动")
            .with_details(json!({ "reason": "checkin_no_permission" })),
        PreSignState::ValidationFailed => {
            KernelError::new(ErrorCode::ValidationFailed, "签到资格校验失败")
                .with_details(json!({ "reason": "checkin_precheck_failed" }))
        }
        PreSignState::Ready | PreSignState::AlreadySigned => {
            KernelError::internal("签到预检状态分类异常")
        }
    }
}

fn contract_kind(kind: CheckinKind) -> ContractCheckinKind {
    match kind {
        CheckinKind::Click => ContractCheckinKind::Click,
        CheckinKind::Location => ContractCheckinKind::Location,
        CheckinKind::QrCode => ContractCheckinKind::QrCode,
        CheckinKind::Gesture => ContractCheckinKind::Gesture,
        CheckinKind::Password => ContractCheckinKind::Password,
        CheckinKind::Unknown => ContractCheckinKind::Unknown,
    }
}

fn location_output(location: crate::kernel::store::StoredCheckinLocation) -> CheckinLocation {
    CheckinLocation {
        schema_version: CheckinLocationVersion,
        latitude: location.latitude,
        longitude: location.longitude,
        address: location.address,
        updated_at: location.updated_at,
    }
}

fn list_handler<'a>(
    ctx: &'a mut Context,
    _registry: &'a Registry,
    args: CheckinListArgs,
) -> BoxFuture<'a, Result<ReadOutput<CheckinList>, KernelError>> {
    Box::pin(async move {
        let mut retry_allowed = true;
        loop {
            let result = list_async(ctx, args.clone()).await;
            match crate::kernel::read_challenge::finish_read(
                ctx,
                "checkin.list",
                result,
                retry_allowed,
            )
            .await?
            {
                crate::kernel::read_challenge::ReadFinish::Output(output) => return Ok(output),
                crate::kernel::read_challenge::ReadFinish::Retry => retry_allowed = false,
            }
        }
    })
}

async fn list_async(ctx: &mut Context, args: CheckinListArgs) -> Result<CheckinList, KernelError> {
    check_id("course_id", &args.course_id)?;
    check_id("class_id", &args.class_id)?;
    let profile_id = ctx
        .profile_id()
        .ok_or_else(|| KernelError::profile_required("checkin.list"))?;
    let now_ms = ctx
        .now()
        .checked_mul(1000)
        .ok_or_else(|| KernelError::internal("系统时间超出支持范围"))?;
    let services = ctx.require_services()?;
    let items = services
        .platform
        .checkin_activities(
            &mut ctx.store,
            profile_id,
            &args.course_id,
            &args.class_id,
            now_ms,
        )
        .await?;
    Ok(CheckinList {
        schema_version: CheckinListVersion,
        course_id: args.course_id,
        class_id: args.class_id,
        items: items
            .into_iter()
            .map(|item| CheckinActivityView {
                active_id: item.active_id,
                kind: contract_kind(item.kind),
                name: item.name,
                start_time: item.start_time,
                end_time: item.end_time,
            })
            .collect(),
    })
}

fn answer_handler<'a>(
    ctx: &'a mut Context,
    _registry: &'a Registry,
    args: CheckinAnswerArgs,
) -> BoxFuture<'a, Result<CheckinAnswer, KernelError>> {
    Box::pin(async move {
        check_id("course_id", &args.course_id)?;
        check_id("class_id", &args.class_id)?;
        check_id("active_id", &args.active_id)?;
        let profile_id = ctx
            .profile_id()
            .ok_or_else(|| KernelError::profile_required("checkin.answer"))?;
        let now_ms = ctx
            .now()
            .checked_mul(1000)
            .ok_or_else(|| KernelError::internal("系统时间超出支持范围"))?;
        let services = ctx.require_services()?;
        let activities = services
            .platform
            .checkin_activities(
                &mut ctx.store,
                profile_id,
                &args.course_id,
                &args.class_id,
                now_ms,
            )
            .await?;
        let activity = activities
            .into_iter()
            .find(|item| item.active_id == args.active_id)
            .ok_or_else(not_found_error)?;
        let kind = activity.kind;
        if matches!(
            kind,
            CheckinKind::QrCode
                | CheckinKind::Gesture
                | CheckinKind::Password
                | CheckinKind::Unknown
        ) {
            return Err(phone_only_error(kind));
        }
        if kind == CheckinKind::Location && ctx.store.checkin_location(profile_id)?.is_none() {
            return Err(location_required_error());
        }
        let pre_sign = services
            .platform
            .checkin_pre_sign(
                &mut ctx.store,
                profile_id,
                &args.course_id,
                &args.class_id,
                &args.active_id,
                kind,
            )
            .await?;
        match pre_sign {
            PreSignState::AlreadySigned => {
                return Ok(CheckinAnswer {
                    schema_version: CheckinAnswerVersion,
                    active_id: args.active_id,
                    kind: contract_kind(kind),
                    status: CheckinAnswerStatus::AlreadySigned,
                });
            }
            PreSignState::Ready => {}
            other => return Err(pre_sign_error(other)),
        }
        let outcome = match kind {
            CheckinKind::Click => {
                match services
                    .platform
                    .checkin_sign_info(&mut ctx.store, profile_id, &args.active_id)
                    .await?
                {
                    SignInfoState::DirectClick => {
                        services
                            .platform
                            .checkin_submit_click(
                                &mut ctx.store,
                                profile_id,
                                &args.course_id,
                                &args.class_id,
                                &args.active_id,
                            )
                            .await?
                    }
                    SignInfoState::PhoneOnly => return Err(phone_only_error(kind)),
                }
            }
            CheckinKind::Location => {
                let location = ctx
                    .store
                    .checkin_location(profile_id)?
                    .ok_or_else(location_required_error)?;
                services
                    .platform
                    .checkin_submit_location(
                        &mut ctx.store,
                        profile_id,
                        &args.course_id,
                        &args.class_id,
                        &args.active_id,
                        Arc::new(location),
                    )
                    .await?
            }
            _ => return Err(phone_only_error(kind)),
        };
        answer_from_outcome(args.active_id, kind, outcome)
    })
}

fn answer_from_outcome(
    active_id: String,
    kind: CheckinKind,
    outcome: SignOutcome,
) -> Result<CheckinAnswer, KernelError> {
    let status = match outcome {
        SignOutcome::Signed => CheckinAnswerStatus::Signed,
        SignOutcome::AlreadySigned => CheckinAnswerStatus::AlreadySigned,
        SignOutcome::Expired => return Err(conflict_error("checkin_expired", "签到已截止")),
        SignOutcome::PhoneOnly => return Err(phone_only_error(kind)),
        SignOutcome::LocationRejected => {
            return Err(KernelError::new(
                ErrorCode::ValidationFailed,
                "定位签到未通过平台位置校验",
            )
            .with_details(json!({ "reason": "checkin_location_rejected" })));
        }
        SignOutcome::Rejected => {
            return Err(conflict_error("checkin_rejected", "平台拒绝本次签到"));
        }
    };
    Ok(CheckinAnswer {
        schema_version: CheckinAnswerVersion,
        active_id,
        kind: contract_kind(kind),
        status,
    })
}

fn validate_location_args(
    args: &CheckinLocationArgs,
) -> Result<Option<(f64, f64, String)>, KernelError> {
    match (&args.latitude, &args.longitude, &args.address) {
        (None, None, None) => Ok(None),
        (Some(latitude), Some(longitude), Some(address)) => {
            if !latitude.is_finite() || !(-90.0..=90.0).contains(latitude) {
                return Err(KernelError::invalid_args("latitude 必须在 -90 到 90 之间"));
            }
            if !longitude.is_finite() || !(-180.0..=180.0).contains(longitude) {
                return Err(KernelError::invalid_args(
                    "longitude 必须在 -180 到 180 之间",
                ));
            }
            let trimmed = address.trim();
            if trimmed.is_empty() {
                return Err(KernelError::invalid_args("address 不能为空"));
            }
            if trimmed.chars().count() > 200 {
                return Err(KernelError::invalid_args("address 长度不能超过 200 个字符"));
            }
            if trimmed.chars().any(char::is_control) {
                return Err(KernelError::invalid_args("address 不能包含控制字符"));
            }
            Ok(Some((*latitude, *longitude, trimmed.to_string())))
        }
        _ => Err(KernelError::invalid_args(
            "签到位置需要同时提供 latitude、longitude 和 address",
        )),
    }
}

fn location_handler<'a>(
    ctx: &'a mut Context,
    _registry: &'a Registry,
    args: CheckinLocationArgs,
) -> BoxFuture<'a, Result<CheckinLocation, KernelError>> {
    Box::pin(async move {
        let profile_id = ctx
            .profile_id()
            .ok_or_else(|| KernelError::profile_required("checkin.location"))?;
        let profile_exists = ctx.store.profile(profile_id)?.is_some();
        if !profile_exists {
            return Err(KernelError::new(
                ErrorCode::NotFound,
                format!("找不到 profile：{profile_id}"),
            ));
        }
        if let Some((latitude, longitude, address)) = validate_location_args(&args)? {
            let now = ctx.now();
            let stored = ctx
                .store
                .upsert_checkin_location(profile_id, latitude, longitude, &address, now)?;
            return Ok(location_output(stored));
        }
        let stored = ctx
            .store
            .checkin_location(profile_id)?
            .ok_or_else(location_required_error)?;
        Ok(location_output(stored))
    })
}
