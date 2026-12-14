//! Runs the `nunatak-engine` helper: finds it, starts it, restarts it if it
//! exits, and asks it to save its state when the daemon stops.
//!
//! The pipelines talk to the engine through [`TorrentEngine`], so they do
//! not depend on libtorrent or on the helper process. Tests use a fake.

use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::Arc;
use std::time::{Duration, Instant};

use nunatak_engine_proto::client::{ClientError, EngineProcess};
use nunatak_engine_proto::{AddTorrent, Command, Event, FileInfo, Response, TorrentStatus};
use serde::{Deserialize, Serialize};
use tokio::sync::watch;
use tokio::task::JoinHandle;

/// File name of the helper binary.
pub const BINARY: &str = "nunatak-engine";
/// How long the engine gets to save resume data when the daemon stops.
pub const SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(30);
const FIRST_BACKOFF: Duration = Duration::from_secs(1);
/// How long making a `.torrent` may take: hashing terabytes over a slow
/// share takes hours.
const CREATE_TIMEOUT: Duration = Duration::from_secs(48 * 3600);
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
/// max_active_seeds = 0          # finished torrents seeding at once; 0 for all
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
    /// Finished torrents that seed at once; the rest are paused, those
    /// with the fewest seeders in their swarm running first. 0 means all.
    pub max_active_seeds: u32,
    /// Every torrent paused, while the VPN is down. Set at run time, never
    /// from the config file.
    #[serde(skip)]
    pub hold: bool,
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
            max_active_seeds: 0,
            hold: false,
        }
    }
}

impl Settings {
    /// These settings listening on `port` instead: every address in
    /// `listen_interfaces` gets it, or `listen_port` when that is not set.
    pub fn with_port(&self, port: u16) -> Settings {
        let mut s = self.clone();
        s.listen_port = port;
        s.listen_interfaces = self.listen_interfaces.as_ref().map(|list| {
            list.split(',')
                .map(|entry| {
                    let entry = entry.trim();
                    match entry.rsplit_once(':') {
                        // `[::1]:6881` or `10.0.0.2:6881`; a bare IPv6
                        // address has no port to replace.
                        Some((host, _))
                            if !host.is_empty() && (!host.contains(':') || host.ends_with(']')) =>
                        {
                            format!("{host}:{port}")
                        }
                        _ => format!("{entry}:{port}"),
                    }
                })
                .collect::<Vec<_>>()
                .join(",")
        });
        s
    }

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
            paused: self.hold,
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
    /// Every torrent is paused because the VPN is down.
    pub held: bool,
    /// Recent files the engine could not move (newest last), for the jobs
    /// that asked.
    pub rename_failures: Vec<RenameFailure>,
}

/// A file the engine could not move to where it was asked.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct RenameFailure {
    pub torrent: String,
    pub index: u32,
    pub message: String,
}

/// How many rename failures `Status` keeps.
const RENAME_FAILURES_KEPT: usize = 200;

impl Status {
    pub fn new(state: State) -> Self {
        Self {
            state,
            version: None,
            libtorrent: None,
            listening: Vec::new(),
            restarts: 0,
            last_error: None,
            held: false,
            rename_failures: Vec::new(),
        }
    }
}

/// Why a request to the engine did not succeed.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum EngineError {
    /// The engine is not running, or stopped while answering. Worth
    /// trying again later.
    #[error("the torrent engine is not available: {0}")]
    Unavailable(String),
    /// The engine refused the request.
    #[error("the torrent engine refused: {0}")]
    Refused(String),
    /// The engine answered with a reply of the wrong kind.
    #[error("unexpected reply from the torrent engine")]
    Unexpected,
}

pub type EngineFuture<'a, T> = Pin<Box<dyn Future<Output = Result<T, EngineError>> + Send + 'a>>;

/// A BitTorrent engine, as the pipelines see it. The commands are those of
/// the helper's protocol, so another engine only has to answer them.
pub trait TorrentEngine: Send + Sync {
    fn request(&self, command: Command) -> EngineFuture<'_, Response>;
}

impl dyn TorrentEngine {
    /// Adds a torrent and returns its name.
    pub async fn add(&self, add: AddTorrent) -> Result<String, EngineError> {
        match self.request(Command::Add(add)).await? {
            Response::Added { torrent } => Ok(torrent),
            _ => Err(EngineError::Unexpected),
        }
    }

    pub async fn remove(&self, torrent: &str, delete_files: bool) -> Result<(), EngineError> {
        self.request(Command::Remove {
            torrent: torrent.to_owned(),
            delete_files,
        })
        .await
        .map(|_| ())
    }

    pub async fn files(&self, torrent: &str) -> Result<Vec<FileInfo>, EngineError> {
        match self
            .request(Command::Files {
                torrent: torrent.to_owned(),
            })
            .await?
        {
            Response::Files { files } => Ok(files),
            _ => Err(EngineError::Unexpected),
        }
    }

    /// Makes a `.torrent` of a folder on disk. Returns the name the engine
    /// will give it and its bytes.
    pub async fn create_torrent(&self, path: &str) -> Result<(String, Vec<u8>), EngineError> {
        use base64::Engine as _;
        match self
            .request(Command::CreateTorrent {
                path: path.to_owned(),
                piece_size: 0,
            })
            .await?
        {
            Response::Created { torrent, metainfo } => {
                let bytes = base64::engine::general_purpose::STANDARD
                    .decode(metainfo)
                    .map_err(|_| EngineError::Unexpected)?;
                Ok((torrent, bytes))
            }
            _ => Err(EngineError::Unexpected),
        }
    }

    pub async fn status(&self) -> Result<Vec<TorrentStatus>, EngineError> {
        match self.request(Command::Status).await? {
            Response::Status { torrents } => Ok(torrents),
            _ => Err(EngineError::Unexpected),
        }
    }
}

/// An engine that is never available, for when it is turned off or missing.
pub struct NoEngine;

impl TorrentEngine for NoEngine {
    fn request(&self, _command: Command) -> EngineFuture<'_, Response> {
        Box::pin(async {
            Err(EngineError::Unavailable(
                "turned off or not installed".into(),
            ))
        })
    }
}

/// The helper process the supervisor is running, if any.
#[derive(Clone)]
pub struct EngineHandle {
    current: watch::Receiver<Option<Arc<EngineProcess>>>,
}

impl TorrentEngine for EngineHandle {
    fn request(&self, command: Command) -> EngineFuture<'_, Response> {
        let engine = self.current.borrow().clone();
        Box::pin(async move {
            let Some(engine) = engine else {
                return Err(EngineError::Unavailable("not running".into()));
            };
            // Making a torrent reads every byte of its files.
            let timeout = match command {
                Command::CreateTorrent { .. } => CREATE_TIMEOUT,
                _ => nunatak_engine_proto::client::REPLY_TIMEOUT,
            };
            engine
                .request_with_timeout(command, timeout)
                .await
                .map_err(|e| match e {
                    ClientError::Engine(message) => EngineError::Refused(message),
                    other => EngineError::Unavailable(other.to_string()),
                })
        })
    }
}

/// A running supervisor.
pub struct Supervisor {
    status: watch::Receiver<Status>,
    port: PortControl,
    current: watch::Receiver<Option<Arc<EngineProcess>>>,
    stop: watch::Sender<bool>,
    task: JoinHandle<()>,
}

impl Supervisor {
    pub fn status(&self) -> watch::Receiver<Status> {
        self.status.clone()
    }

    /// Sends requests to whichever helper process is running.
    pub fn handle(&self) -> EngineHandle {
        EngineHandle {
            current: self.current.clone(),
        }
    }

    /// Changes the listen port while running, such as to follow a VPN's
    /// forwarded port.
    pub fn port_control(&self) -> PortControl {
        self.port.clone()
    }

    /// Asks the engine to save its state and exit, and waits for it.
    pub async fn stop(self) {
        let _ = self.stop.send(true);
        if let Err(e) = self.task.await {
            tracing::error!("engine supervisor failed: {e}");
        }
    }
}

/// What can change while the engine runs: the listen port, which `None`
/// returns to the config file's, and a hold that pauses every torrent.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Live {
    pub port: Option<u16>,
    pub hold: bool,
    /// A lower download rate than the config file's, bytes per second,
    /// while the archive is behind.
    pub download_limit: Option<u64>,
    /// Download and upload rates set from the web UI, replacing the config
    /// file's. Bytes per second; 0 for none.
    pub rates: Option<(u64, u64)>,
}

/// Changes the engine's listen port or holds its torrents while it runs,
/// such as to follow a VPN.
#[derive(Clone)]
pub struct PortControl(Arc<watch::Sender<Live>>);

impl PortControl {
    /// A control and the receiving end, for a supervisor or a test.
    pub fn new() -> (Self, watch::Receiver<Live>) {
        let (tx, rx) = watch::channel(Live::default());
        (Self(Arc::new(tx)), rx)
    }

    pub fn set(&self, port: Option<u16>) {
        self.0.send_if_modified(|l| {
            let changed = l.port != port;
            l.port = port;
            changed
        });
    }

    pub fn get(&self) -> Option<u16> {
        self.0.borrow().port
    }

    /// Pauses every torrent (true) or lets them run again (false).
    pub fn set_hold(&self, hold: bool) {
        self.0.send_if_modified(|l| {
            let changed = l.hold != hold;
            l.hold = hold;
            changed
        });
    }

    pub fn held(&self) -> bool {
        self.0.borrow().hold
    }

    /// Replaces the config file's download and upload rates, or goes back
    /// to them with None.
    pub fn set_rates(&self, rates: Option<(u64, u64)>) {
        self.0.send_if_modified(|l| {
            let changed = l.rates != rates;
            l.rates = rates;
            changed
        });
    }

    /// Holds downloads to `limit` bytes per second, or lifts that with None.
    pub fn set_download_limit(&self, limit: Option<u64>) {
        self.0.send_if_modified(|l| {
            let changed = l.download_limit != limit;
            l.download_limit = limit;
            changed
        });
    }
}

/// Starts the supervisor. `state_dir` holds the engine's resume data and
/// must be on local storage.
pub fn start(settings: Settings, state_dir: PathBuf) -> Supervisor {
    let (status_tx, status) = watch::channel(Status::new(State::Starting));
    let (stop, stop_rx) = watch::channel(false);
    let (current_tx, current) = watch::channel(None);
    let (port, port_rx) = PortControl::new();
    let task = tokio::spawn(supervise(
        settings, state_dir, status_tx, current_tx, stop_rx, port_rx,
    ));
    Supervisor {
        port,
        status,
        current,
        stop,
        task,
    }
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
    current: watch::Sender<Option<Arc<EngineProcess>>>,
    mut stop: watch::Receiver<bool>,
    mut port: watch::Receiver<Live>,
) {
    let current_settings = |live: Live| {
        let mut s = match live.port {
            Some(p) => settings.with_port(p),
            None => settings.clone(),
        };
        s.hold = live.hold;
        if let Some((down, up)) = live.rates {
            s.download_rate_limit = down;
            s.upload_rate_limit = up;
        }
        if let Some(limit) = live.download_limit {
            s.download_rate_limit = match s.download_rate_limit {
                0 => limit,
                configured => configured.min(limit),
            };
        }
        s
    };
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
        let launch_settings = current_settings(*port.borrow_and_update());
        let error = match launch(&binary, &state_dir, &launch_settings).await {
            Ok(engine) => {
                let engine = Arc::new(engine);
                let info = engine.info().clone();
                tracing::info!(
                    version = %info.version,
                    libtorrent = %info.libtorrent,
                    "torrent engine running"
                );
                current.send_replace(Some(engine.clone()));
                status.send_modify(|s| {
                    s.state = State::Running;
                    s.version = Some(info.version);
                    s.libtorrent = Some(info.libtorrent);
                    s.held = launch_settings.hold;
                });
                let outcome =
                    watch_engine(&engine, &status, &mut stop, &mut port, &current_settings).await;
                current.send_replace(None);
                match outcome {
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
    port: &mut watch::Receiver<Live>,
    settings_for: &impl Fn(Live) -> Settings,
) -> Outcome {
    let mut events = engine.subscribe();
    loop {
        tokio::select! {
            // A dropped sender also means stop.
            _ = stop.changed() => return Outcome::Stop,
            Ok(()) = port.changed() => {
                let wanted = *port.borrow_and_update();
                let settings = settings_for(wanted);
                tracing::info!(
                    port = settings.listen_port,
                    hold = settings.hold,
                    "torrent engine: applying settings"
                );
                status.send_modify(|s| {
                    s.listening.clear();
                    s.held = settings.hold;
                });
                if let Err(e) = engine
                    .request(Command::Configure(settings.engine_settings()))
                    .await
                {
                    tracing::warn!("cannot change the listen port: {e}");
                    status.send_modify(|s| s.last_error = Some(format!("cannot change the listen port: {e}")));
                }
            }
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
                Ok(Event::FileRenameFailed { torrent, index, message }) => {
                    status.send_modify(|s| {
                        s.rename_failures.push(RenameFailure { torrent, index, message });
                        let extra = s.rename_failures.len().saturating_sub(RENAME_FAILURES_KEPT);
                        s.rename_failures.drain(..extra);
                    });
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
    fn a_new_port_replaces_every_configured_one() {
        let s = Settings::default().with_port(40000);
        assert_eq!(
            s.engine_settings().listen_interfaces,
            "0.0.0.0:40000,[::]:40000"
        );
        let s = Settings {
            listen_interfaces: Some("10.0.0.2:1234, [::1]:1234,tun0".into()),
            ..Settings::default()
        }
        .with_port(5914);
        assert_eq!(
            s.engine_settings().listen_interfaces,
            "10.0.0.2:5914,[::1]:5914,tun0:5914"
        );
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
