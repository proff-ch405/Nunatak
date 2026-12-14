//! Pirate Face's full catalog, read from its magnet-index torrent.
//! See docs/architecture.md, section 3 ("Bulk catalog").
//!
//! `pirateface/magnet-index` is a dataset that Pirate Face rebuilds weekly
//! and publishes as a torrent:
//!
//! - `shards/YYYY-MM-DD.txt`: one bare magnet per line, added that week.
//!   The repository and commit appear only in the magnet's web seed,
//!   `https://pirateface.co/api/ws/<owner>/<name>/<commit>/`.
//! - `shards/removed-YYYY-MM-DD.txt`: one v1 info hash per line, taken down
//!   that week.
//!
//! Builds are read in date order, each shard's removals right after it, so
//! a model removed and added again later stays listed. Within a shard the
//! last line for a repository wins. If a removals file cannot be read the
//! whole index is ignored: reading it without its removals could bring back
//! a model the site took down.
//!
//! Nunatak downloads the index with its own engine and keeps seeding it,
//! which helps keep the catalog available when the site is down. Index
//! entries become listings marked not ready: the index has no file
//! checksums or sizes, so those are fetched from the API only when someone
//! asks to download that listing, not for the whole catalog.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::Duration;

use nunatak_engine_proto::{AddTorrent, Source, TorrentState};
use sha2::{Digest, Sha256};
use sqlx::{Row, SqlitePool};
use url::Url;

use crate::AppState;
use crate::catalog::{CatalogItem, RepoType, TorrentRef, is_hex, store, valid_repo_id};
use crate::engine::EngineError;

use super::pirateface::{self, Client, FeedItem, ItemError, parse_magnet, revision_from_webseed};

pub const INDEX_REPO: &str = "pirateface/magnet-index";
/// The torrent name of every build.
pub const TORRENT_NAME: &str = "magnet-index";
/// `system_torrent.purpose` for the index.
pub const PURPOSE: &str = "pirateface-index";
const DAY: Duration = Duration::from_secs(24 * 3600);
/// How long one build may take to download before trying again later.
const DOWNLOAD_LIMIT: Duration = Duration::from_secs(6 * 3600);
const POLL: Duration = Duration::from_secs(30);

/// The index after every build and removal has been applied.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Parsed {
    /// One entry per repository.
    pub entries: Vec<FeedItem>,
    /// v1 info hashes taken down and not added again.
    pub removed: HashSet<String>,
    /// The newest build date.
    pub build: Option<String>,
}

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum ParseError {
    #[error("removals file {0} cannot be read, so the index is not used")]
    Removals(String),
}

fn shard_date(name: &str) -> Option<(&str, bool)> {
    let (date, removed) = match name.strip_prefix("removed-") {
        Some(rest) => (rest.strip_suffix(".txt")?, true),
        None => (name.strip_suffix(".txt")?, false),
    };
    let b = date.as_bytes();
    let ok = b.len() == 10
        && b[4] == b'-'
        && b[7] == b'-'
        && b.iter()
            .enumerate()
            .all(|(i, c)| i == 4 || i == 7 || c.is_ascii_digit());
    ok.then_some((date, removed))
}

/// Reads one magnet line. The web seed must be on `host` and name a plain
/// repository, and there must be exactly one.
fn entry(line: &str, host: &str) -> Option<FeedItem> {
    let m = parse_magnet(line)?;
    let [ws] = m.webseeds.as_slice() else {
        return None;
    };
    let url = Url::parse(ws).ok()?;
    if !matches!(url.scheme(), "http" | "https") || url.host_str() != Some(host) {
        return None;
    }
    let parts: Vec<&str> = url.path().split('/').filter(|p| !p.is_empty()).collect();
    let ["api", "ws", owner, name, ..] = parts.as_slice() else {
        return None;
    };
    let repo = format!("{owner}/{name}");
    if !valid_repo_id(&repo) {
        return None;
    }
    let revision = revision_from_webseed(ws, &repo);
    Some(FeedItem {
        infohash_v1: m.infohash_v1,
        infohash_v2: m.infohash_v2,
        magnet: Some(m.cleaned),
        revision,
        repo,
        size_bytes: None,
        seeders: None,
    })
}

/// One build: its shard's text, and its removals file's name and text.
#[derive(Default)]
struct Build<'a> {
    shard: Option<&'a String>,
    removals: Option<(&'a String, &'a Option<String>)>,
}

/// Applies every build in `files` (file name in `shards/` to its text, or
/// `None` when it could not be read). `host` is the site's host name.
pub fn parse(files: &BTreeMap<String, Option<String>>, host: &str) -> Result<Parsed, ParseError> {
    let mut builds: BTreeMap<&str, Build<'_>> = BTreeMap::new();
    for (name, text) in files {
        let Some((date, removed)) = shard_date(name) else {
            continue;
        };
        let slot = builds.entry(date).or_default();
        if removed {
            slot.removals = Some((name, text));
        } else if let Some(t) = text {
            // An unreadable shard only costs that week's additions.
            slot.shard = Some(t);
        }
    }
    let mut found: HashMap<String, FeedItem> = HashMap::new();
    let mut removed_all: HashSet<String> = HashSet::new();
    for b in builds.values() {
        for line in b.shard.map(|t| t.lines()).into_iter().flatten() {
            if let Some(e) = entry(line.trim(), host) {
                found.insert(e.repo.clone(), e);
            }
        }
        if let Some((name, text)) = b.removals {
            let text = text
                .as_ref()
                .ok_or_else(|| ParseError::Removals(name.to_string()))?;
            let mut gone = HashSet::new();
            for line in text.lines().map(str::trim).filter(|l| !l.is_empty()) {
                if !is_hex(line, 40) {
                    return Err(ParseError::Removals(name.to_string()));
                }
                gone.insert(line.to_ascii_lowercase());
            }
            found.retain(|_, e| e.infohash_v1.as_ref().is_none_or(|h| !gone.contains(h)));
            removed_all.extend(gone);
        }
    }
    for e in found.values() {
        if let Some(h) = &e.infohash_v1 {
            removed_all.remove(h);
        }
    }
    let mut entries: Vec<FeedItem> = found.into_values().collect();
    entries.sort_by(|a, b| a.repo.cmp(&b.repo));
    Ok(Parsed {
        entries,
        removed: removed_all,
        build: builds.keys().next_back().map(|d| (*d).to_owned()),
    })
}

#[derive(Debug, Default, PartialEq, Eq)]
pub struct ApplyStats {
    pub entries: u64,
    pub added: u64,
    pub removed: u64,
}

/// A listing for an index entry: what the magnet says, nothing more.
fn listing(e: &FeedItem) -> Option<CatalogItem> {
    let external_id = e.external_id()?.to_owned();
    Some(CatalogItem {
        external_id,
        repo_type: RepoType::Model,
        repo_id: e.repo.clone(),
        revision: e.revision.clone(),
        provider_updated_at: None,
        license: None,
        subset: None,
        size_bytes: None,
        files: Vec::new(),
        torrent: Some(TorrentRef {
            infohash_v1: e.infohash_v1.clone(),
            infohash_v2: e.infohash_v2.clone(),
            name: None,
            piece_length: None,
            magnet: e.magnet.clone(),
            webseeds: Vec::new(),
        }),
        tier: None,
        health: None,
        seeders: None,
        leechers: None,
        slice_min_seeders: None,
        verified_witnesses: None,
        security_status: None,
        ready: false,
        raw_json: Some(serde_json::json!({"source": "magnet-index"}).to_string()),
    })
}

/// Adds listings for entries not stored yet, and marks listings whose
/// torrent was taken down as stale. Stored listings keep their details.
pub async fn apply(
    pool: &SqlitePool,
    provider_id: i64,
    parsed: &Parsed,
) -> Result<ApplyStats, store::StoreError> {
    let mut stats = ApplyStats {
        entries: parsed.entries.len() as u64,
        ..ApplyStats::default()
    };
    let known: HashSet<String> =
        sqlx::query_scalar("SELECT external_id FROM listing WHERE provider_id = ?1")
            .bind(provider_id)
            .fetch_all(pool)
            .await?
            .into_iter()
            .collect();
    let new: Vec<CatalogItem> = parsed
        .entries
        .iter()
        .filter(|e| e.external_id().is_some_and(|id| !known.contains(id)))
        .filter_map(listing)
        .collect();
    for chunk in new.chunks(500) {
        store::apply_listings(pool, provider_id, chunk).await?;
    }
    stats.added = new.len() as u64;
    for v1 in &parsed.removed {
        let done = sqlx::query(
            "UPDATE listing SET stale_count = max(stale_count, 1)
             WHERE provider_id = ?1
               AND id IN (SELECT listing_id FROM torrent WHERE infohash_v1 = ?2)",
        )
        .bind(provider_id)
        .bind(v1)
        .execute(pool)
        .await?;
        stats.removed += done.rows_affected();
    }
    Ok(stats)
}

/// Fetches the details of a listing the index added, so it can be
/// downloaded. Returns false if the listing is not an index entry that
/// needs them.
pub async fn complete_listing(
    pool: &SqlitePool,
    client: &Client,
    external_id: &str,
) -> Result<bool, ItemError> {
    let provider_id = store::ensure_provider(pool, pirateface::KIND, pirateface::KIND)
        .await
        .map_err(|e| ItemError::Invalid(e.to_string()))?;
    let row = sqlx::query(
        "SELECT s.repo_id, s.revision, t.infohash_v1, t.infohash_v2, t.magnet
         FROM listing l JOIN snapshot s ON s.id = l.snapshot_id
         JOIN torrent t ON t.listing_id = l.id
         WHERE l.provider_id = ?1 AND l.external_id = ?2 AND l.ready = 0
         LIMIT 1",
    )
    .bind(provider_id)
    .bind(external_id)
    .fetch_optional(pool)
    .await
    .map_err(|e| ItemError::Invalid(e.to_string()))?;
    let Some(row) = row else {
        return Ok(false);
    };
    let item = FeedItem {
        repo: row.get(0),
        revision: row.get(1),
        infohash_v1: row.get(2),
        infohash_v2: row.get(3),
        magnet: row.get(4),
        size_bytes: None,
        seeders: None,
    };
    let catalog_item = client.fetch_item(&item).await?;
    store::apply_listings(pool, provider_id, std::slice::from_ref(&catalog_item))
        .await
        .map_err(|e| ItemError::Invalid(e.to_string()))?;
    Ok(catalog_item.ready)
}

// --- Fetching and seeding the index ----------------------------------------

/// Reads `shards/*.txt` under `dir`, checking each against `checksums`
/// (path in the torrent to SHA-256) where one is known.
pub fn read_shards(
    dir: &Path,
    checksums: &HashMap<String, String>,
) -> BTreeMap<String, Option<String>> {
    let mut out = BTreeMap::new();
    let Ok(entries) = std::fs::read_dir(dir.join("shards")) else {
        return out;
    };
    for e in entries.flatten() {
        let name = e.file_name().to_string_lossy().into_owned();
        if shard_date(&name).is_none() {
            continue;
        }
        let text = std::fs::read(e.path()).ok().and_then(|bytes| {
            let want = checksums.get(&format!("shards/{name}"));
            let sha: String = Sha256::digest(&bytes)
                .iter()
                .map(|b| format!("{b:02x}"))
                .collect();
            if want.is_some_and(|w| !w.eq_ignore_ascii_case(&sha)) {
                tracing::warn!(file = %name, "Pirate Face index: shard does not match its SHA-256");
                return None;
            }
            String::from_utf8(bytes).ok()
        });
        out.insert(name, text);
    }
    out
}

/// The index torrent Nunatak holds, if any.
pub async fn held(pool: &SqlitePool) -> Result<Option<(String, String, String)>, sqlx::Error> {
    let row = sqlx::query("SELECT name, magnet, save_path FROM system_torrent WHERE purpose = ?1")
        .bind(PURPOSE)
        .fetch_optional(pool)
        .await?;
    Ok(row.map(|r| (r.get(0), r.get(1), r.get(2))))
}

#[derive(Debug, thiserror::Error)]
pub enum IndexError {
    #[error("the torrent engine is unavailable: {0}")]
    Engine(#[from] EngineError),
    #[error("Pirate Face is unreachable and no earlier index build is known: {0}")]
    NoMagnet(String),
    #[error("the index did not finish downloading in time")]
    Slow,
    #[error(transparent)]
    Parse(#[from] ParseError),
    #[error(transparent)]
    Store(#[from] store::StoreError),
    #[error(transparent)]
    Db(#[from] sqlx::Error),
}

/// Fetches the current build, waits for it to download, and applies it.
pub async fn sync_once(
    state: &AppState,
    client: &Client,
    host: &str,
    dir: &Path,
    poll: Duration,
    limit: Duration,
) -> Result<ApplyStats, IndexError> {
    let provider_id =
        store::ensure_provider(&state.pool, pirateface::KIND, pirateface::KIND).await?;
    // The site names the current build. When it is down, the last build
    // known keeps working.
    let (magnet, checksums) = match client.detail(INDEX_REPO, None).await {
        Ok(d) => {
            let magnet = d
                .magnet
                .as_deref()
                .and_then(parse_magnet)
                .map(|m| m.cleaned)
                .ok_or_else(|| IndexError::NoMagnet("the site gave no magnet".into()))?;
            let sums = d
                .files
                .into_iter()
                .filter_map(|f| Some((f.path, f.sha256?.to_ascii_lowercase())))
                .collect();
            (magnet, sums)
        }
        Err(e) => match held(&state.pool).await? {
            Some((_, magnet, _)) => {
                tracing::warn!(
                    "Pirate Face index: the site is unreachable ({e}); using the last build"
                );
                (magnet, HashMap::new())
            }
            None => return Err(IndexError::NoMagnet(e.to_string())),
        },
    };
    let previous = held(&state.pool).await?;
    let name = state
        .torrents
        .add(AddTorrent {
            source: Source::Magnet {
                uri: magnet.clone(),
            },
            save_path: dir.to_string_lossy().into_owned(),
            file_priorities: Vec::new(),
            seed_mode: false,
            paused: false,
            stop_at_metadata: false,
        })
        .await?;
    sqlx::query(
        "INSERT INTO system_torrent (purpose, name, magnet, save_path) VALUES (?1, ?2, ?3, ?4)
         ON CONFLICT (purpose) DO UPDATE SET
             name = excluded.name, magnet = excluded.magnet, save_path = excluded.save_path,
             updated_at = strftime('%Y-%m-%dT%H:%M:%fZ', 'now')",
    )
    .bind(PURPOSE)
    .bind(&name)
    .bind(&magnet)
    .bind(dir.to_string_lossy().as_ref())
    .execute(&state.pool)
    .await?;
    // Each build holds every earlier shard byte for byte, so the old build
    // is dropped from the engine and its files are reused.
    if let Some((old, _, _)) = previous
        && old != name
    {
        match state.torrents.remove(&old, false).await {
            Ok(()) | Err(EngineError::Refused(_)) => {}
            Err(e) => return Err(e.into()),
        }
    }

    let started = tokio::time::Instant::now();
    loop {
        let done = state
            .torrents
            .status()
            .await?
            .into_iter()
            .find(|t| t.torrent == name)
            .is_some_and(|t| {
                t.has_metadata
                    && t.total_wanted_done == t.total_wanted
                    && matches!(t.state, TorrentState::Finished | TorrentState::Seeding)
            });
        if done {
            break;
        }
        if started.elapsed() >= limit {
            return Err(IndexError::Slow);
        }
        tokio::time::sleep(poll).await;
    }

    let files = tokio::task::spawn_blocking({
        let root = dir.join(TORRENT_NAME);
        move || read_shards(&root, &checksums)
    })
    .await
    .unwrap_or_default();
    let parsed = parse(&files, host)?;
    let stats = apply(&state.pool, provider_id, &parsed).await?;
    sqlx::query("UPDATE system_torrent SET build = ?2 WHERE purpose = ?1")
        .bind(PURPOSE)
        .bind(&parsed.build)
        .execute(&state.pool)
        .await?;
    Ok(stats)
}

/// Syncs the index once a day until the task is dropped. Needs the engine.
pub async fn run(state: AppState, settings: pirateface::Settings, data_dir: PathBuf) {
    let client = match Client::new(&settings.url) {
        Ok(c) => c,
        Err(e) => {
            tracing::error!("Pirate Face index: {e}");
            return;
        }
    };
    let host = Url::parse(&settings.url)
        .ok()
        .and_then(|u| u.host_str().map(str::to_owned))
        .unwrap_or_default();
    let dir = data_dir.join("pirateface-index");
    if let Err(e) = tokio::fs::create_dir_all(&dir).await {
        tracing::error!("Pirate Face index: cannot create {}: {e}", dir.display());
        return;
    }
    let mut backoff = Duration::from_secs(3600);
    loop {
        let wait = match sync_once(&state, &client, &host, &dir, POLL, DOWNLOAD_LIMIT).await {
            Ok(stats) => {
                tracing::info!(
                    entries = stats.entries,
                    added = stats.added,
                    removed = stats.removed,
                    "Pirate Face index: synced"
                );
                backoff = Duration::from_secs(3600);
                DAY
            }
            Err(e) => {
                tracing::warn!("Pirate Face index: {e}; next try in {backoff:?}");
                let wait = backoff;
                backoff = (backoff * 2).min(DAY);
                wait
            }
        };
        tokio::time::sleep(wait).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const HOST: &str = "pirateface.co";

    fn magnet(v1: &str, repo: &str, host: &str) -> String {
        format!(
            "magnet:?xt=urn:btih:{v1}&dn=x&ws=https%3A%2F%2F{host}%2Fapi%2Fws%2F{}%2F{}%2F",
            repo.replace('/', "%2F"),
            "c".repeat(40)
        )
    }

    fn files(list: &[(&str, Option<&str>)]) -> BTreeMap<String, Option<String>> {
        list.iter()
            .map(|(n, t)| ((*n).to_owned(), t.map(str::to_owned)))
            .collect()
    }

    #[test]
    fn reads_entries_and_applies_removals_in_build_order() {
        let a1 = "a".repeat(40);
        let a2 = "b".repeat(40);
        let c = "d".repeat(40);
        let week1 = format!(
            "{}\n{}\nnot a magnet\n{}\n",
            magnet(&a1, "org/a", HOST),
            magnet(&c, "org/c", HOST),
            magnet(&"e".repeat(40), "org/evil", "elsewhere.example"),
        );
        let week2 = format!("{}\n", magnet(&a2, "org/a", HOST));
        let f = files(&[
            ("2026-11-09.txt", Some(&week1)),
            ("removed-2026-11-09.txt", Some("")),
            ("removed-2026-11-16.txt", Some(&format!("{a1}\n{c}\n"))),
            ("2026-11-16.txt", Some(&week2)),
            ("LICENSE", Some("x")),
        ]);
        let p = parse(&f, HOST).unwrap();
        // org/a was re-uploaded that week, so its new torrent survives the
        // removal of the old one; org/c is gone; the other host is ignored.
        assert_eq!(p.entries.len(), 1);
        assert_eq!(p.entries[0].repo, "org/a");
        assert_eq!(p.entries[0].infohash_v1.as_deref(), Some(a2.as_str()));
        assert_eq!(
            p.entries[0].revision.as_deref(),
            Some("c".repeat(40).as_str())
        );
        assert!(!p.entries[0].magnet.as_ref().unwrap().contains("ws="));
        assert_eq!(p.removed, HashSet::from([a1, c]));
        assert_eq!(p.build.as_deref(), Some("2026-11-16"));
    }

    #[test]
    fn a_removal_does_not_hide_a_later_re_add() {
        let h = "a".repeat(40);
        let m = magnet(&h, "org/a", HOST);
        let f = files(&[
            ("2026-11-09.txt", Some(&m)),
            ("removed-2026-11-16.txt", Some(&h)),
            ("2026-11-23.txt", Some(&m)),
        ]);
        let p = parse(&f, HOST).unwrap();
        assert_eq!(p.entries.len(), 1);
        assert!(p.removed.is_empty());
    }

    #[test]
    fn an_unreadable_removals_file_disables_the_index() {
        let f = files(&[
            (
                "2026-11-09.txt",
                Some(&magnet(&"a".repeat(40), "org/a", HOST)),
            ),
            ("removed-2026-11-16.txt", None),
        ]);
        assert!(parse(&f, HOST).is_err());
        let bad = files(&[("removed-2026-11-16.txt", Some("9aaaa\n"))]);
        assert!(parse(&bad, HOST).is_err());
    }

    #[test]
    fn two_web_seeds_or_a_bad_repository_are_skipped() {
        let h = "a".repeat(40);
        let two = format!(
            "{}&ws=https%3A%2F%2Fpirateface.co%2Fapi%2Fws%2Fo%2Fn%2F",
            magnet(&h, "org/a", HOST)
        );
        assert!(entry(&two, HOST).is_none());
        let dots = magnet(&h, "../x", HOST);
        assert!(entry(&dots, HOST).is_none());
    }
}
