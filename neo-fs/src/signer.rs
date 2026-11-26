//! NeoFS signing: RFC 6979 deterministic ECDSA signer and user identity.
//!
//! Ports neofs-sdk-go v1.0.0-rc.24:
//! - `crypto.SignerRFC6979` (scheme `ECDSA_DETERMINISTIC_SHA256`): SHA-256
//!   hashing, deterministic P-256 ECDSA, 64-byte `r||s` output — exactly
//!   neo-go `keys.PrivateKey.Sign` (which delegates to nspcc-dev/rfc6979).
//! - `user.ID`: the Neo3 account address of the key's verification script
//!   (`PUSHDATA1 || 33 || pubkey || SYSCALL || SystemCryptoCheckSig`
//!   hashed with `hash160`), encoded as `0x35 || script hash || checksum`
//!   (25 bytes).

use crate::error::{NeoFsError, NeoFsResult};
use neo_crypto::{Crypto, Secp256r1Crypto};
use zeroize::Zeroizing;

/// Signature scheme identifier on the wire (`refs.SignatureScheme`):
/// deterministic ECDSA with SHA-256 hashing (RFC 6979). The SDK in-memory
/// name for the same scheme is `crypto.Scheme.ECDSA_DETERMINISTIC_SHA256`.
pub const SCHEME_ECDSA_RFC6979_SHA256: i32 = 1;

/// Byte prefix of a Neo3 account address (`encoding/address.Prefix`).
const NEO3_ADDRESS_PREFIX: u8 = 0x35;

/// Neo N3 single-signature verification script tail
/// (`keys.writeVerificationScript`, the Neo3 branch): `SYSCALL` followed
/// by the `SystemCryptoCheckSig` interop name hash. The full script is
/// `PUSHDATA1 (0x0C) || 33 || pubkey || SYSCALL || interop hash`; the
/// Neo2 form (`0x21 || pubkey || 0xAC`) is not used on Neo N3.
const N3_SCRIPT_SYSCALL_TAIL: [u8; 5] = [0x41, 0x56, 0xE7, 0xB3, 0x27];

/// Compressed secp256r1 public key length.
const COMPRESSED_PUBKEY_LEN: usize = 33;

/// Length of a user ID: prefix + 20-byte script hash + 4-byte checksum
/// (SDK `user.IDSize`).
pub const USER_ID_SIZE: usize = 25;

/// NeoFS user identity (SDK `user.ID`): the Neo3 address bytes of the
/// signer's verification script hash.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub struct UserId([u8; USER_ID_SIZE]);

impl UserId {
    /// Derives the user ID from a compressed secp256r1 public key
    /// (SDK `user.NewFromECDSAPublicKey`).
    #[must_use]
    pub fn from_public_key(public_key: &[u8]) -> Self {
        let script_hash = verification_script_hash(public_key);
        let mut id = [0u8; USER_ID_SIZE];
        id[0] = NEO3_ADDRESS_PREFIX;
        id[1..21].copy_from_slice(&script_hash);
        let checksum = address_checksum(&id[..21]);
        id[21..].copy_from_slice(&checksum);
        Self(id)
    }

    /// Builds a user ID from raw 25 address bytes (SDK `user.DecodeBytes`
    /// semantics, without the zero-ID check).
    pub fn from_bytes(value: &[u8]) -> NeoFsResult<Self> {
        if value.len() != USER_ID_SIZE {
            return Err(NeoFsError::Client(format!(
                "invalid length {}, expected {USER_ID_SIZE}",
                value.len()
            )));
        }
        if value[0] != NEO3_ADDRESS_PREFIX {
            return Err(NeoFsError::Client(format!(
                "invalid prefix byte 0x{:X}, expected 0x{NEO3_ADDRESS_PREFIX:X}",
                value[0]
            )));
        }
        let expected = address_checksum(&value[..21]);
        if value[21..] != expected {
            return Err(NeoFsError::Client("checksum mismatch".to_string()));
        }
        let mut id = [0u8; USER_ID_SIZE];
        id.copy_from_slice(value);
        Ok(Self(id))
    }

    /// Raw 25 address bytes (SDK `OwnerID.value` wire form).
    pub fn as_bytes(&self) -> &[u8; USER_ID_SIZE] {
        &self.0
    }

    /// The 20-byte script hash portion.
    #[must_use]
    pub fn script_hash(&self) -> [u8; 20] {
        let mut hash = [0u8; 20];
        hash.copy_from_slice(&self.0[1..21]);
        hash
    }

    /// Canonical base58 string form (SDK `user.ID.EncodeToString`).
    pub fn to_base58(&self) -> String {
        crate::ids::encode_id_base58(&self.0)
    }
}

impl std::fmt::Debug for UserId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "UserId({})", self.to_base58())
    }
}

impl std::fmt::Display for UserId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.to_base58())
    }
}

/// NeoFS signer (SDK `user.NewAutoIDSignerRFC6979`): a secp256r1 key pair
/// with the `ECDSA_DETERMINISTIC_SHA256` scheme and the user ID resolved
/// from the public key.
#[derive(Clone)]
pub struct NeoFsSigner {
    private_key: Zeroizing<Vec<u8>>,
    public_key: [u8; COMPRESSED_PUBKEY_LEN],
    user_id: UserId,
}

impl std::fmt::Debug for NeoFsSigner {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // Never print private key material.
        f.debug_struct("NeoFsSigner")
            .field("scheme", &SCHEME_ECDSA_RFC6979_SHA256)
            .field("user_id", &self.user_id)
            .finish()
    }
}

impl NeoFsSigner {
    /// Creates a signer from a raw secp256r1 private key.
    pub fn new(private_key: &[u8; 32]) -> NeoFsResult<Self> {
        let public_key = Secp256r1Crypto::derive_public_key(private_key)
            .map_err(|err| NeoFsError::Crypto(err.to_string()))?;
        let mut compressed = [0u8; COMPRESSED_PUBKEY_LEN];
        compressed.copy_from_slice(&public_key);
        let user_id = UserId::from_public_key(&compressed);
        Ok(Self {
            private_key: Zeroizing::new(private_key.to_vec()),
            public_key: compressed,
            user_id,
        })
    }

    /// Signature scheme identifier (SDK `Signer.Scheme`): deterministic
    /// ECDSA over SHA-256 (NeoFS `ECDSA_RFC6979_SHA256`, wire value 1).
    #[must_use]
    pub const fn scheme(&self) -> i32 {
        SCHEME_ECDSA_RFC6979_SHA256
    }

    /// Compressed public key bytes (SDK `Signer.Public` encoding).
    pub fn public_key(&self) -> &[u8; COMPRESSED_PUBKEY_LEN] {
        &self.public_key
    }

    /// The user this signer acts on behalf of (SDK `Signer.UserID`).
    pub fn user_id(&self) -> UserId {
        self.user_id
    }

    /// Signs arbitrary data with deterministic ECDSA over SHA-256, output as
    /// 64 raw `r||s` bytes (SDK `SignerRFC6979.Sign`).
    pub fn sign(&self, data: &[u8]) -> NeoFsResult<[u8; 64]> {
        let digest = Crypto::sha256(data);
        let key: &[u8; 32] = self
            .private_key
            .as_slice()
            .try_into()
            .map_err(|_| NeoFsError::Crypto("corrupted signer state".to_string()))?;
        Secp256r1Crypto::sign_prehash_raw(&digest, key)
            .map_err(|err| NeoFsError::Crypto(err.to_string()))
    }
}

/// Computes the Neo N3 single-signature verification script hash of a
/// compressed public key (neo-go `keys.PublicKey.GetScriptHash`):
/// `PUSHDATA1 (0x0C) || 33 || pubkey || SYSCALL (0x41) || interop hash`.
fn verification_script_hash(public_key: &[u8]) -> [u8; 20] {
    let mut script = Vec::with_capacity(2 + public_key.len() + N3_SCRIPT_SYSCALL_TAIL.len());
    script.push(0x0C); // PUSHDATA1
    script.push(public_key.len() as u8); // 0x21 = 33 compressed bytes
    script.extend_from_slice(public_key);
    script.extend_from_slice(&N3_SCRIPT_SYSCALL_TAIL);
    Crypto::hash160(&script)
}

/// Four-byte address checksum: first four bytes of the double SHA-256
/// (neo-go `hash.Checksum`).
fn address_checksum(data: &[u8]) -> [u8; 4] {
    let once = Crypto::sha256(data);
    let twice = Crypto::sha256(&once);
    [twice[0], twice[1], twice[2], twice[3]]
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Lowercase hex of bytes (matching the reference probe output).
    fn hex(bytes: &[u8]) -> String {
        bytes.iter().map(|byte| format!("{byte:02x}")).collect()
    }

    /// Reference vectors from the Go implementation (neo-go
    /// `keys.PrivateKey` public keys and SDK `user.ID`s; the public keys
    /// were cross-checked against the Go standard library's
    /// `crypto/elliptic` P-256, an independent implementation).
    #[test]
    fn derives_reference_public_keys_and_user_ids() {
        let cases: [(&str, &str, &str); 3] = [
            (
                // Scalar 0x01 repeated.
                "0101010101010101010101010101010101010101010101010101010101010101",
                "026ff03b949241ce1dadd43519e6960e0a85b41a69a05c328103aa2bce1594ca16",
                "NUz6PKTAM7NbPJzkKJFNay3VckQtcDkgWo",
            ),
            (
                // Scalar 0xaa repeated.
                "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
                "0238014c603c89da9712426320ee53a94c795dda3b90bb5b0791ae8f5db486b7db",
                "NfJ4eRTxbBNGV6rTxQ8V589P66UVYa3QgR",
            ),
            (
                // Group order minus one: the negated generator (even y).
                "FFFFFFFF00000000FFFFFFFFFFFFFFFFBCE6FAADA7179E84F3B9CAC2FC632550",
                "026b17d1f2e12c4247f8bce6e563a440f277037d812deb33a0f4a13945d898c296",
                "NWaG7DKQDJpNQJcCpHXTnzL1ivzjMC5kkC",
            ),
        ];
        for (key_hex, pub_hex, id_base58) in cases {
            let mut key = [0u8; 32];
            for (index, pair) in key_hex.as_bytes().chunks(2).enumerate() {
                key[index] = u8::from_str_radix(std::str::from_utf8(pair).expect("ascii"), 16)
                    .expect("hex digit");
            }
            let signer = NeoFsSigner::new(&key).expect("valid scalar");
            assert_eq!(
                hex(signer.public_key()),
                pub_hex,
                "public key for {key_hex}"
            );
            assert_eq!(
                signer.user_id().to_base58(),
                id_base58,
                "user ID for {key_hex}"
            );
        }
    }

    /// Degenerate scalars (zero and group-order-or-larger values) are
    /// rejected: neo-go's bigint curve math would accept them (zero
    /// encodes as the identity `02 || 0*32`, larger values reduce mod the
    /// order), but this port fails closed — NeoFS signers are built from
    /// the node's keypair, so such scalars never occur in production.
    #[test]
    fn rejects_degenerate_scalars() {
        assert!(NeoFsSigner::new(&[0x00u8; 32]).is_err());
        assert!(NeoFsSigner::new(&[0xffu8; 32]).is_err());
    }
}
