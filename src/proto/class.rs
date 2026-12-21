//! 端点分类与 `rate_state` 的 scope 拼法（architecture.md §12.2，D34、D48）。
//!
//! 六个类是节奏与退避的唯一分类维度：`class` 只用来选预算，不用来停摆；
//! 退避只写在 `endpoint:<id>` 行上（D47）。这一层不落盘、不睡眠、不认识时钟，
//! 只回答两件事：这个端点是哪一类；它的行键拼什么。
//!
//! 六个类别名就是 `rate_state.class` 的取值，内核闸门的 `DEFAULT_BUDGETS` 按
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

/// 端点 id 到类别的映射。端点名先过 `canonical_endpoint_id`，所以注册表 id 与它的
/// 完整 URL 同属一类。认不出的端点返回 None：调用方自己决定，不在这里猜。
///
/// 分类只影响节奏，不影响重试：读请求的 4/15/45 秒阶梯与写请求单发由
/// `transport::classify` 按方法判，与这里无关。
///
/// 写侧整条家族（提交前校验、提交、回跳、验证码校验）都归 `Write`：它们在同一次提交里
/// 前后发生，共用一个固定 3 秒节奏，人在浏览器里也是这个顺序与量级。验证码图片归
/// `Page`：它必须拿到图片字节才能继续，和页面正文同类。
pub fn class_of(endpoint_id: &str) -> Option<RateClass> {
    class_of_id(canonical_endpoint_id(endpoint_id)?)
}

/// `class_of` 的分类表本体：只认注册表 id。
fn class_of_id(endpoint_id: &str) -> Option<RateClass> {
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
        "newsign/preSign" | "sign/preStuSign" => RateClass::Page,
        // List：列表与整页表格。
        "mooc2-ans/courselistdata"
        | "kb/curriculum/getMyLessons"
        | "mooc1/mooc2/work/list"
        | "exam-ans/exam/test/examcode/examlist"
        | "mooc2-ans/coursedata/stu-datalist"
        | "pan-yz/cldisk/opt/listres"
        | "notice/pc/notice/getNoticeList" => RateClass::List,
        "v2/apis/active/student/activelist" | "v2/apis/active/getPPTActiveInfo" => RateClass::List,
        // Media：媒体与文档/阅读任务点的逐任务点调用（同一个节奏）。
        "multimedia/log" | "ananas/status" | "ananas/job/document" | "ananas/job/readv2" => {
            RateClass::Media
        }
        // Binary：下载入口与 CDN 分片。
        "mooc1/coursedata/downloadData" => RateClass::Binary,
        // Write：提交前校验、提交、回跳页、验证码校验。四个都是写侧敏感端点：
        // 前缀校验与验证码校验会泄露答案对不对，提交与回跳带刚刚创建的 answerId。
        "mooc-ans/work/validate"
        | "mooc-ans/work/addStudentWorkNewWeb"
        | "mooc-ans/mooc2/work/prompt"
        | "mooc-ans/work/verify/code" => RateClass::Write,
        "pptSign/stuSignajax" => RateClass::Write,
        _ => return None,
    })
}

/// 没有 `Endpoint` 常量的两条媒体路由。它们的地址带路径参数，`Endpoint.url` 是
/// `&'static str` 装不下模板，所以只在注册表外登记 id；地址由
/// `endpoints::MediaLogPrefix::url` 与 `endpoints::media_status_url` 拼。
const MEDIA_ROUTE_IDS: [&str; 2] = ["multimedia/log", "ananas/status"];

/// 注册表里的全部端点 id：29 个 `Endpoint` 加两条媒体路由。
fn registered_ids() -> impl Iterator<Item = &'static str> {
    crate::proto::endpoints::ALL
        .iter()
        .map(|endpoint| endpoint.id)
        .chain(MEDIA_ROUTE_IDS)
}

/// 把端点名归一化成注册表 id，认不出返回 None。认这几种写法：
///
/// - 注册表 id 原样（`pan-yz/cldisk/opt/listres`）；
/// - 完整 URL（`https://pan-yz.cldisk.com/opt/listres`），scheme、宿主机、查询串、
///   `#` 片段都剥掉；
/// - 站内相对地址（`/mooc-ans/mooc2/work/dowork?courseId=…`）：作业列表项的 `data`
///   属性就是这种形态（`tests/fixtures/pages/db1.html:1285`）；
/// - 带路径参数的媒体路由（`…/mooc-ans/multimedia/log/a/{cpi}/{dtoken}`），参数跟在
///   id 后面，只能靠「id 整段连着出现」认回来。
///
/// 为什么需要它：`session::call_url` 拿不到 `Endpoint`，把完整 URL 当端点名交出去，
/// 同一个端点于是在 `rate_state` 里有两行 scope（`endpoint:<URL>` 与 `endpoint:<id>`）：
/// 退避写在写 URL 的那把 key 上，下次 acquire 读的是 id 那把 key，退避等于没写。
/// 归一化之后两边落到同一行。
pub fn canonical_endpoint_id(name: &str) -> Option<&'static str> {
    if let Some(id) = registered_ids().find(|id| *id == name) {
        return Some(id);
    }
    let url = split_url(name);
    if url.path.is_empty() {
        return None;
    }
    run_match(&url.path).or_else(|| tail_match(&url))
}

/// 剥掉 scheme 与 `?`/`#` 尾缀之后剩的两截：宿主机标签与路径段，空段全丢。
struct Url<'a> {
    host: Vec<&'a str>,
    path: Vec<&'a str>,
}

fn split_url(name: &str) -> Url<'_> {
    let cut = match name.find(['?', '#']) {
        Some(at) => &name[..at],
        None => name,
    };
    let rest = cut
        .strip_prefix("https://")
        .or_else(|| cut.strip_prefix("http://"))
        .or_else(|| cut.strip_prefix("//"))
        .unwrap_or(cut);
    // 第一个斜杠之前是宿主机；站内相对地址（以 `/` 开头）没有宿主机。
    let (authority, path) = match rest.find('/') {
        Some(at) => (&rest[..at], &rest[at + 1..]),
        None => ("", rest),
    };
    Url {
        host: authority
            .split('.')
            .filter(|label| !label.is_empty())
            .collect(),
        path: path
            .split('/')
            .filter(|segment| !segment.is_empty())
            .collect(),
    }
}

/// id 的整段在路径里连着出现。带路径参数的媒体路由只有这一条认得出：
/// `/mooc-ans/multimedia/log/a/{cpi}/{dtoken}` 的尾段是参数，尾缀对不上 id。
///
/// 命中两条以上 id 时返回 None：证据不足以分胜负，不猜。
fn run_match(path: &[&str]) -> Option<&'static str> {
    let mut hits: Vec<&'static str> = registered_ids()
        .filter(|id| {
            let segments: Vec<&str> = id.split('/').collect();
            path.windows(segments.len())
                .any(|window| window == segments.as_slice())
        })
        .collect();
    hits.sort_unstable();
    hits.dedup();
    match hits.as_slice() {
        [only] => Some(*only),
        _ => None,
    }
}

/// id 的尾段与路径尾段重合得最长的那一条。`mooc-ans/work/validate` 这类 id 的
/// 前导段是路径前缀或子域名，所以只比尾段，不比整串。
///
/// 重合 1 段（`i/base`、`mooc2-ans/courselistdata` 这种）要额外满足：id 的第一段在
/// 宿主机名或路径前段出现过。少了这一步，`https://example.com/base` 会被认成 `i/base`。
/// 重合段数并列的 id 一起进候选；并列即返回 None。
fn tail_match(url: &Url<'_>) -> Option<&'static str> {
    let mut hits: Vec<(usize, &'static str)> = Vec::new();
    for id in registered_ids() {
        let segments: Vec<&str> = id.split('/').collect();
        let overlap = trailing_overlap(&segments, &url.path);
        if overlap == 0 {
            continue;
        }
        if overlap == 1 {
            let tail_start = url.path.len() - 1;
            let anchored = url
                .host
                .iter()
                .chain(url.path[..tail_start].iter())
                .any(|label| *label == segments[0]);
            if !anchored {
                continue;
            }
        }
        hits.push((overlap, id));
    }
    let longest = hits.iter().map(|(overlap, _)| *overlap).max()?;
    let mut winners = hits
        .iter()
        .filter(|(overlap, _)| *overlap == longest)
        .map(|(_, id)| *id);
    let winner = winners.next()?;
    if winners.next().is_some() {
        return None;
    }
    Some(winner)
}

/// 两串从末尾起有多少段相同。
fn trailing_overlap(id: &[&str], path: &[&str]) -> usize {
    let mut same = 0;
    while same < id.len()
        && same < path.len()
        && id[id.len() - 1 - same] == path[path.len() - 1 - same]
    {
        same += 1;
    }
    same
}

/// 端点行的 scope。生产只写这一种：退避与 strikes 都挂在具体端点上（D47）。
///
/// 端点名先归一化：`session::call_url` 交出去的完整 URL 与注册表 id 落到同一行。
/// 认不出的名字原样留着，报错行里还看得见地址。
pub fn scope_for(endpoint_id: &str) -> String {
    let id = canonical_endpoint_id(endpoint_id).unwrap_or(endpoint_id);
    format!("endpoint:{id}")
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
    use crate::proto::endpoints::{
        media_status_url, MediaLogPrefix, ALL as ENDPOINTS, BASE, CHAPTER, CHECKIN_ACTIVELIST,
        CHECKIN_PRE_SIGN, CHECKIN_PRE_SIGN_OLD, CHECKIN_SIGN_INFO, CHECKIN_SUBMIT, COURSE_LIST,
        COURSE_PAGE, DATALIST, DOCUMENT_JOB, DOWNLOAD, DOWORK, EXAM_LIST, EXAM_LOOK, HW_RESULT,
        KNOWLEDGE_CARDS, LOGIN, NOTICE_LIST, PAN_INDEX, PAN_LIST, READ_JOB, SCHEDULE, WORK_CAPTCHA,
        WORK_LIST, WORK_PROMPT, WORK_SUBMIT, WORK_VALIDATE, WORK_VERIFY_CODE,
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
            (DOCUMENT_JOB, RateClass::Media),
            (READ_JOB, RateClass::Media),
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
            (CHECKIN_ACTIVELIST, RateClass::List),
            (CHECKIN_SIGN_INFO, RateClass::List),
            (CHECKIN_PRE_SIGN, RateClass::Page),
            (CHECKIN_PRE_SIGN_OLD, RateClass::Page),
            (CHECKIN_SUBMIT, RateClass::Write),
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

    #[test]
    fn every_registered_url_normalizes_back_to_its_id() {
        for endpoint in ENDPOINTS {
            assert_eq!(
                canonical_endpoint_id(endpoint.url),
                Some(endpoint.id),
                "端点 {} 的地址 {} 认不回来",
                endpoint.id,
                endpoint.url
            );
        }
    }

    #[test]
    fn media_routes_normalize_despite_trailing_path_parameters() {
        // 两种前缀只差 `/a`，尾部都跟参数，尾缀对不上 id，只能靠整段命中。
        assert_eq!(
            canonical_endpoint_id(&MediaLogPrefix::MoocAns.url("100000002", "d41d8")),
            Some("multimedia/log")
        );
        assert_eq!(
            canonical_endpoint_id(&MediaLogPrefix::Legacy.url("100000002", "d41d8")),
            Some("multimedia/log")
        );
        assert_eq!(
            canonical_endpoint_id(&media_status_url("a1b2c3")),
            Some("ananas/status")
        );
    }

    #[test]
    fn relative_paths_and_query_strings_normalize() {
        // 作业列表项的 `data` 属性就是站内相对地址（tests/fixtures/pages/db1.html:1285）。
        assert_eq!(
            canonical_endpoint_id(
                "/mooc-ans/mooc2/work/dowork?courseId=300000001&classId=300000002"
            ),
            Some(DOWORK.id)
        );
        // 交卷回跳的地址由页面 action 拼出，查询串每次都不同。
        assert_eq!(
            canonical_endpoint_id(&format!("{}?courseId=1&classId=2&cpi=3", WORK_PROMPT.url)),
            Some(WORK_PROMPT.id)
        );
        // scheme、协议相对地址、`#` 片段不影响认定。
        assert_eq!(
            canonical_endpoint_id("http://mooc1.chaoxing.com/visit/stucoursemiddle"),
            Some(COURSE_PAGE.id)
        );
        assert_eq!(
            canonical_endpoint_id("//mooc1.chaoxing.com/visit/stucoursemiddle"),
            Some(COURSE_PAGE.id)
        );
        assert_eq!(
            canonical_endpoint_id("https://mooc1.chaoxing.com/visit/stucoursemiddle#top"),
            Some(COURSE_PAGE.id)
        );
        // 子域名写进 id 头段的三条（登录、登录态、课程列表），宿主机名也算证据。
        assert_eq!(canonical_endpoint_id(BASE.url), Some(BASE.id));
        assert_eq!(canonical_endpoint_id(LOGIN.url), Some(LOGIN.id));
        assert_eq!(canonical_endpoint_id(COURSE_LIST.url), Some(COURSE_LIST.id));
        assert_eq!(
            canonical_endpoint_id("https://mooc2-ans.chaoxing.com/visit/courselistdata"),
            Some(COURSE_LIST.id)
        );
    }

    #[test]
    fn registry_ids_pass_through_unchanged() {
        for endpoint in ENDPOINTS {
            assert_eq!(
                canonical_endpoint_id(endpoint.id),
                Some(endpoint.id),
                "注册表 id {} 不该被改写",
                endpoint.id
            );
        }
        assert_eq!(
            canonical_endpoint_id("multimedia/log"),
            Some("multimedia/log")
        );
        assert_eq!(
            canonical_endpoint_id("ananas/status"),
            Some("ananas/status")
        );
    }

    #[test]
    fn unknown_names_stay_unknown() {
        // 末段相同但没其它证据的地址不能认成端点：`/base`、`/list` 这种尾缀太常见。
        for name in [
            "",
            "https://example.com/unknown/path",
            "https://example.com/base",
            "https://example.com/list",
            "https://pan-yz.cldisk.com/unknown/listres2",
            "不存在/端点",
        ] {
            assert_eq!(canonical_endpoint_id(name), None, "{name} 不该认成任何端点");
        }
    }

    #[test]
    fn url_and_id_land_on_the_same_scope() {
        // 9010 命中时 `session::call_url` 交出去的是完整 URL，闸门下一次 acquire 用的是
        // 注册表 id；两边必须是同一行，否则退避写一边、下一次读另一边，等于没有退避。
        assert_eq!(scope_for(PAN_LIST.url), scope_for(PAN_LIST.id));
        assert_eq!(
            scope_for(PAN_LIST.url),
            "endpoint:pan-yz/cldisk/opt/listres"
        );
        assert_eq!(
            scope_for(WORK_PROMPT.url),
            "endpoint:mooc-ans/mooc2/work/prompt"
        );
        assert_eq!(
            scope_for(&MediaLogPrefix::MoocAns.url("100000002", "d41d8")),
            "endpoint:multimedia/log"
        );
        assert_eq!(
            scope_for(&media_status_url("a1b2c3")),
            "endpoint:ananas/status"
        );
        // 类别跟着走：同一个端点的两种写法同属一类。
        assert_eq!(class_of(PAN_LIST.url), Some(RateClass::List));
        assert_eq!(
            class_of(&MediaLogPrefix::MoocAns.url("100000002", "d41d8")),
            Some(RateClass::Media)
        );
        assert_eq!(
            class_of(&media_status_url("a1b2c3")),
            Some(RateClass::Media)
        );
        assert_eq!(class_of(WORK_PROMPT.url), Some(RateClass::Write));
        // 认不出的名字原样留在 scope 里，报错行还看得见地址。
        assert_eq!(
            scope_for("https://example.com/unknown/path"),
            "endpoint:https://example.com/unknown/path"
        );
    }
}
