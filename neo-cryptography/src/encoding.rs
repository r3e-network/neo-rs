//! Encoding helpers used by Neo cryptographic APIs.

use crate::error::{CryptoError, CryptoResult};
use base64::{Engine as _, engine::general_purpose};
use neo_primitives::base58_check::{self, Base58CheckDecodeError};
use neo_primitives::hex::FromHexError;
use std::borrow::Cow;

/// Pre-built Base64 decoder matching C# `Convert.FromBase64String` trailing-bit semantics.
const DOTNET_BASE64: general_purpose::GeneralPurpose = general_purpose::GeneralPurpose::new(
    &base64::alphabet::STANDARD,
    general_purpose::GeneralPurposeConfig::new().with_decode_allow_trailing_bits(true),
);

/// Base58 encoding/decoding utilities.
#[derive(Debug, Clone, Copy)]
pub struct Base58;

impl Base58 {
    /// Encodes data to a Base58 string.
    #[must_use]
    pub fn encode(data: &[u8]) -> String {
        bs58::encode(data).into_string()
    }

    /// Decodes a Base58 string to bytes.
    pub fn decode(s: &str) -> CryptoResult<Vec<u8>> {
        use crate::encoding_utils::map_base58_error;
        bs58::decode(s).into_vec().map_err(map_base58_error)
    }

    /// Encodes data to `Base58Check` with a 4-byte Neo/Bitcoin-style checksum.
    #[must_use]
    pub fn encode_check(data: &[u8]) -> String {
        base58_check::encode_check(data)
    }

    /// Decodes `Base58Check` bytes and verifies the 4-byte checksum.
    pub fn decode_check(s: &str) -> CryptoResult<Vec<u8>> {
        base58_check::decode_check(s).map_err(map_base58_check_decode_error)
    }
}

fn map_base58_check_decode_error(error: Base58CheckDecodeError) -> CryptoError {
    match error {
        Base58CheckDecodeError::MissingChecksum => {
            CryptoError::encoding_error("Invalid Base58Check payload: too short")
        }
        Base58CheckDecodeError::InvalidChecksum => {
            CryptoError::encoding_error("Invalid Base58Check checksum")
        }
        Base58CheckDecodeError::InvalidBase58 { message } => {
            CryptoError::encoding_error(format!("Base58 decode error: {message}"))
        }
        _ => CryptoError::encoding_error("Invalid Base58Check payload"),
    }
}

/// Base64 encoding/decoding utilities.
#[derive(Debug, Clone, Copy)]
pub struct Base64;

impl Base64 {
    /// Encodes data to a standard padded Base64 string.
    #[must_use]
    pub fn encode(data: impl AsRef<[u8]>) -> String {
        general_purpose::STANDARD.encode(data)
    }

    /// Decodes standard padded Base64 strictly: rejects whitespace, non-base64
    /// characters, and incorrect padding.
    pub fn decode(s: &str) -> CryptoResult<Vec<u8>> {
        Self::try_decode(s).map_err(crate::encoding_utils::map_base64_error)
    }

    /// Strict standard padded Base64 decoding that hands back the decoder's own
    /// error, for wire layers that fold it into their error type.
    ///
    /// This is the workspace's single standard Base64 decoder: every protocol,
    /// RPC and storage layer routes through it.
    pub fn try_decode(s: impl AsRef<[u8]>) -> Result<Vec<u8>, base64::DecodeError> {
        general_purpose::STANDARD.decode(s)
    }

    /// Strict standard padded Base64 decoding into a caller-provided slice
    /// (avoiding heap allocation on stack-sized RPC/proof payloads).
    pub fn try_decode_slice(
        s: impl AsRef<[u8]>,
        output: &mut [u8],
    ) -> Result<usize, base64::DecodeSliceError> {
        general_purpose::STANDARD.decode_slice(s, output)
    }

    /// Decodes standard padded Base64 the way C# `Convert.FromBase64String`
    /// does, which is what the Neo StdLib `base64Decode` syscall uses:
    /// whitespace characters (space, tab, CR, LF) are ignored and unused trailing
    /// bits are accepted. Other non-base64 characters or bad padding are rejected.
    pub fn decode_dotnet_semantics(s: &str) -> CryptoResult<Vec<u8>> {
        use crate::encoding_utils::map_base64_error;
        let normalized = strip_ascii_whitespace(s);
        DOTNET_BASE64
            .decode(normalized.as_bytes())
            .map_err(map_base64_error)
    }

    /// Decodes standard padded Base64, ignoring ASCII/Unicode whitespace.
    pub fn decode_lenient(s: &str) -> CryptoResult<Vec<u8>> {
        use crate::encoding_utils::map_base64_error;
        let normalized = strip_whitespace(s);
        general_purpose::STANDARD
            .decode(normalized.as_bytes())
            .map_err(map_base64_error)
    }

    /// Encodes data to URL-safe Base64 without padding.
    #[must_use]
    pub fn url_encode_no_pad(data: &[u8]) -> String {
        general_purpose::URL_SAFE_NO_PAD.encode(data)
    }

    /// Decodes URL-safe Base64 matching C# `Microsoft.IdentityModel.Tokens.Base64UrlEncoder.DecodeBytes`:
    /// 1. Strips ASCII whitespace (`' '`, `'\t'`, `'\r'`, `'\n'`), trims trailing `'='` / `'%'` padding
    ///    up to `(4 - (trimmed.len() % 4)) % 4` characters, and decodes strict URL-safe unpadded Base64.
    /// 2. If step 1 fails and `s.len()` (before whitespace stripping) is a multiple of 4, falls back to
    ///    strict padded standard Base64 (`Convert.FromBase64String` semantics).
    pub fn url_decode_no_pad_lenient(s: &str) -> CryptoResult<Vec<u8>> {
        use crate::encoding_utils::map_encoding_error;
        let stripped = strip_ascii_whitespace(s);
        let trimmed = stripped.trim_end_matches(['=', '%']);
        let pad_len = stripped.len() - trimmed.len();
        let max_pad = (4 - (trimmed.len() % 4)) % 4;
        if pad_len <= max_pad
            && let Ok(bytes) = general_purpose::URL_SAFE_NO_PAD.decode(trimmed.as_bytes())
        {
            return Ok(bytes);
        }
        if s.len().is_multiple_of(4) {
            return general_purpose::STANDARD
                .decode(stripped.as_bytes())
                .map_err(|e| map_encoding_error(e, "Base64Url decode error"));
        }
        Err(CryptoError::encoding_error(
            "Base64Url decode error: invalid format",
        ))
    }
}

#[inline]
fn strip_ascii_whitespace(input: &str) -> Cow<'_, str> {
    if !input
        .as_bytes()
        .iter()
        .any(|&b| matches!(b, b' ' | b'\t' | b'\r' | b'\n'))
    {
        return Cow::Borrowed(input);
    }
    let mut out = String::with_capacity(input.len());
    for ch in input.chars() {
        if !matches!(ch, ' ' | '\t' | '\r' | '\n') {
            out.push(ch);
        }
    }
    Cow::Owned(out)
}

#[inline]
fn strip_whitespace(input: &str) -> Cow<'_, str> {
    if !input.chars().any(char::is_whitespace) {
        return Cow::Borrowed(input);
    }
    let mut out = String::with_capacity(input.len());
    for ch in input.chars() {
        if !ch.is_whitespace() {
            out.push(ch);
        }
    }
    Cow::Owned(out)
}

/// Hex encoding/decoding utilities.
///
/// The workspace's single hex facade; every protocol, RPC and storage layer
/// routes through it. The codec itself lives in `neo_primitives::hex` so the
/// crates `neo-cryptography` builds on can use it too.
#[derive(Debug, Clone, Copy)]
pub struct Hex;

impl Hex {
    /// Encodes data to a lowercase hex string.
    #[must_use]
    #[inline]
    pub fn encode(data: impl AsRef<[u8]>) -> String {
        neo_primitives::hex::encode(data)
    }

    /// Encodes data to an uppercase hex string.
    #[must_use]
    #[inline]
    pub fn encode_upper(data: impl AsRef<[u8]>) -> String {
        neo_primitives::hex::encode_upper(data)
    }

    /// Decodes a hex string to bytes.
    #[inline]
    pub fn decode(s: impl AsRef<str>) -> CryptoResult<Vec<u8>> {
        Self::try_decode(s).map_err(crate::encoding_utils::map_hex_error)
    }

    /// Decodes a hex string into a pre-allocated buffer; the buffer length must
    /// be exactly half the input length.
    #[inline]
    pub fn decode_to_slice(s: impl AsRef<str>, out: &mut [u8]) -> CryptoResult<()> {
        neo_primitives::hex::decode_to_slice(s, out).map_err(crate::encoding_utils::map_hex_error)
    }

    /// Strict hex decoding that hands back the decoder's own error, for wire
    /// layers that fold it into their error type.
    #[inline]
    pub fn try_decode(s: impl AsRef<str>) -> Result<Vec<u8>, FromHexError> {
        neo_primitives::hex::try_decode(s)
    }
}

/// Convenience functions for Base58 encoding and decoding.
pub mod base58 {
    use super::Base58;
    use crate::CryptoResult;

    /// Encodes raw bytes as a Base58 string.
    #[must_use]
    pub fn encode(data: &[u8]) -> String {
        Base58::encode(data)
    }

    /// Decodes a Base58 string into raw bytes.
    pub fn decode(s: &str) -> CryptoResult<Vec<u8>> {
        Base58::decode(s)
    }

    /// Encodes raw bytes as a Base58Check string with checksum.
    #[must_use]
    pub fn encode_check(data: &[u8]) -> String {
        Base58::encode_check(data)
    }

    /// Decodes a Base58Check string, verifying the embedded checksum.
    pub fn decode_check(s: &str) -> CryptoResult<Vec<u8>> {
        Base58::decode_check(s)
    }
}

#[cfg(test)]
mod tests {
    use super::{Base58, Base64};

    #[test]
    fn test_base58_encoding() {
        let data = b"hello world";
        let encoded = Base58::encode(data);
        let decoded = Base58::decode(&encoded).unwrap();

        assert_eq!(data, decoded.as_slice());
    }

    #[test]
    fn base58_check_matches_known_vector() {
        let data = [1, 2, 3];
        let encoded = Base58::encode_check(&data);
        assert_eq!(encoded, "3DUz7ncyT");

        let decoded = Base58::decode_check(&encoded).unwrap();
        assert_eq!(decoded, data);
    }

    #[test]
    fn base58_check_rejects_short_payload() {
        let err = Base58::decode_check("1").unwrap_err().to_string();
        assert!(
            err.contains("too short"),
            "unexpected short payload error: {err}"
        );
    }

    #[test]
    fn base58_check_rejects_invalid_checksum() {
        let err = Base58::decode_check("3DUz7ncyU").unwrap_err().to_string();
        assert!(
            err.contains("checksum"),
            "unexpected invalid checksum error: {err}"
        );
    }

    #[test]
    fn base64_standard_round_trips_known_vector() {
        let encoded = Base64::encode([1, 2, 3, 4]);
        assert_eq!(encoded, "AQIDBA==");

        let decoded = Base64::decode_lenient(&encoded).unwrap();
        assert_eq!(decoded, [1, 2, 3, 4]);
    }

    #[test]
    fn base64_standard_decode_ignores_whitespace() {
        let decoded = Base64::decode_lenient("A \r Q \t I \n D").unwrap();
        assert_eq!(decoded, [1, 2, 3]);
    }

    #[test]
    fn base64_url_no_pad_round_trips_known_vector() {
        let data = b"Subject=test@example.com&Issuer=https://example.com";
        let encoded = Base64::url_encode_no_pad(data);
        assert_eq!(
            encoded,
            "U3ViamVjdD10ZXN0QGV4YW1wbGUuY29tJklzc3Vlcj1odHRwczovL2V4YW1wbGUuY29t"
        );

        let decoded = Base64::url_decode_no_pad_lenient(&encoded).unwrap();
        assert_eq!(decoded, data);
    }

    #[test]
    fn base64_url_decode_ignores_whitespace() {
        let decoded = Base64::url_decode_no_pad_lenient("U 3 \t V \n \riamVjdA").unwrap();
        assert_eq!(decoded, b"Subject");
    }

    #[test]
    fn base64_rejects_invalid_input() {
        assert!(Base64::decode_lenient("@@@").is_err());
        assert!(Base64::url_decode_no_pad_lenient("@@@").is_err());
    }

    #[test]
    fn base64_url_decode_matches_csharp_base64url_encoder_rules() {
        assert_eq!(
            Base64::url_decode_no_pad_lenient("_-8").unwrap(),
            vec![0xff, 0xef]
        );
        assert_eq!(
            Base64::url_decode_no_pad_lenient("_-8=").unwrap(),
            vec![0xff, 0xef]
        );
        assert_eq!(
            Base64::url_decode_no_pad_lenient("+/8=").unwrap(),
            vec![0xfb, 0xff]
        );
        assert_eq!(
            Base64::url_decode_no_pad_lenient("SGVsbG8=").unwrap(),
            b"Hello"
        );
        // Unpadded standard base64 with '+' or '/' is rejected; mixed alphabet and NBSP rejected.
        assert!(Base64::url_decode_no_pad_lenient("+/8").is_err());
        assert!(Base64::url_decode_no_pad_lenient("+_8").is_err());
        assert!(Base64::url_decode_no_pad_lenient("SGVs\u{00A0}bG8").is_err());
        assert!(Base64::url_decode_no_pad_lenient("AB==").is_err());
        // Whitespace alongside '+' or '/' is rejected unless original length is a multiple of 4.
        assert_eq!(
            Base64::url_decode_no_pad_lenient("Pj4+    YQ==").unwrap(),
            b">>>a"
        );
        for percent_padded in ["YQ%", "YQ%%", "YQ=%", "YQ%="] {
            assert_eq!(
                Base64::url_decode_no_pad_lenient(percent_padded).unwrap(),
                b"a",
                "expected 'a' for {percent_padded:?}"
            );
        }
        assert_eq!(Base64::url_decode_no_pad_lenient("YWI%").unwrap(), b"ab");
        for rejected in [
            "+/8= ",
            " +/8=",
            "+/ 8=",
            "A+B=\n",
            "A/B=\r",
            "====",
            "%",
            "YWI==",
            "YQ====",
            "AR==",
            "Pj4+ YQ==",
            "+/8 ",
        ] {
            assert!(
                Base64::url_decode_no_pad_lenient(rejected).is_err(),
                "must reject invalid base64url input: {rejected:?}"
            );
        }
    }
}
