//! P2 write path (subset): media upload, metadata/tag PATCH, DELETE.
//! Auth mirrors upstream `require_admin_mode`: cookie sessions also need the
//! `admin_mode` cookie. The write gate accepts `write`/`admin` API keys;
//! the strict admin gate (`require_strict_admin`) accepts `admin` keys only
//! (session cookies pass both gates identically).

use crate::api::{fetch_media_by_id, fetch_media_tags, media_to_json};
use crate::auth;
use crate::media as media_helpers;
use crate::models::MEDIA_COLS;
use crate::search;
use crate::AppState;
use axum::extract::{Multipart, Path, Query, State};
use axum::http::{header, HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use chrono::{DateTime, Utc};
use serde_json::{json, Value};
use sqlx::PgPool;
use std::collections::HashMap;
use std::sync::Arc;

/// Explicit PATCH custom_date parse (upstream `crud.py` →
/// `parse_explicit_custom_date`): broad formats, no candidate bounds.
fn parse_write_custom_date(s: &str) -> Option<DateTime<Utc>> {
    crate::sidecar_parsers::parse_explicit_datetime_str(s.trim())
}

fn err(status: StatusCode, detail: &str) -> Response {
    (status, Json(json!({"detail": detail}))).into_response()
}

async fn pool(state: &Arc<AppState>) -> Result<PgPool, Response> {
    match state.pool.read().await.clone() {
        Some(p) => Ok(p),
        None => Err(err(
            StatusCode::SERVICE_UNAVAILABLE,
            "Database not initialized. Please complete onboarding first.",
        )),
    }
}

fn cookie_value(headers: &HeaderMap, name: &str) -> Option<String> {
    headers
        .get(header::COOKIE)
        .and_then(|v| v.to_str().ok())
        .and_then(|cookie| {
            cookie.split(';').find_map(|part| {
                part.trim()
                    .strip_prefix(&format!("{}=", name))
                    .map(str::to_string)
            })
        })
}

/// CSRF guard for cookie-session authentication (shared by both gates):
/// a cross-origin `Origin` (authority != `Host`), or
/// `Sec-Fetch-Site: cross-site`, is rejected. Only applied when the caller
/// authenticated via the `admin_token` cookie — Bearer/API-key callers are
/// not ambient-authority requests and are unaffected.
fn cookie_csrf_check(headers: &HeaderMap) -> Result<(), Response> {
    if let Some(origin) = headers.get(header::ORIGIN).and_then(|v| v.to_str().ok()) {
        if let Some(host) = headers.get(header::HOST).and_then(|v| v.to_str().ok()) {
            let authority = origin
                .split("://")
                .nth(1)
                .unwrap_or(origin)
                .split('/')
                .next()
                .unwrap_or("")
                .trim();
            if !authority.eq_ignore_ascii_case(host.trim()) {
                return Err(err(StatusCode::FORBIDDEN, "Cross-origin request rejected"));
            }
        }
    }
    if let Some(site) = headers.get("sec-fetch-site").and_then(|v| v.to_str().ok()) {
        if site.trim().eq_ignore_ascii_case("cross-site") {
            return Err(err(StatusCode::FORBIDDEN, "Cross-origin request rejected"));
        }
    }
    Ok(())
}

/// Returns the acting username for an admin/write operation. With
/// `strict = false` (write gate) a session JWT (cookie + `admin_mode`, or
/// Bearer) or an API key with `admin`/`write` permission passes. With
/// `strict = true` only a session JWT or an API key whose permission is
/// exactly `admin` passes — a `write` API key is rejected. Session JWTs
/// must additionally carry the user's current `token_version` (`ver`
/// claim, missing = 0); a mismatch (e.g. after a password change) is
/// unauthenticated. Cookie-authenticated calls are CSRF-checked.
async fn require_admin_inner(
    state: &Arc<AppState>,
    headers: &HeaderMap,
    query: &HashMap<String, String>,
    strict: bool,
) -> Result<String, Response> {
    let pool = pool(state).await?;
    let secret = state.settings.read().await.secret_key();

    // API key presentation
    let mut api_key: Option<String> = query.get("api_key").cloned();
    let mut bearer_token: Option<String> = None;
    if let Some(authz) = headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
    {
        if let Some(t) = authz.strip_prefix("Bearer ") {
            if t.starts_with("blom_") {
                api_key = Some(t.to_string());
            } else {
                bearer_token = Some(t.to_string());
            }
        } else if authz.starts_with("blom_") {
            api_key = Some(authz.to_string());
        }
    }
    if let Some(key) = api_key {
        let hash = auth::hash_api_key(&key);
        let row: Option<(String, String)> = sqlx::query_as(
            "SELECT u.username, k.permission FROM blombooru_api_keys k \
             JOIN blombooru_users u ON u.id = k.user_id \
             WHERE k.key_hash = $1 AND k.is_active = TRUE",
        )
        .bind(&hash)
        .fetch_optional(&pool)
        .await
        .ok()
        .flatten();
        return match row {
            Some((username, perm)) if perm == "admin" || (!strict && perm == "write") => {
                // Best-effort bookkeeping: don't hold the request on this
                // write. A dropped update only affects the displayed
                // last-used time.
                let pool = pool.clone();
                let hash = hash.clone();
                tokio::spawn(async move {
                    let _ = sqlx::query(
                        "UPDATE blombooru_api_keys SET last_used_at = now() WHERE key_hash = $1",
                    )
                    .bind(&hash)
                    .execute(&pool)
                    .await;
                });
                Ok(username)
            }
            Some(_) if strict => Err(err(
                StatusCode::FORBIDDEN,
                "This API key does not have admin access",
            )),
            Some(_) => Err(err(
                StatusCode::FORBIDDEN,
                "This API key has read-only access",
            )),
            None => Err(unauthenticated()),
        };
    }

    // Session JWT (cookie preferred, like upstream)
    let (token, from_cookie) = match cookie_value(headers, "admin_token") {
        Some(t) => (Some(t), true),
        None => (bearer_token, false),
    };
    let Some(token) = token else {
        return Err(unauthenticated());
    };
    if from_cookie {
        cookie_csrf_check(headers)?;
    }
    let Some((sub, ver)) = auth::decode_token_with_version(&token, &secret, auth::now_unix())
    else {
        return Err(unauthenticated());
    };
    let db_ver: Option<(i32,)> = sqlx::query_as(
        "SELECT COALESCE(token_version, 0) FROM blombooru_users WHERE username = $1",
    )
    .bind(&sub)
    .fetch_optional(&pool)
    .await
    .ok()
    .flatten();
    match db_ver {
        Some((current,)) if i64::from(current) == ver => {}
        _ => return Err(unauthenticated()),
    }
    if from_cookie && cookie_value(headers, "admin_mode").as_deref() != Some("true") {
        return Err(err(
            StatusCode::FORBIDDEN,
            "You need to be logged in as the admin to perform this action",
        ));
    }
    Ok(sub)
}

/// Write-level gate: session JWT or `admin`/`write` API key. Content
/// mutations (media/tags/albums/uploads/implications CRUD, AI-tagger
/// predict/jobs/load) use this gate.
pub(crate) async fn require_write_admin(
    state: &Arc<AppState>,
    headers: &HeaderMap,
    query: &HashMap<String, String>,
) -> Result<String, Response> {
    require_admin_inner(state, headers, query, false).await
}

/// Strict admin gate: session JWT (exactly as in the write gate) or an API
/// key with permission `admin` only — `write` keys are rejected. Admin-only
/// handlers (all `/api/admin/*`, API-key CRUD, settings, backup
/// export/import, system update, credential changes, AI-tagger
/// settings/custom-model/model-download, maintenance triggers) use this.
pub(crate) async fn require_strict_admin(
    state: &Arc<AppState>,
    headers: &HeaderMap,
    query: &HashMap<String, String>,
) -> Result<String, Response> {
    require_admin_inner(state, headers, query, true).await
}

fn unauthenticated() -> Response {
    let mut r = err(StatusCode::UNAUTHORIZED, "Not authenticated");
    r.headers_mut()
        .insert(header::WWW_AUTHENTICATE, "Bearer".parse().unwrap());
    r
}

const CATEGORIES: &[&str] = &["general", "artist", "character", "copyright", "meta"];

/// Reject tag tokens that could break out of HTML text/attribute
/// contexts when rendered (defense in depth alongside output escaping).
fn tag_token_is_valid(name: &str) -> bool {
    !name
        .chars()
        .any(|c| matches!(c, '<' | '>' | '"' | '\'' | '&') || c.is_control())
}

/// Parse a tag string/list entries like `artist:foo bar` → (name, category hint).
fn parse_tag_input(inputs: &[String]) -> Vec<(String, Option<String>)> {
    let mut out: Vec<(String, Option<String>)> = Vec::new();
    for raw in inputs {
        for part in raw.split_whitespace() {
            let (name, cat) = match part.split_once(':') {
                Some((prefix, rest))
                    if CATEGORIES.contains(&prefix.to_lowercase().as_str()) && !rest.is_empty() =>
                {
                    (rest.to_lowercase(), Some(prefix.to_lowercase()))
                }
                _ => (part.to_lowercase(), None),
            };
            if !name.is_empty() && !out.iter().any(|(n, _)| n == &name) {
                out.push((name, cat));
            }
        }
    }
    out
}

/// Normalize a shared star-rating payload value: 0.0 clears the rating,
/// 0.5..=5.0 in half steps sets it, anything else is rejected.
fn normalize_stars(v: f64) -> Option<f64> {
    if !v.is_finite() || !(0.0..=5.0).contains(&v) {
        return None;
    }
    let halves = v * 2.0;
    if (halves - halves.round()).abs() > f64::EPSILON {
        return None;
    }
    Some(halves.round() / 2.0)
}

async fn get_or_create_tag(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    name: &str,
    category_hint: Option<&str>,
) -> anyhow::Result<(i32, Option<String>)> {
    let category = category_hint.unwrap_or("general");
    sqlx::query("INSERT INTO blombooru_tags (name, category) VALUES ($1, $2::tagcategoryenum) ON CONFLICT (name) DO NOTHING")
        .bind(name)
        .bind(category)
        .execute(&mut **tx)
        .await?;
    let row: (i32, Option<String>) =
        sqlx::query_as("SELECT id, rating::text FROM blombooru_tags WHERE name = $1")
            .bind(name)
            .fetch_one(&mut **tx)
            .await?;
    Ok(row)
}

pub(crate) async fn recount_tags(pool: &PgPool, ids: &[i32]) {
    if ids.is_empty() {
        return;
    }
    let _ = sqlx::query(
        "UPDATE blombooru_tags SET post_count = (SELECT COUNT(*) FROM blombooru_media_tags mt WHERE mt.tag_id = blombooru_tags.id) WHERE id = ANY($1)",
    )
    .bind(ids)
    .execute(pool)
    .await;
}

pub(crate) async fn invalidate_all(state: &Arc<AppState>) {
    crate::uploads::invalidate_tag_catalog();
    if let Some(c) = &state.cache {
        c.invalidate_prefixes(crate::cache::ALL_PREFIXES).await;
    }
}

pub(crate) fn escalate(current: &str, tag_ratings: &[Option<String>]) -> String {
    let sev = |r: &str| match r {
        "explicit" => 2,
        "questionable" => 1,
        _ => 0,
    };
    let mut best = sev(current);
    for r in tag_ratings.iter().flatten() {
        best = best.max(sev(r));
    }
    match best {
        2 => "explicit".into(),
        1 => "questionable".into(),
        _ => "safe".into(),
    }
}

pub(crate) fn sniff_type(path: &std::path::Path) -> (String, String) {
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_lowercase();
    let mut head = [0u8; 16];
    if let Ok(mut f) = std::fs::File::open(path) {
        use std::io::Read;
        let _ = f.read(&mut head);
    }
    let detected: Option<(&str, &str)> = if head.starts_with(&[0x89, b'P', b'N', b'G']) {
        Some(("image", "image/png"))
    } else if head.starts_with(&[0xFF, 0xD8, 0xFF]) {
        Some(("image", "image/jpeg"))
    } else if head.starts_with(b"GIF8") {
        Some(("gif", "image/gif"))
    } else if &head[0..4] == b"RIFF" && &head[8..12] == b"WEBP" {
        Some(("image", "image/webp"))
    } else if &head[4..8] == b"ftyp" && matches!(&head[8..12], b"avif" | b"avis") {
        Some(("image", "image/avif"))
    } else if &head[0..12] == b"\x00\x00\x00\x0cJXL \x0d\x0a\x87\x0a"
        || head.starts_with(&[0xFF, 0x0A])
    {
        Some(("image", "image/jxl"))
    } else if head[4..8] == *b"ftyp" {
        Some(("video", "video/mp4"))
    } else if head.starts_with(&[0x1A, 0x45, 0xDF, 0xA3]) {
        Some(("video", "video/webm"))
    } else {
        None
    };
    if let Some((ft, mime)) = detected {
        return (ft.to_string(), mime.to_string());
    }
    let pair = |a: &str, b: &str| (a.to_string(), b.to_string());
    match ext.as_str() {
        "png" => pair("image", "image/png"),
        "jpg" | "jpeg" => pair("image", "image/jpeg"),
        "gif" => pair("gif", "image/gif"),
        "webp" => pair("image", "image/webp"),
        "bmp" => pair("image", "image/bmp"),
        "avif" => pair("image", "image/avif"),
        "jxl" => pair("image", "image/jxl"),
        "mp4" | "m4v" => pair("video", "video/mp4"),
        "webm" => pair("video", "video/webm"),
        "mov" => pair("video", "video/quicktime"),
        "mkv" => pair("video", "video/x-matroska"),
        _ => pair("image", "application/octet-stream"),
    }
}

/// Raster bounds mirroring the wallpaper validation in
/// `endpoints_admin.rs` (`MAX_WALLPAPER_DIMENSION`/`MAX_WALLPAPER_PIXELS`):
/// oversized rasters are rejected from their headers before any decode.
const MAX_IMAGE_DIMENSION: u32 = 16384;
const MAX_IMAGE_PIXELS: u64 = 64_000_000;
/// Timeout for short ffprobe/ffmpeg probe + thumbnail operations. Long
/// full-transcode jobs (`run_ffmpeg_transcode`) are deliberately exempt.
const PROBE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);

fn image_dims_exceed(w: u32, h: u32) -> bool {
    w == 0
        || h == 0
        || w > MAX_IMAGE_DIMENSION
        || h > MAX_IMAGE_DIMENSION
        || (w as u64) * (h as u64) > MAX_IMAGE_PIXELS
}

/// Run a short-lived command with a hard timeout (std has no timed wait):
/// stdout/stderr are drained on threads while `try_wait` is polled, and the
/// child is killed once the deadline passes. `None` on timeout or spawn
/// failure. Only for probe/frame/thumbnail-scale commands.
pub(crate) fn run_sync_with_timeout(
    cmd: &mut std::process::Command,
    timeout: std::time::Duration,
) -> Option<std::process::Output> {
    use std::io::Read as _;
    cmd.stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    let mut child = cmd.spawn().ok()?;
    let stdout_thread = child.stdout.take().map(|mut p| {
        std::thread::spawn(move || {
            let mut buf = Vec::new();
            let _ = p.read_to_end(&mut buf);
            buf
        })
    });
    let stderr_thread = child.stderr.take().map(|mut p| {
        std::thread::spawn(move || {
            let mut buf = Vec::new();
            let _ = p.read_to_end(&mut buf);
            buf
        })
    });
    let deadline = std::time::Instant::now() + timeout;
    let status = loop {
        match child.try_wait() {
            Ok(Some(s)) => break Some(s),
            Ok(None) => {
                if std::time::Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    break None;
                }
                std::thread::sleep(std::time::Duration::from_millis(50));
            }
            Err(_) => break None,
        }
    };
    let stdout = stdout_thread
        .and_then(|t| t.join().ok())
        .unwrap_or_default();
    let stderr = stderr_thread
        .and_then(|t| t.join().ok())
        .unwrap_or_default();
    status.map(|s| std::process::Output {
        status: s,
        stdout,
        stderr,
    })
}

/// Thumbnail/dimension fallback for formats the `image` crate cannot
/// decode (JPEG XL) via ffmpeg, mirroring the video thumbnail path.
fn probe_image_ffmpeg(
    path: &std::path::Path,
    thumb_path: &std::path::Path,
) -> (Option<i32>, Option<i32>, bool) {
    let mut dims: (Option<i32>, Option<i32>) = (None, None);
    let mut probe_cmd = std::process::Command::new("ffprobe");
    probe_cmd
        .args(["-v", "quiet", "-print_format", "json", "-show_streams"])
        .arg(path);
    if let Some(out) = run_sync_with_timeout(&mut probe_cmd, PROBE_TIMEOUT) {
        if let Ok(v) = serde_json::from_slice::<Value>(&out.stdout) {
            if let Some(stream) = v.get("streams").and_then(Value::as_array).and_then(|ss| {
                ss.iter()
                    .find(|s| s.get("codec_type").and_then(Value::as_str) == Some("video"))
            }) {
                let w_i = stream.get("width").and_then(Value::as_i64);
                let h_i = stream.get("height").and_then(Value::as_i64);
                dims = (
                    w_i.map(|n| n.clamp(0, i32::MAX as i64) as i32),
                    h_i.map(|n| n.clamp(0, i32::MAX as i64) as i32),
                );
                // Reject oversized rasters before ffmpeg decodes them.
                let exceed = match (w_i, h_i) {
                    (Some(w), Some(h)) => {
                        w < 0
                            || h < 0
                            || w > MAX_IMAGE_DIMENSION as i64
                            || h > MAX_IMAGE_DIMENSION as i64
                            || (w as u64) * (h as u64) > MAX_IMAGE_PIXELS
                    }
                    _ => false,
                };
                if exceed {
                    return (dims.0, dims.1, false);
                }
            }
        }
    }
    let mut cmd = std::process::Command::new("ffmpeg");
    cmd.args(["-y", "-v", "error", "-i"])
        .arg(path)
        .args([
            "-frames:v",
            "1",
            "-vf",
            "scale=320:320:force_original_aspect_ratio=decrease",
            "-c:v",
            "libwebp",
            "-quality",
            "80",
        ])
        .arg(thumb_path);
    let ok = run_sync_with_timeout(&mut cmd, PROBE_TIMEOUT)
        .map(|o| o.status.success() && thumb_path.exists())
        .unwrap_or(false);
    if ok {
        let _ = media_helpers::embed_icc_into_webp_file(path, thumb_path);
    }
    (dims.0, dims.1, ok)
}

pub(crate) fn probe_image(
    path: &std::path::Path,
    thumb_path: &std::path::Path,
) -> (Option<i32>, Option<i32>, bool) {
    // Dimension pre-check from headers only: no full decode (and no
    // decompression-bomb allocation) for oversized rasters. Formats the
    // `image` crate cannot even probe (e.g. JPEG XL) fall through to the
    // ffmpeg path, which applies the same caps to ffprobe dimensions.
    let dims = (|| -> Option<(u32, u32)> {
        let reader = image::ImageReader::open(path)
            .ok()?
            .with_guessed_format()
            .ok()?;
        reader.into_dimensions().ok()
    })();
    let Some((w_px, h_px)) = dims else {
        return probe_image_ffmpeg(path, thumb_path);
    };
    if image_dims_exceed(w_px, h_px) {
        return (
            Some(w_px.min(i32::MAX as u32) as i32),
            Some(h_px.min(i32::MAX as u32) as i32),
            false,
        );
    }
    // Decode with an explicit allocation limit (the `image` default);
    // the dimension/pixel caps above are the binding constraint.
    let img = (|| -> Option<image::DynamicImage> {
        let mut reader = image::ImageReader::open(path)
            .ok()?
            .with_guessed_format()
            .ok()?;
        let mut limits = image::Limits::default();
        limits.max_alloc = Some(512 * 1024 * 1024);
        reader.limits(limits);
        reader.decode().ok()
    })();
    let Some(img) = img else {
        return probe_image_ffmpeg(path, thumb_path);
    };
    let (w, h) = (Some(img.width() as i32), Some(img.height() as i32));
    let thumb = img.thumbnail(320, 320);
    let mut cursor = std::io::Cursor::new(Vec::new());
    // Keep the source ICC profile in the thumbnail (image-crate WebP
    // encoding drops it; browsers would render Adobe RGB / P3 pixels
    // as sRGB). Fail-open: unchanged bytes when no profile is found.
    let encoded = if thumb
        .write_to(&mut cursor, image::ImageFormat::WebP)
        .is_ok()
    {
        Some(media_helpers::webp_bytes_with_source_icc(
            path,
            &cursor.into_inner(),
        ))
    } else {
        None
    };
    let ok = encoded
        .map(|bytes| std::fs::write(thumb_path, bytes).is_ok())
        .unwrap_or(false);
    (w, h, ok)
}

pub(crate) async fn probe_video(
    path: &std::path::Path,
    thumb_path: &std::path::Path,
) -> (Option<i32>, Option<i32>, Option<f64>, bool) {
    let mut probe_cmd = tokio::process::Command::new("ffprobe");
    probe_cmd
        .args([
            "-v",
            "quiet",
            "-print_format",
            "json",
            "-show_streams",
            "-show_format",
        ])
        .arg(path)
        .kill_on_drop(true);
    let Ok(out) = tokio::time::timeout(PROBE_TIMEOUT, probe_cmd.output()).await else {
        return (None, None, None, false);
    };
    let Ok(out) = out else {
        return (None, None, None, false);
    };
    let Ok(v) = serde_json::from_slice::<Value>(&out.stdout) else {
        return (None, None, None, false);
    };
    let stream = v.get("streams").and_then(Value::as_array).and_then(|ss| {
        ss.iter()
            .find(|s| s.get("codec_type").and_then(Value::as_str) == Some("video"))
    });
    let w = stream
        .and_then(|s| s.get("width"))
        .and_then(Value::as_i64)
        .map(|n| n as i32);
    let h = stream
        .and_then(|s| s.get("height"))
        .and_then(Value::as_i64)
        .map(|n| n as i32);
    let duration = v
        .get("format")
        .and_then(|f| f.get("duration"))
        .and_then(Value::as_str)
        .and_then(|d| d.parse::<f64>().ok());
    let mut thumb_cmd = tokio::process::Command::new("ffmpeg");
    thumb_cmd
        .args(["-y", "-v", "error", "-ss", "0", "-i"])
        .arg(path)
        .args([
            "-frames:v",
            "1",
            "-vf",
            "scale=320:320:force_original_aspect_ratio=decrease",
            "-c:v",
            "libwebp",
            "-quality",
            "80",
        ])
        .arg(thumb_path)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .kill_on_drop(true);
    let thumb_ok = match tokio::time::timeout(PROBE_TIMEOUT, thumb_cmd.status()).await {
        Ok(Ok(s)) => s.success() && thumb_path.exists(),
        _ => false,
    };
    if thumb_ok {
        let _ = media_helpers::embed_icc_into_webp_file(path, thumb_path);
    }
    (w, h, duration, thumb_ok)
}

pub(crate) async fn build_detail_json(pool: &PgPool, id: i32) -> Option<Value> {
    let media = fetch_media_by_id(pool, id).await?;
    let tags_map = fetch_media_tags(pool, &[id]).await;
    let stars_map = crate::api::fetch_stars_map(pool, &[id]).await;
    let mut result = media_to_json(&media, tags_map.get(&id));
    result["stars"] = json!(stars_map.get(&id).copied());
    result["share_ai_metadata"] = json!(media.share_ai_metadata.unwrap_or(false));
    result["description_html"] = match &media.description {
        Some(d) if !d.is_empty() => {
            let esc = d
                .replace('&', "&amp;")
                .replace('<', "&lt;")
                .replace('>', "&gt;");
            json!(format!("<p>{}</p>", esc))
        }
        _ => Value::Null,
    };
    let hierarchy: Vec<crate::models::MediaRow> = if let Some(parent_id) = media.parent_id {
        sqlx::query_as(&format!(
            "SELECT {} FROM blombooru_media m WHERE m.id = $1 OR m.parent_id = $1 \
             ORDER BY CASE WHEN m.id = $1 THEN 0 ELSE 1 END, m.parent_sort_position ASC NULLS LAST, m.id ASC",
            MEDIA_COLS
        ))
        .bind(parent_id)
        .fetch_all(pool)
        .await
        .unwrap_or_default()
    } else {
        sqlx::query_as(&format!(
            "SELECT {} FROM blombooru_media m WHERE m.parent_id = $1 \
             ORDER BY m.parent_sort_position ASC NULLS LAST, m.id ASC",
            MEDIA_COLS
        ))
        .bind(id)
        .fetch_all(pool)
        .await
        .unwrap_or_default()
    };
    let hier_ids: Vec<i32> = hierarchy.iter().map(|r| r.id).collect();
    let hier_tags = fetch_media_tags(pool, &hier_ids).await;
    result["hierarchy"] = json!(hierarchy
        .iter()
        .map(|m| media_to_json(m, hier_tags.get(&m.id)))
        .collect::<Vec<_>>());
    Some(result)
}

#[allow(clippy::too_many_arguments)]
pub(crate) async fn process_and_insert(
    pool: &PgPool,
    base_dir: &std::path::Path,
    file_path: &std::path::Path,
    unique_filename: &str,
    rating_input: &str,
    tags_str: &str,
    source: Option<&str>,
    description: Option<&str>,
    album_ids: &[i32],
) -> Result<i32, (StatusCode, String)> {
    process_and_insert_with_hash(
        pool,
        base_dir,
        file_path,
        unique_filename,
        rating_input,
        tags_str,
        source,
        description,
        album_ids,
        None,
    )
    .await
}

/// `process_and_insert` with an optional hash the caller already computed
/// while streaming/assembling the file, avoiding a second full-file read.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn process_and_insert_with_hash(
    pool: &PgPool,
    base_dir: &std::path::Path,
    file_path: &std::path::Path,
    unique_filename: &str,
    rating_input: &str,
    tags_str: &str,
    source: Option<&str>,
    description: Option<&str>,
    album_ids: &[i32],
    precomputed_hash: Option<&str>,
) -> Result<i32, (StatusCode, String)> {
    let hash = match precomputed_hash {
        Some(h) => h.to_string(),
        None => {
            let p = file_path.to_path_buf();
            tokio::task::spawn_blocking(move || media_helpers::hash_file_md5(&p))
                .await
                .map_err(|_| {
                    (
                        StatusCode::INTERNAL_SERVER_ERROR,
                        "hash task failed".to_string(),
                    )
                })?
                .map_err(|e| {
                    (
                        StatusCode::INTERNAL_SERVER_ERROR,
                        format!("hash failed: {}", e),
                    )
                })?
        }
    };
    if let Ok(Some((existing_name,))) =
        sqlx::query_as::<_, (String,)>("SELECT filename FROM blombooru_media WHERE hash = $1")
            .bind(&hash)
            .fetch_optional(pool)
            .await
            .map(|o| o.map(|r| (r.0,)))
    {
        return Err((
            StatusCode::CONFLICT,
            format!("Media already exists (duplicate of {})", existing_name),
        ));
    }

    let (file_type, mime_type) = sniff_type(file_path);
    let stem = std::path::Path::new(unique_filename)
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_default();
    let thumb_name = format!("{}.webp", stem);
    let thumb_path = base_dir.join("media/thumbnails").join(&thumb_name);
    let _ = tokio::fs::create_dir_all(thumb_path.parent().unwrap()).await;

    let file_size = tokio::fs::metadata(file_path)
        .await
        .map(|m| m.len() as i64)
        .ok();
    let (width, height, duration, thumb_ok) = if file_type == "video" {
        probe_video(file_path, &thumb_path).await
    } else {
        let fp = file_path.to_path_buf();
        let tp = thumb_path.clone();
        tokio::task::spawn_blocking(move || {
            let (w, h, ok) = probe_image(&fp, &tp);
            (w, h, None, ok)
        })
        .await
        .map_err(|_| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                "probe task failed".into(),
            )
        })?
    };
    let thumbnail_rel = if thumb_ok {
        Some(format!("media/thumbnails/{}", thumb_name))
    } else {
        let _ = tokio::fs::remove_file(&thumb_path).await;
        None
    };

    let rel_path = file_path
        .strip_prefix(base_dir)
        .map(|p| p.to_string_lossy().replace('\\', "/"))
        .unwrap_or_else(|_| format!("media/original/{}", unique_filename));

    let rating = search::normalize_rating(rating_input)
        .unwrap_or("safe")
        .to_string();
    let parsed_tags: Vec<(String, Option<String>)> = parse_tag_input(&[tags_str.to_string()])
        .into_iter()
        .filter(|(name, _)| tag_token_is_valid(name))
        .collect();

    let mut tx = pool
        .begin()
        .await
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    let mut tag_ratings: Vec<Option<String>> = Vec::new();
    let mut created_tags: Vec<(i32, Option<String>)> = Vec::new();
    for (name, cat) in &parsed_tags {
        match get_or_create_tag(&mut tx, name, cat.as_deref()).await {
            Ok((tid, tr)) => {
                tag_ratings.push(tr.clone());
                created_tags.push((tid, tr));
            }
            Err(e) => return Err((StatusCode::INTERNAL_SERVER_ERROR, e.to_string())),
        }
    }
    let final_rating = escalate(&rating, &tag_ratings);

    let media_id: i32 = sqlx::query_scalar(
        "INSERT INTO blombooru_media (filename, path, transcoded_path, thumbnail_path, hash, file_type, mime_type, file_size, width, height, duration, rating, source, description) \
         VALUES ($1,$2,NULL,$3,$4,$5::filetypeenum,$6,$7,$8,$9,$10,$11::ratingenum,$12,$13) RETURNING id",
    )
    .bind(unique_filename)
    .bind(&rel_path)
    .bind(&thumbnail_rel)
    .bind(&hash)
    .bind(&file_type)
    .bind(&mime_type)
    .bind(file_size)
    .bind(width)
    .bind(height)
    .bind(duration)
    .bind(&final_rating)
    .bind(source.filter(|s| !s.is_empty()))
    .bind(description.filter(|s| !s.is_empty()))
    .fetch_one(&mut *tx)
    .await
    .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;

    for (tid, _) in &created_tags {
        let _ = sqlx::query("INSERT INTO blombooru_media_tags (media_id, tag_id) VALUES ($1,$2) ON CONFLICT DO NOTHING")
            .bind(media_id)
            .bind(tid)
            .execute(&mut *tx)
            .await;
    }
    for aid in album_ids {
        let exists: Option<(i32,)> =
            sqlx::query_as("SELECT id FROM blombooru_albums WHERE id = $1")
                .bind(aid)
                .fetch_optional(&mut *tx)
                .await
                .ok()
                .flatten();
        if exists.is_some() {
            let _ = sqlx::query("INSERT INTO blombooru_album_media (album_id, media_id) VALUES ($1,$2) ON CONFLICT DO NOTHING")
                .bind(aid)
                .bind(media_id)
                .execute(&mut *tx)
                .await;
        }
    }
    tx.commit()
        .await
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    let tag_ids: Vec<i32> = created_tags.iter().map(|(id, _)| *id).collect();
    recount_tags(pool, &tag_ids).await;
    Ok(media_id)
}

/// Legacy single-request uploads are streamed to disk with the same generous
/// cap as session uploads (10GB).
const MAX_LEGACY_UPLOAD_BYTES: u64 = 10 * 1024 * 1024 * 1024;

pub async fn upload_media(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Query(params): Query<HashMap<String, String>>,
    mut multipart: Multipart,
) -> Response {
    if let Err(r) = require_write_admin(&state, &headers, &params).await {
        return r;
    }
    let pool = match pool(&state).await {
        Ok(p) => p,
        Err(r) => return r,
    };
    let base_dir = state.settings.read().await.base_dir.clone();
    let original_dir = base_dir.join("media").join("original");
    let _ = tokio::fs::create_dir_all(&original_dir).await;

    let mut staged_file: Option<(std::path::PathBuf, String)> = None;
    let mut rating = "safe".to_string();
    let mut tags = String::new();
    let mut source: Option<String> = None;
    let mut description: Option<String> = None;
    let mut album_ids: Vec<i32> = Vec::new();
    let mut scanned_path: Option<String> = None;

    while let Ok(Some(field)) = multipart.next_field().await {
        match field.name() {
            Some("file") | Some("upload") => {
                let file_name = field.file_name().map(str::to_string);
                if let Some((old, _)) = staged_file.take() {
                    let _ = tokio::fs::remove_file(&old).await;
                }
                // Stream to a temp file next to the final destination instead
                // of buffering the whole multipart field in RAM.
                let tmp = original_dir.join(format!(".upload-{}", crate::uploads::new_session_id()));
                let mut out = match tokio::fs::File::create(&tmp).await {
                    Ok(f) => f,
                    Err(e) => {
                        return err(
                            StatusCode::INTERNAL_SERVER_ERROR,
                            &format!("write failed: {}", e),
                        )
                    }
                };
                match crate::uploads::stream_field_to_file(
                    field,
                    &mut out,
                    MAX_LEGACY_UPLOAD_BYTES,
                )
                .await
                {
                    Ok(_) => {
                        staged_file = Some((tmp, file_name.unwrap_or_else(|| "file".into())));
                    }
                    Err(e) => {
                        let _ = tokio::fs::remove_file(&tmp).await;
                        return match e {
                            crate::uploads::PartStreamError::TooLarge => err(
                                StatusCode::BAD_REQUEST,
                                "File exceeds maximum upload size (10GB)",
                            ),
                            crate::uploads::PartStreamError::Read(e) => {
                                err(StatusCode::BAD_REQUEST, &e)
                            }
                            crate::uploads::PartStreamError::Write(e) => err(
                                StatusCode::INTERNAL_SERVER_ERROR,
                                &format!("write failed: {}", e),
                            ),
                        };
                    }
                }
            }
            Some("rating") => {
                if let Ok(t) = field.text().await {
                    rating = t;
                }
            }
            Some("tags") => {
                if let Ok(t) = field.text().await {
                    tags = t;
                }
            }
            Some("source") => {
                if let Ok(t) = field.text().await {
                    source = Some(t);
                }
            }
            Some("description") => {
                if let Ok(t) = field.text().await {
                    description = Some(t);
                }
            }
            Some("album_ids") => {
                if let Ok(t) = field.text().await {
                    album_ids = t.split(',').filter_map(|s| s.trim().parse().ok()).collect();
                }
            }
            Some("scanned_path") => {
                if let Ok(t) = field.text().await {
                    scanned_path = Some(t);
                }
            }
            _ => {}
        }
    }
    if scanned_path.is_some() {
        if let Some((tmp, _)) = staged_file.take() {
            let _ = tokio::fs::remove_file(&tmp).await;
        }
    }

    let (file_path, unique_filename, was_scanned) = if let Some(sp) = &scanned_path {
        let p = std::path::PathBuf::from(sp);
        if !p.is_absolute() {
            return err(StatusCode::BAD_REQUEST, "Invalid file path");
        }
        let canon = match tokio::fs::canonicalize(&p).await {
            Ok(c) => c,
            Err(_) => return err(StatusCode::NOT_FOUND, "File not found"),
        };
        let orig_canon = tokio::fs::canonicalize(&original_dir)
            .await
            .unwrap_or_else(|_| original_dir.clone());
        if !canon.starts_with(&orig_canon) {
            return err(StatusCode::FORBIDDEN, "Access denied");
        }
        let name = canon
            .file_name()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_default();
        (canon, name, true)
    } else {
        let Some((tmp, fname)) = staged_file else {
            return err(
                StatusCode::BAD_REQUEST,
                "Either file or scanned_path is required",
            );
        };
        let unique = media_helpers::get_unique_filename(&original_dir, &fname);
        let dest = original_dir.join(&unique);
        if let Err(e) = tokio::fs::rename(&tmp, &dest).await {
            let _ = tokio::fs::remove_file(&tmp).await;
            return err(
                StatusCode::INTERNAL_SERVER_ERROR,
                &format!("write failed: {}", e),
            );
        }
        (dest, unique, false)
    };

    match process_and_insert(
        &pool,
        &base_dir,
        &file_path,
        &unique_filename,
        &rating,
        &tags,
        source.as_deref(),
        description.as_deref(),
        &album_ids,
    )
    .await
    {
        Ok(id) => {
            invalidate_all(&state).await;
            match build_detail_json(&pool, id).await {
                Some(mut v) => {
                    v["near_duplicates"] = json!([]);
                    Json(v).into_response()
                }
                None => err(StatusCode::INTERNAL_SERVER_ERROR, "Upload failed"),
            }
        }
        Err((status, detail)) => {
            if !was_scanned {
                let _ = tokio::fs::remove_file(&file_path).await;
                let stem = std::path::Path::new(&unique_filename)
                    .file_stem()
                    .map(|s| s.to_string_lossy().into_owned())
                    .unwrap_or_default();
                let _ = tokio::fs::remove_file(
                    base_dir
                        .join("media/thumbnails")
                        .join(format!("{}.webp", stem)),
                )
                .await;
            }
            err(status, &detail)
        }
    }
}

pub async fn patch_media(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(id): Path<i32>,
    Query(params): Query<HashMap<String, String>>,
    Json(payload): Json<Value>,
) -> Response {
    let username = match require_write_admin(&state, &headers, &params).await {
        Ok(u) => u,
        Err(r) => return r,
    };
    let pool = match pool(&state).await {
        Ok(p) => p,
        Err(r) => return r,
    };
    let Some(existing) = fetch_media_by_id(&pool, id).await else {
        return err(StatusCode::NOT_FOUND, "Media not found");
    };

    let mut tx = match pool.begin().await {
        Ok(t) => t,
        Err(e) => return err(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string()),
    };

    if let Some(r) = payload.get("rating").and_then(Value::as_str) {
        match search::normalize_rating(r) {
            Some(norm) => {
                let _ =
                    sqlx::query("UPDATE blombooru_media SET rating = $1::ratingenum WHERE id = $2")
                        .bind(norm)
                        .bind(id)
                        .execute(&mut *tx)
                        .await;
            }
            None => return err(StatusCode::UNPROCESSABLE_ENTITY, "Invalid rating"),
        }
    }
    if payload
        .as_object()
        .map(|o| o.contains_key("stars"))
        .unwrap_or(false)
    {
        // Shared star rating: null/0 clears, 0.5..=5.0 (half steps) sets.
        let stars_update: Option<Option<f64>> = match payload.get("stars") {
            Some(Value::Null) => Some(None),
            Some(Value::Number(n)) => n.as_f64().and_then(normalize_stars).map(Some),
            _ => None,
        };
        match stars_update {
            Some(None) => {
                let _ = sqlx::query("DELETE FROM blombooru_media_stars WHERE media_id = $1")
                    .bind(id)
                    .execute(&mut *tx)
                    .await;
            }
            Some(Some(stars)) if stars > 0.0 => {
                let _ = sqlx::query(
                    "INSERT INTO blombooru_media_stars (media_id, stars, updated_by, updated_at) \
                     VALUES ($1, $2, $3, now()) \
                     ON CONFLICT (media_id) DO UPDATE SET stars = EXCLUDED.stars, \
                     updated_by = EXCLUDED.updated_by, updated_at = now()",
                )
                .bind(id)
                .bind(stars)
                .bind(&username)
                .execute(&mut *tx)
                .await;
            }
            Some(Some(_)) => {
                let _ = sqlx::query("DELETE FROM blombooru_media_stars WHERE media_id = $1")
                    .bind(id)
                    .execute(&mut *tx)
                    .await;
            }
            None => return err(StatusCode::UNPROCESSABLE_ENTITY, "Invalid stars rating"),
        }
    }
    if payload
        .as_object()
        .map(|o| o.contains_key("source"))
        .unwrap_or(false)
    {
        let v = payload
            .get("source")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty());
        let _ = sqlx::query("UPDATE blombooru_media SET source = $1 WHERE id = $2")
            .bind(v)
            .bind(id)
            .execute(&mut *tx)
            .await;
    }
    if payload
        .as_object()
        .map(|o| o.contains_key("description"))
        .unwrap_or(false)
    {
        let v = payload
            .get("description")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty());
        let _ = sqlx::query("UPDATE blombooru_media SET description = $1 WHERE id = $2")
            .bind(v)
            .bind(id)
            .execute(&mut *tx)
            .await;
        if v.is_none() {
            let _ = sqlx::query(
                "UPDATE blombooru_media SET description_enlarged = FALSE WHERE id = $1",
            )
            .bind(id)
            .execute(&mut *tx)
            .await;
        }
    }
    if let Some(b) = payload.get("description_enlarged").and_then(Value::as_bool) {
        let _ = sqlx::query("UPDATE blombooru_media SET description_enlarged = $1 WHERE id = $2")
            .bind(b)
            .bind(id)
            .execute(&mut *tx)
            .await;
    }
    if payload
        .as_object()
        .map(|o| o.contains_key("parent_id"))
        .unwrap_or(false)
    {
        match payload.get("parent_id") {
            Some(Value::Null) => {
                let _ = sqlx::query("UPDATE blombooru_media SET parent_id = NULL WHERE id = $1")
                    .bind(id)
                    .execute(&mut *tx)
                    .await;
            }
            Some(Value::Number(n)) => {
                if let Some(pid) = n.as_i64().map(|v| v as i32) {
                    if pid == id {
                        return err(
                            StatusCode::UNPROCESSABLE_ENTITY,
                            "Media cannot be its own parent",
                        );
                    }
                    let parent: Option<(i32,)> =
                        sqlx::query_as("SELECT id FROM blombooru_media WHERE id = $1")
                            .bind(pid)
                            .fetch_optional(&mut *tx)
                            .await
                            .ok()
                            .flatten();
                    if parent.is_none() {
                        return err(StatusCode::NOT_FOUND, "Parent media not found");
                    }
                    let _ = sqlx::query("UPDATE blombooru_media SET parent_id = $1 WHERE id = $2")
                        .bind(pid)
                        .bind(id)
                        .execute(&mut *tx)
                        .await;
                }
            }
            _ => {}
        }
    }
    if payload
        .as_object()
        .map(|o| o.contains_key("custom_date"))
        .unwrap_or(false)
    {
        let parsed: Option<DateTime<Utc>> = match payload.get("custom_date") {
            Some(Value::Null) => Some(existing.uploaded_at),
            Some(Value::String(s)) if s.trim().is_empty() => Some(existing.uploaded_at),
            // Explicit user custom_date (upstream crud.py): broad format
            // coverage without automatic-detection bounds, via the shared
            // explicit parser. Zero/partial dates are rejected there.
            Some(Value::String(s)) => parse_write_custom_date(s),
            _ => None,
        };
        match parsed {
            Some(dt) => {
                let _ = sqlx::query("UPDATE blombooru_media SET custom_date = $1 WHERE id = $2")
                    .bind(dt)
                    .bind(id)
                    .execute(&mut *tx)
                    .await;
            }
            None => {
                return err(
                    StatusCode::UNPROCESSABLE_ENTITY,
                    "Invalid custom_date format",
                )
            }
        }
    }

    let mut affected: Vec<i32> = Vec::new();
    if let Some(tags_val) = payload.get("tags") {
        if !tags_val.is_null() {
            let inputs: Vec<String> = match tags_val {
                Value::Array(arr) => arr
                    .iter()
                    .filter_map(|v| v.as_str().map(str::to_string))
                    .collect(),
                Value::String(s) => vec![s.clone()],
                _ => Vec::new(),
            };
            let parsed = parse_tag_input(&inputs);
            let old_ids: Vec<i32> =
                sqlx::query_scalar("SELECT tag_id FROM blombooru_media_tags WHERE media_id = $1")
                    .bind(id)
                    .fetch_all(&mut *tx)
                    .await
                    .unwrap_or_default();
            let mut new_ids: Vec<i32> = Vec::new();
            let mut new_ratings: Vec<Option<String>> = Vec::new();
            for (name, cat) in &parsed {
                match get_or_create_tag(&mut tx, name, cat.as_deref()).await {
                    Ok((tid, tr)) => {
                        new_ids.push(tid);
                        new_ratings.push(tr);
                    }
                    Err(e) => return err(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string()),
                }
            }
            for old in &old_ids {
                if !new_ids.contains(old) {
                    let _ = sqlx::query(
                        "DELETE FROM blombooru_media_tags WHERE media_id = $1 AND tag_id = $2",
                    )
                    .bind(id)
                    .bind(old)
                    .execute(&mut *tx)
                    .await;
                }
            }
            for nid in &new_ids {
                let _ = sqlx::query("INSERT INTO blombooru_media_tags (media_id, tag_id) VALUES ($1,$2) ON CONFLICT DO NOTHING")
                    .bind(id)
                    .bind(nid)
                    .execute(&mut *tx)
                    .await;
            }
            affected.extend(old_ids.iter().chain(new_ids.iter()).copied());
            if payload.get("rating").is_none() {
                let esc = escalate(&existing.rating, &new_ratings);
                if esc != existing.rating {
                    let _ = sqlx::query(
                        "UPDATE blombooru_media SET rating = $1::ratingenum WHERE id = $2",
                    )
                    .bind(&esc)
                    .bind(id)
                    .execute(&mut *tx)
                    .await;
                }
            }
        }
    }

    if let Err(e) = tx.commit().await {
        return err(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string());
    }
    affected.sort();
    affected.dedup();
    recount_tags(&pool, &affected).await;
    invalidate_all(&state).await;
    match build_detail_json(&pool, id).await {
        Some(v) => Json(v).into_response(),
        None => err(StatusCode::INTERNAL_SERVER_ERROR, "Update failed"),
    }
}

pub async fn delete_media(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(id): Path<i32>,
    Query(params): Query<HashMap<String, String>>,
) -> Response {
    if let Err(r) = require_write_admin(&state, &headers, &params).await {
        return r;
    }
    let pool = match pool(&state).await {
        Ok(p) => p,
        Err(r) => return r,
    };
    let Some(media) = fetch_media_by_id(&pool, id).await else {
        return err(StatusCode::NOT_FOUND, "Media not found");
    };
    let tag_ids: Vec<i32> =
        sqlx::query_scalar("SELECT tag_id FROM blombooru_media_tags WHERE media_id = $1")
            .bind(id)
            .fetch_all(&pool)
            .await
            .unwrap_or_default();
    let base_dir = state.settings.read().await.base_dir.clone();
    for rel in [
        &media.path,
        media.transcoded_path.as_deref().unwrap_or(""),
        media.thumbnail_path.as_deref().unwrap_or(""),
    ] {
        if !rel.is_empty() {
            match media_helpers::contained_path(&base_dir, rel) {
                Some(path) => {
                    let _ = tokio::fs::remove_file(path).await;
                }
                None => {
                    tracing::warn!(
                        "delete_media: skipping removal of path outside base_dir: {}",
                        rel
                    );
                }
            }
        }
    }
    let _ =
        sqlx::query("UPDATE blombooru_media SET parent_sort_position = NULL WHERE parent_id = $1")
            .bind(id)
            .execute(&pool)
            .await;
    if let Err(e) = sqlx::query("DELETE FROM blombooru_media WHERE id = $1")
        .bind(id)
        .execute(&pool)
        .await
    {
        return err(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string());
    }
    recount_tags(&pool, &tag_ids).await;
    invalidate_all(&state).await;
    Json(json!({"message": "Media deleted successfully"})).into_response()
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::{Datelike, NaiveDate, TimeZone};
    use proptest::prelude::*;

    #[test]
    fn normalize_stars_half_steps() {
        assert_eq!(normalize_stars(0.0), Some(0.0));
        assert_eq!(normalize_stars(0.5), Some(0.5));
        assert_eq!(normalize_stars(2.5), Some(2.5));
        assert_eq!(normalize_stars(5.0), Some(5.0));
        assert_eq!(normalize_stars(0.25), None);
        assert_eq!(normalize_stars(3.3), None);
        assert_eq!(normalize_stars(5.5), None);
        assert_eq!(normalize_stars(-1.0), None);
        assert_eq!(normalize_stars(f64::NAN), None);
        assert_eq!(normalize_stars(f64::INFINITY), None);
    }

    #[test]
    fn write_custom_date_explicit_semantics() {
        // Explicit picks keep upstream parse_explicit_custom_date
        // semantics: vintage/future years pass, zero dates do not.
        assert!(parse_write_custom_date("2024-01-15 12:30:45").is_some());
        assert!(parse_write_custom_date("1890-05-01").is_some());
        assert!(parse_write_custom_date("2090-01-01").is_some());
        assert!(parse_write_custom_date("0000-00-00 00:00:00").is_none());
        assert!(parse_write_custom_date("not-a-date").is_none());
    }

    // --- proptest: PATCH custom_date explicit-vs-automatic semantics ---

    fn expected_utc(
        y: i32,
        mo: u32,
        d: u32,
        h: u32,
        mi: u32,
        se: u32,
        offset_minutes: i64,
    ) -> DateTime<Utc> {
        let naive = NaiveDate::from_ymd_opt(y, mo, d)
            .unwrap()
            .and_hms_opt(h, mi, se)
            .unwrap()
            - chrono::Duration::minutes(offset_minutes);
        Utc.from_utc_datetime(&naive)
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(48))]

        #[test]
        fn prop_write_explicit_formats_round_trip(
            y in 1800i32..2201,
            mo in 1u32..13,
            d in 1u32..29,
            h in 0u32..24,
            mi in 0u32..60,
            se in 0u32..60,
            variant in 0u8..9,
        ) {
            let (s, exp_naive) = match variant {
                0 => (
                    format!("{:04}-{:02}-{:02}", y, mo, d),
                    (y, mo, d, 0, 0, 0),
                ),
                1 => (
                    format!("{:04}-{:02}-{:02}T{:02}:{:02}", y, mo, d, h, mi),
                    (y, mo, d, h, mi, 0),
                ),
                2 => (
                    format!("{:04}-{:02}-{:02} {:02}:{:02}:{:02}", y, mo, d, h, mi, se),
                    (y, mo, d, h, mi, se),
                ),
                3 => (
                    format!("{:04}-{:02}-{:02}T{:02}:{:02}:{:02}Z", y, mo, d, h, mi, se),
                    (y, mo, d, h, mi, se),
                ),
                4 => (
                    format!("{:04}-{:02}-{:02}T{:02}:{:02}:{:02}+00:00", y, mo, d, h, mi, se),
                    (y, mo, d, h, mi, se),
                ),
                5 => (format!("{:04}{:02}{:02}", y, mo, d), (y, mo, d, 0, 0, 0)),
                6 => (
                    format!("{:04}{:02}{:02}T{:02}{:02}{:02}", y, mo, d, h, mi, se),
                    (y, mo, d, h, mi, se),
                ),
                7 => (format!("{:02}/{:02}/{:04}", mo, d, y), (y, mo, d, 0, 0, 0)),
                _ => (
                    format!("{:04}:{:02}:{:02} {:02}:{:02}:{:02}", y, mo, d, h, mi, se),
                    (y, mo, d, h, mi, se),
                ),
            };
            let (ey, emo, ed, eh, emi, ese) = exp_naive;
            let expected = expected_utc(ey, emo, ed, eh, emi, ese, 0);
            prop_assert_eq!(parse_write_custom_date(&s), Some(expected), "input {:?}", s);
            // The write parser is the explicit parser: identical results.
            prop_assert_eq!(
                parse_write_custom_date(&s),
                crate::update_source::parse_explicit_date(&s)
            );
        }

        #[test]
        fn prop_write_explicit_offset_is_converted_to_utc(
            y in 1800i32..2201,
            mo in 1u32..13,
            d in 1u32..29,
            h in 0u32..24,
            mi in 0u32..60,
            se in 0u32..60,
            off_h in -12i32..13,
            off_m in 0i32..60,
        ) {
            let sign = if off_h < 0 { -1 } else { 1 };
            let off_minutes = sign * (off_h.abs() * 60 + off_m) as i64;
            // Keep the UTC instant inside the same representable range.
            let s = format!(
                "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}{:+03}:{:02}",
                y, mo, d, h, mi, se, off_h, off_m
            );
            let expected = expected_utc(y, mo, d, h, mi, se, off_minutes);
            prop_assert_eq!(parse_write_custom_date(&s), Some(expected), "input {:?}", s);
        }

        #[test]
        fn prop_write_explicit_epoch_seconds_and_millis(
            secs in 1_000_000_000i64..2_000_000_000,
            millis in any::<bool>(),
        ) {
            let s = if millis {
                format!("{}", secs * 1000)
            } else {
                format!("{}", secs)
            };
            let dt = parse_write_custom_date(&s).expect("epoch string parses explicitly");
            prop_assert_eq!(dt.timestamp(), secs, "input {:?}", s);
        }

        #[test]
        fn prop_write_explicit_bounds_vs_candidate_bounds(
            y in 1800i32..2201,
            mo in 1u32..13,
            d in 1u32..29,
            h in 0u32..24,
            mi in 0u32..60,
            se in 0u32..60,
            kind in 0u8..4,
        ) {
            let now_year = Utc::now().year();
            let (year, expect_candidate) = match kind {
                0 => ((1800 + (y - 1800) % 170), false),          // pre-1970
                1 => ((1970 + (y - 1800) % 55), true),            // 1970..2024
                2 => (now_year + 1 + (y - 1800) % 10, false),     // > now + 24h
                _ => (2090, false),                               // far future
            };
            let day = if year == 1970 && mo == 1 && d == 1 { 2 } else { d };
            let s = format!(
                "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}Z",
                year, mo, day, h, mi, se
            );
            let expected = expected_utc(year, mo, day, h, mi, se, 0);
            // Explicit PATCH dates are unbounded...
            prop_assert_eq!(parse_write_custom_date(&s), Some(expected), "input {:?}", s);
            // ...automatic candidates are bounded.
            let cand = crate::uploads::parse_candidate_ts(&s);
            if expect_candidate {
                prop_assert_eq!(cand, Some(expected), "input {:?}", s);
            } else {
                prop_assert_eq!(cand, None, "input {:?}", s);
            }
        }

        #[test]
        fn prop_write_epoch_zero_and_1904_are_explicit_only(choice in 0u8..5) {
            let s = [
                "1970-01-01",
                "1970-01-01T00:00:00Z",
                "1970-01-01 00:00:00",
                "1904-01-01",
                "1904-01-01T00:00:00Z",
            ][choice as usize];
            prop_assert!(parse_write_custom_date(s).is_some(), "{:?}", s);
            prop_assert_eq!(crate::uploads::parse_candidate_ts(s), None, "{:?}", s);
            // The all-zero epoch string is a zero date: rejected by both.
            prop_assert_eq!(parse_write_custom_date("0000000000"), None);
        }

        #[test]
        fn prop_write_invalid_components_rejected(
            y in 1900i32..2101,
            mo in 1u32..13,
            d in 1u32..29,
            h in 0u32..24,
            mi in 0u32..60,
            se in 0u32..60,
            kind in 0u8..7,
        ) {
            let s = match kind {
                0 => format!("{:04}-{:02}-{:02}", y, 0, d),
                1 => format!("{:04}-{:02}-{:02}", y, 13, d),
                2 => format!("{:04}-{:02}-{:02}", y, mo, 0),
                3 => format!("{:04}-{:02}-{:02}", y, mo, 32),
                4 => format!("{:04}-{:02}-{:02}T24:{:02}:{:02}", y, mo, d, mi, se),
                5 => format!("{:04}-{:02}-{:02}T{:02}:60:{:02}", y, mo, d, h, se),
                _ => format!("{:04}-{:02}-{:02}T{:02}:{:02}:61", y, mo, d, h, mi),
            };
            prop_assert_eq!(parse_write_custom_date(&s), None, "input {:?}", s);
            prop_assert_eq!(crate::uploads::parse_candidate_ts(&s), None);
        }

        #[test]
        fn prop_write_zero_and_partial_dates_rejected(
            y in 1000i32..10000,
            t in 0u8..3,
        ) {
            let s = match t {
                0 => format!("{:04}", y),
                1 => "0000-00-00".to_string(),
                _ => "0000-00-00 00:00:00".to_string(),
            };
            prop_assert_eq!(parse_write_custom_date(&s), None, "input {:?}", s);
        }

        #[test]
        fn prop_write_whitespace_only_is_none(
            pad in prop::collection::vec(prop::sample::select(vec![' ', '\t', '\n', '\r']), 0..24),
        ) {
            let s: String = pad.into_iter().collect();
            prop_assert_eq!(parse_write_custom_date(&s), None, "input {:?}", s);
        }

        #[test]
        fn prop_write_padded_valid_date_parses_like_unpadded(
            y in 1800i32..2201,
            mo in 1u32..13,
            d in 1u32..29,
            lead in 0usize..5,
            trail in 0usize..5,
        ) {
            let bare = format!("{:04}-{:02}-{:02}", y, mo, d);
            let padded = format!("{}{}{}", " ".repeat(lead), bare, "\t".repeat(trail));
            let expected = expected_utc(y, mo, d, 0, 0, 0, 0);
            prop_assert_eq!(parse_write_custom_date(&padded), Some(expected));
        }

        #[test]
        fn prop_write_arbitrary_strings_never_panic_and_agree_with_explicit(
            s in prop::collection::vec(any::<char>(), 0..40).prop_map(|v: Vec<char>| v.into_iter().collect::<String>()),
        ) {
            let write = parse_write_custom_date(&s);
            prop_assert_eq!(write, crate::update_source::parse_explicit_date(&s));
            // Any automatically-acceptable date is acceptable explicitly,
            // with the same instant; the converse (bounds) is covered above.
            if let Some(cand) = crate::uploads::parse_candidate_ts(&s) {
                prop_assert_eq!(write, Some(cand));
            }
        }
    }
}
