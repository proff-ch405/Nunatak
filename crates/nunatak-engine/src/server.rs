//! The helper's main loop: reads requests, drives the session, writes
//! replies and events. See `nunatak-engine-proto` for the message format.

use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{Receiver, RecvTimeoutError, TryRecvError};
use std::time::{Duration, Instant};

use base64::Engine as _;
use cxx::UniquePtr;
use nunatak_engine_proto::{
    AddTorrent, Command, Event, FileInfo, Message, PROTOCOL_VERSION, Request, Response, Settings,
    Source, TorrentState, TorrentStatus,
};

use crate::ffi::bridge::{self, AlertKind, Engine};

/// The helper's version, taken from the crate manifest.
pub const VERSION: &str = env!("CARGO_PKG_VERSION");

/// How often to ask libtorrent for status changes.
const UPDATE_INTERVAL: Duration = Duration::from_secs(1);
/// How often to save resume data for torrents that changed.
const SAVE_INTERVAL: Duration = Duration::from_secs(300);
/// How long to wait for alerts between checks for requests.
const ALERT_WAIT_MS: i32 = 50;
/// How long to wait for resume data at shutdown.
const SHUTDOWN_SAVE_TIMEOUT: Duration = Duration::from_secs(15);
/// Resume data files live here, under the state directory.
const RESUME_DIR: &str = "resume";

/// Converts protocol settings to the shim's.
pub fn session_config(s: &Settings) -> bridge::SessionConfig {
    let clamp = |v: u64| i32::try_from(v).unwrap_or(i32::MAX);
    bridge::SessionConfig {
        listen_interfaces: s.listen_interfaces.clone(),
        outgoing_interfaces: s.outgoing_interfaces.clone(),
        user_agent: format!(
            "Nunatak/{VERSION} libtorrent/{}",
            bridge::libtorrent_version()
        ),
        dht: s.dht,
        lsd: s.lsd,
        upnp: s.upnp,
        natpmp: s.natpmp,
        download_rate_limit: clamp(s.download_rate_limit),
        upload_rate_limit: clamp(s.upload_rate_limit),
        connections_limit: i32::try_from(s.connections_limit).unwrap_or(i32::MAX),
        posix_disk_io: s.posix_disk_io,
        paused: s.paused,
    }
}

/// Converts a protocol add request to the shim's, without resume data.
pub fn add_params(add: &AddTorrent) -> Result<bridge::AddParams, String> {
    let mut params = bridge::AddParams {
        save_path: add.save_path.clone(),
        file_priorities: add.file_priorities.clone(),
        seed_mode: add.seed_mode,
        paused: add.paused,
        stop_at_metadata: add.stop_at_metadata,
        ..Default::default()
    };
    match &add.source {
        Source::Metainfo { data } => {
            params.metainfo = base64::engine::general_purpose::STANDARD
                .decode(data)
                .map_err(|e| format!("metainfo is not valid base64: {e}"))?;
        }
        Source::Magnet { uri } => params.magnet = uri.clone(),
    }
    if params.save_path.is_empty() {
        return Err("save_path is empty".to_owned());
    }
    Ok(params)
}

pub fn torrent_status(s: &bridge::Status) -> TorrentStatus {
    let state = match s.state {
        1 => TorrentState::CheckingFiles,
        2 => TorrentState::DownloadingMetadata,
        3 => TorrentState::Downloading,
        4 => TorrentState::Finished,
        5 => TorrentState::Seeding,
        7 => TorrentState::CheckingResumeData,
        _ => TorrentState::Unknown,
    };
    let count = |v: i32| u32::try_from(v).unwrap_or(0);
    let known = |v: i32| u32::try_from(v).ok();
    let bytes = |v: i64| u64::try_from(v).unwrap_or(0);
    TorrentStatus {
        torrent: s.torrent.clone(),
        name: s.name.clone(),
        state,
        paused: s.paused,
        has_metadata: s.has_metadata,
        progress_ppm: s.progress_ppm,
        total_wanted: bytes(s.total_wanted),
        total_wanted_done: bytes(s.total_wanted_done),
        download_rate: bytes(s.download_rate),
        upload_rate: bytes(s.upload_rate),
        all_time_upload: bytes(s.all_time_upload),
        all_time_download: bytes(s.all_time_download),
        peers: count(s.peers),
        seeds: count(s.seeds),
        swarm_seeds: known(s.swarm_seeds),
        swarm_peers: known(s.swarm_peers),
        error: (!s.error.is_empty()).then(|| s.error.clone()),
        save_path: s.save_path.clone(),
    }
}

fn file_info(f: &bridge::File) -> FileInfo {
    FileInfo {
        index: f.index,
        path: f.path.clone(),
        size: u64::try_from(f.size).unwrap_or(0),
        pad: f.pad,
        done: u64::try_from(f.done).unwrap_or(0),
    }
}

/// Torrent names come from libtorrent as hex, but they are also used as
/// file names, so check anyway.
fn is_torrent_name(name: &str) -> bool {
    matches!(name.len(), 40 | 64) && name.bytes().all(|b| b.is_ascii_hexdigit())
}

struct Server<W: Write> {
    out: W,
    resume_dir: PathBuf,
    engine: Option<UniquePtr<Engine>>,
    last_update: Instant,
    last_save: Instant,
    /// Replies from torrent creations running on their own threads.
    created_tx: std::sync::mpsc::Sender<(u64, Result<Response, String>)>,
    created_rx: Receiver<(u64, Result<Response, String>)>,
}

/// Runs until a `shutdown` request, or until `input` closes.
pub fn run(state_dir: &Path, input: Receiver<String>, out: impl Write) -> io::Result<()> {
    let resume_dir = state_dir.join(RESUME_DIR);
    std::fs::create_dir_all(&resume_dir)?;
    let (created_tx, created_rx) = std::sync::mpsc::channel();
    let mut server = Server {
        out,
        resume_dir,
        engine: None,
        last_update: Instant::now(),
        last_save: Instant::now(),
        created_tx,
        created_rx,
    };
    server.emit_event(Event::Ready {
        version: VERSION.to_owned(),
        libtorrent: bridge::libtorrent_version(),
        protocol: PROTOCOL_VERSION,
    })?;

    loop {
        // Requests first, so a busy swarm cannot starve them.
        loop {
            let line = if server.engine.is_some() {
                match input.try_recv() {
                    Ok(line) => line,
                    Err(TryRecvError::Empty) => break,
                    Err(TryRecvError::Disconnected) => return server.stop(None),
                }
            } else {
                match input.recv_timeout(Duration::from_millis(100)) {
                    Ok(line) => line,
                    Err(RecvTimeoutError::Timeout) => break,
                    Err(RecvTimeoutError::Disconnected) => return server.stop(None),
                }
            };
            let request: Request = match serde_json::from_str(&line) {
                Ok(r) => r,
                Err(e) => {
                    tracing::warn!("ignoring a line that is not a request: {e}");
                    continue;
                }
            };
            if request.command == Command::Shutdown {
                return server.stop(Some(request.id));
            }
            if let Command::CreateTorrent { path, piece_size } = request.command {
                let tx = server.created_tx.clone();
                std::thread::spawn(move || {
                    let _ = tx.send((request.id, create(&path, piece_size)));
                });
                continue;
            }
            let result = server.handle(request.command);
            server.emit(&Message::Reply {
                id: request.id,
                result,
            })?;
        }

        while let Ok((id, result)) = server.created_rx.try_recv() {
            server.emit(&Message::Reply { id, result })?;
        }
        let Some(engine) = server.engine.as_mut() else {
            continue;
        };
        engine.pin_mut().wait_for_alert(ALERT_WAIT_MS);
        if server.last_update.elapsed() >= UPDATE_INTERVAL {
            engine.pin_mut().post_updates();
            server.last_update = Instant::now();
        }
        if server.last_save.elapsed() >= SAVE_INTERVAL {
            engine.pin_mut().save_resume_all();
            server.last_save = Instant::now();
        }
        server.pump()?;
    }
}

impl<W: Write> Server<W> {
    fn emit(&mut self, message: &Message) -> io::Result<()> {
        serde_json::to_writer(&mut self.out, message)?;
        self.out.write_all(b"\n")?;
        self.out.flush()
    }

    fn emit_event(&mut self, event: Event) -> io::Result<()> {
        self.emit(&Message::Event { event })
    }

    fn engine(&mut self) -> Result<std::pin::Pin<&mut Engine>, String> {
        match self.engine.as_mut() {
            Some(e) => Ok(e.pin_mut()),
            None => Err("the session has not been configured yet".to_owned()),
        }
    }

    fn handle(&mut self, command: Command) -> Result<Response, String> {
        let err = |e: cxx::Exception| e.what().to_owned();
        match command {
            Command::Configure(settings) => {
                let config = session_config(&settings);
                match self.engine.as_mut() {
                    Some(e) => e.pin_mut().apply_config(&config),
                    None => self.engine = Some(bridge::new_engine(&config).map_err(err)?),
                }
                Ok(Response::Done)
            }
            Command::Add(add) => {
                let mut params = add_params(&add)?;
                let name = bridge::source_id(&params).map_err(err)?;
                if is_torrent_name(&name)
                    && let Ok(bytes) = std::fs::read(self.resume_path(&name))
                {
                    params.resume = bytes;
                }
                let torrent = self.engine()?.add_torrent(&params).map_err(err)?;
                Ok(Response::Added { torrent })
            }
            Command::Remove {
                torrent,
                delete_files,
            } => {
                self.engine()?
                    .remove_torrent(&torrent, delete_files)
                    .map_err(err)?;
                Ok(Response::Done)
            }
            Command::Pause { torrent } => {
                self.engine()?.pause_torrent(&torrent).map_err(err)?;
                Ok(Response::Done)
            }
            Command::Resume { torrent } => {
                self.engine()?.resume_torrent(&torrent).map_err(err)?;
                Ok(Response::Done)
            }
            Command::SetSavePath { torrent, save_path } => {
                if save_path.is_empty() {
                    return Err("save_path is empty".to_owned());
                }
                self.engine()?
                    .set_save_path(&torrent, &save_path)
                    .map_err(err)?;
                Ok(Response::Done)
            }
            Command::RenameFile {
                torrent,
                index,
                path,
            } => {
                if path.is_empty() {
                    return Err("path is empty".to_owned());
                }
                self.engine()?
                    .rename_file(&torrent, index, &path)
                    .map_err(err)?;
                Ok(Response::Done)
            }
            Command::AddTracker { torrent, url } => {
                if !(url.starts_with("http://")
                    || url.starts_with("https://")
                    || url.starts_with("udp://"))
                {
                    return Err("a tracker URL starts with http, https or udp".to_owned());
                }
                self.engine()?.add_tracker(&torrent, &url).map_err(err)?;
                Ok(Response::Done)
            }
            Command::Recheck { torrent } => {
                self.engine()?.recheck_torrent(&torrent).map_err(err)?;
                Ok(Response::Done)
            }
            Command::SetFilePriorities {
                torrent,
                priorities,
            } => {
                if priorities.iter().any(|&p| p > 7) {
                    return Err("file priorities run from 0 to 7".to_owned());
                }
                self.engine()?
                    .set_file_priorities(&torrent, &priorities)
                    .map_err(err)?;
                Ok(Response::Done)
            }
            Command::ConnectPeer { torrent, addr } => {
                self.engine()?
                    .connect_peer(&torrent, &addr.ip().to_string(), addr.port())
                    .map_err(err)?;
                Ok(Response::Done)
            }
            Command::Files { torrent } => {
                let files = self.engine()?.files(&torrent).map_err(err)?;
                Ok(Response::Files {
                    files: files.iter().map(file_info).collect(),
                })
            }
            Command::Status => {
                let statuses = self.engine()?.statuses();
                Ok(Response::Status {
                    torrents: statuses.iter().map(torrent_status).collect(),
                })
            }
            Command::SaveResume => {
                self.engine()?.save_resume_all();
                self.last_save = Instant::now();
                Ok(Response::Done)
            }
            Command::Shutdown | Command::CreateTorrent { .. } => {
                unreachable!("handled by the loop")
            }
        }
    }

    fn resume_path(&self, name: &str) -> PathBuf {
        self.resume_dir.join(format!("{name}.resume"))
    }

    fn write_resume(&self, name: &str, data: &[u8]) -> io::Result<()> {
        let path = self.resume_path(name);
        let tmp = path.with_extension("resume.tmp");
        std::fs::write(&tmp, data)?;
        std::fs::rename(&tmp, &path)
    }

    /// Reports pending alerts. Returns how many answered a resume-data
    /// request.
    fn pump(&mut self) -> io::Result<usize> {
        let Some(engine) = self.engine.as_mut() else {
            return Ok(0);
        };
        let mut alerts = Vec::new();
        let mut statuses = Vec::new();
        engine.pin_mut().pop_alerts(&mut alerts, &mut statuses);

        let mut resume_answers = 0;
        for a in alerts {
            let torrent = a.torrent.clone();
            let event = match a.kind {
                AlertKind::Listening => Event::Listening {
                    address: a.message,
                    port: u16::try_from(a.port).unwrap_or(0),
                },
                AlertKind::ListenFailed => {
                    tracing::warn!("{}", a.message);
                    Event::ListenFailed {
                        address: String::new(),
                        message: a.message,
                    }
                }
                AlertKind::MetadataReceived => Event::MetadataReceived { torrent },
                AlertKind::Checked => Event::Checked { torrent },
                AlertKind::FileCompleted => Event::FileCompleted {
                    torrent,
                    index: u32::try_from(a.index).unwrap_or(0),
                },
                AlertKind::Finished => Event::Finished { torrent },
                AlertKind::FileRenamed => Event::FileRenamed {
                    torrent,
                    index: u32::try_from(a.index).unwrap_or(0),
                    path: a.message,
                },
                AlertKind::FileRenameFailed => {
                    tracing::warn!(torrent = %torrent, index = a.index, "cannot move a file: {}", a.message);
                    Event::FileRenameFailed {
                        torrent,
                        index: u32::try_from(a.index).unwrap_or(0),
                        message: a.message,
                    }
                }
                AlertKind::Removed => {
                    if is_torrent_name(&torrent) {
                        let _ = std::fs::remove_file(self.resume_path(&torrent));
                    }
                    Event::Removed { torrent }
                }
                AlertKind::TorrentError => {
                    tracing::warn!(torrent = %torrent, "{}", a.message);
                    Event::TorrentError {
                        torrent,
                        message: a.message,
                    }
                }
                AlertKind::ResumeData => {
                    resume_answers += 1;
                    if is_torrent_name(&torrent)
                        && let Err(e) = self.write_resume(&torrent, &a.data)
                    {
                        tracing::warn!(torrent = %torrent, "cannot save resume data: {e}");
                    }
                    continue;
                }
                AlertKind::ResumeSkipped => {
                    resume_answers += 1;
                    continue;
                }
                AlertKind::ResumeFailed => {
                    resume_answers += 1;
                    tracing::warn!(torrent = %torrent, "cannot save resume data: {}", a.message);
                    continue;
                }
                AlertKind::Notice => {
                    tracing::info!("{}", a.message);
                    Event::Notice { message: a.message }
                }
                _ => continue,
            };
            self.emit_event(event)?;
        }
        if !statuses.is_empty() {
            self.emit_event(Event::Status {
                torrents: statuses.iter().map(torrent_status).collect(),
            })?;
        }
        Ok(resume_answers)
    }

    /// Saves resume data, stops the session and answers the shutdown
    /// request, if there was one.
    fn stop(mut self, reply_to: Option<u64>) -> io::Result<()> {
        if let Some(engine) = self.engine.as_mut() {
            engine.pin_mut().pause_session();
            let mut waiting = engine.pin_mut().save_resume_all();
            let deadline = Instant::now() + SHUTDOWN_SAVE_TIMEOUT;
            while waiting > 0 && Instant::now() < deadline {
                if let Some(engine) = self.engine.as_mut() {
                    engine.pin_mut().wait_for_alert(100);
                }
                // The daemon may already be gone; keep saving regardless.
                let answered = self.pump().unwrap_or(0);
                waiting = waiting.saturating_sub(answered);
            }
            if waiting > 0 {
                tracing::warn!("{waiting} torrents did not save resume data before shutdown");
            }
        }
        // Dropping the session waits for trackers to hear that we stopped.
        self.engine = None;
        if let Some(id) = reply_to {
            self.emit(&Message::Reply {
                id,
                result: Ok(Response::Done),
            })?;
        }
        Ok(())
    }
}

/// Builds a `.torrent` of `path` and names it as `Add` would.
fn create(path: &str, piece_size: u32) -> Result<Response, String> {
    use base64::Engine as _;
    let err = |e: cxx::Exception| e.what().to_owned();
    let piece_size = i32::try_from(piece_size).map_err(|_| "piece size too large".to_owned())?;
    let metainfo = bridge::create_torrent(path, piece_size, &[]).map_err(err)?;
    let params = bridge::AddParams {
        metainfo: metainfo.clone(),
        ..Default::default()
    };
    let torrent = bridge::source_id(&params).map_err(err)?;
    Ok(Response::Created {
        torrent,
        metainfo: base64::engine::general_purpose::STANDARD.encode(metainfo),
    })
}
