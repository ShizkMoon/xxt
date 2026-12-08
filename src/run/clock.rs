//! 墙钟：`rate_state` 的游标与退避是 Unix 毫秒，跨进程共享，所以只能用 epoch 时间基。
//!
//! engine 的 `SystemClock` 是进程启动后的相对时刻（`crates/xxt-engine/src/pool.rs:35-63`），
//! 拿它写 `rate_state` 会和上一个进程写下的 epoch 游标差半个世纪：`next_at` 领先
//! `now` 约 56 年，`acquire` 就一直睡在「到点」上。单进程计时用相对时钟没问题，
//! 跨进程状态必须用这里这一个。

use std::time::{Duration, SystemTime, UNIX_EPOCH};

use xxt_engine::pool::Clock;

/// Unix 墙钟。`now()` 是 1970-01-01 起的毫秒数，与 `rate_state` 的三列同一时间基。
#[derive(Debug, Default)]
pub struct UnixClock;

impl UnixClock {
    pub fn new() -> Self {
        Self
    }
}

impl Clock for UnixClock {
    fn now(&self) -> Duration {
        // 系统时钟被拨到 epoch 之前时按 0 算：闸门只是把游标往前推，不解释这个值。
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or(Duration::ZERO)
    }

    fn sleep_until(&self, deadline: Duration) {
        let now = self.now();
        if deadline > now {
            std::thread::sleep(deadline - now);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn now_is_unix_epoch_milliseconds() {
        let now_ms = UnixClock::new().now().as_millis() as i64;
        // 2020-09-13 到 2100 年之间：够宽，只挡住相对时钟（进程启动毫秒数在十万量级）。
        assert!(
            (1_600_000_000_000..4_102_444_800_000).contains(&now_ms),
            "UnixClock::now() = {now_ms}，不是 Unix 毫秒"
        );
    }

    #[test]
    fn sleeping_until_a_past_deadline_returns_at_once() {
        let clock = UnixClock::new();
        let started = std::time::Instant::now();
        clock.sleep_until(Duration::from_millis(1_000));
        assert!(
            started.elapsed() < Duration::from_secs(1),
            "过期的 deadline 不该睡"
        );
    }
}
