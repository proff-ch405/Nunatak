//! Nunatak daemon library: configuration, database, storage and the HTTP router.

pub mod auth;
pub mod catalog;
pub mod config;
pub mod db;
pub mod engine;
pub mod providers;
pub mod storage;

use std::path::Path;
use std::sync::Arc;

use axum::extract::{Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::{Json, Router, middleware, routing::get};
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
}

impl AppState {
    pub fn new(pool: SqlitePool, volumes: Vec<VolumeSpec>) -> Self {
        Self {
            pool,
            volumes: Arc::new(volumes),
            probe: Arc::new(RwLock::new(None)),
            engine: watch::channel(engine::Status::new(engine::State::Disabled)).1,
            auth: Arc::new(auth::Auth::new(false)),
        }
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
        .route_layer(middleware::from_fn_with_state(
            state.clone(),
            auth::require_admin,
        ))
        .nest("/auth", auth::routes());

    Router::new()
        .route("/healthz", get(healthz))
        .nest("/api/v1", api)
        .with_state(state)
        .fallback_service(static_files)
        .layer(TraceLayer::new_for_http())
}
