//! Adds a torrent or files that no provider lists.
//!
//! Three ways in, all ending in an ordinary acquire job for a listing
//! stored under the `manual` provider:
//!
//! - **A `.torrent` file.** Read at once: its files are listed and the
//!   download starts straight away. No import job is needed.
//! - **A magnet link or info hash.** If a catalog already lists the torrent
//!   that listing is used. Otherwise an import job adds the magnet to the
//!   engine, stopped as soon as its metadata arrives, lists its files,
//!   removes it again and hands over to an acquire job.
//! - **Files already on a volume.** An import job makes a torrent of a
//!   folder (or one file) inside a configured volume, hashes every file,
//!   hardlinks them into the torrent's place under `nunatak/torrents/` and
//!   hands over. The originals stay where they were. A hardlink needs one
//!   filesystem: files on another mount point are refused.

use std::path::{Component, Path, PathBuf};

use serde::{Deserialize, Serialize};
use sqlx::Row;

use super::acquire::{self, AcquireError, Origin};
use super::fallback::incoming_dir;
use super::selection::Selection;
use super::{Job, JobError, Next, StepError, audit, get, save_progress, spawn};
use crate::AppState;
use crate::catalog::metainfo;
use crate::catalog::{CatalogItem, FileEntry, RepoType, TorrentRef, is_hex, store};
use crate::engine::EngineError;
use crate::storage::{OWNED_DIR, Role};

pub const KIND: &str = "import";
/// The provider manual adds are stored under.
pub const PROVIDER: &str = "manual";
/// How long to wait for a magnet's metadata before giving up.
const METADATA_TIMEOUT_SECS: u64 = 6 * 3600;

/// What the admin gave. Exactly one of `magnet`, `torrent` or `path`.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ImportRequest {
    /// A magnet link, or a bare v1 (40 hex) or v2 (64 hex) info hash.
    #[serde(default)]
    pub magnet: Option<String>,
    /// A `.torrent` file, base64.
    #[serde(default)]
    pub torrent: Option<String>,
    /// The volume holding `path`.
    #[serde(default)]
    pub volume: Option<String>,
    /// A folder or file inside `volume`, relative to the volume's root.
    #[serde(default)]
    pub path: Option<String>,
    #[serde(default)]
    pub repo_type: Option<RepoType>,
    /// File patterns to fetch; empty fetches everything. Not for `path`.
    #[serde(default)]
    pub files: Vec<String>,
}

#[derive(Debug, thiserror::Error)]
pub enum ImportError {
    #[error("{0}")]
    Bad(String),
    #[error("this torrent is already being added")]
    Busy,
    #[error(transparent)]
    Acquire(#[from] AcquireError),
    #[error(transparent)]
    Store(#[from] store::StoreError),
    #[error(transparent)]
    Job(#[from] JobError),
}

impl From<sqlx::Error> for ImportError {
    fn from(e: sqlx::Error) -> Self {
        ImportError::Job(e.into())
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "source", rename_all = "snake_case")]
enum Source {
    Magnet {
        uri: String,
        v1: Option<String>,
        v2: Option<String>,
    },
    Local {
        volume: String,
        path: String,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct Target {
    #[serde(flatten)]
    source: Source,
    repo_type: RepoType,
    #[serde(default)]
    files: Vec<String>,
    /// For finding a job already adding the same thing.
    key: String,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Stage {
    #[default]
    Start,
    /// Waiting for a magnet's metadata.
    Metadata,
    /// Making a torrent of local files and hashing them.
    Create,
    Handoff,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Progress {
    pub stage: Stage,
    /// The engine's name for a magnet waiting for metadata.
    pub engine_name: Option<String>,
    /// Volume a magnet waits on, for clean-up.
    pub volume: Option<String>,
    pub started_at: Option<u64>,
    /// The listing made, by its external ID (an info hash).
    pub listing: Option<String>,
    pub files_total: u64,
    pub bytes_total: u64,
    /// The acquire job that took over.
    pub acquire_job: Option<i64>,
}

fn now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// A name usable as the second half of a repository ID.
fn repo_id_for(name: &str) -> String {
    let mut s: String = name
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.') {
                c
            } else {
                '-'
            }
        })
        .take(128)
        .collect();
    if s.is_empty() || s.chars().all(|c| c == '.') {
        s = "torrent".into();
    }
    format!("{PROVIDER}/{s}")
}

/// Reads a magnet link or a bare info hash.
fn parse_magnet(input: &str) -> Option<(String, Option<String>, Option<String>)> {
    let q = input.trim();
    let lower = q.to_ascii_lowercase();
    if is_hex(&lower, 40) {
        return Some((format!("magnet:?xt=urn:btih:{lower}"), Some(lower), None));
    }
    if is_hex(&lower, 64) {
        return Some((
            format!("magnet:?xt=urn:btmh:1220{lower}"),
            None,
            Some(lower),
        ));
    }
    match crate::library::parse_lookup(q)? {
        crate::library::Lookup::Torrent { infohashes } => {
            let v1 = infohashes.iter().find(|h| h.len() == 40).cloned();
            let v2 = infohashes.iter().find(|h| h.len() == 64).cloned();
            Some((q.to_owned(), v1, v2))
        }
        _ => None,
    }
}

/// The catalog listing that already has a torrent with one of these hashes.
async fn known_listing(
    pool: &sqlx::SqlitePool,
    v1: Option<&str>,
    v2: Option<&str>,
) -> Result<Option<(String, String)>, sqlx::Error> {
    let row = sqlx::query(
        "SELECT p.name, l.external_id FROM torrent t
         JOIN listing l ON l.id = t.listing_id JOIN provider p ON p.id = l.provider_id
         WHERE (?1 IS NOT NULL AND t.infohash_v1 = ?1) OR (?2 IS NOT NULL AND t.infohash_v2 = ?2)
         ORDER BY t.superseded_by IS NOT NULL, t.id DESC LIMIT 1",
    )
    .bind(v1)
    .bind(v2)
    .fetch_optional(pool)
    .await?;
    Ok(row.map(|r| (r.get(0), r.get(1))))
}

async fn acquire_listing(
    state: &AppState,
    provider: String,
    external_id: String,
    files: Vec<String>,
) -> Result<Job, ImportError> {
    let req = acquire::AcquireRequest {
        provider,
        external_id,
        files,
    };
    Ok(acquire::create(state, &req, Origin::Manual).await?)
}

/// Checks a request and starts it: an acquire job for a `.torrent` or a
/// torrent a catalog lists, otherwise an import job.
pub async fn create(state: &AppState, req: &ImportRequest) -> Result<Job, ImportError> {
    let given = [
        req.magnet.is_some(),
        req.torrent.is_some(),
        req.path.is_some(),
    ];
    if given.iter().filter(|g| **g).count() != 1 {
        return Err(ImportError::Bad(
            "give exactly one of magnet, torrent or path".into(),
        ));
    }
    Selection::new(req.files.clone()).map_err(ImportError::Bad)?;
    let repo_type = req.repo_type.unwrap_or(RepoType::Model);

    if let Some(data) = &req.torrent {
        use base64::Engine as _;
        let bytes = base64::engine::general_purpose::STANDARD
            .decode(data.trim())
            .map_err(|_| ImportError::Bad("the torrent is not valid base64".into()))?;
        return add_metainfo(state, &bytes, repo_type, req.files.clone()).await;
    }

    let (source, key) = if let Some(m) = &req.magnet {
        let (uri, v1, v2) = parse_magnet(m)
            .ok_or_else(|| ImportError::Bad("give a magnet link or an info hash".into()))?;
        if let Some((provider, external_id)) =
            known_listing(&state.pool, v1.as_deref(), v2.as_deref()).await?
        {
            return acquire_listing(state, provider, external_id, req.files.clone()).await;
        }
        let key = v2.clone().or_else(|| v1.clone()).unwrap_or_default();
        (Source::Magnet { uri, v1, v2 }, key)
    } else {
        if !req.files.is_empty() {
            return Err(ImportError::Bad(
                "files cannot be chosen when adding files from a volume".into(),
            ));
        }
        let volume = req
            .volume
            .clone()
            .ok_or_else(|| ImportError::Bad("give the volume that holds the path".into()))?;
        let path = req.path.clone().unwrap_or_default();
        let full = local_path(state, &volume, &path).map_err(ImportError::Bad)?;
        if std::fs::symlink_metadata(&full).is_err() {
            return Err(ImportError::Bad(format!(
                "{path} does not exist on {volume}"
            )));
        }
        let key = format!("{volume}:{path}");
        (Source::Local { volume, path }, key)
    };

    let busy: Option<i64> = sqlx::query_scalar(
        "SELECT 1 FROM job WHERE kind = ?1 AND state IN ('queued', 'running')
           AND json_extract(target_json, '$.key') = ?2 LIMIT 1",
    )
    .bind(KIND)
    .bind(&key)
    .fetch_optional(&state.pool)
    .await?;
    if busy.is_some() {
        return Err(ImportError::Busy);
    }
    let target = Target {
        source,
        repo_type,
        files: req.files.clone(),
        key,
    };
    let target_json = serde_json::to_value(&target).expect("target serializes");
    let id: i64 =
        sqlx::query_scalar("INSERT INTO job (kind, target_json) VALUES (?1, ?2) RETURNING id")
            .bind(KIND)
            .bind(target_json.to_string())
            .fetch_one(&state.pool)
            .await?;
    audit(
        &state.pool,
        "import.request",
        &format!("job/{id}"),
        target_json,
    )
    .await?;
    spawn(state, id);
    Ok(get(&state.pool, id).await?)
}

/// A path inside a volume, refusing anything that leaves it or reaches
/// into Nunatak's own folder.
fn local_path(state: &AppState, volume: &str, path: &str) -> Result<PathBuf, String> {
    let spec = state
        .volumes
        .iter()
        .find(|v| v.name == volume)
        .ok_or_else(|| format!("no volume named {volume}"))?;
    let rel = Path::new(path.trim_start_matches('/'));
    if rel.as_os_str().is_empty() {
        return Err("give a folder or file inside the volume".into());
    }
    if !rel.components().all(|c| matches!(c, Component::Normal(_))) {
        return Err("the path must stay inside the volume".into());
    }
    if rel.components().next() == Some(Component::Normal(OWNED_DIR.as_ref())) {
        return Err(format!("{OWNED_DIR}/ is Nunatak's own folder"));
    }
    Ok(spec.path.join(rel))
}

/// Lists a `.torrent` file under the manual provider, unless a catalog
/// lists it already, and starts downloading it.
pub async fn add_metainfo(
    state: &AppState,
    bytes: &[u8],
    repo_type: RepoType,
    files: Vec<String>,
) -> Result<Job, ImportError> {
    let parsed = metainfo::parse(bytes)
        .map_err(|e| ImportError::Bad(format!("not a usable .torrent file: {e}")))?;
    let (v1, v2) = metainfo::info_hashes(bytes)
        .map_err(|e| ImportError::Bad(format!("not a usable .torrent file: {e}")))?;
    if let Some((provider, external_id)) =
        known_listing(&state.pool, v1.as_deref(), v2.as_deref()).await?
    {
        store_metainfo(&state.pool, v1.as_deref(), v2.as_deref(), bytes).await?;
        return acquire_listing(state, provider, external_id, files).await;
    }
    let entries: Vec<(String, u64, Option<String>)> = parsed
        .files
        .iter()
        .map(|f| (f.path.clone(), f.size, None))
        .collect();
    let external_id = store_listing(
        state,
        repo_type,
        &parsed.name,
        v1.clone(),
        v2.clone(),
        Some(parsed.piece_length),
        None,
        &entries,
    )
    .await?;
    store_metainfo(&state.pool, v1.as_deref(), v2.as_deref(), bytes).await?;
    audit(
        &state.pool,
        "import.torrent",
        &format!("listing/{external_id}"),
        serde_json::json!({ "name": parsed.name, "files": parsed.files.len() }),
    )
    .await?;
    acquire_listing(state, PROVIDER.into(), external_id, files).await
}

async fn store_metainfo(
    pool: &sqlx::SqlitePool,
    v1: Option<&str>,
    v2: Option<&str>,
    bytes: &[u8],
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "UPDATE torrent SET metainfo = ?3
         WHERE ((?1 IS NOT NULL AND infohash_v1 = ?1) OR (?2 IS NOT NULL AND infohash_v2 = ?2))
           AND (metainfo IS NULL OR length(metainfo) = 0)",
    )
    .bind(v1)
    .bind(v2)
    .bind(bytes)
    .execute(pool)
    .await?;
    Ok(())
}

/// Stores a listing for a torrent under the manual provider. Returns its
/// external ID, the v2 info hash or else the v1.
#[allow(clippy::too_many_arguments)]
async fn store_listing(
    state: &AppState,
    repo_type: RepoType,
    name: &str,
    v1: Option<String>,
    v2: Option<String>,
    piece_length: Option<u64>,
    magnet: Option<String>,
    files: &[(String, u64, Option<String>)],
) -> Result<String, store::StoreError> {
    let external_id = v2.clone().or_else(|| v1.clone()).unwrap_or_default();
    let provider = store::ensure_provider(&state.pool, PROVIDER, PROVIDER).await?;
    let item = CatalogItem {
        external_id: external_id.clone(),
        repo_type,
        repo_id: repo_id_for(name),
        // One snapshot per torrent: nothing else pins a revision.
        revision: Some(external_id.clone()),
        license: None,
        subset: None,
        size_bytes: Some(files.iter().map(|f| f.1).sum()),
        files: files
            .iter()
            .map(|(path, size, sha256)| FileEntry {
                path: path.clone(),
                size: *size,
                sha256: sha256.clone(),
                pieces_root: None,
                format: None,
            })
            .collect(),
        torrent: Some(TorrentRef {
            infohash_v1: v1,
            infohash_v2: v2,
            name: Some(name.to_owned()),
            piece_length,
            magnet,
            webseeds: vec![],
        }),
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
    };
    store::apply_listings(&state.pool, provider, &[item]).await?;
    Ok(external_id)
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

async fn advance(state: &AppState, id: i64, progress: &Progress) -> Result<Next, StepError> {
    if save_progress(&state.pool, id, progress).await? {
        Ok(Next::Continue)
    } else {
        Ok(Next::Wait)
    }
}

pub(crate) async fn step(state: &AppState, id: i64) -> Result<Next, StepError> {
    let (target, mut progress) = load(state, id).await?;
    match progress.stage {
        Stage::Start => {
            progress.started_at = Some(now());
            progress.stage = match target.source {
                Source::Magnet { .. } => Stage::Metadata,
                Source::Local { .. } => Stage::Create,
            };
            advance(state, id, &progress).await
        }
        Stage::Metadata => metadata(state, id, &target, &mut progress).await,
        Stage::Create => create_local(state, id, &target, &mut progress).await,
        Stage::Handoff => handoff(state, id, &target, &mut progress).await,
    }
}

/// A usable download volume to park a magnet on while its metadata arrives.
/// Nothing is written there but the engine's empty folder.
async fn parking_volume(state: &AppState) -> Result<(String, PathBuf), StepError> {
    let probe = state.probe.read().await.clone();
    let Some(probe) = probe else {
        return Err(StepError::Retry("storage has not been checked yet".into()));
    };
    state
        .volumes
        .iter()
        .find(|v| v.roles.contains(&Role::Download) && probe.volume(&v.name).is_some_and(|p| p.ok))
        .map(|v| (v.name.clone(), v.path.clone()))
        .ok_or_else(|| StepError::Fail("no usable download volume".into()))
}

/// Splits engine paths into the torrent's name and paths inside it.
fn split_names(paths: &[(String, u64)]) -> (String, Vec<(String, u64, Option<String>)>) {
    let first = paths
        .first()
        .and_then(|(p, _)| p.split_once('/'))
        .map(|(a, _)| a.to_owned());
    if let Some(top) = first
        && paths
            .iter()
            .all(|(p, _)| p.split_once('/').is_some_and(|(a, _)| a == top))
    {
        let files = paths
            .iter()
            .map(|(p, s)| (p[top.len() + 1..].to_owned(), *s, None))
            .collect();
        return (top, files);
    }
    let name = match paths {
        [(p, _)] => p.clone(),
        _ => "torrent".to_owned(),
    };
    (
        name,
        paths.iter().map(|(p, s)| (p.clone(), *s, None)).collect(),
    )
}

async fn metadata(
    state: &AppState,
    id: i64,
    target: &Target,
    progress: &mut Progress,
) -> Result<Next, StepError> {
    let Source::Magnet { uri, v1, v2 } = &target.source else {
        return Err(StepError::Fail("not a magnet import".into()));
    };
    // A catalog may have listed it meanwhile.
    if let Some((provider, external_id)) =
        known_listing(&state.pool, v1.as_deref(), v2.as_deref()).await?
        && provider != PROVIDER
    {
        drop_parked(state, id, progress).await;
        return start_acquire(state, id, progress, provider, external_id, target).await;
    }
    if state.vpn.borrow().held {
        return Err(StepError::Retry("waiting for the VPN".into()));
    }
    let name = match &progress.engine_name {
        Some(n) => n.clone(),
        None => {
            let (volume, path) = parking_volume(state).await?;
            let save = incoming_dir(&path, id);
            tokio::fs::create_dir_all(&save)
                .await
                .map_err(|e| StepError::Retry(format!("cannot create {}: {e}", save.display())))?;
            let name = state
                .torrents
                .add(nunatak_engine_proto::AddTorrent {
                    source: nunatak_engine_proto::Source::Magnet { uri: uri.clone() },
                    save_path: save.to_string_lossy().into_owned(),
                    file_priorities: Vec::new(),
                    seed_mode: false,
                    paused: false,
                    stop_at_metadata: true,
                })
                .await
                .map_err(acquire::engine_error)?;
            progress.engine_name = Some(name.clone());
            progress.volume = Some(volume);
            if !save_progress(&state.pool, id, progress).await? {
                return Ok(Next::Wait);
            }
            name
        }
    };
    let files = match state.torrents.files(&name).await {
        Ok(f) if !f.is_empty() => f,
        // No metadata yet.
        Ok(_) | Err(EngineError::Refused(_)) => {
            let waited = now().saturating_sub(progress.started_at.unwrap_or_else(now));
            if waited > METADATA_TIMEOUT_SECS {
                return Err(StepError::Fail(
                    "no peer sent the torrent's metadata in 6 hours".into(),
                ));
            }
            return Ok(Next::Wait);
        }
        Err(e) => return Err(acquire::engine_error(e)),
    };
    let paths: Vec<(String, u64)> = files
        .iter()
        .filter(|f| !f.pad)
        .map(|f| (f.path.clone(), f.size))
        .collect();
    let (torrent_name, entries) = split_names(&paths);
    let external_id = store_listing(
        state,
        target.repo_type,
        &torrent_name,
        v1.clone(),
        v2.clone()
            .or_else(|| (name.len() == 64 && is_hex(&name, 64)).then(|| name.clone())),
        None,
        Some(uri.clone()),
        &entries,
    )
    .await
    .map_err(|e| StepError::Retry(e.to_string()))?;
    progress.files_total = entries.len() as u64;
    progress.bytes_total = entries.iter().map(|e| e.1).sum();
    drop_parked(state, id, progress).await;
    start_acquire(state, id, progress, PROVIDER.into(), external_id, target).await
}

/// Removes a magnet parked for its metadata, and its empty folder.
async fn drop_parked(state: &AppState, id: i64, progress: &mut Progress) {
    if let Some(name) = progress.engine_name.take() {
        let _ = state.torrents.remove(&name, true).await;
    }
    if let Some(v) = &progress.volume
        && let Some(spec) = state.volumes.iter().find(|s| &s.name == v)
    {
        let _ = tokio::fs::remove_dir_all(incoming_dir(&spec.path, id)).await;
    }
}

async fn start_acquire(
    state: &AppState,
    id: i64,
    progress: &mut Progress,
    provider: String,
    external_id: String,
    target: &Target,
) -> Result<Next, StepError> {
    let req = acquire::AcquireRequest {
        provider,
        external_id: external_id.clone(),
        files: target.files.clone(),
    };
    progress.listing = Some(external_id);
    progress.stage = Stage::Handoff;
    match acquire::create(state, &req, Origin::Manual).await {
        Ok(job) => {
            progress.acquire_job = Some(job.id);
            save_progress(&state.pool, id, progress).await?;
            Ok(Next::Done)
        }
        Err(AcquireError::Held | AcquireError::Job(JobError::Busy)) => {
            save_progress(&state.pool, id, progress).await?;
            Ok(Next::Done)
        }
        Err(e @ (AcquireError::BadSelection(_) | AcquireError::NoTorrent)) => {
            Err(StepError::Fail(e.to_string()))
        }
        Err(e) => {
            save_progress(&state.pool, id, progress).await?;
            Err(StepError::Retry(e.to_string()))
        }
    }
}

async fn handoff(
    state: &AppState,
    id: i64,
    target: &Target,
    progress: &mut Progress,
) -> Result<Next, StepError> {
    let Some(external_id) = progress.listing.clone() else {
        return Err(StepError::Fail("the listing was not recorded".into()));
    };
    let provider: Option<String> = sqlx::query_scalar(
        "SELECT p.name FROM listing l JOIN provider p ON p.id = l.provider_id
         WHERE l.external_id = ?1 ORDER BY p.name = ?2 DESC LIMIT 1",
    )
    .bind(&external_id)
    .bind(PROVIDER)
    .fetch_optional(&state.pool)
    .await?;
    let provider = provider.unwrap_or_else(|| PROVIDER.into());
    start_acquire(state, id, progress, provider, external_id, target).await
}

/// Every regular file under `root` (or `root` itself), as paths relative
/// to `root`'s parent's view: relative to `root` for a folder, the file's
/// name for a file. Symbolic links are refused.
fn walk(root: &Path) -> std::io::Result<Vec<(PathBuf, String)>> {
    let meta = std::fs::symlink_metadata(root)?;
    if meta.file_type().is_symlink() {
        return Err(std::io::Error::other("symbolic links are not followed"));
    }
    if meta.is_file() {
        let name = root
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        return Ok(vec![(root.to_path_buf(), name)]);
    }
    let mut out = Vec::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        for entry in std::fs::read_dir(&dir)? {
            let entry = entry?;
            let kind = entry.file_type()?;
            let path = entry.path();
            if kind.is_dir() {
                stack.push(path);
            } else if kind.is_file() {
                let rel = path
                    .strip_prefix(root)
                    .map_err(std::io::Error::other)?
                    .to_string_lossy()
                    .replace('\\', "/");
                out.push((path, rel));
            } else {
                return Err(std::io::Error::other(format!(
                    "{} is not a regular file or folder",
                    path.display()
                )));
            }
        }
    }
    out.sort_by(|a, b| a.1.cmp(&b.1));
    Ok(out)
}

async fn create_local(
    state: &AppState,
    id: i64,
    target: &Target,
    progress: &mut Progress,
) -> Result<Next, StepError> {
    let Source::Local { volume, path } = &target.source else {
        return Err(StepError::Fail("not a local import".into()));
    };
    let root = local_path(state, volume, path).map_err(StepError::Fail)?;
    let spec = state
        .volumes
        .iter()
        .find(|v| &v.name == volume)
        .ok_or_else(|| StepError::Fail(format!("volume {volume} is no longer configured")))?
        .clone();
    let name = root
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .ok_or_else(|| StepError::Fail("the path has no name".into()))?;
    let walk_root = root.clone();
    let found = tokio::task::spawn_blocking(move || walk(&walk_root))
        .await
        .map_err(|e| StepError::Retry(e.to_string()))?
        .map_err(|e| StepError::Fail(format!("cannot read {}: {e}", root.display())))?;
    if found.is_empty() {
        return Err(StepError::Fail("there are no files to add".into()));
    }
    let single = root.is_file();

    let (made, bytes) = state
        .torrents
        .create_torrent(&root.to_string_lossy())
        .await
        .map_err(acquire::engine_error)?;
    let parsed = metainfo::parse(&bytes)
        .map_err(|e| StepError::Fail(format!("the engine made a bad torrent: {e}")))?;
    let (v1, v2) = metainfo::info_hashes(&bytes)
        .map_err(|e| StepError::Fail(format!("the engine made a bad torrent: {e}")))?;
    let v2 = v2.or_else(|| (made.len() == 64 && is_hex(&made, 64)).then(|| made.clone()));
    let hash = v2.clone().or_else(|| v1.clone()).unwrap_or(made);

    // Hash every file for the catalog, then link it into place.
    let files = found.clone();
    let hashed = tokio::task::spawn_blocking(move || {
        files
            .iter()
            .map(|(p, rel)| {
                super::hash::sha256_file(p).map(|(size, sha)| (rel.clone(), size, Some(sha)))
            })
            .collect::<std::io::Result<Vec<_>>>()
    })
    .await
    .map_err(|e| StepError::Retry(e.to_string()))?
    .map_err(|e| StepError::Fail(format!("cannot read a file: {e}")))?;

    let dest_root = spec.owned_dir().join("torrents").join(&hash);
    let to_link: Vec<(PathBuf, PathBuf)> = found
        .iter()
        .map(|(p, rel)| {
            let dest = if single {
                dest_root.join(&name)
            } else {
                dest_root.join(&name).join(rel)
            };
            (p.clone(), dest)
        })
        .collect();
    tokio::task::spawn_blocking(move || -> Result<(), String> {
        for (from, to) in &to_link {
            if let Some(parent) = to.parent() {
                std::fs::create_dir_all(parent)
                    .map_err(|e| format!("cannot create {}: {e}", parent.display()))?;
            }
            if std::fs::metadata(to).is_ok() {
                continue;
            }
            std::fs::hard_link(from, to).map_err(|e| {
                format!(
                    "cannot link {} into Nunatak's folder ({e}). The files must be on the \
                     same filesystem as the volume's {OWNED_DIR}/ folder",
                    from.display()
                )
            })?;
        }
        Ok(())
    })
    .await
    .map_err(|e| StepError::Retry(e.to_string()))?
    .map_err(StepError::Fail)?;

    let external_id = store_listing(
        state,
        target.repo_type,
        &parsed.name,
        v1.clone(),
        v2.clone(),
        Some(parsed.piece_length),
        None,
        &hashed,
    )
    .await
    .map_err(|e| StepError::Retry(e.to_string()))?;
    store_metainfo(&state.pool, v1.as_deref(), v2.as_deref(), &bytes).await?;
    progress.files_total = hashed.len() as u64;
    progress.bytes_total = hashed.iter().map(|h| h.1).sum();
    progress.listing = Some(external_id.clone());
    progress.stage = Stage::Handoff;
    if !save_progress(&state.pool, id, progress).await? {
        return Ok(Next::Wait);
    }
    start_acquire(state, id, progress, PROVIDER.into(), external_id, target).await
}

/// Removes a parked magnet, or the links of a local add that was not
/// handed over.
pub(crate) async fn clean_up(state: &AppState, id: i64) {
    let Ok((target, mut progress)) = load(state, id).await else {
        return;
    };
    drop_parked(state, id, &mut progress).await;
    if let Source::Local { volume, .. } = &target.source
        && progress.acquire_job.is_none()
        && let Some(hash) = &progress.listing
        && let Some(spec) = state.volumes.iter().find(|v| &v.name == volume)
    {
        let held: Option<i64> = sqlx::query_scalar(
            "SELECT 1 FROM placement p JOIN torrent t ON t.id = p.torrent_id
             WHERE t.infohash_v2 = ?1 OR t.infohash_v1 = ?1",
        )
        .bind(hash)
        .fetch_optional(&state.pool)
        .await
        .ok()
        .flatten();
        if held.is_none() {
            // Only links: the originals stay.
            let _ = tokio::fs::remove_dir_all(spec.owned_dir().join("torrents").join(hash)).await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_magnets_and_hashes() {
        let v1 = "a".repeat(40);
        let (uri, a, b) = parse_magnet(&v1.to_uppercase()).unwrap();
        assert_eq!(uri, format!("magnet:?xt=urn:btih:{v1}"));
        assert_eq!(a.as_deref(), Some(v1.as_str()));
        assert!(b.is_none());
        let v2 = "b".repeat(64);
        let (_, a, b) = parse_magnet(&v2).unwrap();
        assert!(a.is_none());
        assert_eq!(b.as_deref(), Some(v2.as_str()));
        let m = format!("magnet:?xt=urn:btih:{v1}&dn=x&tr=udp://t:1");
        let (uri, a, _) = parse_magnet(&m).unwrap();
        assert_eq!(uri, m);
        assert_eq!(a.as_deref(), Some(v1.as_str()));
        assert!(parse_magnet("org/model").is_none());
    }

    #[test]
    fn names_become_repository_ids() {
        assert_eq!(repo_id_for("My Model v2"), "manual/My-Model-v2");
        assert_eq!(repo_id_for(".."), "manual/torrent");
        assert!(crate::catalog::valid_repo_id(&repo_id_for("a/b c")));
    }

    #[test]
    fn engine_paths_are_split_into_a_name() {
        let (name, files) = split_names(&[("m/a".into(), 1), ("m/b/c".into(), 2)]);
        assert_eq!(name, "m");
        assert_eq!(files[1].0, "b/c");
        let (name, files) = split_names(&[("one.bin".into(), 1)]);
        assert_eq!(name, "one.bin");
        assert_eq!(files[0].0, "one.bin");
    }
}
