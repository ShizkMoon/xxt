//! `xxt agent run` 的运行参数：由 CLI / serve 从 TOML 配置装配后注入，runner 不读配置。

use super::error::AgentError;
use crate::kernel::config::{
    AgentDriver, AudioMode, Config, TranscribeConfig, TranscribeProvider,
    DEFAULT_AGENT_CLAIM_LEASE_S, DEFAULT_AGENT_MAX_ATTEMPTS, MAX_AGENT_CLAIM_LEASE_S,
    MAX_AGENT_MAX_ATTEMPTS, MIN_AGENT_CLAIM_LEASE_S, MIN_AGENT_MAX_ATTEMPTS,
    NATIVE_AUDIO_UNAVAILABLE,
};
use std::path::PathBuf;
use std::time::Duration;
pub const DEFAULT_AGENT_POLL_INTERVAL: Duration = Duration::from_secs(1);
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentOptions {
    pub driver: AgentDriver,
    pub profile: String,
    pub profile_id: i64,
    pub once: bool,
    pub pass_env: Vec<String>,
    pub driver_path: Option<PathBuf>,
    pub driver_args: Vec<String>,
    pub lease_s: u32,
    pub poll_interval: Duration,
    pub max_attempts: u32,
    pub command_argv: Vec<String>,
    pub audio_mode: AudioMode,
    pub transcribe: TranscribeConfig,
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
    pub fn validate(&self) -> Result<(), AgentError> {
        if self.profile.is_empty()
            || self.profile.len() > 128
            || self.profile.chars().any(char::is_control)
        {
            fail! { AgentError::config("agent.profile 必须是非空、≤128 字节且不含控制字符",) };
        }
        if self.profile_id <= 0 {
            fail! { AgentError::config(format! ("profile_id 必须为正整数：{}", self.profile_id),) };
        }
        if self.poll_interval.is_zero() {
            return Err(AgentError::config("poll_interval 必须大于 0"));
        }
        if !(MIN_AGENT_CLAIM_LEASE_S as u32..=MAX_AGENT_CLAIM_LEASE_S as u32)
            .contains(&self.lease_s)
        {
            fail! { AgentError::config(format! ("lease 必须在 {MIN_AGENT_CLAIM_LEASE_S}–{MAX_AGENT_CLAIM_LEASE_S} 秒之间，收到 {}", self.lease_s),) };
        }
        if !(MIN_AGENT_MAX_ATTEMPTS..=MAX_AGENT_MAX_ATTEMPTS).contains(&self.max_attempts) {
            fail! { AgentError::config(format! ("max_attempts 必须在 {MIN_AGENT_MAX_ATTEMPTS}–{MAX_AGENT_MAX_ATTEMPTS} 之间，收到 {}", self.max_attempts),) };
        }
        for name in &self.pass_env {
            if !valid_env_name(name) {
                fail! { AgentError::config(format! ("agent.pass_env 含非法环境变量名：{name:?}"),) };
            }
            let upper = name.to_ascii_uppercase();
            if upper.starts_with("XXT_") || upper.starts_with("CHAOXING_") {
                fail! { AgentError::config(format! ("agent.pass_env 不得透传 xxt 或平台凭据变量：{name}"),) };
            }
        }
        if self
            .driver_path
            .as_ref()
            .is_some_and(|path| path.as_os_str().is_empty())
        {
            return Err(AgentError::config("driver_path 不能为空字符串"));
        }
        if self.driver == AgentDriver::Command
            && self
                .command_argv
                .first()
                .is_none_or(|value| value.is_empty())
        {
            fail! { AgentError::config("driver = \"command\" 时需要非空的 agent.command.argv 模板".to_string(),) };
        }
        if self.audio_mode == AudioMode::Native {
            return Err(AgentError::config(NATIVE_AUDIO_UNAVAILABLE.to_string()));
        }
        if let Some(error) = self.transcribe.field_errors().into_iter().next() {
            return Err(AgentError::config(error.to_string()));
        }
        if self.listening_auto
            && self.audio_mode == AudioMode::Transcribe
            && self.transcribe.provider == TranscribeProvider::None
        {
            fail! { AgentError::config("study.listening_auto = true 时需要配置音频转写：[agent.transcribe] provider = \"http\" 或 \"command\"（当前 provider = \"none\"）".to_string(),) };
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
