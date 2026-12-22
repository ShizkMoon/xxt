//! 本机命令执行：Locations + Store + RuntimeServices + Registry(packs::commands()+builtins)
//! + Dispatcher；profile 在进入 pack 前经 Store 解析。

use crate::cli::input::resolve_profile_id;
use crate::cli::Cli;
use crate::kernel::config::Locations;
use crate::kernel::dispatcher::{CommandRequest, Context, Dispatcher, InvocationSource};
use crate::kernel::error::KernelError;
use crate::kernel::gate::Gate;
use crate::kernel::registry::Registry;
use crate::kernel::secrets::Secrets;
use crate::kernel::services::RuntimeServices;
use crate::kernel::solver::SolverChain;
use crate::kernel::store::Store;
use crate::kernel::temp::TempRoot;
use crate::kernel::SystemClock;
use crate::packs;
use crate::packs::control::worker::{
    detached_worker_target, is_detach_command, spawn_detached_worker_with,
};
use serde_json::Value;
use std::sync::{Arc, Mutex};
pub fn locations(cli: &Cli) -> Result<Locations, KernelError> {
    Locations::discover(cli.data_dir.as_deref(), cli.config.as_deref()).map_err(KernelError::from)
}
pub fn dispatcher() -> Result<Dispatcher, KernelError> {
    let registry = Registry::builtin_with(packs::commands()).map_err(KernelError::from)?;
    Ok(Dispatcher::new(registry))
}
/// 并发打开同一 SQLite 文件时依次完成 pragma/迁移，避免多个连接在锁上互相重试。
static STORE_OPEN_LOCK: Mutex<()> = Mutex::new(());
fn open_store(path: &std::path::Path) -> Result<Store, KernelError> {
    let _guard = STORE_OPEN_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    Store::open(path).map_err(KernelError::from)
}
pub fn services(locations: &Locations) -> Result<Arc<RuntimeServices>, KernelError> {
    let gate_store = open_store(&locations.db_file())?;
    let gate = Arc::new(Gate::new(gate_store));
    let secrets = Arc::new(Secrets::from_locations(locations)?);
    let solvers = Arc::new(SolverChain::from_global_config(&locations.config)?);
    Ok(Arc::new(RuntimeServices::with_http(
        gate, secrets, solvers,
    )?))
}
pub fn context(locations: &Locations, store: Store) -> Result<Context, KernelError> {
    let services = services(locations)?;
    Ok(Context::new(
        store,
        TempRoot::new(),
        Arc::new(SystemClock),
        locations.config.clone(),
    )
    .with_services(services))
}
pub async fn invoke(cli: &Cli, id: &str, args: Value) -> Result<Value, KernelError> {
    let dispatcher = dispatcher()?;
    invoke_with_dispatcher(cli, id, args, &dispatcher).await
}
pub async fn invoke_with_dispatcher(
    cli: &Cli,
    id: &str,
    args: Value,
    dispatcher: &Dispatcher,
) -> Result<Value, KernelError> {
    let locations = locations(cli)?;
    let services = services(&locations)?;
    invoke_with_services(cli, id, args, dispatcher, &locations, services).await
}
pub async fn invoke_with_shared_services(
    cli: &Cli,
    id: &str,
    args: Value,
    dispatcher: &Dispatcher,
    services: Arc<RuntimeServices>,
) -> Result<Value, KernelError> {
    let locations = locations(cli)?;
    invoke_with_services(cli, id, args, dispatcher, &locations, services).await
}
async fn invoke_with_services(
    cli: &Cli,
    id: &str,
    args: Value,
    dispatcher: &Dispatcher,
    locations: &Locations,
    services: Arc<RuntimeServices>,
) -> Result<Value, KernelError> {
    let store = open_store(&locations.db_file())?;
    let profile_id = cli
        .profile
        .as_deref()
        .map(|raw| resolve_profile_id(&store, raw))
        .transpose()?;
    let mut ctx = Context::new(
        store,
        TempRoot::new(),
        Arc::new(SystemClock),
        locations.config.clone(),
    )
    .with_services(services);
    let detach_args = is_detach_command(id).then(|| args.clone());
    let mut request = CommandRequest::new(id, args, InvocationSource::Local);
    if let Some(profile_id) = profile_id {
        request = request.with_profile(profile_id);
    }
    let output = dispatcher.invoke(&mut ctx, request).await?;
    if let Some(detach_args) = detach_args {
        if let Some(run_id) = detached_worker_target(id, &detach_args, &output) {
            spawn_detached_worker(cli, &run_id)?;
        }
    }
    Ok(output)
}
fn spawn_detached_worker(cli: &Cli, run_id: &str) -> Result<(), KernelError> {
    let mut child =
        spawn_detached_worker_with(run_id, cli.data_dir.as_deref(), cli.config.as_deref())
            .map_err(|err| worker_spawn_error(run_id, &err))?;
    std::thread::spawn(move || {
        let _ = child.wait();
    });
    Ok(())
}
fn worker_spawn_error(run_id: &str, err: &std::io::Error) -> KernelError {
    KernelError::internal(format!("拉起 __worker 失败（run {run_id}）：{err}"))
}
pub async fn worker(cli: &Cli, run_id: &str) -> Result<Value, KernelError> {
    let locations = locations(cli)?;
    let store = open_store(&locations.db_file())?;
    let mut ctx = context(&locations, store)?;
    let status = crate::packs::control::run_worker(&mut ctx, run_id).await?;
    serde_json::to_value(status)
        .map_err(|err| KernelError::internal(format!("序列化 worker 结果失败：{err}")))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::kernel::error::ErrorCode;
    #[test]
    fn worker_spawn_error_is_internal_and_keeps_reason() {
        let err = std::io::Error::new(std::io::ErrorKind::NotFound, "no such executable");
        let mapped = worker_spawn_error("run-1", &err);
        assert_eq!(mapped.code(), ErrorCode::Internal);
        assert!(mapped.message().contains("拉起 __worker 失败"));
        assert!(mapped.message().contains("run-1"));
        assert!(mapped.message().contains("no such executable"));
    }
}
