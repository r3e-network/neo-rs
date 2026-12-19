//! Witness signature verification primitives.
//!
//! Migrated from `neo-core::witness::verification`. Rewrites applied:
//! - `super::Witness` -> `neo_protocol::payloads::Witness` (canonical payload owner)
//! - `crate::smart_contract::helper::Helper` -> `crate::helper::Helper`
//! - `crate::error::{CoreError, CoreResult}` -> this crate's own error type
//!
//! The canonical `Witness` payload is owned by `neo-protocol`, so these
//! VM/crypto-aware methods cannot be inherent methods here (that would
//! violate the orphan rule). They are exposed as an extension trait instead,
//! preserving the historical `witness.verify_*()` call syntax.

use crate::error::{CoreError, CoreResult};
use crate::helper::Helper;
use neo_cryptography::Secp256r1Crypto;
use neo_primitives::UInt160;
use neo_protocol::payloads::Witness;
use neo_vm::script::parse_single_signature_invocation;
use std::convert::TryInto;

/// Verifies the witness signature (production-ready implementation).
pub fn verify_witness_signature(
    witness: &Witness,
    hash_data: &[u8],
    account: &UInt160,
) -> CoreResult<bool> {
    // 1. Extract public key and signature slices without heap allocation.
    let public_key = extract_public_key_slice(witness)?;
    let signature = extract_signature_slice(witness)?;

    // 2. Reject wrong-account witnesses before expensive ECDSA curve math;
    //    `is_signature_contract` already verified the exact redeem-script layout.
    if UInt160::from_script(witness.verification_script()) != *account {
        return Ok(false);
    }

    // 3. Verify signature against hash_data using the public key.
    verify_ecdsa_signature(hash_data, signature, public_key)
}

/// Verifies a multi-signature witness against the provided message.
pub fn verify_witness_multi_signature(
    message: &[u8],
    account: &UInt160,
    required_signatures: usize,
    public_keys: &[Vec<u8>],
    signatures: &[Vec<u8>],
) -> CoreResult<bool> {
    if required_signatures == 0
        || public_keys.is_empty()
        || required_signatures > public_keys.len()
        || signatures.len() != required_signatures
    {
        return Ok(false);
    }

    let Ok(expected_account) = Helper::try_multi_sig_script_hash(required_signatures, public_keys)
    else {
        return Ok(false);
    };

    if expected_account != *account {
        return Ok(false);
    }

    // CheckMultisig consumes public keys in verification-script order. Contract
    // construction sorts ECPoints by X then Y (C# ECPoint.CompareTo), which is
    // not necessarily the same as lexicographic compressed-key ordering. Keep
    // the caller's script order so each signature stays aligned with its slot.
    // Intentionally use `Secp256r1Crypto::verify` (`ring` assembly P-256) rather
    // than `verify_prehash` (`p256` pure Rust): measured ~3x faster even at 1 KiB.
    let total_keys = public_keys.len();
    let mut sig_index = 0usize;
    let mut key_index = 0usize;

    while sig_index < required_signatures && key_index < total_keys {
        let signature = &signatures[sig_index];
        if signature.len() != 64 {
            return Ok(false);
        }

        let signature_bytes: [u8; 64] = signature
            .as_slice()
            .try_into()
            .map_err(|_| CoreError::invalid_data("Invalid signature length"))?;

        let verified = Secp256r1Crypto::verify(message, &signature_bytes, &public_keys[key_index])
            .map_err(|e| CoreError::Cryptographic {
                message: format!("ECDSA verification failed: {e}"),
            })?;

        if verified {
            sig_index += 1;
        }

        key_index += 1;

        if required_signatures - sig_index > total_keys - key_index {
            return Ok(false);
        }
    }

    Ok(sig_index == required_signatures)
}

/// Extracts the compressed public key slice from a single-signature verification script.
fn extract_public_key_slice(witness: &Witness) -> Result<&[u8], CoreError> {
    if !Helper::is_signature_contract(witness.verification_script()) {
        return Err(CoreError::Invalid {
            message: "Unsupported verification script format".to_string(),
        });
    }

    let public_key = &witness.verification_script()[2..35];

    if public_key[0] != 0x02 && public_key[0] != 0x03 {
        return Err(CoreError::Invalid {
            message: "Invalid compressed public key format".to_string(),
        });
    }

    Ok(public_key)
}

/// Extracts the 64-byte signature slice from a single-signature invocation script.
///
/// The `PUSHDATA1`/length layout is owned by `neo-vm`'s
/// [`parse_single_signature_invocation`]; this only maps the absent case onto
/// this crate's error type so the layout cannot drift from the canonical one.
fn extract_signature_slice(witness: &Witness) -> Result<&[u8], CoreError> {
    parse_single_signature_invocation(witness.invocation_script()).ok_or_else(|| {
        CoreError::Invalid {
            message: "Invalid invocation script format".to_string(),
        }
    })
}

/// Verifies ECDSA signature (matches C# ECDsa.VerifyData exactly).
fn verify_ecdsa_signature(
    hash_data: &[u8],
    signature: &[u8],
    public_key: &[u8],
) -> CoreResult<bool> {
    // Real C# Neo N3 implementation: ECDsa.VerifyData

    let signature_bytes: [u8; 64] = signature
        .try_into()
        .map_err(|_| CoreError::invalid_data("Invalid signature length"))?;

    Secp256r1Crypto::verify(hash_data, &signature_bytes, public_key).map_err(|e| {
        CoreError::Cryptographic {
            message: format!("ECDSA verification failed: {e}"),
        }
    })
}

/// Witness verification helpers over the canonical `neo-protocol` payload.
pub trait WitnessExt {
    /// Verifies the witness signature against `hash_data` for `account`.
    fn verify_signature(&self, hash_data: &[u8], account: &UInt160) -> CoreResult<bool>;

    /// Verifies a multi-signature witness against the provided message.
    fn verify_multi_signature(
        &self,
        message: &[u8],
        account: &UInt160,
        required_signatures: usize,
        public_keys: &[Vec<u8>],
        signatures: &[Vec<u8>],
    ) -> CoreResult<bool>;
}

impl WitnessExt for Witness {
    fn verify_signature(&self, hash_data: &[u8], account: &UInt160) -> CoreResult<bool> {
        verify_witness_signature(self, hash_data, account)
    }

    fn verify_multi_signature(
        &self,
        message: &[u8],
        account: &UInt160,
        required_signatures: usize,
        public_keys: &[Vec<u8>],
        signatures: &[Vec<u8>],
    ) -> CoreResult<bool> {
        verify_witness_multi_signature(
            message,
            account,
            required_signatures,
            public_keys,
            signatures,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use neo_cryptography::{Crypto, ECPoint};

    #[test]
    fn test_witness_verify_multi_signature() {
        let message = b"neo-multisig-test";
        let candidates: Vec<([u8; 32], Vec<u8>)> = (1u8..=32)
            .map(|value| {
                let private_key = [value; 32];
                let public_key = Secp256r1Crypto::derive_public_key(&private_key).unwrap();
                (private_key, public_key)
            })
            .collect();

        // Find fixed keys whose C# ECPoint ordering differs from compressed
        // byte ordering. This specifically guards against re-sorting keys in
        // the verifier after the signatures have been assigned script slots.
        let (left, right) = 'search: {
            for (left_index, left) in candidates.iter().enumerate() {
                for right in candidates.iter().skip(left_index + 1) {
                    let point_order = ECPoint::from_bytes(&left.1)
                        .unwrap()
                        .cmp(&ECPoint::from_bytes(&right.1).unwrap());
                    if point_order != left.1.cmp(&right.1) {
                        break 'search (left.clone(), right.clone());
                    }
                }
            }
            panic!("fixed P-256 key set must contain differing orderings");
        };

        let m = 2usize;
        let mut pairs = [left, right];
        pairs.sort_by(|(_, left), (_, right)| {
            ECPoint::from_bytes(left)
                .unwrap()
                .cmp(&ECPoint::from_bytes(right).unwrap())
        });

        let public_keys: Vec<Vec<u8>> = pairs.iter().map(|(_, public)| public.clone()).collect();
        let verification_script = Helper::multi_sig_redeem_script(m, &public_keys);
        let account = UInt160::from_script(&verification_script);

        let signatures: Vec<Vec<u8>> = pairs
            .iter()
            .map(|(private_key, _)| {
                Secp256r1Crypto::sign_prehash(&Crypto::sha256(message), private_key)
                    .unwrap()
                    .to_vec()
            })
            .collect();

        let ok = verify_witness_multi_signature(message, &account, m, &public_keys, &signatures)
            .unwrap();
        assert!(ok);

        let bad =
            verify_witness_multi_signature(message, &account, m, &public_keys, &signatures[..1])
                .unwrap();
        assert!(!bad);
    }

    #[test]
    fn verify_witness_signature_validates_account_and_malformed_inputs_without_alloc() {
        let private_key = [7u8; 32];
        let public_key = Secp256r1Crypto::derive_public_key(&private_key).unwrap();
        let verification_script = Helper::signature_redeem_script(&public_key);
        let account = UInt160::from_script(&verification_script);
        let message = b"neo-single-sig-witness-test";
        let signature = Secp256r1Crypto::sign(message, &private_key).unwrap();

        let mut invocation_script = Vec::with_capacity(66);
        invocation_script.push(neo_vm::OpCode::PUSHDATA1.byte());
        invocation_script.push(64);
        invocation_script.extend_from_slice(&signature);

        let witness = Witness::new_with_scripts(invocation_script, verification_script.clone());
        assert!(verify_witness_signature(&witness, message, &account).unwrap());
        assert!(!verify_witness_signature(&witness, b"other", &account).unwrap());
        assert!(!verify_witness_signature(&witness, message, &UInt160::zero()).unwrap());

        let bad_inv = Witness::new_with_scripts(vec![0x01, 0x02], verification_script);
        assert!(verify_witness_signature(&bad_inv, message, &account).is_err());

        let bad_ver = Witness::new_with_scripts(vec![neo_vm::OpCode::PUSHDATA1.byte(); 66], vec![]);
        assert!(verify_witness_signature(&bad_ver, message, &account).is_err());
    }

    #[test]
    fn streaming_multi_sig_script_hash_matches_materialized_script() {
        let keys: Vec<Vec<u8>> = (1u8..=130)
            .map(|i| {
                let mut sk = [0u8; 32];
                sk[31] = i;
                Secp256r1Crypto::derive_public_key(&sk).unwrap()
            })
            .collect();
        // Cover stack fast path (n <= 21), heap path (n > 21), and PUSH16/PUSHINT8/PUSHINT16 boundaries.
        for (m, n) in [(1, 1), (4, 7), (15, 21), (16, 21), (17, 25), (127, 130), (128, 130)] {
            let mut rev_subset = keys[..n].to_vec();
            rev_subset.reverse();
            let materialized = Helper::try_multi_sig_redeem_script(m, &rev_subset).unwrap();
            let expected = UInt160::from_script(&materialized);
            let actual = Helper::try_multi_sig_script_hash(m, &rev_subset).unwrap();
            assert_eq!(actual, expected, "mismatch for m={m}, n={n}");
        }
        assert!(Helper::try_multi_sig_script_hash(0, &keys[..1]).is_err());
        assert!(Helper::try_multi_sig_script_hash(2, &keys[..1]).is_err());
        assert!(Helper::try_multi_sig_script_hash(1, &[]).is_err());
        assert!(Helper::try_multi_sig_script_hash(1, &[vec![0x02; 32]]).is_err());
    }
}
