//! OpenFace catalog sync against a local mock server. No live provider is used.

use std::time::Duration;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use http_body_util::BodyExt;
use nunatakd::catalog::store;
use nunatakd::providers::openface::{self, CATALOG_PATH, Client, SyncError, SyncOutcome};
use tower::ServiceExt;
use wiremock::matchers::{header, method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

const FIXTURE: &str = include_str!("../fixtures/openface-catalog.jsonl");
const ETAG: &str = "W/\"abc123\"";

async fn setup() -> (MockServer, sqlx::SqlitePool, i64, Client) {
    let server = MockServer::start().await;
    let pool = nunatakd::db::open_in_memory().await.unwrap();
    let id = store::ensure_provider(&pool, openface::KIND, openface::KIND)
        .await
        .unwrap();
    let client = Client::new(&server.uri()).unwrap();
    (server, pool, id, client)
}

async fn get_json(app: axum::Router, uri: &str) -> serde_json::Value {
    let resp = app
        .oneshot(Request::get(uri).body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK, "{uri}");
    let body = resp.into_body().collect().await.unwrap().to_bytes();
    serde_json::from_slice(&body).unwrap()
}

#[tokio::test]
async fn full_sync_then_not_modified() {
    let (server, pool, id, client) = setup().await;
    // Conditional request: answered with 304. Mounted first so it takes priority.
    Mock::given(method("GET"))
        .and(path(CATALOG_PATH))
        .and(header("if-none-match", ETAG))
        .respond_with(ResponseTemplate::new(304))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path(CATALOG_PATH))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("etag", ETAG)
                .set_body_string(FIXTURE),
        )
        .mount(&server)
        .await;

    let first = openface::sync_once(&pool, id, &client).await.unwrap();
    let SyncOutcome::Updated { stats, issues } = first else {
        panic!("expected a full sync, got {first:?}");
    };
    assert!(issues.is_empty());
    assert_eq!((stats.items, stats.new_listings), (5, 5));

    let second = openface::sync_once(&pool, id, &client).await.unwrap();
    assert!(matches!(second, SyncOutcome::Unchanged));

    // The API shows the provider and its listings.
    let state = nunatakd::AppState::new(pool.clone(), vec![]);
    let web = tempfile::tempdir().unwrap();
    let session = nunatakd::auth::create_session(&pool).await.unwrap();
    let cookie: axum::http::HeaderValue =
        format!("{}={}", nunatakd::auth::SESSION_COOKIE, session.token)
            .parse()
            .unwrap();
    let app = nunatakd::router(web.path(), state).layer(axum::middleware::map_request(
        move |mut req: Request<Body>| {
            let cookie = cookie.clone();
            async move {
                req.headers_mut().insert(axum::http::header::COOKIE, cookie);
                req
            }
        },
    ));

    let providers = get_json(app.clone(), "/api/v1/providers").await;
    assert_eq!(providers[0]["name"], "openface");
    assert_eq!(providers[0]["listings"], 5);
    assert!(providers[0]["last_sync_at"].is_string());
    assert!(providers[0]["last_error"].is_null());

    let all = get_json(app.clone(), "/api/v1/catalog").await;
    assert_eq!(all["total"], 5);
    let datasets = get_json(app.clone(), "/api/v1/catalog?repo_type=dataset&q=FINEPDFS").await;
    assert_eq!(datasets["total"], 2);
    assert!(datasets["items"][0]["subset"].is_string());
    let page = get_json(app.clone(), "/api/v1/catalog?limit=2&offset=4").await;
    assert_eq!(page["items"].as_array().unwrap().len(), 1);
    let sorted = get_json(app.clone(), "/api/v1/catalog?sort=size").await;
    let sizes: Vec<i64> = sorted["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r["size_bytes"].as_i64().unwrap_or(0))
        .collect();
    assert!(sizes.windows(2).all(|w| w[0] >= w[1]), "{sizes:?}");
    let big = sizes[0];
    let at_least = get_json(app.clone(), &format!("/api/v1/catalog?min_size={big}")).await;
    assert!(at_least["total"].as_i64().unwrap() >= 1);
    let at_most = get_json(
        app.clone(),
        &format!("/api/v1/catalog?max_size={}", big - 1),
    )
    .await;
    assert_eq!(
        at_least["total"].as_i64().unwrap() + at_most["total"].as_i64().unwrap(),
        5 - sizes.iter().filter(|s| **s == 0).count() as i64
    );
    let none = get_json(app.clone(), "/api/v1/catalog?format=nosuchformat").await;
    assert_eq!(none["total"], 0);
    let parquet = get_json(app.clone(), "/api/v1/catalog?format=.PARQUET").await;
    let tensors = get_json(app.clone(), "/api/v1/catalog?format=safetensors").await;
    assert!(parquet["total"].as_i64().unwrap() >= 1);
    assert!(tensors["total"].as_i64().unwrap() >= 1);
    assert!(parquet["total"].as_i64().unwrap() + tensors["total"].as_i64().unwrap() <= 5);
    let arc = get_json(app, "/api/v1/catalog?q=ai2_arc").await;
    assert_eq!(arc["items"][0]["health"], "immortal");
    assert_eq!(arc["items"][0]["file_count"], 8);
    assert_eq!(arc["items"][0]["ready"], true);
}

#[tokio::test]
async fn rate_limit_is_recorded_and_respected() {
    let (server, pool, id, client) = setup().await;
    Mock::given(method("GET"))
        .and(path(CATALOG_PATH))
        .respond_with(ResponseTemplate::new(429).insert_header("retry-after", "120"))
        .mount(&server)
        .await;

    let err = openface::sync_once(&pool, id, &client).await.unwrap_err();

    assert_eq!(err.retry_after(), Some(Duration::from_secs(120)));
    let status = &nunatakd::providers::statuses(&pool).await.unwrap()[0];
    assert!(status.last_error.as_deref().unwrap().contains("429"));
    assert!(status.last_attempt_at.is_some());
    assert!(status.last_sync_at.is_none());
}

#[tokio::test]
async fn garbage_catalog_changes_nothing() {
    let (server, pool, id, client) = setup().await;
    Mock::given(method("GET"))
        .and(path(CATALOG_PATH))
        .respond_with(ResponseTemplate::new(200).set_body_string("<html>maintenance</html>\n"))
        .mount(&server)
        .await;

    let err = openface::sync_once(&pool, id, &client).await.unwrap_err();

    assert!(matches!(err, SyncError::Empty { issues: 1 }));
    let (n,): (i64,) = sqlx::query_as("SELECT count(*) FROM listing")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(n, 0);
}

#[tokio::test]
async fn seeding_reports_name_what_is_held_under_a_lasting_peer_id() {
    use nunatakd::storage::{Role, VolumeSpec};
    let (server, pool, id, client) = setup().await;
    let (items, _) = openface::parse_catalog(FIXTURE);
    store::apply_full_sync(&pool, id, &items, None)
        .await
        .unwrap();

    let peer = openface::peer_id(&pool).await.unwrap();
    assert!(peer.starts_with("nunatak-"));
    assert_eq!(openface::peer_id(&pool).await.unwrap(), peer, "kept");
    assert!(
        openface::heartbeat_body(&pool, &peer, "eu")
            .await
            .unwrap()
            .is_none(),
        "nothing held, nothing sent"
    );

    let dir = tempfile::tempdir().unwrap();
    let specs = vec![VolumeSpec {
        name: "main".into(),
        path: dir.path().to_path_buf(),
        roles: vec![Role::Download, Role::Archive],
        budget: 1 << 40,
    }];
    nunatakd::storage::ledger::sync_volumes(&pool, &specs)
        .await
        .unwrap();
    let hashes: Vec<String> = sqlx::query_scalar(
        "SELECT infohash_v2 FROM torrent WHERE infohash_v2 IS NOT NULL ORDER BY infohash_v2 LIMIT 2",
    )
    .fetch_all(&pool)
    .await
    .unwrap();
    for (hash, state) in hashes.iter().zip(["seeding", "downloading"]) {
        sqlx::query(
            "INSERT INTO placement (torrent_id, volume_id, save_path, engine_state)
             SELECT t.id, (SELECT id FROM volume), '/x', ?2 FROM torrent t WHERE t.infohash_v2 = ?1",
        )
        .bind(hash)
        .bind(state)
        .execute(&pool)
        .await
        .unwrap();
    }
    let body = openface::heartbeat_body(&pool, &peer, "eu")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(body["peer_id"], peer.as_str());
    assert_eq!(body["region"], "eu");
    assert_eq!(body["infohashes"], serde_json::json!([hashes[0]]));
    assert_eq!(body["syncing_infohashes"], serde_json::json!([hashes[1]]));

    Mock::given(method("POST"))
        .and(path("/api/v1/swarm/heartbeat"))
        .and(header("content-type", "application/json"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(serde_json::json!({"status": "recorded", "matched_entries": 2})),
        )
        .mount(&server)
        .await;
    assert_eq!(client.heartbeat(&body).await.unwrap(), 2);
    assert!(
        !openface::Settings::default().heartbeat,
        "off unless turned on"
    );
}
