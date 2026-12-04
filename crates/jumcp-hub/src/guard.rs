use std::collections::HashMap;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use axum::http::HeaderMap;
use ipnet::IpNet;
use jumcp_wire::{random_hex, verify_pow};

const NONCE_TTL: Duration = Duration::from_secs(5 * 60);
const MAX_NONCES: usize = 100_000;
const MAX_RATES: usize = 100_000;

#[derive(Debug)]
struct NonceRecord {
    exp: Instant,
    bits: u32,
    used: bool,
}

#[derive(Debug)]
struct RateRecord {
    count: u32,
    reset_at: Instant,
}

#[derive(Default)]
struct GuardInner {
    nonces: HashMap<String, NonceRecord>,
    rates: HashMap<String, RateRecord>,
}

pub struct PairGuard {
    inner: Mutex<GuardInner>,
}

impl Default for PairGuard {
    fn default() -> Self {
        Self::new()
    }
}

impl PairGuard {
    pub fn new() -> Self {
        Self {
            inner: Mutex::new(GuardInner::default()),
        }
    }

    pub fn challenge(&self, bits: u32) -> Option<(String, i64)> {
        let nonce = random_hex(16);
        let now_instant = Instant::now();
        let exp = now_instant + NONCE_TTL;
        let exp_unix_ms = chrono_now_ms() + NONCE_TTL.as_millis() as i64;

        let mut g = self.inner.lock().expect("guard mutex poisoned");
        if g.nonces.len() >= MAX_NONCES {
            g.nonces.retain(|_, r| r.exp > now_instant && !r.used);
            if g.nonces.len() >= MAX_NONCES {
                return None;
            }
        }
        g.nonces.insert(
            nonce.clone(),
            NonceRecord {
                exp,
                bits,
                used: false,
            },
        );
        Some((nonce, exp_unix_ms))
    }

    /// Atomically verifies PoW and marks the nonce spent under a single lock acquisition.
    pub fn spend(&self, nonce: &str, solution: &str, required_bits: u32) -> Result<(), &'static str> {
        let now = Instant::now();
        let mut g = self.inner.lock().expect("guard mutex poisoned");
        let Some(rec) = g.nonces.get_mut(nonce) else {
            return Err("unknown_nonce");
        };
        if rec.used {
            return Err("nonce_reused");
        }
        if now > rec.exp {
            return Err("nonce_expired");
        }
        let target = required_bits.max(rec.bits);
        if !verify_pow(nonce, solution, target) {
            return Err("insufficient_work");
        }
        rec.used = true;
        Ok(())
    }

    /// Per-bucket fixed-window rate limiter; returns remaining quota or `Err(retry_after_secs)`.
    pub fn check_rate(&self, scope: &str, bucket: &str, limit: u32, window: Duration) -> Result<u32, u64> {
        if limit == 0 {
            return Ok(u32::MAX);
        }
        let key = format!("{scope}:{bucket}");
        let now = Instant::now();
        let mut g = self.inner.lock().expect("guard mutex poisoned");
        if !g.rates.contains_key(&key) && g.rates.len() >= MAX_RATES {
            g.rates.retain(|_, rec| now <= rec.reset_at);
            if g.rates.len() >= MAX_RATES {
                return Err(60);
            }
        }
        match g.rates.get_mut(&key) {
            None => {
                g.rates.insert(
                    key,
                    RateRecord {
                        count: 1,
                        reset_at: now + window,
                    },
                );
                Ok(limit.saturating_sub(1))
            }
            Some(rec) if now > rec.reset_at => {
                rec.count = 1;
                rec.reset_at = now + window;
                Ok(limit.saturating_sub(1))
            }
            Some(rec) if rec.count >= limit => {
                let secs = rec.reset_at.saturating_duration_since(now).as_secs().max(1);
                Err(secs)
            }
            Some(rec) => {
                rec.count += 1;
                Ok(limit.saturating_sub(rec.count))
            }
        }
    }

    /// Evicts ALL expired nonces (used or unused) and stale rate windows.
    pub fn sweep(&self) {
        let now = Instant::now();
        let mut g = self.inner.lock().expect("guard mutex poisoned");
        g.nonces.retain(|_, rec| now <= rec.exp);
        g.rates
            .retain(|_, rec| now <= rec.reset_at + Duration::from_secs(3600));
    }

    #[cfg(test)]
    pub fn nonce_count(&self) -> usize {
        self.inner.lock().expect("guard mutex poisoned").nonces.len()
    }
}

pub fn client_ip(peer: IpAddr, headers: &HeaderMap, trusted: &[IpNet]) -> IpAddr {
    let is_trusted = trusted.iter().any(|net| net.contains(&peer));
    if !is_trusted {
        return peer;
    }
    if let Some(real_ip) = headers
        .get("x-real-ip")
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.trim().parse::<IpAddr>().ok())
    {
        return real_ip;
    }
    if let Some(xff) = headers.get("x-forwarded-for").and_then(|v| v.to_str().ok()) {
        // Walk right-to-left skipping trusted proxies to resist leftmost header spoofing.
        for part in xff.rsplit(',') {
            if let Ok(ip) = part.trim().parse::<IpAddr>() {
                if !trusted.iter().any(|net| net.contains(&ip)) {
                    return ip;
                }
            }
        }
    }
    peer
}

pub fn family_bucket(ip: IpAddr) -> String {
    match ip {
        IpAddr::V4(v4) => {
            let octets = v4.octets();
            let masked = Ipv4Addr::new(octets[0], octets[1], octets[2], 0);
            format!("{masked}/24")
        }
        IpAddr::V6(v6) => {
            if let Some(v4) = v6.to_ipv4_mapped() {
                let octets = v4.octets();
                let masked = Ipv4Addr::new(octets[0], octets[1], octets[2], 0);
                return format!("{masked}/24");
            }
            let segs = v6.segments();
            let masked = Ipv6Addr::new(segs[0], segs[1], segs[2], segs[3], 0, 0, 0, 0);
            format!("{masked}/64")
        }
    }
}

pub fn chrono_now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::HeaderValue;
    use jumcp_wire::solve_pow;
    use std::sync::Arc;
    use tokio::sync::Barrier;

    #[tokio::test]
    async fn concurrent_pow_spend_allows_only_one_winner() {
        let guard = Arc::new(PairGuard::new());
        let (nonce, _) = guard.challenge(8).unwrap();
        let sol = solve_pow(&nonce, 8);

        let n = 16;
        let barrier = Arc::new(Barrier::new(n));
        let mut handles = Vec::with_capacity(n);
        for _ in 0..n {
            let g = Arc::clone(&guard);
            let b = Arc::clone(&barrier);
            let nonce = nonce.clone();
            let sol = sol.clone();
            handles.push(tokio::spawn(async move {
                b.wait().await;
                g.spend(&nonce, &sol, 8)
            }));
        }

        let mut ok_count = 0;
        let mut reused_count = 0;
        for h in handles {
            match h.await.unwrap() {
                Ok(()) => ok_count += 1,
                Err("nonce_reused") => reused_count += 1,
                Err(other) => panic!("unexpected err: {other}"),
            }
        }
        assert_eq!(ok_count, 1);
        assert_eq!(reused_count, n - 1);
    }

    #[test]
    fn unused_expired_nonces_are_swept() {
        let guard = PairGuard::new();
        {
            let mut g = guard.inner.lock().unwrap();
            g.nonces.insert(
                "expired_unused".into(),
                NonceRecord {
                    exp: Instant::now() - Duration::from_secs(1),
                    bits: 10,
                    used: false,
                },
            );
            g.nonces.insert(
                "fresh_unused".into(),
                NonceRecord {
                    exp: Instant::now() + Duration::from_secs(60),
                    bits: 10,
                    used: false,
                },
            );
        }
        guard.sweep();
        assert_eq!(guard.nonce_count(), 1);
    }

    #[test]
    fn rate_limit_enforces_and_bucketing_works() {
        let guard = PairGuard::new();
        let b1 = family_bucket("198.51.100.42".parse().unwrap());
        let b2 = family_bucket("198.51.100.99".parse().unwrap());
        assert_eq!(b1, "198.51.100.0/24");
        assert_eq!(b1, b2);

        let v6 = family_bucket("2001:db8:abcd:1234::99".parse().unwrap());
        assert_eq!(v6, "2001:db8:abcd:1234::/64");

        assert_eq!(guard.check_rate("pair", &b1, 2, Duration::from_secs(60)), Ok(1));
        assert_eq!(guard.check_rate("pair", &b1, 2, Duration::from_secs(60)), Ok(0));
        assert!(guard.check_rate("pair", &b1, 2, Duration::from_secs(60)).is_err());
        // Different scope stays independent
        assert!(guard.check_rate("challenge", &b1, 2, Duration::from_secs(60)).is_ok());
    }

    #[test]
    fn client_ip_respects_trusted_proxies_only() {
        let trusted: Vec<IpNet> = vec!["127.0.0.1/32".parse().unwrap()];
        let mut headers = HeaderMap::new();
        headers.insert("x-forwarded-for", HeaderValue::from_static("1.2.3.4, 198.51.100.7"));

        // Untrusted peer cannot spoof headers
        let untrusted_peer: IpAddr = "203.0.113.5".parse().unwrap();
        assert_eq!(client_ip(untrusted_peer, &headers, &trusted), untrusted_peer);

        // Trusted peer uses rightmost untrusted IP in XFF
        let loopback: IpAddr = "127.0.0.1".parse().unwrap();
        assert_eq!(
            client_ip(loopback, &headers, &trusted),
            "198.51.100.7".parse::<IpAddr>().unwrap()
        );

        // X-Real-IP from trusted proxy takes precedence
        headers.insert("x-real-ip", HeaderValue::from_static("192.0.2.10"));
        assert_eq!(
            client_ip(loopback, &headers, &trusted),
            "192.0.2.10".parse::<IpAddr>().unwrap()
        );
    }
}
