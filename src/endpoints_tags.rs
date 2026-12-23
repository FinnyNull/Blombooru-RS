//! Missing P0/P1 tag, tag-implication, search and description-preview
//! endpoints. Shapes, validation and admin/read gating mirror the upstream
//! Python routes (`tags.py`, `tag_implications.py`, `search.py`,
//! `media/crud.py` preview) and the existing Rust helpers:
//! reads use `crate::api::check_read_access`, writes use
//! `crate::write::require_write_admin` (upstream `require_admin_mode`).
//! All SQL uses the verbatim upstream schema (`blombooru_tags`,
//! `blombooru_tag_aliases`, `blombooru_tag_implications`,
//! `blombooru_implication_targets`, `blombooru_implication_implied`,
//! `blombooru_media_tags`).

use crate::api::{check_read_access, pool};
use crate::auth;
use crate::search::{self, Bind};
use crate::AppState;
use axum::extract::{Path, Query, State};
use axum::http::{header, HeaderMap, StatusCode, Uri};
use axum::response::{IntoResponse, Response};
use axum::Json;
use chrono::{DateTime, Utc};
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

fn err_owned(status: StatusCode, detail: String) -> Response {
    (status, Json(json!({"detail": detail}))).into_response()
}

async fn admin(
    state: &Arc<AppState>,
    headers: &HeaderMap,
    params: &HashMap<String, String>,
) -> Result<String, Response> {
    crate::write::require_write_admin(state, headers, params).await
}

const CATEGORIES: &[&str] = &["general", "artist", "character", "copyright", "meta"];

fn fmt_ts(dt: &DateTime<Utc>) -> String {
    dt.format("%Y-%m-%dT%H:%M:%S%.3f+00:00").to_string()
}

/// Upstream `normalize_tag_rating`: None/"none"/"" -> NULL.
fn normalize_tag_rating(v: Option<&str>) -> Result<Option<&'static str>, Response> {
    match v {
        None => Ok(None),
        Some(s) => match s.trim().to_lowercase().as_str() {
            "none" | "" => Ok(None),
            "safe" => Ok(Some("safe")),
            "questionable" => Ok(Some("questionable")),
            "explicit" => Ok(Some("explicit")),
            other => Err(err_owned(
                StatusCode::BAD_REQUEST,
                format!(
                    "Invalid Tag Rating: '{}'. Accepted values: 'none', 'safe', 'questionable', 'explicit'.",
                    other
                ),
            )),
        },
    }
}

// ---------------------------------------------------------------------------
// Tag loading helpers
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
struct TagLite {
    id: i32,
    name: String,
    category: String,
    rating: Option<String>,
    post_count: i32,
    created_at: Option<DateTime<Utc>>,
}

const TAG_SELECT: &str = "SELECT id, name, category::text AS category, rating::text AS rating, \
     COALESCE(post_count, 0) AS post_count, created_at FROM blombooru_tags";

type TagTuple = (
    i32,
    String,
    String,
    Option<String>,
    i32,
    Option<DateTime<Utc>>,
);

fn tuple_to_tag(t: TagTuple) -> TagLite {
    TagLite {
        id: t.0,
        name: t.1,
        category: t.2,
        rating: t.3,
        post_count: t.4,
        created_at: t.5,
    }
}

fn tag_to_json(t: &TagLite) -> Value {
    json!({
        "id": t.id,
        "name": t.name,
        "category": t.category,
        "rating": t.rating.clone().unwrap_or_else(|| "none".into()),
        "post_count": t.post_count,
        "created_at": t.created_at.as_ref().map(fmt_ts),
    })
}

/// Tags keyed by lower-cased name, chunked at 500 like upstream.
async fn load_tags_by_lower(pool: &PgPool, lowers: &[String]) -> HashMap<String, TagLite> {
    let mut out: HashMap<String, TagLite> = HashMap::new();
    for chunk in lowers.chunks(500) {
        if chunk.is_empty() {
            continue;
        }
        let rows: Vec<TagTuple> =
            sqlx::query_as(&format!("{} WHERE lower(name) = ANY($1)", TAG_SELECT))
                .bind(chunk)
                .fetch_all(pool)
                .await
                .unwrap_or_default();
        for r in rows {
            let t = tuple_to_tag(r);
            out.insert(t.name.to_lowercase(), t);
        }
    }
    out
}

async fn load_all_tags(pool: &PgPool) -> Vec<TagLite> {
    let rows: Vec<TagTuple> = sqlx::query_as(TAG_SELECT)
        .fetch_all(pool)
        .await
        .unwrap_or_default();
    rows.into_iter().map(tuple_to_tag).collect()
}

/// alias_name (lower) -> target tag name (DB casing), like upstream
/// `resolve_aliases`.
async fn load_alias_map(pool: &PgPool, lowers: &[String]) -> HashMap<String, String> {
    let mut out: HashMap<String, String> = HashMap::new();
    for chunk in lowers.chunks(500) {
        if chunk.is_empty() {
            continue;
        }
        let rows: Vec<(String, String)> = sqlx::query_as(
            "SELECT a.alias_name, t.name FROM blombooru_tag_aliases a \
             JOIN blombooru_tags t ON t.id = a.target_tag_id \
             WHERE lower(a.alias_name) = ANY($1)",
        )
        .bind(chunk)
        .fetch_all(pool)
        .await
        .unwrap_or_default();
        for (alias, target) in rows {
            out.insert(alias.to_lowercase(), target);
        }
    }
    out
}

// ---------------------------------------------------------------------------
// fnmatch + implication expansion (pure logic)
// ---------------------------------------------------------------------------

/// fnmatch-style glob (`*`, `?`, `[...]` classes with `!` negation),
/// case-sensitive; callers pass already-lowercased inputs like upstream
/// (`fnmatch.fnmatch(name, pat)` on lower-cased names/patterns).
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

#[derive(Debug, Clone)]
struct RuleLite {
    id: i32,
    target_ids: Vec<i32>,
    patterns: Vec<String>,
    implied_ids: Vec<i32>,
}

/// Read-only view over an implication rule so expansion can run directly on
/// a cached catalog without deep-cloning every rule first.
trait RuleView {
    fn id(&self) -> i32;
    fn target_ids(&self) -> &[i32];
    fn patterns(&self) -> &[String];
    fn implied_ids(&self) -> &[i32];
}

impl RuleView for RuleLite {
    fn id(&self) -> i32 {
        self.id
    }
    fn target_ids(&self) -> &[i32] {
        &self.target_ids
    }
    fn patterns(&self) -> &[String] {
        &self.patterns
    }
    fn implied_ids(&self) -> &[i32] {
        &self.implied_ids
    }
}

struct BorrowedRule<'a> {
    id: i32,
    target_ids: &'a [i32],
    patterns: &'a [String],
    implied_ids: &'a [i32],
}

impl RuleView for BorrowedRule<'_> {
    fn id(&self) -> i32 {
        self.id
    }
    fn target_ids(&self) -> &[i32] {
        self.target_ids
    }
    fn patterns(&self) -> &[String] {
        self.patterns
    }
    fn implied_ids(&self) -> &[i32] {
        self.implied_ids
    }
}

async fn load_rules(pool: &PgPool) -> Vec<RuleLite> {
    let pattern_rows: Vec<(i32, Option<Value>)> = sqlx::query_as(
        "SELECT id, target_tag_patterns FROM blombooru_tag_implications ORDER BY id",
    )
    .fetch_all(pool)
    .await
    .unwrap_or_default();
    let mut patterns_by_id: HashMap<i32, Vec<String>> = HashMap::new();
    let mut order: Vec<i32> = Vec::new();
    for (id, pats) in pattern_rows {
        order.push(id);
        let pats: Vec<String> = pats
            .and_then(|v| v.as_array().cloned())
            .map(|a| {
                a.iter()
                    .filter_map(Value::as_str)
                    .map(|s| s.trim().to_lowercase())
                    .filter(|s| !s.is_empty())
                    .collect()
            })
            .unwrap_or_default();
        patterns_by_id.insert(id, pats);
    }
    let mut targets_by_id: HashMap<i32, Vec<i32>> = HashMap::new();
    let target_rows: Vec<(i32, i32)> =
        sqlx::query_as("SELECT implication_id, tag_id FROM blombooru_implication_targets")
            .fetch_all(pool)
            .await
            .unwrap_or_default();
    for (imp_id, tag_id) in target_rows {
        targets_by_id.entry(imp_id).or_default().push(tag_id);
    }
    let mut implied_by_id: HashMap<i32, Vec<i32>> = HashMap::new();
    let implied_rows: Vec<(i32, i32)> =
        sqlx::query_as("SELECT implication_id, tag_id FROM blombooru_implication_implied")
            .fetch_all(pool)
            .await
            .unwrap_or_default();
    for (imp_id, tag_id) in implied_rows {
        implied_by_id.entry(imp_id).or_default().push(tag_id);
    }
    let mut out = Vec::new();
    for id in order {
        let targets = targets_by_id.remove(&id).unwrap_or_default();
        let patterns = patterns_by_id.remove(&id).unwrap_or_default();
        let implied = implied_by_id.remove(&id).unwrap_or_default();
        if (!targets.is_empty() || !patterns.is_empty()) && !implied.is_empty() {
            out.push(RuleLite {
                id,
                target_ids: targets,
                patterns,
                implied_ids: implied,
            });
        }
    }
    out
}

/// Upstream `_build_rule_trigger_groups`.
fn build_rule_trigger_groups(
    base_names: &[String],
    patterns: &[String],
    active_names: &HashSet<String>,
) -> Vec<Vec<String>> {
    if patterns.is_empty() {
        let mut group: Vec<String> = base_names
            .iter()
            .cloned()
            .collect::<HashSet<_>>()
            .into_iter()
            .collect();
        group.sort();
        return if group.is_empty() {
            Vec::new()
        } else {
            vec![group]
        };
    }
    let mut pattern_matches_list: Vec<Vec<String>> = Vec::new();
    for pat in patterns {
        let pat_l = pat.to_lowercase();
        let mut matched: Vec<String> = active_names
            .iter()
            .filter(|n| fnmatch_name(&pat_l, &n.to_lowercase()))
            .cloned()
            .collect();
        if matched.is_empty() {
            return Vec::new();
        }
        matched.sort();
        pattern_matches_list.push(matched);
    }
    let total: usize = pattern_matches_list.iter().map(|m| m.len()).product();
    let base_set: HashSet<String> = base_names.iter().cloned().collect();
    if total <= 16 {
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
            let mut g: Vec<String> = set.into_iter().collect();
            g.sort();
            if !g.is_empty() && !groups.contains(&g) {
                groups.push(g);
            }
        }
        groups
    } else {
        let mut set = base_set;
        for matched in &pattern_matches_list {
            set.extend(matched.iter().cloned());
        }
        let mut g: Vec<String> = set.into_iter().collect();
        g.sort();
        if g.is_empty() {
            Vec::new()
        } else {
            vec![g]
        }
    }
}

/// Upstream `_expand_implications_with_sources` core (DB-free).
/// `initial_names_lower` are alias-resolved, lower-cased tag names (may
/// include names with no Tag row — upstream `extra_names`).
/// `seed_lower`, when present, restricts firing to groups touching a seed
/// (the seed set grows with newly implied tags, as upstream).
/// Returns (sorted implied tag names, implied_by keyed by implied name).
fn expand_pure<R: RuleView>(
    initial_names_lower: &HashSet<String>,
    seed_lower: Option<&HashSet<String>>,
    rules: &[R],
    name_by_id: &HashMap<i32, String>,
    max_depth: usize,
) -> (Vec<String>, HashMap<String, Vec<Vec<String>>>) {
    expand_pure_with(
        initial_names_lower,
        seed_lower,
        rules,
        name_by_id,
        None,
        max_depth,
    )
}

/// Same as [`expand_pure`], but callers resolving many items against one
/// catalog can reuse a precomputed lowercase-name -> id map.
fn expand_pure_with<R: RuleView>(
    initial_names_lower: &HashSet<String>,
    seed_lower: Option<&HashSet<String>>,
    rules: &[R],
    name_by_id: &HashMap<i32, String>,
    lower_to_id: Option<&HashMap<String, i32>>,
    max_depth: usize,
) -> (Vec<String>, HashMap<String, Vec<Vec<String>>>) {
    if initial_names_lower.is_empty() {
        return (Vec::new(), HashMap::new());
    }
    let mut eligible: Option<HashSet<String>> =
        seed_lower.map(|s| s.iter().map(|x| x.trim().to_lowercase()).collect());
    if let Some(e) = &eligible {
        if e.is_empty() {
            return (Vec::new(), HashMap::new());
        }
    }
    let lower_to_id_owned: HashMap<String, i32>;
    let lower_to_id: &HashMap<String, i32> = match lower_to_id {
        Some(map) => map,
        None => {
            lower_to_id_owned = name_by_id
                .iter()
                .map(|(id, n)| (n.to_lowercase(), *id))
                .collect();
            &lower_to_id_owned
        }
    };
    let mut active_ids: HashSet<i32> = HashSet::new();
    let mut active_names: HashSet<String> = HashSet::new();
    for n in initial_names_lower {
        if let Some(id) = lower_to_id.get(n) {
            active_ids.insert(*id);
            if let Some(actual) = name_by_id.get(id) {
                active_names.insert(actual.clone());
            }
        } else {
            active_names.insert(n.clone());
        }
    }
    let initial_ids: HashSet<i32> = active_ids.clone();
    let mut implied_by: HashMap<String, Vec<Vec<String>>> = HashMap::new();
    let mut ancestors: HashMap<String, HashSet<String>> = HashMap::new();
    let mut applied: HashSet<i32> = HashSet::new();

    for _depth in 0..max_depth {
        let mut newly_implied_ids: HashSet<i32> = HashSet::new();
        let mut added_any_attribution = false;
        for rule in rules {
            if applied.contains(&rule.id()) {
                continue;
            }
            // Firing conditions (upstream): target-tag rules need every
            // target active; pattern constraints need a match per pattern.
            if !rule.target_ids().is_empty()
                && !rule.target_ids().iter().all(|t| active_ids.contains(t))
            {
                continue;
            }
            if !rule.patterns().is_empty()
                && !rule.patterns().iter().all(|pat| {
                    let pat_l = pat.to_lowercase();
                    active_names
                        .iter()
                        .any(|n| fnmatch_name(&pat_l, &n.to_lowercase()))
                })
            {
                continue;
            }
            if rule.target_ids().is_empty() && rule.patterns().is_empty() {
                continue;
            }
            let base_names: Vec<String> = rule
                .target_ids()
                .iter()
                .filter_map(|t| name_by_id.get(t).cloned())
                .collect();
            let mut groups = build_rule_trigger_groups(&base_names, rule.patterns(), &active_names);
            if let Some(elig) = &eligible {
                groups.retain(|g| g.iter().any(|n| elig.contains(&n.to_lowercase())));
            }
            if groups.is_empty() {
                continue;
            }
            applied.insert(rule.id());
            let mut rule_ancestors: HashSet<String> = HashSet::new();
            for grp in &groups {
                for trig in grp {
                    rule_ancestors.insert(trig.clone());
                    if let Some(a) = ancestors.get(trig) {
                        rule_ancestors.extend(a.iter().cloned());
                    }
                }
            }
            for iid in rule.implied_ids() {
                let Some(iname) = name_by_id.get(iid) else {
                    continue;
                };
                if initial_ids.contains(iid) || initial_names_lower.contains(&iname.to_lowercase())
                {
                    continue;
                }
                if rule_ancestors.contains(iname) {
                    continue;
                }
                newly_implied_ids.insert(*iid);
                if let Some(elig) = eligible.as_mut() {
                    elig.insert(iname.to_lowercase());
                }
                let entry = implied_by.entry(iname.clone()).or_default();
                for grp in &groups {
                    if grp.contains(iname) {
                        continue;
                    }
                    if !entry.contains(grp) {
                        entry.push(grp.clone());
                        added_any_attribution = true;
                    }
                }
                ancestors
                    .entry(iname.clone())
                    .or_default()
                    .extend(rule_ancestors.iter().cloned());
            }
        }
        let new_ids: HashSet<i32> = newly_implied_ids
            .iter()
            .copied()
            .filter(|id| !active_ids.contains(id))
            .collect();
        if new_ids.is_empty() && !added_any_attribution {
            break;
        }
        for id in &newly_implied_ids {
            active_ids.insert(*id);
            if let Some(n) = name_by_id.get(id) {
                active_names.insert(n.clone());
            }
        }
        if new_ids.is_empty() {
            break;
        }
    }
    let mut implied: Vec<String> = active_ids
        .difference(&initial_ids)
        .filter_map(|id| name_by_id.get(id).cloned())
        .filter(|n| !initial_names_lower.contains(&n.to_lowercase()))
        .collect();
    implied.sort();
    (implied, implied_by)
}

type ImpliedToRules = HashMap<i32, Vec<(HashSet<i32>, Vec<String>)>>;

type ImplicationSets = HashMap<i32, (HashSet<i32>, HashSet<String>, HashSet<i32>)>;

type BackfillMeta = HashMap<(i32, i32), (bool, Vec<Vec<i32>>, Option<Value>)>;

/// Structures shared by simulate/backfill (upstream
/// `_load_implication_rule_structures`).
struct ImplStructures {
    id_to_name: HashMap<i32, String>,
    name_to_id_lower: HashMap<String, i32>,
    implied_to_rules: ImpliedToRules,
    pat_matching_tids: HashMap<String, HashSet<i32>>,
}

fn build_structures(tags: &[TagLite], rules: &[RuleLite]) -> ImplStructures {
    let id_to_name: HashMap<i32, String> = tags.iter().map(|t| (t.id, t.name.clone())).collect();
    let name_to_id_lower: HashMap<String, i32> =
        tags.iter().map(|t| (t.name.to_lowercase(), t.id)).collect();
    let mut implied_to_rules: ImpliedToRules = HashMap::new();
    let mut unique_pats: HashSet<String> = HashSet::new();
    for rule in rules {
        unique_pats.extend(rule.patterns.iter().cloned());
        let req_tids: HashSet<i32> = rule.target_ids.iter().copied().collect();
        if req_tids.is_empty() && rule.patterns.is_empty() {
            continue;
        }
        for imp in &rule.implied_ids {
            implied_to_rules
                .entry(*imp)
                .or_default()
                .push((req_tids.clone(), rule.patterns.clone()));
        }
    }
    let mut pat_matching_tids: HashMap<String, HashSet<i32>> = HashMap::new();
    for pat in unique_pats {
        let mut set = HashSet::new();
        for t in tags {
            if fnmatch_name(&pat, &t.name.to_lowercase()) {
                set.insert(t.id);
            }
        }
        pat_matching_tids.insert(pat, set);
    }
    ImplStructures {
        id_to_name,
        name_to_id_lower,
        implied_to_rules,
        pat_matching_tids,
    }
}

/// Upstream `compute_groups_for_tag` inside
/// `_load_implication_rule_structures`.
fn compute_groups_for_tag(
    tid: i32,
    post_tag_ids: &HashSet<i32>,
    st: &ImplStructures,
) -> Vec<Vec<String>> {
    let Some(rules) = st.implied_to_rules.get(&tid) else {
        return Vec::new();
    };
    let other: HashSet<i32> = post_tag_ids.iter().copied().filter(|x| *x != tid).collect();
    if other.is_empty() {
        return Vec::new();
    }
    let mut groups: Vec<Vec<String>> = Vec::new();
    for (req_tids, req_pats) in rules {
        if req_tids.contains(&tid) || !req_tids.iter().all(|t| other.contains(t)) {
            continue;
        }
        let base_names: Vec<String> = req_tids
            .iter()
            .filter_map(|t| st.id_to_name.get(t).cloned())
            .collect();
        if req_pats.is_empty() {
            let mut grp = base_names
                .iter()
                .cloned()
                .collect::<HashSet<_>>()
                .into_iter()
                .collect::<Vec<_>>();
            grp.sort();
            if !grp.is_empty() && !groups.contains(&grp) {
                groups.push(grp);
            }
        } else {
            let pats_ok = req_pats.iter().all(|pat| {
                st.pat_matching_tids
                    .get(pat)
                    .map(|s| !s.is_disjoint(&other))
                    .unwrap_or(false)
            });
            if !pats_ok {
                continue;
            }
            let active_other_names: HashSet<String> = other
                .iter()
                .filter_map(|t| st.id_to_name.get(t).cloned())
                .collect();
            for grp in build_rule_trigger_groups(&base_names, req_pats, &active_other_names) {
                if !grp.is_empty() && !groups.contains(&grp) {
                    groups.push(grp);
                }
            }
        }
    }
    groups
}

fn compute_id_groups_for_tag(
    tid: i32,
    post_tag_ids: &HashSet<i32>,
    st: &ImplStructures,
) -> Vec<Vec<i32>> {
    let mut out: Vec<Vec<i32>> = Vec::new();
    for grp in compute_groups_for_tag(tid, post_tag_ids, st) {
        let mut ids: Vec<i32> = grp
            .iter()
            .filter_map(|n| st.name_to_id_lower.get(&n.to_lowercase()).copied())
            .collect::<HashSet<_>>()
            .into_iter()
            .collect();
        ids.sort();
        if !ids.is_empty() && !out.contains(&ids) {
            out.push(ids);
        }
    }
    out
}

// ---------------------------------------------------------------------------
// Tag rating filter fragment (upstream `apply_tag_rating_filter`)
// ---------------------------------------------------------------------------

/// Returns a WHERE fragment for tag rows (column is `<col>.rating`) or
/// None when unfiltered.
fn tag_rating_fragment(rating: Option<&str>, col: &str, binds: &mut Vec<Bind>) -> Option<String> {
    let raw = rating?;
    if raw.trim().is_empty() {
        return None;
    }
    let raw_list: Vec<String> = raw
        .split(',')
        .map(|r| r.trim().to_lowercase())
        .filter(|r| !r.is_empty())
        .collect();
    if raw_list.is_empty() {
        return None;
    }
    let has_none = raw_list.iter().any(|r| r == "none");
    let valid = search::parse_rating_filter(raw);
    let rating_col = format!("{}.rating::text", col);
    if has_none && valid.is_empty() {
        return Some(format!("{} IS NULL", rating_col));
    }
    if !valid.is_empty() {
        // is_rating_filter_active: restricted unless all 3 allowed.
        if valid.len() >= 3 {
            return None;
        }
        binds.push(Bind::TextArray(valid));
        let p = binds.len();
        return Some(format!(
            "({} IS NULL OR {} = ANY(${}))",
            rating_col, rating_col, p
        ));
    }
    None
}

// ---------------------------------------------------------------------------
// POST /api/tags/batch-validate
// ---------------------------------------------------------------------------

pub(crate) async fn batch_validate_tags(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Query(params): Query<HashMap<String, String>>,
    Json(payload): Json<Value>,
) -> Response {
    if let Err(r) = check_read_access(&state, &headers, &params).await {
        return r;
    }
    let pool = match pool(&state).await {
        Ok(p) => p,
        Err(r) => return r,
    };
    let Some(names_arr) = payload.get("names").and_then(Value::as_array) else {
        return err(
            StatusCode::UNPROCESSABLE_ENTITY,
            "names is required and must be an array",
        );
    };
    let mut unique: Vec<String> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    for n in names_arr.iter().filter_map(Value::as_str) {
        let c = n.trim().to_lowercase();
        if !c.is_empty() && seen.insert(c.clone()) {
            unique.push(c);
        }
    }
    if unique.is_empty() {
        return Json(json!({"resolved": {}})).into_response();
    }
    let alias_map = load_alias_map(&pool, &unique).await;
    let mut to_check: Vec<String> = Vec::new();
    let mut seen2: HashSet<String> = HashSet::new();
    for name in &unique {
        let key = match alias_map.get(name) {
            Some(target) => target.to_lowercase(),
            None => name.clone(),
        };
        if seen2.insert(key.clone()) {
            to_check.push(key);
        }
    }
    let existing = load_tags_by_lower(&pool, &to_check).await;
    let mut resolved = serde_json::Map::new();
    for name in &unique {
        if let Some(target) = alias_map.get(name) {
            match existing.get(&target.to_lowercase()) {
                Some(t) => {
                    resolved.insert(name.clone(), tag_validate_json(t));
                }
                None => {
                    resolved.insert(
                        name.clone(),
                        json!({"name": target, "category": Value::Null}),
                    );
                }
            }
        } else if let Some(t) = existing.get(name) {
            resolved.insert(name.clone(), tag_validate_json(t));
        } else {
            resolved.insert(name.clone(), Value::Null);
        }
    }
    Json(json!({"resolved": Value::Object(resolved)})).into_response()
}

fn tag_validate_json(t: &TagLite) -> Value {
    json!({
        "id": t.id,
        "name": t.name,
        "category": t.category,
        "rating": t.rating.clone().unwrap_or_else(|| "none".into()),
    })
}

// ---------------------------------------------------------------------------
// POST /api/tags/batch-resolve-combined
// ---------------------------------------------------------------------------

fn str_array(v: Option<&Value>) -> Vec<String> {
    v.and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(Value::as_str)
                .map(|s| s.to_string())
                .collect()
        })
        .unwrap_or_default()
}

pub(crate) async fn batch_resolve_combined_tags(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Query(params): Query<HashMap<String, String>>,
    Json(payload): Json<Value>,
) -> Response {
    if let Err(r) = check_read_access(&state, &headers, &params).await {
        return r;
    }
    let pool = match pool(&state).await {
        Ok(p) => p,
        Err(r) => return r,
    };
    let Some(items) = payload.get("items").and_then(Value::as_array) else {
        return err(
            StatusCode::UNPROCESSABLE_ENTITY,
            "items is required and must be an array",
        );
    };
    if items.is_empty() {
        return Json(json!({"results": {}, "alias_resolutions": {}})).into_response();
    }
    // 1. Collect all raw tag names (both spellings) and resolve aliases.
    let mut all_raw: HashSet<String> = HashSet::new();
    for item in items {
        for field in ["current_tags", "new_tags"] {
            for t in str_array(item.get(field)) {
                let clean = t.trim();
                if !clean.is_empty() {
                    all_raw.insert(clean.to_lowercase());
                    all_raw.insert(clean.replace(' ', "_").to_lowercase());
                }
            }
        }
    }
    // Full tag/rule context from the in-process tag catalog cache instead
    // of re-reading all tags/aliases/rules on every resolve request.
    let catalog = crate::uploads::tag_catalog(&pool).await;
    let mut alias_map: HashMap<String, String> = HashMap::new();
    for raw in &all_raw {
        if let Some(tid) = catalog.alias_map.get(raw) {
            if let Some(target) = catalog.name_by_id.get(tid) {
                alias_map.insert(raw.clone(), target.clone());
            }
        }
    }

    // 2. Canonical names + existing-tag casing lookups. These borrow the
    // cached catalog rows instead of copying every tag name into a fresh map
    // on each request; alias targets not backed by a tag row are kept in a
    // small side map (rows take precedence, as before).
    let mut alias_targets: HashMap<String, String> = HashMap::new();
    for target in alias_map.values() {
        alias_targets.insert(target.to_lowercase(), target.clone());
    }
    let existing_name = |key: &str| -> Option<String> {
        catalog
            .by_name_lower
            .get(key)
            .map(|idx| catalog.rows[*idx].1.clone())
            .or_else(|| alias_targets.get(key).cloned())
    };
    let normalized_patterns: Vec<Vec<String>> = catalog
        .rules
        .iter()
        .map(|r| r.patterns.iter().map(|p| p.to_lowercase()).collect())
        .collect();
    let rules: Vec<BorrowedRule<'_>> = catalog
        .rules
        .iter()
        .zip(normalized_patterns.iter())
        .enumerate()
        .map(|(i, (r, patterns))| BorrowedRule {
            id: i as i32,
            target_ids: &r.target_ids,
            patterns: patterns.as_slice(),
            implied_ids: &r.implied_ids,
        })
        .collect();
    let lower_to_id: HashMap<String, i32> = catalog
        .name_by_id
        .iter()
        .map(|(id, n)| (n.to_lowercase(), *id))
        .collect();

    let canonical_current = |raw: &str| -> String {
        let clean = raw.trim().replace(' ', "_");
        let norm = clean.to_lowercase();
        let raw_lower = raw.trim().to_lowercase();
        if let Some(target) = alias_map.get(&norm).or_else(|| alias_map.get(&raw_lower)) {
            return existing_name(&target.to_lowercase()).unwrap_or_else(|| target.clone());
        }
        if let Some(c) = existing_name(&norm).or_else(|| existing_name(&raw_lower)) {
            return c;
        }
        clean
    };
    let canonical_new = |raw: &str| -> Option<String> {
        let clean = raw.trim().replace(' ', "_");
        let norm = clean.to_lowercase();
        let raw_lower = raw.trim().to_lowercase();
        if let Some(target) = alias_map.get(&norm).or_else(|| alias_map.get(&raw_lower)) {
            return existing_name(&target.to_lowercase());
        }
        existing_name(&norm).or_else(|| existing_name(&raw_lower))
    };

    let mut results = serde_json::Map::new();
    for item in items {
        let id_val = item.get("id").cloned().unwrap_or(Value::Null);
        let item_key = match &id_val {
            Value::String(s) => s.clone(),
            Value::Number(n) => n.to_string(),
            _ => id_val.to_string(),
        };
        let current_raw = str_array(item.get("current_tags"));
        let new_raw = str_array(item.get("new_tags"));

        let mut resolved_current: Vec<String> = Vec::new();
        let mut seen_current: HashSet<String> = HashSet::new();
        for t in &current_raw {
            if t.trim().is_empty() {
                continue;
            }
            let canonical = canonical_current(t);
            if seen_current.insert(canonical.to_lowercase()) {
                resolved_current.push(canonical);
            }
        }
        let mut resolved_new: Vec<String> = Vec::new();
        let mut seen_new: HashSet<String> = HashSet::new();
        for t in &new_raw {
            if t.trim().is_empty() {
                continue;
            }
            let Some(canonical) = canonical_new(t) else {
                continue;
            };
            let cl = canonical.to_lowercase();
            if !seen_current.contains(&cl) && seen_new.insert(cl) {
                resolved_new.push(canonical);
            }
        }

        let combined: Vec<String> = resolved_current
            .iter()
            .cloned()
            .chain(resolved_new.iter().cloned())
            .collect();
        let initial_lower: HashSet<String> = combined.iter().map(|c| c.to_lowercase()).collect();
        let (implied_names, raw_implied_by) = expand_pure_with(
            &initial_lower,
            None,
            &rules,
            &catalog.name_by_id,
            Some(&lower_to_id),
            10,
        );

        // DB casing for implied tags is resolved through the cached catalog
        // (rows first, then alias targets).

        let mut resolved_implied: Vec<String> = Vec::new();
        let mut item_implied_by = serde_json::Map::new();
        let mut seen_all: HashSet<String> = seen_current
            .iter()
            .cloned()
            .chain(seen_new.iter().cloned())
            .collect();
        for imp in &implied_names {
            let clean = imp.trim().replace(' ', "_");
            if clean.is_empty() {
                continue;
            }
            let norm = clean.to_lowercase();
            let canonical = if let Some(target) = alias_map.get(&norm) {
                existing_name(&target.to_lowercase())
            } else {
                existing_name(&norm)
            };
            let Some(canonical) = canonical else {
                continue;
            };
            let cl = canonical.to_lowercase();
            if seen_all.insert(cl.clone()) {
                resolved_implied.push(canonical.clone());
                let groups = raw_implied_by
                    .get(&canonical)
                    .or_else(|| raw_implied_by.get(imp))
                    .or_else(|| raw_implied_by.get(&cl));
                if let Some(groups) = groups {
                    if !groups.is_empty() {
                        item_implied_by.insert(
                            canonical.clone(),
                            json!(groups.iter().map(|g| json!(g)).collect::<Vec<_>>()),
                        );
                    }
                }
            }
        }

        let final_tags: Vec<String> = resolved_current
            .iter()
            .cloned()
            .chain(resolved_new.iter().cloned())
            .chain(resolved_implied.iter().cloned())
            .collect();
        let mut initial_set: HashSet<String> = HashSet::new();
        for t in &current_raw {
            if !t.trim().is_empty() {
                initial_set.insert(t.trim().to_lowercase().replace(' ', "_"));
                initial_set.insert(t.trim().to_lowercase());
            }
        }
        initial_set.extend(seen_current.iter().cloned());
        let added_tags: Vec<String> = final_tags
            .iter()
            .filter(|t| !initial_set.contains(&t.to_lowercase()))
            .cloned()
            .collect();

        results.insert(
            item_key,
            json!({
                "current_tags": resolved_current,
                "new_tags": final_tags,
                "added_tags": added_tags,
                "implied_by": Value::Object(item_implied_by),
            }),
        );
    }

    let mut alias_resolutions = serde_json::Map::new();
    for (k, v) in &alias_map {
        alias_resolutions.insert(k.clone(), Value::String(v.clone()));
    }
    Json(json!({
        "results": Value::Object(results),
        "alias_resolutions": Value::Object(alias_resolutions),
    }))
    .into_response()
}

// ---------------------------------------------------------------------------
// POST /api/tags/ create  ·  PATCH/DELETE /api/tags/{id}
// ---------------------------------------------------------------------------

pub(crate) async fn create_tag(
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
    let Some(name_raw) = payload.get("name").and_then(Value::as_str) else {
        return err(StatusCode::UNPROCESSABLE_ENTITY, "name is required");
    };
    let name = name_raw.trim().to_lowercase();
    if name.is_empty() {
        return err(StatusCode::UNPROCESSABLE_ENTITY, "name is required");
    }
    if name
        .chars()
        .any(|c| matches!(c, '<' | '>' | '"' | '\'' | '&') || c.is_control())
    {
        return err(StatusCode::BAD_REQUEST, "Invalid tag name");
    }
    let category = payload
        .get("category")
        .and_then(Value::as_str)
        .map(|s| s.trim().to_lowercase())
        .unwrap_or_else(|| "general".into());
    if !CATEGORIES.contains(&category.as_str()) {
        return err(StatusCode::BAD_REQUEST, "Invalid category");
    }
    let rating = match normalize_tag_rating(payload.get("rating").and_then(Value::as_str)) {
        Ok(r) => r,
        Err(resp) => return resp,
    };
    let existing: Option<(i32,)> =
        sqlx::query_as("SELECT id FROM blombooru_tags WHERE lower(name) = $1")
            .bind(&name)
            .fetch_optional(&pool)
            .await
            .ok()
            .flatten();
    if existing.is_some() {
        return err(StatusCode::BAD_REQUEST, "Tag already exists");
    }
    let alias_existing: Option<(i32,)> =
        sqlx::query_as("SELECT id FROM blombooru_tag_aliases WHERE lower(alias_name) = $1")
            .bind(&name)
            .fetch_optional(&pool)
            .await
            .ok()
            .flatten();
    if alias_existing.is_some() {
        return err(
            StatusCode::BAD_REQUEST,
            "Tag alias with this name already exists",
        );
    }
    let created: Option<TagTuple> = sqlx::query_as(
        "INSERT INTO blombooru_tags (name, category, rating) \
         VALUES ($1, $2::tagcategoryenum, $3::ratingenum) RETURNING id, name, \
         category::text AS category, rating::text AS rating, \
         COALESCE(post_count, 0) AS post_count, created_at",
    )
    .bind(&name)
    .bind(&category)
    .bind(rating)
    .fetch_optional(&pool)
    .await
    .ok()
    .flatten();
    match created {
        Some(row) => {
            crate::write::invalidate_all(&state).await;
            Json(tag_to_json(&tuple_to_tag(row))).into_response()
        }
        None => err(StatusCode::INTERNAL_SERVER_ERROR, "Failed to create tag"),
    }
}

fn parse_tag_id(segment: &str) -> Result<i32, Response> {
    segment.parse::<i32>().map_err(|_| {
        err(
            StatusCode::UNPROCESSABLE_ENTITY,
            &format!("Invalid tag id: '{}'", segment),
        )
    })
}

/// PATCH /api/tags/{tag_id} — upstream takes `category` (required) and
/// optional `rating` as *query* parameters.
pub(crate) async fn tag_patch(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(segment): Path<String>,
    Query(params): Query<HashMap<String, String>>,
) -> Response {
    if let Err(r) = admin(&state, &headers, &params).await {
        return r;
    }
    let tag_id = match parse_tag_id(&segment) {
        Ok(v) => v,
        Err(r) => return r,
    };
    let pool = match pool(&state).await {
        Ok(p) => p,
        Err(r) => return r,
    };
    let Some(category_raw) = params.get("category") else {
        return err(StatusCode::UNPROCESSABLE_ENTITY, "category is required");
    };
    let category = category_raw.trim().to_lowercase();
    if !CATEGORIES.contains(&category.as_str()) {
        return err(StatusCode::BAD_REQUEST, "Invalid category");
    }
    let rating_present = params.get("rating");
    let rating = match normalize_tag_rating(rating_present.map(|s| s.as_str())) {
        Ok(r) => r,
        Err(resp) => return resp,
    };
    let exists: Option<(i32,)> = sqlx::query_as("SELECT id FROM blombooru_tags WHERE id = $1")
        .bind(tag_id)
        .fetch_optional(&pool)
        .await
        .ok()
        .flatten();
    if exists.is_none() {
        return err(StatusCode::NOT_FOUND, "Tag not found");
    }
    let res = if rating_present.is_some() {
        sqlx::query(
            "UPDATE blombooru_tags SET category = $1::tagcategoryenum, \
             rating = $2::ratingenum WHERE id = $3",
        )
        .bind(&category)
        .bind(rating)
        .bind(tag_id)
        .execute(&pool)
        .await
    } else {
        sqlx::query("UPDATE blombooru_tags SET category = $1::tagcategoryenum WHERE id = $2")
            .bind(&category)
            .bind(tag_id)
            .execute(&pool)
            .await
    };
    match res {
        Ok(_) => {
            crate::write::invalidate_all(&state).await;
            Json(json!({"message": "Tag updated successfully"})).into_response()
        }
        Err(e) => {
            tracing::error!("tag patch failed: {}", e);
            err(StatusCode::INTERNAL_SERVER_ERROR, "Failed to update tag")
        }
    }
}

pub(crate) async fn tag_delete(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(segment): Path<String>,
    Query(params): Query<HashMap<String, String>>,
) -> Response {
    if let Err(r) = admin(&state, &headers, &params).await {
        return r;
    }
    let tag_id = match parse_tag_id(&segment) {
        Ok(v) => v,
        Err(r) => return r,
    };
    let pool = match pool(&state).await {
        Ok(p) => p,
        Err(r) => return r,
    };
    let exists: Option<(i32,)> = sqlx::query_as("SELECT id FROM blombooru_tags WHERE id = $1")
        .bind(tag_id)
        .fetch_optional(&pool)
        .await
        .ok()
        .flatten();
    if exists.is_none() {
        return err(StatusCode::NOT_FOUND, "Tag not found");
    }
    match sqlx::query("DELETE FROM blombooru_tags WHERE id = $1")
        .bind(tag_id)
        .execute(&pool)
        .await
    {
        Ok(_) => {
            crate::write::invalidate_all(&state).await;
            Json(json!({"message": "Tag deleted successfully"})).into_response()
        }
        Err(e) => {
            tracing::error!("tag delete failed: {}", e);
            err(StatusCode::INTERNAL_SERVER_ERROR, "Failed to delete tag")
        }
    }
}

// ---------------------------------------------------------------------------
// GET /api/tags/related?tags=a,b  ·  GET /api/tags/{name}/related
// ---------------------------------------------------------------------------

type RelatedRow = (i32, String, String, Option<String>, i32, i64);

pub(crate) async fn tags_related_query(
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
    let Some(tags_raw) = params.get("tags") else {
        return err(StatusCode::UNPROCESSABLE_ENTITY, "tags is required");
    };
    let tag_list: Vec<String> = tags_raw
        .split(',')
        .map(|t| t.trim().to_string())
        .filter(|t| !t.is_empty())
        .collect();
    if tag_list.is_empty() {
        return Json(Vec::<Value>::new()).into_response();
    }
    let rows: Vec<RelatedRow> = sqlx::query_as(
        "SELECT t.id, t.name, t.category::text AS category, t.rating::text AS rating, \
         COALESCE(t.post_count, 0) AS post_count, COUNT(mt.media_id) AS frequency \
         FROM blombooru_tags t \
         JOIN blombooru_media_tags mt ON mt.tag_id = t.id \
         WHERE mt.media_id IN (\
             SELECT m.id FROM blombooru_media m \
             JOIN blombooru_media_tags mt2 ON mt2.media_id = m.id \
             JOIN blombooru_tags t2 ON t2.id = mt2.tag_id \
             WHERE t2.name = ANY($1)) \
           AND NOT (t.name = ANY($1)) \
         GROUP BY t.id ORDER BY frequency DESC LIMIT 20",
    )
    .bind(&tag_list)
    .fetch_all(&pool)
    .await
    .unwrap_or_default();
    let items: Vec<Value> = rows
        .iter()
        .map(|(id, name, cat, rating, _pc, freq)| {
            json!({
                "id": id, "name": name, "category": cat,
                "rating": rating.clone().unwrap_or_else(|| "none".into()),
                "frequency": freq,
            })
        })
        .collect();
    Json(items).into_response()
}

pub(crate) async fn tag_related_by_name(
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
    let tag =
        sqlx::query_as::<_, (i32,)>("SELECT id FROM blombooru_tags WHERE lower(name) = lower($1)")
            .bind(&name)
            .fetch_optional(&pool)
            .await
            .ok()
            .flatten();
    let Some((tag_id,)) = tag else {
        return err(StatusCode::NOT_FOUND, "Tag not found");
    };
    let limit: i64 = params
        .get("limit")
        .and_then(|v| v.parse().ok())
        .filter(|n| *n > 0)
        .unwrap_or(20);
    let rows: Vec<RelatedRow> = sqlx::query_as(
        "SELECT t.id, t.name, t.category::text AS category, t.rating::text AS rating, \
         COALESCE(t.post_count, 0) AS post_count, COUNT(mt.media_id) AS cooccurrence \
         FROM blombooru_tags t \
         JOIN blombooru_media_tags mt ON mt.tag_id = t.id \
         WHERE mt.media_id IN (SELECT media_id FROM blombooru_media_tags WHERE tag_id = $1) \
           AND t.id <> $1 \
         GROUP BY t.id ORDER BY cooccurrence DESC LIMIT $2",
    )
    .bind(tag_id)
    .bind(limit)
    .fetch_all(&pool)
    .await
    .unwrap_or_default();
    let items: Vec<Value> = rows
        .iter()
        .map(|(id, tname, cat, rating, post_count, co)| {
            json!({
                "id": id, "name": tname, "category": cat,
                "rating": rating.clone().unwrap_or_else(|| "none".into()),
                "count": post_count,
                "cooccurrence": co,
            })
        })
        .collect();
    Json(items).into_response()
}

// ---------------------------------------------------------------------------
// Query-string parsing that preserves repeated keys (custom_filter)
// ---------------------------------------------------------------------------

fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out: Vec<u8> = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'+' => {
                out.push(b' ');
                i += 1;
            }
            b'%' if i + 2 < bytes.len() => {
                let hex = std::str::from_utf8(&bytes[i + 1..i + 3]).unwrap_or("");
                match u8::from_str_radix(hex, 16) {
                    Ok(b) => {
                        out.push(b);
                        i += 3;
                    }
                    Err(_) => {
                        out.push(bytes[i]);
                        i += 1;
                    }
                }
            }
            b => {
                out.push(b);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn parse_query_pairs(uri: &Uri) -> Vec<(String, String)> {
    let Some(qs) = uri.query() else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for part in qs.split('&') {
        if part.is_empty() {
            continue;
        }
        let mut it = part.splitn(2, '=');
        let k = percent_decode(it.next().unwrap_or(""));
        let v = percent_decode(it.next().unwrap_or(""));
        out.push((k, v));
    }
    out
}

fn pairs_to_map(pairs: &[(String, String)]) -> HashMap<String, String> {
    let mut m = HashMap::new();
    for (k, v) in pairs {
        m.insert(k.clone(), v.clone());
    }
    m
}

/// Shift every `$n` placeholder in a `build_where` fragment by `offset`.
/// Fragments produced by `crate::search` only use `$n` as placeholders.
fn offset_placeholders(fragment: &str, offset: usize) -> String {
    if offset == 0 {
        return fragment.to_string();
    }
    let chars: Vec<char> = fragment.chars().collect();
    let mut out = String::with_capacity(fragment.len());
    let mut i = 0;
    while i < chars.len() {
        if chars[i] == '$' && i + 1 < chars.len() && chars[i + 1].is_ascii_digit() {
            let mut j = i + 1;
            let mut num: usize = 0;
            while j < chars.len() && chars[j].is_ascii_digit() {
                num = num * 10 + (chars[j] as usize - '0' as usize);
                j += 1;
            }
            out.push('$');
            out.push_str(&(num + offset).to_string());
            i = j;
        } else {
            out.push(chars[i]);
            i += 1;
        }
    }
    out
}

/// WHERE fragment (no keyword) over `blombooru_media m` for q + sidebar
/// rating + OR-combined custom filters (upstream `apply_custom_filters_or`).
async fn build_media_filter(
    pool: &PgPool,
    q: &str,
    rating: Option<&str>,
    custom_filters: &[String],
) -> (String, Vec<Bind>) {
    let parsed = search::parse_query(q);
    let has_rating_meta = parsed
        .meta
        .iter()
        .any(|t| t.key.as_deref() == Some("rating"));
    let sidebar: Option<Vec<String>> = if has_rating_meta {
        None
    } else {
        rating.and_then(|r| {
            let list = search::parse_rating_filter(r);
            if !list.is_empty() && list.len() < 3 {
                Some(list)
            } else {
                None
            }
        })
    };
    let (frag, mut binds) = search::build_where(pool, &parsed, sidebar).await;
    let mut parts: Vec<String> = Vec::new();
    if !frag.is_empty() {
        parts.push(frag);
    }
    let clean: Vec<&String> = custom_filters
        .iter()
        .filter(|cf| !cf.trim().is_empty())
        .collect();
    if !clean.is_empty() {
        let mut branches: Vec<String> = Vec::new();
        for cf in clean {
            let cf_parsed = search::parse_query(cf);
            let (cf_frag, cf_binds) = search::build_where(pool, &cf_parsed, None).await;
            if cf_frag.is_empty() {
                branches.push("TRUE".to_string());
            } else {
                branches.push(offset_placeholders(&cf_frag, binds.len()));
                binds.extend(cf_binds);
            }
        }
        if !branches.is_empty() {
            parts.push(format!("({})", branches.join(" OR ")));
        }
    }
    (parts.join(" AND "), binds)
}

// ---------------------------------------------------------------------------
// GET /api/search/random  ·  GET /api/tags/search-related
// ---------------------------------------------------------------------------

pub(crate) async fn search_random(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    uri: Uri,
) -> Response {
    let pairs = parse_query_pairs(&uri);
    let params = pairs_to_map(&pairs);
    if let Err(r) = check_read_access(&state, &headers, &params).await {
        return r;
    }
    let pool = match pool(&state).await {
        Ok(p) => p,
        Err(r) => return r,
    };
    let q = params.get("q").cloned().unwrap_or_default();
    let custom: Vec<String> = pairs
        .iter()
        .filter(|(k, _)| k == "custom_filter")
        .map(|(_, v)| v.clone())
        .collect();
    let (frag, binds) =
        build_media_filter(&pool, &q, params.get("rating").map(|s| s.as_str()), &custom).await;
    let where_part = if frag.is_empty() {
        String::new()
    } else {
        format!("WHERE {}", frag)
    };
    let count_sql = format!("SELECT COUNT(*) FROM blombooru_media m {}", where_part);
    let total: i64 = match bind_all!(sqlx::query_scalar(&count_sql), &binds)
        .fetch_one(&pool)
        .await
    {
        Ok(t) => t,
        Err(e) => {
            tracing::error!("random search count failed: {}", e);
            return err(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Failed to retrieve media",
            );
        }
    };
    if total <= 0 {
        return Json(json!({"id": Value::Null})).into_response();
    }
    // Upstream: random offset into the (unordered) result set.
    let offset = (random_u64() % total as u64) as i64;
    let mut page_binds = binds.clone();
    page_binds.push(Bind::Int(1));
    let limit_ph = page_binds.len();
    page_binds.push(Bind::Int(offset));
    let offset_ph = page_binds.len();
    let sql = format!(
        "SELECT m.id FROM blombooru_media m {} ORDER BY m.id LIMIT ${} OFFSET ${}",
        where_part, limit_ph, offset_ph
    );
    let id: Option<i32> = match bind_all!(sqlx::query_scalar(&sql), &page_binds)
        .fetch_optional(&pool)
        .await
    {
        Ok(v) => v,
        Err(e) => {
            tracing::error!("random search failed: {}", e);
            return err(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Failed to retrieve media",
            );
        }
    };
    match id {
        Some(id) => Json(json!({"id": id})).into_response(),
        None => Json(json!({"id": Value::Null})).into_response(),
    }
}

fn random_u64() -> u64 {
    // No new deps: mix nanosecond clock + a process counter.
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::{SystemTime, UNIX_EPOCH};
    static CTR: AtomicU64 = AtomicU64::new(0x9E3779B97F4A7C15);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0);
    let c = CTR.fetch_add(0x2545F4914F6CDD1D, Ordering::Relaxed);
    let mut x = nanos ^ c;
    x ^= x >> 33;
    x = x.wrapping_mul(0xff51afd7ed558ccd);
    x ^= x >> 33;
    x
}

pub(crate) async fn search_related_tags(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    uri: Uri,
) -> Response {
    let pairs = parse_query_pairs(&uri);
    let params = pairs_to_map(&pairs);
    if let Err(r) = check_read_access(&state, &headers, &params).await {
        return r;
    }
    let pool = match pool(&state).await {
        Ok(p) => p,
        Err(r) => return r,
    };
    let limit: i64 = match params.get("limit") {
        Some(v) => match v.parse::<i64>() {
            Ok(n) if (1..=100).contains(&n) => n,
            _ => {
                return err(
                    StatusCode::UNPROCESSABLE_ENTITY,
                    "limit must be between 1 and 100",
                )
            }
        },
        None => 20,
    };
    let q = params.get("q").cloned().unwrap_or_default();
    if q.trim().is_empty() {
        return Json(Vec::<Value>::new()).into_response();
    }
    let parsed = search::parse_query(&q);
    let excluded: HashSet<String> = parsed
        .tags
        .iter()
        .filter(|t| !t.negated)
        .map(|t| t.value.to_lowercase())
        .collect();
    let custom: Vec<String> = pairs
        .iter()
        .filter(|(k, _)| k == "custom_filter")
        .map(|(_, v)| v.clone())
        .collect();
    let rating = params.get("rating").map(|s| s.as_str());
    let (frag, mut binds) = build_media_filter(&pool, &q, rating, &custom).await;
    let media_where = if frag.is_empty() {
        String::new()
    } else {
        format!("WHERE {}", frag)
    };
    let mut clauses: Vec<String> = vec![format!(
        "mt.media_id IN (SELECT m.id FROM blombooru_media m {})",
        media_where
    )];
    if let Some(f) = tag_rating_fragment(rating, "t", &mut binds) {
        clauses.push(f);
    }
    binds.push(Bind::Int(limit + excluded.len() as i64));
    let limit_ph = binds.len();
    let sql = format!(
        "SELECT t.id, t.name, t.category::text AS category, t.rating::text AS rating, \
         COALESCE(t.post_count, 0) AS post_count, COUNT(mt.media_id) AS frequency \
         FROM blombooru_tags t \
         JOIN blombooru_media_tags mt ON mt.tag_id = t.id \
         WHERE {} \
         GROUP BY t.id ORDER BY frequency DESC LIMIT ${}",
        clauses.join(" AND "),
        limit_ph
    );
    let rows: Vec<RelatedRow> = match bind_all!(sqlx::query_as(&sql), &binds)
        .fetch_all(&pool)
        .await
    {
        Ok(r) => r,
        Err(e) => {
            tracing::error!("search-related failed: {}", e);
            return err(StatusCode::INTERNAL_SERVER_ERROR, "Failed to retrieve tags");
        }
    };
    let items: Vec<Value> = rows
        .iter()
        .filter(|(_, name, _, _, _, _)| !excluded.contains(&name.to_lowercase()))
        .take(limit as usize)
        .map(|(id, name, cat, rating, post_count, freq)| {
            json!({
                "id": id, "name": name, "category": cat,
                "rating": rating.clone().unwrap_or_else(|| "none".into()),
                "count": post_count,
                "frequency": freq,
            })
        })
        .collect();
    Json(items).into_response()
}

// ---------------------------------------------------------------------------
// Tag implications CRUD + expand
// ---------------------------------------------------------------------------

#[derive(Debug, Default)]
struct ImplPayload {
    target_tags: HashSet<String>,
    target_tag_patterns: HashSet<String>,
    implied_tags: HashSet<String>,
}

fn clean_name_set(v: Option<&Value>, field: &str) -> Result<HashSet<String>, Response> {
    let mut out = HashSet::new();
    match v {
        None | Some(Value::Null) => Ok(out),
        Some(Value::Array(arr)) => {
            for item in arr {
                match item.as_str() {
                    Some(s) => {
                        let c = s.trim().to_lowercase();
                        if !c.is_empty() {
                            out.insert(c);
                        }
                    }
                    None => {
                        return Err(err_owned(
                            StatusCode::UNPROCESSABLE_ENTITY,
                            format!("{} must contain only strings", field),
                        ))
                    }
                }
            }
            Ok(out)
        }
        Some(_) => Err(err_owned(
            StatusCode::UNPROCESSABLE_ENTITY,
            format!("{} must be an array", field),
        )),
    }
}

fn parse_implication_payload(payload: &Value) -> Result<ImplPayload, Response> {
    Ok(ImplPayload {
        target_tags: clean_name_set(payload.get("target_tags"), "target_tags")?,
        target_tag_patterns: clean_name_set(
            payload.get("target_tag_patterns"),
            "target_tag_patterns",
        )?,
        implied_tags: clean_name_set(payload.get("implied_tags"), "implied_tags")?,
    })
}

async fn resolve_tag_names(
    pool: &PgPool,
    names: &HashSet<String>,
) -> Result<Vec<TagLite>, Response> {
    let mut sorted: Vec<String> = names.iter().cloned().collect();
    sorted.sort();
    let map = load_tags_by_lower(pool, &sorted).await;
    let mut out = Vec::new();
    for n in &sorted {
        match map.get(n) {
            Some(t) => out.push(t.clone()),
            None => {
                return Err(err_owned(
                    StatusCode::BAD_REQUEST,
                    format!("Tag not found: {}", n),
                ))
            }
        }
    }
    Ok(out)
}

async fn implication_json(pool: &PgPool, imp_id: i32) -> Value {
    let patterns: Option<Value> = sqlx::query_scalar(
        "SELECT target_tag_patterns FROM blombooru_tag_implications WHERE id = $1",
    )
    .bind(imp_id)
    .fetch_optional(pool)
    .await
    .ok()
    .flatten()
    .flatten();
    let fetch_refs = |table: &str| {
        let pool = pool.clone();
        let table = table.to_string();
        async move {
            let sql = format!(
                "SELECT tg.id, tg.name, tg.category::text, tg.rating::text \
                 FROM {} jt JOIN blombooru_tags tg ON tg.id = jt.tag_id \
                 WHERE jt.implication_id = $1 ORDER BY tg.id",
                table
            );
            let rows: Vec<(i32, String, String, Option<String>)> = sqlx::query_as(&sql)
                .bind(imp_id)
                .fetch_all(&pool)
                .await
                .unwrap_or_default();
            rows.iter()
                .map(|(id, name, cat, rating)| {
                    json!({
                        "id": id, "name": name, "category": cat,
                        "rating": rating.clone().unwrap_or_else(|| "none".into()),
                    })
                })
                .collect::<Vec<Value>>()
        }
    };
    let target_tags = fetch_refs("blombooru_implication_targets").await;
    let implied_tags = fetch_refs("blombooru_implication_implied").await;
    json!({
        "id": imp_id,
        "target_tags": target_tags,
        "target_tag_patterns": patterns.unwrap_or_else(|| json!([])),
        "implied_tags": implied_tags,
    })
}

/// implication_id -> (target tag ids, pattern set, implied tag ids)
async fn load_implication_sets(pool: &PgPool) -> ImplicationSets {
    let mut out: ImplicationSets = HashMap::new();
    let pattern_rows: Vec<(i32, Option<Value>)> =
        sqlx::query_as("SELECT id, target_tag_patterns FROM blombooru_tag_implications")
            .fetch_all(pool)
            .await
            .unwrap_or_default();
    for (id, pats) in pattern_rows {
        let set: HashSet<String> = pats
            .and_then(|v| v.as_array().cloned())
            .map(|a| {
                a.iter()
                    .filter_map(Value::as_str)
                    .map(|s| s.trim().to_lowercase())
                    .filter(|s| !s.is_empty())
                    .collect()
            })
            .unwrap_or_default();
        out.entry(id).or_default().1 = set;
    }
    for (table, is_target) in [
        ("blombooru_implication_targets", true),
        ("blombooru_implication_implied", false),
    ] {
        let rows: Vec<(i32, i32)> =
            sqlx::query_as(&format!("SELECT implication_id, tag_id FROM {}", table))
                .fetch_all(pool)
                .await
                .unwrap_or_default();
        for (imp_id, tag_id) in rows {
            let e = out.entry(imp_id).or_default();
            if is_target {
                e.0.insert(tag_id);
            } else {
                e.2.insert(tag_id);
            }
        }
    }
    out
}

pub(crate) async fn create_implication(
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
    let data = match parse_implication_payload(&payload) {
        Ok(d) => d,
        Err(r) => return r,
    };
    if data.target_tags.is_empty() && data.target_tag_patterns.is_empty() {
        return err(
            StatusCode::UNPROCESSABLE_ENTITY,
            "either 'target_tags' or 'target_tag_patterns' is required",
        );
    }
    if data.implied_tags.is_empty() {
        return err(StatusCode::UNPROCESSABLE_ENTITY, "implied_tags is required");
    }
    let target_tags = match resolve_tag_names(&pool, &data.target_tags).await {
        Ok(t) => t,
        Err(r) => return r,
    };
    let implied_tags = match resolve_tag_names(&pool, &data.implied_tags).await {
        Ok(t) => t,
        Err(r) => return r,
    };
    let target_ids: HashSet<i32> = target_tags.iter().map(|t| t.id).collect();
    let implied_ids: HashSet<i32> = implied_tags.iter().map(|t| t.id).collect();
    let all = load_implication_sets(&pool).await;
    let exists = all
        .values()
        .any(|(t, p, i)| *t == target_ids && *i == implied_ids && *p == data.target_tag_patterns);
    if exists {
        return err(StatusCode::CONFLICT, "Implication already exist");
    }
    let patterns_vec: Vec<String> = {
        let mut v: Vec<String> = data.target_tag_patterns.iter().cloned().collect();
        v.sort();
        v
    };
    let mut tx = match pool.begin().await {
        Ok(tx) => tx,
        Err(e) => {
            tracing::error!("implication create tx failed: {}", e);
            return err(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Failed to create implication",
            );
        }
    };
    let imp_id: Option<i32> = sqlx::query_scalar(
        "INSERT INTO blombooru_tag_implications (target_tag_patterns) VALUES ($1) RETURNING id",
    )
    .bind(if patterns_vec.is_empty() {
        None
    } else {
        Some(json!(patterns_vec.clone()))
    })
    .fetch_optional(&mut *tx)
    .await
    .ok()
    .flatten();
    let Some(imp_id) = imp_id else {
        return err(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Failed to create implication",
        );
    };
    for t in &target_tags {
        let _ = sqlx::query(
            "INSERT INTO blombooru_implication_targets (implication_id, tag_id) VALUES ($1, $2)",
        )
        .bind(imp_id)
        .bind(t.id)
        .execute(&mut *tx)
        .await;
    }
    for t in &implied_tags {
        let _ = sqlx::query(
            "INSERT INTO blombooru_implication_implied (implication_id, tag_id) VALUES ($1, $2)",
        )
        .bind(imp_id)
        .bind(t.id)
        .execute(&mut *tx)
        .await;
    }
    if let Err(e) = tx.commit().await {
        tracing::error!("implication create failed: {}", e);
        return err(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Failed to create implication",
        );
    }
    crate::write::invalidate_all(&state).await;
    (
        StatusCode::CREATED,
        Json(implication_json(&pool, imp_id).await),
    )
        .into_response()
}

pub(crate) async fn update_implication(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(imp_id): Path<i32>,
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
    let exists: Option<(i32,)> =
        sqlx::query_as("SELECT id FROM blombooru_tag_implications WHERE id = $1")
            .bind(imp_id)
            .fetch_optional(&pool)
            .await
            .ok()
            .flatten();
    if exists.is_none() {
        return err(StatusCode::NOT_FOUND, "Implication not found");
    }
    let data = match parse_implication_payload(&payload) {
        Ok(d) => d,
        Err(r) => return r,
    };
    if data.target_tags.is_empty() && data.target_tag_patterns.is_empty() {
        return err(
            StatusCode::BAD_REQUEST,
            "At least one target tag or target pattern is required",
        );
    }
    if data.implied_tags.is_empty() {
        return err(
            StatusCode::BAD_REQUEST,
            "At least one implied tag is required",
        );
    }
    let target_tags = match resolve_tag_names(&pool, &data.target_tags).await {
        Ok(t) => t,
        Err(r) => return r,
    };
    let implied_tags = match resolve_tag_names(&pool, &data.implied_tags).await {
        Ok(t) => t,
        Err(r) => return r,
    };
    if implied_tags.is_empty() {
        return err(
            StatusCode::BAD_REQUEST,
            "At least one implied tag is required",
        );
    }
    let mut patterns_vec: Vec<String> = data.target_tag_patterns.iter().cloned().collect();
    patterns_vec.sort();
    let mut tx = match pool.begin().await {
        Ok(tx) => tx,
        Err(e) => {
            tracing::error!("implication update tx failed: {}", e);
            return err(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Failed to update implication",
            );
        }
    };
    let upd =
        sqlx::query("UPDATE blombooru_tag_implications SET target_tag_patterns = $1 WHERE id = $2")
            .bind(if patterns_vec.is_empty() {
                None
            } else {
                Some(json!(patterns_vec.clone()))
            })
            .bind(imp_id)
            .execute(&mut *tx)
            .await;
    if let Err(e) = upd {
        tracing::error!("implication update failed: {}", e);
        return err(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Failed to update implication",
        );
    }
    let _ = sqlx::query("DELETE FROM blombooru_implication_targets WHERE implication_id = $1")
        .bind(imp_id)
        .execute(&mut *tx)
        .await;
    let _ = sqlx::query("DELETE FROM blombooru_implication_implied WHERE implication_id = $1")
        .bind(imp_id)
        .execute(&mut *tx)
        .await;
    for t in &target_tags {
        let _ = sqlx::query(
            "INSERT INTO blombooru_implication_targets (implication_id, tag_id) VALUES ($1, $2)",
        )
        .bind(imp_id)
        .bind(t.id)
        .execute(&mut *tx)
        .await;
    }
    for t in &implied_tags {
        let _ = sqlx::query(
            "INSERT INTO blombooru_implication_implied (implication_id, tag_id) VALUES ($1, $2)",
        )
        .bind(imp_id)
        .bind(t.id)
        .execute(&mut *tx)
        .await;
    }
    if let Err(e) = tx.commit().await {
        tracing::error!("implication update commit failed: {}", e);
        return err(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Failed to update implication",
        );
    }
    crate::write::invalidate_all(&state).await;
    Json(implication_json(&pool, imp_id).await).into_response()
}

pub(crate) async fn delete_implication(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(imp_id): Path<i32>,
    Query(params): Query<HashMap<String, String>>,
) -> Response {
    if let Err(r) = admin(&state, &headers, &params).await {
        return r;
    }
    let pool = match pool(&state).await {
        Ok(p) => p,
        Err(r) => return r,
    };
    let exists: Option<(i32,)> =
        sqlx::query_as("SELECT id FROM blombooru_tag_implications WHERE id = $1")
            .bind(imp_id)
            .fetch_optional(&pool)
            .await
            .ok()
            .flatten();
    if exists.is_none() {
        return err(StatusCode::NOT_FOUND, "Implication not found");
    }
    match sqlx::query("DELETE FROM blombooru_tag_implications WHERE id = $1")
        .bind(imp_id)
        .execute(&pool)
        .await
    {
        Ok(_) => {
            crate::write::invalidate_all(&state).await;
            Json(json!({"status": "success"})).into_response()
        }
        Err(e) => {
            tracing::error!("implication delete failed: {}", e);
            err(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Failed to delete implication",
            )
        }
    }
}

pub(crate) async fn expand_implications(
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
    let Some(tags_arr) = payload.get("tags").and_then(Value::as_array) else {
        return err(StatusCode::UNPROCESSABLE_ENTITY, "tags is required");
    };
    let input_names: Vec<String> = tags_arr
        .iter()
        .filter_map(Value::as_str)
        .map(|s| s.trim().to_lowercase())
        .filter(|s| !s.is_empty())
        .collect();
    if input_names.is_empty() {
        return Json(json!({"implied_tags": [], "implied_by": {}})).into_response();
    }
    let seed_names: Option<Vec<String>> = match payload.get("new_tags") {
        None | Some(Value::Null) => None,
        Some(Value::Array(arr)) => {
            let v: Vec<String> = arr
                .iter()
                .filter_map(Value::as_str)
                .map(|s| s.trim().to_lowercase())
                .filter(|s| !s.is_empty())
                .collect();
            if v.is_empty() {
                return Json(json!({"implied_tags": [], "implied_by": {}})).into_response();
            }
            Some(v)
        }
        Some(_) => {
            return err(
                StatusCode::UNPROCESSABLE_ENTITY,
                "new_tags must be an array",
            )
        }
    };
    let all_tags = load_all_tags(&pool).await;
    let rules = load_rules(&pool).await;
    let name_by_id: HashMap<i32, String> =
        all_tags.iter().map(|t| (t.id, t.name.clone())).collect();
    let mut all_raw: HashSet<String> = input_names.iter().cloned().collect();
    if let Some(s) = &seed_names {
        all_raw.extend(s.iter().cloned());
    }
    let raw_vec: Vec<String> = all_raw.iter().cloned().collect();
    let alias_map = load_alias_map(&pool, &raw_vec).await;
    let resolve_lower = |names: &[String]| -> HashSet<String> {
        names
            .iter()
            .map(|n| {
                alias_map
                    .get(n)
                    .map(|t| t.to_lowercase())
                    .unwrap_or_else(|| n.clone())
            })
            .collect()
    };
    let initial = resolve_lower(&input_names);
    let seed = seed_names.as_ref().map(|s| resolve_lower(s));
    let (implied, implied_by) = expand_pure(&initial, seed.as_ref(), &rules, &name_by_id, 10);
    Json(json!({
        "implied_tags": implied,
        "implied_by": implied_by.iter().map(|(k, v)| (k.clone(), json!(v))).collect::<serde_json::Map<_, _>>(),
    }))
    .into_response()
}

// ---------------------------------------------------------------------------
// Simulate apply-all + backfill implied tags (maintenance jobs)
// ---------------------------------------------------------------------------

fn simulate_core(
    tags: &[TagLite],
    rules: &[RuleLite],
    st: &ImplStructures,
    media_to_tags: &[(i32, HashSet<i32>)],
) -> Vec<Value> {
    // Direct trigger -> implied graph (upstream `_do_simulate_...`).
    let mut direct: HashMap<i32, HashSet<i32>> = HashMap::new();
    for rule in rules {
        for t in &rule.target_ids {
            direct
                .entry(*t)
                .or_default()
                .extend(rule.implied_ids.iter().copied());
        }
        if !rule.patterns.is_empty() {
            for tag in tags {
                let nl = tag.name.to_lowercase();
                if rule.patterns.iter().any(|p| fnmatch_name(p, &nl)) {
                    direct
                        .entry(tag.id)
                        .or_default()
                        .extend(rule.implied_ids.iter().copied());
                }
            }
        }
    }
    if direct.is_empty() {
        return Vec::new();
    }
    // Transitive closure per start tag.
    let mut closure: HashMap<i32, HashSet<i32>> = HashMap::new();
    for start in direct.keys() {
        let mut visited: HashSet<i32> = HashSet::new();
        let mut queue: Vec<i32> = vec![*start];
        while let Some(curr) = queue.pop() {
            if let Some(nexts) = direct.get(&curr) {
                for nxt in nexts {
                    if *nxt != *start && visited.insert(*nxt) {
                        queue.push(*nxt);
                    }
                }
            }
        }
        if !visited.is_empty() {
            closure.insert(*start, visited);
        }
    }
    if closure.is_empty() {
        return Vec::new();
    }
    let mut affected: Vec<Value> = Vec::new();
    for (m_id, current) in media_to_tags {
        let mut implied_ids: HashSet<i32> = HashSet::new();
        for t in current {
            if let Some(s) = closure.get(t) {
                implied_ids.extend(s.iter().copied());
            }
        }
        let new_ids: HashSet<i32> = implied_ids.difference(current).copied().collect();
        if new_ids.is_empty() {
            continue;
        }
        let mut added_tags: Vec<String> = new_ids
            .iter()
            .filter_map(|id| st.id_to_name.get(id).cloned())
            .collect();
        added_tags.sort();
        if added_tags.is_empty() {
            continue;
        }
        let all_post: HashSet<i32> = current.union(&new_ids).copied().collect();
        let mut implied_by = serde_json::Map::new();
        for tid in &new_ids {
            let Some(tname) = st.id_to_name.get(tid) else {
                continue;
            };
            let groups = compute_groups_for_tag(*tid, &all_post, st);
            if !groups.is_empty() {
                implied_by.insert(tname.clone(), json!(groups));
            }
        }
        affected.push(json!({
            "media_id": m_id,
            "added_tags": added_tags,
            "implied_by": Value::Object(implied_by),
        }));
    }
    affected
}

async fn load_media_to_tags(pool: &PgPool) -> Vec<(i32, HashSet<i32>)> {
    let rows: Vec<(i32, i32)> =
        sqlx::query_as("SELECT media_id, tag_id FROM blombooru_media_tags ORDER BY media_id")
            .fetch_all(pool)
            .await
            .unwrap_or_default();
    let mut order: Vec<i32> = Vec::new();
    let mut map: HashMap<i32, HashSet<i32>> = HashMap::new();
    for (m, t) in rows {
        if !map.contains_key(&m) {
            order.push(m);
        }
        map.entry(m).or_default().insert(t);
    }
    order
        .into_iter()
        .map(|m| (m, map.remove(&m).unwrap()))
        .collect()
}

async fn do_simulate(pool: &PgPool) -> Vec<Value> {
    let tags = load_all_tags(pool).await;
    if tags.is_empty() {
        return Vec::new();
    }
    let rules = load_rules(pool).await;
    if rules.is_empty() {
        return Vec::new();
    }
    let st = build_structures(&tags, &rules);
    let media_to_tags = load_media_to_tags(pool).await;
    if media_to_tags.is_empty() {
        return Vec::new();
    }
    simulate_core(&tags, &rules, &st, &media_to_tags)
}

pub(crate) async fn simulate_apply_all(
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
    if crate::maintenance::background_wanted(&params) {
        let job = "apply_implications";
        let mut initial = crate::maintenance::base_idle(json!({}));
        initial["running"] = json!(true);
        initial["started_at"] = json!(crate::maintenance::now_iso());
        if !crate::maintenance::try_start_job(job, initial) {
            let status = crate::maintenance::job_status(job)
                .unwrap_or_else(|| crate::maintenance::base_idle(json!({})));
            return Json(json!({"status": "already_running", "job": status})).into_response();
        }
        tokio::spawn(async move {
            let affected = do_simulate(&pool).await;
            crate::maintenance::finish_job(job, json!({"affected_media": affected}));
        });
        let status = crate::maintenance::job_status(job)
            .unwrap_or_else(|| crate::maintenance::base_idle(json!({})));
        return Json(json!({"status": "started", "job": status})).into_response();
    }
    let affected = do_simulate(&pool).await;
    Json(json!({"affected_media": affected})).into_response()
}

/// Upstream `_normalize_id_groups`: ints / digit strings / tag names -> ids.
fn normalize_id_groups(raw: &Option<Value>, st: &ImplStructures) -> Vec<Vec<i32>> {
    let Some(Value::Array(groups)) = raw else {
        return Vec::new();
    };
    let mut norm: Vec<Vec<i32>> = Vec::new();
    for g in groups {
        let Some(Value::Array(items)) = Some(g) else {
            continue;
        };
        let mut ids: Vec<i32> = Vec::new();
        for x in items {
            let tid = match x {
                Value::Number(n) => n.as_i64().map(|v| v as i32),
                Value::String(s) => {
                    let t = s.trim().to_lowercase();
                    if !t.is_empty() && t.chars().all(|c| c.is_ascii_digit()) {
                        t.parse::<i32>().ok()
                    } else {
                        st.name_to_id_lower.get(&t).copied()
                    }
                }
                _ => None,
            };
            if let Some(tid) = tid {
                if !ids.contains(&tid) {
                    ids.push(tid);
                }
            }
        }
        if !ids.is_empty() {
            ids.sort_unstable();
            if !norm.contains(&ids) {
                norm.push(ids);
            }
        }
    }
    norm
}

/// Pure-int id groups of a raw JSONB value, if it already is one.
fn raw_id_groups(raw: &Option<Value>) -> Option<Vec<Vec<i32>>> {
    let Some(Value::Array(groups)) = raw else {
        return None;
    };
    let mut out: Vec<Vec<i32>> = Vec::new();
    for g in groups {
        let Value::Array(items) = g else {
            return None;
        };
        let mut ids = Vec::new();
        for x in items {
            ids.push(x.as_i64()? as i32);
        }
        out.push(ids);
    }
    Some(out)
}

struct BackfillPlan {
    updates: Vec<(i32, i32, Vec<Vec<i32>>)>,
    affected_media: HashSet<i32>,
}

fn plan_backfill(st: &ImplStructures, rows: &[(i32, i32, bool, Option<Value>)]) -> BackfillPlan {
    let mut media_to_tags: HashMap<i32, HashSet<i32>> = HashMap::new();
    let mut meta: BackfillMeta = HashMap::new();
    for (m, t, imp, by) in rows {
        media_to_tags.entry(*m).or_default().insert(*t);
        meta.insert((*m, *t), (*imp, normalize_id_groups(by, st), by.clone()));
    }
    let empty_result = |u: Vec<(i32, i32, Vec<Vec<i32>>)>| BackfillPlan {
        updates: u,
        affected_media: HashSet::new(),
    };
    if st.implied_to_rules.is_empty() {
        return empty_result(Vec::new());
    }
    let candidates: HashSet<i32> = st.implied_to_rules.keys().copied().collect();
    let mut updates: Vec<(i32, i32, Vec<Vec<i32>>)> = Vec::new();
    let mut affected: HashSet<i32> = HashSet::new();
    let mut media_order: Vec<i32> = media_to_tags.keys().copied().collect();
    media_order.sort_unstable();
    for m_id in media_order {
        let post = &media_to_tags[&m_id];
        let possible: Vec<i32> = post.intersection(&candidates).copied().collect();
        for tid in possible {
            let groups = compute_id_groups_for_tag(tid, post, st);
            if groups.is_empty() {
                continue;
            }
            let (old_imp, old_groups, raw_old) =
                meta.get(&(m_id, tid))
                    .cloned()
                    .unwrap_or((false, Vec::new(), None));
            let mut merged = old_groups.clone();
            for g in groups {
                if !merged.contains(&g) {
                    merged.push(g);
                }
            }
            if !old_imp || raw_id_groups(&raw_old) != Some(merged.clone()) {
                updates.push((m_id, tid, merged));
                affected.insert(m_id);
            }
        }
    }
    BackfillPlan {
        updates,
        affected_media: affected,
    }
}

async fn do_backfill(state: &Arc<AppState>, pool: &PgPool) -> Value {
    let zero = || json!({"status": "success", "updated_media_count": 0, "updated_tags_count": 0});
    let tags = load_all_tags(pool).await;
    if tags.is_empty() {
        return zero();
    }
    let rules = load_rules(pool).await;
    if rules.is_empty() {
        return zero();
    }
    let st = build_structures(&tags, &rules);
    if st.implied_to_rules.is_empty() {
        return zero();
    }
    let rows: Vec<(i32, i32, bool, Option<Value>)> = sqlx::query_as(
        "SELECT media_id, tag_id, implied, implied_by FROM blombooru_media_tags ORDER BY media_id",
    )
    .fetch_all(pool)
    .await
    .unwrap_or_default();
    if rows.is_empty() {
        return zero();
    }
    let plan = plan_backfill(&st, &rows);
    if plan.updates.is_empty() {
        return zero();
    }
    let mut tx = match pool.begin().await {
        Ok(tx) => tx,
        Err(e) => {
            tracing::error!("backfill tx failed: {}", e);
            return json!({"status": "error", "updated_media_count": 0, "updated_tags_count": 0});
        }
    };
    for (m_id, tid, groups) in &plan.updates {
        let _ = sqlx::query(
            "UPDATE blombooru_media_tags SET implied = TRUE, implied_by = $3 \
             WHERE media_id = $1 AND tag_id = $2",
        )
        .bind(m_id)
        .bind(tid)
        .bind(json!(groups))
        .execute(&mut *tx)
        .await;
    }
    if let Err(e) = tx.commit().await {
        tracing::error!("backfill commit failed: {}", e);
        return json!({"status": "error", "updated_media_count": 0, "updated_tags_count": 0});
    }
    crate::write::invalidate_all(state).await;
    json!({
        "status": "success",
        "updated_media_count": plan.affected_media.len(),
        "updated_tags_count": plan.updates.len(),
    })
}

pub(crate) async fn backfill_implied_tags(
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
    if crate::maintenance::background_wanted(&params) {
        let job = "backfill_implied_tags";
        let mut initial =
            crate::maintenance::base_idle(json!({"updated_media": 0, "updated_tags": 0}));
        initial["running"] = json!(true);
        initial["started_at"] = json!(crate::maintenance::now_iso());
        if !crate::maintenance::try_start_job(job, initial) {
            let status = crate::maintenance::job_status(job).unwrap_or_else(|| {
                crate::maintenance::base_idle(json!({"updated_media": 0, "updated_tags": 0}))
            });
            return Json(json!({"status": "already_running", "job": status})).into_response();
        }
        let state_c = state.clone();
        tokio::spawn(async move {
            let result = do_backfill(&state_c, &pool).await;
            crate::maintenance::finish_job(job, result);
        });
        let status = crate::maintenance::job_status(job).unwrap_or_else(|| {
            crate::maintenance::base_idle(json!({"updated_media": 0, "updated_tags": 0}))
        });
        return Json(json!({"status": "started", "job": status})).into_response();
    }
    Json(do_backfill(&state, &pool).await).into_response()
}

// ---------------------------------------------------------------------------
// Markdown rendering (subset of upstream Wenmode github preset +
// TailwindHTMLRenderer; description mode: soft breaks, text-xs)
// ---------------------------------------------------------------------------

#[derive(Clone, Copy)]
struct RenderOpts {
    heading_color: &'static str,
    is_description: bool,
    soft_breaks: bool,
}

fn escape_html(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            _ => out.push(c),
        }
    }
    out
}

fn escape_text_char(c: char, out: &mut String) {
    match c {
        '&' => out.push_str("&amp;"),
        '<' => out.push_str("&lt;"),
        '>' => out.push_str("&gt;"),
        _ => out.push(c),
    }
}

fn sanitize_url(url: &str) -> String {
    let u = url.trim();
    if u.is_empty() {
        return "#".to_string();
    }
    if u.chars().any(|c| c.is_control()) {
        return "#".to_string();
    }
    // Scheme = before first /, ?, #.
    let mut scheme_end: Option<usize> = None;
    for (i, c) in u.char_indices() {
        if c == ':' {
            scheme_end = Some(i);
            break;
        }
        if c == '/' || c == '?' || c == '#' {
            break;
        }
    }
    if let Some(idx) = scheme_end {
        let scheme: String = u[..idx].to_lowercase();
        if !["http", "https", "mailto"].contains(&scheme.as_str()) {
            return "#".to_string();
        }
    }
    u.to_string()
}

fn link_html(url: &str, inner_html: &str) -> String {
    format!(
        "<a href=\"{}\" class=\"text-primary hover:text-primary-hover transition-colors\" target=\"_blank\" rel=\"noopener noreferrer\" referrerPolicy=\"no-referrer\">{}</a>",
        escape_html(&sanitize_url(url)),
        inner_html
    )
}

/// (text chars range, url, title, next index after ')')
fn parse_link_at(
    chars: &[char],
    open: usize,
) -> Option<(usize, usize, String, Option<String>, usize)> {
    if chars[open] != '[' {
        return None;
    }
    let mut depth = 0usize;
    let mut close: Option<usize> = None;
    let mut i = open;
    while i < chars.len() {
        match chars[i] {
            '\\' => i += 1,
            '[' => depth += 1,
            ']' => {
                depth -= 1;
                if depth == 0 {
                    close = Some(i);
                    break;
                }
            }
            _ => {}
        }
        i += 1;
    }
    let close = close?;
    if close + 1 >= chars.len() || chars[close + 1] != '(' {
        return None;
    }
    let mut pdepth = 0usize;
    let mut pend: Option<usize> = None;
    let mut j = close + 1;
    while j < chars.len() {
        match chars[j] {
            '\\' => j += 1,
            '(' => pdepth += 1,
            ')' => {
                pdepth -= 1;
                if pdepth == 0 {
                    pend = Some(j);
                    break;
                }
            }
            _ => {}
        }
        j += 1;
    }
    let pend = pend?;
    let inner: String = chars[close + 2..pend].iter().collect();
    let inner_t = inner.trim();
    let (url, title) = if let Some(rest) = inner_t.strip_prefix('<') {
        match rest.find('>') {
            Some(gt) => {
                let after = rest[gt + 1..].trim();
                let title = parse_title(after);
                (rest[..gt].to_string(), title)
            }
            None => (inner_t.to_string(), None),
        }
    } else {
        // url is first whitespace-delimited token (spaces may be %-encoded
        // in real links; balanced-paren scan above already handled parens).
        let mut split = inner_t.splitn(2, |c: char| c.is_whitespace());
        let u = split.next().unwrap_or("").to_string();
        (u, split.next().and_then(parse_title))
    };
    Some((open + 1, close, url, title, pend + 1))
}

fn parse_title(s: &str) -> Option<String> {
    let t = s.trim();
    if t.len() >= 2 {
        let bytes: Vec<char> = t.chars().collect();
        if (bytes[0] == '"' && bytes[bytes.len() - 1] == '"')
            || (bytes[0] == '\'' && bytes[bytes.len() - 1] == '\'')
            || (bytes[0] == '(' && bytes[bytes.len() - 1] == ')')
        {
            return Some(bytes[1..bytes.len() - 1].iter().collect());
        }
    }
    None
}

fn find_closing_run(
    chars: &[char],
    mut from: usize,
    marker: char,
    run_len: usize,
) -> Option<usize> {
    while from < chars.len() {
        if chars[from] == '\\' {
            from += 2;
            continue;
        }
        if chars[from] == marker {
            let mut n = 0;
            while from + n < chars.len() && chars[from + n] == marker {
                n += 1;
            }
            if n >= run_len {
                return Some(from);
            }
            from += n;
            continue;
        }
        from += 1;
    }
    None
}

fn render_inline_range(
    chars: &[char],
    start: usize,
    end: usize,
    allow_links: bool,
    depth: usize,
) -> String {
    let mut out = String::new();
    let mut i = start;
    if depth > 40 {
        for c in &chars[start..end] {
            escape_text_char(*c, &mut out);
        }
        return out;
    }
    while i < end {
        let c = chars[i];
        match c {
            '\\' if i + 1 < end && chars[i + 1].is_ascii_punctuation() => {
                escape_text_char(chars[i + 1], &mut out);
                i += 2;
            }
            '`' => {
                let mut n = 0;
                while i + n < end && chars[i + n] == '`' {
                    n += 1;
                }
                let mut found: Option<usize> = None;
                let mut j = i + n;
                while j < end {
                    if chars[j] == '`' {
                        let mut m = 0;
                        while j + m < end && chars[j + m] == '`' {
                            m += 1;
                        }
                        if m == n {
                            found = Some(j);
                            break;
                        }
                        j += m;
                    } else {
                        j += 1;
                    }
                }
                match found {
                    Some(close) => {
                        let mut content: String = chars[i + n..close]
                            .iter()
                            .map(|c| if *c == '\n' { ' ' } else { *c })
                            .collect();
                        if content.len() >= 2
                            && content.starts_with(' ')
                            && content.ends_with(' ')
                            && !content.trim().is_empty()
                        {
                            content = content[1..content.len() - 1].to_string();
                        }
                        out.push_str("<code class=\"bg-surface px-1 py-0.5 font-mono text-xs\">");
                        out.push_str(&escape_html(&content));
                        out.push_str("</code>");
                        i = close + n;
                    }
                    None => {
                        out.push_str(&"`".repeat(n));
                        i += n;
                    }
                }
            }
            '!' if allow_links && i + 1 < end && chars[i + 1] == '[' => {
                match parse_link_at(chars, i + 1) {
                    Some((ts, te, url, title, next)) if next <= end => {
                        let alt: String = chars[ts..te].iter().collect();
                        let mut img = format!(
                            "<img src=\"{}\" alt=\"{}\"",
                            escape_html(&sanitize_url(&url)),
                            escape_html(&alt)
                        );
                        if let Some(t) = title {
                            img.push_str(&format!(" title=\"{}\"", escape_html(&t)));
                        }
                        img.push_str(" />");
                        out.push_str(&img);
                        i = next;
                    }
                    _ => {
                        out.push('!');
                        i += 1;
                    }
                }
            }
            '[' if allow_links => match parse_link_at(chars, i) {
                Some((ts, te, url, _title, next)) if next <= end => {
                    let inner = render_inline_range(chars, ts, te, false, depth + 1);
                    out.push_str(&link_html(&url, &inner));
                    i = next;
                }
                _ => {
                    out.push('[');
                    i += 1;
                }
            },
            '<' => {
                // Autolink <scheme:...> / <email> if a '>' closes it first.
                let mut j = i + 1;
                let mut ok = true;
                while j < end && chars[j] != '>' {
                    if chars[j].is_whitespace() || chars[j] == '<' {
                        ok = false;
                        break;
                    }
                    j += 1;
                }
                if ok && j < end && chars[j] == '>' && j > i + 1 {
                    let inner: String = chars[i + 1..j].iter().collect();
                    let is_url =
                        inner.contains("://") || inner.to_lowercase().starts_with("mailto:");
                    let is_email = inner.contains('@') && !inner.contains("://");
                    if is_url || is_email {
                        let href = if is_email && !inner.contains(':') {
                            format!("mailto:{}", inner)
                        } else {
                            inner.clone()
                        };
                        out.push_str(&link_html(&href, &escape_html(&inner)));
                        i = j + 1;
                    } else {
                        out.push_str("&lt;");
                        i += 1;
                    }
                } else {
                    out.push_str("&lt;");
                    i += 1;
                }
            }
            '&' => {
                // Preserve valid HTML entities, escape bare ampersands.
                let mut j = i + 1;
                while j < end && j < i + 12 && chars[j] != ';' {
                    j += 1;
                }
                let valid = j < end && chars[j] == ';' && {
                    let body: String = chars[i + 1..j].iter().collect();
                    let named = !body.is_empty() && body.chars().all(|c| c.is_ascii_alphanumeric());
                    let numeric = body.starts_with('#')
                        && body[1..].chars().all(|c| c.is_ascii_alphanumeric());
                    named || numeric
                };
                if valid {
                    for c in &chars[i..=j] {
                        out.push(*c);
                    }
                    i = j + 1;
                } else {
                    out.push_str("&amp;");
                    i += 1;
                }
            }
            '*' | '_' | '~' => {
                let marker = c;
                let mut run = 0;
                while i + run < end && chars[i + run] == marker {
                    run += 1;
                }
                let prev_char = if i > start { Some(chars[i - 1]) } else { None };
                let intraword = marker == '_'
                    && prev_char
                        .map(|p| p.is_alphanumeric() || p == '_')
                        .unwrap_or(false);
                let mut handled = false;
                if !intraword {
                    // Try longest marker first (~~, **, __), then single.
                    let attempts: Vec<usize> = if marker == '~' || run >= 2 {
                        vec![2, 1]
                    } else {
                        vec![1]
                    };
                    for want in attempts {
                        if want > run {
                            continue;
                        }
                        if let Some(close) =
                            find_closing_run(&chars[i + want..end], 0, marker, want)
                                .map(|rel| i + want + rel)
                        {
                            let cs = close;
                            let ce = cs + want;
                            if cs == i + want {
                                continue;
                            }
                            if marker == '_' {
                                let after = if ce < end { Some(chars[ce]) } else { None };
                                if after
                                    .map(|a| a.is_alphanumeric() || a == '_')
                                    .unwrap_or(false)
                                {
                                    continue;
                                }
                            }
                            let inner =
                                render_inline_range(chars, i + want, cs, allow_links, depth + 1);
                            let wrapped = match (marker, want) {
                                ('~', 2) => format!("<del>{}</del>", inner),
                                (_, 2) => format!("<strong>{}</strong>", inner),
                                _ => format!("<em>{}</em>", inner),
                            };
                            out.push_str(&wrapped);
                            i = ce;
                            handled = true;
                            break;
                        }
                    }
                }
                if !handled {
                    out.push_str(&marker.to_string().repeat(run));
                    i += run;
                }
            }
            'h' => {
                let at_boundary = i == start
                    || chars[i - 1].is_whitespace()
                    || chars[i - 1] == '('
                    || chars[i - 1] == '"'
                    || chars[i - 1] == '\'';
                let rest: String = chars[i..end].iter().collect();
                let is_bare =
                    at_boundary && (rest.starts_with("http://") || rest.starts_with("https://"));
                if is_bare {
                    let mut j = i;
                    while j < end && !chars[j].is_whitespace() && chars[j] != '<' {
                        j += 1;
                    }
                    let mut url_end = j;
                    // Trim trailing punctuation / unbalanced ')'.
                    loop {
                        if url_end <= i {
                            break;
                        }
                        let last = chars[url_end - 1];
                        if ".,;:!?".contains(last) {
                            url_end -= 1;
                            continue;
                        }
                        if last == ')' {
                            let segment: String = chars[i..url_end].iter().collect();
                            // Trim only an unbalanced wrapping `)`; keep balanced
                            // parentheses that belong to the URL itself.
                            if segment.matches(')').count() > segment.matches('(').count() {
                                url_end -= 1;
                                continue;
                            }
                        }
                        break;
                    }
                    if url_end > i {
                        let url: String = chars[i..url_end].iter().collect();
                        out.push_str(&link_html(&url, &escape_html(&url)));
                        i = url_end;
                    } else {
                        out.push('h');
                        i += 1;
                    }
                } else {
                    escape_text_char(c, &mut out);
                    i += 1;
                }
            }
            _ => {
                escape_text_char(c, &mut out);
                i += 1;
            }
        }
    }
    out
}

fn render_inline(text: &str) -> String {
    let chars: Vec<char> = text.chars().collect();
    render_inline_range(&chars, 0, chars.len(), true, 0)
}

struct ListItem {
    indent: usize,
    ordered: bool,
    start: i64,
    text: String,
}

struct ListNode {
    ordered: bool,
    start: i64,
    text: String,
    children: Vec<ListNode>,
}

fn parse_list_item(line: &str) -> Option<ListItem> {
    let mut indent = 0usize;
    let chars: Vec<char> = line.chars().collect();
    let mut idx = 0;
    while idx < chars.len() && (chars[idx] == ' ' || chars[idx] == '\t') {
        indent += if chars[idx] == '\t' { 4 } else { 1 };
        idx += 1;
    }
    if idx >= chars.len() {
        return None;
    }
    let rest: String = chars[idx..].iter().collect();
    let rest_chars: Vec<char> = rest.chars().collect();
    if matches!(rest_chars[0], '-' | '+' | '*')
        && (rest_chars.len() == 1 || rest_chars[1].is_whitespace())
    {
        let text = rest_chars[1..]
            .iter()
            .collect::<String>()
            .trim()
            .to_string();
        return Some(ListItem {
            indent,
            ordered: false,
            start: 1,
            text,
        });
    }
    // Ordered: digits then '.' or ')'
    let mut n = 0;
    while n < rest_chars.len() && rest_chars[n].is_ascii_digit() {
        n += 1;
    }
    if n > 0
        && n < rest_chars.len()
        && (rest_chars[n] == '.' || rest_chars[n] == ')')
        && (n + 1 >= rest_chars.len() || rest_chars[n + 1].is_whitespace())
    {
        let num_str: String = rest_chars[..n].iter().collect();
        let text = rest_chars[n + 1..]
            .iter()
            .collect::<String>()
            .trim()
            .to_string();
        return Some(ListItem {
            indent,
            ordered: true,
            start: num_str.parse().unwrap_or(1),
            text,
        });
    }
    None
}

fn build_list_tree(items: &[ListItem]) -> Vec<ListNode> {
    fn vec_at_depth(nodes: &mut Vec<ListNode>, depth: usize) -> &mut Vec<ListNode> {
        if depth <= 1 {
            nodes
        } else {
            let last = nodes.last_mut().expect("nonempty list level");
            vec_at_depth(&mut last.children, depth - 1)
        }
    }
    let mut roots: Vec<ListNode> = Vec::new();
    // Indent threshold per open depth level (index 0 = root level).
    let mut indents: Vec<usize> = Vec::new();
    for item in items {
        let node = ListNode {
            ordered: item.ordered,
            start: item.start,
            text: item.text.clone(),
            children: Vec::new(),
        };
        if roots.is_empty() {
            roots.push(node);
            indents.push(item.indent);
            continue;
        }
        // Exact level match -> sibling at that depth.
        if let Some(pos) = indents.iter().rposition(|&i| i == item.indent) {
            indents.truncate(pos + 1);
            vec_at_depth(&mut roots, pos + 1).push(node);
            continue;
        }
        if item.indent > *indents.last().unwrap() {
            // Deeper than every open level -> child of the last node chain.
            let depth = indents.len() + 1;
            indents.push(item.indent);
            vec_at_depth(&mut roots, depth).push(node);
            continue;
        }
        // Shallower than the deepest level but between open levels: pop to
        // the first level with a smaller indent and join it as a sibling
        // (replacing that level's threshold).
        while indents.len() > 1 && item.indent < *indents.last().unwrap() {
            indents.pop();
        }
        if item.indent == *indents.last().unwrap() {
            let depth = indents.len();
            vec_at_depth(&mut roots, depth).push(node);
        } else {
            let depth = indents.len();
            *indents.last_mut().unwrap() = item.indent;
            vec_at_depth(&mut roots, depth).push(node);
        }
    }
    roots
}

fn render_list_nodes(nodes: &[ListNode], opts: &RenderOpts) -> String {
    let text_size = if opts.is_description {
        "text-xs"
    } else {
        "text-sm"
    };
    let mut out = String::new();
    let mut i = 0;
    while i < nodes.len() {
        let ordered = nodes[i].ordered;
        let start = nodes[i].start;
        let mut group: Vec<&ListNode> = Vec::new();
        while i < nodes.len() && nodes[i].ordered == ordered {
            group.push(&nodes[i]);
            i += 1;
        }
        let (tag, list_type) = if ordered {
            ("ol", "list-decimal")
        } else {
            ("ul", "list-disc")
        };
        let start_attr = if ordered && start != 1 {
            format!(" start=\"{}\"", start)
        } else {
            String::new()
        };
        out.push_str(&format!(
            "<{}{} class=\"{} pl-5 mb-3 last:mb-0 space-y-1 {}\">\n",
            tag, start_attr, list_type, text_size
        ));
        for node in group {
            out.push_str("<li class=\"leading-normal\">");
            out.push_str(&render_inline(&node.text));
            if !node.children.is_empty() {
                out.push('\n');
                out.push_str(&render_list_nodes(&node.children, opts));
            }
            out.push_str("</li>\n");
        }
        out.push_str(&format!("</{}>\n", tag));
    }
    out
}

fn heading_class(depth: usize, color: &str) -> String {
    match depth {
        1 => format!("text-lg font-bold text-{} mt-4 mb-2 first:mt-0", color),
        2 => {
            if color == "info" {
                "text-base font-bold text-info mb-2 first:mt-0".to_string()
            } else {
                format!(
                    "text-base font-bold text-{} border-b border-border pb-1 mt-4 mb-2 first:mt-0",
                    color
                )
            }
        }
        3 => {
            if color == "info" {
                "text-xs font-bold uppercase tracking-wider text-secondary mt-3 mb-1 first:mt-0"
                    .to_string()
            } else {
                format!("text-sm font-bold text-{} mt-3 mb-1 first:mt-0", color)
            }
        }
        _ => "text-xs font-bold text-secondary mt-2 mb-1 first:mt-0".to_string(),
    }
}

fn parse_atx_heading(line: &str) -> Option<(usize, String)> {
    let trimmed = line.trim_start_matches(' ');
    if line.len() - trimmed.len() > 3 {
        return None;
    }
    let chars: Vec<char> = trimmed.chars().collect();
    let mut n = 0;
    while n < chars.len() && chars[n] == '#' {
        n += 1;
    }
    if n == 0 || n > 6 {
        return None;
    }
    if n < chars.len() && !chars[n].is_whitespace() {
        return None;
    }
    let mut content: String = chars[n..].iter().collect();
    content = content.trim().to_string();
    // Strip closing sequence.
    if content.ends_with('#') {
        let stripped = content.trim_end_matches('#').trim_end().to_string();
        if !stripped.is_empty() {
            content = stripped;
        }
    }
    Some((n, content))
}

fn is_thematic_break(line: &str) -> bool {
    let compact: String = line.chars().filter(|c| !c.is_whitespace()).collect();
    if compact.len() < 3 {
        return false;
    }
    let first = compact.chars().next().unwrap();
    (first == '-' || first == '*' || first == '_') && compact.chars().all(|c| c == first)
}

fn fence_open(line: &str) -> Option<(char, usize, String)> {
    let t = line.trim_start_matches(' ');
    if line.len() - t.len() > 3 {
        return None;
    }
    let chars: Vec<char> = t.chars().collect();
    if chars.len() < 3 {
        return None;
    }
    let fc = chars[0];
    if fc != '`' && fc != '~' {
        return None;
    }
    let mut n = 0;
    while n < chars.len() && chars[n] == fc {
        n += 1;
    }
    if n < 3 {
        return None;
    }
    let info: String = chars[n..].iter().collect();
    let lang = info
        .split_whitespace()
        .next()
        .unwrap_or("")
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '+' || *c == '-' || *c == '_')
        .collect();
    Some((fc, n, lang))
}

fn is_block_start(line: &str) -> bool {
    parse_atx_heading(line).is_some()
        || fence_open(line).is_some()
        || line.trim_start_matches(' ').starts_with('>')
        || parse_list_item(line).is_some()
        || is_thematic_break(line)
}

fn split_table_row(line: &str) -> Vec<String> {
    let mut cells: Vec<String> = Vec::new();
    let mut cur = String::new();
    let mut chars = line.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\\' && chars.peek() == Some(&'|') {
            cur.push('|');
            chars.next();
        } else if c == '|' {
            cells.push(cur.clone());
            cur.clear();
        } else {
            cur.push(c);
        }
    }
    cells.push(cur);
    // Drop empty outer cells produced by leading/trailing pipes.
    if cells
        .first()
        .map(|s| s.trim().is_empty() && line.trim_start().starts_with('|'))
        .unwrap_or(false)
    {
        cells.remove(0);
    }
    if cells
        .last()
        .map(|s| s.trim().is_empty() && line.trim_end().ends_with('|'))
        .unwrap_or(false)
    {
        cells.pop();
    }
    cells.iter().map(|s| s.trim().to_string()).collect()
}

fn is_table_separator(line: &str, expected: usize) -> Option<Vec<String>> {
    if !line.contains('|') && !line.contains('-') {
        return None;
    }
    let cells = split_table_row(line);
    if cells.len() != expected || cells.is_empty() {
        return None;
    }
    let mut aligns = Vec::new();
    for cell in &cells {
        let c = cell.trim();
        let body = c.trim_matches(':');
        if body.is_empty() || !body.chars().all(|ch| ch == '-') {
            return None;
        }
        let align = if c.starts_with(':') && c.ends_with(':') {
            "center"
        } else if c.ends_with(':') {
            "right"
        } else {
            "left"
        };
        aligns.push(align.to_string());
    }
    Some(aligns)
}

fn render_blocks(text: &str, opts: &RenderOpts) -> String {
    let normalized = text.replace("\r\n", "\n").replace('\r', "\n");
    let lines: Vec<&str> = normalized.split('\n').collect();
    let mut out = String::new();
    let mut i = 0usize;
    let text_size = if opts.is_description {
        "text-xs"
    } else {
        "text-sm"
    };
    while i < lines.len() {
        let line = lines[i];
        if line.trim().is_empty() {
            i += 1;
            continue;
        }
        // Fenced code
        if let Some((fc, flen, lang)) = fence_open(line) {
            i += 1;
            let mut body: Vec<&str> = Vec::new();
            while i < lines.len() {
                let l = lines[i];
                let t = l.trim_start_matches(' ');
                let mut n = 0;
                for c in t.chars() {
                    if c == fc {
                        n += 1;
                    } else {
                        break;
                    }
                }
                if n >= flen {
                    i += 1;
                    break;
                }
                body.push(l);
                i += 1;
            }
            let mut content = body.join("\n");
            if !body.is_empty() {
                content.push('\n');
            }
            let lang_cls = if lang.is_empty() {
                String::new()
            } else {
                format!(" language-{}", lang)
            };
            out.push_str(&format!(
                "<pre class=\"bg-surface p-2 mb-3 last:mb-0 overflow-x-auto text-xs font-mono max-h-60 overflow-y-auto whitespace-pre-wrap break-words\"><code class=\"bg-transparent p-0{}\">{}</code></pre>\n",
                lang_cls,
                escape_html(&content)
            ));
            continue;
        }
        // Heading
        if let Some((depth, content)) = parse_atx_heading(line) {
            out.push_str(&format!(
                "<h{} class=\"{}\">{}</h{}>\n",
                depth,
                heading_class(depth, opts.heading_color),
                render_inline(&content),
                depth
            ));
            i += 1;
            continue;
        }
        // Thematic break
        if is_thematic_break(line) {
            out.push_str("<hr class=\"text-tertiary my-2\" />\n");
            i += 1;
            continue;
        }
        // Blockquote
        if line.trim_start_matches(' ').starts_with('>') {
            let mut inner_lines: Vec<String> = Vec::new();
            while i < lines.len() {
                let l = lines[i];
                let t = l.trim_start_matches(' ');
                if let Some(rest) = t.strip_prefix('>') {
                    inner_lines.push(rest.strip_prefix(' ').unwrap_or(rest).to_string());
                    i += 1;
                } else {
                    break;
                }
            }
            let inner = render_blocks(&inner_lines.join("\n"), opts);
            let cls = if opts.is_description {
                "border-l-2 border-primary surface p-2 pl-3 text-secondary mb-3"
            } else {
                "border-l-2 border-primary pl-3 text-secondary mb-3"
            };
            out.push_str(&format!(
                "<blockquote class=\"{}\">{}</blockquote>\n",
                cls, inner
            ));
            continue;
        }
        // Table
        if line.contains('|') && i + 1 < lines.len() {
            let header = split_table_row(line);
            if !header.is_empty() {
                if let Some(aligns) = is_table_separator(lines[i + 1], header.len()) {
                    let mut html = String::from("<table>\n<thead>\n<tr>");
                    for (idx, cell) in header.iter().enumerate() {
                        let style = if aligns[idx] == "left" {
                            String::new()
                        } else {
                            format!(" style=\"text-align:{}\"", aligns[idx])
                        };
                        html.push_str(&format!("<th{}>{}</th>", style, render_inline(cell)));
                    }
                    html.push_str("</tr>\n</thead>\n<tbody>\n");
                    i += 2;
                    while i < lines.len() && !lines[i].trim().is_empty() && lines[i].contains('|') {
                        let mut row = split_table_row(lines[i]);
                        while row.len() < aligns.len() {
                            row.push(String::new());
                        }
                        html.push_str("<tr>");
                        for (idx, cell) in row.iter().take(aligns.len()).enumerate() {
                            let style = if aligns[idx] == "left" {
                                String::new()
                            } else {
                                format!(" style=\"text-align:{}\"", aligns[idx])
                            };
                            html.push_str(&format!("<td{}>{}</td>", style, render_inline(cell)));
                        }
                        html.push_str("</tr>\n");
                        i += 1;
                    }
                    html.push_str("</tbody>\n</table>\n");
                    out.push_str(&html);
                    continue;
                }
            }
        }
        // List
        if parse_list_item(line).is_some() {
            let mut items: Vec<ListItem> = Vec::new();
            while i < lines.len() {
                let l = lines[i];
                if let Some(item) = parse_list_item(l) {
                    items.push(item);
                    i += 1;
                } else if !l.trim().is_empty()
                    && (l.starts_with(' ') || l.starts_with('\t'))
                    && !items.is_empty()
                {
                    // Lazy continuation line.
                    let extra = l.trim().to_string();
                    if let Some(last) = items.last_mut() {
                        if !last.text.is_empty() {
                            last.text.push(' ');
                        }
                        last.text.push_str(&extra);
                    }
                    i += 1;
                } else {
                    break;
                }
            }
            let nodes = build_list_tree(&items);
            out.push_str(&render_list_nodes(&nodes, opts));
            continue;
        }
        // Paragraph: until blank or next block start.
        let mut para_lines: Vec<&str> = vec![line];
        i += 1;
        while i < lines.len() {
            let l = lines[i];
            if l.trim().is_empty() || is_block_start(l) {
                break;
            }
            para_lines.push(l);
            i += 1;
        }
        let para_text = para_lines.join("\n");
        let mut inner = render_inline(&para_text);
        if opts.soft_breaks {
            inner = inner.replace('\n', "<br />\n");
        }
        out.push_str(&format!(
            "<p class=\"mb-3 {} last:mb-0 leading-relaxed\">{}</p>\n",
            text_size, inner
        ));
    }
    out
}

fn render_markdown_opts(text: &str, opts: RenderOpts) -> String {
    if text.is_empty() {
        return String::new();
    }
    render_blocks(text, &opts)
}

/// Upstream `render_description_markdown`.
pub(crate) fn render_description_markdown(text: &str) -> String {
    render_markdown_opts(
        text,
        RenderOpts {
            heading_color: "primary",
            is_description: true,
            soft_breaks: true,
        },
    )
}

fn contains_dtext_markers(text: &str) -> bool {
    let lower = text.to_lowercase();
    for marker in [
        "[b]",
        "[/b]",
        "[i]",
        "[/i]",
        "[s]",
        "[/s]",
        "[quote]",
        "[/quote]",
        "[code]",
        "[/code]",
        "[spoiler]",
        "[expand]",
        "[tn]",
    ] {
        if lower.contains(marker) {
            return true;
        }
    }
    // "label":https://... named bare links (DText style).
    let chars: Vec<char> = text.chars().collect();
    for w in 0..chars.len() {
        if chars[w] == '"' {
            if let Some(rel) = chars[w + 1..].iter().position(|c| *c == '"') {
                let after = w + 1 + rel + 1;
                if after < chars.len() && chars[after] == ':' {
                    let rest: String = chars[after + 1..].iter().collect();
                    if rest.starts_with("http://") || rest.starts_with("https://") {
                        return true;
                    }
                }
            }
        }
    }
    false
}

// ---------------------------------------------------------------------------
// POST /api/media/preview-description (no DB needed for rendering)
// ---------------------------------------------------------------------------

fn cookie_value_pub(headers: &HeaderMap, name: &str) -> Option<String> {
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

/// Admin check that also works when the DB pool is not initialized yet:
/// with a pool it delegates to `require_write_admin`; without one it
/// accepts a valid signed JWT (and the admin_mode cookie for cookie
/// sessions), since user/API-key lookups need the DB.
async fn preview_admin(
    state: &Arc<AppState>,
    headers: &HeaderMap,
    params: &HashMap<String, String>,
) -> Result<String, Response> {
    if state.pool.read().await.is_some() {
        return crate::write::require_write_admin(state, headers, params).await;
    }
    let secret = state.settings.read().await.secret_key();
    let (token, from_cookie) = match cookie_value_pub(headers, "admin_token") {
        Some(t) => (Some(t), true),
        None => {
            let bearer = headers
                .get(header::AUTHORIZATION)
                .and_then(|v| v.to_str().ok())
                .and_then(|a| a.strip_prefix("Bearer ").map(str::to_string))
                .filter(|t| !t.starts_with("blom_"));
            (bearer, false)
        }
    };
    let Some(token) = token else {
        let mut r = err(StatusCode::UNAUTHORIZED, "Not authenticated");
        r.headers_mut()
            .insert(header::WWW_AUTHENTICATE, "Bearer".parse().unwrap());
        return Err(r);
    };
    let Some(sub) = auth::decode_token(&token, &secret, auth::now_unix()) else {
        let mut r = err(StatusCode::UNAUTHORIZED, "Not authenticated");
        r.headers_mut()
            .insert(header::WWW_AUTHENTICATE, "Bearer".parse().unwrap());
        return Err(r);
    };
    if from_cookie && cookie_value_pub(headers, "admin_mode").as_deref() != Some("true") {
        return Err(err(
            StatusCode::FORBIDDEN,
            "You need to be logged in as the admin to perform this action",
        ));
    }
    Ok(sub)
}

pub(crate) async fn preview_description(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Query(params): Query<HashMap<String, String>>,
    Json(payload): Json<Value>,
) -> Response {
    if let Err(r) = preview_admin(&state, &headers, &params).await {
        return r;
    }
    let text = match payload.get("text") {
        Some(Value::String(s)) => s.clone(),
        Some(_) => return err(StatusCode::UNPROCESSABLE_ENTITY, "text must be a string"),
        None => String::new(),
    };
    if text.chars().count() > 50000 {
        return err(
            StatusCode::UNPROCESSABLE_ENTITY,
            "text exceeds maximum length of 50000",
        );
    }
    // Drafts pasted from Danbooru/DText sources get the upstream
    // `dtext_to_plain` conversion (existing Rust port) before rendering.
    let md_text = if contains_dtext_markers(&text) {
        crate::sidecar_parsers::dtext_to_plain(&text)
    } else {
        text
    };
    Json(json!({"html": render_description_markdown(&md_text)})).into_response()
}

// ---------------------------------------------------------------------------
// GET /api/search/syntax-guide
// ---------------------------------------------------------------------------

const SYNTAX_GUIDE_LANGS: &[&str] = &["en", "ru", "sv", "zh-cn"];

fn resolve_syntax_lang(lang: &str, guide_exists: impl Fn(&str) -> bool) -> String {
    let clean = lang.trim().to_lowercase().replace('_', "-");
    if SYNTAX_GUIDE_LANGS.contains(&clean.as_str()) && guide_exists(&clean) {
        clean
    } else {
        "en".to_string()
    }
}

fn render_syntax_guide_content(content: &str) -> Option<String> {
    let trimmed = content.trim();
    if trimmed.is_empty() {
        return None;
    }
    // Split into sections at lines starting with "## " (upstream regex).
    let mut sections: Vec<String> = Vec::new();
    let mut cur = String::new();
    for line in trimmed.lines() {
        let is_h2 = line.starts_with("##") && line[2..].starts_with(|c: char| c.is_whitespace());
        if is_h2 && !cur.trim().is_empty() {
            sections.push(cur.clone());
            cur.clear();
        }
        cur.push_str(line);
        cur.push('\n');
    }
    if !cur.trim().is_empty() {
        sections.push(cur);
    }
    if sections.is_empty() {
        sections.push(trimmed.to_string());
    }
    let opts = RenderOpts {
        heading_color: "info",
        is_description: false,
        soft_breaks: false,
    };
    let rendered: Vec<String> = sections
        .iter()
        .map(|s| {
            format!(
                "<div class=\"bg p-2.5 border border-info\">{}</div>",
                render_markdown_opts(s.trim(), opts)
            )
        })
        .collect();
    Some(rendered.join("\n"))
}

pub(crate) async fn search_syntax_guide(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Query(params): Query<HashMap<String, String>>,
) -> Response {
    if let Err(r) = check_read_access(&state, &headers, &params).await {
        return r;
    }
    let lang_param = params
        .get("lang")
        .cloned()
        .unwrap_or_else(|| "en".to_string());
    let base_dir = state.settings.read().await.base_dir.clone();
    let web_parent = state.web_dir.parent().map(|p| p.to_path_buf());
    let mut dirs: Vec<std::path::PathBuf> = vec![base_dir.join("docs").join("Search Syntax Guide")];
    if let Some(wp) = web_parent {
        dirs.push(wp.join("docs").join("Search Syntax Guide"));
    }
    let guide_path = |lang: &str| -> Option<std::path::PathBuf> {
        for d in &dirs {
            let p = d.join(format!("syntax_guide-{}.md", lang));
            if p.is_file() {
                return Some(p);
            }
        }
        None
    };
    let resolved = resolve_syntax_lang(&lang_param, |l| guide_path(l).is_some());
    let html = match guide_path(&resolved) {
        Some(path) => {
            let mtime = std::fs::metadata(&path)
                .and_then(|m| m.modified())
                .ok()
                .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                .map(|d| d.as_nanos())
                .unwrap_or(0);
            // Small in-process cache keyed by path+mtime (upstream lru).
            use std::sync::{Mutex, OnceLock};
            static CACHE: OnceLock<Mutex<HashMap<String, (u128, String)>>> = OnceLock::new();
            let cache = CACHE.get_or_init(|| Mutex::new(HashMap::new()));
            let key = path.to_string_lossy().into_owned();
            if let Ok(m) = cache.lock() {
                if let Some((mt, html)) = m.get(&key) {
                    if *mt == mtime {
                        return Json(json!({"html": html, "lang": resolved})).into_response();
                    }
                }
            }
            match std::fs::read_to_string(&path) {
                Ok(content) => match render_syntax_guide_content(&content) {
                    Some(html) => {
                        if let Ok(mut m) = cache.lock() {
                            m.insert(key, (mtime, html.clone()));
                        }
                        Some(html)
                    }
                    None => None,
                },
                Err(_) => None,
            }
        }
        None => None,
    };
    Json(json!({"html": html, "lang": resolved})).into_response()
}

// ---------------------------------------------------------------------------
// Tests (pure logic only)
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    fn lite(id: i32, name: &str) -> TagLite {
        TagLite {
            id,
            name: name.to_string(),
            category: "general".into(),
            rating: None,
            post_count: 0,
            created_at: None,
        }
    }

    #[test]
    fn fnmatch_basics() {
        assert!(fnmatch_name("foo_*", "foo_bar"));
        assert!(fnmatch_name("foo_?", "foo_a"));
        assert!(!fnmatch_name("foo_?", "foo_ab"));
        assert!(fnmatch_name("*cat*", "wildcat_tag"));
        assert!(fnmatch_name("a[bc]d", "abd"));
        assert!(!fnmatch_name("a[bc]d", "aad"));
        assert!(fnmatch_name("a[!bc]d", "aad"));
        assert!(fnmatch_name("a[b-d]d", "acd"));
        assert!(!fnmatch_name("literal", "literalx"));
        assert!(fnmatch_name("exact", "exact"));
        assert!(fnmatch_name("[", "["));
    }

    #[test]
    fn trigger_groups_no_pattern_and_cartesian() {
        let active: HashSet<String> = ["foo_a".into(), "foo_b".into(), "bar".into()]
            .into_iter()
            .collect();
        let g = build_rule_trigger_groups(&["bar".into()], &[], &active);
        assert_eq!(g, vec![vec!["bar".to_string()]]);
        let g2 = build_rule_trigger_groups(&[], &["foo_*".into()], &active);
        assert_eq!(
            g2,
            vec![vec!["foo_a".to_string()], vec!["foo_b".to_string()]]
        );
        // Pattern matching nothing -> no groups.
        assert!(build_rule_trigger_groups(&[], &["zzz_*".into()], &active).is_empty());
    }

    #[test]
    fn expansion_target_pattern_and_transitive() {
        // cat -> mammal (target), wild* -> mammal (pattern-only... use target+pattern),
        // mammal -> animal transitive.
        let rules = vec![
            RuleLite {
                id: 1,
                target_ids: vec![1],
                patterns: vec![],
                implied_ids: vec![2],
            },
            RuleLite {
                id: 2,
                target_ids: vec![2],
                patterns: vec![],
                implied_ids: vec![3],
            },
            RuleLite {
                id: 3,
                target_ids: vec![4],
                patterns: vec!["wild*".into()],
                implied_ids: vec![5],
            },
        ];
        let names: HashMap<i32, String> = [
            (1, "cat"),
            (2, "mammal"),
            (3, "animal"),
            (4, "tiger"),
            (5, "predator"),
        ]
        .iter()
        .map(|(i, n)| (*i, n.to_string()))
        .collect();
        let init: HashSet<String> = ["cat".into(), "tiger".into(), "wild_cat".into()]
            .into_iter()
            .collect();
        let (implied, by) = expand_pure(&init, None, &rules, &names, 10);
        assert!(implied.contains(&"mammal".to_string()));
        assert!(implied.contains(&"animal".to_string()));
        assert!(implied.contains(&"predator".to_string()));
        assert_eq!(by.get("mammal").unwrap(), &vec![vec!["cat".to_string()]]);
        assert!(by
            .get("animal")
            .unwrap()
            .iter()
            .any(|g| g == &vec!["mammal".to_string()]));
        // Seed restriction: only groups touching seed 'tiger' fire; their
        // implied tags then become seeds for chained rules.
        let seed: HashSet<String> = ["tiger".into()].into_iter().collect();
        let (implied2, _) = expand_pure(&init, Some(&seed), &rules, &names, 10);
        assert!(!implied2.contains(&"mammal".to_string()));
        assert!(implied2.contains(&"predator".to_string()));
        // Pattern-only rule fires on names alone (unknown extra name wild_*).
        let pat_rules = vec![RuleLite {
            id: 9,
            target_ids: vec![],
            patterns: vec!["wild*".into()],
            implied_ids: vec![5],
        }];
        let init2: HashSet<String> = ["wild_dog".into()].into_iter().collect();
        let (implied3, _) = expand_pure(&init2, None, &pat_rules, &names, 10);
        assert_eq!(implied3, vec!["predator".to_string()]);
    }

    #[test]
    fn implication_payload_cleaning() {
        let v = json!({
            "target_tags": [" Cat ", "cat"],
            "target_tag_patterns": ["FOO_*"],
            "implied_tags": ["Dog"]
        });
        let p = parse_implication_payload(&v).unwrap();
        assert!(p.target_tags.contains("cat"));
        assert!(p.target_tag_patterns.contains("foo_*"));
        assert!(p.implied_tags.contains("dog"));
        let bad = json!({"implied_tags": [42]});
        assert!(parse_implication_payload(&bad).is_err());
    }

    #[test]
    fn placeholder_offset() {
        assert_eq!(
            offset_placeholders("a = $1 AND b IN ($2, $12)", 10),
            "a = $11 AND b IN ($12, $22)"
        );
        assert_eq!(offset_placeholders("x = $3", 0), "x = $3");
    }

    #[test]
    fn tag_rating_fragment_cases() {
        let mut binds: Vec<Bind> = Vec::new();
        assert_eq!(tag_rating_fragment(None, "t", &mut binds), None);
        assert_eq!(
            tag_rating_fragment(Some("none"), "t", &mut binds).unwrap(),
            "t.rating::text IS NULL"
        );
        let f = tag_rating_fragment(Some("safe"), "t", &mut binds).unwrap();
        assert!(f.contains("t.rating::text IS NULL OR t.rating::text = ANY($1)"));
        // All three ratings allowed -> unfiltered.
        assert_eq!(
            tag_rating_fragment(Some("safe,questionable,explicit"), "t", &mut binds),
            None
        );
    }

    #[test]
    fn normalize_id_groups_cases() {
        let tags = vec![lite(1, "cat"), lite(2, "dog")];
        let rules: Vec<RuleLite> = Vec::new();
        let st = build_structures(&tags, &rules);
        let raw = Some(json!([["cat", 2], ["2", "dog"]]));
        assert_eq!(normalize_id_groups(&raw, &st), vec![vec![1, 2], vec![2]]);
        assert_eq!(
            raw_id_groups(&Some(json!([[1, 2]]))),
            Some(vec![vec![1, 2]])
        );
        assert_eq!(raw_id_groups(&Some(json!([["cat"]]))), None);
    }

    #[test]
    fn compute_groups_and_backfill_plan() {
        // dog (2) & cat (1) trigger mammal (3).
        let tags = vec![lite(1, "cat"), lite(2, "dog"), lite(3, "mammal")];
        let rules = vec![RuleLite {
            id: 1,
            target_ids: vec![1, 2],
            patterns: vec![],
            implied_ids: vec![3],
        }];
        let st = build_structures(&tags, &rules);
        let post: HashSet<i32> = [1, 2, 3].into_iter().collect();
        assert_eq!(
            compute_groups_for_tag(3, &post, &st),
            vec![vec!["cat".to_string(), "dog".to_string()]]
        );
        // Backfill: mammal present but not flagged implied -> update.
        let rows = vec![
            (10, 1, false, None),
            (10, 2, false, None),
            (10, 3, false, None),
        ];
        let plan = plan_backfill(&st, &rows);
        assert_eq!(plan.updates.len(), 1);
        assert_eq!(plan.updates[0].0, 10);
        assert_eq!(plan.updates[0].1, 3);
        assert_eq!(plan.updates[0].2, vec![vec![1, 2]]);
        // Already flagged with the same pure-int groups -> no update.
        let rows2 = vec![
            (10, 1, false, None),
            (10, 2, false, None),
            (10, 3, true, Some(json!([[1, 2]]))),
        ];
        assert!(plan_backfill(&st, &rows2).updates.is_empty());
    }

    #[test]
    fn simulate_core_grouping() {
        let tags = vec![lite(1, "cat"), lite(2, "mammal")];
        let rules = vec![RuleLite {
            id: 1,
            target_ids: vec![1],
            patterns: vec![],
            implied_ids: vec![2],
        }];
        let st = build_structures(&tags, &rules);
        let media = vec![(7i32, [1].into_iter().collect::<HashSet<i32>>())];
        let affected = simulate_core(&tags, &rules, &st, &media);
        assert_eq!(affected.len(), 1);
        assert_eq!(affected[0]["media_id"], 7);
        assert_eq!(affected[0]["added_tags"], json!(["mammal"]));
        assert_eq!(affected[0]["implied_by"]["mammal"], json!([["cat"]]));
    }

    #[test]
    fn syntax_lang_resolution() {
        let exists = |l: &str| l == "sv" || l == "en";
        assert_eq!(resolve_syntax_lang("SV", exists), "sv");
        assert_eq!(resolve_syntax_lang("zh_CN", exists), "en"); // no file -> en
        assert_eq!(resolve_syntax_lang("xx", exists), "en");
        assert_eq!(resolve_syntax_lang("", exists), "en");
    }

    #[test]
    fn markdown_description_rendering() {
        let html = render_description_markdown("# Title\n\nHello **bold** and *it* and [link](https://example.com) <script>x</script>\nsecond line");
        assert!(
            html.contains(
                "<h1 class=\"text-lg font-bold text-primary mt-4 mb-2 first:mt-0\">Title</h1>"
            ),
            "{}",
            html
        );
        assert!(html.contains("<strong>bold</strong>"));
        assert!(html.contains("<em>it</em>"));
        assert!(html.contains("href=\"https://example.com\""));
        assert!(html.contains("&lt;script&gt;"));
        assert!(
            html.contains("second line") && html.contains("<br />\n"),
            "soft break: {}",
            html
        );
        assert!(html.contains("<p class=\"mb-3 text-xs last:mb-0 leading-relaxed\">"));
    }

    #[test]
    fn markdown_blocks_and_sanitization() {
        let html = render_description_markdown("## Sub\n\n- one\n- two\n\n1. first\n2. second\n\n> quoted **text**\n\n---\n\n```rust\nlet x = 1 < 2;\n```\n\n[evil](javascript:alert(1)) and `code` ~~gone~~");
        assert!(html.contains("border-b border-border"), "{}", html);
        assert!(html.contains("<ul class=\"list-disc pl-5 mb-3 last:mb-0 space-y-1 text-xs\">"));
        assert!(html.contains("<li class=\"leading-normal\">one</li>"));
        assert!(html.contains("<ol class=\"list-decimal"));
        assert!(html.contains("<blockquote class=\"border-l-2 border-primary surface"));
        assert!(html.contains("<hr class=\"text-tertiary my-2\" />"));
        assert!(html.contains("language-rust"));
        assert!(html.contains("1 &lt; 2;"));
        assert!(
            html.contains("href=\"#\""),
            "javascript: sanitized: {}",
            html
        );
        assert!(
            html.contains("<code class=\"bg-surface px-1 py-0.5 font-mono text-xs\">code</code>")
        );
        assert!(html.contains("<del>gone</del>"));
    }

    #[test]
    fn markdown_table_and_autolink() {
        let html = render_description_markdown(
            "| A | B |\n| --- | ---: |\n| 1 | 2 |\n\nsee https://example.com/foo.",
        );
        assert!(html.contains("<table>"));
        assert!(html.contains("text-align:right"));
        assert!(html.contains("href=\"https://example.com/foo\""));
        assert!(html.contains("</a>."));
    }

    #[test]
    fn dtext_marker_detection() {
        assert!(contains_dtext_markers("[b]bold[/b]"));
        assert!(contains_dtext_markers("\"label\":https://example.com"));
        assert!(!contains_dtext_markers("plain **markdown** text"));
        let converted = crate::sidecar_parsers::dtext_to_plain("[b]bold[/b] and [quote]hi[/quote]");
        assert!(converted.contains("**bold**"));
        let html = render_description_markdown(&converted);
        assert!(html.contains("<strong>bold</strong>"));
        assert!(html.contains("<blockquote"));
    }

    #[test]
    fn guide_section_rendering() {
        let html = render_syntax_guide_content(
            "intro text\n\n## Tags\n\nfoo bar\n\n## Meta\n\nrating:safe",
        )
        .unwrap();
        assert!(html.contains("<div class=\"bg p-2.5 border border-info\">"));
        assert!(html.contains("text-info"));
        assert!(render_syntax_guide_content("   ").is_none());
    }
}

// ---------------------------------------------------------------------------
// Property tests (historical bug fixes as invariants; bounded strategies)
// ---------------------------------------------------------------------------

#[cfg(test)]
mod prop_tests {
    use super::*;
    use proptest::prelude::*;

    const MD_ALPHABET: &[char] = &[
        'a', 'b', 'c', 'e', 'h', 'i', 'p', 'r', 's', 't', 'x', ' ', '\n', '\t', '<', '>', '&', '"',
        '\'', '[', ']', '(', ')', '*', '_', '~', '`', '#', '|', '-', '!', ':', '/', '.', ',', '\\',
        '\u{0}', 'é', 'ü', '中', '🚀',
    ];
    const WORD_ALPHABET: &[char] = &[
        'a', 'b', 'c', 'x', 'y', 'z', 'A', 'B', '0', '1', '9', '_', 'é', 'ü', '中',
    ];
    const PLAIN_ALPHABET: &[char] = &[
        'a', 'b', 'c', 'x', 'y', 'z', 'A', 'B', '0', '1', ' ', 'é', 'ü', '中', '🚀',
    ];
    const NAME_ALPHABET: &[char] = &[
        'a', 'b', 'C', 'D', 'x', 'Y', '0', '1', '_', ' ', 'é', 'Ü', '\t',
    ];

    fn text_from(alphabet: &'static [char], max: u32) -> impl Strategy<Value = String> {
        prop::collection::vec(0..alphabet.len(), 0..=max as usize)
            .prop_map(move |idx| idx.into_iter().map(|i| alphabet[i]).collect())
    }

    fn word() -> impl Strategy<Value = String> {
        text_from(WORD_ALPHABET, 8)
    }

    fn rule(id: i32, targets: Vec<i32>, patterns: Vec<String>, implied: Vec<i32>) -> RuleLite {
        RuleLite {
            id,
            target_ids: targets,
            patterns,
            implied_ids: implied,
        }
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(48))]

        #[test]
        fn markdown_never_panics_and_no_raw_script(s in text_from(MD_ALPHABET, 96)) {
            let html = render_description_markdown(&s);
            let _ = render_inline(&s);
            let _ = render_syntax_guide_content(&s);
            let _ = contains_dtext_markers(&s);
            if contains_dtext_markers(&s) {
                let converted = crate::sidecar_parsers::dtext_to_plain(&s);
                let _ = render_description_markdown(&converted);
            }
            assert!(!html.to_lowercase().contains("<script"));
        }

        #[test]
        fn escape_html_and_sanitize_url_invariants(
            s in text_from(MD_ALPHABET, 48),
            u in text_from(MD_ALPHABET, 32),
        ) {
            let esc = escape_html(&s);
            assert!(!esc.contains('<') && !esc.contains('>') && !esc.contains('"'));
            // Every '&' left after removing known entities must be none.
            let stripped = esc
                .replace("&amp;", "")
                .replace("&lt;", "")
                .replace("&gt;", "")
                .replace("&quot;", "");
            assert!(!stripped.contains('&'), "bare & in escaped {:?}", esc);

            let once = sanitize_url(&u);
            assert_eq!(sanitize_url(&once), once.clone());
            if once != "#" {
                assert!(!once.chars().any(|c| c.is_control()));
                // If a scheme is present (before any /,?,#), it is allowed.
                let scheme_end = once.char_indices().find_map(|(i, c)| {
                    if c == ':' { Some(i) } else { None }
                });
                // Recompute properly: find first of :/?#
                let mut found = None;
                for (i, c) in once.char_indices() {
                    if c == ':' { found = Some(i); break; }
                    if c == '/' || c == '?' || c == '#' { break; }
                }
                let _ = scheme_end;
                if let Some(idx) = found {
                    let scheme = once[..idx].to_lowercase();
                    assert!(["http", "https", "mailto"].contains(&scheme.as_str()));
                }
            }
        }

        #[test]
        fn link_html_sanitizes_scheme_and_escapes_attribute(
            scheme_idx in 0..9usize,
            rest in text_from(WORD_ALPHABET, 10),
            quote_idx in 0..3usize,
        ) {
            let schemes = ["javascript", "JaVaScRiPt", "data", "vbscript", "http", "https", "mailto", "ftp", ""];
            let scheme = schemes[scheme_idx];
            let tail = if quote_idx == 0 { rest.to_string() } else if quote_idx == 1 { format!("{}\"><script>", rest) } else { format!("{} x=\"y", rest) };
            let url = if scheme.is_empty() { tail.clone() } else { format!("{}:{}", scheme, tail) };
            let html = link_html(&url, "inner");
            let href_start = html.find("href=\"").unwrap() + 6;
            let href_end = html[href_start..].find('"').unwrap() + href_start;
            let href = &html[href_start..href_end];
            assert!(!href.contains('<') && !href.contains('>'));
            let scheme_l = scheme.to_lowercase();
            let bad_scheme =
                !scheme.is_empty() && !["http", "https", "mailto"].contains(&scheme_l.as_str());
            if bad_scheme || url.trim().is_empty() {
                assert_eq!(href, "#");
            } else if !url.chars().any(|c| c.is_control()) {
                assert_eq!(href, escape_html(url.trim()));
            }
            assert!(!html.to_lowercase().contains("href=\"javascript:"));
            assert!(!html.to_lowercase().contains("<script"));
        }

        #[test]
        fn plain_text_passthrough_and_text_escaping(s in text_from(PLAIN_ALPHABET, 40)) {
            assert_eq!(render_inline(&s), s.clone());
        }

        #[test]
        fn text_escaping_of_angle_amp(s in text_from(&['a', 'b', ' ', '<', '>', '&', 'é'], 40)) {
            let expected: String = s.chars().flat_map(|c| match c {
                '&' => "&amp;".to_string().chars().collect::<Vec<_>>(),
                '<' => "&lt;".to_string().chars().collect::<Vec<_>>(),
                '>' => "&gt;".to_string().chars().collect::<Vec<_>>(),
                _ => vec![c],
            }).collect();
            assert_eq!(render_inline(&s), expected);
        }

        #[test]
        fn placeholder_offsets_shift_numbers_only(
            nums in prop::collection::vec(0..10000u32, 1..6),
            offset in 0..101usize,
            frag in text_from(&['$', '1', '9', 'a', ' ', '=', 'é'], 40),
        ) {
            assert_eq!(offset_placeholders(&frag, 0), frag.clone());
            assert_eq!(offset_placeholders("unchanged", offset), "unchanged");
            let built = nums.iter().map(|n| format!("${}", n)).collect::<Vec<_>>().join(" AND ");
            let expected = nums.iter().map(|n| format!("${}", n + offset as u32)).collect::<Vec<_>>().join(" AND ");
            assert_eq!(offset_placeholders(&built, offset), expected);
        }

        #[test]
        fn implication_payload_cleaning(
            raw in prop::collection::vec(text_from(NAME_ALPHABET, 12), 0..7),
            nums in prop::collection::vec(0..100i64, 1..4),
        ) {
            let expected: HashSet<String> = raw.iter().map(|s| s.trim().to_lowercase()).filter(|s| !s.is_empty()).collect();
            let v = json!({"target_tags": raw, "target_tag_patterns": raw, "implied_tags": raw});
            let p = parse_implication_payload(&v).unwrap();
            assert_eq!(&p.target_tags, &expected);
            assert_eq!(&p.target_tag_patterns, &expected);
            assert_eq!(&p.implied_tags, &expected);
            for item in &p.target_tags {
                assert!(!item.is_empty());
                assert_eq!(item.trim().to_lowercase(), item.clone());
            }
            // Same cleaned name in target and implied is preserved in both (no cross-removal).
            assert_eq!(&p.target_tags, &p.implied_tags);
            let bad = json!({"implied_tags": nums});
            assert!(parse_implication_payload(&bad).is_err());
            assert!(parse_implication_payload(&json!({"target_tags": {"not": "array"}})).is_err());
            assert!(parse_implication_payload(&json!({})).unwrap().implied_tags.is_empty());
        }

        #[test]
        fn trigger_groups_cartesian_and_collapsed(
            foo_n in 1..7usize,
            bar_n in 1..7usize,
            base_present in any::<bool>(),
        ) {
            let foos: Vec<String> = (0..foo_n).map(|i| format!("foo_{}", i)).collect();
            let bars: Vec<String> = (0..bar_n).map(|i| format!("bar_{}", i)).collect();
            let mut active: HashSet<String> = foos.iter().chain(&bars).cloned().collect();
            active.insert("zzz".to_string());
            let mut base: Vec<String> = Vec::new();
            if base_present {
                base.push("base".to_string());
                active.insert("base".to_string());
            }
            let groups = build_rule_trigger_groups(&base, &["foo_*".to_string(), "bar_*".to_string()], &active);
            let total = foo_n * bar_n;
            if total <= 16 {
                assert_eq!(groups.len(), total);
                for g in &groups {
                    let mut sorted = g.clone();
                    sorted.sort();
                    assert_eq!(g, &sorted);
                    let dedup: HashSet<_> = g.iter().collect();
                    assert_eq!(dedup.len(), g.len());
                    if base_present { assert!(g.contains(&"base".to_string())); }
                    assert_eq!(g.iter().filter(|n| n.starts_with("foo_")).count(), 1);
                    assert_eq!(g.iter().filter(|n| n.starts_with("bar_")).count(), 1);
                }
                let uniq: HashSet<_> = groups.iter().collect();
                assert_eq!(uniq.len(), groups.len());
            } else {
                assert_eq!(groups.len(), 1);
                let mut expected: Vec<String> = base.clone();
                expected.extend(foos.iter().cloned());
                expected.extend(bars.iter().cloned());
                expected.sort();
                expected.dedup();
                assert_eq!(&groups[0], &expected);
            }
            assert!(build_rule_trigger_groups(&base, &["nope_*".to_string()], &active).is_empty());
            let no_pat = build_rule_trigger_groups(&["b".to_string(), "a".to_string(), "b".to_string()], &[], &active);
            assert_eq!(no_pat, vec![vec!["a".to_string(), "b".to_string()]]);
        }

        #[test]
        fn expansion_chain_cycle_and_depth(
            n in 2..8i32,
            cycle in any::<bool>(),
            depth in 0..12usize,
        ) {
            let names: HashMap<i32, String> = (1..=n).map(|i| (i, format!("t{}", i))).collect();
            let mut rules: Vec<RuleLite> = (1..n).map(|i| rule(i, vec![i], vec![], vec![i + 1])).collect();
            if cycle {
                rules.push(rule(99, vec![n], vec![], vec![1]));
            }
            let init: HashSet<String> = ["t1".to_string()].into_iter().collect();
            let (implied, by) = expand_pure(&init, None, &rules, &names, depth);
            let upto = std::cmp::min(depth as i32, n - 1);
            let expected: Vec<String> = (2..=1 + upto).map(|i| format!("t{}", i)).collect();
            assert_eq!(&implied, &expected);
            assert!(!implied.contains(&"t1".to_string()));
            for (idx, name) in expected.iter().enumerate() {
                let prev = format!("t{}", idx + 1);
                let groups = by.get(name).expect("attribution");
                assert!(groups.contains(&vec![prev]));
            }
            // depth 0 => nothing, regardless of cycle
            let (none, _) = expand_pure(&init, None, &rules, &names, 0);
            assert!(none.is_empty());
        }

        #[test]
        fn expansion_arbitrary_graph_invariants(
            edges in prop::collection::vec((0..5i32, 0..5i32), 0..9),
            init_idx in prop::collection::vec(0..5i32, 0..4),
        ) {
            let names: HashMap<i32, String> = (1..=5).map(|i| (i, format!("t{}", i))).collect();
            let rules: Vec<RuleLite> = edges.iter().enumerate().map(|(k, (t, i))| {
                rule(k as i32 + 1, vec![t + 1], vec![], vec![i + 1])
            }).collect();
            let init: HashSet<String> = init_idx.iter().map(|i| format!("t{}", i + 1)).collect();
            let (implied, by) = expand_pure(&init, None, &rules, &names, 10);
            let mut sorted = implied.clone();
            sorted.sort();
            assert_eq!(&implied, &sorted);
            let dedup: HashSet<_> = implied.iter().collect();
            assert_eq!(dedup.len(), implied.len());
            for name in &implied {
                assert!(!init.contains(&name.to_lowercase()));
                assert!(names.values().any(|v| v == name));
            }
            let allowed: HashSet<String> = init.union(&implied.iter().cloned().collect::<HashSet<_>>()).cloned().collect();
            for (key, groups) in &by {
                assert!(implied.contains(key));
                for g in groups {
                    assert!(!g.is_empty());
                    let mut sg = g.clone(); sg.sort();
                    assert_eq!(g, &sg);
                    let gd: HashSet<_> = g.iter().collect();
                    assert_eq!(gd.len(), g.len());
                    assert!(!g.contains(key));
                    for member in g { assert!(allowed.contains(member)); }
                }
            }
        }

        #[test]
        fn fnmatch_properties(
            lit in text_from(&['a', 'b', 'c', '0', '_', 'é'], 10),
            any_s in text_from(MD_ALPHABET, 24),
            c_code in 97..123i32,
        ) {
            let c = char::from_u32(c_code as u32).unwrap();
            assert!(fnmatch_name(&lit, &lit));
            assert!(!fnmatch_name(&lit, &format!("{}x", lit)));
            assert!(fnmatch_name("*", &any_s));
            assert!(fnmatch_name("**", &any_s));
            assert_eq!(fnmatch_name("", &any_s), any_s.is_empty());
            assert!(fnmatch_name("?", &c.to_string()));
            assert!(!fnmatch_name("?", ""));
            assert!(!fnmatch_name("?", "ab"));
            assert!(fnmatch_name(&format!("{}*", lit), &format!("{}{}", lit, any_s)));
            assert!(!fnmatch_name("AbC", "abc"));
            assert!(fnmatch_name("ABC", "ABC"));
            let in_class = ('a'..='c').contains(&c);
            assert_eq!(fnmatch_name("[a-c]", &c.to_string()), in_class);
            assert_eq!(fnmatch_name("[!a-c]", &c.to_string()), !in_class);
            assert!(fnmatch_name("[", "["));
            assert!(fnmatch_name("[a", "[a"));
            assert!(!fnmatch_name("[a", "a"));
        }

        #[test]
        fn tag_rating_normalization_and_fragment(
            s in text_from(&['s', 'a', 'f', 'e', 'n', 'o', ' ', 'S', 'N', 'x', ','], 16),
            canon_idx in 0..4usize,
            col_idx in 0..3usize,
        ) {
            let norm = s.trim().to_lowercase();
            let res = normalize_tag_rating(Some(&s));
            match norm.as_str() {
                "" | "none" => assert!(res.is_ok() && res.unwrap().is_none()),
                "safe" | "questionable" | "explicit" => assert_eq!(res.unwrap().map(|v| v.to_string()), Some(norm.clone())),
                _ => assert!(res.is_err()),
            }
            assert!(normalize_tag_rating(None).unwrap().is_none());
            let canons = ["safe", "questionable", "explicit", "none"];
            let canon = canons[canon_idx];
            let padded = format!("  {}  ", canon.to_uppercase());
            if canon == "none" {
                assert!(normalize_tag_rating(Some(&padded)).unwrap().is_none());
            } else {
                assert_eq!(normalize_tag_rating(Some(&padded)).unwrap(), Some(canon));
            }
            let cols = ["t", "m", "tag"];
            let col = cols[col_idx];
            // none -> IS NULL, no bind
            let mut binds: Vec<Bind> = vec![Bind::Int(0)];
            assert_eq!(tag_rating_fragment(Some(" NONE "), col, &mut binds), Some(format!("{}.rating::text IS NULL", col)));
            assert_eq!(binds.len(), 1);
            // single valid (incl. s/q/e aliases) -> one TextArray bind, placeholder = len after push
            for (tok, full) in [("safe", "safe"), ("S", "safe"), (" q ", "questionable"), ("explicit", "explicit")] {
                let mut b: Vec<Bind> = vec![Bind::Int(0)];
                let frag = tag_rating_fragment(Some(tok), col, &mut b).unwrap();
                assert_eq!(frag, format!("({}.rating::text IS NULL OR {}.rating::text = ANY($2))", col, col));
                assert_eq!(b.len(), 2);
                match &b[1] { Bind::TextArray(v) => assert_eq!(v, &vec![full.to_string()]), _ => unreachable!("expected TextArray bind") }
            }
            // all three -> unfiltered; empty/garbage -> unfiltered, binds untouched
            let mut b: Vec<Bind> = vec![Bind::Int(0)];
            assert_eq!(tag_rating_fragment(Some("safe,q,explicit"), col, &mut b), None);
            assert_eq!(tag_rating_fragment(Some(" , ,"), col, &mut b), None);
            assert_eq!(tag_rating_fragment(Some("bogus,also_bad"), col, &mut b), None);
            assert_eq!(tag_rating_fragment(None, col, &mut b), None);
            assert_eq!(tag_rating_fragment(Some("   "), col, &mut b), None);
            assert_eq!(b.len(), 1);
            let _ = s;
        }

        #[test]
        fn syntax_lang_and_guide_sections(
            lang in text_from(&['e', 'n', 'r', 'u', 's', 'v', 'z', 'h', '-', '_', ' ', 'x', 'C'], 14),
            sections in 1..6usize,
            arbitrary in text_from(MD_ALPHABET, 48),
        ) {
            let cleaned = lang.trim().to_lowercase().replace('_', "-");
            let got = resolve_syntax_lang(&lang, |_| true);
            if SYNTAX_GUIDE_LANGS.contains(&cleaned.as_str()) {
                assert_eq!(got.clone(), cleaned.clone());
            } else {
                assert_eq!(got.clone(), "en");
            }
            assert_eq!(resolve_syntax_lang(&lang, |_| false), "en");
            assert!(SYNTAX_GUIDE_LANGS.contains(&got.as_str()));

            for content in [arbitrary.clone(), "  ".to_string(), "x".to_string()] {
                let rendered = render_syntax_guide_content(&content);
                assert_eq!(rendered.is_none(), content.trim().is_empty());
                if let Some(html) = rendered {
                    assert!(!html.to_lowercase().contains("<script"));
                }
            }
            let mut content = String::new();
            for i in 0..sections {
                content.push_str(&format!("## Sec{}\n\nbody{} word\n\n", i, i));
            }
            let html = render_syntax_guide_content(&content).unwrap();
            assert_eq!(html.matches("<div class=\"bg p-2.5 border border-info\">").count(), sections);
            for i in 0..sections {
                assert!(html.contains(&format!("body{} word", i)));
            }
        }

        #[test]
        fn markdown_tables_split_separator_and_render(
            w1 in word(),
            w2 in word(),
            cells in prop::collection::vec(word(), 1..5),
            seed in 0..3usize,
        ) {
            prop_assume!(!w1.is_empty() && !w2.is_empty());
            prop_assume!(cells.iter().all(|c| !c.is_empty()));
            // split_table_row: joined cells roundtrip (outer pipes)
            let line = format!("| {} | {} |", w1, w2);
            assert_eq!(split_table_row(&line), vec![w1.clone(), w2.clone()]);
            // escaped pipe inside a cell
            let cell = format!("{}|{}", w1, w2);
            let line2 = format!("| {} | end |", cell.replace('|', "\\|"));
            assert_eq!(split_table_row(&line2), vec![cell.clone(), "end".to_string()]);
            // separator aligns
            let aligns_expected: Vec<String> = cells.iter().enumerate().map(|(i, _)| ["left", "center", "right"][(seed + i) % 3].to_string()).collect();
            let sep_cells: Vec<&str> = aligns_expected.iter().map(|a| match a.as_str() { "center" => ":---:", "right" => "---:", _ => "---" }).collect();
            let sep_line = format!("| {} |", sep_cells.join(" | "));
            assert_eq!(is_table_separator(&sep_line, cells.len()), Some(aligns_expected.clone()));
            assert!(is_table_separator("| abc |", 1).is_none());
            // rendered table (cells sanitised of '_' so emphasis cannot rewrite them)
            let cells_render: Vec<String> = cells.iter().map(|c| c.replace('_', "x")).collect();
            let doc = format!("| {} |\n{}\n| {} |\n", cells_render.join(" | "), sep_line, cells_render.iter().map(|c| format!("{}x", c)).collect::<Vec<_>>().join(" | "));
            let html = render_description_markdown(&doc);
            assert!(html.contains("<table>"));
            for c in &cells_render { assert!(html.contains(c.as_str())); }
            if aligns_expected.contains(&"center".to_string()) { assert!(html.contains("text-align:center")); }
            if aligns_expected.contains(&"right".to_string()) { assert!(html.contains("text-align:right")); }
            // malformed separator -> no table
            let bad = format!("| {} |\n| abc |\n| 1 |\n", cells.join(" | "));
            // only meaningful when single-column expectation also fails; abc never a separator
            assert!(!render_description_markdown(&bad).contains("<table>"));
        }

        #[test]
        fn markdown_blocks_autolinks_and_dtext(
            words in prop::collection::vec(word(), 1..5),
            suffix in word(),
            depth in 1..8usize,
            punct_idx in 0..6usize,
            marker_idx in 0..6usize,
        ) {
            prop_assume!(words.iter().all(|w| !w.is_empty()));
            prop_assume!(!suffix.is_empty());
            let doc = format!("{} {}\n\n{}\n\n> quoted{}\n\n```rust\nlet v = \"<x>\";\n```\n\n---\n", "#".repeat(depth), words[0], words[1.min(words.len()-1)], words[0]);
            let html = render_description_markdown(&doc);
            if depth <= 6 {
                assert!(html.contains(&format!("<h{} ", depth)));
            } else {
                assert!(!html.contains("<h7"));
            }
            assert!(html.contains("<blockquote"));
            assert!(html.contains("language-rust"));
            assert!(html.contains("&lt;x&gt;"));
            assert!(html.contains("<hr"));
            // list rendering ('_' sanitised so emphasis cannot rewrite the words)
            let list_words: Vec<String> = words.iter().map(|w| w.replace('_', "x")).collect();
            let list_doc = list_words.iter().map(|w| format!("- {}", w)).collect::<Vec<_>>().join("\n");
            let list_html = render_description_markdown(&list_doc);
            for w in &list_words { assert!(list_html.contains(&format!("<li class=\"leading-normal\">{}</li>", w))); }
            // bare autolink: trailing punctuation / paren trimmed from href
            let url = format!("https://example.com/{}", suffix);
            let puncts = ["", ".", ",", "!", "?", ")"];
            let punct = puncts[punct_idx];
            if punct == ")" {
                let h = render_description_markdown(&format!("(see {})", url));
                // parenthesised bare URL still autolinks; href begins with the URL
                // Parenthesised bare URL: the wrapping `)` is trailing text, not href.
                assert!(h.contains(&format!("href=\"{}\"", url)));
                assert!(h.contains("</a>)"));
                let balanced = "https://en.wikipedia.org/wiki/Foo_(bar)";
                let hb = render_description_markdown(&format!("see {} end", balanced));
                assert!(hb.contains(&format!("href=\"{}\"", balanced)));
            } else {
                let h = render_description_markdown(&format!("see {}{} end", url, punct));
                assert!(h.contains(&format!("href=\"{}\"", url)));
                if !punct.is_empty() { assert!(h.contains(&format!("</a>{}", punct))); }
            }
            // not at a boundary -> not linked
            let h2 = render_description_markdown(&format!("x{}", url));
            assert!(!h2.contains(&format!("href=\"{}\"", url)));
            // angle autolink
            let h3 = render_description_markdown(&format!("<{}>", url));
            assert!(h3.contains(&format!("href=\"{}\"", url)));
            // DText markers (case-insensitive) vs plain text
            let markers = ["[b]", "[/quote]", "[CODE]", "[spoiler]", "[tn]", "[/s]"];
            let text = format!("a{}b", markers[marker_idx]);
            assert!(contains_dtext_markers(&text));
            let plain = words.join(" ");
            assert!(!contains_dtext_markers(&plain));
            // unterminated fence / nested block constructs never panic and stay escaped
            let nasty = format!("```\n<em>{}\n\n> > > deep{}\n\n- - - \n\n**unclosed [x]({} ", words[0], words[0], url);
            let nh = render_description_markdown(&nasty);
            assert!(!nh.to_lowercase().contains("<em>"));
        }
    }
}
