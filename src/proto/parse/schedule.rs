//! 课表（`kb/curriculum/getMyLessons`）解析。
//!
//! 响应是 JSON，不是页面：`{"result":1,"data":{"curriculum":{…},"lessonArray":[…]}}`。
//! 数字字段有字符串与数字两形态（`"maxWeek":"18"` 与 `"maxWeek":18` 都出现过），
//! 统一走 `as_u32` 归一，避免出现「页面把 18 写成 "18" 就整块课表变空」。
//!
//! `result != 1` 是服务端拒绝（未登录、学期没开），不是字段漂移，按 `Transport` 报，
//! 退出码仍是 1，但消息带服务端的话。

use serde_json::Value;

use crate::proto::endpoints;
use crate::proto::error::ProtoError;
use crate::proto::model::{Curriculum, Lesson, Schedule, SectionTime};

pub fn parse_schedule(body: &str) -> Result<Schedule, ProtoError> {
    let root: Value = serde_json::from_str(body)
        .map_err(|_| ProtoError::drift(endpoints::SCHEDULE.id, "响应不是 JSON"))?;
    if root.get("result").and_then(Value::as_i64) != Some(1) {
        let message = root
            .get("msg")
            .and_then(Value::as_str)
            .unwrap_or("课表接口返回失败");
        return Err(ProtoError::Transport(format!("课表接口：{message}")));
    }
    let data = root
        .get("data")
        .filter(|v| v.is_object())
        .ok_or_else(|| ProtoError::drift(endpoints::SCHEDULE.id, "缺 data 对象"))?;
    Ok(Schedule {
        curriculum: parse_curriculum(data.get("curriculum")),
        lessons: data
            .get("lessonArray")
            .and_then(Value::as_array)
            .map(|rows| rows.iter().filter_map(parse_lesson).collect())
            .unwrap_or_default(),
    })
}

fn parse_curriculum(raw: Option<&Value>) -> Curriculum {
    let Some(raw) = raw else {
        return Curriculum::default();
    };
    let pick = |key: &str| raw.get(key).cloned().unwrap_or(Value::Null);
    Curriculum {
        first_week_ms: as_i64(&pick("firstWeekDate"))
            .or_else(|| as_i64(&pick("firstWeekDateReal"))),
        max_week: as_u32(&pick("maxWeek")),
        current_week: as_u32(&pick("currentWeek")),
        real_current_week: as_u32(&pick("realCurrentWeek")),
        school_year: as_str(&pick("schoolYear")),
        semester: as_str(&pick("semester")),
        sections: raw
            .get("lessonTimeConfigArray")
            .and_then(Value::as_array)
            .map(|items| {
                items
                    .iter()
                    .filter_map(|item| parse_section(item.as_str()?))
                    .collect()
            })
            .unwrap_or_default(),
    }
}

/// `"8:00-8:50"` → 起止分钟。没有节次表时上课时间无从谈起（`ics` 直接报缺表）。
fn parse_section(text: &str) -> Option<SectionTime> {
    let (start, end) = text.trim().split_once('-')?;
    Some(SectionTime {
        start: crate::proto::model::DateTime::parse_clock(start)?,
        end: crate::proto::model::DateTime::parse_clock(end)?,
    })
}

fn parse_lesson(raw: &Value) -> Option<Lesson> {
    let pick = |key: &str| raw.get(key).cloned().unwrap_or(Value::Null);
    let name = as_str(&pick("name"))
        .or_else(|| as_str(&pick("displayCourseName")))
        .unwrap_or_default();
    if name.is_empty() {
        return None;
    }
    Some(Lesson {
        lesson_id: as_str(&pick("lessonId")).unwrap_or_default(),
        name,
        teacher: as_str(&pick("teacherName")).unwrap_or_default(),
        location: as_str(&pick("location"))
            .or_else(|| as_str(&pick("onlineLocation")))
            .unwrap_or_default(),
        day_of_week: as_u32(&pick("dayOfWeek")).unwrap_or(1),
        begin_number: as_u32(&pick("beginNumber")).unwrap_or(1),
        length: as_u32(&pick("length")).unwrap_or(1),
        weeks: as_str(&pick("weeks"))
            .map(|weeks| crate::proto::model::schedule::expand_weeks(&weeks))
            .unwrap_or_default(),
    })
}

fn as_u32(value: &Value) -> Option<u32> {
    match value {
        Value::Number(number) => number.as_u64().map(|n| n as u32),
        Value::String(text) => text.trim().parse().ok(),
        _ => None,
    }
}

fn as_i64(value: &Value) -> Option<i64> {
    match value {
        Value::Number(number) => number.as_i64(),
        Value::String(text) => text.trim().parse().ok(),
        _ => None,
    }
}

fn as_str(value: &Value) -> Option<String> {
    match value {
        Value::String(text) => Some(text.trim().to_owned()),
        Value::Number(number) => Some(number.to_string()),
        _ => None,
    }
}
