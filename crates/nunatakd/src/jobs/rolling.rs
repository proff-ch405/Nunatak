//! Rolling migration: fetching a torrent larger than every download volume.
//! See docs/architecture.md, section 6 ("Rolling migration").
//!
//! The torrent's full size is reserved on an archive volume, its final
//! home. Every file starts at priority 0. Each pass:
//!
//! 1. Files that finished downloading are hashed on the download volume
//!    and checked against the provider's SHA-256, then the engine is asked
//!    to move each one to its place on the archive volume (libtorrent's
//!    `rename_file` with an absolute path). It keeps seeding it from there.
//! 2. Files the engine has moved are read back on the archive volume and
//!    checked again; the space they held on the download volume is freed.
//! 3. More files are opened, in torrent order, while they fit below the
//!    download volume's high-water mark. A file larger than that is moved
//!    before it starts, so it downloads straight onto the archive.
//!
//! When every file is in the archive, the torrent's save path is set to
//! its archive folder and it seeds from there like any other.
//!
//! How `rename_file` behaves on network storage (it renames when it can and
//! copies when the rename crosses filesystems) needs testing on real
//! hardware before this is relied on for multi-terabyte models.

use std::collections::HashMap;
use std::path::Path;

use nunatak_engine_proto::Command;
use sqlx::Row;

use super::acquire::{
    Progress, Stage, Target, engine_error, expected_file, inode, placement, record_file, relative,
};
use super::{Next, StepError, audit, save_progress};
use crate::AppState;
use crate::engine::EngineError;
use crate::storage::Role;
use crate::storage::ledger::{self, LedgerError};

/// Where a rolling download stages its data and where it ends up.
pub struct Plan {
    pub download: String,
    pub archive: String,
}

/// Decides whether a download of `size` bytes needs a rolling migration,
/// and if so reserves its full size on an archive volume. None means the
/// usual path: the torrent fits a download volume, there is no separate
/// archive, or rolling migration is turned off.
pub(crate) async fn plan(
    state: &AppState,
    id: i64,
    size: u64,
    label: &str,
) -> Result<Option<Plan>, StepError> {
    if !state.backpressure.rolling {
        return Ok(None);
    }
    let probe = state.probe.read().await.clone();
    let Some(probe) = probe else {
        return Err(StepError::Retry("storage has not been checked yet".into()));
    };
    let summaries = ledger::summaries(&state.pool)
        .await
        .map_err(|e| StepError::Retry(e.to_string()))?;
    let usable: Vec<_> = summaries
        .into_iter()
        .filter(|s| probe.volume(&s.name).is_some_and(|p| p.ok))
        .collect();
    let downloads: Vec<_> = usable
        .iter()
        .filter(|s| s.roles.contains(&Role::Download) && !s.roles.contains(&Role::Archive))
        .collect();
    let mut archives: Vec<_> = usable
        .iter()
        .filter(|s| s.roles.contains(&Role::Archive) && !s.roles.contains(&Role::Download))
        .collect();
    let both = usable
        .iter()
        .any(|s| s.roles.contains(&Role::Archive) && s.roles.contains(&Role::Download));
    if downloads.is_empty()
        || archives.is_empty()
        || both
        || downloads.iter().any(|d| d.budget_bytes >= size)
    {
        return Ok(None);
    }
    let download = downloads
        .iter()
        .max_by_key(|d| d.budget_bytes)
        .map(|d| d.name.clone())
        .unwrap_or_default();
    archives.sort_by_key(|a| std::cmp::Reverse(a.available_bytes));
    let most = archives[0].available_bytes;
    let reason = format!("download {label}");
    for a in &archives {
        let req = ledger::Request {
            volume: &a.name,
            bytes: size,
            reason: &reason,
            job_id: Some(id),
            ttl: None,
            disk_available: probe.volume(&a.name).and_then(|p| p.available_bytes),
        };
        match ledger::reserve(&state.pool, &req).await {
            Ok(_) => {
                tracing::info!(
                    job = id,
                    size,
                    download = %download,
                    archive = %a.name,
                    "larger than every download volume; fetching a few files at a time"
                );
                return Ok(Some(Plan {
                    download,
                    archive: a.name.clone(),
                }));
            }
            Err(LedgerError::OverBudget { .. } | LedgerError::DiskFull { .. }) => continue,
            Err(e) => return Err(StepError::Retry(e.to_string())),
        }
    }
    Err(StepError::Fail(format!(
        "no archive volume has room: {size} bytes needed, {most} bytes free at most"
    )))
}

/// The reservation reason for one file's space on the download volume.
fn file_reason(index: i64) -> String {
    format!("rolling file {index}")
}

struct Row_ {
    index: i64,
    size: u64,
    roll: String,
    disk_path: String,
    blob_id: Option<i64>,
    sha256: Option<String>,
}

/// One pass of a rolling download.
pub(crate) async fn step(
    state: &AppState,
    id: i64,
    target: &Target,
    progress: &mut Progress,
) -> Result<Next, StepError> {
    let Some(name) = progress.engine_name.clone() else {
        progress.stage = Stage::Add;
        return super::acquire::advance(state, id, progress).await;
    };
    let statuses = state.torrents.status().await.map_err(engine_error)?;
    let Some(status) = statuses.into_iter().find(|t| t.torrent == name) else {
        // The engine lost it. Adding it again picks up its resume data,
        // which remembers the files already moved.
        progress.stage = Stage::Add;
        return super::acquire::advance(state, id, progress).await;
    };
    if let Some(error) = status.error {
        return Err(StepError::Fail(format!(
            "the engine stopped the torrent: {error}"
        )));
    }
    let files = match state.torrents.files(&name).await {
        Ok(f) => f,
        Err(EngineError::Refused(_)) => return Ok(Next::Wait),
        Err(e) => return Err(engine_error(e)),
    };
    let archive_name = progress
        .archive_volume
        .clone()
        .ok_or_else(|| StepError::Fail("the archive volume is not recorded".into()))?;
    let archive = state
        .volumes
        .iter()
        .find(|v| v.name == archive_name)
        .ok_or_else(|| StepError::Fail(format!("volume {archive_name} is no longer configured")))?;
    let archive_dir = archive.owned_dir().join("torrents").join(target.hash());
    let archive_id: i64 = sqlx::query_scalar("SELECT id FROM volume WHERE name = ?1")
        .bind(&archive_name)
        .fetch_one(&state.pool)
        .await?;
    let (download_id, _, save_path) = placement(&state.pool, target.torrent_id).await?;
    let download_name: String = sqlx::query_scalar("SELECT name FROM volume WHERE id = ?1")
        .bind(download_id)
        .fetch_one(&state.pool)
        .await?;

    // First pass: list the files and mark the wanted ones pending.
    let listed: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM torrent_file WHERE torrent_id = ?1 AND roll IS NOT NULL",
    )
    .bind(target.torrent_id)
    .fetch_one(&state.pool)
    .await?;
    if listed == 0 {
        for f in files.iter().filter(|f| !f.pad) {
            let expected = expected_file(&state.pool, target.snapshot_id, &f.path).await?;
            let wanted = target.selection.matches_engine_path(&f.path);
            record_file(&state.pool, target.torrent_id, f, expected.as_ref(), wanted).await?;
        }
        sqlx::query(
            "UPDATE torrent_file SET roll = 'pending' WHERE torrent_id = ?1 AND wanted = 1",
        )
        .bind(target.torrent_id)
        .execute(&state.pool)
        .await?;
        progress.files_total = files
            .iter()
            .filter(|f| !f.pad && target.selection.matches_engine_path(&f.path))
            .count() as u64;
    }

    let rows: Vec<Row_> = sqlx::query(
        "SELECT f.file_index, f.size, f.roll, f.disk_path, f.blob_id, b.sha256
         FROM torrent_file f LEFT JOIN blob b ON b.id = f.blob_id
         WHERE f.torrent_id = ?1 AND f.roll IS NOT NULL ORDER BY f.file_index",
    )
    .bind(target.torrent_id)
    .fetch_all(&state.pool)
    .await?
    .iter()
    .map(|r| Row_ {
        index: r.get(0),
        size: u64::try_from(r.get::<i64, _>(1)).unwrap_or(0),
        roll: r.get(2),
        disk_path: r.get::<Option<String>, _>(3).unwrap_or_default(),
        blob_id: r.get(4),
        sha256: r.get(5),
    })
    .collect();
    let engine_files: HashMap<i64, &nunatak_engine_proto::FileInfo> =
        files.iter().map(|f| (i64::from(f.index), f)).collect();
    let failures = state.engine.borrow().rename_failures.clone();
    let archive_path = |r: &Row_| archive_dir.join(&r.disk_path);
    let mut changed = false;

    for r in &rows {
        let Some(f) = engine_files.get(&r.index) else {
            continue;
        };
        let dest = archive_path(r);
        let dest_text = dest.to_string_lossy();
        let at_archive = f.path == dest_text;
        match r.roll.as_str() {
            "active" if f.done >= r.size => {
                if !at_archive {
                    // Check the download copy before it moves.
                    let on_disk = save_path.join(&r.disk_path);
                    if !check(state, &on_disk, r).await? {
                        return Err(StepError::Fail(format!(
                            "{} does not match the provider's SHA-256",
                            r.disk_path
                        )));
                    }
                    if let Some(parent) = dest.parent() {
                        tokio::fs::create_dir_all(parent).await.map_err(|e| {
                            StepError::Retry(format!("cannot create {}: {e}", parent.display()))
                        })?;
                    }
                    rename(state, &name, r.index, &dest).await?;
                }
                set_roll(state, target.torrent_id, r.index, "moving").await?;
                changed = true;
            }
            "moving" if at_archive => {
                if let Some(fail) = failures
                    .iter()
                    .rev()
                    .find(|x| x.torrent == name && i64::from(x.index) == r.index)
                {
                    return Err(StepError::Fail(format!(
                        "cannot move {} to the archive: {}",
                        r.disk_path, fail.message
                    )));
                }
                if !tokio::fs::try_exists(&dest).await.unwrap_or(false) {
                    // The engine is still moving it.
                    continue;
                }
                if !check(state, &dest, r).await? {
                    // The archive copy is wrong: fetch its pieces again,
                    // this time straight into the archive.
                    tracing::warn!(job = id, file = %r.disk_path, "archive copy does not match; checking again");
                    state
                        .torrents
                        .request(Command::Recheck {
                            torrent: name.clone(),
                        })
                        .await
                        .map_err(engine_error)?;
                    set_roll(state, target.torrent_id, r.index, "active").await?;
                    continue;
                }
                if let Some(blob) = r.blob_id.filter(|_| r.sha256.is_some()) {
                    let (dev, ino) = inode(&dest);
                    sqlx::query(
                        "INSERT INTO replica (blob_id, volume_id, rel_path, state, dev, ino, verified_at)
                         VALUES (?1, ?2, ?3, 'verified', ?4, ?5, strftime('%Y-%m-%dT%H:%M:%fZ', 'now'))
                         ON CONFLICT (volume_id, rel_path) DO UPDATE SET
                             blob_id = excluded.blob_id, state = 'verified', dev = excluded.dev,
                             ino = excluded.ino, verified_at = excluded.verified_at",
                    )
                    .bind(blob)
                    .bind(archive_id)
                    .bind(relative(&archive.path, &dest))
                    .bind(dev)
                    .bind(ino)
                    .execute(&state.pool)
                    .await?;
                    progress.files_verified += 1;
                } else {
                    progress.files_unverified += 1;
                }
                // Its space on the download volume is free again.
                sqlx::query("DELETE FROM reservation WHERE job_id = ?1 AND reason = ?2")
                    .bind(id)
                    .bind(file_reason(r.index))
                    .execute(&state.pool)
                    .await?;
                set_roll(state, target.torrent_id, r.index, "done").await?;
                progress.files_moved += 1;
                changed = true;
            }
            "moving" => {
                // The engine has not taken the new path yet; ask again in
                // case the request was lost with an engine restart.
                if !failures
                    .iter()
                    .any(|x| x.torrent == name && i64::from(x.index) == r.index)
                {
                    rename(state, &name, r.index, &dest).await?;
                }
            }
            "done" if !at_archive => {
                // Added again without resume data: point it back at the
                // archive copy.
                rename(state, &name, r.index, &dest).await?;
            }
            _ => {}
        }
    }

    // Reload states after the moves above, then open more files.
    let mut rolls: HashMap<i64, String> = sqlx::query(
        "SELECT file_index, roll FROM torrent_file WHERE torrent_id = ?1 AND roll IS NOT NULL",
    )
    .bind(target.torrent_id)
    .fetch_all(&state.pool)
    .await?
    .iter()
    .map(|r| (r.get(0), r.get(1)))
    .collect();
    let in_flight = rows
        .iter()
        .filter(|r| matches!(rolls.get(&r.index).map(String::as_str), Some("active")))
        .count();
    let summary = ledger::summary(&state.pool, &download_name)
        .await
        .map_err(|e| StepError::Retry(e.to_string()))?;
    let high_water = summary
        .budget_bytes
        .saturating_mul(u64::from(state.backpressure.high_water_percent))
        / 100;
    let mut filled = summary.used_bytes.saturating_add(summary.reserved_bytes);
    let mut opened_now = 0usize;
    let probe = state.probe.read().await.clone();
    let disk_available = probe
        .as_ref()
        .and_then(|p| p.volume(&download_name))
        .and_then(|p| p.available_bytes);
    let pending: Vec<&Row_> = rows
        .iter()
        .filter(|r| rolls.get(&r.index).map(String::as_str) == Some("pending"))
        .collect();
    for r in pending {
        if r.size > high_water {
            // Too large to stage: move it first, so it downloads onto the
            // archive. One at a time, so the archive is not flooded.
            if in_flight + opened_now > 0 {
                break;
            }
            let dest = archive_path(r);
            if let Some(parent) = dest.parent() {
                tokio::fs::create_dir_all(parent).await.map_err(|e| {
                    StepError::Retry(format!("cannot create {}: {e}", parent.display()))
                })?;
            }
            rename(state, &name, r.index, &dest).await?;
        } else {
            if filled.saturating_add(r.size) > high_water {
                break;
            }
            let req = ledger::Request {
                volume: &download_name,
                bytes: r.size,
                reason: &file_reason(r.index),
                job_id: Some(id),
                ttl: None,
                disk_available,
            };
            match ledger::reserve(&state.pool, &req).await {
                Ok(_) => {}
                Err(LedgerError::OverBudget { .. } | LedgerError::DiskFull { .. }) => break,
                Err(e) => return Err(StepError::Retry(e.to_string())),
            }
            filled = filled.saturating_add(r.size);
        }
        set_roll(state, target.torrent_id, r.index, "active").await?;
        rolls.insert(r.index, "active".into());
        opened_now += 1;
        changed = true;
    }

    if changed || !progress.priorities_set {
        let priorities: Vec<u8> = files
            .iter()
            .map(
                |f| match rolls.get(&i64::from(f.index)).map(String::as_str) {
                    Some("pending") | None => 0,
                    Some(_) => 4,
                },
            )
            .collect();
        state
            .torrents
            .request(Command::SetFilePriorities {
                torrent: name.clone(),
                priorities,
            })
            .await
            .map_err(engine_error)?;
        progress.priorities_set = true;
    }

    let done_bytes: u64 = rows
        .iter()
        .map(|r| match rolls.get(&r.index).map(String::as_str) {
            Some("done" | "moving") => r.size,
            _ => engine_files.get(&r.index).map_or(0, |f| f.done.min(r.size)),
        })
        .sum();
    progress.bytes_done = done_bytes;
    progress.download_rate = status.download_rate;
    progress.peers = status.peers;

    if !rolls.is_empty() && rolls.values().all(|v| v == "done") {
        return finish(
            state,
            id,
            target,
            progress,
            &name,
            &archive_dir,
            archive_id,
            &save_path,
        )
        .await;
    }
    if !save_progress(&state.pool, id, progress).await? {
        return Ok(Next::Wait);
    }
    Ok(Next::Wait)
}

/// Hashes a file and compares it with the provider's SHA-256, or only its
/// size when none was published. Returns whether it matched.
async fn check(state: &AppState, path: &Path, r: &Row_) -> Result<bool, StepError> {
    let Some(want) = r.sha256.clone() else {
        let len = tokio::fs::metadata(path)
            .await
            .map(|m| m.len())
            .unwrap_or(0);
        return Ok(len == r.size);
    };
    let permit = state
        .jobs
        .hashers
        .acquire()
        .await
        .map_err(|_| StepError::Retry("shutting down".into()))?;
    let hashed = tokio::task::spawn_blocking({
        let path = path.to_path_buf();
        move || super::hash::sha256_file(&path)
    })
    .await
    .map_err(|e| StepError::Retry(format!("hashing task failed: {e}")))?;
    drop(permit);
    let (len, got) =
        hashed.map_err(|e| StepError::Retry(format!("cannot read {}: {e}", path.display())))?;
    Ok(len == r.size && got == want)
}

async fn rename(state: &AppState, name: &str, index: i64, dest: &Path) -> Result<(), StepError> {
    state
        .torrents
        .request(Command::RenameFile {
            torrent: name.to_owned(),
            index: u32::try_from(index).unwrap_or(0),
            path: dest.to_string_lossy().into_owned(),
        })
        .await
        .map_err(engine_error)?;
    Ok(())
}

async fn set_roll(
    state: &AppState,
    torrent_id: i64,
    index: i64,
    roll: &str,
) -> Result<(), sqlx::Error> {
    sqlx::query("UPDATE torrent_file SET roll = ?3 WHERE torrent_id = ?1 AND file_index = ?2")
        .bind(torrent_id)
        .bind(index)
        .bind(roll)
        .execute(&state.pool)
        .await?;
    Ok(())
}

/// Every file is in the archive: the torrent now lives there.
#[allow(clippy::too_many_arguments)]
async fn finish(
    state: &AppState,
    id: i64,
    target: &Target,
    progress: &mut Progress,
    name: &str,
    archive_dir: &Path,
    archive_id: i64,
    download_dir: &Path,
) -> Result<Next, StepError> {
    let dir = archive_dir.to_string_lossy().into_owned();
    state
        .torrents
        .request(Command::SetSavePath {
            torrent: name.to_owned(),
            save_path: dir.clone(),
        })
        .await
        .map_err(engine_error)?;
    // Each file was moved by absolute path. Now that the save path is the
    // archive folder, name them relative to it again (the same place on
    // disk), so later moves of the whole torrent carry them along.
    let rows = sqlx::query(
        "SELECT file_index, disk_path FROM torrent_file
         WHERE torrent_id = ?1 AND wanted = 1 AND disk_path IS NOT NULL",
    )
    .bind(target.torrent_id)
    .fetch_all(&state.pool)
    .await?;
    for r in rows {
        state
            .torrents
            .request(Command::RenameFile {
                torrent: name.to_owned(),
                index: u32::try_from(r.get::<i64, _>(0)).unwrap_or(0),
                path: r.get(1),
            })
            .await
            .map_err(engine_error)?;
    }
    let total: i64 = sqlx::query_scalar(
        "SELECT coalesce(sum(size), 0) FROM torrent_file WHERE torrent_id = ?1 AND wanted = 1",
    )
    .bind(target.torrent_id)
    .fetch_one(&state.pool)
    .await?;
    let total = u64::try_from(total).unwrap_or(0);
    let mut tx = crate::db::begin_write(&state.pool).await?;
    sqlx::query(
        "UPDATE placement SET volume_id = ?2, save_path = ?3, engine_state = 'seeding'
         WHERE torrent_id = ?1",
    )
    .bind(target.torrent_id)
    .bind(archive_id)
    .bind(&dir)
    .execute(&mut *tx)
    .await?;
    sqlx::query("UPDATE torrent_file SET roll = NULL WHERE torrent_id = ?1")
        .bind(target.torrent_id)
        .execute(&mut *tx)
        .await?;
    sqlx::query("DELETE FROM reservation WHERE job_id = ?1")
        .bind(id)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    ledger::add_usage(&state.pool, archive_id, total)
        .await
        .map_err(|e| StepError::Retry(e.to_string()))?;
    match tokio::fs::remove_dir_all(download_dir).await {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => tracing::warn!(job = id, "cannot delete {}: {e}", download_dir.display()),
    }
    audit(
        &state.pool,
        "acquire.verified",
        &format!("torrent/{}", target.torrent_id),
        serde_json::json!({
            "job": id,
            "files_verified": progress.files_verified,
            "files_unverified": progress.files_unverified,
            "bytes": total,
            "rolling": true,
        }),
    )
    .await?;
    tracing::info!(
        job = id,
        torrent = %target.label,
        files = progress.files_moved,
        "every file is in the archive; seeding"
    );
    progress.bytes_done = total;
    progress.download_rate = 0;
    progress.stage = Stage::Seed;
    if !save_progress(&state.pool, id, progress).await? {
        return Ok(Next::Wait);
    }
    Ok(Next::Done)
}
