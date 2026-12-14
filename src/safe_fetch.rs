//! SSRF-resistant HTTP fetch helper shared by URL import, replacement
//! downloads and connection-test endpoints.

use crate::error::{AppError, AppResult};
use bytes::Bytes;
use futures_util::StreamExt;
use reqwest::redirect::Policy;
use reqwest::{Client, StatusCode};
use std::net::{IpAddr, SocketAddr};
use std::time::Duration;
use url::Url;

pub const MAX_REMOTE_BYTES: usize = 512 * 1024 * 1024;

pub struct Fetched {
    pub bytes: Bytes,
    pub content_type: String,
    pub status: StatusCode,
}

fn blocked(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => {
            let raw = u32::from(v4);
            v4.is_private()
                || v4.is_loopback()
                || v4.is_link_local()
                || v4.is_unspecified()
                || v4.is_multicast()
                || v4.is_broadcast()
                || v4.is_documentation()
                // 0.0.0.0/8 "this network"
                || (raw >> 24) == 0
                // 192.0.0.0/24 IETF protocol assignments
                || (raw & 0xffff_ff00) == 0xc000_0000
                // 192.88.99.0/24 deprecated 6to4 relay anycast
                || (raw & 0xffff_ff00) == 0xc058_6300
                // 100.64.0.0/10 carrier-grade NAT (cloud metadata / internal services)
                || (raw & 0xffc0_0000) == 0x6440_0000
                // 198.18.0.0/15 benchmarking range
                || (raw & 0xfffe_0000) == 0xc612_0000
                // 240.0.0.0/4 reserved
                || (raw & 0xf000_0000) == 0xf000_0000
        }
        IpAddr::V6(v6) => {
            // IPv4-mapped addresses (::ffff:a.b.c.d) would otherwise bypass the
            // IPv4 checks and reach loopback/link-local services.
            if let Some(v4) = v6.to_ipv4_mapped() {
                return blocked(IpAddr::V4(v4));
            }
            let segments = v6.segments();
            let first = segments[0];
            // IPv4-compatible ::/96 (deprecated but still routable on some stacks).
            if segments[..6].iter().all(|&segment| segment == 0) {
                let embedded =
                    std::net::Ipv4Addr::from(((segments[6] as u32) << 16) | segments[7] as u32);
                return blocked(IpAddr::V4(embedded));
            }
            // NAT64 well-known prefix 64:ff9b::/96: validate embedded IPv4.
            if segments[0] == 0x0064
                && segments[1] == 0xff9b
                && segments[2..6].iter().all(|&segment| segment == 0)
            {
                let embedded =
                    std::net::Ipv4Addr::from(((segments[6] as u32) << 16) | segments[7] as u32);
                return blocked(IpAddr::V4(embedded));
            }
            // NAT64 local-use prefix 64:ff9b:1::/48.
            if segments[0] == 0x0064 && segments[1] == 0xff9b && segments[2] == 0x0001 {
                return true;
            }
            // 6to4 2002::/16 embeds an IPv4 address in segments 1-2.
            if first == 0x2002 {
                let embedded =
                    std::net::Ipv4Addr::from(((segments[1] as u32) << 16) | segments[2] as u32);
                return blocked(IpAddr::V4(embedded));
            }
            // Teredo 2001:0000::/32.
            if first == 0x2001 && segments[1] == 0x0000 {
                return true;
            }
            // Documentation range 2001:db8::/32.
            if first == 0x2001 && segments[1] == 0x0db8 {
                return true;
            }
            v6.is_loopback()
                || v6.is_unspecified()
                || v6.is_multicast()
                || (first & 0xfe00) == 0xfc00 // fc00::/7 unique local
                || (first & 0xffc0) == 0xfe80 // fe80::/10 link local
                || (first & 0xffc0) == 0xfec0 // fec0::/10 deprecated site-local
        }
    }
}

/// Resolve and validate every address; pin the connection to one of them so
/// a DNS rebind between validation and connect cannot bypass the check.
async fn resolve(url: &Url) -> AppResult<(String, SocketAddr)> {
    let host = url
        .host_str()
        .ok_or_else(|| AppError::BadRequest("URL has no host".into()))?
        .to_owned();
    let port = url.port_or_known_default().unwrap_or(80);
    if let Ok(ip) = host.parse::<IpAddr>() {
        if blocked(ip) {
            return Err(AppError::BadRequest("This URL host is not allowed".into()));
        }
        return Ok((host, SocketAddr::new(ip, port)));
    }
    let addresses = tokio::net::lookup_host((host.as_str(), port))
        .await
        .map_err(|error| AppError::BadRequest(format!("Failed to resolve URL host: {error}")))?
        .collect::<Vec<_>>();
    if addresses.is_empty() || addresses.iter().any(|address| blocked(address.ip())) {
        return Err(AppError::BadRequest("This URL host is not allowed".into()));
    }
    Ok((host, addresses[0]))
}

fn client(pin: Option<(&str, SocketAddr)>) -> AppResult<Client> {
    let mut builder = Client::builder()
        .user_agent("Blombooru/1.0 (safe-fetch)")
        .timeout(Duration::from_secs(30))
        .redirect(Policy::none());
    if let Some((host, address)) = pin {
        builder = builder.resolve(host, address);
    }
    builder
        .build()
        .map_err(|error| AppError::Internal(error.to_string()))
}

/// Validate a URL before any network access. Used by callers that need the
/// parsed `Url` for metadata even when they don't fetch immediately.
pub async fn validate_url(raw: &str) -> AppResult<Url> {
    let url = Url::parse(raw).map_err(|_| AppError::BadRequest("Invalid URL".into()))?;
    if !matches!(url.scheme(), "http" | "https") {
        return Err(AppError::BadRequest(
            "Only http and https URLs are supported".into(),
        ));
    }
    resolve(&url).await?;
    Ok(url)
}

pub async fn fetch(raw: &str, max_bytes: usize) -> AppResult<Fetched> {
    let mut url = validate_url(raw).await?;
    for _ in 0..5 {
        let (host, address) = resolve(&url).await?;
        let client = client(Some((host.as_str(), address)))?;
        let response = client
            .get(url.clone())
            .send()
            .await
            .map_err(|error| AppError::BadRequest(format!("Failed to fetch URL: {error}")))?;
        if response.status().is_redirection() {
            let location = response
                .headers()
                .get(reqwest::header::LOCATION)
                .and_then(|value| value.to_str().ok())
                .ok_or_else(|| AppError::BadRequest("Redirect has no location".into()))?;
            url = url
                .join(location)
                .map_err(|_| AppError::BadRequest("Invalid redirect URL".into()))?;
            if !matches!(url.scheme(), "http" | "https") {
                return Err(AppError::BadRequest(
                    "Redirect uses an unsupported scheme".into(),
                ));
            }
            continue;
        }
        let content_type = response
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .unwrap_or("application/octet-stream")
            .to_owned();
        let status = response.status();
        let mut stream = response.bytes_stream();
        let mut bytes = Vec::new();
        while let Some(chunk) = stream.next().await {
            let chunk = chunk
                .map_err(|error| AppError::BadRequest(format!("Failed to read URL: {error}")))?;
            if bytes.len() + chunk.len() > max_bytes {
                return Err(AppError::BadRequest("Remote file is too large".into()));
            }
            bytes.extend_from_slice(&chunk);
        }
        return Ok(Fetched {
            bytes: Bytes::from(bytes),
            content_type,
            status,
        });
    }
    Err(AppError::BadRequest("Too many redirects".into()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn blocks_private_and_special_addresses() {
        for raw in [
            "127.0.0.1",
            "10.0.0.1",
            "169.254.169.254",
            "::1",
            "fc00::1",
            "0.0.0.0",
            "100.64.0.1",
            "::ffff:127.0.0.1",
            "::ffff:169.254.169.254",
            "fe80::1",
            "0.1.2.3",
            "192.0.0.1",
            "192.88.99.1",
            "::127.0.0.1",
            "64:ff9b::7f00:1",
            "64:ff9b:1::1",
            "2002:7f00:1::",
            "2001::1",
            "2001:db8::1",
            "fec0::1",
        ] {
            let ip: IpAddr = raw.parse().unwrap();
            assert!(blocked(ip), "{raw} should be blocked");
        }
        let public: IpAddr = "93.184.216.34".parse().unwrap();
        assert!(!blocked(public));
    }

    #[tokio::test]
    async fn rejects_literal_private_hosts() {
        assert!(validate_url("http://127.0.0.1:8080/").await.is_err());
        assert!(validate_url("http://[::1]/").await.is_err());
        assert!(validate_url("file:///etc/passwd").await.is_err());
    }
}

#[cfg(test)]
mod exp_props {
    use super::*;
    use proptest::prelude::*;

    // Explicit range checks (rather than a single std predicate) for the
    // reserved ranges this property requires. std is used only for loopback,
    // unspecified and multicast.
    fn exp_should_block_v4(v4: std::net::Ipv4Addr) -> bool {
        let o = v4.octets();
        v4.is_loopback()
            || v4.is_unspecified()
            || v4.is_multicast()
            || o[0] == 10                                // 10/8
            || (o[0] == 172 && (16..=31).contains(&o[1])) // 172.16/12
            || (o[0] == 192 && o[1] == 168)               // 192.168/16
            || (o[0] == 169 && o[1] == 254) // 169.254/16 link-local
    }

    fn exp_should_block(ip: IpAddr) -> bool {
        match ip {
            IpAddr::V4(v4) => exp_should_block_v4(v4),
            IpAddr::V6(v6) => {
                if let Some(v4) = v6.to_ipv4_mapped() {
                    return exp_should_block_v4(v4);
                }
                let first = v6.segments()[0];
                v6.is_loopback()
                    || v6.is_unspecified()
                    || v6.is_multicast()
                    || (first & 0xfe00) == 0xfc00 // fc00::/7 unique local
                    || (first & 0xffc0) == 0xfe80 // fe80::/10 link-local
            }
        }
    }

    proptest! {
        #[test]
        fn exp_blocked_covers_special_ranges(ip in any::<IpAddr>()) {
            if exp_should_block(ip) {
                prop_assert!(blocked(ip), "expected {ip} to be blocked");
            }
        }
    }

    #[test]
    fn exp_blocked_known_special_ranges() {
        for raw in [
            "127.0.0.0",
            "127.0.0.1",
            "127.255.255.255",
            "10.0.0.0",
            "10.255.255.255",
            "172.16.0.0",
            "172.31.255.255",
            "192.168.0.0",
            "192.168.255.255",
            "169.254.0.0",
            "169.254.169.254",
            "169.254.255.255",
            "0.0.0.0",
            "::1",
            "fc00::",
            "fdff::",
            "fe80::",
            "febf::",
            "224.0.0.0",
            "239.255.255.255",
            "::ffff:10.0.0.1",
            "::ffff:169.254.169.254",
        ] {
            let ip: IpAddr = raw.parse().expect("valid IP literal");
            assert!(blocked(ip), "{raw} should be blocked");
        }
    }
}
