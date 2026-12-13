//! The torrent engine: libtorrent behind a small C++ shim, driven by the
//! `nunatak-engine` helper binary. `nunatakd` starts the helper and talks to
//! it through `nunatak-engine-proto`; nothing else uses this crate directly.
//!
//! Running BitTorrent in its own process keeps a crash in C++ code from
//! taking down the daemon, and lets the engine be replaced later.

pub mod ffi;
pub mod server;
