//! `xxt agent run`：本机 dispatcher 端口或远程 HTTP 端口驱动 AgentRunner。
//! stdout 只输出 `xxt.agent-pass/v1` NDJSON；诊断与错误只写 stderr。

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use serde_json::json;
use xxt_core::contract::v2::AccountStatus;

use crate::agent::{
    local_port, remote_port, AgentDriver, AgentError, AgentOptions, AgentPort, AgentRunner,
};
use crate::cli::input::{load_api_key, resolve_profile};
use crate::cli::remote::validate_server_url;
use crate::cli::{AgentCommand, AgentDriverArg, Cli, CliError};
use crate::kernel::dispatcher::Context;
use crate::kernel::error::{ErrorCode, KernelError};
use crate::kernel::store::Store;
use crate::kernel::temp::TempRoot;
use crate::kernel::SystemClock;
use crate::serve::RemoteClient;

pub async fn run(cli: &Cli, command: &AgentCommand) -> Result<(), CliError> {
    let AgentCommand::Run {
        driver,
        once,
        driver_path,
        driver_args,
    } = command;
    let locations = crate::cli::local::locations(cli).map_err(kernel_failure)?;
    let once = *once;

    if cli.server.is_some() {
        let server = cli.server.as_deref().unwrap_or_default();
        let base_url = validate_server_url(server, cli.allow_insecure).map_err(kernel_failure)?;
        let api_key = load_api_key(cli.key_file.as_deref()).map_err(kernel_failure)?;
        let client = RemoteClient::new(base_url.clone(), api_key.clone(), cli.profile.clone())
            .map_err(kernel_failure)?;
        crate::cli::remote::ensure_commands(
            &client,
            &[
                "account.status",
                "study.pending",
                "study.claim",
                "study.files",
                "study.answer",
            ],
        )
        .await
        .map_err(kernel_failure)?;
        let status_value = client
            .command("account.status", json!({"probe": false}))
            .await
            .map_err(kernel_failure)?;
        let status: AccountStatus = serde_json::from_value(status_value).map_err(|err| {
            kernel_failure(KernelError::new(
                ErrorCode::ParseDrift,
                format!("远程 account.status 输出无法解析：{err}"),
            ))
        })?;
        let selected = match status.selected_profile {
            Some(id) => status
                .profiles
                .iter()
                .find(|profile| profile.profile_id == id),
            None if status.profiles.len() == 1 => status.profiles.first(),
            None => None,
        }
        .ok_or_else(|| kernel_failure(KernelError::profile_required("agent.run")))?;
        let profile_id = selected.profile_id;
        let profile_name = if selected.name.is_empty() {
            cli.profile
                .clone()
                .unwrap_or_else(|| format!("profile-{profile_id}"))
        } else {
            selected.name.clone()
        };
        let mut options = AgentOptions::from_agent_config(&locations.config, profile_id, once);
        options.profile = profile_name;
        apply_overrides(&mut options, *driver, driver_path.as_deref(), driver_args);
        options.validate().map_err(agent_failure)?;
        let port = remote_port(base_url, api_key, cli.profile.clone()).map_err(agent_failure)?;
        return run_agent(options, port, once).await;
    }

    let store = Store::open(locations.db_file())
        .map_err(KernelError::from)
        .map_err(kernel_failure)?;
    let raw = cli
        .profile
        .clone()
        .unwrap_or_else(|| locations.config.agent.profile.clone());
    let profile = resolve_profile(&store, &raw).map_err(kernel_failure)?;
    let profile_id = profile.id;
    let services = crate::cli::local::services(&locations).map_err(kernel_failure)?;
    let ctx = Context::new(
        store,
        TempRoot::new(),
        Arc::new(SystemClock),
        locations.config.clone(),
    )
    .with_services(services);
    let dispatcher = crate::cli::local::dispatcher().map_err(kernel_failure)?;
    let mut options = AgentOptions::from_agent_config(&locations.config, profile_id, once);
    options.profile = if profile.name.is_empty() {
        raw
    } else {
        profile.name
    };
    apply_overrides(&mut options, *driver, driver_path.as_deref(), driver_args);
    options.validate().map_err(agent_failure)?;
    let port = local_port(dispatcher, ctx, profile_id);
    run_agent(options, port, once).await
}

fn apply_overrides(
    options: &mut AgentOptions,
    driver: Option<AgentDriverArg>,
    driver_path: Option<&std::path::Path>,
    driver_args: &[String],
) {
    if let Some(driver) = driver {
        options.driver = match driver {
            AgentDriverArg::Pi => AgentDriver::Pi,
            AgentDriverArg::Codex => AgentDriver::Codex,
            AgentDriverArg::Command => AgentDriver::Command,
        };
    }
    if let Some(path) = driver_path {
        options.driver_path = Some(path.to_path_buf());
    }
    options.driver_args.extend(driver_args.iter().cloned());
}

async fn run_agent<P: AgentPort>(
    options: AgentOptions,
    port: P,
    once: bool,
) -> Result<(), CliError> {
    let mut runner = AgentRunner::new(options, port);
    if once {
        match runner.run_once().await {
            Ok(Some(pass)) => {
                pass.write_ndjson(&mut std::io::stdout()).map_err(|err| {
                    kernel_failure(KernelError::internal(format!("写 stdout 失败：{err}")))
                })?;
                Ok(())
            }
            Ok(None) => Ok(()),
            Err(err) => Err(agent_failure(err)),
        }
    } else {
        let interrupted = Arc::new(AtomicBool::new(false));
        let write_failed = Arc::new(AtomicBool::new(false));
        let write_notify = Arc::new(tokio::sync::Notify::new());
        let cancel = {
            let interrupted = Arc::clone(&interrupted);
            let write_notify = Arc::clone(&write_notify);
            async move {
                tokio::select! {
                    _ = tokio::signal::ctrl_c() => {
                        interrupted.store(true, Ordering::SeqCst);
                    }
                    _ = write_notify.notified() => {}
                }
            }
        };
        let on_pass_notify = Arc::clone(&write_notify);
        let on_pass_failed = Arc::clone(&write_failed);
        let result = runner
            .run(cancel, move |pass| {
                if let Err(err) = pass.write_ndjson(&mut std::io::stdout()) {
                    if !on_pass_failed.swap(true, Ordering::SeqCst) {
                        eprintln!("xxt agent: 写 stdout 失败：{err}");
                        on_pass_notify.notify_one();
                    }
                }
            })
            .await;
        if write_failed.load(Ordering::SeqCst) {
            return Err(kernel_failure(KernelError::internal("写 stdout 失败")));
        }
        match result {
            Ok(()) => {
                if interrupted.load(Ordering::SeqCst) {
                    Err(CliError::Silent(130))
                } else {
                    Ok(())
                }
            }
            Err(err) => Err(agent_failure(err)),
        }
    }
}

/// agent run 的诊断只写 stderr；stdout 留给 NDJSON pass 流。
fn kernel_failure(error: KernelError) -> CliError {
    let line =
        serde_json::to_string(&error.envelope()).unwrap_or_else(|_| error.message().to_string());
    eprintln!("{line}");
    CliError::Silent(error.exit_code())
}

fn agent_failure(error: AgentError) -> CliError {
    let raw = error.error_code();
    let code = match raw.as_str() {
        "TranscriptionUnavailable" => ErrorCode::Unsupported,
        "TranscriptionFailed" => ErrorCode::InputMissing,
        _ => ErrorCode::parse(&raw).unwrap_or(ErrorCode::Internal),
    };
    kernel_failure(KernelError::new(code, error.to_string()))
}
