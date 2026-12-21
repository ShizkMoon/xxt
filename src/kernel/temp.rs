//! TempRoot：固定 `<系统临时目录>/xxt`（设计 §5.5）。
//!
//! 不设应用级覆盖（设计明确删掉环境变量覆盖口径）：根由
//! `std::env::temp_dir()` 决定，保证同机 CLI 与 serve 看到同一棵目录树。子目录约定：
//!
//! - `assets/<scope>/`：内容寻址资产与挑战图；`<scope>` 是 profile id，首登放 `_login`。
//! - `staging/<profile>/`：上传临时，按 profile 隔离。
//! - `agent/<profile>/<run>/<attempt>/`：本地 Agent 工作区；残留固定 24 h TTL。
//!
//! 保护集（未消费 challenge 引用的 blob、非终态 run checkpoint 引用的 blob、活跃
//! `write_intents` 引用的 blob、有效 `study claim` 工作区）由调用方以 `protect` 传入；
//! 这里只做路径、权限与按时间的清理，不做策略判断。Unix 目录 0700；Windows 用用户 Temp 的 ACL。

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, UNIX_EPOCH};

/// 临时根在系统临时目录下的固定名字。
pub const ROOT_NAME: &str = "xxt";

/// 无 profile 的首登资产 scope。
pub const LOGIN_SCOPE: &str = "_login";

/// Agent 残留工作区的固定 TTL（秒），不受 `temp clean --older-than` 影响。
pub const AGENT_TTL_SECS: i64 = 24 * 60 * 60;

const ASSETS: &str = "assets";
const STAGING: &str = "staging";
const AGENT: &str = "agent";
const BASE_SUBDIRS: [&str; 3] = [ASSETS, STAGING, AGENT];

/// TempRoot 的失败归类。错误消息不含 token 或路径以外的敏感内容。
#[derive(Debug, thiserror::Error)]
pub enum TempError {
    #[error("临时目录操作失败（{path}）：{source}")]
    Io {
        path: String,
        #[source]
        source: std::io::Error,
    },
    #[error("不安全的路径组件：{0}")]
    UnsafeComponent(String),
    #[error("无效的参数：{0}")]
    InvalidArgument(String),
}

/// 一次清理的结果。`removed` 是删掉的（或 `dry_run` 时将要删的）文件与工作区目录。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CleanReport {
    pub removed: Vec<PathBuf>,
    pub bytes: u64,
    pub dry_run: bool,
}

/// 一个临时根。生产入口只有 [`TempRoot::new`]；根不可由环境变量或配置覆盖。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TempRoot {
    root: PathBuf,
}

impl Default for TempRoot {
    fn default() -> Self {
        Self::new()
    }
}

impl TempRoot {
    /// 系统临时目录下的 `xxt`。不读任何应用级环境变量。
    pub fn new() -> Self {
        Self {
            root: std::env::temp_dir().join(ROOT_NAME),
        }
    }

    /// 测试注入任意根；只在 `cfg(test)` 下存在，不进公开 API。
    #[cfg(test)]
    fn at(root: impl Into<PathBuf>) -> Self {
        Self { root: root.into() }
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    /// 建出根与 `assets` / `staging` / `agent` 三个基础子目录，并复核 0700；幂等。
    pub fn ensure(&self) -> Result<(), TempError> {
        ensure_dir(&self.root)?;
        for name in BASE_SUBDIRS {
            ensure_dir(&self.root.join(name))?;
        }
        Ok(())
    }

    pub fn assets_dir(&self) -> Result<PathBuf, TempError> {
        self.subdir(&[ASSETS])
    }

    pub fn staging_dir(&self) -> Result<PathBuf, TempError> {
        self.subdir(&[STAGING])
    }

    pub fn agent_dir(&self) -> Result<PathBuf, TempError> {
        self.subdir(&[AGENT])
    }

    /// `assets/<scope>`：`Some(profile_id)` 或 `None` 对应的 `_login`。
    pub fn asset_scope_dir(&self, profile_id: Option<i64>) -> Result<PathBuf, TempError> {
        let scope = scope_component(profile_id)?;
        self.subdir(&[ASSETS, &scope])
    }

    /// `staging/<profile>`。
    pub fn staging_scope_dir(&self, profile_id: i64) -> Result<PathBuf, TempError> {
        let scope = profile_component(profile_id)?;
        self.subdir(&[STAGING, &scope])
    }

    /// CAS 路径 `assets/<scope>/<sha256>.<ext>`。只做形态校验，不建目录。
    pub fn asset_path(
        &self,
        profile_id: Option<i64>,
        sha256: &str,
        ext: &str,
    ) -> Result<PathBuf, TempError> {
        let scope = scope_component(profile_id)?;
        if !is_sha256_hex(sha256) {
            return Err(TempError::InvalidArgument(format!(
                "sha256 必须是 64 位小写 hex：{sha256}"
            )));
        }
        if !is_safe_ext(ext) {
            return Err(TempError::InvalidArgument(format!("扩展名不合法：{ext}")));
        }
        Ok(self
            .root
            .join(ASSETS)
            .join(scope)
            .join(format!("{sha256}.{ext}")))
    }

    /// 上传暂存路径 `staging/<profile>/<name>`；`name` 必须是单个安全组件。
    pub fn staging_path(&self, profile_id: i64, name: &str) -> Result<PathBuf, TempError> {
        let scope = profile_component(profile_id)?;
        let name = safe_component(name)?;
        Ok(self.root.join(STAGING).join(scope).join(name))
    }

    /// 建出并返回本地 Agent 工作区 `agent/<profile>/<run>/<attempt>`。
    ///
    /// `run_id` 与 `attempt_id` 各是单个安全组件；`attempt_id` 用 [`new_attempt_id`]
    /// 独立随机生成，不由 token 派生。
    pub fn agent_workspace(
        &self,
        profile_id: i64,
        run_id: &str,
        attempt_id: &str,
    ) -> Result<PathBuf, TempError> {
        let scope = profile_component(profile_id)?;
        let run = safe_component(run_id)?;
        let attempt = safe_component(attempt_id)?;
        self.subdir(&[AGENT, &scope, &run, &attempt])
    }

    /// 清理 `assets/` 与 `staging/` 中 `mtime < now - older_than_secs` 的文件；`agent/` 不参与
    /// （它的残留走固定 24 h TTL 的 [`TempRoot::clean_agent`]）。
    ///
    /// `protect` 里的路径及其子树跳过；符号链接一律不跟随、不删除；文件清空后的子目录一并
    /// 删掉。`dry_run` 只报告，不动盘。
    pub fn clean(
        &self,
        now: i64,
        older_than_secs: i64,
        protect: &[PathBuf],
        dry_run: bool,
    ) -> Result<CleanReport, TempError> {
        if older_than_secs < 0 {
            return Err(TempError::InvalidArgument(
                "older_than_secs 不能为负".to_string(),
            ));
        }
        let cutoff = now.saturating_sub(older_than_secs);
        let mut report = CleanReport {
            dry_run,
            ..CleanReport::default()
        };
        for area in [ASSETS, STAGING] {
            let top = self.root.join(area);
            if !is_real_dir(&top)? || is_protected(&top, protect) {
                continue;
            }
            sweep_old_files(&top, cutoff, protect, &mut report)?;
        }
        Ok(report)
    }

    /// 清理 `agent/` 下的残留工作区：`agent/<scope>/<run>/<attempt>` 中最新 mtime 早于
    /// `now - 24 h` 的整棵目录删除（目录自身与内部文件都算 mtime）。
    ///
    /// `protect` 里的工作区（例如有效 `study claim` 持有的）跳过；符号链接不跟随。
    pub fn clean_agent(
        &self,
        now: i64,
        protect: &[PathBuf],
        dry_run: bool,
    ) -> Result<CleanReport, TempError> {
        let cutoff = now.saturating_sub(AGENT_TTL_SECS);
        let mut report = CleanReport {
            dry_run,
            ..CleanReport::default()
        };
        let top = self.root.join(AGENT);
        if !is_real_dir(&top)? || is_protected(&top, protect) {
            return Ok(report);
        }
        for scope in child_dirs(&top)? {
            if is_protected(&scope, protect) {
                continue;
            }
            for run in child_dirs(&scope)? {
                if is_protected(&run, protect) {
                    continue;
                }
                for workspace in child_dirs(&run)? {
                    if is_protected(&workspace, protect) {
                        continue;
                    }
                    let (newest, bytes) = workspace_usage(&workspace)?;
                    if newest >= cutoff {
                        continue;
                    }
                    if dry_run {
                        report.bytes += bytes;
                        report.removed.push(workspace);
                        continue;
                    }
                    if remove_dir_if_exists(&workspace)? {
                        report.bytes += bytes;
                        report.removed.push(workspace);
                    }
                }
                if !dry_run && is_empty_dir(&run)? {
                    remove_empty_dir_if_exists(&run)?;
                }
            }
            if !dry_run && is_empty_dir(&scope)? {
                remove_empty_dir_if_exists(&scope)?;
            }
        }
        Ok(report)
    }

    fn subdir(&self, parts: &[&str]) -> Result<PathBuf, TempError> {
        ensure_dir(&self.root)?;
        let mut path = self.root.clone();
        for part in parts {
            path.push(part);
            ensure_dir(&path)?;
        }
        Ok(path)
    }
}

/// 128 位随机 attempt id（32 位小写 hex），与 token 无关。
pub fn new_attempt_id() -> String {
    crate::kernel::random_hex(16)
}

fn scope_component(profile_id: Option<i64>) -> Result<String, TempError> {
    match profile_id {
        Some(id) => profile_component(id),
        None => Ok(LOGIN_SCOPE.to_string()),
    }
}

fn profile_component(profile_id: i64) -> Result<String, TempError> {
    if profile_id <= 0 {
        return Err(TempError::InvalidArgument(format!(
            "profile_id 必须为正：{profile_id}"
        )));
    }
    Ok(profile_id.to_string())
}

/// 单个路径组件：非空、至多 128 字节、只含 `A-Za-z0-9._-`，且不是 `.` / `..`。
fn safe_component(raw: &str) -> Result<String, TempError> {
    let valid = !raw.is_empty()
        && raw.len() <= 128
        && raw != "."
        && raw != ".."
        && raw
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.'));
    if valid {
        Ok(raw.to_owned())
    } else {
        Err(TempError::UnsafeComponent(raw.to_owned()))
    }
}

fn is_sha256_hex(raw: &str) -> bool {
    raw.len() == 64
        && raw
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

fn is_safe_ext(raw: &str) -> bool {
    !raw.is_empty() && raw.len() <= 16 && raw.bytes().all(|byte| byte.is_ascii_alphanumeric())
}

fn is_protected(path: &Path, protect: &[PathBuf]) -> bool {
    protect
        .iter()
        .any(|protected| path == protected || path.starts_with(protected))
}

fn io_error(path: &Path, source: std::io::Error) -> TempError {
    TempError::Io {
        path: path.display().to_string(),
        source,
    }
}

/// 建目录并复核 0700（Unix）；Windows 依赖用户 Temp 的 ACL。
fn ensure_dir(path: &Path) -> Result<(), TempError> {
    std::fs::create_dir_all(path).map_err(|source| io_error(path, source))?;
    set_private_dir(path)
}

#[cfg(unix)]
fn set_private_dir(path: &Path) -> Result<(), TempError> {
    use std::os::unix::fs::PermissionsExt as _;

    let meta = std::fs::symlink_metadata(path).map_err(|source| io_error(path, source))?;
    if meta.permissions().mode() & 0o777 != 0o700 {
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700))
            .map_err(|source| io_error(path, source))?;
    }
    Ok(())
}

#[cfg(not(unix))]
fn set_private_dir(_path: &Path) -> Result<(), TempError> {
    Ok(())
}

/// 顶层子目录存在且是真实目录（不是符号链接）。
fn is_real_dir(path: &Path) -> Result<bool, TempError> {
    match std::fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_symlink() => {
            tracing::warn!(path = %path.display(), "清理跳过符号链接目录");
            Ok(false)
        }
        Ok(meta) => Ok(meta.is_dir()),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(err) => Err(io_error(path, err)),
    }
}

fn mtime_secs(meta: &std::fs::Metadata) -> i64 {
    meta.modified()
        .ok()
        .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
        .map(|elapsed| elapsed.as_secs() as i64)
        .unwrap_or(0)
}

fn sweep_old_files(
    dir: &Path,
    cutoff: i64,
    protect: &[PathBuf],
    report: &mut CleanReport,
) -> Result<(), TempError> {
    let entries = match std::fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(err) => return Err(io_error(dir, err)),
    };
    for entry in entries {
        let entry = entry.map_err(|err| io_error(dir, err))?;
        let path = entry.path();
        if is_protected(&path, protect) {
            continue;
        }
        let meta = match entry.metadata() {
            Ok(meta) => meta,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => continue,
            Err(err) => return Err(io_error(&path, err)),
        };
        let file_type = meta.file_type();
        if file_type.is_symlink() {
            continue;
        }
        if file_type.is_dir() {
            let old_dir = mtime_secs(&meta) < cutoff;
            sweep_old_files(&path, cutoff, protect, report)?;
            if !report.dry_run && old_dir {
                // 只做原子的空目录删除：并发写入刚建的文件/目录不会被递归删除；
                // 目录自身 mtime 不够旧（刚创建）也不删，避免与上传/下载路径竞争。
                remove_empty_dir_if_exists(&path)?;
            }
            continue;
        }
        if !file_type.is_file() {
            continue;
        }
        if mtime_secs(&meta) >= cutoff {
            continue;
        }
        if report.dry_run {
            report.bytes += meta.len();
            report.removed.push(path);
            continue;
        }
        if remove_file_if_exists(&path)? {
            report.bytes += meta.len();
            report.removed.push(path);
        }
    }
    Ok(())
}

/// `dir` 的直接子目录（不跟随符号链接），按路径排序。
fn child_dirs(dir: &Path) -> Result<Vec<PathBuf>, TempError> {
    let entries = match std::fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(err) => return Err(io_error(dir, err)),
    };
    let mut dirs = Vec::new();
    for entry in entries {
        let entry = entry.map_err(|err| io_error(dir, err))?;
        let path = entry.path();
        let meta = match entry.metadata() {
            Ok(meta) => meta,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => continue,
            Err(err) => return Err(io_error(&path, err)),
        };
        if meta.file_type().is_symlink() {
            continue;
        }
        if meta.is_dir() {
            dirs.push(path);
        }
    }
    dirs.sort();
    Ok(dirs)
}

/// 工作区内最新 mtime（目录自身与内部普通文件）与总字节数；符号链接不跟随。
fn workspace_usage(dir: &Path) -> Result<(i64, u64), TempError> {
    let mut newest = match std::fs::symlink_metadata(dir) {
        Ok(meta) => mtime_secs(&meta),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok((0, 0)),
        Err(err) => return Err(io_error(dir, err)),
    };
    let mut bytes = 0u64;
    let entries = match std::fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok((newest, bytes)),
        Err(err) => return Err(io_error(dir, err)),
    };
    for entry in entries {
        let entry = entry.map_err(|err| io_error(dir, err))?;
        let path = entry.path();
        let meta = match entry.metadata() {
            Ok(meta) => meta,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => continue,
            Err(err) => return Err(io_error(&path, err)),
        };
        let file_type = meta.file_type();
        if file_type.is_symlink() {
            continue;
        }
        if file_type.is_dir() {
            let (child_newest, child_bytes) = workspace_usage(&path)?;
            newest = newest.max(child_newest);
            bytes += child_bytes;
        } else if file_type.is_file() {
            newest = newest.max(mtime_secs(&meta));
            bytes += meta.len();
        }
    }
    Ok((newest, bytes))
}

fn is_empty_dir(dir: &Path) -> Result<bool, TempError> {
    match std::fs::read_dir(dir) {
        Ok(mut entries) => Ok(entries.next().is_none()),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(true),
        Err(err) => Err(io_error(dir, err)),
    }
}

/// 删除路径的有界重试预算：Windows 共享冲突通常几十毫秒内释放；仍被活跃进程占用则跳过。
const REMOVE_RETRY_BUDGET: Duration = Duration::from_millis(150);
const REMOVE_RETRY_STEP: Duration = Duration::from_millis(10);

fn is_busy_remove_error(err: &std::io::Error) -> bool {
    #[cfg(windows)]
    if matches!(err.raw_os_error(), Some(5 | 32 | 33 | 145 | 183)) {
        return true;
    }
    matches!(
        err.kind(),
        std::io::ErrorKind::DirectoryNotEmpty
            | std::io::ErrorKind::PermissionDenied
            | std::io::ErrorKind::Interrupted
            | std::io::ErrorKind::WouldBlock
    )
}

/// 返回是否确实删除（或已不存在）；持续被占用返回 `Ok(false)` 供调用方跳过该条目。
fn retry_remove<F>(path: &Path, mut op: F) -> Result<bool, TempError>
where
    F: FnMut() -> std::io::Result<()>,
{
    let began = Instant::now();
    loop {
        match op() {
            Ok(()) => return Ok(true),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(true),
            Err(err) => {
                if !is_busy_remove_error(&err) {
                    return Err(io_error(path, err));
                }
                if began.elapsed() >= REMOVE_RETRY_BUDGET {
                    tracing::warn!(
                        path = %path.display(),
                        error = %err,
                        "临时路径正被占用，跳过清理"
                    );
                    return Ok(false);
                }
                std::thread::sleep(REMOVE_RETRY_STEP);
            }
        }
    }
}

fn remove_file_if_exists(path: &Path) -> Result<bool, TempError> {
    retry_remove(path, || std::fs::remove_file(path))
}

fn remove_dir_if_exists(dir: &Path) -> Result<bool, TempError> {
    retry_remove(dir, || std::fs::remove_dir_all(dir))
}

/// 只原子删除空目录；并发写入者刚创建/填入内容时静默跳过，不递归删除。
fn remove_empty_dir_if_exists(dir: &Path) -> Result<(), TempError> {
    match std::fs::remove_dir(dir) {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(first_err) => {
            if !is_empty_dir(dir)? {
                return Ok(());
            }
            if !is_busy_remove_error(&first_err) {
                return Err(io_error(dir, first_err));
            }
            let began = Instant::now();
            let mut last = first_err;
            loop {
                if began.elapsed() >= REMOVE_RETRY_BUDGET {
                    tracing::warn!(
                        path = %dir.display(),
                        error = %last,
                        "空目录正被占用，跳过清理"
                    );
                    return Ok(());
                }
                std::thread::sleep(REMOVE_RETRY_STEP);
                match std::fs::remove_dir(dir) {
                    Ok(()) => return Ok(()),
                    Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(()),
                    Err(err) => {
                        if !is_empty_dir(dir)? {
                            return Ok(());
                        }
                        last = err;
                        if !is_busy_remove_error(&last) {
                            return Err(io_error(dir, last));
                        }
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicU32, Ordering};

    use super::*;

    struct TestRoot {
        temp: TempRoot,
    }

    impl TestRoot {
        fn new(tag: &str) -> Self {
            static NEXT: AtomicU32 = AtomicU32::new(0);
            let dir = std::env::temp_dir().join(format!(
                "xxt-kernel-temp-test-{}-{}-{}",
                std::process::id(),
                tag,
                NEXT.fetch_add(1, Ordering::SeqCst)
            ));
            let _ = std::fs::remove_dir_all(&dir);
            Self {
                temp: TempRoot::at(dir),
            }
        }

        fn temp(&self) -> &TempRoot {
            &self.temp
        }
    }

    impl Drop for TestRoot {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(self.temp.root());
        }
    }

    fn write_file(path: &Path, bytes: &[u8]) {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).unwrap();
        }
        std::fs::write(path, bytes).unwrap();
    }

    #[test]
    fn default_root_is_system_temp_xxt() {
        let root = TempRoot::new();
        assert_eq!(root.root(), std::env::temp_dir().join("xxt"));
    }

    #[test]
    fn ensure_creates_base_dirs_and_is_idempotent() {
        let test = TestRoot::new("ensure");
        let temp = test.temp();
        temp.ensure().unwrap();
        temp.ensure().unwrap();
        for name in BASE_SUBDIRS {
            assert!(temp.root().join(name).is_dir(), "{name} 应存在");
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            for dir in [
                temp.root().to_path_buf(),
                temp.root().join(ASSETS),
                temp.root().join(STAGING),
                temp.root().join(AGENT),
            ] {
                let mode = std::fs::metadata(&dir).unwrap().permissions().mode() & 0o777;
                assert_eq!(mode, 0o700, "{} 应为 0700", dir.display());
            }
        }
    }

    #[test]
    fn path_builders_validate_components() {
        let test = TestRoot::new("paths");
        let temp = test.temp();
        let root = temp.root();

        assert_eq!(
            temp.asset_scope_dir(None).unwrap(),
            root.join("assets").join("_login")
        );
        assert_eq!(
            temp.asset_scope_dir(Some(7)).unwrap(),
            root.join("assets").join("7")
        );
        assert_eq!(
            temp.staging_scope_dir(7).unwrap(),
            root.join("staging").join("7")
        );

        let sha = "a".repeat(64);
        assert_eq!(
            temp.asset_path(Some(7), &sha, "png").unwrap(),
            root.join("assets").join("7").join(format!("{sha}.png"))
        );
        assert_eq!(
            temp.asset_path(None, &sha, "bin").unwrap(),
            root.join("assets")
                .join("_login")
                .join(format!("{sha}.bin"))
        );
        assert!(matches!(
            temp.asset_path(Some(7), "ABC", "png"),
            Err(TempError::InvalidArgument(_))
        ));
        assert!(matches!(
            temp.asset_path(Some(7), &sha, "../png"),
            Err(TempError::InvalidArgument(_))
        ));
        assert!(matches!(
            temp.asset_path(Some(0), &sha, "png"),
            Err(TempError::InvalidArgument(_))
        ));

        assert_eq!(
            temp.staging_path(7, "upload.tmp").unwrap(),
            root.join("staging").join("7").join("upload.tmp")
        );
        for bad in ["", ".", "..", "../evil", "a/b", "a\\b", "x y"] {
            assert!(
                matches!(
                    temp.staging_path(7, bad),
                    Err(TempError::UnsafeComponent(_))
                ),
                "{bad:?} 应被拒绝"
            );
        }

        let workspace = temp.agent_workspace(7, "run-1", "att-1").unwrap();
        assert_eq!(
            workspace,
            root.join("agent").join("7").join("run-1").join("att-1")
        );
        assert!(workspace.is_dir());
        assert!(matches!(
            temp.agent_workspace(7, "../run", "att"),
            Err(TempError::UnsafeComponent(_))
        ));
        assert!(matches!(
            temp.agent_workspace(-1, "run", "att"),
            Err(TempError::InvalidArgument(_))
        ));

        let first = new_attempt_id();
        let second = new_attempt_id();
        assert_eq!(first.len(), 32);
        assert!(first.bytes().all(|b| b.is_ascii_hexdigit()));
        assert_ne!(first, second);
    }

    #[test]
    fn clean_removes_only_old_unprotected_files() {
        let test = TestRoot::new("clean");
        let temp = test.temp();
        temp.ensure().unwrap();

        let old_asset = temp.root().join("assets").join("8").join("old.bin");
        let login_asset = temp.root().join("assets").join("_login").join("login.bin");
        let staged = temp.root().join("staging").join("7").join("upload.tmp");
        let protected_blob = temp.root().join("assets").join("7").join("keep.bin");
        write_file(&old_asset, b"old-bytes");
        write_file(&login_asset, b"login");
        write_file(&staged, b"staged");
        write_file(&protected_blob, b"keep");

        let future = crate::kernel::unix_now() + 10_000;
        let report = temp
            .clean(
                future,
                100,
                &[
                    login_asset.parent().unwrap().to_path_buf(),
                    protected_blob.clone(),
                ],
                false,
            )
            .unwrap();

        assert!(!old_asset.exists());
        assert!(!staged.exists());
        assert!(
            !temp.root().join("assets").join("8").exists(),
            "空 scope 目录应删掉"
        );
        assert!(!temp.root().join("staging").join("7").exists());
        assert!(login_asset.exists(), "_login 受保护");
        assert!(protected_blob.exists(), "显式保护的 blob 不动");
        assert!(temp.root().join("assets").is_dir());
        assert!(temp.root().join("staging").is_dir());
        assert!(report.removed.contains(&old_asset));
        assert!(report.removed.contains(&staged));
        assert!(!report.removed.contains(&login_asset));
        assert_eq!(report.bytes, 9 + 6);
        assert!(!report.dry_run);
    }

    #[test]
    fn fresh_files_and_dry_run_are_kept() {
        let test = TestRoot::new("fresh");
        let temp = test.temp();
        let fresh = temp.root().join("assets").join("7").join("fresh.bin");
        write_file(&fresh, b"fresh");

        let now = crate::kernel::unix_now();
        let dry = temp.clean(now, 100, &[], true).unwrap();
        assert!(dry.removed.is_empty(), "新鲜文件不应过期");
        assert!(fresh.exists());

        let future = now + 10_000;
        let planned = temp.clean(future, 100, &[], true).unwrap();
        assert_eq!(planned.removed, vec![fresh.clone()]);
        assert!(planned.dry_run);
        assert!(fresh.exists(), "dry_run 不动盘");

        let real = temp.clean(future, 100, &[], false).unwrap();
        assert_eq!(real.removed, vec![fresh.clone()]);
        assert!(!fresh.exists());
    }

    #[test]
    fn clean_agent_enforces_fixed_ttl_and_skips_protected_workspaces() {
        let test = TestRoot::new("agent");
        let temp = test.temp();
        let stale = temp.agent_workspace(7, "run-a", "att-1").unwrap();
        let protected = temp.agent_workspace(7, "run-a", "att-2").unwrap();
        write_file(&stale.join("notes.txt"), b"stale");
        write_file(&protected.join("claim.json"), b"claim");

        let now = crate::kernel::unix_now();
        let untouched = temp
            .clean_agent(now, std::slice::from_ref(&protected), false)
            .unwrap();
        assert!(untouched.removed.is_empty(), "24h 内的新工作区不清");
        assert!(stale.is_dir());

        let future = now + AGENT_TTL_SECS + 100;
        let report = temp
            .clean_agent(future, std::slice::from_ref(&protected), false)
            .unwrap();
        assert!(!stale.exists());
        assert!(protected.is_dir(), "被保护的工作区保留");
        assert!(temp.root().join("agent").join("7").join("run-a").is_dir());
        assert!(report.removed.contains(&stale));
        assert_eq!(report.bytes, b"stale".len() as u64);

        let after = temp.clean_agent(future, &[], false).unwrap();
        assert!(after.removed.contains(&protected));
        assert!(!protected.exists());
        assert!(
            !temp.root().join("agent").join("7").join("run-a").exists(),
            "空 run 目录应删掉"
        );
        assert!(
            !temp.root().join("agent").join("7").exists(),
            "空 scope 目录应删掉"
        );
        assert!(temp.root().join("agent").is_dir(), "agent 顶层目录保留");
    }

    #[cfg(unix)]
    #[test]
    fn clean_does_not_follow_or_delete_symlinks() {
        use std::os::unix::fs::symlink;

        let test = TestRoot::new("symlink");
        let temp = test.temp();
        let outside = temp.root().join("outside.txt");
        write_file(&outside, b"outside");
        let link = temp.root().join("assets").join("7").join("link.bin");
        std::fs::create_dir_all(link.parent().unwrap()).unwrap();
        symlink(&outside, &link).unwrap();

        let future = crate::kernel::unix_now() + 10_000;
        let report = temp.clean(future, 100, &[], false).unwrap();
        assert!(!report.removed.contains(&link));
        assert!(link.symlink_metadata().unwrap().file_type().is_symlink());
        assert!(outside.exists(), "符号链接目标不能被删");
    }
}
