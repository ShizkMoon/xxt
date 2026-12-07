use serde::Serialize;

/// `mooc2-ans/visit/courselistdata` 的一行。`active` 由根 package 叠加：它要看课表，
/// 而课表端点 M2 才接。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Course {
    pub name: String,
    pub teacher: String,
    pub courseid: String,
    pub clazzid: String,
    pub cpi: String,
}
