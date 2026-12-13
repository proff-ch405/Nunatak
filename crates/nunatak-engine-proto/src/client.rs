//! Starts the engine helper and exchanges messages with it.

use std::collections::HashMap;
use std::path::Path;
use std::process::{ExitStatus, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdin, Command as Process};
use tokio::sync::{broadcast, oneshot, watch};

use crate::{Command, Event, Message, PROTOCOL_VERSION, Request, Response};

/// How long to wait for the engine's `ready` event.
pub const READY_TIMEOUT: Duration = Duration::from_secs(10);
/// How long to wait for a reply. Adding a large `.torrent` or listing tens of
/// thousands of files can take a while.
pub const REPLY_TIMEOUT: Duration = Duration::from_secs(60);
/// Events kept for a slow subscriber before it starts missing them.
const EVENT_BUFFER: usize = 1024;

#[derive(Debug, thiserror::Error)]
pub enum ClientError {
    #[error("cannot start {program}: {source}")]
    Spawn {
        program: String,
        source: std::io::Error,
    },
    #[error("cannot write to the engine: {0}")]
    Write(std::io::Error),
    #[error("the engine exited")]
    Exited,
    #[error("the engine did not answer in time")]
    Timeout,
    #[error("the engine speaks protocol {found}, this build speaks {PROTOCOL_VERSION}")]
    Protocol { found: u32 },
    #[error("{0}")]
    Engine(String),
}

/// What the engine said about itself when it started.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EngineInfo {
    pub version: String,
    pub libtorrent: String,
}

type Pending = Arc<Mutex<HashMap<u64, oneshot::Sender<Result<Response, String>>>>>;

/// A running engine helper process.
///
/// If the daemon dies, the engine sees its standard input close and shuts
/// down by itself. Dropping this value kills the process. Call [`EngineProcess::shutdown`] instead to
/// let it save resume data first.
pub struct EngineProcess {
    stdin: tokio::sync::Mutex<Option<ChildStdin>>,
    child: tokio::sync::Mutex<Child>,
    next_id: AtomicU64,
    pending: Pending,
    events: broadcast::Sender<Event>,
    alive: watch::Receiver<bool>,
    info: EngineInfo,
}

impl EngineProcess {
    /// Starts `program` with `args` and waits for it to report ready.
    pub async fn spawn(
        program: &Path,
        args: &[&std::ffi::OsStr],
    ) -> Result<EngineProcess, ClientError> {
        let mut command = Process::new(program);
        // Its own process group, so a Ctrl-C meant for the daemon does not
        // kill the engine before the daemon can ask it to save its state.
        #[cfg(unix)]
        command.process_group(0);
        let mut child = command
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .kill_on_drop(true)
            .spawn()
            .map_err(|source| ClientError::Spawn {
                program: program.display().to_string(),
                source,
            })?;
        let stdin = child.stdin.take().expect("stdin is piped");
        let stdout = child.stdout.take().expect("stdout is piped");

        let pending: Pending = Arc::default();
        let (events, mut first) = broadcast::channel(EVENT_BUFFER);
        let (alive_tx, alive) = watch::channel(true);
        tokio::spawn(read_loop(
            BufReader::new(stdout),
            pending.clone(),
            events.clone(),
            alive_tx,
        ));

        let mut exited = alive.clone();
        let ready = tokio::time::timeout(READY_TIMEOUT, async {
            loop {
                tokio::select! {
                    event = first.recv() => match event {
                        Ok(Event::Ready {
                            version,
                            libtorrent,
                            protocol,
                        }) => return Ok((version, libtorrent, protocol)),
                        Ok(_) | Err(broadcast::error::RecvError::Lagged(_)) => continue,
                        Err(broadcast::error::RecvError::Closed) => return Err(ClientError::Exited),
                    },
                    _ = exited.wait_for(|a| !*a) => return Err(ClientError::Exited),
                }
            }
        })
        .await;
        let (version, libtorrent, protocol) = match ready {
            Ok(r) => r?,
            Err(_) => return Err(ClientError::Timeout),
        };
        if protocol != PROTOCOL_VERSION {
            return Err(ClientError::Protocol { found: protocol });
        }

        Ok(EngineProcess {
            stdin: tokio::sync::Mutex::new(Some(stdin)),
            child: tokio::sync::Mutex::new(child),
            next_id: AtomicU64::new(1),
            pending,
            events,
            alive,
            info: EngineInfo {
                version,
                libtorrent,
            },
        })
    }

    pub fn info(&self) -> &EngineInfo {
        &self.info
    }

    /// Events from now on. A subscriber that falls more than
    /// [`EVENT_BUFFER`] events behind misses the oldest ones.
    pub fn subscribe(&self) -> broadcast::Receiver<Event> {
        self.events.subscribe()
    }

    /// Sends a command and waits for its reply.
    pub async fn request(&self, command: Command) -> Result<Response, ClientError> {
        self.request_with_timeout(command, REPLY_TIMEOUT).await
    }

    pub async fn request_with_timeout(
        &self,
        command: Command,
        timeout: Duration,
    ) -> Result<Response, ClientError> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = oneshot::channel();
        self.pending.lock().expect("pending lock").insert(id, tx);
        if !*self.alive.borrow() {
            self.pending.lock().expect("pending lock").remove(&id);
            return Err(ClientError::Exited);
        }

        let mut line = serde_json::to_vec(&Request { id, command }).expect("requests serialize");
        line.push(b'\n');
        {
            let mut stdin = self.stdin.lock().await;
            let Some(w) = stdin.as_mut() else {
                self.pending.lock().expect("pending lock").remove(&id);
                return Err(ClientError::Exited);
            };
            let written = async {
                w.write_all(&line).await?;
                w.flush().await
            }
            .await;
            if let Err(e) = written {
                self.pending.lock().expect("pending lock").remove(&id);
                return Err(match e.kind() {
                    std::io::ErrorKind::BrokenPipe => ClientError::Exited,
                    _ => ClientError::Write(e),
                });
            }
        }

        match tokio::time::timeout(timeout, rx).await {
            Ok(Ok(Ok(response))) => Ok(response),
            Ok(Ok(Err(message))) => Err(ClientError::Engine(message)),
            Ok(Err(_)) => Err(ClientError::Exited),
            Err(_) => {
                self.pending.lock().expect("pending lock").remove(&id);
                Err(ClientError::Timeout)
            }
        }
    }

    /// Waits until the process exits on its own.
    pub async fn wait(&self) -> std::io::Result<ExitStatus> {
        let mut alive = self.alive.clone();
        // The read loop ends when stdout closes, which happens at exit.
        let _ = alive.wait_for(|a| !*a).await;
        self.child.lock().await.wait().await
    }

    /// Asks the engine to save its state and exit, and kills it if it has
    /// not exited within `timeout`.
    pub async fn shutdown(&self, timeout: Duration) -> std::io::Result<ExitStatus> {
        let asked = self.request_with_timeout(Command::Shutdown, timeout).await;
        if let Err(e) = &asked
            && !matches!(e, ClientError::Exited)
        {
            tracing::warn!("engine did not shut down cleanly: {e}");
        }
        // Closing stdin also tells the engine to stop.
        self.stdin.lock().await.take();
        let mut child = self.child.lock().await;
        match tokio::time::timeout(timeout, child.wait()).await {
            Ok(status) => status,
            Err(_) => {
                tracing::warn!("engine did not exit in time; killing it");
                child.kill().await?;
                child.wait().await
            }
        }
    }
}

async fn read_loop(
    mut stdout: BufReader<tokio::process::ChildStdout>,
    pending: Pending,
    events: broadcast::Sender<Event>,
    alive: watch::Sender<bool>,
) {
    let mut line = String::new();
    loop {
        line.clear();
        match stdout.read_line(&mut line).await {
            Ok(0) => break,
            Ok(_) => {}
            Err(e) => {
                tracing::warn!("cannot read from the engine: {e}");
                break;
            }
        }
        match serde_json::from_str::<Message>(line.trim_end()) {
            Ok(Message::Reply { id, result }) => {
                let waiter = pending.lock().expect("pending lock").remove(&id);
                if let Some(tx) = waiter {
                    let _ = tx.send(result);
                }
            }
            Ok(Message::Event { event }) => {
                // No subscribers is fine.
                let _ = events.send(event);
            }
            Err(e) => tracing::warn!("engine wrote a line that is not a message: {e}"),
        }
    }
    let _ = alive.send(false);
    // Waiters see their sender dropped and report that the engine exited.
    pending.lock().expect("pending lock").clear();
}
