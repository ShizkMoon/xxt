//! 命令面（D12 的账号组里 M0 的五条）：login、whoami、courses、doctor、status。
//!
//! 这里只做三件事：解析参数、选输出格式、把 `anyhow::Error` 交给 `exit` 换成退出码。
//! 流程在 `app`，错误分类在 `exit`，退出码映射只在 `main` 用一次。

pub mod account;
pub mod brush;
pub mod exit;
pub mod output;
pub mod read;

use std::path::{Path, PathBuf};

use clap::{Parser, Subcommand};

#[derive(Debug, Parser)]
#[command(
    name = "xxt",
    version,
    about = "学习通统一客户端",
    arg_required_else_help = true
)]
pub struct Cli {
    /// 输出 JSON。成功时是裸对象/数组（键集与旧 xxt 一致），失败时是错误信封。
    #[arg(long, global = true)]
    pub json: bool,

    /// 调试用：把网络换成读这个目录里的采集页（<端点 id>.html）。仅 debug 构建。
    #[cfg(debug_assertions)]
    #[arg(long, global = true, value_name = "DIR")]
    pub replay: Option<PathBuf>,

    #[command(subcommand)]
    pub command: Command,
}

impl Cli {
    /// release 构建里没有 `replay` 字段，方法签名保持不变，让调用方不必写 cfg。
    pub fn replay(&self) -> Option<&Path> {
        #[cfg(debug_assertions)]
        {
            self.replay.as_deref()
        }
        #[cfg(not(debug_assertions))]
        {
            None
        }
    }
}

#[derive(Debug, Subcommand)]
pub enum Command {
    /// 账号密码登录，密码从 stdin 读一行
    Login {
        #[arg(long)]
        phone: String,
        /// 只接受这种传法：密码不进 argv（进程列表、命令历史）
        #[arg(long)]
        password_stdin: bool,
    },
    /// 当前账号资料
    Whoami,
    /// 我学的课程
    Courses,
    /// 本机四项自检
    Doctor {
        /// 追加一次单请求探测（唯一会触网的选项）
        #[arg(long)]
        online: bool,
    },
    /// 本机状态，默认零网络
    Status {
        /// 额外做一次登录态探测
        #[arg(long)]
        probe: bool,
    },
    /// 刷课（M1 只有协议探针，plan/start 随 M4 落地）
    Brush {
        #[command(subcommand)]
        command: BrushCommand,
    },
    /// 任务点完成进度（默认只看本周有课的课）
    Progress {
        /// 不按本周课表过滤，扫全部课程
        #[arg(long)]
        all_courses: bool,
    },
    /// 章节任务点明细
    Chapters {
        /// 课程名关键词（精确同名优先，否则取第一个包含者）
        course: String,
        /// 同名多班时按班号精确选
        #[arg(long)]
        clazzid: Option<String>,
        /// 只看还没完成的小节
        #[arg(long)]
        todo: bool,
    },
    /// 作业：list 截止看板与列表、show/info 单份详情
    Hw {
        #[command(subcommand)]
        command: HwCommand,
    },
    /// 作业列表（已弃用，等价 `hw list`）
    HwLs {
        course: String,
        #[arg(long)]
        clazzid: Option<String>,
    },
    /// 单份作业详情（已弃用，等价 `hw show`）
    HwInfo {
        course: String,
        index: u32,
        #[arg(long)]
        clazzid: Option<String>,
    },
    /// 通知中心
    Notice {
        /// 最多取几条
        #[arg(long, value_name = "N", default_value_t = 20)]
        limit: usize,
        /// 只看未读
        #[arg(long)]
        unread: bool,
        /// 关键词（客户端过滤，服务端的 kw 参数无效）
        #[arg(long, value_name = "KW")]
        kw: Option<String>,
        /// 带正文
        #[arg(long)]
        full: bool,
    },
    /// 今天的课
    Today,
    /// 下一节课
    Next,
    /// 某一教学周的课表，缺省本周
    Week {
        #[arg(long, value_name = "N")]
        week: Option<u32>,
    },
    /// 导出全学期课表为 iCalendar 文件
    Ics {
        #[arg(short, long, value_name = "PATH")]
        output: PathBuf,
        /// 日历名，缺省 `课表-<学年>`
        #[arg(long, value_name = "NAME")]
        name: Option<String>,
    },
    /// 课程资料区
    Materials {
        /// 课程名关键词
        course: String,
        #[arg(long)]
        clazzid: Option<String>,
        /// 递归搜索的关键词；不给只列当前层
        #[arg(long, value_name = "KW")]
        find: Option<String>,
        /// 递归层数（1 = 只看第一层）
        #[arg(long, value_name = "N", default_value_t = 2)]
        depth: u32,
    },
    /// 下载一份资料（走 302 到 CDN）
    Download {
        /// 课程名关键词
        course: String,
        #[arg(long)]
        clazzid: Option<String>,
        /// 资料编号（`materials --json` 的 `data_id`）
        #[arg(long, value_name = "ID")]
        id: Option<i64>,
        /// 按名字关键词定位
        #[arg(long, value_name = "KW")]
        find: Option<String>,
        /// 落盘目录
        #[arg(short, long, value_name = "DIR", default_value = "out")]
        out: PathBuf,
    },
    /// 个人云盘
    Pan {
        /// 文件夹 id；缺省列根目录
        folder: Option<String>,
    },
    /// 考试安排
    Exam {
        #[command(subcommand)]
        command: ExamCommand,
    },
}

#[derive(Debug, Subcommand)]
pub enum HwCommand {
    /// 作业列表（默认只列未交的）
    List {
        /// 只看这一门课（关键词）
        #[arg(long, value_name = "KW")]
        course: Option<String>,
        #[arg(long)]
        clazzid: Option<String>,
        /// 不按本周课表过滤
        #[arg(long)]
        all_courses: bool,
        /// 连已交/已批阅的作业一起列
        #[arg(long)]
        all: bool,
    },
    /// 单份作业详情
    Show {
        course: String,
        index: u32,
        #[arg(long)]
        clazzid: Option<String>,
    },
    /// 单份作业详情（与 show 同一份输出）
    Info {
        course: String,
        index: u32,
        #[arg(long)]
        clazzid: Option<String>,
    },
}

#[derive(Debug, Subcommand)]
pub enum ExamCommand {
    /// 考试安排列表（默认只留开学后的）
    List {
        /// 连往年的考试一起看
        #[arg(long)]
        all: bool,
    },
}

#[derive(Debug, Subcommand)]
pub enum BrushCommand {
    /// 视频进度上报探针：一行一次上报，JSONL 到 stdout
    Probe(ProbeArgs),
}

#[derive(Debug, clap::Args)]
pub struct ProbeArgs {
    /// isdrag 取值列表，写法 `isdrag=0,3,4`
    #[arg(long, value_name = "LIST", default_value = "isdrag=3")]
    pub variants: String,
    /// 路径前缀列表，写法 `mooc-ans,legacy`
    #[arg(long, value_name = "LIST", default_value = "mooc-ans")]
    pub prefix: String,
    /// 每个组合只打一拍（回放用它出齐 3×2 行）
    #[arg(long)]
    pub once: bool,
    /// 每个组合打几跳（真账号默认 3，`--once` 时忽略）
    #[arg(long, value_name = "N", default_value_t = 3)]
    pub jumps: u8,
    /// JSONL 报告路径，缺省 `out/m1-isdrag.jsonl`
    #[arg(long, value_name = "PATH")]
    pub report: Option<PathBuf>,
    /// 课程，写法 `<courseid>:<clazzid>`
    #[arg(long, value_name = "COURSEID:CLAZZID")]
    pub course: Option<String>,
    /// 媒体任务点的 objectId（32 位 hex）
    #[arg(long, value_name = "OBJECTID")]
    pub object: Option<String>,
    /// 任务点 jobid（比对任务卡，不一致就停）
    #[arg(long, value_name = "JOBID")]
    pub job: Option<String>,
    /// 回放用：响应里没有 duration 时按这个秒数补（真账号从 ananas/status 取，不用它）
    #[arg(long, value_name = "SECS")]
    pub duration: Option<u32>,
    /// 首跳的 playingTime（秒）。缺省续报告里的服务端 playTime；
    /// 探 isPassed 阈值时用它直接跳到片尾附近
    #[arg(long, value_name = "SECS")]
    pub start: Option<u32>,
    /// 直接指定 knowledgeid，跳过章节目录扫描
    #[arg(long, value_name = "KID")]
    pub knowledge: Option<String>,
    /// 章节目录扫描上限（找不到 objectId 时停下）
    #[arg(long, value_name = "N", default_value_t = 12)]
    pub scan_max: u8,
    /// 只判起点：读报告里的服务端 playTime，算 startFrom
    #[arg(long)]
    pub resume_check: bool,
}
