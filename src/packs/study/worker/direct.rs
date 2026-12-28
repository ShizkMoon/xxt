//! 直接素材地址校验、下载与验证码恢复。

use super::*;

pub(super) fn direct_asset_url_error() -> KernelError {
    KernelError::new(
        ErrorCode::ValidationFailed,
        "直链素材地址不是可信 https 平台域，拒绝下载",
    )
}

/// 直链素材只允许 https 与平台可信域；不把原始 URL/query 写入错误或 checkpoint。
pub(super) fn validate_direct_asset_url(raw: &str) -> Result<String, KernelError> {
    const TRUSTED_DOMAINS: [&str; 2] = ["chaoxing.com", "chaoxingcdn.com"];
    let trimmed = raw.trim();
    let candidate = if trimmed.starts_with("//") {
        format!("https:{trimmed}")
    } else {
        trimmed.to_owned()
    };
    let parsed = url::Url::parse(&candidate).map_err(|_| direct_asset_url_error())?;
    let trusted = parsed
        .host_str()
        .map(str::to_ascii_lowercase)
        .is_some_and(|host| {
            TRUSTED_DOMAINS
                .iter()
                .any(|domain| host == *domain || host.ends_with(&format!(".{domain}")))
        });
    if parsed.scheme() != "https"
        || !parsed.username().is_empty()
        || parsed.password().is_some()
        || parsed.port().is_some_and(|port| port != 443)
        || !trusted
        || parsed.cannot_be_a_base()
    {
        return Err(direct_asset_url_error());
    }
    Ok(candidate)
}

pub(super) fn direct_asset_mime_matches(role: AssetRole, mime: &str) -> bool {
    match role {
        AssetRole::StemImage | AssetRole::OptionImage => {
            matches!(
                mime,
                "image/png" | "image/jpeg" | "image/gif" | "image/webp"
            )
        }
        AssetRole::Audio => mime.starts_with("audio/"),
        AssetRole::Attachment => {
            matches!(
                mime,
                "application/pdf" | "application/zip" | "application/octet-stream"
            )
        }
        _ => false,
    }
}

/// 准备 quiz 时把页面直链素材下载入 CAS：限时、限大小、按角色校验 MIME，checkpoint 只记摘要。
pub(super) async fn fetch_direct_quiz_asset(
    ctx: &mut Context,
    platform: &Platform,
    profile_id: i64,
    lease: &LeaseHeartbeat,
    raw_url: &str,
    role: AssetRole,
) -> Result<(String, u64, String), KernelError> {
    let url = validate_direct_asset_url(raw_url)?;
    ctx.temp
        .staging_scope_dir(profile_id)
        .map_err(tx::temp_error)?;
    let name = format!("quiz-direct-{}.part", crate::kernel::random_hex(12));
    let path = ctx
        .temp
        .staging_path(profile_id, &name)
        .map_err(tx::temp_error)?;
    let _cleanup = StagingCleanup(path.clone());
    let fetched = await_with_lease(
        lease,
        tokio::time::timeout(
            DIRECT_ASSET_TIMEOUT,
            platform.fetch_asset_media(
                &mut ctx.store,
                profile_id,
                crate::proto::model::AssetSource::DirectUrl { url },
                &path,
            ),
        ),
    )
    .await?;
    let media = match fetched {
        Err(_) => {
            return Err(KernelError::new(
                ErrorCode::Transport,
                "直链素材下载超时，未物化",
            ));
        }
        Ok(Err(MediaFetchError::Item(message))) => {
            return Err(KernelError::new(
                ErrorCode::Transport,
                format!("直链素材下载失败：{message}"),
            ));
        }
        Ok(Err(MediaFetchError::Fatal(err))) => return Err(err),
        Ok(Ok(media)) => media,
    };
    let size = std::fs::metadata(&path)
        .map(|meta| meta.len())
        .map_err(|_| KernelError::internal("直链素材暂存文件不可读"))?;
    if size == 0 || size != media.bytes {
        return Err(KernelError::new(
            ErrorCode::Transport,
            "直链素材下载不完整，未物化",
        ));
    }
    if size > MAX_BLOB_BYTES {
        return Err(KernelError::new(
            ErrorCode::BlobTooLarge,
            format!("直链素材超过单文件上限（{MAX_BLOB_BYTES} 字节），未物化"),
        ));
    }
    lease.heartbeat()?;
    let file =
        std::fs::File::open(&path).map_err(|_| KernelError::internal("直链素材暂存文件不可读"))?;
    let stored = Cas::new(ctx.temp.clone()).put_reader(Some(profile_id), file, None)?;
    if !direct_asset_mime_matches(role, &stored.blob.mime) {
        return Err(KernelError::new(
            ErrorCode::ValidationFailed,
            format!(
                "直链素材类型 {} 不符合题目素材角色，拒绝物化",
                stored.blob.mime
            ),
        ));
    }
    lease.heartbeat()?;
    Ok((stored.blob.sha256, stored.blob.bytes, stored.blob.mime))
}

pub(super) enum CaptchaRecovery {
    Solved,
    Waiting(JobStatus),
}

/// 9010/标记 403 的统一严格恢复：记观测摘要、取图建/复用 challenge（失败不进空 waiting），
/// 配置了自动 solver 时尝试作答；成功只返回可重试标记，由上层重新只读观测后再决定是否新请求。
pub(super) async fn recover_from_captcha(
    ctx: &mut Context,
    run: &RunHandle<'_>,
    state: &mut StudyState,
    index: usize,
    observation: String,
    options: &StudyOptions,
) -> Result<CaptchaRecovery, KernelError> {
    let &RunHandle {
        platform: _,
        profile_id,
        run_id,
        owner,
        lease: _,
    } = run;
    let point = &mut state.task_points[index];
    if point.recoveries >= MAX_TASK_RECOVERIES {
        return Err(KernelError::new(
            ErrorCode::Conflict,
            format!(
                "任务点 {} 平台安全校验恢复次数已达上限（{}），停止重试",
                point.key, MAX_TASK_RECOVERIES
            ),
        ));
    }
    point.recoveries = point.recoveries.saturating_add(1);
    point.rejected_observation = Some(observation);
    let task_key = point.key.clone();
    let status = pause_captcha(ctx, run, state, &task_key).await?;
    if options.auto_solve
        && status.state == xxt_core::contract::v2::RunState::Waiting
        && status.waiting_reason == Some(PauseKind::Captcha)
        && solver_can_auto_solve(ctx)?
    {
        match auto_solve_bound(ctx, profile_id, run_id, owner, options).await? {
            AutoSolveOutcome::Solved => Ok(CaptchaRecovery::Solved),
            AutoSolveOutcome::Waiting(status) => Ok(CaptchaRecovery::Waiting(status)),
            AutoSolveOutcome::Exhausted => Err(KernelError::new(
                ErrorCode::Conflict,
                format!("任务点 {task_key} 自动验证码尝试次数耗尽，不冒充通过"),
            )),
        }
    } else {
        Ok(CaptchaRecovery::Waiting(status))
    }
}
