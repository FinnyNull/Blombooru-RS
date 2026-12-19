//! Legacy-compatible auth primitives (upstream `backend/app/auth.py`).
//!
//! - Passwords: PBKDF2-HMAC-SHA256, 100_000 iterations, stored as
//!   `<salt_hex>$<hash_hex>` where the salt passed to PBKDF2 is the UTF-8 bytes
//!   of the 64-char hex salt string (not the raw random bytes).
//! - Sessions: HS256 JWTs, payload `{"sub": username, "exp": unix}`.
//! - API keys: stored as `sha256("blom_…")` hex.

use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine as _};
use hmac::{Hmac, Mac};
use pbkdf2::pbkdf2;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

pub const PBKDF2_ITERATIONS: u32 = 100_000;
pub const ACCESS_TOKEN_EXPIRE_MINUTES: i64 = 43_200; // 30 days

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

/// Hash a password in the exact upstream format: `<salt_hex>$<hash_hex>`.
pub fn hash_password(password: &str) -> String {
    let salt = random_hex(32); // 64 hex chars, as upstream secrets.token_hex(32)
    let mut out = [0u8; 32];
    let _ = pbkdf2::<Hmac<Sha256>>(
        password.as_bytes(),
        salt.as_bytes(),
        PBKDF2_ITERATIONS,
        &mut out,
    );
    format!("{}${}", salt, hex::encode(out))
}

/// Verify a plaintext password against an upstream-format stored hash.
pub fn verify_password(plain: &str, stored: &str) -> bool {
    let Some((salt, expected_hex)) = stored.split_once('$') else {
        return false;
    };
    let Ok(expected) = hex::decode(expected_hex) else {
        return false;
    };
    let mut out = [0u8; 32];
    let _ = pbkdf2::<Hmac<Sha256>>(
        plain.as_bytes(),
        salt.as_bytes(),
        PBKDF2_ITERATIONS,
        &mut out,
    );
    ct_eq(&out, &expected)
}

fn sign(secret: &str, data: &str) -> Vec<u8> {
    let mut mac = Hmac::<Sha256>::new_from_slice(secret.as_bytes()).expect("HMAC accepts any key");
    mac.update(data.as_bytes());
    mac.finalize().into_bytes().to_vec()
}

/// Create an HS256 JWT exactly like upstream (`sub` + `exp` claims).
pub fn create_token(username: &str, secret: &str, expires_at_unix: i64) -> String {
    let header = URL_SAFE_NO_PAD.encode(br#"{"alg":"HS256","typ":"JWT"}"#);
    let payload_obj = json!({"sub": username, "exp": expires_at_unix});
    let payload = URL_SAFE_NO_PAD.encode(serde_json::to_vec(&payload_obj).unwrap());
    let unsigned = format!("{}.{}", header, payload);
    let sig = URL_SAFE_NO_PAD.encode(sign(secret, &unsigned));
    format!("{}.{}", unsigned, sig)
}

/// Verify an HS256 JWT; returns the `sub` claim if valid and unexpired at `now`.
// Used by auth middleware in P1.
#[allow(dead_code)]
pub fn decode_token(token: &str, secret: &str, now_unix: i64) -> Option<String> {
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
    claims
        .get("sub")
        .and_then(Value::as_str)
        .map(str::to_string)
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
    fn hash_password_roundtrip_uses_upstream_format() {
        let stored = hash_password("hunter2-hunter2");
        let (salt, hash) = stored.split_once('$').unwrap();
        assert_eq!(salt.len(), 64);
        assert_eq!(hash.len(), 64);
        assert!(verify_password("hunter2-hunter2", &stored));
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
}
