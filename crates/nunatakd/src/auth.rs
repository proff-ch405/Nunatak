//! The admin login: one password, session cookies and CSRF tokens.
//!
//! On first start there is no password. The daemon logs a one-time setup
//! code; whoever can read the logs enters it in the web UI with a new
//! password. After that, logging in sets an HttpOnly, SameSite=Strict
//! session cookie and returns a CSRF token, which the browser must send in
//! the `X-CSRF-Token` header on every request that changes something.
//!
//! Every `/api/v1` route except `/api/v1/auth/*` needs a session.

use std::sync::Mutex;
use std::time::{Duration, Instant};

use argon2::Argon2;
use argon2::password_hash::phc::PasswordHash;
use argon2::password_hash::{PasswordHasher, PasswordVerifier};
use axum::extract::{Request, State};
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode, header};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use sqlx::{Row, SqlitePool};

use crate::AppState;

pub const SESSION_COOKIE: &str = "nunatak_session";
pub const CSRF_HEADER: &str = "x-csrf-token";
/// How long a login lasts.
pub const SESSION_DAYS: i64 = 30;
pub const MIN_PASSWORD_CHARS: usize = 12;
pub const MAX_PASSWORD_BYTES: usize = 1024;
/// Failed attempts allowed before each further attempt must wait.
const FREE_FAILURES: u32 = 5;
const MAX_WAIT: Duration = Duration::from_secs(300);

macro_rules! now {
    () => {
        "strftime('%Y-%m-%dT%H:%M:%fZ', 'now')"
    };
}

fn random_hex(bytes: usize) -> String {
    let mut buf = vec![0u8; bytes];
    getrandom::fill(&mut buf).expect("the operating system provides random bytes");
    hex(&buf)
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn sha256_hex(text: &str) -> String {
    hex(&Sha256::digest(text.as_bytes()))
}

/// Compares two secrets in time that does not depend on where they differ.
fn same_secret(a: &str, b: &str) -> bool {
    a.len() == b.len()
        && a.bytes()
            .zip(b.bytes())
            .fold(0u8, |acc, (x, y)| acc | (x ^ y))
            == 0
}

/// A setup code that is easy to read from a log and type: five groups of
/// four letters and digits, without look-alikes.
fn new_setup_code() -> String {
    const ALPHABET: &[u8] = b"ABCDEFGHJKLMNPQRSTUVWXYZ23456789";
    let mut raw = [0u8; 20];
    getrandom::fill(&mut raw).expect("the operating system provides random bytes");
    let chars: Vec<char> = raw
        .iter()
        .map(|b| ALPHABET[usize::from(*b) % ALPHABET.len()] as char)
        .collect();
    chars
        .chunks(4)
        .map(|c| c.iter().collect::<String>())
        .collect::<Vec<_>>()
        .join("-")
}

fn normalize_code(code: &str) -> String {
    code.chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .map(|c| c.to_ascii_uppercase())
        .collect()
}

/// Login state held in memory.
pub struct Auth {
    setup_code: Mutex<Option<String>>,
    throttle: Mutex<Throttle>,
    secure_cookie: bool,
}

#[derive(Default)]
struct Throttle {
    failures: u32,
    next_allowed: Option<Instant>,
}

impl Auth {
    pub fn new(secure_cookie: bool) -> Self {
        Self {
            setup_code: Mutex::new(None),
            throttle: Mutex::new(Throttle::default()),
            secure_cookie,
        }
    }

    /// If no admin password is set, makes a setup code and returns it so the
    /// caller can log it.
    pub async fn prepare(&self, pool: &SqlitePool) -> Result<Option<String>, sqlx::Error> {
        if has_admin(pool).await? {
            *self.setup_code.lock().expect("setup code lock") = None;
            return Ok(None);
        }
        let code = new_setup_code();
        *self.setup_code.lock().expect("setup code lock") = Some(code.clone());
        Ok(Some(code))
    }

    /// How long to wait before the next attempt is allowed, if at all.
    fn wait(&self) -> Option<Duration> {
        let t = self.throttle.lock().expect("throttle lock");
        t.next_allowed
            .and_then(|at| at.checked_duration_since(Instant::now()))
    }

    fn failed(&self) {
        let mut t = self.throttle.lock().expect("throttle lock");
        t.failures = t.failures.saturating_add(1);
        if t.failures > FREE_FAILURES {
            let extra = t.failures - FREE_FAILURES;
            let wait = Duration::from_secs(1u64 << extra.min(9)).min(MAX_WAIT);
            t.next_allowed = Some(Instant::now() + wait);
        }
    }

    fn succeeded(&self) {
        *self.throttle.lock().expect("throttle lock") = Throttle::default();
    }

    fn cookie(&self, token: &str, max_age_secs: i64) -> HeaderValue {
        let secure = if self.secure_cookie { "; Secure" } else { "" };
        HeaderValue::from_str(&format!(
            "{SESSION_COOKIE}={token}; Path=/; HttpOnly; SameSite=Strict; Max-Age={max_age_secs}{secure}"
        ))
        .expect("cookie is ASCII")
    }
}

pub async fn has_admin(pool: &SqlitePool) -> Result<bool, sqlx::Error> {
    let n: i64 = sqlx::query("SELECT count(*) FROM admin")
        .fetch_one(pool)
        .await?
        .get(0);
    Ok(n > 0)
}

#[derive(Debug, thiserror::Error)]
pub enum PasswordError {
    #[error("the password needs at least {MIN_PASSWORD_CHARS} characters")]
    TooShort,
    #[error("the password is too long")]
    TooLong,
    #[error("cannot hash the password: {0}")]
    Hash(String),
    #[error(transparent)]
    Db(#[from] sqlx::Error),
}

fn check_strength(password: &str) -> Result<(), PasswordError> {
    if password.chars().count() < MIN_PASSWORD_CHARS {
        return Err(PasswordError::TooShort);
    }
    if password.len() > MAX_PASSWORD_BYTES {
        return Err(PasswordError::TooLong);
    }
    Ok(())
}

async fn hash_password(password: String) -> Result<String, PasswordError> {
    tokio::task::spawn_blocking(move || {
        Argon2::default()
            .hash_password(password.as_bytes())
            .map(|h| h.to_string())
            .map_err(|e| PasswordError::Hash(e.to_string()))
    })
    .await
    .map_err(|e| PasswordError::Hash(e.to_string()))?
}

/// Sets the admin password, replacing any earlier one, and ends every
/// session.
pub async fn set_password(pool: &SqlitePool, password: &str) -> Result<(), PasswordError> {
    check_strength(password)?;
    let hash = hash_password(password.to_owned()).await?;
    let mut tx = crate::db::begin_write(pool).await?;
    sqlx::query(concat!(
        "INSERT INTO admin (id, password_hash) VALUES (1, ?1)
         ON CONFLICT (id) DO UPDATE SET password_hash = excluded.password_hash, updated_at = ",
        now!()
    ))
    .bind(hash)
    .execute(&mut *tx)
    .await?;
    sqlx::query("DELETE FROM session").execute(&mut *tx).await?;
    tx.commit().await?;
    Ok(())
}

async fn password_matches(pool: &SqlitePool, password: &str) -> Result<bool, sqlx::Error> {
    if password.len() > MAX_PASSWORD_BYTES {
        return Ok(false);
    }
    let stored: Option<String> = sqlx::query("SELECT password_hash FROM admin WHERE id = 1")
        .fetch_optional(pool)
        .await?
        .map(|r| r.get(0));
    let Some(stored) = stored else {
        return Ok(false);
    };
    let password = password.to_owned();
    let ok = tokio::task::spawn_blocking(move || {
        PasswordHash::new(&stored)
            .map(|parsed| {
                Argon2::default()
                    .verify_password(password.as_bytes(), &parsed)
                    .is_ok()
            })
            .unwrap_or(false)
    })
    .await
    .unwrap_or(false);
    Ok(ok)
}

/// A new login session. The token goes in the cookie; only its hash is
/// stored.
#[derive(Debug, Clone)]
pub struct NewSession {
    pub token: String,
    pub csrf_token: String,
}

pub async fn create_session(pool: &SqlitePool) -> Result<NewSession, sqlx::Error> {
    let token = random_hex(32);
    let csrf_token = random_hex(32);
    sqlx::query(
        "INSERT INTO session (token_hash, csrf_token, expires_at)
         VALUES (?1, ?2, strftime('%Y-%m-%dT%H:%M:%fZ', 'now', ?3))",
    )
    .bind(sha256_hex(&token))
    .bind(&csrf_token)
    .bind(format!("+{SESSION_DAYS} days"))
    .execute(pool)
    .await?;
    // Old sessions are cleared here rather than on a timer.
    sqlx::query(concat!("DELETE FROM session WHERE expires_at < ", now!()))
        .execute(pool)
        .await?;
    Ok(NewSession { token, csrf_token })
}

/// The session a request belongs to.
#[derive(Debug, Clone)]
pub struct Session {
    pub id: i64,
    pub csrf_token: String,
}

fn session_token(headers: &HeaderMap) -> Option<String> {
    headers
        .get_all(header::COOKIE)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(';'))
        .find_map(|pair| {
            let (name, value) = pair.trim().split_once('=')?;
            (name == SESSION_COOKIE).then(|| value.to_owned())
        })
}

async fn find_session(pool: &SqlitePool, headers: &HeaderMap) -> Option<Session> {
    let token = session_token(headers)?;
    if token.len() != 64 {
        return None;
    }
    let row = sqlx::query(concat!(
        "UPDATE session SET last_seen_at = ",
        now!(),
        " WHERE token_hash = ?1 AND expires_at > ",
        now!(),
        " RETURNING id, csrf_token"
    ))
    .bind(sha256_hex(&token))
    .fetch_optional(pool)
    .await
    .ok()??;
    Some(Session {
        id: row.get(0),
        csrf_token: row.get(1),
    })
}

fn changes_state(method: &Method) -> bool {
    !matches!(*method, Method::GET | Method::HEAD | Method::OPTIONS)
}

fn csrf_ok(session: &Session, headers: &HeaderMap) -> bool {
    headers
        .get(CSRF_HEADER)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| same_secret(v, &session.csrf_token))
}

#[derive(Debug, Serialize)]
struct ApiError {
    error: String,
}

/// A JSON error answer: `{"error": "..."}`.
pub fn error(status: StatusCode, error: impl Into<String>) -> Response {
    (
        status,
        Json(ApiError {
            error: error.into(),
        }),
    )
        .into_response()
}

fn too_many(wait: Duration) -> Response {
    let mut r = error(
        StatusCode::TOO_MANY_REQUESTS,
        "too many failed attempts; wait and try again",
    );
    r.headers_mut().insert(
        header::RETRY_AFTER,
        HeaderValue::from(wait.as_secs().max(1)),
    );
    r
}

/// Middleware: lets the request through only with a valid session, and,
/// for state-changing methods, a matching CSRF header.
pub async fn require_admin(
    State(state): State<AppState>,
    mut req: Request,
    next: Next,
) -> Response {
    let Some(session) = find_session(&state.pool, req.headers()).await else {
        return error(StatusCode::UNAUTHORIZED, "log in first");
    };
    if changes_state(req.method()) && !csrf_ok(&session, req.headers()) {
        return error(StatusCode::FORBIDDEN, "missing or wrong CSRF token");
    }
    req.extensions_mut().insert(session);
    next.run(req).await
}

#[derive(Debug, Serialize)]
pub struct Status {
    pub setup_required: bool,
    pub authenticated: bool,
    pub csrf_token: Option<String>,
}

async fn status(State(state): State<AppState>, headers: HeaderMap) -> Response {
    let setup_required = match has_admin(&state.pool).await {
        Ok(has) => !has,
        Err(e) => {
            tracing::error!("cannot read the admin account: {e}");
            return error(StatusCode::INTERNAL_SERVER_ERROR, "database error");
        }
    };
    let session = find_session(&state.pool, &headers).await;
    Json(Status {
        setup_required,
        authenticated: session.is_some(),
        csrf_token: session.map(|s| s.csrf_token),
    })
    .into_response()
}

#[derive(Debug, Serialize)]
struct LoggedIn {
    csrf_token: String,
}

fn logged_in(auth: &Auth, s: NewSession) -> Response {
    let mut r = Json(LoggedIn {
        csrf_token: s.csrf_token,
    })
    .into_response();
    r.headers_mut().insert(
        header::SET_COOKIE,
        auth.cookie(&s.token, SESSION_DAYS * 86_400),
    );
    r
}

#[derive(Deserialize)]
struct SetupRequest {
    setup_code: String,
    password: String,
}

async fn setup(State(state): State<AppState>, Json(body): Json<SetupRequest>) -> Response {
    let auth = &state.auth;
    if let Some(wait) = auth.wait() {
        return too_many(wait);
    }
    let expected = auth.setup_code.lock().expect("setup code lock").clone();
    let Some(expected) = expected else {
        return error(StatusCode::CONFLICT, "the admin password is already set");
    };
    if !same_secret(
        &normalize_code(&body.setup_code),
        &normalize_code(&expected),
    ) {
        auth.failed();
        return error(StatusCode::UNAUTHORIZED, "wrong setup code");
    }
    if let Err(e) = check_strength(&body.password) {
        return error(StatusCode::BAD_REQUEST, e.to_string());
    }
    if let Ok(true) = has_admin(&state.pool).await {
        return error(StatusCode::CONFLICT, "the admin password is already set");
    }
    if let Err(e) = set_password(&state.pool, &body.password).await {
        tracing::error!("cannot set the admin password: {e}");
        return error(StatusCode::INTERNAL_SERVER_ERROR, "cannot set the password");
    }
    *auth.setup_code.lock().expect("setup code lock") = None;
    auth.succeeded();
    tracing::info!("admin password set");
    match create_session(&state.pool).await {
        Ok(s) => logged_in(auth, s),
        Err(e) => {
            tracing::error!("cannot create a session: {e}");
            error(StatusCode::INTERNAL_SERVER_ERROR, "database error")
        }
    }
}

#[derive(Deserialize)]
struct LoginRequest {
    password: String,
}

async fn login(State(state): State<AppState>, Json(body): Json<LoginRequest>) -> Response {
    let auth = &state.auth;
    if let Some(wait) = auth.wait() {
        return too_many(wait);
    }
    match password_matches(&state.pool, &body.password).await {
        Ok(true) => {}
        Ok(false) => {
            auth.failed();
            tracing::warn!("failed admin login");
            return error(StatusCode::UNAUTHORIZED, "wrong password");
        }
        Err(e) => {
            tracing::error!("cannot check the password: {e}");
            return error(StatusCode::INTERNAL_SERVER_ERROR, "database error");
        }
    }
    auth.succeeded();
    match create_session(&state.pool).await {
        Ok(s) => logged_in(auth, s),
        Err(e) => {
            tracing::error!("cannot create a session: {e}");
            error(StatusCode::INTERNAL_SERVER_ERROR, "database error")
        }
    }
}

async fn logout(State(state): State<AppState>, headers: HeaderMap) -> Response {
    let Some(session) = find_session(&state.pool, &headers).await else {
        return error(StatusCode::UNAUTHORIZED, "log in first");
    };
    if !csrf_ok(&session, &headers) {
        return error(StatusCode::FORBIDDEN, "missing or wrong CSRF token");
    }
    if let Err(e) = sqlx::query("DELETE FROM session WHERE id = ?1")
        .bind(session.id)
        .execute(&state.pool)
        .await
    {
        tracing::error!("cannot end the session: {e}");
    }
    let mut r = StatusCode::NO_CONTENT.into_response();
    r.headers_mut()
        .insert(header::SET_COOKIE, state.auth.cookie("", 0));
    r
}

#[derive(Deserialize)]
struct PasswordChange {
    current_password: String,
    new_password: String,
}

async fn change_password(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(body): Json<PasswordChange>,
) -> Response {
    let auth = &state.auth;
    let Some(session) = find_session(&state.pool, &headers).await else {
        return error(StatusCode::UNAUTHORIZED, "log in first");
    };
    if !csrf_ok(&session, &headers) {
        return error(StatusCode::FORBIDDEN, "missing or wrong CSRF token");
    }
    if let Some(wait) = auth.wait() {
        return too_many(wait);
    }
    if !matches!(
        password_matches(&state.pool, &body.current_password).await,
        Ok(true)
    ) {
        auth.failed();
        return error(StatusCode::UNAUTHORIZED, "wrong password");
    }
    if let Err(e) = check_strength(&body.new_password) {
        return error(StatusCode::BAD_REQUEST, e.to_string());
    }
    // Ends every session, this one included, then starts a fresh one.
    if let Err(e) = set_password(&state.pool, &body.new_password).await {
        tracing::error!("cannot change the admin password: {e}");
        return error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "cannot change the password",
        );
    }
    auth.succeeded();
    tracing::info!("admin password changed; other sessions ended");
    match create_session(&state.pool).await {
        Ok(s) => logged_in(auth, s),
        Err(e) => {
            tracing::error!("cannot create a session: {e}");
            error(StatusCode::INTERNAL_SERVER_ERROR, "database error")
        }
    }
}

/// `/api/v1/auth/*`. These routes check sessions themselves.
pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/status", get(status))
        .route("/setup", post(setup))
        .route("/login", post(login))
        .route("/logout", post(logout))
        .route("/password", post(change_password))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn setup_codes_are_readable_and_normalize() {
        let code = new_setup_code();
        assert_eq!(code.len(), 24);
        assert_eq!(code.matches('-').count(), 4);
        assert!(!code.contains(['0', 'O', '1', 'I']));
        assert_eq!(
            normalize_code(&code.to_lowercase().replace('-', " ")),
            normalize_code(&code)
        );
    }

    #[test]
    fn throttle_starts_after_free_failures() {
        let auth = Auth::new(false);
        for _ in 0..FREE_FAILURES {
            auth.failed();
            assert!(auth.wait().is_none());
        }
        auth.failed();
        assert!(auth.wait().is_some());
        auth.succeeded();
        assert!(auth.wait().is_none());
    }

    #[test]
    fn cookies_are_parsed_from_any_position() {
        let mut h = HeaderMap::new();
        h.insert(
            header::COOKIE,
            format!("a=1; {SESSION_COOKIE}=abc; b=2").parse().unwrap(),
        );
        assert_eq!(session_token(&h).as_deref(), Some("abc"));
        assert!(same_secret("abc", "abc"));
        assert!(!same_secret("abc", "abd"));
        assert!(!same_secret("abc", "ab"));
    }

    #[tokio::test]
    async fn passwords_and_sessions() {
        let pool = crate::db::open_in_memory().await.unwrap();
        assert!(!has_admin(&pool).await.unwrap());
        assert!(matches!(
            set_password(&pool, "short").await,
            Err(PasswordError::TooShort)
        ));
        set_password(&pool, "correct horse battery").await.unwrap();
        assert!(
            password_matches(&pool, "correct horse battery")
                .await
                .unwrap()
        );
        assert!(
            !password_matches(&pool, "wrong horse battery")
                .await
                .unwrap()
        );

        let s = create_session(&pool).await.unwrap();
        let mut h = HeaderMap::new();
        h.insert(
            header::COOKIE,
            format!("{SESSION_COOKIE}={}", s.token).parse().unwrap(),
        );
        let found = find_session(&pool, &h).await.unwrap();
        assert_eq!(found.csrf_token, s.csrf_token);

        // A new password ends every session.
        set_password(&pool, "another long password").await.unwrap();
        assert!(find_session(&pool, &h).await.is_none());
    }
}
