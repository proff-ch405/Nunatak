//! Nunatak daemon library: configuration, database, storage and the HTTP router.

pub mod admin;
pub mod auth;
pub mod catalog;
pub mod config;
pub mod db;
pub mod downloads;
pub mod engine;
pub mod events;
pub mod jobs;
pub mod library;
pub mod planner;
pub mod providers;
pub mod scrub;
pub mod settings;
pub mod stats;
pub mod storage;
pub mod throttle;
pub mod vpn;
pub mod zipstream;

use std::path::Path;
use std::sync::Arc;

use axum::extract::{Path as UrlPath, Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::{
    Json, Router, middleware,
    routing::{get, post},
};
use serde::Serialize;
use sqlx::SqlitePool;
use tokio::sync::{RwLock, watch};
use tower_http::services::{ServeDir, ServeFile};
use tower_http::trace::TraceLayer;

use storage::VolumeSpec;
use storage::ledger::{self, VolumeSummary};
use storage::probe::{PairProbe, ProbeReport, VolumeProbe};

/// The daemon's version, taken from the crate manifest.
pub const VERSION: &str = env!("CARGO_PKG_VERSION");

/// Shared state for request handlers and background tasks.
#[derive(Clone)]
pub struct AppState {
    pub pool: SqlitePool,
    pub volumes: Arc<Vec<VolumeSpec>>,
    pub probe: Arc<RwLock<Option<ProbeReport>>>,
    pub engine: watch::Receiver<engine::Status>,
    pub auth: Arc<auth::Auth>,
    /// The BitTorrent engine the pipelines use.
    pub torrents: Arc<dyn engine::TorrentEngine>,
    pub jobs: Arc<jobs::Runner>,
    pub planner: Arc<planner::Planner>,
    /// Fetches stalled torrents' files from Hugging Face, when turned on.
    pub http_fallback: Option<Arc<jobs::fallback::Fallback>>,
    /// Fetches details of Pirate Face listings on demand.
    pub pirateface: Option<Arc<providers::pirateface::Client>>,
    pub vpn: watch::Receiver<vpn::Status>,
    /// The bandwidth cap shared by client downloads.
    pub download_throttle: Arc<throttle::Throttle>,
    /// Download volumes held back while the archive catches up.
    pub pressure: storage::pressure::Shared,
    /// Live changes to the running engine (listen port, hold, rate).
    pub engine_control: Option<engine::PortControl>,
    /// High- and low-water marks, and whether rolling migration is on.
    pub backpressure: storage::pressure::Settings,
    /// Rates and the active seeding set, changeable from the web UI.
    pub transfers: Arc<settings::TransferSettings>,
    /// The Pirate Face account's seeding tracker, when a key is set.
    pub pirateface_tracker: providers::pirateface_account::Tracker,
}

impl AppState {
    pub fn new(pool: SqlitePool, volumes: Vec<VolumeSpec>) -> Self {
        Self {
            pool,
            volumes: Arc::new(volumes),
            probe: Arc::new(RwLock::new(None)),
            engine: watch::channel(engine::Status::new(engine::State::Disabled)).1,
            auth: Arc::new(auth::Auth::new(false)),
            torrents: Arc::new(engine::NoEngine),
            jobs: Arc::new(jobs::Runner::default()),
            planner: Arc::new(planner::Planner::default()),
            http_fallback: None,
            pirateface: None,
            vpn: watch::channel(vpn::Status::default()).1,
            download_throttle: Arc::new(throttle::Throttle::default()),
            pressure: storage::pressure::shared(),
            engine_control: None,
            backpressure: storage::pressure::Settings::default(),
            transfers: Arc::new(settings::TransferSettings::default()),
            pirateface_tracker: Default::default(),
        }
    }

    /// Starts from these transfer settings, usually the config file's.
    pub fn with_transfers(mut self, file: settings::Transfers) -> Self {
        self.transfers = Arc::new(settings::TransferSettings::new(file));
        self
    }

    pub fn with_backpressure(mut self, settings: storage::pressure::Settings) -> Self {
        self.backpressure = settings;
        self
    }

    /// Reports VPN status from `status`.
    /// Caps client downloads at `bytes_per_second` in total; 0 for none.
    pub fn with_download_rate(mut self, bytes_per_second: u64) -> Self {
        self.download_throttle = Arc::new(throttle::Throttle::new(bytes_per_second));
        self
    }

    pub fn with_engine_control(mut self, control: engine::PortControl) -> Self {
        self.engine_control = Some(control);
        self
    }

    pub fn with_vpn(mut self, status: watch::Receiver<vpn::Status>) -> Self {
        self.vpn = status;
        self
    }

    /// Fetches Pirate Face details on demand with `client`.
    pub fn with_pirateface(mut self, client: providers::pirateface::Client) -> Self {
        self.pirateface = Some(Arc::new(client));
        self
    }

    /// Falls back to Hugging Face over HTTPS when a torrent stalls.
    pub fn with_http_fallback(mut self, fallback: jobs::fallback::Fallback) -> Self {
        self.http_fallback = Some(Arc::new(fallback));
        self
    }

    /// Plans with `settings`.
    pub fn with_planner(mut self, settings: planner::Settings) -> Self {
        self.planner = Arc::new(planner::Planner::new(settings));
        self
    }

    /// Sends torrents to `engine`.
    pub fn with_torrent_engine(mut self, engine: Arc<dyn engine::TorrentEngine>) -> Self {
        self.torrents = engine;
        self
    }

    /// Uses `runner` for jobs, for example one that polls faster in tests.
    pub fn with_jobs(mut self, runner: jobs::Runner) -> Self {
        self.jobs = Arc::new(runner);
        self
    }

    /// Uses `auth` for logins, for example one with secure cookies.
    pub fn with_auth(mut self, auth: auth::Auth) -> Self {
        self.auth = Arc::new(auth);
        self
    }

    /// Reports the engine's status from `status`.
    pub fn with_engine(mut self, status: watch::Receiver<engine::Status>) -> Self {
        self.engine = status;
        self
    }
}

#[derive(Debug, Serialize)]
pub struct Health {
    pub status: &'static str,
    pub version: &'static str,
}

async fn healthz() -> Json<Health> {
    Json(Health {
        status: "ok",
        version: VERSION,
    })
}

#[derive(Debug, Serialize)]
struct StorageVolume {
    #[serde(flatten)]
    summary: VolumeSummary,
    probe: Option<VolumeProbe>,
}

#[derive(Debug, Serialize)]
struct StorageResponse {
    configured: bool,
    probed_at: Option<u64>,
    volumes: Vec<StorageVolume>,
    pairs: Vec<PairProbe>,
    pressure: storage::pressure::State,
}

async fn get_storage(State(state): State<AppState>) -> Response {
    let summaries = match ledger::summaries(&state.pool).await {
        Ok(s) => s,
        Err(e) => {
            tracing::error!("cannot read storage summary: {e}");
            return (StatusCode::INTERNAL_SERVER_ERROR, "cannot read storage").into_response();
        }
    };
    let probe = state.probe.read().await.clone();
    let volumes = summaries
        .into_iter()
        .map(|summary| StorageVolume {
            probe: probe
                .as_ref()
                .and_then(|p| p.volume(&summary.name).cloned()),
            summary,
        })
        .collect();
    Json(StorageResponse {
        configured: !state.volumes.is_empty(),
        probed_at: probe.as_ref().map(|p| p.probed_at),
        volumes,
        pairs: probe.map(|p| p.pairs).unwrap_or_default(),
        pressure: state.pressure.borrow().clone(),
    })
    .into_response()
}

async fn get_providers(State(state): State<AppState>) -> Response {
    match providers::statuses(&state.pool).await {
        Ok(list) => Json(list).into_response(),
        Err(e) => {
            tracing::error!("cannot read providers: {e}");
            (StatusCode::INTERNAL_SERVER_ERROR, "cannot read providers").into_response()
        }
    }
}

async fn get_catalog(
    State(state): State<AppState>,
    Query(query): Query<catalog::query::CatalogQuery>,
) -> Response {
    match catalog::query::list(&state.pool, &query).await {
        Ok(page) => Json(page).into_response(),
        Err(e) => {
            tracing::error!("cannot read catalog: {e}");
            (StatusCode::INTERNAL_SERVER_ERROR, "cannot read catalog").into_response()
        }
    }
}

fn job_error(e: jobs::JobError) -> Response {
    use jobs::JobError;
    match e {
        JobError::NotFound(_) => auth::error(StatusCode::NOT_FOUND, e.to_string()),
        JobError::WrongState { .. } | JobError::Busy => {
            auth::error(StatusCode::CONFLICT, e.to_string())
        }
        JobError::Db(e) => {
            tracing::error!("job database error: {e}");
            auth::error(StatusCode::INTERNAL_SERVER_ERROR, "cannot read jobs")
        }
    }
}

async fn list_jobs(State(state): State<AppState>, Query(q): Query<jobs::JobQuery>) -> Response {
    match jobs::list(&state.pool, &q).await {
        Ok(list) => Json(list).into_response(),
        Err(e) => job_error(e),
    }
}

async fn get_job(State(state): State<AppState>, UrlPath(id): UrlPath<i64>) -> Response {
    match jobs::get(&state.pool, id).await {
        Ok(job) => Json(job).into_response(),
        Err(e) => job_error(e),
    }
}

async fn cancel_job(State(state): State<AppState>, UrlPath(id): UrlPath<i64>) -> Response {
    match jobs::cancel(&state, id).await {
        Ok(job) => Json(job).into_response(),
        Err(e) => job_error(e),
    }
}

async fn retry_job(State(state): State<AppState>, UrlPath(id): UrlPath<i64>) -> Response {
    match jobs::retry(&state, id).await {
        Ok(job) => Json(job).into_response(),
        Err(e) => job_error(e),
    }
}

async fn acquire(
    State(state): State<AppState>,
    Json(req): Json<jobs::acquire::AcquireRequest>,
) -> Response {
    use jobs::acquire::AcquireError;
    match jobs::acquire::create(&state, &req, jobs::acquire::Origin::Manual).await {
        Ok(job) => (StatusCode::CREATED, Json(job)).into_response(),
        Err(e @ AcquireError::NotFound { .. }) => auth::error(StatusCode::NOT_FOUND, e.to_string()),
        Err(e @ (AcquireError::NotReady | AcquireError::NoTorrent)) => {
            auth::error(StatusCode::UNPROCESSABLE_ENTITY, e.to_string())
        }
        Err(e @ AcquireError::Held) => auth::error(StatusCode::CONFLICT, e.to_string()),
        Err(e @ AcquireError::BadSelection(_)) => {
            auth::error(StatusCode::BAD_REQUEST, e.to_string())
        }
        Err(e @ AcquireError::Details(_)) => auth::error(StatusCode::BAD_GATEWAY, e.to_string()),
        // The web UI offers to accept the terms when it sees `needs_terms`.
        Err(e @ AcquireError::NeedsTerms { .. }) => (
            StatusCode::FORBIDDEN,
            Json(serde_json::json!({ "error": e.to_string(), "needs_terms": true })),
        )
            .into_response(),
        Err(AcquireError::Job(e)) => job_error(e),
    }
}

async fn remove_torrent(State(state): State<AppState>, UrlPath(id): UrlPath<i64>) -> Response {
    use planner::cleanup::RemoveError;
    // The admin removed it, so it no longer counts as kept by hand.
    let unmark = sqlx::query(
        "DELETE FROM intent WHERE kind = 'manual' AND snapshot_id =
             (SELECT l.snapshot_id FROM torrent t JOIN listing l ON l.id = t.listing_id
              WHERE t.id = ?1)",
    )
    .bind(id);
    match planner::cleanup::remove(&state, id).await {
        Ok(bytes) => {
            if let Err(e) = unmark.execute(&state.pool).await {
                tracing::warn!(torrent = id, "cannot clear the manual mark: {e}");
            }
            let _ = jobs::audit(
                &state.pool,
                "torrent.remove",
                &format!("torrent/{id}"),
                serde_json::json!({ "bytes": bytes, "by": "admin" }),
            )
            .await;
            StatusCode::NO_CONTENT.into_response()
        }
        Err(e @ RemoveError::NotRemovable(_)) => auth::error(StatusCode::CONFLICT, e.to_string()),
        Err(e) => {
            tracing::error!("cannot remove torrent {id}: {e}");
            auth::error(StatusCode::INTERNAL_SERVER_ERROR, e.to_string())
        }
    }
}

async fn get_plan(State(state): State<AppState>) -> Response {
    match state.planner.report().await {
        Some(report) => Json(report).into_response(),
        None => auth::error(StatusCode::NOT_FOUND, "no plan has been made yet"),
    }
}

async fn run_plan(State(state): State<AppState>) -> Response {
    match planner::run_once(&state).await {
        Ok(report) => Json(report).into_response(),
        Err(e @ planner::PlanError::Off) => auth::error(StatusCode::CONFLICT, e.to_string()),
        Err(e) => {
            tracing::error!("planning failed: {e}");
            auth::error(StatusCode::INTERNAL_SERVER_ERROR, "planning failed")
        }
    }
}

async fn list_torrents(State(state): State<AppState>) -> Response {
    match jobs::acquire::held(&state).await {
        Ok(list) => Json(list).into_response(),
        Err(e) => {
            tracing::error!("cannot read torrents: {e}");
            auth::error(StatusCode::INTERNAL_SERVER_ERROR, "cannot read torrents")
        }
    }
}

async fn get_vpn(State(state): State<AppState>) -> Json<vpn::Status> {
    Json(state.vpn.borrow().clone())
}

async fn get_engine(State(state): State<AppState>) -> Json<engine::Status> {
    Json(state.engine.borrow().clone())
}

/// Probes every volume, scans usage and records the results. Blocking
/// filesystem work runs on a blocking thread.
pub async fn refresh_storage(state: &AppState) -> Result<(), Box<dyn std::error::Error>> {
    let specs = state.volumes.clone();
    let report = tokio::task::spawn_blocking({
        let specs = specs.clone();
        move || storage::probe::probe(&specs)
    })
    .await?;
    for v in &report.volumes {
        match &v.error {
            None => tracing::info!(
                volume = %v.name,
                available_bytes = v.available_bytes,
                hardlink_within = v.hardlink_within,
                "volume ready"
            ),
            Some(e) => tracing::warn!(volume = %v.name, "volume not usable: {e}"),
        }
    }
    for spec in specs.iter() {
        if let Some(total) = report.volume(&spec.name).and_then(|v| v.total_bytes)
            && spec.budget > total
        {
            tracing::warn!(
                volume = %spec.name,
                budget_bytes = spec.budget,
                disk_bytes = total,
                "budget is larger than the disk; the disk will fill before the budget does"
            );
        }
    }
    for p in &report.pairs {
        tracing::info!(a = %p.a, b = %p.b, zero_copy = p.zero_copy(), "volume pair");
    }
    let usable: Vec<VolumeSpec> = specs
        .iter()
        .filter(|s| report.volume(&s.name).is_some_and(|v| v.ok))
        .cloned()
        .collect();
    *state.probe.write().await = Some(report);

    for spec in usable {
        let dir = spec.owned_dir();
        let usage = tokio::task::spawn_blocking(move || storage::usage::scan(&dir)).await?;
        match usage {
            Ok(u) => {
                ledger::record_usage(&state.pool, &spec.name, u.allocated_bytes).await?;
                tracing::info!(volume = %spec.name, used_bytes = u.allocated_bytes, files = u.files, "usage scanned");
            }
            Err(e) => tracing::warn!(volume = %spec.name, "cannot scan usage: {e}"),
        }
    }
    Ok(())
}

/// Builds the HTTP router.
///
/// `/healthz` reports liveness and the version. `/api/v1/*` is the JSON API.
/// Every other path is served from `web_dir`; unknown paths fall back to
/// `index.html` so the web UI can handle its own routes.
pub fn router(web_dir: &Path, state: AppState) -> Router {
    let index = web_dir.join("index.html");
    let static_files = ServeDir::new(web_dir).fallback(ServeFile::new(index));

    // Everything here needs the admin's session; `/auth` checks its own.
    let api = Router::new()
        .route("/storage", get(get_storage))
        .route("/providers", get(get_providers))
        .route("/catalog", get(get_catalog))
        .route("/engine", get(get_engine))
        .route("/vpn", get(get_vpn))
        .route("/events", get(events::events))
        .route("/acquire", post(acquire))
        .route("/torrents", get(list_torrents))
        .route("/torrents/{id}", axum::routing::delete(remove_torrent))
        .route("/torrents/{id}/files", get(downloads::torrent_files))
        .route("/plan", get(get_plan).post(run_plan))
        .route("/jobs", get(list_jobs))
        .route("/jobs/{id}", get(get_job))
        .route("/jobs/{id}/cancel", post(cancel_job))
        .route("/jobs/{id}/retry", post(retry_job))
        .nest("/downloads", downloads::admin_routes())
        .merge(library::routes())
        .merge(admin::routes())
        .merge(settings::routes())
        .merge(stats::routes())
        .merge(providers::pirateface_account::routes())
        .route_layer(middleware::from_fn_with_state(
            state.clone(),
            auth::require_admin,
        ))
        .nest("/auth", auth::routes());

    Router::new()
        .route("/healthz", get(healthz))
        .nest("/api/v1", api)
        .nest("/dl", downloads::public_routes())
        .with_state(state)
        .fallback_service(static_files)
        .layer(TraceLayer::new_for_http())
}
