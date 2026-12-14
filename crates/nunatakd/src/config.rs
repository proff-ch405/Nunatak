//! Daemon configuration.
//!
//! Process settings (bind address, folders) come from environment variables.
//! Storage volumes come from a TOML file, by default `nunatak.toml` in the
//! data directory:
//!
//! ```toml
//! [[volume]]
//! name = "fast"
//! path = "/data/fast"
//! roles = ["download"]
//! budget = "800 GB"
//!
//! [[volume]]
//! name = "bulk"
//! path = "/data/bulk"
//! roles = ["archive"]
//! budget = "40 TB"
//!
//! [openface]          # optional; these are the defaults
//! enabled = true
//! url = "https://openface.co"
//! interval_minutes = 60
//!
//! [pirateface]        # optional; these are the defaults
//! enabled = true
//! url = "https://pirateface.co"
//! interval_hours = 6
//!
//! [engine]            # optional; see `engine::Settings` for every key
//! listen_port = 6881
//! ```

use std::net::SocketAddr;
use std::path::{Path, PathBuf};

use serde::Deserialize;

use crate::engine;
use crate::providers::{openface, pirateface};
use crate::storage::{self, VolumeSpec};

/// Environment variable holding the address the HTTP server binds to.
pub const BIND_ENV: &str = "NUNATAK_BIND";
/// Environment variable holding the directory of the built web UI.
pub const WEB_DIR_ENV: &str = "NUNATAK_WEB_DIR";
/// Environment variable holding the data directory (database and default
/// config file). It must be on local storage, not a network share.
pub const DATA_DIR_ENV: &str = "NUNATAK_DATA_DIR";
/// Environment variable holding the path of the config file.
pub const CONFIG_ENV: &str = "NUNATAK_CONFIG";
/// Environment variable that marks the session cookie `Secure`. Set it to
/// `true` when the UI is only reached over HTTPS, for example through a
/// reverse proxy with TLS.
pub const COOKIE_SECURE_ENV: &str = "NUNATAK_COOKIE_SECURE";

/// Default bind address: loopback only, so a bare run is not exposed.
pub const DEFAULT_BIND: &str = "127.0.0.1:8080";
/// Default web UI directory, relative to the working directory.
pub const DEFAULT_WEB_DIR: &str = "web/dist";
/// Default data directory, relative to the working directory.
pub const DEFAULT_DATA_DIR: &str = "data";
/// Default config file name inside the data directory.
pub const CONFIG_FILE: &str = "nunatak.toml";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Config {
    pub bind: SocketAddr,
    pub web_dir: PathBuf,
    pub data_dir: PathBuf,
    pub config_file: PathBuf,
    pub cookie_secure: bool,
}

#[derive(Debug, PartialEq, Eq)]
pub enum ConfigError {
    InvalidBind { value: String, reason: String },
    InvalidFlag { name: &'static str, value: String },
    Read { path: PathBuf, reason: String },
    Parse { path: PathBuf, reason: String },
    Storage { path: PathBuf, reason: String },
}

impl std::fmt::Display for ConfigError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ConfigError::InvalidBind { value, reason } => {
                write!(f, "{BIND_ENV}={value:?} is not a socket address: {reason}")
            }
            ConfigError::InvalidFlag { name, value } => {
                write!(f, "{name}={value:?} is not true or false")
            }
            ConfigError::Read { path, reason } => {
                write!(f, "cannot read {}: {reason}", path.display())
            }
            ConfigError::Parse { path, reason } => {
                write!(f, "{} is not valid: {reason}", path.display())
            }
            ConfigError::Storage { path, reason } => {
                write!(
                    f,
                    "storage settings in {} are not valid: {reason}",
                    path.display()
                )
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
        let data_dir = lookup(DATA_DIR_ENV)
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from(DEFAULT_DATA_DIR));
        let config_file = lookup(CONFIG_ENV)
            .map(PathBuf::from)
            .unwrap_or_else(|| data_dir.join(CONFIG_FILE));
        let cookie_secure = match lookup(COOKIE_SECURE_ENV).as_deref().map(str::trim) {
            None | Some("") | Some("false") | Some("0") => false,
            Some("true") | Some("1") => true,
            Some(other) => {
                return Err(ConfigError::InvalidFlag {
                    name: COOKIE_SECURE_ENV,
                    value: other.to_owned(),
                });
            }
        };
        Ok(Self {
            bind,
            web_dir,
            data_dir,
            config_file,
            cookie_secure,
        })
    }
}

/// Settings from the config file.
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FileConfig {
    #[serde(default, rename = "volume")]
    pub volumes: Vec<VolumeSpec>,
    #[serde(default)]
    pub openface: openface::Settings,
    #[serde(default)]
    pub pirateface: pirateface::Settings,
    #[serde(default)]
    pub engine: engine::Settings,
    #[serde(default)]
    pub planner: crate::planner::Settings,
    #[serde(default)]
    pub huggingface: crate::providers::huggingface::Settings,
    #[serde(default)]
    pub vpn: crate::vpn::Settings,
    #[serde(default)]
    pub verify: crate::scrub::Settings,
    #[serde(default)]
    pub downloads: crate::downloads::Settings,
    #[serde(default)]
    pub backpressure: crate::storage::pressure::Settings,
}

/// Reads and checks the config file. A missing file means defaults and no
/// volumes: the daemon still runs and reports that storage is not set up.
pub fn load_file(path: &Path) -> Result<FileConfig, ConfigError> {
    let text = match std::fs::read_to_string(path) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(FileConfig::default()),
        Err(e) => {
            return Err(ConfigError::Read {
                path: path.into(),
                reason: e.to_string(),
            });
        }
    };
    parse_file(path, &text)
}

fn parse_file(path: &Path, text: &str) -> Result<FileConfig, ConfigError> {
    let file: FileConfig = toml::from_str(text).map_err(|e| ConfigError::Parse {
        path: path.into(),
        reason: e.to_string(),
    })?;
    storage::validate(&file.volumes).map_err(|e| ConfigError::Storage {
        path: path.into(),
        reason: e.to_string(),
    })?;
    Ok(file)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_shipped_example_config_parses() {
        let text = include_str!("../../../deploy/nunatak.example.toml");
        let file = parse_file(Path::new("nunatak.example.toml"), text).unwrap();
        assert_eq!(file.volumes.len(), 2);
    }

    #[test]
    fn defaults_apply_when_unset() {
        let config = Config::from_lookup(|_| None).unwrap();
        assert_eq!(config.bind, DEFAULT_BIND.parse().unwrap());
        assert_eq!(config.web_dir, PathBuf::from(DEFAULT_WEB_DIR));
        assert_eq!(config.data_dir, PathBuf::from(DEFAULT_DATA_DIR));
        assert_eq!(
            config.config_file,
            PathBuf::from(DEFAULT_DATA_DIR).join(CONFIG_FILE)
        );
    }

    #[test]
    fn config_file_follows_data_dir_unless_set() {
        let config =
            Config::from_lookup(|key| (key == DATA_DIR_ENV).then(|| "/var/lib/n".into())).unwrap();
        assert_eq!(config.config_file, PathBuf::from("/var/lib/n/nunatak.toml"));
        let config = Config::from_lookup(|key| match key {
            DATA_DIR_ENV => Some("/var/lib/n".into()),
            CONFIG_ENV => Some("/etc/nunatak.toml".into()),
            _ => None,
        })
        .unwrap();
        assert_eq!(config.config_file, PathBuf::from("/etc/nunatak.toml"));
    }

    #[test]
    fn volumes_parse_from_toml() {
        let text = r#"
            [[volume]]
            name = "fast"
            path = "/data/fast"
            roles = ["download"]
            budget = "800 GB"

            [[volume]]
            name = "bulk"
            path = "/data/bulk"
            roles = ["archive"]
            budget = 40000000000000
        "#;
        let vols = parse_file(Path::new("t.toml"), text).unwrap().volumes;
        assert_eq!(vols.len(), 2);
        assert_eq!(vols[0].budget, 800_000_000_000);
        assert_eq!(vols[1].budget, 40_000_000_000_000);
        assert_eq!(vols[1].roles, vec![storage::Role::Archive]);
    }

    #[test]
    fn bad_volume_files_are_rejected() {
        let p = Path::new("t.toml");
        // Unknown key.
        assert!(matches!(
            parse_file(
                p,
                "[[volume]]\nname = \"a\"\npath = \"/a\"\nroles = [\"download\", \"archive\"]\nbudget = 1\nspeed = \"fast\"\n"
            ),
            Err(ConfigError::Parse { .. })
        ));
        // Unknown role.
        assert!(matches!(
            parse_file(
                p,
                "[[volume]]\nname = \"a\"\npath = \"/a\"\nroles = [\"cache\"]\nbudget = 1\n"
            ),
            Err(ConfigError::Parse { .. })
        ));
        // Parses, but no archive role anywhere.
        assert!(matches!(
            parse_file(
                p,
                "[[volume]]\nname = \"a\"\npath = \"/a\"\nroles = [\"download\"]\nbudget = \"1 GB\"\n"
            ),
            Err(ConfigError::Storage { .. })
        ));
    }

    #[test]
    fn missing_file_means_no_volumes() {
        let dir = tempfile::tempdir().unwrap();
        let file = load_file(&dir.path().join("none.toml")).unwrap();
        assert!(file.volumes.is_empty());
        assert_eq!(file.openface, openface::Settings::default());
    }

    #[test]
    fn openface_settings_parse() {
        let file = parse_file(
            Path::new("t.toml"),
            "[openface]\nenabled = false\ninterval_minutes = 5\n",
        )
        .unwrap();
        assert!(!file.openface.enabled);
        assert_eq!(file.openface.url, openface::DEFAULT_URL);
        // Intervals below ten minutes are raised to ten.
        assert_eq!(file.openface.interval().as_secs(), 600);
    }

    #[test]
    fn pirateface_settings_parse() {
        let file = parse_file(Path::new("t.toml"), "[pirateface]\ninterval_hours = 1\n").unwrap();
        assert!(file.pirateface.enabled);
        // Pirate Face asks tools to check no more than every six hours.
        assert_eq!(file.pirateface.interval().as_secs(), 6 * 3600);
        let file = load_file(Path::new("/nonexistent/nunatak.toml")).unwrap();
        assert_eq!(file.pirateface, pirateface::Settings::default());
    }

    #[test]
    fn engine_settings_parse() {
        let file = parse_file(
            Path::new("t.toml"),
            "[engine]\nlisten_port = 51413\ndht = false\ndownload_rate_limit = \"50 MB\"\n",
        )
        .unwrap();
        assert_eq!(file.engine.listen_port, 51413);
        assert!(!file.engine.dht && file.engine.lsd);
        assert_eq!(file.engine.download_rate_limit, 50_000_000);
        assert_eq!(file.engine.upload_rate_limit, 0);
        assert!(matches!(
            parse_file(Path::new("t.toml"), "[engine]\nport = 1\n"),
            Err(ConfigError::Parse { .. })
        ));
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
