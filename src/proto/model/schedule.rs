//! 课表：学期信息 + 每周的课。

use std::collections::BTreeSet;

use super::civil::{Date, DateTime};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SectionTime {
    pub start: u32,
    pub end: u32,
}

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
    pub fn first_monday(&self) -> Option<Date> {
        self.curriculum
            .first_week_ms
            .map(|ms| Date::from_unix_secs(ms.div_euclid(1000)))
    }

    pub fn week_monday(&self, week: u32) -> Option<Date> {
        let first = self.first_monday()?;
        Some(first.add_days((week.max(1) as i64 - 1) * 7))
    }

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

    pub fn active_names(&self) -> BTreeSet<&str> {
        self.lessons
            .iter()
            .map(|lesson| lesson.name.trim())
            .filter(|name| !name.is_empty())
            .collect()
    }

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

    pub fn section_start(&self, number: u32) -> Option<u32> {
        let index = (number.max(1) - 1) as usize;
        self.curriculum.sections.get(index).map(|s| s.start)
    }

    pub fn section_end(&self, number: u32) -> Option<u32> {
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
