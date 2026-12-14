//! The catalog: what providers offer, in one provider-neutral form.
//!
//! Each provider adapter turns its own records into [`CatalogItem`]s; the
//! store writes them to the database the same way for every provider.

pub mod metainfo;
pub mod query;
pub mod store;

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum RepoType {
    Model,
    Dataset,
}

impl RepoType {
    pub fn as_str(self) -> &'static str {
        match self {
            RepoType::Model => "model",
            RepoType::Dataset => "dataset",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "model" => Some(RepoType::Model),
            "dataset" => Some(RepoType::Dataset),
            _ => None,
        }
    }
}

/// One file in a listing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileEntry {
    /// Relative, '/'-separated, checked by [`safe_path`].
    pub path: String,
    pub size: u64,
    /// Lowercase hex SHA-256, when the provider gives one.
    pub sha256: Option<String>,
    /// BEP 52 pieces root, lowercase hex.
    pub pieces_root: Option<String>,
    pub format: Option<String>,
}

/// A torrent that carries a listing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TorrentRef {
    pub infohash_v1: Option<String>,
    pub infohash_v2: Option<String>,
    pub name: Option<String>,
    pub piece_length: Option<u64>,
    pub magnet: Option<String>,
    pub webseeds: Vec<String>,
}

/// One provider's record of all or part of a snapshot.
#[derive(Debug, Clone, PartialEq)]
pub struct CatalogItem {
    /// Stable ID within the provider. Changes when the provider repacks.
    pub external_id: String,
    pub repo_type: RepoType,
    pub repo_id: String,
    /// Upstream commit, only when it is a full 40-character commit hash.
    pub revision: Option<String>,
    pub license: Option<String>,
    /// Set when the listing covers only part of the snapshot.
    pub subset: Option<String>,
    /// Size of this listing's files.
    pub size_bytes: Option<u64>,
    pub files: Vec<FileEntry>,
    pub torrent: Option<TorrentRef>,
    pub tier: Option<i64>,
    pub health: Option<String>,
    pub seeders: Option<i64>,
    pub leechers: Option<i64>,
    pub slice_min_seeders: Option<i64>,
    pub verified_witnesses: Option<i64>,
    pub security_status: Option<String>,
    /// The provider can serve it now.
    pub ready: bool,
    pub provider_updated_at: Option<String>,
    /// The provider's record, minus bulky parts already stored elsewhere.
    pub raw_json: Option<String>,
}

pub fn is_hex(s: &str, len: usize) -> bool {
    s.len() == len
        && s.bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// A path is safe to create under a download folder: relative, '/'-separated,
/// no empty, `.` or `..` components, no backslashes or control characters.
/// Paths from providers are untrusted; this check runs before they are stored.
pub fn safe_path(path: &str) -> bool {
    !path.is_empty()
        && path.len() <= 4096
        && !path.starts_with('/')
        && !path.contains('\\')
        && !path.chars().any(char::is_control)
        && path
            .split('/')
            .all(|c| !c.is_empty() && c != "." && c != "..")
}

/// A repository ID is `owner/name` with one slash and no unsafe characters.
pub fn valid_repo_id(id: &str) -> bool {
    let mut parts = id.split('/');
    let (Some(owner), Some(name), None) = (parts.next(), parts.next(), parts.next()) else {
        return false;
    };
    [owner, name].iter().all(|p| {
        !p.is_empty()
            && p.len() <= 128
            && *p != "."
            && *p != ".."
            && p.bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unsafe_paths_are_rejected() {
        for ok in [
            "a",
            "dir/file.bin",
            "a/b/c.safetensors",
            ".gitattributes",
            "x..y",
        ] {
            assert!(safe_path(ok), "{ok}");
        }
        for bad in [
            "",
            "/etc/passwd",
            "../x",
            "a/../b",
            "a//b",
            "a/./b",
            "a/",
            "a\\b",
            "a\nb",
            ".",
        ] {
            assert!(!safe_path(bad), "{bad:?}");
        }
    }

    #[test]
    fn repo_ids() {
        assert!(valid_repo_id("allenai/ai2_arc"));
        assert!(valid_repo_id("Qwen/Qwen2.5-7B-Instruct"));
        for bad in ["noslash", "a/b/c", "/b", "a/", "../b", "a/..", "a b/c"] {
            assert!(!valid_repo_id(bad), "{bad}");
        }
    }

    #[test]
    fn hex() {
        assert!(is_hex("0a", 2));
        assert!(!is_hex("0A", 2));
        assert!(!is_hex("0g", 2));
        assert!(!is_hex("0", 2));
    }
}
