#![recursion_limit = "256"]

mod ai_metadata;
mod ai_tagger;
mod api;
mod auth;
mod backup;
mod batch_share;
mod cache;
mod config;
mod db;
mod endpoints_admin;
mod endpoints_misc;
mod endpoints_tags;
mod interface_api;
mod login_rate_limiter;
mod maintenance;
#[allow(dead_code)] // media pipeline lands in P2; helpers are tested now
mod media;
mod models;
mod pages;
mod search;
mod sidecar_parsers;
mod tag_album_write;
mod update_source;
mod uploads;
mod url_import;
mod write;

use axum::http::header::SET_COOKIE;
use axum::{
    extract::{Query, State},
    http::{HeaderMap, HeaderValue},
    response::{IntoResponse, Response},
    routing::{get, post},
    Json, Router,
};
use config::{DbConfig, Settings};
use serde_json::{json, Value};
use sqlx::PgPool;
use std::sync::Arc;
use tokio::sync::RwLock;

pub struct AppState {
    pub(crate) settings: RwLock<Settings>,
    pub(crate) pool: Arc<RwLock<Option<PgPool>>>,
    pub(crate) web_dir: std::path::PathBuf,
    pub(crate) cache: Option<cache::Cache>,
    pub(crate) ai_tagger: Arc<ai_tagger::TaggerService>,
    pub(crate) login_limiter: Arc<login_rate_limiter::LoginRateLimiter>,
}

fn port() -> u16 {
    std::env::var("UVICORN_PORT")
        .ok()
        .or_else(|| std::env::var("APP_PORT").ok())
        .and_then(|p| p.parse().ok())
        .unwrap_or(8000)
}

async fn healthz(State(state): State<Arc<AppState>>) -> Json<Value> {
    let first_run = state.settings.read().await.is_first_run();
    Json(json!({"status": "ok", "first_run": first_run}))
}

async fn first_run(State(state): State<Arc<AppState>>) -> Json<Value> {
    Json(json!({"first_run": state.settings.read().await.is_first_run()}))
}

async fn onboarding(State(state): State<Arc<AppState>>, Json(payload): Json<Value>) -> Response {
    onboarding_inner(&state, payload).await
}

/// Security headers on every response, set only when absent. No HSTS
/// (request scheme is not reliably known behind proxies) and no CSP
/// default-src (templates rely on inline scripts).
async fn security_headers(
    req: axum::http::Request<axum::body::Body>,
    next: axum::middleware::Next,
) -> Response {
    let mut res = next.run(req).await;
    let headers = res.headers_mut();
    const SECURITY_HEADERS: [(&str, &str); 5] = [
        ("x-content-type-options", "nosniff"),
        ("referrer-policy", "same-origin"),
        ("x-frame-options", "SAMEORIGIN"),
        ("content-security-policy", "frame-ancestors 'self'"),
        (
            "permissions-policy",
            "camera=(), microphone=(), geolocation=()",
        ),
    ];
    for (name, value) in SECURITY_HEADERS {
        let name = axum::http::HeaderName::from_static(name);
        if !headers.contains_key(&name) {
            if let Ok(v) = axum::http::HeaderValue::from_str(value) {
                headers.insert(name, v);
            }
        }
    }
    res
}

/// Cache policy for served static assets: versioned URLs (`?v=…`) never
/// change, so they get a year of immutable caching; unversioned ones must
/// revalidate against the file server's ETag/Last-Modified.
async fn static_cache_headers(
    req: axum::http::Request<axum::body::Body>,
    next: axum::middleware::Next,
) -> Response {
    let is_static = req.uri().path().starts_with("/static/")
        || req.uri().path().starts_with("/data/themes/");
    let versioned = req
        .uri()
        .query()
        .map(|q| q.split('&').any(|p| p.split('=').next() == Some("v")))
        .unwrap_or(false);
    let mut res = next.run(req).await;
    let cacheable = matches!(
        res.status(),
        axum::http::StatusCode::OK | axum::http::StatusCode::NOT_MODIFIED
    );
    if is_static && cacheable {
        let value: &'static str = if versioned {
            "public, max-age=31536000, immutable"
        } else {
            "public, max-age=0, must-revalidate"
        };
        let _ = res.headers_mut().insert(
            axum::http::header::CACHE_CONTROL,
            HeaderValue::from_static(value),
        );
    }
    res
}

/// Whether an `Accept-Encoding` header allows gzip (including `*`, and
/// honouring `q=0` as a rejection).
fn accepts_gzip(value: &str) -> bool {
    value.split(',').any(|part| {
        let mut it = part.trim().split(';');
        let coding = it.next().unwrap_or("").trim();
        if coding != "gzip" && coding != "*" {
            return false;
        }
        let q = it
            .find_map(|p| p.trim().strip_prefix("q="))
            .and_then(|q| q.parse::<f32>().ok())
            .unwrap_or(1.0);
        q > 0.0
    })
}

/// Gzip text-like responses when the client accepts it. Only fully buffered,
/// exactly-sized bodies are compressed: streaming responses (SSE, media
/// downloads, range replies) have no exact size hint and pass through as-is.
async fn compress_response(
    req: axum::http::Request<axum::body::Body>,
    next: axum::middleware::Next,
) -> Response {
    use axum::body::HttpBody as _;

    let gzip_ok = req
        .headers()
        .get(axum::http::header::ACCEPT_ENCODING)
        .and_then(|v| v.to_str().ok())
        .map(accepts_gzip)
        .unwrap_or(false);
    let eligible_request = gzip_ok
        && req.method() == axum::http::Method::GET
        && !req.headers().contains_key(axum::http::header::RANGE);
    let res = next.run(req).await;
    if !eligible_request || res.status() != axum::http::StatusCode::OK {
        return res;
    }
    if res
        .headers()
        .contains_key(axum::http::header::CONTENT_ENCODING)
        || res
            .headers()
            .contains_key(axum::http::header::CONTENT_DISPOSITION)
    {
        return res;
    }
    let content_type = res
        .headers()
        .get(axum::http::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .map(|ct| ct.split(';').next().unwrap_or("").trim().to_ascii_lowercase())
        .unwrap_or_default();
    let compressible = !content_type.starts_with("text/event-stream")
        && (content_type.starts_with("text/")
            || matches!(
                content_type.as_str(),
                "application/json"
                    | "application/javascript"
                    | "application/xml"
                    | "image/svg+xml"
                    | "application/manifest+json"
            ));
    if !compressible {
        return res;
    }
    let len = res
        .body()
        .size_hint()
        .exact()
        .map(|n| n as usize)
        .or_else(|| {
            res.headers()
                .get(axum::http::header::CONTENT_LENGTH)
                .and_then(|v| v.to_str().ok())
                .and_then(|v| v.parse::<usize>().ok())
        });
    let Some(len) = len else {
        return res;
    };
    if !(512..=1024 * 1024).contains(&len) {
        return res;
    }
    let (mut parts, body) = res.into_parts();
    let bytes = match axum::body::to_bytes(body, len).await {
        Ok(b) => b,
        Err(e) => {
            tracing::warn!("response buffering for compression failed: {}", e);
            parts.status = axum::http::StatusCode::INTERNAL_SERVER_ERROR;
            return Response::from_parts(parts, axum::body::Body::empty());
        }
    };
    let bytes = std::sync::Arc::new(bytes);
    let to_compress = bytes.clone();
    let compressed = tokio::task::spawn_blocking(move || {
        use flate2::write::GzEncoder;
        use flate2::Compression;
        use std::io::Write;
        let mut enc = GzEncoder::new(
            Vec::with_capacity(to_compress.len() / 3),
            Compression::fast(),
        );
        enc.write_all(&to_compress[..]).ok()?;
        enc.finish().ok()
    })
    .await
    .ok()
    .flatten();
    let Some(compressed) = compressed else {
        return Response::from_parts(parts, axum::body::Body::from(bytes.as_ref().clone()));
    };
    let _ = parts.headers.insert(
        axum::http::header::CONTENT_ENCODING,
        HeaderValue::from_static("gzip"),
    );
    parts.headers.remove(axum::http::header::CONTENT_LENGTH);
    // The ETag identifies the uncompressed representation; drop it rather
    // than serve a mismatched validator, and advertise the encoding.
    parts.headers.remove(axum::http::header::ETAG);
    parts.headers.remove(axum::http::header::ACCEPT_RANGES);
    parts.headers.remove(axum::http::header::CONTENT_RANGE);
    let vary = parts
        .headers
        .get(axum::http::header::VARY)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_string();
    if !vary.to_ascii_lowercase().contains("accept-encoding") {
        let combined = if vary.is_empty() {
            "accept-encoding".to_string()
        } else {
            format!("{}, accept-encoding", vary)
        };
        if let Ok(v) = HeaderValue::from_str(&combined) {
            let _ = parts.headers.insert(axum::http::header::VARY, v);
        }
    }
    Response::from_parts(
        parts,
        axum::body::Body::from(axum::body::Bytes::from(compressed)),
    )
}

/// Per-response CSP nonce. Inline scripts in templates carry a
/// `__CSP_NONCE__` placeholder so cached HTML stays nonce-agnostic; it is
/// replaced here (before compression) and the matching policy is set on the
/// response. Inline event handler attributes are not permitted by this
/// policy, so the frontend attaches listeners instead.
async fn csp_nonce(
    req: axum::http::Request<axum::body::Body>,
    next: axum::middleware::Next,
) -> Response {
    let mut buf = [0u8; 16];
    let _ = getrandom::getrandom(&mut buf);
    let nonce: String = buf.iter().map(|b| format!("{b:02x}")).collect();
    let res = next.run(req).await;
    let is_html = res
        .headers()
        .get(axum::http::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .map(|v| v.starts_with("text/html"))
        .unwrap_or(false);
    if !is_html {
        return res;
    }
    let (mut parts, body) = res.into_parts();
    let Ok(bytes) = axum::body::to_bytes(body, 32 * 1024 * 1024).await else {
        return Response::from_parts(parts, axum::body::Body::empty());
    };
    let body = match String::from_utf8(bytes.to_vec()) {
        Ok(text) if text.contains("__CSP_NONCE__") => {
            axum::body::Body::from(text.replace("__CSP_NONCE__", &nonce))
        }
        _ => axum::body::Body::from(bytes),
    };
    let policy = format!(
        "default-src 'self'; script-src 'self' 'nonce-{nonce}'; \
         style-src 'self' 'unsafe-inline'; img-src 'self' data: blob:; \
         media-src 'self' blob:; font-src 'self' data:; connect-src 'self'; \
         object-src 'none'; base-uri 'self'; form-action 'self'; \
         frame-ancestors 'self'; worker-src 'self' blob:; manifest-src 'self'"
    );
    if let Ok(v) = HeaderValue::from_str(&policy) {
        parts.headers.insert(
            axum::http::HeaderName::from_static("content-security-policy"),
            v,
        );
    }
    parts.headers.remove(axum::http::header::CONTENT_LENGTH);
    Response::from_parts(parts, body)
}

/// Compatible subset of upstream onboarding: test DB connection, create
/// schema + admin, persist settings, flip first_run.
pub(crate) async fn onboarding_inner(state: &Arc<AppState>, payload: Value) -> Response {
    let username = payload
        .get("admin_username")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    let password = payload
        .get("admin_password")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    let app_name = payload
        .get("app_name")
        .and_then(Value::as_str)
        .map(str::to_string);
    if username.is_empty() || username.len() > 50 {
        return (
            axum::http::StatusCode::UNPROCESSABLE_ENTITY,
            Json(json!({"detail": "Admin username is required"})),
        )
            .into_response();
    }
    if password.len() < 6 || password.len() > 128 {
        return (
            axum::http::StatusCode::UNPROCESSABLE_ENTITY,
            Json(json!({"detail": "Admin password must be at least 6 characters"})),
        )
            .into_response();
    }

    // Hold the settings write lock across the first-run check, admin
    // creation, and settings save so concurrent onboarding attempts are
    // serialized: a loser re-checks is_first_run only after the winner has
    // persisted first_run=false, and is rejected.
    let mut settings = state.settings.write().await;
    if !settings.is_first_run() {
        return (
            axum::http::StatusCode::BAD_REQUEST,
            Json(json!({"detail": "Onboarding already completed"})),
        )
            .into_response();
    }
    let fallback = settings.database();
    let (db_cfg, redis_cfg) = (
        DbConfig::from_value_or(payload.get("database"), &fallback),
        payload
            .get("redis")
            .cloned()
            .unwrap_or_else(|| settings.redis_config()),
    );

    let pool = match db::connect(&db_cfg).await {
        Ok(p) => p,
        Err(e) => {
            tracing::error!("onboarding database connection failed: {}", e);
            return (axum::http::StatusCode::BAD_REQUEST, Json(json!({"detail": "Database connection failed. Please check your username and password."}))).into_response();
        }
    };
    if let Err(e) = db::run_migrations(&pool).await {
        tracing::error!("onboarding migrations failed: {}", e);
        return (
            axum::http::StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({"detail": "Database error during schema creation"})),
        )
            .into_response();
    }
    if let Err(e) = db::create_admin(&pool, &username, &password).await {
        tracing::error!("onboarding admin creation failed: {}", e);
        return (
            axum::http::StatusCode::BAD_REQUEST,
            Json(json!({"detail": "Username already exists in database"})),
        )
            .into_response();
    }

    let mut patch = json!({
        "database": db_cfg.to_json(),
        "redis": redis_cfg,
        "first_run": false,
    });
    if let Some(name) = app_name {
        patch["app_name"] = Value::String(name);
    }
    settings.save_settings(patch);
    drop(settings);
    *state.pool.write().await = Some(pool);
    Json(json!({"message_key": "notifications.admin.onboarding_completed"})).into_response()
}

fn cookie_header(
    name: &str,
    value: &str,
    max_age: i64,
    http_only: bool,
    secure: bool,
) -> HeaderValue {
    let mut s = format!(
        "{}={}; Max-Age={}; Path=/; SameSite=Lax",
        name, value, max_age
    );
    if http_only {
        s.push_str("; HttpOnly");
    }
    if secure {
        s.push_str("; Secure");
    }
    HeaderValue::from_str(&s).expect("cookie value is ascii")
}

/// Whether session cookies on this response should carry `Secure`: only
/// when the (trusted) front proxy reports HTTPS. `X-Forwarded-Proto` is
/// honoured only if trusted proxies are configured (same parsing the login
/// rate limiter uses), so a direct client cannot spoof its way into — or
/// out of — the flag. Used by login and mirrored by logout clearing.
pub(crate) fn secure_cookie_flag(state: &Arc<AppState>, headers: &HeaderMap) -> bool {
    if state.login_limiter.trusted_proxies().is_empty() {
        return false;
    }
    headers
        .get("x-forwarded-proto")
        .and_then(|v| v.to_str().ok())
        .map(|v| {
            v.split(',')
                .next()
                .unwrap_or("")
                .trim()
                .eq_ignore_ascii_case("https")
        })
        .unwrap_or(false)
}

/// POST /api/admin/login — upstream-compatible: returns bearer token and sets
/// `admin_token` (HttpOnly) + `admin_mode=true` cookies, 30-day Max-Age.
async fn login(
    State(state): State<Arc<AppState>>,
    axum::extract::ConnectInfo(peer): axum::extract::ConnectInfo<std::net::SocketAddr>,
    headers: HeaderMap,
    Json(credentials): Json<Value>,
) -> Response {
    if let Err(lockout) = state.login_limiter.check_request(&headers, Some(peer)) {
        return (
            axum::http::StatusCode::TOO_MANY_REQUESTS,
            Json(json!({"detail": lockout.detail()})),
        )
            .into_response();
    }
    let pool = state.pool.read().await.clone();
    let Some(pool) = pool else {
        return (
            axum::http::StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({"detail": "Database not initialized. Please complete onboarding first."})),
        )
            .into_response();
    };
    let username = credentials
        .get("username")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    let password = credentials
        .get("password")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    let stored = match db::find_user_password_hash(&pool, &username).await {
        Ok(s) => s,
        Err(e) => {
            tracing::error!("login lookup failed: {}", e);
            return (
                axum::http::StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({"detail": "Login failed"})),
            )
                .into_response();
        }
    };
    let Some(stored) = stored else {
        // Unknown username: burn one full PBKDF2 verification against a
        // fixed dummy hash so timing matches the wrong-password path.
        auth::verify_password_dummy_async(password.clone()).await;
        let remaining = state
            .login_limiter
            .record_failed_attempt_for_request(&headers, Some(peer));
        return (
            axum::http::StatusCode::UNAUTHORIZED,
            Json(json!({"detail": login_rate_limiter::invalid_credentials_detail(remaining)})),
        )
            .into_response();
    };
    if !auth::verify_password_async(password.clone(), stored.clone()).await {
        let remaining = state
            .login_limiter
            .record_failed_attempt_for_request(&headers, Some(peer));
        return (
            axum::http::StatusCode::UNAUTHORIZED,
            Json(json!({"detail": login_rate_limiter::invalid_credentials_detail(remaining)})),
        )
            .into_response();
    }
    state
        .login_limiter
        .clear_failed_attempts_for_request(&headers, Some(peer));
    // Transparent PBKDF2 upgrade: persist a v2 hash when the stored one is
    // legacy. Best-effort — a failed upgrade never blocks a valid login.
    if auth::password_hash_needs_upgrade(&stored) {
        let upgraded = auth::hash_password_async(password.clone()).await;
        if let Err(e) =
            sqlx::query("UPDATE blombooru_users SET password_hash = $1 WHERE username = $2")
                .bind(&upgraded)
                .bind(&username)
                .execute(&pool)
                .await
        {
            tracing::warn!(
                "password hash upgrade on login failed for {}: {}",
                username,
                e
            );
        }
    }
    let secret = state.settings.read().await.secret_key();
    let exp = auth::now_unix() + auth::ACCESS_TOKEN_EXPIRE_MINUTES * 60;
    let token_version: i64 = sqlx::query_as::<_, (i32,)>(
        "SELECT COALESCE(token_version, 0) FROM blombooru_users WHERE username = $1",
    )
    .bind(&username)
    .fetch_optional(&pool)
    .await
    .ok()
    .flatten()
    .map(|(v,)| i64::from(v))
    .unwrap_or(0);
    let token = auth::create_token_with_version(&username, &secret, exp, token_version);
    let secure = secure_cookie_flag(&state, &headers);
    let max_age = auth::ACCESS_TOKEN_EXPIRE_MINUTES * 60;
    let mut response = Json(json!({"access_token": token, "token_type": "bearer"})).into_response();
    let headers = response.headers_mut();
    headers.append(
        SET_COOKIE,
        cookie_header("admin_token", &token, max_age, true, secure),
    );
    headers.append(
        SET_COOKIE,
        cookie_header("admin_mode", "true", max_age, false, secure),
    );
    response
}

/// POST /api/admin/update-admin-password — upstream-compatible subset:
/// `{new_password}` → rotates the caller's password hash.
async fn update_admin_password(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Query(params): Query<std::collections::HashMap<String, String>>,
    Json(payload): Json<Value>,
) -> Response {
    let username = match crate::write::require_strict_admin(&state, &headers, &params).await {
        Ok(u) => u,
        Err(r) => return r,
    };
    let new_password = payload
        .get("new_password")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_string();
    if new_password.is_empty() {
        return (
            axum::http::StatusCode::BAD_REQUEST,
            Json(json!({"detail": "New password is required"})),
        )
            .into_response();
    }
    if new_password.len() < 6 {
        return (
            axum::http::StatusCode::BAD_REQUEST,
            Json(json!({"detail": "Password must be at least 6 characters"})),
        )
            .into_response();
    }
    if new_password.len() > 50 {
        return (
            axum::http::StatusCode::BAD_REQUEST,
            Json(json!({"detail": "Password is too long (max 50 characters)"})),
        )
            .into_response();
    }
    let pool = match state.pool.read().await.clone() {
        Some(p) => p,
        None => {
            return (
                axum::http::StatusCode::SERVICE_UNAVAILABLE,
                Json(json!({"detail": "Database not initialized."})),
            )
                .into_response()
        }
    };
    let hash = auth::hash_password_async(new_password.clone()).await;
    // Rotate the hash and bump token_version in one transaction: every
    // session JWT issued before this change (including the caller's) stops
    // validating at the gates, forcing a fresh login with the new password.
    let result: Result<(), sqlx::Error> = async {
        let mut tx = pool.begin().await?;
        sqlx::query(
            "UPDATE blombooru_users SET password_hash = $1, \
             token_version = COALESCE(token_version, 0) + 1 WHERE username = $2",
        )
        .bind(&hash)
        .bind(&username)
        .execute(&mut *tx)
        .await?;
        tx.commit().await
    }
    .await;
    match result {
        Ok(_) => {
            auth::invalidate_token_version_cache();
            tracing::info!("password updated for user: {}", username);
            Json(json!({"message_key": "notifications.admin.password_updated"})).into_response()
        }
        Err(e) => {
            tracing::error!("password update failed: {}", e);
            (
                axum::http::StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({"detail": "Failed to update password"})),
            )
                .into_response()
        }
    }
}

/// Logged-out password reset (no upstream equivalent; upstream uses a
/// host-side `pass_reset.py` script). Trust model mirrors that script: the
/// request endpoint writes a one-time token to `password-reset-token.txt`
/// in the data directory (0600) and only its SHA-256 hash is stored in the
/// DB (30-minute expiry, max 5 attempts). Redeeming requires reading that
/// file, i.e. server/host access — anonymous callers who only know a
/// username cannot take over the account.
const PASSWORD_RESET_TTL_MINUTES: i64 = 30;
const PASSWORD_RESET_MAX_ATTEMPTS: i32 = 5;
const PASSWORD_RESET_REQUESTED_MESSAGE: &str = "If an account with that username exists, a reset token has been written to password-reset-token.txt in the server data directory. Open that file on the server (on rootless Podman: podman exec blombooru-web cat /app/data/password-reset-token.txt), then enter the token in the reset form below before it expires (30 minutes).";
const PASSWORD_RESET_INVALID_MESSAGE: &str = "Invalid or expired reset token.";

async fn reset_token_file_path(state: &AppState) -> std::path::PathBuf {
    state
        .settings
        .read()
        .await
        .data_dir()
        .join("password-reset-token.txt")
}

fn remove_reset_token_file(path: &std::path::Path) {
    let _ = std::fs::remove_file(path);
}

fn write_reset_token_file(
    path: &std::path::Path,
    username: &str,
    token: &str,
) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    // Owner-only (0600) on unix, mirroring settings.json writes: the file
    // holds a live credential until it expires or is used.
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let mut f = opts.open(path)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = f.set_permissions(std::fs::Permissions::from_mode(0o600));
    }
    use std::io::Write;
    writeln!(f, "Blombooru-RS password reset token")?;
    writeln!(f, "Username: {username}")?;
    writeln!(f, "Token: {token}")?;
    writeln!(
        f,
        "Expires: 30 minutes after it was requested (server time)."
    )?;
    writeln!(
        f,
        "Enter the username and token on /forgot-password to set a new password, then delete this file."
    )?;
    writeln!(
        f,
        "If you cannot read this file directly, read it through the web container \\
         (e.g. docker compose exec web cat data/password-reset-token.txt, or \\
         podman exec blombooru-web cat /app/data/password-reset-token.txt)."
    )?;
    Ok(())
}

/// POST /api/admin/request-password-reset `{username}` — always returns the
/// same generic 200 so the endpoint does not reveal whether the account
/// exists. Issues a token (and writes the token file) only for a real user
/// with no unexpired token already pending.
async fn request_password_reset(
    State(state): State<Arc<AppState>>,
    axum::extract::ConnectInfo(peer): axum::extract::ConnectInfo<std::net::SocketAddr>,
    headers: HeaderMap,
    Json(payload): Json<Value>,
) -> Response {
    if let Err(lockout) = state.login_limiter.check_request(&headers, Some(peer)) {
        return (
            axum::http::StatusCode::TOO_MANY_REQUESTS,
            Json(json!({"detail": lockout.detail()})),
        )
            .into_response();
    }
    let generic = || Json(json!({"message": PASSWORD_RESET_REQUESTED_MESSAGE})).into_response();
    let username = payload
        .get("username")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .trim()
        .to_string();
    if username.is_empty() {
        return generic();
    }
    let pool = state.pool.read().await.clone();
    let Some(pool) = pool else {
        return generic();
    };
    let user_id: Option<(i32,)> =
        sqlx::query_as::<_, (i32,)>("SELECT id FROM blombooru_users WHERE username = $1")
            .bind(&username)
            .fetch_optional(&pool)
            .await
            .ok()
            .flatten();
    let Some((user_id,)) = user_id else {
        return generic();
    };
    let active: Option<(i32,)> = sqlx::query_as::<_, (i32,)>(
        "SELECT id FROM blombooru_password_reset_tokens \
         WHERE user_id = $1 AND expires_at > now() LIMIT 1",
    )
    .bind(user_id)
    .fetch_optional(&pool)
    .await
    .ok()
    .flatten();
    if active.is_some() {
        return generic();
    }
    let _ = sqlx::query("DELETE FROM blombooru_password_reset_tokens WHERE user_id = $1")
        .bind(user_id)
        .execute(&pool)
        .await;
    let token = auth::generate_reset_token();
    let token_hash = auth::hash_reset_token(&token);
    let expires_at = chrono::Utc::now() + chrono::Duration::minutes(PASSWORD_RESET_TTL_MINUTES);
    let inserted = sqlx::query(
        "INSERT INTO blombooru_password_reset_tokens (user_id, username, token_hash, expires_at) \
         VALUES ($1, $2, $3, $4)",
    )
    .bind(user_id)
    .bind(&username)
    .bind(&token_hash)
    .bind(expires_at)
    .execute(&pool)
    .await;
    if let Err(e) = inserted {
        tracing::error!("password reset token insert failed: {}", e);
        return generic();
    }
    let path = reset_token_file_path(&state).await;
    if let Err(e) = write_reset_token_file(&path, &username, &token) {
        tracing::error!("password reset token file write failed: {}", e);
        let _ = sqlx::query("DELETE FROM blombooru_password_reset_tokens WHERE user_id = $1")
            .bind(user_id)
            .execute(&pool)
            .await;
        return (
            axum::http::StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({"detail": "Failed to create reset token. Please try again."})),
        )
            .into_response();
    }
    tracing::info!("password reset token issued for user: {}", username);
    generic()
}

/// POST /api/admin/reset-password `{username, token, new_password}` —
/// redeem a token issued by the request endpoint. On success the password
/// hash is rotated and `token_version` bumped (revoking all sessions),
/// mirroring the logged-in change-password endpoint.
async fn reset_password(
    State(state): State<Arc<AppState>>,
    axum::extract::ConnectInfo(peer): axum::extract::ConnectInfo<std::net::SocketAddr>,
    headers: HeaderMap,
    Json(payload): Json<Value>,
) -> Response {
    if let Err(lockout) = state.login_limiter.check_request(&headers, Some(peer)) {
        return (
            axum::http::StatusCode::TOO_MANY_REQUESTS,
            Json(json!({"detail": lockout.detail()})),
        )
            .into_response();
    }
    let invalid = |state: &AppState, headers: &HeaderMap, peer: std::net::SocketAddr| {
        state
            .login_limiter
            .record_failed_attempt_for_request(headers, Some(peer));
        (
            axum::http::StatusCode::UNAUTHORIZED,
            Json(json!({"detail": PASSWORD_RESET_INVALID_MESSAGE})),
        )
            .into_response()
    };
    let username = payload
        .get("username")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .trim()
        .to_string();
    let token = payload
        .get("token")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .trim()
        .to_string();
    let new_password = payload
        .get("new_password")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .trim()
        .to_string();
    if new_password.len() < 6 {
        return (
            axum::http::StatusCode::BAD_REQUEST,
            Json(json!({"detail": "Password must be at least 6 characters"})),
        )
            .into_response();
    }
    if new_password.len() > 50 {
        return (
            axum::http::StatusCode::BAD_REQUEST,
            Json(json!({"detail": "Password is too long (max 50 characters)"})),
        )
            .into_response();
    }
    let pool = state.pool.read().await.clone();
    let Some(pool) = pool else {
        return (
            axum::http::StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({"detail": "Database not initialized."})),
        )
            .into_response();
    };
    let row: Option<(i32, String, i32, chrono::DateTime<chrono::Utc>)> =
        sqlx::query_as::<_, (i32, String, i32, chrono::DateTime<chrono::Utc>)>(
            "SELECT t.id, t.token_hash, t.attempts, t.expires_at \
             FROM blombooru_password_reset_tokens t \
             JOIN blombooru_users u ON u.id = t.user_id \
             WHERE u.username = $1 \
             ORDER BY t.created_at DESC LIMIT 1",
        )
        .bind(&username)
        .fetch_optional(&pool)
        .await
        .ok()
        .flatten();
    let Some((token_id, token_hash, attempts, expires_at)) = row else {
        return invalid(&state, &headers, peer);
    };
    if expires_at <= chrono::Utc::now() || attempts >= PASSWORD_RESET_MAX_ATTEMPTS {
        let _ = sqlx::query("DELETE FROM blombooru_password_reset_tokens WHERE id = $1")
            .bind(token_id)
            .execute(&pool)
            .await;
        remove_reset_token_file(&reset_token_file_path(&state).await);
        return invalid(&state, &headers, peer);
    }
    if !auth::verify_reset_token(&token, &token_hash) {
        if attempts + 1 >= PASSWORD_RESET_MAX_ATTEMPTS {
            let _ = sqlx::query("DELETE FROM blombooru_password_reset_tokens WHERE id = $1")
                .bind(token_id)
                .execute(&pool)
                .await;
            remove_reset_token_file(&reset_token_file_path(&state).await);
        } else {
            let _ = sqlx::query(
                "UPDATE blombooru_password_reset_tokens SET attempts = $1 WHERE id = $2",
            )
            .bind(attempts + 1)
            .bind(token_id)
            .execute(&pool)
            .await;
        }
        return invalid(&state, &headers, peer);
    }
    let hash = auth::hash_password_async(new_password.clone()).await;
    let result: Result<(), sqlx::Error> = async {
        let mut tx = pool.begin().await?;
        sqlx::query(
            "UPDATE blombooru_users SET password_hash = $1, \
             token_version = COALESCE(token_version, 0) + 1 WHERE username = $2",
        )
        .bind(&hash)
        .bind(&username)
        .execute(&mut *tx)
        .await?;
        sqlx::query(
            "DELETE FROM blombooru_password_reset_tokens WHERE user_id = \
             (SELECT id FROM blombooru_users WHERE username = $1)",
        )
        .bind(&username)
        .execute(&mut *tx)
        .await?;
        tx.commit().await
    }
    .await;
    match result {
        Ok(_) => {
            auth::invalidate_token_version_cache();
            state
                .login_limiter
                .clear_failed_attempts_for_request(&headers, Some(peer));
            remove_reset_token_file(&reset_token_file_path(&state).await);
            tracing::info!("password reset via token for user: {}", username);
            Json(json!({
                "message": "Password reset successful. You can now log in with your new password."
            }))
            .into_response()
        }
        Err(e) => {
            tracing::error!("password reset failed: {}", e);
            (
                axum::http::StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({"detail": "Failed to reset password"})),
            )
                .into_response()
        }
    }
}

/// POST /api/admin/logout — clears session cookies (upstream-compatible).
/// The clearing cookies mirror the login `Secure` decision so the browser
/// matches (and actually drops) the cookies it stored.
async fn logout(State(state): State<Arc<AppState>>, headers: HeaderMap) -> Response {
    let secure = secure_cookie_flag(&state, &headers);
    let mut response =
        Json(json!({"message_key": "notifications.admin.logged_out"})).into_response();
    let headers = response.headers_mut();
    headers.append(
        SET_COOKIE,
        cookie_header("admin_token", "", 0, true, secure),
    );
    headers.append(
        SET_COOKIE,
        cookie_header("admin_mode", "", 0, false, secure),
    );
    response
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::from_default_env())
        .init();

    let mut settings = Settings::load();
    settings.ensure_dirs();
    let base_dir = settings.base_dir.clone();
    tracing::info!("starting Blombooru (Rust) in {}", base_dir.display());

    let pool = db::init(&mut settings).await;
    let pool_arc = Arc::new(RwLock::new(pool));

    let cache_conn = if settings.redis_enabled() {
        match cache::Cache::connect(
            &settings.redis_host(),
            settings.redis_port(),
            settings.redis_db(),
            settings.redis_password().as_deref(),
        )
        .await
        {
            Some(c) => {
                tracing::info!("redis cache connected (with in-process L1)");
                Some(c)
            }
            None => {
                tracing::warn!(
                    "redis enabled but unreachable; continuing with in-process cache only"
                );
                Some(cache::Cache::local())
            }
        }
    } else {
        Some(cache::Cache::local())
    };
    uploads::spawn_cleanup(base_dir.clone());

    let web_dir = pages::resolve_web_dir();
    let custom_themes_dir = settings.data_dir().join("custom_themes");
    let state = Arc::new(AppState {
        settings: RwLock::new(settings),
        pool: pool_arc,
        web_dir: web_dir.clone(),
        cache: cache_conn,
        ai_tagger: Arc::new(ai_tagger::TaggerService::new()),
        login_limiter: Arc::new(login_rate_limiter::LoginRateLimiter::new()),
    });

    if state.pool.read().await.is_none() {
        // DB may simply not be ready yet (container start ordering, e.g. a
        // cold fresh install with Docker Compose/Quadlet): retry in the
        // background and sync the reinitialized settings (first_run/admin
        // bootstrap) back into the live state.
        let state_bg = state.clone();
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(std::time::Duration::from_millis(500)).await;
                if state_bg.pool.read().await.is_some() {
                    break; // onboarding handler connected meanwhile
                }
                let base = state_bg.settings.read().await.base_dir.clone();
                let mut s = Settings::load_at(base);
                if let Some(p) = db::init(&mut s).await {
                    let mut slot = state_bg.pool.write().await;
                    if slot.is_none() {
                        *slot = Some(p);
                        drop(slot);
                        *state_bg.settings.write().await = s;
                        tracing::info!("database connected on retry");
                    }
                    break;
                }
            }
        });
    }

    // Uploads/backups: axum's default 2MB body limit breaks multipart file
    // parsing for real files, so these admin-gated routes opt out (upstream
    // has no such limit).
    let uploads = Router::new()
        .route("/api/media", post(write::upload_media))
        .route("/api/media/", post(write::upload_media))
        .route("/api/admin/import/full", post(backup::import_full))
        .route(
            "/api/admin/onboarding/import",
            post(backup::onboarding_import),
        )
        .route(
            "/api/admin/import-tags-csv",
            post(tag_album_write::admin_import_tags_csv),
        )
        // Upload sessions (admin) + item file/thumbnail reads (upstream:
        // unauthenticated, preserved).
        .route("/api/uploads/sessions", post(uploads::session_create))
        .route(
            "/api/uploads/sessions/{id}",
            get(uploads::session_get).delete(uploads::session_delete),
        )
        .route(
            "/api/uploads/sessions/{id}/files",
            post(uploads::session_add_file),
        )
        .route(
            "/api/uploads/sessions/{id}/archive-files",
            post(uploads::session_add_archive_file),
        )
        .route(
            "/api/uploads/sessions/{id}/untracked-files",
            post(uploads::session_add_untracked),
        )
        .route(
            "/api/uploads/sessions/{id}/items/{item_id}/file",
            get(uploads::item_file),
        )
        .route(
            "/api/uploads/sessions/{id}/items/{item_id}/thumbnail",
            get(uploads::item_thumbnail),
        )
        .route(
            "/api/uploads/sessions/{id}/items/{item_id}/analyze",
            post(uploads::item_analyze),
        )
        .route(
            "/api/uploads/sessions/{id}/items/{item_id}",
            axum::routing::patch(uploads::item_patch).delete(uploads::item_delete),
        )
        .route(
            "/api/uploads/sessions/{id}/items/bulk-update",
            post(uploads::items_bulk_update),
        )
        .route(
            "/api/uploads/sessions/{id}/pending",
            get(uploads::session_pending),
        )
        .route(
            "/api/uploads/sessions/{id}/pending/tags/{tag_name}",
            axum::routing::patch(uploads::pending_tag_patch),
        )
        .route(
            "/api/uploads/sessions/{id}/pending/albums",
            axum::routing::patch(uploads::pending_album_patch),
        )
        .route(
            "/api/uploads/sessions/{id}/folder-mapping",
            post(uploads::folder_mapping),
        )
        .route(
            "/api/uploads/sessions/{id}/near-duplicates",
            get(uploads::session_near_duplicates),
        )
        .route(
            "/api/uploads/sessions/{id}/commit",
            post(uploads::session_commit),
        )
        // Chunked + archive uploads
        .route(
            "/api/media/archive-chunk",
            post(uploads::archive_chunk_upload),
        )
        .route("/api/media/extract-archive", post(uploads::extract_archive))
        .route(
            "/api/media/archive-file/{upload_id}/{file_id}",
            get(uploads::archive_file),
        )
        .route(
            "/api/media/archive-cleanup/{upload_id}",
            axum::routing::delete(uploads::archive_cleanup),
        )
        .route("/api/media/upload-chunk", post(uploads::media_chunk_upload))
        .route("/api/media/upload-finalize", post(uploads::upload_finalize))
        .route(
            "/api/media/{id}/update-file-finalize",
            post(update_source::update_file_finalize),
        )
        // AI tagger custom-model upload (multipart, large files).
        .route(
            "/api/ai-tagger/custom-models",
            post(interface_api::ai_tagger_custom_model_upload),
        )
        .route(
            "/api/admin/custom-background/upload",
            post(endpoints_admin::admin_custom_background_upload),
        )
        .route(
            "/api/admin/custom-themes/import",
            post(endpoints_admin::admin_custom_theme_import),
        )
        .layer(axum::extract::DefaultBodyLimit::disable());

    let app = Router::new()
        .merge(uploads)
        .merge(pages::page_routes())
        .nest_service(
            "/static",
            tower_http::services::ServeDir::new(web_dir.join("static")),
        )
        .nest_service(
            "/data/themes",
            tower_http::services::ServeDir::new(custom_themes_dir),
        )
        .route("/healthz", get(healthz))
        .route("/api/admin/first-run", get(first_run))
        .route("/api/admin/onboarding", post(onboarding))
        .route("/api/admin/login", post(login))
        .route(
            "/api/admin/request-password-reset",
            post(request_password_reset),
        )
        .route("/api/admin/reset-password", post(reset_password))
        .route("/api/admin/logout", post(logout))
        .route(
            "/api/admin/update-admin-password",
            post(update_admin_password),
        )
        .route(
            "/api/admin/settings",
            get(api::admin_settings)
                .patch(endpoints_admin::admin_settings_patch)
                .post(endpoints_admin::admin_settings_patch),
        )
        .route(
            "/api/admin/test-redis",
            post(endpoints_admin::admin_test_redis),
        )
        .route(
            "/api/admin/test-shared-tag-db",
            post(endpoints_admin::admin_test_shared_tag_db),
        )
        .route(
            "/api/admin/shared-tags/status",
            get(endpoints_admin::admin_shared_tags_status),
        )
        .route(
            "/api/admin/shared-tags/sync",
            post(endpoints_admin::admin_shared_tags_sync),
        )
        .route(
            "/api/admin/shared-tags/reconnect",
            post(endpoints_admin::admin_shared_tags_reconnect),
        )
        .route(
            "/api/system/update/check",
            get(endpoints_admin::system_update_check),
        )
        .route(
            "/api/system/update/perform",
            post(endpoints_admin::system_update_perform),
        )
        .route(
            "/api/acknowledgements",
            get(endpoints_admin::acknowledgements_get),
        )
        .route("/api/instance-info", get(api::instance_info))
        // P1 read path
        .route("/api/media", get(api::media_list))
        .route("/api/media/", get(api::media_list))
        .route(
            "/api/media/{id}",
            get(api::media_detail)
                .patch(write::patch_media)
                .delete(write::delete_media),
        )
        .route(
            "/api/media/{id}/update-from-source",
            axum::routing::patch(update_source::update_from_source),
        )
        .route("/api/media/{id}/file", get(api::media_file))
        .route("/api/media/{id}/thumbnail", get(api::media_thumbnail))
        .route("/api/media/{id}/preview", get(api::media_preview))
        .route(
            "/api/media/{id}/children/reorder",
            axum::routing::put(endpoints_misc::media_children_reorder_put)
                .delete(endpoints_misc::media_children_reorder_delete),
        )
        .route("/api/search", get(api::media_search))
        .route("/api/search/", get(api::media_search))
        .route("/api/search/random", get(endpoints_tags::search_random))
        .route(
            "/api/search/syntax-guide",
            get(endpoints_tags::search_syntax_guide),
        )
        .route(
            "/api/media/preview-description",
            post(endpoints_tags::preview_description),
        )
        .route(
            "/api/tags",
            get(api::tags_list_simple).post(endpoints_tags::create_tag),
        )
        .route(
            "/api/tags/",
            get(api::tags_list_simple).post(endpoints_tags::create_tag),
        )
        .route("/api/tags/list", get(api::tags_list_paginated))
        .route("/api/tags/list/", get(api::tags_list_paginated))
        .route("/api/tags/autocomplete", get(api::tags_autocomplete))
        .route("/api/tags/related", get(endpoints_tags::tags_related_query))
        .route(
            "/api/tags/search-related",
            get(endpoints_tags::search_related_tags),
        )
        .route(
            "/api/tags/batch-validate",
            post(endpoints_tags::batch_validate_tags),
        )
        .route(
            "/api/tags/batch-resolve-combined",
            post(endpoints_tags::batch_resolve_combined_tags),
        )
        .route(
            "/api/tags/{name}",
            get(api::tag_detail)
                .patch(endpoints_tags::tag_patch)
                .delete(endpoints_tags::tag_delete),
        )
        .route(
            "/api/tags/{name}/related",
            get(endpoints_tags::tag_related_by_name),
        )
        .route(
            "/api/albums",
            get(api::albums_list).post(tag_album_write::album_create),
        )
        .route(
            "/api/albums/",
            get(api::albums_list).post(tag_album_write::album_create),
        )
        .route(
            "/api/albums/{id}",
            get(api::album_detail)
                .put(tag_album_write::album_update)
                .delete(tag_album_write::album_delete),
        )
        .route(
            "/api/albums/{id}/media",
            post(tag_album_write::album_media_add).delete(tag_album_write::album_media_remove),
        )
        .route(
            "/api/albums/{id}/media/reorder",
            axum::routing::put(tag_album_write::album_media_reorder_put)
                .delete(tag_album_write::album_media_reorder_clear),
        )
        .route(
            "/api/albums/{id}/sub-albums/reorder",
            axum::routing::put(tag_album_write::album_sub_reorder_put)
                .delete(tag_album_write::album_sub_reorder_clear),
        )
        .route(
            "/api/albums/reorder",
            axum::routing::put(tag_album_write::albums_root_reorder_put)
                .delete(tag_album_write::albums_root_reorder_clear),
        )
        .route(
            "/api/albums/recalculate",
            post(tag_album_write::albums_recalculate),
        )
        .route("/api/albums/prune", post(tag_album_write::albums_prune))
        .route("/api/albums/{id}/contents", get(api::album_contents))
        // Danbooru v2 read compatibility
        .route(
            "/api/media/batch",
            get(batch_share::media_batch_get).post(batch_share::media_batch_post),
        )
        .route(
            "/api/media/batch-metadata",
            post(batch_share::media_batch_metadata),
        )
        .route(
            "/api/media/batch-scan-dates",
            post(batch_share::media_batch_scan_dates),
        )
        .route(
            "/api/media/bulk-update-tags",
            post(batch_share::bulk_update_tags),
        )
        .route(
            "/api/media/bulk-update-ratings",
            post(batch_share::bulk_update_ratings),
        )
        .route(
            "/api/media/bulk-update-metadata",
            post(batch_share::bulk_update_metadata),
        )
        .route(
            "/api/media/{id}/share",
            post(batch_share::share_create).delete(batch_share::share_delete),
        )
        .route(
            "/api/media/{id}/share-settings",
            axum::routing::patch(batch_share::share_settings_patch),
        )
        .route("/api/shared/{uuid}", get(batch_share::shared_get))
        .route("/api/shared/{uuid}/file", get(batch_share::shared_file))
        .route(
            "/api/shared/{uuid}/thumbnail",
            get(batch_share::shared_thumbnail),
        )
        .route(
            "/api/shared/{uuid}/metadata",
            get(batch_share::shared_metadata),
        )
        .route("/api/shared/{uuid}/status", get(batch_share::shared_status))
        .route(
            "/api/media/url-import/fetch",
            post(url_import::url_import_fetch),
        )
        .route(
            "/api/media/url-import/proxy",
            get(url_import::url_import_proxy),
        )
        .route(
            "/api/media/url-import/import",
            post(endpoints_misc::url_import_import),
        )
        .route(
            "/api/booru-import/fetch",
            post(endpoints_misc::booru_import_fetch),
        )
        .route(
            "/api/booru-import/download",
            post(endpoints_misc::booru_import_download),
        )
        .route(
            "/api/booru-import/proxy-image",
            get(endpoints_misc::booru_import_proxy_image),
        )
        .route(
            "/api/admin/get-untracked-file-info",
            get(endpoints_misc::admin_untracked_file_info),
        )
        .route(
            "/api/admin/get-untracked-file",
            get(endpoints_misc::admin_untracked_file),
        )
        .route("/posts.json", get(api::danbooru_posts))
        .route("/posts/{id}", get(api::danbooru_post_single))
        .route("/tags.json", get(api::danbooru_tags))
        .route(
            "/explore/posts/popular.json",
            get(endpoints_misc::danbooru_posts_popular),
        )
        .route(
            "/explore/posts/viewed.json",
            get(endpoints_misc::danbooru_posts_viewed),
        )
        .route("/users.json", get(endpoints_misc::danbooru_users_list))
        .route(
            "/users/{id}",
            get(endpoints_misc::danbooru_user_single).patch(endpoints_misc::danbooru_user_patch),
        )
        .route("/profile.json", get(endpoints_misc::danbooru_profile))
        .route(
            "/autocomplete.json",
            get(endpoints_misc::danbooru_autocomplete),
        )
        .route(
            "/related_tag.json",
            get(endpoints_misc::danbooru_related_tag),
        )
        .route("/artists.json", get(endpoints_misc::danbooru_artists_list))
        .route("/artists/{id}", get(endpoints_misc::danbooru_artist_single))
        .route("/pools.json", get(endpoints_misc::danbooru_pools_list))
        .route("/pools/{id}", get(endpoints_misc::danbooru_pool_single))
        .route(
            "/counts/posts.json",
            get(endpoints_misc::danbooru_counts_posts),
        )
        .route(
            "/post_versions.json",
            get(endpoints_misc::danbooru_empty_stub),
        )
        .route("/post_votes.json", get(endpoints_misc::danbooru_empty_stub))
        .route(
            "/posts/{id}/favorites.json",
            get(endpoints_misc::danbooru_empty_stub),
        )
        .route(
            "/forum_topics.json",
            get(endpoints_misc::danbooru_empty_stub),
        )
        .route(
            "/artist_commentaries.json",
            get(endpoints_misc::danbooru_empty_stub),
        )
        .route("/comments.json", get(endpoints_misc::danbooru_empty_stub))
        .route(
            "/explore/posts/searches.json",
            get(endpoints_misc::danbooru_empty_stub),
        )
        .route(
            "/wiki_pages/{name}",
            get(endpoints_misc::danbooru_wiki_stub),
        )
        .route("/dmails.json", get(endpoints_misc::danbooru_empty_stub))
        .route(
            "/user_name_change_requests.json",
            get(endpoints_misc::danbooru_empty_stub),
        )
        .route(
            "/favorite_groups.json",
            get(endpoints_misc::danbooru_empty_stub),
        )
        // Interface-support endpoints (admin panel + page-load calls)
        .route(
            "/api/search/qualifier-autocomplete",
            get(interface_api::qualifier_autocomplete),
        )
        .route("/api/changelog", get(interface_api::changelog_get))
        .route(
            "/api/changelog/acknowledge",
            post(interface_api::changelog_acknowledge),
        )
        .route(
            "/api/ai-tagger/jobs",
            get(interface_api::ai_tagger_jobs_list),
        )
        .route(
            "/api/ai-tagger/settings",
            get(interface_api::ai_tagger_settings_get)
                .put(interface_api::ai_tagger_settings_update)
                .post(interface_api::ai_tagger_settings_update),
        )
        .route("/api/ai-tagger/load", post(interface_api::ai_tagger_load))
        .route("/api/ai-tagger/test", post(interface_api::ai_tagger_test))
        .route(
            "/api/ai-tagger/predict/{media_id}",
            post(interface_api::ai_tagger_predict),
        )
        .route(
            "/api/ai-tagger/predict-batch",
            post(interface_api::ai_tagger_predict_batch),
        )
        .route(
            "/api/ai-tagger/predict-stream",
            post(interface_api::ai_tagger_predict_stream),
        )
        .route(
            "/api/ai-tagger/external/test-connection",
            post(interface_api::ai_tagger_external_test_connection),
        )
        .route(
            "/api/ai-tagger/model/{model_name}",
            axum::routing::delete(interface_api::ai_tagger_model_delete),
        )
        .route(
            "/api/ai-tagger/download/{model_name}",
            post(interface_api::ai_tagger_download),
        )
        .route(
            "/api/ai-tagger/download/{model_name}/cancel",
            post(interface_api::ai_tagger_download_cancel),
        )
        .route(
            "/api/ai-tagger/cancel-download",
            post(interface_api::ai_tagger_cancel_downloads),
        )
        .route(
            "/api/ai-tagger/jobs",
            post(interface_api::ai_tagger_job_create),
        )
        .route(
            "/api/ai-tagger/jobs/promote/{stream_id}",
            post(interface_api::ai_tagger_job_promote),
        )
        .route(
            "/api/ai-tagger/jobs/{job_id}",
            get(interface_api::ai_tagger_job_get).delete(interface_api::ai_tagger_job_delete),
        )
        .route(
            "/api/ai-tagger/jobs/{job_id}/results",
            get(interface_api::ai_tagger_job_results),
        )
        .route(
            "/api/ai-tagger/jobs/{job_id}/cancel",
            post(interface_api::ai_tagger_job_cancel),
        )
        .route(
            "/api/ai-tagger/jobs/{job_id}/resume",
            post(interface_api::ai_tagger_job_resume),
        )
        .route(
            "/api/ai-tagger/jobs/{job_id}/dismiss-banner",
            post(interface_api::ai_tagger_job_dismiss_banner),
        )
        .route(
            "/api/ai-tagger/status",
            get(interface_api::ai_tagger_status),
        )
        .route(
            "/api/ai-tagger/cuda-runtime",
            get(interface_api::ai_tagger_cuda_runtime_get)
                .delete(interface_api::ai_tagger_cuda_runtime_delete),
        )
        .route(
            "/api/ai-tagger/cuda-runtime/download",
            post(interface_api::ai_tagger_cuda_runtime_download),
        )
        .route(
            "/api/ai-tagger/cuda-runtime/cancel",
            post(interface_api::ai_tagger_cuda_runtime_cancel),
        )
        .route(
            "/api/ai-tagger/models",
            get(interface_api::ai_tagger_models),
        )
        .route(
            "/api/ai-tagger/model-status/{model_name}",
            get(interface_api::ai_tagger_model_status),
        )
        .route("/api/albums/tree", get(interface_api::albums_tree))
        .route("/api/albums/stats", get(interface_api::albums_stats))
        .route(
            "/api/albums/autocomplete",
            get(interface_api::albums_autocomplete),
        )
        .route(
            "/api/albums/{id}/parents",
            get(interface_api::album_parents),
        )
        .route("/api/albums/{id}/tags", get(interface_api::album_tags))
        .route(
            "/api/albums/{id}/children",
            get(interface_api::album_children),
        )
        .route(
            "/api/media/{id}/adjacent",
            get(interface_api::media_adjacent),
        )
        .route(
            "/api/media/{id}/album-context",
            get(interface_api::media_album_context),
        )
        .route("/api/media/{id}/albums", get(interface_api::media_albums))
        .route(
            "/api/media/{id}/metadata",
            get(interface_api::media_metadata),
        )
        .route("/api/media/{id}/related", get(interface_api::media_related))
        .route("/api/tags/suggested", get(interface_api::tags_suggested))
        .route(
            "/api/booru-config",
            get(interface_api::booru_config_list).post(interface_api::booru_config_upsert),
        )
        .route(
            "/api/booru-config/",
            get(interface_api::booru_config_list).post(interface_api::booru_config_upsert),
        )
        .route(
            "/api/booru-config/test-proxy",
            post(interface_api::booru_test_proxy),
        )
        .route(
            "/api/booru-config/{domain}",
            axum::routing::delete(interface_api::booru_config_delete),
        )
        .route(
            "/api/tag-implications",
            get(interface_api::tag_implications_list).post(endpoints_tags::create_implication),
        )
        .route(
            "/api/tag-implications/",
            get(interface_api::tag_implications_list).post(endpoints_tags::create_implication),
        )
        .route(
            "/api/tag-implications/expand",
            post(endpoints_tags::expand_implications),
        )
        .route(
            "/api/tag-implications/simulate-apply-all",
            post(endpoints_tags::simulate_apply_all),
        )
        .route(
            "/api/tag-implications/backfill-implied-tags",
            post(endpoints_tags::backfill_implied_tags),
        )
        .route(
            "/api/tag-implications/{id}",
            axum::routing::put(endpoints_tags::update_implication)
                .delete(endpoints_tags::delete_implication),
        )
        .route(
            "/api/admin/media-stats",
            get(interface_api::admin_media_stats),
        )
        .route("/api/admin/tag-stats", get(interface_api::admin_tag_stats))
        .route("/api/admin/stats", get(interface_api::admin_stats))
        .route(
            "/api/admin/near-duplicates",
            get(interface_api::near_duplicates_get).put(endpoints_admin::admin_near_duplicates_put),
        )
        .route("/api/admin/themes", get(interface_api::admin_themes))
        .route(
            "/api/admin/builtin-themes",
            get(interface_api::admin_builtin_themes),
        )
        .route(
            "/api/admin/custom-themes",
            get(interface_api::admin_custom_themes)
                .post(endpoints_admin::admin_custom_theme_create),
        )
        .route(
            "/api/admin/custom-themes/{theme_id}",
            axum::routing::put(endpoints_admin::admin_custom_theme_update)
                .delete(endpoints_admin::admin_custom_theme_delete),
        )
        .route(
            "/api/admin/custom-themes/{theme_id}/export",
            get(endpoints_admin::admin_custom_theme_export),
        )
        .route("/api/admin/languages", get(interface_api::admin_languages))
        .route(
            "/api/admin/translations",
            get(interface_api::admin_translations),
        )
        .route(
            "/api/admin/maintenance/status",
            get(interface_api::maintenance_status_all),
        )
        .route(
            "/api/admin/maintenance/status/{job}",
            get(interface_api::maintenance_status_one),
        )
        .route(
            "/api/admin/api-keys",
            get(interface_api::admin_api_keys_list).post(interface_api::admin_api_keys_create),
        )
        .route(
            "/api/admin/api-keys/{id}",
            axum::routing::patch(interface_api::admin_api_keys_patch)
                .delete(interface_api::admin_api_keys_delete),
        )
        .route(
            "/api/admin/keybindings",
            get(interface_api::admin_keybindings_get).put(interface_api::admin_keybindings_put),
        )
        .route(
            "/api/admin/keybindings/reset",
            post(interface_api::admin_keybindings_reset),
        )
        .route("/api/admin/scan-media", post(maintenance::scan_media))
        .route(
            "/api/admin/generate-missing-thumbnails",
            post(maintenance::generate_missing_thumbnails),
        )
        .route(
            "/api/admin/regenerate-all-thumbnails",
            post(maintenance::regenerate_all_thumbnails),
        )
        .route("/api/admin/relink-media", post(maintenance::relink_media))
        .route(
            "/api/admin/transcode-media",
            post(maintenance::transcode_media),
        )
        .route(
            "/api/admin/transcode-media/status",
            get(maintenance::transcode_media_status),
        )
        .route(
            "/api/admin/near-duplicates/backfill",
            post(maintenance::near_duplicates_backfill),
        )
        .route(
            "/api/admin/toggle-admin-mode",
            post(maintenance::toggle_admin_mode),
        )
        .route(
            "/api/admin/update-admin-username",
            post(maintenance::update_admin_username),
        )
        .route(
            "/api/admin/tags/{id}",
            get(tag_album_write::admin_tag_get)
                .put(tag_album_write::admin_tag_put)
                .delete(tag_album_write::admin_tag_delete),
        )
        .route(
            "/api/admin/tags/{id}/merge-into",
            post(tag_album_write::admin_tag_merge),
        )
        .route(
            "/api/admin/tags/bulk-category",
            post(tag_album_write::admin_tags_bulk_category),
        )
        .route(
            "/api/admin/tags/bulk-rating",
            post(tag_album_write::admin_tags_bulk_rating),
        )
        .route(
            "/api/admin/bulk-create-tags",
            post(tag_album_write::admin_bulk_create_tags),
        )
        .route(
            "/api/admin/clear-tags",
            axum::routing::delete(tag_album_write::admin_clear_tags),
        )
        .route(
            "/api/admin/search-tags",
            get(tag_album_write::admin_search_tags),
        )
        .route(
            "/api/admin/check-alias",
            get(tag_album_write::admin_check_alias),
        )
        .route(
            "/api/admin/cleanup-aliased-tags",
            post(tag_album_write::admin_cleanup_aliased_tags),
        )
        .route(
            "/api/admin/simulate-apply-aliases",
            post(tag_album_write::simulate_apply_aliases),
        )
        .route(
            "/api/admin/simulate-apply-tag-ratings",
            post(tag_album_write::simulate_apply_tag_ratings),
        )
        .route("/api/admin/backup/tags", get(backup::backup_tags))
        .route("/api/admin/backup/media", get(backup::backup_media))
        .route("/api/admin/backup/full", get(backup::backup_full))
        .route("/api/admin/cache-stats", get(interface_api::cache_stats))
        .route("/api/admin/clear-cache", post(interface_api::clear_cache))
        .route(
            "/api/custom-background/file",
            get(interface_api::custom_background_file),
        )
        .route(
            "/api/admin/custom-background/file",
            get(interface_api::custom_background_file),
        )
        .fallback(pages::not_found_page)
        .layer(axum::middleware::from_fn(csp_nonce))
        .layer(axum::middleware::from_fn(compress_response))
        .layer(axum::middleware::from_fn(static_cache_headers))
        .layer(axum::middleware::from_fn(security_headers))
        .with_state(state);

    let addr = format!("0.0.0.0:{}", port());
    let listener = tokio::net::TcpListener::bind(&addr).await?;
    tracing::info!("listening on {}", addr);
    axum::serve(
        listener,
        app.into_make_service_with_connect_info::<std::net::SocketAddr>(),
    )
    .await?;
    Ok(())
}
