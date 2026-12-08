//! `xxt`：命令面入口。退出码映射只在这里发生（architecture.md §7）。

use std::process::ExitCode;

use anyhow::Result;
use clap::Parser;

use xxt::cli::{account, brush, exit, output, read, Cli, Command};
use xxt::contract::ContractError;

fn main() -> ExitCode {
    // `try_parse` 而不是 `parse`：参数错误也要走 `error.type = Usage` 的信封与码 2，
    // 而 `parse` 会自己 `exit(2)`，stdout 什么都没有。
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
            report(
                &cli,
                &anyhow::Error::from(err).context("构造 tokio 运行时失败"),
            );
            return ExitCode::from(exit::ExitCode::Transport.code());
        }
    };
    match runtime.block_on(run(&cli)) {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            report(&cli, &err);
            ExitCode::from(exit::ExitCode::of(&err).code())
        }
    }
}

async fn run(cli: &Cli) -> Result<()> {
    match &cli.command {
        Command::Login {
            phone,
            password_stdin,
        } => account::login(cli, phone, *password_stdin).await,
        Command::Whoami => account::whoami(cli).await,
        Command::Courses => read::courses(cli).await,
        Command::Progress { all_courses } => read::progress(cli, *all_courses).await,
        Command::Chapters {
            course,
            clazzid,
            todo,
        } => read::chapters(cli, course, clazzid.as_deref(), *todo).await,
        Command::Hw { command } => read::hw(cli, command).await,
        Command::HwLs { course, clazzid } => read::hw_ls(cli, course, clazzid.as_deref()).await,
        Command::HwInfo {
            course,
            index,
            clazzid,
        } => read::hw_info(cli, course, *index, clazzid.as_deref()).await,
        Command::Notice {
            limit,
            unread,
            kw,
            full,
        } => read::notice(cli, *limit, *unread, kw.as_deref(), *full).await,
        Command::Today => read::today(cli).await,
        Command::Next => read::next(cli).await,
        Command::Week { week } => read::week(cli, *week).await,
        Command::Ics { output, name } => read::ics(cli, output, name.as_deref()).await,
        Command::Materials {
            course,
            clazzid,
            find,
            depth,
        } => read::materials(cli, course, clazzid.as_deref(), find.as_deref(), *depth).await,
        Command::Download {
            course,
            clazzid,
            id,
            find,
            out,
        } => read::download(cli, course, clazzid.as_deref(), *id, find.as_deref(), out).await,
        Command::Pan { folder } => read::pan(cli, folder.as_deref()).await,
        Command::Exam { command } => read::exam(cli, command).await,
        Command::Doctor { online } => account::doctor_command(cli, *online).await,
        Command::Status { probe } => account::status(cli, *probe).await,
        Command::Brush { command } => brush::dispatch(cli, command).await,
    }
}

fn report(cli: &Cli, error: &anyhow::Error) {
    if cli.json {
        if let Err(failure) = output::emit(&exit::envelope(error)) {
            eprintln!("错误信封写 stdout 失败：{failure}；原始错误：{error:#}");
        }
    } else {
        eprintln!("{error:#}");
    }
}

/// argv 解析失败：`--json` 时 stdout 给一个 `xxt.error/v1`（`error.type = Usage`），
/// 其余情况保持 clap 的人读输出。两种都是退出码 2；`--help` / `--version` 是 0。
fn argument_error(error: &clap::Error) -> ExitCode {
    if error.exit_code() == 0 {
        // `--help` 与 `--version` 的正文本来就该给人看，原样出去。
        if let Err(failure) = error.print() {
            eprintln!("写帮助失败：{failure}");
        }
        return ExitCode::SUCCESS;
    }

    // 用法永远进 stderr；`--json` 的 stdout 只留给信封那一个对象。
    if let Err(failure) = error.print() {
        eprintln!("写用法失败：{failure}");
    }
    let usage = exit::ExitCode::Usage;
    if json_requested() {
        let failure = anyhow::Error::new(ContractError::usage(clap_message(error)));
        if let Err(failure) = output::emit(&exit::envelope(&failure)) {
            eprintln!("错误信封写 stdout 失败：{failure}");
        }
    }
    ExitCode::from(usage.code())
}

/// 解析已经失败，`--json` 只能从原始 argv 里找：它在 `Cli` 里，但 `Cli` 没构造出来。
fn json_requested() -> bool {
    std::env::args_os()
        .skip(1)
        .any(|arg| arg.to_str() == Some("--json"))
}

/// clap 的一行消息：去掉 `error:` 前缀与 Usage/help 尾巴，信封的 `error.message` 只放这一句。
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
