//! 采集页登记表（D18）。`tests/fixtures/pages/` 是唯一一份 fixture，proto 只登记文件名，
//! 读取由测试用 `include_str!` 完成——协议层不碰文件系统。
//!
//! 20 个页面来自 `C:\Repos\xuexitong-submit` 仓库根 15 个与 `.tmp_pages/` 5 个，原名照搬。
//! `PARSED` 是 M0 已有 parser 的六页，其余 14 页随 M2/M3/M4/M7 的 parser 落地接上。

/// 全部登记的采集页，按目录内文件名排序比较。
pub const REGISTERED_PAGES: [&str; 20] = [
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
    "oo-exp9.html",
];

/// M0 接上 parser 的六页。
pub const PARSED_PAGES: [&str; 6] = [
    "biz-dowork.html",
    "biz-final-quiz.html",
    "biz-u6-result.html",
    "exam-look.html",
    "hw_detail.html",
    "oo-exp9.html",
];
