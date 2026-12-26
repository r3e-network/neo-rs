//! CryptoLib native contract implementation.
//!
//! Provides cryptographic functions for the Neo blockchain.
//! Matches the C# Neo.SmartContract.Native.CryptoLib contract.

use super::{NativeContract, NativeMethod};
use crate::application_engine::ApplicationEngine;
use crate::error::CoreError as Error;
use crate::error::CoreResult as Result;
use crate::impl_native_contract;
use neo_cryptography::murmur::murmur32;
use neo_cryptography::{Crypto, Ed25519Crypto, HashAlgorithm, NamedCurveHash};
use neo_primitives::UInt160;
use neo_protocol::Hardfork;
use num_bigint::BigInt;
use num_traits::ToPrimitive;

mod bls12381;
mod metadata;

/// The CryptoLib native contract exposing hashing primitives (SHA-256, RIPEMD-160,
/// Murmur32, Keccak-256) plus signature verification and secp256k1 public-key recovery.
#[derive(Debug)]
pub struct CryptoLib {
    id: i32,
    hash: UInt160,
    methods: &'static [NativeMethod],
}

impl CryptoLib {
    const ID: i32 = -3;
    /// Consensus maximum message size in bytes for `HF_Iara` post-quantum verifiers
    /// (`CryptoLib.MaxPostQuantumMessageBytes = 4096`).
    pub const MAX_POST_QUANTUM_MESSAGE_BYTES: usize = 4096;

    /// Creates a new CryptoLib instance with its native method table.
    ///
    /// Hash: `0x726cb6e0cd8628a1350a611384688911ab75f51b`.
    pub fn new() -> Self {
        crate::native::stateless_native_contract!(
            CryptoLib,
            "0x726cb6e0cd8628a1350a611384688911ab75f51b"
        )
    }

    /// SHA256 hash function backed by the shared cryptography crate.
    fn sha256(&self, args: &[Vec<u8>]) -> Result<Vec<u8>> {
        let data = args
            .first()
            .ok_or_else(|| Error::native_contract("sha256 requires data argument"))?;

        Ok(Crypto::sha256(data).to_vec())
    }

    /// RIPEMD160 hash function backed by the shared cryptography crate.
    fn ripemd160(&self, args: &[Vec<u8>]) -> Result<Vec<u8>> {
        let data = args
            .first()
            .ok_or_else(|| Error::native_contract("ripemd160 requires data argument"))?;

        Ok(Crypto::ripemd160(data).to_vec())
    }

    /// Murmur32 hash function backed by the shared cryptography crate.
    fn murmur32(&self, args: &[Vec<u8>]) -> Result<Vec<u8>> {
        if args.len() != 2 {
            return Err(Error::native_contract(
                "murmur32 requires data and seed arguments".to_string(),
            ));
        }

        let seed = BigInt::from_signed_bytes_le(&args[1])
            .to_u32()
            .ok_or_else(|| Error::invalid_argument("Invalid murmur32 seed".to_string()))?;
        let hash = murmur32(&args[0], seed);
        Ok(hash.to_le_bytes().to_vec())
    }

    /// Keccak256 hash function backed by the shared cryptography crate.
    fn keccak256(&self, args: &[Vec<u8>]) -> Result<Vec<u8>> {
        let data = args
            .first()
            .ok_or_else(|| Error::native_contract("keccak256 requires data argument"))?;

        Ok(Crypto::keccak256(data).to_vec())
    }

    fn verify_with_falcon_padded_1024(&self, args: &[Vec<u8>]) -> Result<Vec<u8>> {
        if args.len() != 3 {
            return Err(Error::native_contract(
                "verifyWithFalconPadded1024 requires message, pubkey, and signature arguments",
            ));
        }
        let valid = args[0].len() <= Self::MAX_POST_QUANTUM_MESSAGE_BYTES
            && neo_cryptography::post_quantum::verify_falcon_padded_1024(
                &args[0], &args[1], &args[2],
            );
        Ok(vec![u8::from(valid)])
    }

    fn verify_with_sqisign_i(&self, args: &[Vec<u8>]) -> Result<Vec<u8>> {
        if args.len() != 3 {
            return Err(Error::native_contract(
                "verifyWithSQIsignI requires message, pubkey, and signature arguments",
            ));
        }
        let valid = args[0].len() <= Self::MAX_POST_QUANTUM_MESSAGE_BYTES
            && neo_cryptography::post_quantum::verify_sqisign_i(&args[0], &args[1], &args[2]);
        Ok(vec![u8::from(valid)])
    }

    fn verify_with_uov_is_pkc(&self, args: &[Vec<u8>]) -> Result<Vec<u8>> {
        if args.len() != 3 {
            return Err(Error::native_contract(
                "verifyWithUovIsPkc requires message, pubkey, and signature arguments",
            ));
        }
        let valid = args[0].len() <= Self::MAX_POST_QUANTUM_MESSAGE_BYTES
            && neo_cryptography::post_quantum::verify_uov_is_pkc(&args[0], &args[1], &args[2]);
        Ok(vec![u8::from(valid)])
    }

    /// Verify ECDSA signature with named curve/hash pair.
    fn verify_with_ecdsa(&self, engine: &ApplicationEngine, args: &[Vec<u8>]) -> Result<Vec<u8>> {
        if args.len() != 4 {
            return Err(Error::native_contract(
                "verifyWithECDsa requires message, public key, signature, and curveHash arguments"
                    .to_string(),
            ));
        }

        let message = &args[0];
        let public_key = &args[1];
        let signature = &args[2];
        let curve_arg = &args[3];

        let cockatrice_enabled = engine.is_hardfork_enabled(Hardfork::HfCockatrice);
        let gorgon_enabled = engine.is_hardfork_enabled(Hardfork::HfGorgon);
        // C# VerifyWithECDsa versions: V0 (pre-Cockatrice) and V1 (Cockatrice
        // ..Gorgon) degrade malformed input to `false`; V2 (Gorgon+) throws.
        let reject_with_false = cockatrice_enabled && !gorgon_enabled;
        // C# marshals `NamedCurveHash : byte` before entering VerifyWithECDsa,
        // throwing OverflowException outside V1's try/catch when out of 0..=255.
        let curve_byte = BigInt::from_signed_bytes_le(curve_arg)
            .to_u8()
            .ok_or_else(|| {
                Error::invalid_argument("Invalid curve hash for verifyWithECDsa".to_string())
            })?;
        let curve_hash = match NamedCurveHash::from_byte(curve_byte) {
            Some(value) => value,
            None if reject_with_false => return Ok(vec![0]),
            None => {
                return Err(Error::invalid_argument(
                    "Invalid curve hash for verifyWithECDsa".to_string(),
                ));
            }
        };

        if !cockatrice_enabled
            && !matches!(
                curve_hash,
                NamedCurveHash::Secp256k1SHA256 | NamedCurveHash::Secp256r1SHA256
            )
        {
            return Err(Error::invalid_argument(
                "Unsupported curve hash for legacy verifyWithECDsa".to_string(),
            ));
        }

        if signature.len() != 64 || public_key.is_empty() {
            // V2 (Gorgon+) throws on malformed signature/pubkey; V0/V1 return false.
            if gorgon_enabled {
                return Err(Error::invalid_argument(
                    "Invalid signature or public key for verifyWithECDsa".to_string(),
                ));
            }
            return Ok(vec![0]);
        }

        let curve = curve_hash.curve();
        if gorgon_enabled
            && neo_cryptography::ECPoint::from_bytes_with_curve(curve, public_key).is_err()
        {
            return Err(Error::invalid_argument(
                "Invalid public key for verifyWithECDsa".to_string(),
            ));
        }
        let hash_algorithm = if cockatrice_enabled {
            curve_hash.hash_algorithm()
        } else {
            HashAlgorithm::Sha256
        };

        let is_valid = Crypto::verify_signature_with_curve(
            message,
            signature,
            public_key,
            &curve,
            hash_algorithm,
        );

        Ok(vec![u8::from(is_valid)])
    }

    /// Verify Ed25519 signature (Echidna+).
    ///
    /// C# versions: V0 (Echidna..Gorgon) degrades malformed input to `false`;
    /// V1 (Gorgon+) throws on bad sizes.
    fn verify_with_ed25519(&self, engine: &ApplicationEngine, args: &[Vec<u8>]) -> Result<Vec<u8>> {
        if args.len() != 3 {
            return Err(Error::native_contract(
                "verifyWithEd25519 requires message, public key, and signature arguments"
                    .to_string(),
            ));
        }

        let message = &args[0];
        let public_key = &args[1];
        let signature = &args[2];
        let gorgon_enabled = engine.is_hardfork_enabled(Hardfork::HfGorgon);

        if signature.len() != 64 || public_key.len() != 32 {
            if gorgon_enabled {
                return Err(Error::invalid_argument(
                    "Invalid signature or public key for verifyWithEd25519".to_string(),
                ));
            }
            return Ok(vec![0]);
        }

        let sig_bytes: [u8; 64] = match signature.as_slice().try_into() {
            Ok(bytes) => bytes,
            Err(_) if gorgon_enabled => {
                return Err(Error::invalid_argument(
                    "Invalid signature for verifyWithEd25519".to_string(),
                ));
            }
            Err(_) => return Ok(vec![0]),
        };
        let pub_bytes: [u8; 32] = match public_key.as_slice().try_into() {
            Ok(bytes) => bytes,
            Err(_) if gorgon_enabled => {
                return Err(Error::invalid_argument(
                    "Invalid public key for verifyWithEd25519".to_string(),
                ));
            }
            Err(_) => return Ok(vec![0]),
        };

        let is_valid = match Ed25519Crypto::verify(message, &sig_bytes, &pub_bytes) {
            Ok(valid) => valid,
            Err(_) if gorgon_enabled => {
                return Err(Error::invalid_argument(
                    "Invalid public key for verifyWithEd25519".to_string(),
                ));
            }
            Err(_) => false,
        };
        Ok(vec![u8::from(is_valid)])
    }

    /// Recover a secp256k1 public key from a message hash and signature.
    ///
    /// C# v3.11.2 splits this into two `recoverSecp256K1` versions: the Huyao
    /// `RecoverSecp256K1V1` validates R/S before recovering, while the pre-Huyao
    /// `RecoverSecp256K1V0` keeps the legacy BouncyCastle behaviour that wraps
    /// out-of-range values. Both catch every failure and return null.
    fn recover_secp256k1(&self, engine: &ApplicationEngine, args: &[Vec<u8>]) -> Result<Vec<u8>> {
        if args.len() != 2 {
            return Err(Error::native_contract(
                "recoverSecp256K1 requires messageHash and signature arguments".to_string(),
            ));
        }

        let message_hash = &args[0];
        let signature = &args[1];

        let result = if engine.is_hardfork_enabled(Hardfork::HfHuyao) {
            neo_cryptography::Secp256k1Crypto::recover_public_key(message_hash, signature)
        } else {
            neo_cryptography::Secp256k1Crypto::recover_public_key_v0(message_hash, signature)
        };

        match result {
            Ok(public_key) => Ok(public_key),
            Err(_) => Ok(Vec::new()),
        }
    }
}

impl NativeContract for CryptoLib {
    impl_native_contract!(hash, "CryptoLib", methods);

    fn id(&self) -> i32 {
        self.id
    }

    fn try_invoke_stack_items(
        &self,
        engine: &mut ApplicationEngine,
        method: &str,
        args: &[neo_vm::StackItem],
        huyao_enabled: bool,
    ) -> Option<Result<neo_vm::StackItem>> {
        use neo_vm::StackItem;
        match method {
            "sha256" if args.len() == 1 => {
                let StackItem::ByteString(data) = &args[0] else {
                    return None;
                };
                Some(Ok(StackItem::from_byte_string(
                    Crypto::sha256(data).to_vec(),
                )))
            }
            "ripemd160" if args.len() == 1 => {
                let StackItem::ByteString(data) = &args[0] else {
                    return None;
                };
                Some(Ok(StackItem::from_byte_string(
                    Crypto::ripemd160(data).to_vec(),
                )))
            }
            "keccak256" if args.len() == 1 => {
                let StackItem::ByteString(data) = &args[0] else {
                    return None;
                };
                Some(Ok(StackItem::from_byte_string(
                    Crypto::keccak256(data).to_vec(),
                )))
            }
            "murmur32" if args.len() == 2 => {
                let (StackItem::ByteString(data), StackItem::Integer(seed_val)) =
                    (&args[0], &args[1])
                else {
                    return None;
                };
                let Some(seed) = seed_val.to_i64().and_then(|v| u32::try_from(v).ok()) else {
                    return Some(Err(Error::invalid_argument(
                        "Invalid murmur32 seed".to_string(),
                    )));
                };
                Some(Ok(StackItem::from_byte_string(
                    murmur32(data, seed).to_le_bytes().to_vec(),
                )))
            }
            "verifyWithECDsa" if args.len() == 4 => {
                let (
                    StackItem::ByteString(message),
                    StackItem::ByteString(public_key),
                    StackItem::ByteString(signature),
                    StackItem::Integer(curve_val),
                ) = (&args[0], &args[1], &args[2], &args[3])
                else {
                    return None;
                };
                Some((|| {
                    let cockatrice_enabled = engine.is_hardfork_enabled(Hardfork::HfCockatrice);
                    let gorgon_enabled = engine.is_hardfork_enabled(Hardfork::HfGorgon);
                    let reject_with_false = cockatrice_enabled && !gorgon_enabled;
                    let curve_byte = curve_val
                        .to_i64()
                        .and_then(|v| u8::try_from(v).ok())
                        .ok_or_else(|| {
                            Error::invalid_argument(
                                "Invalid curve hash for verifyWithECDsa".to_string(),
                            )
                        })?;
                    let curve_hash = match NamedCurveHash::from_byte(curve_byte) {
                        Some(value) => value,
                        None if reject_with_false => return Ok(StackItem::Boolean(false)),
                        None => {
                            return Err(Error::invalid_argument(
                                "Invalid curve hash for verifyWithECDsa".to_string(),
                            ));
                        }
                    };
                    if !cockatrice_enabled
                        && !matches!(
                            curve_hash,
                            NamedCurveHash::Secp256k1SHA256 | NamedCurveHash::Secp256r1SHA256
                        )
                    {
                        return Err(Error::invalid_argument(
                            "Unsupported curve hash for legacy verifyWithECDsa".to_string(),
                        ));
                    }
                    if signature.len() != 64 || public_key.is_empty() {
                        if gorgon_enabled {
                            return Err(Error::invalid_argument(
                                "Invalid signature or public key for verifyWithECDsa".to_string(),
                            ));
                        }
                        return Ok(StackItem::Boolean(false));
                    }
                    let curve = curve_hash.curve();
                    let hash_algorithm = if cockatrice_enabled {
                        curve_hash.hash_algorithm()
                    } else {
                        HashAlgorithm::Sha256
                    };
                    if curve == neo_cryptography::ECCurve::Secp256r1
                        && hash_algorithm == HashAlgorithm::Sha256
                    {
                        let uncompressed =
                            match neo_cryptography::Secp256r1Crypto::decompress_uncompressed(
                                public_key,
                            ) {
                                Ok(point) => point,
                                Err(_) if gorgon_enabled => {
                                    return Err(Error::invalid_argument(
                                        "Invalid public key for verifyWithECDsa".to_string(),
                                    ));
                                }
                                Err(_) => return Ok(StackItem::Boolean(false)),
                            };
                        let mut sig_arr = [0u8; 64];
                        sig_arr.copy_from_slice(signature);
                        let is_valid = neo_cryptography::Secp256r1Crypto::verify_uncompressed(
                            message,
                            &sig_arr,
                            &uncompressed,
                        )
                        .unwrap_or(false);
                        return Ok(StackItem::Boolean(is_valid));
                    }
                    if gorgon_enabled
                        && neo_cryptography::ECPoint::from_bytes_with_curve(curve, public_key)
                            .is_err()
                    {
                        return Err(Error::invalid_argument(
                            "Invalid public key for verifyWithECDsa".to_string(),
                        ));
                    }
                    let is_valid = Crypto::verify_signature_with_curve(
                        message,
                        signature,
                        public_key,
                        &curve,
                        hash_algorithm,
                    );
                    Ok(StackItem::Boolean(is_valid))
                })())
            }
            "verifyWithEd25519" if args.len() == 3 => {
                let (
                    StackItem::ByteString(message),
                    StackItem::ByteString(public_key),
                    StackItem::ByteString(signature),
                ) = (&args[0], &args[1], &args[2])
                else {
                    return None;
                };
                Some((|| {
                    let gorgon_enabled = engine.is_hardfork_enabled(Hardfork::HfGorgon);
                    let Ok(sig_bytes): std::result::Result<[u8; 64], _> =
                        signature.as_slice().try_into()
                    else {
                        if gorgon_enabled {
                            return Err(Error::invalid_argument(
                                "Invalid signature or public key for verifyWithEd25519".to_string(),
                            ));
                        }
                        return Ok(StackItem::Boolean(false));
                    };
                    let Ok(pub_bytes): std::result::Result<[u8; 32], _> =
                        public_key.as_slice().try_into()
                    else {
                        if gorgon_enabled {
                            return Err(Error::invalid_argument(
                                "Invalid signature or public key for verifyWithEd25519".to_string(),
                            ));
                        }
                        return Ok(StackItem::Boolean(false));
                    };
                    let is_valid = match Ed25519Crypto::verify(message, &sig_bytes, &pub_bytes) {
                        Ok(valid) => valid,
                        Err(_) if gorgon_enabled => {
                            return Err(Error::invalid_argument(
                                "Invalid public key for verifyWithEd25519".to_string(),
                            ));
                        }
                        Err(_) => false,
                    };
                    Ok(StackItem::Boolean(is_valid))
                })())
            }
            "recoverSecp256K1" if args.len() == 2 => {
                let (StackItem::ByteString(message_hash), StackItem::ByteString(signature)) =
                    (&args[0], &args[1])
                else {
                    return None;
                };
                let result = if huyao_enabled {
                    neo_cryptography::Secp256k1Crypto::recover_public_key(message_hash, signature)
                } else {
                    neo_cryptography::Secp256k1Crypto::recover_public_key_v0(
                        message_hash,
                        signature,
                    )
                };
                Some(Ok(match result {
                    Ok(public_key) => StackItem::from_byte_string(public_key),
                    Err(_) => StackItem::Null,
                }))
            }
            "verifyWithFalconPadded1024" if args.len() == 3 => {
                let (
                    StackItem::ByteString(message),
                    StackItem::ByteString(pubkey),
                    StackItem::ByteString(signature),
                ) = (&args[0], &args[1], &args[2])
                else {
                    return None;
                };
                let valid = message.len() <= Self::MAX_POST_QUANTUM_MESSAGE_BYTES
                    && neo_cryptography::post_quantum::verify_falcon_padded_1024(
                        message, pubkey, signature,
                    );
                Some(Ok(StackItem::Boolean(valid)))
            }
            "verifyWithSQIsignI" if args.len() == 3 => {
                let (
                    StackItem::ByteString(message),
                    StackItem::ByteString(pubkey),
                    StackItem::ByteString(signature),
                ) = (&args[0], &args[1], &args[2])
                else {
                    return None;
                };
                let valid = message.len() <= Self::MAX_POST_QUANTUM_MESSAGE_BYTES
                    && neo_cryptography::post_quantum::verify_sqisign_i(message, pubkey, signature);
                Some(Ok(StackItem::Boolean(valid)))
            }
            "verifyWithUovIsPkc" if args.len() == 3 => {
                let (
                    StackItem::ByteString(message),
                    StackItem::ByteString(pubkey),
                    StackItem::ByteString(signature),
                ) = (&args[0], &args[1], &args[2])
                else {
                    return None;
                };
                let valid = message.len() <= Self::MAX_POST_QUANTUM_MESSAGE_BYTES
                    && neo_cryptography::post_quantum::verify_uov_is_pkc(
                        message, pubkey, signature,
                    );
                Some(Ok(StackItem::Boolean(valid)))
            }
            "bls12381Add"
            | "bls12381Equal"
            | "bls12381Mul"
            | "bls12381Pairing"
            | "bls12381Serialize"
            | "bls12381Deserialize" => self.try_invoke_bls12381_stack_items(engine, method, args),
            _ => None,
        }
    }
}

neo_storage::impl_default_via_new!(CryptoLib);

#[cfg(test)]
mod tests {
    use super::*;
    use neo_primitives::TriggerType;
    use neo_protocol::{Hardfork, ProtocolSettings};
    use neo_storage::persistence::PersistenceDataCache;
    use neo_storage::{StorageItem, StorageKey};
    use num_bigint::BigInt;
    use std::collections::BTreeSet;
    use std::sync::Arc;

    fn new_engine() -> ApplicationEngine {
        ApplicationEngine::new(
            TriggerType::Application,
            None,
            Arc::new(PersistenceDataCache::new(false)),
            None,
            ProtocolSettings::default(),
            400_000_000,
            None,
            crate::native::composition::default_native_services(),
        )
        .expect("engine")
    }

    #[test]
    fn sha256_returns_32_byte_digest() {
        let lib = CryptoLib::new();
        let data = b"hello world".to_vec();
        let result = lib.sha256(&[data]).unwrap();
        assert_eq!(result.len(), 32);
    }

    #[test]
    fn ripemd160_returns_20_byte_digest() {
        let lib = CryptoLib::new();
        let data = b"hello world".to_vec();
        let result = lib.ripemd160(&[data]).unwrap();
        assert_eq!(result.len(), 20);
    }

    #[test]
    fn dispatch_method_routes_crypto_methods_and_unknowns() {
        let lib = CryptoLib::new();
        let mut engine = new_engine();
        let data = b"hello world".to_vec();

        assert_eq!(
            lib.dispatch_method(&mut engine, "sha256", std::slice::from_ref(&data))
                .expect("dispatch sha256"),
            lib.sha256(&[data]).expect("direct sha256")
        );

        let err = lib
            .dispatch_method(&mut engine, "missing", &[])
            .expect_err("unknown method");
        assert!(
            err.to_string()
                .contains("Unknown CryptoLib method: missing"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn dispatch_method_covers_declared_metadata_names() {
        let lib = CryptoLib::new();
        let mut engine = new_engine();
        let mut names = BTreeSet::new();

        for method in lib.methods() {
            if !names.insert(method.name.clone()) {
                continue;
            }

            if let Err(err) = lib.dispatch_method(&mut engine, &method.name, &[]) {
                assert!(
                    !err.to_string().contains("Unknown CryptoLib method"),
                    "declared method {} did not dispatch: {err}",
                    method.name
                );
            }
        }
    }

    fn engine_with_hardforks_and_snapshot(
        hardforks: &[Hardfork],
        snapshot: Arc<PersistenceDataCache>,
    ) -> ApplicationEngine {
        let mut settings = ProtocolSettings::default();
        let mut heights = std::collections::HashMap::new();
        for &hardfork in hardforks {
            heights.insert(hardfork, 0);
        }
        settings.hardforks = heights;
        ApplicationEngine::new(
            TriggerType::Application,
            None,
            snapshot,
            None,
            settings,
            400_000_000,
            None,
            crate::native::composition::default_native_services(),
        )
        .expect("engine")
    }

    fn engine_with_hardforks(hardforks: &[Hardfork]) -> ApplicationEngine {
        engine_with_hardforks_and_snapshot(hardforks, Arc::new(PersistenceDataCache::new(false)))
    }

    /// Writes an on-chain Policy hardfork activation record.
    ///
    /// Iara and later hardforks are not configuration-managed: the engine
    /// reads their activation height from the Policy contract's prefix-25
    /// storage (`PolicyContract::hardfork_key`: suffix `[prefix, name]`,
    /// value = little-endian activation height), so settings entries alone
    /// never enable them.
    fn write_policy_hardfork_height(snapshot: &PersistenceDataCache, name: &str, height: u32) {
        let policy = crate::native::policy_contract::PolicyContract::new();
        let mut suffix = vec![25u8]; // PolicyContract::PREFIX_HARDFORK
        suffix.extend_from_slice(name.as_bytes());
        snapshot.add(
            StorageKey::new(policy.id(), suffix),
            StorageItem::from_bytes(BigInt::from(height).to_signed_bytes_le()),
        );
    }

    #[test]
    fn bls12381_deserialize_g2_identity_requires_iara() {
        let lib = CryptoLib::new();
        let g2_identity: Vec<u8> = std::iter::once(0xc0)
            .chain(std::iter::repeat_n(0, 95))
            .collect();

        // C# v3.11.2: `G2Affine.FromCompressed` faults on the canonical
        // compressed identity before Iara — decompression computes
        // `y = sqrt(4(1+i))`, which does not exist in Fp2.
        let err = lib
            .bls12381_deserialize(
                &engine_with_hardforks(&[]),
                std::slice::from_ref(&g2_identity),
            )
            .expect_err("pre-Iara G2 identity must fault");
        assert!(
            err.to_string().contains("Invalid G2 point"),
            "unexpected error: {err}"
        );

        // From Iara the identity is accepted; the interop payload keeps the
        // original compressed bytes behind the group tag. Iara activation is
        // read from the on-chain Policy table, not from settings.
        let snapshot = Arc::new(PersistenceDataCache::new(false));
        write_policy_hardfork_height(&snapshot, "Iara", 0);
        let result = lib
            .bls12381_deserialize(
                &engine_with_hardforks_and_snapshot(&[], snapshot),
                std::slice::from_ref(&g2_identity),
            )
            .expect("Iara accepts the canonical G2 identity");
        assert_eq!(result.len(), 1 + 96);
        assert_eq!(&result[1..], &g2_identity[..]);

        // The G1 identity has no Iara dependency: sqrt(4) exists in Fp, so
        // `G1Affine.FromCompressed` accepts it in every hardfork.
        let g1_identity: Vec<u8> = std::iter::once(0xc0)
            .chain(std::iter::repeat_n(0, 47))
            .collect();
        let result = lib
            .bls12381_deserialize(
                &engine_with_hardforks(&[]),
                std::slice::from_ref(&g1_identity),
            )
            .expect("G1 identity is valid in every hardfork");
        assert_eq!(result.len(), 1 + 48);
        assert_eq!(&result[1..], &g1_identity[..]);
    }

    #[test]
    fn verify_with_ecdsa_rejects_invalid_pubkey_point_in_gorgon() {
        let lib = CryptoLib::new();
        let mut off_curve = vec![0xff; 33];
        off_curve[0] = 0x02;
        let sig = vec![0x01; 64];
        let curve = vec![NamedCurveHash::Secp256r1SHA256 as u8];

        let pre_gorgon = lib
            .verify_with_ecdsa(
                &engine_with_hardforks(&[Hardfork::HfCockatrice]),
                &[
                    b"msg".to_vec(),
                    off_curve.clone(),
                    sig.clone(),
                    curve.clone(),
                ],
            )
            .expect("pre-Gorgon returns false for off-curve key");
        assert_eq!(pre_gorgon, vec![0]);

        let err = lib
            .verify_with_ecdsa(
                &engine_with_hardforks(&[Hardfork::HfCockatrice, Hardfork::HfGorgon]),
                &[b"msg".to_vec(), off_curve, sig, curve],
            )
            .expect_err("Gorgon+ must fault on invalid pubkey encoding");
        assert!(err.to_string().contains("Invalid public key"));
    }

    #[test]
    fn verify_with_ecdsa_faults_on_out_of_u8_curve_hash_in_cockatrice() {
        let lib = CryptoLib::new();
        let cockatrice_only = engine_with_hardforks(&[Hardfork::HfCockatrice]);
        let pk = vec![0x02; 33];
        let sig = vec![0x01; 64];

        for out_of_range in [
            BigInt::from(256).to_signed_bytes_le(),
            BigInt::from(-1).to_signed_bytes_le(),
        ] {
            assert!(
                lib.verify_with_ecdsa(
                    &cockatrice_only,
                    &[b"msg".to_vec(), pk.clone(), sig.clone(), out_of_range],
                )
                .is_err(),
                "curveHash outside u8 must fault during parameter marshaling"
            );
        }

        // Unknown in-range byte (e.g. 1) still returns false in Cockatrice..Gorgon.
        let unknown_in_range = lib
            .verify_with_ecdsa(&cockatrice_only, &[b"msg".to_vec(), pk, sig, vec![1]])
            .expect("unknown enum byte degrades to false under V1");
        assert_eq!(unknown_in_range, vec![0]);
    }

    #[test]
    fn verify_with_ed25519_matches_csharp_v0_and_v1_semantics() {
        let lib = CryptoLib::new();
        let echidna_only = engine_with_hardforks(&[Hardfork::HfEchidna]);
        let gorgon = engine_with_hardforks(&[Hardfork::HfEchidna, Hardfork::HfGorgon]);

        // Small-order R (C# ed25519-speccheck #2) succeeds under both V0 and V1.
        let msg = neo_cryptography::Hex::decode(
            "aebf3f2601a0c8c5d39cc7d8911642f740b78168218da8471772b35f9d35b9ab",
        )
        .unwrap();
        let pk = neo_cryptography::Hex::decode(
            "f7badec5b8abeaf699583992219b7b223f1df3fbbea919844e3f7c554a43dd43",
        )
        .unwrap();
        let sig = neo_cryptography::Hex::decode(
            "c7176a703d4dd84fba3c0b760d10670f2a2053fa2c39ccc64ec7fd7792ac03fa\
             8c4bd45aecaca5b24fb97bc10ac27ac8751a7dfe1baff8b953ec9f5833ca260e",
        )
        .unwrap();
        assert_eq!(
            lib.verify_with_ed25519(&echidna_only, &[msg.clone(), pk.clone(), sig.clone()])
                .unwrap(),
            vec![1]
        );
        assert_eq!(
            lib.verify_with_ed25519(&gorgon, &[msg, pk, sig]).unwrap(),
            vec![1]
        );

        // Small-order public key: V0 returns false, V1 faults.
        let small_pk = neo_cryptography::Hex::decode(
            "d65a980182b10ab7d54bfed3c964073a0ee172f3daa62325af021a68f707511a",
        )
        .unwrap();
        assert_eq!(
            lib.verify_with_ed25519(
                &echidna_only,
                &[b"msg".to_vec(), small_pk.clone(), vec![0u8; 64]],
            )
            .unwrap(),
            vec![0]
        );
        assert!(
            lib.verify_with_ed25519(&gorgon, &[b"msg".to_vec(), small_pk, vec![0u8; 64]])
                .is_err()
        );
    }
}
