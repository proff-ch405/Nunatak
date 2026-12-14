//! The active set: how many finished torrents seed at once. See
//! docs/architecture.md, section 5 (Seed).
//!
//! With `[engine] max_active_seeds` set, Nunatak keeps that many finished
//! torrents running and pauses the rest. The torrents whose swarms have the
//! fewest seeders run first, since they need it most; among equals, those
//! uploading now stay on. Downloads are never paused here. The torrents
//! libtorrent would queue on its own are not, as the engine turns its
//! queueing off.

use std::time::Duration;

use crate::AppState;
use crate::engine::{EngineError, State};

const EVERY: Duration = Duration::from_secs(5 * 60);

/// A finished torrent Nunatak holds, as the ranking sees it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Seed {
    pub torrent: String,
    pub paused: bool,
    /// Seeders in the swarm according to the catalog; `None` when unknown,
    /// which ranks first.
    pub seeders: Option<i64>,
    pub upload_rate: u64,
}

/// Which torrents to pause and which to resume so that at most `limit` run.
pub fn plan(mut seeds: Vec<Seed>, limit: usize) -> (Vec<String>, Vec<String>) {
    seeds.sort_by(|a, b| {
        let need = |s: &Seed| s.seeders.unwrap_or(-1);
        need(a)
            .cmp(&need(b))
            .then(b.upload_rate.cmp(&a.upload_rate))
            .then(a.torrent.cmp(&b.torrent))
    });
    let mut pause = Vec::new();
    let mut resume = Vec::new();
    for (i, s) in seeds.into_iter().enumerate() {
        match (i < limit, s.paused) {
            (true, true) => resume.push(s.torrent),
            (false, false) => pause.push(s.torrent),
            _ => {}
        }
    }
    (pause, resume)
}

/// Pauses and resumes finished torrents so at most `limit` seed. Returns
/// how many were paused and resumed.
pub async fn balance(state: &AppState, limit: usize) -> Result<(usize, usize), EngineError> {
    let status = state.torrents.status().await?;
    let held: Vec<(String, Option<i64>)> = sqlx::query_as(
        "SELECT p.engine_name, l.seeders FROM placement p
         JOIN torrent t ON t.id = p.torrent_id
         LEFT JOIN listing l ON l.id = t.listing_id
         WHERE p.engine_name IS NOT NULL AND p.engine_state = 'seeding'",
    )
    .fetch_all(&state.pool)
    .await
    .map_err(|e| EngineError::Unavailable(format!("database: {e}")))?;
    let seeds: Vec<Seed> = status
        .into_iter()
        .filter_map(|t| {
            let seeders = held.iter().find(|(n, _)| *n == t.torrent)?.1;
            Some(Seed {
                torrent: t.torrent,
                paused: t.paused,
                seeders,
                upload_rate: t.upload_rate,
            })
        })
        .collect();
    let (pause, resume) = plan(seeds, limit);
    for torrent in &pause {
        state
            .torrents
            .request(nunatak_engine_proto::Command::Pause {
                torrent: torrent.clone(),
            })
            .await?;
    }
    for torrent in &resume {
        state
            .torrents
            .request(nunatak_engine_proto::Command::Resume {
                torrent: torrent.clone(),
            })
            .await?;
    }
    if !pause.is_empty() || !resume.is_empty() {
        tracing::info!(
            paused = pause.len(),
            resumed = resume.len(),
            limit,
            "balanced the active seeding set"
        );
    }
    Ok((pause.len(), resume.len()))
}

/// Balances every few minutes while the engine runs. A limit of 0 turns
/// this off.
pub fn spawn(state: &AppState) {
    let state = state.clone();
    tokio::spawn(async move {
        let mut was_limited = false;
        loop {
            // Read each round: the admin can change it while Nunatak runs.
            let limit = state.transfers.get().max_active_seeds;
            // With no limit, resume what an earlier limit paused, once.
            let effective = match (limit, was_limited) {
                (0, true) => Some(usize::MAX),
                (0, false) => None,
                (n, _) => Some(n as usize),
            };
            was_limited = limit > 0;
            if let Some(limit) = effective
                && state.engine.borrow().state == State::Running
                && let Err(e) = balance(&state, limit).await
            {
                tracing::warn!("cannot balance the active seeding set: {e}");
            }
            tokio::time::sleep(EVERY).await;
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn seed(name: &str, paused: bool, seeders: Option<i64>, up: u64) -> Seed {
        Seed {
            torrent: name.into(),
            paused,
            seeders,
            upload_rate: up,
        }
    }

    #[test]
    fn the_rarest_seed_first_and_the_rest_pause() {
        let seeds = vec![
            seed("common", false, Some(40), 0),
            seed("rare", true, Some(1), 0),
            seed("unknown", false, None, 0),
            seed("busy", false, Some(5), 900),
            seed("idle", false, Some(5), 0),
        ];
        let (pause, resume) = plan(seeds, 3);
        assert_eq!(resume, vec!["rare"]);
        assert_eq!(pause, vec!["idle", "common"]);
    }

    #[test]
    fn nothing_changes_within_the_limit() {
        let seeds = vec![seed("a", false, Some(1), 0), seed("b", false, Some(2), 0)];
        assert_eq!(plan(seeds, 5), (vec![], vec![]));
    }
}
