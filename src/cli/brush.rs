//! `xxt brush probe` 的入口：参数翻成 `ProbeOptions`，再选回放、真账号或起点判定。
//!
//! 三种模式的唯一区别是数据从哪来；行的形状、报告的落点与退出码都在 `app::probe`。

use anyhow::{Context, Result};

use crate::app::probe::{self, CourseRef, ProbeOptions};
use crate::app::App;
use crate::cli::{BrushCommand, Cli, ProbeArgs};

pub async fn dispatch(cli: &Cli, command: &BrushCommand) -> Result<()> {
    match command {
        BrushCommand::Probe(args) => probe_command(cli, args).await,
    }
}

async fn probe_command(cli: &Cli, args: &ProbeArgs) -> Result<()> {
    let options = ProbeOptions {
        variants: probe::parse_variants(&args.variants)?,
        prefixes: probe::parse_prefixes(&args.prefix)?,
        once: args.once,
        jumps: args.jumps,
        report: args.report.clone(),
        course: args.course.as_deref().map(CourseRef::parse).transpose()?,
        object: args.object.clone(),
        job: args.job.clone(),
        knowledge: args.knowledge.clone(),
        scan_max: args.scan_max,
        start: args.start,
        duration: args.duration,
    };

    if args.resume_check {
        let report = options.report_path();
        let check = probe::resume_check(&report)?;
        if cli.json {
            println!(
                "{}",
                serde_json::to_string(&check).context("序列化 resume-check 失败")?
            );
        } else {
            println!("服务端 playTime  {} 秒", check.server_play_time);
            println!(
                "本地 checkpoint  {}",
                check
                    .local_checkpoint
                    .map(|secs| format!("{secs} 秒"))
                    .unwrap_or_else(|| "无（M1 不落 jobs 行）".to_owned())
            );
            println!("起点 startFrom   {} 秒", check.start_from);
            println!("报告             {}", report.display());
        }
        return Ok(());
    }

    let rows = match cli.replay() {
        Some(dir) => {
            let rows = probe::replay(dir, &options)?;
            if let Some(path) = &options.report {
                probe::write_rows(path, &rows)?;
                eprintln!("报告已写入 {}", path.display());
            }
            rows
        }
        None => {
            let app = App::open(paths()?, None)?;
            probe::live(&app, &options).await?
        }
    };

    for row in &rows {
        println!(
            "{}",
            serde_json::to_string(row).context("序列化探针行失败")?
        );
    }
    Ok(())
}

fn paths() -> Result<crate::config::Paths> {
    crate::config::Paths::resolve()
}
