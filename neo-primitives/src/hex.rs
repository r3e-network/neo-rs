//! The workspace's single hex codec.
//!
//! `Hex` in `neo-cryptography` is the facade every higher layer calls; these functions
//! are its implementation and the form available to the crates `neo-cryptography`
//! itself builds on, so no other crate binds the `hex` crate directly.

#[cfg(not(feature = "std"))]
use crate::alloc_prelude::*;

/// Lowercase hex string for `data`.
#[must_use]
#[inline]
pub fn encode(data: impl AsRef<[u8]>) -> String {
    hex::encode(data.as_ref())
}

/// Uppercase hex string for `data`.
#[must_use]
#[inline]
pub fn encode_upper(data: impl AsRef<[u8]>) -> String {
    hex::encode_upper(data.as_ref())
}

/// Decodes a hex string; an odd length or a non-hex digit is rejected.
#[inline]
pub fn try_decode(s: impl AsRef<str>) -> Result<Vec<u8>, FromHexError> {
    hex::decode(s.as_ref())
}

/// Decodes a hex string into `out`, whose length must be half the input length.
#[inline]
pub fn decode_to_slice(s: impl AsRef<str>, out: &mut [u8]) -> Result<(), FromHexError> {
    hex::decode_to_slice(s.as_ref(), out)
}

pub use hex::FromHexError;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hex_round_trips_and_reports_malformed_input() {
        assert_eq!(encode([0x01, 0xab]), "01ab");
        assert_eq!(encode_upper([0x01, 0xab]), "01AB");
        assert_eq!(try_decode("01ab").unwrap(), [0x01, 0xab]);
        let mut out = [0u8; 2];
        decode_to_slice("01ab", &mut out).unwrap();
        assert_eq!(out, [0x01, 0xab]);
        assert!(try_decode("0g").is_err());
        assert!(try_decode("abc").is_err());
    }
}
