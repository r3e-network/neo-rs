//! SSRF protection and URL validation for Oracle service and shared outbound HTTP clients.

pub use neo_p2p::ssrf::{
    SsrfBlockedError, is_blocked_ipv4_mapped_literal, is_blocked_sensitive_port, is_internal_ip,
    is_localhost_name, is_octal_ipv4_notation, is_ssrf_blocked_error,
};
use std::net::IpAddr;

/// Shared `reqwest` DNS resolver that resolves every host once, validates ALL
/// returned addresses against [`is_internal_ip`], and returns only those
/// validated addresses so DNS rebinding or multi-record fallback cannot bypass
/// SSRF policy.
#[derive(Debug, Default, Clone, Copy)]
pub struct SsrfGuardDnsResolver;

impl reqwest::dns::Resolve for SsrfGuardDnsResolver {
    fn resolve(&self, name: reqwest::dns::Name) -> reqwest::dns::Resolving {
        let host = name.as_str().to_string();
        Box::pin(async move {
            if is_localhost_name(&host) {
                return Err(Box::new(SsrfBlockedError(format!(
                    "target host '{host}' is blocked by SSRF policy"
                )))
                    as Box<dyn std::error::Error + Send + Sync>);
            }
            let addrs: Vec<std::net::SocketAddr> = tokio::net::lookup_host((host.as_str(), 0))
                .await
                .map_err(|err| Box::new(err) as Box<dyn std::error::Error + Send + Sync>)?
                .collect();
            if addrs.is_empty() {
                return Err(Box::new(std::io::Error::new(
                    std::io::ErrorKind::AddrNotAvailable,
                    "DNS lookup returned no addresses",
                ))
                    as Box<dyn std::error::Error + Send + Sync>);
            }
            for addr in &addrs {
                if is_internal_ip(addr.ip()) {
                    return Err(Box::new(SsrfBlockedError(format!(
                        "target '{host}' resolved to disallowed IP {}",
                        addr.ip()
                    )))
                        as Box<dyn std::error::Error + Send + Sync>);
                }
            }
            Ok(Box::new(addrs.into_iter()) as reqwest::dns::Addrs)
        })
    }
}

/// Outcome of resolving and validating a remote URL host against the SSRF policy.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ValidatedHostAddresses {
    /// Host is a validated non-internal IP literal; connect directly without pinning.
    Literal,
    /// Host DNS resolved to one or more validated non-internal addresses to pin.
    Resolved(Vec<std::net::SocketAddr>),
    /// Host is localhost, internal, or otherwise blocked by SSRF policy.
    Blocked,
}

/// Resolves the URL host and returns the validated socket addresses the request
/// may connect to, or [`ValidatedHostAddresses::Blocked`] when blocked.
///
/// EVERY resolved address is checked — inspecting only the first record
/// lets multi-address responses or DNS rebinds slip an internal target
/// through.
pub async fn validated_external_addresses(
    uri: &url::Url,
) -> Result<ValidatedHostAddresses, std::io::Error> {
    let Some(host) = uri.host_str() else {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "URL has no host",
        ));
    };

    if is_localhost_name(host) {
        return Ok(ValidatedHostAddresses::Blocked);
    }

    let literal_host = host.trim_start_matches('[').trim_end_matches(']');
    if let Ok(ip) = literal_host.parse::<IpAddr>() {
        return Ok(if is_internal_ip(ip) {
            ValidatedHostAddresses::Blocked
        } else {
            ValidatedHostAddresses::Literal
        });
    }

    let mut addrs = Vec::new();
    for addr in tokio::net::lookup_host((host, 0u16)).await? {
        if is_internal_ip(addr.ip()) {
            return Ok(ValidatedHostAddresses::Blocked);
        }
        addrs.push(addr);
    }

    if addrs.is_empty() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::AddrNotAvailable,
            "DNS lookup returned no addresses",
        ));
    }

    Ok(ValidatedHostAddresses::Resolved(addrs))
}

/// Checks whether a parsed URL targets a blocked localhost name or internal IP literal.
pub fn validate_url_host_literal(uri: &url::Url) -> Result<(), SsrfBlockedError> {
    let Some(host) = uri.host() else {
        return Err(SsrfBlockedError("URL has no host".to_string()));
    };
    match host {
        url::Host::Ipv4(v4) if is_internal_ip(IpAddr::V4(v4)) => Err(SsrfBlockedError(format!(
            "target IP '{v4}' is blocked by SSRF policy"
        ))),
        url::Host::Ipv6(v6) if is_internal_ip(IpAddr::V6(v6)) => Err(SsrfBlockedError(format!(
            "target IP '{v6}' is blocked by SSRF policy"
        ))),
        url::Host::Domain(domain) if is_localhost_name(domain) => Err(SsrfBlockedError(format!(
            "target host '{domain}' is blocked by SSRF policy"
        ))),
        _ => Ok(()),
    }
}

/// Validates a URL for SSRF protection.
/// Returns `Ok(())` if the URL is safe, `Err` with reason otherwise.
pub fn validate_url_for_ssrf(url: &str) -> Result<(), String> {
    let parsed = url::Url::parse(url).map_err(|e| format!("Invalid URL: {e}"))?;

    let scheme = parsed.scheme();
    if !matches!(scheme, "http" | "https") {
        return Err(format!("Unsupported scheme: {scheme}"));
    }

    if parsed.username() != "" || parsed.password().is_some() {
        return Err("URLs with credentials are not allowed".to_string());
    }

    if let Some(port) = parsed.port()
        && is_blocked_sensitive_port(port)
    {
        return Err(if port == 0 {
            "Invalid port number".to_string()
        } else {
            "Port not allowed for security reasons".to_string()
        });
    }

    if let Some(host) = parsed.host_str() {
        if is_blocked_ipv4_mapped_literal(host) {
            return Err("IPv4-mapped IPv6 addresses are not allowed".to_string());
        }
        if host.contains('%') {
            return Err("URL-encoded hosts are not allowed".to_string());
        }
        if is_octal_ipv4_notation(host) {
            return Err("IP addresses with octal notation are not allowed".to_string());
        }
    }

    validate_url_host_literal(&parsed).map_err(|err| err.0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_is_internal_ip_v4() {
        assert!(is_internal_ip("127.0.0.1".parse().unwrap()));
        assert!(is_internal_ip("10.0.0.1".parse().unwrap()));
        assert!(is_internal_ip("192.168.1.1".parse().unwrap()));
        assert!(is_internal_ip("172.16.0.1".parse().unwrap()));
        assert!(is_internal_ip("0.0.0.0".parse().unwrap()));
        assert!(!is_internal_ip("8.8.8.8".parse().unwrap()));
        assert!(!is_internal_ip("1.1.1.1".parse().unwrap()));
    }

    #[tokio::test]
    async fn validated_external_addresses_strips_ipv6_brackets() {
        let public_v6 = url::Url::parse("https://[2001:4860:4860::8888]/data").unwrap();
        assert_eq!(
            validated_external_addresses(&public_v6).await.unwrap(),
            ValidatedHostAddresses::Literal
        );

        let local_v6 = url::Url::parse("https://[::1]/secret").unwrap();
        assert_eq!(
            validated_external_addresses(&local_v6).await.unwrap(),
            ValidatedHostAddresses::Blocked
        );
    }

    #[test]
    fn test_validate_url_for_ssrf() {
        assert!(validate_url_for_ssrf("https://example.com").is_ok());
        assert!(validate_url_for_ssrf("http://example.com/path").is_ok());
        assert!(validate_url_for_ssrf("ftp://example.com").is_err());
        assert!(validate_url_for_ssrf("https://user:pass@example.com").is_err());
        assert!(validate_url_for_ssrf("https://169.254.169.254/latest").is_err());
        assert!(validate_url_for_ssrf("https://2852039166/latest").is_err());
        assert!(validate_url_for_ssrf("https://localhost./").is_err());
    }
}
