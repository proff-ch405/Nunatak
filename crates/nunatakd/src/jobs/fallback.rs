//! Fetching a stalled torrent's files over HTTPS from Hugging Face.
//! See docs/architecture.md, section 6 ("Acquire").
//!
//! The files are fetched at the snapshot's pinned commit into
//! `<volume>/nunatak/incoming/<job id>/`, hashed as they stream in, and
//! renamed into the torrent's own layout. The torrent is then added back to
//! the engine, which seeds them. Hugging Face is used directly, never a
//! provider's WebSeed: Pirate Face's WebSeeds redirect to Hugging Face links
//! that expire.

use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::AppState;
use crate::catalog::{RepoType, is_hex};
use crate::engine::EngineError;
use crate::providers::huggingface::{self, DownloadError, HfError};

use super::acquire::{
    Expected, Progress, Stage, Target, advance, engine_error, expected_file, inode, placement,
    relative,
};
use super::{Next, StepError, save_progress};

/// What the acquire job needs to fall back to HTTPS.
pub struct Fallback {
    pub client: huggingface::Client,
    /// No progress for this long counts as stalled.
    pub stall: Duration,
}

impl Fallback {
    pub fn new(settings: &huggingface::Settings, token: Option<String>) -> Result<Self, String> {
        Ok(Self {
            client: huggingface::Client::new(&settings.url)?
                .with_token(token)
                .with_downloads_per_host(settings.downloads_per_host),
            stall: Duration::from_secs(settings.stall_minutes.max(1) * 60),
        })
    }
}

/// Where a job's HTTPS downloads land before they are moved into place.
pub fn incoming_dir(volume_path: &Path, job_id: i64) -> PathBuf {
    volume_path
        .join(crate::storage::OWNED_DIR)
        .join("incoming")
        .join(job_id.to_string())
}

fn download_error(path: &str, e: DownloadError) -> StepError {
    match e {
        DownloadError::Hf(HfError::Gated) => StepError::Fail(format!(
            "{path}: {}; set {} if you have accepted its terms",
            HfError::Gated,
            huggingface::TOKEN_ENV
        )),
        DownloadError::Hf(HfError::NotFound) => {
            StepError::Fail(format!("{path} is not on Hugging Face at this commit"))
        }
        DownloadError::Hf(HfError::Invalid(m)) => StepError::Fail(format!("{path}: {m}")),
        e @ DownloadError::TooLong { .. } => StepError::Fail(format!("{path}: {e}")),
        // Network trouble, a short transfer or a full disk: try again,
        // resuming from what arrived.
        other => StepError::Retry(format!("{path}: {other}")),
    }
}

/// The files to fetch: each one's path inside the torrent and its
/// catalog record.
pub(crate) async fn layout(
    state: &AppState,
    target: &Target,
    engine_name: Option<&str>,
) -> Result<Vec<(String, Expected)>, StepError> {
    let listed = match engine_name {
        Some(name) => match state.torrents.files(name).await {
            Ok(files) => Some(files),
            // No metadata yet: the engine does not know the file list.
            Err(EngineError::Refused(_)) => None,
            Err(e) => return Err(engine_error(e)),
        },
        None => None,
    };
    let mut out = Vec::new();
    match listed {
        Some(files) => {
            for f in files.iter().filter(|f| !f.pad) {
                let e = expected_file(&state.pool, target.snapshot_id, &f.path)
                    .await?
                    .ok_or_else(|| {
                        StepError::Fail(format!(
                            "{} is not in the snapshot's file list, so it cannot be fetched over HTTPS",
                            f.path
                        ))
                    })?;
                out.push((f.path.clone(), e));
            }
        }
        None => {
            // Without metadata, the layout can be worked out only for a
            // whole snapshot whose torrent name is known.
            let (Some(name), None, Some(snapshot)) =
                (&target.torrent_name, &target.subset, target.snapshot_id)
            else {
                return Err(StepError::Fail(
                    "the torrent stalled before its file list arrived, and the file list cannot be worked out"
                        .into(),
                ));
            };
            let paths: Vec<String> = sqlx::query_scalar(
                "SELECT path FROM snapshot_file WHERE snapshot_id = ?1 ORDER BY path",
            )
            .bind(snapshot)
            .fetch_all(&state.pool)
            .await?;
            let single = paths.len() == 1 && &paths[0] == name;
            for p in paths {
                let engine_path = if single {
                    p.clone()
                } else {
                    format!("{name}/{p}")
                };
                if let Some(e) = expected_file(&state.pool, Some(snapshot), &p).await? {
                    out.push((engine_path, e));
                }
            }
        }
    }
    out.retain(|(engine_path, _)| target.selection.matches_engine_path(engine_path));
    if out.is_empty() {
        return Err(StepError::Fail("the torrent has no files to fetch".into()));
    }
    Ok(out)
}

pub(crate) async fn fetch(
    state: &AppState,
    id: i64,
    target: &Target,
    progress: &mut Progress,
) -> Result<Next, StepError> {
    let fallback = state
        .http_fallback
        .as_ref()
        .ok_or_else(|| StepError::Fail("HTTPS fallback is turned off".into()))?;
    let (Some(repo_type), Some(repo_id), Some(revision)) =
        (&target.repo_type, &target.repo_id, &target.revision)
    else {
        return Err(StepError::Fail(
            "the listing has no repository and commit to fetch from".into(),
        ));
    };
    if !is_hex(revision, 40) {
        return Err(StepError::Fail("the listing's commit is not pinned".into()));
    }
    if state.vpn.borrow().held {
        return Err(StepError::Retry("waiting for the VPN".into()));
    }
    let repo_type = match repo_type.as_str() {
        "dataset" => RepoType::Dataset,
        _ => RepoType::Model,
    };

    let files = layout(state, target, progress.engine_name.as_deref()).await?;
    // Stop the torrent so it does not write to the same files.
    if let Some(name) = &progress.engine_name {
        match state.torrents.remove(name, false).await {
            Ok(()) | Err(EngineError::Refused(_)) => {}
            Err(e) => return Err(engine_error(e)),
        }
    }
    let (volume_id, volume_path, save_path) = placement(&state.pool, target.torrent_id).await?;
    let incoming = incoming_dir(&volume_path, id);
    progress.http = true;
    let mut all_verified = true;

    for (engine_path, e) in &files {
        let dest = save_path.join(engine_path);
        let rel_path = relative(&volume_path, &dest);
        if let Some(blob) = e.blob_id {
            let done: Option<i64> = sqlx::query_scalar(
                "SELECT 1 FROM replica WHERE volume_id = ?1 AND rel_path = ?2
                 AND blob_id = ?3 AND state = 'verified'",
            )
            .bind(volume_id)
            .bind(&rel_path)
            .bind(blob)
            .fetch_optional(&state.pool)
            .await?;
            if done.is_some() {
                continue;
            }
        }
        let part = incoming.join(engine_path);
        let url = fallback
            .client
            .file_url(repo_type, repo_id, revision, &e.path)
            .map_err(|err| StepError::Fail(err.to_string()))?;
        let got = fallback
            .client
            .download(url, &part, e.size, |_| {})
            .await
            .map_err(|err| download_error(&e.path, err))?;
        if let Some(want) = &e.sha256
            && &got != want
        {
            let _ = tokio::fs::remove_file(&part).await;
            return Err(StepError::Fail(format!(
                "{} from Hugging Face does not match the provider's SHA-256 (got {got})",
                e.path
            )));
        }
        if let Some(parent) = dest.parent() {
            tokio::fs::create_dir_all(parent).await.map_err(|err| {
                StepError::Retry(format!("cannot create {}: {err}", parent.display()))
            })?;
        }
        tokio::fs::rename(&part, &dest)
            .await
            .map_err(|err| StepError::Retry(format!("cannot move {} into place: {err}", e.path)))?;
        match (e.blob_id, &e.sha256) {
            (Some(blob), Some(_)) => {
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
                .bind(&rel_path)
                .bind(dev)
                .bind(ino)
                .execute(&state.pool)
                .await?;
            }
            _ => all_verified = false,
        }
        progress.http_bytes += e.size;
        if !save_progress(&state.pool, id, progress).await? {
            return Ok(Next::Wait);
        }
    }
    let _ = tokio::fs::remove_dir_all(&incoming).await;
    tracing::info!(
        job = id,
        bytes = progress.http_bytes,
        "files fetched over HTTPS"
    );
    // Back to the engine, which seeds what is now on disk.
    progress.seed_mode = all_verified;
    progress.stage = Stage::Add;
    advance(state, id, progress).await
}
