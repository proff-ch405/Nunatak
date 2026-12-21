//! Adds a Hugging Face repository that no provider lists as a torrent.
//!
//! Steps, each saved before the next starts:
//!
//! 1. **reserve**: reserve the repository's size on a download volume.
//! 2. **fetch**: download every file over HTTPS at the pinned commit into
//!    `<volume>/nunatak/incoming/<job>/<name>/`, resuming partial files.
//!    LFS files are checked against their SHA-256, the others against
//!    their git object hash; the SHA-256 of each is recorded.
//! 3. **create**: the engine makes a hybrid torrent of the folder, which is
//!    moved to `<volume>/nunatak/torrents/<info hash>/`.
//! 4. **hand-off**: an acquire job for the new listing adds the torrent,
//!    finds every piece on disk, verifies and seeds it as for any other.
//!
//! The torrent is Nunatak's own: no one else seeds it unless it is shared.
//! A failed or cancelled job deletes what it downloaded.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use sha1::{Digest as _, Sha1};
use sqlx::Row;

use super::acquire::{self, Origin};
use super::fallback::incoming_dir;
use super::{Job, JobError, Next, StepError, audit, get, save_progress, spawn};
use crate::AppState;
use crate::catalog::{CatalogItem, FileEntry, RepoType, TorrentRef, is_hex, store};
use crate::providers::huggingface::{self, DownloadError, HfError, HfFile};

pub const KIND: &str = "hf_add";
/// The provider Hugging Face listings are stored under.
pub const PROVIDER: &str = "huggingface";

#[derive(Debug, Clone, Deserialize)]
pub struct HfAddRequest {
    #[serde(default = "model")]
    pub repo_type: RepoType,
    pub repo_id: String,
    /// A branch, tag or commit; the default branch when unset.
    #[serde(default)]
    pub revision: Option<String>,
}

fn model() -> RepoType {
    RepoType::Model
}

#[derive(Debug, thiserror::Error)]
pub enum HfAddError {
    #[error("Hugging Face downloads are turned off ([huggingface] fallback = false)")]
    Off,
    #[error("Hugging Face: {0}")]
    Hf(#[from] HfError),
    #[error("the repository has no files at this commit")]
    Empty,
    #[error("this repository at this commit is already held or being added")]
    Held,
    #[error(transparent)]
    Store(#[from] store::StoreError),
    #[error(transparent)]
    Job(#[from] JobError),
}

impl From<sqlx::Error> for HfAddError {
    fn from(e: sqlx::Error) -> Self {
        HfAddError::Job(e.into())
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Stage {
    #[default]
    Reserve,
    Fetch,
    Create,
    Handoff,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Progress {
    pub stage: Stage,
    pub volume: Option<String>,
    pub bytes_total: u64,
    pub bytes_done: u64,
    pub files_total: u64,
    pub files_done: u64,
    pub torrent: Option<String>,
    /// The acquire job that took over.
    pub acquire_job: Option<i64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct Target {
    repo_type: RepoType,
    repo_id: String,
    revision: String,
    external_id: String,
}

impl Target {
    /// The torrent's top folder: the repository's name.
    fn name(&self) -> &str {
        self.repo_id.rsplit('/').next().unwrap_or(&self.repo_id)
    }
}

fn client(state: &AppState) -> Result<&huggingface::Client, HfAddError> {
    state
        .http_fallback
        .as_ref()
        .map(|f| &f.client)
        .ok_or(HfAddError::Off)
}

/// Looks the repository up, stores it as a Hugging Face listing and queues
/// the job.
pub async fn create(state: &AppState, req: &HfAddRequest) -> Result<Job, HfAddError> {
    let client = client(state)?;
    let revision = req.revision.as_deref().unwrap_or("main");
    let commit = client
        .resolve(req.repo_type, &req.repo_id, revision)
        .await?;
    let files = client.files(req.repo_type, &req.repo_id, &commit).await?;
    if files.is_empty() {
        return Err(HfAddError::Empty);
    }
    let external_id = format!("{}@{commit}", req.repo_id);
    let busy: Option<i64> = sqlx::query_scalar(
        "SELECT 1 FROM job WHERE kind = ?1 AND state IN ('queued', 'running')
           AND json_extract(target_json, '$.external_id') = ?2
         UNION ALL
         SELECT 1 FROM listing l JOIN provider p ON p.id = l.provider_id
           JOIN torrent t ON t.listing_id = l.id JOIN placement pl ON pl.torrent_id = t.id
         WHERE p.name = ?3 AND l.external_id = ?2
         LIMIT 1",
    )
    .bind(KIND)
    .bind(&external_id)
    .bind(PROVIDER)
    .fetch_optional(&state.pool)
    .await?;
    if busy.is_some() {
        return Err(HfAddError::Held);
    }

    let provider = store::ensure_provider(&state.pool, PROVIDER, PROVIDER).await?;
    let item = listing(req, &commit, &external_id, &files, None);
    store::apply_listings(&state.pool, provider, &[item]).await?;
    let snapshot_id: i64 = sqlx::query_scalar(
        "SELECT l.snapshot_id FROM listing l JOIN provider p ON p.id = l.provider_id
         WHERE p.name = ?1 AND l.external_id = ?2",
    )
    .bind(PROVIDER)
    .bind(&external_id)
    .fetch_one(&state.pool)
    .await?;

    let target = Target {
        repo_type: req.repo_type,
        repo_id: req.repo_id.clone(),
        revision: commit,
        external_id,
    };
    let target_json = serde_json::to_value(&target).expect("target serializes");
    let mut tx = crate::db::begin_write(&state.pool).await?;
    let id: i64 =
        sqlx::query_scalar("INSERT INTO job (kind, target_json) VALUES (?1, ?2) RETURNING id")
            .bind(KIND)
            .bind(target_json.to_string())
            .fetch_one(&mut *tx)
            .await?;
    sqlx::query(
        "INSERT INTO intent (snapshot_id, kind) VALUES (?1, 'manual')
         ON CONFLICT (snapshot_id, kind) DO NOTHING",
    )
    .bind(snapshot_id)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    audit(
        &state.pool,
        "hf_add.request",
        &format!("job/{id}"),
        target_json,
    )
    .await?;
    spawn(state, id);
    Ok(get(&state.pool, id).await?)
}

fn listing(
    req: &HfAddRequest,
    commit: &str,
    external_id: &str,
    files: &[HfFile],
    torrent: Option<TorrentRef>,
) -> CatalogItem {
    CatalogItem {
        external_id: external_id.to_owned(),
        repo_type: req.repo_type,
        repo_id: req.repo_id.clone(),
        revision: Some(commit.to_owned()),
        license: None,
        subset: None,
        size_bytes: Some(files.iter().map(|f| f.size).sum()),
        files: files
            .iter()
            .map(|f| FileEntry {
                path: f.path.clone(),
                size: f.size,
                sha256: f.sha256.clone(),
                pieces_root: None,
                format: None,
            })
            .collect(),
        torrent,
        tier: None,
        health: None,
        seeders: None,
        leechers: None,
        slice_min_seeders: None,
        verified_witnesses: None,
        security_status: None,
        ready: true,
        provider_updated_at: None,
        raw_json: None,
    }
}

async fn load(state: &AppState, id: i64) -> Result<(Target, Progress), StepError> {
    let row = sqlx::query("SELECT target_json, progress_json FROM job WHERE id = ?1")
        .bind(id)
        .fetch_one(&state.pool)
        .await?;
    let target: Target = serde_json::from_str(&row.get::<String, _>(0))
        .map_err(|e| StepError::Fail(format!("bad job target: {e}")))?;
    let progress = row
        .get::<Option<String>, _>(1)
        .and_then(|t| serde_json::from_str(&t).ok())
        .unwrap_or_default();
    Ok((target, progress))
}

pub(crate) async fn step(state: &AppState, id: i64) -> Result<Next, StepError> {
    let (target, mut progress) = load(state, id).await?;
    match progress.stage {
        Stage::Reserve => reserve(state, id, &target, &mut progress).await,
        Stage::Fetch => fetch(state, id, &target, &mut progress).await,
        Stage::Create => create_torrent(state, id, &target, &mut progress).await,
        Stage::Handoff => handoff(state, id, &target, &mut progress).await,
    }
}

async fn advance(state: &AppState, id: i64, progress: &Progress) -> Result<Next, StepError> {
    if save_progress(&state.pool, id, progress).await? {
        Ok(Next::Continue)
    } else {
        Ok(Next::Wait)
    }
}

/// The listing's files, in path order, with their expected SHA-256.
async fn files(
    state: &AppState,
    target: &Target,
) -> Result<Vec<(String, u64, Option<String>)>, StepError> {
    let rows = sqlx::query(
        "SELECT f.path, f.size, b.sha256 FROM listing l
         JOIN provider p ON p.id = l.provider_id
         JOIN snapshot_file f ON f.snapshot_id = l.snapshot_id
         LEFT JOIN blob b ON b.id = f.blob_id
         WHERE p.name = ?1 AND l.external_id = ?2
         ORDER BY f.path",
    )
    .bind(PROVIDER)
    .bind(&target.external_id)
    .fetch_all(&state.pool)
    .await?;
    Ok(rows
        .iter()
        .map(|r| (r.get(0), r.get::<i64, _>(1) as u64, r.get(2)))
        .collect())
}

fn volume_path(state: &AppState, name: &str) -> Result<PathBuf, StepError> {
    state
        .volumes
        .iter()
        .find(|v| v.name == name)
        .map(|v| v.path.clone())
        .ok_or_else(|| StepError::Fail(format!("volume {name} is no longer configured")))
}

async fn reserve(
    state: &AppState,
    id: i64,
    target: &Target,
    progress: &mut Progress,
) -> Result<Next, StepError> {
    let files = files(state, target).await?;
    let size: u64 = files.iter().map(|f| f.1).sum();
    let existing: Option<String> = sqlx::query_scalar(
        "SELECT v.name FROM reservation r JOIN volume v ON v.id = r.volume_id
         WHERE r.job_id = ?1 LIMIT 1",
    )
    .bind(id)
    .fetch_optional(&state.pool)
    .await?;
    let volume = match existing {
        Some(v) => v,
        None => acquire::pick_and_reserve(state, id, size, &target.repo_id).await?,
    };
    progress.volume = Some(volume);
    progress.bytes_total = size;
    progress.files_total = files.len() as u64;
    progress.stage = Stage::Fetch;
    advance(state, id, progress).await
}

async fn fetch(
    state: &AppState,
    id: i64,
    target: &Target,
    progress: &mut Progress,
) -> Result<Next, StepError> {
    if state.vpn.borrow().held {
        return Err(StepError::Retry("waiting for the VPN".into()));
    }
    let client = client(state).map_err(|e| StepError::Fail(e.to_string()))?;
    let volume = progress.volume.clone().unwrap_or_default();
    let root = incoming_dir(&volume_path(state, &volume)?, id).join(target.name());
    // Git object hashes, for files without a SHA-256.
    let upstream = client
        .files(target.repo_type, &target.repo_id, &target.revision)
        .await
        .map_err(|e| match e {
            HfError::Gated | HfError::NotFound => StepError::Fail(e.to_string()),
            other => StepError::Retry(other.to_string()),
        })?;
    let files = files(state, target).await?;
    progress.bytes_done = 0;
    progress.files_done = 0;
    for (path, size, sha256) in &files {
        let dest = root.join(path);
        let url = client
            .file_url(target.repo_type, &target.repo_id, &target.revision, path)
            .map_err(|e| StepError::Fail(e.to_string()))?;
        let got = client
            .download(url, &dest, *size, |_| {})
            .await
            .map_err(|e| download_error(path, e))?;
        match sha256 {
            Some(want) if &got != want => {
                let _ = tokio::fs::remove_file(&dest).await;
                return Err(StepError::Fail(format!(
                    "{path} does not match its SHA-256 on Hugging Face (got {got})"
                )));
            }
            Some(_) => {}
            None => {
                let oid = upstream
                    .iter()
                    .find(|f| &f.path == path)
                    .and_then(|f| f.git_oid.clone());
                check_git_oid(&dest, *size, oid.as_deref(), path).await?;
                record_blob(state, target, path, &got, *size).await?;
            }
        }
        progress.bytes_done += size;
        progress.files_done += 1;
        if !save_progress(&state.pool, id, progress).await? {
            return Ok(Next::Wait);
        }
    }
    progress.stage = Stage::Create;
    advance(state, id, progress).await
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
        other => StepError::Retry(format!("{path}: {other}")),
    }
}

/// Git's object hash: SHA-1 of `blob <size>\0` and the content.
fn git_oid(path: &Path, size: u64) -> std::io::Result<String> {
    use std::io::Read;
    let mut file = std::fs::File::open(path)?;
    let mut hasher = Sha1::new();
    hasher.update(format!("blob {size}\0").as_bytes());
    let mut buf = vec![0u8; 1 << 20];
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(hasher
        .finalize()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect())
}

async fn check_git_oid(
    dest: &Path,
    size: u64,
    want: Option<&str>,
    path: &str,
) -> Result<(), StepError> {
    let Some(want) = want.filter(|w| is_hex(w, 40)) else {
        return Err(StepError::Fail(format!(
            "{path} has neither a SHA-256 nor a git hash on Hugging Face"
        )));
    };
    let file = dest.to_path_buf();
    let got = tokio::task::spawn_blocking(move || git_oid(&file, size))
        .await
        .map_err(|e| StepError::Retry(e.to_string()))?
        .map_err(|e| StepError::Retry(format!("cannot read {path}: {e}")))?;
    if got != want {
        let _ = tokio::fs::remove_file(dest).await;
        return Err(StepError::Fail(format!(
            "{path} does not match its git hash on Hugging Face"
        )));
    }
    Ok(())
}

/// Stores the SHA-256 Nunatak worked out for a file Hugging Face gave only
/// a git hash for, so verification and re-verification can use it.
async fn record_blob(
    state: &AppState,
    target: &Target,
    path: &str,
    sha256: &str,
    size: u64,
) -> Result<(), StepError> {
    let blob: i64 = sqlx::query_scalar(
        "INSERT INTO blob (sha256, size) VALUES (?1, ?2)
         ON CONFLICT (sha256, size) DO UPDATE SET size = excluded.size RETURNING id",
    )
    .bind(sha256)
    .bind(size as i64)
    .fetch_one(&state.pool)
    .await?;
    sqlx::query(
        "UPDATE snapshot_file SET blob_id = ?1 WHERE path = ?2 AND snapshot_id = (
             SELECT l.snapshot_id FROM listing l JOIN provider p ON p.id = l.provider_id
             WHERE p.name = ?3 AND l.external_id = ?4)",
    )
    .bind(blob)
    .bind(path)
    .bind(PROVIDER)
    .bind(&target.external_id)
    .execute(&state.pool)
    .await?;
    Ok(())
}

async fn create_torrent(
    state: &AppState,
    id: i64,
    target: &Target,
    progress: &mut Progress,
) -> Result<Next, StepError> {
    let volume = progress.volume.clone().unwrap_or_default();
    let vpath = volume_path(state, &volume)?;
    let incoming = incoming_dir(&vpath, id);
    let folder = incoming.join(target.name());
    let (name, metainfo) = match &progress.torrent {
        // Made already; only the move is left.
        Some(name) => (name.clone(), None),
        None => {
            let (name, bytes) = state
                .torrents
                .create_torrent(&folder.to_string_lossy())
                .await
                .map_err(acquire::engine_error)?;
            (name, Some(bytes))
        }
    };
    if let Some(bytes) = metainfo {
        let parsed = crate::catalog::metainfo::parse(&bytes)
            .map_err(|e| StepError::Fail(format!("the engine made a bad torrent: {e}")))?;
        let provider = sqlx::query_scalar::<_, i64>("SELECT id FROM provider WHERE name = ?1")
            .bind(PROVIDER)
            .fetch_one(&state.pool)
            .await?;
        // Store the torrent on the listing, then its bytes.
        let req = HfAddRequest {
            repo_type: target.repo_type,
            repo_id: target.repo_id.clone(),
            revision: None,
        };
        let files: Vec<HfFile> = files(state, target)
            .await?
            .into_iter()
            .map(|(path, size, sha256)| HfFile {
                path,
                size,
                sha256,
                git_oid: None,
            })
            .collect();
        let torrent = TorrentRef {
            infohash_v1: None,
            infohash_v2: Some(name.clone()),
            name: Some(parsed.name.clone()),
            piece_length: Some(parsed.piece_length),
            magnet: None,
            webseeds: vec![],
        };
        let item = listing(
            &req,
            &target.revision,
            &target.external_id,
            &files,
            Some(torrent),
        );
        store::apply_listings(&state.pool, provider, &[item])
            .await
            .map_err(|e| StepError::Retry(e.to_string()))?;
        sqlx::query("UPDATE torrent SET metainfo = ?2 WHERE infohash_v2 = ?1")
            .bind(&name)
            .bind(&bytes)
            .execute(&state.pool)
            .await?;
        progress.torrent = Some(name.clone());
        if !save_progress(&state.pool, id, progress).await? {
            return Ok(Next::Wait);
        }
    }
    // Move the folder into the torrent's place on the same volume.
    let dest = vpath
        .join(crate::storage::OWNED_DIR)
        .join("torrents")
        .join(&name);
    if tokio::fs::metadata(&folder).await.is_ok() {
        tokio::fs::create_dir_all(&dest)
            .await
            .map_err(|e| StepError::Retry(format!("cannot create {}: {e}", dest.display())))?;
        tokio::fs::rename(&folder, dest.join(target.name()))
            .await
            .map_err(|e| StepError::Retry(format!("cannot move the files into place: {e}")))?;
        let _ = tokio::fs::remove_dir_all(&incoming).await;
    }
    progress.stage = Stage::Handoff;
    advance(state, id, progress).await
}

async fn handoff(
    state: &AppState,
    id: i64,
    target: &Target,
    progress: &mut Progress,
) -> Result<Next, StepError> {
    // The acquire job counts the space from here.
    sqlx::query("DELETE FROM reservation WHERE job_id = ?1")
        .bind(id)
        .execute(&state.pool)
        .await?;
    let req = acquire::AcquireRequest {
        provider: PROVIDER.to_owned(),
        external_id: target.external_id.clone(),
        files: Vec::new(),
    };
    match acquire::create(state, &req, Origin::Manual).await {
        Ok(job) => {
            progress.acquire_job = Some(job.id);
            save_progress(&state.pool, id, progress).await?;
            Ok(Next::Done)
        }
        Err(acquire::AcquireError::Held) => Ok(Next::Done),
        Err(acquire::AcquireError::Job(JobError::Busy)) => Ok(Next::Done),
        Err(e) => Err(StepError::Retry(e.to_string())),
    }
}

/// Deletes what a failed or cancelled job downloaded and its reservation.
pub(crate) async fn clean_up(state: &AppState, id: i64) {
    if let Ok((target, progress)) = load(state, id).await {
        if let Some(path) = progress
            .volume
            .as_deref()
            .and_then(|v| volume_path(state, v).ok())
        {
            let _ = tokio::fs::remove_dir_all(incoming_dir(&path, id)).await;
            // Moved into place but not handed off yet.
            if progress.stage == Stage::Handoff
                && let Some(name) = &progress.torrent
            {
                let dir = path
                    .join(crate::storage::OWNED_DIR)
                    .join("torrents")
                    .join(name);
                let held: Option<i64> = sqlx::query_scalar(
                    "SELECT 1 FROM placement p JOIN torrent t ON t.id = p.torrent_id
                     WHERE t.infohash_v2 = ?1",
                )
                .bind(name)
                .fetch_optional(&state.pool)
                .await
                .ok()
                .flatten();
                if held.is_none() {
                    let _ = tokio::fs::remove_dir_all(dir).await;
                }
            }
        }
        tracing::debug!(job = id, repo = %target.repo_id, "cleaned up a Hugging Face add");
    }
    if let Err(e) = sqlx::query("DELETE FROM reservation WHERE job_id = ?1")
        .bind(id)
        .execute(&state.pool)
        .await
    {
        tracing::error!(job = id, "cannot release the reservation: {e}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn git_object_hash_matches_git() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("f");
        std::fs::write(&p, b"hello\n").unwrap();
        // `printf 'hello\n' | git hash-object --stdin`
        assert_eq!(
            git_oid(&p, 6).unwrap(),
            "ce013625030ba8dba906f756967f9e9ca394464a"
        );
    }
}
