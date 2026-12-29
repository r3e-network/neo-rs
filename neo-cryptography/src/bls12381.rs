//! BLS12-381 signature helpers for Neo.
//!
//! This module wraps the widely used `blst` crate while keeping Neo's exact
//! domain separation tag and encoding choices isolated from general crypto
//! utilities.

use crate::error::{CryptoError, CryptoResult};
use blst::BLST_ERROR;
use blst::min_sig::{AggregatePublicKey, AggregateSignature, PublicKey, SecretKey, Signature};
use rand::{RngCore, rngs::OsRng};
use zeroize::Zeroizing;

/// BLS12-381 operations using the `blst` crate.
///
/// Neo uses the "minimal-signature-size" scheme:
/// - Private key: scalar (32 bytes)
/// - Public key: G2 point (96 bytes compressed)
/// - Signature: G1 point (48 bytes compressed)
#[derive(Debug, Clone, Copy)]
pub struct Bls12381Crypto;

/// Domain Separation Tag for Neo BLS12-381 signatures.
///
/// This must match the C# implementation exactly for cross-compatibility.
const NEO_BLS_DST: &[u8] = b"BLS_SIG_BLS12381G1_XMD:SHA-256_SSWU_RO_NUL_";

/// Domain Separation Tag for IETF BLS12-381 Proof-of-Possession signatures.
const NEO_BLS_POP_DST: &[u8] = b"BLS_POP_BLS12381G1_XMD:SHA-256_SSWU_RO_POP_";

impl Bls12381Crypto {
    fn secret_key_from_neo_bytes(private_key: &[u8; 32]) -> CryptoResult<SecretKey> {
        if private_key.iter().all(|b| *b == 0) {
            return Err(CryptoError::invalid_key(
                "Invalid private key: scalar cannot be zero",
            ));
        }

        // Preserve the previous Neo helper behavior: the 32-byte scalar is
        // interpreted as little-endian, while `blst::min_sig` expects big-endian.
        let mut big_endian = Zeroizing::new(*private_key);
        big_endian.reverse();
        SecretKey::from_bytes(big_endian.as_ref())
            .map_err(|_| CryptoError::invalid_key("Invalid private key: scalar not in Fr field"))
    }

    fn parse_signature(
        signature: &[u8; 48],
        encoding_message: &'static str,
        subgroup_message: &'static str,
    ) -> CryptoResult<Signature> {
        let signature = Signature::from_bytes(signature)
            .map_err(|_| CryptoError::invalid_signature(encoding_message))?;
        signature
            .validate(true)
            .map_err(|_| CryptoError::invalid_signature(subgroup_message))?;
        Ok(signature)
    }

    fn parse_public_key(
        public_key: &[u8; 96],
        encoding_message: &'static str,
        subgroup_message: &'static str,
    ) -> CryptoResult<PublicKey> {
        let public_key = PublicKey::from_bytes(public_key)
            .map_err(|_| CryptoError::invalid_key(encoding_message))?;
        public_key
            .validate()
            .map_err(|_| CryptoError::invalid_key(subgroup_message))?;
        Ok(public_key)
    }

    /// Generates a new random private key using cryptographically secure RNG.
    #[must_use]
    pub fn generate_private_key() -> Zeroizing<[u8; 32]> {
        let mut ikm = Zeroizing::new([0u8; 32]);
        OsRng.fill_bytes(ikm.as_mut());

        let secret_key = SecretKey::key_gen(ikm.as_ref(), &[])
            .expect("32-byte random IKM should generate a valid BLS secret key");
        let mut private_key = Zeroizing::new(secret_key.to_bytes());
        private_key.as_mut().reverse();
        private_key
    }

    /// Derives a public key from a private key.
    ///
    /// Returns a 96-byte compressed G2 point.
    pub fn derive_public_key(private_key: &[u8; 32]) -> CryptoResult<[u8; 96]> {
        Ok(Self::secret_key_from_neo_bytes(private_key)?
            .sk_to_pk()
            .to_bytes())
    }

    /// Signs a message with BLS12-381.
    ///
    /// Returns a 48-byte compressed G1 signature.
    pub fn sign(message: &[u8], private_key: &[u8; 32]) -> CryptoResult<[u8; 48]> {
        Ok(Self::secret_key_from_neo_bytes(private_key)?
            .sign(message, NEO_BLS_DST, &[])
            .to_bytes())
    }

    /// Verifies a BLS12-381 signature.
    ///
    /// Signature is a 48-byte compressed G1 point; public key is a 96-byte
    /// compressed G2 point.
    pub fn verify(
        message: &[u8],
        signature: &[u8; 48],
        public_key: &[u8; 96],
    ) -> CryptoResult<bool> {
        let signature = Self::parse_signature(
            signature,
            "Invalid signature encoding",
            "Signature not in G1 subgroup",
        )?;
        let public_key = Self::parse_public_key(
            public_key,
            "Invalid public key encoding",
            "Public key not in G2 subgroup",
        )?;

        // Both `signature` and `public_key` were already subgroup-validated by
        // `parse_signature` and `parse_public_key` above; avoid running both
        // subgroup checks a second time inside `blst::Signature::verify`.
        Ok(
            signature.verify(false, message, NEO_BLS_DST, &[], &public_key, false)
                == BLST_ERROR::BLST_SUCCESS,
        )
    }

    /// Aggregates multiple BLS signatures into one.
    ///
    /// Used for dBFT consensus where multiple validators sign.
    pub fn aggregate_signatures(signatures: &[[u8; 48]]) -> CryptoResult<[u8; 48]> {
        if signatures.is_empty() {
            return Err(CryptoError::invalid_argument("No signatures to aggregate"));
        }

        if signatures.len() == 1 {
            let parsed = Self::parse_signature(
                &signatures[0],
                "Invalid signature",
                "Signature not in G1 subgroup",
            )?;
            return Ok(parsed.to_bytes());
        }

        let signatures = signatures
            .iter()
            .enumerate()
            .map(|(index, signature)| {
                if index == 0 {
                    Self::parse_signature(
                        signature,
                        "Invalid first signature",
                        "First signature not in G1 subgroup",
                    )
                } else {
                    Self::parse_signature(
                        signature,
                        "Invalid signature in aggregation",
                        "Signature not in G1 subgroup",
                    )
                }
            })
            .collect::<CryptoResult<Vec<_>>>()?;
        let signature_refs: Vec<&Signature> = signatures.iter().collect();
        let aggregate = AggregateSignature::aggregate(&signature_refs, false)
            .map_err(|_| CryptoError::invalid_signature("Invalid signature in aggregation"))?;

        Ok(aggregate.to_signature().to_bytes())
    }

    /// Creates an IETF Proof-of-Possession signature over the signer's public key.
    pub fn create_proof_of_possession(private_key: &[u8; 32]) -> CryptoResult<[u8; 48]> {
        let sk = Self::secret_key_from_neo_bytes(private_key)?;
        let pk_bytes = sk.sk_to_pk().to_bytes();
        Ok(sk.sign(&pk_bytes, NEO_BLS_POP_DST, &[]).to_bytes())
    }

    /// Verifies an IETF Proof-of-Possession signature bound to `public_key`.
    pub fn verify_proof_of_possession(public_key: &[u8; 96], pop: &[u8; 48]) -> CryptoResult<bool> {
        let pk = Self::parse_public_key(
            public_key,
            "Invalid public key encoding",
            "Public key not in G2 subgroup",
        )?;
        let sig = Self::parse_signature(
            pop,
            "Invalid proof-of-possession encoding",
            "Proof-of-possession not in G1 subgroup",
        )?;
        Ok(
            sig.verify(false, public_key, NEO_BLS_POP_DST, &[], &pk, false)
                == BLST_ERROR::BLST_SUCCESS,
        )
    }

    /// Verifies an aggregated same-message signature against distinct public keys
    /// accompanied by valid Proofs-of-Possession (prevents rogue-key attacks).
    pub fn verify_aggregated(
        message: &[u8],
        aggregated_signature: &[u8; 48],
        public_keys_with_pops: &[([u8; 96], [u8; 48])],
    ) -> CryptoResult<bool> {
        if public_keys_with_pops.is_empty() {
            return Err(CryptoError::invalid_argument("No public keys provided"));
        }

        let mut seen = std::collections::HashSet::with_capacity(public_keys_with_pops.len());
        let mut parsed_keys = Vec::with_capacity(public_keys_with_pops.len());
        for (index, (public_key, pop)) in public_keys_with_pops.iter().enumerate() {
            if !seen.insert(*public_key) {
                return Ok(false);
            }
            let pk = if index == 0 {
                Self::parse_public_key(
                    public_key,
                    "Invalid first public key",
                    "First public key not in G2 subgroup",
                )?
            } else {
                Self::parse_public_key(
                    public_key,
                    "Invalid public key in aggregation",
                    "Public key not in G2 subgroup",
                )?
            };
            let pop_sig = Self::parse_signature(
                pop,
                "Invalid proof-of-possession encoding",
                "Proof-of-possession not in G1 subgroup",
            )?;
            if pop_sig.verify(false, public_key, NEO_BLS_POP_DST, &[], &pk, false)
                != BLST_ERROR::BLST_SUCCESS
            {
                return Ok(false);
            }
            parsed_keys.push(pk);
        }
        let signature = Self::parse_signature(
            aggregated_signature,
            "Invalid signature encoding",
            "Signature not in G1 subgroup",
        )?;
        let public_key_refs: Vec<&PublicKey> = parsed_keys.iter().collect();
        let aggregate = AggregatePublicKey::aggregate(&public_key_refs, false)
            .map_err(|_| CryptoError::invalid_key("Invalid public key in aggregation"))?;
        let agg_pk = aggregate.to_public_key();
        if agg_pk.validate().is_err() {
            return Ok(false);
        }

        Ok(
            signature.verify(false, message, NEO_BLS_DST, &[], &agg_pk, false)
                == BLST_ERROR::BLST_SUCCESS,
        )
    }

    /// Verifies an aggregated signature over pairwise-distinct messages (rogue-key safe
    /// without Proofs-of-Possession under the BLS basic scheme).
    pub fn verify_aggregated_distinct(
        messages: &[&[u8]],
        aggregated_signature: &[u8; 48],
        public_keys: &[[u8; 96]],
    ) -> CryptoResult<bool> {
        if public_keys.is_empty() || messages.len() != public_keys.len() {
            return Err(CryptoError::invalid_argument(
                "Messages and public keys must be non-empty and equal length",
            ));
        }
        let mut seen = std::collections::HashSet::with_capacity(messages.len());
        for &msg in messages {
            if !seen.insert(msg) {
                return Err(CryptoError::invalid_argument(
                    "Aggregated distinct verification requires unique messages",
                ));
            }
        }
        let parsed_keys = public_keys
            .iter()
            .map(|pk| {
                Self::parse_public_key(
                    pk,
                    "Invalid public key in aggregation",
                    "Public key not in G2 subgroup",
                )
            })
            .collect::<CryptoResult<Vec<_>>>()?;
        let signature = Self::parse_signature(
            aggregated_signature,
            "Invalid signature encoding",
            "Signature not in G1 subgroup",
        )?;
        let pk_refs: Vec<&PublicKey> = parsed_keys.iter().collect();
        Ok(
            signature.aggregate_verify(false, messages, NEO_BLS_DST, &pk_refs, false)
                == BLST_ERROR::BLST_SUCCESS,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::Bls12381Crypto;

    const PRIVATE_KEY: [u8; 32] = [
        1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16, 17, 18, 19, 20, 21, 22, 23, 24, 25,
        26, 27, 28, 29, 30, 31, 32,
    ];
    const SECOND_PRIVATE_KEY: [u8; 32] = [
        33, 34, 35, 36, 37, 38, 39, 40, 41, 42, 43, 44, 45, 46, 47, 48, 49, 50, 51, 52, 53, 54, 55,
        56, 57, 58, 59, 60, 61, 62, 63, 64,
    ];
    const MESSAGE: &[u8] = b"neo-rs bls compatibility";

    fn decode_array<const N: usize>(hex: &str) -> [u8; N] {
        hex::decode(hex).unwrap().try_into().unwrap()
    }

    #[test]
    fn bls12381_compatibility_vector() {
        let public_key = Bls12381Crypto::derive_public_key(&PRIVATE_KEY).unwrap();
        let signature = Bls12381Crypto::sign(MESSAGE, &PRIVATE_KEY).unwrap();
        let second_public_key = Bls12381Crypto::derive_public_key(&SECOND_PRIVATE_KEY).unwrap();
        let second_signature = Bls12381Crypto::sign(MESSAGE, &SECOND_PRIVATE_KEY).unwrap();
        let aggregated =
            Bls12381Crypto::aggregate_signatures(&[signature, second_signature]).unwrap();

        assert_eq!(
            public_key,
            decode_array(
                "954087aafacc1046c0f0ad35d5b60163cb4771573f995afdd6f26cbeec117caaef1a94eed091f06cfbb04cd44819a4b419629b06ca5701c0c4a53b370db40a5adf174a8627ff0fe765eddfb0e4bb5debddcb7a268afec33c833f7f9466fded0c"
            )
        );
        assert_eq!(
            signature,
            decode_array(
                "8a0843ce5187848624a00a86ce657782def22e8ed59046a1723e0db715a018314d4a5982ac9abb5b8cbbd270f448ba0b"
            )
        );
        assert_eq!(
            aggregated,
            decode_array(
                "abf312ecc4e8c7d1c5acc41147a028cfb4d225abdb09ab0fe5d8bf98f1290328633824cb50768bbaebd1e064c9ad8c66"
            )
        );
        assert_eq!(
            Bls12381Crypto::aggregate_signatures(&[signature]).unwrap(),
            signature
        );
        assert!(Bls12381Crypto::verify(MESSAGE, &signature, &public_key).unwrap());
        let pop1 = Bls12381Crypto::create_proof_of_possession(&PRIVATE_KEY).unwrap();
        let pop2 = Bls12381Crypto::create_proof_of_possession(&SECOND_PRIVATE_KEY).unwrap();
        assert!(
            Bls12381Crypto::verify_aggregated(
                MESSAGE,
                &aggregated,
                &[(public_key, pop1), (second_public_key, pop2)],
            )
            .unwrap()
        );
        // Duplicate public keys must be rejected.
        assert!(
            !Bls12381Crypto::verify_aggregated(
                MESSAGE,
                &aggregated,
                &[(public_key, pop1), (public_key, pop1)],
            )
            .unwrap()
        );
    }

    #[test]
    fn generated_private_keys_are_valid_for_signing() {
        for index in 0..128 {
            let private_key = *Bls12381Crypto::generate_private_key();
            let public_key = Bls12381Crypto::derive_public_key(&private_key)
                .unwrap_or_else(|error| panic!("generated key {index} should derive: {error}"));
            let signature = Bls12381Crypto::sign(MESSAGE, &private_key)
                .unwrap_or_else(|error| panic!("generated key {index} should sign: {error}"));

            assert!(
                Bls12381Crypto::verify(MESSAGE, &signature, &public_key)
                    .unwrap_or_else(|error| panic!("generated key {index} should verify: {error}")),
                "generated key {index} signature should verify"
            );
        }
    }

    #[test]
    fn invalid_private_key_scalars_are_rejected() {
        assert!(Bls12381Crypto::derive_public_key(&[0u8; 32]).is_err());
        assert!(Bls12381Crypto::derive_public_key(&[0xffu8; 32]).is_err());
    }

    #[test]
    fn aggregate_single_invalid_signature_is_rejected() {
        assert!(Bls12381Crypto::aggregate_signatures(&[[0u8; 48]]).is_err());
        assert!(Bls12381Crypto::aggregate_signatures(&[[0xffu8; 48]]).is_err());
    }

    #[test]
    #[allow(unsafe_code)]
    fn test_rogue_key_rejected() {
        let victim_pk_bytes = Bls12381Crypto::derive_public_key(&PRIVATE_KEY).unwrap();
        let victim_pop = Bls12381Crypto::create_proof_of_possession(&PRIVATE_KEY).unwrap();
        let attacker_pk_bytes = Bls12381Crypto::derive_public_key(&SECOND_PRIVATE_KEY).unwrap();
        let attacker_pop = Bls12381Crypto::create_proof_of_possession(&SECOND_PRIVATE_KEY).unwrap();
        let forged_sig = Bls12381Crypto::sign(MESSAGE, &SECOND_PRIVATE_KEY).unwrap();

        // Compute rogue_pk = attacker_pk - victim_pk in G2 so rogue_pk + victim_pk == attacker_pk.
        let mut victim_aff = blst::blst_p2_affine::default();
        let mut attacker_aff = blst::blst_p2_affine::default();
        let mut victim_p2 = blst::blst_p2::default();
        let mut attacker_p2 = blst::blst_p2::default();
        let mut rogue_p2 = blst::blst_p2::default();
        let mut rogue_pk_bytes = [0u8; 96];
        // SAFETY: all structs are initialized stacks passed to blst with exact 96-byte compressed encodings.
        unsafe {
            assert_eq!(
                blst::blst_p2_uncompress(&mut victim_aff, victim_pk_bytes.as_ptr()),
                blst::BLST_ERROR::BLST_SUCCESS
            );
            assert_eq!(
                blst::blst_p2_uncompress(&mut attacker_aff, attacker_pk_bytes.as_ptr()),
                blst::BLST_ERROR::BLST_SUCCESS
            );
            blst::blst_p2_from_affine(&mut victim_p2, &victim_aff);
            blst::blst_p2_from_affine(&mut attacker_p2, &attacker_aff);
            blst::blst_p2_cneg(&mut victim_p2, true);
            blst::blst_p2_add_or_double(&mut rogue_p2, &attacker_p2, &victim_p2);
            blst::blst_p2_compress(rogue_pk_bytes.as_mut_ptr(), &rogue_p2);
        }

        // Neither the attacker's PoP nor the victim's PoP binds the rogue public key.
        assert!(
            !Bls12381Crypto::verify_aggregated(
                MESSAGE,
                &forged_sig,
                &[
                    (victim_pk_bytes, victim_pop),
                    (rogue_pk_bytes, attacker_pop)
                ],
            )
            .unwrap()
        );
    }

    #[test]
    fn test_verify_aggregated_distinct() {
        let msg_a = b"neo-rs distinct A";
        let msg_b = b"neo-rs distinct B";
        let pk_a = Bls12381Crypto::derive_public_key(&PRIVATE_KEY).unwrap();
        let pk_b = Bls12381Crypto::derive_public_key(&SECOND_PRIVATE_KEY).unwrap();
        let sig_a = Bls12381Crypto::sign(msg_a, &PRIVATE_KEY).unwrap();
        let sig_b = Bls12381Crypto::sign(msg_b, &SECOND_PRIVATE_KEY).unwrap();
        let agg = Bls12381Crypto::aggregate_signatures(&[sig_a, sig_b]).unwrap();
        assert!(
            Bls12381Crypto::verify_aggregated_distinct(&[msg_a, msg_b], &agg, &[pk_a, pk_b])
                .unwrap()
        );
        assert!(
            Bls12381Crypto::verify_aggregated_distinct(&[msg_a, msg_a], &agg, &[pk_a, pk_b])
                .is_err()
        );
    }
}
