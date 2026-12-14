//! Hugging Face: file lists and checksums at a pinned commit, the download
//! URL for each file, and the cross-check of another provider's manifest
//! against them.
//!
//! Hugging Face is the upstream for nearly everything Nunatak archives.
//! OpenFace and Pirate Face publish SHA-256 checksums that they computed
//! themselves; before trusting a manifest, Nunatak compares it with what
//! Hugging Face reports for the same commit. Large files are stored in LFS
//! (or Xet) and Hugging Face gives their SHA-256 directly. Small files are
//! plain git objects, with only a git hash, so for those the sizes are
//! compared instead.
//!
//! No account is needed for public repositories. Gated repositories answer
//! 401 or 403 until the user accepts their terms on Hugging Face and gives
//! Nunatak a token; Nunatak never accepts terms itself.

use std::collections::HashMap;
use std::path::Path;

use sha2::{Digest, Sha256};
use tokio::io::{AsyncReadExt, AsyncSeekExt, AsyncWriteExt};

use serde::{Deserialize, Serialize};
use url::Url;

use super::http::{self, FetchError};
use crate::catalog::{FileEntry, RepoType, is_hex, safe_path, valid_repo_id};

pub const KIND: &str = "huggingface";
pub const DEFAULT_URL: &str = "https://huggingface.co";
const MAX_PAGE_BYTES: u64 = 64 << 20;
/// Most pages of a file listing to follow. Hugging Face pages hold about a
/// thousand entries, so this allows very large datasets.
const MAX_PAGES: usize = 2000;

#[derive(Debug, thiserror::Error)]
pub enum HfError {
    #[error(transparent)]
    Fetch(#[from] FetchError),
    #[error(
        "the repository is gated or private; accept its terms on Hugging Face and give Nunatak a token"
    )]
    Gated,
    #[error("not found on Hugging Face")]
    NotFound,
    #[error("unexpected answer: {0}")]
    Invalid(String),
}

impl HfError {
    fn from_fetch(e: FetchError) -> Self {
        match e {
            FetchError::Status {
                status: 401 | 403, ..
            } => HfError::Gated,
            FetchError::Status { status: 404, .. } => HfError::NotFound,
            other => HfError::Fetch(other),
        }
    }
}

/// Environment variable holding a Hugging Face access token, for gated
/// repositories. Optional. Hugging Face's own tools use the same name.
pub const TOKEN_ENV: &str = "HF_TOKEN";

/// The `[huggingface]` section of the config file.
///
/// ```toml
/// [huggingface]               # optional; these are the defaults
/// url = "https://huggingface.co"
/// fallback = true             # fetch over HTTPS when a torrent stalls
/// stall_minutes = 30          # no progress for this long counts as stalled
/// ```
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Settings {
    pub url: String,
    pub fallback: bool,
    pub stall_minutes: u64,
    /// Files fetched from one host at once, across all jobs.
    pub downloads_per_host: u8,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            url: DEFAULT_URL.to_owned(),
            fallback: true,
            stall_minutes: 30,
            downloads_per_host: 4,
        }
    }
}

/// One file in a repository at a commit.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct HfFile {
    pub path: String,
    pub size: u64,
    /// For files in LFS or Xet storage.
    pub sha256: Option<String>,
    /// Git object hash (SHA-1 of the git blob, or of the LFS pointer).
    pub git_oid: Option<String>,
}

#[derive(Debug, Deserialize)]
struct TreeEntry {
    #[serde(rename = "type")]
    kind: String,
    path: String,
    #[serde(default)]
    size: u64,
    oid: Option<String>,
    lfs: Option<LfsInfo>,
}

#[derive(Debug, Deserialize)]
struct LfsInfo {
    oid: String,
    size: Option<u64>,
}

#[derive(Debug, Deserialize)]
struct RevisionInfo {
    sha: String,
}

fn api_kind(repo_type: RepoType) -> &'static str {
    match repo_type {
        RepoType::Model => "models",
        RepoType::Dataset => "datasets",
    }
}

#[derive(Debug, Clone)]
pub struct Client {
    http: reqwest::Client,
    download: reqwest::Client,
    base: Url,
    token: Option<String>,
    limits: std::sync::Arc<http::HostLimits>,
}

impl Client {
    pub fn new(base_url: &str) -> Result<Self, String> {
        let base = Url::parse(base_url).map_err(|e| format!("bad URL {base_url:?}: {e}"))?;
        Ok(Self {
            http: http::client().map_err(|e| e.to_string())?,
            download: http::download_client().map_err(|e| e.to_string())?,
            base,
            token: None,
            limits: std::sync::Arc::new(http::HostLimits::new(4)),
        })
    }

    /// At most `per_host` downloads to one host at a time.
    pub fn with_downloads_per_host(mut self, per_host: u8) -> Self {
        self.limits = std::sync::Arc::new(http::HostLimits::new(usize::from(per_host)));
        self
    }

    /// Sends `token` with every request, for gated repositories.
    pub fn with_token(mut self, token: Option<String>) -> Self {
        self.token = token.filter(|t| !t.is_empty());
        self
    }

    /// `{base}/api/{models|datasets}/{owner}/{name}/{what}/{revision}`, with
    /// the revision as one path segment even if it contains slashes.
    fn api_url(
        &self,
        repo_type: RepoType,
        repo_id: &str,
        what: &str,
        revision: &str,
    ) -> Result<Url, HfError> {
        if !valid_repo_id(repo_id) {
            return Err(HfError::Invalid(format!("bad repository ID {repo_id:?}")));
        }
        let (owner, name) = repo_id.split_once('/').unwrap_or_default();
        let mut url = self.base.clone();
        url.path_segments_mut()
            .map_err(|_| HfError::Invalid("base URL cannot have a path".into()))?
            .clear()
            .extend(["api", api_kind(repo_type), owner, name, what, revision]);
        Ok(url)
    }

    fn get(&self, url: Url) -> reqwest::RequestBuilder {
        let req = self.http.get(url);
        match &self.token {
            Some(t) => req.bearer_auth(t),
            None => req,
        }
    }

    /// The commit a branch, tag or commit currently points to.
    pub async fn resolve(
        &self,
        repo_type: RepoType,
        repo_id: &str,
        revision: &str,
    ) -> Result<String, HfError> {
        let url = self.api_url(repo_type, repo_id, "revision", revision)?;
        let (body, _) = http::read(self.get(url), MAX_PAGE_BYTES)
            .await
            .map_err(HfError::from_fetch)?;
        let info: RevisionInfo =
            serde_json::from_slice(&body).map_err(|e| HfError::Invalid(e.to_string()))?;
        let sha = info.sha.to_ascii_lowercase();
        if !is_hex(&sha, 40) {
            return Err(HfError::Invalid(format!("{sha:?} is not a commit")));
        }
        Ok(sha)
    }

    /// Every file of the repository at `revision`, following pages.
    pub async fn files(
        &self,
        repo_type: RepoType,
        repo_id: &str,
        revision: &str,
    ) -> Result<Vec<HfFile>, HfError> {
        let mut url = self.api_url(repo_type, repo_id, "tree", revision)?;
        url.query_pairs_mut()
            .append_pair("recursive", "true")
            .append_pair("expand", "false");
        let mut next = Some(url);
        let mut files = Vec::new();
        let mut pages = 0;
        while let Some(url) = next.take() {
            pages += 1;
            if pages > MAX_PAGES {
                return Err(HfError::Invalid(format!("more than {MAX_PAGES} pages")));
            }
            let (body, headers) = http::read(self.get(url), MAX_PAGE_BYTES)
                .await
                .map_err(HfError::from_fetch)?;
            let entries: Vec<TreeEntry> =
                serde_json::from_slice(&body).map_err(|e| HfError::Invalid(e.to_string()))?;
            for e in entries {
                if e.kind != "file" {
                    continue;
                }
                if !safe_path(&e.path) {
                    return Err(HfError::Invalid(format!("unsafe path {:?}", e.path)));
                }
                let sha256 = e
                    .lfs
                    .as_ref()
                    .map(|l| l.oid.to_ascii_lowercase())
                    .filter(|o| is_hex(o, 64));
                let size = e.lfs.as_ref().and_then(|l| l.size).unwrap_or(e.size);
                files.push(HfFile {
                    path: e.path,
                    size,
                    sha256,
                    git_oid: e.oid,
                });
            }
            next = next_link(&headers)
                .and_then(|u| Url::parse(&u).ok())
                // Only follow pages on the same server.
                .filter(|u| u.origin() == self.base.origin());
        }
        Ok(files)
    }

    /// Where to download one file over HTTPS. It redirects to a CDN.
    pub fn file_url(
        &self,
        repo_type: RepoType,
        repo_id: &str,
        revision: &str,
        path: &str,
    ) -> Result<Url, HfError> {
        if !valid_repo_id(repo_id) || !safe_path(path) {
            return Err(HfError::Invalid("bad repository ID or path".into()));
        }
        let (owner, name) = repo_id.split_once('/').unwrap_or_default();
        let mut url = self.base.clone();
        {
            let mut segs = url
                .path_segments_mut()
                .map_err(|_| HfError::Invalid("base URL cannot have a path".into()))?;
            segs.clear();
            if repo_type == RepoType::Dataset {
                segs.push("datasets");
            }
            segs.extend([owner, name, "resolve", revision]);
            segs.extend(path.split('/'));
        }
        Ok(url)
    }
}

impl Client {
    /// Downloads `url` to `dest`, continuing after the bytes `dest` already
    /// holds, and returns the SHA-256 of the whole file. `on_bytes` is
    /// called with the file's length as it grows. The file is flushed to
    /// disk before this returns.
    pub async fn download(
        &self,
        url: Url,
        dest: &Path,
        size: u64,
        mut on_bytes: impl FnMut(u64),
    ) -> Result<String, DownloadError> {
        if let Some(parent) = dest.parent() {
            tokio::fs::create_dir_all(parent).await?;
        }
        let mut file = tokio::fs::OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(false)
            .open(dest)
            .await?;
        let mut have = file.metadata().await?.len();
        if have > size {
            file.set_len(0).await?;
            have = 0;
        }
        // Hash what is already there, then continue from its end.
        let mut hasher = Sha256::new();
        let mut buf = vec![0u8; 1 << 20];
        let mut read = 0;
        while read < have {
            let n = file.read(&mut buf).await?;
            if n == 0 {
                break;
            }
            hasher.update(&buf[..n]);
            read += n as u64;
        }
        if have < size {
            // Redirects to a CDN are followed by the client; the limit is
            // on the host we ask.
            let host = url.host_str().unwrap_or_default().to_owned();
            let _slot = self
                .limits
                .enter(&host)
                .await
                .map_err(|left| FetchError::Status {
                    status: 429,
                    retry_after: Some(left),
                })?;
            let mut req = self.download.get(url);
            if let Some(t) = &self.token {
                req = req.bearer_auth(t);
            }
            if have > 0 {
                req = req.header(reqwest::header::RANGE, format!("bytes={have}-"));
            }
            let mut resp = req.send().await.map_err(FetchError::from)?;
            let status = resp.status();
            match status.as_u16() {
                206 => {}
                200 => {
                    // The server ignored the range: start again.
                    if have > 0 {
                        file.set_len(0).await?;
                        hasher = Sha256::new();
                        have = 0;
                    }
                }
                401 | 403 => return Err(DownloadError::Hf(HfError::Gated)),
                404 => return Err(DownloadError::Hf(HfError::NotFound)),
                code => {
                    let retry_after = http::retry_after(resp.headers());
                    if code == 429 || code == 503 {
                        self.limits
                            .back_off(&host, retry_after.unwrap_or(http::DEFAULT_BACK_OFF));
                    }
                    return Err(DownloadError::Hf(HfError::Fetch(FetchError::Status {
                        status: code,
                        retry_after,
                    })));
                }
            }
            file.seek(std::io::SeekFrom::Start(have)).await?;
            while let Some(chunk) = resp.chunk().await.map_err(FetchError::from)? {
                if have + chunk.len() as u64 > size {
                    return Err(DownloadError::TooLong { size });
                }
                file.write_all(&chunk).await?;
                hasher.update(&chunk);
                have += chunk.len() as u64;
                on_bytes(have);
            }
        }
        file.sync_all().await?;
        if have != size {
            return Err(DownloadError::Short { have, size });
        }
        Ok(hasher
            .finalize()
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect())
    }
}

#[derive(Debug, thiserror::Error)]
pub enum DownloadError {
    #[error(transparent)]
    Hf(#[from] HfError),
    #[error("disk: {0}")]
    Io(#[from] std::io::Error),
    #[error("the server sent more than the expected {size} bytes")]
    TooLong { size: u64 },
    #[error("the transfer ended at {have} of {size} bytes")]
    Short { have: u64, size: u64 },
}

impl From<FetchError> for DownloadError {
    fn from(e: FetchError) -> Self {
        DownloadError::Hf(HfError::Fetch(e))
    }
}

/// The `rel="next"` target of a `Link` header.
fn next_link(headers: &reqwest::header::HeaderMap) -> Option<String> {
    headers
        .get_all(reqwest::header::LINK)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(','))
        .find_map(|part| {
            let (target, params) = part.split_once(';')?;
            let is_next = params
                .split(';')
                .any(|p| p.trim().replace(' ', "") == "rel=\"next\"" || p.trim() == "rel=next");
            let target = target.trim().strip_prefix('<')?.strip_suffix('>')?;
            is_next.then(|| target.to_owned())
        })
}

/// A file whose size or checksum differs between a manifest and Hugging Face.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Mismatch {
    pub path: String,
    pub size: u64,
    pub upstream_size: u64,
    pub sha256: Option<String>,
    pub upstream_sha256: Option<String>,
}

/// How a manifest compares with Hugging Face at the same commit.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct CrossCheck {
    /// Same size and same SHA-256.
    pub matched: u64,
    /// Same size; no SHA-256 to compare, because Hugging Face keeps the file
    /// in git rather than LFS or the manifest has none.
    pub size_only: u64,
    pub mismatched: Vec<Mismatch>,
    /// In the manifest but not on Hugging Face.
    pub missing_upstream: Vec<String>,
    /// On Hugging Face but not in the manifest. Normal for a listing that
    /// covers part of a snapshot.
    pub not_in_manifest: u64,
}

impl CrossCheck {
    /// Nothing contradicts the manifest.
    pub fn agrees(&self) -> bool {
        self.mismatched.is_empty() && self.missing_upstream.is_empty()
    }
}

/// Compares a manifest's files with Hugging Face's list for the same commit.
pub fn cross_check(manifest: &[FileEntry], upstream: &[HfFile]) -> CrossCheck {
    let by_path: HashMap<&str, &HfFile> = upstream.iter().map(|f| (f.path.as_str(), f)).collect();
    let mut out = CrossCheck::default();
    let mut seen = 0u64;
    for f in manifest {
        let Some(up) = by_path.get(f.path.as_str()) else {
            out.missing_upstream.push(f.path.clone());
            continue;
        };
        seen += 1;
        let ours = f.sha256.as_deref().map(str::to_ascii_lowercase);
        let sha_differs = matches!((&ours, &up.sha256), (Some(a), Some(b)) if a != b);
        if f.size != up.size || sha_differs {
            out.mismatched.push(Mismatch {
                path: f.path.clone(),
                size: f.size,
                upstream_size: up.size,
                sha256: ours,
                upstream_sha256: up.sha256.clone(),
            });
        } else if ours.is_some() && up.sha256.is_some() {
            out.matched += 1;
        } else {
            out.size_only += 1;
        }
    }
    out.not_in_manifest = (upstream.len() as u64).saturating_sub(seen);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(path: &str, size: u64, sha: Option<&str>) -> FileEntry {
        FileEntry {
            path: path.into(),
            size,
            sha256: sha.map(|s| s.repeat(64)),
            pieces_root: None,
            format: None,
        }
    }

    fn up(path: &str, size: u64, sha: Option<&str>) -> HfFile {
        HfFile {
            path: path.into(),
            size,
            sha256: sha.map(|s| s.repeat(64)),
            git_oid: None,
        }
    }

    #[test]
    fn cross_check_sorts_files_into_outcomes() {
        let manifest = [
            entry("model.safetensors", 100, Some("a")),
            entry("config.json", 10, Some("b")),
            entry("bad.bin", 50, Some("c")),
            entry("short.bin", 50, None),
            entry("gone.bin", 5, Some("d")),
        ];
        let upstream = [
            up("model.safetensors", 100, Some("a")),
            // Small file kept in git: no SHA-256 upstream.
            up("config.json", 10, None),
            up("bad.bin", 50, Some("e")),
            up("short.bin", 49, None),
            up("extra.md", 1, None),
        ];
        let c = cross_check(&manifest, &upstream);
        assert_eq!(c.matched, 1);
        assert_eq!(c.size_only, 1);
        assert_eq!(
            c.mismatched
                .iter()
                .map(|m| m.path.as_str())
                .collect::<Vec<_>>(),
            ["bad.bin", "short.bin"]
        );
        assert_eq!(c.missing_upstream, ["gone.bin"]);
        assert_eq!(c.not_in_manifest, 1);
        assert!(!c.agrees());

        let c = cross_check(&manifest[..2], &upstream);
        assert!(c.agrees());
    }

    #[test]
    fn link_headers_give_the_next_page() {
        let mut h = reqwest::header::HeaderMap::new();
        h.insert(
            reqwest::header::LINK,
            r#"<https://hf.test/api/models/a/b/tree/main?cursor=xyz>; rel="next""#
                .parse()
                .unwrap(),
        );
        assert_eq!(
            next_link(&h).as_deref(),
            Some("https://hf.test/api/models/a/b/tree/main?cursor=xyz")
        );
        let mut h = reqwest::header::HeaderMap::new();
        h.insert(
            reqwest::header::LINK,
            r#"<https://hf.test/x>; rel="prev""#.parse().unwrap(),
        );
        assert_eq!(next_link(&h), None);
    }

    #[test]
    fn urls_keep_revisions_and_paths_in_their_place() {
        let c = Client::new("https://hf.test").unwrap();
        let u = c
            .api_url(RepoType::Dataset, "o/n", "tree", "refs/convert/parquet")
            .unwrap();
        assert_eq!(
            u.as_str(),
            "https://hf.test/api/datasets/o/n/tree/refs%2Fconvert%2Fparquet"
        );
        let u = c
            .file_url(RepoType::Model, "o/n", &"a".repeat(40), "sub/dir/f.bin")
            .unwrap();
        assert_eq!(
            u.as_str(),
            format!(
                "https://hf.test/o/n/resolve/{}/sub/dir/f.bin",
                "a".repeat(40)
            )
        );
        let u = c
            .file_url(RepoType::Dataset, "o/n", "main", "f.parquet")
            .unwrap();
        assert_eq!(
            u.as_str(),
            "https://hf.test/datasets/o/n/resolve/main/f.parquet"
        );
        assert!(c.file_url(RepoType::Model, "o/n", "main", "../x").is_err());
        assert!(c.api_url(RepoType::Model, "../n", "tree", "main").is_err());
    }
}
