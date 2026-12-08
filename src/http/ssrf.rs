use std::net::IpAddr;
use std::time::Duration;

use hyper::StatusCode;
use url::{Host, Url};

use super::error::ApiError;

/// Validate a URL that the server itself was asked to fetch.
///
/// Checks the literal host and every address the name resolves to. A redirect
/// is followed by the engine's HTTP client; request-level URLs are checked here
/// before the engine sees them, and the engine's source rules are trusted in the
/// same way the C ABI trusts its host.
pub async fn validate_resolved(raw: &str, allow_private: bool) -> Result<Url, ApiError> {
    let url = parse(raw)?;
    if allow_private {
        return Ok(url);
    }
    match url.host() {
        Some(Host::Ipv4(ip)) => {
            if is_forbidden(IpAddr::V4(ip)) {
                return Err(blocked(&url));
            }
        }
        Some(Host::Ipv6(ip)) => {
            if is_forbidden(IpAddr::V6(ip)) {
                return Err(blocked(&url));
            }
        }
        Some(Host::Domain(domain)) => {
            deny_hostname(domain)?;
            let port = url.port_or_known_default().unwrap_or(80);
            let addresses = tokio::time::timeout(
                Duration::from_secs(3),
                tokio::net::lookup_host((domain, port)),
            )
            .await
            .map_err(|_| {
                ApiError::bad_request(format!("resolving {domain} timed out"))
                    .with_details(serde_json::json!({ "url": raw }))
            })?
            .map_err(|error| {
                ApiError::bad_request(format!("cannot resolve {domain}: {error}"))
                    .with_details(serde_json::json!({ "url": raw }))
            })?;
            let mut any = false;
            for address in addresses {
                any = true;
                if is_forbidden(address.ip()) {
                    return Err(blocked(&url));
                }
            }
            if !any {
                return Err(ApiError::bad_request(format!(
                    "{domain} resolved to no addresses"
                )));
            }
        }
        None => return Err(ApiError::bad_request(format!("the url has no host: {raw}"))),
    }
    Ok(url)
}

/// Validate a URL that is only used as a base for rules. Relative values are
/// allowed; an absolute value must not point at loopback or a metadata address.
pub fn validate_literal(raw: &str, allow_private: bool) -> Result<(), ApiError> {
    if allow_private {
        return Ok(());
    }
    let raw = raw.trim();
    if raw.is_empty() || !(raw.starts_with("http://") || raw.starts_with("https://")) {
        return Ok(());
    }
    let url = parse(raw)?;
    match url.host() {
        Some(Host::Ipv4(ip)) if is_forbidden(IpAddr::V4(ip)) => Err(blocked(&url)),
        Some(Host::Ipv6(ip)) if is_forbidden(IpAddr::V6(ip)) => Err(blocked(&url)),
        Some(Host::Domain(domain)) => deny_hostname(domain),
        _ => Ok(()),
    }
}

fn parse(raw: &str) -> Result<Url, ApiError> {
    let url = Url::parse(raw.trim())
        .map_err(|error| ApiError::bad_request(format!("invalid url: {error}")))?;
    match url.scheme() {
        "http" | "https" => {}
        scheme => {
            return Err(ApiError::bad_request(format!(
                "only http and https urls are accepted, not {scheme}"
            )))
        }
    }
    if url.host_str().is_none() {
        return Err(ApiError::bad_request("the url has no host"));
    }
    Ok(url)
}

fn blocked(url: &Url) -> ApiError {
    ApiError::new(
        StatusCode::BAD_REQUEST,
        "ssrf_blocked",
        "the url points at a private, loopback or metadata address",
    )
    .with_details(serde_json::json!({ "host": url.host_str() }))
}

fn deny_hostname(domain: &str) -> Result<(), ApiError> {
    let domain = domain.trim_end_matches('.').to_ascii_lowercase();
    let blocked = domain == "localhost"
        || domain.ends_with(".localhost")
        || domain.ends_with(".local")
        || domain.ends_with(".internal")
        || domain.ends_with(".home.arpa")
        || domain == "metadata.google.internal"
        || domain == "instance-data"
        || (!domain.contains('.') && !domain.contains(':'));
    if blocked {
        return Err(ApiError::new(
            StatusCode::BAD_REQUEST,
            "ssrf_blocked",
            "the url points at a local or internal hostname",
        )
        .with_details(serde_json::json!({ "host": domain })));
    }
    Ok(())
}

/// Ranges that never make sense as a fetch target for this service.
pub fn is_forbidden(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(ip) => {
            let octets = ip.octets();
            ip.is_unspecified()
                || ip.is_loopback()
                || ip.is_private()
                || ip.is_link_local()
                || ip.is_broadcast()
                || ip.is_multicast()
                || ip.is_documentation()
                // Carrier-grade NAT.
                || (octets[0] == 100 && (64..=127).contains(&octets[1]))
                // Benchmarking.
                || (octets[0] == 198 && (18..=19).contains(&octets[1]))
                // IETF protocol assignments and reserved space.
                || (octets[0] == 192 && octets[1] == 0 && octets[2] == 0)
                || octets[0] >= 240
        }
        IpAddr::V6(ip) => {
            if let Some(mapped) = ip.to_ipv4_mapped() {
                return is_forbidden(IpAddr::V4(mapped));
            }
            let segments = ip.segments();
            ip.is_unspecified()
                || ip.is_loopback()
                || ip.is_multicast()
                || (segments[0] & 0xfe00) == 0xfc00
                || (segments[0] & 0xffc0) == 0xfe80
                || (segments[0] == 0x2001 && segments[1] == 0x0db8)
                || (segments[0] == 0x64 && segments[1] == 0xff9b)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn metadata_and_loopback_are_blocked() {
        assert!(is_forbidden("127.0.0.1".parse().unwrap()));
        assert!(is_forbidden("169.254.169.254".parse().unwrap()));
        assert!(is_forbidden("10.0.0.1".parse().unwrap()));
        assert!(is_forbidden("::1".parse().unwrap()));
        assert!(is_forbidden("fd00::1".parse().unwrap()));
        assert!(!is_forbidden("93.184.216.34".parse().unwrap()));
    }

    #[test]
    fn local_hostnames_are_blocked() {
        assert!(deny_hostname("localhost").is_err());
        assert!(deny_hostname("box.local").is_err());
        assert!(deny_hostname("metadata.google.internal").is_err());
        assert!(deny_hostname("intranet").is_err());
        assert!(deny_hostname("example.com").is_ok());
    }
}
