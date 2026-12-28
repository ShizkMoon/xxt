//! `xxt serve` 服务面（设计 §5.9）：HTTP API、worker supervisor、outbox dispatcher、GC，
//! 以及远程客户端库 [`RemoteClient`]。
//!
//! 启动自检先于就绪：校验配置、建数据目录并获取单实例 `serve.lock`、打开 / 迁移 DB 并做
//! 可写探测、准备固定 TempRoot 并做可写探测、加载主密钥并做加解密探测。启动后后台角色
//! 立即开始启动恢复（到期 waiting / 过期租约 running run 由 supervisor 认领；到期 outbox
//! 由 dispatcher 认领；过期 `delivering` 租约由 `claim_outbox` 回收）。
//!
//! `[agent] enabled=true` 时，启动自检解析 `agent.profile`（name / id / phone 唯一匹配）、
//! 校验 driver 可执行文件，并在进程内拉起常驻 AgentRunner；事件输出只走 stdout 的
//! `xxt.agent-pass/v1` NDJSON，诊断写 stderr。任何后台角色异常退出都会置 `/readyz` 不可用
//! 并触发优雅停机。

pub mod client;
pub mod keys;

mod body;
mod http;
mod lock;
mod supervisor;

use std::future::Future;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use tokio::net::TcpListener;
use tokio::sync::watch;
use tokio::task::JoinHandle;

pub use crate::kernel::notify::{notify_test, sign_webhook, DispatchReport, NotifyTestResult};
pub use client::{RemoteClient, BLOB_SCHEMA_VERSION};
pub use keys::{
    allows_scope, api_scope_for, authenticate_key, create_key, list_keys, parse_scopes, revoke_key,
    CreatedKey, KeySummary, KEY_PREFIX,
};

use crate::agent::{self, AgentError, AgentOptions, AgentRunner};
use crate::kernel::cas::CasLimits;
use crate::kernel::config::{AgentDriver, Config, Locations};
use crate::kernel::dispatcher::{Context, Dispatcher};
use crate::kernel::error::{ErrorCode, KernelError};
use crate::kernel::events::EventNotify;
use crate::kernel::gate::Gate;
use crate::kernel::registry::Registry;
use crate::kernel::secrets::Secrets;
use crate::kernel::solver::SolverChain;
use crate::kernel::store::Store;
use crate::kernel::temp::TempRoot;
use crate::kernel::SystemClock;
use crate::serve::http::{run_http_server, HttpState, HttpStateParts};
use crate::serve::lock::ServeLock;
use crate::serve::supervisor::{run_gc_loop, run_worker_supervisor};
use crate::services::RuntimeServices;

const SHUTDOWN_TASK_WAIT_SECS: u64 = 8;

type EmbeddedAgentRunner = AgentRunner<agent::CommandPortAgent<agent::LocalDispatcherPort>>;

/// `xxt serve` 的启动参数：解析后的数据目录 / 配置、监听覆盖、仅测试允许的不安全明文监听、
/// `/metrics` 开关与 CAS 上限（测试可注入小配额）。
#[derive(Debug, Clone)]
pub struct ServeOptions {
    pub locations: Locations,
    pub listen: Option<SocketAddr>,
    pub allow_insecure: bool,
    pub metrics: bool,
    pub cas_limits: CasLimits,
}

impl ServeOptions {
    /// 用已解析的 `Locations` 构造默认选项：监听取 `[server].listen`、`/metrics` 开启、默认 CAS 上限。
    pub fn from_locations(locations: Locations) -> Self {
        Self {
            locations,
            listen: None,
            allow_insecure: false,
            metrics: true,
            cas_limits: CasLimits::default(),
        }
    }

    /// 按 CLI 的 `--data-dir` / `--config` 解析并加载配置（与 `Locations::discover` 同口径）。
    pub fn from_cli(
        cli_data_dir: Option<&Path>,
        cli_config: Option<&Path>,
    ) -> Result<Self, KernelError> {
        let locations = Locations::discover(cli_data_dir, cli_config).map_err(KernelError::from)?;
        Ok(Self::from_locations(locations))
    }
}

/// 已启动的 `xxt serve` 句柄：可查询实际监听地址、主动触发优雅停机、等待后台角色退出。
pub struct ServeHandle {
    addr: SocketAddr,
    shutdown_tx: watch::Sender<bool>,
    events: Arc<EventNotify>,
    join: JoinHandle<Result<(), KernelError>>,
}

impl ServeHandle {
    /// 实际绑定地址（`listen` 给端口 0 时为系统分配端口）。
    pub fn addr(&self) -> SocketAddr {
        self.addr
    }

    /// 形如 `http://127.0.0.1:<port>` 的基础 URL。
    pub fn base_url(&self) -> String {
        format!("http://{}", self.addr)
    }

    /// 触发优雅停机：停止接收新连接、worker 不再领新活、outbox 限时排空后释放锁。
    pub fn shutdown(&self) {
        let _ = self.shutdown_tx.send(true);
    }

    /// 本 serve 实例的事件唤醒器（全局事件提交经桥接转发；外部写入后可调用 `notify` 加速唤醒）。
    pub fn event_notify(&self) -> Arc<EventNotify> {
        Arc::clone(&self.events)
    }

    fn shutdown_sender(&self) -> watch::Sender<bool> {
        self.shutdown_tx.clone()
    }

    /// 等待主任务与全部后台角色退出并释放 `serve.lock`。须先通过 [`shutdown`](Self::shutdown)
    /// 或外部 future 触发停机，否则会一直等待。
    pub async fn wait(self) -> Result<(), KernelError> {
        let ServeHandle {
            shutdown_tx, join, ..
        } = self;
        let result = match join.await {
            Ok(result) => result,
            Err(err) => Err(KernelError::internal(format!(
                "serve 主任务异常结束：{err}"
            ))),
        };
        drop(shutdown_tx);
        result
    }

    /// 触发优雅停机并等待全部角色退出。
    pub async fn shutdown_and_wait(self) -> Result<(), KernelError> {
        self.shutdown();
        self.wait().await
    }
}

/// 启动一次 `xxt serve`：完成启动自检、绑定监听并拉起 HTTP / worker / outbox / GC 后台角色。
/// 启动成功后立即就绪（`/readyz` 200）；失败时锁随局部句柄释放。
pub async fn start_serve(options: ServeOptions) -> Result<ServeHandle, KernelError> {
    crate::kernel::logging::init();
    let config = options.locations.config.clone();
    config.validate().map_err(KernelError::from)?;

    let listen_addr: SocketAddr = match options.listen {
        Some(addr) => addr,
        None => config.server.listen.parse::<SocketAddr>().map_err(|_| {
            KernelError::new(
                ErrorCode::ConfigInvalid,
                format!("server.listen 不是合法 IP:端口：{}", config.server.listen),
            )
        })?,
    };
    if !listen_addr.ip().is_loopback() && !options.allow_insecure {
        return Err(KernelError::new(
            ErrorCode::ConfigInvalid,
            "非回环监听必须使用 TLS 或本机反向代理；--allow-insecure 仅用于测试",
        ));
    }

    std::fs::create_dir_all(&options.locations.data_dir)
        .map_err(|err| KernelError::internal(format!("创建数据目录失败：{err}")))?;

    let lock = ServeLock::acquire(&options.locations.serve_lock_file())?;

    let db_path = options.locations.db_file();
    check_db_writable(&db_path)?;

    let temp = TempRoot::new();
    check_temp_writable(&temp)?;

    let secrets = Arc::new(Secrets::from_locations(&options.locations).map_err(KernelError::from)?);
    check_master_key(&secrets)?;

    let gate = Arc::new(Gate::new(Store::open(&db_path).map_err(KernelError::from)?));
    let solvers = Arc::new(SolverChain::from_global_config(&config).map_err(KernelError::from)?);
    let services = Arc::new(RuntimeServices::with_http(gate, secrets, solvers)?);

    let registry = Registry::builtin_with(crate::commands()).map_err(KernelError::from)?;
    let dispatcher = Arc::new(Dispatcher::new(registry));

    // 内嵌 Agent：配置/profile/driver 预检在建监听前 fail fast；runner 本体在 run_all 常驻。
    let agent_runner = if config.agent.enabled {
        Some(build_embedded_agent_runner(
            &db_path,
            &config,
            Arc::clone(&services),
        )?)
    } else {
        None
    };

    let listener = TcpListener::bind(listen_addr)
        .await
        .map_err(|err| KernelError::internal(format!("监听 {listen_addr} 失败：{err}")))?;
    let addr = listener
        .local_addr()
        .map_err(|err| KernelError::internal(format!("读取监听地址失败：{err}")))?;

    let events = Arc::new(EventNotify::new());
    let ready = Arc::new(AtomicBool::new(true));
    let http_state = Arc::new(HttpState::new(HttpStateParts {
        db_path: db_path.clone(),
        temp: temp.clone(),
        config: config.clone(),
        services: Arc::clone(&services),
        dispatcher,
        cas_limits: options.cas_limits,
        events: Arc::clone(&events),
        ready: Arc::clone(&ready),
        metrics_enabled: options.metrics,
    }));

    let (shutdown_tx, shutdown_rx) = watch::channel(false);
    let runner = tokio::spawn(run_all(RunAllInput {
        listener,
        http_state,
        db_path,
        temp,
        config,
        services,
        events: Arc::clone(&events),
        ready,
        shutdown_rx,
        lock,
        agent_runner,
    }));

    Ok(ServeHandle {
        addr,
        shutdown_tx,
        events,
        join: runner,
    })
}

/// 启动并在给定 `shutdown` future 完成时优雅停机（CLI 可将 SIGINT / SIGTERM 转为 future；
/// 本 crate 未直接引入 CancellationToken，需要时可把 cancellation future 传入）。
pub async fn serve_with_shutdown<F>(options: ServeOptions, shutdown: F) -> Result<(), KernelError>
where
    F: Future<Output = ()> + Send + 'static,
{
    let handle = start_serve(options).await?;
    let trigger = handle.shutdown_sender();
    let driver = tokio::spawn(async move {
        shutdown.await;
        let _ = trigger.send(true);
    });
    let result = handle.wait().await;
    if !driver.is_finished() {
        driver.abort();
    }
    result
}

struct RunAllInput {
    listener: TcpListener,
    http_state: Arc<HttpState>,
    db_path: PathBuf,
    temp: TempRoot,
    config: Config,
    services: Arc<RuntimeServices>,
    events: Arc<EventNotify>,
    ready: Arc<AtomicBool>,
    shutdown_rx: watch::Receiver<bool>,
    lock: ServeLock,
    agent_runner: Option<EmbeddedAgentRunner>,
}

async fn run_all(input: RunAllInput) -> Result<(), KernelError> {
    let RunAllInput {
        listener,
        http_state,
        db_path,
        temp,
        config,
        services,
        events,
        ready,
        shutdown_rx,
        lock,
        agent_runner,
    } = input;

    let (local_tx, local_rx) = watch::channel(false);
    // 把外部 ServeHandle 的 shutdown 信号桥接成本地角色停机信号；角色异常退出时
    // run_all 直接向 local_tx 发信号，不依赖外部句柄仍然存活。
    let bridge_tx = local_tx.clone();
    let bridge = tokio::spawn(async move {
        let mut external = shutdown_rx;
        wait_shutdown(&mut external).await;
        let _ = bridge_tx.send(true);
    });

    // 同进程事件提交（events::append / Store / Runs）通知全局唤醒器；桥接到本 serve
    // 实例的 HttpState 等待者，保持各 serve 实例的 receiver 计数与测试隔离。
    let events_forward = {
        let local_events = Arc::clone(&events);
        let mut global_rx = crate::kernel::events::global_event_notify().subscribe();
        tokio::spawn(async move {
            while global_rx.changed().await.is_ok() {
                local_events.notify();
            }
        })
    };

    let mut http_task = tokio::spawn(run_http_server(listener, http_state, local_rx.clone()));
    let mut worker_task = tokio::spawn(run_worker_supervisor(
        db_path.clone(),
        config.clone(),
        Arc::clone(&services),
        Arc::clone(&events),
        local_rx.clone(),
    ));
    let mut outbox_task = tokio::spawn(crate::kernel::notify::run_outbox_dispatcher(
        db_path.clone(),
        config.notify.clone(),
        local_rx.clone(),
    ));
    let mut gc_task = tokio::spawn(run_gc_loop(
        db_path.clone(),
        temp,
        config.clone(),
        Arc::clone(&services),
        local_rx.clone(),
    ));
    let mut agent_task = agent_runner.map(|mut runner| {
        let mut cancel_rx = local_rx.clone();
        // Agent runner 的驱动 future 不是 Send（内部持有进程树原始句柄），放到独立
        // blocking 线程上的 current-thread runtime 常驻；取消仍经 watch 信号触发。
        tokio::task::spawn_blocking(move || {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .map_err(|err| {
                    KernelError::internal(format!("初始化内嵌 agent runtime 失败：{err}"))
                })?;
            let result = runtime.block_on(async move {
                runner
                    .run(wait_shutdown(&mut cancel_rx), |pass| {
                        let stdout = std::io::stdout();
                        let mut writer = stdout.lock();
                        let _ = pass.write_ndjson(&mut writer);
                    })
                    .await
            });
            result.map_err(|err| {
                let code = err.error_code();
                let error_code = if code == "ConfigInvalid" {
                    ErrorCode::ConfigInvalid
                } else {
                    ErrorCode::Internal
                };
                KernelError::new(error_code, format!("内嵌 agent runner 退出：{code}"))
            })
        })
    });

    let mut first_error: Option<KernelError> = None;
    let mut done_role: Option<&'static str> = None;
    let mut monitor_rx = local_rx.clone();
    tokio::select! {
        _ = wait_shutdown(&mut monitor_rx) => {}
        res = &mut http_task => {
            done_role = Some("http");
            handle_role_exit("http", res, &monitor_rx, &local_tx, &mut first_error);
        }
        res = &mut worker_task => {
            done_role = Some("worker");
            handle_role_exit("worker", res, &monitor_rx, &local_tx, &mut first_error);
        }
        res = &mut outbox_task => {
            done_role = Some("outbox");
            handle_role_exit("outbox", res, &monitor_rx, &local_tx, &mut first_error);
        }
        res = &mut gc_task => {
            done_role = Some("gc");
            handle_role_exit("gc", res, &monitor_rx, &local_tx, &mut first_error);
        }
        res = async {
            let handle = agent_task
                .as_mut()
                .expect("agent task branch guarded by is_some");
            handle.await
        }, if agent_task.is_some() => {
            done_role = Some("agent");
            handle_role_exit("agent", res, &monitor_rx, &local_tx, &mut first_error);
        }
    }
    ready.store(false, Ordering::SeqCst);
    let _ = local_tx.send(true);

    type TaskHandle = JoinHandle<Result<(), KernelError>>;
    let handles: Vec<(&'static str, Option<TaskHandle>)> = vec![
        ("http", Some(http_task)),
        ("worker", Some(worker_task)),
        ("outbox", Some(outbox_task)),
        ("gc", Some(gc_task)),
        ("agent", agent_task),
    ];
    let deadline = tokio::time::Instant::now() + Duration::from_secs(SHUTDOWN_TASK_WAIT_SECS);
    for (name, maybe_handle) in handles {
        if done_role == Some(name) {
            continue;
        }
        let Some(mut handle) = maybe_handle else {
            continue;
        };
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        match tokio::time::timeout(remaining, &mut handle).await {
            Ok(res) => {
                if let Some(err) = role_exit_error(name, res, true) {
                    if first_error.is_none() {
                        first_error = Some(err);
                    }
                }
            }
            Err(_) => {
                handle.abort();
                let _ = handle.await;
                if first_error.is_none() {
                    first_error = Some(KernelError::new(
                        ErrorCode::Interrupted,
                        format!("serve 停机等待超时：{name}"),
                    ));
                }
            }
        }
    }
    bridge.abort();
    events_forward.abort();
    drop(lock);
    match first_error {
        Some(err) => Err(err),
        None => Ok(()),
    }
}

fn role_exit_error(
    name: &'static str,
    res: Result<Result<(), KernelError>, tokio::task::JoinError>,
    shutting_down: bool,
) -> Option<KernelError> {
    let result = match res {
        Ok(Ok(())) => Ok(()),
        Ok(Err(err)) => Err(err),
        Err(join_err) => Err(KernelError::internal(format!(
            "serve 后台任务 {name} 异常结束：{join_err}"
        ))),
    };
    if shutting_down {
        result.err()
    } else {
        Some(match result {
            Ok(()) => KernelError::internal(format!("serve 后台任务 {name} 意外退出")),
            Err(err) => err,
        })
    }
}

fn handle_role_exit(
    name: &'static str,
    res: Result<Result<(), KernelError>, tokio::task::JoinError>,
    monitor_rx: &watch::Receiver<bool>,
    local_tx: &watch::Sender<bool>,
    first_error: &mut Option<KernelError>,
) {
    let shutting_down = *monitor_rx.borrow();
    if let Some(err) = role_exit_error(name, res, shutting_down) {
        if !shutting_down {
            // 角色异常退出：立刻触发其余角色的优雅停机（不静默留活）。
            let _ = local_tx.send(true);
        }
        if first_error.is_none() {
            *first_error = Some(err);
        }
    }
}

async fn wait_shutdown(rx: &mut watch::Receiver<bool>) {
    if *rx.borrow() {
        return;
    }
    loop {
        if rx.changed().await.is_err() {
            return;
        }
        if *rx.borrow() {
            return;
        }
    }
}

fn build_embedded_agent_runner(
    db_path: &Path,
    config: &Config,
    services: Arc<RuntimeServices>,
) -> Result<EmbeddedAgentRunner, KernelError> {
    let store = Store::open(db_path).map_err(KernelError::from)?;
    let profile_id = resolve_agent_profile_id(&store, &config.agent.profile)?;
    let options = AgentOptions::from_agent_config(config, profile_id, false);
    preflight_agent_options(&options)?;
    let ctx = Context::new(
        store,
        TempRoot::new(),
        Arc::new(SystemClock),
        config.clone(),
    )
    .with_services(services);
    let registry = Registry::builtin_with(crate::commands()).map_err(KernelError::from)?;
    let dispatcher = Dispatcher::new(registry);
    let port = agent::local_port(dispatcher, ctx, profile_id);
    Ok(AgentRunner::new(options, port))
}

fn resolve_agent_profile_id(store: &Store, selector: &str) -> Result<i64, KernelError> {
    let profiles = store.list_profiles().map_err(KernelError::from)?;
    let matches: Vec<i64> = profiles
        .into_iter()
        .filter(|profile| {
            profile.id.to_string() == selector
                || profile.name == selector
                || profile.phone == selector
        })
        .map(|profile| profile.id)
        .collect();
    match matches.as_slice() {
        [id] => Ok(*id),
        [] => Err(KernelError::new(
            ErrorCode::ConfigInvalid,
            "agent.profile 找不到匹配的 profile（按 name / id / phone 唯一匹配）",
        )),
        _ => Err(KernelError::new(
            ErrorCode::ConfigInvalid,
            "agent.profile 匹配到多个 profile，请改用唯一的 name、id 或 phone",
        )),
    }
}

fn preflight_agent_options(options: &AgentOptions) -> Result<(), KernelError> {
    options.validate().map_err(map_agent_config_error)?;
    let program = match options.driver {
        AgentDriver::Command => options
            .command_argv
            .first()
            .map(String::as_str)
            .unwrap_or_default(),
        AgentDriver::Pi => "pi",
        AgentDriver::Codex => "codex",
    };
    if find_agent_executable(program).is_none() {
        let label = match options.driver {
            AgentDriver::Command => "command driver",
            AgentDriver::Pi => "pi",
            AgentDriver::Codex => "codex",
        };
        return Err(KernelError::new(
            ErrorCode::ConfigInvalid,
            format!("找不到 {label} 可执行文件：{program}"),
        ));
    }
    Ok(())
}

fn map_agent_config_error(err: AgentError) -> KernelError {
    let code = err.error_code();
    let message = err.to_string();
    if code == "ConfigInvalid" {
        KernelError::new(ErrorCode::ConfigInvalid, message)
    } else {
        KernelError::internal(message)
    }
}

fn find_agent_executable(program: &str) -> Option<PathBuf> {
    let program_path = Path::new(program);
    if program.is_empty() {
        return None;
    }
    let path_like = program_path.is_absolute() || program.contains('/') || program.contains('\\');
    if path_like {
        return is_agent_executable_file(program_path).then(|| program_path.to_path_buf());
    }
    let path_var = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path_var) {
        if dir.as_os_str().is_empty() {
            continue;
        }
        #[cfg(windows)]
        {
            let has_ext = program_path.extension().is_some();
            let pathext = std::env::var("PATHEXT").unwrap_or_else(|_| ".EXE;.CMD;.BAT".to_string());
            let mut candidates = vec![dir.join(program_path)];
            if !has_ext {
                for ext in pathext.split(';').filter(|ext| !ext.trim().is_empty()) {
                    let ext = ext.trim();
                    candidates.push(dir.join(format!("{program}{ext}")));
                }
            }
            for candidate in candidates {
                if is_agent_executable_file(&candidate) {
                    return Some(candidate);
                }
            }
        }
        #[cfg(not(windows))]
        {
            let candidate = dir.join(program_path);
            if is_agent_executable_file(&candidate) {
                return Some(candidate);
            }
        }
    }
    None
}

fn is_agent_executable_file(path: &Path) -> bool {
    let Ok(meta) = std::fs::metadata(path) else {
        return false;
    };
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        meta.is_file() && meta.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        meta.is_file()
    }
}

fn check_db_writable(db_path: &Path) -> Result<(), KernelError> {
    let store = Store::open(db_path).map_err(KernelError::from)?;
    store.check_health().map_err(KernelError::from)?;
    drop(store);
    let conn = rusqlite::Connection::open(db_path)
        .map_err(|err| KernelError::internal(format!("数据库不可写：{err}")))?;
    let _ = conn.busy_timeout(Duration::from_secs(5));
    conn.execute_batch("BEGIN IMMEDIATE; ROLLBACK;")
        .map_err(|err| KernelError::internal(format!("数据库不可写：{err}")))?;
    Ok(())
}

fn check_temp_writable(temp: &TempRoot) -> Result<(), KernelError> {
    temp.ensure()
        .map_err(|err| KernelError::internal(format!("临时目录不可用：{err}")))?;
    let probe = temp
        .root()
        .join(format!(".serve-probe-{}", crate::kernel::random_hex(8)));
    let write_result = (|| -> std::io::Result<()> {
        use std::io::Write as _;
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&probe)?;
        file.write_all(b"xxt-serve-probe")?;
        file.flush()
    })();
    let _ = std::fs::remove_file(&probe);
    write_result.map_err(|err| KernelError::internal(format!("临时目录不可写：{err}")))
}

fn check_master_key(secrets: &Secrets) -> Result<(), KernelError> {
    let ciphertext = secrets
        .encrypt(b"xxt-serve-probe", b"xxt.serve/v1")
        .map_err(KernelError::from)?;
    let plaintext = secrets
        .decrypt(&ciphertext, b"xxt.serve/v1")
        .map_err(KernelError::from)?;
    if plaintext != b"xxt-serve-probe" {
        return Err(KernelError::internal("主密钥加解密自检失败"));
    }
    Ok(())
}
