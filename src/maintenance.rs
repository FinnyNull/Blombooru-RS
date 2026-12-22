//! Admin maintenance actions (P2 subset): media scan/relink, thumbnail
//! generation/regeneration, library transcoding, near-duplicate pHash
//! backfill, plus the small admin-mode/username toggles.
//!
//! These are the recovery tools an existing Python install already has —
//! they operate on the same `media/original`, `media/thumbnails` and
//! `media/transcoded` layout and the same DB columns, so a migrated
//! install behaves identically. Long jobs run in-process (single-flight)
//! with progress visible through the maintenance status endpoints.

use crate::api::pool;
use crate::auth;
use crate::media as media_helpers;
use crate::write::{probe_image, probe_video, sniff_type};
use crate::AppState;
use axum::extract::{Query, State};
use axum::http::{header, HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use chrono::Utc;
use serde_json::{json, Map, Value};
use sqlx::PgPool;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

// ---------------------------------------------------------------------------
// Job store (single-flight, in-process)
// ---------------------------------------------------------------------------

fn job_store() -> &'static Mutex<HashMap<String, Value>> {
    static STORE: OnceLock<Mutex<HashMap<String, Value>>> = OnceLock::new();
    STORE.get_or_init(|| Mutex::new(HashMap::new()))
}

pub(crate) fn job_status(name: &str) -> Option<Value> {
    job_store().lock().ok()?.get(name).cloned()
}

pub(crate) fn all_job_statuses() -> Vec<(String, Value)> {
    match job_store().lock() {
        Ok(m) => m.iter().map(|(k, v)| (k.clone(), v.clone())).collect(),
        Err(_) => Vec::new(),
    }
}

fn patch_job(name: &str, fields: &Map<String, Value>) {
    if let Ok(mut m) = job_store().lock() {
        let entry = m.entry(name.to_string()).or_insert_with(|| json!({}));
        if let Some(obj) = entry.as_object_mut() {
            for (k, v) in fields {
                obj.insert(k.clone(), v.clone());
            }
        }
    }
}

/// Mark a job running; returns false when it is already running.
pub(crate) fn try_start_job(name: &str, initial: Value) -> bool {
    let mut m = match job_store().lock() {
        Ok(m) => m,
        Err(_) => return false,
    };
    let running = m
        .get(name)
        .and_then(|v| v.get("running"))
        .and_then(Value::as_bool)
        .unwrap_or(false);
    if running {
        return false;
    }
    m.insert(name.to_string(), initial);
    true
}

pub(crate) fn finish_job(name: &str, result: Value) {
    let now = Utc::now().to_rfc3339();
    patch_job(
        name,
        json!({
            "running": false,
            "current_file": Value::Null,
            "error": Value::Null,
            "finished_at": now,
            "result": result.clone(),
            "last_result": result,
        })
        .as_object()
        .unwrap(),
    );
}

pub(crate) fn base_idle(extra: Value) -> Value {
    let mut base = json!({
        "running": false, "current": 0, "total": 0, "current_file": null,
        "error": null, "result": null, "started_at": null, "finished_at": null,
    });
    if let (Some(out), Some(src)) = (base.as_object_mut(), extra.as_object()) {
        for (k, v) in src {
            out.insert(k.clone(), v.clone());
        }
    }
    base
}

pub(crate) fn now_iso() -> String {
    Utc::now().to_rfc3339()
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

pub(crate) fn background_wanted(params: &HashMap<String, String>) -> bool {
    matches!(
        params.get("background").map(|s| s.as_str()),
        Some("true") | Some("1") | Some("True") | Some("TRUE")
    )
}

// ---------------------------------------------------------------------------
// Filesystem helpers
// ---------------------------------------------------------------------------

pub(crate) const SUPPORTED_EXTS: &[&str] = &[
    "png", "jpg", "jpeg", "gif", "webp", "bmp", "avif", "jxl", "tif", "tiff", "heic", "heif",
    "mp4", "m4v", "webm", "mov", "mkv", "avi", "mpg", "mpeg", "wmv", "flv", "ts", "m2ts", "3gp",
    "ogv",
];

fn is_supported(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .map(|e| SUPPORTED_EXTS.contains(&e.to_lowercase().as_str()))
        .unwrap_or(false)
}

/// Recursively collect regular files under `dir` (symlinks skipped), sorted.
fn collect_files(dir: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let mut stack = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&d) else {
            continue;
        };
        for entry in entries.flatten() {
            let p = entry.path();
            let Ok(ft) = entry.file_type() else { continue };
            if ft.is_symlink() {
                continue;
            } else if ft.is_dir() {
                stack.push(p);
            } else if ft.is_file() {
                out.push(p);
            }
        }
    }
    out.sort();
    out
}

fn rel_slashes(p: &str) -> String {
    p.replace('\\', "/")
}

/// Run `f(ctx, items, index)` for every item with a bounded worker pool,
/// returning `(index, result)` sorted by original index.
async fn parallel_map<C, T, R, F, Fut>(
    ctx: C,
    items: Vec<T>,
    limit: usize,
    f: F,
) -> Vec<(usize, R)>
where
    C: Clone + Send + 'static,
    T: Send + Sync + 'static,
    R: Send + 'static,
    F: Fn(C, Arc<Vec<T>>, usize) -> Fut + Send + Sync + Clone + 'static,
    Fut: std::future::Future<Output = R> + Send + 'static,
{
    let items = Arc::new(items);
    let workers = limit.max(1).min(items.len().max(1));
    let next = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let mut set = tokio::task::JoinSet::new();
    for _ in 0..workers {
        let items = items.clone();
        let next = next.clone();
        let ctx = ctx.clone();
        let f = f.clone();
        set.spawn(async move {
            let mut part: Vec<(usize, R)> = Vec::new();
            loop {
                let i = next.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                if i >= items.len() {
                    break;
                }
                let out = f(ctx.clone(), items.clone(), i).await;
                part.push((i, out));
            }
            part
        });
    }
    let mut results = Vec::new();
    while let Some(joined) = set.join_next().await {
        if let Ok(part) = joined {
            results.extend(part);
        }
    }
    results.sort_by_key(|(i, _)| *i);
    results
}

struct MediaLite {
    id: i32,
    filename: String,
    path: String,
    transcoded_path: Option<String>,
    thumbnail_path: Option<String>,
    hash: Option<String>,
    file_type: String,
}

async fn fetch_all_media(pool: &PgPool) -> Vec<MediaLite> {
    sqlx::query_as::<
        _,
        (
            i32,
            String,
            String,
            Option<String>,
            Option<String>,
            Option<String>,
            String,
        ),
    >(
        "SELECT id, filename, path, transcoded_path, thumbnail_path, hash, file_type::text \
         FROM blombooru_media ORDER BY id",
    )
    .fetch_all(pool)
    .await
    .unwrap_or_default()
    .into_iter()
    .map(
        |(id, filename, path, transcoded_path, thumbnail_path, hash, file_type)| MediaLite {
            id,
            filename,
            path,
            transcoded_path,
            thumbnail_path,
            hash,
            file_type,
        },
    )
    .collect()
}

/// Generate (or regenerate) one thumbnail; returns true on success and
/// updates `thumbnail_path` (+ width/height when missing) in the DB.
async fn generate_thumb(pool: &PgPool, base: &Path, m: &MediaLite) -> bool {
    let src = base.join(rel_slashes(&m.path));
    if !src.is_file() {
        return false;
    }
    let thumb_dir = base.join("media/thumbnails");
    let _ = tokio::fs::create_dir_all(&thumb_dir).await;
    let thumb_name = match &m.thumbnail_path {
        Some(tp) => Path::new(&rel_slashes(tp))
            .file_name()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_default(),
        None => String::new(),
    };
    let thumb_name = if thumb_name.is_empty() {
        let stem = Path::new(&m.filename)
            .file_stem()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_else(|| "thumb".into());
        format!("{}.webp", stem)
    } else {
        thumb_name
    };
    let thumb_path = thumb_dir.join(&thumb_name);
    let (width, height, ok) = if m.file_type == "video" {
        let (w, h, _, ok) = probe_video(&src, &thumb_path).await;
        (w, h, ok)
    } else {
        let (sp, tp) = (src.clone(), thumb_path.clone());
        match tokio::task::spawn_blocking(move || probe_image(&sp, &tp)).await {
            Ok((w, h, ok)) => (w, h, ok),
            Err(_) => (None, None, false),
        }
    };
    if !ok {
        let _ = tokio::fs::remove_file(&thumb_path).await;
        return false;
    }
    let rel = format!("media/thumbnails/{}", thumb_name);
    let _ = sqlx::query(
        "UPDATE blombooru_media SET thumbnail_path = $1, \
         width = COALESCE(width, $2), height = COALESCE(height, $3) WHERE id = $4",
    )
    .bind(&rel)
    .bind(width)
    .bind(height)
    .bind(m.id)
    .execute(pool)
    .await;
    true
}

// ---------------------------------------------------------------------------
// POST /api/admin/scan-media
// ---------------------------------------------------------------------------

pub async fn scan_media(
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
    let settings = state.settings.read().await;
    let base = settings.base_dir.clone();
    let original_dir = settings.original_dir();
    drop(settings);

    let rows = fetch_all_media(&pool).await;
    let mut tracked_hashes: HashSet<String> = HashSet::new();
    let mut tracked_paths: HashSet<PathBuf> = HashSet::new();
    for r in &rows {
        if let Some(h) = &r.hash {
            tracked_hashes.insert(h.clone());
        }
        if let Ok(c) = std::fs::canonicalize(base.join(rel_slashes(&r.path))) {
            tracked_paths.insert(c);
        }
    }
    let files = tokio::task::spawn_blocking(move || {
        let mut out: Vec<String> = Vec::new();
        for f in collect_files(&original_dir) {
            if !is_supported(&f) {
                continue;
            }
            if let Ok(c) = std::fs::canonicalize(&f) {
                if tracked_paths.contains(&c) {
                    continue;
                }
            }
            let (ft, _) = sniff_type(&f);
            if ft != "image" && ft != "gif" && ft != "video" {
                continue;
            }
            if let Ok(h) = media_helpers::hash_file_md5(&f) {
                if tracked_hashes.contains(&h) {
                    continue;
                }
            }
            out.push(f.to_string_lossy().into_owned());
        }
        out
    })
    .await
    .unwrap_or_default();
    let n = files.len();
    Json(json!({"new_files": n, "files": files})).into_response()
}

// ---------------------------------------------------------------------------
// Thumbnail maintenance jobs
// ---------------------------------------------------------------------------

async fn do_generate_missing(pool: &PgPool, base: &Path) -> Value {
    let rows = fetch_all_media(pool).await;
    let total = rows.len() as i64;
    // Orphans: thumbnail files no DB row references.
    let mut referenced: HashSet<String> = HashSet::new();
    for r in &rows {
        if let Some(tp) = &r.thumbnail_path {
            if let Some(name) = Path::new(&rel_slashes(tp)).file_name() {
                referenced.insert(name.to_string_lossy().into_owned());
            }
        }
    }
    let thumb_dir = base.join("media/thumbnails");
    let mut orphans_deleted: i64 = 0;
    for f in collect_files(&thumb_dir) {
        let name = f
            .file_name()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_default();
        if !referenced.contains(&name) && tokio::fs::remove_file(&f).await.is_ok() {
            orphans_deleted += 1;
        }
    }
    let generated = Arc::new(AtomicI64::new(0));
    let failed = Arc::new(AtomicI64::new(0));
    let skipped = Arc::new(AtomicI64::new(0));
    let done = Arc::new(AtomicI64::new(0));
    let _ = parallel_map(
        (pool.clone(), base.to_path_buf()),
        rows,
        4,
        {
            let generated = generated.clone();
            let failed = failed.clone();
            let skipped = skipped.clone();
            let done = done.clone();
            move |(pool, base): (PgPool, PathBuf), rows: Arc<Vec<MediaLite>>, i: usize| {
                let generated = generated.clone();
                let failed = failed.clone();
                let skipped = skipped.clone();
                let done = done.clone();
                async move {
                    let m = &rows[i];
                    let src = base.join(rel_slashes(&m.path));
                    if !src.is_file() {
                        skipped.fetch_add(1, Ordering::Relaxed);
                    } else {
                        let has_thumb = match &m.thumbnail_path {
                            Some(tp) => base.join(rel_slashes(tp)).is_file(),
                            None => false,
                        };
                        if has_thumb {
                            skipped.fetch_add(1, Ordering::Relaxed);
                        } else if generate_thumb(&pool, &base, m).await {
                            generated.fetch_add(1, Ordering::Relaxed);
                        } else {
                            failed.fetch_add(1, Ordering::Relaxed);
                        }
                    }
                    let cur = done.fetch_add(1, Ordering::Relaxed) + 1;
                    patch_job(
                        "generate_missing_thumbnails",
                        json!({
                            "current": cur, "total": total,
                            "current_file": m.filename, "orphans_deleted": orphans_deleted,
                            "generated": generated.load(Ordering::Relaxed),
                            "failed": failed.load(Ordering::Relaxed),
                            "skipped": skipped.load(Ordering::Relaxed),
                        })
                        .as_object()
                        .unwrap(),
                    );
                }
            }
        },
    )
    .await;
    json!({
        "orphans_deleted": orphans_deleted,
        "generated": generated.load(Ordering::Relaxed),
        "failed": failed.load(Ordering::Relaxed),
        "skipped": skipped.load(Ordering::Relaxed),
        "total": total,
    })
}

async fn do_regenerate_all(pool: &PgPool, base: &Path) -> Value {
    let rows = fetch_all_media(pool).await;
    let total = rows.len() as i64;
    let thumb_dir = base.join("media/thumbnails");
    let mut deleted: i64 = 0;
    for f in collect_files(&thumb_dir) {
        if tokio::fs::remove_file(&f).await.is_ok() {
            deleted += 1;
        }
    }
    let generated = Arc::new(AtomicI64::new(0));
    let failed = Arc::new(AtomicI64::new(0));
    let done = Arc::new(AtomicI64::new(0));
    let _ = parallel_map(
        (pool.clone(), base.to_path_buf()),
        rows,
        4,
        {
            let generated = generated.clone();
            let failed = failed.clone();
            let done = done.clone();
            move |(pool, base): (PgPool, PathBuf), rows: Arc<Vec<MediaLite>>, i: usize| {
                let generated = generated.clone();
                let failed = failed.clone();
                let done = done.clone();
                async move {
                    let m = &rows[i];
                    if generate_thumb(&pool, &base, m).await {
                        generated.fetch_add(1, Ordering::Relaxed);
                    } else {
                        failed.fetch_add(1, Ordering::Relaxed);
                    }
                    let cur = done.fetch_add(1, Ordering::Relaxed) + 1;
                    patch_job(
                        "regenerate_all_thumbnails",
                        json!({
                            "current": cur, "total": total,
                            "current_file": m.filename, "deleted": deleted,
                            "generated": generated.load(Ordering::Relaxed),
                            "failed": failed.load(Ordering::Relaxed),
                        })
                        .as_object()
                        .unwrap(),
                    );
                }
            }
        },
    )
    .await;
    json!({
        "deleted": deleted,
        "generated": generated.load(Ordering::Relaxed),
        "failed": failed.load(Ordering::Relaxed),
        "total": total,
    })
}

async fn run_thumb_work(regenerate_all: bool, pool: &PgPool, base: &Path) -> Value {
    if regenerate_all {
        do_regenerate_all(pool, base).await
    } else {
        do_generate_missing(pool, base).await
    }
}

async fn thumb_job_handler(
    state: &Arc<AppState>,
    headers: &HeaderMap,
    params: &HashMap<String, String>,
    job_name: &'static str,
    regenerate_all: bool,
) -> Response {
    if let Err(r) = admin(state, headers, params).await {
        return r;
    }
    let pool = match pool(state).await {
        Ok(p) => p,
        Err(r) => return r,
    };
    let base = state.settings.read().await.base_dir.clone();
    let extra = if regenerate_all {
        json!({"deleted": 0, "generated": 0, "failed": 0})
    } else {
        json!({"orphans_deleted": 0, "generated": 0, "failed": 0, "skipped": 0})
    };
    if background_wanted(params) {
        let mut initial = base_idle(extra);
        initial["running"] = json!(true);
        initial["started_at"] = json!(now_iso());
        if !try_start_job(job_name, initial) {
            let status = job_status(job_name).unwrap_or_else(|| base_idle(json!({})));
            return Json(json!({"status": "already_running", "job": status})).into_response();
        }
        tokio::spawn(async move {
            let result = run_thumb_work(regenerate_all, &pool, &base).await;
            finish_job(job_name, result);
        });
        let status = job_status(job_name).unwrap_or_else(|| base_idle(json!({})));
        return Json(json!({"status": "started", "job": status})).into_response();
    }
    Json(run_thumb_work(regenerate_all, &pool, &base).await).into_response()
}

pub async fn generate_missing_thumbnails(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Query(params): Query<HashMap<String, String>>,
) -> Response {
    thumb_job_handler(
        &state,
        &headers,
        &params,
        "generate_missing_thumbnails",
        false,
    )
    .await
}

pub async fn regenerate_all_thumbnails(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Query(params): Query<HashMap<String, String>>,
) -> Response {
    thumb_job_handler(&state, &headers, &params, "regenerate_all_thumbnails", true).await
}

// ---------------------------------------------------------------------------
// POST /api/admin/relink-media
// ---------------------------------------------------------------------------

async fn do_relink(pool: &PgPool, base: &Path) -> Value {
    let rows = fetch_all_media(pool).await;
    let total_checked = rows.len() as i64;
    let original_dir = base.join("media/original");
    let mut tracked_ok: HashSet<PathBuf> = HashSet::new();
    let mut missing_by_hash: HashMap<String, MediaLite> = HashMap::new();
    for r in rows {
        if r.hash.is_none() {
            continue;
        }
        let abs = base.join(rel_slashes(&r.path));
        match std::fs::canonicalize(&abs) {
            Ok(c) if abs.is_file() => {
                tracked_ok.insert(c);
            }
            _ => {
                missing_by_hash.insert(r.hash.clone().unwrap(), r);
            }
        }
    }
    let total_missing = missing_by_hash.len() as i64;
    if missing_by_hash.is_empty() {
        return json!({
            "relinked": 0, "unresolved": 0,
            "total_checked": total_checked, "details": [],
        });
    }
    let mut relinked: i64 = 0;
    let mut details = Vec::new();
    let candidates: Vec<PathBuf> = collect_files(&original_dir)
        .into_iter()
        .filter(|f| is_supported(f))
        .filter(|f| {
            !std::fs::canonicalize(f)
                .map(|c| tracked_ok.contains(&c))
                .unwrap_or(false)
        })
        .collect();
    // Hash candidate files in small concurrent batches, stopping as soon as
    // every missing hash is resolved.
    for chunk in candidates.chunks(8) {
        if missing_by_hash.is_empty() {
            break;
        }
        let hashed = parallel_map(
            (),
            chunk.to_vec(),
            4,
            |_: (), files: Arc<Vec<PathBuf>>, i: usize| {
                let f = files[i].clone();
                async move {
                    let f_h = f.clone();
                    let h = tokio::task::spawn_blocking(move || {
                        media_helpers::hash_file_md5(&f_h)
                    })
                    .await
                    .ok()
                    .and_then(|r| r.ok());
                    (f, h)
                }
            },
        )
        .await;
        for (_, (f, h)) in hashed {
            if missing_by_hash.is_empty() {
                break;
            }
            let Some(h) = h else {
                continue;
            };
            let Some(m) = missing_by_hash.remove(&h) else {
                continue;
            };
            patch_job(
                "relink_media",
                json!({
                    "current_file": f.file_name().map(|s| s.to_string_lossy().into_owned()),
                    "relinked": relinked,
                    "unresolved": missing_by_hash.len() as i64,
                })
                .as_object()
                .unwrap(),
            );
            let new_rel = f
                .strip_prefix(base)
                .map(|p| p.to_string_lossy().replace('\\', "/"))
                .unwrap_or_else(|_| format!("media/original/{}", f.display()));
            // Drop a dangling transcoded reference (file moved with the original
            // or not at all); a still-present transcode keeps its old path.
            let new_transcoded = match &m.transcoded_path {
                Some(tp) if base.join(rel_slashes(tp)).is_file() => Some(tp.clone()),
                _ => None,
            };
            let _ = sqlx::query(
                "UPDATE blombooru_media SET path = $1, filename = $2, transcoded_path = $3 WHERE id = $4",
            )
            .bind(&new_rel)
            .bind(f.file_name().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default())
            .bind(&new_transcoded)
            .bind(m.id)
            .execute(pool)
            .await;
            // Regenerate the thumbnail when the old one is gone.
            let thumb_ok = match &m.thumbnail_path {
                Some(tp) => base.join(rel_slashes(tp)).is_file(),
                None => false,
            };
            if !thumb_ok {
                let updated = MediaLite {
                    id: m.id,
                    filename: f
                        .file_name()
                        .map(|s| s.to_string_lossy().into_owned())
                        .unwrap_or_default(),
                    path: new_rel.clone(),
                    transcoded_path: new_transcoded.clone(),
                    thumbnail_path: None,
                    hash: m.hash.clone(),
                    file_type: m.file_type.clone(),
                };
                let _ = generate_thumb(pool, base, &updated).await;
            }
            relinked += 1;
            details.push(json!({"media_id": m.id, "old_path": m.path, "new_path": new_rel}));
        }
    }
    json!({
        "relinked": relinked,
        "unresolved": missing_by_hash.len() as i64,
        "total_checked": total_checked,
        "total_missing": total_missing,
        "details": details,
    })
}

pub async fn relink_media(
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
    let base = state.settings.read().await.base_dir.clone();
    if background_wanted(&params) {
        let mut initial = base_idle(json!({"relinked": 0, "unresolved": 0}));
        initial["running"] = json!(true);
        initial["started_at"] = json!(now_iso());
        if !try_start_job("relink_media", initial) {
            let status = job_status("relink_media").unwrap_or_else(|| base_idle(json!({})));
            return Json(json!({"status": "already_running", "job": status})).into_response();
        }
        tokio::spawn(async move {
            let result = do_relink(&pool, &base).await;
            finish_job("relink_media", result);
        });
        let status = job_status("relink_media").unwrap_or_else(|| base_idle(json!({})));
        return Json(json!({"status": "started", "job": status})).into_response();
    }
    Json(do_relink(&pool, &base).await).into_response()
}

// ---------------------------------------------------------------------------
// Transcoding
// ---------------------------------------------------------------------------

pub(crate) fn transcode_idle() -> Value {
    base_idle(json!({
        "transcoded": 0, "already_transcoded": 0, "skipped": 0, "failed": 0,
        "current": 0, "total": 0, "last_result": Value::Null,
    }))
}

pub(crate) fn transcode_target_ext(path: &Path) -> &'static str {
    match path
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| e.to_lowercase())
        .as_deref()
    {
        Some("heic") | Some("heif") => ".webp",
        Some(ext)
            if [
                "png", "jpg", "jpeg", "gif", "bmp", "avif", "jxl", "tiff", "tif",
            ]
            .contains(&ext) =>
        {
            ".webp"
        }
        _ => ".mp4",
    }
}

async fn probe_codecs(path: &Path) -> Option<(String, String, String, Vec<String>)> {
    // Short probe only: 30s cap with kill-on-drop. Full transcodes via
    // `run_ffmpeg_transcode` deliberately remain untimed.
    let mut probe_cmd = tokio::process::Command::new("ffprobe");
    probe_cmd
        .args(["-v", "quiet", "-print_format", "json", "-show_streams"])
        .arg(path)
        .kill_on_drop(true);
    let out =
        match tokio::time::timeout(std::time::Duration::from_secs(30), probe_cmd.output()).await {
            Ok(Ok(o)) => o,
            _ => return None,
        };
    if !out.status.success() {
        return None;
    }
    let v: Value = serde_json::from_slice(&out.stdout).ok()?;
    let streams = v.get("streams")?.as_array()?;
    let video = streams
        .iter()
        .find(|s| s.get("codec_type").and_then(Value::as_str) == Some("video"))?;
    let vcodec = video
        .get("codec_name")
        .and_then(Value::as_str)
        .map(str::to_string)?;
    let profile = video
        .get("profile")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let pix_fmt = video
        .get("pix_fmt")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let acodecs: Vec<String> = streams
        .iter()
        .filter(|s| s.get("codec_type").and_then(Value::as_str) == Some("audio"))
        .filter_map(|s| {
            s.get("codec_name")
                .and_then(Value::as_str)
                .map(str::to_string)
        })
        .collect();
    Some((vcodec, profile, pix_fmt, acodecs))
}

/// Mirrors upstream `get_video_transcode_action` safety rules:
/// `.heic/.mov/.mkv/.avi` always transcode; `.mp4/.m4v/.webm` transcode
/// when the primary video/audio stream is not web-safe (H.264 profile and
/// pix-fmt, VP9 profile, primary audio codec). None = probe failed.
pub(crate) async fn transcode_required(path: &Path) -> Option<bool> {
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| e.to_lowercase())
        .unwrap_or_default();
    match ext.as_str() {
        "heic" | "heif" | "mov" | "mkv" | "avi" => return Some(true),
        "mp4" | "m4v" | "webm" => {}
        _ => return Some(false),
    }
    let (vcodec, profile, pix_fmt, acodecs) = probe_codecs(path).await?;
    let profile_l = profile.to_lowercase();
    let video_ok = match vcodec.as_str() {
        "h264" => {
            const UNSAFE: &[&str] = &[
                "high 10",
                "high 4:2:2",
                "high 4:4:4",
                "high 10 intra",
                "high 4:2:2 intra",
                "high 4:4:4 intra",
                "cavlc 4:4:4 intra",
            ];
            !UNSAFE.iter().any(|b| profile_l.contains(b))
                && !profile_l.contains("10")
                && (pix_fmt.is_empty() || ["yuv420p", "yuvj420p"].contains(&pix_fmt.as_str()))
        }
        "vp8" => true,
        "vp9" => !profile_l.contains("profile 2") && !profile_l.contains("profile 3"),
        "av1" => true,
        _ => false,
    };
    // Upstream judges only the primary (first) audio stream.
    let audio_ok = match acodecs.first() {
        None => true,
        Some(a) => ["aac", "mp3", "opus", "vorbis", "flac"].contains(&a.as_str()),
    };
    Some(!(video_ok && audio_ok))
}

pub(crate) async fn run_ffmpeg_transcode(src: &Path, dest: &Path, is_image: bool) -> bool {
    if let Some(parent) = dest.parent() {
        let _ = tokio::fs::create_dir_all(parent).await;
    }
    let mut cmd = tokio::process::Command::new("ffmpeg");
    cmd.args(["-y", "-v", "error", "-i"]).arg(src);
    if is_image {
        cmd.args(["-frames:v", "1", "-c:v", "libwebp", "-quality", "85"]);
    } else {
        cmd.args([
            "-c:v",
            "libx264",
            "-pix_fmt",
            "yuv420p",
            "-preset",
            "veryfast",
            "-crf",
            "20",
            "-c:a",
            "aac",
            "-movflags",
            "+faststart",
        ]);
    }
    cmd.arg(dest)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    match cmd.status().await {
        Ok(s) if s.success() && dest.is_file() => {
            if is_image {
                let embed_src = src.to_path_buf();
                let embed_dest = dest.to_path_buf();
                let _ = tokio::task::spawn_blocking(move || {
                    media_helpers::embed_icc_into_webp_file(&embed_src, &embed_dest)
                })
                .await;
            }
            true
        }
        _ => false,
    }
}

async fn do_transcode(pool: &PgPool, base: &Path) -> Value {
    let rows = fetch_all_media(pool).await;
    let total = rows.len() as i64;
    let transcoded = Arc::new(AtomicI64::new(0));
    let already = Arc::new(AtomicI64::new(0));
    let skipped = Arc::new(AtomicI64::new(0));
    let failed = Arc::new(AtomicI64::new(0));
    let done = Arc::new(AtomicI64::new(0));
    let _ = parallel_map(
        (pool.clone(), base.to_path_buf()),
        rows,
        2,
        {
            let transcoded = transcoded.clone();
            let already = already.clone();
            let skipped = skipped.clone();
            let failed = failed.clone();
            let done = done.clone();
            move |(pool, base): (PgPool, PathBuf), rows: Arc<Vec<MediaLite>>, i: usize| {
                let transcoded = transcoded.clone();
                let already = already.clone();
                let skipped = skipped.clone();
                let failed = failed.clone();
                let done = done.clone();
                async move {
                    let m = &rows[i];
                    let src = base.join(rel_slashes(&m.path));
                    if !src.is_file() {
                        skipped.fetch_add(1, Ordering::Relaxed);
                    } else {
                        let has_transcoded = match &m.transcoded_path {
                            Some(tp) => {
                                let p = base.join(rel_slashes(tp));
                                p.is_file()
                                    && std::fs::metadata(&p)
                                        .map(|md| md.len() > 0)
                                        .unwrap_or(false)
                            }
                            None => false,
                        };
                        if has_transcoded {
                            already.fetch_add(1, Ordering::Relaxed);
                        } else {
                            match transcode_required(&src).await {
                                Some(true) => {
                                    let ext = transcode_target_ext(&src);
                                    let rel_norm = rel_slashes(&m.path);
                                    let stem_rel = rel_norm
                                        .strip_prefix("media/original/")
                                        .unwrap_or(&rel_norm);
                                    // Upstream appends the target extension to the full
                                    // original filename (clip.mkv.mp4).
                                    let dest_rel =
                                        format!("media/transcoded/{}{}", stem_rel, ext);
                                    let dest = base.join(&dest_rel);
                                    let is_image = m.file_type != "video";
                                    if run_ffmpeg_transcode(&src, &dest, is_image).await {
                                        let _ = sqlx::query(
                                            "UPDATE blombooru_media SET transcoded_path = $1 WHERE id = $2",
                                        )
                                        .bind(&dest_rel)
                                        .bind(m.id)
                                        .execute(&pool)
                                        .await;
                                        transcoded.fetch_add(1, Ordering::Relaxed);
                                    } else {
                                        failed.fetch_add(1, Ordering::Relaxed);
                                    }
                                }
                                Some(false) => {
                                    skipped.fetch_add(1, Ordering::Relaxed);
                                }
                                None => {
                                    failed.fetch_add(1, Ordering::Relaxed);
                                }
                            }
                        }
                    }
                    let cur = done.fetch_add(1, Ordering::Relaxed) + 1;
                    patch_job(
                        "transcode_media",
                        json!({
                            "current": cur, "total": total,
                            "current_file": m.filename,
                            "transcoded": transcoded.load(Ordering::Relaxed),
                            "already_transcoded": already.load(Ordering::Relaxed),
                            "skipped": skipped.load(Ordering::Relaxed),
                            "failed": failed.load(Ordering::Relaxed),
                        })
                        .as_object()
                        .unwrap(),
                    );
                }
            }
        },
    )
    .await;
    json!({
        "transcoded": transcoded.load(Ordering::Relaxed),
        "already_transcoded": already.load(Ordering::Relaxed),
        "skipped": skipped.load(Ordering::Relaxed),
        "failed": failed.load(Ordering::Relaxed),
        "total": total,
    })
}

pub async fn transcode_media(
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
    let base = state.settings.read().await.base_dir.clone();
    let mut initial = transcode_idle();
    initial["running"] = json!(true);
    initial["started_at"] = json!(now_iso());
    if !try_start_job("transcode_media", initial) {
        return err(StatusCode::CONFLICT, "common.processing");
    }
    tokio::spawn(async move {
        let result = do_transcode(&pool, &base).await;
        finish_job("transcode_media", result);
    });
    Json(json!({
        "status": "started",
        "message": "Transcoding job started in background",
    }))
    .into_response()
}

pub async fn transcode_media_status(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Query(params): Query<HashMap<String, String>>,
) -> Response {
    if let Err(r) = admin(&state, &headers, &params).await {
        return r;
    }
    let mut v = job_status("transcode_media").unwrap_or_else(transcode_idle);
    if !v
        .as_object()
        .map(|o| o.contains_key("last_result"))
        .unwrap_or(false)
    {
        v["last_result"] = Value::Null;
    }
    Json(v).into_response()
}

// ---------------------------------------------------------------------------
// Near-duplicate pHash backfill (256-bit DCT hash, upstream-compatible bits)
// ---------------------------------------------------------------------------

/// DCT-II based 256-bit hash over a 64x64 grayscale plane (upstream
/// `compute_phash_from_image` minus border trimming): block is the 16x16
/// coefficients at u,v in 1..=16 of the 64-point DCT; even-frequency
/// columns (1-based) are thresholded at their median, odd columns at 0.
/// Returns None for flat images (no coefficient spread), matching upstream.
pub(crate) fn phash_from_gray64(px: &[[f32; 64]; 64]) -> Option<String> {
    // 2D DCT-II (unnormalized — thresholds are scale-invariant here).
    let mut block = [[0f32; 16]; 16];
    let mut min = f32::INFINITY;
    let mut max = f32::NEG_INFINITY;
    for u in 1..=16usize {
        for v in 1..=16usize {
            let mut sum = 0f32;
            for (y, row) in px.iter().enumerate() {
                let cy = (((2 * y + 1) as f32) * (u as f32) * std::f32::consts::PI / 128.0).cos();
                for (x, pix) in row.iter().enumerate() {
                    let cx =
                        (((2 * x + 1) as f32) * (v as f32) * std::f32::consts::PI / 128.0).cos();
                    sum += pix * cx * cy;
                }
            }
            block[u - 1][v - 1] = sum;
            min = min.min(sum);
            max = max.max(sum);
        }
    }
    // Flat planes leave only float noise (~1e-2 at this scale); real image
    // coefficient spreads are orders of magnitude larger.
    if max - min < 1.0 {
        return None;
    }
    let mut even_cols: Vec<f32> = Vec::with_capacity(128);
    for row in block.iter() {
        for (idx, val) in row.iter().enumerate() {
            if idx % 2 == 1 {
                even_cols.push(*val);
            }
        }
    }
    even_cols.sort_by(|a, b| a.partial_cmp(b).unwrap());
    let median = even_cols[even_cols.len() / 2];
    let mut bytes = [0u8; 32];
    for (r, row) in block.iter().enumerate() {
        for (c, val) in row.iter().enumerate() {
            let bit = if c % 2 == 1 {
                *val > median
            } else {
                *val > 0.0
            };
            if bit {
                let i = r * 16 + c;
                bytes[i / 8] |= 1 << (7 - (i % 8));
            }
        }
    }
    Some(hex::encode(bytes))
}

pub(crate) fn phash_for_file(path: &Path) -> Option<String> {
    let img = image::open(path).ok()?;
    let gray = img.to_luma8();
    let small = image::imageops::resize(&gray, 64, 64, image::imageops::FilterType::Lanczos3);
    let mut px = [[0f32; 64]; 64];
    for (y, row) in px.iter_mut().enumerate() {
        for (x, pix) in row.iter_mut().enumerate() {
            *pix = small.get_pixel(x as u32, y as u32)[0] as f32;
        }
    }
    phash_from_gray64(&px)
}

pub(crate) fn backfill_idle() -> Value {
    json!({
        "running": false, "total": 0, "processed": 0, "hashed": 0, "failed": 0,
        "current_file": null, "error": null, "started_at": null, "finished_at": null,
        "result": null,
    })
}

async fn do_phash_backfill(pool: &PgPool, base: &Path) -> Value {
    let rows: Vec<(i32, String, String, Option<String>, String)> = sqlx::query_as(
        "SELECT id, filename, path, thumbnail_path, file_type::text \
         FROM blombooru_media WHERE phash IS NULL \
           AND file_type::text IN ('image','gif','video') ORDER BY id",
    )
    .fetch_all(pool)
    .await
    .unwrap_or_default();
    let total = rows.len() as i64;
    let hashed = Arc::new(AtomicI64::new(0));
    let failed = Arc::new(AtomicI64::new(0));
    let done = Arc::new(AtomicI64::new(0));
    let _ = parallel_map(
        (pool.clone(), base.to_path_buf()),
        rows,
        4,
        {
            let hashed = hashed.clone();
            let failed = failed.clone();
            let done = done.clone();
            move |(pool, base): (PgPool, PathBuf), rows: Arc<Vec<(i32, String, String, Option<String>, String)>>, i: usize| {
                let hashed = hashed.clone();
                let failed = failed.clone();
                let done = done.clone();
                async move {
                    let (id, filename, path, thumbnail_path, file_type) = &rows[i];
                    // Videos hash from their thumbnail frame when available.
                    let src = if file_type == "video" {
                        match thumbnail_path {
                            Some(tp) => base.join(rel_slashes(tp)),
                            None => base.join(rel_slashes(path)),
                        }
                    } else {
                        base.join(rel_slashes(path))
                    };
                    let computed = tokio::task::spawn_blocking(move || phash_for_file(&src))
                        .await
                        .unwrap_or(None);
                    match computed {
                        Some(h) => {
                            let _ = sqlx::query(
                                "UPDATE blombooru_media SET phash = $1 WHERE id = $2",
                            )
                            .bind(&h)
                            .bind(id)
                            .execute(&pool)
                            .await;
                            hashed.fetch_add(1, Ordering::Relaxed);
                        }
                        None => {
                            failed.fetch_add(1, Ordering::Relaxed);
                        }
                    }
                    let cur = done.fetch_add(1, Ordering::Relaxed) + 1;
                    patch_job(
                        "near_duplicate_backfill",
                        json!({
                            "current": cur, "total": total,
                            "processed": cur, "current_file": filename,
                            "hashed": hashed.load(Ordering::Relaxed),
                            "failed": failed.load(Ordering::Relaxed),
                        })
                        .as_object()
                        .unwrap(),
                    );
                }
            }
        },
    )
    .await;
    json!({
        "total": total,
        "processed": total,
        "hashed": hashed.load(Ordering::Relaxed),
        "failed": failed.load(Ordering::Relaxed),
    })
}

pub async fn near_duplicates_backfill(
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
    let pending: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM blombooru_media WHERE phash IS NULL AND file_type::text IN ('image','gif','video')",
    )
    .fetch_one(&pool)
    .await
    .unwrap_or(0);
    let mut initial = backfill_idle();
    initial["running"] = json!(true);
    initial["started_at"] = json!(now_iso());
    initial["total"] = json!(pending);
    let started = try_start_job("near_duplicate_backfill", initial);
    if started {
        let base = state.settings.read().await.base_dir.clone();
        tokio::spawn(async move {
            let result = do_phash_backfill(&pool, &base).await;
            finish_job("near_duplicate_backfill", result);
        });
    }
    let backfill = job_status("near_duplicate_backfill").unwrap_or_else(backfill_idle);
    Json(json!({"started": started, "pending": pending, "backfill": backfill})).into_response()
}

// ---------------------------------------------------------------------------
// Small admin toggles: admin-mode cookie + username change
// ---------------------------------------------------------------------------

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

/// Any logged-in user (upstream `get_current_admin_user`) — deliberately
/// does NOT require the `admin_mode` cookie, since this endpoint sets it.
async fn require_login_user(
    state: &Arc<AppState>,
    headers: &HeaderMap,
) -> Result<String, Response> {
    let pool = match pool(state).await {
        Ok(p) => p,
        Err(r) => return Err(r),
    };
    let secret = state.settings.read().await.secret_key();
    let token = cookie_value(headers, "admin_token").or_else(|| {
        headers
            .get(header::AUTHORIZATION)
            .and_then(|v| v.to_str().ok())
            .and_then(|a| a.strip_prefix("Bearer ").map(str::to_string))
    });
    let Some(token) = token else {
        let mut r = err(StatusCode::UNAUTHORIZED, "Not authenticated");
        r.headers_mut()
            .insert(header::WWW_AUTHENTICATE, "Bearer".parse().unwrap());
        return Err(r);
    };
    let Some((sub, ver)) = auth::decode_token_with_version(&token, &secret, auth::now_unix())
    else {
        return Err(err(StatusCode::UNAUTHORIZED, "Not authenticated"));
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
        _ => return Err(err(StatusCode::UNAUTHORIZED, "Not authenticated")),
    }
    Ok(sub)
}

pub async fn toggle_admin_mode(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Query(params): Query<HashMap<String, String>>,
) -> Response {
    if let Err(r) = require_login_user(&state, &headers).await {
        return r;
    }
    let enabled = match params.get("enabled").map(|s| s.as_str()) {
        Some("true") | Some("True") | Some("1") => true,
        Some("false") | Some("False") | Some("0") => false,
        _ => {
            return err(
                StatusCode::BAD_REQUEST,
                "enabled query parameter is required",
            )
        }
    };
    let secure = crate::secure_cookie_flag(&state, &headers);
    let cookie = if enabled {
        let mut c = format!(
            "admin_mode=true; Max-Age={}; Path=/; SameSite=Lax",
            auth::ACCESS_TOKEN_EXPIRE_MINUTES * 60
        );
        if secure {
            c.push_str("; Secure");
        }
        c
    } else {
        "admin_mode=; Max-Age=0; Path=/; SameSite=Lax".to_string()
    };
    let mut resp = Json(json!({"admin_mode": enabled})).into_response();
    resp.headers_mut()
        .append(header::SET_COOKIE, cookie.parse().unwrap());
    resp
}

pub async fn update_admin_username(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Query(params): Query<HashMap<String, String>>,
    Json(payload): Json<Value>,
) -> Response {
    let username = match admin(&state, &headers, &params).await {
        Ok(u) => u,
        Err(r) => return r,
    };
    let new_username = payload
        .get("new_username")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_string();
    if new_username.is_empty() {
        return err(StatusCode::BAD_REQUEST, "New username is required");
    }
    if new_username.len() > 50 {
        return err(
            StatusCode::BAD_REQUEST,
            "Username is too long (max 50 characters)",
        );
    }
    let pool = match pool(&state).await {
        Ok(p) => p,
        Err(r) => return r,
    };
    let clash: Option<(i32,)> =
        sqlx::query_as("SELECT id FROM blombooru_users WHERE username = $1 AND username <> $2")
            .bind(&new_username)
            .bind(&username)
            .fetch_optional(&pool)
            .await
            .ok()
            .flatten();
    if clash.is_some() {
        return err(StatusCode::BAD_REQUEST, "Username already exists");
    }
    if let Err(e) = sqlx::query("UPDATE blombooru_users SET username = $1 WHERE username = $2")
        .bind(&new_username)
        .bind(&username)
        .execute(&pool)
        .await
    {
        tracing::error!("username update failed: {}", e);
        return err(StatusCode::BAD_REQUEST, "Username already exists");
    }
    // Re-issue the session cookie under the new name (upstream behaviour),
    // otherwise the next request would fail user lookup.
    let secret = state.settings.read().await.secret_key();
    let exp = auth::now_unix() + auth::ACCESS_TOKEN_EXPIRE_MINUTES * 60;
    let ver: (i32,) = sqlx::query_as(
        "SELECT COALESCE(token_version, 0) FROM blombooru_users WHERE username = $1",
    )
    .bind(&new_username)
    .fetch_optional(&pool)
    .await
    .ok()
    .flatten()
    .unwrap_or((0,));
    let token = auth::create_token_with_version(&new_username, &secret, exp, i64::from(ver.0));
    let secure = crate::secure_cookie_flag(&state, &headers);
    let mut cookie = format!(
        "admin_token={}; Max-Age={}; Path=/; HttpOnly; SameSite=Lax",
        token,
        auth::ACCESS_TOKEN_EXPIRE_MINUTES * 60
    );
    if secure {
        cookie.push_str("; Secure");
    }
    let mut resp = Json(json!({
        "message_key": "notifications.admin.username_updated",
        "new_username": new_username,
    }))
    .into_response();
    resp.headers_mut()
        .append(header::SET_COOKIE, cookie.parse().unwrap());
    resp
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn phash_flat_image_is_none() {
        let px = [[128f32; 64]; 64];
        assert!(phash_from_gray64(&px).is_none());
    }

    #[test]
    fn phash_gradient_is_64_hex_and_deterministic() {
        let mut px = [[0f32; 64]; 64];
        for (y, row) in px.iter_mut().enumerate() {
            for (x, pix) in row.iter_mut().enumerate() {
                *pix = ((x * 4 + y * 2) % 256) as f32;
            }
        }
        let a = phash_from_gray64(&px).expect("gradient hashes");
        let b = phash_from_gray64(&px).expect("gradient hashes");
        assert_eq!(a, b);
        assert_eq!(a.len(), 64);
        assert!(a.chars().all(|c| c.is_ascii_hexdigit()));
    }

    #[test]
    fn transcode_required_extensions() {
        assert_eq!(transcode_target_ext(Path::new("a/b.heic")), ".webp");
        assert_eq!(transcode_target_ext(Path::new("a/b.mkv")), ".mp4");
        assert_eq!(transcode_target_ext(Path::new("a/b.mp4")), ".mp4");
    }
}
