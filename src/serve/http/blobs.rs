//! HTTP blob 的 GET / PUT、摘要校验与 Range 解析。

use super::*;

fn validate_sha(raw: &str) -> Result<(), KernelError> {
    let valid = raw.len() == 64
        && raw
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte));
    if valid {
        Ok(())
    } else {
        Err(KernelError::new(
            ErrorCode::InvalidArgs,
            format!("sha256 必须是 64 位小写 hex：{raw}"),
        ))
    }
}
enum RangeError {
    Invalid,
    Unsatisfiable,
}
fn parse_range(raw: &str, total: u64) -> Result<(u64, u64), RangeError> {
    let spec = raw
        .strip_prefix("bytes=")
        .ok_or(RangeError::Invalid)?
        .trim();
    if spec.contains(',') {
        return Err(RangeError::Invalid);
    }
    let (start_raw, end_raw) = spec.split_once('-').ok_or(RangeError::Invalid)?;
    if start_raw.is_empty() {
        let suffix: u64 = end_raw.parse().map_err(|_| RangeError::Invalid)?;
        if suffix == 0 || total == 0 {
            return Err(RangeError::Unsatisfiable);
        }
        let take = suffix.min(total);
        return Ok((total - take, total - 1));
    }
    let start: u64 = start_raw.parse().map_err(|_| RangeError::Invalid)?;
    if start >= total {
        return Err(RangeError::Unsatisfiable);
    }
    let end = if end_raw.is_empty() {
        total - 1
    } else {
        let end: u64 = end_raw.parse().map_err(|_| RangeError::Invalid)?;
        if end < start {
            return Err(RangeError::Invalid);
        }
        end.min(total - 1)
    };
    Ok((start, end))
}
fn range_not_satisfiable(total: u64) -> Response<ServeBody> {
    Response::builder()
        .status(StatusCode::RANGE_NOT_SATISFIABLE)
        .header("content-range", format!("bytes */{total}"))
        .header("content-type", "text/plain; charset=utf-8")
        .body(ServeBody::full("请求的 Range 不满足"))
        .unwrap_or_else(|_| Response::new(ServeBody::empty()))
}
pub(super) async fn blob_get_route(
    state: &Arc<HttpState>,
    req: Request<hyper::body::Incoming>,
    key: &ApiKey,
    sha256: &str,
    store: &mut Store,
) -> Result<Response<ServeBody>, KernelError> {
    if !allows_scope(key, Scope::Read) {
        return Err(read_scope_err());
    }
    if sha256.is_empty() || sha256.contains('/') {
        return Err(invalid_arg("非法 blob sha256"));
    }
    validate_sha(sha256)?;
    let profile_id = require_profile(store, key, &req, "blob.get")?;
    let cas = state.cas.clone();
    let expected = sha256.to_string();
    let (blob, file) = tokio::task::spawn_blocking(move || {
        cas.open(Some(profile_id), &expected)
            .map_err(KernelError::from)
    })
    .await
    .map_err(|err| KernelError::internal(format!("blob 打开任务失败：{err}")))??;
    let range_header = req.headers().get("range");
    let range_spec = match range_header {
        None => None,
        Some(value) => Some(
            value
                .to_str()
                .map_err(|_| KernelError::invalid_args("Range 头不是合法 ASCII"))?
                .to_string(),
        ),
    };
    let (status, offset, length, content_range) = match range_spec.as_deref() {
        None => (StatusCode::OK, 0u64, blob.bytes, None),
        Some(raw) => match parse_range(raw, blob.bytes) {
            Ok((start, end)) => (
                StatusCode::PARTIAL_CONTENT,
                start,
                end - start + 1,
                Some(format!("bytes {start}-{end}/{}", blob.bytes)),
            ),
            Err(RangeError::Unsatisfiable) => return Ok(range_not_satisfiable(blob.bytes)),
            Err(RangeError::Invalid) => return Err(invalid_arg("Range 头格式无效")),
        },
    };
    let body = file_stream(file, offset, Some(length));
    let mut builder = Response::builder()
        .status(status)
        .header("content-type", &blob.mime)
        .header("content-length", length.to_string())
        .header("accept-ranges", "bytes")
        .header("etag", format!("\"{}\"", blob.sha256));
    if let Some(content_range) = content_range {
        builder = builder.header("content-range", content_range);
    }
    builder
        .body(body)
        .map_err(|err| KernelError::internal(format!("构造 blob 响应失败：{err}")))
}
struct UploadGuard {
    path: PathBuf,
}
impl Drop for UploadGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}
#[derive(serde::Serialize)]
struct BlobInfo {
    schema_version: &'static str,
    sha256: String,
    bytes: u64,
    mime: String,
    reused: bool,
}
fn validate_blob_put(
    state: &HttpState,
    req: &Request<hyper::body::Incoming>,
    key: &ApiKey,
    sha256: &str,
    store: &Store,
) -> Result<i64, KernelError> {
    if !allows_scope(key, Scope::Act) {
        return Err(forbidden("API key 缺少 act scope"));
    }
    if sha256.is_empty() || sha256.contains('/') {
        return Err(invalid_arg("非法 blob sha256"));
    }
    validate_sha(sha256)?;
    let profile_id = require_profile(store, key, req, "blob.put")?;
    let max_blob = state.cas.limits().max_blob_bytes;
    let too_large = req
        .headers()
        .get("content-length")
        .and_then(|value| value.to_str().ok())
        .and_then(|raw| raw.trim().parse::<u64>().ok())
        .is_some_and(|length| length > max_blob);
    if too_large {
        fail! { KernelError::new(ErrorCode::BlobTooLarge, format!("blob 超过单文件上限 {max_blob} 字节"),) };
    }
    Ok(profile_id)
}
pub(super) async fn blob_put_route(
    state: &Arc<HttpState>,
    req: Request<hyper::body::Incoming>,
    key: &ApiKey,
    sha256: &str,
    store: &mut Store,
) -> Result<Response<ServeBody>, KernelError> {
    let profile_id = match validate_blob_put(state, &req, key, sha256, store) {
        Ok(profile_id) => profile_id,
        Err(err) => return drained_error(req, err),
    };
    let max_blob = state.cas.limits().max_blob_bytes;
    let name = format!("upload-{}.part", random_hex(12));
    let temp_path = match state.temp.staging_path(profile_id, &name) {
        Ok(path) => path,
        Err(err) => {
            return drained_error(
                req,
                internal_err(format!("准备上传暂存路径失败（{}）", err.summary())),
            );
        }
    };
    let mut file = {
        let mut opened = None;
        for attempt in 0..4 {
            if let Err(err) = state.temp.staging_scope_dir(profile_id) {
                return drained_error(
                    req,
                    internal_err(format!("准备上传暂存目录失败（{}）", err.summary())),
                );
            }
            match tokio::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&temp_path)
                .await
            {
                Ok(file) => {
                    opened = Some(file);
                    break;
                }
                Err(err) if err.kind() == std::io::ErrorKind::NotFound && attempt < 3 => {
                    tokio::task::yield_now().await;
                }
                Err(err) => {
                    return drained_error(
                        req,
                        internal_err(format!("创建上传暂存文件失败：{err}")),
                    );
                }
            }
        }
        match opened {
            Some(file) => file,
            None => return drained_error(req, internal_err("创建上传暂存文件失败")),
        }
    };
    let guard = UploadGuard {
        path: temp_path.clone(),
    };
    let upload_deadline =
        tokio::time::Instant::now() + Duration::from_secs(UPLOAD_TOTAL_TIMEOUT_SECS);
    let mut body = req.into_body();
    let mut total: u64 = 0;
    loop {
        let remaining = upload_deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            return Err(transport_err("上传请求体超时"));
        }
        let next = match tokio::time::timeout(remaining, body.frame()).await {
            Ok(next) => next,
            Err(_) => return Err(transport_err("上传请求体超时")),
        };
        let Some(frame) = next else {
            break;
        };
        let frame = frame.map_err(|_| transport_err("读取上传请求体失败"))?;
        let Ok(data) = frame.into_data() else {
            continue;
        };
        if data.is_empty() {
            continue;
        }
        total = total.saturating_add(data.len() as u64);
        if total > max_blob {
            fail! { KernelError::new(ErrorCode::BlobTooLarge, format!("blob 超过单文件上限 {max_blob} 字节"),) };
        }
        use tokio::io::AsyncWriteExt as _;
        file.write_all(&data)
            .await
            .map_err(|err| KernelError::internal(format!("写入上传暂存失败：{err}")))?;
    }
    use tokio::io::AsyncWriteExt as _;
    file.flush()
        .await
        .map_err(|err| KernelError::internal(format!("刷新上传暂存失败：{err}")))?;
    drop(file);
    let cas = state.cas.clone();
    let expected = sha256.to_string();
    let upload_path = temp_path.clone();
    let outcome = tokio::task::spawn_blocking(move || {
        let upload = std::fs::File::open(&upload_path)
            .map_err(|err| internal_err(format!("打开上传暂存失败：{err}")))?;
        cas.put_reader(Some(profile_id), upload, Some(&expected))
            .map_err(KernelError::from)
    })
    .await
    .map_err(|err| internal_err(format!("上传校验任务失败：{err}")))?;
    drop(guard);
    let outcome = outcome?;
    let info = BlobInfo {
        schema_version: "xxt.blob/v1",
        sha256: outcome.blob.sha256,
        bytes: outcome.blob.bytes,
        mime: outcome.blob.mime,
        reused: outcome.reused,
    };
    json_response(StatusCode::OK, &info)
}
