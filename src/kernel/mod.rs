//! v2 内核基础：配置、错误、命令注册 / 分发、CAS 与 TempRoot，以及八表存储
//! （设计 `docs/design/ai-core-architecture-proposal.md` §4.2、§5.5–§5.8、§6）。
//!
//! `store` 只管库里的行与原子条件更新；`temp` 只管固定临时根下的目录与清理，不做策略判断；
//! `config` 是 profile 无关的运行配置；`error` 是稳定错误码与退出码 / HTTP 状态映射；
//! `command` / `registry` / `dispatcher` 是唯一命令清单与调用入口；`cas` 是内容寻址资产存储。

pub mod cas;
pub mod challenge;
pub mod command;
pub mod config;
pub mod dispatcher;
pub mod error;
pub mod events;
pub mod gate;
pub mod logging;
pub mod metrics;
pub mod notify;
pub(crate) mod read_challenge;
pub mod registry;
pub mod runs;
pub mod secrets;
pub mod services;
pub mod solver;
pub mod store;
pub mod temp;
pub mod waiter;

use std::time::{SystemTime, UNIX_EPOCH};

/// 内核统一时间口径：Unix 整秒。时间由调用方传入（`now`），测试注入固定值。
pub fn unix_now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_secs() as i64)
        .unwrap_or(0)
}

/// 注入的时间源；生产用 [`SystemClock`]，测试用 [`FixedClock`]。`Context` 显式持有。
pub trait Clock: Send + Sync {
    fn now_unix(&self) -> i64;
}

/// 系统时钟。
#[derive(Debug, Clone, Copy, Default)]
pub struct SystemClock;

impl Clock for SystemClock {
    fn now_unix(&self) -> i64 {
        unix_now()
    }
}

/// 固定时钟：测试注入确定的时间。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FixedClock(i64);

impl FixedClock {
    pub const fn new(unix_secs: i64) -> Self {
        Self(unix_secs)
    }
}

impl Clock for FixedClock {
    fn now_unix(&self) -> i64 {
        self.0
    }
}

/// 指定字节数的随机小写 hex：用于 id 与 attempt 目录名，不由任何 token 派生。
pub(crate) fn random_hex(bytes: usize) -> String {
    use rand::RngCore as _;
    use std::fmt::Write as _;

    let mut buf = vec![0u8; bytes];
    rand::rng().fill_bytes(&mut buf);
    let mut hex = String::with_capacity(bytes * 2);
    for byte in buf {
        let _ = write!(hex, "{byte:02x}");
    }
    hex
}
