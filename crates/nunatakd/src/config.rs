//! Daemon configuration.
//!
//! Configuration is read from environment variables for now. A file-based
//! format will follow once the settings it needs to hold are decided.

use std::net::SocketAddr;
use std::path::PathBuf;

/// Environment variable holding the address the HTTP server binds to.
pub const BIND_ENV: &str = "NUNATAK_BIND";
/// Environment variable holding the directory of the built web UI.
pub const WEB_DIR_ENV: &str = "NUNATAK_WEB_DIR";

/// Default bind address: loopback only, so a bare run is not exposed.
pub const DEFAULT_BIND: &str = "127.0.0.1:8080";
/// Default web UI directory, relative to the working directory.
pub const DEFAULT_WEB_DIR: &str = "web/dist";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Config {
    pub bind: SocketAddr,
    pub web_dir: PathBuf,
}

#[derive(Debug, PartialEq, Eq)]
pub enum ConfigError {
    InvalidBind { value: String, reason: String },
}

impl std::fmt::Display for ConfigError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ConfigError::InvalidBind { value, reason } => {
                write!(f, "{BIND_ENV}={value:?} is not a socket address: {reason}")
            }
        }
    }
}

impl std::error::Error for ConfigError {}

impl Config {
    /// Reads configuration from the process environment.
    pub fn from_env() -> Result<Self, ConfigError> {
        Self::from_lookup(|key| std::env::var(key).ok())
    }

    /// Reads configuration through `lookup`, which maps a variable name to its value.
    pub fn from_lookup(lookup: impl Fn(&str) -> Option<String>) -> Result<Self, ConfigError> {
        let bind_raw = lookup(BIND_ENV).unwrap_or_else(|| DEFAULT_BIND.to_owned());
        let bind =
            bind_raw
                .parse()
                .map_err(|e: std::net::AddrParseError| ConfigError::InvalidBind {
                    value: bind_raw.clone(),
                    reason: e.to_string(),
                })?;
        let web_dir = lookup(WEB_DIR_ENV)
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from(DEFAULT_WEB_DIR));
        Ok(Self { bind, web_dir })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_apply_when_unset() {
        let config = Config::from_lookup(|_| None).unwrap();
        assert_eq!(config.bind, DEFAULT_BIND.parse().unwrap());
        assert_eq!(config.web_dir, PathBuf::from(DEFAULT_WEB_DIR));
    }

    #[test]
    fn values_are_read_from_lookup() {
        let config = Config::from_lookup(|key| match key {
            BIND_ENV => Some("0.0.0.0:9000".into()),
            WEB_DIR_ENV => Some("/srv/web".into()),
            _ => None,
        })
        .unwrap();
        assert_eq!(config.bind, "0.0.0.0:9000".parse().unwrap());
        assert_eq!(config.web_dir, PathBuf::from("/srv/web"));
    }

    #[test]
    fn invalid_bind_is_rejected() {
        let err =
            Config::from_lookup(|key| (key == BIND_ENV).then(|| "localhost".into())).unwrap_err();
        assert!(matches!(err, ConfigError::InvalidBind { .. }));
    }
}
