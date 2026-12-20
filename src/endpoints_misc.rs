//! P1/P2/P3 long-tail endpoints: media children reorder, legacy admin
//! untracked-file serving, legacy booru/URL import wrappers, and the
//! remaining Danbooru v2 compatibility surface (wired in `main.rs`).

use crate::api::pool as db_pool;
use crate::auth;
use crate::models::{TagRow, TAG_COLS};
use crate::AppState;
use axum::extract::{Path, Query, State};
use axum::http::{header, HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use base64::{engine::general_purpose::STANDARD, Engine as _};
use chrono::{DateTime, Utc};
use serde_json::{json, Value};
use sqlx::PgPool;
use std::collections::{HashMap, HashSet};
use std::path::{Path as StdPath, PathBuf};
use std::sync::Arc;

fn err(status: StatusCode, detail: &str) -> Response {
    (status, Json(json!({"detail": detail}))).into_response()
}

async fn pool(state: &Arc<AppState>) -> Result<PgPool, Response> {
    db_pool(state).await
}

async fn admin(
    state: &Arc<AppState>,
    headers: &HeaderMap,
    params: &HashMap<String, String>,
) -> Result<String, Response> {
    crate::write::require_write_admin(state, headers, params).await
}

async fn admin_strict(
    state: &Arc<AppState>,
    headers: &HeaderMap,
    params: &HashMap<String, String>,
) -> Result<String, Response> {
    crate::write::require_strict_admin(state, headers, params).await
}

fn fmt_ts(dt: &DateTime<Utc>) -> String {
    dt.format("%Y-%m-%dT%H:%M:%S%.3f+00:00").to_string()
}

fn opt_ts(dt: &Option<DateTime<Utc>>) -> Option<String> {
    dt.as_ref().map(fmt_ts)
}

fn parse_page(params: &HashMap<String, String>) -> i64 {
    params
        .get("page")
        .and_then(|v| v.parse().ok())
        .filter(|p| *p > 0)
        .unwrap_or(1)
}

fn parse_limit(params: &HashMap<String, String>, default: i64, max: i64) -> i64 {
    params
        .get("limit")
        .and_then(|v| v.parse().ok())
        .filter(|n| *n > 0)
        .unwrap_or(default)
        .min(max)
}

fn escape_like(s: &str) -> String {
    s.replace('\\', "\\\\")
        .replace('%', "\\%")
        .replace('_', "\\_")
}

/// Strip a trailing `.json` suffix (Danbooru clients request both forms;
/// axum captures `42.json` as one segment under `/posts/{id}` etc.).
fn parse_path_id(raw: &str) -> Option<i32> {
    raw.trim_end_matches(".json").parse::<i32>().ok()
}

fn cache_key_for(
    state: &Arc<AppState>,
    path: &str,
    params: &HashMap<String, String>,
) -> Option<String> {
    state
        .cache
        .as_ref()
        .map(|_| crate::cache::cache_key("danbooru", &crate::cache::url_with_params(path, params)))
}

async fn cache_get(state: &Arc<AppState>, key: &Option<String>) -> Option<Value> {
    match (&state.cache, key) {
        (Some(c), Some(k)) => c.get(k).await,
        _ => None,
    }
}

async fn cache_set(state: &Arc<AppState>, key: &Option<String>, v: &Value) {
    if let (Some(c), Some(k)) = (&state.cache, key) {
        c.set(k, v).await;
    }
}

// ---------------------------------------------------------------------------
// P1: PUT/DELETE /api/media/{id}/children/reorder (upstream crud.py:368/407)
// ---------------------------------------------------------------------------

/// Pure core of the upstream algorithm: dedupe `ordered` preserving order,
/// assign 0.. to ids that are existing children, then continue numbering
/// the remaining existing children in their current order.
fn reorder_positions(ordered: &[i32], existing: &[i32]) -> Vec<(i32, i32)> {
    let existing_set: HashSet<i32> = existing.iter().copied().collect();
    let mut out: Vec<(i32, i32)> = Vec::new();
    let mut seen: HashSet<i32> = HashSet::new();
    let mut pos: i32 = 0;
    for id in ordered {
        if seen.insert(*id) && existing_set.contains(id) {
            out.push((*id, pos));
            pos += 1;
        }
    }
    for id in existing {
        if seen.insert(*id) {
            out.push((*id, pos));
            pos += 1;
        }
    }
    out
}

pub async fn media_children_reorder_put(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(id): Path<i32>,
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
    let Some(arr) = payload.get("media_ids").and_then(Value::as_array) else {
        return err(StatusCode::UNPROCESSABLE_ENTITY, "media_ids is required");
    };
    let ordered: Vec<i32> = arr
        .iter()
        .filter_map(Value::as_i64)
        .map(|v| v as i32)
        .collect();
    if arr.iter().any(|v| v.as_i64().is_none()) {
        return err(
            StatusCode::UNPROCESSABLE_ENTITY,
            "media_ids must be a list of integers",
        );
    }
    let Some(_) = crate::api::fetch_media_by_id(&pool, id).await else {
        return err(StatusCode::NOT_FOUND, "Media not found");
    };
    let existing: Vec<i32> = sqlx::query_scalar(
        "SELECT id FROM blombooru_media WHERE parent_id = $1 \
         ORDER BY parent_sort_position ASC NULLS LAST, id ASC",
    )
    .bind(id)
    .fetch_all(&pool)
    .await
    .unwrap_or_default();
    for (child_id, pos) in reorder_positions(&ordered, &existing) {
        let _ = sqlx::query(
            "UPDATE blombooru_media SET parent_sort_position = $1 WHERE id = $2 AND parent_id = $3",
        )
        .bind(pos)
        .bind(child_id)
        .bind(id)
        .execute(&pool)
        .await;
    }
    crate::write::invalidate_all(&state).await;
    Json(json!({"message": "Child media order updated"})).into_response()
}

pub async fn media_children_reorder_delete(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(id): Path<i32>,
    Query(params): Query<HashMap<String, String>>,
) -> Response {
    if let Err(r) = admin(&state, &headers, &params).await {
        return r;
    }
    let pool = match pool(&state).await {
        Ok(p) => p,
        Err(r) => return r,
    };
    if crate::api::fetch_media_by_id(&pool, id).await.is_none() {
        return err(StatusCode::NOT_FOUND, "Media not found");
    }
    let _ =
        sqlx::query("UPDATE blombooru_media SET parent_sort_position = NULL WHERE parent_id = $1")
            .bind(id)
            .execute(&pool)
            .await;
    crate::write::invalidate_all(&state).await;
    Json(json!({"message": "Manual child media order cleared"})).into_response()
}

// ---------------------------------------------------------------------------
// Legacy admin: GET /api/admin/get-untracked-file[-info] (admin/media.py)
// ---------------------------------------------------------------------------

fn untracked_mime(filename: &str) -> &'static str {
    let ext = filename
        .rsplit_once('.')
        .map(|(_, e)| e.to_lowercase())
        .unwrap_or_default();
    match ext.as_str() {
        "jpg" | "jpeg" => "image/jpeg",
        "png" => "image/png",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "avif" => "image/avif",
        "jxl" => "image/jxl",
        "bmp" => "image/bmp",
        "tif" | "tiff" => "image/tiff",
        "heic" => "image/heic",
        "heif" => "image/heif",
        "svg" => "application/octet-stream",
        "ico" => "image/x-icon",
        "mp4" | "m4v" => "video/mp4",
        "webm" => "video/webm",
        "mov" => "video/quicktime",
        "mkv" => "video/x-matroska",
        "avi" => "video/x-msvideo",
        "mp3" => "audio/mpeg",
        "wav" => "audio/x-wav",
        "txt" => "text/plain",
        "json" => "application/json",
        "pdf" => "application/pdf",
        "zip" => "application/zip",
        _ => "application/octet-stream",
    }
}

/// Lexical absolute-path normalization (`/`-separated, drive-letter aware).
fn normalize_absolute(raw: &str) -> String {
    let s = raw.replace('\\', "/");
    let mut prefix = String::new();
    let mut rest = s.as_str();
    if rest.len() >= 2 && rest.as_bytes()[1] == b':' {
        prefix.push_str(&rest[..2]);
        prefix.push('/');
        rest = &rest[2..];
    } else if rest.starts_with('/') {
        prefix.push('/');
    }
    let mut parts: Vec<&str> = Vec::new();
    for seg in rest.split('/') {
        match seg {
            "" | "." => {}
            ".." => {
                parts.pop();
            }
            other => parts.push(other),
        }
    }
    format!("{}{}", prefix, parts.join("/"))
}

fn str_path_starts_with(path: &str, prefix: &str) -> bool {
    if prefix.is_empty() {
        return false;
    }
    let p = prefix.trim_end_matches('/');
    path == p || path.starts_with(&format!("{}/", p))
}

async fn resolve_untracked_path(original_dir: &StdPath, raw: &str) -> Result<PathBuf, Response> {
    let p = StdPath::new(raw);
    if !p.is_absolute() {
        return Err(err(StatusCode::BAD_REQUEST, "Invalid file path"));
    }
    let orig_canon = tokio::fs::canonicalize(original_dir)
        .await
        .unwrap_or_else(|_| original_dir.to_path_buf());
    match tokio::fs::canonicalize(p).await {
        Ok(canon) => {
            if canon.starts_with(&orig_canon) {
                Ok(canon)
            } else {
                Err(err(StatusCode::FORBIDDEN, "Access denied"))
            }
        }
        Err(_) => {
            // Non-existent: lexical check (upstream resolves non-strict).
            let lex = normalize_absolute(raw);
            let orig_lex = normalize_absolute(&orig_canon.to_string_lossy());
            let orig_raw = normalize_absolute(&original_dir.to_string_lossy());
            if str_path_starts_with(&lex, &orig_lex) || str_path_starts_with(&lex, &orig_raw) {
                Err(err(StatusCode::NOT_FOUND, "File not found"))
            } else {
                Err(err(StatusCode::FORBIDDEN, "Access denied"))
            }
        }
    }
}

async fn untracked_target(
    state: &Arc<AppState>,
    params: &HashMap<String, String>,
) -> Result<PathBuf, Response> {
    let Some(raw) = params.get("path") else {
        return Err(err(StatusCode::UNPROCESSABLE_ENTITY, "path is required"));
    };
    let original_dir = state.settings.read().await.original_dir();
    let canon = resolve_untracked_path(&original_dir, raw).await?;
    if !canon.is_file() {
        return Err(err(StatusCode::NOT_FOUND, "File not found"));
    }
    Ok(canon)
}

pub async fn admin_untracked_file_info(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Query(params): Query<HashMap<String, String>>,
) -> Response {
    if let Err(r) = admin_strict(&state, &headers, &params).await {
        return r;
    }
    let canon = match untracked_target(&state, &params).await {
        Ok(p) => p,
        Err(r) => return r,
    };
    let size = tokio::fs::metadata(&canon)
        .await
        .map(|m| m.len())
        .unwrap_or(0);
    let name = canon
        .file_name()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_default();
    Json(json!({
        "name": name,
        "size": size,
        "mime_type": untracked_mime(&name),
    }))
    .into_response()
}

pub async fn admin_untracked_file(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Query(params): Query<HashMap<String, String>>,
) -> Response {
    if let Err(r) = admin_strict(&state, &headers, &params).await {
        return r;
    }
    let canon = match untracked_target(&state, &params).await {
        Ok(p) => p,
        Err(r) => return r,
    };
    let name = canon
        .file_name()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_default();
    let mut resp = crate::backup::serve_path_stream(&canon, untracked_mime(&name));
    let disp = format!(
        "attachment; filename=\"{}\"",
        name.replace(['"', '\\', '\r', '\n'], "")
    );
    if let Ok(v) = disp.parse() {
        resp.headers_mut().insert(header::CONTENT_DISPOSITION, v);
    }
    resp
}

// ---------------------------------------------------------------------------
// Legacy booru / URL import wrappers
// ---------------------------------------------------------------------------

const K_UNSUPPORTED_URL: &str = "admin.media_management.booru_import.error_unsupported_url";

fn booru_fetch_err(e: &crate::url_import::BooruError) -> Response {
    use crate::url_import::BooruError;
    match e {
        BooruError::Auth => err(
            StatusCode::FORBIDDEN,
            "admin.media_management.booru_import.error_access_denied_403",
        ),
        BooruError::NotFound => err(
            StatusCode::NOT_FOUND,
            "admin.media_management.booru_import.error_post_not_found",
        ),
        BooruError::RateLimited => err(
            StatusCode::TOO_MANY_REQUESTS,
            "admin.media_management.booru_import.error_booru_api:::Rate limited",
        ),
        BooruError::Api(_) => err(
            StatusCode::BAD_GATEWAY,
            "admin.media_management.booru_import.error_booru_api:::API error",
        ),
        BooruError::Other(_) => err(
            StatusCode::INTERNAL_SERVER_ERROR,
            "admin.media_management.booru_import.error_fetch_failed:::Fetch failed",
        ),
    }
}

fn payload_str<'a>(p: &'a Value, key: &str) -> Option<&'a str> {
    p.get(key).and_then(Value::as_str)
}

/// `Some(vec)` when the key is a present array (even empty), else `None`.
fn payload_str_list(p: &Value, key: &str) -> Option<Vec<String>> {
    p.get(key).and_then(Value::as_array).map(|a| {
        a.iter()
            .filter_map(Value::as_str)
            .map(str::to_string)
            .collect()
    })
}

fn payload_int_list(p: &Value, key: &str) -> Vec<i32> {
    p.get(key)
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(Value::as_i64)
                .map(|v| v as i32)
                .collect()
        })
        .unwrap_or_default()
}

fn payload_bool(p: &Value, key: &str) -> bool {
    p.get(key).and_then(Value::as_bool).unwrap_or(false)
}

fn valid_category(cat: &str) -> bool {
    ["general", "artist", "character", "copyright", "meta"].contains(&cat)
}

/// Local enrich (DB id/category/rating + alias resolution); implication
/// expansion is the only piece deferred to a `pub(crate)` helper (see report).
async fn enrich_post_tags(pool: &PgPool, tags: &[(String, String)]) -> Vec<Value> {
    if tags.is_empty() {
        return Vec::new();
    }
    let mut names: Vec<String> = Vec::new();
    for (n, _) in tags {
        let n = n.trim().to_lowercase();
        if !n.is_empty() && !names.contains(&n) {
            names.push(n);
        }
    }
    let rows: Vec<(i32, String, String, Option<String>)> = sqlx::query_as(
        "SELECT id, name, category::text, rating::text FROM blombooru_tags WHERE lower(name) = ANY($1)",
    )
    .bind(&names)
    .fetch_all(pool)
    .await
    .unwrap_or_default();
    let mut by_id: HashMap<i32, (String, String, Option<String>)> = HashMap::new();
    let mut by_name: HashMap<String, i32> = HashMap::new();
    for (id, name, cat, rating) in &rows {
        by_id.insert(*id, (name.clone(), cat.clone(), rating.clone()));
        by_name.insert(name.to_lowercase(), *id);
    }
    let alias_rows: Vec<(String, i32)> = sqlx::query_as(
        "SELECT alias_name, target_tag_id FROM blombooru_tag_aliases WHERE lower(alias_name) = ANY($1)",
    )
    .bind(&names)
    .fetch_all(pool)
    .await
    .unwrap_or_default();
    let mut alias_map: HashMap<String, i32> = HashMap::new();
    let mut extra_ids: Vec<i32> = Vec::new();
    for (alias, tid) in alias_rows {
        alias_map.insert(alias.to_lowercase(), tid);
        if !by_id.contains_key(&tid) && !extra_ids.contains(&tid) {
            extra_ids.push(tid);
        }
    }
    if !extra_ids.is_empty() {
        let extra: Vec<(i32, String, String, Option<String>)> = sqlx::query_as(
            "SELECT id, name, category::text, rating::text FROM blombooru_tags WHERE id = ANY($1)",
        )
        .bind(&extra_ids)
        .fetch_all(pool)
        .await
        .unwrap_or_default();
        for (id, name, cat, rating) in extra {
            by_name.insert(name.to_lowercase(), id);
            by_id.insert(id, (name, cat, rating));
        }
    }
    let rating_name = |r: &Option<String>| match r.as_deref() {
        Some("safe") => "safe",
        Some("questionable") => "questionable",
        Some("explicit") => "explicit",
        _ => "none",
    };
    let mut out: Vec<Value> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    for (name, cat) in tags {
        let n = name.trim().to_lowercase();
        if n.is_empty() {
            continue;
        }
        let resolved = by_name
            .get(&n)
            .copied()
            .or_else(|| alias_map.get(&n).copied());
        match resolved.and_then(|tid| by_id.get(&tid).map(|r| (tid, r))) {
            Some((tid, (canon, dbcat, dbrating))) => {
                if !seen.insert(canon.clone()) {
                    continue;
                }
                out.push(json!({
                    "id": tid, "name": canon, "category": dbcat,
                    "is_new": false, "rating": rating_name(dbrating),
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
    out
}

fn booru_post_json(post: &crate::url_import::BooruPost, tags: Vec<Value>) -> Value {
    json!({
        "id": post.id,
        "tags": tags,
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
    })
}

async fn fetch_booru_for_url(
    pool: &PgPool,
    proxy_url: Option<&str>,
    url_str: &str,
) -> Result<crate::url_import::BooruPost, Response> {
    let parsed = reqwest::Url::parse(url_str)
        .map_err(|_| err(StatusCode::BAD_REQUEST, K_UNSUPPORTED_URL))?;
    let Some(kind) = crate::url_import::detect_booru(&parsed) else {
        return Err(err(StatusCode::BAD_REQUEST, K_UNSUPPORTED_URL));
    };
    crate::url_import::fetch_booru_post(pool, proxy_url, &parsed, kind)
        .await
        .map_err(|e| booru_fetch_err(&e))
}

/// POST /api/booru-import/fetch (upstream booru_import.py:63)
pub async fn booru_import_fetch(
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
    let Some(url_str) = payload_str(&payload, "url") else {
        return err(StatusCode::UNPROCESSABLE_ENTITY, "url is required");
    };
    let proxy_url = state.settings.read().await.booru_proxy_url();
    match fetch_booru_for_url(&pool, proxy_url.as_deref(), url_str.trim()).await {
        Ok(post) => {
            let tags = enrich_post_tags(&pool, &post.tags).await;
            Json(booru_post_json(&post, tags)).into_response()
        }
        Err(r) => r,
    }
}

fn hints_from_payload(p: &Value) -> HashMap<String, String> {
    let mut out = HashMap::new();
    if let Some(obj) = p.get("category_hints").and_then(Value::as_object) {
        for (k, v) in obj {
            if let Some(cat) = v.as_str() {
                out.insert(k.to_lowercase(), cat.to_lowercase());
            }
        }
    }
    out
}

fn hints_from_post(post: &crate::url_import::BooruPost) -> HashMap<String, String> {
    post.tags
        .iter()
        .map(|(n, c)| (n.to_lowercase(), c.to_lowercase()))
        .collect()
}

/// Build the space-separated tag string for `process_and_insert`, encoding
/// category hints as `category:name` (its parser honours the prefix only
/// when creating the tag, matching upstream `auto_create_tags` semantics).
fn build_tag_tokens(names: &[String], hints: &HashMap<String, String>) -> String {
    let mut tokens: Vec<String> = Vec::new();
    for name in names {
        let n = name.trim();
        if n.is_empty() {
            continue;
        }
        match hints.get(&n.to_lowercase()) {
            Some(cat) if valid_category(cat) && !n.contains(':') => {
                tokens.push(format!("{}:{}", cat, n))
            }
            _ => tokens.push(n.to_string()),
        }
    }
    tokens.join(" ")
}

fn final_rating(req_rating: Option<&str>, post_rating: &str) -> String {
    crate::search::normalize_rating(req_rating.unwrap_or(""))
        .or_else(|| crate::search::normalize_rating(post_rating))
        .unwrap_or("safe")
        .to_string()
}

fn ext_suffix(name_or_url: &str) -> String {
    let base = name_or_url.rsplit('/').next().unwrap_or(name_or_url);
    match base.rsplit_once('.') {
        Some((_, ext))
            if !ext.is_empty()
                && ext.len() <= 8
                && ext.chars().all(|c| c.is_ascii_alphanumeric()) =>
        {
            format!(".{}", ext.to_lowercase())
        }
        _ => ".bin".to_string(),
    }
}

async fn move_file(src: &StdPath, dst: &StdPath) -> std::io::Result<()> {
    match tokio::fs::rename(src, dst).await {
        Ok(()) => Ok(()),
        Err(e) => {
            tokio::fs::copy(src, dst).await?;
            let _ = tokio::fs::remove_file(src).await;
            let _ = e;
            Ok(())
        }
    }
}

struct ImportSpec {
    download_url: String,
    filename: String,
    rating: String,
    source: Option<String>,
    description: Option<String>,
    tags_str: String,
    album_ids: Vec<i32>,
    uploaded_at: Option<String>,
    /// `Some` ⇒ map 409 duplicates to the booru-import duplicate detail.
    booru_duplicate: bool,
    generic_detail: &'static str,
}

async fn import_downloaded(state: &Arc<AppState>, pool: &PgPool, spec: ImportSpec) -> Response {
    let (base_dir, proxy_url) = {
        let s = state.settings.read().await;
        (s.base_dir.clone(), s.booru_proxy_url())
    };
    let ua = crate::url_import::user_agent_for_url(pool, &spec.download_url).await;
    let suffix = if spec.filename.contains('.') {
        ext_suffix(&spec.filename)
    } else {
        ext_suffix(&spec.download_url)
    };
    let tmp = match crate::url_import::download_url_to_temp(
        proxy_url.as_deref(),
        &spec.download_url,
        &ua,
        &suffix,
    )
    .await
    {
        Ok(p) => p,
        Err(e) => return err(e.status, &e.detail),
    };
    let original_dir = base_dir.join("media").join("original");
    let _ = tokio::fs::create_dir_all(&original_dir).await;
    let unique = crate::media::get_unique_filename(&original_dir, &spec.filename);
    let dst = original_dir.join(&unique);
    if let Err(e) = move_file(&tmp, &dst).await {
        let _ = tokio::fs::remove_file(&tmp).await;
        return err(
            StatusCode::INTERNAL_SERVER_ERROR,
            &format!("{}:::{}", spec.generic_detail, e),
        );
    }
    match crate::write::process_and_insert(
        pool,
        &base_dir,
        &dst,
        &unique,
        &spec.rating,
        &spec.tags_str,
        spec.source.as_deref(),
        spec.description.as_deref(),
        &spec.album_ids,
    )
    .await
    {
        Ok(id) => {
            if let Some(up) = &spec.uploaded_at {
                if let Some(dt) = crate::uploads::parse_ts(up) {
                    let _ =
                        sqlx::query("UPDATE blombooru_media SET custom_date = $1 WHERE id = $2")
                            .bind(dt)
                            .bind(id)
                            .execute(pool)
                            .await;
                }
            }
            crate::write::invalidate_all(state).await;
            match crate::write::build_detail_json(pool, id).await {
                Some(mut v) => {
                    v["near_duplicates"] = json!([]);
                    Json(v).into_response()
                }
                None => err(StatusCode::INTERNAL_SERVER_ERROR, spec.generic_detail),
            }
        }
        Err((status, detail)) => {
            let _ = tokio::fs::remove_file(&dst).await;
            let stem = StdPath::new(&unique)
                .file_stem()
                .map(|s| s.to_string_lossy().into_owned())
                .unwrap_or_default();
            let _ = tokio::fs::remove_file(
                base_dir
                    .join("media/thumbnails")
                    .join(format!("{}.webp", stem)),
            )
            .await;
            if status == StatusCode::CONFLICT && spec.booru_duplicate {
                let existing = detail
                    .strip_prefix("Media already exists (duplicate of ")
                    .and_then(|s| s.strip_suffix(')'))
                    .unwrap_or(&detail);
                return err(
                    StatusCode::CONFLICT,
                    &format!(
                        "admin.media_management.booru_import.error_duplicate:::{}",
                        existing
                    ),
                );
            }
            err(status, &detail)
        }
    }
}

/// POST /api/booru-import/download (upstream booru_import.py:128)
pub async fn booru_import_download(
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
    let Some(url_str) = payload_str(&payload, "url") else {
        return err(StatusCode::UNPROCESSABLE_ENTITY, "url is required");
    };
    let proxy_url = state.settings.read().await.booru_proxy_url();
    let post = match fetch_booru_for_url(&pool, proxy_url.as_deref(), url_str.trim()).await {
        Ok(p) => p,
        Err(r) => return r,
    };
    let Some(file_url) = post.file_url.clone().filter(|s| !s.trim().is_empty()) else {
        return err(
            StatusCode::BAD_REQUEST,
            "admin.media_management.booru_import.error_no_file",
        );
    };
    let rating = final_rating(payload_str(&payload, "rating"), &post.rating);
    let fallback_source = if !post.source.is_empty() {
        post.source.clone()
    } else {
        post.booru_url.clone()
    };
    let source = match payload.get("source") {
        Some(Value::String(s)) => Some(s.clone()),
        Some(Value::Null) | None => Some(fallback_source),
        Some(_) => None,
    };
    let description = match payload.get("description") {
        Some(Value::String(s)) => Some(s.clone()),
        Some(Value::Null) | None => post.description.clone(),
        Some(_) => None,
    };
    let names: Vec<String> = match payload_str_list(&payload, "tags") {
        Some(list) => list,
        None => post.tags.iter().map(|(n, _)| n.clone()).collect(),
    };
    // Upstream booru download only honours hints under auto_create_tags.
    let hints = if payload_bool(&payload, "auto_create_tags") {
        let mut h = hints_from_post(&post);
        h.extend(hints_from_payload(&payload));
        h
    } else {
        HashMap::new()
    };
    import_downloaded(
        &state,
        &pool,
        ImportSpec {
            download_url: file_url,
            filename: post.filename.clone(),
            rating,
            source,
            description,
            tags_str: build_tag_tokens(&names, &hints),
            album_ids: payload_int_list(&payload, "album_ids"),
            uploaded_at: post.uploaded_at.clone(),
            booru_duplicate: true,
            generic_detail: "admin.media_management.booru_import.import_error:::Import failed",
        },
    )
    .await
}

/// POST /api/media/url-import/import (upstream url_import.py:253)
pub async fn url_import_import(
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
    let Some(url_str) = payload_str(&payload, "url") else {
        return err(StatusCode::UNPROCESSABLE_ENTITY, "url is required");
    };
    let url_str = url_str.trim();
    let proxy_url = state.settings.read().await.booru_proxy_url();
    // Best-effort booru metadata (rate-limit still surfaces, upstream-style).
    let mut post: Option<crate::url_import::BooruPost> = None;
    if let Ok(parsed) = reqwest::Url::parse(url_str) {
        if let Some(kind) = crate::url_import::detect_booru(&parsed) {
            match crate::url_import::fetch_booru_post(&pool, proxy_url.as_deref(), &parsed, kind)
                .await
            {
                Ok(p) => post = Some(p),
                Err(crate::url_import::BooruError::RateLimited) => {
                    return err(
                        StatusCode::TOO_MANY_REQUESTS,
                        "admin.media_management.booru_import.error_booru_api:::Rate limited",
                    );
                }
                Err(_) => {}
            }
        }
    }
    let download_url = post
        .as_ref()
        .and_then(|p| p.file_url.clone())
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| url_str.to_string());
    let filename = match &post {
        Some(p) if !p.filename.is_empty() => p.filename.clone(),
        _ => {
            let base = download_url
                .split(['?', '#'])
                .next()
                .unwrap_or(&download_url)
                .rsplit('/')
                .next()
                .unwrap_or("");
            let decoded = crate::url_import::percent_decode(base);
            if decoded.is_empty() {
                "imported_media".to_string()
            } else {
                decoded
            }
        }
    };
    let rating = final_rating(
        payload_str(&payload, "rating"),
        post.as_ref().map(|p| p.rating.as_str()).unwrap_or(""),
    );
    let source = match payload.get("source") {
        Some(Value::String(s)) => Some(s.clone()),
        Some(Value::Null) | None => match &post {
            Some(p) => {
                if !p.source.is_empty() {
                    Some(p.source.clone())
                } else {
                    Some(p.booru_url.clone())
                }
            }
            None => Some(url_str.to_string()),
        },
        Some(_) => None,
    };
    let names: Vec<String> = match payload_str_list(&payload, "tags") {
        Some(list) => list,
        None => post
            .as_ref()
            .map(|p| p.tags.iter().map(|(n, _)| n.clone()).collect())
            .unwrap_or_default(),
    };
    let hints = if payload_bool(&payload, "auto_create_tags") {
        let mut h = post.as_ref().map(hints_from_post).unwrap_or_default();
        h.extend(hints_from_payload(&payload));
        h
    } else {
        hints_from_payload(&payload)
    };
    import_downloaded(
        &state,
        &pool,
        ImportSpec {
            download_url,
            filename,
            rating,
            source,
            description: post.as_ref().and_then(|p| p.description.clone()),
            tags_str: build_tag_tokens(&names, &hints),
            album_ids: payload_int_list(&payload, "album_ids"),
            uploaded_at: post.as_ref().and_then(|p| p.uploaded_at.clone()),
            booru_duplicate: false,
            generic_detail: "admin.media_management.url_import.error_import_failed:::Import failed",
        },
    )
    .await
}

/// GET /api/booru-import/proxy-image?url=… — thin wrapper over the existing
/// SSRF-validating proxy; only the success cache header differs upstream.
pub async fn booru_import_proxy_image(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Query(params): Query<HashMap<String, String>>,
) -> Response {
    let mut resp = crate::url_import::url_import_proxy(State(state), headers, Query(params)).await;
    if resp.status().is_success() {
        resp.headers_mut().insert(
            header::CACHE_CONTROL,
            "public, max-age=3600".parse().unwrap(),
        );
    }
    resp
}

// ---------------------------------------------------------------------------
// Danbooru v2 compatibility
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
struct DanbooruUser {
    id: i32,
    username: String,
    created_at: Option<DateTime<Utc>>,
}

async fn user_from_api_key(pool: &PgPool, key: &str) -> Option<DanbooruUser> {
    let hash = auth::hash_api_key(key);
    let row: Option<(i32, String, Option<DateTime<Utc>>)> = sqlx::query_as(
        "SELECT u.id, u.username, u.created_at FROM blombooru_api_keys k \
         JOIN blombooru_users u ON u.id = k.user_id \
         WHERE k.key_hash = $1 AND k.is_active = TRUE",
    )
    .bind(&hash)
    .fetch_optional(pool)
    .await
    .ok()
    .flatten();
    let row = row?;
    let _ = sqlx::query("UPDATE blombooru_api_keys SET last_used_at = now() WHERE key_hash = $1")
        .bind(&hash)
        .execute(pool)
        .await;
    Some(DanbooruUser {
        id: row.0,
        username: row.1,
        created_at: row.2,
    })
}

async fn user_by_username(pool: &PgPool, username: &str) -> Option<DanbooruUser> {
    let row: Option<(i32, String, Option<DateTime<Utc>>)> =
        sqlx::query_as("SELECT id, username, created_at FROM blombooru_users WHERE username = $1")
            .bind(username)
            .fetch_optional(pool)
            .await
            .ok()
            .flatten();
    row.map(|(id, username, created_at)| DanbooruUser {
        id,
        username,
        created_at,
    })
}

fn cookie_value(headers: &HeaderMap, name: &str) -> Option<String> {
    headers
        .get(header::COOKIE)
        .and_then(|v| v.to_str().ok())
        .and_then(|c| {
            c.split(';').find_map(|part| {
                part.trim()
                    .strip_prefix(&format!("{}=", name))
                    .map(str::to_string)
            })
        })
}

/// Mirror upstream `get_optional_current_user`: Bearer/raw `blom_` key,
/// Basic `login:api_key`, `?api_key` (+`login`), then the session cookie.
async fn resolve_danbooru_user(
    state: &Arc<AppState>,
    pool: &PgPool,
    headers: &HeaderMap,
    params: &HashMap<String, String>,
) -> Option<DanbooruUser> {
    let authz = headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .unwrap_or_default()
        .to_string();
    if let Some(t) = authz.strip_prefix("Bearer ") {
        if t.starts_with("blom_") {
            if let Some(u) = user_from_api_key(pool, t).await {
                return Some(u);
            }
        }
    } else if authz.starts_with("blom_") {
        if let Some(u) = user_from_api_key(pool, &authz).await {
            return Some(u);
        }
    }
    if let Some(b64) = authz.strip_prefix("Basic ") {
        if let Ok(bytes) = STANDARD.decode(b64.trim()) {
            if let Ok(text) = String::from_utf8(bytes) {
                if let Some((username, password)) = text.split_once(':') {
                    if !password.is_empty() {
                        if let Some(u) = user_from_api_key(pool, password).await {
                            if username.is_empty() || username == u.username {
                                return Some(u);
                            }
                        }
                    }
                }
            }
        }
    }
    if let Some(key) = params.get("api_key").filter(|s| !s.is_empty()) {
        if let Some(u) = user_from_api_key(pool, key).await {
            let login_ok = params
                .get("login")
                .map(|l| l.is_empty() || l == &u.username)
                .unwrap_or(true);
            if login_ok {
                return Some(u);
            }
        }
    }
    let secret = state.settings.read().await.secret_key();
    let mut token = cookie_value(headers, "admin_token");
    if token.is_none() {
        if let Some(t) = authz.strip_prefix("Bearer ") {
            if !t.starts_with("blom_") {
                token = Some(t.to_string());
            }
        }
    }
    if let Some(t) = token {
        if let Some((sub, ver)) = auth::decode_token_with_version(&t, &secret, auth::now_unix()) {
            let db_ver: Option<(i32,)> = sqlx::query_as(
                "SELECT COALESCE(token_version, 0) FROM blombooru_users WHERE username = $1",
            )
            .bind(&sub)
            .fetch_optional(pool)
            .await
            .ok()
            .flatten();
            if matches!(db_ver, Some((current,)) if i64::from(current) == ver) {
                return user_by_username(pool, &sub).await;
            }
        }
    }
    None
}

/// Upstream router dependency: 401 only when `require_auth` and no user.
async fn danbooru_gate(
    state: &Arc<AppState>,
    pool: &PgPool,
    headers: &HeaderMap,
    params: &HashMap<String, String>,
) -> Result<Option<DanbooruUser>, Response> {
    let require_auth = state.settings.read().await.require_auth();
    let user = resolve_danbooru_user(state, pool, headers, params).await;
    if require_auth && user.is_none() {
        let mut r = err(StatusCode::UNAUTHORIZED, "Authentication required");
        r.headers_mut().insert(
            header::WWW_AUTHENTICATE,
            "Basic realm=\"Danbooru API\"".parse().unwrap(),
        );
        return Err(r);
    }
    Ok(user)
}

fn format_user_response(u: &DanbooruUser, upload_count: i64) -> Value {
    json!({
        "id": u.id,
        "created_at": opt_ts(&u.created_at),
        "name": u.username,
        "inviter_id": Value::Null,
        "level": 70,
        "post_upload_count": upload_count,
        "post_update_count": 0,
        "note_update_count": 0,
        "is_deleted": false,
        "level_string": "Admin",
        "is_banned": false,
        "wiki_page_version_count": 0,
        "artist_version_count": 0,
        "artist_commentary_version_count": 0,
        "pool_version_count": 0,
        "forum_post_count": 0,
        "comment_count": 0,
        "favorite_group_count": 0,
        "appeal_count": 0,
        "flag_count": 0,
        "positive_feedback_count": 0,
        "neutral_feedback_count": 0,
        "negative_feedback_count": 0,
        "base_upload_limit": 1000,
        "can_upload_free": true,
    })
}

async fn media_count(pool: &PgPool) -> i64 {
    sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM blombooru_media")
        .fetch_one(pool)
        .await
        .unwrap_or(0)
}

/// GET /posts/{id}.json — the existing `/posts/{id}` route already captures
/// `42.json`; this wrapper exists so the `.json` form can be registered
/// explicitly at that same path if desired. Delegates to api.rs.
#[allow(dead_code)]
pub async fn danbooru_post_json(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    path: Path<String>,
    Query(params): Query<HashMap<String, String>>,
) -> Response {
    crate::api::danbooru_post_single(State(state), headers, path, Query(params)).await
}

/// GET /explore/posts/popular.json|viewed.json — upstream aliases posts.json.
pub async fn danbooru_posts_popular(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Query(params): Query<HashMap<String, String>>,
) -> Response {
    crate::api::danbooru_posts(State(state), headers, Query(params)).await
}

pub async fn danbooru_posts_viewed(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Query(params): Query<HashMap<String, String>>,
) -> Response {
    crate::api::danbooru_posts(State(state), headers, Query(params)).await
}

/// GET /users.json — upstream returns only the first user (by id), or [].
pub async fn danbooru_users_list(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Query(params): Query<HashMap<String, String>>,
) -> Response {
    let pool = match pool(&state).await {
        Ok(p) => p,
        Err(r) => return r,
    };
    if let Err(r) = danbooru_gate(&state, &pool, &headers, &params).await {
        return r;
    }
    let key = cache_key_for(&state, "/users.json", &params);
    if let Some(v) = cache_get(&state, &key).await {
        return Json(v).into_response();
    }
    let row: Option<(i32, String, Option<DateTime<Utc>>)> = sqlx::query_as(
        "SELECT id, username, created_at FROM blombooru_users ORDER BY id ASC LIMIT 1",
    )
    .fetch_optional(&pool)
    .await
    .unwrap_or(None);
    let body = match row {
        Some((id, username, created_at)) => {
            let u = DanbooruUser {
                id,
                username,
                created_at,
            };
            json!([format_user_response(&u, media_count(&pool).await)])
        }
        None => json!([]),
    };
    cache_set(&state, &key, &body).await;
    Json(body).into_response()
}

async fn fetch_danbooru_user(pool: &PgPool, raw_id: &str) -> Option<DanbooruUser> {
    let id = parse_path_id(raw_id)?;
    let row: Option<(i32, String, Option<DateTime<Utc>>)> =
        sqlx::query_as("SELECT id, username, created_at FROM blombooru_users WHERE id = $1")
            .bind(id)
            .fetch_optional(pool)
            .await
            .ok()
            .flatten();
    row.map(|(id, username, created_at)| DanbooruUser {
        id,
        username,
        created_at,
    })
}

/// GET /users/{id}[.json] (capture includes the suffix; stripped here)
pub async fn danbooru_user_single(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(raw_id): Path<String>,
    Query(params): Query<HashMap<String, String>>,
) -> Response {
    let pool = match pool(&state).await {
        Ok(p) => p,
        Err(r) => return r,
    };
    if let Err(r) = danbooru_gate(&state, &pool, &headers, &params).await {
        return r;
    }
    let key = cache_key_for(&state, &format!("/users/{}", raw_id), &params);
    if let Some(v) = cache_get(&state, &key).await {
        return Json(v).into_response();
    }
    let Some(u) = fetch_danbooru_user(&pool, &raw_id).await else {
        return err(StatusCode::NOT_FOUND, "User not found");
    };
    let body = format_user_response(&u, media_count(&pool).await);
    cache_set(&state, &key, &body).await;
    Json(body).into_response()
}

/// PATCH /users/{id}[.json] — upstream stub: simulates success, no changes.
pub async fn danbooru_user_patch(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(raw_id): Path<String>,
    Query(params): Query<HashMap<String, String>>,
) -> Response {
    let pool = match pool(&state).await {
        Ok(p) => p,
        Err(r) => return r,
    };
    if let Err(r) = danbooru_gate(&state, &pool, &headers, &params).await {
        return r;
    }
    let Some(u) = fetch_danbooru_user(&pool, &raw_id).await else {
        return err(StatusCode::NOT_FOUND, "User not found");
    };
    Json(format_user_response(&u, media_count(&pool).await)).into_response()
}

/// GET /profile.json — resolved user, else first user, else {}.
pub async fn danbooru_profile(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Query(params): Query<HashMap<String, String>>,
) -> Response {
    let pool = match pool(&state).await {
        Ok(p) => p,
        Err(r) => return r,
    };
    let user = match danbooru_gate(&state, &pool, &headers, &params).await {
        Ok(u) => u,
        Err(r) => return r,
    };
    let user = match user {
        Some(u) => Some(u),
        None => {
            let row: Option<(i32, String, Option<DateTime<Utc>>)> = sqlx::query_as(
                "SELECT id, username, created_at FROM blombooru_users ORDER BY id ASC LIMIT 1",
            )
            .fetch_optional(&pool)
            .await
            .unwrap_or(None);
            row.map(|(id, username, created_at)| DanbooruUser {
                id,
                username,
                created_at,
            })
        }
    };
    match user {
        Some(u) => Json(format_user_response(&u, media_count(&pool).await)).into_response(),
        None => Json(json!({})).into_response(),
    }
}

fn category_id(name: &str) -> i32 {
    match name.to_lowercase().as_str() {
        "artist" => 1,
        "copyright" | "series" => 3,
        "character" => 4,
        "meta" => 5,
        _ => 0,
    }
}

fn tag_words(name: &str) -> Vec<&str> {
    name.split(['_', '-']).collect()
}

fn danbooru_tag_json(t: &TagRow) -> Value {
    let created = opt_ts(&t.created_at);
    json!({
        "id": t.id,
        "name": t.name,
        "post_count": t.post_count.unwrap_or(0),
        "category": category_id(&t.category),
        "created_at": created,
        "updated_at": created,
        "is_deprecated": false,
        "words": tag_words(&t.name),
    })
}

/// GET /autocomplete.json
pub async fn danbooru_autocomplete(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Query(params): Query<HashMap<String, String>>,
) -> Response {
    let pool = match pool(&state).await {
        Ok(p) => p,
        Err(r) => return r,
    };
    if let Err(r) = danbooru_gate(&state, &pool, &headers, &params).await {
        return r;
    }
    let q = params
        .get("search[query]")
        .map(|s| s.trim().to_lowercase())
        .filter(|s| !s.is_empty());
    let Some(q) = q else {
        return Json(Vec::<Value>::new()).into_response();
    };
    let key = cache_key_for(&state, "/autocomplete.json", &params);
    if let Some(v) = cache_get(&state, &key).await {
        return Json(v).into_response();
    }
    let limit = parse_limit(&params, 20, 100);
    let rows: Vec<TagRow> = match sqlx::query_as(&format!(
        "SELECT {} FROM blombooru_tags WHERE name ILIKE $1 ESCAPE '\\' \
         ORDER BY CASE WHEN lower(name) = $2 THEN 1 WHEN name ILIKE $3 ESCAPE '\\' THEN 2 ELSE 3 END, \
         post_count DESC NULLS LAST, length(name), name LIMIT $4",
        TAG_COLS
    ))
    .bind(format!("%{}%", escape_like(&q)))
    .bind(&q)
    .bind(format!("{}%", escape_like(&q)))
    .bind(limit)
    .fetch_all(&pool)
    .await
    {
        Ok(r) => r,
        Err(e) => {
            tracing::error!("danbooru autocomplete failed: {}", e);
            return err(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Failed to retrieve autocomplete",
            );
        }
    };
    let resp_type = params
        .get("search[type]")
        .cloned()
        .unwrap_or_else(|| "tag_query".to_string());
    let items: Vec<Value> = rows
        .iter()
        .map(|t| {
            let pc = t.post_count.unwrap_or(0);
            json!({
                "type": resp_type,
                "label": format!("{} ({})", t.name, pc),
                "value": t.name,
                "category": category_id(&t.category),
                "post_count": pc,
            })
        })
        .collect();
    let body = json!(items);
    cache_set(&state, &key, &body).await;
    Json(body).into_response()
}

/// Pure related-tag similarity metrics (upstream fallback formulas).
fn related_metrics(intersection: f64, q_count: f64, t_count: f64) -> (f64, f64, f64, f64) {
    let frequency = if q_count > 0.0 {
        intersection / q_count
    } else {
        0.0
    };
    let min_count = q_count.min(t_count);
    let overlap = if min_count > 0.0 {
        intersection / min_count
    } else {
        0.0
    };
    let union = q_count + t_count - intersection;
    let jaccard = if union > 0.0 {
        intersection / union
    } else {
        0.0
    };
    let product = q_count * t_count;
    let cosine = if product > 0.0 {
        intersection / product.sqrt()
    } else {
        0.0
    };
    (cosine, jaccard, overlap, frequency)
}

/// GET /related_tag.json — SQL co-occurrence fallback (no TF-IDF index).
pub async fn danbooru_related_tag(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Query(params): Query<HashMap<String, String>>,
) -> Response {
    let pool = match pool(&state).await {
        Ok(p) => p,
        Err(r) => return r,
    };
    if let Err(r) = danbooru_gate(&state, &pool, &headers, &params).await {
        return r;
    }
    let empty_body = |query: &str| json!({"query": query, "post_count": 0, "tag": Value::Null, "related_tags": []});
    let Some(raw_q) = params.get("search[query]").filter(|s| !s.trim().is_empty()) else {
        return Json(empty_body("")).into_response();
    };
    let key = cache_key_for(&state, "/related_tag.json", &params);
    if let Some(v) = cache_get(&state, &key).await {
        return Json(v).into_response();
    }
    let q_lower = raw_q.trim().to_lowercase();
    let query_tag: Option<TagRow> = sqlx::query_as(&format!(
        "SELECT {} FROM blombooru_tags WHERE lower(name) = $1",
        TAG_COLS
    ))
    .bind(&q_lower)
    .fetch_optional(&pool)
    .await
    .ok()
    .flatten();
    let Some(query_tag) = query_tag else {
        return Json(empty_body(raw_q)).into_response();
    };
    let q_count = query_tag.post_count.unwrap_or(0);
    let tag_obj = danbooru_tag_json(&query_tag);
    if q_count == 0 {
        let body = json!({
            "query": raw_q, "post_count": q_count, "tag": tag_obj, "related_tags": [],
        });
        cache_set(&state, &key, &body).await;
        return Json(body).into_response();
    }
    let limit = parse_limit(&params, 25, 1000);
    let co_rows: Vec<(i32, i64)> = sqlx::query_as(
        "SELECT t2.tag_id, COUNT(*)::bigint AS co_count FROM blombooru_media_tags t1 \
         JOIN blombooru_media_tags t2 ON t2.media_id = t1.media_id \
         WHERE t1.tag_id = $1 GROUP BY t2.tag_id ORDER BY co_count DESC",
    )
    .bind(query_tag.id)
    .fetch_all(&pool)
    .await
    .unwrap_or_default();
    let category = params
        .get("search[category]")
        .map(|s| s.to_lowercase())
        .filter(|c| valid_category(c));
    let co_ids: Vec<i32> = co_rows.iter().map(|(id, _)| *id).collect();
    let tag_rows: Vec<TagRow> = if co_ids.is_empty() {
        Vec::new()
    } else if let Some(cat) = &category {
        sqlx::query_as(&format!(
            "SELECT {} FROM blombooru_tags WHERE id = ANY($1) AND category::text = $2",
            TAG_COLS
        ))
        .bind(&co_ids)
        .bind(cat)
        .fetch_all(&pool)
        .await
        .unwrap_or_default()
    } else {
        sqlx::query_as(&format!(
            "SELECT {} FROM blombooru_tags WHERE id = ANY($1)",
            TAG_COLS
        ))
        .bind(&co_ids)
        .fetch_all(&pool)
        .await
        .unwrap_or_default()
    };
    let by_id: HashMap<i32, &TagRow> = tag_rows.iter().map(|t| (t.id, t)).collect();
    let mut related: Vec<Value> = Vec::new();
    for (tid, co) in &co_rows {
        let Some(tag) = by_id.get(tid) else { continue };
        let (cosine, jaccard, overlap, frequency) = related_metrics(
            *co as f64,
            q_count as f64,
            tag.post_count.unwrap_or(0) as f64,
        );
        related.push(json!({
            "tag": danbooru_tag_json(tag),
            "cosine_similarity": cosine,
            "jaccard_similarity": jaccard,
            "overlap_coefficient": overlap,
            "frequency": frequency,
        }));
        if related.len() as i64 >= limit {
            break;
        }
    }
    let body = json!({
        "query": raw_q,
        "post_count": q_count,
        "tag": tag_obj,
        "related_tags": related,
    });
    cache_set(&state, &key, &body).await;
    Json(body).into_response()
}

fn format_artist_response(t: &TagRow, aliases: &[String]) -> Value {
    let created = opt_ts(&t.created_at);
    json!({
        "id": t.id,
        "created_at": created,
        "name": t.name,
        "updated_at": created,
        "is_deleted": false,
        "group_name": "",
        "is_banned": false,
        "other_names": aliases,
    })
}

async fn fetch_aliases(pool: &PgPool, ids: &[i32]) -> HashMap<i32, Vec<String>> {
    let mut out: HashMap<i32, Vec<String>> = HashMap::new();
    if ids.is_empty() {
        return out;
    }
    let rows: Vec<(i32, String)> = sqlx::query_as(
        "SELECT target_tag_id, alias_name FROM blombooru_tag_aliases \
         WHERE target_tag_id = ANY($1) ORDER BY id",
    )
    .bind(ids)
    .fetch_all(pool)
    .await
    .unwrap_or_default();
    for (tid, alias) in rows {
        out.entry(tid).or_default().push(alias);
    }
    out
}

/// GET /artists.json (artist-category tags)
pub async fn danbooru_artists_list(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Query(params): Query<HashMap<String, String>>,
) -> Response {
    let pool = match pool(&state).await {
        Ok(p) => p,
        Err(r) => return r,
    };
    if let Err(r) = danbooru_gate(&state, &pool, &headers, &params).await {
        return r;
    }
    let key = cache_key_for(&state, "/artists.json", &params);
    if let Some(v) = cache_get(&state, &key).await {
        return Json(v).into_response();
    }
    let page = parse_page(&params);
    let limit = parse_limit(&params, 25, 1000);
    let offset = (page - 1) * limit;
    let any_matches = params
        .get("search[any_name_matches]")
        .filter(|s| !s.is_empty());
    let name_search = params.get("search[name]").filter(|s| !s.is_empty());
    let (where_clause, pattern): (String, Option<String>) = if let Some(p) = any_matches {
        (
                "category::text = 'artist' AND (name ILIKE $1 ESCAPE '\\' OR EXISTS \
                     (SELECT 1 FROM blombooru_tag_aliases a WHERE a.target_tag_id = blombooru_tags.id \
                      AND a.alias_name ILIKE $1 ESCAPE '\\'))"
                .to_string(),
                Some(format!("%{}%", escape_like(p))),
            )
    } else if let Some(p) = name_search {
        (
            "category::text = 'artist' AND name ILIKE $1 ESCAPE '\\'".to_string(),
            Some(format!("%{}%", escape_like(p))),
        )
    } else {
        ("category::text = 'artist'".to_string(), None)
    };
    let order_sql = if params.get("search[order]").map(|s| s.as_str()) == Some("name") {
        "name ASC, id ASC"
    } else {
        "created_at DESC, id ASC"
    };
    let sql = format!(
        "SELECT {} FROM blombooru_tags WHERE {} ORDER BY {} LIMIT ${} OFFSET ${}",
        TAG_COLS,
        where_clause,
        order_sql,
        if pattern.is_some() { 2 } else { 1 },
        if pattern.is_some() { 3 } else { 2 }
    );
    let mut query = sqlx::query_as::<_, TagRow>(&sql);
    if let Some(p) = &pattern {
        query = query.bind(p);
    }
    let rows: Vec<TagRow> = match query.bind(limit).bind(offset).fetch_all(&pool).await {
        Ok(r) => r,
        Err(e) => {
            tracing::error!("danbooru artists failed: {}", e);
            return err(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Failed to retrieve artists",
            );
        }
    };
    let ids: Vec<i32> = rows.iter().map(|t| t.id).collect();
    let aliases = fetch_aliases(&pool, &ids).await;
    let items: Vec<Value> = rows
        .iter()
        .map(|t| format_artist_response(t, aliases.get(&t.id).map(|v| v.as_slice()).unwrap_or(&[])))
        .collect();
    let body = json!(items);
    cache_set(&state, &key, &body).await;
    Json(body).into_response()
}

/// GET /artists/{id}[.json]
pub async fn danbooru_artist_single(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(raw_id): Path<String>,
    Query(params): Query<HashMap<String, String>>,
) -> Response {
    let pool = match pool(&state).await {
        Ok(p) => p,
        Err(r) => return r,
    };
    if let Err(r) = danbooru_gate(&state, &pool, &headers, &params).await {
        return r;
    }
    let key = cache_key_for(&state, &format!("/artists/{}", raw_id), &params);
    if let Some(v) = cache_get(&state, &key).await {
        return Json(v).into_response();
    }
    let Some(id) = parse_path_id(&raw_id) else {
        return err(StatusCode::NOT_FOUND, "Artist not found");
    };
    let tag: Option<TagRow> = sqlx::query_as(&format!(
        "SELECT {} FROM blombooru_tags WHERE id = $1 AND category::text = 'artist'",
        TAG_COLS
    ))
    .bind(id)
    .fetch_optional(&pool)
    .await
    .ok()
    .flatten();
    let Some(tag) = tag else {
        return err(StatusCode::NOT_FOUND, "Artist not found");
    };
    let aliases = fetch_aliases(&pool, &[tag.id]).await;
    let body = format_artist_response(
        &tag,
        aliases.get(&tag.id).map(|v| v.as_slice()).unwrap_or(&[]),
    );
    cache_set(&state, &key, &body).await;
    Json(body).into_response()
}

#[derive(sqlx::FromRow)]
struct PoolRow {
    id: i32,
    name: String,
    created_at: Option<DateTime<Utc>>,
    updated_at: Option<DateTime<Utc>>,
}

/// Flattened (recursive) media ids for an album, sorted, distinct.
async fn flattened_media_ids(pool: &PgPool, album_id: i32) -> Vec<i32> {
    sqlx::query_scalar::<_, i32>(
        "WITH RECURSIVE pool_albums(id) AS (\
             SELECT $1::integer \
             UNION \
             SELECT h.child_album_id FROM blombooru_album_hierarchy h \
             JOIN pool_albums p ON h.parent_album_id = p.id) \
         SELECT DISTINCT am.media_id FROM blombooru_album_media am \
         WHERE am.album_id IN (SELECT id FROM pool_albums) ORDER BY am.media_id",
    )
    .bind(album_id)
    .fetch_all(pool)
    .await
    .unwrap_or_default()
}

async fn pool_response(pool: &PgPool, a: &PoolRow) -> Value {
    let media_ids = flattened_media_ids(pool, a.id).await;
    let post_count = media_ids.len();
    json!({
        "id": a.id,
        "name": a.name,
        "created_at": opt_ts(&a.created_at),
        "updated_at": opt_ts(&a.updated_at),
        "description": "",
        "is_active": true,
        "is_deleted": false,
        "post_ids": media_ids,
        "category": "collection",
        "post_count": post_count,
    })
}

/// GET /pools.json (albums)
pub async fn danbooru_pools_list(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Query(params): Query<HashMap<String, String>>,
) -> Response {
    let pool = match pool(&state).await {
        Ok(p) => p,
        Err(r) => return r,
    };
    if let Err(r) = danbooru_gate(&state, &pool, &headers, &params).await {
        return r;
    }
    let key = cache_key_for(&state, "/pools.json", &params);
    if let Some(v) = cache_get(&state, &key).await {
        return Json(v).into_response();
    }
    let page = parse_page(&params);
    let limit = parse_limit(&params, 20, 1000);
    let offset = (page - 1) * limit;
    let search_id: Option<i32> = params
        .get("search[id]")
        .and_then(|v| v.parse().ok())
        .filter(|n| *n != 0);
    let include_all: Option<i32> = params
        .get("search[post_ids_include_all]")
        .and_then(|v| v.parse().ok())
        .filter(|n| *n != 0);
    let filter_sql = if search_id.is_some() {
        "WHERE blombooru_albums.id = $1".to_string()
    } else if include_all.is_some() {
        "WHERE EXISTS (SELECT 1 FROM blombooru_album_media am \
         WHERE am.album_id = blombooru_albums.id AND am.media_id = $1)"
            .to_string()
    } else {
        String::new()
    };
    let order_sql = match params.get("search[order]").map(|s| s.as_str()) {
        Some("name") => "blombooru_albums.name ASC".to_string(),
        Some("created_at") => "blombooru_albums.created_at DESC".to_string(),
        Some("post_count") => "COALESCE(post_count_sub.media_count, 0) DESC".to_string(),
        _ => "blombooru_albums.updated_at DESC".to_string(),
    };
    let join_sql = if params.get("search[order]").map(|s| s.as_str()) == Some("post_count") {
        "LEFT JOIN (SELECT album_id, COUNT(*)::bigint AS media_count \
          FROM blombooru_album_media GROUP BY album_id) post_count_sub \
          ON post_count_sub.album_id = blombooru_albums.id "
    } else {
        ""
    };
    let has_filter = search_id.is_some() || include_all.is_some();
    let limit_ph = if has_filter { 2 } else { 1 };
    let sql = format!(
        "SELECT blombooru_albums.id, blombooru_albums.name, blombooru_albums.created_at, \
         blombooru_albums.updated_at FROM blombooru_albums {} {} ORDER BY {} LIMIT ${} OFFSET ${}",
        join_sql,
        filter_sql,
        order_sql,
        limit_ph,
        limit_ph + 1
    );
    let mut query = sqlx::query_as::<_, PoolRow>(&sql);
    if let Some(sid) = search_id {
        query = query.bind(sid);
    } else if let Some(mid) = include_all {
        query = query.bind(mid);
    }
    let rows: Vec<PoolRow> = match query.bind(limit).bind(offset).fetch_all(&pool).await {
        Ok(r) => r,
        Err(e) => {
            tracing::error!("danbooru pools failed: {}", e);
            return err(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Failed to retrieve pools",
            );
        }
    };
    let mut items: Vec<Value> = Vec::new();
    for a in &rows {
        items.push(pool_response(&pool, a).await);
    }
    let body = json!(items);
    cache_set(&state, &key, &body).await;
    Json(body).into_response()
}

/// GET /pools/{id}[.json]
pub async fn danbooru_pool_single(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(raw_id): Path<String>,
    Query(params): Query<HashMap<String, String>>,
) -> Response {
    let pool = match pool(&state).await {
        Ok(p) => p,
        Err(r) => return r,
    };
    if let Err(r) = danbooru_gate(&state, &pool, &headers, &params).await {
        return r;
    }
    let key = cache_key_for(&state, &format!("/pools/{}", raw_id), &params);
    if let Some(v) = cache_get(&state, &key).await {
        return Json(v).into_response();
    }
    let Some(id) = parse_path_id(&raw_id) else {
        return err(StatusCode::NOT_FOUND, "Pool not found");
    };
    let album: Option<PoolRow> = sqlx::query_as(
        "SELECT id, name, created_at, updated_at FROM blombooru_albums WHERE id = $1",
    )
    .bind(id)
    .fetch_optional(&pool)
    .await
    .ok()
    .flatten();
    let Some(album) = album else {
        return err(StatusCode::NOT_FOUND, "Pool not found");
    };
    let body = pool_response(&pool, &album).await;
    cache_set(&state, &key, &body).await;
    Json(body).into_response()
}

/// GET /counts/posts.json
pub async fn danbooru_counts_posts(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Query(params): Query<HashMap<String, String>>,
) -> Response {
    let pool = match pool(&state).await {
        Ok(p) => p,
        Err(r) => return r,
    };
    if let Err(r) = danbooru_gate(&state, &pool, &headers, &params).await {
        return r;
    }
    let key = cache_key_for(&state, "/counts/posts.json", &params);
    if let Some(v) = cache_get(&state, &key).await {
        return Json(v).into_response();
    }
    let body = json!({"counts": {"posts": media_count(&pool).await}});
    cache_set(&state, &key, &body).await;
    Json(body).into_response()
}

/// Trivial `[]` stubs upstream returns for unsupported Danbooru resources
/// (post_versions, post_votes, favorites, forum_topics, artist_commentaries,
/// comments, explore searches, wiki_pages, dmails, user_name_change_requests,
/// favorite_groups). Still subject to the Danbooru auth gate.
pub async fn danbooru_empty_stub(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Query(params): Query<HashMap<String, String>>,
) -> Response {
    let pool = match pool(&state).await {
        Ok(p) => p,
        Err(r) => return r,
    };
    if let Err(r) = danbooru_gate(&state, &pool, &headers, &params).await {
        return r;
    }
    Json(Vec::<Value>::new()).into_response()
}

/// Wiki stub: upstream registers only `/wiki_pages/{character_name}.json`;
/// the bare form falls through to its 404 page. Match the status here.
pub async fn danbooru_wiki_stub(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(name): Path<String>,
    Query(params): Query<HashMap<String, String>>,
) -> Response {
    let pool = match pool(&state).await {
        Ok(p) => p,
        Err(r) => return r,
    };
    if let Err(r) = danbooru_gate(&state, &pool, &headers, &params).await {
        return r;
    }
    if !name.ends_with(".json") {
        return err(StatusCode::NOT_FOUND, "Not Found");
    }
    Json(Vec::<Value>::new()).into_response()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reorder_positions_matches_upstream() {
        // ordered first (deduped, non-children ignored), rest in existing order
        assert_eq!(
            reorder_positions(&[3, 1, 999, 3], &[1, 2, 3]),
            vec![(3, 0), (1, 1), (2, 2)]
        );
        assert_eq!(reorder_positions(&[], &[5, 6]), vec![(5, 0), (6, 1)]);
        assert_eq!(reorder_positions(&[7], &[]), Vec::<(i32, i32)>::new());
        assert_eq!(reorder_positions(&[2, 2, 1], &[1, 2]), vec![(2, 0), (1, 1)]);
    }

    #[test]
    fn parse_path_id_suffixes() {
        assert_eq!(parse_path_id("42"), Some(42));
        assert_eq!(parse_path_id("42.json"), Some(42));
        assert_eq!(parse_path_id("-1"), Some(-1));
        assert_eq!(parse_path_id("abc"), None);
        assert_eq!(parse_path_id("42.jsonx"), None);
        assert_eq!(parse_path_id(""), None);
    }

    #[test]
    fn category_and_words() {
        assert_eq!(category_id("general"), 0);
        assert_eq!(category_id("Artist"), 1);
        assert_eq!(category_id("copyright"), 3);
        assert_eq!(category_id("series"), 3);
        assert_eq!(category_id("character"), 4);
        assert_eq!(category_id("meta"), 5);
        assert_eq!(category_id("unknown"), 0);
        assert_eq!(tag_words("a_b-c"), vec!["a", "b", "c"]);
        assert_eq!(tag_words("plain"), vec!["plain"]);
    }

    #[test]
    fn related_metrics_known_values() {
        let (cos, jac, ovl, freq) = related_metrics(10.0, 100.0, 50.0);
        assert!((freq - 0.1).abs() < 1e-9);
        assert!((ovl - 0.2).abs() < 1e-9);
        assert!((jac - 10.0 / 140.0).abs() < 1e-9);
        assert!((cos - 10.0 / (5000f64).sqrt()).abs() < 1e-9);
        assert_eq!(related_metrics(0.0, 0.0, 0.0), (0.0, 0.0, 0.0, 0.0));
    }

    #[test]
    fn untracked_mime_and_normalize() {
        assert_eq!(untracked_mime("x.JPG"), "image/jpeg");
        assert_eq!(untracked_mime("x.webp"), "image/webp");
        assert_eq!(untracked_mime("x.unknownext"), "application/octet-stream");
        assert_eq!(untracked_mime("noext"), "application/octet-stream");
        assert_eq!(normalize_absolute("/a/b/../c"), "/a/c");
        assert_eq!(normalize_absolute("/a/./b//c"), "/a/b/c");
        assert_eq!(normalize_absolute("C:\\a\\b\\..\\c"), "C:/a/c");
        assert!(str_path_starts_with("/data/original/x", "/data/original"));
        assert!(!str_path_starts_with("/data/original2/x", "/data/original"));
    }

    #[test]
    fn tag_token_hints() {
        let mut hints = HashMap::new();
        hints.insert("foo_bar".to_string(), "artist".to_string());
        assert_eq!(
            build_tag_tokens(&["foo_bar".into(), "plain".into(), " ".into()], &hints),
            "artist:foo_bar plain"
        );
        assert_eq!(ext_suffix("a/b/pic.PNG"), ".png");
        assert_eq!(ext_suffix("https://x/y"), ".bin");
    }

    #[test]
    fn proposed_routes_register_without_conflict() {
        use axum::routing::{get, put};
        let _router: axum::Router<Arc<AppState>> = axum::Router::new()
            .route(
                "/api/media/{id}/children/reorder",
                put(media_children_reorder_put).delete(media_children_reorder_delete),
            )
            .route(
                "/api/admin/get-untracked-file-info",
                get(admin_untracked_file_info),
            )
            .route("/api/admin/get-untracked-file", get(admin_untracked_file))
            .route(
                "/api/booru-import/fetch",
                axum::routing::post(booru_import_fetch),
            )
            .route(
                "/api/booru-import/download",
                axum::routing::post(booru_import_download),
            )
            .route(
                "/api/booru-import/proxy-image",
                get(booru_import_proxy_image),
            )
            .route(
                "/api/media/url-import/import",
                axum::routing::post(url_import_import),
            )
            .route("/explore/posts/popular.json", get(danbooru_posts_popular))
            .route("/explore/posts/viewed.json", get(danbooru_posts_viewed))
            .route("/users.json", get(danbooru_users_list))
            .route(
                "/users/{id}",
                get(danbooru_user_single).patch(danbooru_user_patch),
            )
            .route("/profile.json", get(danbooru_profile))
            .route("/autocomplete.json", get(danbooru_autocomplete))
            .route("/related_tag.json", get(danbooru_related_tag))
            .route("/artists.json", get(danbooru_artists_list))
            .route("/artists/{id}", get(danbooru_artist_single))
            .route("/pools.json", get(danbooru_pools_list))
            .route("/pools/{id}", get(danbooru_pool_single))
            .route("/counts/posts.json", get(danbooru_counts_posts))
            .route("/post_versions.json", get(danbooru_empty_stub))
            .route("/post_votes.json", get(danbooru_empty_stub))
            .route("/posts/{id}/favorites.json", get(danbooru_empty_stub))
            .route("/forum_topics.json", get(danbooru_empty_stub))
            .route("/artist_commentaries.json", get(danbooru_empty_stub))
            .route("/comments.json", get(danbooru_empty_stub))
            .route("/explore/posts/searches.json", get(danbooru_empty_stub))
            .route("/wiki_pages/{name}", get(danbooru_wiki_stub))
            .route("/dmails.json", get(danbooru_empty_stub))
            .route("/user_name_change_requests.json", get(danbooru_empty_stub))
            .route("/favorite_groups.json", get(danbooru_empty_stub));
    }
}

// ---------------------------------------------------------------------------
// Property tests (historical bug fixes as invariants; bounded strategies)
// ---------------------------------------------------------------------------

#[cfg(test)]
mod prop_tests {
    use super::*;
    use proptest::prelude::*;

    const WORD_CHARS: &[char] = &['a', 'b', 'c', 'x', 'y', 'z', 'A', 'B', '0', '1', '9', 'é'];

    fn text_from(alphabet: &'static [char], max: u32) -> impl Strategy<Value = String> {
        prop::collection::vec(0..alphabet.len(), 0..=max as usize)
            .prop_map(move |idx| idx.into_iter().map(|i| alphabet[i]).collect())
    }

    fn word() -> impl Strategy<Value = String> {
        text_from(WORD_CHARS, 8)
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(48))]

        #[test]
        fn parse_path_id_suffixes_and_rejects(
            id in -100000..100000i32,
            reps in 0..4usize,
            bad_idx in 0..6usize,
        ) {
            let with_suffix = format!("{}{}", id, ".json".repeat(reps));
            assert_eq!(parse_path_id(&with_suffix), Some(id));
            assert_eq!(parse_path_id(&id.to_string()), Some(id));
            let bads = ["x", ".jsonx", ".JSON", ".json ", "a", "."];
            assert_eq!(parse_path_id(&format!("{}{}", id, bads[bad_idx])), None);
            assert_eq!(parse_path_id(""), None);
            assert_eq!(parse_path_id("abc"), None);
            assert_eq!(parse_path_id("999999999999999999999"), None);
            assert_eq!(parse_path_id(&format!(" {}", id)), None);
        }

        #[test]
        fn category_words_and_valid_category(
            tokens in prop::collection::vec(word(), 1..6),
            case_idx in 0..3usize,
        ) {
            // category_id: case-insensitive, no trim
            let mapping = |s: &str| match s.to_lowercase().as_str() {
                "artist" => 1,
                "copyright" | "series" => 3,
                "character" => 4,
                "meta" => 5,
                _ => 0,
            };
            for (input, _) in [("general", 0), ("Artist", 1), ("ARTIST", 1), (" artist", 0), ("series", 3), ("meta", 5), ("unknown", 0)] {
                assert_eq!(category_id(input), mapping(input));
            }
            for tok in &tokens {
                let transformed = match case_idx { 0 => tok.clone(), 1 => tok.to_uppercase(), _ => format!(" {}", tok) };
                assert_eq!(category_id(&transformed), mapping(&transformed));
                let expected_valid = ["general", "artist", "character", "copyright", "meta"].contains(&transformed.as_str());
                assert_eq!(valid_category(&transformed), expected_valid);
            }
            // tag_words: tokens joined by _/- split back out exactly
            let seps = ['_', '-', '_', '-'];
            let mut name = String::new();
            for (i, tok) in tokens.iter().enumerate() {
                if i > 0 { name.push(seps[i % seps.len()]); }
                name.push_str(tok);
            }
            assert_eq!(tag_words(&name), tokens.iter().map(|s| s.as_str()).collect::<Vec<_>>());
            assert_eq!(tag_words(""), vec![""]);
            assert_eq!(tag_words("-"), vec!["", ""]);
            assert_eq!(tag_words("a__b"), vec!["a", "", "b"]);
        }

        #[test]
        fn hints_from_payload_and_post(
            keys in prop::collection::vec(word(), 0..5),
            cat_idx in 0..5usize,
        ) {
            let cats = ["general", "Artist", "META", "bogus", ""];
            let cat = cats[cat_idx];
            let mut obj = serde_json::Map::new();
            let mut expected: HashMap<String, String> = HashMap::new();
            for (i, k) in keys.iter().enumerate() {
                let raw_key = format!("Key{}_{}", i, k);
                obj.insert(raw_key.clone(), json!(cat));
                obj.insert(format!("num{}_ignored", i), json!(42));
                expected.insert(raw_key.to_lowercase(), cat.to_lowercase());
            }
            let payload = json!({"category_hints": Value::Object(obj)});
            assert_eq!(hints_from_payload(&payload), expected);
            assert!(hints_from_payload(&json!({})).is_empty());
            assert!(hints_from_payload(&json!({"category_hints": [1]})).is_empty());
            // post hints lower-case both sides, later duplicates win
            let post = crate::url_import::BooruPost {
                id: 1,
                tags: keys.iter().map(|k| (k.clone(), cat.to_string())).collect(),
                rating: "safe".to_string(),
                source: String::new(),
                file_url: None,
                preview_url: None,
                filename: "x.jpg".to_string(),
                width: 0,
                height: 0,
                file_size: 0,
                score: 0,
                booru_url: String::new(),
                description: None,
                uploaded_at: None,
            };
            let from_post = hints_from_post(&post);
            for k in &keys {
                assert_eq!(from_post.get(&k.to_lowercase()), Some(&cat.to_lowercase()));
            }
        }

        #[test]
        fn build_tag_tokens_hint_rules(
            names in prop::collection::vec(word(), 0..6),
            hint_cat_idx in 0..5usize,
            colon_name in word(),
        ) {
            let hint_cats = ["artist", "Artist", "bogus", "general", ""];
            let hint_cat = hint_cats[hint_cat_idx];
            let mut hints: HashMap<String, String> = HashMap::new();
            for n in &names {
                if !n.is_empty() { hints.insert(n.to_lowercase(), hint_cat.to_string()); }
            }
            let colon = format!("{}:{}", colon_name, colon_name);
            if !colon_name.is_empty() {
                hints.insert(colon.to_lowercase(), hint_cat.to_string());
            }
            let mut all_names = names.clone();
            all_names.push(colon.clone());
            all_names.push("   ".to_string());
            let out = build_tag_tokens(&all_names, &hints);
            let expected_tokens: Vec<String> = all_names.iter().filter_map(|n| {
                let t = n.trim();
                if t.is_empty() { return None; }
                match hints.get(&t.to_lowercase()) {
                    Some(c) if valid_category(c) && !t.contains(':') => Some(format!("{}:{}", c, t)),
                    _ => Some(t.to_string()),
                }
            }).collect();
            assert_eq!(out, expected_tokens.join(" "));
            // a name containing ':' never receives a hint prefix token
            if !colon_name.is_empty() {
                assert!(out.split(' ').any(|t| t == colon));
                assert!(!out.split(' ').any(|t| t.ends_with(&format!(":{}", colon)) && t != colon));
            }
        }

        #[test]
        fn untracked_mime_and_escape_like(
            base in word(),
            ext_idx in 0..10usize,
            s in text_from(&['a', '%', '_', '\\', 'é', ' '], 24),
        ) {
            let exts = ["jpg", "JPEG", "png", "mp4", "mkv", "txt", "json", "unknownext", "", "tar.gz"];
            let ext = exts[ext_idx];
            let fname = if ext.is_empty() { base.clone() } else { format!("{}.{}", base, ext) };
            let expected = match ext.to_lowercase().as_str() {
                "jpg" | "jpeg" => "image/jpeg",
                "png" => "image/png",
                "mp4" => "video/mp4",
                "mkv" => "video/x-matroska",
                "txt" => "text/plain",
                "json" => "application/json",
                _ => "application/octet-stream",
            };
            assert_eq!(untracked_mime(&fname), expected);
            assert_eq!(untracked_mime(".jpg"), "image/jpeg");
            assert_eq!(untracked_mime("archive.tar.gz"), "application/octet-stream");
            // escape_like: every %/_ escaped, and unescaping restores the input
            let esc = escape_like(&s);
            let mut restored = String::new();
            let mut chars = esc.chars().peekable();
            while let Some(c) = chars.next() {
                if c == '\\' {
                    if let Some(n) = chars.next() { restored.push(n); }
                } else {
                    assert!(c != '%' && c != '_', "unescaped special in {:?}", esc);
                    restored.push(c);
                }
            }
            assert_eq!(restored, s.clone());
        }

        #[test]
        fn normalize_absolute_stack_oracle(
            segs in prop::collection::vec(word(), 1..7),
            ops in prop::collection::vec(0..3usize, 0..6),
            drive in any::<bool>(),
        ) {
            prop_assume!(segs.iter().all(|s| !s.is_empty()));
            let mut prefix = if drive { "C:/".to_string() } else { "/".to_string() };
            let mut raw_prefix = if drive { "C:\\".to_string() } else { "/".to_string() };
            let mut stack: Vec<String> = Vec::new();
            let mut raw = raw_prefix.clone();
            for (i, seg) in segs.iter().enumerate() {
                let op = ops.get(i).copied().unwrap_or(0);
                match op {
                    1 => { raw.push_str("..\\"); stack.pop(); }
                    2 => { raw.push_str(".\\"); }
                    _ => { raw.push_str(&format!("{}\\", seg)); stack.push(seg.clone()); }
                }
                let _ = &mut raw_prefix;
            }
            // Rebuild a clean normalised expectation from the stack.
            let mut expected = prefix.clone();
            expected.push_str(&stack.join("/"));
            if !drive {
                // raw built above uses backslashes even for '/' paths; function replaces them
            }
            let out = normalize_absolute(&raw);
            assert_eq!(out, expected);
            assert_eq!(normalize_absolute(&out), out.clone());
            assert!(!out.contains('\\'));
            assert!(!out.split('/').any(|p| p == "." || p == ".."));
            let _ = &mut prefix;
        }

        #[test]
        fn str_path_starts_with_boundaries(
            word_a in word(),
            word_b in word(),
        ) {
            prop_assume!(!word_a.is_empty() && !word_b.is_empty());
            let prefix = format!("/data/{}", word_a);
            assert!(str_path_starts_with(&prefix, &prefix));
            assert!(str_path_starts_with(&format!("{}/{}", prefix, word_b), &prefix));
            assert!(str_path_starts_with(&format!("{}/{}", prefix, word_b), &format!("{}/", prefix)));
            assert!(!str_path_starts_with(&format!("{}2/{}", prefix, word_b), &prefix));
            assert!(!str_path_starts_with(&format!("{}/{}", prefix, word_b), ""));
            assert!(!str_path_starts_with(&prefix, ""));
        }

        #[test]
        fn reorder_positions_mapping(
            ordered in prop::collection::vec(0..8i32, 0..9),
            existing in prop::collection::vec(0..8i32, 0..9),
        ) {
            let out = reorder_positions(&ordered, &existing);
            // positions are a dense 0..n range in output order
            for (pos, (_, p)) in out.iter().enumerate() {
                assert_eq!(*p, pos as i32);
            }
            // output ids are exactly the deduped existing set
            let existing_set: HashSet<i32> = existing.iter().copied().collect();
            let out_ids: HashSet<i32> = out.iter().map(|(id, _)| *id).collect();
            assert_eq!(&out_ids, &existing_set);
            assert_eq!(out.len(), existing_set.len());
            // first segment: deduped ordered restricted to existing children (first-occurrence order)
            let mut first: Vec<i32> = Vec::new();
            let mut seen: HashSet<i32> = HashSet::new();
            for id in &ordered {
                if seen.insert(*id) && existing_set.contains(id) { first.push(*id); }
            }
            let out_id_vec: Vec<i32> = out.iter().map(|(id, _)| *id).collect();
            assert_eq!(&out_id_vec[..first.len()], first.as_slice());
            // remainder: existing ids not already placed, in existing (deduped) order
            let mut rest_expected: Vec<i32> = Vec::new();
            let mut seen2: HashSet<i32> = first.iter().copied().collect();
            for id in &existing {
                if seen2.insert(*id) { rest_expected.push(*id); }
            }
            assert_eq!(&out_id_vec[first.len()..], rest_expected.as_slice());
            // idempotent: reordering by the output order changes nothing
            assert_eq!(reorder_positions(&out_id_vec, &existing), out.clone());
        }

        #[test]
        fn related_metrics_invariants(
            inter in 0..101i64,
            extra_q in 0..101i64,
            extra_t in 0..101i64,
        ) {
            let (q, t) = (inter + extra_q, inter + extra_t);
            let (cos, jac, ovl, freq) = related_metrics(inter as f64, q as f64, t as f64);
            for v in [cos, jac, ovl, freq] {
                assert!((0.0..=1.0).contains(&v), "metric out of [0,1]: {}", v);
            }
            if q > 0 { assert!((freq - inter as f64 / q as f64).abs() < 1e-12); } else { assert_eq!(freq, 0.0); }
            let min_c = q.min(t);
            if min_c > 0 { assert!((ovl - inter as f64 / min_c as f64).abs() < 1e-12); }
            let union = q + t - inter;
            if union > 0 { assert!((jac - inter as f64 / union as f64).abs() < 1e-12); }
            if q > 0 && t > 0 { assert!((cos - inter as f64 / ((q * t) as f64).sqrt()).abs() < 1e-12); }
            // swap q/t: symmetric metrics unchanged
            let (cos2, jac2, ovl2, _) = related_metrics(inter as f64, t as f64, q as f64);
            assert!((cos - cos2).abs() < 1e-12 && (jac - jac2).abs() < 1e-12 && (ovl - ovl2).abs() < 1e-12);
            assert_eq!(related_metrics(0.0, 0.0, 0.0), (0.0, 0.0, 0.0, 0.0));
            assert_eq!(related_metrics(5.0, 0.0, 5.0).3, 0.0);
        }

        #[test]
        fn parse_page_and_limit(
            page_s in text_from(&['0', '1', '9', '-', ' ', 'a'], 8),
            limit_s in text_from(&['0', '2', '5', '-', ' ', 'a', '.'], 8),
            default in 1..200i64,
            max in 1..200i64,
        ) {
            let mut params: HashMap<String, String> = HashMap::new();
            params.insert("page".to_string(), page_s.clone());
            params.insert("limit".to_string(), limit_s.clone());
            let expected_page = page_s.parse::<i64>().ok().filter(|p| *p > 0).unwrap_or(1);
            assert_eq!(parse_page(&params), expected_page);
            let expected_limit = limit_s.parse::<i64>().ok().filter(|n| *n > 0).unwrap_or(default).min(max);
            assert_eq!(parse_limit(&params, default, max), expected_limit);
            assert_eq!(parse_page(&HashMap::new()), 1);
            assert_eq!(parse_limit(&HashMap::new(), default, max), default.min(max));
        }

        #[test]
        fn payload_helpers_and_final_rating(
            strs in prop::collection::vec(word(), 0..5),
            nums in prop::collection::vec(-1000..1000i64, 0..5),
            rating_idx in 0..6usize,
            post_idx in 0..6usize,
        ) {
            let ratings = ["safe", "S", "questionable", "e", "bogus", ""];
            let req = ratings[rating_idx];
            let post = ratings[post_idx];
            let got = final_rating(Some(req), post);
            assert!(["safe", "questionable", "explicit"].contains(&got.as_str()));
            let expected = crate::search::normalize_rating(req)
                .or_else(|| crate::search::normalize_rating(post))
                .unwrap_or("safe");
            assert_eq!(got, expected);
            // payload_str_list: present array -> string elements only; else None
            let mixed = json!([strs.first().cloned().unwrap_or_default(), 42, true, null]);
            let with_strs: Vec<Value> = strs.iter().map(|s| json!(s)).collect();
            if !strs.is_empty() {
                assert_eq!(payload_str_list(&json!({"k": with_strs}), "k"), Some(strs.clone()));
            }
            assert_eq!(payload_str_list(&mixed, "k"), None);
            assert_eq!(payload_str_list(&json!({"k": mixed}), "k"), Some(vec![mixed[0].as_str().unwrap().to_string()]));
            assert_eq!(payload_str_list(&json!({"k": "notarray"}), "k"), None);
            // payload_int_list: integer elements cast to i32, others dropped
            let arr: Vec<Value> = nums.iter().map(|n| json!(n)).chain([json!("s"), json!(1.5), json!(true)]).collect();
            assert_eq!(payload_int_list(&json!({"k": arr}), "k"), nums.iter().map(|n| *n as i32).collect::<Vec<_>>());
            assert!(payload_int_list(&json!({}), "k").is_empty());
            // payload_bool / payload_str
            assert!(payload_bool(&json!({"k": true}), "k"));
            assert!(!payload_bool(&json!({"k": "true"}), "k"));
            assert!(!payload_bool(&json!({}), "k"));
            assert_eq!(payload_str(&json!({"k": "v"}), "k"), Some("v"));
            assert_eq!(payload_str(&json!({"k": 1}), "k"), None);
        }

        #[test]
        fn ext_suffix_rules(
            stem in word(),
            ext in text_from(&['p', 'n', 'g', '1', '-', '_', 'é'], 10),
            has_path in any::<bool>(),
        ) {
            let with_ext = format!("{}.{}", stem, ext);
            let target = if has_path { format!("a/b/{}", with_ext) } else { with_ext.clone() };
            let expected = if !ext.is_empty() && ext.len() <= 8 && ext.chars().all(|c| c.is_ascii_alphanumeric()) {
                format!(".{}", ext.to_lowercase())
            } else {
                ".bin".to_string()
            };
            assert_eq!(ext_suffix(&target), expected.clone());
            assert!(expected.starts_with('.') && !expected.contains('/'));
            assert_eq!(ext_suffix("https://x/y"), ".bin");
            assert_eq!(ext_suffix("a/b/pic.PNG"), ".png");
            assert_eq!(ext_suffix("noext"), ".bin");
        }

        #[test]
        fn distinct_stub_routes_register_without_conflict(count in 0..24usize) {
            use axum::routing::get;
            let mut router: axum::Router<Arc<AppState>> = axum::Router::new();
            for i in 0..count {
                router = router.route(&format!("/stub{}.json", i), get(danbooru_empty_stub));
            }
            // Reaching here means axum accepted distinct paths; also verify generated
            // paths are indeed distinct strings.
            let paths: HashSet<String> = (0..count).map(|i| format!("/stub{}.json", i)).collect();
            assert_eq!(paths.len(), count);
            let _ = router;
        }
    }
}
