//! Legacy-compatible auth primitives (upstream `backend/app/auth.py`).
//!
//! - Passwords: PBKDF2-HMAC-SHA256. New hashes use
//!   `v2$600000$<salt_hex>$<hash_hex>`; legacy `<salt_hex>$<hash_hex>`
//!   (100_000 iterations) still verifies. The salt passed to PBKDF2 is the
//!   UTF-8 bytes of the 64-char hex salt string (not the raw random bytes).
//! - Sessions: HS256 JWTs, payload `{"sub": username, "exp": unix,
//!   "ver": token_version}`. Tokens without `ver` (legacy) decode as ver 0.
//! - API keys: stored as `sha256("blom_…")` hex.

use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine as _};
use hmac::{Hmac, Mac};
use pbkdf2::pbkdf2;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

/// Legacy PBKDF2 iteration count (upstream format, still accepted on verify).
pub const PBKDF2_ITERATIONS: u32 = 100_000;
/// Iteration count for new `v2$…` password hashes.
pub const PBKDF2_V2_ITERATIONS: u32 = 600_000;
/// Upper bound accepted for a stored v2 iteration count (defence against a
/// corrupted/hostile stored hash pinning the login path for minutes).
const PBKDF2_V2_MAX_ITERATIONS: u32 = 2_000_000;
pub const ACCESS_TOKEN_EXPIRE_MINUTES: i64 = 43_200; // 30 days

/// Fixed dummy stored hash (salt = 64 `'0'` chars, password is the literal
/// `dummy-password-for-timing-equalization`, 600k iterations) used to spend
/// equivalent PBKDF2 time on the unknown-username login path.
const DUMMY_PASSWORD_HASH: &str = "v2$600000$0000000000000000000000000000000000000000000000000000000000000000$e51faa9edd5c7c8fa20e5b10313b29e147cec81126b2073346c81672699e672d";

fn random_bytes(n: usize) -> Vec<u8> {
    let mut buf = vec![0u8; n];
    getrandom::getrandom(&mut buf).expect("OS RNG unavailable");
    buf
}

fn random_hex(n: usize) -> String {
    hex::encode(random_bytes(n))
}

fn ct_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (x, y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

/// Hash a password in the v2 format: `v2$600000$<salt_hex>$<hash_hex>`.
pub fn hash_password(password: &str) -> String {
    let salt = random_hex(32); // 64 hex chars, as upstream secrets.token_hex(32)
    let mut out = [0u8; 32];
    let _ = pbkdf2::<Hmac<Sha256>>(
        password.as_bytes(),
        salt.as_bytes(),
        PBKDF2_V2_ITERATIONS,
        &mut out,
    );
    format!("v2${}${}${}", PBKDF2_V2_ITERATIONS, salt, hex::encode(out))
}

/// Parse a stored hash into `(iterations, salt, expected_hex)`: v2 hashes
/// carry their iteration count; legacy `<salt>$<hash>` implies 100_000.
fn parse_password_hash(stored: &str) -> Option<(u32, &str, &str)> {
    if let Some(rest) = stored.strip_prefix("v2$") {
        let (iter_s, rest) = rest.split_once('$')?;
        let iterations: u32 = iter_s.parse().ok()?;
        if iterations == 0 || iterations > PBKDF2_V2_MAX_ITERATIONS {
            return None;
        }
        let (salt, expected_hex) = rest.split_once('$')?;
        if salt.is_empty() || expected_hex.is_empty() {
            return None;
        }
        Some((iterations, salt, expected_hex))
    } else {
        let (salt, expected_hex) = stored.split_once('$')?;
        Some((PBKDF2_ITERATIONS, salt, expected_hex))
    }
}

/// Verify a plaintext password against a stored hash in either the legacy
/// upstream format (`<salt>$<hash>`, 100k iterations) or v2
/// (`v2$<iterations>$<salt>$<hash>`).
pub fn verify_password(plain: &str, stored: &str) -> bool {
    let Some((iterations, salt, expected_hex)) = parse_password_hash(stored) else {
        return false;
    };
    let Ok(expected) = hex::decode(expected_hex) else {
        return false;
    };
    let mut out = [0u8; 32];
    let _ = pbkdf2::<Hmac<Sha256>>(plain.as_bytes(), salt.as_bytes(), iterations, &mut out);
    ct_eq(&out, &expected)
}

/// True when `stored` is not a current-strength v2 hash (legacy format or a
/// lower v2 iteration count) and should be transparently upgraded on login.
pub fn password_hash_needs_upgrade(stored: &str) -> bool {
    match parse_password_hash(stored) {
        Some((iterations, _, _)) => !stored.starts_with("v2$") || iterations < PBKDF2_V2_ITERATIONS,
        None => true,
    }
}

/// Run a real PBKDF2 verification against a fixed dummy hash and discard the
/// result, so the unknown-username login path costs the same as a genuine
/// password check (no user-enumeration timing oracle).
pub fn verify_password_dummy(plain: &str) {
    let _ = verify_password(plain, DUMMY_PASSWORD_HASH);
}

// ----- blocking-pool wrappers -------------------------------------------------
// PBKDF2 at 600k iterations takes hundreds of milliseconds: it must never run
// on a Tokio worker thread.

/// [`hash_password`] on the blocking pool.
pub async fn hash_password_async(password: String) -> String {
    let fallback = password.clone();
    match tokio::task::spawn_blocking(move || hash_password(&password)).await {
        Ok(hash) => hash,
        // Only on panic/cancellation of the blocking task.
        Err(_) => hash_password(&fallback),
    }
}

/// [`verify_password`] on the blocking pool.
pub async fn verify_password_async(plain: String, stored: String) -> bool {
    tokio::task::spawn_blocking(move || verify_password(&plain, &stored))
        .await
        .unwrap_or(false)
}

/// [`verify_password_dummy`] on the blocking pool.
pub async fn verify_password_dummy_async(plain: String) {
    let _ = tokio::task::spawn_blocking(move || verify_password_dummy(&plain)).await;
}

// ----- token-version lookup cache --------------------------------------------

const TOKEN_VERSION_TTL: Duration = Duration::from_secs(5);
const TOKEN_VERSION_MAX_ENTRIES: usize = 1024;

fn token_version_cache() -> &'static Mutex<HashMap<String, (i32, Instant)>> {
    static CACHE: OnceLock<Mutex<HashMap<String, (i32, Instant)>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

/// Current `token_version` for a user, cached for a few seconds. The
/// per-request revocation check would otherwise cost a database round-trip on
/// every authenticated request. Credential changes bump the version and call
/// [`invalidate_token_version_cache`], so revocation is immediate in-process;
/// the short TTL bounds staleness across processes.
pub async fn current_token_version(pool: &sqlx::PgPool, username: &str) -> Option<i32> {
    if let Ok(cache) = token_version_cache().lock() {
        if let Some((version, at)) = cache.get(username) {
            if at.elapsed() < TOKEN_VERSION_TTL {
                return Some(*version);
            }
        }
    }
    let row: Option<(i32,)> = sqlx::query_as(
        "SELECT COALESCE(token_version, 0) FROM blombooru_users WHERE username = $1",
    )
    .bind(username)
    .fetch_optional(pool)
    .await
    .ok()
    .flatten();
    let (version,) = row?;
    if let Ok(mut cache) = token_version_cache().lock() {
        if cache.len() >= TOKEN_VERSION_MAX_ENTRIES {
            cache.retain(|_, (_, at)| at.elapsed() < TOKEN_VERSION_TTL);
            if cache.len() >= TOKEN_VERSION_MAX_ENTRIES {
                cache.clear();
            }
        }
        cache.insert(username.to_string(), (version, Instant::now()));
    }
    Some(version)
}

/// Drop cached token versions after a credential change (password reset,
/// explicit session revocation).
pub fn invalidate_token_version_cache() {
    if let Ok(mut cache) = token_version_cache().lock() {
        cache.clear();
    }
}

/// Generate a one-time password-reset token (64 hex chars, 256 bits).
pub(crate) fn generate_reset_token() -> String {
    random_hex(32)
}

/// Hash a reset token for storage/comparison: plain SHA-256 hex. The token
/// itself is high-entropy, so a fast hash is appropriate (unlike passwords).
pub(crate) fn hash_reset_token(token: &str) -> String {
    hex::encode(Sha256::digest(token.as_bytes()))
}

/// Constant-time check of a candidate reset token against its stored hash.
pub(crate) fn verify_reset_token(token: &str, stored_hash_hex: &str) -> bool {
    ct_eq(
        hash_reset_token(token).as_bytes(),
        stored_hash_hex.as_bytes(),
    )
}

fn sign(secret: &str, data: &str) -> Vec<u8> {
    let mut mac = Hmac::<Sha256>::new_from_slice(secret.as_bytes()).expect("HMAC accepts any key");
    mac.update(data.as_bytes());
    mac.finalize().into_bytes().to_vec()
}

/// Create an HS256 JWT with `sub`, `exp` and token-version (`ver`) claims.
/// Callers issuing session tokens must pass the user's current
/// `token_version` (see `create_token_with_version`).
pub fn create_token_with_version(
    username: &str,
    secret: &str,
    expires_at_unix: i64,
    version: i64,
) -> String {
    let header = URL_SAFE_NO_PAD.encode(br#"{"alg":"HS256","typ":"JWT"}"#);
    let payload_obj = json!({"sub": username, "exp": expires_at_unix, "ver": version});
    let payload = URL_SAFE_NO_PAD.encode(serde_json::to_vec(&payload_obj).unwrap());
    let unsigned = format!("{}.{}", header, payload);
    let sig = URL_SAFE_NO_PAD.encode(sign(secret, &unsigned));
    format!("{}.{}", unsigned, sig)
}

/// Create an HS256 JWT with version 0 (legacy-compatible helper for
/// non-session callers/tests; the login path uses
/// [`create_token_with_version`] with the user's DB `token_version`).
#[allow(dead_code)]
pub fn create_token(username: &str, secret: &str, expires_at_unix: i64) -> String {
    create_token_with_version(username, secret, expires_at_unix, 0)
}

/// Verify an HS256 JWT; returns `(sub, ver)` if valid and unexpired at
/// `now`. A missing `ver` claim (legacy tokens) decodes as 0; a present but
/// non-integer or negative `ver` is rejected.
#[allow(dead_code)]
pub fn decode_token_with_version(
    token: &str,
    secret: &str,
    now_unix: i64,
) -> Option<(String, i64)> {
    let mut parts = token.split('.');
    let header = parts.next()?;
    let payload = parts.next()?;
    let signature = parts.next()?;
    if parts.next().is_some() {
        return None;
    }
    let header_val: Value = serde_json::from_slice(&URL_SAFE_NO_PAD.decode(header).ok()?).ok()?;
    if header_val.get("alg").and_then(Value::as_str) != Some("HS256") {
        return None;
    }
    let given_sig = URL_SAFE_NO_PAD.decode(signature).ok()?;
    if !ct_eq(
        &sign(secret, &format!("{}.{}", header, payload)),
        &given_sig,
    ) {
        return None;
    }
    let claims: Value = serde_json::from_slice(&URL_SAFE_NO_PAD.decode(payload).ok()?).ok()?;
    let exp = claims.get("exp").and_then(Value::as_i64)?;
    if exp <= now_unix {
        return None;
    }
    let sub = claims.get("sub").and_then(Value::as_str)?.to_string();
    let ver = match claims.get("ver") {
        None => 0,
        Some(v) => v.as_i64()?,
    };
    if ver < 0 {
        return None;
    }
    Some((sub, ver))
}

/// Verify an HS256 JWT; returns the `sub` claim if valid and unexpired at
/// `now` (version-agnostic wrapper kept for existing callers; gates that
/// enforce revocation use [`decode_token_with_version`]).
#[allow(dead_code)]
pub fn decode_token(token: &str, secret: &str, now_unix: i64) -> Option<String> {
    decode_token_with_version(token, secret, now_unix).map(|(sub, _)| sub)
}

/// Upstream API keys: `blom_` + 43-char urlsafe token (32 random bytes).
// Used by admin API-key endpoints in P2.
#[allow(dead_code)]
pub fn generate_api_key() -> String {
    format!("blom_{}", URL_SAFE_NO_PAD.encode(random_bytes(32)))
}

/// Stored form of an API key: sha256 hex.
// Used by API-key auth in P1/P2.
#[allow(dead_code)]
pub fn hash_api_key(key: &str) -> String {
    let mut h = Sha256::new();
    h.update(key.as_bytes());
    hex::encode(h.finalize())
}

/// New `secret_key` for settings.json: 32 random bytes as hex (upstream uses
/// `os.urandom(32).hex()`), only generated on fresh installs.
pub fn generate_secret_key() -> String {
    random_hex(32)
}

pub fn now_unix() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    // Generated with Python hashlib/hmac replicating upstream auth.py exactly:
    // salt = "ab" * 32, password = "correct horse battery staple", 100k iterations.
    fn stored_vector() -> String {
        format!(
            "{}${}",
            "ab".repeat(32),
            "7b77476caee6a6ef96db0f4e9fb3b8595c21791ba6c3124e2dc9bae79adfa30f"
        )
    }
    const JWT: &str = "eyJhbGciOiJIUzI1NiIsInR5cCI6IkpXVCJ9.eyJzdWIiOiJhZG1pbiIsImV4cCI6MjAwMDAwMDAwMH0.lBiFUjqoEa8vykGxV3QnE_fMTiqVo7dq8O8UnMAszjo";

    #[test]
    fn verify_password_matches_python_vector() {
        let stored = stored_vector();
        assert!(verify_password("correct horse battery staple", &stored));
        assert!(!verify_password("wrong password", &stored));
        assert!(!verify_password("correct horse battery staple", "garbage"));
    }

    #[test]
    fn hash_password_roundtrip_uses_v2_format() {
        let stored = hash_password("hunter2-hunter2");
        let parts: Vec<&str> = stored.split('$').collect();
        assert_eq!(parts.len(), 4);
        assert_eq!(parts[0], "v2");
        assert_eq!(parts[1], "600000");
        assert_eq!(parts[2].len(), 64);
        assert_eq!(parts[3].len(), 64);
        assert!(verify_password("hunter2-hunter2", &stored));
        assert!(!password_hash_needs_upgrade(&stored));
        assert!(password_hash_needs_upgrade(&stored_vector()));
    }

    #[test]
    fn verify_password_v2_vector_and_dummy() {
        // PBKDF2-HMAC-SHA256, salt = "ab" * 32, 600k iterations.
        let stored = format!(
            "v2$600000${}$7926445b69ec4e0773796b883ac4963b993a5f8746bacf046e512d7a9634fa00",
            "ab".repeat(32)
        );
        assert!(verify_password("correct horse battery staple", &stored));
        assert!(!verify_password("wrong password", &stored));
        // Dummy constant is a well-formed v2 hash of its fixed password and
        // rejects others (verify_password_dummy discards the result).
        assert!(verify_password(
            "dummy-password-for-timing-equalization",
            DUMMY_PASSWORD_HASH
        ));
        assert!(!verify_password("anything-else", DUMMY_PASSWORD_HASH));
        verify_password_dummy("anything-else");
    }

    #[test]
    fn reset_token_hash_and_verify() {
        let token = generate_reset_token();
        assert_eq!(token.len(), 64);
        assert!(token.chars().all(|c| c.is_ascii_hexdigit()));
        let stored = hash_reset_token(&token);
        assert_eq!(stored.len(), 64);
        assert_ne!(stored, token);
        assert!(verify_reset_token(&token, &stored));
        assert!(!verify_reset_token("wrong-token", &stored));
        assert!(!verify_reset_token("", &stored));
        assert!(!verify_reset_token(&token, "garbage"));
        assert_ne!(generate_reset_token(), generate_reset_token());
    }

    #[test]
    fn token_version_claim_roundtrip_and_legacy() {
        let t = create_token_with_version("alice", "s3cret", 2_000_000_000, 3);
        assert_eq!(
            decode_token_with_version(&t, "s3cret", 1_700_000_000),
            Some(("alice".to_string(), 3))
        );
        // create_token defaults to ver 0.
        let t0 = create_token("alice", "s3cret", 2_000_000_000);
        assert_eq!(
            decode_token_with_version(&t0, "s3cret", 1_700_000_000),
            Some(("alice".to_string(), 0))
        );
        // Legacy upstream vector has no `ver` claim -> 0.
        assert_eq!(
            decode_token_with_version(JWT, "test-secret-key", 1_700_000_000),
            Some(("admin".to_string(), 0))
        );
    }

    #[test]
    fn decode_token_matches_python_vector() {
        assert_eq!(
            decode_token(JWT, "test-secret-key", 1_700_000_000).as_deref(),
            Some("admin")
        );
        assert_eq!(decode_token(JWT, "test-secret-key", 2_000_000_001), None); // expired
        assert_eq!(decode_token(JWT, "other-secret", 1_700_000_000), None); // bad signature
    }

    #[test]
    fn create_token_roundtrip() {
        let t = create_token("alice", "s3cret", 2_000_000_000);
        assert_eq!(
            decode_token(&t, "s3cret", 1_700_000_000).as_deref(),
            Some("alice")
        );
        assert_eq!(decode_token(&t, "s3cret", 2_000_000_000), None);
    }

    #[test]
    fn api_key_hash_is_sha256_hex() {
        // sha256("blom_test") — computed independently.
        assert_eq!(
            hash_api_key("blom_test"),
            "21d38bf55bc746f0ff189345c03b5dc9c5aa68b719b35e8cdbe74122e917ea7f"
        );
        assert!(generate_api_key().starts_with("blom_"));
    }

    // ---- Property tests (historical invariants) ----

    fn cred_string(chars: Vec<char>) -> String {
        chars.into_iter().collect()
    }

    // PBKDF2 at 600k iterations costs ~1.8s per call in debug builds, so
    // the password properties run fewer cases (each still exercises a
    // fresh hash + verify); the cheap crypto properties below run 48.
    // Cases reduced from 16 to 8 to offset the higher v2 iteration count.
    proptest! {
        #![proptest_config(ProptestConfig::with_cases(8))]

        /// hash_password format + verify roundtrip for arbitrary passwords
        /// (including empty / unicode): `v2$600000$<64-hex>$<64-hex>`, correct
        /// password verifies, and a second hash of the same password differs
        /// (fresh random salt) while keeping the same format.
        #[test]
        fn prop_password_hash_roundtrip(
            pw_chars in prop::collection::vec(any::<char>(), 0..20),
        ) {
            let pw = cred_string(pw_chars);
            let stored = hash_password(&pw);
            let parts: Vec<&str> = stored.split('$').collect();
            assert_eq!(parts.len(), 4, "v2 format: {stored}");
            assert_eq!(parts[0], "v2");
            assert_eq!(parts[1], "600000");
            let (salt, hash) = (parts[2], parts[3]);
            assert_eq!(salt.len(), 64);
            assert_eq!(hash.len(), 64);
            assert!(salt.chars().all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase()));
            assert!(hash.chars().all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase()));
            assert_eq!(hex::decode(salt).unwrap().len(), 32);
            assert_eq!(hex::decode(hash).unwrap().len(), 32);
            assert!(verify_password(&pw, &stored));

            let stored2 = hash_password(&pw);
            assert_ne!(stored, stored2);
            let parts2: Vec<&str> = stored2.split('$').collect();
            assert_eq!(parts2.len(), 4);
            assert_eq!(parts2[2].len(), 64);
            assert_eq!(parts2[3].len(), 64);
        }

        /// Wrong passwords (anything != the vector password) never verify
        /// against the fixed upstream Python vector.
        #[test]
        fn prop_wrong_password_rejected_against_vector(
            guess_chars in prop::collection::vec(any::<char>(), 0..32),
        ) {
            let guess = cred_string(guess_chars);
            let ok = verify_password(&guess, &stored_vector());
            assert_eq!(ok, guess == "correct horse battery staple");
        }

        /// Tampered stored hashes never verify the true password: flip one
        /// hex digit of salt or hash, drop a hash hex pair, or drop the
        /// '$' separator (the last is rejected before any PBKDF2 work).
        #[test]
        fn prop_tampered_stored_hash_rejected(
            pos in 0..64usize,
            replacement in b'a'..=b'f',
            mode in 0..4u32,
        ) {
            let stored = stored_vector();
            let pw = "correct horse battery staple";
            match mode {
                0 | 1 => {
                    // salt occupies 0..64, '$' at 64, hash 65..129.
                    let idx = if mode == 0 { pos } else { pos + 65 };
                    let orig = stored.as_bytes()[idx] as char;
                    let repl = replacement as char;
                    let repl = if repl == orig { '0' } else { repl };
                    let mut tampered = stored.clone();
                    tampered.replace_range(idx..idx + 1, &repl.to_string());
                    assert!(!verify_password(pw, &tampered), "tamper at {idx} must reject");
                }
                2 => {
                    let truncated = &stored[..stored.len() - 2];
                    assert!(!verify_password(pw, truncated));
                }
                _ => {
                    assert!(!verify_password(pw, &stored.replace('$', "")));
                }
            }
        }
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(48))]

        /// Malformed stored values never panic and never verify (inputs
        /// without '$' or with non-hex/short digests are rejected before
        /// or without a PBKDF2 computation matching the probe password).
        #[test]
        fn prop_malformed_stored_never_verifies(
            garbage in prop::collection::vec(any::<char>(), 0..40),
        ) {
            let s = cred_string(garbage);
            let has_dollar = s.contains('$');
            let hex_ok = s.split_once('$').map(|(_, h)| {
                h.len() % 2 == 0 && h.chars().all(|c| c.is_ascii_hexdigit())
            }).unwrap_or(false);
            let result = verify_password("probe-password", &s);
            if !has_dollar || !hex_ok {
                assert!(!result);
            }
            assert!(!verify_password("probe-password", ""));
            assert!(!verify_password("", "garbage-without-dollar"));
        }

        /// JWT roundtrip: any username/secret/expiry in the future decodes
        /// back to the username strictly before exp, and is rejected at exp
        /// (exp <= now) and beyond, and under a different secret.
        #[test]
        fn prop_jwt_roundtrip_and_expiry(
            user_chars in prop::collection::vec(any::<char>(), 0..20),
            secret_chars in prop::collection::vec(any::<char>(), 0..20),
            exp in 1_000_000_000..2_000_000_000i64,
            before in 0..1000i64,
        ) {
            let user = cred_string(user_chars);
            let secret = cred_string(secret_chars);
            let token = create_token(&user, &secret, exp);
            assert_eq!(token.split('.').count(), 3);
            assert_eq!(decode_token(&token, &secret, exp - 1 - before).as_deref(), Some(user.as_str()));
            assert_eq!(decode_token(&token, &secret, exp), None);
            assert_eq!(decode_token(&token, &secret, exp + before), None);
            let other = format!("{secret}x");
            assert_eq!(decode_token(&token, &other, exp - 1), None);
        }

        /// Any single-char tamper of header, payload or signature breaks
        /// verification; truncating or appending a segment also does.
        #[test]
        fn prop_jwt_tamper_rejected(
            user_chars in prop::collection::vec(any::<char>(), 1..16),
            secret_chars in prop::collection::vec(any::<char>(), 1..16),
            segment in 0..3usize,
            off in 0..40usize,
        ) {
            let user = cred_string(user_chars);
            let secret = cred_string(secret_chars);
            let exp = 2_000_000_000i64;
            let token = create_token(&user, &secret, exp);
            let parts: Vec<&str> = token.split('.').collect();
            let seg = parts[segment];
            prop_assume!(!seg.is_empty());
            let idx = off % seg.len();
            // Flipping only the padding bits of the signature's final
            // base64 char decodes to the same signature bytes; skip it.
            prop_assume!(!(segment == 2 && idx == seg.len() - 1));
            let orig = seg.as_bytes()[idx] as char;
            let repl = if orig == 'A' { 'B' } else { 'A' };
            let mut tampered_seg = seg.to_string();
            tampered_seg.replace_range(idx..idx + 1, &repl.to_string());
            let mut new_parts = parts.clone();
            new_parts[segment] = &tampered_seg;
            let tampered = new_parts.join(".");
            assert_eq!(decode_token(&tampered, &secret, 1_700_000_000), None);
            assert_eq!(decode_token(&token[..token.len() - 1], &secret, 1_700_000_000), None);
            assert_eq!(decode_token(&format!("{token}.extra"), &secret, 1_700_000_000), None);
            assert_eq!(decode_token(&format!("{token}x"), &secret, 1_700_000_000), None);
        }

        /// alg-confusion / claim-shape forgeries are rejected even when the
        /// signature is valid for the forged content: wrong alg, missing or
        /// non-integer exp, missing sub, non-integer or negative ver.
        #[test]
        fn prop_jwt_forged_claims_rejected(
            user_chars in prop::collection::vec(any::<char>(), 1..12),
            secret_chars in prop::collection::vec(any::<char>(), 1..12),
            which in 0..7u32,
        ) {
            let user = cred_string(user_chars);
            let secret = cred_string(secret_chars);
            let header_b64 = URL_SAFE_NO_PAD.encode(br#"{"alg":"HS256","typ":"JWT"}"#);
            let (header, payload_obj) = match which {
                0 => (URL_SAFE_NO_PAD.encode(br#"{"alg":"none","typ":"JWT"}"#), json!({"sub": user, "exp": 2_000_000_000i64})),
                1 => (URL_SAFE_NO_PAD.encode(br#"{"alg":"HS512","typ":"JWT"}"#), json!({"sub": user, "exp": 2_000_000_000i64})),
                2 => (header_b64.clone(), json!({"sub": user})),
                3 => (header_b64.clone(), json!({"sub": user, "exp": "2000000000"})),
                4 => (header_b64.clone(), json!({"exp": 2_000_000_000i64})),
                5 => (header_b64.clone(), json!({"sub": user, "exp": 2_000_000_000i64, "ver": "0"})),
                _ => (header_b64.clone(), json!({"sub": user, "exp": 2_000_000_000i64, "ver": -1i64})),
            };
            let payload = URL_SAFE_NO_PAD.encode(serde_json::to_vec(&payload_obj).unwrap());
            let unsigned = format!("{header}.{payload}");
            let forged = format!("{unsigned}.{}", URL_SAFE_NO_PAD.encode(sign(&secret, &unsigned)));
            assert_eq!(decode_token(&forged, &secret, 1_700_000_000), None);
            let legit = create_token(&user, &secret, 2_000_000_000);
            assert_eq!(decode_token(&legit, &secret, 1_700_000_000).as_deref(), Some(user.as_str()));
        }

        /// API-key hashing is exactly SHA-256 hex of the key bytes.
        #[test]
        fn prop_api_key_hash_is_sha256_hex(
            key_chars in prop::collection::vec(any::<char>(), 0..32),
        ) {
            let key = cred_string(key_chars);
            use sha2::Digest as _;
            let mut h = sha2::Sha256::new();
            h.update(key.as_bytes());
            let expected = hex::encode(h.finalize());
            let got = hash_api_key(&key);
            assert_eq!(got, expected);
            assert_eq!(got.len(), 64);
            assert!(got.chars().all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase()));
            assert_eq!(hash_api_key(&key), got);
            assert_ne!(hash_api_key(&format!("{key}!")), got);
        }

        /// Generated API keys: `blom_` + 43 urlsafe chars (48 total), and
        /// consecutive generations differ.
        #[test]
        fn prop_generated_api_key_shape(_seed in any::<u8>()) {
            let k1 = generate_api_key();
            let k2 = generate_api_key();
            for k in [&k1, &k2] {
                assert!(k.starts_with("blom_"));
                assert_eq!(k.len(), 48);
                let suffix = &k[5..];
                assert_eq!(suffix.len(), 43);
                assert!(suffix.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_'));
                assert_eq!(hash_api_key(k).len(), 64);
            }
            assert_ne!(k1, k2);
        }

        /// Generated secret keys: 64 lowercase hex chars, unique per call.
        #[test]
        fn prop_generated_secret_key_shape(_seed in any::<u8>()) {
            let s1 = generate_secret_key();
            let s2 = generate_secret_key();
            for s in [&s1, &s2] {
                assert_eq!(s.len(), 64);
                assert!(s.chars().all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase()));
            }
            assert_ne!(s1, s2);
        }
    }
}
