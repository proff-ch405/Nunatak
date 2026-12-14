//! Zero-copy reuse of files Nunatak already holds. See docs/architecture.md,
//! section 6 ("Acquire", step 2).
//!
//! Before a torrent is added to the engine, each of its files whose SHA-256
//! matches a verified copy on a volume that can hardlink to the download's
//! volume is linked into place. The same bytes then seed in both torrents,
//! for example an OpenFace torrent and a Pirate Face torrent of the same
//! model, from one copy on disk. When every file was linked the torrent is
//! added in seed mode; otherwise the engine checks the linked files' pieces
//! and downloads only the rest.

use std::path::{Path, PathBuf};

use sqlx::Row;

use crate::AppState;

use super::StepError;
use super::acquire::{Progress, Target, inode, placement, relative};

/// What linking found.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Linked {
    pub files: u64,
    pub bytes: u64,
    /// Every file of the torrent is now in place.
    pub complete: bool,
}

/// Links every file it can. A torrent whose layout cannot be worked out
/// before its metadata arrives is left to download as usual.
pub(crate) async fn link_local(
    state: &AppState,
    id: i64,
    target: &Target,
    progress: &mut Progress,
) -> Result<Linked, StepError> {
    let Ok(files) = super::fallback::layout(state, target, None).await else {
        return Ok(Linked::default());
    };
    let (volume_id, volume_path, save_path) = placement(&state.pool, target.torrent_id).await?;
    let volume: String = sqlx::query_scalar("SELECT name FROM volume WHERE id = ?1")
        .bind(volume_id)
        .fetch_one(&state.pool)
        .await?;
    let probe = state.probe.read().await.clone();
    let can_link = |other: &str| {
        other == volume
            || probe
                .as_ref()
                .and_then(|p| p.pair(other, &volume))
                .is_some_and(|p| p.hardlink)
    };

    let mut linked = Linked::default();
    let mut missing = 0usize;
    for (engine_path, e) in &files {
        let dest = save_path.join(engine_path);
        let Some(blob) = e.blob_id.filter(|_| e.sha256.is_some()) else {
            missing += 1;
            continue;
        };
        if tokio::fs::symlink_metadata(&dest).await.is_ok() {
            // Something is already there, from an earlier attempt or a
            // download; the engine's check decides what it is worth.
            missing += 1;
            continue;
        }
        let sources = sqlx::query(
            "SELECT v.name, v.path, r.rel_path FROM replica r JOIN volume v ON v.id = r.volume_id
             WHERE r.blob_id = ?1 AND r.state = 'verified' AND v.active = 1
             ORDER BY v.id = ?2 DESC, r.id",
        )
        .bind(blob)
        .bind(volume_id)
        .fetch_all(&state.pool)
        .await?;
        let mut done = false;
        for s in sources {
            let name: String = s.get(0);
            if !can_link(&name) {
                continue;
            }
            let src = PathBuf::from(s.get::<String, _>(1)).join(s.get::<String, _>(2));
            if link(&src, &dest, e.size).await {
                let (dev, ino) = inode(&dest);
                sqlx::query(
                    "INSERT INTO replica (blob_id, volume_id, rel_path, state, dev, ino, verified_at)
                     VALUES (?1, ?2, ?3, 'verified', ?4, ?5, strftime('%Y-%m-%dT%H:%M:%fZ', 'now'))
                     ON CONFLICT (volume_id, rel_path) DO UPDATE SET
                         blob_id = excluded.blob_id, state = 'verified', dev = excluded.dev,
                         ino = excluded.ino, verified_at = excluded.verified_at",
                )
                .bind(blob)
                .bind(volume_id)
                .bind(relative(&volume_path, &dest))
                .bind(dev)
                .bind(ino)
                .execute(&state.pool)
                .await?;
                linked.files += 1;
                linked.bytes += e.size;
                done = true;
                break;
            }
        }
        if !done {
            missing += 1;
        }
    }
    linked.complete = missing == 0 && linked.files > 0;
    if linked.files > 0 {
        tracing::info!(
            job = id,
            torrent = %target.label,
            files = linked.files,
            bytes = linked.bytes,
            complete = linked.complete,
            "reused files already held, without copying"
        );
        progress.linked_files = linked.files;
        progress.linked_bytes = linked.bytes;
        if linked.complete {
            progress.seed_mode = true;
        }
    }
    Ok(linked)
}

/// Hardlinks `src` to `dest` if `src` is a regular file of `size` bytes.
async fn link(src: &Path, dest: &Path, size: u64) -> bool {
    match tokio::fs::metadata(src).await {
        Ok(m) if m.is_file() && m.len() == size => {}
        _ => return false,
    }
    if let Some(parent) = dest.parent()
        && tokio::fs::create_dir_all(parent).await.is_err()
    {
        return false;
    }
    match tokio::fs::hard_link(src, dest).await {
        Ok(()) => true,
        Err(e) => {
            tracing::debug!("cannot link {} to {}: {e}", src.display(), dest.display());
            false
        }
    }
}
