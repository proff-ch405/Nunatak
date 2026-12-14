//! What Nunatak gives back and how much is used.
//!
//! - **Contribution:** every minute, the engine's all-time upload and
//!   download of each held torrent is read and the growth added to the
//!   torrent's totals, so the totals survive engine restarts and re-adds.
//! - **Usage:** files served through download links and snapshot pages
//!   opened are counted per snapshot. The planner's usage term reads them.
//! - `GET /stats` answers with the totals, the torrents that uploaded most,
//!   moves between volumes in progress, and torrents larger than a download
//!   volume being fetched a few files at a time.

use std::time::Duration;

use axum::extract::State;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::{Json, Router, routing::get};
use serde::Serialize;
use sqlx::{Row, SqlitePool};

use crate::AppState;
use crate::auth::error;
use crate::engine::State as EngineState;

const EVERY: Duration = Duration::from_secs(60);

/// Adds the engine's latest all-time totals to each held torrent's.
pub async fn record_transfers(state: &AppState) -> Result<usize, String> {
    let status = state.torrents.status().await.map_err(|e| e.to_string())?;
    let mut updated = 0;
    for t in status {
        let done = sqlx::query(
            "UPDATE torrent SET
                 uploaded_bytes = uploaded_bytes + CASE WHEN ?2 >= engine_uploaded
                     THEN ?2 - engine_uploaded ELSE ?2 END,
                 downloaded_bytes = downloaded_bytes + CASE WHEN ?3 >= engine_downloaded
                     THEN ?3 - engine_downloaded ELSE ?3 END,
                 engine_uploaded = ?2, engine_downloaded = ?3
             WHERE id = (SELECT torrent_id FROM placement WHERE engine_name = ?1)",
        )
        .bind(&t.torrent)
        .bind(i64::try_from(t.all_time_upload).unwrap_or(i64::MAX))
        .bind(i64::try_from(t.all_time_download).unwrap_or(i64::MAX))
        .execute(&state.pool)
        .await
        .map_err(|e| e.to_string())?;
        updated += done.rows_affected() as usize;
    }
    Ok(updated)
}

/// Records the totals every minute while the engine runs.
pub fn spawn(state: &AppState) {
    let state = state.clone();
    tokio::spawn(async move {
        loop {
            tokio::time::sleep(EVERY).await;
            if state.engine.borrow().state == EngineState::Running
                && let Err(e) = record_transfers(&state).await
            {
                tracing::debug!("cannot record upload totals: {e}");
            }
        }
    });
}

/// Counts a download served from a torrent's files. `whole` is false for a
/// later part of a file fetched in pieces, so a file counts once.
pub async fn record_served(pool: &SqlitePool, torrent_id: i64, bytes: u64, whole: bool) {
    let done = sqlx::query(concat!(
        "INSERT INTO snapshot_usage (snapshot_id, served_count, served_bytes, last_used_at)
         SELECT l.snapshot_id, ?2, ?3, ",
        "strftime('%Y-%m-%dT%H:%M:%fZ', 'now')",
        " FROM torrent t JOIN listing l ON l.id = t.listing_id
         WHERE t.id = ?1 AND l.snapshot_id IS NOT NULL
         ON CONFLICT (snapshot_id) DO UPDATE SET
             served_count = served_count + excluded.served_count,
             served_bytes = served_bytes + excluded.served_bytes,
             last_used_at = excluded.last_used_at"
    ))
    .bind(torrent_id)
    .bind(i64::from(whole))
    .bind(i64::try_from(bytes).unwrap_or(i64::MAX))
    .execute(pool)
    .await;
    if let Err(e) = done {
        tracing::debug!("cannot count a download: {e}");
    }
}

/// Counts an opening of a snapshot's page.
pub async fn record_view(pool: &SqlitePool, snapshot_id: i64) {
    let done = sqlx::query(concat!(
        "INSERT INTO snapshot_usage (snapshot_id, views, last_used_at) VALUES (?1, 1, ",
        "strftime('%Y-%m-%dT%H:%M:%fZ', 'now')",
        ") ON CONFLICT (snapshot_id) DO UPDATE SET views = views + 1,
             last_used_at = excluded.last_used_at"
    ))
    .bind(snapshot_id)
    .execute(pool)
    .await;
    if let Err(e) = done {
        tracing::debug!("cannot count a view: {e}");
    }
}

/// The planner's usage signal, 0 to 1: grows with the logarithm of files
/// served, with ten page views counting as one download. 100 downloads or
/// more give 1.
pub fn usage_score(served_count: i64, views: i64) -> f64 {
    let uses = served_count.max(0) as f64 + views.max(0) as f64 / 10.0;
    ((1.0 + uses).ln() / 101f64.ln()).clamp(0.0, 1.0)
}

/// Usage scores of every snapshot used at all.
pub async fn usage_scores(
    pool: &SqlitePool,
) -> Result<std::collections::HashMap<i64, f64>, sqlx::Error> {
    let rows = sqlx::query("SELECT snapshot_id, served_count, views FROM snapshot_usage")
        .fetch_all(pool)
        .await?;
    Ok(rows
        .iter()
        .map(|r| (r.get(0), usage_score(r.get(1), r.get(2))))
        .collect())
}

pub fn routes() -> Router<AppState> {
    Router::new().route("/stats", get(stats))
}

#[derive(Debug, Serialize)]
pub struct TopTorrent {
    pub torrent_id: i64,
    pub label: String,
    pub uploaded_bytes: i64,
    pub downloaded_bytes: i64,
}

#[derive(Debug, Serialize)]
pub struct Move {
    pub job_id: i64,
    pub state: String,
    pub label: String,
    pub progress: Option<serde_json::Value>,
}

#[derive(Debug, Serialize)]
pub struct Stats {
    pub uploaded_bytes: i64,
    pub downloaded_bytes: i64,
    /// Uploaded over downloaded; None before anything was downloaded.
    pub ratio: Option<f64>,
    pub served_count: i64,
    pub served_bytes: i64,
    pub top: Vec<TopTorrent>,
    /// Moves between volumes queued or running.
    pub moves: Vec<Move>,
    /// Downloads larger than a download volume, fetched a few files at a
    /// time and moved to the archive as they finish.
    pub rolling: Vec<Move>,
}

async fn load(pool: &SqlitePool) -> Result<Stats, sqlx::Error> {
    let totals = sqlx::query(
        "SELECT coalesce(sum(uploaded_bytes), 0), coalesce(sum(downloaded_bytes), 0) FROM torrent",
    )
    .fetch_one(pool)
    .await?;
    let served = sqlx::query(
        "SELECT coalesce(sum(served_count), 0), coalesce(sum(served_bytes), 0) FROM snapshot_usage",
    )
    .fetch_one(pool)
    .await?;
    let top = sqlx::query(concat!(
        "SELECT t.id, ",
        "coalesce(s.repo_id || coalesce(' (' || l.subset || ')', ''), t.name, t.infohash_v2, t.infohash_v1)",
        ", t.uploaded_bytes, t.downloaded_bytes FROM torrent t
         LEFT JOIN listing l ON l.id = t.listing_id LEFT JOIN snapshot s ON s.id = l.snapshot_id
         WHERE t.uploaded_bytes > 0 ORDER BY t.uploaded_bytes DESC LIMIT 10"
    ))
    .fetch_all(pool)
    .await?;
    let moves = sqlx::query(concat!(
        "SELECT j.id, j.state, ",
        "coalesce(s.repo_id || coalesce(' (' || l.subset || ')', ''), t.name, t.infohash_v2, t.infohash_v1)",
        ", j.progress_json FROM job j JOIN torrent t ON t.id = j.torrent_id
         LEFT JOIN listing l ON l.id = t.listing_id LEFT JOIN snapshot s ON s.id = l.snapshot_id
         WHERE j.kind = 'migrate' AND j.state IN ('queued', 'running') ORDER BY j.id"
    ))
    .fetch_all(pool)
    .await?;
    let rolling = sqlx::query(concat!(
        "SELECT j.id, j.state, ",
        "coalesce(s.repo_id || coalesce(' (' || l.subset || ')', ''), t.name, t.infohash_v2, t.infohash_v1)",
        ", j.progress_json FROM job j JOIN torrent t ON t.id = j.torrent_id
         LEFT JOIN listing l ON l.id = t.listing_id LEFT JOIN snapshot s ON s.id = l.snapshot_id
         WHERE j.kind = 'acquire' AND j.state IN ('queued', 'running')
           AND json_extract(j.progress_json, '$.rolling') = 1 ORDER BY j.id"
    ))
    .fetch_all(pool)
    .await?;
    let as_move = |r: &sqlx::sqlite::SqliteRow| Move {
        job_id: r.get(0),
        state: r.get(1),
        label: r.get::<Option<String>, _>(2).unwrap_or_default(),
        progress: r
            .get::<Option<String>, _>(3)
            .and_then(|p| serde_json::from_str(&p).ok()),
    };
    let uploaded: i64 = totals.get(0);
    let downloaded: i64 = totals.get(1);
    Ok(Stats {
        uploaded_bytes: uploaded,
        downloaded_bytes: downloaded,
        ratio: (downloaded > 0).then(|| uploaded as f64 / downloaded as f64),
        served_count: served.get(0),
        served_bytes: served.get(1),
        top: top
            .iter()
            .map(|r| TopTorrent {
                torrent_id: r.get(0),
                label: r.get::<Option<String>, _>(1).unwrap_or_default(),
                uploaded_bytes: r.get(2),
                downloaded_bytes: r.get(3),
            })
            .collect(),
        moves: moves.iter().map(as_move).collect(),
        rolling: rolling.iter().map(as_move).collect(),
    })
}

async fn stats(State(state): State<AppState>) -> Response {
    match load(&state.pool).await {
        Ok(s) => Json(s).into_response(),
        Err(e) => {
            tracing::error!("cannot read stats: {e}");
            error(StatusCode::INTERNAL_SERVER_ERROR, "cannot read stats")
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn usage_grows_slowly_and_stops_at_one() {
        assert_eq!(usage_score(0, 0), 0.0);
        assert!(usage_score(1, 0) > 0.1);
        assert!(usage_score(10, 0) > usage_score(1, 0));
        assert!((usage_score(0, 10) - usage_score(1, 0)).abs() < 1e-9);
        assert_eq!(usage_score(100, 0), 1.0);
        assert_eq!(usage_score(10_000, 0), 1.0);
    }
}
