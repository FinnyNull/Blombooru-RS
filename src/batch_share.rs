//! Gallery batch endpoints + media sharing (P3 remainder): batch reads
//! (tags_only/ai_metadata/info/full projections), batch-metadata,
//! batch-scan-dates, bulk tag/rating/metadata updates, share
//! create/remove/settings, and the public `/api/shared/{uuid}` family with
//! stripped-cache serving. Mirrors upstream `routes/media/listing.py` +
//! `routes/media/sharing.py` + `routes/sharing.py`. (No rate limiter on
//! public shared routes — upstream's shared_limiter is not reproduced.)

use crate::api::{check_read_access, fetch_media_by_id, fetch_media_tags, media_to_json, pool};
use crate::backup::serve_path_stream;
use crate::models::MediaRow;
use crate::update_source::{extract_embedded_date_with, parse_explicit_date};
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
    let mut visited: HashSet<usize> = HashSet::new();
    while idx < ifds.len() {
        let ifd_off = ifds[idx];
        idx += 1;
        // Cap total IFDs visited and break offset cycles (crafted EXIF
        // offsets can otherwise loop forever).
        if !visited.insert(ifd_off) {
            continue;
        }
        if visited.len() > 4 {
            break;
        }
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

/// Extract the `xmpNote:HasExtendedXMP` GUID (32 hex chars) from a main
/// XMP packet, whether it appears as an attribute or element value.
fn extended_xmp_guid(main_packet: &[u8]) -> Option<String> {
    let text = String::from_utf8_lossy(main_packet);
    let idx = text.find("HasExtendedXMP")?;
    let tail = &text[idx + "HasExtendedXMP".len()..];
    let mut run = String::new();
    for ch in tail.chars() {
        if ch.is_ascii_hexdigit() {
            run.push(ch);
            if run.len() == 32 {
                return Some(run.to_lowercase());
            }
        } else if !run.is_empty() {
            // First hex run after the name is the value; a shorter run
            // means this occurrence was not the value — stop scanning
            // this occurrence rather than guessing later attributes.
            if run.len() >= 32 {
                return Some(run[..32].to_lowercase());
            }
            return None;
        }
    }
    None
}

/// JPEG APP1 XMP packets: the main packet (`http://ns.adobe.com/xap/1.0/\0`
/// prefix) plus, when present, the reassembled Extended XMP packet from
/// `http://ns.adobe.com/xmp/extension/\0` segments (Adobe XMP
/// specification, part 3: 32-char GUID, u32 total length, u32 chunk
/// offset, then chunk data). Extended chunks are accepted only when
/// their GUID matches the main packet's `HasExtendedXMP` value and the
/// reassembled bytes are complete; otherwise the main packet alone is
/// returned.
fn jpeg_xmp_packets(bytes: &[u8]) -> Vec<Vec<u8>> {
    let mut out: Vec<Vec<u8>> = Vec::new();
    if bytes.len() < 4 || bytes[0] != 0xFF || bytes[1] != 0xD8 {
        return out;
    }
    const XMP_NS: &[u8] = b"http://ns.adobe.com/xap/1.0/\0";
    const EXT_NS: &[u8] = b"http://ns.adobe.com/xmp/extension/\0";
    let mut main: Option<Vec<u8>> = None;
    let mut ext_segments: Vec<(String, u32, u32, Vec<u8>)> = Vec::new();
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
        if marker == 0xE1 {
            let payload = &bytes[i + 4..i + 2 + len];
            if payload.len() >= XMP_NS.len() && &payload[..XMP_NS.len()] == XMP_NS {
                if main.is_none() {
                    main = Some(payload[XMP_NS.len()..].to_vec());
                }
            } else if payload.len() >= EXT_NS.len() + 40 && &payload[..EXT_NS.len()] == EXT_NS {
                let rest = &payload[EXT_NS.len()..];
                let guid = String::from_utf8_lossy(&rest[0..32]).to_lowercase();
                let total = u32::from_be_bytes([rest[32], rest[33], rest[34], rest[35]]);
                let offset = u32::from_be_bytes([rest[36], rest[37], rest[38], rest[39]]);
                if guid.len() == 32 && total > 0 {
                    ext_segments.push((guid, total, offset, rest[40..].to_vec()));
                }
            }
        }
        i += 2 + len;
    }
    let Some(main_packet) = main else {
        return out;
    };
    out.push(main_packet.clone());
    if !ext_segments.is_empty() {
        if let Some(want) = extended_xmp_guid(&main_packet) {
            let segs: Vec<&(String, u32, u32, Vec<u8>)> = ext_segments
                .iter()
                .filter(|(g, _, _, _)| g == &want)
                .collect();
            if let Some(assembled) = assemble_extended_xmp(&segs) {
                out.push(assembled);
            }
        }
    }
    out
}

/// Reassemble Extended XMP chunks (any order) into the full packet.
/// Returns None on inconsistent totals, out-of-range chunks, conflicts,
/// gaps, or an implausible total size.
fn assemble_extended_xmp(segs: &[&(String, u32, u32, Vec<u8>)]) -> Option<Vec<u8>> {
    let mut total: Option<u32> = None;
    for (_, t, _, _) in segs {
        match total {
            None => total = Some(*t),
            Some(prev) if prev != *t => return None,
            _ => {}
        }
    }
    let total = total? as usize;
    if total == 0 || total > 64 * 1024 * 1024 {
        return None;
    }
    let mut buf = vec![0u8; total];
    let mut filled = vec![false; total];
    for (_, _, offset, chunk) in segs {
        let start = *offset as usize;
        let end = start.checked_add(chunk.len())?;
        if end > total {
            return None;
        }
        for (j, b) in chunk.iter().enumerate() {
            let pos = start + j;
            if filled[pos] && buf[pos] != *b {
                return None;
            }
            buf[pos] = *b;
            filled[pos] = true;
        }
    }
    if filled.iter().all(|f| *f) {
        Some(buf)
    } else {
        None
    }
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

/// True when `b` starts with a TIFF header (`II*\0` or `MM\0*`).
fn is_tiff_start(b: &[u8]) -> bool {
    b.len() >= 4 && (&b[0..4] == b"II*\0" || &b[0..4] == b"MM\0*")
}

/// Parse an EXIF item/box payload: HEIF/JXL `Exif` payloads may start
/// with a u32 offset to the TIFF header (usually 4); bare TIFF payloads
/// start directly with the TIFF header.
fn parse_exif_item_payload(data: &[u8]) -> HashMap<u16, String> {
    if is_tiff_start(data) {
        return parse_tiff_tags(data);
    }
    if data.len() >= 8 {
        let off = u32::from_be_bytes([data[0], data[1], data[2], data[3]]) as usize;
        if off >= 4 && off < data.len() && is_tiff_start(&data[off..]) {
            return parse_tiff_tags(&data[off..]);
        }
    }
    HashMap::new()
}

#[derive(Clone, Copy)]
struct BoxSpan {
    typ: [u8; 4],
    start: usize,
    end: usize,
}

/// Iterate ISO-BMFF / JPEG XL boxes in `data[start..end]`: u32 BE size
/// (1 = u64 largesize follows, 0 = extends to `end`), 4-byte type.
/// Stops at the first malformed/truncated box.
fn bmff_boxes(data: &[u8], mut pos: usize, end: usize) -> Vec<BoxSpan> {
    let mut out = Vec::new();
    let end = end.min(data.len());
    while pos + 8 <= end {
        let size32 = u32::from_be_bytes([data[pos], data[pos + 1], data[pos + 2], data[pos + 3]]);
        let typ: [u8; 4] = [data[pos + 4], data[pos + 5], data[pos + 6], data[pos + 7]];
        let (size, header) = match size32 {
            0 => (end - pos, 8usize),
            1 => {
                if pos + 16 > end {
                    break;
                }
                let large = u64::from_be_bytes([
                    data[pos + 8],
                    data[pos + 9],
                    data[pos + 10],
                    data[pos + 11],
                    data[pos + 12],
                    data[pos + 13],
                    data[pos + 14],
                    data[pos + 15],
                ]);
                if large > usize::MAX as u64 {
                    break;
                }
                (large as usize, 16usize)
            }
            n => (n as usize, 8usize),
        };
        if size < header || pos.checked_add(size).map_or(true, |e| e > end) {
            break;
        }
        out.push(BoxSpan {
            typ,
            start: pos + header,
            end: pos + size,
        });
        pos += size;
    }
    out
}

fn read_be_uint(data: &[u8], pos: &mut usize, size: usize) -> Option<u64> {
    if size == 0 {
        return Some(0);
    }
    let slice = data.get(*pos..*pos + size)?;
    let mut v: u64 = 0;
    for b in slice {
        v = (v << 8) | (*b as u64);
    }
    *pos += size;
    Some(v)
}

fn read_cstring(data: &[u8], pos: &mut usize) -> String {
    let start = *pos;
    while *pos < data.len() && data[*pos] != 0 {
        *pos += 1;
    }
    let s = String::from_utf8_lossy(&data[start..*pos]).into_owned();
    if *pos < data.len() {
        *pos += 1;
    }
    s
}

/// True for AVIF/HEIF-family files: `ftyp` whose major or a compatible
/// brand is avif/avis/heic/heif/heix/hevc/heim/heis/hevm/mif1/mif2/msf1.
fn is_bmff_image(bytes: &[u8]) -> bool {
    if bytes.len() < 12 || &bytes[4..8] != b"ftyp" {
        return false;
    }
    const BRANDS: &[&[u8; 4]] = &[
        b"avif", b"avis", b"heic", b"heif", b"heix", b"hevc", b"heim", b"heis", b"hevm", b"mif1",
        b"mif2", b"msf1",
    ];
    let ftyp_end = bmff_boxes(bytes, 0, bytes.len())
        .first()
        .map(|b| b.end)
        .unwrap_or(bytes.len())
        .min(bytes.len());
    let mut pos = 8usize;
    while pos + 4 <= ftyp_end {
        let brand = &bytes[pos..pos + 4];
        if BRANDS.iter().any(|b| b.as_slice() == brand) {
            return true;
        }
        pos += 4;
    }
    false
}

/// Extract EXIF payloads and XMP packets from an AVIF/HEIF `meta` box via
/// its `iinf` (item types/content types) and `iloc` (item extents)
/// tables. Item types handled: `Exif`, and `mime` items whose content
/// type mentions rdf/xml/xmp. Returns (exif_payloads, xmp_packets).
fn bmff_metadata_items(bytes: &[u8]) -> (Vec<Vec<u8>>, Vec<Vec<u8>>) {
    let mut exif_payloads: Vec<Vec<u8>> = Vec::new();
    let mut xmp_packets: Vec<Vec<u8>> = Vec::new();
    let top = bmff_boxes(bytes, 0, bytes.len());
    let Some(meta) = top.iter().find(|b| &b.typ == b"meta") else {
        return (exif_payloads, xmp_packets);
    };
    if meta.start + 4 > meta.end {
        return (exif_payloads, xmp_packets);
    }
    let children = bmff_boxes(bytes, meta.start + 4, meta.end);
    // Direct metadata boxes some muxers place in meta (not via items).
    for child in &children {
        if &child.typ == b"xml " || &child.typ == b"XMP " {
            let payload = bytes[child.start..child.end].to_vec();
            if !payload.is_empty() {
                xmp_packets.push(payload);
            }
        } else if &child.typ == b"Exif" {
            exif_payloads.push(bytes[child.start..child.end].to_vec());
        }
    }
    if !exif_payloads.is_empty() && !xmp_packets.is_empty() {
        return (exif_payloads, xmp_packets);
    }
    // iinf: item_id -> (item_type, content_type)
    let mut item_info: HashMap<u32, (String, String)> = HashMap::new();
    if let Some(iinf) = children.iter().find(|b| &b.typ == b"iinf") {
        let payload = &bytes[iinf.start..iinf.end];
        let mut pos = 4usize; // version/flags
        let version = payload.first().copied().unwrap_or(0);
        if version == 0 {
            pos += 2;
        } else {
            pos += 4;
        }
        if pos <= payload.len() {
            let infe_boxes = bmff_boxes(bytes, iinf.start + pos, iinf.end);
            for infe in infe_boxes {
                let p = &bytes[infe.start..infe.end];
                if p.is_empty() {
                    continue;
                }
                let iver = p[0];
                let mut cur = 4usize; // version/flags
                let item_id = if iver >= 3 {
                    let Some(id) = read_be_uint(p, &mut cur, 4) else {
                        continue;
                    };
                    id as u32
                } else {
                    let Some(id) = read_be_uint(p, &mut cur, 2) else {
                        continue;
                    };
                    id as u32
                };
                let Some(_) = read_be_uint(p, &mut cur, 2) else {
                    continue;
                }; // protection index
                if cur + 4 > p.len() {
                    continue;
                }
                let item_type = String::from_utf8_lossy(&p[cur..cur + 4]).into_owned();
                cur += 4;
                let _item_name = read_cstring(p, &mut cur);
                let mut content_type = String::new();
                if item_type == "mime" && cur < p.len() {
                    content_type = read_cstring(p, &mut cur);
                }
                item_info.insert(item_id, (item_type, content_type));
            }
        }
    }
    // iloc: item_id -> extents (construction_method 0 = file offsets)
    if let Some(iloc) = children.iter().find(|b| &b.typ == b"iloc") {
        let p = &bytes[iloc.start..iloc.end];
        if p.len() >= 6 {
            let version = p[0];
            let offset_size = (p[4] >> 4) as usize;
            let length_size = (p[4] & 0x0F) as usize;
            let base_offset_size = (p[5] >> 4) as usize;
            let index_size = if version == 1 || version == 2 {
                (p[5] & 0x0F) as usize
            } else {
                0
            };
            let mut cur = 6usize;
            let item_count = if version < 2 {
                read_be_uint(p, &mut cur, 2)
            } else {
                read_be_uint(p, &mut cur, 4)
            };
            if let Some(count) = item_count {
                for _ in 0..count.min(10_000) {
                    let item_id = if version < 2 {
                        read_be_uint(p, &mut cur, 2)
                    } else {
                        read_be_uint(p, &mut cur, 4)
                    };
                    let Some(item_id) = item_id else { break };
                    let construction_method = if version == 1 || version == 2 {
                        match read_be_uint(p, &mut cur, 2) {
                            Some(v) => v,
                            None => break,
                        }
                    } else {
                        0
                    };
                    if read_be_uint(p, &mut cur, 2).is_none() {
                        break;
                    } // data_reference_index
                    let base_offset = match read_be_uint(p, &mut cur, base_offset_size) {
                        Some(v) => v,
                        None => break,
                    };
                    let extent_count = match read_be_uint(p, &mut cur, 2) {
                        Some(v) => v,
                        None => break,
                    };
                    let mut payload: Vec<u8> = Vec::new();
                    let mut ok = true;
                    for _ in 0..extent_count.min(10_000) {
                        if index_size > 0 && read_be_uint(p, &mut cur, index_size).is_none() {
                            ok = false;
                            break;
                        }
                        let off = match read_be_uint(p, &mut cur, offset_size) {
                            Some(v) => v,
                            None => {
                                ok = false;
                                break;
                            }
                        };
                        let len = match read_be_uint(p, &mut cur, length_size) {
                            Some(v) => v,
                            None => {
                                ok = false;
                                break;
                            }
                        };
                        if construction_method == 0 {
                            let start = base_offset.saturating_add(off) as usize;
                            let end = (start as u64).saturating_add(len);
                            if end > bytes.len() as u64 {
                                ok = false;
                                break;
                            }
                            payload.extend_from_slice(&bytes[start..end as usize]);
                        }
                    }
                    if !ok || payload.is_empty() || construction_method != 0 {
                        continue;
                    }
                    if let Some((item_type, content_type)) = item_info.get(&(item_id as u32)) {
                        if item_type == "Exif" {
                            exif_payloads.push(payload);
                        } else if item_type == "mime"
                            && (content_type.contains("rdf")
                                || content_type.contains("xml")
                                || content_type.contains("xmp"))
                        {
                            xmp_packets.push(payload);
                        }
                    }
                }
            }
        }
    }
    (exif_payloads, xmp_packets)
}

/// True for JPEG XL files: container signature box (`JXL `) or a bare
/// codestream (`FF 0A` marker).
fn is_jxl(bytes: &[u8]) -> bool {
    (bytes.len() >= 12 && &bytes[0..12] == b"\x00\x00\x00\x0cJXL \x0d\x0a\x87\x0a")
        || (bytes.len() >= 2 && bytes[0] == 0xFF && bytes[1] == 0x0A)
}

/// Collect top-level JPEG XL `xml ` (XMP) and `Exif` box payloads.
/// Codestream-only files have no container boxes here (metadata boxes
/// inside the codestream follow frame data and cannot be located
/// without full codestream parsing); callers fall back to an XMP scan.
fn jxl_metadata_items(bytes: &[u8]) -> (Vec<Vec<u8>>, Vec<Vec<u8>>) {
    let mut exif_payloads: Vec<Vec<u8>> = Vec::new();
    let mut xmp_packets: Vec<Vec<u8>> = Vec::new();
    for b in bmff_boxes(bytes, 0, bytes.len()) {
        if &b.typ == b"xml " {
            let payload = bytes[b.start..b.end].to_vec();
            if !payload.is_empty() {
                xmp_packets.push(payload);
            }
        } else if &b.typ == b"Exif" {
            exif_payloads.push(bytes[b.start..b.end].to_vec());
        }
    }
    (exif_payloads, xmp_packets)
}

fn find_subslice(haystack: &[u8], needle: &[u8], from: usize) -> Option<usize> {
    if needle.is_empty() || haystack.len() < needle.len() || from > haystack.len() {
        return None;
    }
    haystack[from..]
        .windows(needle.len())
        .position(|w| w == needle)
        .map(|i| i + from)
}

/// Fallback XMP recovery for BMFF/JXL files whose box tables yielded no
/// packet (e.g. codestream-embedded XMP): locate complete
/// `<x:xmpmeta>...</x:xmpmeta>` / `<rdf:RDF>...</rdf:RDF>` spans. The
/// markers are distinctive enough that coincidental matches in image
/// data are not a practical concern; partial spans are ignored.
fn scan_xmp_packets(bytes: &[u8]) -> Vec<Vec<u8>> {
    let mut out: Vec<Vec<u8>> = Vec::new();
    for (open, close) in [
        (&b"<x:xmpmeta"[..], &b"</x:xmpmeta>"[..]),
        (&b"<rdf:RDF"[..], &b"</rdf:RDF>"[..]),
    ] {
        let mut from = 0usize;
        while out.len() < 4 {
            let Some(start) = find_subslice(bytes, open, from) else {
                break;
            };
            let Some(close_at) = find_subslice(bytes, close, start) else {
                break;
            };
            let end = close_at + close.len();
            let packet = bytes[start..end].to_vec();
            if !packet.is_empty() && !out.contains(&packet) {
                out.push(packet);
            }
            from = end;
        }
    }
    out
}

fn gif_read_subblocks(bytes: &[u8], pos: &mut usize) -> Vec<u8> {
    let mut out: Vec<u8> = Vec::new();
    while *pos < bytes.len() {
        let size = bytes[*pos] as usize;
        *pos += 1;
        if size == 0 {
            break;
        }
        let Some(chunk) = bytes.get(*pos..(*pos).saturating_add(size)) else {
            break;
        };
        out.extend_from_slice(chunk);
        *pos += size;
    }
    out
}

/// GIF XMP via the Adobe Application Extension (`XMP Data` / `XMP`
/// identifier, sub-blocks concatenated). GIF89a defines no EXIF/TIFF
/// slot — there is no standard EXIF location in GIF (and Pillow's
/// `getexif()` likewise returns nothing for GIF), so EXIF extraction
/// deliberately returns nothing for GIF instead of scanning image data
/// for TIFF-looking bytes.
fn gif_xmp_packets(bytes: &[u8]) -> Vec<Vec<u8>> {
    let mut out: Vec<Vec<u8>> = Vec::new();
    if bytes.len() < 13 || (&bytes[0..6] != b"GIF87a" && &bytes[0..6] != b"GIF89a") {
        return out;
    }
    let mut pos = 13usize; // header (6) + logical screen descriptor (7)
    let packed = bytes[10];
    if packed & 0x80 != 0 {
        let gct_size = 3 * (1usize << ((packed & 0x07) + 1));
        pos = pos.saturating_add(gct_size);
    }
    while pos < bytes.len() {
        match bytes[pos] {
            0x3B => break, // trailer
            0x21 => {
                pos += 1;
                let Some(&label) = bytes.get(pos) else { break };
                pos += 1;
                if label == 0xFF {
                    let Some(&bs) = bytes.get(pos) else { break };
                    pos += 1;
                    let bs = bs as usize;
                    let Some(app) = bytes.get(pos..pos.saturating_add(bs)) else {
                        break;
                    };
                    let is_xmp =
                        app.len() >= 11 && &app[0..8] == b"XMP Data" && &app[8..11] == b"XMP";
                    pos += bs;
                    let data = gif_read_subblocks(bytes, &mut pos);
                    if is_xmp && !data.is_empty() {
                        out.push(data);
                    }
                } else if label == 0xF9 {
                    // Graphic Control: one sized block + terminator.
                    let Some(&bs) = bytes.get(pos) else { break };
                    pos += 1 + bs as usize;
                    if bytes.get(pos) == Some(&0) {
                        pos += 1;
                    }
                } else {
                    let _ = gif_read_subblocks(bytes, &mut pos);
                }
            }
            0x2C => {
                // Image separator + 9-byte descriptor.
                pos += 1;
                let Some(desc) = bytes.get(pos..pos.saturating_add(9)) else {
                    break;
                };
                let local = desc[8];
                pos += 9;
                if local & 0x80 != 0 {
                    pos = pos.saturating_add(3 * (1usize << ((local & 0x07) + 1)));
                }
                if pos >= bytes.len() {
                    break;
                }
                pos += 1; // LZW minimum code size
                let _ = gif_read_subblocks(bytes, &mut pos);
            }
            _ => break,
        }
    }
    out
}

/// EXIF tags from any supported still container, by magic bytes (not by
/// extension): JPEG APP1 `Exif\0\0`, PNG `eXIf` chunk (raw TIFF), WebP
/// `EXIF` chunk (raw TIFF), a bare TIFF file, AVIF/HEIF `Exif` items
/// (via `meta`/`iloc`), and JPEG XL `Exif` boxes. GIF has no standard
/// EXIF slot (see `gif_xmp_packets`); codestream-only JXL EXIF lives
/// behind frame data and is not located without new dependencies.
/// Mirrors what upstream gets from Pillow's `getexif()` across formats.
#[allow(dead_code)]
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
    if is_bmff_image(bytes) {
        let (payloads, _) = bmff_metadata_items(bytes);
        for payload in &payloads {
            let tags = parse_exif_item_payload(payload);
            if !tags.is_empty() {
                return tags;
            }
        }
        return HashMap::new();
    }
    if is_jxl(bytes) {
        let (payloads, _) = jxl_metadata_items(bytes);
        for payload in &payloads {
            let tags = parse_exif_item_payload(payload);
            if !tags.is_empty() {
                return tags;
            }
        }
        return HashMap::new();
    }
    // GIF: no standard EXIF location (see gif_xmp_packets).
    HashMap::new()
}

/// Embedded XMP packets from any supported still container, in file
/// order: PNG `XML:com.adobe.xmp` text chunks (via the shared ordered
/// text-chunk parser), JPEG APP1 main + Extended XMP segments, WebP
/// `XMP ` chunk, AVIF/HEIF `mime` metadata items (with a complete-packet
/// scan fallback), JPEG XL `xml ` boxes (same fallback for
/// codestream-only files), and GIF `XMP Data` application extensions.
#[allow(dead_code)]
pub(crate) fn embedded_xmp_packets(path: &Path) -> Vec<Vec<u8>> {
    let Ok(bytes) = std::fs::read(path) else {
        return Vec::new();
    };
    let png_texts = png_text_chunks(&bytes);
    embedded_xmp_packets_bytes(&bytes, &png_texts)
}

/// Embedded XMP packets from already-read bytes. `png_texts` must be the
/// result of `png_text_chunks` for the same bytes (PNG XMP lives in text
/// chunks, which are parsed once and shared with the sidecar parser).
fn embedded_xmp_packets_bytes(bytes: &[u8], png_texts: &[(String, String)]) -> Vec<Vec<u8>> {
    let mut out: Vec<Vec<u8>> = Vec::new();
    if bytes.len() >= 2 && bytes[0] == 0xFF && bytes[1] == 0xD8 {
        out.extend(jpeg_xmp_packets(bytes));
    } else if bytes.len() >= 12 && &bytes[0..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        for (fourcc, data) in webp_chunks(bytes) {
            if &fourcc == b"XMP " && !data.is_empty() {
                out.push(data);
            }
        }
    } else if is_bmff_image(bytes) {
        let (_, packets) = bmff_metadata_items(bytes);
        out.extend(packets);
        if out.is_empty() {
            out.extend(scan_xmp_packets(bytes));
        }
    } else if is_jxl(bytes) {
        let (_, packets) = jxl_metadata_items(bytes);
        out.extend(packets);
        if out.is_empty() {
            out.extend(scan_xmp_packets(bytes));
        }
    } else if bytes.len() >= 6 && (&bytes[0..6] == b"GIF87a" || &bytes[0..6] == b"GIF89a") {
        out.extend(gif_xmp_packets(bytes));
    }
    // PNG XMP is carried in text chunks; reuse the caller's parsed chunks
    // instead of reading the file again.
    out.extend(png_xmp_from_texts(png_texts));
    out
}

/// XMP packets carried by PNG text chunks, in chunk order.
fn png_xmp_from_texts(png_texts: &[(String, String)]) -> Vec<Vec<u8>> {
    let mut out = Vec::new();
    for (k, v) in png_texts {
        let kl = k.to_lowercase();
        if (kl == "xmp" || kl == "xml:com.adobe.xmp") && !v.is_empty() {
            out.push(v.as_bytes().to_vec());
        }
    }
    out
}

/// Cap inflated PNG text (1 MiB); oversized chunks are dropped, matching
/// this parser's fail-open per-chunk behaviour.
fn png_inflate_text(data: &[u8]) -> Option<Vec<u8>> {
    use std::io::Read as _;
    let decoder = flate2::read::ZlibDecoder::new(data);
    let mut out = Vec::new();
    match decoder.take(1_048_577).read_to_end(&mut out) {
        Ok(_) if out.len() <= 1_048_576 => Some(out),
        _ => None,
    }
}

/// Parse one PNG text chunk (tEXt/zTXt/iTXt), shared by the in-memory and
/// bounded file readers.
fn png_text_chunk_value(ctype: &[u8], chunk: &[u8], out: &mut Vec<(String, String)>) {
    if ctype == b"tEXt" {
        if let Some(zero) = chunk.iter().position(|b| *b == 0) {
            let k = String::from_utf8_lossy(&chunk[..zero]).into_owned();
            let v = String::from_utf8_lossy(&chunk[zero + 1..]).into_owned();
            out.push((k, v));
        }
    } else if ctype == b"zTXt" {
        // keyword\0 compression_method compressed_text
        if let Some(zero) = chunk.iter().position(|b| *b == 0) {
            if chunk.len() > zero + 2 && chunk[zero + 1] == 0 {
                if let Some(inflated) = png_inflate_text(&chunk[zero + 2..]) {
                    let k = String::from_utf8_lossy(&chunk[..zero]).into_owned();
                    let v = String::from_utf8_lossy(&inflated).into_owned();
                    out.push((k, v));
                }
            }
        }
    } else if ctype == b"iTXt" && chunk.len() > 2 {
        // keyword\0 compression_flag compression_method lang\0 translated\0 text
        if let Some(zero) = chunk.iter().position(|b| *b == 0) {
            let k = String::from_utf8_lossy(&chunk[..zero]).into_owned();
            let rest = &chunk[zero + 1..];
            if rest.len() >= 2 {
                let compressed = rest[0] == 1;
                let mut p = 2usize;
                let mut nulls = 0;
                while p < rest.len() && nulls < 2 {
                    if rest[p] == 0 {
                        nulls += 1;
                    }
                    p += 1;
                }
                if nulls == 2 && p <= rest.len() {
                    let text = if compressed {
                        png_inflate_text(&rest[p..])
                            .map(|b| String::from_utf8_lossy(&b).into_owned())
                    } else {
                        Some(String::from_utf8_lossy(&rest[p..]).into_owned())
                    };
                    if let Some(v) = text {
                        out.push((k, v));
                    }
                }
            }
        }
    }
}

/// PNG tEXt/zTXt/iTXt chunks from in-memory bytes. Mirrors the shared
/// `parse_png_text_ordered` (interface_api) exactly, but works on bytes the
/// caller already read.
fn png_text_chunks(data: &[u8]) -> Vec<(String, String)> {
    let mut out = Vec::new();
    if data.len() < 8 || &data[0..8] != b"\x89PNG\r\n\x1a\n" {
        return out;
    }
    let mut pos = 8usize;
    while pos + 8 <= data.len() {
        let len =
            u32::from_be_bytes([data[pos], data[pos + 1], data[pos + 2], data[pos + 3]]) as usize;
        let ctype = &data[pos + 4..pos + 8];
        let start = pos + 8;
        let end = start.saturating_add(len).min(data.len());
        png_text_chunk_value(ctype, &data[start..end], &mut out);
        pos = end + 4; // skip CRC
        if ctype == b"IEND" {
            break;
        }
    }
    out
}

#[derive(Default)]
struct EmbeddedMetadataInner {
    png_texts: Vec<(String, String)>,
    exif_tags: HashMap<u16, String>,
    xmp_packets: Vec<Vec<u8>>,
}

/// Embedded EXIF/XMP/PNG-text metadata parsed from bounded ranges of a media
/// file, shared by the sidecar parser, embedded-date extraction and AI
/// metadata extraction instead of each helper re-reading the whole file.
/// Cloning is cheap (shared inner).
#[derive(Clone, Default)]
pub(crate) struct EmbeddedMetadata(Arc<EmbeddedMetadataInner>);

impl EmbeddedMetadata {
    pub(crate) fn read(path: &Path) -> Self {
        let Some(mut reader) = RangeReader::open(path) else {
            return Self::default();
        };
        read_embedded(&mut reader)
    }

    fn from_parts(
        png_texts: Vec<(String, String)>,
        exif_tags: HashMap<u16, String>,
        xmp_packets: Vec<Vec<u8>>,
    ) -> Self {
        Self(Arc::new(EmbeddedMetadataInner {
            png_texts,
            exif_tags,
            xmp_packets,
        }))
    }

    pub(crate) fn png_texts(&self) -> &[(String, String)] {
        &self.0.png_texts
    }

    pub(crate) fn exif_tags(&self) -> &HashMap<u16, String> {
        &self.0.exif_tags
    }

    pub(crate) fn xmp_packets(&self) -> &[Vec<u8>] {
        &self.0.xmp_packets
    }
}

// ---------------------------------------------------------------------------
// Bounded embedded-metadata reads (file ranges instead of the whole file)
// ---------------------------------------------------------------------------

/// Per-segment cap for metadata payloads read from disk.
const MAX_METADATA_SEGMENT: usize = 64 * 1024 * 1024;
/// Per-value cap when parsing TIFF/EXIF entries.
const MAX_TIFF_VALUE: usize = 16 * 1024 * 1024;
/// Max components for one TIFF value (bounds per-element read loops).
const MAX_TIFF_COMPONENTS: usize = 1_000_000;
/// Cap on one recovered XMP packet during the fallback scan.
const MAX_XMP_PACKET: usize = 16 * 1024 * 1024;
/// Streaming scan window.
const SCAN_CHUNK: usize = 1024 * 1024;
/// Bytes a single snapshot may buffer from metadata ranges.
const MAX_TOTAL_METADATA_READ: usize = 256 * 1024 * 1024;
/// Iteration guard for chunk/marker/box walks on malformed files.
const MAX_WALK_STEPS: usize = 1_000_000;

/// Bounded, validated random access to a file: every read is checked against
/// the file length and capped.
struct RangeReader {
    file: std::fs::File,
    len: u64,
    read_total: usize,
}

impl RangeReader {
    fn open(path: &Path) -> Option<Self> {
        let file = std::fs::File::open(path).ok()?;
        let len = file.metadata().ok()?.len();
        Some(Self {
            file,
            len,
            read_total: 0,
        })
    }

    fn len(&self) -> u64 {
        self.len
    }

    /// Read `len` bytes at `off` (validated + capped) without charging the
    /// snapshot's buffering budget. Used for transient headers/windows.
    fn read_raw(&mut self, off: u64, len: u64, cap: usize) -> Option<Vec<u8>> {
        if len > cap as u64 || off > self.len || len > self.len - off {
            return None;
        }
        if len == 0 {
            return Some(Vec::new());
        }
        use std::io::{Read as _, Seek as _, SeekFrom};
        self.file.seek(SeekFrom::Start(off)).ok()?;
        let mut buf = vec![0u8; len as usize];
        self.file.read_exact(&mut buf).ok()?;
        Some(buf)
    }

    /// Like `read_raw`, also charging the snapshot's total metadata budget.
    fn read(&mut self, off: u64, len: u64, cap: usize) -> Option<Vec<u8>> {
        if len > cap as u64
            || self.read_total.saturating_add(len as usize) > MAX_TOTAL_METADATA_READ
        {
            return None;
        }
        let out = self.read_raw(off, len, cap)?;
        self.read_total = self.read_total.saturating_add(out.len());
        Some(out)
    }

    fn read_array<const N: usize>(&mut self, off: u64) -> Option<[u8; N]> {
        let v = self.read_raw(off, N as u64, N)?;
        let mut out = [0u8; N];
        out.copy_from_slice(&v);
        Some(out)
    }

    fn read_byte(&mut self, off: u64) -> Option<u8> {
        Some(self.read_array::<1>(off)?[0])
    }

    fn head(&mut self, n: usize) -> Vec<u8> {
        let want = self.len.min(n as u64);
        self.read_raw(0, want, n).unwrap_or_default()
    }
}

/// First bytes of a file, reused for the magic-byte dispatch.
#[derive(Clone, Copy)]
struct FileMagic {
    head: [u8; 12],
    n: usize,
}

impl FileMagic {
    fn probe(r: &mut RangeReader) -> Self {
        let head = r.head(12);
        let mut buf = [0u8; 12];
        let n = head.len();
        buf[..n].copy_from_slice(&head);
        Self { head: buf, n }
    }

    fn is_jpeg(&self) -> bool {
        self.n >= 2 && self.head[0] == 0xFF && self.head[1] == 0xD8
    }

    fn is_png(&self) -> bool {
        self.n >= 8 && &self.head[..8] == b"\x89PNG\r\n\x1a\n"
    }

    fn is_webp(&self) -> bool {
        self.n >= 12 && &self.head[..4] == b"RIFF" && &self.head[8..12] == b"WEBP"
    }

    fn is_tiff(&self) -> bool {
        self.n >= 4 && (&self.head[..4] == b"II*\0" || &self.head[..4] == b"MM\0*")
    }

    fn is_gif(&self) -> bool {
        self.n >= 6 && (&self.head[..6] == b"GIF87a" || &self.head[..6] == b"GIF89a")
    }

    fn is_jxl(&self) -> bool {
        (self.n >= 12 && &self.head[..12] == b"\x00\x00\x00\x0cJXL \x0d\x0a\x87\x0a")
            || (self.n >= 2 && self.head[0] == 0xFF && self.head[1] == 0x0A)
    }
}

/// Bounded counterpart of the `embedded_exif_tags` / `embedded_xmp_packets` /
/// PNG-text extraction: mirrors their container branch order but reads only
/// the ranges each parser needs.
fn read_embedded(r: &mut RangeReader) -> EmbeddedMetadata {
    let magic = FileMagic::probe(r);
    if magic.is_png() {
        return read_png(r);
    }
    if magic.is_jpeg() {
        let (exif, xmp) = read_jpeg(r);
        return EmbeddedMetadata::from_parts(Vec::new(), exif, xmp);
    }
    if magic.is_webp() {
        let (exif, xmp) = read_webp(r);
        return EmbeddedMetadata::from_parts(Vec::new(), exif, xmp);
    }
    if magic.is_tiff() {
        let exif = parse_tiff_tags_file(r);
        // The XMP extractor has no TIFF branch: a TIFF that also looks like
        // BMFF/JXL/GIF falls through to those (or their scan) there.
        let xmp = if is_bmff_image_file(r) {
            read_bmff(r).1
        } else if magic.is_jxl() {
            read_jxl(r).1
        } else if magic.is_gif() {
            read_gif_xmp(r)
        } else {
            Vec::new()
        };
        return EmbeddedMetadata::from_parts(Vec::new(), exif, xmp);
    }
    if is_bmff_image_file(r) {
        let (exif_payloads, xmp) = read_bmff(r);
        return EmbeddedMetadata::from_parts(Vec::new(), first_exif_tags(exif_payloads), xmp);
    }
    if magic.is_jxl() {
        let (exif_payloads, xmp) = read_jxl(r);
        return EmbeddedMetadata::from_parts(Vec::new(), first_exif_tags(exif_payloads), xmp);
    }
    if magic.is_gif() {
        return EmbeddedMetadata::from_parts(Vec::new(), HashMap::new(), read_gif_xmp(r));
    }
    // No supported container: every extractor returns nothing for these.
    EmbeddedMetadata::default()
}

fn first_exif_tags(payloads: Vec<Vec<u8>>) -> HashMap<u16, String> {
    for payload in &payloads {
        let tags = parse_exif_item_payload(payload);
        if !tags.is_empty() {
            return tags;
        }
    }
    HashMap::new()
}

/// PNG: walk chunk headers, reading only text and eXIf payloads.
fn read_png(r: &mut RangeReader) -> EmbeddedMetadata {
    let mut png_texts: Vec<(String, String)> = Vec::new();
    let mut exif: Option<HashMap<u16, String>> = None;
    let len = r.len();
    let mut pos: u64 = 8;
    let mut steps = 0usize;
    while pos + 8 <= len {
        steps += 1;
        if steps > MAX_WALK_STEPS {
            break;
        }
        let Some(hdr) = r.read_array::<8>(pos) else { break };
        let chunk_len = u32::from_be_bytes([hdr[0], hdr[1], hdr[2], hdr[3]]) as u64;
        let ctype = [hdr[4], hdr[5], hdr[6], hdr[7]];
        let start = pos + 8;
        let end = start.saturating_add(chunk_len).min(len);
        let available = end - start;
        let is_text = &ctype == b"tEXt" || &ctype == b"zTXt" || &ctype == b"iTXt";
        if is_text {
            if let Some(data) = r.read(start, available, MAX_METADATA_SEGMENT) {
                png_text_chunk_value(&ctype, &data, &mut png_texts);
            }
        } else if &ctype == b"eXIf" && exif.is_none() {
            if let Some(data) = r.read(start, available, MAX_METADATA_SEGMENT) {
                if !data.is_empty() {
                    exif = Some(parse_tiff_tags(&data));
                }
            }
        }
        pos = end + 4; // skip CRC
        if &ctype == b"IEND" {
            break;
        }
    }
    let xmp_packets = png_xmp_from_texts(&png_texts);
    EmbeddedMetadata::from_parts(png_texts, exif.unwrap_or_default(), xmp_packets)
}

/// JPEG: marker walk, reading only APP1 payloads (EXIF + XMP).
fn read_jpeg(r: &mut RangeReader) -> (HashMap<u16, String>, Vec<Vec<u8>>) {
    const XMP_NS: &[u8] = b"http://ns.adobe.com/xap/1.0/\0";
    const EXT_NS: &[u8] = b"http://ns.adobe.com/xmp/extension/\0";
    let mut exif: Option<HashMap<u16, String>> = None;
    let mut main: Option<Vec<u8>> = None;
    let mut ext_segments: Vec<(String, u32, u32, Vec<u8>)> = Vec::new();
    let len = r.len();
    let mut i: u64 = 2;
    let mut steps = 0usize;
    while i + 4 <= len {
        steps += 1;
        if steps > MAX_WALK_STEPS {
            break;
        }
        let Some(hdr) = r.read_array::<4>(i) else { break };
        if hdr[0] != 0xFF {
            break;
        }
        let marker = hdr[1];
        if marker == 0xDA || marker == 0xD9 {
            break;
        }
        let seg_len = u16::from_be_bytes([hdr[2], hdr[3]]) as u64;
        if seg_len < 2 || i + 2 + seg_len > len {
            break;
        }
        if marker == 0xE1 {
            let payload_len = seg_len - 2;
            if let Some(payload) = r.read(i + 4, payload_len, MAX_METADATA_SEGMENT) {
                if exif.is_none() && payload.len() >= 6 && &payload[..6] == b"Exif\0\0" {
                    exif = Some(parse_tiff_tags(&payload[6..]));
                }
                if payload.len() >= XMP_NS.len() && &payload[..XMP_NS.len()] == XMP_NS {
                    if main.is_none() {
                        main = Some(payload[XMP_NS.len()..].to_vec());
                    }
                } else if payload.len() >= EXT_NS.len() + 40
                    && &payload[..EXT_NS.len()] == EXT_NS
                {
                    let rest = &payload[EXT_NS.len()..];
                    let guid = String::from_utf8_lossy(&rest[0..32]).to_lowercase();
                    let total = u32::from_be_bytes([rest[32], rest[33], rest[34], rest[35]]);
                    let offset = u32::from_be_bytes([rest[36], rest[37], rest[38], rest[39]]);
                    if guid.len() == 32 && total > 0 {
                        ext_segments.push((guid, total, offset, rest[40..].to_vec()));
                    }
                }
            }
        }
        i += 2 + seg_len;
    }
    let mut xmp: Vec<Vec<u8>> = Vec::new();
    if let Some(main_packet) = main {
        xmp.push(main_packet.clone());
        if !ext_segments.is_empty() {
            if let Some(want) = extended_xmp_guid(&main_packet) {
                let segs: Vec<&(String, u32, u32, Vec<u8>)> = ext_segments
                    .iter()
                    .filter(|(g, _, _, _)| g == &want)
                    .collect();
                if let Some(assembled) = assemble_extended_xmp(&segs) {
                    xmp.push(assembled);
                }
            }
        }
    }
    (exif.unwrap_or_default(), xmp)
}

/// WebP: RIFF chunk walk, reading only EXIF/XMP payloads.
fn read_webp(r: &mut RangeReader) -> (HashMap<u16, String>, Vec<Vec<u8>>) {
    let len = r.len();
    let mut pos: u64 = 12;
    let mut exif: Option<HashMap<u16, String>> = None;
    let mut xmp: Vec<Vec<u8>> = Vec::new();
    let mut steps = 0usize;
    while pos + 8 <= len {
        steps += 1;
        if steps > MAX_WALK_STEPS {
            break;
        }
        let Some(hdr) = r.read_array::<8>(pos) else { break };
        let fourcc = [hdr[0], hdr[1], hdr[2], hdr[3]];
        let size = u32::from_le_bytes([hdr[4], hdr[5], hdr[6], hdr[7]]) as u64;
        let start = pos + 8;
        let end = start.saturating_add(size).min(len);
        let available = end - start;
        if &fourcc == b"EXIF" {
            if exif.is_none() && available > 0 {
                if let Some(data) = r.read(start, available, MAX_METADATA_SEGMENT) {
                    exif = Some(parse_tiff_tags(&data));
                }
            }
        } else if &fourcc == b"XMP " && available > 0 {
            if let Some(data) = r.read(start, available, MAX_METADATA_SEGMENT) {
                xmp.push(data);
            }
        }
        pos = end + (size % 2);
    }
    (exif.unwrap_or_default(), xmp)
}

/// GIF: walk blocks, reading only the XMP application extension payload.
fn read_gif_xmp(r: &mut RangeReader) -> Vec<Vec<u8>> {
    let mut out: Vec<Vec<u8>> = Vec::new();
    let len = r.len();
    if len < 13 {
        return out;
    }
    let Some(head) = r.read_raw(0, 13, 13) else { return out };
    if &head[0..6] != b"GIF87a" && &head[0..6] != b"GIF89a" {
        return out;
    }
    let mut pos: u64 = 13; // header (6) + logical screen descriptor (7)
    let packed = head[10];
    if packed & 0x80 != 0 {
        let gct_size = 3u64 * (1u64 << ((packed & 0x07) + 1));
        pos = pos.saturating_add(gct_size);
    }
    let mut steps = 0usize;
    while pos < len {
        steps += 1;
        if steps > MAX_WALK_STEPS {
            break;
        }
        let Some(block) = r.read_byte(pos) else { break };
        match block {
            0x3B => break, // trailer
            0x21 => {
                let Some(label) = r.read_byte(pos + 1) else { break };
                pos += 2;
                if label == 0xFF {
                    let Some(bs) = r.read_byte(pos) else { break };
                    pos += 1;
                    let Some(app) = r.read_raw(pos, bs as u64, 255) else { break };
                    let is_xmp =
                        app.len() >= 11 && &app[0..8] == b"XMP Data" && &app[8..11] == b"XMP";
                    pos += bs as u64;
                    let data = read_gif_subblocks(r, &mut pos, is_xmp);
                    if is_xmp && !data.is_empty() {
                        out.push(data);
                    }
                } else if label == 0xF9 {
                    // Graphic Control: one sized block + terminator.
                    let Some(bs) = r.read_byte(pos) else { break };
                    pos += 1 + bs as u64;
                    if r.read_byte(pos) == Some(0) {
                        pos += 1;
                    }
                } else {
                    let _ = read_gif_subblocks(r, &mut pos, false);
                }
            }
            0x2C => {
                // Image separator + 9-byte descriptor.
                pos += 1;
                let Some(desc) = r.read_raw(pos, 9, 9) else { break };
                let local = desc[8];
                pos += 9;
                if local & 0x80 != 0 {
                    pos = pos.saturating_add(3 * (1u64 << ((local & 0x07) + 1)));
                }
                if pos >= len {
                    break;
                }
                pos += 1; // LZW minimum code size
                let _ = read_gif_subblocks(r, &mut pos, false);
            }
            _ => break,
        }
    }
    out
}

/// Walk GIF sub-blocks from `pos`, optionally collecting their bytes
/// (capped at `MAX_METADATA_SEGMENT`).
fn read_gif_subblocks(r: &mut RangeReader, pos: &mut u64, collect: bool) -> Vec<u8> {
    let mut out: Vec<u8> = Vec::new();
    let len = r.len();
    while *pos < len {
        let Some(size) = r.read_byte(*pos) else { break };
        *pos += 1;
        if size == 0 {
            break;
        }
        let size = size as u64;
        if *pos + size > len {
            break;
        }
        if collect {
            let room = MAX_METADATA_SEGMENT.saturating_sub(out.len());
            let want = size.min(room as u64);
            if want > 0 {
                if let Some(chunk) = r.read(*pos, want, MAX_METADATA_SEGMENT) {
                    out.extend_from_slice(&chunk);
                }
            }
        }
        *pos += size;
    }
    out
}

fn u16_at_file(r: &mut RangeReader, off: u64, le: bool) -> Option<u16> {
    let b = r.read_array::<2>(off)?;
    Some(if le {
        u16::from_le_bytes(b)
    } else {
        u16::from_be_bytes(b)
    })
}

fn u32_at_file(r: &mut RangeReader, off: u64, le: bool) -> Option<u32> {
    let b = r.read_array::<4>(off)?;
    Some(if le {
        u32::from_le_bytes(b)
    } else {
        u32::from_be_bytes(b)
    })
}

/// File-backed mirror of `parse_tiff_tags`'s `read_entry`: reads only the
/// value bytes the entry references.
fn read_tiff_entry_file(r: &mut RangeReader, e: u64, le: bool) -> Option<String> {
    let typ = u16_at_file(r, e + 2, le)?;
    let count = u32_at_file(r, e + 4, le)? as usize;
    let data_off = if count.checked_mul(2)? <= 8 && typ == 2 {
        e + 8
    } else {
        u32_at_file(r, e + 8, le)? as u64
    };
    match typ {
        2 | 1 | 7 => {
            let raw = r.read(data_off, count as u64, MAX_TIFF_VALUE)?;
            if typ == 2 {
                Some(
                    String::from_utf8_lossy(&raw)
                        .trim_end_matches('\0')
                        .trim()
                        .to_string(),
                )
            } else {
                Some(format!("bytes:{}", hex::encode(raw)))
            }
        }
        5 => {
            if count > MAX_TIFF_COMPONENTS {
                return None;
            }
            let mut parts = Vec::new();
            for i in 0..count {
                let no = data_off + (i as u64) * 8;
                let num = u32_at_file(r, no, le)?;
                let den = u32_at_file(r, no + 4, le)?;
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
        }
        3 => {
            if count > MAX_TIFF_COMPONENTS {
                return None;
            }
            let mut parts = Vec::new();
            for i in 0..count {
                parts.push(u16_at_file(r, data_off + (i as u64) * 2, le)?.to_string());
            }
            Some(parts.join(","))
        }
        4 => {
            if count > MAX_TIFF_COMPONENTS {
                return None;
            }
            let mut parts = Vec::new();
            for i in 0..count {
                parts.push(u32_at_file(r, data_off + (i as u64) * 4, le)?.to_string());
            }
            Some(parts.join(","))
        }
        _ => None,
    }
}

/// File-backed mirror of `parse_tiff_tags`: IFD headers and referenced
/// values only.
fn parse_tiff_tags_file(r: &mut RangeReader) -> HashMap<u16, String> {
    let mut out = HashMap::new();
    if r.len() < 8 {
        return out;
    }
    let Some(head) = r.read_array::<8>(0) else {
        return out;
    };
    let le = &head[0..2] == b"II";
    let Some(ifd0) = u32_at_file(r, 4, le).map(|v| v as u64) else {
        return out;
    };
    let mut ifds = vec![ifd0];
    let mut idx = 0;
    let mut visited: HashSet<u64> = HashSet::new();
    while idx < ifds.len() {
        let ifd_off = ifds[idx];
        idx += 1;
        // Cap total IFDs visited and break offset cycles (crafted EXIF
        // offsets can otherwise loop forever).
        if !visited.insert(ifd_off) {
            continue;
        }
        if visited.len() > 4 {
            break;
        }
        let Some(count) = u16_at_file(r, ifd_off, le).map(|v| v as usize) else {
            continue;
        };
        for n in 0..count {
            let e = ifd_off + 2 + (n as u64) * 12;
            let Some(tag) = u16_at_file(r, e, le) else { continue };
            if tag == 0x8769 {
                if let Some(exif_off) = u32_at_file(r, e + 8, le).map(|v| v as u64) {
                    ifds.push(exif_off);
                }
                continue;
            }
            if let Some(v) = read_tiff_entry_file(r, e, le) {
                out.entry(tag).or_insert(v);
            }
        }
    }
    out
}

#[derive(Clone, Copy)]
struct FileBox {
    typ: [u8; 4],
    start: u64,
    end: u64,
}

/// File-backed mirror of `bmff_boxes`: walks box headers, yielding payload
/// spans without reading the payloads.
fn walk_file_boxes(r: &mut RangeReader, mut pos: u64, end: u64) -> Vec<FileBox> {
    let mut out = Vec::new();
    let end = end.min(r.len());
    let mut steps = 0usize;
    while pos + 8 <= end {
        steps += 1;
        if steps > MAX_WALK_STEPS {
            break;
        }
        let Some(hdr) = r.read_array::<8>(pos) else { break };
        let size32 = u32::from_be_bytes([hdr[0], hdr[1], hdr[2], hdr[3]]);
        let typ = [hdr[4], hdr[5], hdr[6], hdr[7]];
        let (size, header) = match size32 {
            0 => (end - pos, 8u64),
            1 => {
                if pos.checked_add(16).map_or(true, |v| v > end) {
                    break;
                }
                let Some(b) = r.read_array::<8>(pos + 8) else { break };
                (u64::from_be_bytes(b), 16u64)
            }
            n => (n as u64, 8u64),
        };
        if size < header {
            break;
        }
        let Some(box_end) = pos.checked_add(size) else { break };
        if box_end > end {
            break;
        }
        out.push(FileBox {
            typ,
            start: pos + header,
            end: box_end,
        });
        pos = box_end;
    }
    out
}

/// End of the first box, mirroring `bmff_boxes`' validity rules.
fn first_box_end(r: &mut RangeReader) -> Option<u64> {
    let len = r.len();
    if len < 8 {
        return None;
    }
    let hdr = r.read_array::<8>(0)?;
    let size32 = u32::from_be_bytes([hdr[0], hdr[1], hdr[2], hdr[3]]);
    let (size, header) = match size32 {
        0 => (len, 8u64),
        1 => {
            if len < 16 {
                return None;
            }
            let b = r.read_array::<8>(8)?;
            (u64::from_be_bytes(b), 16u64)
        }
        n => (n as u64, 8u64),
    };
    if size < header || size > len {
        return None;
    }
    Some(size)
}

/// File-backed mirror of `is_bmff_image` (ftyp brands only; the brand list is
/// unchanged, so MP4 brands are still not treated as images).
fn is_bmff_image_file(r: &mut RangeReader) -> bool {
    let file_len = r.len();
    if file_len < 12 {
        return false;
    }
    let Some(hdr) = r.read_array::<8>(0) else {
        return false;
    };
    if &hdr[4..8] != b"ftyp" {
        return false;
    }
    const BRANDS: &[&[u8; 4]] = &[
        b"avif", b"avis", b"heic", b"heif", b"heix", b"hevc", b"heim", b"heis", b"hevm", b"mif1",
        b"mif2", b"msf1",
    ];
    // ftyp is tiny in practice; cap the brand scan so a crafted first box
    // cannot turn this into a multi-million-read loop.
    const MAX_FTYP_BRANDS: u64 = 1 << 20;
    let ftyp_end = first_box_end(r)
        .unwrap_or(file_len)
        .min(file_len)
        .min(8 + MAX_FTYP_BRANDS);
    let mut pos = 8u64;
    while pos + 4 <= ftyp_end {
        let Some(brand) = r.read_array::<4>(pos) else { break };
        if BRANDS.iter().any(|b| b.as_slice() == brand.as_slice()) {
            return true;
        }
        pos += 4;
    }
    false
}

/// File-backed mirror of `bmff_metadata_items`: descends into `meta`, reads
/// `iinf`/`iloc` tables, and reads only the item extents.
fn read_bmff(r: &mut RangeReader) -> (Vec<Vec<u8>>, Vec<Vec<u8>>) {
    let mut exif_payloads: Vec<Vec<u8>> = Vec::new();
    let mut xmp_packets: Vec<Vec<u8>> = Vec::new();
    let file_len = r.len();
    let top = walk_file_boxes(r, 0, file_len);
    let Some(meta) = top.iter().find(|b| &b.typ == b"meta") else {
        return (exif_payloads, xmp_packets);
    };
    if meta.start + 4 > meta.end {
        return (exif_payloads, xmp_packets);
    }
    let children = walk_file_boxes(r, meta.start + 4, meta.end);
    for child in &children {
        let size = child.end - child.start;
        if &child.typ == b"xml " || &child.typ == b"XMP " {
            if let Some(payload) = r.read(child.start, size, MAX_METADATA_SEGMENT) {
                if !payload.is_empty() {
                    xmp_packets.push(payload);
                }
            }
        } else if &child.typ == b"Exif" {
            if let Some(payload) = r.read(child.start, size, MAX_METADATA_SEGMENT) {
                exif_payloads.push(payload);
            }
        }
    }
    if !exif_payloads.is_empty() && !xmp_packets.is_empty() {
        return (exif_payloads, xmp_packets);
    }
    // iinf: item_id -> (item_type, content_type)
    let item_info = match children.iter().find(|b| &b.typ == b"iinf") {
        Some(iinf) => match r.read(iinf.start, iinf.end - iinf.start, MAX_METADATA_SEGMENT) {
            Some(payload) => parse_iinf_payload(&payload),
            None => HashMap::new(),
        },
        None => HashMap::new(),
    };
    // iloc: item_id -> extents (construction_method 0 = file offsets)
    if let Some(iloc) = children.iter().find(|b| &b.typ == b"iloc") {
        if let Some(payload) = r.read(iloc.start, iloc.end - iloc.start, MAX_METADATA_SEGMENT) {
            parse_iloc_payload(r, &payload, &item_info, &mut exif_payloads, &mut xmp_packets);
        }
    }
    // Old behaviour: no XMP from the box tables -> scan for it.
    if xmp_packets.is_empty() {
        xmp_packets = scan_xmp_packets_file(r);
    }
    (exif_payloads, xmp_packets)
}

/// Mirror of the `iinf`/`infe` parsing in `bmff_metadata_items`.
fn parse_iinf_payload(payload: &[u8]) -> HashMap<u32, (String, String)> {
    let mut item_info: HashMap<u32, (String, String)> = HashMap::new();
    let mut pos = 4usize; // version/flags
    let version = payload.first().copied().unwrap_or(0);
    if version == 0 {
        pos += 2;
    } else {
        pos += 4;
    }
    if pos <= payload.len() {
        for infe in bmff_boxes(payload, pos, payload.len()) {
            let p = &payload[infe.start..infe.end];
            if p.is_empty() {
                continue;
            }
            let iver = p[0];
            let mut cur = 4usize; // version/flags
            let item_id = if iver >= 3 {
                let Some(id) = read_be_uint(p, &mut cur, 4) else {
                    continue;
                };
                id as u32
            } else {
                let Some(id) = read_be_uint(p, &mut cur, 2) else {
                    continue;
                };
                id as u32
            };
            let Some(_) = read_be_uint(p, &mut cur, 2) else {
                continue;
            }; // protection index
            if cur + 4 > p.len() {
                continue;
            }
            let item_type = String::from_utf8_lossy(&p[cur..cur + 4]).into_owned();
            cur += 4;
            let _item_name = read_cstring(p, &mut cur);
            let mut content_type = String::new();
            if item_type == "mime" && cur < p.len() {
                content_type = read_cstring(p, &mut cur);
            }
            item_info.insert(item_id, (item_type, content_type));
        }
    }
    item_info
}

/// Mirror of the `iloc` parsing in `bmff_metadata_items`, reading item
/// extents from the file instead of a whole-file buffer.
fn parse_iloc_payload(
    r: &mut RangeReader,
    p: &[u8],
    item_info: &HashMap<u32, (String, String)>,
    exif_payloads: &mut Vec<Vec<u8>>,
    xmp_packets: &mut Vec<Vec<u8>>,
) {
    if p.len() < 6 {
        return;
    }
    let version = p[0];
    let offset_size = (p[4] >> 4) as usize;
    let length_size = (p[4] & 0x0F) as usize;
    let base_offset_size = (p[5] >> 4) as usize;
    let index_size = if version == 1 || version == 2 {
        (p[5] & 0x0F) as usize
    } else {
        0
    };
    let mut cur = 6usize;
    let item_count = if version < 2 {
        read_be_uint(p, &mut cur, 2)
    } else {
        read_be_uint(p, &mut cur, 4)
    };
    let Some(count) = item_count else { return };
    for _ in 0..count.min(10_000) {
        let item_id = if version < 2 {
            read_be_uint(p, &mut cur, 2)
        } else {
            read_be_uint(p, &mut cur, 4)
        };
        let Some(item_id) = item_id else { break };
        let construction_method = if version == 1 || version == 2 {
            match read_be_uint(p, &mut cur, 2) {
                Some(v) => v,
                None => break,
            }
        } else {
            0
        };
        if read_be_uint(p, &mut cur, 2).is_none() {
            break;
        } // data_reference_index
        let base_offset = match read_be_uint(p, &mut cur, base_offset_size) {
            Some(v) => v,
            None => break,
        };
        let extent_count = match read_be_uint(p, &mut cur, 2) {
            Some(v) => v,
            None => break,
        };
        let mut payload: Vec<u8> = Vec::new();
        let mut ok = true;
        for _ in 0..extent_count.min(10_000) {
            if index_size > 0 && read_be_uint(p, &mut cur, index_size).is_none() {
                ok = false;
                break;
            }
            let off = match read_be_uint(p, &mut cur, offset_size) {
                Some(v) => v,
                None => {
                    ok = false;
                    break;
                }
            };
            let len = match read_be_uint(p, &mut cur, length_size) {
                Some(v) => v,
                None => {
                    ok = false;
                    break;
                }
            };
            if construction_method == 0 {
                let start = base_offset.saturating_add(off);
                let end = start.saturating_add(len);
                if end > r.len() {
                    ok = false;
                    break;
                }
                let room = MAX_METADATA_SEGMENT.saturating_sub(payload.len()) as u64;
                if len > room {
                    ok = false;
                    break;
                }
                match r.read(start, len, MAX_METADATA_SEGMENT) {
                    Some(chunk) => payload.extend_from_slice(&chunk),
                    None => {
                        ok = false;
                        break;
                    }
                }
            }
        }
        if !ok || payload.is_empty() || construction_method != 0 {
            continue;
        }
        if let Some((item_type, content_type)) = item_info.get(&(item_id as u32)) {
            if item_type == "Exif" {
                exif_payloads.push(payload);
            } else if item_type == "mime"
                && (content_type.contains("rdf")
                    || content_type.contains("xml")
                    || content_type.contains("xmp"))
            {
                xmp_packets.push(payload);
            }
        }
    }
}

/// File-backed mirror of `jxl_metadata_items`: top-level box walk only.
fn read_jxl(r: &mut RangeReader) -> (Vec<Vec<u8>>, Vec<Vec<u8>>) {
    let mut exif_payloads: Vec<Vec<u8>> = Vec::new();
    let mut xmp_packets: Vec<Vec<u8>> = Vec::new();
    let file_len = r.len();
    for b in walk_file_boxes(r, 0, file_len) {
        let size = b.end - b.start;
        if &b.typ == b"xml " {
            if let Some(payload) = r.read(b.start, size, MAX_METADATA_SEGMENT) {
                if !payload.is_empty() {
                    xmp_packets.push(payload);
                }
            }
        } else if &b.typ == b"Exif" {
            if let Some(payload) = r.read(b.start, size, MAX_METADATA_SEGMENT) {
                exif_payloads.push(payload);
            }
        }
    }
    if xmp_packets.is_empty() {
        xmp_packets = scan_xmp_packets_file(r);
    }
    (exif_payloads, xmp_packets)
}

/// Streaming `find_subslice` over the file, with a bounded window.
fn find_in_file(r: &mut RangeReader, needle: &[u8], from: u64) -> Option<u64> {
    if needle.is_empty() || from > r.len() {
        return None;
    }
    let len = r.len();
    let keep = needle.len().saturating_sub(1);
    let mut window: Vec<u8> = Vec::new();
    let mut base = from;
    let mut pos = from;
    loop {
        while window.len() < needle.len() && pos < len {
            let want = ((len - pos).min(SCAN_CHUNK as u64)) as usize;
            let Some(chunk) = r.read_raw(pos, want as u64, SCAN_CHUNK) else {
                return None;
            };
            if chunk.is_empty() {
                break;
            }
            pos += want as u64;
            window.extend_from_slice(&chunk);
        }
        if window.len() >= needle.len() {
            if let Some(i) = find_subslice(&window, needle, 0) {
                return Some(base + i as u64);
            }
            if pos >= len {
                return None;
            }
            let drop = window.len() - keep;
            window.drain(..drop);
            base += drop as u64;
        } else if pos >= len {
            return None;
        }
    }
}

/// Streaming `scan_xmp_packets`: same marker order and dedupe, bounded
/// memory (packets above `MAX_XMP_PACKET` are skipped).
fn scan_xmp_packets_file(r: &mut RangeReader) -> Vec<Vec<u8>> {
    let mut out: Vec<Vec<u8>> = Vec::new();
    for (open, close) in [
        (&b"<x:xmpmeta"[..], &b"</x:xmpmeta>"[..]),
        (&b"<rdf:RDF"[..], &b"</rdf:RDF>"[..]),
    ] {
        let mut from: u64 = 0;
        while out.len() < 4 {
            let Some(start) = find_in_file(r, open, from) else { break };
            let Some(close_at) = find_in_file(r, close, start) else { break };
            let end = close_at + close.len() as u64;
            let plen = end.saturating_sub(start);
            if plen <= MAX_XMP_PACKET as u64 {
                if let Some(packet) = r.read_raw(start, plen, MAX_XMP_PACKET) {
                    if !packet.is_empty() && !out.contains(&packet) {
                        out.push(packet);
                    }
                }
            }
            from = end;
        }
    }
    out
}

pub(crate) async fn extract_media_metadata(path: &Path) -> Value {
    extract_media_metadata_with(path, None).await
}

/// `extract_media_metadata` with an optional already-parsed embedded-metadata
/// snapshot, so a caller that also parses sidecars/dates does not re-read the
/// file.
pub(crate) async fn extract_media_metadata_with(
    path: &Path,
    embedded: Option<EmbeddedMetadata>,
) -> Value {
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
    // One read of the file covers PNG text chunks, EXIF tags and embedded XMP
    // for the rest of this function (and can be shared by the caller).
    let embedded = match embedded {
        Some(e) => e,
        None => {
            let p = path.to_path_buf();
            tokio::task::spawn_blocking(move || EmbeddedMetadata::read(&p))
                .await
                .unwrap_or_default()
        }
    };
    let mut container_parameters: Option<Value> = None;
    let mut raw_prompt_graph: Option<Value> = None;
    let mut raw_text_prompt: Option<String> = None;
    for (k, v) in embedded.png_texts() {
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
    let exif = embedded.exif_tags();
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
    for packet in embedded.xmp_packets() {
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

/// Target (extension, mime, encoder format) for a stripped-cache file.
///
/// The `image` crate has no AVIF encoder (decode only, Linux
/// `avif-native`), and no JPEG XL / HEIC / TIFF encoder is enabled
/// either, so those sources are transcoded to WebP for the stripped
/// cache: cached bytes, cache extension, and served MIME then all say
/// WebP instead of the old behaviour (PNG bytes in a `.avif` file
/// served as `image/avif`). Formats the crate can encode
/// (jpeg/png/gif/webp/bmp) keep their original extension and format.
fn stripped_cache_target(
    mime: &str,
    effective: &Path,
) -> (String, &'static str, image::ImageFormat) {
    let orig_ext = effective
        .extension()
        .map(|e| format!(".{}", e.to_string_lossy().to_lowercase()))
        .unwrap_or_default();
    match mime {
        "image/jpeg" => (
            if orig_ext.is_empty() {
                ".jpg".to_string()
            } else {
                orig_ext
            },
            "image/jpeg",
            image::ImageFormat::Jpeg,
        ),
        "image/png" => (
            if orig_ext.is_empty() {
                ".png".to_string()
            } else {
                orig_ext
            },
            "image/png",
            image::ImageFormat::Png,
        ),
        "image/gif" => (
            if orig_ext.is_empty() {
                ".gif".to_string()
            } else {
                orig_ext
            },
            "image/gif",
            image::ImageFormat::Gif,
        ),
        "image/webp" => (
            if orig_ext.is_empty() {
                ".webp".to_string()
            } else {
                orig_ext
            },
            "image/webp",
            image::ImageFormat::WebP,
        ),
        "image/bmp" => (
            if orig_ext.is_empty() {
                ".bmp".to_string()
            } else {
                orig_ext
            },
            "image/bmp",
            image::ImageFormat::Bmp,
        ),
        _ => (".webp".to_string(), "image/webp", image::ImageFormat::WebP),
    }
}

fn stripped_cache_path(base: &Path, hash: &str, effective: &Path, mime: &str) -> PathBuf {
    let (ext, _, _) = stripped_cache_target(mime, effective);
    base.join("media/cache/stripped")
        .join(format!("{}{}", hash, ext))
}

/// True when the file's magic bytes match the target mime of the cache
/// file at `path` (derived from its extension). Guards against serving
/// stale/legacy cache files whose bytes are not what the extension and
/// served MIME claim (e.g. pre-fix PNG bytes in a `.avif` cache file).
fn cache_file_matches_target(path: &Path, target_mime: &str) -> bool {
    use std::io::Read as _;
    let Ok(mut f) = std::fs::File::open(path) else {
        return false;
    };
    let mut head = [0u8; 12];
    let Ok(n) = f.read(&mut head) else {
        return false;
    };
    let head = &head[..n];
    match target_mime {
        "image/webp" => head.len() >= 12 && &head[0..4] == b"RIFF" && &head[8..12] == b"WEBP",
        "image/png" => head.starts_with(b"\x89PNG\r\n\x1a\n"),
        "image/jpeg" => head.len() >= 3 && head[0] == 0xFF && head[1] == 0xD8 && head[2] == 0xFF,
        "image/gif" => head.starts_with(b"GIF8"),
        "image/bmp" => head.starts_with(b"BM"),
        _ => false,
    }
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
                // Never migrate bytes whose format does not match the
                // new cache path (pre-fix AVIF caches hold PNG bytes);
                // drop the stale legacy file so a fresh stripped cache
                // is generated at the correct target instead.
                let target_mime = mime_for_path(cache_path);
                if !cache_file_matches_target(&p, &target_mime) {
                    let _ = std::fs::remove_file(&p);
                    continue;
                }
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
    let cache_path = stripped_cache_path(base, &hash, &effective, &mime);
    let (_, target_mime, _) = stripped_cache_target(&mime, &effective);
    if cache_path.is_file() && cache_file_matches_target(&cache_path, target_mime) {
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
    let cache_path = stripped_cache_path(base, &hash, &effective, &mime);
    let (target_ext, target_mime, format) = stripped_cache_target(&mime, &effective);
    if cache_path.is_file() {
        if cache_file_matches_target(&cache_path, target_mime) {
            let _ = filetime_touch(&cache_path);
            return Some(cache_path);
        }
        // Stale/mismatched bytes at the target path: regenerate.
        let _ = std::fs::remove_file(&cache_path);
    }
    if migrate_legacy_cache(base, media, &effective, &cache_path) {
        let _ = filetime_touch(&cache_path);
        return Some(cache_path);
    }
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
                // Cap frame count and cumulative pixels so a crafted GIF
                // cannot force unbounded allocation; over-cap fails cache
                // creation and the caller falls back to the original file.
                let mut frames: Vec<image::Frame> = Vec::new();
                let mut total_pixels: u64 = 0;
                for next in decoder.into_frames() {
                    let frame = next.ok()?;
                    total_pixels = total_pixels.checked_add(
                        (frame.buffer().width() as u64) * (frame.buffer().height() as u64),
                    )?;
                    if frames.len() >= 600 || total_pixels > 256_000_000 {
                        return None;
                    }
                    frames.push(frame);
                }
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
    // Drop a stale pre-fix cache file under the source extension (e.g.
    // PNG bytes in `<hash>.avif`) when the target format differs.
    if let Some(orig) = effective.extension() {
        let orig_ext = format!(".{}", orig.to_string_lossy().to_lowercase());
        if orig_ext != target_ext {
            let stale = base
                .join("media/cache/stripped")
                .join(format!("{}{}", hash, orig_ext));
            if stale != cache_path {
                let _ = std::fs::remove_file(stale);
            }
        }
    }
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

#[derive(Debug, PartialEq, Eq)]
enum ByteRangeSpec {
    /// Header syntactically invalid or not a bytes range: ignore it (full 200).
    Ignore,
    /// Syntactically valid but no satisfiable range: 416.
    Unsatisfiable,
    /// Inclusive `(start, end)` byte range.
    Range(u64, u64),
}

fn parse_byte_range(spec: &str, len: u64) -> ByteRangeSpec {
    let spec = spec.trim();
    let Some(rest) = spec.strip_prefix("bytes=") else {
        return ByteRangeSpec::Ignore;
    };
    let Some(first) = rest.split(',').next() else {
        return ByteRangeSpec::Ignore;
    };
    let Some((s, e)) = first.split_once('-') else {
        return ByteRangeSpec::Ignore;
    };
    let s = s.trim();
    let e = e.trim();
    if s.is_empty() {
        let Ok(suffix) = e.parse::<u64>() else {
            return ByteRangeSpec::Ignore;
        };
        if suffix == 0 || len == 0 {
            return ByteRangeSpec::Unsatisfiable;
        }
        let start = len.saturating_sub(suffix);
        return ByteRangeSpec::Range(start, len - 1);
    }
    let Ok(start) = s.parse::<u64>() else {
        return ByteRangeSpec::Ignore;
    };
    let end = if e.is_empty() {
        len.saturating_sub(1)
    } else {
        match e.parse::<u64>() {
            Ok(v) => v,
            Err(_) => return ByteRangeSpec::Ignore,
        }
    };
    if len == 0 || start >= len || end < start {
        return ByteRangeSpec::Unsatisfiable;
    }
    ByteRangeSpec::Range(start, end.min(len - 1))
}

struct RangeStream {
    file: tokio::fs::File,
    remaining: u64,
    done: bool,
}

impl futures_core::Stream for RangeStream {
    type Item = Result<axum::body::Bytes, std::io::Error>;

    fn poll_next(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Option<Self::Item>> {
        use std::task::Poll;
        use tokio::io::AsyncRead as _;
        let this = self.get_mut();
        if this.done || this.remaining == 0 {
            this.done = true;
            return Poll::Ready(None);
        }
        let to_read = this.remaining.min(64 * 1024) as usize;
        let mut buf = vec![0u8; to_read];
        let mut read_buf = tokio::io::ReadBuf::new(&mut buf);
        match std::pin::Pin::new(&mut this.file).poll_read(cx, &mut read_buf) {
            Poll::Ready(Ok(())) => {
                let filled = read_buf.filled().len();
                if filled == 0 {
                    this.done = true;
                    Poll::Ready(None)
                } else {
                    this.remaining -= filled as u64;
                    buf.truncate(filled);
                    Poll::Ready(Some(Ok(axum::body::Bytes::from(buf))))
                }
            }
            Poll::Ready(Err(e)) => {
                this.done = true;
                Poll::Ready(Some(Err(e)))
            }
            Poll::Pending => Poll::Pending,
        }
    }
}

async fn serve_range_impl(
    path: &Path,
    mime: &str,
    chunked: bool,
    headers: &HeaderMap,
    cache: bool,
    download_name: Option<&str>,
) -> Response {
    use std::io::Seek as _;
    let len = std::fs::metadata(path).map(|m| m.len()).unwrap_or(0);
    let add_common = |resp: &mut Response| {
        if cache {
            resp.headers_mut().insert(
                header::CACHE_CONTROL,
                "public, max-age=31536000, immutable".parse().unwrap(),
            );
        }
        if let Some(name) = download_name {
            let disp = format!(
                "attachment; filename=\"{}\"",
                name.replace(['"', '\\', '\r', '\n'], "")
            );
            if let Ok(v) = disp.parse() {
                resp.headers_mut()
                    .insert(header::CONTENT_DISPOSITION, v);
            }
        }
        resp.headers_mut()
            .insert(header::ACCEPT_RANGES, "bytes".parse().unwrap());
    };
    let mime_header = || {
        mime.parse()
            .unwrap_or_else(|_| "application/octet-stream".parse().unwrap())
    };
    let range_hdr = headers
        .get(header::RANGE)
        .and_then(|v| v.to_str().ok())
        .map(|s| s.to_string());
    let mut parsed = range_hdr.as_deref().map(|r| parse_byte_range(r, len));
    if matches!(parsed, Some(ByteRangeSpec::Unsatisfiable)) {
        let mut resp = axum::response::Response::new(axum::body::Body::empty());
        *resp.status_mut() = StatusCode::RANGE_NOT_SATISFIABLE;
        add_common(&mut resp);
        resp.headers_mut()
            .insert(header::CONTENT_TYPE, mime_header());
        resp.headers_mut().insert(
            header::CONTENT_RANGE,
            format!("bytes */{}", len).parse().unwrap(),
        );
        resp.headers_mut()
            .insert(header::CONTENT_LENGTH, "0".parse().unwrap());
        return resp;
    }
    let mut range = match parsed.take() {
        Some(ByteRangeSpec::Range(s, e)) => Some((s, e)),
        _ => None,
    };
    if range.is_none() && chunked && mime.starts_with("video/") && len > 0 {
        range = Some((0, (2 * 1024 * 1024u64).min(len) - 1));
    }
    if let Some((start, mut end)) = range {
        if chunked && end.saturating_sub(start) >= 25 * 1024 * 1024 {
            end = start + 25 * 1024 * 1024 - 1;
        }
        let want = end.saturating_sub(start).saturating_add(1);
        let mut file = match std::fs::File::open(path) {
            Ok(f) => f,
            Err(_) => return err(StatusCode::NOT_FOUND, "File not found"),
        };
        if file.seek(std::io::SeekFrom::Start(start)).is_err() {
            return err(StatusCode::NOT_FOUND, "File not found");
        }
        let stream = RangeStream {
            file: tokio::fs::File::from_std(file),
            remaining: want,
            done: false,
        };
        let mut resp = axum::response::Response::new(axum::body::Body::from_stream(stream));
        *resp.status_mut() = StatusCode::PARTIAL_CONTENT;
        add_common(&mut resp);
        resp.headers_mut()
            .insert(header::CONTENT_TYPE, mime_header());
        resp.headers_mut().insert(
            header::CONTENT_RANGE,
            format!("bytes {}-{}/{}", start, end, len).parse().unwrap(),
        );
        resp.headers_mut()
            .insert(header::CONTENT_LENGTH, want.to_string().parse().unwrap());
        return resp;
    }
    let streamed = serve_path_stream(path, mime);
    let (parts, body) = streamed.into_parts();
    let mut resp = axum::response::Response::from_parts(parts, body);
    add_common(&mut resp);
    resp.headers_mut()
        .insert(header::CONTENT_LENGTH, len.to_string().parse().unwrap());
    resp
}

async fn serve_with_range(path: &Path, mime: &str, chunked: bool, headers: &HeaderMap) -> Response {
    serve_range_impl(path, mime, chunked, headers, true, None).await
}

/// Media endpoint range/chunked serving: same RFC range semantics as shared
/// files but without cache-immutable headers (guarded by read access).
pub(crate) async fn serve_media_range(
    path: &Path,
    mime: &str,
    chunked: bool,
    headers: &HeaderMap,
) -> Response {
    serve_range_impl(path, mime, chunked, headers, false, None).await
}

/// Streaming download (supports Range) with `Content-Disposition: attachment`
/// so large originals are not loaded into RAM with `fs::read`.
pub(crate) async fn serve_media_download(
    path: &Path,
    mime: &str,
    headers: &HeaderMap,
    filename: &str,
) -> Response {
    serve_range_impl(path, mime, false, headers, false, Some(filename)).await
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
    // Metadata extraction is independent per item; run it with bounded
    // concurrency instead of awaiting each file one at a time.
    let mut metadata_by_id: HashMap<i32, Value> = HashMap::new();
    if include_metadata {
        let paths: Vec<(i32, PathBuf)> = ids
            .iter()
            .filter_map(|mid| {
                let (_, _, _, rel_path) = media_map.get(mid)?;
                let rp = rel_path.as_ref()?;
                let p = base.join(rel_slashes(rp));
                p.is_file().then_some((*mid, p))
            })
            .collect();
        let sem = Arc::new(tokio::sync::Semaphore::new(4));
        let mut set = tokio::task::JoinSet::new();
        for (mid, p) in paths {
            let sem = sem.clone();
            set.spawn(async move {
                let _permit = sem.acquire_owned().await.ok();
                (mid, extract_media_metadata(&p).await)
            });
        }
        while let Some(res) = set.join_next().await {
            if let Ok((mid, meta)) = res {
                metadata_by_id.insert(mid, meta);
            }
        }
    }
    let mut out = Vec::new();
    for mid in ids {
        let Some((filename, file_type, rating, _rel_path)) = media_map.get(mid) else {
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
            item["metadata"] = metadata_by_id.remove(mid).unwrap_or(Value::Null);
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
    if !params.contains_key("ids") {
        return err(StatusCode::UNPROCESSABLE_ENTITY, "ids is required");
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
    if payload.get("ids").is_none() {
        return err(StatusCode::UNPROCESSABLE_ENTITY, "ids is required");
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
    let mut items = serde_json::Map::new();
    if !ids.is_empty() {
        let rows: Vec<(i32, Option<String>)> =
            sqlx::query_as("SELECT id, path FROM blombooru_media WHERE id = ANY($1)")
                .bind(&ids)
                .fetch_all(&pool)
                .await
                .unwrap_or_default();
        let paths: Vec<(i32, PathBuf)> = rows
            .iter()
            .filter_map(|(mid, rel)| {
                let p = base.join(rel_slashes(rel.as_deref()?));
                p.is_file().then_some((*mid, p))
            })
            .collect();
        let sem = Arc::new(tokio::sync::Semaphore::new(4));
        let mut set = tokio::task::JoinSet::new();
        for (mid, p) in paths {
            let sem = sem.clone();
            set.spawn(async move {
                let _permit = sem.acquire_owned().await.ok();
                (mid, extract_media_metadata(&p).await)
            });
        }
        let mut found: HashMap<i32, Value> = HashMap::new();
        while let Some(res) = set.join_next().await {
            if let Ok((mid, meta)) = res {
                if !meta.as_object().map(|o| o.is_empty()).unwrap_or(true) {
                    found.insert(mid, meta);
                }
            }
        }
        for (mid, _) in rows {
            if let Some(meta) = found.remove(&mid) {
                items.insert(mid.to_string(), meta);
            }
        }
    }
    Json(json!({"items": Value::Object(items)})).into_response()
}

/// Sibling `.json`/`.xmp` files the metadata parsers can actually match
/// (exact `<name>.<ext>` and stem `<stem>.<ext>` forms), read once. Names are
/// compared lowercased like the previous full-directory scan.
fn read_candidate_sidecars(media_path: &Path) -> Vec<(String, Vec<u8>)> {
    let (Some(name), Some(stem)) = (media_path.file_name(), media_path.file_stem()) else {
        return Vec::new();
    };
    let name = name.to_string_lossy().to_lowercase();
    let stem = stem.to_string_lossy().to_lowercase();
    let mut wanted: HashSet<String> = HashSet::new();
    for ext in ["json", "xmp"] {
        wanted.insert(format!("{}.{}", name, ext));
        wanted.insert(format!("{}.{}", stem, ext));
    }
    let Some(parent) = media_path.parent() else {
        return Vec::new();
    };
    let mut found: Vec<(String, PathBuf)> = Vec::new();
    if let Ok(entries) = std::fs::read_dir(parent) {
        for entry in entries.flatten() {
            let p = entry.path();
            if !p.is_file() {
                continue;
            }
            let fname = p
                .file_name()
                .map(|s| s.to_string_lossy().into_owned())
                .unwrap_or_default();
            if wanted.contains(&fname.to_lowercase()) {
                found.push((fname, p));
            }
        }
    }
    found.sort_by(|a, b| a.0.cmp(&b.0));
    found
        .into_iter()
        .filter_map(|(name, p)| std::fs::read(&p).ok().map(|b| (name, b)))
        .collect()
}

async fn scan_date_one(
    state: Arc<AppState>,
    pool: PgPool,
    base: PathBuf,
    proxy_url: Option<String>,
    mid: i32,
    rel_path: String,
    source: Option<String>,
) -> (i32, Value) {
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
                if let Ok(post) = fetch_booru_post(&pool, proxy_url.as_deref(), &url, kind).await {
                    booru_date = post.uploaded_at;
                }
            }
        }
    }
    // Automatic picks (upstream `resolve_custom_date` booru/sidecar
    // steps) use bounded candidate parsing, not the explicit parser.
    // Booru has the highest precedence: stop before touching the file.
    if let Some(dt) = booru_date
        .as_deref()
        .and_then(crate::uploads::parse_candidate_ts)
    {
        return (mid, json!({"custom_date": iso_of(&dt), "origin": "booru"}));
    }
    let Some(vp) = valid_path else {
        return (mid, json!({"custom_date": Value::Null, "origin": Value::Null}));
    };
    // Sidecar date via the configured metadata parser suite. Directory
    // enumeration + reads + parsing are blocking work.
    let (enabled, priority, field_map) = {
        let s = state.settings.read().await;
        s.metadata_parser_settings()
    };
    let (parsed, embedded_cell) = tokio::task::spawn_blocking({
        let vp = vp.clone();
        move || {
            let siblings = read_candidate_sidecars(&vp);
            let embedded_cell = std::cell::OnceCell::new();
            let parsed = crate::sidecar_parsers::parse_sidecars_with_config_cell(
                &vp,
                &siblings,
                &enabled,
                &priority,
                &field_map,
                &embedded_cell,
            );
            (parsed, embedded_cell)
        }
    })
    .await
    .unwrap_or_default();
    if let Some(dt) = parsed
        .date
        .as_deref()
        .and_then(crate::uploads::parse_candidate_ts)
    {
        return (mid, json!({"custom_date": iso_of(&dt), "origin": "sidecar"}));
    }
    let embedded = extract_embedded_date_with(&vp, embedded_cell.into_inner()).await;
    let value = match embedded {
        Some(dt) => json!({"custom_date": iso_of(&dt), "origin": "exif"}),
        None => json!({"custom_date": Value::Null, "origin": Value::Null}),
    };
    (mid, value)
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
    if ids.is_empty() {
        return Json(json!({"items": {}})).into_response();
    }
    let rows: Vec<(i32, String, Option<String>)> =
        sqlx::query_as("SELECT id, path, source FROM blombooru_media WHERE id = ANY($1)")
            .bind(&ids)
            .fetch_all(&pool)
            .await
            .unwrap_or_default();
    let proxy_url = state.settings.read().await.booru_proxy_url();
    let sem = Arc::new(tokio::sync::Semaphore::new(4));
    let mut set = tokio::task::JoinSet::new();
    for (mid, rel_path, source) in rows {
        let sem = sem.clone();
        let state = state.clone();
        let pool = pool.clone();
        let base = base.clone();
        let proxy_url = proxy_url.clone();
        set.spawn(async move {
            let _permit = sem.acquire_owned().await.ok();
            scan_date_one(state, pool, base, proxy_url, mid, rel_path, source).await
        });
    }
    let mut results: Vec<(i32, Value)> = Vec::new();
    while let Some(res) = set.join_next().await {
        if let Ok(r) = res {
            results.push(r);
        }
    }
    results.sort_by_key(|(mid, _)| *mid);
    let mut items = serde_json::Map::new();
    for (mid, v) in results {
        items.insert(mid.to_string(), v);
    }
    Json(json!({"items": Value::Object(items)})).into_response()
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

    // Resolve aliases + create missing tags using the cached tag catalog.
    let catalog = crate::uploads::tag_catalog(&pool).await;
    let mut by_name: HashMap<String, i32> = catalog
        .rows
        .iter()
        .map(|(id, name, _, _)| (name.trim().to_lowercase(), *id))
        .collect();
    let alias_map: HashMap<String, i32> = catalog.alias_map.clone();
    let tag_rating_by_id: HashMap<i32, Option<String>> = catalog
        .rows
        .iter()
        .map(|(id, _, _, rating)| (*id, rating.clone()))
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
    let implications: Vec<(Vec<i32>, Vec<String>, Vec<i32>)> = catalog
        .rules
        .iter()
        .map(|r| {
            (
                r.target_ids.clone(),
                r.patterns.clone(),
                r.implied_ids.clone(),
            )
        })
        .collect();
    let name_by_id: HashMap<i32, String> = by_name.iter().map(|(n, id)| (*id, n.clone())).collect();
    let mut current_ratings: HashMap<i32, String> = sqlx::query_as::<_, (i32, String)>(
        "SELECT id, COALESCE(rating::text, 'safe') FROM blombooru_media WHERE id = ANY($1)",
    )
    .bind(&requested_ids)
    .fetch_all(&pool)
    .await
    .unwrap_or_default()
    .into_iter()
    .collect();
    let old_link_rows: Vec<(i32, i32, bool, Option<Value>)> = sqlx::query_as(
        "SELECT media_id, tag_id, implied, implied_by FROM blombooru_media_tags WHERE media_id = ANY($1)",
    )
    .bind(&requested_ids)
    .fetch_all(&pool)
    .await
    .unwrap_or_default();
    let mut old_links_by_media: HashMap<i32, Vec<(i32, bool, Option<Value>)>> = HashMap::new();
    for (mid, tid, imp, by) in old_link_rows {
        old_links_by_media.entry(mid).or_default().push((tid, imp, by));
    }
    let mut affected: HashSet<i32> = HashSet::new();
    let mut final_links: Vec<(i32, i32, bool, Value)> = Vec::new();
    let mut bumped_ratings: Vec<(i32, String)> = Vec::new();

    for item in &items {
        let Some(media_id) = item.get("id").and_then(Value::as_i64).map(|v| v as i32) else {
            continue;
        };
        let old_links = old_links_by_media.remove(&media_id).unwrap_or_default();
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
            let ratings: Vec<Option<String>> = added_tags
                .iter()
                .map(|tid| tag_rating_by_id.get(tid).cloned().flatten())
                .collect();
            let cur_s = current_ratings
                .get(&media_id)
                .cloned()
                .unwrap_or_else(|| "safe".into());
            let bumped = escalate(&cur_s, &ratings);
            if bumped != cur_s {
                current_ratings.insert(media_id, bumped.clone());
                bumped_ratings.push((media_id, bumped));
            }
        }

        for tid in &direct {
            let (imp, by) = match implied_map.get(tid) {
                Some(groups) => (true, json!(groups)),
                None => (false, Value::Null),
            };
            final_links.push((media_id, *tid, imp, by));
            affected.insert(*tid);
        }
    }

    // Apply all tag links + rating bumps in a few set-based statements
    // instead of several per-item/per-tag roundtrips.
    let mut tx = match pool.begin().await {
        Ok(t) => t,
        Err(_) => {
            return err(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Failed to update media tags",
            )
        }
    };
    if sqlx::query("DELETE FROM blombooru_media_tags WHERE media_id = ANY($1)")
        .bind(&requested_ids)
        .execute(&mut *tx)
        .await
        .is_err()
    {
        return err(StatusCode::INTERNAL_SERVER_ERROR, "Failed to update media tags");
    }
    if !final_links.is_empty() {
        let mids: Vec<i32> = final_links.iter().map(|(m, _, _, _)| *m).collect();
        let tids: Vec<i32> = final_links.iter().map(|(_, t, _, _)| *t).collect();
        let imps: Vec<bool> = final_links.iter().map(|(_, _, imp, _)| *imp).collect();
        let bys: Vec<Option<String>> = final_links
            .iter()
            .map(|(_, _, _, by)| {
                if by.is_null() {
                    None
                } else {
                    Some(by.to_string())
                }
            })
            .collect();
        if sqlx::query(
            "INSERT INTO blombooru_media_tags (media_id, tag_id, implied, implied_by) \
             SELECT mid, tid, imp, CASE WHEN by IS NULL THEN NULL ELSE by::jsonb END \
             FROM UNNEST($1::int[], $2::int[], $3::bool[], $4::text[]) AS v(mid, tid, imp, by) \
             ON CONFLICT DO NOTHING",
        )
        .bind(&mids)
        .bind(&tids)
        .bind(&imps)
        .bind(&bys)
        .execute(&mut *tx)
        .await
        .is_err()
        {
            return err(StatusCode::INTERNAL_SERVER_ERROR, "Failed to update media tags");
        }
    }
    if !bumped_ratings.is_empty() {
        let mids: Vec<i32> = bumped_ratings.iter().map(|(id, _)| *id).collect();
        let ratings: Vec<String> = bumped_ratings.iter().map(|(_, r)| r.clone()).collect();
        if sqlx::query(
            "UPDATE blombooru_media m SET rating = v.rating::ratingenum \
             FROM UNNEST($1::int[], $2::text[]) AS v(id, rating) WHERE m.id = v.id",
        )
        .bind(&mids)
        .bind(&ratings)
        .execute(&mut *tx)
        .await
        .is_err()
        {
            return err(StatusCode::INTERNAL_SERVER_ERROR, "Failed to update media tags");
        }
    }
    if tx.commit().await.is_err() {
        return err(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Failed to update media tags",
        );
    }
    if !bumped_ratings.is_empty() {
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
    let current_ratings: HashMap<i32, Option<String>> =
        sqlx::query_as::<_, (i32, Option<String>)>(
            "SELECT id, rating::text FROM blombooru_media WHERE id = ANY($1)",
        )
        .bind(&requested_ids)
        .fetch_all(&pool)
        .await
        .unwrap_or_default()
        .into_iter()
        .collect();
    let mut updated_ids: Vec<i32> = Vec::new();
    let mut updates: Vec<(i32, String)> = Vec::new();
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
        let cur = current_ratings.get(&mid).cloned().flatten();
        if cur.as_deref() != Some(norm) {
            updated_ids.push(mid);
            updates.push((mid, norm.to_string()));
        }
    }
    if !updates.is_empty() {
        let mids: Vec<i32> = updates.iter().map(|(id, _)| *id).collect();
        let ratings: Vec<String> = updates.iter().map(|(_, r)| r.clone()).collect();
        let _ = sqlx::query(
            "UPDATE blombooru_media m SET rating = v.rating::ratingenum \
             FROM UNNEST($1::int[], $2::text[]) AS v(id, rating) WHERE m.id = v.id",
        )
        .bind(&mids)
        .bind(&ratings)
        .execute(&pool)
        .await;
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
    let current_rows: HashMap<i32, (Option<DateTime<Utc>>, Option<DateTime<Utc>>, Option<String>)> =
        sqlx::query_as(
            "SELECT id, custom_date, uploaded_at, source FROM blombooru_media WHERE id = ANY($1)",
        )
        .bind(&requested_ids)
        .fetch_all(&pool)
        .await
        .unwrap_or_default()
        .into_iter()
        .map(|(id, custom, uploaded, source)| (id, (custom, uploaded, source)))
        .collect();
    let mut updated_ids: Vec<i32> = Vec::new();
    let mut updates: Vec<(i32, Option<String>, Option<String>)> = Vec::new();
    for item in &items {
        let Some(mid) = item.get("id").and_then(Value::as_i64).map(|v| v as i32) else {
            continue;
        };
        let obj = item.as_object().cloned().unwrap_or_default();
        let Some((cur_custom, uploaded_at, cur_source)) = current_rows.get(&mid).cloned() else {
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
            updated_ids.push(mid);
            updates.push((
                mid,
                new_custom.map(|dt| dt.to_rfc3339()),
                new_source,
            ));
        }
    }
    if !updates.is_empty() {
        let mids: Vec<i32> = updates.iter().map(|(id, _, _)| *id).collect();
        let dates: Vec<Option<String>> = updates.iter().map(|(_, d, _)| d.clone()).collect();
        let sources: Vec<Option<String>> = updates.iter().map(|(_, _, s)| s.clone()).collect();
        let _ = sqlx::query(
            "UPDATE blombooru_media m \
             SET custom_date = v.custom_date::timestamptz, source = v.source \
             FROM UNNEST($1::int[], $2::text[], $3::text[]) AS v(id, custom_date, source) \
             WHERE m.id = v.id",
        )
        .bind(&mids)
        .bind(&dates)
        .bind(&sources)
        .execute(&pool)
        .await;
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
    let effective = match crate::media::contained_path(&base, &effective_rel(&media)) {
        Some(p) => p,
        None => return err(StatusCode::NOT_FOUND, "File not found"),
    };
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
    // Serve the MIME matching the bytes actually sent: a stripped cache
    // file may have been transcoded (AVIF -> WebP), so its extension
    // determines the MIME; the original effective file keeps the
    // effective-file MIME.
    let serve_mime = if serve_path == effective {
        mime.clone()
    } else {
        mime_for_path(&serve_path)
    };
    serve_with_range(&serve_path, &serve_mime, chunked, &headers).await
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
    let p = match crate::media::contained_path(&base, tp) {
        Some(p) => p,
        None => return err(StatusCode::NOT_FOUND, "Thumbnail file not found"),
    };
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
    let p = match crate::media::contained_path(&base, &media.path) {
        Some(p) => p,
        None => return err(StatusCode::NOT_FOUND, "Media file not found"),
    };
    if !p.is_file() {
        return err(StatusCode::NOT_FOUND, "Media file not found");
    }
    Json(extract_media_metadata(&p).await).into_response()
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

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

    fn jpeg_app1(payload: &[u8]) -> Vec<u8> {
        let mut seg: Vec<u8> = vec![0xFF, 0xE1];
        seg.extend_from_slice(&((payload.len() + 2) as u16).to_be_bytes());
        seg.extend_from_slice(payload);
        seg
    }

    #[test]
    fn jpeg_extended_xmp_reassembled_out_of_order() {
        let guid = "0123456789abcdef0123456789abcdef";
        let main_xml = format!(
            r#"<x:xmpmeta xmlns:x="adobe:ns:meta/"><rdf:RDF xmlns:rdf="http://www.w3.org/1999/02/22-rdf-syntax-ns#"><rdf:Description xmlns:xmpNote="http://ns.adobe.com/xmp/note/" xmpNote:HasExtendedXMP="{}"/></rdf:RDF></x:xmpmeta>"#,
            guid
        );
        let ext_xml = r#"<x:xmpmeta xmlns:x="adobe:ns:meta/"><rdf:RDF xmlns:rdf="http://www.w3.org/1999/02/22-rdf-syntax-ns#"><rdf:Description xmlns:dc="http://purl.org/dc/elements/1.1/"><dc:description>extended desc</dc:description></rdf:Description></rdf:RDF></x:xmpmeta>"#;
        let ext = ext_xml.as_bytes();
        let total = ext.len() as u32;
        let chunks: [(u32, &[u8]); 3] = [(0, &ext[0..10]), (10, &ext[10..40]), (40, &ext[40..])];
        let mut bytes: Vec<u8> = vec![0xFF, 0xD8];
        let mut main_payload: Vec<u8> = Vec::new();
        main_payload.extend_from_slice(b"http://ns.adobe.com/xap/1.0/\0");
        main_payload.extend_from_slice(main_xml.as_bytes());
        bytes.extend(jpeg_app1(&main_payload));
        // Extension segments deliberately out of offset order.
        for (offset, chunk) in [chunks[2], chunks[0], chunks[1]] {
            let mut payload: Vec<u8> = Vec::new();
            payload.extend_from_slice(b"http://ns.adobe.com/xmp/extension/\0");
            payload.extend_from_slice(guid.as_bytes());
            payload.extend_from_slice(&total.to_be_bytes());
            payload.extend_from_slice(&offset.to_be_bytes());
            payload.extend_from_slice(chunk);
            bytes.extend(jpeg_app1(&payload));
        }
        bytes.extend_from_slice(&[0xFF, 0xD9]);
        let path = tmp_bytes("extxmp.jpg", &bytes);
        let packets = embedded_xmp_packets(&path);
        assert_eq!(packets.len(), 2, "{:?}", packets.len());
        assert_eq!(packets[1], ext_xml.as_bytes());

        // A mismatched GUID discards the extended packet.
        let mut bad_main: Vec<u8> = Vec::new();
        bad_main.extend_from_slice(b"http://ns.adobe.com/xap/1.0/\0");
        bad_main.extend_from_slice(
            main_xml
                .replace(guid, "ffffffffffffffffffffffffffffffff")
                .as_bytes(),
        );
        let mut bad_bytes: Vec<u8> = vec![0xFF, 0xD8];
        bad_bytes.extend(jpeg_app1(&bad_main));
        let ext_start = 2 + main_payload.len() + 4;
        bad_bytes.extend_from_slice(&bytes[ext_start..]);
        let bad_path = tmp_bytes("extxmp_bad.jpg", &bad_bytes);
        assert_eq!(embedded_xmp_packets(&bad_path).len(), 1);
    }

    #[tokio::test]
    async fn jpeg_extended_xmp_merges_into_metadata() {
        let guid = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        let main_xml = format!(
            r#"<x:xmpmeta xmlns:x="adobe:ns:meta/"><rdf:RDF xmlns:rdf="http://www.w3.org/1999/02/22-rdf-syntax-ns#"><rdf:Description xmlns:xmpNote="http://ns.adobe.com/xmp/note/" xmpNote:HasExtendedXMP="{}"/></rdf:RDF></x:xmpmeta>"#,
            guid
        );
        let ext_xml = r#"<x:xmpmeta xmlns:x="adobe:ns:meta/"><rdf:RDF xmlns:rdf="http://www.w3.org/1999/02/22-rdf-syntax-ns#"><rdf:Description xmlns:dc="http://purl.org/dc/elements/1.1/"><dc:description>from extended</dc:description></rdf:Description></rdf:RDF></x:xmpmeta>"#;
        let mut bytes: Vec<u8> = vec![0xFF, 0xD8];
        let mut main_payload: Vec<u8> = Vec::new();
        main_payload.extend_from_slice(b"http://ns.adobe.com/xap/1.0/\0");
        main_payload.extend_from_slice(main_xml.as_bytes());
        bytes.extend(jpeg_app1(&main_payload));
        let mut payload: Vec<u8> = Vec::new();
        payload.extend_from_slice(b"http://ns.adobe.com/xmp/extension/\0");
        payload.extend_from_slice(guid.as_bytes());
        payload.extend_from_slice(&(ext_xml.len() as u32).to_be_bytes());
        payload.extend_from_slice(&0u32.to_be_bytes());
        payload.extend_from_slice(ext_xml.as_bytes());
        bytes.extend(jpeg_app1(&payload));
        bytes.extend_from_slice(&[0xFF, 0xD9]);
        let path = tmp_bytes("extxmp_meta.jpg", &bytes);
        let meta = extract_media_metadata(&path).await;
        assert_eq!(
            meta.get("xmp")
                .and_then(|x| x.get("description"))
                .and_then(Value::as_str),
            Some("from extended")
        );
    }

    #[test]
    fn jxl_xml_and_exif_boxes() {
        fn jxl_box(typ: &[u8; 4], payload: &[u8]) -> Vec<u8> {
            let mut b: Vec<u8> = Vec::new();
            b.extend_from_slice(&((payload.len() + 8) as u32).to_be_bytes());
            b.extend_from_slice(typ);
            b.extend_from_slice(payload);
            b
        }
        let tiff = make_tiff_le(&[(0x9003, 2, b"2024:05:18 10:14:22\0")]);
        let mut exif_payload: Vec<u8> = Vec::new();
        exif_payload.extend_from_slice(&4u32.to_be_bytes());
        exif_payload.extend_from_slice(&tiff);
        let xml = r#"<x:xmpmeta xmlns:x="adobe:ns:meta/"><rdf:RDF xmlns:rdf="http://www.w3.org/1999/02/22-rdf-syntax-ns#"><rdf:Description xmlns:dc="http://purl.org/dc/elements/1.1/"><dc:description>jxl desc</dc:description></rdf:Description></rdf:RDF></x:xmpmeta>"#;
        let mut bytes: Vec<u8> = Vec::new();
        bytes.extend_from_slice(&12u32.to_be_bytes());
        bytes.extend_from_slice(b"JXL ");
        bytes.extend_from_slice(b"\x0d\x0a\x87\x0a");
        bytes.extend(jxl_box(b"xml ", xml.as_bytes()));
        bytes.extend(jxl_box(b"Exif", &exif_payload));
        let tags = embedded_exif_tags_bytes(&bytes);
        assert_eq!(
            tags.get(&0x9003).map(|s| s.as_str()),
            Some("2024:05:18 10:14:22")
        );
        let path = tmp_bytes("meta.jxl", &bytes);
        let packets = embedded_xmp_packets(&path);
        assert_eq!(packets.len(), 1);
        assert_eq!(packets[0], xml.as_bytes());
    }

    #[test]
    fn gif_xmp_application_extension() {
        let xml = r#"<x:xmpmeta xmlns:x="adobe:ns:meta/"><rdf:RDF xmlns:rdf="http://www.w3.org/1999/02/22-rdf-syntax-ns#"><rdf:Description xmlns:dc="http://purl.org/dc/elements/1.1/"><dc:description>gif desc</dc:description></rdf:Description></rdf:RDF></x:xmpmeta>"#;
        let mut bytes: Vec<u8> = Vec::new();
        bytes.extend_from_slice(b"GIF89a");
        bytes.extend_from_slice(&[1, 0, 1, 0, 0, 0, 0]); // LSD, no GCT
        bytes.extend_from_slice(&[0x21, 0xFF, 11]);
        bytes.extend_from_slice(b"XMP Data");
        bytes.extend_from_slice(b"XMP");
        let half = xml.len() / 2;
        bytes.push(half as u8);
        bytes.extend_from_slice(&xml.as_bytes()[..half]);
        bytes.push((xml.len() - half) as u8);
        bytes.extend_from_slice(&xml.as_bytes()[half..]);
        bytes.push(0);
        bytes.push(0x3B);
        let path = tmp_bytes("meta.gif", &bytes);
        let packets = embedded_xmp_packets(&path);
        assert_eq!(packets.len(), 1);
        assert_eq!(packets[0], xml.as_bytes());
        // GIF defines no EXIF slot: extraction stays empty by design.
        assert!(embedded_exif_tags_bytes(&bytes).is_empty());
    }

    #[test]
    fn avif_meta_items_exif_and_xmp() {
        fn bmff_box(typ: &[u8; 4], payload: &[u8]) -> Vec<u8> {
            let mut b: Vec<u8> = Vec::new();
            b.extend_from_slice(&((payload.len() + 8) as u32).to_be_bytes());
            b.extend_from_slice(typ);
            b.extend_from_slice(payload);
            b
        }
        fn infe_box(item_id: u16, typ: &[u8; 4], content_type: Option<&str>) -> Vec<u8> {
            let mut payload: Vec<u8> = vec![2, 0, 0, 0]; // version 2, flags 0
            payload.extend_from_slice(&item_id.to_be_bytes());
            payload.extend_from_slice(&0u16.to_be_bytes());
            payload.extend_from_slice(typ);
            payload.push(0); // empty item_name
            if let Some(ct) = content_type {
                payload.extend_from_slice(ct.as_bytes());
                payload.push(0);
            }
            bmff_box(b"infe", &payload)
        }
        let tiff = make_tiff_le(&[(0x9003, 2, b"2024:05:18 10:14:22\0")]);
        let mut exif_item: Vec<u8> = Vec::new();
        exif_item.extend_from_slice(&4u32.to_be_bytes());
        exif_item.extend_from_slice(&tiff);
        let xml = r#"<x:xmpmeta xmlns:x="adobe:ns:meta/"><rdf:RDF xmlns:rdf="http://www.w3.org/1999/02/22-rdf-syntax-ns#"><rdf:Description xmlns:dc="http://purl.org/dc/elements/1.1/"><dc:description>avif desc</dc:description></rdf:Description></rdf:RDF></x:xmpmeta>"#;
        let xmp_item = xml.as_bytes();

        let mut ftyp_payload: Vec<u8> = Vec::new();
        ftyp_payload.extend_from_slice(b"avif");
        ftyp_payload.extend_from_slice(&0u32.to_be_bytes());
        ftyp_payload.extend_from_slice(b"avif");
        ftyp_payload.extend_from_slice(b"mif1");
        let ftyp = bmff_box(b"ftyp", &ftyp_payload);

        let infe1 = infe_box(1, b"Exif", None);
        let infe2 = infe_box(2, b"mime", Some("application/rdf+xml"));
        let mut iinf_payload: Vec<u8> = vec![0, 0, 0, 0];
        iinf_payload.extend_from_slice(&2u16.to_be_bytes());
        iinf_payload.extend_from_slice(&infe1);
        iinf_payload.extend_from_slice(&infe2);
        let iinf = bmff_box(b"iinf", &iinf_payload);

        // iloc v0: offset_size=4, length_size=4, base/index sizes 0.
        let iloc_len = 8 + 4 + 1 + 1 + 2 + 2 * (2 + 2 + 2 + 4 + 4);
        let meta_len = 8 + 4 + iinf.len() + iloc_len;
        let mdat_payload_start = ftyp.len() + meta_len + 8;
        let exif_off = mdat_payload_start as u32;
        let xmp_off = exif_off + exif_item.len() as u32;
        let mut iloc_payload: Vec<u8> = vec![0, 0, 0, 0, 0x44, 0x00];
        iloc_payload.extend_from_slice(&2u16.to_be_bytes());
        for (id, off, len) in [
            (1u16, exif_off, exif_item.len() as u32),
            (2u16, xmp_off, xmp_item.len() as u32),
        ] {
            iloc_payload.extend_from_slice(&id.to_be_bytes());
            iloc_payload.extend_from_slice(&0u16.to_be_bytes());
            iloc_payload.extend_from_slice(&1u16.to_be_bytes());
            iloc_payload.extend_from_slice(&off.to_be_bytes());
            iloc_payload.extend_from_slice(&len.to_be_bytes());
        }
        let iloc = bmff_box(b"iloc", &iloc_payload);
        assert_eq!(iloc.len(), iloc_len);
        let mut meta_payload: Vec<u8> = vec![0, 0, 0, 0];
        meta_payload.extend_from_slice(&iinf);
        meta_payload.extend_from_slice(&iloc);
        let meta = bmff_box(b"meta", &meta_payload);

        let mut mdat_payload: Vec<u8> = Vec::new();
        mdat_payload.extend_from_slice(&exif_item);
        mdat_payload.extend_from_slice(xmp_item);
        let mdat = bmff_box(b"mdat", &mdat_payload);
        let mut bytes: Vec<u8> = Vec::new();
        bytes.extend_from_slice(&ftyp);
        bytes.extend_from_slice(&meta);
        bytes.extend_from_slice(&mdat);

        assert!(is_bmff_image(&bytes));
        let tags = embedded_exif_tags_bytes(&bytes);
        assert_eq!(
            tags.get(&0x9003).map(|s| s.as_str()),
            Some("2024:05:18 10:14:22")
        );
        let path = tmp_bytes("meta.avif", &bytes);
        let packets = embedded_xmp_packets(&path);
        assert_eq!(packets.len(), 1);
        assert_eq!(packets[0], xml.as_bytes());
    }

    fn test_media_row(hash: &str, path: &str, filename: &str) -> MediaRow {
        MediaRow {
            id: 1,
            filename: filename.to_string(),
            path: path.to_string(),
            transcoded_path: None,
            thumbnail_path: None,
            hash: Some(hash.to_string()),
            phash: None,
            file_type: "image".to_string(),
            mime_type: None,
            file_size: None,
            width: None,
            height: None,
            duration: None,
            rating: "safe".to_string(),
            uploaded_at: Utc::now(),
            custom_date: None,
            is_shared: Some(true),
            share_uuid: Some("uuid".to_string()),
            share_ai_metadata: Some(false),
            share_language: None,
            source: None,
            description: None,
            description_enlarged: Some(false),
            parent_id: None,
            parent_sort_position: None,
            has_children: false,
        }
    }

    #[test]
    fn stripped_cache_targets_keep_bytes_ext_mime_consistent() {
        let base = Path::new("base");
        // AVIF (and other unencodable image mimes) transcode to WebP.
        for (eff, mime) in [
            ("media/original/x.avif", "image/avif"),
            ("media/original/x.heic", "image/heic"),
            ("media/original/x.jxl", "image/jxl"),
            ("media/original/x.tiff", "image/tiff"),
        ] {
            let p = stripped_cache_path(base, "abc123", Path::new(eff), mime);
            assert!(p.ends_with("abc123.webp"), "{:?} for {}", p, eff);
            let (_, target_mime, format) = stripped_cache_target(mime, Path::new(eff));
            assert_eq!(target_mime, "image/webp");
            assert_eq!(format, image::ImageFormat::WebP);
        }
        // Encodable formats keep their format and source extension.
        for (eff, mime, ext) in [
            ("media/original/x.jpg", "image/jpeg", "abc123.jpg"),
            ("media/original/x.jpeg", "image/jpeg", "abc123.jpeg"),
            ("media/original/x.png", "image/png", "abc123.png"),
            ("media/original/x.gif", "image/gif", "abc123.gif"),
            ("media/original/x.webp", "image/webp", "abc123.webp"),
            ("media/original/x.bmp", "image/bmp", "abc123.bmp"),
        ] {
            let p = stripped_cache_path(base, "abc123", Path::new(eff), mime);
            assert!(p.ends_with(ext), "{:?} for {}", p, eff);
        }
        // Magic validation distinguishes WebP bytes from PNG bytes.
        let png_path = tmp_bytes("cachecheck.png", b"\x89PNG\r\n\x1a\nrest");
        let webp_path = tmp_bytes("cachecheck.webp", b"RIFFxxxxWEBPrest");
        assert!(cache_file_matches_target(&png_path, "image/png"));
        assert!(!cache_file_matches_target(&png_path, "image/webp"));
        assert!(cache_file_matches_target(&webp_path, "image/webp"));
        assert!(!cache_file_matches_target(&webp_path, "image/png"));
    }

    #[test]
    fn legacy_migration_rejects_mismatched_cache_bytes() {
        let dir = std::env::temp_dir().join(format!(
            "blombooru-stripped-legacy-test-{}",
            std::process::id()
        ));
        let cache_dir = dir.join("media/cache");
        std::fs::create_dir_all(&cache_dir).unwrap();
        let media = test_media_row("abc123", "media/original/x.avif", "x.avif");
        let effective = dir.join("media/original/x.avif");
        let target = dir.join("media/cache/stripped/abc123.webp");
        // Legacy upstream/Rust-bug bytes: PNG payload, .avif name.
        let legacy = cache_dir.join("pre_x.avif");
        std::fs::write(&legacy, b"\x89PNG\r\n\x1a\nrest").unwrap();
        assert!(!migrate_legacy_cache(&dir, &media, &effective, &target));
        assert!(!legacy.exists(), "mismatched legacy file dropped");
        assert!(!target.exists());
        // Genuine WebP legacy bytes migrate to the .webp target.
        let legacy2 = cache_dir.join("pre_x.avif");
        std::fs::write(&legacy2, b"RIFFxxxxWEBPrest").unwrap();
        assert!(migrate_legacy_cache(&dir, &media, &effective, &target));
        assert!(target.is_file());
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

    #[test]
    fn byte_range_parsing_edges() {
        assert_eq!(
            parse_byte_range("bytes=0-99", 1000),
            ByteRangeSpec::Range(0, 99)
        );
        assert_eq!(
            parse_byte_range("bytes=100-", 1000),
            ByteRangeSpec::Range(100, 999)
        );
        assert_eq!(
            parse_byte_range("bytes=-50", 1000),
            ByteRangeSpec::Range(950, 999)
        );
        assert_eq!(
            parse_byte_range("bytes=-5000", 1000),
            ByteRangeSpec::Range(0, 999)
        );
        assert_eq!(
            parse_byte_range("bytes=999-5000", 1000),
            ByteRangeSpec::Range(999, 999)
        );
        assert_eq!(
            parse_byte_range("bytes=1000-", 1000),
            ByteRangeSpec::Unsatisfiable
        );
        assert_eq!(
            parse_byte_range("bytes=-0", 1000),
            ByteRangeSpec::Unsatisfiable
        );
        assert_eq!(
            parse_byte_range("bytes=100-50", 1000),
            ByteRangeSpec::Unsatisfiable
        );
        assert_eq!(
            parse_byte_range("bytes=0-0", 0),
            ByteRangeSpec::Unsatisfiable
        );
        assert_eq!(
            parse_byte_range("bytes=abc-def", 1000),
            ByteRangeSpec::Ignore
        );
        assert_eq!(parse_byte_range("items=0-1", 1000), ByteRangeSpec::Ignore);
        assert_eq!(
            parse_byte_range("bytes=0-9,20-29", 100),
            ByteRangeSpec::Range(0, 9)
        );
    }

    async fn range_resp(path: &Path, hdrs: &[(&str, &str)], chunked: bool) -> Response {
        let mut headers = HeaderMap::new();
        for (k, v) in hdrs {
            headers.insert(
                header::HeaderName::from_bytes(k.as_bytes()).unwrap(),
                header::HeaderValue::from_str(v).unwrap(),
            );
        }
        serve_media_range(path, "video/mp4", chunked, &headers).await
    }

    #[tokio::test]
    async fn media_range_serving_statuses_and_bytes() {
        let dir = std::env::temp_dir().join(format!("blombooru-range-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("v.mp4");
        std::fs::write(&path, b"0123456789").unwrap();

        let r = range_resp(&path, &[("range", "bytes=2-4")], false).await;
        assert_eq!(r.status(), StatusCode::PARTIAL_CONTENT);
        assert_eq!(
            r.headers().get(header::CONTENT_RANGE).unwrap(),
            "bytes 2-4/10"
        );
        assert_eq!(r.headers().get(header::CONTENT_LENGTH).unwrap(), "3");
        assert_eq!(r.headers().get(header::ACCEPT_RANGES).unwrap(), "bytes");
        assert!(r.headers().get(header::CACHE_CONTROL).is_none());
        let body = axum::body::to_bytes(r.into_body(), usize::MAX)
            .await
            .unwrap();
        assert_eq!(&body[..], b"234");

        let r = range_resp(&path, &[], false).await;
        assert_eq!(r.status(), StatusCode::OK);
        assert_eq!(r.headers().get(header::CONTENT_LENGTH).unwrap(), "10");
        let body = axum::body::to_bytes(r.into_body(), usize::MAX)
            .await
            .unwrap();
        assert_eq!(&body[..], b"0123456789");

        for hdr in ["bytes=50-", "bytes=-0", "bytes=5-2"] {
            let r = range_resp(&path, &[("range", hdr)], false).await;
            assert_eq!(r.status(), StatusCode::RANGE_NOT_SATISFIABLE, "{hdr}");
            assert_eq!(
                r.headers().get(header::CONTENT_RANGE).unwrap(),
                "bytes */10"
            );
            let body = axum::body::to_bytes(r.into_body(), usize::MAX)
                .await
                .unwrap();
            assert!(body.is_empty());
        }

        let r = range_resp(&path, &[("range", "bytes=abc-def")], false).await;
        assert_eq!(r.status(), StatusCode::OK);

        let r = range_resp(&path, &[], true).await;
        assert_eq!(r.status(), StatusCode::PARTIAL_CONTENT);
        assert_eq!(
            r.headers().get(header::CONTENT_RANGE).unwrap(),
            "bytes 0-9/10"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    // --- proptest: byte-range parsing/serving invariants ---

    fn prop_runtime() -> tokio::runtime::Runtime {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
    }

    fn expected_spec(kind: u8, a: u64, b: u64, len: u64) -> ByteRangeSpec {
        match kind {
            0 | 3 => {
                if len == 0 || a >= len || b < a {
                    ByteRangeSpec::Unsatisfiable
                } else {
                    ByteRangeSpec::Range(a, b.min(len - 1))
                }
            }
            1 => {
                if len == 0 || a >= len {
                    ByteRangeSpec::Unsatisfiable
                } else {
                    ByteRangeSpec::Range(a, len - 1)
                }
            }
            _ => {
                if a == 0 || len == 0 {
                    ByteRangeSpec::Unsatisfiable
                } else {
                    ByteRangeSpec::Range(len.saturating_sub(a), len - 1)
                }
            }
        }
    }

    fn header_for(kind: u8, a: u64, b: u64) -> String {
        match kind {
            0 => format!("bytes={}-{}", a, b),
            1 => format!("bytes={}-", a),
            2 => format!("bytes=-{}", a),
            _ => format!("bytes={}-{},0-1", a, b),
        }
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(48))]

        #[test]
        fn prop_parse_byte_range_structured(
            kind in 0u8..4,
            a in 0u64..3000,
            b in 0u64..3000,
            len in 0u64..3000,
        ) {
            let hdr = header_for(kind, a, b);
            prop_assert_eq!(parse_byte_range(&hdr, len), expected_spec(kind, a, b, len), "hdr={} len={}", hdr, len);
        }

        #[test]
        fn prop_parse_byte_range_overflow_safe(
            kind in 0u8..4,
            len in 0u64..3000,
        ) {
            let max = u64::MAX;
            let (hdr, a, b) = match kind {
                0 => (format!("bytes={}-{}", max, max), max, max),
                1 => (format!("bytes={}-", max), max, 0),
                2 => (format!("bytes=-{}", max), max, 0),
                _ => (format!("bytes=0-{}", max), 0, max),
            };
            // Kinds 0..3 map onto the structured formulas (1=open-ended,
            // 2=suffix, 0/3=closed with clamped end).
            let map_kind = if kind == 3 { 0 } else { kind };
            prop_assert_eq!(
                parse_byte_range(&hdr, len),
                expected_spec(map_kind, a, b, len),
                "hdr={} len={}",
                hdr,
                len
            );
        }

        #[test]
        fn prop_parse_byte_range_arbitrary_never_panics(
            s in prop::collection::vec(any::<char>(), 0..48)
                .prop_map(|v: Vec<char>| v.into_iter().collect::<String>()),
            len in 0u64..2000,
        ) {
            let r = parse_byte_range(&s, len);
            let r2 = parse_byte_range(&s, len);
            prop_assert_eq!(&r, &r2);
            if let ByteRangeSpec::Range(start, end) = r {
                prop_assert!(len > 0 && start <= end && end < len, "s={:?} len={} -> {}-{}", s, len, start, end);
            }
        }

        #[test]
        fn prop_parse_byte_range_invalid_is_ignored(
            s in prop::collection::vec(
                prop::sample::select(vec!['a', 'b', 'x', '=', ',', ' ', 'i', 't', 'e', 'm', 's']),
                1..32,
            ).prop_map(|v: Vec<char>| v.into_iter().collect::<String>()),
            len in 0u64..2000,
        ) {
            // Strings that are not a `bytes=` range (no '=' directly after
            // optional leading "items" junk is enough here) are ignored
            // unless they happen to parse as one; assert the invariant
            // that any Range/Unsatisfiable result still satisfies the
            // serving contract, and specifically that a header without
            // the bytes= prefix is ignored.
            let hdr = format!("items={}", s);
            prop_assert_eq!(parse_byte_range(&hdr, len), ByteRangeSpec::Ignore, "hdr={:?}", hdr);
        }

        #[test]
        fn prop_serve_media_range_matches_parsed_spec(
            seed in any::<u32>(),
            len in 1usize..257,
            kind in 0u8..5,
            a in 0u64..300,
            b in 0u64..300,
        ) {
            let data: Vec<u8> = (0..len)
                .map(|i| ((seed as usize).wrapping_add(i * 37) % 251) as u8)
                .collect();
            let hdr = match kind {
                0 => format!("bytes={}-{}", a, b),
                1 => format!("bytes={}-", a),
                2 => format!("bytes=-{}", a),
                3 => format!("items={}-{}", a, b),
                _ => format!("bytes=0-{}", u64::MAX),
            };
            let path = tmp_bytes(&format!("propserve-{}.mp4", seed), &data);
            let rt = prop_runtime();
            let (status, content_range, content_length, accept_ranges, body) =
                rt.block_on(async {
                    let r = range_resp(&path, &[("range", &hdr)], false).await;
                    let status = r.status();
                    let headers = r.headers().clone();
                    let get = |k: &axum::http::header::HeaderName| {
                        headers.get(k).and_then(|v| v.to_str().ok()).map(str::to_string)
                    };
                    let body = axum::body::to_bytes(r.into_body(), usize::MAX)
                        .await
                        .unwrap()
                        .to_vec();
                    (
                        status,
                        get(&header::CONTENT_RANGE),
                        get(&header::CONTENT_LENGTH),
                        get(&header::ACCEPT_RANGES),
                        body,
                    )
                });
            prop_assert_eq!(accept_ranges.as_deref(), Some("bytes"));
            match parse_byte_range(&hdr, len as u64) {
                ByteRangeSpec::Range(start, end) => {
                    let expect_cr = format!("bytes {}-{}/{}", start, end, len);
                    let expect_cl = (end - start + 1).to_string();
                    prop_assert_eq!(status, StatusCode::PARTIAL_CONTENT);
                    prop_assert_eq!(content_range.as_deref(), Some(expect_cr.as_str()));
                    prop_assert_eq!(content_length.as_deref(), Some(expect_cl.as_str()));
                    prop_assert_eq!(&body, &data[start as usize..=end as usize], "hdr={}", hdr);
                }
                ByteRangeSpec::Unsatisfiable => {
                    let expect_cr = format!("bytes */{}", len);
                    prop_assert_eq!(status, StatusCode::RANGE_NOT_SATISFIABLE, "hdr={}", hdr);
                    prop_assert_eq!(content_range.as_deref(), Some(expect_cr.as_str()));
                    prop_assert_eq!(content_length.as_deref(), Some("0"));
                    prop_assert!(body.is_empty());
                }
                ByteRangeSpec::Ignore => {
                    let expect_cl = len.to_string();
                    prop_assert_eq!(status, StatusCode::OK, "hdr={}", hdr);
                    prop_assert_eq!(content_length.as_deref(), Some(expect_cl.as_str()));
                    prop_assert_eq!(&body, &data);
                }
            }
        }

        #[test]
        fn prop_serve_chunked_video_without_range_streams_first_chunk(
            seed in any::<u32>(),
            len in 1usize..257,
        ) {
            let data: Vec<u8> = (0..len).map(|i| (i % 251) as u8).collect();
            let path = tmp_bytes(&format!("propchunk-{}.mp4", seed), &data);
            let rt = prop_runtime();
            let (status, content_range, body) = rt.block_on(async {
                let r = serve_media_range(&path, "video/mp4", true, &HeaderMap::new()).await;
                let status = r.status();
                let cr = r
                    .headers()
                    .get(header::CONTENT_RANGE)
                    .and_then(|v| v.to_str().ok())
                    .map(str::to_string);
                let body = axum::body::to_bytes(r.into_body(), usize::MAX)
                    .await
                    .unwrap()
                    .to_vec();
                (status, cr, body)
            });
            let expect_cr = format!("bytes 0-{}/{}", len - 1, len);
            prop_assert_eq!(status, StatusCode::PARTIAL_CONTENT);
            prop_assert_eq!(content_range.as_deref(), Some(expect_cr.as_str()));
            prop_assert_eq!(&body, &data);
        }
    }

    #[test]
    fn chunked_range_is_capped_without_reading_the_body() {
        // A sparse 30 MiB file: a chunked request for the whole file is
        // capped at 25 MiB in the headers, and dropping the (streamed,
        // lazily-read) body proves no 30 MiB allocation is needed.
        let dir =
            std::env::temp_dir().join(format!("blombooru-prop-chunkcap-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("big.mp4");
        let f = std::fs::File::create(&path).unwrap();
        f.set_len(30 * 1024 * 1024).unwrap();
        drop(f);
        let rt = prop_runtime();
        let (status, cr, cl) = rt.block_on(async {
            let mut headers = HeaderMap::new();
            headers.insert(header::RANGE, "bytes=0-99999999".parse().unwrap());
            let r = serve_media_range(&path, "video/mp4", true, &headers).await;
            (
                r.status(),
                r.headers()
                    .get(header::CONTENT_RANGE)
                    .unwrap()
                    .to_str()
                    .unwrap()
                    .to_string(),
                r.headers()
                    .get(header::CONTENT_LENGTH)
                    .unwrap()
                    .to_str()
                    .unwrap()
                    .to_string(),
            )
        });
        assert_eq!(status, StatusCode::PARTIAL_CONTENT);
        assert_eq!(cr, "bytes 0-26214399/31457280");
        assert_eq!(cl, "26214400");
        let _ = std::fs::remove_dir_all(&dir);
    }

    // --- proptest: stripped-cache target / magic / migration ---

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(48))]

        #[test]
        fn prop_stripped_cache_target_consistency(
            choice in 0u8..13,
            extra in 0u32..1000,
            ext_choice in 0u8..8,
        ) {
            let all_mimes: [&str; 13] = [
                "image/jpeg", "image/png", "image/gif", "image/webp", "image/bmp",
                "image/avif", "image/heic", "image/jxl", "image/tiff", "video/mp4",
                "text/plain", "", "image/x-custom",
            ];
            let mime = if choice == 12 {
                // keep the owned string alive via a leak-free local below
                all_mimes[12]
            } else {
                all_mimes[choice as usize]
            };
            let _ = extra;
            let exts = [".avif", ".JPG", ".jpeg", ".png", "", ".tiff", ".WEIRD", ".webp"];
            let ext = exts[ext_choice as usize];
            let effective_str = format!("media/original/name{}", ext);
            let effective = Path::new(&effective_str);
            let (got_ext, got_mime, got_format) = stripped_cache_target(mime, effective);
            let known: Option<(&str, image::ImageFormat)> = match mime {
                "image/jpeg" => Some((".jpg", image::ImageFormat::Jpeg)),
                "image/png" => Some((".png", image::ImageFormat::Png)),
                "image/gif" => Some((".gif", image::ImageFormat::Gif)),
                "image/webp" => Some((".webp", image::ImageFormat::WebP)),
                "image/bmp" => Some((".bmp", image::ImageFormat::Bmp)),
                _ => None,
            };
            match known {
                Some((canon, fmt)) => {
                    let expect_ext = if ext.is_empty() {
                        canon.to_string()
                    } else {
                        ext.to_lowercase()
                    };
                    prop_assert_eq!(&got_ext, &expect_ext, "mime={} ext={}", mime, ext);
                    prop_assert_eq!(got_mime, mime);
                    prop_assert_eq!(got_format, fmt);
                }
                None => {
                    prop_assert_eq!(got_ext.as_str(), ".webp", "mime={}", mime);
                    prop_assert_eq!(got_mime, "image/webp");
                    prop_assert_eq!(got_format, image::ImageFormat::WebP);
                }
            }
            let p = stripped_cache_path(Path::new("base"), "abc123", effective, mime);
            prop_assert_eq!(
                p.file_name().map(|s| s.to_string_lossy().into_owned()),
                Some(format!("abc123{}", got_ext))
            );
            prop_assert_eq!(
                p.parent().and_then(|par| par.file_name()).map(|s| s.to_string_lossy().into_owned()),
                Some("stripped".to_string())
            );
        }

        #[test]
        fn prop_cache_magic_matches_only_owning_format(
            seed in any::<u32>(),
            kind in 0u8..5,
            wrong_off in 1u8..5,
            tail in prop::collection::vec(any::<u8>(), 0..24),
        ) {
            let table: [(&str, &[u8]); 5] = [
                ("image/png", b"\x89PNG\r\n\x1a\n"),
                ("image/jpeg", b"\xff\xd8\xff"),
                ("image/gif", b"GIF8"),
                ("image/webp", b"RIFF\x04\x00\x00\x00WEBP"),
                ("image/bmp", b"BM"),
            ];
            let (mime, magic) = table[kind as usize];
            let mut good = magic.to_vec();
            good.extend_from_slice(&tail);
            let good_path = tmp_bytes(&format!("propmagic-good-{}.bin", seed), &good);
            prop_assert!(cache_file_matches_target(&good_path, mime), "mime={}", mime);

            let wrong_idx = (kind as usize + wrong_off as usize) % 5;
            let (_, wrong_magic) = table[wrong_idx];
            let mut bad = wrong_magic.to_vec();
            bad.extend_from_slice(&tail);
            let bad_path = tmp_bytes(&format!("propmagic-bad-{}.bin", seed), &bad);
            prop_assert!(!cache_file_matches_target(&bad_path, mime), "mime={} wrong={}", mime, wrong_idx);

            // Truncated magic never matches.
            if !magic.is_empty() {
                let trunc = &magic[..magic.len() - 1];
                let trunc_path = tmp_bytes(&format!("propmagic-trunc-{}.bin", seed), trunc);
                prop_assert!(!cache_file_matches_target(&trunc_path, mime), "mime={}", mime);
            }
            // Unknown target mimes never match, even with valid WebP bytes.
            prop_assert!(!cache_file_matches_target(&good_path, "image/avif"));
            prop_assert!(!cache_file_matches_target(&good_path, "application/octet-stream"));
        }

        #[test]
        fn prop_legacy_migration_rejects_mismatched_bytes(
            seed in any::<u32>(),
            mode in 0u8..5,
            tail in prop::collection::vec(any::<u8>(), 0..16),
        ) {
            let dir = std::env::temp_dir().join(format!(
                "blombooru-prop-migrate-{}-{}",
                std::process::id(),
                seed % 100_000
            ));
            let _ = std::fs::remove_dir_all(&dir);
            let cache_dir = dir.join("media/cache");
            std::fs::create_dir_all(&cache_dir).unwrap();
            let media = test_media_row("abc123", "media/original/x.avif", "x.avif");
            let effective = dir.join("media/original/x.avif");
            let target = dir.join("media/cache/stripped/abc123.webp");
            let mut bytes: Vec<u8> = match mode {
                0 => b"RIFFxxxxWEBPrest".to_vec(),
                1 => b"\x89PNG\r\n\x1a\nrest".to_vec(),
                2 => b"\xff\xd8\xffrest".to_vec(),
                3 => b"RIFF".to_vec(),
                _ => Vec::new(),
            };
            bytes.extend_from_slice(&tail);
            // Trailing random bytes cannot fix a missing/short WebP magic
            // for modes 3/4, and mode 0 stays WebP regardless of the tail.
            let legacy = cache_dir.join("pre_x.avif");
            std::fs::write(&legacy, &bytes).unwrap();
            let migrated = migrate_legacy_cache(&dir, &media, &effective, &target);
            if mode == 0 {
                prop_assert!(migrated);
                prop_assert!(target.is_file());
                prop_assert_eq!(std::fs::read(&target).unwrap(), bytes);
                prop_assert!(!legacy.exists());
            } else {
                prop_assert!(!migrated, "mode={}", mode);
                prop_assert!(!legacy.exists(), "mismatched legacy file dropped, mode={}", mode);
                prop_assert!(!target.exists());
            }
            let _ = std::fs::remove_dir_all(&dir);
        }
    }

    // --- proptest: embedded metadata (malformed-input safety + formats) ---

    fn prop_xmp_with_desc(desc: &str) -> String {
        format!(
            r#"<x:xmpmeta xmlns:x="adobe:ns:meta/"><rdf:RDF xmlns:rdf="http://www.w3.org/1999/02/22-rdf-syntax-ns#"><rdf:Description xmlns:dc="http://purl.org/dc/elements/1.1/"><dc:description>{}</dc:description></rdf:Description></rdf:RDF></x:xmpmeta>"#,
            desc
        )
    }

    fn prop_bmff_box(typ: &[u8; 4], payload: &[u8]) -> Vec<u8> {
        let mut b: Vec<u8> = Vec::new();
        b.extend_from_slice(&((payload.len() + 8) as u32).to_be_bytes());
        b.extend_from_slice(typ);
        b.extend_from_slice(payload);
        b
    }

    fn prop_gif_xmp_bytes(xml: &[u8], split: usize) -> Vec<u8> {
        let split = split.min(xml.len());
        let mut bytes: Vec<u8> = Vec::new();
        bytes.extend_from_slice(b"GIF89a");
        bytes.extend_from_slice(&[1, 0, 1, 0, 0, 0, 0]);
        bytes.extend_from_slice(&[0x21, 0xFF, 11]);
        bytes.extend_from_slice(b"XMP Data");
        bytes.extend_from_slice(b"XMP");
        for chunk in [&xml[..split], &xml[split..]] {
            if chunk.is_empty() {
                continue;
            }
            // GIF sub-blocks are at most 255 bytes; generated packets are
            // well under that, but chunk defensively.
            for part in chunk.chunks(255) {
                bytes.push(part.len() as u8);
                bytes.extend_from_slice(part);
            }
        }
        bytes.push(0);
        bytes.push(0x3B);
        bytes
    }

    fn prop_avif_bytes(
        date_str: &str,
        desc: &str,
        exif_valid: bool,
        mime_valid: bool,
    ) -> (Vec<u8>, Vec<u8>, Vec<u8>) {
        fn infe_box(item_id: u16, typ: &[u8; 4], content_type: Option<&str>) -> Vec<u8> {
            let mut payload: Vec<u8> = vec![2, 0, 0, 0];
            payload.extend_from_slice(&item_id.to_be_bytes());
            payload.extend_from_slice(&0u16.to_be_bytes());
            payload.extend_from_slice(typ);
            payload.push(0);
            if let Some(ct) = content_type {
                payload.extend_from_slice(ct.as_bytes());
                payload.push(0);
            }
            prop_bmff_box(b"infe", &payload)
        }
        let tiff = make_tiff_le(&[(0x9003, 2, format!("{}\0", date_str).as_bytes())]);
        let mut exif_item: Vec<u8> = Vec::new();
        exif_item.extend_from_slice(&4u32.to_be_bytes());
        exif_item.extend_from_slice(&tiff);
        let xml = prop_xmp_with_desc(desc);
        let xmp_item = xml.as_bytes().to_vec();
        let mut ftyp_payload: Vec<u8> = Vec::new();
        ftyp_payload.extend_from_slice(b"avif");
        ftyp_payload.extend_from_slice(&0u32.to_be_bytes());
        ftyp_payload.extend_from_slice(b"avif");
        ftyp_payload.extend_from_slice(b"mif1");
        let ftyp = prop_bmff_box(b"ftyp", &ftyp_payload);
        let infe1 = infe_box(1, if exif_valid { b"Exif" } else { b"xxxx" }, None);
        let ct = if mime_valid {
            Some("application/rdf+xml")
        } else {
            Some("text/plain")
        };
        let infe2 = infe_box(2, b"mime", ct);
        let mut iinf_payload: Vec<u8> = vec![0, 0, 0, 0];
        iinf_payload.extend_from_slice(&2u16.to_be_bytes());
        iinf_payload.extend_from_slice(&infe1);
        iinf_payload.extend_from_slice(&infe2);
        let iinf = prop_bmff_box(b"iinf", &iinf_payload);
        let iloc_len = 8 + 4 + 1 + 1 + 2 + 2 * (2 + 2 + 2 + 4 + 4);
        let meta_len = 8 + 4 + iinf.len() + iloc_len;
        let mdat_payload_start = ftyp.len() + meta_len + 8;
        let exif_off = mdat_payload_start as u32;
        let xmp_off = exif_off + exif_item.len() as u32;
        let mut iloc_payload: Vec<u8> = vec![0, 0, 0, 0, 0x44, 0x00];
        iloc_payload.extend_from_slice(&2u16.to_be_bytes());
        for (id, off, len) in [
            (1u16, exif_off, exif_item.len() as u32),
            (2u16, xmp_off, xmp_item.len() as u32),
        ] {
            iloc_payload.extend_from_slice(&id.to_be_bytes());
            iloc_payload.extend_from_slice(&0u16.to_be_bytes());
            iloc_payload.extend_from_slice(&1u16.to_be_bytes());
            iloc_payload.extend_from_slice(&off.to_be_bytes());
            iloc_payload.extend_from_slice(&len.to_be_bytes());
        }
        let iloc = prop_bmff_box(b"iloc", &iloc_payload);
        let mut meta_payload: Vec<u8> = vec![0, 0, 0, 0];
        meta_payload.extend_from_slice(&iinf);
        meta_payload.extend_from_slice(&iloc);
        let meta = prop_bmff_box(b"meta", &meta_payload);
        let mut mdat_payload: Vec<u8> = Vec::new();
        mdat_payload.extend_from_slice(&exif_item);
        mdat_payload.extend_from_slice(&xmp_item);
        let mdat = prop_bmff_box(b"mdat", &mdat_payload);
        let mut bytes: Vec<u8> = Vec::new();
        bytes.extend_from_slice(&ftyp);
        bytes.extend_from_slice(&meta);
        bytes.extend_from_slice(&mdat);
        (bytes, exif_item, xmp_item)
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(48))]

        #[test]
        fn prop_embedded_parsers_never_panic_on_arbitrary_bytes(
            bytes in prop::collection::vec(any::<u8>(), 0..256),
        ) {
            let e1 = embedded_exif_tags_bytes(&bytes);
            let e2 = embedded_exif_tags_bytes(&bytes);
            prop_assert_eq!(&e1, &e2);
            prop_assert_eq!(jpeg_xmp_packets(&bytes), jpeg_xmp_packets(&bytes));
            prop_assert_eq!(jpeg_exif_tags_bytes(&bytes), jpeg_exif_tags_bytes(&bytes));
            prop_assert_eq!(gif_xmp_packets(&bytes), gif_xmp_packets(&bytes));
            prop_assert_eq!(scan_xmp_packets(&bytes), scan_xmp_packets(&bytes));
            prop_assert_eq!(jxl_metadata_items(&bytes), jxl_metadata_items(&bytes));
            prop_assert_eq!(bmff_metadata_items(&bytes), bmff_metadata_items(&bytes));
            prop_assert_eq!(parse_tiff_tags(&bytes), parse_tiff_tags(&bytes));
            prop_assert_eq!(is_bmff_image(&bytes), is_bmff_image(&bytes));
            prop_assert_eq!(is_jxl(&bytes), is_jxl(&bytes));
        }

        #[test]
        fn prop_embedded_parsers_never_panic_on_truncated_containers(
            template in 0u8..6,
            cut_seed in 0usize..600,
            desc in prop::collection::vec(
                prop::sample::select(vec!['a', 'b', 'x', ' ', '1', '_']),
                0..20,
            ).prop_map(|v: Vec<char>| v.into_iter().collect::<String>()),
        ) {
            let xml = prop_xmp_with_desc(&desc);
            let tiff = make_tiff_le(&[(0x9003, 2, b"2024:05:18 10:14:22\0")]);
            let full: Vec<u8> = match template {
                0 => {
                    let mut payload: Vec<u8> = Vec::new();
                    payload.extend_from_slice(b"http://ns.adobe.com/xap/1.0/\0");
                    payload.extend_from_slice(xml.as_bytes());
                    let mut b = vec![0xFF, 0xD8];
                    b.extend(jpeg_app1(&payload));
                    b.extend_from_slice(&[0xFF, 0xD9]);
                    b
                }
                1 => {
                    let mut payload: Vec<u8> = Vec::new();
                    payload.extend_from_slice(b"Exif\0\0");
                    payload.extend_from_slice(&tiff);
                    let mut b = vec![0xFF, 0xD8];
                    b.extend(jpeg_app1(&payload));
                    b.extend_from_slice(&[0xFF, 0xD9]);
                    b
                }
                2 => {
                    let mut b: Vec<u8> = b"\x89PNG\r\n\x1a\n".to_vec();
                    b.extend_from_slice(&(tiff.len() as u32).to_be_bytes());
                    b.extend_from_slice(b"eXIf");
                    b.extend_from_slice(&tiff);
                    b.extend_from_slice(&[0, 0, 0, 0]);
                    b
                }
                3 => prop_gif_xmp_bytes(xml.as_bytes(), xml.len() / 2),
                4 => {
                    let mut b: Vec<u8> = Vec::new();
                    b.extend_from_slice(&12u32.to_be_bytes());
                    b.extend_from_slice(b"JXL ");
                    b.extend_from_slice(b"\x0d\x0a\x87\x0a");
                    b.extend(prop_bmff_box(b"xml ", xml.as_bytes()));
                    let mut exif_payload: Vec<u8> = Vec::new();
                    exif_payload.extend_from_slice(&4u32.to_be_bytes());
                    exif_payload.extend_from_slice(&tiff);
                    b.extend(prop_bmff_box(b"Exif", &exif_payload));
                    b
                }
                _ => {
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
                    let mut b: Vec<u8> = Vec::new();
                    b.extend_from_slice(b"RIFF");
                    b.extend_from_slice(&((4 + body.len()) as u32).to_le_bytes());
                    b.extend_from_slice(b"WEBP");
                    b.extend_from_slice(&body);
                    b
                }
            };
            let cut = cut_seed % (full.len() + 1);
            let cand = &full[..cut];
            // Deterministic and panic-free on every truncation.
            prop_assert_eq!(embedded_exif_tags_bytes(cand), embedded_exif_tags_bytes(cand));
            prop_assert_eq!(jpeg_xmp_packets(cand), jpeg_xmp_packets(cand));
            prop_assert_eq!(gif_xmp_packets(cand), gif_xmp_packets(cand));
            prop_assert_eq!(jxl_metadata_items(cand), jxl_metadata_items(cand));
            prop_assert_eq!(bmff_metadata_items(cand), bmff_metadata_items(cand));
            // A truncated GIF still yields at most a prefix of the packet.
            if template == 3 {
                for pkt in gif_xmp_packets(cand) {
                    prop_assert!(pkt.len() <= xml.len() && xml.as_bytes().starts_with(&pkt));
                }
            }
        }

        #[test]
        fn prop_jpeg_extended_xmp_reassembly_and_rejection(
            seed in any::<u32>(),
            desc in prop::collection::vec(
                prop::sample::select(vec!['a', 'b', 'c', ' ', '1', '2', '_']),
                0..32,
            ).prop_map(|v: Vec<char>| v.into_iter().collect::<String>()),
            mode in 0u8..4,
            reverse in any::<bool>(),
            rotate in 0u8..3,
        ) {
            let guid = format!("{:0>32}", format!("{:x}", seed));
            let main_xml = format!(
                r#"<x:xmpmeta xmlns:x="adobe:ns:meta/"><rdf:RDF xmlns:rdf="http://www.w3.org/1999/02/22-rdf-syntax-ns#"><rdf:Description xmlns:xmpNote="http://ns.adobe.com/xmp/note/" xmpNote:HasExtendedXMP="{}"/></rdf:RDF></x:xmpmeta>"#,
                guid
            );
            let ext_xml = prop_xmp_with_desc(&desc);
            let ext = ext_xml.as_bytes();
            let n = ext.len();
            let chunks: Vec<(u32, &[u8])> = vec![
                (0, &ext[0..n / 3]),
                ((n / 3) as u32, &ext[n / 3..2 * n / 3]),
                ((2 * n / 3) as u32, &ext[2 * n / 3..]),
            ];
            let flipped = {
                let mut g = String::with_capacity(guid.len());
                g.push(if guid.starts_with('0') { '1' } else { '0' });
                g.push_str(guid.get(1..).unwrap_or(""));
                g
            };
            let (main_packet, use_indices): (String, Vec<usize>) = match mode {
                1 => (main_xml.replace(&guid, &flipped), vec![0, 1, 2]),
                2 => (main_xml.clone(), vec![0, 2]), // gap: middle chunk dropped
                _ => (main_xml.clone(), vec![0, 1, 2]),
            };
            let mut order = use_indices.clone();
            let rot = (rotate as usize) % order.len().max(1);
            order.rotate_left(rot);
            if reverse {
                order.reverse();
            }
            let mut bytes: Vec<u8> = vec![0xFF, 0xD8];
            let mut main_payload: Vec<u8> = Vec::new();
            main_payload.extend_from_slice(b"http://ns.adobe.com/xap/1.0/\0");
            main_payload.extend_from_slice(main_packet.as_bytes());
            bytes.extend(jpeg_app1(&main_payload));
            let seg = |off: u32, chunk: &[u8]| -> Vec<u8> {
                let mut payload: Vec<u8> = Vec::new();
                payload.extend_from_slice(b"http://ns.adobe.com/xmp/extension/\0");
                payload.extend_from_slice(guid.as_bytes());
                payload.extend_from_slice(&(n as u32).to_be_bytes());
                payload.extend_from_slice(&off.to_be_bytes());
                payload.extend_from_slice(chunk);
                jpeg_app1(&payload)
            };
            for &idx in &order {
                bytes.extend(seg(chunks[idx].0, chunks[idx].1));
            }
            if mode == 3 {
                // Conflicting duplicate of chunk 0.
                let mut bad = chunks[0].1.to_vec();
                if let Some(first) = bad.first_mut() {
                    *first ^= 0xFF;
                }
                bytes.extend(seg(chunks[0].0, &bad));
            }
            bytes.extend_from_slice(&[0xFF, 0xD9]);
            let packets = jpeg_xmp_packets(&bytes);
            prop_assert!(!packets.is_empty());
            prop_assert_eq!(&packets[0], main_packet.as_bytes());
            if mode == 0 {
                prop_assert_eq!(packets.len(), 2);
                prop_assert_eq!(&packets[1], ext);
            } else {
                prop_assert_eq!(packets.len(), 1, "mode={}", mode);
            }
        }

        #[test]
        fn prop_avif_exif_and_mime_items_by_type(
            y in 1971i32..2100,
            mo in 1u32..13,
            d in 1u32..29,
            h in 0u32..24,
            mi in 0u32..60,
            se in 0u32..60,
            desc in prop::collection::vec(
                prop::sample::select(vec!['a', 'b', ' ', '1', '_']),
                0..24,
            ).prop_map(|v: Vec<char>| v.into_iter().collect::<String>()),
            exif_valid in any::<bool>(),
            mime_valid in any::<bool>(),
        ) {
            let date_str = format!("{:04}:{:02}:{:02} {:02}:{:02}:{:02}", y, mo, d, h, mi, se);
            let (bytes, exif_item, xml) = prop_avif_bytes(&date_str, &desc, exif_valid, mime_valid);
            prop_assert!(is_bmff_image(&bytes));
            let (exifs, packets) = bmff_metadata_items(&bytes);
            let tags = embedded_exif_tags_bytes(&bytes);
            if exif_valid {
                prop_assert_eq!(&exifs, &vec![exif_item.clone()]);
                prop_assert_eq!(tags.get(&0x9003).map(|s| s.as_str()), Some(date_str.as_str()));
            } else {
                prop_assert!(exifs.is_empty());
                prop_assert!(tags.is_empty());
            }
            if mime_valid {
                prop_assert_eq!(&packets, &vec![xml]);
            } else {
                prop_assert!(packets.is_empty());
            }
        }

        #[test]
        fn prop_jxl_boxes_exif_and_xmp(
            y in 1971i32..2100,
            mo in 1u32..13,
            d in 1u32..29,
            h in 0u32..24,
            mi in 0u32..60,
            se in 0u32..60,
            desc in prop::collection::vec(
                prop::sample::select(vec!['a', 'b', ' ', '1', '_']),
                0..24,
            ).prop_map(|v: Vec<char>| v.into_iter().collect::<String>()),
            exif_first in any::<bool>(),
        ) {
            let date_str = format!("{:04}:{:02}:{:02} {:02}:{:02}:{:02}", y, mo, d, h, mi, se);
            let tiff = make_tiff_le(&[(0x9003, 2, format!("{}\0", date_str).as_bytes())]);
            let mut exif_payload: Vec<u8> = Vec::new();
            exif_payload.extend_from_slice(&4u32.to_be_bytes());
            exif_payload.extend_from_slice(&tiff);
            let xml = prop_xmp_with_desc(&desc);
            let xml_box = prop_bmff_box(b"xml ", xml.as_bytes());
            let exif_box = prop_bmff_box(b"Exif", &exif_payload);
            let mut bytes: Vec<u8> = Vec::new();
            bytes.extend_from_slice(&12u32.to_be_bytes());
            bytes.extend_from_slice(b"JXL ");
            bytes.extend_from_slice(b"\x0d\x0a\x87\x0a");
            if exif_first {
                bytes.extend(exif_box);
                bytes.extend(xml_box);
            } else {
                bytes.extend(xml_box);
                bytes.extend(exif_box);
            }
            prop_assert!(is_jxl(&bytes));
            let (exifs, packets) = jxl_metadata_items(&bytes);
            prop_assert_eq!(&exifs, &vec![exif_payload]);
            prop_assert_eq!(&packets, &vec![xml.as_bytes().to_vec()]);
            let tags = embedded_exif_tags_bytes(&bytes);
            prop_assert_eq!(tags.get(&0x9003).map(|s| s.as_str()), Some(date_str.as_str()));
        }

        #[test]
        fn prop_gif_xmp_subblocks_and_no_exif(
            desc in prop::collection::vec(
                prop::sample::select(vec!['a', 'b', ' ', '1', '_']),
                0..24,
            ).prop_map(|v: Vec<char>| v.into_iter().collect::<String>()),
            split_seed in 0usize..400,
        ) {
            let xml = prop_xmp_with_desc(&desc);
            let split = split_seed % (xml.len() + 1);
            let bytes = prop_gif_xmp_bytes(xml.as_bytes(), split);
            prop_assert_eq!(gif_xmp_packets(&bytes), vec![xml.as_bytes().to_vec()]);
            prop_assert!(embedded_exif_tags_bytes(&bytes).is_empty());
        }

        #[test]
        fn prop_tiff_tags_round_trip_any_entry_order(
            y in 1971i32..2100,
            mo in 1u32..13,
            d in 1u32..29,
            word in prop::collection::vec(
                prop::sample::select(vec!['a', 'b', 'x', '1', '_']),
                1..16,
            ).prop_map(|v: Vec<char>| v.into_iter().collect::<String>()),
            reversed in any::<bool>(),
        ) {
            let date = format!("{:04}:{:02}:{:02} 01:02:03\0", y, mo, d);
            let word_z = format!("{}\0", word);
            let mut entries: Vec<(u16, u16, &[u8])> = vec![
                (0x9003, 2, date.as_bytes()),
                (272, 2, word_z.as_bytes()),
            ];
            // Leak-free trick: rebuild once in the desired order using the
            // owned strings kept alive in this scope.
            if reversed {
                entries.reverse();
            }
            let tags = parse_tiff_tags(&make_tiff_le(&entries));
            prop_assert_eq!(
                tags.get(&0x9003).map(|s| s.as_str()),
                Some(date.trim_end_matches('\0'))
            );
            prop_assert_eq!(tags.get(&272).map(|s| s.as_str()), Some(word.as_str()));
        }

        #[test]
        fn prop_ai_prompt_is_never_object_or_array(
            seed in any::<u32>(),
            kind in 0u8..5,
            word in prop::collection::vec(
                prop::sample::select(vec!['a', 'b', '1', ' ', ',', '_']),
                1..24,
            ).prop_map(|v: Vec<char>| v.into_iter().collect::<String>()),
            num in 0i64..10000,
        ) {
            let value = match kind {
                0 => json!({"choices": [{"text": word}], "seed": num}).to_string(),
                1 => json!([word, num]).to_string(),
                2 => word.clone(),
                3 => format!("{}\nNegative prompt: blurry\nSteps: {}, Seed: {}", word, num % 50, num),
                _ => json!(word).to_string(),
            };
            let path = write_tmp_png(
                &format!("propai-{}-{}.png", seed % 100_000, kind),
                &[("prompt", &value)],
            );
            let rt = prop_runtime();
            let meta = rt.block_on(extract_media_metadata(&path));
            if let Some(p) = meta.get("prompt") {
                prop_assert!(p.is_string(), "prompt must be a string, got {:?}", p);
            }
            if let Some(ai_prompt) = meta.get("ai").and_then(|a| a.get("prompt")) {
                prop_assert!(ai_prompt.is_string(), "ai.prompt must be a string, got {:?}", ai_prompt);
            }
        }

        #[test]
        fn prop_json_truthy_matches_python_truthiness(
            kind in 0u8..6,
            flag in any::<bool>(),
            n in -100i64..101,
            s in prop::collection::vec(any::<char>(), 0..8)
                .prop_map(|v: Vec<char>| v.into_iter().collect::<String>()),
            k in 0usize..3,
        ) {
            let (v, expected) = match kind {
                0 => (Value::Null, false),
                1 => (json!(flag), flag),
                2 => (json!(n), n != 0),
                3 => (json!(s.clone()), !s.is_empty()),
                4 => (json!(vec![Value::from(1); k]), k > 0),
                _ => {
                    let mut m = serde_json::Map::new();
                    for i in 0..k {
                        m.insert(format!("k{}", i), json!(1));
                    }
                    (Value::Object(m), k > 0)
                }
            };
            prop_assert_eq!(json_truthy(&v), expected, "value={:?}", v);
        }
    }
}
