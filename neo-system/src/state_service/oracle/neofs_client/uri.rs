//! `neofs:` URI parsing.
//!
//! Ports neo-go `pkg/services/helpers/neofs.parseNeoFSURL` (used by the
//! oracle request handler and the block/state fetchers), including the
//! `net/url.Parse` step its Go callers run first. URI form:
//!
//! ```text
//! neofs:<Container-ID>/<Object-ID>[/<Command>[/<Params>]]
//! ```
//!
//! The parser mirrors Go 1.27 `net/url` for the surface this crate
//! observes: scheme extraction (`getScheme`), the fragment cut in
//! `url.Parse`, query splitting, the opaque/authority/relative-path
//! branches, and every `url.Error` text the surface can produce (quoted
//! with Go `strconv.Quote` semantics). Go applies no escape validation to
//! the opaque part; this parser matches that too.

use crate::state_service::oracle::neofs_client::address::ObjectAddress;
use crate::state_service::oracle::neofs_client::error::NeoFsError;
use crate::state_service::oracle::neofs_client::ids::{ContainerId, ObjectId};

/// The `neofs` URI scheme name (neo-go `URIScheme`).
pub const URI_SCHEME: &str = "neofs";

/// URI command requesting the full object payload (the default when no
/// command is present).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UriCommand {
    /// Fetch the object payload.
    Payload,
    /// Fetch the serialized object header (neo-go `headerCmd`).
    Header,
    /// Fetch a payload range (neo-go `rangeCmd`): `range/<offset>|<length>`.
    Range {
        /// Range start.
        offset: u64,
        /// Range byte count.
        length: u64,
    },
    /// Fetch a payload hash (neo-go `hashCmd`): `hash[/<offset>|<length>]`;
    /// no range hashes the full payload via the header checksum.
    Hash {
        /// `None` hashes the whole payload, `Some` the given range.
        range: Option<(u64, u64)>,
    },
}

/// A parsed `neofs:` URI: the resolved object address plus the command path
/// (the remainder after the object ID, e.g. `range/1|2`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedUri {
    /// Resolved container/object pair.
    pub address: ObjectAddress,
    /// Command path after the object ID (`""` for the default payload
    /// request, and any residual path such as `range/1|2` otherwise).
    pub rest: String,
}

/// Parses a `neofs:` URI string the way neo-go does.
///
/// Errors carry the exact diagnostics of the reference chain
/// (`net/url.Parse` followed by `parseNeoFSURL`): `url.Error` texts
/// surface as [`NeoFsError::Parse`], sentinel wording as the dedicated
/// variants, and ID validation failures wrap the neofs-sdk-go decode
/// error text.
pub fn parse_neofs_uri(raw: &str) -> Result<ParsedUri, NeoFsError> {
    const MAX_NEOFS_URI_LEN: usize = 4096;
    if raw.len() > MAX_NEOFS_URI_LEN {
        return Err(NeoFsError::MissingObject);
    }
    let url = go_url_parse(raw).map_err(NeoFsError::Parse)?;

    if url.scheme != URI_SCHEME {
        return Err(NeoFsError::InvalidScheme);
    }

    // Non-opaque forms (authority form, `neofs:/path`, bare `neofs:`) leave
    // Go's `url.Opaque` empty; parseNeoFSURL then finds no object ID.
    let Some(opaque) = url.opaque else {
        return Err(NeoFsError::MissingObject);
    };

    // strings.Cut(opaque, "/"): container ID, remainder.
    let Some((cid_part, rest_part)) = opaque.split_once('/') else {
        return Err(NeoFsError::MissingObject);
    };
    // strings.Cut(rest, "/"): object ID, command path.
    let (oid_part, rest) = rest_part.split_once('/').unwrap_or((rest_part, ""));

    let container = ContainerId::from_base58(cid_part)?;
    let object = ObjectId::from_base58(oid_part)?;

    Ok(ParsedUri {
        address: ObjectAddress { container, object },
        rest: rest.to_string(),
    })
}

/// Resolves the command of a parsed URI the way Go's `GetWithClient`
/// dispatches it (`""` payload, `range`, `header`, `hash`); anything else
/// is rejected with neo-go's `ErrInvalidCommand` wording.
pub fn resolve_command(rest: &str) -> Result<UriCommand, NeoFsError> {
    let (command, params) = rest.split_once('/').unwrap_or((rest, ""));
    match command {
        "" => Ok(UriCommand::Payload),
        "range" => {
            let (offset, length) =
                crate::state_service::oracle::neofs_client::range::parse_range(params)?;
            Ok(UriCommand::Range { offset, length })
        }
        "header" => Ok(UriCommand::Header),
        "hash" if params.is_empty() => Ok(UriCommand::Hash { range: None }),
        "hash" => {
            let range = crate::state_service::oracle::neofs_client::range::parse_range(params)?;
            Ok(UriCommand::Hash { range: Some(range) })
        }
        _ => Err(NeoFsError::InvalidCommand),
    }
}

// ---------------------------------------------------------------------------
// Go net/url parity layer
// ---------------------------------------------------------------------------

/// The `net/url.URL` surface `parseNeoFSURL` observes.
struct GoUrl {
    /// ASCII-lowercased scheme (Go lowercases inside `Parse`).
    scheme: String,
    /// The opaque part; `None` when the URL resolved to an authority or
    /// path form (Go `Opaque == ""`).
    opaque: Option<String>,
}

/// Ports `net/url.Parse` (Go 1.27): cuts the fragment, parses the rest,
/// then validates the fragment. Parse errors quote the fragment-cut URL;
/// fragment validation errors quote the full input (`url.Error` wrapping).
fn go_url_parse(raw: &str) -> Result<GoUrl, String> {
    let (u, frag) = match raw.split_once('#') {
        Some((u, frag)) => (u, frag),
        None => (raw, ""),
    };

    let url = go_parse(u).map_err(|detail| format!("parse {}: {detail}", go_quote(u)))?;

    if !frag.is_empty() {
        // setFragment validates percent-escapes (encodeFragment mode); its
        // errors wrap the full raw URL.
        validate_escapes(frag).map_err(|detail| format!("parse {}: {detail}", go_quote(raw)))?;
    }
    Ok(url)
}

/// Ports `net/url.parse` for `viaRequest == false`.
fn go_parse(u: &str) -> Result<GoUrl, String> {
    // stringContainsCTLByte: bytes < 0x20 or == 0x7f.
    if u.bytes().any(|b| b < 0x20 || b == 0x7f) {
        return Err("net/url: invalid control character in URL".to_string());
    }

    if u == "*" {
        // Go's "*" special case sets Path only; Opaque stays empty.
        return Ok(GoUrl {
            scheme: String::new(),
            opaque: None,
        });
    }

    let (scheme, rest) = get_scheme(u)?;
    let scheme = scheme.to_ascii_lowercase();

    // Query split: the ForceQuery form (`...?` with a single '?') drops
    // the trailing '?'; otherwise the first '?' starts the query.
    let rest = if rest.ends_with('?') && rest.matches('?').count() == 1 {
        &rest[..rest.len() - 1]
    } else if let Some((before, _)) = rest.split_once('?') {
        before
    } else {
        rest
    };

    if !rest.starts_with('/') {
        if !scheme.is_empty() {
            // Rootless paths per RFC 3986 are opaque; Go applies no
            // escape validation to the opaque part.
            return Ok(GoUrl {
                scheme,
                opaque: Some(rest.to_string()),
            });
        }
        // Relative URL: the first path segment must not carry a colon
        // (golang.org/issue/16822).
        let segment = match rest.split_once('/') {
            Some((segment, _)) => segment,
            None => rest,
        };
        if segment.contains(':') {
            return Err("first path segment in URL cannot contain colon".to_string());
        }
    }

    // Authority form: with a scheme, or scheme-less but not "///".
    if (!scheme.is_empty() || !rest.starts_with("///")) && rest.starts_with("//") {
        let after = &rest[2..];
        let (authority, path) = match after.split_once('/') {
            Some((authority, path)) => (authority, path),
            None => (after, ""),
        };
        parse_authority(&scheme, authority)?;
        validate_escapes(path)?; // setPath
        Ok(GoUrl {
            scheme,
            opaque: None,
        })
    } else if !scheme.is_empty() {
        // OmitHost form (`neofs:/x`): the remainder is a path.
        validate_escapes(rest)?;
        Ok(GoUrl {
            scheme,
            opaque: None,
        })
    } else {
        validate_escapes(rest)?; // relative path
        Ok(GoUrl {
            scheme,
            opaque: None,
        })
    }
}

/// Ports `net/url.getScheme`: a scheme is `[a-zA-Z][a-zA-Z0-9+.-]*`;
/// anything else before the ':' leaves the URL scheme-less (not an error).
/// Only a leading ':' errors.
fn get_scheme(raw: &str) -> Result<(String, &str), String> {
    for (index, byte) in raw.as_bytes().iter().enumerate() {
        match *byte {
            b'a'..=b'z' | b'A'..=b'Z' => {}
            b'0'..=b'9' | b'+' | b'-' | b'.' => {
                if index == 0 {
                    return Ok((String::new(), raw));
                }
            }
            b':' => {
                if index == 0 {
                    return Err("missing protocol scheme".to_string());
                }
                return Ok((raw[..index].to_string(), &raw[index + 1..]));
            }
            _ => return Ok((String::new(), raw)),
        }
    }
    Ok((String::new(), raw))
}

/// Ports `net/url.parseAuthority`: splits userinfo at the last '@',
/// validates it, then validates the host.
fn parse_authority(scheme: &str, authority: &str) -> Result<(), String> {
    let (userinfo, host) = match authority.rfind('@') {
        Some(at) => (&authority[..at], &authority[at + 1..]),
        None => ("", authority),
    };
    if !valid_userinfo(userinfo) {
        return Err("net/url: invalid userinfo".to_string());
    }
    match userinfo.split_once(':') {
        None => validate_escapes(userinfo)?,
        Some((username, password)) => {
            validate_escapes(username)?;
            validate_escapes(password)?;
        }
    }
    parse_host(scheme, host)
}

/// Ports `net/url.parseHost` for the schemes this crate handles (any
/// non-`http`/`https` scheme takes its port from the last colon).
///
/// Bracketed IP literals are validated for escapes, the optional port and
/// the IPv4 rejection; Go additionally rejects malformed IPv6 text through
/// `netip.ParseAddr` (its `invalid host: ...` wording is out of scope) —
/// such literals never appear in real `neofs:` URIs, which are rejected
/// with `MissingObject` once the host parses.
fn parse_host(scheme: &str, host: &str) -> Result<(), String> {
    match host.rfind('[') {
        Some(open) if open > 0 => Err("invalid IP-literal".to_string()),
        Some(0) => {
            let close = host
                .rfind(']')
                .ok_or_else(|| "missing ']' in host".to_string())?;
            let colon_port = &host[close + 1..];
            if !valid_optional_port(colon_port) {
                return Err(format!(
                    "invalid port {} after host",
                    go_quote_bytes(&host.as_bytes()[close + 1..])
                ));
            }
            validate_escapes(colon_port)?;
            let hostname = &host[1..close];
            // RFC 6874: "%25" introduces the zone identifier; the host part
            // may only %-encode non-ASCII, the zone anything host-legal.
            let (literal, zone) = match hostname.find("%25") {
                Some(zone) => (&hostname[..zone], Some(&hostname[zone..])),
                None => (hostname, None),
            };
            validate_host(literal)?;
            if let Some(zone) = zone {
                validate_zone(zone)?;
            }
            // RFC 3986: only IPv6 addresses may be bracketed; Go rejects
            // IPv4 literals (IPv4-mapped IPv6 stays allowed).
            if literal.parse::<std::net::Ipv4Addr>().is_ok() {
                return Err("invalid IP-literal".to_string());
            }
            Ok(())
        }
        _ => {
            if let Some(first) = host.find(':') {
                let port_at = if scheme == "http" || scheme == "https" {
                    first
                } else {
                    host.rfind(':').unwrap_or(first)
                };
                let colon_port = &host[port_at..];
                if !valid_optional_port(colon_port) {
                    return Err(format!(
                        "invalid port {} after host",
                        go_quote_bytes(&host.as_bytes()[port_at..])
                    ));
                }
            }
            validate_host(host)
        }
    }
}

/// Validates a host or zone substring the way `unescape(_, mode)` does: raw
/// ASCII bytes Go would escape are rejected, and a `%XX` escape is only
/// accepted when `accepts` takes its decoded byte (RFC 3986 §3.2.2). `%25`
/// is always accepted.
fn validate_host_part(s: &str, accepts: impl Fn(u8) -> bool) -> Result<(), String> {
    let bytes = s.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'%' => {
                let (hi, lo) = escape_hex(bytes, i)?;
                let decoded = (unhex(hi) << 4) | unhex(lo);
                if !s[i..].starts_with("%25") && !accepts(decoded) {
                    return Err(format!(
                        "invalid URL escape {}",
                        go_quote_bytes(&bytes[i..i + 3])
                    ));
                }
                i += 3;
            }
            b if b < 0x80 && should_escape_host(b) => {
                return Err(format!(
                    "invalid character {} in host name",
                    go_quote_bytes(&bytes[i..i + 1])
                ));
            }
            _ => i += 1,
        }
    }
    Ok(())
}

/// Validates a host substring the way `unescape(_, encodeHost)` does:
/// ASCII bytes Go would escape are rejected outright, and `%XX` escapes
/// may only introduce non-ASCII bytes.
fn validate_host(s: &str) -> Result<(), String> {
    validate_host_part(s, |decoded| decoded >= 0x80)
}

/// Validates a zone identifier the way `unescape(_, encodeZone)` does:
/// host-legal raw bytes, plus `%XX` escapes for anything host-legal once
/// decoded (spaces allowed, per RFC 6874's Windows reality).
fn validate_zone(s: &str) -> Result<(), String> {
    validate_host_part(s, |decoded| decoded == b' ' || !should_escape_host(decoded))
}

/// Validates percent-escapes the way `unescape` does for the path,
/// fragment and userinfo modes: every `%` must start a `%XX` hex escape.
fn validate_escapes(s: &str) -> Result<(), String> {
    let bytes = s.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            escape_hex(bytes, i)?;
            i += 3;
        } else {
            i += 1;
        }
    }
    Ok(())
}

/// Validates the `%XX` escape at `bytes[i]`, returning the two hex
/// nibbles; failures carry Go's `EscapeError` text (at most three bytes
/// from the failing escape).
fn escape_hex(bytes: &[u8], i: usize) -> Result<(u8, u8), String> {
    if i + 2 >= bytes.len() || !ishex(bytes[i + 1]) || !ishex(bytes[i + 2]) {
        let mut bad = &bytes[i..];
        if bad.len() > 3 {
            bad = &bad[..3];
        }
        return Err(format!("invalid URL escape {}", go_quote_bytes(bad)));
    }
    Ok((bytes[i + 1], bytes[i + 2]))
}

/// Go's `shouldEscape(c, encodeHost)` for ASCII bytes: the unreserved set,
/// sub-delims, plus `:`, `[]`, and Go's lenient `<>"` additions. Only
/// space, controls and `\`/`^`/`` ` ``/`{`/`|`/`}` are rejected (verified
/// empirically against net/url).
fn should_escape_host(b: u8) -> bool {
    !matches!(b,
        b'0'..=b'9'
        | b'a'..=b'z'
        | b'A'..=b'Z'
        | b'-' | b'_' | b'.' | b'~'
        | b'!' | b'$' | b'&' | b'\'' | b'(' | b')' | b'*' | b'+' | b',' | b';' | b'='
        | b':' | b'[' | b']' | b'<' | b'>' | b'"')
}

/// Go's `validOptionalPort`: empty or `:` followed by ASCII digits.
fn valid_optional_port(port: &str) -> bool {
    let bytes = port.as_bytes();
    if bytes.is_empty() {
        return true;
    }
    if bytes[0] != b':' {
        return false;
    }
    bytes[1..].iter().all(|b| b.is_ascii_digit())
}

/// Go's `validUserinfo` charset (RFC 3986 userinfo plus Go's lenient '@').
fn valid_userinfo(s: &str) -> bool {
    s.chars().all(|c| {
        matches!(c,
            'A'..='Z'
            | 'a'..='z'
            | '0'..='9'
            | '-' | '.' | '_' | ':' | '~' | '!' | '$' | '&'
            | '\'' | '(' | ')' | '*' | '+' | ',' | ';' | '=' | '%' | '@')
    })
}

/// Go's `ishex`.
fn ishex(b: u8) -> bool {
    b.is_ascii_digit() || (b'a'..=b'f').contains(&b) || (b'A'..=b'F').contains(&b)
}

/// Go's `unhex`.
fn unhex(b: u8) -> u8 {
    9 * (b >> 6) + (b & 15)
}

/// Quotes a string like Go's `strconv.Quote` (`%q`), which the net/url
/// error texts embed. ASCII is exact; non-ASCII runes pass through unless
/// Go's `strconv.IsPrint` excludes them (C1 controls, separators, format
/// characters, private use, noncharacters), in which case they escape as
/// `\uXXXX` / `\UXXXXXXXX` with lowercase hex digits.
fn go_quote(s: &str) -> String {
    const MAX_QUOTE_LEN: usize = 512;
    let truncated = if s.len() > MAX_QUOTE_LEN {
        let mut end = MAX_QUOTE_LEN;
        while end > 0 && !s.is_char_boundary(end) {
            end -= 1;
        }
        &s[..end]
    } else {
        s
    };
    let mut out = String::with_capacity(truncated.len() + 2);
    out.push('"');
    for c in truncated.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\u{7}' => out.push_str("\\a"),
            '\u{8}' => out.push_str("\\b"),
            '\u{c}' => out.push_str("\\f"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '\u{b}' => out.push_str("\\v"),
            c if (c as u32) < 0x20 || (c as u32) == 0x7f => {
                out.push_str(&format!("\\x{:02x}", c as u32));
            }
            c if is_non_printable_rune(c) => {
                let code = c as u32;
                if code < 0x1_0000 {
                    out.push_str(&format!("\\u{code:04x}"));
                } else {
                    out.push_str(&format!("\\U{code:08x}"));
                }
            }
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

/// The non-ASCII code points Go's `strconv.IsPrint` excludes: the C1
/// controls, the Unicode separator (Zs/Zl/Zp) and format (Cf) categories,
/// private use, and noncharacters. Unassigned blocks are not enumerated —
/// only the ranges the net/url surface is likely to observe.
fn is_non_printable_rune(c: char) -> bool {
    let code = c as u32;
    if matches!(code,
        0x80..=0x9f
        | 0xa0 | 0xad
        | 0x600..=0x605 | 0x61c | 0x6dd | 0x70f | 0x8e2
        | 0x1680 | 0x180e
        | 0x2000..=0x200f
        | 0x2028..=0x202f
        | 0x205f..=0x2065
        | 0x2066..=0x206f
        | 0x3000
        | 0xe000..=0xf8ff
        | 0xfeff
        | 0xfff9..=0xfffb
    ) {
        return true;
    }
    // Noncharacters (U+xFFFE / U+xFFFF in every plane) and the two
    // supplementary private-use areas.
    (code & 0xfffe) == 0xfffe
        || (0xf_0000..=0xf_fffd).contains(&code)
        || (0x10_0000..=0x10_fffd).contains(&code)
}

/// Quotes raw bytes like Go's `strconv.Quote` over an arbitrary Go
/// string: valid UTF-8 is quoted as text, invalid bytes as `\xNN`.
fn go_quote_bytes(bytes: &[u8]) -> String {
    const MAX_QUOTE_LEN: usize = 512;
    let bytes = &bytes[..bytes.len().min(MAX_QUOTE_LEN)];
    match std::str::from_utf8(bytes) {
        Ok(s) => go_quote(s),
        Err(_) => {
            let mut out = String::with_capacity(bytes.len() + 2);
            out.push('"');
            for byte in bytes {
                out.push_str(&format!("\\x{byte:02x}"));
            }
            out.push('"');
            out
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // neo-go `neofs_test.go` vectors.
    const C: &str = "C3swfg8MiMJ9bXbeFG6dWJTCoHp9hAEZkHezvbSwK1Cc";
    const O: &str = "3nQH1L8u3eM9jt2mZCs6MyjzdjerdSzBkXCYYj4M4Znk";

    #[test]
    fn parses_valid_uris() {
        let base = format!("neofs:{C}/{O}");
        for (raw, rest) in [
            (base.clone(), ""),
            (format!("{base}/"), ""),
            (format!("{base}/range/1|2"), "range/1|2"),
            (format!("{base}?query#frag"), ""),
        ] {
            let parsed = parse_neofs_uri(&raw).expect("valid URI");
            assert_eq!(parsed.address.to_base58(), format!("{C}/{O}"), "{raw}");
            assert_eq!(parsed.rest, rest, "{raw}");
        }
        // The scheme is lowercased before comparison.
        assert!(parse_neofs_uri(&format!("NEOFS:{C}/{O}")).is_ok());
    }

    #[test]
    fn rejects_sentinel_cases() {
        assert!(matches!(
            parse_neofs_uri(&format!("neoffs:{C}/{O}")),
            Err(NeoFsError::InvalidScheme)
        ));
        // Scheme-less URLs parse (no error) and fail scheme comparison.
        assert!(matches!(
            parse_neofs_uri("foo"),
            Err(NeoFsError::InvalidScheme)
        ));
        assert!(matches!(
            parse_neofs_uri(""),
            Err(NeoFsError::InvalidScheme)
        ));
        assert!(matches!(
            parse_neofs_uri("*"),
            Err(NeoFsError::InvalidScheme)
        ));
        // Non-opaque forms leave Opaque empty: the object ID is missing.
        for raw in [
            format!("neofs:{C}"),
            "neofs:".to_string(),
            "neofs:/x".to_string(),
            "neofs:*".to_string(),
            "neofs://host/x".to_string(),
        ] {
            assert!(
                matches!(parse_neofs_uri(&raw), Err(NeoFsError::MissingObject)),
                "{raw}"
            );
        }
        assert!(matches!(
            parse_neofs_uri(&format!("neofs:{C}ooo/{O}")),
            Err(NeoFsError::InvalidContainer { .. })
        ));
        assert!(matches!(
            parse_neofs_uri(&format!("neofs:{C}/ooo{O}")),
            Err(NeoFsError::InvalidObject { .. })
        ));
    }

    #[test]
    fn mirrors_url_parse_errors() {
        // Go: parse ":foo": missing protocol scheme
        assert_eq!(
            parse_neofs_uri(":foo").unwrap_err().to_string(),
            "URL parse error: parse \":foo\": missing protocol scheme"
        );
        // Go: parse "fo o:bar": first path segment in URL cannot contain colon
        assert_eq!(
            parse_neofs_uri("fo o:bar").unwrap_err().to_string(),
            "URL parse error: parse \"fo o:bar\": first path segment in URL cannot contain colon"
        );
        // Go: parse "cache_object:foo/bar": ... (same wording)
        assert_eq!(
            parse_neofs_uri("cache_object:foo/bar")
                .unwrap_err()
                .to_string(),
            "URL parse error: parse \"cache_object:foo/bar\": first path segment in URL cannot contain colon"
        );
        // Go: parse "neofs:\u{1}": net/url: invalid control character in URL
        assert_eq!(
            parse_neofs_uri("neofs:\u{1}").unwrap_err().to_string(),
            "URL parse error: parse \"neofs:\\x01\": net/url: invalid control character in URL"
        );
        // Host validation (authority form).
        assert_eq!(
            parse_neofs_uri("neofs://ho st/x").unwrap_err().to_string(),
            "URL parse error: parse \"neofs://ho st/x\": invalid character \" \" in host name"
        );
        assert_eq!(
            parse_neofs_uri("neofs://host:port/x")
                .unwrap_err()
                .to_string(),
            "URL parse error: parse \"neofs://host:port/x\": invalid port \":port\" after host"
        );
        assert_eq!(
            parse_neofs_uri("neofs://%%zz/x").unwrap_err().to_string(),
            "URL parse error: parse \"neofs://%%zz/x\": invalid URL escape \"%%z\""
        );
        assert_eq!(
            parse_neofs_uri("neofs://host/%zz").unwrap_err().to_string(),
            "URL parse error: parse \"neofs://host/%zz\": invalid URL escape \"%zz\""
        );
        assert_eq!(
            parse_neofs_uri("neofs://a[b/x").unwrap_err().to_string(),
            "URL parse error: parse \"neofs://a[b/x\": invalid IP-literal"
        );
        assert_eq!(
            parse_neofs_uri("neofs://[fe80::1").unwrap_err().to_string(),
            "URL parse error: parse \"neofs://[fe80::1\": missing ']' in host"
        );
        assert_eq!(
            parse_neofs_uri("neofs://u|ser@host/x")
                .unwrap_err()
                .to_string(),
            "URL parse error: parse \"neofs://u|ser@host/x\": net/url: invalid userinfo"
        );
        // Fragment errors quote the full input.
        assert_eq!(
            parse_neofs_uri("neofs://host#f%zz")
                .unwrap_err()
                .to_string(),
            "URL parse error: parse \"neofs://host#f%zz\": invalid URL escape \"%zz\""
        );
    }

    #[test]
    fn resolves_commands_like_go() {
        assert_eq!(resolve_command(""), Ok(UriCommand::Payload));
        assert_eq!(resolve_command("header"), Ok(UriCommand::Header));
        assert_eq!(resolve_command("header/ignored"), Ok(UriCommand::Header));
        assert_eq!(
            resolve_command("range/13|87"),
            Ok(UriCommand::Range {
                offset: 13,
                length: 87
            })
        );
        assert_eq!(
            resolve_command("hash"),
            Ok(UriCommand::Hash { range: None })
        );
        assert_eq!(
            resolve_command("hash/1|2"),
            Ok(UriCommand::Hash {
                range: Some((1, 2))
            })
        );
        assert!(matches!(
            resolve_command("range"),
            Err(NeoFsError::InvalidRange)
        ));
        assert!(matches!(
            resolve_command("range/13|"),
            Err(NeoFsError::InvalidRangeLength)
        ));
        assert!(matches!(
            resolve_command("unknown"),
            Err(NeoFsError::InvalidCommand)
        ));
    }
}
