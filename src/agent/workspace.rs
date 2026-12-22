//! 工作区准备、资产落盘与 `out/answers.json` 校验（设计 §5.3、§5.5）。
//!
//! 工作区在 `TempRoot/agent/<profile>/<run>/<attempt-id>/`，目录 0700、文件 0600；
//! 只写任务包需要的字段，不写 claim_token、cookie、API key、objectid 或签名 URL。

use std::io::{self, Read as _};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest as _, Sha256};
use xxt_core::contract::v2::{
    validate_answers, AnswerSet, AssetRole, AssetStatus, ManifestAsset, QuestionSet,
};

use crate::kernel::temp::TempRoot;

use super::error::AgentError;

/// `task.json` 的版本字符串。
pub const AGENT_TASK_VERSION: &str = "xxt.agent-task/v1";
/// `out/answers.json` 的大小上限（设计 §5.3：8 MiB）。
pub const MAX_ANSWERS_BYTES: u64 = 8 * 1024 * 1024;
/// 资产放在工作区 `assets/` 下。
pub const ASSETS_DIR: &str = "assets";
/// 音频转写文本放在工作区 `transcripts/` 下。
pub const TRANSCRIPTS_DIR: &str = "transcripts";
/// 单个资产的大小上限（设计 §5.3：单文件 200 MiB）。
pub const MAX_ASSET_BYTES: u64 = 200 * 1024 * 1024;

/// `task.json`：`xxt.agent-task/v1`。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AgentTask {
    pub schema_version: String,
    pub run: String,
    /// 截止时间（Unix 秒，已扣掉 30 s 余量）。
    pub deadline: i64,
    pub question_set_digest: String,
    #[serde(default)]
    pub assets: Vec<AgentTaskAsset>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AgentTaskAsset {
    pub id: String,
    pub role: AssetRole,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub qid: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub child_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub option_key: Option<String>,
    pub sha256: String,
    pub bytes: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mime: Option<String>,
    /// 工作区相对路径 `assets/<sha256>.<ext>`。
    pub path: String,
    /// 音频转写文本的工作区相对路径 `transcripts/<sha256>.txt`（仅音频转写成功时出现）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub transcript: Option<String>,
}

/// 工作区显式/兜底清理的有界重试预算与步进（Windows 共享冲突通常几十毫秒内释放）。
const CLEANUP_RETRY_BUDGET: Duration = Duration::from_secs(2);
const CLEANUP_RETRY_STEP: Duration = Duration::from_millis(15);

/// 工作区 RAII 清理器：显式成功后 drop 不再重复删除；失败或提前返回时 drop 仍兜底重试。
pub struct WorkspaceGuard {
    path: PathBuf,
    cleaned: bool,
}

impl WorkspaceGuard {
    pub fn new(path: PathBuf) -> Self {
        Self {
            path,
            cleaned: false,
        }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// 显式异步清理（带退避重试）；成功后在返回前即保证目录已移除。
    pub async fn cleanup(&mut self) -> Result<(), AgentError> {
        cleanup_workspace_async(&self.path).await?;
        self.cleaned = true;
        Ok(())
    }
}

impl Drop for WorkspaceGuard {
    fn drop(&mut self) {
        if !self.cleaned {
            if let Err(err) = cleanup_workspace_sync(&self.path) {
                tracing::error!(
                    error_code = %err.error_code(),
                    "工作区兜底清理失败"
                );
            }
        }
    }
}

/// `TempRoot/agent/<profile_id>/<run>/<attempt_id>/`（目录 0700）。
pub fn create_workspace(
    profile_id: i64,
    run: &str,
    attempt_id: &str,
) -> Result<(PathBuf, WorkspaceGuard), AgentError> {
    let temp = TempRoot::new();
    let path = temp
        .agent_workspace(profile_id, run, attempt_id)
        .map_err(|err| AgentError::Workspace(err.to_string()))?;
    let mut guard = WorkspaceGuard::new(path.clone());
    if let Err(err) = restrict_path(&path) {
        let _ = cleanup_workspace_sync(&guard.path);
        guard.cleaned = true;
        return Err(err);
    }
    create_private_dir(&path.join("out"))?;
    create_private_dir(&path.join(ASSETS_DIR))?;
    Ok((path, guard))
}

async fn cleanup_workspace_async(path: &Path) -> Result<(), AgentError> {
    let began = Instant::now();
    loop {
        match try_cleanup_workspace(path) {
            Ok(()) => return Ok(()),
            Err(err) if is_cleanup_retryable(&err) && began.elapsed() < CLEANUP_RETRY_BUDGET => {
                tokio::time::sleep(CLEANUP_RETRY_STEP).await;
            }
            Err(err) => return Err(cleanup_error(err)),
        }
    }
}

fn cleanup_workspace_sync(path: &Path) -> Result<(), AgentError> {
    let began = Instant::now();
    loop {
        match try_cleanup_workspace(path) {
            Ok(()) => return Ok(()),
            Err(err) if is_cleanup_retryable(&err) && began.elapsed() < CLEANUP_RETRY_BUDGET => {
                std::thread::sleep(CLEANUP_RETRY_STEP);
            }
            Err(err) => return Err(cleanup_error(err)),
        }
    }
}

fn cleanup_error(err: io::Error) -> AgentError {
    let code = err.raw_os_error().map(|code| code.to_string());
    AgentError::Workspace(match code {
        Some(code) => format!("清理工作区失败（操作系统错误 {code}）"),
        None => "清理工作区失败".to_string(),
    })
}

fn is_cleanup_retryable(err: &io::Error) -> bool {
    #[cfg(windows)]
    if matches!(err.raw_os_error(), Some(5 | 32 | 33 | 145 | 183)) {
        return true;
    }
    matches!(
        err.kind(),
        io::ErrorKind::DirectoryNotEmpty
            | io::ErrorKind::PermissionDenied
            | io::ErrorKind::Interrupted
            | io::ErrorKind::WouldBlock
    )
}

fn is_not_empty_error(err: &io::Error) -> bool {
    #[cfg(windows)]
    if err.raw_os_error() == Some(145) {
        return true;
    }
    err.kind() == io::ErrorKind::DirectoryNotEmpty
}

fn try_cleanup_workspace(path: &Path) -> io::Result<()> {
    remove_dir_all_force(path)?;
    let Some(run_dir) = path.parent() else {
        return Ok(());
    };
    match std::fs::remove_dir(run_dir) {
        Ok(()) => {}
        Err(err) if err.kind() == io::ErrorKind::NotFound => {}
        Err(err) if is_not_empty_error(&err) => return Ok(()),
        Err(err) => return Err(err),
    }
    if let Some(profile_dir) = run_dir.parent() {
        match std::fs::remove_dir(profile_dir) {
            Ok(()) => {}
            Err(err) if err.kind() == io::ErrorKind::NotFound || is_not_empty_error(&err) => {}
            Err(err) => return Err(err),
        }
    }
    Ok(())
}

fn remove_dir_all_force(path: &Path) -> io::Result<()> {
    match std::fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_symlink() => std::fs::remove_file(path),
        Ok(meta) if meta.is_dir() => std::fs::remove_dir_all(path),
        Ok(_) => std::fs::remove_file(path),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(err),
    }
}

/// 写入 `question-set.json`。
pub fn write_question_set(workspace: &Path, question_set: &QuestionSet) -> Result<(), AgentError> {
    let bytes = serde_json::to_vec_pretty(question_set)
        .map_err(|err| AgentError::Workspace(format!("序列化 question-set 失败：{err}")))?;
    write_private_file(&workspace.join("question-set.json"), &bytes)
}

/// 写入 `answer.schema.json`。
pub fn write_answer_schema(workspace: &Path, schema: &Value) -> Result<(), AgentError> {
    let bytes = serde_json::to_vec_pretty(schema)
        .map_err(|err| AgentError::Workspace(format!("序列化 answer_schema 失败：{err}")))?;
    write_private_file(&workspace.join("answer.schema.json"), &bytes)
}

/// 写入固定的 `prompt.md`。
pub fn write_prompt(workspace: &Path, prompt: &str) -> Result<(), AgentError> {
    write_private_file(&workspace.join("prompt.md"), prompt.as_bytes())
}

/// 写入 `task.json`。
pub fn write_task(workspace: &Path, task: &AgentTask) -> Result<(), AgentError> {
    let mut bytes = serde_json::to_vec_pretty(task)
        .map_err(|err| AgentError::Workspace(format!("序列化 task.json 失败：{err}")))?;
    bytes.push(b'\n');
    write_private_file(&workspace.join("task.json"), &bytes)
}

/// 资产的 `(sha256, ext)`；sha256 必须是 64 位小写 hex，扩展名是安全 ASCII 字母数字。
pub fn asset_target(asset: &ManifestAsset) -> Result<(String, String), AgentError> {
    let sha256 = asset
        .sha256
        .clone()
        .ok_or_else(|| AgentError::Asset("asset-manifest 缺少 sha256".to_string()))?;
    if !is_sha256_hex(&sha256) {
        return Err(AgentError::Asset(
            "asset-manifest 的 sha256 不是 64 位小写十六进制".to_string(),
        ));
    }
    let ext = extension_for(asset);
    if !is_safe_ext(&ext) {
        return Err(AgentError::Asset("资产扩展名不合法".to_string()));
    }
    Ok((sha256, ext))
}

/// 校验字节长度与 sha256 后写入 `assets/<sha256>.<ext>`，返回工作区相对路径。
pub fn write_asset(
    workspace: &Path,
    asset: &ManifestAsset,
    bytes: &[u8],
    ordinal: usize,
) -> Result<AgentTaskAsset, AgentError> {
    if bytes.len() as u64 > MAX_ASSET_BYTES {
        return Err(AgentError::Asset("资产超过 200 MiB 上限".to_string()));
    }
    let (sha256, ext) = asset_target(asset)?;
    if let Some(expected) = asset.bytes {
        if expected != bytes.len() as u64 {
            return Err(AgentError::Asset(
                "资产字节数与 asset-manifest 不一致".to_string(),
            ));
        }
    }
    let actual = sha256_hex(bytes);
    if actual != sha256 {
        return Err(AgentError::Asset(
            "资产内容与 asset-manifest 的 sha256 不一致".to_string(),
        ));
    }
    let relative = format!("{ASSETS_DIR}/{sha256}.{ext}");
    let target = workspace.join(ASSETS_DIR).join(format!("{sha256}.{ext}"));
    ensure_inside(workspace, &target)?;
    write_private_file(&target, bytes)?;
    Ok(AgentTaskAsset {
        // manifest 的 asset.id 在 study 中可能是平台 data_id；工作区只留不含平台标识的序号。
        id: format!("asset-{}", ordinal + 1),
        role: asset.role,
        qid: asset.qid.clone(),
        child_id: asset.child_id.clone(),
        option_key: asset.option_key.clone(),
        sha256,
        bytes: bytes.len() as u64,
        mime: asset.mime.clone(),
        path: relative,
        transcript: None,
    })
}

/// 在 `transcripts/<sha256>.txt` 写入转写文本（0600 / 当前用户 ACL），返回工作区相对路径。
pub fn write_transcript(workspace: &Path, sha256: &str, text: &str) -> Result<String, AgentError> {
    if !is_sha256_hex(sha256) {
        return Err(AgentError::Workspace(
            "转写文件名 sha256 不是 64 位小写十六进制".to_string(),
        ));
    }
    let dir = workspace.join(TRANSCRIPTS_DIR);
    match std::fs::symlink_metadata(&dir) {
        Ok(meta) if meta.file_type().is_symlink() || !meta.is_dir() => {
            return Err(AgentError::Workspace(
                "transcripts 不是常规目录".to_string(),
            ));
        }
        Ok(_) => {}
        Err(err) if err.kind() == io::ErrorKind::NotFound => create_private_dir(&dir)?,
        Err(err) => {
            return Err(AgentError::Workspace(format!(
                "无法读取 transcripts 目录：{err}"
            )))
        }
    }
    let target = dir.join(format!("{sha256}.txt"));
    ensure_inside(workspace, &target)?;
    write_private_file(&target, text.as_bytes())?;
    Ok(format!("{TRANSCRIPTS_DIR}/{sha256}.txt"))
}

/// 拒绝 manifest 中失败的资产；应由调用方在复制前列出。
pub fn ensure_manifest_usable(asset: &ManifestAsset) -> Result<(), AgentError> {
    match asset.status {
        AssetStatus::Materialized => Ok(()),
        AssetStatus::Failed => Err(AgentError::Asset("资产清单包含物化失败项".to_string())),
    }
}

/// 读取并校验 `out/answers.json`：常规文件、非符号链接、≤8 MiB、UTF-8、契约与 schema 一致。
pub fn validate_answers_output(
    workspace: &Path,
    question_set: &QuestionSet,
    answer_schema: &Value,
) -> Result<AnswerSet, AgentError> {
    let out = workspace.join("out");
    let out_meta = std::fs::symlink_metadata(&out)
        .map_err(|_| AgentError::InvalidAnswers("out 目录不存在".to_string()))?;
    if out_meta.file_type().is_symlink() || !out_meta.is_dir() {
        return Err(AgentError::InvalidAnswers(
            "out 不是常规目录或为符号链接".to_string(),
        ));
    }
    ensure_inside(workspace, &out)?;

    let mut saw_answers = false;
    let entries = std::fs::read_dir(&out)
        .map_err(|_| AgentError::InvalidAnswers("无法读取 out 目录".to_string()))?;
    for entry in entries {
        let entry =
            entry.map_err(|_| AgentError::InvalidAnswers("无法读取 out 目录".to_string()))?;
        let name = entry.file_name();
        let name_text = name.to_string_lossy();
        let path = entry.path();
        let meta = std::fs::symlink_metadata(&path)
            .map_err(|_| AgentError::InvalidAnswers("无法读取 out 条目".to_string()))?;
        if meta.file_type().is_symlink() {
            return Err(AgentError::InvalidAnswers(
                "out 下不允许符号链接".to_string(),
            ));
        }
        if name_text == "answers.json" {
            if !meta.is_file() {
                return Err(AgentError::InvalidAnswers(
                    "out/answers.json 不是常规文件".to_string(),
                ));
            }
            saw_answers = true;
        } else if name_text == "attachments" {
            if !meta.is_dir() {
                return Err(AgentError::InvalidAnswers(
                    "out/attachments 不是目录".to_string(),
                ));
            }
            let children = std::fs::read_dir(&path)
                .map_err(|_| AgentError::InvalidAnswers("无法读取 out/attachments".to_string()))?;
            if children.into_iter().next().is_some() {
                return Err(AgentError::InvalidAnswers(
                    "out/attachments 必须为空".to_string(),
                ));
            }
        } else {
            return Err(AgentError::InvalidAnswers(
                "out 下存在未知文件或额外附件".to_string(),
            ));
        }
    }
    if !saw_answers {
        return Err(AgentError::InvalidAnswers(
            "缺少 out/answers.json".to_string(),
        ));
    }

    let answers_path = out.join("answers.json");
    let meta = std::fs::symlink_metadata(&answers_path)
        .map_err(|_| AgentError::InvalidAnswers("无法读取 out/answers.json".to_string()))?;
    if meta.file_type().is_symlink() || !meta.is_file() {
        return Err(AgentError::InvalidAnswers(
            "out/answers.json 不是常规文件或为符号链接".to_string(),
        ));
    }
    if meta.len() > MAX_ANSWERS_BYTES {
        return Err(AgentError::InvalidAnswers(
            "out/answers.json 超过 8 MiB 上限".to_string(),
        ));
    }
    ensure_inside(workspace, &answers_path)?;

    let file = std::fs::File::open(&answers_path)
        .map_err(|_| AgentError::InvalidAnswers("无法打开 out/answers.json".to_string()))?;
    let mut bytes = Vec::with_capacity(meta.len().min(MAX_ANSWERS_BYTES) as usize);
    file.take(MAX_ANSWERS_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| AgentError::InvalidAnswers("读取 out/answers.json 失败".to_string()))?;
    if bytes.len() as u64 > MAX_ANSWERS_BYTES {
        return Err(AgentError::InvalidAnswers(
            "out/answers.json 超过 8 MiB 上限".to_string(),
        ));
    }
    let text = String::from_utf8(bytes)
        .map_err(|_| AgentError::InvalidAnswers("out/answers.json 不是合法 UTF-8".to_string()))?;
    let value: Value = serde_json::from_str(&text)
        .map_err(|_| AgentError::InvalidAnswers("out/answers.json 不是合法 JSON".to_string()))?;
    let answers: AnswerSet = serde_json::from_value(value.clone())
        .map_err(|_| AgentError::InvalidAnswers("答案不符合 answer-set 契约".to_string()))?;
    validate_answers(question_set, &answers)
        .map_err(|_| AgentError::InvalidAnswers("答案与 question-set 不一致".to_string()))?;

    let validator = jsonschema::validator_for(answer_schema)
        .map_err(|_| AgentError::InvalidAnswers("answer_schema 无法编译".to_string()))?;
    if !validator.is_valid(&value) {
        return Err(AgentError::InvalidAnswers(
            "答案不符合 answer_schema".to_string(),
        ));
    }
    Ok(answers)
}

fn extension_for(asset: &ManifestAsset) -> String {
    // 优先按 mime 决定扩展名；manifest 的 path 仅在 mime 缺省时兜底（远程 path 不可信）。
    if let Some(mime) = &asset.mime {
        let base = mime
            .split(';')
            .next()
            .unwrap_or("")
            .trim()
            .to_ascii_lowercase();
        if let Some(ext) = match base.as_str() {
            "image/png" => Some("png"),
            "image/jpeg" | "image/jpg" => Some("jpg"),
            "image/gif" => Some("gif"),
            "image/webp" => Some("webp"),
            "image/bmp" => Some("bmp"),
            "audio/mpeg" | "audio/mp3" => Some("mp3"),
            "audio/mp4" | "audio/m4a" => Some("m4a"),
            "audio/aac" => Some("aac"),
            "audio/wav" | "audio/x-wav" => Some("wav"),
            "audio/ogg" => Some("ogg"),
            "audio/flac" => Some("flac"),
            _ => None,
        } {
            return ext.to_string();
        }
    }
    if let Some(path) = &asset.path {
        if let Some(ext) = Path::new(path).extension().and_then(|ext| ext.to_str()) {
            if is_safe_ext(ext) {
                return ext.to_ascii_lowercase();
            }
        }
    }
    "bin".to_string()
}

fn ensure_inside(workspace: &Path, path: &Path) -> Result<(), AgentError> {
    let base = workspace
        .canonicalize()
        .map_err(|_| AgentError::Workspace("无法规范化工作区路径".to_string()))?;
    let target = match path.canonicalize() {
        Ok(target) => target,
        Err(_) => {
            let parent = path
                .parent()
                .ok_or_else(|| AgentError::Workspace("工作区子路径没有父目录".to_string()))?;
            let name = path
                .file_name()
                .ok_or_else(|| AgentError::Workspace("工作区子路径没有文件名".to_string()))?;
            parent
                .canonicalize()
                .map_err(|_| AgentError::Workspace("无法规范化工作区子路径".to_string()))?
                .join(name)
        }
    };
    if target.starts_with(&base) {
        Ok(())
    } else {
        Err(AgentError::InvalidAnswers("输出路径逃出工作区".to_string()))
    }
}

fn is_sha256_hex(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
}

fn is_safe_ext(ext: &str) -> bool {
    !ext.is_empty() && ext.len() <= 16 && ext.bytes().all(|byte| byte.is_ascii_alphanumeric())
}

fn sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    let mut out = String::with_capacity(digest.len() * 2);
    for byte in digest {
        use std::fmt::Write as _;
        let _ = write!(out, "{byte:02x}");
    }
    out
}

#[cfg(unix)]
fn create_private_dir(path: &Path) -> Result<(), AgentError> {
    use std::os::unix::fs::PermissionsExt as _;
    std::fs::create_dir_all(path)
        .map_err(|err| AgentError::Workspace(format!("创建工作区子目录失败：{err}")))?;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700))
        .map_err(|err| AgentError::Workspace(format!("设置目录权限失败：{err}")))?;
    Ok(())
}

#[cfg(not(unix))]
fn create_private_dir(path: &Path) -> Result<(), AgentError> {
    std::fs::create_dir_all(path)
        .map_err(|err| AgentError::Workspace(format!("创建工作区子目录失败：{err}")))?;
    restrict_path(path)
}

/// Unix 上目录/文件权限由 mode 位约束；Windows 上在创建后立即写入仅当前用户可访问的
/// 受保护 DACL（父目录先收紧，子文件再收紧，避免继承其他用户 ACE）。
#[cfg(unix)]
fn restrict_path(_path: &Path) -> Result<(), AgentError> {
    Ok(())
}

#[cfg(windows)]
fn restrict_path(path: &Path) -> Result<(), AgentError> {
    win_acl::restrict_to_current_user(path)
}

fn write_private_file(path: &Path, bytes: &[u8]) -> Result<(), AgentError> {
    static TEMP_SEQ: AtomicU64 = AtomicU64::new(0);
    let parent = path
        .parent()
        .ok_or_else(|| AgentError::Workspace("工作区文件没有父目录".to_string()))?;
    let name = path
        .file_name()
        .ok_or_else(|| AgentError::Workspace("工作区文件没有文件名".to_string()))?;
    let temp = parent.join(format!(
        ".{}.tmp-{}-{}",
        name.to_string_lossy(),
        std::process::id(),
        TEMP_SEQ.fetch_add(1, Ordering::Relaxed)
    ));
    let result = (|| -> Result<(), AgentError> {
        let mut file = open_private_temp(&temp)?;
        #[cfg(windows)]
        restrict_path(&temp)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            std::fs::set_permissions(&temp, std::fs::Permissions::from_mode(0o600))
                .map_err(|err| AgentError::Workspace(format!("设置文件权限失败：{err}")))?;
        }
        use std::io::Write as _;
        file.write_all(bytes)
            .map_err(|err| AgentError::Workspace(format!("写入工作区文件失败：{err}")))?;
        file.flush()
            .map_err(|err| AgentError::Workspace(format!("刷新工作区文件失败：{err}")))?;
        drop(file);
        std::fs::rename(&temp, path)
            .map_err(|err| AgentError::Workspace(format!("替换工作区文件失败：{err}")))?;
        Ok(())
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&temp);
    }
    result
}

#[cfg(unix)]
fn open_private_temp(path: &Path) -> Result<std::fs::File, AgentError> {
    use std::os::unix::fs::OpenOptionsExt as _;
    std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)
        .map_err(|err| AgentError::Workspace(format!("创建临时文件失败：{err}")))
}

#[cfg(not(unix))]
fn open_private_temp(path: &Path) -> Result<std::fs::File, AgentError> {
    std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)
        .map_err(|err| AgentError::Workspace(format!("创建临时文件失败：{err}")))
}

#[cfg(windows)]
mod win_acl {
    use std::ffi::c_void;
    use std::os::windows::ffi::OsStrExt as _;
    use std::path::Path;
    use std::ptr;

    use super::AgentError;

    type Handle = *mut c_void;

    const TOKEN_QUERY: u32 = 0x0008;
    const TOKEN_USER_CLASS: u32 = 1;
    const ACL_REVISION: u32 = 2;
    const SE_FILE_OBJECT: u32 = 1;
    const DACL_SECURITY_INFORMATION: u32 = 0x0000_0004;
    const PROTECTED_DACL_SECURITY_INFORMATION: u32 = 0x8000_0000;
    const FILE_ALL_ACCESS: u32 = 0x001F_01FF;

    #[link(name = "kernel32")]
    extern "system" {
        fn GetCurrentProcess() -> Handle;
        fn CloseHandle(handle: Handle) -> i32;
    }

    #[link(name = "advapi32")]
    extern "system" {
        fn OpenProcessToken(process: Handle, access: u32, token: *mut Handle) -> i32;
        fn GetTokenInformation(
            token: Handle,
            info_class: u32,
            info: *mut c_void,
            len: u32,
            ret_len: *mut u32,
        ) -> i32;
        fn GetLengthSid(sid: *mut c_void) -> u32;
        fn InitializeAcl(acl: *mut c_void, len: u32, revision: u32) -> i32;
        fn AddAccessAllowedAce(acl: *mut c_void, revision: u32, mask: u32, sid: *mut c_void)
            -> i32;
        fn SetNamedSecurityInfoW(
            object_name: *const u16,
            object_type: u32,
            security_info: u32,
            owner: *mut c_void,
            group: *mut c_void,
            dacl: *mut c_void,
            sacl: *mut c_void,
        ) -> u32;
    }

    pub(super) fn restrict_to_current_user(path: &Path) -> Result<(), AgentError> {
        unsafe {
            let mut token: Handle = ptr::null_mut();
            if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) == 0 {
                return Err(AgentError::Workspace(format!(
                    "打开当前进程令牌失败：{}",
                    std::io::Error::last_os_error()
                )));
            }
            let result = restrict_with_token(token, path);
            CloseHandle(token);
            result
        }
    }

    unsafe fn restrict_with_token(token: Handle, path: &Path) -> Result<(), AgentError> {
        let mut needed: u32 = 0;
        let _ = GetTokenInformation(token, TOKEN_USER_CLASS, ptr::null_mut(), 0, &mut needed);
        if needed == 0 {
            return Err(AgentError::Workspace(format!(
                "读取当前用户 SID 长度失败：{}",
                std::io::Error::last_os_error()
            )));
        }
        let words =
            (needed as usize + std::mem::size_of::<usize>() - 1) / std::mem::size_of::<usize>();
        let mut token_buffer = vec![0usize; words];
        if GetTokenInformation(
            token,
            TOKEN_USER_CLASS,
            token_buffer.as_mut_ptr() as *mut c_void,
            (words * std::mem::size_of::<usize>()) as u32,
            &mut needed,
        ) == 0
        {
            return Err(AgentError::Workspace(format!(
                "读取当前用户 SID 失败：{}",
                std::io::Error::last_os_error()
            )));
        }
        // TOKEN_USER 首字段是 PSID；按未对齐读取以兼容不同字长。
        let sid_source = ptr::read_unaligned(token_buffer.as_ptr() as *const *mut c_void);
        if sid_source.is_null() {
            return Err(AgentError::Workspace("当前用户 SID 为空".to_string()));
        }
        let sid_len = GetLengthSid(sid_source) as usize;
        if sid_len == 0 {
            return Err(AgentError::Workspace("当前用户 SID 长度无效".to_string()));
        }
        let sid_words = (sid_len + std::mem::size_of::<usize>() - 1) / std::mem::size_of::<usize>();
        let mut sid_buffer = vec![0usize; sid_words];
        ptr::copy_nonoverlapping(
            sid_source as *const u8,
            sid_buffer.as_mut_ptr() as *mut u8,
            sid_len,
        );
        let sid = sid_buffer.as_mut_ptr() as *mut c_void;

        // ACL 头至少 8 字节，ACCESS_ALLOWED_ACE 固定头 8 字节，随后是 SID。
        let acl_bytes = 8 + 8 + sid_len + 8;
        let acl_words =
            (acl_bytes + std::mem::size_of::<usize>() - 1) / std::mem::size_of::<usize>();
        let mut acl_buffer = vec![0usize; acl_words];
        let acl = acl_buffer.as_mut_ptr() as *mut c_void;
        let acl_len = (acl_words * std::mem::size_of::<usize>()) as u32;
        if InitializeAcl(acl, acl_len, ACL_REVISION) == 0 {
            return Err(AgentError::Workspace(format!(
                "初始化工作区 ACL 失败：{}",
                std::io::Error::last_os_error()
            )));
        }
        if AddAccessAllowedAce(acl, ACL_REVISION, FILE_ALL_ACCESS, sid) == 0 {
            return Err(AgentError::Workspace(format!(
                "写入工作区 ACL 失败：{}",
                std::io::Error::last_os_error()
            )));
        }
        let wide: Vec<u16> = path
            .as_os_str()
            .encode_wide()
            .chain(std::iter::once(0))
            .collect();
        let code = SetNamedSecurityInfoW(
            wide.as_ptr(),
            SE_FILE_OBJECT,
            DACL_SECURITY_INFORMATION | PROTECTED_DACL_SECURITY_INFORMATION,
            ptr::null_mut(),
            ptr::null_mut(),
            acl,
            ptr::null_mut(),
        );
        if code != 0 {
            return Err(AgentError::Workspace(format!(
                "限制工作区访问权限失败：{}",
                std::io::Error::from_raw_os_error(code as i32)
            )));
        }
        Ok(())
    }
}

#[cfg(test)]
mod private_file_tests {
    use super::*;

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "xxt-workspace-private-{}-{tag}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn temp_entries(dir: &Path) -> Vec<String> {
        let mut names: Vec<String> = std::fs::read_dir(dir)
            .unwrap()
            .filter_map(|entry| entry.ok())
            .map(|entry| entry.file_name().to_string_lossy().to_string())
            .collect();
        names.sort();
        names
    }

    #[test]
    fn overwrite_replaces_existing_file_atomically() {
        let dir = temp_dir("overwrite");
        let target = dir.join("task.json");
        write_private_file(&target, b"old-content").unwrap();
        write_private_file(&target, b"new-content").unwrap();
        assert_eq!(std::fs::read(&target).unwrap(), b"new-content");
        assert_eq!(temp_entries(&dir), vec!["task.json".to_string()]);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn failed_write_removes_temp_and_keeps_existing_target() {
        let dir = temp_dir("cleanup");
        let target = dir.join("task.json");
        std::fs::create_dir(&target).unwrap();
        let err = write_private_file(&target, b"payload").unwrap_err();
        assert!(matches!(err, AgentError::Workspace(_)));
        assert!(target.is_dir(), "目标不应被破坏");
        assert_eq!(temp_entries(&dir), vec!["task.json".to_string()]);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[cfg(unix)]
    #[test]
    fn overwrite_enforces_private_mode() {
        use std::os::unix::fs::PermissionsExt as _;
        let dir = temp_dir("mode");
        let target = dir.join("task.json");
        std::fs::write(&target, b"wide").unwrap();
        std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o644)).unwrap();
        write_private_file(&target, b"private").unwrap();
        let mode = std::fs::metadata(&target).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
        assert_eq!(std::fs::read(&target).unwrap(), b"private");
        assert_eq!(temp_entries(&dir), vec!["task.json".to_string()]);
        let _ = std::fs::remove_dir_all(dir);
    }
}
