//! Settings handling compatible with upstream `backend/app/config.py`.
//!
//! `data/settings.json` is treated as a `serde_json::Value` object and merged
//! top-level over built-in defaults, exactly like upstream. Unknown keys are
//! preserved forever. Precedence for connection settings replicates upstream:
//! settings file first, then environment, then defaults.

use serde_json::{json, Value};
use std::path::PathBuf;

#[derive(Debug, Clone)]
pub struct DbConfig {
    pub host: String,
    pub port: u16,
    pub name: String,
    pub user: String,
    pub password: String,
}

impl DbConfig {
    pub fn to_json(&self) -> Value {
        json!({
            "host": self.host,
            "port": self.port,
            "name": self.name,
            "user": self.user,
            "password": self.password,
        })
    }

    /// Build from an optional JSON object (`{"host":…}`), falling back per-field
    /// to the current settings (used by the onboarding endpoint).
    pub fn from_value_or(v: Option<&Value>, fallback: &DbConfig) -> DbConfig {
        let get_str = |key: &str| {
            v.and_then(|o| o.get(key))
                .and_then(Value::as_str)
                .map(str::to_string)
        };
        DbConfig {
            host: get_str("host").unwrap_or_else(|| fallback.host.clone()),
            port: v
                .and_then(|o| o.get("port"))
                .and_then(Value::as_u64)
                .map(|p| p as u16)
                .unwrap_or(fallback.port),
            name: get_str("name").unwrap_or_else(|| fallback.name.clone()),
            user: get_str("user").unwrap_or_else(|| fallback.user.clone()),
            password: get_str("password").unwrap_or_else(|| fallback.password.clone()),
        }
    }
}

pub struct Settings {
    pub base_dir: PathBuf,
    /// Raw contents of data/settings.json ({} if absent/invalid), like upstream file_settings.
    file: Value,
}

fn default_settings() -> Value {
    json!({
        "app_name": "Blombooru-RS",
        "first_run": true,
        "last_seen_version": "",
        "database": {"host": "db", "port": 5432, "name": "blombooru", "user": "postgres", "password": ""},
        "redis": {"host": "redis", "port": 6379, "db": 0, "password": "", "enabled": false},
        "shared_tags": {"enabled": false, "host": "shared-tag-db", "port": 5432, "name": "shared_tags", "user": "postgres", "password": ""},
        "items_per_page": 64,
        "default_sort": "uploaded_at",
        "default_order": "desc",
        "popular_tags_mode": "current_page",
        "popular_tags_limit": 20,
        "sidebar_filter_mode": "rating",
        "sidebar_custom_buttons": [],
        "media_type_tags": {"image": [], "gif": [], "video": []},
        "auto_apply_ai_tags": false,
        "metadata_parsers": {
            "enabled": ["GalleryDlParser", "LoliSnatcherParser", "ExifXmpParser"],
            "priority": ["GalleryDlParser", "LoliSnatcherParser", "ExifXmpParser"],
            "exif_metadata_field_map": {
                "tags": ["XPKeywords", "dc:subject", "Keywords", "tags"],
                "rating": ["Rating", "xmp:Rating", "rating"],
                "source": ["dc:description", "ImageDescription", "source"],
                "description": ["UserComment", "Description", "description"]
            }
        },
        "similarity_weights": {"artist": 5.0, "character": 4.0, "general": 1.0, "copyright": 0.5, "meta": 0.05},
        "blur_explicit_thumbnails": false,
    })
}

fn env_nonempty(name: &str) -> Option<String> {
    std::env::var(name).ok().filter(|s| !s.is_empty())
}

impl Settings {
    pub fn base_dir() -> PathBuf {
        if let Some(dir) = env_nonempty("BLOMBOORU_BASE_DIR") {
            return PathBuf::from(dir);
        }
        std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."))
    }

    pub fn load_at(base_dir: PathBuf) -> Settings {
        let settings_file = base_dir.join("data").join("settings.json");
        let file: Value = match std::fs::read_to_string(&settings_file) {
            Ok(text) => serde_json::from_str(&text).unwrap_or_else(|_| json!({})),
            Err(_) => json!({}),
        };
        let mut settings = Settings { base_dir, file };
        // Upstream: persist a generated secret_key immediately so removing it
        // from the file can't silently rotate it (and invalidate sessions).
        if settings
            .file
            .get("secret_key")
            .and_then(Value::as_str)
            .is_none()
        {
            let secret = crate::auth::generate_secret_key();
            if let Some(obj) = settings.file.as_object_mut() {
                obj.insert("secret_key".into(), Value::String(secret));
            }
            let merged = settings.merged();
            let _ = settings.write_merged(&merged);
        }
        settings
    }

    pub fn load() -> Settings {
        Self::load_at(Self::base_dir())
    }

    /// defaults overlaid with the file's top-level keys (upstream semantics).
    pub fn merged(&self) -> Value {
        let mut out = default_settings();
        if let (Some(out_obj), Some(file_obj)) = (out.as_object_mut(), self.file.as_object()) {
            for (k, v) in file_obj {
                out_obj.insert(k.clone(), v.clone());
            }
        }
        out
    }

    fn write_merged(&self, value: &Value) -> std::io::Result<()> {
        let path = self.settings_file();
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::write(&path, serde_json::to_string_pretty(value).unwrap() + "\n")
    }

    /// Merge a patch into the file settings and persist the merged result.
    /// `secret_key` in the patch is ignored (upstream pops it in save_settings).
    pub fn save_settings(&mut self, patch: Value) {
        let mut merged = self.merged();
        if let (Some(out), Some(p)) = (merged.as_object_mut(), patch.as_object()) {
            for (k, v) in p {
                if k != "secret_key" {
                    out.insert(k.clone(), v.clone());
                }
            }
        }
        self.file = merged.clone();
        let _ = self.write_merged(&merged);
    }

    // ----- paths (identical layout to upstream) -----

    pub fn settings_file(&self) -> PathBuf {
        self.data_dir().join("settings.json")
    }
    pub fn media_dir(&self) -> PathBuf {
        self.base_dir.join("media")
    }
    pub fn original_dir(&self) -> PathBuf {
        self.media_dir().join("original")
    }
    pub fn thumbnail_dir(&self) -> PathBuf {
        self.media_dir().join("thumbnails")
    }
    pub fn transcoded_dir(&self) -> PathBuf {
        self.media_dir().join("transcoded")
    }
    pub fn stripped_cache_dir(&self) -> PathBuf {
        self.media_dir().join("cache").join("stripped")
    }
    pub fn data_dir(&self) -> PathBuf {
        self.base_dir.join("data")
    }
    pub fn models_dir(&self) -> PathBuf {
        self.data_dir().join("models")
    }
    pub fn custom_models_dir(&self) -> PathBuf {
        self.data_dir().join("custom_models")
    }
    pub fn ai_tagger_jobs_dir(&self) -> PathBuf {
        self.data_dir().join("ai_tagger_jobs")
    }
    pub fn custom_backgrounds_dir(&self) -> PathBuf {
        self.data_dir().join("custom_backgrounds")
    }
    pub fn custom_themes_dir(&self) -> PathBuf {
        self.data_dir().join("custom_themes")
    }

    pub fn ensure_dirs(&self) {
        for dir in [
            self.original_dir(),
            self.thumbnail_dir(),
            self.transcoded_dir(),
            self.stripped_cache_dir(),
            self.data_dir(),
            self.models_dir(),
            self.custom_models_dir(),
            self.ai_tagger_jobs_dir(),
            self.custom_backgrounds_dir(),
            self.custom_themes_dir(),
        ] {
            let _ = std::fs::create_dir_all(dir);
        }
    }

    // ----- accessors with upstream precedence -----

    fn file_str(&self, section: &str, key: &str) -> Option<String> {
        self.file
            .get(section)
            .and_then(|s| s.get(key))
            .and_then(Value::as_str)
            .map(str::to_string)
            .filter(|s| !s.is_empty())
    }

    fn merged_str(&self, section: &str, key: &str) -> Option<String> {
        self.merged()
            .get(section)
            .and_then(|s| s.get(key))
            .and_then(Value::as_str)
            .map(str::to_string)
    }

    pub fn database(&self) -> DbConfig {
        DbConfig {
            host: self
                .file_str("database", "host")
                .or_else(|| env_nonempty("POSTGRES_HOST"))
                .or_else(|| self.merged_str("database", "host"))
                .unwrap_or_else(|| "db".into()),
            port: self
                .file
                .get("database")
                .and_then(|d| d.get("port"))
                .and_then(Value::as_u64)
                .filter(|p| *p > 0 && *p <= 65535)
                .map(|p| p as u16)
                .or_else(|| env_nonempty("POSTGRES_PORT").and_then(|p| p.parse().ok()))
                .unwrap_or(5432),
            name: self
                .file_str("database", "name")
                .or_else(|| env_nonempty("POSTGRES_DB"))
                .or_else(|| self.merged_str("database", "name"))
                .unwrap_or_else(|| "blombooru".into()),
            user: self
                .file_str("database", "user")
                .or_else(|| env_nonempty("POSTGRES_USER"))
                .or_else(|| self.merged_str("database", "user"))
                .unwrap_or_else(|| "postgres".into()),
            password: self
                .file_str("database", "password")
                .or_else(|| env_nonempty("POSTGRES_PASSWORD"))
                .or_else(|| self.merged_str("database", "password"))
                .unwrap_or_default(),
        }
    }

    pub fn is_first_run(&self) -> bool {
        self.merged()
            .get("first_run")
            .and_then(Value::as_bool)
            .unwrap_or(true)
    }

    pub fn secret_key(&self) -> String {
        env_nonempty("BLOMBOORU_SECRET_KEY")
            .or_else(|| {
                self.merged()
                    .get("secret_key")
                    .and_then(Value::as_str)
                    .map(str::to_string)
            })
            .unwrap_or_default()
    }

    // Used by templates/admin settings in P1/P2.
    #[allow(dead_code)]
    pub fn app_name(&self) -> String {
        self.file
            .get("app_name")
            .and_then(Value::as_str)
            .map(str::to_string)
            .or_else(|| env_nonempty("APP_NAME"))
            .unwrap_or_else(|| "Blombooru-RS".into())
    }

    fn parse_bool(v: Option<&Value>) -> Option<bool> {
        match v {
            Some(Value::Bool(b)) => Some(*b),
            Some(Value::String(s)) => {
                Some(matches!(s.to_lowercase().as_str(), "true" | "1" | "yes"))
            }
            _ => None,
        }
    }

    pub fn redis_enabled(&self) -> bool {
        if let Some(b) = Self::parse_bool(self.file.get("redis").and_then(|r| r.get("enabled"))) {
            return b;
        }
        if let Ok(v) = std::env::var("REDIS_ENABLED") {
            return matches!(v.to_lowercase().as_str(), "true" | "1" | "yes");
        }
        self.merged()
            .get("redis")
            .and_then(|r| r.get("enabled"))
            .and_then(Value::as_bool)
            .unwrap_or(false)
    }

    pub fn redis_host(&self) -> String {
        if let Some(v) = self.file.get("redis").and_then(|r| r.get("host")) {
            if let Some(s) = v.as_str() {
                return s.to_string();
            }
        }
        env_nonempty("REDIS_HOST").unwrap_or_else(|| "redis".into())
    }

    pub fn redis_port(&self) -> u16 {
        if let Some(p) = self
            .file
            .get("redis")
            .and_then(|r| r.get("port"))
            .and_then(Value::as_u64)
        {
            return p as u16;
        }
        env_nonempty("REDIS_PORT")
            .and_then(|p| p.parse().ok())
            .unwrap_or(6379)
    }

    pub fn redis_db(&self) -> i64 {
        if let Some(p) = self
            .file
            .get("redis")
            .and_then(|r| r.get("db"))
            .and_then(Value::as_i64)
        {
            return p;
        }
        env_nonempty("REDIS_DB")
            .and_then(|p| p.parse().ok())
            .unwrap_or(0)
    }

    /// Upstream: file value wins if the key is present at all (even empty).
    pub fn redis_password(&self) -> Option<String> {
        if let Some(v) = self.file.get("redis").and_then(|r| r.get("password")) {
            return v.as_str().map(str::to_string);
        }
        std::env::var("REDIS_PASSWORD")
            .ok()
            .filter(|s| !s.is_empty())
    }

    pub fn require_auth(&self) -> bool {
        if let Some(b) = self.file.get("require_auth").and_then(Value::as_bool) {
            return b;
        }
        if let Ok(v) = std::env::var("BLOMBOORU_REQUIRE_AUTH") {
            return matches!(v.to_lowercase().as_str(), "true" | "1" | "yes");
        }
        self.merged()
            .get("require_auth")
            .and_then(Value::as_bool)
            .unwrap_or(false)
    }

    pub fn items_per_page(&self) -> i64 {
        self.merged()
            .get("items_per_page")
            .and_then(Value::as_i64)
            .filter(|n| *n > 0)
            .unwrap_or(64)
    }

    pub fn default_sort(&self) -> String {
        self.merged()
            .get("default_sort")
            .and_then(Value::as_str)
            .unwrap_or("uploaded_at")
            .to_string()
    }

    pub fn default_order(&self) -> String {
        self.merged()
            .get("default_order")
            .and_then(Value::as_str)
            .unwrap_or("desc")
            .to_string()
    }

    pub fn external_share_url(&self) -> Option<String> {
        self.file
            .get("external_share_url")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .or_else(|| env_nonempty("BLOMBOORU_EXTERNAL_SHARE_URL"))
    }

    pub fn current_theme_id(&self) -> String {
        self.file
            .get("theme")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .or_else(|| env_nonempty("BLOMBOORU_THEME"))
            .unwrap_or_else(|| "default_dark".into())
    }

    pub fn current_language(&self) -> String {
        self.file
            .get("language")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .or_else(|| env_nonempty("BLOMBOORU_LANGUAGE"))
            .unwrap_or_else(|| "en".into())
    }

    pub fn popular_tags_mode(&self) -> String {
        self.merged()
            .get("popular_tags_mode")
            .and_then(Value::as_str)
            .unwrap_or("current_page")
            .to_string()
    }

    pub fn popular_tags_limit(&self) -> i64 {
        self.merged()
            .get("popular_tags_limit")
            .and_then(Value::as_i64)
            .unwrap_or(20)
    }

    pub fn sidebar_filter_mode(&self) -> String {
        let v = self
            .file
            .get("sidebar_filter_mode")
            .and_then(Value::as_str)
            .map(str::to_lowercase)
            .or_else(|| env_nonempty("BLOMBOORU_SIDEBAR_FILTER_MODE"))
            .or_else(|| self.merged_str("sidebar_filter_mode", ""))
            .unwrap_or_else(|| "rating".into());
        let v = v.to_lowercase();
        if ["rating", "custom", "both", "off"].contains(&v.as_str()) {
            v
        } else {
            "rating".into()
        }
    }

    pub fn sidebar_custom_buttons(&self) -> Value {
        self.file
            .get("sidebar_custom_buttons")
            .cloned()
            .or_else(|| self.merged().get("sidebar_custom_buttons").cloned())
            .unwrap_or_else(|| json!([]))
    }

    pub fn blur_explicit_thumbnails(&self) -> bool {
        if let Some(b) = self
            .file
            .get("blur_explicit_thumbnails")
            .and_then(Value::as_bool)
        {
            return b;
        }
        if let Ok(v) = std::env::var("BLOMBOORU_BLUR_EXPLICIT_THUMBNAILS") {
            return matches!(v.to_lowercase().as_str(), "true" | "1" | "yes");
        }
        self.merged()
            .get("blur_explicit_thumbnails")
            .and_then(Value::as_bool)
            .unwrap_or(false)
    }

    pub fn custom_background(&self) -> Value {
        let mut bg = json!({
            "enabled": false, "media_id": null, "uploaded_filename": null,
            "blur": 10, "brightness": 100, "saturation": 65, "contrast": 100,
            "zoom": 100, "size": "cover", "position_x": 50, "position_y": 50, "opacity": 25
        });
        let raw_owned = self
            .file
            .get("custom_background")
            .cloned()
            .or_else(|| self.merged().get("custom_background").cloned());
        if let Some(raw) = &raw_owned {
            if let (Some(out), Some(src)) = (bg.as_object_mut(), raw.as_object()) {
                for (k, v) in src {
                    out.insert(k.clone(), v.clone());
                }
            }
        }
        bg
    }

    pub fn keybindings(&self) -> Value {
        self.file
            .get("keybindings")
            .cloned()
            .or_else(|| self.merged().get("keybindings").cloned())
            .unwrap_or_else(|| json!({}))
    }

    /// Tags auto-applied per media file type (`media_type_tags` setting).
    pub fn media_type_tags(&self, file_type: &str) -> Vec<String> {
        let v = self
            .file
            .get("media_type_tags")
            .cloned()
            .or_else(|| self.merged().get("media_type_tags").cloned())
            .unwrap_or_else(|| json!({}));
        v.get(file_type)
            .and_then(Value::as_array)
            .map(|a| {
                a.iter()
                    .filter_map(Value::as_str)
                    .map(|s| s.to_string())
                    .collect()
            })
            .unwrap_or_default()
    }

    /// (enabled, max_distance) per upstream NEAR_DUPLICATE_SETTINGS.
    pub fn near_duplicate_settings(&self) -> (bool, i64) {
        let merged = self.merged();
        let saved = self
            .file
            .get("near_duplicates")
            .cloned()
            .or_else(|| merged.get("near_duplicates").cloned());
        let enabled = saved
            .as_ref()
            .and_then(|v| v.get("enabled"))
            .and_then(Value::as_bool)
            .unwrap_or(true);
        let max_distance = saved
            .as_ref()
            .and_then(|v| v.get("max_distance"))
            .and_then(Value::as_i64)
            .unwrap_or(31)
            .clamp(0, 64);
        (enabled, max_distance)
    }

    /// Outbound proxy URL for booru/URL imports (`booru_proxy_url` setting).
    pub fn booru_proxy_url(&self) -> Option<String> {
        self.file
            .get("booru_proxy_url")
            .and_then(Value::as_str)
            .filter(|s| !s.trim().is_empty())
            .map(|s| s.trim().to_string())
            .or_else(|| {
                self.merged()
                    .get("booru_proxy_url")
                    .and_then(Value::as_str)
                    .filter(|s| !s.trim().is_empty())
                    .map(|s| s.trim().to_string())
            })
    }

    /// Max stripped-cache size in MB (0 = unlimited).
    pub fn stripped_cache_max_mb(&self) -> i64 {
        self.file
            .get("stripped_cache_max_mb")
            .and_then(Value::as_i64)
            .or_else(|| {
                self.merged()
                    .get("stripped_cache_max_mb")
                    .and_then(Value::as_i64)
            })
            .unwrap_or(0)
    }

    /// (enabled, priority, exif field map) for sidecar metadata parsers,
    /// upstream defaults applied.
    pub fn metadata_parser_settings(&self) -> (Vec<String>, Vec<String>, Value) {
        let saved = self
            .file
            .get("metadata_parsers")
            .cloned()
            .or_else(|| self.merged().get("metadata_parsers").cloned());
        let default_list: Vec<String> = ["GalleryDlParser", "LoliSnatcherParser", "ExifXmpParser"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        let get_list = |key: &str| -> Vec<String> {
            saved
                .as_ref()
                .and_then(|v| v.get(key))
                .and_then(Value::as_array)
                .map(|a| {
                    a.iter()
                        .filter_map(Value::as_str)
                        .map(|s| s.to_string())
                        .collect()
                })
                .unwrap_or_else(|| default_list.clone())
        };
        let field_map = saved
            .as_ref()
            .and_then(|v| v.get("exif_metadata_field_map"))
            .cloned()
            .unwrap_or_else(|| {
                json!({
                    "tags": ["XPKeywords", "dc:subject", "Keywords", "tags"],
                    "rating": ["Rating", "xmp:Rating", "rating"],
                    "source": ["dc:description", "ImageDescription", "source"],
                    "description": ["UserComment", "Description", "description"]
                })
            });
        (get_list("enabled"), get_list("priority"), field_map)
    }

    /// Whether AI prompt tags are auto-applied at staging (`auto_apply_ai_tags`).
    /// Upstream uses Python `bool(val)` on the raw file value, so non-bool
    /// truthy values (`1`, `"true"`, non-empty strings/arrays/objects) count.
    pub fn auto_apply_ai_tags(&self) -> bool {
        fn py_truthy(v: &Value) -> bool {
            match v {
                Value::Null => false,
                Value::Bool(b) => *b,
                Value::Number(n) => n.as_f64().map(|f| f != 0.0).unwrap_or(false),
                Value::String(s) => !s.is_empty(),
                Value::Array(a) => !a.is_empty(),
                Value::Object(o) => !o.is_empty(),
            }
        }
        if let Some(v) = self.file.get("auto_apply_ai_tags") {
            return py_truthy(v);
        }
        self.merged()
            .get("auto_apply_ai_tags")
            .map(py_truthy)
            .unwrap_or(false)
    }

    /// Category weights for similarity scoring, upstream defaults applied.
    pub fn similarity_weights(&self) -> std::collections::HashMap<String, f64> {
        let mut out: std::collections::HashMap<String, f64> = [
            ("artist", 5.0),
            ("character", 4.0),
            ("general", 1.0),
            ("copyright", 0.5),
            ("meta", 0.05),
        ]
        .iter()
        .map(|(k, v)| (k.to_string(), *v))
        .collect();
        let merged = self.merged();
        let saved_owned = self
            .file
            .get("similarity_weights")
            .cloned()
            .or_else(|| merged.get("similarity_weights").cloned());
        if let Some(saved) = saved_owned.as_ref().and_then(Value::as_object) {
            for (k, v) in saved {
                if let Some(f) = v.as_f64() {
                    out.insert(k.clone(), f.clamp(0.0, 99.99));
                }
            }
        }
        out
    }

    /// WD tagger settings with upstream defaults merged (config.py).
    pub fn wd_tagger_settings(&self) -> Value {
        let ext_defaults = json!({
            "enabled": false, "provider": "blombooru_tagger", "url": "", "api_key": "",
            "auth_header": "Authorization", "auth_prefix": "Bearer", "request_format": "multipart",
            "image_field": "file", "base64_data_uri": false, "model_name": "", "model_settings": {},
            "timeout_seconds": 60, "fallback_to_local": false
        });
        let mut merged = json!({
            "general_threshold": 0.35, "character_threshold": 0.85,
            "model_name": "wd-eva02-large-tagger-v3",
            "blacklisted_tags": [], "blacklisted_categories": [], "model_settings": {},
            "multi_frame_enabled": true, "multi_frame_max_frames": 12, "multi_frame_consistency": 30,
            "external": ext_defaults,
        });
        let merged_all = self.merged();
        let saved = self
            .file
            .get("wd_tagger")
            .cloned()
            .or_else(|| merged_all.get("wd_tagger").cloned());
        if let (Some(out), Some(src)) = (
            merged.as_object_mut(),
            saved.as_ref().and_then(Value::as_object),
        ) {
            for (k, v) in src {
                if k == "external" {
                    if let (Some(ext), Some(sext)) = (
                        out.get_mut("external").and_then(Value::as_object_mut),
                        v.as_object(),
                    ) {
                        for (ek, ev) in sext {
                            ext.insert(ek.clone(), ev.clone());
                        }
                    }
                } else {
                    out.insert(k.clone(), v.clone());
                }
            }
        }
        if merged
            .get("model_settings")
            .map(|v| !v.is_object())
            .unwrap_or(false)
        {
            merged["model_settings"] = json!({});
        }
        merged
    }

    pub fn redis_config(&self) -> Value {
        json!({
            "host": self.redis_host(),
            "port": self.redis_port(),
            "db": self.redis_db(),
            "password": self.redis_password().unwrap_or_default(),
            "enabled": self.redis_enabled(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    // Env vars are process-global; serialize tests that read/set them.
    static ENV_LOCK: Mutex<()> = Mutex::new(());

    fn temp_base(tag: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("blombooru-rs-test-{}-{}", tag, std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("data")).unwrap();
        dir
    }

    #[test]
    fn fresh_install_generates_and_persists_secret() {
        let _lock = ENV_LOCK.lock().unwrap();
        let base = temp_base("fresh");
        let s = Settings::load_at(base.clone());
        let secret = s.secret_key();
        assert_eq!(secret.len(), 64);
        assert!(s.is_first_run());
        // Reload: same secret, not regenerated.
        let s2 = Settings::load_at(base.clone());
        assert_eq!(s2.secret_key(), secret);
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn unknown_keys_survive_save() {
        let _lock = ENV_LOCK.lock().unwrap();
        let base = temp_base("unknown");
        std::fs::write(
            base.join("data/settings.json"),
            r#"{"secret_key":"keepme","first_run":false,"theme":"gruvbox_dark","custom_future_key":{"x":1}}"#,
        )
        .unwrap();
        let mut s = Settings::load_at(base.clone());
        s.save_settings(json!({"items_per_page": 32}));
        let on_disk: Value = serde_json::from_str(
            &std::fs::read_to_string(base.join("data/settings.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(on_disk["custom_future_key"], json!({"x": 1}));
        assert_eq!(on_disk["theme"], json!("gruvbox_dark"));
        assert_eq!(on_disk["items_per_page"], json!(32));
        assert_eq!(on_disk["secret_key"], json!("keepme"));
        assert_eq!(s.secret_key(), "keepme");
        assert!(!s.is_first_run());
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn database_settings_file_wins_over_env() {
        let _lock = ENV_LOCK.lock().unwrap();
        let base = temp_base("precedence");
        std::fs::write(
            base.join("data/settings.json"),
            r#"{"secret_key":"x","database":{"host":"filehost","port":5444,"name":"fdb","user":"fu","password":"fp"}}"#,
        )
        .unwrap();
        std::env::set_var("POSTGRES_HOST", "envhost");
        std::env::set_var("POSTGRES_PASSWORD", "envpass");
        let s = Settings::load_at(base.clone());
        let db = s.database();
        assert_eq!(db.host, "filehost");
        assert_eq!(db.password, "fp");
        assert_eq!(db.port, 5444);
        std::env::remove_var("POSTGRES_HOST");
        std::env::remove_var("POSTGRES_PASSWORD");
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn default_settings_expose_metadata_parsers() {
        let v = default_settings();
        let mp = v.get("metadata_parsers").expect("metadata_parsers default");
        let expected = ["GalleryDlParser", "LoliSnatcherParser", "ExifXmpParser"];
        assert_eq!(
            mp["enabled"]
                .as_array()
                .unwrap()
                .iter()
                .filter_map(Value::as_str)
                .collect::<Vec<_>>(),
            expected
        );
        assert_eq!(
            mp["priority"]
                .as_array()
                .unwrap()
                .iter()
                .filter_map(Value::as_str)
                .collect::<Vec<_>>(),
            expected
        );
        assert_eq!(
            mp["exif_metadata_field_map"]["tags"][0],
            json!("XPKeywords")
        );
        assert_eq!(
            mp["exif_metadata_field_map"]["rating"][1],
            json!("xmp:Rating")
        );
        assert_eq!(
            mp["exif_metadata_field_map"]["source"][0],
            json!("dc:description")
        );
        assert_eq!(
            mp["exif_metadata_field_map"]["description"][0],
            json!("UserComment")
        );
    }

    #[test]
    fn auto_apply_ai_tags_python_truthiness() {
        let _lock = ENV_LOCK.lock().unwrap();
        for (raw, want) in [
            ("true", true),
            ("1", true),
            ("\"true\"", true),
            ("\"1\"", true),
            ("\"yes\"", true),
            ("false", false),
            ("0", false),
            ("\"\"", false),
            ("null", false),
        ] {
            let base = temp_base("autotags");
            std::fs::write(
                base.join("data/settings.json"),
                format!(r#"{{"secret_key":"x","auto_apply_ai_tags":{}}}"#, raw),
            )
            .unwrap();
            let s = Settings::load_at(base.clone());
            assert_eq!(s.auto_apply_ai_tags(), want, "value {}", raw);
            let _ = std::fs::remove_dir_all(&base);
        }
    }

    #[test]
    fn env_secret_key_overrides_file() {
        let _lock = ENV_LOCK.lock().unwrap();
        let base = temp_base("envsecret");
        std::fs::write(
            base.join("data/settings.json"),
            r#"{"secret_key":"filesecret"}"#,
        )
        .unwrap();
        std::env::set_var("BLOMBOORU_SECRET_KEY", "envsecret");
        let s = Settings::load_at(base.clone());
        assert_eq!(s.secret_key(), "envsecret");
        std::env::remove_var("BLOMBOORU_SECRET_KEY");
        let _ = std::fs::remove_dir_all(&base);
    }
}
