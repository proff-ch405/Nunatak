//! Pirate Face: torrents of open models, most with Hugging Face as a web seed.
//!
//! Pirate Face documents its API for tools in `skill.md` and `heartbeat.md`.
//! This adapter follows them: it reads the new-torrents RSS feed every six
//! hours, and for each torrent it has not seen, asks `/api/torrents` for the
//! file checksums and fetches the `.torrent` for sizes. No account or key is
//! used.
//!
//! The feed lists only the newest torrents that need seeders, so it is not a
//! full catalog and nothing is marked stale from it. The full catalog is
//! published as a torrent (`pirateface/magnet-index`), read by
//! `pirateface_index`.
//!
//! Pirate Face's web seeds redirect to Hugging Face links that expire after
//! an hour, so they are dropped. Files missing from the swarm are fetched
//! from Hugging Face directly instead.
//!
//! **The account key** is optional and read only from `PIRATEFACE_KEY`. It
//! is sent only to Pirate Face itself (or a loopback address, for tests),
//! without following redirects, and never logged. With it, Nunatak can:
//!
//! - fetch the account's seeding tracker (`/api/trackers`, last line) and
//!   add it to the Pirate Face torrents it seeds, so seeding counts for the
//!   account. The tracker URL holds the key and is never logged either;
//! - fetch a magnet whose licence needs its terms accepted, with
//!   `&accept_terms=<licence>`, once the admin has accepted them in the web
//!   UI. Pirate Face records the acceptance. Nunatak never accepts terms on
//!   its own.

use std::collections::HashMap;
use std::time::Duration;

use serde::Deserialize;
use sqlx::SqlitePool;
use url::Url;

use super::http::{self, FetchError};
use crate::catalog::store::{self, StoreError};
use crate::catalog::{
    CatalogItem, FileEntry, RepoType, TorrentRef, is_hex, metainfo, safe_path, valid_repo_id,
};

pub const KIND: &str = "pirateface";
pub const DEFAULT_URL: &str = "https://pirateface.co";
const FEED_PATH: &str = "/api/feeds/new-torrents.xml";
const MAX_FEED_BYTES: u64 = 8 << 20;
const MAX_DETAIL_BYTES: u64 = 32 << 20;
const MAX_TORRENT_BYTES: u64 = 64 << 20;
/// Pause between requests for one feed's new items.
const REQUEST_GAP: Duration = Duration::from_secs(1);
/// Most quants to look through for the one a feed item names.
const MAX_QUANT_LOOKUPS: usize = 8;

// --- Feed ----------------------------------------------------------------

/// One `<item>` of the feed.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct FeedItem {
    pub repo: String,
    pub infohash_v1: Option<String>,
    pub infohash_v2: Option<String>,
    /// The magnet link without web seeds.
    pub magnet: Option<String>,
    /// Upstream commit, taken from the web seed path.
    pub revision: Option<String>,
    pub size_bytes: Option<u64>,
    pub seeders: Option<i64>,
}

impl FeedItem {
    /// The listing's ID: the v2 info hash when there is one, like the
    /// engine's torrent names.
    pub fn external_id(&self) -> Option<&str> {
        self.infohash_v2.as_deref().or(self.infohash_v1.as_deref())
    }
}

/// What a magnet link says about its torrent.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Magnet {
    pub infohash_v1: Option<String>,
    pub infohash_v2: Option<String>,
    /// The link with web seeds removed.
    pub cleaned: String,
    pub webseeds: Vec<String>,
}

/// Reads a magnet link. Only hex info hashes are understood.
pub fn parse_magnet(uri: &str) -> Option<Magnet> {
    let url = Url::parse(uri).ok()?;
    if url.scheme() != "magnet" {
        return None;
    }
    let mut out = Magnet::default();
    let mut kept = url::form_urlencoded::Serializer::new(String::new());
    for (key, value) in url.query_pairs() {
        match key.as_ref() {
            "ws" => {
                out.webseeds.push(value.into_owned());
                continue;
            }
            "xt" => {
                let v = value.to_ascii_lowercase();
                if let Some(h) = v.strip_prefix("urn:btih:")
                    && is_hex(h, 40)
                {
                    out.infohash_v1 = Some(h.to_owned());
                } else if let Some(h) = v.strip_prefix("urn:btmh:1220")
                    && is_hex(h, 64)
                {
                    out.infohash_v2 = Some(h.to_owned());
                }
            }
            _ => {}
        }
        kept.append_pair(&key, &value);
    }
    if out.infohash_v1.is_none() && out.infohash_v2.is_none() {
        return None;
    }
    out.cleaned = format!("magnet:?{}", kept.finish());
    Some(out)
}

/// The commit in a Pirate Face web seed URL:
/// `.../api/ws/<owner>/<name>/<commit>/`.
pub(crate) fn revision_from_webseed(ws: &str, repo: &str) -> Option<String> {
    let url = Url::parse(ws).ok()?;
    let path = url.path();
    let rest = path.split_once("/api/ws/")?.1.strip_prefix(repo)?;
    let rev = rest
        .trim_matches('/')
        .split('/')
        .next()?
        .to_ascii_lowercase();
    is_hex(&rev, 40).then_some(rev)
}

/// Reads the feed. Items without a usable repository or info hash are left
/// out.
pub fn parse_feed(xml: &str) -> Result<Vec<FeedItem>, String> {
    use quick_xml::events::Event;

    let mut reader = quick_xml::Reader::from_str(xml);
    let mut items = Vec::new();
    let mut in_item = false;
    let mut field: Option<String> = None;
    let mut text = String::new();
    let mut fields: HashMap<String, String> = HashMap::new();
    loop {
        let event = reader
            .read_event()
            .map_err(|e| format!("feed is not valid XML: {e}"))?;
        match event {
            Event::Start(e) => {
                let name = e.name().as_ref().to_owned();
                if name == "item" {
                    in_item = true;
                    fields.clear();
                } else if in_item {
                    field = Some(name);
                    text.clear();
                }
            }
            Event::Text(e) if field.is_some() => text.push_str(&e.xml10_content()),
            Event::CData(e) if field.is_some() => text.push_str(&e.into_inner()),
            Event::GeneralRef(e) if field.is_some() => {
                if let Ok(Some(c)) = e.resolve_char_ref() {
                    text.push(c);
                } else {
                    text.push_str(match e.into_inner().as_ref() {
                        "amp" => "&",
                        "lt" => "<",
                        "gt" => ">",
                        "quot" => "\"",
                        "apos" => "'",
                        _ => "",
                    });
                }
            }
            Event::End(e) => {
                let name = e.name().as_ref().to_owned();
                if name == "item" {
                    in_item = false;
                    if let Some(item) = feed_item(&fields) {
                        items.push(item);
                    }
                } else if field.as_deref() == Some(name.as_str()) {
                    fields.insert(name, std::mem::take(&mut text).trim().to_owned());
                    field = None;
                }
            }
            Event::Eof => break,
            _ => {}
        }
    }
    Ok(items)
}

fn feed_item(fields: &HashMap<String, String>) -> Option<FeedItem> {
    let get = |k: &str| fields.get(k).filter(|v| !v.is_empty());
    let repo = get("pf:repo").or_else(|| get("title"))?.clone();
    if !valid_repo_id(&repo) {
        return None;
    }
    let magnet = get("pf:magnet").and_then(|m| parse_magnet(m));
    let listed_v1 = get("pf:infohash")
        .map(|h| h.to_ascii_lowercase())
        .filter(|h| is_hex(h, 40));
    let infohash_v1 = listed_v1.or_else(|| magnet.as_ref().and_then(|m| m.infohash_v1.clone()));
    let infohash_v2 = magnet.as_ref().and_then(|m| m.infohash_v2.clone());
    if infohash_v1.is_none() && infohash_v2.is_none() {
        return None;
    }
    let revision = magnet.as_ref().and_then(|m| {
        m.webseeds
            .iter()
            .find_map(|w| revision_from_webseed(w, &repo))
    });
    Some(FeedItem {
        infohash_v1,
        infohash_v2,
        revision,
        size_bytes: get("pf:sizeBytes").and_then(|v| v.parse().ok()),
        seeders: get("pf:seeders").and_then(|v| v.parse().ok()),
        magnet: magnet.map(|m| m.cleaned),
        repo,
    })
}

// --- Details -------------------------------------------------------------

/// `/api/torrents?repo=...`, as far as it is used.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Detail {
    pub repo_id: String,
    pub revision: Option<String>,
    pub source: Option<String>,
    pub status: Option<String>,
    pub seeders: Option<i64>,
    pub leechers: Option<i64>,
    #[serde(default)]
    pub files: Vec<DetailFile>,
    pub hf: Option<bool>,
    pub quant: Option<String>,
    #[serde(default)]
    pub quants: Vec<Quant>,
    pub infohash: Option<String>,
    pub magnet: Option<String>,
}

/// A licence from `/api/licenses`.
#[derive(Debug, Clone, Deserialize, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TermsLicense {
    pub id: String,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub label: String,
    #[serde(default)]
    pub accept_first: bool,
}

#[derive(Debug, Clone, Deserialize)]
pub struct DetailFile {
    pub path: String,
    pub sha256: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct Quant {
    pub quant: String,
}

/// The environment variable the account key is read from.
pub const KEY_ENV: &str = "PIRATEFACE_KEY";

/// A Pirate Face account key. Never shown: `Debug` prints a placeholder.
#[derive(Clone, PartialEq, Eq)]
pub struct Key(String);

impl std::fmt::Debug for Key {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Key(hidden)")
    }
}

impl Key {
    /// Checks the key's form: it starts with `pfct_` and has no spaces.
    pub fn new(key: &str) -> Result<Self, String> {
        let key = key.trim();
        if !key.starts_with("pfct_") || key.len() < 10 || key.chars().any(char::is_whitespace) {
            return Err(format!(
                "{KEY_ENV} does not look like a Pirate Face key (pfct_...)"
            ));
        }
        Ok(Self(key.to_owned()))
    }

    /// The key from `PIRATEFACE_KEY`, if set. A malformed one is ignored
    /// with a warning that does not show it.
    pub fn from_env() -> Option<Self> {
        let raw = std::env::var(KEY_ENV)
            .ok()
            .filter(|k| !k.trim().is_empty())?;
        match Self::new(&raw) {
            Ok(k) => Some(k),
            Err(e) => {
                tracing::warn!("{e}; carrying on without it");
                None
            }
        }
    }
}

/// Hosts the key may be sent to: Pirate Face, or this machine for tests.
fn key_host_allowed(url: &Url) -> bool {
    matches!(
        url.host_str(),
        Some("pirateface.co" | "127.0.0.1" | "localhost" | "[::1]")
    ) && (url.scheme() == "https" || url.host_str() != Some("pirateface.co"))
}

/// The form of a seeding tracker, as `pf` checks it.
pub fn is_seeding_tracker(url: &str) -> bool {
    let Ok(u) = Url::parse(url) else {
        return false;
    };
    matches!(u.scheme(), "http" | "https")
        && u.port() == Some(6970)
        && u.path().ends_with("/announce")
        && u.path().len() > "/announce".len()
        && !url.contains(char::is_whitespace)
}

#[derive(Debug, Clone)]
pub struct Client {
    http: reqwest::Client,
    /// For requests that carry the key: never follows a redirect.
    keyed: reqwest::Client,
    base: Url,
    gap: Duration,
    key: Option<Key>,
}

impl Client {
    pub fn new(base_url: &str) -> Result<Self, String> {
        let base = Url::parse(base_url).map_err(|e| format!("bad URL {base_url:?}: {e}"))?;
        let keyed = reqwest::Client::builder()
            .user_agent(concat!("nunatak/", env!("CARGO_PKG_VERSION")))
            .connect_timeout(Duration::from_secs(30))
            .timeout(Duration::from_secs(120))
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .map_err(|e| e.to_string())?;
        Ok(Self {
            http: http::client().map_err(|e| e.to_string())?,
            keyed,
            base,
            gap: REQUEST_GAP,
            key: None,
        })
    }

    /// Uses the account key, if the client talks to Pirate Face itself.
    pub fn with_key(mut self, key: Key) -> Result<Self, String> {
        if !key_host_allowed(&self.base) {
            return Err(format!(
                "the Pirate Face key is only sent to https://pirateface.co, not {}",
                self.base.host_str().unwrap_or("this URL")
            ));
        }
        self.key = Some(key);
        Ok(self)
    }

    pub fn has_key(&self) -> bool {
        self.key.is_some()
    }

    fn keyed_get(&self, url: Url) -> Result<reqwest::RequestBuilder, ItemError> {
        let key = self.key.as_ref().ok_or(ItemError::NoKey)?;
        Ok(self.keyed.get(url).bearer_auth(&key.0))
    }

    /// The account's seeding tracker: the last line of `/api/trackers`, if
    /// it has the expected form. Never log what this returns.
    pub async fn seeding_tracker(&self) -> Result<Option<String>, ItemError> {
        let req = self.keyed_get(self.url("/api/trackers"))?;
        let (body, _) = http::read(req, 1 << 20).await?;
        let text = String::from_utf8_lossy(&body);
        Ok(text
            .split_whitespace()
            .last()
            .filter(|t| is_seeding_tracker(t))
            .map(str::to_owned))
    }

    /// Licences whose terms must be accepted before Pirate Face releases a
    /// magnet (`acceptFirst` in `/api/licenses`).
    pub async fn terms_licenses(&self) -> Result<Vec<TermsLicense>, ItemError> {
        #[derive(Deserialize)]
        struct All {
            #[serde(default)]
            licenses: Vec<TermsLicense>,
        }
        let (body, _) = http::read(self.http.get(self.url("/api/licenses")), 4 << 20).await?;
        let all: All = serde_json::from_slice(&body)
            .map_err(|e| ItemError::Invalid(format!("licences: {e}")))?;
        Ok(all
            .licenses
            .into_iter()
            .filter(|l| l.accept_first)
            .collect())
    }

    /// Accepts a licence's terms for one repository (and quant) on the
    /// admin's behalf and returns the listing Pirate Face then releases.
    /// Only call this after the admin accepted the terms in the web UI.
    pub async fn accept_terms(
        &self,
        repo: &str,
        quant: Option<&str>,
        license: &str,
    ) -> Result<CatalogItem, ItemError> {
        let mut url = self.url("/api/torrents");
        url.query_pairs_mut().append_pair("repo", repo);
        if let Some(q) = quant {
            url.query_pairs_mut().append_pair("quant", q);
        }
        url.query_pairs_mut().append_pair("accept_terms", license);
        let (body, _) = http::read(self.keyed_get(url)?, MAX_DETAIL_BYTES)
            .await
            .map_err(terms_error)?;
        let detail: Detail = serde_json::from_slice(&body)
            .map_err(|e| ItemError::Invalid(format!("detail: {e}")))?;
        let magnet = detail
            .magnet
            .as_deref()
            .and_then(parse_magnet)
            .ok_or_else(|| ItemError::Invalid("Pirate Face released no magnet".into()))?;
        let v1 = magnet
            .infohash_v1
            .clone()
            .or_else(|| detail.infohash.clone())
            .ok_or_else(|| ItemError::Invalid("no v1 info hash to fetch the torrent by".into()))?;
        let item = FeedItem {
            repo: repo.to_owned(),
            infohash_v1: Some(v1.to_ascii_lowercase()),
            infohash_v2: magnet.infohash_v2.clone(),
            magnet: Some(magnet.cleaned.clone()),
            revision: detail.revision.clone(),
            size_bytes: None,
            seeders: detail.seeders,
        };
        tokio::time::sleep(self.gap).await;
        let torrent = self.torrent(&v1.to_ascii_lowercase()).await?;
        build_item(&item, &detail, &torrent)
    }

    /// Changes the pause between requests (tests use none).
    pub fn with_request_gap(mut self, gap: Duration) -> Self {
        self.gap = gap;
        self
    }

    fn url(&self, path: &str) -> Url {
        let mut url = self.base.clone();
        url.set_path(path);
        url
    }

    pub async fn feed(&self) -> Result<Vec<FeedItem>, SyncError> {
        let (body, _) = http::read(self.http.get(self.url(FEED_PATH)), MAX_FEED_BYTES).await?;
        let text = String::from_utf8(body).map_err(|_| SyncError::Feed("not UTF-8".into()))?;
        parse_feed(&text).map_err(SyncError::Feed)
    }

    pub async fn detail(&self, repo: &str, quant: Option<&str>) -> Result<Detail, ItemError> {
        let mut url = self.url("/api/torrents");
        url.query_pairs_mut().append_pair("repo", repo);
        if let Some(q) = quant {
            url.query_pairs_mut().append_pair("quant", q);
        }
        let (body, _) = http::read(self.http.get(url), MAX_DETAIL_BYTES)
            .await
            .map_err(terms_error)?;
        serde_json::from_slice(&body).map_err(|e| ItemError::Invalid(format!("detail: {e}")))
    }

    /// The details for the torrent a feed item names. A repository can have
    /// one torrent per quant; the default answer may be another quant's.
    async fn detail_for(&self, item: &FeedItem) -> Result<Detail, ItemError> {
        let first = self.detail(&item.repo, None).await?;
        let wanted = item.infohash_v1.as_deref();
        let matches = |d: &Detail| {
            wanted.is_none()
                || d.infohash
                    .as_deref()
                    .is_some_and(|h| h.eq_ignore_ascii_case(wanted.unwrap_or_default()))
        };
        if matches(&first) {
            return Ok(first);
        }
        let others: Vec<String> = first
            .quants
            .iter()
            .map(|q| q.quant.clone())
            .filter(|q| Some(q) != first.quant.as_ref())
            .take(MAX_QUANT_LOOKUPS)
            .collect();
        for quant in others {
            tokio::time::sleep(self.gap).await;
            let d = self.detail(&item.repo, Some(&quant)).await?;
            if matches(&d) {
                return Ok(d);
            }
        }
        Err(ItemError::Invalid(
            "no quant of the repository has this torrent".into(),
        ))
    }

    async fn torrent(&self, infohash_v1: &str) -> Result<Vec<u8>, ItemError> {
        let url = self.url(&format!("/api/torrents/{infohash_v1}.torrent"));
        Ok(http::read(self.http.get(url), MAX_TORRENT_BYTES).await?.0)
    }

    /// Everything about one new feed item, as a catalog item.
    pub async fn fetch_item(&self, item: &FeedItem) -> Result<CatalogItem, ItemError> {
        let detail = self.detail_for(item).await?;
        let v1 = item
            .infohash_v1
            .as_deref()
            .ok_or_else(|| ItemError::Invalid("no v1 info hash to fetch the torrent by".into()))?;
        tokio::time::sleep(self.gap).await;
        let torrent = self.torrent(v1).await?;
        build_item(item, &detail, &torrent)
    }
}

#[derive(Debug, thiserror::Error)]
pub enum ItemError {
    #[error(transparent)]
    Fetch(#[from] FetchError),
    #[error("{0}")]
    Invalid(String),
    /// The licence's terms must be accepted before Pirate Face releases the
    /// magnet. Only the admin can do that.
    #[error("Pirate Face releases this model only after its licence terms are accepted")]
    NeedsTerms,
    #[error("this needs a Pirate Face key ({KEY_ENV})")]
    NoKey,
}

/// A 401 or 403 from `/api/torrents` means terms to accept first.
fn terms_error(e: FetchError) -> ItemError {
    match e {
        FetchError::Status {
            status: 401 | 403, ..
        } => ItemError::NeedsTerms,
        other => ItemError::Fetch(other),
    }
}

/// Puts a feed item, its details and its `.torrent` together.
pub fn build_item(
    item: &FeedItem,
    detail: &Detail,
    torrent: &[u8],
) -> Result<CatalogItem, ItemError> {
    let external_id = item
        .external_id()
        .ok_or_else(|| ItemError::Invalid("no info hash".into()))?
        .to_owned();
    if detail.repo_id != item.repo {
        return Err(ItemError::Invalid(format!(
            "details are for {}, not {}",
            detail.repo_id, item.repo
        )));
    }
    let meta = metainfo::parse(torrent).map_err(|e| ItemError::Invalid(e.to_string()))?;

    let checksums: HashMap<&str, String> = detail
        .files
        .iter()
        .filter_map(|f| {
            let sha = f.sha256.as_deref()?.to_ascii_lowercase();
            is_hex(&sha, 64).then_some((f.path.as_str(), sha))
        })
        .collect();
    let mut files = Vec::with_capacity(meta.files.len());
    for f in &meta.files {
        if !safe_path(&f.path) {
            return Err(ItemError::Invalid(format!("unsafe path {:?}", f.path)));
        }
        files.push(FileEntry {
            path: f.path.clone(),
            size: f.size,
            sha256: checksums.get(f.path.as_str()).cloned(),
            pieces_root: f.pieces_root.clone(),
            format: None,
        });
    }

    let revision = detail
        .revision
        .as_deref()
        .map(str::to_ascii_lowercase)
        .filter(|r| is_hex(r, 40))
        .or_else(|| item.revision.clone());
    let magnet = item.magnet.clone().or_else(|| {
        detail
            .magnet
            .as_deref()
            .and_then(parse_magnet)
            .map(|m| m.cleaned)
    });
    let subset = (detail.quants.len() > 1)
        .then(|| detail.quant.clone())
        .flatten();
    let size_bytes = Some(files.iter().map(|f| f.size).sum::<u64>());
    let ready = magnet.is_some() && !files.is_empty();
    let raw = serde_json::json!({
        "source": detail.source,
        "status": detail.status,
        "hf": detail.hf,
        "quant": detail.quant,
    });

    Ok(CatalogItem {
        external_id,
        repo_type: RepoType::Model,
        repo_id: item.repo.clone(),
        provider_updated_at: revision.clone(),
        revision,
        license: None,
        subset,
        size_bytes,
        files,
        torrent: Some(TorrentRef {
            infohash_v1: item.infohash_v1.clone(),
            infohash_v2: item.infohash_v2.clone(),
            name: Some(meta.name),
            piece_length: Some(meta.piece_length),
            magnet,
            webseeds: Vec::new(),
        }),
        tier: None,
        health: None,
        seeders: detail.seeders.or(item.seeders),
        leechers: detail.leechers,
        slice_min_seeders: None,
        verified_witnesses: None,
        security_status: None,
        ready,
        raw_json: Some(raw.to_string()),
    })
}

// --- Sync ----------------------------------------------------------------

#[derive(Debug, thiserror::Error)]
pub enum SyncError {
    #[error(transparent)]
    Fetch(#[from] FetchError),
    #[error("feed: {0}")]
    Feed(String),
    #[error(transparent)]
    Store(#[from] StoreError),
}

impl SyncError {
    pub fn retry_after(&self) -> Option<Duration> {
        match self {
            SyncError::Fetch(e) => e.retry_after(),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, serde::Serialize)]
pub struct FeedStats {
    pub feed_items: u64,
    /// Already stored; seeders updated.
    pub updated: u64,
    pub added: u64,
    /// New items whose details could not be fetched or made sense of.
    pub skipped: u64,
}

/// Reads the feed once and stores what is new.
pub async fn sync_once(
    pool: &SqlitePool,
    provider_id: i64,
    client: &Client,
) -> Result<FeedStats, SyncError> {
    store::record_attempt(pool, provider_id).await?;
    let items = client.feed().await?;
    let mut stats = FeedStats {
        feed_items: items.len() as u64,
        ..FeedStats::default()
    };
    for item in &items {
        let Some(id) = item.external_id() else {
            continue;
        };
        let ready: Option<bool> = sqlx::query_scalar(
            "SELECT ready FROM listing WHERE provider_id = ?1 AND external_id = ?2",
        )
        .bind(provider_id)
        .bind(id)
        .fetch_optional(pool)
        .await
        .map_err(store::StoreError::from)?;
        // Listings the magnet index added still need their details.
        if ready == Some(true)
            && store::update_swarm(pool, provider_id, id, item.seeders, None).await?
        {
            stats.updated += 1;
            continue;
        }
        tokio::time::sleep(client.gap).await;
        match client.fetch_item(item).await {
            Ok(catalog_item) => {
                store::apply_listings(pool, provider_id, std::slice::from_ref(&catalog_item))
                    .await?;
                stats.added += 1;
            }
            // A rate limit applies to the whole feed; stop and back off.
            Err(ItemError::Fetch(e)) if e.retry_after().is_some() => return Err(e.into()),
            Err(e) => {
                tracing::warn!(repo = %item.repo, "Pirate Face: skipping a feed item: {e}");
                stats.skipped += 1;
            }
        }
    }
    store::record_synced(pool, provider_id).await?;
    Ok(stats)
}

/// Settings for the Pirate Face provider.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Settings {
    pub enabled: bool,
    pub url: String,
    /// Hours between feed checks. At least 6, the cadence Pirate Face asks
    /// tools to keep.
    pub interval_hours: u64,
    /// Download and seed the magnet-index torrent, Pirate Face's full
    /// catalog. Needs the torrent engine.
    pub index: bool,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            enabled: true,
            url: DEFAULT_URL.into(),
            interval_hours: 6,
            index: true,
        }
    }
}

impl Settings {
    pub fn interval(&self) -> Duration {
        Duration::from_secs(self.interval_hours.max(6) * 3600)
    }
}

/// Syncs on a timer until the task is dropped. Failures back off, doubling
/// from 30 minutes up to the interval, or wait as long as the server asks.
pub async fn run(pool: SqlitePool, settings: Settings) {
    let client = match Client::new(&settings.url) {
        Ok(c) => c,
        Err(e) => {
            tracing::error!("Pirate Face: {e}");
            return;
        }
    };
    let provider_id = match store::ensure_provider(&pool, KIND, KIND).await {
        Ok(id) => id,
        Err(e) => {
            tracing::error!("Pirate Face: cannot register provider: {e}");
            return;
        }
    };
    let interval = settings.interval();
    let first_backoff = Duration::from_secs(1800);
    let mut backoff = first_backoff;
    loop {
        let wait = match sync_once(&pool, provider_id, &client).await {
            Ok(stats) => {
                tracing::info!(
                    items = stats.feed_items,
                    added = stats.added,
                    updated = stats.updated,
                    skipped = stats.skipped,
                    "Pirate Face: feed synced"
                );
                backoff = first_backoff;
                interval
            }
            Err(e) => {
                let _ = store::record_error(&pool, provider_id, &e.to_string()).await;
                let wait = e.retry_after().unwrap_or(backoff).max(backoff);
                tracing::warn!("Pirate Face: sync failed: {e}; next try in {wait:?}");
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

    const FEED: &str = include_str!("../../fixtures/pirateface/feed.xml");
    const ECHO_V1: &str = "e9849e8df34de6d2638b8bf726b5ea644de09c70";
    const ECHO_V2: &str = "54301c7759df0928134bbdfb286f276e3cc4967b3272b95be9b047b44ef47ee4";

    #[test]
    fn feed_items_parse_and_lose_their_web_seeds() {
        let items = parse_feed(FEED).unwrap();
        assert_eq!(items.len(), 2);
        let echo = items
            .iter()
            .find(|i| i.repo == "chaoyinshe/EchoVLM")
            .unwrap();
        assert_eq!(echo.infohash_v1.as_deref(), Some(ECHO_V1));
        assert_eq!(echo.infohash_v2.as_deref(), Some(ECHO_V2));
        assert_eq!(echo.external_id(), Some(ECHO_V2));
        assert_eq!(
            echo.revision.as_deref(),
            Some("8ddaef2a496f37034b61cb979d47760dfc76f9da")
        );
        assert_eq!(echo.seeders, Some(0));
        assert!(echo.size_bytes.is_some_and(|s| s > 20_000_000_000));
        let magnet = echo.magnet.as_deref().unwrap();
        assert!(!magnet.contains("ws="), "{magnet}");
        assert!(magnet.contains("tr="), "{magnet}");
        let again = parse_magnet(magnet).unwrap();
        assert_eq!(again.infohash_v2.as_deref(), Some(ECHO_V2));
    }

    #[test]
    fn bad_feed_items_are_left_out() {
        let xml = r#"<rss><channel>
            <item><title>../etc</title><pf:infohash>0000000000000000000000000000000000000000</pf:infohash></item>
            <item><title>a/b</title><pf:infohash>nothex</pf:infohash></item>
            <item><title>a/c</title><pf:infohash>ABCDEFABCDEFABCDEFABCDEFABCDEFABCDEFABCD</pf:infohash><pf:seeders>3</pf:seeders></item>
        </channel></rss>"#;
        let items = parse_feed(xml).unwrap();
        assert_eq!(items.len(), 1);
        assert_eq!(
            items[0].infohash_v1.as_deref(),
            Some("abcdefabcdefabcdefabcdefabcdefabcdefabcd")
        );
        assert!(
            parse_feed("<rss><item>").is_err() || parse_feed("<rss><item>").unwrap().is_empty()
        );
    }

    #[test]
    fn an_item_combines_feed_details_and_torrent() {
        let items = parse_feed(FEED).unwrap();
        let echo = items
            .iter()
            .find(|i| i.repo == "chaoyinshe/EchoVLM")
            .unwrap();
        let detail: Detail =
            serde_json::from_str(include_str!("../../fixtures/pirateface/echovlm.json")).unwrap();
        let torrent = include_bytes!("../../fixtures/pirateface/echovlm.torrent");
        let item = build_item(echo, &detail, torrent).unwrap();

        assert_eq!(item.external_id, ECHO_V2);
        assert_eq!(item.files.len(), 17);
        assert!(item.files.iter().all(|f| f.sha256.is_some()));
        assert!(item.files.iter().all(|f| f.pieces_root.is_some()));
        assert_eq!(item.subset, None, "only one quant");
        assert!(item.ready);
        let t = item.torrent.unwrap();
        assert_eq!(t.name.as_deref(), Some("EchoVLM"));
        assert!(t.webseeds.is_empty());

        let mut other = echo.clone();
        other.repo = "someone/else".into();
        assert!(build_item(&other, &detail, torrent).is_err());
    }
}
