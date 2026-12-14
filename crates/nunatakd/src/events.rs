//! `GET /api/v1/events`: server-sent events telling the web UI what changed,
//! so it reloads at once instead of waiting for its next poll. See
//! docs/architecture.md, §8.
//!
//! Each connection checks a small summary of each area once a second and
//! sends the area's name when its summary changes: `jobs`, `torrents`,
//! `storage`, `audit`, `vpn` or `engine`. Events carry no data beyond that;
//! the page fetches what it shows through the usual routes. The queries are
//! cheap aggregates, and only the admin can connect.

use std::convert::Infallible;
use std::time::Duration;

use axum::extract::State;
use axum::response::sse::{Event, KeepAlive, Sse};
use futures_util::Stream;
use sqlx::SqlitePool;

use crate::AppState;

const EVERY: Duration = Duration::from_secs(1);

pub const TOPICS: [&str; 6] = ["jobs", "torrents", "storage", "audit", "vpn", "engine"];

async fn summaries(state: &AppState) -> [String; 6] {
    async fn one(pool: &SqlitePool, sql: &'static str) -> String {
        sqlx::query_scalar::<_, String>(sql)
            .fetch_one(pool)
            .await
            .unwrap_or_default()
    }
    let pool = &state.pool;
    [
        one(
            pool,
            "SELECT count(*) || '/' || coalesce(max(updated_at), '') FROM job",
        )
        .await,
        one(
            pool,
            "SELECT count(*) || '/' || total(length(engine_state) * torrent_id)
                 || '/' || coalesce(group_concat(engine_name, ''), '') FROM placement",
        )
        .await,
        one(
            pool,
            "SELECT (SELECT total(used_bytes) FROM volume) || '/'
                 || (SELECT total(bytes) FROM reservation)",
        )
        .await,
        one(pool, "SELECT coalesce(max(id), 0) || '' FROM audit_log").await,
        serde_json::to_string(&*state.vpn.borrow()).unwrap_or_default(),
        serde_json::to_string(&*state.engine.borrow()).unwrap_or_default(),
    ]
}

pub async fn events(
    State(state): State<AppState>,
) -> Sse<impl Stream<Item = Result<Event, Infallible>>> {
    let first = summaries(&state).await;
    let stream = futures_util::stream::unfold(
        (state, first, Vec::<&'static str>::new()),
        |(state, mut last, mut pending)| async move {
            loop {
                if let Some(topic) = pending.pop() {
                    let event = Event::default().event("change").data(topic);
                    return Some((Ok(event), (state, last, pending)));
                }
                tokio::time::sleep(EVERY).await;
                let now = summaries(&state).await;
                for (i, topic) in TOPICS.iter().enumerate() {
                    if now[i] != last[i] {
                        pending.push(topic);
                    }
                }
                last = now;
            }
        },
    );
    Sse::new(stream).keep_alive(KeepAlive::default())
}
