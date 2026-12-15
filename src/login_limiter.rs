//! Per-IP login rate limiting, ported from upstream `login_rate_limiter.py`.

use crate::error::{AppError, AppResult};
use axum::http::HeaderMap;
use chrono::{DateTime, Duration, Utc};
use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::{Mutex, OnceLock};

const MAX_ATTEMPTS: u32 = 5;
const BAN_MINUTES: i64 = 15;

struct Limiter {
    attempts: HashMap<String, (u32, DateTime<Utc>)>,
    bans: HashMap<String, DateTime<Utc>>,
}

static LIMITER: OnceLock<Mutex<Limiter>> = OnceLock::new();

fn limiter() -> &'static Mutex<Limiter> {
    LIMITER.get_or_init(|| {
        Mutex::new(Limiter {
            attempts: HashMap::new(),
            bans: HashMap::new(),
        })
    })
}

fn cleanup(state: &mut Limiter, now: DateTime<Utc>) {
    let window = Duration::minutes(BAN_MINUTES);
    state.bans.retain(|_, expiry| *expiry > now);
    state
        .attempts
        .retain(|_, (_, first)| now - *first <= window);
}

/// Resolve the client IP. `X-Forwarded-For` is honoured only when the direct
/// peer matches an entry in `BLOMBOORU_TRUSTED_PROXIES` (comma-separated IPs or
/// IPv4 CIDRs).
pub fn client_ip(peer: Option<&SocketAddr>, headers: &HeaderMap) -> String {
    let direct = peer
        .map(|address| address.ip().to_string())
        .unwrap_or_else(|| "unknown".into());
    let trusted = std::env::var("BLOMBOORU_TRUSTED_PROXIES").unwrap_or_default();
    let trusted_entries = trusted
        .split(',')
        .map(str::trim)
        .filter(|entry| !entry.is_empty())
        .collect::<Vec<_>>();
    let is_trusted = trusted_entries
        .iter()
        .any(|entry| proxy_matches(entry, &direct));
    if is_trusted {
        if let Some(forwarded_header) = headers
            .get("x-forwarded-for")
            .and_then(|value| value.to_str().ok())
        {
            // Walk the chain from the trusted proxy side (right to left); the
            // first address that is not itself a trusted proxy is the client.
            for candidate in forwarded_header.rsplit(',').map(str::trim) {
                let Ok(ip) = candidate.parse::<std::net::IpAddr>() else {
                    return direct;
                };
                let normalized = ip.to_string();
                if !trusted_entries
                    .iter()
                    .any(|entry| proxy_matches(entry, &normalized))
                {
                    return normalized;
                }
            }
        }
    }
    direct
}

fn proxy_matches(entry: &str, ip: &str) -> bool {
    if entry == ip {
        return true;
    }
    let Some((network, prefix)) = entry.split_once('/') else {
        return false;
    };
    let (Ok(base), Ok(prefix)) = (network.parse::<std::net::Ipv4Addr>(), prefix.parse::<u8>())
    else {
        return false;
    };
    let Ok(address) = ip.parse::<std::net::Ipv4Addr>() else {
        return false;
    };
    if prefix > 32 {
        return false;
    }
    let mask = if prefix == 0 {
        0
    } else {
        u32::MAX << (32 - prefix)
    };
    u32::from(base) & mask == u32::from(address) & mask
}

/// Reserve one verification attempt before the expensive password check runs.
/// This prevents a burst of parallel requests from all passing `check` before
/// any failure is recorded.
pub fn try_attempt(ip: &str) -> AppResult<()> {
    let Ok(mut state) = limiter().lock() else {
        return Ok(());
    };
    let now = Utc::now();
    cleanup(&mut state, now);
    if let Some(expiry) = state.bans.get(ip) {
        let minutes = ((*expiry - now).num_minutes()).max(1);
        return Err(AppError::TooManyRequests(format!(
            "Too many failed login attempts. Try again in {minutes} minute(s)."
        )));
    }
    let count = state.attempts.get(ip).map(|(count, _)| *count).unwrap_or(0);
    if count >= MAX_ATTEMPTS {
        state
            .bans
            .insert(ip.to_owned(), now + Duration::minutes(BAN_MINUTES));
        return Err(AppError::TooManyRequests(format!(
            "Too many failed login attempts. Try again in {BAN_MINUTES} minute(s)."
        )));
    }
    state.attempts.insert(ip.to_owned(), (count + 1, now));
    Ok(())
}

/// Mark a reserved attempt as failed, banning the address once the threshold
/// is reached. The attempt was already counted by `try_attempt`.
pub fn attempt_failed(ip: &str) {
    let Ok(mut state) = limiter().lock() else {
        return;
    };
    let now = Utc::now();
    cleanup(&mut state, now);
    let count = state.attempts.get(ip).map(|(count, _)| *count).unwrap_or(0);
    if count >= MAX_ATTEMPTS {
        state
            .bans
            .insert(ip.to_owned(), now + Duration::minutes(BAN_MINUTES));
        tracing::warn!("IP {ip} banned for {BAN_MINUTES} minutes after {count} failed logins");
    }
}

pub fn clear(ip: &str) {
    let Ok(mut state) = limiter().lock() else {
        return;
    };
    state.attempts.remove(ip);
    state.bans.remove(ip);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn proxy_matching_supports_exact_and_cidr_entries() {
        assert!(proxy_matches("127.0.0.1", "127.0.0.1"));
        assert!(proxy_matches("10.0.0.0/8", "10.5.1.2"));
        assert!(!proxy_matches("10.0.0.0/8", "11.5.1.2"));
    }

    #[test]
    fn five_failures_ban_the_ip_and_success_clears_it() {
        let ip = format!("test-{}", uuid::Uuid::new_v4());
        for _ in 0..MAX_ATTEMPTS {
            assert!(try_attempt(&ip).is_ok());
            attempt_failed(&ip);
        }
        assert!(try_attempt(&ip).is_err());
        clear(&ip);
        assert!(try_attempt(&ip).is_ok());
        clear(&ip);
    }

    #[test]
    fn concurrent_attempts_are_reserved_before_verification() {
        let ip = format!("test-burst-{}", uuid::Uuid::new_v4());
        for _ in 0..MAX_ATTEMPTS {
            assert!(try_attempt(&ip).is_ok());
        }
        assert!(try_attempt(&ip).is_err());
        clear(&ip);
    }
}

#[cfg(test)]
mod exp_props {
    use super::*;
    use proptest::prelude::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    fn ipv4_string() -> impl Strategy<Value = String> {
        any::<u32>().prop_map(|bits| std::net::Ipv4Addr::from(bits).to_string())
    }

    proptest! {
        #![proptest_config(ProptestConfig {
            failure_persistence: None,
            .. ProptestConfig::default()
        })]

        #[test]
        fn exp_proxy_matches_its_own_exact_string(address in ipv4_string()) {
            prop_assert!(proxy_matches(&address, &address));
        }

        #[test]
        fn exp_proxy_slash_32_matches_only_that_ipv4(
            base in ipv4_string(),
            other in ipv4_string(),
        ) {
            let cidr = format!("{base}/32");
            prop_assert!(proxy_matches(&cidr, &base));
            prop_assume!(other != base);
            prop_assert!(!proxy_matches(&cidr, &other));
        }

        #[test]
        fn exp_proxy_matches_never_panics_on_invalid_strings(
            entry in any::<String>(),
            address in any::<String>(),
        ) {
            let _ = proxy_matches(&entry, &address);
        }
    }

    #[test]
    fn exp_five_failures_ban_and_clear_restores() {
        static NEXT_KEY: AtomicU64 = AtomicU64::new(0);
        let ip = format!("exp-prop-{}", NEXT_KEY.fetch_add(1, Ordering::Relaxed));
        for _ in 0..4 {
            assert!(
                try_attempt(&ip).is_ok(),
                "not banned before the fifth failure"
            );
            attempt_failed(&ip);
        }
        assert!(try_attempt(&ip).is_ok(), "fifth attempt must be allowed");
        attempt_failed(&ip);
        assert!(try_attempt(&ip).is_err(), "the fifth failure must ban {ip}");
        clear(&ip);
        assert!(try_attempt(&ip).is_ok(), "clear must restore {ip}");
        clear(&ip);
    }
}

#[cfg(test)]
mod exp_counterexamples {
    use super::*;

    #[test]
    #[ignore = "EXP counterexample: 0.0.0.0/0 trusts every IPv4 address"]
    fn exp_counterexample_slash_zero_trusts_world() {
        assert!(
            !proxy_matches("0.0.0.0/0", "8.8.8.8"),
            "/0 must not match a public address"
        );
    }
}
