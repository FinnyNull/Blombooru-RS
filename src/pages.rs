//! HTML pages via MiniJinja rendering the upstream Jinja templates verbatim
//! (web/templates/) with upstream static assets (web/static/).
//! Mirrors upstream `backend/app/main.py` page routes + template globals.

use crate::api::{check_read_access, fetch_media_by_id, media_to_json};
use crate::auth;
use crate::AppState;
use axum::extract::{Path, Query, State};
use axum::http::{header, HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::Router;
use chrono::Datelike;
use minijinja::value::Kwargs;
use minijinja::{path_loader, Environment, UndefinedBehavior, Value as MJValue};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;

pub const APP_VERSION: &str = "2.1.0";

pub fn cache_buster() -> String {
    std::env::var("BLOMBOORU_CACHE_BUSTER").unwrap_or_else(|_| APP_VERSION.to_string())
}

pub fn resolve_web_dir() -> PathBuf {
    if let Ok(d) = std::env::var("BLOMBOORU_WEB_DIR") {
        if !d.is_empty() {
            return PathBuf::from(d);
        }
    }
    let cwd_web = std::env::current_dir().unwrap_or_default().join("web");
    if cwd_web.exists() {
        return cwd_web;
    }
    let app_web = PathBuf::from("/app/web");
    if app_web.exists() {
        return app_web;
    }
    cwd_web
}

struct ThemeDef {
    id: &'static str,
    name: &'static str,
    css_path: &'static str,
    is_dark: bool,
    primary_color: &'static str,
    background_color: &'static str,
}

const BUILTIN_THEMES: &[ThemeDef] = &[
    ThemeDef {
        id: "default_dark",
        name: "Default Dark",
        css_path: "/static/css/themes/default_dark.css",
        is_dark: true,
        primary_color: "#3b82f6",
        background_color: "#0f172a",
    },
    ThemeDef {
        id: "default_light",
        name: "Default Light",
        css_path: "/static/css/themes/default_light.css",
        is_dark: false,
        primary_color: "#2563eb",
        background_color: "#eef2f7",
    },
    ThemeDef {
        id: "oled",
        name: "OLED",
        css_path: "/static/css/themes/oled.css",
        is_dark: true,
        primary_color: "#ffffff",
        background_color: "#000000",
    },
    ThemeDef {
        id: "ctp_mocha",
        name: "Catppuccin Mocha",
        css_path: "/static/css/themes/ctp_mocha.css",
        is_dark: true,
        primary_color: "#fab387",
        background_color: "#11111b",
    },
    ThemeDef {
        id: "ctp_macchiato",
        name: "Catppuccin Macchiato",
        css_path: "/static/css/themes/ctp_macchiato.css",
        is_dark: true,
        primary_color: "#f5a97f",
        background_color: "#181926",
    },
    ThemeDef {
        id: "ctp_frappe",
        name: "Catppuccin Frappé",
        css_path: "/static/css/themes/ctp_frappe.css",
        is_dark: true,
        primary_color: "#ef9f76",
        background_color: "#232634",
    },
    ThemeDef {
        id: "ctp_latte",
        name: "Catppuccin Latte",
        css_path: "/static/css/themes/ctp_latte.css",
        is_dark: false,
        primary_color: "#fe640b",
        background_color: "#dce0e8",
    },
    ThemeDef {
        id: "gruvbox_dark_hard",
        name: "gruvbox dark (hard)",
        css_path: "/static/css/themes/gruvbox_dark_hard.css",
        is_dark: true,
        primary_color: "#d79921",
        background_color: "#1d2021",
    },
    ThemeDef {
        id: "gruvbox_light_soft",
        name: "gruvbox light (soft)",
        css_path: "/static/css/themes/gruvbox_light_soft.css",
        is_dark: false,
        primary_color: "#d79921",
        background_color: "#f2e5bc",
    },
    ThemeDef {
        id: "everforest_dark_hard",
        name: "Everforest Dark (Hard)",
        css_path: "/static/css/themes/everforest_dark_hard.css",
        is_dark: true,
        primary_color: "#a7c080",
        background_color: "#1e2326",
    },
    ThemeDef {
        id: "everforest_light_soft",
        name: "Everforest Light (Soft)",
        css_path: "/static/css/themes/everforest_light_soft.css",
        is_dark: false,
        primary_color: "#8da101",
        background_color: "#f3ead3",
    },
    ThemeDef {
        id: "autumn",
        name: "Autumn",
        css_path: "/static/css/themes/autumn.css",
        is_dark: true,
        primary_color: "#d4741a",
        background_color: "#1a1815",
    },
    ThemeDef {
        id: "dracula",
        name: "Dracula",
        css_path: "/static/css/themes/dracula.css",
        is_dark: true,
        primary_color: "#bd93f9",
        background_color: "#282a36",
    },
    ThemeDef {
        id: "nord_polar_night",
        name: "Nord Polar Night",
        css_path: "/static/css/themes/nord_polar_night.css",
        is_dark: true,
        primary_color: "#88c0d0",
        background_color: "#2e3440",
    },
    ThemeDef {
        id: "nord_snow_storm",
        name: "Nord Snow Storm",
        css_path: "/static/css/themes/nord_snow_storm.css",
        is_dark: false,
        primary_color: "#5e81ac",
        background_color: "#eceff4",
    },
    ThemeDef {
        id: "rose_pine",
        name: "Rosé Pine",
        css_path: "/static/css/themes/rose_pine.css",
        is_dark: true,
        primary_color: "#c4a7e7",
        background_color: "#191724",
    },
    ThemeDef {
        id: "rose_pine_moon",
        name: "Rosé Pine Moon",
        css_path: "/static/css/themes/rose_pine_moon.css",
        is_dark: true,
        primary_color: "#c4a7e7",
        background_color: "#232136",
    },
    ThemeDef {
        id: "rose_pine_dawn",
        name: "Rosé Pine Dawn",
        css_path: "/static/css/themes/rose_pine_dawn.css",
        is_dark: false,
        primary_color: "#907aa9",
        background_color: "#faf4ed",
    },
    ThemeDef {
        id: "vapor",
        name: "Vapor",
        css_path: "/static/css/themes/vapor.css",
        is_dark: true,
        primary_color: "#3584e4",
        background_color: "#151c23",
    },
    ThemeDef {
        id: "green",
        name: "Green",
        css_path: "/static/css/themes/green.css",
        is_dark: false,
        primary_color: "#bbec96",
        background_color: "#aae5a4",
    },
];

pub(crate) fn theme_dict(theme_id: &str) -> Value {
    if let Some(t) = BUILTIN_THEMES.iter().find(|t| t.id == theme_id) {
        return json!({
            "id": t.id, "name": t.name, "css_path": t.css_path, "is_dark": t.is_dark,
            "primary_color": t.primary_color, "background_color": t.background_color, "is_custom": false,
        });
    }
    if let Some(t) = BUILTIN_THEMES.iter().find(|t| t.id == "default_dark") {
        let mut v = json!({
            "id": theme_id, "name": theme_id, "css_path": format!("/data/themes/{}.css", theme_id),
            "is_dark": t.is_dark, "primary_color": t.primary_color, "background_color": t.background_color,
            "is_custom": true,
        });
        let _ = &mut v;
        return v;
    }
    json!({})
}

pub(crate) fn theme_dict_with_backup(theme_id: &str) -> Value {
    let mut t = theme_dict(theme_id);
    if let Some(obj) = t.as_object_mut() {
        obj.insert("backup_theme".into(), theme_dict("default_dark"));
    }
    t
}

pub(crate) fn builtin_theme_dicts() -> Vec<Value> {
    let mut themes: Vec<Value> = BUILTIN_THEMES.iter().map(|t| theme_dict(t.id)).collect();
    themes.sort_by(|a, b| {
        a.get("name")
            .and_then(Value::as_str)
            .unwrap_or("")
            .cmp(b.get("name").and_then(Value::as_str).unwrap_or(""))
    });
    themes
}

pub(crate) fn translations_for(web_dir: &std::path::Path, lang: &str) -> Value {
    let en = load_locale(web_dir, "en");
    if lang == "en" {
        en
    } else {
        merge_translations(load_locale(web_dir, lang), &en)
    }
}

fn load_locale(web_dir: &std::path::Path, lang: &str) -> Value {
    let path = web_dir
        .join("static/locales")
        .join(format!("{}.json", lang));
    std::fs::read_to_string(path)
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_else(|| json!({}))
}

fn merge_translations(target: Value, fallback: &Value) -> Value {
    let (Value::Object(mut out), Value::Object(fb)) = (target, fallback) else {
        return fallback.clone();
    };
    for (k, v) in fb {
        match out.get_mut(k) {
            None => {
                out.insert(k.clone(), v.clone());
            }
            Some(cur) if cur.is_null() || cur.as_str() == Some("") => {
                *cur = v.clone();
            }
            Some(cur) if cur.is_object() && v.is_object() => {
                *cur = merge_translations(cur.clone(), v);
            }
            _ => {}
        }
    }
    Value::Object(out)
}

fn nested_get<'a>(data: &'a Value, key: &str) -> Option<&'a str> {
    let mut cur = data;
    for part in key.split('.') {
        cur = cur.get(part)?;
    }
    cur.as_str()
}

fn translate(translations: &Value, key: &str, kwargs: &Kwargs) -> String {
    let mut s = nested_get(translations, key)
        .filter(|v| !v.is_empty())
        .unwrap_or(key)
        .to_string();
    let keys: Vec<String> = kwargs.args().map(|k| k.to_string()).collect();
    for k in &keys {
        let Ok(v) = kwargs.peek::<MJValue>(k) else {
            continue;
        };
        let jv: Value = serde_json::to_value(&v).unwrap_or(Value::Null);
        let replacement = match &jv {
            Value::String(s) => s.clone(),
            Value::Number(n) => n.to_string(),
            Value::Bool(b) => b.to_string(),
            _ => v.to_string(),
        };
        s = s.replace(&format!("{{{}}}", k), &replacement);
    }
    s
}

fn custom_bg_url(bg: &Value, backgrounds_dir: &std::path::Path) -> Option<String> {
    if bg.get("enabled").and_then(Value::as_bool) != Some(true) {
        return None;
    }
    if let Some(uploaded) = bg.get("uploaded_filename").and_then(Value::as_str) {
        let fname = std::path::Path::new(uploaded)
            .file_name()
            .map(|s| s.to_string_lossy().into_owned())?;
        if backgrounds_dir.join(&fname).exists() {
            let stem = std::path::Path::new(&fname)
                .file_stem()
                .map(|s| s.to_string_lossy().into_owned())
                .unwrap_or_default();
            let token: String = stem.chars().skip(3).take(12).collect();
            return Some(format!("/api/custom-background/file?v={}", token));
        }
    }
    if let Some(mid) = bg.get("media_id").and_then(Value::as_i64) {
        if mid > 0 {
            return Some(format!("/api/media/{}/file", mid));
        }
    }
    None
}

async fn compute_is_admin(state: &Arc<AppState>, headers: &HeaderMap) -> bool {
    let token = headers
        .get(header::COOKIE)
        .and_then(|v| v.to_str().ok())
        .and_then(|c| {
            c.split(';')
                .find_map(|part| part.trim().strip_prefix("admin_token=").map(str::to_string))
        });
    let Some(token) = token else { return false };
    let secret = state.settings.read().await.secret_key();
    let Some((sub, ver)) = auth::decode_token_with_version(&token, &secret, auth::now_unix())
    else {
        return false;
    };
    let Some(pool) = state.pool.read().await.clone() else {
        return false;
    };
    matches!(auth::current_token_version(&pool, &sub).await, Some(current) if i64::from(current) == ver)
}

#[derive(Clone)]
struct PageEnvValues {
    language: String,
    keybindings: Value,
    custom_bg: Value,
    require_auth: bool,
    blur: bool,
    backgrounds_dir: PathBuf,
    toolkit: Value,
}

async fn load_page_env_values(
    state: &Arc<AppState>,
    lang_override: Option<String>,
    bg_override: Option<Value>,
) -> PageEnvValues {
    let s = state.settings.read().await;
    PageEnvValues {
        language: lang_override.unwrap_or_else(|| s.current_language()),
        keybindings: s.keybindings(),
        custom_bg: bg_override.unwrap_or_else(|| s.custom_background()),
        require_auth: s.require_auth(),
        blur: s.blur_explicit_thumbnails(),
        backgrounds_dir: s.custom_backgrounds_dir(),
        toolkit: s.toolkit_config(),
    }
}

fn make_env(state: &Arc<AppState>, values: &PageEnvValues, is_admin: bool) -> Environment<'static> {
    let web_dir = state.web_dir.clone();
    let language = values.language.clone();
    let keybindings = values.keybindings.clone();
    let custom_bg = values.custom_bg.clone();
    let require_auth = values.require_auth;
    let blur = values.blur;
    let backgrounds_dir = values.backgrounds_dir.clone();
    let en = load_locale(&web_dir, "en");
    let translations = if language == "en" {
        en
    } else {
        merge_translations(load_locale(&web_dir, &language), &en)
    };
    let translations_json = translations.to_string();
    let keybindings_json = keybindings.to_string();

    let mut env = Environment::new();
    env.set_undefined_behavior(UndefinedBehavior::Lenient);
    env.set_loader(path_loader(web_dir.join("templates")));
    env.add_global("app_version", MJValue::from(APP_VERSION));
    env.add_global("cache_buster", MJValue::from(cache_buster()));
    env.add_function("get_current_year", || chrono::Utc::now().year());
    {
        let tr = translations.clone();
        env.add_function(
            "t",
            move |key: String, kwargs: Kwargs| -> Result<String, minijinja::Error> {
                Ok(translate(&tr, &key, &kwargs))
            },
        );
    }
    env.add_function("get_translations_json", move || translations_json.clone());
    env.add_function("get_keybindings_json", move || keybindings_json.clone());
    {
        let lang = language.clone();
        env.add_function("current_language", move || lang.clone());
    }
    env.add_function("available_languages", || {
        MJValue::from_serialize(json!([
            {"id": "en", "name": "English", "native_name": "English"},
            {"id": "sv", "name": "Swedish", "native_name": "Svenska"},
            {"id": "ru", "name": "Russian", "native_name": "Русский"},
            {"id": "zh-cn", "name": "Chinese (Simplified)", "native_name": "中文（简体）"},
        ]))
    });
    {
        let bg = custom_bg.clone();
        env.add_function("custom_background", move || MJValue::from_serialize(&bg));
    }
    env.add_function(
        "custom_background_url",
        move |bg: MJValue| -> Option<String> {
            let v: Value = serde_json::to_value(&bg).unwrap_or(Value::Null);
            custom_bg_url(&v, &backgrounds_dir)
        },
    );
    env.add_function("require_auth", move || require_auth);
    env.add_function("blur_explicit_thumbnails", move || blur);
    env.add_function("is_admin", move |_req: MJValue| is_admin);
    env.add_function("canonicalize_query", |q: String| {
        crate::api::canonicalize(&q)
    });
    env.add_function("get_supported_formats_json", || "{}".to_string());
    env.add_filter("tojson", |v: MJValue| -> Result<String, minijinja::Error> {
        Ok(serde_json::to_value(&v)
            .map(|j| j.to_string())
            .unwrap_or_else(|_| "null".into()))
    });
    // Jinja2's `random` filter (pick a random item) — not builtin in MiniJinja.
    env.add_filter(
        "random",
        |v: MJValue| -> Result<MJValue, minijinja::Error> {
            let jv: Value = serde_json::to_value(&v).unwrap_or(Value::Null);
            let Value::Array(items) = jv else {
                return Err(minijinja::Error::new(
                    minijinja::ErrorKind::InvalidOperation,
                    "random filter requires a sequence",
                ));
            };
            if items.is_empty() {
                return Ok(MJValue::from(""));
            }
            let mut buf = [0u8; 4];
            getrandom::getrandom(&mut buf).map_err(|e| {
                minijinja::Error::new(minijinja::ErrorKind::InvalidOperation, e.to_string())
            })?;
            let idx = (u32::from_le_bytes(buf) as usize) % items.len();
            Ok(MJValue::from_serialize(&items[idx]))
        },
    );
    env
}

type EnvCache = std::sync::Mutex<HashMap<String, Arc<Environment<'static>>>>;

fn env_cache() -> &'static EnvCache {
    static CACHE: std::sync::OnceLock<EnvCache> = std::sync::OnceLock::new();
    CACHE.get_or_init(|| std::sync::Mutex::new(HashMap::new()))
}

/// Compiled MiniJinja environment for this exact set of render inputs, kept
/// in process so page-cache misses do not re-read locales from disk and
/// re-compile templates every time. The key contains every value baked into
/// the environment, so a settings/language change simply yields a new entry
/// instead of stale output (bounded to keep memory in check). The first miss
/// per key builds the environment on the blocking pool (locale/file reads).
async fn cached_env(
    state: &Arc<AppState>,
    values: &PageEnvValues,
    is_admin: bool,
) -> Arc<Environment<'static>> {
    // JSON keeps the fields unambiguous even when a language id or a
    // background path contains the separator characters.
    let key = serde_json::to_string(&(
        &values.language,
        is_admin,
        values.require_auth,
        values.blur,
        values.backgrounds_dir.display().to_string(),
        cache_buster(),
        &values.keybindings,
        &values.custom_bg,
    ))
    .unwrap_or_default();
    if let Ok(map) = env_cache().lock() {
        if let Some(env) = map.get(&key) {
            return env.clone();
        }
    }
    let state_for_build = state.clone();
    let values_for_build = values.clone();
    let env = match tokio::task::spawn_blocking(move || {
        make_env(&state_for_build, &values_for_build, is_admin)
    })
    .await
    {
        Ok(env) => Arc::new(env),
        Err(_) => Arc::new(make_env(state, values, is_admin)),
    };
    if let Ok(mut map) = env_cache().lock() {
        if map.len() >= 32 {
            map.clear();
        }
        map.insert(key, env.clone());
    }
    env
}

async fn render(
    state: &Arc<AppState>,
    headers: &HeaderMap,
    template: &str,
    context: Value,
    status: StatusCode,
) -> Response {
    render_inner(state, headers, template, context, status, None, None, None).await
}

#[allow(clippy::too_many_arguments)]
async fn render_inner(
    state: &Arc<AppState>,
    headers: &HeaderMap,
    template: &str,
    context: Value,
    status: StatusCode,
    lang_override: Option<String>,
    bg_override: Option<Value>,
    is_admin_override: Option<bool>,
) -> Response {
    let is_admin = match is_admin_override {
        Some(v) => v,
        None => compute_is_admin(state, headers).await,
    };
    let values = load_page_env_values(state, lang_override, bg_override).await;
    let proto = headers
        .get("x-forwarded-proto")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("http");
    let host = headers
        .get(header::HOST)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("localhost");
    let cache_key = if template == "onboarding.html" {
        None
    } else {
        let material = format!(
            "{}|{}|{}|{}|{}|{}|{}|{}|{}|{}|{}|{}|{}|{}|{}",
            status.as_u16(),
            template,
            host,
            proto,
            context,
            values.language,
            values.keybindings,
            values.custom_bg,
            values.require_auth,
            values.blur,
            is_admin,
            cache_buster(),
            values.backgrounds_dir.display(),
            APP_VERSION,
            values.toolkit
        );
        Some(crate::cache::cache_key("page", &material))
    };
    let _flight = match (&state.cache, &cache_key) {
        (Some(c), Some(k)) => {
            let (cached, flight) = c.get_bytes_coalesced(k).await;
            if let Some(bytes) = cached {
                let mut r = crate::cache::response_from_bytes(bytes, "text/html; charset=utf-8");
                *r.status_mut() = status;
                return r;
            }
            flight
        }
        _ => None,
    };
    let env = cached_env(state, &values, is_admin).await;
    let tmpl = match env.get_template(template) {
        Ok(t) => t,
        Err(e) => {
            tracing::error!("template {} load failed: {}", template, e);
            return (StatusCode::INTERNAL_SERVER_ERROR, "Template error").into_response();
        }
    };
    // Inject a `request`-shaped value like upstream's Starlette request
    // (templates use request.url.path / request.base_url / request.url).
    let mut context = context;
    {
        let path = match template {
            "index.html" | "onboarding.html" => "/".to_string(),
            "admin.html" => "/admin".to_string(),
            "login.html" => "/login".to_string(),
            "forgot_password.html" => "/forgot-password".to_string(),
            "media.html" => {
                let mid = context.get("media_id").and_then(Value::as_i64).unwrap_or(0);
                match context.get("album_id").and_then(Value::as_i64) {
                    Some(aid) => format!("/album/{}/media/{}", aid, mid),
                    None => format!("/media/{}", mid),
                }
            }
            "shared.html" => format!(
                "/shared/{}",
                context
                    .get("share_uuid")
                    .and_then(Value::as_str)
                    .unwrap_or("")
            ),
            "tags_gallery.html" => "/tags".to_string(),
            "albums.html" => "/albums".to_string(),
            "album.html" => format!(
                "/album/{}",
                context.get("album_id").and_then(Value::as_i64).unwrap_or(0)
            ),
            "theme_preview.html" => "/theme-preview".to_string(),
            _ => "/404".to_string(),
        };
        let proto = headers
            .get("x-forwarded-proto")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("http");
        let host = headers
            .get(header::HOST)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("localhost");
        let base_url = format!("{}://{}/", proto, host);
        if let Some(obj) = context.as_object_mut() {
            obj.insert("toolkit_settings".into(), values.toolkit.clone());
            obj.insert(
                "request".into(),
                json!({"url": {"path": path}, "base_url": base_url}),
            );
            obj.insert("request_base_url".into(), json!(base_url));
            obj.insert(
                "request_url_full".into(),
                json!(format!("{}://{}{}", proto, host, path)),
            );
            obj.entry("request_query_q".to_string())
                .or_insert_with(|| json!(""));
        }
    }
    match tmpl.render(context) {
        Ok(html) => {
            let bytes = axum::body::Bytes::from(html);
            if status == StatusCode::OK {
                if let (Some(c), Some(k)) = (&state.cache, &cache_key) {
                    c.set_bytes(k, bytes.clone()).await;
                }
            }
            let mut r = crate::cache::response_from_bytes(bytes, "text/html; charset=utf-8");
            *r.status_mut() = status;
            r
        }
        Err(e) => {
            tracing::error!("template {} render failed: {}", template, e);
            (StatusCode::INTERNAL_SERVER_ERROR, "Template render error").into_response()
        }
    }
}

async fn snapshot_context(state: &Arc<AppState>) -> HashMap<String, Value> {
    let s = state.settings.read().await;
    let mut m = HashMap::new();
    m.insert("app_name".into(), json!(s.app_name()));
    m
}

pub async fn not_found_page(State(state): State<Arc<AppState>>, headers: HeaderMap) -> Response {
    let ctx = snapshot_context(&state).await;
    render(
        &state,
        &headers,
        "404.html",
        json!(ctx),
        StatusCode::NOT_FOUND,
    )
    .await
}

pub async fn index_page(State(state): State<Arc<AppState>>, headers: HeaderMap) -> Response {
    let (first_run, app_name) = {
        let s = state.settings.read().await;
        (s.is_first_run(), s.app_name())
    };
    if first_run {
        // The onboarding template only interpolates uppercase settings.*
        // keys (APP_NAME, DB_HOST, ...) that full merged settings never
        // provide, so those fields render empty today. Pass an empty
        // object rather than the full merged settings, which carry the
        // DB/redis passwords and secret_key.
        return render(
            &state,
            &headers,
            "onboarding.html",
            json!({"app_name": app_name, "settings": Value::Object(serde_json::Map::new())}),
            StatusCode::OK,
        )
        .await;
    }
    let s = state.settings.read().await;
    render(
        &state,
        &headers,
        "index.html",
        json!({
            "app_name": app_name,
            "default_sort": s.default_sort(),
            "default_order": s.default_order(),
            "popular_tags_mode": s.popular_tags_mode(),
            "popular_tags_limit": s.popular_tags_limit(),
            "sidebar_filter_mode": s.sidebar_filter_mode(),
            "sidebar_custom_buttons": s.sidebar_custom_buttons(),
        }),
        StatusCode::OK,
    )
    .await
}

pub async fn admin_page(State(state): State<Arc<AppState>>, headers: HeaderMap) -> Response {
    if !compute_is_admin(&state, &headers).await {
        return axum::response::Redirect::to("/login?return=%2Fadmin").into_response();
    }
    let (app_name, theme_id) = {
        let s = state.settings.read().await;
        (s.app_name(), s.current_theme_id())
    };
    render_inner(
        &state,
        &headers,
        "admin.html",
        json!({"app_name": app_name, "current_theme": theme_dict(&theme_id)}),
        StatusCode::OK,
        None,
        None,
        Some(true),
    )
    .await
}

fn safe_return_url(raw: Option<&str>) -> String {
    match raw {
        Some(r) if r.starts_with('/') && !r.starts_with("//") => r.to_string(),
        _ => "/".to_string(),
    }
}

pub async fn login_page(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Query(params): Query<HashMap<String, String>>,
) -> Response {
    let return_url = safe_return_url(params.get("return").map(|s| s.as_str()));
    let app_name = state.settings.read().await.app_name();
    render(
        &state,
        &headers,
        "login.html",
        json!({"app_name": app_name, "return_url": return_url, "is_login_page": true}),
        StatusCode::OK,
    )
    .await
}

pub async fn forgot_password_page(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
) -> Response {
    let app_name = state.settings.read().await.app_name();
    render(
        &state,
        &headers,
        "forgot_password.html",
        json!({"app_name": app_name, "is_login_page": true}),
        StatusCode::OK,
    )
    .await
}

async fn media_exists(state: &Arc<AppState>, id: i32) -> bool {
    let pool = state.pool.read().await.clone();
    let Some(pool) = pool else { return false };
    sqlx::query_as::<_, (i32,)>("SELECT id FROM blombooru_media WHERE id = $1")
        .bind(id)
        .fetch_optional(&pool)
        .await
        .ok()
        .flatten()
        .is_some()
}

pub async fn media_page(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(id): Path<i32>,
) -> Response {
    media_page_inner(state, headers, id, None).await
}

pub async fn album_media_page(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path((album_id, id)): Path<(i32, i32)>,
) -> Response {
    media_page_inner(state, headers, id, Some(album_id)).await
}

async fn media_page_inner(
    state: Arc<AppState>,
    headers: HeaderMap,
    id: i32,
    album_id: Option<i32>,
) -> Response {
    // This page embeds media data (media_to_json), so when require_auth
    // is on, unauthenticated visitors are sent to login — same gating
    // the media APIs apply via check_read_access.
    if check_read_access(&state, &headers, &HashMap::new())
        .await
        .is_err()
    {
        let login_url = match album_id {
            Some(aid) => format!("/login?return=%2Falbum%2F{}%2Fmedia%2F{}", aid, id),
            None => format!("/login?return=%2Fmedia%2F{}", id),
        };
        return axum::response::Redirect::to(&login_url).into_response();
    }
    if !media_exists(&state, id).await {
        return not_found_page(State(state), headers).await;
    }
    let (app_name, sidebar_filter_mode, external_share_url, media_val) = {
        let s = state.settings.read().await;
        let pool = state.pool.read().await.clone();
        let mv = match pool {
            Some(p) => fetch_media_by_id(&p, id)
                .await
                .map(|m| media_to_json(&m, None)),
            None => None,
        };
        (
            s.app_name(),
            s.sidebar_filter_mode(),
            s.external_share_url(),
            mv,
        )
    };
    let mut ctx = json!({
        "app_name": app_name,
        "media_id": id,
        "media": media_val,
        "sidebar_filter_mode": sidebar_filter_mode,
        "external_share_url": external_share_url,
    });
    if let Some(aid) = album_id {
        ctx["album_id"] = json!(aid);
    }
    render(&state, &headers, "media.html", ctx, StatusCode::OK).await
}

pub async fn shared_page(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(uuid): Path<String>,
) -> Response {
    let pool = state.pool.read().await.clone();
    let (app_name, theme_id, lang) = {
        let s = state.settings.read().await;
        (s.app_name(), s.current_theme_id(), s.current_language())
    };
    let mut ctx = json!({
        "app_name": app_name,
        "share_uuid": uuid,
        "is_shared_page": true,
        "current_theme": theme_dict(&theme_id),
    });
    let mut lang_override: Option<String> = None;
    if let Some(p) = pool {
        let row: Option<crate::models::MediaRow> = sqlx::query_as(&format!(
            "SELECT {} FROM blombooru_media m WHERE m.share_uuid = $1 AND m.is_shared = TRUE",
            crate::models::MEDIA_COLS
        ))
        .bind(&uuid)
        .fetch_optional(&p)
        .await
        .ok()
        .flatten();
        if let Some(m) = row {
            ctx["og_image"] = json!(if m.thumbnail_path.is_some() {
                format!("/api/shared/{}/thumbnail", uuid)
            } else {
                format!("/api/shared/{}/file", uuid)
            });
            if let Some(sl) = &m.share_language {
                lang_override = Some(sl.clone());
                ctx["html_lang"] = json!(sl);
            }
            ctx["media"] = media_to_json(&m, None);
        }
    }
    let cur_lang = lang_override.clone().unwrap_or(lang);
    ctx["current_language_value"] = json!(cur_lang);
    render_inner(
        &state,
        &headers,
        "shared.html",
        ctx,
        StatusCode::OK,
        lang_override,
        None,
        None,
    )
    .await
}

pub async fn tags_page(State(state): State<Arc<AppState>>, headers: HeaderMap) -> Response {
    let s = state.settings.read().await;
    render(
        &state,
        &headers,
        "tags_gallery.html",
        json!({
            "app_name": s.app_name(),
            "default_sort": "post_count",
            "default_order": "desc",
            "sidebar_filter_mode": s.sidebar_filter_mode(),
            "sidebar_custom_buttons": s.sidebar_custom_buttons(),
        }),
        StatusCode::OK,
    )
    .await
}

pub async fn albums_page(State(state): State<Arc<AppState>>, headers: HeaderMap) -> Response {
    let pool = state.pool.read().await.clone();
    let has_manual_order = match pool {
        Some(p) => sqlx::query_scalar::<_, i64>(
            "SELECT COUNT(*) FROM blombooru_albums a \
             WHERE NOT EXISTS (SELECT 1 FROM blombooru_album_hierarchy h WHERE h.child_album_id = a.id) \
             AND a.sort_position IS NOT NULL",
        )
        .fetch_one(&p)
        .await
        .unwrap_or(0)
            > 0,
        None => false,
    };
    let s = state.settings.read().await;
    let (default_sort, default_order) = if has_manual_order {
        ("manual".to_string(), "asc".to_string())
    } else {
        (s.default_sort(), s.default_order())
    };
    render(
        &state,
        &headers,
        "albums.html",
        json!({
            "app_name": s.app_name(),
            "default_sort": default_sort,
            "default_order": default_order,
            "has_manual_order": has_manual_order,
            "popular_tags_mode": s.popular_tags_mode(),
            "popular_tags_limit": s.popular_tags_limit(),
            "sidebar_filter_mode": s.sidebar_filter_mode(),
            "sidebar_custom_buttons": s.sidebar_custom_buttons(),
        }),
        StatusCode::OK,
    )
    .await
}

pub async fn album_page(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(id): Path<i32>,
) -> Response {
    let pool_opt = {
        let guard = state.pool.read().await;
        guard.clone()
    };
    let Some(pool) = pool_opt else {
        return not_found_page(State(state), headers).await;
    };
    let album: Option<crate::models::AlbumRow> = sqlx::query_as(&format!(
        "SELECT {} FROM blombooru_albums WHERE id = $1",
        crate::models::ALBUM_COLS
    ))
    .bind(id)
    .fetch_optional(&pool)
    .await
    .ok()
    .flatten();
    let Some(album) = album else {
        return not_found_page(State(state), headers).await;
    };
    let has_manual_media: bool = sqlx::query_scalar::<_, i64>(
        "SELECT COUNT(*) FROM blombooru_album_media WHERE album_id = $1 AND sort_position IS NOT NULL",
    )
    .bind(id)
    .fetch_one(&pool)
    .await
    .unwrap_or(0)
        > 0;
    let has_manual_sub: bool = sqlx::query_scalar::<_, i64>(
        "SELECT COUNT(*) FROM blombooru_album_hierarchy WHERE parent_album_id = $1 AND sort_position IS NOT NULL",
    )
    .bind(id)
    .fetch_one(&pool)
    .await
    .unwrap_or(0)
        > 0;
    let has_manual_order = has_manual_media || has_manual_sub;
    let s = state.settings.read().await;
    let (default_sort, default_order) = if let Some(ds) = &album.default_sort {
        let ord = if ds == "manual" {
            "asc".to_string()
        } else {
            album
                .default_order
                .clone()
                .unwrap_or_else(|| s.default_order())
        };
        (ds.clone(), ord)
    } else if has_manual_order {
        ("manual".to_string(), "asc".to_string())
    } else {
        (s.default_sort(), s.default_order())
    };
    render(
        &state,
        &headers,
        "album.html",
        json!({
            "app_name": s.app_name(),
            "album_id": id,
            "default_sort": default_sort,
            "default_order": default_order,
            "album_default_sort": album.default_sort,
            "album_default_order": album.default_order,
            "has_manual_order": has_manual_order,
            "popular_tags_mode": s.popular_tags_mode(),
            "popular_tags_limit": s.popular_tags_limit(),
            "sidebar_filter_mode": s.sidebar_filter_mode(),
            "sidebar_custom_buttons": s.sidebar_custom_buttons(),
        }),
        StatusCode::OK,
    )
    .await
}

pub async fn theme_preview_page(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
) -> Response {
    if !compute_is_admin(&state, &headers).await {
        return axum::response::Redirect::to("/login?return=%2Ftheme-preview").into_response();
    }
    let theme_id = state.settings.read().await.current_theme_id();
    render_inner(
        &state,
        &headers,
        "theme_preview.html",
        json!({
            "app_name": "Blombooru",
            "current_theme": theme_dict(&theme_id),
            "backup_theme": Value::Null,
        }),
        StatusCode::OK,
        None,
        Some(json!({"enabled": false})),
        Some(true),
    )
    .await
}

pub async fn favicon(State(state): State<Arc<AppState>>) -> Response {
    let path = state.web_dir.join("static/favicon.ico");
    match tokio::fs::read(&path).await {
        Ok(bytes) => {
            let mut r = Response::new(axum::body::Body::from(bytes));
            r.headers_mut()
                .insert(header::CONTENT_TYPE, "image/x-icon".parse().unwrap());
            r
        }
        Err(_) => StatusCode::NOT_FOUND.into_response(),
    }
}

pub async fn service_worker(State(state): State<Arc<AppState>>) -> Response {
    let path = state.web_dir.join("static/sw.js");
    match tokio::fs::read_to_string(&path).await {
        Ok(text) => {
            let text = text
                .replace("__APP_VERSION__", &cache_buster())
                .replace("__DEBUG__", "false");
            let mut r = Response::new(axum::body::Body::from(text));
            r.headers_mut().insert(
                header::CONTENT_TYPE,
                "application/javascript".parse().unwrap(),
            );
            r
        }
        Err(_) => StatusCode::NOT_FOUND.into_response(),
    }
}

pub async fn manifest(State(state): State<Arc<AppState>>) -> Response {
    let (app_name, theme_id) = {
        let s = state.settings.read().await;
        (s.app_name(), s.current_theme_id())
    };
    let theme = theme_dict(&theme_id);
    let cb = cache_buster();
    axum::Json(json!({
        "name": app_name,
        "short_name": app_name,
        "display": "standalone",
        "start_url": "/",
        "theme_color": theme.get("primary_color").cloned().unwrap_or_else(|| json!("#3b82f6")),
        "background_color": theme.get("background_color").cloned().unwrap_or_else(|| json!("#0f172a")),
        "icons": [
            {"src": format!("/static/images/pwa-icon.png?v={}", cb), "sizes": "512x512", "type": "image/png"},
            {"src": format!("/static/images/pwa-icon-192.png?v={}", cb), "sizes": "192x192", "type": "image/png"},
        ],
    }))
    .into_response()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_env(template: &'static str) -> Environment<'static> {
        let mut env = Environment::new();
        env.set_undefined_behavior(UndefinedBehavior::Lenient);
        env.add_template("t", template).unwrap();
        env
    }

    #[test]
    fn map_unpack_iteration() {
        let env = test_env("{% for k in m %}{{ k }}={{ m[k] }};{% endfor %}");
        let out = env
            .get_template("t")
            .unwrap()
            .render(json!({"m": {"a": 1, "b": 2}}))
            .unwrap();
        assert_eq!(out, "a=1;b=2;");
    }

    #[test]
    fn dict_unpack_merge_and_values_first() {
        let env = test_env(
            "{% set m = {'a': 1} %}{% set m = dict(m, b=2) %}{{ m.b }} {{ m | length }} {{ m[m|first] }}",
        );
        let out = env.get_template("t").unwrap().render(json!({})).unwrap();
        assert_eq!(out, "2 2 1");
    }
}

#[allow(clippy::items_after_test_module)]
pub fn page_routes() -> Router<Arc<AppState>> {
    Router::new()
        .route("/", get(index_page))
        .route("/admin", get(admin_page))
        .route("/login", get(login_page))
        .route("/forgot-password", get(forgot_password_page))
        .route("/media/{id}", get(media_page))
        .route("/album/{album_id}/media/{id}", get(album_media_page))
        .route("/shared/{uuid}", get(shared_page))
        .route("/tags", get(tags_page))
        .route("/albums", get(albums_page))
        .route("/album/{id}", get(album_page))
        .route("/theme-preview", get(theme_preview_page))
        .route("/favicon.ico", get(favicon))
        .route("/sw.js", get(service_worker))
        .route("/manifest.json", get(manifest))
}
