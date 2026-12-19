//! SSRF protection and URL validation for Oracle service.

use std::net::IpAddr;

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
/// through. Callers must pin the connection to the returned addresses (via
/// reqwest `resolve_to_addrs`) so the checked addresses and the address actually
/// connected to cannot diverge.
pub async fn validated_external_addresses(
    uri: &url::Url,
) -> Result<ValidatedHostAddresses, std::io::Error> {
    let Some(host) = uri.host_str() else {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "URL has no host",
        ));
    };

    // Check for common localhost names
    if is_localhost_name(host) {
        return Ok(ValidatedHostAddresses::Blocked);
    }

    // Raw IP address (strip IPv6 brackets from `url::Url::host_str()`):
    // no DNS step to race with; enforce the internal filter directly.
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

/// Check if a hostname is a localhost variant.
pub fn is_localhost_name(host: &str) -> bool {
    let host_lower = host.trim_end_matches('.').to_ascii_lowercase();
    matches!(
        host_lower.as_str(),
        "localhost"
            | "localhost.localdomain"
            | "ip6-localhost"
            | "ip6-loopback"
            | "*.local"
            | "*.internal"
    ) || host_lower.ends_with(".local")
        || host_lower.ends_with(".internal")
}

/// Check if an IP address is internal/private.
pub fn is_internal_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(ip) => {
            if ip.is_loopback() || ip.is_broadcast() || ip.is_unspecified() {
                return true;
            }
            let octets = ip.octets();
            match octets[0] {
                0 => true,                                     // 0.0.0.0/8 (current network)
                10 => true,                                    // 10.0.0.0/8 (private)
                100 if (64..128).contains(&octets[1]) => true, // 100.64.0.0/10 (CGNAT)
                127 => true,                                   // 127.0.0.0/8 (loopback)
                169 if octets[1] == 254 => true,               // 169.254.0.0/16 (link-local)
                172 if (16..32).contains(&octets[1]) => true,  // 172.16.0.0/12 (private)
                192 => match octets[1] {
                    0 if octets[2] == 0 || octets[2] == 2 => true, // 192.0.0.0/24, 192.0.2.0/24 (test)
                    88 if octets[2] == 99 => true,                 // 192.88.99.0/24 (6to4 relay)
                    168 => true,                                   // 192.168.0.0/16 (private)
                    _ => false,
                },
                198 if octets[1] == 18 || octets[1] == 19 => true, // 198.18.0.0/15 (benchmark)
                198 if octets[1] == 51 && octets[2] == 100 => true, // 198.51.100.0/24 (TEST-NET-2)
                203 if octets[1] == 0 && octets[2] == 113 => true, // 203.0.113.0/24 (test)
                224..=239 => true,                                 // 224.0.0.0/4 (multicast)
                240..=255 => true,                                 // 240.0.0.0/4 (reserved)
                _ => false,
            }
        }
        IpAddr::V6(ip) => {
            let segments = ip.segments();
            if ip.is_loopback()
                || ip.is_unspecified()
                || ip.is_multicast()
                || ((segments[0] & 0xfe00) == 0xfc00) // fc00::/7 (unique local)
                || ((segments[0] & 0xffc0) == 0xfe80) // fe80::/10 (link-local)
                || ((segments[0] & 0xffc0) == 0xfec0) // fec0::/10 (site-local)
                || (segments[0] == 0x0064 && segments[1] == 0xff9b && segments[2..6] == [0; 4]) // 64:ff9b::/96 (NAT64)
                || (segments[0..6] == [0; 6])
            // ::/96 (deprecated IPv4-compatible, loopback, unspecified)
            {
                return true;
            }
            // Handle 6to4 prefix (2002::/16) embedding an IPv4 address (bytes 2..6).
            if segments[0] == 0x2002 {
                let embedded = std::net::Ipv4Addr::new(
                    (segments[1] >> 8) as u8,
                    segments[1] as u8,
                    (segments[2] >> 8) as u8,
                    segments[2] as u8,
                );
                return is_internal_ip(IpAddr::V4(embedded));
            }
            // Check for IPv4-mapped addresses
            if let Some(ipv4) = ip.to_ipv4_mapped() {
                return is_internal_ip(IpAddr::V4(ipv4));
            }
            false
        }
    }
}

/// Validates a URL for SSRF protection.
/// Returns Ok(()) if the URL is safe, Err with reason otherwise.
pub fn validate_url_for_ssrf(url: &str) -> Result<(), String> {
    let parsed = url::Url::parse(url).map_err(|e| format!("Invalid URL: {e}"))?;

    // Validate scheme
    let scheme = parsed.scheme();
    if !matches!(scheme, "http" | "https") {
        return Err(format!("Unsupported scheme: {scheme}"));
    }

    // Check for credentials in URL (potential security risk)
    if parsed.username() != "" || parsed.password().is_some() {
        return Err("URLs with credentials are not allowed".to_string());
    }

    // Check for non-standard ports
    if let Some(port) = parsed.port() {
        // Note: port is u16, so max is 65535 - only check for 0
        if port == 0 {
            return Err("Invalid port number".to_string());
        }
        // Block common internal service ports
        if matches!(
            port,
            22 | 23 | 25 | 53 | 110 | 143 | 993 | 995 | 3306 | 5432 | 6379 | 27017 | 9200 | 9300
        ) {
            return Err("Port not allowed for security reasons".to_string());
        }
    }

    // Check host for common SSRF bypasses
    if let Some(host) = parsed.host_str() {
        // Block IPv4-mapped IPv6 addresses
        if host.starts_with("[::ffff:") || host.starts_with("[0:0:0:0:0:ffff:") {
            return Err("IPv4-mapped IPv6 addresses are not allowed".to_string());
        }

        // Block URL-encoded hosts
        if host.contains('%') {
            return Err("URL-encoded hosts are not allowed".to_string());
        }

        // Block hosts that look like IP addresses with leading zeros (octal bypass)
        if host.split('.').any(|part| {
            part.len() > 1 && part.starts_with('0') && part.chars().all(|c| c.is_ascii_digit())
        }) {
            return Err("IP addresses with octal notation are not allowed".to_string());
        }
    }

    Ok(())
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

    #[test]
    fn test_is_internal_ip_v6() {
        assert!(is_internal_ip("::1".parse().unwrap()));
        assert!(is_internal_ip("::".parse().unwrap()));
        assert!(is_internal_ip("fc00::1".parse().unwrap()));
        assert!(is_internal_ip("fe80::1".parse().unwrap()));
        assert!(is_internal_ip("fec0::1".parse().unwrap()));
        assert!(is_internal_ip("2002:7f00:0001::".parse().unwrap()));
        assert!(is_internal_ip("2002:0a00:0001::".parse().unwrap()));
        assert!(!is_internal_ip("2002:0808:0808::".parse().unwrap()));
        assert!(is_internal_ip("64:ff9b::127.0.0.1".parse().unwrap()));
        assert!(is_internal_ip("::127.0.0.1".parse().unwrap()));
        assert!(!is_internal_ip("2001:4860:4860::8888".parse().unwrap()));
    }

    #[test]
    fn test_is_internal_ip_cgnat_and_benchmark_and_test_net_2() {
        assert!(is_internal_ip("100.64.0.1".parse().unwrap()));
        assert!(is_internal_ip("100.127.255.254".parse().unwrap()));
        assert!(is_internal_ip("198.18.0.1".parse().unwrap()));
        assert!(is_internal_ip("198.19.255.254".parse().unwrap()));
        assert!(is_internal_ip("198.51.100.42".parse().unwrap()));
        assert!(!is_internal_ip("198.60.0.1".parse().unwrap()));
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
    fn test_is_localhost_name() {
        assert!(is_localhost_name("localhost"));
        assert!(is_localhost_name("localhost."));
        assert!(is_localhost_name("LOCALHOST"));
        assert!(is_localhost_name("localhost.localdomain"));
        assert!(is_localhost_name("myhost.local."));
        assert!(!is_localhost_name("example.com"));
    }

    #[test]
    fn test_validate_url_for_ssrf() {
        assert!(validate_url_for_ssrf("https://example.com").is_ok());
        assert!(validate_url_for_ssrf("http://example.com/path").is_ok());
        assert!(validate_url_for_ssrf("ftp://example.com").is_err());
        assert!(validate_url_for_ssrf("https://user:pass@example.com").is_err());
    }
}
