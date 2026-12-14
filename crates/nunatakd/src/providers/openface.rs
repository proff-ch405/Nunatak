//! OpenFace provider: catalog sync from `/api/v1/snapshot/catalog.jsonl`.
//!
//! The catalog is one JSON object per line: a signed manifest plus swarm
//! health. It is fetched with `If-None-Match`, so an unchanged catalog costs
//! one small request. OpenFace rate-limits this endpoint; the default
//! interval is one hour.
//!
//! Everything from the catalog is untrusted input. File paths, hashes and
//! repository IDs are checked before they are stored, and an entry with an
//! unsafe path is dropped whole.
//!
//! Attestations are kept in the stored record but not verified yet (see
//! docs/architecture.md, section 3). Tier is not covered by any signature.
//!
//! **Seeding reports** (`[openface] heartbeat = true`, off by default): every
//! five minutes Nunatak tells `POST /api/v1/swarm/heartbeat` which OpenFace
//! torrents it seeds and which it is still downloading, under a random peer
//! ID kept in the database, the way OpenFace's own seeder does. This shares
//! the address the request comes from and what is held, which is why it is
//! opt-in. Nothing is sent while the VPN is down.

use std::time::Duration;

use serde::Deserialize;
use serde_json::Value;
use sqlx::SqlitePool;

use crate::catalog::store::{self, StoreError, SyncStats};
use crate::catalog::{
    CatalogItem, FileEntry, RepoType, TorrentRef, is_hex, safe_path, valid_repo_id,
};

pub const KIND: &str = "openface";
pub const DEFAULT_URL: &str = "https://openface.co";
pub const CATALOG_PATH: &str = "/api/v1/snapshot/catalog.jsonl";
const SCHEMA: &str = "openface.manifest.v1";
/// Refuse catalogs larger than this (the real one is about 20 MB).
const MAX_CATALOG_BYTES: u64 = 512 << 20;

// --- Wire format ---------------------------------------------------------

#[derive(Debug, Deserialize)]
struct Entry {
    manifest: Manifest,
    seeder_count: Option<i64>,
    tracker_leechers: Option<i64>,
    health: Option<String>,
    verified_witnesses: Option<i64>,
    has_torrent_blob: Option<bool>,
    updated_at: Option<String>,
    slice_health: Option<SliceHealth>,
}

#[derive(Debug, Deserialize)]
struct SliceHealth {
    min_slice_seeders: Option<i64>,
}

#[derive(Debug, Deserialize)]
struct Manifest {
    schema_version: String,
    repo_id: String,
    repo_type: String,
    revision: String,
    license: Option<String>,
    tier: Option<i64>,
    total_size_bytes: Option<u64>,
    piece_length: Option<u64>,
    infohash_v1: Option<String>,
    infohash_v2: Option<String>,
    magnet_uri: Option<String>,
    #[serde(default)]
    webseeds: Vec<String>,
    #[serde(default)]
    files: Vec<ManifestFile>,
    security: Option<Security>,
    subset: Option<String>,
}

#[derive(Debug, Deserialize)]
struct ManifestFile {
    path: String,
    size_bytes: u64,
    sha256: Option<String>,
    pieces_root: Option<String>,
    format: Option<String>,
}

#[derive(Debug, Deserialize)]
struct Security {
    status: Option<String>,
}

// --- Parsing -------------------------------------------------------------

/// A catalog line that was skipped, and why.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParseIssue {
    /// 1-based line number.
    pub line: usize,
    pub reason: String,
}

fn lower_hex(value: Option<String>, len: usize) -> Option<String> {
    value
        .map(|v| v.to_ascii_lowercase())
        .filter(|v| is_hex(v, len))
}

/// The `dn` (display name) parameter of a magnet link.
fn magnet_name(magnet: &str) -> Option<String> {
    let query = magnet.strip_prefix("magnet:?")?;
    url::form_urlencoded::parse(query.as_bytes())
        .find(|(k, _)| k == "dn")
        .map(|(_, v)| v.into_owned())
        .filter(|v| safe_path(v) && !v.contains('/'))
}

/// The stored copy of a record: the file list and per-slice detail are
/// dropped because they are stored in tables or not needed.
fn slim_raw(mut value: Value) -> String {
    if let Some(m) = value.get_mut("manifest").and_then(Value::as_object_mut) {
        m.remove("files");
    }
    if let Some(s) = value.get_mut("slice_health").and_then(Value::as_object_mut) {
        s.remove("slices");
    }
    value.to_string()
}

fn convert(value: Value) -> Result<CatalogItem, String> {
    let entry = Entry::deserialize(&value).map_err(|e| format!("unexpected shape: {e}"))?;
    let m = entry.manifest;
    if m.schema_version != SCHEMA {
        return Err(format!("unsupported schema {:?}", m.schema_version));
    }
    let repo_type = match m.repo_type.as_str() {
        "model" => RepoType::Model,
        "dataset" => RepoType::Dataset,
        other => return Err(format!("unknown repo type {other:?}")),
    };
    if !valid_repo_id(&m.repo_id) {
        return Err(format!("invalid repository ID {:?}", m.repo_id));
    }
    let revision = Some(m.revision.to_ascii_lowercase()).filter(|r| is_hex(r, 40));

    let mut files = Vec::with_capacity(m.files.len());
    for f in m.files {
        if !safe_path(&f.path) {
            return Err(format!("unsafe file path {:?}", f.path));
        }
        files.push(FileEntry {
            path: f.path,
            size: f.size_bytes,
            sha256: lower_hex(f.sha256, 64),
            pieces_root: lower_hex(f.pieces_root, 64),
            format: f.format,
        });
    }

    let infohash_v1 = lower_hex(m.infohash_v1, 40);
    let infohash_v2 = lower_hex(m.infohash_v2, 64);
    let torrent = (infohash_v1.is_some() || infohash_v2.is_some()).then(|| TorrentRef {
        infohash_v1: infohash_v1.clone(),
        infohash_v2: infohash_v2.clone(),
        name: m.magnet_uri.as_deref().and_then(magnet_name),
        piece_length: m
            .piece_length
            .filter(|&p| p >= 16384 && p.is_power_of_two()),
        magnet: m.magnet_uri.filter(|u| u.starts_with("magnet:?")),
        webseeds: m
            .webseeds
            .into_iter()
            .filter(|u| u.starts_with("https://") || u.starts_with("http://"))
            .collect(),
    });

    let external_id = match (&infohash_v2, &infohash_v1) {
        (Some(v2), _) => v2.clone(),
        (None, Some(v1)) => v1.clone(),
        (None, None) => {
            let mut id = format!("{}/{}@{}", repo_type.as_str(), m.repo_id, m.revision);
            if let Some(s) = &m.subset {
                id.push('#');
                id.push_str(s);
            }
            id
        }
    };
    let ready = entry.has_torrent_blob.unwrap_or(true) && !files.is_empty() && torrent.is_some();

    Ok(CatalogItem {
        external_id,
        repo_type,
        repo_id: m.repo_id,
        revision,
        license: m.license.filter(|l| !l.is_empty()),
        subset: m.subset,
        size_bytes: m.total_size_bytes,
        files,
        torrent,
        tier: m.tier,
        health: entry.health,
        seeders: entry.seeder_count,
        leechers: entry.tracker_leechers,
        slice_min_seeders: entry.slice_health.and_then(|s| s.min_slice_seeders),
        verified_witnesses: entry.verified_witnesses,
        security_status: m.security.and_then(|s| s.status),
        ready,
        provider_updated_at: entry.updated_at,
        raw_json: Some(slim_raw(value)),
    })
}

/// Parses a catalog. Bad lines are skipped and reported; blank lines are ignored.
/// If the same listing appears twice, the later line wins.
pub fn parse_catalog(text: &str) -> (Vec<CatalogItem>, Vec<ParseIssue>) {
    let mut items: Vec<CatalogItem> = Vec::new();
    let mut index = std::collections::HashMap::new();
    let mut issues = Vec::new();
    for (i, line) in text.lines().enumerate() {
        if line.trim().is_empty() {
            continue;
        }
        let result = serde_json::from_str::<Value>(line)
            .map_err(|e| format!("not JSON: {e}"))
            .and_then(convert);
        match result {
            Ok(item) => match index.get(&item.external_id) {
                Some(&at) => items[at] = item,
                None => {
                    index.insert(item.external_id.clone(), items.len());
                    items.push(item);
                }
            },
            Err(reason) => issues.push(ParseIssue {
                line: i + 1,
                reason,
            }),
        }
    }
    (items, issues)
}

// --- HTTP ----------------------------------------------------------------

#[derive(Debug, thiserror::Error)]
pub enum FetchError {
    #[error("request failed: {0}")]
    Http(#[from] reqwest::Error),
    #[error("server answered HTTP {status}")]
    Status {
        status: u16,
        retry_after: Option<Duration>,
    },
    #[error("catalog is larger than {MAX_CATALOG_BYTES} bytes")]
    TooLarge,
    #[error("catalog is not UTF-8")]
    NotUtf8,
}

#[derive(Debug)]
pub enum Fetched {
    NotModified,
    Catalog { text: String, etag: Option<String> },
}

#[derive(Debug, Clone)]
pub struct Client {
    http: reqwest::Client,
    base: String,
}

impl Client {
    pub fn new(base_url: &str) -> Result<Self, reqwest::Error> {
        let http = reqwest::Client::builder()
            .user_agent(concat!("nunatak/", env!("CARGO_PKG_VERSION")))
            .connect_timeout(Duration::from_secs(30))
            .timeout(Duration::from_secs(300))
            .build()?;
        Ok(Self {
            http,
            base: base_url.trim_end_matches('/').to_owned(),
        })
    }

    /// Sends a seeding report. Returns how many catalog entries it matched.
    pub async fn heartbeat(&self, body: &Value) -> Result<u64, FetchError> {
        let resp = self
            .http
            .post(format!("{}/api/v1/swarm/heartbeat", self.base))
            .header(reqwest::header::CONTENT_TYPE, "application/json")
            .body(body.to_string())
            .send()
            .await?;
        let status = resp.status();
        if !status.is_success() {
            return Err(FetchError::Status {
                status: status.as_u16(),
                retry_after: None,
            });
        }
        let bytes = resp.bytes().await?;
        let answer: Value = serde_json::from_slice(&bytes).unwrap_or_default();
        Ok(answer["matched_entries"].as_u64().unwrap_or(0))
    }

    /// Fetches the catalog, or `NotModified` if `etag` still matches.
    pub async fn fetch_catalog(&self, etag: Option<&str>) -> Result<Fetched, FetchError> {
        let mut req = self.http.get(format!("{}{CATALOG_PATH}", self.base));
        if let Some(tag) = etag {
            req = req.header(reqwest::header::IF_NONE_MATCH, tag);
        }
        let resp = req.send().await?;
        let status = resp.status();
        if status == reqwest::StatusCode::NOT_MODIFIED {
            return Ok(Fetched::NotModified);
        }
        if !status.is_success() {
            let retry_after = resp
                .headers()
                .get(reqwest::header::RETRY_AFTER)
                .and_then(|v| v.to_str().ok())
                .and_then(|v| v.trim().parse::<u64>().ok())
                .map(Duration::from_secs);
            return Err(FetchError::Status {
                status: status.as_u16(),
                retry_after,
            });
        }
        if resp.content_length().is_some_and(|n| n > MAX_CATALOG_BYTES) {
            return Err(FetchError::TooLarge);
        }
        let etag = resp
            .headers()
            .get(reqwest::header::ETAG)
            .and_then(|v| v.to_str().ok())
            .map(str::to_owned);
        let mut resp = resp;
        let mut body = Vec::new();
        while let Some(chunk) = resp.chunk().await? {
            body.extend_from_slice(&chunk);
            if body.len() as u64 > MAX_CATALOG_BYTES {
                return Err(FetchError::TooLarge);
            }
        }
        let text = String::from_utf8(body).map_err(|_| FetchError::NotUtf8)?;
        Ok(Fetched::Catalog { text, etag })
    }
}

// --- Sync ----------------------------------------------------------------

#[derive(Debug, thiserror::Error)]
pub enum SyncError {
    #[error(transparent)]
    Fetch(#[from] FetchError),
    #[error("no usable entries in the catalog ({issues} lines skipped)")]
    Empty { issues: usize },
    #[error(transparent)]
    Store(#[from] StoreError),
}

impl SyncError {
    /// How long the server asked us to wait, if it did.
    pub fn retry_after(&self) -> Option<Duration> {
        match self {
            SyncError::Fetch(FetchError::Status { retry_after, .. }) => *retry_after,
            _ => None,
        }
    }
}

#[derive(Debug)]
pub enum SyncOutcome {
    Unchanged,
    Updated {
        stats: SyncStats,
        issues: Vec<ParseIssue>,
    },
}

/// Runs one sync and records the result on the provider row.
pub async fn sync_once(
    pool: &SqlitePool,
    provider_id: i64,
    client: &Client,
) -> Result<SyncOutcome, SyncError> {
    store::record_attempt(pool, provider_id).await?;
    let result = async {
        let etag = store::sync_token(pool, provider_id).await?;
        match client.fetch_catalog(etag.as_deref()).await? {
            Fetched::NotModified => {
                store::record_unchanged(pool, provider_id).await?;
                Ok(SyncOutcome::Unchanged)
            }
            Fetched::Catalog { text, etag } => {
                let (items, issues) = parse_catalog(&text);
                if items.is_empty() {
                    return Err(SyncError::Empty {
                        issues: issues.len(),
                    });
                }
                let stats =
                    store::apply_full_sync(pool, provider_id, &items, etag.as_deref()).await?;
                Ok(SyncOutcome::Updated { stats, issues })
            }
        }
    }
    .await;
    if let Err(e) = &result {
        store::record_error(pool, provider_id, &e.to_string()).await?;
    }
    result
}

/// Settings for the OpenFace provider.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Settings {
    pub enabled: bool,
    pub url: String,
    /// Minutes between catalog checks. At least 10.
    pub interval_minutes: u64,
    /// Report what is seeded to OpenFace. Off by default.
    pub heartbeat: bool,
    /// A free-form region for the report, such as "eu"; may be empty.
    pub region: String,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            enabled: true,
            url: DEFAULT_URL.into(),
            interval_minutes: 60,
            heartbeat: false,
            region: String::new(),
        }
    }
}

/// Minutes between seeding reports, as OpenFace's seeder sends them.
const HEARTBEAT_EVERY: Duration = Duration::from_secs(5 * 60);
/// Most info hashes in one report, well inside OpenFace's 1 MiB limit.
const MAX_REPORTED: usize = 5000;
const PEER_ID_KEY: &str = "openface_peer_id";

/// This node's peer ID for seeding reports: random, made once, kept.
pub async fn peer_id(pool: &SqlitePool) -> Result<String, sqlx::Error> {
    if let Some(v) =
        sqlx::query_scalar::<_, String>("SELECT value_json FROM setting WHERE key = ?1")
            .bind(PEER_ID_KEY)
            .fetch_optional(pool)
            .await?
        && let Ok(id) = serde_json::from_str::<String>(&v)
    {
        return Ok(id);
    }
    let mut raw = [0u8; 6];
    getrandom::fill(&mut raw).expect("the operating system provides random bytes");
    let id = format!(
        "nunatak-{}",
        raw.iter().map(|b| format!("{b:02x}")).collect::<String>()
    );
    sqlx::query(
        "INSERT INTO setting (key, value_json) VALUES (?1, ?2) ON CONFLICT (key) DO NOTHING",
    )
    .bind(PEER_ID_KEY)
    .bind(serde_json::to_string(&id).expect("a string serializes"))
    .execute(pool)
    .await?;
    // Another task may have made one first.
    let v: String = sqlx::query_scalar("SELECT value_json FROM setting WHERE key = ?1")
        .bind(PEER_ID_KEY)
        .fetch_one(pool)
        .await?;
    Ok(serde_json::from_str(&v).unwrap_or(id))
}

/// The report: v2 info hashes of OpenFace torrents seeding here, and those
/// still downloading. None when there is nothing to report.
pub async fn heartbeat_body(
    pool: &SqlitePool,
    peer_id: &str,
    region: &str,
) -> Result<Option<Value>, sqlx::Error> {
    let rows: Vec<(String, bool)> = sqlx::query_as(
        "SELECT DISTINCT t.infohash_v2, coalesce(p.engine_state, '') = 'seeding'
         FROM placement p JOIN torrent t ON t.id = p.torrent_id
         WHERE t.infohash_v2 IS NOT NULL AND t.infohash_v2 IN (
             SELECT t2.infohash_v2 FROM torrent t2
             JOIN listing l ON l.id = t2.listing_id JOIN provider pr ON pr.id = l.provider_id
             WHERE pr.name = ?1)
         ORDER BY t.infohash_v2",
    )
    .bind(KIND)
    .fetch_all(pool)
    .await?;
    let (seeding, syncing): (Vec<_>, Vec<_>) = rows.into_iter().partition(|r| r.1);
    let take = |v: Vec<(String, bool)>| -> Vec<String> {
        v.into_iter().map(|r| r.0).take(MAX_REPORTED).collect()
    };
    let (seeding, syncing) = (take(seeding), take(syncing));
    if seeding.is_empty() && syncing.is_empty() {
        return Ok(None);
    }
    let mut body = serde_json::json!({
        "peer_id": peer_id,
        "region": region,
        "infohashes": seeding,
    });
    if !syncing.is_empty() {
        body["syncing_infohashes"] = serde_json::json!(syncing);
    }
    Ok(Some(body))
}

/// Sends seeding reports every five minutes, when turned on.
pub fn spawn_heartbeat(state: &crate::AppState, settings: &Settings) {
    if !settings.enabled || !settings.heartbeat {
        return;
    }
    let client = match Client::new(&settings.url) {
        Ok(c) => c,
        Err(e) => {
            tracing::error!("OpenFace: cannot build HTTP client: {e}");
            return;
        }
    };
    let state = state.clone();
    let region = settings.region.clone();
    tracing::info!("OpenFace: seeding reports are on");
    tokio::spawn(async move {
        loop {
            tokio::time::sleep(HEARTBEAT_EVERY).await;
            if state.vpn.borrow().held {
                continue;
            }
            let body = match peer_id(&state.pool).await {
                Ok(id) => heartbeat_body(&state.pool, &id, &region).await,
                Err(e) => Err(e),
            };
            match body {
                Ok(Some(body)) => match client.heartbeat(&body).await {
                    Ok(matched) => tracing::debug!(matched, "OpenFace: seeding report sent"),
                    Err(e) => tracing::warn!("OpenFace: seeding report failed: {e}"),
                },
                Ok(None) => {}
                Err(e) => tracing::warn!("OpenFace: cannot build the seeding report: {e}"),
            }
        }
    });
}

impl Settings {
    pub fn interval(&self) -> Duration {
        Duration::from_secs(self.interval_minutes.max(10) * 60)
    }
}

/// Syncs on a timer until the task is dropped. Failures back off, doubling
/// from five minutes up to the interval, or wait as long as the server asks.
pub async fn run(pool: SqlitePool, settings: Settings) {
    let client = match Client::new(&settings.url) {
        Ok(c) => c,
        Err(e) => {
            tracing::error!("OpenFace: cannot build HTTP client: {e}");
            return;
        }
    };
    let provider_id = match store::ensure_provider(&pool, KIND, KIND).await {
        Ok(id) => id,
        Err(e) => {
            tracing::error!("OpenFace: cannot register provider: {e}");
            return;
        }
    };
    let interval = settings.interval();
    let mut backoff = Duration::from_secs(300).min(interval);
    loop {
        let started = std::time::Instant::now();
        let result = sync_once(&pool, provider_id, &client).await;
        let elapsed_ms = started.elapsed().as_millis() as u64;
        let wait = match result {
            Ok(SyncOutcome::Unchanged) => {
                tracing::info!(elapsed_ms, "OpenFace: catalog unchanged");
                backoff = Duration::from_secs(300).min(interval);
                interval
            }
            Ok(SyncOutcome::Updated { stats, issues }) => {
                for issue in issues.iter().take(10) {
                    tracing::warn!(
                        line = issue.line,
                        "OpenFace: skipped catalog line: {}",
                        issue.reason
                    );
                }
                tracing::info!(
                    items = stats.items,
                    new = stats.new_listings,
                    files_written = stats.files_written,
                    stale = stats.marked_stale,
                    skipped_lines = issues.len(),
                    elapsed_ms,
                    "OpenFace: catalog synced"
                );
                if stats.stale_marking_skipped {
                    tracing::warn!(
                        "OpenFace: catalog much smaller than before; not marking listings stale"
                    );
                }
                backoff = Duration::from_secs(300).min(interval);
                interval
            }
            Err(e) => {
                let wait = e
                    .retry_after()
                    .unwrap_or(backoff)
                    .min(Duration::from_secs(6 * 3600));
                tracing::warn!(
                    retry_in_secs = wait.as_secs(),
                    "OpenFace: catalog sync failed: {e}"
                );
                backoff = (backoff * 2).min(interval);
                wait
            }
        };
        tokio::time::sleep(wait).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const FIXTURE: &str = include_str!("../../fixtures/openface-catalog.jsonl");

    #[test]
    fn fixture_parses() {
        let (items, issues) = parse_catalog(FIXTURE);
        assert!(issues.is_empty(), "{issues:?}");
        assert_eq!(items.len(), 5);

        let arc = items
            .iter()
            .find(|i| i.repo_id == "allenai/ai2_arc")
            .unwrap();
        assert_eq!(arc.repo_type, RepoType::Dataset);
        assert_eq!(arc.revision.as_deref().map(str::len), Some(40));
        assert_eq!(arc.files.len(), 8);
        assert!(arc.files.iter().all(|f| f.sha256.is_some()));
        assert!(arc.ready);
        let t = arc.torrent.as_ref().unwrap();
        assert_eq!(arc.external_id, *t.infohash_v2.as_ref().unwrap());
        assert_eq!(t.name.as_deref(), Some("allenai--ai2_arc@210d026faf99"));
        assert_eq!(t.webseeds.len(), 2);
        let raw: Value = serde_json::from_str(arc.raw_json.as_deref().unwrap()).unwrap();
        assert!(raw["manifest"].get("files").is_none());
        assert!(raw["manifest"].get("attestations").is_some());

        // A curated placeholder: no files, revision "main", no torrent file yet.
        let placeholder = items
            .iter()
            .find(|i| i.repo_id == "black-forest-labs/flux-3-image-klein")
            .unwrap();
        assert_eq!(placeholder.revision, None);
        assert!(!placeholder.ready);

        // Parts of one dataset share repo and revision but are separate listings.
        let parts: Vec<_> = items.iter().filter(|i| i.subset.is_some()).collect();
        assert_eq!(parts.len(), 2);
        assert_eq!(parts[0].revision, parts[1].revision);
        assert_ne!(parts[0].external_id, parts[1].external_id);
    }

    fn line(manifest_patch: Value) -> String {
        let mut entry: Value = serde_json::from_str(FIXTURE.lines().next().unwrap()).unwrap();
        for (k, v) in manifest_patch.as_object().unwrap() {
            entry["manifest"][k] = v.clone();
        }
        entry.to_string()
    }

    #[test]
    fn hostile_entries_are_dropped() {
        let unsafe_path = line(serde_json::json!({
            "files": [{"path": "../../etc/cron.d/x", "size_bytes": 1, "sha256": "0".repeat(64)}]
        }));
        let bad_repo = line(serde_json::json!({"repo_id": "../escape"}));
        let bad_schema = line(serde_json::json!({"schema_version": "openface.manifest.v9"}));
        let text = format!("{unsafe_path}\nnot json\n\n{bad_repo}\n{bad_schema}\n");

        let (items, issues) = parse_catalog(&text);

        assert!(items.is_empty());
        assert_eq!(
            issues.iter().map(|i| i.line).collect::<Vec<_>>(),
            vec![1, 2, 4, 5]
        );
        assert!(issues[0].reason.contains("unsafe file path"));
    }

    #[test]
    fn bad_hashes_and_links_are_cleaned_not_trusted() {
        let text = line(serde_json::json!({
            "infohash_v1": "XYZ",
            "magnet_uri": "javascript:alert(1)",
            "webseeds": ["ftp://x/", "https://ok.example/"],
            "files": [{"path": "a.bin", "size_bytes": 1, "sha256": "ABCDEF"}]
        }));
        let (items, _) = parse_catalog(&text);
        let item = &items[0];
        let t = item.torrent.as_ref().unwrap();
        assert_eq!(t.infohash_v1, None);
        assert!(t.infohash_v2.is_some());
        assert_eq!(t.magnet, None);
        assert_eq!(t.webseeds, vec!["https://ok.example/".to_string()]);
        assert_eq!(item.files[0].sha256, None);
    }

    #[test]
    fn duplicate_lines_keep_the_last() {
        let first = FIXTURE.lines().next().unwrap();
        let mut second: Value = serde_json::from_str(first).unwrap();
        second["seeder_count"] = 99.into();
        let text = format!("{first}\n{second}\n");
        let (items, _) = parse_catalog(&text);
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].seeders, Some(99));
    }

    #[test]
    fn magnet_names() {
        assert_eq!(
            magnet_name("magnet:?xt=urn:btih:abc&dn=a--b%40123").as_deref(),
            Some("a--b@123")
        );
        assert_eq!(magnet_name("magnet:?dn=..%2Fx"), None);
        assert_eq!(magnet_name("magnet:?xt=urn:btih:abc"), None);
    }
}
