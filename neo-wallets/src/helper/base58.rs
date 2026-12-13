use neo_primitives::base58_check::{self, AddressDecodeError, Base58CheckDecodeError};

/// Base58Check decode extension (C# `Base58CheckDecode`).
pub trait Base58CheckDecode {
    /// Decodes a Base58Check-encoded string into raw bytes, verifying its checksum.
    fn base58_check_decode(&self) -> Result<Vec<u8>, String>;
}

impl Base58CheckDecode for str {
    fn base58_check_decode(&self) -> Result<Vec<u8>, String> {
        base58_check::decode_check(self).map_err(map_base58_check_decode_error)
    }
}

pub(super) fn map_base58_check_decode_error(err: Base58CheckDecodeError) -> String {
    match err {
        Base58CheckDecodeError::InvalidBase58 { message } => {
            format!("Invalid Base58 string: {message}")
        }
        Base58CheckDecodeError::MissingChecksum => {
            "Invalid Base58Check format: decoded data length is too short (requires at least 4 checksum bytes).".to_string()
        }
        Base58CheckDecodeError::InvalidChecksum => {
            "Invalid Base58Check checksum: provided checksum does not match calculated checksum."
                .to_string()
        }
        _ => "Unknown base58 error.".to_string(),
    }
}

pub(super) fn map_address_error(err: AddressDecodeError) -> String {
    match err {
        AddressDecodeError::Base58(err) => map_base58_check_decode_error(err),
        AddressDecodeError::InvalidLength { actual, .. } => {
            format!(
                "Invalid address format: expected 21 bytes after Base58Check decoding, but got {actual} bytes. The address may be corrupted or in an invalid format."
            )
        }
        AddressDecodeError::InvalidVersion { expected, actual } => {
            format!(
                "Invalid address version: expected version {expected}, but got {actual}. The address may be for a different network."
            )
        }
        _ => "Unknown address decode error.".to_string(),
    }
}
