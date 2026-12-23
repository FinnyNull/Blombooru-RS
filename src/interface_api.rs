//! Interface-support endpoints: everything the upstream frontend calls on
//! page load / panel open that the P1 read path didn't cover yet.
//! Shapes mirror upstream route handlers; write-heavy admin actions
//! (maintenance jobs, uploads, imports, AI tagging) stay for later phases.

use crate::ai_tagger;
use crate::api::{
    album_thumbnails, check_read_access, fetch_media_by_id, fetch_media_tags, media_to_json, pool,
};
use crate::auth;
use crate::models::{AlbumRow, MediaRow, MEDIA_COLS};
use crate::pages;
use crate::search::{self, Bind};
use crate::AppState;
use axum::extract::{Multipart, Path, Query, State};
use axum::http::{header, HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use chrono::Utc;
use serde_json::{json, Value};
use sqlx::PgPool;
use std::collections::{HashMap, HashSet};
use std::sync::Arc;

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

async fn admin_auth(
    state: &Arc<AppState>,
    headers: &HeaderMap,
    params: &HashMap<String, String>,
) -> Result<String, Response> {
    crate::write::require_write_admin(state, headers, params).await
}

async fn admin_strict_auth(
    state: &Arc<AppState>,
    headers: &HeaderMap,
    params: &HashMap<String, String>,
) -> Result<String, Response> {
    crate::write::require_strict_admin(state, headers, params).await
}

fn escape_like(s: &str) -> String {
    s.replace('\\', "\\\\")
        .replace('%', "\\%")
        .replace('_', "\\_")
}

// ---------------- qualifier autocomplete / changelog / instance misc ----------------

pub async fn qualifier_autocomplete(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Query(params): Query<HashMap<String, String>>,
) -> Response {
    if let Err(r) = check_read_access(&state, &headers, &params).await {
        return r;
    }
    if !params.contains_key("qualifier") {
        return err(StatusCode::UNPROCESSABLE_ENTITY, "qualifier is required");
    }
    let pool = match pool(&state).await {
        Ok(p) => p,
        Err(r) => return r,
    };
    let qualifier = params
        .get("qualifier")
        .map(|s| s.trim().to_lowercase())
        .unwrap_or_default();
    let canonical = match qualifier.as_str() {
        "pool" => "album".to_string(),
        "pool_tree" => "album_tree".to_string(),
        other => other.to_string(),
    };
    let q_clean = params
        .get("q")
        .map(|s| s.trim().to_string())
        .unwrap_or_default();
    let limit: i64 = params
        .get("limit")
        .and_then(|v| v.parse().ok())
        .unwrap_or(10)
        .clamp(1, 50);

    if canonical == "album" || canonical == "album_tree" {
        let mut binds: Vec<Bind> = Vec::new();
        let mut clauses: Vec<String> = Vec::new();
        if let Some(exclude) = params.get("exclude") {
            let mut ids: Vec<i64> = Vec::new();
            let mut names: Vec<String> = Vec::new();
            for tok in exclude.split(',').map(str::trim).filter(|t| !t.is_empty()) {
                if let Ok(n) = tok.parse::<i64>() {
                    ids.push(n);
                } else {
                    names.push(tok.replace('_', " ").to_lowercase());
                }
            }
            if !ids.is_empty() {
                binds.push(Bind::TextArray(ids.iter().map(|i| i.to_string()).collect()));
                clauses.push(format!("id::text <> ALL(${})", binds.len()));
            }
            for n in names {
                binds.push(Bind::Text(n));
                clauses.push(format!("lower(name) <> ${}", binds.len()));
            }
        }
        let order_sql = if q_clean.is_empty() {
            "cached_media_count DESC NULLS LAST, id".to_string()
        } else {
            let text = q_clean.replace('_', " ");
            let pattern = format!("%{}%", escape_like(&text));
            if q_clean.chars().all(|c| c.is_ascii_digit()) {
                binds.push(Bind::Int(q_clean.parse().unwrap_or(0)));
                let id_ph = binds.len();
                binds.push(Bind::Text(text.to_lowercase()));
                let eq_ph = binds.len();
                binds.push(Bind::Text(format!("{}%", escape_like(&text))));
                let pre_ph = binds.len();
                binds.push(Bind::Text(pattern));
                let pat_ph = binds.len();
                clauses.push(format!(
                    "(id = ${} OR name ILIKE ${} ESCAPE '\\')",
                    id_ph, pat_ph
                ));
                format!(
                    "CASE WHEN id = ${} THEN 1 WHEN lower(name) = ${} THEN 2 WHEN name ILIKE ${} ESCAPE '\\' THEN 3 ELSE 4 END, cached_media_count DESC NULLS LAST, length(name), name",
                    id_ph, eq_ph, pre_ph
                )
            } else {
                binds.push(Bind::Text(text.to_lowercase()));
                let eq_ph = binds.len();
                binds.push(Bind::Text(format!("{}%", escape_like(&text))));
                let pre_ph = binds.len();
                binds.push(Bind::Text(pattern));
                let pat_ph = binds.len();
                clauses.push(format!("name ILIKE ${} ESCAPE '\\'", pat_ph));
                format!(
                    "CASE WHEN lower(name) = ${} THEN 1 WHEN name ILIKE ${} ESCAPE '\\' THEN 2 ELSE 3 END, cached_media_count DESC NULLS LAST, length(name), name",
                    eq_ph, pre_ph
                )
            }
        };
        let eff_limit = if q_clean.is_empty() {
            limit.min(5)
        } else {
            limit
        };
        binds.push(Bind::Int(eff_limit));
        let limit_ph = binds.len();
        let where_part = if clauses.is_empty() {
            String::new()
        } else {
            format!("WHERE {} ", clauses.join(" AND "))
        };
        let sql = format!(
            "SELECT id, name, cached_media_count FROM blombooru_albums {}ORDER BY {} LIMIT ${}",
            where_part, order_sql, limit_ph
        );
        let rows: Vec<(i32, String, Option<i32>)> = match bind_all!(sqlx::query_as(&sql), &binds)
            .fetch_all(&pool)
            .await
        {
            Ok(r) => r,
            Err(e) => {
                tracing::error!("qualifier autocomplete failed: {}", e);
                return err(StatusCode::INTERNAL_SERVER_ERROR, "Autocomplete failed");
            }
        };
        let mut seen: HashSet<String> = HashSet::new();
        let mut results: Vec<Value> = Vec::new();
        for (id, name, count) in rows {
            let name_val = name.replace(' ', "_");
            if !seen.insert(name_val.to_lowercase()) {
                continue;
            }
            let count = count.unwrap_or(0);
            results.push(json!({
                "value": name_val, "label": name, "detail": format!("ID {} ({})", id, count),
                "id": id, "count": count,
            }));
        }
        return Json(results).into_response();
    }

    if ["id", "child", "parent"].contains(&canonical.as_str()) && q_clean.is_empty() {
        let sample: Option<(i32,)> =
            sqlx::query_as("SELECT id FROM blombooru_media ORDER BY id DESC LIMIT 1")
                .fetch_optional(&pool)
                .await
                .ok()
                .flatten();
        if let Some((id,)) = sample {
            return Json(json!([{"value": id.to_string(), "label": format!("Post #{}", id), "detail": "Latest ID"}])).into_response();
        }
    }
    Json(Vec::<Value>::new()).into_response()
}

pub async fn changelog_get(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Query(params): Query<HashMap<String, String>>,
) -> Response {
    if let Err(r) = admin_auth(&state, &headers, &params).await {
        return r;
    }
    let (base_dir, last_seen) = {
        let s = state.settings.read().await;
        (
            s.base_dir.clone(),
            s.merged()
                .get("last_seen_version")
                .and_then(Value::as_str)
                .map(str::to_string),
        )
    };
    let path = base_dir.join("CHANGELOG.md");
    let Ok(content) = tokio::fs::read_to_string(&path).await else {
        return Json(
            json!({"needs_modal": false, "current_version": Value::Null, "html": Value::Null}),
        )
        .into_response();
    };
    let content = content.trim().to_string();
    if content.is_empty() {
        return Json(
            json!({"needs_modal": false, "current_version": Value::Null, "html": Value::Null}),
        )
        .into_response();
    }
    match last_seen {
        None => {
            state
                .settings
                .write()
                .await
                .save_settings(json!({"last_seen_version": pages::APP_VERSION}));
            Json(json!({"needs_modal": false, "current_version": Value::Null, "html": Value::Null}))
                .into_response()
        }
        Some(v) if v == pages::APP_VERSION => {
            Json(json!({"needs_modal": false, "current_version": Value::Null, "html": Value::Null}))
                .into_response()
        }
        Some(_) => {
            let esc = content
                .replace('&', "&amp;")
                .replace('<', "&lt;")
                .replace('>', "&gt;");
            let html = format!(
                "<div class=\"changelog-version bg p-3 md:p-4 border\"><pre>{}</pre></div>",
                esc
            );
            Json(json!({"needs_modal": true, "current_version": pages::APP_VERSION, "html": html}))
                .into_response()
        }
    }
}

pub async fn changelog_acknowledge(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Query(params): Query<HashMap<String, String>>,
) -> Response {
    if let Err(r) = admin_auth(&state, &headers, &params).await {
        return r;
    }
    state
        .settings
        .write()
        .await
        .save_settings(json!({"last_seen_version": pages::APP_VERSION}));
    Json(json!({"ok": true})).into_response()
}

// ---------------- albums: tree / stats / autocomplete / parents / tags / children ----------------

pub async fn album_parent_chain(pool: &PgPool, album_id: i32) -> Vec<(i32, String)> {
    let mut chain: Vec<(i32, String)> = Vec::new();
    let mut current = album_id;
    let mut visited: HashSet<i32> = HashSet::new();
    while visited.insert(current) {
        let row: Option<(i32, String)> = sqlx::query_as(
            "SELECT a.id, a.name FROM blombooru_album_hierarchy h \
             JOIN blombooru_albums a ON a.id = h.parent_album_id \
             WHERE h.child_album_id = $1 LIMIT 1",
        )
        .bind(current)
        .fetch_optional(pool)
        .await
        .ok()
        .flatten();
        match row {
            Some((pid, pname)) if pid != current => {
                chain.insert(0, (pid, pname));
                current = pid;
            }
            _ => break,
        }
        if chain.len() > 100 {
            break;
        }
    }
    chain
}

pub async fn albums_tree(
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
    #[derive(sqlx::FromRow)]
    struct Row {
        id: i32,
        name: String,
        cached_rating: String,
        cached_media_count: Option<i32>,
        cached_direct_media_count: Option<i32>,
    }
    let albums: Vec<Row> =
        match sqlx::query_as("SELECT id, name, cached_rating::text AS cached_rating, cached_media_count, cached_direct_media_count FROM blombooru_albums ORDER BY name ASC")
            .fetch_all(&pool)
            .await
        {
            Ok(r) => r,
            Err(e) => {
                tracing::error!("albums tree failed: {}", e);
                return err(StatusCode::INTERNAL_SERVER_ERROR, "Failed to load albums");
            }
        };
    let links: Vec<(i32, i32)> =
        sqlx::query_as("SELECT parent_album_id, child_album_id FROM blombooru_album_hierarchy")
            .fetch_all(&pool)
            .await
            .unwrap_or_default();
    let mut parent_map: HashMap<i32, i32> = HashMap::new();
    let mut children_count: HashMap<i32, i64> = HashMap::new();
    for (pid, cid) in &links {
        parent_map.insert(*cid, *pid);
        *children_count.entry(*pid).or_insert(0) += 1;
    }
    let depth_of = |mut aid: i32| -> i32 {
        let mut depth = 0;
        let mut visited: HashSet<i32> = HashSet::new();
        while let Some(&p) = parent_map.get(&aid) {
            if !visited.insert(aid) {
                break;
            }
            depth += 1;
            aid = p;
        }
        depth
    };
    let items: Vec<Value> = albums
        .iter()
        .map(|a| {
            json!({
                "id": a.id, "name": a.name, "parent_id": parent_map.get(&a.id).copied(),
                "depth": depth_of(a.id), "media_count": a.cached_media_count.unwrap_or(0),
                "direct_media_count": a.cached_direct_media_count.unwrap_or(0),
                "children_count": children_count.get(&a.id).copied().unwrap_or(0),
                "rating": a.cached_rating,
            })
        })
        .collect();
    Json(json!({"items": items})).into_response()
}

pub async fn albums_stats(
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
    let total_albums: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM blombooru_albums")
        .fetch_one(&pool)
        .await
        .unwrap_or(0);
    let root_albums: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM blombooru_albums a WHERE NOT EXISTS (SELECT 1 FROM blombooru_album_hierarchy h WHERE h.child_album_id = a.id)",
    )
    .fetch_one(&pool)
    .await
    .unwrap_or(0);
    let total_media: i64 =
        sqlx::query_scalar("SELECT COUNT(DISTINCT media_id) FROM blombooru_album_media")
            .fetch_one(&pool)
            .await
            .unwrap_or(0);
    Json(json!({"total_albums": total_albums, "root_albums": root_albums, "total_media_in_albums": total_media})).into_response()
}

pub async fn albums_autocomplete(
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
        .unwrap_or_default();
    if q.is_empty() {
        return Json(Vec::<Value>::new()).into_response();
    }
    let limit: i64 = params
        .get("limit")
        .and_then(|v| v.parse().ok())
        .unwrap_or(50)
        .clamp(1, 100);
    let rows: Vec<(i32, String, Option<i32>, String)> = sqlx::query_as(
        "SELECT id, name, cached_media_count, cached_rating::text FROM blombooru_albums \
         WHERE name ILIKE $1 ESCAPE '\\' \
         ORDER BY CASE WHEN lower(name) = $2 THEN 1 WHEN name ILIKE $3 ESCAPE '\\' THEN 2 ELSE 3 END, \
                  cached_media_count DESC NULLS LAST, length(name), name LIMIT $4",
    )
    .bind(format!("%{}%", escape_like(&q)))
    .bind(&q)
    .bind(format!("{}%", escape_like(&q)))
    .bind(limit)
    .fetch_all(&pool)
    .await
    .unwrap_or_default();
    let mut items: Vec<Value> = Vec::new();
    for (id, name, count, rating) in rows {
        let chain = album_parent_chain(&pool, id).await;
        let parent_path = if chain.is_empty() {
            Value::Null
        } else {
            json!(chain
                .iter()
                .map(|(_, n)| n.clone())
                .collect::<Vec<_>>()
                .join(" > "))
        };
        items.push(json!({
            "id": id, "name": name, "parent_path": parent_path,
            "media_count": count.unwrap_or(0), "rating": rating,
        }));
    }
    Json(items).into_response()
}

pub async fn album_parents(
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
    let exists: Option<(i32,)> = sqlx::query_as("SELECT id FROM blombooru_albums WHERE id = $1")
        .bind(id)
        .fetch_optional(&pool)
        .await
        .ok()
        .flatten();
    if exists.is_none() {
        return err(StatusCode::NOT_FOUND, "Album not found");
    }
    let chain = album_parent_chain(&pool, id).await;
    Json(json!({"parents": chain.iter().map(|(pid, name)| json!({"id": pid, "name": name})).collect::<Vec<_>>()})).into_response()
}

async fn descendant_ids(pool: &PgPool, root: i32) -> Vec<i32> {
    sqlx::query_scalar(
        "WITH RECURSIVE d(id) AS ( \
           SELECT $1 \
           UNION ALL \
           SELECT h.child_album_id FROM blombooru_album_hierarchy h JOIN d ON h.parent_album_id = d.id \
         ) SELECT id FROM d",
    )
    .bind(root)
    .fetch_all(pool)
    .await
    .unwrap_or_default()
}

pub async fn album_tags(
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
    let exists: Option<(i32,)> = sqlx::query_as("SELECT id FROM blombooru_albums WHERE id = $1")
        .bind(id)
        .fetch_optional(&pool)
        .await
        .ok()
        .flatten();
    if exists.is_none() {
        return err(StatusCode::NOT_FOUND, "Album not found");
    }
    let limit: i64 = params
        .get("limit")
        .and_then(|v| v.parse().ok())
        .unwrap_or(20)
        .clamp(1, 500);
    let desc = descendant_ids(&pool, id).await;
    #[derive(sqlx::FromRow)]
    struct TagCount {
        id: i32,
        name: String,
        category: String,
        rating: Option<String>,
        cnt: i64,
    }
    let rows: Vec<TagCount> = sqlx::query_as(
        "SELECT t.id, t.name, t.category::text AS category, t.rating::text AS rating, COUNT(*) AS cnt \
         FROM blombooru_tags t \
         JOIN blombooru_media_tags mt ON mt.tag_id = t.id \
         JOIN blombooru_album_media am ON am.media_id = mt.media_id \
         WHERE am.album_id = ANY($1) \
         GROUP BY t.id ORDER BY cnt DESC LIMIT $2",
    )
    .bind(&desc)
    .bind(limit)
    .fetch_all(&pool)
    .await
    .unwrap_or_default();
    Json(json!({"tags": rows.iter().map(|t| json!({
        "id": t.id, "name": t.name, "category": t.category,
        "rating": t.rating.clone().unwrap_or_else(|| "none".into()), "count": t.cnt,
    })).collect::<Vec<_>>()}))
    .into_response()
}

pub(crate) async fn album_list_json(
    pool: &PgPool,
    a: &AlbumRow,
    parent_path: Option<String>,
) -> Value {
    let (paths, ratings) = album_thumbnails(pool, a.id).await;
    json!({
        "id": a.id, "name": a.name, "last_modified": a.last_modified,
        "thumbnail_paths": paths, "thumbnail_ratings": ratings,
        "rating": a.cached_rating, "media_count": a.cached_media_count.unwrap_or(0),
        "parent_path": parent_path,
    })
}

pub async fn album_children(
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
    let exists: Option<(i32,)> = sqlx::query_as("SELECT id FROM blombooru_albums WHERE id = $1")
        .bind(id)
        .fetch_optional(&pool)
        .await
        .ok()
        .flatten();
    if exists.is_none() {
        return err(StatusCode::NOT_FOUND, "Album not found");
    }
    let rows: Vec<AlbumRow> = sqlx::query_as(&format!(
        "SELECT {} FROM blombooru_albums a JOIN blombooru_album_hierarchy h ON h.child_album_id = a.id \
         WHERE h.parent_album_id = $1 ORDER BY a.name ASC",
        crate::models::ALBUM_COLS
            .replace("id,", "a.id,")
            .replace("name,", "a.name,")
            .replace("created_at,", "a.created_at,")
            .replace("updated_at,", "a.updated_at,")
            .replace("last_modified,", "a.last_modified,")
            .replace("cached_rating::text AS cached_rating,", "a.cached_rating::text AS cached_rating,")
            .replace("cached_media_count,", "a.cached_media_count,")
            .replace("cached_direct_media_count,", "a.cached_direct_media_count,")
            .replace("sort_position,", "a.sort_position,")
            .replace("default_sort,", "a.default_sort,")
            .replace("default_order", "a.default_order")
    ))
    .bind(id)
    .fetch_all(&pool)
    .await
    .unwrap_or_default();
    let mut items: Vec<Value> = Vec::new();
    for a in &rows {
        items.push(album_list_json(&pool, a, None).await);
    }
    Json(items).into_response()
}

// ---------------- media-adjacent endpoints ----------------

async fn album_ordered_ids(
    pool: &PgPool,
    state: &Arc<AppState>,
    album_id: i32,
    params: &HashMap<String, String>,
) -> Vec<i32> {
    let album: Option<AlbumRow> = sqlx::query_as(&format!(
        "SELECT {} FROM blombooru_albums WHERE id = $1",
        crate::models::ALBUM_COLS
    ))
    .bind(album_id)
    .fetch_optional(pool)
    .await
    .ok()
    .flatten();
    let q = params.get("q").cloned().unwrap_or_default();
    let parsed = search::parse_query(&q);
    let sidebar: Option<Vec<String>> = params.get("rating").and_then(|r| {
        let list = search::parse_rating_filter(r);
        if parsed
            .meta
            .iter()
            .any(|t| t.key.as_deref() == Some("rating"))
            || list.is_empty()
            || list.len() >= 3
        {
            None
        } else {
            Some(list)
        }
    });
    let (where_sql, binds) = search::build_where(pool, &parsed, sidebar).await;
    let sort_provided = params.get("sort").map(|s| !s.is_empty()).unwrap_or(false);
    let sort_base = if sort_provided {
        params.get("sort").cloned().unwrap()
    } else if let Some(ds) = album.as_ref().and_then(|a| a.default_sort.clone()) {
        ds
    } else {
        let has_manual: bool = sqlx::query_scalar::<_, i64>(
            "SELECT COUNT(*) FROM blombooru_album_media WHERE album_id = $1 AND sort_position IS NOT NULL",
        )
        .bind(album_id)
        .fetch_one(pool)
        .await
        .unwrap_or(0)
            > 0;
        if has_manual {
            "manual".to_string()
        } else {
            state.settings.read().await.default_sort()
        }
    };
    let ascending = if sort_base == "manual" && !sort_provided {
        true
    } else if !sort_provided {
        album
            .as_ref()
            .and_then(|a| a.default_order.clone())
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
    let and_part = if where_sql.is_empty() {
        String::new()
    } else {
        format!("AND {}", where_sql)
    };
    let sql = format!(
        "SELECT m.id FROM blombooru_media m JOIN blombooru_album_media am ON am.media_id = m.id \
         WHERE am.album_id = {} {} ORDER BY {}",
        album_id, and_part, order_clause
    );
    bind_all!(sqlx::query_scalar(&sql), &binds)
        .fetch_all(pool)
        .await
        .unwrap_or_default()
}

async fn search_ordered_ids(
    pool: &PgPool,
    state: &Arc<AppState>,
    params: &HashMap<String, String>,
) -> Vec<i32> {
    let q = params.get("q").cloned().unwrap_or_default();
    let parsed = search::parse_query(&q);
    let sidebar: Option<Vec<String>> = params.get("rating").and_then(|r| {
        let list = search::parse_rating_filter(r);
        if parsed
            .meta
            .iter()
            .any(|t| t.key.as_deref() == Some("rating"))
            || list.is_empty()
            || list.len() >= 3
        {
            None
        } else {
            Some(list)
        }
    });
    let (where_sql, binds) = search::build_where(pool, &parsed, sidebar).await;
    let (sort_base, ascending) = match &parsed.order {
        Some((b, a)) => (b.clone(), *a),
        None => {
            let s = state.settings.read().await;
            (
                params
                    .get("sort")
                    .cloned()
                    .unwrap_or_else(|| s.default_sort()),
                params
                    .get("order")
                    .cloned()
                    .unwrap_or_else(|| s.default_order())
                    .eq_ignore_ascii_case("asc"),
            )
        }
    };
    let order_clause = search::media_order_clause(
        &sort_base,
        ascending,
        params.get("seed").map(|s| s.as_str()),
    );
    let where_part = if where_sql.is_empty() {
        String::new()
    } else {
        format!("WHERE {}", where_sql)
    };
    let sql = format!(
        "SELECT m.id FROM blombooru_media m {} ORDER BY {}",
        where_part, order_clause
    );
    bind_all!(sqlx::query_scalar(&sql), &binds)
        .fetch_all(pool)
        .await
        .unwrap_or_default()
}

pub async fn media_adjacent(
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
    let ids = if params.get("mode").map(|m| m == "album").unwrap_or(false) {
        match params.get("album_id").and_then(|v| v.parse::<i32>().ok()) {
            Some(aid) => album_ordered_ids(&pool, &state, aid, &params).await,
            None => Vec::new(),
        }
    } else {
        search_ordered_ids(&pool, &state, &params).await
    };
    let (prev_id, next_id) = match ids.iter().position(|x| *x == id) {
        Some(idx) => (
            if idx > 0 { Some(ids[idx - 1]) } else { None },
            if idx + 1 < ids.len() {
                Some(ids[idx + 1])
            } else {
                None
            },
        ),
        None => (None, None),
    };
    let (prev_hash, prev_rating) = adjacent_lookup(&pool, prev_id).await;
    let (next_hash, next_rating) = adjacent_lookup(&pool, next_id).await;
    Json(json!({
        "prev_id": prev_id, "prev_hash": prev_hash, "prev_rating": prev_rating,
        "next_id": next_id, "next_hash": next_hash, "next_rating": next_rating,
    }))
    .into_response()
}

async fn adjacent_lookup(pool: &PgPool, mid: Option<i32>) -> (Option<String>, Option<String>) {
    let Some(i) = mid else {
        return (None, None);
    };
    let row: Option<(Option<String>, String)> =
        sqlx::query_as("SELECT hash, rating::text FROM blombooru_media WHERE id = $1")
            .bind(i)
            .fetch_optional(pool)
            .await
            .ok()
            .flatten();
    match row {
        Some((h, r)) => (h, Some(r)),
        None => (None, None),
    }
}

pub async fn media_album_context(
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
    let Some(album_id) = params.get("album_id").and_then(|v| v.parse::<i32>().ok()) else {
        return err(StatusCode::BAD_REQUEST, "album_id is required");
    };
    if fetch_media_by_id(&pool, id).await.is_none() {
        return err(StatusCode::NOT_FOUND, "Media not found");
    }
    let album: Option<AlbumRow> = sqlx::query_as(&format!(
        "SELECT {} FROM blombooru_albums WHERE id = $1",
        crate::models::ALBUM_COLS
    ))
    .bind(album_id)
    .fetch_optional(&pool)
    .await
    .ok()
    .flatten();
    let Some(album) = album else {
        return err(StatusCode::NOT_FOUND, "Album not found");
    };
    let limit: i64 = params
        .get("limit")
        .and_then(|v| v.parse().ok())
        .unwrap_or(41)
        .clamp(1, 100);
    let ids = album_ordered_ids(&pool, &state, album_id, &params).await;
    let total = ids.len() as i64;
    let Some(idx) = ids.iter().position(|x| *x == id) else {
        return Json(json!({
            "album": {"id": album.id, "name": album.name},
            "position": Value::Null, "total": total, "start_index": 0,
            "has_prev_more": false, "has_next_more": false, "items": [],
        }))
        .into_response();
    };
    let (start, end) = if total <= limit {
        (0usize, ids.len())
    } else {
        let half = (limit / 2) as usize;
        let mut s = idx.saturating_sub(half);
        let mut e = s + limit as usize;
        if e > ids.len() {
            e = ids.len();
            s = e.saturating_sub(limit as usize);
        }
        (s, e)
    };
    let window_ids = &ids[start..end];
    let mut items: Vec<Value> = Vec::new();
    if !window_ids.is_empty() {
        let rows: Vec<MediaRow> = sqlx::query_as(&format!(
            "SELECT {} FROM blombooru_media m WHERE m.id = ANY($1)",
            MEDIA_COLS
        ))
        .bind(window_ids)
        .fetch_all(&pool)
        .await
        .unwrap_or_default();
        let by_id: HashMap<i32, MediaRow> = rows.into_iter().map(|r| (r.id, r)).collect();
        let tags_map = fetch_media_tags(&pool, window_ids).await;
        for wid in window_ids {
            if let Some(m) = by_id.get(wid) {
                items.push(media_to_json(m, tags_map.get(wid)));
            }
        }
    }
    Json(json!({
        "album": {"id": album.id, "name": album.name},
        "position": idx + 1,
        "total": total,
        "start_index": start,
        "has_prev_more": start > 0,
        "has_next_more": end < ids.len(),
        "items": items,
    }))
    .into_response()
}

pub async fn media_albums(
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
    if fetch_media_by_id(&pool, id).await.is_none() {
        return err(StatusCode::NOT_FOUND, "Media not found");
    }
    let rows: Vec<AlbumRow> = sqlx::query_as(&format!(
        "SELECT {} FROM blombooru_albums a JOIN blombooru_album_media am ON am.album_id = a.id \
         WHERE am.media_id = $1 ORDER BY a.name ASC, a.id ASC",
        crate::models::ALBUM_COLS
            .replace("id,", "a.id,")
            .replace("name,", "a.name,")
            .replace("created_at,", "a.created_at,")
            .replace("updated_at,", "a.updated_at,")
            .replace("last_modified,", "a.last_modified,")
            .replace(
                "cached_rating::text AS cached_rating,",
                "a.cached_rating::text AS cached_rating,"
            )
            .replace("cached_media_count,", "a.cached_media_count,")
            .replace("cached_direct_media_count,", "a.cached_direct_media_count,")
            .replace("sort_position,", "a.sort_position,")
            .replace("default_sort,", "a.default_sort,")
            .replace("default_order", "a.default_order")
    ))
    .bind(id)
    .fetch_all(&pool)
    .await
    .unwrap_or_default();
    let mut items: Vec<Value> = Vec::new();
    for a in &rows {
        let chain = album_parent_chain(&pool, a.id).await;
        let parent_path = if chain.is_empty() {
            None
        } else {
            Some(
                chain
                    .iter()
                    .map(|(_, n)| n.clone())
                    .collect::<Vec<_>>()
                    .join(" > "),
            )
        };
        items.push(album_list_json(&pool, a, parent_path).await);
    }
    Json(json!({"albums": items})).into_response()
}

pub async fn media_related(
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
    let limit: i64 = params
        .get("limit")
        .and_then(|v| v.parse().ok())
        .unwrap_or(12)
        .clamp(1, 100);
    let weights = state.settings.read().await.similarity_weights();
    let Some(target) = fetch_media_by_id(&pool, id).await else {
        return Json(json!({"items": [], "status": "ready"})).into_response();
    };
    #[derive(sqlx::FromRow)]
    struct TRow {
        tag_id: i32,
    }
    let target_tags: Vec<TRow> = sqlx::query_as(
        "SELECT mt.tag_id \
         FROM blombooru_media_tags mt \
         WHERE mt.media_id = $1",
    )
    .bind(id)
    .fetch_all(&pool)
    .await
    .unwrap_or_default();
    if target_tags.is_empty() {
        return Json(json!({"items": [], "status": "ready"})).into_response();
    }
    let total_media: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM blombooru_media")
        .fetch_one(&pool)
        .await
        .unwrap_or(0);
    let n = total_media as f64;
    let tag_ids: Vec<i32> = target_tags.iter().map(|t| t.tag_id).collect();

    // Excluded hierarchy: parent, siblings, children, self
    let mut excluded: HashSet<i32> = HashSet::new();
    excluded.insert(id);
    if let Some(pid) = target.parent_id {
        excluded.insert(pid);
        let sibs: Vec<i32> =
            sqlx::query_scalar("SELECT id FROM blombooru_media WHERE parent_id = $1")
                .bind(pid)
                .fetch_all(&pool)
                .await
                .unwrap_or_default();
        excluded.extend(sibs);
    }
    let children: Vec<i32> =
        sqlx::query_scalar("SELECT id FROM blombooru_media WHERE parent_id = $1")
            .bind(id)
            .fetch_all(&pool)
            .await
            .unwrap_or_default();
    excluded.extend(children);

    #[derive(sqlx::FromRow)]
    struct CandRow {
        media_id: i32,
        category: String,
        post_count: Option<i32>,
    }
    let cand_rows: Vec<CandRow> = sqlx::query_as(
        "SELECT mt.media_id, t.category::text AS category, t.post_count \
         FROM blombooru_media_tags mt JOIN blombooru_tags t ON t.id = mt.tag_id \
         WHERE mt.tag_id = ANY($1) AND mt.media_id <> $2",
    )
    .bind(&tag_ids)
    .bind(id)
    .fetch_all(&pool)
    .await
    .unwrap_or_default();

    let mut scores: HashMap<i32, f64> = HashMap::new();
    for r in &cand_rows {
        if excluded.contains(&r.media_id) {
            continue;
        }
        let w = weights.get(&r.category).copied().unwrap_or(1.0);
        let pc = r.post_count.unwrap_or(0) as f64;
        let idf = (1.0 + n / (1.0 + pc)).ln();
        *scores.entry(r.media_id).or_insert(0.0) += w * idf;
    }
    let mut ranked: Vec<(i32, f64)> = scores.into_iter().collect();
    ranked.sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap_or(std::cmp::Ordering::Equal));
    ranked.truncate((limit as usize * 4).max(limit as usize));
    if ranked.is_empty() {
        return Json(json!({"items": [], "status": "ready"})).into_response();
    }

    // Apply rating/q filters over candidates via the search builder.
    let q = params.get("q").cloned().unwrap_or_default();
    let parsed = search::parse_query(&q);
    let sidebar: Option<Vec<String>> = params.get("rating").and_then(|r| {
        let list = search::parse_rating_filter(r);
        if parsed
            .meta
            .iter()
            .any(|t| t.key.as_deref() == Some("rating"))
            || list.is_empty()
            || list.len() >= 3
        {
            None
        } else {
            Some(list)
        }
    });
    let (where_sql, mut binds) = search::build_where(&pool, &parsed, sidebar).await;
    binds.push(search::Bind::TextArray(
        ranked.iter().map(|(mid, _)| mid.to_string()).collect(),
    ));
    let ids_ph = binds.len();
    let and_part = if where_sql.is_empty() {
        format!("m.id::text = ANY(${})", ids_ph)
    } else {
        format!("m.id::text = ANY(${}) AND {}", ids_ph, where_sql)
    };
    // NOTE: build_where placeholders assumed $1-based; the ids bind is last, so
    // existing placeholders stay valid. id::text = ANY(text[]) works for i32 ids cast to text.
    let sql = format!(
        "SELECT {} FROM blombooru_media m WHERE {}",
        MEDIA_COLS, and_part
    );
    let rows: Vec<MediaRow> = match bind_all!(sqlx::query_as(&sql), &binds)
        .fetch_all(&pool)
        .await
    {
        Ok(r) => r,
        Err(e) => {
            tracing::error!("related fetch failed: {}", e);
            return err(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Failed to load related media",
            );
        }
    };
    let by_id: HashMap<i32, MediaRow> = rows.into_iter().map(|r| (r.id, r)).collect();
    let cand_ids: Vec<i32> = ranked.iter().map(|(mid, _)| *mid).collect();
    let tags_map = fetch_media_tags(&pool, &cand_ids).await;
    let mut items: Vec<Value> = Vec::new();
    let mut seen_groups: HashSet<i32> = HashSet::new();
    for (mid, _) in &ranked {
        if let Some(m) = by_id.get(mid) {
            let group = m.parent_id.unwrap_or(m.id);
            if !seen_groups.insert(group) {
                continue;
            }
            items.push(media_to_json(m, tags_map.get(mid)));
            if items.len() >= limit as usize {
                break;
            }
        }
    }
    Json(json!({"items": items, "status": "ready"})).into_response()
}

// ---------------- media metadata (basic) ----------------

pub(crate) fn parse_png_text_ordered(path: &std::path::Path) -> Vec<(String, String)> {
    use std::io::Read as _;
    let decompress_zlib = |data: &[u8]| -> Option<Vec<u8>> {
        let decoder = flate2::read::ZlibDecoder::new(data);
        let mut out = Vec::new();
        // Cap inflated size (1 MiB); oversized chunks are dropped,
        // matching this parser's fail-open per-chunk behaviour.
        match decoder.take(1_048_577).read_to_end(&mut out) {
            Ok(_) if out.len() <= 1_048_576 => Some(out),
            _ => None,
        }
    };
    let mut out = Vec::new();
    let Ok(mut f) = std::fs::File::open(path) else {
        return out;
    };
    // Check the 8-byte PNG signature before reading the rest: this parser is
    // also called for non-PNG files, and reading whole JXL/AVIF/PSD files just
    // to reject them spiked memory.
    let mut sig = [0u8; 8];
    if f.read_exact(&mut sig).is_err() || &sig != b"\x89PNG\r\n\x1a\n" {
        return out;
    }
    let mut data = Vec::new();
    if f.read_to_end(&mut data).is_err() {
        return out;
    }
    let mut pos = 0usize;
    while pos + 8 <= data.len() {
        let len =
            u32::from_be_bytes([data[pos], data[pos + 1], data[pos + 2], data[pos + 3]]) as usize;
        let ctype = &data[pos + 4..pos + 8];
        let start = pos + 8;
        let end = start.saturating_add(len).min(data.len());
        let chunk = &data[start..end];
        if ctype == b"tEXt" {
            if let Some(zero) = chunk.iter().position(|b| *b == 0) {
                let k = String::from_utf8_lossy(&chunk[..zero]).into_owned();
                let v = String::from_utf8_lossy(&chunk[zero + 1..]).into_owned();
                out.push((k, v));
            }
        } else if ctype == b"zTXt" {
            // keyword\0 compression_method compressed_text
            if let Some(zero) = chunk.iter().position(|b| *b == 0) {
                if chunk.len() > zero + 2 && chunk[zero + 1] == 0 {
                    if let Some(inflated) = decompress_zlib(&chunk[zero + 2..]) {
                        let k = String::from_utf8_lossy(&chunk[..zero]).into_owned();
                        let v = String::from_utf8_lossy(&inflated).into_owned();
                        out.push((k, v));
                    }
                }
            }
        } else if ctype == b"iTXt" && chunk.len() > 2 {
            // keyword\0 compression_flag compression_method lang\0 translated\0 text
            if let Some(zero) = chunk.iter().position(|b| *b == 0) {
                let k = String::from_utf8_lossy(&chunk[..zero]).into_owned();
                let rest = &chunk[zero + 1..];
                if rest.len() >= 2 {
                    let compressed = rest[0] == 1;
                    let mut p = 2usize;
                    let mut nulls = 0;
                    while p < rest.len() && nulls < 2 {
                        if rest[p] == 0 {
                            nulls += 1;
                        }
                        p += 1;
                    }
                    if nulls == 2 && p <= rest.len() {
                        let text = if compressed {
                            decompress_zlib(&rest[p..])
                                .map(|b| String::from_utf8_lossy(&b).into_owned())
                        } else {
                            Some(String::from_utf8_lossy(&rest[p..]).into_owned())
                        };
                        if let Some(v) = text {
                            out.push((k, v));
                        }
                    }
                }
            }
        }
        pos = end + 4; // skip CRC
        if ctype == b"IEND" {
            break;
        }
    }
    out
}

pub(crate) fn parse_png_text(path: &std::path::Path) -> HashMap<String, String> {
    parse_png_text_ordered(path).into_iter().collect()
}

pub async fn media_metadata(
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
    let path = base.join(media.path.replace('\\', "/"));
    if !path.exists() {
        return err(StatusCode::NOT_FOUND, "Media file not found");
    }
    let mut meta = json!({
        "file_size": media.file_size,
        "file_type": media.file_type,
        "mime_type": media.mime_type,
        "width": media.width,
        "height": media.height,
        "duration": media.duration,
    });
    if media.file_type == "image" || media.file_type == "gif" {
        let texts = parse_png_text(&path);
        if !texts.is_empty() {
            let obj: serde_json::Map<String, Value> =
                texts.iter().map(|(k, v)| (k.clone(), json!(v))).collect();
            meta["text_chunks"] = Value::Object(obj.clone());
            if let Some(p) = texts.get("parameters") {
                meta["parameters"] = json!(p);
            }
            if let Some(p) = texts.get("prompt") {
                meta["prompt"] = json!(p);
            }
        }
    }
    Json(meta).into_response()
}

// ---------------- tags suggested ----------------

pub async fn tags_suggested(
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
    let input_names: Vec<String> = params
        .get("tags")
        .map(|t| {
            t.split(',')
                .map(|s| s.trim().to_lowercase())
                .filter(|s| !s.is_empty())
                .collect()
        })
        .unwrap_or_default();
    if input_names.is_empty() {
        return Json(json!({"items": [], "status": "ready"})).into_response();
    }
    let limit: i64 = params
        .get("limit")
        .and_then(|v| v.parse().ok())
        .unwrap_or(20)
        .clamp(1, 50);
    let input_ids: Vec<i32> =
        sqlx::query_scalar("SELECT id FROM blombooru_tags WHERE lower(name) = ANY($1)")
            .bind(&input_names)
            .fetch_all(&pool)
            .await
            .unwrap_or_default();
    if input_ids.is_empty() {
        return Json(json!({"items": [], "status": "ready"})).into_response();
    }
    let input_media_count: i64 = sqlx::query_scalar(
        "SELECT COUNT(DISTINCT media_id) FROM blombooru_media_tags WHERE tag_id = ANY($1)",
    )
    .bind(&input_ids)
    .fetch_one(&pool)
    .await
    .unwrap_or(0);
    #[derive(sqlx::FromRow)]
    struct SRow {
        id: i32,
        name: String,
        category: String,
        post_count: Option<i32>,
        cooc: i64,
    }
    let cat_filter = params.get("category").filter(|s| !s.is_empty()).cloned();
    let mut binds: Vec<Bind> = vec![Bind::TextArray(
        input_ids.iter().map(|i| i.to_string()).collect(),
    )];
    // NOTE: input ids bound as text[] compared against int via cast in SQL below.
    let cat_clause = match &cat_filter {
        Some(cf) => {
            binds.push(Bind::Text(cf.to_lowercase()));
            format!(" AND t.category::text = ${}", binds.len())
        }
        None => String::new(),
    };
    binds.push(Bind::Int(limit));
    let limit_ph = binds.len();
    let sql = format!(
        "SELECT t.id, t.name, t.category::text AS category, t.post_count, COUNT(DISTINCT mt.media_id) AS cooc \
         FROM blombooru_tags t \
         JOIN blombooru_media_tags mt ON mt.tag_id = t.id \
         WHERE mt.media_id IN (SELECT media_id FROM blombooru_media_tags WHERE tag_id::text = ANY($1)) \
           AND t.id::text <> ALL($1){} \
         GROUP BY t.id ORDER BY cooc DESC LIMIT ${}",
        cat_clause, limit_ph
    );
    let rows: Vec<SRow> = match bind_all!(sqlx::query_as(&sql), &binds)
        .fetch_all(&pool)
        .await
    {
        Ok(r) => r,
        Err(e) => {
            tracing::error!("suggested tags failed: {}", e);
            return err(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Failed to load suggestions",
            );
        }
    };
    let items: Vec<Value> = rows
        .iter()
        .map(|t| {
            let denom = ((input_media_count.max(1) as f64)
                * (t.post_count.unwrap_or(1).max(1) as f64))
                .sqrt();
            let cos = if denom > 0.0 {
                (t.cooc as f64 / denom).min(1.0)
            } else {
                0.0
            };
            json!({
                "id": t.id, "name": t.name, "category": t.category,
                "post_count": t.post_count.unwrap_or(0), "cosine_similarity": cos,
            })
        })
        .collect();
    Json(json!({"items": items, "status": "ready"})).into_response()
}

// ---------------- admin: booru config ----------------

pub(crate) fn normalize_domain(domain: &str) -> String {
    let mut d = domain.trim().to_lowercase();
    if let Some(idx) = d.find("://") {
        d = d[idx + 3..].to_string();
    }
    if let Some(idx) = d.find(['/', '?', '#']) {
        d.truncate(idx);
    }
    d
}

pub async fn booru_config_list(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Query(params): Query<HashMap<String, String>>,
) -> Response {
    if let Err(r) = admin_strict_auth(&state, &headers, &params).await {
        return r;
    }
    let pool = match pool(&state).await {
        Ok(p) => p,
        Err(r) => return r,
    };
    #[derive(sqlx::FromRow)]
    struct CfgRow {
        domain: String,
        username: Option<String>,
        api_key: Option<String>,
        created_at: Option<chrono::DateTime<Utc>>,
        updated_at: Option<chrono::DateTime<Utc>>,
    }
    let rows: Vec<CfgRow> = sqlx::query_as(
        "SELECT domain, username, api_key, created_at, updated_at FROM blombooru_booru_config ORDER BY domain",
    )
    .fetch_all(&pool)
    .await
    .unwrap_or_default();
    Json(rows
        .iter()
        .map(|c| {
            json!({
                "domain": c.domain, "username": c.username,
                "created_at": c.created_at.map(|d| d.format("%Y-%m-%dT%H:%M:%S%.3f+00:00").to_string()),
                "updated_at": c.updated_at.map(|d| d.format("%Y-%m-%dT%H:%M:%S%.3f+00:00").to_string()),
                "has_api_key": c.api_key.as_deref().map(|k| !k.is_empty()).unwrap_or(false),
            })
        })
        .collect::<Vec<_>>())
    .into_response()
}

pub async fn booru_config_upsert(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Query(params): Query<HashMap<String, String>>,
    Json(payload): Json<Value>,
) -> Response {
    if let Err(r) = admin_strict_auth(&state, &headers, &params).await {
        return r;
    }
    let pool = match pool(&state).await {
        Ok(p) => p,
        Err(r) => return r,
    };
    let domain_raw = payload
        .get("domain")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let domain = normalize_domain(domain_raw);
    if domain.is_empty() {
        return err(
            StatusCode::BAD_REQUEST,
            "admin.settings.booru_config.error_domain_required",
        );
    }
    let username = payload.get("username").and_then(Value::as_str);
    let api_key = payload.get("api_key").and_then(Value::as_str);
    #[derive(sqlx::FromRow)]
    struct CfgRow {
        domain: String,
        username: Option<String>,
        api_key: Option<String>,
        created_at: Option<chrono::DateTime<Utc>>,
        updated_at: Option<chrono::DateTime<Utc>>,
    }
    let row: Result<CfgRow, sqlx::Error> = sqlx::query_as(
        "INSERT INTO blombooru_booru_config (domain, username, api_key) VALUES ($1,$2,$3) \
         ON CONFLICT (domain) DO UPDATE SET username = EXCLUDED.username, \
             api_key = COALESCE(EXCLUDED.api_key, blombooru_booru_config.api_key), updated_at = now() \
         RETURNING domain, username, api_key, created_at, updated_at",
    )
    .bind(&domain)
    .bind(username)
    .bind(api_key)
    .fetch_one(&pool)
    .await;
    match row {
        Ok(c) => Json(json!({
            "domain": c.domain, "username": c.username,
            "created_at": c.created_at.map(|d| d.format("%Y-%m-%dT%H:%M:%S%.3f+00:00").to_string()),
            "updated_at": c.updated_at.map(|d| d.format("%Y-%m-%dT%H:%M:%S%.3f+00:00").to_string()),
            "has_api_key": c.api_key.as_deref().map(|k| !k.is_empty()).unwrap_or(false),
        }))
        .into_response(),
        Err(e) => {
            tracing::error!("booru config upsert failed: {}", e);
            err(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Failed to save booru config",
            )
        }
    }
}

pub async fn booru_config_delete(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(domain): Path<String>,
    Query(params): Query<HashMap<String, String>>,
) -> Response {
    if let Err(r) = admin_strict_auth(&state, &headers, &params).await {
        return r;
    }
    let pool = match pool(&state).await {
        Ok(p) => p,
        Err(r) => return r,
    };
    let clean = normalize_domain(&domain);
    let res = sqlx::query("DELETE FROM blombooru_booru_config WHERE lower(domain) = $1")
        .bind(&clean)
        .execute(&pool)
        .await;
    match res {
        Ok(r) if r.rows_affected() > 0 => Json(json!({
            "status": "success",
            "message_key": "admin.settings.booru_config.delete_success",
            "message_args": {"domain": domain},
        }))
        .into_response(),
        Ok(_) => err(
            StatusCode::NOT_FOUND,
            "admin.settings.booru_config.error_not_found",
        ),
        Err(e) => {
            tracing::error!("booru config delete failed: {}", e);
            err(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Failed to delete booru config",
            )
        }
    }
}

pub async fn booru_test_proxy(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Query(params): Query<HashMap<String, String>>,
    Json(payload): Json<Value>,
) -> Response {
    if let Err(r) = admin_strict_auth(&state, &headers, &params).await {
        return r;
    }
    let proxy_url = payload
        .get("proxy_url")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_string();
    if proxy_url.is_empty() {
        return Json(json!({"success": false, "error": "Proxy URL cannot be empty"}))
            .into_response();
    }
    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(8))
        .proxy(match reqwest::Proxy::all(&proxy_url) {
            Ok(p) => p,
            Err(e) => {
                return Json(json!({"success": false, "error": e.to_string()})).into_response()
            }
        })
        .build();
    let client = match client {
        Ok(c) => c,
        Err(e) => return Json(json!({"success": false, "error": e.to_string()})).into_response(),
    };
    let resp = client
        .get("https://jsonip.com")
        .header("User-Agent", "Blombooru/1.0 (proxy-test)")
        .send()
        .await;
    match resp {
        Ok(r) => match r.error_for_status() {
            Ok(r) => {
                let ip = r
                    .json::<Value>()
                    .await
                    .ok()
                    .and_then(|v| v.get("ip").and_then(Value::as_str).map(str::to_string));
                let msg = match &ip {
                    Some(ip) => format!("Connected successfully (IP: {})", ip),
                    None => "Connected successfully".to_string(),
                };
                Json(json!({"success": true, "origin_ip": ip, "message": msg})).into_response()
            }
            Err(e) => Json(json!({"success": false, "error": e.to_string()})).into_response(),
        },
        Err(e) => Json(json!({"success": false, "error": e.to_string()})).into_response(),
    }
}

// ---------------- admin: tag implications list ----------------

pub async fn tag_implications_list(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Query(params): Query<HashMap<String, String>>,
) -> Response {
    if let Err(r) = admin_auth(&state, &headers, &params).await {
        return r;
    }
    let pool = match pool(&state).await {
        Ok(p) => p,
        Err(r) => return r,
    };
    // Orphan cleanup, as upstream does on list.
    let _ = sqlx::query(
        "DELETE FROM blombooru_tag_implications i \
         WHERE NOT EXISTS (SELECT 1 FROM blombooru_implication_targets t WHERE t.implication_id = i.id) \
           AND (i.target_tag_patterns IS NULL OR i.target_tag_patterns = '[]'::jsonb)",
    )
    .execute(&pool)
    .await;
    let _ = sqlx::query(
        "DELETE FROM blombooru_tag_implications i \
         WHERE NOT EXISTS (SELECT 1 FROM blombooru_implication_implied t WHERE t.implication_id = i.id)",
    )
    .execute(&pool)
    .await;

    let mut binds: Vec<Bind> = Vec::new();
    let mut clauses: Vec<String> = Vec::new();
    if let Some(tag) = params.get("tag").filter(|s| !s.trim().is_empty()) {
        let tag_l = tag.trim().to_lowercase();
        binds.push(Bind::Text(tag_l.clone()));
        let p = binds.len();
        clauses.push(format!(
            "(EXISTS (SELECT 1 FROM blombooru_implication_targets t JOIN blombooru_tags tg ON tg.id = t.tag_id WHERE t.implication_id = blombooru_tag_implications.id AND lower(tg.name) = ${}) \
              OR EXISTS (SELECT 1 FROM blombooru_implication_implied t JOIN blombooru_tags tg ON tg.id = t.tag_id WHERE t.implication_id = blombooru_tag_implications.id AND lower(tg.name) = ${}))",
            p, p
        ));
    }
    if let Some(search) = params.get("search").filter(|s| !s.trim().is_empty()) {
        let term = format!("%{}%", escape_like(&search.trim().to_lowercase()));
        binds.push(Bind::Text(term.clone()));
        let p = binds.len();
        clauses.push(format!(
            "(EXISTS (SELECT 1 FROM blombooru_implication_targets t JOIN blombooru_tags tg ON tg.id = t.tag_id WHERE t.implication_id = blombooru_tag_implications.id AND lower(tg.name) LIKE ${} ESCAPE '\\') \
              OR EXISTS (SELECT 1 FROM blombooru_implication_implied t JOIN blombooru_tags tg ON tg.id = t.tag_id WHERE t.implication_id = blombooru_tag_implications.id AND lower(tg.name) LIKE ${} ESCAPE '\\') \
              OR target_tag_patterns::text ILIKE ${} ESCAPE '\\')",
            p, p, p
        ));
    }
    let where_part = if clauses.is_empty() {
        String::new()
    } else {
        format!("WHERE {} ", clauses.join(" AND "))
    };
    let count_sql = format!(
        "SELECT COUNT(*) FROM blombooru_tag_implications {}",
        where_part
    );
    let total: i64 = bind_all!(sqlx::query_scalar(&count_sql), &binds)
        .fetch_one(&pool)
        .await
        .unwrap_or(0);

    let offset: i64 = params
        .get("offset")
        .and_then(|v| v.parse().ok())
        .unwrap_or(0)
        .max(0);
    let limit_opt: Option<i64> = params
        .get("limit")
        .and_then(|v| v.parse().ok())
        .filter(|n| *n > 0);
    binds.push(Bind::Int(offset));
    let off_ph = binds.len();
    let limit_clause = match limit_opt {
        Some(l) => {
            binds.push(Bind::Int(l));
            format!("LIMIT ${} ", binds.len())
        }
        None => String::new(),
    };
    let sql = format!(
        "SELECT id, target_tag_patterns FROM blombooru_tag_implications {}ORDER BY id DESC {}OFFSET ${}",
        where_part, limit_clause, off_ph
    );
    let rows: Vec<(i32, Option<Value>)> = match bind_all!(sqlx::query_as(&sql), &binds)
        .fetch_all(&pool)
        .await
    {
        Ok(r) => r,
        Err(e) => {
            tracing::error!("implications list failed: {}", e);
            return err(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Failed to load implications",
            );
        }
    };
    let ids: Vec<i32> = rows.iter().map(|r| r.0).collect();
    let fetch_refs = |is_target: bool| {
        let pool_c = pool.clone();
        let ids_c = ids.clone();
        async move {
            let table = if is_target {
                "blombooru_implication_targets"
            } else {
                "blombooru_implication_implied"
            };
            let sql = format!(
                "SELECT t.implication_id, tg.id, tg.name, tg.category::text, tg.rating::text \
                 FROM {} t JOIN blombooru_tags tg ON tg.id = t.tag_id WHERE t.implication_id = ANY($1)",
                table
            );
            let r: Vec<(i32, i32, String, String, Option<String>)> = sqlx::query_as(&sql)
                .bind(&ids_c)
                .fetch_all(&pool_c)
                .await
                .unwrap_or_default();
            let mut map: HashMap<i32, Vec<Value>> = HashMap::new();
            for (imp_id, tid, name, cat, rating) in r {
                map.entry(imp_id).or_default().push(json!({
                    "id": tid, "name": name, "category": cat,
                    "rating": rating.unwrap_or_else(|| "none".into()),
                }));
            }
            map
        }
    };
    let targets = fetch_refs(true).await;
    let implieds = fetch_refs(false).await;
    let items: Vec<Value> = rows
        .iter()
        .map(|(imp_id, patterns)| {
            json!({
                "id": imp_id,
                "target_tags": targets.get(imp_id).cloned().unwrap_or_default(),
                "target_tag_patterns": patterns.clone().unwrap_or_else(|| json!([])),
                "implied_tags": implieds.get(imp_id).cloned().unwrap_or_default(),
            })
        })
        .collect();
    let mut resp = Json(items).into_response();
    resp.headers_mut()
        .insert("X-Total-Count", total.to_string().parse().unwrap());
    resp
}

// ---------------- admin: stats ----------------

pub async fn admin_media_stats(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Query(params): Query<HashMap<String, String>>,
) -> Response {
    if let Err(r) = admin_strict_auth(&state, &headers, &params).await {
        return r;
    }
    let pool = match pool(&state).await {
        Ok(p) => p,
        Err(r) => return r,
    };
    let count = |sql: &'static str| {
        let pool = pool.clone();
        async move {
            sqlx::query_scalar::<_, i64>(sql)
                .fetch_one(&pool)
                .await
                .unwrap_or(0)
        }
    };
    let total = count("SELECT COUNT(*) FROM blombooru_media").await;
    let images =
        count("SELECT COUNT(*) FROM blombooru_media WHERE file_type::text = 'image'").await;
    let gifs = count("SELECT COUNT(*) FROM blombooru_media WHERE file_type::text = 'gif'").await;
    let videos =
        count("SELECT COUNT(*) FROM blombooru_media WHERE file_type::text = 'video'").await;
    Json(json!({"total_media": total, "total_images": images, "total_gifs": gifs, "total_videos": videos})).into_response()
}

pub async fn admin_tag_stats(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Query(params): Query<HashMap<String, String>>,
) -> Response {
    if let Err(r) = admin_strict_auth(&state, &headers, &params).await {
        return r;
    }
    let pool = match pool(&state).await {
        Ok(p) => p,
        Err(r) => return r,
    };
    let total_tags: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM blombooru_tags")
        .fetch_one(&pool)
        .await
        .unwrap_or(0);
    let total_aliases: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM blombooru_tag_aliases")
        .fetch_one(&pool)
        .await
        .unwrap_or(0);
    let total_implications: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM blombooru_tag_implications")
            .fetch_one(&pool)
            .await
            .unwrap_or(0);
    Json(json!({"total_tags": total_tags, "total_aliases": total_aliases, "total_implications": total_implications})).into_response()
}

pub async fn admin_stats(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Query(params): Query<HashMap<String, String>>,
) -> Response {
    if let Err(r) = admin_strict_auth(&state, &headers, &params).await {
        return r;
    }
    let pool = match pool(&state).await {
        Ok(p) => p,
        Err(r) => return r,
    };
    let cnt = |sql: &'static str| {
        let pool = pool.clone();
        async move {
            sqlx::query_scalar::<_, i64>(sql)
                .fetch_one(&pool)
                .await
                .unwrap_or(0)
        }
    };
    let total_media = cnt("SELECT COUNT(*) FROM blombooru_media").await;
    let by_type = json!({
        "image": cnt("SELECT COUNT(*) FROM blombooru_media WHERE file_type::text = 'image'").await,
        "gif": cnt("SELECT COUNT(*) FROM blombooru_media WHERE file_type::text = 'gif'").await,
        "video": cnt("SELECT COUNT(*) FROM blombooru_media WHERE file_type::text = 'video'").await,
    });
    let by_rating = json!({
        "safe": cnt("SELECT COUNT(*) FROM blombooru_media WHERE rating::text = 'safe'").await,
        "questionable": cnt("SELECT COUNT(*) FROM blombooru_media WHERE rating::text = 'questionable'").await,
        "explicit": cnt("SELECT COUNT(*) FROM blombooru_media WHERE rating::text = 'explicit'").await,
    });
    // Upload trends: last 30 days by date(uploaded_at)
    let trend_rows: Vec<(String, i64)> = sqlx::query_as(
        "SELECT to_char(uploaded_at, 'YYYY-MM-DD') AS d, COUNT(*) FROM blombooru_media \
         WHERE uploaded_at >= CURRENT_DATE - INTERVAL '29 days' GROUP BY d ORDER BY d",
    )
    .fetch_all(&pool)
    .await
    .unwrap_or_default();
    let by_date: HashMap<String, i64> = trend_rows.into_iter().collect();
    let today = chrono::Utc::now().date_naive();
    let upload_trends: Vec<Value> = (0..30)
        .map(|i| {
            let d = today - chrono::Duration::days(29 - i);
            let key = d.format("%Y-%m-%d").to_string();
            json!({"date": key, "count": by_date.get(&key).copied().unwrap_or(0)})
        })
        .collect();
    let total_tags = cnt("SELECT COUNT(*) FROM blombooru_tags").await;
    let total_aliases = cnt("SELECT COUNT(*) FROM blombooru_tag_aliases").await;
    #[derive(sqlx::FromRow)]
    struct TopTag {
        name: String,
        post_count: Option<i32>,
        category: String,
    }
    let top_tags: Vec<TopTag> =
        sqlx::query_as("SELECT name, post_count, category::text AS category FROM blombooru_tags ORDER BY post_count DESC NULLS LAST LIMIT 10")
            .fetch_all(&pool)
            .await
            .unwrap_or_default();
    let top_tags_data: Vec<Value> = top_tags
        .iter()
        .map(
            |t| json!({"name": t.name, "count": t.post_count.unwrap_or(0), "category": t.category}),
        )
        .collect();
    let mut top_by_cat = json!({});
    for cat in ["general", "artist", "character", "copyright", "meta"] {
        let rows: Vec<(String, Option<i32>)> =
            sqlx::query_as("SELECT name, post_count FROM blombooru_tags WHERE category::text = $1 ORDER BY post_count DESC NULLS LAST LIMIT 10")
                .bind(cat)
                .fetch_all(&pool)
                .await
                .unwrap_or_default();
        top_by_cat[cat] = json!(rows
            .iter()
            .map(|(n, c)| json!({"name": n, "count": c.unwrap_or(0)}))
            .collect::<Vec<_>>());
    }
    let cat_rows: Vec<(String, i64)> = sqlx::query_as(
        "SELECT category::text, COUNT(*) FROM blombooru_tags GROUP BY category::text",
    )
    .fetch_all(&pool)
    .await
    .unwrap_or_default();
    let by_category: serde_json::Map<String, Value> = cat_rows
        .iter()
        .map(|(c, n)| (c.clone(), json!(n)))
        .collect();
    let total_albums = cnt("SELECT COUNT(*) FROM blombooru_albums").await;
    let size_rows: Vec<i64> = sqlx::query_scalar("SELECT cached_media_count FROM blombooru_albums")
        .fetch_all(&pool)
        .await
        .unwrap_or_default();
    let mut dist = json!({"0": 0, "1-10": 0, "11-50": 0, "51-100": 0, "100+": 0});
    for c in size_rows {
        let key = if c == 0 {
            "0"
        } else if c <= 10 {
            "1-10"
        } else if c <= 50 {
            "11-50"
        } else if c <= 100 {
            "51-100"
        } else {
            "100+"
        };
        dist[key] = json!(dist[key].as_i64().unwrap_or(0) + 1);
    }
    let (total_storage, avg_size): (Option<i64>, Option<f64>) =
        sqlx::query_as("SELECT COALESCE(SUM(file_size),0), AVG(file_size) FROM blombooru_media")
            .fetch_one(&pool)
            .await
            .unwrap_or((Some(0), None));
    let total_parents = cnt("SELECT COUNT(*) FROM blombooru_media m WHERE EXISTS (SELECT 1 FROM blombooru_media c WHERE c.parent_id = m.id)").await;
    let total_children =
        cnt("SELECT COUNT(*) FROM blombooru_media WHERE parent_id IS NOT NULL").await;
    Json(json!({
        "media": {
            "total": total_media,
            "by_type": by_type,
            "by_rating": by_rating,
            "relationships": {"total_parents": total_parents, "total_children": total_children},
        },
        "upload_trends": upload_trends,
        "tags": {
            "total": total_tags,
            "total_aliases": total_aliases,
            "total_with_aliases": total_tags + total_aliases,
            "top_tags": top_tags_data,
            "top_tags_by_category": top_by_cat,
            "by_category": by_category,
        },
        "albums": {"total": total_albums, "size_distribution": dist},
        "storage": {"total_bytes": total_storage.unwrap_or(0), "avg_file_size_bytes": avg_size.unwrap_or(0.0) as i64},
    }))
    .into_response()
}

// ---------------- admin: themes / languages / translations / keybindings / api-keys ----------------

pub async fn admin_themes(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Query(params): Query<HashMap<String, String>>,
) -> Response {
    if let Err(r) = check_read_access(&state, &headers, &params).await {
        return r;
    }
    let (current, custom) = {
        let s = state.settings.read().await;
        let path = s.data_dir().join("custom_themes.json");
        let meta: Value = std::fs::read_to_string(&path)
            .ok()
            .and_then(|t| serde_json::from_str(&t).ok())
            .unwrap_or_else(|| json!({}));
        (s.current_theme_id(), meta)
    };
    let mut themes: Vec<Value> = pages::builtin_theme_dicts();
    if let Some(obj) = custom.as_object() {
        for (tid, meta) in obj {
            let css = state
                .settings
                .read()
                .await
                .data_dir()
                .join("custom_themes")
                .join(format!("{}.css", tid));
            if !css.exists() {
                continue;
            }
            themes.push(json!({
                "id": tid,
                "name": meta.get("name").and_then(Value::as_str).unwrap_or(tid),
                "css_path": format!("/data/themes/{}.css", tid),
                "is_dark": meta.get("is_dark").and_then(Value::as_bool).unwrap_or(true),
                "primary_color": meta.get("primary_color").and_then(Value::as_str).unwrap_or("#3b82f6"),
                "background_color": meta.get("background_color").and_then(Value::as_str).unwrap_or("#0f172a"),
                "is_custom": true,
            }));
        }
    }
    Json(json!({"themes": themes, "current_theme": current})).into_response()
}

pub async fn admin_builtin_themes(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Query(params): Query<HashMap<String, String>>,
) -> Response {
    if let Err(r) = admin_strict_auth(&state, &headers, &params).await {
        return r;
    }
    Json(json!({"themes": pages::builtin_theme_dicts()})).into_response()
}

pub async fn admin_custom_themes(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Query(params): Query<HashMap<String, String>>,
) -> Response {
    if let Err(r) = admin_strict_auth(&state, &headers, &params).await {
        return r;
    }
    let (current, meta) = {
        let s = state.settings.read().await;
        let path = s.data_dir().join("custom_themes.json");
        let m: Value = std::fs::read_to_string(&path)
            .ok()
            .and_then(|t| serde_json::from_str(&t).ok())
            .unwrap_or_else(|| json!({}));
        (s.current_theme_id(), m)
    };
    let mut themes: Vec<Value> = Vec::new();
    if let Some(obj) = meta.as_object() {
        for (tid, m) in obj {
            let mut entry = m.as_object().cloned().unwrap_or_default();
            entry.insert("id".into(), json!(tid));
            entry.insert("is_active".into(), json!(*tid == current));
            themes.push(Value::Object(entry));
        }
    }
    Json(json!({"themes": themes})).into_response()
}

pub async fn admin_languages(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Query(params): Query<HashMap<String, String>>,
) -> Response {
    if let Err(r) = check_read_access(&state, &headers, &params).await {
        return r;
    }
    let current = state.settings.read().await.current_language();
    Json(json!({
        "languages": [
            {"id": "en", "name": "English", "native_name": "English"},
            {"id": "sv", "name": "Swedish", "native_name": "Svenska"},
            {"id": "ru", "name": "Russian", "native_name": "Русский"},
            {"id": "zh-cn", "name": "Chinese (Simplified)", "native_name": "中文（简体）"},
        ],
        "current_language": current,
    }))
    .into_response()
}

pub async fn admin_translations(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Query(params): Query<HashMap<String, String>>,
) -> Response {
    if let Err(r) = check_read_access(&state, &headers, &params).await {
        return r;
    }
    let lang = match params.get("lang") {
        Some(l) => l.clone(),
        None => state.settings.read().await.current_language(),
    };
    let web_dir = state.web_dir.clone();
    Json(pages::translations_for(&web_dir, &lang)).into_response()
}

const KEYBINDING_ACTIONS: &[(&str, &str, &str, &str, &str)] = &[
    (
        "media_nav_prev",
        "media_viewer",
        "admin.keybindings.actions.media_nav_prev",
        "ArrowLeft",
        "ArrowLeft",
    ),
    (
        "media_nav_next",
        "media_viewer",
        "admin.keybindings.actions.media_nav_next",
        "ArrowRight",
        "ArrowRight",
    ),
    (
        "media_fullscreen",
        "media_viewer",
        "admin.keybindings.actions.media_fullscreen",
        "KeyF",
        "f",
    ),
    (
        "fullscreen_zoom_in",
        "fullscreen_viewer",
        "admin.keybindings.actions.fullscreen_zoom_in",
        "KeyG",
        "g",
    ),
    (
        "fullscreen_zoom_out",
        "fullscreen_viewer",
        "admin.keybindings.actions.fullscreen_zoom_out",
        "KeyH",
        "h",
    ),
    (
        "fullscreen_move_up",
        "fullscreen_viewer",
        "admin.keybindings.actions.fullscreen_move_up",
        "ArrowUp",
        "ArrowUp",
    ),
    (
        "fullscreen_move_down",
        "fullscreen_viewer",
        "admin.keybindings.actions.fullscreen_move_down",
        "ArrowDown",
        "ArrowDown",
    ),
    (
        "fullscreen_move_left",
        "fullscreen_viewer",
        "admin.keybindings.actions.fullscreen_move_left",
        "ArrowLeft",
        "ArrowLeft",
    ),
    (
        "fullscreen_move_right",
        "fullscreen_viewer",
        "admin.keybindings.actions.fullscreen_move_right",
        "ArrowRight",
        "ArrowRight",
    ),
    (
        "gallery_nav_up",
        "gallery_nav",
        "admin.keybindings.actions.gallery_nav_up",
        "ArrowUp",
        "ArrowUp",
    ),
    (
        "gallery_nav_down",
        "gallery_nav",
        "admin.keybindings.actions.gallery_nav_down",
        "ArrowDown",
        "ArrowDown",
    ),
    (
        "gallery_nav_left",
        "gallery_nav",
        "admin.keybindings.actions.gallery_nav_left",
        "ArrowLeft",
        "ArrowLeft",
    ),
    (
        "gallery_nav_right",
        "gallery_nav",
        "admin.keybindings.actions.gallery_nav_right",
        "ArrowRight",
        "ArrowRight",
    ),
    (
        "tag_suggestion_prev",
        "tag_autocomplete",
        "admin.keybindings.actions.tag_suggestion_prev",
        "ArrowUp",
        "ArrowUp",
    ),
    (
        "tag_suggestion_next",
        "tag_autocomplete",
        "admin.keybindings.actions.tag_suggestion_next",
        "ArrowDown",
        "ArrowDown",
    ),
];

fn merged_keybindings(saved: &Value) -> Value {
    let mut out = serde_json::Map::new();
    for (id, _ctx, _label, dcode, dkey) in KEYBINDING_ACTIONS {
        let spec = saved
            .get(*id)
            .and_then(Value::as_object)
            .filter(|o| o.contains_key("code"));
        match spec {
            Some(spec) => {
                let code = spec.get("code").and_then(Value::as_str).unwrap_or(dcode);
                let key = spec.get("key").and_then(Value::as_str).unwrap_or(code);
                out.insert(id.to_string(), json!({"code": code, "key": key}));
            }
            None => {
                out.insert(id.to_string(), json!({"code": dcode, "key": dkey}));
            }
        }
    }
    Value::Object(out)
}

pub async fn admin_keybindings_get(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Query(params): Query<HashMap<String, String>>,
) -> Response {
    if let Err(r) = admin_strict_auth(&state, &headers, &params).await {
        return r;
    }
    let saved = state.settings.read().await.keybindings();
    let actions: Vec<Value> = KEYBINDING_ACTIONS
        .iter()
        .map(|(id, ctx, label, dcode, dkey)| {
            json!({"id": id, "context": ctx, "label_key": label, "default": {"code": dcode, "key": dkey}})
        })
        .collect();
    Json(json!({"actions": actions, "bindings": merged_keybindings(&saved)})).into_response()
}

pub async fn admin_keybindings_put(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Query(params): Query<HashMap<String, String>>,
    Json(payload): Json<Value>,
) -> Response {
    if let Err(r) = admin_strict_auth(&state, &headers, &params).await {
        return r;
    }
    let updates = payload
        .get("bindings")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let mut saved = state
        .settings
        .read()
        .await
        .merged()
        .get("keybindings")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    // candidate = merged defaults + saved + updates, for conflict checks
    let mut candidate = merged_keybindings(&Value::Object(saved.clone()));
    const DISALLOWED: &[&str] = &[
        "Tab",
        "Enter",
        "NumpadEnter",
        "Escape",
        "CapsLock",
        "ContextMenu",
    ];
    for (action_id, spec) in &updates {
        let Some((_, ctx, _, _, _)) = KEYBINDING_ACTIONS
            .iter()
            .find(|(id, _, _, _, _)| *id == action_id.as_str())
        else {
            return err(
                StatusCode::UNPROCESSABLE_ENTITY,
                &format!("Unknown action: '{}'", action_id),
            );
        };
        let code = spec.get("code").and_then(Value::as_str).unwrap_or("");
        if code.is_empty() {
            return err(
                StatusCode::UNPROCESSABLE_ENTITY,
                "Binding must include a 'code' field.",
            );
        }
        if DISALLOWED.contains(&code) {
            return err(
                StatusCode::UNPROCESSABLE_ENTITY,
                &format!("disallowed:{}", code),
            );
        }
        candidate[action_id] = spec.clone();
        let cand_entries: Vec<(String, Value)> = candidate
            .as_object()
            .map(|o| o.iter().map(|(k, v)| (k.clone(), v.clone())).collect())
            .unwrap_or_default();
        for (other_id, other) in &cand_entries {
            if other_id == action_id {
                continue;
            }
            let Some((_, octx, _, _, _)) = KEYBINDING_ACTIONS
                .iter()
                .find(|(id, _, _, _, _)| *id == other_id.as_str())
            else {
                continue;
            };
            if octx != ctx {
                continue;
            }
            if other.get("code").and_then(Value::as_str) == Some(code) {
                return (StatusCode::CONFLICT, Json(json!({"detail": {"error": "conflict", "action": action_id, "conflicts_with": other_id}}))).into_response();
            }
        }
    }
    for (action_id, spec) in &updates {
        let code = spec.get("code").and_then(Value::as_str).unwrap_or("");
        let key = spec.get("key").and_then(Value::as_str).unwrap_or(code);
        saved.insert(action_id.clone(), json!({"code": code, "key": key}));
    }
    let merged = merged_keybindings(&Value::Object(saved.clone()));
    state
        .settings
        .write()
        .await
        .save_settings(json!({"keybindings": Value::Object(saved)}));
    Json(json!({"bindings": merged})).into_response()
}

pub async fn admin_keybindings_reset(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Query(params): Query<HashMap<String, String>>,
    Json(payload): Json<Value>,
) -> Response {
    if let Err(r) = admin_strict_auth(&state, &headers, &params).await {
        return r;
    }
    let mut saved = state
        .settings
        .read()
        .await
        .merged()
        .get("keybindings")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    match payload.get("action_id").and_then(Value::as_str) {
        Some(action_id) => {
            saved.remove(action_id);
        }
        None => {
            saved = serde_json::Map::new();
        }
    }
    let merged = merged_keybindings(&Value::Object(saved.clone()));
    state
        .settings
        .write()
        .await
        .save_settings(json!({"keybindings": Value::Object(saved)}));
    Json(json!({"bindings": merged})).into_response()
}

pub async fn admin_api_keys_list(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Query(params): Query<HashMap<String, String>>,
) -> Response {
    if let Err(r) = admin_strict_auth(&state, &headers, &params).await {
        return r;
    }
    let pool = match pool(&state).await {
        Ok(p) => p,
        Err(r) => return r,
    };
    #[derive(sqlx::FromRow)]
    struct KeyRow {
        id: i32,
        key_prefix: String,
        name: Option<String>,
        permission: String,
        created_at: Option<chrono::DateTime<Utc>>,
        last_used_at: Option<chrono::DateTime<Utc>>,
        is_active: Option<bool>,
    }
    let rows: Vec<KeyRow> = sqlx::query_as(
        "SELECT id, key_prefix, name, permission, created_at, last_used_at, is_active \
         FROM blombooru_api_keys WHERE is_active = TRUE ORDER BY created_at DESC",
    )
    .fetch_all(&pool)
    .await
    .unwrap_or_default();
    Json(rows
        .iter()
        .map(|k| {
            json!({
                "id": k.id, "key_prefix": k.key_prefix, "name": k.name,
                "permission": k.permission,
                "created_at": k.created_at.map(|d| d.format("%Y-%m-%dT%H:%M:%S%.3f+00:00").to_string()),
                "last_used_at": k.last_used_at.map(|d| d.format("%Y-%m-%dT%H:%M:%S%.3f+00:00").to_string()),
                "is_active": k.is_active.unwrap_or(true),
            })
        })
        .collect::<Vec<_>>())
    .into_response()
}

pub async fn admin_api_keys_create(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Query(params): Query<HashMap<String, String>>,
    Json(payload): Json<Value>,
) -> Response {
    let username = match admin_strict_auth(&state, &headers, &params).await {
        Ok(u) => u,
        Err(r) => return r,
    };
    let pool = match pool(&state).await {
        Ok(p) => p,
        Err(r) => return r,
    };
    let user_id: Option<(i32,)> =
        sqlx::query_as("SELECT id FROM blombooru_users WHERE username = $1")
            .bind(&username)
            .fetch_optional(&pool)
            .await
            .ok()
            .flatten();
    let Some((user_id,)) = user_id else {
        return err(StatusCode::UNAUTHORIZED, "Not authenticated");
    };
    let name = payload
        .get("name")
        .and_then(Value::as_str)
        .map(|s| s.to_string());
    let permission_raw = payload
        .get("permission")
        .and_then(Value::as_str)
        .unwrap_or("read")
        .to_string();
    let permission = if ["read", "write", "admin"].contains(&permission_raw.as_str()) {
        permission_raw
    } else {
        "read".to_string()
    };
    let raw_key = auth::generate_api_key();
    let hash = auth::hash_api_key(&raw_key);
    let prefix: String = raw_key.chars().take(12).collect();
    #[derive(sqlx::FromRow)]
    struct CreatedRow {
        id: i32,
        created_at: Option<chrono::DateTime<Utc>>,
    }
    let row: Result<CreatedRow, sqlx::Error> = sqlx::query_as(
        "INSERT INTO blombooru_api_keys (key_hash, key_prefix, name, user_id, permission) VALUES ($1,$2,$3,$4,$5) RETURNING id, created_at",
    )
    .bind(&hash)
    .bind(&prefix)
    .bind(&name)
    .bind(user_id)
    .bind(&permission)
    .fetch_one(&pool)
    .await;
    match row {
        Ok(r) => Json(json!({
            "id": r.id, "key": raw_key, "key_prefix": prefix, "name": name,
            "permission": permission,
            "created_at": r.created_at.map(|d| d.format("%Y-%m-%dT%H:%M:%S%.3f+00:00").to_string()),
        }))
        .into_response(),
        Err(e) => {
            tracing::error!("api key create failed: {}", e);
            err(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Failed to create API key",
            )
        }
    }
}

pub async fn admin_api_keys_patch(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(id): Path<i32>,
    Query(params): Query<HashMap<String, String>>,
    Json(payload): Json<Value>,
) -> Response {
    if let Err(r) = admin_strict_auth(&state, &headers, &params).await {
        return r;
    }
    let pool = match pool(&state).await {
        Ok(p) => p,
        Err(r) => return r,
    };
    let exists: Option<(i32,)> =
        sqlx::query_as("SELECT id FROM blombooru_api_keys WHERE id = $1 AND is_active = TRUE")
            .bind(id)
            .fetch_optional(&pool)
            .await
            .ok()
            .flatten();
    if exists.is_none() {
        return err(StatusCode::NOT_FOUND, "API key not found");
    }
    if payload
        .as_object()
        .map(|o| o.contains_key("name"))
        .unwrap_or(false)
    {
        let v = payload
            .get("name")
            .and_then(Value::as_str)
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
        let _ = sqlx::query("UPDATE blombooru_api_keys SET name = $1 WHERE id = $2")
            .bind(v)
            .bind(id)
            .execute(&pool)
            .await;
    }
    if let Some(perm) = payload.get("permission").and_then(Value::as_str) {
        if ["read", "write", "admin"].contains(&perm) {
            let _ = sqlx::query("UPDATE blombooru_api_keys SET permission = $1 WHERE id = $2")
                .bind(perm)
                .bind(id)
                .execute(&pool)
                .await;
        }
    }
    #[derive(sqlx::FromRow)]
    struct KeyRow {
        id: i32,
        key_prefix: String,
        name: Option<String>,
        permission: String,
        created_at: Option<chrono::DateTime<Utc>>,
        last_used_at: Option<chrono::DateTime<Utc>>,
        is_active: Option<bool>,
    }
    let row: Option<KeyRow> = sqlx::query_as(
        "SELECT id, key_prefix, name, permission, created_at, last_used_at, is_active FROM blombooru_api_keys WHERE id = $1",
    )
    .bind(id)
    .fetch_optional(&pool)
    .await
    .ok()
    .flatten();
    match row {
        Some(k) => Json(json!({
            "id": k.id, "key_prefix": k.key_prefix, "name": k.name, "permission": k.permission,
            "created_at": k.created_at.map(|d| d.format("%Y-%m-%dT%H:%M:%S%.3f+00:00").to_string()),
            "last_used_at": k.last_used_at.map(|d| d.format("%Y-%m-%dT%H:%M:%S%.3f+00:00").to_string()),
            "is_active": k.is_active.unwrap_or(true),
        }))
        .into_response(),
        None => err(StatusCode::NOT_FOUND, "API key not found"),
    }
}

pub async fn admin_api_keys_delete(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(id): Path<i32>,
    Query(params): Query<HashMap<String, String>>,
) -> Response {
    if let Err(r) = admin_strict_auth(&state, &headers, &params).await {
        return r;
    }
    let pool = match pool(&state).await {
        Ok(p) => p,
        Err(r) => return r,
    };
    let row: Option<(Option<bool>,)> =
        sqlx::query_as("SELECT is_active FROM blombooru_api_keys WHERE id = $1")
            .bind(id)
            .fetch_optional(&pool)
            .await
            .ok()
            .flatten();
    let Some((active,)) = row else {
        return err(StatusCode::NOT_FOUND, "API key not found");
    };
    if active == Some(false) {
        return err(StatusCode::BAD_REQUEST, "API key is already revoked");
    }
    let _ = sqlx::query("UPDATE blombooru_api_keys SET is_active = FALSE WHERE id = $1")
        .bind(id)
        .execute(&pool)
        .await;
    Json(json!({"message_key": "notifications.admin.api_key_revoked"})).into_response()
}

// ---------------- admin: maintenance / near-duplicates / cache / ai settings / custom background ----------------

fn idle_job(extra: Value) -> Value {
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

fn backfill_idle() -> Value {
    json!({
        "running": false, "total": 0, "processed": 0, "hashed": 0, "failed": 0,
        "current_file": null, "error": null, "started_at": null, "finished_at": null,
    })
}

fn transcode_idle() -> Value {
    json!({
        "running": false, "current": 0, "total": 0, "transcoded": 0,
        "already_transcoded": 0, "skipped": 0, "failed": 0,
        "current_file": null, "error": null,
    })
}

fn maintenance_jobs() -> serde_json::Map<String, Value> {
    let mut jobs = serde_json::Map::new();
    jobs.insert(
        "generate_missing_thumbnails".into(),
        idle_job(json!({"orphans_deleted": 0, "generated": 0, "failed": 0, "skipped": 0})),
    );
    jobs.insert(
        "regenerate_all_thumbnails".into(),
        idle_job(json!({"deleted": 0, "generated": 0, "failed": 0})),
    );
    jobs.insert(
        "relink_media".into(),
        idle_job(json!({"relinked": 0, "unresolved": 0})),
    );
    jobs.insert("apply_aliases".into(), idle_job(json!({})));
    jobs.insert("apply_implications".into(), idle_job(json!({})));
    jobs.insert(
        "backfill_implied_tags".into(),
        idle_job(json!({"updated_media": 0, "updated_tags": 0})),
    );
    jobs.insert("apply_tag_ratings".into(), idle_job(json!({})));
    jobs.insert("recalculate_album_metrics".into(), idle_job(json!({})));
    jobs.insert("prune_albums".into(), idle_job(json!({})));
    jobs
}

pub async fn maintenance_status_all(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Query(params): Query<HashMap<String, String>>,
) -> Response {
    if let Err(r) = admin_strict_auth(&state, &headers, &params).await {
        return r;
    }
    let mut jobs = maintenance_jobs();
    jobs.insert("transcode_media".into(), transcode_idle());
    jobs.insert("near_duplicate_backfill".into(), backfill_idle());
    // Real in-process job state (maintenance.rs) overrides the idle stubs.
    for (name, status) in crate::maintenance::all_job_statuses() {
        jobs.insert(name, status);
    }
    Json(json!({"jobs": Value::Object(jobs)})).into_response()
}

pub async fn maintenance_status_one(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(job): Path<String>,
    Query(params): Query<HashMap<String, String>>,
) -> Response {
    if let Err(r) = admin_strict_auth(&state, &headers, &params).await {
        return r;
    }
    if let Some(v) = crate::maintenance::job_status(&job) {
        return Json(v).into_response();
    }
    if job == "transcode_media" {
        let mut v = transcode_idle();
        v["last_result"] = Value::Null;
        return Json(v).into_response();
    }
    if job == "near_duplicate_backfill" {
        return Json(backfill_idle()).into_response();
    }
    match maintenance_jobs().get(&job) {
        Some(v) => Json(v.clone()).into_response(),
        None => err(StatusCode::NOT_FOUND, "Unknown maintenance job"),
    }
}

pub async fn near_duplicates_get(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Query(params): Query<HashMap<String, String>>,
) -> Response {
    if let Err(r) = admin_strict_auth(&state, &headers, &params).await {
        return r;
    }
    let pool = match pool(&state).await {
        Ok(p) => p,
        Err(r) => return r,
    };
    let (enabled, max_distance) = state.settings.read().await.near_duplicate_settings();
    let pending: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM blombooru_media WHERE phash IS NULL AND file_type::text IN ('image','gif','video')",
    )
    .fetch_one(&pool)
    .await
    .unwrap_or(0);
    Json(json!({
        "enabled": enabled, "max_distance": max_distance,
        "pending": pending,
        "backfill": crate::maintenance::job_status("near_duplicate_backfill")
            .unwrap_or_else(backfill_idle),
    }))
    .into_response()
}

// ---------------- AI tagger (P5 local ONNX + external HTTP) ----------------

async fn ai_ctx(state: &Arc<AppState>) -> (ai_tagger::TaggerCtx, Value) {
    let (ctx, wd) = {
        let s = state.settings.read().await;
        (
            ai_tagger::TaggerCtx {
                models_dir: s.models_dir(),
                custom_models_dir: s.custom_models_dir(),
                data_dir: s.data_dir(),
            },
            s.wd_tagger_settings(),
        )
    };
    (ctx, wd)
}

fn resolve_valid_active_model(ctx: &ai_tagger::TaggerCtx, raw: Option<&str>) -> String {
    match raw {
        Some(m) if ai_tagger::is_valid_model(ctx, m) => m.to_string(),
        _ => ai_tagger::DEFAULT_MODEL_NAME.to_string(),
    }
}

fn is_i18n_key(val: &str) -> bool {
    !val.is_empty()
        && !val.contains(' ')
        && [
            "admin.",
            "common.",
            "notifications.",
            "errors.",
            "bulk_modal.",
            "modal.",
            "media.",
            "upload.",
        ]
        .iter()
        .any(|p| val.starts_with(p))
}

fn ext_http_error(e: ai_tagger::ExternalError, model_endpoint: bool) -> Response {
    if let ai_tagger::ExternalError::Remote { status, detail, .. } = &e {
        if is_i18n_key(detail) {
            return err(
                StatusCode::from_u16(*status).unwrap_or(StatusCode::BAD_GATEWAY),
                detail,
            );
        }
        if model_endpoint && *status == 404 {
            return err(
                StatusCode::NOT_FOUND,
                "admin.ai_tagger.error_model_not_downloaded",
            );
        }
    }
    err(
        StatusCode::from_u16(e.http_status()).unwrap_or(StatusCode::BAD_GATEWAY),
        e.message_key(),
    )
}

fn merge_remote_model_descriptor(desc: Value, ext_model_settings: &Value) -> Value {
    let mut out = desc;
    let model_id = out
        .get("id")
        .or_else(|| out.get("name"))
        .or_else(|| out.get("model_name"))
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    let raw_override = ext_model_settings
        .as_object()
        .and_then(|m| m.get(&model_id))
        .cloned();
    if let Some(ov) = raw_override {
        if ov.as_object().map(|o| !o.is_empty()).unwrap_or(false) {
            let default_dict = out.get("default_config").cloned();
            let base = match &default_dict {
                Some(d) if d.is_object() => ai_tagger::clamp_model_config(Some(d), None),
                _ => ai_tagger::ModelInferenceConfig::default(),
            };
            let mut merged = base.to_value();
            if let (Some(mo), Some(ro)) = (merged.as_object_mut(), ov.as_object()) {
                for (k, v) in ro {
                    mo.insert(k.clone(), v.clone());
                }
            }
            let clamped = ai_tagger::clamp_model_config(Some(&merged), Some(&base));
            if let Some(obj) = out.as_object_mut() {
                obj.insert("effective_config".into(), clamped.to_value());
            }
        }
    }
    out
}

async fn fetch_external_models_safe(ext: &Value) -> (Vec<Value>, bool, Option<String>) {
    if !ext.get("enabled").and_then(Value::as_bool).unwrap_or(false) {
        return (vec![], false, None);
    }
    if ext_str_of(ext, "provider", ai_tagger::PROVIDER_BLOMBOORU_TAGGER)
        != ai_tagger::PROVIDER_BLOMBOORU_TAGGER
    {
        return (vec![], false, None);
    }
    if ext_str_of(ext, "url", "").trim().is_empty() {
        return (vec![], false, None);
    }
    let ext_ms = ext
        .get("model_settings")
        .cloned()
        .unwrap_or_else(|| json!({}));
    match tokio::time::timeout(
        std::time::Duration::from_secs(10),
        ai_tagger::blombooru_list_models(ext),
    )
    .await
    {
        Ok(Ok(models)) => {
            let merged: Vec<Value> = models
                .into_iter()
                .map(|m| merge_remote_model_descriptor(m, &ext_ms))
                .collect();
            (merged, false, None)
        }
        Ok(Err(e)) => (vec![], true, Some(e.message_key().to_string())),
        Err(_) => (
            vec![],
            true,
            Some("admin.ai_tagger.error_external_timeout".to_string()),
        ),
    }
}

fn ext_str_of<'a>(ext: &'a Value, key: &str, default: &'a str) -> &'a str {
    ext.get(key).and_then(Value::as_str).unwrap_or(default)
}

async fn ai_settings_payload(state: &Arc<AppState>, mut current: Value) -> Value {
    let (ctx, _wd) = ai_ctx(state).await;
    let resolved_model =
        resolve_valid_active_model(&ctx, current.get("model_name").and_then(Value::as_str));
    if let Some(obj) = current.as_object_mut() {
        obj.insert("model_name".into(), json!(resolved_model));
    }
    let ext = current
        .get("external")
        .cloned()
        .unwrap_or_else(|| json!({}));
    let (external_models, external_offline, external_error) =
        fetch_external_models_safe(&ext).await;
    let current_loaded = state.ai_tagger.current_model();
    let fixed = if current_loaded.is_some() {
        state.ai_tagger.fixed_batch_one()
    } else {
        None
    };
    let models = ai_tagger::build_all_models_list(&ctx, &current, current_loaded.as_deref(), fixed);
    let model_ids: Vec<Value> = models
        .iter()
        .filter_map(|m| m.get("id").and_then(Value::as_str).map(|s| json!(s)))
        .collect();
    if let Some(obj) = current.as_object_mut() {
        obj.insert("external".into(), ai_tagger::mask_external_settings(&ext));
        obj.insert("external_models".into(), json!(external_models));
        obj.insert("external_offline".into(), json!(external_offline));
        obj.insert(
            "external_error".into(),
            external_error.map(Value::String).unwrap_or(Value::Null),
        );
        obj.insert("available_models".into(), json!(model_ids));
        obj.insert("models".into(), json!(models));
    }
    current
}

pub async fn ai_tagger_settings_get(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Query(params): Query<HashMap<String, String>>,
) -> Response {
    if let Err(r) = admin_strict_auth(&state, &headers, &params).await {
        return r;
    }
    let current = state.settings.read().await.wd_tagger_settings();
    Json(ai_settings_payload(&state, current).await).into_response()
}

pub async fn ai_tagger_settings_update(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Query(params): Query<HashMap<String, String>>,
    Json(req): Json<Value>,
) -> Response {
    if let Err(r) = admin_strict_auth(&state, &headers, &params).await {
        return r;
    }
    let (ctx, mut current) = ai_ctx(&state).await;
    let resolved =
        resolve_valid_active_model(&ctx, current.get("model_name").and_then(Value::as_str));
    if let Some(obj) = current.as_object_mut() {
        obj.insert("model_name".into(), json!(resolved));
    }
    let mut current_ext = current
        .get("external")
        .cloned()
        .unwrap_or_else(|| json!({}));

    if let Some(ext_in) = req.get("external") {
        match ai_tagger::merge_external_settings(&current_ext, ext_in) {
            Ok(m) => current_ext = m,
            Err(e) => return err(StatusCode::BAD_REQUEST, e.message_key()),
        }
        if let Some(obj) = current.as_object_mut() {
            obj.insert("external".into(), current_ext.clone());
        }
    }
    if let Some(v) = req.get("general_threshold") {
        if !v.is_null() {
            let dflt = current
                .get("general_threshold")
                .and_then(Value::as_f64)
                .unwrap_or(0.35);
            let clamped = ai_tagger::clamp_threshold(Some(v), dflt);
            if let Some(obj) = current.as_object_mut() {
                obj.insert("general_threshold".into(), json!(clamped));
            }
        }
    }
    if let Some(v) = req.get("character_threshold") {
        if !v.is_null() {
            let dflt = current
                .get("character_threshold")
                .and_then(Value::as_f64)
                .unwrap_or(0.85);
            let clamped = ai_tagger::clamp_threshold(Some(v), dflt);
            if let Some(obj) = current.as_object_mut() {
                obj.insert("character_threshold".into(), json!(clamped));
            }
        }
    }
    let ext_enabled = current_ext
        .get("enabled")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let ext_provider = ext_str_of(
        &current_ext,
        "provider",
        ai_tagger::PROVIDER_BLOMBOORU_TAGGER,
    )
    .to_string();

    if let Some(mn) = req.get("model_name").and_then(Value::as_str) {
        if !ext_enabled {
            if !ai_tagger::is_valid_model(&ctx, mn) {
                return err(
                    StatusCode::BAD_REQUEST,
                    "admin.ai_tagger.error_unknown_model",
                );
            }
            if let Some(obj) = current.as_object_mut() {
                obj.insert("model_name".into(), json!(mn));
            }
        }
    }
    if let Some(v) = req.get("blacklisted_tags") {
        if v.is_array() {
            if let Some(obj) = current.as_object_mut() {
                obj.insert("blacklisted_tags".into(), v.clone());
            }
        }
    }
    if let Some(v) = req.get("blacklisted_categories") {
        if v.is_array() {
            if let Some(obj) = current.as_object_mut() {
                obj.insert("blacklisted_categories".into(), v.clone());
            }
        }
    }
    if let Some(v) = req.get("multi_frame_enabled").and_then(Value::as_bool) {
        if let Some(obj) = current.as_object_mut() {
            obj.insert("multi_frame_enabled".into(), json!(v));
        }
    }
    if let Some(v) = req.get("multi_frame_max_frames") {
        if !v.is_null() {
            let dflt = current
                .get("multi_frame_max_frames")
                .and_then(Value::as_i64)
                .unwrap_or(12);
            let clamped = ai_tagger::clamp_multi_frame_max_frames(Some(v), dflt);
            if let Some(obj) = current.as_object_mut() {
                obj.insert("multi_frame_max_frames".into(), json!(clamped));
            }
        }
    }
    if let Some(v) = req.get("multi_frame_consistency") {
        if !v.is_null() {
            let dflt = current
                .get("multi_frame_consistency")
                .and_then(Value::as_i64)
                .unwrap_or(30);
            let clamped = ai_tagger::clamp_multi_frame_consistency(Some(v), dflt);
            if let Some(obj) = current.as_object_mut() {
                obj.insert("multi_frame_consistency".into(), json!(clamped));
            }
        }
    }

    if let Some(inf_cfg_in) = req.get("inference_config") {
        if !inf_cfg_in.is_null() {
            if ext_enabled {
                if ext_provider == ai_tagger::PROVIDER_BLOMBOORU_TAGGER {
                    let target = ext_str_of(&current_ext, "model_name", "")
                        .trim()
                        .to_string();
                    if !target.is_empty() {
                        let default_cfg =
                            ai_tagger::builtin_default_config(&target).unwrap_or_default();
                        let mut ext_ms = current_ext
                            .get("model_settings")
                            .and_then(Value::as_object)
                            .cloned()
                            .unwrap_or_default();
                        let existing_raw = ext_ms
                            .get(&target)
                            .cloned()
                            .unwrap_or_else(|| default_cfg.to_value());
                        let mut merged_raw = existing_raw;
                        if let (Some(mo), Some(ro)) =
                            (merged_raw.as_object_mut(), inf_cfg_in.as_object())
                        {
                            for (k, v) in ro {
                                mo.insert(k.clone(), v.clone());
                            }
                        }
                        let clamped =
                            ai_tagger::clamp_model_config(Some(&merged_raw), Some(&default_cfg));
                        if clamped.to_value() == default_cfg.to_value()
                            && ai_tagger::builtin_repo(&target).is_some()
                        {
                            ext_ms.remove(&target);
                        } else {
                            ext_ms.insert(target.clone(), clamped.to_value());
                        }
                        if let Some(obj) = current_ext.as_object_mut() {
                            obj.insert("model_settings".into(), json!(ext_ms));
                        }
                        if let Some(obj) = current.as_object_mut() {
                            obj.insert("external".into(), current_ext.clone());
                        }
                    }
                }
            } else {
                let target_model = current
                    .get("model_name")
                    .and_then(Value::as_str)
                    .unwrap_or(ai_tagger::DEFAULT_MODEL_NAME)
                    .to_string();
                if ai_tagger::is_valid_model(&ctx, &target_model) {
                    if ai_tagger::is_custom_model_id(&target_model) {
                        if let Err(e) =
                            ai_tagger::custom_update_config(&ctx, &target_model, inf_cfg_in)
                        {
                            return err(StatusCode::BAD_REQUEST, &e);
                        }
                    } else {
                        let default_cfg =
                            ai_tagger::builtin_default_config(&target_model).unwrap_or_default();
                        let existing_cfg =
                            ai_tagger::effective_config_for(&ctx, &current, &target_model)
                                .unwrap_or_else(|| default_cfg.clone());
                        let mut merged_raw = existing_cfg.to_value();
                        if let (Some(mo), Some(ro)) =
                            (merged_raw.as_object_mut(), inf_cfg_in.as_object())
                        {
                            for (k, v) in ro {
                                mo.insert(k.clone(), v.clone());
                            }
                        }
                        let clamped =
                            ai_tagger::clamp_model_config(Some(&merged_raw), Some(&default_cfg));
                        let mut ms = current
                            .get("model_settings")
                            .and_then(Value::as_object)
                            .cloned()
                            .unwrap_or_default();
                        if clamped.to_value() == default_cfg.to_value() {
                            ms.remove(&target_model);
                        } else {
                            ms.insert(target_model.clone(), clamped.to_value());
                        }
                        if let Some(obj) = current.as_object_mut() {
                            obj.insert("model_settings".into(), json!(ms));
                        }
                    }
                }
            }
        }
    }

    {
        let mut s = state.settings.write().await;
        s.save_settings(json!({"wd_tagger": current}));
    }
    let mut payload = ai_settings_payload(&state, current).await;
    if let Some(obj) = payload.as_object_mut() {
        obj.insert("success".into(), json!(true));
    }
    Json(payload).into_response()
}

pub async fn ai_tagger_jobs_list(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Query(params): Query<HashMap<String, String>>,
) -> Response {
    if let Err(r) = admin_auth(&state, &headers, &params).await {
        return r;
    }
    let jobs_dir = state.settings.read().await.ai_tagger_jobs_dir();
    // Directory scans + JSON parsing of every job's meta.json are blocking
    // file I/O; keep them off the async runtime.
    let jobs = tokio::task::spawn_blocking(move || ai_tagger::list_jobs(&jobs_dir))
        .await
        .unwrap_or_else(|_| json!({"jobs": [], "active_count": 0, "banner_jobs": []}));
    Json(jobs).into_response()
}

pub async fn custom_background_file(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Query(params): Query<HashMap<String, String>>,
) -> Response {
    if let Err(r) = check_read_access(&state, &headers, &params).await {
        return r;
    }
    let (bg, backgrounds_dir, base_dir) = {
        let s = state.settings.read().await;
        (
            s.custom_background(),
            s.custom_backgrounds_dir(),
            s.base_dir.clone(),
        )
    };
    if bg.get("enabled").and_then(Value::as_bool) != Some(true) {
        return err(StatusCode::NOT_FOUND, "Custom background not enabled");
    }
    if let Some(uploaded) = bg.get("uploaded_filename").and_then(Value::as_str) {
        match crate::endpoints_admin::get_background_file_path(&backgrounds_dir, uploaded) {
            Some(path) => {
                let fname = path
                    .file_name()
                    .map(|s| s.to_string_lossy().into_owned())
                    .unwrap_or_default();
                return serve_bytes(&path, &fname);
            }
            None => return err(StatusCode::NOT_FOUND, "Custom background file not found"),
        }
    }
    if let Some(mid) = bg.get("media_id").and_then(Value::as_i64) {
        if mid > 0 {
            if let Some(pool) = state.pool.read().await.clone() {
                if let Some(m) = fetch_media_by_id(&pool, mid as i32).await {
                    match crate::media::contained_path(&base_dir, &m.path) {
                        Some(p) => {
                            let fname = p
                                .file_name()
                                .map(|s| s.to_string_lossy().into_owned())
                                .unwrap_or_default();
                            return serve_bytes(&p, &fname);
                        }
                        None => {
                            return err(StatusCode::NOT_FOUND, "Custom background file not found")
                        }
                    }
                }
            }
        }
    }
    err(
        StatusCode::NOT_FOUND,
        "No uploaded custom background configured",
    )
}

fn serve_bytes(path: &std::path::Path, filename: &str) -> Response {
    match std::fs::read(path) {
        Ok(bytes) => {
            let mime = match path
                .extension()
                .and_then(|e| e.to_str())
                .unwrap_or("")
                .to_lowercase()
                .as_str()
            {
                "jpg" | "jpeg" => "image/jpeg",
                "png" => "image/png",
                "webp" => "image/webp",
                "gif" => "image/gif",
                "mp4" => "video/mp4",
                "webm" => "video/webm",
                _ => "application/octet-stream",
            };
            let mut r = Response::new(axum::body::Body::from(bytes));
            r.headers_mut()
                .insert(header::CONTENT_TYPE, mime.parse().unwrap());
            let _ = filename;
            r
        }
        Err(_) => err(StatusCode::NOT_FOUND, "Custom background file not found"),
    }
}

pub async fn cache_stats(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Query(params): Query<HashMap<String, String>>,
) -> Response {
    if let Err(r) = admin_strict_auth(&state, &headers, &params).await {
        return r;
    }
    let dir = state.settings.read().await.stripped_cache_dir();
    let mut count: i64 = 0;
    let mut size: i64 = 0;
    if let Ok(entries) = std::fs::read_dir(&dir) {
        for e in entries.flatten() {
            let p = e.path();
            if p.is_file() && p.extension().map(|x| x != "tmp").unwrap_or(true) {
                count += 1;
                size += e.metadata().map(|m| m.len() as i64).unwrap_or(0);
            }
        }
    }
    Json(json!({"count": count, "size_bytes": size})).into_response()
}

pub async fn clear_cache(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Query(params): Query<HashMap<String, String>>,
) -> Response {
    if let Err(r) = admin_strict_auth(&state, &headers, &params).await {
        return r;
    }
    let pool = match pool(&state).await {
        Ok(p) => p,
        Err(r) => return r,
    };
    let dir = state.settings.read().await.stripped_cache_dir();
    let mut deleted: i64 = 0;
    if let Ok(entries) = std::fs::read_dir(&dir) {
        for e in entries.flatten() {
            let p = e.path();
            if !p.is_file() {
                continue;
            }
            let stem = p
                .file_stem()
                .map(|s| s.to_string_lossy().into_owned())
                .unwrap_or_default();
            let id_prefix: String = stem.chars().take_while(|c| c.is_ascii_digit()).collect();
            let keep = match id_prefix.parse::<i32>() {
                Ok(mid) => {
                    sqlx::query_as::<_, (i32,)>("SELECT id FROM blombooru_media WHERE id = $1")
                        .bind(mid)
                        .fetch_optional(&pool)
                        .await
                        .ok()
                        .flatten()
                        .is_some()
                }
                Err(_) => false,
            };
            if !keep && std::fs::remove_file(&p).is_ok() {
                deleted += 1;
            }
        }
    }
    Json(json!({"deleted": deleted})).into_response()
}

// ---------------- AI tagger status (read-only until P5 inference) ----------------

// NOTE: the former lenient filename scan (`model_downloaded`) was removed:
// any path containing the model name counted as "downloaded", which falsely
// reported missing/partial installs as ready. `is_downloaded` now comes
// solely from `build_model_descriptor` -> `ai_tagger::is_model_downloaded`,
// which requires every required file of the active repo to exist (non-empty)
// in the HF cache layout `data/models/models--<owner>--<repo>/snapshots/...`
// or the repo-scoped direct layouts. See `ai_tagger::find_repo_file`.

pub async fn ai_tagger_status(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Query(params): Query<HashMap<String, String>>,
) -> Response {
    if let Err(r) = check_read_access(&state, &headers, &params).await {
        return r;
    }
    let (ctx, wd) = ai_ctx(&state).await;
    let ext = wd.get("external").cloned().unwrap_or_else(|| json!({}));
    let ext_enabled = ext.get("enabled").and_then(Value::as_bool).unwrap_or(false);
    let ext_provider =
        ext_str_of(&ext, "provider", ai_tagger::PROVIDER_BLOMBOORU_TAGGER).to_string();
    let ort_ok = ai_tagger::ort_available();
    let current = state.ai_tagger.current_model();
    let mut body = json!({
        "available": ort_ok || ext_enabled,
        "loaded": current.is_some(),
        "current_model": current,
        "available_models": ai_tagger::all_model_ids(&ctx),
        "external_enabled": ext_enabled,
        "external_provider": ext_provider,
    });
    if !ort_ok && !ext_enabled {
        if let Some(obj) = body.as_object_mut() {
            obj.insert(
                "error".into(),
                json!("ONNX Runtime library is not available (local tagger disabled)"),
            );
        }
    }
    Json(body).into_response()
}

/// GET /api/ai-tagger/cuda-runtime — installed runtime pack, GPU
/// visibility, available flavors and the status of an in-flight download.
pub async fn ai_tagger_cuda_runtime_get(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Query(params): Query<HashMap<String, String>>,
) -> Response {
    if let Err(r) = admin_auth(&state, &headers, &params).await {
        return r;
    }
    let (ctx, _wd) = ai_ctx(&state).await;
    let libs_dir = ai_tagger::cuda_runtime_dir(&ctx);
    Json(json!({
        "installed": ai_tagger::cuda_installed_flavor(&libs_dir),
        "status": state.ai_tagger.cuda_runtime_status(),
        "busy": state.ai_tagger.cuda_runtime_is_busy(),
        "gpu_visible": ai_tagger::cuda_gpu_visible(),
        "ort_available": ai_tagger::ort_available(),
        "flavors": ai_tagger::cuda_flavors_info(),
    }))
    .into_response()
}

/// POST /api/ai-tagger/cuda-runtime/download {"flavor":"latest"|"legacy"}
/// Starts the background download; progress is polled via the GET above.
pub async fn ai_tagger_cuda_runtime_download(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Query(params): Query<HashMap<String, String>>,
    Json(payload): Json<Value>,
) -> Response {
    if let Err(r) = admin_strict_auth(&state, &headers, &params).await {
        return r;
    }
    let flavor = payload
        .get("flavor")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_lowercase();
    let Some(pin) = ai_tagger::CudaRuntimePin::parse(&flavor) else {
        return err(StatusCode::BAD_REQUEST, "Unknown CUDA runtime flavor");
    };
    if state.ai_tagger.cuda_runtime_is_busy() {
        return err(
            StatusCode::CONFLICT,
            "A CUDA runtime download is already in progress",
        );
    }
    let (ctx, _wd) = ai_ctx(&state).await;
    state.ai_tagger.reset_cuda_runtime_cancel();
    state.ai_tagger.set_cuda_runtime_status(json!({
        "state": "downloading",
        "flavor": pin.id(),
        "percent": 0.0,
        "downloaded_bytes": 0u64,
        "total_bytes": pin.total_bytes(),
    }));
    let svc = state.ai_tagger.clone();
    let ctx2 = ctx.clone();
    tokio::task::spawn_blocking(move || {
        ai_tagger::cuda_runtime_download_blocking(&ctx2, &svc, pin);
    });
    Json(json!({"started": true, "flavor": pin.id()})).into_response()
}

/// POST /api/ai-tagger/cuda-runtime/cancel — cancels an in-flight download.
pub async fn ai_tagger_cuda_runtime_cancel(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Query(params): Query<HashMap<String, String>>,
) -> Response {
    if let Err(r) = admin_strict_auth(&state, &headers, &params).await {
        return r;
    }
    let busy = state.ai_tagger.cuda_runtime_is_busy();
    if busy {
        state.ai_tagger.request_cuda_runtime_cancel();
    }
    Json(json!({"cancelling": busy})).into_response()
}

/// DELETE /api/ai-tagger/cuda-runtime — removes the installed runtime pack.
pub async fn ai_tagger_cuda_runtime_delete(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Query(params): Query<HashMap<String, String>>,
) -> Response {
    if let Err(r) = admin_strict_auth(&state, &headers, &params).await {
        return r;
    }
    if state.ai_tagger.cuda_runtime_is_busy() {
        return err(
            StatusCode::CONFLICT,
            "A CUDA runtime download is already in progress",
        );
    }
    let (ctx, _wd) = ai_ctx(&state).await;
    match ai_tagger::remove_cuda_runtime(&ctx) {
        Ok(had) => {
            if had {
                state
                    .ai_tagger
                    .set_cuda_runtime_status(json!({"state": "restarting", "reason": "removed"}));
                ai_tagger::schedule_process_reexec();
            } else {
                state
                    .ai_tagger
                    .set_cuda_runtime_status(json!({"state": "idle"}));
            }
            Json(json!({"removed": had})).into_response()
        }
        Err(e) => err(StatusCode::INTERNAL_SERVER_ERROR, &e),
    }
}

pub async fn ai_tagger_models(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Query(params): Query<HashMap<String, String>>,
) -> Response {
    if let Err(r) = admin_auth(&state, &headers, &params).await {
        return r;
    }
    let (ctx, wd) = ai_ctx(&state).await;
    let ext = wd.get("external").cloned().unwrap_or_else(|| json!({}));
    if ext.get("enabled").and_then(Value::as_bool).unwrap_or(false) {
        let provider =
            ext_str_of(&ext, "provider", ai_tagger::PROVIDER_BLOMBOORU_TAGGER).to_string();
        if provider != ai_tagger::PROVIDER_BLOMBOORU_TAGGER {
            return Json(json!([])).into_response();
        }
        return match ai_tagger::blombooru_list_models(&ext).await {
            Ok(models) => {
                let ext_ms = ext
                    .get("model_settings")
                    .cloned()
                    .unwrap_or_else(|| json!({}));
                let merged: Vec<Value> = models
                    .into_iter()
                    .map(|m| merge_remote_model_descriptor(m, &ext_ms))
                    .collect();
                Json(json!(merged)).into_response()
            }
            Err(e) => ext_http_error(e, false),
        };
    }
    let current = state.ai_tagger.current_model();
    let fixed = if current.is_some() {
        state.ai_tagger.fixed_batch_one()
    } else {
        None
    };
    let mut models = ai_tagger::build_all_models_list(&ctx, &wd, current.as_deref(), fixed);
    for m in models.iter_mut() {
        if let (Some(id), Some(obj)) = (
            m.get("id").and_then(Value::as_str).map(|s| s.to_string()),
            m.as_object_mut(),
        ) {
            obj.insert(
                "is_downloading".into(),
                json!(state.ai_tagger.is_downloading(&id)),
            );
        }
    }
    Json(json!(models)).into_response()
}

pub async fn ai_tagger_model_status(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(model_name): Path<String>,
    Query(params): Query<HashMap<String, String>>,
) -> Response {
    if let Err(r) = admin_auth(&state, &headers, &params).await {
        return r;
    }
    let (ctx, wd) = ai_ctx(&state).await;
    let ext = wd.get("external").cloned().unwrap_or_else(|| json!({}));
    let ext_enabled = ext.get("enabled").and_then(Value::as_bool).unwrap_or(false);
    let ext_provider =
        ext_str_of(&ext, "provider", ai_tagger::PROVIDER_BLOMBOORU_TAGGER).to_string();
    if ext_enabled {
        if ext_provider != ai_tagger::PROVIDER_BLOMBOORU_TAGGER {
            return Json(json!({
                "model_name": model_name,
                "display_name": model_name,
                "is_custom": false,
                "is_downloaded": true,
                "is_loaded": true,
                "is_downloading": false,
                "optimal_batch_size": 1,
                "download_size_mb": Value::Null,
                "fixed_batch_one": false,
                "default_config": Value::Null,
                "effective_config": Value::Null,
            }))
            .into_response();
        }
        match ai_tagger::blombooru_model_status(&ext, &model_name).await {
            Ok(remote) => {
                let ext_ms = ext
                    .get("model_settings")
                    .cloned()
                    .unwrap_or_else(|| json!({}));
                let merged = merge_remote_model_descriptor(remote, &ext_ms);
                return Json(json!({
                    "model_name": merged.get("model_name").or_else(|| merged.get("id")).and_then(Value::as_str).unwrap_or(&model_name),
                    "display_name": merged.get("display_name").and_then(Value::as_str).unwrap_or(&model_name),
                    "is_custom": merged.get("is_custom").and_then(Value::as_bool).unwrap_or(false),
                    "is_downloaded": merged.get("is_downloaded").and_then(Value::as_bool).unwrap_or(false),
                    "is_loaded": merged.get("is_loaded").and_then(Value::as_bool).unwrap_or(false),
                    "is_downloading": merged.get("is_downloading").and_then(Value::as_bool).unwrap_or(false),
                    "download_size_mb": merged.get("download_size_mb").cloned().unwrap_or(Value::Null),
                    "optimal_batch_size": merged.get("optimal_batch_size").cloned().unwrap_or(Value::Null),
                    "fixed_batch_one": merged.get("fixed_batch_one").and_then(Value::as_bool).unwrap_or(false),
                    "default_config": merged.get("default_config").cloned().unwrap_or(Value::Null),
                    "effective_config": merged.get("effective_config").cloned().unwrap_or(Value::Null),
                }))
                .into_response();
            }
            Err(e) => {
                if e.is_fallbackable()
                    && ext
                        .get("fallback_to_local")
                        .and_then(Value::as_bool)
                        .unwrap_or(false)
                {
                    let local = wd
                        .get("model_name")
                        .and_then(Value::as_str)
                        .unwrap_or(ai_tagger::DEFAULT_MODEL_NAME);
                    if ai_tagger::is_valid_model(&ctx, local)
                        && ai_tagger::is_model_downloaded(&ctx, local)
                    {
                        return Json(json!({
                            "model_name": model_name,
                            "display_name": model_name,
                            "is_custom": false,
                            "is_downloaded": true,
                            "is_loaded": false,
                            "is_downloading": false,
                            "download_size_mb": Value::Null,
                            "optimal_batch_size": Value::Null,
                            "fixed_batch_one": false,
                            "default_config": Value::Null,
                            "effective_config": Value::Null,
                        }))
                        .into_response();
                    }
                }
                return ext_http_error(e, true);
            }
        }
    }

    if !ai_tagger::is_valid_model(&ctx, &model_name) {
        return err(
            StatusCode::BAD_REQUEST,
            "admin.ai_tagger.error_unknown_model",
        );
    }
    let current = state.ai_tagger.current_model();
    let is_loaded = current.as_deref() == Some(model_name.as_str());
    let fixed = if is_loaded {
        state.ai_tagger.fixed_batch_one()
    } else {
        None
    };
    let desc = match ai_tagger::build_model_descriptor(
        &ctx,
        &wd,
        &model_name,
        current.as_deref(),
        fixed,
    ) {
        Ok(d) => d,
        Err(_) => {
            return err(
                StatusCode::BAD_REQUEST,
                "admin.ai_tagger.error_unknown_model",
            )
        }
    };
    let is_downloaded = desc
        .get("is_downloaded")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    Json(json!({
        "model_name": model_name,
        "display_name": desc.get("display_name").cloned().unwrap_or_else(|| json!(model_name)),
        "is_custom": desc.get("is_custom").and_then(Value::as_bool).unwrap_or(false),
        "is_downloaded": is_downloaded,
        "is_loaded": is_loaded,
        "is_downloading": state.ai_tagger.is_downloading(&model_name),
        "download_size_mb": desc.get("download_size_mb").cloned().unwrap_or(Value::Null),
        "optimal_batch_size": state.ai_tagger.optimal_batch_size_for(&model_name),
        "fixed_batch_one": desc.get("fixed_batch_one").and_then(Value::as_bool).unwrap_or(false),
        "default_config": desc.get("default_config").cloned().unwrap_or(Value::Null),
        "effective_config": desc.get("effective_config").cloned().unwrap_or(Value::Null),
    }))
    .into_response()
}

// ---------------- AI tagger: load / test / predict ----------------

fn req_f64(req: &Value, key: &str, default: f64) -> f64 {
    req.get(key).and_then(Value::as_f64).unwrap_or(default)
}

fn req_bool(req: &Value, key: &str, default: bool) -> bool {
    req.get(key).and_then(Value::as_bool).unwrap_or(default)
}

fn req_str_list(req: &Value, key: &str) -> Vec<String> {
    req.get(key)
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(Value::as_str)
                .map(|s| s.to_string())
                .collect()
        })
        .unwrap_or_default()
}

fn predict_params_from(req: &Value, wd: &Value) -> ai_tagger::PredictOneParams {
    ai_tagger::PredictOneParams {
        general_threshold: req_f64(req, "general_threshold", 0.35),
        character_threshold: req_f64(req, "character_threshold", 0.85),
        hide_rating_tags: req_bool(req, "hide_rating_tags", true),
        character_tags_first: req_bool(req, "character_tags_first", true),
        model_name: req
            .get("model_name")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .unwrap_or(ai_tagger::DEFAULT_MODEL_NAME)
            .to_string(),
        blacklisted_tags: wd
            .get("blacklisted_tags")
            .and_then(Value::as_array)
            .map(|a| {
                a.iter()
                    .filter_map(Value::as_str)
                    .map(|s| s.to_string())
                    .collect()
            })
            .unwrap_or_default(),
        blacklisted_categories: wd
            .get("blacklisted_categories")
            .and_then(Value::as_array)
            .map(|a| {
                a.iter()
                    .filter_map(Value::as_str)
                    .map(|s| s.to_string())
                    .collect()
            })
            .unwrap_or_default(),
        frame_checkpoint: None,
        on_frame_progress: None,
        on_frame_checkpoint: None,
    }
}

pub async fn ai_tagger_load(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Query(params): Query<HashMap<String, String>>,
) -> Response {
    if let Err(r) = admin_auth(&state, &headers, &params).await {
        return r;
    }
    let (ctx, wd) = ai_ctx(&state).await;
    let model_name = params
        .get("model_name")
        .cloned()
        .unwrap_or_else(|| ai_tagger::DEFAULT_MODEL_NAME.to_string());
    let ext = wd.get("external").cloned().unwrap_or_else(|| json!({}));
    if ext.get("enabled").and_then(Value::as_bool).unwrap_or(false) {
        let provider =
            ext_str_of(&ext, "provider", ai_tagger::PROVIDER_BLOMBOORU_TAGGER).to_string();
        if provider != ai_tagger::PROVIDER_BLOMBOORU_TAGGER {
            return Json(json!({
                "success": true,
                "model": model_name,
                "optimal_batch_size": 1,
                "message": "External provider ready",
            }))
            .into_response();
        }
        return match ai_tagger::blombooru_load_model(&ext, &model_name).await {
            Ok(v) => Json(v).into_response(),
            Err(e) => ext_http_error(e, false),
        };
    }
    if !ai_tagger::is_valid_model(&ctx, &model_name) {
        return err(
            StatusCode::BAD_REQUEST,
            "admin.ai_tagger.error_unknown_model",
        );
    }
    if !ai_tagger::is_custom_model_id(&model_name)
        && !ai_tagger::is_model_downloaded(&ctx, &model_name)
    {
        return err(
            StatusCode::BAD_REQUEST,
            "admin.ai_tagger.error_model_not_downloaded",
        );
    }
    let svc = state.ai_tagger.clone();
    let ctx2 = ctx.clone();
    let wd2 = wd.clone();
    let mdl = model_name.clone();
    let res =
        tokio::task::spawn_blocking(move || svc.ensure_loaded_blocking(&ctx2, &wd2, &mdl)).await;
    match res {
        Ok(Ok(())) => Json(json!({
            "success": true,
            "model": model_name,
            "optimal_batch_size": state.ai_tagger.optimal_batch_size_for(&model_name),
            "message": format!("Model {model_name} loaded successfully"),
        }))
        .into_response(),
        Ok(Err(e)) => err(StatusCode::INTERNAL_SERVER_ERROR, &e),
        Err(e) => err(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string()),
    }
}

fn load_no_thumbnail(state: &Arc<AppState>) -> Result<image::DynamicImage, String> {
    let path = state
        .web_dir
        .join("static")
        .join("images")
        .join("no-thumbnail.png");
    if path.exists() {
        if let Ok(img) = image::open(&path) {
            return Ok(img);
        }
    }
    Ok(image::DynamicImage::ImageRgb8(image::RgbImage::from_pixel(
        768,
        768,
        image::Rgb([255u8, 255, 255]),
    )))
}

pub async fn ai_tagger_test(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Query(params): Query<HashMap<String, String>>,
    Json(req): Json<Value>,
) -> Response {
    if let Err(r) = admin_strict_auth(&state, &headers, &params).await {
        return r;
    }
    let (ctx, wd) = ai_ctx(&state).await;
    let saved_ext = wd.get("external").cloned().unwrap_or_else(|| json!({}));
    let effective_ext = match req.get("external") {
        Some(ext_in) => match ai_tagger::merge_external_settings(&saved_ext, ext_in) {
            Ok(m) => m,
            Err(e) => return err(StatusCode::BAD_REQUEST, e.message_key()),
        },
        None => saved_ext.clone(),
    };
    let gen_thresh = ai_tagger::clamp_threshold(req.get("general_threshold"), 0.35);
    let char_thresh = ai_tagger::clamp_threshold(req.get("character_threshold"), 0.85);
    let hide_rating = req_bool(&req, "hide_rating_tags", true);
    let char_first = req_bool(&req, "character_tags_first", true);
    let bl_tags = req_str_list(&req, "blacklisted_tags");
    let bl_cats = req_str_list(&req, "blacklisted_categories");
    let model_name_req = req
        .get("model_name")
        .and_then(Value::as_str)
        .unwrap_or(ai_tagger::DEFAULT_MODEL_NAME)
        .to_string();

    let pool = match pool(&state).await {
        Ok(p) => p,
        Err(r) => return r,
    };

    if effective_ext
        .get("enabled")
        .and_then(Value::as_bool)
        .unwrap_or(false)
    {
        if let Err(e) = ai_tagger::validate_external_url(ext_str_of(&effective_ext, "url", "")) {
            return err(StatusCode::BAD_REQUEST, e.message_key());
        }
        let provider = ext_str_of(
            &effective_ext,
            "provider",
            ai_tagger::PROVIDER_BLOMBOORU_TAGGER,
        )
        .to_string();
        let test_img = load_no_thumbnail(&state).unwrap_or_else(|_| {
            image::DynamicImage::ImageRgb8(image::RgbImage::from_pixel(
                64,
                64,
                image::Rgb([255u8, 255, 255]),
            ))
        });
        let inf_cfg_req = req.get("inference_config").cloned();
        let max_side = ai_tagger::resolve_external_frame_max_side(inf_cfg_req.as_ref());
        let png = ai_tagger::encode_frame_png(&test_img, max_side);
        if provider == ai_tagger::PROVIDER_BLOMBOORU_TAGGER {
            let target_model = {
                let m = model_name_req.trim().to_string();
                let m = if m.is_empty() {
                    ext_str_of(&effective_ext, "model_name", "")
                        .trim()
                        .to_string()
                } else {
                    m
                };
                if m.is_empty() {
                    return err(
                        StatusCode::BAD_REQUEST,
                        "admin.ai_tagger.error_external_model_required",
                    );
                }
                m
            };
            let default_cfg = ai_tagger::builtin_default_config(&target_model).unwrap_or_default();
            let saved_override =
                ai_tagger::resolve_external_inference_config(&effective_ext, &target_model)
                    .unwrap_or_else(|| json!({}));
            let mut merged_raw = default_cfg.to_value();
            for src in [
                &saved_override,
                &inf_cfg_req.clone().unwrap_or_else(|| json!({})),
            ] {
                if let (Some(mo), Some(ro)) = (merged_raw.as_object_mut(), src.as_object()) {
                    for (k, v) in ro {
                        mo.insert(k.clone(), v.clone());
                    }
                }
            }
            let clamped = ai_tagger::clamp_model_config(Some(&merged_raw), Some(&default_cfg));
            match ai_tagger::blombooru_test_model(
                &effective_ext,
                &png,
                &target_model,
                gen_thresh,
                char_thresh,
                hide_rating,
                char_first,
                Some(&clamped.to_value()),
            )
            .await
            {
                Ok(out) => {
                    let raw_tags: Vec<ai_tagger::PredictedTag> = out
                        .get("tags")
                        .and_then(Value::as_array)
                        .map(|a| {
                            a.iter()
                                .filter_map(|v| {
                                    let name = v.get("name")?.as_str()?.to_string();
                                    Some(ai_tagger::PredictedTag {
                                        name,
                                        category: v
                                            .get("category")
                                            .and_then(Value::as_str)
                                            .unwrap_or("general")
                                            .to_string(),
                                        confidence: v
                                            .get("confidence")
                                            .and_then(Value::as_f64)
                                            .unwrap_or(1.0),
                                        rating: v
                                            .get("rating")
                                            .and_then(Value::as_str)
                                            .unwrap_or("none")
                                            .to_string(),
                                    })
                                })
                                .collect()
                        })
                        .unwrap_or_default();
                    let final_tags =
                        ai_tagger::postprocess_predicted_tags(&pool, raw_tags, &bl_tags, &bl_cats)
                            .await;
                    return Json(json!({
                        "success": true,
                        "is_external": true,
                        "external_provider": provider,
                        "model_used": out.get("model_used").cloned().unwrap_or_else(|| json!(target_model)),
                        "display_name": out.get("display_name").cloned().unwrap_or_else(|| json!(target_model)),
                        "is_custom": out.get("is_custom").and_then(Value::as_bool).unwrap_or(ai_tagger::is_custom_model_id(&target_model)),
                        "inference_time_ms": out.get("inference_time_ms").cloned().unwrap_or(json!(0.0)),
                        "provider": out.get("provider").cloned().unwrap_or_else(|| json!(provider)),
                        "resolved_activation": out.get("resolved_activation").cloned().unwrap_or(Value::Null),
                        "model_info": out.get("model_info").cloned().unwrap_or(Value::Null),
                        "effective_settings": {
                            "general_threshold": gen_thresh,
                            "character_threshold": char_thresh,
                            "hide_rating_tags": hide_rating,
                            "character_tags_first": char_first,
                            "blacklisted_tags": bl_tags,
                            "blacklisted_categories": bl_cats,
                            "inference_config": out.get("effective_settings").and_then(|s| s.get("inference_config")).cloned().unwrap_or_else(|| clamped.to_value()),
                        },
                        "raw_matched_count": out.get("tags").and_then(Value::as_array).map(|a| a.len()).unwrap_or(0),
                        "tags": final_tags.iter().map(|t| t.to_value()).collect::<Vec<_>>(),
                        "top_raw_tags": out.get("top_raw_tags").cloned().unwrap_or_else(|| json!([])),
                        "warnings": out.get("warnings").cloned().unwrap_or_else(|| json!([])),
                    }))
                    .into_response();
                }
                Err(e) => return ext_http_error(e, false),
            }
        }
        // Generic / danbooru providers.
        let started = std::time::Instant::now();
        match ai_tagger::predict_external_file(
            &effective_ext,
            &state
                .web_dir
                .join("static")
                .join("images")
                .join("no-thumbnail.png"),
            None,
            false,
            &provider,
            gen_thresh,
            char_thresh,
            char_first,
            &ai_tagger::MultiFrameSettings {
                enabled: false,
                max_frames: 1,
                consistency_percent: 100,
                dedup_max_distance: 31,
            },
            Some(&pool),
        )
        .await
        {
            Ok(raw) => {
                let count = raw.len();
                let final_tags =
                    ai_tagger::postprocess_predicted_tags(&pool, raw, &bl_tags, &bl_cats).await;
                return Json(json!({
                    "success": true,
                    "is_external": true,
                    "external_provider": provider,
                    "model_used": provider,
                    "display_name": provider,
                    "is_custom": false,
                    "inference_time_ms": (started.elapsed().as_secs_f64() * 1000.0 * 10.0).round() / 10.0,
                    "provider": provider,
                    "resolved_activation": Value::Null,
                    "model_info": Value::Null,
                    "effective_settings": {
                        "general_threshold": gen_thresh,
                        "character_threshold": char_thresh,
                        "hide_rating_tags": hide_rating,
                        "character_tags_first": char_first,
                        "blacklisted_tags": bl_tags,
                        "blacklisted_categories": bl_cats,
                    },
                    "raw_matched_count": count,
                    "tags": final_tags.iter().map(|t| t.to_value()).collect::<Vec<_>>(),
                    "top_raw_tags": [],
                    "warnings": [],
                }))
                .into_response();
            }
            Err(e) => return ext_http_error(e, false),
        }
    }

    if !ai_tagger::is_valid_model(&ctx, &model_name_req) {
        return err(
            StatusCode::BAD_REQUEST,
            "admin.ai_tagger.error_unknown_model",
        );
    }
    if !ai_tagger::is_model_downloaded(&ctx, &model_name_req) {
        return err(
            StatusCode::BAD_REQUEST,
            "admin.ai_tagger.error_model_not_downloaded",
        );
    }
    let base_cfg = ai_tagger::effective_config_for(&ctx, &wd, &model_name_req).unwrap_or_default();
    let clamped = ai_tagger::clamp_model_config(req.get("inference_config"), Some(&base_cfg));
    let test_img = match load_no_thumbnail(&state) {
        Ok(i) => i,
        Err(e) => return err(StatusCode::INTERNAL_SERVER_ERROR, &e),
    };
    let svc = state.ai_tagger.clone();
    let ctx2 = ctx.clone();
    let wd2 = wd.clone();
    let mdl = model_name_req.clone();
    let cfg2 = clamped.clone();
    let outcome = tokio::task::spawn_blocking(move || {
        svc.predict_image_test_blocking(
            &ctx2,
            &wd2,
            &mdl,
            &test_img,
            &cfg2,
            gen_thresh,
            char_thresh,
            hide_rating,
            char_first,
        )
    })
    .await;
    match outcome {
        Ok(Ok(out)) => {
            let raw_count = out.raw_count;
            let final_tags =
                ai_tagger::postprocess_predicted_tags(&pool, out.tags, &bl_tags, &bl_cats).await;
            Json(json!({
                "success": true,
                "model_used": model_name_req,
                "display_name": ai_tagger::get_display_name(&ctx, &model_name_req),
                "is_custom": ai_tagger::is_custom_model_id(&model_name_req),
                "inference_time_ms": out.inference_time_ms,
                "provider": out.provider,
                "resolved_activation": out.resolved_activation,
                "model_info": state.ai_tagger.loaded_model_info(&model_name_req).unwrap_or(Value::Null),
                "effective_settings": {
                    "general_threshold": gen_thresh,
                    "character_threshold": char_thresh,
                    "hide_rating_tags": hide_rating,
                    "character_tags_first": char_first,
                    "blacklisted_tags": bl_tags,
                    "blacklisted_categories": bl_cats,
                    "inference_config": clamped.to_value(),
                },
                "raw_matched_count": raw_count,
                "tags": final_tags.iter().map(|t| t.to_value()).collect::<Vec<_>>(),
                "top_raw_tags": out.top_raw_tags.iter().map(|t| t.to_value()).collect::<Vec<_>>(),
                "warnings": out.warnings,
            }))
            .into_response()
        }
        Ok(Err(e)) => err(StatusCode::BAD_REQUEST, &e),
        Err(e) => err(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string()),
    }
}

pub async fn ai_tagger_predict(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(media_id): Path<i32>,
    Query(params): Query<HashMap<String, String>>,
    body: Option<Json<Value>>,
) -> Response {
    if let Err(r) = admin_auth(&state, &headers, &params).await {
        return r;
    }
    let req = body.map(|Json(v)| v).unwrap_or_else(|| json!({}));
    let (_ctx, wd) = ai_ctx(&state).await;
    let pp = predict_params_from(&req, &wd);
    match ai_tagger::predict_media(&state, media_id, &pp, None).await {
        Ok((tags, model_used)) => Json(json!({
            "media_id": media_id,
            "tags": tags.iter().map(|t| t.to_value()).collect::<Vec<_>>(),
            "model_used": model_used,
        }))
        .into_response(),
        Err(e) => e.into_response(),
    }
}

pub async fn ai_tagger_predict_batch(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Query(params): Query<HashMap<String, String>>,
    Json(req): Json<Value>,
) -> Response {
    if let Err(r) = admin_auth(&state, &headers, &params).await {
        return r;
    }
    let (ctx, wd) = ai_ctx(&state).await;
    let ext = wd.get("external").cloned().unwrap_or_else(|| json!({}));
    let ext_enabled = ext.get("enabled").and_then(Value::as_bool).unwrap_or(false);
    let pp = predict_params_from(&req, &wd);
    if ext_enabled {
        if let Err(e) = ai_tagger::validate_external_url(ext_str_of(&ext, "url", "")) {
            return err(StatusCode::BAD_REQUEST, e.message_key());
        }
        let provider = ext_str_of(&ext, "provider", ai_tagger::PROVIDER_BLOMBOORU_TAGGER);
        if provider == ai_tagger::PROVIDER_BLOMBOORU_TAGGER {
            let m = pp.model_name.trim().to_string();
            let m = if m.is_empty() {
                ext_str_of(&ext, "model_name", "").trim().to_string()
            } else {
                m
            };
            if m.is_empty() {
                return err(
                    StatusCode::BAD_REQUEST,
                    "admin.ai_tagger.error_external_model_required",
                );
            }
        }
    } else if !ai_tagger::is_valid_model(&ctx, &pp.model_name) {
        return err(
            StatusCode::BAD_REQUEST,
            "admin.ai_tagger.error_unknown_model",
        );
    }
    let started = std::time::Instant::now();
    let media_ids: Vec<i32> = req
        .get("media_ids")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(Value::as_i64)
                .map(|n| n as i32)
                .collect()
        })
        .unwrap_or_default();
    let mut effective_model = pp.model_name.clone();
    if ext_enabled {
        let provider =
            ext_str_of(&ext, "provider", ai_tagger::PROVIDER_BLOMBOORU_TAGGER).to_string();
        effective_model = if provider == ai_tagger::PROVIDER_BLOMBOORU_TAGGER {
            let m = pp.model_name.trim().to_string();
            if !m.is_empty() {
                m
            } else {
                ext_str_of(&ext, "model_name", "").to_string()
            }
        } else {
            provider
        };
    }
    if media_ids.is_empty() {
        return Json(json!({
            "results": [],
            "failed_ids": [],
            "model_used": effective_model,
            "processing_time_ms": 0,
        }))
        .into_response();
    }
    if media_ids.len() > 200 {
        return err(
            StatusCode::BAD_REQUEST,
            &format!("Maximum batch size is 200. Got {}.", media_ids.len()),
        );
    }
    let mut results: Vec<Value> = Vec::new();
    let mut failed_ids: Vec<i32> = Vec::new();
    let mut model_used = effective_model.clone();
    let mut idx = 0usize;
    while idx < media_ids.len() {
        let end = (idx + ai_tagger::STILL_BATCH_CHUNK).min(media_ids.len());
        let chunk = &media_ids[idx..end];
        let outcomes = ai_tagger::predict_stills_batch(&state, chunk, &pp).await;
        for (media_id, outcome) in chunk.iter().zip(outcomes.into_iter()) {
            match outcome {
                ai_tagger::BatchedPredictOutcome::Fallback => {
                    match ai_tagger::predict_media(&state, *media_id, &pp, None).await {
                        Ok((tags, used)) => {
                            model_used = used.clone();
                            results.push(json!({
                                "media_id": media_id,
                                "tags": tags.iter().map(|t| t.to_value()).collect::<Vec<_>>(),
                                "model_used": used,
                            }));
                        }
                        Err(ai_tagger::PredictError::Http(_status, detail))
                            if detail == "common.media_not_found" =>
                        {
                            failed_ids.push(*media_id);
                        }
                        Err(e) => return e.into_response(),
                    }
                }
                ai_tagger::BatchedPredictOutcome::Ok(tags, used) => {
                    model_used = used.clone();
                    results.push(json!({
                        "media_id": media_id,
                        "tags": tags.iter().map(|t| t.to_value()).collect::<Vec<_>>(),
                        "model_used": used,
                    }));
                }
                ai_tagger::BatchedPredictOutcome::Err(
                    ai_tagger::PredictError::Http(_status, detail),
                ) if detail == "common.media_not_found" => {
                    failed_ids.push(*media_id);
                }
                ai_tagger::BatchedPredictOutcome::Err(e) => return e.into_response(),
            }
        }
        idx = end;
    }
    Json(json!({
        "results": results,
        "failed_ids": failed_ids,
        "model_used": model_used,
        "processing_time_ms": started.elapsed().as_secs_f64() * 1000.0,
    }))
    .into_response()
}

struct ChanStream {
    rx: tokio::sync::mpsc::UnboundedReceiver<Value>,
    done: bool,
}

impl futures_core::Stream for ChanStream {
    type Item = Result<axum::body::Bytes, std::io::Error>;

    fn poll_next(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Option<Self::Item>> {
        if self.done {
            return std::task::Poll::Ready(None);
        }
        match self.rx.poll_recv(cx) {
            std::task::Poll::Ready(Some(ev)) => {
                // Raw string events are emitted verbatim (SSE heartbeats).
                if let Some(raw) = ev.as_str() {
                    return std::task::Poll::Ready(Some(Ok(axum::body::Bytes::from(
                        raw.to_string(),
                    ))));
                }
                // Per-item predict-stream errors are non-terminal; stream
                // end is signalled by `complete`/`cancelled` or channel close
                // (the download path closes its channel after an error event).
                let terminal = matches!(
                    ev.get("type").and_then(Value::as_str),
                    Some("complete") | Some("cancelled")
                );
                if terminal {
                    self.done = true;
                }
                let text = format!(
                    "data: {}\n\n",
                    serde_json::to_string(&ev).unwrap_or_default()
                );
                std::task::Poll::Ready(Some(Ok(axum::body::Bytes::from(text))))
            }
            std::task::Poll::Ready(None) => std::task::Poll::Ready(None),
            std::task::Poll::Pending => std::task::Poll::Pending,
        }
    }
}

pub async fn ai_tagger_predict_stream(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Query(params): Query<HashMap<String, String>>,
    body: Option<Json<Value>>,
) -> Response {
    if let Err(r) = admin_auth(&state, &headers, &params).await {
        return r;
    }
    let req = body.map(|Json(v)| v).unwrap_or_else(|| json!({}));
    let (ctx, wd) = ai_ctx(&state).await;
    let ext = wd.get("external").cloned().unwrap_or_else(|| json!({}));
    let ext_enabled = ext.get("enabled").and_then(Value::as_bool).unwrap_or(false);
    let pp = predict_params_from(&req, &wd);
    if ext_enabled {
        if let Err(e) = ai_tagger::validate_external_url(ext_str_of(&ext, "url", "")) {
            return err(StatusCode::BAD_REQUEST, e.message_key());
        }
    } else if !ai_tagger::is_valid_model(&ctx, &pp.model_name) {
        return err(
            StatusCode::BAD_REQUEST,
            "admin.ai_tagger.error_unknown_model",
        );
    }
    let media_ids: Vec<i32> = req
        .get("media_ids")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(Value::as_i64)
                .map(|n| n as i32)
                .collect()
        })
        .unwrap_or_default();
    if media_ids.is_empty() {
        let mut resp =
            axum::body::Body::from("data: {\"complete\":true,\"total\":0}\n\n").into_response();
        apply_sse_headers(resp.headers_mut());
        return resp;
    }
    // Resolve media files upfront (upstream predict-stream): missing media
    // or missing files are reported as upfront error events and do not
    // count toward `total`.
    let pool_opt = state.pool.read().await.clone();
    let (base_dir, original_dir) = {
        let s = state.settings.read().await;
        (s.base_dir.clone(), s.original_dir())
    };
    let mut file_info: Vec<i32> = Vec::new();
    let mut failed_ids: Vec<i32> = Vec::new();
    let mut existing_map: HashMap<i32, HashSet<String>> = HashMap::new();
    if let Some(pool) = pool_opt.as_ref() {
        let tags_map = crate::api::fetch_media_tags(pool, &media_ids).await;
        for (mid, tags) in tags_map {
            existing_map.insert(
                mid,
                tags.iter().map(|t| t.row.name.to_lowercase()).collect(),
            );
        }
        let basics = ai_tagger::fetch_media_basics(pool, &media_ids).await;
        for media_id in &media_ids {
            match basics.get(media_id) {
                Some(row)
                    if ai_tagger::find_media_file(
                        &original_dir,
                        &row.filename,
                        &row.path,
                        &base_dir,
                    )
                    .is_some() =>
                {
                    file_info.push(*media_id);
                }
                _ => failed_ids.push(*media_id),
            }
        }
    } else {
        file_info = media_ids.clone();
    }
    let effective_model = if ext_enabled {
        let provider =
            ext_str_of(&ext, "provider", ai_tagger::PROVIDER_BLOMBOORU_TAGGER).to_string();
        if provider == ai_tagger::PROVIDER_BLOMBOORU_TAGGER {
            let m = pp.model_name.trim().to_string();
            if !m.is_empty() {
                m
            } else {
                ext_str_of(&ext, "model_name", "").to_string()
            }
        } else {
            provider
        }
    } else {
        pp.model_name.clone()
    };
    let (_d1, dedup) = state.settings.read().await.near_duplicate_settings();
    let snapshot = ai_tagger::build_settings_snapshot(
        &wd,
        &effective_model,
        pp.general_threshold,
        pp.character_threshold,
        pp.hide_rating_tags,
        pp.character_tags_first,
        dedup,
    );
    let stream_id = ai_tagger::register_foreground_stream(&media_ids, snapshot);

    // True SSE streaming (upstream `generate()`): events are sent as each
    // media/frame completes instead of buffering the whole response.
    // Frame progress (`frame_progress` events) and in-flight checkpoints
    // feed promotion to a background job without losing partial work.
    let (tx, rx) = tokio::sync::mpsc::unbounded_channel::<Value>();
    let stop_heartbeat = Arc::new(std::sync::atomic::AtomicBool::new(false));
    {
        let tx_hb = tx.clone();
        let stop_hb = stop_heartbeat.clone();
        tokio::spawn(async move {
            let mut ticks = 0u32;
            loop {
                tokio::time::sleep(std::time::Duration::from_secs(1)).await;
                if stop_hb.load(std::sync::atomic::Ordering::SeqCst) {
                    break;
                }
                ticks += 1;
                if ticks >= 10 {
                    ticks = 0;
                    if tx_hb
                        .send(Value::String(": heartbeat\n\n".to_string()))
                        .is_err()
                    {
                        break;
                    }
                }
            }
        });
    }
    let state2 = state.clone();
    tokio::spawn(async move {
        let _ = tx.send(Value::String(": heartbeat\n\n".to_string()));
        let _ = tx.send(json!({"type": "session", "stream_id": stream_id}));
        for media_id in &failed_ids {
            ai_tagger::stream_record_error(&stream_id, *media_id, "File not found");
            let _ = tx.send(json!({
                "type": "error", "media_id": media_id, "error": "File not found",
            }));
        }
        let total = file_info.len();
        let mut processed = 0usize;
        let mut promoted = false;
        if !file_info.is_empty() {
            let mut idx = 0usize;
            while idx < file_info.len() {
                if ai_tagger::stream_is_promoted(&stream_id) {
                    promoted = true;
                    break;
                }
                let end = (idx + ai_tagger::STILL_BATCH_CHUNK).min(file_info.len());
                let chunk = &file_info[idx..end];
                let outcomes = ai_tagger::predict_stills_batch(&state2, chunk, &pp).await;
                for (media_id, outcome) in chunk.iter().zip(outcomes.into_iter()) {
                    match outcome {
                        ai_tagger::BatchedPredictOutcome::Ok(tags, _used) => {
                            processed += 1;
                            let cur = existing_map.get(media_id).cloned().unwrap_or_default();
                            let has_new = tags
                                .iter()
                                .any(|t| !cur.contains(&t.name.replace(' ', "_").to_lowercase()));
                            ai_tagger::stream_record_result(&stream_id, *media_id, &tags, has_new);
                            let _ = tx.send(json!({
                                "type": "result",
                                "media_id": media_id,
                                "tags": tags.iter().map(|t| t.to_value()).collect::<Vec<_>>(),
                                "progress": processed,
                                "total": total,
                            }));
                        }
                        ai_tagger::BatchedPredictOutcome::Err(
                            ai_tagger::PredictError::Http(_s, detail),
                        ) => {
                            ai_tagger::stream_record_error(&stream_id, *media_id, &detail);
                            let _ = tx.send(json!({
                                "type": "error", "media_id": media_id, "error": detail,
                            }));
                        }
                        ai_tagger::BatchedPredictOutcome::Fallback => {
                            let mut media_pp = pp.clone();
                            {
                                let tx_prog = tx.clone();
                                let mid = *media_id;
                                media_pp.on_frame_progress =
                                    Some(Arc::new(move |done: i64, frames_total: i64| {
                                        let _ = tx_prog.send(json!({
                                            "type": "frame_progress",
                                            "media_id": mid,
                                            "frames_done": done,
                                            "frames_total": frames_total,
                                        }));
                                    }));
                            }
                            {
                                let sid = stream_id.clone();
                                let mid = *media_id;
                                media_pp.on_frame_checkpoint = Some(Arc::new(
                                    move |ckpt: ai_tagger::FrameCheckpoint| match ckpt {
                                        ai_tagger::FrameCheckpoint::Local {
                                            timestamps,
                                            scores,
                                        } => {
                                            ai_tagger::stream_update_local_checkpoint(
                                                &sid, mid, &timestamps, &scores,
                                            );
                                        }
                                        ai_tagger::FrameCheckpoint::External(ec) => {
                                            ai_tagger::stream_update_external_checkpoint(
                                                &sid,
                                                mid,
                                                &ec.timestamps,
                                                &ec.frame_tags,
                                            );
                                        }
                                    },
                                ));
                            }
                            match ai_tagger::predict_media(&state2, *media_id, &media_pp, None)
                                .await
                            {
                                Ok((tags, _used)) => {
                                    processed += 1;
                                    let cur =
                                        existing_map.get(media_id).cloned().unwrap_or_default();
                                    let has_new = tags.iter().any(|t| {
                                        !cur.contains(&t.name.replace(' ', "_").to_lowercase())
                                    });
                                    ai_tagger::stream_record_result(
                                        &stream_id, *media_id, &tags, has_new,
                                    );
                                    let _ = tx.send(json!({
                                        "type": "result",
                                        "media_id": media_id,
                                        "tags": tags.iter().map(|t| t.to_value()).collect::<Vec<_>>(),
                                        "progress": processed,
                                        "total": total,
                                    }));
                                }
                                Err(ai_tagger::PredictError::Http(_s, detail)) => {
                                    ai_tagger::stream_record_error(
                                        &stream_id, *media_id, &detail,
                                    );
                                    let _ = tx.send(json!({
                                        "type": "error", "media_id": media_id, "error": detail,
                                    }));
                                }
                            }
                        }
                    }
                }
                idx = end;
                if ai_tagger::stream_is_promoted(&stream_id) {
                    promoted = true;
                    break;
                }
            }
        }
        if !promoted {
            let _ = tx.send(json!({"type": "complete", "total": processed}));
        }
        stop_heartbeat.store(true, std::sync::atomic::Ordering::SeqCst);
        ai_tagger::unregister_foreground_stream(&stream_id);
    });

    let stream = ChanStream { rx, done: false };
    let body = axum::body::Body::from_stream(stream);
    let mut resp = body.into_response();
    apply_sse_headers(resp.headers_mut());
    resp
}

pub async fn ai_tagger_external_test_connection(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Query(params): Query<HashMap<String, String>>,
    Json(req): Json<Value>,
) -> Response {
    if let Err(r) = admin_strict_auth(&state, &headers, &params).await {
        return r;
    }
    let wd = state.settings.read().await.wd_tagger_settings();
    let saved_ext = wd.get("external").cloned().unwrap_or_else(|| json!({}));
    let provider_hint = req
        .get("provider")
        .and_then(Value::as_str)
        .map(|s| s.to_string())
        .or_else(|| {
            saved_ext
                .get("provider")
                .and_then(Value::as_str)
                .map(|s| s.to_string())
        })
        .unwrap_or_else(|| ai_tagger::PROVIDER_BLOMBOORU_TAGGER.to_string());
    let merged = match ai_tagger::merge_external_settings(&saved_ext, &req) {
        Ok(m) => m,
        Err(e) => {
            return Json(json!({
                "success": false,
                "provider": provider_hint,
                "message_key": e.message_key(),
                "error": e.detail(),
            }))
            .into_response()
        }
    };
    if let Err(e) = ai_tagger::validate_external_url(ext_str_of(&merged, "url", "")) {
        return Json(json!({
            "success": false,
            "provider": provider_hint,
            "message_key": e.message_key(),
            "error": e.detail(),
        }))
        .into_response();
    }
    let test_img = load_no_thumbnail(&state).unwrap_or_else(|_| {
        image::DynamicImage::ImageRgb8(image::RgbImage::from_pixel(
            64,
            64,
            image::Rgb([255u8, 255, 255]),
        ))
    });
    let png = ai_tagger::encode_frame_png(&test_img, 768);
    match ai_tagger::test_external_connection(&merged, Some(&png)).await {
        Ok(mut res) => {
            if let Some(models) = res.get("remote_models").and_then(Value::as_array).cloned() {
                let ext_ms = merged
                    .get("model_settings")
                    .cloned()
                    .unwrap_or_else(|| json!({}));
                let merged_models: Vec<Value> = models
                    .into_iter()
                    .map(|m| merge_remote_model_descriptor(m, &ext_ms))
                    .collect();
                if let Some(obj) = res.as_object_mut() {
                    obj.insert("remote_models".into(), json!(merged_models));
                }
            }
            Json(res).into_response()
        }
        Err(e) => Json(json!({
            "success": false,
            "provider": ext_str_of(&merged, "provider", &provider_hint),
            "message_key": e.message_key(),
            "error": e.detail(),
        }))
        .into_response(),
    }
}

pub async fn ai_tagger_model_delete(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(model_name): Path<String>,
    Query(params): Query<HashMap<String, String>>,
) -> Response {
    if let Err(r) = admin_strict_auth(&state, &headers, &params).await {
        return r;
    }
    let jobs_dir = state.settings.read().await.ai_tagger_jobs_dir();
    if ai_tagger::job_model_in_use(&jobs_dir, &model_name) {
        return err(
            StatusCode::CONFLICT,
            "admin.ai_tagger.error_model_in_use_by_job",
        );
    }
    let (ctx, wd) = ai_ctx(&state).await;
    let ext = wd.get("external").cloned().unwrap_or_else(|| json!({}));
    if ext.get("enabled").and_then(Value::as_bool).unwrap_or(false) {
        let provider = ext_str_of(&ext, "provider", ai_tagger::PROVIDER_BLOMBOORU_TAGGER);
        if provider != ai_tagger::PROVIDER_BLOMBOORU_TAGGER {
            return err(
                StatusCode::BAD_REQUEST,
                "admin.ai_tagger.error_external_unsupported_action",
            );
        }
        return match ai_tagger::blombooru_delete_model(&ext, &model_name).await {
            Ok(remote) => {
                let mut current = wd.clone();
                let mut current_ext = ext.clone();
                let mut changed = false;
                if let Some(ms) = current_ext
                    .get("model_settings")
                    .and_then(Value::as_object)
                    .cloned()
                {
                    if ms.contains_key(&model_name) {
                        let mut ms2 = ms.clone();
                        ms2.remove(&model_name);
                        if let Some(obj) = current_ext.as_object_mut() {
                            obj.insert("model_settings".into(), json!(ms2));
                        }
                        changed = true;
                    }
                }
                if ext_str_of(&current_ext, "model_name", "") == model_name {
                    if let Some(obj) = current_ext.as_object_mut() {
                        obj.insert("model_name".into(), json!(""));
                    }
                    changed = true;
                }
                if changed {
                    if let Some(obj) = current.as_object_mut() {
                        obj.insert("external".into(), current_ext.clone());
                    }
                    let mut s = state.settings.write().await;
                    s.save_settings(json!({"wd_tagger": current}));
                }
                Json(json!({
                    "success": true,
                    "model_name": model_name,
                    "is_custom": remote.get("is_custom").and_then(Value::as_bool).unwrap_or(ai_tagger::is_custom_model_id(&model_name)),
                    "active_model": ext_str_of(&current_ext, "model_name", ""),
                }))
                .into_response()
            }
            Err(e) => ext_http_error(e, true),
        };
    }

    if !ai_tagger::is_valid_model(&ctx, &model_name) {
        return err(
            StatusCode::BAD_REQUEST,
            "admin.ai_tagger.error_unknown_model",
        );
    }
    if ai_tagger::is_custom_model_id(&model_name) {
        state.ai_tagger.unload_model(Some(&model_name));
        return match ai_tagger::custom_delete_model(&ctx, &model_name) {
            Ok(_) => {
                let mut current = wd.clone();
                let mut changed = false;
                if let Some(ms) = current
                    .get("model_settings")
                    .and_then(Value::as_object)
                    .cloned()
                {
                    if ms.contains_key(&model_name) {
                        let mut ms2 = ms.clone();
                        ms2.remove(&model_name);
                        if let Some(obj) = current.as_object_mut() {
                            obj.insert("model_settings".into(), json!(ms2));
                        }
                        changed = true;
                    }
                }
                if current.get("model_name").and_then(Value::as_str) == Some(model_name.as_str()) {
                    if let Some(obj) = current.as_object_mut() {
                        obj.insert("model_name".into(), json!(ai_tagger::DEFAULT_MODEL_NAME));
                    }
                    changed = true;
                }
                if changed {
                    let mut s = state.settings.write().await;
                    s.save_settings(json!({"wd_tagger": current}));
                }
                Json(json!({
                    "success": true,
                    "model_name": model_name,
                    "is_custom": true,
                    "active_model": resolve_valid_active_model(&ctx, current.get("model_name").and_then(Value::as_str)),
                }))
                .into_response()
            }
            Err(_) => err(
                StatusCode::NOT_FOUND,
                &format!("Custom model '{model_name}' not found."),
            ),
        };
    }
    if state.ai_tagger.is_downloading(&model_name) {
        return err(
            StatusCode::CONFLICT,
            "Cannot delete a model that is currently downloading.",
        );
    }
    match ai_tagger::delete_builtin_model(&ctx, &model_name) {
        Ok(true) => {
            state.ai_tagger.unload_model(Some(&model_name));
            let active = wd
                .get("model_name")
                .and_then(Value::as_str)
                .unwrap_or(ai_tagger::DEFAULT_MODEL_NAME)
                .to_string();
            Json(json!({
                "success": true,
                "model_name": model_name,
                "is_custom": false,
                "active_model": active,
            }))
            .into_response()
        }
        Ok(false) => err(
            StatusCode::NOT_FOUND,
            &format!("Model '{model_name}' is not downloaded."),
        ),
        Err(e) => err(StatusCode::INTERNAL_SERVER_ERROR, &e),
    }
}

pub async fn ai_tagger_download(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(model_name): Path<String>,
    Query(params): Query<HashMap<String, String>>,
) -> Response {
    if let Err(r) = admin_strict_auth(&state, &headers, &params).await {
        return r;
    }
    let (ctx, wd) = ai_ctx(&state).await;
    let ext = wd.get("external").cloned().unwrap_or_else(|| json!({}));
    if ext.get("enabled").and_then(Value::as_bool).unwrap_or(false) {
        let provider = ext_str_of(&ext, "provider", ai_tagger::PROVIDER_BLOMBOORU_TAGGER);
        if provider != ai_tagger::PROVIDER_BLOMBOORU_TAGGER {
            return err(
                StatusCode::BAD_REQUEST,
                "admin.ai_tagger.error_external_unsupported_action",
            );
        }
        return match ai_tagger::blombooru_download_buffered(&ext, &model_name).await {
            Ok(text) => {
                let mut resp = axum::body::Body::from(text).into_response();
                apply_sse_headers(resp.headers_mut());
                resp
            }
            Err(e) => ext_http_error(e, false),
        };
    }
    if ai_tagger::is_custom_model_id(&model_name) {
        return err(
            StatusCode::BAD_REQUEST,
            "Custom models are stored locally and cannot be downloaded.",
        );
    }
    if ai_tagger::builtin_repo(&model_name).is_none() {
        return err(
            StatusCode::BAD_REQUEST,
            "admin.ai_tagger.error_unknown_model",
        );
    }
    let svc = state.ai_tagger.clone();
    let (task, is_new) = svc.register_download(&model_name);
    if is_new {
        let svc2 = svc.clone();
        let ctx2 = ctx.clone();
        let wd2 = wd.clone();
        let mdl = model_name.clone();
        let task2 = task.clone();
        tokio::spawn(async move {
            let r =
                ai_tagger::download_model_http(svc2.clone(), ctx2, wd2, &mdl, task2.clone()).await;
            task2.done.store(true, std::sync::atomic::Ordering::SeqCst);
            svc2.unregister_download(&mdl);
            if let Err(e) = r {
                tracing::error!("AI tagger model download failed: {e}");
            }
        });
    }
    let rx = task.subscribe();
    let stream = ChanStream { rx, done: false };
    let body = axum::body::Body::from_stream(stream);
    let mut resp = body.into_response();
    apply_sse_headers(resp.headers_mut());
    resp
}

fn apply_sse_headers(headers: &mut HeaderMap) {
    headers.insert(header::CONTENT_TYPE, "text/event-stream".parse().unwrap());
    headers.insert(header::CACHE_CONTROL, "no-cache".parse().unwrap());
    headers.insert(header::CONNECTION, "keep-alive".parse().unwrap());
    headers.insert("X-Accel-Buffering", "no".parse().unwrap());
}

pub async fn ai_tagger_download_cancel(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(model_name): Path<String>,
    Query(params): Query<HashMap<String, String>>,
) -> Response {
    if let Err(r) = admin_strict_auth(&state, &headers, &params).await {
        return r;
    }
    let wd = state.settings.read().await.wd_tagger_settings();
    let ext = wd.get("external").cloned().unwrap_or_else(|| json!({}));
    if ext.get("enabled").and_then(Value::as_bool).unwrap_or(false) {
        let provider = ext_str_of(&ext, "provider", ai_tagger::PROVIDER_BLOMBOORU_TAGGER);
        if provider != ai_tagger::PROVIDER_BLOMBOORU_TAGGER {
            return err(
                StatusCode::BAD_REQUEST,
                "admin.ai_tagger.error_external_unsupported_action",
            );
        }
        return match ai_tagger::blombooru_cancel(
            &ext,
            &format!("/v1/download/{}/cancel", model_name),
        )
        .await
        {
            Ok(_) => Json(json!({"success": true})).into_response(),
            Err(e) => ext_http_error(e, false),
        };
    }
    state.ai_tagger.cancel_download(&model_name);
    Json(json!({"success": true})).into_response()
}

pub async fn ai_tagger_cancel_downloads(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Query(params): Query<HashMap<String, String>>,
) -> Response {
    if let Err(r) = admin_strict_auth(&state, &headers, &params).await {
        return r;
    }
    let wd = state.settings.read().await.wd_tagger_settings();
    let ext = wd.get("external").cloned().unwrap_or_else(|| json!({}));
    if ext.get("enabled").and_then(Value::as_bool).unwrap_or(false) {
        let provider = ext_str_of(&ext, "provider", ai_tagger::PROVIDER_BLOMBOORU_TAGGER);
        if provider != ai_tagger::PROVIDER_BLOMBOORU_TAGGER {
            return err(
                StatusCode::BAD_REQUEST,
                "admin.ai_tagger.error_external_unsupported_action",
            );
        }
        return match ai_tagger::blombooru_cancel(&ext, "/v1/cancel-download").await {
            Ok(_) => Json(json!({"success": true})).into_response(),
            Err(e) => ext_http_error(e, false),
        };
    }
    state.ai_tagger.cancel_all_downloads();
    Json(json!({"success": true})).into_response()
}

pub async fn ai_tagger_custom_model_upload(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Query(params): Query<HashMap<String, String>>,
    mut multipart: Multipart,
) -> Response {
    if let Err(r) = admin_strict_auth(&state, &headers, &params).await {
        return r;
    }
    let (ctx, wd) = ai_ctx(&state).await;
    let ext = wd.get("external").cloned().unwrap_or_else(|| json!({}));
    let ext_enabled = ext.get("enabled").and_then(Value::as_bool).unwrap_or(false);

    if ext_enabled {
        let provider = ext_str_of(&ext, "provider", ai_tagger::PROVIDER_BLOMBOORU_TAGGER);
        if provider != ai_tagger::PROVIDER_BLOMBOORU_TAGGER {
            return err(
                StatusCode::BAD_REQUEST,
                "admin.ai_tagger.error_external_unsupported_action",
            );
        }
        let mut files: Vec<(String, Vec<u8>, String)> = Vec::new();
        let mut seen: HashSet<String> = HashSet::new();
        let mut display_name = String::new();
        while let Ok(Some(field)) = multipart.next_field().await {
            let fname = field.name().map(|s| s.to_string());
            match fname.as_deref() {
                Some("name") => {
                    display_name = field.text().await.unwrap_or_default();
                }
                Some("files") => {
                    let raw_name = field.file_name().map(|s| s.to_string()).unwrap_or_default();
                    let safe = match ai_tagger::classify_uploaded_filename(&raw_name) {
                        Ok((s, _)) => s,
                        Err(e) => return err(StatusCode::BAD_REQUEST, &e),
                    };
                    if !seen.insert(safe.to_lowercase()) {
                        return err(StatusCode::BAD_REQUEST, "notifications.upload_failed");
                    }
                    let ctype = field
                        .content_type()
                        .map(|s| s.to_string())
                        .unwrap_or_else(|| "application/octet-stream".into());
                    let bytes = match field.bytes().await {
                        Ok(b) if !b.is_empty() => b.to_vec(),
                        _ => return err(StatusCode::BAD_REQUEST, "notifications.upload_failed"),
                    };
                    files.push((safe, bytes, ctype));
                }
                _ => {
                    let _ = field.bytes().await;
                }
            }
        }
        if files.is_empty() {
            return err(
                StatusCode::BAD_REQUEST,
                "admin.ai_tagger.select_onnx_and_labels_error",
            );
        }
        return match ai_tagger::blombooru_upload_custom_model(&ext, &files, &display_name).await {
            Ok(v) => (StatusCode::CREATED, Json(v)).into_response(),
            Err(e) => ext_http_error(e, false),
        };
    }

    // Local: stream fields into a staging directory.
    let staging = match ai_tagger::create_staging_dir(&ctx) {
        Ok(d) => d,
        Err(e) => return err(StatusCode::INTERNAL_SERVER_ERROR, &e),
    };
    let mut seen: HashSet<String> = HashSet::new();
    let mut display_name = String::new();
    let mut any_file = false;
    let mut result_status: Option<Response> = None;
    while let Ok(Some(mut field)) = multipart.next_field().await {
        let fname = field.name().map(|s| s.to_string());
        match fname.as_deref() {
            Some("name") => {
                display_name = field.text().await.unwrap_or_default();
            }
            Some("files") => {
                any_file = true;
                let raw_name = field.file_name().map(|s| s.to_string()).unwrap_or_default();
                let safe = match ai_tagger::classify_uploaded_filename(&raw_name) {
                    Ok((s, _)) => s,
                    Err(e) => {
                        result_status = Some(err(StatusCode::BAD_REQUEST, &e));
                        break;
                    }
                };
                if !seen.insert(safe.to_lowercase()) {
                    result_status = Some(err(
                        StatusCode::BAD_REQUEST,
                        &format!("Duplicate filename in upload: '{safe}'"),
                    ));
                    break;
                }
                let dest = staging.join(&safe);
                let mut out_file = match std::fs::File::create(&dest) {
                    Ok(f) => f,
                    Err(e) => {
                        result_status =
                            Some(err(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string()));
                        break;
                    }
                };
                use std::io::Write as _;
                let mut written: usize = 0;
                let mut chunk_err = false;
                while let Ok(Some(chunk)) = field.chunk().await {
                    if out_file.write_all(&chunk).is_err() {
                        chunk_err = true;
                        break;
                    }
                    written += chunk.len();
                }
                if chunk_err || written == 0 {
                    result_status = Some(err(
                        StatusCode::BAD_REQUEST,
                        &format!("Uploaded file '{safe}' is empty."),
                    ));
                    break;
                }
            }
            _ => {
                let _ = field.bytes().await;
            }
        }
    }
    if let Some(r) = result_status {
        ai_tagger::cleanup_staging_dir(&staging);
        return r;
    }
    if !any_file {
        ai_tagger::cleanup_staging_dir(&staging);
        return err(
            StatusCode::BAD_REQUEST,
            "admin.ai_tagger.select_onnx_and_labels_error",
        );
    }
    let ctx2 = ctx.clone();
    let name2 = display_name.clone();
    let staging2 = staging.clone();
    let installed = tokio::task::spawn_blocking(move || {
        ai_tagger::install_custom_model(&ctx2, &staging2, &name2)
    })
    .await;
    ai_tagger::cleanup_staging_dir(&staging);
    match installed {
        Ok(Ok((entry, warnings))) => {
            let model_id = entry
                .get("id")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string();
            let current = state.ai_tagger.current_model();
            let descriptor =
                ai_tagger::build_model_descriptor(&ctx, &wd, &model_id, current.as_deref(), None)
                    .unwrap_or(entry);
            (
                StatusCode::CREATED,
                Json(json!({
                    "success": true,
                    "model": descriptor,
                    "warnings": warnings,
                })),
            )
                .into_response()
        }
        Ok(Err(e)) => err(StatusCode::BAD_REQUEST, &e),
        Err(e) => err(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string()),
    }
}

// ---------------- AI tagger background jobs ----------------

pub async fn ai_tagger_job_create(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Query(params): Query<HashMap<String, String>>,
    Json(req): Json<Value>,
) -> Response {
    if let Err(r) = admin_auth(&state, &headers, &params).await {
        return r;
    }
    let (ctx, wd) = ai_ctx(&state).await;
    let ext = wd.get("external").cloned().unwrap_or_else(|| json!({}));
    let requested_model = req
        .get("model_name")
        .and_then(Value::as_str)
        .unwrap_or(ai_tagger::DEFAULT_MODEL_NAME)
        .to_string();
    let effective_model = if ext.get("enabled").and_then(Value::as_bool).unwrap_or(false) {
        if let Err(e) = ai_tagger::validate_external_url(ext_str_of(&ext, "url", "")) {
            return err(StatusCode::BAD_REQUEST, e.message_key());
        }
        let provider =
            ext_str_of(&ext, "provider", ai_tagger::PROVIDER_BLOMBOORU_TAGGER).to_string();
        let m = if provider == ai_tagger::PROVIDER_BLOMBOORU_TAGGER {
            let m = requested_model.trim().to_string();
            if m.is_empty() {
                ext_str_of(&ext, "model_name", "").trim().to_string()
            } else {
                m
            }
        } else {
            String::new()
        };
        if provider == ai_tagger::PROVIDER_BLOMBOORU_TAGGER && m.is_empty() {
            return err(
                StatusCode::BAD_REQUEST,
                "admin.ai_tagger.error_external_model_required",
            );
        }
        if provider == ai_tagger::PROVIDER_BLOMBOORU_TAGGER {
            m
        } else {
            provider
        }
    } else {
        if !ai_tagger::is_valid_model(&ctx, &requested_model) {
            return err(
                StatusCode::BAD_REQUEST,
                "admin.ai_tagger.error_unknown_model",
            );
        }
        if !ai_tagger::is_model_downloaded(&ctx, &requested_model) {
            return err(
                StatusCode::BAD_REQUEST,
                "admin.ai_tagger.error_model_not_downloaded",
            );
        }
        requested_model.clone()
    };
    let media_ids: Vec<i32> = req
        .get("media_ids")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(Value::as_i64)
                .map(|n| n as i32)
                .collect()
        })
        .unwrap_or_default();
    if media_ids.is_empty() {
        return err(StatusCode::BAD_REQUEST, "bulk_modal.manual.empty_message");
    }
    let general = req_f64(&req, "general_threshold", 0.35);
    let character = req_f64(&req, "character_threshold", 0.85);
    let hide_rating = req_bool(&req, "hide_rating_tags", true);
    let char_first = req_bool(&req, "character_tags_first", true);
    let (_e, dedup) = state.settings.read().await.near_duplicate_settings();
    let snapshot = ai_tagger::build_settings_snapshot(
        &wd,
        &effective_model,
        general,
        character,
        hide_rating,
        char_first,
        dedup,
    );
    let initial_results = req
        .get("completed_results")
        .and_then(Value::as_array)
        .cloned();
    let jobs_dir = state.settings.read().await.ai_tagger_jobs_dir();
    match ai_tagger::create_job_files(
        &jobs_dir,
        &media_ids,
        snapshot,
        initial_results.as_deref(),
        None,
        None,
    ) {
        Ok(job) => {
            if job.get("status").and_then(Value::as_str) == Some("queued") {
                if let Some(id) = job.get("id").and_then(Value::as_str).map(|s| s.to_string()) {
                    ai_tagger::enqueue_job(&state, &id);
                }
            }
            (
                StatusCode::CREATED,
                Json(json!({"success": true, "job": job})),
            )
                .into_response()
        }
        Err(e) => err(StatusCode::BAD_REQUEST, &e),
    }
}

pub async fn ai_tagger_job_promote(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(stream_id): Path<String>,
    Query(params): Query<HashMap<String, String>>,
) -> Response {
    if let Err(r) = admin_auth(&state, &headers, &params).await {
        return r;
    }
    match ai_tagger::promote_stream_async(&state, &stream_id).await {
        Ok(job) => (
            StatusCode::CREATED,
            Json(json!({"success": true, "job": job})),
        )
            .into_response(),
        Err(ai_tagger::PromoteError::NotFound) => err(
            StatusCode::NOT_FOUND,
            "admin.ai_tagger.error_session_not_found",
        ),
        Err(ai_tagger::PromoteError::Other(e)) => err(StatusCode::BAD_REQUEST, &e),
    }
}

pub async fn ai_tagger_job_get(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(job_id): Path<String>,
    Query(params): Query<HashMap<String, String>>,
) -> Response {
    if let Err(r) = admin_auth(&state, &headers, &params).await {
        return r;
    }
    let jobs_dir = state.settings.read().await.ai_tagger_jobs_dir();
    match ai_tagger::read_job_meta(&jobs_dir, &job_id) {
        Some(meta) => Json(meta).into_response(),
        None => err(StatusCode::NOT_FOUND, "admin.ai_tagger.error_job_not_found"),
    }
}

pub async fn ai_tagger_job_results(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(job_id): Path<String>,
    Query(params): Query<HashMap<String, String>>,
) -> Response {
    if let Err(r) = admin_auth(&state, &headers, &params).await {
        return r;
    }
    let jobs_dir = state.settings.read().await.ai_tagger_jobs_dir();
    // Parsing the full results.jsonl is blocking file I/O: run it off the
    // async runtime, and optionally page the results array (?limit=&offset=)
    // without changing the default full response.
    let data = tokio::task::spawn_blocking(move || ai_tagger::get_job_results(&jobs_dir, &job_id))
        .await
        .unwrap_or(None);
    let limit = params.get("limit").and_then(|v| v.parse::<usize>().ok());
    let offset = params
        .get("offset")
        .and_then(|v| v.parse::<usize>().ok())
        .unwrap_or(0);
    match data {
        Some(mut data) => {
            if let Some(limit) = limit {
                if let Some(arr) = data.get_mut("results").and_then(Value::as_array_mut) {
                    let total = arr.len();
                    *arr = arr.iter().skip(offset).take(limit).cloned().collect();
                    if let Some(obj) = data.as_object_mut() {
                        obj.insert("results_total".into(), json!(total));
                        obj.insert("offset".into(), json!(offset));
                    }
                }
            }
            Json(data).into_response()
        }
        None => err(StatusCode::NOT_FOUND, "admin.ai_tagger.error_job_not_found"),
    }
}

pub async fn ai_tagger_job_cancel(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(job_id): Path<String>,
    Query(params): Query<HashMap<String, String>>,
) -> Response {
    if let Err(r) = admin_auth(&state, &headers, &params).await {
        return r;
    }
    let jobs_dir = state.settings.read().await.ai_tagger_jobs_dir();
    match ai_tagger::cancel_job(&jobs_dir, &job_id) {
        Some(job) => Json(json!({"success": true, "job": job})).into_response(),
        None => err(StatusCode::NOT_FOUND, "admin.ai_tagger.error_job_not_found"),
    }
}

pub async fn ai_tagger_job_resume(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(job_id): Path<String>,
    Query(params): Query<HashMap<String, String>>,
) -> Response {
    if let Err(r) = admin_auth(&state, &headers, &params).await {
        return r;
    }
    match ai_tagger::resume_job(&state, &job_id).await {
        Ok(job) => Json(json!({"success": true, "job": job})).into_response(),
        Err(e) if e == "admin.ai_tagger.error_job_not_found" => err(StatusCode::NOT_FOUND, &e),
        Err(e) => err(StatusCode::BAD_REQUEST, &e),
    }
}

pub async fn ai_tagger_job_dismiss_banner(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(job_id): Path<String>,
    Query(params): Query<HashMap<String, String>>,
) -> Response {
    if let Err(r) = admin_auth(&state, &headers, &params).await {
        return r;
    }
    let jobs_dir = state.settings.read().await.ai_tagger_jobs_dir();
    match ai_tagger::dismiss_banner(&jobs_dir, &job_id) {
        Some(job) => Json(json!({"success": true, "job": job})).into_response(),
        None => err(StatusCode::NOT_FOUND, "admin.ai_tagger.error_job_not_found"),
    }
}

pub async fn ai_tagger_job_delete(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(job_id): Path<String>,
    Query(params): Query<HashMap<String, String>>,
) -> Response {
    if let Err(r) = admin_auth(&state, &headers, &params).await {
        return r;
    }
    let jobs_dir = state.settings.read().await.ai_tagger_jobs_dir();
    match ai_tagger::delete_job(&jobs_dir, &job_id) {
        Ok(()) => Json(json!({"success": true, "job_id": job_id})).into_response(),
        Err(ai_tagger::DeleteJobError::NotFound) => {
            err(StatusCode::NOT_FOUND, "admin.ai_tagger.error_job_not_found")
        }
        Err(ai_tagger::DeleteJobError::Active) => err(
            StatusCode::CONFLICT,
            "admin.ai_tagger.error_job_delete_active",
        ),
    }
}
