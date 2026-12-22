//! `temp.clean [--older-than 7d] [--dry-run]`（设计 §5.5、§6 行 26、§11 行 4）。
//!
//! 只清固定 TempRoot（`std::env::temp_dir()/xxt`）；保护集按设计从库里现算：
//! - 未消费且未过期（`pending` / `solving` 且 `expires_at > now`）challenge 引用的 blob；
//! - 非终态（`running` / `waiting`）run checkpoint 引用的 blob；
//! - 活跃（`intent` / `unknown`）`write_intents` 引用的 blob；
//! - 有效 `study claim`（`claim:` 租约且 `lease_until > now`）的 agent 工作区。
//!
//! `assets/` 与 `staging/` 按 `--older-than`（缺省 7 天）；`agent/` 残留工作区固定 24 h TTL，
//! 不受 `--older-than` 影响。blob 引用从 challenge payload / checkpoint / write_intents 里
//! 保守提取：能解析 JSON 时收集所有 64 位小写 hex（含 `blob:<sha>`）；畸形 JSON 时把该 scope
//! 整体保护，绝不因解析失败而误删。真正删除前重建一次保护集，避免检查后新出现的引用被删。
//!
//! 输出 `xxt.result/v1`，`data` 为 [`TempCleanData`]（`files` / `bytes` / `would_delete`）。

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;

use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::Value;
use xxt_core::contract::v2::manifest::{Effect, Scope};
use xxt_core::contract::v2::{ChallengePayload, CommandResult, ResultVersion, TempCleanData};

use crate::kernel::command::{BoxFuture, Command, CommandMeta, TypedCommand};
use crate::kernel::dispatcher::Context;
use crate::kernel::error::{ErrorCode, KernelError};
use crate::kernel::registry::Registry;
use crate::kernel::store::WaitingReason;
use crate::kernel::temp::{TempError, TempRoot, LOGIN_SCOPE};
use crate::packs::study::state::has_valid_claim;

/// `--older-than` 缺省 7 天（秒）。
pub const DEFAULT_OLDER_THAN_SECS: i64 = 7 * 24 * 60 * 60;

/// `xxt temp clean [--older-than <Nh|Nd|Nw>] [--dry-run]` 的参数。
#[derive(Debug, Clone, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct TempCleanArgs {
    #[serde(default)]
    pub older_than: Option<String>,
    #[serde(default)]
    pub dry_run: bool,
}

pub fn command() -> Box<dyn Command> {
    Box::new(TypedCommand::new(
        CommandMeta {
            id: "temp.clean",
            cli: &["temp", "clean"],
            summary: "按保护集清理 TempRoot 过期物，返回 xxt.result/v1 计数摘要",
            scope: Scope::Act,
            requires_profile: false,
            effect: Effect::Write,
            idempotent: true,
            durable: false,
            pauses: &[],
        },
        clean_handler,
    ))
}

fn clean_handler<'a>(
    ctx: &'a mut Context,
    _registry: &'a Registry,
    args: TempCleanArgs,
) -> BoxFuture<'a, Result<CommandResult, KernelError>> {
    Box::pin(async move { temp_clean(ctx, args) })
}

/// `temp.clean` 的实现：返回 `xxt.result/v1`，`data = { files, bytes, would_delete }`。
pub fn temp_clean(ctx: &mut Context, args: TempCleanArgs) -> Result<CommandResult, KernelError> {
    let older_than_secs = parse_older_than(args.older_than.as_deref())?;
    let now = ctx.now();
    let temp = ctx.temp.clone();
    // 带 profile 的调用（HTTP 等）只清理该 profile 自己的 scope：其他 profile 与 `_login`
    // 的 assets / staging / agent 目录整体加入保护集，行为与保护集规则保持不变。
    let profile_scope = ctx.profile_id();
    let report = if args.dry_run {
        run_clean(&temp, ctx, now, older_than_secs, true, profile_scope)?
    } else {
        // 先按当前保护集预扫一遍，再重建保护集后真正删除：缩小检查与删除之间的 TOCTOU 窗口。
        let _preview = run_clean(&temp, ctx, now, older_than_secs, true, profile_scope)?;
        run_clean(&temp, ctx, now, older_than_secs, false, profile_scope)?
    };
    let data = TempCleanData {
        files: report.files,
        bytes: report.bytes,
        would_delete: args.dry_run,
    };
    let data = serde_json::to_value(data)
        .map_err(|err| KernelError::internal(format!("temp.clean 计数序列化失败：{err}")))?;
    Ok(CommandResult {
        schema_version: ResultVersion,
        ok: true,
        command: "temp.clean".to_string(),
        profile: None,
        session: None,
        data: Some(data),
    })
}

/// 解析 `--older-than`：`Nh` / `Nd` / `Nw`，缺省 7d；非法返回 `InvalidArgs`。
pub fn parse_older_than(raw: Option<&str>) -> Result<i64, KernelError> {
    let Some(raw) = raw else {
        return Ok(DEFAULT_OLDER_THAN_SECS);
    };
    let text = raw.trim();
    if text.is_empty() || !text.is_ascii() {
        return Err(KernelError::invalid_args(
            "older_than 形如 12h / 7d / 2w，只支持 h、d、w",
        ));
    }
    let (digits, unit) = text.split_at(text.len().saturating_sub(1));
    let count: i64 = digits
        .parse()
        .map_err(|_| KernelError::invalid_args("older_than 的数值部分必须是正整数"))?;
    if count <= 0 {
        return Err(KernelError::invalid_args("older_than 必须大于 0"));
    }
    let unit_secs = match unit {
        "h" => 60 * 60,
        "d" => 24 * 60 * 60,
        "w" => 7 * 24 * 60 * 60,
        _ => return Err(KernelError::invalid_args("older_than 的单位只支持 h、d、w")),
    };
    count
        .checked_mul(unit_secs)
        .ok_or_else(|| KernelError::invalid_args("older_than 超出范围"))
}

#[derive(Debug, Clone, Copy, Default)]
struct CleanCounts {
    files: u64,
    bytes: u64,
}

/// 从库里现算保护集并调用 TempRoot 的清理；`dry_run` 只统计不动盘。
fn run_clean(
    temp: &TempRoot,
    ctx: &mut Context,
    now: i64,
    older_than_secs: i64,
    dry_run: bool,
    profile_scope: Option<i64>,
) -> Result<CleanCounts, KernelError> {
    let protection = collect_protection(ctx, now)?;
    let protect = build_protect_paths(temp, &protection, profile_scope);
    let mut report = temp
        .clean(now, older_than_secs, &protect, dry_run)
        .map_err(map_temp_error)?;
    let agent = temp
        .clean_agent(now, &protect, dry_run)
        .map_err(map_temp_error)?;
    report.removed.extend(agent.removed);
    report.bytes = report.bytes.saturating_add(agent.bytes);
    Ok(CleanCounts {
        files: report.removed.len() as u64,
        bytes: report.bytes,
    })
}

/// 一次保护集快照：按 asset scope（`_login` 或 profile id 字符串）收集 blob sha，及 agent 工作区。
#[derive(Debug, Default)]
struct Protection {
    /// scope → 受保护 blob 的 sha256（小写 hex）。
    shas: BTreeMap<String, BTreeSet<String>>,
    /// 引用无法解析的 scope：保守保护整棵 `assets/<scope>/`。
    whole_scopes: BTreeSet<String>,
    /// 有效 study claim 的 agent run 目录（`agent/<profile>/<run>`）。
    workspaces: BTreeSet<PathBuf>,
}

fn collect_protection(ctx: &mut Context, now: i64) -> Result<Protection, KernelError> {
    let mut protection = Protection::default();

    // 1. 未消费且未过期的 challenge 引用的 blob。
    for captcha in ctx.store.open_captchas(now).map_err(KernelError::from)? {
        let scope = scope_key(captcha.profile_id);
        match serde_json::from_str::<ChallengePayload>(&captcha.payload) {
            Ok(payload) => {
                let mut shas = BTreeSet::new();
                for asset in &payload.assets {
                    if is_sha256_hex(&asset.sha256) {
                        shas.insert(asset.sha256.clone());
                    }
                }
                if let Some(context) = &payload.context {
                    collect_sha_strings(context, &mut shas);
                }
                protection.shas.entry(scope).or_default().extend(shas);
            }
            Err(_) => {
                protection.whole_scopes.insert(scope);
            }
        }
    }

    // 2. 非终态 run 的 checkpoint 引用的 blob；有效 study claim 的 agent 工作区。
    for run in ctx.store.active_runs_all().map_err(KernelError::from)? {
        let scope = scope_key(Some(run.profile_id));
        match serde_json::from_str::<Value>(&run.checkpoint) {
            Ok(value) => {
                let mut shas = BTreeSet::new();
                collect_sha_strings(&value, &mut shas);
                protection.shas.entry(scope).or_default().extend(shas);
            }
            Err(_) => {
                protection.whole_scopes.insert(scope);
            }
        }
        if run.waiting_reason == Some(WaitingReason::Answer) && has_valid_claim(&run, now) {
            if let Some(dir) = agent_run_dir(&ctx.temp, run.profile_id, &run.id) {
                protection.workspaces.insert(dir);
            }
        }
    }

    // 3. 活跃 write_intents 引用的 blob。
    for intent in ctx
        .store
        .active_write_intents()
        .map_err(KernelError::from)?
    {
        let scope = scope_key(Some(intent.profile_id));
        let shas = protection.shas.entry(scope).or_default();
        for text in [
            Some(intent.business_key.as_str()),
            Some(intent.step_key.as_str()),
            Some(intent.request_digest.as_str()),
            intent.response_ref.as_deref(),
        ]
        .into_iter()
        .flatten()
        {
            collect_sha_text(text, shas);
        }
    }

    Ok(protection)
}

/// 把保护集展开成 TempRoot 内的真实路径：受保护 blob（按已存在的 `<sha>.<ext>` 文件）与工作区。
fn build_protect_paths(
    temp: &TempRoot,
    protection: &Protection,
    profile_scope: Option<i64>,
) -> Vec<PathBuf> {
    let root = temp.root();
    let assets_root = root.join("assets");
    let mut paths: Vec<PathBuf> =
        Vec::with_capacity(protection.workspaces.len() + protection.whole_scopes.len());
    paths.extend(protection.workspaces.iter().cloned());

    if let Some(profile_id) = profile_scope {
        let own = profile_id.to_string();
        // profile 作用域清理：把其他 profile / `_login` 的整个目录子树加入保护集。
        for area in ["assets", "staging", "agent"] {
            let top = root.join(area);
            let Ok(entries) = std::fs::read_dir(&top) else {
                continue;
            };
            for entry in entries.flatten() {
                let name = entry.file_name();
                if name.to_str() != Some(own.as_str()) {
                    let path = entry.path();
                    if path.starts_with(root) {
                        paths.push(path);
                    }
                }
            }
        }
    }

    for scope in &protection.whole_scopes {
        if is_scope_key(scope) {
            paths.push(assets_root.join(scope));
        }
    }

    if let Ok(entries) = std::fs::read_dir(&assets_root) {
        for entry in entries.flatten() {
            let scope_path = entry.path();
            let Some(scope_name) = scope_path.file_name().and_then(|name| name.to_str()) else {
                continue;
            };
            let Some(shas) = protection.shas.get(scope_name) else {
                continue;
            };
            let Ok(files) = std::fs::read_dir(&scope_path) else {
                continue;
            };
            for file in files.flatten() {
                let path = file.path();
                let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
                    continue;
                };
                let stem = name.split('.').next().unwrap_or_default();
                if shas.contains(stem) {
                    paths.push(path);
                }
            }
        }
    }

    // 只允许 TempRoot 内的路径进入保护集（防路径穿透）。
    paths.retain(|path| path.starts_with(root));
    paths
}

fn scope_key(profile_id: Option<i64>) -> String {
    match profile_id {
        Some(id) => id.to_string(),
        None => LOGIN_SCOPE.to_string(),
    }
}

fn is_scope_key(raw: &str) -> bool {
    raw == LOGIN_SCOPE
        || (!raw.is_empty() && raw.len() <= 20 && raw.bytes().all(|byte| byte.is_ascii_digit()))
}

fn is_safe_component(raw: &str) -> bool {
    !raw.is_empty()
        && raw.len() <= 128
        && raw != "."
        && raw != ".."
        && raw
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.'))
}

fn is_sha256_hex(raw: &str) -> bool {
    raw.len() == 64
        && raw
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

fn agent_run_dir(temp: &TempRoot, profile_id: i64, run_id: &str) -> Option<PathBuf> {
    if profile_id <= 0 || !is_safe_component(run_id) {
        return None;
    }
    let path = temp
        .root()
        .join("agent")
        .join(profile_id.to_string())
        .join(run_id);
    path.starts_with(temp.root()).then_some(path)
}

/// 递归收集 JSON 字符串值里的 64 位小写 hex（裸 sha 或 `blob:<sha>`）；保守多保护。
fn collect_sha_strings(value: &Value, out: &mut BTreeSet<String>) {
    match value {
        Value::String(text) => collect_sha_text(text, out),
        Value::Array(items) => {
            for item in items {
                collect_sha_strings(item, out);
            }
        }
        Value::Object(map) => {
            for child in map.values() {
                collect_sha_strings(child, out);
            }
        }
        _ => {}
    }
}

fn collect_sha_text(text: &str, out: &mut BTreeSet<String>) {
    if is_sha256_hex(text) {
        out.insert(text.to_string());
        return;
    }
    if let Some(rest) = text.strip_prefix("blob:") {
        if is_sha256_hex(rest) {
            out.insert(rest.to_string());
        }
    }
}

fn map_temp_error(err: TempError) -> KernelError {
    match err {
        TempError::InvalidArgument(message) => KernelError::invalid_args(message),
        TempError::UnsafeComponent(message) => KernelError::new(
            ErrorCode::ValidationFailed,
            format!("不安全的路径组件：{message}"),
        ),
        TempError::Io { source, .. } => {
            KernelError::internal(format!("清理临时目录失败（io:{}）", source.kind()))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn map_temp_error_redacts_io_path() {
        let secret = "C:\\secret\\temp\\xxt\\assets\\7";
        let err = TempError::Io {
            path: secret.to_string(),
            source: std::io::Error::new(std::io::ErrorKind::PermissionDenied, "denied"),
        };
        let mapped = map_temp_error(err);
        assert_eq!(mapped.code(), ErrorCode::Internal);
        assert!(
            mapped
                .message()
                .contains("清理临时目录失败（io:permission denied）"),
            "{}",
            mapped.message()
        );
        assert!(!mapped.message().contains(secret));
    }
}
