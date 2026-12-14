//! What Nunatak does with an optional Pirate Face account key.
//!
//! - `GET /pirateface/account`: whether a key is set and a seeding tracker
//!   was found. Never the key or the tracker URL.
//! - `GET /pirateface/licenses`: the licences whose terms must be accepted
//!   before Pirate Face releases a magnet.
//! - `POST /pirateface/accept` with `{"repo", "license", "quant"?,
//!   "accepted": true}`: the admin accepted the licence's terms after
//!   reading them. Nunatak passes that on to Pirate Face, which records it
//!   and releases the magnet, and stores the listing. Answers with the
//!   listing's provider and external ID, ready to download.
//!
//! With a key, a background task adds the account's seeding tracker to
//! every Pirate Face torrent Nunatak seeds, so the seeding counts for the
//! account. The tracker URL holds the key: it is kept in memory only and
//! never logged.

use std::sync::{Arc, RwLock};
use std::time::Duration;

use axum::extract::State;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::{
    Json, Router,
    routing::{get, post},
};
use serde::{Deserialize, Serialize};

use super::pirateface::{self, ItemError};
use crate::AppState;
use crate::auth::error;
use crate::catalog::{store, valid_repo_id};
use crate::engine::State as EngineState;

/// How often the tracker is fetched again, and torrents brought up to date.
const TRACKER_EVERY: Duration = Duration::from_secs(6 * 3600);
const ADD_EVERY: Duration = Duration::from_secs(10 * 60);

/// The account's seeding tracker, once fetched. Never logged.
#[derive(Default, Clone)]
pub struct Tracker(Arc<RwLock<Option<String>>>);

impl Tracker {
    fn get(&self) -> Option<String> {
        self.0
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    fn set(&self, url: Option<String>) {
        *self
            .0
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = url;
    }

    pub fn is_known(&self) -> bool {
        self.get().is_some()
    }
}

/// Adds `tracker` to every Pirate Face torrent in the engine. Returns how
/// many torrents it was sent to.
pub async fn add_tracker_to_held(state: &AppState, tracker: &str) -> Result<usize, String> {
    let names: Vec<String> = sqlx::query_scalar(
        "SELECT p.engine_name FROM placement p
         JOIN torrent t ON t.id = p.torrent_id
         JOIN listing l ON l.id = t.listing_id
         JOIN provider pr ON pr.id = l.provider_id
         WHERE pr.name = ?1 AND p.engine_name IS NOT NULL",
    )
    .bind(pirateface::KIND)
    .fetch_all(&state.pool)
    .await
    .map_err(|e| e.to_string())?;
    let mut sent = 0;
    for name in names {
        let done = state
            .torrents
            .request(nunatak_engine_proto::Command::AddTracker {
                torrent: name,
                url: tracker.to_owned(),
            })
            .await;
        // A torrent the engine does not have (yet) is picked up next round.
        if done.is_ok() {
            sent += 1;
        }
    }
    Ok(sent)
}

/// Keeps the seeding tracker on every Pirate Face torrent while a key is
/// set.
pub fn spawn(state: &AppState) {
    let Some(client) = state.pirateface.clone().filter(|c| c.has_key()) else {
        return;
    };
    let state = state.clone();
    tokio::spawn(async move {
        let mut fetched_at: Option<tokio::time::Instant> = None;
        loop {
            if fetched_at.is_none_or(|t| t.elapsed() >= TRACKER_EVERY) {
                match client.seeding_tracker().await {
                    Ok(t) => {
                        if t.is_none() {
                            tracing::warn!(
                                "Pirate Face: no seeding tracker for this key; seeding will not count for the account"
                            );
                        }
                        state.pirateface_tracker.set(t);
                        fetched_at = Some(tokio::time::Instant::now());
                    }
                    // The error never holds the key or the tracker URL.
                    Err(e) => tracing::warn!("Pirate Face: cannot fetch the seeding tracker: {e}"),
                }
            }
            if let Some(tracker) = state.pirateface_tracker.get()
                && state.engine.borrow().state == EngineState::Running
                && let Err(e) = add_tracker_to_held(&state, &tracker).await
            {
                tracing::warn!("Pirate Face: cannot add the seeding tracker: {e}");
            }
            tokio::time::sleep(ADD_EVERY).await;
        }
    });
}

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/pirateface/account", get(account))
        .route("/pirateface/licenses", get(licenses))
        .route("/pirateface/accept", post(accept))
}

#[derive(Debug, Serialize)]
struct Account {
    /// Pirate Face is turned on in the config file.
    enabled: bool,
    /// A key is set in the environment.
    key: bool,
    /// The account's seeding tracker was found and is added to torrents.
    seeding_tracker: bool,
}

async fn account(State(state): State<AppState>) -> Json<Account> {
    Json(Account {
        enabled: state.pirateface.is_some(),
        key: state.pirateface.as_ref().is_some_and(|c| c.has_key()),
        seeding_tracker: state.pirateface_tracker.is_known(),
    })
}

fn client(state: &AppState) -> Result<&pirateface::Client, Response> {
    state
        .pirateface
        .as_deref()
        .ok_or_else(|| error(StatusCode::CONFLICT, "Pirate Face is turned off"))
}

async fn licenses(State(state): State<AppState>) -> Response {
    let c = match client(&state) {
        Ok(c) => c,
        Err(r) => return r,
    };
    match c.terms_licenses().await {
        Ok(l) => Json(l).into_response(),
        Err(e) => error(StatusCode::BAD_GATEWAY, e.to_string()),
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct AcceptRequest {
    repo: String,
    license: String,
    #[serde(default)]
    quant: Option<String>,
    /// Must be true: the admin read and accepted the terms.
    #[serde(default)]
    accepted: bool,
}

#[derive(Debug, Serialize)]
struct Accepted {
    provider: &'static str,
    external_id: String,
}

async fn accept(State(state): State<AppState>, Json(req): Json<AcceptRequest>) -> Response {
    let c = match client(&state) {
        Ok(c) => c,
        Err(r) => return r,
    };
    if !req.accepted {
        return error(
            StatusCode::BAD_REQUEST,
            "the terms must be read and accepted first",
        );
    }
    if !valid_repo_id(&req.repo) {
        return error(StatusCode::BAD_REQUEST, "give a repository as owner/name");
    }
    let license_ok = !req.license.is_empty()
        && req.license.len() <= 128
        && req
            .license
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_'));
    if !license_ok {
        return error(StatusCode::BAD_REQUEST, "not a licence ID");
    }
    if !c.has_key() {
        return error(
            StatusCode::CONFLICT,
            format!(
                "accepting terms needs a Pirate Face key in {}",
                pirateface::KEY_ENV
            ),
        );
    }
    let item = match c
        .accept_terms(&req.repo, req.quant.as_deref(), &req.license)
        .await
    {
        Ok(i) => i,
        Err(ItemError::NeedsTerms) => {
            return error(
                StatusCode::FORBIDDEN,
                "Pirate Face did not release the magnet: check the licence and the key",
            );
        }
        Err(e) => return error(StatusCode::BAD_GATEWAY, e.to_string()),
    };
    let stored = async {
        let provider =
            store::ensure_provider(&state.pool, pirateface::KIND, pirateface::KIND).await?;
        store::apply_listings(&state.pool, provider, std::slice::from_ref(&item)).await
    }
    .await;
    if let Err(e) = stored {
        tracing::error!("cannot store the listing: {e}");
        return error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "cannot store the listing",
        );
    }
    let _ = crate::jobs::audit_as(
        &state.pool,
        "admin",
        "pirateface.terms_accepted",
        &format!("repo/{}", req.repo),
        serde_json::json!({ "license": req.license, "quant": req.quant }),
    )
    .await;
    Json(Accepted {
        provider: pirateface::KIND,
        external_id: item.external_id,
    })
    .into_response()
}
