//! 任务点卡发现、观测摘要与挑战分类辅助。

use super::*;

pub(super) async fn discover(
    ctx: &mut Context,
    platform: &Platform,
    profile_id: i64,
    lease: &LeaseHeartbeat,
    state: &mut StudyState,
) -> Result<(), KernelError> {
    let course = state.course_model();
    lease.heartbeat()?;
    let entries = await_with_lease(
        lease,
        platform.chapter_entries(&mut ctx.store, profile_id, &course),
    )
    .await??;
    lease.heartbeat()?;
    if entries.is_empty() {
        return Err(KernelError::new(
            ErrorCode::ParseDrift,
            "课程目录里没读到章节 knowledgeid",
        ));
    }
    let mut points: Vec<TaskPoint> = Vec::new();
    for entry in &entries {
        // 真实章节页完成标记与 knowledgeid 的对应关系未在真账号完整验证；
        // 仅跳过无任何未完成标记的明确 Completed 章节，其余一律全量扫任务卡。
        if entry.completion == crate::proto::model::ChapterCompletion::Completed {
            continue;
        }
        let cards = platform
            .knowledge_cards_with_pages(
                &mut ctx.store,
                profile_id,
                &course,
                &entry.knowledge_id,
                lease.callback(),
            )
            .await?;
        for (index, (card, page)) in cards.iter().enumerate() {
            if let Some(point) =
                TaskPoint::from_card_at_page(&entry.knowledge_id, index, card, Some(*page))
            {
                points.push(point);
            }
        }
    }
    if points.is_empty() {
        return Err(KernelError::new(
            ErrorCode::Conflict,
            "任务卡里没有任何任务点",
        ));
    }
    state.task_points = points;
    state.current = 0;
    Ok(())
}

/// 任务卡是否对应当前任务点：双方都有 jobid 时只认 jobid 相等；双方都无 jobid 时才退回
/// objectId 相等；只有一方有 jobid 视为不可判定，不匹配（避免同素材不同作业误取 jtoken/判通过）。
pub(crate) fn card_matches(card: &CardAttachment, point: &TaskPoint) -> bool {
    match (point.jobid.as_deref(), card.jobid.as_deref()) {
        (Some(point_job), Some(card_job)) => point_job == card_job,
        (None, None) => match (point.object_id.as_deref(), card.object_id.as_deref()) {
            (Some(point_object), Some(card_object)) => point_object == card_object,
            _ => false,
        },
        _ => false,
    }
}

/// 定位任务点的卡片：有来源页号时先只请求目标页；目标页空/占位/未命中才退化整章扫描兜底。
/// 认证/验证码/限流/传输/解析错误直接传播，绝不当成未命中而继续回退。
pub(crate) async fn cards_for_task_point(
    ctx: &mut Context,
    platform: &Platform,
    profile_id: i64,
    course: &Course,
    point: &TaskPoint,
    lease: &LeaseHeartbeat,
) -> Result<Vec<CardAttachment>, KernelError> {
    if let Some(page) = point
        .card_page
        .filter(|page| *page <= endpoints::KNOWLEDGE_CARDS_MAX_NUM)
    {
        let cards = platform
            .knowledge_cards_page_with_heartbeat(
                &mut ctx.store,
                profile_id,
                course,
                &point.knowledge_id,
                page,
                lease.callback(),
            )
            .await?;
        if cards.iter().any(|card| card_matches(card, point)) {
            return Ok(cards);
        }
    }
    platform
        .knowledge_cards_with_heartbeat(
            &mut ctx.store,
            profile_id,
            course,
            &point.knowledge_id,
            lease.callback(),
        )
        .await
}

/// 媒体观测摘要：只用 dtoken/时长/状态/本地发送的 playTime，checkpoint 不存原始 dtoken。
/// `local_playing_secs` 是本地 checkpoint 记录的播放秒数（即上报时发送的值）；
/// `MediaStatus` 响应不包含 playTime 字段，这里不猜测协议增补解析。
pub(super) fn media_observation_digest(
    dtoken: &str,
    duration_secs: u32,
    status: &str,
    local_playing_secs: u32,
) -> String {
    crate::kernel::runs::sha256_hex(
        format!("{dtoken}|{duration_secs}|{status}|{local_playing_secs}").as_bytes(),
    )
}

/// 上报响应的登录态失效判定：401、登录页正文或跳转登录域名。
pub(super) fn is_media_auth_failure(response: &Response) -> bool {
    if response.status == 401 {
        return true;
    }
    if is_login_location(response.location.as_deref()) {
        return true;
    }
    (response.status == 200 || response.status == 403) && is_login_page(&response.body)
}

/// 明确的风控拒绝：既有 9010 形态，或 HTTP 403 且正文/跳转带验证码/antispider 标记。
/// 普通 403（无任何标记）不在此列。
pub(super) fn is_captcha_rejection(response: &Response) -> bool {
    if is_antispider_response(response) {
        return true;
    }
    if response.status != 403 {
        return false;
    }
    if response
        .location
        .as_deref()
        .is_some_and(|location| location.to_ascii_lowercase().contains("antispider"))
    {
        return true;
    }
    let body = response.body.to_ascii_lowercase();
    body.contains("验证码") || body.contains("antispider")
}

/// 文档/阅读完成的只读观测摘要：只含可回查的卡片/任务点字段，不含 URL 或答案。
pub(super) fn job_observation_digest(point: &TaskPoint) -> String {
    sha256_hex(
        format!(
            "job|{}|{}|{}|{}|{}|{}|{}",
            point.kind.as_str(),
            point.knowledge_id,
            point.jobid.as_deref().unwrap_or(""),
            point.object_id.as_deref().unwrap_or(""),
            point.jtoken.as_deref().unwrap_or(""),
            point.other_info.as_deref().unwrap_or(""),
            point.status == TaskStatus::Passed,
        )
        .as_bytes(),
    )
}

/// 把匹配卡片的可回查字段同步到任务点；空值不覆盖既有值。
pub(super) fn sync_job_point_from_card(point: &mut TaskPoint, card: &CardAttachment) {
    let sync = |slot: &mut Option<String>, value: &Option<String>| {
        if let Some(value) = value.as_deref().map(str::trim).filter(|v| !v.is_empty()) {
            *slot = Some(value.to_owned());
        }
    };
    sync(&mut point.jobid, &card.jobid);
    sync(&mut point.object_id, &card.object_id);
    sync(&mut point.other_info, &card.other_info);
    sync(&mut point.jtoken, &card.jtoken);
}
