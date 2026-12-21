//! v2 `library` pack 的读侧契约（设计 §5.6、§6 行 4–11）。
//!
//! 读命令只输出已取证的平台字段；列表默认 `brief`，`next_cursor` 续页。
//! 不输出 cookie、令牌、objectid、签名 URL、手机号或未取证的字段。

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use super::{
    CourseDetailVersion, CourseListVersion, HomeworkDetailVersion, HomeworkListVersion,
    MaterialListVersion,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ListView {
    #[default]
    Brief,
    Full,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ProgressView {
    pub done: u32,
    pub total: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CourseRow {
    pub name: String,
    pub teacher: String,
    pub courseid: String,
    pub active: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub clazzid: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CourseList {
    pub schema_version: CourseListVersion,
    pub view: ListView,
    pub items: Vec<CourseRow>,
    pub next_cursor: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ChapterNodeView {
    pub level: u8,
    pub text: String,
}

/// 从章节二级节点中已取证的 `任务点状态` 拆出的计划项，不猜测平台未下发字段。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CourseTaskPoint {
    pub text: String,
    pub status: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CoursePlan {
    pub task_points: Vec<CourseTaskPoint>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CourseDetail {
    pub schema_version: CourseDetailVersion,
    pub course: String,
    pub teacher: String,
    pub courseid: String,
    pub clazzid: String,
    pub progress: Option<ProgressView>,
    pub chapters: Vec<ChapterNodeView>,
    pub nodes: Vec<ChapterNodeView>,
    pub plan: CoursePlan,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct MaterialRow {
    #[serde(rename = "type")]
    pub kind: String,
    pub name: String,
    pub data_id: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct MaterialList {
    pub schema_version: MaterialListVersion,
    pub view: ListView,
    pub items: Vec<MaterialRow>,
    pub next_cursor: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct HomeworkListRow {
    #[serde(rename = "classId", default, skip_serializing_if = "Option::is_none")]
    pub class_id: Option<String>,
    pub course: String,
    #[serde(rename = "courseId", default, skip_serializing_if = "Option::is_none")]
    pub course_id: Option<String>,
    pub deadline: Option<String>,
    pub index: u32,
    pub status: String,
    pub title: String,
    #[serde(rename = "workId", default, skip_serializing_if = "Option::is_none")]
    pub work_id: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CourseTally {
    pub course: String,
    pub total: u32,
    pub pending: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub progress: Option<ProgressView>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct HomeworkList {
    pub schema_version: HomeworkListVersion,
    pub view: ListView,
    pub rows: Vec<HomeworkListRow>,
    pub tallies: Vec<CourseTally>,
    pub failed: Vec<String>,
    pub next_cursor: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct HomeworkDetail {
    pub schema_version: HomeworkDetailVersion,
    pub course: String,
    pub index: u32,
    pub status: String,
    pub title: Option<String>,
    #[serde(rename = "questionCount")]
    pub question_count: Option<u32>,
    #[serde(rename = "fullScore")]
    pub full_score: Option<u32>,
    #[serde(rename = "startTime")]
    pub start_time: Option<String>,
    pub deadline: Option<String>,
    pub score: Option<String>,
}
