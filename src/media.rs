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

/// Port of upstream `get_unique_filename`.
pub fn get_unique_filename(directory: &Path, filename: &str) -> String {
    let sanitized = sanitize_filename(filename, "file");
    if !directory.join(&sanitized).exists() {
        return sanitized;
    }
    let path = Path::new(&sanitized);
    let stem = path
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| sanitized.clone());
    let ext = match path.extension() {
        Some(e) => format!(".{}", e.to_string_lossy()),
        None => String::new(),
    };
    let mut counter = 1u32;
    loop {
        let candidate = format!("{}_{}{}", stem, counter, ext);
        if !directory.join(&candidate).exists() {
            return candidate;
        }
        counter += 1;
    }
}

pub fn unique_path(directory: &Path, filename: &str) -> PathBuf {
    directory.join(get_unique_filename(directory, filename))
}

#[cfg(test)]
mod tests {
    use super::*;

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
        let _ = std::fs::remove_dir_all(&dir);
    }
}
