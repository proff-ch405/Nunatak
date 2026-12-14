//! Messages between `nunatakd` and the `nunatak-engine` helper, and the
//! client that starts the helper and talks to it.
//!
//! The helper reads one JSON [`Request`] per line on standard input and
//! writes one JSON [`Message`] per line on standard output. Its logs go to
//! standard error. Every request gets exactly one reply with the same `id`;
//! events arrive at any time.
//!
//! Torrents are named by a hex string the engine returns when one is added:
//! the v2 info hash when the torrent has one, otherwise the v1 info hash.
//! The name does not change for the life of the torrent, even when a magnet
//! link that only carried a v1 hash turns out to be a hybrid torrent.

pub mod client;

use std::net::SocketAddr;

use serde::{Deserialize, Serialize};

/// Version of this message format. The engine reports it in
/// [`Event::Ready`]; the client refuses an engine that speaks another one.
pub const PROTOCOL_VERSION: u32 = 1;

/// A request to the engine.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Request {
    pub id: u64,
    #[serde(flatten)]
    pub command: Command,
}

/// What a request asks the engine to do.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "cmd", rename_all = "snake_case")]
pub enum Command {
    /// Starts the BitTorrent session, or changes its settings if it is
    /// already running. Every other command except `Shutdown` fails until
    /// the first `Configure`. [`Settings::posix_disk_io`] only takes effect
    /// on the first one.
    Configure(Settings),
    /// Adds a torrent. Adding one that is already present is not an error;
    /// the reply names the torrent that is there.
    Add(AddTorrent),
    /// Removes a torrent, and its files if `delete_files` is set.
    Remove {
        torrent: String,
        #[serde(default)]
        delete_files: bool,
    },
    Pause {
        torrent: String,
    },
    Resume {
        torrent: String,
    },
    /// Checks every piece on disk again.
    Recheck {
        torrent: String,
    },
    /// Sets the priority of every file, by index: 0 skips a file, 1 to 7
    /// download it (4 is normal). Indexes include padding files.
    SetFilePriorities {
        torrent: String,
        priorities: Vec<u8>,
    },
    /// Points a torrent at a new folder without moving anything: the files
    /// must already be there. Used after Nunatak has copied and verified
    /// them itself. [`TorrentStatus::save_path`] shows when it took effect.
    SetSavePath {
        torrent: String,
        save_path: String,
    },
    /// Moves one file to `path`, relative to the save path or absolute.
    /// libtorrent renames the file, copying it when a rename across
    /// filesystems fails, and keeps seeding it from there. The reply comes
    /// at once; [`Event::FileRenamed`] or [`Event::FileRenameFailed`]
    /// follows, and [`Command::Files`] shows the new path.
    RenameFile {
        torrent: String,
        index: u32,
        path: String,
    },
    /// Adds a tracker to a torrent, on top of those it has. Adding one it
    /// already has does nothing. The URL can hold an account key (Pirate
    /// Face's seeding tracker), so it is never logged on either side.
    AddTracker {
        torrent: String,
        url: String,
    },
    /// Connects to a peer directly, without waiting for trackers or the DHT.
    ConnectPeer {
        torrent: String,
        addr: SocketAddr,
    },
    /// Lists a torrent's files. Fails while a magnet link is still fetching
    /// its metadata.
    Files {
        torrent: String,
    },
    /// Builds a hybrid (v1 and v2) `.torrent` of a file or folder already
    /// on disk, without adding it. Hashing runs beside the session, so
    /// other requests are answered meanwhile; the reply can take as long as
    /// reading every byte. `piece_size` 0 lets libtorrent choose.
    CreateTorrent {
        path: String,
        #[serde(default)]
        piece_size: u32,
    },
    /// Reports the status of every torrent.
    Status,
    /// Saves resume data for every torrent that changed since the last save.
    SaveResume,
    /// Saves resume data, stops the session and exits.
    Shutdown,
}

/// Session settings. Defaults suit a container with its own network
/// namespace: listen on all addresses on port 6881, DHT and local peer
/// discovery on, UPnP and NAT-PMP off.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    /// libtorrent `listen_interfaces`, such as `0.0.0.0:6881,[::]:6881`.
    /// Port 0 picks a free port; the engine reports it in
    /// [`Event::Listening`].
    pub listen_interfaces: String,
    /// libtorrent `outgoing_interfaces`: a device name or address that
    /// outgoing connections must use. Empty means any.
    pub outgoing_interfaces: String,
    pub dht: bool,
    pub lsd: bool,
    pub upnp: bool,
    pub natpmp: bool,
    /// Bytes per second; 0 means no limit.
    pub download_rate_limit: u64,
    /// Bytes per second; 0 means no limit.
    pub upload_rate_limit: u64,
    /// Peer connections across all torrents; 0 keeps libtorrent's default.
    pub connections_limit: u32,
    /// Use plain reads and writes instead of memory-mapped files. Can suit
    /// network filesystems; only read when the session starts.
    pub posix_disk_io: bool,
    /// Pause every torrent: no peer connections, no announces. Nunatak
    /// sets it while the VPN reports that it is down.
    pub paused: bool,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            listen_interfaces: "0.0.0.0:6881,[::]:6881".to_owned(),
            outgoing_interfaces: String::new(),
            dht: true,
            lsd: true,
            upnp: false,
            natpmp: false,
            download_rate_limit: 0,
            upload_rate_limit: 0,
            connections_limit: 0,
            posix_disk_io: false,
            paused: false,
        }
    }
}

/// A torrent to add.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AddTorrent {
    pub source: Source,
    /// Folder the torrent's files are stored under.
    pub save_path: String,
    /// Priority per file index; empty means download everything.
    #[serde(default)]
    pub file_priorities: Vec<u8>,
    /// Trust that the files on disk are complete and skip the initial
    /// check. Pieces are still verified when they are sent to peers.
    #[serde(default)]
    pub seed_mode: bool,
    #[serde(default)]
    pub paused: bool,
    /// Pause a magnet link's torrent as soon as its metadata arrives,
    /// before it fetches any piece, so file priorities can be set first.
    #[serde(default)]
    pub stop_at_metadata: bool,
}

/// Where a torrent's metadata comes from.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Source {
    /// A `.torrent` file, base64-encoded.
    Metainfo { data: String },
    /// A magnet link. The metadata is fetched from peers.
    Magnet { uri: String },
}

impl Source {
    /// Wraps the bytes of a `.torrent` file.
    pub fn metainfo(bytes: &[u8]) -> Self {
        use base64::Engine as _;
        Source::Metainfo {
            data: base64::engine::general_purpose::STANDARD.encode(bytes),
        }
    }
}

/// A line written by the engine.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Message {
    Reply {
        id: u64,
        result: Result<Response, String>,
    },
    Event {
        #[serde(flatten)]
        event: Event,
    },
}

/// A successful reply.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Response {
    Done,
    Added {
        torrent: String,
    },
    /// A new `.torrent`, base64, and the name the engine will give it.
    Created {
        torrent: String,
        metainfo: String,
    },
    Files {
        files: Vec<FileInfo>,
    },
    Status {
        torrents: Vec<TorrentStatus>,
    },
}

/// Something that happened in the engine.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "event", rename_all = "snake_case")]
pub enum Event {
    /// Sent once at start-up, before any reply.
    Ready {
        version: String,
        libtorrent: String,
        protocol: u32,
    },
    Listening {
        address: String,
        port: u16,
    },
    ListenFailed {
        address: String,
        message: String,
    },
    /// Torrents whose status changed since the last batch. Sent about once
    /// a second while anything changes.
    Status {
        torrents: Vec<TorrentStatus>,
    },
    MetadataReceived {
        torrent: String,
    },
    /// A check of the files on disk finished.
    Checked {
        torrent: String,
    },
    FileCompleted {
        torrent: String,
        index: u32,
    },
    /// A file moved after [`Command::RenameFile`].
    FileRenamed {
        torrent: String,
        index: u32,
        path: String,
    },
    FileRenameFailed {
        torrent: String,
        index: u32,
        message: String,
    },
    /// Every wanted piece is downloaded and verified.
    Finished {
        torrent: String,
    },
    Removed {
        torrent: String,
    },
    /// A torrent stopped because of an error, such as a full disk.
    TorrentError {
        torrent: String,
        message: String,
    },
    /// Something worth logging that needs no action, such as a port
    /// mapping result.
    Notice {
        message: String,
    },
}

/// One file of a torrent.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileInfo {
    pub index: u32,
    /// Path relative to the save path, with `/` separators.
    pub path: String,
    pub size: u64,
    /// Padding files align files to pieces in hybrid torrents. They are
    /// never written to disk.
    pub pad: bool,
    /// Bytes of the file downloaded and verified so far.
    #[serde(default)]
    pub done: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TorrentState {
    CheckingFiles,
    DownloadingMetadata,
    Downloading,
    Finished,
    Seeding,
    CheckingResumeData,
    Unknown,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TorrentStatus {
    pub torrent: String,
    pub name: String,
    pub state: TorrentState,
    pub paused: bool,
    pub has_metadata: bool,
    /// Progress in parts per million of the wanted bytes.
    pub progress_ppm: u32,
    pub total_wanted: u64,
    pub total_wanted_done: u64,
    /// Bytes per second of payload.
    pub download_rate: u64,
    pub upload_rate: u64,
    /// Connected peers, and how many of them are seeds.
    pub peers: u32,
    pub seeds: u32,
    /// Seeds and peers in the swarm as trackers report them, when known.
    pub swarm_seeds: Option<u32>,
    pub swarm_peers: Option<u32>,
    pub error: Option<String>,
    /// The folder the torrent's files are in.
    #[serde(default)]
    pub save_path: String,
    /// Payload bytes uploaded and downloaded since the torrent was first
    /// added, kept across restarts in the engine's resume data.
    #[serde(default)]
    pub all_time_upload: u64,
    #[serde(default)]
    pub all_time_download: u64,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn requests_are_flat_json() {
        let req = Request {
            id: 7,
            command: Command::Pause {
                torrent: "ab".into(),
            },
        };
        let text = serde_json::to_string(&req).unwrap();
        assert_eq!(text, r#"{"id":7,"cmd":"pause","torrent":"ab"}"#);
        assert_eq!(serde_json::from_str::<Request>(&text).unwrap(), req);

        let req = Request {
            id: 1,
            command: Command::Configure(Settings::default()),
        };
        let text = serde_json::to_string(&req).unwrap();
        assert!(text.starts_with(r#"{"id":1,"cmd":"configure","listen_interfaces":"#));
        assert_eq!(serde_json::from_str::<Request>(&text).unwrap(), req);

        // Settings may be partial.
        let req: Request =
            serde_json::from_str(r#"{"id":2,"cmd":"configure","dht":false}"#).unwrap();
        let Command::Configure(s) = req.command else {
            panic!("not configure")
        };
        assert!(!s.dht && s.lsd);
    }

    #[test]
    fn messages_round_trip() {
        for msg in [
            Message::Reply {
                id: 3,
                result: Ok(Response::Added {
                    torrent: "cd".into(),
                }),
            },
            Message::Reply {
                id: 4,
                result: Err("no such torrent".into()),
            },
            Message::Event {
                event: Event::Finished {
                    torrent: "cd".into(),
                },
            },
        ] {
            let text = serde_json::to_string(&msg).unwrap();
            assert_eq!(
                serde_json::from_str::<Message>(&text).unwrap(),
                msg,
                "{text}"
            );
        }
        let text = serde_json::to_string(&Message::Event {
            event: Event::FileCompleted {
                torrent: "cd".into(),
                index: 2,
            },
        })
        .unwrap();
        assert_eq!(
            text,
            r#"{"type":"event","event":"file_completed","torrent":"cd","index":2}"#
        );
    }
}
