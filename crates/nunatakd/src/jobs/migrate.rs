//! Move a seeding torrent from a download volume to an archive volume.
//! See docs/architecture.md, section 6 ("Migrate").
//!
//! Steps, each saved before the next starts:
//!
//! 1. **reserve** the torrent's size on the archive volume with the most
//!    room.
//! 2. **copy** each file into `<archive>/nunatak/torrents/<hash>.partial/`.
//!    Volumes that can hardlink to each other get hardlinks, which copy
//!    nothing. Otherwise the copy resumes where it stopped, is flushed to
//!    disk, and is read back and checked against the file's SHA-256.
//! 3. **switch**: rename the `.partial` folder into place, point the engine
//!    at it, and wait until the engine confirms.
//! 4. **clean up**: delete the download-volume copy and move the usage
//!    from one volume to the other.
//!
//! The original keeps seeding until the archive copy is verified and the
//! engine uses it. A failure before the switch deletes the partial copy and
//! leaves the original as it was.

use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use sqlx::{Row, SqlitePool};

use super::acquire::{engine_error, inode, placement, relative};
use super::{Next, StepError, audit, save_progress, spawn};
use crate::AppState;
use crate::storage::Role;
use crate::storage::ledger::{self, LedgerError};

pub const KIND: &str = "migrate";
const BUFFER: usize = 1 << 20;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Stage {
    #[default]
    Reserve,
    Copy,
    Switch,
    CleanUp,
    Done,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Progress {
    pub stage: Stage,
    pub from_volume: Option<String>,
    pub to_volume: Option<String>,
    /// Hardlinks instead of copies: both volumes are one filesystem.
    pub zero_copy: bool,
    pub bytes_total: u64,
    pub bytes_done: u64,
    pub files_total: u64,
    pub files_done: u64,
    /// The download-volume folder, kept for the clean-up step.
    pub source_path: Option<String>,
    pub source_volume_id: Option<i64>,
}

/// Whether a torrent's volume is one that data should move off: a download
/// volume without the archive role, while an archive volume exists.
pub async fn wanted(state: &AppState, torrent_id: i64) -> Result<bool, sqlx::Error> {
    let name: Option<String> = sqlx::query_scalar(
        "SELECT v.name FROM placement p JOIN volume v ON v.id = p.volume_id
         WHERE p.torrent_id = ?1 AND p.engine_state = 'seeding'",
    )
    .bind(torrent_id)
    .fetch_optional(&state.pool)
    .await?;
    let Some(name) = name else {
        return Ok(false);
    };
    let here_is_archive = state
        .volumes
        .iter()
        .any(|v| v.name == name && v.has(Role::Archive));
    let archive_exists = state.volumes.iter().any(|v| v.has(Role::Archive));
    Ok(!here_is_archive && archive_exists)
}

/// Queues a migration of a seeding torrent, unless one is queued already.
/// Returns the job's ID, or None if there is nothing to move.
pub async fn queue(state: &AppState, torrent_id: i64) -> Result<Option<i64>, sqlx::Error> {
    if !wanted(state, torrent_id).await? {
        return Ok(None);
    }
    insert(state, torrent_id, None).await
}

#[derive(Debug, thiserror::Error)]
pub enum RequestError {
    #[error("torrent {0} is not held, or still downloading")]
    NotHeld(i64),
    #[error("{0}")]
    BadVolume(String),
    #[error("that torrent already has a job in progress")]
    Busy,
    #[error(transparent)]
    Db(#[from] sqlx::Error),
}

/// Queues a move the admin asked for: to the named volume, which must take
/// archived data, or to the archive volume with the most room.
pub async fn request(
    state: &AppState,
    torrent_id: i64,
    to: Option<&str>,
) -> Result<i64, RequestError> {
    let from: Option<String> = sqlx::query_scalar(
        "SELECT v.name FROM placement p JOIN volume v ON v.id = p.volume_id
         WHERE p.torrent_id = ?1 AND p.engine_state = 'seeding'",
    )
    .bind(torrent_id)
    .fetch_optional(&state.pool)
    .await?;
    let from = from.ok_or(RequestError::NotHeld(torrent_id))?;
    match to {
        Some(name) => {
            let spec = state
                .volumes
                .iter()
                .find(|v| v.name == name)
                .ok_or_else(|| RequestError::BadVolume(format!("no volume named {name:?}")))?;
            if !spec.has(Role::Archive) {
                return Err(RequestError::BadVolume(format!(
                    "volume {name} does not take archived data"
                )));
            }
            if name == from {
                return Err(RequestError::BadVolume(format!(
                    "the torrent is already on {name}"
                )));
            }
        }
        None => {
            if !state
                .volumes
                .iter()
                .any(|v| v.name != from && v.has(Role::Archive))
            {
                return Err(RequestError::BadVolume(
                    "there is no other archive volume to move it to".into(),
                ));
            }
        }
    }
    insert(state, torrent_id, to)
        .await?
        .ok_or(RequestError::Busy)
}

async fn insert(
    state: &AppState,
    torrent_id: i64,
    to: Option<&str>,
) -> Result<Option<i64>, sqlx::Error> {
    let target = match to {
        Some(name) => serde_json::json!({ "to": name }),
        None => serde_json::json!({}),
    };
    let inserted = sqlx::query(
        "INSERT INTO job (kind, torrent_id, target_json) VALUES (?1, ?2, ?3) RETURNING id",
    )
    .bind(KIND)
    .bind(torrent_id)
    .bind(target.to_string())
    .fetch_one(&state.pool)
    .await;
    let id: i64 = match inserted {
        Ok(row) => row.get(0),
        Err(sqlx::Error::Database(e)) if e.is_unique_violation() => return Ok(None),
        Err(e) => return Err(e),
    };
    spawn(state, id);
    Ok(Some(id))
}

struct Target {
    torrent_id: i64,
    hash: String,
    engine_name: String,
}

async fn load_target(pool: &SqlitePool, job_id: i64) -> Result<Target, StepError> {
    let row = sqlx::query(
        "SELECT t.id, coalesce(t.infohash_v2, t.infohash_v1), p.engine_name
         FROM job j
         JOIN torrent t ON t.id = j.torrent_id
         JOIN placement p ON p.torrent_id = t.id
         WHERE j.id = ?1",
    )
    .bind(job_id)
    .fetch_optional(pool)
    .await?
    .ok_or_else(|| StepError::Fail("the torrent is no longer held".into()))?;
    let engine_name: Option<String> = row.get(2);
    Ok(Target {
        torrent_id: row.get(0),
        hash: row.get(1),
        engine_name: engine_name
            .ok_or_else(|| StepError::Fail("the torrent is not in the engine".into()))?,
    })
}

async fn load_progress(pool: &SqlitePool, job_id: i64) -> Result<Progress, StepError> {
    let text: Option<String> = sqlx::query_scalar("SELECT progress_json FROM job WHERE id = ?1")
        .bind(job_id)
        .fetch_one(pool)
        .await?;
    Ok(text
        .and_then(|t| serde_json::from_str(&t).ok())
        .unwrap_or_default())
}

async fn advance(state: &AppState, id: i64, progress: &Progress) -> Result<Next, StepError> {
    if save_progress(&state.pool, id, progress).await? {
        Ok(Next::Continue)
    } else {
        Ok(Next::Wait)
    }
}

pub(crate) async fn step(state: &AppState, id: i64) -> Result<Next, StepError> {
    let target = load_target(&state.pool, id).await?;
    let mut progress = load_progress(&state.pool, id).await?;
    match progress.stage {
        Stage::Reserve => reserve(state, id, &target, &mut progress).await,
        Stage::Copy => copy(state, id, &target, &mut progress).await,
        Stage::Switch => switch(state, id, &target, &mut progress).await,
        Stage::CleanUp => clean_source(state, id, &target, &mut progress).await,
        Stage::Done => Ok(Next::Done),
    }
}

fn spec<'a>(state: &'a AppState, name: &str) -> Result<&'a crate::storage::VolumeSpec, StepError> {
    state
        .volumes
        .iter()
        .find(|v| v.name == name)
        .ok_or_else(|| StepError::Fail(format!("volume {name} is no longer configured")))
}

fn archive_paths(
    state: &AppState,
    volume: &str,
    hash: &str,
) -> Result<(PathBuf, PathBuf), StepError> {
    let dir = spec(state, volume)?.owned_dir().join("torrents");
    Ok((dir.join(hash), dir.join(format!("{hash}.partial"))))
}

async fn torrent_size(pool: &SqlitePool, torrent_id: i64) -> Result<u64, StepError> {
    let size: Option<i64> = sqlx::query_scalar(
        "SELECT sum(size) FROM torrent_file WHERE torrent_id = ?1 AND wanted = 1",
    )
    .bind(torrent_id)
    .fetch_one(pool)
    .await?;
    size.and_then(|s| u64::try_from(s).ok())
        .filter(|&s| s > 0)
        .ok_or_else(|| StepError::Fail("the torrent's file list is not known".into()))
}

/// Indexes of files left out of the torrent's selection: never written, so
/// never moved.
async fn unwanted_files(
    pool: &SqlitePool,
    torrent_id: i64,
) -> Result<std::collections::HashSet<u32>, sqlx::Error> {
    let rows: Vec<i64> = sqlx::query_scalar(
        "SELECT file_index FROM torrent_file WHERE torrent_id = ?1 AND wanted = 0",
    )
    .bind(torrent_id)
    .fetch_all(pool)
    .await?;
    Ok(rows
        .into_iter()
        .filter_map(|i| u32::try_from(i).ok())
        .collect())
}

/// Each file's path inside the torrent's folder, by index.
async fn disk_paths(
    pool: &SqlitePool,
    torrent_id: i64,
) -> Result<std::collections::HashMap<u32, String>, sqlx::Error> {
    let rows = sqlx::query(
        "SELECT file_index, disk_path FROM torrent_file
         WHERE torrent_id = ?1 AND disk_path IS NOT NULL",
    )
    .bind(torrent_id)
    .fetch_all(pool)
    .await?;
    Ok(rows
        .iter()
        .filter_map(|r| Some((u32::try_from(r.get::<i64, _>(0)).ok()?, r.get(1))))
        .collect())
}

async fn reserve(
    state: &AppState,
    id: i64,
    target: &Target,
    progress: &mut Progress,
) -> Result<Next, StepError> {
    let size = torrent_size(&state.pool, target.torrent_id).await?;
    let (source_volume_id, _, source_path) = placement(&state.pool, target.torrent_id).await?;
    let from: String = sqlx::query_scalar("SELECT name FROM volume WHERE id = ?1")
        .bind(source_volume_id)
        .fetch_one(&state.pool)
        .await?;

    let wanted_to: Option<String> =
        sqlx::query_scalar("SELECT json_extract(target_json, '$.to') FROM job WHERE id = ?1")
            .bind(id)
            .fetch_one(&state.pool)
            .await?;
    let existing: Option<String> = sqlx::query_scalar(
        "SELECT v.name FROM reservation r JOIN volume v ON v.id = r.volume_id
         WHERE r.job_id = ?1 LIMIT 1",
    )
    .bind(id)
    .fetch_optional(&state.pool)
    .await?;
    let probe = state.probe.read().await.clone();
    let Some(probe) = probe else {
        return Err(StepError::Retry("storage has not been checked yet".into()));
    };
    let to = match existing {
        Some(name) => name,
        None => {
            let summaries = ledger::summaries(&state.pool)
                .await
                .map_err(|e| StepError::Retry(e.to_string()))?;
            let mut candidates: Vec<_> = summaries
                .into_iter()
                .filter(|s| s.roles.contains(&Role::Archive) && s.name != from)
                .filter(|s| wanted_to.as_deref().is_none_or(|w| w == s.name))
                .filter(|s| probe.volume(&s.name).is_some_and(|p| p.ok))
                .collect();
            if candidates.is_empty() {
                return Err(StepError::Fail("no usable archive volume".into()));
            }
            candidates.sort_by_key(|c| std::cmp::Reverse(c.available_bytes));
            let mut chosen = None;
            for c in &candidates {
                let req = ledger::Request {
                    volume: &c.name,
                    bytes: size,
                    reason: "migrate to archive",
                    job_id: Some(id),
                    ttl: None,
                    disk_available: probe.volume(&c.name).and_then(|p| p.available_bytes),
                };
                match ledger::reserve(&state.pool, &req).await {
                    Ok(_) => {
                        chosen = Some(c.name.clone());
                        break;
                    }
                    Err(LedgerError::OverBudget { .. } | LedgerError::DiskFull { .. }) => continue,
                    Err(e) => return Err(StepError::Retry(e.to_string())),
                }
            }
            // A full archive is not the torrent's fault: keep seeding from
            // the download volume and try again later.
            chosen.ok_or_else(|| {
                StepError::Retry(format!(
                    "no archive volume has room for {size} bytes; the torrent keeps seeding where it is"
                ))
            })?
        }
    };
    progress.zero_copy = probe.pair(&from, &to).is_some_and(|p| p.hardlink);
    progress.from_volume = Some(from);
    progress.to_volume = Some(to);
    progress.bytes_total = size;
    progress.source_path = Some(source_path.to_string_lossy().into_owned());
    progress.source_volume_id = Some(source_volume_id);
    progress.stage = Stage::Copy;
    advance(state, id, progress).await
}

/// Copies `src` to `dst`, continuing after what `dst` already holds, and
/// flushes it to disk. Blocking.
fn copy_file(src: &Path, dst: &Path) -> std::io::Result<u64> {
    if let Some(parent) = dst.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let mut input = std::fs::File::open(src)?;
    let len = input.metadata()?.len();
    let mut output = std::fs::OpenOptions::new()
        .create(true)
        .append(false)
        .write(true)
        .truncate(false)
        .open(dst)?;
    let mut done = output.metadata()?.len();
    if done > len {
        output.set_len(0)?;
        done = 0;
    }
    input.seek(SeekFrom::Start(done))?;
    output.seek(SeekFrom::Start(done))?;
    let mut buf = vec![0u8; BUFFER];
    loop {
        let n = input.read(&mut buf)?;
        if n == 0 {
            break;
        }
        output.write_all(&buf[..n])?;
    }
    output.sync_all()?;
    Ok(len)
}

fn link_file(src: &Path, dst: &Path) -> std::io::Result<u64> {
    if let Some(parent) = dst.parent() {
        std::fs::create_dir_all(parent)?;
    }
    match std::fs::remove_file(dst) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(e),
    }
    std::fs::hard_link(src, dst)?;
    Ok(std::fs::metadata(dst)?.len())
}

async fn copy(
    state: &AppState,
    id: i64,
    target: &Target,
    progress: &mut Progress,
) -> Result<Next, StepError> {
    let source = PathBuf::from(
        progress
            .source_path
            .clone()
            .ok_or_else(|| StepError::Fail("the source folder is not recorded".into()))?,
    );
    let to = progress.to_volume.clone().unwrap_or_default();
    let (_, partial) = archive_paths(state, &to, &target.hash)?;
    let files = state
        .torrents
        .files(&target.engine_name)
        .await
        .map_err(engine_error)?;
    let unwanted = unwanted_files(&state.pool, target.torrent_id).await?;
    let disk_paths = disk_paths(&state.pool, target.torrent_id).await?;
    let files: Vec<_> = files
        .into_iter()
        .filter(|f| !f.pad && !unwanted.contains(&f.index))
        .collect();
    progress.files_total = files.len() as u64;

    for file in files.iter().skip(progress.files_done as usize) {
        // The path inside the torrent's folder. The engine reports an
        // absolute path for a file moved on its own (rolling migration).
        let rel = disk_paths
            .get(&file.index)
            .cloned()
            .unwrap_or_else(|| file.path.clone());
        let src = if Path::new(&file.path).is_absolute() {
            PathBuf::from(&file.path)
        } else {
            source.join(&rel)
        };
        let dst = partial.join(&rel);
        let expected: Option<String> = sqlx::query_scalar(
            "SELECT b.sha256 FROM torrent_file f JOIN blob b ON b.id = f.blob_id
             WHERE f.torrent_id = ?1 AND f.file_index = ?2",
        )
        .bind(target.torrent_id)
        .bind(i64::from(file.index))
        .fetch_optional(&state.pool)
        .await?;
        let zero_copy = progress.zero_copy;
        let from = progress.from_volume.clone().unwrap_or_default();
        let gate = state
            .jobs
            .pair_gate(&from, &to, state.backpressure.copies_per_pair);
        let pair_permit = if zero_copy {
            None
        } else {
            Some(
                gate.acquire_owned()
                    .await
                    .map_err(|_| StepError::Retry("shutting down".into()))?,
            )
        };
        let started = std::time::Instant::now();
        let permit = state
            .jobs
            .hashers
            .acquire()
            .await
            .map_err(|_| StepError::Retry("shutting down".into()))?;
        let result = tokio::task::spawn_blocking(move || -> Result<u64, String> {
            if zero_copy {
                return link_file(&src, &dst)
                    .map_err(|e| format!("cannot link {}: {e}", dst.display()));
            }
            let len = copy_file(&src, &dst)
                .map_err(|e| format!("cannot copy to {}: {e}", dst.display()))?;
            // Read the copy back: the only proof it is right before the
            // original goes. Files without a published hash are compared
            // with the original.
            let (got_len, got) = super::hash::sha256_file(&dst)
                .map_err(|e| format!("cannot read back {}: {e}", dst.display()))?;
            let want = match expected {
                Some(sha) => sha,
                None => {
                    super::hash::sha256_file(&src)
                        .map_err(|e| format!("cannot read {}: {e}", src.display()))?
                        .1
                }
            };
            if got_len != len || got != want {
                let _ = std::fs::remove_file(&dst);
                return Err(format!(
                    "the copy of {} does not match; it was deleted",
                    dst.display()
                ));
            }
            Ok(len)
        })
        .await
        .map_err(|e| StepError::Retry(format!("copy task failed: {e}")))?;
        drop(permit);
        drop(pair_permit);
        let len = result.map_err(StepError::Fail)?;
        if !zero_copy {
            // Copy and read-back together: the rate the archive drains at.
            crate::storage::pressure::record_write_rate(
                &state.pool,
                &to,
                len,
                started.elapsed().as_secs_f64(),
            )
            .await?;
        }
        progress.bytes_done += len;
        progress.files_done += 1;
        if !save_progress(&state.pool, id, progress).await? {
            return Ok(Next::Wait);
        }
    }
    progress.stage = Stage::Switch;
    advance(state, id, progress).await
}

async fn switch(
    state: &AppState,
    id: i64,
    target: &Target,
    progress: &mut Progress,
) -> Result<Next, StepError> {
    let to = progress.to_volume.clone().unwrap_or_default();
    let (final_dir, partial) = archive_paths(state, &to, &target.hash)?;
    if tokio::fs::try_exists(&partial).await.unwrap_or(false) {
        if tokio::fs::try_exists(&final_dir).await.unwrap_or(false) {
            return Err(StepError::Fail(format!(
                "{} already exists; remove it and retry",
                final_dir.display()
            )));
        }
        tokio::fs::rename(&partial, &final_dir)
            .await
            .map_err(|e| StepError::Retry(format!("cannot rename {}: {e}", partial.display())))?;
    }
    let final_text = final_dir.to_string_lossy().into_owned();
    let status = state.torrents.status().await.map_err(engine_error)?;
    let current = status
        .iter()
        .find(|t| t.torrent == target.engine_name)
        .ok_or_else(|| StepError::Retry("the engine does not list the torrent".into()))?;
    if current.save_path != final_text {
        state
            .torrents
            .request(nunatak_engine_proto::Command::SetSavePath {
                torrent: target.engine_name.clone(),
                save_path: final_text.clone(),
            })
            .await
            .map_err(engine_error)?;
        // Confirmed on the next look.
        return Ok(Next::Wait);
    }

    // The engine reads from the archive now: record it.
    let volume_id: i64 = sqlx::query_scalar("SELECT id FROM volume WHERE name = ?1")
        .bind(&to)
        .fetch_one(&state.pool)
        .await?;
    let volume_path = spec(state, &to)?.path.clone();
    let source_volume_id = progress.source_volume_id.unwrap_or_default();
    let source_volume_path: String = sqlx::query_scalar("SELECT path FROM volume WHERE id = ?1")
        .bind(source_volume_id)
        .fetch_one(&state.pool)
        .await?;
    let source = PathBuf::from(progress.source_path.clone().unwrap_or_default());
    let old_prefix = relative(Path::new(&source_volume_path), &source);
    let files = state
        .torrents
        .files(&target.engine_name)
        .await
        .map_err(engine_error)?;
    let disk_paths = disk_paths(&state.pool, target.torrent_id).await?;
    let mut tx = crate::db::begin_write(&state.pool).await?;
    sqlx::query("UPDATE placement SET volume_id = ?2, save_path = ?3 WHERE torrent_id = ?1")
        .bind(target.torrent_id)
        .bind(volume_id)
        .bind(&final_text)
        .execute(&mut *tx)
        .await?;
    sqlx::query(
        "DELETE FROM replica WHERE volume_id = ?1 AND rel_path > ?2 || '/' AND rel_path < ?2 || '0'",
    )
    .bind(source_volume_id)
    .bind(&old_prefix)
    .execute(&mut *tx)
    .await?;
    for file in files.iter().filter(|f| !f.pad) {
        let blob: Option<i64> = sqlx::query_scalar(
            "SELECT blob_id FROM torrent_file WHERE torrent_id = ?1 AND file_index = ?2
             AND wanted = 1",
        )
        .bind(target.torrent_id)
        .bind(i64::from(file.index))
        .fetch_optional(&mut *tx)
        .await?
        .flatten();
        let Some(blob) = blob else { continue };
        let path = final_dir.join(disk_paths.get(&file.index).unwrap_or(&file.path));
        let (dev, ino) = inode(&path);
        sqlx::query(
            "INSERT INTO replica (blob_id, volume_id, rel_path, state, dev, ino, verified_at)
             VALUES (?1, ?2, ?3, 'verified', ?4, ?5, strftime('%Y-%m-%dT%H:%M:%fZ', 'now'))
             ON CONFLICT (volume_id, rel_path) DO UPDATE SET
                 blob_id = excluded.blob_id, state = 'verified', dev = excluded.dev,
                 ino = excluded.ino, verified_at = excluded.verified_at",
        )
        .bind(blob)
        .bind(volume_id)
        .bind(relative(&volume_path, &path))
        .bind(dev)
        .bind(ino)
        .execute(&mut *tx)
        .await?;
    }
    tx.commit().await?;
    progress.stage = Stage::CleanUp;
    advance(state, id, progress).await
}

async fn clean_source(
    state: &AppState,
    id: i64,
    target: &Target,
    progress: &mut Progress,
) -> Result<Next, StepError> {
    if let Some(source) = &progress.source_path {
        match tokio::fs::remove_dir_all(source).await {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(StepError::Retry(format!("cannot delete {source}: {e}"))),
        }
    }
    let to_id: i64 = sqlx::query_scalar("SELECT volume_id FROM placement WHERE torrent_id = ?1")
        .bind(target.torrent_id)
        .fetch_one(&state.pool)
        .await?;
    let ledger_err = |e: LedgerError| StepError::Retry(e.to_string());
    if let Some(from_id) = progress.source_volume_id {
        ledger::remove_usage(&state.pool, from_id, progress.bytes_total)
            .await
            .map_err(ledger_err)?;
    }
    ledger::add_usage(&state.pool, to_id, progress.bytes_total)
        .await
        .map_err(ledger_err)?;
    sqlx::query("DELETE FROM reservation WHERE job_id = ?1")
        .bind(id)
        .execute(&state.pool)
        .await?;
    audit(
        &state.pool,
        "migrate.done",
        &format!("torrent/{}", target.torrent_id),
        serde_json::json!({
            "job": id,
            "from": progress.from_volume,
            "to": progress.to_volume,
            "bytes": progress.bytes_total,
            "zero_copy": progress.zero_copy,
        }),
    )
    .await?;
    tracing::info!(
        job = id,
        from = progress.from_volume.as_deref(),
        to = progress.to_volume.as_deref(),
        bytes = progress.bytes_total,
        zero_copy = progress.zero_copy,
        "torrent moved to archive"
    );
    progress.stage = Stage::Done;
    if save_progress(&state.pool, id, progress).await? {
        Ok(Next::Done)
    } else {
        Ok(Next::Wait)
    }
}

/// Undoes a failed or cancelled migration that had not switched yet:
/// deletes the partial copy and releases the reservation. The original was
/// never touched.
pub(crate) async fn clean_up(state: &AppState, job_id: i64) {
    let result: Result<(), String> = async {
        let progress = load_progress(&state.pool, job_id)
            .await
            .map_err(|e| format!("{e:?}"))?;
        if matches!(progress.stage, Stage::Copy | Stage::Reserve | Stage::Switch)
            && let Some(to) = &progress.to_volume
        {
            let hash: Option<String> = sqlx::query_scalar(
                "SELECT coalesce(t.infohash_v2, t.infohash_v1) FROM job j
                 JOIN torrent t ON t.id = j.torrent_id WHERE j.id = ?1",
            )
            .bind(job_id)
            .fetch_optional(&state.pool)
            .await
            .map_err(|e| e.to_string())?;
            if let Some(hash) = hash
                && let Ok((_, partial)) = archive_paths(state, to, &hash)
            {
                match tokio::fs::remove_dir_all(&partial).await {
                    Ok(()) => {}
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                    Err(e) => return Err(format!("cannot delete {}: {e}", partial.display())),
                }
            }
        }
        sqlx::query("DELETE FROM reservation WHERE job_id = ?1")
            .bind(job_id)
            .execute(&state.pool)
            .await
            .map_err(|e| e.to_string())?;
        Ok(())
    }
    .await;
    if let Err(e) = result {
        tracing::error!(job = job_id, "cannot clean up after the migration: {e}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn copy_resumes_and_replaces_a_longer_leftover() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("src");
        let dst = dir.path().join("out/dst");
        let data: Vec<u8> = (0..3_000_000u32).map(|i| (i % 251) as u8).collect();
        std::fs::write(&src, &data).unwrap();
        std::fs::create_dir_all(dst.parent().unwrap()).unwrap();
        std::fs::write(&dst, &data[..1_234_567]).unwrap();
        assert_eq!(copy_file(&src, &dst).unwrap(), 3_000_000);
        assert_eq!(std::fs::read(&dst).unwrap(), data);
        std::fs::write(&dst, vec![1u8; 4_000_000]).unwrap();
        copy_file(&src, &dst).unwrap();
        assert_eq!(std::fs::read(&dst).unwrap(), data);
    }

    #[test]
    fn link_replaces_a_leftover() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("src");
        let dst = dir.path().join("a/b/dst");
        std::fs::write(&src, b"hello").unwrap();
        std::fs::create_dir_all(dst.parent().unwrap()).unwrap();
        std::fs::write(&dst, b"old").unwrap();
        assert_eq!(link_file(&src, &dst).unwrap(), 5);
        assert_eq!(std::fs::read(&dst).unwrap(), b"hello");
    }
}
