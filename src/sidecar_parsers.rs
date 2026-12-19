//! Sidecar / embedded metadata parser suite (P3). Mirrors upstream
//! `services/metadata_parsers/`:
//! - `GalleryDlParser` (`gallery-dl`)
//! - `LoliSnatcherParser` (`LoliSnatcher`)
//! - `ExifXmpParser` (`EXIF/XMP`)
//! - factory ordering from `settings.json -> metadata_parsers`
//!
//! Parser output feeds `uploads::ParsedSidecar` (tags with category hints,
//! rating, source, description, date, pool names) and chooses exactly one
//! parser per file (no cross-parser merging), matching upstream.

use crate::ai_metadata::{decode_exif_user_comment_bytes, decode_exif_user_comment_str};
use crate::batch_share::{embedded_exif_tags, embedded_xmp_packets};
use crate::config::Settings;
use crate::interface_api::parse_png_text_ordered;
use crate::uploads::ParsedSidecar;
use chrono::{DateTime, Datelike, FixedOffset, NaiveDate, NaiveDateTime, TimeZone, Timelike, Utc};
use serde_json::{Map, Value};
use std::collections::hash_map::Entry;
use std::collections::{HashMap, HashSet};
use std::path::Path;

// ---------------------------------------------------------------------------
// Small Python-like helpers
// ---------------------------------------------------------------------------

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

fn py_str(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        Value::Null => "None".to_string(),
        Value::Bool(b) => {
            if *b {
                "True".to_string()
            } else {
                "False".to_string()
            }
        }
        Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                i.to_string()
            } else if let Some(u) = n.as_u64() {
                u.to_string()
            } else {
                n.to_string()
            }
        }
        other => other.to_string(),
    }
}

/// Python-style `a.get(k1) or a.get(k2) or ...` (first truthy value).
fn or_chain<'a>(data: &'a Map<String, Value>, keys: &[&str]) -> Option<&'a Value> {
    for k in keys {
        if let Some(v) = data.get(*k) {
            if py_truthy(v) {
                return Some(v);
            }
        }
    }
    None
}

pub(crate) fn html_unescape(s: &str) -> String {
    if !s.contains('&') {
        return s.to_string();
    }
    let mut out = String::with_capacity(s.len());
    let bytes = s.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'&' {
            // find ';' within a reasonable window
            let mut semi = None;
            let mut j = i + 1;
            while j < bytes.len() && j <= i + 12 {
                if bytes[j] == b';' {
                    semi = Some(j);
                    break;
                }
                if bytes[j] == b'&' || bytes[j].is_ascii_whitespace() {
                    break;
                }
                j += 1;
            }
            if let Some(end) = semi {
                let ent = &s[i + 1..end];
                if let Some(ch) = decode_entity(ent) {
                    out.push(ch);
                    i = end + 1;
                    continue;
                }
            }
        }
        let ch = s[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

fn decode_entity(ent: &str) -> Option<char> {
    if let Some(rest) = ent.strip_prefix("#x").or_else(|| ent.strip_prefix("#X")) {
        let code = u32::from_str_radix(rest, 16).ok()?;
        return char::from_u32(code).or(Some('\u{FFFD}'));
    }
    if let Some(rest) = ent.strip_prefix('#') {
        let code = rest.parse::<u32>().ok()?;
        return char::from_u32(code).or(Some('\u{FFFD}'));
    }
    Some(match ent {
        "amp" | "AMP" => '&',
        "lt" | "LT" => '<',
        "gt" | "GT" => '>',
        "quot" | "QUOT" => '"',
        "apos" => '\'',
        "nbsp" => '\u{00A0}',
        "copy" | "COPY" => '\u{00A9}',
        "reg" | "REG" => '\u{00AE}',
        "trade" => '\u{2122}',
        "hellip" => '\u{2026}',
        "mdash" => '\u{2014}',
        "ndash" => '\u{2013}',
        "lsquo" => '\u{2018}',
        "rsquo" => '\u{2019}',
        "ldquo" => '\u{201C}',
        "rdquo" => '\u{201D}',
        "laquo" => '\u{00AB}',
        "raquo" => '\u{00BB}',
        "middot" => '\u{00B7}',
        "bull" => '\u{2022}',
        "deg" => '\u{00B0}',
        "times" => '\u{00D7}',
        "divide" => '\u{00F7}',
        "eacute" => '\u{00E9}',
        "egrave" => '\u{00E8}',
        "agrave" => '\u{00E0}',
        "uuml" => '\u{00FC}',
        "ouml" => '\u{00F6}',
        "auml" => '\u{00E4}',
        _ => return None,
    })
}

/// Python `re.sub(r"\s+", "_", s)`.
fn collapse_ws_to_underscore(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut in_ws = false;
    for c in s.chars() {
        if c.is_whitespace() {
            if !in_ws {
                out.push('_');
                in_ws = true;
            }
        } else {
            out.push(c);
            in_ws = false;
        }
    }
    out
}

// ---------------------------------------------------------------------------
// Date parsing (upstream utils/date_extractor.py subset)
// ---------------------------------------------------------------------------

const ZERO_DATE_STRINGS: &[&str] = &[
    "0",
    "0000",
    "0000:00:00",
    "0000-00-00",
    "0000:00:00 00:00:00",
    "0000-00-00 00:00:00",
    "0000:00:00T00:00:00",
    "0000-00-00T00:00:00",
    "0000:00:00T00:00:00Z",
    "0000-00-00T00:00:00Z",
];

fn is_zero_date_string(s: &str) -> bool {
    let clean = s.trim();
    if clean.is_empty() {
        return true;
    }
    if ZERO_DATE_STRINGS.contains(&clean) {
        return true;
    }
    clean.chars().all(|c| {
        c == '0' || c.is_whitespace() || matches!(c, ':' | '-' | '_' | 'T' | 'Z' | 't' | 'z' | '.')
    })
}

fn normalize_date_string(raw: &str) -> String {
    let clean: String = raw.chars().filter(|c| *c != '"' && *c != '\'').collect();
    let clean = clean.trim().to_string();
    let b = clean.as_bytes();
    if b.len() >= 10
        && b[0..4].iter().all(u8::is_ascii_digit)
        && b[4] == b':'
        && b[5..7].iter().all(u8::is_ascii_digit)
        && b[7] == b':'
        && b[8..10].iter().all(u8::is_ascii_digit)
    {
        let mut bytes = clean.into_bytes();
        bytes[4] = b'-';
        bytes[7] = b'-';
        return String::from_utf8(bytes).unwrap_or_default();
    }
    clean
}

fn dt_from_epoch(ts: f64) -> Option<DateTime<Utc>> {
    if !ts.is_finite() || ts <= 0.0 {
        return None;
    }
    let ts = if ts > 1e11 { ts / 1000.0 } else { ts };
    let secs = ts.trunc() as i64;
    let nanos = ((ts - ts.trunc()) * 1e9).round() as u32;
    let nanos = if nanos >= 1_000_000_000 {
        nanos - 1_000_000_000
    } else {
        nanos
    };
    DateTime::<Utc>::from_timestamp(secs, nanos)
}

fn parse_eight_or_fourteen_digits(s: &str) -> Option<DateTime<Utc>> {
    if s.len() == 8 && s.bytes().all(|b| b.is_ascii_digit()) {
        let d = NaiveDate::parse_from_str(s, "%Y%m%d").ok()?;
        return Some(Utc.from_utc_datetime(&d.and_hms_opt(0, 0, 0)?));
    }
    if s.len() == 14 && s.bytes().all(|b| b.is_ascii_digit()) {
        let d = NaiveDateTime::parse_from_str(s, "%Y%m%d%H%M%S").ok()?;
        return Some(Utc.from_utc_datetime(&d));
    }
    None
}

/// Normalise a trailing numeric UTC offset to the `±HH:MM` form chrono's
/// RFC 3339 parser accepts: `+02` → `+02:00`, `+0200` → `+02:00`, and a
/// space before the offset is dropped. Only applies when a time part is
/// present (a `:` or `T` after the date), so date-only strings such as
/// `2024-05-18` are left alone.
fn normalize_offset_suffix(s: &str) -> String {
    let has_time = s
        .bytes()
        .enumerate()
        .any(|(i, b)| i > 10 && (b == b':' || b == b'T'));
    if !has_time {
        return s.to_string();
    }
    let bytes = s.as_bytes();
    let digit = |i: usize| bytes.get(i).map(|b| b.is_ascii_digit()).unwrap_or(false);
    // ±HHMM at the very end.
    if bytes.len() >= 5 {
        let i = bytes.len() - 5;
        if matches!(bytes[i], b'+' | b'-')
            && digit(i + 1)
            && digit(i + 2)
            && digit(i + 3)
            && digit(i + 4)
            && (i == 0 || bytes[i - 1].is_ascii_digit() || bytes[i - 1] == b' ')
        {
            let sign = bytes[i] as char;
            let trimmed_end = if bytes[i - 1] == b' ' { i - 1 } else { i };
            let mut out = s[..trimmed_end].to_string();
            out.push(sign);
            out.push_str(&s[i + 1..i + 3]);
            out.push(':');
            out.push_str(&s[i + 3..i + 5]);
            return out;
        }
    }
    // ±HH at the very end.
    if bytes.len() >= 3 {
        let i = bytes.len() - 3;
        if matches!(bytes[i], b'+' | b'-')
            && digit(i + 1)
            && digit(i + 2)
            && (i == 0 || bytes[i - 1].is_ascii_digit() || bytes[i - 1] == b' ')
        {
            let trimmed_end = if i > 0 && bytes[i - 1] == b' ' {
                i - 1
            } else {
                i
            };
            let mut out = s[..trimmed_end].to_string();
            out.push_str(&s[i..]);
            out.push_str(":00");
            return out;
        }
    }
    // Space before an already-colonised offset: `... 10:14:22 +02:00`.
    if bytes.len() >= 7 {
        let i = bytes.len() - 6;
        if bytes[i] == b' ' && matches!(bytes[i + 1], b'+' | b'-') && bytes[i + 4] == b':' {
            return format!("{}{}", &s[..i], &s[i + 1..]);
        }
    }
    s.to_string()
}

/// Drop a leading weekday word (`Sun`, `Sunday,`, ...) if present.
/// Used to retry dates whose weekday disagrees with the calendar date,
/// which Python's strptime accepts but chrono rejects.
fn strip_leading_weekday(s: &str) -> Option<String> {
    let mut parts = s.split_whitespace();
    let first = parts.next()?;
    let word = first.trim_end_matches(',').to_lowercase();
    const WEEKDAYS: &[&str] = &[
        "mon",
        "tue",
        "wed",
        "thu",
        "fri",
        "sat",
        "sun",
        "monday",
        "tuesday",
        "wednesday",
        "thursday",
        "friday",
        "saturday",
        "sunday",
    ];
    if WEEKDAYS.contains(&word.as_str()) {
        let rest: Vec<&str> = parts.collect();
        if !rest.is_empty() {
            return Some(rest.join(" "));
        }
    }
    None
}

fn parse_iso_datetime_utc(s: &str) -> Option<DateTime<Utc>> {
    if let Ok(dt) = DateTime::parse_from_rfc3339(s) {
        return Some(dt.with_timezone(&Utc));
    }
    // Timezone-suffixed variants
    for fmt in [
        "%Y-%m-%d %H:%M:%S%.f%:z",
        "%Y-%m-%d %H:%M:%S%:z",
        "%Y-%m-%d %H:%M:%S%.f%z",
        "%Y-%m-%d %H:%M:%S%z",
        "%Y-%m-%dT%H:%M:%S%.f%z",
        "%Y-%m-%dT%H:%M:%S%z",
        "%Y-%m-%dT%H:%M:%S%.f%:z",
        "%Y-%m-%dT%H:%M:%S%:z",
        "%Y-%m-%dT%H:%M%:z",
        "%Y-%m-%dT%H:%M%z",
        "%Y-%m-%d %H:%M%:z",
        "%Y-%m-%d %H:%M%z",
        // ISO compact forms with separator and offset.
        "%Y%m%dT%H%M%S%.f%:z",
        "%Y%m%dT%H%M%S%:z",
        "%Y%m%dT%H%M%S%z",
        "%Y%m%dT%H%M%:z",
        "%Y%m%dT%H%M%z",
    ] {
        if let Ok(dt) = DateTime::parse_from_str(s, fmt) {
            return Some(dt.with_timezone(&Utc));
        }
    }
    let z_stripped = s.strip_suffix('Z').or_else(|| s.strip_suffix('z'));
    if let Some(stripped) = z_stripped {
        let z = format!("{}+00:00", stripped);
        if let Ok(dt) = DateTime::parse_from_rfc3339(&z) {
            return Some(dt.with_timezone(&Utc));
        }
        // Compact Z forms (`20240518T101422Z`) need the offset formats /
        // naive formats tried against the rewritten/stripped string.
        for fmt in [
            "%Y-%m-%dT%H:%M:%S%:z",
            "%Y-%m-%dT%H:%M%:z",
            "%Y%m%dT%H%M%S%:z",
            "%Y%m%dT%H%M%:z",
        ] {
            if let Ok(dt) = DateTime::parse_from_str(&z, fmt) {
                return Some(dt.with_timezone(&Utc));
            }
        }
        for fmt in [
            "%Y%m%dT%H%M%S",
            "%Y%m%dT%H%M",
            "%Y-%m-%dT%H:%M:%S",
            "%Y-%m-%dT%H:%M",
        ] {
            if let Ok(dt) = NaiveDateTime::parse_from_str(stripped, fmt) {
                return Some(Utc.from_utc_datetime(&dt));
            }
        }
    }
    for fmt in [
        "%Y-%m-%dT%H:%M:%S%.f",
        "%Y-%m-%d %H:%M:%S%.f",
        "%Y-%m-%dT%H:%M:%S",
        "%Y-%m-%d %H:%M:%S",
        "%Y-%m-%dT%H:%M",
        "%Y-%m-%d %H:%M",
        // ISO compact naive forms.
        "%Y%m%dT%H%M%S%.f",
        "%Y%m%dT%H%M%S",
        "%Y%m%dT%H%M",
        "%Y%m%d %H%M%S",
        "%Y%m%d %H%M",
    ] {
        if let Ok(dt) = NaiveDateTime::parse_from_str(s, fmt) {
            return Some(Utc.from_utc_datetime(&dt));
        }
    }
    if let Ok(d) = NaiveDate::parse_from_str(s, "%Y-%m-%d") {
        return Some(Utc.from_utc_datetime(&d.and_hms_opt(0, 0, 0)?));
    }
    None
}

fn parse_loose_datetime_utc(s: &str) -> Option<DateTime<Utc>> {
    if let Ok(dt) = DateTime::parse_from_rfc2822(s) {
        return Some(dt.with_timezone(&Utc));
    }
    for fmt in [
        "%a %b %d %H:%M:%S %Y",
        "%a %b %d %H:%M:%S %Z %Y",
        "%b %d, %Y %H:%M:%S",
        "%B %d, %Y %H:%M:%S",
        "%b %d %H:%M:%S %Y",
        "%B %d %H:%M:%S %Y",
        "%b %d %Y %H:%M:%S",
        "%B %d %Y %H:%M:%S",
        "%d %b %Y %H:%M:%S",
        "%d %B %Y %H:%M:%S",
        "%b %d, %Y",
        "%B %d, %Y",
        "%a, %d %b %Y %H:%M:%S %z",
        "%a, %d %b %Y %H:%M:%S %Z",
        "%d %b %Y %H:%M:%S %z",
        "%d %B %Y %H:%M:%S %z",
        "%A, %d-%b-%y %H:%M:%S %Z",
        "%b %d, %Y %H:%M",
        "%B %d, %Y %H:%M",
        "%d %b %Y %H:%M",
        "%d %B %Y %H:%M",
        "%d %b %Y",
        "%d %B %Y",
        "%Y/%m/%d %H:%M:%S",
        "%Y/%m/%d %H:%M",
        "%Y/%m/%d",
        "%m/%d/%Y %H:%M:%S",
        "%m/%d/%Y %H:%M",
        "%m/%d/%Y",
        "%d/%m/%Y %H:%M:%S",
        "%d/%m/%Y %H:%M",
        "%d/%m/%Y",
        "%Y.%m.%d %H:%M:%S",
        "%Y.%m.%d %H:%M",
        "%Y.%m.%d",
        "%Y-%m-%d %H:%M:%S %Z",
    ] {
        if let Ok(dt) = DateTime::parse_from_str(s, fmt) {
            return Some(dt.with_timezone(&Utc));
        }
        if let Ok(dt) = NaiveDateTime::parse_from_str(s, fmt) {
            return Some(Utc.from_utc_datetime(&dt));
        }
        if let Ok(d) = NaiveDate::parse_from_str(s, fmt) {
            return Some(Utc.from_utc_datetime(&d.and_hms_opt(0, 0, 0)?));
        }
    }
    None
}

fn apply_date_bounds(dt: DateTime<Utc>) -> Option<DateTime<Utc>> {
    if dt.year() < 1970 {
        return None;
    }
    if dt.year() == 1970
        && dt.month() == 1
        && dt.day() == 1
        && dt.hour() == 0
        && dt.minute() == 0
        && dt.second() == 0
    {
        return None;
    }
    if dt.year() == 1904 && dt.month() == 1 && dt.day() == 1 {
        return None;
    }
    if dt > Utc::now() + chrono::Duration::hours(24) {
        return None;
    }
    Some(dt)
}

pub(crate) fn parse_candidate_datetime(val: &Value) -> Option<DateTime<Utc>> {
    let dt = match val {
        Value::Null => return None,
        Value::Number(n) => {
            let f = n.as_f64()?;
            let integral = n.is_i64() || n.is_u64() || f.fract() == 0.0;
            let mut parsed = None;
            if integral {
                let s = if let Some(i) = n.as_i64() {
                    i.to_string()
                } else if let Some(u) = n.as_u64() {
                    u.to_string()
                } else {
                    format!("{}", f as i64)
                };
                if s.len() == 8 || s.len() == 14 {
                    parsed = parse_eight_or_fourteen_digits(&s);
                }
            }
            match parsed {
                Some(d) => d,
                None => dt_from_epoch(f)?,
            }
        }
        Value::String(s) => parse_candidate_datetime_str(s)?,
        other => parse_candidate_datetime_str(&py_str(other))?,
    };
    apply_date_bounds(dt)
}

fn parse_candidate_datetime_str(val: &str) -> Option<DateTime<Utc>> {
    let clean = val.trim();
    if is_zero_date_string(clean) {
        return None;
    }
    let dt = if clean.bytes().all(|b| b.is_ascii_digit()) && matches!(clean.len(), 10 | 13) {
        dt_from_epoch(clean.parse::<f64>().ok()?)?
    } else {
        let normalized = normalize_offset_suffix(&normalize_date_string(clean));
        if is_zero_date_string(&normalized) {
            return None;
        }
        let try_parse = |text: &str| -> Option<DateTime<Utc>> {
            if let Some(dt) = parse_iso_datetime_utc(text) {
                return Some(dt);
            }
            if matches!(text.len(), 8 | 14) {
                if let Some(dt) = parse_eight_or_fourteen_digits(text) {
                    return Some(dt);
                }
            }
            parse_loose_datetime_utc(text)
        };
        let mut parsed = try_parse(&normalized);
        if parsed.is_none() {
            // LoliSnatcher/Java style dates carry doubled spaces
            // ("Sun May 18 10:14:22  2024"); retry whitespace-collapsed.
            let collapsed: String = normalized.split_whitespace().collect::<Vec<_>>().join(" ");
            if collapsed != normalized {
                parsed = try_parse(&normalize_offset_suffix(&collapsed));
            }
            if parsed.is_none() {
                // Python strptime ignores a mismatched weekday name, but
                // chrono validates it ("Sun May 18 2024" was a Saturday).
                // Retry without a leading weekday word.
                if let Some(stripped) = strip_leading_weekday(&collapsed) {
                    parsed = try_parse(&normalize_offset_suffix(&stripped));
                }
            }
        }
        parsed?
    };
    Some(dt)
}

/// Parse an explicitly supplied (user-entered) date string. Mirrors
/// upstream `parse_explicit_custom_date` string handling: same broad
/// format coverage as candidate parsing (ISO incl. compact/offset forms,
/// space datetimes, slash dates, RFC-style) but **without** the
/// auto-detection bounds (pre-1970 / epoch-zero / 1904 / >now+24h), so
/// vintage and future explicit dates survive. Zero-date strings and
/// partial dates are still rejected.
pub(crate) fn parse_explicit_datetime_str(s: &str) -> Option<DateTime<Utc>> {
    let clean = s.trim();
    if clean.is_empty() || is_zero_date_string(clean) {
        return None;
    }
    parse_candidate_datetime_str(clean)
}

/// Parse an EXIF timezone offset (`+02:00`, `-0500`, `+02`) into signed
/// minutes (upstream `parse_timezone_offset`). Out-of-range offsets
/// (hours > 14, or 14h with minutes) are rejected.
pub(crate) fn parse_timezone_offset_minutes(s: &str) -> Option<i32> {
    let clean = s.trim();
    let bytes = clean.as_bytes();
    if bytes.len() < 2 || !matches!(bytes[0], b'+' | b'-') {
        return None;
    }
    let sign: i32 = if bytes[0] == b'-' { -1 } else { 1 };
    let rest = &clean[1..];
    let (hour_str, min_str) = match rest.split_once(':') {
        Some((h, m)) => (h, Some(m)),
        None => {
            if rest.len() > 2 {
                (&rest[..rest.len() - 2], Some(&rest[rest.len() - 2..]))
            } else {
                (rest, None)
            }
        }
    };
    if hour_str.is_empty() || hour_str.len() > 2 || !hour_str.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let hours: i32 = hour_str.parse().ok()?;
    let minutes: i32 = match min_str {
        Some(m) => {
            if m.len() != 2 || !m.bytes().all(|b| b.is_ascii_digit()) {
                return None;
            }
            m.parse().ok()?
        }
        None => 0,
    };
    if hours > 14 || minutes > 59 || (hours == 14 && minutes > 0) {
        return None;
    }
    Some(sign * (hours * 60 + minutes))
}

/// Parse an EXIF datetime string with its companion offset tag (upstream
/// `parse_exif_tag_date`): a valid offset is attached and converted to
/// UTC, a malformed offset falls back to UTC without discarding the
/// date. Auto-detection bounds apply (returns None out of bounds).
pub(crate) fn parse_exif_tag_date_with_offset(
    date_val: &str,
    offset_val: Option<&str>,
) -> Option<DateTime<Utc>> {
    let clean = date_val.trim();
    if clean.is_empty() || is_zero_date_string(clean) {
        return None;
    }
    let normalized = normalize_date_string(clean);
    let offset_minutes = offset_val.and_then(parse_timezone_offset_minutes);
    for fmt in [
        "%Y-%m-%d %H:%M:%S%.f",
        "%Y-%m-%dT%H:%M:%S%.f",
        "%Y-%m-%d %H:%M:%S",
        "%Y-%m-%dT%H:%M:%S",
        "%Y-%m-%d %H:%M",
        "%Y-%m-%dT%H:%M",
        "%Y-%m-%d",
    ] {
        let parsed = if fmt.contains("%H") {
            NaiveDateTime::parse_from_str(&normalized, fmt).ok()
        } else {
            NaiveDate::parse_from_str(&normalized, fmt)
                .ok()
                .and_then(|d| d.and_hms_opt(0, 0, 0))
        };
        if let Some(ndt) = parsed {
            let dt = match offset_minutes {
                Some(mins) => {
                    let offset = FixedOffset::east_opt(mins * 60)?;
                    offset
                        .from_local_datetime(&ndt)
                        .single()?
                        .with_timezone(&Utc)
                }
                None => Utc.from_utc_datetime(&ndt),
            };
            return apply_date_bounds(dt);
        }
    }
    // Fallback to general candidate parsing (bounded).
    let dt = parse_candidate_datetime_str(&normalized)?;
    apply_date_bounds(dt)
}

/// Earliest valid EXIF datetime from a tag-id map: DateTimeOriginal
/// (0x9003, offset 0x9011/0x9010) and DateTimeDigitized (0x9004, offset
/// 0x9012/0x9010) are creation candidates; DateTime (0x0132, offset
/// 0x9010) is the modification candidate. Upstream returns the earliest
/// across both groups.
pub(crate) fn exif_date_from_tags(
    tags: &std::collections::HashMap<u16, String>,
) -> Option<DateTime<Utc>> {
    let get = |id: u16| tags.get(&id).cloned();
    let mut candidates: Vec<DateTime<Utc>> = Vec::new();
    if let Some(v) = get(0x9003) {
        let off = get(0x9011).or_else(|| get(0x9010));
        if let Some(dt) = parse_exif_tag_date_with_offset(&v, off.as_deref()) {
            candidates.push(dt);
        }
    }
    if let Some(v) = get(0x9004) {
        let off = get(0x9012).or_else(|| get(0x9010));
        if let Some(dt) = parse_exif_tag_date_with_offset(&v, off.as_deref()) {
            candidates.push(dt);
        }
    }
    if let Some(v) = get(0x0132) {
        let off = get(0x9010);
        if let Some(dt) = parse_exif_tag_date_with_offset(&v, off.as_deref()) {
            candidates.push(dt);
        }
    }
    candidates.into_iter().min()
}

/// Earliest XMP date (created or modified) in a packet string. Used only
/// by embedded-date extraction, which (upstream) considers both groups.
/// (The sidecar parser itself uses created dates only, via
/// `extract_xmp_dates`.)
pub(crate) fn xmp_earliest_date_from_text(text: &str) -> Option<DateTime<Utc>> {
    let cleaned = strip_xpacket_content(text);
    if cleaned.is_empty() {
        return None;
    }
    let roots = parse_xml_nodes(&cleaned);
    let (created, modified) = extract_xmp_dates(&roots);
    created.into_iter().chain(modified).min()
}

/// Upstream `services/booru/base.py::parse_booru_date` (ISO string result).
fn parse_booru_date(val: &Value) -> Option<String> {
    let dt = match val {
        Value::Null => return None,
        Value::Number(n) => {
            let f = n.as_f64()?;
            return dt_from_epoch(f).map(|d| d.to_rfc3339());
        }
        Value::String(s) => {
            let raw0 = s.trim().to_string();
            if raw0.is_empty() {
                return None;
            }
            if let Ok(f) = raw0.parse::<f64>() {
                if f <= 0.0 {
                    return None;
                }
            }
            if raw0.bytes().all(|b| b.is_ascii_digit()) {
                if matches!(raw0.len(), 10 | 13) {
                    return dt_from_epoch(raw0.parse::<f64>().ok()?).map(|d| d.to_rfc3339());
                }
                if !matches!(raw0.len(), 8 | 14) {
                    return None;
                }
            }
            // Colon-separated EXIF-style dates and offset variants, then
            // the usual ISO/loose (dateutil-like) coverage.
            let raw = normalize_offset_suffix(&normalize_date_string(&raw0));
            if let Some(d) = parse_eight_or_fourteen_digits(&raw) {
                d
            } else if let Some(d) = parse_iso_datetime_utc(&raw) {
                d
            } else {
                parse_loose_datetime_utc(&raw)?
            }
        }
        _ => return None,
    };
    Some(dt.to_rfc3339())
}

fn iso_date(dt: &DateTime<Utc>) -> String {
    dt.to_rfc3339()
}

// ---------------------------------------------------------------------------
// Rating map
// ---------------------------------------------------------------------------

fn gallery_rating_map(clean: &str) -> &'static str {
    match clean {
        "g" | "s" | "general" | "safe" | "sensitive" | "0" | "1" | "2" => "safe",
        "q" | "questionable" | "3" => "questionable",
        "e" | "explicit" | "4" | "5" => "explicit",
        _ => "safe",
    }
}

// ---------------------------------------------------------------------------
// DText -> plain Markdown (upstream utils/tag_utils.py subset)
// ---------------------------------------------------------------------------

fn find_ci(hay: &str, needle: &str) -> Option<usize> {
    if needle.is_empty() {
        return Some(0);
    }
    let hb = hay.as_bytes();
    let nb = needle.as_bytes();
    if nb.len() > hb.len() {
        return None;
    }
    for i in 0..=hb.len() - nb.len() {
        if hb[i..i + nb.len()].eq_ignore_ascii_case(nb) {
            return Some(i);
        }
    }
    None
}

fn replace_code_blocks(text: &str) -> String {
    let mut out = String::new();
    let mut rest = text;
    loop {
        let Some(start) = find_ci(rest, "[code]") else {
            out.push_str(rest);
            break;
        };
        out.push_str(&rest[..start]);
        let after_open = &rest[start + 6..];
        let Some(end_rel) = find_ci(after_open, "[/code]") else {
            out.push_str(&rest[start..]);
            break;
        };
        let inner = &after_open[..end_rel];
        out.push_str("```\n");
        out.push_str(inner);
        out.push_str("\n```");
        rest = &after_open[end_rel + 7..];
    }
    out
}

fn replace_named_bracket_links(text: &str) -> String {
    let mut out = String::new();
    let mut rest = text;
    loop {
        let Some(q1) = rest.find('"') else {
            out.push_str(rest);
            break;
        };
        let after_q = &rest[q1 + 1..];
        let Some(q2_rel) = after_q.find('"') else {
            out.push_str(rest);
            break;
        };
        let label = &after_q[..q2_rel];
        let after_label = &after_q[q2_rel + 1..];
        if label.is_empty() || label.contains('\n') || !after_label.starts_with(":[") {
            out.push_str(&rest[..q1 + 1]);
            rest = &rest[q1 + 1..];
            continue;
        }
        let after_bracket = &after_label[2..];
        let scheme_len = if after_bracket.starts_with("https://") {
            8
        } else if after_bracket.starts_with("http://") {
            7
        } else {
            0
        };
        if scheme_len == 0 {
            out.push_str(&rest[..q1 + 1]);
            rest = &rest[q1 + 1..];
            continue;
        }
        let Some(close_rel) = after_bracket.find(']') else {
            out.push_str(&rest[..q1 + 1]);
            rest = &rest[q1 + 1..];
            continue;
        };
        let url = &after_bracket[..close_rel];
        if url.len() <= scheme_len || url.chars().any(|c| c.is_whitespace()) {
            out.push_str(&rest[..q1 + 1]);
            rest = &rest[q1 + 1..];
            continue;
        }
        let end = q1 + 1 + q2_rel + 1 + 2 + close_rel + 1;
        out.push_str(&rest[..q1]);
        let clean_label = label.replace('[', "\\[").replace(']', "\\]");
        out.push('[');
        out.push_str(&clean_label);
        out.push_str("](");
        out.push_str(&md_url(url));
        out.push(')');
        rest = &rest[end..];
    }
    out
}

fn md_url(url: &str) -> String {
    let url = html_unescape(url.trim());
    if url
        .chars()
        .any(|c| c.is_whitespace() || matches!(c, '(' | ')' | '<' | '>'))
    {
        format!(
            "<{}>",
            url.replace('<', "%3C")
                .replace('>', "%3E")
                .replace(' ', "%20")
        )
    } else {
        url
    }
}

fn replace_named_bare_links(text: &str) -> String {
    let mut out = String::new();
    let mut rest = text;
    loop {
        let Some(q1) = rest.find('"') else {
            out.push_str(rest);
            break;
        };
        let after_q = &rest[q1 + 1..];
        let Some(q2_rel) = after_q.find('"') else {
            out.push_str(rest);
            break;
        };
        let label = &after_q[..q2_rel];
        let after_label = &after_q[q2_rel + 1..];
        let scheme_len = if after_label.starts_with(":https://") {
            9
        } else if after_label.starts_with(":http://") {
            8
        } else {
            0
        };
        if label.is_empty() || label.contains('\n') || scheme_len == 0 {
            out.push_str(&rest[..q1 + 1]);
            rest = &rest[q1 + 1..];
            continue;
        }
        let url_start = &after_label[1..];
        let url_end = url_start
            .char_indices()
            .find(|(_, c)| c.is_whitespace())
            .map(|(i, _)| i)
            .unwrap_or(url_start.len());
        let raw_url = &url_start[..url_end];
        if raw_url.is_empty() {
            out.push_str(&rest[..q1 + 1]);
            rest = &rest[q1 + 1..];
            continue;
        }
        // strip trailing punctuation like upstream bare_named_link
        let mut url = raw_url.to_string();
        let mut trailing = String::new();
        while let Some(last) = url.chars().last() {
            if !matches!(last, '.' | ',' | ';' | ':' | '!' | '?' | ')' | '\'' | '"') {
                break;
            }
            if last == ')' && url.matches('(').count() >= url.matches(')').count() {
                break;
            }
            trailing.insert(0, last);
            url.pop();
        }
        let end = q1 + 1 + q2_rel + 1 + scheme_len + url_end;
        out.push_str(&rest[..q1]);
        let clean_label = label.replace('[', "\\[").replace(']', "\\]");
        out.push('[');
        out.push_str(&clean_label);
        out.push_str("](");
        out.push_str(&md_url(&url));
        out.push(')');
        out.push_str(&trailing);
        rest = &rest[end..];
    }
    out
}

fn wrap_inline(text: &str, tag: &str, marker: &str) -> String {
    let open = format!("[{}]", tag);
    let close = format!("[/{}]", tag);
    let mut out = String::new();
    let mut rest = text;
    loop {
        let Some(start) = find_ci(rest, &open) else {
            out.push_str(rest);
            break;
        };
        out.push_str(&rest[..start]);
        let after_open = &rest[start + open.len()..];
        let Some(end_rel) = find_ci(after_open, &close) else {
            out.push_str(&rest[start..]);
            break;
        };
        let inner = &after_open[..end_rel];
        let stripped = inner.trim();
        if stripped.is_empty() {
            out.push_str(inner);
        } else {
            let lead_len = inner.len() - inner.trim_start().len();
            let trail_len = inner.len() - inner.trim_end().len();
            out.push_str(&inner[..lead_len]);
            out.push_str(marker);
            out.push_str(stripped);
            out.push_str(marker);
            out.push_str(&inner[inner.len() - trail_len..]);
        }
        rest = &after_open[end_rel + close.len()..];
    }
    out
}

fn replace_quotes(text: &str) -> String {
    let mut out = String::new();
    let mut rest = text;
    loop {
        let Some(start) = find_ci(rest, "[quote]") else {
            out.push_str(rest);
            break;
        };
        out.push_str(&rest[..start]);
        let after_open = &rest[start + 7..];
        let Some(end_rel) = find_ci(after_open, "[/quote]") else {
            out.push_str(&rest[start..]);
            break;
        };
        let body = after_open[..end_rel].trim_matches('\n');
        out.push_str("\n\n");
        let quoted: Vec<String> = body.split('\n').map(|l| format!("> {}", l)).collect();
        out.push_str(&quoted.join("\n"));
        out.push_str("\n\n");
        rest = &after_open[end_rel + 8..];
    }
    out
}

fn strip_section_tags(text: &str) -> String {
    let mut out = String::new();
    let bytes = text.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'[' {
            let rest = &text[i..];
            let lower = rest.to_lowercase();
            if lower.starts_with("[/section]") {
                i += 10;
                continue;
            }
            if lower.starts_with("[section") {
                let after = &rest[8..];
                if after.starts_with(']') {
                    i += 9;
                    continue;
                }
                if after.starts_with('=') {
                    if let Some(end) = after.find(']') {
                        i += 8 + end + 1;
                        continue;
                    }
                }
            }
        }
        let ch = text[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

fn strip_simple_tags(text: &str) -> String {
    let tags = ["b", "i", "u", "s", "tn", "spoiler", "expand", "quote"];
    let mut out = String::new();
    let mut chars = text.char_indices().peekable();
    while let Some((i, c)) = chars.next() {
        if c == '[' {
            let rest = &text[i + 1..];
            let rb = rest.as_bytes();
            let slash_len = if rb.first() == Some(&b'/') { 1 } else { 0 };
            let after = &rb[slash_len..];
            let mut matched = None;
            for tag in tags {
                let tb = tag.as_bytes();
                if after.len() > tb.len()
                    && after[..tb.len()].eq_ignore_ascii_case(tb)
                    && after[tb.len()] == b']'
                {
                    matched = Some(1 + slash_len + tb.len() + 1);
                    break;
                }
            }
            if let Some(len) = matched {
                for _ in 1..len {
                    chars.next();
                }
                continue;
            }
        }
        out.push(c);
    }
    out
}

fn replace_wiki_links(text: &str) -> String {
    let mut out = String::new();
    let mut rest = text;
    loop {
        let Some(start) = rest.find("[[") else {
            out.push_str(rest);
            break;
        };
        let after = &rest[start + 2..];
        let Some(end_rel) = after.find("]]") else {
            out.push_str(rest);
            break;
        };
        let inner = &after[..end_rel];
        let display = match inner.find('|') {
            Some(pipe) => &inner[pipe + 1..],
            None => inner,
        };
        out.push_str(&rest[..start]);
        out.push_str(display);
        rest = &after[end_rel + 2..];
    }
    out
}

pub(crate) fn dtext_to_plain(text: &str) -> String {
    if text.is_empty() {
        return String::new();
    }
    let normalized = text.replace("\r\n", "\n").replace('\r', "\n");
    // headings
    let mut with_headings = String::new();
    for (idx, line) in normalized.split('\n').enumerate() {
        if idx > 0 {
            with_headings.push('\n');
        }
        let b = line.as_bytes();
        if b.len() >= 4 && b[0] == b'h' && (b'1'..=b'6').contains(&b[1]) && b[2] == b'.' {
            let rest = &line[3..];
            let trimmed = rest.trim_start();
            if !trimmed.is_empty() {
                let level = (b[1] - b'0') as usize;
                with_headings.push_str(&"#".repeat(level));
                with_headings.push(' ');
                with_headings.push_str(trimmed);
                continue;
            }
        }
        with_headings.push_str(line);
    }
    let mut out = replace_code_blocks(&with_headings);
    out = replace_named_bracket_links(&out);
    out = replace_named_bare_links(&out);
    for (tag, marker) in [("b", "**"), ("i", "*"), ("s", "~~")] {
        loop {
            let prev = out.clone();
            out = wrap_inline(&out, tag, marker);
            if out == prev {
                break;
            }
        }
    }
    out = replace_quotes(&out);
    out = strip_section_tags(&out);
    out = strip_simple_tags(&out);
    out = replace_wiki_links(&out);
    html_unescape(&out).trim().to_string()
}

pub(crate) fn build_artist_commentary(
    title: Option<&Value>,
    translated: Option<&Value>,
    original: Option<&Value>,
) -> Option<String> {
    let truthy_str =
        |v: Option<&Value>| -> Option<String> { v.filter(|v| py_truthy(v)).map(py_str) };
    let title_md = match truthy_str(title) {
        Some(t) if !t.trim().is_empty() => dtext_to_plain(&format!("[b]{}[/b]", t)),
        _ => String::new(),
    };
    let translated_md = truthy_str(translated)
        .map(|t| dtext_to_plain(&t))
        .unwrap_or_default();
    let mut original_md = truthy_str(original)
        .map(|t| dtext_to_plain(&t))
        .unwrap_or_default();
    if original_md == translated_md {
        original_md.clear();
    }
    let body_parts: Vec<&str> = [translated_md.as_str(), original_md.as_str()]
        .into_iter()
        .filter(|p| !p.is_empty())
        .collect();
    let body = body_parts.join("\n\n---\n\n");
    let parts: Vec<&str> = [title_md.as_str(), body.as_str()]
        .into_iter()
        .filter(|p| !p.is_empty())
        .collect();
    let result = parts.join("\n\n");
    if result.is_empty() {
        None
    } else {
        Some(result)
    }
}

// ---------------------------------------------------------------------------
// Gallery-dl parser
// ---------------------------------------------------------------------------

const GALLERY_TYPICAL_KEYS: &[&str] = &[
    "category",
    "subcategory",
    "tags_general",
    "tag_string",
    "post_url",
    "gallery",
    "extractor",
];
const LISNATCHER_KEYS: &[&str] = &[
    "booru",
    "tagsList",
    "isSnatched",
    "postURL",
    "isFavourite",
    "sampleURL",
    "thumbnailURL",
    "fileURL",
    "md5String",
];

fn parse_json_dict(bytes: &[u8]) -> Option<Map<String, Value>> {
    let v: Value = serde_json::from_slice(bytes).ok()?;
    match v {
        Value::Object(m) => Some(m),
        _ => None,
    }
}

fn is_gallery_dl_json(data: &Map<String, Value>) -> bool {
    if LISNATCHER_KEYS.iter().any(|k| data.contains_key(*k)) {
        return false;
    }
    if data.contains_key("md5")
        && ["post_url", "file_url", "booru_url"]
            .iter()
            .any(|k| data.contains_key(*k))
        && ![
            "category",
            "extractor",
            "subcategory",
            "tags_general",
            "tag_string",
            "gallery",
        ]
        .iter()
        .any(|k| data.contains_key(*k))
    {
        return false;
    }
    GALLERY_TYPICAL_KEYS.iter().any(|k| data.contains_key(*k))
}

fn find_gallery_sidecar(media_path: &Path, siblings: &[(String, Vec<u8>)]) -> Option<usize> {
    let media_name = media_path.file_name()?.to_string_lossy().to_lowercase();
    let media_stem = media_path.file_stem()?.to_string_lossy().to_lowercase();
    let exact = format!("{}.json", media_name);
    let stem = format!("{}.json", media_stem);
    for (i, (name, bytes)) in siblings.iter().enumerate() {
        if name.to_lowercase() == exact {
            if let Some(data) = parse_json_dict(bytes) {
                if is_gallery_dl_json(&data) {
                    return Some(i);
                }
            }
        }
    }
    for (i, (name, bytes)) in siblings.iter().enumerate() {
        let n = name.to_lowercase();
        if n == stem && n != exact {
            if let Some(data) = parse_json_dict(bytes) {
                if is_gallery_dl_json(&data) {
                    return Some(i);
                }
            }
        }
    }
    None
}

fn push_named_tag(
    tags: &mut Vec<(String, Option<String>)>,
    seen: &mut HashSet<String>,
    name: &str,
    category: &str,
) {
    let cleaned = html_unescape(name.trim());
    if cleaned.is_empty() {
        return;
    }
    let lower = cleaned.to_lowercase();
    if seen.insert(lower) {
        tags.push((cleaned, Some(category.to_string())));
    }
}

fn gallery_dl_parse(data: &Map<String, Value>) -> ParsedSidecar {
    let mut out = ParsedSidecar {
        tags: gallery_dl_parse_tags(data),
        rating: if data.get("rating").map(|v| v.is_null()).unwrap_or(true) {
            None
        } else {
            let clean = py_str(data.get("rating").unwrap()).trim().to_lowercase();
            Some(gallery_rating_map(&clean).to_string())
        },
        source: gallery_dl_parse_source(data),
        description: gallery_dl_parse_description(data),
        date: None,
        pool_names: gallery_dl_parse_pools(data),
        parser_name: None,
    };
    for key in ["date", "created_at", "upload_date", "timestamp", "datetime"] {
        if let Some(val) = data.get(key) {
            if val.is_null() || py_str(val).trim().is_empty() {
                continue;
            }
            if let Some(dt) = parse_candidate_datetime(val) {
                out.date = Some(iso_date(&dt));
                break;
            }
        }
    }
    out
}

fn gallery_dl_parse_tags(data: &Map<String, Value>) -> Vec<(String, Option<String>)> {
    let mut tags = Vec::new();
    let mut seen = HashSet::new();
    let mut has_categorized = false;
    let categorized: [(&str, &str); 5] = [
        ("tags_general", "general"),
        ("tags_artist", "artist"),
        ("tags_character", "character"),
        ("tags_copyright", "copyright"),
        ("tags_meta", "meta"),
    ];
    for (field, category) in categorized {
        let Some(val) = data.get(field) else { continue };
        if !py_truthy(val) {
            continue;
        }
        has_categorized = true;
        let items: Vec<String> = match val {
            Value::Array(arr) => arr.iter().map(py_str).collect(),
            other => py_str(other)
                .split_whitespace()
                .map(|s| s.to_string())
                .collect(),
        };
        for tag_name in items {
            push_named_tag(&mut tags, &mut seen, &tag_name, category);
        }
    }
    if has_categorized {
        return tags;
    }
    let Some(raw_tags) = or_chain(data, &["tags", "tag_string", "keywords"]) else {
        return tags;
    };
    match raw_tags {
        Value::Array(arr) => {
            for item in arr {
                match item {
                    Value::Object(obj) => {
                        let t_name = match obj.get("name") {
                            Some(v) => py_str(v),
                            None => String::new(),
                        };
                        let t_cat = match obj.get("category") {
                            Some(v) => {
                                let s = py_str(v).trim().to_string();
                                if s.is_empty() {
                                    "general".to_string()
                                } else {
                                    s
                                }
                            }
                            None => "general".to_string(),
                        };
                        push_named_tag(&mut tags, &mut seen, &t_name, &t_cat);
                    }
                    other => push_named_tag(&mut tags, &mut seen, &py_str(other), "general"),
                }
            }
        }
        Value::String(s) => {
            for tag_name in s.split_whitespace() {
                push_named_tag(&mut tags, &mut seen, tag_name, "general");
            }
        }
        _ => {}
    }
    tags
}

fn gallery_dl_parse_source(data: &Map<String, Value>) -> Option<String> {
    if let Some(src) = or_chain(data, &["source", "post_url", "url"]) {
        if let Some(s) = src.as_str() {
            let t = s.trim();
            if !t.is_empty() {
                return Some(html_unescape(t));
            }
        }
    }
    let category = data.get("category");
    let subcat = data.get("subcategory");
    let post_id = data.get("id");
    if category.map(py_truthy).unwrap_or(false) && post_id.map(py_truthy).unwrap_or(false) {
        let cat_s = py_str(category.unwrap());
        let sub_s = subcat.filter(|v| py_truthy(v)).map(py_str);
        let id_s = py_str(post_id.unwrap());
        if cat_s == "danbooru" || sub_s.as_deref() == Some("danbooru") {
            return Some(format!("https://danbooru.donmai.us/posts/{}", id_s));
        }
        if cat_s == "gelbooru" || sub_s.as_deref() == Some("gelbooru") {
            return Some(format!(
                "https://gelbooru.com/index.php?page=post&s=view&id={}",
                id_s
            ));
        }
    }
    None
}

fn gallery_is_danbooru_style(data: &Map<String, Value>) -> bool {
    data.get("artist_commentary")
        .map(|v| v.is_object())
        .unwrap_or(false)
        || data.contains_key("tag_string")
        || [
            "tags_general",
            "tags_artist",
            "tags_character",
            "tags_copyright",
            "tags_meta",
        ]
        .iter()
        .any(|k| data.contains_key(*k))
}

fn gallery_dl_parse_description(data: &Map<String, Value>) -> Option<String> {
    let danbooru_style = gallery_is_danbooru_style(data);
    let convert = |s: &str| -> String {
        if danbooru_style {
            dtext_to_plain(s)
        } else {
            html_unescape(s).trim().to_string()
        }
    };
    if let Some(commentary) = data.get("artist_commentary") {
        if let Some(obj) = commentary.as_object() {
            let result = build_artist_commentary(
                obj.get("translated_title")
                    .or_else(|| obj.get("original_title")),
                obj.get("translated_description"),
                obj.get("original_description"),
            );
            if let Some(r) = result {
                if !r.is_empty() {
                    return Some(r);
                }
            }
        } else if let Some(s) = commentary.as_str() {
            if !s.trim().is_empty() {
                return Some(convert(s.trim()));
            }
        }
    }
    let desc = or_chain(data, &["description", "notes", "commentary", "caption"])?;
    let s = desc.as_str()?;
    let t = s.trim();
    if t.is_empty() {
        return None;
    }
    Some(convert(t))
}

fn gallery_dl_parse_pools(data: &Map<String, Value>) -> Vec<String> {
    let mut pools = Vec::new();
    let Some(raw) = or_chain(data, &["pool", "pools", "gallery"]) else {
        return pools;
    };
    match raw {
        Value::Array(arr) => {
            for p in arr {
                if let Some(obj) = p.as_object() {
                    if let Some(name) = or_chain(obj, &["name", "title"]) {
                        let s = py_str(name).trim().to_string();
                        if !s.is_empty() {
                            pools.push(s);
                        }
                    }
                } else if let Some(s) = p.as_str() {
                    let t = s.trim();
                    if !t.is_empty() {
                        pools.push(t.to_string());
                    }
                }
            }
        }
        Value::Object(obj) => {
            if let Some(name) = or_chain(obj, &["name", "title"]) {
                let s = py_str(name).trim().to_string();
                if !s.is_empty() {
                    pools.push(s);
                }
            }
        }
        Value::String(s) => {
            let t = s.trim();
            if !t.is_empty() {
                pools.push(t.to_string());
            }
        }
        _ => {}
    }
    pools
}

// ---------------------------------------------------------------------------
// LoliSnatcher parser
// ---------------------------------------------------------------------------

fn is_lolisnatcher_json(data: &Map<String, Value>) -> bool {
    if ["isSnatched", "postURL", "isFavourite"]
        .iter()
        .any(|k| data.contains_key(*k))
    {
        return true;
    }
    if ["sampleURL", "thumbnailURL", "fileURL", "md5String"]
        .iter()
        .any(|k| data.contains_key(*k))
    {
        return true;
    }
    if ["booru", "tagsList"].iter().any(|k| data.contains_key(*k)) {
        return true;
    }
    if data.contains_key("md5")
        && ["post_url", "file_url", "booru_url"]
            .iter()
            .any(|k| data.contains_key(*k))
    {
        return true;
    }
    false
}

fn find_lolisnatcher_sidecar(media_path: &Path, siblings: &[(String, Vec<u8>)]) -> Option<usize> {
    let media_name = media_path.file_name()?.to_string_lossy().to_lowercase();
    let media_stem = media_path.file_stem()?.to_string_lossy().to_lowercase();
    let exact = format!("{}.json", media_name);
    let stem = format!("{}.json", media_stem);
    for (i, (name, bytes)) in siblings.iter().enumerate() {
        if name.to_lowercase() == exact {
            if let Some(data) = parse_json_dict(bytes) {
                if is_lolisnatcher_json(&data) {
                    return Some(i);
                }
            }
        }
    }
    for (i, (name, bytes)) in siblings.iter().enumerate() {
        let n = name.to_lowercase();
        if n == stem && n != exact {
            if let Some(data) = parse_json_dict(bytes) {
                if is_lolisnatcher_json(&data) {
                    return Some(i);
                }
            }
        }
    }
    None
}

fn lolisnatcher_parse(data: &Map<String, Value>) -> ParsedSidecar {
    let mut out = ParsedSidecar::default();
    // tags
    let mut tags = Vec::new();
    let mut seen = HashSet::new();
    if let Some(raw_tags) = or_chain(data, &["tags", "tagsList", "keywords"]) {
        match raw_tags {
            Value::Array(arr) => {
                for item in arr {
                    if let Some(obj) = item.as_object() {
                        let t_name = or_chain(obj, &["fullString", "name", "tag", "string"])
                            .map(py_str)
                            .unwrap_or_default();
                        let t_cat_raw = or_chain(obj, &["tagType", "category", "type"])
                            .map(py_str)
                            .unwrap_or_else(|| "general".to_string());
                        let t_cat_clean = t_cat_raw.trim().to_lowercase();
                        let mut t_cat = if matches!(t_cat_clean.as_str(), "none" | "null" | "") {
                            "general".to_string()
                        } else {
                            t_cat_clean
                        };
                        if !["artist", "character", "copyright", "general", "meta"]
                            .contains(&t_cat.as_str())
                        {
                            t_cat = "general".to_string();
                        }
                        if !t_name.trim().is_empty() {
                            let name_clean = html_unescape(t_name.trim());
                            if !name_clean.is_empty() && seen.insert(name_clean.to_lowercase()) {
                                tags.push((name_clean, Some(t_cat)));
                            }
                        }
                    } else {
                        let cleaned = html_unescape(py_str(item).trim());
                        if !cleaned.is_empty() && seen.insert(cleaned.to_lowercase()) {
                            tags.push((cleaned, Some("general".to_string())));
                        }
                    }
                }
            }
            Value::String(s) => {
                for tag_name in s.split_whitespace() {
                    let cleaned = html_unescape(tag_name.trim());
                    if !cleaned.is_empty() && seen.insert(cleaned.to_lowercase()) {
                        tags.push((cleaned, Some("general".to_string())));
                    }
                }
            }
            _ => {}
        }
    }
    out.tags = tags;

    // rating
    if let Some(raw_rating) = data.get("rating") {
        if !raw_rating.is_null() && !py_str(raw_rating).trim().is_empty() {
            let clean = py_str(raw_rating).trim().to_lowercase();
            out.rating = Some(gallery_rating_map(&clean).to_string());
        }
    }
    if out.rating.is_none() {
        let post_url = or_chain(data, &["postURL", "post_url"])
            .map(py_str)
            .unwrap_or_default()
            .to_lowercase();
        if post_url.contains("safebooru") {
            out.rating = Some("safe".to_string());
        }
    }

    // source
    if let Some(src) = or_chain(
        data,
        &[
            "postURL",
            "post_url",
            "source",
            "sources",
            "booru_url",
            "fileURL",
            "file_url",
            "sampleURL",
        ],
    ) {
        let src = match src {
            Value::Array(arr) if !arr.is_empty() => &arr[0],
            other => other,
        };
        if let Some(s) = src.as_str() {
            let t = s.trim();
            if !t.is_empty() {
                out.source = Some(html_unescape(t));
            }
        }
    }

    // description
    if let Some(commentary) = data.get("artist_commentary") {
        if let Some(obj) = commentary.as_object() {
            let mut parts: Vec<String> = Vec::new();
            let title = or_chain(obj, &["translated_title", "original_title"]);
            if let Some(t) = title {
                if py_truthy(t) {
                    let s = py_str(t).trim().to_string();
                    if !s.is_empty() {
                        parts.push(s);
                    }
                }
            }
            let trans_desc = obj.get("translated_description");
            if let Some(td) = trans_desc {
                if py_truthy(td) {
                    let s = py_str(td).trim().to_string();
                    if !s.is_empty() {
                        parts.push(s);
                    }
                }
            }
            let orig_desc = obj.get("original_description");
            if let Some(od) = orig_desc {
                if py_truthy(od) {
                    let s = py_str(od).trim().to_string();
                    if !s.is_empty() && Some(od) != trans_desc {
                        parts.push(s);
                    }
                }
            }
            if !parts.is_empty() {
                out.description = Some(html_unescape(&parts.join("\n\n")));
            }
        } else if let Some(s) = commentary.as_str() {
            if !s.trim().is_empty() {
                out.description = Some(html_unescape(s.trim()));
            }
        }
    }
    if out.description.is_none() {
        if let Some(desc) = or_chain(data, &["description", "notes", "commentary", "caption"]) {
            if let Some(s) = desc.as_str() {
                let t = s.trim();
                if !t.is_empty() {
                    out.description = Some(html_unescape(t));
                }
            }
        }
    }

    // pools
    if let Some(raw) = or_chain(data, &["pools", "pool", "folder"]) {
        match raw {
            Value::Array(arr) => {
                for p in arr {
                    if let Some(s) = p.as_str() {
                        let t = s.trim();
                        if !t.is_empty() {
                            out.pool_names.push(t.to_string());
                        }
                    }
                }
            }
            Value::String(s) => {
                let t = s.trim();
                if !t.is_empty() {
                    out.pool_names.push(t.to_string());
                }
            }
            _ => {}
        }
    }

    // date
    let mut raw_val: Option<&Value> = data
        .get("postDate")
        .filter(|v| !v.is_null() && !py_str(v).trim().is_empty());
    if raw_val.is_none() {
        for key in ["created_at", "date", "uploaded_at", "timestamp"] {
            if let Some(val) = data.get(key) {
                if !val.is_null() && !py_str(val).trim().is_empty() {
                    raw_val = Some(val);
                    break;
                }
            }
        }
    }
    if let Some(val) = raw_val {
        if let Some(dt) = parse_candidate_datetime(val) {
            out.date = Some(iso_date(&dt));
        } else if let Some(raw_iso) = parse_booru_date(val) {
            if let Some(dt) = parse_candidate_datetime(&Value::String(raw_iso)) {
                out.date = Some(iso_date(&dt));
            }
        }
    }
    out
}

// ---------------------------------------------------------------------------
// EXIF / XMP parser
// ---------------------------------------------------------------------------

const RDF_NS: &str = "http://www.w3.org/1999/02/22-rdf-syntax-ns#";
const DEFAULT_DATE_KEYS: &[&str] = &[
    "date",
    "created_at",
    "upload_date",
    "uploaded_at",
    "timestamp",
    "datetime",
    "creation_time",
    "creationtime",
    "postdate",
];

fn is_image_path(path: &Path) -> bool {
    let ext = path
        .extension()
        .map(|e| e.to_string_lossy().to_lowercase())
        .unwrap_or_default();
    [
        "jpg", "jpeg", "png", "gif", "webp", "avif", "jxl", "bmp", "tiff", "tif", "heic", "heif",
    ]
    .contains(&ext.as_str())
}

fn find_xmp_sidecar(media_path: &Path, siblings: &[(String, Vec<u8>)]) -> Option<usize> {
    let media_name = media_path.file_name()?.to_string_lossy().to_lowercase();
    let media_stem = media_path.file_stem()?.to_string_lossy().to_lowercase();
    let exact = format!("{}.xmp", media_name);
    let stem = format!("{}.xmp", media_stem);
    for (i, (name, _)) in siblings.iter().enumerate() {
        if name.to_lowercase() == exact {
            return Some(i);
        }
    }
    for (i, (name, _)) in siblings.iter().enumerate() {
        let n = name.to_lowercase();
        if n == stem && n != exact {
            return Some(i);
        }
    }
    None
}

// ---- tiny XML-ish tree parser (namespace-prefix aware, no external deps) ----

#[derive(Debug, Clone)]
struct XmlNode {
    local: String,
    ns_uri: String,
    attrs: Vec<(String, String)>, // (local attr name as written after ':', unescaped value)
    text: String,
    saw_child: bool,
    children: Vec<XmlNode>,
}

fn split_qname(name: &str) -> (Option<String>, String) {
    match name.split_once(':') {
        Some((p, l)) => (Some(p.to_string()), l.to_string()),
        None => (None, name.to_string()),
    }
}

fn parse_xml_nodes(input: &str) -> Vec<XmlNode> {
    let bytes = input.as_bytes();
    let mut roots: Vec<XmlNode> = Vec::new();
    let mut base_ns: HashMap<String, String> = HashMap::new();
    base_ns.insert("xml".into(), "http://www.w3.org/XML/1998/namespace".into());
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'<' {
            if input[i..].starts_with("<!--") {
                if let Some(end) = input[i + 4..].find("-->") {
                    i += 4 + end + 3;
                    continue;
                }
                break;
            }
            if input[i..].starts_with("<?") {
                if let Some(end) = input[i + 2..].find("?>") {
                    i += 2 + end + 2;
                    continue;
                }
                break;
            }
            if input[i..].starts_with("<!") {
                if let Some(end) = input[i + 2..].find('>') {
                    i += 2 + end + 1;
                    continue;
                }
                break;
            }
            if input[i..].starts_with("</") {
                if let Some(end) = input[i + 2..].find('>') {
                    i += 2 + end + 1;
                    continue;
                }
                break;
            }
            let Some(gt_rel) = input[i..].find('>') else {
                break;
            };
            let mut tag_body = &input[i + 1..i + gt_rel];
            let self_closing = tag_body.trim_end().ends_with('/');
            if self_closing {
                tag_body = tag_body.trim_end();
                tag_body = &tag_body[..tag_body.len() - 1];
            }
            let (raw_name, attrs_raw) = parse_tag_head(tag_body);
            let mut ns = base_ns.clone();
            for (an, av) in &attrs_raw {
                if an == "xmlns" {
                    ns.insert(String::new(), av.clone());
                } else if let Some(prefix) = an.strip_prefix("xmlns:") {
                    ns.insert(prefix.to_string(), av.clone());
                }
            }
            let after_tag = i + gt_rel + 1;
            if self_closing {
                roots.push(build_node(raw_name, &attrs_raw, &ns));
                i = after_tag;
            } else {
                let (node, next_i) = parse_element(input, raw_name, attrs_raw, &ns, after_tag);
                roots.push(node);
                i = next_i;
            }
        } else {
            let next_lt = input[i..].find('<').map(|n| i + n).unwrap_or(bytes.len());
            i = next_lt;
        }
    }
    roots
}

fn parse_tag_head(tag_body: &str) -> (&str, Vec<(String, String)>) {
    let tb = tag_body.as_bytes();
    let mut p = 0usize;
    while p < tb.len() && !tb[p].is_ascii_whitespace() {
        p += 1;
    }
    let raw_name = &tag_body[..p];
    let mut attrs_raw: Vec<(String, String)> = Vec::new();
    while p < tb.len() {
        while p < tb.len() && tb[p].is_ascii_whitespace() {
            p += 1;
        }
        if p >= tb.len() {
            break;
        }
        let start = p;
        while p < tb.len() && !tb[p].is_ascii_whitespace() && tb[p] != b'=' && tb[p] != b'/' {
            p += 1;
        }
        let aname = tag_body[start..p].to_string();
        if aname.is_empty() {
            p += 1;
            continue;
        }
        while p < tb.len() && tb[p].is_ascii_whitespace() {
            p += 1;
        }
        let mut aval = String::new();
        if p < tb.len() && tb[p] == b'=' {
            p += 1;
            while p < tb.len() && tb[p].is_ascii_whitespace() {
                p += 1;
            }
            if p < tb.len() && (tb[p] == b'"' || tb[p] == b'\'') {
                let q = tb[p];
                p += 1;
                let vs = p;
                while p < tb.len() && tb[p] != q {
                    p += 1;
                }
                aval = html_unescape(&tag_body[vs..p]);
                if p < tb.len() {
                    p += 1;
                }
            } else {
                let vs = p;
                while p < tb.len() && !tb[p].is_ascii_whitespace() && tb[p] != b'/' {
                    p += 1;
                }
                aval = html_unescape(&tag_body[vs..p]);
            }
        }
        attrs_raw.push((aname, aval));
    }
    (raw_name, attrs_raw)
}

fn resolve_node_name(raw_name: &str, ns: &HashMap<String, String>) -> (String, String) {
    let (prefix, local) = split_qname(raw_name);
    let ns_uri = match &prefix {
        Some(pfx) => ns.get(pfx).cloned().unwrap_or_default(),
        None => ns.get("").cloned().unwrap_or_default(),
    };
    (local, ns_uri)
}

fn build_node(
    raw_name: &str,
    attrs_raw: &[(String, String)],
    ns: &HashMap<String, String>,
) -> XmlNode {
    let (local, ns_uri) = resolve_node_name(raw_name, ns);
    let attrs: Vec<(String, String)> = attrs_raw
        .iter()
        .filter(|(an, _)| an != "xmlns" && !an.starts_with("xmlns:"))
        .map(|(an, av)| {
            let (_ap, al) = split_qname(an);
            (al, av.clone())
        })
        .collect();
    XmlNode {
        local,
        ns_uri,
        attrs,
        text: String::new(),
        saw_child: false,
        children: Vec::new(),
    }
}

fn parse_element(
    input: &str,
    raw_name: &str,
    attrs_raw: Vec<(String, String)>,
    parent_ns: &HashMap<String, String>,
    start: usize,
) -> (XmlNode, usize) {
    let mut ns = parent_ns.clone();
    for (an, av) in &attrs_raw {
        if an == "xmlns" {
            ns.insert(String::new(), av.clone());
        } else if let Some(prefix) = an.strip_prefix("xmlns:") {
            ns.insert(prefix.to_string(), av.clone());
        }
    }
    let mut node = build_node(raw_name, &attrs_raw, &ns);
    let bytes = input.as_bytes();
    let mut i = start;
    while i < bytes.len() {
        if bytes[i] == b'<' {
            if input[i..].starts_with("<!--") {
                if let Some(end) = input[i + 4..].find("-->") {
                    i += 4 + end + 3;
                    continue;
                }
                break;
            }
            if input[i..].starts_with("<?") {
                if let Some(end) = input[i + 2..].find("?>") {
                    i += 2 + end + 2;
                    continue;
                }
                break;
            }
            if input[i..].starts_with("<![CDATA[") {
                if let Some(end) = input[i + 9..].find("]]>") {
                    if !node.saw_child {
                        node.text.push_str(&input[i + 9..i + 9 + end]);
                    }
                    i += 9 + end + 3;
                    continue;
                }
                break;
            }
            if input[i..].starts_with("<!") {
                if let Some(end) = input[i + 2..].find('>') {
                    i += 2 + end + 1;
                    continue;
                }
                break;
            }
            if input[i..].starts_with("</") {
                if let Some(end) = input[i + 2..].find('>') {
                    i += 2 + end + 1;
                }
                return (node, i);
            }
            let Some(gt_rel) = input[i..].find('>') else {
                break;
            };
            let mut tag_body = &input[i + 1..i + gt_rel];
            let self_closing = tag_body.trim_end().ends_with('/');
            if self_closing {
                tag_body = tag_body.trim_end();
                tag_body = &tag_body[..tag_body.len() - 1];
            }
            let (child_raw_name, child_attrs) = parse_tag_head(tag_body);
            let after_tag = i + gt_rel + 1;
            if self_closing {
                let mut child_ns = ns.clone();
                for (an, av) in &child_attrs {
                    if an == "xmlns" {
                        child_ns.insert(String::new(), av.clone());
                    } else if let Some(prefix) = an.strip_prefix("xmlns:") {
                        child_ns.insert(prefix.to_string(), av.clone());
                    }
                }
                node.saw_child = true;
                node.children
                    .push(build_node(child_raw_name, &child_attrs, &child_ns));
                i = after_tag;
            } else {
                let (child, next_i) =
                    parse_element(input, child_raw_name, child_attrs, &ns, after_tag);
                node.saw_child = true;
                node.children.push(child);
                i = next_i;
            }
            continue;
        }
        let next_lt = input[i..].find('<').map(|n| i + n).unwrap_or(bytes.len());
        if !node.saw_child {
            node.text.push_str(&html_unescape(&input[i..next_lt]));
        }
        i = next_lt;
    }
    (node, i)
}

fn walk_nodes<'a>(nodes: &'a [XmlNode], out: &mut Vec<&'a XmlNode>) {
    for n in nodes {
        out.push(n);
        walk_nodes(&n.children, out);
    }
}

fn strip_xpacket_content(xmp: &str) -> String {
    let mut out = String::new();
    let mut rest = xmp;
    loop {
        let Some(start) = rest.find("<?xpacket") else {
            out.push_str(rest);
            break;
        };
        out.push_str(&rest[..start]);
        let after = &rest[start + 2..];
        match after.find("?>") {
            Some(end) => rest = &after[end + 2..],
            None => break,
        }
    }
    out.trim().to_string()
}

fn xmp_parse_tag_string(
    val: &str,
    category: &str,
    tags: &mut Vec<(String, Option<String>)>,
    seen: &mut HashMap<String, usize>,
) {
    if val.is_empty() {
        return;
    }
    let parts: Vec<&str> = if val.contains(';') {
        val.split(';').collect()
    } else if val.contains('\n') {
        val.split('\n').collect()
    } else if val.contains(',') {
        val.split(',').collect()
    } else {
        val.split_whitespace().collect()
    };
    for p in parts {
        let cleaned = html_unescape(p.trim());
        if cleaned.is_empty() {
            continue;
        }
        let norm = collapse_ws_to_underscore(&cleaned);
        let low = norm.to_lowercase();
        match seen.entry(low) {
            Entry::Vacant(e) => {
                e.insert(tags.len());
                tags.push((norm, Some(category.to_string())));
            }
            Entry::Occupied(e) => {
                if category != "general" {
                    tags[*e.get()].1 = Some(category.to_string());
                }
            }
        }
    }
}

fn extract_li_or_text(node: &XmlNode) -> Vec<String> {
    let mut items = Vec::new();
    fn collect(n: &XmlNode, items: &mut Vec<String>) {
        if n.local == "li" {
            let t = n.text.trim();
            if !t.is_empty() {
                items.push(t.to_string());
            }
        }
        for c in &n.children {
            collect(c, items);
        }
    }
    collect(node, &mut items);
    if items.is_empty() {
        let t = node.text.trim();
        if !t.is_empty() {
            items.push(t.to_string());
        }
    }
    items
}

fn extract_xmp_dates(nodes: &[XmlNode]) -> (Vec<DateTime<Utc>>, Vec<DateTime<Utc>>) {
    let mut created = Vec::new();
    let mut modified = Vec::new();
    let mut flat = Vec::new();
    walk_nodes(nodes, &mut flat);
    for node in flat {
        for (an, av) in &node.attrs {
            let k = an.to_lowercase();
            if matches!(
                k.as_str(),
                "createdate" | "datecreated" | "datetimeoriginal" | "earliestdate"
            ) {
                if let Some(dt) = parse_candidate_datetime(&Value::String(av.clone())) {
                    created.push(dt);
                }
            } else if matches!(k.as_str(), "modifydate" | "metadatadate") {
                if let Some(dt) = parse_candidate_datetime(&Value::String(av.clone())) {
                    modified.push(dt);
                }
            }
        }
        let name = node.local.to_lowercase();
        if matches!(
            name.as_str(),
            "createdate" | "datecreated" | "datetimeoriginal" | "earliestdate"
        ) {
            let t = node.text.trim();
            if !t.is_empty() {
                if let Some(dt) = parse_candidate_datetime(&Value::String(t.to_string())) {
                    created.push(dt);
                }
            }
        } else if matches!(name.as_str(), "modifydate" | "metadatadate") {
            let t = node.text.trim();
            if !t.is_empty() {
                if let Some(dt) = parse_candidate_datetime(&Value::String(t.to_string())) {
                    modified.push(dt);
                }
            }
        }
    }
    (created, modified)
}

fn parse_xmp_content(xmp_content: &str) -> ParsedSidecar {
    let mut out = ParsedSidecar::default();
    let cleaned = strip_xpacket_content(xmp_content);
    if cleaned.is_empty() {
        return out;
    }
    let roots = parse_xml_nodes(&cleaned);
    let mut tags: Vec<(String, Option<String>)> = Vec::new();
    let mut seen: HashMap<String, usize> = HashMap::new();
    let mut rating: Option<String> = None;
    let mut source: Option<String> = None;
    let mut description: Option<String> = None;
    let mut flat = Vec::new();
    walk_nodes(&roots, &mut flat);
    for node in flat {
        // Attributes on every element.
        for (attr_local, attr_val) in &node.attrs {
            if attr_val.is_empty() {
                continue;
            }
            let a_name = attr_local.to_lowercase();
            match a_name.as_str() {
                "subject"
                | "tags"
                | "keywords"
                | "lastkeyw"
                | "hierarchicalsubject"
                | "cataloguesets" => {
                    xmp_parse_tag_string(attr_val, "general", &mut tags, &mut seen);
                }
                "creator" | "author" | "artist" | "byline" | "photographer" => {
                    xmp_parse_tag_string(attr_val, "artist", &mut tags, &mut seen);
                }
                "character" | "characters" | "personinimage" | "persons" => {
                    xmp_parse_tag_string(attr_val, "character", &mut tags, &mut seen);
                }
                "copyright" | "series" => {
                    xmp_parse_tag_string(attr_val, "copyright", &mut tags, &mut seen);
                }
                "rating" | "urgency" => {
                    if rating.is_none() {
                        rating = Some(
                            gallery_rating_map(attr_val.trim().to_lowercase().as_str()).to_string(),
                        );
                    }
                }
                "source" | "url" | "identifier" | "webstatement" => {
                    let v = html_unescape(attr_val.trim());
                    if source.is_none() && !v.is_empty() {
                        source = Some(v);
                    }
                }
                "description" | "comment" | "usercomment" | "caption" | "imagedescription"
                    if description.is_none() =>
                {
                    let v = html_unescape(attr_val.trim());
                    if !v.is_empty() {
                        description = Some(v);
                    }
                }
                _ => {}
            }
        }
        if node.ns_uri == RDF_NS
            && matches!(
                node.local.to_lowercase().as_str(),
                "description" | "rdf" | "bag" | "seq" | "alt"
            )
        {
            continue;
        }
        let name = node.local.to_lowercase();
        match name.as_str() {
            "subject"
            | "tags"
            | "keywords"
            | "lastkeyw"
            | "hierarchicalsubject"
            | "cataloguesets" => {
                for val in extract_li_or_text(node) {
                    xmp_parse_tag_string(&val, "general", &mut tags, &mut seen);
                }
            }
            "creator" | "author" | "artist" | "byline" | "photographer" => {
                for val in extract_li_or_text(node) {
                    xmp_parse_tag_string(&val, "artist", &mut tags, &mut seen);
                }
            }
            "character" | "characters" | "personinimage" | "persons" => {
                for val in extract_li_or_text(node) {
                    xmp_parse_tag_string(&val, "character", &mut tags, &mut seen);
                }
            }
            "copyright" | "series" => {
                for val in extract_li_or_text(node) {
                    xmp_parse_tag_string(&val, "copyright", &mut tags, &mut seen);
                }
            }
            "rating" | "urgency" => {
                if rating.is_none() {
                    let values = extract_li_or_text(node);
                    if let Some(v) = values.first() {
                        rating =
                            Some(gallery_rating_map(v.trim().to_lowercase().as_str()).to_string());
                    }
                }
            }
            "source" | "url" | "identifier" | "webstatement" => {
                if source.is_none() {
                    let values = extract_li_or_text(node);
                    if let Some(v) = values.first() {
                        let v = html_unescape(v.trim());
                        if !v.is_empty() {
                            source = Some(v);
                        }
                    }
                }
            }
            "description" | "comment" | "usercomment" | "caption" | "imagedescription"
                if description.is_none() =>
            {
                let values = extract_li_or_text(node);
                if !values.is_empty() {
                    let v = html_unescape(values.join("\n").trim());
                    if !v.is_empty() {
                        description = Some(v);
                    }
                }
            }
            _ => {}
        }
    }
    let (created, _modified) = extract_xmp_dates(&roots);
    let earliest = created.into_iter().min();
    out.tags = tags;
    out.rating = rating.filter(|s| !s.is_empty());
    out.source = source.filter(|s| !s.is_empty());
    out.description = description.filter(|s| !s.is_empty());
    out.date = earliest.map(|d| iso_date(&d));
    out
}

// ---- embedded metadata (PNG chunks / EXIF JSON dicts / embedded XMP) ----

fn date_and_candidate_keys(field_map: &Value) -> (HashSet<String>, HashSet<String>) {
    let candidate_base = [
        "tags",
        "keywords",
        "xpkeywords",
        "rating",
        "source",
        "description",
        "comment",
        "usercomment",
        "creator",
        "artist",
        "author",
        "post_url",
        "url",
        "identifier",
    ];
    let mut candidates: HashSet<String> = candidate_base.iter().map(|s| s.to_string()).collect();
    let mut dates: HashSet<String> = DEFAULT_DATE_KEYS.iter().map(|s| s.to_string()).collect();
    if let Some(obj) = field_map.as_object() {
        for (category, key_list) in obj {
            let Some(arr) = key_list.as_array() else {
                continue;
            };
            for k in arr {
                let Some(s) = k.as_str() else { continue };
                if category == "date" {
                    dates.insert(s.to_lowercase());
                } else {
                    candidates.insert(s.to_lowercase());
                }
            }
        }
    }
    (candidates, dates)
}

fn has_embedded_structured_metadata(media_path: &Path, field_map: &Value) -> bool {
    let (candidate_keys, date_keys) = date_and_candidate_keys(field_map);
    let chunks = parse_png_text_ordered(media_path);
    for (key, val) in &chunks {
        let k_low = key.to_lowercase();
        if (k_low == "xmp" || k_low == "xml:com.adobe.xmp")
            && (val.contains("<rdf:RDF") || val.contains("<x:xmpmeta"))
        {
            return true;
        }
        if candidate_keys.contains(&k_low) || date_keys.contains(&k_low) {
            return true;
        }
        let val_stripped = val.trim();
        if val_stripped.starts_with('{') {
            if let Ok(Value::Object(parsed)) = serde_json::from_str::<Value>(val_stripped) {
                if parsed.keys().any(|pk| {
                    let lower = pk.to_lowercase();
                    candidate_keys.contains(&lower) || date_keys.contains(&lower)
                }) {
                    return true;
                }
            }
        } else if candidate_keys.iter().any(|ck| k_low.contains(ck)) {
            return true;
        }
    }
    for packet in embedded_xmp_packets(media_path) {
        let text = String::from_utf8_lossy(&packet).into_owned();
        if text.contains("<rdf:RDF") || text.contains("<x:xmpmeta") {
            return true;
        }
    }
    let exif = embedded_exif_tags(media_path);
    for raw in exif.values() {
        let Some(decoded) = decode_exif_value(raw) else {
            continue;
        };
        let d_str = decoded.trim();
        if d_str.is_empty() {
            continue;
        }
        if d_str.starts_with('{') {
            if let Ok(Value::Object(parsed)) = serde_json::from_str::<Value>(d_str) {
                if parsed.keys().any(|pk| {
                    let lower = pk.to_lowercase();
                    candidate_keys.contains(&lower) || date_keys.contains(&lower)
                }) {
                    return true;
                }
            }
        } else if candidate_keys
            .iter()
            .any(|ck| d_str.to_lowercase().contains(ck))
        {
            return true;
        }
    }
    false
}

fn decode_exif_value(raw: &str) -> Option<String> {
    if let Some(hexpart) = raw.strip_prefix("bytes:") {
        let bytes: Vec<u8> = (0..hexpart.len())
            .step_by(2)
            .filter_map(|i| {
                hexpart
                    .get(i..i + 2)
                    .and_then(|s| u8::from_str_radix(s, 16).ok())
            })
            .collect();
        decode_exif_user_comment_bytes(&bytes)
    } else {
        decode_exif_user_comment_str(raw)
    }
}

#[derive(Default)]
struct DictResult {
    rating: Option<String>,
    source: Option<String>,
    description: Option<String>,
    date: Option<String>,
}

fn field_map_keys(field_map: &Value, category: &str) -> Vec<String> {
    field_map
        .get(category)
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(Value::as_str)
                .map(|s| s.to_string())
                .collect()
        })
        .unwrap_or_default()
}

fn get_mapped_field(
    data: &Map<String, Value>,
    primary_keys: &[&str],
    mapped_keys: &[String],
) -> Option<Value> {
    for k in primary_keys {
        if let Some(v) = data.get(*k) {
            if !v.is_null() {
                return Some(v.clone());
            }
        }
    }
    for k in mapped_keys {
        if let Some(v) = data.get(k) {
            if !v.is_null() {
                return Some(v.clone());
            }
        }
    }
    let mut data_lower: HashMap<String, &Value> = HashMap::new();
    for (k, v) in data {
        if !v.is_null() {
            data_lower.insert(k.to_lowercase(), v);
        }
    }
    for k in primary_keys {
        if let Some(v) = data_lower.get(&k.to_lowercase()) {
            return Some((*v).clone());
        }
    }
    for k in mapped_keys {
        if let Some(v) = data_lower.get(&k.to_lowercase()) {
            return Some((*v).clone());
        }
    }
    None
}

fn extract_from_dict(
    data: &Map<String, Value>,
    field_map: &Value,
    tags: &mut Vec<(String, Option<String>)>,
    seen_tags: &mut HashSet<String>,
) -> DictResult {
    let mut res = DictResult::default();
    // Tags
    let raw_tags = get_mapped_field(
        data,
        &["tags", "keywords", "XPKeywords", "dc:subject"],
        &field_map_keys(field_map, "tags"),
    );
    if let Some(raw_tags) = raw_tags.filter(py_truthy) {
        match &raw_tags {
            Value::Array(arr) => {
                for item in arr {
                    if let Some(obj) = item.as_object() {
                        let t_name = match obj.get("name") {
                            Some(v) => html_unescape(py_str(v).trim()),
                            None => html_unescape(""),
                        };
                        let t_cat = match obj.get("category") {
                            Some(v) => {
                                let s = py_str(v).trim().to_string();
                                if s.is_empty() {
                                    "general".to_string()
                                } else {
                                    s
                                }
                            }
                            None => "general".to_string(),
                        };
                        if !t_name.is_empty() {
                            let norm = collapse_ws_to_underscore(&t_name);
                            if seen_tags.insert(norm.to_lowercase()) {
                                tags.push((norm, Some(t_cat)));
                            }
                        }
                    } else {
                        let cleaned = html_unescape(py_str(item).trim());
                        if !cleaned.is_empty() {
                            let norm = collapse_ws_to_underscore(&cleaned);
                            if seen_tags.insert(norm.to_lowercase()) {
                                tags.push((norm, Some("general".to_string())));
                            }
                        }
                    }
                }
            }
            Value::String(s) => {
                let parts: Vec<&str> = if s.contains(';') {
                    s.split(';').collect()
                } else if s.contains('\n') {
                    s.split('\n').collect()
                } else if s.contains(',') {
                    s.split(',').collect()
                } else {
                    s.split_whitespace().collect()
                };
                for t in parts {
                    let cleaned = html_unescape(t.trim());
                    if !cleaned.is_empty() {
                        let norm = collapse_ws_to_underscore(&cleaned);
                        if seen_tags.insert(norm.to_lowercase()) {
                            tags.push((norm, Some("general".to_string())));
                        }
                    }
                }
            }
            _ => {}
        }
    }
    // Creator / artist
    let raw_creator = get_mapped_field(
        data,
        &["creator", "artist", "author", "byline", "photographer"],
        &field_map_keys(field_map, "artist"),
    );
    if let Some(raw_creator) = raw_creator.filter(py_truthy) {
        match &raw_creator {
            Value::Array(arr) => {
                for item in arr {
                    let cleaned = html_unescape(py_str(item).trim());
                    if !cleaned.is_empty() {
                        let norm = collapse_ws_to_underscore(&cleaned);
                        if seen_tags.insert(norm.to_lowercase()) {
                            tags.push((norm, Some("artist".to_string())));
                        }
                    }
                }
            }
            Value::String(s) => {
                let cleaned = html_unescape(s.trim());
                if !cleaned.is_empty() {
                    let norm = collapse_ws_to_underscore(&cleaned);
                    if seen_tags.insert(norm.to_lowercase()) {
                        tags.push((norm, Some("artist".to_string())));
                    }
                }
            }
            _ => {}
        }
    }
    // Rating
    let raw_rating = get_mapped_field(
        data,
        &["rating", "Rating", "xmp:Rating", "urgency"],
        &field_map_keys(field_map, "rating"),
    );
    if let Some(raw_rating) = raw_rating.filter(py_truthy) {
        let clean = py_str(&raw_rating).trim().to_lowercase();
        res.rating = Some(gallery_rating_map(&clean).to_string());
    }
    // Source
    let raw_source = get_mapped_field(
        data,
        &[
            "source",
            "post_url",
            "dc:description",
            "ImageDescription",
            "url",
            "identifier",
        ],
        &field_map_keys(field_map, "source"),
    );
    if let Some(s) = raw_source.and_then(|v| v.as_str().map(|s| s.to_string())) {
        let t = s.trim();
        if !t.is_empty() {
            res.source = Some(html_unescape(t));
        }
    }
    // Description
    let raw_desc = get_mapped_field(
        data,
        &[
            "description",
            "Description",
            "comment",
            "UserComment",
            "caption",
        ],
        &field_map_keys(field_map, "description"),
    );
    if let Some(s) = raw_desc.and_then(|v| v.as_str().map(|s| s.to_string())) {
        let t = s.trim();
        if !t.is_empty() {
            res.description = Some(html_unescape(t));
        }
    }
    // Date
    let raw_date = get_mapped_field(data, DEFAULT_DATE_KEYS, &field_map_keys(field_map, "date"));
    if let Some(v) = raw_date {
        if !py_str(&v).trim().is_empty() {
            if let Some(dt) = parse_candidate_datetime(&v) {
                res.date = Some(iso_date(&dt));
            }
        }
    }
    res
}

fn parse_embedded_metadata(media_path: &Path, field_map: &Value) -> ParsedSidecar {
    let mut out = ParsedSidecar::default();
    let mut tags: Vec<(String, Option<String>)> = Vec::new();
    let mut seen_tags: HashSet<String> = HashSet::new();
    let mut rating: Option<String> = None;
    let mut source: Option<String> = None;
    let mut description: Option<String> = None;
    let mut date: Option<String> = None;

    // 1. PNG text chunks (and JPEG EXIF values)
    let chunks = parse_png_text_ordered(media_path);
    if !chunks.is_empty() {
        let mut info_map: Map<String, Value> = Map::new();
        for (k, v) in &chunks {
            info_map.insert(k.clone(), Value::String(v.clone()));
        }
        let res_info = extract_from_dict(&info_map, field_map, &mut tags, &mut seen_tags);
        if rating.is_none() && res_info.rating.is_some() {
            rating = res_info.rating;
        }
        if source.is_none() && res_info.source.is_some() {
            source = res_info.source;
        }
        if description.is_none() && res_info.description.is_some() {
            description = res_info.description;
        }
        if date.is_none() && res_info.date.is_some() {
            date = res_info.date;
        }
        for (key, val) in &chunks {
            let k_low = key.to_lowercase();
            if k_low == "xmp" || k_low == "xml:com.adobe.xmp" {
                let parsed_xmp = parse_xmp_content(val);
                if !parsed_xmp.tags.is_empty() {
                    for t in parsed_xmp.tags {
                        if seen_tags.insert(t.0.to_lowercase()) {
                            tags.push(t);
                        }
                    }
                }
                if rating.is_none() && parsed_xmp.rating.is_some() {
                    rating = parsed_xmp.rating;
                }
                if source.is_none() && parsed_xmp.source.is_some() {
                    source = parsed_xmp.source;
                }
                if description.is_none() && parsed_xmp.description.is_some() {
                    description = parsed_xmp.description;
                }
            }
            let val_stripped = val.trim();
            if val_stripped.starts_with('{') {
                if let Ok(Value::Object(parsed_json)) = serde_json::from_str::<Value>(val_stripped)
                {
                    let res = extract_from_dict(&parsed_json, field_map, &mut tags, &mut seen_tags);
                    if rating.is_none() && res.rating.is_some() {
                        rating = res.rating;
                    }
                    if source.is_none() && res.source.is_some() {
                        source = res.source;
                    }
                    if description.is_none() && res.description.is_some() {
                        description = res.description;
                    }
                    if date.is_none() && res.date.is_some() {
                        date = res.date;
                    }
                }
            }
        }
    }
    // 1b. Embedded XMP packets from non-PNG containers (JPEG APP1, WebP
    // `XMP `) plus any PNG XMP not already merged above. Same extraction
    // as sidecar/PNG-chunk XMP; deduped through `seen_tags`.
    for packet in embedded_xmp_packets(media_path) {
        let text = String::from_utf8_lossy(&packet).into_owned();
        let parsed_xmp = parse_xmp_content(&text);
        for t in parsed_xmp.tags {
            if seen_tags.insert(t.0.to_lowercase()) {
                tags.push(t);
            }
        }
        if rating.is_none() && parsed_xmp.rating.is_some() {
            rating = parsed_xmp.rating;
        }
        if source.is_none() && parsed_xmp.source.is_some() {
            source = parsed_xmp.source;
        }
        if description.is_none() && parsed_xmp.description.is_some() {
            description = parsed_xmp.description;
        }
        if date.is_none() && parsed_xmp.date.is_some() {
            date = parsed_xmp.date;
        }
    }
    // 2. EXIF tags with JSON payloads
    let exif = embedded_exif_tags(media_path);
    for raw in exif.values() {
        let Some(decoded) = decode_exif_value(raw) else {
            continue;
        };
        let trimmed = decoded.trim();
        if trimmed.starts_with('{') {
            if let Ok(Value::Object(parsed_json)) = serde_json::from_str::<Value>(trimmed) {
                let res = extract_from_dict(&parsed_json, field_map, &mut tags, &mut seen_tags);
                if rating.is_none() && res.rating.is_some() {
                    rating = res.rating;
                }
                if source.is_none() && res.source.is_some() {
                    source = res.source;
                }
                if description.is_none() && res.description.is_some() {
                    description = res.description;
                }
                if date.is_none() && res.date.is_some() {
                    date = res.date;
                }
            }
        }
    }
    // 3. Direct EXIF datetime tags (Original/Digitized/DateTime with
    // companion offsets) as a date fallback when nothing above supplied one.
    if date.is_none() {
        if let Some(dt) = exif_date_from_tags(&exif) {
            date = Some(iso_date(&dt));
        }
    }
    out.tags = tags;
    out.rating = rating;
    out.source = source;
    out.description = description;
    out.date = date;
    out
}

fn exif_xmp_parse(
    media_path: &Path,
    siblings: &[(String, Vec<u8>)],
    field_map: &Value,
) -> ParsedSidecar {
    let mut sidecar_result: Option<ParsedSidecar> = None;
    if let Some(idx) = find_xmp_sidecar(media_path, siblings) {
        let content = String::from_utf8_lossy(&siblings[idx].1).into_owned();
        sidecar_result = Some(parse_xmp_content(&content));
    }
    let mut embedded_result: Option<ParsedSidecar> = None;
    if is_image_path(media_path) {
        embedded_result = Some(parse_embedded_metadata(media_path, field_map));
    }
    let has_content = |p: &ParsedSidecar| -> bool {
        !p.tags.is_empty()
            || p.rating.is_some()
            || p.source.is_some()
            || p.description.is_some()
            || p.date.is_some()
    };
    let sidecar_has = sidecar_result.as_ref().map(&has_content).unwrap_or(false);
    let embedded_has = embedded_result.as_ref().map(&has_content).unwrap_or(false);
    if !sidecar_has && !embedded_has {
        return ParsedSidecar::default();
    }
    let side = sidecar_result.filter(|p| has_content(p));
    let emb = embedded_result.filter(|p| has_content(p));
    let mut out = ParsedSidecar::default();
    let take_tags = side.as_ref().map(|s| !s.tags.is_empty()).unwrap_or(false);
    if take_tags {
        out.tags = side.as_ref().unwrap().tags.clone();
    } else if let Some(e) = &emb {
        out.tags = e.tags.clone();
    }
    out.rating = side
        .as_ref()
        .and_then(|s| s.rating.clone())
        .or_else(|| emb.as_ref().and_then(|e| e.rating.clone()));
    out.source = side
        .as_ref()
        .and_then(|s| s.source.clone())
        .or_else(|| emb.as_ref().and_then(|e| e.source.clone()));
    out.description = side
        .as_ref()
        .and_then(|s| s.description.clone())
        .or_else(|| emb.as_ref().and_then(|e| e.description.clone()));
    out.date = side
        .as_ref()
        .and_then(|s| s.date.clone())
        .or_else(|| emb.as_ref().and_then(|e| e.date.clone()));
    out
}

// ---------------------------------------------------------------------------
// Factory
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum ParserKind {
    GalleryDl,
    LoliSnatcher,
    ExifXmp,
}

impl ParserKind {
    fn name(self) -> &'static str {
        match self {
            ParserKind::GalleryDl => "gallery-dl",
            ParserKind::LoliSnatcher => "LoliSnatcher",
            ParserKind::ExifXmp => "EXIF/XMP",
        }
    }
    fn class_name(self) -> &'static str {
        match self {
            ParserKind::GalleryDl => "GalleryDlParser",
            ParserKind::LoliSnatcher => "LoliSnatcherParser",
            ParserKind::ExifXmp => "ExifXmpParser",
        }
    }
    fn from_key(name: &str) -> Option<ParserKind> {
        match name {
            "GalleryDlParser" => return Some(ParserKind::GalleryDl),
            "LoliSnatcherParser" => return Some(ParserKind::LoliSnatcher),
            "ExifXmpParser" => return Some(ParserKind::ExifXmp),
            _ => {}
        }
        match name.to_lowercase().as_str() {
            "gallery_dl" | "gallery-dl" => Some(ParserKind::GalleryDl),
            "lolisnatcher" => Some(ParserKind::LoliSnatcher),
            "exif_xmp" | "exif" | "xmp" => Some(ParserKind::ExifXmp),
            _ => None,
        }
    }
}

fn get_configured_parsers(enabled: &[String], priority: &[String]) -> Vec<ParserKind> {
    let enabled_set: HashSet<&str> = enabled.iter().map(|s| s.as_str()).collect();
    let mut out: Vec<ParserKind> = Vec::new();
    for name in priority {
        let Some(kind) = ParserKind::from_key(name) else {
            continue;
        };
        if out.contains(&kind) {
            continue;
        }
        if enabled_set.contains(kind.class_name()) || enabled_set.contains(name.as_str()) {
            out.push(kind);
        }
    }
    for name in enabled {
        if let Some(kind) = ParserKind::from_key(name) {
            if !out.contains(&kind) {
                out.push(kind);
            }
        }
    }
    if out.is_empty() {
        out = vec![
            ParserKind::GalleryDl,
            ParserKind::LoliSnatcher,
            ParserKind::ExifXmp,
        ];
    }
    out
}

fn can_handle(
    kind: ParserKind,
    media_path: &Path,
    siblings: &[(String, Vec<u8>)],
    field_map: &Value,
) -> bool {
    match kind {
        ParserKind::GalleryDl => find_gallery_sidecar(media_path, siblings).is_some(),
        ParserKind::LoliSnatcher => find_lolisnatcher_sidecar(media_path, siblings).is_some(),
        ParserKind::ExifXmp => {
            if find_xmp_sidecar(media_path, siblings).is_some() {
                return true;
            }
            is_image_path(media_path) && has_embedded_structured_metadata(media_path, field_map)
        }
    }
}

fn parse_with_kind(
    kind: ParserKind,
    media_path: &Path,
    siblings: &[(String, Vec<u8>)],
    field_map: &Value,
) -> ParsedSidecar {
    match kind {
        ParserKind::GalleryDl => {
            if let Some(idx) = find_gallery_sidecar(media_path, siblings) {
                if let Some(data) = parse_json_dict(&siblings[idx].1) {
                    return gallery_dl_parse(&data);
                }
            }
            ParsedSidecar::default()
        }
        ParserKind::LoliSnatcher => {
            if let Some(idx) = find_lolisnatcher_sidecar(media_path, siblings) {
                if let Some(data) = parse_json_dict(&siblings[idx].1) {
                    return lolisnatcher_parse(&data);
                }
            }
            ParsedSidecar::default()
        }
        ParserKind::ExifXmp => exif_xmp_parse(media_path, siblings, field_map),
    }
}

/// Parse metadata using the configured parser suite. Returns the chosen
/// parser's results with `parser_name` set to that parser's display name
/// (upstream `metadata_source`), or an empty result with `parser_name = None`
/// when no parser can handle the file.
pub(crate) fn parse_sidecars(
    media_path: &Path,
    siblings: &[(String, Vec<u8>)],
    settings: &Settings,
) -> ParsedSidecar {
    let (enabled, priority, field_map) = settings.metadata_parser_settings();
    parse_sidecars_with_config(media_path, siblings, &enabled, &priority, &field_map)
}

fn parse_sidecars_with_config(
    media_path: &Path,
    siblings: &[(String, Vec<u8>)],
    enabled: &[String],
    priority: &[String],
    field_map: &Value,
) -> ParsedSidecar {
    let configured = get_configured_parsers(enabled, priority);
    for kind in configured {
        if can_handle(kind, media_path, siblings, field_map) {
            let mut parsed = parse_with_kind(kind, media_path, siblings, field_map);
            parsed.parser_name = Some(kind.name().to_string());
            return parsed;
        }
    }
    ParsedSidecar::default()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn sib(name: &str, data: Value) -> (String, Vec<u8>) {
        (name.to_string(), serde_json::to_vec(&data).unwrap())
    }

    fn xmp(name: &str, xml: &str) -> (String, Vec<u8>) {
        (name.to_string(), xml.as_bytes().to_vec())
    }

    fn default_config() -> (Vec<String>, Vec<String>, Value) {
        let enabled: Vec<String> = ["GalleryDlParser", "LoliSnatcherParser", "ExifXmpParser"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        let priority = enabled.clone();
        let field_map = json!({
            "tags": ["XPKeywords", "dc:subject", "Keywords", "tags"],
            "rating": ["Rating", "xmp:Rating", "rating"],
            "source": ["dc:description", "ImageDescription", "source"],
            "description": ["UserComment", "Description", "description"]
        });
        (enabled, priority, field_map)
    }

    #[test]
    fn date_colon_normalization_and_bounds() {
        assert_eq!(
            normalize_date_string("2024:05:18 10:14:22"),
            "2024-05-18 10:14:22"
        );
        let dt = parse_candidate_datetime(&json!("2024:05:18 10:14:22")).unwrap();
        assert_eq!(dt.to_rfc3339(), "2024-05-18T10:14:22+00:00");
        assert!(is_zero_date_string("0000:00:00 00:00:00"));
        assert!(is_zero_date_string("0000-00-00"));
        assert!(parse_candidate_datetime(&json!("0000:00:00 00:00:00")).is_none());
        assert!(parse_candidate_datetime(&json!("1970-01-01 00:00:00")).is_none());
        assert!(parse_candidate_datetime(&json!("1904-01-01")).is_none());
        assert!(parse_candidate_datetime(&json!("1969-12-31 23:59:59")).is_none());
        assert!(parse_candidate_datetime(&json!("1970-01-01 00:00:01")).is_some());
        let future = (Utc::now() + chrono::Duration::days(2)).to_rfc3339();
        assert!(parse_candidate_datetime(&json!(future)).is_none());
        // numeric forms: 8/14 digit calendar + epoch s/ms
        let d8 = parse_candidate_datetime(&json!(20240518)).unwrap();
        assert_eq!(d8.to_rfc3339(), "2024-05-18T00:00:00+00:00");
        let d14 = parse_candidate_datetime(&json!(20240518101422i64)).unwrap();
        assert_eq!(d14.to_rfc3339(), "2024-05-18T10:14:22+00:00");
        let epoch_s = parse_candidate_datetime(&json!(1716027262i64)).unwrap();
        let epoch_ms = parse_candidate_datetime(&json!(1716027262000i64)).unwrap();
        assert_eq!(epoch_s, epoch_ms);
        let str_epoch = parse_candidate_datetime(&json!("1716027262")).unwrap();
        assert_eq!(str_epoch, epoch_s);
    }

    #[test]
    fn date_breadth_formats() {
        let cases: &[(&str, &str)] = &[
            // slash dates (US first, DMY fallback)
            ("05/18/2024 10:14:22", "2024-05-18T10:14:22+00:00"),
            ("2024/05/18 10:14:22", "2024-05-18T10:14:22+00:00"),
            ("18/05/2024", "2024-05-18T00:00:00+00:00"),
            // ISO compact with separator / Z / offset forms
            ("20240518T101422", "2024-05-18T10:14:22+00:00"),
            ("20240518T101422Z", "2024-05-18T10:14:22+00:00"),
            ("20240518T1014", "2024-05-18T10:14:00+00:00"),
            // offset variants: +HH, +HHMM, space before offset
            ("2024-05-18T10:14:22+02", "2024-05-18T08:14:22+00:00"),
            ("2024-05-18T10:14:22+0200", "2024-05-18T08:14:22+00:00"),
            ("2024-05-18 10:14:22 +02:00", "2024-05-18T08:14:22+00:00"),
            ("2024-05-18T10:14+02:00", "2024-05-18T08:14:00+00:00"),
            // space datetime without seconds
            ("2024-05-18 10:14", "2024-05-18T10:14:00+00:00"),
            // RFC-style and loose textual dates
            (
                "Sat, 18 May 2024 10:14:22 +0000",
                "2024-05-18T10:14:22+00:00",
            ),
            ("May 18, 2024 10:14:22", "2024-05-18T10:14:22+00:00"),
            ("18 May 2024 10:14", "2024-05-18T10:14:00+00:00"),
            ("Sun May 18 10:14:22  2024", "2024-05-18T10:14:22+00:00"),
            // dotted dates
            ("2024.05.18 10:14:22", "2024-05-18T10:14:22+00:00"),
        ];
        for (input, want) in cases {
            let dt = parse_candidate_datetime(&json!(input))
                .unwrap_or_else(|| panic!("no parse for {:?}", input));
            assert_eq!(dt.to_rfc3339(), *want, "input {:?}", input);
        }
        // Bounds still enforced on the broadened grammar.
        assert!(parse_candidate_datetime(&json!("0000-00-00 00:00:00")).is_none());
        assert!(parse_candidate_datetime(&json!("2099-01-01T00:00:00Z")).is_none());
    }

    #[test]
    fn explicit_and_booru_date_breadth() {
        // Explicit: unbounded range, broad formats, zero/partial rejected.
        assert_eq!(
            parse_explicit_datetime_str("1890-05-01")
                .map(|d| d.year())
                .unwrap_or(-1),
            1890
        );
        assert!(parse_explicit_datetime_str("2090-01-01T12:30").is_some());
        assert!(parse_explicit_datetime_str("2024-01-15 12:30").is_some());
        assert!(parse_explicit_datetime_str("2024-01-15T12:30+02").is_some());
        assert!(parse_explicit_datetime_str("0000-00-00").is_none());
        assert!(parse_explicit_datetime_str("2024").is_none());
        assert!(parse_explicit_datetime_str("May 18").is_none());
        // Booru dates: colon-normalised and offset variants accepted.
        assert_eq!(
            parse_booru_date(&json!("2024:05:18 10:14:22")).as_deref(),
            Some("2024-05-18T10:14:22+00:00")
        );
        assert_eq!(
            parse_booru_date(&json!("2024-05-18T10:14:22+0200")).as_deref(),
            Some("2024-05-18T08:14:22+00:00")
        );
        assert_eq!(
            parse_booru_date(&json!("05/18/2024 10:14:22")).as_deref(),
            Some("2024-05-18T10:14:22+00:00")
        );
    }

    #[test]
    fn exif_timezone_offset_and_digitized() {
        // Upstream test_exif_timezone_offset_handling vectors.
        assert_eq!(
            parse_exif_tag_date_with_offset("2024:05:18 10:14:22", Some("+02:00"))
                .map(|d| d.to_rfc3339())
                .as_deref(),
            Some("2024-05-18T08:14:22+00:00")
        );
        assert_eq!(
            parse_exif_tag_date_with_offset("2024:05:18 10:14:22", Some("-05:00"))
                .map(|d| d.to_rfc3339())
                .as_deref(),
            Some("2024-05-18T15:14:22+00:00")
        );
        assert_eq!(
            parse_exif_tag_date_with_offset("2024:05:18 10:14:22", None)
                .map(|d| d.to_rfc3339())
                .as_deref(),
            Some("2024-05-18T10:14:22+00:00")
        );
        // Malformed/out-of-range offset: UTC fallback, date preserved.
        assert_eq!(parse_timezone_offset_minutes("+99:00"), None);
        assert_eq!(parse_timezone_offset_minutes("-25:00"), None);
        assert_eq!(parse_timezone_offset_minutes("+14:00"), Some(14 * 60));
        assert_eq!(parse_timezone_offset_minutes("+1401"), None);
        assert_eq!(parse_timezone_offset_minutes("+0200"), Some(120));
        assert_eq!(parse_timezone_offset_minutes("-5"), Some(-300));
        assert_eq!(
            parse_exif_tag_date_with_offset("2024:05:18 10:14:22", Some("+99:00"))
                .map(|d| d.to_rfc3339())
                .as_deref(),
            Some("2024-05-18T10:14:22+00:00")
        );
        // Digitized is a creation candidate; earliest wins overall.
        let mut tags: HashMap<u16, String> = HashMap::new();
        tags.insert(0x9004, "2024:05:18 09:00:00".to_string());
        tags.insert(0x9012, "+01:00".to_string());
        tags.insert(0x0132, "2024:05:19 12:00:00".to_string());
        assert_eq!(
            exif_date_from_tags(&tags)
                .map(|d| d.to_rfc3339())
                .as_deref(),
            Some("2024-05-18T08:00:00+00:00")
        );
        // Zero EXIF dates never produce a candidate.
        let mut zero: HashMap<u16, String> = HashMap::new();
        zero.insert(0x9003, "0000:00:00 00:00:00".to_string());
        assert!(exif_date_from_tags(&zero).is_none());
    }

    #[test]
    fn dtext_subset_matches_upstream_examples() {
        let raw = concat!(
            "[b]Important Note[/b]: Check \"Source Link\":[https://example.com/art] and <https://example.com/direct>.\n",
            "Artist notes: [i]Very nice[/i] [s]scratch that[/s] [spoiler]secret[/spoiler] [[wiki_tag|Custom Label]].\n",
            "[section=Details]Hidden content[/section]"
        );
        let plain = dtext_to_plain(raw);
        assert!(plain.contains("**Important Note**: Check [Source Link](https://example.com/art) and <https://example.com/direct>."), "{}", plain);
        assert!(
            plain.contains("Artist notes: *Very nice* ~~scratch that~~ secret Custom Label."),
            "{}",
            plain
        );
        assert!(plain.contains("Hidden content"), "{}", plain);
        assert_eq!(
            dtext_to_plain("\"#zzzero\":[https://x.com/hashtag/zzzero]"),
            "[#zzzero](https://x.com/hashtag/zzzero)"
        );
        assert_eq!(
            dtext_to_plain("h1. Heading 1\nh3. Heading 3"),
            "# Heading 1\n### Heading 3"
        );
        assert!(!plain.contains("[b]"));
        assert!(!plain.contains("[section"));
    }

    #[test]
    fn artist_commentary_layout() {
        assert_eq!(
            build_artist_commentary(
                Some(&json!("Title")),
                Some(&json!("Translated")),
                Some(&json!("Original"))
            )
            .as_deref(),
            Some("**Title**\n\nTranslated\n\n---\n\nOriginal")
        );
        assert_eq!(
            build_artist_commentary(
                Some(&json!("Title")),
                Some(&json!("")),
                Some(&json!("Original"))
            )
            .as_deref(),
            Some("**Title**\n\nOriginal")
        );
        assert_eq!(
            build_artist_commentary(Some(&json!("")), Some(&json!("Same")), Some(&json!("Same")))
                .as_deref(),
            Some("Same")
        );
        assert_eq!(
            build_artist_commentary(Some(&json!("")), Some(&json!(" ")), None),
            None
        );
    }

    #[test]
    fn gallery_dl_danbooru_categorized() {
        let media = Path::new("sample.jpg");
        let sidecar = sib(
            "sample.jpg.json",
            json!({
                "id": 12345,
                "category": "danbooru",
                "rating": "q",
                "source": "https://example.com/artist/post/123",
                "description": "Drawing of \"Character\":[https://example.com] in [b]summer[/b].",
                "tags_artist": ["test_artist"],
                "tags_character": ["test_character"],
                "tags_copyright": ["test_series"],
                "tags_general": ["feature_one", "feature_two"],
                "tags_meta": ["highres"],
                "pool": [{"name": "Test Collection 2026"}],
                "parent_id": 9999
            }),
        );
        let siblings = vec![sidecar];
        let (en, pr, fm) = default_config();
        let parsed = parse_sidecars_with_config(media, &siblings, &en, &pr, &fm);
        assert_eq!(parsed.parser_name.as_deref(), Some("gallery-dl"));
        assert_eq!(parsed.rating.as_deref(), Some("questionable"));
        assert_eq!(
            parsed.source.as_deref(),
            Some("https://example.com/artist/post/123")
        );
        assert_eq!(
            parsed.description.as_deref(),
            Some("Drawing of [Character](https://example.com) in **summer**.")
        );
        assert_eq!(parsed.pool_names, vec!["Test Collection 2026"]);
        let map: HashMap<_, _> = parsed.tags.iter().cloned().collect();
        assert_eq!(
            map.get("test_artist").and_then(|c| c.as_deref()),
            Some("artist")
        );
        assert_eq!(
            map.get("test_character").and_then(|c| c.as_deref()),
            Some("character")
        );
        assert_eq!(
            map.get("test_series").and_then(|c| c.as_deref()),
            Some("copyright")
        );
        assert_eq!(
            map.get("feature_one").and_then(|c| c.as_deref()),
            Some("general")
        );
        assert_eq!(map.get("highres").and_then(|c| c.as_deref()), Some("meta"));
    }

    #[test]
    fn gallery_dl_artist_commentary_and_non_dtext() {
        let media = Path::new("night_sky.jpg");
        let sidecar = sib(
            "night_sky.jpg.json",
            json!({
                "id": 55555,
                "category": "danbooru",
                "tags_general": ["scenery"],
                "artist_commentary": {
                    "original_title": "Original Title",
                    "translated_title": "Translated Title",
                    "original_description": "Original description text.",
                    "translated_description": "Translated description text."
                }
            }),
        );
        let parsed = parse_with_kind(
            ParserKind::GalleryDl,
            media,
            &[sidecar],
            &default_config().2,
        );
        assert_eq!(
            parsed.description.as_deref(),
            Some("**Translated Title**\n\nTranslated description text.\n\n---\n\nOriginal description text.")
        );

        let data = json!({"category": "pixiv", "caption": "h1. keep [b]this[/b] &amp; that"});
        let desc = gallery_dl_parse_description(data.as_object().unwrap());
        assert_eq!(desc.as_deref(), Some("h1. keep [b]this[/b] & that"));
    }

    #[test]
    fn gallery_dl_gelbooru_flat_and_reconstruction() {
        let media = Path::new("illust.png");
        let sidecar = sib(
            "illust.json",
            json!({
                "id": 67890,
                "category": "gelbooru",
                "subcategory": "post",
                "rating": "e",
                "tags": "tag_one tag_two tag_three",
                "post_url": "https://booru.example.com/index.php?page=post&s=view&id=67890"
            }),
        );
        let parsed = parse_with_kind(
            ParserKind::GalleryDl,
            media,
            &[sidecar],
            &default_config().2,
        );
        assert_eq!(parsed.rating.as_deref(), Some("explicit"));
        assert_eq!(
            parsed.source.as_deref(),
            Some("https://booru.example.com/index.php?page=post&s=view&id=67890")
        );
        let names: Vec<&str> = parsed.tags.iter().map(|(n, _)| n.as_str()).collect();
        assert!(
            names.contains(&"tag_one")
                && names.contains(&"tag_two")
                && names.contains(&"tag_three")
        );

        let data = json!({
            "id": 42,
            "category": "gelbooru",
            "subcategory": "post",
            "source": null
        });
        assert_eq!(
            gallery_dl_parse_source(data.as_object().unwrap()).as_deref(),
            Some("https://gelbooru.com/index.php?page=post&s=view&id=42")
        );
        let data2 = json!({"id": 7, "category": "danbooru"});
        assert_eq!(
            gallery_dl_parse_source(data2.as_object().unwrap()).as_deref(),
            Some("https://danbooru.donmai.us/posts/7")
        );
        let data3 = json!({"id": 9, "subcategory": "gelbooru"});
        assert_eq!(gallery_dl_parse_source(data3.as_object().unwrap()), None);
    }

    #[test]
    fn lolisnatcher_camel_and_legacy() {
        let media = Path::new("sample_art.jpg");
        let camel = sib(
            "sample_art.json",
            json!({
                "postURL": "https://safebooru.example.com/posts/12345",
                "fileURL": "https://cdn.example.com/original/test.jpg",
                "sampleURL": "https://cdn.example.com/sample/test.jpg",
                "thumbnailURL": "https://cdn.example.com/thumb/test.jpg",
                "tags": [
                    {"fullString": "tag_one", "tagType": "none"},
                    {"fullString": "tag_two", "tagType": "none"},
                    {"fullString": "test_artist", "tagType": "artist"},
                    {"fullString": "test_character", "tagType": "character"},
                    {"fullString": "test_series", "tagType": "copyright"}
                ],
                "isFavourite": false,
                "isSnatched": true,
                "rating": null,
                "postDate": null
            }),
        );
        let parsed = parse_with_kind(
            ParserKind::LoliSnatcher,
            media,
            &[camel],
            &default_config().2,
        );
        assert_eq!(parsed.rating.as_deref(), Some("safe"));
        assert_eq!(
            parsed.source.as_deref(),
            Some("https://safebooru.example.com/posts/12345")
        );
        let map: HashMap<_, _> = parsed.tags.iter().cloned().collect();
        assert_eq!(
            map.get("tag_one").and_then(|c| c.as_deref()),
            Some("general")
        );
        assert_eq!(
            map.get("test_artist").and_then(|c| c.as_deref()),
            Some("artist")
        );
        assert_eq!(
            map.get("test_character").and_then(|c| c.as_deref()),
            Some("character")
        );
        assert_eq!(
            map.get("test_series").and_then(|c| c.as_deref()),
            Some("copyright")
        );

        // Legacy format with tagsList / notes / pools
        let legacy = sib(
            "sample_art.json",
            json!({
                "booru": "danbooru",
                "md5": "d41d8cd98f00b204e9800998ecf8427e",
                "rating": "questionable",
                "post_url": "https://example.com/posts/111",
                "tagsList": [
                    {"name": "test_artist", "category": "artist"},
                    {"name": "landscape", "category": "general"}
                ],
                "pools": ["Test Pool"],
                "notes": "LoliSnatcher test notes"
            }),
        );
        let parsed2 = parse_with_kind(
            ParserKind::LoliSnatcher,
            media,
            &[legacy],
            &default_config().2,
        );
        assert_eq!(parsed2.rating.as_deref(), Some("questionable"));
        assert_eq!(
            parsed2.description.as_deref(),
            Some("LoliSnatcher test notes")
        );
        assert_eq!(parsed2.pool_names, vec!["Test Pool"]);
        let map2: HashMap<_, _> = parsed2.tags.iter().cloned().collect();
        assert_eq!(
            map2.get("test_artist").and_then(|c| c.as_deref()),
            Some("artist")
        );
        assert_eq!(
            map2.get("landscape").and_then(|c| c.as_deref()),
            Some("general")
        );
    }

    #[test]
    fn sniff_rejects_lolisnatcher_from_gallery_dl() {
        let media = Path::new("legacy_lolisnatcher.jpg");
        let side = sib(
            "legacy_lolisnatcher.json",
            json!({
                "md5": "0123456789abcdef0123456789abcdef",
                "post_url": "https://example.com/posts/888",
                "tags": "legacy_tag_a legacy_tag_b",
                "rating": "q"
            }),
        );
        let siblings = vec![side];
        assert!(find_gallery_sidecar(media, &siblings).is_none());
        assert!(find_lolisnatcher_sidecar(media, &siblings).is_some());
        let (en, pr, fm) = default_config();
        let parsed = parse_sidecars_with_config(media, &siblings, &en, &pr, &fm);
        assert_eq!(parsed.parser_name.as_deref(), Some("LoliSnatcher"));
        assert_eq!(parsed.rating.as_deref(), Some("questionable"));
        let names: Vec<String> = parsed.tags.iter().map(|(n, _)| n.clone()).collect();
        assert!(
            names.contains(&"legacy_tag_a".to_string())
                && names.contains(&"legacy_tag_b".to_string())
        );
    }

    #[test]
    fn xmp_sidecar_parse() {
        let xml = r#"<?xpacket begin="" id="W5M0MpCehiHzreSzNTczkc9d"?>
<x:xmpmeta xmlns:x="adobe:ns:meta/">
  <rdf:RDF xmlns:rdf="http://www.w3.org/1999/02/22-rdf-syntax-ns#">
    <rdf:Description xmlns:dc="http://purl.org/dc/elements/1.1/" xmlns:xmp="http://ns.adobe.com/xap/1.0/">
      <dc:subject>
        <rdf:Bag>
          <rdf:li>grabber_tag1</rdf:li>
          <rdf:li>grabber_tag2</rdf:li>
        </rdf:Bag>
      </dc:subject>
      <xmp:Rating>3</xmp:Rating>
      <dc:source>https://example.com/image/123</dc:source>
      <dc:description>
        <rdf:Alt>
          <rdf:li xml:lang="x-default">Grabber exported photo</rdf:li>
        </rdf:Alt>
      </dc:description>
    </rdf:Description>
  </rdf:RDF>
</x:xmpmeta>
<?xpacket end="w"?>"#;
        let parsed = parse_xmp_content(xml);
        let names: Vec<&str> = parsed.tags.iter().map(|(n, _)| n.as_str()).collect();
        assert!(
            names.contains(&"grabber_tag1") && names.contains(&"grabber_tag2"),
            "{:?}",
            names
        );
        assert_eq!(parsed.rating.as_deref(), Some("questionable"));
        assert_eq!(
            parsed.source.as_deref(),
            Some("https://example.com/image/123")
        );
        assert_eq!(
            parsed.description.as_deref(),
            Some("Grabber exported photo")
        );
    }

    #[test]
    fn xmp_exiftool_creator_and_keywords() {
        let xml = concat!(
            "<?xpacket begin='' id='W5M0MpCehiHzreSzNTczkc9d'?>\n",
            "<x:xmpmeta xmlns:x='adobe:ns:meta/' x:xmptk='Image::ExifTool 13.55'>\n",
            "<rdf:RDF xmlns:rdf='http://www.w3.org/1999/02/22-rdf-syntax-ns#'>\n",
            " <rdf:Description rdf:about='' xmlns:dc='http://purl.org/dc/elements/1.1/'>\n",
            "  <dc:creator><rdf:Seq><rdf:li>test_artist</rdf:li></rdf:Seq></dc:creator>\n",
            " </rdf:Description>\n",
            " <rdf:Description rdf:about='' xmlns:pdf='http://ns.adobe.com/pdf/1.3/'>\n",
            "  <pdf:Keywords>tag_one;multi word tag;looking at viewer;test_artist;test_character;test character (summer);script.exe</pdf:Keywords>\n",
            " </rdf:Description>\n",
            "</rdf:RDF>\n</x:xmpmeta>\n<?xpacket end='w'?>"
        );
        let parsed = parse_xmp_content(xml);
        let map: HashMap<_, _> = parsed.tags.iter().cloned().collect();
        assert_eq!(map.len(), 7, "{:?}", parsed.tags);
        assert_eq!(
            map.get("multi_word_tag").and_then(|c| c.as_deref()),
            Some("general")
        );
        assert_eq!(
            map.get("looking_at_viewer").and_then(|c| c.as_deref()),
            Some("general")
        );
        assert_eq!(
            map.get("test_character_(summer)")
                .and_then(|c| c.as_deref()),
            Some("general")
        );
        assert_eq!(
            map.get("script.exe").and_then(|c| c.as_deref()),
            Some("general")
        );
        assert_eq!(
            map.get("tag_one").and_then(|c| c.as_deref()),
            Some("general")
        );
        assert_eq!(
            map.get("test_artist").and_then(|c| c.as_deref()),
            Some("artist")
        );
    }

    #[test]
    fn xmp_attributes_and_dates() {
        let xml = r#"<x:xmpmeta xmlns:x="adobe:ns:meta/"><rdf:RDF xmlns:rdf="http://www.w3.org/1999/02/22-rdf-syntax-ns#"><rdf:Description xmlns:dc="http://purl.org/dc/elements/1.1/" dc:subject="a;b;c" photoshop:DateCreated="2024-01-02T03:04:05+00:00" xmlns:photoshop="http://ns.adobe.com/photoshop/1.0/" dc:description="Attr desc"/></rdf:RDF></x:xmpmeta>"#;
        let parsed = parse_xmp_content(xml);
        let names: Vec<&str> = parsed.tags.iter().map(|(n, _)| n.as_str()).collect();
        assert!(
            names.contains(&"a") && names.contains(&"b") && names.contains(&"c"),
            "{:?}",
            names
        );
        assert_eq!(parsed.description.as_deref(), Some("Attr desc"));
        assert_eq!(parsed.date.as_deref(), Some("2024-01-02T03:04:05+00:00"));
    }

    #[test]
    fn factory_priority_and_disables() {
        let media = Path::new("multi_sidecar.jpg");
        let gdl = sib(
            "multi_sidecar.jpg.json",
            json!({"category": "danbooru", "tags": "gdl"}),
        );
        let xmp = xmp(
            "multi_sidecar.xmp",
            "<x:xmpmeta><rdf:RDF><rdf:Description dc:subject='xmp_tag'/></rdf:RDF></x:xmpmeta>",
        );
        let siblings = vec![gdl, xmp];
        let field_map = default_config().2;
        let enabled = vec!["GalleryDlParser".to_string(), "ExifXmpParser".to_string()];
        let priority = vec!["GalleryDlParser".to_string(), "ExifXmpParser".to_string()];
        let p = parse_sidecars_with_config(media, &siblings, &enabled, &priority, &field_map);
        assert_eq!(p.parser_name.as_deref(), Some("gallery-dl"));
        let priority2 = vec!["ExifXmpParser".to_string(), "GalleryDlParser".to_string()];
        let p2 = parse_sidecars_with_config(media, &siblings, &enabled, &priority2, &field_map);
        assert_eq!(p2.parser_name.as_deref(), Some("EXIF/XMP"));
        let enabled3 = vec!["GalleryDlParser".to_string()];
        let p3 = parse_sidecars_with_config(media, &siblings, &enabled3, &priority2, &field_map);
        assert_eq!(p3.parser_name.as_deref(), Some("gallery-dl"));
        // Empty config falls back to all three defaults.
        let p4 = parse_sidecars_with_config(media, &siblings, &[], &[], &field_map);
        assert_eq!(p4.parser_name.as_deref(), Some("gallery-dl"));
    }

    #[test]
    fn exact_sidecar_beats_stem() {
        let media = Path::new("art_file.png");
        let stem_json = sib(
            "art_file.json",
            json!({"category": "danbooru", "description": "stem_without_ext"}),
        );
        let exact_json = sib(
            "art_file.png.json",
            json!({"category": "danbooru", "description": "exact_with_ext"}),
        );
        // stem first in list to ensure ordering isn't what decides
        let siblings = vec![stem_json.clone(), exact_json];
        let (en, pr, fm) = default_config();
        let p = parse_sidecars_with_config(media, &siblings, &en, &pr, &fm);
        assert_eq!(p.description.as_deref(), Some("exact_with_ext"));
        let p2 = parse_sidecars_with_config(media, &[stem_json], &en, &pr, &fm);
        assert_eq!(p2.description.as_deref(), Some("stem_without_ext"));

        // XMP exact vs stem
        let stem_xmp = xmp(
            "art_file.xmp",
            r#"<x:xmpmeta xmlns:x="adobe:ns:meta/" xmlns:rdf="http://www.w3.org/1999/02/22-rdf-syntax-ns#" xmlns:dc="http://purl.org/dc/elements/1.1/"><rdf:RDF><rdf:Description dc:description="stem_xmp_desc"/></rdf:RDF></x:xmpmeta>"#,
        );
        let exact_xmp = xmp(
            "art_file.png.xmp",
            r#"<x:xmpmeta xmlns:x="adobe:ns:meta/" xmlns:rdf="http://www.w3.org/1999/02/22-rdf-syntax-ns#" xmlns:dc="http://purl.org/dc/elements/1.1/"><rdf:RDF><rdf:Description dc:description="exact_xmp_desc"/></rdf:RDF></x:xmpmeta>"#,
        );
        let p3 = parse_sidecars_with_config(media, &[stem_xmp.clone(), exact_xmp], &en, &pr, &fm);
        assert_eq!(p3.parser_name.as_deref(), Some("EXIF/XMP"));
        assert_eq!(p3.description.as_deref(), Some("exact_xmp_desc"));
        let p4 = parse_sidecars_with_config(media, &[stem_xmp], &en, &pr, &fm);
        assert_eq!(p4.description.as_deref(), Some("stem_xmp_desc"));
    }

    #[test]
    fn html_unescape_entities() {
        assert_eq!(
            html_unescape("a &amp; b &#39;c&#x27; &lt;d&gt; &quot;e&quot;"),
            "a & b 'c' <d> \"e\""
        );
        assert_eq!(html_unescape("no entities"), "no entities");
    }

    #[test]
    fn dtext_non_ascii_safe() {
        let out = dtext_to_plain("é [日本語] and [b]bold[/b] [i]斜体[/i]");
        assert!(out.contains("é"), "{}", out);
        assert!(out.contains("[日本語]"), "{}", out);
        assert!(out.contains("**bold**"), "{}", out);
        assert!(out.contains("*斜体*"), "{}", out);
    }

    #[test]
    fn embedded_png_ztxt_compressed() {
        use flate2::write::ZlibEncoder;
        use std::io::Write;
        let payload = json!({
            "tags": ["ztxt_tag"],
            "rating": "safe",
            "description": "compressed png text"
        })
        .to_string();
        let mut enc = ZlibEncoder::new(Vec::new(), flate2::Compression::default());
        enc.write_all(payload.as_bytes()).unwrap();
        let compressed = enc.finish().unwrap();
        let mut bytes: Vec<u8> = b"\x89PNG\r\n\x1a\n".to_vec();
        let mut data = b"metadata".to_vec();
        data.push(0);
        data.push(0); // zlib compression method
        data.extend_from_slice(&compressed);
        bytes.extend_from_slice(&(data.len() as u32).to_be_bytes());
        bytes.extend_from_slice(b"zTXt");
        bytes.extend_from_slice(&data);
        bytes.extend_from_slice(&[0, 0, 0, 0]);
        bytes.extend_from_slice(&[0, 0, 0, 0]);
        bytes.extend_from_slice(b"IEND");
        bytes.extend_from_slice(&[0, 0, 0, 0]);
        let dir = std::env::temp_dir().join(format!("blombooru-ztxt-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("ztxt.png");
        std::fs::write(&path, &bytes).unwrap();
        let (en, pr, fm) = default_config();
        let parsed = parse_sidecars_with_config(&path, &[], &en, &pr, &fm);
        assert_eq!(parsed.parser_name.as_deref(), Some("EXIF/XMP"));
        let names: Vec<&str> = parsed.tags.iter().map(|(n, _)| n.as_str()).collect();
        assert!(names.contains(&"ztxt_tag"), "{:?}", names);
        assert_eq!(parsed.rating.as_deref(), Some("safe"));
        assert_eq!(parsed.description.as_deref(), Some("compressed png text"));
    }

    fn write_tmp_png(name: &str, chunks: &[(&str, &str)]) -> std::path::PathBuf {
        fn add_chunk(out: &mut Vec<u8>, ctype: &[u8; 4], data: &[u8]) {
            out.extend_from_slice(&(data.len() as u32).to_be_bytes());
            out.extend_from_slice(ctype);
            out.extend_from_slice(data);
            out.extend_from_slice(&[0, 0, 0, 0]);
        }
        let mut bytes: Vec<u8> = b"\x89PNG\r\n\x1a\n".to_vec();
        for (k, v) in chunks {
            let mut data = k.as_bytes().to_vec();
            data.push(0);
            data.extend_from_slice(v.as_bytes());
            add_chunk(&mut bytes, b"tEXt", &data);
        }
        add_chunk(&mut bytes, b"IEND", &[]);
        let dir = std::env::temp_dir().join(format!(
            "blombooru-sidecar-test-{}-{}",
            std::process::id(),
            name.replace(['.', '/', '\\'], "_")
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join(name);
        std::fs::write(&path, &bytes).unwrap();
        path
    }

    #[test]
    fn embedded_png_json_metadata() {
        let payload = json!({
            "tags": ["embedded_png_tag", "flower"],
            "rating": "safe",
            "source": "https://example.com/art/png",
            "description": "A beautiful PNG flower",
            "created_at": "2024-05-18T10:14:22Z"
        });
        let path = write_tmp_png("embedded.png", &[("tags", &payload.to_string())]);
        let (en, pr, fm) = default_config();
        let parsed = parse_sidecars_with_config(&path, &[], &en, &pr, &fm);
        assert_eq!(parsed.parser_name.as_deref(), Some("EXIF/XMP"));
        let names: Vec<&str> = parsed.tags.iter().map(|(n, _)| n.as_str()).collect();
        assert!(names.contains(&"embedded_png_tag"), "{:?}", names);
        assert!(names.contains(&"flower"), "{:?}", names);
        assert_eq!(parsed.rating.as_deref(), Some("safe"));
        assert_eq!(
            parsed.source.as_deref(),
            Some("https://example.com/art/png")
        );
        assert_eq!(
            parsed.description.as_deref(),
            Some("A beautiful PNG flower")
        );
        assert_eq!(parsed.date.as_deref(), Some("2024-05-18T10:14:22+00:00"));
    }

    #[test]
    fn embedded_png_field_map() {
        let p1 = json!({"XPKeywords": ["default_map_tag"], "xmp:Rating": "safe"});
        let path1 = write_tmp_png("field_mapped.png", &[("Comment", &p1.to_string())]);
        let (en, pr, fm) = default_config();
        let parsed1 = parse_sidecars_with_config(&path1, &[], &en, &pr, &fm);
        assert_eq!(parsed1.parser_name.as_deref(), Some("EXIF/XMP"));
        assert_eq!(
            parsed1.tags,
            vec![("default_map_tag".to_string(), Some("general".to_string()))]
        );
        assert_eq!(parsed1.rating.as_deref(), Some("safe"));

        let p2 = json!({
            "dc:subject": ["mapped_subject_tag", "blue_sky"],
            "Rating": "explicit",
            "ImageDescription": "https://example.com/posts/777",
            "UserComment": "Mapped comment text"
        });
        let path2 = write_tmp_png("field_mapped_full.png", &[("metadata", &p2.to_string())]);
        let parsed2 = parse_sidecars_with_config(&path2, &[], &en, &pr, &fm);
        let names: Vec<&str> = parsed2.tags.iter().map(|(n, _)| n.as_str()).collect();
        assert!(
            names.contains(&"mapped_subject_tag") && names.contains(&"blue_sky"),
            "{:?}",
            names
        );
        assert_eq!(parsed2.rating.as_deref(), Some("explicit"));
        assert_eq!(
            parsed2.source.as_deref(),
            Some("https://example.com/posts/777")
        );
        assert_eq!(parsed2.description.as_deref(), Some("Mapped comment text"));
    }

    #[test]
    fn embedded_png_xmp_chunk() {
        let xml = r#"<x:xmpmeta xmlns:x="adobe:ns:meta/"><rdf:RDF xmlns:rdf="http://www.w3.org/1999/02/22-rdf-syntax-ns#"><rdf:Description xmlns:dc="http://purl.org/dc/elements/1.1/"><dc:subject><rdf:Bag><rdf:li>xmp_chunk_tag</rdf:li></rdf:Bag></dc:subject><dc:description>From XMP chunk</dc:description></rdf:Description></rdf:RDF></x:xmpmeta>"#;
        let path = write_tmp_png("embedded_xmp.png", &[("XML:com.adobe.xmp", xml)]);
        let (en, pr, fm) = default_config();
        let parsed = parse_sidecars_with_config(&path, &[], &en, &pr, &fm);
        assert_eq!(parsed.parser_name.as_deref(), Some("EXIF/XMP"));
        let names: Vec<&str> = parsed.tags.iter().map(|(n, _)| n.as_str()).collect();
        assert!(names.contains(&"xmp_chunk_tag"), "{:?}", names);
        assert_eq!(parsed.description.as_deref(), Some("From XMP chunk"));
    }

    /// Minimal little-endian TIFF with a single IFD0; entries are
    /// (tag, type, raw value bytes) with count = value length.
    fn make_tiff_le(entries: &[(u16, u16, &[u8])]) -> Vec<u8> {
        let n = entries.len();
        let ifd_size = 2 + n * 12 + 4;
        let mut data_off = 8 + ifd_size;
        let mut offsets: Vec<Option<u32>> = Vec::new();
        for (_, _, data) in entries {
            if data.len() <= 4 {
                offsets.push(None);
            } else {
                offsets.push(Some(data_off as u32));
                data_off += data.len();
            }
        }
        let mut out: Vec<u8> = Vec::new();
        out.extend_from_slice(b"II");
        out.extend_from_slice(&42u16.to_le_bytes());
        out.extend_from_slice(&8u32.to_le_bytes());
        out.extend_from_slice(&(n as u16).to_le_bytes());
        for (idx, (tag, typ, data)) in entries.iter().enumerate() {
            out.extend_from_slice(&tag.to_le_bytes());
            out.extend_from_slice(&typ.to_le_bytes());
            out.extend_from_slice(&(data.len() as u32).to_le_bytes());
            match offsets[idx] {
                None => {
                    out.extend_from_slice(data);
                    out.resize(out.len() + (4 - data.len()), 0);
                }
                Some(off) => out.extend_from_slice(&off.to_le_bytes()),
            }
        }
        out.extend_from_slice(&0u32.to_le_bytes());
        for (idx, (_, _, data)) in entries.iter().enumerate() {
            if offsets[idx].is_some() {
                out.extend_from_slice(data);
            }
        }
        out
    }

    fn tmp_file(name: &str, bytes: &[u8]) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "blombooru-sidecar-container-test-{}-{}",
            std::process::id(),
            name.replace(['.', '/', '\\'], "_")
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join(name);
        std::fs::write(&path, bytes).unwrap();
        path
    }

    fn png_chunk(out: &mut Vec<u8>, ctype: &[u8; 4], data: &[u8]) {
        out.extend_from_slice(&(data.len() as u32).to_be_bytes());
        out.extend_from_slice(ctype);
        out.extend_from_slice(data);
        out.extend_from_slice(&[0, 0, 0, 0]);
    }

    #[test]
    fn embedded_png_exif_chunk() {
        let payload = json!({
            "tags": ["exif_png_tag"],
            "description": "from png exif",
            "created_at": "2024-05-18T10:14:22Z"
        })
        .to_string();
        let tiff = make_tiff_le(&[(0x9286, 7, payload.as_bytes())]);
        let mut bytes: Vec<u8> = b"\x89PNG\r\n\x1a\n".to_vec();
        png_chunk(&mut bytes, b"eXIf", &tiff);
        png_chunk(&mut bytes, b"IEND", &[]);
        let path = tmp_file("embedded_exif.png", &bytes);
        let (en, pr, fm) = default_config();
        let parsed = parse_sidecars_with_config(&path, &[], &en, &pr, &fm);
        assert_eq!(
            parsed.parser_name.as_deref(),
            Some("EXIF/XMP"),
            "{:?}",
            parsed.tags
        );
        let names: Vec<&str> = parsed.tags.iter().map(|(n, _)| n.as_str()).collect();
        assert!(names.contains(&"exif_png_tag"), "{:?}", names);
        assert_eq!(parsed.description.as_deref(), Some("from png exif"));
        assert_eq!(parsed.date.as_deref(), Some("2024-05-18T10:14:22+00:00"));
    }

    #[test]
    fn embedded_jpeg_xmp_app1() {
        let xml = concat!(
            r#"<x:xmpmeta xmlns:x="adobe:ns:meta/"><rdf:RDF xmlns:rdf="http://www.w3.org/1999/02/22-rdf-syntax-ns#">"#,
            r#"<rdf:Description xmlns:dc="http://purl.org/dc/elements/1.1/" xmlns:photoshop="http://ns.adobe.com/photoshop/1.0/" photoshop:DateCreated="2024-01-02T03:04:05Z">"#,
            r#"<dc:subject><rdf:Bag><rdf:li>jpeg_xmp_tag</rdf:li></rdf:Bag></dc:subject>"#,
            r#"</rdf:Description></rdf:RDF></x:xmpmeta>"#
        );
        let mut seg: Vec<u8> = Vec::new();
        seg.extend_from_slice(b"http://ns.adobe.com/xap/1.0/\0");
        seg.extend_from_slice(xml.as_bytes());
        let mut bytes: Vec<u8> = vec![0xFF, 0xD8, 0xFF, 0xE1];
        bytes.extend_from_slice(&((seg.len() + 2) as u16).to_be_bytes());
        bytes.extend_from_slice(&seg);
        bytes.extend_from_slice(&[0xFF, 0xD9]);
        let path = tmp_file("embedded_xmp.jpg", &bytes);
        let (en, pr, fm) = default_config();
        let parsed = parse_sidecars_with_config(&path, &[], &en, &pr, &fm);
        assert_eq!(
            parsed.parser_name.as_deref(),
            Some("EXIF/XMP"),
            "{:?}",
            parsed.tags
        );
        let names: Vec<&str> = parsed.tags.iter().map(|(n, _)| n.as_str()).collect();
        assert!(names.contains(&"jpeg_xmp_tag"), "{:?}", names);
        assert_eq!(parsed.date.as_deref(), Some("2024-01-02T03:04:05+00:00"));
    }

    #[test]
    fn embedded_webp_exif_and_xmp_chunks() {
        fn webp_file(chunks: &[(&[u8; 4], &[u8])]) -> Vec<u8> {
            let mut body: Vec<u8> = Vec::new();
            for (fourcc, data) in chunks {
                body.extend_from_slice(*fourcc);
                body.extend_from_slice(&(data.len() as u32).to_le_bytes());
                body.extend_from_slice(data);
                if data.len() % 2 == 1 {
                    body.push(0);
                }
            }
            let mut bytes: Vec<u8> = Vec::new();
            bytes.extend_from_slice(b"RIFF");
            bytes.extend_from_slice(&((4 + body.len()) as u32).to_le_bytes());
            bytes.extend_from_slice(b"WEBP");
            bytes.extend_from_slice(&body);
            bytes
        }
        let payload =
            json!({"tags": ["webp_exif_tag"], "description": "webp exif desc"}).to_string();
        let tiff = make_tiff_le(&[(0x9286, 7, payload.as_bytes())]);
        let path = tmp_file("embedded_exif.webp", &webp_file(&[(b"EXIF", &tiff)]));
        let (en, pr, fm) = default_config();
        let parsed = parse_sidecars_with_config(&path, &[], &en, &pr, &fm);
        assert_eq!(
            parsed.parser_name.as_deref(),
            Some("EXIF/XMP"),
            "{:?}",
            parsed.tags
        );
        let names: Vec<&str> = parsed.tags.iter().map(|(n, _)| n.as_str()).collect();
        assert!(names.contains(&"webp_exif_tag"), "{:?}", names);
        assert_eq!(parsed.description.as_deref(), Some("webp exif desc"));

        let xml = r#"<x:xmpmeta xmlns:x="adobe:ns:meta/"><rdf:RDF xmlns:rdf="http://www.w3.org/1999/02/22-rdf-syntax-ns#"><rdf:Description xmlns:dc="http://purl.org/dc/elements/1.1/"><dc:subject><rdf:Bag><rdf:li>webp_xmp_tag</rdf:li></rdf:Bag></dc:subject></rdf:Description></rdf:RDF></x:xmpmeta>"#;
        let path2 = tmp_file(
            "embedded_xmp.webp",
            &webp_file(&[(b"XMP ", xml.as_bytes())]),
        );
        let parsed2 = parse_sidecars_with_config(&path2, &[], &en, &pr, &fm);
        assert_eq!(
            parsed2.parser_name.as_deref(),
            Some("EXIF/XMP"),
            "{:?}",
            parsed2.tags
        );
        let names2: Vec<&str> = parsed2.tags.iter().map(|(n, _)| n.as_str()).collect();
        assert!(names2.contains(&"webp_xmp_tag"), "{:?}", names2);
    }
}
