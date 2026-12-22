//! `xxt agent run` 的运行参数：由 CLI / serve 从 TOML 配置装配后注入，runner 不读配置。

use std::path::PathBuf;
use std::time::Duration;

use crate::kernel::config::{
    AgentDriver, AudioMode, Config, TranscribeConfig, TranscribeProvider,
    DEFAULT_AGENT_CLAIM_LEASE_S, DEFAULT_AGENT_MAX_ATTEMPTS, MAX_AGENT_CLAIM_LEASE_S,
    MAX_AGENT_MAX_ATTEMPTS, MIN_AGENT_CLAIM_LEASE_S, MIN_AGENT_MAX_ATTEMPTS,
    NATIVE_AUDIO_UNAVAILABLE,
};

use super::error::AgentError;

/// 常驻循环在无可认领任务或端口暂时失败后的重扫间隔。
///
/// 设计 §5.3 原为 30 s 兜底重扫；自动解题场景下 30 s 会让新 claim 平均等待 15 s，
/// 改为 1 s：`study.pending` 只是一次只读查询，1 s 轮询不造成可见 CPU/IO 负担。
pub const DEFAULT_AGENT_POLL_INTERVAL: Duration = Duration::from_secs(1);

/// 本地解题执行器选项。
///
/// `profile` 是用户可见的 profile 名（用于诊断）；`profile_id` 是工作区作用域
/// `agent/<profile_id>/...` 与 `xxt.agent-pass/v1` 的数值 profile id。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentOptions {
    pub driver: AgentDriver,
    pub profile: String,
    pub profile_id: i64,
    /// `--once`：只跑一轮（至多处理一个 claim）。
    pub once: bool,
    /// 允许传给子进程的父进程环境变量名；`XXT_*` / `CHAOXING_*` 一律拒绝。
    pub pass_env: Vec<String>,
    /// 覆盖 driver 可执行文件路径（`pi` / `codex` / `command` 的 argv[0]）。
    pub driver_path: Option<PathBuf>,
    /// 追加给 driver 的额外参数（`pi` / `codex` 追加在固定非交互参数之后；`command` 追加在模板之后）。
    pub driver_args: Vec<String>,
    /// `study.claim --lease` 的秒数（60–3600，默认 600）。
    pub lease_s: u32,
    /// 常驻循环轮询间隔。
    pub poll_interval: Duration,
    /// 与配置 `agent.max_attempts` 对齐（1–10）；实际限次由服务端 claim 决定。
    pub max_attempts: u32,
    /// `driver = "command"` 的完整 argv 模板；不含 shell，支持 `{workspace}` 占位符。
    pub command_argv: Vec<String>,
    /// 听力音频处理方式（默认 `transcribe`；`native` 当前不可用）。
    pub audio_mode: AudioMode,
    /// 音频转写配置（默认 `provider = "none"`）。
    pub transcribe: TranscribeConfig,
    /// 对齐 `[study].listening_auto`：为 true 且没有转写后端时启动即拒绝。
    pub listening_auto: bool,
}

impl AgentOptions {
    pub fn new(driver: AgentDriver, profile: impl Into<String>, profile_id: i64) -> Self {
        Self {
            driver,
            profile: profile.into(),
            profile_id,
            once: false,
            pass_env: Vec::new(),
            driver_path: None,
            driver_args: Vec::new(),
            lease_s: DEFAULT_AGENT_CLAIM_LEASE_S as u32,
            poll_interval: DEFAULT_AGENT_POLL_INTERVAL,
            max_attempts: DEFAULT_AGENT_MAX_ATTEMPTS,
            command_argv: Vec::new(),
            audio_mode: AudioMode::Transcribe,
            transcribe: TranscribeConfig::default(),
            listening_auto: false,
        }
    }

    /// 由内核 `Config` 装配：agent 段与 `study.listening_auto` 一起决定启动预检。
    pub fn from_agent_config(config: &Config, profile_id: i64, once: bool) -> Self {
        let agent = &config.agent;
        Self {
            driver: agent.driver,
            profile: agent.profile.clone(),
            profile_id,
            once,
            pass_env: agent.pass_env.clone(),
            driver_path: None,
            driver_args: Vec::new(),
            lease_s: agent.claim_lease_s as u32,
            poll_interval: DEFAULT_AGENT_POLL_INTERVAL,
            max_attempts: agent.max_attempts,
            command_argv: agent.command.argv.clone(),
            audio_mode: agent.audio_mode,
            transcribe: agent.transcribe.clone(),
            listening_auto: config.study.listening_auto,
        }
    }

    /// 校验范围与变量名；CLI / serve 装配后、runner 认领前调用。
    pub fn validate(&self) -> Result<(), AgentError> {
        if self.profile.is_empty()
            || self.profile.len() > 128
            || self.profile.chars().any(char::is_control)
        {
            return Err(AgentError::Config(
                "agent.profile 必须是非空、≤128 字节且不含控制字符".to_string(),
            ));
        }
        if self.profile_id <= 0 {
            return Err(AgentError::Config(format!(
                "profile_id 必须为正整数：{}",
                self.profile_id
            )));
        }
        if self.poll_interval.is_zero() {
            return Err(AgentError::Config("poll_interval 必须大于 0".to_string()));
        }
        if !(MIN_AGENT_CLAIM_LEASE_S as u32..=MAX_AGENT_CLAIM_LEASE_S as u32)
            .contains(&self.lease_s)
        {
            return Err(AgentError::Config(format!(
                "lease 必须在 {MIN_AGENT_CLAIM_LEASE_S}–{MAX_AGENT_CLAIM_LEASE_S} 秒之间，收到 {}",
                self.lease_s
            )));
        }
        if !(MIN_AGENT_MAX_ATTEMPTS..=MAX_AGENT_MAX_ATTEMPTS).contains(&self.max_attempts) {
            return Err(AgentError::Config(format!(
                "max_attempts 必须在 {MIN_AGENT_MAX_ATTEMPTS}–{MAX_AGENT_MAX_ATTEMPTS} 之间，收到 {}",
                self.max_attempts
            )));
        }
        for name in &self.pass_env {
            if !valid_env_name(name) {
                return Err(AgentError::Config(format!(
                    "agent.pass_env 含非法环境变量名：{name:?}"
                )));
            }
            let upper = name.to_ascii_uppercase();
            if upper.starts_with("XXT_") || upper.starts_with("CHAOXING_") {
                return Err(AgentError::Config(format!(
                    "agent.pass_env 不得透传 xxt 或平台凭据变量：{name}"
                )));
            }
        }
        if self
            .driver_path
            .as_ref()
            .is_some_and(|path| path.as_os_str().is_empty())
        {
            return Err(AgentError::Config("driver_path 不能为空字符串".to_string()));
        }
        if self.driver == AgentDriver::Command
            && self
                .command_argv
                .first()
                .is_none_or(|value| value.is_empty())
        {
            return Err(AgentError::Config(
                "driver = \"command\" 时需要非空的 agent.command.argv 模板".to_string(),
            ));
        }
        if self.audio_mode == AudioMode::Native {
            return Err(AgentError::Config(NATIVE_AUDIO_UNAVAILABLE.to_string()));
        }
        if let Some(error) = self.transcribe.field_errors().into_iter().next() {
            return Err(AgentError::Config(error.to_string()));
        }
        if self.listening_auto
            && self.audio_mode == AudioMode::Transcribe
            && self.transcribe.provider == TranscribeProvider::None
        {
            return Err(AgentError::Config(
                "study.listening_auto = true 时需要配置音频转写：[agent.transcribe] provider = \"http\" 或 \"command\"（当前 provider = \"none\"）".to_string(),
            ));
        }
        Ok(())
    }
}

impl Default for AgentOptions {
    fn default() -> Self {
        Self::new(AgentDriver::Pi, "default", 1)
    }
}

fn valid_env_name(name: &str) -> bool {
    let mut chars = name.chars();
    match chars.next() {
        Some(first) if first.is_ascii_alphabetic() || first == '_' => {}
        _ => return false,
    }
    name.len() <= 128 && chars.all(|ch| ch.is_ascii_alphanumeric() || ch == '_')
}
