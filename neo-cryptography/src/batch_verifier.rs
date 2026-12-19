//! Signature verification helper for Neo N3 blockchain
//!
//! Collects ECDSA verification requests and checks them one at a time, caching
//! the aggregate result so repeated queries do not re-verify.

use crate::error::CryptoResult;
use crate::signature::Secp256r1Crypto;
#[cfg(feature = "parallel")]
use rayon::prelude::*;
#[cfg(feature = "parallel")]
use std::sync::atomic::{AtomicBool, Ordering};

#[cfg(feature = "parallel")]
const PARALLEL_VERIFY_THRESHOLD: usize = 4;

/// Components needed for a single signature verification
#[derive(Debug, Clone)]
pub struct SignatureComponents {
    /// 32-byte message digest (pre-hashed with SHA-256)
    pub message_digest: [u8; 32],

    /// 64-byte ECDSA signature
    pub signature: [u8; 64],

    /// 33-byte compressed public key
    pub public_key: [u8; 33],
}

/// Parallel-capable signature verifier with result caching.
///
/// Verifies signatures individually — does not perform cryptographic
/// batch/aggregate verification (no multi-scalar multiplication or
/// random-linear-combination trick). Batches of 4 or more signatures are
/// checked in parallel across the Rayon pool with cooperative early exit on the
/// first failure, and the aggregate verdict is cached until the batch changes.
#[derive(Debug)]
pub struct BatchVerifier {
    /// All collected (signature, message, public_key) tuples
    batch: Vec<SignatureComponents>,

    /// Whether we've verified this batch yet
    verified: bool,

    /// Error if verification failed
    error: Option<String>,
}

impl Default for BatchVerifier {
    fn default() -> Self {
        Self::new()
    }
}

impl BatchVerifier {
    /// Create a new empty batch verifier with pre-allocated capacity
    #[must_use]
    pub fn new() -> Self {
        Self {
            batch: Vec::with_capacity(32), // Optimized for typical block sizes (~2000 TX)
            verified: false,
            error: None,
        }
    }

    /// Add a signature verification to the batch
    ///
    /// # Arguments
    /// * `message_digest` - 32-byte pre-hashed message
    /// * `signature` - 64-byte ECDSA signature  
    /// * `public_key` - 33-byte compressed public key
    pub fn add(&mut self, message_digest: [u8; 32], signature: [u8; 64], public_key: [u8; 33]) {
        self.batch.push(SignatureComponents {
            message_digest,
            signature,
            public_key,
        });
        self.verified = false;
    }

    /// Verify all accumulated signatures
    ///
    /// Small batches are checked sequentially; batches of 4 or more entries are
    /// checked in parallel with cooperative early cancellation on failure. The
    /// verdict is cached until the batch changes.
    ///
    /// # Returns
    /// * `true` if ALL signatures are valid
    /// * `false` if ANY signature is invalid
    pub fn verify_all(&mut self) -> CryptoResult<bool> {
        if self.batch.is_empty() {
            return Ok(true);
        }

        if self.verified {
            return Ok(self.error.is_none());
        }

        #[cfg(feature = "parallel")]
        let all_valid = if self.batch.len() >= PARALLEL_VERIFY_THRESHOLD {
            let failed = AtomicBool::new(false);
            self.batch.par_iter().for_each(|components| {
                if failed.load(Ordering::Relaxed) {
                    return;
                }
                let ok = matches!(
                    Secp256r1Crypto::verify_prehash(
                        &components.message_digest,
                        &components.signature,
                        &components.public_key,
                    ),
                    Ok(true)
                );
                if !ok {
                    failed.store(true, Ordering::Relaxed);
                }
            });
            !failed.load(Ordering::Relaxed)
        } else {
            let mut valid = true;
            for components in &self.batch {
                match Secp256r1Crypto::verify_prehash(
                    &components.message_digest,
                    &components.signature,
                    &components.public_key,
                ) {
                    Ok(true) => {}
                    Ok(false) => {
                        valid = false;
                        break;
                    }
                    Err(e) => {
                        valid = false;
                        self.error = Some(format!("Verification error: {e:?}"));
                        break;
                    }
                }
            }
            valid
        };
        #[cfg(not(feature = "parallel"))]
        let all_valid = {
            let mut valid = true;
            for components in &self.batch {
                match Secp256r1Crypto::verify_prehash(
                    &components.message_digest,
                    &components.signature,
                    &components.public_key,
                ) {
                    Ok(true) => {}
                    Ok(false) => {
                        valid = false;
                        break;
                    }
                    Err(e) => {
                        valid = false;
                        self.error = Some(format!("Verification error: {e:?}"));
                        break;
                    }
                }
            }
            valid
        };

        self.verified = true;

        if !all_valid {
            self.error = Some("One or more signatures failed verification".to_string());
        }

        Ok(all_valid)
    }

    /// Get number of signatures accumulated so far
    #[must_use]
    pub fn len(&self) -> usize {
        self.batch.len()
    }

    /// Check if batch is empty
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.batch.is_empty()
    }

    /// Reset the batch verifier for reuse
    pub fn reset(&mut self) {
        self.batch.clear();
        self.verified = false;
        self.error = None;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Crypto, Secp256r1Crypto};

    #[test]
    fn parallel_batch_verifier_accepts_valid_and_rejects_corrupted_batches() {
        let mut verifier = BatchVerifier::new();
        for i in 0..8u8 {
            let mut key = [0u8; 32];
            key[31] = i + 1;
            let pk: [u8; 33] = Secp256r1Crypto::derive_public_key(&key)
                .unwrap()
                .try_into()
                .unwrap();
            let digest = Crypto::sha256(&[i; 16]);
            let sig = Secp256r1Crypto::sign_prehash(&digest, &key).unwrap();
            verifier.add(digest, sig, pk);
        }
        assert!(verifier.verify_all().unwrap());
        assert!(verifier.verify_all().unwrap());

        let mut bad_sig = [0u8; 64];
        bad_sig[0] = 1;
        verifier.add([0xaa; 32], bad_sig, [0x02; 33]);
        assert!(!verifier.verify_all().unwrap());
    }
}
