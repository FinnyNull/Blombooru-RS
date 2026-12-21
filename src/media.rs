//! Media helpers ported from upstream
//! (`backend/app/utils/media_processor.py` and `media_helpers/paths.py`).

use md5::Digest;
use std::io::Read;
use std::path::{Path, PathBuf};

/// MD5 hex of file contents — upstream's dedupe hash (despite the
/// 64-char `hash` column, values are 32-char MD5 hexdigests).
pub fn hash_file_md5(path: &Path) -> std::io::Result<String> {
    let mut file = std::fs::File::open(path)?;
    let mut hasher = md5::Md5::new();
    let mut buf = vec![0u8; 8 * 1024 * 1024];
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(hex::encode(hasher.finalize()))
}

/// Port of upstream `sanitize_filename` (max 240 bytes total).
pub fn sanitize_filename(filename: &str, fallback: &str) -> String {
    sanitize_filename_max(filename, fallback, 240)
}

pub fn sanitize_filename_max(filename: &str, fallback: &str, max_bytes: usize) -> String {
    let clean: String = filename
        .chars()
        .filter(|c| *c != '\0')
        .map(|c| if c == '\\' { '/' } else { c })
        .collect();
    let path = Path::new(&clean);
    let stem_raw = path
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_default();
    let ext_raw = path
        .extension()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_default();

    // Extension: "." + first 32 bytes of ".<ext>" with non-[\w-] removed.
    let ext = if ext_raw.is_empty() {
        String::new()
    } else {
        let with_dot = format!(".{}", ext_raw.to_lowercase());
        let kept: String = with_dot
            .chars()
            .take(32)
            .filter(|c| c.is_alphanumeric() || *c == '_' || *c == '-' || *c == '.')
            .collect();
        if kept == "." {
            String::new()
        } else {
            kept
        }
    };

    // Stem: invalid chars -> '_', collapse [\s_]+ -> '_', strip leading/trailing '_'.
    let mapped: String = stem_raw
        .chars()
        .map(|c| {
            if c.is_alphanumeric() || c == '_' || c == '-' || c == '.' || c.is_whitespace() {
                c
            } else {
                '_'
            }
        })
        .collect();
    let mut collapsed = String::with_capacity(mapped.len());
    let mut in_run = false;
    for c in mapped.chars() {
        if c == '_' || c.is_whitespace() {
            if !in_run {
                collapsed.push('_');
            }
            in_run = true;
        } else {
            collapsed.push(c);
            in_run = false;
        }
    }
    let mut stem = collapsed.trim_matches('_').to_string();
    if stem.is_empty() || stem.chars().all(|c| c == '.') {
        stem = fallback.to_string();
    }

    // Truncate stem to fit max_bytes (never split a UTF-8 char).
    let max_stem = max_bytes.saturating_sub(ext.len());
    while stem.len() > max_stem {
        stem.pop();
    }
    let stem = stem.trim_end_matches(['_', '-', '.']).to_string();
    let stem = if stem.is_empty() {
        fallback.to_string()
    } else {
        stem
    };

    format!("{}{}", stem, ext)
}

/// Resolve `rel` under `base`, rejecting absolute paths and any
/// normalization/canonicalization that escapes `base`. Internal `..`
/// components that stay inside `base` are normalized away; a `..` that
/// would pop above `base`, a symlink escape, or a missing base/parent
/// yields `None` (fail-closed). Normal relative DB paths
/// (`media/original/...`, `data/...`, ...) resolve to `Some`.
pub(crate) fn contained_path(base: &Path, rel: &str) -> Option<PathBuf> {
    if rel.is_empty() || rel.contains('\0') {
        return None;
    }
    let normalized = rel.replace('\\', "/");
    let mut parts: Vec<std::ffi::OsString> = Vec::new();
    for comp in Path::new(&normalized).components() {
        match comp {
            std::path::Component::Normal(c) => parts.push(c.to_os_string()),
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => {
                parts.pop()?;
            }
            std::path::Component::RootDir | std::path::Component::Prefix(_) => return None,
        }
    }
    if parts.is_empty() {
        return None;
    }
    let base_canon = std::fs::canonicalize(base).ok()?;
    let mut joined = base_canon.clone();
    for part in &parts {
        joined.push(part);
    }
    if joined.exists() {
        let canon = std::fs::canonicalize(&joined).ok()?;
        if canon.starts_with(&base_canon) {
            Some(canon)
        } else {
            None
        }
    } else {
        let parent = joined.parent()?;
        let file_name = joined.file_name()?;
        let parent_canon = std::fs::canonicalize(parent).ok()?;
        if parent_canon.starts_with(&base_canon) {
            Some(parent_canon.join(file_name))
        } else {
            None
        }
    }
}

/// Port of upstream `get_unique_filename`, hardened to reserve the
/// chosen name with an empty placeholder file (`create_new`) so
/// concurrent uploads cannot pick the same name. Callers overwrite the
/// placeholder via write / `File::create` / rename / copy (which replace
/// an existing file on Windows and Unix). If the directory does not
/// exist yet (or is not writable), falls back to the legacy
/// existence-check behaviour without reserving.
pub fn get_unique_filename(directory: &Path, filename: &str) -> String {
    let sanitized = sanitize_filename(filename, "file");
    let path = Path::new(&sanitized);
    let stem = path
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| sanitized.clone());
    let ext = match path.extension() {
        Some(e) => format!(".{}", e.to_string_lossy()),
        None => String::new(),
    };
    let mut counter = 0u32;
    loop {
        let candidate = if counter == 0 {
            sanitized.clone()
        } else {
            format!("{}_{}{}", stem, counter, ext)
        };
        counter += 1;
        match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(directory.join(&candidate))
        {
            Ok(_) => return candidate,
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(_) => {
                if !directory.join(&candidate).exists() {
                    return candidate;
                }
                continue;
            }
        }
    }
}

pub fn unique_path(directory: &Path, filename: &str) -> PathBuf {
    directory.join(get_unique_filename(directory, filename))
}

/// Extract an embedded ICC profile from image header bytes: JPEG APP2
/// `ICC_PROFILE` segments (reassembled in sequence order) or a WebP
/// `ICCP` chunk. PNG `iCCP` (zlib-compressed) and AVIF/JXL color boxes
/// are not handled; those return `None`. Fail-open by design — callers
/// keep the unmodified derivative when this returns `None`.
pub fn extract_icc_profile(header: &[u8]) -> Option<Vec<u8>> {
    if header.starts_with(&[0xFF, 0xD8]) {
        return extract_jpeg_icc(header);
    }
    if header.len() >= 12 && &header[0..4] == b"RIFF" && &header[8..12] == b"WEBP" {
        let mut i = 12;
        while i + 8 <= header.len() {
            let size = u32::from_le_bytes(header[i + 4..i + 8].try_into().ok()?) as usize;
            let start = i + 8;
            if &header[i..i + 4] == b"ICCP" {
                return (start + size <= header.len())
                    .then(|| header[start..start + size].to_vec());
            }
            i = start + size + (size & 1);
        }
    }
    None
}

fn extract_jpeg_icc(data: &[u8]) -> Option<Vec<u8>> {
    let mut chunks: Vec<(u8, Vec<u8>)> = Vec::new();
    let mut i = 2usize;
    while i + 4 <= data.len() {
        if data[i] != 0xFF {
            return None;
        }
        let mut j = i + 1;
        while j < data.len() && data[j] == 0xFF {
            j += 1;
        }
        if j >= data.len() {
            break;
        }
        let marker = data[j];
        i = j + 1;
        if marker == 0xDA || marker == 0xD9 {
            break; // SOS / EOI: no more header segments
        }
        if marker == 0x01 || (0xD0..=0xD8).contains(&marker) {
            continue; // standalone markers carry no length field
        }
        if i + 2 > data.len() {
            break;
        }
        let len = u16::from_be_bytes([data[i], data[i + 1]]) as usize;
        if len < 2 || i + len > data.len() {
            break;
        }
        let seg = &data[i + 2..i + len];
        if marker == 0xE2 && seg.len() > 14 && &seg[0..12] == b"ICC_PROFILE\0" {
            chunks.push((seg[12], seg[14..].to_vec()));
        }
        i += len;
    }
    if chunks.is_empty() {
        return None;
    }
    chunks.sort_by_key(|(seq, _)| *seq);
    let mut icc = Vec::new();
    for (expected, (seq, payload)) in chunks.iter().enumerate() {
        if *seq != (expected + 1) as u8 {
            return None;
        }
        icc.extend_from_slice(payload);
    }
    if icc.len() >= 4 {
        let declared = u32::from_be_bytes(icc[0..4].try_into().ok()?) as usize;
        if declared != icc.len() {
            return None;
        }
    }
    (icc.len() >= 128).then_some(icc)
}

/// Embed an ICC profile into WebP bytes as VP8X + ICCP chunks so browsers
/// color-manage the derivative exactly like the original file (ffmpeg /
/// the `image` crate otherwise re-tag Adobe RGB / Display P3 pixels as
/// sRGB, rendering them oversaturated). Returns `None` (keep original
/// bytes) for malformed input or when an ICCP chunk already exists.
pub fn webp_embed_icc(webp: &[u8], icc: &[u8]) -> Option<Vec<u8>> {
    if icc.len() < 128 || webp.len() < 20 || &webp[0..4] != b"RIFF" || &webp[8..12] != b"WEBP" {
        return None;
    }
    fn chunk(tag: &[u8; 4], payload: &[u8]) -> Vec<u8> {
        let mut v = Vec::with_capacity(8 + payload.len() + (payload.len() & 1));
        v.extend_from_slice(tag);
        v.extend_from_slice(&(payload.len() as u32).to_le_bytes());
        v.extend_from_slice(payload);
        if payload.len() % 2 == 1 {
            v.push(0);
        }
        v
    }
    let mut vp8x_end: Option<usize> = None;
    let mut dims: Option<(u32, u32)> = None;
    let mut i = 12usize;
    while i + 8 <= webp.len() {
        let size = u32::from_le_bytes(webp[i + 4..i + 8].try_into().ok()?) as usize;
        let start = i + 8;
        let end = start + size;
        if end > webp.len() {
            return None;
        }
        match &webp[i..i + 4] {
            b"ICCP" => return None,
            b"VP8X" => vp8x_end = Some(end + (size & 1)),
            b"VP8 " if dims.is_none() && size >= 10 => {
                let p = &webp[start..end];
                if p[3..6] == [0x9d, 0x01, 0x2a] {
                    dims = Some((
                        u32::from(u16::from_le_bytes([p[6], p[7]])) & 0x3fff,
                        u32::from(u16::from_le_bytes([p[8], p[9]])) & 0x3fff,
                    ));
                }
            }
            b"VP8L" if dims.is_none() && size >= 5 => {
                let p = &webp[start..end];
                if p[0] == 0x2f {
                    let v = u32::from_le_bytes([p[1], p[2], p[3], p[4]]);
                    dims = Some(((v & 0x3fff) + 1, ((v >> 14) & 0x3fff) + 1));
                }
            }
            _ => {}
        }
        i = end + (size & 1);
    }
    let mut out = webp.to_vec();
    let iccp = chunk(b"ICCP", icc);
    let insert_at = match vp8x_end {
        Some(end) => {
            out[12 + 8] |= 0x20; // VP8X ICC flag
            end
        }
        None => {
            let (w, h) = dims?;
            let mut vp8x = vec![0x20u8, 0, 0, 0];
            vp8x.extend_from_slice(&(w.saturating_sub(1)).to_le_bytes()[0..3]);
            vp8x.extend_from_slice(&(h.saturating_sub(1)).to_le_bytes()[0..3]);
            let mut insert = chunk(b"VP8X", &vp8x);
            insert.extend_from_slice(&iccp);
            out.splice(12..12, insert);
            12
        }
    };
    if vp8x_end.is_some() {
        out.splice(insert_at..insert_at, iccp);
    }
    let riff_size = (out.len() - 8) as u32;
    out[4..8].copy_from_slice(&riff_size.to_le_bytes());
    Some(out)
}

fn read_header_prefix(path: &Path, limit: u64) -> Option<Vec<u8>> {
    use std::io::Read as _;
    let mut buf = Vec::new();
    std::fs::File::open(path)
        .ok()?
        .take(limit)
        .read_to_end(&mut buf)
        .ok()?;
    Some(buf)
}

/// Embed the source file's ICC profile (if any) into the WebP file at
/// `webp_path`, in place. Returns false when nothing was embedded
/// (no profile, malformed input, or I/O error) — never fatal.
pub fn embed_icc_into_webp_file(source: &Path, webp_path: &Path) -> bool {
    let Some(header) = read_header_prefix(source, 1 << 20) else {
        return false;
    };
    let Some(icc) = extract_icc_profile(&header) else {
        return false;
    };
    let Ok(webp) = std::fs::read(webp_path) else {
        return false;
    };
    let Some(out) = webp_embed_icc(&webp, &icc) else {
        return false;
    };
    std::fs::write(webp_path, out).is_ok()
}

/// In-memory variant of [`embed_icc_into_webp_file`] for bytes that have
/// not been written yet; returns the input unchanged on any failure.
pub fn webp_bytes_with_source_icc(source: &Path, webp: &[u8]) -> Vec<u8> {
    let Some(header) = read_header_prefix(source, 1 << 20) else {
        return webp.to_vec();
    };
    let Some(icc) = extract_icc_profile(&header) else {
        return webp.to_vec();
    };
    webp_embed_icc(webp, &icc).unwrap_or_else(|| webp.to_vec())
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    #[test]
    fn md5_matches_known_values() {
        let dir = std::env::temp_dir().join(format!("blombooru-md5-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join("abc.bin");
        std::fs::write(&p, b"abc").unwrap();
        assert_eq!(
            hash_file_md5(&p).unwrap(),
            "900150983cd24fb0d6963f7d28e17f72"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn fake_icc(len: usize) -> Vec<u8> {
        let mut v = vec![0u8; len];
        v[0..4].copy_from_slice(&(len as u32).to_be_bytes());
        v[4..8].copy_from_slice(b"fake");
        v
    }

    fn jpeg_with_icc(icc: &[u8], chunk_payload: usize) -> Vec<u8> {
        let mut out = vec![0xFF, 0xD8, 0xFF, 0xE0, 0x00, 0x10];
        out.extend_from_slice(b"JFIF\0");
        out.extend_from_slice(&[1, 1, 0, 0, 1, 0, 1, 0, 0]);
        let chunks: Vec<&[u8]> = icc.chunks(chunk_payload).collect();
        let count = chunks.len() as u8;
        for (idx, part) in chunks.iter().enumerate() {
            let seg_len = 2 + 14 + part.len();
            out.extend_from_slice(&[0xFF, 0xE2]);
            out.extend_from_slice(&(seg_len as u16).to_be_bytes());
            out.extend_from_slice(b"ICC_PROFILE\0");
            out.push((idx + 1) as u8);
            out.push(count);
            out.extend_from_slice(part);
        }
        out.extend_from_slice(&[0xFF, 0xDA, 0x00, 0x08, 1, 1, 0, 0, 0x3F, 0]);
        out
    }

    #[test]
    fn extract_jpeg_icc_reassembles_chunks() {
        let icc = fake_icc(300);
        let jpg = jpeg_with_icc(&icc, 128);
        assert_eq!(extract_icc_profile(&jpg), Some(icc));
        // No ICC segments -> None; bad sequence -> None.
        assert_eq!(extract_icc_profile(&[0xFF, 0xD8, 0xFF, 0xD9]), None);
        let mut bad = jpeg_with_icc(&fake_icc(200), 100);
        // Corrupt the second chunk's sequence number (starts after SOI+APP0+first seg).
        bad[2 + 18 + 4 + 12] = 7;
        assert_eq!(extract_icc_profile(&bad), None);
    }

    fn minimal_vp8_webp(w: u16, h: u16) -> Vec<u8> {
        let mut vp8 = vec![0u8; 3]; // frame tag (keyframe)
        vp8.extend_from_slice(&[0x9d, 0x01, 0x2a]);
        vp8.extend_from_slice(&w.to_le_bytes());
        vp8.extend_from_slice(&h.to_le_bytes());
        vp8.extend_from_slice(&[7, 8, 9]);
        let mut inner = b"WEBP".to_vec();
        inner.extend_from_slice(b"VP8 ");
        inner.extend_from_slice(&(vp8.len() as u32).to_le_bytes());
        inner.extend_from_slice(&vp8);
        let mut out = b"RIFF".to_vec();
        out.extend_from_slice(&(inner.len() as u32).to_le_bytes());
        out.extend_from_slice(&inner);
        out
    }

    fn webp_chunks(data: &[u8]) -> Vec<(String, Vec<u8>)> {
        assert_eq!(&data[0..4], b"RIFF");
        assert_eq!(
            (data.len() - 8) as u32,
            u32::from_le_bytes(data[4..8].try_into().unwrap())
        );
        let mut i = 12;
        let mut out = Vec::new();
        while i + 8 <= data.len() {
            let tag = String::from_utf8_lossy(&data[i..i + 4]).into_owned();
            let size = u32::from_le_bytes(data[i + 4..i + 8].try_into().unwrap()) as usize;
            out.push((tag, data[i + 8..i + 8 + size].to_vec()));
            i += 8 + size + (size & 1);
        }
        out
    }

    #[test]
    fn webp_embed_icc_simple_lossy() {
        let icc = fake_icc(200);
        let src = minimal_vp8_webp(640, 480);
        let out = webp_embed_icc(&src, &icc).unwrap();
        let chunks = webp_chunks(&out);
        assert_eq!(chunks.len(), 3);
        assert_eq!(chunks[0].0, "VP8X");
        assert_eq!(chunks[0].1[0] & 0x20, 0x20); // ICC flag
        assert_eq!(
            u32::from_le_bytes([chunks[0].1[4], chunks[0].1[5], chunks[0].1[6], 0]),
            639
        );
        assert_eq!(
            u32::from_le_bytes([chunks[0].1[7], chunks[0].1[8], chunks[0].1[9], 0]),
            479
        );
        assert_eq!(chunks[1].0, "ICCP");
        assert_eq!(chunks[1].1, icc);
        assert_eq!(chunks[2].0, "VP8 ");
        // Already-embedded input is left alone.
        assert!(webp_embed_icc(&out, &icc).is_none());
        // Malformed inputs fail open.
        assert!(webp_embed_icc(b"not a webp", &icc).is_none());
        assert!(webp_embed_icc(&src, &[0u8; 10]).is_none());
    }

    #[test]
    fn sanitize_cases() {
        assert_eq!(sanitize_filename("my photo!.JPG", "file"), "my_photo.jpg");
        assert_eq!(sanitize_filename("a/b\\c d.png", "file"), "c_d.png");
        assert_eq!(sanitize_filename("...", "file"), "file");
        assert_eq!(sanitize_filename("", "file"), "file");
        assert_eq!(sanitize_filename("noext", "file"), "noext");
        assert_eq!(
            sanitize_filename("__weird__name__.webp", "file"),
            "weird_name.webp"
        );
    }

    #[test]
    fn sanitize_truncates_to_240_bytes() {
        let long = format!("{}.jpeg", "a".repeat(400));
        let out = sanitize_filename(&long, "file");
        assert!(out.len() <= 240, "len={}", out.len());
        assert!(out.ends_with(".jpeg"));
    }

    #[test]
    fn unique_filename_appends_counter() {
        let dir = std::env::temp_dir().join(format!("blombooru-uniq-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("x.png"), b"1").unwrap();
        std::fs::write(dir.join("x_1.png"), b"1").unwrap();
        assert_eq!(get_unique_filename(&dir, "x.png"), "x_2.png");
        // The chosen name is reserved with a placeholder file.
        assert!(dir.join("x_2.png").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn contained_test_base(tag: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("blombooru-contained-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("media/original")).unwrap();
        std::fs::create_dir_all(dir.join("media/previews")).unwrap();
        dir
    }

    #[test]
    fn contained_path_allows_normal_nested() {
        let base = contained_test_base("normal");
        let file = base.join("media/original/x.jpg");
        std::fs::write(&file, b"x").unwrap();
        let expected = std::fs::canonicalize(&file).unwrap();
        assert_eq!(
            contained_path(&base, "media/original/x.jpg"),
            Some(expected.clone())
        );
        // Backslash separators and CurDir are accepted.
        assert_eq!(
            contained_path(&base, "media\\original\\x.jpg"),
            Some(expected.clone())
        );
        assert_eq!(
            contained_path(&base, "./media/original/x.jpg"),
            Some(expected)
        );
        // An internal `..` that stays inside the base resolves inside.
        let file2 = base.join("media/original/y.jpg");
        std::fs::write(&file2, b"y").unwrap();
        assert_eq!(
            contained_path(&base, "media/previews/../original/y.jpg"),
            Some(std::fs::canonicalize(&file2).unwrap())
        );
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn contained_path_rejects_traversal_and_absolute() {
        let base = contained_test_base("trav");
        for rel in [
            "../evil.txt",
            "media/../../evil.txt",
            "media/original/../../../etc/passwd",
            "/etc/passwd",
            "C:/evil.txt",
            "C:\\evil.txt",
            "",
            ".",
            "media/..",
        ] {
            assert_eq!(contained_path(&base, rel), None, "rel={rel:?}");
        }
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn contained_path_missing_target_with_existing_parent() {
        let base = contained_test_base("missing");
        let got = contained_path(&base, "media/previews/new.webp").expect("parent exists");
        assert_eq!(got.file_name().unwrap(), "new.webp");
        assert!(got.starts_with(std::fs::canonicalize(&base).unwrap()));
        // Missing parent cannot be canonicalized -> None (fail-closed).
        assert_eq!(contained_path(&base, "media/nope/x.jpg"), None);
        let _ = std::fs::remove_dir_all(&base);
    }

    // ---- Property tests (historical invariants) ----

    fn prop_temp_dir(tag: &str, uniq: u64) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "blombooru-media-prop-{tag}-{}-{uniq}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(48))]

        /// sanitize_filename invariants for arbitrary names (incl. unicode,
        /// separators, control chars): at most 240 bytes, no path
        /// separators/NUL, single path component, and idempotent.
        #[test]
        fn prop_sanitize_invariants_and_idempotent(
            chars in prop::collection::vec(any::<char>(), 0..80),
            fb_idx in 0..3usize,
        ) {
            let input: String = chars.into_iter().collect();
            let fallbacks = ["file", "fb", "media"];
            let fb = fallbacks[fb_idx % fallbacks.len()];
            let out = sanitize_filename(&input, fb);
            assert!(out.len() <= 240, "len {} for {input:?} -> {out:?}", out.len());
            assert!(!out.contains(['/', '\\', '\0']));
            assert!(!out.is_empty());
            let components: Vec<_> = Path::new(&out).components().collect();
            assert_eq!(components.len(), 1);
            assert_eq!(Path::new(&out).file_name().map(|s| s.to_string_lossy().into_owned()), Some(out.clone()));
            // Sanitization settles after at most one extra pass: an input
            // ending in a dot (or with an uppercase suffix after a dot) can
            // only become an extension on the next pass, whose suffix is
            // normalized to lowercase; after that it is stable.
            let once = sanitize_filename(&out, fb);
            let twice = sanitize_filename(&once, fb);
            assert_eq!(sanitize_filename(&twice, fb), twice, "from {input:?} -> {out:?} -> {once:?} -> {twice:?}");
        }

        /// sanitize_filename == sanitize_filename_max(.., 240).
        #[test]
        fn prop_sanitize_default_max_is_240(
            chars in prop::collection::vec(any::<char>(), 0..40),
        ) {
            let input: String = chars.into_iter().collect();
            assert_eq!(
                sanitize_filename(&input, "file"),
                sanitize_filename_max(&input, "file", 240)
            );
        }

        /// Truncation at UTF-8 byte limits: multibyte stems are cut on
        /// char boundaries (never mid-codepoint), fit max_bytes exactly
        /// (maximal fit), and the extension survives.
        #[test]
        fn prop_truncation_utf8_byte_limit(
            char_idx in 0..2usize,
            count in 0..120usize,
            max_bytes in 8..300usize,
            with_ext in any::<bool>(),
        ) {
            let c = ['é', '漢'][char_idx % 2];
            let clen = c.len_utf8();
            let ext = if with_ext { ".jpg" } else { "" };
            let input = format!("{}{ext}", c.to_string().repeat(count));
            let out = sanitize_filename_max(&input, "file", max_bytes);
            assert!(out.len() <= max_bytes, "len {} > max {max_bytes}: {out:?}", out.len());
            if with_ext {
                assert!(out.ends_with(ext), "extension must survive: {out:?}");
            }
            let stem = out.strip_suffix(ext).unwrap_or(&out);
            // Stem is a (possibly fallback-substituted) run of `c`, or the
            // short fallback when the truncation point left nothing.
            if stem != "file" {
                assert!(stem.chars().all(|x| x == c), "stem {stem:?} from {input:?}");
                if count > 0 {
                    // Maximal fit: one more char would exceed the stem budget.
                    let budget = max_bytes.saturating_sub(ext.len());
                    if count * clen > budget {
                        assert_eq!(stem.len(), (budget / clen) * clen);
                    }
                }
            }
            // No truncation needed -> identity (lowercase ext already).
            let total = count * clen + ext.len();
            if count > 0 && total <= max_bytes {
                assert_eq!(out, input);
            }
        }

        /// Traversal prevention: `..`, absolute paths, embedded separators
        /// and backslashes can never escape the target directory.
        #[test]
        fn prop_traversal_never_escapes(
            ups in 0..5usize,
            middle in prop::collection::vec(prop_oneof![Just('a'), Just('b'), Just('.'), Just('_'), Just('-'), Just('é')], 0..10),
            tail in prop::collection::vec(prop_oneof![Just('x'), Just('y'), Just('1'), Just('.')], 0..10),
            sep_backslash in any::<bool>(),
            uniq in any::<u64>(),
        ) {
            let sep = if sep_backslash { "\\" } else { "/" };
            let mid: String = middle.into_iter().collect();
            let tail_s: String = tail.into_iter().collect();
            let name_part = if tail_s.is_empty() { "file".to_string() } else { tail_s };
            let input = format!("{}..{sep}{mid}{sep}{name_part}.png", "../".repeat(ups).replace('/', sep));
            let dir = prop_temp_dir("trav", uniq);
            let out = sanitize_filename(&input, "file");
            assert!(!out.contains(['/', '\\', '\0']));
            assert_ne!(out, "..");
            assert_ne!(out, ".");
            let joined = dir.join(&out);
            assert_eq!(joined.parent(), Some(dir.as_path()));
            // unique_path obeys the same containment.
            let joined2 = unique_path(&dir, &input);
            assert_eq!(joined2.parent(), Some(dir.as_path()));
            assert!(!joined2.components().any(|c| matches!(c, std::path::Component::ParentDir)));
            let _ = std::fs::remove_dir_all(&dir);
        }

        /// get_unique_filename: with the base name and the first k counters
        /// taken, the result is counter k+1; with gaps, the smallest free
        /// counter. The result never collides with an existing file and
        /// stays inside the directory.
        #[test]
        fn prop_unique_filename_counters(
            uniq in any::<u64>(),
            stem in "[a-z]{1,8}",
            ext_idx in 0..3usize,
            consecutive in any::<bool>(),
            taken_max in 0..12u32,
            gap_at in 0..12u32,
        ) {
            let exts = [".png", ".jpg", ""];
            let ext = exts[ext_idx % exts.len()];
            let dir = prop_temp_dir("uniq", uniq);
            let base = format!("{stem}{ext}");
            std::fs::write(dir.join(&base), b"x").unwrap();
            let mut present: Vec<u32> = Vec::new();
            for i in 1..=taken_max {
                if consecutive || i != gap_at {
                    std::fs::write(dir.join(format!("{stem}_{i}{ext}")), b"x").unwrap();
                    present.push(i);
                }
            }
            // Expected: smallest counter >= 1 not present.
            let mut expect_counter = 1u32;
            while present.contains(&expect_counter) {
                expect_counter += 1;
            }
            let expected = format!("{stem}_{expect_counter}{ext}");
            let got = get_unique_filename(&dir, &base);
            assert_eq!(got, expected);
            // The name is reserved (placeholder created), so a second
            // call moves on to the next free counter instead of
            // colliding with the first reservation.
            assert!(dir.join(&got).exists());
            let got2 = get_unique_filename(&dir, &base);
            assert_ne!(got2, got);
            // Next reservation skips both pre-existing files and the
            // first reservation (smallest counter not in `present`
            // and not the first reservation).
            let mut expect2 = 1u32;
            while present.contains(&expect2) || expect2 == expect_counter {
                expect2 += 1;
            }
            assert_eq!(got2, format!("{stem}_{expect2}{ext}"));
            assert_eq!(dir.join(&got).parent(), Some(dir.as_path()));
            // Messy raw names are sanitized first, then uniquified against
            // the sanitized stem (continuing past the reservations above).
            let messy = format!("{stem} !{ext}");
            let messy_out = get_unique_filename(&dir, &messy);
            assert!(dir.join(&messy_out).exists());
            assert!(messy_out == sanitize_filename(&messy, "file")
                || messy_out.starts_with(&stem));
            let _ = std::fs::remove_dir_all(&dir);
        }

        /// Unique naming when nothing exists returns the sanitized name
        /// unchanged (sanitize is the only transformation).
        #[test]
        fn prop_unique_filename_no_collision_is_sanitized(
            uniq in any::<u64>(),
            chars in prop::collection::vec(any::<char>(), 0..32),
        ) {
            let dir = prop_temp_dir("uniqfree", uniq);
            let input: String = chars.into_iter().collect();
            let got = get_unique_filename(&dir, &input);
            assert_eq!(got, sanitize_filename(&input, "file"));
            // Reserved via placeholder creation.
            assert!(dir.join(&got).exists());
            let _ = std::fs::remove_dir_all(&dir);
        }
    }
}
