use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use http_body_util::BodyExt;
use tower::ServiceExt;

/// A self-cleaning temporary directory holding a minimal `index.html`.
mod tempdir {
    use std::path::{Path, PathBuf};

    pub struct Dir(PathBuf);

    impl Dir {
        pub fn new() -> Self {
            let path = std::env::temp_dir().join(format!(
                "nunatakd-test-{}-{}",
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap()
                    .as_nanos()
            ));
            std::fs::create_dir_all(&path).unwrap();
            std::fs::write(path.join("index.html"), "<!doctype html><title>t</title>").unwrap();
            Self(path)
        }

        pub fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for Dir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }
}

async fn app(web: &std::path::Path, volumes: Vec<nunatakd::storage::VolumeSpec>) -> axum::Router {
    let pool = nunatakd::db::open_in_memory().await.unwrap();
    nunatakd::storage::ledger::sync_volumes(&pool, &volumes)
        .await
        .unwrap();
    let state = nunatakd::AppState::new(pool.clone(), volumes);
    nunatakd::refresh_storage(&state).await.unwrap();
    logged_in(nunatakd::router(web, state), &pool).await
}

/// Logs the router in: every request carries a fresh admin session cookie.
async fn logged_in(app: axum::Router, pool: &sqlx::SqlitePool) -> axum::Router {
    let session = nunatakd::auth::create_session(pool).await.unwrap();
    let cookie: axum::http::HeaderValue =
        format!("{}={}", nunatakd::auth::SESSION_COOKIE, session.token)
            .parse()
            .unwrap();
    app.layer(axum::middleware::map_request(
        move |mut req: axum::http::Request<axum::body::Body>| {
            let cookie = cookie.clone();
            async move {
                req.headers_mut().insert(axum::http::header::COOKIE, cookie);
                req
            }
        },
    ))
}

async fn get(app: axum::Router, uri: &str) -> (StatusCode, Option<String>, Vec<u8>) {
    let response = app
        .oneshot(Request::get(uri).body(Body::empty()).unwrap())
        .await
        .unwrap();
    let status = response.status();
    let content_type = response
        .headers()
        .get(header::CONTENT_TYPE)
        .map(|v| v.to_str().unwrap().to_owned());
    let body = response.into_body().collect().await.unwrap().to_bytes();
    (status, content_type, body.to_vec())
}

#[tokio::test]
async fn healthz_reports_status_and_version() {
    let web = tempdir::Dir::new();
    let (status, content_type, body) = get(app(web.path(), vec![]).await, "/healthz").await;

    assert_eq!(status, StatusCode::OK);
    assert_eq!(content_type.as_deref(), Some("application/json"));
    let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(json["status"], "ok");
    assert_eq!(json["version"], env!("CARGO_PKG_VERSION"));
}

#[tokio::test]
async fn unknown_paths_fall_back_to_index() {
    let web = tempdir::Dir::new();
    let (status, content_type, body) = get(app(web.path(), vec![]).await, "/catalog/x").await;

    assert_eq!(status, StatusCode::OK);
    assert!(content_type.unwrap().starts_with("text/html"));
    assert!(
        String::from_utf8(body)
            .unwrap()
            .contains("<title>t</title>")
    );
}

#[tokio::test]
async fn storage_reports_volumes_probes_and_usage() {
    use nunatakd::storage::{Role, VolumeSpec};
    let web = tempdir::Dir::new();
    let root = tempfile::tempdir().unwrap();
    let (fast, bulk) = (root.path().join("fast"), root.path().join("bulk"));
    std::fs::create_dir(&fast).unwrap();
    std::fs::create_dir(&bulk).unwrap();
    std::fs::create_dir_all(bulk.join("nunatak/torrents")).unwrap();
    std::fs::write(bulk.join("nunatak/torrents/f.bin"), vec![7u8; 4096]).unwrap();
    let volumes = vec![
        VolumeSpec {
            name: "fast".into(),
            path: fast,
            roles: vec![Role::Download],
            budget: 1 << 30,
        },
        VolumeSpec {
            name: "bulk".into(),
            path: bulk,
            roles: vec![Role::Archive],
            budget: 1 << 40,
        },
    ];

    let (status, _, body) = get(app(web.path(), volumes).await, "/api/v1/storage").await;

    assert_eq!(status, StatusCode::OK);
    let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(json["configured"], true);
    let vols = json["volumes"].as_array().unwrap();
    assert_eq!(vols.len(), 2);
    let bulk = vols.iter().find(|v| v["name"] == "bulk").unwrap();
    assert_eq!(bulk["roles"], serde_json::json!(["archive"]));
    assert!(bulk["used_bytes"].as_u64().unwrap() >= 4096);
    assert_eq!(bulk["probe"]["ok"], true);
    let pair = &json["pairs"][0];
    assert_eq!(pair["hardlink"], true);
    assert_eq!(pair["rename"], true);
}

#[tokio::test]
async fn storage_without_volumes_says_so() {
    let web = tempdir::Dir::new();
    let (status, _, body) = get(app(web.path(), vec![]).await, "/api/v1/storage").await;
    assert_eq!(status, StatusCode::OK);
    let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(json["configured"], false);
    assert_eq!(json["volumes"], serde_json::json!([]));
}

#[tokio::test]
async fn engine_endpoint_reports_disabled_without_an_engine() {
    let web = tempdir::Dir::new();
    let (status, _, body) = get(app(web.path(), vec![]).await, "/api/v1/engine").await;
    assert_eq!(status, StatusCode::OK);
    let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(json["state"], "disabled");
    assert_eq!(json["restarts"], 0);
}
