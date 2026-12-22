//! 课程页签名缓存 + 课程级最小间隔（D9）。
//!
//! `stucoursemiddle` 是 9010 的唯一触发点，也是 `workEnc`/`openc`/`enc` 的唯一来源。
//! 同一会话里这三个值对同一门课稳定，所以缓存起来；缓存键是（课程 id, 班级 id），
//! 跨课程**不**共享——两门课的签名互不通用，共享会让第二门课直接撞「没有此页面访问权限」。
//!
//! 4 秒间隔按「同一门课上一次请求的时刻」算，不按全局节流：连续看不同课的章节时
//! 不该被别的课的计时拖住。时间由调用方传入，策略本身因此可离线单测，不睡真实时间。

use crate::proto::model::{Course, CoursePageKeys};
use std::collections::HashMap;
use std::time::{Duration, Instant};
pub const COURSE_PAGE_MIN_INTERVAL: Duration = Duration::from_secs(4);
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct CourseKey {
    pub courseid: String,
    pub clazzid: String,
}
impl CourseKey {
    pub fn of(course: &Course) -> Self {
        Self {
            courseid: course.courseid.clone(),
            clazzid: course.clazzid.clone(),
        }
    }
}
struct Entry {
    keys: CoursePageKeys,
    fetched_at: Instant,
}
#[derive(Default)]
pub struct CoursePageCache {
    entries: HashMap<CourseKey, Entry>,
}
impl CoursePageCache {
    pub fn get(&self, key: &CourseKey) -> Option<&CoursePageKeys> {
        self.entries.get(key).map(|entry| &entry.keys)
    }
    pub fn wait(&self, key: &CourseKey, now: Instant) -> Duration {
        match self.entries.get(key) {
            Some(entry) => COURSE_PAGE_MIN_INTERVAL
                .saturating_sub(now.saturating_duration_since(entry.fetched_at)),
            None => Duration::ZERO,
        }
    }
    pub fn remember(&mut self, key: CourseKey, keys: CoursePageKeys, at: Instant) {
        self.entries.insert(
            key,
            Entry {
                keys,
                fetched_at: at,
            },
        );
    }
    pub fn invalidate(&mut self, key: &CourseKey) {
        self.entries.remove(key);
    }
    pub fn len(&self) -> usize {
        self.entries.len()
    }
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }
}
