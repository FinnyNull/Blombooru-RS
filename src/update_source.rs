//! Update-post flows (P3): `POST /api/media/{id}/update-file-finalize`
//! (chunked replacement file) and `PATCH /api/media/{id}/update-from-source`
//! (metadata/file/album updates from URL or staged upload-session item).
//! Semantics mirror upstream `routes/media/update_source.py`. One deliberate
//! deviation: all validations (date, staged resolution, download, hash
//! checks) run before any disk/DB mutation, so failures never leave disk
//! and DB diverged the way upstream's mid-flow disk ops can.

use crate::api::{fetch_media_by_id, pool};
use crate::maintenance::{
    phash_for_file, run_ffmpeg_transcode, transcode_required, transcode_target_ext,
};
use crate::media as media_helpers;
use crate::uploads::{
    assemble_chunks, chunk_root, ensure_album_path, fetch_implications, load_meta, read_chunk_meta,
    session_dir, valid_chunk_id,
};
use crate::url_import::download_url_to_temp;
use crate::write::{
    build_detail_json, escalate, invalidate_all, probe_image, probe_video, recount_tags, sniff_type,
};
use crate::AppState;
use axum::extract::{Multipart, Path as AxumPath, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use chrono::{DateTime, Utc};
use serde_json::{json, Value};
use sqlx::PgPool;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;

fn err(status: StatusCode, detail: &str) -> Response {
    (status, Json(json!({"detail": detail}))).into_response()
}

async fn admin(
    state: &Arc<AppState>,
    headers: &HeaderMap,
    params: &HashMap<String, String>,
) -> Result<String, Response> {
    crate::write::require_write_admin(state, headers, params).await
}

fn rel_slashes(p: &str) -> String {
    p.replace('\\', "/")
}

pub(crate) fn parse_explicit_date(s: &str) -> Option<DateTime<Utc>> {
    let s = s.trim();
    if s.is_empty() {
        return None;
    }
    // Upstream parse_explicit_custom_date: broad format coverage
    // (ISO incl. `YYYY-MM-DDTHH:MM`, space datetimes, timezone forms,
    // compact digit dates and epoch strings) without auto-detection
    // bounds, but zero dates and partial dates are rejected.
    crate::sidecar_parsers::parse_explicit_datetime_str(s)
}

fn delete_stripped_cache(base: &Path, old_hash: Option<&str>) {
    let Some(hash) = old_hash.filter(|h| !h.is_empty()) else {
        return;
    };
    let dir = base.join("media/cache/stripped");
    if let Ok(entries) = std::fs::read_dir(&dir) {
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            if name.contains(hash) {
                let _ = std::fs::remove_file(entry.path());
            }
        }
    }
}

struct Processed {
    transcoded_rel: Option<String>,
    thumbnail_rel: Option<String>,
    file_type: String,
    mime_type: Option<String>,
    file_size: i64,
    width: Option<i32>,
    height: Option<i32>,
    duration: Option<f64>,
    phash: Option<String>,
}

/// Process a newly placed file at `target_path` (already moved into the
/// originals tree): transcode if required, generate thumbnail from
/// transcoded-or-original, collect dims/phash. Deletes the old thumbnail
/// file when `old_thumb_rel` is given.
async fn process_replacement(
    base: &Path,
    target_path: &Path,
    old_thumb_rel: Option<&str>,
) -> Processed {
    let original_dir = base.join("media/original");
    let (file_type, mime_type) = sniff_type(target_path);
    let file_size = std::fs::metadata(target_path)
        .map(|m| m.len() as i64)
        .unwrap_or(0);

    let mut transcoded_rel: Option<String> = None;
    if transcode_required(target_path).await == Some(true) {
        let ext = transcode_target_ext(target_path);
        let actual_rel = target_path
            .strip_prefix(&original_dir)
            .map(|p| p.to_string_lossy().replace('\\', "/"))
            .unwrap_or_else(|_| {
                target_path
                    .file_name()
                    .map(|s| s.to_string_lossy().into_owned())
                    .unwrap_or_default()
            });
        let dest_rel = format!("media/transcoded/{}{}", actual_rel, ext);
        let dest = base.join(&dest_rel);
        if run_ffmpeg_transcode(target_path, &dest, file_type != "video").await {
            transcoded_rel = Some(dest_rel);
        }
    }

    if let Some(old) = old_thumb_rel {
        if !old.is_empty() {
            let _ = tokio::fs::remove_file(base.join(rel_slashes(old))).await;
        }
    }
    let thumb_src = transcoded_rel
        .as_ref()
        .map(|r| base.join(rel_slashes(r)))
        .filter(|p| p.is_file())
        .unwrap_or_else(|| target_path.to_path_buf());
    let stem = target_path
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| "thumb".into());
    let thumb_path = base.join("media/thumbnails").join(format!("{}.webp", stem));
    let _ = tokio::fs::create_dir_all(thumb_path.parent().unwrap()).await;
    let (width, height, duration, thumb_ok) = if file_type == "video" {
        probe_video(&thumb_src, &thumb_path).await
    } else {
        let (sp, tp) = (thumb_src.clone(), thumb_path.clone());
        match tokio::task::spawn_blocking(move || probe_image(&sp, &tp)).await {
            Ok((w, h, ok)) => (w, h, None, ok),
            Err(_) => (None, None, None, false),
        }
    };
    let thumbnail_rel = if thumb_ok && thumb_path.is_file() {
        Some(format!(
            "media/thumbnails/{}.webp",
            thumb_path.file_stem().unwrap_or_default().to_string_lossy()
        ))
    } else {
        None
    };
    let phash_src = if file_type == "video" && thumbnail_rel.is_some() {
        thumb_path.clone()
    } else {
        thumb_src.clone()
    };
    let phash = if ["image", "gif", "video"].contains(&file_type.as_str()) {
        tokio::task::spawn_blocking(move || phash_for_file(&phash_src))
            .await
            .unwrap_or(None)
    } else {
        None
    };
    Processed {
        transcoded_rel,
        thumbnail_rel,
        file_type,
        mime_type: Some(mime_type),
        file_size,
        width,
        height,
        duration,
        phash,
    }
}

/// Earliest embedded image date (upstream `extract_image_embedded_dates`):
/// EXIF DateTimeOriginal/DateTimeDigitized/DateTime with companion
/// timezone offsets (any container: JPEG APP1, PNG eXIf, WebP EXIF,
/// bare TIFF, AVIF/HEIF Exif items, JPEG XL Exif boxes), plus embedded
/// XMP created/modified dates (PNG text chunk, JPEG APP1 main/Extended
/// XMP, WebP `XMP ` chunk, AVIF/JXL metadata, GIF XMP application
/// extension). Bounds apply via candidate parsing.
fn extract_image_embedded_date(path: &Path) -> Option<DateTime<Utc>> {
    let mut candidates: Vec<DateTime<Utc>> = Vec::new();
    let tags = crate::batch_share::embedded_exif_tags(path);
    if let Some(dt) = crate::sidecar_parsers::exif_date_from_tags(&tags) {
        candidates.push(dt);
    }
    for packet in crate::batch_share::embedded_xmp_packets(path) {
        let text = String::from_utf8_lossy(&packet).into_owned();
        if let Some(dt) = crate::sidecar_parsers::xmp_earliest_date_from_text(&text) {
            candidates.push(dt);
        }
    }
    candidates.into_iter().min()
}

/// Bounded parse for automatic container dates (upstream
/// `extract_video_container_date` feeds `creation_time` through
/// `parse_candidate_datetime`): rejects pre-1970, the 1970 and 1904
/// epoch zeros, and dates more than 24h in the future.
fn parse_container_date(s: &str) -> Option<DateTime<Utc>> {
    crate::uploads::parse_candidate_ts(s)
}

pub(crate) async fn extract_embedded_date(path: &Path) -> Option<DateTime<Utc>> {
    let ext = path
        .extension()
        .map(|e| e.to_string_lossy().to_lowercase())
        .unwrap_or_default();
    if ["mp4", "m4v", "webm", "mov", "mkv", "avi"].contains(&ext.as_str()) {
        if let Ok(out) = tokio::process::Command::new("ffprobe")
            .args(["-v", "quiet", "-print_format", "json", "-show_format"])
            .arg(path)
            .output()
            .await
        {
            if let Ok(v) = serde_json::from_slice::<Value>(&out.stdout) {
                if let Some(ct) = v
                    .get("format")
                    .and_then(|f| f.get("tags"))
                    .and_then(|t| t.get("creation_time"))
                    .and_then(Value::as_str)
                {
                    return parse_container_date(ct);
                }
            }
        }
        return None;
    }
    tokio::task::spawn_blocking({
        let p = path.to_path_buf();
        move || extract_image_embedded_date(&p)
    })
    .await
    .ok()
    .flatten()
}

// ---------------------------------------------------------------------------
// POST /api/media/{id}/update-file-finalize
// ---------------------------------------------------------------------------

pub async fn update_file_finalize(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    AxumPath(media_id): AxumPath<i32>,
    Query(params): Query<std::collections::HashMap<String, String>>,
    mut multipart: Multipart,
) -> Response {
    if let Err(r) = admin(&state, &headers, &params).await {
        return r;
    }
    let pool = match pool(&state).await {
        Ok(p) => p,
        Err(r) => return r,
    };
    let mut fields: HashMap<String, String> = HashMap::new();
    while let Ok(Some(field)) = multipart.next_field().await {
        let name = field.name().map(|s| s.to_string());
        if let Some(name) = name {
            if let Ok(t) = field.text().await {
                fields.insert(name, t);
            }
        }
    }
    let upload_id = fields.get("upload_id").cloned().unwrap_or_default();
    if !valid_chunk_id(&upload_id) {
        return err(StatusCode::BAD_REQUEST, "Invalid upload_id");
    }
    let Some(media) = fetch_media_by_id(&pool, media_id).await else {
        return err(StatusCode::NOT_FOUND, "Media not found");
    };
    let base = state.settings.read().await.base_dir.clone();
    let dir = chunk_root(&base, false).join(&upload_id);
    if !dir.is_dir() {
        return err(
            StatusCode::BAD_REQUEST,
            "No chunks found for this upload_id",
        );
    }
    let (meta_filename, total_chunks) = match read_chunk_meta(&dir) {
        Ok(v) => v,
        Err(d) => return err(StatusCode::BAD_REQUEST, &d),
    };
    for i in 0..total_chunks {
        if !dir.join(format!("chunk_{}", i)).is_file() {
            return err(StatusCode::BAD_REQUEST, &format!("Missing chunk {}", i));
        }
    }
    let update_filename = matches!(
        fields.get("update_filename").map(|s| s.as_str()),
        Some("true") | Some("True") | Some("1") | Some("TRUE")
    );
    let update_custom_date = matches!(
        fields.get("update_custom_date").map(|s| s.as_str()),
        Some("true") | Some("True") | Some("1") | Some("TRUE")
    );

    // Everything below mirrors upstream's try block: failures remove the
    // chunk dir and return 500 (except the deliberate 409s).
    let fail500 = |detail: &str| {
        let _ = std::fs::remove_dir_all(&dir);
        err(StatusCode::INTERNAL_SERVER_ERROR, detail)
    };
    let assembled = dir.join("assembled_file");
    {
        let mut out = match std::fs::File::create(&assembled) {
            Ok(f) => f,
            Err(_) => return fail500("File update failed"),
        };
        if assemble_chunks(&dir, total_chunks, &mut out).is_err() {
            return fail500("File update failed");
        }
    }
    let new_hash = match media_helpers::hash_file_md5(&assembled) {
        Ok(h) => h,
        Err(_) => return fail500("File update failed"),
    };
    if media.hash.as_deref() == Some(new_hash.as_str()) {
        let _ = std::fs::remove_dir_all(&dir);
        return err(
            StatusCode::CONFLICT,
            "The replacement file is identical to the current file",
        );
    }
    let dup: Option<(i32, String)> =
        sqlx::query_as("SELECT id, filename FROM blombooru_media WHERE hash = $1 AND id <> $2")
            .bind(&new_hash)
            .bind(media_id)
            .fetch_optional(&pool)
            .await
            .ok()
            .flatten();
    if let Some((_, dup_name)) = dup {
        let _ = std::fs::remove_dir_all(&dir);
        return err(
            StatusCode::CONFLICT,
            &format!("Media already exists (duplicate of {})", dup_name),
        );
    }

    let original_dir = base.join("media/original");
    let sanitized = media_helpers::sanitize_filename(&meta_filename, "file");
    let target_filename: String = if update_filename {
        if sanitized == media.filename {
            media.filename.clone()
        } else {
            media_helpers::get_unique_filename(&original_dir, &sanitized)
        }
    } else {
        let new_suffix = Path::new(&sanitized)
            .extension()
            .map(|e| format!(".{}", e.to_string_lossy().to_lowercase()))
            .unwrap_or_default();
        let old_suffix = Path::new(&media.filename)
            .extension()
            .map(|e| format!(".{}", e.to_string_lossy().to_lowercase()))
            .unwrap_or_default();
        if !new_suffix.is_empty() && new_suffix != old_suffix {
            let stem = Path::new(&media.filename)
                .file_stem()
                .map(|s| s.to_string_lossy().into_owned())
                .unwrap_or_default();
            media_helpers::get_unique_filename(&original_dir, &format!("{}{}", stem, new_suffix))
        } else {
            media.filename.clone()
        }
    };
    let target_path = original_dir.join(&target_filename);
    if target_path
        .canonicalize()
        .ok()
        .and_then(|c| c.parent().map(|p| p.to_path_buf()))
        .map(|p| {
            !p.starts_with(
                std::fs::canonicalize(&original_dir).unwrap_or_else(|_| original_dir.clone()),
            )
        })
        .unwrap_or(false)
    {
        let _ = std::fs::remove_dir_all(&dir);
        return err(StatusCode::BAD_REQUEST, "Invalid target filename");
    }

    let old_path = base.join(rel_slashes(&media.path));
    let old_exists = old_path.is_file();
    if old_exists {
        delete_stripped_cache(&base, media.hash.as_deref());
    }
    if old_exists {
        let _ = std::fs::remove_file(&old_path);
    }
    if let Some(tp) = &media.transcoded_path {
        let _ = std::fs::remove_file(base.join(rel_slashes(tp)));
    }
    if std::fs::rename(&assembled, &target_path).is_err()
        && std::fs::copy(&assembled, &target_path).map(|_| ()).is_err()
    {
        return fail500("File update failed");
    }
    let _ = std::fs::remove_dir_all(&dir);

    let rel_path = target_path
        .strip_prefix(&base)
        .map(|p| p.to_string_lossy().replace('\\', "/"))
        .unwrap_or_else(|_| format!("media/original/{}", target_filename));
    let processed = process_replacement(&base, &target_path, media.thumbnail_path.as_deref()).await;

    let mut custom_date = media.custom_date;
    if update_custom_date {
        if let Some(dt) = extract_embedded_date(&target_path).await {
            custom_date = Some(dt);
        }
    }

    if sqlx::query(
        "UPDATE blombooru_media SET filename = $1, path = $2, hash = $3, phash = $4, \
         transcoded_path = $5, thumbnail_path = $6, file_type = $7::filetypeenum, mime_type = $8, \
         file_size = $9, width = $10, height = $11, duration = $12, custom_date = $13 WHERE id = $14",
    )
    .bind(&target_filename)
    .bind(&rel_path)
    .bind(&new_hash)
    .bind(&processed.phash)
    .bind(&processed.transcoded_rel)
    .bind(&processed.thumbnail_rel)
    .bind(&processed.file_type)
    .bind(&processed.mime_type)
    .bind(processed.file_size)
    .bind(processed.width)
    .bind(processed.height)
    .bind(processed.duration)
    .bind(custom_date)
    .bind(media_id)
    .execute(&pool)
    .await
    .is_err()
    {
        return err(StatusCode::INTERNAL_SERVER_ERROR, "File update failed");
    }
    invalidate_all(&state).await;
    match build_detail_json(&pool, media_id).await {
        Some(v) => Json(v).into_response(),
        None => err(StatusCode::INTERNAL_SERVER_ERROR, "File update failed"),
    }
}

// ---------------------------------------------------------------------------
// Tag application (merge / replace with implication bookkeeping)
// ---------------------------------------------------------------------------

async fn resolve_tag_id(
    pool: &PgPool,
    name_lower: &str,
    category_hint: Option<&str>,
    by_name: &mut HashMap<String, i32>,
    alias_map: &HashMap<String, i32>,
) -> Option<i32> {
    if let Some(id) = by_name
        .get(name_lower)
        .copied()
        .or_else(|| alias_map.get(name_lower).copied())
    {
        return Some(id);
    }
    let cat = category_hint
        .filter(|c| ["general", "artist", "character", "copyright", "meta"].contains(c))
        .unwrap_or("general");
    let _ = sqlx::query(
        "INSERT INTO blombooru_tags (name, category, post_count) VALUES ($1, $2::tagcategoryenum, 0) ON CONFLICT (name) DO NOTHING",
    )
    .bind(name_lower)
    .bind(cat)
    .execute(pool)
    .await;
    let id: Option<i32> = sqlx::query_scalar("SELECT id FROM blombooru_tags WHERE name = $1")
        .bind(name_lower)
        .fetch_optional(pool)
        .await
        .ok()
        .flatten();
    if let Some(i) = id {
        by_name.insert(name_lower.to_string(), i);
    }
    id
}

/// Applies a tag set to a media row. Returns (affected_ids, newly_added_ids).
async fn apply_media_tags(
    pool: &PgPool,
    media_id: i32,
    incoming_names: &[String],
    hints: &HashMap<String, String>,
    merge: bool,
) -> (Vec<i32>, Vec<i32>) {
    let mut by_name: HashMap<String, i32> =
        sqlx::query_as::<_, (String, i32)>("SELECT name, id FROM blombooru_tags")
            .fetch_all(pool)
            .await
            .unwrap_or_default()
            .into_iter()
            .collect();
    let alias_map: HashMap<String, i32> = sqlx::query_as::<_, (String, i32)>(
        "SELECT alias_name, target_tag_id FROM blombooru_tag_aliases",
    )
    .fetch_all(pool)
    .await
    .unwrap_or_default()
    .into_iter()
    .collect();
    let old_links: Vec<(i32, bool, Option<Value>)> = sqlx::query_as(
        "SELECT tag_id, implied, implied_by FROM blombooru_media_tags WHERE media_id = $1",
    )
    .bind(media_id)
    .fetch_all(pool)
    .await
    .unwrap_or_default();
    let old_all: HashSet<i32> = old_links.iter().map(|(id, _, _)| *id).collect();
    let old_direct: HashSet<i32> = old_links
        .iter()
        .filter(|(_, imp, _)| !imp)
        .map(|(id, _, _)| *id)
        .collect();
    let old_implied_groups: HashMap<i32, Vec<Value>> = old_links
        .iter()
        .filter(|(_, imp, _)| *imp)
        .map(|(id, _, by)| {
            (
                *id,
                by.clone()
                    .and_then(|v| v.as_array().cloned())
                    .unwrap_or_default(),
            )
        })
        .collect();

    let mut incoming_ids: Vec<i32> = Vec::new();
    for name in incoming_names {
        let n = name.trim().to_lowercase();
        if n.is_empty() {
            continue;
        }
        if let Some(tid) = resolve_tag_id(
            pool,
            &n,
            hints.get(&n).map(|s| s.as_str()),
            &mut by_name,
            &alias_map,
        )
        .await
        {
            if !incoming_ids.contains(&tid) {
                incoming_ids.push(tid);
            }
        }
    }
    let direct_final: HashSet<i32> = if merge {
        old_direct
            .union(&incoming_ids.iter().copied().collect::<HashSet<_>>())
            .copied()
            .collect()
    } else {
        incoming_ids.iter().copied().collect()
    };
    let seed_ids: HashSet<i32> = if merge && !old_links.is_empty() {
        incoming_ids
            .iter()
            .copied()
            .filter(|id| !old_direct.contains(id))
            .collect()
    } else {
        direct_final.clone()
    };

    // Implication expansion from seeds.
    let implications = fetch_implications(pool).await;
    let mut implied_map: HashMap<i32, Vec<Value>> = HashMap::new();
    {
        let mut present: HashSet<i32> = direct_final.clone();
        for _ in 0..10 {
            let mut added = false;
            for (targets, implied_ids) in &implications {
                let seed_ok = if merge && !old_links.is_empty() {
                    // expansion seeded only from newly-added explicit tags,
                    // but chained implications may build on implied additions
                    targets.iter().all(|t| {
                        seed_ids.contains(t)
                            || present.contains(t) && implied_map.contains_key(t)
                            || (seed_ids.contains(t))
                    }) && targets
                        .iter()
                        .any(|t| seed_ids.contains(t) || implied_map.contains_key(t))
                } else {
                    targets.iter().all(|t| present.contains(t))
                };
                if !seed_ok {
                    continue;
                }
                for iid in implied_ids {
                    let mut group = targets.clone();
                    group.sort_unstable();
                    let entry = implied_map.entry(*iid).or_default();
                    let gv = json!(group);
                    if !entry.contains(&gv) {
                        entry.push(gv);
                    }
                    if present.insert(*iid) {
                        added = true;
                    }
                }
            }
            if !added {
                break;
            }
        }
    }

    // Final link set: direct + implied (merge preserves old implied groups).
    let mut final_links: HashMap<i32, (bool, Value)> = HashMap::new();
    for tid in &direct_final {
        final_links.insert(*tid, (false, Value::Null));
    }
    for (iid, groups) in &implied_map {
        if direct_final.contains(iid) {
            continue;
        }
        let mut merged_groups: Vec<Value> = groups.clone();
        if merge {
            if let Some(old) = old_implied_groups.get(iid) {
                for g in old {
                    if !merged_groups.contains(g) {
                        merged_groups.push(g.clone());
                    }
                }
            }
        }
        final_links.insert(*iid, (true, json!(merged_groups)));
    }
    if merge {
        // Previously-implied tags still linked keep their groups even if
        // the recomputed expansion no longer fires for them.
        for (iid, old_groups) in &old_implied_groups {
            if final_links.contains_key(iid) && !direct_final.contains(iid) {
                final_links
                    .entry(*iid)
                    .or_insert_with(|| (true, json!(old_groups)));
            }
        }
    }

    let affected: HashSet<i32> = old_all
        .union(&final_links.keys().copied().collect::<HashSet<_>>())
        .copied()
        .collect();
    let newly_added: Vec<i32> = incoming_ids
        .iter()
        .copied()
        .filter(|id| !old_all.contains(id))
        .collect();

    let mut tx = match pool.begin().await {
        Ok(t) => t,
        Err(_) => return (affected.into_iter().collect(), newly_added),
    };
    let _ = sqlx::query("DELETE FROM blombooru_media_tags WHERE media_id = $1")
        .bind(media_id)
        .execute(&mut *tx)
        .await;
    for (tid, (imp, by)) in &final_links {
        let _ = sqlx::query("INSERT INTO blombooru_media_tags (media_id, tag_id, implied, implied_by) VALUES ($1,$2,$3,$4) ON CONFLICT DO NOTHING")
            .bind(media_id)
            .bind(tid)
            .bind(imp)
            .bind(by)
            .execute(&mut *tx)
            .await;
    }
    let _ = tx.commit().await;
    (affected.into_iter().collect(), newly_added)
}

// ---------------------------------------------------------------------------
// PATCH /api/media/{id}/update-from-source
// ---------------------------------------------------------------------------

pub async fn update_from_source(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    AxumPath(media_id): AxumPath<i32>,
    Query(params): Query<std::collections::HashMap<String, String>>,
    Json(payload): Json<Value>,
) -> Response {
    if let Err(r) = admin(&state, &headers, &params).await {
        return r;
    }
    let pool = match pool(&state).await {
        Ok(p) => p,
        Err(r) => return r,
    };
    let Some(media) = fetch_media_by_id(&pool, media_id).await else {
        return err(StatusCode::NOT_FOUND, "Media not found");
    };
    let base = state.settings.read().await.base_dir.clone();
    let flag = |k: &str| payload.get(k).and_then(Value::as_bool).unwrap_or(false);

    // --- Validation phase (before any mutation) ---
    let mut validated_custom_date: Option<DateTime<Utc>> = None;
    if flag("update_custom_date") {
        let raw = payload
            .get("custom_date")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim();
        if raw.is_empty() {
            return err(
                StatusCode::UNPROCESSABLE_ENTITY,
                "custom_date is required when update_custom_date is true",
            );
        }
        match parse_explicit_date(raw) {
            Some(dt) => validated_custom_date = Some(dt),
            None => {
                return err(
                    StatusCode::UNPROCESSABLE_ENTITY,
                    "Invalid custom_date format",
                )
            }
        }
    }

    // Resolve replacement file (staged copy or download) + hash checks.
    let mut temp_source: Option<PathBuf> = None;
    let mut new_hash: Option<String> = None;
    if flag("update_file") {
        let staged = payload.get("staged_file").filter(|v| !v.is_null()).cloned();
        let file_url = payload
            .get("file_url")
            .and_then(Value::as_str)
            .filter(|s| !s.trim().is_empty())
            .map(|s| s.to_string());
        if staged.is_none() && file_url.is_none() {
            return err(
                StatusCode::BAD_REQUEST,
                "file_url or staged_file is required when update_file is true",
            );
        }
        let resolved: PathBuf = if let Some(st) = &staged {
            let sid = st.get("session_id").and_then(Value::as_str).unwrap_or("");
            let iid = st.get("item_id").and_then(Value::as_str).unwrap_or("");
            let sdir = session_dir(&base, sid);
            if !sdir.is_dir() {
                return err(StatusCode::NOT_FOUND, "Upload session not found or expired");
            }
            let Some(meta) = load_meta(&base, sid) else {
                return err(StatusCode::NOT_FOUND, "Upload session not found or expired");
            };
            let Some(item) = meta
                .get("items")
                .and_then(Value::as_object)
                .and_then(|o| o.get(iid))
            else {
                return err(StatusCode::NOT_FOUND, "Staged item not found");
            };
            let src: PathBuf = if let Some(sp) = item.get("source_path").and_then(Value::as_str) {
                PathBuf::from(sp)
            } else if let Some(sn) = item.get("staged_filename").and_then(Value::as_str) {
                sdir.join("raw").join(sn)
            } else {
                return err(StatusCode::NOT_FOUND, "Staged file not found");
            };
            if !src.is_file() {
                return err(StatusCode::NOT_FOUND, "Staged file not found");
            }
            // Copy to temp (staged originals are never modified).
            let suffix = src
                .extension()
                .map(|e| format!(".{}", e.to_string_lossy()))
                .unwrap_or_default();
            let tmp = std::env::temp_dir().join(format!(
                "blombooru-staged-{}-{}{}",
                std::process::id(),
                chrono::Utc::now().timestamp_millis(),
                suffix
            ));
            match std::fs::copy(&src, &tmp) {
                Ok(_) => tmp,
                Err(_) => return err(StatusCode::NOT_FOUND, "Staged file not found"),
            }
        } else {
            let url_str = file_url.unwrap();
            let proxy = state.settings.read().await.booru_proxy_url();
            let ua = crate::url_import::user_agent_for_url(&pool, &url_str).await;
            let suffix = {
                let path_part = url_str.split('?').next().unwrap_or(&url_str);
                match path_part.rsplit_once('.') {
                    Some((_, e))
                        if e.len() <= 8 && e.chars().all(|c| c.is_ascii_alphanumeric()) =>
                    {
                        format!(".{}", e.to_lowercase())
                    }
                    _ => ".bin".to_string(),
                }
            };
            match download_url_to_temp(proxy.as_deref(), &url_str, &ua, &suffix).await {
                Ok(p) => p,
                Err(e) => {
                    return (e.status, Json(json!({"detail": e.detail}))).into_response();
                }
            }
        };
        let h = match media_helpers::hash_file_md5(&resolved) {
            Ok(h) => h,
            Err(_) => {
                let _ = std::fs::remove_file(&resolved);
                return err(
                    StatusCode::BAD_GATEWAY,
                    "admin.media_management.url_import.error_connection",
                );
            }
        };
        if media.hash.as_deref() == Some(h.as_str()) {
            let _ = std::fs::remove_file(&resolved);
            return err(
                StatusCode::CONFLICT,
                "The replacement file is identical to the current file",
            );
        }
        let dup: Option<(i32, String)> =
            sqlx::query_as("SELECT id, filename FROM blombooru_media WHERE hash = $1 AND id <> $2")
                .bind(&h)
                .bind(media_id)
                .fetch_optional(&pool)
                .await
                .ok()
                .flatten();
        if let Some((_, dup_name)) = dup {
            let _ = std::fs::remove_file(&resolved);
            return err(
                StatusCode::CONFLICT,
                &format!("Media already exists (duplicate of {})", dup_name),
            );
        }
        new_hash = Some(h);
        temp_source = Some(resolved);
    }

    // --- Current mutable state (mirrors the DB row) ---
    let original_dir = base.join("media/original");
    let mut cur_filename = media.filename.clone();
    let mut cur_path_rel = rel_slashes(&media.path);
    let mut cur_transcoded: Option<String> = media.transcoded_path.clone();
    let mut cur_thumb: Option<String> = media.thumbnail_path.clone();
    let mut cur_hash: Option<String> = media.hash.clone();
    let mut cur_phash: Option<String> = media.phash.clone();
    let mut cur_file_type = media.file_type.clone();
    let mut cur_mime: Option<String> = media.mime_type.clone();
    let mut cur_size: Option<i64> = media.file_size;
    let mut cur_w: Option<i32> = media.width;
    let mut cur_h: Option<i32> = media.height;
    let mut cur_dur: Option<f64> = media.duration;
    let mut cur_rating = media.rating.clone();
    let mut cur_source: Option<String> = media.source.clone();
    let mut cur_description: Option<String> = media.description.clone();
    let mut cur_enlarged = media.description_enlarged.unwrap_or(false);
    let mut cur_custom_date: Option<DateTime<Utc>> = media.custom_date;

    // Filename rename (disk).
    let mut filename_changed = false;
    if flag("update_filename") {
        if let Some(raw_name) = payload
            .get("filename")
            .and_then(Value::as_str)
            .filter(|s| !s.trim().is_empty())
        {
            let sanitized = media_helpers::sanitize_filename(raw_name, "file");
            if sanitized != cur_filename {
                let new_unique = media_helpers::get_unique_filename(&original_dir, &sanitized);
                let old_path = base.join(rel_slashes(&cur_path_rel));
                let new_path = original_dir.join(&new_unique);
                if old_path.is_file() {
                    let _ = std::fs::rename(&old_path, &new_path);
                }
                // Transcode follow-up by requirement on the new path.
                match transcode_required(&new_path).await {
                    Some(true) => {
                        let ext = transcode_target_ext(&new_path);
                        let actual_rel = new_path
                            .strip_prefix(&original_dir)
                            .map(|p| p.to_string_lossy().replace('\\', "/"))
                            .unwrap_or_else(|_| new_unique.clone());
                        let new_trans_rel = format!("media/transcoded/{}{}", actual_rel, ext);
                        let old_trans_abs =
                            cur_transcoded.as_ref().map(|t| base.join(rel_slashes(t)));
                        let mut handled = false;
                        if let Some(old_abs) = &old_trans_abs {
                            if old_abs.is_file() {
                                delete_stripped_cache(&base, cur_hash.as_deref());
                                if let Some(parent) = base.join(&new_trans_rel).parent() {
                                    let _ = std::fs::create_dir_all(parent);
                                }
                                if std::fs::rename(old_abs, base.join(&new_trans_rel)).is_ok() {
                                    cur_transcoded = Some(new_trans_rel.clone());
                                    handled = true;
                                }
                            }
                        }
                        if !handled {
                            let dest = base.join(&new_trans_rel);
                            let is_image = cur_file_type != "video";
                            if run_ffmpeg_transcode(&new_path, &dest, is_image).await {
                                cur_transcoded = Some(new_trans_rel);
                            } else {
                                cur_transcoded = None;
                            }
                        }
                    }
                    Some(false) => {
                        delete_stripped_cache(&base, cur_hash.as_deref());
                        if let Some(tp) = &cur_transcoded {
                            let _ = std::fs::remove_file(base.join(rel_slashes(tp)));
                        }
                        cur_transcoded = None;
                    }
                    None => {
                        // Probe failed: leave transcoded_path untouched (upstream quirk).
                    }
                }
                // Thumbnail rename (suffix preserved); DB path updated regardless.
                if let Some(old_thumb) = cur_thumb.clone() {
                    let old_suffix = Path::new(&old_thumb)
                        .extension()
                        .map(|e| format!(".{}", e.to_string_lossy()))
                        .unwrap_or_else(|| ".webp".into());
                    let new_stem = Path::new(&new_unique)
                        .file_stem()
                        .map(|s| s.to_string_lossy().into_owned())
                        .unwrap_or_default();
                    let new_thumb_rel = format!("media/thumbnails/{}{}", new_stem, old_suffix);
                    let old_thumb_abs = base.join(rel_slashes(&old_thumb));
                    if old_thumb_abs.is_file() {
                        let _ = std::fs::rename(&old_thumb_abs, base.join(&new_thumb_rel));
                    }
                    cur_thumb = Some(new_thumb_rel);
                }
                cur_filename = new_unique;
                cur_path_rel = new_path
                    .strip_prefix(&base)
                    .map(|p| p.to_string_lossy().replace('\\', "/"))
                    .unwrap_or_else(|_| format!("media/original/{}", cur_filename));
                filename_changed = true;
            }
        }
    }

    // File replacement (disk), in place at the current path.
    let mut file_updated = false;
    if let Some(tmp_src) = &temp_source {
        let target_path = base.join(rel_slashes(&cur_path_rel));
        delete_stripped_cache(&base, cur_hash.as_deref());
        let _ = std::fs::remove_file(&target_path);
        if let Some(tp) = &cur_transcoded {
            let _ = std::fs::remove_file(base.join(rel_slashes(tp)));
        }
        let moved = std::fs::rename(tmp_src, &target_path).is_ok()
            || std::fs::copy(tmp_src, &target_path).map(|_| ()).is_ok();
        if !moved {
            return err(StatusCode::INTERNAL_SERVER_ERROR, "File replacement failed");
        }
        let processed = process_replacement(&base, &target_path, cur_thumb.as_deref()).await;
        cur_transcoded = processed.transcoded_rel;
        cur_thumb = processed.thumbnail_rel;
        cur_file_type = processed.file_type;
        cur_mime = processed.mime_type;
        cur_size = Some(processed.file_size);
        cur_w = processed.width;
        cur_h = processed.height;
        cur_dur = processed.duration;
        cur_phash = processed.phash;
        cur_hash = new_hash.clone();
        file_updated = true;
    }
    let _ = filename_changed;

    // Tags (DB).
    let mut affected_tag_ids: Vec<i32> = Vec::new();
    let mut newly_added_tags: Vec<i32> = Vec::new();
    if flag("update_tags") {
        if let Some(tags_val) = payload.get("tags").filter(|v| !v.is_null()) {
            let incoming: Vec<String> = match tags_val {
                Value::Array(arr) => arr
                    .iter()
                    .filter_map(|t| {
                        t.as_str().map(|s| s.to_string()).or_else(|| {
                            t.get("name").and_then(Value::as_str).map(|s| s.to_string())
                        })
                    })
                    .collect(),
                Value::String(s) => vec![s.clone()],
                _ => Vec::new(),
            };
            let hints: HashMap<String, String> = payload
                .get("category_hints")
                .and_then(Value::as_object)
                .map(|o| {
                    o.iter()
                        .filter_map(|(k, v)| {
                            v.as_str().map(|s| (k.trim().to_lowercase(), s.to_string()))
                        })
                        .collect()
                })
                .unwrap_or_default();
            let merge_tags = payload
                .get("merge_tags")
                .and_then(Value::as_bool)
                .unwrap_or(true);
            let (affected, newly) =
                apply_media_tags(&pool, media_id, &incoming, &hints, merge_tags).await;
            affected_tag_ids = affected;
            newly_added_tags = newly;
        }
    }

    // Rating + escalation.
    let raw_rating_truthy = payload
        .get("rating")
        .and_then(Value::as_str)
        .map(|s| !s.trim().is_empty())
        .unwrap_or(false);
    let mut rating_changed = false;
    if flag("update_rating") && raw_rating_truthy {
        if let Some(norm) = payload
            .get("rating")
            .and_then(Value::as_str)
            .and_then(crate::search::normalize_rating)
        {
            if norm != cur_rating {
                cur_rating = norm.to_string();
                rating_changed = true;
            }
        }
    }
    let explicit_rating_suppresses = flag("update_rating") && raw_rating_truthy;
    if !newly_added_tags.is_empty() && !explicit_rating_suppresses {
        let mut ratings: Vec<Option<String>> = Vec::new();
        for tid in &newly_added_tags {
            let r: Option<String> =
                sqlx::query_scalar("SELECT rating::text FROM blombooru_tags WHERE id = $1")
                    .bind(tid)
                    .fetch_optional(&pool)
                    .await
                    .ok()
                    .flatten()
                    .flatten();
            ratings.push(r);
        }
        let bumped = escalate(&cur_rating, &ratings);
        if bumped != cur_rating {
            cur_rating = bumped;
            rating_changed = true;
        }
    }

    if flag("update_source") {
        cur_source = payload
            .get("source")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(|s| s.to_string());
    }
    if flag("update_description") {
        cur_description = payload
            .get("description")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(|s| s.to_string());
        if cur_description.is_none() {
            cur_enlarged = false;
        }
    }
    if flag("update_custom_date") {
        cur_custom_date = validated_custom_date;
    }

    // Media row update.
    if sqlx::query(
        "UPDATE blombooru_media SET filename = $1, path = $2, hash = $3, phash = $4, \
         transcoded_path = $5, thumbnail_path = $6, file_type = $7::filetypeenum, mime_type = $8, \
         file_size = $9, width = $10, height = $11, duration = $12, rating = $13::ratingenum, \
         source = $14, description = $15, description_enlarged = $16, custom_date = $17 WHERE id = $18",
    )
    .bind(&cur_filename)
    .bind(&cur_path_rel)
    .bind(&cur_hash)
    .bind(&cur_phash)
    .bind(&cur_transcoded)
    .bind(&cur_thumb)
    .bind(&cur_file_type)
    .bind(&cur_mime)
    .bind(cur_size)
    .bind(cur_w)
    .bind(cur_h)
    .bind(cur_dur)
    .bind(&cur_rating)
    .bind(&cur_source)
    .bind(&cur_description)
    .bind(cur_enlarged)
    .bind(cur_custom_date)
    .bind(media_id)
    .execute(&pool)
    .await
    .is_err()
    {
        return err(StatusCode::INTERNAL_SERVER_ERROR, "File update failed");
    }

    // Albums (additive only).
    let mut album_ids_touched: Vec<i32> = Vec::new();
    if flag("update_albums") {
        let mut wanted: Vec<i32> = payload
            .get("album_ids")
            .and_then(Value::as_array)
            .map(|a| {
                a.iter()
                    .filter_map(Value::as_i64)
                    .map(|v| v as i32)
                    .collect()
            })
            .unwrap_or_default();
        if let Some(ap) = payload
            .get("album_path")
            .and_then(Value::as_str)
            .filter(|s| !s.trim().is_empty())
        {
            if let Some(leaf) = ensure_album_path(&pool, ap.trim()).await {
                if !wanted.contains(&leaf) {
                    wanted.push(leaf);
                }
            }
        }
        for aid in wanted {
            let exists: Option<(i32,)> =
                sqlx::query_as("SELECT id FROM blombooru_albums WHERE id = $1")
                    .bind(aid)
                    .fetch_optional(&pool)
                    .await
                    .ok()
                    .flatten();
            if exists.is_none() {
                continue;
            }
            let res = sqlx::query("INSERT INTO blombooru_album_media (album_id, media_id) VALUES ($1,$2) ON CONFLICT DO NOTHING")
                .bind(aid)
                .bind(media_id)
                .execute(&pool)
                .await;
            if let Ok(r) = res {
                if r.rows_affected() > 0 {
                    album_ids_touched.push(aid);
                }
            }
        }
    }
    let _ = rating_changed;
    let _ = file_updated;

    if !affected_tag_ids.is_empty() {
        recount_tags(&pool, &affected_tag_ids).await;
    }
    crate::tag_album_write::recalculate_all_album_metrics(&pool).await;
    invalidate_all(&state).await;
    match build_detail_json(&pool, media_id).await {
        Some(v) => Json(v).into_response(),
        None => err(StatusCode::NOT_FOUND, "Media not found"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn explicit_date_formats() {
        assert!(parse_explicit_date("2024-01-15").is_some());
        assert!(parse_explicit_date("20240115").is_some());
        assert!(parse_explicit_date("20240115123000").is_some());
        assert!(parse_explicit_date("1705320000").is_some());
        assert!(parse_explicit_date("1705320000000").is_some());
        assert!(parse_explicit_date("not-a-date").is_none());
        assert!(parse_explicit_date("").is_none());
        // Broader explicit forms: HH:MM (no seconds), space datetimes,
        // timezone forms, compact ISO, slash dates.
        assert_eq!(
            parse_explicit_date("2024-01-15T12:30").map(|d| d.to_rfc3339()),
            Some("2024-01-15T12:30:00+00:00".to_string())
        );
        assert!(parse_explicit_date("2024-01-15 12:30:45").is_some());
        assert!(parse_explicit_date("2024-01-15T12:30:45+05:30").is_some());
        assert!(parse_explicit_date("20240115T123045").is_some());
        assert!(parse_explicit_date("2024-01-15T12:30:45Z").is_some());
        assert!(parse_explicit_date("01/15/2024").is_some());
        assert!(parse_explicit_date("Sun May 18 10:14:22  2024").is_some());
        // Explicit dates carry no auto-detection bounds (upstream):
        // vintage and far-future explicit dates are accepted...
        use chrono::Datelike;
        assert_eq!(parse_explicit_date("1890-05-01").unwrap().year(), 1890);
        assert_eq!(parse_explicit_date("2090-01-01").unwrap().year(), 2090);
        // ...but zero dates and bare years are still rejected.
        assert!(parse_explicit_date("0000-00-00 00:00:00").is_none());
        assert!(parse_explicit_date("2024").is_none());
    }

    #[test]
    fn container_date_bounds() {
        // Automatic container picks are bounded like upstream
        // parse_candidate_datetime (ffprobe creation_time included).
        assert!(parse_container_date("2024-05-18T10:14:22.000000Z").is_some());
        assert!(parse_container_date("1904-01-01T00:00:00Z").is_none());
        assert!(parse_container_date("1970-01-01T00:00:00Z").is_none());
        assert!(parse_container_date("1969-12-31T23:59:59Z").is_none());
        assert!(parse_container_date("2099-01-01T00:00:00Z").is_none());
    }

    fn make_tiff_le(entries: &[(u16, u16, &[u8])]) -> Vec<u8> {
        let n = entries.len();
        let mut data_off = 8 + 2 + n * 12 + 4;
        let mut offsets: Vec<Option<u32>> = Vec::new();
        for (_, _, data) in entries {
            if data.len() <= 4 {
                offsets.push(None);
            } else {
                offsets.push(Some(data_off as u32));
                data_off += data.len();
            }
        }
        let mut out: Vec<u8> = Vec::new();
        out.extend_from_slice(b"II");
        out.extend_from_slice(&42u16.to_le_bytes());
        out.extend_from_slice(&8u32.to_le_bytes());
        out.extend_from_slice(&(n as u16).to_le_bytes());
        for (idx, (tag, typ, data)) in entries.iter().enumerate() {
            out.extend_from_slice(&tag.to_le_bytes());
            out.extend_from_slice(&typ.to_le_bytes());
            out.extend_from_slice(&(data.len() as u32).to_le_bytes());
            match offsets[idx] {
                None => {
                    out.extend_from_slice(data);
                    out.resize(out.len() + (4 - data.len()), 0);
                }
                Some(off) => out.extend_from_slice(&off.to_le_bytes()),
            }
        }
        out.extend_from_slice(&0u32.to_le_bytes());
        for (idx, (_, _, data)) in entries.iter().enumerate() {
            if offsets[idx].is_some() {
                out.extend_from_slice(data);
            }
        }
        out
    }

    fn tmp_bytes(name: &str, bytes: &[u8]) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "blombooru-embedded-date-test-{}-{}",
            std::process::id(),
            name.replace(['.', '/', '\\'], "_")
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join(name);
        std::fs::write(&path, bytes).unwrap();
        path
    }

    #[tokio::test]
    async fn embedded_date_tiff_offsets_and_digitized() {
        // Bare TIFF: DateTimeOriginal +02:00 (08:14:22Z) beats the later
        // digitized/modified candidates; digitized has a +01:00 offset.
        let tiff = make_tiff_le(&[
            (0x9003, 2, b"2024:05:18 10:14:22\0"),
            (0x9011, 2, b"+02:00\0"),
            (0x9004, 2, b"2024:05:18 09:30:00\0"),
            (0x9012, 2, b"+01:00\0"),
            (0x0132, 2, b"2024:05:19 12:00:00\0"),
        ]);
        let path = tmp_bytes("photo.tiff", &tiff);
        let dt = extract_embedded_date(&path)
            .await
            .expect("tiff embedded date");
        assert_eq!(dt.to_rfc3339(), "2024-05-18T08:14:22+00:00");

        // Malformed offset keeps the date (UTC fallback).
        let tiff2 = make_tiff_le(&[
            (0x9003, 2, b"2024:05:18 10:14:22\0"),
            (0x9011, 2, b"+99:00\0"),
        ]);
        let path2 = tmp_bytes("photo_bad_offset.tiff", &tiff2);
        let dt2 = extract_embedded_date(&path2).await.expect("fallback date");
        assert_eq!(dt2.to_rfc3339(), "2024-05-18T10:14:22+00:00");
    }

    #[tokio::test]
    async fn embedded_date_png_exif_and_jpeg_xmp() {
        // PNG eXIf chunk holding a TIFF datestamp.
        let tiff = make_tiff_le(&[(0x9003, 2, b"2024:05:18 10:14:22\0")]);
        let mut png: Vec<u8> = b"\x89PNG\r\n\x1a\n".to_vec();
        png.extend_from_slice(&(tiff.len() as u32).to_be_bytes());
        png.extend_from_slice(b"eXIf");
        png.extend_from_slice(&tiff);
        png.extend_from_slice(&[0, 0, 0, 0]);
        png.extend_from_slice(&0u32.to_be_bytes());
        png.extend_from_slice(b"IEND");
        png.extend_from_slice(&[0, 0, 0, 0]);
        let png_path = tmp_bytes("photo.png", &png);
        let dt = extract_embedded_date(&png_path)
            .await
            .expect("png exif date");
        assert_eq!(dt.to_rfc3339(), "2024-05-18T10:14:22+00:00");

        // JPEG XMP APP1 packet with photoshop:DateCreated.
        let xml = r#"<x:xmpmeta xmlns:x="adobe:ns:meta/"><rdf:RDF xmlns:rdf="http://www.w3.org/1999/02/22-rdf-syntax-ns#"><rdf:Description xmlns:photoshop="http://ns.adobe.com/photoshop/1.0/" photoshop:DateCreated="2020-01-01T10:00:00Z"/></rdf:RDF></x:xmpmeta>"#;
        let mut seg: Vec<u8> = Vec::new();
        seg.extend_from_slice(b"http://ns.adobe.com/xap/1.0/\0");
        seg.extend_from_slice(xml.as_bytes());
        let mut jpg: Vec<u8> = vec![0xFF, 0xD8, 0xFF, 0xE1];
        jpg.extend_from_slice(&((seg.len() + 2) as u16).to_be_bytes());
        jpg.extend_from_slice(&seg);
        jpg.extend_from_slice(&[0xFF, 0xD9]);
        let jpg_path = tmp_bytes("photo.jpg", &jpg);
        let dt2 = extract_embedded_date(&jpg_path)
            .await
            .expect("jpeg xmp date");
        assert_eq!(dt2.to_rfc3339(), "2020-01-01T10:00:00+00:00");
    }

    #[tokio::test]
    async fn embedded_date_jxl_box_and_gif_xmp() {
        fn jxl_box(typ: &[u8; 4], payload: &[u8]) -> Vec<u8> {
            let mut b: Vec<u8> = Vec::new();
            b.extend_from_slice(&((payload.len() + 8) as u32).to_be_bytes());
            b.extend_from_slice(typ);
            b.extend_from_slice(payload);
            b
        }
        // JPEG XL `xml ` box with photoshop:DateCreated.
        let xml = r#"<x:xmpmeta xmlns:x="adobe:ns:meta/"><rdf:RDF xmlns:rdf="http://www.w3.org/1999/02/22-rdf-syntax-ns#"><rdf:Description xmlns:photoshop="http://ns.adobe.com/photoshop/1.0/" photoshop:DateCreated="2021-06-15T08:30:00Z"/></rdf:RDF></x:xmpmeta>"#;
        let mut jxl: Vec<u8> = Vec::new();
        jxl.extend_from_slice(&12u32.to_be_bytes());
        jxl.extend_from_slice(b"JXL ");
        jxl.extend_from_slice(b"\x0d\x0a\x87\x0a");
        jxl.extend(jxl_box(b"xml ", xml.as_bytes()));
        let jxl_path = tmp_bytes("photo.jxl", &jxl);
        let dt = extract_embedded_date(&jxl_path)
            .await
            .expect("jxl xmp date");
        assert_eq!(dt.to_rfc3339(), "2021-06-15T08:30:00+00:00");

        // GIF XMP application extension with xmp:CreateDate.
        let gif_xml = r#"<x:xmpmeta xmlns:x="adobe:ns:meta/"><rdf:RDF xmlns:rdf="http://www.w3.org/1999/02/22-rdf-syntax-ns#"><rdf:Description xmlns:xmp="http://ns.adobe.com/xap/1.0/" xmp:CreateDate="2022-03-04T05:06:07Z"/></rdf:RDF></x:xmpmeta>"#;
        let mut gif: Vec<u8> = Vec::new();
        gif.extend_from_slice(b"GIF89a");
        gif.extend_from_slice(&[1, 0, 1, 0, 0, 0, 0]);
        gif.extend_from_slice(&[0x21, 0xFF, 11]);
        gif.extend_from_slice(b"XMP Data");
        gif.extend_from_slice(b"XMP");
        let half = gif_xml.len() / 2;
        gif.push(half as u8);
        gif.extend_from_slice(&gif_xml.as_bytes()[..half]);
        gif.push((gif_xml.len() - half) as u8);
        gif.extend_from_slice(&gif_xml.as_bytes()[half..]);
        gif.push(0);
        gif.push(0x3B);
        let gif_path = tmp_bytes("photo.gif", &gif);
        let dt2 = extract_embedded_date(&gif_path)
            .await
            .expect("gif xmp date");
        assert_eq!(dt2.to_rfc3339(), "2022-03-04T05:06:07+00:00");
    }
}
