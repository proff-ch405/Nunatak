//! Maintenance requests from the admin: moving a torrent between volumes,
//! checking its files now, and rebuilding the engine's view of what is
//! held. See docs/architecture.md, section 8.
//!
//! - `POST /migrations` with `{"torrent_id": 3}` moves a seeding torrent to
//!   the archive volume with the most room, or with `"to": "name"` to that
//!   volume. Answers with the job.
//! - `POST /verify` with `{"torrent_id": 3}` checks every file of one
//!   torrent now, or with `{"all": true}` queues a check of every seeding
//!   torrent. Answers with the job, or how many were queued.
//! - `POST /engine/rebuild` with `{"recheck": false}` removes every seeding
//!   torrent from the engine and adds it back from the database; with
//!   `recheck` the engine then reads every piece from disk.
//! - `POST /imports` adds something no provider lists: `{"magnet": ...}`
//!   (a magnet link or info hash), `{"torrent": <base64 .torrent>}`, or
//!   `{"volume": "name", "path": "folder"}` for files already on a volume.
//!   Optional `repo_type` and, except for a path, `files`. Answers with the
//!   job: an acquire job, or an import job that hands over to one.

use axum::extract::{DefaultBodyLimit, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::{Json, Router, routing::post};
use serde::Deserialize;

use crate::AppState;
use crate::auth::error;
use crate::jobs::{self, import, migrate, verify};

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/migrations", post(migration))
        .route("/verify", post(verify_now))
        .route("/engine/rebuild", post(rebuild))
        .route(
            "/imports",
            // A .torrent for a very large dataset can be several MiB.
            post(add_import).layer(DefaultBodyLimit::max(64 << 20)),
        )
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct MigrationRequest {
    torrent_id: i64,
    #[serde(default)]
    to: Option<String>,
}

async fn job_reply(state: &AppState, id: i64) -> Response {
    match jobs::get(&state.pool, id).await {
        Ok(job) => (StatusCode::CREATED, Json(job)).into_response(),
        Err(e) => error(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
}

async fn migration(State(state): State<AppState>, Json(req): Json<MigrationRequest>) -> Response {
    use migrate::RequestError;
    match migrate::request(&state, req.torrent_id, req.to.as_deref()).await {
        Ok(id) => {
            let _ = jobs::audit(
                &state.pool,
                "migrate.request",
                &format!("torrent/{}", req.torrent_id),
                serde_json::json!({ "job": id, "to": req.to }),
            )
            .await;
            job_reply(&state, id).await
        }
        Err(e @ RequestError::NotHeld(_)) => error(StatusCode::NOT_FOUND, e.to_string()),
        Err(e @ RequestError::BadVolume(_)) => error(StatusCode::BAD_REQUEST, e.to_string()),
        Err(e @ RequestError::Busy) => error(StatusCode::CONFLICT, e.to_string()),
        Err(e @ RequestError::Db(_)) => {
            tracing::error!("cannot queue a migration: {e}");
            error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "cannot queue the migration",
            )
        }
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct VerifyRequest {
    #[serde(default)]
    torrent_id: Option<i64>,
    #[serde(default)]
    all: bool,
}

async fn verify_now(State(state): State<AppState>, Json(req): Json<VerifyRequest>) -> Response {
    use verify::QueueError;
    let failed = |e: QueueError| match e {
        e @ QueueError::NotHeld(_) => error(StatusCode::NOT_FOUND, e.to_string()),
        QueueError::Job(jobs::JobError::Busy) => error(
            StatusCode::CONFLICT,
            "that torrent already has a job in progress",
        ),
        e => {
            tracing::error!("cannot queue a check: {e}");
            error(StatusCode::INTERNAL_SERVER_ERROR, "cannot queue the check")
        }
    };
    match (req.torrent_id, req.all) {
        (Some(t), false) => match verify::queue(&state, t).await {
            Ok(id) => job_reply(&state, id).await,
            Err(e) => failed(e),
        },
        (None, true) => match verify::queue_all(&state).await {
            Ok(n) => (
                StatusCode::ACCEPTED,
                Json(serde_json::json!({ "queued": n })),
            )
                .into_response(),
            Err(e) => failed(e),
        },
        _ => error(
            StatusCode::BAD_REQUEST,
            "give either torrent_id or \"all\": true",
        ),
    }
}

#[derive(Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct RebuildRequest {
    recheck: bool,
}

async fn rebuild(State(state): State<AppState>, body: Option<Json<RebuildRequest>>) -> Response {
    let req = body.map(|Json(b)| b).unwrap_or_default();
    match jobs::acquire::rebuild(&state, req.recheck).await {
        Ok(r) => Json(r).into_response(),
        Err(e) => {
            tracing::warn!("cannot rebuild the engine: {e}");
            error(
                StatusCode::SERVICE_UNAVAILABLE,
                format!("cannot rebuild the engine: {e}"),
            )
        }
    }
}

async fn add_import(
    State(state): State<AppState>,
    Json(req): Json<import::ImportRequest>,
) -> Response {
    use import::ImportError;
    use jobs::acquire::AcquireError;
    match import::create(&state, &req).await {
        Ok(job) => (StatusCode::CREATED, Json(job)).into_response(),
        Err(e @ (ImportError::Bad(_) | ImportError::Acquire(AcquireError::BadSelection(_)))) => {
            error(StatusCode::BAD_REQUEST, e.to_string())
        }
        Err(
            e @ (ImportError::Busy
            | ImportError::Acquire(AcquireError::Held)
            | ImportError::Acquire(AcquireError::Job(jobs::JobError::Busy))),
        ) => error(StatusCode::CONFLICT, e.to_string()),
        Err(e @ ImportError::Acquire(AcquireError::NotReady | AcquireError::Details(_))) => {
            error(StatusCode::BAD_GATEWAY, e.to_string())
        }
        Err(e) => {
            tracing::error!("cannot add: {e}");
            error(StatusCode::INTERNAL_SERVER_ERROR, "cannot add it")
        }
    }
}
