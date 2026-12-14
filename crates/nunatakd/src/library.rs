//! The admin's view of one snapshot, and what the admin wants kept.
//!
//! - `GET /snapshots/{id}`: the snapshot, every provider's listing of it,
//!   what is held here, and the repository's other revisions.
//! - `GET /snapshots/{id}/tree?path=`: one folder of the file tree, paged,
//!   with folder sizes, so trees with many thousands of files stay fast.
//! - `PUT` and `DELETE /snapshots/{id}/pin`: pinned snapshots are never
//!   removed by clean-up. `DELETE /snapshots/{id}/manual` lets clean-up
//!   remove something downloaded by hand.
//! - `GET`, `PUT` and `DELETE /follows`: following a repository covers every
//!   revision of it; with `auto_fetch`, the planner downloads new revisions.
//! - `GET /find?q=`: what a repository name or URL, magnet link, info hash
//!   or SHA-256 matches in the catalog, for the manual add flow.
//! - `GET /audit`: the audit log, newest first.
//! - `GET`, `PUT` and `DELETE /settings/planner`: the planner's settings.

use std::collections::BTreeMap;

use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get, post, put};
use axum::{Json, Router};
use serde::{Deserialize, Serialize};
use sqlx::Row;

use crate::AppState;
use crate::auth::error;
use crate::catalog::query::{self, CatalogQuery};
use crate::catalog::{RepoType, is_hex, valid_repo_id};
use crate::jobs::audit_as;
use crate::planner;

/// Most entries in one page of a folder listing.
const MAX_TREE_PAGE: usize = 1000;
const DEFAULT_TREE_PAGE: usize = 200;

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/snapshots", post(add_from_huggingface))
        .route("/snapshots/{id}", get(snapshot))
        .route("/snapshots/{id}/tree", get(tree))
        .route("/snapshots/{id}/pin", put(pin).delete(unpin))
        .route("/snapshots/{id}/manual", delete(unmark_manual))
        .route("/follows", get(follows).put(follow).delete(unfollow))
        .route("/find", get(find))
        .route("/audit", get(audit_log))
        .route(
            "/settings/planner",
            get(planner_settings)
                .put(save_planner_settings)
                .delete(reset_planner_settings),
        )
}

/// Adds a Hugging Face repository no provider lists: downloads it over
/// HTTPS, makes a torrent of it and seeds it.
async fn add_from_huggingface(
    State(state): State<AppState>,
    Json(req): Json<crate::jobs::hfadd::HfAddRequest>,
) -> Response {
    use crate::jobs::hfadd::{self, HfAddError};
    use crate::providers::huggingface::HfError;
    if !valid_repo_id(&req.repo_id) {
        return error(StatusCode::BAD_REQUEST, "give a repository as owner/name");
    }
    match hfadd::create(&state, &req).await {
        Ok(job) => (StatusCode::CREATED, Json(job)).into_response(),
        Err(e @ HfAddError::Off) => error(StatusCode::CONFLICT, e.to_string()),
        Err(e @ HfAddError::Held) => error(StatusCode::CONFLICT, e.to_string()),
        Err(e @ HfAddError::Empty) => error(StatusCode::UNPROCESSABLE_ENTITY, e.to_string()),
        Err(e @ HfAddError::Hf(HfError::NotFound)) => error(StatusCode::NOT_FOUND, e.to_string()),
        Err(e @ HfAddError::Hf(HfError::Gated)) => error(StatusCode::FORBIDDEN, e.to_string()),
        Err(e @ HfAddError::Hf(_)) => error(StatusCode::BAD_GATEWAY, e.to_string()),
        Err(HfAddError::Job(crate::jobs::JobError::Busy)) => {
            error(StatusCode::CONFLICT, "a job for it is already in progress")
        }
        Err(e) => internal("cannot add the repository", e),
    }
}

fn internal(what: &str, e: impl std::fmt::Display) -> Response {
    tracing::error!("{what}: {e}");
    error(StatusCode::INTERNAL_SERVER_ERROR, what)
}

#[derive(Debug, Serialize)]
pub struct Snapshot {
    pub id: i64,
    pub repo_type: String,
    pub repo_id: String,
    pub revision: Option<String>,
    pub license: Option<String>,
    pub first_seen_at: String,
    pub file_count: i64,
    pub total_size: i64,
    /// Files with a copy verified here.
    pub files_held: i64,
    pub pinned: bool,
    pub manual: bool,
    pub follow: Option<Follow>,
    pub listings: Vec<query::CatalogRow>,
    pub held: Vec<Held>,
    pub other_revisions: Vec<Revision>,
}

#[derive(Debug, Serialize)]
pub struct Held {
    pub torrent_id: i64,
    pub provider: Option<String>,
    pub subset: Option<String>,
    pub volume: String,
    pub engine_state: Option<String>,
}

#[derive(Debug, Serialize)]
pub struct Revision {
    pub id: i64,
    pub revision: Option<String>,
    pub first_seen_at: String,
    pub held: bool,
}

async fn snapshot(State(state): State<AppState>, Path(id): Path<i64>) -> Response {
    match load_snapshot(&state, id).await {
        Ok(Some(s)) => {
            crate::stats::record_view(&state.pool, id).await;
            Json(s).into_response()
        }
        Ok(None) => error(StatusCode::NOT_FOUND, "no such snapshot"),
        Err(e) => internal("cannot read the snapshot", e),
    }
}

pub async fn load_snapshot(state: &AppState, id: i64) -> Result<Option<Snapshot>, sqlx::Error> {
    let Some(row) = sqlx::query(
        "SELECT s.repo_type, s.repo_id, s.revision, s.license, s.first_seen_at,
                (SELECT count(*) FROM snapshot_file f WHERE f.snapshot_id = s.id),
                (SELECT coalesce(sum(f.size), 0) FROM snapshot_file f WHERE f.snapshot_id = s.id),
                (SELECT count(*) FROM snapshot_file f WHERE f.snapshot_id = s.id
                 AND EXISTS (SELECT 1 FROM replica r WHERE r.blob_id = f.blob_id
                             AND r.state = 'verified')),
                EXISTS (SELECT 1 FROM intent i WHERE i.snapshot_id = s.id AND i.kind = 'pin'),
                EXISTS (SELECT 1 FROM intent i WHERE i.snapshot_id = s.id AND i.kind = 'manual'),
                fw.auto_fetch, fw.file_filter
         FROM snapshot s
         LEFT JOIN follow fw ON fw.repo_type = s.repo_type AND fw.repo_id = s.repo_id
         WHERE s.id = ?1",
    )
    .bind(id)
    .fetch_optional(&state.pool)
    .await?
    else {
        return Ok(None);
    };
    let repo_type: String = row.get(0);
    let repo_id: String = row.get(1);
    let auto_fetch: Option<bool> = row.get(10);

    let listings = sqlx::query(
        "SELECT p.name, l.external_id FROM listing l JOIN provider p ON p.id = l.provider_id
         WHERE l.snapshot_id = ?1 ORDER BY p.name, l.subset, l.id",
    )
    .bind(id)
    .fetch_all(&state.pool)
    .await?;
    let mut rows = Vec::new();
    for l in listings {
        let provider: String = l.get(0);
        let external_id: String = l.get(1);
        let q = CatalogQuery {
            repo: Some(repo_id.clone()),
            provider: Some(provider.clone()),
            include_stale: true,
            limit: Some(query::MAX_LIMIT),
            ..Default::default()
        };
        rows.extend(
            query::list(&state.pool, &q)
                .await?
                .items
                .into_iter()
                .filter(|r| r.external_id == external_id),
        );
    }

    let held = sqlx::query(
        "SELECT pl.torrent_id, pr.name, l.subset, v.name, pl.engine_state
         FROM placement pl
         JOIN torrent t ON t.id = pl.torrent_id
         JOIN listing l ON l.id = t.listing_id
         JOIN volume v ON v.id = pl.volume_id
         LEFT JOIN provider pr ON pr.id = l.provider_id
         WHERE l.snapshot_id = ?1 ORDER BY l.subset, pl.torrent_id",
    )
    .bind(id)
    .fetch_all(&state.pool)
    .await?
    .iter()
    .map(|r| Held {
        torrent_id: r.get(0),
        provider: r.get(1),
        subset: r.get(2),
        volume: r.get(3),
        engine_state: r.get(4),
    })
    .collect();

    let other_revisions = sqlx::query(
        "SELECT s.id, s.revision, s.first_seen_at,
                EXISTS (SELECT 1 FROM listing l JOIN torrent t ON t.listing_id = l.id
                        JOIN placement pl ON pl.torrent_id = t.id WHERE l.snapshot_id = s.id)
         FROM snapshot s WHERE s.repo_type = ?1 AND s.repo_id = ?2 AND s.id != ?3
         ORDER BY s.first_seen_at DESC, s.id DESC LIMIT 50",
    )
    .bind(&repo_type)
    .bind(&repo_id)
    .bind(id)
    .fetch_all(&state.pool)
    .await?
    .iter()
    .map(|r| Revision {
        id: r.get(0),
        revision: r.get(1),
        first_seen_at: r.get(2),
        held: r.get(3),
    })
    .collect();

    Ok(Some(Snapshot {
        id,
        follow: auto_fetch.map(|auto_fetch| Follow {
            repo_type: repo_type.clone(),
            repo_id: repo_id.clone(),
            auto_fetch,
            file_filter: filter_from(row.get(11)),
            created_at: None,
        }),
        repo_type,
        repo_id,
        revision: row.get(2),
        license: row.get(3),
        first_seen_at: row.get(4),
        file_count: row.get(5),
        total_size: row.get(6),
        files_held: row.get(7),
        pinned: row.get(8),
        manual: row.get(9),
        listings: rows,
        held,
        other_revisions,
    }))
}

#[derive(Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct TreeQuery {
    /// A folder, such as `"onnx"` or `"a/b"`. Empty for the top level.
    path: String,
    limit: Option<usize>,
    offset: Option<usize>,
}

#[derive(Debug, Serialize, PartialEq)]
pub struct TreeEntry {
    pub name: String,
    /// The full path from the snapshot's top level.
    pub path: String,
    pub dir: bool,
    pub size: i64,
    /// For a folder, the files under it at any depth; 1 for a file.
    pub files: i64,
    /// Of those, the files with a copy verified here.
    pub files_held: i64,
    pub sha256: Option<String>,
}

#[derive(Debug, Serialize)]
pub struct TreePage {
    pub path: String,
    pub total: usize,
    pub offset: usize,
    pub entries: Vec<TreeEntry>,
}

/// Groups files under `prefix` into the folder's direct entries: folders
/// first, then files, each sorted by name.
pub fn group(prefix: &str, files: impl IntoIterator<Item = FileRow>) -> Vec<TreeEntry> {
    let mut dirs: BTreeMap<String, TreeEntry> = BTreeMap::new();
    let mut leaves = Vec::new();
    for f in files {
        let Some(rest) = f.path.strip_prefix(prefix) else {
            continue;
        };
        match rest.split_once('/') {
            Some((dir, _)) => {
                let e = dirs.entry(dir.to_owned()).or_insert_with(|| TreeEntry {
                    name: dir.to_owned(),
                    path: format!("{prefix}{dir}"),
                    dir: true,
                    size: 0,
                    files: 0,
                    files_held: 0,
                    sha256: None,
                });
                e.size += f.size;
                e.files += 1;
                e.files_held += i64::from(f.held);
            }
            None => leaves.push(TreeEntry {
                name: rest.to_owned(),
                path: f.path.clone(),
                dir: false,
                size: f.size,
                files: 1,
                files_held: i64::from(f.held),
                sha256: f.sha256,
            }),
        }
    }
    leaves.sort_by(|a, b| a.name.cmp(&b.name));
    dirs.into_values().chain(leaves).collect()
}

pub struct FileRow {
    pub path: String,
    pub size: i64,
    pub sha256: Option<String>,
    pub held: bool,
}

async fn tree(
    State(state): State<AppState>,
    Path(id): Path<i64>,
    Query(q): Query<TreeQuery>,
) -> Response {
    let folder = q.path.trim_matches('/');
    if folder.split('/').any(|part| part == "..") {
        return error(StatusCode::BAD_REQUEST, "not a folder path");
    }
    let prefix = if folder.is_empty() {
        String::new()
    } else {
        format!("{folder}/")
    };
    // Every path under `prefix` sorts between "prefix" and "prefix" with
    // its final '/' raised to '0', so the index on (snapshot_id, path) is used.
    let end = if prefix.is_empty() {
        None
    } else {
        Some(format!("{folder}0"))
    };
    let exists: Option<i64> = match sqlx::query_scalar("SELECT 1 FROM snapshot WHERE id = ?1")
        .bind(id)
        .fetch_optional(&state.pool)
        .await
    {
        Ok(v) => v,
        Err(e) => return internal("cannot read the file tree", e),
    };
    if exists.is_none() {
        return error(StatusCode::NOT_FOUND, "no such snapshot");
    }
    let rows = sqlx::query(
        "SELECT f.path, f.size, b.sha256,
                EXISTS (SELECT 1 FROM replica r WHERE r.blob_id = f.blob_id AND r.state = 'verified')
         FROM snapshot_file f LEFT JOIN blob b ON b.id = f.blob_id
         WHERE f.snapshot_id = ?1 AND f.path >= ?2 AND (?3 IS NULL OR f.path < ?3)",
    )
    .bind(id)
    .bind(&prefix)
    .bind(&end)
    .fetch_all(&state.pool)
    .await;
    let rows = match rows {
        Ok(r) => r,
        Err(e) => return internal("cannot read the file tree", e),
    };
    let entries = group(
        &prefix,
        rows.iter().map(|r| FileRow {
            path: r.get(0),
            size: r.get(1),
            sha256: r.get(2),
            held: r.get(3),
        }),
    );
    if entries.is_empty() && !prefix.is_empty() {
        return error(StatusCode::NOT_FOUND, "no such folder");
    }
    let limit = q.limit.unwrap_or(DEFAULT_TREE_PAGE).clamp(1, MAX_TREE_PAGE);
    let offset = q.offset.unwrap_or(0);
    let total = entries.len();
    Json(TreePage {
        path: folder.to_owned(),
        total,
        offset,
        entries: entries.into_iter().skip(offset).take(limit).collect(),
    })
    .into_response()
}

async fn set_intent(state: &AppState, id: i64, kind: &str, on: bool) -> Response {
    let result = if on {
        sqlx::query(
            "INSERT INTO intent (snapshot_id, kind) SELECT id, ?2 FROM snapshot WHERE id = ?1
             ON CONFLICT (snapshot_id, kind) DO NOTHING",
        )
        .bind(id)
        .bind(kind)
        .execute(&state.pool)
        .await
    } else {
        sqlx::query("DELETE FROM intent WHERE snapshot_id = ?1 AND kind = ?2")
            .bind(id)
            .bind(kind)
            .execute(&state.pool)
            .await
    };
    if let Err(e) = result {
        return internal("cannot change the snapshot", e);
    }
    let action = format!("intent.{kind}.{}", if on { "set" } else { "clear" });
    if let Err(e) = audit_as(
        &state.pool,
        "admin",
        &action,
        &format!("snapshot/{id}"),
        serde_json::Value::Null,
    )
    .await
    {
        return internal("cannot write the audit log", e);
    }
    match load_snapshot(state, id).await {
        Ok(Some(s)) => Json(s).into_response(),
        Ok(None) => error(StatusCode::NOT_FOUND, "no such snapshot"),
        Err(e) => internal("cannot read the snapshot", e),
    }
}

async fn pin(State(state): State<AppState>, Path(id): Path<i64>) -> Response {
    set_intent(&state, id, "pin", true).await
}

async fn unpin(State(state): State<AppState>, Path(id): Path<i64>) -> Response {
    set_intent(&state, id, "pin", false).await
}

async fn unmark_manual(State(state): State<AppState>, Path(id): Path<i64>) -> Response {
    set_intent(&state, id, "manual", false).await
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Follow {
    pub repo_type: String,
    pub repo_id: String,
    #[serde(default)]
    pub auto_fetch: bool,
    /// File patterns automatic downloads fetch; empty for every file.
    #[serde(default)]
    pub file_filter: Vec<String>,
    #[serde(default, skip_deserializing)]
    pub created_at: Option<String>,
}

fn filter_from(text: Option<String>) -> Vec<String> {
    crate::jobs::selection::Selection::from_json(text.as_deref())
        .patterns()
        .to_vec()
}

async fn follows(State(state): State<AppState>) -> Response {
    let rows = sqlx::query(
        "SELECT repo_type, repo_id, auto_fetch, created_at, file_filter FROM follow
         ORDER BY repo_id, repo_type",
    )
    .fetch_all(&state.pool)
    .await;
    match rows {
        Ok(rows) => Json(
            rows.iter()
                .map(|r| Follow {
                    repo_type: r.get(0),
                    repo_id: r.get(1),
                    auto_fetch: r.get(2),
                    file_filter: filter_from(r.get(4)),
                    created_at: r.get(3),
                })
                .collect::<Vec<_>>(),
        )
        .into_response(),
        Err(e) => internal("cannot read follows", e),
    }
}

fn check_repo(repo_type: &str, repo_id: &str) -> Result<(), Response> {
    if RepoType::parse(repo_type).is_none() {
        return Err(error(
            StatusCode::BAD_REQUEST,
            "repo_type must be model or dataset",
        ));
    }
    if !valid_repo_id(repo_id) {
        return Err(error(
            StatusCode::BAD_REQUEST,
            "repo_id must look like org/name",
        ));
    }
    Ok(())
}

async fn follow(State(state): State<AppState>, Json(f): Json<Follow>) -> Response {
    if let Err(r) = check_repo(&f.repo_type, &f.repo_id) {
        return r;
    }
    let filter = match crate::jobs::selection::Selection::new(f.file_filter.clone()) {
        Ok(s) => s,
        Err(e) => return error(StatusCode::BAD_REQUEST, &e),
    };
    let filter_json =
        (!filter.is_all()).then(|| serde_json::to_string(&filter).unwrap_or_else(|_| "[]".into()));
    let result = sqlx::query(
        "INSERT INTO follow (repo_type, repo_id, auto_fetch, file_filter) VALUES (?1, ?2, ?3, ?4)
         ON CONFLICT (repo_type, repo_id) DO UPDATE SET
             auto_fetch = excluded.auto_fetch, file_filter = excluded.file_filter",
    )
    .bind(&f.repo_type)
    .bind(&f.repo_id)
    .bind(f.auto_fetch)
    .bind(filter_json)
    .execute(&state.pool)
    .await;
    if let Err(e) = result {
        return internal("cannot save the follow", e);
    }
    if let Err(e) = audit_as(
        &state.pool,
        "admin",
        "follow.set",
        &format!("{}/{}", f.repo_type, f.repo_id),
        serde_json::json!({ "auto_fetch": f.auto_fetch, "file_filter": filter }),
    )
    .await
    {
        return internal("cannot write the audit log", e);
    }
    StatusCode::NO_CONTENT.into_response()
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RepoKey {
    repo_type: String,
    repo_id: String,
}

async fn unfollow(State(state): State<AppState>, Query(k): Query<RepoKey>) -> Response {
    if let Err(r) = check_repo(&k.repo_type, &k.repo_id) {
        return r;
    }
    let result = sqlx::query("DELETE FROM follow WHERE repo_type = ?1 AND repo_id = ?2")
        .bind(&k.repo_type)
        .bind(&k.repo_id)
        .execute(&state.pool)
        .await;
    match result {
        Ok(r) if r.rows_affected() == 0 => error(StatusCode::NOT_FOUND, "not followed"),
        Ok(_) => {
            if let Err(e) = audit_as(
                &state.pool,
                "admin",
                "follow.clear",
                &format!("{}/{}", k.repo_type, k.repo_id),
                serde_json::Value::Null,
            )
            .await
            {
                return internal("cannot write the audit log", e);
            }
            StatusCode::NO_CONTENT.into_response()
        }
        Err(e) => internal("cannot remove the follow", e),
    }
}

/// What the manual add box was given.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Lookup {
    Repository {
        repo_type: Option<String>,
        repo_id: String,
        revision: Option<String>,
    },
    /// A magnet link or a bare info hash.
    Torrent { infohashes: Vec<String> },
    /// 64 hex digits: a SHA-256 of a file, or a v2 info hash.
    Hash { hash: String },
}

/// Reads a repository name or Hugging Face URL, magnet link, info hash or
/// SHA-256.
pub fn parse_lookup(input: &str) -> Option<Lookup> {
    let q = input.trim();
    if let Some(rest) = q.strip_prefix("magnet:?") {
        let mut hashes = Vec::new();
        for pair in rest.split('&') {
            let Some(xt) = pair.strip_prefix("xt=") else {
                continue;
            };
            let xt = xt.replace("%3A", ":").replace("%3a", ":");
            if let Some(h) = xt.strip_prefix("urn:btih:") {
                if is_hex(&h.to_ascii_lowercase(), 40) {
                    hashes.push(h.to_ascii_lowercase());
                } else if let Some(h) = base32_hex(h) {
                    hashes.push(h);
                }
            } else if let Some(h) = xt.strip_prefix("urn:btmh:1220")
                && is_hex(&h.to_ascii_lowercase(), 64)
            {
                hashes.push(h.to_ascii_lowercase());
            }
        }
        return (!hashes.is_empty()).then_some(Lookup::Torrent { infohashes: hashes });
    }
    let lower = q.to_ascii_lowercase();
    if is_hex(&lower, 40) {
        return Some(Lookup::Torrent {
            infohashes: vec![q.to_ascii_lowercase()],
        });
    }
    if is_hex(&lower, 64) {
        return Some(Lookup::Hash {
            hash: q.to_ascii_lowercase(),
        });
    }
    // Hugging Face URLs: huggingface.co/[datasets/]org/name[/tree/rev/...]
    let mut repo_type = None;
    let mut path = q;
    for host in [
        "https://huggingface.co/",
        "http://huggingface.co/",
        "huggingface.co/",
    ] {
        if let Some(rest) = q.strip_prefix(host) {
            path = rest;
            repo_type = Some("model".to_owned());
        }
    }
    if let Some(rest) = path.strip_prefix("datasets/") {
        path = rest;
        repo_type = Some("dataset".to_owned());
    }
    let (path, mut revision) = match path.split_once('@') {
        Some((p, r)) => (p, Some(r.to_owned())),
        None => (path, None),
    };
    let parts: Vec<&str> = path.trim_end_matches('/').split('/').collect();
    if parts.len() < 2 {
        return None;
    }
    if parts.len() >= 4 && (parts[2] == "tree" || parts[2] == "blob" || parts[2] == "resolve") {
        revision = Some(parts[3].to_owned());
    } else if parts.len() != 2 {
        return None;
    }
    let repo_id = format!("{}/{}", parts[0], parts[1]);
    if !valid_repo_id(&repo_id) {
        return None;
    }
    // Only commit hashes pin a revision; a branch name such as "main" does not.
    let revision = revision.filter(|r| r.len() >= 7 && r.chars().all(|c| c.is_ascii_hexdigit()));
    Some(Lookup::Repository {
        repo_type,
        repo_id,
        revision: revision.map(|r| r.to_ascii_lowercase()),
    })
}

/// Decodes a 32-character base32 v1 info hash to hex.
fn base32_hex(s: &str) -> Option<String> {
    if s.len() != 32 {
        return None;
    }
    let mut bits: u64 = 0;
    let mut n = 0;
    let mut out = Vec::with_capacity(20);
    for c in s.bytes() {
        let v = match c.to_ascii_uppercase() {
            b'A'..=b'Z' => c.to_ascii_uppercase() - b'A',
            b'2'..=b'7' => c - b'2' + 26,
            _ => return None,
        };
        bits = (bits << 5) | u64::from(v);
        n += 5;
        if n >= 8 {
            n -= 8;
            out.push((bits >> n) as u8);
            bits &= (1 << n) - 1;
        }
    }
    Some(out.iter().map(|b| format!("{b:02x}")).collect())
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct FindQuery {
    q: String,
}

#[derive(Debug, Serialize)]
pub struct Found {
    pub lookup: Lookup,
    pub items: Vec<query::CatalogRow>,
    /// Set when nothing matched, saying why.
    pub note: Option<String>,
}

async fn find(State(state): State<AppState>, Query(f): Query<FindQuery>) -> Response {
    let Some(lookup) = parse_lookup(&f.q) else {
        return error(
            StatusCode::BAD_REQUEST,
            "enter a repository (org/name or a Hugging Face URL), a magnet link, an info hash or a SHA-256",
        );
    };
    let base = CatalogQuery {
        include_stale: true,
        limit: Some(query::MAX_LIMIT),
        ..Default::default()
    };
    let queries: Vec<CatalogQuery> = match &lookup {
        Lookup::Repository {
            repo_type,
            repo_id,
            revision,
        } => vec![CatalogQuery {
            repo_type: repo_type.as_deref().and_then(RepoType::parse),
            repo: Some(repo_id.clone()),
            revision: revision.clone(),
            ..base
        }],
        Lookup::Torrent { infohashes } => infohashes
            .iter()
            .map(|h| CatalogQuery {
                infohash: Some(h.clone()),
                ..base.clone()
            })
            .collect(),
        Lookup::Hash { hash } => vec![
            CatalogQuery {
                infohash: Some(hash.clone()),
                ..base.clone()
            },
            CatalogQuery {
                sha256: Some(hash.clone()),
                ..base
            },
        ],
    };
    let mut items: Vec<query::CatalogRow> = Vec::new();
    for q in &queries {
        match query::list(&state.pool, q).await {
            Ok(page) => {
                for row in page.items {
                    if !items
                        .iter()
                        .any(|r| r.provider == row.provider && r.external_id == row.external_id)
                    {
                        items.push(row);
                    }
                }
            }
            Err(e) => return internal("cannot search the catalog", e),
        }
    }
    let note = items.is_empty().then(|| {
        match &lookup {
            Lookup::Repository { .. } => {
                "No provider lists this repository. Nunatak can download it from Hugging Face and seed it as a torrent of its own."
            }
            Lookup::Torrent { .. } => "No catalog listing has this torrent.",
            Lookup::Hash { .. } => "No catalog listing has a torrent or a file with this hash.",
        }
        .to_owned()
    });
    Json(Found {
        lookup,
        items,
        note,
    })
    .into_response()
}

#[derive(Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct AuditQuery {
    limit: Option<u32>,
    before: Option<i64>,
}

#[derive(Debug, Serialize)]
pub struct AuditEntry {
    pub id: i64,
    pub at: String,
    pub actor: String,
    pub action: String,
    pub target: Option<String>,
    pub detail: serde_json::Value,
}

async fn audit_log(State(state): State<AppState>, Query(q): Query<AuditQuery>) -> Response {
    let limit = q.limit.unwrap_or(100).clamp(1, 500);
    let rows = sqlx::query(
        "SELECT id, at, actor, action, target, detail_json FROM audit_log
         WHERE ?1 IS NULL OR id < ?1 ORDER BY id DESC LIMIT ?2",
    )
    .bind(q.before)
    .bind(limit)
    .fetch_all(&state.pool)
    .await;
    match rows {
        Ok(rows) => Json(
            rows.iter()
                .map(|r| AuditEntry {
                    id: r.get(0),
                    at: r.get(1),
                    actor: r.get(2),
                    action: r.get(3),
                    target: r.get(4),
                    detail: r
                        .get::<Option<String>, _>(5)
                        .and_then(|t| serde_json::from_str(&t).ok())
                        .unwrap_or(serde_json::Value::Null),
                })
                .collect::<Vec<_>>(),
        )
        .into_response(),
        Err(e) => internal("cannot read the audit log", e),
    }
}

#[derive(Debug, Serialize)]
struct PlannerSettings {
    settings: planner::Settings,
    /// The config file's settings, which a reset goes back to.
    file: planner::Settings,
    /// Whether the settings in use were saved from the web UI.
    saved: bool,
}

fn planner_view(state: &AppState) -> Json<PlannerSettings> {
    Json(PlannerSettings {
        settings: state.planner.settings(),
        file: state.planner.file_settings().clone(),
        saved: state.planner.is_saved(),
    })
}

async fn planner_settings(State(state): State<AppState>) -> Json<PlannerSettings> {
    planner_view(&state)
}

async fn save_planner_settings(
    State(state): State<AppState>,
    Json(settings): Json<planner::Settings>,
) -> Response {
    match planner::save(&state, settings).await {
        Ok(()) => planner_view(&state).into_response(),
        Err(planner::SettingsError::Invalid(m)) => error(StatusCode::BAD_REQUEST, m),
        Err(e) => internal("cannot save settings", e),
    }
}

async fn reset_planner_settings(State(state): State<AppState>) -> Response {
    match planner::reset(&state).await {
        Ok(()) => planner_view(&state).into_response(),
        Err(e) => internal("cannot reset settings", e),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_what_people_paste() {
        assert_eq!(
            parse_lookup("https://huggingface.co/datasets/HuggingFaceFW/fineweb-edu/tree/a3f9c1e0"),
            Some(Lookup::Repository {
                repo_type: Some("dataset".into()),
                repo_id: "HuggingFaceFW/fineweb-edu".into(),
                revision: Some("a3f9c1e0".into()),
            })
        );
        assert_eq!(
            parse_lookup(" Qwen/Qwen2.5-7B "),
            Some(Lookup::Repository {
                repo_type: None,
                repo_id: "Qwen/Qwen2.5-7B".into(),
                revision: None,
            })
        );
        // A branch name does not pin a revision.
        assert_eq!(
            parse_lookup("https://huggingface.co/org/m/tree/main"),
            Some(Lookup::Repository {
                repo_type: Some("model".into()),
                repo_id: "org/m".into(),
                revision: None,
            })
        );
        let v1 = "a".repeat(40);
        let v2 = "b".repeat(64);
        assert_eq!(
            parse_lookup(&format!(
                "magnet:?xt=urn:btih:{v1}&xt=urn%3Abtmh%3A1220{v2}&dn=x"
            )),
            Some(Lookup::Torrent {
                infohashes: vec![v1.clone(), v2.clone()]
            })
        );
        assert_eq!(
            parse_lookup(&v2.to_uppercase()),
            Some(Lookup::Hash { hash: v2 })
        );
        assert_eq!(parse_lookup("not a thing"), None);
        assert_eq!(parse_lookup("a/b/c"), None);
    }

    #[test]
    fn base32_info_hashes_decode() {
        // 20 zero bytes, then 20 0xff bytes.
        assert_eq!(base32_hex(&"A".repeat(32)), Some("0".repeat(40)));
        assert_eq!(base32_hex(&"7".repeat(32)), Some("f".repeat(40)));
        assert_eq!(base32_hex("short"), None);
    }

    #[test]
    fn folders_come_first_with_totals() {
        let f = |path: &str, size, held| FileRow {
            path: path.into(),
            size,
            sha256: None,
            held,
        };
        let entries = group(
            "",
            [
                f("README.md", 5, true),
                f("onnx/model.onnx", 100, false),
                f("onnx/sub/x.bin", 10, true),
                f("config.json", 2, true),
            ],
        );
        let names: Vec<_> = entries.iter().map(|e| e.name.as_str()).collect();
        assert_eq!(names, ["onnx", "README.md", "config.json"]);
        assert_eq!(
            (entries[0].size, entries[0].files, entries[0].files_held),
            (110, 2, 1)
        );
        let inner = group(
            "onnx/",
            [
                f("onnx/model.onnx", 100, false),
                f("onnx/sub/x.bin", 10, true),
            ],
        );
        assert_eq!(inner[0].path, "onnx/sub");
        assert_eq!(inner[1].path, "onnx/model.onnx");
    }
}
