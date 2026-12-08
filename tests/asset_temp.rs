//! A2 验收：临时根、内容寻址物化、权限、原子写与清理。
//!
//! 每条断言对应 ticket 的一条验收标准；测试各自建根，不共用系统临时目录，
//! 唯一读 `XXT_TMP` 的是根口径的两条（同一把锁串行，避免并行测试互相看到对方的覆盖）。

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant, SystemTime};

use xxt::app::temp::{self, Temp};

/// 每个测试一个独立根，结束后整棵删掉。
struct Scratch {
    path: PathBuf,
}

impl Scratch {
    fn new(tag: &str) -> Self {
        static COUNTER: AtomicU32 = AtomicU32::new(0);
        let nth = COUNTER.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!("xxt-a2-{tag}-{}-{nth}", std::process::id()));
        if let Err(err) = fs::create_dir_all(&path) {
            panic!("建测试根失败 {}：{err}", path.display());
        }
        Self { path }
    }

    fn root(&self) -> PathBuf {
        self.path.join("xxt")
    }

    fn temp(&self) -> Temp {
        Temp::at(self.root())
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        if let Err(err) = fs::remove_dir_all(&self.path) {
            eprintln!("清理测试根失败 {}：{err}", self.path.display());
        }
    }
}

fn is_hex64(stem: &str) -> bool {
    stem.len() == 64
        && stem
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

/// `<64 hex>.<ext>`：完整文件的形态。
fn is_complete(name: &str) -> bool {
    let Some((stem, ext)) = name.split_once('.') else {
        return false;
    };
    is_hex64(stem) && matches!(ext, "png" | "mp3" | "pdf" | "bin")
}

/// `<64 hex>.<ext>.tmp.<pid>`：写了一半的形态。
fn is_tmp(name: &str) -> bool {
    let Some((complete, rest)) = name.rsplit_once(".tmp.") else {
        return false;
    };
    is_complete(complete) && rest.parse::<u32>().is_ok()
}

fn mtime(path: &Path) -> SystemTime {
    fs::metadata(path)
        .unwrap_or_else(|err| panic!("读元数据失败 {}：{err}", path.display()))
        .modified()
        .expect("文件系统支持 mtime")
}

fn set_mtime(path: &Path, when: SystemTime) {
    fs::File::options()
        .write(true)
        .open(path)
        .unwrap_or_else(|err| panic!("打开 {} 失败：{err}", path.display()))
        .set_modified(when)
        .unwrap_or_else(|err| panic!("设置 {} 的 mtime 失败：{err}", path.display()));
}

const PNG: &[u8] = b"\x89PNG\r\n\x1a\n\x00\x00\x00\rIHDR fake bytes for A2";
const MP3: &[u8] = b"ID3\x04\x00\x00\x00\x00\x00\x00 fake mp3 payload";
const PDF: &[u8] = b"%PDF-1.7\n1 0 obj\n<< /Type /Catalog >>\nendobj\n%%EOF\n";

#[test]
fn same_bytes_materialize_to_one_path_without_rewrite() {
    let scratch = Scratch::new("idempotent");
    let temp = scratch.temp();

    let first = temp.materialize(PNG, Some("image/png")).expect("首次物化");
    let before = mtime(&first.path);
    let second = temp.materialize(PNG, Some("image/png")).expect("再次物化");

    assert_eq!(first.path, second.path, "同一份字节只有一条路径");
    assert_eq!(first.sha256, second.sha256);
    assert_eq!(mtime(&second.path), before, "复用已有文件，不重写");
    assert_eq!(fs::read(&second.path).expect("读回字节"), PNG);
}

#[test]
fn file_name_is_sha256_hex_plus_extension() {
    let scratch = Scratch::new("naming");
    let asset = scratch
        .temp()
        .materialize(PNG, Some("image/png"))
        .expect("物化");

    let name = asset
        .path
        .file_name()
        .and_then(|name| name.to_str())
        .expect("文件名是 UTF-8");
    let (stem, ext) = name.split_once('.').expect("文件名含扩展名");

    assert!(is_hex64(stem), "文件名的 stem 是 64 位小写 hex：{name}");
    assert_eq!(ext, "png");
    assert_eq!(stem, asset.sha256, "路径里的 sha256 与返回值一致");
    assert_eq!(asset.bytes, PNG.len() as u64);
    assert_eq!(asset.mime.as_deref(), Some("image/png"));
}

#[cfg(unix)]
#[test]
fn unix_dir_is_0700_and_file_is_0600() {
    use std::os::unix::fs::PermissionsExt;

    let scratch = Scratch::new("perms");
    let temp = scratch.temp();
    let assets = temp.assets_dir().expect("建 assets 目录");

    // 上一次跑留下的松权限：已存在的目录也必须被压回 0700。
    fs::set_permissions(&assets, fs::Permissions::from_mode(0o777)).expect("故意放松目录权限");
    let asset = temp.materialize(PNG, Some("image/png")).expect("物化");

    let dir_mode = fs::metadata(&assets)
        .expect("读目录元数据")
        .permissions()
        .mode()
        & 0o777;
    let file_mode = fs::metadata(&asset.path)
        .expect("读文件元数据")
        .permissions()
        .mode()
        & 0o777;
    assert_eq!(dir_mode, 0o700, "目录 {}", assets.display());
    assert_eq!(file_mode, 0o600, "文件 {}", asset.path.display());
}

#[test]
fn verify_rejects_missing_file_and_wrong_digest() {
    let scratch = Scratch::new("verify");
    let temp = scratch.temp();
    let asset = temp.materialize(PNG, Some("image/png")).expect("物化");

    temp.verify(&asset.path, &asset.sha256)
        .expect("未删时可校验");

    fs::remove_file(&asset.path).expect("模拟 OS 清掉 Temp");
    assert!(
        temp.verify(&asset.path, &asset.sha256).is_err(),
        "文件没了必须报错，不能返回内容"
    );

    let again = temp.materialize(PNG, Some("image/png")).expect("重新物化");
    assert!(
        temp.verify(&again.path, &"0".repeat(64)).is_err(),
        "字节与 sha256 不符必须报错"
    );
}

static ENV_LOCK: Mutex<()> = Mutex::new(());

fn env_guard() -> std::sync::MutexGuard<'static, ()> {
    ENV_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

#[test]
fn xxt_tmp_env_overrides_root() {
    let _guard = env_guard();
    let scratch = Scratch::new("env");
    let dir = scratch.path.join("custom-tmp");
    let previous = std::env::var_os(temp::TMP_ENV);

    std::env::set_var(temp::TMP_ENV, &dir);
    let root = temp::temp_root();
    let assets = Temp::new().assets_dir();
    match previous {
        Some(value) => std::env::set_var(temp::TMP_ENV, value),
        None => std::env::remove_var(temp::TMP_ENV),
    }

    assert_eq!(root, dir.join("xxt"), "XXT_TMP 覆盖的是父目录");
    let assets = assets.expect("在覆盖根下建 assets");
    assert_eq!(assets, dir.join("xxt").join("assets"));
    assert!(assets.is_dir(), "首次使用时把子目录建出来");
}

#[test]
fn root_follows_harness_xxt_tmp() {
    let _guard = env_guard();
    let Some(dir) = std::env::var_os(temp::TMP_ENV) else {
        return;
    };
    let expected = PathBuf::from(dir).join("xxt");
    assert_eq!(temp::temp_root(), expected);
    assert_eq!(Temp::new().root(), expected);
    assert_eq!(Temp::default().root(), expected);

    // 真在覆盖根下落一次子目录：测试结束前 `<XXT_TMP>/xxt/assets` 必须存在。
    let assets = Temp::new().assets_dir().expect("在覆盖根下建 assets");
    assert_eq!(assets, expected.join("assets"));
    assert!(assets.is_dir(), "{}", assets.display());
}

#[test]
fn extension_is_stable_per_mime() {
    let scratch = Scratch::new("ext");
    let temp = scratch.temp();

    for (bytes, mime, expected) in [
        (PNG, Some("image/png"), "png"),
        (MP3, Some("audio/mpeg"), "mp3"),
        (PDF, Some("application/pdf"), "pdf"),
    ] {
        let first = temp.materialize(bytes, mime).expect("首次物化");
        let second = temp
            .materialize([bytes, b"-- suffix"].concat().as_slice(), mime)
            .expect("不同字节再物化");
        for asset in [&first, &second] {
            let ext = asset
                .path
                .extension()
                .and_then(|ext| ext.to_str())
                .expect("有扩展名");
            assert_eq!(ext, expected, "mime {mime:?}");
        }
    }

    // 大小写与参数不影响判定，返回值里的 mime 已归一化。
    let noisy = temp
        .materialize(PNG, Some("IMAGE/PNG; charset=binary"))
        .expect("带参数的 mime");
    assert_eq!(noisy.mime.as_deref(), Some("image/png"));
    assert_eq!(noisy.path.extension().unwrap(), "png");
}

#[test]
fn unknown_mime_falls_back_to_bin_and_still_verifies() {
    let scratch = Scratch::new("bin");
    let temp = scratch.temp();

    for mime in [
        None,
        Some("application/x-unknown"),
        Some("application/octet-stream"),
    ] {
        let asset = temp.materialize(PDF, mime).expect("物化");
        assert_eq!(
            asset.path.extension().and_then(|ext| ext.to_str()),
            Some("bin"),
            "mime {mime:?} 推断不出扩展名"
        );
        temp.verify(&asset.path, &asset.sha256)
            .expect("扩展名兜底不影响内容校验");
    }
}

/// 让子进程在被 kill 时正处在物化过程中：`kill` 之后目录里只允许完整文件或半截 tmp。
const CRASH_ENV: &str = "XXT_A2_CRASH_ROOT";

#[test]
fn kill_mid_materialize_leaves_only_tmp_or_complete() {
    if let Some(root) = std::env::var_os(CRASH_ENV) {
        crash_child(PathBuf::from(root));
    }

    let scratch = Scratch::new("kill");
    let root = scratch.root();
    let assets = root.join("assets");

    let mut child = std::process::Command::new(std::env::current_exe().expect("测试二进制路径"))
        .args([
            "--exact",
            "kill_mid_materialize_leaves_only_tmp_or_complete",
            "--nocapture",
        ])
        .env(CRASH_ENV, &root)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .expect("拉起自身作为写者");

    let deadline = Instant::now() + Duration::from_secs(20);
    while !has_complete(&assets) {
        assert!(Instant::now() < deadline, "写者 20s 内没有写出完整文件");
        std::thread::sleep(Duration::from_millis(2));
    }
    child.kill().expect("kill 写者");
    child.wait().expect("回收写者");

    let temp = Temp::at(&root);
    for entry in fs::read_dir(&assets).expect("assets 目录存在") {
        let name = entry.expect("目录项可读").file_name();
        let name = name.to_str().expect("文件名是 ASCII").to_owned();
        if is_complete(&name) {
            let path = assets.join(&name);
            let sha = name.split_once('.').expect("有扩展名").0;
            temp.verify(&path, sha).expect("完整文件必须能校验通过");
        } else {
            assert!(
                is_tmp(&name),
                "kill 后只允许完整文件或 <name>.tmp.<pid>，实际 {name}"
            );
        }
    }
}

fn has_complete(dir: &Path) -> bool {
    let Ok(entries) = fs::read_dir(dir) else {
        return false;
    };
    entries.filter_map(|entry| entry.ok()).any(|entry| {
        entry
            .file_name()
            .to_str()
            .is_some_and(|name| is_complete(name))
    })
}

fn crash_child(root: PathBuf) -> ! {
    let temp = Temp::at(root);
    let mut nth: u64 = 0;
    loop {
        let mut bytes = vec![0x5au8; 4 * 1024 * 1024];
        bytes[..8].copy_from_slice(&nth.to_le_bytes());
        // 每次字节不同，所以每次都是新路径，写操作持续发生。
        let _ = temp.materialize(&bytes, Some("application/octet-stream"));
        nth += 1;
    }
}

#[test]
fn clean_respects_mtime_and_whitelist() {
    let scratch = Scratch::new("clean");
    let temp = scratch.temp();
    let assets = temp.assets_dir().expect("建 assets");
    let captcha = temp.captcha_dir().expect("建 captcha");
    let staging = temp.staging_dir().expect("建 staging");

    let now = SystemTime::now();
    let old = assets.join("stale.bin");
    let fresh = assets.join("fresh.bin");
    let chained = captcha.join("challenge.png");
    let nested_dir = staging.join(&"a".repeat(64));
    let nested = nested_dir.join("artifact.pdf");
    let foreign_dir = scratch.path.join("not-our-business");
    let foreign = foreign_dir.join("keep.txt");
    fs::create_dir_all(&foreign_dir).expect("建白名单外目录");
    fs::create_dir_all(&nested_dir).expect("建 staging 子目录");

    for path in [&old, &fresh, &chained, &nested, &foreign] {
        fs::write(path, b"bytes").expect("写测试文件");
    }
    for path in [&old, &chained, &nested, &foreign] {
        set_mtime(path, now - Duration::from_secs(2 * 3600));
    }

    let dry = temp
        .clean(Duration::from_secs(3600), true)
        .expect("dry-run 清理");
    assert!(dry.dry_run);
    assert_eq!(dry.bytes, 15, "三个陈旧文件各 5 字节");
    assert!(dry.removed.contains(&old));
    assert!(dry.removed.contains(&chained));
    assert!(dry.removed.contains(&nested));
    assert!(old.exists(), "dry-run 不动磁盘");
    assert!(!dry.removed.contains(&fresh));

    let report = temp
        .clean(Duration::from_secs(3600), false)
        .expect("真清理");
    assert!(!report.dry_run);
    assert_eq!(report.bytes, dry.bytes);
    assert!(!old.exists());
    assert!(!chained.exists());
    assert!(!nested.exists(), "staging 里的旧副本一并删掉");
    assert!(!nested_dir.exists(), "删空的子目录一并删掉");
    assert!(fresh.exists(), "未到期的文件保留");
    assert!(foreign.exists(), "白名单外的目录不许碰");
    assert!(assets.is_dir() && captcha.is_dir() && staging.is_dir());
}

#[test]
fn clean_on_missing_root_creates_nothing() {
    let scratch = Scratch::new("clean-missing");
    let temp = Temp::at(scratch.path.join("never-created"));

    let report = temp
        .clean(Duration::from_secs(3600), false)
        .expect("没有临时根不是错误");
    assert!(report.removed.is_empty());
    assert_eq!(report.bytes, 0);
    assert!(!temp.root().exists(), "clean 不负责建目录");
}
