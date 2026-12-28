//! HTTP 事件查询、长轮询与 NDJSON 流。

use super::*;

struct EventsParams {
    after: Option<i64>,
    run: Option<String>,
    wait: u32,
    stream: bool,
}
fn parse_events_query(query: &str) -> Result<EventsParams, KernelError> {
    let mut after: Option<i64> = None;
    let mut run: Option<String> = None;
    let mut wait: Option<u32> = None;
    let mut stream = false;
    for pair in query.split('&').filter(|part| !part.is_empty()) {
        let (raw_key, raw_value) = pair.split_once('=').unwrap_or((pair, ""));
        let key = percent_decode(raw_key)?;
        let value = percent_decode(raw_value)?;
        match key.as_str() {
            "after" => {
                let parsed: i64 = value
                    .parse()
                    .ok()
                    .filter(|parsed| *parsed >= 0)
                    .ok_or_else(|| invalid_arg("after 必须是非负整数游标"))?;
                after = Some(parsed);
            }
            "run" => {
                let trimmed = value.trim();
                if trimmed.is_empty() {
                    return Err(invalid_arg("run 不能为空"));
                }
                run = Some(trimmed.to_string());
            }
            "wait" => {
                let parsed: u32 = value
                    .parse()
                    .map_err(|_| invalid_arg("wait 必须是整数秒"))?;
                if parsed > EVENTS_WAIT_MAX_SECS {
                    fail! { invalid_arg(format! ("wait 不能超过 {EVENTS_WAIT_MAX_SECS} 秒"),) };
                }
                wait = Some(parsed);
            }
            "stream" => stream = matches!(value.as_str(), "1" | "true"),
            _ => {}
        }
    }
    Ok(EventsParams {
        after,
        run,
        wait: wait.unwrap_or(EVENTS_WAIT_DEFAULT_SECS),
        stream,
    })
}
fn percent_decode(raw: &str) -> Result<String, KernelError> {
    let bytes = raw.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        match bytes[index] {
            b'%' => {
                let hex = |byte: u8| match byte {
                    b'0'..=b'9' => Some(byte - b'0'),
                    b'a'..=b'f' => Some(byte - b'a' + 10),
                    b'A'..=b'F' => Some(byte - b'A' + 10),
                    _ => None,
                };
                let (Some(&hi), Some(&lo)) = (bytes.get(index + 1), bytes.get(index + 2)) else {
                    return Err(invalid_arg("查询参数 percent-encoding 不完整"));
                };
                let (Some(high), Some(low)) = (hex(hi), hex(lo)) else {
                    return Err(invalid_arg("查询参数 percent-encoding 非法"));
                };
                out.push((high << 4) | low);
                index += 3;
            }
            b'+' => {
                out.push(b' ');
                index += 1;
            }
            other => {
                out.push(other);
                index += 1;
            }
        }
    }
    String::from_utf8(out).map_err(|_| invalid_arg("查询参数不是合法 UTF-8"))
}
fn check_events_not_truncated(
    store: &Store,
    profile_id: i64,
    after: i64,
    cutoff: i64,
) -> Result<(), KernelError> {
    let Some(dropped_max) = store
        .events_dropped_max_seq(profile_id, cutoff, EVENTS_RETENTION_ROWS)
        .map_err(KernelError::from)?
    else {
        return Ok(());
    };
    if after >= dropped_max {
        return Ok(());
    }
    let latest = store
        .latest_event_seq(profile_id)
        .map_err(KernelError::from)?;
    Err(KernelError::new(
        ErrorCode::EventsTruncated,
        format! ( "事件游标 {after} 早于保留窗口（{EVENTS_RETENTION_DAYS} 天或 {EVENTS_RETENTION_ROWS} 行）；最新游标 {latest}" ),
    )
    .with_next(NextStep::Fix {
        hint: format!("用 after={latest} 从最新游标重新开始"),
    })
    .with_details(ojson! ( "latest_cursor": latest, "retention_secs": EVENTS_RETENTION_SECS, "retention_rows": EVENTS_RETENTION_ROWS, )))
}
fn initial_events_cursor(
    store: &Store,
    profile_id: i64,
    after_arg: Option<i64>,
    run: Option<&str>,
    cutoff: i64,
) -> Result<i64, KernelError> {
    let latest = store
        .latest_event_seq(profile_id)
        .map_err(KernelError::from)?;
    match (after_arg, run) {
        (Some(after), _) => Ok(after),
        (None, Some(run_id)) => Ok(store
            .earliest_retained_run_seq(profile_id, run_id, cutoff, EVENTS_RETENTION_ROWS)
            .map_err(KernelError::from)?
            .map(|first| first.saturating_sub(1))
            .unwrap_or(latest)),
        (None, None) => Ok(latest),
    }
}
pub(super) async fn events_route(
    state: &Arc<HttpState>,
    req: Request<hyper::body::Incoming>,
    key: &ApiKey,
    query: &str,
    store: Store,
) -> Result<Response<ServeBody>, KernelError> {
    if !allows_scope(key, Scope::Read) {
        return Err(read_scope_err());
    }
    let params = parse_events_query(query)?;
    let profile_id = require_profile(&store, key, &req, "events.wait")?;
    let events_rx = state.events.subscribe();
    let now = unix_now();
    let cutoff = now.saturating_sub(EVENTS_RETENTION_SECS);
    if let Some(after) = params.after {
        check_events_not_truncated(&store, profile_id, after, cutoff)?;
    }
    let mut cursor = initial_events_cursor(
        &store,
        profile_id,
        params.after,
        params.run.as_deref(),
        cutoff,
    )?;
    if params.stream {
        let (tx, body) = byte_channel();
        let run = params.run.clone();
        let after_arg = params.after;
        let wait = params.wait;
        let stream_cutoff = cutoff;
        tokio::spawn(async move {
            let store = store;
            let mut rx = events_rx;
            let deadline = tokio::time::Instant::now() + Duration::from_secs(u64::from(wait));
            let replay_only = wait == 0;
            loop {
                if tx.is_closed() {
                    break;
                }
                if !replay_only && tokio::time::Instant::now() >= deadline {
                    break;
                }
                if let Some(after) = after_arg {
                    if check_events_not_truncated(&store, profile_id, after, stream_cutoff).is_err()
                    {
                        break;
                    }
                }
                let events = match store.retained_events_after(
                    profile_id,
                    cursor,
                    run.as_deref(),
                    stream_cutoff,
                    EVENTS_RETENTION_ROWS,
                    EVENTS_PAGE_LIMIT,
                ) {
                    Ok(events) => events,
                    Err(_) => break,
                };
                if !events.is_empty() {
                    let mut send_failed = false;
                    for event in &events {
                        if tx.is_closed()
                            || (!replay_only && tokio::time::Instant::now() >= deadline)
                        {
                            send_failed = true;
                            break;
                        }
                        let record = match event_record(event) {
                            Ok(record) => record,
                            Err(_) => {
                                send_failed = true;
                                break;
                            }
                        };
                        let mut line = match serde_json::to_vec(&record) {
                            Ok(line) => line,
                            Err(_) => {
                                send_failed = true;
                                break;
                            }
                        };
                        line.push(b'\n');
                        if tx.send(Bytes::from(line)).await.is_err() {
                            send_failed = true;
                            break;
                        }
                        cursor = record.seq;
                    }
                    if send_failed {
                        break;
                    }
                    continue;
                }
                if replay_only {
                    break;
                }
                let now_instant = tokio::time::Instant::now();
                if now_instant >= deadline {
                    break;
                }
                let remaining = deadline.saturating_duration_since(now_instant);
                let sleep = remaining.min(Duration::from_millis(EVENTS_POLL_MILLIS));
                tokio::select! {
                    _ = tokio::time::sleep(sleep) => {}
                    changed = rx.changed() => {
                        if changed.is_err() {
                            tokio::time::sleep(sleep).await;
                        }
                    }
                    _ = tx.closed() => break,
                }
            }
        });
        let mut response = Response::builder()
            .status(StatusCode::OK)
            .header("content-type", "application/x-ndjson")
            .header("cache-control", "no-cache")
            .body(body)
            .map_err(|err| KernelError::internal(format!("构造 events 流响应失败：{err}")))?;
        response.headers_mut().insert(
            "x-accel-buffering",
            hyper::header::HeaderValue::from_static("no"),
        );
        return Ok(response);
    }
    let deadline = tokio::time::Instant::now() + Duration::from_secs(u64::from(params.wait));
    let mut rx = events_rx;
    loop {
        if let Some(after) = params.after {
            check_events_not_truncated(&store, profile_id, after, cutoff)?;
        }
        let events = store
            .retained_events_after(
                profile_id,
                cursor,
                params.run.as_deref(),
                cutoff,
                EVENTS_RETENTION_ROWS,
                EVENTS_PAGE_LIMIT,
            )
            .map_err(KernelError::from)?;
        if !events.is_empty() {
            let next_cursor = events.last().map(|event| event.seq).unwrap_or(cursor);
            let records = events
                .iter()
                .map(event_record)
                .collect::<Result<Vec<_>, _>>()?;
            let page = EventsPage {
                schema_version: EventsVersion,
                events: records,
                next_cursor,
            };
            return json_response(StatusCode::OK, &page);
        }
        let now_instant = tokio::time::Instant::now();
        if now_instant >= deadline {
            let latest = store
                .latest_event_seq(profile_id)
                .map_err(KernelError::from)?;
            let page = EventsPage {
                schema_version: EventsVersion,
                events: Vec::new(),
                next_cursor: latest.max(cursor),
            };
            return json_response(StatusCode::OK, &page);
        }
        let remaining = deadline.saturating_duration_since(now_instant);
        let sleep = remaining.min(Duration::from_millis(EVENTS_POLL_MILLIS));
        tokio::select! {
            _ = tokio::time::sleep(sleep) => {}
            changed = rx.changed() => {
                if changed.is_err() {
                    tokio::time::sleep(sleep).await;
                }
            }
        }
    }
}
