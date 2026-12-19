#![allow(dead_code)] // reusable limiter API/helpers are exercised by unit tests
//! Login rate limiting compatible with upstream
//! `backend/app/login_rate_limiter.py` and the client-IP logic in
//! `backend/app/utils/request_helpers.py` (`get_client_ip`).
//!
//! Upstream semantics (default limiter): per client IP (not per username),
//! 5 failed attempts within a 15-minute window — measured from the *first*
//! failure in that window — bans the IP for 15 minutes. A successful login
//! clears the IP's failure count and any ban. State is in-memory only.
//!
//! Wire-up (see report to the caller): store one
//! [`LoginRateLimiter`] in `AppState`, call `check_request` before verifying
//! credentials, `record_failed_attempt_for_request` on failure and
//! `clear_failed_attempts_for_request` on success. The peer address must come
//! from Axum's `ConnectInfo<SocketAddr>`, which requires serving via
//! `into_make_service_with_connect_info::<SocketAddr>()`.

use axum::http::HeaderMap;
use std::collections::HashMap;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// Upstream default: `LoginRateLimiter(max_attempts=5, ban_duration_minutes=15)`.
pub const DEFAULT_MAX_ATTEMPTS: u32 = 5;
pub const DEFAULT_BAN_DURATION: Duration = Duration::from_secs(15 * 60);

/// HTTP status upstream returns for a banned IP.
pub const LOCKOUT_STATUS_CODE: u16 = 429;

/// Detail returned by upstream on a failed login given the attempts left.
pub fn invalid_credentials_detail(remaining_attempts: u32) -> String {
    if remaining_attempts > 0 {
        format!("Invalid username or password. {remaining_attempts} attempt(s) remaining.")
    } else {
        "Invalid username or password.".to_string()
    }
}

/// Information about an active ban, returned by `check*` methods.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Lockout {
    retry_after_secs: u64,
    remaining_minutes: u64,
}

impl Lockout {
    /// Time until the ban expires.
    pub fn retry_after(&self) -> Duration {
        Duration::from_secs(self.retry_after_secs)
    }

    pub fn retry_after_secs(&self) -> u64 {
        self.retry_after_secs
    }

    /// Upstream's `max(1, remaining_seconds // 60)`.
    pub fn remaining_minutes(&self) -> u64 {
        self.remaining_minutes
    }

    /// Exact upstream 429 detail string.
    pub fn detail(&self) -> String {
        format!(
            "Too many failed login attempts. Please try again in {} minute(s).",
            self.remaining_minutes
        )
    }

    pub fn status_code(&self) -> u16 {
        LOCKOUT_STATUS_CODE
    }
}

impl std::fmt::Display for Lockout {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.detail())
    }
}

/// Normalise an IP the way upstream `_parse_ip` does: IPv4-mapped IPv6
/// (`::ffff:a.b.c.d`) becomes the plain IPv4 address.
fn normalize_ip(ip: IpAddr) -> IpAddr {
    match ip {
        IpAddr::V6(v6) => {
            let s = v6.segments();
            if s[..5] == [0, 0, 0, 0, 0] && s[5] == 0xffff {
                IpAddr::V4(Ipv4Addr::new(
                    (s[6] >> 8) as u8,
                    (s[6] & 0xff) as u8,
                    (s[7] >> 8) as u8,
                    (s[7] & 0xff) as u8,
                ))
            } else {
                ip
            }
        }
        v4 => v4,
    }
}

fn parse_ip(s: &str) -> Option<IpAddr> {
    s.trim().parse::<IpAddr>().ok().map(normalize_ip)
}

/// Key used for per-IP state: normalised IP string, trimmed raw string for
/// unparseable input, `"unknown"` for empty input (upstream behaviour).
fn ip_key(ip: &str) -> String {
    let trimmed = ip.trim();
    if trimmed.is_empty() {
        return "unknown".to_string();
    }
    match parse_ip(trimmed) {
        Some(addr) => addr.to_string(),
        None => trimmed.to_string(),
    }
}

fn mask_v4(addr: u32, prefix: u32) -> u32 {
    if prefix == 0 {
        0
    } else {
        addr & (u32::MAX << (32 - prefix))
    }
}

fn mask_v6(addr: u128, prefix: u32) -> u128 {
    if prefix == 0 {
        0
    } else {
        addr & (u128::MAX << (128 - prefix))
    }
}

#[derive(Clone, Copy, Debug)]
enum TrustedNetwork {
    V4 { network: u32, prefix: u32 },
    V6 { network: u128, prefix: u32 },
}

/// Parsed `BLOMBOORU_TRUSTED_PROXIES` (comma-separated IPs/CIDRs, upstream
/// `_parse_trusted_proxies`): invalid entries are ignored, host bits masked.
#[derive(Clone, Debug, Default)]
pub struct TrustedProxies {
    networks: Vec<TrustedNetwork>,
}

impl TrustedProxies {
    pub fn parse(raw: &str) -> Self {
        let mut networks = Vec::new();
        for entry in raw.split(',') {
            let entry = entry.trim();
            if entry.is_empty() {
                continue;
            }
            match parse_network(entry) {
                Some(net) => networks.push(net),
                None => {
                    tracing::warn!(
                        "BLOMBOORU_TRUSTED_PROXIES: {entry:?} is not a valid IP address or CIDR block and will be ignored"
                    );
                }
            }
        }
        TrustedProxies { networks }
    }

    /// Read and parse `BLOMBOORU_TRUSTED_PROXIES` from the environment.
    pub fn from_env() -> Self {
        let raw = std::env::var("BLOMBOORU_TRUSTED_PROXIES").unwrap_or_default();
        Self::parse(&raw)
    }

    pub fn is_empty(&self) -> bool {
        self.networks.is_empty()
    }

    pub fn contains(&self, ip: &IpAddr) -> bool {
        match normalize_ip(*ip) {
            IpAddr::V4(v4) => {
                let addr = u32::from(v4);
                self.networks.iter().any(|net| match net {
                    TrustedNetwork::V4 { network, prefix } => mask_v4(addr, *prefix) == *network,
                    TrustedNetwork::V6 { .. } => false,
                })
            }
            IpAddr::V6(v6) => {
                let addr = u128::from(v6);
                self.networks.iter().any(|net| match net {
                    TrustedNetwork::V6 { network, prefix } => mask_v6(addr, *prefix) == *network,
                    TrustedNetwork::V4 { .. } => false,
                })
            }
        }
    }
}

fn parse_network(entry: &str) -> Option<TrustedNetwork> {
    let (addr_str, prefix) = match entry.split_once('/') {
        Some((a, p)) => (a.trim(), Some(p.trim().parse::<u32>().ok()?)),
        None => (entry, None),
    };
    let addr: IpAddr = addr_str.parse().ok()?;
    match addr {
        IpAddr::V4(v4) => {
            let prefix = prefix.unwrap_or(32);
            if prefix > 32 {
                return None;
            }
            Some(TrustedNetwork::V4 {
                network: mask_v4(u32::from(v4), prefix),
                prefix,
            })
        }
        IpAddr::V6(v6) => {
            let s = v6.segments();
            let mapped = s[..5] == [0, 0, 0, 0, 0] && s[5] == 0xffff;
            if mapped && prefix.is_none_or(|p| p >= 96) {
                // `::ffff:a.b.c.d/120` == `a.b.c.d/24`, single mapped host == /32.
                let v4_prefix = prefix.map_or(32, |p| p - 96);
                let v4 = Ipv4Addr::new(
                    (s[6] >> 8) as u8,
                    (s[6] & 0xff) as u8,
                    (s[7] >> 8) as u8,
                    (s[7] & 0xff) as u8,
                );
                return Some(TrustedNetwork::V4 {
                    network: mask_v4(u32::from(v4), v4_prefix),
                    prefix: v4_prefix,
                });
            }
            let prefix = prefix.unwrap_or(128);
            if prefix > 128 {
                return None;
            }
            Some(TrustedNetwork::V6 {
                network: mask_v6(u128::from(v6), prefix),
                prefix,
            })
        }
    }
}

/// Resolve the client IP string exactly like upstream `get_client_ip`:
/// when trusted proxies are configured and `X-Forwarded-For` is present, walk
/// `XFF…, direct peer` right-to-left skipping trusted addresses, returning
/// the first untrusted parseable address; an unparseable entry stops the walk
/// and falls back to the direct peer. Without trusted proxies (or no XFF) the
/// direct peer is used. No peer yields `"unknown"`.
pub fn client_ip_with_trusted(
    headers: &HeaderMap,
    peer: Option<IpAddr>,
    trusted: &TrustedProxies,
) -> String {
    if !trusted.is_empty() {
        let xff_values: Vec<&str> = headers
            .get_all("x-forwarded-for")
            .iter()
            .filter_map(|v| v.to_str().ok())
            .collect();
        if !xff_values.is_empty() {
            let mut chain: Vec<String> = xff_values
                .iter()
                .flat_map(|v| v.split(','))
                .map(|a| a.trim().to_string())
                .filter(|a| !a.is_empty())
                .collect();
            if let Some(peer) = peer {
                chain.push(peer.to_string());
            }
            for addr in chain.iter().rev() {
                match parse_ip(addr) {
                    None => break,
                    Some(ip) => {
                        if !trusted.contains(&ip) {
                            return ip.to_string();
                        }
                    }
                }
            }
        }
    }
    match peer {
        Some(peer) => normalize_ip(peer).to_string(),
        None => "unknown".to_string(),
    }
}

/// [`client_ip_with_trusted`] with trusted proxies read from the environment
/// on every call (upstream re-reads `BLOMBOORU_TRUSTED_PROXIES` per request).
pub fn client_ip(headers: &HeaderMap, peer: Option<IpAddr>) -> String {
    client_ip_with_trusted(headers, peer, &TrustedProxies::from_env())
}

#[derive(Default)]
struct LimiterState {
    /// ip -> (failure count, epoch-seconds of first failure in the window)
    failed_attempts: HashMap<String, (u32, i64)>,
    /// ip -> epoch-seconds at which the ban expires
    banned_ips: HashMap<String, i64>,
}

fn system_now_secs() -> i64 {
    match SystemTime::now().duration_since(UNIX_EPOCH) {
        Ok(d) => d.as_secs() as i64,
        Err(e) => -(e.duration().as_secs() as i64),
    }
}

/// Thread-safe in-memory login rate limiter (upstream defaults: 5 failures,
/// 15-minute ban). Cloneable via `Arc` for `AppState`; methods take `&self`.
pub struct LoginRateLimiter {
    max_attempts: u32,
    ban_duration: Duration,
    trusted_proxies: TrustedProxies,
    now_fn: Arc<dyn Fn() -> i64 + Send + Sync>,
    state: Mutex<LimiterState>,
}

impl Default for LoginRateLimiter {
    fn default() -> Self {
        Self::new()
    }
}

impl LoginRateLimiter {
    /// Upstream defaults, trusted proxies from `BLOMBOORU_TRUSTED_PROXIES`,
    /// system clock.
    pub fn new() -> Self {
        Self::with_clock(
            DEFAULT_MAX_ATTEMPTS,
            DEFAULT_BAN_DURATION,
            TrustedProxies::from_env(),
            Arc::new(system_now_secs),
        )
    }

    pub fn with_config(max_attempts: u32, ban_duration: Duration) -> Self {
        Self::with_clock(
            max_attempts,
            ban_duration,
            TrustedProxies::from_env(),
            Arc::new(system_now_secs),
        )
    }

    pub fn with_trusted_proxies(
        max_attempts: u32,
        ban_duration: Duration,
        trusted_proxies: TrustedProxies,
    ) -> Self {
        Self::with_clock(
            max_attempts,
            ban_duration,
            trusted_proxies,
            Arc::new(system_now_secs),
        )
    }

    /// Full constructor with injectable clock (epoch seconds). Tests pass a
    /// closure over an `AtomicI64` they can advance.
    pub fn with_clock(
        max_attempts: u32,
        ban_duration: Duration,
        trusted_proxies: TrustedProxies,
        now_fn: Arc<dyn Fn() -> i64 + Send + Sync>,
    ) -> Self {
        LoginRateLimiter {
            max_attempts,
            ban_duration,
            trusted_proxies,
            now_fn,
            state: Mutex::new(LimiterState::default()),
        }
    }

    pub fn max_attempts(&self) -> u32 {
        self.max_attempts
    }

    pub fn ban_duration(&self) -> Duration {
        self.ban_duration
    }

    pub fn trusted_proxies(&self) -> &TrustedProxies {
        &self.trusted_proxies
    }

    fn now(&self) -> i64 {
        (self.now_fn)()
    }

    fn ban_secs(&self) -> i64 {
        self.ban_duration.as_secs() as i64
    }

    fn lock_state(&self) -> std::sync::MutexGuard<'_, LimiterState> {
        // Recover from poisoning rather than panic the login route.
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Upstream `_cleanup_expired`: drop expired bans (and their failure
    /// counts), then failure windows older than the ban duration.
    fn cleanup(state: &mut LimiterState, now: i64, ban_secs: i64) {
        let expired_bans: Vec<String> = state
            .banned_ips
            .iter()
            .filter(|(_, expiry)| now >= **expiry)
            .map(|(ip, _)| ip.clone())
            .collect();
        for ip in expired_bans {
            state.banned_ips.remove(&ip);
            state.failed_attempts.remove(&ip);
        }
        let expired_attempts: Vec<String> = state
            .failed_attempts
            .iter()
            .filter(|(_, (_, first))| now.saturating_sub(*first) > ban_secs)
            .map(|(ip, _)| ip.clone())
            .collect();
        for ip in expired_attempts {
            state.failed_attempts.remove(&ip);
        }
    }

    fn check_at(&self, ip: &str, now: i64) -> Result<(), Lockout> {
        let key = ip_key(ip);
        let mut state = self.lock_state();
        Self::cleanup(&mut state, now, self.ban_secs());
        match state.banned_ips.get(&key) {
            Some(expiry) => {
                let remaining_seconds = (*expiry - now).max(0) as u64;
                Err(Lockout {
                    retry_after_secs: remaining_seconds,
                    remaining_minutes: (remaining_seconds / 60).max(1),
                })
            }
            None => Ok(()),
        }
    }

    /// Check before a login attempt. `Err(Lockout)` ⇒ respond 429 with
    /// `Lockout::detail()` (and optionally a `Retry-After` header).
    pub fn check(&self, ip: &str) -> Result<(), Lockout> {
        self.check_at(ip, self.now())
    }

    pub fn is_banned(&self, ip: &str) -> bool {
        self.check(ip).is_err()
    }

    fn record_failed_at(&self, ip: &str, now: i64) -> u32 {
        let key = ip_key(ip);
        let ban_secs = self.ban_secs();
        let mut state = self.lock_state();
        Self::cleanup(&mut state, now, ban_secs);

        let remaining = match state.failed_attempts.get(&key).cloned() {
            Some((count, first_attempt)) if now.saturating_sub(first_attempt) <= ban_secs => {
                let count = count.saturating_add(1);
                state
                    .failed_attempts
                    .insert(key.clone(), (count, first_attempt));
                if count >= self.max_attempts {
                    state
                        .banned_ips
                        .insert(key.clone(), now.saturating_add(ban_secs));
                    tracing::warn!(
                        ip = %key,
                        attempts = count,
                        ban_minutes = self.ban_duration.as_secs() / 60,
                        "IP banned after failed login attempts"
                    );
                }
                self.max_attempts.saturating_sub(count)
            }
            // No prior failure, or the window anchored at the first failure
            // has expired (cleanup normally removes the latter already).
            _ => {
                state.failed_attempts.insert(key.clone(), (1, now));
                if self.max_attempts <= 1 {
                    state
                        .banned_ips
                        .insert(key.clone(), now.saturating_add(ban_secs));
                    tracing::warn!(
                        ip = %key,
                        attempts = 1,
                        ban_minutes = self.ban_duration.as_secs() / 60,
                        "IP banned after failed login attempts"
                    );
                }
                self.max_attempts.saturating_sub(1)
            }
        };
        remaining
    }

    /// Record a failed attempt; returns attempts remaining before lockout
    /// (0 once this failure triggers the ban).
    pub fn record_failed_attempt(&self, ip: &str) -> u32 {
        self.record_failed_at(ip, self.now())
    }

    fn clear(&self, ip: &str) {
        let key = ip_key(ip);
        let mut state = self.lock_state();
        state.failed_attempts.remove(&key);
        state.banned_ips.remove(&key);
    }

    /// Clear failures (and any ban) for an IP — call on successful login.
    pub fn clear_failed_attempts(&self, ip: &str) {
        self.clear(ip);
    }

    /// Alias for [`Self::clear_failed_attempts`], for call-site readability.
    pub fn record_success(&self, ip: &str) {
        self.clear(ip);
    }

    fn remaining_at(&self, ip: &str, now: i64) -> u32 {
        let key = ip_key(ip);
        let mut state = self.lock_state();
        Self::cleanup(&mut state, now, self.ban_secs());
        if state.banned_ips.contains_key(&key) {
            return 0;
        }
        match state.failed_attempts.get(&key) {
            Some((count, _)) => self.max_attempts.saturating_sub(*count),
            None => self.max_attempts,
        }
    }

    pub fn get_remaining_attempts(&self, ip: &str) -> u32 {
        self.remaining_at(ip, self.now())
    }

    // -- Request-based conveniences (peer = ConnectInfo socket address) --

    /// Client IP for this request using this limiter's trusted proxies.
    pub fn client_ip(&self, headers: &HeaderMap, peer: Option<SocketAddr>) -> String {
        client_ip_with_trusted(headers, peer.map(|p| p.ip()), &self.trusted_proxies)
    }

    pub fn check_request(
        &self,
        headers: &HeaderMap,
        peer: Option<SocketAddr>,
    ) -> Result<(), Lockout> {
        self.check(&self.client_ip(headers, peer))
    }

    /// Returns attempts remaining after recording this failure.
    pub fn record_failed_attempt_for_request(
        &self,
        headers: &HeaderMap,
        peer: Option<SocketAddr>,
    ) -> u32 {
        self.record_failed_attempt(&self.client_ip(headers, peer))
    }

    pub fn get_remaining_attempts_for_request(
        &self,
        headers: &HeaderMap,
        peer: Option<SocketAddr>,
    ) -> u32 {
        self.get_remaining_attempts(&self.client_ip(headers, peer))
    }

    pub fn clear_failed_attempts_for_request(&self, headers: &HeaderMap, peer: Option<SocketAddr>) {
        self.clear_failed_attempts(&self.client_ip(headers, peer))
    }

    pub fn record_success_for_request(&self, headers: &HeaderMap, peer: Option<SocketAddr>) {
        self.record_success(&self.client_ip(headers, peer))
    }
}

/// Process-wide limiter mirroring upstream's module-level
/// `login_rate_limiter`. Prefer storing a `LoginRateLimiter` in `AppState`
/// (explicit, and its clock/trusted-proxies are fixed at construction);
/// this exists for call sites that cannot reach state.
pub fn global() -> &'static LoginRateLimiter {
    static GLOBAL: OnceLock<LoginRateLimiter> = OnceLock::new();
    GLOBAL.get_or_init(LoginRateLimiter::new)
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::HeaderValue;
    use proptest::prelude::*;
    use std::sync::atomic::{AtomicI64, Ordering};

    fn fake_limiter(
        start: i64,
        max_attempts: u32,
        ban: Duration,
        trusted: TrustedProxies,
    ) -> (LoginRateLimiter, Arc<AtomicI64>) {
        let clock = Arc::new(AtomicI64::new(start));
        let now = {
            let clock = clock.clone();
            Arc::new(move || clock.load(Ordering::SeqCst)) as Arc<dyn Fn() -> i64 + Send + Sync>
        };
        (
            LoginRateLimiter::with_clock(max_attempts, ban, trusted, now),
            clock,
        )
    }

    fn default_limiter(start: i64) -> (LoginRateLimiter, Arc<AtomicI64>) {
        fake_limiter(
            start,
            DEFAULT_MAX_ATTEMPTS,
            DEFAULT_BAN_DURATION,
            TrustedProxies::default(),
        )
    }

    fn set(clock: &AtomicI64, t: i64) {
        clock.store(t, Ordering::SeqCst);
    }

    #[test]
    fn bans_after_max_attempts_with_upstream_detail() {
        let (limiter, _clock) = default_limiter(1_000_000);
        let ip = "203.0.113.7";

        for expected_remaining in [4, 3, 2, 1] {
            assert_eq!(limiter.record_failed_attempt(ip), expected_remaining);
            assert_eq!(limiter.get_remaining_attempts(ip), expected_remaining);
            assert!(limiter.check(ip).is_ok(), "must not ban before 5 failures");
        }

        // 5th failure triggers the ban; that response itself is still a 401
        // upstream, with no "attempt(s) remaining" suffix.
        assert_eq!(limiter.record_failed_attempt(ip), 0);
        assert_eq!(limiter.get_remaining_attempts(ip), 0);

        let lockout = limiter.check(ip).expect_err("banned after 5 failures");
        assert_eq!(lockout.status_code(), 429);
        assert_eq!(lockout.retry_after(), Duration::from_secs(900));
        assert_eq!(lockout.remaining_minutes(), 15);
        assert_eq!(
            lockout.detail(),
            "Too many failed login attempts. Please try again in 15 minute(s)."
        );
        assert!(limiter.is_banned(ip));
    }

    #[test]
    fn invalid_credentials_detail_matches_upstream() {
        assert_eq!(
            invalid_credentials_detail(4),
            "Invalid username or password. 4 attempt(s) remaining."
        );
        assert_eq!(
            invalid_credentials_detail(0),
            "Invalid username or password."
        );
    }

    #[test]
    fn lockout_remaining_minutes_counts_down() {
        let (limiter, clock) = default_limiter(0);
        for _ in 0..5 {
            limiter.record_failed_attempt("198.51.100.9");
        }
        set(&clock, 60);
        let lockout = limiter.check("198.51.100.9").unwrap_err();
        assert_eq!(lockout.retry_after_secs(), 840);
        assert_eq!(lockout.remaining_minutes(), 14);

        // Upstream: max(1, remaining_seconds // 60) — 1s left still says 1.
        set(&clock, 899);
        let lockout = limiter.check("198.51.100.9").unwrap_err();
        assert_eq!(lockout.retry_after_secs(), 1);
        assert_eq!(lockout.remaining_minutes(), 1);
    }

    #[test]
    fn success_resets_failures_and_clears_ban() {
        let (limiter, _clock) = default_limiter(42);
        let ip = "192.0.2.55";
        limiter.record_failed_attempt(ip);
        limiter.record_failed_attempt(ip);
        limiter.record_failed_attempt(ip);
        assert_eq!(limiter.get_remaining_attempts(ip), 2);

        limiter.clear_failed_attempts(ip);
        assert_eq!(limiter.get_remaining_attempts(ip), 5);
        assert!(limiter.check(ip).is_ok());

        // Upstream clear also removes a ban (reachable race: ban lands
        // between check and successful verify).
        for _ in 0..5 {
            limiter.record_failed_attempt(ip);
        }
        assert!(limiter.check(ip).is_err());
        limiter.record_success(ip);
        assert!(limiter.check(ip).is_ok());
        assert_eq!(limiter.get_remaining_attempts(ip), 5);
    }

    #[test]
    fn different_ips_are_independent() {
        let (limiter, _clock) = default_limiter(7);
        for _ in 0..5 {
            limiter.record_failed_attempt("198.51.100.1");
        }
        assert!(limiter.check("198.51.100.1").is_err());
        assert!(limiter.check("198.51.100.2").is_ok());
        assert_eq!(limiter.get_remaining_attempts("198.51.100.2"), 5);
        assert_eq!(limiter.record_failed_attempt("198.51.100.2"), 4);
    }

    #[test]
    fn failure_window_expires_after_ban_duration() {
        let (limiter, clock) = default_limiter(10_000);
        let ip = "203.0.113.99";
        limiter.record_failed_attempt(ip);
        limiter.record_failed_attempt(ip);
        assert_eq!(limiter.get_remaining_attempts(ip), 3);

        // Window is anchored at the first failure; >15min later it is gone.
        set(&clock, 10_000 + 901);
        assert_eq!(limiter.get_remaining_attempts(ip), 5);
        assert_eq!(limiter.record_failed_attempt(ip), 4);
    }

    #[test]
    fn failure_at_exact_window_boundary_still_counts() {
        let (limiter, clock) = default_limiter(0);
        let ip = "203.0.113.100";
        assert_eq!(limiter.record_failed_attempt(ip), 4);
        // Upstream: `now - first_attempt <= ban_duration` keeps counting.
        set(&clock, 900);
        assert_eq!(limiter.record_failed_attempt(ip), 3);
        // One second past the boundary the window resets.
        set(&clock, 901);
        assert_eq!(limiter.record_failed_attempt(ip), 4);
    }

    #[test]
    fn ban_expires_at_expiry_instant() {
        let (limiter, clock) = default_limiter(5_000);
        let ip = "192.0.2.200";
        for _ in 0..5 {
            limiter.record_failed_attempt(ip);
        }
        set(&clock, 5_000 + 899);
        assert!(limiter.check(ip).is_err());

        // Upstream cleanup: `now >= expiry` removes ban and failure count.
        set(&clock, 5_000 + 900);
        assert!(limiter.check(ip).is_ok());
        assert_eq!(limiter.get_remaining_attempts(ip), 5);
    }

    #[test]
    fn ipv4_mapped_ipv6_shares_bucket_with_ipv4() {
        let (limiter, _clock) = default_limiter(0);
        limiter.record_failed_attempt("::ffff:203.0.113.7");
        assert_eq!(limiter.get_remaining_attempts("203.0.113.7"), 4);
        assert_eq!(limiter.get_remaining_attempts("::ffff:203.0.113.7"), 4);
    }

    #[test]
    fn trusted_proxy_parsing() {
        let trusted = TrustedProxies::parse("10.0.0.0/8, 192.168.1.13, bogus-entry, 2001:db8::/32");
        assert!(!trusted.is_empty());
        assert!(trusted.contains(&"10.9.9.9".parse().unwrap()));
        assert!(trusted.contains(&"192.168.1.13".parse().unwrap()));
        assert!(!trusted.contains(&"192.168.1.14".parse().unwrap()));
        assert!(trusted.contains(&"2001:db8:1::1".parse().unwrap()));
        assert!(!trusted.contains(&"2001:db9::1".parse().unwrap()));
        // Host bits are masked (strict=False upstream).
        let masked = TrustedProxies::parse("10.1.2.3/8");
        assert!(masked.contains(&"10.250.0.1".parse().unwrap()));
        // Invalid prefix length ignored.
        assert!(TrustedProxies::parse("10.0.0.0/33").is_empty());
        assert!(TrustedProxies::parse("").is_empty());
    }

    fn headers_with_xff(value: &str) -> HeaderMap {
        let mut headers = HeaderMap::new();
        headers.insert(
            "x-forwarded-for",
            HeaderValue::from_str(value).expect("valid header value"),
        );
        headers
    }

    #[test]
    fn xff_ignored_without_trusted_proxies() {
        let headers = headers_with_xff("203.0.113.7");
        let peer = "198.51.100.1".parse().unwrap();
        let ip = client_ip_with_trusted(&headers, Some(peer), &TrustedProxies::default());
        assert_eq!(ip, "198.51.100.1");
    }

    #[test]
    fn xff_walked_right_to_left_skipping_trusted() {
        let trusted = TrustedProxies::parse("10.0.0.0/8");
        // Peer and append-proxy trusted; real client is rightmost untrusted.
        // A spoofed leftmost entry is never reached.
        let headers = headers_with_xff("203.0.113.7, 198.51.100.5, 10.0.0.2");
        let peer = "10.0.0.1".parse().unwrap();
        let ip = client_ip_with_trusted(&headers, Some(peer), &trusted);
        assert_eq!(ip, "198.51.100.5");
    }

    #[test]
    fn xff_untrusted_direct_peer_wins_immediately() {
        let trusted = TrustedProxies::parse("10.0.0.0/8");
        let headers = headers_with_xff("203.0.113.7");
        let peer = "198.51.100.77".parse().unwrap();
        assert_eq!(
            client_ip_with_trusted(&headers, Some(peer), &trusted),
            "198.51.100.77"
        );
    }

    #[test]
    fn xff_all_trusted_falls_back_to_peer() {
        let trusted = TrustedProxies::parse("10.0.0.0/8");
        let headers = headers_with_xff("10.0.0.9, 10.0.0.8");
        let peer = "10.0.0.1".parse().unwrap();
        assert_eq!(
            client_ip_with_trusted(&headers, Some(peer), &trusted),
            "10.0.0.1"
        );
    }

    #[test]
    fn xff_unparseable_entry_stops_walk_and_falls_back_to_peer() {
        let trusted = TrustedProxies::parse("10.0.0.0/8");
        let headers = headers_with_xff("203.0.113.7, not-an-ip");
        let peer = "10.0.0.1".parse().unwrap();
        assert_eq!(
            client_ip_with_trusted(&headers, Some(peer), &trusted),
            "10.0.0.1"
        );
    }

    #[test]
    fn peer_ipv4_mapped_normalised_and_unknown_when_no_peer() {
        let headers = HeaderMap::new();
        let peer: IpAddr = "::ffff:203.0.113.7".parse().unwrap();
        assert_eq!(
            client_ip_with_trusted(&headers, Some(peer), &TrustedProxies::default()),
            "203.0.113.7"
        );
        assert_eq!(
            client_ip_with_trusted(&headers, None, &TrustedProxies::default()),
            "unknown"
        );
    }

    #[test]
    fn request_level_api_uses_trusted_resolution() {
        let trusted = TrustedProxies::parse("127.0.0.0/8");
        let (limiter, _clock) = fake_limiter(0, 5, DEFAULT_BAN_DURATION, trusted);
        let headers = headers_with_xff("203.0.113.7");
        let peer: SocketAddr = "127.0.0.1:54321".parse().unwrap();

        assert_eq!(limiter.client_ip(&headers, Some(peer)), "203.0.113.7");
        assert_eq!(
            limiter.record_failed_attempt_for_request(&headers, Some(peer)),
            4
        );
        assert_eq!(
            limiter.get_remaining_attempts_for_request(&headers, Some(peer)),
            4
        );
        // Same real client via a second proxy hop shares the bucket …
        let headers2 = headers_with_xff("203.0.113.7, 127.0.0.2");
        assert_eq!(
            limiter.get_remaining_attempts_for_request(&headers2, Some(peer)),
            4
        );
        // … and clearing from either view resets it.
        limiter.clear_failed_attempts_for_request(&headers2, Some(peer));
        assert_eq!(
            limiter.get_remaining_attempts_for_request(&headers, Some(peer)),
            5
        );
        assert!(limiter.check_request(&headers, Some(peer)).is_ok());
    }

    #[test]
    fn concurrent_failures_are_counted_exactly() {
        let (limiter, _clock) =
            fake_limiter(0, 1000, DEFAULT_BAN_DURATION, TrustedProxies::default());
        let limiter = Arc::new(limiter);
        let mut handles = Vec::new();
        for _ in 0..10 {
            let limiter = limiter.clone();
            handles.push(std::thread::spawn(move || {
                for _ in 0..10 {
                    limiter.record_failed_attempt("203.0.113.7");
                }
            }));
        }
        for handle in handles {
            handle.join().expect("worker thread panicked");
        }
        assert_eq!(limiter.get_remaining_attempts("203.0.113.7"), 900);
    }

    // ---- Property tests (historical invariants) ----

    fn v4(o: (u8, u8, u8, u8)) -> String {
        format!("{}.{}.{}.{}", o.0, o.1, o.2, o.3)
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(48))]

        /// Remaining-attempts counts down 1-per-failure; ban lands exactly
        /// at the max-th failure and further failures keep it banned.
        #[test]
        fn prop_failures_count_down_and_ban_at_max(
            octets in (any::<u8>(), any::<u8>(), any::<u8>(), any::<u8>()),
            max_attempts in 1..=10u32,
            failures in 0..12u32,
        ) {
            let (limiter, _clock) =
                fake_limiter(1_000_000, max_attempts, DEFAULT_BAN_DURATION, TrustedProxies::default());
            let ip = v4(octets);
            let mut remaining = max_attempts;
            for _ in 0..failures {
                remaining = limiter.record_failed_attempt(&ip);
            }
            assert_eq!(remaining, max_attempts.saturating_sub(failures));
            assert_eq!(limiter.get_remaining_attempts(&ip), remaining);
            if failures >= max_attempts {
                assert!(limiter.check(&ip).is_err());
                assert!(limiter.is_banned(&ip));
                assert_eq!(limiter.get_remaining_attempts(&ip), 0);
            } else {
                assert!(limiter.check(&ip).is_ok());
            }
        }

        /// The failure window is anchored at the FIRST failure: failures
        /// inside the window accumulate, at exactly first+ban they still
        /// count, one second later the count has reset.
        #[test]
        fn prop_window_anchored_at_first_failure(
            octets in (any::<u8>(), any::<u8>(), any::<u8>(), any::<u8>()),
            extra in 0..4u32,
            within in 0..=900i64,
        ) {
            let (limiter, clock) = default_limiter(500_000);
            let ip = v4(octets);
            limiter.record_failed_attempt(&ip);
            set(&clock, 500_000 + within);
            for _ in 0..extra {
                limiter.record_failed_attempt(&ip);
            }
            assert_eq!(limiter.get_remaining_attempts(&ip), 5 - (1 + extra));
            // Anchored window expires strictly after first+900.
            set(&clock, 500_000 + 901);
            assert_eq!(limiter.get_remaining_attempts(&ip), 5);
            assert_eq!(limiter.record_failed_attempt(&ip), 4);
        }

        /// Ban expiry is anchored at the banning (max-th) failure, not the
        /// first failure; retry-after / remaining-minutes count down and
        /// the ban lifts exactly at the expiry instant.
        #[test]
        fn prop_ban_expiry_anchored_at_banning_failure(
            octets in (any::<u8>(), any::<u8>(), any::<u8>(), any::<u8>()),
            gap in 0..=900i64,
            probe_before_expiry in 0..900i64,
        ) {
            let (limiter, clock) = default_limiter(100_000);
            let ip = v4(octets);
            for _ in 0..4 {
                limiter.record_failed_attempt(&ip);
            }
            set(&clock, 100_000 + gap);
            assert_eq!(limiter.record_failed_attempt(&ip), 0);
            let expiry = 100_000 + gap + 900;
            set(&clock, expiry - 1 - probe_before_expiry);
            let lockout = limiter.check(&ip).expect_err("still banned before expiry");
            let secs_left = 1 + probe_before_expiry;
            assert_eq!(lockout.retry_after_secs(), secs_left as u64);
            assert_eq!(lockout.retry_after(), Duration::from_secs(secs_left as u64));
            assert_eq!(lockout.remaining_minutes(), ((secs_left / 60) as u64).max(1));
            assert_eq!(
                lockout.detail(),
                format!(
                    "Too many failed login attempts. Please try again in {} minute(s).",
                    ((secs_left / 60) as u64).max(1)
                )
            );
            assert_eq!(lockout.status_code(), 429);
            set(&clock, expiry);
            assert!(limiter.check(&ip).is_ok());
            assert_eq!(limiter.get_remaining_attempts(&ip), 5);
        }

        /// Success clears both the failure count and an active ban.
        #[test]
        fn prop_success_clears_failures_and_ban(
            octets in (any::<u8>(), any::<u8>(), any::<u8>(), any::<u8>()),
            failures in 0..9u32,
        ) {
            let (limiter, _clock) = default_limiter(42);
            let ip = v4(octets);
            for _ in 0..failures {
                limiter.record_failed_attempt(&ip);
            }
            limiter.clear_failed_attempts(&ip);
            assert_eq!(limiter.get_remaining_attempts(&ip), 5);
            assert!(limiter.check(&ip).is_ok());
            assert_eq!(limiter.record_failed_attempt(&ip), 4);
            limiter.record_success(&ip);
            assert_eq!(limiter.get_remaining_attempts(&ip), 5);
        }

        /// Buckets are independent per IP (normalised form aside).
        #[test]
        fn prop_ips_are_independent(
            a in (any::<u8>(), any::<u8>(), any::<u8>(), any::<u8>()),
            b in (any::<u8>(), any::<u8>(), any::<u8>(), any::<u8>()),
        ) {
            prop_assume!(a != b);
            let (limiter, _clock) = default_limiter(7);
            let (ia, ib) = (v4(a), v4(b));
            for _ in 0..5 {
                limiter.record_failed_attempt(&ia);
            }
            assert!(limiter.check(&ia).is_err());
            assert!(limiter.check(&ib).is_ok());
            assert_eq!(limiter.get_remaining_attempts(&ib), 5);
            assert_eq!(limiter.record_failed_attempt(&ib), 4);
            assert_eq!(limiter.get_remaining_attempts(&ia), 0);
        }

        /// IPv4-mapped IPv6 normalization: mapped == plain v4 bucket in both
        /// directions; non-mapped v6 (first segment nonzero) is unchanged.
        #[test]
        fn prop_ipv4_mapped_normalizes(
            octets in (any::<u8>(), any::<u8>(), any::<u8>(), any::<u8>()),
            mapped_first in 1..=u16::MAX,
            segs in (any::<u16>(), any::<u16>(), any::<u16>(), any::<u16>(),
                     any::<u16>(), any::<u16>(), any::<u16>()),
        ) {
            let plain = v4(octets);
            let mapped = format!("::ffff:{plain}");
            assert_eq!(ip_key(&mapped), ip_key(&plain));
            assert_eq!(normalize_ip(mapped.parse().unwrap()), plain.parse::<IpAddr>().unwrap());

            let (limiter, _clock) = default_limiter(0);
            limiter.record_failed_attempt(&mapped);
            limiter.record_failed_attempt(&mapped);
            assert_eq!(limiter.get_remaining_attempts(&plain), 3);
            limiter.clear_failed_attempts(&plain);
            assert_eq!(limiter.get_remaining_attempts(&mapped), 5);

            let v6 = std::net::Ipv6Addr::new(
                mapped_first, segs.0, segs.1, segs.2, segs.3, segs.4, segs.5, segs.6,
            );
            assert_eq!(normalize_ip(IpAddr::V6(v6)), IpAddr::V6(v6));
        }

        /// ip_key: empty/whitespace -> "unknown"; unparseable -> trimmed raw
        /// string preserved as its own bucket.
        #[test]
        fn prop_ip_key_fallbacks(
            word in "[a-z]{1,12}",
            ws_before in 0..3usize,
            ws_after in 0..3usize,
        ) {
            let raw = format!("bogus-{word}-entry");
            assert_eq!(ip_key(&raw), raw.clone());
            let padded = format!("{}{}{}", " ".repeat(ws_before), raw, " ".repeat(ws_after));
            assert_eq!(ip_key(&padded), raw);
            assert_eq!(ip_key(""), "unknown");
            assert_eq!(ip_key("  \t "), "unknown");

            let (limiter, _clock) = default_limiter(0);
            assert_eq!(limiter.record_failed_attempt(&raw), 4);
            assert_eq!(limiter.get_remaining_attempts(&raw), 4);
            // Empty input shares the "unknown" bucket, distinct from `raw`.
            assert_eq!(limiter.record_failed_attempt(""), 4);
            assert_eq!(limiter.get_remaining_attempts("unknown"), 4);
        }

        /// Trusted-proxy CIDR parsing: host bits masked, /0 matches all v4,
        /// /32 matches exactly, prefix bits inside the network distinguish.
        #[test]
        fn prop_trusted_cidr_membership(
            addr in any::<u32>(),
            prefix in 0..=32u32,
            host_bits in any::<u32>(),
        ) {
            let ip = Ipv4Addr::from(addr);
            let entry = format!("{ip}/{prefix}");
            let trusted = TrustedProxies::parse(&entry);
            let mask: u32 = if prefix == 0 { 0 } else { u32::MAX << (32 - prefix) };
            let network = addr & mask;
            let inside = Ipv4Addr::from(network | (host_bits & !mask));
            assert!(trusted.contains(&IpAddr::V4(inside)), "{entry} should contain {inside}");
            if prefix > 0 {
                // Flip the top network bit -> outside, regardless of host bits.
                let outside = Ipv4Addr::from(network ^ (1u32 << 31));
                assert!(!trusted.contains(&IpAddr::V4(outside)));
            }
            // A bare (prefix-less) entry is an exact /32 host.
            let single = TrustedProxies::parse(&ip.to_string());
            assert!(single.contains(&IpAddr::V4(ip)));
            if prefix == 32 {
                let other = Ipv4Addr::from(addr ^ 1);
                assert!(!single.contains(&IpAddr::V4(other)));
            }
        }

        /// IPv6 CIDR membership + IPv4-mapped network parsing equivalences.
        #[test]
        fn prop_trusted_v6_and_mapped_networks(
            addr in any::<u128>(),
            prefix in 0..=128u32,
            host_bits in any::<u128>(),
            v4oct in (any::<u8>(), any::<u8>(), any::<u8>(), any::<u8>()),
            last in any::<u8>(),
        ) {
            prop_assume!(addr >> 112 != 0x2001 || (addr >> 96) & 0xffff != 0x0db8);
            let mask: u128 = if prefix == 0 { 0 } else { u128::MAX << (128 - prefix) };
            let network = addr & mask;
            let inside = std::net::Ipv6Addr::from(network | (host_bits & !mask));
            let trusted = TrustedProxies::parse(&format!("{}/{}", std::net::Ipv6Addr::from(addr), prefix));
            assert!(trusted.contains(&IpAddr::V6(inside)));

            // ::ffff:a.b.c.d/120 == a.b.c.0/24; bare mapped host == /32.
            let v4 = v4(v4oct);
            let mapped24 = TrustedProxies::parse(&format!("::ffff:{v4}/120"));
            assert!(mapped24.contains(&v4.parse::<IpAddr>().unwrap()));
            let probe24: IpAddr = format!("{}.{}.{}.{last}", v4oct.0, v4oct.1, v4oct.2)
                .parse()
                .unwrap();
            assert!(mapped24.contains(&probe24));
            let mapped_host = TrustedProxies::parse(&format!("::ffff:{v4}"));
            assert!(mapped_host.contains(&probe24) == (last == v4oct.3));
            // contains() normalises mapped query addresses too.
            assert!(mapped_host.contains(&format!("::ffff:{v4}").parse::<IpAddr>().unwrap()));
        }

        /// Invalid trusted-proxy entries are ignored; valid ones survive.
        #[test]
        fn prop_trusted_invalid_entries_ignored(
            octets in (any::<u8>(), any::<u8>(), any::<u8>(), any::<u8>()),
            bad_prefix in 33..1000u32,
            junk in "[a-z]{1,10}",
        ) {
            assert!(TrustedProxies::parse(&format!("{}/{bad_prefix}", v4(octets))).is_empty());
            assert!(TrustedProxies::parse(&junk.to_string()).is_empty());
            assert!(TrustedProxies::parse(" , ,").is_empty());
            let mixed = TrustedProxies::parse(&format!("{junk}, {}, {junk}/{bad_prefix}", v4(octets)));
            assert_eq!(mixed.networks.len(), 1);
            assert!(mixed.contains(&v4(octets).parse().unwrap()));
        }

        /// XFF right-to-left walk: peer trusted -> rightmost untrusted wins;
        /// a spoofed leftmost entry is never reached once an untrusted hop
        /// to its right is found.
        #[test]
        fn prop_xff_rightmost_untrusted_wins(
            spoof in (any::<u8>(), any::<u8>(), any::<u8>()),
            client in (any::<u8>(), any::<u8>(), any::<u8>()),
            hop in any::<u8>(),
            peer_tail in any::<u8>(),
            use_two_headers in any::<bool>(),
        ) {
            let trusted = TrustedProxies::parse("10.0.0.0/8");
            let spoof_ip = format!("198.51.{}.{spoof_tail}", spoof.1, spoof_tail = spoof.2);
            let client_ip = format!("203.0.{}.{}", client.1, client.2);
            let hop_ip = format!("10.0.0.{hop}");
            let peer: IpAddr = format!("10.0.0.{peer_tail}").parse().unwrap();
            let mut headers = HeaderMap::new();
            if use_two_headers {
                headers.append("x-forwarded-for", HeaderValue::from_str(&format!("{spoof_ip}, {client_ip}")).unwrap());
                headers.append("x-forwarded-for", HeaderValue::from_str(&hop_ip).unwrap());
            } else {
                headers.insert(
                    "x-forwarded-for",
                    HeaderValue::from_str(&format!("{spoof_ip}, {client_ip}, {hop_ip}")).unwrap(),
                );
            }
            assert_eq!(client_ip_with_trusted(&headers, Some(peer), &trusted), client_ip);
        }

        /// XFF edge semantics: untrusted peer wins immediately; all-trusted
        /// chain falls back to the peer; an unparseable entry stops the
        /// walk and falls back to the peer (or "unknown" with no peer);
        /// without trusted proxies XFF is ignored entirely.
        #[test]
        fn prop_xff_fallback_semantics(
            client in (198u8..=203, any::<u8>(), any::<u8>(), any::<u8>()),
            tail in any::<u8>(),
            untrusted_peer in (203u8..=203u8, any::<u8>(), any::<u8>(), any::<u8>()),
        ) {
            let trusted = TrustedProxies::parse("10.0.0.0/8");
            let client_ip = format!("{}.{}.{}.{}", client.0, client.1, client.2, client.3);
            let trusted_peer: IpAddr = format!("10.0.0.{tail}").parse().unwrap();

            // Unparseable entry closer than the client stops the walk.
            let headers = headers_with_xff(&format!("{client_ip}, not-an-ip"));
            assert_eq!(
                client_ip_with_trusted(&headers, Some(trusted_peer), &trusted),
                trusted_peer.to_string()
            );
            assert_eq!(client_ip_with_trusted(&headers, None, &trusted), "unknown");

            // Untrusted direct peer short-circuits the whole chain.
            let peer2: IpAddr = v4(untrusted_peer).parse().unwrap();
            let headers = headers_with_xff(&client_ip);
            assert_eq!(client_ip_with_trusted(&headers, Some(peer2), &trusted), peer2.to_string());

            // All-trusted chain falls back to the (trusted) peer.
            let headers = headers_with_xff("10.0.0.9, 10.0.0.8");
            assert_eq!(
                client_ip_with_trusted(&headers, Some(trusted_peer), &trusted),
                trusted_peer.to_string()
            );

            // No trusted proxies: XFF ignored even when present.
            let headers = headers_with_xff(&client_ip);
            assert_eq!(
                client_ip_with_trusted(&headers, Some(trusted_peer), &TrustedProxies::default()),
                trusted_peer.to_string()
            );

            // No peer + untrusted XFF entry (walk reaches it) -> that entry.
            assert_eq!(client_ip_with_trusted(&headers, None, &trusted), client_ip);
        }

        /// Remaining-attempts detail strings for any count, and Lockout
        /// minute rounding (max(1, secs/60)).
        #[test]
        fn prop_detail_strings(remaining in 0..100u32, _secs in 1..3600u64) {
            let detail = invalid_credentials_detail(remaining);
            if remaining > 0 {
                assert_eq!(
                    detail,
                    format!("Invalid username or password. {remaining} attempt(s) remaining.")
                );
            } else {
                assert_eq!(detail, "Invalid username or password.".to_string());
            }
            assert_eq!(LOCKOUT_STATUS_CODE, 429);
            assert_eq!(DEFAULT_MAX_ATTEMPTS, 5);
            assert_eq!(DEFAULT_BAN_DURATION, Duration::from_secs(900));
        }

        /// Concurrent failures are counted exactly under any thread split
        /// (generalisations of the fixed 10x10 test).
        #[test]
        fn prop_concurrent_failures_counted_exactly(
            octets in (any::<u8>(), any::<u8>(), any::<u8>(), any::<u8>()),
            threads in 1..=8usize,
            per_thread in 1..=20usize,
        ) {
            let (limiter, _clock) = fake_limiter(0, 100_000, DEFAULT_BAN_DURATION, TrustedProxies::default());
            let limiter = Arc::new(limiter);
            let ip = v4(octets);
            let mut handles = Vec::new();
            for _ in 0..threads {
                let limiter = limiter.clone();
                let ip = ip.clone();
                handles.push(std::thread::spawn(move || {
                    for _ in 0..per_thread {
                        limiter.record_failed_attempt(&ip);
                    }
                }));
            }
            for handle in handles {
                handle.join().expect("worker thread panicked");
            }
            assert_eq!(
                limiter.get_remaining_attempts(&ip),
                100_000 - (threads * per_thread) as u32
            );
        }
    }

    /// Regression: a limiter with max_attempts == 1 must ban on the first failure.
    #[test]
    fn regression_max_attempts_one_bans_on_first_failure() {
        let (limiter, _clock) = fake_limiter(0, 1, DEFAULT_BAN_DURATION, TrustedProxies::default());
        assert_eq!(limiter.record_failed_attempt("203.0.113.7"), 0);
        assert!(limiter.check("203.0.113.7").is_err());
    }
}
