//! `nunatak-engine`: the torrent engine helper. `nunatakd` starts it; it is
//! not meant to be run by hand.
//!
//! Usage: `nunatak-engine --state-dir DIR`, or `nunatak-engine --version`.

use std::io::{BufRead, IsTerminal};
use std::path::PathBuf;
use std::process::ExitCode;

use nunatak_engine::ffi::bridge;
use nunatak_engine::server::{self, VERSION};
use tracing_subscriber::EnvFilter;

fn main() -> ExitCode {
    let mut args = std::env::args_os().skip(1);
    let mut state_dir: Option<PathBuf> = None;
    while let Some(arg) = args.next() {
        match arg.to_str() {
            Some("--version") => {
                println!(
                    "nunatak-engine {VERSION} (libtorrent {})",
                    bridge::libtorrent_version()
                );
                return ExitCode::SUCCESS;
            }
            Some("--state-dir") => state_dir = args.next().map(PathBuf::from),
            _ => {
                eprintln!("usage: nunatak-engine --state-dir DIR | --version");
                return ExitCode::from(2);
            }
        }
    }
    let Some(state_dir) = state_dir else {
        eprintln!("usage: nunatak-engine --state-dir DIR | --version");
        return ExitCode::from(2);
    };

    // Standard output carries messages, so logs go to standard error.
    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")),
        )
        .with_writer(std::io::stderr)
        .with_ansi(std::io::stderr().is_terminal())
        .init();

    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        for line in std::io::stdin().lock().lines() {
            match line {
                Ok(line) if line.trim().is_empty() => {}
                Ok(line) => {
                    if tx.send(line).is_err() {
                        break;
                    }
                }
                Err(e) => {
                    tracing::error!("cannot read requests: {e}");
                    break;
                }
            }
        }
    });

    match server::run(&state_dir, rx, std::io::stdout().lock()) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            tracing::error!("{e}");
            ExitCode::FAILURE
        }
    }
}
