//! Shared SSRF validation primitives for outbound HTTP/HTTPS clients
//! (Oracle HTTPS fetches and HMAC webhooks).

use std::error::Error;
use std::fmt;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

/// Typed error emitted when an outbound host or DNS answer violates SSRF policy.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SsrfBlockedError(pub String);

impl fmt::Display for SsrfBlockedError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl Error for SsrfBlockedError {}

/// Walks an error's `.source()` chain and returns `true` if any layer is an
/// [`SsrfBlockedError`].
#[must_use]
pub fn is_ssrf_blocked_error(mut err: &(dyn Error + 'static)) -> bool {
    loop {
        if err.is::<SsrfBlockedError>() {
            return true;
        }
        match err.source() {
            Some(next) => err = next,
            None => return false,
        }
    }
}

/// Returns `true` if `host` is a well-known cloud metadata hostname.
#[must_use]
pub fn is_cloud_metadata_hostname(host: &str) -> bool {
    let host_lower = host
        .trim_start_matches('[')
        .trim_end_matches(']')
        .trim_end_matches('.')
        .to_ascii_lowercase();
    matches!(
        host_lower.as_str(),
        "metadata.google.internal"
            | "metadata.goog"
            | "instance-data"
            | "instance-data.ec2.internal"
    )
}

/// Returns `true` if `ip` is AWS EC2's IPv6 Instance Metadata Service (`fd00:ec2::254`).
#[inline]
fn is_aws_ipv6_imds(ip: Ipv6Addr) -> bool {
    ip.segments() == [0xfd00, 0x0ec2, 0, 0, 0, 0, 0, 0x0254]
}

/// Extracts an embedded IPv4 address from RFC 2765/6052 SIIT IPv4-translated
/// addresses (`::ffff:0:0:0/96`), NAT64 (`64:ff9b::/96`), 6to4 (`2002::/16`),
/// or IPv4-mapped IPv6 (`::ffff:0:0/96`).
#[inline]
fn extract_embedded_ipv4(ip: Ipv6Addr) -> Option<Ipv4Addr> {
    if let Some(v4) = ip.to_ipv4_mapped() {
        return Some(v4);
    }
    let segments = ip.segments();
    // Well-known NAT64 prefix `64:ff9b::/96`
    if segments[0] == 0x0064 && segments[1] == 0xff9b && segments[2..6] == [0; 4] {
        return Some(Ipv4Addr::new(
            (segments[6] >> 8) as u8,
            segments[6] as u8,
            (segments[7] >> 8) as u8,
            segments[7] as u8,
        ));
    }
    // SIIT IPv4-translated prefix `::ffff:0:0:0/96` (RFC 2765)
    if segments[0..6] == [0, 0, 0, 0, 0xffff, 0] {
        return Some(Ipv4Addr::new(
            (segments[6] >> 8) as u8,
            segments[6] as u8,
            (segments[7] >> 8) as u8,
            segments[7] as u8,
        ));
    }
    // 6to4 prefix `2002::/16`
    if segments[0] == 0x2002 {
        return Some(Ipv4Addr::new(
            (segments[1] >> 8) as u8,
            segments[1] as u8,
            (segments[2] >> 8) as u8,
            segments[2] as u8,
        ));
    }
    None
}

/// Returns `true` if `host` is a loopback, link-local, or cloud-metadata hostname.
#[must_use]
pub fn is_localhost_name(host: &str) -> bool {
    let host_lower = host
        .trim_start_matches('[')
        .trim_end_matches(']')
        .trim_end_matches('.')
        .to_ascii_lowercase();
    is_cloud_metadata_hostname(&host_lower)
        || matches!(
            host_lower.as_str(),
            "localhost"
                | "localhost.localdomain"
                | "ip6-localhost"
                | "ip6-loopback"
                | "*.local"
                | "*.internal"
        )
        || host_lower.ends_with(".localhost")
        || host_lower.ends_with(".local")
        || host_lower.ends_with(".internal")
}

/// Returns `true` when `ip` is IPv4/IPv6 link-local (includes cloud metadata
/// `169.254.169.254` and `fe80::/10`), including common embedding forms.
#[must_use]
pub fn is_link_local_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(ip) => {
            let octets = ip.octets();
            octets[0] == 169 && octets[1] == 254
        }
        IpAddr::V6(ip) => {
            if is_aws_ipv6_imds(ip) {
                return true;
            }
            let segments = ip.segments();
            if (segments[0] & 0xffc0) == 0xfe80 {
                return true;
            }
            if let Some(ipv4) = extract_embedded_ipv4(ip) {
                return is_link_local_ip(IpAddr::V4(ipv4));
            }
            false
        }
    }
}

/// Returns `true` for destinations that remain reachable when private hosts are
/// explicitly allowed: loopback, RFC1918 private, and IPv6 ULA — never
/// link-local / cloud-metadata ranges.
#[must_use]
pub fn is_permitted_private_destination(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(ip) => {
            if ip.is_loopback() {
                return true;
            }
            let octets = ip.octets();
            match octets[0] {
                10 => true,
                172 if (16..32).contains(&octets[1]) => true,
                192 if octets[1] == 168 => true,
                _ => false,
            }
        }
        IpAddr::V6(ip) => {
            if is_aws_ipv6_imds(ip) {
                return false;
            }
            if ip.is_loopback() {
                return true;
            }
            let segments = ip.segments();
            if (segments[0] & 0xfe00) == 0xfc00 {
                return true;
            }
            if let Some(ipv4) = extract_embedded_ipv4(ip) {
                return is_permitted_private_destination(IpAddr::V4(ipv4));
            }
            false
        }
    }
}

/// Returns `true` when `ip` should be blocked under the given private-host policy.
///
/// When `allow_private` is `false`, every [`is_internal_ip`] destination is
/// blocked. When `true`, loopback/RFC1918/ULA are permitted, but link-local
/// (cloud metadata) and other non-permitted internal ranges stay blocked.
#[must_use]
pub fn is_blocked_by_ssrf_policy(ip: IpAddr, allow_private: bool) -> bool {
    if !is_internal_ip(ip) {
        return false;
    }
    if allow_private && is_permitted_private_destination(ip) {
        return false;
    }
    true
}

/// Returns `true` if `ip` belongs to any private, loopback, link-local (incl.
/// cloud metadata `169.254.169.254`), CGNAT, multicast, broadcast, unspecified,
/// reserved, NAT64, 6to4-embedding-internal, or IPv4-mapped-internal range.
#[must_use]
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
                || ((segments[0] & 0xfe00) == 0xfc00) // fc00::/7 (unique local, incl. AWS IMDS fd00:ec2::254)
                || ((segments[0] & 0xffc0) == 0xfe80) // fe80::/10 (link-local)
                || ((segments[0] & 0xffc0) == 0xfec0) // fec0::/10 (site-local)
                || (segments[0] == 0x0064 && segments[1] == 0xff9b && segments[2] == 0x0001) // 64:ff9b:1::/48 (local-use NAT64)
                || (segments[0] == 0x0100 && segments[1..4] == [0; 3]) // 100::/64 (RFC 6666 discard-only)
                || (segments[0] == 0x2001 && segments[1] == 0x0000) // 2001::/32 (RFC 4380 Teredo)
                || (segments[0] == 0x2001 && segments[1] == 0x0002 && segments[2] == 0x0000) // 2001:2::/48 (RFC 5180 benchmarking)
                || (segments[0] == 0x2001 && (segments[1] & 0xfff0) == 0x0010) // 2001:10::/28 (ORCHID)
                || (segments[0] == 0x2001 && (segments[1] & 0xfff0) == 0x0020) // 2001:20::/28 (ORCHIDv2)
                || (segments[0] == 0x2001 && segments[1] == 0x0db8) // 2001:db8::/32 (RFC 3849 documentation)
                || (segments[0..6] == [0; 6])
            // ::/96 (deprecated IPv4-compatible, loopback, unspecified)
            {
                return true;
            }
            if let Some(ipv4) = extract_embedded_ipv4(ip) {
                return is_internal_ip(IpAddr::V4(ipv4));
            }
            false
        }
    }
}

/// Returns `true` for port `0` and common internal infrastructure service ports.
#[must_use]
pub const fn is_blocked_sensitive_port(port: u16) -> bool {
    matches!(
        port,
        0 | 22 | 23 | 25 | 53 | 110 | 143 | 993 | 995 | 3306 | 5432 | 6379 | 27017 | 9200 | 9300
    )
}

/// Returns `true` when `host` uses IPv4-mapped IPv6 literal syntax.
#[must_use]
pub fn is_blocked_ipv4_mapped_literal(host: &str) -> bool {
    let lower = host.to_ascii_lowercase();
    lower.starts_with("[::ffff:") || lower.starts_with("[0:0:0:0:0:ffff:")
}

/// Returns `true` when `host` is an all-numeric dot-separated IPv4 notation
/// with at least one leading-zero (octal) octet (e.g. `0177.0.0.1`), without
/// false-positiving on legitimate DNS hostnames such as `01.example.com`.
#[must_use]
pub fn is_octal_ipv4_notation(host: &str) -> bool {
    let mut parts = host.split('.').peekable();
    if parts.peek().is_none() {
        return false;
    }
    let mut has_leading_zero = false;
    for part in parts {
        if part.is_empty() || !part.chars().all(|c| c.is_ascii_digit()) {
            return false;
        }
        if part.len() > 1 && part.starts_with('0') {
            has_leading_zero = true;
        }
    }
    has_leading_zero
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn internal_ip_covers_ipv4_ipv6_cgnat_nat64_6to4_and_mapped() {
        for blocked in [
            "0.0.0.0",
            "10.0.0.1",
            "100.64.0.1",
            "100.127.255.254",
            "127.0.0.1",
            "169.254.169.254",
            "172.16.0.1",
            "192.168.1.1",
            "198.18.0.1",
            "198.51.100.42",
            "203.0.113.1",
            "::1",
            "::",
            "fc00::1",
            "fe80::1",
            "fec0::1",
            "64:ff9b:1::a00:5",
            "64:ff9b::127.0.0.1",
            "64:ff9b::a9fe:a9fe",
            "64:ff9b::",
            "::127.0.0.1",
            "::ffff:169.254.169.254",
            "2002:7f00:0001::",
            "2002:0a00:0001::",
        ] {
            let ip: IpAddr = blocked.parse().unwrap();
            assert!(is_internal_ip(ip), "expected blocked: {blocked}");
        }
        for allowed in [
            "1.1.1.1",
            "8.8.8.8",
            "198.60.0.1",
            "2001:4860:4860::8888",
            "2002:0808:0808::",
            "64:ff9b::808:808",
        ] {
            let ip: IpAddr = allowed.parse().unwrap();
            assert!(!is_internal_ip(ip), "expected allowed: {allowed}");
        }
    }

    #[test]
    fn localhost_names_and_error_chain_detection() {
        assert!(is_localhost_name("localhost"));
        assert!(is_localhost_name("LOCALHOST."));
        assert!(is_localhost_name("foo.localhost"));
        assert!(is_localhost_name("metadata.google.internal."));
        assert!(is_cloud_metadata_hostname("metadata.google.internal."));
        assert!(is_localhost_name("svc.local."));
        assert!(!is_localhost_name("example.com"));
        assert!(!is_cloud_metadata_hostname("localhost"));

        #[derive(Debug)]
        struct Wrapper(SsrfBlockedError);
        impl fmt::Display for Wrapper {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                write!(f, "wrap: {}", self.0)
            }
        }
        impl Error for Wrapper {
            fn source(&self) -> Option<&(dyn Error + 'static)> {
                Some(&self.0)
            }
        }
        let wrapped = Wrapper(SsrfBlockedError("blocked".to_string()));
        assert!(is_ssrf_blocked_error(&wrapped));
        assert!(!is_ssrf_blocked_error(&std::io::Error::other("timeout")));
    }

    #[test]
    fn allow_private_policy_permits_rfc1918_but_not_link_local() {
        for allowed in [
            "127.0.0.1",
            "10.0.0.1",
            "172.16.0.1",
            "192.168.1.1",
            "::1",
            "fc00::1",
        ] {
            let ip: IpAddr = allowed.parse().unwrap();
            assert!(
                is_permitted_private_destination(ip),
                "expected permitted private: {allowed}"
            );
            assert!(
                !is_blocked_by_ssrf_policy(ip, true),
                "allow_private should permit {allowed}"
            );
            assert!(
                is_blocked_by_ssrf_policy(ip, false),
                "strict policy should block {allowed}"
            );
        }
        for blocked in [
            "169.254.169.254",
            "fe80::1",
            "100.64.0.1",
            "0.0.0.0",
            "::ffff:169.254.169.254",
        ] {
            let ip: IpAddr = blocked.parse().unwrap();
            assert!(
                is_blocked_by_ssrf_policy(ip, true),
                "allow_private must still block {blocked}"
            );
            assert!(is_link_local_ip(ip) || is_internal_ip(ip));
        }
        assert!(!is_blocked_by_ssrf_policy(
            "8.8.8.8".parse().unwrap(),
            false
        ));
    }
}
