//! `rate_state` 的读写（D48）：节奏游标、端点级退避、strikes。
//!
//! 这一层只做「库里的数」，不做决策：要不要等、等多久由 `run::gate` 判，这里负责
//! 让判定与写入落在同一个 `BEGIN IMMEDIATE` 事务里，于是两个进程不会同时认为
//! 「可以发」。
//!
//! 时间列一律 Unix 毫秒：`Page` 的间隔与 540ms 下界都在秒以下。

use crate::proto::class::RateClass;
use anyhow::{Context, Result};
use rusqlite::{OptionalExtension, Transaction, TransactionBehavior};

use super::Store;

/// 退避起点：第一次命中后 60 秒再探（§12.3 第五步）。
pub const PROBE_AFTER_BASE_SECS: i64 = 60;

/// 退避上限（秒）。连续命中翻倍到顶就停在这里。
pub const PROBE_AFTER_MAX_SECS: i64 = 1800;

/// strikes 的保鲜期：24 小时没有新增命中就归零。
pub const STRIKE_TTL_MS: i64 = 24 * 60 * 60 * 1000;

/// `reserve` 的判定。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Reserve {
    /// 可以发。游标已推到 `next_at`，下一次同类请求最早在那一刻。
    Granted { next_at: i64 },
    /// 前一条同类请求还没到点，等到 `until` 再问一次。
    Wait { until: i64 },
    /// 端点退避未到期，请求不发，交给人或等 `until` 过去。
    Backoff { until: i64 },
}

/// 一行 `rate_state`。字段名与列名一一对应，读出来只给 `account status` 与测试看。
/// `class` 是 `RateClass::as_str` 的线上写法（Auth/Page/…），这里是字符串而不是枚举：
/// 这一层不该在读到未知类别时失败，未知值原样交给调用方，认不认由它决定。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RateState {
    pub scope: String,
    pub class: String,
    pub next_at: i64,
    pub backoff_until: Option<i64>,
    pub strikes: i64,
    pub last_hit: Option<i64>,
}

/// 一次命中的结果：写进库的三个值原样返回，调用方不必再读一遍。
///
/// `strikes` 与 `probe_after_secs` 是这一次命中算出来的；`backoff_until` 是库里
/// 最终生效的到期时刻，库里原有更晚的退避时它比 `now + probe_after_secs` 更远。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Hit {
    pub strikes: i64,
    pub probe_after_secs: i64,
    pub backoff_until: i64,
}

/// 读一行。没有行返回 None（新账号或新端点）。
pub fn load(store: &Store, profile_id: i64, scope: &str) -> Result<Option<RateState>> {
    store
        .conn
        .query_row(
            "SELECT scope, class, next_at, backoff_until, strikes, last_hit
               FROM rate_state WHERE profile_id = ?1 AND scope = ?2",
            rusqlite::params![profile_id, scope],
            |row| {
                Ok(RateState {
                    scope: row.get(0)?,
                    class: row.get(1)?,
                    next_at: row.get(2)?,
                    backoff_until: row.get(3)?,
                    strikes: row.get(4)?,
                    last_hit: row.get(5)?,
                })
            },
        )
        .optional()
        .with_context(|| format!("读取 rate_state({profile_id}, {scope}) 失败"))
}

/// 事务内读改写 `next_at`。
///
/// 游标只能在事务里从读到的旧值往前推：调用方先算好 `now + interval` 再进事务，
/// 两个进程会各自从同一个旧游标推出同一个新游标，等于没锁。
///
/// `burst_lag` 是空闲时允许提前的量（`(burst-1) × interval`）：游标已经落后 `now`
/// 时，最多把游标从 `now - burst_lag` 处接上，于是空闲后可以连发 burst 次再恢复节奏。
pub fn reserve(
    store: &Store,
    profile_id: i64,
    scope: &str,
    class: RateClass,
    now: i64,
    interval: i64,
    burst_lag: i64,
) -> Result<Reserve> {
    let tx = begin(store)?;
    let row = read_row(&tx, profile_id, scope)?;
    let (next_at, backoff_until, stored_strikes, last_hit) = match row {
        Some((next_at, backoff_until, strikes, last_hit)) => {
            (next_at, backoff_until, strikes, last_hit)
        }
        None => (0, None, 0, None),
    };
    let strikes = decayed(stored_strikes, last_hit, now);

    if let Some(until) = backoff_until {
        if until > now {
            // 退避期间只把衰减结果落回去，游标不动：到点后从原位置继续。
            if strikes != stored_strikes {
                tx.execute(
                    "UPDATE rate_state SET strikes = ?3 WHERE profile_id = ?1 AND scope = ?2",
                    rusqlite::params![profile_id, scope, strikes],
                )?;
            }
            tx.commit()?;
            return Ok(Reserve::Backoff { until });
        }
    }

    if next_at > now {
        if strikes != stored_strikes {
            tx.execute(
                "UPDATE rate_state SET strikes = ?3 WHERE profile_id = ?1 AND scope = ?2",
                rusqlite::params![profile_id, scope, strikes],
            )?;
        }
        tx.commit()?;
        return Ok(Reserve::Wait { until: next_at });
    }

    // 到点（或首次使用）：从前一个游标往前推一个间隔。过期的 backoff_until 一并清掉：
    // 这一发就是探测本身，探测失败再由 note_hit 记新退避。
    //
    // `next_at == 0` 是「没有历史」，不享受 burst 信用：新账号的第一发只把游标推到
    // `now + interval`，于是第 2 发就按间隔等。信用只给真的空闲过一段的端点。
    let base = if next_at == 0 {
        now
    } else {
        next_at.max(now - burst_lag)
    };
    let next_at = base + interval;
    tx.execute(
        "INSERT INTO rate_state (profile_id, scope, class, next_at, backoff_until, strikes, last_hit)
         VALUES (?1, ?2, ?3, ?4, NULL, ?5, ?6)
         ON CONFLICT(profile_id, scope) DO UPDATE SET
             class = excluded.class,
             next_at = excluded.next_at,
             backoff_until = NULL,
             strikes = excluded.strikes,
             last_hit = excluded.last_hit",
        rusqlite::params![
            profile_id,
            scope,
            class.as_str(),
            next_at,
            strikes,
            last_hit
        ],
    )?;
    tx.commit()?;
    Ok(Reserve::Granted { next_at })
}

/// 记一次命中：`strikes + 1`，退避按 `60 × 2^(strikes-1)` 翻倍，上限 1800 秒。
///
/// 24 小时没新增命中的话，先把 strikes 归零再算这一次，于是长期限流过的端点不会
/// 因为一周前的一次 9010 一上来就退避半小时。
///
/// 已有的 `backoff_until` 只会被推远，不会被缩短：命中一次算出 60 秒，而库里那一行
/// 还有半小时的人工退避时，提前放行等于把人工设定的冷却改短。返回值里的
/// `backoff_until` 是库里实际生效的那一个，可能大于 `probe_after_secs` 算出的值。
pub fn note_hit(
    store: &Store,
    profile_id: i64,
    scope: &str,
    class: RateClass,
    now: i64,
) -> Result<Hit> {
    let tx = begin(store)?;
    let row = read_row(&tx, profile_id, scope)?;
    let (stored_strikes, last_hit, stored_backoff) = match row {
        Some((_, backoff_until, strikes, last_hit)) => (strikes, last_hit, backoff_until),
        None => (0, None, None),
    };
    let strikes = decayed(stored_strikes, last_hit, now) + 1;
    let probe_after_secs = probe_after_secs(strikes);
    let computed = now + probe_after_secs * 1000;
    let backoff_until = match stored_backoff {
        Some(existing) if existing > computed => existing,
        _ => computed,
    };
    tx.execute(
        "INSERT INTO rate_state (profile_id, scope, class, next_at, backoff_until, strikes, last_hit)
         VALUES (?1, ?2, ?3, 0, ?4, ?5, ?6)
         ON CONFLICT(profile_id, scope) DO UPDATE SET
             class = excluded.class,
             backoff_until = excluded.backoff_until,
             strikes = excluded.strikes,
             last_hit = excluded.last_hit",
        rusqlite::params![profile_id, scope, class.as_str(), backoff_until, strikes, now],
    )?;
    tx.commit()?;
    Ok(Hit {
        strikes,
        probe_after_secs,
        backoff_until,
    })
}

/// 探测成功：清 strikes 与 `backoff_until`，游标不动。
pub fn clear(store: &Store, profile_id: i64, scope: &str) -> Result<()> {
    store
        .conn
        .execute(
            "UPDATE rate_state SET strikes = 0, backoff_until = NULL
              WHERE profile_id = ?1 AND scope = ?2",
            rusqlite::params![profile_id, scope],
        )
        .with_context(|| format!("清理 rate_state({profile_id}, {scope}) 失败"))?;
    Ok(())
}

/// 第 `strikes` 次连续命中后的探测间隔（秒）。60 → 120 → 240 → … → 1800 封顶。
pub fn probe_after_secs(strikes: i64) -> i64 {
    let doublings = (strikes - 1).clamp(0, 5);
    PROBE_AFTER_BASE_SECS
        .saturating_mul(1 << doublings)
        .min(PROBE_AFTER_MAX_SECS)
}

fn begin(store: &Store) -> Result<Transaction<'_>> {
    Transaction::new_unchecked(&store.conn, TransactionBehavior::Immediate)
        .context("开启 rate_state 写事务失败")
}

type Row = (i64, Option<i64>, i64, Option<i64>);

fn read_row(tx: &Transaction<'_>, profile_id: i64, scope: &str) -> Result<Option<Row>> {
    tx.query_row(
        "SELECT next_at, backoff_until, strikes, last_hit
           FROM rate_state WHERE profile_id = ?1 AND scope = ?2",
        rusqlite::params![profile_id, scope],
        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
    )
    .optional()
    .with_context(|| format!("事务内读取 rate_state({profile_id}, {scope}) 失败"))
}

/// 24 小时无新增命中则 strikes 归零。
fn decayed(strikes: i64, last_hit: Option<i64>, now: i64) -> i64 {
    match last_hit {
        Some(at) if strikes > 0 && now.saturating_sub(at) < STRIKE_TTL_MS => strikes,
        _ => 0,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn probe_after_doubles_then_stops_at_the_ceiling() {
        let table = [
            (1, 60),
            (2, 120),
            (3, 240),
            (4, 480),
            (5, 960),
            (6, 1920),
            (7, 3840),
        ];
        for (strikes, expected) in table {
            assert_eq!(
                probe_after_secs(strikes),
                expected.min(PROBE_AFTER_MAX_SECS),
                "第 {strikes} 次命中的探测间隔"
            );
        }
        assert_eq!(probe_after_secs(6), PROBE_AFTER_MAX_SECS);
    }

    #[test]
    fn strikes_decay_after_24_hours_without_a_hit() {
        let hit = 1_700_000_000_000;
        assert_eq!(decayed(3, Some(hit), hit + STRIKE_TTL_MS - 1), 3);
        assert_eq!(decayed(3, Some(hit), hit + STRIKE_TTL_MS), 0);
        assert_eq!(decayed(0, None, hit), 0);
    }
}
