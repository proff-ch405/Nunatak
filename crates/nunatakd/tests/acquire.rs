//! Acquire, verify and seed, against a fake engine that "downloads" a
//! torrent by writing known files into its save path.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use http_body_util::BodyExt;
use nunatak_engine_proto::{Command, FileInfo, Response, Source, TorrentState, TorrentStatus};
use nunatakd::catalog::store;
use nunatakd::catalog::{CatalogItem, FileEntry, RepoType, TorrentRef};
use nunatakd::engine::{EngineError, EngineFuture, TorrentEngine};
use nunatakd::jobs::{self, acquire};
use nunatakd::storage::{Role, VolumeSpec};
use nunatakd::{AppState, db};
use sha2::{Digest, Sha256};
use sqlx::Row;
use tower::ServiceExt;

const V2: &str = "1111111111111111111111111111111111111111111111111111111111111111";
const V1: &str = "2222222222222222222222222222222222222222";
/// The name the fake engine gives a torrent it made.
const MADE: &str = "3333333333333333333333333333333333333333333333333333333333333333";

/// Files the fake swarm serves, by path inside the torrent.
fn content() -> Vec<(String, Vec<u8>)> {
    vec![
        ("model/config.json".into(), b"{\"a\": 1}".to_vec()),
        ("model/weights.bin".into(), vec![7u8; 5000]),
    ]
}

fn sha(data: &[u8]) -> String {
    Sha256::digest(data)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

#[derive(Default)]
struct FakeTorrent {
    save_path: PathBuf,
    complete: bool,
    /// Per file; None means every file.
    priorities: Option<Vec<u8>>,
    /// Files moved with RenameFile, to absolute paths.
    renamed: HashMap<usize, PathBuf>,
    paused: bool,
}

impl FakeTorrent {
    fn location(&self, i: usize, path: &str) -> PathBuf {
        self.renamed
            .get(&i)
            .cloned()
            .unwrap_or_else(|| self.save_path.join(path))
    }

    fn wanted(&self, i: usize) -> bool {
        self.priorities
            .as_ref()
            .is_none_or(|p| p.get(i).copied().unwrap_or(0) > 0)
    }
}

#[derive(Default)]
struct FakeEngine {
    files: Vec<(String, Vec<u8>)>,
    torrents: Mutex<HashMap<String, FakeTorrent>>,
    /// While true, added torrents stay at 0%.
    stalled: Mutex<bool>,
    adds: Mutex<Vec<(String, bool)>>,
    rechecks: Mutex<Vec<String>>,
    up: Mutex<bool>,
    priority_sets: Mutex<Vec<Vec<u8>>>,
    renames: Mutex<Vec<String>>,
    /// What every torrent reports as uploaded since it was added.
    uploaded: Mutex<u64>,
    trackers: Mutex<Vec<(String, String)>>,
}

impl FakeEngine {
    fn new(files: Vec<(String, Vec<u8>)>) -> Arc<Self> {
        Arc::new(Self {
            files,
            up: Mutex::new(true),
            ..Self::default()
        })
    }

    fn write_files(&self, save_path: &std::path::Path) {
        for (path, data) in &self.files {
            let p = save_path.join(path);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(p, data).unwrap();
        }
    }

    fn finish(&self) {
        *self.stalled.lock().unwrap() = false;
        let mut torrents = self.torrents.lock().unwrap();
        for t in torrents.values_mut() {
            self.materialize(t);
        }
    }

    /// "Downloads" every wanted file of a running torrent, unless stalled,
    /// and works out whether it is complete.
    fn materialize(&self, t: &mut FakeTorrent) {
        let stalled = *self.stalled.lock().unwrap();
        for (i, (path, data)) in self.files.iter().enumerate() {
            if !t.wanted(i) {
                continue;
            }
            let at = t.location(i, path);
            if !stalled && !t.paused && std::fs::read(&at).ok().as_ref() != Some(data) {
                std::fs::create_dir_all(at.parent().unwrap()).unwrap();
                std::fs::write(&at, data).unwrap();
            }
        }
        t.complete = self.done(t) == self.wanted_total(t);
    }

    fn wanted_total(&self, t: &FakeTorrent) -> u64 {
        self.files
            .iter()
            .enumerate()
            .filter(|(i, _)| t.wanted(*i))
            .map(|(_, (_, d))| d.len() as u64)
            .sum()
    }

    fn file_done(&self, t: &FakeTorrent, i: usize) -> u64 {
        let (path, data) = &self.files[i];
        if std::fs::read(t.location(i, path)).ok().as_ref() == Some(data) {
            data.len() as u64
        } else {
            0
        }
    }

    fn done(&self, t: &FakeTorrent) -> u64 {
        (0..self.files.len())
            .filter(|i| t.wanted(*i))
            .map(|i| self.file_done(t, i))
            .sum()
    }
}

fn name_from_magnet(uri: &str) -> String {
    let uri = &uri.replace("%3A", ":").replace("%3a", ":");
    if let Some(i) = uri.find("urn:btmh:1220") {
        return uri[i + 13..i + 13 + 64].to_owned();
    }
    let i = uri.find("urn:btih:").expect("magnet has a hash");
    uri[i + 9..i + 9 + 40].to_owned()
}

impl TorrentEngine for FakeEngine {
    fn request(&self, command: Command) -> EngineFuture<'_, Response> {
        let result = (|| {
            if !*self.up.lock().unwrap() {
                return Err(EngineError::Unavailable("down".into()));
            }
            Ok(match command {
                Command::Add(add) => {
                    let name = match add.source {
                        Source::Magnet { uri } => name_from_magnet(&uri),
                        Source::Metainfo { .. } => MADE.to_owned(),
                    };
                    self.adds
                        .lock()
                        .unwrap()
                        .push((name.clone(), add.seed_mode));
                    let save_path = PathBuf::from(&add.save_path);
                    let mut torrents = self.torrents.lock().unwrap();
                    let t = torrents.entry(name.clone()).or_insert(FakeTorrent {
                        save_path,
                        paused: add.paused || add.stop_at_metadata,
                        priorities: (!add.file_priorities.is_empty())
                            .then(|| add.file_priorities.clone()),
                        ..FakeTorrent::default()
                    });
                    // Like a recheck: files already on disk count.
                    self.materialize(t);
                    Response::Added { torrent: name }
                }
                Command::Remove {
                    torrent,
                    delete_files,
                } => {
                    if let Some(t) = self.torrents.lock().unwrap().remove(&torrent)
                        && delete_files
                    {
                        let _ = std::fs::remove_dir_all(t.save_path.join("model"));
                    }
                    Response::Done
                }
                Command::Files { torrent } => {
                    let torrents = self.torrents.lock().unwrap();
                    let Some(t) = torrents.get(&torrent) else {
                        return Err(EngineError::Refused("no such torrent".into()));
                    };
                    Response::Files {
                        files: self
                            .files
                            .iter()
                            .enumerate()
                            .map(|(i, (path, data))| FileInfo {
                                index: i as u32,
                                path: t
                                    .renamed
                                    .get(&i)
                                    .map_or_else(|| path.clone(), |p| p.to_string_lossy().into()),
                                size: data.len() as u64,
                                pad: false,
                                done: self.file_done(t, i),
                            })
                            .collect(),
                    }
                }
                Command::SetFilePriorities {
                    torrent,
                    priorities,
                } => {
                    self.priority_sets.lock().unwrap().push(priorities.clone());
                    let mut torrents = self.torrents.lock().unwrap();
                    let t = torrents
                        .get_mut(&torrent)
                        .ok_or_else(|| EngineError::Refused("no such torrent".into()))?;
                    t.priorities = Some(priorities);
                    self.materialize(t);
                    Response::Done
                }
                Command::Resume { torrent } => {
                    let mut torrents = self.torrents.lock().unwrap();
                    let t = torrents
                        .get_mut(&torrent)
                        .ok_or_else(|| EngineError::Refused("no such torrent".into()))?;
                    t.paused = false;
                    self.materialize(t);
                    Response::Done
                }
                Command::RenameFile {
                    torrent,
                    index,
                    path,
                } => {
                    // Like libtorrent: rename, or copy and delete across
                    // filesystems; a file not there yet only changes name.
                    let mut torrents = self.torrents.lock().unwrap();
                    let t = torrents
                        .get_mut(&torrent)
                        .ok_or_else(|| EngineError::Refused("no such torrent".into()))?;
                    let i = index as usize;
                    let from = t.location(i, &self.files[i].0);
                    let to = if std::path::Path::new(&path).is_absolute() {
                        PathBuf::from(&path)
                    } else {
                        t.save_path.join(&path)
                    };
                    if from.exists() && from != to {
                        std::fs::create_dir_all(to.parent().unwrap()).unwrap();
                        if std::fs::rename(&from, &to).is_err() {
                            std::fs::copy(&from, &to).unwrap();
                            std::fs::remove_file(&from).unwrap();
                        }
                    }
                    if to == t.save_path.join(&self.files[i].0) {
                        t.renamed.remove(&i);
                    } else {
                        t.renamed.insert(i, to);
                    }
                    self.renames.lock().unwrap().push(path);
                    self.materialize(t);
                    Response::Done
                }
                Command::Status => Response::Status {
                    torrents: self
                        .torrents
                        .lock()
                        .unwrap()
                        .iter_mut()
                        .map(|(name, t)| {
                            self.materialize(t);
                            (name, t)
                        })
                        .map(|(name, t)| TorrentStatus {
                            torrent: name.clone(),
                            name: "model".into(),
                            state: if t.complete {
                                TorrentState::Seeding
                            } else {
                                TorrentState::Downloading
                            },
                            paused: false,
                            has_metadata: true,
                            progress_ppm: if t.complete { 1_000_000 } else { 0 },
                            total_wanted: self.wanted_total(t),
                            total_wanted_done: self.done(t),
                            download_rate: 0,
                            upload_rate: 0,
                            peers: 1,
                            seeds: 1,
                            swarm_seeds: None,
                            swarm_peers: None,
                            error: None,
                            save_path: t.save_path.to_string_lossy().into_owned(),
                            all_time_upload: *self.uploaded.lock().unwrap(),
                            all_time_download: 0,
                        })
                        .collect(),
                },
                Command::SetSavePath { torrent, save_path } => {
                    let mut torrents = self.torrents.lock().unwrap();
                    let t = torrents
                        .get_mut(&torrent)
                        .ok_or_else(|| EngineError::Refused("no such torrent".into()))?;
                    // Like libtorrent's reset_save_path: nothing moves.
                    t.save_path = PathBuf::from(save_path);
                    Response::Done
                }
                Command::CreateTorrent { path, .. } => {
                    use base64::Engine as _;
                    assert!(std::path::Path::new(&path).join("weights.bin").exists());
                    let name = std::path::Path::new(&path).file_name().unwrap();
                    let name = name.to_string_lossy();
                    let mut files = String::new();
                    for (p, data) in &self.files {
                        let p = p.split_once('/').unwrap().1;
                        files += &format!("d6:lengthi{}e4:pathl{}:{p}ee", data.len(), p.len());
                    }
                    let info = format!(
                        "d4:infod5:filesl{files}e4:name{}:{name}12:piece lengthi16384e6:pieces0:ee",
                        name.len()
                    );
                    Response::Created {
                        torrent: MADE.to_owned(),
                        metainfo: base64::engine::general_purpose::STANDARD.encode(info),
                    }
                }
                Command::AddTracker { torrent, url } => {
                    if !self.torrents.lock().unwrap().contains_key(&torrent) {
                        return Err(EngineError::Refused("no such torrent".into()));
                    }
                    self.trackers.lock().unwrap().push((torrent, url));
                    Response::Done
                }
                Command::Recheck { torrent } => {
                    // Like libtorrent: damaged pieces are fetched again.
                    let save_path = self.torrents.lock().unwrap()[&torrent].save_path.clone();
                    self.write_files(&save_path);
                    self.rechecks.lock().unwrap().push(torrent);
                    Response::Done
                }
                other => panic!("unexpected command {other:?}"),
            })
        })();
        Box::pin(async move { result })
    }
}

struct Setup {
    state: AppState,
    engine: Arc<FakeEngine>,
    volume: tempfile::TempDir,
    /// An archive volume, in the two-volume setups.
    archive: Option<tempfile::TempDir>,
}

/// One volume with both roles, and one Pirate Face listing whose files are
/// `listed` (path inside the repository, data the provider hashed).
async fn setup(budget: u64, served: Vec<(String, Vec<u8>)>, listed: &[(&str, &[u8])]) -> Setup {
    setup_with(budget, None, served, listed).await
}

/// With `archive_budget`, the first volume only downloads and a second
/// volume, "bulk", is the archive.
async fn setup_with(
    budget: u64,
    archive_budget: Option<u64>,
    served: Vec<(String, Vec<u8>)>,
    listed: &[(&str, &[u8])],
) -> Setup {
    let volume = tempfile::tempdir().unwrap();
    let mut specs = vec![VolumeSpec {
        name: "main".into(),
        path: volume.path().to_path_buf(),
        roles: vec![Role::Download, Role::Archive],
        budget,
    }];
    let archive = archive_budget.map(|b| {
        let dir = tempfile::tempdir().unwrap();
        specs[0].roles = vec![Role::Download];
        specs.push(VolumeSpec {
            name: "bulk".into(),
            path: dir.path().to_path_buf(),
            roles: vec![Role::Archive],
            budget: b,
        });
        dir
    });
    let pool = db::open_in_memory().await.unwrap();
    nunatakd::storage::ledger::sync_volumes(&pool, &specs)
        .await
        .unwrap();
    let engine = FakeEngine::new(served);
    let state = AppState::new(pool, specs)
        .with_torrent_engine(engine.clone())
        .with_jobs(jobs::Runner::new(Duration::from_millis(20)));
    nunatakd::refresh_storage(&state).await.unwrap();

    let provider = store::ensure_provider(&state.pool, "pirateface", "pirateface")
        .await
        .unwrap();
    let item = CatalogItem {
        external_id: "org/model@v1".into(),
        repo_type: RepoType::Model,
        repo_id: "org/model".into(),
        revision: Some("a".repeat(40)),
        license: Some("mit".into()),
        subset: None,
        size_bytes: Some(listed.iter().map(|(_, d)| d.len() as u64).sum()),
        files: listed
            .iter()
            .map(|(p, d)| FileEntry {
                path: (*p).into(),
                size: d.len() as u64,
                sha256: Some(sha(d)),
                pieces_root: None,
                format: None,
            })
            .collect(),
        torrent: Some(TorrentRef {
            infohash_v1: Some(V1.into()),
            infohash_v2: Some(V2.into()),
            name: Some("model".into()),
            piece_length: Some(16384),
            magnet: None,
            webseeds: vec![],
        }),
        tier: Some(1),
        health: Some("endangered".into()),
        seeders: Some(1),
        leechers: None,
        slice_min_seeders: None,
        verified_witnesses: None,
        security_status: None,
        ready: true,
        provider_updated_at: None,
        raw_json: None,
    };
    store::apply_listings(&state.pool, provider, &[item])
        .await
        .unwrap();
    Setup {
        state,
        engine,
        volume,
        archive,
    }
}

fn request() -> acquire::AcquireRequest {
    serde_json::from_value(serde_json::json!({
        "provider": "pirateface",
        "external_id": "org/model@v1",
    }))
    .unwrap()
}

/// Waits until the job leaves queued and running.
async fn settle(state: &AppState, id: i64) -> jobs::Job {
    for _ in 0..500 {
        let job = jobs::get(&state.pool, id).await.unwrap();
        if job.state != "queued" && job.state != "running" {
            return job;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("job {id} did not finish");
}

async fn scalar(state: &AppState, sql: &'static str) -> i64 {
    sqlx::query(sql)
        .fetch_one(&state.pool)
        .await
        .unwrap()
        .get(0)
}

fn listed_ok() -> Vec<(&'static str, &'static [u8])> {
    vec![
        ("config.json", b"{\"a\": 1}" as &[u8]),
        ("weights.bin", &[7u8; 5000]),
    ]
}

#[tokio::test]
async fn acquires_verifies_and_seeds() {
    let s = setup(1_000_000, content(), &listed_ok()).await;
    let job = acquire::create(&s.state, &request(), acquire::Origin::Manual)
        .await
        .unwrap();
    assert_eq!(job.kind, "acquire");
    let job = settle(&s.state, job.id).await;
    assert_eq!(job.state, "succeeded", "{job:?}");
    let progress = job.progress.unwrap();
    assert_eq!(progress["stage"], "seed");
    assert_eq!(progress["files_verified"], 2);
    assert_eq!(progress["files_unverified"], 0);

    // Files landed under the volume's torrent folder.
    let weights = s
        .volume
        .path()
        .join("nunatak/torrents")
        .join(V2)
        .join("model/weights.bin");
    assert_eq!(std::fs::read(weights).unwrap().len(), 5000);

    assert_eq!(
        scalar(
            &s.state,
            "SELECT count(*) FROM replica WHERE state = 'verified'"
        )
        .await,
        2
    );
    assert_eq!(
        scalar(
            &s.state,
            "SELECT count(*) FROM torrent_file WHERE blob_id IS NOT NULL"
        )
        .await,
        2
    );
    assert_eq!(
        scalar(&s.state, "SELECT count(*) FROM reservation").await,
        0
    );
    assert_eq!(
        scalar(
            &s.state,
            "SELECT count(*) FROM intent WHERE kind = 'manual'"
        )
        .await,
        1
    );
    let rel: String = sqlx::query_scalar("SELECT rel_path FROM replica ORDER BY rel_path LIMIT 1")
        .fetch_one(&s.state.pool)
        .await
        .unwrap();
    assert_eq!(rel, format!("nunatak/torrents/{V2}/model/config.json"));
    assert!(
        scalar(&s.state, "SELECT used_bytes FROM volume").await >= 5008,
        "usage counts the new data"
    );
    let held = acquire::held(&s.state).await.unwrap();
    assert_eq!(held.len(), 1);
    assert_eq!(held[0].state.as_deref(), Some("seeding"));
    assert_eq!(held[0].repo_id.as_deref(), Some("org/model"));
    assert!(held[0].engine.is_some());
    let page = nunatakd::catalog::query::list(&s.state.pool, &Default::default())
        .await
        .unwrap();
    assert!(
        page.items.iter().any(|r| r.held),
        "the catalog marks it held"
    );

    // The same torrent cannot be fetched twice.
    assert!(matches!(
        acquire::create(&s.state, &request(), acquire::Origin::Manual).await,
        Err(acquire::AcquireError::Held)
    ));
}

#[tokio::test]
async fn a_file_that_does_not_match_fails_and_is_removed() {
    let mut served = content();
    served[1].1[0] = 8; // one byte differs from what the provider hashed
    let s = setup(1_000_000, served, &listed_ok()).await;
    let job = acquire::create(&s.state, &request(), acquire::Origin::Manual)
        .await
        .unwrap();
    let job = settle(&s.state, job.id).await;
    assert_eq!(job.state, "failed");
    let error = job.error.unwrap();
    assert!(error.contains("weights.bin does not match"), "{error}");

    // Clean slate: no files, placement, replicas or reservation.
    assert!(!s.volume.path().join("nunatak/torrents").join(V2).exists());
    assert_eq!(scalar(&s.state, "SELECT count(*) FROM placement").await, 0);
    assert_eq!(scalar(&s.state, "SELECT count(*) FROM replica").await, 0);
    assert_eq!(
        scalar(&s.state, "SELECT count(*) FROM reservation").await,
        0
    );
    assert!(s.engine.torrents.lock().unwrap().is_empty());
}

#[tokio::test]
async fn a_torrent_larger_than_its_listing_is_refused() {
    // The provider lists only config.json, but the torrent holds more.
    let s = setup(1_000_000, content(), &listed_ok()[..1]).await;
    let job = acquire::create(&s.state, &request(), acquire::Origin::Manual)
        .await
        .unwrap();
    let job = settle(&s.state, job.id).await;
    assert_eq!(job.state, "failed");
    assert!(job.error.unwrap().contains("more than the"));
}

#[tokio::test]
async fn files_without_a_published_hash_are_counted_as_unverified() {
    let s = setup(1_000_000, content(), &listed_ok()).await;
    sqlx::query("UPDATE snapshot_file SET blob_id = NULL WHERE path = 'weights.bin'")
        .execute(&s.state.pool)
        .await
        .unwrap();
    let job = acquire::create(&s.state, &request(), acquire::Origin::Manual)
        .await
        .unwrap();
    let job = settle(&s.state, job.id).await;
    assert_eq!(job.state, "succeeded", "{job:?}");
    let progress = job.progress.unwrap();
    assert_eq!(progress["files_verified"], 1);
    assert_eq!(progress["files_unverified"], 1);
    assert_eq!(scalar(&s.state, "SELECT count(*) FROM replica").await, 1);
}

#[tokio::test]
async fn a_torrent_larger_than_the_budget_is_refused() {
    let s = setup(1000, content(), &listed_ok()).await;
    let job = acquire::create(&s.state, &request(), acquire::Origin::Manual)
        .await
        .unwrap();
    let job = settle(&s.state, job.id).await;
    assert_eq!(job.state, "failed");
    assert!(job.error.unwrap().contains("no volume has room"));
    assert!(s.engine.adds.lock().unwrap().is_empty());
}

#[tokio::test]
async fn cancel_removes_a_download_and_retry_starts_again() {
    let s = setup(1_000_000, content(), &listed_ok()).await;
    *s.engine.stalled.lock().unwrap() = true;
    let job = acquire::create(&s.state, &request(), acquire::Origin::Manual)
        .await
        .unwrap();
    // Wait for the download step.
    for _ in 0..500 {
        let j = jobs::get(&s.state.pool, job.id).await.unwrap();
        if j.progress
            .as_ref()
            .is_some_and(|p| p["stage"] == "download")
        {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(
        scalar(&s.state, "SELECT count(*) FROM reservation").await,
        1
    );
    // A second request while one is running is refused.
    assert!(matches!(
        acquire::create(&s.state, &request(), acquire::Origin::Manual).await,
        Err(acquire::AcquireError::Held)
    ));

    let cancelled = jobs::cancel(&s.state, job.id).await.unwrap();
    assert_eq!(cancelled.state, "cancelled");
    assert_eq!(
        scalar(&s.state, "SELECT count(*) FROM reservation").await,
        0
    );
    assert_eq!(scalar(&s.state, "SELECT count(*) FROM placement").await, 0);
    assert!(s.engine.torrents.lock().unwrap().is_empty());
    assert!(matches!(
        jobs::cancel(&s.state, job.id).await,
        Err(jobs::JobError::WrongState { .. })
    ));

    s.engine.finish();
    let retried = jobs::retry(&s.state, job.id).await.unwrap();
    assert_eq!(retried.state, "queued");
    let done = settle(&s.state, job.id).await;
    assert_eq!(done.state, "succeeded", "{done:?}");
    assert_eq!(done.attempts, 2);
}

#[tokio::test]
async fn waits_while_the_engine_is_down() {
    let s = setup(1_000_000, content(), &listed_ok()).await;
    *s.engine.up.lock().unwrap() = false;
    let job = acquire::create(&s.state, &request(), acquire::Origin::Manual)
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(150)).await;
    let waiting = jobs::get(&s.state.pool, job.id).await.unwrap();
    assert_eq!(waiting.state, "running");
    assert!(waiting.error.unwrap().contains("not available"));
    *s.engine.up.lock().unwrap() = true;
    let done = settle(&s.state, job.id).await;
    assert_eq!(done.state, "succeeded", "{done:?}");
}

#[tokio::test]
async fn reconcile_restores_seeding_torrents_and_drops_strangers() {
    let s = setup(1_000_000, content(), &listed_ok()).await;
    let job = acquire::create(&s.state, &request(), acquire::Origin::Manual)
        .await
        .unwrap();
    assert_eq!(settle(&s.state, job.id).await.state, "succeeded");

    // The engine forgets everything and picks up a torrent we do not hold.
    s.engine.torrents.lock().unwrap().clear();
    s.engine.torrents.lock().unwrap().insert(
        "f".repeat(64),
        FakeTorrent {
            save_path: s.volume.path().join("elsewhere"),
            complete: true,
            ..FakeTorrent::default()
        },
    );
    acquire::reconcile(&s.state).await.unwrap();
    let names: Vec<String> = s.engine.torrents.lock().unwrap().keys().cloned().collect();
    assert_eq!(names, vec![V2.to_owned()]);
    let last_add = s.engine.adds.lock().unwrap().last().cloned().unwrap();
    assert_eq!(last_add, (V2.to_owned(), true), "re-added in seed mode");
}

#[tokio::test]
async fn jobs_resume_after_a_restart() {
    let s = setup(1_000_000, content(), &listed_ok()).await;
    // A job left running by a daemon that stopped mid-download.
    let torrent: i64 = scalar(&s.state, "SELECT id FROM torrent").await;
    let id: i64 = sqlx::query_scalar(
        "INSERT INTO job (kind, torrent_id, state) VALUES ('acquire', ?1, 'running') RETURNING id",
    )
    .bind(torrent)
    .fetch_one(&s.state.pool)
    .await
    .unwrap();
    assert_eq!(jobs::resume_all(&s.state).await.unwrap(), 1);
    assert_eq!(settle(&s.state, id).await.state, "succeeded");
}

#[tokio::test]
async fn http_api() {
    let s = setup(1_000_000, content(), &listed_ok()).await;
    let web = tempfile::tempdir().unwrap();
    std::fs::write(web.path().join("index.html"), "x").unwrap();
    let session = nunatakd::auth::create_session(&s.state.pool).await.unwrap();
    let app = nunatakd::router(web.path(), s.state.clone());
    let call = |method: &str, uri: &str, body: Option<serde_json::Value>, csrf: bool| {
        let mut req = Request::builder()
            .method(method)
            .uri(uri)
            .header(
                "cookie",
                format!("{}={}", nunatakd::auth::SESSION_COOKIE, session.token),
            )
            .header("content-type", "application/json");
        if csrf {
            req = req.header("x-csrf-token", &session.csrf_token);
        }
        let body = body.map_or_else(Body::empty, |b| Body::from(b.to_string()));
        app.clone().oneshot(req.body(body).unwrap())
    };
    let json = |r: axum::response::Response| async move {
        let bytes = r.into_body().collect().await.unwrap().to_bytes();
        serde_json::from_slice::<serde_json::Value>(&bytes).unwrap()
    };

    let body = serde_json::json!({"provider": "pirateface", "external_id": "org/model@v1"});
    let r = call("POST", "/api/v1/acquire", Some(body.clone()), false)
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::FORBIDDEN, "needs the CSRF token");

    let missing = serde_json::json!({"provider": "pirateface", "external_id": "nope"});
    let r = call("POST", "/api/v1/acquire", Some(missing), true)
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::NOT_FOUND);

    let r = call("POST", "/api/v1/acquire", Some(body.clone()), true)
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::CREATED);
    let id = json(r).await["id"].as_i64().unwrap();
    settle(&s.state, id).await;

    let r = call("GET", &format!("/api/v1/jobs/{id}"), None, false)
        .await
        .unwrap();
    assert_eq!(json(r).await["state"], "succeeded");
    let r = call("GET", "/api/v1/jobs?state=succeeded", None, false)
        .await
        .unwrap();
    assert_eq!(json(r).await.as_array().unwrap().len(), 1);
    let r = call("GET", "/api/v1/torrents", None, false).await.unwrap();
    assert_eq!(json(r).await[0]["state"], "seeding");
    let r = call("POST", "/api/v1/acquire", Some(body), true)
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::CONFLICT);
    let r = call("POST", &format!("/api/v1/jobs/{id}/cancel"), None, true)
        .await
        .unwrap();
    assert_eq!(
        r.status(),
        StatusCode::CONFLICT,
        "a finished job cannot be cancelled"
    );
    let r = call("GET", "/api/v1/jobs/9999", None, false).await.unwrap();
    assert_eq!(r.status(), StatusCode::NOT_FOUND);
}

/// Pretends the two volumes are different filesystems, so data is copied.
async fn no_hardlinks(state: &AppState) {
    let mut probe = state.probe.write().await;
    for pair in &mut probe.as_mut().unwrap().pairs {
        pair.hardlink = false;
        pair.rename = false;
    }
}

async fn migration(state: &AppState) -> jobs::Job {
    for _ in 0..500 {
        let list = jobs::list(&state.pool, &Default::default()).await.unwrap();
        if let Some(job) = list.into_iter().find(|j| j.kind == "migrate") {
            return settle(state, job.id).await;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("no migration was queued");
}

async fn check_moved(s: &Setup) {
    let archive = s.archive.as_ref().unwrap().path();
    let moved = archive
        .join("nunatak/torrents")
        .join(V2)
        .join("model/weights.bin");
    assert_eq!(std::fs::read(&moved).unwrap(), vec![7u8; 5000]);
    assert!(
        !s.volume.path().join("nunatak/torrents").join(V2).exists(),
        "the download copy is gone"
    );
    assert!(
        !archive
            .join("nunatak/torrents")
            .join(format!("{V2}.partial"))
            .exists()
    );
    // The engine reads from the archive now.
    let held = acquire::held(&s.state).await.unwrap();
    assert_eq!(held[0].volume, "bulk");
    assert_eq!(
        held[0].engine.as_ref().unwrap().save_path,
        archive.join("nunatak/torrents").join(V2).to_string_lossy()
    );
    let replicas: Vec<(String, String)> =
        sqlx::query_as("SELECT v.name, r.state FROM replica r JOIN volume v ON v.id = r.volume_id")
            .fetch_all(&s.state.pool)
            .await
            .unwrap();
    assert_eq!(
        replicas,
        vec![
            ("bulk".into(), "verified".into()),
            ("bulk".into(), "verified".into())
        ]
    );
    let used: Vec<(String, i64)> =
        sqlx::query_as("SELECT name, used_bytes FROM volume ORDER BY name")
            .fetch_all(&s.state.pool)
            .await
            .unwrap();
    assert!(used[0].1 >= 5008, "bulk counts the data: {used:?}");
    assert_eq!(
        scalar(&s.state, "SELECT count(*) FROM reservation").await,
        0
    );
}

#[tokio::test]
async fn moves_to_the_archive_with_hardlinks_on_one_filesystem() {
    let s = setup_with(1_000_000, Some(1_000_000), content(), &listed_ok()).await;
    let job = acquire::create(&s.state, &request(), acquire::Origin::Manual)
        .await
        .unwrap();
    assert_eq!(settle(&s.state, job.id).await.state, "succeeded");
    let moved = migration(&s.state).await;
    assert_eq!(moved.state, "succeeded", "{moved:?}");
    let progress = moved.progress.unwrap();
    assert_eq!(progress["zero_copy"], true);
    assert_eq!(progress["files_done"], 2);
    check_moved(&s).await;
}

#[tokio::test]
async fn copies_verifies_and_moves_across_filesystems() {
    let s = setup_with(1_000_000, Some(1_000_000), content(), &listed_ok()).await;
    no_hardlinks(&s.state).await;
    let job = acquire::create(&s.state, &request(), acquire::Origin::Manual)
        .await
        .unwrap();
    assert_eq!(settle(&s.state, job.id).await.state, "succeeded");
    let moved = migration(&s.state).await;
    assert_eq!(moved.state, "succeeded", "{moved:?}");
    assert_eq!(moved.progress.unwrap()["zero_copy"], false);
    check_moved(&s).await;
}

#[tokio::test]
async fn a_bad_copy_fails_and_the_original_keeps_seeding() {
    // A full archive holds the migration back while the test changes the
    // catalog's hash for weights.bin, so the read-back check cannot match.
    let s = setup_with(1_000_000, Some(100), content(), &listed_ok()).await;
    no_hardlinks(&s.state).await;
    let job = acquire::create(&s.state, &request(), acquire::Origin::Manual)
        .await
        .unwrap();
    assert_eq!(settle(&s.state, job.id).await.state, "succeeded");
    sqlx::query("UPDATE blob SET sha256 = ?1 WHERE size = 5000")
        .bind("0".repeat(64))
        .execute(&s.state.pool)
        .await
        .unwrap();
    sqlx::query("UPDATE volume SET budget_bytes = 1000000 WHERE name = 'bulk'")
        .execute(&s.state.pool)
        .await
        .unwrap();
    let moved = migration(&s.state).await;
    assert_eq!(moved.state, "failed", "{moved:?}");
    assert!(moved.error.unwrap().contains("does not match"));
    let held = acquire::held(&s.state).await.unwrap();
    assert_eq!(held[0].volume, "main", "still where it was");
    assert!(
        s.volume
            .path()
            .join("nunatak/torrents")
            .join(V2)
            .join("model/weights.bin")
            .exists()
    );
    let archive = s.archive.as_ref().unwrap().path();
    assert!(
        !archive
            .join("nunatak/torrents")
            .join(format!("{V2}.partial"))
            .exists()
    );
    assert_eq!(
        scalar(&s.state, "SELECT count(*) FROM reservation").await,
        0
    );
}

#[tokio::test]
async fn a_full_archive_leaves_the_torrent_seeding_and_waits() {
    let s = setup_with(1_000_000, Some(100), content(), &listed_ok()).await;
    let job = acquire::create(&s.state, &request(), acquire::Origin::Manual)
        .await
        .unwrap();
    assert_eq!(settle(&s.state, job.id).await.state, "succeeded");
    tokio::time::sleep(Duration::from_millis(100)).await;
    let list = jobs::list(&s.state.pool, &Default::default())
        .await
        .unwrap();
    let moving = list.iter().find(|j| j.kind == "migrate").unwrap();
    assert_eq!(moving.state, "running");
    assert!(
        moving
            .error
            .as_deref()
            .unwrap()
            .contains("no archive volume has room")
    );
    assert_eq!(acquire::held(&s.state).await.unwrap()[0].volume, "main");
}

#[tokio::test]
async fn a_torrent_larger_than_the_download_volume_goes_straight_to_the_archive() {
    let mut s = setup_with(1000, Some(1_000_000), content(), &listed_ok()).await;
    s.state = s
        .state
        .clone()
        .with_backpressure(nunatakd::storage::pressure::Settings {
            rolling: false,
            ..Default::default()
        });
    let job = acquire::create(&s.state, &request(), acquire::Origin::Manual)
        .await
        .unwrap();
    let job = settle(&s.state, job.id).await;
    assert_eq!(job.state, "succeeded", "{job:?}");
    assert_eq!(job.progress.unwrap()["volume"], "bulk");
    assert_eq!(acquire::held(&s.state).await.unwrap()[0].volume, "bulk");
    // Already on the archive: nothing to move.
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(
        scalar(&s.state, "SELECT count(*) FROM job WHERE kind = 'migrate'").await,
        0
    );
}

#[tokio::test]
async fn the_planner_removes_planned_downloads_when_over_budget_but_not_manual_ones() {
    use nunatakd::planner::{self, Mode, Settings};
    let s = setup(1_000_000, content(), &listed_ok()).await;
    let state = s.state.clone().with_planner(Settings {
        mode: Mode::On,
        protected_max_tier: None,
        ..Settings::default()
    });
    // Planned, not manual.
    let job = acquire::create(&state, &request(), acquire::Origin::Planner)
        .await
        .unwrap();
    assert_eq!(settle(&state, job.id).await.state, "succeeded");
    let dir = s.volume.path().join("nunatak/torrents").join(V2);
    assert!(dir.exists());

    // The budget shrinks below what is held.
    sqlx::query("UPDATE volume SET budget_bytes = 4000")
        .execute(&state.pool)
        .await
        .unwrap();
    let report = planner::run_once(&state).await.unwrap();
    let removals: Vec<_> = report
        .actions
        .iter()
        .filter(|a| a.kind == "remove")
        .collect();
    assert_eq!(removals.len(), 1, "{report:#?}");
    assert!(removals[0].done, "{:?}", removals[0].error);
    assert_eq!(removals[0].reason, Some("over_budget"));
    assert!(!dir.exists(), "files deleted");
    assert_eq!(scalar(&state, "SELECT count(*) FROM placement").await, 0);
    assert_eq!(scalar(&state, "SELECT count(*) FROM replica").await, 0);
    assert_eq!(scalar(&state, "SELECT used_bytes FROM volume").await, 0);
    assert!(s.engine.torrents.lock().unwrap().is_empty());

    // Fetched again by hand, it is protected.
    sqlx::query("UPDATE volume SET budget_bytes = 1000000")
        .execute(&state.pool)
        .await
        .unwrap();
    let job = acquire::create(&state, &request(), acquire::Origin::Manual)
        .await
        .unwrap();
    assert_eq!(settle(&state, job.id).await.state, "succeeded");
    sqlx::query("UPDATE volume SET budget_bytes = 4000")
        .execute(&state.pool)
        .await
        .unwrap();
    let report = planner::run_once(&state).await.unwrap();
    assert!(report.actions.iter().all(|a| a.kind != "remove"));
    assert_eq!(
        serde_json::to_value(&report.held[0]).unwrap()["reason"],
        "manual"
    );
    assert!(dir.exists());
}

#[tokio::test]
async fn the_admin_can_remove_a_torrent() {
    let s = setup(1_000_000, content(), &listed_ok()).await;
    let job = acquire::create(&s.state, &request(), acquire::Origin::Manual)
        .await
        .unwrap();
    assert_eq!(settle(&s.state, job.id).await.state, "succeeded");
    let web = tempfile::tempdir().unwrap();
    let session = nunatakd::auth::create_session(&s.state.pool).await.unwrap();
    let app = nunatakd::router(web.path(), s.state.clone());
    let torrent: i64 = scalar(&s.state, "SELECT torrent_id FROM placement").await;
    let delete = || {
        Request::builder()
            .method("DELETE")
            .uri(format!("/api/v1/torrents/{torrent}"))
            .header(
                "cookie",
                format!("{}={}", nunatakd::auth::SESSION_COOKIE, session.token),
            )
            .header("x-csrf-token", &session.csrf_token)
            .body(Body::empty())
            .unwrap()
    };
    let r = app.clone().oneshot(delete()).await.unwrap();
    assert_eq!(r.status(), StatusCode::NO_CONTENT);
    assert!(!s.volume.path().join("nunatak/torrents").join(V2).exists());
    assert_eq!(scalar(&s.state, "SELECT count(*) FROM intent").await, 0);
    let r = app.oneshot(delete()).await.unwrap();
    assert_eq!(r.status(), StatusCode::CONFLICT);
}

// HTTPS fallback

async fn hugging_face(files: &[(&str, &[u8])], status: u16) -> wiremock::MockServer {
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};
    let server = MockServer::start().await;
    for (p, data) in files {
        Mock::given(method("GET"))
            .and(path(format!("/org/model/resolve/{}/{p}", "a".repeat(40))))
            .respond_with(ResponseTemplate::new(status).set_body_bytes(data.to_vec()))
            .mount(&server)
            .await;
    }
    server
}

fn with_fallback(state: AppState, url: &str) -> AppState {
    state.with_http_fallback(jobs::fallback::Fallback {
        client: nunatakd::providers::huggingface::Client::new(url).unwrap(),
        stall: Duration::ZERO,
    })
}

#[tokio::test]
async fn a_stalled_torrent_is_fetched_from_hugging_face_and_seeded() {
    let s = setup(1 << 30, content(), &listed_ok()).await;
    let hf = hugging_face(&listed_ok(), 200).await;
    let state = with_fallback(s.state.clone(), &hf.uri());
    *s.engine.stalled.lock().unwrap() = true;
    let id = acquire::create(&state, &request(), acquire::Origin::Manual)
        .await
        .unwrap()
        .id;
    let job = settle(&state, id).await;
    assert_eq!(job.state, "succeeded", "{:?}", job.error);
    let progress = job.progress.unwrap();
    assert_eq!(progress["http"], true);
    assert_eq!(progress["http_bytes"], 5008);
    assert_eq!(progress["files_verified"], 2);
    // Added twice: by magnet, then back in seed mode over the fetched files.
    let adds = s.engine.adds.lock().unwrap().clone();
    assert_eq!(adds, vec![(V2.to_owned(), false), (V2.to_owned(), true)]);
    let weights = s
        .volume
        .path()
        .join("nunatak/torrents")
        .join(V2)
        .join("model/weights.bin");
    assert_eq!(std::fs::read(weights).unwrap(), vec![7u8; 5000]);
    assert!(
        !s.volume
            .path()
            .join("nunatak/incoming")
            .join(id.to_string())
            .exists()
    );
    assert_eq!(
        scalar(
            &state,
            "SELECT count(*) FROM placement WHERE engine_state = 'seeding'"
        )
        .await,
        1
    );
}

#[tokio::test]
async fn a_gated_repository_fails_and_says_how_to_get_access() {
    let s = setup(1 << 30, content(), &listed_ok()).await;
    let hf = hugging_face(&listed_ok(), 403).await;
    let state = with_fallback(s.state.clone(), &hf.uri());
    *s.engine.stalled.lock().unwrap() = true;
    let id = acquire::create(&state, &request(), acquire::Origin::Manual)
        .await
        .unwrap()
        .id;
    let job = settle(&state, id).await;
    assert_eq!(job.state, "failed");
    let error = job.error.unwrap();
    assert!(error.contains("HF_TOKEN"), "{error}");
    assert!(
        !s.volume
            .path()
            .join("nunatak/incoming")
            .join(id.to_string())
            .exists()
    );
}

#[tokio::test]
async fn a_file_from_hugging_face_that_does_not_match_fails() {
    let s = setup(1 << 30, content(), &listed_ok()).await;
    let wrong: Vec<(&str, &[u8])> = vec![
        ("config.json", b"{\"a\": 2}" as &[u8]),
        ("weights.bin", &[7u8; 5000]),
    ];
    let hf = hugging_face(&wrong, 200).await;
    let state = with_fallback(s.state.clone(), &hf.uri());
    *s.engine.stalled.lock().unwrap() = true;
    let id = acquire::create(&state, &request(), acquire::Origin::Manual)
        .await
        .unwrap()
        .id;
    let job = settle(&state, id).await;
    assert_eq!(job.state, "failed");
    assert!(job.error.unwrap().contains("SHA-256"));
}

// Client downloads

#[tokio::test]
async fn download_tokens_serve_files_with_ranges_until_revoked() {
    let s = setup(1_000_000, content(), &listed_ok()).await;
    let job = acquire::create(&s.state, &request(), acquire::Origin::Manual)
        .await
        .unwrap();
    assert_eq!(settle(&s.state, job.id).await.state, "succeeded");
    let torrent_id = scalar(&s.state, "SELECT torrent_id FROM placement").await;

    let web = tempfile::tempdir().unwrap();
    std::fs::write(web.path().join("index.html"), "x").unwrap();
    let session = nunatakd::auth::create_session(&s.state.pool).await.unwrap();
    let app = nunatakd::router(web.path(), s.state.clone());
    let admin = |method: &str, uri: &str, body: Option<serde_json::Value>| {
        let req = Request::builder()
            .method(method)
            .uri(uri)
            .header(
                "cookie",
                format!("{}={}", nunatakd::auth::SESSION_COOKIE, session.token),
            )
            .header("x-csrf-token", &session.csrf_token)
            .header("content-type", "application/json");
        let body = body.map_or_else(Body::empty, |b| Body::from(b.to_string()));
        app.clone().oneshot(req.body(body).unwrap())
    };
    let public = |uri: &str, range: Option<&str>| {
        let mut req = Request::builder().uri(uri).header("host", "nas.example");
        if let Some(r) = range {
            req = req.header("range", r);
        }
        app.clone().oneshot(req.body(Body::empty()).unwrap())
    };
    let bytes = |r: axum::response::Response| async move {
        r.into_body().collect().await.unwrap().to_bytes().to_vec()
    };

    // Not for anonymous callers.
    let r = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/v1/downloads/tokens")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::UNAUTHORIZED);

    let r = admin(
        "POST",
        "/api/v1/downloads/tokens",
        Some(serde_json::json!({"torrent_id": torrent_id, "prefix": "../x"})),
    )
    .await
    .unwrap();
    assert_eq!(r.status(), StatusCode::BAD_REQUEST);

    let r = admin(
        "POST",
        "/api/v1/downloads/tokens",
        Some(serde_json::json!({"torrent_id": torrent_id, "expires_hours": 2})),
    )
    .await
    .unwrap();
    assert_eq!(r.status(), StatusCode::CREATED);
    let created: serde_json::Value = serde_json::from_slice(&bytes(r).await).unwrap();
    assert_eq!(created["files"], 2);
    assert_eq!(created["bytes"], 5008);
    let token = created["token"].as_str().unwrap().to_owned();
    // Only a hash is stored.
    let stored: String = sqlx::query_scalar("SELECT token_hash FROM download_token")
        .fetch_one(&s.state.pool)
        .await
        .unwrap();
    assert_ne!(stored, token);

    let r = public(&format!("/dl/{token}/manifest.txt"), None)
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::OK);
    let manifest = String::from_utf8(bytes(r).await).unwrap();
    assert!(
        manifest.contains(&format!(
            "http://nas.example/dl/{token}/files/weights.bin\n  out=weights.bin\n  checksum=sha-256={}",
            sha(&[7u8; 5000])
        )),
        "{manifest}"
    );

    let url = format!("/dl/{token}/files/weights.bin");
    let r = public(&url, None).await.unwrap();
    assert_eq!(r.status(), StatusCode::OK);
    assert!(r.headers().contains_key("etag"));
    assert!(
        r.headers()["content-disposition"]
            .to_str()
            .unwrap()
            .contains("weights.bin")
    );
    assert_eq!(bytes(r).await, vec![7u8; 5000]);
    let r = public(&url, Some("bytes=4990-")).await.unwrap();
    assert_eq!(r.status(), StatusCode::PARTIAL_CONTENT);
    assert_eq!(bytes(r).await.len(), 10);

    // The whole selection as one ZIP, of the length it announces.
    assert_eq!(created["zip"], format!("/dl/{token}/archive.zip"));
    let r = public(&format!("/dl/{token}/archive.zip"), None)
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::OK);
    assert_eq!(r.headers()["content-type"], "application/zip");
    let length: usize = r.headers()["content-length"]
        .to_str()
        .unwrap()
        .parse()
        .unwrap();
    let zip = bytes(r).await;
    assert_eq!(zip.len(), length);
    assert_eq!(&zip[..4], b"PK\x03\x04");
    assert_eq!(&zip[zip.len() - 22..zip.len() - 18], b"PK\x05\x06");

    let r = public(&format!("/dl/{token}/files/../../etc/passwd"), None)
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::NOT_FOUND);
    let r = public(&format!("/dl/{}/manifest.txt", "0".repeat(64)), None)
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::NOT_FOUND);

    // A folder-scoped token sees only that folder.
    let r = admin(
        "POST",
        "/api/v1/downloads/tokens",
        Some(serde_json::json!({"torrent_id": torrent_id, "prefix": "onnx"})),
    )
    .await
    .unwrap();
    assert_eq!(r.status(), StatusCode::NOT_FOUND, "no files in that folder");

    let r = admin("GET", &format!("/api/v1/torrents/{torrent_id}/files"), None)
        .await
        .unwrap();
    let listed: serde_json::Value = serde_json::from_slice(&bytes(r).await).unwrap();
    assert_eq!(listed[1]["path"], "weights.bin");
    assert_eq!(listed[1]["size"], 5000);

    let r = admin("GET", "/api/v1/downloads/tokens", None)
        .await
        .unwrap();
    let list: serde_json::Value = serde_json::from_slice(&bytes(r).await).unwrap();
    assert_eq!(list[0]["active"], true);
    assert_eq!(list[0]["label"], format!("org/model@{}", "a".repeat(40)));
    assert!(list[0].get("token").is_none());

    let id = created["id"].as_i64().unwrap();
    let r = admin("DELETE", &format!("/api/v1/downloads/tokens/{id}"), None)
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::NO_CONTENT);
    let r = public(&url, None).await.unwrap();
    assert_eq!(r.status(), StatusCode::NOT_FOUND);
}

// Pirate Face magnet index

const ECHO_V1: &str = "e9849e8df34de6d2638b8bf726b5ea644de09c70";
const ECHO_V2: &str = "54301c7759df0928134bbdfb286f276e3cc4967b3272b95be9b047b44ef47ee4";
const INDEX_V2: &str = "3333333333333333333333333333333333333333333333333333333333333333";

#[tokio::test]
async fn the_pirate_face_index_is_seeded_and_adds_listings_fetched_on_demand() {
    use nunatakd::providers::{pirateface, pirateface_index};
    use wiremock::matchers::{method, path, query_param};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    let server = MockServer::start().await;
    let host = "127.0.0.1";
    let ws = |repo: &str, rev: &str| {
        format!(
            "ws=http%3A%2F%2F{host}%3A{}%2Fapi%2Fws%2F{}%2F{rev}%2F",
            server.address().port(),
            repo.replace('/', "%2F")
        )
    };
    let gone = "4".repeat(40);
    let week1 = format!(
        "magnet:?xt=urn:btih:{ECHO_V1}&xt=urn:btmh:1220{ECHO_V2}&{}\nmagnet:?xt=urn:btih:{gone}&{}\n",
        ws(
            "chaoyinshe/EchoVLM",
            "8ddaef2a496f37034b61cb979d47760dfc76f9da"
        ),
        ws("org/old", &"5".repeat(40)),
    );
    let removed = format!("{gone}\n");
    let shards = vec![
        ("magnet-index/LICENSE".to_owned(), b"license".to_vec()),
        (
            "magnet-index/shards/2026-11-09.txt".to_owned(),
            week1.clone().into_bytes(),
        ),
        (
            "magnet-index/shards/removed-2026-11-16.txt".to_owned(),
            removed.clone().into_bytes(),
        ),
    ];
    let detail = serde_json::json!({
        "repoId": "pirateface/magnet-index",
        "revision": "f".repeat(40),
        "magnet": format!("magnet:?xt=urn:btmh:1220{INDEX_V2}&xt=urn:btih:{}", "6".repeat(40)),
        "files": [
            {"path": "shards/2026-11-09.txt", "sha256": sha(week1.as_bytes())},
            {"path": "shards/removed-2026-11-16.txt", "sha256": sha(removed.as_bytes())},
        ],
    });
    Mock::given(method("GET"))
        .and(path("/api/torrents"))
        .and(query_param("repo", "pirateface/magnet-index"))
        .respond_with(ResponseTemplate::new(200).set_body_json(detail))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/api/torrents"))
        .and(query_param("repo", "chaoyinshe/EchoVLM"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_string(include_str!("../fixtures/pirateface/echovlm.json")),
        )
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path(format!("/api/torrents/{ECHO_V1}.torrent")))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_bytes(include_bytes!("../fixtures/pirateface/echovlm.torrent").to_vec()),
        )
        .expect(1)
        .mount(&server)
        .await;

    let volume = tempfile::tempdir().unwrap();
    let specs = vec![VolumeSpec {
        name: "main".into(),
        path: volume.path().to_path_buf(),
        roles: vec![Role::Download, Role::Archive],
        budget: 1 << 40,
    }];
    let pool = db::open_in_memory().await.unwrap();
    nunatakd::storage::ledger::sync_volumes(&pool, &specs)
        .await
        .unwrap();
    let engine = FakeEngine::new(shards);
    let client = pirateface::Client::new(&server.uri())
        .unwrap()
        .with_request_gap(Duration::ZERO);
    let state = AppState::new(pool, specs)
        .with_torrent_engine(engine.clone())
        .with_jobs(jobs::Runner::new(Duration::from_millis(20)))
        .with_pirateface(client.clone());
    let provider = store::ensure_provider(&state.pool, "pirateface", "pirateface")
        .await
        .unwrap();
    // A listing the site took down, already in the catalog from the feed.
    sqlx::query(
        "INSERT INTO snapshot (id, repo_type, repo_id, revision) VALUES (90, 'model', 'org/older', NULL)",
    )
    .execute(&state.pool)
    .await
    .unwrap();
    let l: i64 = sqlx::query_scalar(
        "INSERT INTO listing (provider_id, snapshot_id, external_id, ready) VALUES (?1, 90, 'x', 1) RETURNING id",
    )
    .bind(provider)
    .fetch_one(&state.pool)
    .await
    .unwrap();
    sqlx::query("INSERT INTO torrent (listing_id, infohash_v1) VALUES (?1, ?2)")
        .bind(l)
        .bind(&gone)
        .execute(&state.pool)
        .await
        .unwrap();

    let dir = tempfile::tempdir().unwrap();
    let stats = pirateface_index::sync_once(
        &state,
        &client,
        host,
        dir.path(),
        Duration::from_millis(10),
        Duration::from_secs(5),
    )
    .await
    .unwrap();
    assert_eq!((stats.entries, stats.added, stats.removed), (1, 1, 1));
    assert_eq!(
        scalar(
            &state,
            "SELECT stale_count FROM listing WHERE external_id = 'x'"
        )
        .await,
        1
    );
    // The index keeps seeding and survives a reconcile.
    acquire::reconcile(&state).await.unwrap();
    assert!(engine.torrents.lock().unwrap().contains_key(INDEX_V2));
    assert_eq!(
        scalar(
            &state,
            "SELECT count(*) FROM system_torrent WHERE build = '2026-11-16'"
        )
        .await,
        1
    );

    // The new listing has no details until someone asks for it.
    let ready: bool = sqlx::query_scalar("SELECT ready FROM listing WHERE external_id = ?1")
        .bind(ECHO_V2)
        .fetch_one(&state.pool)
        .await
        .unwrap();
    assert!(!ready);
    let req: acquire::AcquireRequest = serde_json::from_value(serde_json::json!({
        "provider": "pirateface",
        "external_id": ECHO_V2,
    }))
    .unwrap();
    let job = acquire::create(&state, &req, acquire::Origin::Manual)
        .await
        .unwrap();
    jobs::cancel(&state, job.id).await.unwrap();
    assert_eq!(
        scalar(
            &state,
            "SELECT file_count FROM listing WHERE external_id = '54301c7759df0928134bbdfb286f276e3cc4967b3272b95be9b047b44ef47ee4'"
        )
        .await,
        17
    );
}

#[tokio::test]
async fn a_second_torrent_of_the_same_files_reuses_them_without_copying() {
    let s = setup(1_000_000, content(), &listed_ok()).await;
    let job = acquire::create(&s.state, &request(), acquire::Origin::Manual)
        .await
        .unwrap();
    assert_eq!(settle(&s.state, job.id).await.state, "succeeded");

    // OpenFace lists the same revision with its own torrent.
    let v2b = "3".repeat(64);
    let provider = store::ensure_provider(&s.state.pool, "openface", "openface")
        .await
        .unwrap();
    let item = CatalogItem {
        external_id: "org/model@v1".into(),
        repo_type: RepoType::Model,
        repo_id: "org/model".into(),
        revision: Some("a".repeat(40)),
        license: Some("mit".into()),
        subset: None,
        size_bytes: Some(listed_ok().iter().map(|(_, d)| d.len() as u64).sum()),
        files: listed_ok()
            .iter()
            .map(|(p, d)| FileEntry {
                path: (*p).into(),
                size: d.len() as u64,
                sha256: Some(sha(d)),
                pieces_root: None,
                format: None,
            })
            .collect(),
        torrent: Some(TorrentRef {
            infohash_v1: Some("4".repeat(40)),
            infohash_v2: Some(v2b.clone()),
            name: Some("model".into()),
            piece_length: Some(16384),
            magnet: None,
            webseeds: vec![],
        }),
        tier: Some(0),
        health: None,
        seeders: Some(0),
        leechers: None,
        slice_min_seeders: None,
        verified_witnesses: None,
        security_status: Some("safe".into()),
        ready: true,
        provider_updated_at: None,
        raw_json: None,
    };
    store::apply_listings(&s.state.pool, provider, &[item])
        .await
        .unwrap();

    // Nobody seeds it: only files already on disk can complete it.
    *s.engine.stalled.lock().unwrap() = true;
    let req: acquire::AcquireRequest = serde_json::from_value(serde_json::json!({
        "provider": "openface",
        "external_id": "org/model@v1",
    }))
    .unwrap();
    let job = acquire::create(&s.state, &req, acquire::Origin::Manual)
        .await
        .unwrap();
    let job = settle(&s.state, job.id).await;
    assert_eq!(job.state, "succeeded", "{job:?}");
    let progress = job.progress.unwrap();
    assert_eq!(progress["linked_files"], 2);
    assert_eq!(progress["linked_bytes"], 5008);
    // Added in seed mode: every file was in place.
    let adds = s.engine.adds.lock().unwrap().clone();
    assert!(adds.contains(&(v2b.clone(), true)), "{adds:?}");

    // One copy on disk, two torrents seeding it.
    use std::os::unix::fs::MetadataExt;
    let torrents = s.volume.path().join("nunatak/torrents");
    let a = std::fs::metadata(torrents.join(V2).join("model/weights.bin")).unwrap();
    let b = std::fs::metadata(torrents.join(&v2b).join("model/weights.bin")).unwrap();
    assert_eq!(a.ino(), b.ino());
    assert_eq!(a.nlink(), 2);
}

#[tokio::test]
async fn re_verification_finds_a_damaged_file_and_has_it_fetched_again() {
    let s = setup(1_000_000, content(), &listed_ok()).await;
    let job = acquire::create(&s.state, &request(), acquire::Origin::Manual)
        .await
        .unwrap();
    assert_eq!(settle(&s.state, job.id).await.state, "succeeded");
    let settings = nunatakd::scrub::Settings::default();

    // Nothing wrong: a pass checks at least one file and changes nothing.
    let r = nunatakd::scrub::run_once(&s.state, &settings)
        .await
        .unwrap();
    assert!(r.checked >= 1 && r.corrupt == 0, "{r:?}");

    // Damage the weights. A full cycle in one pass reads everything.
    let weights = s
        .volume
        .path()
        .join("nunatak/torrents")
        .join(V2)
        .join("model/weights.bin");
    std::fs::write(&weights, vec![9u8; 5000]).unwrap();
    let all = nunatakd::scrub::Settings {
        cycle_days: 1,
        every_minutes: 24 * 60,
        ..settings
    };
    let r = nunatakd::scrub::run_once(&s.state, &all).await.unwrap();
    assert_eq!((r.checked, r.corrupt), (2, 1), "{r:?}");
    assert_eq!(*s.engine.rechecks.lock().unwrap(), vec![V2.to_owned()]);
    assert_eq!(
        scalar(
            &s.state,
            "SELECT count(*) FROM audit_log WHERE action = 'verify.corrupt'"
        )
        .await,
        1
    );

    // The engine fetched the pieces again: the next pass checks the corrupt
    // file first and marks it verified.
    let one = nunatakd::scrub::Settings {
        cycle_days: 10_000,
        ..settings
    };
    let r = nunatakd::scrub::run_once(&s.state, &one).await.unwrap();
    assert_eq!((r.checked, r.repaired), (1, 1), "{r:?}");
    assert_eq!(
        scalar(
            &s.state,
            "SELECT count(*) FROM replica WHERE state = 'verified'"
        )
        .await,
        2
    );

    // An unmounted volume is skipped, not reported as corrupt.
    std::fs::remove_dir_all(s.volume.path().join("nunatak")).unwrap();
    let r = nunatakd::scrub::run_once(&s.state, &all).await.unwrap();
    assert_eq!((r.checked, r.corrupt, r.skipped), (0, 0, 2), "{r:?}");
}

// Hugging Face add

#[tokio::test]
async fn a_hugging_face_repository_is_downloaded_made_into_a_torrent_and_seeded() {
    use sha1::Digest as _;
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, ResponseTemplate};
    let s = setup(1 << 30, content(), &listed_ok()).await;
    let hf = hugging_face(&listed_ok(), 200).await;
    let commit = "a".repeat(40);
    Mock::given(method("GET"))
        .and(path("/api/models/org/model/revision/main"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"sha": commit})))
        .mount(&hf)
        .await;
    let config = b"{\"a\": 1}";
    let mut git = sha1::Sha1::new();
    git.update(format!("blob {}\0", config.len()).as_bytes());
    git.update(config);
    let oid: String = git.finalize().iter().map(|b| format!("{b:02x}")).collect();
    Mock::given(method("GET"))
        .and(path(format!("/api/models/org/model/tree/{commit}")))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([
            {"type": "file", "path": "config.json", "size": config.len(), "oid": oid},
            {"type": "file", "path": "weights.bin", "size": 130, "oid": "b".repeat(40),
             "lfs": {"oid": sha(&[7u8; 5000]), "size": 5000}},
        ])))
        .mount(&hf)
        .await;
    let state = with_fallback(s.state.clone(), &hf.uri());
    // The fake engine only finds what is on disk.
    *s.engine.stalled.lock().unwrap() = true;

    let req: nunatakd::jobs::hfadd::HfAddRequest =
        serde_json::from_value(serde_json::json!({"repo_id": "org/model"})).unwrap();
    let job = nunatakd::jobs::hfadd::create(&state, &req).await.unwrap();
    let job = settle(&state, job.id).await;
    assert_eq!(job.state, "succeeded", "{:?}", job.error);
    let handed = job.progress.unwrap()["acquire_job"].as_i64().unwrap();
    let acquired = settle(&state, handed).await;
    assert_eq!(acquired.state, "succeeded", "{:?}", acquired.error);
    assert_eq!(acquired.progress.unwrap()["files_verified"], 2);

    let weights = s
        .volume
        .path()
        .join("nunatak/torrents")
        .join(MADE)
        .join("model/weights.bin");
    assert_eq!(std::fs::read(weights).unwrap(), vec![7u8; 5000]);
    assert!(
        !s.volume
            .path()
            .join("nunatak/incoming")
            .join(job.id.to_string())
            .exists()
    );
    assert_eq!(
        scalar(
            &state,
            "SELECT count(*) FROM torrent WHERE metainfo IS NOT NULL"
        )
        .await,
        1
    );
    assert_eq!(scalar(&state, "SELECT count(*) FROM reservation").await, 0);
    let adds = s.engine.adds.lock().unwrap().clone();
    assert_eq!(adds, vec![(MADE.to_owned(), false)]);

    // The same commit again is refused.
    assert!(matches!(
        nunatakd::jobs::hfadd::create(&state, &req).await,
        Err(nunatakd::jobs::hfadd::HfAddError::Held)
    ));
}

// Backpressure

#[tokio::test]
async fn a_full_download_volume_holds_new_downloads_until_the_archive_catches_up() {
    use nunatakd::storage::{ledger, pressure};
    let s = setup_with(100_000, Some(1_000_000), content(), &listed_ok()).await;
    let settings = pressure::Settings::default();
    // The download volume is 90% full of data waiting to move.
    ledger::record_usage(&s.state.pool, "main", 90_000)
        .await
        .unwrap();
    pressure::check_once(&s.state, &settings).await.unwrap();
    assert_eq!(s.state.pressure.borrow().volumes, vec!["main"]);

    let id = acquire::create(&s.state, &request(), acquire::Origin::Manual)
        .await
        .unwrap()
        .id;
    let mut note = String::new();
    for _ in 0..200 {
        let job = jobs::get(&s.state.pool, id).await.unwrap();
        if let Some(e) = job.error {
            note = e;
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(note.contains("waiting for migrations"), "{note}");
    assert!(s.engine.adds.lock().unwrap().is_empty());

    // Migrations freed the space: below the low-water mark, work resumes.
    ledger::record_usage(&s.state.pool, "main", 10_000)
        .await
        .unwrap();
    pressure::check_once(&s.state, &settings).await.unwrap();
    assert!(s.state.pressure.borrow().volumes.is_empty());
    let job = settle(&s.state, id).await;
    assert_eq!(job.state, "succeeded", "{:?}", job.error);
}

/// Four 300-byte files, so a 1000-byte download volume (high water 800)
/// holds two at a time.
fn four_parts() -> Vec<(String, Vec<u8>)> {
    (0..4u8)
        .map(|i| (format!("model/part{i}.bin"), vec![i + 1; 300]))
        .collect()
}

#[tokio::test]
async fn a_torrent_larger_than_the_download_volume_rolls_onto_the_archive() {
    let parts = four_parts();
    let listed: Vec<(String, Vec<u8>)> = parts
        .iter()
        .map(|(p, d)| (p.trim_start_matches("model/").to_owned(), d.clone()))
        .collect();
    let listed: Vec<(&str, &[u8])> = listed
        .iter()
        .map(|(p, d)| (p.as_str(), d.as_slice()))
        .collect();
    let s = setup_with(1000, Some(1_000_000), parts.clone(), &listed).await;
    let job = acquire::create(&s.state, &request(), acquire::Origin::Manual)
        .await
        .unwrap();
    let job = settle(&s.state, job.id).await;
    assert_eq!(job.state, "succeeded", "{job:?}");
    let progress = job.progress.unwrap();
    assert_eq!(progress["rolling"], true);
    assert_eq!(progress["files_moved"], 4);
    assert_eq!(progress["files_verified"], 4);

    // Every file is on the archive, none on the download volume.
    let archive = s.archive.as_ref().unwrap().path();
    for (path, data) in &parts {
        let at = archive.join("nunatak/torrents").join(V2).join(path);
        assert_eq!(&std::fs::read(&at).unwrap(), data, "{}", at.display());
    }
    assert!(!s.volume.path().join("nunatak/torrents").join(V2).exists());
    let held = acquire::held(&s.state).await.unwrap();
    assert_eq!(held[0].volume, "bulk");
    assert_eq!(held[0].state.as_deref(), Some("seeding"));
    assert_eq!(
        scalar(&s.state, "SELECT count(*) FROM reservation").await,
        0
    );
    assert_eq!(
        scalar(
            &s.state,
            "SELECT count(*) FROM replica r JOIN volume v ON v.id = r.volume_id
             WHERE v.name = 'bulk' AND r.state = 'verified'"
        )
        .await,
        4
    );
    assert_eq!(
        scalar(
            &s.state,
            "SELECT used_bytes FROM volume WHERE name = 'bulk'"
        )
        .await,
        1200
    );
    // Files open in turn: two at first, as many as fit below high water.
    let sets = s.engine.priority_sets.lock().unwrap().clone();
    assert!(
        sets.iter()
            .any(|set| set.iter().filter(|&&p| p > 0).count() == 2),
        "{sets:?}"
    );
    // Four moves by absolute path, then each named relative to the archive
    // folder again.
    let renames = s.engine.renames.lock().unwrap().clone();
    assert_eq!(renames.iter().filter(|p| p.starts_with('/')).count(), 4);
    assert_eq!(renames.len(), 8);
    // Already on the archive: nothing to move afterwards.
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(
        scalar(&s.state, "SELECT count(*) FROM job WHERE kind = 'migrate'").await,
        0
    );
}

#[tokio::test]
async fn a_file_too_large_to_stage_downloads_straight_onto_the_archive() {
    let s = setup_with(1000, Some(1_000_000), content(), &listed_ok()).await;
    let job = acquire::create(&s.state, &request(), acquire::Origin::Manual)
        .await
        .unwrap();
    let job = settle(&s.state, job.id).await;
    assert_eq!(job.state, "succeeded", "{job:?}");
    let archive = s.archive.as_ref().unwrap().path();
    let weights = archive
        .join("nunatak/torrents")
        .join(V2)
        .join("model/weights.bin");
    assert_eq!(std::fs::read(weights).unwrap().len(), 5000);
    assert_eq!(acquire::held(&s.state).await.unwrap()[0].volume, "bulk");
}

#[tokio::test]
async fn a_selection_fetches_only_the_chosen_files() {
    let s = setup(1_000_000, content(), &listed_ok()).await;
    let req: acquire::AcquireRequest = serde_json::from_value(serde_json::json!({
        "provider": "pirateface",
        "external_id": "org/model@v1",
        "files": ["config.json"],
    }))
    .unwrap();
    let job = acquire::create(&s.state, &req, acquire::Origin::Manual)
        .await
        .unwrap();
    let job = settle(&s.state, job.id).await;
    assert_eq!(job.state, "succeeded", "{job:?}");
    let progress = job.progress.unwrap();
    assert_eq!(progress["files_total"], 1);
    assert_eq!(progress["files_verified"], 1);
    assert_eq!(progress["bytes_total"], 8);

    let dir = s
        .volume
        .path()
        .join("nunatak/torrents")
        .join(V2)
        .join("model");
    assert!(dir.join("config.json").exists());
    assert!(!dir.join("weights.bin").exists());
    assert_eq!(
        scalar(
            &s.state,
            "SELECT count(*) FROM torrent_file WHERE wanted = 0"
        )
        .await,
        1
    );
    assert_eq!(
        scalar(
            &s.state,
            "SELECT used_bytes FROM volume WHERE name = 'main'"
        )
        .await,
        8
    );
    let sets = s.engine.priority_sets.lock().unwrap().clone();
    assert_eq!(sets, vec![vec![4, 0]]);
    // Downloads only offer what is there.
    let id = acquire::held(&s.state).await.unwrap()[0].torrent_id;
    let files = nunatakd::downloads::files(
        &s.state,
        &nunatakd::downloads::Scope {
            torrent_id: id,
            prefix: String::new(),
        },
    )
    .await
    .unwrap();
    assert_eq!(files.len(), 1);
}

#[tokio::test]
async fn a_selection_that_matches_nothing_is_refused() {
    let s = setup(1_000_000, content(), &listed_ok()).await;
    let req: acquire::AcquireRequest = serde_json::from_value(serde_json::json!({
        "provider": "pirateface",
        "external_id": "org/model@v1",
        "files": ["nothing-here/"],
    }))
    .unwrap();
    let job = acquire::create(&s.state, &req, acquire::Origin::Manual)
        .await
        .unwrap();
    let job = settle(&s.state, job.id).await;
    assert_eq!(job.state, "failed");
    assert!(job.error.unwrap().contains("matches no file"));
    let bad: Result<acquire::AcquireRequest, _> = serde_json::from_value(serde_json::json!({
        "provider": "pirateface",
        "external_id": "org/model@v1",
        "files": ["../x"],
    }));
    let err = acquire::create(&s.state, &bad.unwrap(), acquire::Origin::Manual)
        .await
        .unwrap_err();
    assert!(matches!(err, acquire::AcquireError::BadSelection(_)));
}

#[tokio::test]
async fn a_check_on_request_finds_a_damaged_file_and_the_next_passes() {
    use nunatakd::jobs::verify;
    let s = setup(1_000_000, content(), &listed_ok()).await;
    let job = acquire::create(&s.state, &request(), acquire::Origin::Manual)
        .await
        .unwrap();
    assert_eq!(settle(&s.state, job.id).await.state, "succeeded");
    let torrent = acquire::held(&s.state).await.unwrap()[0].torrent_id;

    // Damage one file: the check fails and asks the engine to recheck,
    // which (in the fake) writes the good bytes back.
    let weights = s
        .volume
        .path()
        .join("nunatak/torrents")
        .join(V2)
        .join("model/weights.bin");
    std::fs::write(&weights, vec![0u8; 5000]).unwrap();
    let id = verify::queue(&s.state, torrent).await.unwrap();
    let job = settle(&s.state, id).await;
    assert_eq!(job.state, "failed", "{job:?}");
    assert!(job.error.unwrap().contains("1 of 2 files did not match"));
    assert_eq!(s.engine.rechecks.lock().unwrap().len(), 1);

    let again = verify::queue_all(&s.state).await.unwrap();
    assert_eq!(again, 1);
    tokio::time::sleep(Duration::from_millis(50)).await;
    let list = jobs::list(&s.state.pool, &Default::default())
        .await
        .unwrap();
    let latest = list.iter().find(|j| j.kind == "verify").unwrap();
    let latest = settle(&s.state, latest.id).await;
    assert_eq!(latest.state, "succeeded", "{latest:?}");
    assert_eq!(
        scalar(
            &s.state,
            "SELECT count(*) FROM replica WHERE state = 'verified'"
        )
        .await,
        2
    );
    assert!(matches!(
        verify::queue(&s.state, 999).await,
        Err(verify::QueueError::NotHeld(999))
    ));
}

#[tokio::test]
async fn a_move_on_request_checks_the_target_volume() {
    use nunatakd::jobs::migrate::{self, RequestError};
    let s = setup_with(1_000_000, Some(1_000_000), content(), &listed_ok()).await;
    let job = acquire::create(&s.state, &request(), acquire::Origin::Manual)
        .await
        .unwrap();
    assert_eq!(settle(&s.state, job.id).await.state, "succeeded");
    // Wait for the automatic move to the archive.
    for _ in 0..200 {
        if acquire::held(&s.state).await.unwrap()[0].volume == "bulk" {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let torrent = acquire::held(&s.state).await.unwrap()[0].torrent_id;
    assert!(matches!(
        migrate::request(&s.state, torrent, Some("main")).await,
        Err(RequestError::BadVolume(m)) if m.contains("does not take archived data")
    ));
    assert!(matches!(
        migrate::request(&s.state, torrent, Some("bulk")).await,
        Err(RequestError::BadVolume(m)) if m.contains("already on bulk")
    ));
    assert!(matches!(
        migrate::request(&s.state, torrent, None).await,
        Err(RequestError::BadVolume(_))
    ));
    assert!(matches!(
        migrate::request(&s.state, torrent, Some("nope")).await,
        Err(RequestError::BadVolume(_))
    ));
}

#[tokio::test]
async fn an_engine_rebuild_adds_every_seeding_torrent_back() {
    let s = setup(1_000_000, content(), &listed_ok()).await;
    let job = acquire::create(&s.state, &request(), acquire::Origin::Manual)
        .await
        .unwrap();
    assert_eq!(settle(&s.state, job.id).await.state, "succeeded");
    let adds_before = s.engine.adds.lock().unwrap().len();
    let r = acquire::rebuild(&s.state, true).await.unwrap();
    assert_eq!(r.torrents, 1);
    assert_eq!(r.rechecked, 1);
    let adds = s.engine.adds.lock().unwrap().clone();
    assert_eq!(adds.len(), adds_before + 1);
    assert_eq!(adds.last().unwrap(), &(V2.to_owned(), true));
    assert_eq!(s.engine.rechecks.lock().unwrap().len(), 1);
    assert_eq!(
        scalar(
            &s.state,
            "SELECT count(*) FROM audit_log WHERE action = 'engine.rebuild'"
        )
        .await,
        1
    );
}

// Manual adds

fn import(body: serde_json::Value) -> nunatakd::jobs::import::ImportRequest {
    serde_json::from_value(body).unwrap()
}

#[tokio::test]
async fn a_magnet_no_catalog_lists_is_looked_up_then_downloaded() {
    let s = setup(1_000_000, content(), &listed_ok()).await;
    let hash = "4".repeat(40);
    let job = nunatakd::jobs::import::create(
        &s.state,
        &import(serde_json::json!({ "magnet": format!("magnet:?xt=urn:btih:{hash}&dn=x") })),
    )
    .await
    .unwrap();
    assert_eq!(job.kind, "import");
    let job = settle(&s.state, job.id).await;
    assert_eq!(job.state, "succeeded", "{:?}", job.error);
    let handed = job.progress.unwrap()["acquire_job"].as_i64().unwrap();
    let acquired = settle(&s.state, handed).await;
    assert_eq!(acquired.state, "succeeded", "{:?}", acquired.error);
    // Listed without hashes: the engine's piece check is all there is.
    assert_eq!(acquired.progress.unwrap()["files_unverified"], 2);
    let row = sqlx::query(
        "SELECT s.repo_id, l.size_bytes FROM listing l JOIN provider p ON p.id = l.provider_id
         JOIN snapshot s ON s.id = l.snapshot_id WHERE p.name = 'manual'",
    )
    .fetch_one(&s.state.pool)
    .await
    .unwrap();
    assert_eq!(row.get::<String, _>(0), "manual/model");
    assert_eq!(row.get::<i64, _>(1), 5008);
    // Added once for the metadata, once to download.
    let adds = s.engine.adds.lock().unwrap().clone();
    assert_eq!(adds.len(), 2);
    let weights = s
        .volume
        .path()
        .join("nunatak/torrents")
        .join(&hash)
        .join("model/weights.bin");
    assert_eq!(std::fs::read(weights).unwrap().len(), 5000);
}

#[tokio::test]
async fn a_magnet_a_catalog_lists_uses_that_listing() {
    let s = setup(1_000_000, content(), &listed_ok()).await;
    let job =
        nunatakd::jobs::import::create(&s.state, &import(serde_json::json!({ "magnet": V1 })))
            .await
            .unwrap();
    assert_eq!(job.kind, "acquire");
    let job = settle(&s.state, job.id).await;
    assert_eq!(job.state, "succeeded", "{:?}", job.error);
    assert_eq!(job.progress.unwrap()["files_verified"], 2);
}

#[tokio::test]
async fn a_torrent_file_is_listed_and_downloaded() {
    use base64::Engine as _;
    let s = setup(1_000_000, content(), &listed_ok()).await;
    let info = "d5:filesld6:lengthi8e4:pathl11:config.jsoneed6:lengthi5000e4:pathl11:weights.bineee4:name5:model12:piece lengthi16384e6:pieces0:e";
    let torrent = format!("d4:info{info}e");
    let data = base64::engine::general_purpose::STANDARD.encode(&torrent);
    let req = import(serde_json::json!({ "torrent": data, "files": ["weights.bin"] }));
    let job = nunatakd::jobs::import::create(&s.state, &req)
        .await
        .unwrap();
    assert_eq!(job.kind, "acquire");
    let job = settle(&s.state, job.id).await;
    assert_eq!(job.state, "succeeded", "{:?}", job.error);
    assert_eq!(
        s.engine.priority_sets.lock().unwrap().clone(),
        vec![vec![0, 4]]
    );
    assert_eq!(
        scalar(
            &s.state,
            "SELECT count(*) FROM torrent WHERE metainfo IS NOT NULL"
        )
        .await,
        1
    );
    // The same file again is refused.
    assert!(matches!(
        nunatakd::jobs::import::create(&s.state, &req).await,
        Err(nunatakd::jobs::import::ImportError::Acquire(
            acquire::AcquireError::Held
        ))
    ));
    let bad = import(serde_json::json!({ "torrent": "bm90IGEgdG9ycmVudA==" }));
    assert!(matches!(
        nunatakd::jobs::import::create(&s.state, &bad).await,
        Err(nunatakd::jobs::import::ImportError::Bad(_))
    ));
}

#[tokio::test]
async fn files_on_a_volume_are_made_into_a_torrent_and_seeded_in_place() {
    let s = setup(1_000_000, content(), &listed_ok()).await;
    *s.engine.stalled.lock().unwrap() = true;
    let folder = s.volume.path().join("drop/model");
    std::fs::create_dir_all(&folder).unwrap();
    std::fs::write(folder.join("config.json"), b"{\"a\": 1}").unwrap();
    std::fs::write(folder.join("weights.bin"), vec![7u8; 5000]).unwrap();

    for (body, why) in [
        (
            serde_json::json!({"volume": "main", "path": "../x"}),
            "leaves the volume",
        ),
        (
            serde_json::json!({"volume": "main", "path": "nunatak/torrents"}),
            "own folder",
        ),
        (
            serde_json::json!({"volume": "nope", "path": "drop"}),
            "no such volume",
        ),
        (
            serde_json::json!({"volume": "main", "path": "drop/none"}),
            "missing",
        ),
        (
            serde_json::json!({"volume": "main", "path": "drop", "magnet": V1}),
            "two sources",
        ),
    ] {
        assert!(
            matches!(
                nunatakd::jobs::import::create(&s.state, &import(body)).await,
                Err(nunatakd::jobs::import::ImportError::Bad(_))
            ),
            "{why}"
        );
    }

    let req = import(serde_json::json!({"volume": "main", "path": "drop/model"}));
    let job = nunatakd::jobs::import::create(&s.state, &req)
        .await
        .unwrap();
    let job = settle(&s.state, job.id).await;
    assert_eq!(job.state, "succeeded", "{:?}", job.error);
    let handed = job.progress.unwrap()["acquire_job"].as_i64().unwrap();
    let acquired = settle(&s.state, handed).await;
    assert_eq!(acquired.state, "succeeded", "{:?}", acquired.error);
    assert_eq!(acquired.progress.unwrap()["files_verified"], 2);

    // Linked, not moved: the originals stay.
    let placed = s
        .volume
        .path()
        .join("nunatak/torrents")
        .join(MADE)
        .join("model/weights.bin");
    assert_eq!(std::fs::read(&placed).unwrap(), vec![7u8; 5000]);
    assert!(folder.join("weights.bin").exists());
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt as _;
        assert_eq!(
            std::fs::metadata(&placed).unwrap().ino(),
            std::fs::metadata(folder.join("weights.bin")).unwrap().ino()
        );
    }
}

#[tokio::test]
async fn uploads_add_up_across_engine_restarts_and_downloads_count_as_usage() {
    let s = setup(1_000_000, content(), &listed_ok()).await;
    let job = acquire::create(&s.state, &request(), acquire::Origin::Manual)
        .await
        .unwrap();
    assert_eq!(settle(&s.state, job.id).await.state, "succeeded");

    *s.engine.uploaded.lock().unwrap() = 5000;
    assert_eq!(
        nunatakd::stats::record_transfers(&s.state).await.unwrap(),
        1
    );
    // Reported again unchanged: nothing more is added.
    nunatakd::stats::record_transfers(&s.state).await.unwrap();
    // The engine restarted without its totals and counts from 0 again.
    *s.engine.uploaded.lock().unwrap() = 1000;
    nunatakd::stats::record_transfers(&s.state).await.unwrap();
    assert_eq!(
        scalar(&s.state, "SELECT uploaded_bytes FROM torrent").await,
        6000
    );

    let torrent_id = scalar(&s.state, "SELECT id FROM torrent").await;
    nunatakd::stats::record_served(&s.state.pool, torrent_id, 5000, true).await;
    nunatakd::stats::record_served(&s.state.pool, torrent_id, 100, false).await;
    assert_eq!(
        scalar(&s.state, "SELECT served_count FROM snapshot_usage").await,
        1
    );
    assert_eq!(
        scalar(&s.state, "SELECT served_bytes FROM snapshot_usage").await,
        5100
    );
    let held = nunatakd::planner::cleanup::held(&s.state.pool)
        .await
        .unwrap();
    assert!(held[0].signals.usage > 0.0);
}

#[tokio::test]
async fn the_seeding_tracker_goes_on_pirate_face_torrents() {
    let s = setup(1_000_000, content(), &listed_ok()).await;
    let job = acquire::create(&s.state, &request(), acquire::Origin::Manual)
        .await
        .unwrap();
    assert_eq!(settle(&s.state, job.id).await.state, "succeeded");
    let url = "http://seed.example:6970/k3y/announce";
    let sent = nunatakd::providers::pirateface_account::add_tracker_to_held(&s.state, url)
        .await
        .unwrap();
    assert_eq!(sent, 1);
    assert_eq!(
        s.engine.trackers.lock().unwrap().clone(),
        vec![(V2.to_owned(), url.to_owned())]
    );
}
