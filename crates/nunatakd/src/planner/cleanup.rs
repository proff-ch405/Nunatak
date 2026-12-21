//! Held torrents, as the planner sees them, and their removal.

use std::path::{Path, PathBuf};

use sqlx::{Row, SqlitePool};

use super::decide::HeldItem;
use super::score::{Intent, Signals};
use crate::AppState;
use crate::jobs::acquire::relative;
use crate::storage::ledger;

/// Every torrent Nunatak holds and seeds, with what scoring needs.
pub async fn held(pool: &SqlitePool) -> Result<Vec<HeldItem>, sqlx::Error> {
    let rows = sqlx::query(concat!(
        "SELECT p.torrent_id, pr.name, l.external_id, s.repo_id, v.name,
                (SELECT coalesce(sum(f.size), 0) FROM torrent_file f WHERE f.torrent_id = t.id AND f.wanted = 1),
                l.id IS NULL OR l.stale_count > 0 OR t.superseded_by IS NOT NULL,
                EXISTS (SELECT 1 FROM job j WHERE j.torrent_id = t.id
                        AND j.state IN ('queued', 'running')),
                l.tier, l.seeders, l.slice_min_seeders,
                ",
        crate::intents_sql!(),
        ",
         (SELECT u.served_count FROM snapshot_usage u WHERE u.snapshot_id = s.id),
         (SELECT u.views FROM snapshot_usage u WHERE u.snapshot_id = s.id)",
        "
         FROM placement p
         JOIN torrent t ON t.id = p.torrent_id
         JOIN volume v ON v.id = p.volume_id
         LEFT JOIN listing l ON l.id = t.listing_id
         LEFT JOIN provider pr ON pr.id = l.provider_id
         LEFT JOIN snapshot s ON s.id = l.snapshot_id
         WHERE p.engine_state = 'seeding'"
    ))
    .fetch_all(pool)
    .await?;
    Ok(rows
        .iter()
        .map(|row| {
            let intents: Option<String> = row.get(11);
            HeldItem {
                torrent_id: row.get(0),
                provider: row.get(1),
                external_id: row.get(2),
                repo_id: row.get(3),
                volume: row.get(4),
                size: u64::try_from(row.get::<i64, _>(5)).unwrap_or(0),
                obsolete: row.get(6),
                busy: row.get(7),
                signals: Signals {
                    tier: row.get(8),
                    seeders: row.get(9),
                    slice_min_seeders: row.get(10),
                    intent: intents
                        .as_deref()
                        .unwrap_or("")
                        .split(',')
                        .filter_map(Intent::parse)
                        .max(),
                    usage: crate::stats::usage_score(
                        row.get::<Option<i64>, _>(12).unwrap_or(0),
                        row.get::<Option<i64>, _>(13).unwrap_or(0),
                    ),
                    bytes_to_fetch: 0,
                },
            }
        })
        .collect())
}

#[derive(Debug, thiserror::Error)]
pub enum RemoveError {
    #[error("torrent {0} is not held, or a job is working on it")]
    NotRemovable(i64),
    #[error(transparent)]
    Db(#[from] sqlx::Error),
    #[error("cannot delete {path}: {source}")]
    Io {
        path: String,
        source: std::io::Error,
    },
    #[error(transparent)]
    Ledger(#[from] ledger::LedgerError),
}

/// Stops seeding a held torrent and deletes its files. Refuses one that a
/// job is working on. The catalog keeps its listing, so it can be fetched
/// again later.
pub async fn remove(state: &AppState, torrent_id: i64) -> Result<u64, RemoveError> {
    let row = sqlx::query(
        "SELECT p.engine_name, p.save_path, p.volume_id, v.path,
                (SELECT coalesce(sum(f.size), 0) FROM torrent_file f WHERE f.torrent_id = p.torrent_id AND f.wanted = 1)
         FROM placement p JOIN volume v ON v.id = p.volume_id
         WHERE p.torrent_id = ?1 AND p.engine_state = 'seeding'
           AND NOT EXISTS (SELECT 1 FROM job j WHERE j.torrent_id = p.torrent_id
                           AND j.state IN ('queued', 'running'))",
    )
    .bind(torrent_id)
    .fetch_optional(&state.pool)
    .await?
    .ok_or(RemoveError::NotRemovable(torrent_id))?;
    let engine_name: Option<String> = row.get(0);
    let save_path = PathBuf::from(row.get::<String, _>(1));
    let volume_id: i64 = row.get(2);
    let volume_path: String = row.get(3);
    let size = u64::try_from(row.get::<i64, _>(4)).unwrap_or(0);

    // Out of the database first, so nothing serves or plans with it while
    // the files go.
    sqlx::query("UPDATE placement SET engine_state = 'removing' WHERE torrent_id = ?1")
        .bind(torrent_id)
        .execute(&state.pool)
        .await?;
    if let Some(name) = engine_name
        && let Err(e) = state.torrents.remove(&name, false).await
    {
        // The engine drops torrents Nunatak no longer holds when it starts.
        tracing::warn!(
            torrent = torrent_id,
            "cannot remove the torrent from the engine: {e}"
        );
    }
    match tokio::fs::remove_dir_all(&save_path).await {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(source) => {
            return Err(RemoveError::Io {
                path: save_path.display().to_string(),
                source,
            });
        }
    }
    let prefix = relative(Path::new(&volume_path), &save_path);
    let mut tx = crate::db::begin_write(&state.pool).await?;
    sqlx::query(
        "DELETE FROM replica WHERE volume_id = ?1 AND rel_path > ?2 || '/' AND rel_path < ?2 || '0'",
    )
    .bind(volume_id)
    .bind(&prefix)
    .execute(&mut *tx)
    .await?;
    sqlx::query("DELETE FROM placement WHERE torrent_id = ?1")
        .bind(torrent_id)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    ledger::remove_usage(&state.pool, volume_id, size).await?;
    tracing::info!(torrent = torrent_id, bytes = size, "torrent removed");
    Ok(size)
}
