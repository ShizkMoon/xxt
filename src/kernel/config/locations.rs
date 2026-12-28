//! 数据目录、配置文件与默认路径解析。

use super::*;

/// 数据目录与配置文件的解析结果。
#[derive(Debug, Clone, PartialEq)]
pub struct Locations {
    pub data_dir: PathBuf,
    pub config_file: PathBuf,
    pub config: Config,
}

impl Locations {
    /// 按设计 §5.5 解析数据目录、配置路径并加载校验配置。读真实进程环境变量。
    pub fn discover(
        cli_data_dir: Option<&Path>,
        cli_config: Option<&Path>,
    ) -> Result<Self, ConfigError> {
        Self::discover_with(cli_data_dir, cli_config, &|name| std::env::var_os(name))
    }

    fn discover_with<E: Fn(&str) -> Option<OsString>>(
        cli_data_dir: Option<&Path>,
        cli_config: Option<&Path>,
        env: &E,
    ) -> Result<Self, ConfigError> {
        let env_home = env(HOME_ENV)
            .filter(|value| !value.is_empty())
            .map(PathBuf::from);
        let platform = platform_data_dir(env)?;
        let base = cli_data_dir
            .map(Path::to_path_buf)
            .or_else(|| env_home.clone())
            .unwrap_or_else(|| platform.clone());
        let (config_file, explicit) = match cli_config {
            Some(path) => (path.to_path_buf(), true),
            None => (base.join(CONFIG_FILE_NAME), false),
        };
        let config = if explicit {
            Config::load(&config_file)?
        } else {
            Config::load_or_default(&config_file)?
        };
        let data_dir = if let Some(cli) = cli_data_dir {
            cli.to_path_buf()
        } else if let Some(home) = env_home {
            home
        } else if let Some(dir) = &config.server.data_dir {
            dir.clone()
        } else {
            platform
        };
        Ok(Self {
            data_dir,
            config_file,
            config,
        })
    }

    pub fn db_file(&self) -> PathBuf {
        self.data_dir.join(DB_FILE_NAME)
    }

    pub fn master_key_file(&self) -> PathBuf {
        self.data_dir.join(MASTER_KEY_FILE_NAME)
    }

    pub fn serve_lock_file(&self) -> PathBuf {
        self.data_dir.join(SERVE_LOCK_FILE_NAME)
    }
}

fn platform_data_dir<E: Fn(&str) -> Option<OsString>>(env: &E) -> Result<PathBuf, ConfigError> {
    if cfg!(windows) {
        match env("LOCALAPPDATA").filter(|value| !value.is_empty()) {
            Some(dir) => Ok(PathBuf::from(dir).join("xxt")),
            None => Err(ConfigError::Environment(
                "未设置 LOCALAPPDATA；请用 XXT_HOME 或 --data-dir 指定数据目录".to_string(),
            )),
        }
    } else {
        if let Some(xdg) = env("XDG_DATA_HOME")
            .map(PathBuf::from)
            .filter(|dir| !dir.as_os_str().is_empty() && dir.is_absolute())
        {
            return Ok(xdg.join("xxt"));
        }
        match env("HOME").filter(|value| !value.is_empty()) {
            Some(home) => Ok(PathBuf::from(home).join(".local").join("share").join("xxt")),
            None => Err(ConfigError::Environment(
                "未设置 XDG_DATA_HOME 或 HOME；请用 XXT_HOME 或 --data-dir 指定数据目录"
                    .to_string(),
            )),
        }
    }
}
