//! `xxt`：v2 命令面入口。stdout 只有一个 JSON 对象或 NDJSON 事件流。

#![deny(unsafe_code)]
#![allow(clippy::nonstandard_macro_braces)]

use std::process::ExitCode;

use clap::Parser;

use xxt::cli::output;
use xxt::cli::{Cli, CliError};
use xxt::kernel::error::KernelError;

/// 参数解析错误沿用 Usage 的退出码 2。
const USAGE_EXIT_CODE: u8 = 2;

fn main() -> ExitCode {
    xxt::kernel::logging::init();
    // `try_parse` 而不是 `parse`：参数错误走统一退出码 2。
    let cli = match Cli::try_parse() {
        Ok(cli) => cli,
        Err(error) => return argument_error(&error),
    };
    let runtime = match tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(err) => {
            let error = KernelError::internal(format!("构造 tokio 运行时失败：{err}"));
            if is_mcp_command(&cli.command) {
                eprintln!("xxt mcp 启动失败：{}", error.message());
            } else if let Err(failure) = output::emit(&error.envelope()) {
                eprintln!("错误信封写 stdout 失败：{failure}");
            }
            return ExitCode::from(error.exit_code());
        }
    };
    match runtime.block_on(xxt::cli::run(&cli)) {
        Ok(()) => ExitCode::SUCCESS,
        Err(CliError::Kernel(error)) => {
            if is_mcp_command(&cli.command) {
                // `xxt mcp` 启动失败也不写 stdout：MCP 客户端只应看到 JSON-RPC 行。
                eprintln!("xxt mcp 启动失败：{}", error.message());
            } else if let Err(failure) = output::emit(&error.envelope()) {
                eprintln!(
                    "错误信封写 stdout 失败：{failure}；原始错误：{}",
                    error.message()
                );
            }
            ExitCode::from(error.exit_code())
        }
        Err(CliError::Silent(code)) => ExitCode::from(code),
    }
}

fn is_mcp_command(command: &xxt::cli::Command) -> bool {
    matches!(command, xxt::cli::Command::Mcp)
}

/// argv 解析失败：`--json` 时 stdout 给一个 `xxt.error/v1` 用法错误信封，其余保持
/// clap 的人读输出。两种都是退出码 2；`--help` / `--version` 是 0。
fn argument_error(error: &clap::Error) -> ExitCode {
    if error.exit_code() == 0 {
        if let Err(failure) = error.print() {
            eprintln!("写帮助失败：{failure}");
        }
        return ExitCode::SUCCESS;
    }

    if let Err(failure) = error.print() {
        eprintln!("写用法失败：{failure}");
    }
    if json_requested() && !mcp_invocation() {
        let usage = KernelError::usage(clap_message(error));
        if let Err(failure) = output::emit(&usage.envelope()) {
            eprintln!("错误信封写 stdout 失败：{failure}");
        }
    }
    ExitCode::from(USAGE_EXIT_CODE)
}

/// argv 指向 `xxt ... mcp` 子命令时，参数错误也不向 stdout 写 xxt.error/v1 信封。
fn mcp_invocation() -> bool {
    let mut args = std::env::args_os().skip(1);
    while let Some(arg) = args.next() {
        let Some(text) = arg.to_str() else {
            return false;
        };
        if text == "--" {
            break;
        }
        if matches!(
            text,
            "--profile" | "--data-dir" | "--config" | "--server" | "--key-file"
        ) {
            let _ = args.next();
            continue;
        }
        if text.starts_with('-') {
            continue;
        }
        return text == "mcp";
    }
    false
}

fn json_requested() -> bool {
    std::env::args_os()
        .skip(1)
        .any(|arg| arg.to_str() == Some("--json"))
}

fn clap_message(error: &clap::Error) -> String {
    let rendered = error.to_string();
    let mut message = String::new();
    for line in rendered.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with("Usage:") || line.starts_with("For more information")
        {
            break;
        }
        if !message.is_empty() {
            message.push(' ');
        }
        message.push_str(line.strip_prefix("error: ").unwrap_or(line));
    }
    if message.is_empty() {
        "参数错误".to_owned()
    } else {
        message
    }
}
