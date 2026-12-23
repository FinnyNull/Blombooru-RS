//! Upload sessions + chunked/archive uploads (P2), storage-compatible with
//! upstream: sessions live in `media/cache/upload-sessions/<uuid>/meta.json`
//! with `raw/` staged files and `thumbs/<item_id>.webp`; chunked uploads in
//! `media/cache/media-chunks/` and `media/cache/archive-chunks/` with
//! `meta.json` + `chunk_<i>` files. Shapes/semantics mirror upstream
//! `routes/uploads/*` and `routes/media/chunked.py`.

use crate::api::pool;
use crate::maintenance::{
    phash_for_file, run_ffmpeg_transcode, transcode_required, transcode_target_ext, SUPPORTED_EXTS,
};
use crate::media as media_helpers;
use crate::write::{escalate, invalidate_all, probe_image, probe_video, recount_tags, sniff_type};
use crate::AppState;
use axum::extract::{Multipart, Path as AxumPath, Query, State};
use axum::http::{header, HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use chrono::{DateTime, Utc};
use serde_json::{json, Map, Value};
use sqlx::PgPool;
use std::collections::{HashMap, HashSet};
use std::io::{Read, Write};
use std::path::{Component, Path, PathBuf};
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

fn session_lock(sid: &str) -> Arc<tokio::sync::Mutex<()>> {
    static LOCKS: std::sync::OnceLock<
        std::sync::Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
    > = std::sync::OnceLock::new();
    let map = LOCKS.get_or_init(|| std::sync::Mutex::new(HashMap::new()));
    let mut guard = map.lock().unwrap_or_else(|e| e.into_inner());
    guard
        .entry(sid.to_string())
        .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(())))
        .clone()
}

async fn lock_session(sid: &str) -> tokio::sync::OwnedMutexGuard<()> {
    session_lock(sid).lock_owned().await
}

// ---------------------------------------------------------------------------
// IDs (uuid4 / uuid4()[:12] like upstream, via getrandom)
// ---------------------------------------------------------------------------

fn rand_bytes(n: usize) -> Vec<u8> {
    let mut buf = vec![0u8; n];
    getrandom::getrandom(&mut buf).expect("OS RNG unavailable");
    buf
}

pub(crate) fn new_session_id() -> String {
    let mut b = rand_bytes(16);
    b[6] = (b[6] & 0x0f) | 0x40;
    b[8] = (b[8] & 0x3f) | 0x80;
    let h = hex::encode(&b);
    format!(
        "{}-{}-{}-{}-{}",
        &h[0..8],
        &h[8..12],
        &h[12..16],
        &h[16..20],
        &h[20..32]
    )
}

fn new_item_id() -> String {
    new_session_id()[..12].to_string()
}

pub(crate) fn valid_chunk_id(id: &str) -> bool {
    id.len() == 36
        && id
            .chars()
            .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase() || c == '-')
        && id
            .chars()
            .all(|c| c == '-' || c.is_ascii_digit() || ('a'..='f').contains(&c))
}

// ---------------------------------------------------------------------------
// Upload size/count caps (generous constants, not config): legitimately
// large media/archives keep working while RAM/disk amplification from a
// single request or archive is bounded.
// ---------------------------------------------------------------------------

const MAX_CHUNK_BYTES: u64 = 99 * 1024 * 1024;
const MAX_TOTAL_CHUNKS: i64 = 100_000;
const MAX_ASSEMBLED_BYTES: u64 = 20 * 1024 * 1024 * 1024;
const MAX_SESSION_FILE_BYTES: u64 = 10 * 1024 * 1024 * 1024;
const MAX_ARCHIVE_ENTRIES: usize = 100_000;
const MAX_EXTRACTED_ENTRY_BYTES: u64 = 5 * 1024 * 1024 * 1024;
const MAX_EXTRACTED_TOTAL_BYTES: u64 = 20 * 1024 * 1024 * 1024;
const ZIP_RATIO_MIN_BYTES: u64 = 10 * 1024 * 1024;
const ZIP_RATIO_MAX: u64 = 1000;

#[allow(dead_code)]
pub(crate) enum PartStreamError {
    TooLarge,
    Read(String),
    Write(String),
}

/// Stream one multipart field to `out` chunk-by-chunk (never whole-buffer),
/// refusing more than `cap` bytes. The caller deletes the partial file.
pub(crate) async fn stream_field_to_file(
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

/// Staged-item ids are `[A-Za-z0-9_-]+` (see `new_item_id`); anything else
/// (path separators, dots) must never reach a filesystem path join.
fn valid_item_id(id: &str) -> bool {
    !id.is_empty()
        && id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
}

fn now_epoch() -> f64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
}

fn iso_now() -> String {
    Utc::now().format("%Y-%m-%dT%H:%M:%S.%6f+00:00").to_string()
}

/// Parse a timestamp string with broad format coverage (ISO incl.
/// compact/`T`-less/timezone forms, `YYYY-MM-DDTHH:MM`, space datetimes,
/// slash and RFC-style dates, epoch strings) and **no** auto-detection
/// bounds, mirroring upstream `parse_explicit_custom_date`. This is the
/// *explicit* parser: only user-supplied custom dates and already
/// resolved/stored ISO strings may use it. Automatic picks (booru,
/// sidecar, client, embedded/container dates in `resolve_date` and the
/// batch scan-dates path) must use [`parse_candidate_ts`], which enforces
/// upstream `parse_candidate_datetime` bounds (year >= 1970, no epoch
/// zero / 1904 epoch, nothing more than 24h in the future).
pub(crate) fn parse_ts(s: &str) -> Option<DateTime<Utc>> {
    crate::sidecar_parsers::parse_explicit_datetime_str(s)
}

/// Explicit custom-date parse (upstream `parse_explicit_custom_date`):
/// same implementation as [`parse_ts`], named for call-site clarity so
/// automatic paths cannot pick it up by accident.
pub(crate) fn parse_explicit_ts(s: &str) -> Option<DateTime<Utc>> {
    parse_ts(s)
}

/// Bounded candidate parse (upstream `parse_candidate_datetime`):
/// rejects zero dates, pre-1970, the 1904 QuickTime epoch, and dates
/// more than 24h in the future.
pub(crate) fn parse_candidate_ts(s: &str) -> Option<DateTime<Utc>> {
    let s = s.trim();
    if s.is_empty() {
        return None;
    }
    crate::sidecar_parsers::parse_candidate_datetime(&Value::String(s.to_string()))
}

fn iso_of(dt: &DateTime<Utc>) -> String {
    dt.format("%Y-%m-%dT%H:%M:%S.%6f+00:00").to_string()
}

// ---------------------------------------------------------------------------
// Session store
// ---------------------------------------------------------------------------

fn sessions_root(base: &Path) -> PathBuf {
    base.join("media/cache/upload-sessions")
}

pub(crate) fn session_dir(base: &Path, sid: &str) -> PathBuf {
    let safe = Path::new(sid)
        .file_name()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_default();
    sessions_root(base).join(safe)
}

pub(crate) fn chunk_root(base: &Path, archive: bool) -> PathBuf {
    base.join(if archive {
        "media/cache/archive-chunks"
    } else {
        "media/cache/media-chunks"
    })
}

pub(crate) fn load_meta(base: &Path, sid: &str) -> Option<Value> {
    let dir = session_dir(base, sid);
    if !dir.is_dir() {
        return None;
    }
    let meta_path = dir.join("meta.json");
    match std::fs::read_to_string(&meta_path)
        .ok()
        .and_then(|t| serde_json::from_str::<Value>(&t).ok())
        .filter(|v| v.get("items").map(|i| i.is_object()).unwrap_or(false))
    {
        Some(mut m) => {
            if m.get("session_id").is_none() {
                m["session_id"] = json!(sid);
            }
            Some(m)
        }
        None => Some(json!({
            "session_id": sid,
            "created_at": now_epoch(),
            "updated_at": now_epoch(),
            "items": {},
        })),
    }
}

fn save_meta(base: &Path, meta: &Value) {
    let Some(sid) = meta.get("session_id").and_then(Value::as_str) else {
        return;
    };
    let dir = session_dir(base, sid);
    if std::fs::create_dir_all(&dir).is_err() {
        return;
    }
    let mut stamped = meta.clone();
    stamped["updated_at"] = json!(now_epoch());
    if let Ok(text) = serde_json::to_string_pretty(&stamped) {
        if let Err(e) = std::fs::write(dir.join("meta.json"), text) {
            tracing::warn!("failed to save upload session {}: {}", sid, e);
        }
    }
}

fn items_of(meta: &Value) -> &Map<String, Value> {
    static EMPTY: std::sync::OnceLock<Map<String, Value>> = std::sync::OnceLock::new();
    meta.get("items")
        .and_then(Value::as_object)
        .unwrap_or_else(|| EMPTY.get_or_init(Map::new))
}

fn items_of_mut(meta: &mut Value) -> &mut Map<String, Value> {
    if meta.get("items").map(|v| !v.is_object()).unwrap_or(true) {
        meta["items"] = json!({});
    }
    meta["items"].as_object_mut().expect("items object")
}

async fn load_session_or_404(
    state: &Arc<AppState>,
    sid: &str,
) -> Result<(PathBuf, Value), Response> {
    let base = state.settings.read().await.base_dir.clone();
    match load_meta(&base, sid) {
        Some(m) => Ok((base, m)),
        None => Err(err(
            StatusCode::NOT_FOUND,
            "Upload session not found or expired",
        )),
    }
}

// ---------------------------------------------------------------------------
// Tag preview / implications
// ---------------------------------------------------------------------------

#[derive(Clone)]
struct Cand {
    name: String,
    category: Option<String>,
    pub(crate) rating: Option<String>,
    user_assigned: bool,
    pub(crate) source: String,
}

pub(crate) async fn fetch_implications(pool: &PgPool) -> Vec<(Vec<i32>, Vec<i32>)> {
    let imp_ids: Vec<i32> =
        sqlx::query_scalar("SELECT id FROM blombooru_tag_implications ORDER BY id")
            .fetch_all(pool)
            .await
            .unwrap_or_default();
    let mut out = Vec::new();
    for imp_id in imp_ids {
        let targets: Vec<i32> = sqlx::query_scalar(
            "SELECT tag_id FROM blombooru_implication_targets WHERE implication_id = $1",
        )
        .bind(imp_id)
        .fetch_all(pool)
        .await
        .unwrap_or_default();
        let implied: Vec<i32> = sqlx::query_scalar(
            "SELECT tag_id FROM blombooru_implication_implied WHERE implication_id = $1",
        )
        .bind(imp_id)
        .fetch_all(pool)
        .await
        .unwrap_or_default();
        if !targets.is_empty() && !implied.is_empty() {
            out.push((targets, implied));
        }
    }
    out
}

/// All implication rules with target patterns:
/// (target_tag_ids, target_tag_patterns, implied_tag_ids), ordered by
/// implication id. Mirrors upstream rule shape used by
/// `_expand_implications_with_sources` (target-tag rules may also carry
/// pattern constraints; pattern-only rules have no target tags).
pub(crate) async fn fetch_implications_with_patterns(
    pool: &PgPool,
) -> Vec<(Vec<i32>, Vec<String>, Vec<i32>)> {
    let rows: Vec<(i32, Option<Value>)> = sqlx::query_as(
        "SELECT id, target_tag_patterns FROM blombooru_tag_implications ORDER BY id",
    )
    .fetch_all(pool)
    .await
    .unwrap_or_default();
    let mut out = Vec::new();
    for (imp_id, patterns) in rows {
        let targets: Vec<i32> = sqlx::query_scalar(
            "SELECT tag_id FROM blombooru_implication_targets WHERE implication_id = $1",
        )
        .bind(imp_id)
        .fetch_all(pool)
        .await
        .unwrap_or_default();
        let implied: Vec<i32> = sqlx::query_scalar(
            "SELECT tag_id FROM blombooru_implication_implied WHERE implication_id = $1",
        )
        .bind(imp_id)
        .fetch_all(pool)
        .await
        .unwrap_or_default();
        let patterns: Vec<String> = patterns
            .and_then(|v| v.as_array().cloned())
            .map(|a| {
                a.iter()
                    .filter_map(Value::as_str)
                    .map(|s| s.trim().to_lowercase())
                    .filter(|s| !s.is_empty())
                    .collect()
            })
            .unwrap_or_default();
        if (!targets.is_empty() || !patterns.is_empty()) && !implied.is_empty() {
            out.push((targets, patterns, implied));
        }
    }
    out
}

/// fnmatch-style glob match (`*`, `?`, `[...]` classes with `!` negation),
/// case-sensitive on already-lowercased inputs (upstream patterns and tag
/// names are both lowercased before matching).
fn fnmatch_name(pattern: &str, name: &str) -> bool {
    #[derive(Clone)]
    enum Tok {
        Lit(char),
        Star,
        Quest,
        Class {
            neg: bool,
            ranges: Vec<(char, char)>,
        },
    }
    fn parse_class(chars: &[char], start: usize) -> Option<(Tok, usize)> {
        // chars[start] == '['
        let mut i = start + 1;
        let mut neg = false;
        if i < chars.len() && chars[i] == '!' {
            neg = true;
            i += 1;
        }
        let mut ranges: Vec<(char, char)> = Vec::new();
        let mut first = true;
        while i < chars.len() {
            let c = chars[i];
            if c == ']' && !first {
                return Some((Tok::Class { neg, ranges }, i + 1));
            }
            first = false;
            if i + 2 < chars.len() && chars[i + 1] == '-' && chars[i + 2] != ']' {
                ranges.push((c, chars[i + 2]));
                i += 3;
            } else {
                ranges.push((c, c));
                i += 1;
            }
        }
        None
    }
    let pchars: Vec<char> = pattern.chars().collect();
    let mut toks: Vec<Tok> = Vec::new();
    let mut i = 0usize;
    while i < pchars.len() {
        match pchars[i] {
            '*' => {
                toks.push(Tok::Star);
                i += 1;
            }
            '?' => {
                toks.push(Tok::Quest);
                i += 1;
            }
            '[' => match parse_class(&pchars, i) {
                Some((tok, next)) => {
                    toks.push(tok);
                    i = next;
                }
                None => {
                    toks.push(Tok::Lit('['));
                    i += 1;
                }
            },
            c => {
                toks.push(Tok::Lit(c));
                i += 1;
            }
        }
    }
    let nchars: Vec<char> = name.chars().collect();
    fn tok_matches(tok: &Tok, c: char) -> bool {
        match tok {
            Tok::Lit(l) => *l == c,
            Tok::Quest => true,
            Tok::Class { neg, ranges } => {
                let inside = ranges.iter().any(|(lo, hi)| *lo <= c && c <= *hi);
                inside != *neg
            }
            Tok::Star => false,
        }
    }
    // Iterative glob match with backtracking on the last star.
    let (mut ti, mut ni) = (0usize, 0usize);
    let (mut star_ti, mut star_ni): (Option<usize>, usize) = (None, 0);
    while ni < nchars.len() {
        if ti < toks.len() {
            match &toks[ti] {
                Tok::Star => {
                    star_ti = Some(ti);
                    star_ni = ni;
                    ti += 1;
                    continue;
                }
                t if tok_matches(t, nchars[ni]) => {
                    ti += 1;
                    ni += 1;
                    continue;
                }
                _ => {}
            }
        }
        if let Some(st) = star_ti {
            ti = st + 1;
            star_ni += 1;
            ni = star_ni;
            continue;
        }
        return false;
    }
    while ti < toks.len() && matches!(toks[ti], Tok::Star) {
        ti += 1;
    }
    ti == toks.len()
}

/// Build sorted trigger-name groups for a fired rule (upstream
/// `_build_rule_trigger_groups`): with no patterns, one group of the
/// target names; with patterns, the cartesian product of per-pattern
/// matches (capped at 16 combos, otherwise one combined group), each
/// unioned with the base names. Returns None when a pattern matches no
/// active name.
fn build_rule_trigger_groups(
    base_names: &[String],
    patterns: &[String],
    active_names: &HashSet<String>,
) -> Option<Vec<Vec<String>>> {
    let base_set: HashSet<String> = base_names.iter().map(|s| s.to_lowercase()).collect();
    if patterns.is_empty() {
        let group: Vec<String> = base_set.into_iter().collect::<Vec<_>>();
        let mut group = group;
        group.sort();
        // Empty base with no patterns cannot fire; caller guards this.
        return if group.is_empty() {
            Some(vec![])
        } else {
            Some(vec![group])
        };
    }
    let mut pattern_matches_list: Vec<Vec<String>> = Vec::new();
    for pat in patterns {
        let mut matched: Vec<String> = active_names
            .iter()
            .filter(|n| fnmatch_name(pat, n))
            .cloned()
            .collect();
        if matched.is_empty() {
            return None;
        }
        matched.sort();
        pattern_matches_list.push(matched);
    }
    let total: usize = pattern_matches_list.iter().map(|m| m.len()).product();
    let make_group = |names: &HashSet<String>| -> Vec<String> {
        let mut g: Vec<String> = names.iter().cloned().collect();
        g.sort();
        g
    };
    if total <= 16 {
        // Cartesian product, iterative.
        let mut combos: Vec<Vec<String>> = vec![Vec::new()];
        for matched in &pattern_matches_list {
            let mut next: Vec<Vec<String>> = Vec::new();
            for combo in &combos {
                for m in matched {
                    let mut c = combo.clone();
                    c.push(m.clone());
                    next.push(c);
                }
            }
            combos = next;
        }
        let mut groups: Vec<Vec<String>> = Vec::new();
        for combo in combos {
            let mut set = base_set.clone();
            set.extend(combo);
            let g = make_group(&set);
            if !g.is_empty() && !groups.contains(&g) {
                groups.push(g);
            }
        }
        Some(groups)
    } else {
        let mut set = base_set;
        for matched in &pattern_matches_list {
            set.extend(matched.iter().cloned());
        }
        let g = make_group(&set);
        Some(if g.is_empty() { Vec::new() } else { vec![g] })
    }
}

#[derive(Clone)]
pub(crate) struct PreviewImplicationRule {
    pub(crate) target_ids: Vec<i32>,
    pub(crate) patterns: Vec<String>,
    pub(crate) implied_ids: Vec<i32>,
}

/// Name-aware implication expansion for tag preview (upstream
/// `_expand_implications_with_sources` without seed triggers): target-tag
/// rules need every target id active, pattern constraints need a match
/// per pattern among active names (which include not-yet-DB proposed tag
/// names), and pattern-only rules fire purely on names. Returns ordered
/// `(implied_tag_id, trigger_name_groups)` additions; tags already in the
/// initial set are never re-added as implied.
fn expand_preview_implications(
    initial_ids: &HashSet<i32>,
    initial_names: &HashSet<String>,
    rules: &[PreviewImplicationRule],
    name_by_id: &HashMap<i32, String>,
) -> Vec<(i32, Vec<Vec<String>>)> {
    let mut active_ids: HashSet<i32> = initial_ids.clone();
    let mut active_names: HashSet<String> = initial_names.clone();
    let mut additions: Vec<(i32, Vec<Vec<String>>)> = Vec::new();
    let mut addition_index: HashMap<i32, usize> = HashMap::new();
    for _depth in 0..10 {
        let mut pending: Vec<(i32, String)> = Vec::new();
        let mut added_groups = false;
        for rule in rules {
            if rule.target_ids.is_empty() && rule.patterns.is_empty() {
                continue;
            }
            if !rule.target_ids.is_empty()
                && !rule.target_ids.iter().all(|t| active_ids.contains(t))
            {
                continue;
            }
            let base_names: Vec<String> = rule
                .target_ids
                .iter()
                .filter_map(|t| name_by_id.get(t).cloned())
                .collect();
            let Some(groups) =
                build_rule_trigger_groups(&base_names, &rule.patterns, &active_names)
            else {
                continue;
            };
            if groups.is_empty() {
                continue;
            }
            for iid in &rule.implied_ids {
                let Some(iname) = name_by_id.get(iid) else {
                    continue;
                };
                let iname_lower = iname.to_lowercase();
                if initial_ids.contains(iid) || initial_names.contains(&iname_lower) {
                    continue;
                }
                // A trigger group containing the implied tag itself does
                // not count (upstream ancestor/self exclusion, simplified).
                let effective: Vec<Vec<String>> = groups
                    .iter()
                    .filter(|g| !g.iter().any(|n| n.to_lowercase() == iname_lower))
                    .cloned()
                    .collect();
                if effective.is_empty() {
                    continue;
                }
                if let Some(&idx) = addition_index.get(iid) {
                    let existing = &mut additions[idx].1;
                    for g in effective {
                        if !existing.contains(&g) {
                            existing.push(g);
                            added_groups = true;
                        }
                    }
                } else {
                    addition_index.insert(*iid, additions.len());
                    additions.push((*iid, effective));
                    pending.push((*iid, iname_lower));
                }
            }
        }
        if pending.is_empty() && !added_groups {
            break;
        }
        for (id, name) in pending {
            active_ids.insert(id);
            active_names.insert(name);
        }
        if additions.is_empty() {
            break;
        }
    }
    additions
}

/// Commit-time implication expansion mirroring upstream
/// `_expand_implications_with_sources` (`tag_utils.py`): pattern-only
/// rules fire on active names, target-tag rules need every target id
/// active plus any pattern constraints, each rule fires at most once
/// per call, trigger groups follow `_build_rule_trigger_groups`
/// (cartesian product over pattern matches, unioned with base target
/// names), and `seed_trigger_names` restricts attributions to groups
/// containing a seed (newly implied tags become eligible in turn).
/// `extra_names` are not-yet-persisted trigger names (empty at commit
/// time, where newly proposed tags have just been created). Returns
/// `(implied_tag_id, trigger_name_groups)` in discovery order; tags in
/// the initial set (by id or by name) are never returned as implied.
fn expand_implications_with_sources(
    initial_ids: &HashSet<i32>,
    extra_names: &HashSet<String>,
    seed_trigger_names: Option<&HashSet<String>>,
    rules: &[PreviewImplicationRule],
    name_by_id: &HashMap<i32, String>,
) -> Vec<(i32, Vec<Vec<String>>)> {
    let extra_lower: HashSet<String> = extra_names
        .iter()
        .map(|n| n.trim().to_lowercase())
        .filter(|n| !n.is_empty())
        .collect();
    if initial_ids.is_empty() && extra_lower.is_empty() {
        return Vec::new();
    }
    let mut eligible: Option<HashSet<String>> = seed_trigger_names.map(|seed| {
        seed.iter()
            .map(|n| n.trim().to_lowercase())
            .filter(|n| !n.is_empty())
            .collect()
    });
    if let Some(e) = &eligible {
        if e.is_empty() {
            return Vec::new();
        }
    }
    let lower_name =
        |id: i32| -> Option<String> { name_by_id.get(&id).map(|n| n.trim().to_lowercase()) };
    let mut initial_names_lower: HashSet<String> = extra_lower.clone();
    for id in initial_ids {
        if let Some(n) = lower_name(*id) {
            initial_names_lower.insert(n);
        }
    }
    let mut active_ids: HashSet<i32> = initial_ids.clone();
    let mut active_names: HashSet<String> = initial_names_lower.clone();
    let mut additions: Vec<(i32, Vec<Vec<String>>)> = Vec::new();
    let mut addition_index: HashMap<i32, usize> = HashMap::new();
    let mut ancestors: HashMap<String, HashSet<String>> = HashMap::new();
    let mut applied: HashSet<usize> = HashSet::new();

    #[allow(clippy::too_many_arguments)]
    fn record_rule(
        rule: &PreviewImplicationRule,
        active_names: &HashSet<String>,
        eligible: &mut Option<HashSet<String>>,
        ancestors: &mut HashMap<String, HashSet<String>>,
        initial_ids: &HashSet<i32>,
        initial_names_lower: &HashSet<String>,
        name_by_id: &HashMap<i32, String>,
        additions: &mut Vec<(i32, Vec<Vec<String>>)>,
        addition_index: &mut HashMap<i32, usize>,
        newly: &mut Vec<i32>,
    ) -> (bool, bool) {
        let base_names: Vec<String> = rule
            .target_ids
            .iter()
            .filter_map(|t| name_by_id.get(t).cloned())
            .collect();
        let Some(groups) = build_rule_trigger_groups(&base_names, &rule.patterns, active_names)
        else {
            return (false, false);
        };
        let groups: Vec<Vec<String>> = match eligible {
            Some(e) => groups
                .into_iter()
                .filter(|g| g.iter().any(|n| e.contains(&n.to_lowercase())))
                .collect(),
            None => groups,
        };
        if groups.is_empty() {
            return (false, false);
        }
        let mut rule_ancestors: HashSet<String> = HashSet::new();
        for grp in &groups {
            for trig in grp {
                let key = trig.to_lowercase();
                rule_ancestors.insert(key.clone());
                if let Some(anc) = ancestors.get(&key) {
                    rule_ancestors.extend(anc.iter().cloned());
                }
            }
        }
        let mut added_attribution = false;
        for iid in &rule.implied_ids {
            let Some(iname) = name_by_id.get(iid) else {
                continue;
            };
            let iname_lower = iname.trim().to_lowercase();
            if initial_ids.contains(iid) || initial_names_lower.contains(&iname_lower) {
                continue;
            }
            if rule_ancestors.contains(&iname_lower) {
                continue;
            }
            if !newly.contains(iid) {
                newly.push(*iid);
            }
            if let Some(e) = eligible.as_mut() {
                e.insert(iname_lower.clone());
            }
            let effective: Vec<Vec<String>> = groups
                .iter()
                .filter(|g| !g.iter().any(|n| n.to_lowercase() == iname_lower))
                .cloned()
                .collect();
            if let Some(&idx) = addition_index.get(iid) {
                let existing = &mut additions[idx].1;
                for g in effective {
                    if !existing.contains(&g) {
                        existing.push(g);
                        added_attribution = true;
                    }
                }
            } else {
                addition_index.insert(*iid, additions.len());
                additions.push((*iid, effective));
            }
            ancestors
                .entry(iname_lower)
                .or_default()
                .extend(rule_ancestors.iter().cloned());
        }
        (true, added_attribution)
    }

    for _depth in 0..1000 {
        let mut newly: Vec<i32> = Vec::new();
        let mut added_any_attribution = false;
        // Pattern-only rules first (upstream evaluates them before the
        // target-tag query in every pass).
        for (idx, rule) in rules.iter().enumerate() {
            if applied.contains(&idx) {
                continue;
            }
            if !rule.target_ids.is_empty() || rule.patterns.is_empty() {
                continue;
            }
            if !rule
                .patterns
                .iter()
                .all(|pat| active_names.iter().any(|n| fnmatch_name(pat, n)))
            {
                continue;
            }
            let (fired, added) = record_rule(
                rule,
                &active_names,
                &mut eligible,
                &mut ancestors,
                initial_ids,
                &initial_names_lower,
                name_by_id,
                &mut additions,
                &mut addition_index,
                &mut newly,
            );
            if fired {
                applied.insert(idx);
            }
            added_any_attribution |= added;
        }
        // Target-tag rules: every target id active, patterns satisfied.
        if !active_ids.is_empty() {
            for (idx, rule) in rules.iter().enumerate() {
                if applied.contains(&idx) || rule.target_ids.is_empty() {
                    continue;
                }
                if !rule.target_ids.iter().all(|t| active_ids.contains(t)) {
                    continue;
                }
                if !rule.patterns.is_empty()
                    && !rule
                        .patterns
                        .iter()
                        .all(|pat| active_names.iter().any(|n| fnmatch_name(pat, n)))
                {
                    continue;
                }
                let (fired, added) = record_rule(
                    rule,
                    &active_names,
                    &mut eligible,
                    &mut ancestors,
                    initial_ids,
                    &initial_names_lower,
                    name_by_id,
                    &mut additions,
                    &mut addition_index,
                    &mut newly,
                );
                if fired {
                    applied.insert(idx);
                }
                added_any_attribution |= added;
            }
        }
        let new_ids: Vec<i32> = newly
            .iter()
            .copied()
            .filter(|id| !active_ids.contains(id))
            .collect();
        if new_ids.is_empty() && !added_any_attribution {
            break;
        }
        for id in &newly {
            active_ids.insert(*id);
            if let Some(n) = lower_name(*id) {
                active_names.insert(n);
            }
        }
        if new_ids.is_empty() {
            break;
        }
    }
    additions
}

fn norm_rating_str(r: Option<&str>) -> String {
    match r.map(|s| s.trim().to_lowercase()).as_deref() {
        Some("safe") => "safe".into(),
        Some("questionable") => "questionable".into(),
        Some("explicit") => "explicit".into(),
        _ => "none".into(),
    }
}

/// Dry-run tag resolution (upstream `preview_or_create_tags(expand=True)`):
/// existing DB tags keep DB category/rating; aliases resolve to targets;
/// unknown tags are `is_new`. Implied tags are expanded via implications,
/// including pattern-only rules and rules triggered by not-yet-DB tag
/// names (upstream `expand_implications(..., extra_names=new_tags)`).
///
/// Deliberate deviations from upstream's dry-run `ProposedTag` list,
/// kept because existing frontend/e2e behaviour depends on them:
/// - `source` preserves each candidate's provenance here (user/parser/
///   system). Upstream hardcodes `source="user"` for every dry-run tag.
/// - Ordering keeps candidates in input order with implied tags appended
///   in rule order. Upstream emits existing tags first, then new tags.
/// - `implied_by` groups are tag *names* (upstream `ProposedTag`), not
///   ids; the commit path accepts both spellings.
/// Snapshot of the tag lookup tables (tags, aliases, implication rules).
/// Rebuilding these maps from the full 100k+ row tag table used to happen on
/// every staged file and every committed item; the snapshot is cached
/// in-process, invalidated by `invalidate_all` (tag/media/import writes), and
/// expires after a short TTL so cross-process changes still land.
pub(crate) struct TagCatalog {
    pub(crate) rows: Vec<(i32, String, String, Option<String>)>,
    pub(crate) by_name_lower: HashMap<String, usize>,
    pub(crate) by_id: HashMap<i32, usize>,
    pub(crate) alias_map: HashMap<String, i32>,
    pub(crate) name_by_id: HashMap<i32, String>,
    pub(crate) rules: Vec<PreviewImplicationRule>,
    generation: u64,
    loaded_at: std::time::Instant,
}

impl TagCatalog {
    fn row_by_id(&self, id: i32) -> Option<&(i32, String, String, Option<String>)> {
        self.by_id.get(&id).map(|i| &self.rows[*i])
    }
}

fn tag_catalog_generation() -> &'static std::sync::atomic::AtomicU64 {
    static GEN: std::sync::OnceLock<std::sync::atomic::AtomicU64> = std::sync::OnceLock::new();
    GEN.get_or_init(|| std::sync::atomic::AtomicU64::new(0))
}

pub(crate) fn invalidate_tag_catalog() {
    tag_catalog_generation().fetch_add(1, std::sync::atomic::Ordering::SeqCst);
}

fn tag_catalog_cache() -> &'static std::sync::Mutex<Option<Arc<TagCatalog>>> {
    static CACHE: std::sync::OnceLock<std::sync::Mutex<Option<Arc<TagCatalog>>>> =
        std::sync::OnceLock::new();
    CACHE.get_or_init(|| std::sync::Mutex::new(None))
}

fn tag_catalog_load_lock() -> &'static tokio::sync::Mutex<()> {
    static LOCK: std::sync::OnceLock<tokio::sync::Mutex<()>> = std::sync::OnceLock::new();
    LOCK.get_or_init(|| tokio::sync::Mutex::new(()))
}

pub(crate) async fn tag_catalog(pool: &PgPool) -> Arc<TagCatalog> {
    const TTL: std::time::Duration = std::time::Duration::from_secs(15);
    let gen = tag_catalog_generation().load(std::sync::atomic::Ordering::SeqCst);
    {
        let guard = tag_catalog_cache().lock().unwrap_or_else(|e| e.into_inner());
        if let Some(catalog) = guard.as_ref() {
            if catalog.generation == gen && catalog.loaded_at.elapsed() < TTL {
                return catalog.clone();
            }
        }
    }
    let _load_guard = tag_catalog_load_lock().lock().await;
    let gen = tag_catalog_generation().load(std::sync::atomic::Ordering::SeqCst);
    {
        let guard = tag_catalog_cache().lock().unwrap_or_else(|e| e.into_inner());
        if let Some(catalog) = guard.as_ref() {
            if catalog.generation == gen && catalog.loaded_at.elapsed() < TTL {
                return catalog.clone();
            }
        }
    }
    let rows: Vec<(i32, String, String, Option<String>)> =
        sqlx::query_as("SELECT id, name, category::text, rating::text FROM blombooru_tags")
            .fetch_all(pool)
            .await
            .unwrap_or_default();
    let alias_map: HashMap<String, i32> = sqlx::query_as::<_, (String, i32)>(
        "SELECT alias_name, target_tag_id FROM blombooru_tag_aliases",
    )
    .fetch_all(pool)
    .await
    .unwrap_or_default()
    .into_iter()
    .map(|(alias, id)| (alias.trim().to_lowercase(), id))
    .collect();
    let rules: Vec<PreviewImplicationRule> = fetch_implications_with_patterns(pool)
        .await
        .into_iter()
        .map(
            |(target_ids, patterns, implied_ids)| PreviewImplicationRule {
                target_ids,
                patterns,
                implied_ids,
            },
        )
        .collect();
    let by_name_lower: HashMap<String, usize> = rows
        .iter()
        .enumerate()
        .map(|(i, (_, name, _, _))| (name.trim().to_lowercase(), i))
        .collect();
    let by_id: HashMap<i32, usize> = rows
        .iter()
        .enumerate()
        .map(|(i, (id, _, _, _))| (*id, i))
        .collect();
    let name_by_id: HashMap<i32, String> = rows
        .iter()
        .map(|(id, name, _, _)| (*id, name.clone()))
        .collect();
    let catalog = Arc::new(TagCatalog {
        rows,
        by_name_lower,
        by_id,
        alias_map,
        name_by_id,
        rules,
        generation: gen,
        loaded_at: std::time::Instant::now(),
    });
    *tag_catalog_cache().lock().unwrap_or_else(|e| e.into_inner()) = Some(catalog.clone());
    catalog
}

async fn preview_tags(pool: &PgPool, cands: Vec<Cand>) -> Vec<Value> {
    let catalog = tag_catalog(pool).await;
    let mut out: Vec<Value> = Vec::new();
    let mut seen_ids: HashSet<i32> = HashSet::new();
    let mut seen_names: HashSet<String> = HashSet::new();
    for cand in &cands {
        let name = cand.name.trim().to_lowercase();
        if name.is_empty() {
            continue;
        }
        let resolved_id = catalog
            .by_name_lower
            .get(&name)
            .map(|i| catalog.rows[*i].0)
            .or_else(|| catalog.alias_map.get(&name).copied());
        if let Some(tid) = resolved_id {
            if !seen_ids.insert(tid) {
                continue;
            }
            let (_, canon, cat, rating) = match catalog.row_by_id(tid) {
                Some((_, cname, ccat, crating)) => {
                    (tid, cname.clone(), ccat.clone(), crating.clone())
                }
                None => (tid, name.clone(), "general".into(), None),
            };
            seen_names.insert(canon.clone());
            out.push(json!({
                "id": tid, "name": canon, "category": cat,
                "rating": norm_rating_str(rating.as_deref()),
                "is_new": false, "source": cand.source,
                "user_assigned": cand.user_assigned,
                "implied": false, "implied_by": [],
            }));
        } else if seen_names.insert(name.clone()) {
            let category = cand
                .category
                .as_deref()
                .map(|c| c.trim().to_lowercase())
                .filter(|c| {
                    ["general", "artist", "character", "copyright", "meta"].contains(&c.as_str())
                })
                .unwrap_or_else(|| "general".into());
            out.push(json!({
                "id": Value::Null, "name": name, "category": category,
                "rating": norm_rating_str(cand.rating.as_deref()),
                "is_new": true, "source": cand.source,
                "user_assigned": cand.user_assigned,
                "implied": false, "implied_by": [],
            }));
        }
    }

    // Implication expansion to a fixpoint, name-aware: proposed (is_new)
    // tag names participate as triggers for pattern rules, and mixed
    // target+pattern rules require both sides to be satisfied.
    if !catalog.rules.is_empty() {
        let additions = expand_preview_implications(
            &seen_ids,
            &seen_names,
            &catalog.rules,
            &catalog.name_by_id,
        );
        for (iid, groups) in additions {
            let (cat, rating) = catalog
                .row_by_id(iid)
                .map(|(_, _, c, r)| (c.clone(), r.clone()))
                .unwrap_or_else(|| ("general".into(), None));
            out.push(json!({
                "id": iid,
                "name": catalog.name_by_id.get(&iid).cloned().unwrap_or_default(),
                "category": cat,
                "rating": norm_rating_str(rating.as_deref()),
                "is_new": false, "source": "tag_implication",
                "user_assigned": false,
                "implied": true, "implied_by": groups,
            }));
        }
    }
    out
}

fn tag_rating_of(t: &Value) -> Option<String> {
    match t.get("rating").and_then(Value::as_str) {
        Some("safe") => Some("safe".into()),
        Some("questionable") => Some("questionable".into()),
        Some("explicit") => Some("explicit".into()),
        _ => None,
    }
}

// ---------------------------------------------------------------------------
// Album path resolution / derivation (upstream album_path_resolver)
// ---------------------------------------------------------------------------

async fn find_album_at_level(pool: &PgPool, parent: Option<i32>, name: &str) -> Option<i32> {
    match parent {
        None => sqlx::query_scalar(
            "SELECT id FROM blombooru_albums WHERE lower(name) = lower($1) \
             AND id NOT IN (SELECT child_album_id FROM blombooru_album_hierarchy) ORDER BY id LIMIT 1",
        )
        .bind(name)
        .fetch_optional(pool)
        .await
        .ok()
        .flatten(),
        Some(pid) => sqlx::query_scalar(
            "SELECT a.id FROM blombooru_albums a \
             JOIN blombooru_album_hierarchy h ON h.child_album_id = a.id AND h.parent_album_id = $1 \
             WHERE lower(a.name) = lower($2) ORDER BY a.id LIMIT 1",
        )
        .bind(pid)
        .bind(name)
        .fetch_optional(pool)
        .await
        .ok()
        .flatten(),
    }
}

pub(crate) async fn resolve_album_path(pool: &PgPool, path: &str) -> Vec<Value> {
    let mut segments = Vec::new();
    let mut current: Option<i32> = None;
    let mut missing = false;
    for (depth, seg) in path.split('/').filter(|s| !s.is_empty()).enumerate() {
        let found = if missing {
            None
        } else {
            find_album_at_level(pool, current, seg).await
        };
        match found {
            Some(id) => {
                segments.push(json!({"name": seg, "existing_id": id, "depth": depth}));
                current = Some(id);
            }
            None => {
                missing = true;
                segments.push(json!({"name": seg, "existing_id": Value::Null, "depth": depth}));
            }
        }
    }
    segments
}

pub(crate) async fn ensure_album_path(pool: &PgPool, path: &str) -> Option<i32> {
    let mut current: Option<i32> = None;
    for seg in path.split('/').filter(|s| !s.is_empty()) {
        match find_album_at_level(pool, current, seg).await {
            Some(id) => current = Some(id),
            None => {
                let new_id: Option<i32> = sqlx::query_scalar(
                    "INSERT INTO blombooru_albums (name, cached_rating, cached_media_count, cached_direct_media_count) \
                     VALUES ($1, 'safe'::ratingenum, 0, 0) RETURNING id",
                )
                .bind(seg)
                .fetch_optional(pool)
                .await
                .ok()
                .flatten();
                let nid = new_id?;
                if let Some(pid) = current {
                    let _ = sqlx::query("INSERT INTO blombooru_album_hierarchy (parent_album_id, child_album_id) VALUES ($1,$2) ON CONFLICT DO NOTHING")
                        .bind(pid)
                        .bind(nid)
                        .execute(pool)
                        .await;
                }
                current = Some(nid);
            }
        }
    }
    current
}

fn derive_suggested_path(
    meta: &Value,
    relative_path: &str,
    item_custom: Option<&str>,
    item_removed: bool,
    mode_override: Option<&str>,
) -> Option<String> {
    if item_removed {
        return None;
    }
    if let Some(cp) = item_custom {
        if !cp.is_empty() {
            return Some(cp.to_string());
        }
    }
    let enabled = meta
        .get("folder_mapping_enabled")
        .and_then(Value::as_bool)
        .unwrap_or(true);
    if !enabled {
        return None;
    }
    let mode = meta
        .get("folder_mapping_root_mode")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .or(mode_override)
        .unwrap_or("use_root");
    // Directory part of relative_path.
    let rel = relative_path.replace('\\', "/");
    let dir = match rel.rsplit_once('/') {
        Some((d, _)) => d,
        None => return None,
    };
    let segs: Vec<&str> = dir.split('/').filter(|s| !s.is_empty()).collect();
    if segs.is_empty() {
        return None;
    }
    let chosen: Vec<String> = match mode {
        "flatten" => return None,
        "skip_root" => {
            if segs.len() <= 1 {
                return None;
            }
            segs[1..].iter().map(|s| s.to_string()).collect()
        }
        _ => segs.iter().map(|s| s.to_string()).collect(),
    };
    // album_path_renames by full prefix (value = new leaf name for that prefix).
    let path_renames: HashMap<String, String> = meta
        .get("album_path_renames")
        .and_then(Value::as_object)
        .map(|o| {
            o.iter()
                .filter_map(|(k, v)| v.as_str().map(|s| (k.to_lowercase(), s.to_string())))
                .collect()
        })
        .unwrap_or_default();
    let mut renamed: Vec<String> = Vec::new();
    for i in 0..chosen.len() {
        let prefix = chosen[..=i].join("/").to_lowercase();
        if let Some(new_leaf) = path_renames.get(&prefix) {
            renamed.push(new_leaf.clone());
        } else {
            renamed.push(chosen[i].clone());
        }
    }
    let removed: HashSet<String> = meta
        .get("removed_album_paths")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(Value::as_str)
                .map(|s| s.to_lowercase())
                .collect()
        })
        .unwrap_or_default();
    for i in 0..renamed.len() {
        if removed.contains(&renamed[..=i].join("/").to_lowercase()) {
            return None;
        }
    }
    let seg_renames: HashMap<String, String> = meta
        .get("album_renames")
        .and_then(Value::as_object)
        .map(|o| {
            o.iter()
                .filter_map(|(k, v)| v.as_str().map(|s| (k.to_lowercase(), s.to_string())))
                .collect()
        })
        .unwrap_or_default();
    let final_segs: Vec<String> = renamed
        .iter()
        .map(|s| {
            seg_renames
                .get(&s.to_lowercase())
                .cloned()
                .unwrap_or_else(|| s.clone())
        })
        .collect();
    Some(final_segs.join("/"))
}

// ---------------------------------------------------------------------------
// Sidecar parsing result (parsers live in sidecar_parsers.rs)
// ---------------------------------------------------------------------------

#[derive(Default, Clone)]
pub(crate) struct ParsedSidecar {
    pub(crate) tags: Vec<(String, Option<String>)>, // (name, category hint)
    pub(crate) rating: Option<String>,
    pub(crate) source: Option<String>,
    pub(crate) description: Option<String>,
    pub(crate) date: Option<String>,
    pub(crate) pool_names: Vec<String>,
    pub(crate) parser_name: Option<String>,
}

// ---------------------------------------------------------------------------
// Staging
// ---------------------------------------------------------------------------

struct StageParams {
    relative_path: Option<String>,
    folder_mapping_mode: Option<String>,
    base_rating: Option<String>,
    base_source: Option<String>,
    base_tags: Option<String>,
    base_album_ids: Option<String>,
    category_hints: Option<Value>,
    user_assigned_tags: Option<Value>,
    base_description: Option<String>,
    client_date: Option<String>,
    booru_date: Option<String>,
    custom_date: Option<String>,
}

fn clean_basename(name: &str) -> String {
    Path::new(name)
        .file_name()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| "file".into())
}

fn resolve_date(
    explicit: Option<&str>,
    booru: Option<&str>,
    sidecar: Option<&str>,
    embedded: Option<DateTime<Utc>>,
    client: Option<&str>,
) -> Result<(String, String), (StatusCode, String)> {
    // Booru/sidecar/client candidates use bounded candidate parsing
    // (upstream resolve_custom_date); the explicit pick below uses the
    // unbounded explicit parser via parse_ts.
    let pick = |v: Option<&str>| -> Option<String> {
        let s = v?.trim();
        if s.is_empty() {
            None
        } else {
            parse_candidate_ts(s).map(|dt| iso_of(&dt))
        }
    };
    if let Some(e) = explicit.filter(|s| !s.trim().is_empty()) {
        return match parse_explicit_ts(e.trim()) {
            Some(dt) => Ok((iso_of(&dt), "explicit".into())),
            None => Err((
                StatusCode::UNPROCESSABLE_ENTITY,
                "Invalid custom_date format".into(),
            )),
        };
    }
    if let Some(d) = pick(booru) {
        return Ok((d, "booru".into()));
    }
    if let Some(d) = pick(sidecar) {
        return Ok((d, "sidecar".into()));
    }
    if let Some(dt) = embedded {
        return Ok((iso_of(&dt), "exif".into()));
    }
    if let Some(d) = pick(client) {
        return Ok((d, "client".into()));
    }
    Ok((iso_now(), "default".into()))
}

fn cleanup_staged_files(dir: &Path, item_id: &str) {
    if let Ok(entries) = std::fs::read_dir(dir.join("raw")) {
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            if name.starts_with(&format!("{}_", item_id)) {
                let _ = std::fs::remove_file(entry.path());
            }
        }
    }
}

struct PreparedStageItem {
    item_id: String,
    filename: String,
    source_path: Option<String>,
    is_untracked: bool,
    file_size: i64,
    width: Option<i32>,
    height: Option<i32>,
    duration: Option<f64>,
    file_type: String,
    mime_type: String,
    hash: String,
    phash: Option<String>,
    proposed_tags: Vec<Value>,
    rating0: String,
    source: String,
    description: String,
    album_ids: Vec<i32>,
    relative_path: String,
    folder_mapping_mode: Option<String>,
    suggested_album_fallback: Option<String>,
    custom_date: String,
    custom_date_origin: String,
    custom_date_auto: String,
    custom_date_auto_origin: String,
    metadata_source: Option<String>,
}

/// Heavy, meta-independent part of staging: hashing, probing/thumbnail,
/// phash, sidecar parsing, metadata/date extraction and tag preview. Runs
/// without holding the session lock so concurrent uploads can overlap.
#[allow(clippy::too_many_arguments)]
async fn prepare_stage_item(
    pool: &PgPool,
    state: &Arc<AppState>,
    session_path: &Path,
    item_id: &str,
    clean_name: &str,
    file_path: &Path,
    is_untracked: bool,
    sidecar_bytes_list: Vec<(String, Vec<u8>)>,
    params: StageParams,
) -> Result<PreparedStageItem, (StatusCode, String)> {
    let base = state.settings.read().await.base_dir.clone();
    let file_size = tokio::fs::metadata(file_path)
        .await
        .map(|m| m.len() as i64)
        .unwrap_or(0);
    let hash_path = file_path.to_path_buf();
    let hash = tokio::task::spawn_blocking(move || media_helpers::hash_file_md5(&hash_path))
        .await
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;

    // Duplicate check against committed media (upstream deletes just-staged
    // files on dup).
    let existing: Option<(i32, String)> =
        sqlx::query_as("SELECT id, filename FROM blombooru_media WHERE hash = $1")
            .bind(&hash)
            .fetch_optional(pool)
            .await
            .ok()
            .flatten();
    if let Some((_, fname)) = existing {
        if !is_untracked {
            cleanup_staged_files(session_path, item_id);
        }
        return Err((
            StatusCode::CONFLICT,
            format!(
                "admin.media_management.booru_import.error_duplicate:::{}",
                fname
            ),
        ));
    }

    // Media info + thumbnail.
    let (file_type, mime_type) = sniff_type(file_path);
    let thumbs_dir = session_path.join("thumbs");
    let _ = std::fs::create_dir_all(&thumbs_dir);
    let thumb_path = thumbs_dir.join(format!("{}.webp", item_id));
    let (width, height, duration) = if file_type == "video" {
        let (w, h, d, _) = probe_video(file_path, &thumb_path).await;
        (w, h, d)
    } else {
        let (fp, tp) = (file_path.to_path_buf(), thumb_path.clone());
        match tokio::task::spawn_blocking(move || probe_image(&fp, &tp)).await {
            Ok((w, h, _)) => (w, h, None),
            Err(_) => (None, None, None),
        }
    };
    let phash = if ["image", "gif", "video"].contains(&file_type.as_str()) {
        // Hash the generated 320px WebP thumbnail rather than decoding the
        // full original a second time: much cheaper, and it also covers
        // formats the `image` crate cannot open (JPEG XL, HEIC, TIFF, BMP)
        // whose phash was previously left NULL.
        let src = if thumb_path.exists() {
            thumb_path.clone()
        } else {
            file_path.to_path_buf()
        };
        tokio::task::spawn_blocking(move || phash_for_file(&src))
            .await
            .unwrap_or(None)
    } else {
        None
    };

    // Sidecar / embedded metadata parsing (configured parser suite; one
    // parser chosen). Runs on the blocking pool: EXIF/XMP parsing is
    // synchronous file/CPU work.
    let (enabled_parsers, priority_parsers, field_map) = {
        let s = state.settings.read().await;
        s.metadata_parser_settings()
    };
    // One embedded-metadata snapshot is shared by the sidecar parser, the AI
    // metadata extraction and the embedded-date fallback below.
    let (parsed, embedded_cell) = {
        let fp = file_path.to_path_buf();
        let siblings = sidecar_bytes_list;
        tokio::task::spawn_blocking(move || {
            let embedded_cell = std::cell::OnceCell::new();
            let parsed = crate::sidecar_parsers::parse_sidecars_with_config_cell(
                &fp,
                &siblings,
                &enabled_parsers,
                &priority_parsers,
                &field_map,
                &embedded_cell,
            );
            (parsed, embedded_cell)
        })
        .await
        .unwrap_or_default()
    };
    let embedded = embedded_cell.into_inner();

    // Candidate tags: base_tags + parser + media-type tags.
    // Upstream sets parsed_hints = {} whenever parser tags exist, so sidecar
    // tags are not auto-marked user_assigned unless explicitly listed.
    let hints_absent =
        matches!(params.category_hints, None | Some(Value::Null)) && parsed.tags.is_empty();
    let user_assigned_set: HashSet<String> = params
        .user_assigned_tags
        .as_ref()
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(Value::as_str)
                .map(|s| s.trim().to_lowercase())
                .collect()
        })
        .unwrap_or_default();
    let hints_map: HashMap<String, String> = params
        .category_hints
        .as_ref()
        .and_then(Value::as_object)
        .map(|o| {
            o.iter()
                .filter_map(|(k, v)| v.as_str().map(|s| (k.trim().to_lowercase(), s.to_string())))
                .collect()
        })
        .unwrap_or_default();
    let ua = |name: &str| -> bool { hints_absent || user_assigned_set.contains(&name.to_lowercase()) };
    let mut cands: Vec<Cand> = Vec::new();
    if let Some(bt) = &params.base_tags {
        for tok in bt.split_whitespace() {
            let (name, cat_hint) = match tok.split_once(':') {
                Some((prefix, rest))
                    if ["general", "artist", "character", "copyright", "meta"]
                        .contains(&prefix.to_lowercase().as_str())
                        && !rest.is_empty() =>
                {
                    (rest.to_lowercase(), Some(prefix.to_lowercase()))
                }
                _ => (tok.to_lowercase(), None),
            };
            if !name.is_empty() {
                cands.push(Cand {
                    name,
                    category: cat_hint,
                    rating: None,
                    user_assigned: false,
                    source: "user".into(),
                });
            }
        }
    }
    for (name, cat) in &parsed.tags {
        cands.push(Cand {
            name: name.clone(),
            category: cat.clone(),
            rating: None,
            user_assigned: false,
            source: parsed.parser_name.clone().unwrap_or_else(|| "user".into()),
        });
    }
    // Media-type auto tags (settings) — expand "category:name" tokens too.
    let mtt = state.settings.read().await.media_type_tags(&file_type);
    for tok in &mtt {
        for part in tok.split_whitespace() {
            let name = part.trim().to_lowercase();
            if !name.is_empty() {
                cands.push(Cand {
                    name,
                    category: None,
                    rating: None,
                    user_assigned: false,
                    source: "system".into(),
                });
            }
        }
    }
    // AI prompt tags from embedded metadata (`auto_apply_ai_tags` setting).
    if state.settings.read().await.auto_apply_ai_tags() {
        let extracted =
            crate::batch_share::extract_media_metadata_with(file_path, embedded.clone()).await;
        if let Some(tags) = extracted
            .get("ai")
            .and_then(|a| a.get("prompt_tags"))
            .and_then(Value::as_array)
        {
            for tag in tags {
                if let Some(t) = tag.as_str() {
                    let name = t.trim().to_lowercase();
                    if !name.is_empty() {
                        cands.push(Cand {
                            name,
                            category: None,
                            rating: None,
                            user_assigned: false,
                            source: "user".into(),
                        });
                    }
                }
            }
        }
    }
    // Apply category hints + user_assigned rule.
    for c in &mut cands {
        if let Some(h) = hints_map.get(&c.name.to_lowercase()) {
            c.category = Some(h.clone());
        }
        c.user_assigned = ua(&c.name);
    }
    let proposed_tags = preview_tags(pool, cands).await;

    // Rating base (invalid non-empty base stays safe and ignores parser) ->
    // parser -> safe; tag-driven escalation happens once session-pending
    // tag metadata is applied in finish_stage_item.
    let rating0 = if let Some(br) = params
        .base_rating
        .as_deref()
        .filter(|s| !s.trim().is_empty())
    {
        crate::search::normalize_rating(br)
            .map(|r| r.to_string())
            .unwrap_or_else(|| "safe".into())
    } else if let Some(pr) = parsed.rating.as_deref() {
        crate::search::normalize_rating(pr)
            .map(|r| r.to_string())
            .unwrap_or_else(|| "safe".into())
    } else {
        "safe".into()
    };
    let source = params
        .base_source
        .clone()
        .filter(|s| !s.is_empty())
        .or_else(|| parsed.source.clone())
        .unwrap_or_default();
    let description = params
        .base_description
        .clone()
        .filter(|s| !s.is_empty())
        .or_else(|| parsed.description.clone())
        .unwrap_or_default();

    let album_ids: Vec<i32> = params
        .base_album_ids
        .as_deref()
        .unwrap_or("")
        .split(',')
        .filter_map(|s| {
            let s = s.trim();
            if !s.is_empty() && s.chars().all(|c| c.is_ascii_digit()) {
                s.parse::<i32>().ok()
            } else {
                None
            }
        })
        .collect();

    let relative_path = match &params.relative_path {
        Some(rp) if !rp.is_empty() => rp.clone(),
        _ => {
            if is_untracked {
                file_path
                    .strip_prefix(base.join("media/original"))
                    .map(|p| p.to_string_lossy().replace('\\', "/"))
                    .unwrap_or_else(|_| clean_name.to_string())
            } else {
                clean_name.to_string()
            }
        }
    };
    let suggested_album_fallback = parsed.pool_names.first().cloned();

    let has_booru_date = params
        .booru_date
        .as_deref()
        .map(|s| !s.trim().is_empty())
        .unwrap_or(false);
    // Only parse embedded metadata for a date when a booru or sidecar date
    // already wins in resolve_date; saves a duplicate metadata read.
    let embedded_date = if has_booru_date || parsed.date.is_some() {
        None
    } else {
        crate::update_source::extract_embedded_date_with(file_path, embedded.clone()).await
    };
    let (auto_date, auto_origin) = resolve_date(
        None,
        params.booru_date.as_deref(),
        parsed.date.as_deref(),
        embedded_date,
        params.client_date.as_deref(),
    )?;
    let (custom_date, custom_origin) = resolve_date(
        params.custom_date.as_deref(),
        params.booru_date.as_deref(),
        parsed.date.as_deref(),
        embedded_date,
        params.client_date.as_deref(),
    )?;

    Ok(PreparedStageItem {
        item_id: item_id.to_string(),
        filename: clean_name.to_string(),
        source_path: if is_untracked {
            Some(file_path.to_string_lossy().into_owned())
        } else {
            None
        },
        is_untracked,
        file_size,
        width,
        height,
        duration,
        file_type,
        mime_type,
        hash,
        phash,
        proposed_tags,
        rating0,
        source,
        description,
        album_ids,
        relative_path,
        folder_mapping_mode: params.folder_mapping_mode,
        suggested_album_fallback,
        custom_date,
        custom_date_origin: custom_origin,
        custom_date_auto: auto_date,
        custom_date_auto_origin: auto_origin,
        metadata_source: parsed.parser_name,
    })
}

/// Meta-dependent tail of staging (session duplicate check, pending-new tag
/// adoption, suggested album path, item insert + meta save). Caller holds
/// the per-session lock.
async fn finish_stage_item(
    pool: &PgPool,
    base: &Path,
    meta: &mut Value,
    session_path: &Path,
    prepared: PreparedStageItem,
) -> Result<Value, (StatusCode, String)> {
    if !prepared.is_untracked {
        for (other_id, other) in items_of(meta).iter() {
            if other.get("is_untracked").and_then(Value::as_bool) == Some(true) {
                continue;
            }
            if other.get("hash").and_then(Value::as_str) == Some(prepared.hash.as_str()) {
                cleanup_staged_files(session_path, &prepared.item_id);
                return Err((
                    StatusCode::CONFLICT,
                    format!(
                        "admin.media_management.booru_import.error_duplicate_session:::{}",
                        other.get("filename").and_then(Value::as_str).unwrap_or(""),
                    ),
                ));
            }
            let _ = other_id;
        }
    }

    // Session pending-new adoption (category/rating from earlier items).
    let pending_map = session_pending_map(meta);
    let mut proposed = prepared.proposed_tags;
    for t in proposed.iter_mut() {
        if t.get("is_new").and_then(Value::as_bool) == Some(true) {
            let n = t
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_lowercase();
            if let Some(info) = pending_map.get(&n) {
                t["category"] = json!(info.0);
                t["rating"] = json!(info.1);
                if info.2 {
                    t["user_assigned"] = json!(true);
                }
            }
        }
    }
    let tag_ratings: Vec<Option<String>> = proposed.iter().map(tag_rating_of).collect();
    let rating = escalate(&prepared.rating0, &tag_ratings);

    let suggested = derive_suggested_path(
        meta,
        &prepared.relative_path,
        None,
        false,
        prepared.folder_mapping_mode.as_deref(),
    )
    .or_else(|| prepared.suggested_album_fallback.clone());
    let segments = match &suggested {
        Some(p) => Some(resolve_album_path(pool, p).await),
        None => None,
    };

    let staged_filename = if prepared.is_untracked {
        Value::Null
    } else {
        json!(format!("{}_{}", prepared.item_id, prepared.filename))
    };
    let item = json!({
        "item_id": prepared.item_id.clone(),
        "filename": prepared.filename,
        "source_path": prepared.source_path.map(Value::String).unwrap_or(Value::Null),
        "is_untracked": prepared.is_untracked,
        "staged_filename": staged_filename,
        "relative_path": prepared.relative_path,
        "file_size": prepared.file_size,
        "width": prepared.width,
        "height": prepared.height,
        "duration": prepared.duration,
        "file_type": prepared.file_type,
        "mime_type": prepared.mime_type,
        "hash": prepared.hash,
        "phash": prepared.phash,
        "rating": rating,
        "source": prepared.source,
        "description": prepared.description,
        "tags": proposed,
        "album_ids": prepared.album_ids,
        "suggested_album_path": suggested.clone().map(Value::String).unwrap_or(Value::Null),
        "suggested_album_segments": segments.map(Value::Array).unwrap_or(Value::Null),
        "folder_album_removed": false,
        "folder_album_custom_path": Value::Null,
        "metadata_source": prepared.metadata_source,
        "custom_date": prepared.custom_date,
        "custom_date_origin": prepared.custom_date_origin,
        "custom_date_auto": prepared.custom_date_auto,
        "custom_date_auto_origin": prepared.custom_date_auto_origin,
        "parent_media_id": Value::Null,
        "parent_item_id": Value::Null,
        "child_media_ids": [],
        "tags_reviewed": false,
    });
    items_of_mut(meta).insert(prepared.item_id.clone(), item.clone());
    save_meta(base, meta);
    Ok(item)
}

fn session_pending_map(meta: &Value) -> HashMap<String, (String, String, bool)> {
    let mut map: HashMap<String, (String, String, bool)> = HashMap::new();
    for item in items_of(meta).values() {
        if item.get("is_duplicate").and_then(Value::as_bool) == Some(true) {
            continue;
        }
        if let Some(tags) = item.get("tags").and_then(Value::as_array) {
            for t in tags {
                if t.get("is_new").and_then(Value::as_bool) == Some(true) {
                    let name = t
                        .get("name")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_lowercase();
                    let entry = map.entry(name).or_insert_with(|| {
                        (
                            t.get("category")
                                .and_then(Value::as_str)
                                .unwrap_or("general")
                                .to_string(),
                            t.get("rating")
                                .and_then(Value::as_str)
                                .unwrap_or("none")
                                .to_string(),
                            t.get("user_assigned")
                                .and_then(Value::as_bool)
                                .unwrap_or(false),
                        )
                    });
                    if t.get("user_assigned").and_then(Value::as_bool) == Some(true) {
                        entry.2 = true;
                    }
                }
            }
        }
    }
    map
}

// ---------------------------------------------------------------------------
// Session handlers
// ---------------------------------------------------------------------------

pub async fn session_create(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Query(params): Query<HashMap<String, String>>,
) -> Response {
    if let Err(r) = admin(&state, &headers, &params).await {
        return r;
    }
    let base = state.settings.read().await.base_dir.clone();
    let sid = new_session_id();
    let dir = session_dir(&base, &sid);
    let _ = std::fs::create_dir_all(dir.join("raw"));
    let _ = std::fs::create_dir_all(dir.join("thumbs"));
    let now = now_epoch();
    let meta = json!({
        "session_id": sid, "created_at": now, "updated_at": now, "items": {},
    });
    save_meta(&base, &meta);
    Json(json!({"session_id": sid})).into_response()
}

pub async fn session_get(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    AxumPath(sid): AxumPath<String>,
    Query(params): Query<HashMap<String, String>>,
) -> Response {
    if let Err(r) = admin(&state, &headers, &params).await {
        return r;
    }
    let _lock = lock_session(&sid).await;
    match load_session_or_404(&state, &sid).await {
        Ok((_, meta)) => Json(json!({
            "session_id": meta.get("session_id").cloned().unwrap_or_else(|| json!(sid)),
            "created_at": meta.get("created_at").cloned().unwrap_or(Value::Null),
            "updated_at": meta.get("updated_at").cloned().unwrap_or(Value::Null),
            "items": items_of(&meta).values().cloned().collect::<Vec<_>>(),
        }))
        .into_response(),
        Err(r) => r,
    }
}

pub async fn session_delete(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    AxumPath(sid): AxumPath<String>,
    Query(params): Query<HashMap<String, String>>,
) -> Response {
    if let Err(r) = admin(&state, &headers, &params).await {
        return r;
    }
    if !valid_chunk_id(&sid) {
        return err(StatusCode::BAD_REQUEST, "Invalid session id");
    }
    let _lock = lock_session(&sid).await;
    let base = state.settings.read().await.base_dir.clone();
    let dir = session_dir(&base, &sid);
    let _ = std::fs::remove_dir_all(&dir);
    Json(json!({"status": "deleted", "session_id": sid})).into_response()
}

pub async fn session_add_file(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    AxumPath(sid): AxumPath<String>,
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
    // Validate the session and get the base dir, but do NOT take the
    // session lock while receiving the request body: one slow upload must
    // not block other files/sessions.
    let (base, _) = match load_session_or_404(&state, &sid).await {
        Ok(v) => v,
        Err(r) => return r,
    };
    // The file part streams straight to its staging path (10GB cap,
    // disk-bound instead of RAM-bound); the item id/basename are known from
    // the part headers before any bytes arrive.
    let mut staged_path: Option<PathBuf> = None;
    let mut staged_item_id: Option<String> = None;
    let mut staged_clean: Option<String> = None;
    let mut sidecar: Option<(String, Vec<u8>)> = None;
    let mut fields: HashMap<String, String> = HashMap::new();
    while let Ok(Some(field)) = multipart.next_field().await {
        let field_name = field.name().map(|s| s.to_string());
        match field_name.as_deref() {
            Some("file") => {
                let fname = field.file_name().map(|s| s.to_string());
                let item_id = staged_item_id.get_or_insert_with(new_item_id);
                let clean = clean_basename(&fname.unwrap_or_else(|| "file".into()));
                let raw_dir = session_dir(&base, &sid).join("raw");
                let _ = tokio::fs::create_dir_all(&raw_dir).await;
                let path = raw_dir.join(format!("{}_{}", item_id, clean));
                if let Some(old) = &staged_path {
                    if old != &path {
                        let _ = std::fs::remove_file(old);
                    }
                }
                let mut out = match tokio::fs::File::create(&path).await {
                    Ok(f) => f,
                    Err(_) => {
                        return err(StatusCode::INTERNAL_SERVER_ERROR, "Failed to stage file")
                    }
                };
                match stream_field_to_file(field, &mut out, MAX_SESSION_FILE_BYTES).await {
                    Ok(_) => {}
                    Err(PartStreamError::TooLarge) => {
                        let _ = std::fs::remove_file(&path);
                        return err(
                            StatusCode::PAYLOAD_TOO_LARGE,
                            "File exceeds maximum upload size (10GB)",
                        );
                    }
                    Err(PartStreamError::Read(e)) => {
                        let _ = std::fs::remove_file(&path);
                        return err(StatusCode::BAD_REQUEST, &e);
                    }
                    Err(PartStreamError::Write(_)) => {
                        let _ = std::fs::remove_file(&path);
                        return err(StatusCode::INTERNAL_SERVER_ERROR, "Failed to stage file");
                    }
                }
                staged_clean = Some(clean);
                staged_path = Some(path);
            }
            Some("sidecar") => {
                let n = field.file_name().map(|s| s.to_string()).unwrap_or_default();
                if let Ok(b) = field.bytes().await {
                    sidecar = Some((n, b.to_vec()));
                }
            }
            Some(name) => {
                if let Ok(t) = field.text().await {
                    fields.insert(name.to_string(), t);
                }
            }
            None => {}
        }
    }
    let (Some(staged_path), Some(item_id), Some(clean)) =
        (staged_path, staged_item_id, staged_clean)
    else {
        return err(StatusCode::BAD_REQUEST, "file is required");
    };
    let dir = session_dir(&base, &sid);
    let raw_dir = dir.join("raw");
    let _ = std::fs::create_dir_all(&raw_dir);
    let mut sidecar_list: Vec<(String, Vec<u8>)> = Vec::new();
    if let Some((sname, sbytes)) = &sidecar {
        let _ = std::fs::write(
            raw_dir.join(format!("{}_{}", item_id, clean_basename(sname))),
            sbytes,
        );
        sidecar_list.push((
            format!("{}_{}", item_id, clean_basename(sname)),
            sbytes.clone(),
        ));
    }
    let parse_opt =
        |k: &str| -> Option<Value> { fields.get(k).and_then(|s| serde_json::from_str(s).ok()) };
    let sp = StageParams {
        relative_path: fields.get("relative_path").cloned(),
        folder_mapping_mode: fields.get("folder_mapping_mode").cloned(),
        base_rating: fields.get("base_rating").cloned(),
        base_source: fields.get("base_source").cloned(),
        base_tags: fields.get("base_tags").cloned(),
        base_album_ids: fields.get("base_album_ids").cloned(),
        category_hints: parse_opt("category_hints"),
        user_assigned_tags: parse_opt("user_assigned_tags"),
        base_description: fields.get("base_description").cloned(),
        client_date: fields.get("client_date").cloned(),
        booru_date: fields.get("booru_date").cloned(),
        custom_date: fields.get("custom_date").cloned(),
    };
    let prepared = match prepare_stage_item(
        &pool,
        &state,
        &dir,
        &item_id,
        &clean,
        &staged_path,
        false,
        sidecar_list,
        sp,
    )
    .await
    {
        Ok(p) => p,
        Err((status, detail)) => return err(status, &detail),
    };
    let _lock = lock_session(&sid).await;
    let (base, mut meta) = match load_session_or_404(&state, &sid).await {
        Ok(v) => v,
        Err(r) => {
            cleanup_staged_files(&dir, &item_id);
            return r;
        }
    };
    match finish_stage_item(&pool, &base, &mut meta, &dir, prepared).await {
        Ok(item) => Json(item).into_response(),
        Err((status, detail)) => err(status, &detail),
    }
}

/// Stage one extracted archive file directly from the server-side archive
/// chunk dir into an upload session, avoiding the browser download + re-upload
/// roundtrip. Mirrors `session_add_file`'s staging/prepare/finish flow.
pub async fn session_add_archive_file(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    AxumPath(sid): AxumPath<String>,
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
    let (base, _) = match load_session_or_404(&state, &sid).await {
        Ok(v) => v,
        Err(r) => return r,
    };
    let upload_id = payload
        .get("upload_id")
        .and_then(Value::as_str)
        .unwrap_or("");
    if !valid_chunk_id(upload_id) {
        return err(StatusCode::BAD_REQUEST, "Invalid upload_id");
    }
    let file_id = match payload.get("file_id") {
        Some(Value::Number(n)) => n.as_u64().map(|v| v.to_string()),
        Some(Value::String(s)) => Some(s.clone()),
        _ => None,
    };
    let Some(file_id) = file_id.filter(|s| !s.is_empty() && s.chars().all(|c| c.is_ascii_digit()))
    else {
        return err(StatusCode::BAD_REQUEST, "Invalid file_id");
    };
    let chunk_dir = chunk_root(&base, true).join(upload_id);
    let extracted_dir = chunk_dir.join("extracted");
    if !extracted_dir.is_dir() {
        return err(StatusCode::BAD_REQUEST, "No extracted files found");
    }
    // Prefer the manifest written at extraction time; fall back to a
    // blocking directory scan for older extraction dirs.
    let manifest_entry = tokio::fs::read(archive_manifest_path(&chunk_dir))
        .await
        .ok()
        .and_then(|b| parse_archive_manifest(&b))
        .and_then(|entries| {
            // Manifest ids are canonical decimal indices; keep the old
            // exact-name behaviour for inputs like "00".
            file_id
                .parse::<usize>()
                .ok()
                .filter(|i| i.to_string() == file_id)
                .and_then(|i| entries.get(i).cloned())
        });
    let (media_src, sidecar_src) = match manifest_entry {
        Some((media, sidecar)) => (
            media.map(|m| extracted_dir.join(m)),
            sidecar.map(|s| extracted_dir.join(s)),
        ),
        None => {
            let extracted_dir = extracted_dir.clone();
            let file_id = file_id.clone();
            tokio::task::spawn_blocking(move || {
                let media_prefix = format!("{}.", file_id);
                let sidecar_prefix = format!("{}_sidecar", file_id);
                let mut media_src: Option<PathBuf> = None;
                let mut sidecar_src: Option<PathBuf> = None;
                if let Ok(entries) = std::fs::read_dir(&extracted_dir) {
                    for entry in entries.flatten() {
                        let name = entry.file_name().to_string_lossy().into_owned();
                        if name == file_id || name.starts_with(&media_prefix) {
                            media_src = Some(entry.path());
                        } else if name == sidecar_prefix
                            || name.starts_with(&format!("{}_sidecar.", file_id))
                        {
                            sidecar_src = Some(entry.path());
                        }
                    }
                }
                (media_src, sidecar_src)
            })
            .await
            .unwrap_or((None, None))
        }
    };
    let Some(media_src) = media_src else {
        return err(StatusCode::NOT_FOUND, "Extracted file not found");
    };
    let filename = payload
        .get("filename")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(|s| s.to_string())
        .unwrap_or_else(|| {
            media_src
                .file_name()
                .map(|s| s.to_string_lossy().into_owned())
                .unwrap_or_else(|| "file".into())
        });
    let clean_name = clean_basename(&filename);
    let item_id = new_item_id();
    let dir = session_dir(&base, &sid);
    let raw_dir = dir.join("raw");
    if let Err(_) = tokio::fs::create_dir_all(&raw_dir).await {
        return err(StatusCode::INTERNAL_SERVER_ERROR, "Failed to stage file");
    }
    let staged_path = raw_dir.join(format!("{}_{}", item_id, clean_name));
    if tokio::fs::copy(&media_src, &staged_path).await.is_err() {
        return err(StatusCode::INTERNAL_SERVER_ERROR, "Failed to stage file");
    }
    let mut sidecar_list: Vec<(String, Vec<u8>)> = Vec::new();
    if let Some(ssrc) = sidecar_src {
        if let Ok(bytes) = tokio::fs::read(&ssrc).await {
            let sname = payload
                .get("sidecar_filename")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .map(|s| clean_basename(s))
                .unwrap_or_else(|| {
                    ssrc.file_name()
                        .map(|s| s.to_string_lossy().into_owned())
                        .unwrap_or_else(|| format!("{}.json", clean_name))
                });
            let staged_sidecar = format!("{}_{}", item_id, sname);
            let _ = tokio::fs::write(raw_dir.join(&staged_sidecar), &bytes).await;
            sidecar_list.push((staged_sidecar, bytes));
        }
    }
    let parse_json_str = |k: &str| -> Option<Value> {
        payload.get(k).and_then(|v| {
            v.as_str()
                .and_then(|s| serde_json::from_str::<Value>(s).ok())
                .or_else(|| Some(v.clone()).filter(|v| !v.is_null()))
        })
    };
    let get_str = |k: &str| -> Option<String> {
        payload
            .get(k)
            .and_then(Value::as_str)
            .map(|s| s.to_string())
    };
    let sp = StageParams {
        relative_path: get_str("relative_path").or_else(|| Some(filename.clone())),
        folder_mapping_mode: get_str("folder_mapping_mode"),
        base_rating: get_str("base_rating"),
        base_source: get_str("base_source"),
        base_tags: get_str("base_tags"),
        base_album_ids: get_str("base_album_ids"),
        category_hints: parse_json_str("category_hints"),
        user_assigned_tags: parse_json_str("user_assigned_tags"),
        base_description: get_str("base_description"),
        client_date: get_str("client_date"),
        booru_date: get_str("booru_date"),
        custom_date: get_str("custom_date"),
    };
    let prepared = match prepare_stage_item(
        &pool,
        &state,
        &dir,
        &item_id,
        &clean_name,
        &staged_path,
        false,
        sidecar_list,
        sp,
    )
    .await
    {
        Ok(p) => p,
        Err((status, detail)) => {
            cleanup_staged_files(&dir, &item_id);
            return err(status, &detail);
        }
    };
    let _lock = lock_session(&sid).await;
    let (base, mut meta) = match load_session_or_404(&state, &sid).await {
        Ok(v) => v,
        Err(r) => {
            cleanup_staged_files(&dir, &item_id);
            return r;
        }
    };
    match finish_stage_item(&pool, &base, &mut meta, &dir, prepared).await {
        Ok(item) => Json(item).into_response(),
        Err((status, detail)) => err(status, &detail),
    }
}

pub async fn session_add_untracked(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    AxumPath(sid): AxumPath<String>,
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
    let (base, _) = match load_session_or_404(&state, &sid).await {
        Ok(v) => v,
        Err(r) => return r,
    };
    let file_path_str = payload
        .get("file_path")
        .and_then(Value::as_str)
        .unwrap_or("");
    let file_path = PathBuf::from(file_path_str);
    if !file_path.is_absolute() {
        return err(StatusCode::BAD_REQUEST, "Invalid file path");
    }
    let original_dir = base.join("media/original");
    let canon = match std::fs::canonicalize(&file_path) {
        Ok(c) => c,
        Err(_) => return err(StatusCode::NOT_FOUND, "File not found"),
    };
    let orig_canon = std::fs::canonicalize(&original_dir).unwrap_or_else(|_| original_dir.clone());
    if !canon.starts_with(&orig_canon) {
        return err(StatusCode::FORBIDDEN, "Access denied");
    }
    // Sibling sidecars: `{filename}.json`, `{stem}.json`, `{filename}.xmp`,
    // `{stem}.xmp` (case-insensitive) in the source directory.
    let mut sidecars: Vec<(String, Vec<u8>)> = Vec::new();
    if let (Some(parent), Some(stem)) = (canon.parent(), canon.file_stem()) {
        let media_name_lower = canon
            .file_name()
            .map(|s| s.to_string_lossy().to_lowercase())
            .unwrap_or_default();
        let stem_lower = stem.to_string_lossy().to_lowercase();
        let candidates: HashSet<String> = [
            format!("{}.json", media_name_lower),
            format!("{}.json", stem_lower),
            format!("{}.xmp", media_name_lower),
            format!("{}.xmp", stem_lower),
        ]
        .into_iter()
        .collect();
        if let Ok(entries) = std::fs::read_dir(parent) {
            let mut found: Vec<(String, PathBuf)> = Vec::new();
            for entry in entries.flatten() {
                let p = entry.path();
                if p == canon || !p.is_file() {
                    continue;
                }
                let name = p
                    .file_name()
                    .map(|s| s.to_string_lossy().into_owned())
                    .unwrap_or_default();
                if candidates.contains(&name.to_lowercase()) {
                    found.push((name, p));
                }
            }
            found.sort_by(|a, b| a.0.cmp(&b.0));
            for (name, p) in found {
                if let Ok(b) = std::fs::read(&p) {
                    sidecars.push((name, b));
                }
            }
        }
    }
    let parse_json_str = |k: &str| -> Option<Value> {
        payload.get(k).and_then(|v| {
            v.as_str()
                .and_then(|s| serde_json::from_str::<Value>(s).ok())
                .or_else(|| Some(v.clone()).filter(|v| !v.is_null()))
        })
    };
    let get_str = |k: &str| -> Option<String> {
        payload
            .get(k)
            .and_then(Value::as_str)
            .map(|s| s.to_string())
    };
    let sp = StageParams {
        relative_path: get_str("relative_path"),
        folder_mapping_mode: get_str("folder_mapping_mode"),
        base_rating: get_str("base_rating"),
        base_source: get_str("base_source"),
        base_tags: get_str("base_tags"),
        base_album_ids: get_str("base_album_ids"),
        category_hints: parse_json_str("category_hints"),
        user_assigned_tags: parse_json_str("user_assigned_tags"),
        base_description: get_str("base_description"),
        client_date: get_str("client_date"),
        booru_date: get_str("booru_date"),
        custom_date: get_str("custom_date"),
    };
    let item_id = new_item_id();
    let clean_name = canon
        .file_name()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| "file".into());
    let dir = session_dir(&base, &sid);
    let prepared = match prepare_stage_item(
        &pool,
        &state,
        &dir,
        &item_id,
        &clean_name,
        &canon,
        true,
        sidecars,
        sp,
    )
    .await
    {
        Ok(p) => p,
        Err((status, detail)) => return err(status, &detail),
    };
    let _lock = lock_session(&sid).await;
    let (base, mut meta) = match load_session_or_404(&state, &sid).await {
        Ok(v) => v,
        Err(r) => return r,
    };
    match finish_stage_item(&pool, &base, &mut meta, &dir, prepared).await {
        Ok(item) => Json(item).into_response(),
        Err((status, detail)) => err(status, &detail),
    }
}

// ---------------------------------------------------------------------------
// Item operations
// ---------------------------------------------------------------------------

async fn apply_item_update(
    pool: &PgPool,
    state: &Arc<AppState>,
    meta: &Value,
    item: &mut Value,
    payload: &Value,
    is_bulk: bool,
) -> Result<(), Response> {
    let obj = payload.as_object().cloned().unwrap_or_default();
    let present = |k: &str| obj.contains_key(k);
    if let Some(r) = obj.get("rating").and_then(Value::as_str) {
        match crate::search::normalize_rating(r) {
            Some(norm) => item["rating"] = json!(norm),
            None => {
                if !is_bulk {
                    return Err(err(StatusCode::UNPROCESSABLE_ENTITY, "Invalid rating"));
                }
            }
        }
    }
    if let Some(s) = obj.get("source").and_then(Value::as_str) {
        item["source"] = json!(s);
    }
    if let Some(d) = obj.get("description").and_then(Value::as_str) {
        item["description"] = json!(d);
    }
    if let Some(albums) = obj.get("album_ids").and_then(Value::as_array) {
        item["album_ids"] = json!(albums
            .iter()
            .filter_map(Value::as_i64)
            .map(|v| v as i32)
            .collect::<Vec<_>>());
    }
    if present("suggested_album_path") {
        match obj.get("suggested_album_path") {
            None | Some(Value::Null) => {
                item["suggested_album_path"] = Value::Null;
                item["suggested_album_segments"] = Value::Null;
                item["folder_album_removed"] = json!(true);
                item["folder_album_custom_path"] = Value::Null;
            }
            Some(Value::String(p)) => {
                item["suggested_album_path"] = json!(p);
                item["folder_album_custom_path"] = json!(p);
                item["folder_album_removed"] = json!(false);
                item["suggested_album_segments"] = json!(resolve_album_path(pool, p).await);
            }
            _ => {}
        }
    }
    if present("custom_date") {
        match obj.get("custom_date") {
            None | Some(Value::Null) => {
                if let Some(auto) = item.get("custom_date_auto").cloned() {
                    item["custom_date"] = auto;
                }
                if let Some(origin) = item.get("custom_date_auto_origin").cloned() {
                    item["custom_date_origin"] = origin;
                }
            }
            Some(Value::String(s)) => match parse_explicit_ts(s.trim()) {
                Some(dt) => {
                    item["custom_date"] = json!(iso_of(&dt));
                    item["custom_date_origin"] = json!("explicit");
                }
                None => {
                    return Err(err(
                        StatusCode::UNPROCESSABLE_ENTITY,
                        "Invalid custom_date format",
                    ))
                }
            },
            _ => {}
        }
    }
    if !is_bulk {
        // Relations (single-item PATCH only).
        if present("parent_item_id") || present("parent_media_id") || present("child_media_ids") {
            let own_id = item
                .get("item_id")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            let new_parent_item: Option<Option<String>> = if present("parent_item_id") {
                Some(match obj.get("parent_item_id") {
                    None | Some(Value::Null) => None,
                    Some(Value::String(s)) => Some(s.clone()),
                    _ => None,
                })
            } else {
                None
            };
            let new_parent_media: Option<Option<i32>> = if present("parent_media_id") {
                Some(match obj.get("parent_media_id") {
                    None | Some(Value::Null) => None,
                    Some(Value::Number(n)) => n.as_i64().map(|v| v as i32),
                    _ => None,
                })
            } else {
                None
            };
            let new_children: Option<Vec<i32>> = if present("child_media_ids") {
                Some(
                    obj.get("child_media_ids")
                        .and_then(Value::as_array)
                        .map(|a| {
                            a.iter()
                                .filter_map(Value::as_i64)
                                .map(|v| v as i32)
                                .collect()
                        })
                        .unwrap_or_default(),
                )
            } else {
                None
            };
            if let Some(Some(pid)) = &new_parent_item {
                if pid == &own_id {
                    return Err(err(
                        StatusCode::BAD_REQUEST,
                        "Item cannot be its own parent",
                    ));
                }
                if !items_of(meta).contains_key(pid.as_str()) {
                    return Err(err(
                        StatusCode::BAD_REQUEST,
                        "Parent item not found in session",
                    ));
                }
                // Cycle check along the item parent chain.
                let mut cur: Option<String> = Some(pid.clone());
                let mut hops = 0;
                while let Some(cid) = cur {
                    if cid == own_id || hops > 100 {
                        return Err(err(StatusCode::BAD_REQUEST, "Circular parent relationship"));
                    }
                    hops += 1;
                    cur = items_of(meta)
                        .get(&cid)
                        .and_then(|it| it.get("parent_item_id"))
                        .and_then(Value::as_str)
                        .map(|s| s.to_string());
                }
            }
            if let Some(Some(pmid)) = &new_parent_media {
                let exists: Option<(i32,)> =
                    sqlx::query_as("SELECT id FROM blombooru_media WHERE id = $1")
                        .bind(pmid)
                        .fetch_optional(pool)
                        .await
                        .ok()
                        .flatten();
                if exists.is_none() {
                    return Err(err(StatusCode::BAD_REQUEST, "Parent media not found"));
                }
            }
            if let Some(children) = &new_children {
                for cid in children {
                    let exists: Option<(i32,)> =
                        sqlx::query_as("SELECT id FROM blombooru_media WHERE id = $1")
                            .bind(cid)
                            .fetch_optional(pool)
                            .await
                            .ok()
                            .flatten();
                    if exists.is_none() {
                        return Err(err(StatusCode::BAD_REQUEST, "Child media not found"));
                    }
                }
            }
            if let Some(v) = new_parent_item {
                item["parent_item_id"] = v.map(Value::String).unwrap_or(Value::Null);
            }
            if let Some(v) = new_parent_media {
                item["parent_media_id"] = v.map(|n| json!(n)).unwrap_or(Value::Null);
            }
            if let Some(v) = new_children {
                item["child_media_ids"] = json!(v);
            }
        }
        if let Some(tags_arr) = obj.get("tags").and_then(Value::as_array) {
            let old_names: HashSet<String> = item
                .get("tags")
                .and_then(Value::as_array)
                .map(|a| {
                    a.iter()
                        .filter_map(|t| {
                            t.get("name")
                                .and_then(Value::as_str)
                                .map(|s| s.to_lowercase())
                        })
                        .collect()
                })
                .unwrap_or_default();
            let cands: Vec<Cand> = tags_arr
                .iter()
                .filter_map(|t| {
                    let name = t
                        .as_str()
                        .map(|s| s.to_string())
                        .or_else(|| t.get("name").and_then(Value::as_str).map(|s| s.to_string()))?;
                    Some(Cand {
                        name,
                        category: t
                            .get("category")
                            .and_then(Value::as_str)
                            .map(|s| s.to_string()),
                        rating: t
                            .get("rating")
                            .and_then(Value::as_str)
                            .map(|s| s.to_string()),
                        user_assigned: t
                            .get("user_assigned")
                            .and_then(Value::as_bool)
                            .unwrap_or(false),
                        source: t
                            .get("source")
                            .and_then(Value::as_str)
                            .unwrap_or("user")
                            .to_string(),
                    })
                })
                .collect();
            let proposed = preview_tags(pool, cands).await;
            let rating_explicitly_set = present("rating");
            if !rating_explicitly_set {
                let new_ratings: Vec<Option<String>> = proposed
                    .iter()
                    .filter(|t| {
                        !(t.get("name")
                            .and_then(Value::as_str)
                            .map(|s| s.to_lowercase())
                            .unwrap_or_default()
                            .is_empty()
                            || old_names.contains(
                                &t.get("name")
                                    .and_then(Value::as_str)
                                    .unwrap_or("")
                                    .to_lowercase(),
                            ))
                    })
                    .map(tag_rating_of)
                    .collect();
                let cur = item
                    .get("rating")
                    .and_then(Value::as_str)
                    .unwrap_or("safe")
                    .to_string();
                item["rating"] = json!(escalate(&cur, &new_ratings));
            }
            item["tags"] = json!(proposed);
            item["tags_reviewed"] = json!(true);
        }
    }
    let _ = state;
    Ok(())
}

pub async fn item_patch(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    AxumPath((sid, item_id)): AxumPath<(String, String)>,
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
    let _lock = lock_session(&sid).await;
    let (base, mut meta) = match load_session_or_404(&state, &sid).await {
        Ok(v) => v,
        Err(r) => return r,
    };
    let Some(item) = items_of_mut(&mut meta).get_mut(&item_id).map(|v| v.clone()) else {
        return err(StatusCode::NOT_FOUND, "Item not found");
    };
    let mut item = item;
    if let Err(r) = apply_item_update(&pool, &state, &meta, &mut item, &payload, false).await {
        return r;
    }
    items_of_mut(&mut meta).insert(item_id.clone(), item.clone());
    save_meta(&base, &meta);
    Json(item).into_response()
}

pub async fn items_bulk_update(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    AxumPath(sid): AxumPath<String>,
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
    let _lock = lock_session(&sid).await;
    let (base, mut meta) = match load_session_or_404(&state, &sid).await {
        Ok(v) => v,
        Err(r) => return r,
    };
    let item_ids: Vec<String> = payload
        .get("item_ids")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(Value::as_str)
                .map(|s| s.to_string())
                .collect()
        })
        .unwrap_or_default();
    let wanted: HashSet<String> = item_ids.iter().cloned().collect();
    let snapshot_meta = meta.clone();
    let ordered_ids: Vec<String> = items_of(&meta)
        .keys()
        .filter(|id| wanted.contains(*id))
        .cloned()
        .collect();
    let mut updated_items: Vec<Value> = Vec::new();
    for iid in &ordered_ids {
        let Some(item) = items_of_mut(&mut meta).get_mut(iid) else {
            continue;
        };
        let mut working = item.clone();
        if apply_item_update(&pool, &state, &snapshot_meta, &mut working, &payload, true)
            .await
            .is_err()
        {
            continue;
        }
        // Album set ops.
        if let Some(add) = payload.get("add_album_ids").and_then(Value::as_array) {
            let mut cur: Vec<i32> = working
                .get("album_ids")
                .and_then(Value::as_array)
                .map(|a| {
                    a.iter()
                        .filter_map(Value::as_i64)
                        .map(|v| v as i32)
                        .collect()
                })
                .unwrap_or_default();
            for v in add.iter().filter_map(Value::as_i64) {
                if !cur.contains(&(v as i32)) {
                    cur.push(v as i32);
                }
            }
            working["album_ids"] = json!(cur);
        }
        if let Some(rem) = payload.get("remove_album_ids").and_then(Value::as_array) {
            let rem_set: HashSet<i32> = rem
                .iter()
                .filter_map(Value::as_i64)
                .map(|v| v as i32)
                .collect();
            let cur: Vec<i32> = working
                .get("album_ids")
                .and_then(Value::as_array)
                .map(|a| {
                    a.iter()
                        .filter_map(Value::as_i64)
                        .map(|v| v as i32)
                        .filter(|id| !rem_set.contains(id))
                        .collect()
                })
                .unwrap_or_default();
            working["album_ids"] = json!(cur);
        }
        // Tag add/remove.
        let mut tags_changed = false;
        if let Some(rem_names) = payload.get("remove_tag_names").and_then(Value::as_array) {
            let rem_set: HashSet<String> = rem_names
                .iter()
                .filter_map(Value::as_str)
                .map(|s| s.trim().to_lowercase())
                .collect();
            if let Some(arr) = working.get("tags").and_then(Value::as_array).cloned() {
                let kept: Vec<Value> = arr
                    .into_iter()
                    .filter(|t| {
                        !rem_set.contains(
                            &t.get("name")
                                .and_then(Value::as_str)
                                .unwrap_or("")
                                .to_lowercase(),
                        )
                    })
                    .collect();
                working["tags"] = json!(kept);
                tags_changed = true;
            }
        }
        if let Some(add_tags) = payload.get("add_tags").and_then(Value::as_array) {
            let mut cands: Vec<Cand> = Vec::new();
            if let Some(existing) = working.get("tags").and_then(Value::as_array) {
                for t in existing {
                    if let Some(n) = t.get("name").and_then(Value::as_str) {
                        cands.push(Cand {
                            name: n.to_string(),
                            category: t
                                .get("category")
                                .and_then(Value::as_str)
                                .map(|s| s.to_string()),
                            rating: t
                                .get("rating")
                                .and_then(Value::as_str)
                                .map(|s| s.to_string()),
                            user_assigned: t
                                .get("user_assigned")
                                .and_then(Value::as_bool)
                                .unwrap_or(false),
                            source: t
                                .get("source")
                                .and_then(Value::as_str)
                                .unwrap_or("user")
                                .to_string(),
                        });
                    }
                }
            }
            for t in add_tags {
                let name = t
                    .as_str()
                    .map(|s| s.to_string())
                    .or_else(|| t.get("name").and_then(Value::as_str).map(|s| s.to_string()));
                if let Some(name) = name {
                    cands.push(Cand {
                        name,
                        category: t
                            .get("category")
                            .and_then(Value::as_str)
                            .map(|s| s.to_string()),
                        rating: t
                            .get("rating")
                            .and_then(Value::as_str)
                            .map(|s| s.to_string()),
                        user_assigned: t
                            .get("user_assigned")
                            .and_then(Value::as_bool)
                            .unwrap_or(false),
                        source: "user".into(),
                    });
                }
            }
            working["tags"] = json!(preview_tags(&pool, cands).await);
            tags_changed = true;
        }
        if tags_changed {
            working["tags_reviewed"] = json!(true);
        }
        *item = working.clone();
        updated_items.push(working);
    }
    save_meta(&base, &meta);
    Json(json!({
        "updated_count": updated_items.len(),
        "items": updated_items,
    }))
    .into_response()
}

pub async fn item_delete(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    AxumPath((sid, item_id)): AxumPath<(String, String)>,
    Query(params): Query<HashMap<String, String>>,
) -> Response {
    if let Err(r) = admin(&state, &headers, &params).await {
        return r;
    }
    let _lock = lock_session(&sid).await;
    let (base, mut meta) = match load_session_or_404(&state, &sid).await {
        Ok(v) => v,
        Err(r) => return r,
    };
    if items_of_mut(&mut meta).remove(&item_id).is_none() {
        return err(StatusCode::NOT_FOUND, "Item not found in upload session");
    }
    for item in items_of_mut(&mut meta).values_mut() {
        if item.get("parent_item_id").and_then(Value::as_str) == Some(item_id.as_str()) {
            item["parent_item_id"] = Value::Null;
        }
    }
    let dir = session_dir(&base, &sid);
    if let Ok(entries) = std::fs::read_dir(dir.join("raw")) {
        for entry in entries.flatten() {
            if entry
                .file_name()
                .to_string_lossy()
                .starts_with(&format!("{}_", item_id))
            {
                let _ = std::fs::remove_file(entry.path());
            }
        }
    }
    let _ = std::fs::remove_file(dir.join("thumbs").join(format!("{}.webp", item_id)));
    if items_of(&meta).is_empty() {
        let _ = std::fs::remove_dir_all(&dir);
        return Json(
            json!({"status": "session_deleted", "item_id": item_id, "session_empty": true}),
        )
        .into_response();
    }
    save_meta(&base, &meta);
    Json(json!({"status": "deleted", "item_id": item_id, "session_empty": false})).into_response()
}

pub async fn item_analyze(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    AxumPath((sid, item_id)): AxumPath<(String, String)>,
    Query(params): Query<HashMap<String, String>>,
) -> Response {
    if let Err(r) = admin(&state, &headers, &params).await {
        return r;
    }
    let pool = match pool(&state).await {
        Ok(p) => p,
        Err(r) => return r,
    };
    let _lock = lock_session(&sid).await;
    let (base, mut meta) = match load_session_or_404(&state, &sid).await {
        Ok(v) => v,
        Err(r) => return r,
    };
    let Some(item_snapshot) = items_of(&meta).get(&item_id).cloned() else {
        return err(StatusCode::NOT_FOUND, "Item not found");
    };
    let dir = session_dir(&base, &sid);
    let file_path: PathBuf =
        if item_snapshot.get("is_untracked").and_then(Value::as_bool) == Some(true) {
            PathBuf::from(
                item_snapshot
                    .get("source_path")
                    .and_then(Value::as_str)
                    .unwrap_or(""),
            )
        } else {
            match item_snapshot.get("staged_filename").and_then(Value::as_str) {
                Some(sn) => dir.join("raw").join(sn),
                None => return err(StatusCode::NOT_FOUND, "Media file not found"),
            }
        };
    if !file_path.is_file() {
        return err(StatusCode::NOT_FOUND, "Media file not found");
    }
    let (file_type, mime_type) = sniff_type(&file_path);
    let thumb_path = dir.join("thumbs").join(format!("{}.webp", item_id));
    let (width, height, duration) = if file_type == "video" {
        let (w, h, d, _) = probe_video(&file_path, &thumb_path).await;
        (w, h, d)
    } else {
        let (fp, tp) = (file_path.clone(), thumb_path.clone());
        match tokio::task::spawn_blocking(move || probe_image(&fp, &tp)).await {
            Ok((w, h, _)) => (w, h, None),
            Err(_) => (None, None, None),
        }
    };
    let mut item = item_snapshot.clone();
    item["width"] = width.map(|v| json!(v)).unwrap_or(Value::Null);
    item["height"] = height.map(|v| json!(v)).unwrap_or(Value::Null);
    item["duration"] = duration.map(|v| json!(v)).unwrap_or(Value::Null);
    item["file_type"] = json!(file_type);
    item["mime_type"] = json!(mime_type);
    if ["image", "gif", "video"].contains(&file_type.as_str())
        && normalize_phash_str(item.get("phash").and_then(Value::as_str)).is_none()
    {
        // Prefer the freshly generated thumbnail (works for formats the
        // `image` crate cannot decode, e.g. JPEG XL / HEIC).
        let src = if thumb_path.exists() {
            thumb_path.clone()
        } else {
            file_path.clone()
        };
        let ph = tokio::task::spawn_blocking(move || phash_for_file(&src))
            .await
            .unwrap_or(None);
        item["phash"] = ph.map(Value::String).unwrap_or(Value::Null);
    }
    // Re-preview current tag names, preserving implied flags/groups.
    if let Some(tags) = item.get("tags").and_then(Value::as_array).cloned() {
        let old_implied: HashMap<String, Value> = tags
            .iter()
            .filter(|t| t.get("implied").and_then(Value::as_bool) == Some(true))
            .filter_map(|t| {
                t.get("name").and_then(Value::as_str).map(|n| {
                    (
                        n.to_lowercase(),
                        t.get("implied_by").cloned().unwrap_or_else(|| json!([])),
                    )
                })
            })
            .collect();
        let cands: Vec<Cand> = tags
            .iter()
            .filter_map(|t| {
                t.get("name").and_then(Value::as_str).map(|n| Cand {
                    name: n.to_string(),
                    category: t
                        .get("category")
                        .and_then(Value::as_str)
                        .map(|s| s.to_string()),
                    rating: t
                        .get("rating")
                        .and_then(Value::as_str)
                        .map(|s| s.to_string()),
                    user_assigned: t
                        .get("user_assigned")
                        .and_then(Value::as_bool)
                        .unwrap_or(false),
                    source: t
                        .get("source")
                        .and_then(Value::as_str)
                        .unwrap_or("user")
                        .to_string(),
                })
            })
            .collect();
        let mut proposed = preview_tags(&pool, cands).await;
        for t in proposed.iter_mut() {
            let n = t
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_lowercase();
            if let Some(groups) = old_implied.get(&n) {
                t["implied"] = json!(true);
                t["implied_by"] = groups.clone();
            }
        }
        item["tags"] = json!(proposed);
    }
    items_of_mut(&mut meta).insert(item_id.clone(), item.clone());
    save_meta(&base, &meta);
    Json(item).into_response()
}

fn normalize_phash_str(v: Option<&str>) -> Option<String> {
    let s = v?.trim().to_lowercase();
    if s.len() == 64 && s.chars().all(|c| c.is_ascii_hexdigit()) {
        Some(s)
    } else {
        None
    }
}

pub async fn item_file(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Query(params): Query<HashMap<String, String>>,
    AxumPath((sid, item_id)): AxumPath<(String, String)>,
) -> Response {
    if let Err(r) = crate::api::check_read_access(&state, &headers, &params).await {
        return r;
    }
    if !valid_item_id(&item_id) {
        return err(StatusCode::BAD_REQUEST, "Invalid item_id");
    }
    let base = state.settings.read().await.base_dir.clone();
    let Some(meta) = load_meta(&base, &sid) else {
        return err(StatusCode::NOT_FOUND, "Item not found");
    };
    let Some(item) = items_of(&meta).get(&item_id) else {
        return err(StatusCode::NOT_FOUND, "Item not found");
    };
    let path: PathBuf = if item.get("is_untracked").and_then(Value::as_bool) == Some(true) {
        PathBuf::from(
            item.get("source_path")
                .and_then(Value::as_str)
                .unwrap_or(""),
        )
    } else {
        match item.get("staged_filename").and_then(Value::as_str) {
            Some(sn) => session_dir(&base, &sid).join("raw").join(sn),
            None => return err(StatusCode::NOT_FOUND, "Staged file not found"),
        }
    };
    if !path.is_file() {
        return err(StatusCode::NOT_FOUND, "Staged file not found");
    }
    let mime = item
        .get("mime_type")
        .and_then(Value::as_str)
        .unwrap_or("application/octet-stream");
    serve_path(&path, mime)
}

pub async fn item_thumbnail(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Query(params): Query<HashMap<String, String>>,
    AxumPath((sid, item_id)): AxumPath<(String, String)>,
) -> Response {
    if let Err(r) = crate::api::check_read_access(&state, &headers, &params).await {
        return r;
    }
    if !valid_item_id(&item_id) {
        return err(StatusCode::BAD_REQUEST, "Invalid item_id");
    }
    let base = state.settings.read().await.base_dir.clone();
    let dir = session_dir(&base, &sid);
    let thumb = dir.join("thumbs").join(format!("{}.webp", item_id));
    if thumb.is_file() {
        return serve_path(&thumb, "image/webp");
    }
    if let Some(meta) = load_meta(&base, &sid) {
        if let Some(item) = items_of(&meta).get(&item_id) {
            if item.get("is_untracked").and_then(Value::as_bool) == Some(true) {
                if let Some(sp) = item.get("source_path").and_then(Value::as_str) {
                    let p = PathBuf::from(sp);
                    if p.is_file() {
                        let mime = item
                            .get("mime_type")
                            .and_then(Value::as_str)
                            .unwrap_or("application/octet-stream");
                        return serve_path(&p, mime);
                    }
                }
            } else if let Some(sn) = item.get("staged_filename").and_then(Value::as_str) {
                let p = dir.join("raw").join(sn);
                if p.is_file() {
                    let mime = item
                        .get("mime_type")
                        .and_then(Value::as_str)
                        .unwrap_or("application/octet-stream");
                    return serve_path(&p, mime);
                }
            }
        }
    }
    err(StatusCode::NOT_FOUND, "Thumbnail not found")
}

fn serve_path(path: &Path, mime: &str) -> Response {
    match std::fs::read(path) {
        Ok(bytes) => {
            let mut resp = bytes.into_response();
            resp.headers_mut().insert(
                header::CONTENT_TYPE,
                mime.parse()
                    .unwrap_or_else(|_| "application/octet-stream".parse().unwrap()),
            );
            resp
        }
        Err(_) => err(StatusCode::NOT_FOUND, "File not found"),
    }
}

// ---------------------------------------------------------------------------
// Pending entities + folder mapping
// ---------------------------------------------------------------------------

pub async fn session_pending(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    AxumPath(sid): AxumPath<String>,
    Query(params): Query<HashMap<String, String>>,
) -> Response {
    if let Err(r) = admin(&state, &headers, &params).await {
        return r;
    }
    let pool = match pool(&state).await {
        Ok(p) => p,
        Err(r) => return r,
    };
    let _lock = lock_session(&sid).await;
    let (_, meta) = match load_session_or_404(&state, &sid).await {
        Ok(v) => v,
        Err(r) => return r,
    };
    // Pending tags: is_new only, first-appearance order.
    let mut tag_order: Vec<String> = Vec::new();
    let mut tag_map: HashMap<String, Value> = HashMap::new();
    for (iid, item) in items_of(&meta).iter() {
        if item.get("is_duplicate").and_then(Value::as_bool) == Some(true) {
            continue;
        }
        if let Some(tags) = item.get("tags").and_then(Value::as_array) {
            for t in tags {
                if t.get("is_new").and_then(Value::as_bool) != Some(true) {
                    continue;
                }
                let name = t
                    .get("name")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_lowercase();
                if name.is_empty() {
                    continue;
                }
                if !tag_map.contains_key(&name) {
                    tag_order.push(name.clone());
                    tag_map.insert(
                        name.clone(),
                        json!({
                            "name": name,
                            "category": t.get("category").cloned().unwrap_or_else(|| json!("general")),
                            "rating": t.get("rating").cloned().unwrap_or_else(|| json!("none")),
                            "user_assigned": t.get("user_assigned").and_then(Value::as_bool).unwrap_or(false),
                            "id": Value::Null,
                            "used_by": [],
                        }),
                    );
                }
                let entry = tag_map.get_mut(&name).expect("entry");
                if t.get("user_assigned").and_then(Value::as_bool) == Some(true) {
                    entry["user_assigned"] = json!(true);
                }
                if let Some(used) = entry.get_mut("used_by").and_then(Value::as_array_mut) {
                    if !used.contains(&json!(iid)) {
                        used.push(json!(iid));
                    }
                }
            }
        }
    }
    let pending_tags: Vec<Value> = tag_order
        .iter()
        .filter_map(|n| tag_map.get(n).cloned())
        .collect();

    // Pending albums: prefix tree over suggested paths.
    struct Node {
        path: String,
        name: String,
        parent_path: Option<String>,
        depth: usize,
        used_by: Vec<String>,
        item_count: i64,
        existing: bool,
    }
    let mut nodes: HashMap<String, Node> = HashMap::new();
    for (iid, item) in items_of(&meta).iter() {
        let Some(path) = item.get("suggested_album_path").and_then(Value::as_str) else {
            continue;
        };
        let segs: Vec<&str> = path.split('/').filter(|s| !s.is_empty()).collect();
        for depth in 0..segs.len() {
            let prefix = segs[..=depth].join("/");
            let node = nodes.entry(prefix.clone()).or_insert_with(|| Node {
                path: prefix.clone(),
                name: segs[depth].to_string(),
                parent_path: if depth == 0 {
                    None
                } else {
                    Some(segs[..depth].join("/"))
                },
                depth,
                used_by: Vec::new(),
                item_count: 0,
                existing: false,
            });
            if depth == segs.len() - 1 {
                node.used_by.push(iid.clone());
            }
        }
    }
    let mut pending_albums: Vec<Value> = Vec::new();
    let mut node_list: Vec<Node> = nodes.into_values().collect();
    for node in node_list.iter_mut() {
        let resolved = resolve_album_path(&pool, &node.path).await;
        node.existing = resolved
            .last()
            .and_then(|s| s.get("existing_id"))
            .map(|v| !v.is_null())
            .unwrap_or(false);
        if node.used_by.is_empty() {
            node.item_count = 0;
        } else {
            let mut u = node.used_by.clone();
            u.sort();
            u.dedup();
            node.item_count = u.len() as i64;
            node.used_by = u;
        }
    }
    node_list.retain(|n| !n.existing);
    node_list.sort_by(|a, b| {
        a.depth
            .cmp(&b.depth)
            .then_with(|| a.path.to_lowercase().cmp(&b.path.to_lowercase()))
    });
    for node in node_list {
        pending_albums.push(json!({
            "path": node.path,
            "name": node.name,
            "parent_path": node.parent_path,
            "used_by": node.used_by,
            "item_count": node.item_count,
            "depth": node.depth,
            "single_item_warning": node.item_count == 1 && !node.used_by.is_empty(),
        }));
    }

    Json(json!({
        "pending_tags": pending_tags,
        "pending_albums": pending_albums,
    }))
    .into_response()
}

pub async fn pending_tag_patch(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    AxumPath((sid, tag_name)): AxumPath<(String, String)>,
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
    let _lock = lock_session(&sid).await;
    let (base, mut meta) = match load_session_or_404(&state, &sid).await {
        Ok(v) => v,
        Err(r) => return r,
    };
    let target_lower = tag_name.trim().to_lowercase();
    let remove = payload.get("remove").and_then(Value::as_bool) == Some(true);
    let merge_into = payload
        .get("merge_into")
        .and_then(Value::as_str)
        .map(|s| s.trim().to_lowercase())
        .filter(|s| !s.is_empty());
    let db_target: Option<(i32, String, Option<String>)> = match &merge_into {
        Some(mn) => sqlx::query_as(
            "SELECT id, category::text, rating::text FROM blombooru_tags WHERE lower(name) = $1",
        )
        .bind(mn)
        .fetch_optional(&pool)
        .await
        .ok()
        .flatten(),
        None => None,
    };
    let mut affected = 0i64;
    for item in items_of_mut(&mut meta).values_mut() {
        let Some(tags) = item.get("tags").and_then(Value::as_array).cloned() else {
            continue;
        };
        let mut changed = false;
        let old_name_for_groups = target_lower.clone();
        let new_name_for_groups: Option<String> = if remove {
            None
        } else if let Some(mn) = &merge_into {
            Some(mn.clone())
        } else {
            payload
                .get("new_name")
                .and_then(Value::as_str)
                .map(|s| s.trim().to_lowercase())
        };
        let mut new_tags: Vec<Value> = Vec::new();
        for t in &tags {
            let tname = t
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_lowercase();
            if tname != target_lower {
                new_tags.push(t.clone());
                continue;
            }
            changed = true;
            if remove {
                continue;
            }
            let mut nt = t.clone();
            if let Some(mn) = &merge_into {
                nt["name"] = json!(mn);
                match &db_target {
                    Some((tid, cat, rating)) => {
                        nt["id"] = json!(tid);
                        nt["is_new"] = json!(false);
                        nt["category"] = json!(cat);
                        nt["rating"] = json!(norm_rating_str(rating.as_deref()));
                    }
                    None => {
                        nt["id"] = Value::Null;
                        nt["is_new"] = json!(true);
                    }
                }
            } else {
                if let Some(nn) = payload.get("new_name").and_then(Value::as_str) {
                    let nn = nn.trim().to_lowercase();
                    if !nn.is_empty() {
                        nt["name"] = json!(nn);
                    }
                }
                if let Some(c) = payload.get("category").and_then(Value::as_str) {
                    nt["category"] = json!(c.trim().to_lowercase());
                }
                if payload.get("rating").map(|v| !v.is_null()).unwrap_or(false) {
                    nt["rating"] = json!(norm_rating_str(
                        payload.get("rating").and_then(Value::as_str)
                    ));
                }
            }
            nt["user_assigned"] = json!(true);
            new_tags.push(nt);
        }
        if !changed {
            continue;
        }
        affected += 1;
        // Replace old name inside implied_by groups, dedupe tags by name.
        if let Some(nn) = &new_name_for_groups {
            for t in new_tags.iter_mut() {
                if let Some(groups) = t.get_mut("implied_by").and_then(Value::as_array_mut) {
                    for grp in groups.iter_mut() {
                        if let Some(items) = grp.as_array_mut() {
                            for it in items.iter_mut() {
                                if let Some(s) = it.as_str() {
                                    if s.to_lowercase() == old_name_for_groups {
                                        *it = json!(nn);
                                    }
                                }
                            }
                            let mut strs: Vec<String> = items
                                .iter()
                                .filter_map(Value::as_str)
                                .map(|s| s.to_string())
                                .collect();
                            strs.sort();
                            strs.dedup();
                            *items = strs.into_iter().map(Value::String).collect();
                        }
                    }
                }
            }
        }
        let mut deduped: Vec<Value> = Vec::new();
        let mut seen: HashSet<String> = HashSet::new();
        for t in new_tags {
            let n = t
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_lowercase();
            if seen.insert(n) {
                deduped.push(t);
            }
        }
        item["tags"] = json!(deduped);
    }
    save_meta(&base, &meta);
    Json(json!({"status": "updated", "affected_items": affected})).into_response()
}

pub async fn pending_album_patch(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    AxumPath(sid): AxumPath<String>,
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
    let _lock = lock_session(&sid).await;
    let (base, mut meta) = match load_session_or_404(&state, &sid).await {
        Ok(v) => v,
        Err(r) => return r,
    };
    let path = payload
        .get("path")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_string();
    if path.is_empty() {
        return err(StatusCode::BAD_REQUEST, "Invalid album path");
    }
    let path_segs: Vec<String> = path
        .split('/')
        .filter(|s| !s.is_empty())
        .map(|s| s.to_string())
        .collect();
    if path_segs.is_empty() {
        return err(StatusCode::BAD_REQUEST, "Invalid album path");
    }
    let remove = payload.get("remove").and_then(Value::as_bool) == Some(true);
    let promote = payload.get("promote_to_parent").and_then(Value::as_bool) == Some(true);
    let new_name = payload
        .get("new_name")
        .and_then(Value::as_str)
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    let merge_into_id = payload
        .get("merge_into_id")
        .and_then(Value::as_i64)
        .map(|v| v as i32);
    let merge_leaf: Option<String> = match merge_into_id {
        Some(mid) => {
            sqlx::query_scalar::<_, String>("SELECT name FROM blombooru_albums WHERE id = $1")
                .bind(mid)
                .fetch_optional(&pool)
                .await
                .ok()
                .flatten()
        }
        None => None,
    };
    let prefix_matches = |item_path: &str| -> bool {
        let segs: Vec<String> = item_path
            .split('/')
            .filter(|s| !s.is_empty())
            .map(|s| s.to_string())
            .collect();
        segs.len() >= path_segs.len()
            && segs[..path_segs.len()]
                .iter()
                .zip(path_segs.iter())
                .all(|(a, b)| a.to_lowercase() == b.to_lowercase())
    };

    let mut affected = 0i64;
    let mut renames_to_apply: Vec<(String, String)> = Vec::new(); // (leaf_lower, new_leaf)
    let mut path_renames_to_apply: Vec<(String, String)> = Vec::new(); // (full_path_lower, new_leaf)
    let mut removed_paths: Vec<String> = meta
        .get("removed_album_paths")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(Value::as_str)
                .map(|s| s.to_string())
                .collect()
        })
        .unwrap_or_default();
    for item in items_of_mut(&mut meta).values_mut() {
        let Some(cur) = item
            .get("suggested_album_path")
            .and_then(Value::as_str)
            .map(|s| s.to_string())
        else {
            continue;
        };
        if !prefix_matches(&cur) {
            continue;
        }
        affected += 1;
        if remove {
            if !removed_paths.contains(&cur.to_lowercase()) {
                removed_paths.push(cur.to_lowercase());
            }
            item["suggested_album_path"] = Value::Null;
            item["suggested_album_segments"] = Value::Null;
            item["folder_album_removed"] = json!(true);
            item["folder_album_custom_path"] = Value::Null;
        } else if promote {
            let segs: Vec<&str> = cur.split('/').filter(|s| !s.is_empty()).collect();
            let rest = &segs[path_segs.len()..];
            if rest.is_empty() {
                item["suggested_album_path"] = Value::Null;
                item["suggested_album_segments"] = Value::Null;
                item["folder_album_removed"] = json!(true);
                item["folder_album_custom_path"] = Value::Null;
            } else {
                let new_path = rest.join("/");
                item["suggested_album_path"] = json!(new_path);
                item["folder_album_custom_path"] = json!(new_path);
                item["folder_album_removed"] = json!(false);
                item["suggested_album_segments"] =
                    json!(resolve_album_path(&pool, &new_path).await);
            }
        } else if let Some(nn) = &new_name {
            apply_album_rename_inline(item, &cur, &path_segs, nn, &pool).await;
            renames_to_apply.push((
                path_segs
                    .last()
                    .map(|s| s.to_lowercase())
                    .unwrap_or_default(),
                nn.clone(),
            ));
            path_renames_to_apply.push((cur.to_lowercase(), nn.clone()));
        } else if let Some(leaf) = &merge_leaf {
            apply_album_rename_inline(item, &cur, &path_segs, leaf, &pool).await;
            renames_to_apply.push((
                path_segs
                    .last()
                    .map(|s| s.to_lowercase())
                    .unwrap_or_default(),
                leaf.clone(),
            ));
            path_renames_to_apply.push((cur.to_lowercase(), leaf.clone()));
        }
    }
    if remove {
        meta["removed_album_paths"] = json!(removed_paths);
    }
    if let Some(meta_obj) = meta.as_object_mut() {
        if !renames_to_apply.is_empty() {
            let entry = meta_obj.entry("album_renames").or_insert_with(|| json!({}));
            if entry.is_object() {
                for (k, v) in &renames_to_apply {
                    entry[k] = json!(v);
                }
            }
        }
        if !path_renames_to_apply.is_empty() {
            let entry = meta_obj
                .entry("album_path_renames")
                .or_insert_with(|| json!({}));
            if entry.is_object() {
                for (k, v) in &path_renames_to_apply {
                    entry[k] = json!(v);
                }
            }
        }
    }
    save_meta(&base, &meta);
    Json(json!({"status": "updated", "affected_items": affected})).into_response()
}

async fn apply_album_rename_inline(
    item: &mut Value,
    cur: &str,
    path_segs: &[String],
    new_leaf: &str,
    pool: &PgPool,
) {
    let mut segs: Vec<String> = cur
        .split('/')
        .filter(|s| !s.is_empty())
        .map(|s| s.to_string())
        .collect();
    let idx = path_segs.len().saturating_sub(1);
    if idx < segs.len() {
        segs[idx] = new_leaf.to_string();
    }
    let new_path = segs.join("/");
    item["suggested_album_path"] = json!(new_path);
    if item
        .get("folder_album_custom_path")
        .and_then(Value::as_str)
        .is_some()
    {
        item["folder_album_custom_path"] = json!(new_path);
    }
    item["suggested_album_segments"] = json!(resolve_album_path(pool, &new_path).await);
}

pub async fn folder_mapping(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    AxumPath(sid): AxumPath<String>,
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
    let _lock = lock_session(&sid).await;
    let (base, mut meta) = match load_session_or_404(&state, &sid).await {
        Ok(v) => v,
        Err(r) => return r,
    };
    let enabled = payload
        .get("enabled")
        .and_then(Value::as_bool)
        .unwrap_or(true);
    let root_mode = payload
        .get("root_mode")
        .and_then(Value::as_str)
        .unwrap_or("use_root")
        .to_string();
    meta["folder_mapping_enabled"] = json!(enabled);
    meta["folder_mapping_root_mode"] = json!(root_mode);
    let ids: Vec<String> = items_of(&meta).keys().cloned().collect();
    for iid in &ids {
        let snapshot = meta.clone();
        let item_ptr = items_of_mut(&mut meta).get_mut(iid).expect("item");
        let custom = item_ptr
            .get("folder_album_custom_path")
            .and_then(Value::as_str)
            .map(|s| s.to_string());
        let removed = item_ptr
            .get("folder_album_removed")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let rel = item_ptr
            .get("relative_path")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let derived = derive_suggested_path(&snapshot, &rel, custom.as_deref(), removed, None);
        match &derived {
            Some(p) => {
                item_ptr["suggested_album_path"] = json!(p);
                item_ptr["suggested_album_segments"] = json!(resolve_album_path(&pool, p).await);
            }
            None => {
                item_ptr["suggested_album_path"] = Value::Null;
                item_ptr["suggested_album_segments"] = Value::Null;
            }
        }
    }
    save_meta(&base, &meta);
    Json(json!({"status": "success", "affected_items": ids.len()})).into_response()
}

// ---------------------------------------------------------------------------
// Near-duplicates (session)
// ---------------------------------------------------------------------------

fn phash_bytes(hexstr: &str) -> Option<[u8; 32]> {
    let s = normalize_phash_str(Some(hexstr))?;
    let mut out = [0u8; 32];
    for i in 0..32 {
        out[i] = u8::from_str_radix(&s[i * 2..i * 2 + 2], 16).ok()?;
    }
    Some(out)
}

fn mirror_mask() -> [u8; 32] {
    let mut mask = [0u8; 32];
    for r in 0..16 {
        for c in 0..16 {
            if c % 2 == 0 {
                let i = r * 16 + c;
                mask[i / 8] |= 1 << (7 - (i % 8));
            }
        }
    }
    mask
}

fn hamming(a: &[u8; 32], b: &[u8; 32]) -> u32 {
    a.iter()
        .zip(b.iter())
        .map(|(x, y)| (x ^ y).count_ones())
        .sum()
}

fn similarity_of(d: u32) -> (f64, &'static str) {
    let sim = ((1.0 - d as f64 / 256.0) * 1000.0).round() / 10.0;
    let conf = if d <= 8 {
        "identical"
    } else if d <= 20 {
        "very_similar"
    } else {
        "similar"
    };
    (sim, conf)
}

#[allow(clippy::type_complexity)]
pub async fn session_near_duplicates(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    AxumPath(sid): AxumPath<String>,
    Query(params): Query<HashMap<String, String>>,
) -> Response {
    if let Err(r) = admin(&state, &headers, &params).await {
        return r;
    }
    let pool = match pool(&state).await {
        Ok(p) => p,
        Err(r) => return r,
    };
    // Snapshot the session meta under its lock, then release the lock before
    // loading the library phash table and running the O(queue x library)
    // comparison in spawn_blocking.
    let meta = {
        let _lock = lock_session(&sid).await;
        match load_session_or_404(&state, &sid).await {
            Ok((_, meta)) => meta,
            Err(r) => return r,
        }
    };
    let (enabled, max_distance) = state.settings.read().await.near_duplicate_settings();
    if !enabled {
        return Json(json!({
            "enabled": enabled,
            "max_distance": max_distance,
            "items": {},
        }))
        .into_response();
    }
    let existing_rows: Vec<(i32, String, Option<String>, Option<String>, Option<i64>, Option<i32>, Option<i32>, Option<f64>, String, Option<String>, Option<i32>, Option<String>)> =
        sqlx::query_as(
            "SELECT m.id, m.filename, m.mime_type, m.file_type::text, m.file_size, m.width, m.height, m.duration, \
                    m.rating::text, m.thumbnail_path, m.parent_id, m.phash \
             FROM blombooru_media m WHERE m.phash IS NOT NULL",
        )
        .fetch_all(&pool)
        .await
        .unwrap_or_default();
    let children_counts: HashMap<i32, i64> = {
        let rows: Vec<(i32, i64)> =
            sqlx::query_as("SELECT parent_id, COUNT(*) FROM blombooru_media WHERE parent_id IS NOT NULL GROUP BY parent_id")
                .fetch_all(&pool)
                .await
                .unwrap_or_default();
        rows.into_iter().collect()
    };
    let maxd = max_distance as u32;
    let items_out = tokio::task::spawn_blocking(move || {
        let mask = mirror_mask();
        let mirror = |b: &[u8; 32]| -> [u8; 32] {
            let mut o = [0u8; 32];
            for i in 0..32 {
                o[i] = b[i] ^ mask[i];
            }
            o
        };
        let phash_by_id: HashMap<i32, [u8; 32]> = existing_rows
            .iter()
            .filter_map(|r| r.11.as_deref().and_then(phash_bytes).map(|b| (r.0, b)))
            .collect();
        let item_entries: Vec<(String, Value)> = items_of(&meta)
            .iter()
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();
        let item_hashes: Vec<Option<[u8; 32]>> = item_entries
            .iter()
            .map(|(_, it)| {
                it.get("phash")
                    .and_then(Value::as_str)
                    .and_then(phash_bytes)
            })
            .collect();
        let mut items_out = json!({});
        for (idx, (iid, _item)) in item_entries.iter().enumerate() {
            let Some(my_hash) = item_hashes[idx] else {
                continue;
            };
            let my_mirror = mirror(&my_hash);
            // Existing media matches.
            let mut existing_matches: Vec<(u32, i32, Value)> = Vec::new();
            for (mid, filename, mime, ftype, fsize, w, h, dur, rating, thumb_path, parent_id, _ph) in
                &existing_rows
            {
                let Some(other) = phash_by_id.get(mid) else {
                    continue;
                };
                let d = hamming(&my_hash, other).min(hamming(&my_mirror, other));
                if d <= maxd {
                    let (sim, conf) = similarity_of(d);
                    existing_matches.push((
                        d,
                        *mid,
                        json!({
                            "media_id": mid,
                            "filename": filename,
                            "file_type": ftype,
                            "mime_type": mime,
                            "file_size": fsize,
                            "width": w,
                            "height": h,
                            "duration": dur,
                            "rating": rating,
                            "thumbnail_url": if thumb_path.is_some() { format!("/api/media/{}/thumbnail", mid) } else { Value::Null.to_string() },
                            "file_url": format!("/api/media/{}/file", mid),
                            "page_url": format!("/media/{}", mid),
                            "parent_id": parent_id,
                            "children_count": children_counts.get(mid).copied().unwrap_or(0),
                            "distance": d,
                            "similarity": sim,
                            "confidence": conf,
                        }),
                    ));
                }
            }
            existing_matches.sort_by(|a, b| a.0.cmp(&b.0).then(a.1.cmp(&b.1)));
            existing_matches.truncate(25);

            // Queue matches.
            let mut queue_matches: Vec<(u32, usize, Value)> = Vec::new();
            for (j, (oid, oitem)) in item_entries.iter().enumerate() {
                if j == idx {
                    continue;
                }
                let Some(other) = item_hashes[j] else {
                    continue;
                };
                let d = hamming(&my_hash, &other).min(hamming(&my_mirror, &other));
                if d <= maxd {
                    let (sim, conf) = similarity_of(d);
                    queue_matches.push((
                        d,
                        j,
                        json!({
                            "item_id": oid,
                            "filename": oitem.get("filename").cloned().unwrap_or(Value::Null),
                            "file_type": oitem.get("file_type").cloned().unwrap_or(Value::Null),
                            "mime_type": oitem.get("mime_type").cloned().unwrap_or(Value::Null),
                            "file_size": oitem.get("file_size").cloned().unwrap_or(Value::Null),
                            "width": oitem.get("width").cloned().unwrap_or(Value::Null),
                            "height": oitem.get("height").cloned().unwrap_or(Value::Null),
                            "duration": oitem.get("duration").cloned().unwrap_or(Value::Null),
                            "distance": d,
                            "similarity": sim,
                            "confidence": conf,
                        }),
                    ));
                }
            }
            queue_matches.sort_by(|a, b| a.0.cmp(&b.0).then(a.1.cmp(&b.1)));
            if !existing_matches.is_empty() || !queue_matches.is_empty() {
                items_out[iid] = json!({
                    "existing": existing_matches.into_iter().map(|(_, _, v)| v).collect::<Vec<_>>(),
                    "queue": queue_matches.into_iter().map(|(_, _, v)| v).collect::<Vec<_>>(),
                });
            }
        }
        items_out
    })
    .await
    .unwrap_or_else(|_| json!({}));
    Json(json!({
        "enabled": enabled,
        "max_distance": max_distance,
        "items": items_out,
    }))
    .into_response()
}

// ---------------------------------------------------------------------------
// Commit
// ---------------------------------------------------------------------------

struct CommitTagLookup {
    by_name: HashMap<String, i32>,
    alias_map: HashMap<String, i32>,
    name_by_id: HashMap<i32, String>,
    rating_by_id: HashMap<i32, Option<String>>,
    rules: Vec<PreviewImplicationRule>,
}

impl CommitTagLookup {
    fn from_catalog(catalog: &TagCatalog) -> Self {
        CommitTagLookup {
            by_name: catalog
                .rows
                .iter()
                .map(|(id, name, _, _)| (name.trim().to_lowercase(), *id))
                .collect(),
            alias_map: catalog.alias_map.clone(),
            name_by_id: catalog.name_by_id.clone(),
            rating_by_id: catalog
                .rows
                .iter()
                .map(|(id, _, _, rating)| (*id, rating.clone()))
                .collect(),
            rules: catalog.rules.clone(),
        }
    }
}

async fn resolve_commit_tags(
    pool: &PgPool,
    item_tags: &[Value],
    expand: bool,
    lookup: &mut CommitTagLookup,
) -> (Vec<(i32, bool, Value)>, Vec<i32>) {
    // Returns (linked (tag_id, implied, implied_by), newly_added_ids).
    let mut linked: Vec<(i32, bool, Value)> = Vec::new();
    let mut linked_ids: HashSet<i32> = HashSet::new();
    // Raw staged `implied_by` groups per tag id, resolved to ids only
    // after every candidate (including newly created tags) exists, so
    // trigger names created later in the list still resolve.
    let mut pre_raw: HashMap<i32, Vec<Value>> = HashMap::new();
    let resolve_name = |name: &str,
                        by_name: &HashMap<String, i32>,
                        alias_map: &HashMap<String, i32>|
     -> Option<i32> {
        let n = name.trim().to_lowercase();
        by_name
            .get(&n)
            .copied()
            .or_else(|| alias_map.get(&n).copied())
    };
    // Create every unknown tag of this item in one round trip (previously
    // INSERT + SELECT per tag).
    {
        let mut new_names: Vec<String> = Vec::new();
        let mut new_categories: Vec<String> = Vec::new();
        let mut new_ratings: Vec<Option<String>> = Vec::new();
        let mut seen_new: HashSet<String> = HashSet::new();
        for t in item_tags {
            let name = t.get("name").and_then(Value::as_str).unwrap_or("");
            let n = name.trim().to_lowercase();
            if n.is_empty() || !seen_new.insert(n.clone()) {
                continue;
            }
            if resolve_name(&n, &lookup.by_name, &lookup.alias_map).is_some() {
                continue;
            }
            let cat = t
                .get("category")
                .and_then(Value::as_str)
                .filter(|c| ["general", "artist", "character", "copyright", "meta"].contains(c))
                .unwrap_or("general")
                .to_string();
            let rating = match t.get("rating").and_then(Value::as_str) {
                Some("safe") => Some("safe".to_string()),
                Some("questionable") => Some("questionable".to_string()),
                Some("explicit") => Some("explicit".to_string()),
                _ => None,
            };
            new_names.push(n);
            new_categories.push(cat);
            new_ratings.push(rating);
        }
        if !new_names.is_empty() {
            let _ = sqlx::query(
                "INSERT INTO blombooru_tags (name, category, rating, post_count) \
                 SELECT u.name, u.category::tagcategoryenum, u.rating::ratingenum, 0 \
                 FROM UNNEST($1::text[], $2::text[], $3::text[]) AS u(name, category, rating) \
                 ON CONFLICT (name) DO NOTHING",
            )
            .bind(&new_names)
            .bind(&new_categories)
            .bind(&new_ratings)
            .execute(pool)
            .await;
            let rows: Vec<(i32, String, Option<String>)> = sqlx::query_as(
                "SELECT id, name, rating::text FROM blombooru_tags WHERE name = ANY($1)",
            )
            .bind(&new_names)
            .fetch_all(pool)
            .await
            .unwrap_or_default();
            for (id, name, rating) in rows {
                let n = name.trim().to_lowercase();
                lookup.by_name.insert(n.clone(), id);
                lookup.name_by_id.entry(id).or_insert(n);
                lookup.rating_by_id.entry(id).or_insert(rating);
            }
        }
    }
    for t in item_tags {
        let name = t.get("name").and_then(Value::as_str).unwrap_or("");
        let n = name.trim().to_lowercase();
        if n.is_empty() {
            continue;
        }
        let tid_opt = resolve_name(&n, &lookup.by_name, &lookup.alias_map);
        if let Some(tid) = tid_opt {
            lookup.by_name.insert(n.clone(), tid);
            lookup.name_by_id.entry(tid).or_insert_with(|| n.clone());
            let is_imp = t.get("implied").and_then(Value::as_bool) == Some(true);
            if is_imp {
                let entry = pre_raw.entry(tid).or_default();
                if let Some(groups) = t.get("implied_by").and_then(Value::as_array) {
                    for grp in groups {
                        entry.push(grp.clone());
                    }
                }
            }
            if linked_ids.insert(tid) {
                linked.push((tid, false, Value::Null));
            }
        }
    }
    // Resolve staged pre-implied groups now that all candidate tags
    // (including newly created ones) are known by name.
    let pre_implied: HashMap<i32, Vec<Value>> = pre_raw
        .iter()
        .map(|(tid, groups)| {
            (
                *tid,
                resolve_groups_names_to_ids(
                    Value::Array(groups.clone()),
                    &lookup.by_name,
                    &lookup.alias_map,
                ),
            )
        })
        .collect();
    let candidate_ids: Vec<i32> = linked.iter().map(|e| e.0).collect();
    let candidate_set: HashSet<i32> = candidate_ids.iter().copied().collect();
    let pre_set: HashSet<i32> = pre_implied.keys().copied().collect();
    let explicit_ids: HashSet<i32> = candidate_set
        .iter()
        .copied()
        .filter(|id| !pre_set.contains(id))
        .collect();

    // Commit-time expansion (upstream `get_or_create_tags_with_implications`
    // with `expand=not tags_reviewed`): phase 1 expands from the explicit
    // tags only; phase 2 (only when staged pre-implied tags exist) expands
    // from explicit + phase-1 + pre-implied tags with the pre-implied
    // names as seed triggers, so chains starting at a pre-implied tag are
    // picked up while purely explicit chains are not double-attributed.
    // Pattern-only and target+pattern rules are evaluated by name as well
    // as by id, so newly proposed tags (created above) trigger them
    // exactly like preview does — no reliance on preview carry-over.
    let mut expansion_groups: HashMap<i32, Vec<Vec<String>>> = HashMap::new();
    let mut expansion_order: Vec<i32> = Vec::new();
    let mut newly_added: Vec<i32> = Vec::new();
    if expand && !candidate_ids.is_empty() {
        let rules = lookup.rules.clone();
        let empty_names: HashSet<String> = HashSet::new();
        let merge_additions = |additions: Vec<(i32, Vec<Vec<String>>)>,
                               expansion_groups: &mut HashMap<i32, Vec<Vec<String>>>,
                               expansion_order: &mut Vec<i32>| {
            for (iid, groups) in additions {
                if !expansion_groups.contains_key(&iid) {
                    expansion_order.push(iid);
                }
                let entry = expansion_groups.entry(iid).or_default();
                for g in groups {
                    if !entry.contains(&g) {
                        entry.push(g);
                    }
                }
            }
        };
        let phase1 = expand_implications_with_sources(
            &explicit_ids,
            &empty_names,
            None,
            &rules,
            &lookup.name_by_id,
        );
        merge_additions(phase1, &mut expansion_groups, &mut expansion_order);
        if !pre_set.is_empty() {
            let mut phase2_initial: HashSet<i32> = candidate_set.clone();
            for id in &expansion_order {
                phase2_initial.insert(*id);
            }
            let seed_names: HashSet<String> = pre_set
                .iter()
                .filter_map(|id| lookup.name_by_id.get(id).map(|n| n.trim().to_lowercase()))
                .collect();
            let phase2 = expand_implications_with_sources(
                &phase2_initial,
                &empty_names,
                Some(&seed_names),
                &rules,
                &lookup.name_by_id,
            );
            merge_additions(phase2, &mut expansion_groups, &mut expansion_order);
        }
        for iid in &expansion_order {
            if !candidate_set.contains(iid) && !newly_added.contains(iid) {
                newly_added.push(*iid);
            }
        }
    }

    // Convert name trigger groups from expansion to id groups.
    let expansion_id_groups: HashMap<i32, Vec<Value>> = expansion_groups
        .iter()
        .map(|(iid, groups)| {
            (
                *iid,
                resolve_groups_names_to_ids(json!(groups), &lookup.by_name, &lookup.alias_map),
            )
        })
        .collect();

    // Build linked rows: candidates keep first-occurrence order,
    // pre-implied candidates merge staged + expansion attributions,
    // expansion-only tags append in discovery order.
    let mut out_linked: Vec<(i32, bool, Value)> = Vec::new();
    for tid in &candidate_ids {
        if let Some(groups) = pre_implied.get(tid) {
            let mut merged: Vec<Value> = groups.clone();
            if let Some(extra) = expansion_id_groups.get(tid) {
                for g in extra {
                    if !merged.contains(g) {
                        merged.push(g.clone());
                    }
                }
            }
            out_linked.push((*tid, true, json!(merged)));
        } else {
            out_linked.push((*tid, false, Value::Null));
        }
    }
    for iid in &newly_added {
        let mut merged: Vec<Value> = Vec::new();
        if let Some(groups) = pre_implied.get(iid) {
            merged.extend(groups.iter().cloned());
        }
        if let Some(extra) = expansion_id_groups.get(iid) {
            for g in extra {
                if !merged.contains(g) {
                    merged.push(g.clone());
                }
            }
        }
        out_linked.push((*iid, true, json!(merged)));
    }
    (out_linked, newly_added)
}

fn resolve_groups_names_to_ids(
    groups: Value,
    by_name: &HashMap<String, i32>,
    alias_map: &HashMap<String, i32>,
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
            let tid = if let Some(n) = item.as_i64() {
                Some(n as i32)
            } else if let Some(s) = item.as_str() {
                let norm = s.trim().to_lowercase();
                by_name
                    .get(&norm)
                    .copied()
                    .or_else(|| alias_map.get(&norm).copied())
                    .or_else(|| {
                        if norm.chars().all(|c| c.is_ascii_digit()) && !norm.is_empty() {
                            norm.parse::<i32>().ok()
                        } else {
                            None
                        }
                    })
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

pub async fn session_commit(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    AxumPath(sid): AxumPath<String>,
    Query(params): Query<HashMap<String, String>>,
) -> Response {
    if let Err(r) = admin(&state, &headers, &params).await {
        return r;
    }
    let pool = match pool(&state).await {
        Ok(p) => p,
        Err(r) => return r,
    };
    let _lock = lock_session(&sid).await;
    let (base, meta) = match load_session_or_404(&state, &sid).await {
        Ok(v) => v,
        Err(r) => return r,
    };
    let items_snapshot: Vec<Value> = items_of(&meta).values().cloned().collect();
    if items_snapshot.is_empty() {
        return err(
            StatusCode::BAD_REQUEST,
            "No items to commit in this session",
        );
    }
    let sdir = session_dir(&base, &sid);
    let original_dir = base.join("media/original");
    let thumb_dir = base.join("media/thumbnails");
    let _ = tokio::fs::create_dir_all(&original_dir).await;
    let _ = tokio::fs::create_dir_all(&thumb_dir).await;

    // Pre-scan duplicates.
    let hash_to_existing: HashMap<String, (i32, String)> =
        sqlx::query_as::<_, (String, i32, String)>(
            "SELECT hash, id, filename FROM blombooru_media WHERE hash IS NOT NULL",
        )
        .fetch_all(&pool)
        .await
        .unwrap_or_default()
        .into_iter()
        .map(|(h, id, f)| (h, (id, f)))
        .collect();
    let is_dup = |item: &Value| -> Option<(Option<i32>, String)> {
        let hash = item.get("hash").and_then(Value::as_str).unwrap_or("");
        let clean = clean_basename(
            item.get("filename")
                .and_then(Value::as_str)
                .unwrap_or("file"),
        );
        if item.get("is_duplicate").and_then(Value::as_bool) == Some(true) {
            let existing_name = hash_to_existing
                .get(hash)
                .map(|(_, f)| f.clone())
                .or_else(|| {
                    item.get("duplicate_of")
                        .and_then(Value::as_str)
                        .map(|s| s.to_string())
                })
                .unwrap_or_else(|| clean.clone());
            let existing_id = hash_to_existing.get(hash).map(|(id, _)| *id);
            return Some((existing_id, format!("Duplicate of {}", existing_name)));
        }
        if let Some((id, fname)) = hash_to_existing.get(hash) {
            return Some((Some(*id), format!("Duplicate of {}", fname)));
        }
        None
    };

    // Create pending (new) tags from non-duplicate items; last item wins
    // for category/rating (upstream commit step 3).
    {
        let mut pending_new: HashMap<String, (String, Option<String>)> = HashMap::new();
        for item in &items_snapshot {
            if is_dup(item).is_some() {
                continue;
            }
            if let Some(tags) = item.get("tags").and_then(Value::as_array) {
                for t in tags {
                    if t.get("is_new").and_then(Value::as_bool) == Some(true) {
                        let name = t
                            .get("name")
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .trim()
                            .to_lowercase();
                        if !name.is_empty() {
                            let rating = match t.get("rating").and_then(Value::as_str) {
                                Some("safe") => Some("safe".to_string()),
                                Some("questionable") => Some("questionable".to_string()),
                                Some("explicit") => Some("explicit".to_string()),
                                _ => None,
                            };
                            pending_new.insert(
                                name,
                                (
                                    t.get("category")
                                        .and_then(Value::as_str)
                                        .unwrap_or("general")
                                        .to_string(),
                                    rating,
                                ),
                            );
                        }
                    }
                }
            }
        }
        if !pending_new.is_empty() {
            let mut names: Vec<String> = Vec::with_capacity(pending_new.len());
            let mut categories: Vec<String> = Vec::with_capacity(pending_new.len());
            let mut ratings: Vec<Option<String>> = Vec::with_capacity(pending_new.len());
            for (name, (category, rating)) in pending_new {
                names.push(name);
                categories.push(
                    if ["general", "artist", "character", "copyright", "meta"]
                        .contains(&category.as_str())
                    {
                        category
                    } else {
                        "general".to_string()
                    },
                );
                ratings.push(rating);
            }
            let _ = sqlx::query(
                "INSERT INTO blombooru_tags (name, category, rating, post_count) \
                 SELECT u.name, u.category::tagcategoryenum, u.rating::ratingenum, 0 \
                 FROM UNNEST($1::text[], $2::text[], $3::text[]) AS u(name, category, rating) \
                 ON CONFLICT (name) DO NOTHING",
            )
            .bind(&names)
            .bind(&categories)
            .bind(&ratings)
            .execute(&pool)
            .await;
        }
    }

    // Load tag/alias/rule lookup once per commit (after pending new tags
    // above exist in the DB) and share it across all items; new tags created
    // while resolving items are added locally so later items skip re-queries.
    invalidate_tag_catalog();
    let catalog = tag_catalog(&pool).await;
    let mut commit_tags = CommitTagLookup::from_catalog(&catalog);

    let mut results: Vec<Value> = Vec::new();
    let mut created_media_by_item: HashMap<String, i32> = HashMap::new();
    let mut touched_tags: HashSet<i32> = HashSet::new();
    let mut touched_albums: HashSet<i32> = HashSet::new();
    let (mut total_created, mut total_duplicates, mut total_failed) = (0i64, 0i64, 0i64);

    for item in &items_snapshot {
        let item_id = item
            .get("item_id")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let clean_filename = clean_basename(
            item.get("filename")
                .and_then(Value::as_str)
                .unwrap_or("file"),
        );
        let is_untracked = item.get("is_untracked").and_then(Value::as_bool) == Some(true);
        let src_path: PathBuf = if is_untracked {
            PathBuf::from(
                item.get("source_path")
                    .and_then(Value::as_str)
                    .unwrap_or(""),
            )
        } else {
            match item.get("staged_filename").and_then(Value::as_str) {
                Some(sn) => sdir.join("raw").join(sn),
                None => {
                    total_failed += 1;
                    results.push(json!({"item_id": item_id, "filename": clean_filename, "media_id": Value::Null, "status": "failed", "error": "Staged file not found"}));
                    continue;
                }
            }
        };
        if !src_path.is_file() {
            total_failed += 1;
            results.push(json!({
                "item_id": item_id, "filename": clean_filename, "media_id": Value::Null,
                "status": "failed",
                "error": if is_untracked { "Source file not found" } else { "Staged file not found" },
            }));
            continue;
        }
        if let Some((existing_id, message)) = is_dup(item) {
            total_duplicates += 1;
            results.push(json!({
                "item_id": item_id, "filename": clean_filename,
                "media_id": existing_id, "status": "duplicate", "error": message,
            }));
            continue;
        }

        // Place the file.
        let dest_path: PathBuf = if is_untracked {
            src_path.clone()
        } else {
            let unique = media_helpers::get_unique_filename(&original_dir, &clean_filename);
            let dest = original_dir.join(&unique);
            match tokio::fs::rename(&src_path, &dest).await {
                Ok(()) => dest,
                Err(_) => {
                    total_failed += 1;
                    results.push(json!({"item_id": item_id, "filename": clean_filename, "media_id": Value::Null, "status": "failed", "error": "Failed to move staged file"}));
                    continue;
                }
            }
        };
        let stored_filename = dest_path
            .file_name()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_else(|| clean_filename.clone());
        let rel_path = dest_path
            .strip_prefix(&base)
            .map(|p| p.to_string_lossy().replace('\\', "/"))
            .unwrap_or_else(|_| format!("media/original/{}", stored_filename));

        // Transcode if needed.
        let mut transcoded_rel: Option<String> = None;
        if transcode_required(&dest_path).await == Some(true) {
            let ext = transcode_target_ext(&dest_path);
            let actual_rel = dest_path
                .strip_prefix(&original_dir)
                .map(|p| p.to_string_lossy().replace('\\', "/"))
                .unwrap_or_else(|_| stored_filename.clone());
            let dest_rel = format!("media/transcoded/{}{}", actual_rel, ext);
            let dest = base.join(&dest_rel);
            let is_image = item.get("file_type").and_then(Value::as_str) != Some("video");
            if run_ffmpeg_transcode(&dest_path, &dest, is_image).await {
                transcoded_rel = Some(dest_rel);
            }
        }

        // Thumbnail: reuse the WebP generated at staging time when nothing
        // was transcoded. Previously probe_image/probe_video ran again here,
        // re-decoding the full original (for JPEG XL: a second ffprobe +
        // ffmpeg pass per file), which dominated commit time.
        let thumb_src = transcoded_rel
            .as_ref()
            .map(|r| base.join(r.replace('\\', "/")))
            .filter(|p| p.is_file())
            .unwrap_or_else(|| dest_path.clone());
        let stem = Path::new(&stored_filename)
            .file_stem()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_else(|| "thumb".into());
        let thumb_name = format!("{}.webp", stem);
        let thumb_path = thumb_dir.join(&thumb_name);
        let file_type_str = item
            .get("file_type")
            .and_then(Value::as_str)
            .unwrap_or("image");
        let staged_thumb = sdir.join("thumbs").join(format!("{}.webp", item_id));
        let thumb_ok = if transcoded_rel.is_none() && staged_thumb.is_file() {
            tokio::fs::copy(&staged_thumb, &thumb_path).await.is_ok()
        } else if file_type_str == "video" {
            probe_video(&thumb_src, &thumb_path).await.3
        } else {
            let (sp, tp) = (thumb_src.clone(), thumb_path.clone());
            tokio::task::spawn_blocking(move || probe_image(&sp, &tp))
                .await
                .map(|(_, _, ok)| ok)
                .unwrap_or(false)
        };
        let thumbnail_rel = if thumb_ok {
            Some(format!("media/thumbnails/{}", thumb_name))
        } else {
            let _ = tokio::fs::remove_file(&thumb_path).await;
            None
        };

        // Suggested album -> ensure path, add leaf id.
        let mut album_ids: Vec<i32> = item
            .get("album_ids")
            .and_then(Value::as_array)
            .map(|a| {
                a.iter()
                    .filter_map(Value::as_i64)
                    .map(|v| v as i32)
                    .collect()
            })
            .unwrap_or_default();
        if let Some(sp) = item.get("suggested_album_path").and_then(Value::as_str) {
            if !sp.is_empty() {
                if let Some(leaf) = ensure_album_path(&pool, sp).await {
                    if !album_ids.contains(&leaf) {
                        album_ids.push(leaf);
                    }
                }
            }
        }

        let rating = crate::search::normalize_rating(
            item.get("rating").and_then(Value::as_str).unwrap_or(""),
        )
        .unwrap_or("safe");
        // Stored custom_date was already resolved at staging time
        // (explicit picks unbounded, automatic picks bounded there);
        // deserialize it with the explicit parser so vintage explicit
        // dates survive the round trip.
        let custom_date: Option<DateTime<Utc>> = item
            .get("custom_date")
            .and_then(Value::as_str)
            .and_then(parse_explicit_ts);
        let empty_to_none = |v: &Value| -> Option<String> {
            v.as_str().filter(|s| !s.is_empty()).map(|s| s.to_string())
        };
        let media_id: i32 = match sqlx::query_scalar(
            "INSERT INTO blombooru_media \
             (filename, path, transcoded_path, thumbnail_path, hash, phash, file_type, mime_type, file_size, width, height, duration, \
              rating, source, description, description_enlarged, custom_date, is_shared, share_uuid, share_ai_metadata, share_language, uploaded_at) \
             VALUES ($1,$2,$3,$4,$5,$6,$7::filetypeenum,$8,$9,$10,$11,$12,$13::ratingenum,$14,$15,$16,$17,$18,$19,$20,$21,$22) RETURNING id",
        )
        .bind(&stored_filename)
        .bind(&rel_path)
        .bind(&transcoded_rel)
        .bind(&thumbnail_rel)
        .bind(item.get("hash").and_then(Value::as_str).unwrap_or(""))
        .bind(normalize_phash_str(item.get("phash").and_then(Value::as_str)))
        .bind(if ["image", "video", "gif"].contains(&file_type_str) { file_type_str } else { "image" })
        .bind(item.get("mime_type").and_then(Value::as_str))
        .bind(item.get("file_size").and_then(Value::as_i64).unwrap_or(0))
        .bind(item.get("width").and_then(Value::as_i64).map(|v| v as i32))
        .bind(item.get("height").and_then(Value::as_i64).map(|v| v as i32))
        .bind(item.get("duration").and_then(Value::as_f64))
        .bind(rating)
        .bind(item.get("source").and_then(empty_to_none))
        .bind(item.get("description").and_then(empty_to_none))
        .bind(item.get("description_enlarged").and_then(Value::as_bool).unwrap_or(false))
        .bind(custom_date)
        .bind(item.get("is_shared").and_then(Value::as_bool).unwrap_or(false))
        .bind(item.get("share_uuid").and_then(Value::as_str))
        .bind(item.get("share_ai_metadata").and_then(Value::as_bool).unwrap_or(false))
        .bind(item.get("share_language").and_then(Value::as_str))
        .bind(custom_date.unwrap_or_else(Utc::now))
        .fetch_one(&pool)
        .await
        {
            Ok(id) => id,
            Err(e) => {
                total_failed += 1;
                results.push(json!({"item_id": item_id, "filename": clean_filename, "media_id": Value::Null, "status": "failed", "error": e.to_string()}));
                continue;
            }
        };
        created_media_by_item.insert(item_id.clone(), media_id);

        // Tags.
        let item_tags = item
            .get("tags")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let expand = item.get("tags_reviewed").and_then(Value::as_bool) != Some(true);
        let (linked, newly_added) =
            resolve_commit_tags(&pool, &item_tags, expand, &mut commit_tags).await;
        if !linked.is_empty() {
            let tag_ids: Vec<i32> = linked.iter().map(|(t, _, _)| *t).collect();
            let implied: Vec<bool> = linked.iter().map(|(_, imp, _)| *imp).collect();
            let implied_by: Vec<Option<String>> = linked
                .iter()
                .map(|(_, _, by)| {
                    if by.is_null() {
                        None
                    } else {
                        Some(by.to_string())
                    }
                })
                .collect();
            let _ = sqlx::query(
                "INSERT INTO blombooru_media_tags (media_id, tag_id, implied, implied_by) \
                 SELECT $1, tid, imp, CASE WHEN by IS NULL THEN NULL ELSE by::jsonb END \
                 FROM UNNEST($2::int[], $3::bool[], $4::text[]) AS v(tid, imp, by) \
                 ON CONFLICT DO NOTHING",
            )
            .bind(media_id)
            .bind(&tag_ids)
            .bind(&implied)
            .bind(&implied_by)
            .execute(&pool)
            .await;
            touched_tags.extend(tag_ids);
        }
        if !newly_added.is_empty() {
            // Ratings come from the shared tag catalog (new tags were just
            // loaded into it), not one query per tag.
            let ratings: Vec<Option<String>> = newly_added
                .iter()
                .map(|tid| commit_tags.rating_by_id.get(tid).cloned().flatten())
                .collect();
            let bumped = escalate(rating, &ratings);
            if bumped != rating {
                let _ =
                    sqlx::query("UPDATE blombooru_media SET rating = $1::ratingenum WHERE id = $2")
                        .bind(&bumped)
                        .bind(media_id)
                        .execute(&pool)
                        .await;
            }
        }

        // Albums: one membership insert for all albums (stale ids are
        // filtered, matching the old per-row FK failures being ignored).
        if !album_ids.is_empty() {
            let existing: Vec<i32> =
                sqlx::query_scalar("SELECT id FROM blombooru_albums WHERE id = ANY($1)")
                    .bind(&album_ids)
                    .fetch_all(&pool)
                    .await
                    .unwrap_or_default();
            if !existing.is_empty() {
                let _ = sqlx::query(
                    "INSERT INTO blombooru_album_media (album_id, media_id) \
                     SELECT v.aid, $2 FROM UNNEST($1::int[]) AS v(aid) \
                     ON CONFLICT DO NOTHING",
                )
                .bind(&existing)
                .bind(media_id)
                .execute(&pool)
                .await;
                touched_albums.extend(existing);
            }
        }

        // Relations to existing media (last update per row wins, as before).
        let mut parent_updates: HashMap<i32, i32> = HashMap::new();
        if let Some(pmid) = item.get("parent_media_id").and_then(Value::as_i64) {
            parent_updates.insert(media_id, pmid as i32);
        }
        if let Some(children) = item.get("child_media_ids").and_then(Value::as_array) {
            for c in children.iter().filter_map(Value::as_i64) {
                parent_updates.insert(c as i32, media_id);
            }
        }
        if !parent_updates.is_empty() {
            let parents: Vec<i32> = parent_updates.values().copied().collect();
            let children_ids: Vec<i32> = parent_updates.keys().copied().collect();
            let _ = sqlx::query(
                "UPDATE blombooru_media m SET parent_id = v.parent \
                 FROM UNNEST($1::int[], $2::int[]) AS v(parent, child) WHERE m.id = v.child",
            )
            .bind(&parents)
            .bind(&children_ids)
            .execute(&pool)
            .await;
        }

        total_created += 1;
        results.push(json!({
            "item_id": item_id, "filename": clean_filename,
            "media_id": media_id, "status": "created", "error": Value::Null,
        }));
    }

    // Queue-internal relations, in one statement.
    let mut queued_parent_updates: HashMap<i32, i32> = HashMap::new();
    for item in &items_snapshot {
        let item_id = item.get("item_id").and_then(Value::as_str).unwrap_or("");
        let Some(my_id) = created_media_by_item.get(item_id).copied() else {
            continue;
        };
        if let Some(pid_item) = item.get("parent_item_id").and_then(Value::as_str) {
            if let Some(parent_media) = created_media_by_item.get(pid_item).copied() {
                queued_parent_updates.insert(my_id, parent_media);
            }
        }
    }
    if !queued_parent_updates.is_empty() {
        let parents: Vec<i32> = queued_parent_updates.values().copied().collect();
        let children_ids: Vec<i32> = queued_parent_updates.keys().copied().collect();
        let _ = sqlx::query(
            "UPDATE blombooru_media m SET parent_id = v.parent \
             FROM UNNEST($1::int[], $2::int[]) AS v(parent, child) WHERE m.id = v.child",
        )
        .bind(&parents)
        .bind(&children_ids)
        .execute(&pool)
        .await;
    }

    // The session dir is gone, so the session lock no longer protects
    // anything: release it before the catalog/album maintenance below.
    let _ = std::fs::remove_dir_all(&sdir);
    drop(_lock);
    let touched: Vec<i32> = touched_tags.into_iter().collect();
    recount_tags(&pool, &touched).await;
    let touched_albums: Vec<i32> = touched_albums.into_iter().collect();
    crate::tag_album_write::recalculate_album_metrics_for(&pool, &touched_albums).await;
    if !touched_albums.is_empty() {
        let _ = sqlx::query("UPDATE blombooru_albums SET last_modified = now() WHERE id = ANY($1)")
            .bind(&touched_albums)
            .execute(&pool)
            .await;
    }
    invalidate_all(&state).await;

    Json(json!({
        "results": results,
        "total_created": total_created,
        "total_duplicates": total_duplicates,
        "total_failed": total_failed,
    }))
    .into_response()
}

// ---------------------------------------------------------------------------
// Chunked uploads (media-chunks / archive-chunks)
// ---------------------------------------------------------------------------

fn bare_filename_ok(name: &str) -> bool {
    !name.is_empty()
        && name != "."
        && name != ".."
        && !name.contains('/')
        && !name.contains('\\')
        && !name.contains('\0')
        && Path::new(name)
            .file_name()
            .map(|f| f.to_string_lossy() == name)
            .unwrap_or(false)
}

async fn chunk_upload_handler(
    state: &Arc<AppState>,
    headers: &HeaderMap,
    params: &HashMap<String, String>,
    mut multipart: Multipart,
    archive: bool,
) -> Response {
    if let Err(r) = admin(state, headers, params).await {
        return r;
    }
    let base = state.settings.read().await.base_dir.clone();
    let root = chunk_root(&base, archive);
    let _ = tokio::fs::create_dir_all(&root).await;
    // Stream the file part to a staging file first: `upload_id`,
    // `chunk_index` and `filename` may arrive in later multipart fields,
    // so the final chunk path is only known once the whole body has been
    // read. The staging file lives in the chunk root, keeping the final
    // rename on one filesystem. The per-chunk cap is enforced while
    // streaming, so an oversized chunk is never fully buffered in RAM.
    let staging_path = root.join(format!(".staging-{}", new_session_id()));
    let mut staging: Option<PathBuf> = None;
    let mut upload_id_in: Option<String> = None;
    let (mut chunk_index_s, mut total_chunks_s, mut filename) =
        (String::new(), String::new(), String::new());
    while let Ok(Some(field)) = multipart.next_field().await {
        let field_name = field.name().map(|s| s.to_string());
        match field_name.as_deref() {
            Some("file") => {
                filename = field.file_name().map(|s| s.to_string()).unwrap_or_default();
                let mut out = match tokio::fs::File::create(&staging_path).await {
                    Ok(f) => f,
                    Err(_) => {
                        return err(StatusCode::INTERNAL_SERVER_ERROR, "Failed to store chunk")
                    }
                };
                match stream_field_to_file(field, &mut out, MAX_CHUNK_BYTES).await {
                    Ok(_) => staging = Some(staging_path.clone()),
                    Err(PartStreamError::TooLarge) => {
                        let _ = tokio::fs::remove_file(&staging_path).await;
                        return err(StatusCode::BAD_REQUEST, "Chunk too large (max 99MB)");
                    }
                    Err(PartStreamError::Read(e)) => {
                        let _ = tokio::fs::remove_file(&staging_path).await;
                        return err(StatusCode::BAD_REQUEST, &e);
                    }
                    Err(PartStreamError::Write(_)) => {
                        let _ = tokio::fs::remove_file(&staging_path).await;
                        return err(StatusCode::INTERNAL_SERVER_ERROR, "Failed to store chunk");
                    }
                }
            }
            Some("upload_id") => {
                upload_id_in = field.text().await.ok().filter(|s| !s.is_empty());
            }
            Some("chunk_index") => {
                chunk_index_s = field.text().await.unwrap_or_default();
            }
            Some("total_chunks") => {
                total_chunks_s = field.text().await.unwrap_or_default();
            }
            Some("filename") => {
                if let Ok(t) = field.text().await {
                    if !t.is_empty() {
                        filename = t;
                    }
                }
            }
            _ => {}
        }
    }
    let Some(staging) = staging else {
        return err(StatusCode::BAD_REQUEST, "file is required");
    };
    let chunk_index: i64 = chunk_index_s.trim().parse().unwrap_or(-1);
    let total_chunks: i64 = total_chunks_s.trim().parse().unwrap_or(0);
    if !(1..=MAX_TOTAL_CHUNKS).contains(&total_chunks)
        || chunk_index < 0
        || chunk_index >= total_chunks
    {
        let _ = tokio::fs::remove_file(&staging).await;
        return err(StatusCode::BAD_REQUEST, "Invalid chunk_index");
    }
    if !bare_filename_ok(&filename) {
        let _ = tokio::fs::remove_file(&staging).await;
        return err(StatusCode::BAD_REQUEST, "Invalid filename");
    }
    if archive {
        let lower = filename.to_lowercase();
        if !(lower.ends_with(".zip") || lower.ends_with(".tar.gz") || lower.ends_with(".tgz")) {
            let _ = tokio::fs::remove_file(&staging).await;
            return err(StatusCode::BAD_REQUEST, "Unsupported archive format");
        }
    }
    let upload_id: String = if chunk_index == 0 && upload_id_in.is_none() {
        new_session_id()
    } else {
        match upload_id_in {
            Some(id) if valid_chunk_id(&id) => id,
            _ => {
                let _ = tokio::fs::remove_file(&staging).await;
                return err(StatusCode::BAD_REQUEST, "Invalid or missing upload_id");
            }
        }
    };
    let dir = root.join(&upload_id);
    let _ = tokio::fs::create_dir_all(&dir).await;
    if chunk_index == 0 {
        let meta = json!({"filename": filename, "total_chunks": total_chunks});
        if let Ok(text) = serde_json::to_string_pretty(&meta) {
            let _ = tokio::fs::write(dir.join("meta.json"), text).await;
        }
    }
    let chunk_path = dir.join(format!("chunk_{}", chunk_index));
    if tokio::fs::rename(&staging, &chunk_path).await.is_err() {
        let _ = tokio::fs::remove_file(&staging).await;
        return err(StatusCode::INTERNAL_SERVER_ERROR, "Failed to store chunk");
    }
    Json(json!({
        "upload_id": upload_id,
        "received": chunk_index,
        "total": total_chunks,
    }))
    .into_response()
}

pub async fn media_chunk_upload(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Query(params): Query<HashMap<String, String>>,
    multipart: Multipart,
) -> Response {
    chunk_upload_handler(&state, &headers, &params, multipart, false).await
}

pub async fn archive_chunk_upload(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Query(params): Query<HashMap<String, String>>,
    multipart: Multipart,
) -> Response {
    chunk_upload_handler(&state, &headers, &params, multipart, true).await
}

pub(crate) fn read_chunk_meta(dir: &Path) -> Result<(String, i64), String> {
    let meta_path = dir.join("meta.json");
    if !meta_path.is_file() {
        return Err("Missing upload metadata".into());
    }
    let text =
        std::fs::read_to_string(&meta_path).map_err(|_| "Missing upload metadata".to_string())?;
    let v: Value =
        serde_json::from_str(&text).map_err(|_| "Invalid upload metadata".to_string())?;
    let filename = v
        .get("filename")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let total = v.get("total_chunks").and_then(Value::as_i64).unwrap_or(0);
    if filename.is_empty() || !(1..=MAX_TOTAL_CHUNKS).contains(&total) {
        return Err("Invalid upload metadata".into());
    }
    Ok((filename, total))
}

pub(crate) fn assemble_chunks<W: Write>(dir: &Path, total: i64, out: &mut W) -> Result<(), String> {
    if !(1..=MAX_TOTAL_CHUNKS).contains(&total) {
        return Err("Invalid chunk count".into());
    }
    // Cumulative assembled-size cap, checked from chunk sizes before any
    // bytes are copied.
    let mut assembled: u64 = 0;
    for i in 0..total {
        let p = dir.join(format!("chunk_{}", i));
        if !p.is_file() {
            return Err(format!("Missing chunk {}", i));
        }
        let len = std::fs::metadata(&p).map_err(|e| e.to_string())?.len();
        assembled = assembled
            .checked_add(len)
            .ok_or_else(|| "Assembled upload too large".to_string())?;
        if assembled > MAX_ASSEMBLED_BYTES {
            return Err("Assembled upload too large".into());
        }
    }
    for i in 0..total {
        let p = dir.join(format!("chunk_{}", i));
        let mut f = std::fs::File::open(&p).map_err(|e| e.to_string())?;
        std::io::copy(&mut f, out).map_err(|e| e.to_string())?;
    }
    Ok(())
}

/// Write-through wrapper that hashes bytes as they are written, so chunk
/// assembly and the dedupe hash share one pass over the data.
struct Md5Writer<W: Write> {
    inner: W,
    hasher: md5::Md5,
}

impl<W: Write> Md5Writer<W> {
    fn new(inner: W) -> Self {
        use md5::Digest as _;
        Self {
            inner,
            hasher: md5::Md5::new(),
        }
    }

    fn finish(self) -> (W, String) {
        use md5::Digest as _;
        (self.inner, hex::encode(self.hasher.finalize()))
    }
}

impl<W: Write> Write for Md5Writer<W> {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        use md5::Digest as _;
        let n = self.inner.write(buf)?;
        self.hasher.update(&buf[..n]);
        Ok(n)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.inner.flush()
    }
}

/// Assemble chunks into `out_path`, returning the MD5 of the written bytes
/// from the same pass (no second full-file read).
pub(crate) fn assemble_chunks_md5(
    dir: &Path,
    total: i64,
    out_path: &Path,
) -> Result<String, String> {
    let out = std::fs::File::create(out_path).map_err(|e| e.to_string())?;
    let mut writer = Md5Writer::new(out);
    assemble_chunks(dir, total, &mut writer)?;
    let (_out, hash) = writer.finish();
    Ok(hash)
}

fn sanitize_entry_rel(name: &str) -> Option<String> {
    let normalized = name.replace('\\', "/");
    let mut parts: Vec<String> = Vec::new();
    for comp in Path::new(&normalized).components() {
        match comp {
            Component::Normal(os) => parts.push(os.to_string_lossy().into_owned()),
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

/// Extract assembled archive into `dest_dir` (sanitized). Err(detail) on failure.
/// Caps: entry count, per-entry extracted size, cumulative extracted size,
/// and (ZIP) compression ratio. Names still go through
/// `sanitize_entry_rel` with its existing skip-on-invalid semantics; cap
/// violations reject the whole archive. ZIP is two-pass (the assembled
/// file is seekable): validate names/sizes first, then extract. tar.gz
/// validates streaming with cumulative counters.
fn extract_archive_file(archive_path: &Path, dest_dir: &Path) -> Result<(), String> {
    let magic = {
        let mut buf = [0u8; 4];
        let mut f = std::fs::File::open(archive_path).map_err(|e| e.to_string())?;
        let _ = f.read_exact(&mut buf);
        buf
    };
    let _ = std::fs::create_dir_all(dest_dir);
    if magic.starts_with(b"PK\x03\x04") {
        let file = std::fs::File::open(archive_path).map_err(|e| e.to_string())?;
        let mut archive =
            zip::ZipArchive::new(file).map_err(|_| "Invalid or corrupted zip file".to_string())?;
        if archive.len() > MAX_ARCHIVE_ENTRIES {
            return Err("Archive contains too many entries".into());
        }
        // Pass 1: validate names, symlink entries, declared sizes and the
        // compression-ratio guard before writing anything to disk.
        let mut plan: Vec<(usize, String)> = Vec::new();
        let mut declared_total: u64 = 0;
        for i in 0..archive.len() {
            let entry = archive
                .by_index(i)
                .map_err(|_| "Invalid or corrupted zip file".to_string())?;
            if entry.is_dir() {
                continue;
            }
            // Reject symlink entries (unix mode file type 0o120000).
            #[cfg(unix)]
            {
                if entry
                    .unix_mode()
                    .map(|m| (m & 0o170000) == 0o120000)
                    .unwrap_or(false)
                {
                    return Err("Archive contains unsupported file type".into());
                }
            }
            let size = entry.size();
            let compressed = entry.compressed_size();
            if size > MAX_EXTRACTED_ENTRY_BYTES {
                return Err("Archive entry too large".into());
            }
            if compressed > 0
                && size > ZIP_RATIO_MIN_BYTES
                && (size as u128) > (compressed as u128) * (ZIP_RATIO_MAX as u128)
            {
                return Err("Archive entry compression ratio too high".into());
            }
            let Some(rel) = entry.name().ok().and_then(|n| sanitize_entry_rel(&n)) else {
                continue;
            };
            declared_total = declared_total
                .checked_add(size)
                .ok_or_else(|| "Archive extracted size too large".to_string())?;
            if declared_total > MAX_EXTRACTED_TOTAL_BYTES {
                return Err("Archive extracted size too large".into());
            }
            plan.push((i, rel));
        }
        // Pass 2: extract with an actual-bytes counting copy.
        let mut extracted_total: u64 = 0;
        for (idx, rel) in plan {
            let mut entry = archive
                .by_index(idx)
                .map_err(|_| "Invalid or corrupted zip file".to_string())?;
            let dest = dest_dir.join(&rel);
            if let Some(parent) = dest.parent() {
                let _ = std::fs::create_dir_all(parent);
            }
            let mut out = std::fs::File::create(&dest).map_err(|e| e.to_string())?;
            let n = std::io::copy(
                &mut entry.by_ref().take(MAX_EXTRACTED_ENTRY_BYTES + 1),
                &mut out,
            )
            .map_err(|e| e.to_string())?;
            if n > MAX_EXTRACTED_ENTRY_BYTES {
                let _ = std::fs::remove_file(&dest);
                return Err("Archive entry too large".into());
            }
            extracted_total = extracted_total
                .checked_add(n)
                .ok_or_else(|| "Archive extracted size too large".to_string())?;
            if extracted_total > MAX_EXTRACTED_TOTAL_BYTES {
                let _ = std::fs::remove_file(&dest);
                return Err("Archive extracted size too large".into());
            }
        }
        Ok(())
    } else {
        // tar.gz: validate during streaming with cumulative counters.
        let file = std::fs::File::open(archive_path).map_err(|e| e.to_string())?;
        let gz = flate2::read::GzDecoder::new(file);
        let mut tar = tar::Archive::new(gz);
        let entries = tar
            .entries()
            .map_err(|_| "Invalid or corrupted tar.gz file".to_string())?;
        let mut entry_count: usize = 0;
        let mut extracted_total: u64 = 0;
        for entry in entries {
            let mut entry = entry.map_err(|_| "Invalid or corrupted tar.gz file".to_string())?;
            entry_count += 1;
            if entry_count > MAX_ARCHIVE_ENTRIES {
                return Err("Archive contains too many entries".into());
            }
            let etype = entry.header().entry_type();
            if etype == tar::EntryType::Symlink || etype == tar::EntryType::Link {
                return Err("Archive contains unsupported link entries".into());
            }
            if etype != tar::EntryType::Regular {
                continue;
            }
            let raw_path = entry
                .path()
                .map(|p| p.to_string_lossy().into_owned())
                .unwrap_or_default();
            let Some(rel) = sanitize_entry_rel(&raw_path) else {
                continue;
            };
            let declared = entry.header().size().unwrap_or(0);
            if declared > MAX_EXTRACTED_ENTRY_BYTES {
                return Err("Archive entry too large".into());
            }
            extracted_total = extracted_total
                .checked_add(declared)
                .ok_or_else(|| "Archive extracted size too large".to_string())?;
            if extracted_total > MAX_EXTRACTED_TOTAL_BYTES {
                return Err("Archive extracted size too large".into());
            }
            let dest = dest_dir.join(&rel);
            if let Some(parent) = dest.parent() {
                let _ = std::fs::create_dir_all(parent);
            }
            let mut out = std::fs::File::create(&dest).map_err(|e| e.to_string())?;
            let n = std::io::copy(
                &mut entry.by_ref().take(MAX_EXTRACTED_ENTRY_BYTES + 1),
                &mut out,
            )
            .map_err(|e| e.to_string())?;
            if n > MAX_EXTRACTED_ENTRY_BYTES {
                let _ = std::fs::remove_file(&dest);
                return Err("Archive entry too large".into());
            }
        }
        Ok(())
    }
}

fn collect_extracted_files(dir: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let mut stack = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&d) else {
            continue;
        };
        for entry in entries.flatten() {
            let p = entry.path();
            let Ok(ft) = entry.file_type() else { continue };
            if ft.is_dir() {
                stack.push(p);
            } else if ft.is_file() {
                out.push(p);
            }
        }
    }
    out.sort();
    out
}

/// Manifest of renumbered archive entries: `file_id` is the index, values
/// are `(media file name, sidecar file name)` relative to `extracted/`.
type ArchiveManifestEntry = (Option<String>, Option<String>);

fn archive_manifest_path(dir: &Path) -> PathBuf {
    dir.join("manifest.json")
}

fn parse_archive_manifest(bytes: &[u8]) -> Option<Vec<ArchiveManifestEntry>> {
    let v: Value = serde_json::from_slice(bytes).ok()?;
    let files = v.get("files")?.as_array()?;
    Some(
        files
            .iter()
            .map(|e| {
                (
                    e.get("media").and_then(Value::as_str).map(str::to_string),
                    e.get("sidecar").and_then(Value::as_str).map(str::to_string),
                )
            })
            .collect(),
    )
}

fn find_archive_sidecar(
    dir_files: &[PathBuf],
    media: &Path,
    consumed: &HashSet<PathBuf>,
    candidates: &[String],
) -> Option<PathBuf> {
    for p in dir_files {
        if p.as_path() == media || consumed.contains(p) {
            continue;
        }
        let n = p
            .file_name()
            .map(|s| s.to_string_lossy().to_lowercase())
            .unwrap_or_default();
        if candidates.iter().any(|c| &n == c) {
            return Some(p.clone());
        }
    }
    None
}

/// Pair extracted media files with their sidecars, renumber everything flat
/// and persist a manifest for direct lookups by `file_id`. Runs on the
/// blocking pool; each directory is listed once instead of once per item.
fn prepare_archive_entries(
    extracted_dir: &Path,
    upload_id: &str,
    manifest_path: &Path,
) -> Result<Vec<Value>, String> {
    let all_files = collect_extracted_files(extracted_dir);
    let is_media = |p: &Path| -> bool {
        p.extension()
            .and_then(|e| e.to_str())
            .map(|e| SUPPORTED_EXTS.contains(&e.to_lowercase().as_str()))
            .unwrap_or(false)
    };
    let mut media_files: Vec<PathBuf> = all_files.iter().filter(|p| is_media(p)).cloned().collect();
    media_files.sort();
    if media_files.is_empty() {
        return Err("No extracted files found".into());
    }
    let mut listings: HashMap<PathBuf, Vec<PathBuf>> = HashMap::new();
    for f in &all_files {
        if let Some(parent) = f.parent() {
            listings.entry(parent.to_path_buf()).or_default().push(f.clone());
        }
    }
    for files in listings.values_mut() {
        files.sort();
    }
    let rel_of = |p: &Path| -> String {
        p.strip_prefix(extracted_dir)
            .map(|r| r.to_string_lossy().replace('\\', "/"))
            .unwrap_or_else(|_| p.to_string_lossy().into_owned())
    };
    let mut result_files: Vec<Value> = Vec::new();
    let mut manifest: Vec<ArchiveManifestEntry> = Vec::new();
    let mut consumed_sidecars: HashSet<PathBuf> = HashSet::new();
    for (idx, mf) in media_files.iter().enumerate() {
        let filename = mf
            .file_name()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_default();
        let stem = mf
            .file_stem()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_default();
        let parent = mf
            .parent()
            .map(|p| p.to_path_buf())
            .unwrap_or_else(|| extracted_dir.to_path_buf());
        let empty: Vec<PathBuf> = Vec::new();
        let dir_files = listings.get(&parent).unwrap_or(&empty);
        let exact: Vec<String> = ["json", "xmp"]
            .iter()
            .map(|e| format!("{}.{}", filename.to_lowercase(), e))
            .collect();
        let stemmed: Vec<String> = ["json", "xmp"]
            .iter()
            .map(|e| format!("{}.{}", stem.to_lowercase(), e))
            .collect();
        let sidecar_path = find_archive_sidecar(dir_files, mf, &consumed_sidecars, &exact)
            .or_else(|| find_archive_sidecar(dir_files, mf, &consumed_sidecars, &stemmed));

        let ext = mf
            .extension()
            .map(|e| format!(".{}", e.to_string_lossy()))
            .unwrap_or_default();
        let new_media_name = format!("{}{}", idx, ext);
        let new_media = extracted_dir.join(&new_media_name);
        let mut entry = json!({
            "file_id": idx,
            "filename": filename,
            "path": rel_of(mf),
            "mime_type": sniff_type(mf).1,
            "url": format!("/api/media/archive-file/{}/{}", upload_id, idx),
        });
        let mut sidecar_name: Option<String> = None;
        if let Some(sp) = &sidecar_path {
            consumed_sidecars.insert(sp.clone());
            let sext = sp
                .extension()
                .map(|e| format!(".{}", e.to_string_lossy()))
                .unwrap_or_default();
            let new_sidecar_name = format!("{}_sidecar{}", idx, sext);
            let new_sidecar = extracted_dir.join(&new_sidecar_name);
            let _ = std::fs::rename(sp, &new_sidecar);
            entry["sidecar_file_id"] = json!(format!("{}_sidecar", idx));
            entry["sidecar_filename"] = json!(sp
                .file_name()
                .map(|s| s.to_string_lossy().into_owned())
                .unwrap_or_default());
            entry["sidecar_url"] = json!(format!(
                "/api/media/archive-file/{}/{}_sidecar",
                upload_id, idx
            ));
            sidecar_name = Some(new_sidecar_name);
        }
        let _ = std::fs::rename(mf, &new_media);
        result_files.push(entry);
        manifest.push((Some(new_media_name), sidecar_name));
    }
    let manifest_json = json!({
        "files": manifest
            .iter()
            .map(|(media, sidecar)| json!({"media": media, "sidecar": sidecar}))
            .collect::<Vec<_>>(),
    });
    // Best effort: lookups fall back to a directory scan without it.
    if let Ok(bytes) = serde_json::to_vec(&manifest_json) {
        let _ = std::fs::write(manifest_path, bytes);
    }
    Ok(result_files)
}

pub async fn extract_archive(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Query(params): Query<HashMap<String, String>>,
    mut multipart: Multipart,
) -> Response {
    if let Err(r) = admin(&state, &headers, &params).await {
        return r;
    }
    let mut upload_id: Option<String> = None;
    while let Ok(Some(field)) = multipart.next_field().await {
        if field.name() == Some("upload_id") {
            upload_id = field.text().await.ok().filter(|s| !s.is_empty());
        }
    }
    let Some(upload_id) = upload_id else {
        return err(StatusCode::BAD_REQUEST, "Invalid upload_id");
    };
    if !valid_chunk_id(&upload_id) {
        return err(StatusCode::BAD_REQUEST, "Invalid upload_id");
    }
    let base = state.settings.read().await.base_dir.clone();
    let dir = chunk_root(&base, true).join(&upload_id);
    if !dir.is_dir() {
        return err(
            StatusCode::BAD_REQUEST,
            "No chunks found for this upload_id",
        );
    }
    let fail = |detail: String| -> Response {
        let _ = std::fs::remove_dir_all(&dir);
        err(StatusCode::BAD_REQUEST, &detail)
    };
    let (_filename, total) = match read_chunk_meta(&dir) {
        Ok(v) => v,
        Err(d) => return fail(d),
    };
    let assembled = dir.join("archive.bin");
    let extracted_dir = dir.join("extracted");
    let (dir_bg, assembled_bg, extracted_bg) =
        (dir.clone(), assembled.clone(), extracted_dir.clone());
    let extract_res = tokio::task::spawn_blocking(move || -> Result<(), String> {
        {
            let mut out = std::fs::File::create(&assembled_bg).map_err(|e| e.to_string())?;
            assemble_chunks(&dir_bg, total, &mut out)?;
        }
        extract_archive_file(&assembled_bg, &extracted_bg)?;
        let _ = std::fs::remove_file(&assembled_bg);
        Ok(())
    })
    .await;
    match extract_res {
        Ok(Ok(())) => {}
        Ok(Err(d)) => return fail(d),
        Err(e) => return fail(e.to_string()),
    }

    // Pair sidecars and renumber media flat on the blocking pool. The
    // resulting manifest lets later requests resolve file ids directly.
    let manifest_path = archive_manifest_path(&dir);
    let pairing = tokio::task::spawn_blocking({
        let extracted_dir = extracted_dir.clone();
        let upload_id = upload_id.clone();
        move || prepare_archive_entries(&extracted_dir, &upload_id, &manifest_path)
    })
    .await;
    let result_files = match pairing {
        Ok(Ok(files)) => files,
        Ok(Err(d)) => return fail(d),
        Err(e) => return fail(e.to_string()),
    };
    let count = result_files.len();
    Json(json!({
        "upload_id": upload_id,
        "files": result_files,
        "count": count,
    }))
    .into_response()
}

pub async fn archive_file(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    AxumPath((upload_id, file_id)): AxumPath<(String, String)>,
    Query(params): Query<HashMap<String, String>>,
) -> Response {
    if let Err(r) = admin(&state, &headers, &params).await {
        return r;
    }
    if !valid_chunk_id(&upload_id) {
        return err(StatusCode::BAD_REQUEST, "Invalid upload_id");
    }
    let (stem_part, is_sidecar) = match file_id.strip_suffix("_sidecar") {
        Some(s) => (s.to_string(), true),
        None => (file_id.clone(), false),
    };
    if stem_part.is_empty() || !stem_part.chars().all(|c| c.is_ascii_digit()) {
        return err(StatusCode::BAD_REQUEST, "Invalid file_id");
    }
    let base = state.settings.read().await.base_dir.clone();
    let chunk_dir = chunk_root(&base, true).join(&upload_id);
    let extracted = chunk_dir.join("extracted");
    let wanted_stem = if is_sidecar {
        format!("{}_sidecar", stem_part)
    } else {
        stem_part.clone()
    };
    // Direct lookup through the manifest written at extraction time.
    // Non-canonical ids (e.g. "00") fall through to the old stem scan, which
    // would not have matched them either.
    let manifest_index = stem_part
        .parse::<usize>()
        .ok()
        .filter(|i| i.to_string() == stem_part);
    if let Some(index) = manifest_index {
        if let Ok(bytes) = tokio::fs::read(archive_manifest_path(&chunk_dir)).await {
            if let Some(entries) = parse_archive_manifest(&bytes) {
                let target = entries
                    .get(index)
                    .and_then(|(media, sidecar)| {
                        if is_sidecar {
                            sidecar.clone()
                        } else {
                            media.clone()
                        }
                    });
                let Some(name) = target else {
                    return err(StatusCode::NOT_FOUND, "File not found");
                };
                let p = extracted.join(name);
                return tokio::task::spawn_blocking(move || {
                    let mime = sniff_type(&p).1;
                    serve_path(&p, &mime)
                })
                .await
                .unwrap_or_else(|_| err(StatusCode::NOT_FOUND, "File not found"));
            }
        }
    }
    // Legacy fallback for extraction dirs without a manifest.
    tokio::task::spawn_blocking(move || -> Option<Response> {
        if let Ok(entries) = std::fs::read_dir(&extracted) {
            for entry in entries.flatten() {
                let p = entry.path();
                if !p.is_file() {
                    continue;
                }
                let stem = p
                    .file_stem()
                    .map(|s| s.to_string_lossy().into_owned())
                    .unwrap_or_default();
                if stem == wanted_stem {
                    let mime = sniff_type(&p).1;
                    return Some(serve_path(&p, &mime));
                }
            }
        }
        None
    })
    .await
    .unwrap_or(None)
    .unwrap_or_else(|| err(StatusCode::NOT_FOUND, "File not found"))
}

pub async fn archive_cleanup(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    AxumPath(upload_id): AxumPath<String>,
    Query(params): Query<HashMap<String, String>>,
) -> Response {
    if let Err(r) = admin(&state, &headers, &params).await {
        return r;
    }
    if !valid_chunk_id(&upload_id) {
        return err(StatusCode::BAD_REQUEST, "Invalid upload_id");
    }
    let base = state.settings.read().await.base_dir.clone();
    let dir = chunk_root(&base, true).join(&upload_id);
    let _ = std::fs::remove_dir_all(&dir);
    Json(json!({"message": "Cleaned up"})).into_response()
}

pub async fn upload_finalize(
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
    let base = state.settings.read().await.base_dir.clone();
    let dir = chunk_root(&base, false).join(&upload_id);
    if !dir.is_dir() {
        return err(
            StatusCode::BAD_REQUEST,
            "No chunks found for this upload_id",
        );
    }
    let (filename, total) = match read_chunk_meta(&dir) {
        Ok(v) => v,
        Err(d) => return err(StatusCode::BAD_REQUEST, &d),
    };
    let custom_date_s = fields
        .get("custom_date")
        .cloned()
        .filter(|s| !s.trim().is_empty());
    let custom_dt: Option<DateTime<Utc>> = match &custom_date_s {
        Some(s) => match parse_explicit_ts(s.trim()) {
            Some(dt) => Some(dt),
            None => {
                return err(
                    StatusCode::UNPROCESSABLE_ENTITY,
                    "Invalid custom_date format",
                )
            }
        },
        None => None,
    };
    let original_dir = base.join("media/original");
    let _ = tokio::fs::create_dir_all(&original_dir).await;
    let unique = media_helpers::get_unique_filename(&original_dir, &filename);
    let dest = original_dir.join(&unique);
    // Assemble on the blocking pool and hash in the same pass.
    let assembled_hash = tokio::task::spawn_blocking({
        let dir = dir.clone();
        let dest = dest.clone();
        move || -> Result<String, (bool, String)> {
            let out = std::fs::File::create(&dest).map_err(|e| (true, e.to_string()))?;
            let mut writer = Md5Writer::new(out);
            assemble_chunks(&dir, total, &mut writer).map_err(|d| (false, d))?;
            let (_out, hash) = writer.finish();
            Ok(hash)
        }
    })
    .await;
    let assembled_hash = match assembled_hash {
        Ok(Ok(h)) => h,
        Ok(Err((create_failed, detail))) => {
            let _ = std::fs::remove_file(&dest);
            return if create_failed {
                err(StatusCode::INTERNAL_SERVER_ERROR, &detail)
            } else {
                err(StatusCode::BAD_REQUEST, &detail)
            };
        }
        Err(e) => {
            let _ = std::fs::remove_file(&dest);
            return err(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string());
        }
    };
    let rating = fields
        .get("rating")
        .cloned()
        .unwrap_or_else(|| "safe".into());
    let tags = fields.get("tags").cloned().unwrap_or_default();
    let source = fields.get("source").cloned();
    let description = fields.get("description").cloned();
    let album_ids: Vec<i32> = fields
        .get("album_ids")
        .map(|s| {
            s.split(',')
                .filter_map(|x| x.trim().parse::<i32>().ok())
                .collect()
        })
        .unwrap_or_default();
    match crate::write::process_and_insert_with_hash(
        &pool,
        &base,
        &dest,
        &unique,
        &rating,
        &tags,
        source.as_deref(),
        description.as_deref(),
        &album_ids,
        Some(&assembled_hash),
    )
    .await
    {
        Ok(media_id) => {
            if let Some(dt) = custom_dt {
                let _ = sqlx::query("UPDATE blombooru_media SET custom_date = $1 WHERE id = $2")
                    .bind(dt)
                    .bind(media_id)
                    .execute(&pool)
                    .await;
            }
            let _ = std::fs::remove_dir_all(&dir);
            invalidate_all(&state).await;
            match crate::write::build_detail_json(&pool, media_id).await {
                Some(mut v) => {
                    v["near_duplicates"] = json!([]);
                    Json(v).into_response()
                }
                None => err(StatusCode::INTERNAL_SERVER_ERROR, "Upload failed"),
            }
        }
        Err((status, detail)) => {
            let _ = std::fs::remove_file(&dest);
            err(status, &detail)
        }
    }
}

// ---------------------------------------------------------------------------
// Expiry cleanup (startup + periodic, upstream main.py behaviour)
// ---------------------------------------------------------------------------

fn dir_mtime(p: &Path) -> Option<std::time::SystemTime> {
    std::fs::metadata(p).ok().and_then(|m| m.modified().ok())
}

fn cleanup_dir_children(root: &Path, max_age_secs: i64) {
    let Ok(entries) = std::fs::read_dir(root) else {
        return;
    };
    let now = std::time::SystemTime::now();
    for entry in entries.flatten() {
        let p = entry.path();
        if !p.is_dir() {
            continue;
        }
        if max_age_secs > 0 {
            let mtime = if p.join("meta.json").is_file() {
                dir_mtime(&p.join("meta.json")).or_else(|| dir_mtime(&p))
            } else {
                dir_mtime(&p)
            };
            let stale = mtime
                .and_then(|t| now.duration_since(t).ok())
                .map(|d| d.as_secs() as i64 > max_age_secs)
                .unwrap_or(false);
            if !stale {
                continue;
            }
        }
        let _ = std::fs::remove_dir_all(&p);
    }
}

pub(crate) fn spawn_cleanup(base: PathBuf) {
    tokio::spawn(async move {
        // Startup: chunk dirs wiped entirely, sessions older than 1h.
        cleanup_dir_children(&base.join("media/cache/archive-chunks"), 0);
        cleanup_dir_children(&base.join("media/cache/media-chunks"), 0);
        cleanup_dir_children(&base.join("media/cache/upload-sessions"), 3600);
        loop {
            tokio::time::sleep(std::time::Duration::from_secs(900)).await;
            cleanup_dir_children(&base.join("media/cache/archive-chunks"), 3600);
            cleanup_dir_children(&base.join("media/cache/media-chunks"), 3600);
            cleanup_dir_children(&base.join("media/cache/upload-sessions"), 3600);
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::{Datelike, Timelike};
    use proptest::prelude::*;

    #[test]
    fn ids_have_upstream_shape() {
        let sid = new_session_id();
        assert_eq!(sid.len(), 36);
        assert!(valid_chunk_id(&sid));
        assert!(!valid_chunk_id(&sid.to_uppercase()));
        let iid = new_item_id();
        assert_eq!(iid.len(), 12);
        assert_eq!(iid.chars().nth(8), Some('-'));
    }

    #[test]
    fn phash_mirror_and_distance() {
        let mut a = [0u8; 32];
        a[0] = 0xFF;
        let m = mirror_mask();
        let mirrored: [u8; 32] = std::array::from_fn(|i| a[i] ^ m[i]);
        assert_eq!(hamming(&a, &mirrored), 128); // mask flips every even column: half of 256 bits
        assert_eq!(hamming(&a, &a), 0);
    }

    #[test]
    fn parse_ts_broad_formats_and_candidate_bounds() {
        // Broad explicit-style coverage (no bounds).
        assert!(parse_ts("2024-01-15T12:30").is_some());
        assert!(parse_ts("2024-01-15 12:30:45").is_some());
        assert!(parse_ts("2024-01-15T12:30:45+02:00").is_some());
        assert!(parse_ts("20240115T123045").is_some());
        assert!(parse_ts("2024-01-15").is_some());
        assert!(parse_ts("1890-05-01").is_some());
        assert!(parse_ts("0000-00-00 00:00:00").is_none());
        // Bounded candidate parsing rejects what explicit accepts.
        assert!(parse_candidate_ts("2024-01-15T12:30").is_some());
        assert!(parse_candidate_ts("1890-05-01").is_none());
        assert!(parse_candidate_ts("2099-01-01T00:00:00Z").is_none());
        assert!(parse_candidate_ts("0000-00-00").is_none());
        // resolve_date: explicit wins unbounded; client pick is bounded.
        let (d, origin) = resolve_date(Some("2090-01-01"), None, None, None, None).unwrap();
        assert_eq!(origin, "explicit");
        assert!(d.starts_with("2090-01-01"));
        let (d2, origin2) =
            resolve_date(None, None, None, None, Some("2099-01-01T00:00:00Z")).unwrap();
        assert_eq!(origin2, "default");
        assert!(!d2.starts_with("2099"));
        let (_, origin3) =
            resolve_date(None, None, None, None, Some("2024-01-15 12:30:45")).unwrap();
        assert_eq!(origin3, "client");
    }

    #[test]
    fn fnmatch_name_cases() {
        assert!(fnmatch_name("*_ears", "cat_ears"));
        assert!(fnmatch_name("cat_*", "cat_ears"));
        assert!(fnmatch_name("*special*week*", "a_special_week_here"));
        assert!(fnmatch_name("tag_?", "tag_1"));
        assert!(!fnmatch_name("tag_?", "tag_12"));
        assert!(fnmatch_name("tag_[0-9]", "tag_7"));
        assert!(fnmatch_name("tag_[!0-9]", "tag_x"));
        assert!(!fnmatch_name("tag_[!0-9]", "tag_7"));
        assert!(fnmatch_name("exact", "exact"));
        assert!(!fnmatch_name("exact", "exactly"));
        assert!(fnmatch_name("*", "anything_at_all"));
        assert!(fnmatch_name("a*b*c", "axbyc"));
    }

    #[test]
    fn preview_implication_expansion_patterns_and_new_names() {
        let name_by_id: HashMap<i32, String> = [
            (1, "cat_ears".to_string()),
            (2, "human".to_string()),
            (3, "animal_humanoid".to_string()),
            (4, "striped_socks".to_string()),
            (5, "nekomimi".to_string()),
        ]
        .into_iter()
        .collect();
        // Pattern-only rule triggered by a *new* (not-yet-DB) tag name
        // "new_ears" is not in name_by_id; use proposed-name initial set.
        let rules = vec![
            // *_ears (new proposed name) -> nekomimi
            PreviewImplicationRule {
                target_ids: vec![],
                patterns: vec!["*_ears".to_string()],
                implied_ids: vec![5],
            },
            // target cat_ears + pattern *_socks (new name) -> human
            PreviewImplicationRule {
                target_ids: vec![1],
                patterns: vec!["*_socks".to_string()],
                implied_ids: vec![2],
            },
            // chained: human -> animal_humanoid
            PreviewImplicationRule {
                target_ids: vec![2],
                patterns: vec![],
                implied_ids: vec![3],
            },
            // unsatisfied pattern -> no fire
            PreviewImplicationRule {
                target_ids: vec![],
                patterns: vec!["*_tail".to_string()],
                implied_ids: vec![4],
            },
        ];
        let initial_ids: HashSet<i32> = [1].into_iter().collect();
        let initial_names: HashSet<String> = ["cat_ears", "new_ears", "striped_socks"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        let additions =
            expand_preview_implications(&initial_ids, &initial_names, &rules, &name_by_id);
        let ids: Vec<i32> = additions.iter().map(|(id, _)| *id).collect();
        assert_eq!(ids, vec![5, 2, 3], "{:?}", additions);
        // nekomimi trigger groups are the matched names (names, not ids):
        // both the existing DB tag and the proposed new name match *_ears,
        // giving one group per combination (upstream cartesian rule).
        assert_eq!(
            additions[0].1,
            vec![vec!["cat_ears".to_string()], vec!["new_ears".to_string()]]
        );
        // human group unions base target name with the pattern match.
        assert_eq!(
            additions[1].1,
            vec![vec!["cat_ears".to_string(), "striped_socks".to_string()]]
        );
        // Chained rule fires from the newly implied human tag.
        assert_eq!(additions[2].1, vec![vec!["human".to_string()]]);

        // Without the proposed new names, the *_socks pattern rule never
        // fires (so the human->animal_humanoid chain never starts); only
        // the *_ears pattern rule fires, via the existing DB tag name.
        let bare_names: HashSet<String> = ["cat_ears".to_string()].into_iter().collect();
        let bare = expand_preview_implications(&initial_ids, &bare_names, &rules, &name_by_id);
        let bare_ids: Vec<i32> = bare.iter().map(|(id, _)| *id).collect();
        assert_eq!(bare_ids, vec![5], "{:?}", bare);
    }

    #[test]
    fn commit_expansion_pattern_only_and_new_names() {
        let name_by_id: HashMap<i32, String> = [
            (1, "cat_ears".to_string()),
            (2, "human".to_string()),
            (3, "animal_humanoid".to_string()),
            (4, "striped_socks".to_string()),
            (5, "nekomimi".to_string()),
            (6, "new_ears".to_string()),
            (7, "both_patterns".to_string()),
        ]
        .into_iter()
        .collect();
        let rules = vec![
            PreviewImplicationRule {
                target_ids: vec![],
                patterns: vec!["*_ears".to_string()],
                implied_ids: vec![5],
            },
            PreviewImplicationRule {
                target_ids: vec![1],
                patterns: vec!["*_socks".to_string()],
                implied_ids: vec![2],
            },
            PreviewImplicationRule {
                target_ids: vec![2],
                patterns: vec![],
                implied_ids: vec![3],
            },
            // Multi-pattern rule: needs both an *_ears and a *_socks name.
            PreviewImplicationRule {
                target_ids: vec![],
                patterns: vec!["*_ears".to_string(), "*_socks".to_string()],
                implied_ids: vec![7],
            },
            // Unsatisfied pattern: never fires.
            PreviewImplicationRule {
                target_ids: vec![],
                patterns: vec!["*_tail".to_string()],
                implied_ids: vec![4],
            },
        ];
        // Tag 6 stands in for a newly proposed tag created at commit time:
        // it is in the initial id set with a known name, exactly like a
        // tag row just inserted by resolve_commit_tags.
        let initial_ids: HashSet<i32> = [1, 4, 6].into_iter().collect();
        let additions = expand_implications_with_sources(
            &initial_ids,
            &HashSet::new(),
            None,
            &rules,
            &name_by_id,
        );
        let ids: Vec<i32> = additions.iter().map(|(id, _)| *id).collect();
        assert_eq!(ids, vec![5, 7, 2, 3], "{:?}", additions);
        assert_eq!(
            additions[0].1,
            vec![vec!["cat_ears".to_string()], vec!["new_ears".to_string()]]
        );
        assert_eq!(
            additions[1].1,
            vec![
                vec!["cat_ears".to_string(), "striped_socks".to_string()],
                vec!["new_ears".to_string(), "striped_socks".to_string()],
            ]
        );
        assert_eq!(
            additions[2].1,
            vec![vec!["cat_ears".to_string(), "striped_socks".to_string()]]
        );
        assert_eq!(additions[3].1, vec![vec!["human".to_string()]]);
        // Without the new tag id/name the *_ears group shrinks to the
        // pre-existing tag only.
        let bare_ids: HashSet<i32> = [1, 4].into_iter().collect();
        let bare =
            expand_implications_with_sources(&bare_ids, &HashSet::new(), None, &rules, &name_by_id);
        assert_eq!(bare[0].0, 5);
        assert_eq!(bare[0].1, vec![vec!["cat_ears".to_string()]]);
    }

    #[test]
    fn commit_expansion_seed_phase_only_fires_from_seed_chains() {
        let name_by_id: HashMap<i32, String> = [
            (1, "explicit_tag".to_string()),
            (10, "pre_tag".to_string()),
            (11, "from_pre".to_string()),
            (12, "from_explicit".to_string()),
            (13, "chained_from_pre".to_string()),
        ]
        .into_iter()
        .collect();
        let rules = vec![
            PreviewImplicationRule {
                target_ids: vec![10],
                patterns: vec![],
                implied_ids: vec![11],
            },
            PreviewImplicationRule {
                target_ids: vec![1],
                patterns: vec![],
                implied_ids: vec![12],
            },
            PreviewImplicationRule {
                target_ids: vec![11],
                patterns: vec![],
                implied_ids: vec![13],
            },
        ];
        let initial_ids: HashSet<i32> = [1, 10].into_iter().collect();
        let seed: HashSet<String> = ["pre_tag".to_string()].into_iter().collect();
        let seeded = expand_implications_with_sources(
            &initial_ids,
            &HashSet::new(),
            Some(&seed),
            &rules,
            &name_by_id,
        );
        let seeded_ids: Vec<i32> = seeded.iter().map(|(id, _)| *id).collect();
        assert_eq!(seeded_ids, vec![11, 13], "{:?}", seeded);
        assert_eq!(seeded[0].1, vec![vec!["pre_tag".to_string()]]);
        assert_eq!(seeded[1].1, vec![vec!["from_pre".to_string()]]);
        // Unseeded, every rule fires.
        let plain = expand_implications_with_sources(
            &initial_ids,
            &HashSet::new(),
            None,
            &rules,
            &name_by_id,
        );
        let plain_ids: Vec<i32> = plain.iter().map(|(id, _)| *id).collect();
        assert_eq!(plain_ids, vec![11, 12, 13], "{:?}", plain);
    }

    #[test]
    fn commit_expansion_cycle_terminates() {
        let name_by_id: HashMap<i32, String> = [
            (1, "a_tag".to_string()),
            (2, "b_tag".to_string()),
            (3, "c_tag".to_string()),
        ]
        .into_iter()
        .collect();
        let rules = vec![
            PreviewImplicationRule {
                target_ids: vec![1],
                patterns: vec![],
                implied_ids: vec![2],
            },
            PreviewImplicationRule {
                target_ids: vec![2],
                patterns: vec![],
                implied_ids: vec![3],
            },
            PreviewImplicationRule {
                target_ids: vec![3],
                patterns: vec![],
                implied_ids: vec![2],
            },
            PreviewImplicationRule {
                target_ids: vec![],
                patterns: vec!["*_tag".to_string()],
                implied_ids: vec![1],
            },
        ];
        let initial_ids: HashSet<i32> = [1].into_iter().collect();
        let additions = expand_implications_with_sources(
            &initial_ids,
            &HashSet::new(),
            None,
            &rules,
            &name_by_id,
        );
        let ids: Vec<i32> = additions.iter().map(|(id, _)| *id).collect();
        assert_eq!(ids, vec![2, 3], "{:?}", additions);
    }

    #[test]
    fn resolve_date_automatic_bounds_fall_through() {
        // Out-of-bounds booru pick falls through to a valid sidecar pick.
        let (_, origin) = resolve_date(
            None,
            Some("2099-01-01T00:00:00Z"),
            Some("2024-01-15 12:30:45"),
            None,
            None,
        )
        .unwrap();
        assert_eq!(origin, "sidecar");
        // Pre-1970 sidecar pick falls through to a valid client pick.
        let (_, origin) = resolve_date(
            None,
            None,
            Some("1890-05-01"),
            None,
            Some("2024-01-15T12:30:00Z"),
        )
        .unwrap();
        assert_eq!(origin, "client");
        // Epoch-zero and 1904-epoch automatic picks are rejected.
        let (_, origin) = resolve_date(
            None,
            Some("1970-01-01 00:00:00"),
            Some("1904-01-01"),
            None,
            Some("1904-01-01 00:00:00"),
        )
        .unwrap();
        assert_eq!(origin, "default");
        // The same values stay valid as an explicit pick.
        let (d, origin) = resolve_date(Some("1904-01-01"), None, None, None, None).unwrap();
        assert_eq!(origin, "explicit");
        assert!(d.starts_with("1904-01-01"));
    }

    #[test]
    fn entry_sanitize_blocks_traversal() {
        assert_eq!(
            sanitize_entry_rel("sub/a.png").as_deref(),
            Some("sub/a.png")
        );
        assert!(sanitize_entry_rel("../evil").is_none());
        assert!(sanitize_entry_rel("/abs/path").is_none());
    }

    // --- proptest: filename sanitizing / truncation / traversal ---

    fn prop_tmp_bytes(name: &str, bytes: &[u8]) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "blombooru-uploads-prop-{}-{}",
            std::process::id(),
            name.replace(['.', '/', '\\'], "_")
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join(name.replace(['/', '\\'], "_"));
        std::fs::write(&path, bytes).unwrap();
        path
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(48))]

        #[test]
        fn prop_sanitize_filename_invariants(
            s in prop::collection::vec(any::<char>(), 0..80)
                .prop_map(|v: Vec<char>| v.into_iter().collect::<String>()),
        ) {
            let out = media_helpers::sanitize_filename(&s, "file");
            prop_assert!(!out.is_empty() && out != "." && out != "..", "input={:?} out={:?}", s, out);
            prop_assert!(out.len() <= 240, "len={} out={:?}", out.len(), out);
            prop_assert!(std::str::from_utf8(out.as_bytes()).is_ok());
            prop_assert!(out.chars().all(|c| c != '/' && c != '\\' && c != '\0'), "out={:?}", out);
            prop_assert_eq!(
                Path::new(&out).file_name().map(|f| f.to_string_lossy().into_owned()),
                Some(out.clone())
            );
        }

        #[test]
        fn prop_sanitize_filename_truncation_respects_utf8_boundaries(
            ch in prop::sample::select(vec!['é', 'λ', '漢', 'ß']),
            count in 1usize..300,
            with_ext in any::<bool>(),
        ) {
            let ext = if with_ext { ".png" } else { "" };
            let input = format!("{}{}", ch.to_string().repeat(count), ext);
            let out = media_helpers::sanitize_filename(&input, "file");
            prop_assert!(out.len() <= 240, "out len={}", out.len());
            prop_assert!(std::str::from_utf8(out.as_bytes()).is_ok());
            let stem = if with_ext {
                prop_assert!(out.ends_with(".png"), "out={:?}", out);
                &out[..out.len() - 4]
            } else {
                &out[..]
            };
            // No partial UTF-8 sequence: the stem is a whole number of
            // copies of the (multi-byte) input char.
            prop_assert_eq!(stem.len() % ch.len_utf8(), 0, "stem={:?}", stem);
            prop_assert!(stem.chars().all(|c| c == ch), "stem={:?}", stem);
            prop_assert!(!stem.contains("/"));
        }

        #[test]
        fn prop_sanitize_filename_max_respects_limit(
            ch in prop::sample::select(vec!['é', 'λ', '漢', 'ß']),
            count in 1usize..300,
            max_bytes in 32usize..301,
        ) {
            let input = format!("{}.png", ch.to_string().repeat(count));
            let out = media_helpers::sanitize_filename_max(&input, "file", max_bytes);
            prop_assert!(out.len() <= max_bytes, "len={} max={} out={:?}", out.len(), max_bytes, out);
            prop_assert!(std::str::from_utf8(out.as_bytes()).is_ok());
            prop_assert!(out.ends_with(".png"));
        }

        #[test]
        fn prop_clean_basename_has_no_directory_part(
            s in prop::collection::vec(any::<char>(), 0..48)
                .prop_map(|v: Vec<char>| v.into_iter().collect::<String>()),
        ) {
            let out = clean_basename(&s);
            prop_assert!(!out.is_empty() && out != "." && out != "..", "input={:?} out={:?}", s, out);
            prop_assert!(!out.contains('/'), "input={:?} out={:?}", s, out);
            if cfg!(windows) {
                prop_assert!(!out.contains('\\'), "input={:?} out={:?}", s, out);
            }
        }

        #[test]
        fn prop_bare_filename_ok_accepts_plain_names(
            stem in prop::collection::vec(
                prop::sample::select(vec!['a', 'b', '1', '_', '-']),
                1..20,
            ).prop_map(|v: Vec<char>| v.into_iter().collect::<String>()),
            with_ext in any::<bool>(),
        ) {
            let name = if with_ext {
                format!("{}.png", stem)
            } else {
                stem.clone()
            };
            prop_assert!(bare_filename_ok(&name), "name={:?}", name);
        }

        #[test]
        fn prop_bare_filename_ok_rejects_separators_and_special(
            stem in prop::collection::vec(
                prop::sample::select(vec!['a', 'b', '1', '_', '-']),
                1..16,
            ).prop_map(|v: Vec<char>| v.into_iter().collect::<String>()),
            bad in prop::sample::select(vec!['/', '\\', '\0']),
            pos_seed in 0usize..64,
        ) {
            let mut chars: Vec<char> = stem.chars().collect();
            let pos = pos_seed % (chars.len() + 1);
            chars.insert(pos, bad);
            let name: String = chars.into_iter().collect();
            prop_assert!(!bare_filename_ok(&name), "name={:?}", name);
            prop_assert!(!bare_filename_ok(""));
            prop_assert!(!bare_filename_ok("."));
            prop_assert!(!bare_filename_ok(".."));
        }

        #[test]
        fn prop_sanitize_entry_rel_invariants(
            s in prop::collection::vec(any::<char>(), 0..48)
                .prop_map(|v: Vec<char>| v.into_iter().collect::<String>()),
        ) {
            if let Some(rel) = sanitize_entry_rel(&s) {
                prop_assert!(!rel.starts_with('/'), "rel={:?}", rel);
                prop_assert!(!rel.contains('\\'), "rel={:?}", rel);
                for comp in rel.split('/') {
                    prop_assert!(!comp.is_empty() && comp != "." && comp != "..", "rel={:?}", rel);
                }
            }
        }

        #[test]
        fn prop_sanitize_entry_rel_accepts_relative_paths(
            comps in prop::collection::vec(
                prop::collection::vec(
                    prop::sample::select(vec!['a', 'b', '1', '_', '-']),
                    1..8,
                ).prop_map(|v: Vec<char>| v.into_iter().collect::<String>()),
                1..5,
            ),
            backslash in any::<bool>(),
        ) {
            let sep = if backslash { "\\" } else { "/" };
            let input = comps.join(sep);
            let expected = comps.join("/");
            prop_assert_eq!(sanitize_entry_rel(&input), Some(expected), "input={:?}", input);
        }

        #[test]
        fn prop_sanitize_entry_rel_rejects_traversal(
            rest in prop::collection::vec(
                prop::sample::select(vec!['a', 'b', '1', '_', '-']),
                1..8,
            ).prop_map(|v: Vec<char>| v.into_iter().collect::<String>()),
            prefix in prop::sample::select(vec!["../", "..\\", "/", "a/../../", "./../", "//"]),
        ) {
            let input = format!("{}{}", prefix, rest);
            prop_assert_eq!(sanitize_entry_rel(&input), None, "input={:?}", input);
        }

        #[test]
        fn prop_sanitize_entry_rel_drops_dot_segments(
            a in prop::collection::vec(
                prop::sample::select(vec!['a', 'b', '1']),
                1..6,
            ).prop_map(|v: Vec<char>| v.into_iter().collect::<String>()),
            b in prop::collection::vec(
                prop::sample::select(vec!['x', 'y', '2']),
                1..6,
            ).prop_map(|v: Vec<char>| v.into_iter().collect::<String>()),
        ) {
            let input = format!("./{}/./{}", a, b);
            prop_assert_eq!(
                sanitize_entry_rel(&input),
                Some(format!("{}/{}", a, b)),
                "input={:?}",
                input
            );
        }

        #[test]
        fn prop_archive_zip_extraction_never_escapes_dest(
            seed in any::<u32>(),
            payload in prop::collection::vec(any::<u8>(), 0..128),
        ) {
            let dir = std::env::temp_dir().join(format!(
                "blombooru-prop-zip-{}-{}",
                std::process::id(),
                seed % 100_000
            ));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            let dest = dir.join("extracted");
            let evil_name = format!("evil{}.txt", seed % 100_000);
            let good_rel = format!("sub{}/a.txt", seed % 100);
            let make = |with_bad: bool| -> Result<PathBuf, String> {
                let archive_path = dir.join("test.zip");
                let file = std::fs::File::create(&archive_path).map_err(|e| e.to_string())?;
                let mut zw = zip::ZipWriter::new(file);
                let opts: zip::write::SimpleFileOptions =
                    zip::write::SimpleFileOptions::default()
                        .compression_method(zip::CompressionMethod::Stored);
                {
                    use std::io::Write as _;
                    zw.start_file(&good_rel, opts).map_err(|e| e.to_string())?;
                    zw.write_all(&payload).map_err(|e| e.to_string())?;
                    if with_bad {
                        for bad in [
                            format!("../{}", evil_name),
                            format!("../../{}", evil_name),
                            format!("/abs/{}", evil_name),
                            format!("a/../../{}", evil_name),
                        ] {
                            if zw.start_file(&bad, opts).is_ok() {
                                let _ = zw.write_all(b"evil");
                            }
                        }
                    }
                }
                zw.finish().map_err(|e| e.to_string())?;
                Ok(archive_path)
            };
            // The zip writer may itself reject traversal names; in that
            // case rebuild with only the good entry. Either way the
            // extractor must only ever write inside dest.
            let archive_path = match make(true) {
                Ok(p) => p,
                Err(_) => make(false).unwrap(),
            };
            extract_archive_file(&archive_path, &dest).unwrap();
            for f in collect_extracted_files(&dest) {
                prop_assert!(f.starts_with(&dest), "escaped: {:?}", f);
            }
            let good = std::fs::read(dest.join(&good_rel)).unwrap_or_default();
            prop_assert_eq!(&good, &payload);
            prop_assert!(!dir.join(&evil_name).exists(), "evil escaped to {:?}", dir.join(&evil_name));
            let _ = std::fs::remove_dir_all(&dir);
        }

        #[test]
        fn prop_hash_file_md5_format_and_determinism(
            seed in any::<u32>(),
            bytes in prop::collection::vec(any::<u8>(), 0..512),
            other in prop::collection::vec(any::<u8>(), 0..512),
        ) {
            let path = prop_tmp_bytes(&format!("md5-{}.bin", seed % 100_000), &bytes);
            let h1 = crate::media::hash_file_md5(&path).unwrap();
            let h2 = crate::media::hash_file_md5(&path).unwrap();
            prop_assert_eq!(&h1, &h2);
            prop_assert_eq!(h1.len(), 32);
            prop_assert!(h1.chars().all(|c| c.is_ascii_digit() || ('a'..='f').contains(&c)), "hash={}", h1);
            if bytes != other {
                let path2 = prop_tmp_bytes(&format!("md5b-{}.bin", seed % 100_000), &other);
                let h3 = crate::media::hash_file_md5(&path2).unwrap();
                prop_assert_ne!(&h1, &h3);
            }
        }

        #[test]
        fn prop_hash_file_md5_known_vectors(choice in 0u8..3) {
            let (data, expected): (&[u8], &str) = match choice {
                0 => (b"", "d41d8cd98f00b204e9800998ecf8427e"),
                1 => (b"abc", "900150983cd24fb0d6963f7d28e17f72"),
                _ => (
                    b"The quick brown fox jumps over the lazy dog",
                    "9e107d9d372bb6826bd81d3542a419d6",
                ),
            };
            let path = prop_tmp_bytes(&format!("md5vec-{}.bin", choice), data);
            let got = crate::media::hash_file_md5(&path).unwrap();
            prop_assert_eq!(got.as_str(), expected);
        }

        #[test]
        fn prop_valid_chunk_id_matches_spec(
            s in prop::collection::vec(any::<char>(), 0..40)
                .prop_map(|v: Vec<char>| v.into_iter().collect::<String>()),
        ) {
            let expected = s.len() == 36
                && s.chars()
                    .all(|c| c == '-' || c.is_ascii_digit() || ('a'..='f').contains(&c));
            prop_assert_eq!(valid_chunk_id(&s), expected, "s={:?}", s);
        }

        #[test]
        fn prop_valid_chunk_id_generated_and_mutated(length_delta in -2i32..3, uppercase in any::<bool>()) {
            let bytes: Vec<u8> = (0..16u8).map(|i| i.wrapping_mul(37)).collect();
            let h: String = bytes.iter().map(|b| format!("{:02x}", b)).collect();
            let id = format!(
                "{}-{}-{}-{}-{}",
                &h[0..8], &h[8..12], &h[12..16], &h[16..20], &h[20..32]
            );
            prop_assert!(valid_chunk_id(&id));
            if uppercase {
                let mut chars: Vec<char> = id.chars().collect();
                if let Some(pos) = chars.iter().position(|c| ('a'..='f').contains(c)) {
                    chars[pos] = chars[pos].to_ascii_uppercase();
                    let mutated: String = chars.into_iter().collect();
                    prop_assert!(!valid_chunk_id(&mutated), "mutated={}", mutated);
                }
            }
            let mut sized = id.clone();
            if length_delta > 0 {
                for _ in 0..length_delta {
                    sized.push('a');
                }
            } else {
                for _ in 0..(-length_delta) {
                    sized.pop();
                }
            }
            if length_delta != 0 {
                prop_assert!(!valid_chunk_id(&sized), "sized={}", sized);
            }
        }

        #[test]
        fn prop_fnmatch_glob_invariants(
            name in prop::collection::vec(
                prop::sample::select(vec!['a', 'b', '1', '_']),
                0..12,
            ).prop_map(|v: Vec<char>| v.into_iter().collect::<String>()),
            digit in 0u8..10,
            letter in prop::sample::select(vec!['a', 'x', 'Z']),
        ) {
            let pat_star_prefix = format!("*{}", name);
            let pat_star_suffix = format!("{}*", name);
            let pat_star_both = format!("*{}*", name);
            let pat_questions = "?".repeat(name.chars().count());
            let dch = (b'0' + digit) as char;
            let x_digit = format!("x_{}", dch);
            let x_letter = format!("x_{}", letter);
            prop_assert!(fnmatch_name(&name, &name));
            prop_assert!(fnmatch_name("*", &name));
            prop_assert!(fnmatch_name(&pat_star_prefix, &name));
            prop_assert!(fnmatch_name(&pat_star_suffix, &name));
            prop_assert!(fnmatch_name(&pat_star_both, &name));
            prop_assert!(fnmatch_name(&pat_questions, &name));
            prop_assert!(fnmatch_name(&x_digit, &x_digit));
            prop_assert!(fnmatch_name("x_[0-9]", &x_digit));
            prop_assert!(!fnmatch_name("x_[0-9]", &x_letter));
            prop_assert!(fnmatch_name("x_[!0-9]", &x_letter));
            prop_assert!(!fnmatch_name("x_[!0-9]", &x_digit));
            if !name.is_empty() {
                let wrong_first = if name.starts_with('~') { '#' } else { '~' };
                let mutated = format!("{}{}", wrong_first, &name[name.char_indices().nth(1).map(|(i, _)| i).unwrap_or(name.len())..]);
                prop_assert!(!fnmatch_name(&mutated, &name), "mutated={:?} name={:?}", mutated, name);
            }
        }
    }

    // --- proptest: implication expansion closure / cycles / seeding ---

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(48))]

        #[test]
        fn prop_implication_expansion_closure_and_cycles(
            specs in prop::collection::vec((0u8..7, 0u8..6, 1u8..7), 0..7),
            mask in any::<u32>(),
            extra_ears in any::<bool>(),
        ) {
            let name_by_id: HashMap<i32, String> = [
                (1, "cat_ears"),
                (2, "human"),
                (3, "animal_humanoid"),
                (4, "striped_socks"),
                (5, "nekomimi"),
                (6, "new_ears"),
            ]
            .iter()
            .map(|(id, n)| (*id, n.to_string()))
            .collect();
            let rules: Vec<PreviewImplicationRule> = specs
                .iter()
                .map(|(tc, pc, imp)| {
                    let target_ids = match tc {
                        1 => vec![1],
                        2 => vec![2],
                        3 => vec![3],
                        4 => vec![4],
                        5 => vec![5],
                        6 => vec![6],
                        _ => vec![],
                    };
                    let patterns = match pc {
                        1 => vec!["*_ears".to_string()],
                        2 => vec!["*_socks".to_string()],
                        3 => vec!["human".to_string()],
                        4 => vec!["*".to_string()],
                        5 => vec!["*_tag".to_string()],
                        _ => vec![],
                    };
                    PreviewImplicationRule {
                        target_ids,
                        patterns,
                        implied_ids: vec![*imp as i32],
                    }
                })
                .collect();
            let initial_ids: HashSet<i32> = (1..=6)
                .filter(|id| mask & (1u32 << (id - 1)) != 0)
                .collect();
            let mut initial_names: HashSet<String> = initial_ids
                .iter()
                .filter_map(|id| name_by_id.get(id).cloned())
                .collect();
            if extra_ears {
                initial_names.insert("fresh_ears".to_string());
            }

            // Preview (name-aware) expansion.
            let add = expand_preview_implications(&initial_ids, &initial_names, &rules, &name_by_id);
            let add_ids: Vec<i32> = add.iter().map(|(id, _)| *id).collect();
            let add_set: HashSet<i32> = add_ids.iter().copied().collect();
            prop_assert_eq!(add_set.len(), add_ids.len(), "preview additions must be unique: {:?}", add_ids);
            prop_assert!(add_set.is_disjoint(&initial_ids), "preview re-added initial {:?}", add_ids);
            for (id, groups) in &add {
                prop_assert!(name_by_id.contains_key(id));
                prop_assert!(!initial_names.contains(&name_by_id[id].to_lowercase()));
                prop_assert!(!groups.is_empty());
                prop_assert!(groups.iter().all(|g| !g.is_empty()));
            }
            // Closure: re-expanding from initial+additions adds nothing new.
            let ids2: HashSet<i32> = initial_ids.union(&add_set).copied().collect();
            let mut names2 = initial_names.clone();
            for id in &add_set {
                names2.insert(name_by_id[id].to_lowercase());
            }
            let add2 = expand_preview_implications(&ids2, &names2, &rules, &name_by_id);
            prop_assert!(
                add2.iter().all(|(id, _)| !ids2.contains(id)),
                "preview closure additions: {:?}",
                add2
            );

            // Commit (two-phase) expansion, unseeded.
            let cadd = expand_implications_with_sources(
                &initial_ids,
                &HashSet::new(),
                None,
                &rules,
                &name_by_id,
            );
            let cids: Vec<i32> = cadd.iter().map(|(id, _)| *id).collect();
            let cset: HashSet<i32> = cids.iter().copied().collect();
            prop_assert_eq!(cset.len(), cids.len(), "commit additions must be unique: {:?}", cids);
            prop_assert!(cset.is_disjoint(&initial_ids));
            let cids2: HashSet<i32> = initial_ids.union(&cset).copied().collect();
            let cadd2 = expand_implications_with_sources(
                &cids2,
                &HashSet::new(),
                None,
                &rules,
                &name_by_id,
            );
            prop_assert!(
                cadd2.iter().all(|(id, _)| !cids2.contains(id)),
                "commit closure additions: {:?}",
                cadd2
            );
        }

        #[test]
        fn prop_new_proposed_name_triggers_pattern_rules(
            suffix in prop::sample::select(vec!["ears", "socks", "tail"]),
            with_new in any::<bool>(),
            target_mode in any::<bool>(),
        ) {
            let name_by_id: HashMap<i32, String> = [
                (1, "plain_tag".to_string()),
                (5, "nekomimi".to_string()),
            ]
            .into_iter()
            .collect();
            let pattern = format!("*_{}", suffix);
            let rules = vec![PreviewImplicationRule {
                target_ids: if target_mode { vec![1] } else { vec![] },
                patterns: vec![pattern],
                implied_ids: vec![5],
            }];
            let initial_ids: HashSet<i32> = [1].into_iter().collect();
            let mut initial_names: HashSet<String> = ["plain_tag".to_string()].into_iter().collect();
            if with_new {
                initial_names.insert(format!("new_{}", suffix));
            }
            let expected: Vec<i32> = if with_new { vec![5] } else { vec![] };
            let preview = expand_preview_implications(&initial_ids, &initial_names, &rules, &name_by_id);
            prop_assert_eq!(
                preview.iter().map(|(id, _)| *id).collect::<Vec<_>>(),
                expected.clone(),
                "preview with_new={} target_mode={}",
                with_new,
                target_mode
            );
            // Commit-time: the proposed tag has just been created (id 1 is
            // the base tag; the pattern name arrives via extra_names).
            let extra: HashSet<String> = if with_new {
                [format!("new_{}", suffix)].into_iter().collect()
            } else {
                HashSet::new()
            };
            let commit = expand_implications_with_sources(
                &initial_ids,
                &extra,
                None,
                &rules,
                &name_by_id,
            );
            prop_assert_eq!(
                commit.iter().map(|(id, _)| *id).collect::<Vec<_>>(),
                expected,
                "commit with_new={} target_mode={}",
                with_new,
                target_mode
            );
        }

        #[test]
        fn prop_seed_chain_phase_behavior(
            chain_extra in 0i32..5,
            seed_choice in 0u8..4,
        ) {
            let chain_len = (chain_extra + 2) as usize;
            let seed_id = 1i32;
            let chain: Vec<i32> = (0..chain_len).map(|i| 10 + i as i32).collect();
            let other_id = 20i32;
            let other_implied = 21i32;
            let mut name_by_id: HashMap<i32, String> = HashMap::new();
            for id in std::iter::once(seed_id)
                .chain(chain.iter().copied())
                .chain([other_id, other_implied])
            {
                name_by_id.insert(id, format!("t{}", id));
            }
            let mut rules = vec![PreviewImplicationRule {
                target_ids: vec![seed_id],
                patterns: vec![],
                implied_ids: vec![chain[0]],
            }];
            for w in chain.windows(2) {
                rules.push(PreviewImplicationRule {
                    target_ids: vec![w[0]],
                    patterns: vec![],
                    implied_ids: vec![w[1]],
                });
            }
            rules.push(PreviewImplicationRule {
                target_ids: vec![other_id],
                patterns: vec![],
                implied_ids: vec![other_implied],
            });
            let initial_ids: HashSet<i32> = [seed_id, other_id].into_iter().collect();

            let seed_names = |id: i32| -> HashSet<String> {
                [name_by_id[&id].clone()].into_iter().collect()
            };
            let (seed, expected): (Option<HashSet<String>>, Vec<i32>) = match seed_choice {
                0 => (Some(seed_names(seed_id)), chain.clone()),
                1 => (Some(seed_names(other_id)), vec![other_implied]),
                2 => (Some(HashSet::new()), vec![]),
                _ => (Some(["t999".to_string()].into_iter().collect()), vec![]),
            };
            let seeded = expand_implications_with_sources(
                &initial_ids,
                &HashSet::new(),
                seed.as_ref(),
                &rules,
                &name_by_id,
            );
            prop_assert_eq!(
                seeded.iter().map(|(id, _)| *id).collect::<Vec<_>>(),
                expected,
                "seed_choice={}",
                seed_choice
            );
            // Unseeded, every rule fires. The chain advances one phase per
            // depth pass and the unrelated rule fires in the first pass,
            // so the order is [chain0, other, chain1, chain2, ...].
            let plain = expand_implications_with_sources(
                &initial_ids,
                &HashSet::new(),
                None,
                &rules,
                &name_by_id,
            );
            let mut expect_all = vec![chain[0], other_implied];
            expect_all.extend(chain[1..].iter().copied());
            prop_assert_eq!(
                plain.iter().map(|(id, _)| *id).collect::<Vec<_>>(),
                expect_all
            );
        }
    }

    // --- proptest: date bounds / automatic fallback (resolve_date) ---

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(48))]

        #[test]
        fn prop_candidate_implies_explicit_for_arbitrary_strings(
            s in prop::collection::vec(any::<char>(), 0..40)
                .prop_map(|v: Vec<char>| v.into_iter().collect::<String>()),
        ) {
            if let Some(cand) = parse_candidate_ts(&s) {
                prop_assert_eq!(parse_ts(&s), Some(cand), "input={:?}", s);
            }
        }

        #[test]
        fn prop_candidate_bounds_by_year_category(
            y in 1800i32..2201,
            mo in 1u32..13,
            d in 1u32..29,
            h in 0u32..24,
            mi in 0u32..60,
            se in 0u32..60,
            kind in 0u8..4,
        ) {
            let now_year = Utc::now().year();
            let (year, expect_candidate) = match kind {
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
            let s = format!("{:04}-{:02}-{:02}T{:02}:{:02}:{:02}Z", year, mo, day, h, mi, se);
            let explicit = parse_ts(&s).expect("valid components parse explicitly");
            prop_assert_eq!(explicit.year(), year);
            prop_assert_eq!(explicit.month(), mo);
            prop_assert_eq!(explicit.day(), day);
            let cand = parse_candidate_ts(&s);
            if expect_candidate {
                prop_assert_eq!(cand, Some(explicit), "input={}", s);
            } else {
                prop_assert_eq!(cand, None, "input={}", s);
            }
        }

        #[test]
        fn prop_parse_ts_generated_formats(
            y in 1800i32..2201,
            mo in 1u32..13,
            d in 1u32..29,
            h in 0u32..24,
            mi in 0u32..60,
            se in 0u32..60,
            variant in 0u8..6,
        ) {
            let (s, time) = match variant {
                0 => (format!("{:04}-{:02}-{:02}", y, mo, d), (0, 0, 0)),
                1 => (format!("{:04}-{:02}-{:02}T{:02}:{:02}", y, mo, d, h, mi), (h, mi, 0)),
                2 => (
                    format!("{:04}-{:02}-{:02} {:02}:{:02}:{:02}", y, mo, d, h, mi, se),
                    (h, mi, se),
                ),
                3 => (format!("{:04}{:02}{:02}", y, mo, d), (0, 0, 0)),
                4 => (
                    format!("{:04}{:02}{:02}T{:02}{:02}{:02}", y, mo, d, h, mi, se),
                    (h, mi, se),
                ),
                _ => (format!("{:02}/{:02}/{:04}", mo, d, y), (0, 0, 0)),
            };
            let (eh, emi, ese) = time;
            let dt = parse_ts(&s).expect("generated format parses");
            prop_assert_eq!((dt.year(), dt.month(), dt.day()), (y, mo, d), "input={}", s);
            prop_assert_eq!((dt.hour(), dt.minute(), dt.second()), (eh, emi, ese), "input={}", s);
        }

        #[test]
        fn prop_parse_ts_invalid_components_rejected(
            y in 1900i32..2101,
            mo in 1u32..13,
            d in 1u32..29,
            h in 0u32..24,
            mi in 0u32..60,
            se in 0u32..60,
            kind in 0u8..6,
        ) {
            let s = match kind {
                0 => format!("{:04}-00-{:02}", y, d),
                1 => format!("{:04}-13-{:02}", y, d),
                2 => format!("{:04}-{:02}-00", y, mo),
                3 => format!("{:04}-{:02}-32", y, mo),
                4 => format!("{:04}-{:02}-{:02}T24:{:02}:{:02}", y, mo, d, mi, se),
                _ => format!("{:04}-{:02}-{:02}T{:02}:60:{:02}", y, mo, d, h, se),
            };
            prop_assert_eq!(parse_ts(&s), None, "input={}", s);
            prop_assert_eq!(parse_candidate_ts(&s), None, "input={}", s);
        }

        #[test]
        fn prop_resolve_date_priority_and_fallback(
            explicit_c in 0u8..5,
            booru_c in 0u8..5,
            sidecar_c in 0u8..5,
            client_c in 0u8..5,
            embedded in any::<bool>(),
            oob_future in any::<bool>(),
            vy in 1971i32..2025,
            vmo in 1u32..13,
            vd in 1u32..29,
        ) {
            let valid_s = format!("{:04}-{:02}-{:02}T12:30:45Z", vy, vmo, vd);
            let oob_year = if oob_future { 2099 } else { 1890 };
            let oob_s = format!("{:04}-01-15T12:00:00Z", oob_year);
            let pick = |c: u8| -> Option<String> {
                match c {
                    0 => None,
                    1 => Some("   ".to_string()),
                    2 => Some("garbage".to_string()),
                    3 => Some(oob_s.clone()),
                    _ => Some(valid_s.clone()),
                }
            };
            let (explicit, booru, sidecar, client) = (
                pick(explicit_c),
                pick(booru_c),
                pick(sidecar_c),
                pick(client_c),
            );
            let embedded_dt = if embedded {
                Some(parse_candidate_ts(&valid_s).unwrap())
            } else {
                None
            };
            let result = resolve_date(
                explicit.as_deref(),
                booru.as_deref(),
                sidecar.as_deref(),
                embedded_dt,
                client.as_deref(),
            );
            // Expected origin under the documented priority.
            let expected: Result<&str, ()> = if explicit_c == 2 {
                Err(())
            } else if explicit_c == 3 || explicit_c == 4 {
                Ok("explicit")
            } else if booru_c == 4 {
                Ok("booru")
            } else if sidecar_c == 4 {
                Ok("sidecar")
            } else if embedded {
                Ok("exif")
            } else if client_c == 4 {
                Ok("client")
            } else {
                Ok("default")
            };
            match (result, expected) {
                (Err((status, _detail)), Err(())) => {
                    prop_assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
                }
                (Ok((iso, origin)), Ok(exp_origin)) => {
                    prop_assert_eq!(origin.as_str(), exp_origin);
                    if exp_origin == "default" {
                        prop_assert!(parse_ts(&iso).is_some());
                    } else {
                        let exp_dt = match exp_origin {
                            "explicit" => {
                                if explicit_c == 3 {
                                    parse_ts(&oob_s).unwrap()
                                } else {
                                    parse_ts(&valid_s).unwrap()
                                }
                            }
                            "exif" => embedded_dt.unwrap(),
                            _ => parse_candidate_ts(&valid_s).unwrap(),
                        };
                        prop_assert_eq!(iso, iso_of(&exp_dt), "origin={}", exp_origin);
                    }
                }
                (got, exp) => {
                    prop_assert!(false, "got={:?} exp={:?} choices e{} b{} s{} c{} emb{}",
                        got.map(|(i, o)| (i.len(), o)), exp,
                        explicit_c, booru_c, sidecar_c, client_c, embedded);
                }
            }
        }
    }

    // --- proptest: sidecar matching rules (via parse_sidecars) ---

    fn prop_settings(seed: u32) -> crate::config::Settings {
        let dir = std::env::temp_dir().join(format!(
            "blombooru-prop-settings-{}-{}",
            std::process::id(),
            seed % 100_000
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        crate::config::Settings::load_at(dir)
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(40))]

        #[test]
        fn prop_sidecar_exact_beats_stem_case_insensitive(
            seed in any::<u32>(),
            base in prop::collection::vec(
                prop::sample::select(vec!['a', 'b', 'c', '1', '2', '_']),
                3..12,
            ).prop_map(|v: Vec<char>| v.into_iter().collect::<String>()),
            case_mode in 0u8..3,
            stem_first in any::<bool>(),
            present in 0u8..4,
        ) {
            let apply_case = |s: &str| -> String {
                match case_mode {
                    0 => s.to_lowercase(),
                    1 => s.to_uppercase(),
                    _ => {
                        let mut cs = s.chars();
                        match cs.next() {
                            Some(f) => f.to_uppercase().collect::<String>() + cs.as_str(),
                            None => String::new(),
                        }
                    }
                }
            };
            let exact_desc = format!("exact{}", seed % 100_000);
            let stem_desc = format!("stem{}", seed % 100_000);
            let sib = |name: String, desc: &str| -> (String, Vec<u8>) {
                (
                    name,
                    serde_json::to_vec(&json!({"category": "danbooru", "description": desc})).unwrap(),
                )
            };
            let exact = sib(apply_case(&format!("{}.png.json", base)), &exact_desc);
            let stem = sib(apply_case(&format!("{}.json", base)), &stem_desc);
            let wrong = sib(
                apply_case(&format!("{}_other.json", base)),
                "wrongdesc",
            );
            let mut siblings: Vec<(String, Vec<u8>)> = match present {
                0 => vec![exact.clone(), stem.clone()],
                1 => vec![exact.clone()],
                2 => vec![stem.clone()],
                _ => vec![wrong],
            };
            if stem_first {
                siblings.reverse();
            }
            let settings = prop_settings(seed);
            let media_name = format!("{}.png", base);
            let media = Path::new(&media_name);
            let parsed = crate::sidecar_parsers::parse_sidecars(media, &siblings, &settings);
            match present {
                0 | 1 => {
                    prop_assert_eq!(parsed.parser_name.as_deref(), Some("gallery-dl"));
                    prop_assert_eq!(parsed.description.as_deref(), Some(exact_desc.as_str()));
                }
                2 => {
                    prop_assert_eq!(parsed.parser_name.as_deref(), Some("gallery-dl"));
                    prop_assert_eq!(parsed.description.as_deref(), Some(stem_desc.as_str()));
                }
                _ => {
                    prop_assert_ne!(parsed.parser_name.as_deref(), Some("gallery-dl"));
                    prop_assert!(parsed.description.as_deref() != Some("wrongdesc"));
                }
            }
            let _ = std::fs::remove_dir_all(&settings.base_dir);
        }
    }
}
