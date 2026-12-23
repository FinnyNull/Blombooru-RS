//! Backup/restore compatibility (P4): read/write upstream's backup formats
//! exactly — tags CSV, media ZIP, and the full-backup ZIP (`backup.json`
//! with `schema_version: 19`, `tags.csv`, media by hash under `media/`,
//! custom themes/backgrounds; settings export excludes `secret_key`,
//! `database`, `redis`, `shared_tags`, `first_run`). No new format.

use crate::api::pool;
use crate::maintenance::{run_ffmpeg_transcode, transcode_required, transcode_target_ext};
use crate::models::MEDIA_COLS;
use crate::tag_album_write::{import_tags_csv_text, recalculate_all_album_metrics};
use crate::write::{invalidate_all, probe_image, probe_video, recount_tags};
use crate::AppState;
use axum::body::Bytes;
use axum::extract::{Multipart, Query, State};
use axum::http::{header, HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use chrono::{DateTime, TimeZone, Utc};
use serde_json::{json, Value};
use sha2::Digest;
use sqlx::PgPool;
use std::collections::{HashMap, HashSet};
use std::io::{Cursor, Read, Write};
use std::path::{Component, Path, PathBuf};
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};
use tokio::io::AsyncRead;

const SCHEMA_VERSION: i64 = 19;
const APP_VERSION: &str = "2.1.0";
const MAX_BACKGROUND_BYTES: u64 = 25 * 1024 * 1024;
/// Import-side caps (generous constants, not config): the uploaded backup
/// ZIP streams to a temp file (disk-bound, not RAM), `backup.json` /
/// `tags.csv` reads are capped, and each extracted entry is copied with a
/// counting `take`.
const MAX_BACKUP_UPLOAD_BYTES: u64 = 10 * 1024 * 1024 * 1024;
const MAX_BACKUP_TEXT_BYTES: u64 = 64 * 1024 * 1024;
const MAX_BACKUP_ENTRY_BYTES: u64 = 5 * 1024 * 1024 * 1024;

#[allow(dead_code)]
enum PartStreamError {
    TooLarge,
    Read(String),
    Write(String),
}

/// Stream one multipart field to `out` chunk-by-chunk (never whole-buffer),
/// refusing more than `cap` bytes. The caller deletes the partial file.
async fn stream_field_to_file(
    mut field: axum::extract::multipart::Field<'_>,
    out: &mut tokio::fs::File,
    cap: u64,
) -> Result<u64, PartStreamError> {
    use tokio::io::AsyncWriteExt as _;
    let mut written: u64 = 0;
    loop {
        match field.chunk().await {
            Ok(Some(bytes)) => {
                written = written.saturating_add(bytes.len() as u64);
                if written > cap {
                    return Err(PartStreamError::TooLarge);
                }
                out.write_all(&bytes)
                    .await
                    .map_err(|e| PartStreamError::Write(e.to_string()))?;
            }
            Ok(None) => break,
            Err(e) => return Err(PartStreamError::Read(e.to_string())),
        }
    }
    Ok(written)
}

/// Copy `src` to `out` counting actual bytes; Err(InvalidData) past `cap`.
fn copy_capped<R: Read>(src: &mut R, out: &mut std::fs::File, cap: u64) -> std::io::Result<u64> {
    let n = std::io::copy(&mut src.by_ref().take(cap + 1), out)?;
    if n > cap {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "backup entry exceeds maximum size",
        ));
    }
    Ok(n)
}

fn err(status: StatusCode, detail: &str) -> Response {
    (status, Json(json!({"detail": detail}))).into_response()
}

async fn admin(
    state: &Arc<AppState>,
    headers: &HeaderMap,
    params: &HashMap<String, String>,
) -> Result<String, Response> {
    crate::write::require_strict_admin(state, headers, params).await
}

fn iso(dt: &DateTime<Utc>) -> String {
    dt.format("%Y-%m-%dT%H:%M:%S.%6f+00:00").to_string()
}

fn opt_iso(v: &Option<DateTime<Utc>>) -> Value {
    match v {
        Some(d) => json!(iso(d)),
        None => Value::Null,
    }
}

fn parse_ts(s: &str) -> Option<DateTime<Utc>> {
    if let Ok(dt) = DateTime::parse_from_rfc3339(s) {
        return Some(dt.with_timezone(&Utc));
    }
    if let Ok(dt) = chrono::NaiveDateTime::parse_from_str(s, "%Y-%m-%dT%H:%M:%S%.f") {
        return Some(Utc.from_utc_datetime(&dt));
    }
    if let Ok(dt) = chrono::NaiveDateTime::parse_from_str(s, "%Y-%m-%d %H:%M:%S%.f") {
        return Some(Utc.from_utc_datetime(&dt));
    }
    None
}

fn normalize_phash(v: Option<&str>) -> Option<String> {
    let s = v?.trim().to_lowercase();
    if s.len() == 64 && s.chars().all(|c| c.is_ascii_hexdigit()) {
        Some(s)
    } else {
        None
    }
}

fn csv_escape(s: &str) -> String {
    if s.contains([',', '"', '\n', '\r']) {
        format!("\"{}\"", s.replace('"', "\"\""))
    } else {
        s.to_string()
    }
}

fn category_num(cat: &str) -> i64 {
    match cat {
        "artist" => 1,
        "copyright" => 3,
        "character" => 4,
        "meta" => 5,
        _ => 0,
    }
}

struct TagsCsvRow {
    name: String,
    category: i64,
    post_count: i64,
    aliases: String,
}

async fn tags_csv_rows(pool: &PgPool) -> Vec<TagsCsvRow> {
    let aliases: Vec<(i32, String)> =
        sqlx::query_as("SELECT target_tag_id, alias_name FROM blombooru_tag_aliases ORDER BY id")
            .fetch_all(pool)
            .await
            .unwrap_or_default();
    let mut by_tag: HashMap<i32, Vec<String>> = HashMap::new();
    for (tid, name) in aliases {
        by_tag.entry(tid).or_default().push(name);
    }
    let tags: Vec<(i32, String, String, i64)> = sqlx::query_as(
        "SELECT id, name, category::text, COALESCE(post_count,0)::bigint FROM blombooru_tags ORDER BY id",
    )
    .fetch_all(pool)
    .await
    .unwrap_or_default();
    tags.into_iter()
        .map(|(id, name, cat, count)| TagsCsvRow {
            name,
            category: category_num(&cat),
            post_count: count,
            aliases: by_tag.get(&id).map(|v| v.join(",")).unwrap_or_default(),
        })
        .collect()
}

/// Write the tag CSV bytes; the ZIP export streams rows straight into the
/// archive entry instead of materialising one huge String.
fn write_tags_csv<W: Write>(rows: &[TagsCsvRow], out: &mut W) -> std::io::Result<()> {
    for r in rows {
        writeln!(
            out,
            "{},{},{},{}",
            csv_escape(&r.name),
            r.category,
            r.post_count,
            csv_escape(&r.aliases)
        )?;
    }
    Ok(())
}

async fn tags_csv_text(pool: &PgPool) -> String {
    let rows = tags_csv_rows(pool).await;
    let mut out: Vec<u8> = Vec::new();
    if write_tags_csv(&rows, &mut out).is_err() {
        return String::new();
    }
    String::from_utf8(out).unwrap_or_default()
}

// ---------------------------------------------------------------------------
// Streaming file body (temp ZIP -> response, deleted on completion)
// ---------------------------------------------------------------------------

struct FileStream {
    file: tokio::fs::File,
    path: PathBuf,
    cleanup: bool,
    done: bool,
}

impl futures_core::Stream for FileStream {
    type Item = Result<Bytes, std::io::Error>;

    fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let this = self.get_mut();
        if this.done {
            return Poll::Ready(None);
        }
        let mut buf = vec![0u8; 64 * 1024];
        let mut read_buf = tokio::io::ReadBuf::new(&mut buf);
        match std::pin::Pin::new(&mut this.file).poll_read(cx, &mut read_buf) {
            Poll::Ready(Ok(())) => {
                let filled = read_buf.filled().len();
                if filled == 0 {
                    this.done = true;
                    Poll::Ready(None)
                } else {
                    buf.truncate(filled);
                    Poll::Ready(Some(Ok(Bytes::from(buf))))
                }
            }
            Poll::Ready(Err(e)) => {
                this.done = true;
                Poll::Ready(Some(Err(e)))
            }
            Poll::Pending => Poll::Pending,
        }
    }
}

impl Drop for FileStream {
    fn drop(&mut self) {
        if self.cleanup {
            let _ = std::fs::remove_file(&self.path);
        }
    }
}

fn serve_temp_zip(path: PathBuf, filename: String) -> Response {
    serve_temp_file(path, Some(filename), "application/zip")
}

/// Stream a temp file (deleted when the stream drops). Used by backup
/// downloads and the URL-import proxy.
pub(crate) fn serve_temp_file(
    path: PathBuf,
    filename: Option<String>,
    content_type: &str,
) -> Response {
    let file = match std::fs::File::open(&path) {
        Ok(f) => f,
        Err(_) => {
            return err(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Failed to open backup file",
            )
        }
    };
    let stream = FileStream {
        file: tokio::fs::File::from_std(file),
        path,
        cleanup: true,
        done: false,
    };
    let body = axum::body::Body::from_stream(stream);
    let mut resp = body.into_response();
    resp.headers_mut().insert(
        header::CONTENT_TYPE,
        content_type
            .parse()
            .unwrap_or_else(|_| "application/octet-stream".parse().unwrap()),
    );
    if let Some(filename) = filename {
        if let Ok(v) = format!("attachment; filename={}", filename).parse() {
            resp.headers_mut().insert(header::CONTENT_DISPOSITION, v);
        }
    }
    resp
}

/// Stream an existing file without deleting it (media serving).
pub(crate) fn serve_path_stream(path: &Path, content_type: &str) -> Response {
    let file = match std::fs::File::open(path) {
        Ok(f) => f,
        Err(_) => {
            return (
                axum::http::StatusCode::NOT_FOUND,
                axum::Json(serde_json::json!({"detail": "File not found"})),
            )
                .into_response()
        }
    };
    let stream = FileStream {
        file: tokio::fs::File::from_std(file),
        path: path.to_path_buf(),
        cleanup: false,
        done: false,
    };
    let body = axum::body::Body::from_stream(stream);
    let mut resp = body.into_response();
    resp.headers_mut().insert(
        header::CONTENT_TYPE,
        content_type
            .parse()
            .unwrap_or_else(|_| "application/octet-stream".parse().unwrap()),
    );
    resp
}

/// Create a private temp file (`create_new`, 0600 on unix, random suffix)
/// retrying name collisions a few times. Returns path + open handle so
/// callers never race a predictable temp name.
fn create_temp_file(prefix: &str, suffix: &str) -> std::io::Result<(PathBuf, std::fs::File)> {
    let mut last_err: Option<std::io::Error> = None;
    for _ in 0..3 {
        let path = std::env::temp_dir().join(format!(
            "blombooru-{}-{}-{}{}",
            prefix,
            std::process::id(),
            crate::ai_tagger::random_hex(8),
            suffix
        ));
        let mut oo = std::fs::OpenOptions::new();
        oo.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt as _;
            oo.mode(0o600);
        }
        match oo.open(&path) {
            Ok(f) => return Ok((path, f)),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                last_err = Some(e);
            }
            Err(e) => return Err(e),
        }
    }
    Err(last_err.unwrap_or_else(|| {
        std::io::Error::new(
            std::io::ErrorKind::AlreadyExists,
            "temp file name collision",
        )
    }))
}

fn zip_filename(prefix: &str) -> String {
    let ts = chrono::Utc::now().format("%Y%m%d%H%M%S");
    format!("{}-{}.zip", prefix, ts)
}

fn collect_media_files(original_dir: &Path) -> Vec<(String, PathBuf)> {
    let mut out = Vec::new();
    let mut stack = vec![original_dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&d) else {
            continue;
        };
        for entry in entries.flatten() {
            let p = entry.path();
            let Ok(ft) = entry.file_type() else { continue };
            // Upstream os.walk yields symlink-to-file entries (content is
            // followed); symlink dirs are not descended into.
            let is_file_entry = ft.is_file() || (ft.is_symlink() && p.is_file());
            if ft.is_dir() {
                stack.push(p);
            } else if is_file_entry {
                let name = p
                    .file_name()
                    .map(|s| s.to_string_lossy().into_owned())
                    .unwrap_or_default();
                if name.starts_with('.') || name.ends_with(".tmp") || name == ".gitkeep" {
                    continue;
                }
                if let Ok(rel) = p.strip_prefix(original_dir) {
                    out.push((
                        format!("media/{}", rel.to_string_lossy().replace('\\', "/")),
                        p,
                    ));
                }
            }
        }
    }
    out.sort();
    out
}

fn write_stored_file<W: Write + std::io::Seek>(
    zw: &mut zip::ZipWriter<W>,
    arcname: &str,
    path: &Path,
) -> std::io::Result<()> {
    let opts =
        zip::write::SimpleFileOptions::default().compression_method(zip::CompressionMethod::Stored);
    zw.start_file(arcname, opts)?;
    let mut f = std::fs::File::open(path)?;
    std::io::copy(&mut f, zw)?;
    Ok(())
}

fn write_stored_bytes<W: Write + std::io::Seek>(
    zw: &mut zip::ZipWriter<W>,
    arcname: &str,
    bytes: &[u8],
) -> Result<(), zip::result::ZipError> {
    let opts =
        zip::write::SimpleFileOptions::default().compression_method(zip::CompressionMethod::Stored);
    zw.start_file(arcname, opts)?;
    zw.write_all(bytes)?;
    Ok(())
}

// ---------------------------------------------------------------------------
// Export: backup.json construction
// ---------------------------------------------------------------------------

#[allow(clippy::type_complexity)]
async fn build_backup_json(pool: &PgPool, state: &Arc<AppState>) -> Value {
    // Albums
    let albums: Vec<(i32, String, Option<i32>, Option<String>, Option<String>, Option<DateTime<Utc>>, Option<DateTime<Utc>>, Option<DateTime<Utc>>)> =
        sqlx::query_as(
            "SELECT id, name, sort_position, default_sort, default_order, created_at, updated_at, last_modified \
             FROM blombooru_albums ORDER BY id",
        )
        .fetch_all(pool)
        .await
        .unwrap_or_default();
    // One query each for album media and hierarchy instead of two per album.
    let album_media_rows: Vec<(i32, Option<String>, Option<DateTime<Utc>>, Option<i32>)> =
        sqlx::query_as(
            "SELECT am.album_id, m.hash, am.added_at, am.sort_position FROM blombooru_album_media am \
             JOIN blombooru_media m ON m.id = am.media_id ORDER BY am.album_id, am.added_at, m.id",
        )
        .fetch_all(pool)
        .await
        .unwrap_or_default();
    let mut media_by_album: HashMap<i32, Vec<(Option<String>, Option<DateTime<Utc>>, Option<i32>)>> =
        HashMap::new();
    for (aid, hash, added_at, sort_position) in album_media_rows {
        media_by_album
            .entry(aid)
            .or_default()
            .push((hash, added_at, sort_position));
    }
    let album_child_rows: Vec<(i32, i32, Option<i32>)> = sqlx::query_as(
        "SELECT parent_album_id, child_album_id, sort_position FROM blombooru_album_hierarchy ORDER BY parent_album_id, child_album_id",
    )
    .fetch_all(pool)
    .await
    .unwrap_or_default();
    let mut children_by_album: HashMap<i32, Vec<(i32, Option<i32>)>> = HashMap::new();
    for (parent, child, sort_position) in album_child_rows {
        children_by_album
            .entry(parent)
            .or_default()
            .push((child, sort_position));
    }
    let mut album_list = Vec::new();
    for (
        aid,
        name,
        sort_position,
        default_sort,
        default_order,
        created_at,
        updated_at,
        last_modified,
    ) in albums
    {
        let media_rows = media_by_album.remove(&aid).unwrap_or_default();
        let child_rows = children_by_album.remove(&aid).unwrap_or_default();
        album_list.push(json!({
            "id": aid,
            "name": name,
            "sort_position": sort_position,
            "default_sort": default_sort,
            "default_order": default_order,
            "created_at": opt_iso(&created_at),
            "updated_at": opt_iso(&updated_at),
            "last_modified": opt_iso(&last_modified),
            "media": media_rows.iter().map(|(h, added, sp)| json!({
                "hash": h, "added_at": opt_iso(added), "sort_position": sp,
            })).collect::<Vec<_>>(),
            "media_hashes": media_rows.iter().map(|(h, _, _)| h.clone()).collect::<Vec<_>>(),
            "child_ids": child_rows.iter().map(|(c, _)| *c).collect::<Vec<_>>(),
            "children": child_rows.iter().map(|(c, sp)| json!({"id": c, "sort_position": sp})).collect::<Vec<_>>(),
        }));
    }

    // Media + tags + implied meta
    let all_tag_names: HashMap<i32, String> =
        sqlx::query_as::<_, (i32, String)>("SELECT id, name FROM blombooru_tags")
            .fetch_all(pool)
            .await
            .unwrap_or_default()
            .into_iter()
            .collect();
    let media_rows = sqlx::query_as::<_, crate::models::MediaRow>(&format!(
        "SELECT {} FROM blombooru_media m ORDER BY m.id",
        MEDIA_COLS
    ))
    .fetch_all(pool)
    .await
    .unwrap_or_default();
    let parent_hash_by_id: HashMap<i32, Option<String>> = {
        let mut map = HashMap::new();
        for m in &media_rows {
            map.insert(m.id, m.parent_id);
        }
        let hash_by_id: HashMap<i32, Option<String>> =
            media_rows.iter().map(|m| (m.id, m.hash.clone())).collect();
        map.iter()
            .map(|(id, pid)| {
                let h = pid.and_then(|p| hash_by_id.get(&p).cloned()).flatten();
                (*id, h)
            })
            .collect()
    };
    let tags_by_media: HashMap<i32, Vec<String>> = {
        let rows: Vec<(i32, String)> = sqlx::query_as(
            "SELECT mt.media_id, t.name FROM blombooru_media_tags mt JOIN blombooru_tags t ON t.id = mt.tag_id ORDER BY mt.media_id, t.name",
        )
        .fetch_all(pool)
        .await
        .unwrap_or_default();
        let mut map: HashMap<i32, Vec<String>> = HashMap::new();
        for (mid, name) in rows {
            map.entry(mid).or_default().push(name);
        }
        map
    };
    let implied_rows: Vec<(i32, String, Option<Value>)> = sqlx::query_as(
        "SELECT mt.media_id, t.name, mt.implied_by FROM blombooru_media_tags mt \
         JOIN blombooru_tags t ON t.id = mt.tag_id WHERE mt.implied = TRUE",
    )
    .fetch_all(pool)
    .await
    .unwrap_or_default();
    let mut implied_by_media: HashMap<i32, HashMap<String, Vec<Value>>> = HashMap::new();
    for (mid, tname, by) in implied_rows {
        let mut resolved: Vec<Value> = Vec::new();
        if let Some(groups) = by.as_ref().and_then(Value::as_array) {
            for grp in groups {
                let Some(items) = grp.as_array() else {
                    continue;
                };
                let mut names: Vec<String> = Vec::new();
                for item in items {
                    let name_val: Option<String> = if let Some(n) = item.as_i64() {
                        all_tag_names.get(&(n as i32)).cloned()
                    } else if let Some(s) = item.as_str() {
                        let s = s.trim();
                        if !s.is_empty() && s.chars().all(|c| c.is_ascii_digit()) {
                            s.parse::<i32>()
                                .ok()
                                .and_then(|tid| all_tag_names.get(&tid).cloned())
                        } else if !s.is_empty() {
                            Some(s.to_lowercase())
                        } else {
                            None
                        }
                    } else {
                        None
                    };
                    if let Some(nv) = name_val {
                        if !names.contains(&nv) {
                            names.push(nv);
                        }
                    }
                }
                if !names.is_empty() {
                    names.sort();
                    let v = json!(names);
                    if !resolved.contains(&v) {
                        resolved.push(v);
                    }
                }
            }
        }
        implied_by_media
            .entry(mid)
            .or_default()
            .insert(tname, resolved);
    }

    let mut media_list = Vec::new();
    for m in &media_rows {
        let rel_path = if let Some(r) = m.path.strip_prefix("media/original/") {
            r.to_string()
        } else if let Some(r) = m.path.strip_prefix("media/") {
            r.to_string()
        } else {
            m.filename.clone()
        };
        media_list.push(json!({
            "filename": m.filename,
            "hash": m.hash,
            "phash": normalize_phash(m.phash.as_deref()),
            "file_type": m.file_type,
            "mime_type": m.mime_type,
            "file_size": m.file_size,
            "width": m.width,
            "height": m.height,
            "duration": m.duration,
            "rating": m.rating,
            "source": m.source,
            "description": m.description,
            "description_enlarged": m.description_enlarged.unwrap_or(false),
            "uploaded_at": opt_iso(&Some(m.uploaded_at)),
            "custom_date": opt_iso(&m.custom_date.or(Some(m.uploaded_at))),
            "is_shared": m.is_shared.unwrap_or(false),
            "share_uuid": m.share_uuid,
            "share_ai_metadata": m.share_ai_metadata.unwrap_or(false),
            "share_language": m.share_language,
            "transcoded_path": m.transcoded_path,
            "tags": tags_by_media.get(&m.id).cloned().unwrap_or_default(),
            "implied_tags": implied_by_media.get(&m.id).cloned().unwrap_or_default(),
            "archive_path": format!("media/{}", rel_path),
            "parent_hash": parent_hash_by_id.get(&m.id).cloned().flatten(),
            "parent_sort_position": m.parent_sort_position,
        }));
    }

    // Tag implications
    let imp_rows: Vec<(i32, Option<Value>, Option<DateTime<Utc>>)> = sqlx::query_as(
        "SELECT id, target_tag_patterns, created_at FROM blombooru_tag_implications ORDER BY id",
    )
    .fetch_all(pool)
    .await
    .unwrap_or_default();
    // Batch the per-implication target/implied name lookups.
    let imp_target_rows: Vec<(i32, String)> = sqlx::query_as(
        "SELECT x.implication_id, t.name FROM blombooru_implication_targets x JOIN blombooru_tags t ON t.id = x.tag_id ORDER BY x.implication_id, t.name",
    )
    .fetch_all(pool)
    .await
    .unwrap_or_default();
    let mut targets_by_imp: HashMap<i32, Vec<String>> = HashMap::new();
    for (imp_id, name) in imp_target_rows {
        targets_by_imp.entry(imp_id).or_default().push(name);
    }
    let imp_implied_rows: Vec<(i32, String)> = sqlx::query_as(
        "SELECT x.implication_id, t.name FROM blombooru_implication_implied x JOIN blombooru_tags t ON t.id = x.tag_id ORDER BY x.implication_id, t.name",
    )
    .fetch_all(pool)
    .await
    .unwrap_or_default();
    let mut implied_by_imp: HashMap<i32, Vec<String>> = HashMap::new();
    for (imp_id, name) in imp_implied_rows {
        implied_by_imp.entry(imp_id).or_default().push(name);
    }
    let mut implications_list = Vec::new();
    for (imp_id, patterns, created_at) in imp_rows {
        let target_tags = targets_by_imp.remove(&imp_id).unwrap_or_default();
        let implied_tags = implied_by_imp.remove(&imp_id).unwrap_or_default();
        implications_list.push(json!({
            "target_tags": target_tags,
            "target_tag_patterns": patterns.unwrap_or_else(|| json!([])),
            "implied_tags": implied_tags,
            "created_at": opt_iso(&created_at),
        }));
    }

    // Booru config
    let booru_rows: Vec<(String, Option<String>, Option<String>, Option<DateTime<Utc>>, Option<DateTime<Utc>>)> =
        sqlx::query_as("SELECT domain, username, api_key, created_at, updated_at FROM blombooru_booru_config ORDER BY domain")
            .fetch_all(pool)
            .await
            .unwrap_or_default();
    let booru_config_list: Vec<Value> = booru_rows
        .iter()
        .map(|(d, u, k, c, up)| {
            json!({
                "domain": d, "username": u, "api_key": k,
                "created_at": opt_iso(c), "updated_at": opt_iso(up),
            })
        })
        .collect();

    // Custom themes (registry map -> list, upstream get_all shape)
    let settings = state.settings.read().await;
    let base_dir = settings.base_dir.clone();
    let themes_meta_path = settings.data_dir().join("custom_themes.json");
    let bg_dir = settings.custom_backgrounds_dir();
    let mut custom_themes_list: Vec<Value> = Vec::new();
    if let Ok(text) = std::fs::read_to_string(&themes_meta_path) {
        if let Ok(Value::Object(map)) = serde_json::from_str::<Value>(&text) {
            for (tid, meta) in map {
                let mut entry = meta.clone();
                if entry.as_object_mut().is_some() {
                    entry["id"] = json!(tid);
                    if entry.get("created_at").is_none() {
                        entry["created_at"] = json!(iso(&Utc::now()));
                    }
                    custom_themes_list.push(entry);
                }
            }
        }
    }

    // Settings export (minus sensitive/host keys)
    let settings_path = base_dir.join("data/settings.json");
    let mut app_settings: Value = std::fs::read_to_string(&settings_path)
        .ok()
        .and_then(|t| serde_json::from_str(&t).ok())
        .unwrap_or_else(|| json!({}));
    if let Some(obj) = app_settings.as_object_mut() {
        for key in [
            "secret_key",
            "database",
            "redis",
            "shared_tags",
            "first_run",
        ] {
            obj.remove(key);
        }
    }
    // Custom background augmentation (upstream: sanitize first, then
    // uploaded-file branch, else media_id -> media_hash branch).
    if let Some(bg) = app_settings.get("custom_background").cloned() {
        let mut bg = sanitize_bg(&bg);
        let uploaded = bg
            .get("uploaded_filename")
            .and_then(Value::as_str)
            .map(|s| s.to_string());
        if let Some(uploaded) = uploaded {
            let p = bg_dir.join(&uploaded);
            let is_real_file = std::fs::symlink_metadata(&p)
                .map(|m| m.is_file())
                .unwrap_or(false);
            if is_real_file {
                if let Ok(bytes) = std::fs::read(&p) {
                    bg["uploaded_sha256"] = json!(hex::encode(sha2::Sha256::digest(&bytes)));
                }
                bg["uploaded_archive_path"] = json!(format!("custom_backgrounds/{}", uploaded));
                bg["media_id"] = Value::Null;
            } else {
                bg["uploaded_filename"] = Value::Null;
                bg["enabled"] = json!(false);
            }
        } else if let Some(mid) = bg.get("media_id").and_then(Value::as_i64) {
            let hash: Option<String> =
                sqlx::query_scalar("SELECT hash FROM blombooru_media WHERE id = $1")
                    .bind(mid as i32)
                    .fetch_optional(pool)
                    .await
                    .ok()
                    .flatten()
                    .flatten();
            if let Some(h) = hash {
                bg["media_hash"] = json!(h);
            }
        }
        app_settings["custom_background"] = bg;
    }
    drop(settings);

    json!({
        "version": APP_VERSION,
        "schema_version": SCHEMA_VERSION,
        "type": "full_backup",
        "exported_at": iso(&Utc::now()),
        "media": media_list,
        "albums": album_list,
        "tag_implications": implications_list,
        "booru_config": booru_config_list,
        "custom_themes": custom_themes_list,
        "settings": app_settings,
    })
}

fn is_valid_bg_filename(name: &str) -> bool {
    // bg_[0-9a-f]{16,64}.(jpg|png|webp|gif|avif)
    let Some((stem, ext)) = name.rsplit_once('.') else {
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

/// Upstream `sanitize_custom_background_dict` port: exact 12-key output,
/// filename/media-id validation, numeric clamps, size whitelist.
fn sanitize_bg(bg: &Value) -> Value {
    let defaults = json!({
        "enabled": false, "media_id": null, "uploaded_filename": null,
        "blur": 10, "brightness": 100, "saturation": 65, "contrast": 100,
        "zoom": 100, "size": "cover", "position_x": 50, "position_y": 50, "opacity": 25,
    });
    let Some(src) = bg.as_object() else {
        return defaults;
    };
    let get = |k: &str| src.get(k).unwrap_or(&defaults[k]);
    let clamp_int = |v: &Value, lo: i64, hi: i64, fb: i64| -> i64 {
        if v.is_boolean() {
            return fb;
        }
        let n: Option<i64> = match v {
            Value::Number(n) => n.as_f64().map(|f| f as i64),
            Value::String(s) => s.trim().parse::<f64>().ok().map(|f| f as i64),
            _ => None,
        };
        match n {
            Some(x) => x.clamp(lo, hi),
            None => fb,
        }
    };
    let uploaded = get("uploaded_filename")
        .as_str()
        .filter(|f| is_valid_bg_filename(f))
        .map(|s| s.to_string());
    let mut media_id: Option<i64> = match get("media_id") {
        Value::Null | Value::Bool(_) => None,
        Value::Number(n) => n.as_i64().filter(|i| *i > 0),
        Value::String(s) => s.trim().parse::<i64>().ok().filter(|i| *i > 0),
        _ => None,
    };
    if uploaded.is_some() {
        media_id = None;
    }
    let size = get("size")
        .as_str()
        .filter(|s| ["cover", "contain", "tile", "auto"].contains(s))
        .unwrap_or("cover");
    json!({
        "enabled": get("enabled").as_bool().unwrap_or(false),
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

/// Upstream `_validate_image` equivalent for custom-background restores:
/// blocked markup prefixes, format must match extension, dimension/pixel
/// limits, animated frame cap. (AVIF: the `image` crate build cannot decode
/// it, so it is accepted on the ISO-BMFF `ftyp` brand check only.)
fn validate_bg_image(bytes: &[u8], fname: &str) -> bool {
    if bytes.is_empty() || bytes.len() as u64 > MAX_BACKGROUND_BYTES {
        return false;
    }
    let head: Vec<u8> = bytes[..bytes.len().min(512)]
        .iter()
        .skip_while(|b| b.is_ascii_whitespace())
        .take(16)
        .map(|b| b.to_ascii_lowercase())
        .collect();
    for blocked in [&b"<svg"[..], b"<?xml", b"<!doctype", b"<html", b"<script"] {
        if head.starts_with(blocked) {
            return false;
        }
    }
    let ext = fname.rsplit_once('.').map(|(_, e)| e).unwrap_or("");
    if ext == "avif" {
        return bytes.len() >= 12
            && &bytes[4..8] == b"ftyp"
            && (&bytes[8..12] == b"avif" || &bytes[8..12] == b"avis");
    }
    let Ok(reader) = image::ImageReader::new(Cursor::new(bytes)).with_guessed_format() else {
        return false;
    };
    let expected = match ext {
        "jpg" => image::ImageFormat::Jpeg,
        "png" => image::ImageFormat::Png,
        "webp" => image::ImageFormat::WebP,
        "gif" => image::ImageFormat::Gif,
        _ => return false,
    };
    if reader.format() != Some(expected) {
        return false;
    }
    let Ok((w, h)) = reader.into_dimensions() else {
        return false;
    };
    if w == 0 || h == 0 || w > 16384 || h > 16384 || (w as u64) * (h as u64) > 64_000_000 {
        return false;
    }
    if ext == "gif" {
        use image::AnimationDecoder;
        if let Ok(decoder) = image::codecs::gif::GifDecoder::new(Cursor::new(bytes)) {
            if decoder.into_frames().take(1001).count() > 1000 {
                return false;
            }
        }
    }
    true
}

// ---------------------------------------------------------------------------
// Export handlers
// ---------------------------------------------------------------------------

pub async fn backup_tags(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Query(params): Query<HashMap<String, String>>,
) -> Response {
    if let Err(r) = admin(&state, &headers, &params).await {
        return r;
    }
    let pool = match pool(&state).await {
        Ok(p) => p,
        Err(r) => return r,
    };
    let csv = tags_csv_text(&pool).await;
    let ts = chrono::Utc::now().format("%Y%m%d%H%M%S");
    let mut resp = csv.into_response();
    resp.headers_mut()
        .insert(header::CONTENT_TYPE, "text/csv".parse().unwrap());
    resp.headers_mut().insert(
        header::CONTENT_DISPOSITION,
        format!("attachment; filename=blombooru_tags-{}.csv", ts)
            .parse()
            .unwrap(),
    );
    resp
}

pub async fn backup_media(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Query(params): Query<HashMap<String, String>>,
) -> Response {
    if let Err(r) = admin(&state, &headers, &params).await {
        return r;
    }
    let original_dir = state.settings.read().await.original_dir();
    // Walking the media tree and copying every file into the ZIP is blocking
    // work; keep it off the request task.
    let built = tokio::task::spawn_blocking(move || -> Result<PathBuf, &'static str> {
        let entries = collect_media_files(&original_dir);
        let (tmp, file) =
            create_temp_file("media-backup", ".zip").map_err(|_| "Failed to create backup file")?;
        {
            let mut zw = zip::ZipWriter::new(file);
            for (arcname, path) in &entries {
                let _ = write_stored_file(&mut zw, arcname, path);
            }
            if let Err(e) = zw.finish() {
                tracing::error!("media backup zip finish failed: {}", e);
                let _ = std::fs::remove_file(&tmp);
                return Err("Backup generation failed");
            }
        }
        Ok(tmp)
    })
    .await;
    match built {
        Ok(Ok(tmp)) => serve_temp_zip(tmp, zip_filename("blombooru_media_backup")),
        Ok(Err(detail)) => err(StatusCode::INTERNAL_SERVER_ERROR, detail),
        Err(_) => err(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Backup generation failed",
        ),
    }
}

pub async fn backup_full(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Query(params): Query<HashMap<String, String>>,
) -> Response {
    if let Err(r) = admin(&state, &headers, &params).await {
        return r;
    }
    let pool = match pool(&state).await {
        Ok(p) => p,
        Err(r) => return r,
    };
    let (original_dir, themes_dir, bg_dir, bg_uploaded) = {
        let s = state.settings.read().await;
        let uploaded = s
            .custom_background()
            .get("uploaded_filename")
            .and_then(Value::as_str)
            .map(|v| v.to_string());
        (
            s.original_dir(),
            s.custom_themes_dir(),
            s.custom_backgrounds_dir(),
            uploaded,
        )
    };
    let metadata = build_backup_json(&pool, &state).await;
    let csv_rows = tags_csv_rows(&pool).await;
    let metadata_text = serde_json::to_string_pretty(&metadata).unwrap_or_else(|_| "{}".into());

    // ZIP assembly (tags.csv rows, backup.json, themes, background and every
    // media file) is blocking file IO; run it off the request task.
    let built = tokio::task::spawn_blocking(move || -> Result<PathBuf, &'static str> {
        let (tmp, file) =
            create_temp_file("full-backup", ".zip").map_err(|_| "Failed to create backup file")?;
        let mut ok = true;
        {
            let mut zw = zip::ZipWriter::new(file);
            let opts = zip::write::SimpleFileOptions::default()
                .compression_method(zip::CompressionMethod::Stored);
            if zw.start_file("tags.csv", opts).is_err() {
                ok = false;
            }
            if ok && write_tags_csv(&csv_rows, &mut zw).is_err() {
                ok = false;
            }
            if ok && write_stored_bytes(&mut zw, "backup.json", metadata_text.as_bytes()).is_err()
            {
                ok = false;
            }
            if ok {
                if let Ok(entries) = std::fs::read_dir(&themes_dir) {
                    for entry in entries.flatten() {
                        let p = entry.path();
                        if p.is_file() && p.extension().map(|e| e == "css").unwrap_or(false) {
                            let name = p
                                .file_name()
                                .map(|s| s.to_string_lossy().into_owned())
                                .unwrap_or_default();
                            let _ = write_stored_file(
                                &mut zw,
                                &format!("custom_themes/{}", name),
                                &p,
                            );
                        }
                    }
                }
                if let Some(uploaded) = &bg_uploaded {
                    if is_valid_bg_filename(uploaded) {
                        let p = bg_dir.join(uploaded);
                        if p.is_file() {
                            let _ = write_stored_file(
                                &mut zw,
                                &format!("custom_backgrounds/{}", uploaded),
                                &p,
                            );
                        }
                    }
                }
                for (arcname, path) in collect_media_files(&original_dir) {
                    let _ = write_stored_file(&mut zw, &arcname, &path);
                }
            }
            if zw.finish().is_err() {
                ok = false;
            }
        }
        if !ok {
            let _ = std::fs::remove_file(&tmp);
            return Err("Backup generation failed");
        }
        Ok(tmp)
    })
    .await;
    match built {
        Ok(Ok(tmp)) => serve_temp_zip(tmp, zip_filename("blombooru_full_backup")),
        Ok(Err(detail)) => err(StatusCode::INTERNAL_SERVER_ERROR, detail),
        Err(_) => err(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Backup generation failed",
        ),
    }
}

// ---------------------------------------------------------------------------
// Import helpers
// ---------------------------------------------------------------------------

fn sanitize_rel_dest(entry: &str) -> Option<String> {
    // Strip "media/" prefix; reject absolute paths and traversal.
    let rel = entry.strip_prefix("media/").unwrap_or(entry);
    let mut parts: Vec<&str> = Vec::new();
    for comp in Path::new(rel).components() {
        match comp {
            Component::Normal(os) => parts.push(os.to_str()?),
            Component::CurDir => {}
            _ => return None,
        }
    }
    if parts.is_empty() {
        None
    } else {
        Some(parts.join("/"))
    }
}

fn unique_dest(target: &Path) -> PathBuf {
    if !target.exists() {
        return target.to_path_buf();
    }
    let nanos = chrono::Utc::now().timestamp_nanos_opt().unwrap_or(0);
    let suffix = format!(
        "{:08x}",
        ((nanos as u64) ^ (std::process::id() as u64 * 2654435761)) & 0xffff_ffff
    );
    let stem = target
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_default();
    let ext = target
        .extension()
        .map(|e| format!(".{}", e.to_string_lossy()))
        .unwrap_or_default();
    target.with_file_name(format!("{}_{}{}", stem, suffix, ext))
}

async fn gen_import_thumb(
    pool: &PgPool,
    base: &Path,
    media_id: i32,
    src: &Path,
    file_type: &str,
) -> Option<String> {
    let thumb_dir = base.join("media/thumbnails");
    let _ = tokio::fs::create_dir_all(&thumb_dir).await;
    let stem = src
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| "thumb".into());
    let thumb_name = format!("{}.webp", stem);
    let thumb_path = thumb_dir.join(&thumb_name);
    let ok = if file_type == "video" {
        probe_video(src, &thumb_path).await.3
    } else {
        let (sp, tp) = (src.to_path_buf(), thumb_path.clone());
        tokio::task::spawn_blocking(move || probe_image(&sp, &tp))
            .await
            .map(|(_, _, ok)| ok)
            .unwrap_or(false)
    };
    if ok && thumb_path.exists() {
        let rel = format!("media/thumbnails/{}", thumb_name);
        let _ = sqlx::query("UPDATE blombooru_media SET thumbnail_path = $1 WHERE id = $2")
            .bind(&rel)
            .bind(media_id)
            .execute(pool)
            .await;
        Some(rel)
    } else {
        // Do not delete on failure: the same-stem file may belong to
        // another media item. It stays an unreferenced orphan.
        None
    }
}

fn resolve_groups_to_ids(
    groups: &Value,
    tags: &HashMap<String, i32>,
    aliases: &HashMap<String, i32>,
) -> Vec<Value> {
    let Some(arr) = groups.as_array() else {
        return Vec::new();
    };
    let mut out: Vec<Value> = Vec::new();
    for grp in arr {
        let Some(items) = grp.as_array() else {
            continue;
        };
        let mut ids: Vec<i32> = Vec::new();
        for item in items {
            let tid: Option<i32> = if let Some(n) = item.as_i64() {
                Some(n as i32)
            } else if let Some(s) = item.as_str() {
                let norm = s.trim().to_lowercase();
                if norm.is_empty() {
                    None
                } else if let Some(id) = tags
                    .get(&norm)
                    .copied()
                    .or_else(|| aliases.get(&norm).copied())
                {
                    Some(id)
                } else if norm.chars().all(|c| c.is_ascii_digit()) {
                    norm.parse::<i32>().ok()
                } else {
                    None
                }
            } else {
                None
            };
            if let Some(t) = tid {
                if !ids.contains(&t) {
                    ids.push(t);
                }
            }
        }
        if !ids.is_empty() {
            ids.sort_unstable();
            let v = json!(ids);
            if !out.contains(&v) {
                out.push(v);
            }
        }
    }
    out
}

async fn refresh_tag_maps(pool: &PgPool) -> (HashMap<String, i32>, HashMap<String, i32>) {
    let tags: HashMap<String, i32> =
        sqlx::query_as::<_, (String, i32)>("SELECT name, id FROM blombooru_tags")
            .fetch_all(pool)
            .await
            .unwrap_or_default()
            .into_iter()
            .collect();
    let aliases: HashMap<String, i32> = sqlx::query_as::<_, (String, i32)>(
        "SELECT alias_name, target_tag_id FROM blombooru_tag_aliases",
    )
    .fetch_all(pool)
    .await
    .unwrap_or_default()
    .into_iter()
    .collect();
    (tags, aliases)
}

async fn get_or_create_tag_id(
    pool: &PgPool,
    name: &str,
    tags: &mut HashMap<String, i32>,
) -> Option<i32> {
    if let Some(id) = tags.get(name) {
        return Some(*id);
    }
    let _ = sqlx::query("INSERT INTO blombooru_tags (name, category, post_count) VALUES ($1, 'general'::tagcategoryenum, 0) ON CONFLICT (name) DO NOTHING")
        .bind(name)
        .execute(pool)
        .await;
    let id: Option<i32> = sqlx::query_scalar("SELECT id FROM blombooru_tags WHERE name = $1")
        .bind(name)
        .fetch_optional(pool)
        .await
        .ok()
        .flatten();
    if let Some(i) = id {
        tags.insert(name.to_string(), i);
    }
    id
}

async fn import_tags_logical(pool: &PgPool, tags: &[Value], aliases: &[Value]) {
    let (mut tag_map, mut alias_map) = refresh_tag_maps(pool).await;

    // Existing tags get their rating updated (last occurrence wins, like the
    // old sequential loop); unknown tags are inserted in one batch.
    let mut rating_updates: HashMap<String, String> = HashMap::new();
    let mut new_tags: Vec<(String, String, String, i32)> = Vec::new();
    let mut new_seen: HashSet<String> = HashSet::new();
    for t in tags {
        let name = t
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_lowercase();
        if name.is_empty() {
            continue;
        }
        // Upstream normalize_tag_rating: case-insensitive full names;
        // "none"/"" -> NULL (explicit), invalid -> ignored entirely.
        let (rating, has_rating): (Option<&str>, bool) = match t.get("rating") {
            None | Some(Value::Null) => (None, false),
            Some(Value::String(s)) => match s.trim().to_lowercase().as_str() {
                "none" | "" => (None, true),
                "safe" => (Some("safe"), true),
                "questionable" => (Some("questionable"), true),
                "explicit" => (Some("explicit"), true),
                _ => (None, false),
            },
            Some(_) => (None, false),
        };
        if tag_map.contains_key(&name) {
            if has_rating {
                rating_updates.insert(name, rating.unwrap_or("").to_string());
            }
        } else if new_seen.insert(name.clone()) {
            let category = t
                .get("category")
                .and_then(Value::as_str)
                .unwrap_or("general");
            let category =
                if ["general", "artist", "character", "copyright", "meta"].contains(&category) {
                    category
                } else {
                    "general"
                };
            let post_count = t.get("post_count").and_then(Value::as_i64).unwrap_or(0) as i32;
            new_tags.push((
                name,
                category.to_string(),
                rating.unwrap_or("").to_string(),
                post_count,
            ));
        } else if has_rating {
            // A later entry for a tag created earlier in this batch: the old
            // loop applied its rating update after the insert.
            rating_updates.insert(name, rating.unwrap_or("").to_string());
        }
    }
    if !new_tags.is_empty() {
        let names: Vec<String> = new_tags.iter().map(|t| t.0.clone()).collect();
        let categories: Vec<String> = new_tags.iter().map(|t| t.1.clone()).collect();
        let ratings: Vec<String> = new_tags.iter().map(|t| t.2.clone()).collect();
        let counts: Vec<i32> = new_tags.iter().map(|t| t.3).collect();
        let _ = sqlx::query(
            "INSERT INTO blombooru_tags (name, category, rating, post_count) \
             SELECT u.name, u.category::tagcategoryenum, NULLIF(u.rating, '')::ratingenum, u.post_count \
             FROM UNNEST($1::text[], $2::text[], $3::text[], $4::int[]) AS u(name, category, rating, post_count) \
             ON CONFLICT (name) DO NOTHING",
        )
        .bind(&names)
        .bind(&categories)
        .bind(&ratings)
        .bind(&counts)
        .execute(pool)
        .await;
        let rows: Vec<(String, i32)> =
            sqlx::query_as("SELECT name, id FROM blombooru_tags WHERE name = ANY($1)")
                .bind(&names)
                .fetch_all(pool)
                .await
                .unwrap_or_default();
        for (name, id) in rows {
            tag_map.insert(name, id);
        }
    }
    // Applied after the batch insert so a later duplicate entry's rating also
    // lands on a tag created earlier in this run.
    if !rating_updates.is_empty() {
        let names: Vec<String> = rating_updates.keys().cloned().collect();
        let ratings: Vec<String> = names.iter().map(|n| rating_updates[n].clone()).collect();
        let _ = sqlx::query(
            "UPDATE blombooru_tags SET rating = NULLIF(u.rating, '')::ratingenum \
             FROM UNNEST($1::text[], $2::text[]) AS u(name, rating) \
             WHERE blombooru_tags.name = u.name",
        )
        .bind(&names)
        .bind(&ratings)
        .execute(pool)
        .await;
    }

    let mut pending_aliases: Vec<(String, i32)> = Vec::new();
    let mut pending_seen: HashSet<String> = HashSet::new();
    for a in aliases {
        let name = a
            .get("alias_name")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_lowercase();
        let target = a
            .get("target_tag")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_lowercase();
        if name.is_empty()
            || name == target
            || alias_map.contains_key(&name)
            || tag_map.contains_key(&name)
        {
            continue;
        }
        let Some(tid) = tag_map.get(&target).copied() else {
            continue;
        };
        if !pending_seen.insert(name.clone()) {
            continue;
        }
        pending_aliases.push((name, tid));
    }
    if !pending_aliases.is_empty() {
        let names: Vec<String> = pending_aliases.iter().map(|a| a.0.clone()).collect();
        let tids: Vec<i32> = pending_aliases.iter().map(|a| a.1).collect();
        let _ = sqlx::query(
            "INSERT INTO blombooru_tag_aliases (alias_name, target_tag_id) \
             SELECT u.alias, u.target FROM UNNEST($1::text[], $2::int[]) AS u(alias, target) \
             ON CONFLICT (alias_name) DO NOTHING",
        )
        .bind(&names)
        .bind(&tids)
        .execute(pool)
        .await;
        for (name, tid) in pending_aliases {
            alias_map.insert(name, tid);
        }
    }
}

/// One media row prepared for insertion by `import_media`.
struct ImportMediaItem {
    idx: usize,
    file_hash: String,
    target: PathBuf,
    stored_name: String,
    rel_path: String,
    transcoded_rel: Option<String>,
    phash: Option<String>,
    file_type: String,
    mime_type: Option<String>,
    file_size: i64,
    width: Option<i32>,
    height: Option<i32>,
    duration: Option<f64>,
    rating: String,
    source: Option<String>,
    description: Option<String>,
    description_enlarged: bool,
    uploaded_at: DateTime<Utc>,
    custom_date: DateTime<Utc>,
    is_shared: bool,
    share_uuid: Option<String>,
    share_ai_metadata: bool,
    share_language: Option<String>,
}

const MEDIA_INSERT_BATCH: usize = 100;

/// Single-row insert, used as the fallback when a batch fails.
async fn insert_one_media(pool: &PgPool, item: &ImportMediaItem) -> Result<i32, sqlx::Error> {
    sqlx::query_scalar::<_, i32>(
        "INSERT INTO blombooru_media \
         (filename, path, transcoded_path, hash, phash, file_type, mime_type, file_size, width, height, duration, \
          rating, source, description, description_enlarged, uploaded_at, custom_date, is_shared, share_uuid, share_ai_metadata, share_language) \
         VALUES ($1,$2,$3,$4,$5,$6::filetypeenum,$7,$8,$9,$10,$11,$12::ratingenum,$13,$14,$15,$16,$17,$18,$19,$20,$21) RETURNING id",
    )
    .bind(&item.stored_name)
    .bind(&item.rel_path)
    .bind(&item.transcoded_rel)
    .bind(&item.file_hash)
    .bind(&item.phash)
    .bind(&item.file_type)
    .bind(&item.mime_type)
    .bind(&item.file_size)
    .bind(&item.width)
    .bind(&item.height)
    .bind(&item.duration)
    .bind(&item.rating)
    .bind(&item.source)
    .bind(&item.description)
    .bind(&item.description_enlarged)
    .bind(&item.uploaded_at)
    .bind(&item.custom_date)
    .bind(&item.is_shared)
    .bind(&item.share_uuid)
    .bind(&item.share_ai_metadata)
    .bind(&item.share_language)
    .fetch_one(pool)
    .await
}

/// Insert one prepared batch and record the resulting ids. All columns are
/// supplied through parallel `UNNEST` arrays; `RETURNING id, hash` is mapped
/// back by hash. `blombooru_media.hash` has a unique index and the caller
/// never puts the same hash in a batch twice, so the mapping is unambiguous.
/// Media with a NULL/missing hash never reach here (they are skipped before
/// extraction, exactly like the old per-row loop).
async fn flush_media_batch(
    pool: &PgPool,
    batch: &mut Vec<ImportMediaItem>,
    existing_hashes: &mut HashSet<String>,
    imported: &mut i64,
    inserted: &mut Vec<(ImportMediaItem, i32)>,
) {
    if batch.is_empty() {
        return;
    }
    let items = std::mem::take(batch);
    let filenames: Vec<String> = items.iter().map(|i| i.stored_name.clone()).collect();
    let paths: Vec<String> = items.iter().map(|i| i.rel_path.clone()).collect();
    let transcoded: Vec<Option<String>> =
        items.iter().map(|i| i.transcoded_rel.clone()).collect();
    let hashes: Vec<String> = items.iter().map(|i| i.file_hash.clone()).collect();
    let phashes: Vec<Option<String>> = items.iter().map(|i| i.phash.clone()).collect();
    let file_types: Vec<String> = items.iter().map(|i| i.file_type.clone()).collect();
    let mime_types: Vec<Option<String>> = items.iter().map(|i| i.mime_type.clone()).collect();
    let file_sizes: Vec<i64> = items.iter().map(|i| i.file_size).collect();
    let widths: Vec<Option<i32>> = items.iter().map(|i| i.width).collect();
    let heights: Vec<Option<i32>> = items.iter().map(|i| i.height).collect();
    let durations: Vec<Option<f64>> = items.iter().map(|i| i.duration).collect();
    let ratings: Vec<String> = items.iter().map(|i| i.rating.clone()).collect();
    let sources: Vec<Option<String>> = items.iter().map(|i| i.source.clone()).collect();
    let descriptions: Vec<Option<String>> = items.iter().map(|i| i.description.clone()).collect();
    let enlarged: Vec<bool> = items.iter().map(|i| i.description_enlarged).collect();
    let uploaded: Vec<DateTime<Utc>> = items.iter().map(|i| i.uploaded_at.clone()).collect();
    let custom: Vec<DateTime<Utc>> = items.iter().map(|i| i.custom_date.clone()).collect();
    let shared: Vec<bool> = items.iter().map(|i| i.is_shared).collect();
    let share_uuids: Vec<Option<String>> = items.iter().map(|i| i.share_uuid.clone()).collect();
    let share_ai: Vec<bool> = items.iter().map(|i| i.share_ai_metadata).collect();
    let share_langs: Vec<Option<String>> = items.iter().map(|i| i.share_language.clone()).collect();
    let batch_res = sqlx::query_as::<_, (i32, Option<String>)>(
        "INSERT INTO blombooru_media \
         (filename, path, transcoded_path, hash, phash, file_type, mime_type, file_size, width, height, duration, \
          rating, source, description, description_enlarged, uploaded_at, custom_date, is_shared, share_uuid, share_ai_metadata, share_language) \
         SELECT u.filename, u.path, u.transcoded_path, u.hash, u.phash, u.file_type::filetypeenum, u.mime_type, u.file_size, \
                u.width, u.height, u.duration, u.rating::ratingenum, u.source, u.description, u.description_enlarged, \
                u.uploaded_at, u.custom_date, u.is_shared, u.share_uuid, u.share_ai_metadata, u.share_language \
         FROM UNNEST($1::text[], $2::text[], $3::text[], $4::text[], $5::text[], $6::text[], $7::text[], $8::bigint[], \
                     $9::int[], $10::int[], $11::double precision[], $12::text[], $13::text[], $14::text[], $15::bool[], \
                     $16::timestamptz[], $17::timestamptz[], $18::bool[], $19::text[], $20::bool[], $21::text[]) \
              AS u(filename, path, transcoded_path, hash, phash, file_type, mime_type, file_size, width, height, duration, \
                   rating, source, description, description_enlarged, uploaded_at, custom_date, is_shared, share_uuid, \
                   share_ai_metadata, share_language) \
         RETURNING id, hash",
    )
    .bind(&filenames)
    .bind(&paths)
    .bind(&transcoded)
    .bind(&hashes)
    .bind(&phashes)
    .bind(&file_types)
    .bind(&mime_types)
    .bind(&file_sizes)
    .bind(&widths)
    .bind(&heights)
    .bind(&durations)
    .bind(&ratings)
    .bind(&sources)
    .bind(&descriptions)
    .bind(&enlarged)
    .bind(&uploaded)
    .bind(&custom)
    .bind(&shared)
    .bind(&share_uuids)
    .bind(&share_ai)
    .bind(&share_langs)
    .fetch_all(pool)
    .await;
    match batch_res {
        Ok(rows) => {
            let mut by_hash: HashMap<String, i32> = rows
                .into_iter()
                .filter_map(|(id, hash)| hash.map(|h| (h, id)))
                .collect();
            let missing: Vec<String> = items
                .iter()
                .filter(|i| !by_hash.contains_key(&i.file_hash))
                .map(|i| i.file_hash.clone())
                .collect();
            if !missing.is_empty() {
                // The insert succeeded, so every row exists; recover ids by
                // hash rather than treating a mapping miss as a failure and
                // deleting a file that is already referenced.
                let rows: Vec<(i32, Option<String>)> =
                    sqlx::query_as("SELECT id, hash FROM blombooru_media WHERE hash = ANY($1)")
                        .bind(&missing)
                        .fetch_all(pool)
                        .await
                        .unwrap_or_default();
                for (id, hash) in rows {
                    if let Some(hash) = hash {
                        by_hash.insert(hash, id);
                    }
                }
            }
            for item in items {
                if let Some(id) = by_hash.get(&item.file_hash).copied() {
                    existing_hashes.insert(item.file_hash.clone());
                    *imported += 1;
                    inserted.push((item, id));
                }
            }
        }
        Err(_) => {
            // One bad row must not fail the whole batch: retry row by row so
            // each row keeps the old fail/remove-its-own-file semantics.
            for item in items {
                match insert_one_media(pool, &item).await {
                    Ok(id) => {
                        existing_hashes.insert(item.file_hash.clone());
                        *imported += 1;
                        inserted.push((item, id));
                    }
                    Err(_) => {
                        let _ = std::fs::remove_file(&item.target);
                    }
                }
            }
        }
    }
}

async fn import_media(
    pool: &PgPool,
    state: &Arc<AppState>,
    zip_path: &Path,
    names: &HashSet<String>,
    names_ordered: &[String],
    media_list: &[Value],
) -> Value {
    let base = state.settings.read().await.base_dir.clone();
    let original_dir = base.join("media/original");
    let mut existing_hashes: HashSet<String> =
        sqlx::query_scalar::<_, String>("SELECT hash FROM blombooru_media WHERE hash IS NOT NULL")
            .fetch_all(pool)
            .await
            .unwrap_or_default()
            .into_iter()
            .collect();
    let (mut all_tags, all_aliases) = refresh_tag_maps(pool).await;
    let (mut imported, mut skipped, mut affected_tags) = (0i64, 0i64, HashSet::<i32>::new());
    let mut parent_links: Vec<(i32, String, Option<i32>)> = Vec::new();

    // Archive order (upstream namelist order), not HashSet order: index the
    // first matching media entry per file name once instead of scanning the
    // full entry list for every media record.
    let mut entry_by_filename: HashMap<String, String> = HashMap::new();
    for n in names_ordered {
        if !n.starts_with("media/") {
            continue;
        }
        if let Some(f) = Path::new(n.as_str()).file_name() {
            entry_by_filename
                .entry(f.to_string_lossy().into_owned())
                .or_insert_with(|| n.clone());
        }
    }

    // Phase 1: choose the archive entry for each media record that will be
    // imported (same order and fallbacks as the old inline loop).
    let mut plans: Vec<(usize, String, String)> = Vec::new();
    for (idx, m) in media_list.iter().enumerate() {
        let Some(file_hash) = m
            .get("hash")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        else {
            continue;
        };
        if existing_hashes.contains(file_hash) {
            continue;
        }
        let filename = m
            .get("filename")
            .and_then(Value::as_str)
            .unwrap_or(file_hash);
        let entry_name: Option<String> = {
            let ap = m.get("archive_path").and_then(Value::as_str);
            if let Some(ap) = ap {
                if names.contains(ap) {
                    Some(ap.to_string())
                } else {
                    None
                }
            } else {
                None
            }
        }
        .or_else(|| entry_by_filename.get(filename).cloned())
        .or_else(|| {
            let cand = format!("media/{}", filename);
            if names.contains(&cand) {
                Some(cand)
            } else {
                None
            }
        });
        let Some(entry_name) = entry_name else {
            continue;
        };
        let Some(rel_dest) = sanitize_rel_dest(&entry_name) else {
            continue;
        };
        plans.push((idx, entry_name, rel_dest));
    }

    // Phase 2: ZIP reads and file writes are blocking; run them off the
    // request task on a second read handle to the same archive file.
    let zip_path = zip_path.to_path_buf();
    let extract_root = original_dir.clone();
    let extracted: HashMap<usize, (PathBuf, i64, String)> =
        tokio::task::spawn_blocking(move || {
            let mut out: HashMap<usize, (PathBuf, i64, String)> = HashMap::new();
            let Ok(file) = std::fs::File::open(&zip_path) else {
                return out;
            };
            let Ok(mut archive) = zip::ZipArchive::new(file) else {
                return out;
            };
            for (idx, entry_name, rel_dest) in plans {
                let target = unique_dest(&extract_root.join(&rel_dest));
                if let Some(parent) = target.parent() {
                    let _ = std::fs::create_dir_all(parent);
                }
                let Ok(mut e) = archive.by_name(&entry_name) else {
                    continue;
                };
                let Ok(mut out_file) = std::fs::File::create(&target) else {
                    continue;
                };
                match copy_capped(&mut e, &mut out_file, MAX_BACKUP_ENTRY_BYTES) {
                    Ok(n) => {
                        out.insert(idx, (target, n as i64, rel_dest));
                    }
                    Err(_) => {
                        let _ = std::fs::remove_file(&target);
                    }
                }
            }
            out
        })
        .await
        .unwrap_or_default();
    let mut extracted = extracted;

    // Phase 3a: insert media rows in batches. Records are prepared in
    // archive order; a batch is flushed when full or when the same hash
    // appears twice (the unique hash index needs the first outcome first).
    let mut inserted: Vec<(ImportMediaItem, i32)> = Vec::new();
    let mut batch: Vec<ImportMediaItem> = Vec::new();
    for (idx, m) in media_list.iter().enumerate() {
        let Some(file_hash) = m
            .get("hash")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        else {
            continue;
        };
        if existing_hashes.contains(file_hash) {
            // A duplicate hash later in the same backup was planned twice
            // (the set only grows on success): drop the redundant file.
            if let Some((target, _, _)) = extracted.remove(&idx) {
                let _ = std::fs::remove_file(&target);
            }
            skipped += 1;
            continue;
        }
        if batch.iter().any(|it| it.file_hash.as_str() == file_hash) {
            flush_media_batch(
                pool,
                &mut batch,
                &mut existing_hashes,
                &mut imported,
                &mut inserted,
            )
            .await;
            // The first occurrence is now resolved: skip this duplicate when
            // it succeeded, otherwise give it its own attempt.
            if existing_hashes.contains(file_hash) {
                if let Some((target, _, _)) = extracted.remove(&idx) {
                    let _ = std::fs::remove_file(&target);
                }
                skipped += 1;
                continue;
            }
        }
        let Some((target, extracted_size, rel_dest)) = extracted.remove(&idx) else {
            continue;
        };
        let filename = m
            .get("filename")
            .and_then(Value::as_str)
            .unwrap_or(file_hash);

        let file_type = m
            .get("file_type")
            .and_then(Value::as_str)
            .unwrap_or("image");
        let file_type = if ["video", "gif"].contains(&file_type) {
            file_type
        } else {
            "image"
        };
        // Transcode when required (upstream import behaviour).
        let mut transcoded_rel: Option<String> = None;
        if transcode_required(&target).await == Some(true) {
            let ext = transcode_target_ext(&target);
            // Upstream appends the target extension to the full original
            // filename (clip.mkv.mp4), derived from the actual target path.
            let actual_rel = target
                .strip_prefix(&original_dir)
                .map(|p| p.to_string_lossy().replace('\\', "/"))
                .unwrap_or_else(|_| rel_dest.clone());
            let dest_rel = format!("media/transcoded/{}{}", actual_rel, ext);
            let dest = base.join(&dest_rel);
            if run_ffmpeg_transcode(&target, &dest, file_type != "video").await {
                transcoded_rel = Some(dest_rel);
            }
        }

        let rating =
            crate::search::normalize_rating(m.get("rating").and_then(Value::as_str).unwrap_or(""))
                .unwrap_or("safe");
        let uploaded_at = m
            .get("uploaded_at")
            .and_then(Value::as_str)
            .and_then(parse_ts)
            .unwrap_or_else(Utc::now);
        let custom_date = m
            .get("custom_date")
            .and_then(Value::as_str)
            .and_then(parse_ts)
            .unwrap_or(uploaded_at);
        let file_size = m
            .get("file_size")
            .and_then(Value::as_i64)
            .unwrap_or(extracted_size);
        let rel_path = target
            .strip_prefix(&base)
            .map(|p| p.to_string_lossy().replace('\\', "/"))
            .unwrap_or_else(|_| format!("media/original/{}", rel_dest));
        let stored_name = target
            .file_name()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_else(|| filename.to_string());

        batch.push(ImportMediaItem {
            idx,
            file_hash: file_hash.to_string(),
            target,
            stored_name,
            rel_path,
            transcoded_rel,
            phash: normalize_phash(m.get("phash").and_then(Value::as_str)),
            file_type: file_type.to_string(),
            mime_type: m.get("mime_type").and_then(Value::as_str).map(str::to_string),
            file_size,
            width: m.get("width").and_then(Value::as_i64).map(|v| v as i32),
            height: m.get("height").and_then(Value::as_i64).map(|v| v as i32),
            duration: m.get("duration").and_then(Value::as_f64),
            rating: rating.to_string(),
            source: m.get("source").and_then(Value::as_str).map(str::to_string),
            description: m
                .get("description")
                .and_then(Value::as_str)
                .map(str::to_string),
            description_enlarged: m
                .get("description_enlarged")
                .and_then(Value::as_bool)
                .unwrap_or(false),
            uploaded_at,
            custom_date,
            is_shared: m.get("is_shared").and_then(Value::as_bool).unwrap_or(false),
            share_uuid: m
                .get("share_uuid")
                .and_then(Value::as_str)
                .map(str::to_string),
            share_ai_metadata: m
                .get("share_ai_metadata")
                .and_then(Value::as_bool)
                .unwrap_or(false),
            share_language: m
                .get("share_language")
                .and_then(Value::as_str)
                .map(str::to_string),
        });
        if batch.len() >= MEDIA_INSERT_BATCH {
            flush_media_batch(
                pool,
                &mut batch,
                &mut existing_hashes,
                &mut imported,
                &mut inserted,
            )
            .await;
        }
    }
    flush_media_batch(
        pool,
        &mut batch,
        &mut existing_hashes,
        &mut imported,
        &mut inserted,
    )
    .await;

    // Phase 3b: post-insert work in archive order (thumbnail, parent links,
    // tags), using the ids returned by the batched inserts.
    let mut thumb_jobs: Vec<(i32, PathBuf, String)> = Vec::new();
    for (item, media_id) in inserted {
        let m = &media_list[item.idx];
        // Thumbnail (from transcoded when present, like upstream). The actual
        // generation runs concurrently after this loop.
        let thumb_src = item
            .transcoded_rel
            .as_ref()
            .map(|r| base.join(r.replace('\\', "/")))
            .filter(|p| p.exists())
            .unwrap_or_else(|| item.target.clone());
        thumb_jobs.push((media_id, thumb_src, item.file_type.clone()));

        if let Some(parent_hash) = m
            .get("parent_hash")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        {
            parent_links.push((
                media_id,
                parent_hash.to_string(),
                m.get("parent_sort_position")
                    .and_then(Value::as_i64)
                    .map(|v| v as i32),
            ));
        }

        // Tags + implied bookkeeping. Existing names/aliases resolve from
        // the prefetched maps; unknown names are created in one batch per
        // media item instead of an insert+select per tag.
        let mut wanted: Vec<(String, bool, Value)> = Vec::new();
        if let Some(tags_arr) = m.get("tags").and_then(Value::as_array) {
            for entry in tags_arr {
                let (tname, e_implied, e_by) = if let Some(obj) = entry.as_object() {
                    (
                        obj.get("name")
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .to_string(),
                        obj.get("implied").and_then(Value::as_bool).unwrap_or(false),
                        obj.get("implied_by").cloned().unwrap_or_else(|| json!([])),
                    )
                } else {
                    (entry.as_str().unwrap_or("").to_string(), false, json!([]))
                };
                let norm = tname.trim().to_lowercase();
                if norm.is_empty() {
                    continue;
                }
                wanted.push((norm, e_implied, e_by));
            }
        }
        let missing: Vec<String> = {
            let mut seen: HashSet<&str> = HashSet::new();
            wanted
                .iter()
                .map(|(n, _, _)| n.as_str())
                .filter(|n| {
                    !all_tags.contains_key(*n)
                        && !all_aliases.contains_key(*n)
                        && seen.insert(*n)
                })
                .map(str::to_string)
                .collect()
        };
        if !missing.is_empty() {
            let _ = sqlx::query(
                "INSERT INTO blombooru_tags (name, category, post_count) \
                 SELECT u.name, 'general'::tagcategoryenum, 0 FROM UNNEST($1::text[]) AS u(name) \
                 ON CONFLICT (name) DO NOTHING",
            )
            .bind(&missing)
            .execute(pool)
            .await;
            let rows: Vec<(String, i32)> =
                sqlx::query_as("SELECT name, id FROM blombooru_tags WHERE name = ANY($1)")
                    .bind(&missing)
                    .fetch_all(pool)
                    .await
                    .unwrap_or_default();
            for (name, id) in rows {
                all_tags.insert(name, id);
            }
        }
        let mut implied_by_tid: HashMap<i32, Value> = HashMap::new();
        let mut link_ids: Vec<i32> = Vec::new();
        for (norm, e_implied, e_by) in wanted {
            let tid = all_tags
                .get(&norm)
                .copied()
                .or_else(|| all_aliases.get(&norm).copied());
            if let Some(tid) = tid {
                if !link_ids.contains(&tid) {
                    link_ids.push(tid);
                }
                affected_tags.insert(tid);
                if e_implied {
                    implied_by_tid.insert(
                        tid,
                        json!(resolve_groups_to_ids(&e_by, &all_tags, &all_aliases)),
                    );
                }
            }
        }
        if let Some(Value::Object(implied_map)) = m.get("implied_tags") {
            for (imp_name, groups) in implied_map {
                let norm = imp_name.trim().to_lowercase();
                if let Some(tid) = all_tags
                    .get(&norm)
                    .copied()
                    .or_else(|| all_aliases.get(&norm).copied())
                {
                    // Upstream only annotates tags already linked from
                    // tags[]; it never creates links from implied_tags.
                    if link_ids.contains(&tid) {
                        implied_by_tid.insert(
                            tid,
                            json!(resolve_groups_to_ids(groups, &all_tags, &all_aliases)),
                        );
                    }
                }
            }
        }
        if !link_ids.is_empty() {
            let implied: Vec<bool> = link_ids
                .iter()
                .map(|tid| implied_by_tid.contains_key(tid))
                .collect();
            let implied_by: Vec<String> = link_ids
                .iter()
                .map(|tid| {
                    implied_by_tid
                        .get(tid)
                        .map(|v| serde_json::to_string(v).unwrap_or_else(|_| "[]".into()))
                        .unwrap_or_default()
                })
                .collect();
            let _ = sqlx::query(
                "INSERT INTO blombooru_media_tags (media_id, tag_id, implied, implied_by) \
                 SELECT $1::int, u.tag_id, u.implied, NULLIF(u.implied_by, '')::jsonb \
                 FROM UNNEST($2::int[], $3::bool[], $4::text[]) AS u(tag_id, implied, implied_by) \
                 ON CONFLICT DO NOTHING",
            )
            .bind(media_id)
            .bind(&link_ids)
            .bind(&implied)
            .bind(&implied_by)
            .execute(pool)
            .await;
        }
    }

    // Generate the queued thumbnails concurrently. Media sharing a file stem
    // share one thumbnail path, so they are grouped and serialized while
    // distinct stems run in parallel (bounded to keep ffmpeg/image work in
    // check). Thumbnails are independent of the tag/parent writes above.
    if !thumb_jobs.is_empty() {
        let mut groups: HashMap<String, Vec<(i32, PathBuf, String)>> = HashMap::new();
        for (mid, src, ft) in thumb_jobs {
            let stem = src
                .file_stem()
                .map(|s| s.to_string_lossy().into_owned())
                .unwrap_or_default();
            groups.entry(stem).or_default().push((mid, src, ft));
        }
        let sem = Arc::new(tokio::sync::Semaphore::new(4));
        let mut set = tokio::task::JoinSet::new();
        for (_, jobs) in groups {
            let pool = pool.clone();
            let base = base.to_path_buf();
            let sem = sem.clone();
            set.spawn(async move {
                let _permit = sem.acquire_owned().await;
                for (mid, src, ft) in jobs {
                    let _ = gen_import_thumb(&pool, &base, mid, &src, &ft).await;
                }
            });
        }
        while set.join_next().await.is_some() {}
    }

    if !parent_links.is_empty() {
        let hash_to_id: HashMap<String, i32> = sqlx::query_as::<_, (String, i32)>(
            "SELECT hash, id FROM blombooru_media WHERE hash IS NOT NULL",
        )
        .fetch_all(pool)
        .await
        .unwrap_or_default()
        .into_iter()
        .collect();
        let mut links: Vec<(i32, Option<i32>, i32)> = Vec::new();
        for (child_id, parent_hash, sort_pos) in parent_links {
            if let Some(pid) = hash_to_id.get(&parent_hash).copied() {
                if pid != child_id {
                    links.push((pid, sort_pos, child_id));
                }
            }
        }
        if !links.is_empty() {
            let parent_ids: Vec<i32> = links.iter().map(|l| l.0).collect();
            let sort_positions: Vec<i32> = links.iter().map(|l| l.1.unwrap_or(0)).collect();
            let has_sort: Vec<bool> = links.iter().map(|l| l.1.is_some()).collect();
            let child_ids: Vec<i32> = links.iter().map(|l| l.2).collect();
            let _ = sqlx::query(
                "UPDATE blombooru_media SET parent_id = u.parent_id, \
                 parent_sort_position = CASE WHEN u.has_sort THEN u.sort_position ELSE NULL END \
                 FROM UNNEST($1::int[], $2::int[], $3::bool[], $4::int[]) \
                 AS u(parent_id, sort_position, has_sort, child_id) \
                 WHERE blombooru_media.id = u.child_id",
            )
            .bind(&parent_ids)
            .bind(&sort_positions)
            .bind(&has_sort)
            .bind(&child_ids)
            .execute(pool)
            .await;
        }
    }
    let affected: Vec<i32> = affected_tags.into_iter().collect();
    recount_tags(pool, &affected).await;
    json!({"imported": imported, "skipped": skipped, "total": media_list.len()})
}

async fn import_albums(pool: &PgPool, albums_list: &[Value]) -> Value {
    let mut id_map: HashMap<String, i32> = HashMap::new();
    let mut existing_by_name: HashMap<String, i32> =
        sqlx::query_as::<_, (String, i32)>("SELECT name, id FROM blombooru_albums")
            .fetch_all(pool)
            .await
            .unwrap_or_default()
            .into_iter()
            .collect();
    let (mut created, mut existing, mut links_created) = (0i64, 0i64, 0i64);

    for alb in albums_list {
        let Some(name) = alb
            .get("name")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        else {
            continue;
        };
        // Upstream maps id-less albums under None (last one wins).
        let json_id_key: String = alb
            .get("id")
            .map(|v| v.to_string())
            .unwrap_or_else(|| "null".into());
        let sort_position = alb
            .get("sort_position")
            .and_then(Value::as_i64)
            .map(|v| v as i32);
        if let Some(db_id) = existing_by_name.get(name).copied() {
            id_map.insert(json_id_key.clone(), db_id);
            let _ = sqlx::query("UPDATE blombooru_albums SET sort_position = COALESCE($1, sort_position) WHERE id = $2")
                .bind(sort_position)
                .bind(db_id)
                .execute(pool)
                .await;
            if let Some(ds) = alb.get("default_sort").and_then(Value::as_str) {
                let _ = sqlx::query("UPDATE blombooru_albums SET default_sort = $1, default_order = $2 WHERE id = $3")
                    .bind(ds)
                    .bind(alb.get("default_order").and_then(Value::as_str))
                    .bind(db_id)
                    .execute(pool)
                    .await;
            }
            existing += 1;
        } else {
            let created_at = alb
                .get("created_at")
                .and_then(Value::as_str)
                .and_then(parse_ts)
                .unwrap_or_else(Utc::now);
            let updated_at = alb
                .get("updated_at")
                .and_then(Value::as_str)
                .and_then(parse_ts)
                .unwrap_or(created_at);
            let last_modified = alb
                .get("last_modified")
                .and_then(Value::as_str)
                .and_then(parse_ts)
                .unwrap_or(created_at);
            let new_id: Option<i32> = sqlx::query_scalar(
                "INSERT INTO blombooru_albums (name, sort_position, default_sort, default_order, created_at, updated_at, last_modified, cached_rating, cached_media_count, cached_direct_media_count) \
                 VALUES ($1,$2,$3,$4,$5,$6,$7,'safe'::ratingenum,0,0) RETURNING id",
            )
            .bind(name)
            .bind(sort_position)
            .bind(alb.get("default_sort").and_then(Value::as_str))
            .bind(alb.get("default_order").and_then(Value::as_str))
            .bind(created_at)
            .bind(updated_at)
            .bind(last_modified)
            .fetch_optional(pool)
            .await
            .ok()
            .flatten();
            if let Some(nid) = new_id {
                id_map.insert(json_id_key.clone(), nid);
                existing_by_name.insert(name.to_string(), nid);
                created += 1;
            }
        }
    }

    let media_map: HashMap<String, i32> = sqlx::query_as::<_, (String, i32)>(
        "SELECT hash, id FROM blombooru_media WHERE hash IS NOT NULL",
    )
    .fetch_all(pool)
    .await
    .unwrap_or_default()
    .into_iter()
    .collect();
    let mut pending_links: Vec<(i32, i32, DateTime<Utc>, Option<i32>)> = Vec::new();
    let mut pending_link_updates: HashMap<(i32, i32), i32> = HashMap::new();
    let mut pending_children: Vec<(i32, i32, Option<i32>)> = Vec::new();
    let mut pending_child_updates: HashMap<(i32, i32), i32> = HashMap::new();
    for alb in albums_list {
        let id_key = alb
            .get("id")
            .map(|v| v.to_string())
            .unwrap_or_else(|| "null".into());
        let Some(db_id) = id_map.get(&id_key).copied() else {
            continue;
        };
        let mut items: Vec<Value> = alb
            .get("media")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        if items.is_empty() {
            if let Some(arr) = alb.get("media_hashes").and_then(Value::as_array) {
                items = arr
                    .iter()
                    .map(|h| json!({"hash": h, "added_at": Value::Null, "sort_position": Value::Null}))
                    .collect();
            }
        }
        for item in &items {
            let (hash, added_at, sort_pos) = if let Some(obj) = item.as_object() {
                (
                    obj.get("hash")
                        .and_then(Value::as_str)
                        .map(|s| s.to_string()),
                    obj.get("added_at")
                        .and_then(Value::as_str)
                        .and_then(parse_ts),
                    obj.get("sort_position")
                        .and_then(Value::as_i64)
                        .map(|v| v as i32),
                )
            } else {
                (item.as_str().map(|s| s.to_string()), None, None)
            };
            let Some(mid) = hash.and_then(|h| media_map.get(&h).copied()) else {
                continue;
            };
            pending_links.push((db_id, mid, added_at.unwrap_or_else(Utc::now), sort_pos));
            if let Some(sp) = sort_pos {
                pending_link_updates.insert((db_id, mid), sp);
            }
        }
        // Hierarchy (upstream falls back to child_ids only when the
        // children key is absent/null, not when it is an empty list).
        let children: Vec<Value> = match alb.get("children") {
            Some(Value::Array(a)) => a.clone(),
            _ => alb
                .get("child_ids")
                .and_then(Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .map(|c| json!({"id": c, "sort_position": Value::Null}))
                        .collect()
                })
                .unwrap_or_default(),
        };
        for child in &children {
            let (child_json, sort_pos) = if let Some(obj) = child.as_object() {
                (
                    obj.get("id").cloned(),
                    obj.get("sort_position")
                        .and_then(Value::as_i64)
                        .map(|v| v as i32),
                )
            } else {
                (Some(child.clone()), None)
            };
            let Some(child_db) = child_json.and_then(|v| id_map.get(&v.to_string()).copied())
            else {
                continue;
            };
            if child_db == db_id {
                continue;
            }
            pending_children.push((db_id, child_db, sort_pos));
            if let Some(sp) = sort_pos {
                pending_child_updates.insert((db_id, child_db), sp);
            }
        }
    }
    if !pending_links.is_empty() {
        // First occurrence wins for the inserted values; later duplicates
        // only updated the sort position in the old per-row loop.
        let mut first: HashMap<(i32, i32), (DateTime<Utc>, Option<i32>)> = HashMap::new();
        for (album_id, media_id, added_at, sort_position) in pending_links {
            first
                .entry((album_id, media_id))
                .or_insert((added_at, sort_position));
        }
        let mut rows: Vec<(i32, i32, DateTime<Utc>, Option<i32>)> = first
            .into_iter()
            .map(|((a, m), (at, sp))| (a, m, at, sp))
            .collect();
        rows.sort_by_key(|(a, m, _, _)| (*a, *m));
        let album_ids: Vec<i32> = rows.iter().map(|r| r.0).collect();
        let media_ids: Vec<i32> = rows.iter().map(|r| r.1).collect();
        let added_ats: Vec<DateTime<Utc>> = rows.iter().map(|r| r.2).collect();
        let sort_positions: Vec<i32> = rows.iter().map(|r| r.3.unwrap_or(0)).collect();
        let has_sort: Vec<bool> = rows.iter().map(|r| r.3.is_some()).collect();
        let res = sqlx::query(
            "INSERT INTO blombooru_album_media (album_id, media_id, added_at, sort_position) \
             SELECT u.album_id, u.media_id, u.added_at, CASE WHEN u.has_sort THEN u.sort_position ELSE NULL END \
             FROM UNNEST($1::int[], $2::int[], $3::timestamptz[], $4::int[], $5::bool[]) \
             AS u(album_id, media_id, added_at, sort_position, has_sort) \
             ON CONFLICT DO NOTHING",
        )
        .bind(&album_ids)
        .bind(&media_ids)
        .bind(&added_ats)
        .bind(&sort_positions)
        .bind(&has_sort)
        .execute(pool)
        .await;
        if let Ok(r) = res {
            links_created += r.rows_affected() as i64;
        }
    }
    if !pending_link_updates.is_empty() {
        let mut ups: Vec<(i32, i32, i32)> = pending_link_updates
            .into_iter()
            .map(|((a, m), sp)| (a, m, sp))
            .collect();
        ups.sort();
        let album_ids: Vec<i32> = ups.iter().map(|u| u.0).collect();
        let media_ids: Vec<i32> = ups.iter().map(|u| u.1).collect();
        let sort_positions: Vec<i32> = ups.iter().map(|u| u.2).collect();
        let _ = sqlx::query(
            "UPDATE blombooru_album_media SET sort_position = u.sort_position \
             FROM UNNEST($1::int[], $2::int[], $3::int[]) AS u(album_id, media_id, sort_position) \
             WHERE blombooru_album_media.album_id = u.album_id \
             AND blombooru_album_media.media_id = u.media_id",
        )
        .bind(&album_ids)
        .bind(&media_ids)
        .bind(&sort_positions)
        .execute(pool)
        .await;
    }
    if !pending_children.is_empty() {
        let mut first: HashMap<(i32, i32), Option<i32>> = HashMap::new();
        for (parent_id, child_id, sort_position) in pending_children {
            first.entry((parent_id, child_id)).or_insert(sort_position);
        }
        let mut rows: Vec<(i32, i32, Option<i32>)> = first
            .into_iter()
            .map(|((p, c), sp)| (p, c, sp))
            .collect();
        rows.sort();
        let parents: Vec<i32> = rows.iter().map(|r| r.0).collect();
        let children: Vec<i32> = rows.iter().map(|r| r.1).collect();
        let sort_positions: Vec<i32> = rows.iter().map(|r| r.2.unwrap_or(0)).collect();
        let has_sort: Vec<bool> = rows.iter().map(|r| r.2.is_some()).collect();
        let _ = sqlx::query(
            "INSERT INTO blombooru_album_hierarchy (parent_album_id, child_album_id, sort_position) \
             SELECT u.parent_id, u.child_id, CASE WHEN u.has_sort THEN u.sort_position ELSE NULL END \
             FROM UNNEST($1::int[], $2::int[], $3::int[], $4::bool[]) \
             AS u(parent_id, child_id, sort_position, has_sort) \
             ON CONFLICT DO NOTHING",
        )
        .bind(&parents)
        .bind(&children)
        .bind(&sort_positions)
        .bind(&has_sort)
        .execute(pool)
        .await;
    }
    if !pending_child_updates.is_empty() {
        let mut ups: Vec<(i32, i32, i32)> = pending_child_updates
            .into_iter()
            .map(|((p, c), sp)| (p, c, sp))
            .collect();
        ups.sort();
        let parents: Vec<i32> = ups.iter().map(|u| u.0).collect();
        let children: Vec<i32> = ups.iter().map(|u| u.1).collect();
        let sort_positions: Vec<i32> = ups.iter().map(|u| u.2).collect();
        let _ = sqlx::query(
            "UPDATE blombooru_album_hierarchy SET sort_position = u.sort_position \
             FROM UNNEST($1::int[], $2::int[], $3::int[]) AS u(parent_id, child_id, sort_position) \
             WHERE blombooru_album_hierarchy.parent_album_id = u.parent_id \
             AND blombooru_album_hierarchy.child_album_id = u.child_id",
        )
        .bind(&parents)
        .bind(&children)
        .bind(&sort_positions)
        .execute(pool)
        .await;
    }
    recalculate_all_album_metrics(pool).await;
    json!({"albums_created": created, "albums_existing": existing, "links_created": links_created})
}

async fn import_implications(pool: &PgPool, list: &[Value]) -> Value {
    // Existing signatures for dedupe.
    let imp_rows: Vec<i32> = sqlx::query_scalar("SELECT id FROM blombooru_tag_implications")
        .fetch_all(pool)
        .await
        .unwrap_or_default();
    let mut signatures: HashSet<(Vec<String>, Vec<String>, Vec<String>)> = HashSet::new();
    for imp_id in &imp_rows {
        let targets: Vec<String> = sqlx::query_scalar("SELECT t.name FROM blombooru_implication_targets x JOIN blombooru_tags t ON t.id = x.tag_id WHERE x.implication_id = $1 ORDER BY t.name")
            .bind(imp_id).fetch_all(pool).await.unwrap_or_default();
        let implied: Vec<String> = sqlx::query_scalar("SELECT t.name FROM blombooru_implication_implied x JOIN blombooru_tags t ON t.id = x.tag_id WHERE x.implication_id = $1 ORDER BY t.name")
            .bind(imp_id).fetch_all(pool).await.unwrap_or_default();
        let patterns: Vec<String> = sqlx::query_scalar::<_, String>("SELECT COALESCE(target_tag_patterns::text, '[]') FROM blombooru_tag_implications WHERE id = $1")
            .bind(imp_id)
            .fetch_optional(pool)
            .await
            .ok()
            .flatten()
            .and_then(|t| serde_json::from_str::<Vec<String>>(&t).ok())
            .unwrap_or_default();
        let mut p = patterns.clone();
        p.sort();
        signatures.insert((targets, p, implied));
    }
    let (mut all_tags, _) = refresh_tag_maps(pool).await;
    let (mut imported, mut skipped) = (0i64, 0i64);
    for imp in list {
        let names = |key: &str| -> Vec<String> {
            imp.get(key)
                .and_then(Value::as_array)
                .map(|a| {
                    a.iter()
                        .filter_map(Value::as_str)
                        .map(|s| s.trim().to_lowercase())
                        .filter(|s| !s.is_empty())
                        .collect()
                })
                .unwrap_or_default()
        };
        let target_names = names("target_tags");
        let patterns = names("target_tag_patterns");
        let implied_names = names("implied_tags");
        if (target_names.is_empty() && patterns.is_empty()) || implied_names.is_empty() {
            skipped += 1;
            continue;
        }
        let mut sig_t = target_names.clone();
        sig_t.sort();
        let mut sig_p = patterns.clone();
        sig_p.sort();
        let mut sig_i = implied_names.clone();
        sig_i.sort();
        let sig = (sig_t.clone(), sig_p.clone(), sig_i.clone());
        if signatures.contains(&sig) {
            skipped += 1;
            continue;
        }
        let imp_id: Option<i32> = sqlx::query_scalar(
            "INSERT INTO blombooru_tag_implications (target_tag_patterns) VALUES ($1) RETURNING id",
        )
        .bind(if patterns.is_empty() {
            None
        } else {
            Some(json!(patterns))
        })
        .fetch_optional(pool)
        .await
        .ok()
        .flatten();
        let Some(imp_id) = imp_id else {
            skipped += 1;
            continue;
        };
        for tname in &target_names {
            if let Some(tid) = get_or_create_tag_id(pool, tname, &mut all_tags).await {
                let _ = sqlx::query("INSERT INTO blombooru_implication_targets (implication_id, tag_id) VALUES ($1,$2) ON CONFLICT DO NOTHING")
                    .bind(imp_id).bind(tid).execute(pool).await;
            }
        }
        for tname in &implied_names {
            if let Some(tid) = get_or_create_tag_id(pool, tname, &mut all_tags).await {
                let _ = sqlx::query("INSERT INTO blombooru_implication_implied (implication_id, tag_id) VALUES ($1,$2) ON CONFLICT DO NOTHING")
                    .bind(imp_id).bind(tid).execute(pool).await;
            }
        }
        signatures.insert(sig);
        imported += 1;
    }
    json!({"imported": imported, "skipped": skipped})
}

async fn import_booru_configs(pool: &PgPool, list: &[Value]) -> Value {
    let mut imported = 0i64;
    for cfg in list {
        let domain = crate::interface_api::normalize_domain(
            cfg.get("domain").and_then(Value::as_str).unwrap_or(""),
        );
        if domain.is_empty() {
            continue;
        }
        // Upstream upsert: only overwrite credentials that are present,
        // and consolidate legacy unnormalized domain spellings.
        let username = cfg.get("username").and_then(Value::as_str);
        let api_key = cfg.get("api_key").and_then(Value::as_str);
        let existing_domain: Option<String> = sqlx::query_scalar(
            "SELECT domain FROM blombooru_booru_config WHERE lower(domain) = $1",
        )
        .bind(&domain)
        .fetch_optional(pool)
        .await
        .ok()
        .flatten();
        match existing_domain {
            Some(ex) => {
                let _ = sqlx::query(
                    "UPDATE blombooru_booru_config SET domain = $1, \
                     username = COALESCE($2, username), api_key = COALESCE($3, api_key), updated_at = now() \
                     WHERE domain = $4",
                )
                .bind(&domain)
                .bind(username)
                .bind(api_key)
                .bind(&ex)
                .execute(pool)
                .await;
            }
            None => {
                let _ = sqlx::query(
                    "INSERT INTO blombooru_booru_config (domain, username, api_key, updated_at) \
                     VALUES ($1,$2,$3, now()) ON CONFLICT (domain) DO NOTHING",
                )
                .bind(&domain)
                .bind(username)
                .bind(api_key)
                .execute(pool)
                .await;
            }
        }
        imported += 1;
    }
    json!({"imported": imported})
}

async fn import_custom_themes(
    state: &Arc<AppState>,
    archive: &mut zip::ZipArchive<std::fs::File>,
    names: &[String],
    themes_list: &[Value],
) -> Value {
    let themes_dir = state.settings.read().await.custom_themes_dir();
    let _ = std::fs::create_dir_all(&themes_dir);
    for name in names {
        if name.starts_with("custom_themes/") && name.ends_with(".css") {
            if let Some(fname) = Path::new(name).file_name() {
                let dest = themes_dir.join(fname);
                if let Ok(mut entry) = archive.by_name(name) {
                    if let Ok(mut out) = std::fs::File::create(&dest) {
                        if copy_capped(&mut entry, &mut out, MAX_BACKUP_ENTRY_BYTES).is_err() {
                            let _ = std::fs::remove_file(&dest);
                        }
                    }
                }
            }
        }
    }
    let mut imported = 0i64;
    if !themes_list.is_empty() {
        let meta_path = state
            .settings
            .read()
            .await
            .data_dir()
            .join("custom_themes.json");
        let mut meta: Value = std::fs::read_to_string(&meta_path)
            .ok()
            .and_then(|t| serde_json::from_str(&t).ok())
            .unwrap_or_else(|| json!({}));
        if !meta.is_object() {
            meta = json!({});
        }
        for theme in themes_list {
            let Some(tid) = theme
                .get("id")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
            else {
                continue;
            };
            meta[tid] = json!({
                "name": theme.get("name").and_then(Value::as_str).unwrap_or(tid),
                "is_dark": theme.get("is_dark").and_then(Value::as_bool).unwrap_or(true),
                "primary_color": theme.get("primary_color").and_then(Value::as_str).unwrap_or("#3b82f6"),
                "background_color": theme.get("background_color").and_then(Value::as_str).unwrap_or("#0f172a"),
                "backup_theme_id": theme.get("backup_theme_id").and_then(Value::as_str).unwrap_or("default_dark"),
                "created_at": match theme.get("created_at") {
                    Some(v) if !v.is_null() && v.as_str().map(|s| !s.is_empty()).unwrap_or(true) => v.clone(),
                    _ => json!(iso(&Utc::now())),
                },
            });
            imported += 1;
        }
        if let Ok(text) = serde_json::to_string_pretty(&meta) {
            let _ = std::fs::write(&meta_path, text);
        }
    }
    json!({"imported": imported})
}

async fn import_settings(
    pool: &PgPool,
    state: &Arc<AppState>,
    archive: &mut zip::ZipArchive<std::fs::File>,
    names: &HashSet<String>,
    settings_data: &Value,
) -> Value {
    let Some(obj) = settings_data.as_object() else {
        return json!({"imported": false});
    };
    let mut safe: serde_json::Map<String, Value> = obj.clone();
    for key in [
        "secret_key",
        "database",
        "redis",
        "shared_tags",
        "first_run",
    ] {
        safe.remove(key);
    }
    let has_bg = safe
        .get("custom_background")
        .map(|v| v.is_object())
        .unwrap_or(false);
    let mut bg_file_restored = false;
    if has_bg {
        let bg_raw = safe
            .get("custom_background")
            .cloned()
            .unwrap_or_else(|| json!({}));
        let mut bg = bg_raw.clone();
        let media_hash = bg
            .get("media_hash")
            .and_then(Value::as_str)
            .map(|s| s.to_string());
        let uploaded_sha = bg
            .get("uploaded_sha256")
            .and_then(Value::as_str)
            .map(|s| s.to_string());
        let uploaded_archive = bg
            .get("uploaded_archive_path")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(|s| s.to_string());
        let uploaded_filename = bg
            .get("uploaded_filename")
            .and_then(Value::as_str)
            .map(|s| s.to_string());
        if let Some(obj) = bg.as_object_mut() {
            obj.remove("media_hash");
            obj.remove("uploaded_sha256");
            obj.remove("uploaded_archive_path");
        }
        if let Some(fname) = uploaded_filename.filter(|f| is_valid_bg_filename(f)) {
            let expected = format!("custom_backgrounds/{}", fname);
            let archive_ok = uploaded_archive
                .as_deref()
                .map(|p| p == expected)
                .unwrap_or(true);
            if archive_ok && names.contains(&expected) {
                if let Ok(entry) = archive.by_name(&expected) {
                    let mut bytes = Vec::new();
                    if entry
                        .take(MAX_BACKGROUND_BYTES + 1)
                        .read_to_end(&mut bytes)
                        .is_ok()
                        && (bytes.len() as u64) <= MAX_BACKGROUND_BYTES
                    {
                        let sha_ok = uploaded_sha
                            .as_deref()
                            .map(|want| {
                                hex::encode(sha2::Sha256::digest(&bytes))
                                    == want.trim().to_lowercase()
                            })
                            .unwrap_or(true);
                        if sha_ok && validate_bg_image(&bytes, &fname) {
                            let dir = state.settings.read().await.custom_backgrounds_dir();
                            let _ = std::fs::create_dir_all(&dir);
                            if std::fs::write(dir.join(&fname), &bytes).is_ok() {
                                bg["uploaded_filename"] = json!(fname);
                                bg["media_id"] = Value::Null;
                                bg_file_restored = true;
                            }
                        }
                    }
                }
            }
            if !bg_file_restored {
                bg["uploaded_filename"] = Value::Null;
            }
        }
        if !bg_file_restored {
            bg["uploaded_filename"] = Value::Null;
            match media_hash {
                Some(h) => {
                    let mid: Option<i32> =
                        sqlx::query_scalar("SELECT id FROM blombooru_media WHERE hash = $1")
                            .bind(&h)
                            .fetch_optional(pool)
                            .await
                            .ok()
                            .flatten();
                    bg["media_id"] = json!(mid);
                }
                None => {
                    bg["media_id"] = Value::Null;
                }
            }
        }
        // Sanitize like upstream, then disable if enabled without a ref.
        let mut merged = sanitize_bg(&bg);
        let enabled = merged
            .get("enabled")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let has_ref = merged
            .get("media_id")
            .map(|v| !v.is_null())
            .unwrap_or(false)
            || merged
                .get("uploaded_filename")
                .map(|v| !v.is_null())
                .unwrap_or(false);
        if enabled && !has_ref {
            merged["enabled"] = json!(false);
        }
        safe.insert("custom_background".into(), merged);
    }
    if safe.is_empty() {
        return json!({"imported": false});
    }
    let keys: Vec<String> = safe.keys().cloned().collect();
    {
        let mut settings = state.settings.write().await;
        settings.save_settings(Value::Object(safe));
    }
    if has_bg {
        // Remove orphaned uploaded backgrounds (upstream cleanup with age 0).
        let active = state
            .settings
            .read()
            .await
            .custom_background()
            .get("uploaded_filename")
            .and_then(Value::as_str)
            .map(|s| s.to_string());
        let dir = state.settings.read().await.custom_backgrounds_dir();
        if let Ok(entries) = std::fs::read_dir(&dir) {
            for entry in entries.flatten() {
                let p = entry.path();
                // Upstream cleanup skips symlinks and fresh .tmp uploads.
                let Ok(md) = entry.metadata() else { continue };
                if md.file_type().is_symlink() || !md.is_file() {
                    continue;
                }
                let name = p
                    .file_name()
                    .map(|s| s.to_string_lossy().into_owned())
                    .unwrap_or_default();
                if Some(&name) != active.as_ref() {
                    let fresh_tmp = name.ends_with(".tmp")
                        && md
                            .modified()
                            .map(|t| t.elapsed().map(|d| d.as_secs() < 60).unwrap_or(true))
                            .unwrap_or(true);
                    if !fresh_tmp {
                        let _ = std::fs::remove_file(&p);
                    }
                }
            }
        }
    }
    json!({"imported": true, "keys": keys, "custom_background_file_restored": bg_file_restored})
}

/// Read one text entry from a backup ZIP with the import-side size cap.
fn read_zip_text_entry(
    archive: &mut zip::ZipArchive<std::fs::File>,
    name: &str,
    cap_msg: &str,
) -> Result<Option<String>, String> {
    let mut text = String::new();
    if let Ok(mut e) = archive.by_name(name) {
        if let Ok(n) = e
            .by_ref()
            .take(MAX_BACKUP_TEXT_BYTES + 1)
            .read_to_string(&mut text)
        {
            if n as u64 > MAX_BACKUP_TEXT_BYTES {
                return Err(cap_msg.to_string());
            }
        }
    }
    Ok(Some(text))
}

/// Full restore. Returns Ok(stats-value) or Err(detail) for a 400 response.
/// The archive is read from a seekable temp file on disk (streamed there
/// by the import handlers), never fully buffered in RAM.
pub(crate) async fn import_full_backup(
    state: &Arc<AppState>,
    pool: &PgPool,
    zip_path: &Path,
) -> Result<Value, String> {
    let file = match std::fs::File::open(zip_path) {
        Ok(f) => f,
        Err(_) => return Err("Invalid ZIP file".into()),
    };
    let mut archive = match zip::ZipArchive::new(file) {
        Ok(a) => a,
        Err(_) => return Err("Invalid ZIP file".into()),
    };
    let mut names: Vec<String> = Vec::new();
    for i in 0..archive.len() {
        if let Ok(entry) = archive.by_index(i) {
            if let Ok(name) = entry.name() {
                names.push(name.to_string());
            }
        }
    }
    let names_set: HashSet<String> = names.iter().cloned().collect();

    let want_tags = names_set.contains("tags.csv");
    let want_json = names_set.contains("backup.json");
    let mut tag_stats = json!({});
    if want_tags {
        // Reading (and inflating) entries from the ZIP is blocking work.
        let zip_path = zip_path.to_path_buf();
        let text = match tokio::task::spawn_blocking(move || -> Result<String, String> {
            let file =
                std::fs::File::open(&zip_path).map_err(|_| "Invalid ZIP file".to_string())?;
            let mut archive =
                zip::ZipArchive::new(file).map_err(|_| "Invalid ZIP file".to_string())?;
            read_zip_text_entry(&mut archive, "tags.csv", "tags.csv exceeds maximum size")
                .map(|t| t.unwrap_or_default())
        })
        .await
        {
            Ok(Ok(t)) => t,
            Ok(Err(detail)) => return Err(detail),
            Err(_) => return Err("Invalid ZIP file".into()),
        };
        tag_stats = import_tags_csv_text(pool.clone(), &text).await;
    }

    let mut backup_data = json!({});
    if want_json {
        let zip_path = zip_path.to_path_buf();
        let text = match tokio::task::spawn_blocking(move || -> Result<String, String> {
            let file =
                std::fs::File::open(&zip_path).map_err(|_| "Invalid ZIP file".to_string())?;
            let mut archive =
                zip::ZipArchive::new(file).map_err(|_| "Invalid ZIP file".to_string())?;
            read_zip_text_entry(
                &mut archive,
                "backup.json",
                "backup.json exceeds maximum size",
            )
            .map(|t| t.unwrap_or_default())
        })
        .await
        {
            Ok(Ok(t)) => t,
            Ok(Err(detail)) => return Err(detail),
            Err(_) => return Err("Invalid ZIP file".into()),
        };
        backup_data = serde_json::from_str::<Value>(&text)
            .map_err(|e| format!("Error parsing backup.json: {}", e))?;
    }
    if !names_set.contains("tags.csv")
        && backup_data
            .as_object()
            .map(|o| o.is_empty())
            .unwrap_or(true)
    {
        return Err("No valid backup data found in archive".into());
    }
    if !names_set.contains("tags.csv") {
        let tags = backup_data
            .get("tags")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let aliases = backup_data
            .get("aliases")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        if !tags.is_empty() || !aliases.is_empty() {
            import_tags_logical(pool, &tags, &aliases).await;
        }
    }

    let media_list = backup_data
        .get("media")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let media_stats = if media_list.is_empty() {
        json!({"imported": 0, "skipped": 0, "total": 0})
    } else {
        import_media(pool, state, zip_path, &names_set, &names, &media_list).await
    };

    let albums_list = backup_data
        .get("albums")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let album_stats = if albums_list.is_empty() {
        json!({"albums_created": 0, "albums_existing": 0, "links_created": 0})
    } else {
        import_albums(pool, &albums_list).await
    };

    let implications_list = backup_data
        .get("tag_implications")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let implications_stats = if implications_list.is_empty() {
        json!({"imported": 0, "skipped": 0})
    } else {
        import_implications(pool, &implications_list).await
    };

    let booru_list = backup_data
        .get("booru_config")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let booru_stats = if booru_list.is_empty() {
        json!({"imported": 0})
    } else {
        import_booru_configs(pool, &booru_list).await
    };

    let themes_list = backup_data
        .get("custom_themes")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let theme_stats = import_custom_themes(state, &mut archive, &names, &themes_list).await;

    let settings_stats = match backup_data.get("settings") {
        Some(s) if s.is_object() => import_settings(pool, state, &mut archive, &names_set, s).await,
        _ => json!({"imported": false}),
    };

    invalidate_all(state).await;
    Ok(json!({
        "message": "Import completed successfully",
        "stats": {
            "tags": tag_stats,
            "media": media_stats,
            "albums": album_stats,
            "tag_implications": implications_stats,
            "booru_config": booru_stats,
            "custom_themes": theme_stats,
            "settings": settings_stats,
        },
    }))
}

pub async fn import_full(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Query(params): Query<HashMap<String, String>>,
    mut multipart: Multipart,
) -> Response {
    if let Err(r) = admin(&state, &headers, &params).await {
        return r;
    }
    let pool = match pool(&state).await {
        Ok(p) => p,
        Err(r) => return r,
    };
    // Stream the upload to a private temp file (10GB cap) instead of
    // buffering the whole backup in RAM.
    let (tmp_path, tmp_file) = match create_temp_file("backup-import", ".zip") {
        Ok(v) => v,
        Err(_) => {
            return err(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Failed to create temporary file",
            )
        }
    };
    let mut out = tokio::fs::File::from_std(tmp_file);
    let mut saw_file = false;
    while let Ok(Some(field)) = multipart.next_field().await {
        let is_file = field.name() == Some("file");
        if is_file {
            if saw_file {
                // Duplicate file part: last one wins, like the old
                // whole-buffer read.
                use tokio::io::AsyncSeekExt as _;
                let _ = out.set_len(0).await;
                let _ = out.seek(std::io::SeekFrom::Start(0)).await;
            }
            saw_file = true;
            match stream_field_to_file(field, &mut out, MAX_BACKUP_UPLOAD_BYTES).await {
                Ok(_) => {}
                Err(PartStreamError::TooLarge) => {
                    drop(out);
                    let _ = std::fs::remove_file(&tmp_path);
                    return err(
                        StatusCode::PAYLOAD_TOO_LARGE,
                        "Backup file exceeds maximum upload size (10GB)",
                    );
                }
                Err(PartStreamError::Read(e)) => {
                    drop(out);
                    let _ = std::fs::remove_file(&tmp_path);
                    return err(StatusCode::BAD_REQUEST, &e);
                }
                Err(PartStreamError::Write(_)) => {
                    drop(out);
                    let _ = std::fs::remove_file(&tmp_path);
                    return err(
                        StatusCode::INTERNAL_SERVER_ERROR,
                        "Failed to store backup file",
                    );
                }
            }
        }
    }
    drop(out);
    if !saw_file {
        let _ = std::fs::remove_file(&tmp_path);
        return err(StatusCode::BAD_REQUEST, "file is required");
    }
    let result = import_full_backup(&state, &pool, &tmp_path).await;
    let _ = std::fs::remove_file(&tmp_path);
    match result {
        Ok(v) => Json(v).into_response(),
        Err(detail) => err(StatusCode::BAD_REQUEST, &detail),
    }
}

pub async fn onboarding_import(
    State(state): State<Arc<AppState>>,
    mut multipart: Multipart,
) -> Response {
    // Reject non-first-run callers before reading/streaming any body.
    if !state.settings.read().await.is_first_run() {
        return err(StatusCode::BAD_REQUEST, "Onboarding already completed");
    }
    let mut data_text: Option<String> = None;
    let mut file_name: Option<String> = None;
    let (tmp_path, tmp_file) = match create_temp_file("backup-import", ".zip") {
        Ok(v) => v,
        Err(_) => {
            return err(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Failed to create temporary file",
            )
        }
    };
    let mut out = tokio::fs::File::from_std(tmp_file);
    let mut saw_file = false;
    while let Ok(Some(field)) = multipart.next_field().await {
        match field.name() {
            Some("data") => {
                data_text = field.text().await.ok();
            }
            Some("file") => {
                file_name = field.file_name().map(|s| s.to_string());
                if saw_file {
                    use tokio::io::AsyncSeekExt as _;
                    let _ = out.set_len(0).await;
                    let _ = out.seek(std::io::SeekFrom::Start(0)).await;
                }
                saw_file = true;
                match stream_field_to_file(field, &mut out, MAX_BACKUP_UPLOAD_BYTES).await {
                    Ok(_) => {}
                    Err(PartStreamError::TooLarge) => {
                        drop(out);
                        let _ = std::fs::remove_file(&tmp_path);
                        return err(
                            StatusCode::PAYLOAD_TOO_LARGE,
                            "Backup file exceeds maximum upload size (10GB)",
                        );
                    }
                    Err(PartStreamError::Read(e)) => {
                        drop(out);
                        let _ = std::fs::remove_file(&tmp_path);
                        return err(StatusCode::BAD_REQUEST, &e);
                    }
                    Err(PartStreamError::Write(_)) => {
                        drop(out);
                        let _ = std::fs::remove_file(&tmp_path);
                        return err(
                            StatusCode::INTERNAL_SERVER_ERROR,
                            "Failed to store backup file",
                        );
                    }
                }
            }
            _ => {}
        }
    }
    drop(out);
    let Some(data_text) = data_text else {
        let _ = std::fs::remove_file(&tmp_path);
        return err(StatusCode::BAD_REQUEST, "data is required");
    };
    let payload: Value = match serde_json::from_str(&data_text) {
        Ok(v) => v,
        Err(e) => {
            let _ = std::fs::remove_file(&tmp_path);
            return err(
                StatusCode::BAD_REQUEST,
                &format!("Invalid onboarding configuration data: {}", e),
            );
        }
    };
    let resp = crate::onboarding_inner(&state, payload).await;
    if !resp.status().is_success() {
        let _ = std::fs::remove_file(&tmp_path);
        return resp;
    }
    let Some(fname) = file_name else {
        let _ = std::fs::remove_file(&tmp_path);
        return err(
            StatusCode::BAD_REQUEST,
            "Uploaded backup file must be a ZIP archive",
        );
    };
    if !fname.to_lowercase().ends_with(".zip") {
        let _ = std::fs::remove_file(&tmp_path);
        return err(
            StatusCode::BAD_REQUEST,
            "Uploaded backup file must be a ZIP archive",
        );
    }
    if !saw_file {
        let _ = std::fs::remove_file(&tmp_path);
        return err(StatusCode::BAD_REQUEST, "file is required");
    }
    let pool = match pool(&state).await {
        Ok(p) => p,
        Err(r) => {
            let _ = std::fs::remove_file(&tmp_path);
            return r;
        }
    };
    let result = import_full_backup(&state, &pool, &tmp_path).await;
    let _ = std::fs::remove_file(&tmp_path);
    match result {
        Ok(stats) => Json(json!({
            "message_key": "notifications.admin.onboarding_completed",
            "stats": stats,
        }))
        .into_response(),
        Err(detail) => err(StatusCode::BAD_REQUEST, &detail),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn phash_normalization() {
        assert!(normalize_phash(Some(&"A".repeat(64))).is_some());
        assert!(normalize_phash(Some("xyz")).is_none());
        assert!(normalize_phash(None).is_none());
    }

    #[test]
    fn dest_sanitization_rejects_traversal() {
        assert_eq!(
            sanitize_rel_dest("media/sub/a.png").as_deref(),
            Some("sub/a.png")
        );
        assert!(sanitize_rel_dest("media/../evil.png").is_none());
        assert!(sanitize_rel_dest("/etc/passwd").is_none());
    }

    #[test]
    fn bg_filename_validation() {
        assert!(is_valid_bg_filename("bg_0123456789abcdef01.png"));
        assert!(!is_valid_bg_filename("bg_xyz.png"));
        assert!(!is_valid_bg_filename("../bg_0123456789abcdef01.png"));
        assert!(!is_valid_bg_filename("bg_0123456789ABCDEF01.png"));
    }

    #[test]
    fn csv_escape_quotes() {
        assert_eq!(csv_escape("a,b"), "\"a,b\"");
        assert_eq!(csv_escape("plain"), "plain");
        assert_eq!(csv_escape("a\"b"), "\"a\"\"b\"");
    }
}
