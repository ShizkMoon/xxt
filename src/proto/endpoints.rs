//! 学习通端点表：路径、方法、速率类别与媒体日志前缀。

use crate::proto::transport::Method;

macro_rules! endpoint {
    ($name:ident $id:literal $method:ident $url:literal $fixture:expr) => {
        pub const $name: Endpoint = Endpoint {
            id: $id,
            method: Method::$method,
            url: $url,
            fixture: $fixture,
        };
    };
}

macro_rules! endpoints_all {
    ($($name:ident)*) => {
        [$( &$name ),*]
    };
}

pub struct Endpoint {
    pub id: &'static str,
    pub method: Method,
    pub url: &'static str,
    pub fixture: Option<&'static str>,
}

endpoint!(LOGIN "passport2/fanyalogin" Post "https://passport2.chaoxing.com/fanyalogin" None);

endpoint!(BASE "i/base" Get "https://i.chaoxing.com/base" None);

endpoint!(COURSE_LIST "mooc2-ans/courselistdata" Get "https://mooc2-ans.chaoxing.com/mooc2-ans/visit/courselistdata" None);

endpoint!(DOWORK "mooc-ans/work/dowork" Get "https://mooc1.chaoxing.com/mooc-ans/mooc2/work/dowork" Some("biz-dowork.html"));

endpoint!(HW_RESULT "mooc-ans/work/task" Get "https://mooc1.chaoxing.com/mooc-ans/mooc2/work/task" Some("biz-u6-result.html"));

endpoint!(WORK_VALIDATE "mooc-ans/work/validate" Get "https://mooc1.chaoxing.com/mooc-ans/work/validate" None);

endpoint!(WORK_SUBMIT "mooc-ans/work/addStudentWorkNewWeb" Post "https://mooc1.chaoxing.com/mooc-ans/work/addStudentWorkNewWeb" None);

endpoint!(WORK_UPLOAD "upload-ans/ueditorupload/attachment" Post "https://mooc1.chaoxing.com/upload-ans/ueditorupload/attachment" None);

endpoint!(WORK_PROMPT "mooc-ans/mooc2/work/prompt" Get "https://mooc1.chaoxing.com/mooc-ans/mooc2/work/prompt" None);

endpoint!(WORK_VERIFY_CODE "mooc-ans/work/verify/code" Get "https://mooc1.chaoxing.com/mooc-ans/work/verify/code" None);

endpoint!(WORK_CAPTCHA "mooc-ans/verifyCode/stuWork" Get "https://mooc1.chaoxing.com/mooc-ans/verifyCode/stuWork" None);

endpoint!(EXAM_LOOK "exam-ans/exam/test/look" Get "https://mooc1-api.chaoxing.com/exam-ans/exam/test/look" Some("exam-look.html"));

endpoint!(SCHEDULE "kb/curriculum/getMyLessons" Post "https://kb.chaoxing.com/pc/curriculum/getMyLessons" Some("kb_curriculum_getMyLessons.json"));

endpoint!(COURSE_PAGE "mooc1/visit/stucoursemiddle" Get "https://mooc1.chaoxing.com/visit/stucoursemiddle" Some("mooc1_visit_stucoursemiddle.html"));

endpoint!(WORK_LIST "mooc1/mooc2/work/list" Get "https://mooc1.chaoxing.com/mooc2/work/list" Some("mooc1_mooc2_work_list.html"));

endpoint!(EXAM_LIST "exam-ans/exam/test/examcode/examlist" Get "https://mooc1-api.chaoxing.com/exam-ans/exam/test/examcode/examlist" Some("mooc1-api_exam-ans_exam_test_examcode_examlist.html"));

endpoint!(CHAPTER "mooc2-ans/mycourse/studentcourse" Get "https://mooc2-ans.chaoxing.com/mooc2-ans/mycourse/studentcourse" Some("mooc2-ans_mycourse_studentcourse.html"));

endpoint!(DATALIST "mooc2-ans/coursedata/stu-datalist" Get "https://mooc2-ans.chaoxing.com/mooc2-ans/coursedata/stu-datalist" Some("mooc2-ans_coursedata_stu-datalist.html"));

endpoint!(DOWNLOAD "mooc1/coursedata/downloadData" Get "https://mooc1.chaoxing.com/coursedata/downloadData" None);

endpoint!(PAN_INDEX "pan-yz/cldisk/pcuserpan/index" Get "https://pan-yz.cldisk.com/pcuserpan/index" None);

endpoint!(PAN_LIST "pan-yz/cldisk/opt/listres" Get "https://pan-yz.cldisk.com/opt/listres" Some("pan-yz_cldisk_opt_listres.json"));

endpoint!(NOTICE_LIST "notice/pc/notice/getNoticeList" Post "https://notice.chaoxing.com/pc/notice/getNoticeList" Some("notice_pc_notice_getNoticeList.json"));

const MEDIA_LOG_PATH: &str = "multimedia/log/a";

const MEDIA_LOG_PATH_LEGACY: &str = "multimedia/log";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MediaLogPrefix {
    MoocAns,
    Legacy,
}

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

    pub fn is_default(self) -> bool {
        self == Self::MoocAns
    }

    pub fn url(self, cpi: &str, dtoken: &str) -> String {
        let (base, path) = match self {
            Self::MoocAns => ("https://mooc1.chaoxing.com/mooc-ans", MEDIA_LOG_PATH),
            Self::Legacy => ("https://mooc1.chaoxing.com", MEDIA_LOG_PATH_LEGACY),
        };
        format!("{base}/{path}/{cpi}/{dtoken}")
    }
}

const MEDIA_STATUS_PATH: &str = "ananas/status";

pub const MEDIA_STATUS_HOST: &str = "https://mooc1.chaoxing.com";
pub const MEDIA_STATUS_ALT_HOST: &str = "https://mooc1-api.chaoxing.com";

pub fn media_status_url(object_id: &str) -> String {
    format!("{MEDIA_STATUS_HOST}/{MEDIA_STATUS_PATH}/{object_id}")
}

pub fn media_status_alt_url(object_id: &str) -> String {
    format!("{MEDIA_STATUS_ALT_HOST}/{MEDIA_STATUS_PATH}/{object_id}")
}

pub const KNOWLEDGE_CARDS_VERSION: &str = "2025-0424-1038-3";
pub const KNOWLEDGE_CARDS_MAX_NUM: u8 = 6;

endpoint!(KNOWLEDGE_CARDS "mooc-ans/knowledge/cards" Get "https://mooc1.chaoxing.com/mooc-ans/knowledge/cards" None);

endpoint!(DOCUMENT_JOB "ananas/job/document" Get "https://mooc1.chaoxing.com/ananas/job/document" None);

endpoint!(READ_JOB "ananas/job/readv2" Get "https://mooc1.chaoxing.com/ananas/job/readv2" None);

endpoint!(CHECKIN_ACTIVELIST "v2/apis/active/student/activelist" Get "https://mobilelearn.chaoxing.com/v2/apis/active/student/activelist" None);

endpoint!(CHECKIN_SIGN_INFO "v2/apis/active/getPPTActiveInfo" Get "https://mobilelearn.chaoxing.com/v2/apis/active/getPPTActiveInfo" None);

endpoint!(CHECKIN_PRE_SIGN "newsign/preSign" Get "https://mobilelearn.chaoxing.com/newsign/preSign" None);

endpoint!(CHECKIN_PRE_SIGN_OLD "sign/preStuSign" Get "https://mobilelearn.chaoxing.com/sign/preStuSign" None);

endpoint!(CHECKIN_SUBMIT "pptSign/stuSignajax" Post "https://mobilelearn.chaoxing.com/pptSign/stuSignajax" None);

pub const ALL: [&Endpoint; 30] = endpoints_all! {
    LOGIN BASE COURSE_LIST DOWORK HW_RESULT WORK_VALIDATE WORK_SUBMIT WORK_UPLOAD WORK_PROMPT WORK_VERIFY_CODE
    WORK_CAPTCHA EXAM_LOOK SCHEDULE COURSE_PAGE WORK_LIST EXAM_LIST CHAPTER DATALIST DOWNLOAD PAN_INDEX
    PAN_LIST NOTICE_LIST KNOWLEDGE_CARDS DOCUMENT_JOB READ_JOB CHECKIN_ACTIVELIST CHECKIN_SIGN_INFO CHECKIN_PRE_SIGN CHECKIN_PRE_SIGN_OLD CHECKIN_SUBMIT
};

pub const ANTISPIDER_IMAGE_PATH: &str = "/processVerifyPng.ac";
pub const ANTISPIDER_VERIFY_PATH: &str = "/html/processVerify.ac";
pub const ANTISPIDER_PRIMARY_HOST: &str = "https://mooc1.chaoxing.com";
pub const ANTISPIDER_API_HOST: &str = "https://mooc1-api.chaoxing.com";
pub const ANTISPIDER_IMAGE_HOSTS: [&str; 2] = [ANTISPIDER_PRIMARY_HOST, ANTISPIDER_API_HOST];
pub const ANTISPIDER_REFERER: &str = "https://mooc1.chaoxing.com/";
pub const ANTISPIDER_IMAGE_MAX_BYTES: u64 = 2 * 1024 * 1024;
pub const ANTISPIDER_VERIFY_ACCEPTED_STATUS: u16 = 302;
pub const ANTISPIDER_VERIFY_REJECTED_STATUS: u16 = 202;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AntispiderVerifyEndpoint {
    pub id: &'static str,
    pub method: Method,
    pub url: &'static str,
}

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

pub fn antispider_captcha_url(host: &str, stamp_ms: u128) -> String {
    format!("{host}{ANTISPIDER_IMAGE_PATH}?t={stamp_ms}")
}

#[cfg(test)]
mod tests {
    use super::{ALL, MEDIA_LOG_PREFIXES, MediaLogPrefix};

    #[test]
    fn all_has_expected_len_and_unique_ids() {
        assert_eq!(ALL.len(), 30);
        let mut ids: Vec<&str> = ALL.iter().map(|endpoint| endpoint.id).collect();
        let total = ids.len();
        ids.sort_unstable();
        ids.dedup();
        assert_eq!(ids.len(), total);
    }

    #[test]
    fn media_log_prefixes_urls_and_names_round_trip() {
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
        for prefix in MEDIA_LOG_PREFIXES {
            assert_eq!(MediaLogPrefix::parse(prefix.name()), Some(prefix));
        }
        assert_eq!(MediaLogPrefix::parse("moocans"), None);
    }
}
