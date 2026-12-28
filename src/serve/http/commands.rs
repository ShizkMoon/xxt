//! HTTP 命令路由、run 路由与请求体读取。

use super::*;

pub(super) fn drained_error(
    req: Request<hyper::body::Incoming>,
    err: KernelError,
) -> Result<Response<ServeBody>, KernelError> {
    drain_body_in_background(req.into_body());
    Err(err)
}
pub(super) async fn command_route(
    state: &Arc<HttpState>,
    req: Request<hyper::body::Incoming>,
    key: &ApiKey,
    id: &str,
    store: Store,
) -> Result<Response<ServeBody>, KernelError> {
    macro_rules! drained {
        ($result:expr) => {
            match $result {
                Ok(value) => value,
                Err(err) => return drained_error(req, err),
            }
        };
    }
    if id.is_empty() || id.contains('/') {
        return drained_error(req, KernelError::unknown_command(id));
    }
    let registry = state.dispatcher.registry();
    let Some(spec) = registry.lookup(id) else {
        return drained_error(req, KernelError::unknown_command(id));
    };
    let command_scope = spec.meta().scope;
    if command_scope == Scope::Admin {
        return drained_error(req, forbidden("admin 命令默认不通过 HTTP 开放"));
    }
    if !allows_scope(key, command_scope) {
        return drained_error(req, forbidden(format!("API key 的作用域不能执行命令 {id}")));
    }
    // account.login / temp.clean 的 HTTP 调用必须解析出 profile：未绑定 key 必须给
    // X-XXT-Profile（不能借 HTTP 登录任意已有 profile 或全局清 TempRoot）。
    let requires_profile =
        spec.meta().requires_profile || matches!(id, "account.login" | "temp.clean");
    let header = drained! { profile_header(&req) };
    // profile 错误必须先于 body 错误返回；后台排空请求体，避免 HTTP/1 连接在响应写出前
    let profile_id =
        drained! { resolve_profile(&store, key, header.as_deref(), requires_profile, id ) };
    let body = read_body_limited(req.into_body(), MAX_COMMAND_BODY_BYTES).await?;
    let args: Value = if body.is_empty() {
        json!({})
    } else {
        serde_json::from_slice(&body)
            .map_err(|err| invalid_arg(format!("请求体不是合法 JSON：{err}")))?
    };
    state.metrics.inc_command();
    let mut ctx = Context::new(
        store,
        state.temp.clone(),
        Arc::new(SystemClock),
        state.config.clone(),
    )
    .with_services(Arc::clone(&state.services));
    let request = CommandRequest {
        profile_id,
        command: id.to_string(),
        args,
        source: InvocationSource::Http,
    };
    let outcome = state.dispatcher.invoke(&mut ctx, request).await;
    state.events.notify();
    let value = outcome?;
    json_response(StatusCode::OK, &value)
}
fn drain_body_in_background(mut body: hyper::body::Incoming) {
    tokio::spawn(async move {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(COMMAND_BODY_TIMEOUT_SECS);
        loop {
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            if remaining.is_zero() {
                break;
            }
            match tokio::time::timeout(remaining, body.frame()).await {
                Ok(Some(Ok(_))) => {}
                _ => break,
            }
        }
    });
}
async fn read_body_limited(
    mut body: hyper::body::Incoming,
    limit: usize,
) -> Result<Bytes, KernelError> {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(COMMAND_BODY_TIMEOUT_SECS);
    let mut collected: Vec<u8> = Vec::new();
    loop {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            return Err(transport_err("读取请求体超时"));
        }
        let next = tokio::time::timeout(remaining, body.frame())
            .await
            .map_err(|_| transport_err("读取请求体超时"))?;
        let Some(frame) = next else {
            break;
        };
        let frame = frame.map_err(|_| transport_err("读取请求体失败"))?;
        let Ok(data) = frame.into_data() else {
            continue;
        };
        if collected.len().saturating_add(data.len()) > limit {
            return Err(invalid_arg(format!("请求体超过上限 {limit} 字节")));
        }
        collected.extend_from_slice(&data);
    }
    Ok(Bytes::from(collected))
}

pub(super) fn run_route(
    state: &Arc<HttpState>,
    req: Request<hyper::body::Incoming>,
    key: &ApiKey,
    run_id: &str,
    store: &mut Store,
) -> Result<Response<ServeBody>, KernelError> {
    if !allows_scope(key, Scope::Read) {
        return Err(read_scope_err());
    }
    if run_id.is_empty() || run_id.contains('/') {
        return Err(not_found("找不到 run"));
    }
    let profile_id = require_profile(store, key, &req, "run.status")?;
    let status = Runs::new(store, &state.config.notify)
        .job_status(profile_id, run_id)
        .map_err(KernelError::from)?;
    json_response(StatusCode::OK, &status)
}
