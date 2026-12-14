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
    /// Only this provider's listings.
    pub provider: Option<String>,
    /// Only listings with this license, compared without case.
    pub license: Option<String>,
    /// Only listings held here (true) or not held (false).
    pub held: Option<bool>,
    /// Only this repository, compared without case.
    pub repo: Option<String>,
    /// Only this revision (a commit hash or its start).
    pub revision: Option<String>,
    /// Only listings whose torrent has this v1 or v2 info hash.
    pub infohash: Option<String>,
    /// Only listings whose snapshot has a file with this SHA-256.
    pub sha256: Option<String>,
    /// Only listings with a file in this format, such as `gguf` or
    /// `safetensors`: the provider's format, or else the file extension.
    pub format: Option<String>,
    /// Only listings at least this many bytes.
    pub min_size: Option<i64>,
    /// Only listings at most this many bytes.
    pub max_size: Option<i64>,
    pub sort: Sort,
    pub limit: Option<u32>,
    pub offset: Option<u32>,
}

/// The order of a page of listings.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Sort {
    /// By repository and part.
    #[default]
    Repo,
    /// Fewest seeders first: the listings most at risk.
    Seeders,
    /// Most seeders first.
    MostSeeders,
    /// Largest first.
    Size,
    /// Smallest first.
    Smallest,
}

impl Sort {
    fn as_str(self) -> &'static str {
        match self {
            Sort::Repo => "repo",
            Sort::Seeders => "seeders",
            Sort::MostSeeders => "most_seeders",
            Sort::Size => "size",
            Sort::Smallest => "smallest",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct CatalogRow {
    pub snapshot_id: Option<i64>,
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
    /// Why the admin wants it kept: "pin", "follow", "manual".
    pub intents: Vec<String>,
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
      AND (?5 = 1 OR l.stale_count = 0)
      AND (?8 IS NULL OR p.name = ?8)
      AND (?9 IS NULL OR lower(s.license) = lower(?9))
      AND (?10 IS NULL OR ?10 = EXISTS (SELECT 1 FROM torrent ht JOIN placement hp
                                         ON hp.torrent_id = ht.id WHERE ht.listing_id = l.id))
      AND (?11 IS NULL OR lower(s.repo_id) = lower(?11))
      AND (?12 IS NULL OR s.revision LIKE ?12 || '%')
      AND (?13 IS NULL OR EXISTS (SELECT 1 FROM torrent it WHERE it.listing_id = l.id
                                  AND (it.infohash_v1 = lower(?13) OR it.infohash_v2 = lower(?13))))
      AND (?14 IS NULL OR EXISTS (SELECT 1 FROM snapshot_file sf JOIN blob b ON b.id = sf.blob_id
                                  WHERE sf.snapshot_id = s.id AND b.sha256 = lower(?14)))
      AND (?15 IS NULL OR EXISTS (SELECT 1 FROM snapshot_file ff WHERE ff.snapshot_id = s.id
                                  AND (lower(ff.format) = lower(?15)
                                       OR lower(ff.path) LIKE '%.' || lower(?15))))
      AND (?16 IS NULL OR l.size_bytes >= ?16)
      AND (?17 IS NULL OR l.size_bytes <= ?17)
      AND ?18 IS NOT NULL"
    };
}

/// One page of listings, ordered by repository and part.
pub async fn list(pool: &SqlitePool, query: &CatalogQuery) -> Result<CatalogPage, sqlx::Error> {
    let limit = query.limit.unwrap_or(DEFAULT_LIMIT).clamp(1, MAX_LIMIT);
    let offset = query.offset.unwrap_or(0);
    let repo_type = query.repo_type.map(RepoType::as_str);

    let total: i64 = sqlx::query(concat!(
        "SELECT count(*)",
        filter!(),
        " AND ?6 IS NOT NULL AND ?7 IS NOT NULL"
    ))
    .bind(&query.q)
    .bind(repo_type)
    .bind(query.tier)
    .bind(&query.health)
    .bind(query.include_stale)
    .bind(limit)
    .bind(offset)
    .bind(&query.provider)
    .bind(&query.license)
    .bind(query.held)
    .bind(&query.repo)
    .bind(&query.revision)
    .bind(&query.infohash)
    .bind(&query.sha256)
    .bind(query.format.as_deref().map(|f| f.trim_start_matches('.')))
    .bind(query.min_size)
    .bind(query.max_size)
    .bind(query.sort.as_str())
    .fetch_one(pool)
    .await?
    .get(0);

    let rows = sqlx::query(concat!(
        "SELECT l.snapshot_id, p.name AS provider, l.external_id, s.repo_type, s.repo_id, s.revision, l.subset,
                s.license, l.tier, l.health, l.seeders, l.leechers, l.slice_min_seeders,
                l.size_bytes, l.file_count, l.ready, l.security_status, l.stale_count,
                (SELECT t.infohash_v2 FROM torrent t WHERE t.listing_id = l.id LIMIT 1) AS infohash_v2,
                EXISTS (SELECT 1 FROM torrent t JOIN placement pl ON pl.torrent_id = t.id
                        WHERE t.listing_id = l.id) AS held, ",
        crate::intents_sql!(),
        " AS intents",
        filter!(),
        " ORDER BY
            CASE ?18 WHEN 'seeders' THEN coalesce(l.seeders, 1 << 40)
                     WHEN 'most_seeders' THEN -coalesce(l.seeders, -1)
                     WHEN 'size' THEN -coalesce(l.size_bytes, 0)
                     WHEN 'smallest' THEN coalesce(l.size_bytes, 1 << 62)
                     ELSE 0 END,
            s.repo_id, l.subset, l.id LIMIT ?6 OFFSET ?7"
    ))
    .bind(&query.q)
    .bind(repo_type)
    .bind(query.tier)
    .bind(&query.health)
    .bind(query.include_stale)
    .bind(limit)
    .bind(offset)
    .bind(&query.provider)
    .bind(&query.license)
    .bind(query.held)
    .bind(&query.repo)
    .bind(&query.revision)
    .bind(&query.infohash)
    .bind(&query.sha256)
    .bind(query.format.as_deref().map(|f| f.trim_start_matches('.')))
    .bind(query.min_size)
    .bind(query.max_size)
    .bind(query.sort.as_str())
    .fetch_all(pool)
    .await?;

    let items = rows
        .iter()
        .map(|r| CatalogRow {
            snapshot_id: r.get("snapshot_id"),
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
            intents: r
                .get::<String, _>("intents")
                .split(',')
                .filter(|k| !k.is_empty())
                .map(str::to_owned)
                .collect::<std::collections::BTreeSet<_>>()
                .into_iter()
                .collect(),
        })
        .collect();
    Ok(CatalogPage {
        total,
        limit,
        offset,
        items,
    })
}
