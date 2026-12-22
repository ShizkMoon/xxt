use serde::Serialize;

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Course {
    pub name: String,
    pub teacher: String,
    pub courseid: String,
    pub clazzid: String,
    pub cpi: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CoursePageKeys {
    pub work_enc: String,
    pub openc: String,
    pub page_enc: String,
}
