//! P0/P1 ADMIN/SYSTEM endpoints (settings write, custom background/themes,
//! near-duplicates write, test connections, shared tags, system update,
//! acknowledgements, legacy untracked-file reads).
//!
//! Shapes mirror the upstream Python routes (`backend/app/routes/admin/*`,
//! `system.py`, `acknowledgements.py`). This module is intentionally
//! self-contained: persistence helpers that are private in other modules
//! (`backup::sanitize_bg`, `interface_api` theme reads) are re-implemented
//! locally with the same semantics instead of editing those files.
//!
//! Wiring (see the accompanying report): `mod endpoints_admin;` in main.rs,
//! the settings-merge handlers on the normal router, and the two multipart
//! upload handlers inside the unlimited-body `uploads` sub-router.

use crate::AppState;
use axum::extract::{Multipart, Path as AxumPath, Query, State};
use axum::http::{header, HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};
use sqlx::postgres::{PgConnectOptions, PgPoolOptions};
use sqlx::PgPool;
use std::collections::{HashMap, HashSet};
use std::io::{Cursor, Read, Write};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

// ---------------------------------------------------------------------------
// Small shared helpers
// ---------------------------------------------------------------------------

fn err(status: StatusCode, detail: &str) -> Response {
    (status, Json(json!({"detail": detail}))).into_response()
}

/// Strict admin gate: cookie session + `admin_mode`, or an API key with
/// `admin` permission only (write keys are rejected — upstream parity).
async fn admin(
    state: &Arc<AppState>,
    headers: &HeaderMap,
    params: &HashMap<String, String>,
) -> Result<String, Response> {
    crate::write::require_strict_admin(state, headers, params).await
}

fn env_nonempty(name: &str) -> Option<String> {
    std::env::var(name).ok().filter(|s| !s.is_empty())
}

/// Python truthiness for JSON values (upstream `bool(val)` semantics).
fn py_truthy(v: &Value) -> bool {
    match v {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64().map(|f| f != 0.0).unwrap_or(false),
        Value::String(s) => !s.is_empty(),
        Value::Array(a) => !a.is_empty(),
        Value::Object(o) => !o.is_empty(),
    }
}

fn parse_i64_value(v: &Value) -> Option<i64> {
    match v {
        Value::Number(n) => n.as_i64().or_else(|| n.as_f64().map(|f| f as i64)),
        Value::String(s) => s
            .trim()
            .parse::<i64>()
            .ok()
            .or_else(|| s.trim().parse::<f64>().ok().map(|f| f as i64)),
        _ => None,
    }
}

fn parse_port_value(v: Option<&Value>, default: u16) -> u16 {
    v.and_then(parse_i64_value)
        .filter(|p| (1..=65535).contains(p))
        .map(|p| p as u16)
        .unwrap_or(default)
}

fn str_field<'a>(obj: &'a Value, key: &str) -> Option<&'a str> {
    obj.get(key).and_then(Value::as_str)
}

/// Remove a secret substring from an error string before it is returned or
/// logged (upstream errors can embed connection URLs).
fn sanitize_secret(text: &str, secret: &str) -> String {
    if secret.is_empty() {
        text.to_string()
    } else {
        text.replace(secret, "***")
    }
}

fn percent_encode(s: &str) -> String {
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

fn now_iso() -> String {
    chrono::Utc::now()
        .format("%Y-%m-%dT%H:%M:%S%.6f+00:00")
        .to_string()
}

// ---------------------------------------------------------------------------
// 1. PATCH /api/admin/settings
// ---------------------------------------------------------------------------

struct StoredSecrets {
    database_password: String,
    redis_password: String,
    shared_tags_password: String,
    wd_tagger_api_key: String,
}

/// The 12-key `custom_background` sanitization from upstream
/// `services/custom_background.py::sanitize_custom_background_dict`
/// (same output as the port in `backup.rs`, kept local so this module does
/// not depend on that private helper).
fn sanitize_custom_background_value(raw: &Value) -> Value {
    let defaults = json!({
        "enabled": false, "media_id": null, "uploaded_filename": null,
        "blur": 10, "brightness": 100, "saturation": 65, "contrast": 100,
        "zoom": 100, "size": "cover", "position_x": 50, "position_y": 50, "opacity": 25,
    });
    let Some(src) = raw.as_object() else {
        return defaults;
    };
    let get = |k: &str| src.get(k).unwrap_or_else(|| &defaults[k]);
    let clamp_int = |v: &Value, lo: i64, hi: i64, fb: i64| -> i64 {
        if v.is_boolean() {
            return fb;
        }
        match parse_i64_value(v) {
            Some(x) => x.clamp(lo, hi),
            None => fb,
        }
    };
    let uploaded = get("uploaded_filename")
        .as_str()
        .filter(|f| is_valid_background_filename(f))
        .map(str::to_string);
    let mut media_id: Option<i64> = match get("media_id") {
        Value::Bool(_) | Value::Null => None,
        v => parse_i64_value(v).filter(|i| *i > 0),
    };
    if uploaded.is_some() {
        media_id = None;
    }
    let size = get("size")
        .as_str()
        .filter(|s| ["cover", "contain", "tile", "auto"].contains(s))
        .unwrap_or("cover");
    json!({
        "enabled": py_truthy(get("enabled")),
        "media_id": media_id,
        "uploaded_filename": uploaded,
        "blur": clamp_int(get("blur"), 0, 50, 10),
        "brightness": clamp_int(get("brightness"), 0, 200, 100),
        "saturation": clamp_int(get("saturation"), 0, 200, 65),
        "contrast": clamp_int(get("contrast"), 0, 200, 100),
        "zoom": clamp_int(get("zoom"), 10, 500, 100),
        "size": size,
        "position_x": clamp_int(get("position_x"), 0, 100, 50),
        "position_y": clamp_int(get("position_y"), 0, 100, 50),
        "opacity": clamp_int(get("opacity"), 0, 100, 25),
    })
}

/// `bg_[0-9a-f]{16,64}.(jpg|png|webp|gif|avif)` — upstream FILENAME_PATTERN.
fn is_valid_background_filename(filename: &str) -> bool {
    let Some((stem, ext)) = filename.rsplit_once('.') else {
        return false;
    };
    if !["jpg", "png", "webp", "gif", "avif"].contains(&ext) {
        return false;
    }
    match stem.strip_prefix("bg_") {
        Some(hexpart) => {
            (16..=64).contains(&hexpart.len())
                && hexpart
                    .chars()
                    .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase())
        }
        None => false,
    }
}

/// Resolve a validated background filename inside `dir`, rejecting symlinks
/// and traversal (upstream `get_background_file_path`).
pub(crate) fn get_background_file_path(dir: &Path, filename: &str) -> Option<PathBuf> {
    if !is_valid_background_filename(filename) {
        return None;
    }
    let base = dir.canonicalize().ok()?;
    let candidate = base.join(filename);
    let meta = std::fs::symlink_metadata(&candidate).ok()?;
    if meta.file_type().is_symlink() {
        return None;
    }
    let resolved = candidate.canonicalize().ok()?;
    if resolved.parent() == Some(base.as_path()) && resolved.is_file() {
        Some(resolved)
    } else {
        None
    }
}

static TMP_COUNTER: AtomicU64 = AtomicU64::new(0);

fn atomic_write_background(dir: &Path, filename: &str, bytes: &[u8]) -> Result<PathBuf, String> {
    if !is_valid_background_filename(filename) {
        return Err("Invalid background filename".to_string());
    }
    std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
    let base = dir.canonicalize().map_err(|e| e.to_string())?;
    let target = base.join(filename);
    if target.parent() != Some(base.as_path()) {
        return Err("Illegal background target path".to_string());
    }
    let n = TMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    let tmp = base.join(format!(".tmp_{}_{}", std::process::id(), n));
    let outcome = (|| -> std::io::Result<()> {
        let mut f = std::fs::File::create(&tmp)?;
        f.write_all(bytes)?;
        f.sync_all()?;
        std::fs::rename(&tmp, &target)
    })();
    if outcome.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    outcome.map(|_| target).map_err(|e| e.to_string())
}

/// Delete unreferenced regular files in the backgrounds dir (upstream
/// `cleanup_orphaned_custom_backgrounds`, `max_age_seconds` semantics:
/// `.tmp_*` files younger than 60s are kept).
fn cleanup_orphaned_backgrounds(dir: &Path, keep: &[String], max_age_seconds: u64) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    let now = std::time::SystemTime::now();
    for entry in entries.flatten() {
        let path = entry.path();
        let Ok(ft) = entry.file_type() else { continue };
        if ft.is_symlink() || !ft.is_file() {
            continue;
        }
        let name = entry.file_name().to_string_lossy().into_owned();
        if keep.iter().any(|k| k == &name) {
            continue;
        }
        let age = entry
            .metadata()
            .and_then(|m| m.modified())
            .ok()
            .and_then(|t| now.duration_since(t).ok())
            .map(|d| d.as_secs())
            .unwrap_or(0);
        let is_tmp = name.starts_with(".tmp_") || name.ends_with(".tmp");
        let threshold = if is_tmp {
            max_age_seconds.max(60)
        } else {
            max_age_seconds
        };
        if age < threshold {
            continue;
        }
        let _ = std::fs::remove_file(&path);
    }
}

/// Top-level keys writable via PATCH /api/admin/settings: the upstream
/// `SettingsUpdate` schema fields (backend/app/schemas.py), plus the
/// Rust-port extensions the shipped frontend saves through this endpoint
/// (`toolkit`, `wd_tagger`). Everything else — notably `first_run`,
/// `database`, and `secret_key` — is stripped from PATCH input only.
/// Loading settings.json still accepts every key (unknown keys survive
/// forever), and internal callers (onboarding, env bootstrap, the
/// near-duplicates PUT) persist via `save_settings` directly, unaffected.
const SETTINGS_PATCH_ALLOWLIST: &[&str] = &[
    "app_name",
    "items_per_page",
    "default_sort",
    "default_order",
    "popular_tags_mode",
    "popular_tags_limit",
    "theme",
    "language",
    "external_share_url",
    "require_auth",
    "redis",
    "shared_tags",
    "sidebar_filter_mode",
    "sidebar_custom_buttons",
    "media_type_tags",
    "auto_apply_ai_tags",
    "custom_background",
    "similarity_weights",
    "stripped_cache_max_mb",
    "booru_proxy_url",
    "blur_explicit_thumbnails",
    // Rust-port additions saved by the shipped frontend via this endpoint:
    "toolkit",
    "wd_tagger",
];

/// Prepare a settings PATCH payload exactly like upstream `update_settings`:
/// allowlist filtering (see `SETTINGS_PATCH_ALLOWLIST`), `***` unmasking for
/// redis/shared_tags/wd_tagger.external (plus database as a defensive
/// extra), `secret_key` removal, and custom_background sanitization +
/// uploaded-file existence check. Keys present in the payload are the
/// "set" keys (exclude-unset equivalent for raw JSON).
fn prepare_settings_update(
    mut update: Value,
    stored: &StoredSecrets,
    backgrounds_dir: &Path,
) -> Result<Value, String> {
    let Some(obj) = update.as_object_mut() else {
        return Err("Settings update must be a JSON object".to_string());
    };
    let disallowed: Vec<String> = obj
        .keys()
        .filter(|k| !SETTINGS_PATCH_ALLOWLIST.contains(&k.as_str()))
        .cloned()
        .collect();
    for k in disallowed {
        obj.remove(&k);
    }
    let unmask = |section: &str, key: &str, stored_value: &str, obj: &mut Map<String, Value>| {
        if let Some(sec) = obj.get_mut(section).and_then(Value::as_object_mut) {
            if sec.get(key).and_then(Value::as_str) == Some("***") {
                sec.insert(key.to_string(), json!(stored_value));
            }
        }
    };
    unmask("database", "password", &stored.database_password, obj);
    unmask("redis", "password", &stored.redis_password, obj);
    unmask("shared_tags", "password", &stored.shared_tags_password, obj);
    if let Some(wd) = obj.get_mut("wd_tagger").and_then(Value::as_object_mut) {
        if let Some(ext) = wd.get_mut("external").and_then(Value::as_object_mut) {
            if ext.get("api_key").and_then(Value::as_str) == Some("***") {
                ext.insert("api_key".to_string(), json!(stored.wd_tagger_api_key));
            }
        }
    }
    obj.remove("secret_key");

    if obj.contains_key("custom_background") {
        let bg_data = sanitize_custom_background_value(&obj["custom_background"]);
        let uploaded = bg_data
            .get("uploaded_filename")
            .and_then(Value::as_str)
            .map(str::to_string);
        if let Some(fname) = &uploaded {
            if get_background_file_path(backgrounds_dir, fname).is_none() {
                return Err("Uploaded background file not found".to_string());
            }
        }
        let mut bg_data = bg_data;
        if uploaded.is_some() {
            bg_data["media_id"] = Value::Null;
        }
        let enabled = bg_data
            .get("enabled")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        if enabled && bg_data.get("media_id").is_none_or(Value::is_null) && uploaded.is_none() {
            bg_data["enabled"] = json!(false);
        }
        obj.insert("custom_background".to_string(), bg_data);
    }
    Ok(update)
}

/// PATCH (and POST alias) /api/admin/settings — upstream `update_settings`.
pub async fn admin_settings_patch(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Query(params): Query<HashMap<String, String>>,
    Json(payload): Json<Value>,
) -> Response {
    if let Err(r) = admin(&state, &headers, &params).await {
        return r;
    }
    let (stored, backgrounds_dir) = {
        let s = state.settings.read().await;
        let shared = shared_config_from_merged(&s.merged(), &env_nonempty);
        (
            StoredSecrets {
                database_password: s.database().password,
                redis_password: s.redis_password().unwrap_or_default(),
                shared_tags_password: shared.password,
                wd_tagger_api_key: s
                    .wd_tagger_settings()
                    .get("external")
                    .and_then(|e| e.get("api_key"))
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string(),
            },
            s.custom_backgrounds_dir(),
        )
    };
    let prepared = match prepare_settings_update(payload, &stored, &backgrounds_dir) {
        Ok(v) => v,
        Err(e) if e == "Uploaded background file not found" => {
            return err(StatusCode::BAD_REQUEST, &e)
        }
        Err(e) => return err(StatusCode::BAD_REQUEST, &e),
    };
    let bg_active = prepared
        .get("custom_background")
        .and_then(|b| b.get("uploaded_filename"))
        .and_then(Value::as_str)
        .map(str::to_string);
    let bg_updated = prepared
        .as_object()
        .map(|o| o.contains_key("custom_background"))
        .unwrap_or(false);
    {
        let mut s = state.settings.write().await;
        s.save_settings(prepared);
    }
    if bg_updated {
        let keep: Vec<String> = bg_active.into_iter().collect();
        cleanup_orphaned_backgrounds(&backgrounds_dir, &keep, 0);
    }
    crate::write::invalidate_all(&state).await;
    Json(json!({"message_key": "notifications.admin.settings_updated"})).into_response()
}

// ---------------------------------------------------------------------------
// 2. POST /api/admin/custom-background/upload
// ---------------------------------------------------------------------------

const MAX_WALLPAPER_BYTES: usize = 25 * 1024 * 1024;
const MAX_WALLPAPER_DIMENSION: u32 = 16384;
const MAX_WALLPAPER_PIXELS: u64 = 64_000_000;
const MAX_ANIMATED_FRAMES: usize = 1000;

fn format_ext(fmt: image::ImageFormat) -> &'static str {
    use image::ImageFormat::*;
    match fmt {
        Jpeg => ".jpg",
        Png => ".png",
        WebP => ".webp",
        Gif => ".gif",
        Avif => ".avif",
        Bmp | Tiff => ".webp",
        _ => ".jpg",
    }
}

fn encode_static_image(
    img: &image::DynamicImage,
    source: image::ImageFormat,
) -> Result<Vec<u8>, String> {
    use image::ImageEncoder;
    let mut cursor = Cursor::new(Vec::new());
    match source {
        image::ImageFormat::Jpeg => {
            // Composite alpha over black, mirroring upstream RGB conversion.
            let rgb = if img.color().has_alpha() {
                let rgba = img.to_rgba8();
                let mut out = image::RgbImage::new(rgba.width(), rgba.height());
                for (px, opx) in rgba.pixels().zip(out.pixels_mut()) {
                    let a = px[3] as u32;
                    for c in 0..3 {
                        opx[c] = ((px[c] as u32 * a) / 255) as u8;
                    }
                }
                image::DynamicImage::ImageRgb8(out)
            } else {
                image::DynamicImage::ImageRgb8(img.to_rgb8())
            };
            let enc = image::codecs::jpeg::JpegEncoder::new_with_quality(&mut cursor, 95);
            enc.write_image(
                rgb.as_bytes(),
                rgb.width(),
                rgb.height(),
                image::ExtendedColorType::from(rgb.color()),
            )
            .map_err(|e| e.to_string())?;
        }
        image::ImageFormat::Png => {
            let enc = image::codecs::png::PngEncoder::new(&mut cursor);
            enc.write_image(
                img.as_bytes(),
                img.width(),
                img.height(),
                image::ExtendedColorType::from(img.color()),
            )
            .map_err(|e| e.to_string())?;
        }
        image::ImageFormat::WebP | image::ImageFormat::Bmp | image::ImageFormat::Tiff => {
            // The `image` crate's WebP encoder is lossless (upstream uses
            // lossy quality 95); lossless is the available equivalent.
            let norm = if img.color().has_alpha() {
                image::DynamicImage::ImageRgba8(img.to_rgba8())
            } else {
                image::DynamicImage::ImageRgb8(img.to_rgb8())
            };
            let enc = image::codecs::webp::WebPEncoder::new_lossless(&mut cursor);
            enc.write_image(
                norm.as_bytes(),
                norm.width(),
                norm.height(),
                image::ExtendedColorType::from(norm.color()),
            )
            .map_err(|e| e.to_string())?;
        }
        _ => return Err("File is not a valid image".to_string()),
    }
    Ok(cursor.into_inner())
}

/// Validate + re-encode-or-store a wallpaper (upstream
/// `validate_and_store_uploaded_background`). GIF/AVIF bytes are stored
/// as uploaded after validation because this build cannot lossily
/// re-encode them; static JPEG/PNG/WebP/BMP/TIFF are decoded and
/// re-encoded (metadata stripped). HEIF/JXL are not decodable without a
/// new dependency and are rejected as invalid images.
fn validate_and_store_background(
    dir: &Path,
    raw: &[u8],
    active_filename: Option<&str>,
) -> Result<(String, usize), String> {
    if raw.is_empty() {
        return Err("Uploaded file is empty".to_string());
    }
    if raw.len() > MAX_WALLPAPER_BYTES {
        return Err(format!(
            "Image exceeds {} MB limit",
            MAX_WALLPAPER_BYTES / (1024 * 1024)
        ));
    }
    let head: Vec<u8> = raw[..raw.len().min(512)]
        .iter()
        .skip_while(|b| b.is_ascii_whitespace())
        .take(16)
        .map(|b| b.to_ascii_lowercase())
        .collect();
    for blocked in [&b"<svg"[..], b"<?xml", b"<!doctype", b"<html", b"<script"] {
        if head.starts_with(blocked) {
            return Err("Unsupported or unsafe image format".to_string());
        }
    }
    let reader = image::ImageReader::new(Cursor::new(raw))
        .with_guessed_format()
        .map_err(|_| "File is not a valid image".to_string())?;
    let fmt = reader
        .format()
        .ok_or_else(|| "Unsupported image format".to_string())?;
    use image::ImageFormat::*;
    if !matches!(fmt, Jpeg | Png | WebP | Gif | Avif | Bmp | Tiff) {
        return Err("Unsupported image format".to_string());
    }
    let (w, h) = reader
        .into_dimensions()
        .map_err(|_| "File is not a valid image".to_string())?;
    if w == 0
        || h == 0
        || w > MAX_WALLPAPER_DIMENSION
        || h > MAX_WALLPAPER_DIMENSION
        || (w as u64) * (h as u64) > MAX_WALLPAPER_PIXELS
    {
        return Err("Image dimensions exceed allowed limits".to_string());
    }

    let is_animated_gif = if fmt == Gif {
        use image::AnimationDecoder;
        let decoder = image::codecs::gif::GifDecoder::new(Cursor::new(raw))
            .map_err(|_| "File is not a valid image".to_string())?;
        let count = decoder.into_frames().take(MAX_ANIMATED_FRAMES + 1).count();
        if count > MAX_ANIMATED_FRAMES {
            return Err("Animated image exceeds frame limit".to_string());
        }
        count > 1
    } else {
        false
    };

    let (final_bytes, ext) = if is_animated_gif || fmt == Gif || fmt == Avif {
        // Animated GIF is stored untouched upstream; single-frame GIF and
        // AVIF are stored raw here (no encoder for them in this build).
        (raw.to_vec(), format_ext(fmt))
    } else {
        let img = image::ImageReader::new(Cursor::new(raw))
            .with_guessed_format()
            .map_err(|_| "File is not a valid image".to_string())?
            .decode()
            .map_err(|_| "File is not a valid image".to_string())?;
        (encode_static_image(&img, fmt)?, format_ext(fmt))
    };
    if final_bytes.len() > MAX_WALLPAPER_BYTES {
        return Err(format!(
            "Processed image exceeds {} MB limit",
            MAX_WALLPAPER_BYTES / (1024 * 1024)
        ));
    }
    let digest = Sha256::digest(&final_bytes);
    let hex: String = digest[..16].iter().map(|b| format!("{:02x}", b)).collect();
    let filename = format!("bg_{}{}", hex, ext);
    if get_background_file_path(dir, &filename).is_none() {
        atomic_write_background(dir, &filename, &final_bytes)?;
    }
    let mut keep = vec![filename.clone()];
    if let Some(active) = active_filename {
        if is_valid_background_filename(active) {
            keep.push(active.to_string());
        }
    }
    cleanup_orphaned_backgrounds(dir, &keep, 0);
    let size = final_bytes.len();
    Ok((filename, size))
}

/// POST /api/admin/custom-background/upload (multipart field `file`).
/// Must be wired inside the unlimited-body uploads sub-router.
pub async fn admin_custom_background_upload(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Query(params): Query<HashMap<String, String>>,
    mut multipart: Multipart,
) -> Response {
    if let Err(r) = admin(&state, &headers, &params).await {
        return r;
    }
    let mut bytes: Vec<u8> = Vec::new();
    let mut seen_file = false;
    while let Ok(Some(mut field)) = multipart.next_field().await {
        if field.name() != Some("file") {
            continue;
        }
        seen_file = true;
        loop {
            match field.chunk().await {
                Ok(Some(chunk)) => {
                    if bytes.len() + chunk.len() > MAX_WALLPAPER_BYTES {
                        return err(
                            StatusCode::PAYLOAD_TOO_LARGE,
                            &format!(
                                "Image exceeds {} MB limit",
                                MAX_WALLPAPER_BYTES / (1024 * 1024)
                            ),
                        );
                    }
                    bytes.extend_from_slice(&chunk);
                }
                Ok(None) => break,
                Err(e) => return err(StatusCode::BAD_REQUEST, &e.to_string()),
            }
        }
    }
    if !seen_file || bytes.is_empty() {
        return err(StatusCode::BAD_REQUEST, "Uploaded file is empty");
    }
    let (dir, active) = {
        let s = state.settings.read().await;
        let active = s
            .custom_background()
            .get("uploaded_filename")
            .and_then(Value::as_str)
            .map(str::to_string);
        (s.custom_backgrounds_dir(), active)
    };
    // Decoding/encoding is CPU-bound; keep it off the async workers.
    let dir_bg = dir.clone();
    let raw = bytes;
    match tokio::task::spawn_blocking(move || {
        validate_and_store_background(&dir_bg, &raw, active.as_deref())
    })
    .await
    {
        Ok(Ok((filename, size_bytes))) => {
            Json(json!({"filename": filename, "size_bytes": size_bytes})).into_response()
        }
        Ok(Err(e)) => err(StatusCode::BAD_REQUEST, &e),
        Err(_) => err(StatusCode::INTERNAL_SERVER_ERROR, "Upload failed"),
    }
}

// ---------------------------------------------------------------------------
// 3. Custom themes write set
// ---------------------------------------------------------------------------

const MAX_CSS_BYTES: usize = 50 * 1024;

fn themes_json_path(data_dir: &Path) -> PathBuf {
    data_dir.join("custom_themes.json")
}

fn themes_dir(data_dir: &Path) -> PathBuf {
    data_dir.join("custom_themes")
}

fn theme_css_path(data_dir: &Path, theme_id: &str) -> PathBuf {
    themes_dir(data_dir).join(format!("{}.css", theme_id))
}

fn load_themes_meta(data_dir: &Path) -> Map<String, Value> {
    std::fs::read_to_string(themes_json_path(data_dir))
        .ok()
        .and_then(|t| serde_json::from_str::<Value>(&t).ok())
        .and_then(|v| v.as_object().cloned())
        .unwrap_or_default()
}

fn save_themes_meta(data_dir: &Path, meta: &Map<String, Value>) -> Result<(), String> {
    std::fs::create_dir_all(themes_dir(data_dir)).map_err(|e| e.to_string())?;
    let text =
        serde_json::to_string_pretty(&Value::Object(meta.clone())).map_err(|e| e.to_string())?;
    std::fs::write(themes_json_path(data_dir), text).map_err(|e| e.to_string())
}

/// Theme ids come from the URL; only `[A-Za-z0-9_-]` is ever generated or
/// accepted, which makes path traversal impossible.
fn is_safe_theme_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 128
        && id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
}

fn is_builtin_theme_id(id: &str) -> bool {
    crate::pages::builtin_theme_dicts()
        .iter()
        .any(|t| t.get("id").and_then(Value::as_str) == Some(id))
}

fn resolve_backup_theme_id(requested: &str) -> String {
    let requested = requested.trim();
    if is_builtin_theme_id(requested) {
        requested.to_string()
    } else {
        "default_dark".to_string()
    }
}

/// Upstream `_slugify` (NFKD-to-ascii approximation: non-ASCII letters are
/// dropped rather than decomposed).
fn slugify_theme_name(name: &str) -> String {
    let mut out = String::new();
    let mut last_sep = false;
    for c in name.chars() {
        if c.is_ascii_alphanumeric() {
            out.push(c.to_ascii_lowercase());
            last_sep = false;
        } else if (c.is_whitespace() || c == '_' || c == '-') && !out.is_empty() && !last_sep {
            out.push('_');
            last_sep = true;
        }
        // other characters are removed (upstream strips `[^\w\s-]`)
    }
    let out = out.trim_end_matches('_').to_string();
    if out.is_empty() {
        "custom".to_string()
    } else {
        out
    }
}

fn unique_theme_id(base: &str, existing: &HashSet<String>) -> Result<String, String> {
    let candidate = format!("custom_{}", base);
    if !existing.contains(&candidate) {
        return Ok(candidate);
    }
    for i in 2..10000 {
        let candidate = format!("custom_{}_{}", base, i);
        if !existing.contains(&candidate) {
            return Ok(candidate);
        }
    }
    Err("Could not generate a unique theme ID".to_string())
}

fn extract_css_var(css: &str, var_name: &str) -> Option<String> {
    let lower = css.to_lowercase();
    let needle = var_name.to_lowercase();
    let mut from = 0;
    while let Some(pos) = lower[from..].find(&needle).map(|p| p + from) {
        let rest = &lower[pos + needle.len()..];
        let rest_trimmed = rest.trim_start();
        if let Some(after_colon) = rest_trimmed.strip_prefix(':') {
            let end = after_colon.find([';', '}']).unwrap_or(after_colon.len());
            let value = after_colon[..end].trim().to_string();
            if !value.is_empty() {
                return Some(value);
            }
        }
        from = pos + needle.len();
    }
    None
}

/// Blocked-construct scan (upstream `_BLOCKED_PATTERNS`, regex-free).
fn css_contains_blocked(css: &str) -> bool {
    let lower = css.to_lowercase();
    // `expression\s*\(`, `javascript\s*:`, `-moz-binding\s*:`
    for needle in ["expression", "javascript", "-moz-binding"] {
        let mut from = 0;
        while let Some(pos) = lower[from..].find(needle).map(|p| p + from) {
            let after = lower[pos + needle.len()..].trim_start();
            let hit = if needle == "expression" {
                after.starts_with('(')
            } else {
                after.starts_with(':')
            };
            if hit {
                return true;
            }
            from = pos + needle.len();
        }
    }
    // `<\s*/?\s*script`, `<\s*/?\s*style`
    let bytes = lower.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'<' {
            let mut j = i + 1;
            while j < bytes.len() && bytes[j].is_ascii_whitespace() {
                j += 1;
            }
            if j < bytes.len() && bytes[j] == b'/' {
                j += 1;
                while j < bytes.len() && bytes[j].is_ascii_whitespace() {
                    j += 1;
                }
            }
            if lower[j..].starts_with("script") || lower[j..].starts_with("style") {
                return true;
            }
        }
        i += 1;
    }
    false
}

/// Strip `/* … */` comments, respecting quoted strings (upstream drops
/// comments via tinycss2; unterminated comments drop the rest).
fn strip_css_comments(css: &str) -> String {
    let mut out = String::with_capacity(css.len());
    let mut chars = css.chars().peekable();
    let mut quote: Option<char> = None;
    while let Some(c) = chars.next() {
        if let Some(q) = quote {
            out.push(c);
            if c == '\\' {
                if let Some(next) = chars.next() {
                    out.push(next);
                }
            } else if c == q {
                quote = None;
            }
            continue;
        }
        match c {
            '\'' | '"' => {
                quote = Some(c);
                out.push(c);
            }
            '/' if chars.peek() == Some(&'*') => {
                chars.next();
                let mut prev = '\0';
                for cc in chars.by_ref() {
                    if prev == '*' && cc == '/' {
                        break;
                    }
                    prev = cc;
                }
            }
            _ => out.push(c),
        }
    }
    out
}

/// Local `sanitize_css` equivalent (no tinycss2 in this build): strip
/// control chars, enforce the 50 KB cap, reject blocked constructs, drop
/// comments. Unlike upstream there is no parse/re-serialize round-trip.
fn sanitize_css(raw: &str) -> Result<String, String> {
    let cleaned: String = raw
        .chars()
        .filter(
            |c| !matches!(c, '\u{0}'..='\u{8}' | '\u{b}' | '\u{c}' | '\u{e}'..='\u{1f}' | '\u{7f}'),
        )
        .collect();
    if cleaned.len() > MAX_CSS_BYTES {
        return Err(format!(
            "CSS content exceeds the {} KB size limit",
            MAX_CSS_BYTES / 1024
        ));
    }
    if css_contains_blocked(&cleaned) {
        return Err("CSS contains a disallowed construct".to_string());
    }
    Ok(strip_css_comments(&cleaned))
}

fn theme_with_id(id: &str, meta: &Value) -> Value {
    let mut out = Map::new();
    out.insert("id".to_string(), json!(id));
    if let Some(obj) = meta.as_object() {
        for (k, v) in obj {
            if k != "id" {
                out.insert(k.clone(), v.clone());
            }
        }
    }
    Value::Object(out)
}

/// Existing custom-theme metadata or None (also None for built-in ids,
/// which are protected, and for unsafe ids).
fn lookup_custom_theme(data_dir: &Path, theme_id: &str) -> Option<(Map<String, Value>, Value)> {
    if !is_safe_theme_id(theme_id) || is_builtin_theme_id(theme_id) {
        return None;
    }
    let meta_map = load_themes_meta(data_dir);
    let meta = meta_map.get(theme_id)?.clone();
    Some((meta_map, meta))
}

fn validate_theme_name(name: &str) -> Result<String, String> {
    let name = name.trim();
    if name.is_empty() {
        return Err("Theme name is required".to_string());
    }
    if name.chars().count() > 80 {
        return Err("Theme name is too long".to_string());
    }
    Ok(name.to_string())
}

fn create_custom_theme(
    data_dir: &Path,
    name: &str,
    is_dark: bool,
    css: &str,
    backup_theme_id: &str,
) -> Result<Value, String> {
    let name = validate_theme_name(name)?;
    let clean_css = sanitize_css(css)?;
    if clean_css.trim().is_empty() {
        return Err("No valid CSS rules found".to_string());
    }
    let mut meta_map = load_themes_meta(data_dir);
    let existing: HashSet<String> = meta_map.keys().cloned().collect();
    let theme_id = unique_theme_id(&slugify_theme_name(&name), &existing)?;
    let primary_color: String = extract_css_var(&clean_css, "--primary-color")
        .unwrap_or_else(|| "#3b82f6".to_string())
        .chars()
        .take(32)
        .collect();
    let background_color: String = extract_css_var(&clean_css, "--background")
        .unwrap_or_else(|| "#0f172a".to_string())
        .chars()
        .take(32)
        .collect();
    let backup = resolve_backup_theme_id(backup_theme_id);
    std::fs::create_dir_all(themes_dir(data_dir)).map_err(|e| e.to_string())?;
    std::fs::write(theme_css_path(data_dir, &theme_id), &clean_css).map_err(|e| e.to_string())?;
    let meta = json!({
        "name": name,
        "is_dark": is_dark,
        "primary_color": primary_color,
        "background_color": background_color,
        "backup_theme_id": backup,
        "created_at": now_iso(),
    });
    meta_map.insert(theme_id.clone(), meta.clone());
    save_themes_meta(data_dir, &meta_map)?;
    Ok(theme_with_id(&theme_id, &meta))
}

/// POST /api/admin/custom-themes `{name, is_dark, css, backup_theme_id?}`
pub async fn admin_custom_theme_create(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Query(params): Query<HashMap<String, String>>,
    Json(payload): Json<Value>,
) -> Response {
    if let Err(r) = admin(&state, &headers, &params).await {
        return r;
    }
    let name = str_field(&payload, "name").unwrap_or("").trim().to_string();
    let css = str_field(&payload, "css").unwrap_or("").to_string();
    if name.is_empty() {
        return err(StatusCode::BAD_REQUEST, "Theme name is required");
    }
    if css.trim().is_empty() {
        return err(StatusCode::BAD_REQUEST, "CSS content is required");
    }
    let is_dark = payload.get("is_dark").map(py_truthy).unwrap_or(true);
    let backup = str_field(&payload, "backup_theme_id")
        .unwrap_or("default_dark")
        .to_string();
    let data_dir = state.settings.read().await.data_dir();
    match create_custom_theme(&data_dir, &name, is_dark, &css, &backup) {
        Ok(meta) => Json(json!({"theme": meta})).into_response(),
        Err(e) => err(StatusCode::BAD_REQUEST, &e),
    }
}

/// PUT /api/admin/custom-themes/{theme_id} `{name?, is_dark?, css?, backup_theme_id?}`
pub async fn admin_custom_theme_update(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    AxumPath(theme_id): AxumPath<String>,
    Query(params): Query<HashMap<String, String>>,
    Json(payload): Json<Value>,
) -> Response {
    if let Err(r) = admin(&state, &headers, &params).await {
        return r;
    }
    let data_dir = state.settings.read().await.data_dir();
    let Some((mut meta_map, meta)) = lookup_custom_theme(&data_dir, &theme_id) else {
        return err(StatusCode::NOT_FOUND, "Custom theme not found");
    };
    let mut meta = meta.clone();
    let set = |meta: &mut Value, key: &str, value: Value| {
        if let Some(obj) = meta.as_object_mut() {
            obj.insert(key.to_string(), value);
        }
    };
    if let Some(v) = payload.get("name").filter(|v| !v.is_null()) {
        match validate_theme_name(v.as_str().unwrap_or("")) {
            Ok(name) => set(&mut meta, "name", json!(name)),
            Err(e) => return err(StatusCode::BAD_REQUEST, &e),
        }
    }
    if let Some(v) = payload.get("is_dark").filter(|v| !v.is_null()) {
        set(&mut meta, "is_dark", json!(py_truthy(v)));
    }
    if let Some(v) = payload.get("backup_theme_id").filter(|v| !v.is_null()) {
        let backup = resolve_backup_theme_id(v.as_str().unwrap_or(""));
        set(&mut meta, "backup_theme_id", json!(backup));
    }
    if let Some(v) = payload.get("css").filter(|v| !v.is_null()) {
        let clean = match sanitize_css(v.as_str().unwrap_or("")) {
            Ok(c) => c,
            Err(e) => return err(StatusCode::BAD_REQUEST, &e),
        };
        if clean.trim().is_empty() {
            return err(StatusCode::BAD_REQUEST, "No valid CSS rules found");
        }
        if let Err(e) = std::fs::write(theme_css_path(&data_dir, &theme_id), &clean) {
            return err(
                StatusCode::INTERNAL_SERVER_ERROR,
                &format!("Failed to save custom theme: {}", e),
            );
        }
        let pc = extract_css_var(&clean, "--primary-color")
            .or_else(|| {
                meta.get("primary_color")
                    .and_then(Value::as_str)
                    .map(str::to_string)
            })
            .unwrap_or_else(|| "#3b82f6".to_string());
        let bc = extract_css_var(&clean, "--background")
            .or_else(|| {
                meta.get("background_color")
                    .and_then(Value::as_str)
                    .map(str::to_string)
            })
            .unwrap_or_else(|| "#0f172a".to_string());
        set(
            &mut meta,
            "primary_color",
            json!(pc.chars().take(32).collect::<String>()),
        );
        set(
            &mut meta,
            "background_color",
            json!(bc.chars().take(32).collect::<String>()),
        );
    }
    set(&mut meta, "updated_at", json!(now_iso()));
    meta_map.insert(theme_id.clone(), meta.clone());
    if let Err(e) = save_themes_meta(&data_dir, &meta_map) {
        return err(
            StatusCode::INTERNAL_SERVER_ERROR,
            &format!("Failed to save custom theme: {}", e),
        );
    }
    Json(json!({"theme": theme_with_id(&theme_id, &meta)})).into_response()
}

/// DELETE /api/admin/custom-themes/{theme_id}
pub async fn admin_custom_theme_delete(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    AxumPath(theme_id): AxumPath<String>,
    Query(params): Query<HashMap<String, String>>,
) -> Response {
    if let Err(r) = admin(&state, &headers, &params).await {
        return r;
    }
    let (data_dir, current_theme) = {
        let s = state.settings.read().await;
        (s.data_dir(), s.current_theme_id())
    };
    let Some((mut meta_map, _)) = lookup_custom_theme(&data_dir, &theme_id) else {
        return err(StatusCode::NOT_FOUND, "Custom theme not found");
    };
    if current_theme == theme_id {
        // Wording contains "active" (the frontend matches on it).
        return err(StatusCode::CONFLICT, "Cannot delete the active theme");
    }
    let css_path = theme_css_path(&data_dir, &theme_id);
    if css_path.exists() {
        let _ = std::fs::remove_file(&css_path);
    }
    meta_map.remove(&theme_id);
    if let Err(e) = save_themes_meta(&data_dir, &meta_map) {
        return err(
            StatusCode::INTERNAL_SERVER_ERROR,
            &format!("Failed to delete custom theme: {}", e),
        );
    }
    Json(json!({"message": "Theme deleted"})).into_response()
}

fn theme_export_filename(name: &str) -> String {
    let safe: String = name
        .chars()
        .map(|c| {
            if c.is_alphanumeric() || c == '_' || c == '-' {
                c
            } else {
                '_'
            }
        })
        .collect();
    format!("{}.blombooru-theme", safe)
}

fn build_theme_bundle(data_dir: &Path, theme_id: &str, meta: &Value) -> Result<Vec<u8>, String> {
    let css = std::fs::read_to_string(theme_css_path(data_dir, theme_id))
        .map_err(|_| format!("CSS file for '{}' is missing", theme_id))?;
    let manifest = json!({
        "name": meta.get("name").and_then(Value::as_str).unwrap_or(theme_id),
        "is_dark": meta.get("is_dark").and_then(Value::as_bool).unwrap_or(true),
        "exported_at": now_iso(),
        "app_version": crate::pages::APP_VERSION,
    });
    let cursor = Cursor::new(Vec::new());
    let mut zw = zip::ZipWriter::new(cursor);
    let options: zip::write::SimpleFileOptions = zip::write::SimpleFileOptions::default()
        .compression_method(zip::CompressionMethod::Deflated);
    zw.start_file("theme.css", options)
        .map_err(|e| e.to_string())?;
    zw.write_all(css.as_bytes()).map_err(|e| e.to_string())?;
    zw.start_file("theme.json", options)
        .map_err(|e| e.to_string())?;
    zw.write_all(serde_json::to_string_pretty(&manifest).unwrap().as_bytes())
        .map_err(|e| e.to_string())?;
    let cursor = zw.finish().map_err(|e| e.to_string())?;
    Ok(cursor.into_inner())
}

/// GET /api/admin/custom-themes/{theme_id}/export — `.blombooru-theme` ZIP.
pub async fn admin_custom_theme_export(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    AxumPath(theme_id): AxumPath<String>,
    Query(params): Query<HashMap<String, String>>,
) -> Response {
    if let Err(r) = admin(&state, &headers, &params).await {
        return r;
    }
    let data_dir = state.settings.read().await.data_dir();
    let Some((_, meta)) = lookup_custom_theme(&data_dir, &theme_id) else {
        return err(StatusCode::NOT_FOUND, "Custom theme not found");
    };
    match build_theme_bundle(&data_dir, &theme_id, &meta) {
        Ok(bytes) => {
            let raw_name = meta
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or(&theme_id);
            let filename = theme_export_filename(raw_name);
            let mut resp = Response::new(axum::body::Body::from(bytes));
            resp.headers_mut()
                .insert(header::CONTENT_TYPE, "application/zip".parse().unwrap());
            if let Ok(v) = format!("attachment; filename=\"{}\"", filename).parse() {
                resp.headers_mut().insert(header::CONTENT_DISPOSITION, v);
            }
            resp
        }
        Err(e) => err(StatusCode::NOT_FOUND, &e),
    }
}

/// POST /api/admin/custom-themes/import (multipart `file` + optional
/// `name`/`is_dark` form fields; `.blombooru-theme` ZIP bundle or raw CSS).
/// Must be wired inside the unlimited-body uploads sub-router.
pub async fn admin_custom_theme_import(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Query(params): Query<HashMap<String, String>>,
    mut multipart: Multipart,
) -> Response {
    if let Err(r) = admin(&state, &headers, &params).await {
        return r;
    }
    let mut file_bytes: Vec<u8> = Vec::new();
    let mut filename: String = String::new();
    let mut content_type: String = String::new();
    let mut name_form: String = String::new();
    let mut is_dark_form: String = String::new();
    while let Ok(Some(mut field)) = multipart.next_field().await {
        match field.name() {
            Some("file") => {
                filename = field.file_name().unwrap_or("").to_string();
                content_type = field.content_type().unwrap_or("").to_string();
                loop {
                    match field.chunk().await {
                        Ok(Some(chunk)) => {
                            if file_bytes.len() + chunk.len() > MAX_CSS_BYTES {
                                return err(
                                    StatusCode::PAYLOAD_TOO_LARGE,
                                    &format!(
                                        "File exceeds the {} KB size limit",
                                        MAX_CSS_BYTES / 1024
                                    ),
                                );
                            }
                            file_bytes.extend_from_slice(&chunk);
                        }
                        Ok(None) => break,
                        Err(e) => return err(StatusCode::BAD_REQUEST, &e.to_string()),
                    }
                }
            }
            Some("name") => name_form = field.text().await.unwrap_or_default(),
            Some("is_dark") => is_dark_form = field.text().await.unwrap_or_default(),
            _ => {}
        }
    }
    let file_ext = if filename.contains('.') {
        format!(
            ".{}",
            filename.rsplit('.').next().unwrap_or("").to_lowercase()
        )
    } else {
        String::new()
    };
    const ALLOWED_TYPES: &[&str] = &[
        "text/css",
        "application/zip",
        "application/octet-stream",
        "application/x-zip-compressed",
    ];
    const ALLOWED_EXTS: &[&str] = &[".css", ".blombooru-theme", ".zip"];
    if !ALLOWED_TYPES.contains(&content_type.as_str()) && !ALLOWED_EXTS.contains(&file_ext.as_str())
    {
        return err(StatusCode::BAD_REQUEST, "Unsupported file type");
    }
    let name_override = {
        let t = name_form.trim().to_string();
        if t.is_empty() {
            None
        } else {
            Some(t)
        }
    };
    let is_dark_override: Option<bool> = if is_dark_form.trim().is_empty() {
        None
    } else {
        Some(!matches!(
            is_dark_form.trim().to_lowercase().as_str(),
            "false" | "0" | "no"
        ))
    };

    let (css_content, name, is_dark) = if file_bytes.starts_with(b"PK") {
        let mut archive = match zip::ZipArchive::new(Cursor::new(file_bytes)) {
            Ok(a) => a,
            Err(e) => {
                return err(
                    StatusCode::BAD_REQUEST,
                    &format!("Invalid theme bundle: {}", e),
                )
            }
        };
        let css_bytes = {
            let mut entry = match archive.by_name("theme.css") {
                Ok(e) => e,
                Err(_) => return err(StatusCode::BAD_REQUEST, "Theme bundle is missing theme.css"),
            };
            let mut buf = Vec::new();
            if entry
                .by_ref()
                .take((MAX_CSS_BYTES + 1) as u64)
                .read_to_end(&mut buf)
                .is_err()
            {
                return err(StatusCode::BAD_REQUEST, "Invalid theme bundle");
            }
            if buf.len() > MAX_CSS_BYTES {
                return err(
                    StatusCode::BAD_REQUEST,
                    &format!(
                        "Theme bundle CSS exceeds the {} KB size limit",
                        MAX_CSS_BYTES / 1024
                    ),
                );
            }
            buf
        };
        let mut bundle_meta = Value::Null;
        if let Ok(mut entry) = archive.by_name("theme.json") {
            let mut text = String::new();
            if entry.read_to_string(&mut text).is_ok() {
                bundle_meta = serde_json::from_str(&text).unwrap_or(Value::Null);
            }
        }
        let name = name_override
            .or_else(|| {
                bundle_meta
                    .get("name")
                    .and_then(Value::as_str)
                    .map(str::to_string)
            })
            .unwrap_or_else(|| "Imported Theme".to_string());
        let is_dark = is_dark_override.unwrap_or_else(|| {
            bundle_meta
                .get("is_dark")
                .and_then(Value::as_bool)
                .unwrap_or(true)
        });
        (
            String::from_utf8_lossy(&css_bytes).into_owned(),
            name,
            is_dark,
        )
    } else {
        let name = name_override.unwrap_or_else(|| "Imported Theme".to_string());
        let is_dark = is_dark_override.unwrap_or(true);
        (
            String::from_utf8_lossy(&file_bytes).into_owned(),
            name,
            is_dark,
        )
    };

    let data_dir = state.settings.read().await.data_dir();
    match create_custom_theme(&data_dir, &name, is_dark, &css_content, "default_dark") {
        Ok(meta) => Json(json!({"theme": meta})).into_response(),
        Err(e) => err(StatusCode::BAD_REQUEST, &e),
    }
}

// ---------------------------------------------------------------------------
// 4. PUT /api/admin/near-duplicates
// ---------------------------------------------------------------------------

fn backfill_idle_value() -> Value {
    json!({
        "running": false, "total": 0, "processed": 0, "hashed": 0, "failed": 0,
        "current_file": null, "error": null, "started_at": null, "finished_at": null,
    })
}

/// Pure merge for the near-duplicate settings update; `max_distance` is
/// clamped to 0..=64 (upstream validates the range with pydantic; the
/// frontend also clamps before sending).
fn merged_near_duplicate_settings(
    enabled: Option<bool>,
    max_distance: Option<i64>,
    current: (bool, i64),
) -> (bool, i64) {
    (
        enabled.unwrap_or(current.0),
        max_distance.unwrap_or(current.1).clamp(0, 64),
    )
}

async fn near_duplicate_pending(pool: &PgPool) -> i64 {
    sqlx::query_scalar(
        "SELECT COUNT(*) FROM blombooru_media WHERE phash IS NULL AND file_type::text IN ('image','gif','video')",
    )
    .fetch_one(pool)
    .await
    .unwrap_or(0)
}

fn near_duplicate_backfill_value() -> Value {
    crate::maintenance::job_status("near_duplicate_backfill").unwrap_or_else(backfill_idle_value)
}

/// PUT /api/admin/near-duplicates `{enabled?, max_distance?}`
pub async fn admin_near_duplicates_put(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Query(params): Query<HashMap<String, String>>,
    Json(payload): Json<Value>,
) -> Response {
    if let Err(r) = admin(&state, &headers, &params).await {
        return r;
    }
    let current = state.settings.read().await.near_duplicate_settings();
    let enabled_in = payload
        .get("enabled")
        .filter(|v| !v.is_null())
        .map(py_truthy);
    let max_in = payload.get("max_distance").and_then(parse_i64_value);
    let (enabled, max_distance) = merged_near_duplicate_settings(enabled_in, max_in, current);
    {
        let mut s = state.settings.write().await;
        s.save_settings(json!({
            "near_duplicates": {"enabled": enabled, "max_distance": max_distance}
        }));
    }
    let pool = match crate::api::pool(&state).await {
        Ok(p) => p,
        Err(r) => return r,
    };
    let pending = near_duplicate_pending(&pool).await;
    Json(json!({
        "enabled": enabled,
        "max_distance": max_distance,
        "pending": pending,
        "backfill": near_duplicate_backfill_value(),
        "backfill_started": false,
        "message_key": "notifications.admin.settings_updated",
    }))
    .into_response()
}

// ---------------------------------------------------------------------------
// 5. Test connections + shared tags
// ---------------------------------------------------------------------------

#[derive(Clone, Debug)]
struct SharedTagConfig {
    enabled: bool,
    host: String,
    port: u16,
    name: String,
    user: String,
    password: String,
}

/// Upstream `SHARED_TAG_*` precedence: settings file (via merged), then
/// environment, then defaults.
fn shared_config_from_merged(
    merged: &Value,
    env: &dyn Fn(&str) -> Option<String>,
) -> SharedTagConfig {
    let sec = merged.get("shared_tags");
    let get_str = |key: &str| -> Option<String> {
        sec.and_then(|s| s.get(key))
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
    };
    let enabled = sec
        .and_then(|s| s.get("enabled"))
        .map(|v| match v {
            Value::Bool(b) => *b,
            Value::String(s) => {
                matches!(s.to_lowercase().as_str(), "true" | "1" | "yes")
            }
            other => py_truthy(other),
        })
        .or_else(|| {
            env("SHARED_TAGS_ENABLED")
                .map(|v| matches!(v.to_lowercase().as_str(), "true" | "1" | "yes"))
        })
        .unwrap_or(false);
    let port = sec
        .and_then(|s| s.get("port"))
        .and_then(parse_i64_value)
        .filter(|p| (1..=65535).contains(p))
        .map(|p| p as u16)
        .or_else(|| {
            env("SHARED_TAG_DB_PORT")
                .and_then(|p| p.trim().parse::<u16>().ok())
                .filter(|p| *p > 0)
        })
        .unwrap_or(5432);
    SharedTagConfig {
        enabled,
        host: get_str("host")
            .or_else(|| env("SHARED_TAG_DB_HOST"))
            .unwrap_or_else(|| "shared-tag-db".to_string()),
        port,
        name: get_str("name")
            .or_else(|| env("SHARED_TAG_DB_NAME"))
            .or_else(|| env("SHARED_TAG_DB"))
            .unwrap_or_else(|| "shared_tags".to_string()),
        user: get_str("user")
            .or_else(|| env("SHARED_TAG_DB_USER"))
            .unwrap_or_else(|| "postgres".to_string()),
        password: get_str("password")
            .or_else(|| env("SHARED_TAG_DB_PASSWORD"))
            .unwrap_or_default(),
    }
}

async fn snapshot_shared_config(state: &Arc<AppState>) -> SharedTagConfig {
    let s = state.settings.read().await;
    shared_config_from_merged(&s.merged(), &env_nonempty)
}

fn shared_connect_options(cfg: &SharedTagConfig) -> PgConnectOptions {
    PgConnectOptions::new()
        .host(&cfg.host)
        .port(cfg.port)
        .username(&cfg.user)
        .password(&cfg.password)
        .database(&cfg.name)
}

/// Connect to the shared tag database (5s timeouts, upstream parity) and
/// probe with SELECT 1. Errors are sanitized so passwords never surface.
async fn connect_shared(cfg: &SharedTagConfig) -> Result<PgPool, String> {
    let pool = PgPoolOptions::new()
        .max_connections(2)
        .acquire_timeout(Duration::from_secs(5))
        .connect_with(shared_connect_options(cfg))
        .await
        .map_err(|e| sanitize_secret(&e.to_string(), &cfg.password))?;
    match tokio::time::timeout(
        Duration::from_secs(5),
        sqlx::query_scalar::<_, i32>("SELECT 1").fetch_one(&pool),
    )
    .await
    {
        Ok(Ok(_)) => Ok(pool),
        Ok(Err(e)) => Err(sanitize_secret(&e.to_string(), &cfg.password)),
        Err(_) => Err("Timed out connecting to shared tag database".to_string()),
    }
}

/// POST /api/admin/test-redis `{host, port, db, password}` — `"***"` falls
/// back to the stored password. Always HTTP 200 with upstream shape.
pub async fn admin_test_redis(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Query(params): Query<HashMap<String, String>>,
    Json(payload): Json<Value>,
) -> Response {
    if let Err(r) = admin(&state, &headers, &params).await {
        return r;
    }
    let stored_password = state
        .settings
        .read()
        .await
        .redis_password()
        .unwrap_or_default();
    let host = str_field(&payload, "host")
        .filter(|s| !s.is_empty())
        .unwrap_or("redis")
        .to_string();
    let port = parse_port_value(payload.get("port"), 6379);
    let db = payload.get("db").and_then(parse_i64_value).unwrap_or(0);
    let password_raw = str_field(&payload, "password").unwrap_or("");
    let password = if password_raw == "***" {
        stored_password.clone()
    } else {
        password_raw.to_string()
    };
    let url = if password.is_empty() {
        format!("redis://{}:{}/{}", host, port, db)
    } else {
        format!(
            "redis://:{}@{}:{}/{}",
            percent_encode(&password),
            host,
            port,
            db
        )
    };
    let attempt = async {
        let client = redis::Client::open(url.as_str())
            .map_err(|e| sanitize_secret(&e.to_string(), &password))?;
        let mut conn =
            tokio::time::timeout(Duration::from_secs(2), client.get_connection_manager())
                .await
                .map_err(|_| "Redis connection timed out".to_string())?
                .map_err(|e| sanitize_secret(&e.to_string(), &password))?;
        tokio::time::timeout(
            Duration::from_secs(2),
            redis::cmd("PING").query_async::<String>(&mut conn),
        )
        .await
        .map_err(|_| "Redis ping timed out".to_string())?
        .map_err(|e| sanitize_secret(&e.to_string(), &password))?;
        Ok::<(), String>(())
    };
    match attempt.await {
        Ok(()) => Json(json!({
            "success": true,
            "message_key": "notifications.admin.redis_connection_successful",
        }))
        .into_response(),
        Err(e) => Json(json!({
            "success": false,
            "message_key": "notifications.admin.redis_connection_failed",
            "error": e,
        }))
        .into_response(),
    }
}

/// POST /api/admin/test-shared-tag-db `{host, port, name, user, password}` —
/// `"***"` falls back to the stored password. Always HTTP 200.
pub async fn admin_test_shared_tag_db(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Query(params): Query<HashMap<String, String>>,
    Json(payload): Json<Value>,
) -> Response {
    if let Err(r) = admin(&state, &headers, &params).await {
        return r;
    }
    let stored = snapshot_shared_config(&state).await;
    let password_raw = str_field(&payload, "password").unwrap_or("");
    let cfg = SharedTagConfig {
        enabled: stored.enabled,
        host: str_field(&payload, "host")
            .filter(|s| !s.is_empty())
            .unwrap_or("shared-tag-db")
            .to_string(),
        port: parse_port_value(payload.get("port"), 5432),
        name: str_field(&payload, "name")
            .filter(|s| !s.is_empty())
            .unwrap_or("shared_tags")
            .to_string(),
        user: str_field(&payload, "user")
            .filter(|s| !s.is_empty())
            .unwrap_or("postgres")
            .to_string(),
        password: if password_raw == "***" {
            stored.password.clone()
        } else {
            password_raw.to_string()
        },
    };
    match connect_shared(&cfg).await {
        Ok(_) => Json(json!({"success": true, "message": "Connection successful"})).into_response(),
        Err(e) => Json(json!({"success": false, "message": e})).into_response(),
    }
}

/// GET /api/admin/shared-tags/status
///
/// Deviation: upstream keeps a persistent shared pool created at startup;
/// this build probes with a fresh connection per request (no new AppState
/// field) and never creates the shared schema — the upstream tables
/// (`shared_tags`, `shared_tag_aliases`) are expected to already exist in
/// the shared database, as they would after an upstream deployment ran.
pub async fn admin_shared_tags_status(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Query(params): Query<HashMap<String, String>>,
) -> Response {
    if let Err(r) = admin(&state, &headers, &params).await {
        return r;
    }
    let cfg = snapshot_shared_config(&state).await;
    let pool = match crate::api::pool(&state).await {
        Ok(p) => p,
        Err(r) => return r,
    };
    let local_tags: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM blombooru_tags")
        .fetch_one(&pool)
        .await
        .unwrap_or(0);
    let local_aliases: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM blombooru_tag_aliases")
        .fetch_one(&pool)
        .await
        .unwrap_or(0);
    let mut status = json!({
        "enabled": cfg.enabled,
        "connected": false,
        "error": Value::Null,
        "config": {
            "host": cfg.host,
            "port": cfg.port,
            "name": cfg.name,
            "user": cfg.user,
        },
        "local_tags": local_tags,
        "local_aliases": local_aliases,
    });
    if cfg.enabled {
        match connect_shared(&cfg).await {
            Ok(shared) => {
                status["connected"] = json!(true);
                if let Ok(n) = sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM shared_tags")
                    .fetch_one(&shared)
                    .await
                {
                    status["shared_tags"] = json!(n);
                }
                if let Ok(n) =
                    sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM shared_tag_aliases")
                        .fetch_one(&shared)
                        .await
                {
                    status["shared_aliases"] = json!(n);
                }
            }
            Err(e) => {
                status["error"] = json!(e);
            }
        }
    }
    Json(status).into_response()
}

fn valid_tag_category(cat: &str) -> &'static str {
    match cat {
        "artist" => "artist",
        "character" => "character",
        "copyright" => "copyright",
        "meta" => "meta",
        _ => "general",
    }
}

/// Upstream `sync_from_shared`: import tags/aliases missing locally.
/// Returns (tags_imported, aliases_imported, conflicts_resolved, error).
async fn sync_from_shared(
    local: &PgPool,
    shared: &PgPool,
    password: &str,
) -> (i64, i64, i64, Option<String>) {
    let shared_tags: Result<Vec<(i32, String, String)>, String> = async {
        sqlx::query_as("SELECT id, name, category::text FROM shared_tags ORDER BY id")
            .fetch_all(shared)
            .await
            .map_err(|e| sanitize_secret(&e.to_string(), password))
    }
    .await;
    let shared_tags = match shared_tags {
        Ok(v) => v,
        Err(e) => return (0, 0, 0, Some(e)),
    };
    let local_names: HashSet<String> =
        sqlx::query_scalar::<_, String>("SELECT name FROM blombooru_tags")
            .fetch_all(local)
            .await
            .unwrap_or_default()
            .into_iter()
            .collect();
    let mut imported: i64 = 0;
    let mut conflicts: i64 = 0;
    for (_id, name, category) in &shared_tags {
        if local_names.contains(name) {
            conflicts += 1;
            continue;
        }
        let cat = valid_tag_category(category);
        match sqlx::query(
            "INSERT INTO blombooru_tags (name, category, post_count) \
             VALUES ($1, $2::tagcategoryenum, 0) ON CONFLICT (name) DO NOTHING",
        )
        .bind(name)
        .bind(cat)
        .execute(local)
        .await
        {
            Ok(res) if res.rows_affected() > 0 => imported += 1,
            Ok(_) => conflicts += 1,
            Err(e) => {
                return (
                    imported,
                    0,
                    conflicts,
                    Some(sanitize_secret(&e.to_string(), password)),
                )
            }
        }
    }
    // Aliases
    let local_tag_map: HashMap<String, i32> =
        sqlx::query_as::<_, (String, i32)>("SELECT name, id FROM blombooru_tags")
            .fetch_all(local)
            .await
            .unwrap_or_default()
            .into_iter()
            .collect();
    let local_alias_names: HashSet<String> =
        sqlx::query_scalar::<_, String>("SELECT alias_name FROM blombooru_tag_aliases")
            .fetch_all(local)
            .await
            .unwrap_or_default()
            .into_iter()
            .collect();
    let shared_id_to_name: HashMap<i32, String> = shared_tags
        .iter()
        .map(|(id, name, _)| (*id, name.clone()))
        .collect();
    let shared_aliases: Vec<(String, i32)> =
        sqlx::query_as("SELECT alias_name, target_tag_id FROM shared_tag_aliases")
            .fetch_all(shared)
            .await
            .unwrap_or_default();
    let mut aliases_imported: i64 = 0;
    for (alias_name, target_id) in &shared_aliases {
        if local_alias_names.contains(alias_name) || local_tag_map.contains_key(alias_name) {
            continue;
        }
        let Some(target_name) = shared_id_to_name.get(target_id) else {
            continue;
        };
        if alias_name == target_name {
            continue;
        }
        let Some(&local_target_id) = local_tag_map.get(target_name) else {
            continue;
        };
        match sqlx::query(
            "INSERT INTO blombooru_tag_aliases (alias_name, target_tag_id) \
             VALUES ($1, $2) ON CONFLICT (alias_name) DO NOTHING",
        )
        .bind(alias_name)
        .bind(local_target_id)
        .execute(local)
        .await
        {
            Ok(res) if res.rows_affected() > 0 => aliases_imported += 1,
            Ok(_) => {}
            Err(e) => {
                return (
                    imported,
                    aliases_imported,
                    conflicts,
                    Some(sanitize_secret(&e.to_string(), password)),
                )
            }
        }
    }
    (imported, aliases_imported, conflicts, None)
}

/// Upstream `sync_to_shared`: export tags/aliases missing remotely.
/// Returns (tags_exported, aliases_exported, error).
async fn sync_to_shared(
    local: &PgPool,
    shared: &PgPool,
    password: &str,
) -> (i64, i64, Option<String>) {
    let shared_names: HashSet<String> =
        match sqlx::query_scalar::<_, String>("SELECT name FROM shared_tags")
            .fetch_all(shared)
            .await
        {
            Ok(names) => names.into_iter().collect(),
            Err(e) => return (0, 0, Some(sanitize_secret(&e.to_string(), password))),
        };
    let local_tags: Vec<(String, String)> =
        sqlx::query_as("SELECT name, category::text FROM blombooru_tags ORDER BY id")
            .fetch_all(local)
            .await
            .unwrap_or_default();
    let mut exported: i64 = 0;
    for (name, category) in &local_tags {
        if shared_names.contains(name) {
            continue;
        }
        // Category is whitelisted above, so inlining the literal is safe
        // and works whether the shared column is an enum or varchar.
        let cat = valid_tag_category(category);
        let sql = format!(
            "INSERT INTO shared_tags (name, category) VALUES ($1, '{}') \
             ON CONFLICT (name) DO NOTHING",
            cat
        );
        match sqlx::query(&sql).bind(name).execute(shared).await {
            Ok(res) if res.rows_affected() > 0 => exported += 1,
            Ok(_) => {}
            Err(e) => return (exported, 0, Some(sanitize_secret(&e.to_string(), password))),
        }
    }
    let shared_tag_map: HashMap<String, i32> =
        sqlx::query_as::<_, (String, i32)>("SELECT name, id FROM shared_tags")
            .fetch_all(shared)
            .await
            .unwrap_or_default()
            .into_iter()
            .collect();
    let shared_alias_names: HashSet<String> =
        sqlx::query_scalar::<_, String>("SELECT alias_name FROM shared_tag_aliases")
            .fetch_all(shared)
            .await
            .unwrap_or_default()
            .into_iter()
            .collect();
    let local_id_to_name: HashMap<i32, String> =
        sqlx::query_as::<_, (i32, String)>("SELECT id, name FROM blombooru_tags")
            .fetch_all(local)
            .await
            .unwrap_or_default()
            .into_iter()
            .collect();
    let local_aliases: Vec<(String, i32)> =
        sqlx::query_as("SELECT alias_name, target_tag_id FROM blombooru_tag_aliases")
            .fetch_all(local)
            .await
            .unwrap_or_default();
    let mut aliases_exported: i64 = 0;
    for (alias_name, target_id) in &local_aliases {
        if shared_alias_names.contains(alias_name) || shared_tag_map.contains_key(alias_name) {
            continue;
        }
        let Some(target_name) = local_id_to_name.get(target_id) else {
            continue;
        };
        if alias_name == target_name || !shared_tag_map.contains_key(target_name) {
            continue;
        }
        let shared_target_id = shared_tag_map[target_name];
        match sqlx::query(
            "INSERT INTO shared_tag_aliases (alias_name, target_tag_id) \
             VALUES ($1, $2) ON CONFLICT (alias_name) DO NOTHING",
        )
        .bind(alias_name)
        .bind(shared_target_id)
        .execute(shared)
        .await
        {
            Ok(res) if res.rows_affected() > 0 => aliases_exported += 1,
            Ok(_) => {}
            Err(e) => {
                return (
                    exported,
                    aliases_exported,
                    Some(sanitize_secret(&e.to_string(), password)),
                )
            }
        }
    }
    (exported, aliases_exported, None)
}

/// POST /api/admin/shared-tags/sync — bidirectional full sync.
pub async fn admin_shared_tags_sync(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Query(params): Query<HashMap<String, String>>,
) -> Response {
    if let Err(r) = admin(&state, &headers, &params).await {
        return r;
    }
    let cfg = snapshot_shared_config(&state).await;
    if !cfg.enabled {
        return err(StatusCode::BAD_REQUEST, "Shared tags not enabled");
    }
    let shared = match connect_shared(&cfg).await {
        Ok(p) => p,
        Err(_) => {
            return err(
                StatusCode::SERVICE_UNAVAILABLE,
                "Shared tag database not available",
            )
        }
    };
    let local = match crate::api::pool(&state).await {
        Ok(p) => p,
        Err(r) => return r,
    };
    let (tags_imported, aliases_imported, conflicts, err_in) =
        sync_from_shared(&local, &shared, &cfg.password).await;
    let (tags_exported, aliases_exported, err_out) =
        sync_to_shared(&local, &shared, &cfg.password).await;
    let mut errors: Vec<String> = Vec::new();
    if let Some(e) = err_in {
        errors.push(e);
    }
    if let Some(e) = err_out {
        errors.push(e);
    }
    if errors.is_empty() {
        crate::write::invalidate_all(&state).await;
    }
    Json(json!({
        "success": errors.is_empty(),
        "tags_imported": tags_imported,
        "tags_exported": tags_exported,
        "aliases_imported": aliases_imported,
        "aliases_exported": aliases_exported,
        "conflicts_resolved": conflicts,
        "errors": errors,
    }))
    .into_response()
}

/// POST /api/admin/shared-tags/reconnect
pub async fn admin_shared_tags_reconnect(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Query(params): Query<HashMap<String, String>>,
) -> Response {
    if let Err(r) = admin(&state, &headers, &params).await {
        return r;
    }
    let cfg = snapshot_shared_config(&state).await;
    if !cfg.enabled {
        return err(StatusCode::BAD_REQUEST, "Shared tags not enabled");
    }
    match connect_shared(&cfg).await {
        Ok(_) => {
            Json(json!({"success": true, "message": "Reconnected successfully"})).into_response()
        }
        Err(e) => Json(json!({"success": false, "message": e})).into_response(),
    }
}

// ---------------------------------------------------------------------------
// 6. System update check / perform
// ---------------------------------------------------------------------------

const GITHUB_REPO: &str = "mrblomblo/blombooru";
const CONFIG_ASSET_NAMES: &[&str] = &[
    "docker-compose.yml",
    "example.env",
    "docker-compose.shared-tags.yml",
];

fn parse_version_tuple(version: &str) -> Vec<u64> {
    let cleaned = version.trim().trim_start_matches('v');
    let mut out = Vec::new();
    for part in cleaned.split('.') {
        match part.trim().parse::<u64>() {
            Ok(n) => out.push(n),
            Err(_) => return vec![0],
        }
    }
    if out.is_empty() {
        vec![0]
    } else {
        out
    }
}

fn deployment_type_from(in_docker: bool, build_env: &str) -> &'static str {
    if !in_docker {
        return "local";
    }
    if build_env == "ghcr" {
        "ghcr"
    } else {
        "docker_local"
    }
}

fn detect_deployment_type() -> &'static str {
    let in_docker = Path::new("/.dockerenv").exists()
        || std::fs::read_to_string("/proc/self/cgroup")
            .map(|c| c.contains("docker"))
            .unwrap_or(false);
    let build_env = std::env::var("BUILD_ENV").unwrap_or_else(|_| "local".to_string());
    deployment_type_from(in_docker, &build_env)
}

fn github_api_url(path: &str) -> String {
    format!("https://api.github.com/repos{}{}", GITHUB_REPO, path)
}

async fn github_get_text(
    client: &reqwest::Client,
    path: &str,
    query: Option<&[(&str, &str)]>,
) -> Result<(u16, String), String> {
    let url = github_api_url(path);
    let token = env_nonempty("GITHUB_TOKEN");
    let build = |with_token: bool| {
        let mut req = client
            .get(&url)
            .header("Accept", "application/vnd.github+json")
            .header("X-GitHub-Api-Version", "2022-11-28")
            .header("User-Agent", "Blombooru/1.0");
        if with_token {
            if let Some(t) = &token {
                req = req.header("Authorization", format!("Bearer {}", t));
            }
        }
        if let Some(q) = query {
            req = req.query(q);
        }
        req
    };
    let resp = build(true).send().await.map_err(|e| e.to_string())?;
    let status = resp.status().as_u16();
    if status == 401 && token.is_some() {
        // Upstream retries without auth when the token is invalid.
        let resp = build(false).send().await.map_err(|e| e.to_string())?;
        let status = resp.status().as_u16();
        let text = resp.text().await.map_err(|e| e.to_string())?;
        return Ok((status, text));
    }
    let text = resp.text().await.map_err(|e| e.to_string())?;
    Ok((status, text))
}

/// GET /api/system/update/check — upstream `UpdateStatus` shape.
pub async fn system_update_check(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Query(params): Query<HashMap<String, String>>,
) -> Response {
    if let Err(r) = admin(&state, &headers, &params).await {
        return r;
    }
    let deployment = detect_deployment_type();
    let current_version = crate::pages::APP_VERSION
        .trim()
        .trim_start_matches('v')
        .to_string();
    // Local/source deployments have no upstream release channel to check;
    // report the running version gracefully instead of calling GitHub.
    if deployment != "ghcr" {
        return Json(json!({
            "current_version": format!("v{}", current_version),
            "latest_version": format!("v{}", current_version),
            "update_available": false,
            "release_url": Value::Null,
            "compare_url": Value::Null,
            "releases": [],
            "commits": [],
            "notices": [],
            "config_files_changed": false,
            "changed_config_files": [],
            "asset_urls": {},
            "deployment_type": deployment,
        }))
        .into_response();
    }
    let client = match reqwest::Client::builder()
        .timeout(Duration::from_secs(10))
        .build()
    {
        Ok(c) => c,
        Err(e) => {
            return err(
                StatusCode::BAD_GATEWAY,
                &format!("Failed to reach GitHub API: {}", e),
            )
        }
    };
    let (status, text) = match github_get_text(&client, "/releases/latest", None).await {
        Ok(v) => v,
        Err(e) => {
            return err(
                StatusCode::BAD_GATEWAY,
                &format!("Failed to reach GitHub API: {}", e),
            )
        }
    };
    if status == 403 && text.to_lowercase().contains("rate limit") {
        return err(
            StatusCode::TOO_MANY_REQUESTS,
            "GitHub API rate limit exceeded (60 requests/hr for unauthenticated users). Please try again later or add a GITHUB_TOKEN to your .env file.",
        );
    }
    if status != 200 {
        let snippet: String = text.chars().take(200).collect();
        return err(
            StatusCode::BAD_GATEWAY,
            &format!("GitHub API returned {}: {}", status, snippet),
        );
    }
    let latest: Value = match serde_json::from_str(&text) {
        Ok(v) => v,
        Err(e) => {
            return err(
                StatusCode::INTERNAL_SERVER_ERROR,
                &format!("Failed to check for updates: {}", e),
            )
        }
    };
    let latest_tag = latest
        .get("tag_name")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let latest_version = latest_tag.trim_start_matches('v').to_string();
    let update_available =
        parse_version_tuple(&latest_version) > parse_version_tuple(&current_version);

    let mut asset_urls_all: Map<String, Value> = Map::new();
    if let Some(assets) = latest.get("assets").and_then(Value::as_array) {
        for asset in assets {
            let name = asset.get("name").and_then(Value::as_str).unwrap_or("");
            if CONFIG_ASSET_NAMES.contains(&name) {
                asset_urls_all.insert(
                    name.to_string(),
                    json!(asset
                        .get("browser_download_url")
                        .and_then(Value::as_str)
                        .unwrap_or("")),
                );
            }
        }
    }

    let mut releases: Vec<Value> = Vec::new();
    if update_available {
        if let Ok((200, body)) =
            github_get_text(&client, "/releases", Some(&[("per_page", "100")])).await
        {
            if let Ok(Value::Array(list)) = serde_json::from_str::<Value>(&body) {
                for rel in &list {
                    let tag = rel.get("tag_name").and_then(Value::as_str).unwrap_or("");
                    if parse_version_tuple(tag) > parse_version_tuple(&current_version) {
                        releases.push(json!({
                            "tag": tag,
                            "name": rel.get("name").and_then(Value::as_str).unwrap_or(tag),
                            "body": rel.get("body").and_then(Value::as_str).unwrap_or(""),
                            "url": rel.get("html_url").and_then(Value::as_str).unwrap_or(""),
                        }));
                    }
                }
                releases.sort_by(|a, b| {
                    let ta = a.get("tag").and_then(Value::as_str).unwrap_or("");
                    let tb = b.get("tag").and_then(Value::as_str).unwrap_or("");
                    parse_version_tuple(tb).cmp(&parse_version_tuple(ta))
                });
            }
        }
    }

    let mut commits: Vec<Value> = Vec::new();
    let mut changed_config_files: Vec<String> = Vec::new();
    let mut compare_url: Value = Value::Null;
    if update_available {
        let compare_path = format!("/compare/v{}...{}", current_version, latest_tag);
        if let Ok((200, body)) = github_get_text(&client, &compare_path, None).await {
            if let Ok(data) = serde_json::from_str::<Value>(&body) {
                compare_url = data
                    .get("html_url")
                    .and_then(Value::as_str)
                    .map(|s| json!(s))
                    .unwrap_or(Value::Null);
                if let Some(list) = data.get("commits").and_then(Value::as_array) {
                    for c in list {
                        let sha = c.get("sha").and_then(Value::as_str).unwrap_or("");
                        let message = c
                            .get("commit")
                            .and_then(|cm| cm.get("message"))
                            .and_then(Value::as_str)
                            .unwrap_or("");
                        commits.push(json!({
                            "hash": sha.chars().take(7).collect::<String>(),
                            "message": message.lines().next().unwrap_or(""),
                        }));
                    }
                }
                if let Some(list) = data.get("files").and_then(Value::as_array) {
                    for f in list {
                        let fname = f.get("filename").and_then(Value::as_str).unwrap_or("");
                        if CONFIG_ASSET_NAMES.contains(&fname) {
                            changed_config_files.push(fname.to_string());
                        }
                    }
                }
            }
        }
    }
    let config_files_changed = !changed_config_files.is_empty();
    let mut notices: Vec<String> = Vec::new();
    if update_available && deployment == "ghcr" {
        notices.push("admin.update.ghcr_notice".to_string());
    } else if update_available && deployment == "docker_local" {
        notices.push("admin.update.docker_local_notice".to_string());
    }
    if update_available && config_files_changed {
        notices.push("admin.update.config_files_changed".to_string());
    }
    let asset_urls: Map<String, Value> = if config_files_changed {
        asset_urls_all
            .into_iter()
            .filter(|(k, _)| changed_config_files.contains(k))
            .collect()
    } else {
        Map::new()
    };

    Json(json!({
        "current_version": format!("v{}", current_version),
        "latest_version": format!("v{}", latest_version),
        "update_available": update_available,
        "release_url": latest.get("html_url").and_then(Value::as_str).map(|s| json!(s)).unwrap_or(Value::Null),
        "compare_url": compare_url,
        "releases": releases,
        "commits": commits,
        "notices": notices,
        "config_files_changed": config_files_changed,
        "changed_config_files": changed_config_files,
        "asset_urls": asset_urls,
        "deployment_type": deployment,
    }))
    .into_response()
}

/// POST /api/system/update/perform
///
/// Deviation (deliberate and safe): upstream performs a git
/// fetch/checkout followed by a pip install for direct-Python
/// deployments. That must never run against a Rust binary — it cannot
/// update the binary and would corrupt the working tree. Docker
/// deployments return upstream's exact 400 guidance; local deployments
/// return an equivalent 400 explaining that the Rust binary/image must
/// be replaced by the operator.
pub async fn system_update_perform(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Query(params): Query<HashMap<String, String>>,
    _body: Option<Json<Value>>,
) -> Response {
    if let Err(r) = admin(&state, &headers, &params).await {
        return r;
    }
    match detect_deployment_type() {
        "ghcr" => err(
            StatusCode::BAD_REQUEST,
            "Cannot update from within a pre-built Docker container. Run 'docker compose up -d --pull always' on the host machine to update.",
        ),
        "docker_local" => err(
            StatusCode::BAD_REQUEST,
            "Cannot update from within a locally-built Docker container. Run 'docker compose down && git pull && docker compose -f docker-compose.dev.yml up -d --build' on the host machine to update.",
        ),
        _ => err(
            StatusCode::BAD_REQUEST,
            "Self-update is not supported by the Rust binary (Blombooru-RS): replace the binary or container image on the host (e.g. docker compose pull && docker compose up -d, or rebuild from source) and restart. The upstream git-checkout/pip update path does not apply to a compiled Rust binary.",
        ),
    }
}

// ---------------------------------------------------------------------------
// 7. GET /api/acknowledgements
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq)]
struct AckPackage {
    name: String,
    version: String,
    license: String,
    author: String,
    license_text: String,
}

fn html_escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

/// Upstream `_parse_acknowledgements_md`: split on `---` separators that
/// precede `Name: ` entries; preamble is the first segment.
fn parse_acknowledgements_md(content: &str) -> (String, Vec<AckPackage>) {
    let lines: Vec<&str> = content.lines().collect();
    let mut segments: Vec<Vec<&str>> = vec![Vec::new()];
    let mut i = 0;
    while i < lines.len() {
        let line = lines[i];
        if line.trim() == "---" {
            // Look ahead (skipping blank lines) for `Name: `.
            let mut j = i + 1;
            while j < lines.len() && lines[j].trim().is_empty() {
                j += 1;
            }
            if j < lines.len() && lines[j].starts_with("Name:") {
                segments.push(Vec::new());
                i += 1;
                continue;
            }
        }
        segments.last_mut().unwrap().push(line);
        i += 1;
    }
    let preamble = segments
        .first()
        .map(|s| s.join("\n").trim().to_string())
        .unwrap_or_default();
    let mut packages = Vec::new();
    for seg in segments.iter().skip(1) {
        let lic_idx = seg.iter().position(|l| l.trim() == "License Text:");
        let (meta_lines, license_text) = match lic_idx {
            Some(idx) => {
                let mut rest = &seg[idx + 1..];
                if !rest.is_empty() && rest[0].trim() == "===" {
                    rest = &rest[1..];
                }
                (&seg[..idx], rest.join("\n").trim().to_string())
            }
            None => (&seg[..], String::new()),
        };
        let mut meta: HashMap<String, String> = HashMap::new();
        for line in meta_lines {
            if let Some((k, v)) = line.split_once(':') {
                meta.insert(k.trim().to_lowercase(), v.trim().to_string());
            }
        }
        packages.push(AckPackage {
            name: meta.get("name").cloned().unwrap_or_default(),
            version: meta.get("version").cloned().unwrap_or_default(),
            license: meta.get("license").cloned().unwrap_or_default(),
            author: meta.get("author").cloned().unwrap_or_default(),
            license_text,
        });
    }
    (preamble, packages)
}

/// Minimal markdown inline formatting on already-escaped text:
/// `[text](url)`, `**bold**`, `` `code` ``.
fn inline_md(escaped: &str) -> String {
    let mut out = String::new();
    let chars: Vec<char> = escaped.chars().collect();
    let mut i = 0;
    while i < chars.len() {
        if chars[i] == '[' {
            // find ]( ... )
            let mut j = i + 1;
            while j < chars.len() && chars[j] != ']' {
                j += 1;
            }
            if j < chars.len() && j + 1 < chars.len() && chars[j + 1] == '(' {
                let label: String = chars[i + 1..j].iter().collect();
                let mut k = j + 2;
                while k < chars.len() && chars[k] != ')' {
                    k += 1;
                }
                if k < chars.len() {
                    let url: String = chars[j + 2..k].iter().collect();
                    out.push_str(&format!("<a href=\"{}\">{}</a>", url, label));
                    i = k + 1;
                    continue;
                }
            }
            out.push(chars[i]);
            i += 1;
        } else if chars[i] == '*' && i + 1 < chars.len() && chars[i + 1] == '*' {
            let mut j = i + 2;
            let mut found = None;
            while j + 1 < chars.len() {
                if chars[j] == '*' && chars[j + 1] == '*' {
                    found = Some(j);
                    break;
                }
                j += 1;
            }
            if let Some(end) = found {
                let inner: String = chars[i + 2..end].iter().collect();
                out.push_str(&format!("<strong>{}</strong>", inner));
                i = end + 2;
            } else {
                out.push(chars[i]);
                i += 1;
            }
        } else if chars[i] == '`' {
            let mut j = i + 1;
            while j < chars.len() && chars[j] != '`' {
                j += 1;
            }
            if j < chars.len() {
                let inner: String = chars[i + 1..j].iter().collect();
                out.push_str(&format!("<code>{}</code>", inner));
                i = j + 1;
            } else {
                out.push(chars[i]);
                i += 1;
            }
        } else {
            out.push(chars[i]);
            i += 1;
        }
    }
    out
}

/// Minimal block markdown (headings, paragraphs, simple lists) sufficient
/// for the acknowledgements preamble; the upstream server uses a full
/// markdown renderer, but only text content matters to the modal.
fn render_simple_markdown(text: &str) -> String {
    let mut html = String::new();
    let mut para: Vec<String> = Vec::new();
    let flush = |para: &mut Vec<String>, html: &mut String| {
        if !para.is_empty() {
            html.push_str(&format!(
                "<p>{}</p>",
                inline_md(&html_escape(&para.join(" ")))
            ));
            para.clear();
        }
    };
    for raw_line in text.lines() {
        let line = raw_line.trim();
        if line.is_empty() {
            flush(&mut para, &mut html);
        } else if let Some(rest) = line.strip_prefix("### ") {
            flush(&mut para, &mut html);
            html.push_str(&format!("<h3>{}</h3>", inline_md(&html_escape(rest))));
        } else if let Some(rest) = line.strip_prefix("## ") {
            flush(&mut para, &mut html);
            html.push_str(&format!("<h2>{}</h2>", inline_md(&html_escape(rest))));
        } else if let Some(rest) = line.strip_prefix("# ") {
            flush(&mut para, &mut html);
            html.push_str(&format!("<h1>{}</h1>", inline_md(&html_escape(rest))));
        } else if let Some(rest) = line.strip_prefix("- ") {
            flush(&mut para, &mut html);
            html.push_str(&format!(
                "<ul><li>{}</li></ul>",
                inline_md(&html_escape(rest))
            ));
        } else {
            para.push(line.to_string());
        }
    }
    flush(&mut para, &mut html);
    html
}

fn render_acknowledgements_html(preamble: &str, packages: &[AckPackage]) -> String {
    let mut sections: Vec<String> = Vec::new();
    if !preamble.trim().is_empty() {
        sections.push(format!(
            "<div class=\"acknowledgement-preamble bg p-3 md:p-4 border mb-4 text-sm\">{}</div>",
            render_simple_markdown(preamble)
        ));
    }
    for pkg in packages {
        let header = if pkg.version.is_empty() {
            format!("<h3>{}</h3>", html_escape(&pkg.name))
        } else {
            format!(
                "<h3>{} <code>{}</code></h3>",
                html_escape(&pkg.name),
                html_escape(&pkg.version)
            )
        };
        let mut meta_items = String::new();
        if !pkg.license.is_empty() {
            meta_items.push_str(&format!(
                "<li><strong>License</strong>: {}</li>",
                html_escape(&pkg.license)
            ));
        }
        if !pkg.author.is_empty() {
            meta_items.push_str(&format!(
                "<li><strong>Author</strong>: {}</li>",
                html_escape(&pkg.author)
            ));
        }
        let meta_html = if meta_items.is_empty() {
            String::new()
        } else {
            format!("<ul>{}</ul>", meta_items)
        };
        sections.push(format!(
            "<div class=\"acknowledgement-card bg p-3 md:p-4 border space-y-2\" data-pkg-name=\"{}\">{}{}<p><strong>License Text:</strong></p><pre>{}</pre></div>",
            html_escape(&pkg.name.to_lowercase()),
            header,
            meta_html,
            html_escape(&pkg.license_text),
        ));
    }
    sections.join("\n")
}

/// Shown only when no `ACKNOWLEDGEMENTS.md` exists at the application base
/// directory (upstream returns `{"html": null}` there; the Rust deployment
/// does not ship the generated upstream file, so keep the modal useful).
const ACK_FALLBACK_HTML: &str = concat!(
    "<div class=\"acknowledgement-preamble bg p-3 md:p-4 border mb-4 text-sm\">",
    "<h1>Acknowledgements</h1>",
    "<p>Blombooru is open source software licensed under the MIT License.</p>",
    "<p>This Rust build (Blombooru-RS) depends on the open-source crates ",
    "declared in its Cargo.toml/Cargo.lock (including axum, tokio, sqlx, ",
    "serde, serde_json, reqwest, redis, image, zip, chrono, tracing and ",
    "minijinja), whose full license texts ship with each crate. The complete ",
    "generated attribution list is rendered from an <code>ACKNOWLEDGEMENTS.md</code> ",
    "file placed at the application base directory, exactly as in the upstream ",
    "Python deployment.</p>",
    "</div>"
);

type AckCache = Mutex<Option<(PathBuf, u128, u64, String)>>;

fn ack_cache() -> &'static AckCache {
    static CACHE: OnceLock<AckCache> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(None))
}

/// Rendered acknowledgements HTML: parsed from `<base>/ACKNOWLEDGEMENTS.md`
/// when present (cached by mtime), otherwise the fallback constant.
fn acknowledgements_html(base_dir: &Path) -> String {
    let path = base_dir.join("ACKNOWLEDGEMENTS.md");
    let meta = std::fs::metadata(&path).ok();
    if let Some(meta) = meta {
        let mtime_key: u128 = meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|d| (d.as_secs() as u128) * 1_000_000_000 + d.subsec_nanos() as u128)
            .unwrap_or(0);
        let len = meta.len();
        if let Ok(guard) = ack_cache().lock() {
            if let Some((p, m, l, html)) = guard.as_ref() {
                if *p == path && *m == mtime_key && *l == len {
                    return html.clone();
                }
            }
        }
        if let Ok(content) = std::fs::read_to_string(&path) {
            let (preamble, packages) = parse_acknowledgements_md(&content);
            if !preamble.trim().is_empty() || !packages.is_empty() {
                let html = render_acknowledgements_html(&preamble, &packages);
                if let Ok(mut guard) = ack_cache().lock() {
                    *guard = Some((path, mtime_key, len, html.clone()));
                }
                return html;
            }
        }
    }
    ACK_FALLBACK_HTML.to_string()
}

/// GET /api/acknowledgements → `{html}` (unauthenticated, upstream parity).
pub async fn acknowledgements_get(State(state): State<Arc<AppState>>) -> Response {
    let base_dir = state.settings.read().await.base_dir.clone();
    let html = acknowledgements_html(&base_dir);
    Json(json!({"html": html})).into_response()
}

// ---------------------------------------------------------------------------
// 8. Legacy untracked-file endpoints
// ---------------------------------------------------------------------------

#[allow(dead_code)] // duplicate of endpoints_misc handlers; kept + tested
fn normalize_lexical_path(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::RootDir => out.push("/"),
            Component::Prefix(p) => out.push(p.as_os_str()),
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            Component::Normal(c) => out.push(c),
        }
    }
    out
}

/// Strip the Windows verbatim prefix (`\\?\`) that `canonicalize` adds, so
/// canonical and lexically-normalized paths compare equal.
#[allow(dead_code)] // duplicate of endpoints_misc handlers; kept + tested
fn de_verbatim(path: PathBuf) -> PathBuf {
    let s = path.to_string_lossy().into_owned();
    if let Some(rest) = s.strip_prefix(r"\\?\") {
        if let Some(unc) = rest.strip_prefix("UNC\\") {
            return PathBuf::from(format!(r"\\{}", unc));
        }
        return PathBuf::from(rest);
    }
    path
}

#[allow(dead_code)] // duplicate of endpoints_misc handlers; kept + tested
fn resolve_untracked_path(
    raw: &str,
    original_dir: &Path,
) -> Result<PathBuf, (StatusCode, &'static str)> {
    let raw_path = Path::new(raw);
    if !raw_path.is_absolute() {
        return Err((StatusCode::BAD_REQUEST, "Invalid file path"));
    }
    let orig = de_verbatim(
        std::fs::canonicalize(original_dir).unwrap_or_else(|_| original_dir.to_path_buf()),
    );
    let candidate = de_verbatim(
        std::fs::canonicalize(raw_path).unwrap_or_else(|_| normalize_lexical_path(raw_path)),
    );
    if !candidate.starts_with(&orig) {
        return Err((StatusCode::FORBIDDEN, "Access denied"));
    }
    if !candidate.is_file() {
        return Err((StatusCode::NOT_FOUND, "File not found"));
    }
    Ok(candidate)
}

#[allow(dead_code)] // duplicate of endpoints_misc handlers; kept + tested
fn mime_from_extension(path: &Path) -> &'static str {
    match path
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_lowercase()
        .as_str()
    {
        "jpg" | "jpeg" => "image/jpeg",
        "png" => "image/png",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "bmp" => "image/bmp",
        "avif" => "image/avif",
        "mp4" | "m4v" => "video/mp4",
        "webm" => "video/webm",
        "mov" => "video/quicktime",
        "mkv" => "video/x-matroska",
        _ => "application/octet-stream",
    }
}

#[allow(dead_code)] // duplicate of endpoints_misc handlers; kept + tested
async fn resolve_untracked_for_request(
    state: &Arc<AppState>,
    headers: &HeaderMap,
    params: &HashMap<String, String>,
) -> Result<PathBuf, Response> {
    admin(state, headers, params).await?;
    let raw = match params.get("path") {
        Some(p) => p.clone(),
        None => return Err(err(StatusCode::BAD_REQUEST, "Invalid file path")),
    };
    let original_dir = state.settings.read().await.original_dir();
    resolve_untracked_path(&raw, &original_dir).map_err(|(status, detail)| err(status, detail))
}

/// GET /api/admin/get-untracked-file-info?path=/abs/path
#[allow(dead_code)] // duplicate of endpoints_misc handlers; kept + tested
pub async fn admin_get_untracked_file_info(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Query(params): Query<HashMap<String, String>>,
) -> Response {
    let path = match resolve_untracked_for_request(&state, &headers, &params).await {
        Ok(p) => p,
        Err(r) => return r,
    };
    let size = std::fs::metadata(&path).map(|m| m.len()).unwrap_or(0);
    Json(json!({
        "name": path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default(),
        "size": size,
        "mime_type": mime_from_extension(&path),
    }))
    .into_response()
}

/// GET /api/admin/get-untracked-file?path=/abs/path
#[allow(dead_code)] // duplicate of endpoints_misc handlers; kept + tested
pub async fn admin_get_untracked_file(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Query(params): Query<HashMap<String, String>>,
) -> Response {
    let path = match resolve_untracked_for_request(&state, &headers, &params).await {
        Ok(p) => p,
        Err(r) => return r,
    };
    let bytes = match tokio::fs::read(&path).await {
        Ok(b) => b,
        Err(_) => return err(StatusCode::NOT_FOUND, "File not found"),
    };
    let filename = path
        .file_name()
        .map(|n| n.to_string_lossy().replace('"', "_"))
        .unwrap_or_else(|| "file".to_string());
    let mut resp = Response::new(axum::body::Body::from(bytes));
    resp.headers_mut().insert(
        header::CONTENT_TYPE,
        mime_from_extension(&path).parse().unwrap(),
    );
    if let Ok(v) = format!("attachment; filename=\"{}\"", filename).parse() {
        resp.headers_mut().insert(header::CONTENT_DISPOSITION, v);
    }
    resp
}

// ---------------------------------------------------------------------------
// Tests (pure logic)
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "blombooru-admin-test-{}-{}",
            tag,
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn stored() -> StoredSecrets {
        StoredSecrets {
            database_password: "dbpw".to_string(),
            redis_password: "redispw".to_string(),
            shared_tags_password: "sharedpw".to_string(),
            wd_tagger_api_key: "wdkey".to_string(),
        }
    }

    #[test]
    fn settings_unmask_allowlist_drops_unknown_database_and_secret() {
        let dir = temp_dir("settings-unmask");
        let update = json!({
            "secret_key": "attacker-controlled",
            "custom_future_key": {"x": 1},
            "redis": {"host": "redis", "port": 6379, "db": 0, "password": "***", "enabled": true},
            "shared_tags": {"enabled": true, "host": "h", "port": 5432, "name": "n", "user": "u", "password": "***"},
            "wd_tagger": {"external": {"enabled": true, "api_key": "***"}},
            "database": {"host": "db", "password": "***"},
            "items_per_page": 32,
        });
        let out = prepare_settings_update(update, &stored(), &dir).unwrap();
        assert!(out.get("secret_key").is_none());
        // Allowlist: unknown keys and `database` are stripped on PATCH.
        assert!(out.get("custom_future_key").is_none());
        assert!(out.get("database").is_none());
        assert_eq!(out["redis"]["password"], json!("redispw"));
        assert_eq!(out["shared_tags"]["password"], json!("sharedpw"));
        assert_eq!(out["wd_tagger"]["external"]["api_key"], json!("wdkey"));
        assert_eq!(out["items_per_page"], json!(32));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn settings_new_password_not_overwritten_by_unmask() {
        let dir = temp_dir("settings-newpw");
        let update = json!({"redis": {"password": "brand-new"}});
        let out = prepare_settings_update(update, &stored(), &dir).unwrap();
        assert_eq!(out["redis"]["password"], json!("brand-new"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn custom_background_sanitize_clamps_and_validates() {
        let bg = sanitize_custom_background_value(&json!({
            "enabled": true,
            "media_id": 5,
            "uploaded_filename": "../evil.png",
            "blur": 999, "brightness": -3, "zoom": 99999, "size": "bogus", "opacity": "40"
        }));
        assert_eq!(bg["uploaded_filename"], Value::Null);
        assert_eq!(bg["media_id"], json!(5));
        assert_eq!(bg["blur"], json!(50));
        assert_eq!(bg["brightness"], json!(0));
        assert_eq!(bg["zoom"], json!(500));
        assert_eq!(bg["size"], json!("cover"));
        assert_eq!(bg["opacity"], json!(40));
        assert!(bg["enabled"].as_bool().unwrap());

        // Valid uploaded filename wins over media_id.
        let bg2 = sanitize_custom_background_value(&json!({
            "enabled": true, "media_id": 5,
            "uploaded_filename": "bg_0123456789abcdef0123456789abcdef.jpg"
        }));
        assert_eq!(bg2["media_id"], Value::Null);
        assert_eq!(
            bg2["uploaded_filename"],
            json!("bg_0123456789abcdef0123456789abcdef.jpg")
        );
        // Defaults fill the rest.
        assert_eq!(bg2["blur"], json!(10));
        assert_eq!(bg2["saturation"], json!(65));
    }

    #[test]
    fn settings_rejects_missing_uploaded_background_file() {
        let dir = temp_dir("settings-missing-bg");
        let update = json!({
            "custom_background": {
                "enabled": true, "media_id": null,
                "uploaded_filename": "bg_0123456789abcdef0123456789abcdef.jpg"
            }
        });
        let res = prepare_settings_update(update, &stored(), &dir);
        assert_eq!(res.unwrap_err(), "Uploaded background file not found");

        // With the file present it passes and enabled stays true.
        std::fs::write(
            dir.join("bg_0123456789abcdef0123456789abcdef.jpg"),
            b"not-really-a-jpeg-but-present",
        )
        .unwrap();
        let update = json!({
            "custom_background": {
                "enabled": true, "media_id": 9,
                "uploaded_filename": "bg_0123456789abcdef0123456789abcdef.jpg"
            }
        });
        let out = prepare_settings_update(update, &stored(), &dir).unwrap();
        assert_eq!(out["custom_background"]["media_id"], Value::Null);
        assert!(out["custom_background"]["enabled"].as_bool().unwrap());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn settings_disables_bg_when_no_source() {
        let dir = temp_dir("settings-bg-disabled");
        let out = prepare_settings_update(
            json!({"custom_background": {"enabled": true, "media_id": null, "uploaded_filename": null}}),
            &stored(),
            &dir,
        )
        .unwrap();
        assert_eq!(out["custom_background"]["enabled"], json!(false));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn background_filename_validation() {
        assert!(is_valid_background_filename("bg_0123456789abcdef.jpg"));
        assert!(is_valid_background_filename(
            "bg_0123456789abcdef0123456789abcdef0123456789abcdef0123456789ab.webp"
        ));
        assert!(!is_valid_background_filename("bg_ABCDEF0123456789.jpg"));
        assert!(!is_valid_background_filename("bg_short.jpg"));
        assert!(!is_valid_background_filename("../bg_0123456789abcdef.jpg"));
        assert!(!is_valid_background_filename("bg_0123456789abcdef.exe"));
        assert!(!is_valid_background_filename("photo.jpg"));
    }

    #[test]
    fn theme_slug_and_unique_id() {
        assert_eq!(slugify_theme_name("My Cool Theme!"), "my_cool_theme");
        assert_eq!(slugify_theme_name("  --Weird__Name--  "), "weird_name");
        assert_eq!(slugify_theme_name("!!!"), "custom");
        assert_eq!(slugify_theme_name(""), "custom");
        let existing: HashSet<String> = ["custom_my_theme".to_string()].into_iter().collect();
        assert_eq!(
            unique_theme_id("my_theme", &existing).unwrap(),
            "custom_my_theme_2"
        );
        let empty = HashSet::new();
        assert_eq!(
            unique_theme_id("my_theme", &empty).unwrap(),
            "custom_my_theme"
        );
    }

    #[test]
    fn theme_id_safety_and_builtin_protection() {
        assert!(is_safe_theme_id("custom_my_theme_2"));
        assert!(!is_safe_theme_id("../secret"));
        assert!(!is_safe_theme_id("a/b"));
        assert!(!is_safe_theme_id("a\\b"));
        assert!(!is_safe_theme_id("a.css"));
        assert!(!is_safe_theme_id(""));
        assert!(is_builtin_theme_id("default_dark"));
        assert!(!is_builtin_theme_id("custom_nope"));
        assert_eq!(resolve_backup_theme_id("dracula"), "dracula");
        assert_eq!(resolve_backup_theme_id("custom_whatever"), "default_dark");
        assert_eq!(resolve_backup_theme_id(""), "default_dark");
    }

    #[test]
    fn css_sanitize_blocks_and_strips() {
        assert!(sanitize_css("a { color: red; }").is_ok());
        assert!(sanitize_css("a { width: expression(alert(1)); }").is_err());
        assert!(sanitize_css("a { background: url(javascript:alert(1)); }").is_err());
        assert!(sanitize_css("</style><script>alert(1)</script>").is_err());
        assert!(sanitize_css(&"a{color:red}".repeat(6000)).is_err());
        let cleaned = sanitize_css("/* banner */ a { /* inline */ color: red; }").unwrap();
        assert!(!cleaned.contains("banner"));
        assert!(cleaned.contains("color: red"));
    }

    #[test]
    fn css_var_extraction() {
        let css = ":root { --primary-color: #123456; --background:#abcdef }";
        assert_eq!(
            extract_css_var(css, "--primary-color"),
            Some("#123456".to_string())
        );
        assert_eq!(
            extract_css_var(css, "--background"),
            Some("#abcdef".to_string())
        );
        assert_eq!(extract_css_var(css, "--missing"), None);
    }

    #[test]
    fn near_duplicate_merge_clamps() {
        assert_eq!(
            merged_near_duplicate_settings(Some(false), Some(100), (true, 31)),
            (false, 64)
        );
        assert_eq!(
            merged_near_duplicate_settings(None, Some(-5), (true, 31)),
            (true, 0)
        );
        assert_eq!(
            merged_near_duplicate_settings(None, None, (false, 12)),
            (false, 12)
        );
        assert_eq!(
            merged_near_duplicate_settings(Some(true), Some(31), (false, 0)),
            (true, 31)
        );
    }

    #[test]
    fn version_tuple_parsing() {
        assert_eq!(parse_version_tuple("v1.36.2"), vec![1, 36, 2]);
        assert_eq!(parse_version_tuple("2.1.0"), vec![2, 1, 0]);
        assert!(parse_version_tuple("v2.2.0") > parse_version_tuple("2.1.0"));
        assert_eq!(parse_version_tuple("garbage"), vec![0]);
        assert_eq!(parse_version_tuple(""), vec![0]);
    }

    #[test]
    fn deployment_type_mapping() {
        assert_eq!(deployment_type_from(false, "ghcr"), "local");
        assert_eq!(deployment_type_from(true, "ghcr"), "ghcr");
        assert_eq!(deployment_type_from(true, "local"), "docker_local");
        assert_eq!(deployment_type_from(true, ""), "docker_local");
    }

    #[test]
    fn acknowledgements_parse_and_render() {
        let md = "# Acknowledgements\n\nBlombooru is MIT.\n\n---\n\nName: foo\nVersion: 1.0\nLicense: MIT\nAuthor: Jane\nLicense Text:\n===\nFoo license line.\n\n---\n\nName: bar\nLicense: Apache-2.0\nLicense Text:\n===\nBar <text>.\n";
        let (preamble, packages) = parse_acknowledgements_md(md);
        assert!(preamble.contains("Blombooru is MIT"));
        assert_eq!(packages.len(), 2);
        assert_eq!(packages[0].name, "foo");
        assert_eq!(packages[0].version, "1.0");
        assert_eq!(packages[0].license_text, "Foo license line.");
        assert_eq!(packages[1].license, "Apache-2.0");
        let html = render_acknowledgements_html(&preamble, &packages);
        assert!(html.contains("acknowledgement-card"));
        assert!(html.contains("data-pkg-name=\"foo\""));
        assert!(html.contains("Bar &lt;text&gt;."));
        assert!(!html.contains("Bar <text>."));
    }

    #[test]
    fn acknowledgements_fallback_when_file_missing() {
        let dir = temp_dir("ack-missing");
        let html = acknowledgements_html(&dir);
        assert!(html.contains("Acknowledgements"));
        // And a present file wins over the fallback.
        std::fs::write(
            dir.join("ACKNOWLEDGEMENTS.md"),
            "# Acknowledgements\n\nCustom preamble.\n\n---\n\nName: zzpkg\nLicense: MIT\nLicense Text:\n===\nZZ license.\n",
        )
        .unwrap();
        let html = acknowledgements_html(&dir);
        assert!(html.contains("Custom preamble."));
        assert!(html.contains("zzpkg"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn lexical_path_normalization() {
        let p = normalize_lexical_path(Path::new("/media/original/../secret.jpg"));
        assert_eq!(p, PathBuf::from("/media/secret.jpg"));
        let p = normalize_lexical_path(Path::new("/media/./original/a.jpg"));
        assert_eq!(p, PathBuf::from("/media/original/a.jpg"));
    }

    #[test]
    fn untracked_path_guards() {
        let dir = temp_dir("untracked");
        let original = dir.join("media").join("original");
        std::fs::create_dir_all(&original).unwrap();
        let inside = original.join("pic.jpg");
        std::fs::write(&inside, b"x").unwrap();

        // Relative -> 400
        let rel = resolve_untracked_path("media/original/pic.jpg", &original);
        assert_eq!(rel.unwrap_err().0, StatusCode::BAD_REQUEST);
        // Outside -> 403
        let outside = resolve_untracked_path(dir.join("secret.jpg").to_str().unwrap(), &original);
        assert_eq!(outside.unwrap_err().0, StatusCode::FORBIDDEN);
        // Inside but missing -> 404
        let missing =
            resolve_untracked_path(original.join("nope.jpg").to_str().unwrap(), &original);
        assert_eq!(missing.unwrap_err().0, StatusCode::NOT_FOUND);
        // Inside existing -> ok
        assert!(resolve_untracked_path(inside.to_str().unwrap(), &original).is_ok());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn shared_config_parsing_and_defaults() {
        let env = |_: &str| -> Option<String> { None };
        let cfg = shared_config_from_merged(&json!({}), &env);
        assert!(!cfg.enabled);
        assert_eq!(cfg.host, "shared-tag-db");
        assert_eq!(cfg.port, 5432);
        assert_eq!(cfg.name, "shared_tags");
        assert_eq!(cfg.user, "postgres");
        assert_eq!(cfg.password, "");

        let merged = json!({"shared_tags": {
            "enabled": true, "host": "dbhost", "port": 5544,
            "name": "sharedx", "user": "svc", "password": "pw"
        }});
        let cfg = shared_config_from_merged(&merged, &env);
        assert!(cfg.enabled);
        assert_eq!(cfg.host, "dbhost");
        assert_eq!(cfg.port, 5544);
        assert_eq!(cfg.name, "sharedx");
        assert_eq!(cfg.password, "pw");

        let env2 = |k: &str| -> Option<String> {
            match k {
                "SHARED_TAG_DB_HOST" => Some("envhost".to_string()),
                "SHARED_TAG_DB_PORT" => Some("6000".to_string()),
                "SHARED_TAG_DB_PASSWORD" => Some("envpw".to_string()),
                _ => None,
            }
        };
        let cfg = shared_config_from_merged(&json!({}), &env2);
        assert_eq!(cfg.host, "envhost");
        assert_eq!(cfg.port, 6000);
        assert_eq!(cfg.password, "envpw");
    }

    #[test]
    fn secret_sanitization() {
        assert_eq!(
            sanitize_secret("redis://:hunter2@redis:6379 failed", "hunter2"),
            "redis://:***@redis:6379 failed"
        );
        assert_eq!(sanitize_secret("no secret here", ""), "no secret here");
    }

    #[test]
    fn theme_create_update_delete_roundtrip() {
        let dir = temp_dir("theme-roundtrip");
        let created = create_custom_theme(
            &dir,
            "My Theme",
            true,
            ":root{--background:#111}",
            "dracula",
        )
        .unwrap();
        let id = created["id"].as_str().unwrap().to_string();
        assert!(id.starts_with("custom_my_theme"));
        assert_eq!(created["backup_theme_id"], json!("dracula"));
        assert_eq!(created["background_color"], json!("#111"));
        assert!(theme_css_path(&dir, &id).exists());

        // Built-in id is not a custom theme.
        assert!(lookup_custom_theme(&dir, "default_dark").is_none());
        assert!(lookup_custom_theme(&dir, &id).is_some());
        // Traversal id is rejected.
        assert!(lookup_custom_theme(&dir, "../custom_my_theme").is_none());

        // Export bundle contains theme.css + theme.json.
        let (_, meta) = lookup_custom_theme(&dir, &id).unwrap();
        let bundle = build_theme_bundle(&dir, &id, &meta).unwrap();
        let mut archive = zip::ZipArchive::new(Cursor::new(bundle)).unwrap();
        assert!(archive.by_name("theme.css").is_ok());
        assert!(archive.by_name("theme.json").is_ok());
        let _ = std::fs::remove_dir_all(&dir);
    }
}

// ---------------------------------------------------------------------------
// Property tests (historical bug fixes as invariants; bounded strategies)
// ---------------------------------------------------------------------------

#[cfg(test)]
mod prop_tests {
    use super::*;
    use proptest::prelude::*;

    const HEX: &[char] = &['0', '1', '9', 'a', 'f', 'c', 'e'];

    fn text_from(alphabet: &'static [char], max: u32) -> impl Strategy<Value = String> {
        prop::collection::vec(0..alphabet.len(), 0..=max as usize)
            .prop_map(move |idx| idx.into_iter().map(|i| alphabet[i]).collect())
    }

    fn stored_pw(p: &str) -> StoredSecrets {
        StoredSecrets {
            database_password: format!("db-{}", p),
            redis_password: format!("redis-{}", p),
            shared_tags_password: format!("shared-{}", p),
            wd_tagger_api_key: format!("wd-{}", p),
        }
    }

    fn uniq_temp_dir(tag: &str) -> PathBuf {
        use std::sync::atomic::{AtomicUsize, Ordering};
        static CTR: AtomicUsize = AtomicUsize::new(0);
        let n = CTR.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "blombooru-admin-prop-{}-{}-{}",
            tag,
            std::process::id(),
            n
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(48))]

        #[test]
        fn sanitize_secret_invariants(
            text in text_from(&['a', 'b', ':', '/', '@', ' ', 'x'], 40),
            secret in text_from(&['a', 'b', 'x', 'h', '2'], 12),
        ) {
            prop_assume!(!secret.is_empty() && secret.chars().count() >= 2 && secret != "***");
            prop_assume!(!"***".contains(&secret));
            let out = sanitize_secret(&text, &secret);
            assert!(!out.contains(&secret));
            if !text.contains(&secret) {
                assert_eq!(&out, &text);
            }
            assert_eq!(sanitize_secret(&text, ""), text.clone());
            assert_eq!(sanitize_secret(&out, &secret), out.clone());
        }

        #[test]
        fn settings_unmask_unknown_secret_and_new_passwords(
            pw in text_from(&['a', 'b', 'c', '1', '2', '-'], 10),
            new_pw in text_from(&['n', 'e', 'w', '9', '-'], 10),
            mask_db in any::<bool>(),
            mask_redis in any::<bool>(),
            mask_shared in any::<bool>(),
            mask_wd in any::<bool>(),
            unknown in -100..100i64,
        ) {
            prop_assume!(!pw.is_empty());
            let stored = stored_pw(&pw);
            let pick = |mask: bool| if mask { "***".to_string() } else { format!("new-{}", new_pw) };
            let mut update = json!({
                "secret_key": "attacker",
                "custom_future_key": {"x": unknown},
                "items_per_page": unknown,
                "database": {"host": "db", "password": pick(mask_db)},
                "redis": {"host": "redis", "password": pick(mask_redis)},
                "shared_tags": {"password": pick(mask_shared)},
                "wd_tagger": {"external": {"api_key": pick(mask_wd)}},
            });
            // exact "*** " (trailing space) must NOT be unmasked
            update["redis"]["password"] = if mask_redis { json!("***") } else { json!("*** ") };
            let dir = std::env::temp_dir().join("blombooru-admin-prop-no-bg");
            let out = prepare_settings_update(update, &stored, &dir).unwrap();
            assert!(out.get("secret_key").is_none());
            // Allowlist: unknown keys and `database` are stripped on PATCH.
            assert!(out.get("custom_future_key").is_none());
            assert!(out.get("database").is_none());
            assert_eq!(out["items_per_page"], json!(unknown));
            if mask_redis {
                assert_eq!(out["redis"]["password"], json!(stored.redis_password.clone()));
            } else {
                assert_eq!(out["redis"]["password"], json!("*** "));
            }
            assert_eq!(out["shared_tags"]["password"], json!(if mask_shared { stored.shared_tags_password.clone() } else { format!("new-{}", new_pw) }));
            assert_eq!(out["wd_tagger"]["external"]["api_key"], json!(if mask_wd { stored.wd_tagger_api_key.clone() } else { format!("new-{}", new_pw) }));
            // non-object payloads rejected
            for bad in [json!([1, 2]), json!("str"), json!(42), Value::Null] {
                assert!(prepare_settings_update(bad, &stored, &dir).is_err());
            }
        }

        #[test]
        fn custom_background_numeric_clamps(
            blur in -1000..1001i64,
            brightness in -1000..1001i64,
            saturation in -1000..1001i64,
            contrast in -1000..1001i64,
            zoom in -1000..2000i64,
            pos_x in -1000..1001i64,
            pos_y in -1000..1001i64,
            opacity in -1000..1001i64,
        ) {
            let bg = sanitize_custom_background_value(&json!({
                "blur": blur, "brightness": brightness, "saturation": saturation,
                "contrast": contrast, "zoom": zoom, "position_x": pos_x,
                "position_y": pos_y, "opacity": opacity, "extra_key": 1,
            }));
            assert_eq!(bg["blur"], json!(blur.clamp(0, 50)));
            assert_eq!(bg["brightness"], json!(brightness.clamp(0, 200)));
            assert_eq!(bg["saturation"], json!(saturation.clamp(0, 200)));
            assert_eq!(bg["contrast"], json!(contrast.clamp(0, 200)));
            assert_eq!(bg["zoom"], json!(zoom.clamp(10, 500)));
            assert_eq!(bg["position_x"], json!(pos_x.clamp(0, 100)));
            assert_eq!(bg["position_y"], json!(pos_y.clamp(0, 100)));
            assert_eq!(bg["opacity"], json!(opacity.clamp(0, 100)));
            let obj = bg.as_object().unwrap();
            assert_eq!(obj.len(), 12);
            assert!(!obj.contains_key("extra_key"));
            assert_eq!(bg["size"], json!("cover"));
            assert_eq!(bg["enabled"], json!(false));
        }

        #[test]
        fn custom_background_bool_defaults_and_nonobject(
            kind in 0..6usize,
            media in -10..20i64,
            uploaded in text_from(&['b', 'g', '_', '0', 'a', 'f', '.', 'p', 'j', '/', 'A'], 40),
            size_idx in 0..7usize,
        ) {
            let sizes = ["cover", "contain", "tile", "auto", "bogus", "COVER", ""];
            let size = sizes[size_idx];
            // bool numeric fields -> defaults (not 0/1)
            let bg = sanitize_custom_background_value(&json!({
                "blur": true, "brightness": false, "saturation": true, "contrast": true,
                "zoom": false, "position_x": true, "position_y": false, "opacity": true,
            }));
            assert_eq!(bg["blur"], json!(10));
            assert_eq!(bg["brightness"], json!(100));
            assert_eq!(bg["saturation"], json!(65));
            assert_eq!(bg["contrast"], json!(100));
            assert_eq!(bg["zoom"], json!(100));
            assert_eq!(bg["position_x"], json!(50));
            assert_eq!(bg["position_y"], json!(50));
            assert_eq!(bg["opacity"], json!(25));
            // non-object -> exact defaults
            let defaults = json!({
                "enabled": false, "media_id": null, "uploaded_filename": null,
                "blur": 10, "brightness": 100, "saturation": 65, "contrast": 100,
                "zoom": 100, "size": "cover", "position_x": 50, "position_y": 50, "opacity": 25,
            });
            let nonobj = [Value::Null, json!("x"), json!(3), json!([1]), json!(true), json!(1.5)][kind].clone();
            assert_eq!(sanitize_custom_background_value(&nonobj), defaults);
            // uploaded / media_id / size interplay
            let bg2 = sanitize_custom_background_value(&json!({
                "media_id": media, "uploaded_filename": uploaded, "size": size,
            }));
            let valid = is_valid_background_filename(&uploaded);
            if valid {
                assert_eq!(bg2["uploaded_filename"], json!(uploaded.clone()));
                assert_eq!(bg2["media_id"], Value::Null);
            } else {
                assert_eq!(bg2["uploaded_filename"], Value::Null);
                if media > 0 { assert_eq!(bg2["media_id"], json!(media)); } else { assert_eq!(bg2["media_id"], Value::Null); }
            }
            let expected_size = if ["cover", "contain", "tile", "auto"].contains(&size) { size } else { "cover" };
            assert_eq!(bg2["size"], json!(expected_size));
        }

        #[test]
        fn background_filename_patterns(
            hex_len in 0..80usize,
            ext_idx in 0..9usize,
            hex_chars in prop::collection::vec(0..HEX.len(), 0..70),
        ) {
            let exts = ["jpg", "png", "webp", "gif", "avif", "jpeg", "JPG", "exe", ""];
            let ext = exts[ext_idx];
            let hexpart: String = (0..hex_len).map(|i| {
                if hex_chars.is_empty() { 'a' } else { HEX[hex_chars[i % hex_chars.len()]] }
            }).collect();
            let name = format!("bg_{}.{}", hexpart, ext);
            let expected = (16..=64).contains(&hex_len)
                && hexpart.chars().count() == hex_len
                && ["jpg", "png", "webp", "gif", "avif"].contains(&ext)
                && hexpart.chars().all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase());
            assert_eq!(is_valid_background_filename(&name), expected);
            assert!(!is_valid_background_filename(&format!("bg_{}.{}", "A".repeat(16), "jpg")));
            assert!(!is_valid_background_filename(&format!("bg_{}.{}", "a".repeat(15), "jpg")));
            assert!(!is_valid_background_filename(&format!("bg_{}.{}", "a".repeat(65), "jpg")));
            assert!(is_valid_background_filename(&format!("bg_{}.{}", "0123456789abcdef", "png")));
            assert!(!is_valid_background_filename(&format!("../bg_{}.jpg", "0".repeat(16))));
            assert!(!is_valid_background_filename(&format!("bg_{}.jpg.png", "0".repeat(16))));
            // any valid name has no separators / allowed ext (forward invariant on generated)
            if is_valid_background_filename(&name) {
                assert!(!name.contains('/') && !name.contains('\\'));
            }
            let _ = hex_len;
        }

        #[test]
        fn css_var_extraction_cases(
            color in text_from(&['#', 'a', 'b', '1', '2', 'f', '-'], 10),
            pad in 0..4usize,
            upper in any::<bool>(),
        ) {
            prop_assume!(!color.is_empty());
            let var = if upper { "--PRIMARY-COLOR" } else { "--primary-color" };
            let spaces = ["", " ", "   ", "\t"][pad];
            let css = format!(":root{{{} {}:{} ; --background:#abc }}", var, spaces, color);
            // value comes from the lower-cased copy
            assert_eq!(extract_css_var(&css, "--primary-color"), Some(color.trim().to_lowercase()));
            assert_eq!(extract_css_var(&css, "--background"), Some("#abc".to_string()));
            assert_eq!(extract_css_var(&css, "--missing-var"), None);
            assert_eq!(extract_css_var("a{color:red}", "--primary-color"), None);
            // empty first declaration is skipped in favour of a later one
            let css2 = format!("--x:; --x: {};", color);
            assert_eq!(extract_css_var(&css2, "--X"), Some(color.trim().to_lowercase()));
            // a longer name sharing the prefix does not match (next char is '-')
            let css3 = format!("--x-extra: red; --x: {};", color);
            assert_eq!(extract_css_var(&css3, "--x"), Some(color.trim().to_lowercase()));
        }

        #[test]
        fn css_sanitize_blocks_and_keeps_allowed(
            word in text_from(&['a', 'b', 'c', '1'], 6),
            case_idx in 0..3usize,
            spaces in 0..3usize,
        ) {
            prop_assume!(!word.is_empty());
            let sp = ["", " ", "  "][spaces];
            let expr = ["expression", "EXPRESSION", "Expression"][case_idx];
            let blocked = [
                format!("a{{width:{} {}(alert(1))}}", expr, sp),
                format!("a{{background:url(javascript{}:alert(1))}}", sp),
                format!("a{{background:url(JAVASCRIPT{}:x)}}", sp),
                "a{-moz-binding:url(x)}".to_string(),
                "</style><script>alert(1)</script>".to_string(),
                "< script >x".to_string(),
                "< / style >x".to_string(),
            ];
            for css in &blocked {
                assert!(css_contains_blocked(css), "should block: {}", css);
                assert!(sanitize_css(css).is_err());
            }
            // allowed constructs: bare words without the trigger punctuation
            let allowed = format!("a{{color:{}; content:'expression'; background:url(image.png); margin:{}px}}", word, word.len());
            let cleaned = sanitize_css(&allowed).unwrap();
            assert!(cleaned.contains("color:"));
            assert!(cleaned.contains("image.png"));
            // control chars stripped, size cap enforced
            let with_ctrl = format!("a{{color:red}}{}\u{1}\u{7f}b{{}}", word);
            let cleaned2 = sanitize_css(&with_ctrl).unwrap();
            assert!(!cleaned2.contains('\u{1}') && !cleaned2.contains('\u{7f}'));
            assert!(sanitize_css(&"a{color:red}".repeat(6000)).is_err());
            // comments stripped outside quotes, kept inside quotes
            let commented = format!("/* {} */ a{{content:'/*keep{}*/'; color:red}} /*tail*/", word, word);
            let cleaned3 = sanitize_css(&commented).unwrap();
            assert!(cleaned3.contains("/*keep"));
            assert!(!cleaned3.contains("tail"));
            assert!(strip_css_comments("a{} /* unterminated").contains("a{}"));
        }

        #[test]
        fn theme_slug_unique_and_id_safety(
            s in text_from(&['a', 'B', '1', '_', '-', ' ', '!', 'é', '\t'], 24),
            k in 0..6usize,
            base_word in text_from(&['a', 'b', 'c', '0', '_'], 8),
        ) {
            let slug = slugify_theme_name(&s);
            assert!(!slug.is_empty());
            assert!(slug.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_'));
            assert!(!slug.starts_with('_') && !slug.ends_with('_'));
            assert_eq!(slugify_theme_name(&slug), slug.clone());
            // unique id: sequential existing candidates are skipped
            prop_assume!(!base_word.is_empty());
            let base = base_word.trim_matches('_').to_string();
            prop_assume!(!base.is_empty());
            let mut existing: HashSet<String> = HashSet::new();
            existing.insert(format!("custom_{}", base));
            for i in 2..=(k + 1) {
                existing.insert(format!("custom_{}_{}", base, i));
            }
            let got = unique_theme_id(&base, &existing).unwrap();
            assert!(!existing.contains(&got));
            assert!(got.starts_with(&format!("custom_{}", base)));
            assert!(is_safe_theme_id(&got));
            assert_eq!(got, format!("custom_{}_{}", base, k + 2));
            // safe / unsafe ids
            let safe: String = (0..(1 + k % 20)).map(|i| ['a', 'Z', '0', '_', '-'][i % 5]).collect();
            assert!(is_safe_theme_id(&safe));
            assert!(!is_safe_theme_id(&"a".repeat(129)));
            for bad in ['/', '\\', '.', ':', ' ', ';'] {
                assert!(!is_safe_theme_id(&format!("ab{}cd", bad)));
            }
            assert!(!is_safe_theme_id(""));
        }

        #[test]
        fn builtin_backup_and_theme_name_validation(
            name in text_from(&['a', 'B', ' ', 'é', '1'], 90),
            idx in 0..200usize,
            other in text_from(&['a', 'b', 'x', '_'], 12),
        ) {
            let builtins = crate::pages::builtin_theme_dicts();
            if !builtins.is_empty() {
                let id = builtins[idx % builtins.len()]["id"].as_str().unwrap().to_string();
                assert!(is_builtin_theme_id(&id));
                assert_eq!(resolve_backup_theme_id(&format!("  {}  ", id)), id.clone());
            }
            prop_assume!(!is_builtin_theme_id(other.trim()));
            assert_eq!(resolve_backup_theme_id(&other), "default_dark");
            let trimmed = name.trim();
            let res = validate_theme_name(&name);
            if trimmed.is_empty() || trimmed.chars().count() > 80 {
                assert!(res.is_err());
            } else {
                assert_eq!(res.unwrap(), trimmed.to_string());
            }
        }

        #[test]
        fn near_duplicate_and_port_parsing(
            enabled in any::<bool>(),
            has_enabled in any::<bool>(),
            maxd in any::<i64>(),
            has_max in any::<bool>(),
            cur_enabled in any::<bool>(),
            cur_max in any::<i64>(),
            port in -10..70000i64,
            port_s in text_from(&['6', '3', '7', '9', ' ', 'a', '.', '5'], 8),
        ) {
            let got = merged_near_duplicate_settings(
                if has_enabled { Some(enabled) } else { None },
                if has_max { Some(maxd) } else { None },
                (cur_enabled, cur_max),
            );
            assert_eq!(got.0, if has_enabled { enabled } else { cur_enabled });
            assert_eq!(got.1, (if has_max { maxd } else { cur_max }).clamp(0, 64));
            assert!((0..=64).contains(&got.1));
            // parse_port_value: in-range numbers win, otherwise default
            let got_port = parse_port_value(Some(&json!(port)), 6379);
            if (1..=65535).contains(&port) {
                assert_eq!(got_port, port as u16);
            } else {
                assert_eq!(got_port, 6379);
            }
            let expected_port_s = port_s.trim().parse::<i64>().ok()
                .or_else(|| port_s.trim().parse::<f64>().ok().map(|f| f as i64))
                .filter(|p| (1..=65535).contains(p)).map(|p| p as u16).unwrap_or(5432);
            assert_eq!(parse_port_value(Some(&json!(port_s.clone())), 5432), expected_port_s);
            assert_eq!(parse_port_value(None, 1111), 1111);
            assert_eq!(parse_port_value(Some(&json!(true)), 2222), 2222);
        }

        #[test]
        fn version_tuple_and_deployment(
            comps in prop::collection::vec(0..1000u64, 1..6),
            other in prop::collection::vec(0..1000u64, 1..6),
            bad_token in text_from(&['x', 'a', '1', '-', '.'], 4),
        ) {
            let joined = comps.iter().map(|n| n.to_string()).collect::<Vec<_>>().join(".");
            assert_eq!(parse_version_tuple(&joined), comps.clone());
            assert_eq!(parse_version_tuple(&format!("v{}", joined)), comps.clone());
            assert_eq!(parse_version_tuple(&format!("vv{}", joined)), comps.clone());
            assert_eq!(parse_version_tuple(&format!("V{}", joined)), vec![0]);
            assert_eq!(parse_version_tuple("001.02"), vec![1, 2]);
            if comps.len() == other.len() {
                let ja = comps.iter().map(|n| n.to_string()).collect::<Vec<_>>().join(".");
                let jb = other.iter().map(|n| n.to_string()).collect::<Vec<_>>().join(".");
                assert_eq!(parse_version_tuple(&ja) < parse_version_tuple(&jb), comps < other);
                assert_eq!(parse_version_tuple(&ja) == parse_version_tuple(&jb), comps == other);
            }
            prop_assume!(!bad_token.is_empty() && bad_token.trim().parse::<u64>().is_err() && !bad_token.contains('.'));
            assert_eq!(parse_version_tuple(&format!("1.{}.3", bad_token)), vec![0]);
            assert_eq!(parse_version_tuple(""), vec![0]);
            assert_eq!(parse_version_tuple("1.2.x"), vec![0]);
            assert_eq!(parse_version_tuple("99999999999999999999999"), vec![0]);
            assert_eq!(deployment_type_from(false, "ghcr"), "local");
            assert_eq!(deployment_type_from(true, "ghcr"), "ghcr");
            assert_eq!(deployment_type_from(true, "local"), "docker_local");
        }

        #[test]
        fn lexical_segments_normalize_to_stack(
            segs in prop::collection::vec(text_from(&['a', 'b', 'c', '1'], 5), 1..8),
            ops in prop::collection::vec(0..3usize, 0..7),
        ) {
            // Build /seg/seg/../seg/./seg style paths and a stack oracle.
            let mut path = String::from("/base");
            let mut stack: Vec<String> = vec!["base".to_string()];
            for (i, seg) in segs.iter().enumerate() {
                let op = ops.get(i).copied().unwrap_or(0);
                match op {
                    1 => { path.push_str("/.."); stack.pop(); }
                    2 => { path.push_str("/."); }
                    _ => {
                        prop_assume!(!seg.is_empty());
                        path.push_str(&format!("/{}", seg));
                        stack.push(seg.clone());
                    }
                }
            }
            let norm = normalize_lexical_path(Path::new(&path));
            let comps: Vec<String> = norm.components().filter_map(|c| match c {
                std::path::Component::Normal(s) => Some(s.to_string_lossy().into_owned()),
                _ => None,
            }).collect();
            assert_eq!(comps, stack);
            assert_eq!(normalize_lexical_path(&norm), norm.clone());
            // No CurDir/ParentDir components survive.
            for c in norm.components() {
                assert!(!matches!(c, std::path::Component::CurDir | std::path::Component::ParentDir));
            }
        }

        #[test]
        fn untracked_path_guards_with_real_dirs(
            word in text_from(&['a', 'b', '1'], 6),
            up_count in 1..4usize,
        ) {
            prop_assume!(!word.is_empty());
            let dir = uniq_temp_dir("untracked");
            let original = dir.join("media").join("original");
            std::fs::create_dir_all(&original).unwrap();
            let inside = original.join(format!("{}.jpg", word));
            std::fs::write(&inside, b"x").unwrap();
            let to_slashes = |p: &Path| p.to_string_lossy().replace('\\', "/");
            // relative -> 400
            assert_eq!(resolve_untracked_path(&format!("media/original/{}.jpg", word), &original).unwrap_err().0, StatusCode::BAD_REQUEST);
            // inside existing -> ok
            assert!(resolve_untracked_path(inside.to_str().unwrap(), &original).is_ok());
            // sibling outside -> 403
            let outside = dir.join("secret.jpg");
            assert_eq!(resolve_untracked_path(outside.to_str().unwrap(), &original).unwrap_err().0, StatusCode::FORBIDDEN);
            // traversal escaping original -> 403; traversal staying inside (missing) -> 404
            let secret = format!("secret{}.jpg", word);
            let esc = format!(
                "{}/{}{}",
                to_slashes(&original),
                "../".repeat(up_count),
                secret
            );
            assert_eq!(resolve_untracked_path(&esc, &original).unwrap_err().0, StatusCode::FORBIDDEN);
            let stay = format!("{}/{}/../missing{}.jpg", to_slashes(&original), word, word);
            assert_eq!(resolve_untracked_path(&stay, &original).unwrap_err().0, StatusCode::NOT_FOUND);
            let _ = std::fs::remove_dir_all(&dir);
        }

        #[test]
        fn shared_config_defaults_and_precedence(
            host in text_from(&['a', 'b', '.'], 8),
            port in -5..70000i64,
            env_host in text_from(&['e', 'n', 'v'], 8),
            env_port_s in text_from(&['6', '0', '0', '0', 'x', ' '], 7),
            enabled_kind in 0..6usize,
        ) {
            let env_none = |_: &str| -> Option<String> { None };
            let cfg = shared_config_from_merged(&json!({}), &env_none);
            assert!(!cfg.enabled && cfg.host == "shared-tag-db" && cfg.port == 5432
                && cfg.name == "shared_tags" && cfg.user == "postgres" && cfg.password.is_empty());
            let env_port_val: Option<u16> = env_port_s.trim().parse::<u16>().ok().filter(|p| *p > 0);
            let env = |k: &str| -> Option<String> {
                match k {
                    "SHARED_TAG_DB_HOST" => if env_host.is_empty() { None } else { Some(env_host.clone()) },
                    "SHARED_TAG_DB_PORT" => Some(env_port_s.clone()),
                    _ => None,
                }
            };
            let enabled_val = [json!(true), json!(false), json!("yes"), json!("no"), json!(1), json!(0)][enabled_kind].clone();
            let expected_enabled = match &enabled_val {
                Value::Bool(b) => *b,
                Value::String(s) => matches!(s.to_lowercase().as_str(), "true" | "1" | "yes"),
                other => py_truthy(other),
            };
            let merged = json!({"shared_tags": {"enabled": enabled_val, "host": host, "port": port, "name": "", "user": "", "password": ""}});
            let cfg2 = shared_config_from_merged(&merged, &env);
            assert_eq!(cfg2.enabled, expected_enabled);
            if !host.is_empty() {
                assert_eq!(cfg2.host, host.clone());
            } else {
                assert_eq!(cfg2.host, if env_host.is_empty() { "shared-tag-db".to_string() } else { env_host.clone() });
            }
            let expected_port = if (1..=65535).contains(&port) { port as u16 } else { env_port_val.unwrap_or(5432) };
            assert_eq!(cfg2.port, expected_port);
            // empty merged strings fall through to env/defaults
            assert_eq!(cfg2.name, "shared_tags");
            assert_eq!(cfg2.user, "postgres");
        }

        #[test]
        fn mime_export_filename_and_acknowledgements(
            name in text_from(&['a', 'B', '1', '/', '\\', '"', '_', '-', 'é', '.'], 20),
            pkg_count in 0..4usize,
            pkg_word in text_from(&['a', 'b', '1', '<', '>'], 8),
        ) {
            // mime map (admin copy)
            for (ext, mime) in [("jpg", "image/jpeg"), ("JPEG", "image/jpeg"), ("png", "image/png"), ("mp4", "video/mp4"), ("mkv", "video/x-matroska"), ("unknownext", "application/octet-stream")] {
                assert_eq!(mime_from_extension(Path::new(&format!("x.{}", ext))), mime);
            }
            assert_eq!(mime_from_extension(Path::new("noext")), "application/octet-stream");
            // export filename: traversal/quote chars become '_'
            let fname = theme_export_filename(&name);
            assert!(fname.ends_with(".blombooru-theme"));
            assert_eq!(fname.chars().count(), name.chars().count() + ".blombooru-theme".len());
            assert!(!fname.contains('/') && !fname.contains('\\') && !fname.contains('"'));
            for (out_c, in_c) in fname.chars().zip(name.chars()) {
                if !(in_c.is_alphanumeric() || in_c == '_' || in_c == '-') {
                    assert_eq!(out_c, '_');
                }
            }
            // acknowledgements parse/render roundtrip
            let mut md = String::from("# Acknowledgements\n\nPreamble here.\n");
            for i in 0..pkg_count {
                md.push_str(&format!("\n---\n\nName: pkg{}\nVersion: 1.0\nLicense: MIT\nLicense Text:\n===\nText {}.\n", i, pkg_word));
            }
            let (preamble, packages) = parse_acknowledgements_md(&md);
            assert!(preamble.contains("Preamble here."));
            assert_eq!(packages.len(), pkg_count);
            for (i, pkg) in packages.iter().enumerate() {
                assert_eq!(pkg.name, format!("pkg{}", i));
            }
            let html = render_acknowledgements_html(&preamble, &packages);
            assert!(!html.contains("<script"));
            // rendering a package whose fields contain markup escapes it everywhere
            let evil = vec![AckPackage {
                name: format!("<script>{}", pkg_word),
                version: "1<2".to_string(),
                license: "MIT".to_string(),
                author: String::new(),
                license_text: "<b>x</b>".to_string(),
            }];
            let html2 = render_acknowledgements_html("", &evil);
            assert!(!html2.contains("<script>"));
            assert!(html2.contains("&lt;script&gt;"));
            assert!(html2.contains("&lt;b&gt;x&lt;/b&gt;"));
        }
    }
}
