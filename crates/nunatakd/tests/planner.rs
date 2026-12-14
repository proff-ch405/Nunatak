//! The planner against a real database: dry run changes nothing, `on`
//! starts acquire jobs, and the limits hold across runs.

use std::time::Duration;

use nunatakd::catalog::store;
use nunatakd::catalog::{CatalogItem, FileEntry, RepoType, TorrentRef};
use nunatakd::planner::{self, Mode, Settings};
use nunatakd::storage::{Role, VolumeSpec};
use nunatakd::{AppState, db, jobs};

fn item(id: u8, size: u64, seeders: i64, security: Option<&str>) -> CatalogItem {
    let hex = format!("{id:x}");
    CatalogItem {
        external_id: format!("org/m{id}@v1"),
        repo_type: RepoType::Model,
        repo_id: format!("org/m{id}"),
        revision: Some(hex.repeat(40)),
        license: None,
        subset: None,
        size_bytes: Some(size),
        files: vec![FileEntry {
            path: "w.bin".into(),
            size,
            sha256: Some(hex.repeat(64)),
            pieces_root: None,
            format: None,
        }],
        torrent: Some(TorrentRef {
            infohash_v1: Some(hex.repeat(40)),
            infohash_v2: Some(hex.repeat(64)),
            name: None,
            piece_length: None,
            magnet: None,
            webseeds: vec![],
        }),
        tier: Some(0),
        health: None,
        seeders: Some(seeders),
        leechers: None,
        slice_min_seeders: None,
        verified_witnesses: None,
        security_status: security.map(str::to_owned),
        ready: true,
        provider_updated_at: None,
        raw_json: None,
    }
}

async fn setup(settings: Settings) -> (AppState, tempfile::TempDir) {
    let dir = tempfile::tempdir().unwrap();
    let specs = vec![VolumeSpec {
        name: "main".into(),
        path: dir.path().to_path_buf(),
        roles: vec![Role::Download],
        budget: 1000,
    }];
    let pool = db::open_in_memory().await.unwrap();
    nunatakd::storage::ledger::sync_volumes(&pool, &specs)
        .await
        .unwrap();
    // No engine: jobs wait for it, which is enough to see them started.
    let state = AppState::new(pool, specs)
        .with_planner(settings)
        .with_jobs(jobs::Runner::new(Duration::from_secs(3600)));
    nunatakd::refresh_storage(&state).await.unwrap();
    let provider = store::ensure_provider(&state.pool, "openface", "openface")
        .await
        .unwrap();
    store::apply_listings(
        &state.pool,
        provider,
        &[
            item(1, 300, 0, Some("safe")),
            item(2, 300, 5, Some("safe")),
            item(3, 300, 0, Some("flagged")),
            item(4, 800, 0, Some("safe")),
            item(5, 100, 20, Some("safe")),
        ],
    )
    .await
    .unwrap();
    (state, dir)
}

async fn count(state: &AppState, sql: &'static str) -> i64 {
    sqlx::query_scalar(sql)
        .fetch_one(&state.pool)
        .await
        .unwrap()
}

#[tokio::test]
async fn dry_run_shows_the_plan_and_changes_nothing() {
    let (state, _dir) = setup(Settings::default()).await;
    let report = planner::run_once(&state).await.unwrap();
    assert_eq!(report.mode, Mode::DryRun);
    assert_eq!(report.candidates, 5);
    // 90% of 1000 bytes: m1 (300, rarest) fits, then m4 (800) does not,
    // m2 is next; two download slots.
    let fetched: Vec<_> = report
        .actions
        .iter()
        .map(|a| a.external_id.as_deref().unwrap())
        .collect();
    assert_eq!(fetched, vec!["org/m1@v1", "org/m2@v1"]);
    assert!(report.actions.iter().all(|a| a.job_id.is_none()));
    assert_eq!(report.counts["security"], 1);
    assert_eq!(report.counts["no_room"], 1);
    assert_eq!(report.counts["no_slot"], 1);
    assert_eq!(report.volumes[0].budget, 1000);
    assert_eq!(report.volumes[0].committed, 0);
    assert_eq!(count(&state, "SELECT count(*) FROM job").await, 0);
    assert_eq!(count(&state, "SELECT count(*) FROM reservation").await, 0);
    assert_eq!(state.planner.report().await.unwrap(), report);
}

#[tokio::test]
async fn on_mode_starts_jobs_within_the_limits() {
    let settings = Settings {
        mode: Mode::On,
        ..Settings::default()
    };
    let (state, _dir) = setup(settings).await;
    let report = planner::run_once(&state).await.unwrap();
    assert_eq!(report.actions.len(), 2);
    assert!(
        report.actions.iter().all(|a| a.job_id.is_some()),
        "{report:?}"
    );
    assert_eq!(
        count(&state, "SELECT count(*) FROM job WHERE kind = 'acquire'").await,
        2
    );
    // Planned downloads are not marked as kept by the user.
    assert_eq!(count(&state, "SELECT count(*) FROM intent").await, 0);
    assert_eq!(
        count(
            &state,
            "SELECT count(*) FROM audit_log WHERE action = 'plan.fetch'"
        )
        .await,
        2
    );

    // Both slots are taken, so a second run starts nothing.
    let again = planner::run_once(&state).await.unwrap();
    assert_eq!(again.free_slots, 0);
    assert!(again.actions.is_empty());
    assert_eq!(again.counts["in_progress"], 2);
}

#[tokio::test]
async fn off_mode_does_not_plan() {
    let settings = Settings {
        mode: Mode::Off,
        ..Settings::default()
    };
    let (state, _dir) = setup(settings).await;
    assert!(matches!(
        planner::run_once(&state).await,
        Err(planner::PlanError::Off)
    ));
}
