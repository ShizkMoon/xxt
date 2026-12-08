//! 临时根与 asset 存储（D56，`architecture.md` §6.1-6.2）。
//!
//! asset 字节不进私有根、不进 SQLite：媒体文件随时可以重新下载，进库的代价是每次备份与
//! 每次 `VACUUM` 都拖着几百 MB。这里的职责只有四件：字节落在哪（内容寻址）、落盘要么完整
//! 要么不存在（原子写）、Unix 上别人读不到（0700/0600）、陈旧字节能被扫掉（`clean`）。
//!
//! 路径口径：`temp_root()` 是进程默认根（`XXT_TMP` 覆盖），`Temp::at(root)` 把根钉到任意
//! 目录。四个子目录 getter 因此是方法而不是自由函数：根必须可注入，否则并行跑的测试会共用
//! 同一个系统临时目录，`XXT_TMP` 的覆盖语义也没法在原地断言。
//!
//! 内容寻址的口径是「一份字节一条路径」：路径里的 sha256 由字节算出，扩展名只由首次物化
//! 时的 mime 决定。同一份字节第二次以别的 mime 物化，返回的是首次那条路径，盘上不会多出
//! 第二份拷贝，否则 manifest 里同一内容会出现两个 `path`。

use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{bail, Context, Result};

/// 覆盖临时根的环境变量。测试与演示用它隔离。
pub const TMP_ENV: &str = "XXT_TMP";

/// 临时根在父目录下的固定名字。
const ROOT_NAME: &str = "xxt";

/// 四个子目录。顺序即 `clean` 的白名单顺序。
const ASSETS: &str = "assets";
const CAPTCHA: &str = "captcha";
const PROBE: &str = "probe";
const STAGING: &str = "staging";
const SUBDIRS: [&str; 4] = [ASSETS, CAPTCHA, PROBE, STAGING];

/// 进程默认临时根：`XXT_TMP` 优先，否则 `<系统临时目录>/xxt`。
///
/// 只有绝对路径的 `XXT_TMP` 生效。相对路径（含空串）按未设置处理：`rel` 拼出来的根会让
/// `create_dir_all` 落进 CWD，与「工作区零写入」冲突，也让 [`MaterializedAsset::path`]
/// 承诺的绝对路径不成立。回落到系统临时目录并留一条 warn，因为静默改口径更难查。
pub fn temp_root() -> PathBuf {
    if let Some(dir) = std::env::var_os(TMP_ENV) {
        let dir = PathBuf::from(dir);
        if dir.is_absolute() {
            return dir.join(ROOT_NAME);
        }
        tracing::warn!(
            env = TMP_ENV,
            value = %dir.display(),
            "XXT_TMP 不是绝对路径，按未设置处理"
        );
    }
    std::env::temp_dir().join(ROOT_NAME)
}

/// 一次物化的结果。`path` 是绝对路径，`sha256` 是小写 64 位 hex，`bytes` 是字节数。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MaterializedAsset {
    pub path: PathBuf,
    pub sha256: String,
    pub bytes: u64,
    pub mime: Option<String>,
}

/// `clean` 的结果。`dry_run` 时 `removed` 是「将要删」的清单，磁盘未动。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CleanReport {
    pub removed: Vec<PathBuf>,
    pub bytes: u64,
    pub dry_run: bool,
}

/// 一个临时根。方法都是幂等的：目录按需建出并复核权限，物化按内容寻址。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Temp {
    root: PathBuf,
}

impl Default for Temp {
    fn default() -> Self {
        Self::new()
    }
}

impl Temp {
    /// 进程默认根，等价于 `Temp::at(temp_root())`。
    pub fn new() -> Self {
        Self::at(temp_root())
    }

    pub fn at(root: impl Into<PathBuf>) -> Self {
        Self { root: root.into() }
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn assets_dir(&self) -> Result<PathBuf> {
        self.subdir(ASSETS)
    }

    pub fn captcha_dir(&self) -> Result<PathBuf> {
        self.subdir(CAPTCHA)
    }

    pub fn probe_dir(&self) -> Result<PathBuf> {
        self.subdir(PROBE)
    }

    pub fn staging_dir(&self) -> Result<PathBuf> {
        self.subdir(STAGING)
    }

    /// 内容寻址物化：`<assets>/<sha256>.<ext>`。
    ///
    /// 同一份字节永远只有一条路径：先查盘上已有的 `<sha256>.<ext>`，命中就复用，不重写
    /// （mtime 不变）。`mime` 只决定首次物化的扩展名，归一化后原样放进返回值，空串按
    /// `None` 处理；因此后续用别的 mime 物化同一份字节时，返回的 `mime` 是本次调用的口径，
    /// `path` 仍是首次那条，两者可以不同。这是「一份字节一条路径」的代价，写进 manifest 的
    /// 是 `path`。
    ///
    /// 复用前核对长度与字节：`<sha256>.<ext>` 被外部截断或等长污染时 `exists()` 仍为真，
    /// 只信文件名等于把坏文件留到读取时才炸。核对不过的陈旧副本直接删掉再重写。
    pub fn materialize(&self, bytes: &[u8], mime: Option<&str>) -> Result<MaterializedAsset> {
        let dir = self.assets_dir()?;
        let mime = mime.map(normalize_mime).filter(|mime| !mime.is_empty());
        let sha256 = hex_sha256(bytes);
        let path = match existing_asset(&dir, &sha256, bytes)? {
            Some(path) => path,
            None => {
                let path = dir.join(format!("{sha256}.{}", extension_for(mime.as_deref())));
                write_atomic(&path, bytes)?;
                path
            }
        };
        Ok(MaterializedAsset {
            path,
            sha256,
            bytes: bytes.len() as u64,
            mime,
        })
    }

    /// 使用前重校验：文件存在、是普通文件、复算的 sha256 与给定值一致。
    /// 字节不符返回错误而不是把内容交出去（architecture.md §6 配套规则 4）。
    pub fn verify(&self, path: &Path, sha256: &str) -> Result<()> {
        let meta = std::fs::metadata(path)
            .with_context(|| format!("asset 不存在或不可读：{}", path.display()))?;
        if !meta.is_file() {
            bail!("asset 不是普通文件：{}", path.display());
        }
        let bytes =
            std::fs::read(path).with_context(|| format!("读 asset 失败：{}", path.display()))?;
        let actual = hex_sha256(&bytes);
        if !actual.eq_ignore_ascii_case(sha256) {
            bail!(
                "asset 校验失败：{}（期望 {sha256}，实际 {actual}）",
                path.display()
            );
        }
        Ok(())
    }

    /// 按 mtime 扫四个白名单子目录，删掉 `older_than` 之前的文件。`dry_run` 只报告不删。
    ///
    /// 子目录（`staging/<sha256>/`）在文件删空后一并删掉；四个根目录本身保留，权限不动。
    /// 顶层四项先 `symlink_metadata`：`assets/` 被换成指向别处的符号链接时跳过，理由见下。
    pub fn clean(&self, older_than: Duration, dry_run: bool) -> Result<CleanReport> {
        let cutoff = SystemTime::now()
            .checked_sub(older_than)
            .unwrap_or(UNIX_EPOCH);
        let mut report = CleanReport {
            removed: Vec::new(),
            bytes: 0,
            dry_run,
        };
        for name in SUBDIRS {
            let dir = self.root.join(name);
            match std::fs::symlink_metadata(&dir) {
                // 不跟随链接：`read_dir` 会照常进到目标目录里，把不属于临时根、也不受 0700
                // 保护的旧文件按我们的规则删掉。条目级用 `entry.metadata()` 本来就不跟随，
                // 缺口只在顶层这四项。
                Ok(meta) if meta.file_type().is_symlink() => {
                    tracing::warn!(path = %dir.display(), "clean 跳过符号链接子目录");
                    continue;
                }
                Ok(_) => {}
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => continue,
                Err(err) => {
                    return Err(err).with_context(|| format!("读元数据失败：{}", dir.display()))
                }
            }
            self.sweep(&dir, cutoff, &mut report)?;
        }
        Ok(report)
    }

    fn subdir(&self, name: &str) -> Result<PathBuf> {
        ensure_dir(&self.root)?;
        let path = self.root.join(name);
        ensure_dir(&path)?;
        Ok(path)
    }

    fn sweep(&self, dir: &Path, cutoff: SystemTime, report: &mut CleanReport) -> Result<()> {
        let entries = match std::fs::read_dir(dir) {
            Ok(entries) => entries,
            // 根或子目录还没建出来：没有可清的字节。
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(err) => {
                return Err(err).with_context(|| format!("读临时目录失败：{}", dir.display()))
            }
        };
        for entry in entries {
            let entry = entry.with_context(|| format!("读目录项失败：{}", dir.display()))?;
            let path = entry.path();
            let meta = match entry.metadata() {
                Ok(meta) => meta,
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => continue,
                Err(err) => {
                    return Err(err).with_context(|| format!("读元数据失败：{}", path.display()))
                }
            };
            if meta.is_dir() {
                self.sweep(&path, cutoff, report)?;
                if !report.dry_run && is_empty(&path)? {
                    std::fs::remove_dir(&path)
                        .with_context(|| format!("删空目录失败：{}", path.display()))?;
                }
                continue;
            }
            let modified = meta
                .modified()
                .with_context(|| format!("读 mtime 失败：{}", path.display()))?;
            if modified >= cutoff {
                continue;
            }
            report.bytes += meta.len();
            report.removed.push(path.clone());
            if !report.dry_run {
                std::fs::remove_file(&path)
                    .with_context(|| format!("删临时文件失败：{}", path.display()))?;
            }
        }
        Ok(())
    }
}

/// 同一份字节只有一条路径的实现：找 `<assets>/<sha256>.<ext>`，命中且内容一致就复用它。
///
/// 命中要求长度与字节都一致。只比长度会让等长污染蒙混过关，只比存在性会把截断的文件当
/// 好文件交出去。同一个 sha 的多条副本（旧版本按 mime 各写一份留下的）只保留第一条可用的，
/// 其余删掉，盘上不会同时存在两棵指向同一内容的路径。
fn existing_asset(dir: &Path, sha256: &str, bytes: &[u8]) -> Result<Option<PathBuf>> {
    let entries = match std::fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(err) => {
            return Err(err).with_context(|| format!("读 assets 目录失败：{}", dir.display()))
        }
    };
    let mut candidates = Vec::new();
    for entry in entries {
        let entry = entry.with_context(|| format!("读目录项失败：{}", dir.display()))?;
        let name = entry.file_name();
        let Some((stem, _)) = name.to_str().and_then(complete_asset_name) else {
            continue;
        };
        if !stem.eq_ignore_ascii_case(sha256) {
            continue;
        }
        let path = entry.path();
        let meta = match std::fs::symlink_metadata(&path) {
            Ok(meta) => meta,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => continue,
            Err(err) => {
                return Err(err).with_context(|| format!("读元数据失败：{}", path.display()))
            }
        };
        // 只碰普通文件：符号链接与同名目录既不能复用也不该在这里删。
        if meta.file_type().is_file() {
            candidates.push(path);
        }
    }

    let mut keep = None;
    for path in candidates {
        if keep.is_none() && has_exact_bytes(&path, bytes)? {
            keep = Some(path);
            continue;
        }
        std::fs::remove_file(&path)
            .with_context(|| format!("删陈旧 asset 失败：{}", path.display()))?;
    }
    Ok(keep)
}

/// 复用前的核对：长度先筛，长度相同再比字节（字节相等蕴含 sha256 相等，省掉一次编码）。
fn has_exact_bytes(path: &Path, bytes: &[u8]) -> Result<bool> {
    let meta =
        std::fs::metadata(path).with_context(|| format!("读元数据失败：{}", path.display()))?;
    if meta.len() != bytes.len() as u64 {
        return Ok(false);
    }
    let existing =
        std::fs::read(path).with_context(|| format!("读 asset 失败：{}", path.display()))?;
    Ok(existing == bytes)
}

/// `<64 位小写 hex>.<png|mp3|pdf|bin>` 的形态判定。`<sha>.bin.tmp.<pid>` 这类半成品
/// 扩展名不是四条之一，因此不会被当成可复用的完整文件。
fn complete_asset_name(name: &str) -> Option<(&str, &str)> {
    let (stem, ext) = name.split_once('.')?;
    let is_hex64 = stem.len() == 64
        && stem
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte));
    if !is_hex64 || !matches!(ext, "png" | "mp3" | "pdf" | "bin") {
        return None;
    }
    Some((stem, ext))
}

/// 建目录并复核权限。已存在的 0777 也要压回 0700：只在新建成时设权限等于把上一次的松权限
/// 留在盘上（architecture.md §6.1）。
fn ensure_dir(path: &Path) -> Result<()> {
    std::fs::create_dir_all(path)
        .with_context(|| format!("创建临时目录失败：{}", path.display()))?;
    set_mode(path, 0o700)
}

/// 原子写：`<final>.tmp.<pid>` 写满、压权限，再 rename 到目标名。kill 落在任意一步，
/// 目标目录里只会有半截 tmp 文件或完整文件，不会出现半截的 `<sha256>.<ext>`。
fn write_atomic(final_path: &Path, bytes: &[u8]) -> Result<()> {
    let tmp = tmp_path(final_path);
    let written = std::fs::write(&tmp, bytes)
        .and_then(|()| set_mode_io(&tmp, 0o600))
        .and_then(|()| std::fs::rename(&tmp, final_path));
    if let Err(err) = written {
        if let Err(cleanup) = std::fs::remove_file(&tmp) {
            if cleanup.kind() != std::io::ErrorKind::NotFound {
                tracing::warn!(path = %tmp.display(), error = %cleanup, "清理临时文件失败");
            }
        }
        return Err(err).with_context(|| format!("写 asset 失败：{}", final_path.display()));
    }
    Ok(())
}

fn tmp_path(final_path: &Path) -> PathBuf {
    let mut name = final_path.file_name().unwrap_or_default().to_os_string();
    name.push(format!(".tmp.{}", std::process::id()));
    final_path.with_file_name(name)
}

#[cfg(unix)]
fn set_mode(path: &Path, mode: u32) -> Result<()> {
    set_mode_io(path, mode).with_context(|| format!("设置权限失败：{}", path.display()))
}

#[cfg(not(unix))]
fn set_mode(_path: &Path, _mode: u32) -> Result<()> {
    // Windows 依赖 %TEMP% 的 ACL，不在这里动 DACL（architecture.md §6.1）。
    Ok(())
}

#[cfg(unix)]
fn set_mode_io(path: &Path, mode: u32) -> std::io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode))
}

#[cfg(not(unix))]
fn set_mode_io(_path: &Path, _mode: u32) -> std::io::Result<()> {
    Ok(())
}

fn is_empty(dir: &Path) -> Result<bool> {
    let mut entries =
        std::fs::read_dir(dir).with_context(|| format!("读目录失败：{}", dir.display()))?;
    Ok(entries.next().is_none())
}

/// 扩展名只按设计给定的三条映射推断（architecture.md:653），其余一律 `bin`。
/// `application/octet-stream` 因此也落到 `bin`：它说的是「不知道」，不是一种格式。
fn extension_for(mime: Option<&str>) -> &'static str {
    match mime {
        Some("image/png") => "png",
        Some("audio/mpeg") => "mp3",
        Some("application/pdf") => "pdf",
        _ => "bin",
    }
}

/// `Content-Type` 带参数与大小写是常态：`IMAGE/PNG; charset=binary` 与 `image/png` 是同一种。
fn normalize_mime(raw: &str) -> String {
    raw.split(';')
        .next()
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase()
}

fn hex_sha256(bytes: &[u8]) -> String {
    use sha2::Digest as _;
    use std::fmt::Write as _;

    let digest = sha2::Sha256::digest(bytes);
    let mut hex = String::with_capacity(64);
    for byte in digest {
        let _ = write!(hex, "{byte:02x}");
    }
    hex
}
