use crate::http::server::common::error::AppError;
use hyper::StatusCode;
use lru::LruCache;
use std::collections::HashMap;
use std::net::{IpAddr, Ipv6Addr};
use std::num::NonZeroUsize;
use std::time::{Duration, Instant};
use tokio::sync::Mutex;

/// Maximum failed PIN attempts per IP bucket before requests are blocked with 429.
const MAX_PIN_ATTEMPTS: u32 = 3;

/// Default TTL after which failed attempt counts expire.
const DEFAULT_ATTEMPT_TTL: Duration = Duration::from_secs(300);

/// Default global cap on failed attempts across all sources within a window,
/// mitigating distributed or IPv6-rotation brute-force attempts.
const DEFAULT_MAX_GLOBAL_ATTEMPTS: u32 = 15;

/// Constant-time byte slice equality check (avoids early return on content mismatch).
pub(crate) fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    let max_len = a.len().max(b.len());
    let mut diff = a.len() ^ b.len();
    for i in 0..max_len {
        let x = a.get(i).copied().unwrap_or(0);
        let y = b.get(i).copied().unwrap_or(0);
        diff |= usize::from(x ^ y);
    }
    std::hint::black_box(diff) == 0
}

/// Normalizes an IP address for rate-limiting: unwraps IPv4-mapped IPv6 and
/// masks IPv6 addresses to their `/64` prefix so rotating temporary interface
/// identifiers shares one bucket.
fn rate_limit_ip(ip: IpAddr) -> IpAddr {
    match ip.to_canonical() {
        IpAddr::V4(v4) => IpAddr::V4(v4),
        IpAddr::V6(v6) if v6.is_loopback() => IpAddr::V6(v6),
        IpAddr::V6(v6) => {
            let s = v6.segments();
            IpAddr::V6(Ipv6Addr::new(s[0], s[1], s[2], s[3], 0, 0, 0, 0))
        }
    }
}

/// Rate-limits PIN / pairing-code attempts per normalized IP bucket and globally
/// with a sliding TTL window.
#[derive(Debug)]
pub(crate) struct PinGuard {
    max_per_ip: u32,
    max_global: u32,
    ttl: Duration,
    state: Mutex<PinGuardState>,
}

#[derive(Debug)]
struct PinGuardState {
    per_ip: LruCache<IpAddr, (u32, Instant)>,
    global_count: u32,
    global_window_start: Instant,
}

impl PinGuard {
    pub(crate) fn new(max_per_ip: u32, max_global: u32, ttl: Duration) -> Self {
        Self {
            max_per_ip,
            max_global,
            ttl,
            state: Mutex::new(PinGuardState {
                per_ip: LruCache::new(NonZeroUsize::new(200).unwrap()),
                global_count: 0,
                global_window_start: Instant::now(),
            }),
        }
    }

    pub(crate) fn default_v2() -> Self {
        Self::new(
            MAX_PIN_ATTEMPTS,
            DEFAULT_MAX_GLOBAL_ATTEMPTS,
            DEFAULT_ATTEMPT_TTL,
        )
    }

    /// Checks whether `ip` (or the global window) is already rate-limited.
    pub(crate) async fn ensure_allowed(&self, ip: IpAddr) -> Result<(), AppError> {
        let key = rate_limit_ip(ip);
        let now = Instant::now();
        let mut state = self.state.lock().await;
        Self::expire_if_needed(&mut state, key, now, self.ttl);

        if state.global_count >= self.max_global {
            return Err(too_many_requests());
        }
        if state
            .per_ip
            .get(&key)
            .is_some_and(|(count, _)| *count >= self.max_per_ip)
        {
            return Err(too_many_requests());
        }
        Ok(())
    }

    /// Records a failed verification attempt for `ip`.
    pub(crate) async fn record_failure(&self, ip: IpAddr) {
        let key = rate_limit_ip(ip);
        let now = Instant::now();
        let mut state = self.state.lock().await;
        Self::expire_if_needed(&mut state, key, now, self.ttl);

        state.global_count = state.global_count.saturating_add(1);
        let next = state
            .per_ip
            .get(&key)
            .map(|(count, _)| count.saturating_add(1))
            .unwrap_or(1);
        state.per_ip.put(key, (next, now));
    }

    /// Clears the per-IP bucket after a successful verification.
    pub(crate) async fn record_success(&self, ip: IpAddr) {
        let key = rate_limit_ip(ip);
        let mut state = self.state.lock().await;
        state.per_ip.pop(&key);
    }

    /// Verifies `candidate` against `expected` in constant time while enforcing
    /// per-IP and global rate limits.
    pub(crate) async fn verify_secret(
        &self,
        expected: &str,
        candidate: Option<&str>,
        ip: IpAddr,
    ) -> Result<(), AppError> {
        self.ensure_allowed(ip).await?;
        match candidate {
            Some(candidate) if constant_time_eq(candidate.as_bytes(), expected.as_bytes()) => {
                self.record_success(ip).await;
                Ok(())
            }
            Some(_) => {
                self.record_failure(ip).await;
                Err(AppError::Message(
                    StatusCode::UNAUTHORIZED,
                    "Invalid PIN".to_string(),
                ))
            }
            None => Err(AppError::Message(
                StatusCode::UNAUTHORIZED,
                "PIN required".to_string(),
            )),
        }
    }

    fn expire_if_needed(state: &mut PinGuardState, key: IpAddr, now: Instant, ttl: Duration) {
        if now.duration_since(state.global_window_start) >= ttl {
            state.global_count = 0;
            state.global_window_start = now;
        }
        if let Some((_, recorded_at)) = state.per_ip.get(&key) {
            if now.duration_since(*recorded_at) >= ttl {
                state.per_ip.pop(&key);
            }
        }
    }
}

fn too_many_requests() -> AppError {
    AppError::Message(
        StatusCode::TOO_MANY_REQUESTS,
        "Too many requests".to_string(),
    )
}

/// Checks the `pin` query parameter against the required PIN (if any).
pub(crate) async fn check_pin(
    required_pin: Option<&str>,
    pin_attempts: &Mutex<LruCache<IpAddr, u32>>,
    query: &HashMap<String, String>,
    ip: IpAddr,
) -> Result<(), AppError> {
    let Some(required_pin) = required_pin else {
        return Ok(());
    };

    let key = rate_limit_ip(ip);
    let mut attempts = pin_attempts.lock().await;
    let count = attempts.get(&key).copied().unwrap_or(0);
    if count >= MAX_PIN_ATTEMPTS {
        return Err(too_many_requests());
    }

    match query.get("pin") {
        Some(pin) if constant_time_eq(pin.as_bytes(), required_pin.as_bytes()) => {
            attempts.pop(&key);
            Ok(())
        }
        Some(_) => {
            attempts.put(key, count + 1);
            Err(AppError::Message(
                StatusCode::UNAUTHORIZED,
                "Invalid PIN".to_string(),
            ))
        }
        None => Err(AppError::Message(
            StatusCode::UNAUTHORIZED,
            "PIN required".to_string(),
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn constant_time_eq_behaves_correctly() {
        assert!(constant_time_eq(b"123456", b"123456"));
        assert!(!constant_time_eq(b"123456", b"123457"));
        assert!(!constant_time_eq(b"123456", b"12345"));
        assert!(!constant_time_eq(b"", b"a"));
        assert!(constant_time_eq(b"", b""));
    }

    #[tokio::test]
    async fn pin_guard_groups_ipv6_slash64_and_enforces_global_cap() {
        let guard = PinGuard::new(3, 5, Duration::from_secs(60));
        let ip1: IpAddr = "fe80::1".parse().unwrap();
        let ip2: IpAddr = "fe80::2".parse().unwrap();

        assert!(guard.verify_secret("1234", Some("0000"), ip1).await.is_err());
        assert!(guard.verify_secret("1234", Some("0000"), ip2).await.is_err());
        assert!(guard.verify_secret("1234", Some("0000"), ip1).await.is_err());

        // 4th attempt from the same /64 prefix must hit 429 even with a new suffix.
        let err = guard
            .verify_secret("1234", Some("1234"), "fe80::99".parse().unwrap())
            .await
            .unwrap_err();
        assert!(matches!(err, AppError::Message(StatusCode::TOO_MANY_REQUESTS, _)));

        // Global cap blocks even distinct /64 prefixes after 5 total failures.
        for i in 0..2 {
            let other: IpAddr = format!("192.168.1.{i}").parse().unwrap();
            let _ = guard.verify_secret("1234", Some("0000"), other).await;
        }
        let err = guard
            .verify_secret("1234", Some("1234"), "10.0.0.5".parse().unwrap())
            .await
            .unwrap_err();
        assert!(matches!(err, AppError::Message(StatusCode::TOO_MANY_REQUESTS, _)));
    }
}
