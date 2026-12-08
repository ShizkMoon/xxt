//! stdout 与 stderr 的唯一出口（architecture.md §4.2）。
//!
//! `--json` 时 stdout 只允许出现 `emit` 写的那一行 JSON：warning、进度、弃用提示一律走
//! `note` / `deprecated_note`。调用方判断成败只看退出码与 `xxt.error/v1` 的 `error.type`，
//! 不解析 stderr 文本。

use std::io::{self, Write};

use anyhow::{Context, Result};
use serde::Serialize;

/// 写一行紧凑 JSON 到 stdout 并换行。序列化失败是程序员错误，但这里不 panic：
/// 调用方拿到 `Err` 后由 `main` 换成错误信封，两者都只有一个 stdout 形状。
pub fn emit<T>(value: &T) -> Result<()>
where
    T: Serialize + ?Sized,
{
    let line = serde_json::to_string(value).context("序列化 JSON 失败")?;
    let mut stdout = io::stdout().lock();
    stdout
        .write_all(line.as_bytes())
        .and_then(|()| stdout.write_all(b"\n"))
        .and_then(|()| stdout.flush())
        .context("写 stdout 失败")
}

/// 人读进度与警告。`--json` 时也只进 stderr，不碰 stdout。
pub fn note(message: &str) {
    eprintln!("{message}");
}

/// 弃用提示固定前缀，脚本可以按前缀过滤；它从不进 stdout。
pub fn deprecated_note(message: &str) {
    eprintln!("弃用：{message}");
}
