//! Danbooru-style search parser + SQL condition builder.
//! Subset of upstream `utils/search_parser/` covering the common metatags;
//! unknown `key:value` tokens fall back to literal tag names, as upstream.

use chrono::{DateTime, NaiveDate, TimeZone, Utc};
use std::collections::HashMap;

#[derive(Debug, Clone, PartialEq)]
pub struct Token {
    pub negated: bool,
    pub key: Option<String>,
    pub value: String,
}

#[derive(Debug, Default, Clone)]
pub struct Parsed {
    pub tags: Vec<Token>,
    pub meta: Vec<Token>,
    /// (sort_base, ascending)
    pub order: Option<(String, bool)>,
}

const COMBINABLE: &[&str] = &[
    "rating",
    "tagcount",
    "gentags",
    "arttags",
    "chartags",
    "copytags",
    "metatags",
    "id",
    "width",
    "height",
    "duration",
    "filesize",
    "date",
    "age",
    "filetype",
    "source",
    "md5",
    "album",
    "pool",
    "album_tree",
    "pool_tree",
    "parent",
    "child",
    "custom_date",
    "custom_age",
    "filename",
    "name",
    "similar_to",
    "similar_to_strict",
];

fn is_known_key(k: &str) -> bool {
    COMBINABLE.contains(&k) || k == "order" || k == "sort"
}

/// Tokenizer mirroring upstream TOKEN_PATTERN `(-?)(?:([a-zA-Z0-9_]+):)?("[^"]*"|[^\s"]+)`.
pub fn tokenize(q: &str) -> Vec<Token> {
    let chars: Vec<char> = q.chars().collect();
    let mut tokens = Vec::new();
    let mut i = 0usize;
    while i < chars.len() {
        while i < chars.len() && chars[i].is_whitespace() {
            i += 1;
        }
        if i >= chars.len() {
            break;
        }
        let mut negated = false;
        if chars[i] == '-' {
            negated = true;
            i += 1;
        }
        // optional key:
        let start = i;
        while i < chars.len() && (chars[i].is_ascii_alphanumeric() || chars[i] == '_') {
            i += 1;
        }
        let mut key: Option<String> = None;
        if i > start && i < chars.len() && chars[i] == ':' && i + 1 < chars.len() {
            let candidate: String = chars[start..i].iter().collect::<String>().to_lowercase();
            if is_known_key(&candidate) {
                key = Some(candidate);
                i += 1; // skip ':'
            } else {
                i = start; // not a metatag; reparse as plain value
            }
        } else {
            i = start;
        }
        // value: quoted or bare
        let value: String = if i < chars.len() && chars[i] == '"' {
            i += 1;
            let vstart = i;
            while i < chars.len() && chars[i] != '"' {
                i += 1;
            }
            let v: String = chars[vstart..i].iter().collect();
            if i < chars.len() {
                i += 1; // closing quote
            }
            v
        } else {
            let vstart = i;
            while i < chars.len() && !chars[i].is_whitespace() {
                i += 1;
            }
            chars[vstart..i].iter().collect()
        };
        if value.is_empty() && key.is_none() {
            continue;
        }
        tokens.push(Token {
            negated,
            key,
            value,
        });
    }
    tokens
}

pub fn parse_order_value(v: &str) -> (String, bool) {
    let lower = v.to_lowercase();
    if let Some(base) = lower.strip_suffix("_asc") {
        (base.to_string(), true)
    } else if let Some(base) = lower.strip_suffix("_desc") {
        (base.to_string(), false)
    } else {
        (lower, false)
    }
}

pub fn parse_query(q: &str) -> Parsed {
    let mut parsed = Parsed::default();
    for tok in tokenize(q) {
        match &tok.key {
            None => parsed.tags.push(Token {
                value: tok.value.to_lowercase(),
                ..tok
            }),
            Some(k) if k == "order" || k == "sort" => {
                if !tok.negated {
                    parsed.order = Some(parse_order_value(&tok.value));
                }
            }
            Some(_) => parsed.meta.push(tok),
        }
    }
    parsed
}

pub fn normalize_rating(s: &str) -> Option<&'static str> {
    match s.trim().to_lowercase().as_str() {
        "s" | "safe" => Some("safe"),
        "q" | "questionable" => Some("questionable"),
        "e" | "explicit" => Some("explicit"),
        _ => None,
    }
}

/// Comma-separated rating filter (upstream parse_rating_filter), deduped.
pub fn parse_rating_filter(s: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for part in s.split(',') {
        if let Some(r) = normalize_rating(part) {
            if !out.iter().any(|x| x == r) {
                out.push(r.to_string());
            }
        }
    }
    out
}

#[derive(Debug, Clone, PartialEq)]
pub enum NumCond {
    Eq(f64),
    Gt(f64),
    Lt(f64),
    Ge(f64),
    Le(f64),
    Between(f64, f64),
    In(Vec<f64>),
}

pub fn parse_num_cond(s: &str) -> Option<NumCond> {
    let s = s.trim();
    if s.contains("..") {
        let (a, b) = s.split_once("..")?;
        return Some(NumCond::Between(
            a.trim().parse().ok()?,
            b.trim().parse().ok()?,
        ));
    }
    if s.contains(',') {
        let mut vals = Vec::new();
        for p in s.split(',') {
            vals.push(p.trim().parse::<f64>().ok()?);
        }
        return Some(NumCond::In(vals));
    }
    type NumCtor = fn(f64) -> NumCond;
    let ops: [(&str, NumCtor); 5] = [
        (">=", NumCond::Ge),
        ("<=", NumCond::Le),
        (">", NumCond::Gt),
        ("<", NumCond::Lt),
        ("=", NumCond::Eq),
    ];
    for (op, ctor) in ops {
        if let Some(rest) = s.strip_prefix(op) {
            return Some(ctor(rest.trim().parse().ok()?));
        }
    }
    s.parse::<f64>().ok().map(NumCond::Eq)
}

impl NumCond {
    pub fn sql(&self, col: &str, binds: &mut Vec<Bind>) -> String {
        match self {
            NumCond::Eq(v) => {
                binds.push(Bind::Float(*v));
                format!("{} = ${}", col, binds.len())
            }
            NumCond::Gt(v) => {
                binds.push(Bind::Float(*v));
                format!("{} > ${}", col, binds.len())
            }
            NumCond::Lt(v) => {
                binds.push(Bind::Float(*v));
                format!("{} < ${}", col, binds.len())
            }
            NumCond::Ge(v) => {
                binds.push(Bind::Float(*v));
                format!("{} >= ${}", col, binds.len())
            }
            NumCond::Le(v) => {
                binds.push(Bind::Float(*v));
                format!("{} <= ${}", col, binds.len())
            }
            NumCond::Between(a, b) => {
                binds.push(Bind::Float(*a));
                let pa = binds.len();
                binds.push(Bind::Float(*b));
                format!("{} BETWEEN ${} AND ${}", col, pa, binds.len())
            }
            NumCond::In(vals) => {
                let start = binds.len() + 1;
                for v in vals {
                    binds.push(Bind::Float(*v));
                }
                let list: Vec<String> = (start..start + vals.len())
                    .map(|i| format!("${}", i))
                    .collect();
                format!("{} IN ({})", col, list.join(", "))
            }
        }
    }
}

#[derive(Debug, Clone)]
pub enum Bind {
    Text(String),
    Int(i64),
    Float(f64),
    TextArray(Vec<String>),
    Ts(DateTime<Utc>),
}

pub fn parse_filesize(s: &str) -> f64 {
    let lower = s.trim().to_lowercase();
    let (num, mul): (&str, f64) = if let Some(x) = lower.strip_suffix("kb") {
        (x, 1024.0)
    } else if let Some(x) = lower.strip_suffix("mb") {
        (x, 1024.0 * 1024.0)
    } else if let Some(x) = lower.strip_suffix("gb") {
        (x, 1024.0 * 1024.0 * 1024.0)
    } else if let Some(x) = lower.strip_suffix('k') {
        (x, 1024.0)
    } else if let Some(x) = lower.strip_suffix('m') {
        (x, 1024.0 * 1024.0)
    } else if let Some(x) = lower.strip_suffix('g') {
        (x, 1024.0 * 1024.0 * 1024.0)
    } else if let Some(x) = lower.strip_suffix('b') {
        (x, 1.0)
    } else {
        (&lower, 1.0)
    };
    num.trim().parse::<f64>().unwrap_or(0.0) * mul
}

fn parse_relative_delta(s: &str) -> Option<chrono::Duration> {
    let lower = s.trim().to_lowercase();
    let split = lower.find(|c: char| !c.is_ascii_digit())?;
    let (n, unit) = lower.split_at(split);
    let n: i64 = n.parse().ok()?;
    match unit {
        "s" | "sec" | "secs" => Some(chrono::Duration::seconds(n)),
        "mi" | "min" | "mins" => Some(chrono::Duration::minutes(n)),
        "h" | "hour" | "hours" => Some(chrono::Duration::hours(n)),
        "d" | "day" | "days" => Some(chrono::Duration::days(n)),
        "w" | "week" | "weeks" => Some(chrono::Duration::weeks(n)),
        "mo" => Some(chrono::Duration::days(n * 30)),
        "y" | "yr" | "yrs" | "year" | "years" => Some(chrono::Duration::days(n * 365)),
        _ => None,
    }
}

fn date_cond_sql(col: &str, value: &str, negated: bool, binds: &mut Vec<Bind>) -> Option<String> {
    let v = value.trim();
    let day_bounds = |date_str: &str| -> Option<(DateTime<Utc>, DateTime<Utc>)> {
        let d = NaiveDate::parse_from_str(date_str, "%Y-%m-%d").ok()?;
        let start = Utc.from_utc_datetime(&d.and_hms_opt(0, 0, 0)?);
        Some((start, start + chrono::Duration::days(1)))
    };
    let wrap = |expr: String| {
        if negated {
            format!("NOT ({})", expr)
        } else {
            expr
        }
    };
    if let Some((a, b)) = v.split_once("..") {
        let (s1, _) = day_bounds(a.trim())?;
        let (_, e2) = day_bounds(b.trim())?;
        binds.push(Bind::Ts(s1));
        let p1 = binds.len();
        binds.push(Bind::Ts(e2));
        return Some(wrap(format!(
            "{} >= ${} AND {} < ${}",
            col,
            p1,
            col,
            binds.len()
        )));
    }
    for (op, is_ge, is_le) in [
        (">=", true, false),
        ("<=", false, true),
        (">", true, false),
        ("<", false, true),
    ] {
        if let Some(rest) = v.strip_prefix(op) {
            if let Some((start, end)) = day_bounds(rest.trim()) {
                let (ts, oper) = if is_ge && op == ">" {
                    (end, ">=")
                } else if is_le && op == "<=" {
                    (end, "<")
                } else if is_ge {
                    (start, ">=")
                } else {
                    (start, "<")
                };
                binds.push(Bind::Ts(ts));
                return Some(wrap(format!("{} {} ${}", col, oper, binds.len())));
            }
            return None;
        }
    }
    let (start, end) = day_bounds(v)?;
    binds.push(Bind::Ts(start));
    let p1 = binds.len();
    binds.push(Bind::Ts(end));
    Some(wrap(format!(
        "{} >= ${} AND {} < ${}",
        col,
        p1,
        col,
        binds.len()
    )))
}

fn escape_like(s: &str) -> String {
    s.replace('\\', "\\\\")
        .replace('%', "\\%")
        .replace('_', "\\_")
}

/// Resolve a tag alias to its target name (single hop, as stored).
#[allow(dead_code)] // kept for callers outside the batched search path
pub async fn resolve_alias(pool: &sqlx::PgPool, name: &str) -> String {
    let row: Option<(String,)> = sqlx::query_as(
        "SELECT t.name FROM blombooru_tag_aliases a JOIN blombooru_tags t ON t.id = a.target_tag_id WHERE a.alias_name = $1",
    )
    .bind(name)
    .fetch_optional(pool)
    .await
    .ok()
    .flatten();
    row.map(|(n,)| n).unwrap_or_else(|| name.to_string())
}

/// Batch form of [`resolve_alias`]: resolve every name in one query and
/// return a map where unaliased names map to themselves. Matching is exact
/// on `alias_name`, identical to the single-name form (callers pass the
/// already-lowercased tag values).
pub async fn resolve_aliases(pool: &sqlx::PgPool, names: &[String]) -> HashMap<String, String> {
    let mut map: HashMap<String, String> =
        names.iter().map(|n| (n.clone(), n.clone())).collect();
    if names.is_empty() {
        return map;
    }
    let wanted: Vec<String> = names.to_vec();
    let rows: Vec<(String, String)> = sqlx::query_as(
        "SELECT a.alias_name, t.name FROM blombooru_tag_aliases a \
         JOIN blombooru_tags t ON t.id = a.target_tag_id \
         WHERE a.alias_name = ANY($1)",
    )
    .bind(&wanted)
    .fetch_all(pool)
    .await
    .unwrap_or_default();
    for (alias, target) in rows {
        map.insert(alias, target);
    }
    map
}

/// Enum-typed rating filter with inline, canonical rating literals. Values
/// come from [`normalize_rating`] (a closed set), so inlining is safe and the
/// `ratingenum` column keeps its index instead of being cast to text.
pub fn rating_enum_clause(col: &str, values: &[String], negated: bool) -> Option<String> {
    let mut vals: Vec<&str> = Vec::new();
    for v in values {
        if let Some(r) = normalize_rating(v) {
            if !vals.contains(&r) {
                vals.push(r);
            }
        }
    }
    if vals.is_empty() {
        return None;
    }
    let list = vals
        .iter()
        .map(|v| format!("'{}'", v))
        .collect::<Vec<_>>()
        .join(", ");
    Some(if negated {
        format!("{} NOT IN ({})", col, list)
    } else {
        format!("{} IN ({})", col, list)
    })
}

/// Build a WHERE fragment (without the WHERE keyword) from parsed search +
/// optional sidebar rating list. Returns ("", vec![]) when unconstrained.
pub async fn build_where(
    pool: &sqlx::PgPool,
    parsed: &Parsed,
    sidebar_ratings: Option<Vec<String>>,
) -> (String, Vec<Bind>) {
    let mut binds: Vec<Bind> = Vec::new();
    let mut parts: Vec<String> = Vec::new();

    let has_rating_meta = parsed
        .meta
        .iter()
        .any(|t| t.key.as_deref() == Some("rating"));
    if let Some(ratings) = sidebar_ratings {
        if !ratings.is_empty() && !has_rating_meta {
            if let Some(clause) = rating_enum_clause("m.rating", &ratings, false) {
                parts.push(clause);
            }
        }
    }

    // Resolve every tag alias in one query instead of one round-trip per
    // token, then build the EXISTS fragments from the map.
    let tag_names: Vec<String> = parsed.tags.iter().map(|t| t.value.clone()).collect();
    let alias_map = resolve_aliases(pool, &tag_names).await;
    for tok in &parsed.tags {
        let name = alias_map
            .get(&tok.value)
            .cloned()
            .unwrap_or_else(|| tok.value.clone());
        binds.push(Bind::Text(name));
        let p = binds.len();
        let exists = format!(
            "EXISTS (SELECT 1 FROM blombooru_media_tags mt JOIN blombooru_tags t ON t.id = mt.tag_id WHERE mt.media_id = m.id AND t.name = ${})",
            p
        );
        parts.push(if tok.negated {
            format!("NOT ({})", exists)
        } else {
            exists
        });
    }

    for tok in &parsed.meta {
        let key = tok.key.as_deref().unwrap_or("");
        let val = tok.value.trim();
        let neg = tok.negated;
        match key {
            "rating" => {
                let list = parse_rating_filter(val);
                if let Some(clause) = rating_enum_clause("m.rating", &list, neg) {
                    parts.push(clause);
                }
            }
            "filetype" => {
                let mut ors: Vec<String> = Vec::new();
                let mut local: Vec<Bind> = Vec::new();
                for v in val.split(',') {
                    let v = v.trim().to_lowercase();
                    let cond = match v.as_str() {
                        "jpg" | "jpeg" => "image/jpeg",
                        "png" => "image/png",
                        "webp" => "image/webp",
                        "gif" => "image/gif",
                        "mp4" => "video/mp4",
                        "webm" => "video/webm",
                        "mov" => "video/quicktime",
                        "image" => "image/%",
                        "video" => "video/%",
                        other => other,
                    };
                    if v == "gif" {
                        ors.push("m.file_type::text = 'gif'".to_string());
                    } else if cond.ends_with('%') {
                        local.push(Bind::Text(cond.to_string()));
                        ors.push(format!("m.mime_type LIKE ${}", binds.len() + local.len()));
                    } else if cond.contains('/') {
                        local.push(Bind::Text(cond.to_string()));
                        ors.push(format!("m.mime_type = ${}", binds.len() + local.len()));
                    } else {
                        let p = binds.len() + local.len() + 1;
                        local.push(Bind::Text(cond.to_string()));
                        ors.push(format!(
                            "(m.file_type::text = ${0} OR lower(m.filename) LIKE '%.' || ${0})",
                            p
                        ));
                    }
                }
                if !ors.is_empty() {
                    let joined = ors.join(" OR ");
                    let expr = format!("({})", joined);
                    parts.push(if neg { format!("NOT {}", expr) } else { expr });
                    binds.extend(local);
                }
            }
            "id" => {
                if let Some(cond) = parse_num_cond(val) {
                    let expr = cond.sql("m.id", &mut binds);
                    parts.push(if neg { format!("NOT ({})", expr) } else { expr });
                }
            }
            "width" | "height" | "duration" => {
                let col = match key {
                    "width" => "m.width",
                    "height" => "m.height",
                    _ => "m.duration",
                };
                if let Some(cond) = parse_num_cond(val) {
                    let expr = cond.sql(col, &mut binds);
                    parts.push(if neg { format!("NOT ({})", expr) } else { expr });
                }
            }
            "filesize" => {
                let transformed = transform_filesize_cond(val);
                if let Some(cond) = transformed {
                    let expr = cond.sql("m.file_size", &mut binds);
                    parts.push(if neg { format!("NOT ({})", expr) } else { expr });
                }
            }
            "md5" => {
                binds.push(Bind::Text(val.to_lowercase()));
                let p = binds.len();
                parts.push(if neg {
                    format!("m.hash <> ${}", p)
                } else {
                    format!("m.hash = ${}", p)
                });
            }
            "filename" | "name" => {
                binds.push(Bind::Text(format!(
                    "%{}%",
                    escape_like(&val.to_lowercase())
                )));
                let p = binds.len();
                parts.push(if neg {
                    format!("m.filename NOT ILIKE ${} ESCAPE '\\'", p)
                } else {
                    format!("m.filename ILIKE ${} ESCAPE '\\'", p)
                });
            }
            "source" => {
                binds.push(Bind::Text(format!("%{}%", escape_like(val))));
                let p = binds.len();
                parts.push(if neg {
                    format!("m.source IS NULL OR m.source NOT ILIKE ${} ESCAPE '\\'", p)
                } else {
                    format!("m.source ILIKE ${} ESCAPE '\\'", p)
                });
            }
            "parent" => {
                if val.eq_ignore_ascii_case("none") {
                    parts.push(if neg {
                        "m.parent_id IS NOT NULL".into()
                    } else {
                        "m.parent_id IS NULL".into()
                    });
                } else if let Ok(id) = val.parse::<i64>() {
                    binds.push(Bind::Int(id));
                    let p = binds.len();
                    parts.push(if neg {
                        format!("m.parent_id IS DISTINCT FROM ${}", p)
                    } else {
                        format!("m.parent_id = ${}", p)
                    });
                }
            }
            "child" => {
                if val.eq_ignore_ascii_case("none") {
                    parts.push(if neg {
                        "m.parent_id IS NOT NULL".into()
                    } else {
                        "m.parent_id IS NULL".into()
                    });
                } else {
                    parts.push(if neg {
                        "m.parent_id IS NULL".into()
                    } else {
                        "m.parent_id IS NOT NULL".into()
                    });
                }
            }
            "album" | "pool" | "album_tree" | "pool_tree" => {
                // Resolve the value to integer album ids first: a canonical
                // numeric id matches `album_id::text`, and names match
                // case-insensitively, exactly like the old
                // `am.album_id::text = $1 OR lower(a.name) = lower($1)`.
                let mut album_ids: Vec<i32> = Vec::new();
                if let Ok(numeric) = val.parse::<i32>() {
                    if numeric.to_string() == val {
                        album_ids.push(numeric);
                    }
                }
                let named: Vec<(i32,)> =
                    sqlx::query_as("SELECT id FROM blombooru_albums WHERE lower(name) = lower($1)")
                        .bind(val)
                        .fetch_all(pool)
                        .await
                        .unwrap_or_default();
                album_ids.extend(named.into_iter().map(|(id,)| id));
                album_ids.sort_unstable();
                album_ids.dedup();
                let exists = if album_ids.is_empty() {
                    "FALSE".to_string()
                } else {
                    let list = album_ids
                        .iter()
                        .map(|id| id.to_string())
                        .collect::<Vec<_>>()
                        .join(", ");
                    format!(
                        "EXISTS (SELECT 1 FROM blombooru_album_media am WHERE am.media_id = m.id AND am.album_id IN ({}))",
                        list
                    )
                };
                parts.push(if neg {
                    format!("NOT ({})", exists)
                } else {
                    exists
                });
            }
            "date" | "custom_date" => {
                let col = if key == "date" {
                    "m.uploaded_at"
                } else {
                    "m.custom_date"
                };
                if let Some(expr) = date_cond_sql(col, val, neg, &mut binds) {
                    parts.push(expr);
                }
            }
            "age" | "custom_age" => {
                if let Some(delta) = parse_relative_delta(val) {
                    let col = if key == "age" {
                        "m.uploaded_at"
                    } else {
                        "m.custom_date"
                    };
                    binds.push(Bind::Ts(Utc::now() - delta));
                    let p = binds.len();
                    parts.push(if neg {
                        format!("{} < ${}", col, p)
                    } else {
                        format!("{} >= ${}", col, p)
                    });
                }
            }
            "tagcount" | "gentags" | "arttags" | "chartags" | "copytags" | "metatags" => {
                let cat = match key {
                    "gentags" => Some("general"),
                    "arttags" => Some("artist"),
                    "chartags" => Some("character"),
                    "copytags" => Some("copyright"),
                    "metatags" => Some("meta"),
                    _ => None,
                };
                if let Some(cond) = parse_num_cond(val) {
                    let sub = match cat {
                        Some(c) => format!("(SELECT COUNT(*) FROM blombooru_media_tags mt JOIN blombooru_tags t ON t.id = mt.tag_id WHERE mt.media_id = m.id AND t.category = '{}')", c),
                        None => "(SELECT COUNT(*) FROM blombooru_media_tags mt WHERE mt.media_id = m.id)".to_string(),
                    };
                    let expr = cond.sql(&sub, &mut binds);
                    parts.push(if neg { format!("NOT ({})", expr) } else { expr });
                }
            }
            // similar_to / similar_to_strict handled in P3; ignore for now.
            _ => {}
        }
    }

    (parts.join(" AND "), binds)
}

fn transform_filesize_cond(val: &str) -> Option<NumCond> {
    // Re-run numeric parsing on the byte-converted scalar(s).
    let convert = |s: &str| {
        let t = s.trim();
        for op in [">=", "<=", ">", "<", "="] {
            if let Some(rest) = t.strip_prefix(op) {
                return Some(format!("{}{}", op, parse_filesize(rest) as i64));
            }
        }
        if let Some((a, b)) = t.split_once("..") {
            return Some(format!(
                "{}..{}",
                parse_filesize(a) as i64,
                parse_filesize(b) as i64
            ));
        }
        Some(format!("{}", parse_filesize(t) as i64))
    };
    parse_num_cond(&convert(val)?)
}

/// ORDER BY fragment (without the ORDER BY keywords) for media queries.
pub fn media_order_clause(sort_base: &str, ascending: bool, seed: Option<&str>) -> String {
    let dir = if ascending { "ASC" } else { "DESC" };
    match sort_base {
        "random" => {
            let seed = seed
                .filter(|s| !s.is_empty() && s.chars().all(|c| c.is_ascii_digit()) && s.len() <= 32)
                .unwrap_or("0");
            format!("md5(m.id::text || '{}')", seed.replace('\'', ""))
        }
        "tag_count" | "tagcount" => format!(
            "(SELECT COUNT(*) FROM blombooru_media_tags mt WHERE mt.media_id = m.id) {}, m.id {}",
            dir, dir
        ),
        "filename" => format!("m.filename {}, m.id {}", dir, dir),
        "file_size" | "filesize" => format!("m.file_size {}, m.id {}", dir, dir),
        "file_type" | "filetype" => format!("m.file_type::text {}, m.id {}", dir, dir),
        "custom_date" => format!("m.custom_date {}, m.id {}", dir, dir),
        "id" => format!("m.id {}", dir),
        _ => format!("m.uploaded_at {}, m.id {}", dir, dir),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    #[test]
    fn tokenize_basic_and_quoted() {
        let t = tokenize("rating:safe -foo \"bar baz\" -rating:e");
        assert_eq!(t.len(), 4);
        assert_eq!(t[0].key.as_deref(), Some("rating"));
        assert!(!t[0].negated);
        assert_eq!(t[1].value, "foo");
        assert!(t[1].negated);
        assert_eq!(t[2].value, "bar baz");
        assert_eq!(t[3].key.as_deref(), Some("rating"));
        assert!(t[3].negated);
    }

    #[test]
    fn unknown_key_is_literal_tag() {
        let p = parse_query("unknownkey:value");
        assert_eq!(p.tags.len(), 1);
        assert_eq!(p.tags[0].value, "unknownkey:value");
    }

    #[test]
    fn order_parsing() {
        assert_eq!(parse_order_value("id_desc"), ("id".into(), false));
        assert_eq!(
            parse_order_value("uploaded_at_asc"),
            ("uploaded_at".into(), true)
        );
        let p = parse_query("order:filename_asc");
        assert_eq!(p.order, Some(("filename".into(), true)));
    }

    #[test]
    fn num_conds() {
        assert_eq!(parse_num_cond(">100"), Some(NumCond::Gt(100.0)));
        assert_eq!(parse_num_cond("10..20"), Some(NumCond::Between(10.0, 20.0)));
        assert_eq!(
            parse_num_cond("1,2,3"),
            Some(NumCond::In(vec![1.0, 2.0, 3.0]))
        );
        assert_eq!(parse_filesize("1kb"), 1024.0);
        assert_eq!(parse_filesize("2mb"), 2.0 * 1024.0 * 1024.0);
    }

    #[test]
    fn rating_filter() {
        assert_eq!(parse_rating_filter("s,q"), vec!["safe", "questionable"]);
        assert_eq!(parse_rating_filter("safe"), vec!["safe"]);
        assert!(parse_rating_filter("bogus").is_empty());
    }

    // ---- Property tests (historical invariants) ----

    fn from_alphabet(alphabet: &[char], idxs: Vec<usize>) -> String {
        idxs.into_iter()
            .map(|i| alphabet[i % alphabet.len()])
            .collect()
    }

    fn expected_relative_days(unit: &str) -> Option<i64> {
        // (multiplier per unit count, via chrono::Duration equality below)
        match unit {
            "s" | "sec" | "secs" => Some(1),
            "mi" | "min" | "mins" => Some(60),
            "h" | "hour" | "hours" => Some(3600),
            "d" | "day" | "days" => Some(86400),
            "w" | "week" | "weeks" => Some(604800),
            "mo" => Some(30 * 86400),
            "y" | "yr" | "yrs" | "year" | "years" => Some(365 * 86400),
            _ => None,
        }
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(48))]

        /// Tokenizer/parser never panic on arbitrary Unicode input, and
        /// parse_query routing is consistent with the tokens: plain tokens
        /// land (lowercased) in tags, known-key tokens in meta, order/sort
        /// goes to `order` (last non-negated wins).
        #[test]
        fn prop_tokenize_never_panics_and_routes(
            chars in prop::collection::vec(any::<char>(), 0..64),
        ) {
            let input: String = chars.into_iter().collect();
            let toks = tokenize(&input);
            let parsed = parse_query(&input);
            // No token is ever an empty bare value without a key.
            for t in &toks {
                assert!(!(t.value.is_empty() && t.key.is_none()));
            }
            let expect_tags: Vec<Token> = toks.iter()
                .filter(|t| t.key.is_none())
                .map(|t| Token { value: t.value.to_lowercase(), ..t.clone() })
                .collect();
            assert_eq!(parsed.tags, expect_tags);
            let expect_meta: Vec<Token> = toks.iter()
                .filter(|t| matches!(&t.key, Some(k) if k != "order" && k != "sort"))
                .cloned()
                .collect();
            assert_eq!(parsed.meta, expect_meta);
            let mut expect_order = None;
            for t in &toks {
                if matches!(t.key.as_deref(), Some("order") | Some("sort")) && !t.negated {
                    expect_order = Some(parse_order_value(&t.value));
                }
            }
            assert_eq!(parsed.order, expect_order);
            for t in &parsed.meta {
                assert!(is_known_key(t.key.as_ref().unwrap()));
            }
        }

        /// Empty and whitespace-only queries tokenize to nothing.
        #[test]
        fn prop_empty_and_whitespace_queries(
            ws in prop::collection::vec(prop_oneof![Just(' '), Just('\t'), Just('\n'), Just('\r')], 0..16),
        ) {
            let s: String = ws.into_iter().collect();
            assert!(tokenize(&s).is_empty());
            assert!(tokenize("").is_empty());
        }

        /// Bare-token roundtrip: values without whitespace/quotes/colons
        /// (and not starting with '-') tokenize to exactly one plain tag,
        /// negated when prefixed with '-'.
        #[test]
        fn prop_bare_token_roundtrip(
            idxs in prop::collection::vec(0..12usize, 1..20),
            negated in any::<bool>(),
        ) {
            let alphabet = ['a', 'B', 'z', '0', '_', '.', '/', '-', 'é', '漢', 'x', '9'];
            let value = from_alphabet(&alphabet, idxs);
            // Rebuild ensuring the first char is not '-' (negation marker);
            // internal/trailing '-' are literal bare-content.
            let mut value = value.chars().collect::<Vec<_>>();
            if value[0] == '-' {
                value[0] = 'a';
            }
            let value: String = value.into_iter().collect();
            let input = if negated { format!("-{value}") } else { value.clone() };
            let toks = tokenize(&input);
            assert_eq!(toks.len(), 1);
            assert_eq!(toks[0].value, value);
            assert_eq!(toks[0].negated, negated);
            assert_eq!(toks[0].key, None);
        }

        /// Multiple leading dashes: only the first is negation; the rest
        /// are literal value content.
        #[test]
        fn prop_leading_dashes(
            dashes in 1..6usize,
            idxs in prop::collection::vec(0..8usize, 1..12),
        ) {
            let alphabet = ['a', 'b', '1', '_', '.', 'é', 'z', 'Q'];
            let value = from_alphabet(&alphabet, idxs);
            let input = format!("{}{value}", "-".repeat(dashes));
            let toks = tokenize(&input);
            assert_eq!(toks.len(), 1);
            assert!(toks[0].negated);
            assert_eq!(toks[0].value, format!("{}{value}", "-".repeat(dashes - 1)));
        }

        /// Quoted-token roundtrip: quoted content (spaces, colons, dashes,
        /// unicode — anything but '"') is one token with that exact value;
        /// an empty quoted token with no key is dropped, with a key kept.
        #[test]
        fn prop_quoted_token_roundtrip(
            idxs in prop::collection::vec(0..14usize, 0..24),
            negated in any::<bool>(),
            keyed in any::<bool>(),
        ) {
            let alphabet = ['a', ' ', ':', '-', '_', '.', 'é', '漢', '0', '?', '/', '%', 'B', '\t'];
            let value = from_alphabet(&alphabet, idxs);
            let neg = if negated { "-" } else { "" };
            let input = if keyed {
                format!("{neg}rating:\"{value}\"")
            } else {
                format!("{neg}\"{value}\"")
            };
            let toks = tokenize(&input);
            if keyed {
                assert_eq!(toks.len(), 1);
                assert_eq!(toks[0].key.as_deref(), Some("rating"));
                assert_eq!(toks[0].value, value);
                assert_eq!(toks[0].negated, negated);
            } else if value.is_empty() {
                assert!(toks.is_empty());
            } else {
                assert_eq!(toks.len(), 1);
                assert_eq!(toks[0].value, value);
                assert_eq!(toks[0].negated, negated);
                assert_eq!(toks[0].key, None);
            }
            // Unterminated quote consumes to end of input as the value.
            if !value.is_empty() && !value.contains('"') {
                let open = format!("\"{value}");
                let toks2 = tokenize(&open);
                assert_eq!(toks2.len(), 1);
                assert_eq!(toks2[0].value, value);
            }
        }

        /// Every known metatag key is recognised (case-insensitively, stored
        /// lowercased); unknown `key:value` tokens stay literal tags.
        #[test]
        fn prop_known_vs_unknown_keys(
            key_idx in 0..40usize,
            upper in any::<bool>(),
            unknown_idxs in prop::collection::vec(0..26usize, 1..10),
        ) {
            let mut known: Vec<&str> = COMBINABLE.to_vec();
            known.push("order");
            known.push("sort");
            let key = known[key_idx % known.len()];
            let shown = if upper { key.to_uppercase() } else { key.to_string() };
            let toks = tokenize(&format!("{shown}:somevalue"));
            assert_eq!(toks.len(), 1);
            assert_eq!(toks[0].key.as_deref(), Some(key));
            assert_eq!(toks[0].value, "somevalue");

            let alphabet: Vec<char> = ('a'..='z').collect();
            let mut unknown = from_alphabet(&alphabet, unknown_idxs);
            if is_known_key(&unknown) {
                unknown.push('q');
            }
            prop_assume!(!is_known_key(&unknown));
            let toks = tokenize(&format!("{unknown}:somevalue"));
            assert_eq!(toks.len(), 1);
            assert_eq!(toks[0].key, None);
            assert_eq!(toks[0].value, format!("{unknown}:somevalue"));
            let parsed = parse_query(&format!("{unknown}:somevalue"));
            assert_eq!(parsed.tags.len(), 1);
            assert_eq!(parsed.tags[0].value, format!("{unknown}:somevalue").to_lowercase());
            assert!(parsed.meta.is_empty());
        }

        /// A known-key candidate with non-ASCII prefix is not a metatag:
        /// the whole `key:value` is a literal bare token.
        #[test]
        fn prop_non_ascii_key_is_literal(
            suffix in "[a-z]{1,8}",
        ) {
            let toks = tokenize(&format!("café_{suffix}:v1"));
            assert_eq!(toks.len(), 1);
            assert_eq!(toks[0].key, None);
            assert_eq!(toks[0].value, format!("café_{suffix}:v1"));
        }

        /// Rating normalization: aliases (any case, padded) map to the
        /// canonical word; anything else is None. Filter dedupes keeping
        /// first-occurrence order.
        #[test]
        fn prop_rating_normalization_and_dedupe(
            picks in prop::collection::vec(0..10usize, 0..16),
            upper in any::<bool>(),
        ) {
            let aliases = ["s", "safe", "q", "questionable", "e", "explicit", "bogus", "x", "", "SAFE"];
            let canon = |a: &str| match a.trim().to_lowercase().as_str() {
                "s" | "safe" => Some("safe"),
                "q" | "questionable" => Some("questionable"),
                "e" | "explicit" => Some("explicit"),
                _ => None,
            };
            let mut parts: Vec<String> = Vec::new();
            let mut expected: Vec<String> = Vec::new();
            for p in picks {
                let mut a = aliases[p % aliases.len()].to_string();
                if upper {
                    a = a.to_uppercase();
                }
                if p % 3 == 0 {
                    a = format!(" {a} ");
                }
                parts.push(a.clone());
                if let Some(c) = canon(aliases[p % aliases.len()]) {
                    if !expected.iter().any(|x| x == c) {
                        expected.push(c.to_string());
                    }
                }
            }
            for e in &expected {
                assert!(matches!(e.as_str(), "safe" | "questionable" | "explicit"));
            }
            assert_eq!(parse_rating_filter(&parts.join(",")), expected);
            // Every alias alone normalizes as expected.
            for a in aliases {
                assert_eq!(normalize_rating(a).map(str::to_string), canon(a).map(str::to_string));
                assert_eq!(
                    normalize_rating(&a.to_uppercase()).map(str::to_string),
                    canon(a).map(str::to_string)
                );
            }
        }

        /// Numeric conditions: operators, between, in-lists, bare equality;
        /// malformed inputs are None. SQL fragments number binds
        /// sequentially from any pre-existing bind count.
        #[test]
        fn prop_num_cond_parsing_and_sql(
            n1 in -1_000_000..1_000_000i64,
            n2 in -1_000_000..1_000_000i64,
            n3 in -1_000_000..1_000_000i64,
            op_idx in 0..6usize,
            pre_binds in 0..4usize,
        ) {
            let a = n1 as f64;
            let b = (n2 as f64) + 0.5;
            let ops = ["", "=", ">", "<", ">=", "<="];
            let op = ops[op_idx % ops.len()];
            let cond = parse_num_cond(&format!("{op}{a}")).expect("valid numeric cond");
            let expect_kind = match op {
                ">" => NumCond::Gt(a),
                "<" => NumCond::Lt(a),
                ">=" => NumCond::Ge(a),
                "<=" => NumCond::Le(a),
                _ => NumCond::Eq(a),
            };
            assert_eq!(cond, expect_kind);

            assert_eq!(parse_num_cond(&format!("{a}..{b}")), Some(NumCond::Between(a, b)));
            assert_eq!(
                parse_num_cond(&format!("{a},{},{}", n3, b)),
                Some(NumCond::In(vec![a, n3 as f64, b]))
            );
            assert_eq!(parse_num_cond(&format!(">{a}x")), None);
            assert_eq!(parse_num_cond("abc"), None);
            assert_eq!(parse_num_cond(">="), None);
            assert_eq!(parse_num_cond("1.."), None);
            assert_eq!(parse_num_cond("..2"), None);
            assert_eq!(parse_num_cond("1..2..3"), None);
            assert_eq!(parse_num_cond(","), None);

            // SQL fragments + sequential bind numbering after pre_binds.
            let mut binds: Vec<Bind> = (0..pre_binds).map(|_| Bind::Int(0)).collect();
            let p = pre_binds + 1;
            assert_eq!(cond.sql("m.id", &mut binds), format!("m.id {} ${p}", match op { ">" => ">", "<" => "<", ">=" => ">=", "<=" => "<=", _ => "=" }));
            assert_eq!(binds.len(), pre_binds + 1);

            let mut binds2: Vec<Bind> = (0..pre_binds).map(|_| Bind::Int(0)).collect();
            assert_eq!(
                NumCond::Between(a, b).sql("c", &mut binds2),
                format!("c BETWEEN ${p} AND ${}", p + 1)
            );
            assert_eq!(binds2.len(), pre_binds + 2);

            let mut binds3: Vec<Bind> = (0..pre_binds).map(|_| Bind::Int(0)).collect();
            assert_eq!(
                NumCond::In(vec![a, b, 3.0]).sql("c", &mut binds3),
                format!("c IN (${p}, ${}, ${})", p + 1, p + 2)
            );
            assert_eq!(binds3.len(), pre_binds + 3);
        }

        /// Filesize parsing: numeric part times the unit multiplier
        /// (case-insensitive, suffix optional); garbage yields 0.0.
        #[test]
        fn prop_filesize_parsing(
            n in 0..10_000i64,
            unit_idx in 0..12usize,
            frac in any::<bool>(),
        ) {
            let units: [(&str, f64); 12] = [
                ("", 1.0), ("b", 1.0), ("k", 1024.0), ("kb", 1024.0),
                ("m", 1048576.0), ("mb", 1048576.0),
                ("g", 1073741824.0), ("gb", 1073741824.0),
                ("KB", 1024.0), ("Mb", 1048576.0), ("GB", 1073741824.0), ("B", 1.0),
            ];
            let (suffix, mul) = units[unit_idx % units.len()];
            let (text, value) = if frac {
                (format!("{}.5{suffix}", n), (n as f64 + 0.5) * mul)
            } else {
                (format!("{n}{suffix}"), n as f64 * mul)
            };
            assert_eq!(parse_filesize(&text), value);
            assert_eq!(parse_filesize(&format!(" {text} ")), value);
            assert_eq!(parse_filesize("garbage"), 0.0);
            assert_eq!(parse_filesize(""), 0.0);

            // transform_filesize_cond applies the same conversion inside
            // operator / range syntax (garbage numbers become 0, as upstream).
            assert_eq!(
                transform_filesize_cond(&format!(">={n}kb")),
                Some(NumCond::Ge(n as f64 * 1024.0))
            );
            assert_eq!(
                transform_filesize_cond(&format!("{n}kb..{}kb", n + 1)),
                Some(NumCond::Between(n as f64 * 1024.0, (n + 1) as f64 * 1024.0))
            );
            assert_eq!(transform_filesize_cond(">=garbage"), Some(NumCond::Ge(0.0)));
            assert_eq!(transform_filesize_cond("garbage"), Some(NumCond::Eq(0.0)));
        }

        /// Relative-delta parsing for age: all documented units, uppercase
        /// accepted; decimals/negatives/unknown units are None.
        #[test]
        fn prop_relative_delta_parsing(
            n in 0..1000i64,
            unit_idx in 0..24usize,
            upper in any::<bool>(),
        ) {
            let units = [
                "s", "sec", "secs", "mi", "min", "mins", "h", "hour", "hours",
                "d", "day", "days", "w", "week", "weeks", "mo",
                "y", "yr", "yrs", "year", "years",
                "x", "minx", "fortnight",
            ];
            let unit = units[unit_idx % units.len()];
            let shown = if upper { unit.to_uppercase() } else { unit.to_string() };
            let got = parse_relative_delta(&format!("{n}{shown}"));
            match expected_relative_days(unit) {
                Some(secs) => assert_eq!(
                    got,
                    Some(chrono::Duration::seconds(n * secs))
                ),
                None => assert_eq!(got, None),
            }
            assert_eq!(parse_relative_delta(&format!("{n}.5d")), None);
            assert_eq!(parse_relative_delta(&format!("-{n}d")), None);
            assert_eq!(parse_relative_delta("d"), None);
            assert_eq!(parse_relative_delta(""), None);
        }

        /// Date conditions: day-range fragments, operator semantics
        /// (>/>=/</<= against day bounds), negation wrapping, and invalid
        /// dates producing None without consuming binds.
        #[test]
        fn prop_date_cond_sql(
            y1 in 1970..2100i32,
            m1 in 1..=12u32,
            d1 in 1..=28u32,
            y2 in 1970..2100i32,
            m2 in 1..=12u32,
            d2 in 1..=28u32,
            negated in any::<bool>(),
            bad_month in 13..20u32,
        ) {
            let day = |y: i32, m: u32, d: u32| {
                let date = NaiveDate::from_ymd_opt(y, m, d).unwrap();
                Utc.from_utc_datetime(&date.and_hms_opt(0, 0, 0).unwrap())
            };
            let s1 = format!("{y1:04}-{m1:02}-{d1:02}");
            let s2 = format!("{y2:04}-{m2:02}-{d2:02}");
            let wrap = |e: String| if negated { format!("NOT ({e})") } else { e };

            let mut binds = Vec::new();
            assert_eq!(
                date_cond_sql("m.uploaded_at", &s1, negated, &mut binds),
                Some(wrap("m.uploaded_at >= $1 AND m.uploaded_at < $2".to_string()))
            );
            assert_eq!(binds.len(), 2);

            let mut binds = Vec::new();
            assert!(
                date_cond_sql("m.uploaded_at", &format!("{s1}..{s2}"), negated, &mut binds).is_some()
            );
            assert_eq!(binds.len(), 2);

            // Operator semantics against [start, end) day bounds.
            let start = day(y1, m1, d1);
            let end = start + chrono::Duration::days(1);
            for (optext, oper, ts) in [
                (">=", ">=", start),
                (">", ">=", end),
                ("<=", "<", end),
                ("<", "<", start),
            ] {
                let mut binds = Vec::new();
                let expect = Some(wrap(format!("m.uploaded_at {oper} $1")));
                assert_eq!(
                    date_cond_sql("m.uploaded_at", &format!("{optext}{s1}"), negated, &mut binds),
                    expect
                );
                assert_eq!(binds.len(), 1);
                match &binds[0] {
                    Bind::Ts(got) => assert_eq!(*got, ts),
                    other => panic!("expected Ts bind, got {other:?}"),
                }
            }

            // Invalid dates: None and no binds consumed.
            let mut binds = Vec::new();
            assert_eq!(
                date_cond_sql("m.uploaded_at", &format!("{y1:04}-{bad_month:02}-{d1:02}"), negated, &mut binds),
                None
            );
            assert!(binds.is_empty());
            let mut binds = Vec::new();
            assert_eq!(date_cond_sql("m.uploaded_at", "not-a-date", negated, &mut binds), None);
            assert!(binds.is_empty());
        }

        /// Order parsing: `_asc`/`_desc` suffixes (any case) set direction,
        /// bare values default to descending, and parse_query keeps the
        /// last non-negated order/sort token.
        #[test]
        fn prop_order_parsing(
            base_idx in 0..8usize,
            dir_idx in 0..5usize,
        ) {
            let bases = ["id", "uploaded_at", "filename", "file_size", "tagcount", "random", "custom_date", "file_type"];
            let base = bases[base_idx % bases.len()];
            let (suffix, asc) = match dir_idx % 5 {
                0 => ("", false),
                1 => ("_asc", true),
                2 => ("_desc", false),
                3 => ("_ASC", true),
                _ => ("_DESC", false),
            };
            assert_eq!(parse_order_value(&format!("{base}{suffix}")), (base.to_string(), asc));
            let key = if base_idx % 2 == 0 { "order" } else { "sort" };
            assert_eq!(parse_query(&format!("{key}:{base}{suffix}")).order, Some((base.to_string(), asc)));
            // Negated order is ignored; the last active one wins.
            let p = parse_query(&format!("-{key}:{base}{suffix} {key}:id_asc"));
            assert_eq!(p.order, Some(("id".to_string(), true)));
            let p = parse_query(&format!("{key}:id_asc -{key}:{base}{suffix}"));
            assert_eq!(p.order, Some(("id".to_string(), true)));
        }

        /// media_order_clause: known bases render their fragment, unknown
        /// bases fall back to uploaded_at; `random` sanitizes the seed to
        /// digits-only (quotes can never break out of the literal).
        #[test]
        fn prop_media_order_clause(
            base_idx in 0..10usize,
            ascending in any::<bool>(),
            seed_chars in prop::collection::vec(any::<char>(), 0..40),
        ) {
            let bases = ["random", "tag_count", "tagcount", "filename", "file_size", "filesize", "file_type", "filetype", "custom_date", "id"];
            let base = bases[base_idx % bases.len()];
            let seed: String = seed_chars.into_iter().collect();
            let dir = if ascending { "ASC" } else { "DESC" };
            let got = media_order_clause(base, ascending, Some(&seed));
            let expect = match base {
                "random" => {
                    let s = if !seed.is_empty() && seed.chars().all(|c| c.is_ascii_digit()) && seed.len() <= 32 {
                        seed.as_str()
                    } else {
                        "0"
                    };
                    format!("md5(m.id::text || '{}')", s.replace('\'', ""))
                }
                "tag_count" | "tagcount" =>
                    format!("(SELECT COUNT(*) FROM blombooru_media_tags mt WHERE mt.media_id = m.id) {dir}, m.id {dir}"),
                "filename" => format!("m.filename {dir}, m.id {dir}"),
                "file_size" | "filesize" => format!("m.file_size {dir}, m.id {dir}"),
                "file_type" | "filetype" => format!("m.file_type::text {dir}, m.id {dir}"),
                "custom_date" => format!("m.custom_date {dir}, m.id {dir}"),
                "id" => format!("m.id {dir}"),
                _ => format!("m.uploaded_at {dir}, m.id {dir}"),
            };
            assert_eq!(got, expect);
            // Random clause never contains a raw quote from the seed
            // outside the two delimiters (quotes are impossible in digits).
            if base == "random" {
                assert_eq!(got.matches('\'').count(), 2);
            }
        }

        /// An explicit unknown sort base falls back to uploaded_at ordering.
        #[test]
        fn prop_media_order_unknown_base_fallback(
            idxs in prop::collection::vec(0..26usize, 1..12),
            ascending in any::<bool>(),
        ) {
            let alphabet: Vec<char> = ('a'..='z').chain(std::iter::once('_')).collect();
            let base = from_alphabet(&alphabet, idxs);
            let known = ["random", "tag_count", "tagcount", "filename", "file_size", "filesize", "file_type", "filetype", "custom_date", "id"];
            prop_assume!(!known.contains(&base.as_str()));
            let dir = if ascending { "ASC" } else { "DESC" };
            assert_eq!(
                media_order_clause(&base, ascending, None),
                format!("m.uploaded_at {dir}, m.id {dir}")
            );
        }

        /// LIKE escaping: backslash/%/_ are escaped; unescaping the escaped
        /// form returns the original string.
        #[test]
        fn prop_escape_like_roundtrip(
            chars in prop::collection::vec(any::<char>(), 0..40),
        ) {
            let s: String = chars.into_iter().collect();
            let escaped = escape_like(&s);
            // Independent expected computation.
            let mut expect = String::new();
            for c in s.chars() {
                match c {
                    '\\' => expect.push_str("\\\\"),
                    '%' => expect.push_str("\\%"),
                    '_' => expect.push_str("\\_"),
                    c => expect.push(c),
                }
            }
            assert_eq!(escaped, expect);
            // Roundtrip unescape.
            let mut back = String::new();
            let mut it = escaped.chars();
            while let Some(c) = it.next() {
                if c == '\\' {
                    if let Some(n) = it.next() {
                        back.push(n);
                    }
                } else {
                    back.push(c);
                }
            }
            assert_eq!(back, s);
            // No unescaped % or _ remains.
            let mut chars2 = escaped.chars().peekable();
            while let Some(c) = chars2.next() {
                if c == '\\' {
                    chars2.next();
                } else {
                    assert!(c != '%' && c != '_');
                }
            }
        }
    }
}
