use crate::ecc::is_supported_sec1_point;
use crate::error::CryptoError;
use crate::{Crypto, CryptoResult};
use core::convert::TryFrom;
use p256::{
    PublicKey as P256PublicKey, SecretKey as P256SecretKey,
    ecdsa::{
        Signature, SigningKey, VerifyingKey,
        signature::{
            Signer as _,
            hazmat::{PrehashSigner, PrehashVerifier},
        },
    },
    elliptic_curve::Generate,
};

/// ECDSA operations for secp256r1 (P-256, Neo's primary curve).
#[derive(Debug, Clone, Copy)]
pub struct Secp256r1Crypto;

/// Signature prefix used by NeoFS ECDSA_SHA512 signatures.
pub const NEOFS_ECDSA_SHA512_PREFIX: u8 = 0x04;

/// Serialized NeoFS ECDSA_SHA512 signature length: one prefix byte plus raw P-256 ECDSA.
pub const NEOFS_ECDSA_SHA512_SIGNATURE_LEN: usize = 65;

/// Order `n` of the secp256r1 (NIST P-256) base point in big-endian form.
const P256_ORDER_BE: [u8; 32] = [
    0xFF, 0xFF, 0xFF, 0xFF, 0x00, 0x00, 0x00, 0x00, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF,
    0xBC, 0xE6, 0xFA, 0xAD, 0xA7, 0x17, 0x9E, 0x84, 0xF3, 0xB9, 0xCA, 0xC2, 0xFC, 0x63, 0x25, 0x51,
];

#[inline]
fn is_valid_p256_scalar(bytes: &[u8]) -> bool {
    bytes.len() == 32 && bytes.iter().any(|&b| b != 0) && bytes < P256_ORDER_BE.as_slice()
}

impl Secp256r1Crypto {
    /// Generates a new random private key.
    pub fn generate_private_key() -> [u8; 32] {
        let secret_key = P256SecretKey::generate();
        let bytes = secret_key.to_bytes();
        let mut key = [0u8; 32];
        key.copy_from_slice(bytes.as_slice());
        key
    }

    /// Derives public key from private key.
    pub fn derive_public_key(private_key: &[u8; 32]) -> CryptoResult<Vec<u8>> {
        let signing_key = SigningKey::try_from(private_key.as_slice())
            .map_err(|e| CryptoError::invalid_key(format!("Invalid private key: {e}")))?;
        let verifying_key = VerifyingKey::from(&signing_key);
        Ok(verifying_key.to_sec1_point(true).as_bytes().to_vec())
    }

    /// Signs a message with secp256r1.
    ///
    /// The output is normalized to low-S: with RFC 6979 deterministic nonces a
    /// high-S result would be a fixed property of (key, message) instead of a
    /// coin flip, so it must be normalized to keep signatures canonical.
    pub fn sign(message: &[u8], private_key: &[u8; 32]) -> CryptoResult<[u8; 64]> {
        let signing_key = SigningKey::try_from(private_key.as_slice())
            .map_err(|e| CryptoError::invalid_key(format!("Invalid private key: {e}")))?;
        let signature: Signature = signing_key.sign(message);
        // normalize_s() returns the low-S variant, or the signature itself
        // when it is already low-S.
        let signature = signature.normalize_s();
        let bytes: [u8; 64] = signature.to_bytes().into();
        Ok(bytes)
    }

    /// Signs a 32-byte message prehash with secp256r1.
    pub fn sign_prehash(
        message_digest: &[u8; 32],
        private_key: &[u8; 32],
    ) -> CryptoResult<[u8; 64]> {
        let signing_key = SigningKey::try_from(private_key.as_slice())
            .map_err(|e| CryptoError::invalid_key(format!("Invalid private key: {e}")))?;
        let signature: Signature = signing_key
            .sign_prehash(message_digest)
            .map_err(|e| CryptoError::invalid_signature(format!("Failed to sign: {e}")))?;
        // Same low-S normalization as [`Secp256r1Crypto::sign`].
        let signature = signature.normalize_s();
        Ok(signature.to_bytes().into())
    }

    /// Validates a 64-byte raw `r || s` secp256r1 signature (`1 <= r, s < n`)
    /// and normalizes `s` to low-S.
    pub fn normalize_signature(raw: &[u8]) -> CryptoResult<[u8; 64]> {
        let signature = Signature::from_slice(raw).map_err(|e| {
            CryptoError::invalid_signature(format!("Invalid secp256r1 signature: {e}"))
        })?;
        Ok(signature.normalize_s().to_bytes().into())
    }

    /// Signs a 32-byte message prehash with secp256r1 without low-S
    /// normalization, producing the raw RFC 6979 signature bytes.
    ///
    /// NeoFS deterministic signatures (nspcc `ECDSA_DETERMINISTIC_SHA256`,
    /// scheme 2) are carried as the raw `r||s` bytes of the RFC 6979
    /// signature — matching nspcc-dev/rfc6979 + neo-go's
    /// `keys.PrivateKey.SignHash`, which do not normalize `s`.
    pub fn sign_prehash_raw(
        message_digest: &[u8; 32],
        private_key: &[u8; 32],
    ) -> CryptoResult<[u8; 64]> {
        let signing_key = SigningKey::try_from(private_key.as_slice())
            .map_err(|e| CryptoError::invalid_key(format!("Invalid private key: {e}")))?;
        let signature: Signature = signing_key
            .sign_prehash(message_digest)
            .map_err(|e| CryptoError::invalid_signature(format!("Failed to sign: {e}")))?;
        Ok(signature.to_bytes().into())
    }

    /// Verifies a secp256r1 signature.
    ///
    /// The key is decoded and checked with the same SEC1 decoder the rest of
    /// this module uses, so an unusable key is still reported as an error and
    /// not as a mere mismatch. The signature itself is checked by `ring`, which
    /// needs the message rather than its digest: it hashes with SHA-256
    /// internally, exactly like the p256 crate `DigestVerifier` trait.
    ///
    /// This and [`Self::verify_prehash`] accept the same `(message, signature,
    /// key)` triples; `verify_prehash` is kept for callers that only hold a
    /// digest.
    pub fn verify(message: &[u8], signature: &[u8; 64], public_key: &[u8]) -> CryptoResult<bool> {
        let uncompressed = Self::decompress_uncompressed(public_key)?;
        Self::verify_uncompressed(message, signature, &uncompressed)
    }

    /// Validates and decompresses a secp256r1 SEC1 public key (using the global
    /// point cache) to its 65-byte uncompressed form.
    pub fn decompress_uncompressed(public_key: &[u8]) -> CryptoResult<[u8; 65]> {
        crate::ecc::cached_or_decompress_p256_uncompressed(public_key)
    }

    /// Verifies a secp256r1 signature against a pre-validated 65-byte uncompressed public key.
    pub fn verify_uncompressed(
        message: &[u8],
        signature: &[u8; 64],
        uncompressed_public_key: &[u8; 65],
    ) -> CryptoResult<bool> {
        if !is_valid_p256_scalar(&signature[..32]) || !is_valid_p256_scalar(&signature[32..]) {
            return Err(CryptoError::invalid_signature(
                "Invalid signature: signature error",
            ));
        }

        let key = ring::signature::UnparsedPublicKey::new(
            &ring::signature::ECDSA_P256_SHA256_FIXED,
            uncompressed_public_key,
        );
        Ok(key.verify(message, signature.as_slice()).is_ok())
    }

    /// Verifies a secp256r1 signature over a 32-byte message prehash.
    ///
    /// This matches Neo N3 C# `ECDsa.VerifyHash` semantics: the caller is
    /// responsible for hashing the payload with SHA-256 before calling this
    /// function.  No additional hashing is performed internally.
    ///
    /// Callers that hold the message itself should prefer [`Self::verify`],
    /// whose verifier checks the same signatures in about a quarter of the
    /// time.
    pub fn verify_prehash(
        message_digest: &[u8; 32],
        signature: &[u8; 64],
        public_key: &[u8],
    ) -> CryptoResult<bool> {
        if !is_supported_sec1_point(public_key) {
            return Err(CryptoError::invalid_key(
                "Invalid public key: unsupported secp256r1 SEC1 encoding",
            ));
        }
        let public_key = P256PublicKey::from_sec1_bytes(public_key)
            .map_err(|e| CryptoError::invalid_key(format!("Invalid public key: {e}")))?;
        let verifying_key = VerifyingKey::from(public_key);
        let signature = Signature::try_from(signature.as_slice())
            .map_err(|e| CryptoError::invalid_signature(format!("Invalid signature: {e}")))?;
        Ok(verifying_key
            .verify_prehash(message_digest, &signature)
            .is_ok())
    }

    /// Signs NeoFS data using P-256 over a SHA-512 prehash.
    ///
    /// NeoFS serializes this signature as `0x04 || raw_ecdsa_signature`.
    pub fn sign_neofs_sha512(
        data: &[u8],
        private_key: &[u8; 32],
    ) -> CryptoResult<[u8; NEOFS_ECDSA_SHA512_SIGNATURE_LEN]> {
        let signing_key = SigningKey::try_from(private_key.as_slice())
            .map_err(|e| CryptoError::invalid_key(format!("Invalid private key: {e}")))?;
        let digest = Crypto::sha512(data);
        let signature: Signature = signing_key
            .sign_prehash(&digest)
            .map_err(|e| CryptoError::invalid_signature(format!("Failed to sign: {e}")))?;

        let mut output = [0u8; NEOFS_ECDSA_SHA512_SIGNATURE_LEN];
        output[0] = NEOFS_ECDSA_SHA512_PREFIX;
        output[1..].copy_from_slice(&signature.to_bytes());
        Ok(output)
    }

    /// Verifies a NeoFS P-256 signature over a SHA-512 prehash.
    ///
    /// The verifier preserves current NeoFS behavior by requiring a 65-byte signature while
    /// ignoring the first byte instead of enforcing the `0x04` prefix.
    pub fn verify_neofs_sha512(
        data: &[u8],
        signature: &[u8],
        public_key: &[u8],
    ) -> CryptoResult<bool> {
        if signature.len() != NEOFS_ECDSA_SHA512_SIGNATURE_LEN {
            return Err(CryptoError::invalid_signature(format!(
                "NeoFS signature must be {NEOFS_ECDSA_SHA512_SIGNATURE_LEN} bytes"
            )));
        }

        if !is_supported_sec1_point(public_key) {
            return Err(CryptoError::invalid_key(
                "Invalid public key: unsupported secp256r1 SEC1 encoding",
            ));
        }

        let public_key = P256PublicKey::from_sec1_bytes(public_key)
            .map_err(|e| CryptoError::invalid_key(format!("Invalid public key: {e}")))?;
        let verifying_key = VerifyingKey::from(public_key);
        let signature = Signature::try_from(&signature[1..])
            .map_err(|e| CryptoError::invalid_signature(format!("Invalid signature: {e}")))?;
        let digest = Crypto::sha512(data);
        Ok(verifying_key.verify_prehash(&digest, &signature).is_ok())
    }
}
