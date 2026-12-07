//! 课表：学期信息 + 每周的课。
//!
//! 服务端的 `getMyLessons` 不带参数只回「当前周」的课（每条的 `weeks` 就是那一周），
//! 带 `week=N` 才回第 N 周。所以「全学期」是逐周拉再按课合并，周次在这里用 `Vec<u32>`
//! 累加——不压成 `"1-16"` 字符串再解析回来，少一次编解码和一类边界错。

use std::collections::BTreeSet;

use super::civil::{Date, DateTime};

/// 一节课的上下课钟点（自零点的分钟数）。来自学校的真实节次表，不本地猜。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SectionTime {
    pub start: u32,
    pub end: u32,
}

/// 学期信息。`firstWeekDate` 是第 1 周周一的毫秒时间戳，周次与日期全靠它换算。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Curriculum {
    pub first_week_ms: Option<i64>,
    pub max_week: Option<u32>,
    pub current_week: Option<u32>,
    pub real_current_week: Option<u32>,
    pub school_year: Option<String>,
    pub semester: Option<String>,
    pub sections: Vec<SectionTime>,
}

/// 课表里的一节课。`weeks` 为空按「每周」处理（单周响应偶尔不带该字段）。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Lesson {
    pub lesson_id: String,
    pub name: String,
    pub teacher: String,
    pub location: String,
    pub day_of_week: u32,
    pub begin_number: u32,
    pub length: u32,
    pub weeks: Vec<u32>,
}

/// 一节课在某周某天的具体时刻。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Occurrence {
    pub lesson: Lesson,
    pub start: DateTime,
    pub end: DateTime,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Schedule {
    pub curriculum: Curriculum,
    pub lessons: Vec<Lesson>,
}

impl Schedule {
    /// 第 1 周周一。
    pub fn first_monday(&self) -> Option<Date> {
        self.curriculum
            .first_week_ms
            .map(|ms| Date::from_unix_secs(ms.div_euclid(1000)))
    }

    /// 第 N 周的周一；缺 `firstWeekDate` 时没有答案。
    pub fn week_monday(&self, week: u32) -> Option<Date> {
        let first = self.first_monday()?;
        Some(first.add_days((week.max(1) as i64 - 1) * 7))
    }

    /// `day` 落在第几教学周。优先由 `firstWeekDate` 推（缓存里的周数会过期，日期不会），
    /// 超出学期范围或没有起始日期时回退服务端给的周数。
    pub fn week_of(&self, day: Date) -> u32 {
        if let Some(first) = self.first_monday() {
            let week = (day.to_days() - first.to_days()).div_euclid(7) + 1;
            let max = self.curriculum.max_week.unwrap_or(0);
            if week >= 1 && (max == 0 || week as u32 <= max) {
                return week as u32;
            }
        }
        self.curriculum
            .real_current_week
            .or(self.curriculum.current_week)
            .unwrap_or(0)
    }

    /// 本周课表里的课名（`courses --json` 的 `active` 判据，旧读侧 `_active_names`）。
    /// 空名字要剔除：空串是「任何课名都包含它」的通配符。
    pub fn active_names(&self) -> BTreeSet<&str> {
        self.lessons
            .iter()
            .map(|lesson| lesson.name.trim())
            .filter(|name| !name.is_empty())
            .collect()
    }

    /// 第 `week` 周的全部上课时刻，按（星期，上课时间）排序。
    pub fn occurrences(&self, week: u32) -> Vec<Occurrence> {
        let Some(monday) = self.week_monday(week) else {
            return Vec::new();
        };
        let mut out: Vec<Occurrence> = Vec::new();
        for lesson in &self.lessons {
            if !lesson.weeks.is_empty() && !lesson.weeks.contains(&week) {
                continue;
            }
            let (Some(start_min), Some(end_min)) = (
                self.section_start(lesson.begin_number),
                self.section_end(lesson.begin_number.max(1) + lesson.length.max(1) - 1),
            ) else {
                continue;
            };
            let Some(date) = day_of(monday, lesson.day_of_week) else {
                continue;
            };
            out.push(Occurrence {
                lesson: lesson.clone(),
                start: DateTime::new(date, start_min),
                end: DateTime::new(date, end_min),
            });
        }
        out.sort_by_key(|o| (o.start.date, o.start.minute));
        out
    }

    /// 把某一周拉回来的课并进全学期视图：同一节课（除周次外每个字段都相同）累加周次。
    /// 教室或老师中途变动的课会自然拆成两行——它们在课表上本来就是两条记录。
    pub fn absorb_week(&mut self, week: u32, lessons: Vec<Lesson>) {
        for lesson in lessons {
            match self
                .lessons
                .iter_mut()
                .find(|known| same_class(known, &lesson))
            {
                Some(known) => {
                    if !known.weeks.contains(&week) {
                        known.weeks.push(week);
                    }
                }
                None => {
                    let mut fresh = lesson;
                    fresh.weeks = vec![week];
                    self.lessons.push(fresh);
                }
            }
        }
    }

    /// 第 `number` 节的开始时刻（自零点起的分钟）。节次表从 1 起数。
    pub fn section_start(&self, number: u32) -> Option<u32> {
        let index = (number.max(1) - 1) as usize;
        self.curriculum.sections.get(index).map(|s| s.start)
    }

    /// 第 `number` 节的结束时刻。跨节的课按最后一节的收尾算，越界时取节次表末条。
    pub fn section_end(&self, number: u32) -> Option<u32> {
        // 最后一节跨节的课按节次表末条收尾，不越界。
        let index =
            (number.max(1) as usize - 1).min(self.curriculum.sections.len().checked_sub(1)?);
        self.curriculum.sections.get(index).map(|s| s.end)
    }
}

fn day_of(monday: Date, day_of_week: u32) -> Option<Date> {
    if !(1..=7).contains(&day_of_week) {
        return None;
    }
    Some(monday.add_days(day_of_week as i64 - 1))
}

fn same_class(left: &Lesson, right: &Lesson) -> bool {
    left.lesson_id == right.lesson_id
        && left.day_of_week == right.day_of_week
        && left.begin_number == right.begin_number
        && left.length == right.length
        && left.location == right.location
        && left.teacher == right.teacher
        && left.name == right.name
}

/// `"1,2,3"` / `"1-16"` / `"1-5,8,10-12"` → 周次列表。
pub fn expand_weeks(text: &str) -> Vec<u32> {
    let mut weeks: BTreeSet<u32> = BTreeSet::new();
    for part in text.split(',') {
        let part = part.trim();
        if let Some((from, to)) = part.split_once('-') {
            if let (Ok(from), Ok(to)) = (from.trim().parse::<u32>(), to.trim().parse::<u32>()) {
                weeks.extend(from..=to);
            }
        } else if let Ok(week) = part.parse::<u32>() {
            weeks.insert(week);
        }
    }
    weeks.into_iter().collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn schedule() -> Schedule {
        Schedule {
            curriculum: Curriculum {
                // 2026-09-07 是周一
                first_week_ms: Some(1_788_739_200_000),
                max_week: Some(18),
                current_week: Some(2),
                real_current_week: Some(2),
                school_year: Some("2026-2027".into()),
                semester: Some("1".into()),
                sections: vec![
                    SectionTime {
                        start: 8 * 60,
                        end: 8 * 60 + 45,
                    },
                    SectionTime {
                        start: 8 * 60 + 50,
                        end: 9 * 60 + 35,
                    },
                    SectionTime {
                        start: 10 * 60,
                        end: 10 * 60 + 45,
                    },
                ],
            },
            lessons: vec![Lesson {
                lesson_id: "1".into(),
                name: "高等数学(二)".into(),
                teacher: "张三".into(),
                location: "教三-201".into(),
                day_of_week: 1,
                begin_number: 1,
                length: 2,
                weeks: vec![1, 2, 3],
            }],
        }
    }

    #[test]
    fn week_and_occurrence_come_from_first_week_date() {
        let schedule = schedule();
        let monday = schedule.week_monday(1).expect("有 firstWeekDate");
        assert_eq!(monday.iso(), "2026-09-07");
        assert_eq!(monday.weekday(), 1);
        assert_eq!(schedule.week_of(monday), 1);
        assert_eq!(schedule.week_of(monday.add_days(7)), 2);
        // 跨节的课按节次表末条收尾：第 1 节起 2 节 → 08:00-09:35
        let first = schedule.occurrences(1).remove(0);
        assert_eq!(first.start.iso_minute(), "2026-09-07 08:00");
        assert_eq!(first.end.clock(), "09:35");
        assert!(
            schedule.occurrences(9).is_empty(),
            "第 9 周不在这节课的周次里"
        );
    }

    #[test]
    fn absorb_week_accumulates_weeks_per_class() {
        let mut schedule = schedule();
        let mut second = schedule.lessons[0].clone();
        second.weeks = vec![4];
        schedule.lessons[0].weeks = vec![1, 2, 3];
        schedule.absorb_week(4, vec![second.clone()]);
        assert_eq!(schedule.lessons.len(), 1, "同一节课不该拆成两行");
        assert_eq!(schedule.lessons[0].weeks, vec![1, 2, 3, 4]);
        second.location = "教三-305".into();
        schedule.absorb_week(5, vec![second]);
        assert_eq!(schedule.lessons.len(), 2, "换教室是另一条记录");
    }

    #[test]
    fn expand_weeks_handles_ranges_and_gaps() {
        assert_eq!(expand_weeks("1-3,5,8-9"), vec![1, 2, 3, 5, 8, 9]);
        assert_eq!(expand_weeks("1,2,3,3"), vec![1, 2, 3]);
        assert_eq!(expand_weeks(""), Vec::<u32>::new());
    }
}
