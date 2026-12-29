//! 请求速率类别：鉴权、页面、列表、媒体、二进制与写入。

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum RateClass {
    Auth = 0,
    Page = 1,
    List = 2,
    Media = 3,
    Binary = 4,
    Write = 5,
}

macro_rules! rate_all {
    ($($variant:ident)*) => {
        [$( RateClass::$variant ),*]
    };
}

pub const ALL: [RateClass; 6] = rate_all! { Auth Page List Media Binary Write };

impl RateClass {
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

    pub fn parse(name: &str) -> Option<Self> {
        ALL.iter().copied().find(|class| class.as_str() == name)
    }

    pub fn index(self) -> usize {
        self as usize
    }
}

pub fn class_of(endpoint_id: &str) -> Option<RateClass> {
    class_of_id(canonical_endpoint_id(endpoint_id)?)
}

macro_rules! class_ids {
    ($($class:ident: $($id:literal),+;)*) => {
        fn class_of_id(endpoint_id: &str) -> Option<RateClass> {
            match endpoint_id {
                $($($id)|+ => Some(RateClass::$class),)*
                _ => None,
            }
        }
    };
}

class_ids! {
    Auth: "passport2/fanyalogin", "i/base";
    Page: "mooc1/visit/stucoursemiddle", "mooc-ans/work/dowork", "mooc-ans/work/task",
        "exam-ans/exam/test/look", "mooc2-ans/mycourse/studentcourse", "mooc-ans/knowledge/cards",
        "pan-yz/cldisk/pcuserpan/index", "mooc-ans/verifyCode/stuWork", "newsign/preSign", "sign/preStuSign";
    List: "mooc2-ans/courselistdata", "kb/curriculum/getMyLessons", "mooc1/mooc2/work/list",
        "exam-ans/exam/test/examcode/examlist", "mooc2-ans/coursedata/stu-datalist",
        "pan-yz/cldisk/opt/listres", "notice/pc/notice/getNoticeList",
        "v2/apis/active/student/activelist", "v2/apis/active/getPPTActiveInfo";
    Media: "multimedia/log", "ananas/status", "ananas/job/document", "ananas/job/readv2";
    Binary: "mooc1/coursedata/downloadData";
    Write: "mooc-ans/work/validate", "mooc-ans/work/addStudentWorkNewWeb", "upload-ans/ueditorupload/attachment",
        "mooc-ans/mooc2/work/prompt", "mooc-ans/work/verify/code", "pptSign/stuSignajax";
}

const MEDIA_ROUTE_IDS: [&str; 2] = ["multimedia/log", "ananas/status"];

fn registered_ids() -> impl Iterator<Item = &'static str> {
    crate::proto::endpoints::ALL
        .iter()
        .map(|endpoint| endpoint.id)
        .chain(MEDIA_ROUTE_IDS)
}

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

pub fn scope_for(endpoint_id: &str) -> String {
    let id = canonical_endpoint_id(endpoint_id).unwrap_or(endpoint_id);
    format!("endpoint:{id}")
}

pub fn class_scope(class: RateClass) -> String {
    format!("class:{}", class.as_str())
}

pub fn endpoint_of_scope(scope: &str) -> &str {
    scope.strip_prefix("endpoint:").unwrap_or(scope)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::proto::endpoints as ep;
    use crate::proto::endpoints::{MediaLogPrefix, media_status_url};
    fn canon(input: &str, expected: Option<&str>) {
        assert_eq!(canonical_endpoint_id(input), expected, "{input}");
    }
    #[test]
    fn scopes_carry_the_endpoint_id_verbatim() {
        assert_eq!(
            scope_for(ep::COURSE_PAGE.id),
            "endpoint:mooc1/visit/stucoursemiddle"
        );
        assert_eq!(scope_for("multimedia/log"), "endpoint:multimedia/log");
        assert_eq!(class_scope(RateClass::Page), "class:Page");
        assert_eq!(
            endpoint_of_scope(&scope_for(ep::COURSE_PAGE.id)),
            ep::COURSE_PAGE.id
        );
        assert_eq!(endpoint_of_scope("class:Page"), "class:Page");
    }
    #[test]
    fn media_routes_normalize_despite_trailing_path_parameters() {
        // 两种前缀只差 `/a`，尾部都跟参数，尾缀对不上 id，只能靠整段命中。
        for prefix in [MediaLogPrefix::MoocAns, MediaLogPrefix::Legacy] {
            assert_eq!(
                canonical_endpoint_id(&prefix.url("100000002", "d41d8")),
                Some("multimedia/log")
            );
        }
        assert_eq!(
            canonical_endpoint_id(&media_status_url("a1b2c3")),
            Some("ananas/status")
        );
    }
    #[test]
    fn relative_paths_query_strings_and_unknown_names_normalize() {
        // 作业列表项的 `data` 属性就是站内相对地址（tests/fixtures/pages/db1.html:1285）。
        canon(
            "/mooc-ans/mooc2/work/dowork?courseId=300000001&classId=300000002",
            Some(ep::DOWORK.id),
        );
        // 交卷回跳的地址由页面 action 拼出，查询串每次都不同。
        assert_eq!(
            canonical_endpoint_id(&format!(
                "{}?courseId=1&classId=2&cpi=3",
                ep::WORK_PROMPT.url
            )),
            Some(ep::WORK_PROMPT.id)
        );
        // scheme、协议相对地址、`#` 片段不影响认定。
        for url in [
            "http://mooc1.chaoxing.com/visit/stucoursemiddle",
            "//mooc1.chaoxing.com/visit/stucoursemiddle",
            "https://mooc1.chaoxing.com/visit/stucoursemiddle#top",
        ] {
            canon(url, Some(ep::COURSE_PAGE.id));
        }
        // 子域名写进 id 头段的三条（登录、登录态、课程列表），宿主机名也算证据。
        for endpoint in [ep::BASE, ep::LOGIN, ep::COURSE_LIST] {
            canon(endpoint.url, Some(endpoint.id));
        }
        canon(
            "https://mooc2-ans.chaoxing.com/visit/courselistdata",
            Some(ep::COURSE_LIST.id),
        );
        // 末段相同但没其它证据的地址不能认成端点：`/base`、`/list` 这种尾缀太常见。
        for name in [
            "",
            "https://example.com/unknown/path",
            "https://example.com/base",
            "https://example.com/list",
            "https://pan-yz.cldisk.com/unknown/listres2",
            "不存在/端点",
        ] {
            canon(name, None);
        }
    }
    #[test]
    fn url_and_id_land_on_the_same_scope() {
        // 9010 命中时 `session::call_url` 交出去的是完整 URL，闸门下一次 acquire 用的是注册表 id；
        // 两边必须是同一行，否则退避写一边、下一次读另一边，等于没有退避。
        assert_eq!(scope_for(ep::PAN_LIST.url), scope_for(ep::PAN_LIST.id));
        assert_eq!(
            scope_for(ep::PAN_LIST.url),
            "endpoint:pan-yz/cldisk/opt/listres"
        );
        assert_eq!(
            scope_for(ep::WORK_PROMPT.url),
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
        assert_eq!(class_of(ep::PAN_LIST.url), Some(RateClass::List));
        assert_eq!(
            class_of(&MediaLogPrefix::MoocAns.url("100000002", "d41d8")),
            Some(RateClass::Media)
        );
        assert_eq!(
            class_of(&media_status_url("a1b2c3")),
            Some(RateClass::Media)
        );
        assert_eq!(class_of(ep::WORK_PROMPT.url), Some(RateClass::Write));
        // 认不出的名字原样留在 scope 里，报错行还看得见地址。
        assert_eq!(
            scope_for("https://example.com/unknown/path"),
            "endpoint:https://example.com/unknown/path"
        );
    }
}
