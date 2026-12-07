use serde::Serialize;

/// `mooc2-ans/visit/courselistdata` 的一行。`active` 由根 package 叠加：它要看课表。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Course {
    pub name: String,
    pub teacher: String,
    pub courseid: String,
    pub clazzid: String,
    pub cpi: String,
}

/// 课程中间页上的三个签名。同一会话内对同一门课稳定，缓存后不再打课程页。
///
/// `workEnc` 为空 = 这门课没开放作业功能（业务结论）；`openc`/`enc` 为空 = 页面改版。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CoursePageKeys {
    pub work_enc: String,
    pub openc: String,
    pub page_enc: String,
}
