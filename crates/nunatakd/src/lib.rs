//! Nunatak daemon library: configuration and the HTTP router.

pub mod config;

use std::path::Path;

use axum::{Json, Router, routing::get};
use serde::Serialize;
use tower_http::services::{ServeDir, ServeFile};
use tower_http::trace::TraceLayer;

/// The daemon's version, taken from the crate manifest.
pub const VERSION: &str = env!("CARGO_PKG_VERSION");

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

/// Builds the HTTP router.
///
/// `/healthz` reports liveness and the version. Every other path is served
/// from `web_dir`; unknown paths fall back to `index.html` so the web UI can
/// handle its own routes.
pub fn router(web_dir: &Path) -> Router {
    let index = web_dir.join("index.html");
    let static_files = ServeDir::new(web_dir).fallback(ServeFile::new(index));

    Router::new()
        .route("/healthz", get(healthz))
        .fallback_service(static_files)
        .layer(TraceLayer::new_for_http())
}
