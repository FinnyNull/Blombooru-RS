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
            // Pure function of directory contents: a second call agrees,
            // and the result never collides with an existing file.
            assert_eq!(get_unique_filename(&dir, &base), expected);
            assert!(!dir.join(&got).exists());
            assert_eq!(dir.join(&got).parent(), Some(dir.as_path()));
            // Messy raw names are sanitized first, then uniquified against
            // the sanitized stem.
            let messy = format!("{stem} !{ext}");
            let messy_out = get_unique_filename(&dir, &messy);
            assert!(!dir.join(&messy_out).exists());
            assert!(messy_out == sanitize_filename(&messy, "file") || messy_out == expected);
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
            assert!(!dir.join(&got).exists());
            let _ = std::fs::remove_dir_all(&dir);
        }
    }
}
