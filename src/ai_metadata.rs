//! AI metadata normalization (P3): backend parsers for SwarmUI, Fooocus,
//! ComfyUI, NovelAI, InvokeAI and Automatic1111 parameter formats, XMP
//! packet extraction, EXIF UserComment decoding, and prompt→tag extraction.
//! Mirrors upstream `utils/ai_metadata/*` (including `ai_prose_wordlists.json`
//! stopwords/start patterns, vendored as constants below).

use serde_json::{json, Map, Value};
use std::collections::HashSet;

// ---------------------------------------------------------------------------
// Common helpers (upstream common.py)
// ---------------------------------------------------------------------------

/// Numeric/bool coercion: "true"/"false" → bool; int/float strings → numbers.
fn coerce(v: &Value) -> Value {
    match v {
        Value::String(s) => {
            let t = s.trim();
            if t.is_empty() {
                return Value::String(String::new());
            }
            match t.to_lowercase().as_str() {
                "true" => return Value::Bool(true),
                "false" => return Value::Bool(false),
                _ => {}
            }
            if !t.contains('.') {
                if let Ok(n) = t.parse::<i64>() {
                    return json!(n);
                }
            } else if let Ok(f) = t.parse::<f64>() {
                return json!(f);
            }
            Value::String(t.to_string())
        }
        other => other.clone(),
    }
}

fn value_truthy(v: &Value) -> bool {
    match v {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64().map(|f| f != 0.0).unwrap_or(false),
        Value::String(s) => !s.is_empty(),
        Value::Array(a) => !a.is_empty(),
        Value::Object(o) => !o.is_empty(),
    }
}

/// Parse a JSON string fully wrapped in {…}/[…]; non-strings pass through.
fn try_parse_json(v: &Value) -> Value {
    match v {
        Value::String(s) => {
            let t = s.trim();
            if (t.starts_with('{') && t.ends_with('}')) || (t.starts_with('[') && t.ends_with(']'))
            {
                serde_json::from_str::<Value>(t).unwrap_or_else(|_| v.clone())
            } else {
                v.clone()
            }
        }
        other => other.clone(),
    }
}

fn set_num(out: &mut Map<String, Value>, key: &str, v: &Value) {
    out.insert(key.to_string(), coerce(v));
}

fn set_str(out: &mut Map<String, Value>, key: &str, v: &Value) {
    if let Some(s) = v.as_str() {
        let t = s.trim();
        if !t.is_empty() {
            out.insert(key.to_string(), json!(t));
        }
    }
}

fn has_truthy(out: &Map<String, Value>) -> bool {
    ["prompt", "seed", "model", "steps", "workflow"]
        .iter()
        .any(|k| out.get(*k).map(value_truthy).unwrap_or(false))
}

// ---------------------------------------------------------------------------
// EXIF UserComment decoding (upstream exif.py)
// ---------------------------------------------------------------------------

pub(crate) fn decode_exif_user_comment_bytes(bytes: &[u8]) -> Option<String> {
    if bytes.is_empty() {
        return None;
    }
    let decode_payload = |payload: &[u8]| -> Option<String> {
        // strict tries in order utf-8, utf-16-le, latin-1 (nulls removed)
        for enc in ["utf8", "utf16le", "latin1"] {
            let s = match enc {
                "utf8" => match std::str::from_utf8(payload) {
                    Ok(s) => s.to_string(),
                    Err(_) => continue,
                },
                "utf16le" => {
                    let u16s: Vec<u16> = payload
                        .chunks(2)
                        .filter(|c| c.len() == 2)
                        .map(|c| u16::from_le_bytes([c[0], c[1]]))
                        .collect();
                    match String::from_utf16(&u16s) {
                        Ok(s) => s,
                        Err(_) => continue,
                    }
                }
                _ => payload.iter().map(|b| *b as char).collect(),
            };
            let cleaned: String = s.chars().filter(|c| *c != '\0').collect();
            let cleaned = cleaned.trim().to_string();
            if !cleaned.is_empty() {
                return Some(cleaned);
            }
        }
        None
    };
    if bytes.len() >= 8 {
        let prefix = &bytes[..8];
        if prefix.starts_with(b"ASCII") {
            let payload = &bytes[8..];
            let s = String::from_utf8_lossy(payload).into_owned();
            let s: String = s.chars().filter(|c| *c != '\0').collect();
            let s = s.trim().to_string();
            return if s.is_empty() { None } else { Some(s) };
        }
        if prefix.starts_with(b"UNICODE") {
            let payload = &bytes[8..];
            if payload.starts_with(&[0xFF, 0xFE]) {
                let u16s: Vec<u16> = payload[2..]
                    .chunks(2)
                    .filter(|c| c.len() == 2)
                    .map(|c| u16::from_le_bytes([c[0], c[1]]))
                    .collect();
                let s = String::from_utf16_lossy(&u16s);
                let s: String = s.chars().filter(|c| *c != '\0').collect();
                let s = s.trim().to_string();
                return if s.is_empty() { None } else { Some(s) };
            }
            if payload.starts_with(&[0xFE, 0xFF]) {
                let u16s: Vec<u16> = payload[2..]
                    .chunks(2)
                    .filter(|c| c.len() == 2)
                    .map(|c| u16::from_be_bytes([c[0], c[1]]))
                    .collect();
                let s = String::from_utf16_lossy(&u16s);
                let s: String = s.chars().filter(|c| *c != '\0').collect();
                let s = s.trim().to_string();
                return if s.is_empty() { None } else { Some(s) };
            }
            if payload.len() >= 2 && payload[1] == 0 {
                let u16s: Vec<u16> = payload
                    .chunks(2)
                    .filter(|c| c.len() == 2)
                    .map(|c| u16::from_le_bytes([c[0], c[1]]))
                    .collect();
                let s = String::from_utf16_lossy(&u16s);
                let s: String = s.chars().filter(|c| *c != '\0').collect();
                let s = s.trim().to_string();
                return if s.is_empty() { None } else { Some(s) };
            }
            if payload.len() >= 2 && payload[0] == 0 {
                let u16s: Vec<u16> = payload
                    .chunks(2)
                    .filter(|c| c.len() == 2)
                    .map(|c| u16::from_be_bytes([c[0], c[1]]))
                    .collect();
                let s = String::from_utf16_lossy(&u16s);
                let s: String = s.chars().filter(|c| *c != '\0').collect();
                let s = s.trim().to_string();
                return if s.is_empty() { None } else { Some(s) };
            }
            return decode_payload(payload);
        }
        if prefix.iter().all(|b| *b == 0) {
            return decode_payload(&bytes[8..]);
        }
    }
    // Generic fallback over the entire bytes (prefix included, upstream quirk).
    decode_payload(bytes)
}

pub(crate) fn decode_exif_user_comment_str(s: &str) -> Option<String> {
    let t = s.trim();
    if t.is_empty() {
        return None;
    }
    if t.starts_with("UNICODE") || t.starts_with("ASCII") {
        // Upstream Python slices `cleaned[7:]` (characters, not bytes): Python
        // returns an empty string for short values and never splits UTF-8.
        let t: String = t.chars().skip(7).collect();
        let t = t.trim();
        if t.is_empty() {
            None
        } else {
            Some(t.to_string())
        }
    } else {
        Some(t.to_string())
    }
}

// ---------------------------------------------------------------------------
// XMP packet parsing (namespace-agnostic local-name matching)
// ---------------------------------------------------------------------------

const XMP_TARGETS: &[&str] = &[
    "UserComment",
    "parameters",
    "prompt",
    "description",
    "Description",
    "Comment",
];

/// One-pass XMP packet walk mirroring upstream `xmp.py` document order:
/// for each element (in document order) its direct text wins over its
/// attributes, and an element's attributes are resolved before any child
/// element is considered. Direct text is only the text before the first
/// child element (ElementTree `.text` semantics); descendant `rdf:li`
/// texts are the fallback. Handles single-quoted attributes, `>` inside
/// quoted values, comments, CDATA, and trims attribute values.
pub(crate) fn parse_xmp_packet(data: &[u8]) -> Map<String, Value> {
    let text = String::from_utf8_lossy(data).into_owned();
    let text = text.trim();
    if text.is_empty() {
        return Map::new();
    }
    struct Frame {
        local: String,
        /// Target attributes in source order, held until the direct text
        /// is known (first child start or element close).
        pending_attrs: Vec<(String, String)>,
        direct_text: String,
        saw_child: bool,
        pending_resolved: bool,
        li_texts: Vec<String>,
    }
    fn insert_target(out: &mut Map<String, Value>, local: &str, value: &str) {
        let v = value.trim();
        if !v.is_empty() && XMP_TARGETS.contains(&local) && !out.contains_key(local) {
            out.insert(local.to_string(), json!(v));
        }
    }
    fn resolve_pending(frame: &mut Frame, out: &mut Map<String, Value>) {
        if frame.pending_resolved {
            return;
        }
        frame.pending_resolved = true;
        let direct = frame.direct_text.trim().to_string();
        if XMP_TARGETS.contains(&frame.local.as_str()) && !direct.is_empty() {
            insert_target(out, &frame.local.clone(), &direct);
            return;
        }
        for (an, av) in &frame.pending_attrs {
            insert_target(out, an, av);
        }
    }
    fn frame_content(frame: &Frame) -> String {
        let direct = frame.direct_text.trim();
        if !direct.is_empty() {
            return direct.to_string();
        }
        frame.li_texts.join("\n")
    }

    let mut out: Map<String, Value> = Map::new();
    let mut stack: Vec<Frame> = Vec::new();
    let bytes = text.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] != b'<' {
            let next_lt = text[i..].find('<').map(|n| i + n).unwrap_or(bytes.len());
            if let Some(top) = stack.last_mut() {
                // ElementTree `.text`: only text before the first child counts.
                if !top.saw_child {
                    top.direct_text
                        .push_str(&crate::sidecar_parsers::html_unescape(&text[i..next_lt]));
                }
            }
            i = next_lt;
            continue;
        }
        let rest = &text[i..];
        if let Some(after) = rest.strip_prefix("<!--") {
            match after.find("-->") {
                Some(end) => {
                    i += 4 + end + 3;
                    continue;
                }
                None => break,
            }
        }
        if let Some(after) = rest.strip_prefix("<![CDATA[") {
            match after.find("]]>") {
                Some(end) => {
                    if let Some(top) = stack.last_mut() {
                        if !top.saw_child {
                            // CDATA is literal text (no entity decoding).
                            top.direct_text.push_str(&after[..end]);
                        }
                    }
                    i += 9 + end + 3;
                    continue;
                }
                None => break,
            }
        }
        if let Some(after) = rest.strip_prefix("<?") {
            match after.find("?>") {
                Some(end) => {
                    i += 2 + end + 2;
                    continue;
                }
                None => break,
            }
        }
        if rest.starts_with("<!") {
            match find_tag_end(text, i + 2) {
                Some(gt) => {
                    i = gt + 1;
                    continue;
                }
                None => break,
            }
        }
        if rest.starts_with("</") {
            let Some(gt) = find_tag_end(text, i + 2) else {
                break;
            };
            let raw_name = text[i + 2..gt].trim();
            let local = raw_name.rsplit(':').next().unwrap_or(raw_name).to_string();
            // Pop up to and including the matching open element (tolerant
            // of mismatched nesting).
            let mut closing: Option<Frame> = None;
            while let Some(top) = stack.pop() {
                let matched = top.local == local;
                if matched {
                    closing = Some(top);
                    break;
                }
                // Unmatched intermediate frame: finalise it on the way out.
                let mut f = top;
                resolve_pending(&mut f, &mut out);
                let mut child_lis = std::mem::take(&mut f.li_texts);
                if f.local == "li" {
                    let t = f.direct_text.trim().to_string();
                    if !t.is_empty() {
                        child_lis.push(t);
                    }
                }
                if let Some(parent) = stack.last_mut() {
                    parent.li_texts.extend(child_lis);
                }
            }
            if let Some(mut f) = closing {
                resolve_pending(&mut f, &mut out);
                if XMP_TARGETS.contains(&f.local.as_str()) {
                    let content = frame_content(&f);
                    insert_target(&mut out, &f.local.clone(), &content);
                }
                let mut child_lis = std::mem::take(&mut f.li_texts);
                if f.local == "li" {
                    let t = f.direct_text.trim().to_string();
                    if !t.is_empty() {
                        child_lis.push(t);
                    }
                }
                if let Some(parent) = stack.last_mut() {
                    parent.li_texts.extend(child_lis);
                }
            }
            i = gt + 1;
            continue;
        }
        // Opening tag.
        let Some(gt) = find_tag_end(text, i + 1) else {
            break;
        };
        let mut tag_body = &text[i + 1..gt];
        let self_closing = tag_body.trim_end().ends_with('/');
        if self_closing {
            tag_body = tag_body.trim_end();
            tag_body = &tag_body[..tag_body.len() - 1];
        }
        let (raw_name, attrs) = parse_xmp_tag_head(tag_body);
        let local = raw_name.rsplit(':').next().unwrap_or(raw_name).to_string();
        let pending_attrs: Vec<(String, String)> = attrs
            .into_iter()
            .filter_map(|(an, av)| {
                let alocal = an.rsplit(':').next().unwrap_or(&an).to_string();
                let v = av.trim().to_string();
                if XMP_TARGETS.contains(&alocal.as_str()) && !v.is_empty() {
                    Some((alocal, v))
                } else {
                    None
                }
            })
            .collect();
        // A child start finalises the parent's text/attrs resolution.
        if let Some(parent) = stack.last_mut() {
            if !parent.saw_child {
                parent.saw_child = true;
                resolve_pending(parent, &mut out);
            }
        }
        if self_closing {
            for (an, av) in &pending_attrs {
                insert_target(&mut out, an, av);
            }
            if local == "li" {
                // Empty self-closed li carries no text.
            } else if let Some(parent) = stack.last_mut() {
                let _ = parent;
            }
        } else {
            stack.push(Frame {
                local: local.clone(),
                pending_attrs,
                direct_text: String::new(),
                saw_child: false,
                pending_resolved: false,
                li_texts: Vec::new(),
            });
        }
        i = gt + 1;
    }
    // EOF: finalise any unclosed frames innermost-first.
    while let Some(mut f) = stack.pop() {
        resolve_pending(&mut f, &mut out);
        if XMP_TARGETS.contains(&f.local.as_str()) {
            let content = frame_content(&f);
            insert_target(&mut out, &f.local.clone(), &content);
        }
        let mut child_lis = std::mem::take(&mut f.li_texts);
        if f.local == "li" {
            let t = crate::sidecar_parsers::html_unescape(f.direct_text.trim());
            if !t.is_empty() {
                child_lis.push(t);
            }
        }
        if let Some(parent) = stack.last_mut() {
            parent.li_texts.extend(child_lis);
        }
    }
    out
}

/// Find the `>` closing a tag, ignoring `>` inside single/double quotes.
fn find_tag_end(text: &str, from: usize) -> Option<usize> {
    let bytes = text.as_bytes();
    let mut quote: Option<u8> = None;
    let mut i = from;
    while i < bytes.len() {
        match quote {
            Some(q) => {
                if bytes[i] == q {
                    quote = None;
                }
            }
            None => match bytes[i] {
                b'"' | b'\'' => quote = Some(bytes[i]),
                b'>' => return Some(i),
                _ => {}
            },
        }
        i += 1;
    }
    None
}

fn parse_xmp_tag_head(tag_body: &str) -> (&str, Vec<(String, String)>) {
    let tb = tag_body.as_bytes();
    let mut p = 0usize;
    while p < tb.len() && !tb[p].is_ascii_whitespace() {
        p += 1;
    }
    let raw_name = &tag_body[..p];
    let mut attrs: Vec<(String, String)> = Vec::new();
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
                aval = crate::sidecar_parsers::html_unescape(&tag_body[vs..p]);
                if p < tb.len() {
                    p += 1;
                }
            } else {
                let vs = p;
                while p < tb.len() && !tb[p].is_ascii_whitespace() && tb[p] != b'/' {
                    p += 1;
                }
                aval = crate::sidecar_parsers::html_unescape(&tag_body[vs..p]);
            }
        }
        attrs.push((aname, aval));
    }
    (raw_name, attrs)
}

// ---------------------------------------------------------------------------
// Prompt -> tags (upstream tags.py algorithm)
// ---------------------------------------------------------------------------

const STOPWORDS: &[&str] = &[
    "a",
    "an",
    "are",
    "artwork",
    "at",
    "atmosphere",
    "background",
    "by",
    "creates",
    "creating",
    "depicted",
    "depicting",
    "detailed",
    "effect",
    "features",
    "featuring",
    "for",
    "foreground",
    "from",
    "having",
    "holding",
    "illustration",
    "in",
    "into",
    "is",
    "lighting",
    "linework",
    "making",
    "of",
    "on",
    "onto",
    "palettes",
    "photo",
    "scene",
    "sitting",
    "standing",
    "textures",
    "that",
    "the",
    "these",
    "this",
    "those",
    "to",
    "was",
    "wearing",
    "were",
    "while",
    "with",
];
const START_PATTERNS: &[&str] = &[
    "are",
    "atmosphere is",
    "creating",
    "depicted",
    "features",
    "featuring",
    "from a",
    "having",
    "holding",
    "in a",
    "is",
    "lighting is",
    "making",
    "of a",
    "on a",
    "sitting",
    "standing",
    "was",
    "wearing",
    "were",
    "with a",
];

fn split_prompt_segments(text: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let mut cur = String::new();
    let mut depth: i32 = 0;
    let mut in_quotes = false;
    for c in text.chars() {
        match c {
            '(' | '[' | '{' if !in_quotes => {
                depth += 1;
                cur.push(c);
            }
            ')' | ']' | '}' if !in_quotes => {
                if depth > 0 {
                    depth -= 1;
                }
                cur.push(c);
            }
            '"' if depth == 0 => {
                in_quotes = !in_quotes;
                cur.push(c);
            }
            ',' | '\n' if depth == 0 && !in_quotes => {
                out.push(std::mem::take(&mut cur));
            }
            _ => cur.push(c),
        }
    }
    if !cur.is_empty() || !text.is_empty() {
        out.push(cur);
    }
    out.into_iter().map(|s| s.trim().to_string()).collect()
}

fn opens_wrap_all(s: &str) -> Option<(usize, usize)> {
    // If s starts with ([{ and the matching close is at the very end
    // (depth never returns to 0 mid-string), return (open_len, close_start).
    let chars: Vec<char> = s.chars().collect();
    if chars.is_empty() || !"([{".contains(chars[0]) {
        return None;
    }
    let mut depth = 0i32;
    for (i, c) in chars.iter().enumerate() {
        match c {
            '(' | '[' | '{' => depth += 1,
            ')' | ']' | '}' => {
                depth -= 1;
                if depth == 0 && i != chars.len() - 1 {
                    return None;
                }
            }
            _ => {}
        }
    }
    if depth != 0 {
        return None;
    }
    // leading bracket run length
    let mut lead = 0;
    while lead < chars.len() && "([{".contains(chars[lead]) {
        lead += 1;
    }
    let mut trail = chars.len();
    while trail > lead && ")]}".contains(chars[trail - 1]) {
        trail -= 1;
    }
    Some((lead, trail))
}

fn strip_enclosing_brackets(seg: &str) -> String {
    let mut s = seg.trim().to_string();
    loop {
        let prev = s.clone();
        // regex pass: ^[(\[{]+(.+?)(?::[0-9.]+)?[\)\]}]+$
        {
            let chars: Vec<char> = s.chars().collect();
            let mut lead = 0;
            while lead < chars.len() && "([{".contains(chars[lead]) {
                lead += 1;
            }
            let mut trail = chars.len();
            while trail > lead && ")]}".contains(chars[trail - 1]) {
                trail -= 1;
            }
            if lead > 0 && trail < chars.len() && trail > lead {
                // optional :weight before trailing brackets
                let inner: String = chars[lead..trail].iter().collect();
                let inner = match inner.rfind(':') {
                    Some(colon) => {
                        let w = &inner[colon + 1..];
                        if !w.is_empty() && w.chars().all(|c| c.is_ascii_digit() || c == '.') {
                            inner[..colon].trim_end().to_string()
                        } else {
                            inner
                        }
                    }
                    None => inner,
                };
                s = inner.trim().to_string();
            }
        }
        // matching-pair pass
        if let Some((lead, trail)) = opens_wrap_all(&s) {
            let chars: Vec<char> = s.chars().collect();
            if trail > lead {
                s = chars[lead..trail]
                    .iter()
                    .collect::<String>()
                    .trim()
                    .to_string();
            }
        }
        if s == prev {
            break;
        }
    }
    s
}

fn is_prose_segment(seg: &str) -> bool {
    let lower = seg.to_lowercase();
    // sentence boundary: \b[a-z]{2,}[.!?]\s+[A-Za-z]
    {
        let bytes = lower.as_bytes();
        let mut i = 0;
        while i + 2 < bytes.len() {
            if bytes[i].is_ascii_lowercase() {
                let mut j = i;
                while j < bytes.len() && bytes[j].is_ascii_lowercase() {
                    j += 1;
                }
                if j - i >= 2 && j < bytes.len() && matches!(bytes[j], b'.' | b'!' | b'?') {
                    let mut k = j + 1;
                    let mut spaces = 0;
                    while k < bytes.len() && bytes[k].is_ascii_whitespace() {
                        k += 1;
                        spaces += 1;
                    }
                    if spaces > 0 && k < bytes.len() && bytes[k].is_ascii_alphabetic() {
                        return true;
                    }
                }
                i = j;
            } else {
                i += 1;
            }
        }
    }
    // start patterns (^pattern\b, longest first irrelevant for boolean)
    for pat in START_PATTERNS {
        if let Some(after) = lower.strip_prefix(pat) {
            if after.is_empty()
                || !after
                    .chars()
                    .next()
                    .map(|c| c.is_ascii_alphanumeric())
                    .unwrap_or(false)
            {
                return true;
            }
        }
    }
    let words: Vec<&str> = lower
        .split_whitespace()
        .map(|w| w.trim_matches(|c| ".,;:\"'!?".contains(c)))
        .filter(|w| !w.is_empty())
        .collect();
    let stop_count = words.iter().filter(|w| STOPWORDS.contains(w)).count();
    if stop_count >= 2 {
        return true;
    }
    if lower.ends_with('.') && (words.len() >= 2 || stop_count >= 1) {
        return true;
    }
    if words.len() > 7 || seg.chars().count() > 55 {
        return true;
    }
    false
}

fn looks_like_sentence(seg: &str) -> bool {
    // sentence-boundary regex or start-pattern present anywhere at segment start
    let lower = seg.to_lowercase();
    let bytes = lower.as_bytes();
    let mut i = 0;
    while i + 2 < bytes.len() {
        if bytes[i].is_ascii_lowercase() {
            let mut j = i;
            while j < bytes.len() && bytes[j].is_ascii_lowercase() {
                j += 1;
            }
            if j - i >= 2 && j < bytes.len() && matches!(bytes[j], b'.' | b'!' | b'?') {
                return true;
            }
            i = j;
        } else {
            i += 1;
        }
    }
    START_PATTERNS.iter().any(|p| lower.starts_with(p))
}

pub(crate) fn extract_prompt_tags(prompt: &str) -> Vec<String> {
    // Strip directives: <...> and embedding:...
    let mut cleaned = String::new();
    let mut in_tag = false;
    for c in prompt.chars() {
        match c {
            '<' => in_tag = true,
            '>' => {
                in_tag = false;
                cleaned.push(' ');
            }
            _ if !in_tag => cleaned.push(c),
            _ => {}
        }
    }
    // remove embedding:\S+ (ASCII directive; byte-index safe for Unicode prompts)
    let mut no_embed = String::new();
    let bytes = cleaned.as_bytes();
    let mut i = 0usize;
    let mut last = 0usize;
    while i < bytes.len() {
        let boundary = i == 0 || !(bytes[i - 1].is_ascii_alphanumeric() || bytes[i - 1] == b'_');
        if boundary && i + 10 <= bytes.len() && bytes[i..i + 10].eq_ignore_ascii_case(b"embedding:")
        {
            let mut j = i + 10;
            while j < bytes.len() {
                let ch = cleaned[j..].chars().next().unwrap();
                if ch.is_whitespace() || ch == ',' {
                    break;
                }
                j += ch.len_utf8();
            }
            if j > i + 10 {
                no_embed.push_str(&cleaned[last..i]);
                no_embed.push(' ');
                i = j;
                last = j;
                continue;
            }
        }
        if let Some(ch) = cleaned[i..].chars().next() {
            i += ch.len_utf8();
        } else {
            break;
        }
    }
    no_embed.push_str(&cleaned[last..]);
    let text = no_embed;

    let has_sep = text.contains(',') || text.contains('\n');
    let segments: Vec<String> = if !has_sep {
        let tokens: Vec<&str> = text.split_whitespace().collect();
        if tokens.len() >= 3 {
            let stop_count = tokens
                .iter()
                .filter(|w| {
                    STOPWORDS.contains(
                        &w.trim_matches(|c| ".,;:\"'!?".contains(c))
                            .to_lowercase()
                            .as_str(),
                    )
                })
                .count();
            let ends_sentence = text.trim_end().ends_with(['.', '!', '?']);
            if stop_count < 2 && !ends_sentence {
                tokens.iter().map(|t| t.to_string()).collect()
            } else {
                Vec::new()
            }
        } else {
            tokens.iter().map(|t| t.to_string()).collect()
        }
    } else {
        split_prompt_segments(&text)
    };

    let mut worklist: Vec<String> = segments;
    let mut out: Vec<String> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    let mut idx = 0;
    while idx < worklist.len() {
        let seg = worklist[idx].clone();
        idx += 1;
        let trimmed = seg.trim();
        if trimmed.eq_ignore_ascii_case("BREAK") || trimmed.eq_ignore_ascii_case("AND") {
            continue;
        }
        let unwrapped = strip_enclosing_brackets(trimmed);
        let unwrapped = unwrapped.trim().to_string();
        if unwrapped != trimmed && (unwrapped.contains(',') || unwrapped.contains('\n')) {
            if looks_like_sentence(&unwrapped) {
                continue;
            }
            let subs = split_prompt_segments(&unwrapped);
            if subs.len() > 1 {
                for (pos, sub) in subs.into_iter().enumerate() {
                    worklist.insert(idx + pos, sub);
                }
                continue;
            }
        }
        // Explicitly quoted segments are tags, not prose — even when their
        // words are stopwords (e.g. `"a, a"` normalizes to one tag).
        let quoted = trimmed.len() >= 2 && trimmed.starts_with('"') && trimmed.ends_with('"');
        if !quoted && is_prose_segment(&unwrapped) {
            continue;
        }
        let mut cleaned_seg = unwrapped.trim_matches(|c| " ,;\"'".contains(c)).to_string();
        while cleaned_seg.ends_with('.') && !cleaned_seg.ends_with("..") {
            cleaned_seg.pop();
        }
        // strip one leading conjunction/article (never inside quoted tags)
        if !quoted {
            let lower = cleaned_seg.to_lowercase();
            for conj in ["and ", "with ", "a ", "an ", "the "] {
                if lower.starts_with(conj) {
                    cleaned_seg = cleaned_seg[conj.len()..].to_string();
                    break;
                }
            }
        }
        let normalized = cleaned_seg
            .to_lowercase()
            .split_whitespace()
            .collect::<Vec<_>>()
            .join("_");
        if normalized.is_empty() {
            continue;
        }
        if normalized.split('_').count() > 7 || normalized.chars().count() > 55 {
            continue;
        }
        if seen.insert(normalized.clone()) {
            out.push(normalized);
        }
    }
    out
}

// ---------------------------------------------------------------------------
// Backends
// ---------------------------------------------------------------------------

fn parse_a1111_parameters(text: &str) -> Map<String, Value> {
    const KNOWN_KEYS: &[&str] = &[
        "steps:",
        "sampler:",
        "cfg scale:",
        "seed:",
        "size:",
        "model:",
        "model hash:",
        "clip skip:",
        "denoising strength:",
        "hires upscale:",
        "hires upscaler:",
        "version:",
        "hashes:",
        "schedule type:",
        "controlnet",
    ];
    let mut positive: Vec<String> = Vec::new();
    let mut negative: Vec<String> = Vec::new();
    let mut param_lines: Vec<String> = Vec::new();
    #[derive(PartialEq)]
    enum State {
        Positive,
        Negative,
        Params,
    }
    let mut state = State::Positive;
    for raw_line in text.lines() {
        let line = raw_line.trim();
        if line.is_empty() {
            continue;
        }
        let ll = line.to_lowercase();
        if state != State::Params && ll.starts_with("negative prompt:") {
            state = State::Negative;
            let content = line[line.find(':').unwrap() + 1..].trim();
            if !content.is_empty() {
                negative.push(content.to_string());
            }
            continue;
        }
        let key_hits = KNOWN_KEYS.iter().filter(|k| ll.contains(**k)).count();
        let is_param_line = state == State::Params
            || key_hits >= 2
            || ["steps:", "seed:", "controlnet", "size:"]
                .iter()
                .any(|k| ll.contains(k));
        if is_param_line {
            state = State::Params;
            param_lines.push(line.trim_end_matches(',').to_string());
            continue;
        }
        match state {
            State::Positive => positive.push(line.to_string()),
            State::Negative => negative.push(line.to_string()),
            State::Params => unreachable!(),
        }
    }
    let joined_params = param_lines.join(", ");
    // tokenize respecting quotes at depth 0 and {} [] nesting
    let mut tokens: Vec<String> = Vec::new();
    {
        let mut cur = String::new();
        let mut depth: i32 = 0;
        let mut in_quote: Option<char> = None;
        for c in joined_params.chars() {
            match c {
                '\'' | '"' if depth == 0 => {
                    match in_quote {
                        Some(q) if q == c => in_quote = None,
                        None => in_quote = Some(c),
                        _ => {}
                    }
                    cur.push(c);
                }
                '{' | '[' if in_quote.is_none() => {
                    depth += 1;
                    cur.push(c);
                }
                '}' | ']' if in_quote.is_none() => {
                    if depth > 0 {
                        depth -= 1;
                    }
                    cur.push(c);
                }
                ',' if depth == 0 && in_quote.is_none() => {
                    tokens.push(std::mem::take(&mut cur));
                }
                _ => cur.push(c),
            }
        }
        if !cur.trim().is_empty() {
            tokens.push(cur);
        }
    }
    let mut out: Map<String, Value> = Map::new();
    out.insert("software".into(), json!("Automatic1111"));
    let prompt = positive.join("\n").trim().to_string();
    let neg = negative.join("\n").trim().to_string();
    if !prompt.is_empty() {
        out.insert("prompt".into(), json!(prompt));
    }
    if !neg.is_empty() {
        out.insert("negative_prompt".into(), json!(neg));
    }
    for tok in tokens {
        let tok = tok.trim();
        if tok.is_empty() {
            continue;
        }
        let Some(colon) = tok.find(':') else { continue };
        let key = tok[..colon].trim().to_lowercase();
        let mut val = tok[colon + 1..].trim().to_string();
        if (val.starts_with('"') && val.ends_with('"') && val.len() >= 2)
            || (val.starts_with('\'') && val.ends_with('\'') && val.len() >= 2)
        {
            val = val[1..val.len() - 1].trim().to_string();
        }
        let v = coerce(&json!(val));
        match key.as_str() {
            "steps" => out.insert("steps".into(), v),
            "sampler" => {
                out.insert("sampler".into(), v);
                None
            }
            "schedule type" => {
                out.insert("scheduler".into(), v);
                None
            }
            "cfg scale" => {
                out.insert("cfg_scale".into(), v);
                None
            }
            "seed" => {
                out.insert("seed".into(), v);
                None
            }
            "model" => {
                out.insert("model".into(), v);
                None
            }
            "model hash" => {
                out.insert("model_hash".into(), v);
                None
            }
            "clip skip" => {
                out.insert("clip_skip".into(), v);
                None
            }
            "denoising strength" => {
                out.insert("denoise".into(), v);
                None
            }
            "vae" => {
                out.insert("vae".into(), v);
                None
            }
            "version" => {
                out.insert("version".into(), v);
                None
            }
            "size" => None,
            other => {
                let map_key = other.replace(' ', "_");
                let params = out
                    .entry("additional_parameters".to_string())
                    .or_insert_with(|| json!({}));
                if params.is_object() {
                    params[map_key] = v;
                }
                None
            }
        };
    }
    // Size: WxH in the joined params text (upstream `\bSize:\s*(\d+)\s*x\s*(\d+)\b`).
    if let Some((w, h)) = extract_a1111_size(&joined_params) {
        out.insert("width".into(), json!(w));
        out.insert("height".into(), json!(h));
    }
    let keep = ["prompt", "negative_prompt", "seed", "steps"]
        .iter()
        .any(|k| out.get(*k).map(value_truthy).unwrap_or(false));
    if !keep {
        // degenerate fallback: whole text as prompt, no software
        let mut fallback: Map<String, Value> = Map::new();
        fallback.insert("prompt".into(), json!(text.trim()));
        return fallback;
    }
    out
}

fn extract_a1111_size(text: &str) -> Option<(i64, i64)> {
    let bytes = text.as_bytes();
    let mut i = 0usize;
    while i + 5 <= bytes.len() {
        let boundary = i == 0 || !(bytes[i - 1].is_ascii_alphanumeric() || bytes[i - 1] == b'_');
        if boundary && bytes[i..i + 5].eq_ignore_ascii_case(b"size:") {
            let mut j = i + 5;
            while j < bytes.len() && bytes[j].is_ascii_whitespace() {
                j += 1;
            }
            let ds = j;
            while j < bytes.len() && bytes[j].is_ascii_digit() {
                j += 1;
            }
            if j == ds {
                i += 5;
                continue;
            }
            let w = &text[ds..j];
            while j < bytes.len() && bytes[j].is_ascii_whitespace() {
                j += 1;
            }
            if j >= bytes.len() || !matches!(bytes[j], b'x' | b'X') {
                i += 5;
                continue;
            }
            j += 1;
            while j < bytes.len() && bytes[j].is_ascii_whitespace() {
                j += 1;
            }
            let hs = j;
            while j < bytes.len() && bytes[j].is_ascii_digit() {
                j += 1;
            }
            if j == hs {
                i += 5;
                continue;
            }
            let h = &text[hs..j];
            let after_ok =
                j >= bytes.len() || !(bytes[j].is_ascii_alphanumeric() || bytes[j] == b'_');
            if after_ok {
                if let (Ok(w), Ok(h)) = (w.parse::<i64>(), h.parse::<i64>()) {
                    return Some((w, h));
                }
            }
        }
        i += 1;
    }
    None
}

fn detect_a1111(raw: &Value) -> Option<String> {
    const KNOWN_PARAM_KEYS: &[&str] = &[
        "steps:",
        "sampler:",
        "cfg scale:",
        "seed:",
        "size:",
        "model:",
        "model hash:",
        "clip skip:",
        "denoising strength:",
        "hires upscale:",
        "hires upscaler:",
        "version:",
        "hashes:",
        "schedule type:",
        "controlnet",
    ];
    let mut detected = false;
    for key in ["parameters", "Parameters", "user_comment"] {
        if let Some(s) = raw.get(key).and_then(Value::as_str) {
            let lower = s.to_lowercase();
            let hits = KNOWN_PARAM_KEYS
                .iter()
                .filter(|k| lower.contains(**k))
                .count();
            if hits >= 2
                || (hits >= 1
                    && ["steps:", "seed:", "negative prompt:"]
                        .iter()
                        .any(|k| lower.contains(k)))
            {
                detected = true;
                break;
            }
        }
    }
    if !detected {
        return None;
    }
    for key in [
        "parameters",
        "Parameters",
        "user_comment",
        "description",
        "Description",
    ] {
        if let Some(s) = raw.get(key).and_then(Value::as_str) {
            let t = s.trim();
            if !t.is_empty() {
                return Some(t.to_string());
            }
        }
    }
    None
}

fn parse_swarmui(raw: &Value) -> Option<Map<String, Value>> {
    // Select container (`raw` itself, `parameters` dict, or parsed JSON parameters)
    // so both `sui_image_params` and `sui_extra_data` come from the same payload.
    let container: Value = if raw.get("sui_image_params").is_some() {
        raw.clone()
    } else {
        let p = raw.get("parameters")?;
        if p.get("sui_image_params").is_some() {
            p.clone()
        } else {
            let parsed = try_parse_json(p);
            if parsed.get("sui_image_params").is_some() {
                parsed
            } else {
                return None;
            }
        }
    };
    let params = container
        .get("sui_image_params")
        .cloned()
        .unwrap_or(Value::Null);
    let mut out: Map<String, Value> = Map::new();
    out.insert("software".into(), json!("SwarmUI"));
    if !params.is_object() {
        return Some(out);
    }
    let mut additional: Map<String, Value> = Map::new();
    let known = [
        "prompt",
        "negativeprompt",
        "model",
        "seed",
        "steps",
        "cfgscale",
        "sampler",
        "scheduler",
        "width",
        "height",
        "vae",
    ];
    if let Some(obj) = params.as_object() {
        for (k2, v) in obj {
            match k2.as_str() {
                "prompt" => set_str(&mut out, "prompt", v),
                "negativeprompt" => set_str(&mut out, "negative_prompt", v),
                "model" => set_str(&mut out, "model", v),
                "sampler" => set_str(&mut out, "sampler", v),
                "scheduler" => set_str(&mut out, "scheduler", v),
                "vae" => {
                    if value_truthy(v) {
                        let vv = coerce(v);
                        out.insert("vae".into(), vv);
                    }
                }
                "seed" | "steps" | "width" | "height" => set_num(&mut out, k2, v),
                "cfgscale" => set_num(&mut out, "cfg_scale", v),
                other if !known.contains(&other) => {
                    additional.insert(other.to_string(), v.clone());
                }
                _ => {}
            }
        }
    }
    if let Some(extra) = container.get("sui_extra_data") {
        if extra.as_object().map(|o| !o.is_empty()).unwrap_or(false) {
            additional.insert("extra_data".into(), extra.clone());
        }
    }
    if !additional.is_empty() {
        out.insert("additional_parameters".into(), Value::Object(additional));
    }
    Some(out)
}

const NEGATIVE_KEYWORDS: &[&str] = &[
    "bad",
    "worst",
    "ugly",
    "deformed",
    "blurry",
    "low quality",
    "watermark",
    "jpeg artifacts",
    "extra limbs",
    "missing limbs",
];

fn is_negative_text(text: &str) -> bool {
    let lower = text.to_lowercase();
    NEGATIVE_KEYWORDS.iter().any(|kw| {
        // word-boundary-ish containment
        let mut idx = 0;
        while let Some(pos) = lower[idx..].find(kw) {
            let start = idx + pos;
            let end = start + kw.len();
            let before_ok = start == 0 || !lower.as_bytes()[start - 1].is_ascii_alphanumeric();
            let after_ok = end >= lower.len() || !lower.as_bytes()[end].is_ascii_alphanumeric();
            if before_ok && after_ok {
                return true;
            }
            idx = start + kw.len();
        }
        false
    })
}

fn classify_pos_neg(texts: &[String]) -> (Vec<String>, Vec<String>) {
    let mut pos = Vec::new();
    let mut neg = Vec::new();
    for t in texts {
        if is_negative_text(t) {
            neg.push(t.clone());
        } else {
            pos.push(t.clone());
        }
    }
    (pos, neg)
}

fn join_dedup(parts: &[String]) -> String {
    let mut seen = HashSet::new();
    let mut out: Vec<&str> = Vec::new();
    for t in parts {
        if seen.insert(t.clone()) {
            out.push(t);
        }
    }
    out.join("\n\n")
}

fn parse_comfyui_graph(
    graph: &Map<String, Value>,
    include_workflow: bool,
    whole_workflow: &Value,
) -> Map<String, Value> {
    let mut out: Map<String, Value> = Map::new();
    out.insert("software".into(), json!("ComfyUI"));
    let class_of = |id: &str| -> String {
        graph
            .get(id)
            .and_then(|n| n.get("class_type"))
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string()
    };
    let inputs_of = |id: &str| -> Map<String, Value> {
        graph
            .get(id)
            .and_then(|n| n.get("inputs"))
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default()
    };
    let is_sampler = |ct: &str| {
        ct.contains("KSampler")
            || ct.contains("SamplerCustom")
            || ct.contains("FluxSampler")
            || ct.contains("BasicGuider")
    };
    let is_output = |ct: &str| {
        ct.contains("SaveImage") || ct.contains("PreviewImage") || ct.contains("VAEDecode")
    };
    let samplers: Vec<String> = graph
        .keys()
        .filter(|id| is_sampler(&class_of(id)))
        .cloned()
        .collect();
    let primary: Option<String> = {
        let mut found = None;
        for (id, _node) in graph.iter() {
            if !is_output(&class_of(id)) {
                continue;
            }
            for (_k, v) in inputs_of(id).iter() {
                if let Some(arr) = v.as_array() {
                    if let Some(first) = arr.first().and_then(Value::as_str) {
                        if samplers.iter().any(|s| s == first) {
                            found = Some(first.to_string());
                            break;
                        }
                    }
                }
            }
            if found.is_some() {
                break;
            }
        }
        found.or_else(|| samplers.first().cloned())
    };

    fn trace_text(
        graph: &Map<String, Value>,
        val: &Value,
        visited: &mut HashSet<String>,
    ) -> Vec<String> {
        let Some(arr) = val.as_array() else {
            return Vec::new();
        };
        let Some(nid) = arr.first().and_then(Value::as_str) else {
            return Vec::new();
        };
        if !visited.insert(nid.to_string()) {
            return Vec::new();
        }
        let Some(node) = graph.get(nid) else {
            return Vec::new();
        };
        let ct = node
            .get("class_type")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let inputs = node
            .get("inputs")
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();
        let is_text_node = ct.contains("CLIPTextEncode")
            || ct == "ShowText"
            || ct == "CR Prompt Text"
            || ct == "easy prompt";
        if is_text_node {
            if inputs.contains_key("text_g") || inputs.contains_key("text_l") {
                let mut parts: Vec<String> = Vec::new();
                let tg = inputs
                    .get("text_g")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .trim();
                let tl = inputs
                    .get("text_l")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .trim();
                if !tg.is_empty() {
                    parts.push(tg.to_string());
                }
                if !tl.is_empty() && tl != tg {
                    parts.push(tl.to_string());
                }
                if parts.is_empty() {
                    return Vec::new();
                }
                return vec![parts.join("\n")];
            }
            if let Some(t) = inputs.get("text").and_then(Value::as_str) {
                let trimmed = t.trim();
                if !trimmed.is_empty() {
                    return vec![trimmed.to_string()];
                }
            }
        }
        let mut results: Vec<String> = Vec::new();
        for (iname, ival) in inputs.iter() {
            let lname = iname.to_lowercase();
            if lname.contains("conditioning")
                || lname.contains("positive")
                || lname.contains("negative")
                || lname.contains("guider")
            {
                for t in trace_text(graph, ival, visited) {
                    if !results.contains(&t) {
                        results.push(t);
                    }
                }
            }
        }
        results
    }

    let mut positive_texts: Vec<String> = Vec::new();
    let mut negative_texts: Vec<String> = Vec::new();
    if let Some(pid) = &primary {
        let inputs = inputs_of(pid);
        for key in ["positive", "guider", "conditioning"] {
            if let Some(v) = inputs.get(key) {
                let mut visited = HashSet::new();
                positive_texts = trace_text(graph, v, &mut visited);
                if !positive_texts.is_empty() {
                    break;
                }
            }
        }
        if let Some(v) = inputs.get("negative") {
            let mut visited = HashSet::new();
            negative_texts = trace_text(graph, v, &mut visited);
        }
        // Settings from primary sampler (first-wins).
        for (src_key, dst_key) in [
            ("seed", "seed"),
            ("steps", "steps"),
            ("cfg", "cfg_scale"),
            ("sampler_name", "sampler"),
            ("scheduler", "scheduler"),
            ("denoise", "denoise"),
        ] {
            if let Some(v) = inputs.get(src_key) {
                if !out.contains_key(dst_key) {
                    out.insert(dst_key.to_string(), coerce(v));
                }
            }
        }
    }

    // Global scan in node order.
    let mut all_clip_texts: Vec<String> = Vec::new();
    for (nid, node) in graph.iter() {
        let ct = class_of(nid);
        let inputs = inputs_of(nid);
        if ct.contains("CLIPTextEncode") {
            if let Some(t) = inputs.get("text").and_then(Value::as_str) {
                if !t.is_empty() && !all_clip_texts.contains(&t.to_string()) {
                    all_clip_texts.push(t.to_string());
                }
            }
        }
        if ct.contains("CheckpointLoaderSimple") || ct.contains("CheckpointLoader") {
            if let Some(v) = inputs.get("ckpt_name") {
                set_str(&mut out, "model", v);
            }
        }
        if ct.contains("UNETLoader") {
            if let Some(v) = inputs.get("unet_name") {
                set_str(&mut out, "model", v);
            }
        }
        if ct.contains("VAELoader") && !out.contains_key("vae") {
            if let Some(v) = inputs.get("vae_name") {
                let vv = coerce(v);
                out.insert("vae".into(), vv);
            }
        }
        if ct.contains("KSamplerSelect") && !out.contains_key("sampler") {
            if let Some(v) = inputs.get("sampler_name") {
                set_str(&mut out, "sampler", v);
            }
        }
        if ct.contains("BasicScheduler") {
            if !out.contains_key("scheduler") {
                if let Some(v) = inputs.get("scheduler") {
                    set_str(&mut out, "scheduler", v);
                }
            }
            if !out.contains_key("steps") {
                if let Some(v) = inputs.get("steps") {
                    out.insert("steps".into(), coerce(v));
                }
            }
            if !out.contains_key("denoise") {
                if let Some(v) = inputs.get("denoise") {
                    out.insert("denoise".into(), coerce(v));
                }
            }
        }
        if (ct.contains("RandomNoise") || ct.contains("KSampler")) && !out.contains_key("seed") {
            for k in ["noise_seed", "seed"] {
                if let Some(v) = inputs.get(k) {
                    out.insert("seed".into(), coerce(v));
                    break;
                }
            }
        }
        if ct.contains("EmptyLatentImage") {
            if !out.contains_key("width") {
                if let Some(v) = inputs.get("width") {
                    out.insert("width".into(), coerce(v));
                }
            }
            if !out.contains_key("height") {
                if let Some(v) = inputs.get("height") {
                    out.insert("height".into(), coerce(v));
                }
            }
        }
        let _ = node;
    }

    let mut positive_prompts = positive_texts.clone();
    let mut negative_prompts = negative_texts.clone();
    if positive_prompts.is_empty() && !all_clip_texts.is_empty() {
        let mut fallback_texts: Vec<String> = Vec::new();
        for (nid, node) in graph.iter() {
            let ct = class_of(nid);
            if ct.contains("CLIPTextEncode") {
                if let Some(t) = inputs_of(nid).get("text").and_then(Value::as_str) {
                    let trimmed = t.trim();
                    if !trimmed.is_empty() {
                        fallback_texts.push(trimmed.to_string());
                    }
                }
            }
            let _ = node;
        }
        if fallback_texts.len() == 1 {
            positive_prompts.push(fallback_texts[0].clone());
        } else if fallback_texts.len() >= 2 {
            let (pos_cands, neg_cands) = classify_pos_neg(&fallback_texts);
            positive_prompts.extend(pos_cands);
            negative_prompts.extend(neg_cands);
            if positive_prompts.is_empty() {
                positive_prompts.push(fallback_texts[0].clone());
                positive_prompts.truncate(1);
                negative_prompts.push(fallback_texts[1].clone());
            }
        }
    }
    if !positive_prompts.is_empty() {
        out.insert("prompt".into(), json!(join_dedup(&positive_prompts)));
    }
    if !negative_prompts.is_empty() {
        out.insert(
            "negative_prompt".into(),
            json!(join_dedup(&negative_prompts)),
        );
    }
    if include_workflow {
        out.insert("workflow".into(), whole_workflow.clone());
    }
    out
}

fn parse_comfyui_litegraph(
    nodes: &[Value],
    include_workflow: bool,
    whole_workflow: &Value,
) -> Map<String, Value> {
    let mut out: Map<String, Value> = Map::new();
    out.insert("software".into(), json!("ComfyUI"));
    let mut texts: Vec<String> = Vec::new();
    for node in nodes {
        let ntype = node.get("type").and_then(Value::as_str).unwrap_or("");
        let widgets = node
            .get("widgets_values")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        if ntype.contains("CLIPTextEncode") {
            if let Some(t) = widgets.first().and_then(Value::as_str) {
                let trimmed = t.trim();
                if !trimmed.is_empty() {
                    texts.push(trimmed.to_string());
                }
            }
        }
        if matches!(
            ntype,
            "CheckpointLoaderSimple" | "CheckpointLoader" | "UNETLoader"
        ) {
            if let Some(v) = widgets.first() {
                set_str(&mut out, "model", v);
            }
        } else if matches!(ntype, "KSampler" | "KSamplerAdvanced") {
            // positional: 0 seed, 1 skipped, 2 steps, 3 cfg, 4 sampler, 5 scheduler, 6 denoise
            if let Some(v) = widgets.first() {
                out.insert("seed".into(), coerce(v));
            }
            if let Some(v) = widgets.get(2) {
                let digits = v
                    .as_str()
                    .map(|s| !s.is_empty() && s.chars().all(|c| c.is_ascii_digit()))
                    .unwrap_or(v.is_i64() || v.is_u64());
                if digits {
                    out.insert("steps".into(), coerce(v));
                }
            }
            if let Some(v) = widgets.get(3) {
                if v.is_number() || v.is_string() {
                    out.insert("cfg_scale".into(), coerce(v));
                }
            }
            if let Some(v) = widgets.get(4).filter(|v| v.is_string()) {
                set_str(&mut out, "sampler", v);
            }
            if let Some(v) = widgets.get(5).filter(|v| v.is_string()) {
                set_str(&mut out, "scheduler", v);
            }
            if let Some(v) = widgets.get(6) {
                if v.is_number() || v.is_string() {
                    out.insert("denoise".into(), coerce(v));
                }
            }
        }
    }
    if texts.len() == 1 {
        out.insert("prompt".into(), json!(texts[0]));
    } else if texts.len() >= 2 {
        let (pos_cands, neg_cands) = classify_pos_neg(&texts);
        if !pos_cands.is_empty() {
            out.insert("prompt".into(), json!(join_dedup(&pos_cands)));
        }
        if !neg_cands.is_empty() {
            out.insert("negative_prompt".into(), json!(join_dedup(&neg_cands)));
        }
        if !out.contains_key("prompt") {
            out.insert("prompt".into(), json!(texts[0]));
            out.insert("negative_prompt".into(), json!(texts[1]));
        }
    }
    if include_workflow {
        out.insert("workflow".into(), whole_workflow.clone());
    }
    out
}

fn parse_comfyui(raw: &Value) -> Option<Map<String, Value>> {
    let has_top_workflow = raw.get("workflow").is_some();
    for key in ["prompt", "workflow"] {
        let Some(base_val) = raw.get(key) else {
            continue;
        };
        let parsed = try_parse_json(base_val);
        let include_workflow = !has_top_workflow;
        let accept = |out: &Map<String, Value>| -> bool {
            ["prompt", "seed", "model"]
                .iter()
                .any(|k| out.get(*k).map(value_truthy).unwrap_or(false))
        };
        match &parsed {
            Value::Object(map) => {
                if let Some(nodes) = map.get("nodes").and_then(Value::as_array) {
                    let out = parse_comfyui_litegraph(nodes, include_workflow, &parsed);
                    if accept(&out) {
                        return Some(out);
                    }
                } else if map.values().any(|v| v.get("class_type").is_some()) {
                    let out = parse_comfyui_graph(map, include_workflow, &parsed);
                    if accept(&out) {
                        return Some(out);
                    }
                }
            }
            Value::Array(_) => {
                // treated as litegraph nodes list
                if let Some(arr) = parsed.as_array() {
                    let out = parse_comfyui_litegraph(arr, include_workflow, &parsed);
                    if accept(&out) {
                        return Some(out);
                    }
                }
            }
            _ => {}
        }
    }
    None
}

fn parse_fooocus(raw: &Value) -> Option<Map<String, Value>> {
    if let Some(f) = raw.get("fooocus") {
        return Some(parse_fooocus_metadata(f));
    }
    for key in [
        "parameters",
        "Parameters",
        "Comment",
        "user_comment",
        "description",
        "Description",
    ] {
        let Some(val) = raw.get(key) else { continue };
        let parsed = if val.is_string() {
            try_parse_json(val)
        } else {
            val.clone()
        };
        if let Some(obj) = parsed.as_object() {
            if ["fooocus", "guidance_scale", "base_model", "prompt"]
                .iter()
                .any(|k| obj.contains_key(*k))
            {
                return Some(parse_fooocus_metadata(&parsed));
            }
        }
        if let Some(s) = val.as_str() {
            let lower = s.to_lowercase();
            if lower.contains("fooocus") || lower.contains("guidance scale:") {
                return Some(parse_fooocus_metadata(val));
            }
        }
    }
    None
}

fn extract_fooocus_resolution(res_str: &str, data: &mut Map<String, Value>) {
    let bytes = res_str.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i].is_ascii_digit() {
            let ds = i;
            while i < bytes.len() && bytes[i].is_ascii_digit() {
                i += 1;
            }
            let w = &res_str[ds..i];
            let mut j = i;
            while j < bytes.len() && bytes[j].is_ascii_whitespace() {
                j += 1;
            }
            if j < bytes.len() && matches!(bytes[j], b',' | b'*' | b'x' | b'X') {
                j += 1;
                while j < bytes.len() && bytes[j].is_ascii_whitespace() {
                    j += 1;
                }
                let hs = j;
                while j < bytes.len() && bytes[j].is_ascii_digit() {
                    j += 1;
                }
                if j > hs {
                    let h = &res_str[hs..j];
                    if let (Ok(w), Ok(h)) = (w.parse::<i64>(), h.parse::<i64>()) {
                        data.insert("width".into(), json!(w));
                        data.insert("height".into(), json!(h));
                        return;
                    }
                }
            }
        } else {
            let ch = res_str[i..].chars().next().unwrap();
            i += ch.len_utf8();
        }
    }
}

fn parse_fooocus_metadata(raw: &Value) -> Map<String, Value> {
    let mut data: Map<String, Value> = Map::new();
    data.insert("software".into(), json!("Fooocus"));
    if !value_truthy(raw) && !raw.is_object() {
        return data;
    }
    let owned;
    let raw_ref: &Value = if let Some(s) = raw.as_str() {
        let parsed = try_parse_json(raw);
        if parsed.is_object() {
            owned = parsed;
            &owned
        } else {
            return parse_fooocus_text(s, data);
        }
    } else {
        if !raw.is_object() {
            return data;
        }
        raw
    };
    let Some(obj) = raw_ref.as_object() else {
        return data;
    };
    if let Some(v) = obj.get("prompt").filter(|v| value_truthy(v)) {
        data.insert("prompt".into(), json!(py_str(v).trim()));
    }
    if let Some(v) = obj.get("negative_prompt").filter(|v| value_truthy(v)) {
        data.insert("negative_prompt".into(), json!(py_str(v).trim()));
    }
    if let Some(v) = obj.get("base_model").filter(|v| value_truthy(v)) {
        data.insert("model".into(), json!(py_str(v).trim()));
    } else if let Some(v) = obj.get("base_model_name").filter(|v| value_truthy(v)) {
        data.insert("model".into(), json!(py_str(v).trim()));
    }
    if let Some(v) = obj.get("sampler").filter(|v| value_truthy(v)) {
        data.insert("sampler".into(), json!(py_str(v).trim()));
    } else if let Some(v) = obj.get("sampler_name").filter(|v| value_truthy(v)) {
        data.insert("sampler".into(), json!(py_str(v).trim()));
    }
    if let Some(v) = obj.get("scheduler").filter(|v| value_truthy(v)) {
        data.insert("scheduler".into(), json!(py_str(v).trim()));
    }
    if let Some(v) = obj.get("seed") {
        data.insert("seed".into(), coerce(&Value::String(py_str(v))));
    }
    if let Some(v) = obj.get("steps") {
        data.insert("steps".into(), coerce(&Value::String(py_str(v))));
    }
    if let Some(v) = obj.get("guidance_scale") {
        data.insert("cfg_scale".into(), coerce(&Value::String(py_str(v))));
    } else if let Some(v) = obj.get("cfg") {
        data.insert("cfg_scale".into(), coerce(&Value::String(py_str(v))));
    }
    if let Some(v) = obj.get("resolution") {
        extract_fooocus_resolution(&py_str(v), &mut data);
    }
    let known = [
        "prompt",
        "negative_prompt",
        "base_model",
        "base_model_name",
        "sampler",
        "sampler_name",
        "scheduler",
        "seed",
        "steps",
        "guidance_scale",
        "cfg",
        "resolution",
    ];
    let mut additional: Map<String, Value> = Map::new();
    for (k, v) in obj {
        if !known.contains(&k.as_str()) {
            additional.insert(k.clone(), v.clone());
        }
    }
    if !additional.is_empty() {
        data.insert("additional_parameters".into(), Value::Object(additional));
    }
    data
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
        Value::Number(n) => n.to_string(),
        other => other.to_string(),
    }
}

fn parse_fooocus_text(text: &str, mut data: Map<String, Value>) -> Map<String, Value> {
    let mut positive_lines: Vec<String> = Vec::new();
    let mut negative_lines: Vec<String> = Vec::new();
    let mut additional: Map<String, Value> = Map::new();
    let mut state = "positive";
    for raw_line in text.lines() {
        let line_clean = raw_line.trim();
        if line_clean.is_empty() {
            continue;
        }
        let line_lower = line_clean.to_lowercase();
        if line_lower.starts_with("negative prompt:") {
            state = "negative";
            let neg_content = line_clean["negative prompt:".len()..].trim();
            if !neg_content.is_empty() {
                negative_lines.push(neg_content.to_string());
            }
            continue;
        }
        if let Some((key_raw, val_raw)) = line_clean.split_once(':') {
            let key = key_raw.trim().to_lowercase();
            let val = val_raw.trim();
            match key.as_str() {
                "base model" | "base_model" => {
                    state = "params";
                    data.insert("model".into(), json!(val));
                    continue;
                }
                "sampler" | "sampler_name" => {
                    state = "params";
                    data.insert("sampler".into(), json!(val));
                    continue;
                }
                "scheduler" | "schedule type" => {
                    state = "params";
                    data.insert("scheduler".into(), json!(val));
                    continue;
                }
                "seed" => {
                    state = "params";
                    data.insert("seed".into(), coerce(&json!(val)));
                    continue;
                }
                "steps" | "step" => {
                    state = "params";
                    data.insert("steps".into(), coerce(&json!(val)));
                    continue;
                }
                "guidance scale" | "guidance_scale" | "cfg scale" => {
                    state = "params";
                    data.insert("cfg_scale".into(), coerce(&json!(val)));
                    continue;
                }
                "resolution" => {
                    state = "params";
                    extract_fooocus_resolution(val, &mut data);
                    continue;
                }
                _ => {
                    let extra_sig = [
                        "fooocus",
                        "sharpness",
                        "adm",
                        "refiner",
                        "styles",
                        "performance",
                    ]
                    .iter()
                    .any(|k| key.contains(k));
                    if state == "params" || extra_sig {
                        state = "params";
                        let clean_k = key.split_whitespace().collect::<Vec<_>>().join("_");
                        additional.insert(clean_k, coerce(&json!(val)));
                        continue;
                    }
                }
            }
        }
        if state == "positive" {
            positive_lines.push(line_clean.to_string());
        } else if state == "negative" {
            negative_lines.push(line_clean.to_string());
        }
    }
    if !positive_lines.is_empty() {
        data.insert("prompt".into(), json!(positive_lines.join("\n").trim()));
    }
    if !negative_lines.is_empty() {
        data.insert(
            "negative_prompt".into(),
            json!(negative_lines.join("\n").trim()),
        );
    }
    if !additional.is_empty() {
        data.insert("additional_parameters".into(), Value::Object(additional));
    }
    data
}

fn parse_novelai(raw: &Value) -> Option<Map<String, Value>> {
    let cand: Value = if let Some(c) = raw.get("Comment") {
        try_parse_json(c)
    } else {
        let d = raw.get("description").or_else(|| raw.get("Description"))?;
        try_parse_json(d)
    };
    if cand.get("prompt").is_none() && cand.get("uc").is_none() {
        return None;
    }
    let mut out: Map<String, Value> = Map::new();
    out.insert("software".into(), json!("NovelAI"));
    let mut additional: Map<String, Value> = Map::new();
    if let Some(obj) = cand.as_object() {
        for (k, v) in obj {
            match k.as_str() {
                "prompt" => set_str(&mut out, "prompt", v),
                "uc" => set_str(&mut out, "negative_prompt", v),
                "negative_prompt" => {
                    if !out.contains_key("negative_prompt") {
                        set_str(&mut out, "negative_prompt", v);
                    }
                }
                "model" => set_str(&mut out, "model", v),
                "sampler" => set_str(&mut out, "sampler", v),
                "seed" | "steps" | "width" | "height" => set_num(&mut out, k, v),
                "scale" => set_num(&mut out, "cfg_scale", v),
                other => {
                    additional.insert(other.to_string(), v.clone());
                }
            }
        }
    }
    if !additional.is_empty() {
        out.insert("additional_parameters".into(), Value::Object(additional));
    }
    Some(out)
}

fn parse_invokeai(raw: &Value) -> Option<Map<String, Value>> {
    let src = raw
        .get("invokeai_metadata")
        .or_else(|| raw.get("sd-metadata"))?;
    let parsed = try_parse_json(src);
    let mut out: Map<String, Value> = Map::new();
    out.insert("software".into(), json!("InvokeAI"));
    if let Some(p) = parsed.get("positive_prompt") {
        set_str(&mut out, "prompt", p);
    }
    if let Some(p) = parsed.get("negative_prompt") {
        set_str(&mut out, "negative_prompt", p);
    }
    match parsed.get("model") {
        Some(Value::Object(m)) => {
            if let Some(n) = m.get("name").and_then(Value::as_str) {
                out.insert("model".into(), json!(n));
            } else if let Some(n) = m.get("model_name").and_then(Value::as_str) {
                out.insert("model".into(), json!(n));
            } else {
                out.insert("model".into(), json!(Value::Object(m.clone()).to_string()));
            }
        }
        Some(v) => set_str(&mut out, "model", v),
        None => {}
    }
    for k in ["steps", "cfg_scale", "seed", "width", "height"] {
        if let Some(v) = parsed.get(k) {
            set_num(&mut out, k, v);
        }
    }
    if let Some(image) = parsed.get("image") {
        if !out.contains_key("prompt") {
            match image.get("prompt") {
                Some(Value::Array(arr)) => {
                    let joined = arr
                        .iter()
                        .map(|x| {
                            x.as_str()
                                .map(|s| s.to_string())
                                .or_else(|| {
                                    x.get("prompt")
                                        .and_then(Value::as_str)
                                        .map(|s| s.to_string())
                                })
                                .unwrap_or_default()
                        })
                        .filter(|s| !s.is_empty())
                        .collect::<Vec<_>>()
                        .join("\n");
                    if !joined.is_empty() {
                        out.insert("prompt".into(), json!(joined));
                    }
                }
                Some(v) => set_str(&mut out, "prompt", v),
                None => {}
            }
        }
        for k in ["steps", "cfg_scale", "seed"] {
            if !out.contains_key(k) {
                if let Some(v) = image.get(k) {
                    set_num(&mut out, k, v);
                }
            }
        }
        if !out.contains_key("sampler") {
            if let Some(v) = image.get("sampler") {
                set_str(&mut out, "sampler", v);
            }
        }
    }
    Some(out)
}

/// Normalize AI metadata from a raw metadata dict (upstream detect.py).
pub(crate) fn normalize_ai_metadata(raw: &Value) -> Value {
    let Some(obj) = raw.as_object() else {
        return json!({});
    };
    if obj.is_empty() {
        return json!({});
    }
    let raw_v = Value::Object(obj.clone());
    let mut result: Option<Map<String, Value>> = None;
    if let Some(mut out) = parse_swarmui(&raw_v) {
        if has_truthy(&out) {
            result = Some(std::mem::take(&mut out));
        }
    }
    if result.is_none() {
        if let Some(out) = parse_fooocus(&raw_v) {
            if has_truthy(&out) {
                result = Some(out);
            }
        }
    }
    if result.is_none() {
        if let Some(out) = parse_comfyui(&raw_v) {
            if has_truthy(&out) {
                result = Some(out);
            }
        }
    }
    if result.is_none() {
        if let Some(out) = parse_novelai(&raw_v) {
            if has_truthy(&out) {
                result = Some(out);
            }
        }
    }
    if result.is_none() {
        if let Some(out) = parse_invokeai(&raw_v) {
            if has_truthy(&out) {
                result = Some(out);
            }
        }
    }
    if result.is_none() {
        if let Some(text) = detect_a1111(&raw_v) {
            let out = parse_a1111_parameters(&text);
            if has_truthy(&out) {
                result = Some(out);
            }
        }
    }
    let mut out = match result {
        Some(o) => o,
        None => {
            // Fallback: first non-empty prompt-like string.
            let mut fallback: Map<String, Value> = Map::new();
            for k in ["prompt", "description", "Description", "image_description"] {
                if let Some(s) = raw_v
                    .get(k)
                    .and_then(Value::as_str)
                    .map(|s| s.trim())
                    .filter(|s| !s.is_empty())
                {
                    fallback.insert("prompt".into(), json!(s));
                    break;
                }
            }
            if fallback.is_empty() {
                return json!({});
            }
            fallback
        }
    };
    if let Some(p) = out
        .get("prompt")
        .and_then(Value::as_str)
        .map(|s| s.to_string())
        .filter(|s| !s.is_empty())
    {
        if !out.contains_key("prompt_tags") {
            let tags = extract_prompt_tags(&p);
            out.insert("prompt_tags".into(), json!(tags));
        }
    }
    Value::Object(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a1111_parse() {
        let text = "masterpiece, 1girl, solo\nNegative prompt: blurry, worst quality\nSteps: 20, Sampler: Euler a, CFG scale: 7, Seed: 42, Size: 512x768, Model hash: abc123, Model: testmodel";
        let out = parse_a1111_parameters(text);
        assert_eq!(
            out.get("prompt").and_then(Value::as_str),
            Some("masterpiece, 1girl, solo")
        );
        assert_eq!(
            out.get("negative_prompt").and_then(Value::as_str),
            Some("blurry, worst quality")
        );
        assert_eq!(out.get("steps"), Some(&json!(20)));
        assert_eq!(out.get("cfg_scale"), Some(&json!(7)));
        assert_eq!(out.get("seed"), Some(&json!(42)));
        assert_eq!(out.get("width"), Some(&json!(512)));
        assert_eq!(out.get("height"), Some(&json!(768)));
        assert_eq!(out.get("model"), Some(&json!("testmodel")));
    }

    #[test]
    fn prompt_tag_extraction() {
        let tags = extract_prompt_tags("(masterpiece:1.2), 1girl, sitting, a detailed portrait of a woman in a garden with flowers, bad-hands");
        assert!(tags.contains(&"masterpiece".to_string()), "{:?}", tags);
        assert!(tags.contains(&"1girl".to_string()), "{:?}", tags);
        assert!(!tags.iter().any(|t| t.contains(' ')), "{:?}", tags);
    }

    #[test]
    fn prompt_prose_dropped() {
        let tags = extract_prompt_tags("a detailed portrait of a woman sitting in a garden");
        assert!(tags.is_empty(), "{:?}", tags);
    }

    #[test]
    fn normalize_fallback_prompt() {
        let out = normalize_ai_metadata(&json!({"description": "1girl, solo, masterpiece"}));
        assert_eq!(
            out.get("prompt").and_then(Value::as_str),
            Some("1girl, solo, masterpiece")
        );
        assert!(out.get("prompt_tags").is_some());
    }

    #[test]
    fn xmp_packet_parse() {
        let xmp = br#"<x:xmpmeta><rdf:RDF><rdf:Description exif:UserComment="hello world" photoshop:DateCreated="2024-01-01T00:00:00"/></rdf:RDF></x:xmpmeta>"#;
        let out = parse_xmp_packet(xmp);
        assert_eq!(
            out.get("UserComment").and_then(Value::as_str),
            Some("hello world")
        );
    }

    #[test]
    fn xmp_packet_upstream_cases() {
        // Upstream test_parse_xmp_packet (attr UserComment + nested rdf:Alt li).
        let xmp_xml = r#"<?xpacket begin="" id="W5M0MpCehiHzreSzNTczkc9d"?>
<x:xmpmeta xmlns:x="adobe:ns:meta/">
 <rdf:RDF xmlns:rdf="http://www.w3.org/1999/02/22-rdf-syntax-ns#">
  <rdf:Description xmlns:exif="http://ns.adobe.com/exif/1.0/"
                   xmlns:dc="http://purl.org/dc/elements/1.1/"
                   exif:UserComment="masterpiece, 1girl in forest">
   <dc:description>
    <rdf:Alt>
     <rdf:li xml:lang="x-default">detailed prompt description</rdf:li>
    </rdf:Alt>
   </dc:description>
  </rdf:Description>
 </rdf:RDF>
</x:xmpmeta>
<?xpacket end="w"?>"#;
        let parsed = parse_xmp_packet(xmp_xml.as_bytes());
        assert_eq!(
            parsed.get("UserComment").and_then(Value::as_str),
            Some("masterpiece, 1girl in forest")
        );
        assert_eq!(
            parsed.get("description").and_then(Value::as_str),
            Some("detailed prompt description")
        );

        // Upstream test_xmp_description_rdf_alt_resolution: the rdf:Description
        // ancestor also matches the "Description" target and picks up the li.
        let xmp2 = r#"<x:xmpmeta xmlns:x="adobe:ns:meta/">
 <rdf:RDF xmlns:rdf="http://www.w3.org/1999/02/22-rdf-syntax-ns#">
  <rdf:Description xmlns:dc="http://purl.org/dc/elements/1.1/">
   <dc:description>
    <rdf:Alt>
     <rdf:li xml:lang="x-default">a peaceful forest with sunlight rays</rdf:li>
    </rdf:Alt>
   </dc:description>
  </rdf:Description>
 </rdf:RDF>
</x:xmpmeta>"#;
        let parsed2 = parse_xmp_packet(xmp2.as_bytes());
        assert_eq!(
            parsed2.get("Description").and_then(Value::as_str),
            Some("a peaceful forest with sunlight rays")
        );
    }

    #[test]
    fn xmp_packet_document_order_and_quoting() {
        // Attribute on a parent element beats the same-named child element.
        let x = br#"<rdf:RDF><rdf:Description exif:UserComment="attr wins"><exif:UserComment>elem loses</exif:UserComment></rdf:Description></rdf:RDF>"#;
        assert_eq!(
            parse_xmp_packet(x)
                .get("UserComment")
                .and_then(Value::as_str),
            Some("attr wins")
        );
        // Element direct text beats its own attribute (ElementTree order).
        let x = br#"<dc:description dc:description="attr">direct text</dc:description>"#;
        assert_eq!(
            parse_xmp_packet(x)
                .get("description")
                .and_then(Value::as_str),
            Some("direct text")
        );
        // Single-quoted attr, '>' inside quoted value, trimmed value.
        let x = br#"<rdf:Description parameters='  a > b, c  ' prompt="x > y"/>"#;
        let out = parse_xmp_packet(x);
        assert_eq!(
            out.get("parameters").and_then(Value::as_str),
            Some("a > b, c")
        );
        assert_eq!(out.get("prompt").and_then(Value::as_str), Some("x > y"));
        // Comments are skipped even when they contain target-looking markup.
        let x = br#"<!-- <exif:UserComment>fake</exif:UserComment> --><exif:UserComment>real</exif:UserComment>"#;
        assert_eq!(
            parse_xmp_packet(x)
                .get("UserComment")
                .and_then(Value::as_str),
            Some("real")
        );
        // CDATA is literal text of its element.
        let x = br#"<dc:description><![CDATA[a <b> c]]></dc:description>"#;
        assert_eq!(
            parse_xmp_packet(x)
                .get("description")
                .and_then(Value::as_str),
            Some("a <b> c")
        );
        // Direct text before rdf:li wins over the li fallback (ET .text).
        let x = br#"<dc:description>direct<rdf:Alt><rdf:li>li text</rdf:li></rdf:Alt></dc:description>"#;
        assert_eq!(
            parse_xmp_packet(x)
                .get("description")
                .and_then(Value::as_str),
            Some("direct")
        );
        // Multiple li items join with newline.
        let x = br#"<dc:description><rdf:Seq><rdf:li>one</rdf:li><rdf:li>two</rdf:li></rdf:Seq></dc:description>"#;
        assert_eq!(
            parse_xmp_packet(x)
                .get("description")
                .and_then(Value::as_str),
            Some("one\ntwo")
        );
    }

    #[test]
    fn user_comment_decode() {
        let mut b = b"ASCII\0\0\0".to_vec();
        b.extend_from_slice(b"hello");
        assert_eq!(decode_exif_user_comment_bytes(&b).as_deref(), Some("hello"));
    }

    #[test]
    fn prompt_tags_unicode_and_edge_loops() {
        // Non-ASCII prompts must not panic on byte/char indexing.
        let tags = extract_prompt_tags("初音ミク, 1girl, \"hello, world\", solo");
        assert!(tags.contains(&"1girl".to_string()), "{:?}", tags);
        assert!(tags.contains(&"solo".to_string()), "{:?}", tags);
        assert!(tags.contains(&"hello,_world".to_string()), "{:?}", tags);
        let tags2 = extract_prompt_tags("1girl), solo");
        assert!(tags2.contains(&"solo".to_string()), "{:?}", tags2);
        let tags3 = extract_prompt_tags("embedding:foo, 1girl, Éclair");
        assert!(tags3.contains(&"1girl".to_string()), "{:?}", tags3);
    }

    #[test]
    fn a1111_negative_only_and_strict_size() {
        let text = "Negative prompt: bad\nSteps: 20, Sampler: Euler, Size: 512, Seed: 42";
        let out = parse_a1111_parameters(text);
        assert_eq!(
            out.get("software").and_then(Value::as_str),
            Some("Automatic1111")
        );
        assert_eq!(
            out.get("negative_prompt").and_then(Value::as_str),
            Some("bad")
        );
        assert_eq!(out.get("steps"), Some(&json!(20)));
        assert_eq!(out.get("seed"), Some(&json!(42)));
        assert!(out.get("width").is_none(), "{:?}", out);
        assert!(out.get("height").is_none(), "{:?}", out);
    }

    #[test]
    fn fooocus_text_metadata() {
        let text = concat!(
            "neon cyberpunk alleyway at dusk\n",
            "Negative prompt: ugly, cartoon\n",
            "Resolution: 1024*1024\n",
            "Base Model: juggernautXL\n",
            "Sampler: dpmpp_2m\n",
            "Schedule type: karras\n",
            "Seed: 54321\n",
            "Steps: 28\n",
            "Guidance Scale: 6.5\n",
            "Fooocus V2 Expansion: cinematic neon glow"
        );
        let out = parse_fooocus_metadata(&json!(text));
        assert_eq!(out.get("software").and_then(Value::as_str), Some("Fooocus"));
        assert_eq!(
            out.get("prompt").and_then(Value::as_str),
            Some("neon cyberpunk alleyway at dusk")
        );
        assert_eq!(
            out.get("negative_prompt").and_then(Value::as_str),
            Some("ugly, cartoon")
        );
        assert_eq!(
            out.get("model").and_then(Value::as_str),
            Some("juggernautXL")
        );
        assert_eq!(out.get("width"), Some(&json!(1024)));
        assert_eq!(out.get("height"), Some(&json!(1024)));
        assert_eq!(out.get("seed"), Some(&json!(54321)));
        assert_eq!(out.get("steps"), Some(&json!(28)));
        assert_eq!(out.get("cfg_scale"), Some(&json!(6.5)));
        assert!(out
            .get("additional_parameters")
            .and_then(|v| v.get("fooocus_v2_expansion"))
            .is_some());
    }

    #[cfg(test)]
    mod property_tests {
        use super::super::*;
        use proptest::prelude::*;

        fn uni_char() -> impl Strategy<Value = char> {
            prop::sample::select(vec![
                'a', 'B', '1', '_', ' ', ',', '"', '\'', '(', ')', '[', ']', '{', '}', '\n', '<',
                '>', '&', ';', ':', '=', '*', '-', '.', '/', '\\', 'é', 'ü', 'É', '初', '音', 'ミ',
                '🦀', '\t',
            ])
        }

        fn uni_string(max: usize) -> impl Strategy<Value = String> {
            prop::collection::vec(uni_char(), 0..max)
                .prop_map(|cs| cs.into_iter().collect::<String>())
        }

        fn chars_from(pool: Vec<char>, max: usize) -> impl Strategy<Value = String> {
            prop::collection::vec(prop::sample::select(pool), 0..max)
                .prop_map(|cs| cs.into_iter().collect::<String>())
        }

        /// Safe single-token tag: starts with a letter, then letters/digits/_.
        fn safe_tag() -> impl Strategy<Value = String> {
            (
                prop::sample::select("abcdefghijklmnopqrstuvwxyz".chars().collect::<Vec<char>>()),
                prop::collection::vec(
                    prop::sample::select(
                        "abcdefghijklmnopqrstuvwxyz0123456789_"
                            .chars()
                            .collect::<Vec<char>>(),
                    ),
                    0..9usize,
                ),
            )
                .prop_map(|(first, rest)| {
                    let mut s = String::new();
                    s.push(first);
                    s.extend(rest);
                    s
                })
        }

        fn phrase() -> impl Strategy<Value = String> {
            prop::collection::vec(safe_tag(), 0..4usize).prop_map(|w| w.join(" "))
        }

        fn json_pool() -> impl Strategy<Value = Value> {
            prop_oneof![
                Just(Value::Null),
                Just(json!(true)),
                Just(json!(false)),
                Just(json!(0)),
                Just(json!(42)),
                Just(json!(7.5)),
                Just(json!("false")),
                Just(json!("null")),
                Just(json!("true")),
                Just(json!(" ")),
                uni_string(10).prop_map(|s| json!(s)),
                prop::collection::vec(safe_tag(), 0..3usize).prop_map(|v| json!(v)),
                Just(json!({})),
                Just(json!({"prompt": "1girl, solo"})),
                Just(json!({"prompt": 123})),
                Just(json!({"sui_image_params": {"prompt": "x", "seed": 1}})),
                Just(json!({"fooocus": {"prompt": "y"}})),
                Just(json!([])),
                Just(json!(["a", "b"])),
            ]
        }

        fn assert_tag_invariants(tags: &[String]) {
            let mut seen = std::collections::HashSet::new();
            for t in tags {
                assert!(!t.is_empty(), "empty tag in {:?}", tags);
                assert!(seen.insert(t.clone()), "duplicate tag {:?}", tags);
                assert!(
                    !t.chars().any(|c| c.is_whitespace()),
                    "tag with whitespace {:?}",
                    t
                );
                assert_eq!(t.to_lowercase(), *t);
                assert!(t.chars().count() <= 55, "overlong tag {:?}", t);
                assert!(
                    t.split('_').count() <= 7,
                    "too many underscore parts {:?}",
                    t
                );
                assert!(!t.contains('<') && !t.contains('>'), "angle in {:?}", t);
            }
        }

        proptest! {
            #![proptest_config(ProptestConfig::with_cases(48))]

            #[test]
            fn prompt_tags_arbitrary_no_panic_invariants(s in uni_string(64)) {
                let tags = extract_prompt_tags(&s);
                assert_tag_invariants(&tags);
            }

            #[test]
            fn prompt_tags_delimiters_only_empty(
                s in chars_from(vec![' ', '\n', '\t', ','], 32)
            ) {
                prop_assert!(extract_prompt_tags(&s).is_empty(), "input {:?}", s);
            }

            #[test]
            fn prompt_tags_structured_present(
                tags in prop::collection::vec(safe_tag(), 1..6usize),
                wrapper in 0usize..3,
                quoted_a in safe_tag(),
                quoted_b in safe_tag(),
            ) {
                prop_assume!(tags.iter().all(|t| !STOPWORDS.contains(&t.as_str())
                    && !START_PATTERNS.contains(&t.as_str())
                    && t != "break"
                    && t != "and"));
                let segs: Vec<String> = tags
                    .iter()
                    .map(|t| match wrapper {
                        1 => format!("({}:1.2)", t),
                        2 => format!("(({}))", t),
                        _ => t.clone(),
                    })
                    .collect();
                let prompt = format!(
                    "embedding:some_model, <lora:foo:1.0>, {}, \"{}, {}\", café",
                    segs.join(", "),
                    quoted_a,
                    quoted_b
                );
                let out = extract_prompt_tags(&prompt);
                assert_tag_invariants(&out);
                for t in &tags {
                    prop_assert_eq!(
                        out.iter().filter(|x| *x == t).count(),
                        1,
                        "tag {} missing/duplicated in {:?} (prompt {:?})",
                        t,
                        out,
                        prompt
                    );
                }
                prop_assert!(
                    out.contains(&format!("{},_{}", quoted_a, quoted_b)),
                    "quoted segment not normalised in {:?}",
                    out
                );
                prop_assert!(out.contains(&"café".to_string()), "{:?}", out);
                prop_assert!(
                    !out.iter().any(|t| t == "some_model" || t.starts_with("lora:")),
                    "directive leaked into {:?}",
                    out
                );
            }

            #[test]
            fn prompt_tags_duplicate_collapses(t in safe_tag()) {
                prop_assume!(!STOPWORDS.contains(&t.as_str())
                    && !START_PATTERNS.contains(&t.as_str())
                    && t != "break"
                    && t != "and");
                let prompt = format!(
                    "{}, {}, ({}:1.1), {}",
                    t,
                    t.to_uppercase(),
                    t,
                    t
                );
                let out = extract_prompt_tags(&prompt);
                prop_assert_eq!(out.iter().filter(|x| *x == &t).count(), 1, "{:?}", out);
            }

            #[test]
            fn coerce_string_semantics(s in uni_string(14)) {
                let out = coerce(&json!(s));
                let t = s.trim();
                if t.is_empty() {
                    prop_assert_eq!(out, json!(""));
                } else if t.eq_ignore_ascii_case("true") {
                    prop_assert_eq!(out, json!(true));
                } else if t.eq_ignore_ascii_case("false") {
                    prop_assert_eq!(out, json!(false));
                } else if !t.contains('.') {
                    if let Ok(n) = t.parse::<i64>() {
                        prop_assert_eq!(out, json!(n));
                    } else {
                        prop_assert_eq!(out, json!(t));
                    }
                } else if let Ok(f) = t.parse::<f64>() {
                    prop_assert_eq!(out, json!(f));
                } else {
                    prop_assert_eq!(out, json!(t));
                }
            }

            #[test]
            fn truthiness_python_semantics(v in json_pool()) {
                let expected = match &v {
                    Value::Null => false,
                    Value::Bool(b) => *b,
                    Value::Number(n) => n.as_f64().map(|f| f != 0.0).unwrap_or(false),
                    Value::String(s) => !s.is_empty(),
                    Value::Array(a) => !a.is_empty(),
                    Value::Object(o) => !o.is_empty(),
                };
                prop_assert_eq!(value_truthy(&v), expected, "value {:?}", v);
            }

            #[test]
            fn try_parse_json_valid_and_invalid(
                entries in prop::collection::vec((prop::sample::select(vec!["a", "b", "prompt"]), safe_tag()), 0..3usize),
                padded in prop::bool::ANY,
            ) {
                let mut obj = Map::new();
                for (k, val) in &entries {
                    obj.insert(k.to_string(), json!(val));
                }
                let expected = Value::Object(obj);
                let text = serde_json::to_string(&expected).unwrap();
                let wrapped = if padded {
                    format!("  {}  ", text)
                } else {
                    text
                };
                prop_assert_eq!(try_parse_json(&json!(wrapped)), expected);
            }

            #[test]
            fn try_parse_json_invalid_wrapped_unchanged(idx in 0usize..5) {
                let s = ["{not json}", "[}", "{]", "[1,2", "{]x["][idx];
                prop_assert_eq!(try_parse_json(&json!(s)), json!(s));
            }

            #[test]
            fn a1111_structured(
                pos in phrase(),
                neg in phrase(),
                steps in 1i64..500,
                seed in 0i64..2_000_000_000,
                w in 1i64..4096,
                h in 1i64..4096,
                size_mode in 0usize..6,
                sep in prop::sample::select(vec!["x", "X", " x ", " X "]),
            ) {
                let size_str = match size_mode {
                    0 => format!("{}{}{}", w, sep, h),
                    1 => format!("{}", w),
                    2 => format!("{}x", w),
                    3 => format!("x{}", h),
                    4 => format!("{}x{}abc", w, h),
                    _ => String::new(),
                };
                let mut lines: Vec<String> = Vec::new();
                if !pos.is_empty() {
                    lines.push(pos.clone());
                }
                if !neg.is_empty() {
                    lines.push(format!("Negative prompt: {}", neg));
                }
                lines.push(format!(
                    "Steps: {}, Sampler: Euler a, CFG scale: 7.5, Seed: {}, Size: {}, Model: m1",
                    steps, seed, size_str
                ));
                let text = lines.join("\n");
                let out = parse_a1111_parameters(&text);
                prop_assert_eq!(
                    out.get("software").and_then(Value::as_str),
                    Some("Automatic1111"),
                    "{:?}",
                    out
                );
                if pos.trim().is_empty() {
                    prop_assert!(out.get("prompt").is_none(), "{:?}", out);
                } else {
                    prop_assert_eq!(
                        out.get("prompt").and_then(Value::as_str),
                        Some(pos.trim()),
                        "{:?}",
                        out
                    );
                }
                if neg.trim().is_empty() {
                    prop_assert!(out.get("negative_prompt").is_none(), "{:?}", out);
                } else {
                    prop_assert_eq!(
                        out.get("negative_prompt").and_then(Value::as_str),
                        Some(neg.trim()),
                        "{:?}",
                        out
                    );
                }
                prop_assert_eq!(out.get("steps"), Some(&json!(steps)), "{:?}", out);
                prop_assert_eq!(out.get("seed"), Some(&json!(seed)), "{:?}", out);
                prop_assert_eq!(out.get("cfg_scale"), Some(&json!(7.5)), "{:?}", out);
                if size_mode == 0 {
                    prop_assert_eq!(out.get("width"), Some(&json!(w)), "{:?}", out);
                    prop_assert_eq!(out.get("height"), Some(&json!(h)), "{:?}", out);
                } else {
                    prop_assert!(out.get("width").is_none(), "size {:?} -> {:?}", size_str, out);
                    prop_assert!(out.get("height").is_none(), "size {:?} -> {:?}", size_str, out);
                }
            }

            #[test]
            fn a1111_negative_only(neg in phrase(), steps in 1i64..500, seed in 0i64..1_000_000) {
                prop_assume!(!neg.trim().is_empty());
                let text = format!(
                    "Negative prompt: {}\nSteps: {}, Sampler: Euler, Size: 512x768, Seed: {}",
                    neg, steps, seed
                );
                let out = parse_a1111_parameters(&text);
                prop_assert_eq!(
                    out.get("software").and_then(Value::as_str),
                    Some("Automatic1111")
                );
                prop_assert!(out.get("prompt").is_none(), "{:?}", out);
                prop_assert_eq!(
                    out.get("negative_prompt").and_then(Value::as_str),
                    Some(neg.trim())
                );
                prop_assert_eq!(out.get("steps"), Some(&json!(steps)));
                prop_assert_eq!(out.get("seed"), Some(&json!(seed)));
            }

            #[test]
            fn a1111_arbitrary_invariants(text in uni_string(96)) {
                let out = parse_a1111_parameters(&text);
                if let Some(p) = out.get("prompt") {
                    prop_assert!(p.is_string(), "prompt not string: {:?}", out);
                    prop_assert!(!p.as_str().unwrap().is_empty() || out.get("software").is_none(), "{:?}", out);
                }
                if let Some(n) = out.get("negative_prompt") {
                    prop_assert!(n.is_string(), "{:?}", out);
                }
                let has_w = out.get("width").is_some();
                let has_h = out.get("height").is_some();
                prop_assert_eq!(has_w, has_h, "width/height pairing {:?}", out);
                if has_w {
                    prop_assert!(
                        out.get("width").and_then(Value::as_i64).map(|v| v >= 0).unwrap_or(false),
                        "{:?}",
                        out
                    );
                }
                if out.get("software").is_none() {
                    // Degenerate fallback: whole trimmed text as prompt, nothing else.
                    prop_assert_eq!(out.len(), 1, "{:?}", out);
                    prop_assert_eq!(
                        out.get("prompt").and_then(Value::as_str),
                        Some(text.trim()),
                        "{:?}",
                        out
                    );
                }
            }

            #[test]
            fn a1111_parameters_preference(m in 1000i64..9999, choice in 0usize..5) {
                let param_pos = format!("paramword{}", m);
                let user_pos = format!("userword{}", m + 1);
                let param_text = format!(
                    "{}\nSteps: 20, Sampler: Euler, Seed: 7, Size: 512x512, Model: pm",
                    param_pos
                );
                let user_text = format!(
                    "{}\nSteps: 30, Sampler: Euler, Seed: 8, Size: 256x256, Model: um",
                    user_pos
                );
                let params: Value = match choice {
                    0 => json!(""),
                    1 => json!("   "),
                    2 => json!("false"),
                    3 => json!("null"),
                    _ => json!(param_text),
                };
                let raw = json!({"parameters": params, "user_comment": user_text});
                let out = normalize_ai_metadata(&raw);
                let expected: &str = match choice {
                    0 | 1 => &user_pos,
                    2 => "false",
                    3 => "null",
                    _ => &param_pos,
                };
                let prompt = out.get("prompt").and_then(Value::as_str);
                prop_assert_eq!(
                    prompt,
                    Some(expected),
                    "choice {} raw {:?} out {:?}",
                    choice,
                    raw,
                    out
                );
            }

            #[test]
            fn xmp_packet_arbitrary_bytes(bytes in prop::collection::vec(0u8..=255, 0..256usize)) {
                let out = parse_xmp_packet(&bytes);
                for (k, v) in &out {
                    prop_assert!(XMP_TARGETS.contains(&k.as_str()), "key {:?}", k);
                    let s = v.as_str().unwrap_or_else(|| panic!("non-string {:?}", v));
                    prop_assert!(!s.is_empty() && s.trim() == s, "value {:?}", s);
                }
                prop_assert_eq!(parse_xmp_packet(&bytes), out);
            }

            #[test]
            fn xmp_packet_fragment_soup(
                frags in prop::collection::vec(
                    prop::sample::select(vec![
                        "<x:xmpmeta>", "<rdf:Description", "exif:UserComment=\"", "hello",
                        "\"", "</rdf:Description>", "</x:xmpmeta>", "<!--", "-->", "<![CDATA[",
                        "]]>", "<?xpacket", "?>", "é", "<dc:description>", "</dc:description>",
                        "prompt='x>y'", "<", ">", " ", "&amp;", "</exif:UserComment>",
                        "<exif:UserComment>", "'",
                    ]),
                    0..12usize,
                )
            ) {
                let text = frags.concat();
                let out = parse_xmp_packet(text.as_bytes());
                for (k, v) in &out {
                    prop_assert!(XMP_TARGETS.contains(&k.as_str()), "key {:?}", k);
                    let s = v.as_str().unwrap();
                    prop_assert!(!s.is_empty() && s.trim() == s, "value {:?}", s);
                }
            }

            #[test]
            fn xmp_attr_value_and_quoting(
                v in chars_from(
                    vec!['a', 'B', '1', '_', ' ', '>', '=', '/', '-', '.', ',', 'é', '初'],
                    20,
                ),
                single in prop::bool::ANY,
                unquoted_word in safe_tag(),
            ) {
                let q = if single { '\'' } else { '"' };
                let xml = format!(
                    "<rdf:Description exif:UserComment={}{}{}/>",
                    q, v, q
                );
                let out = parse_xmp_packet(xml.as_bytes());
                if v.trim().is_empty() {
                    prop_assert!(out.get("UserComment").is_none(), "{:?} for {:?}", out, xml);
                } else {
                    prop_assert_eq!(
                        out.get("UserComment").and_then(Value::as_str),
                        Some(v.trim()),
                        "xml {:?}",
                        xml
                    );
                }
                // Unquoted attribute form (parser tolerant path).
                let xml2 = format!("<rdf:Description exif:UserComment={}/>", unquoted_word);
                let out2 = parse_xmp_packet(xml2.as_bytes());
                prop_assert_eq!(
                    out2.get("UserComment").and_then(Value::as_str),
                    Some(unquoted_word.as_str()),
                    "{:?}",
                    xml2
                );
            }

            #[test]
            fn xmp_attr_entity_decoding(
                pre in safe_tag(),
                post in safe_tag(),
            ) {
                let xml = format!(
                    "<rdf:Description exif:UserComment=\"{} &amp; &#39;x&#x27; {}\"/>",
                    pre, post
                );
                let out = parse_xmp_packet(xml.as_bytes());
                let expected = format!("{} & 'x' {}", pre, post);
                prop_assert_eq!(
                    out.get("UserComment").and_then(Value::as_str),
                    Some(expected.as_str()),
                    "{:?}",
                    xml
                );
            }

            #[test]
            fn xmp_document_order(
                a in chars_from(vec!['a', '1', '_', ' ', '>', 'é'], 10),
                b in chars_from(vec!['b', '2', '_', ' ', '>', 'é', '"'], 10),
                mode in 0usize..2,
            ) {
                let (xml, expected) = if mode == 0 {
                    (
                        format!(
                            "<rdf:Description exif:UserComment=\"{}\"><exif:UserComment>{}</exif:UserComment></rdf:Description>",
                            a, b
                        ),
                        if !a.trim().is_empty() {
                            Some(a.trim().to_string())
                        } else if !b.trim().is_empty() {
                            Some(b.trim().to_string())
                        } else {
                            None
                        },
                    )
                } else {
                    (
                        format!(
                            "<exif:UserComment exif:UserComment=\"{}\">{}</exif:UserComment>",
                            a, b
                        ),
                        if !b.trim().is_empty() {
                            Some(b.trim().to_string())
                        } else if !a.trim().is_empty() {
                            Some(a.trim().to_string())
                        } else {
                            None
                        },
                    )
                };
                let out = parse_xmp_packet(xml.as_bytes());
                prop_assert_eq!(
                    out.get("UserComment").and_then(Value::as_str).map(|s| s.to_string()),
                    expected,
                    "mode {} xml {:?} out {:?}",
                    mode,
                    xml,
                    out
                );
            }

            #[test]
            fn xmp_truncated_structured(tag in safe_tag(), cut in 0usize..120) {
                let xml = format!(
                    "<x:xmpmeta><rdf:RDF><rdf:Description exif:UserComment=\"{}\"><dc:description><rdf:Alt><rdf:li>desc {}</rdf:li></rdf:Alt></dc:description></rdf:Description></rdf:RDF></x:xmpmeta>",
                    tag, tag
                );
                let bytes = xml.as_bytes();
                let truncated = &bytes[..cut.min(bytes.len())];
                let out = parse_xmp_packet(truncated);
                for (k, v) in &out {
                    prop_assert!(XMP_TARGETS.contains(&k.as_str()), "key {:?}", k);
                    let s = v.as_str().unwrap();
                    prop_assert!(!s.is_empty() && s.trim() == s, "value {:?}", s);
                }
            }

            #[test]
            fn exif_user_comment_bytes_arbitrary(bytes in prop::collection::vec(0u8..=255, 0..128usize)) {
                let out = decode_exif_user_comment_bytes(&bytes);
                if let Some(s) = &out {
                    prop_assert!(!s.is_empty(), "{:?}", bytes);
                    prop_assert_eq!(s.trim(), s.as_str());
                    prop_assert!(!s.contains('\0'), "{:?}", s);
                }
                prop_assert_eq!(decode_exif_user_comment_bytes(&bytes), out);
            }

            #[test]
            fn exif_user_comment_all_zero_none(len in 0usize..64) {
                let bytes = vec![0u8; len];
                prop_assert!(decode_exif_user_comment_bytes(&bytes).is_none());
            }

            #[test]
            fn exif_user_comment_roundtrips(
                words in prop::collection::vec(safe_tag(), 1..4usize),
                mode in 0usize..3,
            ) {
                let text = words.join(" ");
                let out = match mode {
                    0 => {
                        let mut b = b"ASCII\0\0\0".to_vec();
                        b.extend_from_slice(text.as_bytes());
                        decode_exif_user_comment_bytes(&b)
                    }
                    1 => {
                        let mut b = b"UNICODE\0".to_vec();
                        b.extend_from_slice(&[0xFF, 0xFE]);
                        for u in text.encode_utf16() {
                            b.extend_from_slice(&u.to_le_bytes());
                        }
                        decode_exif_user_comment_bytes(&b)
                    }
                    _ => decode_exif_user_comment_bytes(text.as_bytes()),
                };
                prop_assert_eq!(out.as_deref(), Some(text.as_str()), "mode {}", mode);

                // Str decoder: plain text passes through trimmed; UNICODE prefix stripped.
                let hello_in = format!("hello {}", text);
                let hello_got = decode_exif_user_comment_str(&hello_in);
                prop_assert_eq!(hello_got.as_deref(), Some(hello_in.trim()));
                let unicode_in = format!("UNICODE {}", text);
                let unicode_got = decode_exif_user_comment_str(&unicode_in);
                prop_assert_eq!(unicode_got.as_deref(), Some(text.as_str()));
                prop_assert!(decode_exif_user_comment_str("").is_none());
                prop_assert!(decode_exif_user_comment_str("   ").is_none());
            }

            #[test]
            fn swarmui_truthiness(prompt in json_pool(), neg in json_pool(), seed in json_pool()) {
                let raw = json!({
                    "sui_image_params": {
                        "prompt": prompt, "negativeprompt": neg, "seed": seed, "steps": "20"
                    }
                });
                let out = parse_swarmui(&raw).expect("swarmui container present");
                prop_assert_eq!(
                    out.get("software").and_then(Value::as_str),
                    Some("SwarmUI")
                );
                let expect_str = |v: &Value| -> Option<String> {
                    v.as_str()
                        .map(|s| s.trim().to_string())
                        .filter(|s| !s.is_empty())
                };
                prop_assert_eq!(
                    out.get("prompt").and_then(Value::as_str).map(|s| s.to_string()),
                    expect_str(&prompt),
                    "prompt {:?} -> {:?}",
                    prompt,
                    out
                );
                prop_assert_eq!(
                    out.get("negative_prompt").and_then(Value::as_str).map(|s| s.to_string()),
                    expect_str(&neg),
                    "neg {:?} -> {:?}",
                    neg,
                    out
                );
                let expected_seed = coerce(&seed);
                prop_assert_eq!(out.get("seed"), Some(&expected_seed), "{:?}", out);
                prop_assert_eq!(out.get("steps"), Some(&json!(20)), "{:?}", out);
            }

            #[test]
            fn fooocus_object_truthiness(prompt in json_pool()) {
                let raw = json!({"fooocus": {"prompt": prompt, "base_model": "m1"}});
                let out = parse_fooocus(&raw).expect("fooocus container present");
                prop_assert_eq!(
                    out.get("software").and_then(Value::as_str),
                    Some("Fooocus")
                );
                if value_truthy(&prompt) {
                    let expected_prompt = py_str(&prompt).trim().to_string();
                    prop_assert_eq!(
                        out.get("prompt").and_then(Value::as_str),
                        Some(expected_prompt.as_str()),
                        "prompt {:?} -> {:?}",
                        prompt,
                        out
                    );
                } else {
                    prop_assert!(out.get("prompt").is_none(), "{:?} -> {:?}", prompt, out);
                }
                if let Some(p) = out.get("prompt") {
                    prop_assert!(p.is_string(), "{:?}", out);
                }
                prop_assert_eq!(out.get("model").and_then(Value::as_str), Some("m1"));
            }

            #[test]
            fn fooocus_text_generated(
                pos_words in prop::collection::vec(safe_tag(), 1..4usize),
                neg_words in prop::collection::vec(safe_tag(), 1..3usize),
                w in 1i64..4096,
                h in 1i64..4096,
                sep in prop::sample::select(vec!["x", "*", "X", ",", " x "]),
                seed in 0i64..1_000_000_000,
                steps in 1i64..200,
            ) {
                let pos = pos_words.join(" ");
                let neg = neg_words.join(" ");
                let text = format!(
                    "{}\nNegative prompt: {}\nResolution: {}{}{}\nBase Model: juggernautXL\nSampler: dpmpp_2m\nSchedule type: karras\nSeed: {}\nSteps: {}\nGuidance Scale: 6.5\nFooocus V2 Expansion: glow",
                    pos, neg, w, sep, h, seed, steps
                );
                let out = parse_fooocus_metadata(&json!(text));
                prop_assert_eq!(out.get("prompt").and_then(Value::as_str), Some(pos.as_str()), "{:?}", out);
                prop_assert_eq!(
                    out.get("negative_prompt").and_then(Value::as_str),
                    Some(neg.as_str()),
                    "{:?}",
                    out
                );
                prop_assert_eq!(out.get("width"), Some(&json!(w)), "{:?}", out);
                prop_assert_eq!(out.get("height"), Some(&json!(h)), "{:?}", out);
                prop_assert_eq!(out.get("seed"), Some(&json!(seed)), "{:?}", out);
                prop_assert_eq!(out.get("steps"), Some(&json!(steps)), "{:?}", out);
                prop_assert_eq!(out.get("cfg_scale"), Some(&json!(6.5)), "{:?}", out);
            }

            #[test]
            fn comfyui_graph_structured(
                text in uni_string(40),
                seed in prop_oneof![Just(json!(42)), Just(json!("12345")), Just(json!(0))],
            ) {
                let graph_value = json!({
                    "1": {"class_type": "CLIPTextEncode", "inputs": {"text": text}},
                    "2": {"class_type": "KSampler", "inputs": {"positive": ["1", 0], "seed": seed, "steps": 20}},
                    "3": {"class_type": "SaveImage", "inputs": {"images": ["2", 0]}}
                });
                let graph = graph_value.as_object().unwrap().clone();
                let out = parse_comfyui_graph(&graph, false, &Value::Null);
                prop_assert_eq!(
                    out.get("software").and_then(Value::as_str),
                    Some("ComfyUI")
                );
                if text.trim().is_empty() {
                    prop_assert!(out.get("prompt").is_none(), "{:?}", out);
                } else {
                    prop_assert_eq!(
                        out.get("prompt").and_then(Value::as_str),
                        Some(text.trim()),
                        "text {:?} -> {:?}",
                        text,
                        out
                    );
                }
                let expected_seed = coerce(&seed);
                prop_assert_eq!(out.get("seed"), Some(&expected_seed), "{:?}", out);
                prop_assert_eq!(out.get("steps"), Some(&json!(20)), "{:?}", out);
                if let Some(p) = out.get("prompt") {
                    prop_assert!(p.is_string(), "{:?}", out);
                }
            }

            #[test]
            fn comfyui_litegraph_structured(
                pos in phrase(),
                neg_word in safe_tag(),
                sampler in prop::sample::select(vec!["euler", "dpmpp_2m", "ddim"]),
                seed in 0i64..1_000_000,
                steps in 1i64..200,
            ) {
                prop_assume!(!pos.trim().is_empty());
                let neg = format!("bad {}", neg_word);
                let nodes = json!([
                    {"type": "CLIPTextEncode", "widgets_values": [pos]},
                    {"type": "CLIPTextEncode", "widgets_values": [neg]},
                    {"type": "KSampler", "widgets_values": [seed, 0, steps, 7.0, sampler, "normal", 1.0]},
                ]);
                let arr = nodes.as_array().unwrap().clone();
                let out = parse_comfyui_litegraph(&arr, false, &Value::Null);
                prop_assert_eq!(
                    out.get("prompt").and_then(Value::as_str),
                    Some(pos.trim()),
                    "{:?}",
                    out
                );
                prop_assert_eq!(
                    out.get("negative_prompt").and_then(Value::as_str),
                    Some(neg.as_str()),
                    "{:?}",
                    out
                );
                prop_assert_eq!(out.get("seed"), Some(&json!(seed)), "{:?}", out);
                prop_assert_eq!(out.get("steps"), Some(&json!(steps)), "{:?}", out);
                prop_assert_eq!(
                    out.get("sampler").and_then(Value::as_str),
                    Some(sampler),
                    "{:?}",
                    out
                );
            }

            #[test]
            fn normalize_arbitrary_json_prompt_stays_string(
                entries in prop::collection::vec(
                    (
                        prop::sample::select(vec![
                            "prompt", "parameters", "description", "Comment",
                            "user_comment", "fooocus", "sui_image_params", "workflow",
                            "sui_extra_data", "invokeai_metadata", "Description",
                        ]),
                        json_pool(),
                    ),
                    0..6usize,
                )
            ) {
                let mut obj = Map::new();
                for (k, v) in &entries {
                    obj.insert(k.to_string(), v.clone());
                }
                let raw = Value::Object(obj);
                let out = normalize_ai_metadata(&raw);
                prop_assert!(out.is_object(), "{:?} -> {:?}", raw, out);
                if let Some(p) = out.get("prompt") {
                    prop_assert!(p.is_string(), "prompt not string: {:?} -> {:?}", raw, out);
                }
                if let Some(n) = out.get("negative_prompt") {
                    prop_assert!(n.is_string(), "negative not string: {:?}", out);
                }
                if let Some(sw) = out.get("software") {
                    prop_assert!(sw.is_string(), "{:?}", out);
                }
                let prompt_nonempty = out
                    .get("prompt")
                    .and_then(Value::as_str)
                    .map(|s| !s.is_empty())
                    .unwrap_or(false);
                if prompt_nonempty {
                    let tags = out.get("prompt_tags").and_then(Value::as_array);
                    prop_assert!(tags.is_some(), "missing prompt_tags: {:?} -> {:?}", raw, out);
                    let strs: Vec<String> = tags
                        .unwrap()
                        .iter()
                        .map(|t| t.as_str().map(|s| s.to_string()).expect("tag not string"))
                        .collect();
                    assert_tag_invariants(&strs);
                }
            }

            #[test]
            fn normalize_fallback_prompt_string(desc in uni_string(32)) {
                let out = normalize_ai_metadata(&json!({"description": desc}));
                if desc.trim().is_empty() {
                    prop_assert!(
                        out.as_object().map(|o| o.is_empty()).unwrap_or(false),
                        "expected empty object for {:?}, got {:?}",
                        desc,
                        out
                    );
                } else {
                    prop_assert_eq!(
                        out.get("prompt").and_then(Value::as_str),
                        Some(desc.trim()),
                        "{:?}",
                        desc
                    );
                }
                if let Some(p) = out.get("prompt") {
                    prop_assert!(p.is_string(), "{:?}", out);
                }
            }

            #[test]
            fn classify_pos_neg_keywords(
                words in prop::collection::vec(safe_tag(), 1..4usize),
                neg_mode in 0usize..3,
            ) {
                let joined = words.join(" ");
                let (text, is_neg) = match neg_mode {
                    0 => (joined, false),
                    1 => (format!("{} bad {}", words[0], words[0]), true),
                    _ => (format!("low quality {}", words[0]), true),
                };
                let (pos, neg) = classify_pos_neg(std::slice::from_ref(&text));
                if is_neg {
                    prop_assert!(pos.is_empty() && neg == vec![text.clone()], "{:?} {:?}", pos, neg);
                } else {
                    prop_assert!(neg.is_empty() && pos == vec![text.clone()], "{:?} {:?}", pos, neg);
                }
            }
        }
    }
}

#[cfg(test)]
mod regression_property_tests {
    use super::*;
    use proptest::prelude::*;

    fn uni_chars(max: usize) -> impl Strategy<Value = String> {
        prop::collection::vec(prop::char::any(), 0..max).prop_map(|v| v.into_iter().collect())
    }

    fn expected_comment_str(s: &str) -> Option<String> {
        let t = s.trim();
        if t.is_empty() {
            return None;
        }
        if t.starts_with("UNICODE") || t.starts_with("ASCII") {
            // Upstream Python character slice, never a byte-index slice.
            let rest: String = t.chars().skip(7).collect();
            let rest = rest.trim();
            if rest.is_empty() {
                None
            } else {
                Some(rest.to_string())
            }
        } else {
            Some(t.to_string())
        }
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(96))]

        /// Regression: `decode_exif_user_comment_str` used byte slicing at
        /// index 7, panicking on `"ASCII"`/short strings and splitting UTF-8
        /// after an ASCII/UNICODE prefix. It now matches Python's safe
        /// character slice for every input.
        #[test]
        fn exif_user_comment_str_arbitrary_never_panics(s in uni_chars(64)) {
            prop_assert_eq!(decode_exif_user_comment_str(&s), expected_comment_str(&s));
        }

        #[test]
        fn exif_user_comment_str_prefix_short_and_unicode(tail in uni_chars(48)) {
            for prefix in ["ASCII", "ASCII\0\0\0", "UNICODE", "UNICODE\0"] {
                let s = format!("{prefix}{tail}");
                prop_assert_eq!(decode_exif_user_comment_str(&s), expected_comment_str(&s));
            }
        }
    }
}
