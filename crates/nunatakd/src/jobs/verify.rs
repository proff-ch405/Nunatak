//! Checking a held torrent's files now, on request. The periodic re-verify
//! (`scrub`) reads a slice of everything in the background; this job reads
//! every file of one torrent at once.
//!
//! Each wanted file with a published SHA-256 is hashed where the torrent
//! keeps it. A file that matches is marked verified; one that does not, or
//! is missing, is marked corrupt and written to the audit log. If any file
//! was bad, the engine is asked to recheck the torrent, which fetches the
//! damaged pieces again; the next check marks them verified.

use std::path::PathBuf;

use serde::{Deserialize, Serialize};
use sqlx::Row;

use super::acquire::{inode, relative};
use super::{Next, StepError, audit, save_progress, spawn};
use crate::AppState;

pub const KIND: &str = "verify";

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Progress {
    pub files_total: u64,
    pub files_checked: u64,
    pub bytes_checked: u64,
    pub files_bad: u64,
    /// Files with no published SHA-256, which cannot be checked.
    pub files_unverifiable: u64,
}

#[derive(Debug, thiserror::Error)]
pub enum QueueError {
    #[error("torrent {0} is not held, or still downloading")]
    NotHeld(i64),
    #[error(transparent)]
    Job(#[from] super::JobError),
}

impl From<sqlx::Error> for QueueError {
    fn from(e: sqlx::Error) -> Self {
        QueueError::Job(e.into())
    }
}

/// Queues a check of every file of a seeding torrent.
pub async fn queue(state: &AppState, torrent_id: i64) -> Result<i64, QueueError> {
    let seeding: Option<i64> = sqlx::query_scalar(
        "SELECT 1 FROM placement WHERE torrent_id = ?1 AND engine_state = 'seeding'",
    )
    .bind(torrent_id)
    .fetch_optional(&state.pool)
    .await?;
    if seeding.is_none() {
        return Err(QueueError::NotHeld(torrent_id));
    }
    let inserted = sqlx::query(
        "INSERT INTO job (kind, torrent_id, target_json) VALUES (?1, ?2, '{}') RETURNING id",
    )
    .bind(KIND)
    .bind(torrent_id)
    .fetch_one(&state.pool)
    .await;
    let id: i64 = match inserted {
        Ok(row) => row.get(0),
        Err(sqlx::Error::Database(e)) if e.is_unique_violation() => {
            return Err(super::JobError::Busy.into());
        }
        Err(e) => return Err(e.into()),
    };
    spawn(state, id);
    Ok(id)
}

/// Queues a check of every seeding torrent that has none queued. Returns
/// how many were queued.
pub async fn queue_all(state: &AppState) -> Result<usize, QueueError> {
    let torrents: Vec<i64> = sqlx::query_scalar(
        "SELECT p.torrent_id FROM placement p WHERE p.engine_state = 'seeding'
         AND NOT EXISTS (SELECT 1 FROM job j WHERE j.torrent_id = p.torrent_id
                         AND j.kind = 'verify' AND j.state IN ('queued', 'running'))
         ORDER BY p.torrent_id",
    )
    .fetch_all(&state.pool)
    .await?;
    let mut queued = 0;
    for t in torrents {
        match queue(state, t).await {
            Ok(_) => queued += 1,
            Err(QueueError::NotHeld(_) | QueueError::Job(super::JobError::Busy)) => {}
            Err(e) => return Err(e),
        }
    }
    Ok(queued)
}

pub(crate) async fn step(state: &AppState, id: i64) -> Result<Next, StepError> {
    let text: Option<String> = sqlx::query_scalar("SELECT progress_json FROM job WHERE id = ?1")
        .bind(id)
        .fetch_one(&state.pool)
        .await?;
    let mut progress: Progress = text
        .and_then(|t| serde_json::from_str(&t).ok())
        .unwrap_or_default();
    let row = sqlx::query(
        "SELECT p.torrent_id, p.save_path, p.volume_id, v.path, v.name, p.engine_name
         FROM job j JOIN placement p ON p.torrent_id = j.torrent_id
         JOIN volume v ON v.id = p.volume_id
         WHERE j.id = ?1 AND p.engine_state = 'seeding'",
    )
    .bind(id)
    .fetch_optional(&state.pool)
    .await?
    .ok_or_else(|| StepError::Fail("the torrent is no longer held".into()))?;
    let torrent_id: i64 = row.get(0);
    let save_path = PathBuf::from(row.get::<String, _>(1));
    let volume_id: i64 = row.get(2);
    let volume_path = PathBuf::from(row.get::<String, _>(3));
    let volume: String = row.get(4);
    let engine_name: Option<String> = row.get(5);
    if !volume_path.join(crate::storage::OWNED_DIR).is_dir() {
        return Err(StepError::Retry(format!(
            "volume {volume} is not mounted; waiting"
        )));
    }

    let files = sqlx::query(
        "SELECT f.disk_path, f.path, f.blob_id, b.sha256, b.size
         FROM torrent_file f LEFT JOIN blob b ON b.id = f.blob_id
         WHERE f.torrent_id = ?1 AND f.wanted = 1 ORDER BY f.file_index",
    )
    .bind(torrent_id)
    .fetch_all(&state.pool)
    .await?;
    progress.files_total = files.len() as u64;
    let skip = usize::try_from(progress.files_checked).unwrap_or(usize::MAX);
    for f in files.iter().skip(skip) {
        let disk_path: Option<String> = f.get(0);
        let repo_path: String = f.get(1);
        let blob_id: Option<i64> = f.get(2);
        let sha256: Option<String> = f.get(3);
        let size: Option<i64> = f.get(4);
        let (Some(blob_id), Some(sha256), Some(size)) = (blob_id, sha256, size) else {
            progress.files_unverifiable += 1;
            progress.files_checked += 1;
            continue;
        };
        let on_disk = save_path.join(disk_path.as_deref().unwrap_or(&repo_path));
        let permit = state
            .jobs
            .hashers
            .acquire()
            .await
            .map_err(|_| StepError::Retry("shutting down".into()))?;
        let hashed = tokio::task::spawn_blocking({
            let on_disk = on_disk.clone();
            move || super::hash::sha256_file(&on_disk)
        })
        .await
        .map_err(|e| StepError::Retry(format!("hashing task failed: {e}")))?;
        drop(permit);
        let why = match hashed {
            Ok((len, got)) if len == u64::try_from(size).unwrap_or(0) && got == sha256 => None,
            Ok((len, _)) if len != u64::try_from(size).unwrap_or(0) => {
                Some(format!("the file holds {len} bytes, not {size}"))
            }
            Ok(_) => Some("the file does not match its SHA-256".to_owned()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                Some("the file is missing".to_owned())
            }
            Err(e) => {
                return Err(StepError::Retry(format!(
                    "cannot read {}: {e}",
                    on_disk.display()
                )));
            }
        };
        let rel_path = relative(&volume_path, &on_disk);
        let (dev, ino) = inode(&on_disk);
        sqlx::query(
            "INSERT INTO replica (blob_id, volume_id, rel_path, state, dev, ino, verified_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6,
                     CASE WHEN ?4 = 'verified' THEN strftime('%Y-%m-%dT%H:%M:%fZ', 'now') END)
             ON CONFLICT (volume_id, rel_path) DO UPDATE SET
                 blob_id = excluded.blob_id, state = excluded.state, dev = excluded.dev,
                 ino = excluded.ino,
                 verified_at = coalesce(excluded.verified_at, replica.verified_at)",
        )
        .bind(blob_id)
        .bind(volume_id)
        .bind(&rel_path)
        .bind(if why.is_none() { "verified" } else { "corrupt" })
        .bind(dev)
        .bind(ino)
        .execute(&state.pool)
        .await?;
        if let Some(why) = why {
            progress.files_bad += 1;
            tracing::warn!(job = id, volume = %volume, path = %rel_path, "{why}");
            audit(
                &state.pool,
                "verify.corrupt",
                &rel_path,
                serde_json::json!({"volume": volume, "reason": why, "job": id}),
            )
            .await?;
        }
        progress.files_checked += 1;
        progress.bytes_checked += u64::try_from(size).unwrap_or(0);
        if !save_progress(&state.pool, id, &progress).await? {
            return Ok(Next::Wait);
        }
    }

    if progress.files_bad > 0
        && let Some(name) = engine_name
    {
        let command = nunatak_engine_proto::Command::Recheck { torrent: name };
        if let Err(e) = state.torrents.request(command).await {
            tracing::warn!(job = id, "cannot ask the engine to recheck: {e}");
        }
    }
    audit(
        &state.pool,
        "verify.done",
        &format!("torrent/{torrent_id}"),
        serde_json::json!({
            "job": id,
            "files_checked": progress.files_checked,
            "files_bad": progress.files_bad,
            "files_unverifiable": progress.files_unverifiable,
        }),
    )
    .await?;
    if !save_progress(&state.pool, id, &progress).await? {
        return Ok(Next::Wait);
    }
    if progress.files_bad > 0 {
        return Err(StepError::Fail(format!(
            "{} of {} files did not match; the engine is fetching the damaged pieces again",
            progress.files_bad, progress.files_total
        )));
    }
    Ok(Next::Done)
}
