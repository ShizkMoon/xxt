//! 听力音频转写：只处理当前 question-set 相关且已物化的音频资产。
//!
//! 转写文本只写入当前 attempt 工作区的 `transcripts/<sha256>.txt`；不写 CAS、DB、
//! 事件、日志或 agent-pass 输出。密钥只在内存里组成 `Authorization` 头，错误消息
//! 不含密钥、密钥路径、响应正文或绝对资产路径。

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use reqwest::header::{HeaderValue, AUTHORIZATION};
use reqwest::multipart::{Form, Part};
use tokio::io::AsyncReadExt as _;
use tokio::task::JoinSet;
use xxt_core::contract::v2::{
    AssetManifest, AssetRole, AssetStatus, ManifestAsset, Question, QuestionSet,
};

use super::driver::{apply_minimal_env, resolve_program, spawn_with_tree};
use super::error::AgentError;
use super::options::AgentOptions;
use super::workspace::{asset_target, AgentTaskAsset};

/// 只挑选当前 question-set 相关且已物化的音频资产，返回其在 `manifest.assets` 中的下标。
///
/// 关联规则：manifest 资产的 `qid` 命中任一本级/子题 qid，或其 `id` 命中题集内
/// `role == Audio` 的资产引用。`qid == None` 的素材/课程资料音频不会进入转写。
pub fn select_audio_indices(question_set: &QuestionSet, manifest: &AssetManifest) -> Vec<usize> {
    let mut qids: HashSet<&str> = HashSet::new();
    let mut audio_ref_ids: HashSet<&str> = HashSet::new();
    for question in &question_set.questions {
        collect_question_refs(question, &mut qids, &mut audio_ref_ids);
    }
    manifest
        .assets
        .iter()
        .enumerate()
        .filter(|(_, asset)| {
            asset.role == AssetRole::Audio
                && asset.status == AssetStatus::Materialized
                && (asset.qid.as_deref().is_some_and(|qid| qids.contains(qid))
                    || audio_ref_ids.contains(asset.id.as_str()))
        })
        .map(|(index, _)| index)
        .collect()
}

fn collect_question_refs<'a>(
    question: &'a Question,
    qids: &mut HashSet<&'a str>,
    audio_ref_ids: &mut HashSet<&'a str>,
) {
    qids.insert(question.qid.as_str());
    for asset in &question.assets {
        if asset.role == AssetRole::Audio {
            audio_ref_ids.insert(asset.id.as_str());
        }
    }
    for child in &question.children {
        collect_question_refs(child, qids, audio_ref_ids);
    }
}

/// 把转写文件说明追加到基础 prompt；没有转写时原样返回。
pub fn prompt_with_transcripts(base: &str, assets: &[AgentTaskAsset]) -> String {
    let entries: Vec<(&str, &str)> = assets
        .iter()
        .filter_map(|asset| {
            asset
                .transcript
                .as_deref()
                .map(|path| (asset.id.as_str(), path))
        })
        .collect();
    if entries.is_empty() {
        return base.to_string();
    }
    let mut prompt = String::from(base);
    prompt.push_str(
        "\n\n## 听力音频\n\n音频素材已转写为工作区内的纯文本文件，请阅读转写内容后作答；对应关系也写在 task.json 的 assets[].transcript：\n\n",
    );
    for (id, path) in entries {
        prompt.push_str(&format!("- {id}：{path}\n"));
    }
    prompt
}

/// 同一次 attempt 内 HTTP 转写的有界并发度。
pub const MAX_CONCURRENT_TRANSCRIPTIONS: usize = 3;

/// 一次 attempt 中待转写的单条音频（按唯一 sha256 去重后提交）。
#[derive(Clone, Debug)]
pub struct TranscribeJob {
    pub asset: ManifestAsset,
    pub audio_path: PathBuf,
    pub bytes: Vec<u8>,
}

/// 按认领剩余 deadline 与配置上限计算单次转写预算；已过期立即失败。
pub(crate) fn effective_transcribe_timeout(
    options: &AgentOptions,
    deadline: tokio::time::Instant,
) -> Result<Duration, AgentError> {
    let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
    if remaining.is_zero() {
        return Err(AgentError::TranscriptionFailed(
            "剩余租约时间不足，无法转写音频".to_string(),
        ));
    }
    let configured = Duration::from_millis(options.transcribe.timeout_ms);
    Ok(configured.min(remaining))
}

/// 按配置的后端转写单条音频，返回裁剪首尾空白后的文本（仅单元测试直接使用）。
#[cfg(test)]
pub async fn transcribe_audio(
    options: &AgentOptions,
    workspace: &Path,
    audio_path: &Path,
    asset: &ManifestAsset,
    bytes: Vec<u8>,
    timeout: Duration,
) -> Result<String, AgentError> {
    transcribe_audio_until(
        options,
        workspace,
        audio_path,
        asset,
        bytes,
        tokio::time::Instant::now() + timeout,
    )
    .await
}

#[cfg(test)]
async fn transcribe_audio_until(
    options: &AgentOptions,
    workspace: &Path,
    audio_path: &Path,
    asset: &ManifestAsset,
    bytes: Vec<u8>,
    deadline: tokio::time::Instant,
) -> Result<String, AgentError> {
    match options.transcribe.provider {
        crate::kernel::config::TranscribeProvider::None => {
            Err(AgentError::TranscriptionUnavailable(
                "未配置音频转写（[agent.transcribe] provider = \"none\"）".to_string(),
            ))
        }
        crate::kernel::config::TranscribeProvider::Http => {
            let timeout = effective_transcribe_timeout(options, deadline)?;
            let client = build_http_client()?;
            let bearer = bearer_header(options)?;
            transcribe_http(&client, bearer.as_ref(), options, asset, bytes, timeout).await
        }
        crate::kernel::config::TranscribeProvider::Command => {
            transcribe_command(options, workspace, audio_path, deadline).await
        }
    }
}

/// 批量转写当前 attempt 的音频：HTTP 后端复用单个 Client 并限制并发数，结果顺序与输入一致。
///
/// 整批用 `timeout_at(deadline)` 包住；每个任务只在获得并发槽后按剩余 deadline 计算预算，
/// 命中任一错误/超时立即中止其余任务并 fail-closed。command 后端保持串行并杀整棵进程树。
pub async fn transcribe_batch(
    options: &AgentOptions,
    workspace: &Path,
    jobs: Vec<TranscribeJob>,
    deadline: tokio::time::Instant,
) -> Result<Vec<String>, AgentError> {
    if jobs.is_empty() {
        return Ok(Vec::new());
    }
    match tokio::time::timeout_at(
        deadline,
        transcribe_batch_inner(options, workspace, jobs, deadline),
    )
    .await
    {
        Ok(result) => result,
        Err(_) => Err(AgentError::TranscriptionFailed(
            "转写超出认领剩余时间".to_string(),
        )),
    }
}

async fn transcribe_batch_inner(
    options: &AgentOptions,
    workspace: &Path,
    jobs: Vec<TranscribeJob>,
    deadline: tokio::time::Instant,
) -> Result<Vec<String>, AgentError> {
    let total = jobs.len();
    match options.transcribe.provider {
        crate::kernel::config::TranscribeProvider::None => {
            Err(AgentError::TranscriptionUnavailable(
                "未配置音频转写（[agent.transcribe] provider = \"none\"）".to_string(),
            ))
        }
        crate::kernel::config::TranscribeProvider::Http => {
            let client = build_http_client()?;
            let bearer = bearer_header(options)?;
            let mut iter = jobs.into_iter().enumerate();
            let mut set = JoinSet::new();
            let mut results: Vec<Option<String>> = vec![None; total];
            for _ in 0..MAX_CONCURRENT_TRANSCRIPTIONS.min(total) {
                if let Some((index, job)) = iter.next() {
                    spawn_http_task(&mut set, options, &client, &bearer, index, job, deadline);
                }
            }
            while let Some(joined) = set.join_next().await {
                match joined {
                    Ok(Ok((index, text))) => results[index] = Some(text),
                    Ok(Err(err)) => {
                        set.abort_all();
                        return Err(err);
                    }
                    Err(_) => {
                        set.abort_all();
                        return Err(AgentError::TranscriptionFailed(
                            "转写任务异常终止".to_string(),
                        ));
                    }
                }
                if let Some((index, job)) = iter.next() {
                    spawn_http_task(&mut set, options, &client, &bearer, index, job, deadline);
                }
            }
            results
                .into_iter()
                .map(|value| {
                    value.ok_or_else(|| AgentError::TranscriptionFailed("转写结果缺失".to_string()))
                })
                .collect()
        }
        crate::kernel::config::TranscribeProvider::Command => {
            let mut results = Vec::with_capacity(total);
            for job in jobs {
                results
                    .push(transcribe_command(options, workspace, &job.audio_path, deadline).await?);
            }
            Ok(results)
        }
    }
}

fn spawn_http_task(
    set: &mut JoinSet<Result<(usize, String), AgentError>>,
    options: &AgentOptions,
    client: &reqwest::Client,
    bearer: &Option<HeaderValue>,
    index: usize,
    job: TranscribeJob,
    deadline: tokio::time::Instant,
) {
    let client = client.clone();
    let bearer = bearer.clone();
    let options = options.clone();
    set.spawn(async move {
        // 获得并发槽后才按剩余 deadline 计算预算，避免等待期间预算不递减。
        let timeout = effective_transcribe_timeout(&options, deadline)?;
        let text = transcribe_http(
            &client,
            bearer.as_ref(),
            &options,
            &job.asset,
            job.bytes,
            timeout,
        )
        .await?;
        Ok::<(usize, String), AgentError>((index, text))
    });
}

async fn transcribe_http(
    client: &reqwest::Client,
    bearer: Option<&HeaderValue>,
    options: &AgentOptions,
    asset: &ManifestAsset,
    bytes: Vec<u8>,
    timeout: Duration,
) -> Result<String, AgentError> {
    let config = &options.transcribe;
    let (_, ext) = asset_target(asset)?;
    let filename = format!("audio.{ext}");
    let part = Part::bytes(bytes)
        .file_name(filename)
        .mime_str(audio_mime(&ext))
        .map_err(|_| AgentError::TranscriptionFailed("无法构造转写请求".to_string()))?;
    let mut form = Form::new()
        .text("model", config.model.clone())
        .text("response_format", "text")
        .part("file", part);
    if let Some(language) = &config.language {
        form = form.text("language", language.clone());
    }
    let mut request = client.post(&config.url).timeout(timeout).multipart(form);
    if let Some(bearer) = bearer {
        request = request.header(AUTHORIZATION, bearer.clone());
    }
    let mut response = request.send().await.map_err(http_request_error)?;
    let status = response.status();
    if !status.is_success() {
        return Err(AgentError::TranscriptionFailed(format!(
            "转写服务返回 HTTP {}",
            status.as_u16()
        )));
    }
    let limit = config.max_output_bytes;
    if response
        .content_length()
        .is_some_and(|length| length > limit)
    {
        return Err(AgentError::TranscriptionFailed(format!(
            "转写响应超过 {limit} 字节上限"
        )));
    }
    let limit = usize::try_from(limit).unwrap_or(usize::MAX);
    let mut body = Vec::new();
    loop {
        match response.chunk().await {
            Ok(Some(chunk)) => {
                if body.len().saturating_add(chunk.len()) > limit {
                    return Err(AgentError::TranscriptionFailed(format!(
                        "转写响应超过 {limit} 字节上限"
                    )));
                }
                body.extend_from_slice(&chunk);
            }
            Ok(None) => break,
            Err(_) => {
                return Err(AgentError::TranscriptionFailed(
                    "读取转写响应失败".to_string(),
                ))
            }
        }
    }
    finish_text(body, "转写响应")
}

fn build_http_client() -> Result<reqwest::Client, AgentError> {
    // reqwest 用 rustls-no-provider；装入 ring provider，重复安装忽略。
    #[allow(deprecated)]
    let _ = rustls::crypto::ring::default_provider().install_default();
    reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(Duration::from_secs(10))
        .build()
        .map_err(|_| AgentError::TranscriptionFailed("无法创建转写 HTTP 客户端".to_string()))
}

fn bearer_header(options: &AgentOptions) -> Result<Option<HeaderValue>, AgentError> {
    let config = &options.transcribe;
    let Some(secret_ref) = config.secret() else {
        if config.api_key_file.is_some() || config.api_key_env.is_some() {
            return Err(AgentError::TranscriptionFailed(
                "转写密钥引用配置不合法".to_string(),
            ));
        }
        return Ok(None);
    };
    let secret = secret_ref
        .load()
        .map_err(|_| AgentError::TranscriptionFailed("转写密钥不可用".to_string()))?;
    let raw = std::str::from_utf8(secret.expose())
        .map_err(|_| AgentError::TranscriptionFailed("转写密钥不是合法 UTF-8".to_string()))?;
    let token = raw.trim_end_matches(['\r', '\n']);
    if token.is_empty() {
        return Err(AgentError::TranscriptionFailed("转写密钥为空".to_string()));
    }
    let mut value = HeaderValue::from_str(&format!("Bearer {token}")).map_err(|_| {
        AgentError::TranscriptionFailed("转写密钥不能用于 Authorization 头".to_string())
    })?;
    value.set_sensitive(true);
    Ok(Some(value))
}

fn http_request_error(error: reqwest::Error) -> AgentError {
    let message = if error.is_timeout() {
        "转写请求超时"
    } else if error.is_connect() {
        "无法连接转写服务"
    } else {
        "转写请求失败"
    };
    AgentError::TranscriptionFailed(message.to_string())
}

async fn transcribe_command(
    options: &AgentOptions,
    workspace: &Path,
    audio_path: &Path,
    deadline: tokio::time::Instant,
) -> Result<String, AgentError> {
    let config = &options.transcribe;
    let Some(program) = config.argv.first().filter(|value| !value.is_empty()) else {
        return Err(AgentError::TranscriptionFailed(
            "转写命令 argv 为空".to_string(),
        ));
    };
    let resolved = resolve_program(Path::new(program)).ok_or_else(|| {
        AgentError::TranscriptionFailed(format!("找不到转写命令可执行文件：{program}"))
    })?;
    let timeout = effective_transcribe_timeout(options, deadline)?;
    let command_deadline = tokio::time::Instant::now() + timeout;
    let audio = audio_path.to_string_lossy();
    let workspace_text = workspace.to_string_lossy();
    let expand = |value: &str| {
        value
            .replace("{audio}", &audio)
            .replace("{workspace}", &workspace_text)
    };
    let mut command = tokio::process::Command::new(resolved);
    command.args(config.argv[1..].iter().map(|arg| expand(arg)));
    command
        .current_dir(workspace)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    apply_minimal_env(&mut command, options)?;
    let (mut child, tree) = spawn_with_tree(
        command,
        |err| AgentError::TranscriptionFailed(format!("无法启动转写命令：{err}")),
        |message| AgentError::TranscriptionFailed(format!("转写命令进程控制失败：{message}")),
    )
    .await?;
    let stdout = match child.stdout.take() {
        Some(stdout) => stdout,
        None => {
            tree.kill_and_wait().await;
            return Err(AgentError::TranscriptionFailed(
                "转写命令缺少 stdout 管道".to_string(),
            ));
        }
    };
    let limit = usize::try_from(config.max_output_bytes).unwrap_or(usize::MAX);
    let reader = tokio::spawn(read_limited(stdout, limit));
    let timed_out =
        || AgentError::TranscriptionFailed(format!("转写命令超时（{} ms）", timeout.as_millis()));
    let status = match tokio::time::timeout_at(command_deadline, child.wait()).await {
        Ok(Ok(status)) => {
            // 正常退出也可能留下后台孙进程；先强杀并等待整棵树退出再读输出。
            tree.kill_and_wait().await;
            drop(tree);
            status
        }
        Ok(Err(_)) => {
            tree.kill_and_wait().await;
            return Err(AgentError::TranscriptionFailed(
                "等待转写命令失败".to_string(),
            ));
        }
        Err(_) => {
            tree.terminate_signal().await;
            let _ = child.wait().await;
            tree.wait_for_exit().await;
            drop(tree);
            return Err(timed_out());
        }
    };
    let remaining = command_deadline.saturating_duration_since(tokio::time::Instant::now());
    if remaining.is_zero() {
        return Err(timed_out());
    }
    let (bytes, exceeded) = match tokio::time::timeout(remaining, reader).await {
        Ok(Ok(Ok(read))) => read,
        Ok(_) => {
            return Err(AgentError::TranscriptionFailed(
                "读取转写命令输出失败".to_string(),
            ));
        }
        Err(_) => return Err(timed_out()),
    };
    if !status.success() {
        return Err(AgentError::TranscriptionFailed(format!(
            "转写命令退出码非零：{:?}",
            status.code()
        )));
    }
    if exceeded {
        return Err(AgentError::TranscriptionFailed(format!(
            "转写命令输出超过 {limit} 字节上限"
        )));
    }
    finish_text(bytes, "转写命令输出")
}

async fn read_limited<R: tokio::io::AsyncRead + Unpin>(
    mut reader: R,
    limit: usize,
) -> std::io::Result<(Vec<u8>, bool)> {
    let mut out = Vec::new();
    let mut exceeded = false;
    let mut buf = [0u8; 8192];
    loop {
        let read = reader.read(&mut buf).await?;
        if read == 0 {
            break;
        }
        if out.len().saturating_add(read) > limit {
            exceeded = true;
        }
        if out.len() < limit {
            let take = (limit - out.len()).min(read);
            out.extend_from_slice(&buf[..take]);
        }
    }
    Ok((out, exceeded))
}

fn finish_text(bytes: Vec<u8>, label: &str) -> Result<String, AgentError> {
    let text = String::from_utf8(bytes)
        .map_err(|_| AgentError::TranscriptionFailed(format!("{label}不是合法 UTF-8")))?;
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return Err(AgentError::TranscriptionFailed(format!("{label}为空")));
    }
    Ok(trimmed.to_string())
}

fn audio_mime(ext: &str) -> &'static str {
    match ext {
        "mp3" => "audio/mpeg",
        "m4a" => "audio/mp4",
        "aac" => "audio/aac",
        "wav" => "audio/wav",
        "ogg" => "audio/ogg",
        "flac" => "audio/flac",
        _ => "application/octet-stream",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::kernel::config::AgentDriver;
    use std::path::PathBuf;
    use xxt_core::contract::v2::ManifestSource;

    fn test_asset(bytes: &[u8]) -> ManifestAsset {
        use sha2::{Digest as _, Sha256};
        let digest = Sha256::digest(bytes);
        let sha256: String = digest.iter().map(|byte| format!("{byte:02x}")).collect();
        ManifestAsset {
            id: "a1".to_string(),
            qid: Some("q-1".to_string()),
            child_id: None,
            material_id: None,
            role: AssetRole::Audio,
            option_key: None,
            source: ManifestSource::DirectUrl,
            status: AssetStatus::Materialized,
            filename: Some("secret-original-name.mp3".to_string()),
            mime: Some("audio/mpeg".to_string()),
            bytes: Some(bytes.len() as u64),
            sha256: Some(sha256),
            path: None,
            error: None,
        }
    }

    fn http_options(url: &str, key_file: Option<PathBuf>) -> AgentOptions {
        let mut options = AgentOptions::new(AgentDriver::Command, "unit", 1);
        options.transcribe = crate::kernel::config::TranscribeConfig {
            provider: crate::kernel::config::TranscribeProvider::Http,
            url: url.to_string(),
            model: "whisper-test".to_string(),
            language: None,
            timeout_ms: 5_000,
            max_output_bytes: 1024,
            api_key_env: None,
            api_key_file: key_file,
            argv: vec![],
        };
        options
    }

    fn unique_key_file(tag: &str, content: &str) -> PathBuf {
        let path = std::env::temp_dir().join(format!(
            "xxt-transcribe-unit-{}-{tag}.key",
            std::process::id()
        ));
        let _ = std::fs::remove_file(&path);
        std::fs::write(&path, content).unwrap();
        path
    }

    async fn serve_once(response: Vec<u8>) -> String {
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut buf = [0u8; 2048];
            let _ = socket.read(&mut buf).await;
            let _ = socket.write_all(&response).await;
            let _ = socket.shutdown().await;
        });
        format!("http://{addr}/v1/audio/transcriptions")
    }

    #[tokio::test]
    async fn expired_deadline_fails_immediately_without_request() {
        let bytes = b"ID3-EXPIRED-AUDIO";
        let options = http_options("http://127.0.0.1:1/v1/audio/transcriptions", None);
        let deadline =
            tokio::time::Instant::from_std(std::time::Instant::now() - Duration::from_millis(1));
        let job = TranscribeJob {
            asset: test_asset(bytes),
            audio_path: PathBuf::from("workspace/assets/a.mp3"),
            bytes: bytes.to_vec(),
        };
        let started = tokio::time::Instant::now();
        let err = transcribe_batch(&options, Path::new("workspace"), vec![job], deadline)
            .await
            .unwrap_err();
        assert!(matches!(err, AgentError::TranscriptionFailed(_)), "{err}");
        assert!(
            started.elapsed() < Duration::from_secs(1),
            "过期 deadline 不应发起请求或等待"
        );
    }

    #[tokio::test]
    async fn missing_or_invalid_secret_errors_never_include_secret_value_or_path() {
        let bytes = b"ID3-UNIT-AUDIO";
        let asset = test_asset(bytes);
        let missing = PathBuf::from("/secret/dir/asr-unit.key");
        let options = http_options("http://127.0.0.1:1/v1/audio/transcriptions", Some(missing));
        let err = transcribe_audio(
            &options,
            Path::new("workspace"),
            Path::new("workspace/assets/a.mp3"),
            &asset,
            bytes.to_vec(),
            Duration::from_secs(5),
        )
        .await
        .unwrap_err();
        let message = err.to_string();
        assert!(message.contains("转写密钥不可用"), "{message}");
        assert!(!message.contains("asr-unit.key"), "{message}");
        assert!(!message.contains("/secret"), "{message}");

        let key_file = unique_key_file("invalid-header", "bad\nSECRET-HEADER-VALUE");
        let options = http_options(
            "http://127.0.0.1:1/v1/audio/transcriptions",
            Some(key_file.clone()),
        );
        let err = transcribe_audio(
            &options,
            Path::new("workspace"),
            Path::new("workspace/assets/a.mp3"),
            &asset,
            bytes.to_vec(),
            Duration::from_secs(5),
        )
        .await
        .unwrap_err();
        let message = err.to_string();
        assert!(message.contains("Authorization"), "{message}");
        assert!(!message.contains("SECRET-HEADER-VALUE"), "{message}");
        assert!(!message.contains("bad"), "{message}");
        let _ = std::fs::remove_file(key_file);
    }

    #[tokio::test]
    async fn non_success_error_never_includes_response_body_or_auth_secret() {
        let key_file = unique_key_file("non-2xx", "unit-auth-secret-77\n");
        let response_body = b"SECRET-BODY-LEAK";
        let mut response = format!(
            "HTTP/1.1 500 Internal Server Error\r\nContent-Type: text/plain\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            response_body.len()
        )
        .into_bytes();
        response.extend_from_slice(response_body);
        let url = serve_once(response).await;
        let bytes = b"ID3-UNIT-AUDIO";
        let asset = test_asset(bytes);
        let options = http_options(&url, Some(key_file.clone()));
        let err = transcribe_audio(
            &options,
            Path::new("workspace"),
            Path::new("workspace/assets/a.mp3"),
            &asset,
            bytes.to_vec(),
            Duration::from_secs(5),
        )
        .await
        .unwrap_err();
        let message = err.to_string();
        assert!(message.contains("HTTP 500"), "{message}");
        assert!(!message.contains("SECRET-BODY-LEAK"), "{message}");
        assert!(!message.contains("unit-auth-secret-77"), "{message}");
        let _ = std::fs::remove_file(key_file);
    }
}
