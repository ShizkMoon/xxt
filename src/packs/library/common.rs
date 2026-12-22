//! 读侧命令共用的课程定位、作业定位与截止时间口径。

use serde_json::json;
use xxt_core::contract::v2::{ErrorCode, NextStep};

use crate::chaoxing::Platform;
use crate::kernel::error::KernelError;
use crate::kernel::store::Store;
use crate::proto::model::{Course, Date, DateTime, HomeworkItem};

/// 课程关键词定位：先精确同名，再唯一包含；多个候选返回 `AmbiguousTarget`。
pub async fn resolve_course(
    platform: &Platform,
    store: &mut Store,
    profile_id: i64,
    keyword: &str,
    clazzid: Option<&str>,
) -> Result<Course, KernelError> {
    resolve_course_selector(platform, store, profile_id, Some(keyword), None, clazzid).await
}

/// 按课程名、课程 id 与班号共同定位：任一选择条件都可在 `course list/show` 的
/// `courseid` / `clazzid` 中找到；同名课程用 id 唯一消歧。
pub async fn resolve_course_selector(
    platform: &Platform,
    store: &mut Store,
    profile_id: i64,
    keyword: Option<&str>,
    course_id: Option<&str>,
    clazzid: Option<&str>,
) -> Result<Course, KernelError> {
    let keyword = keyword.map(str::trim).filter(|value| !value.is_empty());
    let course_id = course_id.map(str::trim).filter(|value| !value.is_empty());
    let clazzid = clazzid.map(str::trim).filter(|value| !value.is_empty());
    if keyword.is_none() && course_id.is_none() && clazzid.is_none() {
        return Err(KernelError::invalid_args(
            "至少提供课程名、course_id 或 clazzid 之一",
        ));
    }
    let courses = platform.courses(store, profile_id).await?;
    let mut scoped: Vec<&Course> = courses.iter().collect();
    if let Some(id) = course_id {
        scoped.retain(|course| course.courseid == id);
        if scoped.is_empty() {
            return Err(
                KernelError::new(ErrorCode::NotFound, format!("没有课程 id {id} 的课程"))
                    .with_next(NextStep::Fix {
                        hint: "运行 xxt course list --view full 查看 courseid 与 clazzid"
                            .to_string(),
                    }),
            );
        }
    }
    if let Some(clazz) = clazzid {
        scoped.retain(|course| course.clazzid == clazz);
        if scoped.is_empty() {
            return Err(
                KernelError::new(ErrorCode::NotFound, format!("没有班号 {clazz} 的课程"))
                    .with_next(NextStep::Fix {
                        hint: "运行 xxt course list --view full 查看课程班号".to_string(),
                    }),
            );
        }
    }

    let matches: Vec<&Course> = match keyword {
        Some(keyword) => {
            let exact: Vec<&Course> = scoped
                .iter()
                .copied()
                .filter(|course| course.name == keyword)
                .collect();
            let named: Vec<&Course> = if exact.is_empty() {
                scoped
                    .iter()
                    .copied()
                    .filter(|course| course.name.contains(keyword))
                    .collect()
            } else {
                exact
            };
            if named.is_empty() {
                scoped
                    .iter()
                    .copied()
                    .filter(|course| course.courseid == keyword || course.clazzid == keyword)
                    .collect()
            } else {
                named
            }
        }
        None => scoped,
    };
    match matches.as_slice() {
        [course] => Ok((*course).clone()),
        [] => Err(KernelError::new(
            ErrorCode::NotFound,
            format!("未找到包含「{}」的课程", keyword.unwrap_or_default()),
        )
        .with_next(NextStep::Fix {
            hint: "运行 xxt course list 查看课程名/courseid 后重试".to_string(),
        })),
        many => {
            let candidates: Vec<serde_json::Value> = many
                .iter()
                .map(|course| {
                    json!({
                        "name": course.name,
                        "courseid": course.courseid,
                        "clazzid": course.clazzid,
                    })
                })
                .collect();
            Err(KernelError::new(
                ErrorCode::AmbiguousTarget,
                format!("课程选择匹配到 {} 门课", candidates.len()),
            )
            .with_details(json!({ "candidates": candidates }))
            .with_next(NextStep::Fix {
                hint: "用 --course-id 与 --clazzid 指定课程和班号".to_string(),
            }))
        }
    }
}

/// 在作业列表里按页面序号取一项。
pub async fn resolve_work_item(
    platform: &Platform,
    store: &mut Store,
    profile_id: i64,
    course: &Course,
    index: u32,
) -> Result<HomeworkItem, KernelError> {
    if index == 0 {
        return Err(KernelError::invalid_args("作业序号从 1 开始"));
    }
    let list = platform
        .homework_list(store, profile_id, course.clone())
        .await?;
    list.items
        .into_iter()
        .find(|item| item.index == index)
        .ok_or_else(|| {
            KernelError::new(
                ErrorCode::InvalidArgs,
                format!("「{}」的作业序号 {index} 越界", course.name),
            )
            .with_next(NextStep::Fix {
                hint: "先运行 xxt homework list 查看可用序号".to_string(),
            })
        })
}

/// 未交判据（旧读侧 `is_pending`）：状态里出现已交/已批词即视为已完成。
pub fn is_pending(status: &str) -> bool {
    const DONE: [&str; 5] = ["已完成", "已提交", "待批阅", "已批阅", "已批改"];
    if status.trim().is_empty() {
        return true;
    }
    !DONE.iter().any(|mark| status.contains(mark))
}

/// 把页面 `MM-DD HH:MM` 补成离今天最近的年份；已有年份或解析不了返回 None。
pub fn nearest_datetime(text: &str, today: Date) -> Option<DateTime> {
    let (month, day, minute) = parse_month_day_clock(text)?;
    let mut best: Option<DateTime> = None;
    for year in [today.year - 1, today.year, today.year + 1] {
        let date = Date::new(year, month, day);
        let normalized = Date::from_days(date.to_days());
        if normalized.month != month || normalized.day != day {
            continue;
        }
        let when = DateTime::new(date, minute);
        let distance = (when.date.to_days() - today.to_days()).abs();
        let replace = match best {
            None => true,
            Some(known) => distance < (known.date.to_days() - today.to_days()).abs(),
        };
        if replace {
            best = Some(when);
        }
    }
    best
}

/// 列表/详情统一输出 `YYYY-MM-DD HH:MM`；补不出年份时保留原文。
pub fn format_deadline(text: &str, today: Date) -> String {
    match nearest_datetime(text, today) {
        Some(when) => when.iso_minute(),
        None => text.to_owned(),
    }
}

pub fn parse_deadline(text: &str, today: Date) -> Option<DateTime> {
    DateTime::parse(text).or_else(|| nearest_datetime(text, today))
}

fn parse_month_day_clock(text: &str) -> Option<(u32, u32, u32)> {
    let text = text.trim();
    let time_part = text.split_once(' ').map(|(_, time)| time).unwrap_or("");
    let date_part = text.split_whitespace().next().unwrap_or("");
    let mut date = date_part.split('-');
    let month: u32 = date.next()?.parse().ok()?;
    let day: u32 = date.next()?.parse().ok()?;
    if date.next().is_some() {
        return None;
    }
    let minute = DateTime::parse_clock(time_part)?;
    Some((month, day, minute))
}

/// 命令参数里的课程关键词归一：去首尾空白并拒绝空串。
pub fn course_keyword(raw: &str) -> Result<String, KernelError> {
    let value = raw.trim();
    if value.is_empty() {
        return Err(KernelError::invalid_args("课程关键词不能为空"));
    }
    Ok(value.to_owned())
}

/// 班号归一：空串视为未指定。
pub fn optional_clazzid(raw: Option<String>) -> Option<String> {
    raw.map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
}

/// `index` / `n` 双入口归一：两者都给时必须一致，且序号从 1 开始。
pub fn resolve_index(index: Option<u32>, n: Option<u32>) -> Result<u32, KernelError> {
    let value = match (index, n) {
        (Some(left), Some(right)) if left != right => {
            return Err(KernelError::invalid_args("index 与 n 不一致"));
        }
        (Some(value), _) | (None, Some(value)) => value,
        (None, None) => return Err(KernelError::invalid_args("缺少作业序号 index")),
    };
    if value == 0 {
        return Err(KernelError::invalid_args("作业序号从 1 开始"));
    }
    Ok(value)
}

/// `material` / `material_id` 双入口归一：两者都给时必须一致，且编号为正。
pub fn resolve_material_id(
    material: Option<i64>,
    material_id: Option<i64>,
) -> Result<Option<i64>, KernelError> {
    let value = match (material, material_id) {
        (Some(left), Some(right)) if left != right => {
            return Err(KernelError::invalid_args("material 与 material_id 不一致"));
        }
        (Some(value), _) | (None, Some(value)) => Some(value),
        (None, None) => None,
    };
    if let Some(value) = value {
        if value <= 0 {
            return Err(KernelError::invalid_args("material 必须是正整数"));
        }
    }
    Ok(value)
}
