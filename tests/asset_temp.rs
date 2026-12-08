//! A2 验收：临时根、内容寻址物化、权限、原子写与清理。
//!
//! 每条断言对应 ticket 的一条验收标准；测试各自建根，不共用系统临时目录，
//! 唯一读 `XXT_TMP` 的是根口径的三条（同一把锁串行，避免并行测试互相看到对方的覆盖）。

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
    // 把 mtime 推到一小时前：第二次若真重写，mtime 会被刷到现在。直接比较两次物化后的
    // mtime 证明不了什么，同一次时钟 tick 内（粗粒度 1 到 4ms）即使重写也可能相等。
    let now = SystemTime::now();
    let stale = now - Duration::from_secs(3600);
    set_mtime(&first.path, stale);
    let second = temp.materialize(PNG, Some("image/png")).expect("再次物化");

    assert_eq!(first.path, second.path, "同一份字节只有一条路径");
    assert_eq!(first.sha256, second.sha256);
    // 允许文件系统把 stale 截断到自己的时间粒度，所以用一小时做阈值而不是相等。
    assert!(
        mtime(&second.path) + Duration::from_secs(1800) < now,
        "复用不得刷新 mtime：{:?}",
        mtime(&second.path)
    );
    assert_eq!(fs::read(&second.path).expect("读回字节"), PNG);
}

#[test]
fn same_bytes_across_mimes_keep_one_path() {
    let scratch = Scratch::new("cross-mime");
    let temp = scratch.temp();

    let png = temp.materialize(PNG, Some("image/png")).expect("首次物化");
    let now = SystemTime::now();
    set_mtime(&png.path, now - Duration::from_secs(3600));

    for mime in [None, Some("audio/mpeg"), Some("application/octet-stream")] {
        let again = temp.materialize(PNG, mime).expect("换 mime 再物化");
        assert_eq!(
            again.path, png.path,
            "同一份字节跨 mime 只允许一条路径：{mime:?}"
        );
        assert_eq!(again.sha256, png.sha256);
        assert_eq!(
            again.mime.as_deref(),
            mime,
            "返回值里的 mime 是本次调用的口径"
        );
    }

    let assets = temp.assets_dir().expect("建 assets");
    let names: Vec<String> = fs::read_dir(&assets)
        .expect("读 assets")
        .map(|entry| {
            entry
                .expect("目录项可读")
                .file_name()
                .to_str()
                .expect("文件名是 ASCII")
                .to_owned()
        })
        .collect();
    assert_eq!(names.len(), 1, "盘上只能有一份拷贝，实际 {names:?}");
    assert!(
        mtime(&png.path) + Duration::from_secs(1800) < SystemTime::now(),
        "跨 mime 复用得走已存在的文件，不得重写"
    );
    temp.verify(&png.path, &png.sha256)
        .expect("复用后仍然可校验");
}

/// 盘上已有的 `<sha256>.<ext>` 被截断或等长污染时，复用前必须发现并重写。
#[test]
fn corrupt_existing_asset_is_rewritten_before_reuse() {
    let scratch = Scratch::new("stale-reuse");
    let temp = scratch.temp();
    let asset = temp.materialize(PNG, Some("image/png")).expect("首次物化");

    // 长度不同：只比 exists() 会当成命中。
    fs::write(&asset.path, b"truncated").expect("截断已有文件");
    let again = temp
        .materialize(PNG, Some("image/png"))
        .expect("截断后重新物化");
    assert_eq!(again.path, asset.path);
    assert_eq!(
        fs::read(&again.path).expect("读回字节"),
        PNG,
        "截断后必须重写"
    );
    temp.verify(&again.path, &again.sha256)
        .expect("重写后可校验");

    // 长度相同、内容不同：只比长度会放过这一种。
    let mut polluted = PNG.to_vec();
    let last = polluted.len() - 1;
    polluted[last] ^= 0xff;
    fs::write(&asset.path, &polluted).expect("等长污染已有文件");
    let again = temp
        .materialize(PNG, Some("image/png"))
        .expect("污染后重新物化");
    assert_eq!(again.path, asset.path);
    assert_eq!(
        fs::read(&again.path).expect("读回字节"),
        PNG,
        "等长污染也必须重写"
    );
    temp.verify(&again.path, &again.sha256)
        .expect("重写后可校验");
}

/// sha2 官方向量（FIPS 180-2 / NIST CAVP）：换成任何别的摘要都能被这组常量抓住。
#[test]
fn sha256_matches_official_vectors() {
    let scratch = Scratch::new("vectors");
    let temp = scratch.temp();

    for (bytes, expected) in [
        (
            b"".as_slice(),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855",
        ),
        (
            b"abc".as_slice(),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad",
        ),
        (
            b"abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq".as_slice(),
            "248d6a61d20638b8e5c026930c3e6039a33ce45964ff2167f6ecedd419db06c1",
        ),
        (
            b"abcdefghbcdefghicdefghijdefghijkefghijklfghijklmghijklmnhijklmnoijklmnopjklmnopqklmnopqrlmnopqrsmnopqrstnopqrstu"
                .as_slice(),
            "cf5b16a778af8380036ce59e7b0492370b249b11e8f07a51afac45037afee9d1",
        ),
    ] {
        let asset = temp.materialize(bytes, None).expect("物化");
        assert_eq!(
            asset.sha256,
            expected,
            "{} 字节输入的 sha256",
            bytes.len()
        );
    }

    // 一百万个 'a'：官方长消息向量。
    let million = vec![b'a'; 1_000_000];
    let asset = temp.materialize(&million, None).expect("物化");
    assert_eq!(
        asset.sha256,
        "cdc76e5c9914fb9281a1c7e284d73e67f1809a48a497200e046d39ccc7112cd0"
    );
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

/// 相对或空的 `XXT_TMP` 会让 `create_dir_all` 落进 CWD，与「工作区零写入」冲突。
#[test]
fn relative_or_empty_xxt_tmp_is_ignored() {
    let _guard = env_guard();
    let previous = std::env::var_os(temp::TMP_ENV);

    std::env::set_var(temp::TMP_ENV, "relative-tmp");
    let relative = temp::temp_root();
    std::env::set_var(temp::TMP_ENV, "");
    let empty = temp::temp_root();
    std::env::set_var(temp::TMP_ENV, "relative-tmp/xxt/assets");
    let nested = temp::temp_root();
    match previous {
        Some(value) => std::env::set_var(temp::TMP_ENV, value),
        None => std::env::remove_var(temp::TMP_ENV),
    }

    let system = std::env::temp_dir().join("xxt");
    assert_eq!(relative, system, "相对路径按未设置处理，不落到 CWD");
    assert_eq!(empty, system, "空值按未设置处理");
    assert_eq!(nested, system, "带分隔符的相对路径也不接受");
    assert!(relative.is_absolute(), "根永远是绝对路径");
}

#[test]
fn root_follows_harness_xxt_tmp() {
    let _guard = env_guard();
    let Some(dir) = std::env::var_os(temp::TMP_ENV) else {
        return;
    };
    // 相对值的口径在 relative_or_empty_xxt_tmp_is_ignored 里单独断言，这里跟随它。
    let dir = PathBuf::from(dir);
    let expected = if dir.is_absolute() {
        dir.join("xxt")
    } else {
        std::env::temp_dir().join("xxt")
    };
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

/// 让子进程在被 kill 时正处在物化与 staging 写入过程中：`kill` 之后两个目录里只允许
/// 完整文件或 `<名字>.tmp.<pid>`，不允许出现半截的最终名。
const CRASH_ENV: &str = "XXT_A2_CRASH_ROOT";

#[test]
fn kill_mid_materialize_leaves_only_tmp_or_complete() {
    if let Some(root) = std::env::var_os(CRASH_ENV) {
        crash_child(PathBuf::from(root));
    }

    let scratch = Scratch::new("kill");
    let root = scratch.root();
    let assets = root.join("assets");
    let staging = root.join("staging");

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
    while !has_complete(&assets) || !has_staging_orphan(&staging) {
        assert!(
            Instant::now() < deadline,
            "写者 20s 内没有同时写出完整 asset 与 staging 副本"
        );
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

    // staging 孤儿：kill 落在 `<staging>/<sha>/payload.bin` 的写入与 rename 之间时，
    // 留下的只能是 tmp 残片；rename 之后则是内容与目录名对得上的完整副本。
    for entry in fs::read_dir(&staging).expect("staging 目录存在") {
        let entry = entry.expect("目录项可读");
        let dir_name = entry
            .file_name()
            .to_str()
            .expect("文件名是 ASCII")
            .to_owned();
        assert!(
            is_hex64(&dir_name),
            "staging 下只允许 <sha256>/ 子目录，实际 {dir_name}"
        );
        for inner in fs::read_dir(entry.path()).expect("staging 子目录可读") {
            let inner = inner.expect("目录项可读");
            let name = inner
                .file_name()
                .to_str()
                .expect("文件名是 ASCII")
                .to_owned();
            if name == "payload.bin" {
                temp.verify(&inner.path(), &dir_name)
                    .expect("staging 里的完整副本必须对得上目录名");
            } else {
                let pid = name
                    .strip_prefix("payload.bin.tmp.")
                    .and_then(|pid| pid.parse::<u32>().ok());
                assert!(
                    pid.is_some(),
                    "staging 里只允许 payload.bin 或 payload.bin.tmp.<pid>，实际 {name}"
                );
            }
        }
    }

    // gc 底座必须能把孤儿收走：20ms 后 cutoff 一定晚于残留文件的 mtime，粗时钟粒度也不打紧。
    std::thread::sleep(Duration::from_millis(20));
    let report = temp
        .clean(Duration::ZERO, false)
        .expect("清掉 kill 留下的残片");
    assert!(
        report.removed.iter().any(|path| path.starts_with(&staging)),
        "staging 孤儿要在清理清单里：{:?}",
        report.removed
    );
    assert!(
        fs::read_dir(&staging)
            .expect("staging 目录还在")
            .next()
            .is_none(),
        "清理后 staging 不留条目"
    );
}

fn has_complete(dir: &Path) -> bool {
    let Ok(entries) = fs::read_dir(dir) else {
        return false;
    };
    entries
        .filter_map(|entry| entry.ok())
        .any(|entry| entry.file_name().to_str().is_some_and(is_complete))
}

/// staging 里已经出现一个带内容的 `<sha256>/` 子目录。
fn has_staging_orphan(dir: &Path) -> bool {
    let Ok(entries) = fs::read_dir(dir) else {
        return false;
    };
    entries
        .filter_map(|entry| entry.ok())
        .any(|entry| fs::read_dir(entry.path()).is_ok_and(|mut inner| inner.next().is_some()))
}

fn crash_child(root: PathBuf) -> ! {
    let temp = Temp::at(root);
    let mut nth: u64 = 0;
    let mut staged: Option<PathBuf> = None;
    loop {
        let mut bytes = vec![0x5au8; 4 * 1024 * 1024];
        bytes[..8].copy_from_slice(&nth.to_le_bytes());
        // 每次字节不同，所以每次都是新路径，写操作持续发生。
        let Ok(asset) = temp.materialize(&bytes, Some("application/octet-stream")) else {
            std::process::exit(2);
        };
        // staging 里只留一份：上一份在写新的之前删掉，否则跑到被杀时已经是几百 MB。
        if let Some(previous) = staged.take() {
            let _ = fs::remove_dir_all(previous);
        }
        staged = Some(stage_once(&temp, &asset.sha256, &bytes));
        nth += 1;
    }
}

/// 复刻 staging 的写入口径：`<staging>/<sha>/payload.bin` 先写 `.tmp.<pid>` 再 rename。
/// 被 kill 时盘上只可能是 tmp 残片或完整文件，这正是父进程要断言的两种形态。
fn stage_once(temp: &Temp, sha256: &str, bytes: &[u8]) -> PathBuf {
    let dir = temp.staging_dir().expect("建 staging").join(sha256);
    fs::create_dir_all(&dir).expect("建 staging 子目录");
    let tmp = dir.join(format!("payload.bin.tmp.{}", std::process::id()));
    fs::write(&tmp, bytes).expect("写 staging 临时文件");
    fs::rename(&tmp, dir.join("payload.bin")).expect("rename 到最终名");
    dir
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
    let nested_dir = staging.join("a".repeat(64));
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

/// 顶层四项被换成符号链接时，`read_dir` 会跟进目标目录并删掉其中的旧文件。
/// Windows 建目录链接需要开发者模式或管理员，建不出来就跳过。
#[test]
fn clean_skips_symlinked_subdir() {
    let scratch = Scratch::new("clean-symlink");
    let temp = scratch.temp();

    let outside = scratch.path.join("outside");
    fs::create_dir_all(&outside).expect("建符号链接目标目录");
    let victim = outside.join("keep.txt");
    fs::write(&victim, b"bytes").expect("写目标文件");
    set_mtime(&victim, SystemTime::now() - Duration::from_secs(2 * 3600));

    let assets = temp.assets_dir().expect("建 assets");
    fs::remove_dir(&assets).expect("assets 是空的，可以换成链接");
    if !link_dir(&outside, &assets) {
        eprintln!("当前账户建不了目录符号链接，跳过");
        return;
    }

    let report = temp
        .clean(Duration::from_secs(3600), false)
        .expect("遇到符号链接不报错");
    assert!(
        !report.removed.contains(&victim),
        "不得跟随符号链接：{:?}",
        report.removed
    );
    assert!(victim.exists(), "符号链接目标里的文件必须还在");
    assert!(
        fs::symlink_metadata(&assets)
            .expect("链接还在")
            .file_type()
            .is_symlink(),
        "clean 不动顶层子目录本身"
    );
}

/// 建目录符号链接；建不出来（Windows 无权限）返回 false。
fn link_dir(target: &Path, link: &Path) -> bool {
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(target, link).is_ok()
    }
    #[cfg(windows)]
    {
        std::os::windows::fs::symlink_dir(target, link).is_ok()
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = (target, link);
        false
    }
}
