//! P2 write path (subset): media upload, metadata/tag PATCH, DELETE.
//! Auth mirrors upstream `require_admin_mode`: cookie sessions also need the
//! `admin_mode` cookie; API keys need `write` or `admin` permission.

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

/// Returns the acting username for write operations.
pub(crate) async fn require_write_admin(
    state: &Arc<AppState>,
    headers: &HeaderMap,
    query: &HashMap<String, String>,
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
            Some((username, perm)) if perm == "admin" || perm == "write" => {
                let _ = sqlx::query(
                    "UPDATE blombooru_api_keys SET last_used_at = now() WHERE key_hash = $1",
                )
                .bind(&hash)
                .execute(&pool)
                .await;
                Ok(username)
            }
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
    let Some(sub) = auth::decode_token(&token, &secret, auth::now_unix()) else {
        return Err(unauthenticated());
    };
    let exists: Option<(i32,)> =
        sqlx::query_as("SELECT id FROM blombooru_users WHERE username = $1")
            .bind(&sub)
            .fetch_optional(&pool)
            .await
            .ok()
            .flatten();
    if exists.is_none() {
        return Err(unauthenticated());
    }
    if from_cookie && cookie_value(headers, "admin_mode").as_deref() != Some("true") {
        return Err(err(
            StatusCode::FORBIDDEN,
            "You need to be logged in as the admin to perform this action",
        ));
    }
    Ok(sub)
}

fn unauthenticated() -> Response {
    let mut r = err(StatusCode::UNAUTHORIZED, "Not authenticated");
    r.headers_mut()
        .insert(header::WWW_AUTHENTICATE, "Bearer".parse().unwrap());
    r
}

const CATEGORIES: &[&str] = &["general", "artist", "character", "copyright", "meta"];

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
        "mp4" | "m4v" => pair("video", "video/mp4"),
        "webm" => pair("video", "video/webm"),
        "mov" => pair("video", "video/quicktime"),
        "mkv" => pair("video", "video/x-matroska"),
        _ => pair("image", "application/octet-stream"),
    }
}

pub(crate) fn probe_image(
    path: &std::path::Path,
    thumb_path: &std::path::Path,
) -> (Option<i32>, Option<i32>, bool) {
    let Ok(img) = image::open(path) else {
        return (None, None, false);
    };
    let (w, h) = (Some(img.width() as i32), Some(img.height() as i32));
    let thumb = img.thumbnail(320, 320);
    let mut cursor = std::io::Cursor::new(Vec::new());
    let ok = thumb
        .write_to(&mut cursor, image::ImageFormat::WebP)
        .is_ok()
        && std::fs::write(thumb_path, cursor.into_inner()).is_ok();
    (w, h, ok)
}

pub(crate) async fn probe_video(
    path: &std::path::Path,
    thumb_path: &std::path::Path,
) -> (Option<i32>, Option<i32>, Option<f64>, bool) {
    let Ok(out) = tokio::process::Command::new("ffprobe")
        .args([
            "-v",
            "quiet",
            "-print_format",
            "json",
            "-show_streams",
            "-show_format",
        ])
        .arg(path)
        .output()
        .await
    else {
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
    let thumb_ok = tokio::process::Command::new("ffmpeg")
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
        .status()
        .await
        .map(|s| s.success() && thumb_path.exists())
        .unwrap_or(false);
    (w, h, duration, thumb_ok)
}

pub(crate) async fn build_detail_json(pool: &PgPool, id: i32) -> Option<Value> {
    let media = fetch_media_by_id(pool, id).await?;
    let tags_map = fetch_media_tags(pool, &[id]).await;
    let mut result = media_to_json(&media, tags_map.get(&id));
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
    let hash = media_helpers::hash_file_md5(file_path).map_err(|e| {
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("hash failed: {}", e),
        )
    })?;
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
    let parsed_tags = parse_tag_input(&[tags_str.to_string()]);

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

    let mut file_bytes: Option<Vec<u8>> = None;
    let mut file_name: Option<String> = None;
    let mut rating = "safe".to_string();
    let mut tags = String::new();
    let mut source: Option<String> = None;
    let mut description: Option<String> = None;
    let mut album_ids: Vec<i32> = Vec::new();
    let mut scanned_path: Option<String> = None;

    while let Ok(Some(field)) = multipart.next_field().await {
        match field.name() {
            Some("file") | Some("upload") => {
                file_name = field.file_name().map(str::to_string);
                match field.bytes().await {
                    Ok(b) => file_bytes = Some(b.to_vec()),
                    Err(e) => return err(StatusCode::BAD_REQUEST, &e.to_string()),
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
        let Some(bytes) = file_bytes else {
            return err(
                StatusCode::BAD_REQUEST,
                "Either file or scanned_path is required",
            );
        };
        let fname = file_name.unwrap_or_else(|| "file".into());
        let unique = media_helpers::get_unique_filename(&original_dir, &fname);
        let dest = original_dir.join(&unique);
        if let Err(e) = tokio::fs::write(&dest, &bytes).await {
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
    if let Err(r) = require_write_admin(&state, &headers, &params).await {
        return r;
    }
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
            let path = base_dir.join(rel.replace('\\', "/"));
            let _ = tokio::fs::remove_file(path).await;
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
}
