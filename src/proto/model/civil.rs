//! 公历日期与「北京时间的一天中的第几分钟」。

use serde::Serialize;

pub const CN_OFFSET_SECS: i64 = 8 * 3600;

const SECS_PER_DAY: i64 = 86_400;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Date {
    pub year: i32,
    pub month: u32,
    pub day: u32,
}

impl Date {
    pub fn new(year: i32, month: u32, day: u32) -> Self {
        Self { year, month, day }
    }

    pub fn to_days(self) -> i64 {
        days_from_civil(self.year as i64, self.month as i64, self.day as i64)
    }

    pub fn from_days(days: i64) -> Self {
        let (year, month, day) = civil_from_days(days);
        Self {
            year: year as i32,
            month: month as u32,
            day: day as u32,
        }
    }

    pub fn from_unix_secs(secs: i64) -> Self {
        Self::from_days((secs + CN_OFFSET_SECS).div_euclid(SECS_PER_DAY))
    }

    pub fn weekday(self) -> u32 {
        (self.to_days() + 3).rem_euclid(7) as u32 + 1
    }

    pub fn add_days(self, days: i64) -> Self {
        Self::from_days(self.to_days() + days)
    }

    pub fn monday(self) -> Self {
        self.add_days(-(self.weekday() as i64 - 1))
    }

    pub fn parse(text: &str) -> Option<Self> {
        let text = text.trim();
        let (date, _) = split_datetime(text);
        let mut parts = date.split('-');
        let year = parts.next()?.trim().parse().ok()?;
        let month = parts.next()?.trim().parse().ok()?;
        let day = parts.next()?.trim().parse().ok()?;
        if parts.next().is_some() {
            return None;
        }
        Some(Self { year, month, day })
    }

    pub fn iso(self) -> String {
        format!("{:04}-{:02}-{:02}", self.year, self.month, self.day)
    }

    pub fn month_day(self) -> String {
        format!("{:02}-{:02}", self.month, self.day)
    }
}

impl Serialize for Date {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&self.iso())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct DateTime {
    pub date: Date,
    pub minute: u32,
}

impl Serialize for DateTime {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&self.iso_minute())
    }
}

impl DateTime {
    pub fn new(date: Date, minute: u32) -> Self {
        Self { date, minute }
    }

    pub fn from_unix_secs(secs: i64) -> Self {
        let local = secs + CN_OFFSET_SECS;
        let day = local.div_euclid(SECS_PER_DAY);
        let secs_of_day = local.rem_euclid(SECS_PER_DAY);
        Self {
            date: Date::from_days(day),
            minute: (secs_of_day / 60) as u32,
        }
    }

    pub fn parse(text: &str) -> Option<Self> {
        let (date_part, time_part) = split_datetime(text.trim());
        let date = Date::parse(date_part)?;
        let minute = parse_minute(time_part)?;
        Some(Self {
            date,
            minute: minute as u32,
        })
    }

    pub fn parse_clock(text: &str) -> Option<u32> {
        parse_minute(text).map(|m| m as u32)
    }

    pub fn add_days(self, days: i64) -> Self {
        Self {
            date: self.date.add_days(days),
            minute: self.minute,
        }
    }

    pub fn total_minutes(self) -> i64 {
        self.date.to_days() * 24 * 60 + self.minute as i64
    }

    pub fn iso_minute(self) -> String {
        format!("{} {}", self.date.iso(), self.clock())
    }

    pub fn clock(self) -> String {
        format!("{:02}:{:02}", self.minute / 60, self.minute % 60)
    }

    pub fn ics(self) -> String {
        format!(
            "{:04}{:02}{:02}T{:02}{:02}00",
            self.date.year,
            self.date.month,
            self.date.day,
            self.minute / 60,
            self.minute % 60
        )
    }
}

fn split_datetime(text: &str) -> (&str, &str) {
    match text.find(|c: char| c.is_whitespace()) {
        Some(at) => (&text[..at], text[at..].trim_start()),
        None => (text, ""),
    }
}

fn parse_minute(text: &str) -> Option<i64> {
    let text = text.trim();
    if text.is_empty() {
        return None;
    }
    let mut parts = text.split(':');
    let hour: i64 = parts.next()?.trim().parse().ok()?;
    let minute: i64 = parts.next()?.trim().parse().ok()?;
    if !(0..24).contains(&hour) || !(0..60).contains(&minute) {
        return None;
    }
    Some(hour * 60 + minute)
}

fn days_from_civil(year: i64, month: i64, day: i64) -> i64 {
    let year = if month <= 2 { year - 1 } else { year };
    let era = if year >= 0 { year } else { year - 399 } / 400;
    let year_of_era = year - era * 400;
    let month_prime = (month + 9) % 12;
    let day_of_year = (153 * month_prime + 2) / 5 + day - 1;
    let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
    era * 146_097 + day_of_era - 719_468
}

fn civil_from_days(days: i64) -> (i64, i64, i64) {
    let days = days + 719_468;
    let era = if days >= 0 { days } else { days - 146_096 } / 146_097;
    let day_of_era = days - era * 146_097;
    let year_of_era =
        (day_of_era - day_of_era / 1460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let year = year_of_era + era * 400;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let month_prime = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * month_prime + 2) / 5 + 1;
    let month = if month_prime < 10 {
        month_prime + 3
    } else {
        month_prime - 9
    };
    (if month <= 2 { year + 1 } else { year }, month, day)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn epoch_and_weekday() {
        let epoch = Date::new(1970, 1, 1);
        assert_eq!(epoch.to_days(), 0);
        assert_eq!(epoch.weekday(), 4, "1970-01-01 是周四");
        assert_eq!(Date::new(2026, 12, 7).weekday(), 1, "2026-12-07 是周一");
        assert_eq!(Date::from_days(epoch.to_days()), epoch);
    }

    #[test]
    fn leap_day_and_year_boundaries() {
        let leap = Date::new(2024, 2, 29);
        assert_eq!(leap.add_days(1), Date::new(2024, 3, 1));
        assert_eq!(leap.add_days(-1), Date::new(2024, 2, 28));
        assert_eq!(Date::new(2025, 12, 31).add_days(1), Date::new(2026, 1, 1));
        assert_eq!(Date::new(2026, 1, 1).add_days(-1), Date::new(2025, 12, 31));
        assert_eq!(Date::new(2000, 2, 29).add_days(365), Date::new(2001, 2, 28));
    }

    #[test]
    fn unix_seconds_are_beijing_time() {
        let at = DateTime::from_unix_secs(1_767_202_200);
        assert_eq!(at.date.iso(), "2026-01-01");
        assert_eq!(at.clock(), "01:30");
        assert_eq!(at.date.weekday(), 4, "2026-01-01 是周四");
    }

    #[test]
    fn parse_and_format_round_trip() {
        assert_eq!(Date::parse("2026-9-1"), Some(Date::new(2026, 9, 1)));
        assert_eq!(Date::parse("2026-09-01"), Some(Date::new(2026, 9, 1)));
        assert_eq!(Date::parse("2026-09"), None);
        let at = DateTime::parse("2026-01-05 9:07").expect("可解析");
        assert_eq!(at.iso_minute(), "2026-01-05 09:07");
        assert_eq!(at.ics(), "20260105T090700");
        assert_eq!(DateTime::parse("2026-01-05"), None, "缺钟点不是 DateTime");
        assert_eq!(DateTime::parse("2026-01-05 25:00"), None);
    }
}
