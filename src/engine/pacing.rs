//! D9 的 pacing 常量表：上报间隔、倍速、限速。
//!
//! 并发默认 2 与上限 4 也属于这张表，但它们的唯一真源在 `pool` 的
//! `DEFAULT_CONCURRENCY` / `MAX_CONCURRENCY`（池的构造参数直接来自那里），
//! 这里不复制一份，免得两处数值漂移。
//!
//! 诚实声明（D9，沿用草案 §7）：生态没有公开的封号率或检测命中率数据，
//! 以下数值是保守起点，不是统计结论。观察期结束后按实测修订，修订要改这里的字面量。
//!
//! 每跳重掷的实现不在这里：`pool::hop_wait` 把 `[0,1]` 采样映射到
//! `uniform(SECONDS_MIN, SECONDS_MAX)`，随机源留在调用方（根 package 已依赖 rand），
//! 于是引擎测试不需要随机数也能确定性跑完。

use std::time::Duration;

/// 相邻两跳的等待区间下限（秒）。出处：Samueli924/chaoxing `config_template.ini`
/// 的间隔口径，与本仓库旧写侧 `session.py` 的 `STUMIDDLE_MIN_INTERVAL` 同量级。
pub const SECONDS_MIN: u64 = 30;

/// 相邻两跳的等待区间上限（秒）。区间内每跳重掷一次，不缓存。
pub const SECONDS_MAX: u64 = 90;

/// 倍速默认值（D9）。1.0 = 原速播放。
pub const SPEED: f64 = 1.0;

/// 倍速上限（D9）。超过 2.0 的取值会被服务端与风控同时盯上，没有实测收益。
pub const SPEED_MAX: f64 = 2.0;

/// 视频上报的请求速率上限（次/秒，D9）。
pub const MEDIA_LOG_PER_SEC: u8 = 2;

/// 课程级最小间隔（秒，D9）：同一门课的连续任务点之间至少隔这么久。
pub const COURSE_MIN_INTERVAL_SECS: u64 = 4;

/// 历史查询的重试间隔（D9：1.5s × 5）。
pub const HISTORY_RETRY_DELAY: Duration = Duration::from_millis(1500);

/// 历史查询的重试次数（D9：1.5s × 5）。
pub const HISTORY_RETRY_TIMES: u8 = 5;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn interval_table_matches_d9() {
        assert_eq!((SECONDS_MIN, SECONDS_MAX), (30, 90));
        const { assert!(SECONDS_MIN < SECONDS_MAX, "区间不能是空的") };
    }

    #[test]
    fn speed_and_rate_limits_match_d9() {
        assert_eq!(SPEED, 1.0);
        assert_eq!(SPEED_MAX, 2.0);
        const { assert!(SPEED <= SPEED_MAX) };
        assert_eq!(MEDIA_LOG_PER_SEC, 2);
        assert_eq!(COURSE_MIN_INTERVAL_SECS, 4);
    }

    #[test]
    fn history_retry_matches_d9() {
        assert_eq!(HISTORY_RETRY_TIMES, 5);
        assert_eq!(HISTORY_RETRY_DELAY.as_millis(), 1500);
    }
}
