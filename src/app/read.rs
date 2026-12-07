//! 读侧用例：课程列表。`courses` 是 M0 唯一一条读命令，M2 的 17 个子命令按同一形状加。

use anyhow::Result;
use xxt_proto::model::Course;

use crate::app::{account, App};

/// `courses --json` 的一行。键集与旧 `xxt courses --json` 一致
/// （`xuexitong_mcp/cli.py:288-293`）：`active` 是「本学期课表里有没有这门课」，
/// 课表端点 M2 才接，M0 一律 false，不拿「看起来像」去猜。
#[derive(Debug, serde::Serialize)]
pub struct CourseRow {
    pub name: String,
    pub teacher: String,
    pub courseid: String,
    pub clazzid: String,
    pub active: bool,
}

pub async fn courses(app: &App) -> Result<Vec<CourseRow>> {
    let (phone, mut session) = account::open_session(app)?;
    let profile = account::expect_logged_in(&mut session).await?;
    let rows = session.courses(&profile.fid).await?;
    // 课程列表请求可能刷新 cookie，与 whoami 一样写回。
    account::persist_session(app, &phone, &profile, &session)?;
    Ok(rows.into_iter().map(CourseRow::from).collect())
}

impl From<Course> for CourseRow {
    fn from(course: Course) -> Self {
        Self {
            name: course.name,
            teacher: course.teacher,
            courseid: course.courseid,
            clazzid: course.clazzid,
            active: false,
        }
    }
}
