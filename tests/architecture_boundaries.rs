//! 架构边界守卫：分层方向与 pack 独立性。
//!
//! 只扫描非注释行，避免文档链接触发误报。

use std::path::{Path, PathBuf};

const PACKS: [&str; 5] = ["study", "answer", "library", "checkin", "captcha"];
const KERNEL_FORBIDDEN: [&str; 7] = [
    "chaoxing", "packs", "serve", "control", "cli", "agent", "mcp",
];

fn rust_files(dir: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let Ok(entries) = std::fs::read_dir(dir) else {
        return out;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            out.extend(rust_files(&path));
        } else if path.extension().is_some_and(|ext| ext == "rs") {
            out.push(path);
        }
    }
    out.sort();
    out
}

fn code_lines(path: &Path) -> Vec<(usize, String)> {
    let source = std::fs::read_to_string(path).expect("读取源码");
    let mut block_depth = 0usize;
    let mut out = Vec::new();
    for (index, raw) in source.lines().enumerate() {
        let mut line = String::new();
        let bytes = raw.as_bytes();
        let mut i = 0;
        while i < bytes.len() {
            if block_depth > 0 {
                if i + 1 < bytes.len() && bytes[i] == b'*' && bytes[i + 1] == b'/' {
                    block_depth -= 1;
                    i += 2;
                } else {
                    i += 1;
                }
            } else if i + 1 < bytes.len() && bytes[i] == b'/' && bytes[i + 1] == b'/' {
                break;
            } else if i + 1 < bytes.len() && bytes[i] == b'/' && bytes[i + 1] == b'*' {
                block_depth += 1;
                i += 2;
            } else {
                line.push(bytes[i] as char);
                i += 1;
            }
        }
        out.push((index + 1, line));
    }
    out
}

fn root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
}

#[test]
fn kernel_does_not_depend_on_outer_layers() {
    let mut violations = Vec::new();
    for file in rust_files(&root().join("src/kernel")) {
        for (line_no, line) in code_lines(&file) {
            for module in KERNEL_FORBIDDEN.into_iter().chain(["services"]) {
                let needle = format!("crate::{module}");
                if line.contains(&needle) {
                    violations.push(format!(
                        "{}:{} 使用了 {}",
                        file.strip_prefix(root()).unwrap_or(&file).display(),
                        line_no,
                        needle
                    ));
                }
            }
        }
    }
    assert!(
        violations.is_empty(),
        "内核越层依赖：\n{}",
        violations.join("\n")
    );
}

#[test]
fn packs_do_not_import_each_other_directly() {
    let practice = [
        "crate::control",
        "crate::cli",
        "crate::serve",
        "crate::agent",
        "crate::mcp",
    ];
    let mut violations = Vec::new();
    for file in rust_files(&root().join("src/packs")) {
        let rel = file.strip_prefix(root()).unwrap_or(&file);
        let rel_str = rel.to_string_lossy().replace('\\', "/");
        let mut parts = rel_str.split('/');
        let first = parts.next();
        let second = parts.next();
        if first != Some("src") || second != Some("packs") {
            continue;
        }
        let pack = parts.next();
        let Some(pack) = pack else { continue };
        let is_root_file = pack == "mod.rs";
        let pack_name = if is_root_file { "" } else { pack };
        for (line_no, line) in code_lines(&file) {
            if is_root_file {
                continue;
            }
            for name in PACKS {
                if pack_name == "shared" || pack_name != name {
                    let needle = format!("crate::packs::{name}");
                    if line.contains(&needle) {
                        violations.push(format!("{rel_str}:{line_no} 跨包引用 {needle}"));
                    }
                }
                if pack_name == "shared" || pack_name != name {
                    let needle = format!("super::super::{name}");
                    if line.contains(&needle) {
                        violations.push(format!("{rel_str}:{line_no} 跨包引用 {needle}"));
                    }
                }
            }
            for forbidden in practice {
                if line.contains(forbidden) {
                    violations.push(format!("{rel_str}:{line_no} 使用了外层模块 {forbidden}"));
                }
            }
        }
    }
    assert!(
        violations.is_empty(),
        "pack 边界违规：\n{}",
        violations.join("\n")
    );
}

#[test]
fn source_modules_start_with_module_documentation() {
    let mut violations = Vec::new();
    for base in [root().join("src"), root().join("crates/xxt-core/src")] {
        for file in rust_files(&base) {
            let rel = file.strip_prefix(root()).unwrap_or(&file);
            let rel_str = rel.to_string_lossy().replace('\\', "/");
            if rel_str.contains("/tests/") || file.file_name().is_some_and(|n| n == "tests.rs") {
                continue;
            }
            let source = std::fs::read_to_string(&file).expect("读取源码");
            if !source.trim_start().starts_with("//!") {
                violations.push(rel_str);
            }
        }
    }
    assert!(
        violations.is_empty(),
        "以下源码模块缺少文件级文档（//!）：\n{}",
        violations.join("\n")
    );
}

#[test]
fn core_contract_stays_pure() {
    let forbidden = [
        "tokio::",
        "reqwest::",
        "rusqlite::",
        "clap::",
        "std::fs",
        "std::net",
    ];
    let mut violations = Vec::new();
    for file in rust_files(&root().join("crates/xxt-core/src")) {
        for (line_no, line) in code_lines(&file) {
            for needle in forbidden {
                if line.contains(needle) {
                    violations.push(format!(
                        "{}:{} 出现 IO 依赖 {needle}",
                        file.strip_prefix(root()).unwrap_or(&file).display(),
                        line_no
                    ));
                }
            }
        }
    }
    assert!(
        violations.is_empty(),
        "xxt-core 必须保持纯契约：\n{}",
        violations.join("\n")
    );
}

#[test]
fn unsafe_code_is_confined_to_platform_boundaries() {
    let allowed = [
        "src/agent/driver.rs",
        "src/agent/workspace.rs",
        "src/cli/input.rs",
        "src/serve/lock.rs",
    ];
    let mut violations = Vec::new();
    for base in [root().join("src"), root().join("crates/xxt-core/src")] {
        for file in rust_files(&base) {
            let rel = file.strip_prefix(root()).unwrap_or(&file);
            let rel_str = rel.to_string_lossy().replace('\\', "/");
            if allowed.contains(&rel_str.as_str()) {
                continue;
            }
            for (line_no, line) in code_lines(&file) {
                if line.contains("unsafe {")
                    || line.contains("unsafe fn")
                    || line.contains("unsafe extern")
                    || line.contains("unsafe impl")
                {
                    violations.push(format!("{rel_str}:{line_no} 使用了 unsafe"));
                }
            }
        }
    }
    assert!(
        violations.is_empty(),
        "unsafe 只能出现在平台 FFI 白名单文件：\n{}",
        violations.join("\n")
    );
}
