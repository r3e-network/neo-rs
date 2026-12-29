//! BIP-32 helper primitives shared by wallet implementations.

use crate::{CryptoError, CryptoResult, ECCurve};
use hmac::{Hmac, Mac};
#[cfg(feature = "extra-curves")]
use k256::{Scalar as K256Scalar, U256 as K256U256};
use p256::{
    Scalar as P256Scalar, U256 as P256U256,
    elliptic_curve::{Field as _, PrimeField as _, ops::Reduce},
};
use sha2::{Sha256, Sha512};
use zeroize::Zeroizing;

type HmacSha256 = Hmac<Sha256>;
type HmacSha512 = Hmac<Sha512>;

/// Computes HMAC-SHA256 over `data` using `key` (RFC 2104).
///
/// # Errors
/// Returns an error if the HMAC key is rejected by the underlying implementation.
pub fn hmac_sha256(key: &[u8], data: &[u8]) -> CryptoResult<[u8; 32]> {
    let mut mac = HmacSha256::new_from_slice(key)
        .map_err(|_| CryptoError::invalid_argument("Invalid HMAC key length"))?;
    mac.update(data);
    let result = mac.finalize().into_bytes();
    let mut out = [0u8; 32];
    out.copy_from_slice(&result);
    Ok(out)
}

/// Low-level BIP-32 cryptographic helpers.
///
/// This type intentionally does not parse derivation paths or own wallet state. It only exposes
/// primitives that depend on hashing and curve internals, keeping wallet orchestration outside the
/// crypto crate.
#[derive(Debug, Clone, Copy)]
pub struct Bip32Crypto;

impl Bip32Crypto {
    /// Computes HMAC-SHA512 for BIP-32 key material.
    ///
    /// # Errors
    /// Returns an error if the HMAC key is rejected by the underlying implementation.
    pub fn hmac_sha512(key: &[u8], data: &[u8]) -> CryptoResult<Zeroizing<[u8; 64]>> {
        let mut mac = HmacSha512::new_from_slice(key)
            .map_err(|_| CryptoError::invalid_argument("Invalid HMAC key length"))?;
        mac.update(data);
        let result = mac.finalize().into_bytes();
        let mut out = Zeroizing::new([0u8; 64]);
        out.copy_from_slice(&result);
        Ok(out)
    }

    /// Adds a BIP-32 child derivation factor to a parent private key modulo the curve order
    /// in constant time without heap-allocated big integers.
    ///
    /// # Errors
    /// Returns an error if `left_factor` is outside the curve order, if the derived key is zero,
    /// or if `curve` is not supported for BIP-32.
    pub fn add_private_keys_mod_order(
        left_factor: &[u8; 32],
        parent_private_key: &[u8; 32],
        curve: ECCurve,
    ) -> CryptoResult<Zeroizing<[u8; 32]>> {
        match curve {
            ECCurve::Secp256r1 => add_mod_order_p256(left_factor, parent_private_key),
            #[cfg(feature = "extra-curves")]
            ECCurve::Secp256k1 => add_mod_order_k256(left_factor, parent_private_key),
            #[cfg(not(feature = "extra-curves"))]
            ECCurve::Secp256k1 => Err(CryptoError::invalid_argument(
                "secp256k1 support requires extra-curves feature",
            )),
            ECCurve::Ed25519 => Err(CryptoError::invalid_argument(
                "Ed25519 is not supported for BIP32",
            )),
        }
    }
}

fn add_mod_order_p256(
    left_factor: &[u8; 32],
    parent: &[u8; 32],
) -> CryptoResult<Zeroizing<[u8; 32]>> {
    let a = Zeroizing::new(
        Option::<P256Scalar>::from(P256Scalar::from_repr((*left_factor).into())).ok_or_else(
            || CryptoError::invalid_argument("Derived child private key is invalid."),
        )?,
    );
    let b = Zeroizing::new(<P256Scalar as Reduce<P256U256>>::reduce(
        &P256U256::from_be_slice(parent),
    ));
    let sum = Zeroizing::new(*a + *b);
    if bool::from(sum.is_zero()) {
        return Err(CryptoError::invalid_argument(
            "Derived child private key is invalid.",
        ));
    }
    let repr = Zeroizing::new(sum.to_repr());
    let mut out = Zeroizing::new([0u8; 32]);
    out.copy_from_slice(repr.as_slice());
    Ok(out)
}

#[cfg(feature = "extra-curves")]
fn add_mod_order_k256(
    left_factor: &[u8; 32],
    parent: &[u8; 32],
) -> CryptoResult<Zeroizing<[u8; 32]>> {
    let a = Zeroizing::new(
        Option::<K256Scalar>::from(K256Scalar::from_repr((*left_factor).into())).ok_or_else(
            || CryptoError::invalid_argument("Derived child private key is invalid."),
        )?,
    );
    let b = Zeroizing::new(<K256Scalar as Reduce<K256U256>>::reduce(
        &K256U256::from_be_slice(parent),
    ));
    let sum = Zeroizing::new(*a + *b);
    if bool::from(sum.is_zero()) {
        return Err(CryptoError::invalid_argument(
            "Derived child private key is invalid.",
        ));
    }
    let repr = Zeroizing::new(sum.to_repr());
    let mut out = Zeroizing::new([0u8; 32]);
    out.copy_from_slice(repr.as_slice());
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::Bip32Crypto;
    use crate::{CryptoError, ECCurve};

    #[test]
    fn hmac_sha512_matches_bip32_master_seed_vector() {
        let seed = hex::decode("000102030405060708090a0b0c0d0e0f").expect("seed");
        let output = Bip32Crypto::hmac_sha512(b"Bitcoin seed", &seed).expect("hmac");

        assert_eq!(
            hex::encode(*output),
            concat!(
                "e8f32e723decf4051aefac8e2c93c9c5b214313817cdb01a1494b917c8436b35",
                "873dff81c02f525623fd1fe5167eac3a55a049de3d314bb42ee227ffed37d508"
            )
        );
    }

    #[test]
    fn add_private_keys_mod_order_adds_small_scalars() {
        let mut left_factor = [0u8; 32];
        left_factor[31] = 1;
        let mut parent = [0u8; 32];
        parent[31] = 2;

        let child =
            Bip32Crypto::add_private_keys_mod_order(&left_factor, &parent, ECCurve::Secp256r1)
                .expect("secp256r1 child");
        assert_eq!(child[31], 3);

        #[cfg(feature = "extra-curves")]
        {
            let child =
                Bip32Crypto::add_private_keys_mod_order(&left_factor, &parent, ECCurve::Secp256k1)
                    .expect("secp256k1 child");
            assert_eq!(child[31], 3);
        }
    }

    #[test]
    fn add_private_keys_mod_order_rejects_invalid_inputs() {
        let left_factor = [0xffu8; 32];
        let parent = [1u8; 32];

        assert!(matches!(
            Bip32Crypto::add_private_keys_mod_order(&left_factor, &parent, ECCurve::Secp256r1),
            Err(CryptoError::InvalidArgument { .. })
        ));

        assert!(matches!(
            Bip32Crypto::add_private_keys_mod_order(&[1u8; 32], &parent, ECCurve::Ed25519),
            Err(CryptoError::InvalidArgument { .. })
        ));
    }
}
