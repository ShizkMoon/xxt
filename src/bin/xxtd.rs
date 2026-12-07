//! `xxtd`：daemon 入口。守护进程本身随 M6 落地（architecture.md 的里程碑口径）。
//!
//! M6 之前这个 bin 有用且不撒谎：不带参数时跑一遍与 `xxt doctor` 相同的四项自检并给退出码，
//! 可当部署后的冒烟检查。参数面故意为空——daemon 的 flag（并发、间隔）等执行器就位再加。

use std::process::ExitCode;

use xxt::cli::exit::ExitCode as XxtExit;
use xxt::config::Paths;
use xxt::doctor;

fn main() -> ExitCode {
    let paths = match Paths::resolve() {
        Ok(paths) => paths,
        Err(err) => {
            eprintln!("{err:#}");
            return ExitCode::from(XxtExit::Transport.code());
        }
    };
    let runtime = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(err) => {
            eprintln!("构造 tokio 运行时失败：{err}");
            return ExitCode::from(XxtExit::Transport.code());
        }
    };
    let report = runtime.block_on(async { doctor::run(&paths, false).await });
    println!(
        "xxtd {}（daemon 由 M6 提供，当前只做自检）",
        env!("CARGO_PKG_VERSION")
    );
    println!("配置目录  {}", paths.root().display());
    for check in &report.checks {
        let mark = if check.ok { "ok  " } else { "FAIL" };
        println!("{:<18}{}", check.name, mark);
        if let Some(warning) = &check.warning {
            println!("{:<18}警告：{warning}", "");
        }
        if let Some(detail) = &check.detail {
            println!("{:<18}{detail}", "");
        }
    }
    if report.all_ok() {
        ExitCode::SUCCESS
    } else {
        ExitCode::from(XxtExit::Transport.code())
    }
}
