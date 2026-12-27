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

fn default_toolkit_settings() -> Value {
    json!({
        "features": {
            "bigger-previews": {"enabled": true, "settings": {"size": "240"}},
            "sharp-tiles": {"enabled": true, "settings": {"mode": "auto", "maxSize": "1024", "parallel": "2"}},
            "infinite-scroll": {"enabled": true, "settings": {"distance": "800", "limit": "500", "pager": "hide"}},
            "hide-child-posts": {"enabled": true, "settings": {}},
            "child-count-badge": {"enabled": true, "settings": {}},
            "post-meta": {"enabled": true, "settings": {"tags": "merge"}},
            "booru-meta-only": {"enabled": true, "settings": {}},
            "save-as-jpg": {"enabled": true, "settings": {"format": "jpeg", "quality": 92}},
            "prefetch-neighbours": {"enabled": true, "settings": {}},
            "collapse-memory": {"enabled": true, "settings": {}},
            "sticky-sidebar": {"enabled": true, "settings": {}}
        },
        "booru_meta_only": true
    })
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
        "toolkit": default_toolkit_settings(),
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
        // Empty/whitespace secret_key counts as missing (regenerate): tokens
        // signed with an empty secret must not remain valid.
        let secret_missing = match settings.file.get("secret_key").and_then(Value::as_str) {
            Some(s) => s.trim().is_empty(),
            None => true,
        };
        if secret_missing {
            let secret = crate::auth::generate_secret_key();
            if let Some(obj) = settings.file.as_object_mut() {
                obj.insert("secret_key".into(), Value::String(secret));
            }
            // Persist only the file object (existing keys + secret_key), never
            // default DB/redis sections: writing merged defaults here would
            // make default hostnames (e.g. "db") outrank POSTGRES_HOST env on
            // the next boot (file settings have higher precedence).
            let snapshot = settings.file.clone();
            let _ = settings.write_settings_file(&snapshot);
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

    fn write_settings_file(&self, value: &Value) -> std::io::Result<()> {
        let path = self.settings_file();
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        // settings.json holds secret_key + DB/redis passwords: create it
        // owner-only (0600) on unix and tighten pre-existing loose files.
        let mut opts = std::fs::OpenOptions::new();
        opts.write(true).create(true).truncate(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let mut f = opts.open(&path)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = f.set_permissions(std::fs::Permissions::from_mode(0o600));
        }
        use std::io::Write;
        f.write_all((serde_json::to_string_pretty(value).unwrap() + "\n").as_bytes())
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
        let _ = self.write_settings_file(&merged);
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

    pub fn toolkit_config(&self) -> Value {
        let mut cfg = default_toolkit_settings();
        let Some(saved) = self.file.get("toolkit").and_then(Value::as_object) else {
            return cfg;
        };
        if let Some(features) = saved.get("features").and_then(Value::as_object) {
            for (id, sf) in features {
                let Some(df) = cfg
                    .get_mut("features")
                    .and_then(|f| f.get_mut(id))
                    .and_then(Value::as_object_mut)
                else {
                    continue;
                };
                if let Some(enabled) = sf.get("enabled").and_then(Value::as_bool) {
                    df.insert("enabled".into(), json!(enabled));
                }
                if let (Some(ds), Some(ss)) = (
                    df.get_mut("settings").and_then(Value::as_object_mut),
                    sf.get("settings").and_then(Value::as_object),
                ) {
                    for (k, v) in ss {
                        if ds.contains_key(k) && !v.is_null() {
                            ds.insert(k.clone(), v.clone());
                        }
                    }
                }
            }
        }
        // Be forgiving of the flat `{ "on": {...}, "s": { "feature.key": val } }`
        // shape found in some early settings files.
        if let Some(on) = saved.get("on").and_then(Value::as_object) {
            for (id, v) in on {
                if let (Some(df), Some(enabled)) = (
                    cfg.get_mut("features")
                        .and_then(|f| f.get_mut(id))
                        .and_then(Value::as_object_mut),
                    v.as_bool(),
                ) {
                    df.insert("enabled".into(), json!(enabled));
                }
            }
        }
        if let Some(s) = saved.get("s").and_then(Value::as_object) {
            for (path, v) in s {
                if let Some((id, key)) = path.split_once('.') {
                    if let Some(ds) = cfg
                        .get_mut("features")
                        .and_then(|f| f.get_mut(id))
                        .and_then(|f| f.get_mut("settings"))
                        .and_then(Value::as_object_mut)
                    {
                        if ds.contains_key(key) && !v.is_null() {
                            ds.insert(key.to_string(), v.clone());
                        }
                    }
                }
            }
        }
        if let Some(b) = saved.get("booru_meta_only").and_then(Value::as_bool) {
            cfg["booru_meta_only"] = json!(b);
        }
        cfg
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
    use proptest::prelude::*;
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

    // ---- Property tests (historical invariants) ----

    fn env_guard() -> std::sync::MutexGuard<'static, ()> {
        ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn prop_temp_base(tag: &str, uniq: u64) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "blombooru-cfg-prop-{tag}-{}-{uniq}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("data")).unwrap();
        dir
    }

    fn arb_json_value() -> BoxedStrategy<Value> {
        fn leaf() -> BoxedStrategy<Value> {
            prop_oneof![
                Just(Value::Null),
                any::<bool>().prop_map(Value::Bool),
                (-1000..1000i64).prop_map(|n| json!(n)),
                (0..400i64).prop_map(|n| json!(n as f64 / 4.0)),
                "[a-z0-9_ ]{0,12}".prop_map(Value::String),
            ]
            .boxed()
        }
        fn inner(depth: u32) -> BoxedStrategy<Value> {
            if depth == 0 {
                return leaf();
            }
            let child = inner(depth - 1);
            prop_oneof![
                leaf(),
                prop::collection::vec(child.clone(), 0..4).prop_map(Value::Array),
                prop::collection::vec(("[a-z][a-z0-9_]{0,10}".prop_map(|s| s), child), 0..4)
                    .prop_map(|pairs| {
                        Value::Object(
                            pairs
                                .into_iter()
                                .collect::<serde_json::Map<String, Value>>(),
                        )
                    }),
            ]
            .boxed()
        }
        inner(2)
    }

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

    fn clear_envs(names: &[&str]) {
        for n in names {
            std::env::remove_var(n);
        }
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(40))]

        /// Settings merge preserves unknown keys and the file secret_key
        /// through load + save_settings; a patch secret_key is ignored.
        #[test]
        fn prop_unknown_keys_and_secret_survive_save(
            uniq in any::<u64>(),
            suffix in "[a-z0-9_]{1,12}",
            unknown_value in arb_json_value(),
            patch_value in arb_json_value(),
            secret in "[a-f0-9]{8,64}",
            items in 1..10000i64,
        ) {
            let _guard = env_guard();
            clear_envs(&["BLOMBOORU_SECRET_KEY"]);
            let base = prop_temp_base("merge", uniq);
            let unknown_key = format!("custom_{suffix}");
            let mut obj = serde_json::Map::new();
            obj.insert("secret_key".into(), json!(secret));
            obj.insert("first_run".into(), json!(false));
            obj.insert("app_name".into(), json!("PropApp"));
            obj.insert(unknown_key.clone(), unknown_value.clone());
            std::fs::write(
                base.join("data/settings.json"),
                Value::Object(obj).to_string(),
            )
            .unwrap();

            let mut s = Settings::load_at(base.clone());
            assert_eq!(s.merged()[&unknown_key], unknown_value);
            assert_eq!(s.merged()["secret_key"], json!(secret));
            assert_eq!(s.merged()["app_name"], json!("PropApp"));
            assert!(!s.is_first_run());

            s.save_settings(json!({
                "items_per_page": items,
                "secret_key": "SHOULD_BE_IGNORED",
                "patch_custom": patch_value,
            }));
            let on_disk: Value = serde_json::from_str(
                &std::fs::read_to_string(base.join("data/settings.json")).unwrap(),
            )
            .unwrap();
            assert_eq!(on_disk[&unknown_key], unknown_value);
            assert_eq!(on_disk["secret_key"], json!(secret));
            assert_eq!(on_disk["items_per_page"], json!(items));
            assert_eq!(on_disk["patch_custom"], patch_value);
            assert_eq!(s.secret_key(), secret);

            let reloaded = Settings::load_at(base.clone());
            assert_eq!(reloaded.secret_key(), secret);
            assert_eq!(reloaded.merged()[&unknown_key], unknown_value);
            let _ = std::fs::remove_dir_all(&base);
        }

        /// Top-level merge is shallow: a file `database` object replaces the
        /// default object wholesale in merged(); defaults fill absent keys.
        #[test]
        fn prop_merged_is_top_level_overlay(
            uniq in any::<u64>(),
            host in "[a-z]{1,10}",
            port in 1000..70000i64,
        ) {
            let _guard = env_guard();
            clear_envs(&["BLOMBOORU_SECRET_KEY"]);
            let base = prop_temp_base("overlay", uniq);
            std::fs::write(
                base.join("data/settings.json"),
                json!({"secret_key": "x", "database": {"host": host, "port": port}}).to_string(),
            )
            .unwrap();
            let s = Settings::load_at(base.clone());
            let merged = s.merged();
            assert_eq!(merged["database"], json!({"host": host, "port": port}));
            assert_eq!(merged["app_name"], json!("Blombooru-RS"));
            assert_eq!(merged["items_per_page"], json!(64));
            assert!(merged.get("metadata_parsers").is_some());
            assert!(merged.get("redis").is_some());
            let _ = std::fs::remove_dir_all(&base);
        }

        /// first_run semantics: explicit false -> not first run; true,
        /// missing, or any non-boolean value -> first run.
        #[test]
        fn prop_first_run_semantics(
            uniq in any::<u64>(),
            include in any::<bool>(),
            value in arb_json_value(),
        ) {
            let _guard = env_guard();
            let base = prop_temp_base("firstrun", uniq);
            let mut obj = serde_json::Map::new();
            obj.insert("secret_key".into(), json!("x"));
            if include {
                obj.insert("first_run".into(), value.clone());
            }
            std::fs::write(base.join("data/settings.json"), Value::Object(obj).to_string()).unwrap();
            let s = Settings::load_at(base.clone());
            let expected = if include {
                value.as_bool().unwrap_or(true)
            } else {
                true
            };
            assert_eq!(s.is_first_run(), expected);
            let _ = std::fs::remove_dir_all(&base);
        }

        /// Fresh installs generate a 64-hex secret on first load, persist
        /// it, and never rotate it on reload; the auto-write preserves
        /// unknown keys already in the file. Two fresh installs differ.
        #[test]
        fn prop_fresh_secret_stable(
            uniq in any::<u64>(),
            uniq2 in any::<u64>(),
            keep in arb_json_value(),
        ) {
            let _guard = env_guard();
            clear_envs(&["BLOMBOORU_SECRET_KEY"]);
            let base = prop_temp_base("freshprop", uniq);
            std::fs::write(
                base.join("data/settings.json"),
                json!({"custom_keep": keep}).to_string(),
            )
            .unwrap();
            let s = Settings::load_at(base.clone());
            let secret = s.secret_key();
            assert_eq!(secret.len(), 64);
            assert!(secret.chars().all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase()));
            assert!(s.is_first_run());
            let on_disk: Value = serde_json::from_str(
                &std::fs::read_to_string(base.join("data/settings.json")).unwrap(),
            )
            .unwrap();
            assert_eq!(on_disk["custom_keep"], keep);
            assert_eq!(on_disk["secret_key"], json!(secret));

            let s2 = Settings::load_at(base.clone());
            assert_eq!(s2.secret_key(), secret);
            let s3 = Settings::load_at(base.clone());
            assert_eq!(s3.secret_key(), secret);

            let base2 = prop_temp_base("freshprop2", uniq2);
            assert_ne!(base, base2);
            let other = Settings::load_at(base2.clone());
            assert_eq!(other.secret_key().len(), 64);
            assert_ne!(other.secret_key(), secret);

            let _ = std::fs::remove_dir_all(&base);
            let _ = std::fs::remove_dir_all(&base2);
        }

        /// A secret_key already in the file is never regenerated, across
        /// reloads and saves.
        #[test]
        fn prop_existing_secret_never_rotated(
            uniq in any::<u64>(),
            secret in "[A-Za-z0-9._-]{1,40}",
            items in 1..500i64,
        ) {
            let _guard = env_guard();
            clear_envs(&["BLOMBOORU_SECRET_KEY"]);
            let base = prop_temp_base("keepsecret", uniq);
            std::fs::write(
                base.join("data/settings.json"),
                json!({"secret_key": secret, "first_run": false}).to_string(),
            )
            .unwrap();
            let mut s = Settings::load_at(base.clone());
            assert_eq!(s.secret_key(), secret);
            s.save_settings(json!({"items_per_page": items, "secret_key": "rotated"}));
            assert_eq!(s.secret_key(), secret);
            let s2 = Settings::load_at(base.clone());
            assert_eq!(s2.secret_key(), secret);
            let _ = std::fs::remove_dir_all(&base);
        }

        /// BLOMBOORU_SECRET_KEY env overrides the file secret while set;
        /// removing it restores the file value.
        #[test]
        fn prop_env_secret_overrides_file(
            uniq in any::<u64>(),
            word in "[a-z]{1,12}",
        ) {
            let _guard = env_guard();
            let base = prop_temp_base("envsecretp", uniq);
            let file_secret = format!("file-{word}");
            let env_secret = format!("env-{word}");
            std::fs::write(
                base.join("data/settings.json"),
                json!({"secret_key": file_secret}).to_string(),
            )
            .unwrap();
            std::env::set_var("BLOMBOORU_SECRET_KEY", &env_secret);
            let s = Settings::load_at(base.clone());
            assert_eq!(s.secret_key(), env_secret);
            std::env::remove_var("BLOMBOORU_SECRET_KEY");
            assert_eq!(s.secret_key(), file_secret);
            let _ = std::fs::remove_dir_all(&base);
        }

        /// Database precedence: nonempty file values win over env; missing
        /// file values fall back to env; with neither, built-in defaults.
        #[test]
        fn prop_database_precedence_file_env_default(
            uniq in any::<u64>(),
            word in "[a-z]{1,10}",
            file_complete in any::<bool>(),
            file_port in 1000..60000i64,
        ) {
            let _guard = env_guard();
            let env_names = ["POSTGRES_HOST", "POSTGRES_PORT", "POSTGRES_DB", "POSTGRES_USER", "POSTGRES_PASSWORD"];
            clear_envs(&env_names);
            let base = prop_temp_base("dbprec", uniq);
            let file_host = format!("filehost-{word}");
            let file_db_obj = if file_complete {
                json!({
                    "host": file_host, "port": file_port, "name": "filedb",
                    "user": "fileuser", "password": "filepass"
                })
            } else {
                json!({})
            };
            std::fs::write(
                base.join("data/settings.json"),
                json!({"secret_key": "x", "database": file_db_obj}).to_string(),
            )
            .unwrap();
            std::env::set_var("POSTGRES_HOST", "envhost");
            std::env::set_var("POSTGRES_PORT", "5999");
            std::env::set_var("POSTGRES_DB", "envdb");
            std::env::set_var("POSTGRES_USER", "envuser");
            std::env::set_var("POSTGRES_PASSWORD", "envpass");

            let s = Settings::load_at(base.clone());
            let db = s.database();
            if file_complete {
                assert_eq!(db.host, file_host);
                assert_eq!(db.port, file_port as u16);
                assert_eq!(db.name, "filedb");
                assert_eq!(db.user, "fileuser");
                assert_eq!(db.password, "filepass");
            } else {
                assert_eq!(db.host, "envhost");
                assert_eq!(db.port, 5999);
                assert_eq!(db.name, "envdb");
                assert_eq!(db.user, "envuser");
                assert_eq!(db.password, "envpass");
            }
            clear_envs(&env_names);
            let db2 = s.database();
            if file_complete {
                assert_eq!(db2.host, file_host);
                assert_eq!(db2.port, file_port as u16);
            } else {
                assert_eq!(db2.host, "db");
                assert_eq!(db2.port, 5432);
                assert_eq!(db2.name, "blombooru");
                assert_eq!(db2.user, "postgres");
                assert_eq!(db2.password, "");
            }
            let _ = std::fs::remove_dir_all(&base);
        }

        /// Out-of-range file DB ports are ignored in favour of env/default.
        #[test]
        fn prop_database_port_fallback(
            uniq in any::<u64>(),
            file_port in -10..70000i64,
            env_set in any::<bool>(),
        ) {
            let _guard = env_guard();
            clear_envs(&["POSTGRES_PORT"]);
            if env_set {
                std::env::set_var("POSTGRES_PORT", "5777");
            }
            let base = prop_temp_base("dbport", uniq);
            std::fs::write(
                base.join("data/settings.json"),
                json!({"secret_key": "x", "database": {"host": "h", "port": file_port}}).to_string(),
            )
            .unwrap();
            let s = Settings::load_at(base.clone());
            let expected: u16 = if (1..=65535).contains(&file_port) {
                file_port as u16
            } else if env_set {
                5777
            } else {
                5432
            };
            assert_eq!(s.database().port, expected);
            clear_envs(&["POSTGRES_PORT"]);
            let _ = std::fs::remove_dir_all(&base);
        }

        /// Redis host/password precedence quirks: a present file host wins
        /// even when empty; a present file password wins (None when not a
        /// string), otherwise the env value is used.
        #[test]
        fn prop_redis_precedence_quirks(
            uniq in any::<u64>(),
            mode in 0..4u32,
            word in "[a-z]{1,10}",
        ) {
            let _guard = env_guard();
            clear_envs(&["REDIS_HOST", "REDIS_PASSWORD"]);
            let base = prop_temp_base("redisprec", uniq);
            let mut redis = serde_json::Map::new();
            let (expect_host, expect_pw): (String, Option<String>) = match mode {
                // file host + file password (both strings)
                0 => {
                    redis.insert("host".into(), json!(word.clone()));
                    redis.insert("password".into(), json!("filepw"));
                    std::env::set_var("REDIS_HOST", "envhost");
                    std::env::set_var("REDIS_PASSWORD", "envpw");
                    (word.clone(), Some("filepw".to_string()))
                }
                // empty file host wins; file password missing -> env
                1 => {
                    redis.insert("host".into(), json!(""));
                    std::env::set_var("REDIS_HOST", "envhost");
                    std::env::set_var("REDIS_PASSWORD", "envpw");
                    (String::new(), Some("envpw".to_string()))
                }
                // missing both -> env host; missing password -> env
                2 => {
                    std::env::set_var("REDIS_HOST", "envhost");
                    std::env::set_var("REDIS_PASSWORD", "envpw");
                    ("envhost".to_string(), Some("envpw".to_string()))
                }
                // non-string file password -> None immediately (env ignored)
                _ => {
                    redis.insert("password".into(), json!(42));
                    std::env::set_var("REDIS_HOST", "envhost");
                    std::env::set_var("REDIS_PASSWORD", "envpw");
                    ("envhost".to_string(), None)
                }
            };
            let settings_obj = json!({"secret_key": "x", "redis": Value::Object(redis)});
            std::fs::write(base.join("data/settings.json"), settings_obj.to_string()).unwrap();
            let s = Settings::load_at(base.clone());
            assert_eq!(s.redis_host(), expect_host);
            assert_eq!(s.redis_password(), expect_pw);
            clear_envs(&["REDIS_HOST", "REDIS_PASSWORD"]);
            let _ = std::fs::remove_dir_all(&base);
        }

        /// auto_apply_ai_tags uses Python bool() truthiness on the raw file
        /// value; absent key -> false.
        #[test]
        fn prop_auto_apply_ai_tags_truthiness(
            uniq in any::<u64>(),
            value in arb_json_value(),
        ) {
            let _guard = env_guard();
            let base = prop_temp_base("autotagsp", uniq);
            std::fs::write(
                base.join("data/settings.json"),
                json!({"secret_key": "x", "auto_apply_ai_tags": value}).to_string(),
            )
            .unwrap();
            let s = Settings::load_at(base.clone());
            assert_eq!(s.auto_apply_ai_tags(), py_truthy(&value));

            std::fs::write(
                base.join("data/settings.json"),
                json!({"secret_key": "x"}).to_string(),
            )
            .unwrap();
            let s2 = Settings::load_at(base.clone());
            assert!(!s2.auto_apply_ai_tags());
            let _ = std::fs::remove_dir_all(&base);
        }

        /// Default metadata_parser settings apply when keys are absent or
        /// non-array; well-formed file lists/maps are preserved verbatim.
        #[test]
        fn prop_metadata_parser_settings(
            uniq in any::<u64>(),
            enabled_picks in prop::collection::vec(0..6usize, 0..5),
            priority_picks in prop::collection::vec(0..6usize, 0..5),
            mode in 0..4u32,
        ) {
            let _guard = env_guard();
            let pool = ["GalleryDlParser", "LoliSnatcherParser", "ExifXmpParser", "CustomParser", "", "gallerydlparser"];
            let pick = |idxs: &Vec<usize>| -> Vec<String> {
                idxs.iter().map(|i| pool[*i % pool.len()].to_string()).collect()
            };
            let enabled = pick(&enabled_picks);
            let priority = pick(&priority_picks);
            let defaults: Vec<String> = ["GalleryDlParser", "LoliSnatcherParser", "ExifXmpParser"]
                .iter().map(|s| s.to_string()).collect();

            let base = prop_temp_base("metaparsers", uniq);
            let file_obj: Value = match mode {
                0 => json!({"secret_key": "x"}),
                1 => json!({
                    "secret_key": "x",
                    "metadata_parsers": {
                        "enabled": enabled, "priority": priority,
                        "exif_metadata_field_map": {"tags": ["A", "B"], "rating": ["R"]}
                    }
                }),
                2 => json!({
                    "secret_key": "x",
                    "metadata_parsers": {"enabled": enabled}
                }),
                _ => json!({
                    "secret_key": "x",
                    "metadata_parsers": {"enabled": "notalist", "priority": 42}
                }),
            };
            std::fs::write(base.join("data/settings.json"), file_obj.to_string()).unwrap();
            let s = Settings::load_at(base.clone());
            let (got_enabled, got_priority, got_map) = s.metadata_parser_settings();
            match mode {
                0 => {
                    assert_eq!(got_enabled, defaults.clone());
                    assert_eq!(got_priority, defaults);
                    assert_eq!(got_map["tags"][0], json!("XPKeywords"));
                }
                1 => {
                    assert_eq!(got_enabled, enabled);
                    assert_eq!(got_priority, priority);
                    assert_eq!(got_map, json!({"tags": ["A", "B"], "rating": ["R"]}));
                }
                2 => {
                    assert_eq!(got_enabled, enabled);
                    assert_eq!(got_priority, defaults);
                    assert_eq!(got_map["tags"][0], json!("XPKeywords"));
                }
                _ => {
                    assert_eq!(got_enabled, defaults.clone());
                    assert_eq!(got_priority, defaults);
                }
            }
            // default_settings() itself always exposes the parser defaults.
            let dv = default_settings();
            assert_eq!(
                dv["metadata_parsers"]["enabled"]
                    .as_array().unwrap().iter().filter_map(Value::as_str).collect::<Vec<_>>(),
                vec!["GalleryDlParser", "LoliSnatcherParser", "ExifXmpParser"]
            );
            let _ = std::fs::remove_dir_all(&base);
        }

        /// items_per_page: positive file values win; non-positive -> 64.
        #[test]
        fn prop_items_per_page(
            uniq in any::<u64>(),
            n in -100..10000i64,
        ) {
            let _guard = env_guard();
            let base = prop_temp_base("itemsperpage", uniq);
            std::fs::write(
                base.join("data/settings.json"),
                json!({"secret_key": "x", "items_per_page": n}).to_string(),
            )
            .unwrap();
            let s = Settings::load_at(base.clone());
            assert_eq!(s.items_per_page(), if n > 0 { n } else { 64 });
            let _ = std::fs::remove_dir_all(&base);
        }
    }
}
