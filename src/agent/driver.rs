//! Driver 适配与子进程执行：固定非交互参数、env 白名单、独立进程组/Job Object 与超时杀树。

use std::ffi::OsStr;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::process::Stdio;
use std::time::{Duration, SystemTime};

use tokio::process::Command;

use crate::kernel::config::AgentDriver;

use super::error::AgentError;
use super::options::AgentOptions;

/// 子进程截止时间相对租约的余量（设计 §5.3：`lease_until - server_time - 30 s`）。
pub const LEASE_MARGIN_SECS: i64 = 30;

/// 工作区 `prompt.md` 的固定内容：只要求读本地文件并写 `out/answers.json`。
pub const PROMPT_MD: &str = r#"读取当前工作区内的 task.json、question-set.json 与 answer.schema.json，按题目作答。

要求：
1. 答案写入 out/answers.json，格式符合 answer.schema.json（xxt.answer-set/v1）。
2. 每个 qid 恰好一条答案；选项使用 option key，不使用显示字母。
3. 答案只收 UTF-8 纯文本，不写 HTML。
4. 不要创建 out/attachments 或 out 下的其他文件。
5. 不要访问工作区之外的文件或网络。
"#;

const PROBE_TIMEOUT: Duration = Duration::from_secs(10);
#[cfg(unix)]
const DEFAULT_TERM_GRACE: Duration = Duration::from_millis(150);
/// 杀进程树后等待整棵树退出（Job ActiveProcesses==0 / Unix 进程组消失）的有界预算。
const TREE_EXIT_TIMEOUT: Duration = Duration::from_secs(5);
const TREE_EXIT_POLL_STEP: Duration = Duration::from_millis(10);

struct DriverSpec {
    program: PathBuf,
    args: Vec<String>,
}

/// 驱动可执行文件的解析路径与元信息；变化时缓存失效并重新探测。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct DriverFingerprint {
    pub path: PathBuf,
    pub len: u64,
    pub modified: Option<SystemTime>,
}

/// 计算当前配置指向的 driver 指纹；无法解析时返回 None（调用方会按未缓存处理）。
pub(crate) fn driver_fingerprint(options: &AgentOptions) -> Option<DriverFingerprint> {
    let raw = match options.driver {
        AgentDriver::Pi => options
            .driver_path
            .clone()
            .unwrap_or_else(|| PathBuf::from("pi")),
        AgentDriver::Codex => options
            .driver_path
            .clone()
            .unwrap_or_else(|| PathBuf::from("codex")),
        AgentDriver::Command => options.driver_path.clone().or_else(|| {
            options
                .command_argv
                .first()
                .filter(|value| !value.is_empty())
                .map(PathBuf::from)
        })?,
    };
    let resolved = resolve_program(&raw)?;
    let path = std::fs::canonicalize(&resolved).unwrap_or(resolved);
    let meta = std::fs::metadata(&path).ok()?;
    Some(DriverFingerprint {
        path,
        len: meta.len(),
        modified: meta.modified().ok(),
    })
}

/// 以独立进程组/Job Object 启动子进程；失败时清理已启动的直接子进程。
pub(super) async fn spawn_with_tree<F, G>(
    mut command: Command,
    on_spawn: F,
    on_internal: G,
) -> Result<(tokio::process::Child, ProcessTree), AgentError>
where
    F: FnOnce(std::io::Error) -> AgentError,
    G: Fn(String) -> AgentError,
{
    #[cfg(unix)]
    {
        command.process_group(0);
    }
    #[cfg(target_os = "linux")]
    {
        use std::os::unix::process::CommandExt as _;
        let parent_pid = std::process::id() as i32;
        // 父进程退出或被杀时内核向子进程发送 SIGKILL；先检查 getppid 以关闭 fork 后父死竞态。
        unsafe {
            command.pre_exec(move || {
                if sys_getppid() != parent_pid {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::Other,
                        "parent exited before exec",
                    ));
                }
                if sys_prctl(1, 9, 0, 0, 0) != 0 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
    }
    #[cfg(windows)]
    {
        // CREATE_SUSPENDED | CREATE_NEW_PROCESS_GROUP：先入 Job Object 再恢复执行。
        command.creation_flags(0x0000_0004 | 0x0000_0200);
    }

    #[cfg(windows)]
    let job = win_job::JobObject::create().map_err(&on_internal)?;

    let mut child = command.spawn().map_err(on_spawn)?;

    #[cfg(windows)]
    let tree = {
        let raw = match child.raw_handle() {
            Some(raw) => raw,
            None => {
                job.terminate();
                let _ = child.kill().await;
                let _ = child.wait().await;
                return Err(on_internal("子进程句柄不可用".to_string()));
            }
        };
        if let Err(message) = job.assign(raw) {
            job.terminate();
            let _ = child.kill().await;
            let _ = child.wait().await;
            return Err(on_internal(format!("Job Object 绑定失败：{message}")));
        }
        if let Err(message) = win_job::resume_process(raw) {
            job.terminate();
            let _ = child.kill().await;
            let _ = child.wait().await;
            return Err(on_internal(format!("恢复挂起子进程失败：{message}")));
        }
        ProcessTree::new(child.id().map(|pid| pid as i32), job)
    };
    #[cfg(not(windows))]
    let tree = ProcessTree::new(child.id().map(|pid| pid as i32));
    Ok((child, tree))
}

/// 启动前校验 driver 可用性（设计 §5.3：先校验 driver，再 `study claim`）。
pub async fn validate_driver<C: Future<Output = ()> + Send>(
    options: &AgentOptions,
    cancel: &mut Pin<Box<C>>,
) -> Result<(), AgentError> {
    match options.driver {
        AgentDriver::Command => {
            let _ = command_spec(options, Path::new(""))?;
            Ok(())
        }
        AgentDriver::Pi => {
            let program = options
                .driver_path
                .clone()
                .unwrap_or_else(|| PathBuf::from("pi"));
            let resolved = resolve_program(&program).ok_or_else(|| {
                AgentError::Config("找不到 pi 可执行文件：请安装 Pi 或配置 driver_path".to_string())
            })?;
            let output = probe_output(&resolved, &["--help"], options, "pi", cancel).await?;
            let required = [
                "--mode",
                "--no-session",
                "--no-extensions",
                "--no-mcp",
                "--no-skills",
                "--no-context-files",
            ];
            ensure_flags(&output, &required, "pi")?;
            Ok(())
        }
        AgentDriver::Codex => {
            let program = options
                .driver_path
                .clone()
                .unwrap_or_else(|| PathBuf::from("codex"));
            let resolved = resolve_program(&program).ok_or_else(|| {
                AgentError::Config(
                    "找不到 codex 可执行文件：请安装 Codex 或配置 driver_path".to_string(),
                )
            })?;
            let output = probe_output(
                &resolved,
                &["exec", "--help"],
                options,
                "codex exec",
                cancel,
            )
            .await?;
            let required = [
                "--output-schema",
                "--output-last-message",
                "--sandbox",
                "workspace-write",
            ];
            ensure_flags(&output, &required, "codex exec")?;
            Ok(())
        }
    }
}

async fn probe_output<C: Future<Output = ()> + Send>(
    program: &Path,
    args: &[&str],
    options: &AgentOptions,
    label: &str,
    cancel: &mut Pin<Box<C>>,
) -> Result<String, AgentError> {
    use tokio::io::AsyncReadExt as _;

    let mut command = Command::new(program);
    command
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    apply_minimal_env(&mut command, options)?;
    let probe_error = || AgentError::Config(format!("{label} 探测失败"));
    let (mut child, tree) = spawn_with_tree(
        command,
        |_| probe_error(),
        |message| AgentError::Config(format!("{label} 探测失败：{message}")),
    )
    .await?;
    let mut stdout_pipe = child.stdout.take();
    let mut stderr_pipe = child.stderr.take();
    let stdout_task = tokio::spawn(async move {
        let mut buf = Vec::new();
        if let Some(pipe) = stdout_pipe.as_mut() {
            let _ = pipe.read_to_end(&mut buf).await;
        }
        buf
    });
    let stderr_task = tokio::spawn(async move {
        let mut buf = Vec::new();
        if let Some(pipe) = stderr_pipe.as_mut() {
            let _ = pipe.read_to_end(&mut buf).await;
        }
        buf
    });

    let waited = tokio::select! {
        biased;
        _ = cancel.as_mut() => {
            tree.terminate_signal().await;
            let _ = child.wait().await;
            tree.wait_for_exit().await;
            drop(tree);
            Err(AgentError::Cancelled)
        }
        result = tokio::time::timeout(PROBE_TIMEOUT, child.wait()) => match result {
            Ok(Ok(status)) => {
                // 探测进程正常退出也可能留下后台孙进程；先清理整棵树再收输出。
                tree.kill_and_wait().await;
                drop(tree);
                Ok(status)
            }
            Ok(Err(_)) => {
                tree.kill_and_wait().await;
                drop(tree);
                Err(AgentError::Config(format!("{label} 探测失败")))
            }
            Err(_) => {
                tree.terminate_signal().await;
                let _ = child.wait().await;
                tree.wait_for_exit().await;
                drop(tree);
                Err(AgentError::Config(format!(
                    "{label} 探测超时（{}）",
                    PROBE_TIMEOUT.as_secs()
                )))
            }
        },
    };
    let stdout = stdout_task.await.unwrap_or_default();
    let stderr = stderr_task.await.unwrap_or_default();
    let status = waited?;
    if !status.success() {
        return Err(AgentError::Config(format!(
            "{label} 探测退出码非零：{:?}",
            status.code()
        )));
    }
    let mut text = String::from_utf8_lossy(&stdout).into_owned();
    text.push_str(&String::from_utf8_lossy(&stderr));
    Ok(text)
}

fn ensure_flags(help: &str, required: &[&str], label: &str) -> Result<(), AgentError> {
    let missing: Vec<&str> = required
        .iter()
        .copied()
        .filter(|flag| !help.contains(flag))
        .collect();
    if missing.is_empty() {
        Ok(())
    } else {
        Err(AgentError::Config(format!(
            "{label} 缺少所需非交互参数：{}",
            missing.join(", ")
        )))
    }
}

/// 执行 driver；工作区为 cwd，env 白名单重建，stdout/stderr 不继承父进程。
///
/// 超时或取消时杀整个进程树（Unix 进程组 SIGTERM→SIGKILL；Windows Job Object terminate）。
pub async fn run_driver<C: Future<Output = ()> + Send>(
    options: &AgentOptions,
    workspace: &Path,
    prompt: &str,
    deadline: tokio::time::Instant,
    cancel: &mut Pin<Box<C>>,
) -> Result<(), AgentError> {
    let spec = match options.driver {
        AgentDriver::Pi => pi_spec(options, prompt)?,
        AgentDriver::Codex => codex_spec(options, prompt)?,
        AgentDriver::Command => command_spec(options, workspace)?,
    };

    let mut command = Command::new(&spec.program);
    command
        .args(&spec.args)
        .current_dir(workspace)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    apply_minimal_env(&mut command, options)?;
    let program_display = spec.program.display().to_string();
    let (mut child, tree) = spawn_with_tree(
        command,
        |err| AgentError::DriverUnavailable(format!("无法启动驱动 {program_display}：{err}")),
        AgentError::Internal,
    )
    .await?;

    enum Stop {
        Timeout,
        Cancelled,
    }

    let stop = async {
        tokio::select! {
            _ = tokio::time::sleep_until(deadline) => Stop::Timeout,
            _ = cancel.as_mut() => Stop::Cancelled,
        }
    };

    tokio::select! {
        status = child.wait() => {
            // 正常退出也可能留下后台孙进程；先强杀并等待整棵树退出，再清理工作区。
            tree.kill_and_wait().await;
            drop(tree);
            let status = status.map_err(AgentError::Io)?;
            if status.success() {
                Ok(())
            } else {
                Err(AgentError::DriverFailed { code: status.code() })
            }
        }
        reason = stop => {
            tree.terminate_signal().await;
            let _ = child.wait().await;
            tree.wait_for_exit().await;
            drop(tree);
            match reason {
                Stop::Timeout => Err(AgentError::Timeout),
                Stop::Cancelled => Err(AgentError::Cancelled),
            }
        }
    }
}

fn pi_spec(options: &AgentOptions, prompt: &str) -> Result<DriverSpec, AgentError> {
    let raw = options
        .driver_path
        .clone()
        .unwrap_or_else(|| PathBuf::from("pi"));
    let program = resolve_program(&raw)
        .ok_or_else(|| AgentError::Config("找不到 pi 可执行文件".to_string()))?;
    let mut args = vec![
        "-p".to_string(),
        "--mode".to_string(),
        "json".to_string(),
        "--no-session".to_string(),
        "--no-extensions".to_string(),
        "--no-mcp".to_string(),
        "--no-skills".to_string(),
        "--no-context-files".to_string(),
    ];
    args.extend(options.driver_args.iter().cloned());
    args.push("--".to_string());
    args.push(prompt.to_string());
    Ok(DriverSpec { program, args })
}

fn codex_spec(options: &AgentOptions, prompt: &str) -> Result<DriverSpec, AgentError> {
    let raw = options
        .driver_path
        .clone()
        .unwrap_or_else(|| PathBuf::from("codex"));
    let program = resolve_program(&raw)
        .ok_or_else(|| AgentError::Config("找不到 codex 可执行文件".to_string()))?;
    let mut args = vec![
        "exec".to_string(),
        "--sandbox".to_string(),
        "workspace-write".to_string(),
        "--output-schema".to_string(),
        "answer.schema.json".to_string(),
        "--output-last-message".to_string(),
        "out/answers.json".to_string(),
    ];
    args.extend(options.driver_args.iter().cloned());
    args.push(prompt.to_string());
    Ok(DriverSpec { program, args })
}

fn command_spec(options: &AgentOptions, workspace: &Path) -> Result<DriverSpec, AgentError> {
    if options.command_argv.is_empty() || options.command_argv[0].is_empty() {
        return Err(AgentError::Config(
            "driver = \"command\" 时需要非空的 agent.command.argv 模板".to_string(),
        ));
    }
    let workspace_text = workspace.to_string_lossy();
    let expand = |value: &str| value.replace("{workspace}", &workspace_text);

    let template: Vec<String> = options.command_argv.iter().map(|arg| expand(arg)).collect();
    let program_input = options
        .driver_path
        .clone()
        .unwrap_or_else(|| PathBuf::from(&template[0]));
    let program = resolve_program(&program_input)
        .ok_or_else(|| AgentError::Config("找不到 command driver 可执行文件".to_string()))?;
    // argv[0] 永远是程序本身；模板第一项只在没有 driver_path 时充当程序路径，不再传给子进程。
    let mut args: Vec<String> = template[1..].to_vec();
    args.extend(options.driver_args.iter().map(|arg| expand(arg)));
    Ok(DriverSpec { program, args })
}

pub(crate) fn resolve_program(program: &Path) -> Option<PathBuf> {
    if is_path_like(program) {
        if !is_executable_file(program) {
            return None;
        }
        return std::path::absolute(program).ok();
    }
    let path_var = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path_var) {
        if dir.as_os_str().is_empty() {
            continue;
        }
        if let Some(found) = find_in_dir(&dir, program) {
            return std::path::absolute(found).ok();
        }
    }
    None
}

fn is_path_like(program: &Path) -> bool {
    program.is_absolute()
        || program.components().any(|component| {
            matches!(
                component,
                std::path::Component::ParentDir | std::path::Component::CurDir
            )
        })
        || program.to_string_lossy().contains('/')
        || program.to_string_lossy().contains('\\')
}

#[cfg(not(windows))]
fn find_in_dir(dir: &Path, program: &Path) -> Option<PathBuf> {
    let candidate = dir.join(program);
    is_executable_file(&candidate).then_some(candidate)
}

#[cfg(windows)]
fn find_in_dir(dir: &Path, program: &Path) -> Option<PathBuf> {
    let name = program.to_string_lossy();
    let has_ext = Path::new(name.as_ref()).extension().is_some();
    let pathext = std::env::var("PATHEXT").unwrap_or_else(|_| ".EXE;.CMD;.BAT".to_string());
    let mut extensions: Vec<String> = Vec::new();
    if has_ext {
        extensions.push(String::new());
    } else {
        extensions.push(String::new());
        for ext in pathext.split(';') {
            let ext = ext.trim();
            if !ext.is_empty() {
                extensions.push(ext.to_string());
            }
        }
    }
    for ext in extensions {
        let candidate = dir.join(format!("{name}{ext}"));
        if is_executable_file(&candidate) {
            return Some(candidate);
        }
    }
    None
}

#[cfg(unix)]
fn is_executable_file(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt as _;
    std::fs::metadata(path)
        .map(|meta| meta.is_file() && meta.permissions().mode() & 0o111 != 0)
        .unwrap_or(false)
}

#[cfg(not(unix))]
fn is_executable_file(path: &Path) -> bool {
    std::fs::metadata(path)
        .map(|meta| meta.is_file())
        .unwrap_or(false)
}

/// 按白名单重建子进程环境，剥离 `XXT_*`、`CHAOXING_*` 与其他父进程变量。
pub fn apply_minimal_env(command: &mut Command, options: &AgentOptions) -> Result<(), AgentError> {
    command.env_clear();
    let allowed = [
        "PATH",
        "TEMP",
        "TMP",
        "TMPDIR",
        "HOME",
        "USERPROFILE",
        "LANG",
        "LC_ALL",
        "LC_CTYPE",
        "LC_MESSAGES",
        "LANGUAGE",
        #[cfg(windows)]
        "SYSTEMROOT",
        #[cfg(windows)]
        "SYSTEMDRIVE",
        #[cfg(windows)]
        "WINDIR",
        #[cfg(windows)]
        "PATHEXT",
    ];
    for name in allowed {
        if let Some(value) = std::env::var_os(name) {
            command.env(name, value);
        }
    }
    #[cfg(windows)]
    if std::env::var_os("TEMP").is_none() || std::env::var_os("TMP").is_none() {
        let temp = std::env::temp_dir();
        command.env("TEMP", &temp);
        command.env("TMP", &temp);
    }

    for name in &options.pass_env {
        let upper = name.to_ascii_uppercase();
        if upper.starts_with("XXT_") || upper.starts_with("CHAOXING_") {
            return Err(AgentError::Config(format!(
                "pass_env 不得透传 xxt 或平台凭据变量：{name}"
            )));
        }
        if let Some(value) = std::env::var_os(name) {
            command.env(name, value);
        }
    }
    Ok(())
}

pub(super) struct ProcessTree {
    #[cfg(unix)]
    pgid: Option<i32>,
    #[cfg(windows)]
    job: Option<win_job::JobObject>,
    #[allow(dead_code)]
    _private: (),
}

impl ProcessTree {
    #[cfg(unix)]
    fn new(pgid: Option<i32>) -> Self {
        Self { pgid, _private: () }
    }

    #[cfg(windows)]
    fn new(_pid: Option<i32>, job: win_job::JobObject) -> Self {
        Self {
            job: Some(job),
            _private: (),
        }
    }

    /// 发送终止信号/终止 Job，但不等待（调用方需先 child.wait 回收直接子进程，再 wait_for_exit）。
    pub(super) async fn terminate_signal(&self) {
        #[cfg(unix)]
        {
            if let Some(pgid) = self.pgid {
                signal_group(pgid, 15);
                tokio::time::sleep(DEFAULT_TERM_GRACE).await;
                signal_group(pgid, 9);
            }
        }
        #[cfg(windows)]
        {
            if let Some(job) = &self.job {
                job.terminate();
            }
        }
    }

    /// 正常退出后的兜底：强杀同组/同 Job 的残留孙进程并等待其退出。
    pub(super) async fn kill_and_wait(&self) {
        #[cfg(unix)]
        {
            if let Some(pgid) = self.pgid {
                signal_group(pgid, 9);
            }
        }
        #[cfg(windows)]
        {
            if let Some(job) = &self.job {
                job.terminate();
            }
        }
        self.wait_for_exit().await;
    }

    /// 有界等待整棵树退出：Windows 轮询 Job ActiveProcesses==0；Unix 轮询进程组 ESRCH。
    pub(super) async fn wait_for_exit(&self) {
        #[cfg(unix)]
        if let Some(pgid) = self.pgid {
            let began = tokio::time::Instant::now();
            while group_exists(pgid) && began.elapsed() < TREE_EXIT_TIMEOUT {
                tokio::time::sleep(TREE_EXIT_POLL_STEP).await;
            }
        }
        #[cfg(windows)]
        if let Some(job) = &self.job {
            let began = tokio::time::Instant::now();
            while matches!(job.active_processes(), Some(active) if active > 0)
                && began.elapsed() < TREE_EXIT_TIMEOUT
            {
                tokio::time::sleep(TREE_EXIT_POLL_STEP).await;
            }
        }
    }
}

impl Drop for ProcessTree {
    fn drop(&mut self) {
        #[cfg(unix)]
        if let Some(pgid) = self.pgid {
            signal_group(pgid, 9);
        }
        // Windows: JobObject 的 Drop 关闭句柄；KILL_ON_JOB_CLOSE 会终止残留子进程。
    }
}

#[cfg(unix)]
extern "C" {
    #[link_name = "kill"]
    fn sys_kill(pid: i32, sig: i32) -> i32;
}

#[cfg(target_os = "linux")]
extern "C" {
    fn getppid() -> i32;
    fn prctl(
        option: i32,
        arg2: std::ffi::c_ulong,
        arg3: std::ffi::c_ulong,
        arg4: std::ffi::c_ulong,
        arg5: std::ffi::c_ulong,
    ) -> i32;
}

#[cfg(target_os = "linux")]
fn sys_getppid() -> i32 {
    unsafe { getppid() }
}

#[cfg(target_os = "linux")]
fn sys_prctl(
    option: i32,
    arg2: std::ffi::c_ulong,
    arg3: std::ffi::c_ulong,
    arg4: std::ffi::c_ulong,
    arg5: std::ffi::c_ulong,
) -> i32 {
    unsafe { prctl(option, arg2, arg3, arg4, arg5) }
}

#[cfg(unix)]
fn signal_group(pgid: i32, signal: i32) {
    if pgid > 0 {
        // 负 pid 向整组发送信号；失败（ESRCH）说明进程组已不存在。
        unsafe {
            let _ = sys_kill(-pgid, signal);
        }
    }
}

#[cfg(unix)]
fn group_exists(pgid: i32) -> bool {
    if pgid <= 0 {
        return false;
    }
    let rc = unsafe { sys_kill(-pgid, 0) };
    if rc == 0 {
        true
    } else {
        // ESRCH(3) 表示整组已消失；其他错误保守视为仍存在，由有界超时收口。
        std::io::Error::last_os_error().raw_os_error() != Some(3)
    }
}

#[cfg(windows)]
mod win_job {
    use std::ffi::c_void;
    use std::os::windows::io::RawHandle;
    use std::ptr;

    type Handle = *mut c_void;

    const JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE: u32 = 0x0000_2000;
    const JOB_OBJECT_EXTENDED_LIMIT_INFORMATION: u32 = 9;

    #[repr(C)]
    #[derive(Default)]
    struct IoCounters {
        read_operation_count: u64,
        write_operation_count: u64,
        other_operation_count: u64,
        read_transfer_count: u64,
        write_transfer_count: u64,
        other_transfer_count: u64,
    }

    #[repr(C)]
    #[derive(Default)]
    struct BasicLimitInformation {
        per_process_user_time_limit: i64,
        per_job_user_time_limit: i64,
        limit_flags: u32,
        minimum_working_set_size: usize,
        maximum_working_set_size: usize,
        active_process_limit: u32,
        affinity: usize,
        priority_class: u32,
        scheduling_class: u32,
    }

    #[repr(C)]
    #[derive(Default)]
    struct ExtendedLimitInformation {
        basic_limit_information: BasicLimitInformation,
        io_info: IoCounters,
        process_memory_limit: usize,
        job_memory_limit: usize,
        peak_process_memory_used: usize,
        peak_job_memory_used: usize,
    }

    #[link(name = "ntdll")]
    extern "system" {
        fn NtResumeProcess(process: Handle) -> i32;
    }

    #[link(name = "kernel32")]
    extern "system" {
        fn CreateJobObjectW(attributes: *mut c_void, name: *const u16) -> Handle;
        fn SetInformationJobObject(
            job: Handle,
            info_class: u32,
            info: *const c_void,
            info_length: u32,
        ) -> i32;
        fn AssignProcessToJobObject(job: Handle, process: Handle) -> i32;
        fn TerminateJobObject(job: Handle, exit_code: u32) -> i32;
        fn QueryInformationJobObject(
            job: Handle,
            info_class: u32,
            info: *mut c_void,
            info_length: u32,
            return_length: *mut u32,
        ) -> i32;
        fn CloseHandle(handle: Handle) -> i32;
    }

    const JOB_OBJECT_BASIC_ACCOUNTING_INFORMATION: u32 = 1;

    #[repr(C)]
    #[derive(Default)]
    struct BasicAccountingInformation {
        total_user_time: i64,
        total_kernel_time: i64,
        this_period_total_user_time: i64,
        this_period_total_kernel_time: i64,
        total_page_fault_count: u32,
        total_processes: u32,
        active_processes: u32,
        total_terminated_processes: u32,
    }

    pub struct JobObject {
        handle: Handle,
    }

    // 句柄只在持有它的线程/互斥保护下使用；runner 串行持有，async 方法按 &self 等待。
    unsafe impl Send for JobObject {}
    unsafe impl Sync for JobObject {}

    pub fn resume_process(process: RawHandle) -> Result<(), String> {
        unsafe {
            let status = NtResumeProcess(process as Handle);
            if status != 0 {
                return Err(format!("NtResumeProcess 状态 0x{status:08x}"));
            }
        }
        Ok(())
    }

    impl JobObject {
        pub fn create() -> Result<Self, String> {
            unsafe {
                let handle = CreateJobObjectW(ptr::null_mut(), ptr::null());
                if handle.is_null() {
                    return Err(format!(
                        "CreateJobObjectW 失败：{}",
                        std::io::Error::last_os_error()
                    ));
                }

                let mut info = ExtendedLimitInformation::default();
                info.basic_limit_information.limit_flags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
                let ok = SetInformationJobObject(
                    handle,
                    JOB_OBJECT_EXTENDED_LIMIT_INFORMATION,
                    &info as *const _ as *const c_void,
                    std::mem::size_of::<ExtendedLimitInformation>() as u32,
                );
                if ok == 0 {
                    let err = std::io::Error::last_os_error();
                    let _ = CloseHandle(handle);
                    return Err(format!("SetInformationJobObject 失败：{err}"));
                }
                Ok(Self { handle })
            }
        }

        pub fn assign(&self, process: RawHandle) -> Result<(), String> {
            unsafe {
                if AssignProcessToJobObject(self.handle, process as Handle) == 0 {
                    return Err(format!(
                        "AssignProcessToJobObject 失败：{}",
                        std::io::Error::last_os_error()
                    ));
                }
            }
            Ok(())
        }

        pub fn terminate(&self) {
            unsafe {
                let _ = TerminateJobObject(self.handle, 1);
            }
        }

        pub fn active_processes(&self) -> Option<u32> {
            let mut info = BasicAccountingInformation::default();
            let ok = unsafe {
                QueryInformationJobObject(
                    self.handle,
                    JOB_OBJECT_BASIC_ACCOUNTING_INFORMATION,
                    &mut info as *mut _ as *mut c_void,
                    std::mem::size_of::<BasicAccountingInformation>() as u32,
                    ptr::null_mut(),
                )
            };
            (ok != 0).then_some(info.active_processes)
        }
    }

    impl Drop for JobObject {
        fn drop(&mut self) {
            unsafe {
                let _ = CloseHandle(self.handle);
            }
        }
    }
}

/// 仅用于让 `OsStr` 导入在非 Windows 平台保持使用痕迹（路径展示用）。
#[allow(dead_code)]
fn _os_str_len(value: &OsStr) -> usize {
    value.len()
}
