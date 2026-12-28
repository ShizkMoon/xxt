//! Config 与各配置段的加载、默认值与 TOML 转换。

use super::validation::*;
use super::*;

impl Config {
    /// 解析并校验 TOML 文本。
    pub fn from_toml(text: &str) -> Result<Self, ConfigError> {
        let config: Config = toml::from_str(text).map_err(|source| ConfigError::Syntax {
            path: "<inline>".to_string(),
            source,
        })?;
        config.validate()?;
        Ok(config)
    }

    /// 从显式路径加载：文件不存在是错误。
    pub fn load(path: &Path) -> Result<Self, ConfigError> {
        let text = match std::fs::read_to_string(path) {
            Ok(text) => text,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                return Err(ConfigError::Missing {
                    path: path.display().to_string(),
                })
            }
            Err(source) => {
                return Err(ConfigError::Io {
                    path: path.display().to_string(),
                    source,
                })
            }
        };
        let config: Config = toml::from_str(&text).map_err(|source| ConfigError::Syntax {
            path: path.display().to_string(),
            source,
        })?;
        config.validate()?;
        Ok(config)
    }

    /// 默认路径加载：文件不存在时用默认配置（CLI 开箱可用）。
    pub fn load_or_default(path: &Path) -> Result<Self, ConfigError> {
        match Self::load(path) {
            Err(ConfigError::Missing { .. }) => Ok(Self::default()),
            other => other,
        }
    }

    /// 序列化为 TOML（默认配置生成与测试用）。
    pub fn to_toml(&self) -> Result<String, ConfigError> {
        toml::to_string_pretty(self).map_err(|err| ConfigError::Serialize(err.to_string()))
    }

    /// 设计默认值的 TOML 文本。
    pub fn default_toml() -> Result<String, ConfigError> {
        Self::default().to_toml()
    }

    /// 把默认配置写到 `path`；父目录按需建出，已有文件不覆盖。
    pub fn write_default(path: &Path) -> Result<(), ConfigError> {
        if path.exists() {
            return Err(ConfigError::Exists {
                path: path.display().to_string(),
            });
        }
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent).map_err(|source| ConfigError::Io {
                    path: parent.display().to_string(),
                    source,
                })?;
            }
        }
        let text = Self::default_toml()?;
        std::fs::write(path, text).map_err(|source| ConfigError::Io {
            path: path.display().to_string(),
            source,
        })
    }

    /// 校验越界值与跨字段约束；一次收集全部字段错误。
    pub fn validate(&self) -> Result<(), ConfigError> {
        let mut fields = Vec::new();
        self.server.validate(&mut fields);
        self.limits.validate(&mut fields);
        self.solver.validate(&mut fields);
        self.notify.validate(&mut fields);
        self.study.validate(&mut fields);
        self.agent.validate(&mut fields);
        if fields.is_empty() {
            Ok(())
        } else {
            Err(ConfigError::Invalid { fields })
        }
    }
}

impl StudyConfig {
    fn validate(&self, fields: &mut Vec<FieldError>) {
        self.video.validate(fields);
    }
}

impl VideoConfig {
    fn validate(&self, fields: &mut Vec<FieldError>) {
        check_f64! { fields, "study.video.speed_min", self.speed_min, MIN_VIDEO_SPEED, MAX_VIDEO_SPEED };
        check_f64! { fields, "study.video.speed_max", self.speed_max, MIN_VIDEO_SPEED, MAX_VIDEO_SPEED };
        if self.speed_min.is_finite()
            && self.speed_max.is_finite()
            && self.speed_min >= MIN_VIDEO_SPEED
            && self.speed_min <= MAX_VIDEO_SPEED
            && self.speed_max >= MIN_VIDEO_SPEED
            && self.speed_max <= MAX_VIDEO_SPEED
            && self.speed_min > self.speed_max
        {
            fail! { fields, "study.video.speed_max", "必须不小于 study.video.speed_min（{}），收到 {}", self.speed_min, self.speed_max };
        }
        check_u64! { fields, "study.video.hop_min_secs", self.hop_min_secs, MIN_VIDEO_HOP_SECS, MAX_VIDEO_HOP_SECS };
        check_u64! { fields, "study.video.hop_max_secs", self.hop_max_secs, MIN_VIDEO_HOP_SECS, MAX_VIDEO_HOP_SECS };
        if self.hop_min_secs >= MIN_VIDEO_HOP_SECS
            && self.hop_min_secs <= MAX_VIDEO_HOP_SECS
            && self.hop_max_secs >= MIN_VIDEO_HOP_SECS
            && self.hop_max_secs <= MAX_VIDEO_HOP_SECS
            && self.hop_min_secs > self.hop_max_secs
        {
            fail! { fields, "study.video.hop_max_secs", "必须不小于 study.video.hop_min_secs（{}），收到 {}", self.hop_min_secs, self.hop_max_secs };
        }
        check_u64! { fields, "study.video.jitter_ms", self.jitter_ms, 0u64, MAX_VIDEO_JITTER_MS };
    }
}

impl ServerConfig {
    fn validate(&self, fields: &mut Vec<FieldError>) {
        if self.listen.parse::<std::net::SocketAddr>().is_err() {
            fail! { fields, "server.listen", "必须是 IP:端口（如 {DEFAULT_LISTEN}），收到 {:?}", self.listen };
        }
        if let Some(dir) = &self.data_dir {
            if dir.as_os_str().is_empty() {
                push_error! { fields, "server.data_dir", "不能为空" };
            }
        }
    }
}

impl LimitsConfig {
    fn validate(&self, fields: &mut Vec<FieldError>) {
        check_u64! { fields, "limits.workers", self.workers, MIN_WORKERS, MAX_WORKERS };
        check_u64! { fields, "limits.api_rate_per_min", self.api_rate_per_min, MIN_API_RATE_PER_MIN, MAX_API_RATE_PER_MIN };
    }
}

impl SolverConfig {
    fn validate(&self, fields: &mut Vec<FieldError>) {
        if self.chain.is_empty() {
            push_error! { fields, "solver.chain", "至少需要一个策略（默认 [\"agent\"]）" };
        }
        for (index, entry) in self.chain.iter().enumerate() {
            let path = format!("solver.chain.{index}");
            if entry == "agent" {
                continue;
            }
            if let Some(name) = entry.strip_prefix("http:") {
                if !valid_name(name) {
                    fail! { fields, path, "http 策略名不合法：{name:?}（允许 A-Za-z0-9_-，首字符字母数字，≤64）" };
                } else if !self.http.contains_key(name) {
                    fail! { fields, path, "引用了未定义的 [solver.http.{name}]" };
                }
                continue;
            }
            if let Some(name) = entry.strip_prefix("command:") {
                if !valid_name(name) {
                    fail! { fields, path, "command 策略名不合法：{name:?}（允许 A-Za-z0-9_-，首字符字母数字，≤64）" };
                } else if !self.command.contains_key(name) {
                    fail! { fields, path, "引用了未定义的 [solver.command.{name}]" };
                }
                continue;
            }
            if entry.starts_with("builtin:") {
                fail! { fields, path, "v1 不支持内置模型策略：{entry}" };
                continue;
            }
            fail! { fields, path, "未知策略 {entry:?}（可用 agent / http:<name> / command:<name>）" };
        }

        for (name, http) in &self.http {
            let path = format!("solver.http.{name}");
            if !valid_name(name) {
                fail! { fields, format!("{path}.name"), "策略名不合法：{name:?}" };
            }
            validate_url(&format!("{path}.url"), &http.url, fields);
            check_u64! { fields, format!("{path}.timeout_ms"), http.timeout_ms, 1u64, MAX_HTTP_SOLVER_TIMEOUT_MS };
            validate_secret_source(
                fields,
                &path,
                http.secret_file.as_deref(),
                http.secret_env.as_deref(),
                false,
            );
        }

        for (name, command) in &self.command {
            let path = format!("solver.command.{name}");
            if !valid_name(name) {
                fail! { fields, format!("{path}.name"), "策略名不合法：{name:?}" };
            }
            validate_argv(fields, &format!("{path}.argv"), &command.argv);
            check_u64! { fields, format!("{path}.timeout_ms"), command.timeout_ms, 1u64, MAX_COMMAND_SOLVER_TIMEOUT_MS };
            check_u64! { fields, format!("{path}.max_output_bytes"), command.max_output_bytes, 1u64, MAX_COMMAND_SOLVER_OUTPUT_BYTES };
        }
    }
}

impl NotifyConfig {
    fn validate(&self, fields: &mut Vec<FieldError>) {
        check_u64! { fields, "notify.max_attempts", self.max_attempts, MIN_WEBHOOK_MAX_ATTEMPTS, MAX_WEBHOOK_MAX_ATTEMPTS };
        for (name, webhook) in &self.webhooks {
            let path = format!("notify.webhooks.{name}");
            if !valid_name(name) {
                fail! { fields, format!("{path}.name"), "通道名不合法：{name:?}" };
            }
            validate_url(&format!("{path}.url"), &webhook.url, fields);
            validate_secret_source(
                fields,
                &path,
                webhook.secret_file.as_deref(),
                webhook.secret_env.as_deref(),
                true,
            );
            if webhook.events.is_empty() {
                push_error! { fields, format!("{path}.events"), "至少订阅一个事件" };
            }
        }
    }
}

impl AgentConfig {
    fn validate(&self, fields: &mut Vec<FieldError>) {
        if self.profile.is_empty()
            || self.profile.len() > 128
            || self.profile.chars().any(char::is_control)
        {
            push_error! { fields, "agent.profile", "必须是非空、≤128 字节且不含控制字符的 profile 名或 id" };
        }
        check_u64! { fields, "agent.max_attempts", self.max_attempts, MIN_AGENT_MAX_ATTEMPTS, MAX_AGENT_MAX_ATTEMPTS };
        check_u64! { fields, "agent.claim_lease_s", self.claim_lease_s, MIN_AGENT_CLAIM_LEASE_S, MAX_AGENT_CLAIM_LEASE_S };
        for (index, name) in self.pass_env.iter().enumerate() {
            let path = format!("agent.pass_env.{index}");
            if !valid_env_name(name) {
                fail! { fields, path, "不是合法的环境变量名：{name:?}" };
                continue;
            }
            let upper = name.to_ascii_uppercase();
            if upper.starts_with("XXT_") || upper.starts_with("CHAOXING_") {
                fail! { fields, path, "不得把 xxt 或平台凭据变量传给子进程：{name}" };
            }
        }
        if self.driver == AgentDriver::Command {
            validate_argv(fields, "agent.command.argv", &self.command.argv);
        }
        if self.audio_mode == AudioMode::Native && !native_audio_supported(self.driver) {
            push_error! { fields, "agent.audio_mode", NATIVE_AUDIO_UNAVAILABLE };
        }
        fields.extend(self.transcribe.field_errors());
    }
}
