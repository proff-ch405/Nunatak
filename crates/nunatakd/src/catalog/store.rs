//! Writes catalog items to the database.
//!
//! A full sync upserts items in batches of [`BATCH`], each its own
//! transaction, so no sync holds the database's write lock for long and
//! other writers (and shutdown) wait at most one batch. Listings the provider
//! no longer reports are not deleted: their `stale_count` goes up by one per
//! sync, so planning can wait for several misses in a row before acting.

use sqlx::{Row, SqliteConnection, SqlitePool};

use super::{CatalogItem, FileEntry, TorrentRef};

macro_rules! now {
    () => {
        "strftime('%Y-%m-%dT%H:%M:%fZ', 'now')"
    };
}

/// Items written per transaction during a sync.
pub const BATCH: usize = 100;
/// Pause between batches. SQLite's busy handler checks a waiting writer's
/// turn about every 100 ms; without a gap at least that long, a sync that
/// takes the lock again at once can starve other writers until they fail
/// with "database is locked".
const BATCH_GAP: std::time::Duration = std::time::Duration::from_millis(110);

#[derive(Debug, thiserror::Error)]
pub enum StoreError {
    #[error("value {0} does not fit the database")]
    TooLarge(u64),
    #[error(transparent)]
    Db(#[from] sqlx::Error),
}

fn to_i64(n: u64) -> Result<i64, StoreError> {
    i64::try_from(n).map_err(|_| StoreError::TooLarge(n))
}

fn opt_i64(n: Option<u64>) -> Result<Option<i64>, StoreError> {
    n.map(to_i64).transpose()
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, serde::Serialize)]
pub struct SyncStats {
    pub items: u64,
    pub new_listings: u64,
    /// Listings whose file lists were written (new or changed).
    pub file_lists_written: u64,
    pub files_written: u64,
    /// Listings missing from this sync, now counted as stale once more.
    pub marked_stale: u64,
    /// The sync returned far fewer items than before, so stale marking was
    /// skipped in case the provider's answer was incomplete.
    pub stale_marking_skipped: bool,
}

/// Returns the provider's row ID, creating the row if needed.
pub async fn ensure_provider(pool: &SqlitePool, kind: &str, name: &str) -> Result<i64, StoreError> {
    let row = sqlx::query(
        "INSERT INTO provider (kind, name) VALUES (?1, ?2)
         ON CONFLICT (name) DO UPDATE SET kind = excluded.kind
         RETURNING id",
    )
    .bind(kind)
    .bind(name)
    .fetch_one(pool)
    .await?;
    Ok(row.get(0))
}

/// The stored ETag (or other sync token) for a provider.
pub async fn sync_token(pool: &SqlitePool, provider_id: i64) -> Result<Option<String>, StoreError> {
    let row = sqlx::query("SELECT sync_token FROM provider WHERE id = ?1")
        .bind(provider_id)
        .fetch_one(pool)
        .await?;
    Ok(row.get(0))
}

pub async fn record_attempt(pool: &SqlitePool, provider_id: i64) -> Result<(), StoreError> {
    sqlx::query(concat!(
        "UPDATE provider SET last_attempt_at = ",
        now!(),
        " WHERE id = ?1"
    ))
    .bind(provider_id)
    .execute(pool)
    .await?;
    Ok(())
}

pub async fn record_error(
    pool: &SqlitePool,
    provider_id: i64,
    error: &str,
) -> Result<(), StoreError> {
    sqlx::query("UPDATE provider SET last_error = ?2 WHERE id = ?1")
        .bind(provider_id)
        .bind(error)
        .execute(pool)
        .await?;
    Ok(())
}

/// Records a sync that found nothing new (for example HTTP 304).
pub async fn record_unchanged(pool: &SqlitePool, provider_id: i64) -> Result<(), StoreError> {
    sqlx::query(concat!(
        "UPDATE provider SET last_sync_at = ",
        now!(),
        ", last_error = NULL WHERE id = ?1"
    ))
    .bind(provider_id)
    .execute(pool)
    .await?;
    Ok(())
}

async fn find_or_create_snapshot(
    conn: &mut SqliteConnection,
    item: &CatalogItem,
) -> Result<i64, StoreError> {
    if let Some(rev) = &item.revision {
        let found = sqlx::query(
            "SELECT id FROM snapshot WHERE repo_type = ?1 AND repo_id = ?2 AND revision = ?3",
        )
        .bind(item.repo_type.as_str())
        .bind(&item.repo_id)
        .bind(rev)
        .fetch_optional(&mut *conn)
        .await?;
        if let Some(row) = found {
            return Ok(row.get(0));
        }
    }
    let row = sqlx::query(
        "INSERT INTO snapshot (repo_type, repo_id, revision) VALUES (?1, ?2, ?3) RETURNING id",
    )
    .bind(item.repo_type.as_str())
    .bind(&item.repo_id)
    .bind(&item.revision)
    .fetch_one(&mut *conn)
    .await?;
    Ok(row.get(0))
}

async fn write_file(
    conn: &mut SqliteConnection,
    snapshot_id: i64,
    file: &FileEntry,
) -> Result<(), StoreError> {
    let size = to_i64(file.size)?;
    let blob_id: Option<i64> = match &file.sha256 {
        Some(sha) => Some(
            sqlx::query(
                "INSERT INTO blob (sha256, size) VALUES (?1, ?2)
                 ON CONFLICT (sha256, size) DO UPDATE SET size = excluded.size
                 RETURNING id",
            )
            .bind(sha)
            .bind(size)
            .fetch_one(&mut *conn)
            .await?
            .get(0),
        ),
        None => None,
    };
    sqlx::query(
        "INSERT INTO snapshot_file (snapshot_id, path, size, blob_id, format)
         VALUES (?1, ?2, ?3, ?4, ?5)
         ON CONFLICT (snapshot_id, path) DO UPDATE SET
             size = excluded.size,
             blob_id = coalesce(excluded.blob_id, snapshot_file.blob_id),
             format = coalesce(excluded.format, snapshot_file.format)",
    )
    .bind(snapshot_id)
    .bind(&file.path)
    .bind(size)
    .bind(blob_id)
    .bind(&file.format)
    .execute(&mut *conn)
    .await?;
    Ok(())
}

async fn write_torrent(
    conn: &mut SqliteConnection,
    listing_id: i64,
    t: &TorrentRef,
) -> Result<(), StoreError> {
    let webseeds = serde_json::to_string(&t.webseeds).unwrap_or_else(|_| "[]".into());
    let existing = sqlx::query(
        "SELECT id FROM torrent
         WHERE (?1 IS NOT NULL AND infohash_v2 = ?1) OR (?2 IS NOT NULL AND infohash_v1 = ?2)",
    )
    .bind(&t.infohash_v2)
    .bind(&t.infohash_v1)
    .fetch_optional(&mut *conn)
    .await?;
    match existing {
        Some(row) => {
            let id: i64 = row.get(0);
            sqlx::query(
                "UPDATE torrent SET listing_id = ?2,
                     infohash_v1 = coalesce(?3, infohash_v1),
                     infohash_v2 = coalesce(?4, infohash_v2),
                     name = coalesce(?5, name),
                     piece_length = coalesce(?6, piece_length),
                     magnet = coalesce(?7, magnet),
                     webseeds_json = ?8
                 WHERE id = ?1",
            )
            .bind(id)
            .bind(listing_id)
            .bind(&t.infohash_v1)
            .bind(&t.infohash_v2)
            .bind(&t.name)
            .bind(opt_i64(t.piece_length)?)
            .bind(&t.magnet)
            .bind(webseeds)
            .execute(&mut *conn)
            .await?;
        }
        None => {
            sqlx::query(
                "INSERT INTO torrent
                     (listing_id, infohash_v1, infohash_v2, name, piece_length, magnet, webseeds_json)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            )
            .bind(listing_id)
            .bind(&t.infohash_v1)
            .bind(&t.infohash_v2)
            .bind(&t.name)
            .bind(opt_i64(t.piece_length)?)
            .bind(&t.magnet)
            .bind(webseeds)
            .execute(&mut *conn)
            .await?;
        }
    }
    Ok(())
}

/// Writes one item. `generation` marks it as seen in that sync.
async fn upsert_item(
    conn: &mut SqliteConnection,
    provider_id: i64,
    item: &CatalogItem,
    generation: i64,
    stats: &mut SyncStats,
) -> Result<(), StoreError> {
    let existing = sqlx::query(
        "SELECT snapshot_id, provider_updated_at FROM listing
         WHERE provider_id = ?1 AND external_id = ?2",
    )
    .bind(provider_id)
    .bind(&item.external_id)
    .fetch_optional(&mut *conn)
    .await?;
    let (snapshot_id, files_changed) = match existing {
        Some(row) => {
            let snapshot: Option<i64> = row.get(0);
            let updated: Option<String> = row.get(1);
            let snapshot = match snapshot {
                Some(id) => id,
                None => find_or_create_snapshot(&mut *conn, item).await?,
            };
            let changed = item.provider_updated_at.is_none() || updated != item.provider_updated_at;
            (snapshot, changed)
        }
        None => {
            stats.new_listings += 1;
            (find_or_create_snapshot(&mut *conn, item).await?, true)
        }
    };

    let whole_size = if item.subset.is_none() {
        opt_i64(item.size_bytes)?
    } else {
        None
    };
    sqlx::query(
        "UPDATE snapshot SET license = coalesce(?2, license),
             total_size = coalesce(?3, total_size)
         WHERE id = ?1",
    )
    .bind(snapshot_id)
    .bind(&item.license)
    .bind(whole_size)
    .execute(&mut *conn)
    .await?;

    if files_changed {
        stats.file_lists_written += 1;
        for file in &item.files {
            write_file(&mut *conn, snapshot_id, file).await?;
            stats.files_written += 1;
        }
    }

    let listing_id: i64 = sqlx::query(concat!(
        "INSERT INTO listing (provider_id, snapshot_id, external_id, tier, health, seeders,
             leechers, verified_witnesses, security_status, raw_json, subset, size_bytes,
             file_count, ready, slice_min_seeders, provider_updated_at, seen_generation,
             stale_count, updated_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, 0, ",
        now!(),
        ")
         ON CONFLICT (provider_id, external_id) DO UPDATE SET
             snapshot_id = excluded.snapshot_id,
             tier = excluded.tier,
             health = excluded.health,
             seeders = excluded.seeders,
             leechers = excluded.leechers,
             verified_witnesses = excluded.verified_witnesses,
             security_status = excluded.security_status,
             raw_json = excluded.raw_json,
             subset = excluded.subset,
             size_bytes = excluded.size_bytes,
             file_count = excluded.file_count,
             ready = excluded.ready,
             slice_min_seeders = excluded.slice_min_seeders,
             provider_updated_at = excluded.provider_updated_at,
             seen_generation = excluded.seen_generation,
             stale_count = 0,
             updated_at = excluded.updated_at
         RETURNING id"
    ))
    .bind(provider_id)
    .bind(snapshot_id)
    .bind(&item.external_id)
    .bind(item.tier)
    .bind(&item.health)
    .bind(item.seeders)
    .bind(item.leechers)
    .bind(item.verified_witnesses)
    .bind(&item.security_status)
    .bind(&item.raw_json)
    .bind(&item.subset)
    .bind(opt_i64(item.size_bytes)?)
    .bind(to_i64(item.files.len() as u64)?)
    .bind(item.ready)
    .bind(item.slice_min_seeders)
    .bind(&item.provider_updated_at)
    .bind(generation)
    .fetch_one(&mut *conn)
    .await?
    .get(0);

    if let Some(t) = &item.torrent {
        write_torrent(&mut *conn, listing_id, t).await?;
    }
    Ok(())
}

/// Applies a complete catalog from one provider.
///
/// `items` must be everything the provider currently lists: listings not in
/// it are counted as stale. `token` (an ETag, for example) is stored for the
/// next conditional request.
pub async fn apply_full_sync(
    pool: &SqlitePool,
    provider_id: i64,
    items: &[CatalogItem],
    token: Option<&str>,
) -> Result<SyncStats, StoreError> {
    let mut stats = SyncStats {
        items: items.len() as u64,
        ..SyncStats::default()
    };
    let mut tx = crate::db::begin_write(pool).await?;
    // Timestamps cannot tell two syncs in the same millisecond apart; a
    // counter can.
    let generation: i64 = sqlx::query(
        "UPDATE provider SET sync_generation = sync_generation + 1 WHERE id = ?1
         RETURNING sync_generation",
    )
    .bind(provider_id)
    .fetch_one(&mut *tx)
    .await?
    .get(0);
    let previous: i64 =
        sqlx::query("SELECT count(*) FROM listing WHERE provider_id = ?1 AND stale_count = 0")
            .bind(provider_id)
            .fetch_one(&mut *tx)
            .await?
            .get(0);

    tx.commit().await?;

    // An interrupted sync leaves some items seen in this generation; the
    // next one starts a new generation and sees them all again.
    for batch in items.chunks(BATCH) {
        let mut tx = crate::db::begin_write(pool).await?;
        for item in batch {
            upsert_item(&mut tx, provider_id, item, generation, &mut stats).await?;
        }
        tx.commit().await?;
        if items.len() > BATCH {
            tokio::time::sleep(BATCH_GAP).await;
        }
    }

    let mut tx = crate::db::begin_write(pool).await?;
    // Guard against a truncated answer marking most of the catalog stale.
    if previous == 0 || (items.len() as i64) * 2 >= previous {
        stats.marked_stale = sqlx::query(
            "UPDATE listing SET stale_count = stale_count + 1
             WHERE provider_id = ?1 AND seen_generation < ?2",
        )
        .bind(provider_id)
        .bind(generation)
        .execute(&mut *tx)
        .await?
        .rows_affected();
    } else {
        stats.stale_marking_skipped = true;
    }

    sqlx::query(concat!(
        "UPDATE provider SET last_sync_at = ",
        now!(),
        ", last_error = NULL, sync_token = coalesce(?2, sync_token) WHERE id = ?1"
    ))
    .bind(provider_id)
    .bind(token)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(stats)
}

/// Adds or updates some of a provider's listings, from a source that is not
/// a complete catalog (a feed of recent items, for example). Nothing is
/// marked stale.
pub async fn apply_listings(
    pool: &SqlitePool,
    provider_id: i64,
    items: &[CatalogItem],
) -> Result<SyncStats, StoreError> {
    let mut stats = SyncStats {
        items: items.len() as u64,
        ..SyncStats::default()
    };
    let generation: i64 = sqlx::query("SELECT sync_generation FROM provider WHERE id = ?1")
        .bind(provider_id)
        .fetch_one(pool)
        .await?
        .get(0);
    for batch in items.chunks(BATCH) {
        let mut tx = crate::db::begin_write(pool).await?;
        for item in batch {
            upsert_item(&mut tx, provider_id, item, generation, &mut stats).await?;
        }
        tx.commit().await?;
        if items.len() > BATCH {
            tokio::time::sleep(BATCH_GAP).await;
        }
    }
    Ok(stats)
}

/// Updates the swarm counts of a listing that is already stored. Returns
/// false if there is no such listing.
pub async fn update_swarm(
    pool: &SqlitePool,
    provider_id: i64,
    external_id: &str,
    seeders: Option<i64>,
    leechers: Option<i64>,
) -> Result<bool, StoreError> {
    let done = sqlx::query(concat!(
        "UPDATE listing SET seeders = coalesce(?3, seeders), leechers = coalesce(?4, leechers),
             stale_count = 0, updated_at = ",
        now!(),
        " WHERE provider_id = ?1 AND external_id = ?2"
    ))
    .bind(provider_id)
    .bind(external_id)
    .bind(seeders)
    .bind(leechers)
    .execute(pool)
    .await?;
    Ok(done.rows_affected() > 0)
}

/// Records a successful sync of a source that is not a complete catalog.
pub async fn record_synced(pool: &SqlitePool, provider_id: i64) -> Result<(), StoreError> {
    record_unchanged(pool, provider_id).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::catalog::RepoType;
    use crate::db;

    fn item(external_id: &str, repo: &str, files: &[(&str, &str)]) -> CatalogItem {
        CatalogItem {
            external_id: external_id.into(),
            repo_type: RepoType::Model,
            repo_id: repo.into(),
            revision: Some("a".repeat(40)),
            license: Some("mit".into()),
            subset: None,
            size_bytes: Some(files.len() as u64 * 10),
            files: files
                .iter()
                .map(|(p, sha)| FileEntry {
                    path: (*p).into(),
                    size: 10,
                    sha256: Some((*sha).repeat(64)),
                    pieces_root: None,
                    format: None,
                })
                .collect(),
            torrent: Some(TorrentRef {
                infohash_v1: Some(external_id.repeat(40)),
                infohash_v2: Some(external_id.repeat(64)),
                name: Some("n".into()),
                piece_length: Some(16384),
                magnet: None,
                webseeds: vec![],
            }),
            tier: Some(1),
            health: Some("endangered".into()),
            seeders: Some(1),
            leechers: None,
            slice_min_seeders: None,
            verified_witnesses: Some(1),
            security_status: Some("safe".into()),
            ready: true,
            provider_updated_at: Some("2026-01-01T00:00:00Z".into()),
            raw_json: None,
        }
    }

    async fn count(pool: &SqlitePool, sql: &'static str) -> i64 {
        sqlx::query(sql).fetch_one(pool).await.unwrap().get(0)
    }

    fn numbered(i: usize) -> CatalogItem {
        let mut it = item("x", &format!("o/m{i}"), &[("w.bin", "3")]);
        it.external_id = format!("id{i}");
        let t = it.torrent.as_mut().unwrap();
        t.infohash_v1 = Some(format!("{i:040x}"));
        t.infohash_v2 = Some(format!("{i:064x}"));
        it
    }

    #[tokio::test]
    async fn a_sync_larger_than_one_batch_is_written_whole_and_marks_stale() {
        let pool = db::open_in_memory().await.unwrap();
        let p = ensure_provider(&pool, "test", "test").await.unwrap();
        let all: Vec<_> = (0..BATCH * 2 + 50).map(numbered).collect();
        let s1 = apply_full_sync(&pool, p, &all, None).await.unwrap();
        assert_eq!(s1.new_listings, all.len() as u64);
        assert_eq!(
            count(&pool, "SELECT count(*) FROM listing").await,
            all.len() as i64
        );

        // The next sync lists all but the first BATCH: only those go stale.
        let s2 = apply_full_sync(&pool, p, &all[BATCH..], None)
            .await
            .unwrap();
        assert_eq!(s2.marked_stale, BATCH as u64);
        assert_eq!(
            count(&pool, "SELECT count(*) FROM listing WHERE stale_count > 0").await,
            BATCH as i64
        );
    }

    #[tokio::test]
    async fn sync_is_idempotent_and_dedupes_blobs() {
        let pool = db::open_in_memory().await.unwrap();
        let p = ensure_provider(&pool, "test", "test").await.unwrap();
        // Two listings of different repos share one blob.
        let items = [
            item("a", "o/one", &[("x.bin", "1"), ("y.bin", "2")]),
            item("b", "o/two", &[("z.bin", "1")]),
        ];

        let s1 = apply_full_sync(&pool, p, &items, Some("etag-1"))
            .await
            .unwrap();
        let s2 = apply_full_sync(&pool, p, &items, None).await.unwrap();

        assert_eq!((s1.new_listings, s1.files_written), (2, 3));
        assert_eq!(
            (s2.new_listings, s2.file_lists_written),
            (0, 0),
            "unchanged lists are skipped"
        );
        assert_eq!(count(&pool, "SELECT count(*) FROM blob").await, 2);
        assert_eq!(count(&pool, "SELECT count(*) FROM snapshot").await, 2);
        assert_eq!(count(&pool, "SELECT count(*) FROM snapshot_file").await, 3);
        assert_eq!(count(&pool, "SELECT count(*) FROM torrent").await, 2);
        assert_eq!(
            sync_token(&pool, p).await.unwrap().as_deref(),
            Some("etag-1")
        );
    }

    #[tokio::test]
    async fn parts_of_one_snapshot_share_it() {
        let pool = db::open_in_memory().await.unwrap();
        let p = ensure_provider(&pool, "test", "test").await.unwrap();
        let mut one = item("a", "o/big", &[("data/1", "1")]);
        one.subset = Some("p1".into());
        let mut two = item("b", "o/big", &[("data/2", "2")]);
        two.subset = Some("p2".into());

        apply_full_sync(&pool, p, &[one, two], None).await.unwrap();

        assert_eq!(count(&pool, "SELECT count(*) FROM snapshot").await, 1);
        assert_eq!(count(&pool, "SELECT count(*) FROM listing").await, 2);
        assert_eq!(count(&pool, "SELECT count(*) FROM snapshot_file").await, 2);
        // A part's size is not the whole snapshot's size.
        assert_eq!(
            count(
                &pool,
                "SELECT count(*) FROM snapshot WHERE total_size IS NULL"
            )
            .await,
            1
        );
    }

    #[tokio::test]
    async fn missing_listings_become_stale_unless_the_answer_looks_truncated() {
        let pool = db::open_in_memory().await.unwrap();
        let p = ensure_provider(&pool, "test", "test").await.unwrap();
        let all: Vec<_> = (0..4)
            .map(|i| item(&i.to_string(), &format!("o/r{i}"), &[]))
            .collect();
        apply_full_sync(&pool, p, &all, None).await.unwrap();

        // Three of four still listed: one goes stale.
        let s = apply_full_sync(&pool, p, &all[..3], None).await.unwrap();
        assert_eq!(s.marked_stale, 1);
        // Back again: stale count resets.
        apply_full_sync(&pool, p, &all, None).await.unwrap();
        assert_eq!(
            count(&pool, "SELECT max(stale_count) FROM listing").await,
            0
        );
        // One of four: looks truncated, nothing is marked.
        let s = apply_full_sync(&pool, p, &all[..1], None).await.unwrap();
        assert!(s.stale_marking_skipped);
        assert_eq!(
            count(&pool, "SELECT max(stale_count) FROM listing").await,
            0
        );
    }

    #[tokio::test]
    async fn changed_listing_rewrites_files_and_keeps_torrent_unique() {
        let pool = db::open_in_memory().await.unwrap();
        let p = ensure_provider(&pool, "test", "test").await.unwrap();
        let first = item("a", "o/one", &[("x.bin", "1")]);
        apply_full_sync(&pool, p, std::slice::from_ref(&first), None)
            .await
            .unwrap();
        let mut changed = item("a", "o/one", &[("x.bin", "3"), ("new.bin", "4")]);
        changed.provider_updated_at = Some("2026-02-01T00:00:00Z".into());

        let s = apply_full_sync(&pool, p, &[changed], None).await.unwrap();

        assert_eq!(s.file_lists_written, 1);
        assert_eq!(count(&pool, "SELECT count(*) FROM snapshot_file").await, 2);
        assert_eq!(count(&pool, "SELECT count(*) FROM torrent").await, 1);
        let sha: String = sqlx::query(
            "SELECT b.sha256 FROM snapshot_file f JOIN blob b ON b.id = f.blob_id WHERE f.path = 'x.bin'",
        )
        .fetch_one(&pool)
        .await
        .unwrap()
        .get(0);
        assert_eq!(sha, "3".repeat(64));
    }

    #[tokio::test]
    async fn partial_updates_never_mark_anything_stale() {
        let pool = db::open_in_memory().await.unwrap();
        let p = ensure_provider(&pool, "test", "test").await.unwrap();
        let a = item("a", "o/one", &[("x.bin", "1")]);
        let b = item("b", "o/two", &[("y.bin", "2")]);
        apply_listings(&pool, p, std::slice::from_ref(&a))
            .await
            .unwrap();
        let s = apply_listings(&pool, p, std::slice::from_ref(&b))
            .await
            .unwrap();
        assert_eq!(s.new_listings, 1);
        assert_eq!(
            count(&pool, "SELECT count(*) FROM listing WHERE stale_count = 0").await,
            2
        );

        assert!(update_swarm(&pool, p, "a", Some(7), None).await.unwrap());
        assert!(!update_swarm(&pool, p, "zzz", Some(1), None).await.unwrap());
        assert_eq!(
            count(&pool, "SELECT seeders FROM listing WHERE external_id = 'a'").await,
            7
        );
        assert_eq!(count(&pool, "SELECT count(*) FROM snapshot_file").await, 2);
    }
}
