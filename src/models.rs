//! Row models matching upstream tables (see migrations). Enum columns are
//! always selected with `::text AS <name>` so they decode into String.

use chrono::{DateTime, Utc};
use serde_json::Value as JsonValue;

#[derive(Debug, Clone, sqlx::FromRow)]
pub struct MediaRow {
    pub id: i32,
    pub filename: String,
    pub path: String,
    pub transcoded_path: Option<String>,
    pub thumbnail_path: Option<String>,
    pub hash: Option<String>,
    #[allow(dead_code)] // near-duplicate matching lands in P3
    pub phash: Option<String>,
    pub file_type: String,
    pub mime_type: Option<String>,
    pub file_size: Option<i64>,
    pub width: Option<i32>,
    pub height: Option<i32>,
    pub duration: Option<f64>,
    pub rating: String,
    pub uploaded_at: DateTime<Utc>,
    pub custom_date: Option<DateTime<Utc>>,
    pub is_shared: Option<bool>,
    pub share_uuid: Option<String>,
    pub share_ai_metadata: Option<bool>,
    pub share_language: Option<String>,
    pub source: Option<String>,
    pub description: Option<String>,
    pub description_enlarged: Option<bool>,
    pub parent_id: Option<i32>,
    pub parent_sort_position: Option<i32>,
    pub has_children: bool,
}

pub const MEDIA_COLS: &str = "m.id, m.filename, m.path, m.transcoded_path, m.thumbnail_path, \
    m.hash, m.phash, m.file_type::text AS file_type, m.mime_type, m.file_size, \
    m.width, m.height, m.duration, m.rating::text AS rating, m.uploaded_at, \
    m.custom_date, m.is_shared, m.share_uuid, m.share_ai_metadata, m.share_language, \
    m.source, m.description, m.description_enlarged, m.parent_id, m.parent_sort_position, \
    EXISTS (SELECT 1 FROM blombooru_media c WHERE c.parent_id = m.id) AS has_children";

#[derive(Debug, Clone, sqlx::FromRow)]
pub struct TagRow {
    pub id: i32,
    pub name: String,
    pub category: String,
    pub rating: Option<String>,
    pub post_count: Option<i32>,
    pub created_at: Option<DateTime<Utc>>,
}

pub const TAG_COLS: &str =
    "id, name, category::text AS category, rating::text AS rating, post_count, created_at";

#[derive(Debug, Clone, sqlx::FromRow)]
pub struct MediaTagRow {
    pub media_id: i32,
    pub tag_id: i32,
    pub name: String,
    pub category: String,
    pub rating: Option<String>,
    pub post_count: Option<i32>,
    pub created_at: Option<DateTime<Utc>>,
    pub implied: bool,
    pub implied_by: Option<JsonValue>,
}

#[derive(Debug, Clone, sqlx::FromRow)]
pub struct AlbumRow {
    pub id: i32,
    pub name: String,
    pub created_at: Option<DateTime<Utc>>,
    pub updated_at: Option<DateTime<Utc>>,
    pub last_modified: Option<DateTime<Utc>>,
    pub cached_rating: String,
    pub cached_media_count: Option<i32>,
    #[allow(dead_code)] // manual reorder (P2) reads sort_position
    pub cached_direct_media_count: Option<i32>,
    #[allow(dead_code)]
    pub sort_position: Option<i32>,
    pub default_sort: Option<String>,
    pub default_order: Option<String>,
}

pub const ALBUM_COLS: &str = "id, name, created_at, updated_at, last_modified, \
    cached_rating::text AS cached_rating, cached_media_count, cached_direct_media_count, \
    sort_position, default_sort, default_order";
