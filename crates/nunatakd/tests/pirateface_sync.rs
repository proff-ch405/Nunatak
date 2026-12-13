//! Pirate Face feed sync against a local mock server. No live provider is used.

use std::time::Duration;

use nunatakd::catalog::store;
use nunatakd::providers::pirateface::{self, Client, SyncError};
use sqlx::Row;
use wiremock::matchers::{method, path, query_param};
use wiremock::{Mock, MockServer, ResponseTemplate};

const FEED: &str = include_str!("../fixtures/pirateface/feed.xml");
const DETAIL: &str = include_str!("../fixtures/pirateface/echovlm.json");
const TORRENT: &[u8] = include_bytes!("../fixtures/pirateface/echovlm.torrent");
const ECHO_V1: &str = "e9849e8df34de6d2638b8bf726b5ea644de09c70";
const ECHO_V2: &str = "54301c7759df0928134bbdfb286f276e3cc4967b3272b95be9b047b44ef47ee4";

async fn setup() -> (MockServer, sqlx::SqlitePool, i64, Client) {
    let server = MockServer::start().await;
    let pool = nunatakd::db::open_in_memory().await.unwrap();
    let id = store::ensure_provider(&pool, pirateface::KIND, pirateface::KIND)
        .await
        .unwrap();
    let client = Client::new(&server.uri())
        .unwrap()
        .with_request_gap(Duration::ZERO);
    (server, pool, id, client)
}

async fn mount_feed(server: &MockServer) {
    Mock::given(method("GET"))
        .and(path("/api/feeds/new-torrents.xml"))
        .respond_with(ResponseTemplate::new(200).set_body_string(FEED))
        .mount(server)
        .await;
}

#[tokio::test]
async fn new_items_are_fetched_once_then_only_updated() {
    let (server, pool, id, client) = setup().await;
    mount_feed(&server).await;
    Mock::given(method("GET"))
        .and(path("/api/torrents"))
        .and(query_param("repo", "chaoyinshe/EchoVLM"))
        .respond_with(ResponseTemplate::new(200).set_body_string(DETAIL))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path(format!("/api/torrents/{ECHO_V1}.torrent")))
        .respond_with(ResponseTemplate::new(200).set_body_bytes(TORRENT))
        .expect(1)
        .mount(&server)
        .await;
    // The other feed item has no details on this server: it is skipped.

    let first = pirateface::sync_once(&pool, id, &client).await.unwrap();
    assert_eq!(
        (first.feed_items, first.added, first.updated, first.skipped),
        (2, 1, 0, 1)
    );
    let second = pirateface::sync_once(&pool, id, &client).await.unwrap();
    assert_eq!(
        (second.added, second.updated, second.skipped),
        (0, 1, 1),
        "known items are not fetched again"
    );

    let row = sqlx::query(
        "SELECT l.external_id, l.file_count, l.ready, s.repo_id, s.revision, t.magnet,
                t.webseeds_json, t.infohash_v1
         FROM listing l JOIN snapshot s ON s.id = l.snapshot_id
         JOIN torrent t ON t.listing_id = l.id",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(row.get::<String, _>(0), ECHO_V2);
    assert_eq!(row.get::<i64, _>(1), 17);
    assert!(row.get::<bool, _>(2));
    assert_eq!(row.get::<String, _>(3), "chaoyinshe/EchoVLM");
    assert_eq!(
        row.get::<String, _>(4),
        "8ddaef2a496f37034b61cb979d47760dfc76f9da"
    );
    assert!(!row.get::<String, _>(5).contains("ws="));
    assert_eq!(row.get::<String, _>(6), "[]");
    assert_eq!(row.get::<String, _>(7), ECHO_V1);
    let hashed: i64 = sqlx::query("SELECT count(*) FROM snapshot_file WHERE blob_id IS NOT NULL")
        .fetch_one(&pool)
        .await
        .unwrap()
        .get(0);
    assert_eq!(hashed, 17, "every file has its SHA-256");
}

#[tokio::test]
async fn a_rate_limit_stops_the_sync() {
    let (server, pool, id, client) = setup().await;
    mount_feed(&server).await;
    Mock::given(method("GET"))
        .and(path("/api/torrents"))
        .respond_with(ResponseTemplate::new(429).insert_header("retry-after", "900"))
        .mount(&server)
        .await;

    let err = pirateface::sync_once(&pool, id, &client).await.unwrap_err();
    assert!(matches!(err, SyncError::Fetch(_)), "{err:?}");
    assert_eq!(err.retry_after(), Some(Duration::from_secs(900)));
    let listings: i64 = sqlx::query("SELECT count(*) FROM listing")
        .fetch_one(&pool)
        .await
        .unwrap()
        .get(0);
    assert_eq!(listings, 0);
}
