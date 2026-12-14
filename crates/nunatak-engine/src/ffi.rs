//! The bridge to the C++ shim in `cpp/engine.cpp`, which wraps libtorrent.
//!
//! This is the only module in the crate that may use `unsafe`. `cxx` checks
//! both sides of every signature at build time; the `unsafe` here is the
//! keyword `cxx` requires on the `extern "C++"` block.

#![allow(unsafe_code)]

#[cxx::bridge(namespace = "nunatak")]
pub mod bridge {
    /// Session settings, as the shim reads them. Rate limits are bytes per
    /// second, 0 for none.
    #[derive(Debug, Clone)]
    pub struct SessionConfig {
        pub listen_interfaces: String,
        pub outgoing_interfaces: String,
        pub user_agent: String,
        pub dht: bool,
        pub lsd: bool,
        pub upnp: bool,
        pub natpmp: bool,
        pub download_rate_limit: i32,
        pub upload_rate_limit: i32,
        pub connections_limit: i32,
        pub posix_disk_io: bool,
        pub paused: bool,
    }

    /// A torrent to add. Exactly one of `metainfo` and `magnet` is set.
    /// `resume` holds resume data saved earlier, or nothing.
    #[derive(Debug, Clone, Default)]
    pub struct AddParams {
        pub metainfo: Vec<u8>,
        pub magnet: String,
        pub resume: Vec<u8>,
        pub save_path: String,
        pub file_priorities: Vec<u8>,
        pub seed_mode: bool,
        pub paused: bool,
        pub stop_at_metadata: bool,
    }

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    #[repr(u8)]
    pub enum AlertKind {
        Listening,
        ListenFailed,
        MetadataReceived,
        Checked,
        FileCompleted,
        Finished,
        Removed,
        TorrentError,
        ResumeData,
        ResumeSkipped,
        ResumeFailed,
        Notice,
        FileRenamed,
        FileRenameFailed,
    }

    /// One libtorrent alert, reduced to what the engine reports. Which
    /// fields are set depends on `kind`: `index` for a completed file,
    /// `port` for a listen socket, `data` for resume data.
    #[derive(Debug, Clone)]
    pub struct Alert {
        pub kind: AlertKind,
        pub torrent: String,
        pub index: i32,
        pub port: i32,
        pub message: String,
        pub data: Vec<u8>,
    }

    /// `state` uses libtorrent's `torrent_status::state_t` numbers.
    /// `swarm_seeds` and `swarm_peers` are -1 when unknown.
    #[derive(Debug, Clone)]
    pub struct Status {
        pub torrent: String,
        pub name: String,
        pub state: u8,
        pub paused: bool,
        pub has_metadata: bool,
        pub progress_ppm: u32,
        pub total_wanted: i64,
        pub total_wanted_done: i64,
        pub download_rate: i64,
        pub upload_rate: i64,
        pub all_time_upload: i64,
        pub all_time_download: i64,
        pub peers: i32,
        pub seeds: i32,
        pub swarm_seeds: i32,
        pub swarm_peers: i32,
        pub error: String,
        pub save_path: String,
    }

    #[derive(Debug, Clone)]
    pub struct File {
        pub index: u32,
        pub path: String,
        pub size: i64,
        pub pad: bool,
        /// Bytes of the file downloaded and verified so far.
        pub done: i64,
    }

    unsafe extern "C++" {
        include!("nunatak-engine/cpp/engine.h");

        type Engine;

        fn new_engine(config: &SessionConfig) -> Result<UniquePtr<Engine>>;
        fn apply_config(self: Pin<&mut Engine>, config: &SessionConfig);

        /// Adds a torrent and returns its name (v2 hash in hex, else v1).
        fn add_torrent(self: Pin<&mut Engine>, params: &AddParams) -> Result<String>;
        fn remove_torrent(self: Pin<&mut Engine>, torrent: &str, delete_files: bool) -> Result<()>;
        fn pause_torrent(self: Pin<&mut Engine>, torrent: &str) -> Result<()>;
        fn resume_torrent(self: Pin<&mut Engine>, torrent: &str) -> Result<()>;
        fn recheck_torrent(self: Pin<&mut Engine>, torrent: &str) -> Result<()>;
        fn set_file_priorities(
            self: Pin<&mut Engine>,
            torrent: &str,
            priorities: &[u8],
        ) -> Result<()>;
        fn set_save_path(self: Pin<&mut Engine>, torrent: &str, save_path: &str) -> Result<()>;
        /// Moves one file to `path` (relative to the save path, or
        /// absolute). libtorrent renames it, copying when a rename fails;
        /// `FileRenamed` or `FileRenameFailed` reports the outcome.
        fn rename_file(self: Pin<&mut Engine>, torrent: &str, index: u32, path: &str)
        -> Result<()>;
        /// Adds a tracker to a torrent; one it has already is left alone.
        fn add_tracker(self: Pin<&mut Engine>, torrent: &str, url: &str) -> Result<()>;
        fn connect_peer(self: Pin<&mut Engine>, torrent: &str, ip: &str, port: u16) -> Result<()>;
        fn files(self: &Engine, torrent: &str) -> Result<Vec<File>>;
        fn statuses(self: &Engine) -> Vec<Status>;

        /// Asks for resume data for every torrent that changed; returns how
        /// many alerts to expect (`ResumeData`, `ResumeSkipped` or
        /// `ResumeFailed`).
        fn save_resume_all(self: Pin<&mut Engine>) -> usize;
        /// Asks for a batch of status updates, delivered by `pop_alerts`.
        fn post_updates(self: Pin<&mut Engine>);
        /// Stops all torrents, ahead of saving resume data at shutdown.
        fn pause_session(self: Pin<&mut Engine>);
        /// Waits up to `ms` milliseconds for an alert. True if one arrived.
        fn wait_for_alert(self: Pin<&mut Engine>, ms: i32) -> bool;
        fn pop_alerts(self: Pin<&mut Engine>, alerts: &mut Vec<Alert>, statuses: &mut Vec<Status>);

        /// The name `add_torrent` would give this torrent.
        fn source_id(params: &AddParams) -> Result<String>;
        /// Builds a hybrid (v1 and v2) `.torrent` of a file or folder.
        /// `piece_size` 0 lets libtorrent choose.
        fn create_torrent(path: &str, piece_size: i32, web_seeds: &[String]) -> Result<Vec<u8>>;
        fn libtorrent_version() -> String;
    }
}
