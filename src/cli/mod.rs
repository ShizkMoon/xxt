//! v2 CLI：只输出 JSON（或 NDJSON），稳定退出码；命令树按设计 §6。

macro_rules! ojson {
    ($($tt:tt)*) => { serde_json::json!({ $($tt)* }) };
}
macro_rules! fail {
    ($e:expr $(,)?) => {
        return Err($e)
    };
}
mod admin;
mod agent_run;
mod cookie_import;
mod execute;
mod input;
pub(crate) mod local;
pub mod output;
pub(crate) mod remote;
use crate::kernel::error::KernelError;
use clap::{Parser, Subcommand, ValueEnum};
use std::path::PathBuf;
pub enum CliError {
    Kernel(KernelError),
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
    #[arg(long, global = true)]
    pub profile: Option<String>,
    #[arg(long = "data-dir", global = true)]
    pub data_dir: Option<PathBuf>,
    #[arg(long, global = true)]
    pub config: Option<PathBuf>,
    #[arg(long, global = true)]
    pub server: Option<String>,
    #[arg(long = "key-file", global = true)]
    pub key_file: Option<PathBuf>,
    #[arg(long = "allow-insecure", global = true)]
    pub allow_insecure: bool,
    #[arg(long, global = true, hide = true)]
    pub json: bool,
    #[command(subcommand)]
    pub command: Command,
}
#[derive(Debug, Clone, Subcommand)]
pub enum Command {
    Login {
        #[arg(long, required_unless_present = "cookie_file")]
        phone: Option<String>,
        #[arg(long = "cookie-file", value_name = "PATH")]
        cookie_file: Option<PathBuf>,
        #[arg(long)]
        replace: bool,
    },
    Account {
        #[command(subcommand)]
        command: AccountCommand,
    },
    Doctor {
        #[arg(long)]
        probe: bool,
    },
    Course {
        #[command(subcommand)]
        command: CourseCommand,
    },
    Homework {
        #[command(subcommand)]
        command: HomeworkCommand,
    },
    Study {
        #[command(subcommand)]
        command: StudyCommand,
    },
    Run {
        #[command(subcommand)]
        command: RunCommand,
    },
    Events {
        #[command(subcommand)]
        command: EventsCommand,
    },
    Captcha {
        #[command(subcommand)]
        command: CaptchaCommand,
    },
    Checkin {
        #[command(subcommand)]
        command: CheckinCommand,
    },
    Manifest,
    Schema {
        id: String,
    },
    Temp {
        #[command(subcommand)]
        command: TempCommand,
    },
    Serve {
        #[arg(long, value_enum, default_value_t = MetricsMode::On)]
        metrics: MetricsMode,
    },
    Key {
        #[command(subcommand)]
        command: KeyCommand,
    },
    Notify {
        #[command(subcommand)]
        command: NotifyCommand,
    },
    Agent {
        #[command(subcommand)]
        command: AgentCommand,
    },
    Mcp,
    #[command(name = "__worker", hide = true)]
    Worker {
        run_id: String,
    },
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
        clazzid: Option<String>,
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
pub async fn run(cli: &Cli) -> Result<(), CliError> {
    execute::run(cli).await
}
