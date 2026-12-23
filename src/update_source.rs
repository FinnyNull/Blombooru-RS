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
    chunk_root, ensure_album_path, fetch_implications, load_meta, read_chunk_meta, session_dir,
    valid_chunk_id,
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
fn extract_image_embedded_date(
    path: &Path,
    embedded: Option<&crate::batch_share::EmbeddedMetadata>,
) -> Option<DateTime<Utc>> {
    let loaded = match embedded {
        Some(_) => None,
        None => Some(crate::batch_share::EmbeddedMetadata::read(path)),
    };
    let embedded = embedded.or(loaded.as_ref()).unwrap();
    let mut candidates: Vec<DateTime<Utc>> = Vec::new();
    if let Some(dt) = crate::sidecar_parsers::exif_date_from_tags(embedded.exif_tags()) {
        candidates.push(dt);
    }
    for packet in embedded.xmp_packets() {
        let text = String::from_utf8_lossy(packet).into_owned();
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
    extract_embedded_date_with(path, None).await
}

/// `extract_embedded_date` with an optional already-parsed embedded-metadata
/// snapshot, avoiding another read when a caller already parsed the file.
pub(crate) async fn extract_embedded_date_with(
    path: &Path,
    embedded: Option<crate::batch_share::EmbeddedMetadata>,
) -> Option<DateTime<Utc>> {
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
        move || extract_image_embedded_date(&p, embedded.as_ref())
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
    // Assemble on the blocking pool; the MD5 is computed in the same pass.
    let new_hash = match tokio::task::spawn_blocking({
        let dir = dir.clone();
        let assembled = assembled.clone();
        move || crate::uploads::assemble_chunks_md5(&dir, total_chunks, &assembled)
    })
    .await
    {
        Ok(Ok(h)) => h,
        _ => return fail500("File update failed"),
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
    // Lexical containment: the target must normalize to a single file
    // directly inside the (canonical) original dir. The previous
    // canonicalize-based check was vacuous for not-yet-existing targets.
    let canon_original =
        std::fs::canonicalize(&original_dir).unwrap_or_else(|_| original_dir.clone());
    let mut lexical = PathBuf::new();
    let mut lexical_ok = true;
    for comp in Path::new(&target_filename).components() {
        match comp {
            std::path::Component::Normal(c) => lexical.push(c),
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => {
                if !lexical.pop() {
                    lexical_ok = false;
                    break;
                }
            }
            _ => {
                lexical_ok = false;
                break;
            }
        }
    }
    let lexical_target = canon_original.join(&lexical);
    if !lexical_ok
        || lexical.file_name().is_none()
        || lexical_target.parent() != Some(canon_original.as_path())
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
    let moved = tokio::task::spawn_blocking({
        let assembled = assembled.clone();
        let target_path = target_path.clone();
        move || {
            std::fs::rename(&assembled, &target_path).is_ok()
                || std::fs::copy(&assembled, &target_path).is_ok()
        }
    })
    .await
    .unwrap_or(false);
    if !moved {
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
    use chrono::{Datelike, NaiveDate, TimeZone};
    use proptest::prelude::*;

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

    // --- proptest: explicit vs candidate/container date parsing ---

    fn prop_expected_utc(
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

    fn prop_format_offset(total_minutes: i32, colon: bool) -> String {
        let sign = if total_minutes < 0 { '-' } else { '+' };
        let abs = total_minutes.abs();
        if colon {
            format!("{}{:02}:{:02}", sign, abs / 60, abs % 60)
        } else {
            format!("{}{:02}{:02}", sign, abs / 60, abs % 60)
        }
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(48))]

        #[test]
        fn prop_explicit_formats_round_trip(
            y in 1800i32..2201,
            mo in 1u32..13,
            d in 1u32..29,
            h in 0u32..24,
            mi in 0u32..60,
            se in 0u32..60,
            variant in 0u8..9,
        ) {
            let (s, exp) = match variant {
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
            let (ey, emo, ed, eh, emi, ese) = exp;
            let expected = prop_expected_utc(ey, emo, ed, eh, emi, ese, 0);
            prop_assert_eq!(parse_explicit_date(&s), Some(expected), "input={:?}", s);
        }

        #[test]
        fn prop_explicit_and_container_offset_conversion(
            y in 1971i32..2025,
            mo in 1u32..13,
            d in 1u32..29,
            h in 0u32..24,
            mi in 0u32..60,
            se in 0u32..60,
            off_minutes in -720i32..721,
            colon in any::<bool>(),
        ) {
            let s = format!(
                "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}{}",
                y, mo, d, h, mi, se,
                prop_format_offset(off_minutes, colon)
            );
            let expected = prop_expected_utc(y, mo, d, h, mi, se, off_minutes as i64);
            prop_assert_eq!(parse_explicit_date(&s), Some(expected), "input={:?}", s);
            prop_assert_eq!(parse_container_date(&s), Some(expected), "input={:?}", s);
        }

        #[test]
        fn prop_epoch_second_and_millis_strings(
            // 2001..2023: safely inside candidate bounds (not future).
            secs in 1_000_000_000i64..1_700_000_000,
            millis in any::<bool>(),
        ) {
            let s = if millis {
                format!("{}", secs * 1000)
            } else {
                format!("{}", secs)
            };
            let dt = parse_explicit_date(&s).expect("explicit epoch");
            prop_assert_eq!(dt.timestamp(), secs, "input={}", s);
            let cd = parse_container_date(&s).expect("container epoch in bounds");
            prop_assert_eq!(cd.timestamp(), secs, "input={}", s);
        }

        #[test]
        fn prop_eight_and_fourteen_digit_dates(
            y in 1971i32..2025,
            mo in 1u32..13,
            d in 1u32..29,
            h in 0u32..24,
            mi in 0u32..60,
            se in 0u32..60,
            fourteen in any::<bool>(),
        ) {
            let (s, expected) = if fourteen {
                (
                    format!("{:04}{:02}{:02}{:02}{:02}{:02}", y, mo, d, h, mi, se),
                    prop_expected_utc(y, mo, d, h, mi, se, 0),
                )
            } else {
                (
                    format!("{:04}{:02}{:02}", y, mo, d),
                    prop_expected_utc(y, mo, d, 0, 0, 0, 0),
                )
            };
            prop_assert_eq!(parse_explicit_date(&s), Some(expected), "input={}", s);
            prop_assert_eq!(parse_container_date(&s), Some(expected), "input={}", s);
        }

        #[test]
        fn prop_explicit_bounds_vs_container_bounds(
            y in 1800i32..2201,
            mo in 1u32..13,
            d in 1u32..29,
            h in 0u32..24,
            mi in 0u32..60,
            se in 0u32..60,
            kind in 0u8..4,
            fractional in any::<bool>(),
        ) {
            let now_year = Utc::now().year();
            let (year, expect_container) = match kind {
                0 => (1800 + (y - 1800) % 170, false),
                1 => (1970 + (y - 1800) % 55, true),
                2 => (now_year + 1 + (y - 1800) % 10, false),
                _ => (2090, false),
            };
            let day = if year == 1970 && mo == 1 && d == 1 && h == 0 && mi == 0 && se == 0 {
                2
            } else {
                d
            };
            let frac = if fractional { ".000000" } else { "" };
            let s = format!(
                "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}{}Z",
                year, mo, day, h, mi, se, frac
            );
            let expected = prop_expected_utc(year, mo, day, h, mi, se, 0);
            prop_assert_eq!(parse_explicit_date(&s), Some(expected), "input={}", s);
            let cont = parse_container_date(&s);
            if expect_container {
                prop_assert_eq!(cont, Some(expected), "input={}", s);
            } else {
                prop_assert_eq!(cont, None, "input={}", s);
            }
        }

        #[test]
        fn prop_epoch_zero_1904_and_zero_dates_explicit_only(choice in 0u8..5) {
            let s = [
                "1970-01-01",
                "1970-01-01T00:00:00Z",
                "1970-01-01 00:00:00",
                "1904-01-01",
                "1904-01-01T00:00:00Z",
            ][choice as usize];
            prop_assert!(parse_explicit_date(s).is_some(), "{:?}", s);
            prop_assert_eq!(parse_container_date(s), None, "{:?}", s);
            // The all-zero epoch string is a zero date: rejected by both.
            prop_assert_eq!(parse_explicit_date("0000000000"), None);
        }

        #[test]
        fn prop_invalid_and_zero_components_rejected_both_parsers(
            y in 1000i32..10000,
            mo in 1u32..13,
            d in 1u32..29,
            h in 0u32..24,
            mi in 0u32..60,
            se in 0u32..60,
            kind in 0u8..8,
        ) {
            let s = match kind {
                0 => format!("{:04}-00-{:02}", y, d),
                1 => format!("{:04}-13-{:02}", y, d),
                2 => format!("{:04}-{:02}-00", y, mo),
                3 => format!("{:04}-{:02}-32", y, mo),
                4 => format!("{:04}-{:02}-{:02}T24:{:02}:{:02}", y, mo, d, mi, se),
                5 => format!("{:04}-{:02}-{:02}T{:02}:60:{:02}", y, mo, d, h, se),
                6 => "0000-00-00 00:00:00".to_string(),
                _ => format!("{:04}", y),
            };
            prop_assert_eq!(parse_explicit_date(&s), None, "input={:?}", s);
            prop_assert_eq!(parse_container_date(&s), None, "input={:?}", s);
        }

        #[test]
        fn prop_arbitrary_strings_container_equals_candidate(
            s in prop::collection::vec(any::<char>(), 0..40)
                .prop_map(|v: Vec<char>| v.into_iter().collect::<String>()),
        ) {
            let cont = parse_container_date(&s);
            prop_assert_eq!(cont, crate::uploads::parse_candidate_ts(&s), "input={:?}", s);
            if let Some(dt) = cont {
                prop_assert_eq!(parse_explicit_date(&s), Some(dt), "input={:?}", s);
            }
        }

        #[test]
        fn prop_falsy_and_whitespace_date_strings(
            pad in prop::collection::vec(
                prop::sample::select(vec![' ', '\t', '\n', '\r']),
                0..16,
            ).prop_map(|v: Vec<char>| v.into_iter().collect::<String>()),
            falsy in prop::sample::select(vec!["0", "false", "null", "False", "None", ""]),
        ) {
            prop_assert_eq!(parse_explicit_date(&pad), None, "input={:?}", pad);
            prop_assert_eq!(parse_container_date(&pad), None, "input={:?}", pad);
            prop_assert_eq!(parse_explicit_date(falsy), None, "input={:?}", falsy);
            prop_assert_eq!(parse_container_date(falsy), None, "input={:?}", falsy);
        }

        #[test]
        fn prop_padded_explicit_date_parses_like_unpadded(
            y in 1800i32..2201,
            mo in 1u32..13,
            d in 1u32..29,
            lead in 0usize..4,
            trail in 0usize..4,
        ) {
            let bare = format!("{:04}-{:02}-{:02} 12:30:45", y, mo, d);
            let padded = format!("{}{}{}", " ".repeat(lead), bare, " ".repeat(trail));
            prop_assert_eq!(
                parse_explicit_date(&padded),
                Some(prop_expected_utc(y, mo, d, 12, 30, 45, 0))
            );
        }
    }

    // --- proptest: embedded TIFF dates (offsets, digitized, bounds) ---

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(48))]

        #[test]
        fn prop_embedded_tiff_offsets_digitized_and_bounds(
            seed in any::<u64>(),
            mode in 0u8..5,
        ) {
            // Derive a bounded in-range base instant + offsets/deltas
            // deterministically from the seed (keeps the tuple small).
            let mut n = seed;
            let mut next = |range: u64| -> u64 {
                let v = n % range;
                n /= range;
                v
            };
            let y = 1971 + next(54) as i32;
            let mo = 1 + next(12) as u32;
            let d = 1 + next(28) as u32;
            let h = next(24) as u32;
            let mi = next(60) as u32;
            let se = next(60) as u32;
            let off1 = next(1441) as i32 - 720;
            let off2 = next(1441) as i32 - 720;
            let off3 = next(1441) as i32 - 720;
            let dh1 = next(193) as i64 - 96;
            let dh2 = next(193) as i64 - 96;
            let colon1 = next(2) == 0;
            let colon2 = next(2) == 0;
            let colon3 = next(2) == 0;
            let base = NaiveDate::from_ymd_opt(y, mo, d)
                .unwrap()
                .and_hms_opt(h, mi, se)
                .unwrap();
            let dt_a = base;
            let dt_b = base + chrono::Duration::hours(dh1);
            let dt_c = base + chrono::Duration::hours(dh2);
            let fmt_exif = |ndt: chrono::NaiveDateTime| -> String {
                ndt.format("%Y:%m:%d %H:%M:%S").to_string()
            };
            let shifted = |ndt: chrono::NaiveDateTime, off: i32| -> chrono::NaiveDateTime {
                ndt - chrono::Duration::minutes(off as i64)
            };
            let malformed = ["+99:00", "+15:00", "UTC", "", "02:00", "+14:01"];
            let (entries_owned, expected_naive): (Vec<(u16, u16, String)>, chrono::NaiveDateTime) =
                match mode {
                    0 => (
                        vec![
                            (0x9003, 2, format!("{}\0", fmt_exif(dt_a))),
                            (0x9011, 2, format!("{}\0", prop_format_offset(off1, colon1))),
                        ],
                        shifted(dt_a, off1),
                    ),
                    1 => (
                        vec![
                            (0x9004, 2, format!("{}\0", fmt_exif(dt_b))),
                            (0x9012, 2, format!("{}\0", prop_format_offset(off2, colon2))),
                        ],
                        shifted(dt_b, off2),
                    ),
                    2 => {
                        let cands = [
                            shifted(dt_a, off1),
                            shifted(dt_b, off2),
                            shifted(dt_c, off3),
                        ];
                        (
                            vec![
                                (0x9003, 2, format!("{}\0", fmt_exif(dt_a))),
                                (0x9011, 2, format!("{}\0", prop_format_offset(off1, colon1))),
                                (0x9004, 2, format!("{}\0", fmt_exif(dt_b))),
                                (0x9012, 2, format!("{}\0", prop_format_offset(off2, colon2))),
                                (0x0132, 2, format!("{}\0", fmt_exif(dt_c))),
                                (0x9010, 2, format!("{}\0", prop_format_offset(off3, colon3))),
                            ],
                            *cands.iter().min().unwrap(),
                        )
                    }
                    3 => {
                        let bad = malformed[(seed % malformed.len() as u64) as usize];
                        (
                            vec![
                                (0x9003, 2, format!("{}\0", fmt_exif(dt_a))),
                                (0x9011, 2, format!("{}\0", bad)),
                            ],
                            dt_a,
                        )
                    }
                    _ => (
                        vec![
                            (0x9003, 2, "1890:01:15 00:00:00\0".to_string()),
                            (0x9004, 2, format!("{}\0", fmt_exif(dt_b))),
                            (0x9012, 2, format!("{}\0", prop_format_offset(off2, colon2))),
                        ],
                        shifted(dt_b, off2),
                    ),
                };
            let entries: Vec<(u16, u16, &[u8])> = entries_owned
                .iter()
                .map(|(t, ty, s)| (*t, *ty, s.as_bytes()))
                .collect();
            let tiff = make_tiff_le(&entries);
            let path = tmp_bytes(&format!("propembtiff-{}.tiff", seed % 100_000), &tiff);
            let got = extract_image_embedded_date(&path, None);
            prop_assert_eq!(got, Some(Utc.from_utc_datetime(&expected_naive)), "mode={} seed={}", mode, seed);
        }

        #[test]
        fn prop_embedded_container_dates_earliest_wins(
            seed in any::<u64>(),
            container in 0u8..6,
        ) {
            let mut n = seed;
            let mut next = |range: u64| -> u64 {
                let v = n % range;
                n /= range;
                v
            };
            let y = 1971 + next(54) as i32;
            let mo = 1 + next(12) as u32;
            let d = 1 + next(28) as u32;
            let h = next(24) as u32;
            let mi = next(60) as u32;
            let se = next(60) as u32;
            let off = next(1441) as i32 - 720;
            let dh1 = next(193) as i64 - 96;
            let dh2 = next(193) as i64 - 96;
            let use_offset = next(2) == 1;
            let base = NaiveDate::from_ymd_opt(y, mo, d)
                .unwrap()
                .and_hms_opt(h, mi, se)
                .unwrap();
            let cands_local = [base, base + chrono::Duration::hours(dh1), base + chrono::Duration::hours(dh2)];
            let iso = |ndt: chrono::NaiveDateTime| -> String {
                if use_offset {
                    format!("{}{}", ndt.format("%Y-%m-%dT%H:%M:%S"), prop_format_offset(off, true))
                } else {
                    format!("{}Z", ndt.format("%Y-%m-%dT%H:%M:%S"))
                }
            };
            let shift = if use_offset { off as i64 } else { 0 };
            let expected_naive = cands_local
                .iter()
                .map(|ndt| *ndt - chrono::Duration::minutes(shift))
                .min()
                .unwrap();
            let xml = format!(
                r#"<x:xmpmeta xmlns:x="adobe:ns:meta/"><rdf:RDF xmlns:rdf="http://www.w3.org/1999/02/22-rdf-syntax-ns#"><rdf:Description xmlns:photoshop="http://ns.adobe.com/photoshop/1.0/" xmlns:xmp="http://ns.adobe.com/xap/1.0/" photoshop:DateCreated="{}" xmp:CreateDate="{}" xmp:ModifyDate="{}"/></rdf:RDF></x:xmpmeta>"#,
                iso(cands_local[0]),
                iso(cands_local[1]),
                iso(cands_local[2])
            );
            fn chunk(out: &mut Vec<u8>, ctype: &[u8; 4], data: &[u8]) {
                out.extend_from_slice(&(data.len() as u32).to_be_bytes());
                out.extend_from_slice(ctype);
                out.extend_from_slice(data);
                out.extend_from_slice(&[0, 0, 0, 0]);
            }
            let (bytes, ext, expected): (Vec<u8>, &str, chrono::NaiveDateTime) = match container {
                0 => {
                    // JPEG APP1 XMP.
                    let mut seg: Vec<u8> = Vec::new();
                    seg.extend_from_slice(b"http://ns.adobe.com/xap/1.0/\0");
                    seg.extend_from_slice(xml.as_bytes());
                    let mut b: Vec<u8> = vec![0xFF, 0xD8, 0xFF, 0xE1];
                    b.extend_from_slice(&((seg.len() + 2) as u16).to_be_bytes());
                    b.extend_from_slice(&seg);
                    b.extend_from_slice(&[0xFF, 0xD9]);
                    (b, "jpg", expected_naive)
                }
                1 => {
                    // JPEG XL xml box.
                    let mut b: Vec<u8> = Vec::new();
                    b.extend_from_slice(&12u32.to_be_bytes());
                    b.extend_from_slice(b"JXL ");
                    b.extend_from_slice(b"\x0d\x0a\x87\x0a");
                    b.extend_from_slice(&((xml.len() + 8) as u32).to_be_bytes());
                    b.extend_from_slice(b"xml ");
                    b.extend_from_slice(xml.as_bytes());
                    (b, "jxl", expected_naive)
                }
                2 => {
                    // GIF XMP application extension in thirds.
                    let xb = xml.as_bytes();
                    let third = xb.len() / 3;
                    let mut b: Vec<u8> = Vec::new();
                    b.extend_from_slice(b"GIF89a");
                    b.extend_from_slice(&[1, 0, 1, 0, 0, 0, 0]);
                    b.extend_from_slice(&[0x21, 0xFF, 11]);
                    b.extend_from_slice(b"XMP Data");
                    b.extend_from_slice(b"XMP");
                    for part in [&xb[..third], &xb[third..2 * third], &xb[2 * third..]] {
                        b.push(part.len() as u8);
                        b.extend_from_slice(part);
                    }
                    b.push(0);
                    b.push(0x3B);
                    (b, "gif", expected_naive)
                }
                3 => {
                    // PNG iTXt/tEXt-style XML:com.adobe.xmp text chunk.
                    let mut data: Vec<u8> = b"XML:com.adobe.xmp\0".to_vec();
                    data.extend_from_slice(xml.as_bytes());
                    let mut b: Vec<u8> = b"\x89PNG\r\n\x1a\n".to_vec();
                    chunk(&mut b, b"tEXt", &data);
                    chunk(&mut b, b"IEND", &[]);
                    (b, "png", expected_naive)
                }
                4 => {
                    // PNG eXIf TIFF (EXIF colon format, earliest = first).
                    let date_str = cands_local[0].format("%Y:%m:%d %H:%M:%S").to_string();
                    let tiff = make_tiff_le(&[(0x9003, 2, format!("{}\0", date_str).as_bytes())]);
                    let mut b: Vec<u8> = b"\x89PNG\r\n\x1a\n".to_vec();
                    chunk(&mut b, b"eXIf", &tiff);
                    chunk(&mut b, b"IEND", &[]);
                    (b, "png", cands_local[0])
                }
                _ => {
                    // WebP XMP chunk.
                    let mut body: Vec<u8> = Vec::new();
                    body.extend_from_slice(b"XMP ");
                    body.extend_from_slice(&(xml.len() as u32).to_le_bytes());
                    body.extend_from_slice(xml.as_bytes());
                    if xml.len() % 2 == 1 {
                        body.push(0);
                    }
                    let mut b: Vec<u8> = Vec::new();
                    b.extend_from_slice(b"RIFF");
                    b.extend_from_slice(&((4 + body.len()) as u32).to_le_bytes());
                    b.extend_from_slice(b"WEBP");
                    b.extend_from_slice(&body);
                    (b, "webp", expected_naive)
                }
            };
            let path = tmp_bytes(
                &format!("propemb-{}.{}", seed % 100_000, ext),
                &bytes,
            );
            let got = extract_image_embedded_date(&path, None);
            prop_assert_eq!(
                got,
                Some(Utc.from_utc_datetime(&expected)),
                "container={} seed={}",
                container,
                seed
            );
        }

        #[test]
        fn prop_embedded_extraction_never_panics_on_arbitrary_or_truncated(
            seed in any::<u64>(),
            template in 0u8..5,
            cut_seed in 0usize..600,
        ) {
            let bytes: Vec<u8> = if template == 4 {
                // Fully arbitrary bytes.
                (0..(cut_seed % 256)).map(|i| ((seed >> (i % 61)) & 0xFF) as u8).collect()
            } else {
                let tiff = make_tiff_le(&[(0x9003, 2, b"2024:05:18 10:14:22\0")]);
                let xml = r#"<x:xmpmeta xmlns:x="adobe:ns:meta/"><rdf:RDF xmlns:rdf="http://www.w3.org/1999/02/22-rdf-syntax-ns#"><rdf:Description xmlns:photoshop="http://ns.adobe.com/photoshop/1.0/" photoshop:DateCreated="2020-01-01T10:00:00Z"/></rdf:RDF></x:xmpmeta>"#;
                let full: Vec<u8> = match template {
                    0 => tiff,
                    1 => {
                        let mut b: Vec<u8> = b"\x89PNG\r\n\x1a\n".to_vec();
                        b.extend_from_slice(&(tiff.len() as u32).to_be_bytes());
                        b.extend_from_slice(b"eXIf");
                        b.extend_from_slice(&tiff);
                        b.extend_from_slice(&[0, 0, 0, 0]);
                        b
                    }
                    2 => {
                        let mut seg: Vec<u8> = Vec::new();
                        seg.extend_from_slice(b"http://ns.adobe.com/xap/1.0/\0");
                        seg.extend_from_slice(xml.as_bytes());
                        let mut b: Vec<u8> = vec![0xFF, 0xD8, 0xFF, 0xE1];
                        b.extend_from_slice(&((seg.len() + 2) as u16).to_be_bytes());
                        b.extend_from_slice(&seg);
                        b.extend_from_slice(&[0xFF, 0xD9]);
                        b
                    }
                    _ => {
                        let mut b: Vec<u8> = Vec::new();
                        b.extend_from_slice(b"GIF89a");
                        b.extend_from_slice(&[1, 0, 1, 0, 0, 0, 0]);
                        b.extend_from_slice(&[0x21, 0xFF, 11]);
                        b.extend_from_slice(b"XMP Data");
                        b.extend_from_slice(b"XMP");
                        let half = xml.len() / 2;
                        b.push(half as u8);
                        b.extend_from_slice(&xml.as_bytes()[..half]);
                        b.push((xml.len() - half) as u8);
                        b.extend_from_slice(&xml.as_bytes()[half..]);
                        b.push(0);
                        b.push(0x3B);
                        b
                    }
                };
                let cut = cut_seed % (full.len() + 1);
                full[..cut].to_vec()
            };
            let path = tmp_bytes(
                &format!("propembmal-{}.bin", seed % 100_000),
                &bytes,
            );
            let first = extract_image_embedded_date(&path, None);
            let second = extract_image_embedded_date(&path, None);
            prop_assert_eq!(first, second);
            if let Some(dt) = first {
                // Embedded (automatic) dates are always candidate-bounded.
                prop_assert!(dt.year() >= 1970, "dt={:?}", dt);
                prop_assert!(dt <= Utc::now() + chrono::Duration::hours(24));
            }
        }
    }
}
