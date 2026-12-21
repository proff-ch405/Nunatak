//! Acquire, verify and seed one torrent from the catalog.
//!
//! Steps, each saved before the next starts:
//!
//! 1. **reserve**: pick a download volume with room under its budget and
//!    reserve the torrent's full size there.
//! 2. **add**: hand the torrent to the engine, saving into
//!    `<volume>/nunatak/torrents/<info hash>/`.
//! 3. **download**: wait until the engine has every wanted piece.
//! 4. **verify**: hash every file and compare it with the SHA-256 the
//!    provider published. A file that does not match fails the job.
//! 5. **seed**: release the reservation, count the data as used, and leave
//!    the torrent seeding.
//!
//! A failed or cancelled job removes the torrent and its files, so a retry
//! starts clean.
//!
//! A request may name files to fetch (see [`super::selection`]); the rest
//! of the torrent is never written. A torrent larger than every download
//! volume is fetched a few files at a time and each file moved to the
//! archive as it completes (see [`super::rolling`]).

use std::path::{Path, PathBuf};

use nunatak_engine_proto::{AddTorrent, Source, TorrentState};
use serde::{Deserialize, Serialize};
use sqlx::{Row, SqlitePool};

use super::{Job, JobError, Next, StepError, audit, get, save_progress, spawn};
use crate::AppState;
use crate::engine::EngineError;
use crate::storage::Role;
use crate::storage::ledger::{self, LedgerError};

pub const KIND: &str = "acquire";

/// The catalog listing to fetch, as the catalog API names it.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AcquireRequest {
    pub provider: String,
    pub external_id: String,
    /// File patterns to fetch; empty fetches the whole torrent.
    #[serde(default)]
    pub files: Vec<String>,
}

#[derive(Debug, thiserror::Error)]
pub enum AcquireError {
    #[error("no listing {external_id:?} from provider {provider:?}")]
    NotFound {
        provider: String,
        external_id: String,
    },
    #[error("the provider cannot serve this listing yet")]
    NotReady,
    #[error("this listing has no torrent")]
    NoTorrent,
    #[error("cannot fetch this listing's details from the provider: {0}")]
    Details(String),
    #[error("this torrent is already downloaded or seeding")]
    Held,
    #[error("{0}")]
    BadSelection(String),
    /// Pirate Face withholds the magnet until the licence's terms are
    /// accepted, which only the admin can do.
    #[error("Pirate Face releases this model only after its licence terms are accepted")]
    NeedsTerms { repo: String },
    #[error(transparent)]
    Job(#[from] JobError),
}

impl From<sqlx::Error> for AcquireError {
    fn from(e: sqlx::Error) -> Self {
        AcquireError::Job(e.into())
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Stage {
    #[default]
    Reserve,
    Add,
    Download,
    /// Fetching the files over HTTPS after the torrent stalled.
    Http,
    /// Fetching a few files at a time and moving each to the archive.
    Rolling,
    Verify,
    Seed,
}

/// Saved in `job.progress_json` after every step.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Progress {
    pub stage: Stage,
    pub volume: Option<String>,
    pub engine_name: Option<String>,
    pub bytes_total: u64,
    pub bytes_done: u64,
    pub download_rate: u64,
    pub peers: u32,
    pub files_total: u64,
    pub files_verified: u64,
    /// Files with no published SHA-256. The engine still checked their
    /// pieces, but they could not be compared with the provider's hash.
    pub files_unverified: u64,
    /// Seconds since 1970 when `bytes_done` last grew, for stall detection.
    pub progress_at: Option<u64>,
    /// The torrent stalled and the files were fetched over HTTPS.
    pub http: bool,
    pub http_bytes: u64,
    /// Every file fetched over HTTPS matched its SHA-256, so the engine
    /// can skip its own check when the torrent is added back.
    pub seed_mode: bool,
    /// Files hardlinked from copies already held, and their bytes.
    pub linked_files: u64,
    pub linked_bytes: u64,
    /// File priorities were sent to the engine for a selection or a
    /// rolling migration.
    pub priorities_set: bool,
    /// Fetched a few files at a time, each moved to `archive_volume` as it
    /// completes, because the torrent is larger than any download volume.
    pub rolling: bool,
    pub archive_volume: Option<String>,
    /// Files moved to the archive so far, in a rolling migration.
    pub files_moved: u64,
}

/// Who asked for a download.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Origin {
    /// The admin, by hand. The snapshot is marked `manual`, so clean-up
    /// keeps it.
    Manual,
    /// The planner, for its score. Clean-up may remove it later.
    Planner,
}

/// Queues a download of a catalog listing's torrent.
pub async fn create(
    state: &AppState,
    req: &AcquireRequest,
    origin: Origin,
) -> Result<Job, AcquireError> {
    let selection =
        super::selection::Selection::new(req.files.clone()).map_err(AcquireError::BadSelection)?;
    let row = sqlx::query(
        "SELECT l.ready, l.snapshot_id, t.id
         FROM listing l
         JOIN provider p ON p.id = l.provider_id
         LEFT JOIN torrent t ON t.listing_id = l.id AND t.superseded_by IS NULL
         WHERE p.name = ?1 AND l.external_id = ?2
         ORDER BY t.id DESC LIMIT 1",
    )
    .bind(&req.provider)
    .bind(&req.external_id)
    .fetch_optional(&state.pool)
    .await?
    .ok_or_else(|| AcquireError::NotFound {
        provider: req.provider.clone(),
        external_id: req.external_id.clone(),
    })?;
    let ready: bool = row.get(0);
    let snapshot_id: Option<i64> = row.get(1);
    let torrent_id: Option<i64> = row.get(2);
    let torrent_id = torrent_id.ok_or(AcquireError::NoTorrent)?;
    if !ready {
        // A listing from Pirate Face's index has no file details yet; fetch
        // them for this one listing now.
        let completed = match &state.pirateface {
            Some(client) if req.provider == crate::providers::pirateface::KIND => {
                crate::providers::pirateface_index::complete_listing(
                    &state.pool,
                    client,
                    &req.external_id,
                )
                .await
                .map_err(|e| match e {
                    crate::providers::pirateface::ItemError::NeedsTerms => {
                        AcquireError::NeedsTerms {
                            repo: req.external_id.clone(),
                        }
                    }
                    e => AcquireError::Details(e.to_string()),
                })?
            }
            _ => false,
        };
        if !completed {
            return Err(AcquireError::NotReady);
        }
    }
    let held: Option<i64> = sqlx::query_scalar("SELECT 1 FROM placement WHERE torrent_id = ?1")
        .bind(torrent_id)
        .fetch_optional(&state.pool)
        .await?;
    if held.is_some() {
        return Err(AcquireError::Held);
    }

    let mut target = serde_json::json!({
        "provider": req.provider,
        "external_id": req.external_id,
        "origin": origin,
    });
    if !selection.is_all() {
        target["files"] = serde_json::json!(selection);
    }
    let mut tx = crate::db::begin_write(&state.pool).await?;
    let inserted = sqlx::query(
        "INSERT INTO job (kind, torrent_id, target_json) VALUES (?1, ?2, ?3) RETURNING id",
    )
    .bind(KIND)
    .bind(torrent_id)
    .bind(target.to_string())
    .fetch_one(&mut *tx)
    .await;
    let id: i64 = match inserted {
        Ok(row) => row.get(0),
        Err(sqlx::Error::Database(e)) if e.is_unique_violation() => {
            return Err(JobError::Busy.into());
        }
        Err(e) => return Err(e.into()),
    };
    if let Some(snapshot_id) = snapshot_id
        && origin == Origin::Manual
    {
        // The admin asked for it by hand, so clean-up must keep it.
        sqlx::query(
            "INSERT INTO intent (snapshot_id, kind) VALUES (?1, 'manual')
             ON CONFLICT (snapshot_id, kind) DO NOTHING",
        )
        .bind(snapshot_id)
        .execute(&mut *tx)
        .await?;
    }
    tx.commit().await?;
    audit(&state.pool, "acquire.request", &format!("job/{id}"), target).await?;
    spawn(state, id);
    Ok(get(&state.pool, id).await?)
}

/// What a job needs to know about its torrent.
#[derive(Default)]
pub(crate) struct Target {
    pub torrent_id: i64,
    pub size: Option<u64>,
    pub infohash_v1: Option<String>,
    pub infohash_v2: Option<String>,
    pub magnet: Option<String>,
    pub snapshot_id: Option<i64>,
    pub label: String,
    pub repo_type: Option<String>,
    pub repo_id: Option<String>,
    pub revision: Option<String>,
    /// Set when the listing covers only part of the snapshot.
    pub subset: Option<String>,
    pub torrent_name: Option<String>,
    /// The files asked for; all when empty.
    pub selection: super::selection::Selection,
}

impl Target {
    /// The engine names torrents by v2 hash when there is one.
    pub(crate) fn hash(&self) -> &str {
        self.infohash_v2
            .as_deref()
            .or(self.infohash_v1.as_deref())
            .expect("a torrent has at least one info hash")
    }

    fn magnet(&self) -> String {
        if let Some(m) = &self.magnet {
            return m.clone();
        }
        let mut uri = String::from("magnet:?");
        let mut parts = Vec::new();
        if let Some(v1) = &self.infohash_v1 {
            parts.push(format!("xt=urn:btih:{v1}"));
        }
        if let Some(v2) = &self.infohash_v2 {
            parts.push(format!("xt=urn:btmh:1220{v2}"));
        }
        uri.push_str(&parts.join("&"));
        uri
    }
}

async fn load_target(pool: &SqlitePool, job_id: i64) -> Result<Target, StepError> {
    let row = sqlx::query(
        "SELECT t.id, l.size_bytes,
                (SELECT sum(f.size) FROM snapshot_file f WHERE f.snapshot_id = l.snapshot_id),
                t.infohash_v1, t.infohash_v2, t.magnet, l.snapshot_id,
                coalesce(s.repo_id, t.name, t.infohash_v2, t.infohash_v1),
                s.repo_type, s.repo_id, s.revision, l.subset, t.name,
                json_extract(j.target_json, '$.files')
         FROM job j
         JOIN torrent t ON t.id = j.torrent_id
         LEFT JOIN listing l ON l.id = t.listing_id
         LEFT JOIN snapshot s ON s.id = l.snapshot_id
         WHERE j.id = ?1",
    )
    .bind(job_id)
    .fetch_optional(pool)
    .await?
    .ok_or_else(|| StepError::Fail("the job's torrent is no longer in the catalog".into()))?;
    let listed: Option<i64> = row.get(1);
    let summed: Option<i64> = row.get(2);
    Ok(Target {
        torrent_id: row.get(0),
        size: listed
            .or(summed)
            .and_then(|n| u64::try_from(n).ok())
            .filter(|&n| n > 0),
        infohash_v1: row.get(3),
        infohash_v2: row.get(4),
        magnet: row.get(5),
        snapshot_id: row.get(6),
        label: row.get(7),
        repo_type: row.get(8),
        repo_id: row.get(9),
        revision: row.get(10),
        subset: row.get(11),
        torrent_name: row.get(12),
        selection: super::selection::Selection::from_json(
            row.get::<Option<String>, _>(13).as_deref(),
        ),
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

pub(crate) fn engine_error(e: EngineError) -> StepError {
    match e {
        EngineError::Refused(m) => StepError::Fail(format!("the torrent engine refused: {m}")),
        other => StepError::Retry(other.to_string()),
    }
}

/// Runs the job's current step.
pub(crate) async fn step(state: &AppState, id: i64) -> Result<Next, StepError> {
    let target = load_target(&state.pool, id).await?;
    let mut progress = load_progress(&state.pool, id).await?;
    match progress.stage {
        Stage::Reserve => reserve(state, id, &target, &mut progress).await,
        Stage::Add => add(state, id, &target, &mut progress).await,
        Stage::Download => download(state, id, &target, &mut progress).await,
        Stage::Http => super::fallback::fetch(state, id, &target, &mut progress).await,
        Stage::Rolling => super::rolling::step(state, id, &target, &mut progress).await,
        Stage::Verify => verify(state, id, &target, &mut progress).await,
        Stage::Seed => Ok(Next::Done),
    }
}

/// Saves progress and moves on, or stops if the job was cancelled.
pub(crate) async fn advance(
    state: &AppState,
    id: i64,
    progress: &Progress,
) -> Result<Next, StepError> {
    if save_progress(&state.pool, id, progress).await? {
        Ok(Next::Continue)
    } else {
        Ok(Next::Wait)
    }
}

async fn reserve(
    state: &AppState,
    id: i64,
    target: &Target,
    progress: &mut Progress,
) -> Result<Next, StepError> {
    let listed = target.size.ok_or_else(|| {
        StepError::Fail("the catalog does not give this torrent's size yet".into())
    })?;
    let size = selected_size(&state.pool, target, listed).await?;

    // A restart between reserving and saving progress leaves a reservation.
    let existing = sqlx::query(
        "SELECT v.name FROM reservation r JOIN volume v ON v.id = r.volume_id
         WHERE r.job_id = ?1 LIMIT 1",
    )
    .bind(id)
    .fetch_optional(&state.pool)
    .await?;
    let volume = match existing {
        Some(row) if progress.rolling => progress
            .volume
            .clone()
            .unwrap_or_else(|| row.get::<String, _>(0)),
        Some(row) => row.get::<String, _>(0),
        // The files are on disk already and counted as used space there.
        None => match volume_with_files(state, target.hash()) {
            Some(v) => v,
            None => match super::rolling::plan(state, id, size, &target.label).await? {
                Some(plan) => {
                    progress.rolling = true;
                    progress.archive_volume = Some(plan.archive);
                    progress.volume = Some(plan.download.clone());
                    plan.download
                }
                None => pick_and_reserve(state, id, size, &target.label).await?,
            },
        },
    };
    let spec = state
        .volumes
        .iter()
        .find(|v| v.name == volume)
        .ok_or_else(|| StepError::Fail(format!("volume {volume} is no longer configured")))?;
    let save_path = spec.owned_dir().join("torrents").join(target.hash());
    tokio::fs::create_dir_all(&save_path)
        .await
        .map_err(|e| StepError::Retry(format!("cannot create {}: {e}", save_path.display())))?;
    sqlx::query(
        "INSERT INTO placement (torrent_id, volume_id, save_path, engine_state)
         SELECT ?1, id, ?2, 'adding' FROM volume WHERE name = ?3
         ON CONFLICT (torrent_id) DO UPDATE SET
             volume_id = excluded.volume_id, save_path = excluded.save_path,
             engine_state = 'adding'",
    )
    .bind(target.torrent_id)
    .bind(save_path.to_string_lossy().as_ref())
    .bind(&volume)
    .execute(&state.pool)
    .await?;
    tracing::info!(job = id, torrent = %target.label, volume = %volume, size, "space reserved");
    progress.volume = Some(volume);
    progress.bytes_total = size;
    if !progress.rolling {
        super::crossseed::link_local(state, id, target, progress).await?;
    }
    progress.stage = Stage::Add;
    advance(state, id, progress).await
}

/// Reserves `size` on the download volume with the most room.
pub(crate) async fn pick_and_reserve(
    state: &AppState,
    id: i64,
    size: u64,
    label: &str,
) -> Result<String, StepError> {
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
    let mut candidates: Vec<_> = usable
        .iter()
        .filter(|s| s.roles.contains(&Role::Download))
        .cloned()
        .collect();
    if candidates.is_empty() {
        return Err(StepError::Fail("no usable download volume".into()));
    }
    // Volumes filling faster than the archive drains them take nothing new.
    let pressured = state.pressure.borrow().volumes.clone();
    let open: Vec<_> = candidates
        .iter()
        .filter(|c| !pressured.contains(&c.name))
        .cloned()
        .collect();
    if open.is_empty() && candidates.iter().any(|c| c.budget_bytes >= size) {
        return Err(StepError::Retry(
            "waiting for migrations to free space on the download volume".into(),
        ));
    }
    if !open.is_empty() {
        candidates = open;
    }
    // A torrent larger than every download volume's whole budget can never
    // be staged. With rolling migration turned off, it downloads straight
    // onto an archive volume instead.
    if candidates.iter().all(|c| c.budget_bytes < size) {
        let archives: Vec<_> = usable
            .iter()
            .filter(|s| s.roles.contains(&Role::Archive) && !s.roles.contains(&Role::Download))
            .cloned()
            .collect();
        if !archives.is_empty() {
            tracing::info!(
                job = id,
                size,
                "larger than every download volume; downloading straight to an archive volume"
            );
            candidates = archives;
        }
    }
    candidates.sort_by_key(|c| std::cmp::Reverse(c.available_bytes));
    let most = candidates[0].available_bytes;
    let reason = format!("download {label}");
    for c in &candidates {
        let req = ledger::Request {
            volume: &c.name,
            bytes: size,
            reason: &reason,
            job_id: Some(id),
            ttl: None,
            disk_available: probe.volume(&c.name).and_then(|p| p.available_bytes),
        };
        match ledger::reserve(&state.pool, &req).await {
            Ok(_) => return Ok(c.name.clone()),
            Err(LedgerError::OverBudget { .. } | LedgerError::DiskFull { .. }) => continue,
            Err(e) => return Err(StepError::Retry(e.to_string())),
        }
    }
    Err(StepError::Fail(format!(
        "no volume has room: {size} bytes needed, {most} bytes free at most"
    )))
}

/// The stored `.torrent` when there is one, so the engine needs no peer
/// for metadata (a torrent Nunatak made itself has none), else a magnet.
async fn source(pool: &SqlitePool, target: &Target) -> Result<Source, StepError> {
    let metainfo: Option<Vec<u8>> =
        sqlx::query_scalar("SELECT metainfo FROM torrent WHERE id = ?1")
            .bind(target.torrent_id)
            .fetch_optional(pool)
            .await?
            .flatten();
    Ok(match metainfo {
        Some(bytes) if !bytes.is_empty() => Source::metainfo(&bytes),
        _ => Source::Magnet {
            uri: target.magnet(),
        },
    })
}

/// A volume that already holds files in this torrent's folder, such as
/// after a Hugging Face add made the torrent from them.
fn volume_with_files(state: &AppState, hash: &str) -> Option<String> {
    state.volumes.iter().find_map(|v| {
        let dir = v.owned_dir().join("torrents").join(hash);
        let mut entries = std::fs::read_dir(dir).ok()?;
        entries.next().is_some().then(|| v.name.clone())
    })
}

pub(crate) async fn placement(
    pool: &SqlitePool,
    torrent_id: i64,
) -> Result<(i64, PathBuf, PathBuf), StepError> {
    let row = sqlx::query(
        "SELECT v.id, v.path, p.save_path FROM placement p JOIN volume v ON v.id = p.volume_id
         WHERE p.torrent_id = ?1",
    )
    .bind(torrent_id)
    .fetch_optional(pool)
    .await?
    .ok_or_else(|| StepError::Fail("the torrent's placement is missing".into()))?;
    Ok((
        row.get(0),
        PathBuf::from(row.get::<String, _>(1)),
        PathBuf::from(row.get::<String, _>(2)),
    ))
}

async fn add(
    state: &AppState,
    id: i64,
    target: &Target,
    progress: &mut Progress,
) -> Result<Next, StepError> {
    let (_, _, save_path) = placement(&state.pool, target.torrent_id).await?;
    let source = source(&state.pool, target).await?;
    let choosing = !target.selection.is_all() || progress.rolling;
    // With a .torrent the file list is known at once: hold the torrent
    // until its priorities are set, so nothing unwanted is written. A
    // magnet has to run to fetch its metadata first.
    let paused = choosing && matches!(source, Source::Metainfo { .. });
    let name = state
        .torrents
        .add(AddTorrent {
            source,
            save_path: save_path.to_string_lossy().into_owned(),
            file_priorities: Vec::new(),
            seed_mode: progress.seed_mode && !choosing,
            paused,
            stop_at_metadata: choosing,
        })
        .await
        .map_err(engine_error)?;
    sqlx::query(
        "UPDATE placement SET engine_name = ?2, engine_state = 'downloading' WHERE torrent_id = ?1",
    )
    .bind(target.torrent_id)
    .bind(&name)
    .execute(&state.pool)
    .await?;
    tracing::info!(job = id, torrent = %target.label, engine_name = %name, "torrent added");
    progress.engine_name = Some(name);
    progress.priorities_set = false;
    progress.stage = Stage::Download;
    advance(state, id, progress).await
}

/// The bytes a request will write: the listed size, or for a selection the
/// selected files' sizes from the catalog, when known.
async fn selected_size(pool: &SqlitePool, target: &Target, listed: u64) -> Result<u64, StepError> {
    if target.selection.is_all() {
        return Ok(listed);
    }
    let Some(snapshot) = target.snapshot_id else {
        return Ok(listed);
    };
    let rows = sqlx::query("SELECT path, size FROM snapshot_file WHERE snapshot_id = ?1")
        .bind(snapshot)
        .fetch_all(pool)
        .await?;
    let sum: u64 = rows
        .iter()
        .filter(|r| target.selection.matches(r.get::<&str, _>(0)))
        .map(|r| u64::try_from(r.get::<i64, _>(1)).unwrap_or(0))
        .sum();
    if rows.is_empty() {
        return Ok(listed);
    }
    if sum == 0 {
        return Err(StepError::Fail("the selection matches no file".into()));
    }
    Ok(sum.min(listed))
}

/// Sends file priorities for a selection or a rolling migration once the
/// engine knows the file list, and lets the torrent run. Returns false
/// while the metadata has not arrived.
async fn set_priorities(
    state: &AppState,
    target: &Target,
    progress: &mut Progress,
    name: &str,
) -> Result<bool, StepError> {
    let files = match state.torrents.files(name).await {
        Ok(f) => f,
        Err(EngineError::Refused(_)) => return Ok(false),
        Err(e) => return Err(engine_error(e)),
    };
    let priorities: Vec<u8> = files
        .iter()
        .map(|f| {
            let wanted = !f.pad && target.selection.matches_engine_path(&f.path);
            // A rolling migration starts every file at 0 and opens a few
            // at a time.
            u8::from(wanted && !progress.rolling) * 4
        })
        .collect();
    if !files
        .iter()
        .any(|f| !f.pad && target.selection.matches_engine_path(&f.path))
    {
        return Err(StepError::Fail(
            "the selection matches no file in the torrent".into(),
        ));
    }
    state
        .torrents
        .request(nunatak_engine_proto::Command::SetFilePriorities {
            torrent: name.to_owned(),
            priorities,
        })
        .await
        .map_err(engine_error)?;
    state
        .torrents
        .request(nunatak_engine_proto::Command::Resume {
            torrent: name.to_owned(),
        })
        .await
        .map_err(engine_error)?;
    // Record which files are wanted, for serving, moving and counting.
    let selected = serde_json::to_string(&target.selection).unwrap_or_else(|_| "[]".into());
    sqlx::query("UPDATE placement SET selected_files_json = ?2 WHERE torrent_id = ?1")
        .bind(target.torrent_id)
        .bind((!target.selection.is_all()).then_some(selected))
        .execute(&state.pool)
        .await?;
    progress.priorities_set = true;
    Ok(true)
}

async fn download(
    state: &AppState,
    id: i64,
    target: &Target,
    progress: &mut Progress,
) -> Result<Next, StepError> {
    let Some(name) = progress.engine_name.clone() else {
        progress.stage = Stage::Add;
        return advance(state, id, progress).await;
    };
    let choosing = !target.selection.is_all() || progress.rolling;
    if choosing && !progress.priorities_set {
        if !set_priorities(state, target, progress, &name).await? {
            return Ok(Next::Wait);
        }
        if progress.rolling {
            progress.stage = Stage::Rolling;
        }
        return advance(state, id, progress).await;
    }
    let torrents = state.torrents.status().await.map_err(engine_error)?;
    let Some(status) = torrents.into_iter().find(|t| t.torrent == name) else {
        // The engine lost it, for example after losing its resume data.
        // Adding it again resumes from the files already on disk.
        progress.stage = Stage::Add;
        return advance(state, id, progress).await;
    };
    if let Some(error) = status.error {
        return Err(StepError::Fail(format!(
            "the engine stopped the torrent: {error}"
        )));
    }
    if status.has_metadata && status.total_wanted > progress.bytes_total {
        return Err(StepError::Fail(format!(
            "the torrent holds {} bytes, more than the {} the catalog listed",
            status.total_wanted, progress.bytes_total
        )));
    }
    let now = unix_now();
    // A VPN hold pauses the torrent on purpose: the stall timer restarts
    // when it lifts, so a hold never sends a download to HTTPS.
    let held = state.vpn.borrow().held;
    if held || status.total_wanted_done > progress.bytes_done || progress.progress_at.is_none() {
        progress.progress_at = Some(now);
    }
    progress.bytes_done = status.total_wanted_done;
    progress.download_rate = status.download_rate;
    progress.peers = status.peers;
    let complete = status.has_metadata
        && status.total_wanted_done == status.total_wanted
        && matches!(status.state, TorrentState::Finished | TorrentState::Seeding);
    if complete {
        progress.stage = Stage::Verify;
        progress.download_rate = 0;
        return advance(state, id, progress).await;
    }
    if let Some(fallback) = &state.http_fallback
        && !progress.http
        && !progress.rolling
        && now.saturating_sub(progress.progress_at.unwrap_or(now)) >= fallback.stall.as_secs()
    {
        tracing::info!(
            job = id,
            bytes_done = progress.bytes_done,
            peers = progress.peers,
            "torrent stalled; fetching the files over HTTPS"
        );
        progress.stage = Stage::Http;
        return advance(state, id, progress).await;
    }
    if !save_progress(&state.pool, id, progress).await? {
        return Ok(Next::Wait);
    }
    Ok(Next::Wait)
}

pub(crate) fn unix_now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// The catalog's record of a file: its repository path and expected hash.
pub(crate) struct Expected {
    pub path: String,
    pub size: u64,
    pub blob_id: Option<i64>,
    pub sha256: Option<String>,
}

/// Finds the snapshot file that an engine path holds. Multi-file torrents
/// put files under a folder named after the torrent, so the path is tried
/// with and without its first part.
pub(crate) async fn expected_file(
    pool: &SqlitePool,
    snapshot_id: Option<i64>,
    engine_path: &str,
) -> Result<Option<Expected>, sqlx::Error> {
    let Some(snapshot_id) = snapshot_id else {
        return Ok(None);
    };
    let mut candidates = vec![engine_path];
    if let Some((_, rest)) = engine_path.split_once('/') {
        candidates.push(rest);
    }
    for path in candidates {
        let row = sqlx::query(
            "SELECT f.path, f.size, b.id, b.sha256 FROM snapshot_file f
             LEFT JOIN blob b ON b.id = f.blob_id
             WHERE f.snapshot_id = ?1 AND f.path = ?2",
        )
        .bind(snapshot_id)
        .bind(path)
        .fetch_optional(pool)
        .await?;
        if let Some(row) = row {
            return Ok(Some(Expected {
                path: row.get(0),
                size: u64::try_from(row.get::<i64, _>(1)).unwrap_or(0),
                blob_id: row.get(2),
                sha256: row.get(3),
            }));
        }
    }
    Ok(None)
}

pub(crate) fn relative(volume_path: &Path, path: &Path) -> String {
    path.strip_prefix(volume_path)
        .unwrap_or(path)
        .to_string_lossy()
        .into_owned()
}

#[cfg(unix)]
pub(crate) fn inode(path: &Path) -> (Option<i64>, Option<i64>) {
    use std::os::unix::fs::MetadataExt;
    match std::fs::metadata(path) {
        Ok(m) => (i64::try_from(m.dev()).ok(), i64::try_from(m.ino()).ok()),
        Err(_) => (None, None),
    }
}

#[cfg(not(unix))]
pub(crate) fn inode(_path: &Path) -> (Option<i64>, Option<i64>) {
    (None, None)
}

async fn verify(
    state: &AppState,
    id: i64,
    target: &Target,
    progress: &mut Progress,
) -> Result<Next, StepError> {
    let name = progress
        .engine_name
        .clone()
        .ok_or_else(|| StepError::Fail("the torrent's engine name is missing".into()))?;
    let (volume_id, volume_path, save_path) = placement(&state.pool, target.torrent_id).await?;
    let files = state.torrents.files(&name).await.map_err(engine_error)?;
    let files: Vec<_> = files.into_iter().filter(|f| !f.pad).collect();
    progress.files_total = files
        .iter()
        .filter(|f| target.selection.matches_engine_path(&f.path))
        .count() as u64;
    progress.files_verified = 0;
    progress.files_unverified = 0;
    let mut total = 0u64;

    for file in &files {
        let wanted = target.selection.matches_engine_path(&file.path);
        if wanted {
            total += file.size;
        }
        let on_disk = save_path.join(&file.path);
        let rel_path = relative(&volume_path, &on_disk);
        let expected = expected_file(&state.pool, target.snapshot_id, &file.path).await?;
        record_file(
            &state.pool,
            target.torrent_id,
            file,
            expected.as_ref(),
            wanted,
        )
        .await?;
        if !wanted {
            continue;
        }

        let Some(Expected {
            path,
            size,
            blob_id: Some(blob_id),
            sha256: Some(sha256),
        }) = expected
        else {
            progress.files_unverified += 1;
            continue;
        };
        // Verified before a restart: no need to read it again.
        let done: Option<i64> = sqlx::query_scalar(
            "SELECT 1 FROM replica WHERE volume_id = ?1 AND rel_path = ?2
             AND blob_id = ?3 AND state = 'verified'",
        )
        .bind(volume_id)
        .bind(&rel_path)
        .bind(blob_id)
        .fetch_optional(&state.pool)
        .await?;
        if done.is_none() {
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
            let (got_size, got_sha) = hashed
                .map_err(|e| StepError::Fail(format!("cannot read {}: {e}", on_disk.display())))?;
            let good = got_size == size && got_sha == sha256;
            let (dev, ino) = inode(&on_disk);
            sqlx::query(
                "INSERT INTO replica (blob_id, volume_id, rel_path, state, dev, ino, verified_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6,
                         CASE WHEN ?4 = 'verified'
                              THEN strftime('%Y-%m-%dT%H:%M:%fZ', 'now') END)
                 ON CONFLICT (volume_id, rel_path) DO UPDATE SET
                     blob_id = excluded.blob_id, state = excluded.state, dev = excluded.dev,
                     ino = excluded.ino, verified_at = excluded.verified_at",
            )
            .bind(blob_id)
            .bind(volume_id)
            .bind(&rel_path)
            .bind(if good { "verified" } else { "corrupt" })
            .bind(dev)
            .bind(ino)
            .execute(&state.pool)
            .await?;
            if !good {
                return Err(StepError::Fail(format!(
                    "{path} does not match the provider's SHA-256 ({got_size} bytes, sha256 {got_sha})"
                )));
            }
        }
        progress.files_verified += 1;
        if !save_progress(&state.pool, id, progress).await? {
            return Ok(Next::Wait);
        }
    }

    sqlx::query("DELETE FROM reservation WHERE job_id = ?1")
        .bind(id)
        .execute(&state.pool)
        .await?;
    ledger::add_usage(&state.pool, volume_id, total)
        .await
        .map_err(|e| StepError::Retry(e.to_string()))?;
    sqlx::query("UPDATE placement SET engine_state = 'seeding' WHERE torrent_id = ?1")
        .bind(target.torrent_id)
        .execute(&state.pool)
        .await?;
    audit(
        &state.pool,
        "acquire.verified",
        &format!("torrent/{}", target.torrent_id),
        serde_json::json!({
            "job": id,
            "files_verified": progress.files_verified,
            "files_unverified": progress.files_unverified,
            "bytes": total,
        }),
    )
    .await?;
    tracing::info!(
        job = id,
        torrent = %target.label,
        verified = progress.files_verified,
        unverified = progress.files_unverified,
        "torrent verified; seeding"
    );
    progress.stage = Stage::Seed;
    if !save_progress(&state.pool, id, progress).await? {
        return Ok(Next::Wait);
    }
    match super::migrate::queue(state, target.torrent_id).await {
        Ok(Some(job)) => tracing::info!(job = id, migrate_job = job, "queued the move to archive"),
        Ok(None) => {}
        Err(e) => tracing::error!(job = id, "cannot queue the move to archive: {e}"),
    }
    Ok(Next::Done)
}

/// Records one of a torrent's files in `torrent_file`.
pub(crate) async fn record_file(
    pool: &SqlitePool,
    torrent_id: i64,
    file: &nunatak_engine_proto::FileInfo,
    expected: Option<&Expected>,
    wanted: bool,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "INSERT INTO torrent_file (torrent_id, file_index, path, size, blob_id, disk_path, wanted)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
         ON CONFLICT (torrent_id, file_index) DO UPDATE SET
             path = excluded.path, size = excluded.size,
             blob_id = coalesce(excluded.blob_id, torrent_file.blob_id),
             disk_path = excluded.disk_path, wanted = excluded.wanted",
    )
    .bind(torrent_id)
    .bind(i64::from(file.index))
    .bind(expected.map_or(file.path.as_str(), |e| e.path.as_str()))
    .bind(i64::try_from(file.size).unwrap_or(i64::MAX))
    .bind(expected.and_then(|e| e.blob_id))
    .bind(&file.path)
    .bind(wanted)
    .execute(pool)
    .await?;
    Ok(())
}

/// Undoes a failed or cancelled acquire: removes the torrent from the
/// engine, deletes its files and releases its space. Errors are logged; a
/// torrent the engine still holds is removed when it next starts.
pub(crate) async fn clean_up(state: &AppState, job_id: i64) {
    if let Err(e) = try_clean_up(state, job_id).await {
        tracing::error!(job = job_id, "cannot clean up after the job: {e}");
    }
}

async fn try_clean_up(state: &AppState, job_id: i64) -> Result<(), sqlx::Error> {
    let row = sqlx::query(
        "SELECT p.torrent_id, p.engine_name, p.save_path, p.volume_id, v.path
         FROM job j
         JOIN placement p ON p.torrent_id = j.torrent_id
         JOIN volume v ON v.id = p.volume_id
         WHERE j.id = ?1 AND p.engine_state != 'seeding'",
    )
    .bind(job_id)
    .fetch_optional(&state.pool)
    .await?;
    if let Some(row) = row {
        let torrent_id: i64 = row.get(0);
        let engine_name: Option<String> = row.get(1);
        let save_path = PathBuf::from(row.get::<String, _>(2));
        let volume_id: i64 = row.get(3);
        let volume_path = PathBuf::from(row.get::<String, _>(4));
        if let Some(name) = engine_name
            && let Err(e) = state.torrents.remove(&name, true).await
        {
            tracing::warn!(
                job = job_id,
                "cannot remove the torrent from the engine: {e}"
            );
        }
        match tokio::fs::remove_dir_all(&save_path).await {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => tracing::warn!(job = job_id, "cannot delete {}: {e}", save_path.display()),
        }
        // A rolling download has moved files to the archive already.
        let progress = load_progress(&state.pool, job_id).await.unwrap_or_default();
        if progress.rolling
            && let Some(archive) = progress
                .archive_volume
                .as_deref()
                .and_then(|a| state.volumes.iter().find(|v| v.name == a))
            && let Some(hash) = save_path.file_name()
        {
            let dir = archive.owned_dir().join("torrents").join(hash);
            match tokio::fs::remove_dir_all(&dir).await {
                Ok(()) => {}
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => tracing::warn!(job = job_id, "cannot delete {}: {e}", dir.display()),
            }
            let prefix = relative(&archive.path, &dir);
            sqlx::query(
                "DELETE FROM replica WHERE rel_path > ?1 || '/' AND rel_path < ?1 || '0'
                 AND volume_id = (SELECT id FROM volume WHERE name = ?2)",
            )
            .bind(&prefix)
            .bind(&archive.name)
            .execute(&state.pool)
            .await?;
        }
        sqlx::query("UPDATE torrent_file SET roll = NULL WHERE torrent_id = ?1")
            .bind(torrent_id)
            .execute(&state.pool)
            .await?;
        let incoming = super::fallback::incoming_dir(&volume_path, job_id);
        match tokio::fs::remove_dir_all(&incoming).await {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => tracing::warn!(job = job_id, "cannot delete {}: {e}", incoming.display()),
        }
        // Replicas under the save path: rel_path between "<prefix>/" and
        // "<prefix>0" ('0' sorts right after '/').
        let prefix = relative(&volume_path, &save_path);
        sqlx::query(
            "DELETE FROM replica WHERE volume_id = ?1 AND rel_path > ?2 || '/' AND rel_path < ?2 || '0'",
        )
        .bind(volume_id)
        .bind(&prefix)
        .execute(&state.pool)
        .await?;
        sqlx::query("DELETE FROM placement WHERE torrent_id = ?1")
            .bind(torrent_id)
            .execute(&state.pool)
            .await?;
    }
    sqlx::query("DELETE FROM reservation WHERE job_id = ?1")
        .bind(job_id)
        .execute(&state.pool)
        .await?;
    Ok(())
}

/// Brings the engine in line with the database after it (re)starts: adds
/// back seeding torrents it lost, and removes torrents Nunatak no longer
/// holds, leaving their files alone. Torrents still downloading are left
/// to their jobs.
pub async fn reconcile(state: &AppState) -> Result<(), String> {
    let running = state.torrents.status().await.map_err(|e| e.to_string())?;
    let rows = sqlx::query(
        "SELECT p.torrent_id, p.engine_name, p.engine_state, p.save_path,
                t.infohash_v1, t.infohash_v2, t.magnet,
                EXISTS (SELECT 1 FROM torrent_file f WHERE f.torrent_id = p.torrent_id
                        AND f.wanted = 0)
         FROM placement p JOIN torrent t ON t.id = p.torrent_id",
    )
    .fetch_all(&state.pool)
    .await
    .map_err(|e| e.to_string())?;
    let mut known = std::collections::HashSet::new();
    let mut readded = 0;
    for row in &rows {
        let engine_name: Option<String> = row.get(1);
        let target = Target {
            torrent_id: row.get(0),
            size: None,
            infohash_v1: row.get(4),
            infohash_v2: row.get(5),
            magnet: row.get(6),
            ..Target::default()
        };
        known.extend(engine_name.clone());
        known.extend(target.infohash_v1.clone());
        known.extend(target.infohash_v2.clone());
        let state_text: Option<String> = row.get(2);
        let present = running
            .iter()
            .any(|t| Some(&t.torrent) == engine_name.as_ref() || t.torrent == target.hash());
        if state_text.as_deref() == Some("seeding") && !present {
            let save_path: String = row.get(3);
            let source = source(&state.pool, &target).await.map_err(|e| match e {
                StepError::Retry(m) | StepError::Fail(m) => m,
            })?;
            // Seed mode would claim files that were never downloaded.
            let partial: bool = row.get(7);
            let paused = partial && matches!(source, Source::Metainfo { .. });
            let name = state
                .torrents
                .add(AddTorrent {
                    source,
                    save_path,
                    file_priorities: Vec::new(),
                    seed_mode: !partial,
                    paused,
                    stop_at_metadata: false,
                })
                .await
                .map_err(|e| e.to_string())?;
            if partial {
                apply_wanted(state, target.torrent_id, &name).await?;
            }
            sqlx::query("UPDATE placement SET engine_name = ?2 WHERE torrent_id = ?1")
                .bind(target.torrent_id)
                .bind(&name)
                .execute(&state.pool)
                .await
                .map_err(|e| e.to_string())?;
            readded += 1;
        }
    }
    // Nunatak's own torrents, such as the Pirate Face index.
    let system = sqlx::query("SELECT name, magnet, save_path FROM system_torrent")
        .fetch_all(&state.pool)
        .await
        .map_err(|e| e.to_string())?;
    for row in &system {
        let name: String = row.get(0);
        if !running.iter().any(|t| t.torrent == name) {
            state
                .torrents
                .add(AddTorrent {
                    source: Source::Magnet { uri: row.get(1) },
                    save_path: row.get(2),
                    file_priorities: Vec::new(),
                    seed_mode: false,
                    paused: false,
                    stop_at_metadata: false,
                })
                .await
                .map_err(|e| e.to_string())?;
            readded += 1;
        }
        known.insert(name);
    }
    let mut removed = 0;
    for t in running.iter().filter(|t| !known.contains(&t.torrent)) {
        state
            .torrents
            .remove(&t.torrent, false)
            .await
            .map_err(|e| e.to_string())?;
        removed += 1;
    }
    if readded + removed > 0 {
        tracing::info!(
            readded,
            removed,
            "torrent engine reconciled with the database"
        );
    }
    Ok(())
}

/// Sets a re-added torrent's file priorities from the files it holds, and
/// lets it run. A magnet without metadata yet keeps the priorities in its
/// resume data.
async fn apply_wanted(state: &AppState, torrent_id: i64, name: &str) -> Result<(), String> {
    let files = match state.torrents.files(name).await {
        Ok(f) => f,
        Err(EngineError::Refused(_)) => return Ok(()),
        Err(e) => return Err(e.to_string()),
    };
    let wanted: std::collections::HashSet<i64> = sqlx::query_scalar(
        "SELECT file_index FROM torrent_file WHERE torrent_id = ?1 AND wanted = 1",
    )
    .bind(torrent_id)
    .fetch_all(&state.pool)
    .await
    .map_err(|e| e.to_string())?
    .into_iter()
    .collect();
    let priorities = files
        .iter()
        .map(|f| u8::from(wanted.contains(&i64::from(f.index))) * 4)
        .collect();
    for command in [
        nunatak_engine_proto::Command::SetFilePriorities {
            torrent: name.to_owned(),
            priorities,
        },
        nunatak_engine_proto::Command::Resume {
            torrent: name.to_owned(),
        },
    ] {
        state
            .torrents
            .request(command)
            .await
            .map_err(|e| e.to_string())?;
    }
    Ok(())
}

/// What an engine rebuild did.
#[derive(Debug, Clone, Default, Serialize)]
pub struct Rebuilt {
    /// Torrents removed from the engine and added back.
    pub torrents: usize,
    /// Of those, how many the engine was asked to check from disk.
    pub rechecked: usize,
}

/// Rebuilds the engine's view from the database: every seeding torrent is
/// removed from the engine (its files stay, and so does its resume data
/// only until the engine reports it removed) and added back. With
/// `recheck`, the engine then reads every piece from disk, for example
/// after files were changed outside Nunatak. Downloads in progress are left
/// to their jobs.
pub async fn rebuild(state: &AppState, recheck: bool) -> Result<Rebuilt, String> {
    let names: Vec<String> = sqlx::query_scalar(
        "SELECT engine_name FROM placement WHERE engine_state = 'seeding'
         AND engine_name IS NOT NULL",
    )
    .fetch_all(&state.pool)
    .await
    .map_err(|e| e.to_string())?;
    for name in &names {
        match state.torrents.remove(name, false).await {
            Ok(()) | Err(EngineError::Refused(_)) => {}
            Err(e) => return Err(e.to_string()),
        }
    }
    // Removal finishes in the background; wait until the engine has let
    // go of them, so adding them back starts fresh.
    for _ in 0..300 {
        let running = state.torrents.status().await.map_err(|e| e.to_string())?;
        if !running.iter().any(|t| names.contains(&t.torrent)) {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    reconcile(state).await?;
    let mut rechecked = 0;
    if recheck {
        let names: Vec<String> = sqlx::query_scalar(
            "SELECT engine_name FROM placement WHERE engine_state = 'seeding'
             AND engine_name IS NOT NULL",
        )
        .fetch_all(&state.pool)
        .await
        .map_err(|e| e.to_string())?;
        for name in names {
            state
                .torrents
                .request(nunatak_engine_proto::Command::Recheck { torrent: name })
                .await
                .map_err(|e| e.to_string())?;
            rechecked += 1;
        }
    }
    let rebuilt = Rebuilt {
        torrents: names.len(),
        rechecked,
    };
    audit(
        &state.pool,
        "engine.rebuild",
        "engine",
        serde_json::json!({ "torrents": rebuilt.torrents, "rechecked": rebuilt.rechecked }),
    )
    .await
    .map_err(|e| e.to_string())?;
    Ok(rebuilt)
}

/// Reconciles every time the engine reports that it is running.
pub fn spawn_reconciler(state: &AppState) {
    let state = state.clone();
    tokio::spawn(async move {
        let mut status = state.engine.clone();
        loop {
            let running = status.borrow_and_update().state == crate::engine::State::Running;
            if running {
                for wait in [1, 5, 30] {
                    match reconcile(&state).await {
                        Ok(()) => break,
                        Err(e) => {
                            tracing::warn!("cannot reconcile the torrent engine: {e}");
                            tokio::time::sleep(std::time::Duration::from_secs(wait)).await;
                        }
                    }
                }
            }
            // Wait for the next change into Running.
            loop {
                if status.changed().await.is_err() {
                    return;
                }
                if status.borrow().state == crate::engine::State::Running {
                    break;
                }
            }
        }
    });
}

/// A torrent Nunatak holds, as the API shows it.
#[derive(Debug, Clone, Serialize)]
pub struct Held {
    pub torrent_id: i64,
    pub repo_id: Option<String>,
    pub provider: Option<String>,
    pub external_id: Option<String>,
    pub volume: String,
    pub state: Option<String>,
    pub engine_name: Option<String>,
    pub infohash_v1: Option<String>,
    pub infohash_v2: Option<String>,
    /// Live figures from the engine, when it is running.
    pub engine: Option<nunatak_engine_proto::TorrentStatus>,
}

pub async fn held(state: &AppState) -> Result<Vec<Held>, sqlx::Error> {
    let rows = sqlx::query(
        "SELECT p.torrent_id, s.repo_id, pr.name, l.external_id, v.name, p.engine_state,
                p.engine_name, t.infohash_v1, t.infohash_v2
         FROM placement p
         JOIN torrent t ON t.id = p.torrent_id
         JOIN volume v ON v.id = p.volume_id
         LEFT JOIN listing l ON l.id = t.listing_id
         LEFT JOIN provider pr ON pr.id = l.provider_id
         LEFT JOIN snapshot s ON s.id = l.snapshot_id
         ORDER BY p.torrent_id",
    )
    .fetch_all(&state.pool)
    .await?;
    let live = state.torrents.status().await.unwrap_or_default();
    Ok(rows
        .iter()
        .map(|row| {
            let engine_name: Option<String> = row.get(6);
            Held {
                torrent_id: row.get(0),
                repo_id: row.get(1),
                provider: row.get(2),
                external_id: row.get(3),
                volume: row.get(4),
                state: row.get(5),
                engine: live
                    .iter()
                    .find(|t| Some(&t.torrent) == engine_name.as_ref())
                    .cloned(),
                engine_name,
                infohash_v1: row.get(7),
                infohash_v2: row.get(8),
            }
        })
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn magnet_is_built_from_hashes_when_missing() {
        let t = Target {
            torrent_id: 1,
            size: None,
            infohash_v1: Some("a".repeat(40)),
            infohash_v2: Some("b".repeat(64)),
            magnet: None,
            ..Target::default()
        };
        assert_eq!(
            t.magnet(),
            format!(
                "magnet:?xt=urn:btih:{}&xt=urn:btmh:1220{}",
                "a".repeat(40),
                "b".repeat(64)
            )
        );
        assert_eq!(t.hash(), "b".repeat(64));
    }

    #[test]
    fn progress_reads_partial_json() {
        let p: Progress = serde_json::from_str(r#"{"stage":"download","bytes_total":5}"#).unwrap();
        assert_eq!(p.stage, Stage::Download);
        assert_eq!(p.bytes_total, 5);
    }
}
