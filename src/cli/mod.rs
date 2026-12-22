//! v2 CLI：只输出 JSON（或 NDJSON），稳定退出码；命令树按设计 §6。

pub mod output;

mod admin;
mod agent_run;
mod execute;
mod input;
pub(crate) mod local;
pub(crate) mod remote;

use std::path::PathBuf;

use clap::{Parser, Subcommand, ValueEnum};

use crate::kernel::error::KernelError;

/// 退出码与错误信封边界：`main` 只处理这两种结果。
pub enum CliError {
    /// 新内核错误：stdout 写 `xxt.error/v1`，退出码由 `KernelError::exit_code` 给出。
    Kernel(KernelError),
    /// 已自行输出结果（或 `agent run` 只允许 stderr 诊断）的退出码。
    Silent(u8),
}

impl From<KernelError> for CliError {
    fn from(error: KernelError) -> Self {
        Self::Kernel(error)
    }
}

#[derive(Debug, Clone, Parser)]
#[command(
    name = "xxt",
    version,
    about = "xxt v2：学习通统一客户端（JSON 输出）",
    disable_help_subcommand = true
)]
pub struct Cli {
    /// 目标 profile：数字 id，或 profiles.name / phone 的唯一匹配。
    #[arg(long, global = true)]
    pub profile: Option<String>,

    /// 数据目录（默认 XXT_HOME 或平台数据目录）。
    #[arg(long = "data-dir", global = true)]
    pub data_dir: Option<PathBuf>,

    /// 配置文件路径（TOML）。
    #[arg(long, global = true)]
    pub config: Option<PathBuf>,

    /// 远程服务基址；给出后走 HTTP API。
    #[arg(long, global = true)]
    pub server: Option<String>,

    /// 远程 API key 文件（或环境变量 XXT_API_KEY）。
    #[arg(long = "key-file", global = true)]
    pub key_file: Option<PathBuf>,

    /// 允许对非回环地址使用明文 HTTP（serve / 远程客户端）。
    #[arg(long = "allow-insecure", global = true)]
    pub allow_insecure: bool,

    /// 兼容旧脚本的隐藏空操作；v2 默认始终输出 JSON。
    #[arg(long, global = true, hide = true)]
    pub json: bool,

    #[command(subcommand)]
    pub command: Command,
}

#[derive(Debug, Clone, Subcommand)]
pub enum Command {
    /// 登录并保存加密会话。
    Login {
        #[arg(long)]
        phone: String,
    },

    /// 账号状态。
    Account {
        #[command(subcommand)]
        command: AccountCommand,
    },

    /// 本机 / 服务自检。
    Doctor {
        #[arg(long)]
        probe: bool,
    },

    /// 课程、资料与资产物化。
    Course {
        #[command(subcommand)]
        command: CourseCommand,
    },

    /// 作业列表、详情、结果、题目、文件与提交。
    Homework {
        #[command(subcommand)]
        command: HomeworkCommand,
    },

    /// 学习 run 与 quiz 认领/作答。
    Study {
        #[command(subcommand)]
        command: StudyCommand,
    },

    /// run 状态与续跑。
    Run {
        #[command(subcommand)]
        command: RunCommand,
    },

    /// 事件长轮询。
    Events {
        #[command(subcommand)]
        command: EventsCommand,
    },

    /// challenge 待解列表与答案提交。
    Captcha {
        #[command(subcommand)]
        command: CaptchaCommand,
    },

    /// 签到列表、服务端允许的签到与 profile 位置。
    Checkin {
        #[command(subcommand)]
        command: CheckinCommand,
    },

    /// 输出命令清单。
    Manifest,

    /// 输出指定命令的输入/输出 JSON Schema。
    Schema { id: String },

    /// 临时目录清理。
    Temp {
        #[command(subcommand)]
        command: TempCommand,
    },

    /// 启动本机 HTTP 服务。
    Serve {
        #[arg(long, value_enum, default_value_t = MetricsMode::On)]
        metrics: MetricsMode,
    },

    /// 本机 API key 管理。
    Key {
        #[command(subcommand)]
        command: KeyCommand,
    },

    /// 通知测试。
    Notify {
        #[command(subcommand)]
        command: NotifyCommand,
    },

    /// 本机 Agent runner。
    Agent {
        #[command(subcommand)]
        command: AgentCommand,
    },

    /// 启动 MCP stdio 服务端（JSON-RPC 2.0）。
    Mcp,

    /// 隐藏 worker 入口（不进 manifest / help）。
    #[command(name = "__worker", hide = true)]
    Worker { run_id: String },
}

#[derive(Debug, Clone, Subcommand)]
pub enum AccountCommand {
    Status {
        #[arg(long)]
        probe: bool,
    },
}

#[derive(Debug, Clone, Subcommand)]
pub enum CourseCommand {
    List {
        #[arg(long, value_enum, default_value_t = ListViewArg::Brief)]
        view: ListViewArg,
        #[arg(long)]
        cursor: Option<String>,
        #[arg(long)]
        limit: Option<u32>,
    },
    Show {
        course: String,
        #[arg(long)]
        clazzid: Option<String>,
    },
    Materials {
        course: String,
        #[arg(long)]
        clazzid: Option<String>,
        #[arg(long, value_enum, default_value_t = ListViewArg::Brief)]
        view: ListViewArg,
        #[arg(long)]
        cursor: Option<String>,
        #[arg(long)]
        limit: Option<u32>,
    },
    Download {
        course: String,
        #[arg(long)]
        clazzid: Option<String>,
        #[arg(long)]
        material: Option<i64>,
        #[arg(long = "material-id", hide = true)]
        material_id: Option<i64>,
        #[arg(long)]
        detach: bool,
    },
}

#[derive(Debug, Clone, Subcommand)]
pub enum HomeworkCommand {
    List {
        course: String,
        #[arg(long)]
        clazzid: Option<String>,
        #[arg(long = "include-finished")]
        include_finished: bool,
        #[arg(long, value_enum, default_value_t = ListViewArg::Brief)]
        view: ListViewArg,
        #[arg(long)]
        cursor: Option<String>,
        #[arg(long)]
        limit: Option<u32>,
    },
    Show {
        course: String,
        n: u32,
        #[arg(long)]
        clazzid: Option<String>,
    },
    Result {
        course: String,
        n: u32,
        #[arg(long)]
        clazzid: Option<String>,
    },
    Questions {
        course: String,
        n: u32,
        #[arg(long)]
        clazzid: Option<String>,
    },
    Files {
        course: String,
        n: u32,
        #[arg(long)]
        clazzid: Option<String>,
        #[arg(long)]
        detach: bool,
    },
    Submit {
        course: String,
        n: u32,
        #[arg(long)]
        input: String,
        #[arg(long)]
        dry_run: bool,
        #[arg(long)]
        yes: bool,
    },
}

#[derive(Debug, Clone, Subcommand)]
pub enum StudyCommand {
    Start {
        course: Option<String>,
        #[arg(long = "course-id", alias = "courseid")]
        course_id: Option<String>,
        #[arg(long, alias = "class-id")]
        clazzid: Option<String>,
        #[arg(long)]
        input: Option<String>,
        #[arg(long)]
        detach: bool,
    },
    Pending,
    Claim {
        #[arg(long)]
        run: Option<String>,
        #[arg(long)]
        lease: Option<u32>,
        #[arg(long)]
        release: Option<String>,
    },
    Answer {
        run: String,
        #[arg(long)]
        input: String,
        #[arg(long = "claim-token")]
        claim_token: Option<String>,
    },
    Files {
        run: String,
    },
    Pause {
        run: Option<String>,
        #[arg(long)]
        reason: Option<String>,
    },
}

#[derive(Debug, Clone, Subcommand)]
pub enum RunCommand {
    Status {
        run: Option<String>,
        #[arg(long)]
        limit: Option<u32>,
        #[arg(long)]
        cursor: Option<String>,
    },
    Resume {
        run: String,
    },
}

#[derive(Debug, Clone, Subcommand)]
pub enum EventsCommand {
    Wait {
        #[arg(long)]
        after: Option<i64>,
        #[arg(long)]
        run: Option<String>,
        #[arg(long)]
        timeout: Option<u32>,
    },
}

#[derive(Debug, Clone, Subcommand)]
pub enum CaptchaCommand {
    Pending {
        #[arg(long)]
        run: Option<String>,
    },
    Answer {
        id: String,
        #[arg(long)]
        input: String,
    },
}

#[derive(Debug, Clone, Subcommand)]
pub enum CheckinCommand {
    List {
        course_id: String,
        class_id: String,
    },
    Answer {
        course_id: String,
        class_id: String,
        active_id: String,
    },
    Location {
        #[arg(long)]
        latitude: Option<f64>,
        #[arg(long)]
        longitude: Option<f64>,
        #[arg(long)]
        address: Option<String>,
    },
}

#[derive(Debug, Clone, Subcommand)]
pub enum TempCommand {
    Clean {
        #[arg(long = "older-than")]
        older_than: Option<String>,
        #[arg(long)]
        dry_run: bool,
    },
}

#[derive(Debug, Clone, Subcommand)]
pub enum KeyCommand {
    Create {
        #[arg(long)]
        label: String,
        #[arg(long)]
        scope: String,
    },
    List,
    Revoke {
        id: String,
    },
}

#[derive(Debug, Clone, Subcommand)]
pub enum NotifyCommand {
    Test { channel: Option<String> },
}

#[derive(Debug, Clone, Subcommand)]
pub enum AgentCommand {
    Run {
        #[arg(long, value_enum)]
        driver: Option<AgentDriverArg>,
        #[arg(long)]
        once: bool,
        #[arg(long = "driver-path")]
        driver_path: Option<PathBuf>,
        #[arg(long = "driver-arg")]
        driver_args: Vec<String>,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum ListViewArg {
    Brief,
    Full,
}

impl ListViewArg {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Brief => "brief",
            Self::Full => "full",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum AgentDriverArg {
    Pi,
    Codex,
    Command,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum MetricsMode {
    On,
    Off,
}

/// 解析并执行一次 CLI 调用。
pub async fn run(cli: &Cli) -> Result<(), CliError> {
    execute::run(cli).await
}
