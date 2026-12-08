//! 端点分类与 `rate_state` 的 scope 拼法（architecture.md §12.2，D34、D48）。
//!
//! 六个类是节奏与退避的唯一分类维度：`class` 只用来选预算，不用来停摆；
//! 退避只写在 `endpoint:<id>` 行上（D47）。这一层不落盘、不睡眠、不认识时钟，
//! 只回答两件事：这个端点是哪一类；它的行键拼什么。
//!
//! 六个类别名就是 `rate_state.class` 的取值，`BUDGETS` 在 `src/run/gate.rs` 里按
//! `RateClass` 的判别值索引，所以判别值改了等于改表。

/// 六类请求。判别值是 `BUDGETS` 的下标，不要重排。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum RateClass {
    /// 登录与登录态探测。固定节奏，不抖动。
    Auth = 0,
    /// 课程页、作业页、章节页、挑战页取图。
    Page = 1,
    /// 课表、作业列表、通知列表这类列表与表格。
    List = 2,
    /// `multimedia/log` 进度上报与媒体元数据。
    Media = 3,
    /// 下载入口、资料、视频分片、asset 物化。
    Binary = 4,
    /// 提交与上传。固定节奏，不抖动，单发不重放。
    Write = 5,
}

/// 全部六类，顺序与判别值一致。测试与预算表按它遍历。
pub const ALL: [RateClass; 6] = [
    RateClass::Auth,
    RateClass::Page,
    RateClass::List,
    RateClass::Media,
    RateClass::Binary,
    RateClass::Write,
];

impl RateClass {
    /// `rate_state.class` 的线上写法。
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Auth => "Auth",
            Self::Page => "Page",
            Self::List => "List",
            Self::Media => "Media",
            Self::Binary => "Binary",
            Self::Write => "Write",
        }
    }

    /// `as_str` 的逆映射。认不出的字符串返回 None：库里的值只由 `as_str` 写。
    pub fn parse(name: &str) -> Option<Self> {
        ALL.iter().copied().find(|class| class.as_str() == name)
    }

    /// 预算表下标。等于判别值，写出来是为了让 `BUDGETS[class.index()]` 读得懂。
    pub fn index(self) -> usize {
        self as usize
    }
}

/// 端点 id 到类别的映射。认不出的端点返回 None：调用方自己决定，不在这里猜。
///
/// 分类只影响节奏，不影响重试：读请求的 4/15/45 秒阶梯与写请求单发由
/// `transport::classify` 按方法判，与这里无关。
///
/// 写侧整条家族（提交前校验、提交、回跳、验证码校验）都归 `Write`：它们在同一次提交里
/// 前后发生，共用一个固定 3 秒节奏，人在浏览器里也是这个顺序与量级。验证码图片归
/// `Page`：它必须拿到图片字节才能继续，和页面正文同类。
pub fn class_of(endpoint_id: &str) -> Option<RateClass> {
    Some(match endpoint_id {
        // Auth：登录与登录态探测。
        "passport2/fanyalogin" | "i/base" => RateClass::Auth,
        // Page：必须先拿到页面正文（或图片字节）才能继续的端点。
        "mooc1/visit/stucoursemiddle"
        | "mooc-ans/work/dowork"
        | "mooc-ans/work/task"
        | "exam-ans/exam/test/look"
        | "mooc2-ans/mycourse/studentcourse"
        | "mooc-ans/knowledge/cards"
        | "pan-yz/cldisk/pcuserpan/index"
        | "mooc-ans/verifyCode/stuWork" => RateClass::Page,
        // List：列表与整页表格。
        "mooc2-ans/courselistdata"
        | "kb/curriculum/getMyLessons"
        | "mooc1/mooc2/work/list"
        | "exam-ans/exam/test/examcode/examlist"
        | "mooc2-ans/coursedata/stu-datalist"
        | "pan-yz/cldisk/opt/listres"
        | "notice/pc/notice/getNoticeList" => RateClass::List,
        // Media：媒体任务点一类的逐对象调用（上报与元数据同一个节奏）。
        "multimedia/log" | "ananas/status" => RateClass::Media,
        // Binary：下载入口与 CDN 分片。
        "mooc1/coursedata/downloadData" => RateClass::Binary,
        // Write：提交前校验、提交、回跳页、验证码校验。四个都是写侧敏感端点：
        // 前缀校验与验证码校验会泄露答案对不对，提交与回跳带刚刚创建的 answerId。
        "mooc-ans/work/validate"
        | "mooc-ans/work/addStudentWorkNewWeb"
        | "mooc-ans/mooc2/work/prompt"
        | "mooc-ans/work/verify/code" => RateClass::Write,
        _ => return None,
    })
}

/// 端点行的 scope。生产只写这一种：退避与 strikes 都挂在具体端点上（D47）。
pub fn scope_for(endpoint_id: &str) -> String {
    format!("endpoint:{endpoint_id}")
}

/// 类别行的 scope。只给测试与本地节奏基准用，不落生产库：
/// 写它等于给整类请求建一个共享游标，§D47 明确不要账号级停摆。
pub fn class_scope(class: RateClass) -> String {
    format!("class:{}", class.as_str())
}

/// 从 scope 取回报错用的端点名：`endpoint:x` → `x`；`class:Page` 这类原样返回。
pub fn endpoint_of_scope(scope: &str) -> &str {
    scope.strip_prefix("endpoint:").unwrap_or(scope)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::endpoints::{
        ALL as ENDPOINTS, BASE, CHAPTER, COURSE_LIST, COURSE_PAGE, DATALIST, DOWNLOAD, DOWORK,
        EXAM_LIST, EXAM_LOOK, HW_RESULT, KNOWLEDGE_CARDS, LOGIN, NOTICE_LIST, PAN_INDEX, PAN_LIST,
        SCHEDULE, WORK_CAPTCHA, WORK_LIST, WORK_PROMPT, WORK_SUBMIT, WORK_VALIDATE,
        WORK_VERIFY_CODE,
    };

    #[test]
    fn every_registered_endpoint_has_a_class() {
        // 穷尽性：`ALL` 里每一条都必须分类。漏一个端点等于让它绕过闸门。
        for endpoint in ENDPOINTS {
            assert!(
                class_of(endpoint.id).is_some(),
                "端点 {} 没有类别，会绕过闸门",
                endpoint.id
            );
        }
    }

    #[test]
    fn classes_match_the_design_table() {
        let table = [
            (LOGIN, RateClass::Auth),
            (BASE, RateClass::Auth),
            (COURSE_PAGE, RateClass::Page),
            (DOWORK, RateClass::Page),
            (HW_RESULT, RateClass::Page),
            (EXAM_LOOK, RateClass::Page),
            (CHAPTER, RateClass::Page),
            (KNOWLEDGE_CARDS, RateClass::Page),
            (PAN_INDEX, RateClass::Page),
            (WORK_CAPTCHA, RateClass::Page),
            (COURSE_LIST, RateClass::List),
            (SCHEDULE, RateClass::List),
            (WORK_LIST, RateClass::List),
            (EXAM_LIST, RateClass::List),
            (DATALIST, RateClass::List),
            (PAN_LIST, RateClass::List),
            (NOTICE_LIST, RateClass::List),
            (DOWNLOAD, RateClass::Binary),
            (WORK_VALIDATE, RateClass::Write),
            (WORK_SUBMIT, RateClass::Write),
            (WORK_PROMPT, RateClass::Write),
            (WORK_VERIFY_CODE, RateClass::Write),
        ];
        for (endpoint, expected) in table {
            assert_eq!(
                class_of(endpoint.id),
                Some(expected),
                "端点 {} 的类别",
                endpoint.id
            );
        }
        // 带路径参数的媒体路由没有 `Endpoint` 常量，id 是手写的两段。
        assert_eq!(class_of("multimedia/log"), Some(RateClass::Media));
        assert_eq!(class_of("ananas/status"), Some(RateClass::Media));
        assert_eq!(class_of("不存在/端点"), None);
    }

    #[test]
    fn class_names_round_trip_and_index_matches_order() {
        for (nth, class) in ALL.iter().copied().enumerate() {
            assert_eq!(class.index(), nth, "{} 的预算下标", class.as_str());
            assert_eq!(RateClass::parse(class.as_str()), Some(class));
        }
        assert_eq!(RateClass::parse("page"), None);
    }

    #[test]
    fn scopes_carry_the_endpoint_id_verbatim() {
        assert_eq!(
            scope_for(COURSE_PAGE.id),
            "endpoint:mooc1/visit/stucoursemiddle"
        );
        assert_eq!(scope_for("multimedia/log"), "endpoint:multimedia/log");
        assert_eq!(class_scope(RateClass::Page), "class:Page");
        assert_eq!(
            endpoint_of_scope(&scope_for(COURSE_PAGE.id)),
            COURSE_PAGE.id
        );
        assert_eq!(endpoint_of_scope("class:Page"), "class:Page");
    }
}
