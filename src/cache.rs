//! Response cache with an always-on in-process L1 plus optional Redis L2.
//!
//! Keeps upstream's Redis scheme compatible (`backend/app/utils/cache.py`):
//! JSON-string values, keys are `{prefix}:{md5(url + api_key_component)}`,
//! invalidation by prefix scan. The local layer makes the default setup fast
//! with no extra services (and still works when Redis is disabled or down);
//! Redis stays optional, fail-open and shared across processes when enabled.

use axum::body::Bytes;
use axum::http::{header, HeaderValue};
use axum::response::Response;
use serde_json::Value;
use std::collections::HashMap;
use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant};

pub const ALL_PREFIXES: &[&str] = &[
    "media_list",
    "media_detail",
    "search",
    "danbooru",
    "related_media",
    "tags",
    "tag_detail",
    "tags_list",
    "autocomplete",
    "album_tree",
    "album_autocomplete",
    "page",
];

const REDIS_TTL_SECS: usize = 3600;
// Kept very short: the in-process layer cannot be invalidated by another
// process sharing the same database (e.g. upstream Python deleting a post),
// so cross-process changes must become visible almost immediately. Redis
// (when connected) is the shared layer both apps invalidate coherently.
const L1_TTL: Duration = Duration::from_secs(1);
const L1_MAX_ENTRIES: usize = 1024;
const L1_MAX_BYTES: usize = 64 * 1024 * 1024;

struct Entry {
    body: Bytes,
    expires: Instant,
    created: Instant,
}

#[derive(Clone)]
pub struct Cache {
    conn: Option<redis::aio::ConnectionManager>,
    l1: Arc<RwLock<HashMap<String, Entry>>>,
}

fn percent_encode(s: &str) -> String {
    let mut out = String::new();
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(b as char)
            }
            _ => out.push_str(&format!("%{:02X}", b)),
        }
    }
    out
}

pub fn response_from_bytes(body: Bytes, content_type: &'static str) -> Response {
    let mut r = Response::new(axum::body::Body::from(body));
    r.headers_mut()
        .insert(header::CONTENT_TYPE, HeaderValue::from_static(content_type));
    r
}

pub fn json_bytes(value: &Value) -> Bytes {
    Bytes::from(serde_json::to_vec(value).unwrap_or_else(|_| b"null".to_vec()))
}

impl Cache {
    pub fn local() -> Cache {
        Cache {
            conn: None,
            l1: Arc::new(RwLock::new(HashMap::new())),
        }
    }

    pub async fn connect(host: &str, port: u16, db: i64, password: Option<&str>) -> Option<Cache> {
        let url = match password {
            Some(pw) if !pw.is_empty() => {
                format!("redis://:{}@{}:{}/{}", percent_encode(pw), host, port, db)
            }
            _ => format!("redis://{}:{}/{}", host, port, db),
        };
        let client = redis::Client::open(url).ok()?;
        let conn = tokio::time::timeout(Duration::from_secs(2), client.get_connection_manager())
            .await
            .ok()?
            .ok()?;
        Some(Cache {
            conn: Some(conn),
            l1: Arc::new(RwLock::new(HashMap::new())),
        })
    }

    fn l1_get(&self, key: &str) -> Option<Bytes> {
        let guard = self.l1.read().ok()?;
        let entry = guard.get(key)?;
        if entry.expires > Instant::now() {
            Some(entry.body.clone())
        } else {
            None
        }
    }

    fn l1_insert(&self, key: String, body: Bytes) {
        let Ok(mut map) = self.l1.write() else {
            return;
        };
        let now = Instant::now();
        map.retain(|_, e| e.expires > now);
        let mut total: usize = map.values().map(|e| e.body.len()).sum();
        while !map.is_empty()
            && (map.len() >= L1_MAX_ENTRIES || total.saturating_add(body.len()) > L1_MAX_BYTES)
        {
            let Some(oldest) = map
                .iter()
                .min_by_key(|(_, e)| e.created)
                .map(|(k, _)| k.clone())
            else {
                break;
            };
            if let Some(removed) = map.remove(&oldest) {
                total = total.saturating_sub(removed.body.len());
            } else {
                break;
            }
        }
        map.insert(
            key,
            Entry {
                body,
                expires: now + L1_TTL,
                created: now,
            },
        );
    }

    /// Fetch a cached JSON body as serialized bytes (hot path; avoids
    /// re-serializing/parsing JSON on every cache hit).
    pub async fn get_bytes(&self, key: &str) -> Option<Bytes> {
        if let Some(body) = self.l1_get(key) {
            return Some(body);
        }
        let conn = self.conn.as_ref()?;
        let mut conn = conn.clone();
        let raw: Option<Vec<u8>> = redis::cmd("GET")
            .arg(key)
            .query_async(&mut conn)
            .await
            .ok()?;
        let body = Bytes::from(raw?);
        self.l1_insert(key.to_string(), body.clone());
        Some(body)
    }

    pub async fn get(&self, key: &str) -> Option<Value> {
        let body = self.get_bytes(key).await?;
        serde_json::from_slice(&body).ok()
    }

    pub async fn set_bytes(&self, key: &str, body: Bytes) {
        self.l1_insert(key.to_string(), body.clone());
        let Some(conn) = self.conn.as_ref() else {
            return;
        };
        let mut conn = conn.clone();
        let _ = redis::cmd("SET")
            .arg(key)
            .arg(body.as_ref())
            .arg("EX")
            .arg(REDIS_TTL_SECS)
            .query_async::<String>(&mut conn)
            .await;
    }

    pub async fn set(&self, key: &str, value: &Value) {
        self.set_bytes(key, json_bytes(value)).await;
    }

    pub async fn invalidate_prefixes(&self, prefixes: &[&str]) {
        if let Ok(mut map) = self.l1.write() {
            map.retain(|k, _| {
                !prefixes
                    .iter()
                    .any(|p| k.starts_with(p) && k.as_bytes().get(p.len()) == Some(&b':'))
            });
        }
        let Some(conn) = self.conn.as_ref() else {
            return;
        };
        let mut conn = conn.clone();
        for prefix in prefixes {
            let pattern = format!("{}:*", prefix);
            let mut cursor = "0".to_string();
            loop {
                let res: Result<(String, Vec<String>), redis::RedisError> = redis::cmd("SCAN")
                    .arg(&cursor)
                    .arg("MATCH")
                    .arg(&pattern)
                    .arg("COUNT")
                    .arg(100)
                    .query_async(&mut conn)
                    .await;
                let Ok((next, keys)) = res else { break };
                if !keys.is_empty() {
                    let _ = redis::cmd("DEL")
                        .arg(keys)
                        .query_async::<usize>(&mut conn)
                        .await;
                }
                if next == "0" {
                    break;
                }
                cursor = next;
            }
        }
    }
}

pub fn cache_key(prefix: &str, url: &str) -> String {
    use md5::Digest;
    let mut h = md5::Md5::new();
    h.update(url.as_bytes());
    format!("{}:{}", prefix, hex::encode(h.finalize()))
}

pub fn sorted_qs(params: &HashMap<String, String>) -> String {
    let mut keys: Vec<&String> = params.keys().collect();
    keys.sort();
    keys.iter()
        .map(|k| format!("{}={}", k, params[k.as_str()]))
        .collect::<Vec<_>>()
        .join("&")
}

pub fn url_with_params(path: &str, params: &HashMap<String, String>) -> String {
    let qs = sorted_qs(params);
    if qs.is_empty() {
        path.to_string()
    } else {
        format!("{}?{}", path, qs)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn key_format_matches_upstream_scheme() {
        // upstream: f"{prefix}:{md5(url + api_key_component).hexdigest()}"
        assert_eq!(cache_key("media_list", "http://x/api/media/?page=1"), {
            use md5::Digest;
            let mut h = md5::Md5::new();
            h.update(b"http://x/api/media/?page=1");
            format!("media_list:{}", hex::encode(h.finalize()))
        });
    }

    #[test]
    fn sorted_qs_is_deterministic() {
        let mut m = HashMap::new();
        m.insert("b".to_string(), "2".to_string());
        m.insert("a".to_string(), "1".to_string());
        assert_eq!(sorted_qs(&m), "a=1&b=2");
    }

    #[tokio::test]
    async fn local_cache_roundtrip_and_prefix_invalidation() {
        let cache = Cache::local();
        cache
            .set_bytes("media_list:abc", Bytes::from_static(b"[1,2]"))
            .await;
        cache
            .set_bytes("media_detail:def", Bytes::from_static(b"{\"id\":42}"))
            .await;
        assert_eq!(
            cache.get_bytes("media_list:abc").await.as_deref(),
            Some(&b"[1,2]"[..])
        );
        assert_eq!(
            cache.get("media_detail:def").await,
            Some(serde_json::json!({"id": 42}))
        );
        cache.invalidate_prefixes(&["media_list"]).await;
        assert!(cache.get_bytes("media_list:abc").await.is_none());
        assert!(cache.get_bytes("media_detail:def").await.is_some());
    }

    #[tokio::test]
    async fn local_cache_evicts_when_over_entry_limit() {
        let cache = Cache::local();
        for i in 0..=L1_MAX_ENTRIES {
            cache
                .set_bytes(&format!("k:{}", i), Bytes::from_static(b"x"))
                .await;
        }
        assert!(cache
            .get_bytes(&format!("k:{}", L1_MAX_ENTRIES))
            .await
            .is_some());
        assert!(cache.get_bytes("k:0").await.is_none());
    }
}
