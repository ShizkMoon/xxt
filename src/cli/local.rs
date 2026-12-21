//! 本机命令执行：Locations + Store + RuntimeServices + Registry(packs::commands()+builtins)
//! + Dispatcher；profile 在进入 pack 前经 Store 解析。

use std::sync::{Arc, Mutex};

use serde_json::Value;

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

/// 解析全局数据目录与配置。
pub fn locations(cli: &Cli) -> Result<Locations, KernelError> {
    Locations::discover(cli.data_dir.as_deref(), cli.config.as_deref()).map_err(KernelError::from)
}

/// 构造与 serve 相同的命令注册表（内置 + 六个能力包）。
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

/// 构造运行时服务：Gate 与 Context 各自持有独立 Store 连接，指向同一 SQLite 文件。
pub fn services(locations: &Locations) -> Result<Arc<RuntimeServices>, KernelError> {
    let gate_store = open_store(&locations.db_file())?;
    let gate = Arc::new(Gate::new(gate_store));
    let secrets = Arc::new(Secrets::from_locations(locations)?);
    let solvers = Arc::new(SolverChain::from_global_config(&locations.config)?);
    Ok(Arc::new(RuntimeServices::with_http(
        gate, secrets, solvers,
    )?))
}

/// 构造本机 Context（profile 与 source 由 Dispatcher::invoke 写入）。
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

/// 执行一条本机命令。`profile` 为 `--profile` 原值；解析失败直接返回错误，不绕过 pack 校验。
pub async fn invoke(cli: &Cli, id: &str, args: Value) -> Result<Value, KernelError> {
    let dispatcher = dispatcher()?;
    invoke_with_dispatcher(cli, id, args, &dispatcher).await
}

/// 复用已构造的 Dispatcher 执行本机命令（MCP 服务端启动时已构建一次）。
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

/// 复用已构造的 Dispatcher 与 RuntimeServices（MCP 本机模式共享同一套服务）。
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
    let mut request = CommandRequest::new(id, args, InvocationSource::Local);
    if let Some(profile_id) = profile_id {
        request = request.with_profile(profile_id);
    }
    dispatcher.invoke(&mut ctx, request).await
}

/// 隐藏 `__worker <run-id>`：直接复用 control pack 的公共 worker 入口。
pub async fn worker(cli: &Cli, run_id: &str) -> Result<Value, KernelError> {
    let locations = locations(cli)?;
    let store = open_store(&locations.db_file())?;
    let mut ctx = context(&locations, store)?;
    let status = crate::packs::control::run_worker(&mut ctx, run_id).await?;
    serde_json::to_value(status)
        .map_err(|err| KernelError::internal(format!("序列化 worker 结果失败：{err}")))
}
