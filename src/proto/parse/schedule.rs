//! 课表（`kb/curriculum/getMyLessons`）解析。

use super::json;
use crate::proto::endpoints;
use crate::proto::error::ProtoError;
use crate::proto::model::{Curriculum, DateTime, Lesson, Schedule, SectionTime};

pub fn parse_schedule(body: &str) -> Result<Schedule, ProtoError> {
    let root = json::parse(body, endpoints::SCHEDULE.id, "响应不是 JSON")?;
    if root.get("result").and_then(serde_json::Value::as_i64) != Some(1) {
        let message = root
            .get("msg")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("课表接口返回失败");
        return Err(ProtoError::Transport(format!("课表接口：{message}")));
    }
    let data = root
        .get("data")
        .filter(|value| value.is_object())
        .ok_or_else(|| ProtoError::drift(endpoints::SCHEDULE.id, "缺 data 对象"))?;
    Ok(Schedule {
        curriculum: parse_curriculum(data.get("curriculum")),
        lessons: data
            .get("lessonArray")
            .and_then(serde_json::Value::as_array)
            .map(|rows| rows.iter().filter_map(parse_lesson).collect())
            .unwrap_or_default(),
    })
}

fn parse_curriculum(raw: Option<&serde_json::Value>) -> Curriculum {
    let Some(raw) = raw else {
        return Curriculum::default();
    };
    Curriculum {
        first_week_ms: json::i64(raw.get("firstWeekDate"))
            .or_else(|| json::i64(raw.get("firstWeekDateReal"))),
        max_week: json::u32(raw.get("maxWeek")),
        current_week: json::u32(raw.get("currentWeek")),
        real_current_week: json::u32(raw.get("realCurrentWeek")),
        school_year: json::string_or_number(raw.get("schoolYear")),
        semester: json::string_or_number(raw.get("semester")),
        sections: raw
            .get("lessonTimeConfigArray")
            .and_then(serde_json::Value::as_array)
            .map(|items| {
                items
                    .iter()
                    .filter_map(|item| parse_section(item.as_str()?))
                    .collect()
            })
            .unwrap_or_default(),
    }
}

fn parse_section(text: &str) -> Option<SectionTime> {
    let (start, end) = text.trim().split_once('-')?;
    Some(SectionTime {
        start: DateTime::parse_clock(start)?,
        end: DateTime::parse_clock(end)?,
    })
}

fn parse_lesson(raw: &serde_json::Value) -> Option<Lesson> {
    let name = json::string_or_number(raw.get("name"))
        .or_else(|| json::string_or_number(raw.get("displayCourseName")))
        .unwrap_or_default();
    if name.is_empty() {
        return None;
    }
    Some(Lesson {
        lesson_id: json::string_or_number(raw.get("lessonId")).unwrap_or_default(),
        name,
        teacher: json::string_or_number(raw.get("teacherName")).unwrap_or_default(),
        location: json::string_or_number(raw.get("location"))
            .or_else(|| json::string_or_number(raw.get("onlineLocation")))
            .unwrap_or_default(),
        day_of_week: json::u32(raw.get("dayOfWeek")).unwrap_or(1),
        begin_number: json::u32(raw.get("beginNumber")).unwrap_or(1),
        length: json::u32(raw.get("length")).unwrap_or(1),
        weeks: json::string_or_number(raw.get("weeks"))
            .map(|weeks| crate::proto::model::schedule::expand_weeks(&weeks))
            .unwrap_or_default(),
    })
}
