//! Runs the `nunatak-engine` helper: finds it, starts it, restarts it if it
//! exits, and asks it to save its state when the daemon stops.
//!
//! The engine has no torrents of its own yet. Downloads are added by the
//! pipelines, which are not built.

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use nunatak_engine_proto::client::EngineProcess;
use nunatak_engine_proto::{Command, Event};
use serde::{Deserialize, Serialize};
use tokio::sync::watch;
use tokio::task::JoinHandle;

/// File name of the helper binary.
pub const BINARY: &str = "nunatak-engine";
/// How long the engine gets to save resume data when the daemon stops.
pub const SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(30);
const FIRST_BACKOFF: Duration = Duration::from_secs(1);
const MAX_BACKOFF: Duration = Duration::from_secs(60);
/// A run this long resets the restart backoff.
const STABLE_RUN: Duration = Duration::from_secs(300);

/// The `[engine]` section of the config file.
///
/// ```toml
/// [engine]                      # optional; these are the defaults
/// enabled = true
/// listen_port = 6881
/// dht = true
/// lsd = true
/// upnp = false
/// natpmp = false
/// download_rate_limit = 0       # per second, such as "50 MB"; 0 for none
/// upload_rate_limit = 0
/// ```
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Settings {
    pub enabled: bool,
    /// Path of the helper. By default it is looked for next to `nunatakd`,
    /// then on `PATH`.
    pub binary: Option<PathBuf>,
    /// Port for incoming peers, TCP and UDP, on all addresses.
    pub listen_port: u16,
    /// libtorrent `listen_interfaces`, replacing `listen_port` when set,
    /// such as `"10.2.0.2:51413"`.
    pub listen_interfaces: Option<String>,
    /// Network device or address outgoing peer connections must use, such
    /// as a VPN's `tun0`. Empty means any.
    pub outgoing_interface: String,
    pub dht: bool,
    pub lsd: bool,
    pub upnp: bool,
    pub natpmp: bool,
    #[serde(deserialize_with = "crate::storage::size::deserialize")]
    pub download_rate_limit: u64,
    #[serde(deserialize_with = "crate::storage::size::deserialize")]
    pub upload_rate_limit: u64,
    /// Peer connections across all torrents; 0 keeps libtorrent's default.
    pub connections_limit: u32,
    /// Plain reads and writes instead of memory-mapped files.
    pub posix_disk_io: bool,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            enabled: true,
            binary: None,
            listen_port: 6881,
            listen_interfaces: None,
            outgoing_interface: String::new(),
            dht: true,
            lsd: true,
            upnp: false,
            natpmp: false,
            download_rate_limit: 0,
            upload_rate_limit: 0,
            connections_limit: 0,
            posix_disk_io: false,
        }
    }
}

impl Settings {
    /// The settings the engine is configured with.
    pub fn engine_settings(&self) -> nunatak_engine_proto::Settings {
        let port = self.listen_port;
        nunatak_engine_proto::Settings {
            listen_interfaces: self
                .listen_interfaces
                .clone()
                .unwrap_or_else(|| format!("0.0.0.0:{port},[::]:{port}")),
            outgoing_interfaces: self.outgoing_interface.clone(),
            dht: self.dht,
            lsd: self.lsd,
            upnp: self.upnp,
            natpmp: self.natpmp,
            download_rate_limit: self.download_rate_limit,
            upload_rate_limit: self.upload_rate_limit,
            connections_limit: self.connections_limit,
            posix_disk_io: self.posix_disk_io,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum State {
    /// Turned off in the config file.
    Disabled,
    /// The helper binary was not found.
    Missing,
    Starting,
    Running,
    /// Waiting to start again after the helper exited or failed to start.
    Restarting,
    Stopped,
}

/// What `/api/v1/engine` reports.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Status {
    pub state: State,
    pub version: Option<String>,
    pub libtorrent: Option<String>,
    /// Addresses accepting peers, as `address:port`.
    pub listening: Vec<String>,
    pub restarts: u32,
    pub last_error: Option<String>,
}

impl Status {
    pub fn new(state: State) -> Self {
        Self {
            state,
            version: None,
            libtorrent: None,
            listening: Vec::new(),
            restarts: 0,
            last_error: None,
        }
    }
}

/// A running supervisor.
pub struct Supervisor {
    status: watch::Receiver<Status>,
    stop: watch::Sender<bool>,
    task: JoinHandle<()>,
}

impl Supervisor {
    pub fn status(&self) -> watch::Receiver<Status> {
        self.status.clone()
    }

    /// Asks the engine to save its state and exit, and waits for it.
    pub async fn stop(self) {
        let _ = self.stop.send(true);
        if let Err(e) = self.task.await {
            tracing::error!("engine supervisor failed: {e}");
        }
    }
}

/// Starts the supervisor. `state_dir` holds the engine's resume data and
/// must be on local storage.
pub fn start(settings: Settings, state_dir: PathBuf) -> Supervisor {
    let (status_tx, status) = watch::channel(Status::new(State::Starting));
    let (stop, stop_rx) = watch::channel(false);
    let task = tokio::spawn(supervise(settings, state_dir, status_tx, stop_rx));
    Supervisor { status, stop, task }
}

/// Finds the helper: the configured path, else next to the running
/// executable, else on `PATH`.
pub fn find_binary(configured: Option<&Path>) -> Option<PathBuf> {
    if let Some(path) = configured {
        return path.is_file().then(|| path.to_path_buf());
    }
    let beside = std::env::current_exe()
        .ok()
        .and_then(|exe| exe.parent().map(|dir| dir.join(BINARY)));
    let on_path = std::env::var_os("PATH")
        .into_iter()
        .flat_map(|paths| std::env::split_paths(&paths).collect::<Vec<_>>())
        .map(|dir| dir.join(BINARY));
    beside.into_iter().chain(on_path).find(|p| p.is_file())
}

async fn launch(
    binary: &Path,
    state_dir: &Path,
    settings: &Settings,
) -> Result<EngineProcess, String> {
    tokio::fs::create_dir_all(state_dir)
        .await
        .map_err(|e| format!("cannot create {}: {e}", state_dir.display()))?;
    let engine = EngineProcess::spawn(
        binary,
        &[std::ffi::OsStr::new("--state-dir"), state_dir.as_os_str()],
    )
    .await
    .map_err(|e| e.to_string())?;
    engine
        .request(Command::Configure(settings.engine_settings()))
        .await
        .map_err(|e| format!("cannot configure the engine: {e}"))?;
    Ok(engine)
}

enum Outcome {
    Stop,
    Exited(String),
}

async fn supervise(
    settings: Settings,
    state_dir: PathBuf,
    status: watch::Sender<Status>,
    mut stop: watch::Receiver<bool>,
) {
    let Some(binary) = find_binary(settings.binary.as_deref()) else {
        let where_ = match &settings.binary {
            Some(p) => p.display().to_string(),
            None => format!("next to nunatakd or on PATH as {BINARY}"),
        };
        tracing::warn!("torrent engine not found ({where_}); downloads by BitTorrent are off");
        status.send_modify(|s| {
            s.state = State::Missing;
            s.last_error = Some(format!("not found: {where_}"));
        });
        return;
    };

    let mut backoff = FIRST_BACKOFF;
    loop {
        status.send_modify(|s| {
            s.state = State::Starting;
            s.listening.clear();
        });
        let started = Instant::now();
        let error = match launch(&binary, &state_dir, &settings).await {
            Ok(engine) => {
                let info = engine.info().clone();
                tracing::info!(
                    version = %info.version,
                    libtorrent = %info.libtorrent,
                    "torrent engine running"
                );
                status.send_modify(|s| {
                    s.state = State::Running;
                    s.version = Some(info.version);
                    s.libtorrent = Some(info.libtorrent);
                });
                match watch_engine(&engine, &status, &mut stop).await {
                    Outcome::Stop => {
                        tracing::info!("stopping the torrent engine");
                        match engine.shutdown(SHUTDOWN_TIMEOUT).await {
                            Ok(exit) if exit.success() => {}
                            Ok(exit) => tracing::warn!("torrent engine stopped with {exit}"),
                            Err(e) => tracing::warn!("cannot stop the torrent engine: {e}"),
                        }
                        status.send_modify(|s| s.state = State::Stopped);
                        return;
                    }
                    Outcome::Exited(why) => why,
                }
            }
            Err(e) => e,
        };
        tracing::error!("torrent engine: {error}; restarting in {backoff:?}");
        if started.elapsed() >= STABLE_RUN {
            backoff = FIRST_BACKOFF;
        }
        status.send_modify(|s| {
            s.state = State::Restarting;
            s.restarts += 1;
            s.last_error = Some(error);
            s.listening.clear();
        });
        tokio::select! {
            () = tokio::time::sleep(backoff) => {}
            _ = stop.changed() => {
                status.send_modify(|s| s.state = State::Stopped);
                return;
            }
        }
        backoff = (backoff * 2).min(MAX_BACKOFF);
    }
}

async fn watch_engine(
    engine: &EngineProcess,
    status: &watch::Sender<Status>,
    stop: &mut watch::Receiver<bool>,
) -> Outcome {
    let mut events = engine.subscribe();
    loop {
        tokio::select! {
            // A dropped sender also means stop.
            _ = stop.changed() => return Outcome::Stop,
            exit = engine.wait() => {
                return Outcome::Exited(match exit {
                    Ok(code) => format!("exited with {code}"),
                    Err(e) => format!("exited: {e}"),
                });
            }
            event = events.recv() => match event {
                Ok(Event::Listening { address, port }) => {
                    let addr = if address.contains(':') {
                        format!("[{address}]:{port}")
                    } else {
                        format!("{address}:{port}")
                    };
                    tracing::info!(address = %addr, "torrent engine listening");
                    status.send_modify(|s| s.listening.push(addr));
                }
                Ok(Event::ListenFailed { message, .. }) => {
                    tracing::warn!("torrent engine cannot listen: {message}");
                    status.send_modify(|s| s.last_error = Some(message));
                }
                Ok(_) => {}
                Err(tokio::sync::broadcast::error::RecvError::Lagged(n)) => {
                    tracing::debug!("missed {n} engine events");
                }
                Err(tokio::sync::broadcast::error::RecvError::Closed) => {
                    std::future::pending::<()>().await;
                }
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn listen_port_sets_both_address_families() {
        let s = Settings {
            listen_port: 51413,
            ..Settings::default()
        };
        assert_eq!(
            s.engine_settings().listen_interfaces,
            "0.0.0.0:51413,[::]:51413"
        );
        let s = Settings {
            listen_interfaces: Some("10.0.0.2:1234".into()),
            ..s
        };
        assert_eq!(s.engine_settings().listen_interfaces, "10.0.0.2:1234");
    }

    #[test]
    fn a_configured_binary_must_exist() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(find_binary(Some(&dir.path().join("none"))), None);
        let file = dir.path().join("engine");
        std::fs::write(&file, b"").unwrap();
        assert_eq!(find_binary(Some(&file)), Some(file));
    }

    #[tokio::test]
    async fn a_missing_binary_is_reported() {
        let dir = tempfile::tempdir().unwrap();
        let sup = start(
            Settings {
                binary: Some(dir.path().join("none")),
                ..Settings::default()
            },
            dir.path().join("state"),
        );
        let mut status = sup.status();
        let s = status
            .wait_for(|s| s.state != State::Starting)
            .await
            .unwrap()
            .clone();
        assert_eq!(s.state, State::Missing);
        sup.stop().await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_helper_that_dies_is_restarted() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let fake = dir.path().join("fake-engine");
        std::fs::write(&fake, "#!/bin/sh\nexit 3\n").unwrap();
        std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o755)).unwrap();

        let sup = start(
            Settings {
                binary: Some(fake),
                ..Settings::default()
            },
            dir.path().join("state"),
        );
        let mut status = sup.status();
        let s = tokio::time::timeout(
            Duration::from_secs(20),
            status.wait_for(|s| s.restarts >= 2),
        )
        .await
        .expect("restarted twice")
        .unwrap()
        .clone();
        assert_eq!(s.state, State::Restarting);
        assert!(s.last_error.unwrap().contains("exited"));
        sup.stop().await;
        assert_eq!(status.borrow().state, State::Stopped);
    }
}
