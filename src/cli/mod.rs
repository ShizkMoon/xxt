//! 命令面（D12 的账号组里 M0 的五条）：login、whoami、courses、doctor、status。
//!
//! 这里只做三件事：解析参数、选输出格式、把 `anyhow::Error` 交给 `exit` 换成退出码。
//! 流程在 `app`，错误分类在 `exit`，退出码映射只在 `main` 用一次。

pub mod account;
pub mod exit;
pub mod read;

use std::path::Path;
#[cfg(debug_assertions)]
use std::path::PathBuf;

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
}
