//! `xxt`：命令面入口。退出码映射只在这里发生（architecture.md §7）。

use std::process::ExitCode;

use anyhow::Result;
use clap::Parser;

use xxt::cli::{account, exit, read, Cli, Command};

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
        Command::Doctor { online } => account::doctor_command(cli, *online).await,
        Command::Status { probe } => account::status(cli, *probe).await,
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
