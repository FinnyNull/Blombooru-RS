//! Redis response cache, compatible with upstream's scheme
//! (`backend/app/utils/cache.py`): JSON-string values, keys are
//! `{prefix}:{md5(url + api_key_component)}`, invalidation by prefix scan.
//! Fail-open everywhere: no Redis ⇒ behaves as no cache.

use serde_json::Value;
use std::collections::HashMap;
use std::time::Duration;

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
];

#[derive(Clone)]
pub struct Cache {
    conn: redis::aio::ConnectionManager,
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

impl Cache {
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
        Some(Cache { conn })
    }

    pub async fn get(&self, key: &str) -> Option<Value> {
        let mut conn = self.conn.clone();
        let raw: Option<String> = redis::cmd("GET")
            .arg(key)
            .query_async(&mut conn)
            .await
            .ok()?;
        raw.and_then(|s| serde_json::from_str(&s).ok())
    }

    pub async fn set(&self, key: &str, value: &Value) {
        let mut conn = self.conn.clone();
        let text = value.to_string();
        let _ = redis::cmd("SET")
            .arg(key)
            .arg(text)
            .arg("EX")
            .arg(3600)
            .query_async::<String>(&mut conn)
            .await;
    }

    pub async fn invalidate_prefixes(&self, prefixes: &[&str]) {
        let mut conn = self.conn.clone();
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
}
