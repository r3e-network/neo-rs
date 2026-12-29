use crate::ecc::is_supported_sec1_point;
use crate::error::CryptoError;
use crate::{Crypto, CryptoResult};
use core::convert::TryFrom;
use p256::{
    SecretKey as P256SecretKey,
    ecdsa::{
        Signature, SigningKey, VerifyingKey,
        signature::{
            Signer as _,
            hazmat::{PrehashSigner, PrehashVerifier},
        },
    },
    elliptic_curve::Generate,
};
use std::cell::RefCell;
use zeroize::Zeroizing;

/// ECDSA operations for secp256r1 (P-256, Neo's primary curve).
#[derive(Debug, Clone, Copy)]
pub struct Secp256r1Crypto;

/// Signature prefix used by NeoFS ECDSA_SHA512 signatures.
pub(super) const NEOFS_ECDSA_SHA512_PREFIX: u8 = 0x04;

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
    pub fn generate_private_key() -> Zeroizing<[u8; 32]> {
        let secret_key = P256SecretKey::generate();
        let bytes = Zeroizing::new(secret_key.to_bytes());
        let mut key = Zeroizing::new([0u8; 32]);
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
    /// point cache with a 4-slot lock-free thread-local front cache) to its 65-byte
    /// uncompressed form.
    pub fn decompress_uncompressed(public_key: &[u8]) -> CryptoResult<[u8; 65]> {
        thread_local! {
            static LOCAL_DECOMPRESS: RefCell<([Option<([u8; 33], [u8; 65])>; 4], usize)> =
                const { RefCell::new(([None, None, None, None], 0)) };
        }
        if let Ok(comp) = <[u8; 33]>::try_from(public_key) {
            if let Some(hit) = LOCAL_DECOMPRESS.with(|c| {
                let borrow = c.borrow();
                for (k, v) in borrow.0.iter().flatten() {
                    if *k == comp {
                        return Some(*v);
                    }
                }
                None
            }) {
                return Ok(hit);
            }
            let uncomp = crate::ecc::cached_or_decompress_p256_uncompressed(public_key)?;
            LOCAL_DECOMPRESS.with(|c| {
                let mut borrow = c.borrow_mut();
                let idx = borrow.1;
                borrow.1 = (idx + 1) & 3;
                borrow.0[idx] = Some((comp, uncomp));
            });
            return Ok(uncomp);
        }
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

        #[cfg(target_arch = "x86_64")]
        if let Some(verified) = super::p256_fast::try_verify_uncompressed_fast(
            message,
            signature,
            uncompressed_public_key,
        ) {
            return Ok(verified);
        }

        #[cfg(not(target_arch = "wasm32"))]
        {
            let key = ring::signature::UnparsedPublicKey::new(
                &ring::signature::ECDSA_P256_SHA256_FIXED,
                uncompressed_public_key,
            );
            let result = key.verify(message, signature.as_slice()).is_ok();
            Ok(result)
        }
        #[cfg(target_arch = "wasm32")]
        {
            let verifying_key = VerifyingKey::from_sec1_bytes(uncompressed_public_key)
                .map_err(|e| CryptoError::invalid_key(format!("Invalid public key: {e}")))?;
            let sig = Signature::try_from(signature.as_slice())
                .map_err(|e| CryptoError::invalid_signature(format!("Invalid signature: {e}")))?;
            let digest = crate::Crypto::sha256(message);
            Ok(verifying_key.verify_prehash(&digest, &sig).is_ok())
        }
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
        #[cfg(target_arch = "x86_64")]
        {
            let uncompressed = Self::decompress_uncompressed(public_key)?;
            if !is_valid_p256_scalar(&signature[..32]) || !is_valid_p256_scalar(&signature[32..]) {
                return Err(CryptoError::invalid_signature(
                    "Invalid signature: signature error",
                ));
            }
            if let Some(verified) = super::p256_fast::try_verify_prehash_uncompressed_fast(
                message_digest,
                signature,
                &uncompressed,
            ) {
                return Ok(verified);
            }
        }
        let verifying_key = crate::ecc::cached_or_decompress_p256_verifying_key(public_key)?;
        let signature = Signature::try_from(signature.as_slice())
            .map_err(|e| CryptoError::invalid_signature(format!("Invalid signature: {e}")))?;
        Ok(verifying_key
            .verify_prehash(message_digest, &signature)
            .is_ok())
    }

    /// Verifies a batch of `(message, signature, public_key)` tuples using the
    /// fast `ring` P-256 verifier (~3x faster than `verify_batch_prehash` on
    /// typical transaction/header payloads), parallelizing with `rayon` when
    /// `items.len() >= 8`.
    #[must_use]
    pub fn verify_batch(items: &[(&[u8], [u8; 64], &[u8])]) -> Vec<CryptoResult<bool>> {
        const PARALLEL_THRESHOLD: usize = 8;
        if items.len() < PARALLEL_THRESHOLD {
            return items
                .iter()
                .map(|(msg, sig, pk)| Self::verify(msg, sig, pk))
                .collect();
        }
        #[cfg(not(feature = "parallel"))]
        {
            items
                .iter()
                .map(|(msg, sig, pk)| Self::verify(msg, sig, pk))
                .collect()
        }
        #[cfg(feature = "parallel")]
        {
            use rayon::prelude::*;
            items
                .par_iter()
                .map(|(msg, sig, pk)| Self::verify(msg, sig, pk))
                .collect()
        }
    }

    /// Returns `true` iff every `(message, signature, public_key)` tuple verifies
    /// validly via `ring`, parallelizing with `rayon` when `items.len() >= 8`
    /// and short-circuiting on the first failure.
    #[must_use]
    pub fn verify_all(items: &[(&[u8], [u8; 64], &[u8])]) -> bool {
        const PARALLEL_THRESHOLD: usize = 8;
        if items.len() < PARALLEL_THRESHOLD {
            return items
                .iter()
                .all(|(msg, sig, pk)| matches!(Self::verify(msg, sig, pk), Ok(true)));
        }
        #[cfg(not(feature = "parallel"))]
        {
            items
                .iter()
                .all(|(msg, sig, pk)| matches!(Self::verify(msg, sig, pk), Ok(true)))
        }
        #[cfg(feature = "parallel")]
        {
            use rayon::prelude::*;
            items
                .par_iter()
                .all(|(msg, sig, pk)| matches!(Self::verify(msg, sig, pk), Ok(true)))
        }
    }

    /// Verifies a batch of `(digest, signature, public_key)` tuples in parallel
    /// via `rayon` when `items.len() >= 8` (falling back to a tight serial loop
    /// for smaller batches to avoid scheduling overhead).
    #[must_use]
    pub fn verify_batch_prehash(items: &[([u8; 32], [u8; 64], &[u8])]) -> Vec<CryptoResult<bool>> {
        const PARALLEL_THRESHOLD: usize = 8;
        if items.len() < PARALLEL_THRESHOLD {
            return items
                .iter()
                .map(|(digest, sig, pk)| Self::verify_prehash(digest, sig, pk))
                .collect();
        }
        #[cfg(not(feature = "parallel"))]
        {
            items
                .iter()
                .map(|(digest, sig, pk)| Self::verify_prehash(digest, sig, pk))
                .collect()
        }
        #[cfg(feature = "parallel")]
        {
            use rayon::prelude::*;
            items
                .par_iter()
                .map(|(digest, sig, pk)| Self::verify_prehash(digest, sig, pk))
                .collect()
        }
    }

    /// Returns `true` iff every `(digest, signature, public_key)` tuple verifies
    /// validly, parallelizing with `rayon` for batches of `>= 8` entries and
    /// short-circuiting on the first failure.
    #[must_use]
    pub fn verify_all_prehash(items: &[([u8; 32], [u8; 64], &[u8])]) -> bool {
        const PARALLEL_THRESHOLD: usize = 8;
        if items.len() < PARALLEL_THRESHOLD {
            return items.iter().all(|(digest, sig, pk)| {
                matches!(Self::verify_prehash(digest, sig, pk), Ok(true))
            });
        }
        #[cfg(not(feature = "parallel"))]
        {
            items
                .iter()
                .all(|(digest, sig, pk)| matches!(Self::verify_prehash(digest, sig, pk), Ok(true)))
        }
        #[cfg(feature = "parallel")]
        {
            use rayon::prelude::*;
            items
                .par_iter()
                .all(|(digest, sig, pk)| matches!(Self::verify_prehash(digest, sig, pk), Ok(true)))
        }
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

        let verifying_key = crate::ecc::cached_or_decompress_p256_verifying_key(public_key)?;
        let signature = Signature::try_from(&signature[1..])
            .map_err(|e| CryptoError::invalid_signature(format!("Invalid signature: {e}")))?;
        let digest = Crypto::sha512(data);
        Ok(verifying_key.verify_prehash(&digest, &signature).is_ok())
    }
}

#[cfg(test)]
mod batch_tests {
    use super::*;

    #[test]
    fn verify_batch_and_all_prehash_handle_serial_parallel_and_bad_entries() {
        let mut keys = Vec::new();
        let mut digests = Vec::new();
        let mut sigs = Vec::new();
        for i in 0u8..12 {
            let mut priv_key = [0u8; 32];
            priv_key[31] = i + 1;
            let pub_key = Secp256r1Crypto::derive_public_key(&priv_key).expect("pubkey");
            let digest = Crypto::sha256(&[i, 0xaa, 0xbb]);
            let sig = Secp256r1Crypto::sign_prehash(&digest, &priv_key).expect("sign");
            keys.push(pub_key);
            digests.push(digest);
            sigs.push(sig);
        }

        let all_valid: Vec<([u8; 32], [u8; 64], &[u8])> = (0..12)
            .map(|i| (digests[i], sigs[i], keys[i].as_slice()))
            .collect();
        // Serial threshold (< 8)
        assert!(Secp256r1Crypto::verify_all_prehash(&all_valid[..4]));
        assert!(
            Secp256r1Crypto::verify_batch_prehash(&all_valid[..4])
                .into_iter()
                .all(|r| matches!(r, Ok(true)))
        );
        // Parallel threshold (>= 8)
        assert!(Secp256r1Crypto::verify_all_prehash(&all_valid));
        assert!(
            Secp256r1Crypto::verify_batch_prehash(&all_valid)
                .into_iter()
                .all(|r| matches!(r, Ok(true)))
        );

        let mut with_bad = all_valid.clone();
        with_bad[9].1[0] ^= 0x01;
        assert!(!Secp256r1Crypto::verify_all_prehash(&with_bad));
        let results = Secp256r1Crypto::verify_batch_prehash(&with_bad);
        assert!(matches!(results[0], Ok(true)));
        assert!(matches!(results[9], Ok(false)));
        assert!(matches!(results[11], Ok(true)));

        let msgs: Vec<[u8; 3]> = (0u8..12).map(|i| [i, 0xaa, 0xbb]).collect();
        let all_valid_msgs: Vec<(&[u8], [u8; 64], &[u8])> = (0..12)
            .map(|i| (msgs[i].as_slice(), sigs[i], keys[i].as_slice()))
            .collect();
        assert!(Secp256r1Crypto::verify_all(&all_valid_msgs[..4]));
        assert!(Secp256r1Crypto::verify_all(&all_valid_msgs));
        assert!(
            Secp256r1Crypto::verify_batch(&all_valid_msgs)
                .into_iter()
                .all(|r| matches!(r, Ok(true)))
        );
        let mut with_bad_msg = all_valid_msgs.clone();
        with_bad_msg[9].1[0] ^= 0x01;
        assert!(!Secp256r1Crypto::verify_all(&with_bad_msg));
        let msg_results = Secp256r1Crypto::verify_batch(&with_bad_msg);
        assert!(matches!(msg_results[0], Ok(true)));
        assert!(matches!(msg_results[9], Ok(false)));
        assert!(matches!(msg_results[11], Ok(true)));
    }
}
