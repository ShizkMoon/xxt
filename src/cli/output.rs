//! stdout 与 stderr 的唯一出口（architecture.md §4.2）。
//!
//! `--json` 时 stdout 只允许出现 `emit` 写的那一行 JSON：warning、进度、弃用提示一律走
//! `note` / `deprecated_note`。调用方判断成败只看退出码与 `xxt.error/v1` 的 `error.type`，
//! 不解析 stderr 文本。

use serde::Serialize;
use std::io::{self, Write};
pub fn emit<T>(value: &T) -> Result<(), String>
where
    T: Serialize + ?Sized,
{
    let line = serde_json::to_string(value).map_err(|err| format!("序列化 JSON 失败：{err}"))?;
    let mut stdout = io::stdout().lock();
    stdout
        .write_all(line.as_bytes())
        .and_then(|()| stdout.write_all(b"\n"))
        .and_then(|()| stdout.flush())
        .map_err(|err| format!("写 stdout 失败：{err}"))
}
pub fn note(message: &str) {
    eprintln!("{message}");
}
pub fn deprecated_note(message: &str) {
    eprintln!("弃用：{message}");
}
