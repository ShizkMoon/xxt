//! 读组命令的入口：M0 只有 courses。

use anyhow::Result;

use crate::app::{read as read_app, App};
use crate::cli::account::print_json;
use crate::cli::Cli;
use crate::config::Paths;

pub async fn courses(cli: &Cli) -> Result<()> {
    let app = App::open(
        Paths::resolve()?,
        cli.replay().map(|path| path.to_path_buf()),
    )?;
    let rows = read_app::courses(&app).await?;
    if cli.json {
        print_json(&rows)?;
    } else {
        print_courses(&rows);
    }
    Ok(())
}

fn print_courses(rows: &[read_app::CourseRow]) {
    println!("共 {} 门课", rows.len());
    for row in rows {
        let teacher = if row.teacher.is_empty() {
            "-"
        } else {
            row.teacher.as_str()
        };
        println!(
            "{}\t{}\t{}\t{}",
            row.name, teacher, row.courseid, row.clazzid
        );
    }
}
