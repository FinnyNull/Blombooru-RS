//! P2 write path (tags + albums): admin tag CRUD/merge/bulk operations,
//! CSV import, alias/rating simulation jobs, and album CRUD, membership,
//! reorder, recalculate and prune. Shapes/semantics mirror upstream
//! `routes/admin/tags.py` and `routes/albums.py` (+ `utils/album_utils.py`).

use crate::api::pool;
use crate::maintenance::{
    background_wanted, base_idle, finish_job, job_status, now_iso, try_start_job,
};
use crate::models::{AlbumRow, ALBUM_COLS};
use crate::write::{escalate, invalidate_all, recount_tags};
use crate::AppState;
use axum::extract::{Multipart, Path, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde_json::{json, Value};
use sqlx::PgPool;
use std::collections::{HashMap, HashSet};
use std::sync::Arc;

const CATEGORIES: &[&str] = &["general", "artist", "character", "copyright", "meta"];
const VALID_ALBUM_SORTS: &[&str] = &[
    "uploaded_at",
    "custom_date",
    "filename",
    "file_size",
    "file_type",
    "tag_count",
    "random",
    "last_modified",
    "manual",
];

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

async fn admin_strict(
    state: &Arc<AppState>,
    headers: &HeaderMap,
    params: &HashMap<String, String>,
) -> Result<String, Response> {
    crate::write::require_strict_admin(state, headers, params).await
}

fn tag_ids(payload: &Value) -> Vec<i32> {
    payload
        .get("tag_ids")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(Value::as_i64)
                .map(|v| v as i32)
                .collect()
        })
        .unwrap_or_default()
}

/// Upstream `normalize_tag_rating`: "none"/""/null -> None (SQL NULL).
fn normalize_tag_rating(v: Option<&Value>) -> Result<Option<&'static str>, Response> {
    match v {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) => match s.trim().to_lowercase().as_str() {
            "none" | "" => Ok(None),
            "safe" => Ok(Some("safe")),
            "questionable" => Ok(Some("questionable")),
            "explicit" => Ok(Some("explicit")),
            other => Err(err(
                StatusCode::BAD_REQUEST,
                &format!("Invalid Tag Rating: '{}'. Accepted values: 'none', 'safe', 'questionable', 'explicit'.", other),
            )),
        },
        Some(other) => Err(err(
            StatusCode::BAD_REQUEST,
            &format!("Invalid Tag Rating: '{}'. Accepted values: 'none', 'safe', 'questionable', 'explicit'.", other),
        )),
    }
}

async fn fetch_tag(pool: &PgPool, id: i32) -> Option<(i32, String, String, Option<String>, i64)> {
    sqlx::query_as(
        "SELECT id, name, category::text, rating::text, COALESCE(post_count, 0)::bigint \
         FROM blombooru_tags WHERE id = $1",
    )
    .bind(id)
    .fetch_optional(pool)
    .await
    .ok()
    .flatten()
}

async fn tag_aliases(pool: &PgPool, tag_id: i32) -> Vec<String> {
    sqlx::query_scalar(
        "SELECT alias_name FROM blombooru_tag_aliases WHERE target_tag_id = $1 ORDER BY alias_name",
    )
    .bind(tag_id)
    .fetch_all(pool)
    .await
    .unwrap_or_default()
}

async fn tag_json(pool: &PgPool, id: i32) -> Option<Value> {
    let (id, name, category, rating, post_count) = fetch_tag(pool, id).await?;
    Some(json!({
        "id": id,
        "name": name,
        "category": category,
        "rating": rating.unwrap_or_else(|| "none".into()),
        "post_count": post_count,
        "aliases": tag_aliases(pool, id).await,
    }))
}

// ---------------------------------------------------------------------------
// Tags: get / update / delete / merge
// ---------------------------------------------------------------------------

pub async fn admin_tag_get(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(id): Path<i32>,
    Query(params): Query<HashMap<String, String>>,
) -> Response {
    if let Err(r) = admin_strict(&state, &headers, &params).await {
        return r;
    }
    let pool = match pool(&state).await {
        Ok(p) => p,
        Err(r) => return r,
    };
    match tag_json(&pool, id).await {
        Some(v) => Json(v).into_response(),
        None => err(StatusCode::NOT_FOUND, "error_tag_not_found"),
    }
}

pub async fn admin_tag_put(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(id): Path<i32>,
    Query(params): Query<HashMap<String, String>>,
    Json(payload): Json<Value>,
) -> Response {
    if let Err(r) = admin_strict(&state, &headers, &params).await {
        return r;
    }
    let pool = match pool(&state).await {
        Ok(p) => p,
        Err(r) => return r,
    };
    let Some((_, old_name, old_category, _, _)) = fetch_tag(&pool, id).await else {
        return err(StatusCode::NOT_FOUND, "error_tag_not_found");
    };

    let new_name = match payload.get("name") {
        Some(v) => {
            let n = v.as_str().unwrap_or("").trim().to_lowercase();
            if n.is_empty() {
                return err(StatusCode::BAD_REQUEST, "error_tag_name_empty");
            }
            n
        }
        None => old_name.clone(),
    };
    let new_category = match payload.get("category").and_then(Value::as_str) {
        Some(c) => {
            let c = c.trim().to_lowercase();
            if !CATEGORIES.contains(&c.as_str()) {
                return err(StatusCode::BAD_REQUEST, "Invalid category");
            }
            c
        }
        None => old_category.clone(),
    };
    let new_rating = match normalize_tag_rating(payload.get("rating")) {
        Ok(r) => r,
        Err(resp) => return resp,
    };
    let has_rating = payload
        .as_object()
        .map(|o| o.contains_key("rating"))
        .unwrap_or(false);

    if new_name != old_name {
        let conflict: Option<(i32,)> =
            sqlx::query_as("SELECT id FROM blombooru_tags WHERE name = $1")
                .bind(&new_name)
                .fetch_optional(&pool)
                .await
                .ok()
                .flatten();
        if conflict.is_some() {
            return err(StatusCode::CONFLICT, "error_tag_name_conflict");
        }
        let alias_conflict: Option<(i32,)> =
            sqlx::query_as("SELECT id FROM blombooru_tag_aliases WHERE alias_name = $1")
                .bind(&new_name)
                .fetch_optional(&pool)
                .await
                .ok()
                .flatten();
        if alias_conflict.is_some() {
            return err(StatusCode::CONFLICT, "error_tag_name_conflict");
        }
    }

    // Alias sync (upstream order: validate conflicts before mutating).
    let mut cleaned_aliases: Option<Vec<String>> = None;
    if let Some(arr) = payload.get("aliases").and_then(Value::as_array) {
        let mut seen: HashSet<String> = HashSet::new();
        let mut cleaned = Vec::new();
        for raw in arr {
            let alias = raw
                .as_str()
                .unwrap_or("")
                .trim()
                .to_lowercase()
                .replace(' ', "_");
            if alias.is_empty() || alias == new_name || !seen.insert(alias.clone()) {
                continue;
            }
            cleaned.push(alias);
        }
        let existing = tag_aliases(&pool, id).await;
        for alias in &cleaned {
            if existing.contains(alias) {
                continue;
            }
            let name_clash: Option<(i32,)> =
                sqlx::query_as("SELECT id FROM blombooru_tags WHERE name = $1")
                    .bind(alias)
                    .fetch_optional(&pool)
                    .await
                    .ok()
                    .flatten();
            if name_clash.is_some() {
                return err(
                    StatusCode::CONFLICT,
                    &format!("Alias '{}' conflicts with an existing tag name", alias),
                );
            }
            let other: Option<(i32,)> = sqlx::query_as(
                "SELECT id FROM blombooru_tag_aliases WHERE alias_name = $1 AND target_tag_id <> $2",
            )
            .bind(alias)
            .bind(id)
            .fetch_optional(&pool)
            .await
            .ok()
            .flatten();
            if other.is_some() {
                return err(
                    StatusCode::CONFLICT,
                    &format!("Alias '{}' conflicts with an existing alias", alias),
                );
            }
        }
        cleaned_aliases = Some(cleaned);
    }

    let mut tx = match pool.begin().await {
        Ok(t) => t,
        Err(e) => return err(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string()),
    };
    if has_rating {
        let _ = sqlx::query(
            "UPDATE blombooru_tags SET name = $1, category = $2::tagcategoryenum, rating = $3::ratingenum WHERE id = $4",
        )
        .bind(&new_name)
        .bind(&new_category)
        .bind(new_rating)
        .bind(id)
        .execute(&mut *tx)
        .await;
    } else {
        let _ = sqlx::query(
            "UPDATE blombooru_tags SET name = $1, category = $2::tagcategoryenum WHERE id = $3",
        )
        .bind(&new_name)
        .bind(&new_category)
        .bind(id)
        .execute(&mut *tx)
        .await;
    }
    if let Some(cleaned) = &cleaned_aliases {
        let _ = sqlx::query(
            "DELETE FROM blombooru_tag_aliases WHERE target_tag_id = $1 AND alias_name <> ALL($2)",
        )
        .bind(id)
        .bind(cleaned)
        .execute(&mut *tx)
        .await;
        let existing_now: Vec<String> = sqlx::query_scalar(
            "SELECT alias_name FROM blombooru_tag_aliases WHERE target_tag_id = $1",
        )
        .bind(id)
        .fetch_all(&mut *tx)
        .await
        .unwrap_or_default();
        for alias in cleaned {
            if !existing_now.contains(alias) {
                let _ = sqlx::query(
                    "INSERT INTO blombooru_tag_aliases (alias_name, target_tag_id) VALUES ($1, $2)",
                )
                .bind(alias)
                .bind(id)
                .execute(&mut *tx)
                .await;
            }
        }
    }
    if let Err(e) = tx.commit().await {
        return err(StatusCode::BAD_REQUEST, &e.to_string());
    }
    invalidate_all(&state).await;
    let updated = tag_json(&pool, id).await.unwrap_or_else(|| json!({}));
    Json(json!({
        "old_name": old_name,
        "tag_name": updated.get("name").cloned().unwrap_or_else(|| json!(new_name)),
        "category": updated.get("category").cloned().unwrap_or_else(|| json!(new_category)),
        "rating": updated.get("rating").cloned().unwrap_or_else(|| json!("none")),
        "aliases": updated.get("aliases").cloned().unwrap_or_else(|| json!([])),
    }))
    .into_response()
}

async fn delete_tag_rows(pool: &PgPool, tag_id: i32) {
    let _ = sqlx::query("DELETE FROM blombooru_media_tags WHERE tag_id = $1")
        .bind(tag_id)
        .execute(pool)
        .await;
    let _ = sqlx::query("DELETE FROM blombooru_tag_aliases WHERE target_tag_id = $1")
        .bind(tag_id)
        .execute(pool)
        .await;
    let _ = sqlx::query("DELETE FROM blombooru_implication_targets WHERE tag_id = $1")
        .bind(tag_id)
        .execute(pool)
        .await;
    let _ = sqlx::query("DELETE FROM blombooru_implication_implied WHERE tag_id = $1")
        .bind(tag_id)
        .execute(pool)
        .await;
    let _ = sqlx::query(
        "DELETE FROM blombooru_tag_implications i WHERE \
         NOT EXISTS (SELECT 1 FROM blombooru_implication_targets t WHERE t.implication_id = i.id) \
         OR NOT EXISTS (SELECT 1 FROM blombooru_implication_implied t WHERE t.implication_id = i.id)",
    )
    .execute(pool)
    .await;
    let _ = sqlx::query("DELETE FROM blombooru_tags WHERE id = $1")
        .bind(tag_id)
        .execute(pool)
        .await;
}

pub async fn admin_tag_delete(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(id): Path<i32>,
    Query(params): Query<HashMap<String, String>>,
) -> Response {
    if let Err(r) = admin_strict(&state, &headers, &params).await {
        return r;
    }
    let pool = match pool(&state).await {
        Ok(p) => p,
        Err(r) => return r,
    };
    let Some((_, name, _, _, _)) = fetch_tag(&pool, id).await else {
        return err(StatusCode::NOT_FOUND, "error_tag_not_found");
    };
    delete_tag_rows(&pool, id).await;
    invalidate_all(&state).await;
    Json(json!({
        "message_key": "notifications.admin.tag_deleted",
        "tag_name": name,
    }))
    .into_response()
}

/// Replace source_id/source_name refs inside an implied_by group list with
/// target_id, dropping entries equal to the row's own tag and deduping.
fn replace_in_groups(
    groups: &Value,
    source_id: i32,
    source_name: &str,
    target_id: i32,
    row_tag_id: i32,
) -> Vec<Value> {
    let mut cleaned: Vec<Value> = Vec::new();
    let Some(arr) = groups.as_array() else {
        return cleaned;
    };
    for grp in arr {
        let Some(items) = grp.as_array() else {
            continue;
        };
        let mut new_grp: Vec<i32> = Vec::new();
        for item in items {
            let tid: Option<i32> = if let Some(n) = item.as_i64() {
                Some(if n as i32 == source_id {
                    target_id
                } else {
                    n as i32
                })
            } else if let Some(s) = item.as_str() {
                let s = s.trim().to_lowercase();
                if s == source_name {
                    Some(target_id)
                } else {
                    s.parse::<i32>()
                        .ok()
                        .map(|n| if n == source_id { target_id } else { n })
                }
            } else {
                None
            };
            if let Some(t) = tid {
                if t != row_tag_id && !new_grp.contains(&t) {
                    new_grp.push(t);
                }
            }
        }
        if !new_grp.is_empty() {
            new_grp.sort_unstable();
            let v = json!(new_grp);
            if !cleaned.contains(&v) {
                cleaned.push(v);
            }
        }
    }
    cleaned
}

pub async fn admin_tag_merge(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(id): Path<i32>,
    Query(params): Query<HashMap<String, String>>,
    Json(payload): Json<Value>,
) -> Response {
    if let Err(r) = admin_strict(&state, &headers, &params).await {
        return r;
    }
    let pool = match pool(&state).await {
        Ok(p) => p,
        Err(r) => return r,
    };
    let Some((_, source_name, source_category, source_rating, _)) = fetch_tag(&pool, id).await
    else {
        return err(StatusCode::NOT_FOUND, "Source tag not found");
    };
    let target_name = payload
        .get("target_tag_name")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_lowercase();
    if target_name.is_empty() {
        return err(StatusCode::BAD_REQUEST, "Target tag name cannot be empty");
    }
    if source_name == target_name {
        return err(StatusCode::BAD_REQUEST, "Cannot merge tag into itself");
    }

    let mut tx = match pool.begin().await {
        Ok(t) => t,
        Err(e) => return err(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string()),
    };
    // Get-or-create target tag.
    let target_id: i32 = match sqlx::query_scalar("SELECT id FROM blombooru_tags WHERE name = $1")
        .bind(&target_name)
        .fetch_optional(&mut *tx)
        .await
    {
        Ok(Some(tid)) => tid,
        _ => {
            let _ = sqlx::query("INSERT INTO blombooru_tags (name, category, rating) VALUES ($1, $2::tagcategoryenum, $3::ratingenum)")
                .bind(&target_name)
                .bind(&source_category)
                .bind(&source_rating)
                .execute(&mut *tx)
                .await;
            sqlx::query_scalar("SELECT id FROM blombooru_tags WHERE name = $1")
                .bind(&target_name)
                .fetch_one(&mut *tx)
                .await
                .unwrap_or(-1)
        }
    };
    if target_id < 0 {
        return err(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Failed to create target tag",
        );
    }
    // Inherit source rating when target has none.
    let _ = sqlx::query("UPDATE blombooru_tags SET rating = $1::ratingenum WHERE id = $2 AND rating IS NULL AND $1::ratingenum IS NOT NULL")
        .bind(&source_rating)
        .bind(target_id)
        .execute(&mut *tx)
        .await;
    // 1. Drop any alias named target_name; 2. reassign source aliases.
    let _ = sqlx::query("DELETE FROM blombooru_tag_aliases WHERE alias_name = $1")
        .bind(&target_name)
        .execute(&mut *tx)
        .await;
    let _ = sqlx::query(
        "UPDATE blombooru_tag_aliases SET target_tag_id = $1 \
         WHERE target_tag_id = $2 AND alias_name <> $3 AND alias_name <> $4",
    )
    .bind(target_id)
    .bind(id)
    .bind(&target_name)
    .bind(&source_name)
    .execute(&mut *tx)
    .await;
    let _ = sqlx::query("DELETE FROM blombooru_tag_aliases WHERE alias_name = $1")
        .bind(&source_name)
        .execute(&mut *tx)
        .await;
    let _ = sqlx::query("INSERT INTO blombooru_tag_aliases (alias_name, target_tag_id) VALUES ($1, $2) ON CONFLICT (alias_name) DO NOTHING")
        .bind(&source_name)
        .bind(target_id)
        .execute(&mut *tx)
        .await;

    // Implication rules: repoint source links to target (same side only when
    // not already on either side); delete rules left with an empty side.
    let imp_ids: Vec<i32> = sqlx::query_scalar(
        "SELECT DISTINCT implication_id FROM blombooru_implication_targets WHERE tag_id = $1 \
         UNION SELECT DISTINCT implication_id FROM blombooru_implication_implied WHERE tag_id = $1",
    )
    .bind(id)
    .fetch_all(&mut *tx)
    .await
    .unwrap_or_default();
    for imp_id in imp_ids {
        let targets: Vec<i32> = sqlx::query_scalar(
            "SELECT tag_id FROM blombooru_implication_targets WHERE implication_id = $1",
        )
        .bind(imp_id)
        .fetch_all(&mut *tx)
        .await
        .unwrap_or_default();
        let implied: Vec<i32> = sqlx::query_scalar(
            "SELECT tag_id FROM blombooru_implication_implied WHERE implication_id = $1",
        )
        .bind(imp_id)
        .fetch_all(&mut *tx)
        .await
        .unwrap_or_default();
        let in_targets = targets.contains(&id);
        let in_implied = implied.contains(&id);
        let already = targets.contains(&target_id) || implied.contains(&target_id);
        let _ = sqlx::query(
            "DELETE FROM blombooru_implication_targets WHERE implication_id = $1 AND tag_id = $2",
        )
        .bind(imp_id)
        .bind(id)
        .execute(&mut *tx)
        .await;
        let _ = sqlx::query(
            "DELETE FROM blombooru_implication_implied WHERE implication_id = $1 AND tag_id = $2",
        )
        .bind(imp_id)
        .bind(id)
        .execute(&mut *tx)
        .await;
        if !already {
            if in_targets {
                let _ = sqlx::query("INSERT INTO blombooru_implication_targets (implication_id, tag_id) VALUES ($1, $2) ON CONFLICT DO NOTHING")
                    .bind(imp_id).bind(target_id).execute(&mut *tx).await;
            }
            if in_implied {
                let _ = sqlx::query("INSERT INTO blombooru_implication_implied (implication_id, tag_id) VALUES ($1, $2) ON CONFLICT DO NOTHING")
                    .bind(imp_id).bind(target_id).execute(&mut *tx).await;
            }
        }
        let _ = sqlx::query(
            "DELETE FROM blombooru_tag_implications i WHERE i.id = $1 AND (\
             NOT EXISTS (SELECT 1 FROM blombooru_implication_targets t WHERE t.implication_id = i.id) \
             OR NOT EXISTS (SELECT 1 FROM blombooru_implication_implied t WHERE t.implication_id = i.id))",
        )
        .bind(imp_id)
        .execute(&mut *tx)
        .await;
    }

    // Media links: capture source implied_by + existing target rows first.
    let source_implied: HashMap<i32, Value> = sqlx::query_as::<_, (i32, Option<Value>)>(
        "SELECT media_id, implied_by FROM blombooru_media_tags WHERE tag_id = $1 AND implied = TRUE",
    )
    .bind(id)
    .fetch_all(&mut *tx)
    .await
    .unwrap_or_default()
    .into_iter()
    .map(|(m, v)| (m, v.unwrap_or_else(|| json!([]))))
    .collect();
    let target_existing: HashMap<i32, (bool, Value)> =
        sqlx::query_as::<_, (i32, bool, Option<Value>)>(
            "SELECT media_id, implied, implied_by FROM blombooru_media_tags WHERE tag_id = $1",
        )
        .bind(target_id)
        .fetch_all(&mut *tx)
        .await
        .unwrap_or_default()
        .into_iter()
        .map(|(m, imp, v)| (m, (imp, v.unwrap_or_else(|| json!([])))))
        .collect();
    let source_media: Vec<i32> =
        sqlx::query_scalar("SELECT media_id FROM blombooru_media_tags WHERE tag_id = $1")
            .bind(id)
            .fetch_all(&mut *tx)
            .await
            .unwrap_or_default();
    let target_rating: Option<String> =
        sqlx::query_scalar("SELECT rating::text FROM blombooru_tags WHERE id = $1")
            .bind(target_id)
            .fetch_optional(&mut *tx)
            .await
            .ok()
            .flatten()
            .flatten();

    let mut rating_bumps: Vec<(i32, String)> = Vec::new();
    let mut newly_linked: Vec<i32> = Vec::new();
    for m_id in &source_media {
        if !target_existing.contains_key(m_id) {
            newly_linked.push(*m_id);
            let groups = source_implied
                .get(m_id)
                .cloned()
                .unwrap_or_else(|| json!([]));
            let (imp, by) = if source_implied.contains_key(m_id) {
                (
                    true,
                    json!(replace_in_groups(
                        &groups,
                        id,
                        &source_name,
                        target_id,
                        target_id
                    )),
                )
            } else {
                (false, Value::Null)
            };
            let _ = sqlx::query("INSERT INTO blombooru_media_tags (media_id, tag_id, implied, implied_by) VALUES ($1, $2, $3, $4) ON CONFLICT DO NOTHING")
                .bind(m_id)
                .bind(target_id)
                .bind(imp)
                .bind(by)
                .execute(&mut *tx)
                .await;
            let current_opt: Option<String> =
                sqlx::query_scalar("SELECT rating::text FROM blombooru_media WHERE id = $1")
                    .bind(m_id)
                    .fetch_optional(&mut *tx)
                    .await
                    .ok()
                    .flatten();
            if let Some(current) = current_opt {
                let bumped = escalate(&current, std::slice::from_ref(&target_rating));
                if bumped != current {
                    rating_bumps.push((*m_id, bumped));
                }
            }
        }
    }
    // Existing target rows that were implied absorb the source's groups.
    for (m_id, groups) in &source_implied {
        if newly_linked.contains(m_id) {
            continue;
        }
        if let Some((true, tgt_groups)) = target_existing.get(m_id) {
            let mut merged = tgt_groups.as_array().cloned().unwrap_or_default();
            if let Some(src_arr) = groups.as_array() {
                merged.extend(src_arr.iter().cloned());
            }
            let replaced =
                replace_in_groups(&json!(merged), id, &source_name, target_id, target_id);
            let _ = sqlx::query("UPDATE blombooru_media_tags SET implied = TRUE, implied_by = $1 WHERE media_id = $2 AND tag_id = $3")
                .bind(json!(replaced))
                .bind(m_id)
                .bind(target_id)
                .execute(&mut *tx)
                .await;
        }
    }
    // Rewrite remaining implied_by references to the source tag.
    let all_rows: Vec<(i32, i32, Value)> = sqlx::query_as(
        "SELECT media_id, tag_id, implied_by FROM blombooru_media_tags \
         WHERE implied = TRUE AND implied_by IS NOT NULL",
    )
    .fetch_all(&mut *tx)
    .await
    .unwrap_or_default();
    for (m_id, t_id, by) in all_rows {
        let replaced = replace_in_groups(&by, id, &source_name, target_id, t_id);
        if json!(replaced) != by {
            let _ = sqlx::query("UPDATE blombooru_media_tags SET implied_by = $1 WHERE media_id = $2 AND tag_id = $3")
                .bind(json!(replaced))
                .bind(m_id)
                .bind(t_id)
                .execute(&mut *tx)
                .await;
        }
    }
    for (m_id, rating) in &rating_bumps {
        let _ = sqlx::query("UPDATE blombooru_media SET rating = $1::ratingenum WHERE id = $2")
            .bind(rating)
            .bind(m_id)
            .execute(&mut *tx)
            .await;
    }
    // Delete source tag (links removed explicitly; recount via pool below).
    let _ = sqlx::query("DELETE FROM blombooru_media_tags WHERE tag_id = $1")
        .bind(id)
        .execute(&mut *tx)
        .await;
    let _ = sqlx::query("DELETE FROM blombooru_tags WHERE id = $1")
        .bind(id)
        .execute(&mut *tx)
        .await;
    if let Err(e) = tx.commit().await {
        return err(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string());
    }
    recount_tags(&pool, &[target_id]).await;
    let _ = recount_album_metrics_for_media(&pool, &source_media).await;
    invalidate_all(&state).await;
    Json(json!({
        "message": format!("Successfully merged '{}' into '{}'", source_name, target_name),
        "source_tag_name": source_name,
        "target_tag_name": target_name,
        "target_tag_id": target_id,
    }))
    .into_response()
}

// ---------------------------------------------------------------------------
// Tags: bulk category/rating, bulk create, clear, search, check-alias
// ---------------------------------------------------------------------------

pub async fn admin_tags_bulk_category(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Query(params): Query<HashMap<String, String>>,
    Json(payload): Json<Value>,
) -> Response {
    if let Err(r) = admin_strict(&state, &headers, &params).await {
        return r;
    }
    let pool = match pool(&state).await {
        Ok(p) => p,
        Err(r) => return r,
    };
    let category = payload
        .get("category")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_lowercase();
    if !CATEGORIES.contains(&category.as_str()) {
        return err(StatusCode::BAD_REQUEST, "Invalid category");
    }
    let ids = tag_ids(&payload);
    if ids.is_empty() {
        return Json(json!({"updated": 0})).into_response();
    }
    let res =
        sqlx::query("UPDATE blombooru_tags SET category = $1::tagcategoryenum WHERE id = ANY($2)")
            .bind(&category)
            .bind(&ids)
            .execute(&pool)
            .await;
    invalidate_all(&state).await;
    match res {
        Ok(r) => Json(json!({"updated": r.rows_affected()})).into_response(),
        Err(e) => err(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string()),
    }
}

pub async fn admin_tags_bulk_rating(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Query(params): Query<HashMap<String, String>>,
    Json(payload): Json<Value>,
) -> Response {
    if let Err(r) = admin_strict(&state, &headers, &params).await {
        return r;
    }
    let pool = match pool(&state).await {
        Ok(p) => p,
        Err(r) => return r,
    };
    let rating = match normalize_tag_rating(payload.get("rating")) {
        Ok(r) => r,
        Err(resp) => return resp,
    };
    let ids = tag_ids(&payload);
    if ids.is_empty() {
        return Json(json!({"updated": 0})).into_response();
    }
    let res = sqlx::query("UPDATE blombooru_tags SET rating = $1::ratingenum WHERE id = ANY($2)")
        .bind(rating)
        .bind(&ids)
        .execute(&pool)
        .await;
    invalidate_all(&state).await;
    match res {
        Ok(r) => Json(json!({"updated": r.rows_affected()})).into_response(),
        Err(e) => err(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string()),
    }
}

pub async fn admin_bulk_create_tags(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Query(params): Query<HashMap<String, String>>,
    Json(payload): Json<Value>,
) -> Response {
    if let Err(r) = admin_strict(&state, &headers, &params).await {
        return r;
    }
    let pool = match pool(&state).await {
        Ok(p) => p,
        Err(r) => return r,
    };
    let list = payload
        .get("tags")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let (mut created, mut skipped) = (0i64, 0i64);
    let mut errors = Vec::new();
    for item in &list {
        let name = item
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_lowercase();
        if name.is_empty() {
            continue;
        }
        let category = item
            .get("category")
            .and_then(Value::as_str)
            .map(|c| c.trim().to_lowercase())
            .unwrap_or_else(|| "general".into());
        if !CATEGORIES.contains(&category.as_str()) {
            errors.push(json!({"key": "notifications.admin.error_creating_tag", "tag": name, "error": "invalid category"}));
            continue;
        }
        let exists: Option<(i32,)> =
            sqlx::query_as("SELECT id FROM blombooru_tags WHERE name = $1")
                .bind(&name)
                .fetch_optional(&pool)
                .await
                .ok()
                .flatten();
        let alias: Option<(i32,)> =
            sqlx::query_as("SELECT id FROM blombooru_tag_aliases WHERE alias_name = $1")
                .bind(&name)
                .fetch_optional(&pool)
                .await
                .ok()
                .flatten();
        if exists.is_some() || alias.is_some() {
            skipped += 1;
            continue;
        }
        match sqlx::query("INSERT INTO blombooru_tags (name, category) VALUES ($1, $2::tagcategoryenum) ON CONFLICT (name) DO NOTHING")
            .bind(&name)
            .bind(&category)
            .execute(&pool)
            .await
        {
            Ok(r) if r.rows_affected() > 0 => created += 1,
            Ok(_) => skipped += 1,
            Err(e) => errors.push(json!({"key": "notifications.admin.error_creating_tag", "tag": name, "error": e.to_string()})),
        }
    }
    if created > 0 {
        invalidate_all(&state).await;
    }
    Json(json!({
        "message_key": "notifications.admin.bulk_tag_creation_complete",
        "created": created,
        "skipped": skipped,
        "errors": errors,
    }))
    .into_response()
}

pub async fn admin_clear_tags(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Query(params): Query<HashMap<String, String>>,
) -> Response {
    if let Err(r) = admin_strict(&state, &headers, &params).await {
        return r;
    }
    let pool = match pool(&state).await {
        Ok(p) => p,
        Err(r) => return r,
    };
    let mut tx = match pool.begin().await {
        Ok(t) => t,
        Err(e) => return err(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string()),
    };
    for q in [
        "DELETE FROM blombooru_media_tags",
        "DELETE FROM blombooru_tag_aliases",
        "DELETE FROM blombooru_implication_targets",
        "DELETE FROM blombooru_implication_implied",
        "DELETE FROM blombooru_tag_implications",
        "DELETE FROM blombooru_tags",
    ] {
        let _ = sqlx::query(q).execute(&mut *tx).await;
    }
    if let Err(e) = tx.commit().await {
        return err(StatusCode::BAD_REQUEST, &e.to_string());
    }
    invalidate_all(&state).await;
    Json(json!({"message_key": "notifications.admin.tags_cleared"})).into_response()
}

pub async fn admin_search_tags(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Query(params): Query<HashMap<String, String>>,
) -> Response {
    if let Err(r) = admin_strict(&state, &headers, &params).await {
        return r;
    }
    let pool = match pool(&state).await {
        Ok(p) => p,
        Err(r) => return r,
    };
    let q = params.get("q").cloned().unwrap_or_default();
    let q = q.trim().to_lowercase();
    if q.is_empty() {
        return Json(json!({"tags": []})).into_response();
    }
    let pattern = format!(
        "%{}%",
        q.replace('\\', "\\\\")
            .replace('%', "\\%")
            .replace('_', "\\_")
    );
    let rows: Vec<(i32, String, String, Option<String>, i64)> = sqlx::query_as(
        "SELECT id, name, category::text, rating::text, COALESCE(post_count, 0)::bigint \
         FROM blombooru_tags WHERE lower(name) LIKE $1 ESCAPE '\\' \
         ORDER BY CASE WHEN lower(name) = $2 THEN 0 WHEN lower(name) LIKE $3 ESCAPE '\\' THEN 1 ELSE 2 END, \
                  post_count DESC NULLS LAST, length(name), name LIMIT 50",
    )
    .bind(&pattern)
    .bind(&q)
    .bind(format!("{}%", q.replace('\\', "\\\\").replace('%', "\\%").replace('_', "\\_")))
    .fetch_all(&pool)
    .await
    .unwrap_or_default();
    Json(
        json!({"tags": rows.iter().map(|(id, name, category, rating, post_count)| json!({
        "id": id, "name": name, "category": category,
        "rating": rating.clone().unwrap_or_else(|| "none".into()),
        "post_count": post_count,
    })).collect::<Vec<_>>()}),
    )
    .into_response()
}

pub async fn admin_check_alias(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Query(params): Query<HashMap<String, String>>,
) -> Response {
    if let Err(r) = admin_strict(&state, &headers, &params).await {
        return r;
    }
    let pool = match pool(&state).await {
        Ok(p) => p,
        Err(r) => return r,
    };
    let name = params
        .get("name")
        .cloned()
        .unwrap_or_default()
        .to_lowercase();
    let found: Option<(i32,)> =
        sqlx::query_as("SELECT id FROM blombooru_tag_aliases WHERE alias_name = $1")
            .bind(&name)
            .fetch_optional(&pool)
            .await
            .ok()
            .flatten();
    Json(json!({"exists": found.is_some()})).into_response()
}

pub async fn admin_cleanup_aliased_tags(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Query(params): Query<HashMap<String, String>>,
) -> Response {
    if let Err(r) = admin_strict(&state, &headers, &params).await {
        return r;
    }
    let pool = match pool(&state).await {
        Ok(p) => p,
        Err(r) => return r,
    };
    let ids: Vec<i32> = sqlx::query_scalar(
        "SELECT t.id FROM blombooru_tags t WHERE t.name IN (SELECT alias_name FROM blombooru_tag_aliases)",
    )
    .fetch_all(&pool)
    .await
    .unwrap_or_default();
    let count = ids.len() as i64;
    for id in &ids {
        delete_tag_rows(&pool, *id).await;
    }
    if count > 0 {
        invalidate_all(&state).await;
    }
    Json(json!({"deleted_count": count})).into_response()
}

// ---------------------------------------------------------------------------
// Tags: CSV import (name, category_num, *, aliases) — upstream two-pass logic
// ---------------------------------------------------------------------------

/// Minimal CSV row parser (quoted fields, doubled-quote escapes).
fn parse_csv(text: &str) -> Vec<Vec<String>> {
    let mut rows = Vec::new();
    let mut row: Vec<String> = Vec::new();
    let mut field = String::new();
    let mut in_quotes = false;
    let mut chars = text.chars().peekable();
    let mut field_started = false;
    while let Some(c) = chars.next() {
        if in_quotes {
            if c == '"' {
                if chars.peek() == Some(&'"') {
                    field.push('"');
                    chars.next();
                } else {
                    in_quotes = false;
                }
            } else {
                field.push(c);
            }
            continue;
        }
        match c {
            '"' if !field_started => {
                in_quotes = true;
                field_started = true;
            }
            ',' => {
                row.push(std::mem::take(&mut field));
                field_started = false;
            }
            '\r' => {}
            '\n' => {
                row.push(std::mem::take(&mut field));
                field_started = false;
                if row.iter().any(|f| !f.is_empty()) {
                    rows.push(std::mem::take(&mut row));
                } else {
                    row.clear();
                }
            }
            _ => {
                field.push(c);
                field_started = true;
            }
        }
    }
    if field_started || !field.is_empty() || !row.is_empty() {
        row.push(field);
        if row.iter().any(|f| !f.is_empty()) {
            rows.push(row);
        }
    }
    rows
}

pub async fn admin_import_tags_csv(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Query(params): Query<HashMap<String, String>>,
    mut multipart: Multipart,
) -> Response {
    if let Err(r) = admin_strict(&state, &headers, &params).await {
        return r;
    }
    let pool = match pool(&state).await {
        Ok(p) => p,
        Err(r) => return r,
    };
    let mut contents: Option<Vec<u8>> = None;
    while let Ok(Some(field)) = multipart.next_field().await {
        if field.name() == Some("file") {
            contents = field.bytes().await.ok().map(|b| b.to_vec());
        }
    }
    let Some(bytes) = contents else {
        return err(StatusCode::BAD_REQUEST, "file is required");
    };
    let text = String::from_utf8_lossy(&bytes).into_owned();
    Json(import_tags_csv_text(pool.clone(), &text).await).into_response()
}

/// Core two-pass CSV import (shared with full-backup restore).
/// Returns the stats object upstream's import endpoint returns.
pub(crate) async fn import_tags_csv_text(pool: PgPool, text: &str) -> Value {
    let rows = parse_csv(text);

    let category_of = |n: i64| match n {
        1 => "artist",
        3 => "copyright",
        4 => "character",
        5 => "meta",
        _ => "general",
    };
    let (mut tags_created, mut tags_updated, mut aliases_created) = (0i64, 0i64, 0i64);
    let (mut skipped_long_tags, mut skipped_long_aliases) = (0i64, 0i64);
    let mut errors: Vec<Value> = Vec::new();
    let mut parsed: Vec<(String, &'static str, String)> = Vec::new();

    for (row_num, row) in rows.iter().enumerate() {
        let row_num = row_num as i64 + 1;
        if row.len() < 2 {
            continue;
        }
        let name = row[0].trim().to_lowercase();
        if name.is_empty() {
            continue;
        }
        if name.chars().count() > 255 {
            skipped_long_tags += 1;
            errors.push(json!({"key": "notifications.admin.error_tag_too_long", "row": row_num, "tag": name.chars().take(50).collect::<String>(), "length": name.chars().count()}));
            continue;
        }
        let Ok(cat_num) = row[1].trim().parse::<i64>() else {
            errors
                .push(json!({"key": "notifications.admin.error_invalid_category", "row": row_num}));
            continue;
        };
        let category = category_of(cat_num);
        let aliases_str = if row.len() > 3 {
            row[3].clone()
        } else {
            String::new()
        };
        parsed.push((name.clone(), category, aliases_str));

        let existing: Option<(i32, String)> =
            sqlx::query_as("SELECT id, category::text FROM blombooru_tags WHERE name = $1")
                .bind(&name)
                .fetch_optional(&pool)
                .await
                .ok()
                .flatten();
        match existing {
            Some((_, cur)) if cur != category => {
                let _ = sqlx::query("UPDATE blombooru_tags SET category = $1::tagcategoryenum WHERE name = $2")
                    .bind(category)
                    .bind(&name)
                    .execute(&pool)
                    .await;
                tags_updated += 1;
            }
            Some(_) => {}
            None => {
                if sqlx::query("INSERT INTO blombooru_tags (name, category, post_count) VALUES ($1, $2::tagcategoryenum, 0) ON CONFLICT (name) DO NOTHING")
                    .bind(&name)
                    .bind(category)
                    .execute(&pool)
                    .await
                    .map(|r| r.rows_affected() > 0)
                    .unwrap_or(false)
                {
                    tags_created += 1;
                }
            }
        }
    }
    // Pass 2: aliases (skipped when the alias is itself a tag name).
    let tag_ids: HashMap<String, i32> =
        sqlx::query_as::<_, (String, i32)>("SELECT name, id FROM blombooru_tags")
            .fetch_all(&pool)
            .await
            .unwrap_or_default()
            .into_iter()
            .collect();
    let mut existing_aliases: HashSet<String> =
        sqlx::query_scalar::<_, String>("SELECT alias_name FROM blombooru_tag_aliases")
            .fetch_all(&pool)
            .await
            .unwrap_or_default()
            .into_iter()
            .collect();
    for (tag_name, _, aliases_str) in &parsed {
        let Some(tag_id) = tag_ids.get(tag_name) else {
            continue;
        };
        let mut seen: HashSet<String> = HashSet::new();
        for raw in aliases_str.split(',') {
            let alias = raw.trim().to_lowercase();
            if alias.is_empty() || alias == *tag_name {
                continue;
            }
            if alias.chars().count() > 255 {
                skipped_long_aliases += 1;
                continue;
            }
            if !seen.insert(alias.clone()) {
                continue;
            }
            if existing_aliases.contains(&alias) || tag_ids.contains_key(&alias) {
                continue;
            }
            if sqlx::query("INSERT INTO blombooru_tag_aliases (alias_name, target_tag_id) VALUES ($1, $2) ON CONFLICT (alias_name) DO NOTHING")
                .bind(&alias)
                .bind(tag_id)
                .execute(&pool)
                .await
                .map(|r| r.rows_affected() > 0)
                .unwrap_or(false)
            {
                aliases_created += 1;
            }
            existing_aliases.insert(alias);
        }
    }
    json!({
        "message_key": "notifications.admin.tags_imported",
        "tags_created": tags_created,
        "tags_updated": tags_updated,
        "aliases_created": aliases_created,
        "rows_processed": parsed.len(),
        "skipped_long_tags": skipped_long_tags,
        "skipped_long_aliases": skipped_long_aliases,
        "errors": errors.iter().take(20).cloned().collect::<Vec<_>>(),
        "total_errors": errors.len(),
    })
}

// ---------------------------------------------------------------------------
// Simulation jobs: apply-aliases / apply-tag-ratings (read-only previews)
// ---------------------------------------------------------------------------

async fn simulate_aliases(pool: &PgPool) -> Vec<Value> {
    let aliases: Vec<(String, String)> = sqlx::query_as(
        "SELECT a.alias_name, t.name FROM blombooru_tag_aliases a \
         JOIN blombooru_tags t ON t.id = a.target_tag_id",
    )
    .fetch_all(pool)
    .await
    .unwrap_or_default();
    if aliases.is_empty() {
        return Vec::new();
    }
    let alias_map: HashMap<String, String> = aliases.into_iter().collect();
    let alias_names: Vec<String> = alias_map.keys().cloned().collect();
    let media_ids: Vec<i32> = sqlx::query_scalar(
        "SELECT DISTINCT mt.media_id FROM blombooru_media_tags mt \
         JOIN blombooru_tags t ON t.id = mt.tag_id WHERE t.name = ANY($1)",
    )
    .bind(&alias_names)
    .fetch_all(pool)
    .await
    .unwrap_or_default();
    let mut out = Vec::new();
    for mid in media_ids {
        let tags: Vec<String> = sqlx::query_scalar(
            "SELECT t.name FROM blombooru_media_tags mt JOIN blombooru_tags t ON t.id = mt.tag_id WHERE mt.media_id = $1",
        )
        .bind(mid)
        .fetch_all(pool)
        .await
        .unwrap_or_default();
        let original: HashSet<&str> = tags.iter().map(|s| s.as_str()).collect();
        let removed: Vec<&String> = tags.iter().filter(|t| alias_map.contains_key(*t)).collect();
        if removed.is_empty() {
            continue;
        }
        let added: Vec<String> = removed
            .iter()
            .filter_map(|t| alias_map.get(*t))
            .filter(|target| !original.contains(target.as_str()))
            .cloned()
            .collect();
        // Upstream: affected iff final tag set differs from the original
        // (removing an alias-named tag counts even when the target tag is
        // already present on the media).
        let final_set: HashSet<&str> = original
            .iter()
            .copied()
            .filter(|t| !alias_map.contains_key(*t))
            .chain(added.iter().map(|s| s.as_str()))
            .collect();
        if final_set != original {
            out.push(json!({
                "media_id": mid,
                "added_tags": added,
                "removed_tags": removed.iter().map(|t| t.to_string()).collect::<Vec<_>>(),
            }));
        }
    }
    out
}

async fn simulate_tag_ratings(pool: &PgPool) -> Vec<Value> {
    let rated: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM blombooru_tags WHERE rating IS NOT NULL")
            .fetch_one(pool)
            .await
            .unwrap_or(0);
    if rated == 0 {
        return Vec::new();
    }
    let rows: Vec<(i32, String)> = sqlx::query_as(
        "SELECT m.id, m.rating::text FROM blombooru_media m \
         WHERE m.rating::text <> 'explicit' \
           AND EXISTS (SELECT 1 FROM blombooru_media_tags mt JOIN blombooru_tags t ON t.id = mt.tag_id \
                       WHERE mt.media_id = m.id AND t.rating IS NOT NULL)",
    )
    .fetch_all(pool)
    .await
    .unwrap_or_default();
    let mut out = Vec::new();
    for (mid, current) in rows {
        let ratings: Vec<Option<String>> =
            sqlx::query_scalar("SELECT t.rating::text FROM blombooru_media_tags mt JOIN blombooru_tags t ON t.id = mt.tag_id WHERE mt.media_id = $1")
                .bind(mid)
                .fetch_all(pool)
                .await
                .unwrap_or_default();
        let new_rating = escalate(&current, &ratings);
        if new_rating != current {
            out.push(json!({"media_id": mid, "current_rating": current, "new_rating": new_rating}));
        }
    }
    out
}

async fn simulate_handler(
    state: &Arc<AppState>,
    headers: &HeaderMap,
    params: &HashMap<String, String>,
    job_name: &'static str,
    simulate_aliases_job: bool,
) -> Response {
    if let Err(r) = admin_strict(state, headers, params).await {
        return r;
    }
    let pool = match pool(state).await {
        Ok(p) => p,
        Err(r) => return r,
    };
    let compute = move |pool: PgPool| async move {
        if simulate_aliases_job {
            simulate_aliases(&pool).await
        } else {
            simulate_tag_ratings(&pool).await
        }
    };
    if background_wanted(params) {
        let mut initial = base_idle(json!({}));
        initial["running"] = json!(true);
        initial["started_at"] = json!(now_iso());
        if !try_start_job(job_name, initial) {
            let status = job_status(job_name).unwrap_or_else(|| base_idle(json!({})));
            return Json(json!({"status": "already_running", "job": status})).into_response();
        }
        tokio::spawn(async move {
            let affected = compute(pool).await;
            finish_job(job_name, json!({"affected_media": affected}));
        });
        let status = job_status(job_name).unwrap_or_else(|| base_idle(json!({})));
        return Json(json!({"status": "started", "job": status})).into_response();
    }
    let affected = compute(pool).await;
    Json(json!({"affected_media": affected})).into_response()
}

pub async fn simulate_apply_aliases(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Query(params): Query<HashMap<String, String>>,
) -> Response {
    simulate_handler(&state, &headers, &params, "apply_aliases", true).await
}

pub async fn simulate_apply_tag_ratings(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Query(params): Query<HashMap<String, String>>,
) -> Response {
    simulate_handler(&state, &headers, &params, "apply_tag_ratings", false).await
}

// ---------------------------------------------------------------------------
// Albums: metrics recomputation (full, idempotent — same result as upstream)
// ---------------------------------------------------------------------------

fn rating_priority(r: &str) -> i32 {
    match r {
        "explicit" => 2,
        "questionable" => 1,
        _ => 0,
    }
}

fn compute_album_metric(
    aid: i32,
    direct_map: &HashMap<i32, (i64, i32)>,
    children: &HashMap<i32, Vec<i32>>,
    memo: &mut HashMap<i32, (i64, &'static str)>,
    visited: &mut HashSet<i32>,
) -> (i64, &'static str) {
    if let Some(v) = memo.get(&aid) {
        return *v;
    }
    if !visited.insert(aid) {
        return (0, "safe");
    }
    let (mut count, mut prio) = direct_map.get(&aid).copied().unwrap_or((0, 0));
    if let Some(kids) = children.get(&aid) {
        for kid in kids.clone() {
            let (cc, cr) = compute_album_metric(kid, direct_map, children, memo, visited);
            count += cc;
            prio = prio.max(rating_priority(cr));
        }
    }
    visited.remove(&aid);
    let rating = match prio {
        2 => "explicit",
        1 => "questionable",
        _ => "safe",
    };
    memo.insert(aid, (count, rating));
    (count, rating)
}

async fn write_album_metrics(
    pool: &PgPool,
    album_ids: &[i32],
    direct_map: &HashMap<i32, (i64, i32)>,
    memo: &HashMap<i32, (i64, &'static str)>,
) {
    if album_ids.is_empty() {
        return;
    }
    let mut ids: Vec<i32> = Vec::with_capacity(album_ids.len());
    let mut counts: Vec<i32> = Vec::with_capacity(album_ids.len());
    let mut direct_counts: Vec<i32> = Vec::with_capacity(album_ids.len());
    let mut ratings: Vec<String> = Vec::with_capacity(album_ids.len());
    for aid in album_ids {
        let (count, rating) = memo.get(aid).copied().unwrap_or((0, "safe"));
        let direct_count = direct_map.get(aid).map(|(c, _)| *c).unwrap_or(0);
        ids.push(*aid);
        counts.push(count as i32);
        direct_counts.push(direct_count as i32);
        ratings.push(rating.to_string());
    }
    let _ = sqlx::query(
        "UPDATE blombooru_albums a SET cached_media_count = v.cnt, \
         cached_direct_media_count = v.direct_cnt, cached_rating = v.rating::ratingenum \
         FROM UNNEST($1::int[], $2::int[], $3::int[], $4::text[]) AS v(id, cnt, direct_cnt, rating) \
         WHERE a.id = v.id",
    )
    .bind(&ids)
    .bind(&counts)
    .bind(&direct_counts)
    .bind(&ratings)
    .execute(pool)
    .await;
}

pub(crate) async fn recalculate_all_album_metrics(pool: &PgPool) {
    let direct: Vec<(i32, String, i64)> = sqlx::query_as(
        "SELECT am.album_id, m.rating::text, COUNT(*) FROM blombooru_album_media am \
         JOIN blombooru_media m ON m.id = am.media_id \
         GROUP BY am.album_id, m.rating::text",
    )
    .fetch_all(pool)
    .await
    .unwrap_or_default();
    let mut direct_map: HashMap<i32, (i64, i32)> = HashMap::new();
    for (aid, rating, count) in direct {
        let e = direct_map.entry(aid).or_insert((0, 0));
        e.0 += count;
        e.1 = e.1.max(rating_priority(&rating));
    }
    let links: Vec<(i32, i32)> =
        sqlx::query_as("SELECT parent_album_id, child_album_id FROM blombooru_album_hierarchy")
            .fetch_all(pool)
            .await
            .unwrap_or_default();
    let mut children: HashMap<i32, Vec<i32>> = HashMap::new();
    for (p, c) in links {
        children.entry(p).or_default().push(c);
    }
    let album_ids: Vec<i32> = sqlx::query_scalar("SELECT id FROM blombooru_albums")
        .fetch_all(pool)
        .await
        .unwrap_or_default();

    let mut memo: HashMap<i32, (i64, &'static str)> = HashMap::new();
    for aid in &album_ids {
        let mut visited = HashSet::new();
        compute_album_metric(
            *aid,
            &direct_map,
            &children,
            &mut memo,
            &mut visited,
        );
    }
    write_album_metrics(pool, &album_ids, &direct_map, &memo).await;
}

/// Scoped variant of `recalculate_all_album_metrics`: refresh only the given
/// albums and their ancestors (a parent aggregates its descendants, so every
/// ancestor of a changed album can change too). Metrics of albums outside
/// that set are unaffected and keep their cached values.
pub(crate) async fn recalculate_album_metrics_for(pool: &PgPool, touched: &[i32]) {
    if touched.is_empty() {
        return;
    }
    let links: Vec<(i32, i32)> =
        sqlx::query_as("SELECT parent_album_id, child_album_id FROM blombooru_album_hierarchy")
            .fetch_all(pool)
            .await
            .unwrap_or_default();
    let mut children: HashMap<i32, Vec<i32>> = HashMap::new();
    let mut parents: HashMap<i32, Vec<i32>> = HashMap::new();
    for (p, c) in links {
        children.entry(p).or_default().push(c);
        parents.entry(c).or_default().push(p);
    }
    // Albums whose cached values can change: touched + ancestors.
    let mut scope: HashSet<i32> = touched.iter().copied().collect();
    let mut frontier: Vec<i32> = touched.to_vec();
    while let Some(cur) = frontier.pop() {
        if let Some(ps) = parents.get(&cur) {
            for p in ps {
                if scope.insert(*p) {
                    frontier.push(*p);
                }
            }
        }
    }
    // Descendants are needed to compute the aggregates of the scope albums.
    let mut closure: HashSet<i32> = scope.clone();
    let mut frontier: Vec<i32> = scope.iter().copied().collect();
    while let Some(cur) = frontier.pop() {
        if let Some(cs) = children.get(&cur) {
            for c in cs {
                if closure.insert(*c) {
                    frontier.push(*c);
                }
            }
        }
    }
    let closure_ids: Vec<i32> = closure.iter().copied().collect();
    let direct: Vec<(i32, String, i64)> = sqlx::query_as(
        "SELECT am.album_id, m.rating::text, COUNT(*) FROM blombooru_album_media am \
         JOIN blombooru_media m ON m.id = am.media_id \
         WHERE am.album_id = ANY($1) \
         GROUP BY am.album_id, m.rating::text",
    )
    .bind(&closure_ids)
    .fetch_all(pool)
    .await
    .unwrap_or_default();
    let mut direct_map: HashMap<i32, (i64, i32)> = HashMap::new();
    for (aid, rating, count) in direct {
        let e = direct_map.entry(aid).or_insert((0, 0));
        e.0 += count;
        e.1 = e.1.max(rating_priority(&rating));
    }
    let mut memo: HashMap<i32, (i64, &'static str)> = HashMap::new();
    for aid in &closure_ids {
        let mut visited = HashSet::new();
        compute_album_metric(
            *aid,
            &direct_map,
            &children,
            &mut memo,
            &mut visited,
        );
    }
    let mut scope_ids: Vec<i32> = scope.into_iter().collect();
    scope_ids.sort_unstable();
    write_album_metrics(pool, &scope_ids, &direct_map, &memo).await;
}

async fn recount_album_metrics_for_media(
    pool: &PgPool,
    media_ids: &[i32],
) -> Result<(), sqlx::Error> {
    let _ = media_ids;
    recalculate_all_album_metrics(pool).await;
    Ok(())
}

async fn album_exists(pool: &PgPool, id: i32) -> bool {
    sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM blombooru_albums WHERE id = $1")
        .bind(id)
        .fetch_one(pool)
        .await
        .unwrap_or(0)
        > 0
}

async fn parent_chain(pool: &PgPool, album_id: i32) -> Vec<i32> {
    // Walk up one parent at a time (upstream get_parent_ids), root first.
    let mut chain = Vec::new();
    let mut current = album_id;
    let mut visited: HashSet<i32> = HashSet::new();
    loop {
        if !visited.insert(current) {
            break;
        }
        let parent: Option<i32> = sqlx::query_scalar(
            "SELECT parent_album_id FROM blombooru_album_hierarchy WHERE child_album_id = $1",
        )
        .bind(current)
        .fetch_optional(pool)
        .await
        .ok()
        .flatten();
        match parent {
            Some(p) if !visited.contains(&p) => {
                chain.insert(0, p);
                current = p;
            }
            _ => break,
        }
    }
    chain
}

async fn descendant_ids(pool: &PgPool, root: i32) -> HashSet<i32> {
    let mut out: HashSet<i32> = HashSet::new();
    let mut frontier = vec![root];
    while let Some(cur) = frontier.pop() {
        let kids: Vec<i32> = sqlx::query_scalar(
            "SELECT child_album_id FROM blombooru_album_hierarchy WHERE parent_album_id = $1",
        )
        .bind(cur)
        .fetch_all(pool)
        .await
        .unwrap_or_default();
        for k in kids {
            if out.insert(k) {
                frontier.push(k);
            }
        }
    }
    out
}

fn ts(v: &Option<chrono::DateTime<chrono::Utc>>) -> Value {
    match v {
        Some(d) => json!(d.to_rfc3339()),
        None => Value::Null,
    }
}

async fn album_response(pool: &PgPool, id: i32) -> Option<Value> {
    let album: Option<AlbumRow> = sqlx::query_as(&format!(
        "SELECT {} FROM blombooru_albums WHERE id = $1",
        ALBUM_COLS
    ))
    .bind(id)
    .fetch_optional(pool)
    .await
    .ok()
    .flatten();
    let a = album?;
    let children_count: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM blombooru_album_hierarchy WHERE parent_album_id = $1",
    )
    .bind(id)
    .fetch_one(pool)
    .await
    .unwrap_or(0);
    Some(json!({
        "id": a.id,
        "name": a.name,
        "created_at": ts(&a.created_at),
        "updated_at": ts(&a.updated_at),
        "last_modified": ts(&a.last_modified),
        "media_count": a.cached_media_count.unwrap_or(0),
        "children_count": children_count,
        "rating": a.cached_rating,
        "parent_ids": parent_chain(pool, id).await,
        "default_sort": a.default_sort,
        "default_order": a.default_order,
    }))
}

pub(crate) async fn touch_album(pool: &PgPool, id: i32) {
    let _ = sqlx::query("UPDATE blombooru_albums SET last_modified = now() WHERE id = $1")
        .bind(id)
        .execute(pool)
        .await;
}

// ---------------------------------------------------------------------------
// Albums: CRUD + membership + reorder + maintenance
// ---------------------------------------------------------------------------

pub async fn album_create(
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
    let name = payload
        .get("name")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_string();
    if name.is_empty() {
        return err(StatusCode::UNPROCESSABLE_ENTITY, "name is required");
    }
    let parent_id = payload
        .get("parent_album_id")
        .and_then(Value::as_i64)
        .map(|v| v as i32);
    if let Some(pid) = parent_id {
        if !album_exists(&pool, pid).await {
            return err(StatusCode::NOT_FOUND, "Parent album not found");
        }
    }
    let new_id: i32 = match sqlx::query_scalar(
        "INSERT INTO blombooru_albums (name, cached_rating, cached_media_count, cached_direct_media_count) \
         VALUES ($1, 'safe'::ratingenum, 0, 0) RETURNING id",
    )
    .bind(&name)
    .fetch_one(&pool)
    .await
    {
        Ok(id) => id,
        Err(e) => return err(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string()),
    };
    if let Some(pid) = parent_id {
        let _ = sqlx::query("INSERT INTO blombooru_album_hierarchy (parent_album_id, child_album_id) VALUES ($1, $2)")
            .bind(pid)
            .bind(new_id)
            .execute(&pool)
            .await;
        recalculate_all_album_metrics(&pool).await;
    }
    invalidate_all(&state).await;
    match album_response(&pool, new_id).await {
        Some(v) => Json(v).into_response(),
        None => err(StatusCode::INTERNAL_SERVER_ERROR, "Album creation failed"),
    }
}

pub async fn album_update(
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
    if !album_exists(&pool, id).await {
        return err(StatusCode::NOT_FOUND, "Album not found");
    }
    let obj = payload.as_object().cloned().unwrap_or_default();
    if let Some(name) = obj.get("name").and_then(Value::as_str) {
        let name = name.trim();
        if !name.is_empty() {
            let _ = sqlx::query("UPDATE blombooru_albums SET name = $1 WHERE id = $2")
                .bind(name)
                .bind(id)
                .execute(&pool)
                .await;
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
    if obj.contains_key("default_sort") {
        let sort_val = obj
            .get("default_sort")
            .and_then(Value::as_str)
            .map(|s| s.trim().to_string());
        match sort_val {
            None => {
                let _ = sqlx::query("UPDATE blombooru_albums SET default_sort = NULL, default_order = NULL WHERE id = $1")
                    .bind(id).execute(&pool).await;
            }
            Some(sv) if sv.is_empty() => {
                let _ = sqlx::query("UPDATE blombooru_albums SET default_sort = NULL, default_order = NULL WHERE id = $1")
                    .bind(id).execute(&pool).await;
            }
            Some(sv) => {
                if !VALID_ALBUM_SORTS.contains(&sv.as_str()) {
                    return err(StatusCode::BAD_REQUEST, "Invalid default sort");
                }
                let order: String = if sv == "manual" {
                    "asc".into()
                } else if obj.contains_key("default_order") {
                    match obj
                        .get("default_order")
                        .and_then(Value::as_str)
                        .map(|s| s.trim().to_lowercase())
                    {
                        Some(o) if o == "asc" || o == "desc" => o,
                        Some(o) if o.is_empty() => album
                            .as_ref()
                            .and_then(|a| a.default_order.clone())
                            .unwrap_or_else(|| "asc".into()),
                        _ => return err(StatusCode::BAD_REQUEST, "Invalid default order"),
                    }
                } else {
                    album
                        .as_ref()
                        .and_then(|a| a.default_order.clone())
                        .unwrap_or_else(|| "asc".into())
                };
                let _ = sqlx::query("UPDATE blombooru_albums SET default_sort = $1, default_order = $2 WHERE id = $3")
                    .bind(&sv).bind(&order).bind(id).execute(&pool).await;
            }
        }
    } else if obj.contains_key("default_order") {
        match obj
            .get("default_order")
            .and_then(Value::as_str)
            .map(|s| s.trim().to_lowercase())
        {
            None => {
                let _ =
                    sqlx::query("UPDATE blombooru_albums SET default_order = NULL WHERE id = $1")
                        .bind(id)
                        .execute(&pool)
                        .await;
            }
            Some(o) if o.is_empty() => {
                let _ =
                    sqlx::query("UPDATE blombooru_albums SET default_order = NULL WHERE id = $1")
                        .bind(id)
                        .execute(&pool)
                        .await;
            }
            Some(o) => {
                if o != "asc" && o != "desc" {
                    return err(StatusCode::BAD_REQUEST, "Invalid default order");
                }
                let order = if album
                    .as_ref()
                    .and_then(|a| a.default_sort.clone())
                    .as_deref()
                    == Some("manual")
                {
                    "asc".to_string()
                } else {
                    o
                };
                let _ = sqlx::query("UPDATE blombooru_albums SET default_order = $1 WHERE id = $2")
                    .bind(&order)
                    .bind(id)
                    .execute(&pool)
                    .await;
            }
        }
    }
    if obj.contains_key("parent_album_id") {
        let new_parent: Option<i32> = obj
            .get("parent_album_id")
            .and_then(Value::as_i64)
            .map(|v| v as i32);
        if let Some(pid) = new_parent {
            if pid == id {
                return err(StatusCode::BAD_REQUEST, "Album cannot be its own parent");
            }
            if !album_exists(&pool, pid).await {
                return err(StatusCode::NOT_FOUND, "Parent album not found");
            }
            if descendant_ids(&pool, id).await.contains(&pid) {
                return err(
                    StatusCode::BAD_REQUEST,
                    "Circular reference detected: cannot make an album a child of its own descendant",
                );
            }
        }
        let _ = sqlx::query("DELETE FROM blombooru_album_hierarchy WHERE child_album_id = $1")
            .bind(id)
            .execute(&pool)
            .await;
        let _ = sqlx::query("UPDATE blombooru_albums SET sort_position = NULL WHERE id = $1")
            .bind(id)
            .execute(&pool)
            .await;
        if let Some(pid) = new_parent {
            let _ = sqlx::query("INSERT INTO blombooru_album_hierarchy (parent_album_id, child_album_id, sort_position) VALUES ($1, $2, NULL)")
                .bind(pid).bind(id).execute(&pool).await;
        }
        recalculate_all_album_metrics(&pool).await;
    }
    invalidate_all(&state).await;
    match album_response(&pool, id).await {
        Some(v) => Json(v).into_response(),
        None => err(StatusCode::NOT_FOUND, "Album not found"),
    }
}

pub async fn album_delete(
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
    if !album_exists(&pool, id).await {
        return err(StatusCode::NOT_FOUND, "Album not found");
    }
    let cascade = matches!(
        params.get("cascade").map(|s| s.as_str()),
        Some("true") | Some("True") | Some("1")
    );
    let delete_ids: Vec<i32> = if cascade {
        let mut v: Vec<i32> = descendant_ids(&pool, id).await.into_iter().collect();
        v.push(id);
        v
    } else {
        let _ = sqlx::query("DELETE FROM blombooru_album_hierarchy WHERE parent_album_id = $1")
            .bind(id)
            .execute(&pool)
            .await;
        vec![id]
    };
    for did in &delete_ids {
        let _ = sqlx::query("DELETE FROM blombooru_album_media WHERE album_id = $1")
            .bind(did)
            .execute(&pool)
            .await;
        let _ = sqlx::query("DELETE FROM blombooru_album_hierarchy WHERE parent_album_id = $1 OR child_album_id = $1").bind(did).execute(&pool).await;
        let _ = sqlx::query("DELETE FROM blombooru_albums WHERE id = $1")
            .bind(did)
            .execute(&pool)
            .await;
    }
    recalculate_all_album_metrics(&pool).await;
    invalidate_all(&state).await;
    Json(json!({"message": "Album deleted successfully"})).into_response()
}

fn media_ids_of(payload: &Value) -> Vec<i32> {
    payload
        .get("media_ids")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(Value::as_i64)
                .map(|v| v as i32)
                .collect()
        })
        .unwrap_or_default()
}

pub async fn album_media_add(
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
    if !album_exists(&pool, id).await {
        return err(StatusCode::NOT_FOUND, "Album not found");
    }
    let ids = media_ids_of(&payload);
    if ids.is_empty() {
        return Json(json!({"message": "Added 0 media item(s) to album"})).into_response();
    }
    let valid: Vec<i32> = sqlx::query_scalar("SELECT id FROM blombooru_media WHERE id = ANY($1)")
        .bind(&ids)
        .fetch_all(&pool)
        .await
        .unwrap_or_default();
    let mut added = 0i64;
    for mid in valid {
        let res = sqlx::query("INSERT INTO blombooru_album_media (album_id, media_id) VALUES ($1, $2) ON CONFLICT DO NOTHING")
            .bind(id)
            .bind(mid)
            .execute(&pool)
            .await;
        if let Ok(r) = res {
            added += r.rows_affected() as i64;
        }
    }
    if added > 0 {
        touch_album(&pool, id).await;
        recalculate_all_album_metrics(&pool).await;
    }
    invalidate_all(&state).await;
    Json(json!({"message": format!("Added {} media item(s) to album", added)})).into_response()
}

pub async fn album_media_remove(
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
    if !album_exists(&pool, id).await {
        return err(StatusCode::NOT_FOUND, "Album not found");
    }
    let ids = media_ids_of(&payload);
    if !ids.is_empty() {
        let _ = sqlx::query(
            "DELETE FROM blombooru_album_media WHERE album_id = $1 AND media_id = ANY($2)",
        )
        .bind(id)
        .bind(&ids)
        .execute(&pool)
        .await;
        touch_album(&pool, id).await;
        recalculate_all_album_metrics(&pool).await;
    }
    invalidate_all(&state).await;
    Json(json!({"message": "Media removed from album"})).into_response()
}

pub async fn album_media_reorder_put(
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
    if !album_exists(&pool, id).await {
        return err(StatusCode::NOT_FOUND, "Album not found");
    }
    for (pos, mid) in media_ids_of(&payload).iter().enumerate() {
        let _ = sqlx::query("UPDATE blombooru_album_media SET sort_position = $1 WHERE album_id = $2 AND media_id = $3")
            .bind(pos as i32)
            .bind(id)
            .bind(mid)
            .execute(&pool)
            .await;
    }
    invalidate_all(&state).await;
    Json(json!({"message": "Album media order updated"})).into_response()
}

pub async fn album_media_reorder_clear(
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
    let _ =
        sqlx::query("UPDATE blombooru_album_media SET sort_position = NULL WHERE album_id = $1")
            .bind(id)
            .execute(&pool)
            .await;
    invalidate_all(&state).await;
    Json(json!({"message": "Manual media order cleared"})).into_response()
}

pub async fn album_sub_reorder_put(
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
    if !album_exists(&pool, id).await {
        return err(StatusCode::NOT_FOUND, "Album not found");
    }
    let ids: Vec<i32> = payload
        .get("album_ids")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(Value::as_i64)
                .map(|v| v as i32)
                .collect()
        })
        .unwrap_or_default();
    for (pos, cid) in ids.iter().enumerate() {
        let _ = sqlx::query("UPDATE blombooru_album_hierarchy SET sort_position = $1 WHERE parent_album_id = $2 AND child_album_id = $3")
            .bind(pos as i32)
            .bind(id)
            .bind(cid)
            .execute(&pool)
            .await;
    }
    invalidate_all(&state).await;
    Json(json!({"message": "Sub-album order updated"})).into_response()
}

pub async fn album_sub_reorder_clear(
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
    let _ = sqlx::query(
        "UPDATE blombooru_album_hierarchy SET sort_position = NULL WHERE parent_album_id = $1",
    )
    .bind(id)
    .execute(&pool)
    .await;
    invalidate_all(&state).await;
    Json(json!({"message": "Manual sub-album order cleared"})).into_response()
}

pub async fn albums_root_reorder_put(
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
    let ids: Vec<i32> = payload
        .get("album_ids")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(Value::as_i64)
                .map(|v| v as i32)
                .collect()
        })
        .unwrap_or_default();
    for (pos, aid) in ids.iter().enumerate() {
        let _ = sqlx::query("UPDATE blombooru_albums SET sort_position = $1 WHERE id = $2")
            .bind(pos as i32)
            .bind(aid)
            .execute(&pool)
            .await;
    }
    invalidate_all(&state).await;
    Json(json!({"message": "Root album order updated"})).into_response()
}

pub async fn albums_root_reorder_clear(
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
    let _ = sqlx::query("UPDATE blombooru_albums SET sort_position = NULL")
        .execute(&pool)
        .await;
    invalidate_all(&state).await;
    Json(json!({"message": "Root album manual order cleared"})).into_response()
}

async fn prune_albums(pool: &PgPool) -> i64 {
    recalculate_all_album_metrics(pool).await;
    let mut pruned: i64 = 0;
    loop {
        let leaves: Vec<i32> = sqlx::query_scalar(
            "SELECT id FROM blombooru_albums a \
             WHERE COALESCE(cached_direct_media_count, 0) = 0 \
               AND NOT EXISTS (SELECT 1 FROM blombooru_album_hierarchy h WHERE h.parent_album_id = a.id)",
        )
        .fetch_all(pool)
        .await
        .unwrap_or_default();
        if leaves.is_empty() {
            break;
        }
        let mut deleted_this_round = 0i64;
        for lid in &leaves {
            let _ = sqlx::query("DELETE FROM blombooru_album_media WHERE album_id = $1")
                .bind(lid)
                .execute(pool)
                .await;
            let _ = sqlx::query("DELETE FROM blombooru_album_hierarchy WHERE child_album_id = $1")
                .bind(lid)
                .execute(pool)
                .await;
            let res = sqlx::query("DELETE FROM blombooru_albums WHERE id = $1")
                .bind(lid)
                .execute(pool)
                .await;
            if let Ok(r) = res {
                deleted_this_round += r.rows_affected() as i64;
            }
        }
        pruned += deleted_this_round;
        if deleted_this_round == 0 {
            break;
        }
        recalculate_all_album_metrics(pool).await;
    }
    pruned
}

pub async fn albums_recalculate(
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
    if background_wanted(&params) {
        let mut initial = base_idle(json!({}));
        initial["running"] = json!(true);
        initial["started_at"] = json!(now_iso());
        if !try_start_job("recalculate_album_metrics", initial) {
            let status =
                job_status("recalculate_album_metrics").unwrap_or_else(|| base_idle(json!({})));
            return Json(json!({"status": "already_running", "job": status})).into_response();
        }
        let state2 = state.clone();
        tokio::spawn(async move {
            let result = json!({"message": "All album metrics successfully recalculated and cache invalidated"});
            let p2 = pool.clone();
            recalculate_all_album_metrics(&p2).await;
            invalidate_all(&state2).await;
            finish_job("recalculate_album_metrics", result);
        });
        let status =
            job_status("recalculate_album_metrics").unwrap_or_else(|| base_idle(json!({})));
        return Json(json!({"status": "started", "job": status})).into_response();
    }
    recalculate_all_album_metrics(&pool).await;
    invalidate_all(&state).await;
    Json(json!({"message": "All album metrics successfully recalculated and cache invalidated"}))
        .into_response()
}

pub async fn albums_prune(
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
    if background_wanted(&params) {
        let mut initial = base_idle(json!({}));
        initial["running"] = json!(true);
        initial["started_at"] = json!(now_iso());
        if !try_start_job("prune_albums", initial) {
            let status = job_status("prune_albums").unwrap_or_else(|| base_idle(json!({})));
            return Json(json!({"status": "already_running", "job": status})).into_response();
        }
        let state2 = state.clone();
        tokio::spawn(async move {
            let count = prune_albums(&pool).await;
            invalidate_all(&state2).await;
            finish_job(
                "prune_albums",
                json!({"message": "Albums have been pruned successfully", "count": count}),
            );
        });
        let status = job_status("prune_albums").unwrap_or_else(|| base_idle(json!({})));
        return Json(json!({"status": "started", "job": status})).into_response();
    }
    let count = prune_albums(&pool).await;
    invalidate_all(&state).await;
    Json(json!({"message": "Albums have been pruned successfully", "count": count})).into_response()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn csv_parser_handles_quotes() {
        let rows = parse_csv("a,1,\"x,y\",alias1\nb,4,,\"q\"\"z\"\n");
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0], vec!["a", "1", "x,y", "alias1"]);
        assert_eq!(rows[1][3], "q\"z");
    }

    #[test]
    fn tag_rating_normalization() {
        assert_eq!(
            normalize_tag_rating(Some(&json!("none"))).ok().flatten(),
            None
        );
        assert_eq!(
            normalize_tag_rating(Some(&json!("Explicit")))
                .ok()
                .flatten(),
            Some("explicit")
        );
        assert!(normalize_tag_rating(Some(&json!("bogus"))).is_err());
    }

    #[test]
    fn implied_by_replacement() {
        let groups = json!([[1, 2], [2, "srcname"], ["3"]]);
        let out = replace_in_groups(&groups, 2, "srcname", 9, 7);
        assert_eq!(out, vec![json!([1, 9]), json!([9]), json!([3])]);
    }
}

// ---------------------------------------------------------------------------
// Property tests (historical bug fixes as invariants; bounded strategies)
// ---------------------------------------------------------------------------

#[cfg(test)]
mod prop_tests {
    use super::*;
    use proptest::prelude::*;

    const FIELD_CHARS: &[char] = &[
        'a', 'b', '1', ' ', ',', '"', '\n', '\r', '_', '-', 'é', '\t',
    ];

    fn text_from(alphabet: &'static [char], max: u32) -> impl Strategy<Value = String> {
        prop::collection::vec(0..alphabet.len(), 0..=max as usize)
            .prop_map(move |idx| idx.into_iter().map(|i| alphabet[i]).collect())
    }

    /// CSV-encode one field the way a standards-compliant writer would.
    fn csv_encode_field(f: &str) -> String {
        if f.contains([',', '"', '\n', '\r']) {
            format!("\"{}\"", f.replace('"', "\"\""))
        } else {
            f.to_string()
        }
    }

    fn csv_encode(rows: &[Vec<String>]) -> String {
        rows.iter()
            .map(|r| {
                r.iter()
                    .map(|f| csv_encode_field(f))
                    .collect::<Vec<_>>()
                    .join(",")
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(48))]

        #[test]
        fn csv_quote_comma_newline_roundtrip(
            rows_in in prop::collection::vec(
                prop::collection::vec(text_from(FIELD_CHARS, 10), 1..5),
                0..5,
            ),
            trailing_newline in any::<bool>(),
        ) {
            // parse_csv drops all-empty rows; normalise the expectation accordingly.
            let mut expected_rows: Vec<Vec<String>> = Vec::new();
            for row in &rows_in {
                if row.iter().any(|f| !f.is_empty()) {
                    expected_rows.push(row.clone());
                }
            }
            let mut text = csv_encode(&rows_in);
            if trailing_newline && !text.is_empty() {
                text.push('\n');
            }
            assert_eq!(parse_csv(&text), expected_rows);
            // CRLF line endings encode identically for plain fields
            let plain_rows: Vec<Vec<String>> = rows_in.iter()
                .filter(|r| r.iter().all(|f| !f.contains(['\n', '"'])))
                .cloned().collect();
            if plain_rows.iter().all(|r| r.iter().any(|f| !f.is_empty())) {
                let crlf = plain_rows.iter()
                    .map(|r| r.iter().map(|f| csv_encode_field(f)).collect::<Vec<_>>().join(","))
                    .collect::<Vec<_>>().join("\r\n");
                assert_eq!(parse_csv(&crlf), plain_rows);
            }
        }

        #[test]
        fn csv_arbitrary_text_never_panics_and_rows_wellformed(
            s in text_from(&['a', ',', '"', '\n', '\r', '\\', ' ', 'é', '\u{0}'], 96),
        ) {
            let rows = parse_csv(&s);
            for row in &rows {
                assert!(!row.is_empty());
                assert!(row.iter().any(|f| !f.is_empty()));
            }
            // re-encoding then re-parsing is a fixed point
            let reencoded = csv_encode(&rows);
            assert_eq!(parse_csv(&reencoded), rows);
        }

        #[test]
        fn tag_rating_normalization_values(
            s in text_from(&['s', 'a', 'f', 'e', 'n', 'o', ' ', 'S', 'N', 'x', 'q', 'u', 't', 'i', 'l', 'p', 'c', 'r'], 18),
            canon_idx in 0..4usize,
            kind in 0..6usize,
        ) {
            let norm = s.trim().to_lowercase();
            let val = json!(s.clone());
            let res = normalize_tag_rating(Some(&val));
            match norm.as_str() {
                "" | "none" => assert!(res.is_ok() && res.unwrap().is_none()),
                "safe" | "questionable" | "explicit" => {
                    assert_eq!(res.unwrap(), Some(match norm.as_str() {
                        "safe" => "safe", "questionable" => "questionable", _ => "explicit",
                    }))
                }
                _ => assert!(res.is_err()),
            }
            assert!(normalize_tag_rating(None).unwrap().is_none());
            assert!(normalize_tag_rating(Some(&Value::Null)).unwrap().is_none());
            let canons = ["safe", "questionable", "explicit", "none"];
            let canon = canons[canon_idx];
            let padded = json!(format!(" {} ", canon.to_uppercase()));
            if canon == "none" {
                assert!(normalize_tag_rating(Some(&padded)).unwrap().is_none());
            } else {
                assert_eq!(normalize_tag_rating(Some(&padded)).unwrap(), Some(canon));
            }
            // non-string, non-null values are rejected
            let others = [json!(1), json!(1.5), json!(true), json!([1]), json!({"a": 1}), json!(0)];
            assert!(normalize_tag_rating(Some(&others[kind])).is_err());
        }

        #[test]
        fn replace_in_groups_oracle(
            groups_in in prop::collection::vec(
                prop::collection::vec(text_from(&['a', '1', '2', '9', ' ', '-'], 4), 0..5),
                0..5,
            ),
            src in 1..20i32,
            tgt in 1..20i32,
            row in 1..20i32,
        ) {
            // Build a JSON group list mixing ints, numeric strings and junk.
            let src_name = "src_tag";
            let json_groups: Vec<Value> = groups_in.iter().map(|g| {
                let items: Vec<Value> = g.iter().enumerate().map(|(k, tok)| {
                    match k % 4 {
                        0 => json!(src),
                        1 => json!(src_name),
                        2 => json!(tok.trim().parse::<i32>().unwrap_or(3)),
                        _ => json!(tok.clone()),
                    }
                }).collect();
                json!(items)
            }).collect();
            let groups = json!(json_groups);
            let out = replace_in_groups(&groups, src, src_name, tgt, row);
            // Independent oracle implementing the documented semantics.
            let mut expected: Vec<Value> = Vec::new();
            for grp in &json_groups {
                let mut new_grp: Vec<i32> = Vec::new();
                for item in grp.as_array().unwrap() {
                    let tid: Option<i32> = if let Some(n) = item.as_i64() {
                        Some(if n as i32 == src { tgt } else { n as i32 })
                    } else if let Some(st) = item.as_str() {
                        let st = st.trim().to_lowercase();
                        if st == src_name { Some(tgt) }
                        else { st.parse::<i32>().ok().map(|n| if n == src { tgt } else { n }) }
                    } else { None };
                    if let Some(t) = tid {
                        if t != row && !new_grp.contains(&t) { new_grp.push(t); }
                    }
                }
                if !new_grp.is_empty() {
                    new_grp.sort_unstable();
                    let v = json!(new_grp);
                    if !expected.contains(&v) { expected.push(v); }
                }
            }
            assert_eq!(out, expected);
            // structural invariants of the output itself
            let mut seen_groups: Vec<Value> = Vec::new();
            for g in &out {
                let arr = g.as_array().unwrap();
                assert!(!arr.is_empty());
                let ids: Vec<i32> = arr.iter().map(|v| v.as_i64().unwrap() as i32).collect();
                let mut sorted = ids.clone(); sorted.sort_unstable();
                assert_eq!(&ids, &sorted);
                let dedup: std::collections::HashSet<i32> = ids.iter().copied().collect();
                assert_eq!(dedup.len(), ids.len());
                assert!(!ids.contains(&row));
                if src != tgt { assert!(!ids.contains(&src)); }
                assert!(!seen_groups.contains(g));
                seen_groups.push(g.clone());
            }
        }

        #[test]
        fn replace_in_groups_name_variants_and_malformed(
            other in 1..50i32,
            junk in text_from(&['a', ' ', '"', 'x'], 8),
        ) {
            // source name matching is trim + case-insensitive; numeric strings of the source id also map.
            let groups = json!([[2, " SRC_TAG "], [2, "src_tag"], [" 2 "], [other, 2]]);
            let out = replace_in_groups(&groups, 2, "src_tag", 9, 7);
            // Groups 1-3 all collapse to [9] after replacement (name matching is
            // trim + case-insensitive, and " 2 " parses to the source id).
            assert!(out.contains(&json!([9])));
            if other != 9 && other != 7 && other != 2 {
                let mut expect = vec![other, 9]; expect.sort_unstable();
                assert!(out.contains(&json!(expect)));
            }
            // malformed group containers yield no groups
            for bad in [json!("x"), json!(3), Value::Null, json!({"a": 1})] {
                assert!(replace_in_groups(&bad, 2, "src_tag", 9, 7).is_empty());
            }
            let mixed = json!([42, "nope", [true, null, 1.5, other], []]);
            let out2 = replace_in_groups(&mixed, 2, "src_tag", 9, 7);
            if other == 7 {
                assert!(out2.is_empty(), "row-tag id must be dropped everywhere: {:?}", out2);
            } else {
                let mapped = if other == 2 { 9 } else { other };
                assert_eq!(out2, vec![json!([mapped])]);
            }
            let _ = junk;
        }

        #[test]
        fn id_list_helpers_and_rating_priority(
            ids in prop::collection::vec(-1000..1000i64, 0..8),
            ratings in prop::collection::vec(text_from(&['s', 'a', 'f', 'e', 'E', 'x', ' '], 10), 0..6),
        ) {
            let mixed: Vec<Value> = ids.iter().map(|n| json!(n)).chain([json!("s"), json!(1.5), json!(true), Value::Null]).collect();
            assert_eq!(tag_ids(&json!({"tag_ids": mixed.clone()})), ids.iter().map(|n| *n as i32).collect::<Vec<_>>());
            assert_eq!(media_ids_of(&json!({"media_ids": mixed})), ids.iter().map(|n| *n as i32).collect::<Vec<_>>());
            assert!(tag_ids(&json!({})).is_empty());
            assert!(tag_ids(&json!({"tag_ids": "nope"})).is_empty());
            assert!(media_ids_of(&json!({"media_ids": 5})).is_empty());
            for r in &ratings {
                let expected = match r.as_str() { "explicit" => 2, "questionable" => 1, _ => 0 };
                assert_eq!(rating_priority(r), expected);
            }
            assert!(rating_priority("explicit") > rating_priority("questionable"));
            assert!(rating_priority("questionable") > rating_priority("safe"));
            assert_eq!(rating_priority("Explicit"), 0);
            // category constants used by the tag writes are the canonical five
            assert_eq!(CATEGORIES, &["general", "artist", "character", "copyright", "meta"]);
        }
    }
}
