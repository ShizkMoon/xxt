//! Solver 链（设计 §5.2）：按配置顺序尝试 `agent` / `http:<name>` / `command:<name>`；
//! `builtin:<name>` 在 v1 无实现，配置出现即报明确配置错误。
//!
//! - `agent`：不自动解，链路到此（或走尽）即停在 `agent`，交由 Agent / 人。
//! - `http:<name>`：POST `xxt.solver-request/v1`，资产 base64 内联（总量 ≤ 1 MiB），
//!   读 `xxt.solver-answer/v1`；配置了密钥时带 `Authorization: Bearer <secret>`；非回环
//!   地址必须是 HTTPS（构造时拒绝明文 HTTP），超时 ≤ 20 s，不跟随重定向。
//! - `command:<name>`：无 shell 直接执行 argv，stdin 收 `xxt.solver-request/v1`（资产给
//!   本机 CAS 路径与 sha），stdout 读 `xxt.solver-answer/v1`，有超时与输出字节上限。
//!
//! 答案只在内存里经过（[`SolveOutcome`] 的 `Debug` 打码）；本模块不接触数据库，也不写日志，
//! 因此答案不会落库。challenge 的 `attempts` 与状态迁移由 challenge 层 / packs 负责。

use std::collections::BTreeMap;
use std::fmt;
use std::io::{Read as _, Write as _};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use base64::Engine as _;
use reqwest::header::{ACCEPT, AUTHORIZATION, CONTENT_TYPE};
use serde_json::Value;
use url::{Host, Url};

use xxt_core::contract::v2::{SolverAnswer, SolverAsset, SolverRequest, SolverRequestVersion};

use crate::kernel::cas::Cas;
use crate::kernel::challenge::Challenge;
use crate::kernel::config::{
    CommandSolverConfig, Config, HttpSolverConfig, SolverConfig, MAX_COMMAND_SOLVER_OUTPUT_BYTES,
    MAX_COMMAND_SOLVER_TIMEOUT_MS, MAX_HTTP_SOLVER_TIMEOUT_MS,
};
use crate::kernel::error::{ErrorCode, KernelError, NextStep};

/// HTTP Solver 单次内联资产的 base64 总量上限：1 MiB。
pub const MAX_INLINE_ASSET_BASE64_BYTES: usize = 1024 * 1024;
/// 本地附加的响应体上限：防止异常 Solver 返回超大 JSON 占满内存。
pub const MAX_SOLVER_RESPONSE_BYTES: usize = 1024 * 1024;

/// Solver 链构造失败（配置错误，不是一次策略失败）。
#[derive(Debug, thiserror::Error)]
pub enum SolverError {
    #[error("Solver 配置错误：{0}")]
    Config(String),
    #[error("Solver URL 不安全（非回环地址必须使用 https）：{0}")]
    InsecureUrl(String),
    #[error("Solver HTTP 客户端初始化失败：{0}")]
    Client(String),
}

impl From<SolverError> for KernelError {
    fn from(err: SolverError) -> Self {
        match err {
            SolverError::Config(message) => KernelError::new(ErrorCode::ConfigInvalid, message)
                .with_next(NextStep::Fix {
                    hint: "修正 config.toml 的 [solver] 配置后重试".to_string(),
                }),
            SolverError::InsecureUrl(url) => KernelError::new(
                ErrorCode::ConfigInvalid,
                format!("Solver URL 不安全（非回环地址必须使用 https）：{url}"),
            )
            .with_next(NextStep::Fix {
                hint: "把 solver.http URL 改为 https 或回环地址".to_string(),
            }),
            SolverError::Client(message) => {
                KernelError::internal(format!("Solver HTTP 客户端初始化失败：{message}"))
            }
        }
    }
}

/// 一次策略失败的原因（不含答案、密钥或请求体）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SolverAttemptFailure {
    pub strategy: String,
    pub reason: String,
}

/// 链路结果。
#[derive(Clone, PartialEq)]
pub enum SolveOutcome {
    /// 某策略给出了答案；`failures` 是此前失败的策略。
    Answered {
        strategy: String,
        answer: SolverAnswer,
        failures: Vec<SolverAttemptFailure>,
    },
    /// 链路走尽或遇到 `agent`：不自动解，交给 Agent / 人。
    Agent { failures: Vec<SolverAttemptFailure> },
}

impl fmt::Debug for SolveOutcome {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            SolveOutcome::Answered {
                strategy, failures, ..
            } => f
                .debug_struct("Answered")
                .field("strategy", strategy)
                .field("answer", &"<redacted>")
                .field("failures", failures)
                .finish(),
            SolveOutcome::Agent { failures } => {
                f.debug_struct("Agent").field("failures", failures).finish()
            }
        }
    }
}

impl SolveOutcome {
    pub fn answer(&self) -> Option<&SolverAnswer> {
        match self {
            SolveOutcome::Answered { answer, .. } => Some(answer),
            SolveOutcome::Agent { .. } => None,
        }
    }

    pub fn into_answer(self) -> Option<SolverAnswer> {
        match self {
            SolveOutcome::Answered { answer, .. } => Some(answer),
            SolveOutcome::Agent { .. } => None,
        }
    }

    pub fn failures(&self) -> &[SolverAttemptFailure] {
        match self {
            SolveOutcome::Answered { failures, .. } | SolveOutcome::Agent { failures } => failures,
        }
    }
}

#[derive(Debug, Clone)]
enum Strategy {
    Agent,
    Http(String),
    Command(String),
}

/// 解析好的 Solver 链。构造时做完全部配置校验（引用存在、URL 安全、超时上限、内置策略），
/// 运行期按顺序尝试。
pub struct SolverChain {
    strategies: Vec<Strategy>,
    http: BTreeMap<String, HttpSolverConfig>,
    command: BTreeMap<String, CommandSolverConfig>,
    client: reqwest::Client,
}

impl fmt::Debug for SolverChain {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SolverChain")
            .field("strategies", &self.strategy_names())
            .finish_non_exhaustive()
    }
}

impl SolverChain {
    /// 从全局配置构造（等价于 `from_config(&config.solver)`）。
    pub fn from_global_config(config: &Config) -> Result<Self, SolverError> {
        Self::from_config(&config.solver)
    }

    /// 校验并构造 Solver 链。`builtin:<name>` 在 v1 明确报配置错误，不静默成功。
    pub fn from_config(config: &SolverConfig) -> Result<Self, SolverError> {
        if config.chain.is_empty() {
            return Err(SolverError::Config(
                "solver.chain 不能为空（默认 [\"agent\"]）".to_string(),
            ));
        }
        validate_http_configs(&config.http)?;
        validate_command_configs(&config.command)?;

        let mut strategies = Vec::with_capacity(config.chain.len());
        for (index, entry) in config.chain.iter().enumerate() {
            let path = format!("solver.chain.{index}");
            if entry == "agent" {
                strategies.push(Strategy::Agent);
                continue;
            }
            if let Some(name) = entry.strip_prefix("http:") {
                if !valid_name(name) {
                    return Err(SolverError::Config(format!(
                        "{path} 的 http 策略名不合法：{name:?}"
                    )));
                }
                if !config.http.contains_key(name) {
                    return Err(SolverError::Config(format!(
                        "{path} 引用了未定义的 [solver.http.{name}]"
                    )));
                }
                strategies.push(Strategy::Http(name.to_string()));
                continue;
            }
            if let Some(name) = entry.strip_prefix("command:") {
                if !valid_name(name) {
                    return Err(SolverError::Config(format!(
                        "{path} 的 command 策略名不合法：{name:?}"
                    )));
                }
                if !config.command.contains_key(name) {
                    return Err(SolverError::Config(format!(
                        "{path} 引用了未定义的 [solver.command.{name}]"
                    )));
                }
                strategies.push(Strategy::Command(name.to_string()));
                continue;
            }
            if let Some(name) = entry.strip_prefix("builtin:") {
                return Err(SolverError::Config(format!(
                    "{path} 使用 builtin:{name}，但 v1 不内置模型或算法；请改为 http:<name> / command:<name> / agent"
                )));
            }
            return Err(SolverError::Config(format!(
                "{path} 是未知策略 {entry:?}（可用 agent / http:<name> / command:<name>）"
            )));
        }

        // rustls-no-provider：启动时装入 ring 默认 provider；重复安装忽略（已有 provider）。
        #[allow(deprecated)]
        let _ = rustls::crypto::ring::default_provider().install_default();
        let client = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .map_err(|err| SolverError::Client(err.to_string()))?;
        Ok(Self {
            strategies,
            http: config.http.clone(),
            command: config.command.clone(),
            client,
        })
    }

    /// 配置顺序的策略名列表（如 `["http:vision", "agent"]`）。
    pub fn strategy_names(&self) -> Vec<String> {
        self.strategies
            .iter()
            .map(|strategy| match strategy {
                Strategy::Agent => "agent".to_string(),
                Strategy::Http(name) => format!("http:{name}"),
                Strategy::Command(name) => format!("command:{name}"),
            })
            .collect()
    }

    /// 按配置顺序尝试。策略失败记入 `failures` 并继续；遇到 `agent` 或全部失败即返回
    /// [`SolveOutcome::Agent`]。答案只在内存中。
    pub async fn solve(&self, challenge: &Challenge, cas: &Cas) -> SolveOutcome {
        let mut failures = Vec::new();
        for strategy in &self.strategies {
            match strategy {
                Strategy::Agent => {
                    return SolveOutcome::Agent { failures };
                }
                Strategy::Http(name) => match self.solve_http(name, challenge, cas).await {
                    Ok(answer) => {
                        return SolveOutcome::Answered {
                            strategy: format!("http:{name}"),
                            answer,
                            failures,
                        };
                    }
                    Err(reason) => failures.push(SolverAttemptFailure {
                        strategy: format!("http:{name}"),
                        reason,
                    }),
                },
                Strategy::Command(name) => {
                    let result = self.solve_command(name, challenge, cas).await;
                    match result {
                        Ok(answer) => {
                            return SolveOutcome::Answered {
                                strategy: format!("command:{name}"),
                                answer,
                                failures,
                            };
                        }
                        Err(reason) => failures.push(SolverAttemptFailure {
                            strategy: format!("command:{name}"),
                            reason,
                        }),
                    }
                }
            }
        }
        SolveOutcome::Agent { failures }
    }

    async fn solve_http(
        &self,
        name: &str,
        challenge: &Challenge,
        cas: &Cas,
    ) -> Result<SolverAnswer, String> {
        let config = self
            .http
            .get(name)
            .ok_or_else(|| format!("未定义 [solver.http.{name}]"))?;
        let request = build_request(challenge, cas, AssetMode::Http)?;
        let body =
            serde_json::to_vec(&request).map_err(|err| format!("序列化 Solver 请求失败：{err}"))?;

        let authorization = load_bearer_token(config)?;
        let timeout = Duration::from_millis(config.timeout_ms);
        let mut builder = self
            .client
            .post(&config.url)
            .header(CONTENT_TYPE, "application/json")
            .header(ACCEPT, "application/json")
            .timeout(timeout)
            .body(body);
        if let Some(value) = authorization {
            builder = builder.header(AUTHORIZATION, value);
        }

        let exchange = async {
            let mut response = builder.send().await.map_err(|err| {
                if err.is_timeout() {
                    format!("HTTP Solver 超时（{} ms）", config.timeout_ms)
                } else {
                    format!("HTTP Solver 请求失败：{err}")
                }
            })?;
            let status = response.status();
            if !status.is_success() {
                return Err(format!("HTTP Solver 返回状态 {}", status.as_u16()));
            }
            let mut bytes = Vec::new();
            while let Some(chunk) = response.chunk().await.map_err(|err| {
                if err.is_timeout() {
                    format!("HTTP Solver 超时（{} ms）", config.timeout_ms)
                } else {
                    format!("读取 HTTP Solver 响应失败：{err}")
                }
            })? {
                if bytes.len().saturating_add(chunk.len()) > MAX_SOLVER_RESPONSE_BYTES {
                    return Err(format!(
                        "HTTP Solver 响应超过 {MAX_SOLVER_RESPONSE_BYTES} 字节上限"
                    ));
                }
                bytes.extend_from_slice(&chunk);
            }
            Ok::<Vec<u8>, String>(bytes)
        };
        let body = tokio::time::timeout(timeout, exchange)
            .await
            .map_err(|_| format!("HTTP Solver 超时（{} ms）", config.timeout_ms))??;
        let answer: SolverAnswer = serde_json::from_slice(&body)
            .map_err(|err| format!("HTTP Solver 响应不符合 xxt.solver-answer/v1：{err}"))?;
        validate_answer(&answer, challenge)?;
        Ok(answer)
    }

    async fn solve_command(
        &self,
        name: &str,
        challenge: &Challenge,
        cas: &Cas,
    ) -> Result<SolverAnswer, String> {
        let config = self
            .command
            .get(name)
            .cloned()
            .ok_or_else(|| format!("未定义 [solver.command.{name}]"))?;
        let cas = cas.clone();
        let challenge = challenge.clone();
        tokio::task::spawn_blocking(move || run_command_solver(&config, &challenge, &cas))
            .await
            .map_err(|err| format!("命令 Solver 执行任务失败：{err}"))?
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AssetMode {
    Http,
    Command,
}

/// 构造 `xxt.solver-request/v1`。HTTP 模式读 CAS 字节并 base64 内联（总量 ≤ 1 MiB）；
/// 命令模式只给本机 CAS 路径与 sha / mime / bytes，不读字节、不内联。
fn build_request(
    challenge: &Challenge,
    cas: &Cas,
    mode: AssetMode,
) -> Result<SolverRequest, String> {
    let mut assets = Vec::with_capacity(challenge.payload.assets.len());
    let mut inline_total = 0usize;
    for asset in &challenge.payload.assets {
        let blob = cas
            .verify(challenge.profile_id, &asset.sha256)
            .map_err(|err| format!("挑战资产 {} 不可用：{err}", asset.sha256))?;
        let mime = if asset.mime.is_empty() {
            blob.mime.clone()
        } else {
            asset.mime.clone()
        };
        match mode {
            AssetMode::Http => {
                let bytes = std::fs::read(&blob.path)
                    .map_err(|err| format!("读取挑战资产 {} 失败：{err}", asset.sha256))?;
                let encoded = base64::engine::general_purpose::STANDARD.encode(&bytes);
                inline_total = inline_total.saturating_add(encoded.len());
                if inline_total > MAX_INLINE_ASSET_BASE64_BYTES {
                    return Err(format!(
                        "内联资产 base64 总量超过 {MAX_INLINE_ASSET_BASE64_BYTES} 字节上限"
                    ));
                }
                assets.push(SolverAsset {
                    role: asset.role.clone(),
                    sha256: asset.sha256.clone(),
                    mime,
                    bytes: blob.bytes,
                    data: Some(encoded),
                    path: None,
                });
            }
            AssetMode::Command => {
                assets.push(SolverAsset {
                    role: asset.role.clone(),
                    sha256: asset.sha256.clone(),
                    mime,
                    bytes: blob.bytes,
                    data: None,
                    path: Some(blob.path.display().to_string()),
                });
            }
        }
    }
    Ok(SolverRequest {
        schema_version: SolverRequestVersion,
        challenge_id: challenge.id.clone(),
        purpose: challenge.purpose,
        kind: challenge.kind.clone(),
        scope: challenge.scope.clone(),
        prompt: challenge.payload.prompt.clone(),
        context: challenge.payload.context.clone(),
        expires_at: challenge.expires_at,
        assets,
    })
}

fn load_bearer_token(
    config: &HttpSolverConfig,
) -> Result<Option<reqwest::header::HeaderValue>, String> {
    let Some(secret_ref) = config.secret() else {
        if config.secret_file.is_some() || config.secret_env.is_some() {
            return Err("Solver 密钥引用配置不合法".to_string());
        }
        return Ok(None);
    };
    let secret: crate::kernel::config::Secret = secret_ref
        .load()
        .map_err(|err| format!("Solver 密钥不可用：{err}"))?;
    let raw = std::str::from_utf8(secret.expose())
        .map_err(|_| "Solver 密钥不是合法 UTF-8".to_string())?;
    let token = raw.trim_end_matches(['\r', '\n']);
    if token.is_empty() {
        return Err("Solver 密钥为空".to_string());
    }
    let value = reqwest::header::HeaderValue::from_str(&format!("Bearer {token}"))
        .map_err(|_| "Solver 密钥不能用于 Authorization 头".to_string())?;
    Ok(Some(value))
}

fn validate_answer(answer: &SolverAnswer, challenge: &Challenge) -> Result<(), String> {
    if answer.challenge_id != challenge.id {
        return Err("Solver 答案的 challenge_id 与请求不一致".to_string());
    }
    if !is_nonempty_answer(&answer.answer) {
        return Err("Solver 返回了空答案".to_string());
    }
    Ok(())
}

fn is_nonempty_answer(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::String(text) => !text.trim().is_empty(),
        Value::Array(items) => !items.is_empty(),
        Value::Object(map) => !map.is_empty(),
        _ => true,
    }
}

fn run_command_solver(
    config: &CommandSolverConfig,
    challenge: &Challenge,
    cas: &Cas,
) -> Result<SolverAnswer, String> {
    let request = build_request(challenge, cas, AssetMode::Command)?;
    let mut input =
        serde_json::to_vec(&request).map_err(|err| format!("序列化 Solver 请求失败：{err}"))?;
    input.push(b'\n');
    if config.argv.is_empty() || config.argv[0].is_empty() {
        return Err("命令 Solver 的 argv 为空".to_string());
    }

    let mut command = Command::new(&config.argv[0]);
    command
        .args(&config.argv[1..])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    let mut child = command
        .spawn()
        .map_err(|err| format!("命令 Solver 启动失败：{err}"))?;
    let stdin = child
        .stdin
        .take()
        .ok_or_else(|| "命令 Solver 缺少 stdin 管道".to_string())?;
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| "命令 Solver 缺少 stdout 管道".to_string())?;

    let writer = std::thread::spawn(move || {
        let mut stdin = stdin;
        let _ = stdin.write_all(&input);
        let _ = stdin.flush();
    });
    let limit = usize::try_from(config.max_output_bytes).unwrap_or(usize::MAX);
    let reader = std::thread::spawn(move || -> (Vec<u8>, bool, std::io::Result<()>) {
        let mut stdout = stdout;
        let mut buffer = [0u8; 8192];
        let mut out = Vec::new();
        let mut total = 0usize;
        let mut exceeded = false;
        loop {
            match stdout.read(&mut buffer) {
                Ok(0) => break,
                Ok(read) => {
                    total = total.saturating_add(read);
                    if total > limit {
                        exceeded = true;
                    }
                    if out.len() < limit {
                        let take = (limit - out.len()).min(read);
                        out.extend_from_slice(&buffer[..take]);
                    }
                }
                Err(err) => return (out, exceeded, Err(err)),
            }
        }
        (out, exceeded, Ok(()))
    });

    let deadline = Instant::now() + Duration::from_millis(config.timeout_ms);
    let exit_status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break Some(status),
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    break None;
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            Err(err) => {
                let _ = child.kill();
                let _ = child.wait();
                drop(writer);
                drop(reader);
                return Err(format!("等待命令 Solver 失败：{err}"));
            }
        }
    };
    let Some(status) = exit_status else {
        // 子进程可能又派生了占用 stdout 的孙进程；超时立即返回，不等待管道 EOF。
        drop(writer);
        drop(reader);
        return Err(format!("命令 Solver 超时（{} ms）", config.timeout_ms));
    };
    let _ = writer.join();
    let (out, exceeded, read_result) = reader
        .join()
        .map_err(|_| "命令 Solver 输出读取线程失败".to_string())?;
    if !status.success() {
        return Err(format!(
            "命令 Solver 退出码非零：{}",
            status
                .code()
                .map_or_else(|| "signal".to_string(), |code| code.to_string())
        ));
    }
    read_result.map_err(|err| format!("读取命令 Solver 输出失败：{err}"))?;
    if exceeded {
        return Err(format!(
            "命令 Solver 输出超过 {} 字节上限",
            config.max_output_bytes
        ));
    }
    let answer: SolverAnswer = serde_json::from_slice(&out)
        .map_err(|err| format!("命令 Solver 输出不符合 xxt.solver-answer/v1：{err}"))?;
    validate_answer(&answer, challenge)?;
    Ok(answer)
}

fn validate_http_configs(http: &BTreeMap<String, HttpSolverConfig>) -> Result<(), SolverError> {
    for (name, config) in http {
        let path = format!("solver.http.{name}");
        if !valid_name(name) {
            return Err(SolverError::Config(format!("{path}.name 不合法：{name:?}")));
        }
        validate_url(&format!("{path}.url"), &config.url)?;
        if config.timeout_ms == 0 || config.timeout_ms > MAX_HTTP_SOLVER_TIMEOUT_MS {
            return Err(SolverError::Config(format!(
                "{path}.timeout_ms 必须在 1–{MAX_HTTP_SOLVER_TIMEOUT_MS} 之间，收到 {}",
                config.timeout_ms
            )));
        }
        if config.secret_file.is_some() && config.secret_env.is_some() {
            return Err(SolverError::Config(format!(
                "{path} 的 secret_file 与 secret_env 只能配置一个"
            )));
        }
        if config
            .secret_file
            .as_deref()
            .is_some_and(|file| file.as_os_str().is_empty())
        {
            return Err(SolverError::Config(format!("{path}.secret_file 不能为空")));
        }
        if let Some(name) = &config.secret_env {
            if !valid_env_name(name) {
                return Err(SolverError::Config(format!(
                    "{path}.secret_env 不是合法的环境变量名：{name:?}"
                )));
            }
        }
    }
    Ok(())
}

fn validate_command_configs(
    command: &BTreeMap<String, CommandSolverConfig>,
) -> Result<(), SolverError> {
    for (name, config) in command {
        let path = format!("solver.command.{name}");
        if !valid_name(name) {
            return Err(SolverError::Config(format!("{path}.name 不合法：{name:?}")));
        }
        if config.argv.is_empty() || config.argv[0].is_empty() {
            return Err(SolverError::Config(format!(
                "{path}.argv 不能为空且 argv[0] 必须给出程序路径"
            )));
        }
        if config.timeout_ms == 0 || config.timeout_ms > MAX_COMMAND_SOLVER_TIMEOUT_MS {
            return Err(SolverError::Config(format!(
                "{path}.timeout_ms 必须在 1–{MAX_COMMAND_SOLVER_TIMEOUT_MS} 之间，收到 {}",
                config.timeout_ms
            )));
        }
        if config.max_output_bytes == 0 || config.max_output_bytes > MAX_COMMAND_SOLVER_OUTPUT_BYTES
        {
            return Err(SolverError::Config(format!(
                "{path}.max_output_bytes 必须在 1–{MAX_COMMAND_SOLVER_OUTPUT_BYTES} 之间，收到 {}",
                config.max_output_bytes
            )));
        }
    }
    Ok(())
}

fn validate_url(path: &str, raw: &str) -> Result<(), SolverError> {
    let url = Url::parse(raw)
        .map_err(|err| SolverError::Config(format!("{path} 不是合法 URL：{err}")))?;
    if !matches!(url.scheme(), "http" | "https") {
        return Err(SolverError::Config(format!(
            "{path} 只支持 http / https，收到 {:?}",
            url.scheme()
        )));
    }
    let Some(host) = url.host() else {
        return Err(SolverError::Config(format!("{path} 缺少主机名")));
    };
    if url.scheme() == "http" && !is_loopback(host) {
        return Err(SolverError::InsecureUrl(raw.to_string()));
    }
    Ok(())
}

fn is_loopback(host: Host<&str>) -> bool {
    match host {
        Host::Domain(domain) => domain.eq_ignore_ascii_case("localhost"),
        Host::Ipv4(ip) => ip.is_loopback(),
        Host::Ipv6(ip) => ip.is_loopback(),
    }
}

fn valid_name(raw: &str) -> bool {
    if raw.is_empty() || raw.len() > 64 {
        return false;
    }
    let mut bytes = raw.bytes();
    match bytes.next() {
        Some(first) if first.is_ascii_alphanumeric() => {}
        _ => return false,
    }
    bytes.all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'))
}

fn valid_env_name(raw: &str) -> bool {
    let mut chars = raw.chars();
    match chars.next() {
        Some(first) if first.is_ascii_alphabetic() || first == '_' => {}
        _ => return false,
    }
    chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

/// 仅测试用：与 `Cas` 配套的唯一 profile scope，结束后清理 `assets/` 与 `staging/`。
#[cfg(test)]
struct CasScope {
    cas: Cas,
    profile_id: i64,
}

#[cfg(test)]
impl CasScope {
    fn new() -> Self {
        use std::sync::atomic::AtomicI64 as ScopeCounter;
        static NEXT_SCOPE: ScopeCounter = ScopeCounter::new(0);
        let profile_id = 7_000_000
            + (i64::from(std::process::id() % 1000)) * 1000
            + NEXT_SCOPE.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        Self {
            cas: Cas::new(crate::kernel::temp::TempRoot::new()),
            profile_id,
        }
    }

    fn assets_dir(&self) -> std::path::PathBuf {
        self.cas
            .temp()
            .root()
            .join("assets")
            .join(self.profile_id.to_string())
    }

    fn staging_dir(&self) -> std::path::PathBuf {
        self.cas
            .temp()
            .root()
            .join("staging")
            .join(self.profile_id.to_string())
    }
}

#[cfg(test)]
impl Drop for CasScope {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(self.assets_dir());
        let _ = std::fs::remove_dir_all(self.staging_dir());
    }
}

#[cfg(test)]
fn dummy_challenge(id: &str, assets: Vec<xxt_core::contract::v2::ChallengeAsset>) -> Challenge {
    Challenge {
        id: id.to_string(),
        profile_id: Some(1),
        run_id: None,
        purpose: xxt_core::contract::v2::ChallengePurpose::Platform,
        kind: "image".to_string(),
        scope: "endpoint:mooc1/x".to_string(),
        state: xxt_core::contract::v2::ChallengeState::Pending,
        payload: xxt_core::contract::v2::ChallengePayload {
            prompt: Some("请输入图中文字".to_string()),
            context: None,
            assets,
        },
        solver: String::new(),
        attempts: 0,
        expires_at: 1_900,
        lease_until: None,
        created_at: 1_000,
        consumed_at: None,
        failed_at: None,
    }
}

#[cfg(test)]
fn challenge_for_profile(
    profile_id: i64,
    id: &str,
    assets: Vec<xxt_core::contract::v2::ChallengeAsset>,
) -> Challenge {
    let mut challenge = dummy_challenge(id, assets);
    challenge.profile_id = Some(profile_id);
    challenge
}

#[cfg(test)]
mod tests {
    use std::net::{SocketAddr, TcpListener};
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicU32, Ordering};
    use std::sync::{Arc, Mutex};
    use std::thread;

    use xxt_core::contract::v2::ChallengePurpose;

    use super::*;

    static NEXT: AtomicU32 = AtomicU32::new(0);

    struct Scratch {
        dir: PathBuf,
        db_path: PathBuf,
        key_path: PathBuf,
    }

    impl Scratch {
        fn new(tag: &str) -> Self {
            let dir = std::env::temp_dir().join(format!(
                "xxt-kernel-solver-test-{}-{}-{}",
                std::process::id(),
                tag,
                NEXT.fetch_add(1, Ordering::SeqCst)
            ));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            Self {
                db_path: dir.join("xxt.db"),
                key_path: dir.join("master.key"),
                dir,
            }
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    fn http_config(
        name: &str,
        url: String,
        timeout_ms: u64,
        secret_file: Option<PathBuf>,
    ) -> (String, HttpSolverConfig) {
        (
            name.to_string(),
            HttpSolverConfig {
                url,
                timeout_ms,
                secret_file,
                secret_env: None,
            },
        )
    }

    fn command_config(
        name: &str,
        argv: Vec<String>,
        timeout_ms: u64,
        max_output_bytes: u64,
    ) -> (String, CommandSolverConfig) {
        (
            name.to_string(),
            CommandSolverConfig {
                argv,
                timeout_ms,
                max_output_bytes,
            },
        )
    }

    struct MockServer {
        url: String,
        captured: Arc<Mutex<Option<Vec<u8>>>>,
    }

    fn spawn_mock_server(status: u16, body: String, delay: Duration) -> MockServer {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr: SocketAddr = listener.local_addr().unwrap();
        let captured = Arc::new(Mutex::new(None));
        let captured_slot = Arc::clone(&captured);
        thread::spawn(move || {
            if let Ok((mut stream, _)) = listener.accept() {
                let request = read_request(&mut stream);
                *captured_slot.lock().unwrap() = Some(request);
                if !delay.is_zero() {
                    thread::sleep(delay);
                }
                let reason = match status {
                    200 => "OK",
                    500 => "Internal Server Error",
                    _ => "Error",
                };
                let response = format!(
                    "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(response.as_bytes());
                let _ = stream.flush();
            }
        });
        MockServer {
            url: format!("http://{addr}/solve"),
            captured,
        }
    }

    fn read_request(stream: &mut std::net::TcpStream) -> Vec<u8> {
        let mut data = Vec::new();
        let mut buffer = [0u8; 4096];
        loop {
            let read = match stream.read(&mut buffer) {
                Ok(0) => break,
                Ok(read) => read,
                Err(_) => break,
            };
            data.extend_from_slice(&buffer[..read]);
            if let Some(pos) = data.windows(4).position(|window| window == b"\r\n\r\n") {
                let header_end = pos + 4;
                let headers = String::from_utf8_lossy(&data[..header_end]);
                let content_length = headers
                    .lines()
                    .find_map(|line| {
                        line.to_ascii_lowercase()
                            .strip_prefix("content-length:")
                            .and_then(|value| value.trim().parse::<usize>().ok())
                    })
                    .unwrap_or(0);
                while data.len() < header_end + content_length {
                    match stream.read(&mut buffer) {
                        Ok(0) => break,
                        Ok(read) => data.extend_from_slice(&buffer[..read]),
                        Err(_) => break,
                    }
                }
                break;
            }
        }
        data
    }

    fn split_request(raw: &[u8]) -> (String, String) {
        let pos = raw
            .windows(4)
            .position(|window| window == b"\r\n\r\n")
            .expect("HTTP 请求头");
        let headers = String::from_utf8_lossy(&raw[..pos]).to_string();
        let body = String::from_utf8_lossy(&raw[pos + 4..]).to_string();
        (headers, body)
    }

    fn answer_json(challenge_id: &str, answer: &str) -> String {
        serde_json::json!({
            "schema_version": "xxt.solver-answer/v1",
            "challenge_id": challenge_id,
            "answer": answer,
        })
        .to_string()
    }

    fn script(dir: &Path, name: &str, unix_body: &str, windows_body: &str) -> Vec<String> {
        #[cfg(windows)]
        {
            let _ = unix_body;
            let path = dir.join(format!("{name}.cmd"));
            std::fs::write(&path, format!("@echo off\r\n{windows_body}\r\n")).unwrap();
            vec![
                "cmd".to_string(),
                "/C".to_string(),
                path.display().to_string(),
            ]
        }
        #[cfg(not(windows))]
        {
            let _ = windows_body;
            use std::os::unix::fs::PermissionsExt as _;
            let path = dir.join(name);
            std::fs::write(&path, format!("#!/bin/sh\n{unix_body}\n")).unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
            vec![path.display().to_string()]
        }
    }

    fn success_script(dir: &Path, name: &str, answer: &str) -> Vec<String> {
        let json = answer_json("c-1", answer);
        let escaped_unix = json.replace('\'', "'\\''");
        script(
            dir,
            name,
            &format!("printf '%s\\n' '{escaped_unix}'"),
            &format!("echo {json}"),
        )
    }

    fn failing_script(dir: &Path, name: &str) -> Vec<String> {
        script(dir, name, "exit 1", "exit /b 1")
    }

    fn slow_script(dir: &Path, name: &str) -> Vec<String> {
        script(dir, name, "sleep 1", "ping -n 2 127.0.0.1 >nul")
    }

    #[tokio::test]
    async fn default_agent_chain_does_not_auto_solve() {
        let chain = SolverChain::from_config(&SolverConfig::default()).unwrap();
        assert_eq!(chain.strategy_names(), vec!["agent"]);
        let scope = CasScope::new();
        let outcome = chain
            .solve(&dummy_challenge("c-1", Vec::new()), &scope.cas)
            .await;
        assert!(matches!(outcome, SolveOutcome::Agent { .. }));
        assert!(outcome.answer().is_none());
        assert!(outcome.failures().is_empty());
    }

    #[tokio::test]
    async fn http_solver_success_sends_contract_and_bearer_without_storing_answer() {
        let scratch = Scratch::new("http-success");
        let scope = CasScope::new();
        let secret_file = scratch.dir.join("solver.secret");
        std::fs::write(&secret_file, b"solver-secret-value\n").unwrap();

        let image = b"challenge-image-bytes";
        let outcome = scope
            .cas
            .put_bytes(Some(scope.profile_id), image, None)
            .unwrap();
        let blob_sha = outcome.blob.sha256.clone();
        let asset = xxt_core::contract::v2::ChallengeAsset {
            sha256: outcome.blob.sha256.clone(),
            mime: outcome.blob.mime.clone(),
            bytes: outcome.blob.bytes,
            role: Some("image".to_string()),
        };
        let answer_token = "ANSWER-NOT-STORED-9f3a";
        let server = spawn_mock_server(200, answer_json("c-1", answer_token), Duration::ZERO);
        let (name, http) = http_config(
            "vision",
            server.url.clone(),
            2_000,
            Some(secret_file.clone()),
        );
        let config = SolverConfig {
            chain: vec!["http:vision".to_string(), "agent".to_string()],
            http: BTreeMap::from([(name, http)]),
            command: BTreeMap::new(),
        };
        let chain = SolverChain::from_config(&config).unwrap();
        let challenge = challenge_for_profile(scope.profile_id, "c-1", vec![asset]);
        let outcome = chain.solve(&challenge, &scope.cas).await;
        let SolveOutcome::Answered {
            strategy, answer, ..
        } = &outcome
        else {
            panic!("期望 Answered，收到 {outcome:?}");
        };
        assert_eq!(strategy, "http:vision");
        assert_eq!(answer.answer, serde_json::json!(answer_token));
        assert!(
            !format!("{outcome:?}").contains(answer_token),
            "Debug 不得泄露答案"
        );

        let raw = server
            .captured
            .lock()
            .unwrap()
            .clone()
            .expect("mock 收到请求");
        let (headers, body) = split_request(&raw);
        assert!(
            headers
                .to_ascii_lowercase()
                .contains("authorization: bearer solver-secret-value"),
            "缺 Bearer 密钥：{headers}"
        );
        assert!(!headers.contains("solver-secret-value\n"));
        let request: SolverRequest = serde_json::from_str(&body).unwrap();
        assert_eq!(request.schema_version, SolverRequestVersion);
        assert_eq!(request.challenge_id, "c-1");
        assert_eq!(request.purpose, ChallengePurpose::Platform);
        assert_eq!(request.kind, "image");
        assert_eq!(request.expires_at, 1_900);
        assert_eq!(request.assets.len(), 1);
        assert_eq!(
            request.assets[0].data.as_deref(),
            Some(
                base64::engine::general_purpose::STANDARD
                    .encode(image)
                    .as_str()
            )
        );
        assert_eq!(request.assets[0].path, None);
        assert_eq!(request.assets[0].sha256, blob_sha);
    }

    #[tokio::test]
    async fn http_failure_falls_through_to_command_success() {
        let scratch = Scratch::new("fallback");
        let scope = CasScope::new();
        let server = spawn_mock_server(500, "{\"error\":\"boom\"}".to_string(), Duration::ZERO);
        let (http_name, http) = http_config("broken", server.url.clone(), 1_000, None);
        let argv = success_script(&scratch.dir, "ok", "7gH2");
        let (command_name, command) = command_config("ok", argv, 2_000, 64 * 1024);
        let config = SolverConfig {
            chain: vec![
                "http:broken".to_string(),
                "command:ok".to_string(),
                "agent".to_string(),
            ],
            http: BTreeMap::from([(http_name, http)]),
            command: BTreeMap::from([(command_name, command)]),
        };
        let chain = SolverChain::from_config(&config).unwrap();
        let challenge = dummy_challenge("c-1", Vec::new());
        let outcome = chain.solve(&challenge, &scope.cas).await;
        let SolveOutcome::Answered {
            strategy,
            answer,
            failures,
        } = &outcome
        else {
            panic!("期望 Answered，收到 {outcome:?}");
        };
        assert_eq!(strategy, "command:ok");
        assert_eq!(answer.answer, serde_json::json!("7gH2"));
        assert_eq!(failures.len(), 1);
        assert_eq!(failures[0].strategy, "http:broken");
        assert!(failures[0].reason.contains("500"));
    }

    #[tokio::test]
    async fn command_failure_and_timeout_exhaust_chain_to_agent() {
        let scratch = Scratch::new("command-fail");
        let scope = CasScope::new();
        let argv_fail = failing_script(&scratch.dir, "fail");
        let argv_slow = slow_script(&scratch.dir, "slow");
        let config = SolverConfig {
            chain: vec!["command:fail".to_string(), "command:slow".to_string()],
            http: BTreeMap::new(),
            command: BTreeMap::from([
                (
                    "fail".to_string(),
                    command_config("fail", argv_fail, 2_000, 64 * 1024).1,
                ),
                (
                    "slow".to_string(),
                    command_config("slow", argv_slow, 100, 64 * 1024).1,
                ),
            ]),
        };
        let chain = SolverChain::from_config(&config).unwrap();
        let outcome = chain
            .solve(&dummy_challenge("c-1", Vec::new()), &scope.cas)
            .await;
        assert!(matches!(outcome, SolveOutcome::Agent { .. }));
        let failures = outcome.failures();
        assert_eq!(failures.len(), 2);
        assert!(failures[0].reason.contains("退出码"));
        assert!(failures[1].reason.contains("超时"));
    }

    #[tokio::test]
    async fn http_timeout_falls_through_to_agent() {
        let scope = CasScope::new();
        let server = spawn_mock_server(200, answer_json("c-1", "late"), Duration::from_millis(300));
        let (name, http) = http_config("slow", server.url.clone(), 50, None);
        let config = SolverConfig {
            chain: vec!["http:slow".to_string(), "agent".to_string()],
            http: BTreeMap::from([(name, http)]),
            command: BTreeMap::new(),
        };
        let chain = SolverChain::from_config(&config).unwrap();
        let outcome = chain
            .solve(&dummy_challenge("c-1", Vec::new()), &scope.cas)
            .await;
        assert!(matches!(outcome, SolveOutcome::Agent { .. }));
        assert_eq!(outcome.failures().len(), 1);
        assert!(outcome.failures()[0].reason.contains("超时"));
    }

    #[tokio::test]
    async fn oversized_inline_asset_fails_http_before_sending() {
        let scope = CasScope::new();
        let big = vec![b'x'; 800_000];
        let outcome = scope
            .cas
            .put_bytes(Some(scope.profile_id), &big, None)
            .unwrap();
        let asset = xxt_core::contract::v2::ChallengeAsset {
            sha256: outcome.blob.sha256,
            mime: outcome.blob.mime,
            bytes: outcome.blob.bytes,
            role: None,
        };
        let (name, http) = http_config("vision", "http://127.0.0.1:1/solve".to_string(), 100, None);
        let config = SolverConfig {
            chain: vec!["http:vision".to_string(), "agent".to_string()],
            http: BTreeMap::from([(name, http)]),
            command: BTreeMap::new(),
        };
        let chain = SolverChain::from_config(&config).unwrap();
        let outcome = chain
            .solve(
                &challenge_for_profile(scope.profile_id, "c-1", vec![asset]),
                &scope.cas,
            )
            .await;
        assert!(matches!(outcome, SolveOutcome::Agent { .. }));
        assert_eq!(outcome.failures().len(), 1);
        assert!(outcome.failures()[0].reason.contains("上限"));
    }

    #[tokio::test]
    async fn empty_or_mismatched_answers_are_failures() {
        let scope = CasScope::new();
        let server = spawn_mock_server(200, answer_json("c-1", ""), Duration::ZERO);
        let (name, http) = http_config("vision", server.url.clone(), 1_000, None);
        let config = SolverConfig {
            chain: vec!["http:vision".to_string(), "agent".to_string()],
            http: BTreeMap::from([(name, http)]),
            command: BTreeMap::new(),
        };
        let chain = SolverChain::from_config(&config).unwrap();
        let outcome = chain
            .solve(&dummy_challenge("c-1", Vec::new()), &scope.cas)
            .await;
        assert!(matches!(outcome, SolveOutcome::Agent { .. }));
        assert!(outcome.failures()[0].reason.contains("空答案"));
    }

    #[test]
    fn plaintext_http_non_loopback_and_builtin_are_rejected() {
        let config = SolverConfig {
            chain: vec!["http:remote".to_string()],
            http: BTreeMap::from([http_config(
                "remote",
                "http://example.com/solve".to_string(),
                1_000,
                None,
            )]),
            command: BTreeMap::new(),
        };
        assert!(matches!(
            SolverChain::from_config(&config),
            Err(SolverError::InsecureUrl(url)) if url == "http://example.com/solve"
        ));

        let builtin = SolverConfig {
            chain: vec!["builtin:ocr".to_string()],
            http: BTreeMap::new(),
            command: BTreeMap::new(),
        };
        let err = SolverChain::from_config(&builtin).unwrap_err();
        assert!(matches!(err, SolverError::Config(_)));
        assert!(err.to_string().contains("builtin:ocr"));

        let missing = SolverConfig {
            chain: vec!["http:vision".to_string()],
            http: BTreeMap::new(),
            command: BTreeMap::new(),
        };
        assert!(SolverChain::from_config(&missing).is_err());

        let loopback_http = SolverConfig {
            chain: vec!["http:local".to_string()],
            http: BTreeMap::from([http_config(
                "local",
                "http://127.0.0.1:9000/solve".to_string(),
                1_000,
                None,
            )]),
            command: BTreeMap::new(),
        };
        assert!(SolverChain::from_config(&loopback_http).is_ok());
    }

    #[test]
    fn build_request_inlines_http_and_gives_paths_for_command() {
        let scope = CasScope::new();
        let bytes = b"asset-bytes";
        let outcome = scope
            .cas
            .put_bytes(Some(scope.profile_id), bytes, None)
            .unwrap();
        let asset = xxt_core::contract::v2::ChallengeAsset {
            sha256: outcome.blob.sha256.clone(),
            mime: "image/png".to_string(),
            bytes: outcome.blob.bytes,
            role: Some("image".to_string()),
        };
        let challenge = challenge_for_profile(scope.profile_id, "c-2", vec![asset]);

        let http = build_request(&challenge, &scope.cas, AssetMode::Http).unwrap();
        assert_eq!(http.schema_version, SolverRequestVersion);
        assert_eq!(http.challenge_id, "c-2");
        assert_eq!(http.prompt.as_deref(), Some("请输入图中文字"));
        assert_eq!(http.scope, "endpoint:mooc1/x");
        assert_eq!(http.assets.len(), 1);
        assert_eq!(
            http.assets[0].data.as_deref(),
            Some(
                base64::engine::general_purpose::STANDARD
                    .encode(bytes)
                    .as_str()
            )
        );
        assert_eq!(http.assets[0].path, None);
        assert_eq!(http.assets[0].sha256, outcome.blob.sha256);

        let command = build_request(&challenge, &scope.cas, AssetMode::Command).unwrap();
        assert_eq!(command.assets[0].data, None);
        assert_eq!(
            command.assets[0].path.as_deref(),
            Some(outcome.blob.path.display().to_string().as_str())
        );
        assert_eq!(
            command.assets[0].path.as_deref(),
            Some(outcome.blob.path.to_string_lossy().as_ref())
        );
        assert!(Path::new(command.assets[0].path.as_deref().unwrap()).is_file());
        assert_eq!(command.assets[0].sha256, outcome.blob.sha256);
        assert_eq!(command.assets[0].bytes, bytes.len() as u64);
    }

    #[tokio::test]
    async fn answer_is_never_written_to_the_database() {
        let scratch = Scratch::new("no-answer");
        let scope = CasScope::new();
        let secrets = crate::kernel::secrets::Secrets::load_or_create(&scratch.key_path).unwrap();
        let mut store = crate::kernel::store::Store::open(&scratch.db_path).unwrap();
        let challenge = {
            let mut challenges = crate::kernel::challenge::Challenges::new(&mut store, &secrets);
            challenges
                .create(
                    crate::kernel::challenge::NewChallenge {
                        profile_id: Some(scope.profile_id),
                        run_id: Some("run-1".to_string()),
                        purpose: ChallengePurpose::Platform,
                        kind: "image".to_string(),
                        scope: "endpoint:mooc1/x".to_string(),
                        payload: xxt_core::contract::v2::ChallengePayload {
                            prompt: Some("请输入图中文字".to_string()),
                            context: None,
                            assets: Vec::new(),
                        },
                        context: None,
                        expires_at: 2_000,
                    },
                    1_000,
                )
                .unwrap()
        };
        let token = "ANSWER-NOT-STORED-77ab";
        let server = spawn_mock_server(200, answer_json(&challenge.id, token), Duration::ZERO);
        let (name, http) = http_config("vision", server.url.clone(), 1_000, None);
        let config = SolverConfig {
            chain: vec!["http:vision".to_string(), "agent".to_string()],
            http: BTreeMap::from([(name, http)]),
            command: BTreeMap::new(),
        };
        let chain = SolverChain::from_config(&config).unwrap();
        let outcome = chain.solve(&challenge, &scope.cas).await;
        assert_eq!(outcome.answer().unwrap().answer, serde_json::json!(token));
        drop(store);

        let connection = rusqlite::Connection::open(&scratch.db_path).unwrap();
        let mut table_stmt = connection
            .prepare(
                "SELECT name FROM sqlite_master WHERE type = 'table' AND name NOT LIKE 'sqlite_%'",
            )
            .unwrap();
        let tables: Vec<String> = table_stmt
            .query_map([], |row| row.get::<_, String>(0))
            .unwrap()
            .map(|row| row.unwrap())
            .collect();
        drop(table_stmt);
        for table in tables {
            let mut stmt = connection
                .prepare(&format!("SELECT * FROM \"{table}\""))
                .unwrap();
            let columns = stmt.column_count();
            let mut rows = stmt.query([]).unwrap();
            while let Some(row) = rows.next().unwrap() {
                for index in 0..columns {
                    if let Ok(value) = row.get_ref(index) {
                        let bytes = match value {
                            rusqlite::types::ValueRef::Text(bytes)
                            | rusqlite::types::ValueRef::Blob(bytes) => Some(bytes),
                            _ => None,
                        };
                        if let Some(bytes) = bytes {
                            assert!(
                                !String::from_utf8_lossy(bytes).contains(token),
                                "答案不得写入数据库表 {table}"
                            );
                        }
                    }
                }
            }
        }
    }
}
