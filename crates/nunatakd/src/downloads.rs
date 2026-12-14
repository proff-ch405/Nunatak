//! Client downloads with expiring tokens. See docs/architecture.md, §8.
//!
//! The admin creates a token for one held torrent, optionally limited to a
//! folder inside it. The token is a capability URL: whoever has it can
//! fetch those files until it expires or is revoked, with no login. Only a
//! SHA-256 of the token is stored.
//!
//! - `GET /dl/{token}/manifest.txt` lists one absolute URL per file, for
//!   `aria2c -i` or `wget -i`.
//! - `GET /dl/{token}/files/{path}` serves one file. Range, ETag and
//!   Last-Modified come from tower-http, so browsers and `curl -C -` resume.
//! - `GET /dl/{token}/archive.zip` streams every file in scope as one
//!   uncompressed ZIP, when they come to less than 4 GB.
//!
//! All of them share one bandwidth cap, `[downloads] max_rate`.
//!
//! Requested paths are only looked up in the database, never joined onto a
//! directory, so a path cannot escape the torrent's folder.

use axum::extract::{Path, Request, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get};
use axum::{Json, Router};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use sqlx::Row;
use tower::ServiceExt;
use tower_http::services::ServeFile;

use crate::AppState;
use crate::auth::error;

/// The `[downloads]` section of the config file.
///
/// ```toml
/// [downloads]
/// max_rate = 0          # per second for all client downloads together, such as "30 MB"; 0 for none
/// ```
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Settings {
    #[serde(deserialize_with = "crate::storage::size::deserialize")]
    pub max_rate: u64,
}

/// Default and longest lifetime of a token.
pub const DEFAULT_HOURS: u64 = 7 * 24;
pub const MAX_HOURS: u64 = 365 * 24;

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn token_hash(token: &str) -> String {
    hex(&Sha256::digest(token.as_bytes()))
}

/// What a token gives access to.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Scope {
    pub torrent_id: i64,
    /// A folder inside the snapshot, such as `"onnx"`. Empty for all files.
    #[serde(default)]
    pub prefix: String,
}

impl Scope {
    fn covers(&self, path: &str) -> bool {
        self.prefix.is_empty()
            || path
                .strip_prefix(&self.prefix)
                .is_some_and(|rest| rest.starts_with('/'))
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CreateRequest {
    pub torrent_id: i64,
    #[serde(default)]
    pub prefix: Option<String>,
    #[serde(default)]
    pub expires_hours: Option<u64>,
}

/// A new token. The token itself is shown once and never again.
#[derive(Debug, Serialize)]
pub struct Created {
    pub id: i64,
    pub token: String,
    /// Relative to the server, e.g. `/dl/<token>/manifest.txt`.
    pub manifest: String,
    /// The whole selection as one ZIP, when it is small enough.
    pub zip: Option<String>,
    pub files: u64,
    pub bytes: u64,
    pub expires_at: String,
}

#[derive(Debug, Serialize)]
pub struct TokenInfo {
    pub id: i64,
    pub torrent_id: i64,
    pub prefix: String,
    pub label: Option<String>,
    pub created_at: String,
    pub expires_at: String,
    pub revoked_at: Option<String>,
    pub active: bool,
}

/// A file a token can fetch.
#[derive(Debug, Clone, Serialize)]
pub struct ServedFile {
    pub path: String,
    pub size: u64,
    pub sha256: Option<String>,
    #[serde(skip)]
    disk_path: Option<std::path::PathBuf>,
}

/// The files of a held torrent that `scope` covers, in torrent order. Only
/// a seeding torrent has its files complete on disk.
pub async fn files(state: &AppState, scope: &Scope) -> Result<Vec<ServedFile>, sqlx::Error> {
    let rows = sqlx::query(
        "SELECT f.path, f.size, b.sha256, p.save_path, f.disk_path
         FROM torrent_file f
         JOIN placement p ON p.torrent_id = f.torrent_id AND p.engine_state = 'seeding'
         LEFT JOIN blob b ON b.id = f.blob_id
         WHERE f.torrent_id = ?1 AND f.wanted = 1
         ORDER BY f.file_index",
    )
    .bind(scope.torrent_id)
    .fetch_all(&state.pool)
    .await?;
    Ok(rows
        .into_iter()
        .map(|r| {
            let save_path: String = r.get(3);
            let disk: Option<String> = r.get(4);
            ServedFile {
                path: r.get(0),
                size: u64::try_from(r.get::<i64, _>(1)).unwrap_or(0),
                sha256: r.get(2),
                disk_path: disk.map(|d| std::path::Path::new(&save_path).join(d)),
            }
        })
        .filter(|f| {
            scope.covers(&f.path) && f.disk_path.is_some() && crate::catalog::safe_path(&f.path)
        })
        .collect())
}

fn clean_prefix(prefix: Option<String>) -> Result<String, &'static str> {
    let p = prefix.unwrap_or_default();
    let p = p.trim_matches('/');
    if p.split('/').any(|s| s == ".." || s == ".") || p.contains('\\') || p.contains('\0') {
        return Err("the folder must be a plain path inside the model");
    }
    Ok(p.to_owned())
}

async fn create(State(state): State<AppState>, Json(req): Json<CreateRequest>) -> Response {
    let hours = req.expires_hours.unwrap_or(DEFAULT_HOURS);
    if hours == 0 || hours > MAX_HOURS {
        return error(
            StatusCode::BAD_REQUEST,
            format!("expires_hours must be between 1 and {MAX_HOURS}"),
        );
    }
    let prefix = match clean_prefix(req.prefix) {
        Ok(p) => p,
        Err(e) => return error(StatusCode::BAD_REQUEST, e),
    };
    let scope = Scope {
        torrent_id: req.torrent_id,
        prefix,
    };
    let served = match files(&state, &scope).await {
        Ok(f) => f,
        Err(e) => {
            tracing::error!("cannot read files: {e}");
            return error(StatusCode::INTERNAL_SERVER_ERROR, "cannot read files");
        }
    };
    if served.is_empty() {
        return error(
            StatusCode::NOT_FOUND,
            "no complete files match: the torrent is not seeding, or the folder is empty",
        );
    }
    let mut raw = [0u8; 32];
    getrandom::fill(&mut raw).expect("the operating system provides random bytes");
    let token = hex(&raw);
    let row = sqlx::query(
        "INSERT INTO download_token (token_hash, scope_json, expires_at)
         VALUES (?1, ?2, strftime('%Y-%m-%dT%H:%M:%fZ', 'now', ?3))
         RETURNING id, expires_at",
    )
    .bind(token_hash(&token))
    .bind(serde_json::to_string(&scope).unwrap_or_default())
    .bind(format!("+{hours} hours"))
    .fetch_one(&state.pool)
    .await;
    let row = match row {
        Ok(r) => r,
        Err(e) => {
            tracing::error!("cannot store token: {e}");
            return error(StatusCode::INTERNAL_SERVER_ERROR, "cannot create the token");
        }
    };
    let id: i64 = row.get(0);
    let _ = crate::jobs::audit(
        &state.pool,
        "download_token.create",
        &format!("torrent:{}", scope.torrent_id),
        serde_json::json!({"token_id": id, "prefix": scope.prefix, "hours": hours}),
    )
    .await;
    (
        StatusCode::CREATED,
        Json(Created {
            id,
            manifest: format!("/dl/{token}/manifest.txt"),
            zip: crate::zipstream::length(&entries(&served))
                .map(|_| format!("/dl/{token}/archive.zip")),
            token,
            files: served.len() as u64,
            bytes: served.iter().map(|f| f.size).sum(),
            expires_at: row.get(1),
        }),
    )
        .into_response()
}

async fn list(State(state): State<AppState>) -> Response {
    let rows = sqlx::query(
        "SELECT d.id, d.scope_json, d.created_at, d.expires_at, d.revoked_at,
                d.revoked_at IS NULL AND d.expires_at > strftime('%Y-%m-%dT%H:%M:%fZ', 'now')
         FROM download_token d ORDER BY d.id DESC LIMIT 500",
    )
    .fetch_all(&state.pool)
    .await;
    let rows = match rows {
        Ok(r) => r,
        Err(e) => {
            tracing::error!("cannot read tokens: {e}");
            return error(StatusCode::INTERNAL_SERVER_ERROR, "cannot read tokens");
        }
    };
    let mut out = Vec::with_capacity(rows.len());
    for r in rows {
        let Ok(scope) = serde_json::from_str::<Scope>(r.get(1)) else {
            continue;
        };
        let label: Option<String> = sqlx::query_scalar(
            "SELECT coalesce(s.repo_id || '@' || s.revision, s.repo_id, t.name)
             FROM torrent t
             LEFT JOIN listing l ON l.id = t.listing_id
             LEFT JOIN snapshot s ON s.id = l.snapshot_id
             WHERE t.id = ?1",
        )
        .bind(scope.torrent_id)
        .fetch_optional(&state.pool)
        .await
        .ok()
        .flatten()
        .flatten();
        out.push(TokenInfo {
            id: r.get(0),
            torrent_id: scope.torrent_id,
            prefix: scope.prefix,
            label,
            created_at: r.get(2),
            expires_at: r.get(3),
            revoked_at: r.get(4),
            active: r.get::<i64, _>(5) == 1,
        });
    }
    Json(out).into_response()
}

async fn revoke(State(state): State<AppState>, Path(id): Path<i64>) -> Response {
    let done = sqlx::query(
        "UPDATE download_token SET revoked_at = strftime('%Y-%m-%dT%H:%M:%fZ', 'now')
         WHERE id = ?1 AND revoked_at IS NULL",
    )
    .bind(id)
    .execute(&state.pool)
    .await;
    match done {
        Ok(r) if r.rows_affected() == 1 => {
            let _ = crate::jobs::audit(
                &state.pool,
                "download_token.revoke",
                &format!("token:{id}"),
                serde_json::json!({}),
            )
            .await;
            StatusCode::NO_CONTENT.into_response()
        }
        Ok(_) => error(StatusCode::NOT_FOUND, "no such active token"),
        Err(e) => {
            tracing::error!("cannot revoke token: {e}");
            error(StatusCode::INTERNAL_SERVER_ERROR, "cannot revoke the token")
        }
    }
}

/// `GET /api/v1/torrents/{id}/files`: what a token for this torrent could
/// serve, for choosing a folder.
pub async fn torrent_files(State(state): State<AppState>, Path(id): Path<i64>) -> Response {
    let scope = Scope {
        torrent_id: id,
        prefix: String::new(),
    };
    match files(&state, &scope).await {
        Ok(list) => Json(list).into_response(),
        Err(e) => {
            tracing::error!("cannot read files: {e}");
            error(StatusCode::INTERNAL_SERVER_ERROR, "cannot read files")
        }
    }
}

/// Admin routes, under `/api/v1/downloads`.
pub fn admin_routes() -> Router<AppState> {
    Router::new()
        .route("/tokens", get(list).post(create))
        .route("/tokens/{id}", delete(revoke))
}

/// Token routes, under `/dl`. No login.
pub fn public_routes() -> Router<AppState> {
    Router::new()
        .route("/{token}/manifest.txt", get(manifest))
        .route("/{token}/archive.zip", get(archive))
        .route("/{token}/files/{*path}", get(file))
}

async fn scope_for(state: &AppState, token: &str) -> Option<Scope> {
    if token.len() != 64 || !token.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    let json: String = sqlx::query_scalar(
        "SELECT scope_json FROM download_token
         WHERE token_hash = ?1 AND revoked_at IS NULL
           AND expires_at > strftime('%Y-%m-%dT%H:%M:%fZ', 'now')",
    )
    .bind(token_hash(&token.to_ascii_lowercase()))
    .fetch_optional(&state.pool)
    .await
    .ok()??;
    serde_json::from_str(&json).ok()
}

fn not_found() -> Response {
    error(
        StatusCode::NOT_FOUND,
        "this link has expired, was revoked, or does not exist",
    )
}

/// Percent-encodes each path segment for a URL.
fn encode_path(path: &str) -> String {
    path.split('/')
        .map(|seg| {
            seg.bytes()
                .map(|b| match b {
                    b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => {
                        (b as char).to_string()
                    }
                    _ => format!("%{b:02X}"),
                })
                .collect::<String>()
        })
        .collect::<Vec<_>>()
        .join("/")
}

/// The scheme and host the client reached us on, for absolute URLs.
fn origin(headers: &HeaderMap) -> String {
    let get = |name: &str| {
        headers
            .get(name)
            .and_then(|v| v.to_str().ok())
            .map(|v| v.split(',').next().unwrap_or("").trim().to_owned())
            .filter(|v| !v.is_empty())
    };
    let host = get("x-forwarded-host")
        .or_else(|| get(header::HOST.as_str()))
        .unwrap_or_else(|| "localhost".into());
    let scheme = match get("x-forwarded-proto").as_deref() {
        Some("https") => "https",
        _ => "http",
    };
    format!("{scheme}://{host}")
}

async fn manifest(
    State(state): State<AppState>,
    Path(token): Path<String>,
    headers: HeaderMap,
) -> Response {
    let Some(scope) = scope_for(&state, &token).await else {
        return not_found();
    };
    let Ok(list) = files(&state, &scope).await else {
        return error(StatusCode::INTERNAL_SERVER_ERROR, "cannot read files");
    };
    let base = origin(&headers);
    // aria2c's input format: a URL, then indented options for it. `out`
    // keeps the folder layout; wget ignores the indented lines.
    let mut body = String::new();
    for f in &list {
        body.push_str(&format!(
            "{base}/dl/{token}/files/{}\n  out={}\n",
            encode_path(&f.path),
            f.path
        ));
        if let Some(sha) = &f.sha256 {
            body.push_str(&format!("  checksum=sha-256={sha}\n"));
        }
    }
    (
        [
            (header::CONTENT_TYPE, "text/plain; charset=utf-8"),
            (header::CACHE_CONTROL, "no-store"),
        ],
        body,
    )
        .into_response()
}

async fn file(
    State(state): State<AppState>,
    Path((token, path)): Path<(String, String)>,
    req: Request,
) -> Response {
    let Some(scope) = scope_for(&state, &token).await else {
        return not_found();
    };
    if !scope.covers(&path) {
        return not_found();
    }
    let found = match files(&state, &scope).await {
        Ok(list) => list.into_iter().find(|f| f.path == path),
        Err(_) => return error(StatusCode::INTERNAL_SERVER_ERROR, "cannot read files"),
    };
    let Some(ServedFile {
        disk_path: Some(disk),
        ..
    }) = found
    else {
        return error(StatusCode::NOT_FOUND, "no such file in this download");
    };
    let name = path.rsplit('/').next().unwrap_or("download").to_owned();
    // A file fetched in pieces counts once, for its first piece.
    let whole = req
        .headers()
        .get(header::RANGE)
        .and_then(|v| v.to_str().ok())
        .is_none_or(|r| r.trim_start_matches("bytes=").starts_with("0-"));
    let mut resp = match ServeFile::new(disk).oneshot(req).await {
        Ok(r) => r.into_response(),
        Err(e) => match e {},
    };
    let disposition = format!(
        "attachment; filename=\"{}\"; filename*=UTF-8''{}",
        name.replace(['"', '\\'], "_")
            .chars()
            .filter(|c| c.is_ascii() && !c.is_ascii_control())
            .collect::<String>(),
        encode_path(&name)
    );
    if let Ok(v) = HeaderValue::from_str(&disposition) {
        resp.headers_mut().insert(header::CONTENT_DISPOSITION, v);
    }
    resp.headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("private"));
    if resp.status().is_success() {
        let sent = resp
            .headers()
            .get(header::CONTENT_LENGTH)
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.parse().ok())
            .unwrap_or(0);
        crate::stats::record_served(&state.pool, scope.torrent_id, sent, whole).await;
    }
    let (parts, body) = resp.into_parts();
    Response::from_parts(parts, state.download_throttle.body(body))
}

fn entries(files: &[ServedFile]) -> Vec<crate::zipstream::Entry> {
    files
        .iter()
        .filter_map(|f| {
            Some(crate::zipstream::Entry {
                name: f.path.clone(),
                disk: f.disk_path.clone()?,
                size: f.size,
            })
        })
        .collect()
}

/// Every file in scope as one ZIP.
async fn archive(State(state): State<AppState>, Path(token): Path<String>) -> Response {
    let Some(scope) = scope_for(&state, &token).await else {
        return not_found();
    };
    let Ok(list) = files(&state, &scope).await else {
        return error(StatusCode::INTERNAL_SERVER_ERROR, "cannot read files");
    };
    let entries = entries(&list);
    let Some(length) = crate::zipstream::length(&entries) else {
        return error(
            StatusCode::PAYLOAD_TOO_LARGE,
            "too large for one ZIP (4 GB at most); use manifest.txt with aria2c or wget",
        );
    };
    let name = scope
        .prefix
        .rsplit('/')
        .next()
        .filter(|n| !n.is_empty())
        .or_else(|| list.first().and_then(|f| f.path.split('/').next()))
        .unwrap_or("download")
        .replace(
            |c: char| !c.is_ascii_alphanumeric() && c != '-' && c != '.',
            "_",
        );
    crate::stats::record_served(&state.pool, scope.torrent_id, length, true).await;
    (
        [
            (header::CONTENT_TYPE, "application/zip".to_owned()),
            (header::CONTENT_LENGTH, length.to_string()),
            (
                header::CONTENT_DISPOSITION,
                format!("attachment; filename=\"{name}.zip\""),
            ),
            (header::CACHE_CONTROL, "private".to_owned()),
        ],
        crate::zipstream::stream(entries, state.download_throttle.clone()),
    )
        .into_response()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scope_covers_only_its_folder() {
        let s = Scope {
            torrent_id: 1,
            prefix: "onnx".into(),
        };
        assert!(s.covers("onnx/model.onnx"));
        assert!(!s.covers("onnx2/model.onnx"));
        assert!(!s.covers("onnx"));
        assert!(!s.covers("config.json"));
        let all = Scope {
            torrent_id: 1,
            prefix: String::new(),
        };
        assert!(all.covers("config.json"));
    }

    #[test]
    fn prefixes_are_plain_paths() {
        assert_eq!(clean_prefix(Some("/onnx/".into())).unwrap(), "onnx");
        assert_eq!(clean_prefix(None).unwrap(), "");
        assert!(clean_prefix(Some("../etc".into())).is_err());
        assert!(clean_prefix(Some("a/./b".into())).is_err());
    }

    #[test]
    fn paths_are_encoded_per_segment() {
        assert_eq!(encode_path("a b/c#d.bin"), "a%20b/c%23d.bin");
    }
}
