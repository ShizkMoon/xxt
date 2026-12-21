//! 本机管理面：serve、key create/list/revoke、notify test。

use serde_json::{json, Value};

use crate::cli::input::resolve_profile_id;
use crate::cli::{Cli, CliError, KeyCommand, MetricsMode, NotifyCommand};
use crate::kernel::error::KernelError;
use crate::kernel::notify::notify_test;
use crate::kernel::store::Store;
use crate::kernel::unix_now;
use crate::serve::keys::{create_key, list_keys, parse_scopes, revoke_key};
use crate::serve::{start_serve, ServeOptions};

/// `xxt serve`：启动后输出一行就绪 JSON，等待 SIGINT/SIGTERM 后优雅停机。
pub async fn serve(cli: &Cli, metrics: MetricsMode) -> Result<(), CliError> {
    let mut options = ServeOptions::from_cli(cli.data_dir.as_deref(), cli.config.as_deref())?;
    options.allow_insecure = cli.allow_insecure;
    options.metrics = matches!(metrics, MetricsMode::On);
    let handle = start_serve(options).await?;
    let ready = json!({
        "schema_version": "xxt.serve/v1",
        "ok": true,
        "addr": handle.addr().to_string(),
        "base_url": handle.base_url(),
        "metrics": matches!(metrics, MetricsMode::On),
    });
    crate::cli::output::emit(&ready)
        .map_err(|err| KernelError::internal(format!("写 serve 就绪对象失败：{err}")))?;
    wait_for_shutdown().await;
    if let Err(err) = handle.shutdown_and_wait().await {
        eprintln!("xxt serve: {}", err.message());
        return Err(CliError::Silent(err.exit_code()));
    }
    Ok(())
}

async fn wait_for_shutdown() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{signal, SignalKind};
        match signal(SignalKind::terminate()) {
            Ok(mut terminate) => {
                tokio::select! {
                    _ = tokio::signal::ctrl_c() => {}
                    _ = terminate.recv() => {}
                }
            }
            Err(_) => {
                let _ = tokio::signal::ctrl_c().await;
            }
        }
    }
    #[cfg(not(unix))]
    {
        let _ = tokio::signal::ctrl_c().await;
    }
}

/// `xxt key ...`：直接打开本地 Store，不启动 serve；明文 key 只在 create 输出一次。
pub async fn key(cli: &Cli, command: &KeyCommand) -> Result<(), CliError> {
    let locations = crate::cli::local::locations(cli)?;
    let mut store = Store::open(locations.db_file()).map_err(KernelError::from)?;
    let value: Value = match command {
        KeyCommand::Create { label, scope } => {
            let profile_id = cli
                .profile
                .as_deref()
                .map(|raw| resolve_profile_id(&store, raw))
                .transpose()?;
            let scopes = parse_scopes(scope)?;
            let created = create_key(&mut store, label, &scopes, profile_id, unix_now())?;
            serde_json::to_value(created)
                .map_err(|err| KernelError::internal(format!("序列化 key 创建结果失败：{err}")))?
        }
        KeyCommand::List => {
            let keys = list_keys(&store)?;
            json!({"schema_version": "xxt.key-list/v1", "keys": keys})
        }
        KeyCommand::Revoke { id } => {
            let summary = revoke_key(&mut store, id, unix_now())?;
            serde_json::to_value(summary)
                .map_err(|err| KernelError::internal(format!("序列化 key 吊销结果失败：{err}")))?
        }
    };
    crate::cli::output::emit(&value)
        .map_err(|err| KernelError::internal(format!("写 stdout 失败：{err}")))?;
    Ok(())
}

/// `xxt notify test [<channel>]`：打印投递结果；未投递时非零退出且不追加第二个对象。
pub async fn notify(cli: &Cli, command: &NotifyCommand) -> Result<(), CliError> {
    let locations = crate::cli::local::locations(cli)?;
    let NotifyCommand::Test { channel } = command;
    let result = notify_test(&locations.config.notify, channel.as_deref(), unix_now()).await?;
    let delivered = result.delivered;
    let value = serde_json::to_value(&result)
        .map_err(|err| KernelError::internal(format!("序列化通知结果失败：{err}")))?;
    crate::cli::output::emit(&value)
        .map_err(|err| KernelError::internal(format!("写 stdout 失败：{err}")))?;
    if delivered {
        Ok(())
    } else {
        Err(CliError::Silent(1))
    }
}
