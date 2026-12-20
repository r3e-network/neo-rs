//! Adaptive multi-format Neo N3 identifier parser & bidirectional display.
//!
//! Accepts `N...` Base58Check addresses, `0x`-prefixed or bare big-endian hex
//! `UInt160`/`UInt256`, and little-endian Base64 representations, emitting
//! `rustc`-style actionable diagnostics on malformed inputs.

use neo_cryptography::{Base64, Hex};
use neo_primitives::{UInt160, UInt256};
use neo_wallets::helper::Helper as WalletHelper;

/// Canonical parsed Neo identifier with bidirectional display helpers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ParsedIdentifier {
    /// 20-byte account/contract hash (`UInt160`).
    Hash160(UInt160),
    /// 32-byte block/transaction hash (`UInt256`).
    Hash256(UInt256),
}

impl ParsedIdentifier {
    /// Renders canonical big-endian `0x...` hex representation.
    #[must_use]
    pub(crate) fn to_big_endian_hex(&self) -> String {
        match self {
            Self::Hash160(h) => h.to_string(),
            Self::Hash256(h) => h.to_string(),
        }
    }

    /// Renders little-endian Base64 (as emitted by Neo VM storage & RPC `Base64` fields).
    #[must_use]
    pub(crate) fn to_little_endian_base64(&self) -> String {
        match self {
            Self::Hash160(h) => Base64::encode(h.to_bytes()),
            Self::Hash256(h) => Base64::encode(h.as_ref()),
        }
    }
}

/// Parses a Neo N3 identifier from `N...` address, `0x` hex, bare hex, or Base64.
pub(crate) fn parse_identifier(raw: &str, address_version: u8) -> Result<ParsedIdentifier, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(
            "error: identifier is empty\n  help: pass a Neo N3 address (N...), 0x-prefixed hex (UInt160/UInt256), or little-endian Base64".to_string(),
        );
    }

    if trimmed.starts_with('N')
        && let Ok(hash) = WalletHelper::to_script_hash(trimmed, address_version)
    {
        return Ok(ParsedIdentifier::Hash160(hash));
    }

    let hex_body = trimmed
        .strip_prefix("0x")
        .or_else(|| trimmed.strip_prefix("0X"));
    if let Some(hex_str) = hex_body {
        if hex_str.len() == 40
            && let Ok(bytes) = Hex::decode(hex_str)
            && let Ok(h) = UInt160::from_bytes(&bytes.into_iter().rev().collect::<Vec<_>>())
        {
            return Ok(ParsedIdentifier::Hash160(h));
        }
        if hex_str.len() == 64
            && let Ok(bytes) = Hex::decode(hex_str)
            && let Ok(h) = UInt256::from_bytes(&bytes.into_iter().rev().collect::<Vec<_>>())
        {
            return Ok(ParsedIdentifier::Hash256(h));
        }
    } else if trimmed.len() == 40
        && trimmed.chars().all(|c| c.is_ascii_hexdigit())
        && let Ok(bytes) = Hex::decode(trimmed)
        && let Ok(h) = UInt160::from_bytes(&bytes.into_iter().rev().collect::<Vec<_>>())
    {
        return Ok(ParsedIdentifier::Hash160(h));
    } else if trimmed.len() == 64
        && trimmed.chars().all(|c| c.is_ascii_hexdigit())
        && let Ok(bytes) = Hex::decode(trimmed)
        && let Ok(h) = UInt256::from_bytes(&bytes.into_iter().rev().collect::<Vec<_>>())
    {
        return Ok(ParsedIdentifier::Hash256(h));
    }

    if let Ok(decoded) = Base64::decode(trimmed) {
        if decoded.len() == 20
            && let Ok(h) = UInt160::from_bytes(&decoded)
        {
            return Ok(ParsedIdentifier::Hash160(h));
        }
        if decoded.len() == 32
            && let Ok(h) = UInt256::from_bytes(&decoded)
        {
            return Ok(ParsedIdentifier::Hash256(h));
        }
    }

    Err(format!(
        "error: unrecognized Neo identifier '{trimmed}'\n  help: accepted formats are N... Base58 address (version {address_version}), 40/64-char hex (with or without 0x), or 20/32-byte Base64"
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_hex_and_base64_and_formats_actionable_error() {
        let gas = "0xd2a4cff31913016155e38e474a2c06d08be276cf";
        let parsed = parse_identifier(gas, 53).expect("parse hex160");
        assert_eq!(parsed.to_big_endian_hex(), gas);
        let b64 = parsed.to_little_endian_base64();
        assert_eq!(parse_identifier(&b64, 53).expect("parse b64"), parsed);

        let err = parse_identifier("bad-input", 53).expect_err("must fail");
        assert!(err.contains("help:"));
    }
}
