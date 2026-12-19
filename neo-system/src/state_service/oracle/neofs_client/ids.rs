//! NeoFS identifiers: container and object IDs.
//!
//! A NeoFS ID is a 32-byte SHA-256 value carried as a base58 (Bitcoin
//! alphabet) string. Validation semantics and error wording mirror
//! neofs-sdk-go v1.0.0-rc.24 `cid.ID.DecodeString` / `oid.ID.DecodeString`
//! (base58 decode, then an exact 32-byte length check).

use crate::state_service::oracle::neofs_client::error::NeoFsError;
use neo_cryptography::Base58;

/// Implements the shared Debug/Display shape of the base58-encoded NeoFS ID
/// types: `Debug` prints `Name(base58)`, `Display` prints the bare base58
/// string.
macro_rules! impl_base58_fmt {
    ($name:ident) => {
        impl std::fmt::Debug for $name {
            fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                write!(f, "{}({})", stringify!($name), self.to_base58())
            }
        }

        impl std::fmt::Display for $name {
            fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str(&self.to_base58())
            }
        }
    };
}
pub(crate) use impl_base58_fmt;

/// Size of a NeoFS container or object ID in bytes (`sha256.Size` in the SDK).
pub const ID_SIZE: usize = 32;

/// NeoFS container identifier (SDK `cid.ID`).
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub struct ContainerId([u8; ID_SIZE]);

/// NeoFS object identifier (SDK `oid.ID`).
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub struct ObjectId([u8; ID_SIZE]);

impl ContainerId {
    /// Decodes a base58-encoded container ID, enforcing the 32-byte length
    /// with SDK-compatible error wording.
    pub fn from_base58(value: &str) -> Result<Self, NeoFsError> {
        decode_id_base58(value)
            .map_err(NeoFsError::invalid_container)
            .map(Self)
    }

    /// Builds an ID from raw bytes (proto `refs.ContainerID.value`).
    pub fn from_raw(value: &[u8]) -> Result<Self, NeoFsError> {
        let bytes: [u8; ID_SIZE] = value.try_into().map_err(|_| {
            NeoFsError::invalid_container(format!("invalid length {}", value.len()))
        })?;
        Ok(Self(bytes))
    }

    /// Raw 32 bytes of the ID.
    pub fn as_bytes(&self) -> &[u8; ID_SIZE] {
        &self.0
    }

    /// Canonical base58 encoding of the ID.
    pub fn to_base58(&self) -> String {
        encode_id_base58(&self.0)
    }
}

impl ObjectId {
    /// Decodes a base58-encoded object ID, enforcing the 32-byte length
    /// with SDK-compatible error wording.
    pub fn from_base58(value: &str) -> Result<Self, NeoFsError> {
        decode_id_base58(value)
            .map_err(NeoFsError::invalid_object)
            .map(Self)
    }

    /// Builds an ID from raw bytes (proto `refs.ObjectID.value`).
    pub fn from_raw(value: &[u8]) -> Result<Self, NeoFsError> {
        let bytes: [u8; ID_SIZE] = value
            .try_into()
            .map_err(|_| NeoFsError::invalid_object(format!("invalid length {}", value.len())))?;
        Ok(Self(bytes))
    }

    /// Raw 32 bytes of the ID.
    pub fn as_bytes(&self) -> &[u8; ID_SIZE] {
        &self.0
    }

    /// Canonical base58 encoding of the ID.
    pub fn to_base58(&self) -> String {
        encode_id_base58(&self.0)
    }
}

impl_base58_fmt!(ContainerId);
impl_base58_fmt!(ObjectId);

/// Decodes a base58 ID string exactly like the SDK does: base58 first
/// (`decode base58: <error>` wrapping), then the 32-byte length check
/// (`invalid length <n>`). The error is the raw SDK detail text.
pub(crate) fn decode_id_base58(value: &str) -> Result<[u8; ID_SIZE], String> {
    // mr-tron/base58 v1.2.0 rejects empty input before the alphabet scan
    // (`zero length string`); the workspace Base58 helper accepts it, so
    // the guard is applied here to keep SDK error wording exact.
    if value.is_empty() {
        return Err(base58_error(value));
    }
    if value.len() > 64 {
        return Err(format!("invalid length {}", value.len()));
    }
    let decoded = Base58::decode(value).map_err(|_| base58_error(value))?;
    let decoded: [u8; ID_SIZE] = decoded
        .as_slice()
        .try_into()
        .map_err(|_| format!("invalid length {}", decoded.len()))?;
    Ok(decoded)
}

/// Encodes ID bytes into the canonical base58 form.
pub(crate) fn encode_id_base58(bytes: &[u8]) -> String {
    Base58::encode(bytes)
}

/// Reproduces the SDK's base58 decode error text
/// (`decode base58: <mr-tron/base58 error>`) from the raw input, matching
/// mr-tron/base58 v1.0.0 semantics: empty input, non-alphabet characters
/// (with the BTC alphabet) and bytes above 127 are all rejected.
fn base58_error(value: &str) -> String {
    let detail = if value.is_empty() {
        "zero length string".to_string()
    } else {
        // mr-tron/base58 scans bytes left to right; a byte above 127 fails
        // before the alphabet lookup, everything else must be in the BTC
        // alphabet.
        match value
            .bytes()
            .position(|b| b > 127 || !b58_alphabet_contains(b))
        {
            Some(index) => {
                let byte = value.as_bytes()[index];
                if byte > 127 {
                    "high-bit set on invalid digit".to_string()
                } else {
                    format!("invalid base58 digit ({:?})", byte as char)
                }
            }
            None => "invalid base58 digit".to_string(),
        }
    };
    format!("decode base58: {detail}")
}

/// The Bitcoin base58 alphabet used by mr-tron/base58 and the SDK.
fn b58_alphabet_contains(byte: u8) -> bool {
    matches!(byte,
        b'1'..=b'9'
        | b'A'..=b'H' | b'J'..=b'N' | b'P'..=b'Z'
        | b'a'..=b'k' | b'm'..=b'z')
}

#[cfg(test)]
mod tests {
    use super::*;

    // SDK test vectors (neofs-sdk-go `cid`/`oid` test data, also used by
    // neo-go's neofs service tests).
    const CONTAINER_ID_STR: &str = "C3swfg8MiMJ9bXbeFG6dWJTCoHp9hAEZkHezvbSwK1Cc";
    const OBJECT_ID_STR: &str = "3nQH1L8u3eM9jt2mZCs6MyjzdjerdSzBkXCYYj4M4Znk";

    #[test]
    fn decodes_sdk_container_vector_and_round_trips() {
        let id = ContainerId::from_base58(CONTAINER_ID_STR).expect("sdk vector must decode");
        assert_eq!(id.as_bytes().len(), ID_SIZE);
        assert_eq!(id.to_base58(), CONTAINER_ID_STR);
        assert_eq!(id.to_string(), CONTAINER_ID_STR);
        assert_eq!(
            format!("{id:?}"),
            format!("ContainerId({CONTAINER_ID_STR})")
        );
    }

    #[test]
    fn decodes_sdk_object_vector_and_round_trips() {
        let id = ObjectId::from_base58(OBJECT_ID_STR).expect("sdk vector must decode");
        assert_eq!(id.as_bytes().len(), ID_SIZE);
        assert_eq!(id.to_base58(), OBJECT_ID_STR);
        assert_eq!(id.to_string(), OBJECT_ID_STR);
        assert_eq!(format!("{id:?}"), format!("ObjectId({OBJECT_ID_STR})"));
    }

    #[test]
    fn raw_bytes_round_trip_through_base58() {
        let raw = [0xA7u8; ID_SIZE];
        let container = ContainerId::from_raw(&raw).expect("32 bytes are valid");
        let object = ObjectId::from_raw(container.as_bytes()).expect("32 bytes are valid");
        assert_eq!(object.as_bytes(), container.as_bytes());
        assert_eq!(
            ContainerId::from_base58(&container.to_base58()).expect("canonical"),
            container
        );
    }

    #[test]
    fn rejects_non_32_byte_payloads_with_sdk_wording() {
        // Valid base58, wrong length: 30 leading `1`s (zero bytes) + `2`
        // decodes to exactly 31 bytes.
        let err = ContainerId::from_base58("1111111111111111111111111111112")
            .expect_err("length mismatch must fail");
        assert!(err.to_string().contains("invalid length 31"), "{err}");

        let raw = [0u8; ID_SIZE - 1];
        let err = ObjectId::from_raw(&raw).expect_err("31 raw bytes must fail");
        assert!(err.to_string().contains("invalid length 31"), "{err}");
    }

    #[test]
    fn rejects_non_base58_input_with_sdk_wording() {
        // mr-tron/base58 v1.2.0 rejects empty input with `zero length
        // string`, which the SDK wraps as `decode base58: ...`.
        let err = ContainerId::from_base58("").expect_err("empty ID must fail");
        assert!(
            err.to_string()
                .contains("decode base58: zero length string"),
            "{err}"
        );

        // `0`, `I`, `l` and `O` are outside the Bitcoin alphabet.
        for bad in ["0notbase58", "IlOinvalid"] {
            let err = ContainerId::from_base58(bad).expect_err("non-base58 must fail");
            assert!(err.to_string().contains("decode base58: "), "{err}");
        }
    }
}
