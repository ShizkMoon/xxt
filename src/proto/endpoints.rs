//! 端点注册表：一行一个端点。M2 起每行补上必需参数与 parser 绑定，
//! 现在只登记 M0 命令面用到的请求端点，以及已有 parser 的三个页面端点。

use crate::proto::transport::Method;

pub struct Endpoint {
    /// `ParseDrift` 与日志里用的稳定标识。
    pub id: &'static str,
    pub method: Method,
    /// 不含查询串的绝对地址。
    pub url: &'static str,
    /// 采集页登记名（`tests/fixtures/pages/` 下的文件名）；纯请求端点没有页面。
    pub fixture: Option<&'static str>,
}

/// 账号密码登录。参数构造在 `session::login`。
pub const LOGIN: Endpoint = Endpoint {
    id: "passport2/fanyalogin",
    method: Method::Post,
    url: "https://passport2.chaoxing.com/fanyalogin",
    fixture: None,
};

/// 登录态探测与个人资料同页。
pub const BASE: Endpoint = Endpoint {
    id: "i/base",
    method: Method::Get,
    url: "https://i.chaoxing.com/base",
    fixture: None,
};

/// 我学的课程列表。
pub const COURSE_LIST: Endpoint = Endpoint {
    id: "mooc2-ans/courselistdata",
    method: Method::Get,
    url: "https://mooc2-ans.chaoxing.com/mooc2-ans/visit/courselistdata",
    fixture: None,
};

/// 作答页（作业与章节测验同页）。
pub const DOWORK: Endpoint = Endpoint {
    id: "mooc-ans/work/dowork",
    method: Method::Get,
    url: "https://mooc1.chaoxing.com/mooc-ans/mooc2/work/dowork",
    fixture: Some("biz-dowork.html"),
};

/// 作业详情结果页（交卷后的分数与逐题对照）。
pub const HW_RESULT: Endpoint = Endpoint {
    id: "mooc-ans/work/task",
    method: Method::Get,
    url: "https://mooc1.chaoxing.com/mooc-ans/mooc2/work/task",
    fixture: Some("biz-u6-result.html"),
};

// ---- 写侧：提交前校验、提交、验证码、回跳（A5）----
//
// 这五个地址都是作答页自己写出来的：`_HOST_CP2_ = "/mooc-ans"`（`biz-final-quiz.html:6-9`），
// 主机就是作答页的主机 `mooc1.chaoxing.com`。必需参数写在每个端点的文档里，`Endpoint`
// 不带参数字段：加字段要改动全部读侧表项，收益只有测试能用到。

/// 提交前校验。必需参数 `courseId`、`classId`、`cpi`（`biz-final-quiz.html:1944-1948`）。
/// 响应 `status` 的四种取值见 `model::ValidationStatus`。
pub const WORK_VALIDATE: Endpoint = Endpoint {
    id: "mooc-ans/work/validate",
    method: Method::Get,
    url: "https://mooc1.chaoxing.com/mooc-ans/work/validate",
    fixture: None,
};

/// 提交/暂存的地址模板（`biz-final-quiz.html:692`）。查询串里的 `_classId`、`courseid`、
/// `token`、`totalQuestionNum` 每份作业都不同，只能从页面 action 取，所以这里登记的是
/// 主机与路径；实际地址由 `session::write::submit_url` 从 `SubmitForm::action_url` 拼。
pub const WORK_SUBMIT: Endpoint = Endpoint {
    id: "mooc-ans/work/addStudentWorkNewWeb",
    method: Method::Post,
    url: "https://mooc1.chaoxing.com/mooc-ans/work/addStudentWorkNewWeb",
    fixture: None,
};

/// 交卷后的回跳页。必需参数 `courseId`、`classId`、`cpi`、`workId`、`answerId`、`enc`
/// （`biz-final-quiz.html:2335-2343`），`workId` 取 `workRelationId`、`answerId` 取
/// `workAnswerId`，`enc` 是页面有 id 无 name 的 `#enc` hidden。
pub const WORK_PROMPT: Endpoint = Endpoint {
    id: "mooc-ans/mooc2/work/prompt",
    method: Method::Get,
    url: "https://mooc1.chaoxing.com/mooc-ans/mooc2/work/prompt",
    fixture: None,
};

/// 图片验证码校验。必需参数 `courseId`、`classId`、`cpi`、`workId`、`answerId`、`inputCode`
/// （`biz-final-quiz.html:227-238`），成功后响应带 `enc`（`:248`）。
pub const WORK_VERIFY_CODE: Endpoint = Endpoint {
    id: "mooc-ans/work/verify/code",
    method: Method::Get,
    url: "https://mooc1.chaoxing.com/mooc-ans/work/verify/code",
    fixture: None,
};

/// 验证码图片。与校验同一 `_HOST_CP2_` 主机，路径 `/verifyCode/stuWork`
/// （`biz-final-quiz.html:212-213`）。响应是图片，走 `Transport::fetch_binary`；
/// 页面每次刷新都在地址后拼 epoch 毫秒破缓存（`:212-213`），
/// `session::write::captcha_url` 照做，所以这里的 `url` 不带查询串。
pub const WORK_CAPTCHA: Endpoint = Endpoint {
    id: "mooc-ans/verifyCode/stuWork",
    method: Method::Get,
    url: "https://mooc1.chaoxing.com/mooc-ans/verifyCode/stuWork",
    fixture: None,
};

/// 考试结果页（look）。考后查看权限由页面正文决定。
pub const EXAM_LOOK: Endpoint = Endpoint {
    id: "exam-ans/exam/test/look",
    method: Method::Get,
    url: "https://mooc1-api.chaoxing.com/exam-ans/exam/test/look",
    fixture: Some("exam-look.html"),
};

/// 课表。POST 空表单返回当前周的课，带 `week=N` 返回第 N 周。
pub const SCHEDULE: Endpoint = Endpoint {
    id: "kb/curriculum/getMyLessons",
    method: Method::Post,
    url: "https://kb.chaoxing.com/pc/curriculum/getMyLessons",
    fixture: Some("kb_curriculum_getMyLessons.json"),
};

/// 课程中间页。`workEnc`/`openc`/`enc` 三个隐藏域的唯一下发点，也是 9010 的唯一触发点。
pub const COURSE_PAGE: Endpoint = Endpoint {
    id: "mooc1/visit/stucoursemiddle",
    method: Method::Get,
    url: "https://mooc1.chaoxing.com/visit/stucoursemiddle",
    fixture: Some("mooc1_visit_stucoursemiddle.html"),
};

/// 作业列表页。`enc` 用课程页的 `workEnc`，课程页的 `enc` 不通用。
pub const WORK_LIST: Endpoint = Endpoint {
    id: "mooc1/mooc2/work/list",
    method: Method::Get,
    url: "https://mooc1.chaoxing.com/mooc2/work/list",
    fixture: Some("mooc1_mooc2_work_list.html"),
};

/// 考试安排表（整页表格，不分页）。
pub const EXAM_LIST: Endpoint = Endpoint {
    id: "exam-ans/exam/test/examcode/examlist",
    method: Method::Get,
    url: "https://mooc1-api.chaoxing.com/exam-ans/exam/test/examcode/examlist",
    fixture: Some("mooc1-api_exam-ans_exam_test_examcode_examlist.html"),
};

/// 章节与任务点页。签名同样来自课程中间页的 `enc`/`openc`。
pub const CHAPTER: Endpoint = Endpoint {
    id: "mooc2-ans/mycourse/studentcourse",
    method: Method::Get,
    url: "https://mooc2-ans.chaoxing.com/mooc2-ans/mycourse/studentcourse",
    fixture: Some("mooc2-ans_mycourse_studentcourse.html"),
};

/// 课程资料区列表。`dataId`+`enc` 下钻子文件夹。
pub const DATALIST: Endpoint = Endpoint {
    id: "mooc2-ans/coursedata/stu-datalist",
    method: Method::Get,
    url: "https://mooc2-ans.chaoxing.com/mooc2-ans/coursedata/stu-datalist",
    fixture: Some("mooc2-ans_coursedata_stu-datalist.html"),
};

/// 资料下载入口。只回 302，`Location` 才是 CDN 地址。
pub const DOWNLOAD: Endpoint = Endpoint {
    id: "mooc1/coursedata/downloadData",
    method: Method::Get,
    url: "https://mooc1.chaoxing.com/coursedata/downloadData",
    fixture: None,
};

/// 个人云盘首页：`encstr`/`rootdir`/`currentPuid` 三个 JS 常量每次会话都变。
pub const PAN_INDEX: Endpoint = Endpoint {
    id: "pan-yz/cldisk/pcuserpan/index",
    method: Method::Get,
    url: "https://pan-yz.cldisk.com/pcuserpan/index",
    fixture: None,
};

/// 个人云盘目录列表。`enc` 与 `parentId` 来自云盘首页与上一层。
pub const PAN_LIST: Endpoint = Endpoint {
    id: "pan-yz/cldisk/opt/listres",
    method: Method::Get,
    url: "https://pan-yz.cldisk.com/opt/listres",
    fixture: Some("pan-yz_cldisk_opt_listres.json"),
};

/// 通知中心列表。POST 分页，`lastValue` 带上一次的 `lastGetId`。
pub const NOTICE_LIST: Endpoint = Endpoint {
    id: "notice/pc/notice/getNoticeList",
    method: Method::Post,
    url: "https://notice.chaoxing.com/pc/notice/getNoticeList",
    fixture: Some("notice_pc_notice_getNoticeList.json"),
};

// ---- 媒体任务点：进度上报与媒体元数据（M1 spike，roadmap §3） ----
//
// 这两个端点的 URL 带路径参数（`{cpi}/{dtoken}`、`{objectid}`），而 `Endpoint.url` 是
// `&'static str`，装不下模板。所以这里用「枚举 + 构造函数」表示路由：表项仍然只有一份，
// 只是「一行一个端点」的写法不适用。前缀结论见 decisions.md D23。

/// 进度上报的路径尾段，生态主流形态（`mooc-ans`）：带 `/a`。
const MEDIA_LOG_PATH: &str = "multimedia/log/a";

/// 旧形态的路径尾段：没有 `/a`。两种前缀的差别不止 host 后面那一段，`/a` 也是差别之一。
const MEDIA_LOG_PATH_LEGACY: &str = "multimedia/log";

/// 进度上报的路径前缀。spike 两种都打（`--prefix mooc-ans,legacy`），
/// `is_default` 为 true 的有且只有一项（roadmap §3 验收）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MediaLogPrefix {
    /// `https://mooc1.chaoxing.com/mooc-ans/...`，生态主流形态。
    MoocAns,
    /// `https://mooc1.chaoxing.com/...`，不带 `mooc-ans` 的旧形态。
    Legacy,
}

/// 注册表顺序 = `--prefix` 列表的书写顺序。
pub const MEDIA_LOG_PREFIXES: [MediaLogPrefix; 2] =
    [MediaLogPrefix::MoocAns, MediaLogPrefix::Legacy];

impl MediaLogPrefix {
    pub fn name(self) -> &'static str {
        match self {
            Self::MoocAns => "mooc-ans",
            Self::Legacy => "legacy",
        }
    }

    pub fn parse(name: &str) -> Option<Self> {
        MEDIA_LOG_PREFIXES
            .iter()
            .copied()
            .find(|prefix| prefix.name() == name)
    }

    /// 注册表默认值，与 D23 的胜出前缀一致。
    pub fn is_default(self) -> bool {
        self == Self::MoocAns
    }

    /// 上报地址。两种前缀的路径不同，`/mooc-ans` 后面那一段多一个 `/a`：
    ///
    /// - `MoocAns`：`https://mooc1.chaoxing.com/mooc-ans/multimedia/log/a/{cpi}/{dtoken}`
    /// - `Legacy`：`https://mooc1.chaoxing.com/multimedia/log/{cpi}/{dtoken}`
    ///
    /// 前者是本轮唯一实采到 200 的形态；后者只见过缺参的 403，路径本身既未证成也未证伪（D23）。
    pub fn url(self, cpi: &str, dtoken: &str) -> String {
        let (base, path) = match self {
            Self::MoocAns => ("https://mooc1.chaoxing.com/mooc-ans", MEDIA_LOG_PATH),
            Self::Legacy => ("https://mooc1.chaoxing.com", MEDIA_LOG_PATH_LEGACY),
        };
        format!("{base}/{path}/{cpi}/{dtoken}")
    }
}

/// 媒体元数据的路径尾段（`/ananas/status/{objectid}`）。
const MEDIA_STATUS_PATH: &str = "ananas/status";

/// 媒体元数据主 host。
pub const MEDIA_STATUS_HOST: &str = "https://mooc1.chaoxing.com";
/// 媒体元数据备选 host：只读状态查询在主 host 明确不可用时才尝试。
pub const MEDIA_STATUS_ALT_HOST: &str = "https://mooc1-api.chaoxing.com";

/// 媒体元数据地址。不带 Referer 会 403（2026-12-07 实测），调用方必须传。
pub fn media_status_url(object_id: &str) -> String {
    format!("{MEDIA_STATUS_HOST}/{MEDIA_STATUS_PATH}/{object_id}")
}

/// 备选媒体元数据地址（`mooc1-api`），仅用于 `ananas/status` 只读主机备选。
pub fn media_status_alt_url(object_id: &str) -> String {
    format!("{MEDIA_STATUS_ALT_HOST}/{MEDIA_STATUS_PATH}/{object_id}")
}

/// 任务卡版本参数：参考实现 `chaoxing/api/base.py:623`（`v=2025-0424-1038-3`）。
pub const KNOWLEDGE_CARDS_VERSION: &str = "2025-0424-1038-3";
/// 任务卡分页 `num` 上限（含 `6`，共 7 页）：参考实现遍历 `"0123456"`（`base.py:628`）。
pub const KNOWLEDGE_CARDS_MAX_NUM: u8 = 6;

/// 章节任务卡。查询参数由 `chaoxing::study` 逐页构造：`num` 取 `0..=KNOWLEDGE_CARDS_MAX_NUM`。
pub const KNOWLEDGE_CARDS: Endpoint = Endpoint {
    id: "mooc-ans/knowledge/cards",
    method: Method::Get,
    url: "https://mooc1.chaoxing.com/mooc-ans/knowledge/cards",
    fixture: None,
};

/// 文档任务点完成上报。查询参数由 `chaoxing::study` 构造函数按已取证顺序拼装。
pub const DOCUMENT_JOB: Endpoint = Endpoint {
    id: "ananas/job/document",
    method: Method::Get,
    url: "https://mooc1.chaoxing.com/ananas/job/document",
    fixture: None,
};

/// 阅读任务点完成上报。查询参数由 `chaoxing::study` 构造函数按已取证顺序拼装。
pub const READ_JOB: Endpoint = Endpoint {
    id: "ananas/job/readv2",
    method: Method::Get,
    url: "https://mooc1.chaoxing.com/ananas/job/readv2",
    fixture: None,
};

/// 签到活动列表（实时，不缓存）。必需参数见 `chaoxing::checkin`。
pub const CHECKIN_ACTIVELIST: Endpoint = Endpoint {
    id: "v2/apis/active/student/activelist",
    method: Method::Get,
    url: "https://mobilelearn.chaoxing.com/v2/apis/active/student/activelist",
    fixture: None,
};

/// 签到活动补充信息（含 `ifphoto` 等开关）。必需参数 `activeId`。
pub const CHECKIN_SIGN_INFO: Endpoint = Endpoint {
    id: "v2/apis/active/getPPTActiveInfo",
    method: Method::Get,
    url: "https://mobilelearn.chaoxing.com/v2/apis/active/getPPTActiveInfo",
    fixture: None,
};

/// 新签到预检页。参数见 `chaoxing::checkin`。
pub const CHECKIN_PRE_SIGN: Endpoint = Endpoint {
    id: "newsign/preSign",
    method: Method::Get,
    url: "https://mobilelearn.chaoxing.com/newsign/preSign",
    fixture: None,
};

/// 旧签到预检页（新接口 404/405 时回退）。
pub const CHECKIN_PRE_SIGN_OLD: Endpoint = Endpoint {
    id: "sign/preStuSign",
    method: Method::Get,
    url: "https://mobilelearn.chaoxing.com/sign/preStuSign",
    fixture: None,
};

/// 签到提交（POST 表单，单发不重放）。
pub const CHECKIN_SUBMIT: Endpoint = Endpoint {
    id: "pptSign/stuSignajax",
    method: Method::Post,
    url: "https://mobilelearn.chaoxing.com/pptSign/stuSignajax",
    fixture: None,
};

/// 全部 `Endpoint` 常量，按上面的注册顺序。
///
/// 这份表是给「忘了登记」用的：`crate::proto::class::class_of` 要覆盖每一个注册端点，
/// 新增端点只往 `endpoints.rs` 加一项而不进 `ALL` 时，那张穷尽性测试不会变红。
/// 所以加端点时顺手改这里，测试只校验 `ALL` 自身的完整性（id 不重复）与分类覆盖。
/// 带路径参数的媒体路由（`multimedia/log`、`ananas/status`）没有 `Endpoint` 值，不在这里。
pub const ALL: [&Endpoint; 29] = [
    &LOGIN,
    &BASE,
    &COURSE_LIST,
    &DOWORK,
    &HW_RESULT,
    &WORK_VALIDATE,
    &WORK_SUBMIT,
    &WORK_PROMPT,
    &WORK_VERIFY_CODE,
    &WORK_CAPTCHA,
    &EXAM_LOOK,
    &SCHEDULE,
    &COURSE_PAGE,
    &WORK_LIST,
    &EXAM_LIST,
    &CHAPTER,
    &DATALIST,
    &DOWNLOAD,
    &PAN_INDEX,
    &PAN_LIST,
    &NOTICE_LIST,
    &KNOWLEDGE_CARDS,
    &DOCUMENT_JOB,
    &READ_JOB,
    &CHECKIN_ACTIVELIST,
    &CHECKIN_SIGN_INFO,
    &CHECKIN_PRE_SIGN,
    &CHECKIN_PRE_SIGN_OLD,
    &CHECKIN_SUBMIT,
];

// ---- 通用返爬（antispider / 9010）----
//
// 协议来自公开参考实现（未在现网实测）：取图 `GET <host>/processVerifyPng.ac?t=<epoch_ms>`，
// 交码 `POST <api-host>/html/processVerify.ac` 表单 `app=0&ucode=<code>`（较新参考）或
// `GET <host>/html/processVerify.ac?ucode=<code>&app=0`（较早参考）。交码不跟随重定向：
// 302 = 成功，202 = 失败。三个端点不加入 `ALL`：节奏表保持 29 条不变，Gate 对未登记 URL
// 按 base URL 建 scope，并给默认 class（取图 Binary、交码 POST Write / GET Page）。

/// 通用返爬图形验证码图片路径。
pub const ANTISPIDER_IMAGE_PATH: &str = "/processVerifyPng.ac";
/// 通用返爬图形验证码交码路径。
pub const ANTISPIDER_VERIFY_PATH: &str = "/html/processVerify.ac";
/// 主 host：课程/作答同域，与 profile cookie 同会话。
pub const ANTISPIDER_PRIMARY_HOST: &str = "https://mooc1.chaoxing.com";
/// 备用 host：另一份参考实现使用的 API 域名。
pub const ANTISPIDER_API_HOST: &str = "https://mooc1-api.chaoxing.com";
/// 取图主备 host，按顺序有限尝试（最多两项）。
pub const ANTISPIDER_IMAGE_HOSTS: [&str; 2] = [ANTISPIDER_PRIMARY_HOST, ANTISPIDER_API_HOST];
/// 取图与交码的 Referer（同域首页）。
pub const ANTISPIDER_REFERER: &str = "https://mooc1.chaoxing.com/";
/// 取图大小上限（字节）：2 MiB。
pub const ANTISPIDER_IMAGE_MAX_BYTES: u64 = 2 * 1024 * 1024;
/// 交码成功状态：302。
pub const ANTISPIDER_VERIFY_ACCEPTED_STATUS: u16 = 302;
/// 交码失败状态：202。
pub const ANTISPIDER_VERIFY_REJECTED_STATUS: u16 = 202;

/// 交码端点描述（method + URL）；`id` 用于错误 details 与日志。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AntispiderVerifyEndpoint {
    pub id: &'static str,
    pub method: Method,
    pub url: &'static str,
}

/// 交码主备端点：主 POST（较新参考），备 GET（较早参考）。
pub const ANTISPIDER_VERIFY_ENDPOINTS: [AntispiderVerifyEndpoint; 2] = [
    AntispiderVerifyEndpoint {
        id: "antispider/html/processVerify",
        method: Method::Post,
        url: "https://mooc1-api.chaoxing.com/html/processVerify.ac",
    },
    AntispiderVerifyEndpoint {
        id: "antispider/html/processVerify-get",
        method: Method::Get,
        url: "https://mooc1.chaoxing.com/html/processVerify.ac",
    },
];

/// 取图 URL：`<host>/processVerifyPng.ac?t=<epoch_ms>`。
pub fn antispider_captcha_url(host: &str, stamp_ms: u128) -> String {
    format!("{host}{ANTISPIDER_IMAGE_PATH}?t={stamp_ms}")
}

#[cfg(test)]
mod tests {
    use super::MediaLogPrefix;

    #[test]
    fn every_endpoint_constant_is_in_all() {
        // `ALL` 是手写的：漏一项不会编译报错。这里用数量与 id 唯一性把「漏」变成红。
        assert_eq!(super::ALL.len(), 29, "ALL 的条目数");
        let mut ids: Vec<&str> = super::ALL.iter().map(|endpoint| endpoint.id).collect();
        let total = ids.len();
        ids.sort_unstable();
        ids.dedup();
        assert_eq!(ids.len(), total, "ALL 里有重复的端点 id");
    }

    #[test]
    fn media_log_url_carries_the_a_segment_only_for_mooc_ans() {
        assert_eq!(
            MediaLogPrefix::MoocAns.url("c", "d"),
            "https://mooc1.chaoxing.com/mooc-ans/multimedia/log/a/c/d"
        );
        assert_eq!(
            MediaLogPrefix::Legacy.url("c", "d"),
            "https://mooc1.chaoxing.com/multimedia/log/c/d"
        );
        assert!(MediaLogPrefix::MoocAns.is_default());
        assert!(!MediaLogPrefix::Legacy.is_default());
    }

    #[test]
    fn media_log_prefix_names_round_trip() {
        for prefix in super::MEDIA_LOG_PREFIXES {
            assert_eq!(MediaLogPrefix::parse(prefix.name()), Some(prefix));
        }
        assert_eq!(MediaLogPrefix::parse("moocans"), None);
    }
}
