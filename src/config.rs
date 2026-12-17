use std::{
    fs, io,
    path::{Path, PathBuf},
    time::Duration,
};

use anyhow::{Context, Result, ensure};
use serde::Deserialize;

use crate::workspace;

const CONFIG_FILE: &str = "config.toml";
const BYTES_PER_MIB: u64 = 1024 * 1024;

#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct Config {
    pub(crate) pi: PiConfig,
    pub(crate) log: LogConfig,
}

#[derive(Deserialize)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct PiConfig {
    // Retain compatibility with configs written before the timeout became an idle timeout.
    #[serde(alias = "timeout_secs")]
    idle_timeout_secs: u32,
    working_directory: Option<PathBuf>,
}

impl Default for PiConfig {
    fn default() -> Self {
        Self {
            idle_timeout_secs: 7200,
            working_directory: None,
        }
    }
}

impl PiConfig {
    pub(crate) fn working_directory(&self) -> Result<PathBuf> {
        let requested = self.working_directory.as_deref().unwrap_or(Path::new("."));
        workspace::resolve_directory(&std::env::current_dir()?, requested)
            .context("Invalid pi.working_directory")
    }

    pub(crate) fn idle_timeout(&self) -> Duration {
        Duration::from_secs(u64::from(self.idle_timeout_secs))
    }
}

#[derive(Deserialize)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct LogConfig {
    pub(crate) directory: Option<PathBuf>,
    pub(crate) retain_days: usize,
    max_size_mib: u64,
}

impl Default for LogConfig {
    fn default() -> Self {
        Self {
            directory: None,
            retain_days: 7,
            max_size_mib: 20,
        }
    }
}

impl LogConfig {
    pub(crate) fn max_size_bytes(&self) -> Result<u64> {
        self.max_size_mib
            .checked_mul(BYTES_PER_MIB)
            .filter(|&bytes| bytes > 0)
            .context("log.max_size_mib must be positive and fit in bytes")
    }
}

impl Config {
    pub(crate) fn load() -> Result<Self> {
        match fs::read_to_string(CONFIG_FILE) {
            Ok(contents) => Self::parse(&contents).context("Invalid config.toml"),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(Self::default()),
            Err(error) => Err(error).context("Could not read config.toml"),
        }
    }

    fn parse(contents: &str) -> Result<Self> {
        let config: Self = toml::from_str(contents)?;
        ensure!(
            config.pi.idle_timeout_secs > 0,
            "pi.idle_timeout_secs must be positive",
        );
        ensure!(
            config.log.retain_days > 0,
            "log.retain_days must be positive"
        );
        ensure!(
            config
                .log
                .directory
                .as_ref()
                .is_none_or(|path| !path.as_os_str().is_empty()),
            "log.directory must not be empty"
        );
        config.log.max_size_bytes()?;
        Ok(config)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_config_uses_defaults() {
        let config = Config::parse("").unwrap();
        assert_eq!(config.pi.idle_timeout(), Duration::from_secs(7200));
        assert_eq!(config.log.retain_days, 7);
        assert_eq!(config.log.max_size_bytes().unwrap(), 20 * 1024 * 1024);
        assert!(config.log.directory.is_none());
        assert_eq!(
            config.pi.working_directory().unwrap(),
            std::env::current_dir().unwrap().canonicalize().unwrap()
        );
    }

    #[test]
    fn accepts_overrides_and_rejects_invalid_settings() {
        let config = Config::parse(
            "[pi]\nidle_timeout_secs = 3600\nworking_directory = '.'\n[log]\nretain_days = 14\ndirectory = 'logs/archive'\nmax_size_mib = 32",
        )
        .unwrap();
        assert_eq!(config.pi.idle_timeout(), Duration::from_secs(3600));
        assert!(config.pi.working_directory().unwrap().is_absolute());
        assert_eq!(config.log.retain_days, 14);
        assert_eq!(config.log.max_size_bytes().unwrap(), 32 * 1024 * 1024);
        assert!(Config::parse("[log]\nmax_size_mib = 0").is_err());
        assert!(Config::parse("[log]\nmax_size_mib = 17592186044416").is_err());
        assert_eq!(config.log.directory, Some(PathBuf::from("logs/archive")));
        assert!(Config::parse("[pi]\nidle_timeout_secs = 0").is_err());
        assert_eq!(
            Config::parse("[pi]\ntimeout_secs = 60")
                .unwrap()
                .pi
                .idle_timeout(),
            Duration::from_secs(60)
        );
        assert!(Config::parse("[log]\nretain_days = 0").is_err());
        assert!(Config::parse("[log]\ndirectory = ''").is_err());
        assert!(Config::parse("[log]\nretention = 7").is_err());
    }
}
