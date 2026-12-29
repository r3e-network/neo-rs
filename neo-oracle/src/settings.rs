//! Oracle service configuration settings (matches Neo.Plugins.OracleService).

use neo_primitives::UnhandledExceptionPolicy;
use neo_primitives::constants::MAINNET_MAGIC;
use std::time::Duration;

/// Explicit override that permits `AllowPrivateHost` on MainNet.
///
/// Without this environment variable, `allow_private_host` is refused on
/// MainNet (fail closed) because it relaxes Oracle SSRF destination policy.
pub const ORACLE_ALLOW_PRIVATE_ON_MAINNET_ENV: &str = "NEO_ORACLE_ALLOW_PRIVATE_ON_MAINNET";

/// Maximum response size for oracle requests (65,535 bytes, matching C# `OracleResponse.MaxResultSize`).
pub const MAX_ORACLE_RESPONSE_SIZE: usize =
    neo_protocol::payloads::oracle_response::MAX_RESULT_SIZE;

/// Default request timeout for oracle HTTPS requests (5 seconds, matching C# `OracleSettings`).
pub const DEFAULT_ORACLE_REQUEST_TIMEOUT: Duration = Duration::from_secs(5);
/// Default maximum number of HTTPS redirects followed per oracle request.
pub const DEFAULT_ORACLE_MAX_REDIRECTS: u8 = 2;

/// Oracle service configuration settings.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OracleServiceSettings {
    /// Network magic the oracle responses are signed for.
    pub network: u32,
    /// Oracle node endpoints used for request routing (C# `Nodes`).
    pub nodes: Vec<String>,
    /// Upper bound a single oracle task may stay active.
    pub max_task_timeout: Duration,
    /// Upper bound the reference implementation allows per oracle request.
    pub max_oracle_timeout: Duration,
    /// Allow requests to private/loopback hosts under the AllowPrivate SSRF
    /// policy (still blocks link-local / cloud-metadata). Refused on MainNet
    /// unless [`ORACLE_ALLOW_PRIVATE_ON_MAINNET_ENV`] is set.
    pub allow_private_host: bool,
    /// Content types accepted in oracle responses.
    pub allowed_content_types: Vec<String>,
    /// Per-request HTTPS timeout.
    pub https_timeout: Duration,
    /// Maximum number of HTTPS redirects to follow after the initial request.
    pub max_redirects: u8,
    /// NeoFS REST/gRPC endpoint used for object retrieval.
    pub neofs_endpoint: String,
    /// Timeout applied to NeoFS operations.
    pub neofs_timeout: Duration,
    /// Pre-provisioned bearer token for NeoFS requests.
    pub neofs_bearer_token: Option<String>,
    /// Signature accompanying a pre-provisioned bearer token.
    pub neofs_bearer_signature: Option<String>,
    /// Public key matching a pre-provisioned bearer token signature.
    pub neofs_bearer_signature_key: Option<String>,
    /// Use the NeoFS wallet-connect flow for bearer tokens.
    pub neofs_wallet_connect: bool,
    /// Sign NeoFS bearer tokens automatically with the oracle wallet.
    pub neofs_auto_sign_bearer: bool,
    /// Use the gRPC transport instead of REST for NeoFS.
    pub neofs_use_grpc: bool,
    /// Start the oracle service automatically with the node.
    pub auto_start: bool,
    /// Policy applied when the service hits an unhandled exception.
    pub exception_policy: UnhandledExceptionPolicy,
    /// URL whitelist - only these URLs/patterns are allowed (empty = allow all non-blocked).
    pub url_whitelist: Vec<String>,
    /// URL blacklist - these URLs/patterns are blocked.
    pub url_blacklist: Vec<String>,
    /// Maximum response size in bytes (default: 64KB).
    pub max_response_size: usize,
    /// Enable request deduplication.
    pub enable_deduplication: bool,
}

impl Default for OracleServiceSettings {
    fn default() -> Self {
        Self {
            network: 860_833_102,
            nodes: Vec::new(),
            max_task_timeout: Duration::from_millis(432_000_000),
            max_oracle_timeout: Duration::from_millis(15_000),
            allow_private_host: false,
            allowed_content_types: vec!["application/json".to_string()],
            https_timeout: DEFAULT_ORACLE_REQUEST_TIMEOUT,
            max_redirects: DEFAULT_ORACLE_MAX_REDIRECTS,
            neofs_endpoint: "http://127.0.0.1:8080".to_string(),
            neofs_timeout: Duration::from_millis(15_000),
            neofs_bearer_token: None,
            neofs_bearer_signature: None,
            neofs_bearer_signature_key: None,
            neofs_wallet_connect: false,
            neofs_auto_sign_bearer: false,
            neofs_use_grpc: false,
            auto_start: false,
            exception_policy: UnhandledExceptionPolicy::Ignore,
            url_whitelist: Vec::new(),
            url_blacklist: Vec::new(),
            max_response_size: MAX_ORACLE_RESPONSE_SIZE,
            enable_deduplication: true,
        }
    }
}

impl OracleServiceSettings {
    /// Returns true if a content type is allowed.
    pub fn is_content_type_allowed(&self, content_type: &str) -> bool {
        self.allowed_content_types
            .iter()
            .any(|allowed| allowed.eq_ignore_ascii_case(content_type))
    }

    fn is_neofs_url_allowed(&self, url: &str) -> bool {
        if self
            .url_blacklist
            .iter()
            .any(|blocked| neofs_url_matches_rule(url, blocked))
        {
            return false;
        }
        if !self.url_whitelist.is_empty() {
            return self
                .url_whitelist
                .iter()
                .any(|allowed| neofs_url_matches_rule(url, allowed));
        }
        true
    }

    /// Validates a URL against whitelist and blacklist.
    /// Returns true if the URL is allowed.
    pub fn is_url_allowed(&self, url: &str) -> bool {
        if url
            .as_bytes()
            .get(..6)
            .is_some_and(|prefix| prefix.eq_ignore_ascii_case(b"neofs:"))
        {
            return self.is_neofs_url_allowed(url);
        }
        let Ok(parsed) = url::Url::parse(url) else {
            return false;
        };
        if parsed.scheme().eq_ignore_ascii_case("neofs") {
            return self.is_neofs_url_allowed(parsed.as_str());
        }
        let host_lower = parsed.host_str().map(normalize_host);

        // Check blacklist first (block if either raw wire or decoded path matches).
        for blocked in &self.url_blacklist {
            if url_matches_rule(
                &parsed,
                host_lower.as_deref(),
                blocked,
                PathMatchMode::AnyView,
            ) {
                return false;
            }
        }

        // If whitelist is not empty, URL must match at least one pattern in both views.
        if !self.url_whitelist.is_empty() {
            return self.url_whitelist.iter().any(|allowed| {
                url_matches_rule(
                    &parsed,
                    host_lower.as_deref(),
                    allowed,
                    PathMatchMode::AllViews,
                )
            });
        }

        true
    }

    /// Returns `true` when `network` is the Neo N3 MainNet magic.
    #[must_use]
    pub const fn is_mainnet_network(network: u32) -> bool {
        network == MAINNET_MAGIC
    }

    /// Returns `true` when the MainNet private-host override env is present.
    #[must_use]
    pub fn allow_private_on_mainnet_override() -> bool {
        std::env::var_os(ORACLE_ALLOW_PRIVATE_ON_MAINNET_ENV).is_some()
    }

    /// Ensures allowed content types are initialized with defaults and that
    /// MainNet refuses `allow_private_host` unless an explicit override exists.
    pub fn normalize(&mut self) {
        if self.allowed_content_types.is_empty() {
            self.allowed_content_types
                .push("application/json".to_string());
        }
        // Blank NeoFS bearer credentials are normalized to `None` so the
        // pre-provisioned-auth checks treat them as absent.
        for value in [
            &mut self.neofs_bearer_token,
            &mut self.neofs_bearer_signature,
            &mut self.neofs_bearer_signature_key,
        ] {
            if value.as_ref().is_some_and(|token| token.trim().is_empty()) {
                *value = None;
            }
        }
        // Ensure max_response_size has a reasonable minimum
        if self.max_response_size == 0 {
            self.max_response_size = MAX_ORACLE_RESPONSE_SIZE;
        }
        // Ensure timeout is at least 1 second
        if self.https_timeout < Duration::from_secs(1) {
            self.https_timeout = DEFAULT_ORACLE_REQUEST_TIMEOUT;
        }
        // Fail closed on MainNet: force-disable private hosts without override.
        if self.allow_private_host
            && Self::is_mainnet_network(self.network)
            && !Self::allow_private_on_mainnet_override()
        {
            tracing::error!(
                target: "neo::oracle",
                network = self.network,
                "AllowPrivateHost refused on MainNet without {ORACLE_ALLOW_PRIVATE_ON_MAINNET_ENV}; disabling"
            );
            self.allow_private_host = false;
        }
    }

    /// Validates security-sensitive settings, failing closed when MainNet would
    /// otherwise run with `allow_private_host` enabled without an override.
    pub fn validate_security_policy(&self) -> Result<(), String> {
        if self.allow_private_host
            && Self::is_mainnet_network(self.network)
            && !Self::allow_private_on_mainnet_override()
        {
            return Err(format!(
                "AllowPrivateHost is refused on MainNet unless {ORACLE_ALLOW_PRIVATE_ON_MAINNET_ENV} is set"
            ));
        }
        Ok(())
    }
}

fn normalize_host(raw: &str) -> String {
    let trimmed = raw
        .trim()
        .trim_start_matches('[')
        .trim_end_matches(']')
        .trim_end_matches('.')
        .to_ascii_lowercase();
    if let Ok(ip) = trimmed.parse::<std::net::IpAddr>() {
        let canon = match ip {
            std::net::IpAddr::V6(v6) => v6
                .to_ipv4_mapped()
                .map_or(std::net::IpAddr::V6(v6), std::net::IpAddr::V4),
            std::net::IpAddr::V4(v4) => std::net::IpAddr::V4(v4),
        };
        canon.to_string()
    } else if let Ok(host) = url::Host::parse(&trimmed) {
        match host {
            url::Host::Domain(domain) => domain.trim_end_matches('.').to_string(),
            url::Host::Ipv4(v4) => v4.to_string(),
            url::Host::Ipv6(v6) => v6
                .to_ipv4_mapped()
                .map_or_else(|| v6.to_string(), |v4| v4.to_string()),
        }
    } else {
        trimmed
    }
}

fn percent_decode_path(raw: &str) -> String {
    let bytes = raw.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let (Some(hi), Some(lo)) = (hex_val(bytes[i + 1]), hex_val(bytes[i + 2]))
        {
            out.push((hi << 4) | lo);
            i += 3;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

fn percent_decode_non_slash_path(raw: &str) -> String {
    let bytes = raw.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let (Some(hi), Some(lo)) = (hex_val(bytes[i + 1]), hex_val(bytes[i + 2]))
        {
            let decoded = (hi << 4) | lo;
            if decoded == b'/' || decoded == b'\\' {
                out.extend_from_slice(&bytes[i..i + 3]);
            } else {
                out.push(decoded);
            }
            i += 3;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn resolve_dot_segments(input: &str) -> String {
    let trailing_slash =
        input.ends_with('/') || matches!(input.rsplit('/').next(), Some("." | ".."));
    let mut segs: Vec<&str> = Vec::new();
    for seg in input.split('/') {
        match seg {
            "" | "." => {}
            ".." => {
                segs.pop();
            }
            other => segs.push(other),
        }
    }
    if segs.is_empty() {
        "/".to_string()
    } else {
        let mut out = String::with_capacity(input.len() + 1);
        for seg in segs {
            out.push('/');
            out.push_str(seg);
        }
        if trailing_slash {
            out.push('/');
        }
        out
    }
}

fn resolve_dot_segments_rfc3986(input: &str) -> String {
    let trailing_slash =
        input.ends_with('/') || matches!(input.rsplit('/').next(), Some("." | ".."));
    let body = input.strip_prefix('/').unwrap_or(input);
    let mut segs: Vec<&str> = Vec::new();
    for seg in body.split('/') {
        match seg {
            "." => {}
            ".." => {
                segs.pop();
            }
            other => segs.push(other),
        }
    }
    let mut out = String::with_capacity(input.len() + 1);
    for seg in segs {
        if seg.is_empty() {
            continue;
        }
        out.push('/');
        out.push_str(seg);
    }
    if out.is_empty() {
        "/".to_string()
    } else {
        if trailing_slash {
            out.push('/');
        }
        out
    }
}

fn percent_decode_backslash_only(raw: &str) -> String {
    let bytes = raw.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let (Some(hi), Some(lo)) = (hex_val(bytes[i + 1]), hex_val(bytes[i + 2]))
        {
            let decoded = (hi << 4) | lo;
            if decoded == b'/' {
                out.extend_from_slice(&bytes[i..i + 3]);
            } else if decoded == b'\\' {
                out.push(b'/');
            } else {
                out.push(decoded);
            }
            i += 3;
            continue;
        }
        if bytes[i] == b'\\' {
            out.push(b'/');
        } else {
            out.push(bytes[i]);
        }
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn normalize_wire_path(raw: &str) -> String {
    resolve_dot_segments(&percent_decode_non_slash_path(raw))
}

fn normalize_decoded_path(raw: &str) -> String {
    resolve_dot_segments(&percent_decode_path(raw).replace('\\', "/"))
}

fn path_views(raw: &str) -> [String; 7] {
    let decoded_unix = percent_decode_path(raw);
    let decoded_backslash = percent_decode_backslash_only(raw);
    let decoded_both = decoded_unix.replace('\\', "/");
    [
        normalize_wire_path(raw),
        resolve_dot_segments(&decoded_unix),
        resolve_dot_segments_rfc3986(&decoded_unix),
        resolve_dot_segments(&decoded_backslash),
        resolve_dot_segments_rfc3986(&decoded_backslash),
        resolve_dot_segments(&decoded_both),
        resolve_dot_segments_rfc3986(&decoded_both),
    ]
}

#[derive(Clone, Copy)]
enum PathMatchMode {
    AnyView,
    AllViews,
}

fn path_matches_rule_path(candidate: &str, pat_path: &str) -> bool {
    pat_path == "/"
        || candidate == pat_path
        || (pat_path.ends_with('/') && candidate.starts_with(pat_path))
        || candidate
            .strip_prefix(pat_path)
            .is_some_and(|rest| rest.starts_with('/'))
}

fn neofs_url_matches_rule(url: &str, rule: &str) -> bool {
    let rule = rule.trim();
    if !rule
        .as_bytes()
        .get(..6)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case(b"neofs:"))
    {
        return false;
    }
    fn normalize_neofs_path(s: &str) -> String {
        let rest = &s[6..];
        let rest = rest.split(['?', '#']).next().unwrap_or(rest);
        let decoded = percent_decode_path(rest.trim_matches('/'));
        let trimmed = decoded.trim_matches('/');
        let mut segs: Vec<String> = trimmed.split('/').map(ToOwned::to_owned).collect();
        if segs.len() >= 4
            && matches!(segs[2].as_str(), "range" | "hash")
            && let Ok((offset, length)) = neo_neofs::range::parse_range(&segs[3])
        {
            segs[3] = format!("{offset}|{length}");
        }
        segs.join("/")
    }
    let pat_path = normalize_neofs_path(rule);
    if pat_path.is_empty() {
        return true;
    }
    let url_path = normalize_neofs_path(url);
    url_path == pat_path
        || url_path
            .strip_prefix(&pat_path)
            .is_some_and(|rest| rest.starts_with('/'))
}

fn url_matches_rule(
    parsed: &url::Url,
    host_lower: Option<&str>,
    rule: &str,
    mode: PathMatchMode,
) -> bool {
    let pattern = rule.trim();
    if pattern.is_empty() {
        return false;
    }
    if pattern.contains("://") {
        let Ok(pat) = url::Url::parse(pattern) else {
            return false;
        };
        if !parsed.scheme().eq_ignore_ascii_case(pat.scheme()) {
            return false;
        }
        let pat_host = pat.host_str().map(normalize_host);
        if host_lower != pat_host.as_deref() {
            return false;
        }
        if parsed.port_or_known_default() != pat.port_or_known_default() {
            return false;
        }
        let pat_path = normalize_decoded_path(pat.path());
        let views = path_views(parsed.path());
        return match mode {
            PathMatchMode::AnyView => views.iter().any(|v| path_matches_rule_path(v, &pat_path)),
            PathMatchMode::AllViews => views.iter().all(|v| path_matches_rule_path(v, &pat_path)),
        };
    }
    let host_pat = normalize_host(pattern.trim_start_matches("*."));
    if host_pat.is_empty() {
        return false;
    }
    if host_pat.parse::<std::net::IpAddr>().is_ok() {
        return host_lower == Some(host_pat.as_str());
    }
    host_lower.is_some_and(|h| h == host_pat || h.ends_with(&format!(".{host_pat}")))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_exception_policy_remains_ignore_after_normalization() {
        let mut settings = OracleServiceSettings::default();
        let policy: UnhandledExceptionPolicy = settings.exception_policy;
        assert_eq!(policy, UnhandledExceptionPolicy::Ignore);
        assert!(!settings.auto_start);
        assert!(!settings.allow_private_host);
        assert!(!settings.neofs_wallet_connect);
        assert!(!settings.neofs_auto_sign_bearer);
        assert!(!settings.neofs_use_grpc);

        settings.allowed_content_types.clear();
        settings.max_response_size = 0;
        settings.https_timeout = Duration::ZERO;
        settings.normalize();

        assert_eq!(settings.exception_policy, policy);
        assert_eq!(settings.allowed_content_types, vec!["application/json"]);
        assert_eq!(settings.max_response_size, MAX_ORACLE_RESPONSE_SIZE);
        assert_eq!(settings.https_timeout, DEFAULT_ORACLE_REQUEST_TIMEOUT);
        assert!(!settings.auto_start);
    }

    #[test]
    fn url_rule_path_matching_requires_segment_boundary() {
        let matched = url::Url::parse("https://api.example.com/v1").unwrap();
        let nested = url::Url::parse("https://api.example.com/v1/rates").unwrap();
        let sibling = url::Url::parse("https://api.example.com/v10/rates").unwrap();
        let evil = url::Url::parse("https://api.example.com/v1evil").unwrap();

        for mode in [PathMatchMode::AnyView, PathMatchMode::AllViews] {
            assert!(url_matches_rule(
                &matched,
                Some("api.example.com"),
                "https://api.example.com/v1",
                mode,
            ));
            assert!(url_matches_rule(
                &nested,
                Some("api.example.com"),
                "https://api.example.com/v1",
                mode,
            ));
            assert!(!url_matches_rule(
                &sibling,
                Some("api.example.com"),
                "https://api.example.com/v1",
                mode,
            ));
            assert!(!url_matches_rule(
                &evil,
                Some("api.example.com"),
                "https://api.example.com/v1",
                mode,
            ));
            assert!(url_matches_rule(
                &nested,
                Some("api.example.com"),
                "https://api.example.com/v1/",
                mode,
            ));
            assert!(!url_matches_rule(
                &sibling,
                Some("api.example.com"),
                "https://api.example.com/v1/",
                mode,
            ));
        }
    }

    #[test]
    fn url_blacklist_and_whitelist_normalize_trailing_dots() {
        let mut settings = OracleServiceSettings::default();
        settings
            .url_blacklist
            .push("internal.partner.com".to_string());
        settings
            .url_blacklist
            .push("https://api.example.com/admin".to_string());

        assert!(!settings.is_url_allowed("https://internal.partner.com./data.json"));
        assert!(!settings.is_url_allowed("https://sub.internal.partner.com./data.json"));
        assert!(!settings.is_url_allowed("https://api.example.com./admin"));

        settings.url_blacklist.clear();
        settings.url_whitelist = vec!["allowed.example.com".to_string()];
        assert!(settings.is_url_allowed("https://allowed.example.com./ok"));
    }

    #[test]
    fn mainnet_refuses_allow_private_host_without_override() {
        assert!(OracleServiceSettings::is_mainnet_network(MAINNET_MAGIC));
        assert_eq!(OracleServiceSettings::default().network, MAINNET_MAGIC);

        let mut settings = OracleServiceSettings {
            allow_private_host: true,
            network: MAINNET_MAGIC,
            ..Default::default()
        };
        // No override env in this process: normalize fails closed.
        settings.normalize();
        assert!(
            !settings.allow_private_host,
            "MainNet must force-disable AllowPrivateHost without override"
        );

        let rejected = OracleServiceSettings {
            allow_private_host: true,
            network: MAINNET_MAGIC,
            ..Default::default()
        };
        assert!(rejected.validate_security_policy().is_err());

        let testnet = OracleServiceSettings {
            allow_private_host: true,
            network: 0x3554_334E,
            ..Default::default()
        };
        assert!(testnet.validate_security_policy().is_ok());
    }

    #[test]
    fn url_rules_enforce_default_ports_and_canonical_ipv6() {
        let settings = OracleServiceSettings {
            url_whitelist: vec!["https://api.example.com:443/v1".to_string()],
            url_blacklist: vec!["[2001:db8::1]".to_string(), "2001:0db8::2".to_string()],
            ..Default::default()
        };
        assert!(settings.is_url_allowed("https://api.example.com/v1"));
        assert!(!settings.is_url_allowed("https://api.example.com:8443/v1"));

        let blocked_only = OracleServiceSettings {
            url_blacklist: vec!["[2001:db8::1]".to_string(), "2001:0db8::2".to_string()],
            ..Default::default()
        };
        assert!(!blocked_only.is_url_allowed("https://[2001:db8::1]/secret"));
        assert!(!blocked_only.is_url_allowed("https://[2001:db8::2]/secret"));
    }

    #[test]
    fn url_rules_normalize_idn_host_rules() {
        for rule in ["münchen.de", "MÜNCHEN.DE", "*.münchen.de"] {
            let blocked = OracleServiceSettings {
                url_blacklist: vec![rule.to_string()],
                ..Default::default()
            };
            if rule.starts_with("*.") {
                assert!(!blocked.is_url_allowed("https://sub.münchen.de/api"));
            } else {
                assert!(!blocked.is_url_allowed("https://münchen.de/api"));
            }
        }
        let allowed = OracleServiceSettings {
            url_whitelist: vec!["MÜNCHEN.DE".to_string()],
            ..Default::default()
        };
        assert!(allowed.is_url_allowed("https://münchen.de/api"));
    }

    #[test]
    fn url_rules_normalize_paths_trailing_dots_and_neofs() {
        let blocked = OracleServiceSettings {
            url_blacklist: vec!["https://api.example.com/admin".to_string()],
            ..Default::default()
        };
        for bypass in [
            "https://api.example.com/%61dmin",
            "https://api.example.com//admin",
            "https://api.example.com/admin%2fsecret",
            "https://api.example.com/public/..%2fadmin",
        ] {
            assert!(!blocked.is_url_allowed(bypass), "bypassed: {bypass}");
        }
        assert!(blocked.is_url_allowed("https://api.example.com/administrator"));

        let dot_rules = OracleServiceSettings {
            url_blacklist: vec!["münchen.de。".to_string(), "example.com%2e".to_string()],
            ..Default::default()
        };
        assert!(!dot_rules.is_url_allowed("https://münchen.de/api"));
        assert!(!dot_rules.is_url_allowed("https://example.com/api"));

        let neofs_url = "neofs:C3swfg8MiMJ9bXbeFG6dWJTCoHp9hAEZkHezvbSwK1Cc/3nQH1L8u3eM9jt2mZCs6MyjzdjerdSzBkXCYYj4M4Znk";
        assert!(OracleServiceSettings::default().is_url_allowed(neofs_url));

        let http_only = OracleServiceSettings {
            url_whitelist: vec!["https://api.example.com".to_string()],
            ..Default::default()
        };
        assert!(!http_only.is_url_allowed(neofs_url));

        let neofs_allow = OracleServiceSettings {
            url_whitelist: vec!["neofs:C3swfg8MiMJ9bXbeFG6dWJTCoHp9hAEZkHezvbSwK1Cc".to_string()],
            ..Default::default()
        };
        assert!(neofs_allow.is_url_allowed(neofs_url));
        assert!(!neofs_allow.is_url_allowed("neofs:OtherContainer/Obj"));

        let neofs_deny = OracleServiceSettings {
            url_blacklist: vec!["neofs:".to_string()],
            ..Default::default()
        };
        assert!(!neofs_deny.is_url_allowed(neofs_url));
        for obfuscated in [
            " neofs:C3swfg8MiMJ9bXbeFG6dWJTCoHp9hAEZkHezvbSwK1Cc/Obj",
            "\tneofs:C3swfg8MiMJ9bXbeFG6dWJTCoHp9hAEZkHezvbSwK1Cc/Obj",
            "ne\tofs:C3swfg8MiMJ9bXbeFG6dWJTCoHp9hAEZkHezvbSwK1Cc/Obj",
        ] {
            assert!(
                !neofs_deny.is_url_allowed(obfuscated),
                "bypassed neofs deny: {obfuscated:?}"
            );
        }

        let neofs_range_encoded = "neofs:C3swfg8MiMJ9bXbeFG6dWJTCoHp9hAEZkHezvbSwK1Cc/3nQH1L8u3eM9jt2mZCs6MyjzdjerdSzBkXCYYj4M4Znk/range/10%7C20";
        let neofs_range_rule = "neofs:C3swfg8MiMJ9bXbeFG6dWJTCoHp9hAEZkHezvbSwK1Cc/3nQH1L8u3eM9jt2mZCs6MyjzdjerdSzBkXCYYj4M4Znk/range/10|20";
        let range_deny = OracleServiceSettings {
            url_blacklist: vec![neofs_range_rule.to_string()],
            ..Default::default()
        };
        assert!(!range_deny.is_url_allowed(neofs_range_encoded));

        let secret_deny = OracleServiceSettings {
            url_blacklist: vec!["https://api.example.com/secret".to_string()],
            ..Default::default()
        };
        let public_allow = OracleServiceSettings {
            url_whitelist: vec!["https://api.example.com/public".to_string()],
            ..Default::default()
        };
        for mixed in [
            "https://api.example.com/public/a%5cb%2f..%2f..%2fsecret",
            "https://api.example.com/admin%2f..%5csecret",
            "https://api.example.com/public/a%2fb%5c..%5c..%5csecret",
            "https://api.example.com/admin%5c..%2fsecret",
        ] {
            assert!(!secret_deny.is_url_allowed(mixed), "deny missed {mixed}");
            assert!(!public_allow.is_url_allowed(mixed), "allow missed {mixed}");
        }
        let range_allow = OracleServiceSettings {
            url_whitelist: vec![neofs_range_rule.to_string()],
            ..Default::default()
        };
        assert!(range_allow.is_url_allowed(neofs_range_encoded));

        let slash_deny = OracleServiceSettings {
            url_blacklist: vec!["https://api.example.com/admin/".to_string()],
            ..Default::default()
        };
        for bypass in [
            "https://api.example.com/admin%2f.",
            "https://api.example.com/admin/sub%2f..",
            "https://api.example.com/admin/..%2fpublic",
            "https://api.example.com/admin/..%2f",
        ] {
            assert!(
                !slash_deny.is_url_allowed(bypass),
                "bypassed slash: {bypass}"
            );
        }

        let admin_deny = OracleServiceSettings {
            url_blacklist: vec!["https://api.example.com/admin".to_string()],
            ..Default::default()
        };
        for bypass in [
            "https://api.example.com/admin/..%2fpublic",
            "https://api.example.com/admin/..%2f",
        ] {
            assert!(
                !admin_deny.is_url_allowed(bypass),
                "bypassed admin deny: {bypass}"
            );
        }

        let public_allow = OracleServiceSettings {
            url_whitelist: vec!["https://api.example.com/public".to_string()],
            ..Default::default()
        };
        assert!(public_allow.is_url_allowed("https://api.example.com/public/sub/../item"));
        for bypass in [
            "https://api.example.com/admin/..%2fpublic",
            "https://api.example.com/public/..%2fadmin",
            "https://api.example.com/admin/..%5cpublic",
        ] {
            assert!(
                !public_allow.is_url_allowed(bypass),
                "bypassed public whitelist: {bypass}"
            );
        }

        let range_lz_deny = OracleServiceSettings {
            url_blacklist: vec![neofs_range_rule.to_string()],
            ..Default::default()
        };
        for variant in [
            "neofs:C3swfg8MiMJ9bXbeFG6dWJTCoHp9hAEZkHezvbSwK1Cc/3nQH1L8u3eM9jt2mZCs6MyjzdjerdSzBkXCYYj4M4Znk/range/010|020",
            "neofs:C3swfg8MiMJ9bXbeFG6dWJTCoHp9hAEZkHezvbSwK1Cc/3nQH1L8u3eM9jt2mZCs6MyjzdjerdSzBkXCYYj4M4Znk/range/010%7C020",
        ] {
            assert!(
                !range_lz_deny.is_url_allowed(variant),
                "bypassed range leading zero: {variant}"
            );
        }
        let hash_deny = OracleServiceSettings {
            url_blacklist: vec![
                "neofs:C3swfg8MiMJ9bXbeFG6dWJTCoHp9hAEZkHezvbSwK1Cc/3nQH1L8u3eM9jt2mZCs6MyjzdjerdSzBkXCYYj4M4Znk/hash/7|8"
                    .to_string(),
            ],
            ..Default::default()
        };
        assert!(!hash_deny.is_url_allowed(
            "neofs:C3swfg8MiMJ9bXbeFG6dWJTCoHp9hAEZkHezvbSwK1Cc/3nQH1L8u3eM9jt2mZCs6MyjzdjerdSzBkXCYYj4M4Znk/hash/007|08"
        ));

        for bypass in [
            "https://api.example.com/admin%2f%2f..%2fsecret",
            "https://api.example.com/admin%5c%5c..%5csecret",
            "https://api.example.com/admin%2f%2f..",
        ] {
            assert!(
                !admin_deny.is_url_allowed(bypass),
                "bypassed rfc3986 admin deny: {bypass}"
            );
        }
        assert!(!slash_deny.is_url_allowed("https://api.example.com/admin%2f%2f.."));

        let combined = OracleServiceSettings {
            url_whitelist: vec!["https://api.example.com/public".to_string()],
            url_blacklist: vec!["https://api.example.com/public/admin".to_string()],
            ..Default::default()
        };
        for bypass in [
            "https://api.example.com/public/admin%2f%2f..%2fsecret",
            "https://api.example.com/public/a%2f%2f..%2f..%2fadmin",
        ] {
            assert!(
                !combined.is_url_allowed(bypass),
                "bypassed combined whitelist/blacklist: {bypass}"
            );
        }
    }
}
