//! Danbooru-style search parser + SQL condition builder.
//! Subset of upstream `utils/search_parser/` covering the common metatags;
//! unknown `key:value` tokens fall back to literal tag names, as upstream.

use chrono::{DateTime, NaiveDate, TimeZone, Utc};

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
            binds.push(Bind::TextArray(ratings));
            parts.push(format!("m.rating::text = ANY(${})", binds.len()));
        }
    }

    for tok in &parsed.tags {
        let name = resolve_alias(pool, &tok.value).await;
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
                if !list.is_empty() {
                    binds.push(Bind::TextArray(list));
                    let p = binds.len();
                    parts.push(if neg {
                        format!("m.rating::text <> ALL(${})", p)
                    } else {
                        format!("m.rating::text = ANY(${})", p)
                    });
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
                binds.push(Bind::Text(val.to_string()));
                let p = binds.len();
                let exists = format!(
                    "EXISTS (SELECT 1 FROM blombooru_album_media am JOIN blombooru_albums a ON a.id = am.album_id WHERE am.media_id = m.id AND (am.album_id::text = ${} OR lower(a.name) = lower(${})))",
                    p, p
                );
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
                        Some(c) => format!("(SELECT COUNT(*) FROM blombooru_media_tags mt JOIN blombooru_tags t ON t.id = mt.tag_id WHERE mt.media_id = m.id AND t.category::text = '{}')", c),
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
}
