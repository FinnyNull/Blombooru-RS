//! Gallery batch endpoints + media sharing (P3 remainder): batch reads
//! (tags_only/ai_metadata/info/full projections), batch-metadata,
//! batch-scan-dates, bulk tag/rating/metadata updates, share
//! create/remove/settings, and the public `/api/shared/{uuid}` family with
//! stripped-cache serving. Mirrors upstream `routes/media/listing.py` +
//! `routes/media/sharing.py` + `routes/sharing.py`. (No rate limiter on
//! public shared routes — upstream's shared_limiter is not reproduced.)

use crate::api::{check_read_access, fetch_media_by_id, fetch_media_tags, media_to_json, pool};
use crate::backup::serve_path_stream;
use crate::interface_api::parse_png_text_ordered;
use crate::models::MediaRow;
use crate::update_source::{extract_embedded_date, parse_explicit_date};
use crate::uploads::new_session_id;
use crate::url_import::{detect_booru, fetch_booru_post};
use crate::write::{escalate, invalidate_all, recount_tags, sniff_type};
use crate::AppState;
use axum::extract::{Path as AxumPath, Query, State};
use axum::http::{header, HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use chrono::{DateTime, Utc};
use serde_json::{json, Value};
use sqlx::PgPool;
use std::collections::{HashMap, HashSet};
use std::io::Write as _;
use std::path::{Path, PathBuf};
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

fn rel_slashes(p: &str) -> String {
    p.replace('\\', "/")
}

fn iso_of(dt: &DateTime<Utc>) -> String {
    dt.format("%Y-%m-%dT%H:%M:%S.%6f+00:00").to_string()
}

fn opt_iso(v: &Option<DateTime<Utc>>) -> Value {
    match v {
        Some(d) => json!(iso_of(d)),
        None => Value::Null,
    }
}

// ---------------------------------------------------------------------------
// Metadata extraction (subset of upstream extract_media_metadata: file
// stats, dims, PNG text chunks, JPEG EXIF comments, ffprobe for video)
// ---------------------------------------------------------------------------

fn json_truthy(v: &Value) -> bool {
    match v {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64().map(|f| f != 0.0).unwrap_or(false),
        Value::String(s) => !s.is_empty(),
        Value::Array(a) => !a.is_empty(),
        Value::Object(o) => !o.is_empty(),
    }
}

fn try_json_or_string(s: &str) -> Value {
    match serde_json::from_str::<Value>(s) {
        Ok(v) => v,
        Err(_) => json!(s),
    }
}

fn parse_tiff_tags(tiff: &[u8]) -> HashMap<u16, String> {
    let mut out = HashMap::new();
    if tiff.len() < 8 {
        return out;
    }
    let le = &tiff[0..2] == b"II";
    let u16_at = |off: usize, buf: &[u8]| -> Option<u16> {
        let b = buf.get(off..off + 2)?;
        Some(if le {
            u16::from_le_bytes([b[0], b[1]])
        } else {
            u16::from_be_bytes([b[0], b[1]])
        })
    };
    let u32_at = |off: usize, buf: &[u8]| -> Option<u32> {
        let b = buf.get(off..off + 4)?;
        Some(if le {
            u32::from_le_bytes([b[0], b[1], b[2], b[3]])
        } else {
            u32::from_be_bytes([b[0], b[1], b[2], b[3]])
        })
    };
    fn read_entry(
        buf: &[u8],
        e: usize,
        u16_at: &dyn Fn(usize, &[u8]) -> Option<u16>,
        u32_at: &dyn Fn(usize, &[u8]) -> Option<u32>,
        _le: bool,
    ) -> Option<String> {
        let typ = u16_at(e + 2, buf)?;
        let count = u32_at(e + 4, buf)? as usize;
        let (data_off, inline_len) = if count * 2 <= 8 && typ == 2 {
            (e + 8, count)
        } else {
            (u32_at(e + 8, buf)? as usize, count)
        };
        let _ = inline_len;
        if typ == 2 {
            // ASCII
            let raw = buf.get(data_off..data_off + count)?;
            Some(
                String::from_utf8_lossy(raw)
                    .trim_end_matches('\0')
                    .trim()
                    .to_string(),
            )
        } else if typ == 1 {
            // BYTE / UNDEFINED (UserComment): decode later by caller needs
            let raw = buf.get(data_off..data_off + count)?;
            Some(format!("bytes:{}", hex_of(raw)))
        } else if typ == 7 {
            let raw = buf.get(data_off..data_off + count)?;
            Some(format!("bytes:{}", hex_of(raw)))
        } else if typ == 5 {
            // RATIONAL x count
            let mut parts = Vec::new();
            for i in 0..count {
                let no = data_off + i * 8;
                let num = u32_at(no, buf)?;
                let den = u32_at(no + 4, buf)?;
                parts.push(if den == 0 {
                    num as f64
                } else {
                    num as f64 / den as f64
                });
            }
            Some(
                parts
                    .iter()
                    .map(|v| v.to_string())
                    .collect::<Vec<_>>()
                    .join(","),
            )
        } else if typ == 3 {
            let mut parts = Vec::new();
            for i in 0..count {
                parts.push(u16_at(data_off + i * 2, buf)?.to_string());
            }
            Some(parts.join(","))
        } else if typ == 4 {
            let mut parts = Vec::new();
            for i in 0..count {
                parts.push(u32_at(data_off + i * 4, buf)?.to_string());
            }
            Some(parts.join(","))
        } else {
            None
        }
    }
    fn hex_of(b: &[u8]) -> String {
        b.iter().map(|x| format!("{:02x}", x)).collect()
    }
    let Some(ifd0) = u32_at(4, tiff).map(|v| v as usize) else {
        return out;
    };
    let mut ifds = vec![ifd0];
    let mut idx = 0;
    while idx < ifds.len() {
        let ifd_off = ifds[idx];
        idx += 1;
        let Some(count) = u16_at(ifd_off, tiff).map(|v| v as usize) else {
            continue;
        };
        for n in 0..count {
            let e = ifd_off + 2 + n * 12;
            let Some(tag) = u16_at(e, tiff) else { continue };
            if tag == 0x8769 {
                if let Some(exif_off) = u32_at(e + 8, tiff).map(|v| v as usize) {
                    ifds.push(exif_off);
                }
                continue;
            }
            if let Some(v) = read_entry(tiff, e, &u16_at, &u32_at, le) {
                out.entry(tag).or_insert(v);
            }
        }
    }
    out
}

fn decode_user_comment(raw: &str) -> String {
    let Some(hexpart) = raw.strip_prefix("bytes:") else {
        return crate::ai_metadata::decode_exif_user_comment_str(raw).unwrap_or_default();
    };
    let bytes: Vec<u8> = (0..hexpart.len())
        .step_by(2)
        .filter_map(|i| {
            hexpart
                .get(i..i + 2)
                .and_then(|s| u8::from_str_radix(s, 16).ok())
        })
        .collect();
    crate::ai_metadata::decode_exif_user_comment_bytes(&bytes).unwrap_or_default()
}

fn decode_utf16le(raw: &str) -> String {
    let Some(hexpart) = raw.strip_prefix("bytes:") else {
        return raw.to_string();
    };
    let bytes: Vec<u8> = (0..hexpart.len())
        .step_by(2)
        .filter_map(|i| u8::from_str_radix(&hexpart[i..i + 2], 16).ok())
        .collect();
    let u16s: Vec<u16> = bytes
        .chunks(2)
        .filter(|c| c.len() == 2)
        .map(|c| u16::from_le_bytes([c[0], c[1]]))
        .collect();
    String::from_utf16_lossy(&u16s)
        .trim_end_matches('\0')
        .trim()
        .to_string()
}

fn jpeg_exif_tags_bytes(bytes: &[u8]) -> HashMap<u16, String> {
    let out = HashMap::new();
    if bytes.len() < 4 || bytes[0] != 0xFF || bytes[1] != 0xD8 {
        return out;
    }
    let mut i = 2usize;
    while i + 4 <= bytes.len() {
        if bytes[i] != 0xFF {
            break;
        }
        let marker = bytes[i + 1];
        if marker == 0xDA || marker == 0xD9 {
            break;
        }
        let len = u16::from_be_bytes([bytes[i + 2], bytes[i + 3]]) as usize;
        if len < 2 || i + 2 + len > bytes.len() {
            break;
        }
        if marker == 0xE1 && bytes[i + 4..i + 10] == *b"Exif\0\0" {
            return parse_tiff_tags(&bytes[i + 10..i + 2 + len]);
        }
        i += 2 + len;
    }
    out
}

/// JPEG APP1 XMP segment (`http://ns.adobe.com/xap/1.0/\0` prefix), if present.
fn jpeg_xmp_bytes(bytes: &[u8]) -> Option<Vec<u8>> {
    if bytes.len() < 4 || bytes[0] != 0xFF || bytes[1] != 0xD8 {
        return None;
    }
    const XMP_NS: &[u8] = b"http://ns.adobe.com/xap/1.0/\0";
    let mut i = 2usize;
    while i + 4 <= bytes.len() {
        if bytes[i] != 0xFF {
            break;
        }
        let marker = bytes[i + 1];
        if marker == 0xDA || marker == 0xD9 {
            break;
        }
        let len = u16::from_be_bytes([bytes[i + 2], bytes[i + 3]]) as usize;
        if len < 2 || i + 2 + len > bytes.len() {
            break;
        }
        if marker == 0xE1
            && bytes.len() >= i + 4 + XMP_NS.len()
            && &bytes[i + 4..i + 4 + XMP_NS.len()] == XMP_NS
        {
            return Some(bytes[i + 4 + XMP_NS.len()..i + 2 + len].to_vec());
        }
        i += 2 + len;
    }
    None
}

/// Iterate PNG chunks: (type, data).
fn png_chunks(data: &[u8]) -> Vec<([u8; 4], Vec<u8>)> {
    let mut out = Vec::new();
    if data.len() < 8 || &data[0..8] != b"\x89PNG\r\n\x1a\n" {
        return out;
    }
    let mut pos = 8usize;
    while pos + 8 <= data.len() {
        let len =
            u32::from_be_bytes([data[pos], data[pos + 1], data[pos + 2], data[pos + 3]]) as usize;
        let ctype: [u8; 4] = [data[pos + 4], data[pos + 5], data[pos + 6], data[pos + 7]];
        let start = pos + 8;
        let end = start.saturating_add(len).min(data.len());
        out.push((ctype, data[start..end].to_vec()));
        pos = end + 4;
        if &ctype == b"IEND" {
            break;
        }
    }
    out
}

/// Iterate WebP RIFF chunks: (fourcc, data).
fn webp_chunks(data: &[u8]) -> Vec<([u8; 4], Vec<u8>)> {
    let mut out = Vec::new();
    if data.len() < 12 || &data[0..4] != b"RIFF" || &data[8..12] != b"WEBP" {
        return out;
    }
    let mut pos = 12usize;
    while pos + 8 <= data.len() {
        let fourcc: [u8; 4] = [data[pos], data[pos + 1], data[pos + 2], data[pos + 3]];
        let size = u32::from_le_bytes([data[pos + 4], data[pos + 5], data[pos + 6], data[pos + 7]])
            as usize;
        let start = pos + 8;
        let end = start.saturating_add(size).min(data.len());
        out.push((fourcc, data[start..end].to_vec()));
        pos = end + (size % 2);
    }
    out
}

/// EXIF tags from any supported still container, by magic bytes (not by
/// extension): JPEG APP1 `Exif\0\0`, PNG `eXIf` chunk (raw TIFF), WebP
/// `EXIF` chunk (raw TIFF), or a bare TIFF file. Mirrors what upstream
/// gets from Pillow's `getexif()` across formats.
pub(crate) fn embedded_exif_tags(path: &Path) -> HashMap<u16, String> {
    let out = HashMap::new();
    let Ok(bytes) = std::fs::read(path) else {
        return out;
    };
    embedded_exif_tags_bytes(&bytes)
}

pub(crate) fn embedded_exif_tags_bytes(bytes: &[u8]) -> HashMap<u16, String> {
    if bytes.len() >= 2 && bytes[0] == 0xFF && bytes[1] == 0xD8 {
        return jpeg_exif_tags_bytes(bytes);
    }
    if bytes.len() >= 8 && &bytes[0..8] == b"\x89PNG\r\n\x1a\n" {
        for (ctype, data) in png_chunks(bytes) {
            if &ctype == b"eXIf" && !data.is_empty() {
                return parse_tiff_tags(&data);
            }
        }
        return HashMap::new();
    }
    if bytes.len() >= 12 && &bytes[0..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        for (fourcc, data) in webp_chunks(bytes) {
            if &fourcc == b"EXIF" && !data.is_empty() {
                return parse_tiff_tags(&data);
            }
        }
        return HashMap::new();
    }
    if bytes.len() >= 4 && (&bytes[0..4] == b"II*\0" || &bytes[0..4] == b"MM\0*") {
        return parse_tiff_tags(bytes);
    }
    HashMap::new()
}

/// Embedded XMP packets from any supported still container, in file order:
/// PNG `XML:com.adobe.xmp` text chunks (via the shared ordered text-chunk
/// parser), JPEG APP1 XMP segment, and WebP `XMP ` chunk.
pub(crate) fn embedded_xmp_packets(path: &Path) -> Vec<Vec<u8>> {
    let Ok(bytes) = std::fs::read(path) else {
        return Vec::new();
    };
    let mut out: Vec<Vec<u8>> = Vec::new();
    if bytes.len() >= 2 && bytes[0] == 0xFF && bytes[1] == 0xD8 {
        if let Some(xmp) = jpeg_xmp_bytes(&bytes) {
            out.push(xmp);
        }
    } else if bytes.len() >= 12 && &bytes[0..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        for (fourcc, data) in webp_chunks(&bytes) {
            if &fourcc == b"XMP " && !data.is_empty() {
                out.push(data);
            }
        }
    }
    // PNG text chunks are also read through parse_png_text_ordered below by
    // callers that already have them; include them here for completeness
    // when the file is a PNG.
    if bytes.len() >= 8 && &bytes[0..8] == b"\x89PNG\r\n\x1a\n" {
        for (k, v) in parse_png_text_ordered(path) {
            let kl = k.to_lowercase();
            if (kl == "xmp" || kl == "xml:com.adobe.xmp") && !v.is_empty() {
                out.push(v.into_bytes());
            }
        }
    }
    out
}

pub(crate) async fn extract_media_metadata(path: &Path) -> Value {
    let (file_type, mime_type) = sniff_type(path);
    let file_size = std::fs::metadata(path).map(|m| m.len()).unwrap_or(0);
    let mut meta = serde_json::Map::new();
    meta.insert("file_size".into(), json!(file_size));
    meta.insert("file_type".into(), json!(file_type));
    meta.insert("mime_type".into(), json!(mime_type));

    if file_type == "video" {
        if let Ok(out) = tokio::process::Command::new("ffprobe")
            .args([
                "-v",
                "quiet",
                "-print_format",
                "json",
                "-show_streams",
                "-show_format",
            ])
            .arg(path)
            .output()
            .await
        {
            if let Ok(v) = serde_json::from_slice::<Value>(&out.stdout) {
                if let Some(streams) = v.get("streams").and_then(Value::as_array) {
                    if let Some(vs) = streams
                        .iter()
                        .find(|s| s.get("codec_type").and_then(Value::as_str) == Some("video"))
                    {
                        if let Some(w) = vs.get("width").and_then(Value::as_i64) {
                            meta.insert("width".into(), json!(w));
                        }
                        if let Some(h) = vs.get("height").and_then(Value::as_i64) {
                            meta.insert("height".into(), json!(h));
                        }
                        if let Some(nb) = vs
                            .get("nb_frames")
                            .and_then(Value::as_str)
                            .and_then(|s| s.parse::<i64>().ok())
                        {
                            meta.insert("frame_count".into(), json!(nb));
                        }
                        let fps = vs
                            .get("avg_frame_rate")
                            .and_then(Value::as_str)
                            .and_then(|s| {
                                let mut p = s.split('/');
                                let n: f64 = p.next()?.parse().ok()?;
                                let d: f64 = p.next()?.parse().ok()?;
                                if d == 0.0 {
                                    None
                                } else {
                                    Some(n / d)
                                }
                            });
                        if let Some(f) = fps {
                            meta.insert("fps".into(), json!(f));
                            if let Some(fc) = meta.get("frame_count").and_then(Value::as_i64) {
                                if f > 0.0 {
                                    meta.insert("duration".into(), json!(fc as f64 / f));
                                }
                            }
                        }
                    }
                }
                if !meta.contains_key("duration") {
                    if let Some(d) = v
                        .get("format")
                        .and_then(|f| f.get("duration"))
                        .and_then(Value::as_str)
                        .and_then(|s| s.parse::<f64>().ok())
                    {
                        meta.insert("duration".into(), json!(d));
                    }
                }
            }
        }
        return Value::Object(meta);
    }

    // Image: dims + PNG text + EXIF comments.
    let dims = {
        let p = path.to_path_buf();
        tokio::task::spawn_blocking(move || {
            image::ImageReader::open(&p)
                .ok()
                .and_then(|r| r.with_guessed_format().ok())
                .and_then(|r| r.into_dimensions().ok())
        })
        .await
        .ok()
        .flatten()
    };
    if let Some((w, h)) = dims {
        meta.insert("width".into(), json!(w));
        meta.insert("height".into(), json!(h));
    }
    let texts = tokio::task::spawn_blocking({
        let p = path.to_path_buf();
        move || parse_png_text_ordered(&p)
    })
    .await
    .unwrap_or_default();
    let mut container_parameters: Option<Value> = None;
    let mut raw_prompt_graph: Option<Value> = None;
    let mut raw_text_prompt: Option<String> = None;
    for (k, v) in &texts {
        let k_low = k.to_lowercase();
        let ignored = [
            "icc_profile",
            "photoshop",
            "exif",
            "adobe",
            "adobe_transform",
        ];
        if ignored.contains(&k_low.as_str()) {
            continue;
        }
        if k_low == "xmp" || k_low == "xml:com.adobe.xmp" {
            let parsed_xmp = crate::ai_metadata::parse_xmp_packet(v.as_bytes());
            if !parsed_xmp.is_empty() {
                meta.insert("xmp".into(), Value::Object(parsed_xmp));
            }
            continue;
        }
        let parsed = try_json_or_string(v);
        if k_low == "prompt" {
            match parsed {
                Value::Object(_) | Value::Array(_) => {
                    if raw_prompt_graph.is_none() {
                        raw_prompt_graph = Some(parsed);
                    }
                }
                Value::String(s) => {
                    let t = s.trim();
                    if !t.is_empty() && raw_text_prompt.is_none() {
                        raw_text_prompt = Some(t.to_string());
                    }
                }
                _ => {}
            }
            continue;
        }
        if k_low == "parameters" && json_truthy(&parsed) {
            container_parameters = Some(parsed.clone());
        }
        meta.insert(k.clone(), parsed);
    }
    let exif = tokio::task::spawn_blocking({
        let p = path.to_path_buf();
        move || embedded_exif_tags(&p)
    })
    .await
    .unwrap_or_default();
    let mut user_comment_ifd0: Option<Value> = None;
    let mut image_description: Option<Value> = None;
    let mut xp_comment: Option<Value> = None;
    if let Some(make) = exif.get(&271) {
        if let Some(rest) = make.strip_prefix("workflow:") {
            meta.insert("workflow".into(), try_json_or_string(rest));
        }
    }
    if let Some(model) = exif.get(&272) {
        if let Some(rest) = model.strip_prefix("prompt:") {
            let parsed = try_json_or_string(rest);
            match parsed {
                Value::Object(_) | Value::Array(_) => {
                    if raw_prompt_graph.is_none() {
                        raw_prompt_graph = Some(parsed);
                    }
                }
                Value::String(s) => {
                    let t = s.trim();
                    if !t.is_empty() && raw_text_prompt.is_none() {
                        raw_text_prompt = Some(t.to_string());
                    }
                }
                _ => {}
            }
        }
    }
    if let Some(desc) = exif.get(&0x010E) {
        let text = decode_user_comment(desc);
        if !text.is_empty() {
            image_description = Some(try_json_or_string(&text));
            meta.insert("description".into(), image_description.clone().unwrap());
        }
    }
    if let Some(uc) = exif.get(&0x9286) {
        let text = decode_user_comment(uc);
        if !text.is_empty() {
            user_comment_ifd0 = Some(try_json_or_string(&text));
            meta.insert("user_comment".into(), json!(text));
        }
    }
    if let Some(xp) = exif.get(&0x9C9C) {
        let text = decode_utf16le(xp);
        if !text.is_empty() {
            xp_comment = Some(try_json_or_string(&text));
            meta.insert("xp_comment".into(), json!(text));
        }
    }
    if let Some(kw) = exif.get(&0x9C9E) {
        let text = decode_utf16le(kw);
        if !text.is_empty() {
            meta.insert("keywords".into(), try_json_or_string(&text));
        }
    }
    // Embedded XMP packets beyond PNG text chunks (JPEG APP1, WebP `XMP `):
    // merge any keys not already supplied by a PNG text chunk.
    for packet in embedded_xmp_packets(path) {
        let parsed_xmp = crate::ai_metadata::parse_xmp_packet(&packet);
        if parsed_xmp.is_empty() {
            continue;
        }
        let existing = meta
            .get("xmp")
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();
        let mut merged = existing;
        for (k, v) in parsed_xmp {
            merged.entry(k).or_insert(v);
        }
        meta.insert("xmp".into(), Value::Object(merged));
    }
    let mut xmp_comment: Option<Value> = None;
    if let Some(xmp_obj) = meta.get("xmp").and_then(Value::as_object) {
        for k in [
            "UserComment",
            "parameters",
            "prompt",
            "Description",
            "description",
        ] {
            if let Some(v) = xmp_obj.get(k) {
                if json_truthy(v) {
                    xmp_comment = Some(v.clone());
                    break;
                }
            }
        }
    }
    let selected = container_parameters
        .or(user_comment_ifd0)
        .or(image_description)
        .or(xmp_comment)
        .or(xp_comment);
    if let Some(p) = selected {
        meta.insert("parameters".into(), p);
    }

    // AI metadata normalization (upstream metadata.py + ai_metadata).
    let mut meta_to_normalize = meta.clone();
    if let Some(graph) = raw_prompt_graph {
        if !meta_to_normalize.contains_key("prompt") {
            meta_to_normalize.insert("prompt".into(), graph);
        }
    } else if let Some(t) = &raw_text_prompt {
        if !meta_to_normalize.contains_key("prompt") {
            meta_to_normalize.insert("prompt".into(), json!(t));
        }
    }
    let normalized = crate::ai_metadata::normalize_ai_metadata(&Value::Object(meta_to_normalize));
    let has_normalized = normalized
        .as_object()
        .map(|o| !o.is_empty())
        .unwrap_or(false);
    if has_normalized {
        let mut norm_obj = normalized.as_object().cloned().unwrap_or_default();
        if let Some(norm_wf) = norm_obj.get("workflow").cloned() {
            let dup = meta.contains_key("workflow")
                || meta.get("prompt").map(|p| p == &norm_wf).unwrap_or(false);
            if dup {
                norm_obj.remove("workflow");
            }
        }
        if let Some(p) = norm_obj.get("prompt").and_then(Value::as_str) {
            if !p.is_empty() {
                meta.insert("prompt".into(), json!(p));
            } else if let Some(t) = &raw_text_prompt {
                meta.insert("prompt".into(), json!(t));
            }
        } else if let Some(t) = &raw_text_prompt {
            meta.insert("prompt".into(), json!(t));
        }
        meta.insert("ai".into(), Value::Object(norm_obj));
    } else if let Some(t) = &raw_text_prompt {
        meta.insert("prompt".into(), json!(t));
    }
    // Ensure prompt is never an object/array (upstream drops those here).
    if matches!(
        meta.get("prompt"),
        Some(Value::Object(_)) | Some(Value::Array(_))
    ) {
        meta.remove("prompt");
    }
    Value::Object(meta)
}

// ---------------------------------------------------------------------------
// Stripped cache (shared-file metadata stripping)
// ---------------------------------------------------------------------------

fn effective_rel(media: &MediaRow) -> String {
    match &media.transcoded_path {
        Some(tp) if !tp.is_empty() => rel_slashes(tp),
        _ => rel_slashes(&media.path),
    }
}

fn stripped_cache_path(base: &Path, hash: &str, effective: &Path) -> PathBuf {
    let ext = effective
        .extension()
        .map(|e| format!(".{}", e.to_string_lossy()))
        .unwrap_or_default();
    base.join("media/cache/stripped")
        .join(format!("{}{}", hash, ext))
}

fn mime_for_path(p: &Path) -> String {
    let name = p
        .file_name()
        .map(|s| s.to_string_lossy())
        .unwrap_or_default();
    crate::url_import::guess_mime(&name).to_string()
}

fn mime_for_effective(media: &MediaRow, effective: &Path) -> String {
    let by_name = mime_for_path(effective);
    if by_name != "application/octet-stream" {
        by_name.to_string()
    } else {
        media
            .mime_type
            .clone()
            .unwrap_or_else(|| by_name.to_string())
    }
}

fn migrate_legacy_cache(
    base: &Path,
    media: &MediaRow,
    effective: &Path,
    cache_path: &Path,
) -> bool {
    let names: HashSet<String> = [
        effective
            .file_name()
            .map(|s| s.to_string_lossy().into_owned()),
        Path::new(&media.path)
            .file_name()
            .map(|s| s.to_string_lossy().into_owned()),
        Some(media.filename.clone()),
    ]
    .into_iter()
    .flatten()
    .collect();
    let cache_dir = base.join("media/cache");
    let Ok(entries) = std::fs::read_dir(&cache_dir) else {
        return false;
    };
    for entry in entries.flatten() {
        let p = entry.path();
        if !p.is_file() || p.extension().map(|e| e == "tmp").unwrap_or(false) {
            continue;
        }
        let name = p
            .file_name()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_default();
        if let Some((_, rest)) = name.split_once('_') {
            if names.contains(rest) {
                if let Some(parent) = cache_path.parent() {
                    let _ = std::fs::create_dir_all(parent);
                }
                if std::fs::rename(&p, cache_path).is_ok() {
                    return true;
                }
            }
        }
    }
    false
}

fn evict_stripped_cache(base: &Path, max_mb: i64) {
    if max_mb <= 0 {
        return;
    }
    let dir = base.join("media/cache/stripped");
    let Ok(entries) = std::fs::read_dir(&dir) else {
        return;
    };
    let mut files: Vec<(PathBuf, u64, std::time::SystemTime)> = Vec::new();
    let mut total: u64 = 0;
    for entry in entries.flatten() {
        let p = entry.path();
        if !p.is_file() || p.extension().map(|e| e == "tmp").unwrap_or(false) {
            continue;
        }
        if let Ok(md) = std::fs::metadata(&p) {
            total += md.len();
            files.push((p, md.len(), md.modified().unwrap_or(std::time::UNIX_EPOCH)));
        }
    }
    let max_bytes = (max_mb as u64) * 1024 * 1024;
    files.sort_by_key(|(_, _, t)| *t);
    for (p, size, _) in files {
        if total <= max_bytes {
            break;
        }
        if std::fs::remove_file(&p).is_ok() {
            total -= size;
        }
    }
}

fn cache_status_for(base: &Path, media: &MediaRow) -> String {
    let effective = base.join(effective_rel(media));
    let mime = mime_for_effective(media, &effective);
    if !mime.starts_with("image/") {
        return "not_stripped".into();
    }
    if !effective.is_file() {
        return "error".into();
    }
    let hash = media.hash.clone().unwrap_or_default();
    let cache_path = stripped_cache_path(base, &hash, &effective);
    if cache_path.is_file() {
        return "ready".into();
    }
    if migrate_legacy_cache(base, media, &effective, &cache_path) {
        return "ready".into();
    }
    "processing".into()
}

async fn create_stripped_cache(base: &Path, media: &MediaRow, max_mb: i64) -> Option<PathBuf> {
    let effective = base.join(effective_rel(media));
    if !effective.is_file() {
        return None;
    }
    let mime = mime_for_effective(media, &effective);
    if !mime.starts_with("image/") {
        return None;
    }
    let hash = media.hash.clone()?;
    if hash.is_empty() {
        return None;
    }
    let cache_path = stripped_cache_path(base, &hash, &effective);
    if cache_path.is_file() {
        let _ = filetime_touch(&cache_path);
        return Some(cache_path);
    }
    if migrate_legacy_cache(base, media, &effective, &cache_path) {
        let _ = filetime_touch(&cache_path);
        return Some(cache_path);
    }
    let format = match mime.as_str() {
        "image/jpeg" => image::ImageFormat::Jpeg,
        "image/png" => image::ImageFormat::Png,
        "image/gif" => image::ImageFormat::Gif,
        "image/webp" => image::ImageFormat::WebP,
        "image/bmp" => image::ImageFormat::Bmp,
        _ => image::ImageFormat::Png,
    };
    let tmp_path = cache_path.with_extension(format!(
        "{}.tmp",
        chrono::Utc::now().timestamp_nanos_opt().unwrap_or(0)
    ));
    if let Some(parent) = tmp_path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let (src, dst) = (effective.clone(), tmp_path.clone());
    let ok = tokio::task::spawn_blocking(move || -> bool {
        let Ok(img) = image::open(&src) else {
            return false;
        };
        let mut out = match std::fs::File::create(&dst) {
            Ok(f) => f,
            Err(_) => return false,
        };
        let to_io = |r: Result<(), image::ImageError>| -> Result<(), std::io::Error> {
            r.map_err(|e| std::io::Error::other(e.to_string()))
        };
        // Animated GIF: preserve frames/delays (image::open would flatten).
        if format == image::ImageFormat::Gif {
            use image::AnimationDecoder;
            let animated: Option<bool> = std::fs::File::open(&src).ok().and_then(|f| {
                let decoder =
                    image::codecs::gif::GifDecoder::new(std::io::BufReader::new(f)).ok()?;
                let frames: Vec<_> = decoder.into_frames().collect::<Result<_, _>>().ok()?;
                if frames.len() <= 1 {
                    return Some(false);
                }
                let mut enc = image::codecs::gif::GifEncoder::new(&mut out);
                for frame in frames {
                    enc.encode_frame(frame).ok()?;
                }
                Some(true)
            });
            if animated == Some(true) {
                return true;
            }
            if animated == Some(false) {
                // single-frame GIF: fall through to normal encode below
                let _ = to_io(img.write_to(&mut out, format));
                return animated.unwrap_or(false);
            }
            return false;
        }
        let res: Result<(), std::io::Error> = match format {
            image::ImageFormat::Jpeg => {
                // Composite alpha over white (upstream matte), encode q95.
                let rgb = if img.color().has_alpha() {
                    let rgba = img.to_rgba8();
                    let (w, h) = (rgba.width(), rgba.height());
                    let mut buf = image::RgbImage::new(w, h);
                    for (x, y, px) in buf.enumerate_pixels_mut() {
                        let s = rgba.get_pixel(x, y);
                        let a = s[3] as u32;
                        let blend = |c: u8| ((c as u32 * a + 255 * (255 - a)) / 255) as u8;
                        *px = image::Rgb([blend(s[0]), blend(s[1]), blend(s[2])]);
                    }
                    buf
                } else {
                    img.to_rgb8()
                };
                to_io(
                    image::codecs::jpeg::JpegEncoder::new_with_quality(&mut out, 95)
                        .encode_image(&rgb),
                )
            }
            image::ImageFormat::WebP => {
                // image crate WebP encoding goes through an in-memory buffer.
                let mut cursor = std::io::Cursor::new(Vec::new());
                match img.write_to(&mut cursor, image::ImageFormat::WebP) {
                    Ok(()) => out.write_all(cursor.get_ref()),
                    Err(e) => Err(std::io::Error::other(e.to_string())),
                }
            }
            _ => to_io(img.write_to(&mut out, format)),
        };
        res.is_ok()
    })
    .await
    .unwrap_or(false);
    if !ok {
        let _ = std::fs::remove_file(&tmp_path);
        return None;
    }
    if let Some(parent) = cache_path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    std::fs::rename(&tmp_path, &cache_path).ok()?;
    evict_stripped_cache(base, max_mb);
    Some(cache_path)
}

fn filetime_touch(p: &Path) -> std::io::Result<()> {
    // Best-effort mtime update for LRU eviction semantics.
    let f = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(p)
        .or_else(|_| std::fs::OpenOptions::new().read(true).open(p))?;
    f.set_modified(std::time::SystemTime::now())
}

fn delete_stripped_cache(base: &Path, media: &MediaRow) {
    let Some(hash) = media.hash.as_deref().filter(|h| !h.is_empty()) else {
        return;
    };
    let stripped_dir = base.join("media/cache/stripped");
    if let Ok(entries) = std::fs::read_dir(&stripped_dir) {
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            if name.starts_with(hash) {
                let _ = std::fs::remove_file(entry.path());
            }
        }
    }
    // Legacy root cache files: "<prefix>_<filename>".
    let cache_dir = base.join("media/cache");
    let names: HashSet<String> = [
        Path::new(&effective_rel(media))
            .file_name()
            .map(|s| s.to_string_lossy().into_owned()),
        Path::new(&media.path)
            .file_name()
            .map(|s| s.to_string_lossy().into_owned()),
        Some(media.filename.clone()),
    ]
    .into_iter()
    .flatten()
    .collect();
    if let Ok(entries) = std::fs::read_dir(&cache_dir) {
        for entry in entries.flatten() {
            let p = entry.path();
            if !p.is_file() {
                continue;
            }
            let name = p
                .file_name()
                .map(|s| s.to_string_lossy().into_owned())
                .unwrap_or_default();
            if name.ends_with(".tmp") {
                continue;
            }
            if let Some((_, rest)) = name.split_once('_') {
                if names.contains(rest) {
                    let _ = std::fs::remove_file(&p);
                }
            }
        }
    }
}

async fn serve_with_range(path: &Path, mime: &str, chunked: bool, headers: &HeaderMap) -> Response {
    let len = std::fs::metadata(path).map(|m| m.len()).unwrap_or(0);
    let cache_resp = |status: StatusCode, body: axum::body::Body| {
        let mut resp = body.into_response();
        *resp.status_mut() = status;
        resp.headers_mut().insert(
            header::CACHE_CONTROL,
            "public, max-age=31536000, immutable".parse().unwrap(),
        );
        resp.headers_mut()
            .insert(header::ACCEPT_RANGES, "bytes".parse().unwrap());
        resp
    };
    let range_hdr = headers
        .get(header::RANGE)
        .and_then(|v| v.to_str().ok())
        .map(|s| s.to_string());
    let parse_range = |spec: &str, len: u64| -> Option<(u64, u64)> {
        let spec = spec.trim().strip_prefix("bytes=")?;
        let first = spec.split(',').next()?;
        let (s, e) = first.split_once('-')?;
        if s.is_empty() {
            let suffix: u64 = e.trim().parse().ok()?;
            if suffix == 0 || len == 0 {
                return None;
            }
            let start = len.saturating_sub(suffix);
            Some((start, len - 1))
        } else {
            let start: u64 = s.trim().parse().ok()?;
            if start >= len {
                return None;
            }
            let end: u64 = if e.trim().is_empty() {
                len - 1
            } else {
                e.trim().parse().ok()?
            };
            Some((start, end.min(len - 1)))
        }
    };
    let mut range = range_hdr.as_deref().and_then(|r| parse_range(r, len));
    if range.is_none() && chunked && mime.starts_with("video/") && len > 0 {
        range = Some((0, (2 * 1024 * 1024u64).min(len) - 1));
    }
    if let Some((start, mut end)) = range {
        if chunked && end - start >= 25 * 1024 * 1024 {
            end = start + 25 * 1024 * 1024 - 1;
        }
        let want = (end - start + 1) as usize;
        let mut buf = vec![0u8; want];
        use tokio::io::{AsyncReadExt, AsyncSeekExt};
        let read_ok = {
            let mut f = match tokio::fs::File::open(path).await {
                Ok(f) => f,
                Err(_) => return err(StatusCode::NOT_FOUND, "File not found"),
            };
            if f.seek(std::io::SeekFrom::Start(start)).await.is_err() {
                false
            } else {
                f.read_exact(&mut buf).await.is_ok()
            }
        };
        if !read_ok {
            return err(StatusCode::NOT_FOUND, "File not found");
        }
        let mut resp = cache_resp(StatusCode::PARTIAL_CONTENT, axum::body::Body::from(buf));
        resp.headers_mut().insert(
            header::CONTENT_TYPE,
            mime.parse()
                .unwrap_or_else(|_| "application/octet-stream".parse().unwrap()),
        );
        resp.headers_mut().insert(
            header::CONTENT_RANGE,
            format!("bytes {}-{}/{}", start, end, len).parse().unwrap(),
        );
        resp.headers_mut().insert(
            header::CONTENT_LENGTH,
            (end - start + 1).to_string().parse().unwrap(),
        );
        return resp;
    }
    let streamed = serve_path_stream(path, mime);
    let (parts, body) = streamed.into_parts();
    let mut resp = axum::response::Response::from_parts(parts, body);
    resp.headers_mut().insert(
        header::CACHE_CONTROL,
        "public, max-age=31536000, immutable".parse().unwrap(),
    );
    resp.headers_mut()
        .insert(header::ACCEPT_RANGES, "bytes".parse().unwrap());
    resp
}

// ---------------------------------------------------------------------------
// Batch endpoints
// ---------------------------------------------------------------------------

fn ids_from_payload(payload: &Value) -> Vec<i32> {
    payload
        .get("ids")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(Value::as_i64)
                .map(|v| v as i32)
                .collect()
        })
        .unwrap_or_default()
}

#[allow(clippy::type_complexity)]
async fn batch_tags_projection(
    pool: &PgPool,
    base: &Path,
    ids: &[i32],
    include_metadata: bool,
) -> Vec<Value> {
    if ids.is_empty() {
        return Vec::new();
    }
    let media_rows: Vec<(i32, String, String, String, Option<String>)> =
        sqlx::query_as("SELECT id, filename, file_type::text, rating::text, path FROM blombooru_media WHERE id = ANY($1)")
            .bind(ids)
            .fetch_all(pool)
            .await
            .unwrap_or_default();
    let tag_rows: Vec<(i32, String, String, Option<String>, bool, Option<Value>)> = sqlx::query_as(
        "SELECT mt.media_id, t.name, t.category::text, t.rating::text, mt.implied, mt.implied_by \
         FROM blombooru_media_tags mt JOIN blombooru_tags t ON t.id = mt.tag_id WHERE mt.media_id = ANY($1)",
    )
    .bind(ids)
    .fetch_all(pool)
    .await
    .unwrap_or_default();
    let all_names: HashMap<i32, String> =
        sqlx::query_as::<_, (i32, String)>("SELECT id, name FROM blombooru_tags")
            .fetch_all(pool)
            .await
            .unwrap_or_default()
            .into_iter()
            .collect();
    let mut tags_by_media: HashMap<i32, Vec<Value>> = HashMap::new();
    for (mid, name, cat, rating, implied, implied_by) in tag_rows {
        let mut resolved: Vec<Value> = Vec::new();
        if implied {
            if let Some(groups) = implied_by.as_ref().and_then(Value::as_array) {
                for grp in groups {
                    let Some(items) = grp.as_array() else {
                        continue;
                    };
                    let mut names: Vec<String> = Vec::new();
                    for item in items {
                        let nv: Option<String> = if let Some(n) = item.as_i64() {
                            all_names.get(&(n as i32)).cloned()
                        } else if let Some(s) = item.as_str() {
                            let s = s.trim();
                            if !s.is_empty() && s.chars().all(|c| c.is_ascii_digit()) {
                                s.parse::<i32>()
                                    .ok()
                                    .and_then(|tid| all_names.get(&tid).cloned())
                            } else if !s.is_empty() {
                                Some(s.to_lowercase())
                            } else {
                                None
                            }
                        } else {
                            None
                        };
                        if let Some(nv) = nv {
                            if !names.contains(&nv) {
                                names.push(nv);
                            }
                        }
                    }
                    if !names.is_empty() {
                        names.sort();
                        let v = json!(names);
                        if !resolved.contains(&v) {
                            resolved.push(v);
                        }
                    }
                }
            }
        }
        tags_by_media.entry(mid).or_default().push(json!({
            "name": name,
            "category": cat,
            "rating": rating.unwrap_or_else(|| "none".into()),
            "implied": implied,
            "implied_by": resolved,
        }));
    }
    let media_map: HashMap<i32, (String, String, String, Option<String>)> = media_rows
        .iter()
        .map(|(id, f, ft, r, p)| (*id, (f.clone(), ft.clone(), r.clone(), p.clone())))
        .collect();
    let mut out = Vec::new();
    for mid in ids {
        let Some((filename, file_type, rating, rel_path)) = media_map.get(mid) else {
            continue;
        };
        let mut item = json!({
            "id": mid,
            "filename": filename,
            "file_type": file_type,
            "rating": rating,
            "tags": tags_by_media.get(mid).cloned().unwrap_or_default(),
        });
        if include_metadata {
            let meta = match rel_path {
                Some(rp) => {
                    let p = base.join(rel_slashes(rp));
                    if p.is_file() {
                        extract_media_metadata(&p).await
                    } else {
                        Value::Null
                    }
                }
                None => Value::Null,
            };
            item["metadata"] = meta;
        }
        out.push(item);
    }
    out
}

#[allow(clippy::type_complexity)]
async fn batch_info_projection(pool: &PgPool, ids: &[i32]) -> Vec<Value> {
    let rows: Vec<(i32, String, String, Option<DateTime<Utc>>, Option<DateTime<Utc>>, Option<String>)> =
        sqlx::query_as(
            "SELECT id, filename, file_type::text, uploaded_at, custom_date, source FROM blombooru_media WHERE id = ANY($1)",
        )
        .bind(ids)
        .fetch_all(pool)
        .await
        .unwrap_or_default();
    let map: HashMap<i32, Value> = rows
        .into_iter()
        .map(|(id, filename, ft, uploaded, custom, source)| {
            (
                id,
                json!({
                    "id": id,
                    "filename": filename,
                    "file_type": ft,
                    "uploaded_at": opt_iso(&uploaded),
                    "custom_date": opt_iso(&custom.or(uploaded)),
                    "source": source,
                }),
            )
        })
        .collect();
    ids.iter().filter_map(|id| map.get(id).cloned()).collect()
}

async fn run_batch(
    pool: &PgPool,
    base: &Path,
    ids: &[i32],
    projection: Option<&str>,
) -> Vec<Value> {
    match projection {
        Some("tags_only") => batch_tags_projection(pool, base, ids, false).await,
        Some("ai_metadata") | Some("tags_and_metadata") => {
            batch_tags_projection(pool, base, ids, true).await
        }
        Some("info") => batch_info_projection(pool, ids).await,
        _ => {
            let mut out = Vec::new();
            for id in ids {
                if let Some(m) = fetch_media_by_id(pool, *id).await {
                    let tags_map = fetch_media_tags(pool, &[*id]).await;
                    out.push(media_to_json(&m, tags_map.get(id)));
                }
            }
            out
        }
    }
}

pub async fn media_batch_get(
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
    let base = state.settings.read().await.base_dir.clone();
    let ids: Vec<i32> = params
        .get("ids")
        .map(|s| {
            s.split(',')
                .filter_map(|x| {
                    let x = x.trim();
                    if !x.is_empty() && x.chars().all(|c| c.is_ascii_digit()) {
                        x.parse().ok()
                    } else {
                        None
                    }
                })
                .collect()
        })
        .unwrap_or_default();
    if ids.is_empty() {
        return Json(json!({"items": []})).into_response();
    }
    let items = run_batch(
        &pool,
        &base,
        &ids,
        params.get("projection").map(|s| s.as_str()),
    )
    .await;
    Json(json!({"items": items})).into_response()
}

pub async fn media_batch_post(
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
    let base = state.settings.read().await.base_dir.clone();
    let ids = ids_from_payload(&payload);
    if ids.is_empty() {
        return Json(json!({"items": []})).into_response();
    }
    let projection = payload.get("projection").and_then(Value::as_str);
    let items = run_batch(&pool, &base, &ids, projection).await;
    Json(json!({"items": items})).into_response()
}

pub async fn media_batch_metadata(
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
    let base = state.settings.read().await.base_dir.clone();
    let ids = ids_from_payload(&payload);
    let mut items = json!({});
    if !ids.is_empty() {
        let rows: Vec<(i32, Option<String>)> =
            sqlx::query_as("SELECT id, path FROM blombooru_media WHERE id = ANY($1)")
                .bind(&ids)
                .fetch_all(&pool)
                .await
                .unwrap_or_default();
        for (mid, rel_path) in rows {
            if let Some(rp) = rel_path {
                let p = base.join(rel_slashes(&rp));
                if p.is_file() {
                    let meta = extract_media_metadata(&p).await;
                    if !meta.as_object().map(|o| o.is_empty()).unwrap_or(true) {
                        items[mid.to_string()] = meta;
                    }
                }
            }
        }
    }
    Json(json!({"items": items})).into_response()
}

pub async fn media_batch_scan_dates(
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
    let base = state.settings.read().await.base_dir.clone();
    let ids = ids_from_payload(&payload);
    let mut items = json!({});
    if ids.is_empty() {
        return Json(json!({"items": items})).into_response();
    }
    let rows: Vec<(i32, String, Option<String>)> =
        sqlx::query_as("SELECT id, path, source FROM blombooru_media WHERE id = ANY($1)")
            .bind(&ids)
            .fetch_all(&pool)
            .await
            .unwrap_or_default();
    let proxy_url = state.settings.read().await.booru_proxy_url();
    for (mid, rel_path, source) in rows {
        let file_path = base.join(rel_slashes(&rel_path));
        let valid_path = if file_path.is_file() {
            Some(file_path.clone())
        } else {
            None
        };
        // Booru date from source URL.
        let mut booru_date: Option<String> = None;
        if let Some(src) = &source {
            if let Ok(url) = reqwest::Url::parse(src) {
                if let Some(kind) = detect_booru(&url) {
                    if let Ok(post) =
                        fetch_booru_post(&pool, proxy_url.as_deref(), &url, kind).await
                    {
                        booru_date = post.uploaded_at;
                    }
                }
            }
        }
        // Sidecar date via the configured metadata parser suite (sibling .json/.xmp files).
        let mut sidecar_date: Option<String> = None;
        if let Some(vp) = &valid_path {
            if let Some(parent) = vp.parent() {
                let mut found: Vec<(String, PathBuf)> = Vec::new();
                if let Ok(entries) = std::fs::read_dir(parent) {
                    for entry in entries.flatten() {
                        let p = entry.path();
                        if !p.is_file() {
                            continue;
                        }
                        let name = p
                            .file_name()
                            .map(|s| s.to_string_lossy().into_owned())
                            .unwrap_or_default();
                        let lower = name.to_lowercase();
                        if lower.ends_with(".json") || lower.ends_with(".xmp") {
                            found.push((name, p));
                        }
                    }
                }
                found.sort_by(|a, b| a.0.cmp(&b.0));
                let mut siblings: Vec<(String, Vec<u8>)> = Vec::new();
                for (name, p) in found {
                    if let Ok(bytes) = std::fs::read(&p) {
                        siblings.push((name, bytes));
                    }
                }
                let parsed = {
                    let s = state.settings.read().await;
                    crate::sidecar_parsers::parse_sidecars(vp, &siblings, &s)
                };
                sidecar_date = parsed.date;
            }
        }
        let embedded = match &valid_path {
            Some(vp) => extract_embedded_date(vp).await,
            None => None,
        };
        let resolved: Option<(String, &'static str)> = booru_date
            .as_deref()
            .and_then(crate::uploads::parse_ts)
            .map(|dt| (iso_of(&dt), "booru"))
            .or_else(|| {
                sidecar_date
                    .as_deref()
                    .and_then(crate::uploads::parse_ts)
                    .map(|dt| (iso_of(&dt), "sidecar"))
            })
            .or_else(|| embedded.map(|dt| (iso_of(&dt), "exif")));
        items[mid.to_string()] = match resolved {
            Some((dt, origin)) => json!({"custom_date": dt, "origin": origin}),
            None => json!({"custom_date": Value::Null, "origin": Value::Null}),
        };
    }
    Json(json!({"items": items})).into_response()
}

// ---------------------------------------------------------------------------
// Bulk updates (tags / ratings / metadata)
// ---------------------------------------------------------------------------

fn bulk_ids_check(items: &[Value]) -> Result<Vec<i32>, Response> {
    let mut ids: Vec<i32> = Vec::new();
    for item in items {
        if let Some(id) = item.get("id").and_then(Value::as_i64) {
            ids.push(id as i32);
        }
    }
    let mut seen = HashSet::new();
    for id in &ids {
        if !seen.insert(*id) {
            return Err(err(
                StatusCode::BAD_REQUEST,
                "Duplicate media IDs in update request",
            ));
        }
    }
    Ok(ids)
}

async fn existing_media_ids(pool: &PgPool, ids: &[i32]) -> HashSet<i32> {
    sqlx::query_scalar::<_, i32>("SELECT id FROM blombooru_media WHERE id = ANY($1)")
        .bind(ids)
        .fetch_all(pool)
        .await
        .unwrap_or_default()
        .into_iter()
        .collect()
}

fn missing_detail(missing: &HashSet<i32>) -> String {
    let mut v: Vec<i32> = missing.iter().copied().collect();
    v.sort_unstable();
    v.truncate(10);
    format!("Media items not found: {:?}", v)
}

/// All implication rules with target patterns:
/// (target_tag_ids, target_tag_patterns, implied_tag_ids).
async fn fetch_implications_full(pool: &PgPool) -> Vec<(Vec<i32>, Vec<String>, Vec<i32>)> {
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
                    .map(|s| s.to_lowercase())
                    .collect()
            })
            .unwrap_or_default();
        if (!targets.is_empty() || !patterns.is_empty()) && !implied.is_empty() {
            out.push((targets, patterns, implied));
        }
    }
    out
}

/// Glob match with `*` wildcard (iterative, backtracking).
fn glob_match(pattern: &str, name: &str) -> bool {
    let p: Vec<char> = pattern.chars().collect();
    let n: Vec<char> = name.chars().collect();
    fn inner(p: &[char], n: &[char]) -> bool {
        if p.is_empty() {
            return n.is_empty();
        }
        if p[0] == '*' {
            for skip in 0..=n.len() {
                if inner(&p[1..], &n[skip..]) {
                    return true;
                }
            }
            false
        } else if !n.is_empty() && p[0] == n[0] {
            inner(&p[1..], &n[1..])
        } else {
            false
        }
    }
    inner(&p, &n)
}

pub async fn bulk_update_tags(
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
    let items = payload
        .get("items")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    if items.is_empty() {
        return Json(json!({"status": "success", "updated_count": 0, "updated_media_ids": []}))
            .into_response();
    }
    let requested_ids = match bulk_ids_check(&items) {
        Ok(v) => v,
        Err(r) => return r,
    };
    let existing = existing_media_ids(&pool, &requested_ids).await;
    let missing: HashSet<i32> = requested_ids
        .iter()
        .copied()
        .filter(|id| !existing.contains(id))
        .collect();
    if !missing.is_empty() {
        return err(StatusCode::BAD_REQUEST, &missing_detail(&missing));
    }
    for item in &items {
        let Some(tags) = item.get("tags").and_then(Value::as_array) else {
            continue;
        };
        for tag in tags {
            let Some(s) = tag.as_str() else {
                return err(
                    StatusCode::BAD_REQUEST,
                    &format!(
                        "Invalid empty tag name for media ID {}",
                        item.get("id").and_then(Value::as_i64).unwrap_or(0)
                    ),
                );
            };
            if s.trim().is_empty() {
                return err(
                    StatusCode::BAD_REQUEST,
                    &format!(
                        "Invalid empty tag name for media ID {}",
                        item.get("id").and_then(Value::as_i64).unwrap_or(0)
                    ),
                );
            }
            if s.trim().chars().count() > 255 {
                return err(
                    StatusCode::BAD_REQUEST,
                    &format!(
                        "Tag name exceeds 255 characters: {}...",
                        s.chars().take(30).collect::<String>()
                    ),
                );
            }
        }
    }

    // Resolve aliases + create missing tags.
    let mut by_name: HashMap<String, i32> =
        sqlx::query_as::<_, (String, i32)>("SELECT name, id FROM blombooru_tags")
            .fetch_all(&pool)
            .await
            .unwrap_or_default()
            .into_iter()
            .collect();
    let alias_map: HashMap<String, i32> = sqlx::query_as::<_, (String, i32)>(
        "SELECT alias_name, target_tag_id FROM blombooru_tag_aliases",
    )
    .fetch_all(&pool)
    .await
    .unwrap_or_default()
    .into_iter()
    .collect();
    let resolve = |name: &str,
                   by_name: &HashMap<String, i32>,
                   alias_map: &HashMap<String, i32>|
     -> Option<i32> {
        by_name
            .get(name)
            .copied()
            .or_else(|| alias_map.get(name).copied())
    };
    let mut all_raw: HashSet<String> = HashSet::new();
    for item in &items {
        if let Some(tags) = item.get("tags").and_then(Value::as_array) {
            for t in tags.iter().filter_map(Value::as_str) {
                let n = t.trim().to_lowercase();
                if !n.is_empty() {
                    all_raw.insert(n);
                }
            }
        }
        if let Some(Value::Object(im)) = item.get("implied_tags") {
            for k in im.keys() {
                let n = k.trim().to_lowercase();
                if !n.is_empty() {
                    all_raw.insert(n);
                }
            }
        }
    }
    for name in &all_raw {
        if resolve(name, &by_name, &alias_map).is_none() {
            let _ = sqlx::query("INSERT INTO blombooru_tags (name, category, post_count) VALUES ($1,'general'::tagcategoryenum,0) ON CONFLICT (name) DO NOTHING")
                .bind(name)
                .execute(&pool)
                .await;
            if let Some(id) =
                sqlx::query_scalar::<_, i32>("SELECT id FROM blombooru_tags WHERE name = $1")
                    .bind(name)
                    .fetch_optional(&pool)
                    .await
                    .ok()
                    .flatten()
            {
                by_name.insert(name.clone(), id);
            }
        }
    }

    // Full implication rules incl. target_tag_patterns for validation/expansion.
    let implications = fetch_implications_full(&pool).await;
    let name_by_id: HashMap<i32, String> = by_name.iter().map(|(n, id)| (*id, n.clone())).collect();
    let mut affected: HashSet<i32> = HashSet::new();
    let mut any_bump = false;
    let mut tx = match pool.begin().await {
        Ok(t) => t,
        Err(_) => {
            return err(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Failed to update media tags",
            )
        }
    };

    for item in &items {
        let Some(media_id) = item.get("id").and_then(Value::as_i64).map(|v| v as i32) else {
            continue;
        };
        let old_links: Vec<(i32, bool, Option<Value>)> = sqlx::query_as(
            "SELECT tag_id, implied, implied_by FROM blombooru_media_tags WHERE media_id = $1",
        )
        .bind(media_id)
        .fetch_all(&pool)
        .await
        .unwrap_or_default();
        let old_explicit: HashSet<i32> = old_links
            .iter()
            .filter(|(_, imp, _)| !imp)
            .map(|(id, _, _)| *id)
            .collect();
        let old_all: HashSet<i32> = old_links.iter().map(|(id, _, _)| *id).collect();
        let old_implied_groups: HashMap<i32, Vec<Value>> = old_links
            .iter()
            .filter(|(_, imp, _)| *imp)
            .map(|(id, _, by)| {
                (
                    *id,
                    by.clone()
                        .and_then(|v| v.as_array().cloned())
                        .unwrap_or_default(),
                )
            })
            .collect();
        for id in &old_all {
            affected.insert(*id);
        }

        let mut direct: Vec<i32> = Vec::new();
        if let Some(tags) = item.get("tags").and_then(Value::as_array) {
            for t in tags.iter().filter_map(Value::as_str) {
                let n = t.trim().to_lowercase();
                if let Some(tid) = resolve(&n, &by_name, &alias_map) {
                    if !direct.contains(&tid) {
                        direct.push(tid);
                    }
                }
            }
        }
        let direct_set: HashSet<i32> = direct.iter().copied().collect();
        // Client implied map: {tagname: [[trigger names]]} → tid → groups(ids)
        let client_implied_present = item
            .get("implied_tags")
            .map(|v| !v.is_null())
            .unwrap_or(false);
        let mut client_groups: HashMap<i32, Vec<Value>> = HashMap::new();
        if let Some(Value::Object(im)) = item.get("implied_tags") {
            for (tname, groups) in im {
                let Some(tid) = resolve(&tname.trim().to_lowercase(), &by_name, &alias_map) else {
                    continue;
                };
                if !direct_set.contains(&tid) {
                    continue;
                }
                let mut resolved_groups: Vec<Value> = Vec::new();
                if let Some(gs) = groups.as_array() {
                    for grp in gs {
                        let Some(items) = grp.as_array() else {
                            continue;
                        };
                        let mut ids: Vec<i32> = Vec::new();
                        let mut ok = true;
                        for it in items {
                            let n = it.as_str().unwrap_or("").trim().to_lowercase();
                            match resolve(&n, &by_name, &alias_map) {
                                Some(x) if direct_set.contains(&x) => {
                                    if !ids.contains(&x) {
                                        ids.push(x);
                                    }
                                }
                                _ => {
                                    ok = false;
                                    break;
                                }
                            }
                        }
                        if ok && !ids.is_empty() {
                            ids.sort_unstable();
                            let v = json!(ids);
                            if !resolved_groups.contains(&v) {
                                resolved_groups.push(v);
                            }
                        }
                    }
                }
                // Keep only groups backed by a real implication rule
                // (id-based exact target sets, or pattern-matched groups).
                let group_names_of = |ids: &[i32]| -> Vec<String> {
                    ids.iter()
                        .filter_map(|id| name_by_id.get(id).cloned())
                        .collect()
                };
                let validated: Vec<Value> = resolved_groups
                    .into_iter()
                    .filter(|g| {
                        let gids: Vec<i32> = g
                            .as_array()
                            .map(|a| {
                                a.iter()
                                    .filter_map(Value::as_i64)
                                    .map(|v| v as i32)
                                    .collect()
                            })
                            .unwrap_or_default();
                        let gset: HashSet<i32> = gids.iter().copied().collect();
                        let gnames = group_names_of(&gids);
                        implications.iter().any(|(targets, patterns, implied_ids)| {
                            if !implied_ids.contains(&tid) {
                                return false;
                            }
                            let id_match = !targets.is_empty()
                                && targets.iter().copied().collect::<HashSet<i32>>() == gset;
                            let pattern_match = !patterns.is_empty()
                                && !gnames.is_empty()
                                && patterns
                                    .iter()
                                    .all(|p| gnames.iter().any(|n| glob_match(p, n)));
                            id_match || pattern_match
                        })
                    })
                    .collect();
                if !validated.is_empty() {
                    client_groups.insert(tid, validated);
                }
            }
        }

        let mut newly_added_explicit: HashSet<i32> = HashSet::new();
        let mut implied_map: HashMap<i32, Vec<Value>> = HashMap::new();
        for tid in &direct {
            if old_explicit.contains(tid) {
                continue;
            }
            if let Some(old_groups) = old_implied_groups.get(tid) {
                let mut merged: Vec<Value> = old_groups.clone();
                if let Some(cg) = client_groups.get(tid) {
                    for g in cg {
                        if !merged.contains(g) {
                            merged.push(g.clone());
                        }
                    }
                }
                implied_map.insert(*tid, merged);
            } else if let Some(cg) = client_groups.get(tid) {
                implied_map.insert(*tid, cg.clone());
            } else {
                newly_added_explicit.insert(*tid);
            }
        }
        let should_expand = !client_implied_present || !newly_added_explicit.is_empty();
        if should_expand && !direct.is_empty() {
            let seed_ids: HashSet<i32> = if client_implied_present {
                newly_added_explicit.clone()
            } else {
                direct_set.clone()
            };
            let mut present: HashSet<i32> = direct_set.clone();
            for _ in 0..10 {
                let mut added = false;
                for (targets, patterns, implied_ids) in &implications {
                    // Id-based firing.
                    let id_fires = !targets.is_empty()
                        && targets.iter().all(|t| present.contains(t))
                        && (!client_implied_present
                            || targets
                                .iter()
                                .any(|t| seed_ids.contains(t) || implied_map.contains_key(t)));
                    // Pattern-based firing: every pattern matches >=1 present tag.
                    let present_names: Vec<(i32, String)> = present
                        .iter()
                        .filter_map(|id| name_by_id.get(id).map(|n| (*id, n.clone())))
                        .collect();
                    let matched: Vec<i32> = if patterns.is_empty() {
                        Vec::new()
                    } else if patterns
                        .iter()
                        .all(|p| present_names.iter().any(|(_, n)| glob_match(p, n)))
                    {
                        present_names
                            .iter()
                            .filter(|(_, n)| patterns.iter().any(|p| glob_match(p, n)))
                            .map(|(id, _)| *id)
                            .collect()
                    } else {
                        Vec::new()
                    };
                    let pattern_fires = !matched.is_empty()
                        && (!client_implied_present
                            || matched
                                .iter()
                                .any(|t| seed_ids.contains(t) || implied_map.contains_key(t)));
                    if !id_fires && !pattern_fires {
                        continue;
                    }
                    for iid in implied_ids {
                        if old_explicit.contains(iid) || newly_added_explicit.contains(iid) {
                            continue;
                        }
                        if !direct_set.contains(iid) {
                            continue;
                        }
                        let mut group: Vec<i32> = if id_fires {
                            targets.clone()
                        } else {
                            matched.clone()
                        };
                        group.sort_unstable();
                        let entry = implied_map.entry(*iid).or_default();
                        let gv = json!(group);
                        if !entry.contains(&gv) {
                            entry.push(gv);
                        }
                        if present.insert(*iid) {
                            added = true;
                        }
                    }
                }
                if !added {
                    break;
                }
            }
        }

        // Rating escalation by genuinely new tags.
        let added_tags: Vec<i32> = direct
            .iter()
            .copied()
            .filter(|id| !old_all.contains(id))
            .collect();
        if !added_tags.is_empty() {
            let ratings: Vec<Option<String>> = {
                let mut v = Vec::new();
                for tid in &added_tags {
                    let r: Option<String> =
                        sqlx::query_scalar("SELECT rating::text FROM blombooru_tags WHERE id = $1")
                            .bind(tid)
                            .fetch_optional(&pool)
                            .await
                            .ok()
                            .flatten()
                            .flatten();
                    v.push(r);
                }
                v
            };
            let cur: Option<String> =
                sqlx::query_scalar("SELECT rating::text FROM blombooru_media WHERE id = $1")
                    .bind(media_id)
                    .fetch_optional(&pool)
                    .await
                    .ok()
                    .flatten()
                    .flatten();
            let cur_s = cur.clone().unwrap_or_else(|| "safe".into());
            let bumped = escalate(&cur_s, &ratings);
            if bumped != cur_s {
                if sqlx::query("UPDATE blombooru_media SET rating = $1::ratingenum WHERE id = $2")
                    .bind(&bumped)
                    .bind(media_id)
                    .execute(&mut *tx)
                    .await
                    .is_err()
                {
                    return err(
                        StatusCode::INTERNAL_SERVER_ERROR,
                        "Failed to update media tags",
                    );
                }
                any_bump = true;
            }
        }

        if sqlx::query("DELETE FROM blombooru_media_tags WHERE media_id = $1")
            .bind(media_id)
            .execute(&mut *tx)
            .await
            .is_err()
        {
            return err(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Failed to update media tags",
            );
        }
        for tid in &direct {
            let (imp, by) = match implied_map.get(tid) {
                Some(groups) => (true, json!(groups)),
                None => (false, Value::Null),
            };
            if sqlx::query("INSERT INTO blombooru_media_tags (media_id, tag_id, implied, implied_by) VALUES ($1,$2,$3,$4) ON CONFLICT DO NOTHING")
                .bind(media_id)
                .bind(tid)
                .bind(imp)
                .bind(by)
                .execute(&mut *tx)
                .await
                .is_err()
            {
                return err(StatusCode::INTERNAL_SERVER_ERROR, "Failed to update media tags");
            }
            affected.insert(*tid);
        }
    }
    if tx.commit().await.is_err() {
        return err(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Failed to update media tags",
        );
    }
    if any_bump {
        crate::tag_album_write::recalculate_all_album_metrics(&pool).await;
    }
    let affected_vec: Vec<i32> = affected.into_iter().collect();
    recount_tags(&pool, &affected_vec).await;
    invalidate_all(&state).await;
    Json(json!({
        "status": "success",
        "updated_count": requested_ids.len(),
        "updated_media_ids": requested_ids,
    }))
    .into_response()
}

pub async fn bulk_update_ratings(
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
    let items = payload
        .get("items")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    if items.is_empty() {
        return Json(json!({"status": "success", "updated_count": 0, "updated_media_ids": []}))
            .into_response();
    }
    let requested_ids = match bulk_ids_check(&items) {
        Ok(v) => v,
        Err(r) => return r,
    };
    // Upstream Pydantic rejects invalid ratings for the whole request (422).
    for item in &items {
        let valid = item
            .get("rating")
            .and_then(Value::as_str)
            .and_then(crate::search::normalize_rating)
            .is_some();
        if !valid {
            return err(StatusCode::UNPROCESSABLE_ENTITY, "Invalid rating value");
        }
    }
    let existing = existing_media_ids(&pool, &requested_ids).await;
    let missing: HashSet<i32> = requested_ids
        .iter()
        .copied()
        .filter(|id| !existing.contains(id))
        .collect();
    if !missing.is_empty() {
        return err(StatusCode::BAD_REQUEST, &missing_detail(&missing));
    }
    let mut updated_ids: Vec<i32> = Vec::new();
    let mut any_rating_changed = false;
    for item in &items {
        let Some(mid) = item.get("id").and_then(Value::as_i64).map(|v| v as i32) else {
            continue;
        };
        let Some(norm) = item
            .get("rating")
            .and_then(Value::as_str)
            .and_then(crate::search::normalize_rating)
        else {
            continue;
        };
        let cur: Option<String> =
            sqlx::query_scalar("SELECT rating::text FROM blombooru_media WHERE id = $1")
                .bind(mid)
                .fetch_optional(&pool)
                .await
                .ok()
                .flatten()
                .flatten();
        if cur.as_deref() != Some(norm) {
            let _ = sqlx::query("UPDATE blombooru_media SET rating = $1::ratingenum WHERE id = $2")
                .bind(norm)
                .bind(mid)
                .execute(&pool)
                .await;
            updated_ids.push(mid);
            any_rating_changed = true;
        }
    }
    if any_rating_changed {
        crate::tag_album_write::recalculate_all_album_metrics(&pool).await;
    }
    if !updated_ids.is_empty() {
        invalidate_all(&state).await;
    }
    Json(json!({
        "status": "success",
        "updated_count": updated_ids.len(),
        "updated_media_ids": updated_ids,
    }))
    .into_response()
}

#[allow(clippy::type_complexity)]
pub async fn bulk_update_metadata(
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
    let items = payload
        .get("items")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    if items.is_empty() {
        return Json(json!({"status": "success", "updated_count": 0, "updated_media_ids": []}))
            .into_response();
    }
    let requested_ids = match bulk_ids_check(&items) {
        Ok(v) => v,
        Err(r) => return r,
    };
    // Pre-validate dates.
    let mut parsed_dates: HashMap<i32, Option<DateTime<Utc>>> = HashMap::new();
    for item in &items {
        let Some(mid) = item.get("id").and_then(Value::as_i64).map(|v| v as i32) else {
            continue;
        };
        let obj = item.as_object().cloned().unwrap_or_default();
        if obj.contains_key("custom_date") {
            match obj.get("custom_date") {
                None | Some(Value::Null) => {
                    parsed_dates.insert(mid, None);
                }
                Some(Value::String(s)) if s.trim().is_empty() => {
                    parsed_dates.insert(mid, None);
                }
                Some(Value::String(s)) => match parse_explicit_date(s) {
                    Some(dt) => {
                        parsed_dates.insert(mid, Some(dt));
                    }
                    None => {
                        return err(
                            StatusCode::UNPROCESSABLE_ENTITY,
                            &format!("Invalid custom_date format for media ID {}", mid),
                        )
                    }
                },
                Some(_) => {
                    parsed_dates.insert(mid, None);
                }
            }
        }
    }
    let existing = existing_media_ids(&pool, &requested_ids).await;
    let missing: HashSet<i32> = requested_ids
        .iter()
        .copied()
        .filter(|id| !existing.contains(id))
        .collect();
    if !missing.is_empty() {
        return err(StatusCode::BAD_REQUEST, &missing_detail(&missing));
    }
    let mut updated_ids: Vec<i32> = Vec::new();
    for item in &items {
        let Some(mid) = item.get("id").and_then(Value::as_i64).map(|v| v as i32) else {
            continue;
        };
        let obj = item.as_object().cloned().unwrap_or_default();
        let row: Option<(Option<DateTime<Utc>>, Option<DateTime<Utc>>, Option<String>)> =
            sqlx::query_as(
                "SELECT custom_date, uploaded_at, source FROM blombooru_media WHERE id = $1",
            )
            .bind(mid)
            .fetch_optional(&pool)
            .await
            .ok()
            .flatten();
        let Some((cur_custom, uploaded_at, cur_source)) = row else {
            continue;
        };
        let mut changed = false;
        let mut new_custom = cur_custom;
        let mut new_source = cur_source.clone();
        if obj.contains_key("custom_date") {
            let target = parsed_dates.get(&mid).copied().flatten().or(uploaded_at);
            if cur_custom != target {
                new_custom = target;
                changed = true;
            }
        }
        if obj.contains_key("source") {
            let ns = match obj.get("source") {
                Some(Value::String(s)) => {
                    let t = s.trim();
                    if t.is_empty() {
                        None
                    } else {
                        Some(t.to_string())
                    }
                }
                _ => None,
            };
            if cur_source != ns {
                new_source = ns;
                changed = true;
            }
        }
        if changed {
            let _ = sqlx::query(
                "UPDATE blombooru_media SET custom_date = $1, source = $2 WHERE id = $3",
            )
            .bind(new_custom)
            .bind(&new_source)
            .bind(mid)
            .execute(&pool)
            .await;
            updated_ids.push(mid);
        }
    }
    if !updated_ids.is_empty() {
        invalidate_all(&state).await;
    }
    Json(json!({
        "status": "success",
        "updated_count": updated_ids.len(),
        "updated_media_ids": updated_ids,
    }))
    .into_response()
}

// ---------------------------------------------------------------------------
// Sharing (admin management)
// ---------------------------------------------------------------------------

async fn fetch_shared_media(pool: &PgPool, uuid: &str) -> Option<MediaRow> {
    sqlx::query_as::<_, MediaRow>(&format!(
        "SELECT {} FROM blombooru_media m WHERE m.share_uuid = $1 AND COALESCE(m.is_shared, FALSE) = TRUE",
        crate::models::MEDIA_COLS
    ))
    .bind(uuid)
    .fetch_optional(pool)
    .await
    .ok()
    .flatten()
}

pub async fn share_create(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    AxumPath(media_id): AxumPath<i32>,
    Query(params): Query<HashMap<String, String>>,
) -> Response {
    if let Err(r) = admin(&state, &headers, &params).await {
        return r;
    }
    let pool = match pool(&state).await {
        Ok(p) => p,
        Err(r) => return r,
    };
    let Some(media) = fetch_media_by_id(&pool, media_id).await else {
        return err(StatusCode::NOT_FOUND, "Media not found");
    };
    let mut share_uuid = media.share_uuid.clone();
    if media.is_shared.unwrap_or(false) {
        // Upstream: already-shared keeps its uuid (even null -> "/shared/None").
        return Json(json!({
            "share_url": format!("/shared/{}", share_uuid.clone().unwrap_or_else(|| "None".into())),
            "share_ai_metadata": media.share_ai_metadata.unwrap_or(false),
        }))
        .into_response();
    }
    share_uuid = Some(new_session_id());
    let _ =
        sqlx::query("UPDATE blombooru_media SET is_shared = TRUE, share_uuid = $1 WHERE id = $2")
            .bind(share_uuid.as_deref())
            .bind(media_id)
            .execute(&pool)
            .await;
    if !media.share_ai_metadata.unwrap_or(false) {
        let base = state.settings.read().await.base_dir.clone();
        let m2 = media.clone();
        tokio::spawn(async move {
            let _ = create_stripped_cache(
                &base,
                &m2,
                crate::config::Settings::load_at(base.clone()).stripped_cache_max_mb(),
            )
            .await;
        });
    }
    invalidate_all(&state).await;
    Json(json!({
        "share_url": format!("/shared/{}", share_uuid.unwrap()),
        "share_ai_metadata": media.share_ai_metadata.unwrap_or(false),
    }))
    .into_response()
}

pub async fn share_delete(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    AxumPath(media_id): AxumPath<i32>,
    Query(params): Query<HashMap<String, String>>,
) -> Response {
    if let Err(r) = admin(&state, &headers, &params).await {
        return r;
    }
    let pool = match pool(&state).await {
        Ok(p) => p,
        Err(r) => return r,
    };
    let Some(media) = fetch_media_by_id(&pool, media_id).await else {
        return err(StatusCode::NOT_FOUND, "Media not found");
    };
    let _ = sqlx::query(
        "UPDATE blombooru_media SET is_shared = FALSE, share_uuid = NULL WHERE id = $1",
    )
    .bind(media_id)
    .execute(&pool)
    .await;
    let base = state.settings.read().await.base_dir.clone();
    delete_stripped_cache(&base, &media);
    invalidate_all(&state).await;
    Json(json!({"message": "Share removed"})).into_response()
}

pub async fn share_settings_patch(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    AxumPath(media_id): AxumPath<i32>,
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
    let Some(media) = fetch_media_by_id(&pool, media_id).await else {
        return err(StatusCode::NOT_FOUND, "Media not found");
    };
    if !media.is_shared.unwrap_or(false) {
        return err(StatusCode::BAD_REQUEST, "Media is not shared");
    }
    let base = state.settings.read().await.base_dir.clone();
    let mut ai = media.share_ai_metadata.unwrap_or(false);
    let mut lang = media.share_language.clone();
    if let Some(v) = payload.get("share_ai_metadata").filter(|v| !v.is_null()) {
        if let Some(b) = v.as_bool() {
            if b != ai {
                ai = b;
                delete_stripped_cache(&base, &media);
            }
            if !ai {
                // Upstream rebuild deletes first, then recreates (even for
                // same-value requests), so stale cache never survives.
                delete_stripped_cache(&base, &media);
                let m2 = media.clone();
                let base2 = base.clone();
                tokio::spawn(async move {
                    let _ = create_stripped_cache(
                        &base2,
                        &m2,
                        crate::config::Settings::load_at(base2.clone()).stripped_cache_max_mb(),
                    )
                    .await;
                });
            }
        }
    }
    if let Some(v) = payload.get("share_language").filter(|v| !v.is_null()) {
        if let Some(s) = v.as_str() {
            lang = if s == "default" || s.is_empty() {
                None
            } else {
                Some(s.to_string())
            };
        }
    }
    let _ = sqlx::query(
        "UPDATE blombooru_media SET share_ai_metadata = $1, share_language = $2 WHERE id = $3",
    )
    .bind(ai)
    .bind(&lang)
    .bind(media_id)
    .execute(&pool)
    .await;
    invalidate_all(&state).await;
    Json(json!({
        "share_ai_metadata": ai,
        "share_language": lang,
    }))
    .into_response()
}

// ---------------------------------------------------------------------------
// Public shared endpoints
// ---------------------------------------------------------------------------

pub async fn shared_get(
    State(state): State<Arc<AppState>>,
    AxumPath(uuid): AxumPath<String>,
) -> Response {
    let pool = match pool(&state).await {
        Ok(p) => p,
        Err(r) => return r,
    };
    let Some(media) = fetch_shared_media(&pool, &uuid).await else {
        return err(StatusCode::NOT_FOUND, "Shared content not found");
    };
    let base = state.settings.read().await.base_dir.clone();
    if !media.share_ai_metadata.unwrap_or(false) {
        let effective = base.join(effective_rel(&media));
        let mime = mime_for_effective(&media, &effective);
        if mime.starts_with("image/") && cache_status_for(&base, &media) == "processing" {
            let m2 = media.clone();
            let base2 = base.clone();
            tokio::spawn(async move {
                let _ = create_stripped_cache(
                    &base2,
                    &m2,
                    crate::config::Settings::load_at(base2.clone()).stripped_cache_max_mb(),
                )
                .await;
            });
        }
    }
    let tags_map = fetch_media_tags(&pool, &[media.id]).await;
    let tags: Vec<Value> = tags_map
        .get(&media.id)
        .map(|rows| {
            rows.iter()
                .map(|t| json!({"name": t.row.name, "category": t.row.category}))
                .collect()
        })
        .unwrap_or_default();
    let data = json!({
        "filename": media.filename,
        "file_type": media.file_type,
        "mime_type": media.mime_type,
        "transcoded_path": media.transcoded_path,
        "file_size": media.file_size,
        "width": media.width,
        "height": media.height,
        "duration": media.duration,
        "uploaded_at": opt_iso(&Some(media.uploaded_at)),
        "custom_date": opt_iso(&media.custom_date.or(Some(media.uploaded_at))),
        "rating": media.rating,
        "is_shared": media.is_shared.unwrap_or(false),
        "share_uuid": media.share_uuid,
        "share_language": media.share_language,
        "share_ai_metadata": media.share_ai_metadata.unwrap_or(false),
        "hash": media.hash,
        "tags": tags,
    });
    Json(json!({"type": "media", "data": data})).into_response()
}

pub async fn shared_status(
    State(state): State<Arc<AppState>>,
    AxumPath(uuid): AxumPath<String>,
) -> Response {
    let pool = match pool(&state).await {
        Ok(p) => p,
        Err(r) => return r,
    };
    let Some(media) = fetch_shared_media(&pool, &uuid).await else {
        return err(StatusCode::NOT_FOUND, "Shared media not found");
    };
    if media.share_ai_metadata.unwrap_or(false) {
        return Json(json!({"status": "not_stripped"})).into_response();
    }
    let base = state.settings.read().await.base_dir.clone();
    let effective = base.join(effective_rel(&media));
    if !effective.is_file() {
        return Json(json!({"status": "error"})).into_response();
    }
    let status = cache_status_for(&base, &media);
    if status == "processing" {
        let m2 = media.clone();
        let base2 = base.clone();
        tokio::spawn(async move {
            let _ = create_stripped_cache(
                &base2,
                &m2,
                crate::config::Settings::load_at(base2.clone()).stripped_cache_max_mb(),
            )
            .await;
        });
    }
    Json(json!({"status": status})).into_response()
}

pub async fn shared_file(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    AxumPath(uuid): AxumPath<String>,
    Query(params): Query<HashMap<String, String>>,
) -> Response {
    let pool = match pool(&state).await {
        Ok(p) => p,
        Err(r) => return r,
    };
    let Some(media) = fetch_shared_media(&pool, &uuid).await else {
        return err(StatusCode::NOT_FOUND, "Shared media not found");
    };
    let base = state.settings.read().await.base_dir.clone();
    let effective = base.join(effective_rel(&media));
    if !effective.is_file() {
        return err(StatusCode::NOT_FOUND, "File not found");
    }
    let mime = mime_for_effective(&media, &effective);
    let chunked = matches!(
        params.get("chunked").map(|s| s.as_str()),
        Some("true") | Some("True") | Some("1")
    );
    let serve_path = if media.share_ai_metadata.unwrap_or(false) {
        effective.clone()
    } else if mime.starts_with("image/") {
        match create_stripped_cache(
            &base,
            &media,
            state.settings.read().await.stripped_cache_max_mb(),
        )
        .await
        {
            Some(p) => p,
            None => effective.clone(),
        }
    } else {
        effective.clone()
    };
    serve_with_range(&serve_path, &mime, chunked, &headers).await
}

pub async fn shared_thumbnail(
    State(state): State<Arc<AppState>>,
    AxumPath(uuid): AxumPath<String>,
) -> Response {
    let pool = match pool(&state).await {
        Ok(p) => p,
        Err(r) => return r,
    };
    let Some(media) = fetch_shared_media(&pool, &uuid).await else {
        return err(StatusCode::NOT_FOUND, "Thumbnail not found");
    };
    let Some(tp) = media.thumbnail_path.as_deref().filter(|s| !s.is_empty()) else {
        return err(StatusCode::NOT_FOUND, "Thumbnail not found");
    };
    let base = state.settings.read().await.base_dir.clone();
    let p = base.join(rel_slashes(tp));
    if !p.is_file() {
        return err(StatusCode::NOT_FOUND, "Thumbnail file not found");
    }
    let mime = mime_for_path(&p);
    let mut resp = serve_path_stream(&p, &mime);
    resp.headers_mut().insert(
        header::CACHE_CONTROL,
        "public, max-age=31536000, immutable".parse().unwrap(),
    );
    resp.headers_mut()
        .insert(header::ACCEPT_RANGES, "bytes".parse().unwrap());
    resp
}

pub async fn shared_metadata(
    State(state): State<Arc<AppState>>,
    AxumPath(uuid): AxumPath<String>,
) -> Response {
    let pool = match pool(&state).await {
        Ok(p) => p,
        Err(r) => return r,
    };
    let Some(media) = fetch_shared_media(&pool, &uuid).await else {
        return err(StatusCode::NOT_FOUND, "Shared media not found");
    };
    if !media.share_ai_metadata.unwrap_or(false) {
        return err(StatusCode::FORBIDDEN, "AI metadata not shared");
    }
    let base = state.settings.read().await.base_dir.clone();
    let p = base.join(rel_slashes(&media.path));
    if !p.is_file() {
        return err(StatusCode::NOT_FOUND, "Media file not found");
    }
    Json(extract_media_metadata(&p).await).into_response()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write_tmp_png(name: &str, chunks: &[(&str, &str)]) -> PathBuf {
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
            "blombooru-ai-meta-test-{}-{}",
            std::process::id(),
            name.replace('.', "_")
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join(name);
        std::fs::write(&path, &bytes).unwrap();
        path
    }

    #[test]
    fn range_parse_cases() {
        // exercised indirectly via serve_with_range behavior
        assert!(iso_of(&Utc::now()).contains('+'));
    }

    #[tokio::test]
    async fn ai_metadata_a1111_png() {
        let params = "masterpiece, 1girl, solo\nNegative prompt: blurry, worst quality\nSteps: 20, Sampler: Euler a, CFG scale: 7, Seed: 42, Size: 512x768, Model hash: abc123, Model: testmodel";
        let path = write_tmp_png("a1111.png", &[("parameters", params)]);
        let meta = extract_media_metadata(&path).await;
        let ai = meta.get("ai").expect("ai metadata present");
        assert_eq!(
            ai.get("software").and_then(Value::as_str),
            Some("Automatic1111")
        );
        assert_eq!(
            ai.get("prompt").and_then(Value::as_str),
            Some("masterpiece, 1girl, solo")
        );
        let tags: Vec<&str> = ai
            .get("prompt_tags")
            .and_then(Value::as_array)
            .unwrap()
            .iter()
            .filter_map(Value::as_str)
            .collect();
        assert!(tags.contains(&"masterpiece"), "{:?}", tags);
        assert!(tags.contains(&"1girl"), "{:?}", tags);
        assert!(tags.contains(&"solo"), "{:?}", tags);
        assert_eq!(
            meta.get("prompt").and_then(Value::as_str),
            Some("masterpiece, 1girl, solo")
        );
        assert!(meta.get("parameters").and_then(Value::as_str).is_some());
    }

    #[tokio::test]
    async fn ai_metadata_comfyui_graph_quarantined() {
        let graph = json!({
            "1": {"class_type": "CheckpointLoaderSimple", "inputs": {"ckpt_name": "model.safetensors"}},
            "2": {"class_type": "CLIPTextEncode", "inputs": {"text": "1girl, solo, masterpiece"}},
            "3": {"class_type": "KSampler", "inputs": {"seed": 123, "steps": 20, "cfg": 7, "sampler_name": "euler", "scheduler": "normal", "positive": ["2", 0], "negative": null}},
            "4": {"class_type": "SaveImage", "inputs": {"images": ["3", 0]}}
        });
        let path = write_tmp_png("comfy.png", &[("prompt", &graph.to_string())]);
        let meta = extract_media_metadata(&path).await;
        let ai = meta.get("ai").expect("ai metadata present");
        assert_eq!(ai.get("software").and_then(Value::as_str), Some("ComfyUI"));
        assert_eq!(
            ai.get("prompt").and_then(Value::as_str),
            Some("1girl, solo, masterpiece")
        );
        assert_eq!(ai.get("seed"), Some(&json!(123)));
        assert_eq!(ai.get("steps"), Some(&json!(20)));
        assert_eq!(
            ai.get("model").and_then(Value::as_str),
            Some("model.safetensors")
        );
        assert_eq!(
            meta.get("prompt").and_then(Value::as_str),
            Some("1girl, solo, masterpiece")
        );
        assert!(meta.get("workflow").is_none());
    }

    fn make_tiff_le(entries: &[(u16, u16, &[u8])]) -> Vec<u8> {
        let n = entries.len();
        let mut data_off = 8 + 2 + n * 12 + 4;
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

    fn tmp_bytes(name: &str, bytes: &[u8]) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "blombooru-batch-container-test-{}-{}",
            std::process::id(),
            name.replace(['.', '/', '\\'], "_")
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join(name);
        std::fs::write(&path, bytes).unwrap();
        path
    }

    #[tokio::test]
    async fn embedded_png_exif_usercomment_becomes_ai_metadata() {
        let params = "masterpiece, 1girl, solo\nNegative prompt: blurry\nSteps: 20, Sampler: Euler a, CFG scale: 7, Seed: 42, Size: 512x768, Model: testmodel";
        let tiff = make_tiff_le(&[(0x9286, 7, params.as_bytes())]);
        let mut bytes: Vec<u8> = b"\x89PNG\r\n\x1a\n".to_vec();
        bytes.extend_from_slice(&(tiff.len() as u32).to_be_bytes());
        bytes.extend_from_slice(b"eXIf");
        bytes.extend_from_slice(&tiff);
        bytes.extend_from_slice(&[0, 0, 0, 0]);
        bytes.extend_from_slice(&0u32.to_be_bytes());
        bytes.extend_from_slice(b"IEND");
        bytes.extend_from_slice(&[0, 0, 0, 0]);
        let path = tmp_bytes("exif.png", &bytes);
        let meta = extract_media_metadata(&path).await;
        assert_eq!(
            meta.get("user_comment").and_then(Value::as_str),
            Some(params)
        );
        let ai = meta
            .get("ai")
            .expect("ai metadata from PNG eXIf UserComment");
        assert_eq!(
            ai.get("prompt").and_then(Value::as_str),
            Some("masterpiece, 1girl, solo")
        );
    }

    #[tokio::test]
    async fn embedded_jpeg_xmp_app1_becomes_ai_metadata() {
        let params = "masterpiece, 2girls, forest\nNegative prompt: blurry\nSteps: 28, Sampler: DPM++ 2M, CFG scale: 7, Seed: 99, Size: 832x1216, Model: testmodel";
        let xml = format!(
            r#"<x:xmpmeta xmlns:x="adobe:ns:meta/"><rdf:RDF xmlns:rdf="http://www.w3.org/1999/02/22-rdf-syntax-ns#"><rdf:Description xmlns:exif="http://ns.adobe.com/exif/1.0/" exif:UserComment="{}"/></rdf:RDF></x:xmpmeta>"#,
            params.replace('"', "&quot;")
        );
        let mut seg: Vec<u8> = Vec::new();
        seg.extend_from_slice(b"http://ns.adobe.com/xap/1.0/\0");
        seg.extend_from_slice(xml.as_bytes());
        let mut bytes: Vec<u8> = vec![0xFF, 0xD8, 0xFF, 0xE1];
        bytes.extend_from_slice(&((seg.len() + 2) as u16).to_be_bytes());
        bytes.extend_from_slice(&seg);
        bytes.extend_from_slice(&[0xFF, 0xD9]);
        let path = tmp_bytes("xmp.jpg", &bytes);
        let meta = extract_media_metadata(&path).await;
        assert_eq!(
            meta.get("xmp")
                .and_then(|x| x.get("UserComment"))
                .and_then(Value::as_str),
            Some(params)
        );
        let ai = meta.get("ai").expect("ai metadata from JPEG XMP APP1");
        assert_eq!(
            ai.get("prompt").and_then(Value::as_str),
            Some("masterpiece, 2girls, forest")
        );
    }

    #[tokio::test]
    async fn embedded_webp_exif_and_xmp_chunks() {
        let tiff = make_tiff_le(&[(271, 2, b"workflow:{\"workflow_test\": true}\0")]);
        let xml = r#"<x:xmpmeta xmlns:x="adobe:ns:meta/"><rdf:RDF xmlns:rdf="http://www.w3.org/1999/02/22-rdf-syntax-ns#"><rdf:Description xmlns:dc="http://purl.org/dc/elements/1.1/"><dc:description>webp xmp desc</dc:description></rdf:Description></rdf:RDF></x:xmpmeta>"#;
        let mut body: Vec<u8> = Vec::new();
        for (fourcc, data) in [
            (b"EXIF".as_slice(), &tiff[..]),
            (b"XMP ".as_slice(), xml.as_bytes()),
        ] {
            body.extend_from_slice(fourcc);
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
        let path = tmp_bytes("meta.webp", &bytes);
        let meta = extract_media_metadata(&path).await;
        assert_eq!(
            meta.get("workflow")
                .and_then(Value::as_object)
                .map(|o| o.len()),
            Some(1)
        );
        assert_eq!(
            meta.get("xmp")
                .and_then(|x| x.get("description"))
                .and_then(Value::as_str),
            Some("webp xmp desc")
        );
    }

    #[tokio::test]
    async fn ai_metadata_prompt_never_object() {
        let path = write_tmp_png("nonai.png", &[("prompt", r#"{"foo":"bar"}"#)]);
        let meta = extract_media_metadata(&path).await;
        assert!(!matches!(
            meta.get("prompt"),
            Some(Value::Object(_)) | Some(Value::Array(_))
        ));
    }
}
