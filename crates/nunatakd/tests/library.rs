//! Snapshot details, pins, follows, the manual add lookup, the audit log
//! and planner settings, through the HTTP API.

use std::time::Duration;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use http_body_util::BodyExt;
use nunatakd::catalog::store;
use nunatakd::catalog::{CatalogItem, FileEntry, RepoType, TorrentRef};
use nunatakd::planner::{self, Mode, Settings};
use nunatakd::storage::{Role, VolumeSpec};
use nunatakd::{AppState, db, jobs};
use serde_json::{Value, json};
use tower::ServiceExt;

fn file(path: &str, size: u64, hash: char) -> FileEntry {
    FileEntry {
        path: path.into(),
        size,
        sha256: Some(hash.to_string().repeat(64)),
        pieces_root: None,
        format: None,
    }
}

/// `org/model` at revision `rev`, with a torrent whose hashes repeat `h`.
fn item(rev: char, h: char) -> CatalogItem {
    CatalogItem {
        external_id: format!("org/model@{rev}"),
        repo_type: RepoType::Model,
        repo_id: "org/model".into(),
        revision: Some(rev.to_string().repeat(40)),
        license: Some("mit".into()),
        subset: None,
        size_bytes: Some(30),
        files: vec![
            file("config.json", 2, '1'),
            file("onnx/model.onnx", 20, '2'),
            file("onnx/sub/x.bin", 8, '3'),
        ],
        torrent: Some(TorrentRef {
            infohash_v1: Some(h.to_string().repeat(40)),
            infohash_v2: Some(h.to_string().repeat(64)),
            name: None,
            piece_length: None,
            magnet: None,
            webseeds: vec![],
        }),
        tier: Some(1),
        health: None,
        seeders: Some(3),
        leechers: None,
        slice_min_seeders: None,
        verified_witnesses: None,
        security_status: Some("safe".into()),
        ready: true,
        provider_updated_at: None,
        raw_json: None,
    }
}

struct Setup {
    state: AppState,
    app: axum::Router,
    session: nunatakd::auth::NewSession,
    _dir: tempfile::TempDir,
    _web: tempfile::TempDir,
}

async fn setup() -> Setup {
    let dir = tempfile::tempdir().unwrap();
    let specs = vec![VolumeSpec {
        name: "main".into(),
        path: dir.path().to_path_buf(),
        roles: vec![Role::Download, Role::Archive],
        budget: 1_000_000,
    }];
    let pool = db::open_in_memory().await.unwrap();
    nunatakd::storage::ledger::sync_volumes(&pool, &specs)
        .await
        .unwrap();
    // No engine: jobs wait for it, which is enough to see them started.
    let state = AppState::new(pool, specs)
        .with_planner(Settings::default())
        .with_jobs(jobs::Runner::new(Duration::from_secs(3600)));
    nunatakd::refresh_storage(&state).await.unwrap();
    let provider = store::ensure_provider(&state.pool, "openface", "openface")
        .await
        .unwrap();
    // The older revision first, so the newer one is seen later.
    store::apply_listings(&state.pool, provider, &[item('a', 'c')])
        .await
        .unwrap();
    store::apply_listings(&state.pool, provider, &[item('a', 'c'), item('b', 'd')])
        .await
        .unwrap();
    let web = tempfile::tempdir().unwrap();
    std::fs::write(web.path().join("index.html"), "x").unwrap();
    let session = nunatakd::auth::create_session(&state.pool).await.unwrap();
    let app = nunatakd::router(web.path(), state.clone());
    Setup {
        state,
        app,
        session,
        _dir: dir,
        _web: web,
    }
}

impl Setup {
    async fn call(&self, method: &str, uri: &str, body: Option<Value>) -> (StatusCode, Value) {
        let req = Request::builder()
            .method(method)
            .uri(uri)
            .header(
                "cookie",
                format!("{}={}", nunatakd::auth::SESSION_COOKIE, self.session.token),
            )
            .header("x-csrf-token", &self.session.csrf_token)
            .header("content-type", "application/json");
        let body = body.map_or_else(Body::empty, |b| Body::from(b.to_string()));
        let resp = self
            .app
            .clone()
            .oneshot(req.body(body).unwrap())
            .await
            .unwrap();
        let status = resp.status();
        let bytes = resp.into_body().collect().await.unwrap().to_bytes();
        let value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
        (status, value)
    }

    async fn snapshot_id(&self, rev: char) -> i64 {
        sqlx::query_scalar("SELECT id FROM snapshot WHERE revision = ?1")
            .bind(rev.to_string().repeat(40))
            .fetch_one(&self.state.pool)
            .await
            .unwrap()
    }
}

#[tokio::test]
async fn snapshot_details_and_file_tree() {
    let s = setup().await;
    let id = s.snapshot_id('a').await;
    let (status, snap) = s
        .call("GET", &format!("/api/v1/snapshots/{id}"), None)
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(snap["repo_id"], "org/model");
    assert_eq!(snap["file_count"], 3);
    assert_eq!(snap["total_size"], 30);
    assert_eq!(snap["listings"].as_array().unwrap().len(), 1);
    assert_eq!(snap["listings"][0]["external_id"], "org/model@a");
    assert_eq!(snap["other_revisions"][0]["revision"], "b".repeat(40));
    assert_eq!(snap["pinned"], false);

    let (_, top) = s
        .call("GET", &format!("/api/v1/snapshots/{id}/tree"), None)
        .await;
    assert_eq!(top["total"], 2);
    assert_eq!(top["entries"][0]["name"], "onnx");
    assert_eq!(top["entries"][0]["dir"], true);
    assert_eq!(top["entries"][0]["size"], 28);
    assert_eq!(top["entries"][0]["files"], 2);
    assert_eq!(top["entries"][1]["name"], "config.json");
    assert_eq!(top["entries"][1]["sha256"], "1".repeat(64));

    let (_, onnx) = s
        .call(
            "GET",
            &format!("/api/v1/snapshots/{id}/tree?path=onnx"),
            None,
        )
        .await;
    let paths: Vec<_> = onnx["entries"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| e["path"].as_str().unwrap().to_owned())
        .collect();
    assert_eq!(paths, ["onnx/sub", "onnx/model.onnx"]);

    let (status, _) = s
        .call(
            "GET",
            &format!("/api/v1/snapshots/{id}/tree?path=nope"),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (status, _) = s.call("GET", "/api/v1/snapshots/9999", None).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn pins_show_in_the_catalog_and_the_audit_log() {
    let s = setup().await;
    let id = s.snapshot_id('a').await;
    let (status, snap) = s
        .call("PUT", &format!("/api/v1/snapshots/{id}/pin"), None)
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(snap["pinned"], true);
    let (_, page) = s.call("GET", "/api/v1/catalog?q=org/model", None).await;
    let pinned: Vec<_> = page["items"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|r| r["intents"] == json!(["pin"]))
        .map(|r| r["external_id"].as_str().unwrap().to_owned())
        .collect();
    assert_eq!(pinned, ["org/model@a"]);

    let (_, snap) = s
        .call("DELETE", &format!("/api/v1/snapshots/{id}/pin"), None)
        .await;
    assert_eq!(snap["pinned"], false);

    let (_, log) = s.call("GET", "/api/v1/audit", None).await;
    let actions: Vec<_> = log
        .as_array()
        .unwrap()
        .iter()
        .map(|e| (e["actor"].as_str().unwrap(), e["action"].as_str().unwrap()))
        .collect();
    assert_eq!(
        actions,
        [("admin", "intent.pin.clear"), ("admin", "intent.pin.set")]
    );
}

#[tokio::test]
async fn following_covers_every_revision_and_fetches_the_newest() {
    let s = setup().await;
    let body = json!({"repo_type": "model", "repo_id": "org/model", "auto_fetch": true});
    let (status, _) = s.call("PUT", "/api/v1/follows", Some(body)).await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    let (_, follows) = s.call("GET", "/api/v1/follows", None).await;
    assert_eq!(follows[0]["repo_id"], "org/model");
    assert_eq!(follows[0]["auto_fetch"], true);

    let (_, page) = s.call("GET", "/api/v1/catalog?q=org/model", None).await;
    assert!(
        page["items"]
            .as_array()
            .unwrap()
            .iter()
            .all(|r| r["intents"] == json!(["follow"]))
    );

    // Dry run, yet the followed repository's newest revision is fetched.
    let report = planner::run_once(&s.state).await.unwrap();
    assert_eq!(report.mode, Mode::DryRun);
    let followed: Vec<_> = report
        .actions
        .iter()
        .filter(|a| a.reason == Some("followed"))
        .collect();
    assert_eq!(followed.len(), 1, "{report:?}");
    assert_eq!(followed[0].external_id.as_deref(), Some("org/model@b"));
    assert!(followed[0].job_id.is_some());

    // The job is in progress, so a second plan does not start another.
    let again = planner::run_once(&s.state).await.unwrap();
    assert!(again.actions.iter().all(|a| a.reason != Some("followed")));

    let (status, _) = s
        .call(
            "DELETE",
            "/api/v1/follows?repo_type=model&repo_id=org/model",
            None,
        )
        .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    let (status, _) = s
        .call(
            "DELETE",
            "/api/v1/follows?repo_type=model&repo_id=org/model",
            None,
        )
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (status, _) = s
        .call(
            "PUT",
            "/api/v1/follows",
            Some(json!({"repo_type": "model", "repo_id": "../x"})),
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn find_reads_repositories_magnets_and_hashes() {
    let s = setup().await;
    let found = |v: &Value| -> Vec<String> {
        v["items"]
            .as_array()
            .unwrap()
            .iter()
            .map(|r| r["external_id"].as_str().unwrap().to_owned())
            .collect()
    };
    let (_, v) = s
        .call(
            "GET",
            "/api/v1/find?q=https://huggingface.co/org/model",
            None,
        )
        .await;
    assert_eq!(v["lookup"]["kind"], "repository");
    assert_eq!(found(&v), ["org/model@a", "org/model@b"]);

    let rev = "b".repeat(40);
    let (_, v) = s
        .call(
            "GET",
            &format!("/api/v1/find?q=org/model@{}", &rev[..10]),
            None,
        )
        .await;
    assert_eq!(found(&v), ["org/model@b"]);

    let magnet = format!("magnet:?xt=urn:btih:{}&dn=model", "c".repeat(40));
    let (_, v) = s
        .call(
            "GET",
            &format!("/api/v1/find?q={}", urlencode(&magnet)),
            None,
        )
        .await;
    assert_eq!(v["lookup"]["kind"], "torrent");
    assert_eq!(found(&v), ["org/model@a"]);

    // A SHA-256 of a file both revisions contain.
    let (_, v) = s
        .call("GET", &format!("/api/v1/find?q={}", "2".repeat(64)), None)
        .await;
    assert_eq!(found(&v), ["org/model@a", "org/model@b"]);

    let (_, v) = s.call("GET", "/api/v1/find?q=other/thing", None).await;
    assert!(found(&v).is_empty());
    assert!(v["note"].as_str().unwrap().contains("No provider"));

    let (status, _) = s.call("GET", "/api/v1/find?q=hello", None).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
}

fn urlencode(s: &str) -> String {
    s.bytes()
        .map(|b| match b {
            b'a'..=b'z' | b'A'..=b'Z' | b'0'..=b'9' | b'-' | b'.' | b'_' => (b as char).to_string(),
            _ => format!("%{b:02X}"),
        })
        .collect()
}

#[tokio::test]
async fn planner_settings_are_saved_and_reset() {
    let s = setup().await;
    let (_, v) = s.call("GET", "/api/v1/settings/planner", None).await;
    assert_eq!(v["saved"], false);
    assert_eq!(v["settings"]["mode"], "dry_run");

    let mut new = v["settings"].clone();
    new["fill_percent"] = json!(0);
    let (status, err) = s
        .call("PUT", "/api/v1/settings/planner", Some(new.clone()))
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(err["error"].as_str().unwrap().contains("fill_percent"));

    new["fill_percent"] = json!(80);
    new["mode"] = json!("on");
    let (status, v) = s.call("PUT", "/api/v1/settings/planner", Some(new)).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(v["saved"], true);
    assert_eq!(s.state.planner.settings().mode, Mode::On);
    assert_eq!(s.state.planner.settings().fill_percent, 80);

    // A restart applies the saved settings over the config file's.
    let restarted = AppState::new(s.state.pool.clone(), vec![]).with_planner(Settings::default());
    planner::load_saved(&restarted).await.unwrap();
    assert_eq!(restarted.planner.settings().fill_percent, 80);
    assert!(restarted.planner.is_saved());

    let (_, v) = s.call("DELETE", "/api/v1/settings/planner", None).await;
    assert_eq!(v["saved"], false);
    assert_eq!(s.state.planner.settings(), Settings::default());
}

#[tokio::test]
async fn the_event_stream_names_what_changed() {
    let s = setup().await;
    let req = Request::builder()
        .uri("/api/v1/events")
        .header(
            "cookie",
            format!("{}={}", nunatakd::auth::SESSION_COOKIE, s.session.token),
        )
        .body(Body::empty())
        .unwrap();
    let resp = s.app.clone().oneshot(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(resp.headers()["content-type"], "text/event-stream");
    let mut body = resp.into_body();

    // Pinning writes the audit log.
    let id = s.snapshot_id('b').await;
    let (status, _) = s
        .call("PUT", &format!("/api/v1/snapshots/{id}/pin"), None)
        .await;
    assert!(status.is_success());
    let mut seen = String::new();
    tokio::time::timeout(Duration::from_secs(5), async {
        while !seen.contains("data: audit") {
            let frame = body.frame().await.unwrap().unwrap();
            if let Some(data) = frame.data_ref() {
                seen.push_str(&String::from_utf8_lossy(data));
            }
        }
    })
    .await
    .unwrap_or_else(|_| panic!("no audit event in {seen:?}"));
    assert!(seen.contains("event: change"));

    // Not for anonymous callers.
    let anon = Request::builder()
        .uri("/api/v1/events")
        .body(Body::empty())
        .unwrap();
    let resp = s.app.clone().oneshot(anon).await.unwrap();
    assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn transfer_settings_apply_at_once_and_survive_a_restart() {
    let s = setup().await;
    let (_, v) = s.call("GET", "/api/v1/settings/transfers", None).await;
    assert_eq!(v["saved"], false);
    assert_eq!(v["settings"]["max_active_seeds"], 0);

    let (status, _) = s
        .call(
            "PUT",
            "/api/v1/settings/transfers",
            Some(json!({"max_active_seeds": 1_000_000})),
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let (status, _) = s
        .call(
            "PUT",
            "/api/v1/settings/transfers",
            Some(json!({"download_rate_limit": "ten"})),
        )
        .await;
    assert!(status.is_client_error());

    let body = json!({
        "download_rate_limit": "20 MB",
        "upload_rate_limit": 5_000_000,
        "max_active_seeds": 3,
        "client_max_rate": "1 MB",
    });
    let (status, v) = s
        .call("PUT", "/api/v1/settings/transfers", Some(body))
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(v["saved"], true);
    assert_eq!(v["settings"]["download_rate_limit"], 20_000_000);
    assert_eq!(s.state.download_throttle.rate(), 1_000_000);
    assert_eq!(s.state.transfers.get().max_active_seeds, 3);

    // A restart applies the saved values, to the engine too.
    let (control, live) = nunatakd::engine::PortControl::new();
    let restarted = AppState::new(s.state.pool.clone(), vec![])
        .with_engine_control(control)
        .with_transfers(nunatakd::settings::Transfers::default());
    nunatakd::settings::load_saved(&restarted).await.unwrap();
    assert_eq!(live.borrow().rates, Some((20_000_000, 5_000_000)));
    assert_eq!(restarted.download_throttle.rate(), 1_000_000);

    let (_, v) = s.call("DELETE", "/api/v1/settings/transfers", None).await;
    assert_eq!(v["saved"], false);
    assert_eq!(s.state.download_throttle.rate(), 0);
}

#[tokio::test]
async fn stats_start_at_zero_and_views_count() {
    let s = setup().await;
    let (status, v) = s.call("GET", "/api/v1/stats", None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(v["uploaded_bytes"], 0);
    assert!(v["ratio"].is_null());
    assert_eq!(v["moves"], json!([]));
    let id = s.snapshot_id('b').await;
    s.call("GET", &format!("/api/v1/snapshots/{id}"), None)
        .await;
    s.call("GET", &format!("/api/v1/snapshots/{id}"), None)
        .await;
    let views: i64 = sqlx::query_scalar("SELECT views FROM snapshot_usage WHERE snapshot_id = ?1")
        .bind(id)
        .fetch_one(&s.state.pool)
        .await
        .unwrap();
    assert_eq!(views, 2);
}
