//! orphan 检测（roadmap M4 交付物 8）：启动与 `brush resume` 前，把「库里 running 但没有
//! 活进程持有」的行置回 queued。
//!
//! 删掉它的损失：kill -9 或 daemon 崩溃留下 running 行，这些行永远没人认领，整个账号卡死
//! （roadmap M4 风险表）。
//!
//! 判定与写回分两步：`find_orphans` 是纯函数，拿扫描结果与「本进程持有」的集合算差集；
//! `recover_orphans` 经 `CheckpointStore` 端口扫描并写回。进程活性不由引擎猜：调用方把
//! 自己正在跑的 job 交进来，其余 running 行一律视为孤儿。

use crate::engine::error::EngineError;
use crate::engine::job::{JobRecord, JobState};
use crate::engine::port::CheckpointStore;

/// 扫描结果里不属于 `owned` 的 running 行，按扫描顺序返回 job id。
pub fn find_orphans(running: &[JobRecord], owned: &[i64]) -> Vec<i64> {
    running
        .iter()
        .filter(|job| job.state == JobState::Running && !owned.contains(&job.id))
        .map(|job| job.id)
        .collect()
}

/// 扫一个账号的 running 行，把孤儿置回 queued，返回处理的行数。
///
/// `owned` 是本进程此刻持有一跳的 job；`brush start` 传自己的池，`brush resume` 传空表。
///
/// 只改 `state`，不碰 `attempts`：复位是「这一跳没发生过」的修复，不是失败，连续复位多少次
/// `attempts` 都保持原值。加 attempts 的路径只有 `CheckpointStore::fail`（running → failed），
/// 达 5 进 dead 的判据因此不会因为进程崩了又起而提前触发。
pub fn recover_orphans(
    store: &dyn CheckpointStore,
    profile_id: i64,
    owned: &[i64],
) -> Result<usize, EngineError> {
    let rows = store.running(profile_id)?;
    let orphans = find_orphans(&rows, owned);
    if orphans.is_empty() {
        return Ok(0);
    }
    store.reset_orphans(&orphans)
}
