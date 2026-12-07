//! 读组命令的入口（D12 读组 15 条 + 2 条弃用别名）。
//!
//! 这里只做三件事：解析参数、选输出格式、排版。流程在 `app::read`，错误分类在
//! `cli::exit`。文本形态按旧 `xxt` 的列口径排，`--json` 的键集与旧实现逐字对齐。

use anyhow::Result;

use crate::app::{read as read_app, App};
use crate::cli::account::print_json;
use crate::cli::{Cli, ExamCommand, HwCommand};
use crate::config::Paths;

fn open_app(cli: &Cli) -> Result<App> {
    App::open(
        Paths::resolve()?,
        cli.replay().map(|path| path.to_path_buf()),
    )
}

/// 有课拉不到的必须说：静默跳过等于让用户以为「没有作业/没有任务点」。
fn warn_failed(label: &str, failed: &[String]) {
    if failed.is_empty() {
        return;
    }
    let list = failed.join("、");
    eprintln!("{label}没拉到（可能未开放该功能）：{list}");
}

// ---------------------------------------------------------------- courses

pub async fn courses(cli: &Cli) -> Result<()> {
    let rows = read_app::courses(&open_app(cli)?).await?;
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
        let mark = if row.active { "*" } else { " " };
        println!(
            "{mark} {}\t{}\t{}/{}",
            row.name, teacher, row.courseid, row.clazzid
        );
    }
}

// ---------------------------------------------------------------- progress

pub async fn progress(cli: &Cli, all_courses: bool) -> Result<()> {
    let view = read_app::progress(&open_app(cli)?, all_courses).await?;
    warn_failed("这些课的章节", &view.failed);
    if cli.json {
        print_json(&view.rows)?;
        return Ok(());
    }
    if view.rows.is_empty() {
        println!("任务点全部完成");
        return Ok(());
    }
    for row in &view.rows {
        let width = 14usize;
        let filled = if row.total == 0 {
            0
        } else {
            (row.done as usize * width)
                .div_ceil(row.total.max(1) as usize)
                .min(width)
        };
        let bar = format!("{}{}", "█".repeat(filled), "░".repeat(width - filled));
        println!(
            "{}\t{bar} {}/{}\t差 {} 个",
            row.course, row.done, row.total, row.left
        );
    }
    Ok(())
}

// ---------------------------------------------------------------- chapters

pub async fn chapters(
    cli: &Cli,
    course: &str,
    clazzid: Option<&str>,
    todo_only: bool,
) -> Result<()> {
    let view = read_app::chapters(&open_app(cli)?, course, clazzid).await?;
    if cli.json {
        print_json(&view)?;
        return Ok(());
    }
    match view.progress {
        Some(progress) => println!(
            "{}\t任务点 {}/{}（差 {} 个）",
            view.course,
            progress.done,
            progress.total,
            progress.left()
        ),
        None => println!("{}\t（页面没给任务点总进度）", view.course),
    }
    // `--todo` 只留待完成的小节，同时把没有待办小节的一级章一起省掉。
    let mut skip_section = true;
    for (index, node) in view.nodes.iter().enumerate() {
        if node.level == 0 {
            skip_section = true;
            continue;
        }
        let pending = node.text.contains("待完成");
        if todo_only && !pending {
            continue;
        }
        if skip_section {
            // 章标题就是本节之前最近的那一级节点：按下标回看，不靠指针相等。
            if let Some(parent) = view.nodes[..index]
                .iter()
                .rev()
                .find(|other| other.level == 0)
            {
                println!("{}", parent.text);
            }
            skip_section = false;
        }
        println!("{}", node.text);
    }
    Ok(())
}

// ---------------------------------------------------------------- homework

pub async fn hw(cli: &Cli, command: &HwCommand) -> Result<()> {
    match command {
        HwCommand::List {
            course,
            clazzid,
            all_courses,
            all,
        } => {
            hw_list(
                cli,
                course.as_deref(),
                clazzid.as_deref(),
                *all_courses,
                *all,
            )
            .await
        }
        HwCommand::Show {
            course,
            index,
            clazzid,
        }
        | HwCommand::Info {
            course,
            index,
            clazzid,
        } => hw_show(cli, course, *index, clazzid.as_deref()).await,
    }
}

/// `hw list`。给了 `--course` 就是「这一门课」的视图（旧 `xxt hw-ls` 的形状），
/// 没给就是全学期截止看板。
async fn hw_list(
    cli: &Cli,
    course: Option<&str>,
    clazzid: Option<&str>,
    all_courses: bool,
    include_finished: bool,
) -> Result<()> {
    let list = read_app::hw_list(
        &open_app(cli)?,
        &read_app::HwQuery {
            course,
            clazzid,
            all_courses,
            include_finished,
        },
    )
    .await?;
    warn_failed("这些课的作业", &list.failed);
    if cli.json {
        print_json(&list.rows)?;
        return Ok(());
    }
    match course {
        // 单课视图：表头带总数与未交数，旧 `hw-ls` 的第二行就是它。
        Some(_) => {
            let tally = list.tallies.first();
            let (total, pending) = tally
                .map(|tally| (tally.total, tally.pending))
                .unwrap_or((0, 0));
            println!("共 {total} 份作业（{pending} 未交）");
            for row in &list.rows {
                let deadline = row.deadline.as_deref().unwrap_or("截止未知");
                println!("\t{}\t{}\t{deadline}\t{}", row.index, row.status, row.title);
            }
        }
        None => {
            if list.rows.is_empty() {
                println!("没有待交的作业");
                return Ok(());
            }
            for row in &list.rows {
                let deadline = row.deadline.as_deref().unwrap_or("截止未知");
                println!("{deadline}\t{}\t{}\t{}", row.course, row.status, row.title);
            }
        }
    }
    Ok(())
}

async fn hw_show(cli: &Cli, course: &str, index: u32, clazzid: Option<&str>) -> Result<()> {
    let detail = read_app::hw_show(&open_app(cli)?, course, index, clazzid).await?;
    if cli.json {
        print_json(&detail)?;
        return Ok(());
    }
    println!("{}\t第 {} 份作业", detail.course, detail.index);
    let field = |value: Option<&str>| value.map(str::to_owned).unwrap_or_else(|| "-".to_owned());
    println!("作业\t{}", field(detail.title.as_deref()));
    println!("状态\t{}", detail.status);
    println!(
        "题量\t{}",
        detail
            .question_count
            .map(|count| count.to_string())
            .unwrap_or_else(|| "-".to_owned())
    );
    println!(
        "满分\t{}",
        detail
            .full_score
            .map(|score| score.to_string())
            .unwrap_or_else(|| "-".to_owned())
    );
    let span = match (detail.start_time.as_deref(), detail.deadline.as_deref()) {
        (Some(start), Some(end)) => format!("{start} 至 {end}"),
        (Some(start), None) => start.to_owned(),
        (None, Some(end)) => end.to_owned(),
        (None, None) => "-".to_owned(),
    };
    println!("作答时间\t{span}");
    println!("得分\t{}", field(detail.score.as_deref()));
    Ok(())
}

/// 弃用别名：`hw-ls <course>` → `hw list --course <course>`（`architecture.md:576`）。
pub async fn hw_ls(cli: &Cli, course: &str, clazzid: Option<&str>) -> Result<()> {
    eprintln!("warning: `hw-ls` 已弃用，等价 `hw list`；下个版本移除");
    hw_list(cli, Some(course), clazzid, false, false).await
}

/// 弃用别名：`hw-info <course> <n>` → `hw show <course> <n>`（`architecture.md:577`）。
pub async fn hw_info(cli: &Cli, course: &str, index: u32, clazzid: Option<&str>) -> Result<()> {
    eprintln!("warning: `hw-info` 已弃用，等价 `hw show`；下个版本移除");
    hw_show(cli, course, index, clazzid).await
}

// ---------------------------------------------------------------- notice

pub async fn notice(
    cli: &Cli,
    limit: usize,
    unread: bool,
    kw: Option<&str>,
    full: bool,
) -> Result<()> {
    let view = read_app::notice(
        &open_app(cli)?,
        &read_app::NoticeArgs {
            limit,
            unread_only: unread,
            keyword: kw,
        },
    )
    .await?;
    if cli.json {
        print_json(&view.notices)?;
        return Ok(());
    }
    if view.notices.is_empty() {
        println!("没有通知");
        return Ok(());
    }
    for item in &view.notices {
        let mark = if item.unread { "●" } else { "·" };
        println!("{mark} {}", item.title);
        println!("   {} · {}", item.sender, item.time);
        if full {
            for line in item.content.lines() {
                println!("   {line}");
            }
        }
    }
    Ok(())
}

// ---------------------------------------------------------------- schedule

pub async fn today(cli: &Cli) -> Result<()> {
    let rows = read_app::today(&open_app(cli)?).await?;
    if cli.json {
        print_json(&rows)?;
        return Ok(());
    }
    if rows.is_empty() {
        println!("今天没有课");
        return Ok(());
    }
    for row in &rows {
        println!(
            "{}\t{}\t{}\t{}",
            row.start, row.name, row.location, row.state
        );
    }
    Ok(())
}

pub async fn next(cli: &Cli) -> Result<()> {
    let hit = read_app::next(&open_app(cli)?).await?;
    if cli.json {
        print_json(&hit)?;
        return Ok(());
    }
    let Some(hit) = hit else {
        println!("未来两周没有课（假期或课表未排）");
        return Ok(());
    };
    let when = match hit.days_ahead {
        0 => "今天".to_owned(),
        1 => "明天".to_owned(),
        days => format!("{days} 天后"),
    };
    println!("{}\t{} - {}（{}）", hit.name, hit.start, hit.end, when);
    if !hit.location.is_empty() || !hit.teacher.is_empty() {
        println!("{}\t{}", hit.location, hit.teacher);
    }
    println!("还有 {} 分钟", hit.minutes_left);
    Ok(())
}

pub async fn week(cli: &Cli, week: Option<u32>) -> Result<()> {
    let view = read_app::week(&open_app(cli)?, week).await?;
    if cli.json {
        print_json(&view.rows)?;
        return Ok(());
    }
    let monday = view
        .monday
        .map(|day| day.month_day())
        .unwrap_or_else(|| "?".to_owned());
    println!("第 {} 教学周\t{}", view.week, monday);
    if view.rows.is_empty() {
        println!("这一周没有课");
        return Ok(());
    }
    let mut last = String::new();
    for row in &view.rows {
        if row.date != last {
            println!("{}", row.date);
            last = row.date.clone();
        }
        println!(
            "  {}-{}\t{}\t{}\t{}",
            row.start, row.end, row.name, row.location, row.teacher
        );
    }
    Ok(())
}

pub async fn ics(cli: &Cli, out: &std::path::Path, name: Option<&str>) -> Result<()> {
    let export = read_app::ics(&open_app(cli)?, out, name).await?;
    if cli.json {
        print_json(&export)?;
        return Ok(());
    }
    println!(
        "已导出：{}（{} 节课，含 30 分钟前提醒）",
        export.path, export.events
    );
    Ok(())
}

// ---------------------------------------------------------------- materials

pub async fn materials(
    cli: &Cli,
    course: &str,
    clazzid: Option<&str>,
    find: Option<&str>,
    depth: u32,
) -> Result<()> {
    let items = read_app::materials(
        &open_app(cli)?,
        &read_app::MaterialSearch {
            course,
            clazzid,
            find,
            depth,
        },
    )
    .await?;
    if cli.json {
        print_json(&items)?;
        return Ok(());
    }
    if items.is_empty() {
        println!("（空）");
        return Ok(());
    }
    for item in &items {
        let name = item.path.as_deref().unwrap_or(&item.name);
        println!("{}\t{}\t[{}]", item.kind, name, item.data_id);
    }
    Ok(())
}

pub async fn download(
    cli: &Cli,
    course: &str,
    clazzid: Option<&str>,
    id: Option<i64>,
    find: Option<&str>,
    out: &std::path::Path,
) -> Result<()> {
    let outcome = read_app::download(
        &open_app(cli)?,
        &read_app::DownloadArgs {
            course,
            clazzid,
            data_id: id,
            find,
            out_dir: out,
        },
    )
    .await?;
    if cli.json {
        print_json(&outcome)?;
        return Ok(());
    }
    println!("已下载：{}（{} KB）", outcome.path, outcome.bytes / 1024);
    Ok(())
}

// ---------------------------------------------------------------- pan / exam

pub async fn pan(cli: &Cli, folder: Option<&str>) -> Result<()> {
    let listing = read_app::pan(&open_app(cli)?, folder).await?;
    if cli.json {
        print_json(&listing)?;
        return Ok(());
    }
    println!("{}（{} 项）", listing.location, listing.total);
    for item in &listing.items {
        let size = item.size.as_deref().unwrap_or("-");
        println!("{}\t{}\t{}\t[{}]", item.kind, item.name, size, item.id);
    }
    Ok(())
}

pub async fn exam(cli: &Cli, command: &ExamCommand) -> Result<()> {
    let ExamCommand::List { all } = command;
    let rows = read_app::exam_list(&open_app(cli)?, *all).await?;
    if cli.json {
        print_json(&rows)?;
        return Ok(());
    }
    if rows.is_empty() {
        println!("没有考试安排");
        return Ok(());
    }
    for row in &rows {
        println!(
            "{}\t{} - {}\t{}\t{}\t{}",
            row.name,
            row.start.iso_minute(),
            row.end.iso_minute(),
            row.duration_min,
            row.status,
            row.answer
        );
    }
    Ok(())
}
