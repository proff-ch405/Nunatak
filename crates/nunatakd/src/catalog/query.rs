//! Read-only catalog queries for the API.

use serde::{Deserialize, Serialize};
use sqlx::{Row, SqlitePool};

use super::RepoType;

pub const DEFAULT_LIMIT: u32 = 50;
pub const MAX_LIMIT: u32 = 500;

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct CatalogQuery {
    /// Case-insensitive substring of the repository ID.
    pub q: Option<String>,
    pub repo_type: Option<RepoType>,
    pub tier: Option<i64>,
    pub health: Option<String>,
    /// Include listings the provider no longer reports.
    pub include_stale: bool,
    pub limit: Option<u32>,
    pub offset: Option<u32>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct CatalogRow {
    pub provider: String,
    pub external_id: String,
    pub repo_type: String,
    pub repo_id: String,
    pub revision: Option<String>,
    pub subset: Option<String>,
    pub license: Option<String>,
    pub tier: Option<i64>,
    pub health: Option<String>,
    pub seeders: Option<i64>,
    pub leechers: Option<i64>,
    pub slice_min_seeders: Option<i64>,
    pub size_bytes: Option<i64>,
    pub file_count: Option<i64>,
    pub ready: bool,
    pub security_status: Option<String>,
    pub stale_count: i64,
    pub infohash_v2: Option<String>,
    /// One of this listing's torrents is downloaded or seeding here.
    pub held: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct CatalogPage {
    pub total: i64,
    pub limit: u32,
    pub offset: u32,
    pub items: Vec<CatalogRow>,
}

/// Shared FROM and WHERE clauses. A macro so it can be joined into fixed SQL.
macro_rules! filter {
    () => {
        "
    FROM listing l
    JOIN provider p ON p.id = l.provider_id
    JOIN snapshot s ON s.id = l.snapshot_id
    WHERE (?1 IS NULL OR instr(lower(s.repo_id), lower(?1)) > 0)
      AND (?2 IS NULL OR s.repo_type = ?2)
      AND (?3 IS NULL OR l.tier = ?3)
      AND (?4 IS NULL OR l.health = ?4)
      AND (?5 = 1 OR l.stale_count = 0)"
    };
}

/// One page of listings, ordered by repository and part.
pub async fn list(pool: &SqlitePool, query: &CatalogQuery) -> Result<CatalogPage, sqlx::Error> {
    let limit = query.limit.unwrap_or(DEFAULT_LIMIT).clamp(1, MAX_LIMIT);
    let offset = query.offset.unwrap_or(0);
    let repo_type = query.repo_type.map(RepoType::as_str);

    let total: i64 = sqlx::query(concat!("SELECT count(*)", filter!()))
        .bind(&query.q)
        .bind(repo_type)
        .bind(query.tier)
        .bind(&query.health)
        .bind(query.include_stale)
        .fetch_one(pool)
        .await?
        .get(0);

    let rows = sqlx::query(concat!(
        "SELECT p.name AS provider, l.external_id, s.repo_type, s.repo_id, s.revision, l.subset,
                s.license, l.tier, l.health, l.seeders, l.leechers, l.slice_min_seeders,
                l.size_bytes, l.file_count, l.ready, l.security_status, l.stale_count,
                (SELECT t.infohash_v2 FROM torrent t WHERE t.listing_id = l.id LIMIT 1) AS infohash_v2,
                EXISTS (SELECT 1 FROM torrent t JOIN placement pl ON pl.torrent_id = t.id
                        WHERE t.listing_id = l.id) AS held",
        filter!(),
        " ORDER BY s.repo_id, l.subset, l.id LIMIT ?6 OFFSET ?7"
    ))
    .bind(&query.q)
    .bind(repo_type)
    .bind(query.tier)
    .bind(&query.health)
    .bind(query.include_stale)
    .bind(limit)
    .bind(offset)
    .fetch_all(pool)
    .await?;

    let items = rows
        .iter()
        .map(|r| CatalogRow {
            provider: r.get("provider"),
            external_id: r.get("external_id"),
            repo_type: r.get("repo_type"),
            repo_id: r.get("repo_id"),
            revision: r.get("revision"),
            subset: r.get("subset"),
            license: r.get("license"),
            tier: r.get("tier"),
            health: r.get("health"),
            seeders: r.get("seeders"),
            leechers: r.get("leechers"),
            slice_min_seeders: r.get("slice_min_seeders"),
            size_bytes: r.get("size_bytes"),
            file_count: r.get("file_count"),
            ready: r.get("ready"),
            security_status: r.get("security_status"),
            stale_count: r.get("stale_count"),
            infohash_v2: r.get("infohash_v2"),
            held: r.get("held"),
        })
        .collect();
    Ok(CatalogPage {
        total,
        limit,
        offset,
        items,
    })
}
