//! The admin login flow through the HTTP API.

use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use http_body_util::BodyExt;
use tower::ServiceExt;

struct Answer {
    status: StatusCode,
    cookie: Option<String>,
    json: serde_json::Value,
}

async fn call(
    app: &axum::Router,
    method: &str,
    uri: &str,
    cookie: Option<&str>,
    csrf: Option<&str>,
    body: Option<serde_json::Value>,
) -> Answer {
    let mut req = Request::builder().method(method).uri(uri);
    if let Some(c) = cookie {
        req = req.header(header::COOKIE, c);
    }
    if let Some(t) = csrf {
        req = req.header("x-csrf-token", t);
    }
    let req = match body {
        Some(b) => req
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(b.to_string())),
        None => req.body(Body::empty()),
    }
    .unwrap();
    let resp = app.clone().oneshot(req).await.unwrap();
    let status = resp.status();
    let cookie = resp
        .headers()
        .get(header::SET_COOKIE)
        .map(|v| v.to_str().unwrap().split(';').next().unwrap().to_owned());
    let bytes = resp.into_body().collect().await.unwrap().to_bytes();
    let json = serde_json::from_slice(&bytes).unwrap_or(serde_json::Value::Null);
    Answer {
        status,
        cookie,
        json,
    }
}

async fn app() -> (axum::Router, String) {
    let pool = nunatakd::db::open_in_memory().await.unwrap();
    let state = nunatakd::AppState::new(pool, vec![]);
    let code = state.auth.prepare(&state.pool).await.unwrap().unwrap();
    let web = tempfile::tempdir().unwrap();
    (nunatakd::router(web.path(), state), code)
}

#[tokio::test]
async fn setup_login_csrf_and_logout() {
    let (app, code) = app().await;

    // Nothing but the auth routes without a session.
    let a = call(&app, "GET", "/api/v1/storage", None, None, None).await;
    assert_eq!(a.status, StatusCode::UNAUTHORIZED);
    let a = call(&app, "GET", "/api/v1/auth/status", None, None, None).await;
    assert_eq!(a.json["setup_required"], true);
    assert_eq!(a.json["authenticated"], false);

    // Setup needs the code and a long enough password.
    let wrong = serde_json::json!({"setup_code": "AAAA-AAAA", "password": "long enough password"});
    let a = call(&app, "POST", "/api/v1/auth/setup", None, None, Some(wrong)).await;
    assert_eq!(a.status, StatusCode::UNAUTHORIZED);
    let short = serde_json::json!({"setup_code": code, "password": "short"});
    let a = call(&app, "POST", "/api/v1/auth/setup", None, None, Some(short)).await;
    assert_eq!(a.status, StatusCode::BAD_REQUEST);
    let good =
        serde_json::json!({"setup_code": code.to_lowercase(), "password": "long enough password"});
    let a = call(
        &app,
        "POST",
        "/api/v1/auth/setup",
        None,
        None,
        Some(good.clone()),
    )
    .await;
    assert_eq!(a.status, StatusCode::OK);
    let cookie = a.cookie.unwrap();
    let csrf = a.json["csrf_token"].as_str().unwrap().to_owned();
    // The code works once.
    let a = call(&app, "POST", "/api/v1/auth/setup", None, None, Some(good)).await;
    assert_eq!(a.status, StatusCode::CONFLICT);

    let a = call(&app, "GET", "/api/v1/storage", Some(&cookie), None, None).await;
    assert_eq!(a.status, StatusCode::OK);
    let a = call(
        &app,
        "GET",
        "/api/v1/auth/status",
        Some(&cookie),
        None,
        None,
    )
    .await;
    assert_eq!(a.json["authenticated"], true);
    assert_eq!(a.json["csrf_token"], csrf.as_str());

    // State-changing requests need the CSRF token.
    let a = call(
        &app,
        "POST",
        "/api/v1/auth/logout",
        Some(&cookie),
        None,
        None,
    )
    .await;
    assert_eq!(a.status, StatusCode::FORBIDDEN);
    let a = call(
        &app,
        "POST",
        "/api/v1/auth/logout",
        Some(&cookie),
        Some("nope"),
        None,
    )
    .await;
    assert_eq!(a.status, StatusCode::FORBIDDEN);
    let a = call(
        &app,
        "POST",
        "/api/v1/auth/logout",
        Some(&cookie),
        Some(&csrf),
        None,
    )
    .await;
    assert_eq!(a.status, StatusCode::NO_CONTENT);
    let a = call(&app, "GET", "/api/v1/storage", Some(&cookie), None, None).await;
    assert_eq!(a.status, StatusCode::UNAUTHORIZED);

    // Log in again; a password change ends the old session.
    let bad = serde_json::json!({"password": "not the password"});
    let a = call(&app, "POST", "/api/v1/auth/login", None, None, Some(bad)).await;
    assert_eq!(a.status, StatusCode::UNAUTHORIZED);
    let ok = serde_json::json!({"password": "long enough password"});
    let a = call(&app, "POST", "/api/v1/auth/login", None, None, Some(ok)).await;
    assert_eq!(a.status, StatusCode::OK);
    let cookie = a.cookie.unwrap();
    let csrf = a.json["csrf_token"].as_str().unwrap().to_owned();
    let change = serde_json::json!({
        "current_password": "long enough password",
        "new_password": "a different long password",
    });
    let a = call(
        &app,
        "POST",
        "/api/v1/auth/password",
        Some(&cookie),
        Some(&csrf),
        Some(change),
    )
    .await;
    assert_eq!(a.status, StatusCode::OK);
    let fresh = a.cookie.unwrap();
    let a = call(&app, "GET", "/api/v1/storage", Some(&cookie), None, None).await;
    assert_eq!(a.status, StatusCode::UNAUTHORIZED, "old session ended");
    let a = call(&app, "GET", "/api/v1/storage", Some(&fresh), None, None).await;
    assert_eq!(a.status, StatusCode::OK);
}

#[tokio::test]
async fn repeated_failures_are_throttled() {
    let (app, code) = app().await;
    let setup = serde_json::json!({"setup_code": code, "password": "long enough password"});
    assert_eq!(
        call(&app, "POST", "/api/v1/auth/setup", None, None, Some(setup))
            .await
            .status,
        StatusCode::OK
    );
    let bad = serde_json::json!({"password": "wrong password here"});
    let mut statuses = Vec::new();
    for _ in 0..7 {
        statuses.push(
            call(
                &app,
                "POST",
                "/api/v1/auth/login",
                None,
                None,
                Some(bad.clone()),
            )
            .await
            .status,
        );
    }
    assert!(statuses[..5].iter().all(|s| *s == StatusCode::UNAUTHORIZED));
    assert_eq!(statuses[6], StatusCode::TOO_MANY_REQUESTS);
    // Even the right password waits.
    let ok = serde_json::json!({"password": "long enough password"});
    assert_eq!(
        call(&app, "POST", "/api/v1/auth/login", None, None, Some(ok))
            .await
            .status,
        StatusCode::TOO_MANY_REQUESTS
    );
}
