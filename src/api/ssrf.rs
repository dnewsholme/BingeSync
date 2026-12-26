use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::sync::Arc;
use std::time::Duration;
use url::Url;

fn is_blocked_metadata_domain(host_lower: &str) -> bool {
    matches!(
        host_lower,
        "metadata.google.internal"
            | "metadata.goog"
            | "metadata"
            | "instance-data"
            | "metadata.azure.internal"
    )
}

fn validate_ipv4(ipv4: Ipv4Addr, allow_private: bool) -> Result<(), String> {
    let octets = ipv4.octets();
    // 169.254.0.0/16 - Link-local & cloud metadata
    if octets[0] == 169 && octets[1] == 254 {
        return Err(
            "Access to link-local and cloud metadata addresses (169.254.x.x) is forbidden"
                .to_string(),
        );
    }
    // 100.100.100.200 (Alibaba Cloud metadata)
    if octets == [100, 100, 100, 200] {
        return Err("Access to cloud metadata addresses is forbidden".to_string());
    }
    // 0.0.0.0/8 - "This network"
    if octets[0] == 0 {
        return Err("Access to 0.0.0.0/8 addresses is forbidden".to_string());
    }
    // Multicast & Broadcast
    if ipv4.is_multicast() {
        return Err("Access to multicast IPv4 addresses is forbidden".to_string());
    }
    if ipv4.is_broadcast() {
        return Err("Access to broadcast IPv4 addresses is forbidden".to_string());
    }

    if !allow_private {
        if ipv4.is_loopback() {
            return Err("Access to loopback IPv4 addresses is forbidden".to_string());
        }
        if ipv4.is_private() {
            return Err("Access to private RFC1918 IPv4 addresses is forbidden".to_string());
        }
        // CGNAT 100.64.0.0/10
        if octets[0] == 100 && (octets[1] & 0xc0) == 64 {
            return Err("Access to CGNAT (100.64.0.0/10) addresses is forbidden".to_string());
        }
    }

    Ok(())
}

fn validate_ipv6(ipv6: Ipv6Addr, allow_private: bool) -> Result<(), String> {
    // Unwrap IPv4-mapped IPv6 addresses (e.g. ::ffff:169.254.169.254)
    if let Some(mapped_v4) = ipv6.to_ipv4_mapped() {
        return validate_ipv4(mapped_v4, allow_private);
    }
    // Unwrap IPv4-compatible deprecated addresses (e.g. ::169.254.169.254)
    if let Some(compat_v4) = ipv6.to_ipv4() {
        return validate_ipv4(compat_v4, allow_private);
    }

    let segments = ipv6.segments();
    // fe80::/10 - Link-local
    if (segments[0] & 0xffc0) == 0xfe80 {
        return Err("Access to link-local IPv6 addresses is forbidden".to_string());
    }
    // fd00:ec2::/32 - AWS IMDSv2 IPv6
    if segments[0] == 0xfd00 && segments[1] == 0x0ec2 {
        return Err("Access to cloud metadata addresses is forbidden".to_string());
    }
    // :: unspecified
    if ipv6.is_unspecified() {
        return Err("Access to unspecified IPv6 address is forbidden".to_string());
    }
    // Multicast
    if ipv6.is_multicast() {
        return Err("Access to multicast IPv6 addresses is forbidden".to_string());
    }

    if !allow_private {
        if ipv6.is_loopback() {
            return Err("Access to loopback IPv6 addresses is forbidden".to_string());
        }
        // ULA fc00::/7
        if (segments[0] & 0xfe00) == 0xfc00 {
            return Err("Access to unique local IPv6 (fc00::/7) addresses is forbidden".to_string());
        }
    }

    Ok(())
}

pub fn validate_ip(ip: IpAddr, allow_private: bool) -> Result<(), String> {
    match ip {
        IpAddr::V4(v4) => validate_ipv4(v4, allow_private),
        IpAddr::V6(v6) => validate_ipv6(v6, allow_private),
    }
}

fn validate_url_with_mode(raw_url: &str, allow_private: bool) -> Result<Url, String> {
    let parsed = Url::parse(raw_url.trim()).map_err(|e| format!("Invalid URL: {}", e))?;
    let scheme = parsed.scheme();
    if scheme != "http" && scheme != "https" {
        return Err(format!(
            "Unsupported scheme '{}'. Only 'http' and 'https' are allowed",
            scheme
        ));
    }

    match parsed.host() {
        Some(url::Host::Ipv4(ipv4)) => {
            validate_ipv4(ipv4, allow_private)?;
        }
        Some(url::Host::Ipv6(ipv6)) => {
            validate_ipv6(ipv6, allow_private)?;
        }
        Some(url::Host::Domain(domain)) => {
            let host_lower = domain.trim_end_matches('.').to_ascii_lowercase();
            if is_blocked_metadata_domain(&host_lower) {
                return Err("Access to cloud metadata endpoints is forbidden".to_string());
            }
            if !allow_private && host_lower == "localhost" {
                return Err("Access to localhost is forbidden".to_string());
            }
        }
        None => return Err("URL must include a valid host".to_string()),
    }

    Ok(parsed)
}

/// Validates that a user-supplied external service URL is safe to make HTTP requests to.
/// Allows loopback and RFC1918 addresses for LAN integrations (Radarr, Sonarr, Plex, etc.)
/// while blocking non-HTTP/HTTPS schemes, cloud metadata endpoints, link-local, 0.0.0.0/8,
/// multicast, and broadcast addresses (including IPv4-mapped IPv6).
pub fn validate_integration_url(raw_url: &str) -> Result<Url, String> {
    validate_url_with_mode(raw_url, true)
}

/// Strict URL validator for external public resources (e.g., poster/image downloads).
/// Blocks loopback, RFC1918, IPv6 ULA, CGNAT, cloud metadata, link-local, and special ranges.
pub fn validate_public_url(raw_url: &str) -> Result<Url, String> {
    validate_url_with_mode(raw_url, false)
}

/// Custom DNS resolver for reqwest that validates every resolved IP against SSRF rules
/// and pins the validated SocketAddr at connect time to prevent DNS rebinding attacks.
#[derive(Debug, Clone)]
pub struct SsrfSafeDnsResolver {
    pub allow_private: bool,
}

impl reqwest::dns::Resolve for SsrfSafeDnsResolver {
    fn resolve(&self, name: reqwest::dns::Name) -> reqwest::dns::Resolving {
        let allow_private = self.allow_private;
        let host = name.as_str().to_string();
        Box::pin(async move {
            let host_lower = host.trim_end_matches('.').to_ascii_lowercase();
            if is_blocked_metadata_domain(&host_lower) {
                return Err(Box::new(std::io::Error::new(
                    std::io::ErrorKind::PermissionDenied,
                    "Access to cloud metadata endpoints is forbidden",
                )) as Box<dyn std::error::Error + Send + Sync>);
            }

            if let Ok(ip) = host_lower.parse::<IpAddr>() {
                validate_ip(ip, allow_private).map_err(|msg| {
                    Box::new(std::io::Error::new(
                        std::io::ErrorKind::PermissionDenied,
                        msg,
                    )) as Box<dyn std::error::Error + Send + Sync>
                })?;
                let addrs: reqwest::dns::Addrs =
                    Box::new(std::iter::once(SocketAddr::new(ip, 0)));
                return Ok(addrs);
            }

            let resolved = tokio::net::lookup_host((host.as_str(), 0u16)).await?;
            let mut safe_addrs = Vec::new();
            for addr in resolved {
                validate_ip(addr.ip(), allow_private).map_err(|msg| {
                    Box::new(std::io::Error::new(
                        std::io::ErrorKind::PermissionDenied,
                        format!("DNS resolved to forbidden IP {}: {}", addr.ip(), msg),
                    )) as Box<dyn std::error::Error + Send + Sync>
                })?;
                safe_addrs.push(addr);
            }
            if safe_addrs.is_empty() {
                return Err(Box::new(std::io::Error::new(
                    std::io::ErrorKind::NotFound,
                    "DNS lookup returned no addresses",
                )) as Box<dyn std::error::Error + Send + Sync>);
            }
            let addrs: reqwest::dns::Addrs = Box::new(safe_addrs.into_iter());
            Ok(addrs)
        })
    }
}

/// Builds an HTTP client safe for LAN/internal integrations (allows RFC1918/loopback,
/// blocks metadata/link-local/etc., disables redirects, enforces strict TLS).
pub fn build_integration_http_client(timeout: Duration) -> reqwest::Client {
    reqwest::Client::builder()
        .dns_resolver(Arc::new(SsrfSafeDnsResolver {
            allow_private: true,
        }))
        .redirect(reqwest::redirect::Policy::none())
        .timeout(timeout)
        .pool_max_idle_per_host(10)
        .build()
        .unwrap_or_else(|e| {
            tracing::error!(error = %e, "Failed to build integration HTTP client");
            reqwest::Client::new()
        })
}

/// Builds an HTTP client strictly for public external hosts (blocks loopback, RFC1918,
/// ULA, CGNAT, metadata/link-local, disables redirects, enforces strict TLS).
pub fn build_public_http_client(timeout: Duration) -> reqwest::Client {
    reqwest::Client::builder()
        .dns_resolver(Arc::new(SsrfSafeDnsResolver {
            allow_private: false,
        }))
        .redirect(reqwest::redirect::Policy::none())
        .timeout(timeout)
        .pool_max_idle_per_host(10)
        .build()
        .unwrap_or_else(|e| {
            tracing::error!(error = %e, "Failed to build public HTTP client");
            reqwest::Client::new()
        })
}

/// Reads a response body up to `max_bytes`, checking `Content-Length` upfront and streaming chunks.
pub async fn read_bounded_bytes(
    mut resp: reqwest::Response,
    max_bytes: usize,
) -> Result<Vec<u8>, String> {
    if let Some(len) = resp.content_length() {
        if len > max_bytes as u64 {
            return Err(format!(
                "Response size ({} bytes) exceeds maximum allowed size ({} bytes)",
                len, max_bytes
            ));
        }
    }

    let mut buf = Vec::new();
    while let Some(chunk) = resp
        .chunk()
        .await
        .map_err(|e| format!("Failed reading response body: {}", e))?
    {
        if buf.len().saturating_add(chunk.len()) > max_bytes {
            return Err(format!(
                "Response body exceeded maximum allowed size ({} bytes)",
                max_bytes
            ));
        }
        buf.extend_from_slice(&chunk);
    }

    Ok(buf)
}

/// Strips query strings/fragments and masks sensitive webhook token path segments
/// (Discord, Slack, Telegram, Gotify) for safe logging and error messages.
pub fn redact_url_secrets(raw: &str) -> String {
    let Ok(mut parsed) = Url::parse(raw.trim()) else {
        return raw.split('?').next().unwrap_or(raw).to_string();
    };

    parsed.set_query(None);
    parsed.set_fragment(None);
    let _ = parsed.set_username("");
    let _ = parsed.set_password(None);

    let host = parsed.host_str().unwrap_or("").to_ascii_lowercase();
    let path = parsed.path().to_string();

    if host.ends_with("discord.com") || host.ends_with("discordapp.com") {
        let segs: Vec<&str> = path.split('/').collect();
        if let Some(pos) = segs.iter().position(|&s| s == "webhooks") {
            if segs.len() > pos + 2 {
                let mut masked: Vec<String> = segs.iter().map(|s| (*s).to_string()).collect();
                masked[pos + 2] = "***".to_string();
                parsed.set_path(&masked.join("/"));
            }
        }
    } else if host.ends_with("slack.com") && path.starts_with("/services/") {
        parsed.set_path("/services/***/***/***");
    } else if host == "api.telegram.org" {
        let segs: Vec<&str> = path.split('/').collect();
        let masked: Vec<String> = segs
            .iter()
            .map(|s| {
                if s.starts_with("bot") && s.len() > 3 {
                    "bot***".to_string()
                } else {
                    (*s).to_string()
                }
            })
            .collect();
        parsed.set_path(&masked.join("/"));
    }

    parsed.to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_valid_integration_urls() {
        assert!(validate_integration_url("http://localhost:8989").is_ok());
        assert!(validate_integration_url("http://127.0.0.1:8989").is_ok());
        assert!(validate_integration_url("http://192.168.1.100:7878").is_ok());
        assert!(validate_integration_url("https://radarr.example.com/api/v3").is_ok());
        assert!(validate_integration_url("http://sonarr:8989").is_ok());
    }

    #[test]
    fn test_invalid_scheme() {
        assert!(validate_integration_url("file:///etc/passwd").is_err());
        assert!(validate_integration_url("gopher://127.0.0.1").is_err());
        assert!(validate_integration_url("ftp://server.local").is_err());
    }

    #[test]
    fn test_metadata_ssrf_blocked() {
        assert!(validate_integration_url("http://169.254.169.254/latest/meta-data").is_err());
        assert!(validate_integration_url("http://metadata.google.internal/computeMetadata/v1").is_err());
        assert!(validate_integration_url("http://metadata.google.internal./computeMetadata/v1").is_err());
        assert!(validate_integration_url("http://metadata.goog/").is_err());
        assert!(validate_integration_url("http://metadata.azure.internal/").is_err());
        assert!(validate_integration_url("http://100.100.100.200/").is_err());
        assert!(validate_integration_url("http://[fd00:ec2::254]/").is_err());
        assert!(validate_integration_url("http://[::ffff:169.254.169.254]/latest/meta-data").is_err());
        assert!(validate_integration_url("http://0.1.2.3/").is_err());
        assert!(validate_integration_url("http://224.0.0.1/").is_err());
        assert!(validate_integration_url("http://255.255.255.255/").is_err());
        assert!(validate_integration_url("http://[fe80::1]/").is_err());
        assert!(validate_integration_url("http://[ff02::1]/").is_err());
    }

    #[test]
    fn test_public_url_blocks_private_and_loopback() {
        assert!(validate_public_url("https://image.tmdb.org/t/p/w500/abc.jpg").is_ok());
        assert!(validate_public_url("http://127.0.0.1/poster.jpg").is_err());
        assert!(validate_public_url("http://[::1]/poster.jpg").is_err());
        assert!(validate_public_url("http://localhost/poster.jpg").is_err());
        assert!(validate_public_url("http://10.0.0.1/poster.jpg").is_err());
        assert!(validate_public_url("http://172.16.0.1/poster.jpg").is_err());
        assert!(validate_public_url("http://192.168.1.1/poster.jpg").is_err());
        assert!(validate_public_url("http://100.64.0.1/poster.jpg").is_err());
        assert!(validate_public_url("http://[fc00::1]/poster.jpg").is_err());
        assert!(validate_public_url("http://[::ffff:192.168.1.1]/poster.jpg").is_err());
    }

    #[test]
    fn test_redact_url_secrets() {
        assert_eq!(
            redact_url_secrets("https://discord.com/api/webhooks/12345/secret_token?wait=true"),
            "https://discord.com/api/webhooks/12345/***"
        );
        assert_eq!(
            redact_url_secrets("https://hooks.slack.com/services/T00/B00/XXXX"),
            "https://hooks.slack.com/services/***/***/***"
        );
        assert_eq!(
            redact_url_secrets("https://api.telegram.org/bot123456:ABC/sendMessage?chat_id=1"),
            "https://api.telegram.org/bot***/sendMessage"
        );
        assert_eq!(
            redact_url_secrets("https://gotify.example.com/message?token=secret123"),
            "https://gotify.example.com/message"
        );
    }
}
