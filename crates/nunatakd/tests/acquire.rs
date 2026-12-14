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

struct FakeTorrent {
    save_path: PathBuf,
    complete: bool,
}

#[derive(Default)]
struct FakeEngine {
    files: Vec<(String, Vec<u8>)>,
    torrents: Mutex<HashMap<String, FakeTorrent>>,
    /// While true, added torrents stay at 0%.
    stalled: Mutex<bool>,
    adds: Mutex<Vec<(String, bool)>>,
    up: Mutex<bool>,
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
            if !t.complete {
                self.write_files(&t.save_path);
                t.complete = true;
            }
        }
    }

    fn total(&self) -> u64 {
        self.files.iter().map(|(_, d)| d.len() as u64).sum()
    }
}

fn name_from_magnet(uri: &str) -> String {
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
                    let Source::Magnet { uri } = add.source else {
                        panic!("expected a magnet")
                    };
                    let name = name_from_magnet(&uri);
                    self.adds
                        .lock()
                        .unwrap()
                        .push((name.clone(), add.seed_mode));
                    let save_path = PathBuf::from(&add.save_path);
                    let complete = !*self.stalled.lock().unwrap();
                    if complete {
                        self.write_files(&save_path);
                    }
                    self.torrents
                        .lock()
                        .unwrap()
                        .entry(name.clone())
                        .or_insert(FakeTorrent {
                            save_path,
                            complete,
                        });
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
                    if !self.torrents.lock().unwrap().contains_key(&torrent) {
                        return Err(EngineError::Refused("no such torrent".into()));
                    }
                    Response::Files {
                        files: self
                            .files
                            .iter()
                            .enumerate()
                            .map(|(i, (path, data))| FileInfo {
                                index: i as u32,
                                path: path.clone(),
                                size: data.len() as u64,
                                pad: false,
                            })
                            .collect(),
                    }
                }
                Command::Status => Response::Status {
                    torrents: self
                        .torrents
                        .lock()
                        .unwrap()
                        .iter()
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
                            total_wanted: self.total(),
                            total_wanted_done: if t.complete { self.total() } else { 0 },
                            download_rate: 0,
                            upload_rate: 0,
                            peers: 1,
                            seeds: 1,
                            swarm_seeds: None,
                            swarm_peers: None,
                            error: None,
                        })
                        .collect(),
                },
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
}

/// One volume with both roles, and one Pirate Face listing whose files are
/// `listed` (path inside the repository, data the provider hashed).
async fn setup(budget: u64, served: Vec<(String, Vec<u8>)>, listed: &[(&str, &[u8])]) -> Setup {
    let volume = tempfile::tempdir().unwrap();
    let specs = vec![VolumeSpec {
        name: "main".into(),
        path: volume.path().to_path_buf(),
        roles: vec![Role::Download, Role::Archive],
        budget,
    }];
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
    assert!(job.error.unwrap().contains("no download volume has room"));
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
