//! Which files of a torrent to download.
//!
//! A selection is a list of patterns matched against a file's path in the
//! repository (the path inside the torrent, without the torrent's own
//! folder). A pattern matches a path when:
//!
//! - it ends with `/` and the path starts with it (a folder), or
//! - it contains `*` or `?` and matches as a wildcard (`*` matches any run
//!   of characters, `/` included; `?` matches one character), or
//! - it equals the path, or names a folder the path is in.
//!
//! An empty selection means every file.

use serde::{Deserialize, Serialize};

/// The most patterns one selection may hold.
pub const MAX_PATTERNS: usize = 1000;
const MAX_PATTERN_LEN: usize = 1024;

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Selection(Vec<String>);

impl Selection {
    pub fn all() -> Self {
        Self(Vec::new())
    }

    /// Checks and tidies patterns from a request.
    pub fn new(patterns: Vec<String>) -> Result<Self, String> {
        if patterns.len() > MAX_PATTERNS {
            return Err(format!("at most {MAX_PATTERNS} file patterns"));
        }
        let mut out = Vec::with_capacity(patterns.len());
        for p in patterns {
            let p = p.trim().trim_start_matches('/').to_owned();
            if p.is_empty() {
                continue;
            }
            if p.len() > MAX_PATTERN_LEN {
                return Err("a file pattern is too long".into());
            }
            if p.split('/').any(|part| part == ".." || part == ".") {
                return Err(format!("{p:?} is not a usable file pattern"));
            }
            if p.chars().any(char::is_control) {
                return Err("file patterns cannot hold control characters".into());
            }
            if !out.contains(&p) {
                out.push(p);
            }
        }
        Ok(Self(out))
    }

    /// Reads a selection stored as JSON; anything unreadable means all.
    pub fn from_json(text: Option<&str>) -> Self {
        text.and_then(|t| serde_json::from_str(t).ok())
            .unwrap_or_default()
    }

    pub fn is_all(&self) -> bool {
        self.0.is_empty()
    }

    pub fn patterns(&self) -> &[String] {
        &self.0
    }

    /// Whether a repository path is selected.
    pub fn matches(&self, path: &str) -> bool {
        self.is_all() || self.0.iter().any(|p| pattern_matches(p, path))
    }

    /// Whether a path as the engine names it is selected. Multi-file
    /// torrents put files under a folder named after the torrent, so the
    /// path is tried with and without its first part.
    pub fn matches_engine_path(&self, engine_path: &str) -> bool {
        if self.is_all() || self.matches(engine_path) {
            return true;
        }
        engine_path
            .split_once('/')
            .is_some_and(|(_, rest)| self.matches(rest))
    }
}

fn pattern_matches(pattern: &str, path: &str) -> bool {
    if pattern.contains(['*', '?']) {
        return wildcard(pattern.as_bytes(), path.as_bytes());
    }
    if let Some(folder) = pattern.strip_suffix('/') {
        return path.starts_with(pattern) || path == folder;
    }
    path == pattern
        || path
            .strip_prefix(pattern)
            .is_some_and(|rest| rest.starts_with('/'))
}

/// `*` and `?` wildcard match, without backtracking blow-up.
fn wildcard(pattern: &[u8], text: &[u8]) -> bool {
    let (mut p, mut t) = (0, 0);
    let mut star: Option<usize> = None;
    let mut mark = 0;
    while t < text.len() {
        if p < pattern.len() && (pattern[p] == b'?' || pattern[p] == text[t]) {
            p += 1;
            t += 1;
        } else if p < pattern.len() && pattern[p] == b'*' {
            star = Some(p);
            mark = t;
            p += 1;
        } else if let Some(s) = star {
            p = s + 1;
            mark += 1;
            t = mark;
        } else {
            return false;
        }
    }
    while p < pattern.len() && pattern[p] == b'*' {
        p += 1;
    }
    p == pattern.len()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sel(p: &[&str]) -> Selection {
        Selection::new(p.iter().map(|s| (*s).to_owned()).collect()).unwrap()
    }

    #[test]
    fn empty_selects_everything() {
        assert!(Selection::all().matches("anything/at/all"));
        assert!(sel(&["", "  "]).is_all());
    }

    #[test]
    fn folders_files_and_wildcards() {
        let s = sel(&["q4/", "config.json", "*Q8_0*", "data"]);
        assert!(s.matches("q4/model.gguf"));
        assert!(s.matches("config.json"));
        assert!(!s.matches("sub/config.json"));
        assert!(s.matches("model-Q8_0.gguf"));
        assert!(s.matches("deep/model-Q8_0-00001.gguf"));
        assert!(s.matches("data/train/0001.parquet"));
        assert!(!s.matches("database.bin"));
        assert!(!s.matches("q5/model.gguf"));
        assert!(sel(&["a?c"]).matches("abc"));
        assert!(!sel(&["a?c"]).matches("abbc"));
    }

    #[test]
    fn engine_paths_may_carry_the_torrent_folder() {
        let s = sel(&["q4/"]);
        assert!(s.matches_engine_path("repo-name/q4/x.gguf"));
        assert!(s.matches_engine_path("q4/x.gguf"));
        assert!(!s.matches_engine_path("repo-name/q5/x.gguf"));
    }

    #[test]
    fn bad_patterns_are_refused() {
        assert!(Selection::new(vec!["../etc".into()]).is_err());
        assert!(Selection::new(vec!["a/./b".into()]).is_err());
        assert!(Selection::new(vec!["x".repeat(2000)]).is_err());
        assert_eq!(sel(&["/lead", "lead"]).patterns(), ["lead"]);
    }

    #[test]
    fn wildcards_do_not_blow_up() {
        let text = "a".repeat(5000);
        assert!(!wildcard(b"*a*a*a*a*a*a*b", text.as_bytes()));
    }
}
