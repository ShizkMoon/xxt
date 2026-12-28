//! 视频/音频任务点推进。

use super::*;

pub(super) async fn advance_media(
    ctx: &mut Context,
    run: &RunHandle<'_>,
    state: &mut StudyState,
    options: &StudyOptions,
) -> Result<MediaStep, KernelError> {
    let &RunHandle {
        platform,
        profile_id,
        run_id,
        owner,
        lease,
    } = run;
    let index = state.current;
    let point = state.task_points[index].clone();
    let object_id = point.object_id.clone().ok_or_else(|| {
        KernelError::new(
            ErrorCode::ValidationFailed,
            format!("任务点 {} 缺 objectId，无法上报媒体进度", point.key),
        )
    })?;
    let other_info = point.other_info.clone().ok_or_else(|| {
        KernelError::new(
            ErrorCode::ValidationFailed,
            format!("任务点 {} 缺 otherInfo，上报串构造不出来", point.key),
        )
    })?;
    let job_id = point.jobid.clone().unwrap_or_default();
    let course = state.course_model();
    let referer = knowledge_cards_url(&course, &point.knowledge_id);

    lease.heartbeat()?;
    let media = await_with_lease(
        lease,
        platform.media_status(&mut ctx.store, profile_id, &object_id, &referer),
    )
    .await??;
    if media.status != "success" {
        return Err(KernelError::new(
            ErrorCode::Conflict,
            format!(
                "媒体元数据状态不是 success（{}），任务点 {} 当前不可上报",
                media.status, point.key
            ),
        ));
    }
    let duration = if media.duration_secs > 0 {
        media.duration_secs
    } else {
        point.duration_secs
    };
    if duration == 0 {
        return Err(KernelError::new(
            ErrorCode::ValidationFailed,
            format!("任务点 {} 时长为 0，无法构造 enc", point.key),
        ));
    }
    let dtoken = media.dtoken.clone();
    let mut point = point;
    if let Some(rejected) = point.rejected_observation.as_deref() {
        // 摘要里的 playTime 取本地发送值 `playing`，不是 ananas/status 返回字段。
        let playing = point.playing_secs.min(duration);
        let observed = media_observation_digest(&dtoken, duration, &media.status, playing);
        if rejected == observed {
            if point.recoveries >= MAX_TASK_RECOVERIES {
                return Err(KernelError::new(
                    ErrorCode::Conflict,
                    format!(
                        "任务点 {} 平台安全校验后媒体状态未变化且恢复次数已达上限，不重发旧上报",
                        point.key
                    ),
                ));
            }
            point.recoveries = point.recoveries.saturating_add(1);
            state.task_points[index] = point;
            let not_before = ctx.now().saturating_add(RISK_WAIT_FALLBACK_SECS);
            let status = pause_run(ctx, run_id, owner, state, PauseKind::Rate, Some(not_before))?;
            return Ok(MediaStep::Paused(status));
        }
        point.rejected_observation = None;
    }
    loop {
        if point.reports >= options.max_reports {
            return Err(KernelError::new(
                ErrorCode::Conflict,
                format!(
                    "任务点 {} 上报 {} 次后 isPassed 仍为 false，停止且不冒充完成",
                    point.key, point.reports
                ),
            ));
        }
        lease.heartbeat()?;
        let is_video = point.kind == TaskKind::Video;
        let fast = is_video && options.mode != VideoMode::Standard;
        let instant = fast
            && options.mode == VideoMode::Instant
            && options.instant_probe
            && !point.instant_probed;
        let (playing, isdrag) = if instant {
            let delay_ms =
                random_u32_inclusive(options, INSTANT_DELAY_MIN_MS, INSTANT_DELAY_MAX_MS);
            await_with_lease(lease, options.sleeper.sleep_ms(delay_ms)).await?;
            lease.heartbeat()?;
            // 发送前先持久化 instant_probed：崩溃/恢复后不会第二次探针。
            point.instant_probed = true;
            state.task_points[index] = point.clone();
            persist_state(ctx, run_id, owner, state)?;
            (duration, INSTANT_ISDRAG)
        } else {
            if fast && options.jitter_ms > 0 {
                let jitter = random_u32_inclusive(options, 0, options.jitter_ms);
                if jitter > 0 {
                    await_with_lease(lease, options.sleeper.sleep_ms(jitter)).await?;
                    lease.heartbeat()?;
                }
            }
            (point.playing_secs.min(duration), options.isdrag)
        };
        let now = ctx.now();
        let dtype = if point.kind == TaskKind::Audio {
            options.audio_dtype.as_str()
        } else {
            "Video"
        };
        let request = MediaReportRequest {
            prefix: options.prefix,
            cpi: &course.cpi,
            dtoken: &dtoken,
            referer: &referer,
            clazz_id: &course.clazzid,
            course_id: &course.courseid,
            job_id: &job_id,
            object_id: &object_id,
            playing_secs: playing,
            duration_secs: duration,
            isdrag,
            other_info: &other_info,
            dtype,
            rt: point.rt.as_deref(),
            att_duration: point.att_duration.as_deref(),
            att_duration_enc: point.att_duration_enc.as_deref(),
            video_face_capture_enc: point.video_face_capture_enc.as_deref(),
            now_ms: u128::try_from(now.max(0)).unwrap_or(0) * 1000,
        };
        let response = await_with_lease(
            lease,
            platform.media_report(&mut ctx.store, profile_id, request),
        )
        .await??;
        if is_media_auth_failure(&response) {
            state.task_points[index] = point;
            let status = pause_run(ctx, run_id, owner, state, PauseKind::Auth, None)?;
            return Ok(MediaStep::Paused(status));
        }
        if is_captcha_rejection(&response) {
            // 9010 正文形态与带标记 403 走同一严格恢复路径：记录观测摘要，
            // resume 观察到新状态才允许新报；取图/建 challenge 失败拒绝空 waiting(captcha)。
            // 摘要用本地基线 playTime（instant 探针失败时也不把探针值写进摘要），
            // 恢复后同 dtoken/状态/基线不得重报旧 payload。
            let baseline = point.playing_secs.min(duration);
            let observation = media_observation_digest(&dtoken, duration, &media.status, baseline);
            state.task_points[index] = point.clone();
            return match recover_from_captcha(ctx, run, state, index, observation, options).await? {
                CaptchaRecovery::Solved => Ok(MediaStep::Retry),
                CaptchaRecovery::Waiting(status) => Ok(MediaStep::Paused(status)),
            };
        }
        if response.status != 200 {
            if response.status == 429 || response.status >= 500 {
                state.task_points[index] = point;
                let not_before = now.saturating_add(RISK_WAIT_FALLBACK_SECS);
                let status =
                    pause_run(ctx, run_id, owner, state, PauseKind::Rate, Some(not_before))?;
                return Ok(MediaStep::Paused(status));
            }
            return Err(KernelError::new(
                ErrorCode::Transport,
                format!("媒体上报返回 HTTP {}，未冒充成功", response.status),
            ));
        }
        let parsed = parse_report(&response.body, duration)
            .map_err(|err| proto_error_to_kernel(err, "解析媒体上报响应", None, None))?;
        let was_instant = instant;
        point.reports += 1;
        if parsed.is_passed {
            point.status = TaskStatus::Passed;
            point.playing_secs = playing
                .max(parsed.play_time.unwrap_or(playing))
                .min(duration.max(playing));
            state.task_points[index] = point;
            state.current += 1;
            persist_state(ctx, run_id, owner, state)?;
            return Ok(MediaStep::Passed);
        }
        let echoed = parsed.play_time.unwrap_or(playing);
        // instant 探针未通过时回退 fast：保留基线 playTime，不被探针的全时长污染。
        let next_play = if was_instant {
            point.playing_secs.min(duration)
        } else {
            playing.max(echoed)
        };
        point.playing_secs = next_play.min(duration);
        state.task_points[index] = point.clone();
        if point.reports >= options.max_reports || point.playing_secs >= duration {
            persist_state(ctx, run_id, owner, state)?;
            return Err(KernelError::new(
                ErrorCode::Conflict,
                format!(
                    "任务点 {} 达到时长边界或上报上限后 isPassed 仍为 false",
                    point.key
                ),
            ));
        }
        persist_state(ctx, run_id, owner, state)?;
        if fast && options.jitter_ms > 0 {
            let jitter = random_u32_inclusive(options, 0, options.jitter_ms);
            if jitter > 0 {
                await_with_lease(lease, options.sleeper.sleep_ms(jitter)).await?;
                lease.heartbeat()?;
            }
        }
        let wait_secs = options
            .hop_secs
            .unwrap_or_else(|| {
                random_u32_inclusive(options, options.hop_min_secs, options.hop_max_secs)
            })
            .max(1);
        let speed = if fast {
            random_f64_inclusive(options, options.speed_min, options.speed_max)
        } else {
            1.0
        };
        await_with_lease(lease, options.sleeper.sleep(wait_secs)).await?;
        lease.heartbeat()?;
        let gain = (f64::from(wait_secs) * speed).round();
        let gain = if gain.is_finite() && gain >= 1.0 {
            gain.min(f64::from(u32::MAX)) as u32
        } else {
            1
        };
        point.playing_secs = point.playing_secs.saturating_add(gain).min(duration);
        state.task_points[index] = point.clone();
    }
}
