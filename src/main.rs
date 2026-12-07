//! `xxt`：命令面入口。退出码映射只在这里发生（architecture.md §7）。

use std::process::ExitCode;

use anyhow::Result;
use clap::Parser;

use xxt::cli::{account, brush, exit, read, Cli, Command};

fn main() -> ExitCode {
    let cli = Cli::parse();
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
        match serde_json::to_string(&exit::envelope(error)) {
            Ok(text) => println!("{text}"),
            Err(err) => eprintln!("错误信封序列化失败：{err}；原始错误：{error:#}"),
        }
    } else {
        eprintln!("{error:#}");
    }
}
