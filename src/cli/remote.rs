//! 远程 CLI：`--server` + key-file/`XXT_API_KEY`，先核对 manifest 暴露与 scope，
//! 再走 GET /v1/manifest、/v1/schema、/v1/runs/{id}、/v1/events 或 POST /v1/commands/{id}。
//! `xxt.asset-manifest/v1` 输出自动把 blob 下载到本机 TempRoot 并本地化 `path`。

use crate::cli::Cli;
use crate::cli::input::load_api_key;
use crate::control::{EVENTS_WAIT_MAX_SECS, EventsWaitArgs, RunStatusArgs};
use crate::kernel::artifact::validate_artifact;
use crate::kernel::error::{ErrorCode, KernelError};
use crate::kernel::runs::sha256_hex;
use crate::kernel::temp::TempRoot;
use crate::packs::shared::validation::answer_error;
use crate::serve::RemoteClient;
use serde_json::Value;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use xxt_core::contract::v2::{
    AnswerError, AnswerResponse, AnswerSet, Artifact, ArtifactSource, AssetManifest, AssetStatus,
    CompositeChildAnswer, ValidatedArtifact, parse_artifact_source,
};
pub const COMMAND_IDS: &[&str] = &[
    "account.login",
    "account.status",
    "account.doctor",
    "course.list",
    "course.show",
    "course.materials",
    "course.download",
    "homework.list",
    "homework.show",
    "homework.result",
    "homework.questions",
    "homework.files",
    "homework.submit",
    "study.start",
    "study.pending",
    "study.claim",
    "study.answer",
    "study.files",
    "study.pause",
    "run.status",
    "run.resume",
    "events.wait",
    "captcha.pending",
    "captcha.answer",
    "checkin.list",
    "checkin.answer",
    "checkin.location",
    "manifest",
    "schema",
    "temp.clean",
];
const MAX_REMOTE_ASSET_BYTES: u64 = 200 * 1024 * 1024;
pub fn build_client(cli: &Cli) -> Result<RemoteClient, KernelError> {
    let server = cli
        .server
        .as_deref()
        .ok_or_else(|| KernelError::invalid_args("远程模式需要 --server"))?;
    let base_url = validate_server_url(server, cli.allow_insecure)?;
    let api_key = load_api_key(cli.key_file.as_deref())?;
    RemoteClient::new(base_url, api_key, cli.profile.clone())
}
pub fn validate_server_url(server: &str, allow_insecure: bool) -> Result<String, KernelError> {
    let trimmed = server.trim();
    if trimmed.is_empty() {
        return Err(KernelError::invalid_args("--server 不能为空"));
    }
    let parsed = reqwest::Url::parse(trimmed)
        .map_err(|_| KernelError::invalid_args("--server 不是合法 URL"))?;
    if !matches!(parsed.scheme(), "http" | "https") || parsed.host_str().is_none() {
        fail! { KernelError::invalid_args("--server 只支持 http / https 且必须有主机名",) };
    }
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err(KernelError::invalid_args("--server 不能包含 userinfo"));
    }
    if parsed.query().is_some() || parsed.fragment().is_some() {
        fail! { KernelError::invalid_args("--server 不能包含 query 或 fragment",) };
    }
    if parsed.scheme() == "http"
        && !is_loopback_host(parsed.host_str().unwrap_or(""))
        && !allow_insecure
    {
        fail! { KernelError::new(ErrorCode::ConfigInvalid, "非回环 HTTP 服务需要 --allow-insecure",) };
    }
    Ok(trimmed.trim_end_matches('/').to_string())
}
fn is_loopback_host(host: &str) -> bool {
    let host = host.trim_start_matches('[').trim_end_matches(']');
    host.eq_ignore_ascii_case("localhost")
        || host
            .parse::<std::net::IpAddr>()
            .map(|address| address.is_loopback())
            .unwrap_or(false)
}
pub async fn manifest(cli: &Cli) -> Result<Value, KernelError> {
    let client = build_client(cli)?;
    let manifest = client.manifest().await?;
    serde_json::to_value(manifest)
        .map_err(|err| KernelError::internal(format!("序列化 manifest 失败：{err}")))
}
pub async fn schema(cli: &Cli, id: &str) -> Result<Value, KernelError> {
    if id.trim().is_empty() {
        return Err(KernelError::invalid_args("schema id 不能为空"));
    }
    let client = build_client(cli)?;
    ensure_manifest(&client, id).await?;
    let doc = client.schema(id).await?;
    serde_json::to_value(doc)
        .map_err(|err| KernelError::internal(format!("序列化 schema 失败：{err}")))
}
pub(crate) fn validate_events_wait_args(args: &Value) -> Result<(), KernelError> {
    events_wait_args(args).map(|_| ())
}
pub(crate) fn validate_run_status_args(args: &Value) -> Result<(), KernelError> {
    run_status_args(args).map(|_| ())
}
fn events_wait_args(args: &Value) -> Result<EventsWaitArgs, KernelError> {
    let parsed: EventsWaitArgs = serde_json::from_value(args.clone()).map_err(|_| {
        KernelError::invalid_args(
            "参数不符合 events.wait 的输入 schema：仅接受 after、run、timeout 且类型须匹配",
        )
    })?;
    if parsed.after.is_some_and(|after| after < 0) {
        return Err(KernelError::invalid_args("after 必须是非负整数游标"));
    }
    if parsed
        .run
        .as_deref()
        .is_some_and(|run| run.trim().is_empty())
    {
        return Err(KernelError::invalid_args("run 不能为空"));
    }
    if parsed
        .timeout
        .is_some_and(|timeout| timeout > EVENTS_WAIT_MAX_SECS)
    {
        fail! { KernelError::invalid_args(format! ("timeout 不能超过 {EVENTS_WAIT_MAX_SECS} 秒"),) };
    }
    Ok(parsed)
}
fn run_status_args(args: &Value) -> Result<RunStatusArgs, KernelError> {
    let parsed: RunStatusArgs = serde_json::from_value(args.clone()).map_err(|_| {
        KernelError::invalid_args(
            "参数不符合 run.status 的输入 schema：仅接受 run、limit、cursor 且类型须匹配",
        )
    })?;
    if let Some(run) = parsed.run.as_deref() {
        if run.trim().is_empty() {
            return Err(KernelError::invalid_args("run 不能为空"));
        }
        if parsed.limit.is_some() || parsed.cursor.is_some() {
            fail! { KernelError::invalid_args("给出 run 时不能同时给 limit 或 cursor",) };
        }
        return Ok(parsed);
    }
    crate::packs::shared::pagination::page_limit(parsed.limit)?;
    crate::packs::shared::pagination::decode_cursor(parsed.cursor.as_deref())?;
    Ok(parsed)
}
pub async fn command(cli: &Cli, id: &str, args: Value) -> Result<Value, KernelError> {
    if id == "run.status" {
        let parsed = run_status_args(&args)?;
        let client = build_client(cli)?;
        ensure_manifest(&client, id).await?;
        if let Some(run) = parsed.run.as_deref() {
            let mut value = serde_json::to_value(client.get_run(run).await?)
                .map_err(|err| KernelError::internal(format!("序列化 run status 失败：{err}")))?;
            localize_value(&client, &mut value).await?;
            return Ok(value);
        }
        let mut value = client.command(id, args).await?;
        localize_value(&client, &mut value).await?;
        return Ok(value);
    }
    if id == "events.wait" {
        let parsed = events_wait_args(&args)?;
        let client = build_client(cli)?;
        ensure_manifest(&client, id).await?;
        let page = client
            .events(parsed.after, parsed.run.as_deref(), parsed.timeout)
            .await?;
        return serde_json::to_value(page)
            .map_err(|err| KernelError::internal(format!("序列化 events 失败：{err}")));
    }
    let client = build_client(cli)?;
    ensure_manifest(&client, id).await?;
    let args = rewrite_remote_artifacts(&client, id, args).await?;
    let mut value = client.command(id, args).await?;
    localize_value(&client, &mut value).await?;
    Ok(value)
}
async fn rewrite_remote_artifacts(
    client: &RemoteClient,
    id: &str,
    mut args: Value,
) -> Result<Value, KernelError> {
    if !matches!(id, "homework.submit" | "study.answer" | "study.start") {
        return Ok(args);
    }
    let yes = args.get("yes").and_then(Value::as_bool).unwrap_or(false);
    if id == "homework.submit" {
        let dry_run = args
            .get("dry_run")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        if dry_run && yes {
            fail! { KernelError::invalid_args("dry_run 与 yes 互斥：只预览用 --dry-run，确认提交用 --yes",) };
        }
    }
    let Some(raw) = args.get("answers").cloned() else {
        return Ok(args);
    };
    let mut answers: AnswerSet = serde_json::from_value(raw)
        .map_err(|_| KernelError::invalid_args("answers 不符合 answer-set 契约"))?;
    let preview = id == "homework.submit" && !yes;
    let mut uploads = Vec::new();
    rewrite_answer_set(&mut answers, preview, &mut uploads)?;
    if !preview {
        upload_artifacts(client, &uploads).await?;
    }
    let rewritten = serde_json::to_value(&answers)
        .map_err(|err| KernelError::internal(format!("序列化答案失败：{err}")))?;
    if let Some(slot) = args.get_mut("answers") {
        *slot = rewritten;
    }
    Ok(args)
}
struct PendingUpload {
    qid: String,
    local_path: String,
    validated: ValidatedArtifact,
}
fn rewrite_answer_set(
    answers: &mut AnswerSet,
    preview: bool,
    uploads: &mut Vec<PendingUpload>,
) -> Result<(), KernelError> {
    for answer in &mut answers.answers {
        let qid = answer.qid.clone();
        match &mut answer.response {
            AnswerResponse::Text(text) => {
                rewrite_artifacts(&qid, &mut text.artifacts, preview, uploads)?;
            }
            AnswerResponse::Composite(composite) => {
                for (child_qid, child) in &mut composite.answers {
                    if let CompositeChildAnswer::Text(text) = child {
                        rewrite_artifacts(child_qid, &mut text.artifacts, preview, uploads)?;
                    }
                }
            }
            _ => {}
        }
    }
    Ok(())
}
fn rewrite_artifacts(
    qid: &str,
    artifacts: &mut Option<Vec<Artifact>>,
    preview: bool,
    uploads: &mut Vec<PendingUpload>,
) -> Result<(), KernelError> {
    let Some(list) = artifacts.as_mut() else {
        return Ok(());
    };
    for artifact in list {
        let source = parse_artifact_source(&artifact.path)
            .map_err(|err| artifact_path_error(qid, err.reason()))?;
        match source {
            ArtifactSource::Blob(sha256) => {
                artifact.path = format!("blob:{sha256}");
            }
            ArtifactSource::Local(path) => {
                let validated = validate_artifact(qid, artifact).map_err(answer_error)?;
                if artifact.filename.is_none() {
                    artifact.filename = Some(validated.filename.clone());
                }
                artifact.path = format!("blob:{}", validated.sha256);
                if !preview {
                    uploads.push(PendingUpload {
                        qid: qid.to_owned(),
                        local_path: path,
                        validated,
                    });
                }
            }
        }
    }
    Ok(())
}
async fn upload_artifacts(
    client: &RemoteClient,
    uploads: &[PendingUpload],
) -> Result<(), KernelError> {
    for upload in uploads {
        let bytes = tokio::fs::read(&upload.local_path)
            .await
            .map_err(|_| artifact_path_error(&upload.qid, "artifact file could not be read"))?;
        if bytes.len() as u64 != upload.validated.bytes
            || sha256_hex(&bytes) != upload.validated.sha256
        {
            fail! { artifact_path_error(&upload.qid, "artifact file changed since validation",) };
        }
        let reply = client.put_blob(&upload.validated.sha256, &bytes).await?;
        if reply.sha256 != upload.validated.sha256 || reply.bytes != upload.validated.bytes {
            fail! { KernelError::new(ErrorCode::ParseDrift, "blob 上传回执与本地摘要不一致",) };
        }
    }
    Ok(())
}
fn artifact_path_error(qid: &str, reason: &'static str) -> KernelError {
    answer_error(AnswerError::InvalidAnswer {
        qid: qid.to_owned(),
        field: "artifact.path",
        reason,
    })
}
async fn ensure_manifest(client: &RemoteClient, id: &str) -> Result<(), KernelError> {
    ensure_commands(client, &[id]).await
}
pub(crate) async fn ensure_commands(
    client: &RemoteClient,
    ids: &[&str],
) -> Result<(), KernelError> {
    let manifest = client.manifest().await?;
    for &id in ids {
        if manifest.commands.iter().any(|command| command.id == id) {
            continue;
        }
        if COMMAND_IDS.contains(&id) {
            fail! { KernelError::new(ErrorCode::Forbidden, format!("当前 key 未暴露命令：{id}"),) };
        }
        return Err(KernelError::unknown_command(id));
    }
    Ok(())
}
async fn localize_value(client: &RemoteClient, value: &mut Value) -> Result<(), KernelError> {
    let mut pointers = Vec::new();
    collect_manifest_pointers(value, "", &mut pointers);
    if pointers.is_empty() {
        return Ok(());
    }
    let dir = remote_asset_dir()?;
    let mut downloaded: HashMap<String, PathBuf> = HashMap::new();
    for pointer in pointers {
        let raw = value
            .pointer(&pointer)
            .cloned()
            .ok_or_else(|| KernelError::internal("资产清单定位失败"))?;
        let manifest: AssetManifest = serde_json::from_value(raw).map_err(|err| {
            KernelError::new(
                ErrorCode::ParseDrift,
                format!("远程资产清单结构无效：{err}"),
            )
        })?;
        let localized = localize_manifest(client, manifest, &dir, &mut downloaded).await?;
        let serialized = serde_json::to_value(localized)
            .map_err(|err| KernelError::internal(format!("序列化资产清单失败：{err}")))?;
        if let Some(slot) = value.pointer_mut(&pointer) {
            *slot = serialized;
        }
    }
    Ok(())
}
fn collect_manifest_pointers(value: &Value, pointer: &str, out: &mut Vec<String>) {
    if let Some(object) = value.as_object() {
        if object.get("schema_version").and_then(Value::as_str) == Some("xxt.asset-manifest/v1") {
            out.push(pointer.to_string());
            return;
        }
        for (key, child) in object {
            let escaped = key.replace('~', "~0").replace('/', "~1");
            collect_manifest_pointers(child, &format!("{pointer}/{escaped}"), out);
        }
    } else if let Some(items) = value.as_array() {
        for (index, child) in items.iter().enumerate() {
            collect_manifest_pointers(child, &format!("{pointer}/{index}"), out);
        }
    }
}
async fn localize_manifest(
    client: &RemoteClient,
    mut manifest: AssetManifest,
    dir: &Path,
    downloaded: &mut HashMap<String, PathBuf>,
) -> Result<AssetManifest, KernelError> {
    for asset in &mut manifest.assets {
        match asset.status {
            AssetStatus::Failed => {
                asset.path = None;
            }
            AssetStatus::Materialized => {
                let sha = asset.sha256.as_deref().ok_or_else(|| {
                    KernelError::new(ErrorCode::ParseDrift, "远程资产清单缺少 sha256")
                })?;
                let sha = normalize_sha(sha)?;
                if let Some(bytes) = asset.bytes
                    && bytes > MAX_REMOTE_ASSET_BYTES
                {
                    fail! { KernelError::new(ErrorCode::BlobTooLarge, format!("远程资产超过大小上限（{MAX_REMOTE_ASSET_BYTES} 字节）"),) };
                }
                let path = if let Some(path) = downloaded.get(&sha) {
                    path.clone()
                } else {
                    let dest = dir.join(&sha);
                    let absolute = std::path::absolute(&dest).map_err(|err| {
                        KernelError::internal(format!("解析本机资产路径失败（{}）", err.kind()))
                    })?;
                    let actual = client
                        .get_blob_limited(&sha, &dest, MAX_REMOTE_ASSET_BYTES)
                        .await?;
                    if let Some(expected) = asset.bytes
                        && actual != expected
                    {
                        let _ = std::fs::remove_file(&dest);
                        fail! { KernelError::new(ErrorCode::ParseDrift, format!("远程资产字节数不一致：期望 {expected}，实际 {actual}"),) };
                    }
                    restrict_file(&dest);
                    downloaded.insert(sha.clone(), absolute.clone());
                    absolute
                };
                asset.path = Some(path.to_string_lossy().to_string());
            }
        }
    }
    Ok(manifest)
}
fn normalize_sha(sha: &str) -> Result<String, KernelError> {
    let trimmed = sha.trim();
    if trimmed.len() != 64 || !trimmed.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        fail! { KernelError::new(ErrorCode::ParseDrift, "远程资产清单 sha256 无效",) };
    }
    Ok(trimmed.to_ascii_lowercase())
}
fn remote_asset_dir() -> Result<PathBuf, KernelError> {
    let assets = TempRoot::new().assets_dir().map_err(|err| {
        KernelError::internal(format!("准备本机临时目录失败（{}）", err.summary()))
    })?;
    let dir = assets.join("remote");
    std::fs::create_dir_all(&dir)
        .map_err(|err| KernelError::internal(format!("创建本机资产目录失败（{}）", err.kind())))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let _ = std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700));
    }
    std::path::absolute(&dir)
        .map_err(|err| KernelError::internal(format!("解析本机资产目录失败（{}）", err.kind())))
}
fn restrict_file(path: &Path) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600));
    }
    #[cfg(not(unix))]
    {
        let _ = path;
    }
}

#[cfg(test)]
mod tests {
    use super::validate_server_url;
    use crate::kernel::error::ErrorCode;
    use crate::kernel::temp::TempError;
    #[test]
    fn temp_error_summary_omits_paths_and_arguments() {
        let io = TempError::Io {
            path: "/tmp/xxt/secret/absolute".to_string(),
            source: std::io::Error::new(std::io::ErrorKind::PermissionDenied, "denied"),
        };
        let summary = io.summary();
        assert_eq!(summary, "io:permission denied");
        assert!(!summary.contains("/tmp"));
        assert_eq!(
            TempError::UnsafeComponent("../x".to_string()).summary(),
            "unsafe_component"
        );
        assert_eq!(
            TempError::InvalidArgument("secret".to_string()).summary(),
            "invalid_argument"
        );
    }
    #[test]
    fn validate_server_url_requires_allow_insecure_for_non_loopback_http() {
        let rejected = validate_server_url("http://example.com:7777", false)
            .expect_err("非回环 HTTP 未带 --allow-insecure 应拒绝");
        assert_eq!(rejected.code(), ErrorCode::ConfigInvalid);
        assert!(rejected.message().contains("allow-insecure"));
        assert_eq!(
            validate_server_url("http://example.com:7777/", true).unwrap(),
            "http://example.com:7777"
        );
        assert_eq!(
            validate_server_url("https://example.com:7777", false).unwrap(),
            "https://example.com:7777"
        );
    }
    #[test]
    fn validate_server_url_accepts_loopback_and_rejects_bad_shapes() {
        for url in [
            "http://127.0.0.1:7777",
            "http://localhost:7777/",
            "http://[::1]:7777",
        ] {
            assert!(
                validate_server_url(url, false).is_ok(),
                "应接受回环地址 {url}"
            );
        }
        assert_eq!(
            validate_server_url("http://localhost:7777/", false).unwrap(),
            "http://localhost:7777"
        );
        for url in [
            "",
            "ftp://127.0.0.1:7777",
            "http://user:pass@127.0.0.1:7777",
            "http://127.0.0.1:7777?x=1",
            "http://127.0.0.1:7777#frag",
        ] {
            let err = match validate_server_url(url, true) {
                Ok(value) => panic!("应拒绝非法 --server {url}：{value}"),
                Err(err) => err,
            };
            assert_eq!(err.code(), ErrorCode::InvalidArgs, "url={url}");
        }
    }
}
