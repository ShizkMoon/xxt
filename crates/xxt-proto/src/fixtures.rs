//! 采集页登记表（D18）。`tests/fixtures/pages/` 是唯一一份 fixture，proto 只登记文件名，
//! 读取由测试用 `include_str!` 完成——协议层不碰文件系统。
//!
//! 前 20 个页面来自 `C:\Repos\xuexitong-submit` 仓库根 15 个与 `.tmp_pages/` 5 个，原名照搬。
//! M2 新增的 8 个按端点 id 命名（`/` 换成 `_`），其中 4 个是 PRD §4 要求补的
//! （课表、通知、资料、云盘），另外 4 个（课程页、作业列表、章节页、考试列表）是
//! 让 M2 的每个 parser 都有 fixture 锁着。**这 8 个是手工构造的**：没有采集条件
//! （账号无作业/无考试/课表为空），DOM 依据是旧读侧 `xuexitong_mcp/client.py` 里
//! 的选择器与正则；live 验真之后应换成真页采集。JSON 响应不是页面，单独一张表。
//!
//! A4 再加一个**合成页** `synthetic-dowork-listening.html`：真实听力作业页样本为零，
//! 它按参考仓库 `tests/test_listening.py:22-48` 的合成页改写，只用来锁组合题子题、
//! 两套选项布局与朗读音频的解析形状，不能当真实页面形态的依据。

/// 全部 `.html` 采集页，按文件名排序比较。
pub const REGISTERED_PAGES: [&str; 26] = [
    "biz-dowork.html",
    "biz-final-quiz.html",
    "biz-hw.html",
    "biz-u6-dowork.html",
    "biz-u6-result.html",
    "biz2.html",
    "db1.html",
    "evallist-after.html",
    "evallist-exp9.html",
    "evallist.html",
    "evalmark-3394078.html",
    "evalmark-3394079.html",
    "evalmark-exp9-3447403.html",
    "evalview-3394078.html",
    "evalview-3394079.html",
    "exam-look.html",
    "exam-start.html",
    "hp1.html",
    "hw_detail.html",
    "mooc1-api_exam-ans_exam_test_examcode_examlist.html",
    "mooc1_mooc2_work_list.html",
    "mooc1_visit_stucoursemiddle.html",
    "mooc2-ans_coursedata_stu-datalist.html",
    "mooc2-ans_mycourse_studentcourse.html",
    "oo-exp9.html",
    "synthetic-dowork-listening.html",
];

/// JSON 响应体（课表、通知、云盘列表）。同样按文件名排序。
pub const REGISTERED_JSON: [&str; 3] = [
    "kb_curriculum_getMyLessons.json",
    "notice_pc_notice_getNoticeList.json",
    "pan-yz_cldisk_opt_listres.json",
];

/// 已接 parser 的页面：M0 的六个试点页 + M2 的五个页面 + A4 的合成听力页。
pub const PARSED_PAGES: [&str; 12] = [
    "biz-dowork.html",
    "biz-final-quiz.html",
    "biz-u6-result.html",
    "exam-look.html",
    "hw_detail.html",
    "mooc1-api_exam-ans_exam_test_examcode_examlist.html",
    "mooc1_mooc2_work_list.html",
    "mooc1_visit_stucoursemiddle.html",
    "mooc2-ans_coursedata_stu-datalist.html",
    "mooc2-ans_mycourse_studentcourse.html",
    "oo-exp9.html",
    "synthetic-dowork-listening.html",
];

/// 已接 parser 的 JSON 响应。
pub const PARSED_JSON: [&str; 3] = [
    "kb_curriculum_getMyLessons.json",
    "notice_pc_notice_getNoticeList.json",
    "pan-yz_cldisk_opt_listres.json",
];
