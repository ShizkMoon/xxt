//! 工作区准备、资产落盘与 `out/answers.json` 校验（设计 §5.3、§5.5）。
//!
//! 工作区在 `TempRoot/agent/<profile>/<run>/<attempt-id>/`，目录 0700、文件 0600；
//! 只写任务包需要的字段，不写 claim_token、cookie、API key、objectid 或签名 URL。

#![allow(unsafe_code)] // 平台 FFI 边界，已收敛在本文件最小范围。

use super::error::AgentError;
use crate::kernel::artifact::validate_answers;
use crate::kernel::temp::TempRoot;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest as _, Sha256};
use std::io::{self, Read as _};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};
use xxt_core::contract::v2::{AnswerSet, AssetRole, AssetStatus, ManifestAsset, QuestionSet};
pub const AGENT_TASK_VERSION: &str = "xxt.agent-task/v1";
pub const MAX_ANSWERS_BYTES: u64 = 8 * 1024 * 1024;
pub const ASSETS_DIR: &str = "assets";
pub const TRANSCRIPTS_DIR: &str = "transcripts";
pub const MAX_ASSET_BYTES: u64 = 200 * 1024 * 1024;
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AgentTask {
    pub schema_version: String,
    pub run: String,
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
    pub path: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub transcript: Option<String>,
}
const CLEANUP_RETRY_BUDGET: Duration = Duration::from_secs(2);
const CLEANUP_RETRY_STEP: Duration = Duration::from_millis(15);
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
    pub async fn cleanup(&mut self) -> Result<(), AgentError> {
        cleanup_workspace_async(&self.path).await?;
        self.cleaned = true;
        Ok(())
    }
}
impl Drop for WorkspaceGuard {
    fn drop(&mut self) {
        if !self.cleaned
            && let Err(err) = cleanup_workspace_sync(&self.path)
        {
            tracing::error!(
                error_code = %err.error_code(),
                "工作区兜底清理失败"
            );
        }
    }
}
pub fn create_workspace(
    profile_id: i64,
    run: &str,
    attempt_id: &str,
) -> Result<(PathBuf, WorkspaceGuard), AgentError> {
    let temp = TempRoot::new();
    let path = temp
        .agent_workspace(profile_id, run, attempt_id)
        .map_err(|err| AgentError::workspace(err.to_string()))?;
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
    AgentError::workspace(match code {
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
pub fn write_question_set(workspace: &Path, question_set: &QuestionSet) -> Result<(), AgentError> {
    let bytes = serde_json::to_vec_pretty(question_set)
        .map_err(|err| AgentError::workspace(format!("序列化 question-set 失败：{err}")))?;
    write_private_file(&workspace.join("question-set.json"), &bytes)
}
pub fn write_answer_schema(workspace: &Path, schema: &Value) -> Result<(), AgentError> {
    let bytes = serde_json::to_vec_pretty(schema)
        .map_err(|err| AgentError::workspace(format!("序列化 answer_schema 失败：{err}")))?;
    write_private_file(&workspace.join("answer.schema.json"), &bytes)
}
pub fn write_prompt(workspace: &Path, prompt: &str) -> Result<(), AgentError> {
    write_private_file(&workspace.join("prompt.md"), prompt.as_bytes())
}
pub fn write_task(workspace: &Path, task: &AgentTask) -> Result<(), AgentError> {
    let mut bytes = serde_json::to_vec_pretty(task)
        .map_err(|err| AgentError::workspace(format!("序列化 task.json 失败：{err}")))?;
    bytes.push(b'\n');
    write_private_file(&workspace.join("task.json"), &bytes)
}
/// 资产的 `(sha256, ext)`；sha256 必须是 64 位小写 hex，扩展名是安全 ASCII 字母数字。
pub fn asset_target(asset: &ManifestAsset) -> Result<(String, String), AgentError> {
    let sha256 = asset
        .sha256
        .clone()
        .ok_or_else(|| AgentError::asset("asset-manifest 缺少 sha256"))?;
    if !is_sha256_hex(&sha256) {
        fail! { AgentError::asset("asset-manifest 的 sha256 不是 64 位小写十六进制",) };
    }
    let ext = extension_for(asset);
    if !is_safe_ext(&ext) {
        return Err(AgentError::asset("资产扩展名不合法"));
    }
    Ok((sha256, ext))
}
pub fn write_asset(
    workspace: &Path,
    asset: &ManifestAsset,
    bytes: &[u8],
    ordinal: usize,
) -> Result<AgentTaskAsset, AgentError> {
    if bytes.len() as u64 > MAX_ASSET_BYTES {
        return Err(AgentError::asset("资产超过 200 MiB 上限"));
    }
    let (sha256, ext) = asset_target(asset)?;
    if let Some(expected) = asset.bytes
        && expected != bytes.len() as u64
    {
        return Err(AgentError::asset("资产字节数与 asset-manifest 不一致"));
    }
    let actual = sha256_hex(bytes);
    if actual != sha256 {
        fail! { AgentError::asset("资产内容与 asset-manifest 的 sha256 不一致",) };
    }
    let relative = format!("{ASSETS_DIR}/{sha256}.{ext}");
    let target = workspace.join(ASSETS_DIR).join(format!("{sha256}.{ext}"));
    ensure_inside(workspace, &target)?;
    write_private_file(&target, bytes)?;
    Ok(AgentTaskAsset {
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
pub fn write_transcript(workspace: &Path, sha256: &str, text: &str) -> Result<String, AgentError> {
    if !is_sha256_hex(sha256) {
        fail! { AgentError::workspace("转写文件名 sha256 不是 64 位小写十六进制",) };
    }
    let dir = workspace.join(TRANSCRIPTS_DIR);
    match std::fs::symlink_metadata(&dir) {
        Ok(meta) if meta.file_type().is_symlink() || !meta.is_dir() => {
            return Err(AgentError::workspace("transcripts 不是常规目录"));
        }
        Ok(_) => {}
        Err(err) if err.kind() == io::ErrorKind::NotFound => create_private_dir(&dir)?,
        Err(err) => {
            fail! { AgentError::workspace(format! ("无法读取 transcripts 目录：{err}"),) }
        }
    }
    let target = dir.join(format!("{sha256}.txt"));
    ensure_inside(workspace, &target)?;
    write_private_file(&target, text.as_bytes())?;
    Ok(format!("{TRANSCRIPTS_DIR}/{sha256}.txt"))
}
pub fn ensure_manifest_usable(asset: &ManifestAsset) -> Result<(), AgentError> {
    match asset.status {
        AssetStatus::Materialized => Ok(()),
        AssetStatus::Failed => Err(AgentError::asset("资产清单包含物化失败项")),
    }
}
pub fn validate_answers_output(
    workspace: &Path,
    question_set: &QuestionSet,
    answer_schema: &Value,
) -> Result<AnswerSet, AgentError> {
    let out = workspace.join("out");
    let out_meta =
        std::fs::symlink_metadata(&out).map_err(|_| AgentError::invalid("out 目录不存在"))?;
    if out_meta.file_type().is_symlink() || !out_meta.is_dir() {
        return Err(AgentError::invalid("out 不是常规目录或为符号链接"));
    }
    ensure_inside(workspace, &out)?;
    let mut saw_answers = false;
    let entries = std::fs::read_dir(&out).map_err(|_| AgentError::invalid("无法读取 out 目录"))?;
    for entry in entries {
        let entry = entry.map_err(|_| AgentError::invalid("无法读取 out 目录"))?;
        let name = entry.file_name();
        let name_text = name.to_string_lossy();
        let path = entry.path();
        let meta = std::fs::symlink_metadata(&path)
            .map_err(|_| AgentError::invalid("无法读取 out 条目"))?;
        if meta.file_type().is_symlink() {
            return Err(AgentError::invalid("out 下不允许符号链接"));
        }
        if name_text == "answers.json" {
            if !meta.is_file() {
                return Err(AgentError::invalid("out/answers.json 不是常规文件"));
            }
            saw_answers = true;
        } else if name_text == "attachments" {
            if !meta.is_dir() {
                return Err(AgentError::invalid("out/attachments 不是目录"));
            }
            let children = std::fs::read_dir(&path)
                .map_err(|_| AgentError::invalid("无法读取 out/attachments"))?;
            if children.into_iter().next().is_some() {
                return Err(AgentError::invalid("out/attachments 必须为空"));
            }
        } else {
            return Err(AgentError::invalid("out 下存在未知文件或额外附件"));
        }
    }
    if !saw_answers {
        return Err(AgentError::invalid("缺少 out/answers.json"));
    }
    let answers_path = out.join("answers.json");
    let meta = std::fs::symlink_metadata(&answers_path)
        .map_err(|_| AgentError::invalid("无法读取 out/answers.json"))?;
    if meta.file_type().is_symlink() || !meta.is_file() {
        fail! { AgentError::invalid("out/answers.json 不是常规文件或为符号链接",) };
    }
    if meta.len() > MAX_ANSWERS_BYTES {
        return Err(AgentError::invalid("out/answers.json 超过 8 MiB 上限"));
    }
    ensure_inside(workspace, &answers_path)?;
    let file = std::fs::File::open(&answers_path)
        .map_err(|_| AgentError::invalid("无法打开 out/answers.json"))?;
    let mut bytes = Vec::with_capacity(meta.len().min(MAX_ANSWERS_BYTES) as usize);
    file.take(MAX_ANSWERS_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| AgentError::invalid("读取 out/answers.json 失败"))?;
    if bytes.len() as u64 > MAX_ANSWERS_BYTES {
        return Err(AgentError::invalid("out/answers.json 超过 8 MiB 上限"));
    }
    let text = String::from_utf8(bytes)
        .map_err(|_| AgentError::invalid("out/answers.json 不是合法 UTF-8"))?;
    let value: Value = serde_json::from_str(&text)
        .map_err(|_| AgentError::invalid("out/answers.json 不是合法 JSON"))?;
    let answers: AnswerSet = serde_json::from_value(value.clone())
        .map_err(|_| AgentError::invalid("答案不符合 answer-set 契约"))?;
    validate_answers(question_set, &answers)
        .map_err(|_| AgentError::invalid("答案与 question-set 不一致"))?;
    let validator = jsonschema::validator_for(answer_schema)
        .map_err(|_| AgentError::invalid("answer_schema 无法编译"))?;
    if !validator.is_valid(&value) {
        return Err(AgentError::invalid("答案不符合 answer_schema"));
    }
    Ok(answers)
}
fn extension_for(asset: &ManifestAsset) -> String {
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
    if let Some(path) = &asset.path
        && let Some(ext) = Path::new(path).extension().and_then(|ext| ext.to_str())
        && is_safe_ext(ext)
    {
        return ext.to_ascii_lowercase();
    }
    "bin".to_string()
}
fn ensure_inside(workspace: &Path, path: &Path) -> Result<(), AgentError> {
    let base = workspace
        .canonicalize()
        .map_err(|_| AgentError::workspace("无法规范化工作区路径"))?;
    let target = match path.canonicalize() {
        Ok(target) => target,
        Err(_) => {
            let parent = path
                .parent()
                .ok_or_else(|| AgentError::workspace("工作区子路径没有父目录"))?;
            let name = path
                .file_name()
                .ok_or_else(|| AgentError::workspace("工作区子路径没有文件名"))?;
            parent
                .canonicalize()
                .map_err(|_| AgentError::workspace("无法规范化工作区子路径"))?
                .join(name)
        }
    };
    if target.starts_with(&base) {
        Ok(())
    } else {
        Err(AgentError::invalid("输出路径逃出工作区"))
    }
}
pub(super) fn is_sha256_hex(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
}
fn is_safe_ext(ext: &str) -> bool {
    !ext.is_empty() && ext.len() <= 16 && ext.bytes().all(|byte| byte.is_ascii_alphanumeric())
}
pub(super) fn sha256_hex(bytes: &[u8]) -> String {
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
        .map_err(|err| AgentError::workspace(format!("创建工作区子目录失败：{err}")))?;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700))
        .map_err(|err| AgentError::workspace(format!("设置目录权限失败：{err}")))?;
    Ok(())
}
#[cfg(not(unix))]
fn create_private_dir(path: &Path) -> Result<(), AgentError> {
    std::fs::create_dir_all(path)
        .map_err(|err| AgentError::workspace(format!("创建工作区子目录失败：{err}")))?;
    restrict_path(path)
}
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
        .ok_or_else(|| AgentError::workspace("工作区文件没有父目录"))?;
    let name = path
        .file_name()
        .ok_or_else(|| AgentError::workspace("工作区文件没有文件名"))?;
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
                .map_err(|err| AgentError::workspace(format!("设置文件权限失败：{err}")))?;
        }
        use std::io::Write as _;
        file.write_all(bytes)
            .map_err(|err| AgentError::workspace(format!("写入工作区文件失败：{err}")))?;
        file.flush()
            .map_err(|err| AgentError::workspace(format!("刷新工作区文件失败：{err}")))?;
        drop(file);
        std::fs::rename(&temp, path)
            .map_err(|err| AgentError::workspace(format!("替换工作区文件失败：{err}")))?;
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
        .map_err(|err| AgentError::workspace(format!("创建临时文件失败：{err}")))
}
#[cfg(not(unix))]
fn open_private_temp(path: &Path) -> Result<std::fs::File, AgentError> {
    std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)
        .map_err(|err| AgentError::workspace(format!("创建临时文件失败：{err}")))
}
#[cfg(windows)]
mod win_acl {
    use super::AgentError;
    use std::ffi::c_void;
    use std::os::windows::ffi::OsStrExt as _;
    use std::path::Path;
    use std::ptr;
    type Handle = *mut c_void;
    const TOKEN_QUERY: u32 = 0x0008;
    const TOKEN_USER_CLASS: u32 = 1;
    const ACL_REVISION: u32 = 2;
    const SE_FILE_OBJECT: u32 = 1;
    const DACL_SECURITY_INFORMATION: u32 = 0x0000_0004;
    const PROTECTED_DACL_SECURITY_INFORMATION: u32 = 0x8000_0000;
    const FILE_ALL_ACCESS: u32 = 0x001F_01FF;
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetCurrentProcess() -> Handle;
        fn CloseHandle(handle: Handle) -> i32;
    }
    #[link(name = "advapi32")]
    unsafe extern "system" {
        fn OpenProcessToken(process: Handle, access: u32, token: *mut Handle) -> i32;
        fn GetTokenInformation(t: Handle, c: u32, i: *mut c_void, l: u32, r: *mut u32) -> i32;
        fn GetLengthSid(sid: *mut c_void) -> u32;
        fn InitializeAcl(acl: *mut c_void, len: u32, revision: u32) -> i32;
        fn AddAccessAllowedAce(acl: *mut c_void, rev: u32, mask: u32, sid: *mut c_void) -> i32;
        fn SetNamedSecurityInfoW(
            name: *const u16,
            kind: u32,
            info: u32,
            owner: *mut c_void,
            group: *mut c_void,
            dacl: *mut c_void,
            sacl: *mut c_void,
        ) -> u32;
    }
    fn err_from_last(action: &str) -> AgentError {
        AgentError::workspace(format!("{action}：{}", std::io::Error::last_os_error()))
    }
    fn round_words(bytes: usize) -> usize {
        (bytes + std::mem::size_of::<usize>() - 1) / std::mem::size_of::<usize>()
    }
    pub(super) fn restrict_to_current_user(path: &Path) -> Result<(), AgentError> {
        unsafe {
            let mut token: Handle = ptr::null_mut();
            if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) == 0 {
                return Err(err_from_last("打开当前进程令牌失败"));
            }
            let result = restrict_with_token(token, path);
            CloseHandle(token);
            result
        }
    }
    unsafe fn restrict_with_token(token: Handle, path: &Path) -> Result<(), AgentError> {
        unsafe {
            let mut needed: u32 = 0;
            let _ = GetTokenInformation(token, TOKEN_USER_CLASS, ptr::null_mut(), 0, &mut needed);
            if needed == 0 {
                return Err(err_from_last("读取当前用户 SID 长度失败"));
            }
            let words = round_words(needed as usize);
            let mut token_buffer = vec![0usize; words];
            if GetTokenInformation(
                token,
                TOKEN_USER_CLASS,
                token_buffer.as_mut_ptr() as *mut c_void,
                (words * std::mem::size_of::<usize>()) as u32,
                &mut needed,
            ) == 0
            {
                return Err(err_from_last("读取当前用户 SID 失败"));
            }
            let sid_source = ptr::read_unaligned(token_buffer.as_ptr() as *const *mut c_void);
            if sid_source.is_null() {
                return Err(AgentError::workspace("当前用户 SID 为空"));
            }
            let sid_len = GetLengthSid(sid_source) as usize;
            if sid_len == 0 {
                return Err(AgentError::workspace("当前用户 SID 长度无效"));
            }
            let acl_words = round_words(16 + sid_len + 8);
            let mut acl_buffer = vec![0usize; acl_words];
            let acl = acl_buffer.as_mut_ptr() as *mut c_void;
            let acl_len = (acl_words * std::mem::size_of::<usize>()) as u32;
            if InitializeAcl(acl, acl_len, ACL_REVISION) == 0 {
                return Err(err_from_last("初始化工作区 ACL 失败"));
            }
            if AddAccessAllowedAce(acl, ACL_REVISION, FILE_ALL_ACCESS, sid_source) == 0 {
                return Err(err_from_last("写入工作区 ACL 失败"));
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
                fail! { AgentError::workspace(format! ("限制工作区访问权限失败：{}", std::io::Error::from_raw_os_error(code as i32)),) };
            }
            Ok(())
        }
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
