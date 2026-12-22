//! URL import (P3 subset): `POST /api/media/url-import/fetch` (plain-file
//! probe + booru post detection/parsing for Danbooru, Gelbooru, Philomena,
//! Szurubooru, Shimmie2 and Blombooru instances) and
//! `GET /api/media/url-import/proxy` (streaming media proxy). SSRF
//! validation, redirect handling, error keys and response shapes mirror
//! upstream `utils/url_fetch.py`, `utils/url_security.py` and
//! `services/booru/*`.

use crate::api::pool;
use crate::backup::serve_temp_file;
use crate::AppState;
use axum::extract::{Query, State};
use axum::http::{header, HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use chrono::{DateTime, TimeZone, Utc};
use serde_json::{json, Value};
use sqlx::PgPool;
use std::collections::{HashMap, HashSet};
use std::io::Write;
use std::net::IpAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

const UA_IMPORT: &str = "Blombooru/1.0 (url-import)";
const UA_BOORU: &str = "Blombooru/1.0 (booru-import)";
const K_INVALID_URL: &str = "admin.media_management.url_import.error_invalid_url";
const K_SSRF: &str = "admin.media_management.url_import.error_ssrf_blocked";
const K_ACCESS_DENIED: &str = "admin.media_management.url_import.error_access_denied";
const K_NOT_FOUND: &str = "admin.media_management.url_import.error_not_found";
const K_UNSUPPORTED: &str = "admin.media_management.url_import.error_unsupported_type";
const K_TIMEOUT: &str = "admin.media_management.url_import.error_timeout";
const K_CONNECTION: &str = "admin.media_management.url_import.error_connection";

#[derive(Debug)]
pub(crate) struct FetchError {
    pub status: StatusCode,
    pub detail: String,
}

fn fe(status: StatusCode, detail: &str) -> FetchError {
    FetchError {
        status,
        detail: detail.to_string(),
    }
}

fn err_response(e: &FetchError) -> Response {
    (e.status, Json(json!({"detail": e.detail}))).into_response()
}

async fn admin(
    state: &Arc<AppState>,
    headers: &HeaderMap,
    params: &HashMap<String, String>,
) -> Result<String, Response> {
    crate::write::require_write_admin(state, headers, params).await
}

// ---------------------------------------------------------------------------
// SSRF + URL helpers
// ---------------------------------------------------------------------------

fn ip_is_global(ip: &IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => {
            let o = v4.octets();
            if o[0] == 0 || o[0] == 127 || o[0] >= 240 {
                return false;
            }
            if o[0] == 10 {
                return false;
            }
            if o[0] == 172 && (16..=31).contains(&o[1]) {
                return false;
            }
            if o[0] == 192 && o[1] == 168 {
                return false;
            }
            if o[0] == 169 && o[1] == 254 {
                return false;
            }
            if o[0] == 100 && (64..=127).contains(&o[1]) {
                return false; // CGNAT shared space (Python is_global=False)
            }
            if o[0] == 192 && o[1] == 0 && o[2] == 0 {
                return false; // 192.0.0.0/24
            }
            if o[0] == 198 && (o[1] == 18 || o[1] == 19) {
                return false; // benchmarking
            }
            if o[0] == 198 && o[1] == 51 && o[2] == 100 {
                return false; // TEST-NET-2
            }
            if o[0] == 203 && o[1] == 0 && o[2] == 113 {
                return false; // TEST-NET-3
            }
            if o[0] >= 224 {
                return false; // multicast + reserved handled above
            }
            true
        }
        IpAddr::V6(v6) => {
            if v6.is_loopback() || v6.is_unspecified() {
                return false;
            }
            let seg = v6.segments();
            if (seg[0] & 0xffc0) == 0xfe80 {
                return false; // link-local fe80::/10
            }
            if (seg[0] & 0xfe00) == 0xfc00 {
                return false; // unique local fc00::/7
            }
            if (seg[0] & 0xff00) == 0xff00 {
                return false; // multicast
            }
            if seg[0] == 0x2001 && seg[1] == 0x0db8 {
                return false; // documentation
            }
            if seg[0] == 0
                && seg[1] == 0
                && seg[2] == 0
                && seg[3] == 0
                && seg[4] == 0
                && seg[5] == 0xffff
            {
                // IPv4-mapped: judge the embedded v4.
                let v4 = std::net::Ipv4Addr::new(
                    (seg[6] >> 8) as u8,
                    seg[6] as u8,
                    (seg[7] >> 8) as u8,
                    seg[7] as u8,
                );
                return ip_is_global(&IpAddr::V4(v4));
            }
            if seg[0] == 0 && seg[1] == 0 && seg[2] == 0 && seg[3] == 0 && seg[4] == 0 {
                return false; // ::/96-ish reserved (covers ::ffff:0:0/96 handled above poorly) - be safe
            }
            true
        }
    }
}

async fn ssrf_validate(url: &reqwest::Url, allow_dns_failure: bool) -> Result<(), FetchError> {
    match url.scheme() {
        "http" | "https" => {}
        _ => return Err(fe(StatusCode::BAD_REQUEST, K_INVALID_URL)),
    }
    let Some(host) = url.host_str() else {
        return Err(fe(StatusCode::BAD_REQUEST, K_INVALID_URL));
    };
    let host = host.to_lowercase();
    // `Url::host_str()` returns IPv6 literals wrapped in brackets (`[::1]`);
    // strip them before IP parsing / DNS lookup so classification is correct.
    let host = host
        .strip_prefix('[')
        .and_then(|h| h.strip_suffix(']'))
        .unwrap_or(&host);
    let port = url
        .port()
        .unwrap_or(if url.scheme() == "https" { 443 } else { 80 });
    // IP literal?
    let ips: Vec<IpAddr> = if let Ok(ip) = host.parse::<IpAddr>() {
        vec![ip]
    } else {
        match tokio::net::lookup_host((host, port)).await {
            Ok(iter) => iter.map(|sa| sa.ip()).collect(),
            Err(_) => {
                if allow_dns_failure {
                    return Ok(());
                }
                return Err(fe(StatusCode::BAD_REQUEST, K_INVALID_URL));
            }
        }
    };
    if ips.is_empty() {
        if allow_dns_failure {
            return Ok(());
        }
        return Err(fe(StatusCode::BAD_REQUEST, K_INVALID_URL));
    }
    if ips.iter().any(|ip| !ip_is_global(ip)) {
        return Err(fe(StatusCode::FORBIDDEN, K_SSRF));
    }
    Ok(())
}

pub(crate) fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out: Vec<u8> = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            let hex = std::str::from_utf8(&bytes[i + 1..i + 3]).unwrap_or("");
            if let Ok(n) = u8::from_str_radix(hex, 16) {
                out.push(n);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn origin_of(url: &reqwest::Url) -> String {
    match (url.host_str(), url.port()) {
        (Some(h), Some(p)) => format!("{}://{}:{}/", url.scheme(), h, p),
        (Some(h), None) => format!("{}://{}/", url.scheme(), h),
        _ => "/".into(),
    }
}

pub(crate) fn build_client(
    proxy_url: Option<&str>,
    connect_timeout: Duration,
    read_timeout: Duration,
) -> Result<reqwest::Client, FetchError> {
    let mut builder = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(connect_timeout)
        .timeout(read_timeout);
    if let Some(p) = proxy_url.filter(|s| !s.trim().is_empty()) {
        let proxy =
            reqwest::Proxy::all(p.trim()).map_err(|_| fe(StatusCode::BAD_GATEWAY, K_CONNECTION))?;
        builder = builder.proxy(proxy);
    } else {
        // Never inherit HTTP(S)_PROXY from the environment implicitly.
        builder = builder.no_proxy();
    }
    builder
        .build()
        .map_err(|_| fe(StatusCode::BAD_GATEWAY, K_CONNECTION))
}

fn map_reqwest_err(e: &reqwest::Error) -> FetchError {
    if e.is_timeout() {
        fe(StatusCode::GATEWAY_TIMEOUT, K_TIMEOUT)
    } else if e.is_connect() {
        fe(StatusCode::BAD_GATEWAY, K_CONNECTION)
    } else {
        fe(
            StatusCode::BAD_GATEWAY,
            &format!("admin.media_management.url_import.error_request:::{}", e),
        )
    }
}

fn map_status(status: reqwest::StatusCode) -> FetchError {
    match status.as_u16() {
        403 => fe(StatusCode::FORBIDDEN, K_ACCESS_DENIED),
        404 => fe(StatusCode::NOT_FOUND, K_NOT_FOUND),
        other => fe(
            StatusCode::BAD_GATEWAY,
            &format!("admin.media_management.url_import.error_http:::{}", other),
        ),
    }
}

/// Send with manual redirect handling + per-hop SSRF validation.
/// Returns (response, final_url). `set_referer` mirrors upstream
/// (Referer = current hop origin).
async fn send_manual(
    client: &reqwest::Client,
    mut method: reqwest::Method,
    url_str: &str,
    extra_headers: &[(String, String)],
    set_referer: bool,
    allow_dns_failure: bool,
) -> Result<(reqwest::Response, reqwest::Url), FetchError> {
    let mut current =
        reqwest::Url::parse(url_str).map_err(|_| fe(StatusCode::BAD_REQUEST, K_INVALID_URL))?;
    for hop in 0..=10 {
        ssrf_validate(&current, allow_dns_failure).await?;
        let mut req = client.request(method.clone(), current.clone());
        for (k, v) in extra_headers {
            req = req.header(k.as_str(), v.as_str());
        }
        if set_referer {
            req = req.header("Referer", origin_of(&current));
        }
        let resp = req.send().await.map_err(|e| map_reqwest_err(&e))?;
        let status = resp.status();
        if [301, 302, 303, 307, 308].contains(&status.as_u16()) {
            if hop == 10 {
                return Err(fe(
                    StatusCode::BAD_REQUEST,
                    "admin.media_management.url_import.error_request:::Too many redirects",
                ));
            }
            let Some(loc) = resp
                .headers()
                .get(reqwest::header::LOCATION)
                .and_then(|v| v.to_str().ok())
            else {
                return Err(fe(StatusCode::BAD_REQUEST, K_INVALID_URL));
            };
            let next = current
                .join(loc)
                .map_err(|_| fe(StatusCode::BAD_REQUEST, K_INVALID_URL))?;
            if status.as_u16() == 303 && method != reqwest::Method::HEAD {
                method = reqwest::Method::GET;
            }
            current = next;
            continue;
        }
        return Ok((resp, current));
    }
    Err(fe(
        StatusCode::BAD_REQUEST,
        "admin.media_management.url_import.error_request:::Too many redirects",
    ))
}

fn header_str(headers: &reqwest::header::HeaderMap, name: &str) -> Option<String> {
    headers
        .get(name)
        .and_then(|v| v.to_str().ok())
        .map(|s| s.to_string())
}

fn filename_from_disposition(cd: &str) -> Option<String> {
    // filename*=charset''pct-encoded  >  filename="..."  >  filename=...
    for part in cd.split(';') {
        let part = part.trim();
        if let Some(rest) = part.to_ascii_lowercase().strip_prefix("filename*=") {
            let rest = &part[part.len() - rest.len()..];
            // RFC 5987: charset'lang'percent-encoded — value is after last '
            let encoded = rest.rsplit('\'').next().unwrap_or(rest);
            let decoded = percent_decode(encoded);
            if !decoded.is_empty() {
                return Some(decoded);
            }
        }
    }
    for part in cd.split(';') {
        let part = part.trim();
        let lower = part.to_ascii_lowercase();
        if let Some(rest) = lower.strip_prefix("filename=") {
            let raw = &part[part.len() - rest.len()..];
            let raw = raw.trim().trim_matches('"');
            if !raw.is_empty() {
                return Some(raw.to_string());
            }
        }
    }
    None
}

fn filename_from_url(url: &reqwest::Url) -> Option<String> {
    let path = url.path();
    let base = path.rsplit('/').next()?;
    if base.is_empty() {
        return None;
    }
    let decoded = percent_decode(base);
    if decoded.is_empty() {
        None
    } else {
        Some(decoded)
    }
}

const IMAGE_EXTS: &[&str] = &[
    "jpg", "jpeg", "png", "gif", "webp", "avif", "jxl", "bmp", "tiff", "tif", "heic", "heif",
];
const VIDEO_EXTS: &[&str] = &["mp4", "webm", "m4v", "mov", "mkv", "avi"];
const IMAGE_MIMES: &[&str] = &[
    "image/jpeg",
    "image/png",
    "image/gif",
    "image/webp",
    "image/avif",
    "image/jxl",
    "image/bmp",
    "image/x-ms-bmp",
    "image/tiff",
    "image/heic",
    "image/heif",
];
const VIDEO_MIMES: &[&str] = &[
    "video/mp4",
    "video/webm",
    "video/quicktime",
    "video/x-matroska",
    "video/x-msvideo",
];

fn ext_of(name: &str) -> String {
    name.rsplit_once('.')
        .map(|(_, e)| e.to_lowercase())
        .unwrap_or_default()
}

fn is_media_content(content_type: &str, filename: &str) -> bool {
    let ext = ext_of(filename);
    IMAGE_MIMES.contains(&content_type)
        || VIDEO_MIMES.contains(&content_type)
        || IMAGE_EXTS.contains(&ext.as_str())
        || VIDEO_EXTS.contains(&ext.as_str())
}

pub(crate) fn guess_mime(filename: &str) -> &'static str {
    match ext_of(filename).as_str() {
        "jpg" | "jpeg" => "image/jpeg",
        "png" => "image/png",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "avif" => "image/avif",
        "bmp" => "image/bmp",
        "tif" | "tiff" => "image/tiff",
        "heic" => "image/heic",
        "heif" => "image/heif",
        "mp4" | "m4v" => "video/mp4",
        "webm" => "video/webm",
        "mov" => "video/quicktime",
        "mkv" => "video/x-matroska",
        "avi" => "video/x-msvideo",
        _ => "application/octet-stream",
    }
}

fn normalized_content_type(headers: &reqwest::header::HeaderMap, filename: &str) -> String {
    match header_str(headers, "content-type") {
        Some(ct) => {
            let base = ct.split(';').next().unwrap_or("").trim().to_lowercase();
            if base.is_empty() {
                guess_mime(filename).to_string()
            } else {
                base
            }
        }
        None => guess_mime(filename).to_string(),
    }
}

fn is_video_content(content_type: &str, filename: &str) -> bool {
    VIDEO_MIMES.contains(&content_type) || VIDEO_EXTS.contains(&ext_of(filename).as_str())
}

// ---------------------------------------------------------------------------
// Plain probe + proxy
// ---------------------------------------------------------------------------

async fn probe_media_url(proxy_url: Option<&str>, url_str: &str) -> Result<Value, FetchError> {
    let client = build_client(proxy_url, Duration::from_secs(5), Duration::from_secs(10))?;
    let allow_dns_fail = proxy_url.is_some();
    let (resp, final_url) = send_manual(
        &client,
        reqwest::Method::HEAD,
        url_str,
        &[("User-Agent".into(), UA_IMPORT.into())],
        true,
        allow_dns_fail,
    )
    .await?;
    let status = resp.status();
    let (headers, final_url) =
        if status == reqwest::StatusCode::METHOD_NOT_ALLOWED || status.as_u16() >= 500 {
            let (r2, u2) = send_manual(
                &client,
                reqwest::Method::GET,
                url_str,
                &[
                    ("User-Agent".into(), UA_IMPORT.into()),
                    ("Range".into(), "bytes=0-0".into()),
                ],
                true,
                allow_dns_fail,
            )
            .await?;
            let h = r2.headers().clone();
            (h, u2)
        } else {
            if status.as_u16() >= 400 {
                return Err(map_status(status));
            }
            (resp.headers().clone(), final_url)
        };
    let filename = header_str(&headers, "content-disposition")
        .and_then(|cd| filename_from_disposition(&cd))
        .or_else(|| filename_from_url(&final_url))
        .unwrap_or_else(|| "imported_media".into());
    let content_type = normalized_content_type(&headers, &filename);
    if !is_media_content(&content_type, &filename) {
        return Err(fe(StatusCode::BAD_REQUEST, K_UNSUPPORTED));
    }
    let file_size: Option<i64> = header_str(&headers, "content-length").and_then(|v| {
        let v = v.trim();
        if !v.is_empty() && v.chars().all(|c| c.is_ascii_digit()) {
            v.parse::<i64>().ok()
        } else {
            None
        }
    });
    Ok(json!({
        "is_booru_post": false,
        "file_url": final_url.to_string(),
        "filename": filename,
        "content_type": content_type,
        "file_size": file_size,
        "is_video": is_video_content(&content_type, &filename),
    }))
}

pub async fn url_import_fetch(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Query(params): Query<HashMap<String, String>>,
    Json(payload): Json<Value>,
) -> Response {
    if let Err(r) = admin(&state, &headers, &params).await {
        return r;
    }
    let pool = match pool(&state).await {
        Ok(p) => p,
        Err(r) => return r,
    };
    let url_str = payload
        .get("url")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_string();
    if url_str.is_empty() {
        return err_response(&fe(StatusCode::BAD_REQUEST, K_INVALID_URL));
    }
    let proxy_url = state.settings.read().await.booru_proxy_url();
    let parsed = match reqwest::Url::parse(&url_str) {
        Ok(u) => u,
        Err(_) => return err_response(&fe(StatusCode::BAD_REQUEST, K_INVALID_URL)),
    };
    if let Some(kind) = detect_booru(&parsed) {
        match fetch_booru_post(&pool, proxy_url.as_deref(), &parsed, kind).await {
            Ok(post) => {
                let enriched = enrich_booru_tags(&pool, &post.tags).await;
                return Json(json!({
                    "is_booru_post": true,
                    "id": post.id,
                    "tags": enriched,
                    "rating": post.rating,
                    "source": post.source,
                    "file_url": post.file_url,
                    "preview_url": post.preview_url,
                    "filename": post.filename,
                    "width": post.width,
                    "height": post.height,
                    "file_size": post.file_size,
                    "score": post.score,
                    "booru_url": post.booru_url,
                    "description": post.description,
                    "uploaded_at": post.uploaded_at,
                }))
                .into_response();
            }
            Err(berr) => {
                // Upstream cascade: retry the original URL as a plain probe.
                if let Ok(probe) = probe_media_url(proxy_url.as_deref(), &url_str).await {
                    return Json(probe).into_response();
                }
                return err_response(&berr.to_fetch_error());
            }
        }
    }
    match probe_media_url(proxy_url.as_deref(), &url_str).await {
        Ok(v) => Json(v).into_response(),
        Err(e) => err_response(&e),
    }
}

pub async fn url_import_proxy(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Query(params): Query<HashMap<String, String>>,
) -> Response {
    if let Err(r) = admin(&state, &headers, &params).await {
        return r;
    }
    if !params.contains_key("url") {
        return err_response(&fe(StatusCode::UNPROCESSABLE_ENTITY, K_INVALID_URL));
    }
    let Some(url_str) = params.get("url").filter(|s| !s.trim().is_empty()) else {
        return err_response(&fe(StatusCode::BAD_REQUEST, K_INVALID_URL));
    };
    let proxy_url = state.settings.read().await.booru_proxy_url();
    let client = match build_client(
        proxy_url.as_deref(),
        Duration::from_secs(10),
        Duration::from_secs(60),
    ) {
        Ok(c) => c,
        Err(e) => return err_response(&e),
    };
    let (mut resp, final_url) = match send_manual(
        &client,
        reqwest::Method::GET,
        url_str,
        &[("User-Agent".into(), UA_IMPORT.into())],
        true,
        proxy_url.is_some(),
    )
    .await
    {
        Ok(v) => v,
        Err(e) => return err_response(&e),
    };
    let status = resp.status();
    if status.as_u16() >= 400 {
        return err_response(&map_status(status));
    }
    let filename = header_str(resp.headers(), "content-disposition")
        .and_then(|cd| filename_from_disposition(&cd))
        .or_else(|| filename_from_url(&final_url))
        .unwrap_or_else(|| "imported_media".into());
    let content_type = normalized_content_type(resp.headers(), &filename);
    if !is_media_content(&content_type, &filename) {
        return err_response(&fe(StatusCode::BAD_REQUEST, K_UNSUPPORTED));
    }
    let tmp = std::env::temp_dir().join(format!(
        "blombooru-proxy-{}-{}.bin",
        std::process::id(),
        chrono::Utc::now().timestamp_millis()
    ));
    let mut out = match std::fs::File::create(&tmp) {
        Ok(f) => f,
        Err(_) => {
            return err_response(&fe(
                StatusCode::BAD_GATEWAY,
                "admin.media_management.url_import.error_proxy_failed:::Proxy failed",
            ))
        }
    };
    loop {
        match resp.chunk().await {
            Ok(Some(bytes)) => {
                if out.write_all(&bytes).is_err() {
                    let _ = std::fs::remove_file(&tmp);
                    return err_response(&fe(
                        StatusCode::BAD_GATEWAY,
                        "admin.media_management.url_import.error_proxy_failed:::Proxy failed",
                    ));
                }
            }
            Ok(None) => break,
            Err(_) => {
                let _ = std::fs::remove_file(&tmp);
                return err_response(&fe(
                    StatusCode::BAD_GATEWAY,
                    "admin.media_management.url_import.error_proxy_failed:::Proxy failed",
                ));
            }
        }
    }
    let mut response = serve_temp_file(tmp, None, &content_type);
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, "no-store".parse().unwrap());
    response
}

/// Maximum streamed download size for `download_url_to_temp` (generous
/// constant, not config): large media imports keep working while a rogue
/// or lying origin cannot fill the temp disk unboundedly.
const MAX_DOWNLOAD_BYTES: u64 = 10 * 1024 * 1024 * 1024;

/// Create a private download temp file (`create_new`, 0600 on unix, uuid
/// suffix) retrying name collisions a few times.
fn create_download_temp(suffix: &str) -> Result<(PathBuf, std::fs::File), FetchError> {
    let conn_err = || {
        fe(
            StatusCode::BAD_GATEWAY,
            "admin.media_management.url_import.error_connection",
        )
    };
    let mut last = conn_err();
    for _ in 0..3 {
        let tmp = std::env::temp_dir().join(format!(
            "blombooru-dl-{}-{}{}",
            std::process::id(),
            crate::uploads::new_session_id(),
            suffix
        ));
        let mut oo = std::fs::OpenOptions::new();
        oo.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt as _;
            oo.mode(0o600);
        }
        match oo.open(&tmp) {
            Ok(f) => return Ok((tmp, f)),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                last = conn_err();
            }
            Err(_) => return Err(conn_err()),
        }
    }
    Err(last)
}

/// Download a URL to a temp file (used by update-from-source).
/// Errors are already mapped FetchErrors (upstream UrlFetchError passthrough).
pub(crate) async fn download_url_to_temp(
    proxy_url: Option<&str>,
    url_str: &str,
    user_agent: &str,
    suffix: &str,
) -> Result<PathBuf, FetchError> {
    let client = build_client(proxy_url, Duration::from_secs(10), Duration::from_secs(60))?;
    let (mut resp, _final) = send_manual(
        &client,
        reqwest::Method::GET,
        url_str,
        &[("User-Agent".into(), user_agent.to_string())],
        true,
        proxy_url.is_some(),
    )
    .await?;
    let status = resp.status();
    if status.as_u16() >= 400 {
        return Err(map_status(status));
    }
    if resp
        .content_length()
        .map(|n| n > MAX_DOWNLOAD_BYTES)
        .unwrap_or(false)
    {
        return Err(fe(
            StatusCode::PAYLOAD_TOO_LARGE,
            "admin.media_management.url_import.error_too_large:::Downloaded file exceeds the maximum size",
        ));
    }
    let (tmp, mut out) = create_download_temp(suffix)?;
    let mut written: u64 = 0;
    loop {
        match resp.chunk().await {
            Ok(Some(bytes)) => {
                written = written.saturating_add(bytes.len() as u64);
                if written > MAX_DOWNLOAD_BYTES {
                    let _ = std::fs::remove_file(&tmp);
                    return Err(fe(
                        StatusCode::PAYLOAD_TOO_LARGE,
                        "admin.media_management.url_import.error_too_large:::Downloaded file exceeds the maximum size",
                    ));
                }
                if out.write_all(&bytes).is_err() {
                    let _ = std::fs::remove_file(&tmp);
                    return Err(fe(StatusCode::BAD_GATEWAY, K_CONNECTION));
                }
            }
            Ok(None) => break,
            Err(e) => {
                let _ = std::fs::remove_file(&tmp);
                return Err(map_reqwest_err(&e));
            }
        }
    }
    Ok(tmp)
}

// ---------------------------------------------------------------------------
// Booru clients
// ---------------------------------------------------------------------------

#[derive(Debug)]
pub(crate) enum BooruError {
    NotFound,
    Auth,
    RateLimited,
    /// Upstream booru API returned an HTTP error status (upstream: 502).
    Api(String),
    Other(String),
}

impl BooruError {
    fn to_fetch_error(&self) -> FetchError {
        match self {
            BooruError::Auth => fe(
                StatusCode::FORBIDDEN,
                "admin.media_management.booru_import.error_access_denied_403",
            ),
            BooruError::NotFound => fe(
                StatusCode::NOT_FOUND,
                "admin.media_management.booru_import.error_post_not_found",
            ),
            BooruError::RateLimited => fe(
                StatusCode::TOO_MANY_REQUESTS,
                "admin.media_management.booru_import.error_booru_api:::Rate limited",
            ),
            BooruError::Api(msg) => {
                tracing::debug!("booru api failed: {}", msg);
                fe(
                    StatusCode::BAD_GATEWAY,
                    "admin.media_management.booru_import.error_booru_api:::API error",
                )
            }
            BooruError::Other(msg) => {
                tracing::debug!("booru fetch failed: {}", msg);
                fe(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "admin.media_management.booru_import.error_fetch_failed:::Fetch failed",
                )
            }
        }
    }
}

#[derive(Clone, Copy, PartialEq, Debug)]
pub(crate) enum BooruKind {
    Danbooru,
    Gelbooru,
    Philomena,
    Szurubooru,
    Shimmie,
    Blombooru,
}

pub(crate) struct BooruPost {
    pub(crate) id: i64,
    pub(crate) tags: Vec<(String, String)>,
    pub(crate) rating: String,
    pub(crate) source: String,
    pub(crate) file_url: Option<String>,
    pub(crate) preview_url: Option<String>,
    pub(crate) filename: String,
    pub(crate) width: i64,
    pub(crate) height: i64,
    pub(crate) file_size: i64,
    pub(crate) score: i64,
    pub(crate) booru_url: String,
    pub(crate) description: Option<String>,
    pub(crate) uploaded_at: Option<String>,
}

fn digits_after(haystack: &str, needle: &str) -> Option<i64> {
    let idx = haystack.find(needle)?;
    let rest = &haystack[idx + needle.len()..];
    let digits: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
    if digits.is_empty() {
        None
    } else {
        digits.parse().ok()
    }
}

fn query_param(url: &reqwest::Url, key: &str) -> Option<String> {
    url.query_pairs()
        .find(|(k, _)| k == key)
        .map(|(_, v)| v.into_owned())
}

pub(crate) fn detect_booru(url: &reqwest::Url) -> Option<(BooruKind, i64)> {
    let path = url.path();
    if let Some(id) = digits_after(path, "/posts/") {
        return Some((BooruKind::Danbooru, id));
    }
    if path.contains("index.php")
        && query_param(url, "page").as_deref() == Some("post")
        && query_param(url, "s").as_deref() == Some("view")
    {
        if let Some(id) = query_param(url, "id").and_then(|v| v.parse().ok()) {
            return Some((BooruKind::Gelbooru, id));
        }
    }
    if let Some(id) = digits_after(path, "/images/") {
        // ^/images/(\d+) anchor at path start
        if path.starts_with("/images/") {
            return Some((BooruKind::Philomena, id));
        }
    }
    let fragment = url.fragment().unwrap_or("");
    if let Some(id) = digits_after(path, "/post/").filter(|_| path.starts_with("/post/")) {
        return Some((BooruKind::Szurubooru, id));
    }
    if let Some(id) = digits_after(fragment, "/post/").filter(|_| fragment.starts_with("/post/")) {
        return Some((BooruKind::Szurubooru, id));
    }
    let combined = format!("{}?{}", path, url.query().unwrap_or(""));
    for needle in ["/post/view/", "post/view/", "/rss/images/id="] {
        if let Some(id) = digits_after(&combined, needle) {
            return Some((BooruKind::Shimmie, id));
        }
    }
    for hay in [path, fragment] {
        // ^/(api/)?(album/\d+/)?media/(\d+)
        let mut rest = hay;
        if let Some(r) = rest.strip_prefix('/') {
            rest = r;
        }
        if let Some(r) = rest.strip_prefix("api/") {
            rest = r;
        }
        if let Some(after_album) = rest.strip_prefix("album/") {
            if let Some(slash) = after_album.find('/') {
                let tail = &after_album[slash + 1..];
                if tail.starts_with("media/") {
                    if let Some(id) = digits_after(tail, "media/") {
                        return Some((BooruKind::Blombooru, id));
                    }
                }
            }
        } else if rest.starts_with("media/") {
            if let Some(id) = digits_after(rest, "media/") {
                return Some((BooruKind::Blombooru, id));
            }
        }
    }
    None
}

fn root_domain(host: &str) -> String {
    let h = host.trim().to_lowercase();
    for p in ["www.", "api."] {
        if let Some(r) = h.strip_prefix(p) {
            return r.to_string();
        }
    }
    h
}

fn api_base_for(url: &reqwest::Url) -> String {
    let scheme = url.scheme();
    let host = url.host_str().unwrap_or("");
    let root = root_domain(host);
    if root == "rule34.xxx" {
        return format!("{}://api.rule34.xxx", scheme);
    }
    match url.port() {
        Some(p) => format!("{}://{}:{}", scheme, host, p),
        None => format!("{}://{}", scheme, host),
    }
}

struct Creds {
    username: Option<String>,
    api_key: Option<String>,
}

fn creds_usable(creds: &Option<Creds>, token_only: bool) -> bool {
    match creds {
        Some(c) => {
            c.api_key.as_deref().map(|s| !s.is_empty()).unwrap_or(false)
                && (token_only
                    || c.username
                        .as_deref()
                        .map(|s| !s.is_empty())
                        .unwrap_or(false))
        }
        None => false,
    }
}

async fn lookup_creds(pool: &PgPool, url: &reqwest::Url) -> Option<Creds> {
    let host = url.host_str()?.to_lowercase();
    let root = root_domain(&host);
    let mut candidates: Vec<String> = vec![host.clone(), root.clone()];
    for p in ["www.", "api."] {
        candidates.push(format!("{}{}", p, root));
    }
    if root == "rule34.xxx" {
        candidates.push("api.rule34.xxx".into());
    }
    if let Some(port) = url.port() {
        candidates.push(format!("{}:{}", host, port));
    }
    candidates.dedup();
    let rows: Vec<(String, Option<String>, Option<String>)> =
        sqlx::query_as("SELECT domain, username, api_key FROM blombooru_booru_config")
            .fetch_all(pool)
            .await
            .unwrap_or_default();
    let mut matches: Vec<(String, Option<String>)> = Vec::new();
    for (domain, username, api_key) in rows {
        if candidates.contains(&domain.to_lowercase()) {
            matches.push((username.unwrap_or_default(), api_key));
        }
    }
    matches.sort_by_key(|(u, k)| {
        (
            k.as_deref().map(|s| !s.is_empty()).unwrap_or(false),
            !u.is_empty(),
        )
    });
    matches.into_iter().last().map(|(u, k)| Creds {
        username: if u.is_empty() { None } else { Some(u) },
        api_key: k.filter(|s| !s.is_empty()),
    })
}

fn parse_booru_date(v: &Value) -> Option<String> {
    let s: String = match v {
        Value::String(s) => s.trim().to_string(),
        Value::Number(n) => n.to_string(),
        _ => return None,
    };
    if s.is_empty() {
        return None;
    }
    if s.chars().all(|c| c.is_ascii_digit()) {
        if s.len() == 10 {
            if let Ok(ts) = s.parse::<i64>() {
                return Utc.timestamp_opt(ts, 0).single().map(|dt| iso_of(&dt));
            }
        }
        if s.len() == 13 {
            if let Ok(ts) = s.parse::<i64>() {
                return Utc.timestamp_millis_opt(ts).single().map(|dt| iso_of(&dt));
            }
        }
        return None;
    }
    crate::uploads::parse_ts(&s).map(|dt| iso_of(&dt))
}

fn iso_of(dt: &DateTime<Utc>) -> String {
    dt.format("%Y-%m-%dT%H:%M:%S.%6f+00:00").to_string()
}

fn html_unescape(s: &str) -> String {
    s.replace("&amp;", "&")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&#39;", "'")
        .replace("&apos;", "'")
}

fn absolutize(base: &reqwest::Url, v: &str) -> String {
    if v.starts_with("http://") || v.starts_with("https://") {
        v.to_string()
    } else {
        match base.join(v) {
            Ok(u) => u.to_string(),
            Err(_) => v.to_string(),
        }
    }
}

fn basename_of(url_str: &str) -> String {
    let clean = url_str.split(['?', '#']).next().unwrap_or(url_str);
    let base = clean.rsplit('/').next().unwrap_or(clean);
    percent_decode(base)
}

/// GET JSON with upstream-style retries on 429 / transient errors.
async fn booru_get_json(
    client: &reqwest::Client,
    url: &str,
    headers: &[(String, String)],
    max_retries: u32,
) -> Result<Value, BooruError> {
    let parsed =
        reqwest::Url::parse(url).map_err(|_| BooruError::Other(K_INVALID_URL.to_string()))?;
    ssrf_validate(&parsed, false)
        .await
        .map_err(|e| BooruError::Other(e.detail))?;
    let mut attempt: u32 = 0;
    loop {
        let mut req = client.get(url);
        for (k, v) in headers {
            req = req.header(k.as_str(), v.as_str());
        }
        match req.send().await {
            Ok(resp) => {
                let status = resp.status();
                match status.as_u16() {
                    200 => {
                        let text = resp
                            .text()
                            .await
                            .map_err(|e| BooruError::Other(e.to_string()))?;
                        return serde_json::from_str(&text)
                            .map_err(|_| BooruError::Other("Non-JSON response".into()));
                    }
                    404 => return Err(BooruError::NotFound),
                    401 | 403 => return Err(BooruError::Auth),
                    429 => {
                        if attempt < max_retries {
                            attempt += 1;
                            tokio::time::sleep(Duration::from_secs(attempt as u64)).await;
                            continue;
                        }
                        return Err(BooruError::RateLimited);
                    }
                    _ => {
                        if attempt < max_retries {
                            attempt += 1;
                            tokio::time::sleep(Duration::from_secs(attempt as u64)).await;
                            continue;
                        }
                        return Err(BooruError::Api(format!(
                            "Failed to fetch from booru after {} attempts: HTTP {}",
                            attempt + 1,
                            status.as_u16()
                        )));
                    }
                }
            }
            Err(e) => {
                if attempt < max_retries {
                    attempt += 1;
                    tokio::time::sleep(Duration::from_secs(attempt as u64)).await;
                    continue;
                }
                return Err(BooruError::Other(format!(
                    "Failed to fetch from booru after {} attempts: {}",
                    attempt + 1,
                    e
                )));
            }
        }
    }
}

/// Upstream: api_root = api_base + "/api" when the base has no path.
fn api_root_with_api(base: &str) -> String {
    let has_path = reqwest::Url::parse(base)
        .map(|u| !u.path().trim_matches('/').is_empty())
        .unwrap_or(false);
    if has_path {
        base.to_string()
    } else {
        format!("{}/api", base)
    }
}

fn str_field<'a>(v: &'a Value, key: &str) -> Option<&'a str> {
    v.get(key).and_then(Value::as_str)
}

fn i64_field(v: &Value, key: &str) -> i64 {
    v.get(key).and_then(Value::as_i64).unwrap_or(0)
}

async fn fetch_danbooru(
    client: &reqwest::Client,
    base: &str,
    post_id: i64,
    creds: &Option<Creds>,
    origin: &reqwest::Url,
) -> Result<BooruPost, BooruError> {
    let mut url = format!("{}/posts/{}.json", base, post_id);
    if creds_usable(creds, false) {
        let c = creds.as_ref().unwrap();
        url.push_str(&format!(
            "?api_key={}&login={}",
            urlencode(c.api_key.as_deref().unwrap_or("")),
            urlencode(c.username.as_deref().unwrap_or(""))
        ));
    }
    let data = booru_get_json(client, &url, &[("User-Agent".into(), UA_BOORU.into())], 2).await?;
    let split_tags = |key: &str| -> Vec<String> {
        data.get(key)
            .and_then(Value::as_str)
            .map(|s| {
                html_unescape(s)
                    .split_whitespace()
                    .map(|t| t.to_string())
                    .collect()
            })
            .unwrap_or_default()
    };
    let mut tags: Vec<(String, String)> = Vec::new();
    for (key, cat) in [
        ("tag_string_general", "general"),
        ("tag_string_artist", "artist"),
        ("tag_string_character", "character"),
        ("tag_string_copyright", "copyright"),
        ("tag_string_meta", "meta"),
    ] {
        for t in split_tags(key) {
            tags.push((t, cat.to_string()));
        }
    }
    if tags.is_empty() {
        for t in split_tags("tag_string") {
            tags.push((t, "general".into()));
        }
    }
    let rating = match str_field(&data, "rating") {
        Some("g") | Some("s") => "safe",
        Some("q") => "questionable",
        Some("e") => "explicit",
        _ => "safe",
    }
    .to_string();
    let file_url = str_field(&data, "file_url")
        .or_else(|| str_field(&data, "large_file_url"))
        .map(|s| s.to_string());
    let preview_url = str_field(&data, "preview_file_url")
        .or_else(|| str_field(&data, "large_file_url"))
        .map(|s| s.to_string());
    let filename = {
        let md5 = str_field(&data, "md5").unwrap_or("");
        let ext = str_field(&data, "file_ext").unwrap_or("");
        if !md5.is_empty() && !ext.is_empty() {
            format!("{}.{}", md5, ext.trim_start_matches('.'))
        } else if let Some(fu) = &file_url {
            let b = basename_of(fu);
            if b.is_empty() {
                format!("booru_{}", post_id)
            } else {
                b
            }
        } else {
            format!("booru_{}", post_id)
        }
    };
    // Artist commentary (description) — best effort second call.
    let mut description: Option<String> = None;
    let commentary_url = format!("{}/posts/{}/artist_commentary.json", base, post_id);
    if let Ok(c) = booru_get_json(
        client,
        &commentary_url,
        &[("User-Agent".into(), UA_BOORU.into())],
        0,
    )
    .await
    {
        let post_obj = c.get("post").cloned().unwrap_or(c);
        let title = str_field(&post_obj, "title").unwrap_or("").trim();
        let body = str_field(&post_obj, "original_description")
            .or_else(|| str_field(&post_obj, "translated_description"))
            .unwrap_or("")
            .trim();
        let combined = match (title.is_empty(), body.is_empty()) {
            (true, true) => String::new(),
            (false, true) => title.to_string(),
            (true, false) => body.to_string(),
            (false, false) => format!("{}\n\n{}", title, body),
        };
        if !combined.is_empty() {
            description = Some(combined);
        }
    }
    let _ = origin;
    Ok(BooruPost {
        id: post_id,
        tags,
        rating,
        source: html_unescape(str_field(&data, "source").unwrap_or("")),
        file_url,
        preview_url,
        filename,
        width: i64_field(&data, "image_width"),
        height: i64_field(&data, "image_height"),
        file_size: i64_field(&data, "file_size"),
        score: i64_field(&data, "score"),
        booru_url: format!("{}/posts/{}", base, post_id),
        description,
        uploaded_at: data.get("created_at").and_then(parse_booru_date),
    })
}

fn urlencode(s: &str) -> String {
    let mut out = String::new();
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(b as char)
            }
            _ => out.push_str(&format!("%{:02X}", b)),
        }
    }
    out
}

async fn fetch_gelbooru(
    client: &reqwest::Client,
    base: &str,
    post_id: i64,
    creds: &Option<Creds>,
    origin: &reqwest::Url,
) -> Result<BooruPost, BooruError> {
    let mut url = format!(
        "{}/index.php?page=dapi&s=post&q=index&json=1&id={}",
        base, post_id
    );
    if creds_usable(creds, false) {
        let c = creds.as_ref().unwrap();
        url.push_str(&format!(
            "&api_key={}&user_id={}",
            urlencode(c.api_key.as_deref().unwrap_or("")),
            urlencode(c.username.as_deref().unwrap_or(""))
        ));
    }
    // Gelbooru may return non-JSON auth errors with 200; fetch text first.
    let mut attempt = 0u32;
    let data: Value = loop {
        let req = client.get(&url).header("User-Agent", UA_BOORU);
        match req.send().await {
            Ok(resp) => {
                let status = resp.status();
                match status.as_u16() {
                    200 => {
                        let text = resp
                            .text()
                            .await
                            .map_err(|e| BooruError::Other(e.to_string()))?;
                        match serde_json::from_str::<Value>(&text) {
                            Ok(v) => break v,
                            Err(_) => {
                                let low = text.to_lowercase();
                                if low.contains("authentication")
                                    || low.contains("api key")
                                    || low.contains("login")
                                {
                                    return Err(BooruError::Auth);
                                }
                                return Err(BooruError::Other("Non-JSON response".into()));
                            }
                        }
                    }
                    404 => return Err(BooruError::NotFound),
                    401 | 403 => return Err(BooruError::Auth),
                    429 => {
                        if attempt < 2 {
                            attempt += 1;
                            tokio::time::sleep(Duration::from_secs(attempt as u64)).await;
                            continue;
                        }
                        return Err(BooruError::RateLimited);
                    }
                    _ => {
                        if attempt < 2 {
                            attempt += 1;
                            tokio::time::sleep(Duration::from_secs(attempt as u64)).await;
                            continue;
                        }
                        return Err(BooruError::Api(format!("HTTP {}", status.as_u16())));
                    }
                }
            }
            Err(e) => {
                if attempt < 2 {
                    attempt += 1;
                    tokio::time::sleep(Duration::from_secs(attempt as u64)).await;
                    continue;
                }
                return Err(BooruError::Other(e.to_string()));
            }
        }
    };
    let post = match &data {
        Value::Array(a) => a.first().cloned(),
        Value::Object(_) => data.get("post").cloned().or(Some(data.clone())),
        _ => None,
    }
    .ok_or(BooruError::NotFound)?;
    let tags: Vec<(String, String)> = str_field(&post, "tags")
        .map(|s| {
            html_unescape(s)
                .split_whitespace()
                .map(|t| (t.to_string(), "general".to_string()))
                .collect()
        })
        .unwrap_or_default();
    let rating = match str_field(&post, "rating") {
        Some("s") | Some("safe") => "safe",
        Some("q") | Some("questionable") => "questionable",
        Some("e") | Some("explicit") => "explicit",
        _ => "safe",
    }
    .to_string();
    let file_url_raw = str_field(&post, "file_url")
        .or_else(|| str_field(&post, "image"))
        .unwrap_or("")
        .to_string();
    let file_url = if file_url_raw.is_empty() {
        None
    } else {
        Some(absolutize(origin, &file_url_raw))
    };
    let preview_url = str_field(&post, "preview_url")
        .filter(|s| !s.is_empty())
        .map(|s| absolutize(origin, s));
    let filename = {
        let img = str_field(&post, "image").unwrap_or("");
        if !img.is_empty() {
            basename_of(img)
        } else if let Some(fu) = &file_url {
            basename_of(fu)
        } else {
            format!("gelbooru_{}", post_id)
        }
    };
    let uploaded = post
        .get("created_at")
        .and_then(parse_booru_date)
        .or_else(|| post.get("change").and_then(parse_booru_date));
    Ok(BooruPost {
        id: post_id,
        tags,
        rating,
        source: str_field(&post, "source").unwrap_or("").to_string(),
        file_url,
        preview_url,
        filename,
        width: i64_field(&post, "width"),
        height: i64_field(&post, "height"),
        file_size: 0,
        score: i64_field(&post, "score"),
        booru_url: format!("{}/index.php?page=post&s=view&id={}", base, post_id),
        description: None,
        uploaded_at: uploaded,
    })
}

async fn fetch_philomena(
    client: &reqwest::Client,
    base: &str,
    post_id: i64,
    creds: &Option<Creds>,
    origin: &reqwest::Url,
) -> Result<BooruPost, BooruError> {
    let mut url = format!("{}/api/v1/json/images/{}", base, post_id);
    if creds_usable(creds, true) {
        url.push_str(&format!(
            "?key={}",
            urlencode(creds.as_ref().unwrap().api_key.as_deref().unwrap_or(""))
        ));
    }
    let data = booru_get_json(client, &url, &[("User-Agent".into(), UA_BOORU.into())], 1).await?;
    let image = data.get("image").ok_or(BooruError::NotFound)?.clone();
    const RATING_TAGS: &[&str] = &[
        "safe",
        "suggestive",
        "questionable",
        "semi-grimdark",
        "explicit",
        "grimdark",
        "grotesque",
    ];
    let mut tags: Vec<(String, String)> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    let raw_tags: Vec<String> = image
        .get("tags")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(Value::as_str)
                .map(|s| s.to_string())
                .collect()
        })
        .unwrap_or_default();
    for raw in &raw_tags {
        let lower = raw.to_lowercase();
        if RATING_TAGS.contains(&lower.as_str()) {
            continue;
        }
        let (name, cat) = match raw.split_once(':') {
            Some((ns, rest)) => match ns.to_lowercase().as_str() {
                "artist" => (rest.to_string(), "artist"),
                "character" => (rest.to_string(), "character"),
                "oc" => (raw.clone(), "character"),
                "series" => (rest.to_string(), "copyright"),
                "copyright" => (rest.to_string(), "copyright"),
                "fanfic" => (raw.clone(), "copyright"),
                "editor" => (raw.clone(), "meta"),
                _ => (raw.clone(), "general"),
            },
            None => (raw.clone(), "general"),
        };
        let name = name.replace(' ', "_").to_lowercase();
        if !name.is_empty() && seen.insert(name.clone()) {
            tags.push((name, cat.to_string()));
        }
    }
    let has = |t: &str| raw_tags.iter().any(|x| x.to_lowercase() == t);
    let rating = if has("explicit") || has("grimdark") || has("grotesque") {
        "explicit"
    } else if has("suggestive") || has("questionable") || has("semi-grimdark") {
        "questionable"
    } else {
        "safe"
    }
    .to_string();
    let reps = image
        .get("representations")
        .cloned()
        .unwrap_or_else(|| json!({}));
    let file_url = str_field(&reps, "full")
        .or_else(|| image.get("view_url").and_then(Value::as_str))
        .map(|s| absolutize(origin, s));
    let preview_url = str_field(&reps, "medium")
        .or_else(|| str_field(&reps, "small"))
        .map(|s| absolutize(origin, s));
    let source = image
        .get("source_urls")
        .and_then(Value::as_array)
        .and_then(|a| a.first())
        .and_then(Value::as_str)
        .or_else(|| str_field(&image, "source_url"))
        .unwrap_or("")
        .to_string();
    let fmt = str_field(&image, "format").unwrap_or("");
    let filename = if fmt.is_empty() {
        format!("philomena_{}", post_id)
    } else {
        format!("{}.{}", post_id, fmt.trim_start_matches('.'))
    };
    Ok(BooruPost {
        id: post_id,
        tags,
        rating,
        source,
        file_url,
        preview_url,
        filename,
        width: i64_field(&image, "width"),
        height: i64_field(&image, "height"),
        file_size: i64_field(&image, "size"),
        score: i64_field(&image, "score"),
        booru_url: format!("{}/images/{}", base, post_id),
        description: str_field(&image, "description").map(|s| s.to_string()),
        uploaded_at: image.get("created_at").and_then(parse_booru_date),
    })
}

async fn fetch_szuru(
    client: &reqwest::Client,
    base: &str,
    post_id: i64,
    creds: &Option<Creds>,
    origin: &reqwest::Url,
) -> Result<BooruPost, BooruError> {
    let api_base = api_root_with_api(base);
    let url = format!("{}/post/{}", api_base, post_id);
    let mut headers: Vec<(String, String)> = vec![("User-Agent".into(), UA_BOORU.into())];
    if creds_usable(creds, false) {
        let c = creds.as_ref().unwrap();
        let token = format!(
            "{}:{}",
            c.username.as_deref().unwrap_or(""),
            c.api_key.as_deref().unwrap_or("")
        );
        headers.push((
            "Authorization".into(),
            format!("Token base64({})", base64_basic(&token)),
        ));
    }
    let data = booru_get_json(client, &url, &headers, 2).await?;
    let mut tags: Vec<(String, String)> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    if let Some(arr) = data.get("tags").and_then(Value::as_array) {
        for t in arr {
            let (name, cat) = match t {
                Value::String(s) => (s.clone(), "general"),
                Value::Object(o) => {
                    let name = o
                        .get("names")
                        .and_then(Value::as_array)
                        .and_then(|a| a.first())
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string();
                    let cat_raw = o
                        .get("category")
                        .and_then(|c| c.get("name"))
                        .and_then(Value::as_str)
                        .unwrap_or("default")
                        .to_lowercase();
                    let cat = match cat_raw.as_str() {
                        "artist" | "artists" => "artist",
                        "character" | "characters" => "character",
                        "copyright" | "series" => "copyright",
                        "meta" => "meta",
                        _ => "general",
                    };
                    (name, cat)
                }
                _ => continue,
            };
            let name = name.trim().to_lowercase();
            if !name.is_empty() && seen.insert(name.clone()) {
                tags.push((name, cat.to_string()));
            }
        }
    }
    let rating = match str_field(&data, "safety") {
        Some("safe") => "safe",
        Some("sketchy") => "questionable",
        Some("unsafe") => "explicit",
        _ => "safe",
    }
    .to_string();
    let file_url = str_field(&data, "contentUrl").map(|s| absolutize(origin, s));
    let preview_url = str_field(&data, "thumbnailUrl").map(|s| absolutize(origin, s));
    let source = str_field(&data, "source")
        .unwrap_or("")
        .lines()
        .find(|l| !l.trim().is_empty())
        .unwrap_or("")
        .trim()
        .to_string();
    let filename = match &file_url {
        Some(fu) => {
            let b = basename_of(fu);
            if b.is_empty() {
                format!("szurubooru_{}", post_id)
            } else {
                b
            }
        }
        None => format!("szurubooru_{}", post_id),
    };
    Ok(BooruPost {
        id: post_id,
        tags,
        rating,
        source,
        file_url,
        preview_url,
        filename,
        width: i64_field(&data, "canvasWidth"),
        height: i64_field(&data, "canvasHeight"),
        file_size: i64_field(&data, "fileSize"),
        score: i64_field(&data, "score"),
        booru_url: format!("{}/post/{}", base, post_id),
        description: None,
        uploaded_at: data.get("creationTime").and_then(parse_booru_date),
    })
}

fn base64_basic(s: &str) -> String {
    const TABLE: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let bytes = s.as_bytes();
    let mut out = String::new();
    for chunk in bytes.chunks(3) {
        let n = chunk.len();
        let b = [
            chunk[0],
            if n > 1 { chunk[1] } else { 0 },
            if n > 2 { chunk[2] } else { 0 },
        ];
        out.push(TABLE[(b[0] >> 2) as usize] as char);
        out.push(TABLE[(((b[0] & 3) << 4) | (b[1] >> 4)) as usize] as char);
        out.push(if n > 1 {
            TABLE[(((b[1] & 15) << 2) | (b[2] >> 6)) as usize] as char
        } else {
            '='
        });
        out.push(if n > 2 {
            TABLE[(b[2] & 63) as usize] as char
        } else {
            '='
        });
    }
    out
}

fn attr_value<'a>(tag: &'a str, attr: &str) -> Option<&'a str> {
    let lower = tag.to_lowercase();
    let needle = format!("{}=\"", attr.to_lowercase());
    let start = lower.find(&needle)? + needle.len();
    let rest = &tag[start..];
    let end = rest.find('"')?;
    Some(&rest[..end])
}

async fn fetch_shimmie(
    client: &reqwest::Client,
    base: &str,
    post_id: i64,
    creds: &Option<Creds>,
    origin: &reqwest::Url,
) -> Result<BooruPost, BooruError> {
    // Optional form login (api_key column holds the password).
    let mut authed_client: Option<reqwest::Client> = None;
    if creds_usable(creds, false) {
        let c = creds.as_ref().unwrap();
        if let Ok(login_client) = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .cookie_store(true)
            .no_proxy()
            .build()
        {
            let body = format!(
                "user={}&pass={}",
                urlencode(c.username.as_deref().unwrap_or("")),
                urlencode(c.api_key.as_deref().unwrap_or(""))
            );
            let _ = login_client
                .post(format!("{}/user_admin/login", base))
                .header("Content-Type", "application/x-www-form-urlencoded")
                .body(body)
                .send()
                .await;
            authed_client = Some(login_client);
        }
    }
    let http = authed_client.as_ref().unwrap_or(client);
    let get_text = |url: String| {
        let http = http.clone();
        async move {
            let resp = http.get(&url).header("User-Agent", UA_BOORU).send().await;
            match resp {
                Ok(r) => {
                    let st = r.status().as_u16();
                    let text = r.text().await.unwrap_or_default();
                    Some((st, text))
                }
                Err(_) => None,
            }
        }
    };
    let page_url = format!("{}/post/view/{}", base, post_id);
    let (status, html) = match get_text(page_url.clone()).await {
        Some(v) => v,
        None => return Err(BooruError::Other("request failed".into())),
    };
    let (status, html) = if status == 404 {
        match get_text(format!("{}/index.php?q=post/view/{}", base, post_id)).await {
            Some(v) => v,
            None => return Err(BooruError::NotFound),
        }
    } else {
        (status, html)
    };
    if status == 404 {
        return Err(BooruError::NotFound);
    }
    if status == 401 || status == 403 {
        return Err(BooruError::Auth);
    }
    // Main image: <img ... shm-main-image|main_image ... src="...">
    let mut file_url: Option<String> = None;
    for chunk in html.split('<') {
        let low = chunk.to_lowercase();
        if low.contains("shm-main-image") || low.contains("main_image") {
            if let Some(src) = attr_value(chunk, "src") {
                file_url = Some(absolutize(origin, &html_unescape(src)));
                break;
            }
        }
    }
    // Rating row: look for "Rating" text then following token.
    let mut rating = "safe".to_string();
    if let Some(pos) = html.to_lowercase().find("rating") {
        let window = &html[pos..(pos + 300).min(html.len())];
        let low = window.to_lowercase();
        if low.contains("explicit") {
            rating = "explicit".into();
        } else if low.contains("questionable") || low.contains("suggestive") {
            rating = "questionable".into();
        }
    }
    let mut source = String::new();
    if let Some(pos) = html.to_lowercase().find("source") {
        let window = &html[pos..(pos + 400).min(html.len())];
        if let Some(href) = attr_value(window, "href") {
            source = html_unescape(href);
        }
    }
    let mut description: Option<String> = None;
    for chunk in html.split('<') {
        let low = chunk.to_lowercase();
        if low.contains("og:description") {
            if let Some(c) = attr_value(chunk, "content") {
                let c = html_unescape(c);
                if !c.is_empty() {
                    description = Some(c);
                }
            }
        }
    }

    // RSS supplement.
    let rss_url = format!("{}/rss/images/id={}", base, post_id);
    let (
        mut rss_file_url,
        mut rss_preview,
        mut rss_tags,
        mut rss_rating,
        mut width,
        mut height,
        mut file_size,
        mut uploaded,
    ) = (
        None::<String>,
        None::<String>,
        Vec::<(String, String)>::new(),
        None::<String>,
        0i64,
        0i64,
        0i64,
        None::<String>,
    );
    if let Some((st, rss)) = get_text(rss_url.clone()).await {
        if st == 200 {
            // media:content url + dims
            if let Some(pos) = rss.find("media:content") {
                let window = &rss[pos..(pos + 600).min(rss.len())];
                if let Some(u) = attr_value(window, "url") {
                    rss_file_url = Some(absolutize(origin, &html_unescape(u)));
                }
                if let Some(w) = attr_value(window, "width") {
                    width = w.parse().unwrap_or(0);
                }
                if let Some(h) = attr_value(window, "height") {
                    height = h.parse().unwrap_or(0);
                }
            }
            if let Some(pos) = rss.find("media:thumbnail") {
                let window = &rss[pos..(pos + 400).min(rss.len())];
                if let Some(u) = attr_value(window, "url") {
                    rss_preview = Some(absolutize(origin, &html_unescape(u)));
                }
            }
            if let Some(dt) = attr_value(&rss, "data-tags") {
                for t in html_unescape(dt).split_whitespace() {
                    rss_tags.push((t.to_string(), "general".into()));
                }
            }
            if let Some(r) = attr_value(&rss, "data-rating") {
                rss_rating = Some(match r.to_lowercase().as_str() {
                    "e" | "explicit" => "explicit".into(),
                    "q" | "questionable" | "suggestive" => "questionable".into(),
                    _ => "safe".into(),
                });
            }
            if let Some(pos) = rss.find("<pubDate>") {
                let rest = &rss[pos + 9..];
                if let Some(end) = rest.find('<') {
                    uploaded = parse_rfc2822_guess(rest[..end].trim());
                }
            }
            // "// <n> KB|MB|GB|B" size comment
            if let Some(pos) = rss.find("// ") {
                let rest = &rss[pos + 3..];
                let num_end = rest
                    .find(|c: char| !(c.is_ascii_digit() || c == '.'))
                    .unwrap_or(0);
                if let Ok(n) = rest[..num_end].parse::<f64>() {
                    let unit = rest[num_end..].trim_start();
                    let mult = if unit.starts_with("GB") {
                        1024.0 * 1024.0 * 1024.0
                    } else if unit.starts_with("MB") {
                        1024.0 * 1024.0
                    } else if unit.starts_with("KB") {
                        1024.0
                    } else {
                        1.0
                    };
                    file_size = (n * mult) as i64;
                }
            }
        }
    }
    // Tags from HTML meta keywords as last resort.
    let mut tags: Vec<(String, String)> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    let push_mapped = |tags: &mut Vec<(String, String)>, seen: &mut HashSet<String>, raw: &str| {
        let raw = raw.trim();
        if raw.is_empty() || raw.to_lowercase().starts_with("rating:") {
            return;
        }
        let (name, cat) = match raw.split_once(':') {
            Some((ns, rest)) => match ns.to_lowercase().as_str() {
                "artist" | "circle" => (rest.to_string(), "artist"),
                "character" | "char" => (rest.to_string(), "character"),
                "oc" => (raw.to_string(), "character"),
                "copyright" | "series" => (rest.to_string(), "copyright"),
                "meta" => (rest.to_string(), "meta"),
                _ => (raw.to_string(), "general"),
            },
            None => (raw.to_string(), "general"),
        };
        let name = name.replace(' ', "_").to_lowercase();
        if !name.is_empty() && seen.insert(name.clone()) {
            tags.push((name, cat.to_string()));
        }
    };
    for (t, c) in &rss_tags {
        let _ = c;
        push_mapped(&mut tags, &mut seen, t);
    }
    if tags.is_empty() {
        for chunk in html.split('<') {
            let low = chunk.to_lowercase();
            if low.contains("keywords") {
                if let Some(content) = attr_value(chunk, "content") {
                    for t in html_unescape(content).split(',') {
                        push_mapped(&mut tags, &mut seen, t);
                    }
                }
            }
        }
    }
    if let Some(rr) = rss_rating {
        rating = rr;
    }
    let file_url = file_url.or(rss_file_url);
    let preview_url = rss_preview.or_else(|| file_url.clone());
    let filename = match &file_url {
        Some(fu) => {
            let b = basename_of(fu);
            let b = if b.chars().count() > 240 {
                b.chars().take(240).collect::<String>()
            } else {
                b
            };
            if b.is_empty() {
                format!("shimmie_{}", post_id)
            } else {
                b
            }
        }
        None => format!("shimmie_{}", post_id),
    };
    if uploaded.is_none() {
        if let Some(pos) = html.find("<time") {
            let window = &html[pos..(pos + 300).min(html.len())];
            if let Some(dt) = attr_value(window, "datetime") {
                uploaded = parse_ts_str(dt);
            }
        }
    }
    Ok(BooruPost {
        id: post_id,
        tags,
        rating,
        source,
        file_url,
        preview_url,
        filename,
        width,
        height,
        file_size,
        score: 0,
        booru_url: format!("{}/post/view/{}", base, post_id),
        description,
        uploaded_at: uploaded,
    })
}

fn parse_ts_str(s: &str) -> Option<String> {
    crate::uploads::parse_ts(s).map(|dt| iso_of(&dt))
}

fn parse_rfc2822_guess(s: &str) -> Option<String> {
    // e.g. "Wed, 01 Jan 2025 12:00:00 +0000" — strip weekday + tz name.
    let cleaned: String = s
        .split_whitespace()
        .filter(|tok| !tok.contains(','))
        .collect::<Vec<_>>()
        .join(" ");
    let cleaned = cleaned.trim();
    for fmt in [
        "%d %b %Y %H:%M:%S %z",
        "%d %b %Y %H:%M:%S",
        "%Y-%m-%dT%H:%M:%S%z",
    ] {
        if let Ok(dt) = DateTime::parse_from_str(cleaned, fmt) {
            return Some(iso_of(&dt.with_timezone(&Utc)));
        }
    }
    parse_ts_str(cleaned)
}

async fn fetch_blombooru(
    client: &reqwest::Client,
    base: &str,
    post_id: i64,
    creds: &Option<Creds>,
    origin: &reqwest::Url,
) -> Result<BooruPost, BooruError> {
    let api_base = api_root_with_api(base);
    let url = format!("{}/media/{}", api_base, post_id);
    let mut headers: Vec<(String, String)> = vec![("User-Agent".into(), UA_BOORU.into())];
    if creds_usable(creds, true) {
        headers.push((
            "Authorization".into(),
            format!(
                "Bearer {}",
                creds.as_ref().unwrap().api_key.as_deref().unwrap_or("")
            ),
        ));
    }
    let data = booru_get_json(client, &url, &headers, 2).await?;
    let mut tags: Vec<(String, String)> = Vec::new();
    if let Some(arr) = data.get("tags").and_then(Value::as_array) {
        for t in arr {
            match t {
                Value::String(s) => tags.push((s.to_lowercase(), "general".into())),
                Value::Object(o) => {
                    if let Some(n) = o.get("name").and_then(Value::as_str) {
                        tags.push((
                            n.to_lowercase(),
                            o.get("category")
                                .and_then(Value::as_str)
                                .unwrap_or("general")
                                .to_lowercase(),
                        ));
                    }
                }
                _ => {}
            }
        }
    }
    let rating = match str_field(&data, "rating") {
        Some("questionable") => "questionable",
        Some("explicit") => "explicit",
        _ => "safe",
    }
    .to_string();
    let file_url = str_field(&data, "file_url")
        .map(|s| {
            if s.starts_with("http") {
                s.to_string()
            } else {
                absolutize(origin, s)
            }
        })
        .or_else(|| Some(format!("{}/media/{}/file?download=true", api_base, post_id)));
    let preview_url = str_field(&data, "preview_url")
        .map(|s| {
            if s.starts_with("http") {
                s.to_string()
            } else {
                absolutize(origin, s)
            }
        })
        .or_else(|| Some(format!("{}/media/{}/thumbnail", api_base, post_id)));
    let filename = {
        let f = str_field(&data, "filename").unwrap_or("");
        if f.is_empty() {
            format!("blombooru_{}", post_id)
        } else {
            f.to_string()
        }
    };
    let uploaded = data
        .get("uploaded_at")
        .and_then(parse_booru_date)
        .or_else(|| data.get("created_at").and_then(parse_booru_date));
    Ok(BooruPost {
        id: post_id,
        tags,
        rating,
        source: str_field(&data, "source").unwrap_or("").to_string(),
        file_url,
        preview_url,
        filename,
        width: i64_field(&data, "width"),
        height: i64_field(&data, "height"),
        file_size: i64_field(&data, "file_size"),
        score: i64_field(&data, "score"),
        booru_url: format!("{}/media/{}", base, post_id),
        description: str_field(&data, "description").map(|s| s.to_string()),
        uploaded_at: uploaded,
    })
}

pub(crate) async fn fetch_booru_post(
    pool: &PgPool,
    proxy_url: Option<&str>,
    url: &reqwest::Url,
    kind: (BooruKind, i64),
) -> Result<BooruPost, BooruError> {
    let (kind, post_id) = kind;
    let token_only = matches!(kind, BooruKind::Philomena | BooruKind::Blombooru);
    let creds = lookup_creds(pool, url).await;
    let creds = if creds_usable(&creds, token_only) {
        creds
    } else {
        None
    };
    let client = build_client(proxy_url, Duration::from_secs(5), Duration::from_secs(10))
        .map_err(|e| BooruError::Other(e.detail))?;
    let base = api_base_for(url);
    // Validate the derived booru origin before any fetch against it
    // (covers the direct gelbooru/shimmie client.get sites too, which
    // share this base).
    let base_url =
        reqwest::Url::parse(&base).map_err(|_| BooruError::Other(K_INVALID_URL.to_string()))?;
    ssrf_validate(&base_url, false)
        .await
        .map_err(|e| BooruError::Other(e.detail))?;
    match kind {
        BooruKind::Danbooru => fetch_danbooru(&client, &base, post_id, &creds, url).await,
        BooruKind::Gelbooru => fetch_gelbooru(&client, &base, post_id, &creds, url).await,
        BooruKind::Philomena => fetch_philomena(&client, &base, post_id, &creds, url).await,
        BooruKind::Szurubooru => fetch_szuru(&client, &base, post_id, &creds, url).await,
        BooruKind::Shimmie => fetch_shimmie(&client, &base, post_id, &creds, url).await,
        BooruKind::Blombooru => fetch_blombooru(&client, &base, post_id, &creds, url).await,
    }
}

async fn enrich_booru_tags(pool: &PgPool, tags: &[(String, String)]) -> Vec<Value> {
    let tag_rows: Vec<(i32, String, String, Option<String>)> =
        sqlx::query_as("SELECT id, name, category::text, rating::text FROM blombooru_tags")
            .fetch_all(pool)
            .await
            .unwrap_or_default();
    let by_name: HashMap<String, (i32, String, Option<String>)> = tag_rows
        .iter()
        .map(|(id, name, cat, rating)| (name.clone(), (*id, cat.clone(), rating.clone())))
        .collect();
    let alias_map: HashMap<String, i32> = sqlx::query_as::<_, (String, i32)>(
        "SELECT alias_name, target_tag_id FROM blombooru_tag_aliases",
    )
    .fetch_all(pool)
    .await
    .unwrap_or_default()
    .into_iter()
    .collect();
    let name_by_id: HashMap<i32, String> = tag_rows
        .iter()
        .map(|(id, name, _, _)| (*id, name.clone()))
        .collect();

    let mut out: Vec<Value> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    let mut ids: HashSet<i32> = HashSet::new();
    for (name, cat) in tags {
        let n = name.trim().to_lowercase();
        if n.is_empty() {
            continue;
        }
        let resolved = by_name
            .get(&n)
            .map(|(id, _, _)| *id)
            .or_else(|| alias_map.get(&n).copied());
        match resolved {
            Some(tid) => {
                let canon = name_by_id.get(&tid).cloned().unwrap_or_else(|| n.clone());
                if !seen.insert(canon.clone()) {
                    continue;
                }
                let (_, dbcat, dbrating) = by_name
                    .iter()
                    .find(|(_, (id, _, _))| *id == tid)
                    .map(|(_, v)| v.clone())
                    .unwrap_or((tid, "general".into(), None));
                ids.insert(tid);
                out.push(json!({
                    "id": tid, "name": canon, "category": dbcat,
                    "is_new": false,
                    "rating": match dbrating.as_deref() {
                        Some("safe") => "safe",
                        Some("questionable") => "questionable",
                        Some("explicit") => "explicit",
                        _ => "none",
                    },
                }));
            }
            None => {
                if !seen.insert(n.clone()) {
                    continue;
                }
                out.push(json!({
                    "id": Value::Null, "name": n, "category": cat,
                    "is_new": true, "rating": "none",
                }));
            }
        }
    }
    // Implication expansion (existing tags only).
    let imp_ids: Vec<i32> = sqlx::query_scalar("SELECT id FROM blombooru_tag_implications")
        .fetch_all(pool)
        .await
        .unwrap_or_default();
    for imp_id in imp_ids {
        let targets: Vec<i32> = sqlx::query_scalar(
            "SELECT tag_id FROM blombooru_implication_targets WHERE implication_id = $1",
        )
        .bind(imp_id)
        .fetch_all(pool)
        .await
        .unwrap_or_default();
        if targets.is_empty() || !targets.iter().all(|t| ids.contains(t)) {
            continue;
        }
        let implied: Vec<i32> = sqlx::query_scalar(
            "SELECT tag_id FROM blombooru_implication_implied WHERE implication_id = $1",
        )
        .bind(imp_id)
        .fetch_all(pool)
        .await
        .unwrap_or_default();
        for iid in implied {
            if ids.insert(iid) {
                if let Some((_, _, dbcat, dbrating)) =
                    tag_rows.iter().find(|(id, _, _, _)| *id == iid)
                {
                    out.push(json!({
                        "id": iid,
                        "name": name_by_id.get(&iid).cloned().unwrap_or_default(),
                        "category": dbcat,
                        "is_new": false,
                        "rating": match dbrating.as_deref() {
                            Some("safe") => "safe",
                            Some("questionable") => "questionable",
                            Some("explicit") => "explicit",
                            _ => "none",
                        },
                    }));
                }
            }
        }
    }
    out
}

/// UA for a URL's configured booru client (update-from-source downloads).
pub(crate) async fn user_agent_for_url(pool: &PgPool, url_str: &str) -> String {
    if let Ok(url) = reqwest::Url::parse(url_str) {
        if detect_booru(&url).is_some() {
            let _ = pool;
            return UA_BOORU.to_string();
        }
    }
    UA_BOORU.to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    #[test]
    fn booru_detection() {
        let cases = [
            (
                "https://danbooru.donmai.us/posts/123",
                BooruKind::Danbooru,
                123,
            ),
            ("https://x.example/images/456", BooruKind::Philomena, 456),
            ("https://x.example/post/789", BooruKind::Szurubooru, 789),
            ("https://x.example/media/42", BooruKind::Blombooru, 42),
            ("https://x.example/api/media/7", BooruKind::Blombooru, 7),
            ("https://x.example/album/3/media/9", BooruKind::Blombooru, 9),
        ];
        for (u, kind, id) in cases {
            let url = reqwest::Url::parse(u).unwrap();
            let got = detect_booru(&url);
            assert!(
                matches!(got, Some((k, i)) if k as u8 == kind as u8 && i == id),
                "{} -> {:?}",
                u,
                got
            );
        }
        let gel =
            reqwest::Url::parse("https://gelbooru.com/index.php?page=post&s=view&id=55").unwrap();
        assert!(matches!(
            detect_booru(&gel),
            Some((BooruKind::Gelbooru, 55))
        ));
        let plain = reqwest::Url::parse("https://example.com/files/pic.jpg").unwrap();
        assert!(detect_booru(&plain).is_none());
    }

    #[test]
    fn global_ip_checks() {
        use std::net::Ipv4Addr;
        assert!(ip_is_global(&IpAddr::V4(Ipv4Addr::new(8, 8, 8, 8))));
        assert!(!ip_is_global(&IpAddr::V4(Ipv4Addr::new(192, 168, 1, 1))));
        assert!(!ip_is_global(&IpAddr::V4(Ipv4Addr::new(127, 0, 0, 1))));
        assert!(!ip_is_global(&IpAddr::V4(Ipv4Addr::new(100, 64, 0, 1))));
        assert!(!ip_is_global(&IpAddr::V4(Ipv4Addr::new(169, 254, 1, 1))));
    }

    #[test]
    fn disposition_parsing() {
        assert_eq!(
            filename_from_disposition("attachment; filename*=UTF-8''a%20b.jpg").as_deref(),
            Some("a b.jpg")
        );
        assert_eq!(
            filename_from_disposition("attachment; filename=\"x y.png\"").as_deref(),
            Some("x y.png")
        );
    }

    // ---- Property tests (historical invariants) ----

    fn pct_encode_all(s: &str) -> String {
        let mut out = String::new();
        for b in s.bytes() {
            out.push_str(&format!("%{:02X}", b));
        }
        out
    }

    /// Independent spec of the IPv4 global ranges (RFC 6890-style, matching
    /// Python `ipaddress.is_global` for the ranges this code blocks).
    fn expected_v4_global(o: [u8; 4]) -> bool {
        if o[0] == 0 || o[0] == 127 || o[0] >= 240 {
            return false;
        }
        if o[0] == 10 {
            return false;
        }
        if o[0] == 172 && (16..=31).contains(&o[1]) {
            return false;
        }
        if o[0] == 192 && o[1] == 168 {
            return false;
        }
        if o[0] == 169 && o[1] == 254 {
            return false;
        }
        if o[0] == 100 && (64..=127).contains(&o[1]) {
            return false;
        }
        if o[0] == 192 && o[1] == 0 && o[2] == 0 {
            return false;
        }
        if o[0] == 198 && (o[1] == 18 || o[1] == 19) {
            return false;
        }
        if o[0] == 198 && o[1] == 51 && o[2] == 100 {
            return false;
        }
        if o[0] == 203 && o[1] == 0 && o[2] == 113 {
            return false;
        }
        if o[0] >= 224 {
            return false;
        }
        true
    }

    fn expected_v6_global(seg: [u16; 8]) -> bool {
        if seg == [0, 0, 0, 0, 0, 0, 0, 1] || seg == [0; 8] {
            return false; // loopback / unspecified
        }
        if (seg[0] & 0xffc0) == 0xfe80 {
            return false; // link-local fe80::/10
        }
        if (seg[0] & 0xfe00) == 0xfc00 {
            return false; // unique-local fc00::/7
        }
        if (seg[0] & 0xff00) == 0xff00 {
            return false; // multicast
        }
        if seg[0] == 0x2001 && seg[1] == 0x0db8 {
            return false; // documentation
        }
        if seg[..5] == [0, 0, 0, 0, 0] && seg[5] == 0xffff {
            let v4 = [
                (seg[6] >> 8) as u8,
                seg[6] as u8,
                (seg[7] >> 8) as u8,
                seg[7] as u8,
            ];
            return expected_v4_global(v4);
        }
        seg[..5] != [0, 0, 0, 0, 0]
    }

    #[test]
    fn global_ip_boundary_table() {
        let cases: &[(&str, bool)] = &[
            ("8.8.8.8", true),
            ("1.1.1.1", true),
            ("9.255.255.255", true),
            ("11.0.0.0", true),
            ("100.63.255.255", true),
            ("100.64.0.0", false),
            ("100.127.255.255", false),
            ("100.128.0.0", true),
            ("172.15.255.255", true),
            ("172.16.0.0", false),
            ("172.31.255.255", false),
            ("172.32.0.0", true),
            ("192.167.255.255", true),
            ("192.168.0.0", false),
            ("192.168.255.255", false),
            ("192.169.0.0", true),
            ("169.253.0.1", true),
            ("169.254.0.1", false),
            ("169.255.0.1", true),
            ("127.0.0.1", false),
            ("127.255.255.255", false),
            ("10.0.0.1", false),
            ("0.0.0.0", false),
            ("0.255.255.255", false),
            ("223.255.255.255", true),
            ("224.0.0.1", false),
            ("239.255.255.255", false),
            ("240.0.0.1", false),
            ("255.255.255.255", false),
            ("192.0.0.0", false),
            ("192.0.0.255", false),
            ("192.0.1.1", true),
            ("198.17.0.1", true),
            ("198.18.0.1", false),
            ("198.19.0.1", false),
            ("198.20.0.1", true),
            ("198.51.99.1", true),
            ("198.51.100.1", false),
            ("198.51.101.1", true),
            ("203.0.112.1", true),
            ("203.0.113.1", false),
            ("203.0.114.1", true),
            ("::1", false),
            ("::", false),
            ("fe80::1", false),
            ("febf::1", false),
            ("fec0::1", true),
            ("fe7f::1", true),
            ("fc00::1", false),
            ("fdff::1", false),
            ("fbff::1", true),
            ("ff02::1", false),
            ("ff00::1", false),
            ("2001:db8::1", false),
            ("2001:db8:ffff::1", false),
            ("2001:db9::1", true),
            ("2001:db7::1", true),
            ("2606:4700:4700::1111", true),
            ("::ffff:8.8.8.8", true),
            ("::ffff:192.168.1.1", false),
            ("::ffff:127.0.0.1", false),
            ("::ffff:100.64.0.1", false),
            ("::8.8.8.8", false),
        ];
        for (ip_str, expected) in cases {
            let ip: IpAddr = ip_str.parse().unwrap();
            assert_eq!(ip_is_global(&ip), *expected, "{ip_str}");
        }
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(48))]

        /// IPv4 global classification over boundary-focused octets.
        #[test]
        fn prop_ipv4_global_boundaries(
            ai in 0..19usize, bi in 0..21usize, ci in 0..11usize, d in any::<u8>(),
        ) {
            let a_pool = [0u8, 1, 9, 10, 11, 100, 127, 128, 169, 172, 191, 192, 198, 203, 223, 224, 239, 240, 255];
            let b_pool = [0u8, 1, 15, 16, 17, 18, 19, 20, 31, 32, 51, 63, 64, 100, 113, 127, 128, 168, 169, 254, 255];
            let c_pool = [0u8, 1, 99, 100, 101, 112, 113, 114, 168, 254, 255];
            let o = [a_pool[ai % a_pool.len()], b_pool[bi % b_pool.len()], c_pool[ci % c_pool.len()], d];
            assert_eq!(
                ip_is_global(&IpAddr::V4(std::net::Ipv4Addr::from(o))),
                expected_v4_global(o)
            );
        }

        /// IPv6 global classification over arbitrary segments, and the
        /// IPv4-mapped equivalence: mapped v6 is judged by its embedded v4.
        #[test]
        fn prop_ipv6_global_and_mapped_equivalence(
            segs in (any::<u16>(), any::<u16>(), any::<u16>(), any::<u16>(),
                     any::<u16>(), any::<u16>(), any::<u16>(), any::<u16>()),
            v4o in (any::<u8>(), any::<u8>(), any::<u8>(), any::<u8>()),
        ) {
            let arr = [segs.0, segs.1, segs.2, segs.3, segs.4, segs.5, segs.6, segs.7];
            let ip = IpAddr::V6(std::net::Ipv6Addr::from(arr));
            assert_eq!(ip_is_global(&ip), expected_v6_global(arr));

            let mapped = IpAddr::V6(std::net::Ipv6Addr::new(
                0, 0, 0, 0, 0, 0xffff,
                ((v4o.0 as u16) << 8) | v4o.1 as u16,
                ((v4o.2 as u16) << 8) | v4o.3 as u16,
            ));
            assert_eq!(
                ip_is_global(&mapped),
                expected_v4_global([v4o.0, v4o.1, v4o.2, v4o.3])
            );
        }

        /// SSRF validation of IP-literal URLs (no DNS involved): scheme
        /// gate first, then the global-IP verdict — userinfo and explicit
        /// ports do not change the classification.
        #[test]
        fn prop_ssrf_validate_ip_literals(
            a in any::<u8>(), b in any::<u8>(), c in any::<u8>(), d in any::<u8>(),
            v6 in any::<u128>(),
            use_v6 in any::<bool>(),
            scheme_idx in 0..2usize,
            decorate in 0..4u32,
            port in 1..65535u16,
        ) {
            let ip: IpAddr = if use_v6 {
                IpAddr::V6(std::net::Ipv6Addr::from(v6))
            } else {
                IpAddr::V4(std::net::Ipv4Addr::new(a, b, c, d))
            };
            let scheme = ["http", "https"][scheme_idx % 2];
            let host = if ip.is_ipv6() { format!("[{ip}]") } else { ip.to_string() };
            let url_str = match decorate {
                0 => format!("{scheme}://{host}/path/file.jpg"),
                1 => format!("{scheme}://user:pass@{host}/path/file.jpg"),
                2 => format!("{scheme}://{host}:{port}/path/file.jpg"),
                _ => format!("{scheme}://user:pass@{host}:{port}/path/file.jpg"),
            };
            let url = reqwest::Url::parse(&url_str).unwrap();
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            let result = rt.block_on(ssrf_validate(&url, false));
            if ip_is_global(&ip) {
                assert!(result.is_ok(), "{url_str}");
            } else {
                let err = result.expect_err("private/reserved IP must be blocked");
                assert_eq!(err.status, StatusCode::FORBIDDEN);
                assert_eq!(err.detail, K_SSRF);
            }
        }

        /// Non-http(s) schemes are rejected as invalid URLs before any
        /// host classification, for private and global hosts alike.
        #[test]
        fn prop_ssrf_validate_rejects_schemes(
            scheme_idx in 0..5usize,
            a in any::<u8>(), b in any::<u8>(), c in any::<u8>(), d in any::<u8>(),
        ) {
            let schemes = ["ftp", "file", "ssh", "ws", "gopher"];
            let scheme = schemes[scheme_idx % schemes.len()];
            let ip = std::net::Ipv4Addr::new(a, b, c, d);
            let url_str = if scheme == "file" {
                "file:///etc/passwd".to_string()
            } else {
                format!("{scheme}://{ip}/x")
            };
            let url = reqwest::Url::parse(&url_str).unwrap();
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            let err = rt.block_on(ssrf_validate(&url, false)).expect_err("bad scheme");
            assert_eq!(err.status, StatusCode::BAD_REQUEST);
            assert_eq!(err.detail, K_INVALID_URL);
        }

        /// percent_decode: fully-encoded input roundtrips; strings without
        /// '%' are identity; a '%' not followed by two hex digits is kept.
        #[test]
        fn prop_percent_decode_roundtrip(
            chars in prop::collection::vec(any::<char>(), 0..32),
            plain_idxs in prop::collection::vec(0..10usize, 0..24),
            bad in prop::collection::vec(0..5usize, 0..8),
        ) {
            let s: String = chars.into_iter().collect();
            assert_eq!(percent_decode(&pct_encode_all(&s)), s);

            let alphabet = ['a', 'Z', '0', ' ', '/', '?', '#', 'é', '-', '_'];
            let plain = from_indices(&alphabet, plain_idxs);
            assert_eq!(percent_decode(&plain), plain);

            let bad_chars = ['G', 'Z', 'g', '!', ' '];
            let tail: String = bad.iter().map(|i| bad_chars[*i % bad_chars.len()]).collect();
            let with_bad = format!("%{}{tail}", if tail.is_empty() { "G".to_string() } else { String::new() });
            let decoded = percent_decode(&with_bad);
            assert!(decoded.starts_with('%'));
        }

        /// Content-Disposition filename*: RFC5987 percent-encoded values
        /// (including quotes/semicolons/unicode inside the name) roundtrip,
        /// and filename* beats a plain filename in either order.
        #[test]
        fn prop_disposition_star_roundtrip_and_precedence(
            name_chars in prop::collection::vec(any::<char>(), 0..24),
            plain_idxs in prop::collection::vec(0..10usize, 0..16),
            star_first in any::<bool>(),
        ) {
            let name: String = name_chars.into_iter().collect();
            let alphabet = ['a', 'b', ' ', '.', 'é', '%', '=', '"'];
            let plain_name = from_indices(&alphabet, plain_idxs);
            // Plain (quoted) names with '"' cannot be represented unescaped;
            // generate the quoted variant only from quote-free content by
            // filtering the alphabet value deterministically.
            let plain_name: String = plain_name.chars().filter(|c| *c != '"').collect();

            let star_part = format!("filename*=UTF-8''{}", pct_encode_all(&name));
            let header = format!("attachment; {star_part}");
            let expect_star = if name.is_empty() { None } else { Some(name.clone()) };
            assert_eq!(filename_from_disposition(&header), expect_star);

            if !plain_name.is_empty() {
                assert_eq!(
                    filename_from_disposition(&format!("attachment; filename=\"{plain_name}\"")).as_deref(),
                    Some(plain_name.as_str())
                );
                // filename* wins over filename regardless of order.
                let star_name = format!("star-{name}");
                let star_part2 = format!("filename*=UTF-8''{}", pct_encode_all(&star_name));
                let plain_part = format!("filename=\"{plain_name}\"");
                let both = if star_first {
                    format!("attachment; {star_part2}; {plain_part}")
                } else {
                    format!("attachment; {plain_part}; {star_part2}")
                };
                assert_eq!(filename_from_disposition(&both).as_deref(), Some(star_name.as_str()));
            }
        }

        /// Plain (unquoted) disposition filenames and URL-derived filenames.
        #[test]
        fn prop_disposition_plain_and_url_filenames(
            words in prop::collection::vec("[a-z0-9_-]{1,8}", 1..4),
            name_chars in prop::collection::vec(any::<char>(), 0..20),
        ) {
            let plain = words.join(" ");
            assert_eq!(
                filename_from_disposition(&format!("attachment; filename={plain}")).as_deref(),
                Some(plain.as_str())
            );

            let name: String = name_chars.into_iter().collect();
            let url = reqwest::Url::parse(&format!(
                "https://example.com/a/b/{}?download=1",
                pct_encode_all(&name)
            ))
            .unwrap();
            let expect = if name.is_empty() { None } else { Some(name.clone()) };
            assert_eq!(filename_from_url(&url), expect);

            let trailing = reqwest::Url::parse("https://example.com/a/b/").unwrap();
            assert_eq!(filename_from_url(&trailing), None);
            let root = reqwest::Url::parse("https://example.com/").unwrap();
            assert_eq!(filename_from_url(&root), None);
        }

        /// Booru detection templates classify to the right kind+id
        /// (leading zeros in ids parse to the same integer).
        #[test]
        fn prop_booru_detection_templates(
            id in 0..1_000_000_000u64,
            template in 0..12usize,
            zero_pad in any::<bool>(),
        ) {
            let id_str = if zero_pad { format!("{:012}", id) } else { id.to_string() };
            let (url_str, kind) = match template % 12 {
                0 => (format!("https://danbooru.donmai.us/posts/{id_str}"), BooruKind::Danbooru),
                1 => (format!("https://h.example/posts/{id_str}/show?x=1"), BooruKind::Danbooru),
                2 => (format!("https://gelbooru.com/index.php?page=post&s=view&id={id_str}"), BooruKind::Gelbooru),
                3 => (format!("https://h.example/index.php?id={id_str}&s=view&page=post"), BooruKind::Gelbooru),
                4 => (format!("https://h.example/images/{id_str}"), BooruKind::Philomena),
                5 => (format!("https://h.example/post/{id_str}"), BooruKind::Szurubooru),
                6 => (format!("https://h.example/#/post/{id_str}"), BooruKind::Szurubooru),
                7 => (format!("https://h.example/post/view/{id_str}"), BooruKind::Shimmie),
                8 => (format!("https://h.example/index.php/post/view/{id_str}"), BooruKind::Shimmie),
                9 => (format!("https://h.example/media/{id_str}"), BooruKind::Blombooru),
                10 => (format!("https://h.example/api/media/{id_str}"), BooruKind::Blombooru),
                _ => (format!("https://h.example/album/42/media/{id_str}"), BooruKind::Blombooru),
            };
            let url = reqwest::Url::parse(&url_str).unwrap();
            assert_eq!(detect_booru(&url), Some((kind, id as i64)));
        }

        /// Non-booru shapes never detect: missing/non-numeric ids, wrong
        /// query params, lookalike prefixes.
        #[test]
        fn prop_booru_detection_negatives(
            id in 0..1_000_000u64,
            template in 0..10usize,
        ) {
            let url_str = match template % 10 {
                0 => format!("https://h.example/files/{id}.jpg"),
                1 => format!("https://h.example/users/{id}"),
                2 => "https://h.example/posts/".to_string(),
                3 => "https://h.example/posts/abc".to_string(),
                4 => "https://h.example/media/".to_string(),
                5 => format!("https://h.example/mediax/{id}"),
                6 => "https://h.example/images/".to_string(),
                7 => "https://h.example/post/".to_string(),
                8 => "https://h.example/index.php?page=post&s=view".to_string(),
                _ => format!("https://h.example/index.php?page=other&s=view&id={id}"),
            };
            let url = reqwest::Url::parse(&url_str).unwrap();
            assert_eq!(detect_booru(&url), None);
        }

        /// root_domain strips one www./api. prefix (case-insensitive,
        /// trimmed); api_base_for special-cases rule34 and keeps the port
        /// for other hosts.
        #[test]
        fn prop_root_domain_and_api_base(
            domain in "[a-z0-9-]{1,10}\\.[a-z]{2,6}",
            scheme_idx in 0..2usize,
            prefix_idx in 0..5usize,
            port_opt in 0..3u32,
            pad in any::<bool>(),
        ) {
            let prefixes = ["", "www.", "api.", "WWW.", "Api."];
            let prefix = prefixes[prefix_idx % prefixes.len()];
            let host = format!("{prefix}{domain}");
            let shown = if pad { format!("  {host} ") } else { host.clone() };
            assert_eq!(root_domain(&shown), domain);

            let scheme = ["http", "https"][scheme_idx % 2];
            let port_str = match port_opt % 3 {
                0 => String::new(),
                1 => ":8080".to_string(),
                _ => ":8443".to_string(),
            };
            let url = reqwest::Url::parse(&format!("{scheme}://{host}{port_str}/posts/1")).unwrap();
            assert_eq!(api_base_for(&url), format!("{scheme}://{}{port_str}", host.to_lowercase()));

            let r34_hosts = ["rule34.xxx", "www.rule34.xxx", "api.rule34.xxx"];
            let r34_host = r34_hosts[prefix_idx % r34_hosts.len()];
            let url2 = reqwest::Url::parse(&format!("{scheme}://{r34_host}{port_str}/posts/1")).unwrap();
            assert_eq!(api_base_for(&url2), format!("{scheme}://api.rule34.xxx"));
            let _ = domain;
        }

        /// Extension -> MIME guessing and media classification follow the
        /// known tables (case-insensitive extension, last-dot wins).
        #[test]
        fn prop_mime_and_media_classification(
            ext_idx in 0..24usize,
            ct_idx in 0..12usize,
            upper in any::<bool>(),
        ) {
            let exts = [
                "jpg", "jpeg", "png", "gif", "webp", "avif", "bmp", "tiff", "tif",
                "heic", "heif", "mp4", "webm", "m4v", "mov", "mkv", "avi",
                "jxl", "txt", "exe", "", "tar", "svg", "JPG",
            ];
            let ext = exts[ext_idx % exts.len()];
            let shown = if upper { ext.to_uppercase() } else { ext.to_string() };
            let filename = if shown.is_empty() {
                "noext".to_string()
            } else {
                format!("name.{shown}")
            };
            let expect_mime = match ext.to_lowercase().as_str() {
                "jpg" | "jpeg" => "image/jpeg",
                "png" => "image/png",
                "gif" => "image/gif",
                "webp" => "image/webp",
                "avif" => "image/avif",
                "bmp" => "image/bmp",
                "tif" | "tiff" => "image/tiff",
                "heic" => "image/heic",
                "heif" => "image/heif",
                "mp4" | "m4v" => "video/mp4",
                "webm" => "video/webm",
                "mov" => "video/quicktime",
                "mkv" => "video/x-matroska",
                "avi" => "video/x-msvideo",
                _ => "application/octet-stream",
            };
            assert_eq!(guess_mime(&filename), expect_mime);

            let cts = [
                "image/jpeg", "image/png", "image/gif", "image/webp", "image/avif",
                "video/mp4", "video/webm", "video/quicktime",
                "text/html", "application/octet-stream", "image/svg+xml", "",
            ];
            let ct = cts[ct_idx % cts.len()];
            let ext_lower = ext.to_lowercase();
            let expect_media = IMAGE_MIMES.contains(&ct)
                || VIDEO_MIMES.contains(&ct)
                || IMAGE_EXTS.contains(&ext_lower.as_str())
                || VIDEO_EXTS.contains(&ext_lower.as_str());
            assert_eq!(is_media_content(ct, &filename), expect_media);
            let expect_video = VIDEO_MIMES.contains(&ct)
                || VIDEO_EXTS.contains(&ext_lower.as_str());
            assert_eq!(is_video_content(ct, &filename), expect_video);
        }

        /// urlencode: unreserved chars pass through, everything else is
        /// %XX uppercase, and percent_decode inverts it exactly.
        #[test]
        fn prop_urlencode_roundtrip(
            chars in prop::collection::vec(any::<char>(), 0..24),
        ) {
            let s: String = chars.into_iter().collect();
            let enc = urlencode(&s);
            assert_eq!(percent_decode(&enc), s);
            for c in s.chars() {
                if c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | '~') {
                    assert!(enc.contains(c), "unreserved {c} must pass through");
                }
            }
            for piece in enc.split('%').skip(1) {
                let hexpart = &piece[..2.min(piece.len())];
                assert_eq!(hexpart.len(), 2);
                assert!(hexpart.chars().all(|c| c.is_ascii_hexdigit() && !c.is_ascii_lowercase()));
            }
            assert_eq!(urlencode("abcXYZ019-_.~"), "abcXYZ019-_.~");
        }

        /// basename_of strips path/query/fragment and percent-decodes the
        /// last segment.
        #[test]
        fn prop_basename_of(
            name_chars in prop::collection::vec(any::<char>(), 0..20),
        ) {
            let name: String = name_chars.into_iter().collect();
            let s = format!("https://h.example/a/b/{}?q=1#frag", pct_encode_all(&name));
            assert_eq!(basename_of(&s), name);
            assert_eq!(basename_of("https://h.example/a/b/"), "");
        }

        /// Malformed URLs / arbitrary strings never panic any of the
        /// synchronous URL helpers.
        #[test]
        fn prop_malformed_urls_never_panic(
            chars in prop::collection::vec(any::<char>(), 0..80),
        ) {
            let s: String = chars.into_iter().collect();
            let _ = basename_of(&s);
            let _ = percent_decode(&s);
            let _ = filename_from_disposition(&s);
            let _ = digits_after(&s, "/posts/");
            if let Ok(url) = reqwest::Url::parse(&s) {
                let _ = detect_booru(&url);
                let _ = filename_from_url(&url);
                let _ = origin_of(&url);
                let _ = api_base_for(&url);
                let _ = root_domain(url.host_str().unwrap_or(""));
            }
        }
    }

    fn from_indices(alphabet: &[char], idxs: Vec<usize>) -> String {
        idxs.into_iter()
            .map(|i| alphabet[i % alphabet.len()])
            .collect()
    }
}
