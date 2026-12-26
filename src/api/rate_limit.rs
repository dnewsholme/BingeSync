use axum::{
    extract::{ConnectInfo, Request},
    http::{HeaderMap, StatusCode},
    middleware::Next,
    response::{IntoResponse, Response},
    Json,
};
use std::{
    collections::HashMap,
    net::{IpAddr, SocketAddr},
    sync::{Arc, Mutex, OnceLock},
    time::{Duration, Instant},
};

const MAX_RATE_LIMIT_ENTRIES: usize = 10_000;
const MAX_KEY_LEN: usize = 64;

#[derive(Clone)]
pub struct RateLimiter {
    // Map of client identifier -> list of request timestamps
    requests: Arc<Mutex<HashMap<String, Vec<Instant>>>>,
    max_requests: usize,
    window: Duration,
    enabled: bool,
}

impl RateLimiter {
    pub fn new(max_requests: usize, window: Duration) -> Self {
        let enabled = std::env::var("RATE_LIMIT_ENABLED")
            .map(|v| !v.eq_ignore_ascii_case("false") && v != "0")
            .unwrap_or(true);

        Self {
            requests: Arc::new(Mutex::new(HashMap::new())),
            max_requests,
            window,
            enabled,
        }
    }

    /// Checks if a client IP is allowed. Returns Ok(()) if permitted, or Err(retry_after_secs) if rate limited.
    pub fn check(&self, client_id: &str) -> Result<(), u64> {
        if !self.enabled {
            return Ok(());
        }

        let key = if client_id.len() > MAX_KEY_LEN {
            &client_id[..MAX_KEY_LEN]
        } else {
            client_id
        };

        let now = Instant::now();
        let cutoff = now.checked_sub(self.window).unwrap_or(now);
        let mut map = self.requests.lock().unwrap();

        // Periodic pruning if map grows large
        if map.len() > 1000 {
            map.retain(|_, timestamps| {
                timestamps.retain(|&ts| ts > cutoff);
                !timestamps.is_empty()
            });
        }

        // Enforce hard cap by evicting the oldest entry
        if !map.contains_key(key) && map.len() >= MAX_RATE_LIMIT_ENTRIES {
            if let Some(oldest_key) = map
                .iter()
                .min_by_key(|(_, ts)| ts.last().copied().unwrap_or(now))
                .map(|(k, _)| k.clone())
            {
                map.remove(&oldest_key);
            }
        }

        let timestamps = map.entry(key.to_string()).or_default();
        timestamps.retain(|&ts| ts > cutoff);

        if timestamps.len() >= self.max_requests {
            let oldest = timestamps.first().copied().unwrap_or(now);
            let elapsed = now.duration_since(oldest);
            let retry_after = self.window.saturating_sub(elapsed).as_secs().max(1);
            return Err(retry_after);
        }

        timestamps.push(now);
        Ok(())
    }
}

fn ip_in_cidr(ip: IpAddr, cidr: &str) -> bool {
    if let Ok(exact) = cidr.parse::<IpAddr>() {
        return ip == exact;
    }
    let Some((net_str, prefix_str)) = cidr.split_once('/') else {
        return false;
    };
    let (Ok(net_ip), Ok(prefix)) = (net_str.parse::<IpAddr>(), prefix_str.parse::<u8>()) else {
        return false;
    };
    match (ip, net_ip) {
        (IpAddr::V4(a), IpAddr::V4(b)) if prefix <= 32 => {
            let mask = if prefix == 0 {
                0u32
            } else {
                u32::MAX << (32 - prefix)
            };
            (u32::from(a) & mask) == (u32::from(b) & mask)
        }
        (IpAddr::V6(a), IpAddr::V6(b)) if prefix <= 128 => {
            let mask = if prefix == 0 {
                0u128
            } else {
                u128::MAX << (128 - prefix)
            };
            (u128::from(a) & mask) == (u128::from(b) & mask)
        }
        _ => false,
    }
}

fn is_trusted_proxy(peer_ip: IpAddr, trusted_proxies: &[String]) -> bool {
    match peer_ip {
        IpAddr::V4(v4) => {
            if v4.is_loopback() || v4.is_private() {
                return true;
            }
        }
        IpAddr::V6(v6) => {
            if v6.is_loopback() || (v6.segments()[0] & 0xfe00) == 0xfc00 {
                return true;
            }
            if let Some(v4) = v6.to_ipv4_mapped() {
                if v4.is_loopback() || v4.is_private() {
                    return true;
                }
            }
        }
    }
    trusted_proxies.iter().any(|entry| ip_in_cidr(peer_ip, entry))
}

pub fn extract_client_ip(headers: &HeaderMap) -> String {
    extract_client_ip_with_peer(headers, None, &[])
}

pub fn extract_client_ip_with_peer(
    headers: &HeaderMap,
    peer_ip: Option<IpAddr>,
    trusted_proxies: &[String],
) -> String {
    let trust_forwarded = match peer_ip {
        Some(ip) => is_trusted_proxy(ip, trusted_proxies),
        None => false,
    };

    if trust_forwarded {
        // Take the rightmost X-Forwarded-For IP (appended by the trusted proxy, defeating leftmost spoofing)
        if let Some(forwarded) = headers.get("x-forwarded-for").and_then(|v| v.to_str().ok()) {
            if let Some(client_ip) = forwarded.split(',').rev().find(|s| !s.trim().is_empty()) {
                let trimmed = client_ip.trim();
                let capped = if trimmed.len() > MAX_KEY_LEN {
                    &trimmed[..MAX_KEY_LEN]
                } else {
                    trimmed
                };
                return capped.to_string();
            }
        }

        if let Some(real_ip) = headers.get("x-real-ip").and_then(|v| v.to_str().ok()) {
            let trimmed = real_ip.trim();
            if !trimmed.is_empty() {
                let capped = if trimmed.len() > MAX_KEY_LEN {
                    &trimmed[..MAX_KEY_LEN]
                } else {
                    trimmed
                };
                return capped.to_string();
            }
        }
    }

    peer_ip
        .map(|ip| ip.to_string())
        .unwrap_or_else(|| "127.0.0.1".to_string())
}

pub async fn auth_rate_limit_middleware(req: Request, next: Next) -> Response {
    static LIMITER: OnceLock<RateLimiter> = OnceLock::new();
    let limiter = LIMITER.get_or_init(|| RateLimiter::new(30, Duration::from_secs(60)));
    apply_limiter(limiter, req, next).await
}

pub async fn setup_rate_limit_middleware(req: Request, next: Next) -> Response {
    static LIMITER: OnceLock<RateLimiter> = OnceLock::new();
    let limiter = LIMITER.get_or_init(|| RateLimiter::new(15, Duration::from_secs(60)));
    apply_limiter(limiter, req, next).await
}

pub async fn webhook_rate_limit_middleware(req: Request, next: Next) -> Response {
    static LIMITER: OnceLock<RateLimiter> = OnceLock::new();
    let limiter = LIMITER.get_or_init(|| RateLimiter::new(300, Duration::from_secs(60)));
    apply_limiter(limiter, req, next).await
}

pub async fn import_rate_limit_middleware(req: Request, next: Next) -> Response {
    static LIMITER: OnceLock<RateLimiter> = OnceLock::new();
    let limiter = LIMITER.get_or_init(|| RateLimiter::new(60, Duration::from_secs(60)));
    apply_limiter(limiter, req, next).await
}

async fn apply_limiter(limiter: &RateLimiter, req: Request, next: Next) -> Response {
    let peer_ip = req
        .extensions()
        .get::<ConnectInfo<SocketAddr>>()
        .map(|ci| ci.0.ip());
    let trusted_proxies: Vec<String> = req
        .extensions()
        .get::<crate::api::AppState>()
        .map(|s| s.config.trusted_proxies.clone())
        .unwrap_or_default();

    let client_ip = extract_client_ip_with_peer(req.headers(), peer_ip, &trusted_proxies);

    match limiter.check(&client_ip) {
        Ok(()) => next.run(req).await,
        Err(retry_after) => (
            StatusCode::TOO_MANY_REQUESTS,
            [
                ("Retry-After", retry_after.to_string()),
                ("Content-Type", "application/json".to_string()),
            ],
            Json(serde_json::json!({
                "error": "Too many requests. Please slow down.",
                "retry_after_seconds": retry_after
            })),
        )
            .into_response(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_rate_limiter_allows_up_to_max() {
        let limiter = RateLimiter::new(3, Duration::from_secs(60));
        assert!(limiter.check("1.2.3.4").is_ok());
        assert!(limiter.check("1.2.3.4").is_ok());
        assert!(limiter.check("1.2.3.4").is_ok());
        assert!(limiter.check("1.2.3.4").is_err());
        // Different IP is not affected
        assert!(limiter.check("5.6.7.8").is_ok());
    }
}
