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
    "albums_list",
    "album_detail",
    "album_contents",
    "page",
];

const REDIS_TTL_SECS: usize = 3600;
// With Redis connected, the in-process layer cannot be invalidated by another
// process sharing the same database (e.g. upstream Python deleting a post),
// so cross-process changes must become visible almost immediately. Redis is
// the shared layer both apps invalidate coherently.
const L1_TTL_REDIS: Duration = Duration::from_secs(1);
// Redis disabled: this process is the only cache owner and every write path
// invalidates by prefix, so a longer L1 TTL is safe (misses still revalidate
// against the database) and avoids re-running identical queries every second.
const L1_TTL_LOCAL: Duration = Duration::from_secs(30);
const L1_MAX_ENTRIES: usize = 1024;
const L1_MAX_BYTES: usize = 64 * 1024 * 1024;
// How long an identical request waits for the task already computing a miss
// before giving up and doing the work itself.
const FLIGHT_WAIT: Duration = Duration::from_secs(10);
// Poll slice while waiting on an in-flight miss (see get_bytes_coalesced).
const FLIGHT_POLL: Duration = Duration::from_millis(250);

struct Entry {
    body: Bytes,
    expires: Instant,
    created: Instant,
}

type Flights = Arc<std::sync::Mutex<HashMap<String, Arc<tokio::sync::Notify>>>>;

/// Held by the task computing a cache miss; dropping it wakes identical
/// waiters and clears the in-flight marker.
pub struct FlightGuard {
    flights: Flights,
    key: String,
    notify: Arc<tokio::sync::Notify>,
}

impl Drop for FlightGuard {
    fn drop(&mut self) {
        if let Ok(mut map) = self.flights.lock() {
            if map
                .get(&self.key)
                .map(|n| Arc::ptr_eq(n, &self.notify))
                .unwrap_or(false)
            {
                map.remove(&self.key);
            }
        }
        self.notify.notify_waiters();
    }
}

#[derive(Clone)]
pub struct Cache {
    conn: Option<redis::aio::ConnectionManager>,
    l1: Arc<RwLock<HashMap<String, Entry>>>,
    ttl: Duration,
    flights: Flights,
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
            ttl: L1_TTL_LOCAL,
            flights: Arc::new(std::sync::Mutex::new(HashMap::new())),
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
            ttl: L1_TTL_REDIS,
            flights: Arc::new(std::sync::Mutex::new(HashMap::new())),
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
                expires: now + self.ttl,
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

    /// Like [`get_bytes`](Self::get_bytes), but coalesces identical misses:
    /// only one caller computes a given key while the others wait for it.
    /// Returns `(cached, guard)`; `guard` must stay alive until the computed
    /// value has been stored (its drop wakes the waiters).
    pub async fn get_bytes_coalesced(
        &self,
        key: &str,
    ) -> (Option<Bytes>, Option<FlightGuard>) {
        if let Some(body) = self.get_bytes(key).await {
            return (Some(body), None);
        }
        // Resolve the in-flight marker in its own scope: keeping the
        // MutexGuard in the same scope as the wait below makes the future
        // !Send (the guard is considered live across the await).
        enum FlightAction {
            Wait(Arc<tokio::sync::Notify>),
            Lead(Arc<tokio::sync::Notify>),
        }
        let action = {
            let mut flights = match self.flights.lock() {
                Ok(g) => g,
                Err(e) => e.into_inner(),
            };
            match flights.get(key) {
                Some(existing) => FlightAction::Wait(existing.clone()),
                None => {
                    let n = Arc::new(tokio::sync::Notify::new());
                    flights.insert(key.to_string(), n.clone());
                    FlightAction::Lead(n)
                }
            }
        };
        let notify = match action {
            FlightAction::Wait(existing) => {
                // Re-check after grabbing the marker: the leader may have
                // stored the value between our miss and this lookup.
                if let Some(body) = self.l1_get(key) {
                    return (Some(body), None);
                }
                // Poll in short slices instead of one long wait: a missed
                // notification (leader finishing right as we register)
                // then costs at most one slice, not the whole timeout.
                let deadline = Instant::now() + FLIGHT_WAIT;
                while Instant::now() < deadline {
                    let _ = tokio::time::timeout(FLIGHT_POLL, existing.notified()).await;
                    if let Some(body) = self.l1_get(key) {
                        return (Some(body), None);
                    }
                    let still_running = self
                        .flights
                        .lock()
                        .map(|m| {
                            m.get(key)
                                .map(|n| Arc::ptr_eq(n, &existing))
                                .unwrap_or(false)
                        })
                        .unwrap_or(false);
                    if !still_running {
                        break;
                    }
                }
                // Leader gave up without storing: take over.
                let mut flights = match self.flights.lock() {
                    Ok(g) => g,
                    Err(e) => e.into_inner(),
                };
                if flights
                    .get(key)
                    .map(|n| Arc::ptr_eq(n, &existing))
                    .unwrap_or(false)
                {
                    flights.remove(key);
                }
                let n = Arc::new(tokio::sync::Notify::new());
                flights.insert(key.to_string(), n.clone());
                n
            }
            FlightAction::Lead(n) => n,
        };
        (
            None,
            Some(FlightGuard {
                flights: self.flights.clone(),
                key: key.to_string(),
                notify,
            }),
        )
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
