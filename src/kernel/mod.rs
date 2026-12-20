//! v2 内核基础：新一代存储与 TempRoot（设计 `docs/design/ai-core-architecture-proposal.md` §5.5 / §5.7）。
//!
//! 这一层与旧 `store` / `app::temp` 并存、互不依赖，旧代码的迁移由主任务统一切换。
//! `store` 只管库里的行与原子条件更新；`temp` 只管固定临时根下的目录与清理，不做策略判断。

pub mod store;
pub mod temp;

use std::time::{SystemTime, UNIX_EPOCH};

/// 内核统一时间口径：Unix 整秒。时间由调用方传入（`now`），测试注入固定值。
pub fn unix_now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_secs() as i64)
        .unwrap_or(0)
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
