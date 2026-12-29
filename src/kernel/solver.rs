//! 外部 solver 协议：HTTP / 命令驱动、超时、限额与答案校验。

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
    CommandSolverConfig, Config, HttpSolverConfig, MAX_COMMAND_SOLVER_OUTPUT_BYTES,
    MAX_COMMAND_SOLVER_TIMEOUT_MS, MAX_HTTP_SOLVER_TIMEOUT_MS, SolverConfig,
};
use crate::kernel::error::{ErrorCode, KernelError, NextStep};

pub const MAX_INLINE_ASSET_BASE64_BYTES: usize = 1024 * 1024;
pub const MAX_SOLVER_RESPONSE_BYTES: usize = 1024 * 1024;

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

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SolverAttemptFailure {
    pub strategy: String,
    pub reason: String,
}

#[derive(Clone, PartialEq)]
pub enum SolveOutcome {
    Answered {
        strategy: String,
        answer: SolverAnswer,
        failures: Vec<SolverAttemptFailure>,
    },
    Agent {
        failures: Vec<SolverAttemptFailure>,
    },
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
    pub fn from_global_config(config: &Config) -> Result<Self, SolverError> {
        Self::from_config(&config.solver)
    }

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

    pub async fn solve(&self, challenge: &Challenge, cas: &Cas) -> SolveOutcome {
        let mut failures = Vec::new();
        for strategy in &self.strategies {
            let (name, result) = match strategy {
                Strategy::Agent => return SolveOutcome::Agent { failures },
                Strategy::Http(name) => (
                    format!("http:{name}"),
                    self.solve_http(name, challenge, cas).await,
                ),
                Strategy::Command(name) => (
                    format!("command:{name}"),
                    self.solve_command(name, challenge, cas).await,
                ),
            };
            match result {
                Ok(answer) => {
                    return SolveOutcome::Answered {
                        strategy: name,
                        answer,
                        failures,
                    };
                }
                Err(reason) => failures.push(SolverAttemptFailure {
                    strategy: name,
                    reason,
                }),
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

        let timed_out = || format!("HTTP Solver 超时（{} ms）", config.timeout_ms);
        let exchange = async {
            let mut response = builder.send().await.map_err(|err| {
                if err.is_timeout() {
                    timed_out()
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
                    timed_out()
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
            .map_err(|_| timed_out())??;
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
        let (data, path) = match mode {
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
                (Some(encoded), None)
            }
            AssetMode::Command => (None, Some(blob.path.display().to_string())),
        };
        assets.push(SolverAsset {
            role: asset.role.clone(),
            sha256: asset.sha256.clone(),
            mime,
            bytes: blob.bytes,
            data,
            path,
        });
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
        let mut exceeded = false;
        loop {
            match stdout.read(&mut buffer) {
                Ok(0) => break,
                Ok(read) => {
                    if out.len().saturating_add(read) > limit {
                        exceeded = true;
                    }
                    let take = limit.saturating_sub(out.len()).min(read);
                    out.extend_from_slice(&buffer[..take]);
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
        if let Some(name) = config
            .secret_env
            .as_deref()
            .filter(|name| !valid_env_name(name))
        {
            return Err(SolverError::Config(format!(
                "{path}.secret_env 不是合法的环境变量名：{name:?}"
            )));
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
    bytes
        .next()
        .is_some_and(|byte| byte.is_ascii_alphanumeric())
        && bytes.all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'))
}

fn valid_env_name(raw: &str) -> bool {
    let mut chars = raw.chars();
    chars
        .next()
        .is_some_and(|first| first.is_ascii_alphabetic() || first == '_')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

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
    use super::*;
    use std::net::TcpListener;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU32, Ordering};
    use std::sync::{Arc, Mutex};
    use std::thread;
    use xxt_core::contract::v2::ChallengePurpose;
    static NEXT: AtomicU32 = AtomicU32::new(0);
    struct Scratch {
        dir: PathBuf,
    }
    impl Scratch {
        fn new(tag: &str) -> Self {
            let dir = std::env::temp_dir().join(format!(
                "xxt-kernel-solver-test-{}-{tag}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::SeqCst)
            ));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            Self { dir }
        }
    }
    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }
    fn config(
        chain: &[&str],
        http: Vec<(&str, HttpSolverConfig)>,
        command: Vec<(&str, CommandSolverConfig)>,
    ) -> SolverConfig {
        SolverConfig {
            chain: chain.iter().map(|name| name.to_string()).collect(),
            http: http.into_iter().map(|(k, v)| (k.to_string(), v)).collect(),
            command: command
                .into_iter()
                .map(|(k, v)| (k.to_string(), v))
                .collect(),
        }
    }
    fn http(
        name: &str,
        url: &str,
        timeout_ms: u64,
        secret_file: Option<PathBuf>,
    ) -> (String, HttpSolverConfig) {
        (
            name.to_string(),
            HttpSolverConfig {
                url: url.to_string(),
                timeout_ms,
                secret_file,
                secret_env: None,
            },
        )
    }
    struct MockServer {
        url: String,
        captured: Arc<Mutex<Option<Vec<u8>>>>,
    }
    fn mock_server(status: u16, body: String, delay: Duration) -> MockServer {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let captured = Arc::new(Mutex::new(None));
        let slot = Arc::clone(&captured);
        thread::spawn(move || {
            let Ok((mut stream, _)) = listener.accept() else {
                return;
            };
            let request = read_request(&mut stream);
            *slot.lock().unwrap() = Some(request);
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
        });
        MockServer {
            url: format!("http://{addr}/solve"),
            captured,
        }
    }
    fn read_request(stream: &mut std::net::TcpStream) -> Vec<u8> {
        let mut data = Vec::new();
        let mut buffer = [0u8; 4096];
        while let Ok(read) = stream.read(&mut buffer) {
            if read == 0 {
                break;
            }
            data.extend_from_slice(&buffer[..read]);
            let Some(pos) = data.windows(4).position(|window| window == b"\r\n\r\n") else {
                continue;
            };
            let header_end = pos + 4;
            let headers = String::from_utf8_lossy(&data[..header_end]).to_ascii_lowercase();
            let content_length = headers
                .lines()
                .find_map(|line| line.strip_prefix("content-length:"))
                .and_then(|value| value.trim().parse::<usize>().ok())
                .unwrap_or(0);
            while data.len() < header_end + content_length {
                let Ok(read) = stream.read(&mut buffer) else {
                    break;
                };
                if read == 0 {
                    break;
                }
                data.extend_from_slice(&buffer[..read]);
            }
            break;
        }
        data
    }
    fn split_request(raw: &[u8]) -> (String, String) {
        let pos = raw
            .windows(4)
            .position(|window| window == b"\r\n\r\n")
            .expect("HTTP 请求头");
        (
            String::from_utf8_lossy(&raw[..pos]).to_string(),
            String::from_utf8_lossy(&raw[pos + 4..]).to_string(),
        )
    }
    fn answer_json(challenge_id: &str, answer: &str) -> String {
        serde_json::json!({
            "schema_version": "xxt.solver-answer/v1",
            "challenge_id": challenge_id,
            "answer": answer,
        })
        .to_string()
    }
    #[tokio::test]
    async fn default_agent_chain_does_not_auto_solve() {
        let chain = SolverChain::from_config(&SolverConfig::default()).unwrap();
        assert_eq!(chain.strategy_names(), ["agent"]);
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
        let server = mock_server(200, answer_json("c-1", answer_token), Duration::ZERO);
        let http_entry = http("vision", &server.url, 2_000, Some(secret_file.clone()));
        let cfg = config(
            &["http:vision", "agent"],
            vec![(http_entry.0.as_str(), http_entry.1)],
            Vec::new(),
        );
        let chain = SolverChain::from_config(&cfg).unwrap();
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
    async fn oversized_inline_asset_fails_http_before_sending() {
        let scope = CasScope::new();
        let outcome = scope
            .cas
            .put_bytes(Some(scope.profile_id), &vec![b'x'; 800_000], None)
            .unwrap();
        let asset = xxt_core::contract::v2::ChallengeAsset {
            sha256: outcome.blob.sha256,
            mime: outcome.blob.mime,
            bytes: outcome.blob.bytes,
            role: None,
        };
        let entry = http("vision", "http://127.0.0.1:1/solve", 100, None);
        let cfg = config(
            &["http:vision", "agent"],
            vec![(entry.0.as_str(), entry.1)],
            Vec::new(),
        );
        let chain = SolverChain::from_config(&cfg).unwrap();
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
        let server = mock_server(200, answer_json("c-1", ""), Duration::ZERO);
        let entry = http("vision", &server.url, 1_000, None);
        let cfg = config(
            &["http:vision", "agent"],
            vec![(entry.0.as_str(), entry.1)],
            Vec::new(),
        );
        let chain = SolverChain::from_config(&cfg).unwrap();
        let outcome = chain
            .solve(&dummy_challenge("c-1", Vec::new()), &scope.cas)
            .await;
        assert!(matches!(outcome, SolveOutcome::Agent { .. }));
        assert!(outcome.failures()[0].reason.contains("空答案"));
        let mismatch = mock_server(200, answer_json("c-2", "1234"), Duration::ZERO);
        let entry = http("vision", &mismatch.url, 1_000, None);
        let cfg = config(
            &["http:vision", "agent"],
            vec![(entry.0.as_str(), entry.1)],
            Vec::new(),
        );
        let chain = SolverChain::from_config(&cfg).unwrap();
        let outcome = chain
            .solve(&dummy_challenge("c-1", Vec::new()), &scope.cas)
            .await;
        assert!(matches!(outcome, SolveOutcome::Agent { .. }));
        assert!(outcome.failures()[0].reason.contains("challenge_id"));
    }
    #[test]
    fn plaintext_http_non_loopback_and_builtin_are_rejected() {
        let remote = http("remote", "http://example.com/solve", 1_000, None);
        let cfg = config(
            &["http:remote"],
            vec![(remote.0.as_str(), remote.1)],
            Vec::new(),
        );
        assert!(matches!(
            SolverChain::from_config(&cfg),
            Err(SolverError::InsecureUrl(url)) if url == "http://example.com/solve"
        ));
        let builtin = config(&["builtin:ocr"], Vec::new(), Vec::new());
        let err = SolverChain::from_config(&builtin).unwrap_err();
        assert!(matches!(err, SolverError::Config(_)));
        assert!(err.to_string().contains("builtin:ocr"));
        let missing = config(&["http:vision"], Vec::new(), Vec::new());
        assert!(SolverChain::from_config(&missing).is_err());
        let local = http("local", "http://127.0.0.1:9000/solve", 1_000, None);
        let loopback = config(
            &["http:local"],
            vec![(local.0.as_str(), local.1)],
            Vec::new(),
        );
        assert!(SolverChain::from_config(&loopback).is_ok());
    }
}
