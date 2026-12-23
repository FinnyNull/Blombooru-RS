//! P1 read-path API handlers: media list/search/detail, file + thumbnail
//! serving, tags, albums, and Danbooru v2 read compatibility.
//! Response shapes mirror upstream `schemas.py` / route handlers.

use crate::auth;
use crate::models::{AlbumRow, MediaRow, MediaTagRow, TagRow, ALBUM_COLS, MEDIA_COLS, TAG_COLS};
use crate::search::{self, Bind};
use crate::AppState;
use axum::extract::{Path, Query, State};
use axum::http::{header, HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use chrono::{DateTime, Utc};
use serde_json::{json, Value};
use sqlx::{FromRow, PgPool, Row};
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

macro_rules! bind_all {
    ($q:expr, $binds:expr) => {{
        let mut query = $q;
        for b in $binds {
            query = match b {
                Bind::Text(v) => query.bind(v.clone()),
                Bind::Int(v) => query.bind(*v),
                Bind::Float(v) => query.bind(*v),
                Bind::TextArray(v) => query.bind(v.clone()),
                Bind::Ts(v) => query.bind(*v),
            };
        }
        query
    }};
}

fn err(status: StatusCode, detail: &str) -> Response {
    (status, Json(json!({"detail": detail}))).into_response()
}

// API-key auth caches: positive lookups live briefly (revocation bounds), and
// `last_used_at` writes are throttled to once a minute per key.
const API_KEY_VALID_TTL: Duration = Duration::from_secs(10);
const API_KEY_LAST_USED_INTERVAL: Duration = Duration::from_secs(60);

fn api_key_valid_cache() -> &'static Mutex<HashMap<String, Instant>> {
    static CACHE: OnceLock<Mutex<HashMap<String, Instant>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

fn api_key_touched() -> &'static Mutex<HashMap<String, Instant>> {
    static CACHE: OnceLock<Mutex<HashMap<String, Instant>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

pub(crate) async fn pool(state: &Arc<AppState>) -> Result<PgPool, Response> {
    match state.pool.read().await.clone() {
        Some(p) => Ok(p),
        None => Err(err(
            StatusCode::SERVICE_UNAVAILABLE,
            "Database not initialized. Please complete onboarding first.",
        )),
    }
}

fn fmt_ts(dt: &DateTime<Utc>) -> String {
    dt.format("%Y-%m-%dT%H:%M:%S%.3f+00:00").to_string()
}

fn opt_ts(dt: &Option<DateTime<Utc>>) -> Option<String> {
    dt.as_ref().map(fmt_ts)
}

/// If `require_auth` is enabled in settings, the caller must present a valid
/// admin JWT (cookie or Bearer) or a known API key. Mirrors upstream
/// `auth_middleware` read gating (secure mode).
pub(crate) async fn check_read_access(
    state: &Arc<AppState>,
    headers: &HeaderMap,
    query: &HashMap<String, String>,
) -> Result<(), Response> {
    let (settings_read, pool_opt) = {
        let s = state.settings.read().await;
        if !s.require_auth() {
            return Ok(());
        }
        (s.secret_key(), state.pool.read().await.clone())
    };
    let secret = settings_read;
    // Cookie or Bearer JWT
    let mut token: Option<String> = None;
    if let Some(cookie) = headers.get(header::COOKIE).and_then(|v| v.to_str().ok()) {
        for part in cookie.split(';') {
            let part = part.trim();
            if let Some(v) = part.strip_prefix("admin_token=") {
                token = Some(v.to_string());
            }
        }
    }
    if token.is_none() {
        if let Some(authz) = headers
            .get(header::AUTHORIZATION)
            .and_then(|v| v.to_str().ok())
        {
            if let Some(t) = authz.strip_prefix("Bearer ") {
                if !t.starts_with("blom_") {
                    token = Some(t.to_string());
                }
            }
        }
    }
    if let Some(t) = token {
        if let Some((sub, ver)) = auth::decode_token_with_version(&t, &secret, auth::now_unix()) {
            if let Some(p) = &pool_opt {
                if matches!(auth::current_token_version(p, &sub).await, Some(current) if i64::from(current) == ver)
                {
                    return Ok(());
                }
            }
        }
    }
    // API key (header or query)
    let mut key: Option<String> = query.get("api_key").cloned();
    if key.is_none() {
        if let Some(authz) = headers
            .get(header::AUTHORIZATION)
            .and_then(|v| v.to_str().ok())
        {
            if let Some(t) = authz.strip_prefix("Bearer ") {
                if t.starts_with("blom_") {
                    key = Some(t.to_string());
                }
            } else if authz.starts_with("blom_") {
                key = Some(authz.to_string());
            }
        }
    }
    if let (Some(p), Some(k)) = (pool_opt.clone(), key) {
        // Hash once (sha256 of the key) and reuse it for lookup and touch.
        let hash = auth::hash_api_key(&k);
        let now = Instant::now();
        let cached_valid = api_key_valid_cache()
            .lock()
            .map(|c| c.get(&hash).map(|until| *until > now).unwrap_or(false))
            .unwrap_or(false);
        let valid = if cached_valid {
            true
        } else {
            let found: Option<(i32,)> = sqlx::query_as(
                "SELECT user_id FROM blombooru_api_keys WHERE key_hash = $1 AND is_active = TRUE",
            )
            .bind(&hash)
            .fetch_optional(&p)
            .await
            .ok()
            .flatten();
            if found.is_some() {
                if let Ok(mut cache) = api_key_valid_cache().lock() {
                    if cache.len() >= 1024 {
                        cache.retain(|_, until| *until > now);
                        if cache.len() >= 1024 {
                            cache.clear();
                        }
                    }
                    cache.insert(hash.clone(), now + API_KEY_VALID_TTL);
                }
                true
            } else {
                false
            }
        };
        if valid {
            // Throttle last_used_at to once a minute per key; the write is
            // fire-and-forget so it never delays the request.
            let due = {
                let mut touched = match api_key_touched().lock() {
                    Ok(g) => g,
                    Err(e) => e.into_inner(),
                };
                let due = touched
                    .get(&hash)
                    .map(|t| now.duration_since(*t) >= API_KEY_LAST_USED_INTERVAL)
                    .unwrap_or(true);
                if due {
                    if touched.len() >= 1024 {
                        touched.retain(|_, t| now.duration_since(*t) < API_KEY_LAST_USED_INTERVAL);
                    }
                    touched.insert(hash.clone(), now);
                }
                due
            };
            if due {
                let p = p.clone();
                let hash = hash.clone();
                tokio::spawn(async move {
                    let _ = sqlx::query(
                        "UPDATE blombooru_api_keys SET last_used_at = now() WHERE key_hash = $1",
                    )
                    .bind(hash)
                    .execute(&p)
                    .await;
                });
            }
            return Ok(());
        }
    }
    if pool_opt.is_none() {
        return Err(err(
            StatusCode::SERVICE_UNAVAILABLE,
            "Database not initialized. Please complete onboarding first.",
        ));
    }
    Err(err(StatusCode::UNAUTHORIZED, "Authentication required"))
}

fn qparam(params: &HashMap<String, String>, key: &str) -> Option<String> {
    params
        .get(key)
        .and_then(|v| if v.is_empty() { None } else { Some(v.clone()) })
}

fn parse_page(params: &HashMap<String, String>) -> i64 {
    params
        .get("page")
        .and_then(|v| v.parse().ok())
        .filter(|p| *p > 0)
        .unwrap_or(1)
}

pub(crate) struct MediaTags {
    pub(crate) row: MediaTagRow,
    pub(crate) implied_by_names: Vec<Vec<String>>,
}

pub(crate) async fn fetch_media_tags(pool: &PgPool, ids: &[i32]) -> HashMap<i32, Vec<MediaTags>> {
    let mut out: HashMap<i32, Vec<MediaTags>> = HashMap::new();
    if ids.is_empty() {
        return out;
    }
    let rows: Vec<MediaTagRow> = sqlx::query_as(
        "SELECT mt.media_id, mt.tag_id, t.name, t.category::text AS category, \
         t.rating::text AS rating, t.post_count, t.created_at, mt.implied, mt.implied_by \
         FROM blombooru_media_tags mt JOIN blombooru_tags t ON t.id = mt.tag_id \
         WHERE mt.media_id = ANY($1) ORDER BY t.name",
    )
    .bind(ids)
    .fetch_all(pool)
    .await
    .unwrap_or_default();

    // Resolve implied_by tag ids -> names (upstream MediaResponse validator).
    let mut missing: HashSet<i32> = HashSet::new();
    for r in &rows {
        collect_implied_ids(&r.implied_by, &mut missing);
    }
    let mut id_to_name: HashMap<i32, String> =
        rows.iter().map(|r| (r.tag_id, r.name.clone())).collect();
    if !missing.is_empty() {
        let wanted: Vec<i32> = missing.into_iter().collect();
        if let Ok(pairs) = sqlx::query_as::<_, (i32, String)>(
            "SELECT id, name FROM blombooru_tags WHERE id = ANY($1)",
        )
        .bind(&wanted)
        .fetch_all(pool)
        .await
        {
            for (id, name) in pairs {
                id_to_name.insert(id, name);
            }
        }
    }

    for r in rows {
        let names = resolve_implied_by(&r.implied_by, r.implied, &id_to_name);
        out.entry(r.media_id).or_default().push(MediaTags {
            row: r,
            implied_by_names: names,
        });
    }
    out
}

fn collect_implied_ids(v: &Option<Value>, out: &mut HashSet<i32>) {
    if let Some(Value::Array(groups)) = v {
        for g in groups {
            if let Value::Array(items) = g {
                for item in items {
                    if let Some(n) = item.as_i64() {
                        out.insert(n as i32);
                    }
                }
            }
        }
    }
}

fn resolve_implied_by(
    v: &Option<Value>,
    implied: bool,
    id_to_name: &HashMap<i32, String>,
) -> Vec<Vec<String>> {
    if !implied {
        return Vec::new();
    }
    let Some(Value::Array(groups)) = v else {
        return Vec::new();
    };
    let mut result: Vec<Vec<String>> = Vec::new();
    for g in groups {
        let Value::Array(items) = g else { continue };
        let mut names: Vec<String> = Vec::new();
        for item in items {
            match item {
                Value::Number(n) => {
                    if let Some(id) = n.as_i64() {
                        if let Some(name) = id_to_name.get(&(id as i32)) {
                            names.push(name.clone());
                        }
                    }
                }
                Value::String(s) if !s.trim().is_empty() => names.push(s.trim().to_string()),
                _ => {}
            }
        }
        names.sort();
        names.dedup();
        if !names.is_empty() && !result.contains(&names) {
            result.push(names);
        }
    }
    result
}

fn tag_to_json(t: &TagRow) -> Value {
    json!({
        "id": t.id,
        "name": t.name,
        "category": t.category,
        "rating": t.rating.clone().unwrap_or_else(|| "none".into()),
        "post_count": t.post_count.unwrap_or(0),
        "created_at": opt_ts(&t.created_at),
    })
}

fn media_tag_to_json(mt: &MediaTags) -> Value {
    let r = &mt.row;
    json!({
        "id": r.tag_id,
        "name": r.name,
        "category": r.category,
        "rating": r.rating.clone().unwrap_or_else(|| "none".into()),
        "post_count": r.post_count.unwrap_or(0),
        "created_at": opt_ts(&r.created_at),
        "implied": r.implied,
        "implied_by": mt.implied_by_names,
    })
}

pub(crate) fn media_to_json(m: &MediaRow, tags: Option<&Vec<MediaTags>>) -> Value {
    json!({
        "id": m.id,
        "filename": m.filename,
        "path": m.path,
        "transcoded_path": m.transcoded_path,
        "thumbnail_path": m.thumbnail_path,
        "hash": m.hash.clone().unwrap_or_default(),
        "file_type": m.file_type,
        "mime_type": m.mime_type,
        "file_size": m.file_size.unwrap_or(0),
        "width": m.width,
        "height": m.height,
        "duration": m.duration,
        "rating": m.rating,
        "uploaded_at": fmt_ts(&m.uploaded_at),
        "custom_date": opt_ts(&m.custom_date).unwrap_or_else(|| fmt_ts(&m.uploaded_at)),
        "is_shared": m.is_shared.unwrap_or(false),
        "share_uuid": m.share_uuid,
        "share_language": m.share_language,
        "source": m.source,
        "description": m.description,
        "description_enlarged": m.description_enlarged.unwrap_or(false),
        "parent_id": m.parent_id,
        "parent_sort_position": m.parent_sort_position,
        "has_children": m.has_children,
        "tags": tags.map(|ts| ts.iter().map(media_tag_to_json).collect::<Vec<_>>()).unwrap_or_default(),
    })
}

pub(crate) async fn fetch_media_by_id(pool: &PgPool, id: i32) -> Option<MediaRow> {
    sqlx::query_as(&format!(
        "SELECT {} FROM blombooru_media m WHERE m.id = $1",
        MEDIA_COLS
    ))
    .bind(id)
    .fetch_optional(pool)
    .await
    .ok()
    .flatten()
}

/// Shared star ratings (Rust-only `blombooru_media_stars` table) for the
/// given media ids. Missing/unrated media are simply absent from the map;
/// a failed query (e.g. migration not yet applied) degrades to empty.
pub(crate) async fn fetch_stars_map(pool: &PgPool, ids: &[i32]) -> HashMap<i32, f64> {
    if ids.is_empty() {
        return HashMap::new();
    }
    let rows: Vec<(i32, f64)> = sqlx::query_as(
        "SELECT media_id, stars FROM blombooru_media_stars WHERE media_id = ANY($1)",
    )
    .bind(ids)
    .fetch_all(pool)
    .await
    .unwrap_or_default();
    rows.into_iter().collect()
}

/// Shared core for GET /api/media (list) and GET /api/search.
async fn list_media(
    state: &Arc<AppState>,
    headers: &HeaderMap,
    params: &HashMap<String, String>,
    is_search: bool,
) -> Response {
    if let Err(r) = check_read_access(state, headers, params).await {
        return r;
    }
    let pool = match pool(state).await {
        Ok(p) => p,
        Err(r) => return r,
    };
    let cache_key = state.cache.as_ref().map(|_| {
        crate::cache::cache_key(
            if is_search { "search" } else { "media_list" },
            &crate::cache::url_with_params(
                if is_search {
                    "/api/search"
                } else {
                    "/api/media/"
                },
                params,
            ),
        )
    });
    let _flight = match (&state.cache, &cache_key) {
        (Some(c), Some(k)) => {
            let (cached, flight) = c.get_bytes_coalesced(k).await;
            if let Some(body) = cached {
                return crate::cache::response_from_bytes(body, "application/json");
            }
            flight
        }
        _ => None,
    };
    let (settings_default_sort, settings_default_order, items_per_page) = {
        let s = state.settings.read().await;
        (s.default_sort(), s.default_order(), s.items_per_page())
    };
    let page = parse_page(params);
    let limit: i64 = params
        .get("limit")
        .and_then(|v| v.parse().ok())
        .filter(|n| *n > 0)
        .unwrap_or(items_per_page);
    let q = params.get("q").cloned().unwrap_or_default();
    let parsed = search::parse_query(&q);

    let sidebar: Option<Vec<String>> = params.get("rating").and_then(|r| {
        let list = search::parse_rating_filter(r);
        if !list.is_empty() && list.len() < 3 {
            Some(list)
        } else {
            None
        }
    });
    let sidebar_active = sidebar.is_some();

    let (where_sql, binds) = search::build_where(&pool, &parsed, sidebar).await;
    let where_part = if where_sql.is_empty() {
        String::new()
    } else {
        format!("WHERE {}", where_sql)
    };

    let count_sql = format!("SELECT COUNT(*) FROM blombooru_media m {}", where_part);
    // The unfiltered total only changes when media change (write-time cache
    // invalidation), so cache it instead of counting the whole table.
    let total_cache_key = if where_part.is_empty() {
        state
            .cache
            .as_ref()
            .map(|_| crate::cache::cache_key("media_list", "unfiltered_total"))
    } else {
        None
    };

    let (sort_base, ascending) = match &parsed.order {
        Some((base, asc)) => (base.clone(), *asc),
        None => {
            let s = params.get("sort").cloned().unwrap_or(settings_default_sort);
            let o = params
                .get("order")
                .cloned()
                .unwrap_or(settings_default_order);
            (s, o.eq_ignore_ascii_case("asc"))
        }
    };
    let order_clause = search::media_order_clause(
        &sort_base,
        ascending,
        params.get("seed").map(|s| s.as_str()),
    );
    let offset = (page - 1) * limit;
    let mut page_binds = binds.clone();
    page_binds.push(Bind::Int(limit));
    let limit_ph = page_binds.len();
    page_binds.push(Bind::Int(offset));
    let offset_ph = page_binds.len();

    // The page query carries the total as a window count, so a filtered
    // list costs one query instead of COUNT(*) plus the page. Without a
    // filter there is no benefit: the window forces a scan of every row
    // before LIMIT, so the page can stop early and the cheap aggregate
    // count runs only when the page is past the end.
    let window_col = if where_part.is_empty() {
        ""
    } else {
        ", COUNT(*) OVER() AS total_count"
    };
    let page_sql = format!(
        "SELECT {}{} FROM blombooru_media m {} ORDER BY {} LIMIT ${} OFFSET ${}",
        MEDIA_COLS, window_col, where_part, order_clause, limit_ph, offset_ph
    );
    let raw_rows: Vec<sqlx::postgres::PgRow> = match bind_all!(sqlx::query(&page_sql), &page_binds)
        .fetch_all(&pool)
        .await
    {
        Ok(r) => r,
        Err(e) => {
            tracing::error!("media list failed: {}", e);
            return err(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Failed to retrieve media list",
            );
        }
    };
    let mut window_total: Option<i64> = None;
    let mut rows: Vec<MediaRow> = Vec::with_capacity(raw_rows.len());
    for row in &raw_rows {
        if window_total.is_none() {
            window_total = row.try_get::<i64, _>("total_count").ok();
        }
        match MediaRow::from_row(row) {
            Ok(m) => rows.push(m),
            Err(e) => {
                tracing::error!("media list row decode failed: {}", e);
                return err(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "Failed to retrieve media list",
                );
            }
        }
    }
    // Empty page (offset past the end): there is no window row to read the
    // total from, so only then run the separate count.
    let total: i64 = match window_total {
        Some(t) => t,
        None => {
            let cached = match (&state.cache, &total_cache_key) {
                (Some(c), Some(k)) => c.get(k).await.and_then(|v| v.as_i64()),
                _ => None,
            };
            match cached {
                Some(t) => t,
                None => {
                    let counted = match bind_all!(sqlx::query_scalar(&count_sql), &binds)
                        .fetch_one(&pool)
                        .await
                    {
                        Ok(t) => t,
                        Err(e) => {
                            tracing::error!("media count failed: {}", e);
                            return err(
                                StatusCode::INTERNAL_SERVER_ERROR,
                                "Failed to retrieve media list",
                            );
                        }
                    };
                    if let (Some(c), Some(k)) = (&state.cache, &total_cache_key) {
                        c.set(k, &json!(counted)).await;
                    }
                    counted
                }
            }
        }
    };
    let unfiltered_total = if total == 0 && sidebar_active {
        let (w2, b2) = search::build_where(&pool, &parsed, None).await;
        let wp2 = if w2.is_empty() {
            String::new()
        } else {
            format!("WHERE {}", w2)
        };
        let sql2 = format!("SELECT COUNT(*) FROM blombooru_media m {}", wp2);
        bind_all!(sqlx::query_scalar(&sql2), &b2)
            .fetch_one(&pool)
            .await
            .unwrap_or(0)
    } else {
        total
    };
    let ids: Vec<i32> = rows.iter().map(|r| r.id).collect();
    let tags_map = fetch_media_tags(&pool, &ids).await;
    let stars_map = fetch_stars_map(&pool, &ids).await;
    let items: Vec<Value> = rows
        .iter()
        .map(|m| {
            let mut v = media_to_json(m, tags_map.get(&m.id));
            v["stars"] = json!(stars_map.get(&m.id).copied());
            v
        })
        .collect();
    let pages = if limit > 0 {
        ((total + limit - 1) / limit).max(1)
    } else {
        1
    };

    let mut body = json!({
        "items": items,
        "total": total,
        "unfiltered_total": unfiltered_total,
        "page": page,
        "pages": pages,
    });
    if is_search {
        body["query"] = Value::String(canonicalize(&q));
    }
    let bytes = crate::cache::json_bytes(&body);
    if let (Some(c), Some(k)) = (&state.cache, &cache_key) {
        c.set_bytes(k, bytes.clone()).await;
    }
    crate::cache::response_from_bytes(bytes, "application/json")
}

pub(crate) fn canonicalize(q: &str) -> String {
    search::tokenize(q)
        .iter()
        .map(|t| match &t.key {
            Some(k) => format!("{}{}:{}", if t.negated { "-" } else { "" }, k, t.value),
            None => format!("{}{}", if t.negated { "-" } else { "" }, t.value),
        })
        .collect::<Vec<_>>()
        .join(" ")
}

pub async fn media_list(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Query(params): Query<HashMap<String, String>>,
) -> Response {
    list_media(&state, &headers, &params, false).await
}

pub async fn media_search(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Query(params): Query<HashMap<String, String>>,
) -> Response {
    list_media(&state, &headers, &params, true).await
}

pub async fn media_detail(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(id): Path<i32>,
    Query(params): Query<HashMap<String, String>>,
) -> Response {
    if let Err(r) = check_read_access(&state, &headers, &params).await {
        return r;
    }
    let pool = match pool(&state).await {
        Ok(p) => p,
        Err(r) => return r,
    };
    let cache_key = state.cache.as_ref().map(|_| {
        crate::cache::cache_key(
            "media_detail",
            &crate::cache::url_with_params(&format!("/api/media/{}", id), &params),
        )
    });
    if let (Some(c), Some(k)) = (&state.cache, &cache_key) {
        if let Some(body) = c.get_bytes(k).await {
            return crate::cache::response_from_bytes(body, "application/json");
        }
    }
    let Some(media) = fetch_media_by_id(&pool, id).await else {
        return err(StatusCode::NOT_FOUND, "Media not found");
    };
    let tags_map = fetch_media_tags(&pool, &[id]).await;
    let stars_map = fetch_stars_map(&pool, &[id]).await;
    let mut result = media_to_json(&media, tags_map.get(&id));
    result["stars"] = json!(stars_map.get(&id).copied());
    result["share_ai_metadata"] = json!(media.share_ai_metadata.unwrap_or(false));
    result["description_html"] = match &media.description {
        Some(d) if !d.is_empty() => {
            // Markdown rendering lands with P3; escaped paragraph placeholder.
            let esc = d
                .replace('&', "&amp;")
                .replace('<', "&lt;")
                .replace('>', "&gt;");
            json!(format!("<p>{}</p>", esc))
        }
        _ => Value::Null,
    };

    let hierarchy: Vec<MediaRow> = if let Some(parent_id) = media.parent_id {
        sqlx::query_as(&format!(
            "SELECT {} FROM blombooru_media m WHERE m.id = $1 OR m.parent_id = $1 \
             ORDER BY CASE WHEN m.id = $1 THEN 0 ELSE 1 END, m.parent_sort_position ASC NULLS LAST, m.id ASC",
            MEDIA_COLS
        ))
        .bind(parent_id)
        .fetch_all(&pool)
        .await
        .unwrap_or_default()
    } else {
        sqlx::query_as(&format!(
            "SELECT {} FROM blombooru_media m WHERE m.parent_id = $1 \
             ORDER BY m.parent_sort_position ASC NULLS LAST, m.id ASC",
            MEDIA_COLS
        ))
        .bind(id)
        .fetch_all(&pool)
        .await
        .unwrap_or_default()
    };
    let hier_ids: Vec<i32> = hierarchy.iter().map(|r| r.id).collect();
    let hier_tags = fetch_media_tags(&pool, &hier_ids).await;
    result["hierarchy"] = json!(hierarchy
        .iter()
        .map(|m| media_to_json(m, hier_tags.get(&m.id)))
        .collect::<Vec<_>>());
    let bytes = crate::cache::json_bytes(&result);
    if let (Some(c), Some(k)) = (&state.cache, &cache_key) {
        c.set_bytes(k, bytes.clone()).await;
    }
    crate::cache::response_from_bytes(bytes, "application/json")
}

fn resolve_rel(base: &std::path::Path, rel: &str) -> Option<std::path::PathBuf> {
    crate::media::contained_path(base, rel)
}

fn mime_for_path(path: &std::path::Path, fallback: &Option<String>) -> String {
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_lowercase();
    match ext.as_str() {
        "jpg" | "jpeg" => "image/jpeg".into(),
        "png" => "image/png".into(),
        "webp" => "image/webp".into(),
        "avif" => "image/avif".into(),
        "jxl" => "image/jxl".into(),
        "gif" => "image/gif".into(),
        "mp4" => "video/mp4".into(),
        "webm" => "video/webm".into(),
        "mov" => "video/quicktime".into(),
        _ => fallback
            .clone()
            .unwrap_or_else(|| "application/octet-stream".into()),
    }
}

async fn serve_file_kind(
    state: &Arc<AppState>,
    headers: &HeaderMap,
    params: &HashMap<String, String>,
    id: i32,
    kind: &str,
) -> Response {
    if let Err(r) = check_read_access(state, headers, params).await {
        return r;
    }
    let pool = match pool(state).await {
        Ok(p) => p,
        Err(r) => return r,
    };
    let Some(media) = fetch_media_by_id(&pool, id).await else {
        return err(StatusCode::NOT_FOUND, "Media not found");
    };
    let base = state.settings.read().await.base_dir.clone();
    let download = params
        .get("download")
        .map(|v| v == "true" || v == "1")
        .unwrap_or(false);
    let (rel, mime, not_found_detail): (String, String, &str) = match kind {
        "thumbnail" => {
            let Some(t) = &media.thumbnail_path else {
                return err(StatusCode::NOT_FOUND, "Thumbnail not found");
            };
            let p = match resolve_rel(&base, t) {
                Some(p) => p,
                None => return err(StatusCode::NOT_FOUND, "Thumbnail file not found"),
            };
            let mime = if p
                .extension()
                .and_then(|e| e.to_str())
                .map(|e| e.eq_ignore_ascii_case("jpg") || e.eq_ignore_ascii_case("jpeg"))
                .unwrap_or(false)
            {
                "image/jpeg".to_string()
            } else {
                "image/webp".to_string()
            };
            (t.clone(), mime, "Thumbnail file not found")
        }
        _ => {
            // file: transcoded unless download requested or transcoded missing (upstream logic)
            if download || media.transcoded_path.is_none() {
                (
                    media.path.clone(),
                    media
                        .mime_type
                        .clone()
                        .unwrap_or_else(|| "application/octet-stream".into()),
                    "Media file not found",
                )
            } else {
                let t = media.transcoded_path.clone().unwrap();
                // An escaping/missing transcoded path falls back to the original.
                if let Some(tp) = resolve_rel(&base, &t).filter(|p| p.exists()) {
                    let m = mime_for_path(&tp, &media.mime_type);
                    (t, m, "Media file not found")
                } else {
                    (
                        media.path.clone(),
                        media
                            .mime_type
                            .clone()
                            .unwrap_or_else(|| "application/octet-stream".into()),
                        "Media file not found",
                    )
                }
            }
        }
    };
    let path = match resolve_rel(&base, &rel) {
        Some(p) => p,
        None => return err(StatusCode::NOT_FOUND, not_found_detail),
    };
    if kind != "thumbnail" {
        if !path.is_file() {
            return err(StatusCode::NOT_FOUND, not_found_detail);
        }
        if download {
            return crate::batch_share::serve_media_download(
                &path,
                &mime,
                headers,
                &media.filename,
            )
            .await;
        }
        let chunked = params
            .get("chunked")
            .map(|v| v == "true" || v == "1")
            .unwrap_or(false);
        return crate::batch_share::serve_media_range(&path, &mime, chunked, headers).await;
    }
    let bytes = match tokio::fs::read(&path).await {
        Ok(b) => b,
        Err(_) => return err(StatusCode::NOT_FOUND, not_found_detail),
    };
    let mut response = Response::new(axum::body::Body::from(bytes));
    response.headers_mut().insert(
        header::CONTENT_TYPE,
        mime.parse()
            .unwrap_or_else(|_| "application/octet-stream".parse().unwrap()),
    );
    if let Some(cc) = cache_control_for(params.get("v").map(|s| s.as_str()), media.hash.as_deref())
    {
        response
            .headers_mut()
            .insert(header::CACHE_CONTROL, cc.parse().unwrap());
    }
    response
}

pub async fn media_file(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(id): Path<i32>,
    Query(params): Query<HashMap<String, String>>,
) -> Response {
    serve_file_kind(&state, &headers, &params, id, "file").await
}

pub async fn media_thumbnail(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(id): Path<i32>,
    Query(params): Query<HashMap<String, String>>,
) -> Response {
    serve_file_kind(&state, &headers, &params, id, "thumbnail").await
}

/// Immutable caching is only safe when the URL is fingerprinted with the
/// media's current content hash (`?v=<hash>`, as the frontend sends).
fn cache_control_for(v: Option<&str>, hash: Option<&str>) -> Option<&'static str> {
    match (v, hash) {
        (Some(v), Some(h)) if !h.is_empty() && v == h => {
            Some("public, max-age=31536000, immutable")
        }
        _ => None,
    }
}

/// Media ids whose preview generation already failed this process
/// lifetime; prevents re-running ffmpeg on every request for a
/// permanently failing source.
static PREVIEW_FAILURES: OnceLock<Mutex<HashSet<i32>>> = OnceLock::new();

fn preview_is_failed(id: i32) -> bool {
    PREVIEW_FAILURES
        .get_or_init(|| Mutex::new(HashSet::new()))
        .lock()
        .map(|s| s.contains(&id))
        .unwrap_or(false)
}

fn mark_preview_failed(id: i32) {
    if let Ok(mut s) = PREVIEW_FAILURES
        .get_or_init(|| Mutex::new(HashSet::new()))
        .lock()
    {
        s.insert(id);
    }
}

/// Bound concurrent lazy preview ffmpeg jobs so a gallery refresh cannot
/// spawn dozens of encoders at once.
fn preview_ffmpeg_semaphore() -> &'static tokio::sync::Semaphore {
    static SEM: OnceLock<tokio::sync::Semaphore> = OnceLock::new();
    SEM.get_or_init(|| tokio::sync::Semaphore::new(2))
}

/// Single-flight lock per media id: concurrent first requests for the same
/// preview wait for one ffmpeg run instead of all generating duplicates.
fn preview_lock(id: i32) -> Arc<tokio::sync::Mutex<()>> {
    static LOCKS: OnceLock<Mutex<HashMap<i32, Arc<tokio::sync::Mutex<()>>>>> = OnceLock::new();
    let mut guard = LOCKS
        .get_or_init(|| Mutex::new(HashMap::new()))
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    guard
        .entry(id)
        .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(())))
        .clone()
}

/// Lazily generate a ≤2048px WebP preview (ffmpeg libwebp) so the media
/// page does not have to download/decode the full-size original. Fail-open:
/// any generation problem falls back to serving the original.
async fn generate_preview(src: &std::path::Path, dst: &std::path::Path) -> bool {
    let Some(parent) = dst.parent() else {
        return false;
    };
    if tokio::fs::create_dir_all(parent).await.is_err() {
        return false;
    }
    let unique = format!(
        "{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    );
    let tmp = parent.join(format!(".preview-{unique}.tmp.webp"));
    let mut command = tokio::process::Command::new("ffmpeg");
    command
        .args(["-y", "-v", "error", "-i"])
        .arg(src)
        .args([
            "-frames:v",
            "1",
            "-vf",
            "scale=w='min(2048,iw)':h='min(2048,ih)':force_original_aspect_ratio=decrease",
            "-c:v",
            "libwebp",
            "-quality",
            "82",
        ])
        .arg(&tmp)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    command.kill_on_drop(true);
    let status = tokio::time::timeout(std::time::Duration::from_secs(30), command.status()).await;
    match status {
        Ok(Ok(s)) if s.success() && tmp.is_file() => {
            // Preserve the source ICC profile (Adobe RGB / Display P3
            // JPEGs): ffmpeg/libwebp drops it, and browsers would then
            // render the pixels as sRGB (oversaturated). Fail-open.
            let embed_src = src.to_path_buf();
            let embed_tmp = tmp.clone();
            let _ = tokio::task::spawn_blocking(move || {
                crate::media::embed_icc_into_webp_file(&embed_src, &embed_tmp)
            })
            .await;
            tokio::fs::rename(&tmp, dst).await.is_ok()
        }
        _ => {
            let _ = tokio::fs::remove_file(&tmp).await;
            false
        }
    }
}

/// GET /api/media/{id}/preview — mid-size WebP derivative for still images
/// whose originals are slow to download/decode in the browser. Generated
/// lazily into media/previews-v2/ on first request (with the source ICC
/// profile embedded when present); all other media (and any generation
/// failure) fall back to the original file.
pub async fn media_preview(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(id): Path<i32>,
    Query(params): Query<HashMap<String, String>>,
) -> Response {
    if let Err(r) = check_read_access(&state, &headers, &params).await {
        return r;
    }
    let pool = match pool(&state).await {
        Ok(p) => p,
        Err(r) => return r,
    };
    let Some(media) = fetch_media_by_id(&pool, id).await else {
        return err(StatusCode::NOT_FOUND, "Media not found");
    };
    let base = state.settings.read().await.base_dir.clone();
    let orig_path = match resolve_rel(&base, &media.path) {
        Some(p) => p,
        None => return err(StatusCode::NOT_FOUND, "Media file not found"),
    };
    let ext = std::path::Path::new(&media.path)
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    let eligible = matches!(
        ext.as_str(),
        "png" | "jpg" | "jpeg" | "avif" | "jxl" | "heic" | "heif"
    );
    let fallback = |orig_path: std::path::PathBuf, mime: String| {
        let headers = headers.clone();
        async move {
            if !orig_path.is_file() {
                return err(StatusCode::NOT_FOUND, "Media file not found");
            }
            crate::batch_share::serve_media_range(&orig_path, &mime, false, &headers).await
        }
    };
    if !eligible {
        let mime = media
            .mime_type
            .clone()
            .unwrap_or_else(|| mime_for_path(&orig_path, &None));
        return fallback(orig_path, mime).await;
    }
    let stem = std::path::Path::new(&media.filename)
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_default();
    // previews-v2: v1 previews were generated without the source ICC
    // profile (wrong colors for Adobe RGB / P3 sources); the new dir
    // forces regeneration with the profile embedded.
    let preview_path = base.join("media/previews-v2").join(format!("{stem}.webp"));
    if !preview_path.is_file() && !preview_is_failed(id) {
        let lock = preview_lock(id);
        let _guard = lock.lock().await;
        if !preview_path.is_file() && !preview_is_failed(id) {
            let _permit = preview_ffmpeg_semaphore().acquire().await.ok();
            if !generate_preview(&orig_path, &preview_path).await {
                mark_preview_failed(id);
            }
        }
    }
    match tokio::fs::read(&preview_path).await {
        Ok(bytes) => {
            let mut response = Response::new(axum::body::Body::from(bytes));
            response.headers_mut().insert(
                header::CONTENT_TYPE,
                "image/webp"
                    .parse()
                    .unwrap_or_else(|_| "application/octet-stream".parse().unwrap()),
            );
            if let Some(cc) =
                cache_control_for(params.get("v").map(|s| s.as_str()), media.hash.as_deref())
            {
                response
                    .headers_mut()
                    .insert(header::CACHE_CONTROL, cc.parse().unwrap());
            }
            response
        }
        Err(_) => {
            let mime = media
                .mime_type
                .clone()
                .unwrap_or_else(|| mime_for_path(&orig_path, &None));
            fallback(orig_path, mime).await
        }
    }
}

// ---------------- tags ----------------

fn rating_filter_fragment(param: Option<&str>, _binds: &mut Vec<Bind>) -> Option<String> {
    let raw = param?;
    let mut values: Vec<String> = Vec::new();
    let mut include_none = false;
    for part in raw.split(',') {
        let p = part.trim().to_lowercase();
        if p == "none" {
            include_none = true;
        } else if let Some(r) = search::normalize_rating(&p) {
            if !values.iter().any(|v| v == r) {
                values.push(r.to_string());
            }
        }
    }
    if values.is_empty() && !include_none {
        return None;
    }
    let mut parts: Vec<String> = Vec::new();
    if let Some(clause) = search::rating_enum_clause("rating", &values, false) {
        parts.push(clause);
    }
    if include_none {
        parts.push("rating IS NULL".to_string());
    }
    Some(format!("({})", parts.join(" OR ")))
}

fn escape_like(s: &str) -> String {
    s.replace('\\', "\\\\")
        .replace('%', "\\%")
        .replace('_', "\\_")
}

pub async fn tags_list_simple(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Query(params): Query<HashMap<String, String>>,
) -> Response {
    if let Err(r) = check_read_access(&state, &headers, &params).await {
        return r;
    }
    let pool = match pool(&state).await {
        Ok(p) => p,
        Err(r) => return r,
    };
    let cache_key = state.cache.as_ref().map(|_| {
        crate::cache::cache_key(
            "tags",
            &crate::cache::url_with_params("/api/tags/", &params),
        )
    });
    if let (Some(c), Some(k)) = (&state.cache, &cache_key) {
        if let Some(v) = c.get(k).await {
            return Json(v).into_response();
        }
    }
    let limit: i64 = params
        .get("limit")
        .and_then(|v| v.parse().ok())
        .filter(|n| *n > 0)
        .unwrap_or(100);
    let mut binds: Vec<Bind> = Vec::new();
    let mut clauses: Vec<String> = Vec::new();

    if let Some(frag) = rating_filter_fragment(params.get("rating").map(|s| s.as_str()), &mut binds)
    {
        clauses.push(frag);
    }

    // Exact names mode: preserve requested order (upstream).
    if let Some(names_raw) = params.get("names").filter(|s| !s.trim().is_empty()) {
        let names: Vec<String> = names_raw
            .split(',')
            .map(|n| n.trim().to_lowercase())
            .filter(|n| !n.is_empty())
            .collect();
        binds.push(Bind::TextArray(names.clone()));
        let p = binds.len();
        clauses.push(format!("lower(name) = ANY(${})", p));
        let sql = format!(
            "SELECT {} FROM blombooru_tags WHERE {} ",
            TAG_COLS,
            clauses.join(" AND ")
        );
        let rows: Vec<TagRow> = match bind_all!(sqlx::query_as(&sql), &binds)
            .fetch_all(&pool)
            .await
        {
            Ok(r) => r,
            Err(e) => {
                tracing::error!("tags names query failed: {}", e);
                return err(StatusCode::INTERNAL_SERVER_ERROR, "Failed to retrieve tags");
            }
        };
        let by_name: HashMap<String, TagRow> =
            rows.into_iter().map(|t| (t.name.clone(), t)).collect();
        let items: Vec<Value> = names
            .iter()
            .filter_map(|n| by_name.get(n))
            .map(tag_to_json)
            .collect();
        return Json(items).into_response();
    }

    let search = params
        .get("search")
        .map(|s| s.trim().to_lowercase())
        .filter(|s| !s.is_empty());
    if let Some(cat) = params.get("category").filter(|s| !s.is_empty()) {
        binds.push(Bind::Text(cat.trim().to_lowercase()));
        clauses.push(format!("category::text = ${}", binds.len()));
    }

    let order_sql = if let Some(q) = &search {
        binds.push(Bind::Text(q.clone()));
        let exact_ph = binds.len();
        binds.push(Bind::Text(format!("{}%", escape_like(q))));
        let prefix_ph = binds.len();
        binds.push(Bind::Text(format!("%{}%", escape_like(q))));
        let contains_ph = binds.len();
        clauses.push(format!("name ILIKE ${} ESCAPE '\\'", contains_ph));
        format!(
            "CASE WHEN lower(name) = ${} THEN 1 WHEN name ILIKE ${} ESCAPE '\\' THEN 2 ELSE 3 END, post_count DESC NULLS LAST, length(name), name",
            exact_ph, prefix_ph
        )
    } else {
        "post_count DESC NULLS LAST, length(name), name".to_string()
    };

    binds.push(Bind::Int(limit));
    let limit_ph = binds.len();
    let where_part = if clauses.is_empty() {
        String::new()
    } else {
        format!("WHERE {} ", clauses.join(" AND "))
    };
    let sql = format!(
        "SELECT {} FROM blombooru_tags {}ORDER BY {} LIMIT ${}",
        TAG_COLS, where_part, order_sql, limit_ph
    );
    match bind_all!(sqlx::query_as(&sql), &binds)
        .fetch_all(&pool)
        .await
    {
        Ok(rows) => {
            let v = json!(rows.iter().map(tag_to_json).collect::<Vec<_>>());
            if let (Some(c), Some(k)) = (&state.cache, &cache_key) {
                c.set(k, &v).await;
            }
            Json(v).into_response()
        }
        Err(e) => {
            tracing::error!("tags query failed: {}", e);
            err(StatusCode::INTERNAL_SERVER_ERROR, "Failed to retrieve tags")
        }
    }
}

pub async fn tags_list_paginated(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Query(params): Query<HashMap<String, String>>,
) -> Response {
    if let Err(r) = check_read_access(&state, &headers, &params).await {
        return r;
    }
    let pool = match pool(&state).await {
        Ok(p) => p,
        Err(r) => return r,
    };
    let cache_key = state.cache.as_ref().map(|_| {
        crate::cache::cache_key(
            "tags_list",
            &crate::cache::url_with_params("/api/tags/list", &params),
        )
    });
    if let (Some(c), Some(k)) = (&state.cache, &cache_key) {
        if let Some(v) = c.get_bytes(k).await {
            return crate::cache::response_from_bytes(v, "application/json");
        }
    }
    let items_per_page = state.settings.read().await.items_per_page();
    let page = parse_page(&params);
    let include_aliases = params
        .get("include_aliases")
        .map(|v| v != "false" && v != "0")
        .unwrap_or(true);
    let mut limit: i64 = params
        .get("limit")
        .and_then(|v| v.parse().ok())
        .filter(|n| *n > 0)
        .unwrap_or(items_per_page);
    if include_aliases {
        limit = limit.min(200);
    }

    let mut binds: Vec<Bind> = Vec::new();
    let mut clauses: Vec<String> = Vec::new();
    let q = params
        .get("q")
        .map(|s| s.trim().to_lowercase())
        .filter(|s| !s.is_empty());
    // Tag names and aliases are stored lowercase (upstream invariant), so a
    // plain LIKE on the lowercased query can use the trigram/pattern indexes.
    // For 2+ character searches, drive the lookup from those indexes; 1-char
    // searches match most of the table and are better served by the existing
    // OR shape (still using LIKE + the alias trigram index).
    let use_indexed_q = q.as_ref().map(|t| t.chars().count() >= 2).unwrap_or(false);
    if let Some(term) = &q {
        binds.push(Bind::Text(format!("%{}%", escape_like(term))));
        let p = binds.len();
        if !use_indexed_q {
            clauses.push(format!(
                "(name LIKE ${0} ESCAPE '\\' OR id IN (SELECT target_tag_id FROM blombooru_tag_aliases WHERE alias_name LIKE ${0} ESCAPE '\\'))",
                p
            ));
        }
    }
    if let Some(cats) = params.get("categories").filter(|s| !s.trim().is_empty()) {
        let valid: Vec<String> = cats
            .split(',')
            .map(|c| c.trim().to_lowercase())
            .filter(|c| {
                ["general", "artist", "character", "copyright", "meta"].contains(&c.as_str())
            })
            .collect();
        if valid.is_empty() {
            clauses.push("FALSE".to_string());
        } else {
            // `valid` only holds known enum values, so inlining keeps the
            // enum column (and its index) instead of casting it to text.
            let list = valid
                .iter()
                .map(|c| format!("'{}'", c))
                .collect::<Vec<_>>()
                .join(", ");
            clauses.push(format!("category IN ({})", list));
        }
    }
    if let Some(frag) = rating_filter_fragment(params.get("rating").map(|s| s.as_str()), &mut binds)
    {
        clauses.push(frag);
    }

    let where_part = if clauses.is_empty() {
        String::new()
    } else {
        format!("WHERE {} ", clauses.join(" AND "))
    };
    // The unfiltered total only changes when tags change (every write path
    // invalidates the cache by prefix), so cache it instead of counting
    // 100k+ rows on each miss.
    let total_cache_key = if where_part.is_empty() {
        state
            .cache
            .as_ref()
            .map(|_| crate::cache::cache_key("tags_list", "unfiltered_total"))
    } else {
        None
    };
    // Indexed q path: compute the matching id set once via the name/alias
    // trigram indexes and materialize it, so ordering/pagination never falls
    // back to a full scan of the post_count index.
    let matched_cte: Option<String> = if use_indexed_q {
        let extra = if clauses.is_empty() {
            String::new()
        } else {
            format!(" AND {}", clauses.join(" AND "))
        };
        Some(format!(
            "SELECT id, name, category, rating, post_count, created_at FROM blombooru_tags \
             WHERE id IN (\
                 SELECT id FROM blombooru_tags WHERE name LIKE $1 ESCAPE '\\' \
                 UNION \
                 SELECT target_tag_id FROM blombooru_tag_aliases WHERE alias_name LIKE $1 ESCAPE '\\'\
             ){}",
            extra
        ))
    } else {
        None
    };
    let sort = params
        .get("sort")
        .cloned()
        .unwrap_or_else(|| "post_count".into());
    let sort_col = match sort.as_str() {
        "tag_name" => "name",
        "category" => "category::text",
        "created_at" => "created_at",
        "id" => "id",
        _ => "post_count",
    };
    let dir = if params
        .get("order")
        .map(|o| o.eq_ignore_ascii_case("asc"))
        .unwrap_or(false)
    {
        "ASC"
    } else {
        "DESC"
    };
    let offset = (page - 1) * limit;
    let mut page_binds = binds.clone();
    page_binds.push(Bind::Int(limit));
    let limit_ph = page_binds.len();
    page_binds.push(Bind::Int(offset));
    let offset_ph = page_binds.len();

    #[derive(sqlx::FromRow)]
    struct FastTagPageRow {
        id: i32,
        name: String,
        category: String,
        rating: Option<String>,
        post_count: Option<i32>,
        created_at: Option<DateTime<Utc>>,
        total_count: i64,
        aliases: Option<Value>,
    }

    let mut rows: Vec<TagRow> = Vec::new();
    let mut pre_aliases: HashMap<i32, Vec<String>> = HashMap::new();
    let total: i64;
    if let Some(inner) = &matched_cte {
        // Fast indexed path: one round-trip returns the page, window count
        // and (optionally) aliases, reusing the materialized match set.
        let aliases_expr = if include_aliases {
            "COALESCE((SELECT json_agg(a.alias_name ORDER BY a.alias_name) FROM blombooru_tag_aliases a WHERE a.target_tag_id = m.id), '[]'::json) AS aliases"
        } else {
            "NULL::json AS aliases"
        };
        let sql = format!(
            "WITH matched AS MATERIALIZED ({}) , page AS (\
             SELECT m.id, m.name, m.category::text AS category, m.rating::text AS rating, \
                    m.post_count, m.created_at, COUNT(*) OVER() AS total_count, {} \
             FROM matched m ORDER BY {} {}, m.id {} LIMIT ${} OFFSET ${}\
             ) SELECT id, name, category, rating, post_count, created_at, total_count, aliases FROM page",
            inner, aliases_expr, sort_col, dir, dir, limit_ph, offset_ph
        );
        let fast_rows: Vec<FastTagPageRow> = match bind_all!(sqlx::query_as(&sql), &page_binds)
            .fetch_all(&pool)
            .await
        {
            Ok(r) => r,
            Err(e) => {
                tracing::error!("tags list failed: {}", e);
                return err(StatusCode::INTERNAL_SERVER_ERROR, "Failed to retrieve tags");
            }
        };
        if let Some(first) = fast_rows.first() {
            total = first.total_count;
        } else {
            let count_sql = format!(
                "WITH matched AS MATERIALIZED ({}) SELECT COUNT(*) FROM matched",
                inner
            );
            total = match bind_all!(sqlx::query_scalar(&count_sql), &binds)
                .fetch_one(&pool)
                .await
            {
                Ok(t) => t,
                Err(e) => {
                    tracing::error!("tags count failed: {}", e);
                    return err(StatusCode::INTERNAL_SERVER_ERROR, "Failed to retrieve tags");
                }
            };
        }
        for r in fast_rows {
            if include_aliases {
                let list: Vec<String> = match &r.aliases {
                    Some(Value::Array(items)) => items
                        .iter()
                        .filter_map(|v| v.as_str().map(|s| s.to_string()))
                        .collect(),
                    _ => Vec::new(),
                };
                if !list.is_empty() {
                    pre_aliases.insert(r.id, list);
                }
            }
            rows.push(TagRow {
                id: r.id,
                name: r.name,
                category: r.category,
                rating: r.rating,
                post_count: r.post_count,
                created_at: r.created_at,
            });
        }
    } else {
        let count_sql = format!("SELECT COUNT(*) FROM blombooru_tags {}", where_part);
        // Total as a window count on the page query; the separate count is
        // only needed when the page is empty (offset past the end).
        // Total as a window count on the page query when a filter is
        // present; without one the page can stop after LIMIT rows and the
        // separate aggregate count is much cheaper than a full window.
        let window_col = if where_part.is_empty() {
            ""
        } else {
            ", COUNT(*) OVER() AS total_count"
        };
        let sql = format!(
            "SELECT {}{} FROM blombooru_tags {}ORDER BY {} {}, id {} LIMIT ${} OFFSET ${}",
            TAG_COLS, window_col, where_part, sort_col, dir, dir, limit_ph, offset_ph
        );
        let raw_rows: Vec<sqlx::postgres::PgRow> = match bind_all!(sqlx::query(&sql), &page_binds)
            .fetch_all(&pool)
            .await
        {
            Ok(r) => r,
            Err(e) => {
                tracing::error!("tags list failed: {}", e);
                return err(StatusCode::INTERNAL_SERVER_ERROR, "Failed to retrieve tags");
            }
        };
        let mut window_total: Option<i64> = None;
        for row in &raw_rows {
            if window_total.is_none() {
                window_total = row.try_get::<i64, _>("total_count").ok();
            }
            match TagRow::from_row(row) {
                Ok(t) => rows.push(t),
                Err(e) => {
                    tracing::error!("tags list row decode failed: {}", e);
                    return err(StatusCode::INTERNAL_SERVER_ERROR, "Failed to retrieve tags");
                }
            }
        }
        total = match window_total {
            Some(t) => t,
            None => {
                let cached = match (&state.cache, &total_cache_key) {
                    (Some(c), Some(k)) => c.get(k).await.and_then(|v| v.as_i64()),
                    _ => None,
                };
                match cached {
                    Some(t) => t,
                    None => {
                        let counted = match bind_all!(sqlx::query_scalar(&count_sql), &binds)
                            .fetch_one(&pool)
                            .await
                        {
                            Ok(t) => t,
                            Err(e) => {
                                tracing::error!("tags count failed: {}", e);
                                return err(
                                    StatusCode::INTERNAL_SERVER_ERROR,
                                    "Failed to retrieve tags",
                                );
                            }
                        };
                        if let (Some(c), Some(k)) = (&state.cache, &total_cache_key) {
                            c.set(k, &json!(counted)).await;
                        }
                        counted
                    }
                }
            }
        };
    }

    let items: Vec<Value> = if include_aliases {
        let ids: Vec<i32> = rows.iter().map(|t| t.id).collect();
        let mut alias_map: HashMap<i32, Vec<String>> = pre_aliases;
        if matched_cte.is_none() && !ids.is_empty() {
            if let Ok(pairs) = sqlx::query_as::<_, (i32, String)>(
                "SELECT target_tag_id, alias_name FROM blombooru_tag_aliases WHERE target_tag_id = ANY($1) ORDER BY alias_name",
            )
            .bind(&ids)
            .fetch_all(&pool)
            .await
            {
                for (tid, alias) in pairs {
                    alias_map.entry(tid).or_default().push(alias);
                }
            }
        }
        rows.iter()
            .map(|t| {
                let mut v = tag_to_json(t);
                v["aliases"] = json!(alias_map.get(&t.id).cloned().unwrap_or_default());
                v
            })
            .collect()
    } else {
        rows.iter()
            .map(|t| {
                json!({
                    "id": t.id,
                    "name": t.name,
                    "category": t.category,
                    "rating": t.rating.clone().unwrap_or_else(|| "none".into()),
                })
            })
            .collect()
    };

    let pages = if limit > 0 {
        ((total + limit - 1) / limit).max(1)
    } else {
        1
    };
    let body = json!({
        "items": items,
        "total": total,
        "unfiltered_total": total,
        "page": page,
        "limit": limit,
        "pages": pages,
    });
    let bytes = crate::cache::json_bytes(&body);
    if let (Some(c), Some(k)) = (&state.cache, &cache_key) {
        c.set_bytes(k, bytes.clone()).await;
    }
    crate::cache::response_from_bytes(bytes, "application/json")
}

pub async fn tags_autocomplete(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Query(params): Query<HashMap<String, String>>,
) -> Response {
    if let Err(r) = check_read_access(&state, &headers, &params).await {
        return r;
    }
    let pool = match pool(&state).await {
        Ok(p) => p,
        Err(r) => return r,
    };
    let q = params
        .get("q")
        .map(|s| s.trim().to_lowercase())
        .filter(|s| !s.is_empty());
    let Some(q) = q else {
        return Json(Vec::<Value>::new()).into_response();
    };
    let cache_key = state.cache.as_ref().map(|_| {
        crate::cache::cache_key(
            "autocomplete",
            &crate::cache::url_with_params("/api/tags/autocomplete", &params),
        )
    });
    if let (Some(c), Some(k)) = (&state.cache, &cache_key) {
        if let Some(v) = c.get_bytes(k).await {
            return crate::cache::response_from_bytes(v, "application/json");
        }
    }
    // Star rating / none filter applies to every phase; parameter 1 (if
    // present) is the rating bind. Each phase appends its own text binds.
    let mut base_binds: Vec<Bind> = Vec::new();
    let rating_clause =
        rating_filter_fragment(params.get("rating").map(|s| s.as_str()), &mut base_binds)
            .map(|frag| format!(" AND {}", frag))
            .unwrap_or_default();

    // Preserve upstream ordering exactly (exact -> prefix -> contains, then
    // post_count/length/name) while letting each phase use the right index
    // instead of forcing a full scan + sort on common short prefixes.
    let mut results: Vec<Value> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    let push_rows = |rows: Vec<TagRow>, results: &mut Vec<Value>, seen: &mut HashSet<String>| {
        for t in rows {
            if results.len() >= 50 || seen.contains(&t.name) {
                continue;
            }
            seen.insert(t.name.clone());
            results.push(json!({
                "id": t.id,
                "name": t.name,
                "category": t.category,
                "count": t.post_count.unwrap_or(0),
                "rating": t.rating.clone().unwrap_or_else(|| "none".into()),
            }));
        }
    };

    // Phase 1: exact match (unique lower(name) index; tags are lowercase).
    {
        let mut b = base_binds.clone();
        b.push(Bind::Text(q.clone()));
        let ph = b.len();
        let sql = format!(
            "SELECT {} FROM blombooru_tags WHERE lower(name) = lower(${}){} LIMIT 50",
            TAG_COLS, ph, rating_clause
        );
        match bind_all!(sqlx::query_as(&sql), &b).fetch_all(&pool).await {
            Ok(rows) => push_rows(rows, &mut results, &mut seen),
            Err(e) => {
                tracing::error!("autocomplete exact failed: {}", e);
                return err(StatusCode::INTERNAL_SERVER_ERROR, "Autocomplete failed");
            }
        }
    }

    // Phase 2: prefix matches (name pattern index; excludes the exact match).
    if results.len() < 50 {
        let exact = q.clone();
        let prefix = format!("{}%", escape_like(&q));
        let mut b = base_binds.clone();
        b.push(Bind::Text(exact));
        let exact_ph = b.len();
        b.push(Bind::Text(prefix));
        let prefix_ph = b.len();
        let remaining = (50 - results.len()) as i64;
        let sql = format!(
            "SELECT {} FROM blombooru_tags WHERE name LIKE ${} ESCAPE '\\' AND name <> ${}{} \
             ORDER BY post_count DESC NULLS LAST, length(name), name LIMIT {}",
            TAG_COLS, prefix_ph, exact_ph, rating_clause, remaining
        );
        match bind_all!(sqlx::query_as(&sql), &b).fetch_all(&pool).await {
            Ok(rows) => push_rows(rows, &mut results, &mut seen),
            Err(e) => {
                tracing::error!("autocomplete prefix failed: {}", e);
                return err(StatusCode::INTERNAL_SERVER_ERROR, "Autocomplete failed");
            }
        }
    }

    // Phase 3: substring matches (trigram index) only when phases 1+2 did not
    // fill the 50-item limit; excludes prefix rows already returned.
    if results.len() < 50 {
        let prefix = format!("{}%", escape_like(&q));
        let contains = format!("%{}%", escape_like(&q));
        let mut b = base_binds.clone();
        b.push(Bind::Text(prefix));
        let prefix_ph = b.len();
        b.push(Bind::Text(contains));
        let contains_ph = b.len();
        let remaining = (50 - results.len()) as i64;
        let sql = format!(
            "SELECT {} FROM blombooru_tags WHERE name LIKE ${} ESCAPE '\\' AND name NOT LIKE ${} ESCAPE '\\'{} \
             ORDER BY post_count DESC NULLS LAST, length(name), name LIMIT {}",
            TAG_COLS, contains_ph, prefix_ph, rating_clause, remaining
        );
        match bind_all!(sqlx::query_as(&sql), &b).fetch_all(&pool).await {
            Ok(rows) => push_rows(rows, &mut results, &mut seen),
            Err(e) => {
                tracing::error!("autocomplete contains failed: {}", e);
                return err(StatusCode::INTERNAL_SERVER_ERROR, "Autocomplete failed");
            }
        }
    }
    if results.len() < 50 {
        let mut alias_binds: Vec<Bind> = Vec::new();
        let mut alias_clauses: Vec<String> = Vec::new();
        if let Some(frag) =
            rating_filter_fragment(params.get("rating").map(|s| s.as_str()), &mut alias_binds)
        {
            alias_clauses.push(frag.replace("rating", "t.rating"));
        }
        alias_binds.push(Bind::Text(format!("{}%", escape_like(&q))));
        let p = alias_binds.len();
        alias_clauses.push(format!("a.alias_name LIKE ${} ESCAPE '\\'", p));
        let remaining = (50 - results.len()) as i64;
        alias_binds.push(Bind::Int(remaining));
        let lp = alias_binds.len();
        let sql = format!(
            "SELECT t.id, t.name, t.category::text AS category, t.rating::text AS rating, t.post_count, a.alias_name AS alias_name \
             FROM blombooru_tag_aliases a JOIN blombooru_tags t ON t.id = a.target_tag_id \
             WHERE {} LIMIT ${}",
            alias_clauses.join(" AND "),
            lp
        );
        #[derive(sqlx::FromRow)]
        struct AliasRow {
            id: i32,
            name: String,
            category: String,
            rating: Option<String>,
            post_count: Option<i32>,
            alias_name: String,
        }
        let aliases_result: Result<Vec<AliasRow>, _> =
            bind_all!(sqlx::query_as(&sql), &alias_binds)
                .fetch_all(&pool)
                .await;
        if let Ok(aliases) = aliases_result {
            for a in aliases {
                if seen.contains(&a.name) {
                    continue;
                }
                results.push(json!({
                    "id": a.id,
                    "name": a.name,
                    "category": a.category,
                    "count": a.post_count.unwrap_or(0),
                    "rating": a.rating.clone().unwrap_or_else(|| "none".into()),
                    "is_alias": true,
                    "alias_name": a.alias_name.to_lowercase(),
                }));
            }
        }
    }
    let bytes = crate::cache::json_bytes(&json!(results));
    if let (Some(c), Some(k)) = (&state.cache, &cache_key) {
        c.set_bytes(k, bytes.clone()).await;
    }
    crate::cache::response_from_bytes(bytes, "application/json")
}

pub async fn tag_detail(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(name): Path<String>,
    Query(params): Query<HashMap<String, String>>,
) -> Response {
    if let Err(r) = check_read_access(&state, &headers, &params).await {
        return r;
    }
    let pool = match pool(&state).await {
        Ok(p) => p,
        Err(r) => return r,
    };
    let row: Option<TagRow> = sqlx::query_as(&format!(
        "SELECT {} FROM blombooru_tags WHERE lower(name) = lower($1)",
        TAG_COLS
    ))
    .bind(&name)
    .fetch_optional(&pool)
    .await
    .ok()
    .flatten();
    match row {
        Some(t) => Json(tag_to_json(&t)).into_response(),
        None => err(StatusCode::NOT_FOUND, "Tag not found"),
    }
}

// ---------------- albums ----------------

pub(crate) async fn album_thumbnails(pool: &PgPool, album_id: i32) -> (Vec<String>, Vec<String>) {
    let rows: Vec<(String, String)> = sqlx::query_as(
        "SELECT m.thumbnail_path, m.rating::text FROM blombooru_media m \
         JOIN blombooru_album_media am ON am.media_id = m.id \
         WHERE am.album_id = $1 AND m.thumbnail_path IS NOT NULL \
         ORDER BY m.uploaded_at DESC LIMIT 4",
    )
    .bind(album_id)
    .fetch_all(pool)
    .await
    .unwrap_or_default();
    (
        rows.iter().map(|r| r.0.clone()).collect(),
        rows.iter().map(|r| r.1.clone()).collect(),
    )
}

pub async fn albums_list(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Query(params): Query<HashMap<String, String>>,
) -> Response {
    if let Err(r) = check_read_access(&state, &headers, &params).await {
        return r;
    }
    let pool = match pool(&state).await {
        Ok(p) => p,
        Err(r) => return r,
    };
    let cache_key = state.cache.as_ref().map(|_| {
        crate::cache::cache_key(
            "albums_list",
            &crate::cache::url_with_params("/api/albums/", &params),
        )
    });
    let _flight = match (&state.cache, &cache_key) {
        (Some(c), Some(k)) => {
            let (cached, flight) = c.get_bytes_coalesced(k).await;
            if let Some(body) = cached {
                return crate::cache::response_from_bytes(body, "application/json");
            }
            flight
        }
        _ => None,
    };
    let items_per_page = state.settings.read().await.items_per_page();
    let page = parse_page(&params);
    let limit: i64 = params
        .get("limit")
        .and_then(|v| v.parse().ok())
        .filter(|n| *n > 0)
        .unwrap_or(items_per_page);
    let mut binds: Vec<Bind> = Vec::new();
    let mut clauses: Vec<String> = Vec::new();
    if params
        .get("root_only")
        .map(|v| v == "true")
        .unwrap_or(false)
    {
        clauses.push("NOT EXISTS (SELECT 1 FROM blombooru_album_hierarchy h WHERE h.child_album_id = blombooru_albums.id)".to_string());
    }
    if let Some(q) = qparam(&params, "q") {
        binds.push(Bind::Text(format!("%{}%", escape_like(&q.to_lowercase()))));
        clauses.push(format!("lower(name) ILIKE ${} ESCAPE '\\'", binds.len()));
    }
    if let Some(rating_raw) = params.get("rating") {
        let list = search::parse_rating_filter(rating_raw);
        if !list.is_empty() && list.len() < 3 {
            if let Some(clause) = search::rating_enum_clause("cached_rating", &list, false) {
                clauses.push(clause);
            }
        }
    }
    let where_part = if clauses.is_empty() {
        String::new()
    } else {
        format!("WHERE {} ", clauses.join(" AND "))
    };
    let count_sql = format!("SELECT COUNT(*) FROM blombooru_albums {}", where_part);
    let count_binds = binds.clone();
    let sort = params
        .get("sort")
        .cloned()
        .unwrap_or_else(|| "created_at".into());
    let (sort_col, seed) = match sort.as_str() {
        "name" | "filename" => ("name", None),
        "last_modified" => ("last_modified", None),
        "media_count" => ("cached_media_count", None),
        "random" => ("random", params.get("seed").cloned()),
        _ => ("created_at", None),
    };
    let ascending = params
        .get("order")
        .map(|o| o.eq_ignore_ascii_case("asc"))
        .unwrap_or(false);
    let dir = if ascending { "ASC" } else { "DESC" };
    let order_clause = if sort_col == "random" {
        let seed_val = seed
            .as_deref()
            .filter(|s| !s.is_empty() && s.chars().all(|c| c.is_ascii_digit()))
            .unwrap_or("0");
        format!("md5(id::text || '{}')", seed_val)
    } else {
        format!("{} {}, id {}", sort_col, dir, dir)
    };
    let offset = (page - 1) * limit;
    binds.push(Bind::Int(limit));
    let limit_ph = binds.len();
    binds.push(Bind::Int(offset));
    let offset_ph = binds.len();
    // Window count on the page query; the separate count only runs for an
    // empty page (offset past the end).
    let sql = format!(
        "SELECT {}, COUNT(*) OVER() AS total_count FROM blombooru_albums {}ORDER BY {} LIMIT ${} OFFSET ${}",
        ALBUM_COLS, where_part, order_clause, limit_ph, offset_ph
    );
    let raw_rows: Vec<sqlx::postgres::PgRow> = match bind_all!(sqlx::query(&sql), &binds)
        .fetch_all(&pool)
        .await
    {
        Ok(r) => r,
        Err(e) => {
            tracing::error!("albums list failed: {}", e);
            return err(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Failed to retrieve albums",
            );
        }
    };
    let mut window_total: Option<i64> = None;
    let mut rows: Vec<AlbumRow> = Vec::with_capacity(raw_rows.len());
    for row in &raw_rows {
        if window_total.is_none() {
            window_total = row.try_get::<i64, _>("total_count").ok();
        }
        match AlbumRow::from_row(row) {
            Ok(a) => rows.push(a),
            Err(e) => {
                tracing::error!("albums list row decode failed: {}", e);
                return err(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "Failed to retrieve albums",
                );
            }
        }
    }
    let total: i64 = match window_total {
        Some(t) => t,
        None => match bind_all!(sqlx::query_scalar(&count_sql), &count_binds)
            .fetch_one(&pool)
            .await
        {
            Ok(t) => t,
            Err(e) => {
                tracing::error!("albums count failed: {}", e);
                return err(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "Failed to retrieve albums",
                );
            }
        },
    };
    // Fetch up to 4 thumbnails per album for the whole page in one query
    // instead of one thumbnail query per album row.
    let album_ids: Vec<i32> = rows.iter().map(|a| a.id).collect();
    let mut thumbs_by_album: HashMap<i32, (Vec<String>, Vec<String>)> = HashMap::new();
    if !album_ids.is_empty() {
        let thumb_rows: Vec<(i32, String, String)> = sqlx::query_as(
            "SELECT a.id, t.thumbnail_path, t.rating::text \
             FROM blombooru_albums a \
             CROSS JOIN LATERAL ( \
                 SELECT m.thumbnail_path, m.rating \
                 FROM blombooru_album_media am \
                 JOIN blombooru_media m ON m.id = am.media_id \
                 WHERE am.album_id = a.id AND m.thumbnail_path IS NOT NULL \
                 ORDER BY m.uploaded_at DESC LIMIT 4 \
             ) t \
             WHERE a.id = ANY($1)",
        )
        .bind(&album_ids)
        .fetch_all(&pool)
        .await
        .unwrap_or_default();
        for (aid, path, rating) in thumb_rows {
            let entry = thumbs_by_album.entry(aid).or_default();
            entry.0.push(path);
            entry.1.push(rating);
        }
    }
    let mut items: Vec<Value> = Vec::new();
    for a in &rows {
        let (paths, ratings) = thumbs_by_album.remove(&a.id).unwrap_or_default();
        items.push(json!({
            "id": a.id,
            "name": a.name,
            "last_modified": opt_ts(&a.last_modified),
            "thumbnail_paths": paths,
            "thumbnail_ratings": ratings,
            "rating": a.cached_rating,
            "media_count": a.cached_media_count.unwrap_or(0),
            "parent_path": Value::Null,
        }));
    }
    let pages = if limit > 0 {
        ((total + limit - 1) / limit).max(1)
    } else {
        1
    };
    let body = json!({
        "items": items,
        "total": total,
        "unfiltered_total": total,
        "page": page,
        "limit": limit,
        "pages": pages,
    });
    let bytes = crate::cache::json_bytes(&body);
    if let (Some(c), Some(k)) = (&state.cache, &cache_key) {
        c.set_bytes(k, bytes.clone()).await;
    }
    crate::cache::response_from_bytes(bytes, "application/json")
}

pub async fn album_detail(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(id): Path<i32>,
    Query(params): Query<HashMap<String, String>>,
) -> Response {
    if let Err(r) = check_read_access(&state, &headers, &params).await {
        return r;
    }
    let pool = match pool(&state).await {
        Ok(p) => p,
        Err(r) => return r,
    };
    let cache_key = state.cache.as_ref().map(|_| {
        crate::cache::cache_key(
            "album_detail",
            &crate::cache::url_with_params(&format!("/api/albums/{}", id), &params),
        )
    });
    if let (Some(c), Some(k)) = (&state.cache, &cache_key) {
        if let Some(body) = c.get_bytes(k).await {
            return crate::cache::response_from_bytes(body, "application/json");
        }
    }
    let album: Option<AlbumRow> = sqlx::query_as(&format!(
        "SELECT {} FROM blombooru_albums WHERE id = $1",
        ALBUM_COLS
    ))
    .bind(id)
    .fetch_optional(&pool)
    .await
    .ok()
    .flatten();
    let Some(a) = album else {
        return err(StatusCode::NOT_FOUND, "Album not found");
    };
    let children_count: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM blombooru_album_hierarchy WHERE parent_album_id = $1",
    )
    .bind(id)
    .fetch_one(&pool)
    .await
    .unwrap_or(0);
    let parent_ids: Vec<i32> = sqlx::query_scalar("SELECT parent_album_id FROM blombooru_album_hierarchy WHERE child_album_id = $1 ORDER BY parent_album_id")
        .bind(id)
        .fetch_all(&pool)
        .await
        .unwrap_or_default();
    let body = json!({
        "id": a.id,
        "name": a.name,
        "created_at": opt_ts(&a.created_at),
        "updated_at": opt_ts(&a.updated_at),
        "last_modified": opt_ts(&a.last_modified),
        "media_count": a.cached_media_count.unwrap_or(0),
        "children_count": children_count,
        "rating": a.cached_rating,
        "parent_ids": parent_ids,
        "default_sort": a.default_sort,
        "default_order": a.default_order,
    });
    let bytes = crate::cache::json_bytes(&body);
    if let (Some(c), Some(k)) = (&state.cache, &cache_key) {
        c.set_bytes(k, bytes.clone()).await;
    }
    crate::cache::response_from_bytes(bytes, "application/json")
}

pub async fn album_contents(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(id): Path<i32>,
    Query(params): Query<HashMap<String, String>>,
) -> Response {
    if let Err(r) = check_read_access(&state, &headers, &params).await {
        return r;
    }
    let pool = match pool(&state).await {
        Ok(p) => p,
        Err(r) => return r,
    };
    let cache_key = state.cache.as_ref().map(|_| {
        crate::cache::cache_key(
            "album_contents",
            &crate::cache::url_with_params(&format!("/api/albums/{}/contents", id), &params),
        )
    });
    let _flight = match (&state.cache, &cache_key) {
        (Some(c), Some(k)) => {
            let (cached, flight) = c.get_bytes_coalesced(k).await;
            if let Some(body) = cached {
                return crate::cache::response_from_bytes(body, "application/json");
            }
            flight
        }
        _ => None,
    };
    let album: Option<AlbumRow> = sqlx::query_as(&format!(
        "SELECT {} FROM blombooru_albums WHERE id = $1",
        ALBUM_COLS
    ))
    .bind(id)
    .fetch_optional(&pool)
    .await
    .ok()
    .flatten();
    let Some(album) = album else {
        return err(StatusCode::NOT_FOUND, "Album not found");
    };
    let items_per_page = state.settings.read().await.items_per_page();
    let page = parse_page(&params);
    let limit: i64 = params
        .get("limit")
        .and_then(|v| v.parse().ok())
        .filter(|n| *n > 0)
        .unwrap_or(items_per_page);

    let q = params.get("q").cloned().unwrap_or_default();
    let parsed = search::parse_query(&q);
    let sidebar: Option<Vec<String>> = params.get("rating").and_then(|r| {
        let list = search::parse_rating_filter(r);
        if !list.is_empty() && list.len() < 3 {
            Some(list)
        } else {
            None
        }
    });
    let (where_sql, mut binds) = search::build_where(&pool, &parsed, sidebar).await;

    let sort_provided = params.get("sort").map(|s| !s.is_empty()).unwrap_or(false);
    let sort_base = if sort_provided {
        params.get("sort").cloned().unwrap()
    } else {
        album
            .default_sort
            .clone()
            .unwrap_or_else(|| "uploaded_at".into())
    };
    let ascending = if sort_base == "manual" && !sort_provided {
        true
    } else if !sort_provided && album.default_sort.is_some() {
        album
            .default_order
            .as_deref()
            .map(|o| o.eq_ignore_ascii_case("asc"))
            .unwrap_or(false)
    } else {
        params
            .get("order")
            .map(|o| o.eq_ignore_ascii_case("asc"))
            .unwrap_or(false)
    };
    let order_clause = if sort_base == "manual" {
        "am.sort_position ASC NULLS LAST, m.uploaded_at DESC, m.id DESC".to_string()
    } else {
        search::media_order_clause(
            &sort_base,
            ascending,
            params.get("seed").map(|s| s.as_str()),
        )
    };

    let count_sql = format!(
        "SELECT COUNT(*) FROM blombooru_media m JOIN blombooru_album_media am ON am.media_id = m.id WHERE am.album_id = {} {}",
        id,
        if where_sql.is_empty() { String::new() } else { format!("AND {}", where_sql) }
    );
    let count_binds = binds.clone();
    let offset = (page - 1) * limit;
    binds.push(Bind::Int(limit));
    let limit_ph = binds.len();
    binds.push(Bind::Int(offset));
    let offset_ph = binds.len();
    // COUNT(*) OVER() rides along with the page rows; the separate count is
    // only needed when the page is empty (offset past the end).
    let sql = format!(
        "SELECT {}, COUNT(*) OVER() AS total_count FROM blombooru_media m JOIN blombooru_album_media am ON am.media_id = m.id WHERE am.album_id = {} {} ORDER BY {} LIMIT ${} OFFSET ${}",
        MEDIA_COLS,
        id,
        if where_sql.is_empty() { String::new() } else { format!("AND {}", where_sql) },
        order_clause,
        limit_ph,
        offset_ph
    );
    let raw_rows: Vec<sqlx::postgres::PgRow> = match bind_all!(sqlx::query(&sql), &binds)
        .fetch_all(&pool)
        .await
    {
        Ok(r) => r,
        Err(e) => {
            tracing::error!("album contents failed: {}", e);
            return err(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Failed to retrieve album contents",
            );
        }
    };
    let mut window_total: Option<i64> = None;
    let mut rows: Vec<MediaRow> = Vec::with_capacity(raw_rows.len());
    for row in &raw_rows {
        if window_total.is_none() {
            window_total = row.try_get::<i64, _>("total_count").ok();
        }
        match MediaRow::from_row(row) {
            Ok(m) => rows.push(m),
            Err(e) => {
                tracing::error!("album contents row decode failed: {}", e);
                return err(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "Failed to retrieve album contents",
                );
            }
        }
    }
    let total: i64 = match window_total {
        Some(t) => t,
        None => match bind_all!(sqlx::query_scalar(&count_sql), &count_binds)
            .fetch_one(&pool)
            .await
        {
            Ok(t) => t,
            Err(e) => {
                tracing::error!("album contents count failed: {}", e);
                return err(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "Failed to retrieve album contents",
                );
            }
        },
    };
    let ids: Vec<i32> = rows.iter().map(|r| r.id).collect();
    let tags_map = fetch_media_tags(&pool, &ids).await;
    let stars_map = fetch_stars_map(&pool, &ids).await;
    let items: Vec<Value> = rows
        .iter()
        .map(|m| {
            let mut v = media_to_json(m, tags_map.get(&m.id));
            v["stars"] = json!(stars_map.get(&m.id).copied());
            v
        })
        .collect();

    let children: Vec<(i32, String)> = sqlx::query_as(
        "SELECT a.id, a.name FROM blombooru_albums a JOIN blombooru_album_hierarchy h ON h.child_album_id = a.id WHERE h.parent_album_id = $1 ORDER BY h.sort_position ASC NULLS LAST, a.name",
    )
    .bind(id)
    .fetch_all(&pool)
    .await
    .unwrap_or_default();

    let pages = if limit > 0 {
        ((total + limit - 1) / limit).max(1)
    } else {
        1
    };
    let body = json!({
        "album": {"id": album.id, "name": album.name},
        "items": items,
        "sub_albums": children.iter().map(|(cid, name)| json!({"id": cid, "name": name})).collect::<Vec<_>>(),
        "total": total,
        "page": page,
        "limit": limit,
        "pages": pages,
    });
    let bytes = crate::cache::json_bytes(&body);
    if let (Some(c), Some(k)) = (&state.cache, &cache_key) {
        c.set_bytes(k, bytes.clone()).await;
    }
    crate::cache::response_from_bytes(bytes, "application/json")
}

// ---------------- Danbooru v2 compatibility ----------------

const CATEGORY_IDS: &[(&str, i32)] = &[
    ("general", 0),
    ("artist", 1),
    ("copyright", 3),
    ("character", 4),
    ("meta", 5),
];

fn category_id(name: &str) -> i32 {
    CATEGORY_IDS
        .iter()
        .find(|(n, _)| *n == name.to_lowercase())
        .map(|(_, id)| *id)
        .unwrap_or(0)
}

fn rating_shorthand(r: &str) -> &'static str {
    match r {
        "safe" => "s",
        "explicit" => "e",
        _ => "q",
    }
}

async fn base_url(state: &Arc<AppState>, headers: &HeaderMap) -> String {
    if let Some(u) = state.settings.read().await.external_share_url() {
        return u.trim_end_matches('/').to_string();
    }
    let proto = headers
        .get("x-forwarded-proto")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("http");
    let host = headers
        .get(header::HOST)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("localhost");
    format!("{}://{}", proto, host)
}

fn format_post(
    m: &MediaRow,
    tags: Option<&Vec<MediaTags>>,
    base: &str,
    auth_key: Option<&str>,
    require_auth: bool,
) -> Value {
    let suffix = match (auth_key, require_auth) {
        (Some(k), true) => format!("?api_key={}", k),
        _ => String::new(),
    };
    let file_url = format!("{}/api/media/{}/file{}", base, m.id, suffix);
    let preview_url = if m.thumbnail_path.is_some() {
        format!("{}/api/media/{}/thumbnail{}", base, m.id, suffix)
    } else {
        file_url.clone()
    };
    let file_ext = m
        .filename
        .rsplit('.')
        .next()
        .filter(|e| !e.is_empty() && *e != m.filename)
        .unwrap_or("jpg")
        .to_lowercase();
    let uploaded = fmt_ts(&m.uploaded_at);

    let mut by_cat: HashMap<i32, Vec<String>> = HashMap::new();
    let mut all: Vec<String> = Vec::new();
    if let Some(ts) = tags {
        for t in ts {
            by_cat
                .entry(category_id(&t.row.category))
                .or_default()
                .push(t.row.name.clone());
            all.push(t.row.name.clone());
        }
    }
    all.sort();
    for v in by_cat.values_mut() {
        v.sort();
    }
    let cat = |id: i32| by_cat.get(&id).cloned().unwrap_or_default();
    let (g, ar, co, ch, me) = (cat(0), cat(1), cat(3), cat(4), cat(5));
    let tag_count = all.len() as i64;

    let mut variants: Vec<Value> = Vec::new();
    if m.thumbnail_path.is_some() {
        variants.push(json!({"type": "180x180", "url": preview_url, "width": 180, "height": 180, "file_ext": "webp"}));
    }
    variants.push(json!({"type": "sample", "url": file_url, "width": m.width, "height": m.height, "file_ext": file_ext}));
    variants.push(json!({"type": "original", "url": file_url, "width": m.width, "height": m.height, "file_ext": file_ext}));

    json!({
        "id": m.id,
        "created_at": uploaded,
        "uploader_id": 1,
        "score": 0,
        "source": m.source.clone().unwrap_or_default(),
        "md5": m.hash.clone().unwrap_or_default(),
        "last_comment_bumped_at": Value::Null,
        "rating": rating_shorthand(&m.rating),
        "image_width": m.width,
        "image_height": m.height,
        "tag_string": all.join(" "),
        "fav_count": 0,
        "file_ext": file_ext,
        "last_noted_at": Value::Null,
        "parent_id": m.parent_id,
        "has_children": m.has_children,
        "approver_id": Value::Null,
        "tag_count_general": g.len(),
        "tag_count_artist": ar.len(),
        "tag_count_copyright": co.len(),
        "tag_count_character": ch.len(),
        "tag_count_meta": me.len(),
        "tag_count": tag_count,
        "tag_string_general": g.join(" "),
        "tag_string_artist": ar.join(" "),
        "tag_string_copyright": co.join(" "),
        "tag_string_character": ch.join(" "),
        "tag_string_meta": me.join(" "),
        "file_size": m.file_size.unwrap_or(0),
        "up_score": 0,
        "down_score": 0,
        "is_pending": false,
        "is_flagged": false,
        "is_deleted": false,
        "tag_count_upload_tag": 0,
        "updated_at": uploaded,
        "is_banned": false,
        "pixiv_id": Value::Null,
        "last_commented_at": Value::Null,
        "has_active_children": m.has_children,
        "has_visible_children": m.has_children,
        "bit_flags": 0,
        "has_large": true,
        "file_url": file_url,
        "large_file_url": file_url,
        "preview_file_url": preview_url,
        "media_asset": {
            "id": m.id,
            "created_at": uploaded,
            "updated_at": uploaded,
            "md5": m.hash.clone().unwrap_or_default(),
            "file_ext": file_ext,
            "file_size": m.file_size.unwrap_or(0),
            "image_width": m.width,
            "image_height": m.height,
            "duration": m.duration,
            "status": "active",
            "file_key": m.hash.clone().unwrap_or_default(),
            "is_public": true,
            "pixel_hash": m.hash.clone().unwrap_or_default(),
            "variants": variants,
        },
        "fav_string": "",
        "pool_string": "",
        "is_favorited": false,
        "is_note_locked": false,
        "is_rating_locked": false,
        "is_status_locked": false,
    })
}

fn resolved_api_key(headers: &HeaderMap, params: &HashMap<String, String>) -> Option<String> {
    if let Some(k) = params.get("api_key") {
        return Some(k.clone());
    }
    if let Some(authz) = headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
    {
        if let Some(t) = authz.strip_prefix("Bearer ") {
            if t.starts_with("blom_") {
                return Some(t.to_string());
            }
        } else if authz.starts_with("blom_") {
            return Some(authz.to_string());
        }
    }
    None
}

pub async fn danbooru_posts(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Query(params): Query<HashMap<String, String>>,
) -> Response {
    if let Err(r) = check_read_access(&state, &headers, &params).await {
        return r;
    }
    let pool = match pool(&state).await {
        Ok(p) => p,
        Err(r) => return r,
    };
    let cache_key = state.cache.as_ref().map(|_| {
        let km = format!(
            "{}{}",
            crate::cache::url_with_params("/posts.json", &params),
            resolved_api_key(&headers, &params).unwrap_or_default()
        );
        crate::cache::cache_key("danbooru", &km)
    });
    if let (Some(c), Some(k)) = (&state.cache, &cache_key) {
        if let Some(v) = c.get(k).await {
            return Json(v).into_response();
        }
    }
    let page = parse_page(&params);
    let limit: i64 = params
        .get("limit")
        .and_then(|v| v.parse().ok())
        .filter(|n| *n > 0)
        .unwrap_or(20)
        .min(1000);
    let tags_q = params.get("tags").cloned().unwrap_or_default();
    let parsed = search::parse_query(&tags_q);
    let (where_sql, mut binds) = search::build_where(&pool, &parsed, None).await;
    let (sort_base, ascending) = match &parsed.order {
        Some((b, a)) => (b.clone(), *a),
        None => ("uploaded_at".to_string(), false),
    };
    let order_clause = search::media_order_clause(
        &sort_base,
        ascending,
        params.get("seed").map(|s| s.as_str()),
    );
    let offset = (page - 1) * limit;
    binds.push(Bind::Int(limit));
    let limit_ph = binds.len();
    binds.push(Bind::Int(offset));
    let offset_ph = binds.len();
    let where_part = if where_sql.is_empty() {
        String::new()
    } else {
        format!("WHERE {} ", where_sql)
    };
    let sql = format!(
        "SELECT {} FROM blombooru_media m {}ORDER BY {} LIMIT ${} OFFSET ${}",
        MEDIA_COLS, where_part, order_clause, limit_ph, offset_ph
    );
    let rows: Vec<MediaRow> = match bind_all!(sqlx::query_as(&sql), &binds)
        .fetch_all(&pool)
        .await
    {
        Ok(r) => r,
        Err(e) => {
            tracing::error!("danbooru posts failed: {}", e);
            return err(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Failed to retrieve posts",
            );
        }
    };
    let ids: Vec<i32> = rows.iter().map(|r| r.id).collect();
    let tags_map = fetch_media_tags(&pool, &ids).await;
    let base = base_url(&state, &headers).await;
    let key = resolved_api_key(&headers, &params);
    let require_auth = state.settings.read().await.require_auth();
    let items: Vec<Value> = rows
        .iter()
        .map(|m| format_post(m, tags_map.get(&m.id), &base, key.as_deref(), require_auth))
        .collect();
    let v = json!(items);
    if let (Some(c), Some(k)) = (&state.cache, &cache_key) {
        c.set(k, &v).await;
    }
    Json(v).into_response()
}

pub async fn danbooru_post_single(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(raw_id): Path<String>,
    Query(params): Query<HashMap<String, String>>,
) -> Response {
    if let Err(r) = check_read_access(&state, &headers, &params).await {
        return r;
    }
    let pool = match pool(&state).await {
        Ok(p) => p,
        Err(r) => return r,
    };
    let id_str = raw_id.trim_end_matches(".json");
    let Ok(id) = id_str.parse::<i32>() else {
        return err(StatusCode::NOT_FOUND, "Post not found");
    };
    let Some(media) = fetch_media_by_id(&pool, id).await else {
        return err(StatusCode::NOT_FOUND, "Post not found");
    };
    let tags_map = fetch_media_tags(&pool, &[id]).await;
    let base = base_url(&state, &headers).await;
    let key = resolved_api_key(&headers, &params);
    let require_auth = state.settings.read().await.require_auth();
    Json(format_post(
        &media,
        tags_map.get(&id),
        &base,
        key.as_deref(),
        require_auth,
    ))
    .into_response()
}

pub async fn danbooru_tags(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Query(params): Query<HashMap<String, String>>,
) -> Response {
    if let Err(r) = check_read_access(&state, &headers, &params).await {
        return r;
    }
    let pool = match pool(&state).await {
        Ok(p) => p,
        Err(r) => return r,
    };
    let cache_key = state.cache.as_ref().map(|_| {
        crate::cache::cache_key(
            "danbooru",
            &crate::cache::url_with_params("/tags.json", &params),
        )
    });
    if let (Some(c), Some(k)) = (&state.cache, &cache_key) {
        if let Some(v) = c.get(k).await {
            return Json(v).into_response();
        }
    }
    let page = parse_page(&params);
    let limit: i64 = params
        .get("limit")
        .and_then(|v| v.parse().ok())
        .filter(|n| *n > 0)
        .unwrap_or(20)
        .min(1000);
    let mut binds: Vec<Bind> = Vec::new();
    let mut clauses: Vec<String> = Vec::new();
    if let Some(names) = params.get("search[name_comma]") {
        let list: Vec<String> = names
            .split(',')
            .map(|n| n.trim().to_lowercase())
            .filter(|n| !n.is_empty())
            .collect();
        if !list.is_empty() {
            binds.push(Bind::TextArray(list));
            clauses.push(format!("lower(name) = ANY(${})", binds.len()));
        }
    } else if let Some(matches) = params.get("search[name_matches]") {
        binds.push(Bind::Text(format!("%{}%", escape_like(matches))));
        clauses.push(format!("name ILIKE ${} ESCAPE '\\'", binds.len()));
    }
    if matches!(
        params.get("search[hide_empty]").map(|s| s.as_str()),
        Some("yes") | Some("true")
    ) {
        clauses.push("post_count > 0".to_string());
    }
    let order_sql = match params.get("search[order]").map(|s| s.as_str()) {
        Some("date") => "created_at DESC NULLS LAST",
        Some("name") => "name ASC",
        _ => "post_count DESC NULLS LAST",
    };
    let offset = (page - 1) * limit;
    binds.push(Bind::Int(limit));
    let limit_ph = binds.len();
    binds.push(Bind::Int(offset));
    let offset_ph = binds.len();
    let where_part = if clauses.is_empty() {
        String::new()
    } else {
        format!("WHERE {} ", clauses.join(" AND "))
    };
    let sql = format!(
        "SELECT {} FROM blombooru_tags {}ORDER BY {} LIMIT ${} OFFSET ${}",
        TAG_COLS, where_part, order_sql, limit_ph, offset_ph
    );
    let rows: Vec<TagRow> = match bind_all!(sqlx::query_as(&sql), &binds)
        .fetch_all(&pool)
        .await
    {
        Ok(r) => r,
        Err(e) => {
            tracing::error!("danbooru tags failed: {}", e);
            return err(StatusCode::INTERNAL_SERVER_ERROR, "Failed to retrieve tags");
        }
    };
    let items: Vec<Value> = rows
        .iter()
        .map(|t| {
            let created = opt_ts(&t.created_at);
            json!({
                "id": t.id,
                "name": t.name,
                "post_count": t.post_count.unwrap_or(0),
                "category": category_id(&t.category),
                "created_at": created,
                "updated_at": created,
                "is_deprecated": false,
                "words": t.name.split(['_', '-']).collect::<Vec<_>>(),
            })
        })
        .collect();
    let v = json!(items);
    if let (Some(c), Some(k)) = (&state.cache, &cache_key) {
        c.set(k, &v).await;
    }
    Json(v).into_response()
}

// ---------------- instance info + admin settings ----------------

async fn resolve_access_level(
    state: &Arc<AppState>,
    headers: &HeaderMap,
    params: &HashMap<String, String>,
) -> String {
    let (secret, require_auth) = {
        let s = state.settings.read().await;
        (s.secret_key(), s.require_auth())
    };
    let mut api_key: Option<String> = params.get("api_key").cloned();
    if api_key.is_none() {
        if let Some(authz) = headers
            .get(header::AUTHORIZATION)
            .and_then(|v| v.to_str().ok())
        {
            if let Some(t) = authz.strip_prefix("Bearer ") {
                if t.starts_with("blom_") {
                    api_key = Some(t.to_string());
                }
            } else if authz.starts_with("blom_") {
                api_key = Some(authz.to_string());
            }
        }
    }
    if let (Some(pool), Some(key)) = (state.pool.read().await.clone(), api_key) {
        let hash = auth::hash_api_key(&key);
        let row: Option<(String,)> = sqlx::query_as(
            "SELECT permission FROM blombooru_api_keys WHERE key_hash = $1 AND is_active = TRUE",
        )
        .bind(&hash)
        .fetch_optional(&pool)
        .await
        .ok()
        .flatten();
        if let Some((perm,)) = row {
            return if ["read", "write", "admin"].contains(&perm.as_str()) {
                perm
            } else {
                "read".to_string()
            };
        }
    }
    let mut token: Option<String> = headers
        .get(header::COOKIE)
        .and_then(|v| v.to_str().ok())
        .and_then(|c| {
            c.split(';')
                .find_map(|part| part.trim().strip_prefix("admin_token=").map(str::to_string))
        });
    if token.is_none() {
        if let Some(authz) = headers
            .get(header::AUTHORIZATION)
            .and_then(|v| v.to_str().ok())
        {
            if let Some(t) = authz.strip_prefix("Bearer ") {
                if !t.starts_with("blom_") {
                    token = Some(t.to_string());
                }
            }
        }
    }
    if let Some(t) = token {
        if let Some((sub, ver)) = auth::decode_token_with_version(&t, &secret, auth::now_unix()) {
            if let Some(pool) = state.pool.read().await.clone() {
                let db_ver: Option<(i32,)> = sqlx::query_as(
                    "SELECT COALESCE(token_version, 0) FROM blombooru_users WHERE username = $1",
                )
                .bind(&sub)
                .fetch_optional(&pool)
                .await
                .ok()
                .flatten();
                if matches!(db_ver, Some((current,)) if i64::from(current) == ver) {
                    return "admin".to_string();
                }
            } else {
                return "admin".to_string();
            }
        }
    }
    if require_auth {
        "none".to_string()
    } else {
        "read".to_string()
    }
}

/// GET /api/instance-info — public metadata (upstream instance_info.py).
pub async fn instance_info(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Query(params): Query<HashMap<String, String>>,
) -> Response {
    let level = resolve_access_level(&state, &headers, &params).await;
    let s = state.settings.read().await;
    let lang_id = s.current_language();
    let (lang_name, lang_native) = match lang_id.as_str() {
        "sv" => ("Swedish", "Svenska"),
        "ru" => ("Russian", "Русский"),
        "zh-cn" => ("Chinese (Simplified)", "中文（简体）"),
        _ => ("English", "English"),
    };
    Json(json!({
        "app_name": s.app_name(),
        "app_version": crate::pages::APP_VERSION,
        "auth_required": s.require_auth(),
        "access_level": level,
        "theme": crate::pages::theme_dict_with_backup(&s.current_theme_id()),
        "language": {"id": lang_id, "name": lang_name, "native_name": lang_native},
        "keybindings": s.keybindings(),
        "supported_formats": {},
    }))
    .into_response()
}

/// GET /api/admin/settings — admin-only, passwords masked (upstream settings.py).
pub async fn admin_settings(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Query(params): Query<HashMap<String, String>>,
) -> Response {
    if let Err(r) = crate::write::require_strict_admin(&state, &headers, &params).await {
        return r;
    }
    let s = state.settings.read().await;
    let mut safe = s.merged();
    if let Some(obj) = safe.as_object_mut() {
        for section in ["database", "redis", "shared_tags"] {
            if let Some(sec) = obj.get_mut(section).and_then(Value::as_object_mut) {
                sec.insert("password".into(), json!("***"));
            }
        }
        if let Some(wd) = obj.get_mut("wd_tagger").and_then(Value::as_object_mut) {
            if let Some(ext) = wd.get_mut("external").and_then(Value::as_object_mut) {
                if ext
                    .get("api_key")
                    .and_then(Value::as_str)
                    .map(|v| !v.is_empty())
                    .unwrap_or(false)
                {
                    ext.insert("api_key".into(), json!("***"));
                }
            }
        }
        obj.remove("secret_key");
        obj.insert("custom_background".into(), s.custom_background());
        obj.insert("toolkit".into(), s.toolkit_config());
    }
    Json(safe).into_response()
}

#[cfg(test)]
mod property_tests {
    use super::*;
    use proptest::prelude::*;

    #[test]
    fn cache_control_only_immutable_for_matching_fingerprint() {
        let immutable = Some("public, max-age=31536000, immutable");
        assert_eq!(cache_control_for(Some("abc"), Some("abc")), immutable);
        assert_eq!(cache_control_for(Some("abc"), Some("xyz")), None);
        assert_eq!(cache_control_for(None, Some("abc")), None);
        assert_eq!(cache_control_for(Some(""), Some("")), None);
        assert_eq!(cache_control_for(Some("abc"), None), None);
    }

    fn like_pat() -> impl Strategy<Value = String> {
        prop::collection::vec(prop::char::any(), 0..64).prop_map(|c| c.into_iter().collect())
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(64))]

        /// Regression: LIKE wildcards in tag queries must be escaped so `%`
        /// and `_` search literally and never act as wildcards.
        #[test]
        fn prop_escape_like_quotes_every_wildcard(s in like_pat()) {
            let escaped = escape_like(&s);
            let mut unescaped = String::new();
            let mut chars = escaped.chars().peekable();
            while let Some(ch) = chars.next() {
                if ch == '\\' {
                    let next = chars.next().expect("trailing escape produced by escape_like");
                    prop_assert!(matches!(next, '\\' | '%' | '_'));
                    unescaped.push(next);
                } else {
                    prop_assert!(ch != '%' && ch != '_', "unescaped LIKE wildcard in {escaped:?}");
                    unescaped.push(ch);
                }
            }
            prop_assert_eq!(unescaped, s);
        }

        /// Regression: query canonicalization/tokenization must tolerate any
        /// query text (including quotes, negation and Unicode) without panic,
        /// and remain stable when re-run on its own output.
        #[test]
        fn prop_canonicalize_never_panics(q in like_pat()) {
            let out = canonicalize(&q);
            let again = canonicalize(&out);
            prop_assert_eq!(canonicalize(&again), again);
        }

        /// Regression: malformed / heterogeneous `implied_by` JSON (legacy
        /// ids, names, arrays, numbers, nested junk) must resolve safely and
        /// deterministically, deduplicating groups and sorting names.
        #[test]
        fn prop_resolve_implied_by_safe(
            groups in prop::collection::vec(
                prop::collection::vec(
                    prop_oneof![
                        any::<i32>().prop_map(|n| json!(n)),
                        like_pat().prop_map(|s| json!(format!("  {s}  "))),
                        any::<bool>().prop_map(|b| json!(b)),
                        Just(Value::Null),
                    ],
                    0..6,
                ),
                0..4,
            ),
            implied in any::<bool>(),
            names in prop::collection::hash_map(any::<i32>(), like_pat(), 0..8),
        ) {
            let map: HashMap<i32, String> = names.into_iter().collect();
            let value = Some(json!(groups));
            let resolved = resolve_implied_by(&value, implied, &map);
            if !implied {
                prop_assert!(resolved.is_empty());
            } else {
                for group in &resolved {
                    prop_assert!(!group.is_empty());
                    let mut sorted = group.clone();
                    sorted.sort();
                    sorted.dedup();
                    prop_assert_eq!(&sorted, group);
                }
                let mut unique = resolved.clone();
                unique.sort();
                unique.dedup();
                prop_assert_eq!(unique.len(), resolved.len());
            }
            // None / non-array payloads must also be safe.
            let object_payload = Some(json!({"x": 1}));
            prop_assert!(resolve_implied_by(&None, true, &map).is_empty());
            prop_assert!(resolve_implied_by(&object_payload, true, &map).is_empty());
        }
    }
}
