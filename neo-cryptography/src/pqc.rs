//! Post-quantum cryptography primitives (NIST FIPS 203 `ML-KEM-768` & FIPS 204 `ML-DSA-65`).
//!
//! Used exclusively on `neo-rs` autonomous control-plane and opt-in privacy
//! surfaces (TEE encrypted mempool intake, NCSP manifest/catalog signatures,
//! control-plane authorization envelopes). Legacy Neo N3 consensus primitives
//! (`secp256r1`, `secp256k1`, `Ed25519`, `BLS12-381`) remain untouched until a
//! Neo mainnet PQC hardfork activates.
//!
//! Backed by pure-Rust, zero-`unsafe`, `no_std`-capable RustCrypto crates
//! (`ml-kem` & `ml-dsa`, `MIT OR Apache-2.0`).

use crate::error::{CryptoError, CryptoResult};
use core::fmt;
use ml_dsa::{
    Generate as _, KeyExport as _, Keypair as _, MlDsa65, Signature as MlDsaSig, Signer as _,
    SigningKey as MlDsaSk, Verifier as _, VerifyingKey as MlDsaVk,
};
use ml_kem::kem::{Decapsulate as _, Encapsulate as _};
use ml_kem::{DecapsulationKey, EncapsulationKey, MlKem768, TryKeyInit as _};
use zeroize::Zeroizing;

/// NIST FIPS 203 `ML-KEM-768` encapsulation (public) key size in bytes.
pub const ML_KEM_768_PUBLIC_KEY_LEN: usize = 1184;
/// NIST FIPS 203 `ML-KEM-768` encapsulated ciphertext size in bytes.
pub const ML_KEM_768_CIPHERTEXT_LEN: usize = 1088;
/// NIST FIPS 203 `ML-KEM-768` private seed size in bytes.
pub const ML_KEM_768_SEED_LEN: usize = 64;
/// NIST FIPS 203 `ML-KEM-768` shared secret size in bytes.
pub const ML_KEM_768_SHARED_SECRET_LEN: usize = 32;

/// NIST FIPS 204 `ML-DSA-65` verifying (public) key size in bytes.
pub const ML_DSA_65_PUBLIC_KEY_LEN: usize = 1952;
/// NIST FIPS 204 `ML-DSA-65` signature size in bytes.
pub const ML_DSA_65_SIGNATURE_LEN: usize = 3309;
/// NIST FIPS 204 `ML-DSA-65` private seed size in bytes.
pub const ML_DSA_65_SEED_LEN: usize = 32;

/// Post-quantum `ML-KEM-768` (FIPS 203) keypair caching the expanded decapsulation key.
#[derive(Clone)]
pub struct MlKem768KeyPair {
    seed: Zeroizing<[u8; ML_KEM_768_SEED_LEN]>,
    decapsulation_key: Box<DecapsulationKey<MlKem768>>,
    public_key: Box<[u8; ML_KEM_768_PUBLIC_KEY_LEN]>,
}

impl fmt::Debug for MlKem768KeyPair {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("MlKem768KeyPair")
            .field("public_key_len", &ML_KEM_768_PUBLIC_KEY_LEN)
            .field("seed", &"[REDACTED]")
            .finish()
    }
}

impl MlKem768KeyPair {
    fn from_parts(
        seed: Zeroizing<[u8; ML_KEM_768_SEED_LEN]>,
        dk: DecapsulationKey<MlKem768>,
    ) -> CryptoResult<Self> {
        let ek_bytes = dk.encapsulation_key().to_bytes();
        let mut public_key = Box::new([0u8; ML_KEM_768_PUBLIC_KEY_LEN]);
        if ek_bytes.len() != ML_KEM_768_PUBLIC_KEY_LEN {
            return Err(CryptoError::invalid_key(
                "unexpected ML-KEM-768 encapsulation key length",
            ));
        }
        public_key.copy_from_slice(ek_bytes.as_slice());
        Ok(Self {
            seed,
            decapsulation_key: Box::new(dk),
            public_key,
        })
    }

    /// Generates a fresh random `ML-KEM-768` keypair using OS entropy.
    pub fn generate() -> CryptoResult<Self> {
        let dk: DecapsulationKey<MlKem768> = ml_kem::Generate::generate();
        let seed_arr = Zeroizing::new(
            dk.to_seed()
                .ok_or_else(|| CryptoError::invalid_key("ML-KEM-768 key missing seed"))?,
        );
        let mut seed = Zeroizing::new([0u8; ML_KEM_768_SEED_LEN]);
        seed.copy_from_slice(seed_arr.as_slice());
        Self::from_parts(seed, dk)
    }

    /// Deterministically reconstructs an `ML-KEM-768` keypair from its 64-byte seed.
    pub fn from_seed(seed: [u8; ML_KEM_768_SEED_LEN]) -> CryptoResult<Self> {
        let seed = Zeroizing::new(seed);
        let seed_obj = Zeroizing::new(ml_kem::Seed::from(*seed));
        let dk = DecapsulationKey::<MlKem768>::from_seed(*seed_obj);
        Self::from_parts(seed, dk)
    }

    /// Returns the 64-byte private seed (caller must keep secret or seal inside TEE).
    pub fn seed(&self) -> Zeroizing<[u8; ML_KEM_768_SEED_LEN]> {
        self.seed.clone()
    }

    /// Returns the 1,184-byte `ML-KEM-768` encapsulation (public) key.
    pub fn public_key(&self) -> &[u8; ML_KEM_768_PUBLIC_KEY_LEN] {
        &self.public_key
    }

    /// Decapsulates a 1,088-byte `ML-KEM-768` ciphertext into a 32-byte shared secret.
    pub fn decapsulate(
        &self,
        ciphertext: &[u8; ML_KEM_768_CIPHERTEXT_LEN],
    ) -> CryptoResult<Zeroizing<[u8; ML_KEM_768_SHARED_SECRET_LEN]>> {
        let ct = ml_kem::Ciphertext::<MlKem768>::try_from(ciphertext.as_slice())
            .map_err(|_| CryptoError::invalid_argument("invalid ML-KEM-768 ciphertext length"))?;
        let ss = self.decapsulation_key.decapsulate(&ct);
        let mut out = Zeroizing::new([0u8; ML_KEM_768_SHARED_SECRET_LEN]);
        out.copy_from_slice(ss.as_slice());
        Ok(out)
    }
}

/// Encapsulates a fresh 32-byte shared secret to a recipient's 1,184-byte `ML-KEM-768` public key.
pub fn ml_kem_768_encapsulate(
    public_key: &[u8; ML_KEM_768_PUBLIC_KEY_LEN],
) -> CryptoResult<(
    Box<[u8; ML_KEM_768_CIPHERTEXT_LEN]>,
    Zeroizing<[u8; ML_KEM_768_SHARED_SECRET_LEN]>,
)> {
    let ek = EncapsulationKey::<MlKem768>::new_from_slice(public_key)
        .map_err(|_| CryptoError::invalid_key("invalid ML-KEM-768 encapsulation key"))?;
    let (ct, ss) = ek.encapsulate();
    if ct.len() != ML_KEM_768_CIPHERTEXT_LEN || ss.len() != ML_KEM_768_SHARED_SECRET_LEN {
        return Err(CryptoError::invalid_argument(
            "unexpected ML-KEM-768 encapsulation output length",
        ));
    }
    let mut ct_out = Box::new([0u8; ML_KEM_768_CIPHERTEXT_LEN]);
    ct_out.copy_from_slice(ct.as_slice());
    let mut ss_out = Zeroizing::new([0u8; ML_KEM_768_SHARED_SECRET_LEN]);
    ss_out.copy_from_slice(ss.as_slice());
    Ok((ct_out, ss_out))
}

/// Post-quantum `ML-DSA-65` (FIPS 204) signing keypair caching the expanded signing key.
#[derive(Clone)]
pub struct MlDsa65KeyPair {
    seed: Zeroizing<[u8; ML_DSA_65_SEED_LEN]>,
    signing_key: Box<MlDsaSk<MlDsa65>>,
    public_key: Box<[u8; ML_DSA_65_PUBLIC_KEY_LEN]>,
}

impl fmt::Debug for MlDsa65KeyPair {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("MlDsa65KeyPair")
            .field("public_key_len", &ML_DSA_65_PUBLIC_KEY_LEN)
            .field("seed", &"[REDACTED]")
            .finish()
    }
}

impl MlDsa65KeyPair {
    fn from_parts(
        seed: Zeroizing<[u8; ML_DSA_65_SEED_LEN]>,
        sk: MlDsaSk<MlDsa65>,
    ) -> CryptoResult<Self> {
        let vk_bytes = sk.verifying_key().to_bytes();
        if vk_bytes.len() != ML_DSA_65_PUBLIC_KEY_LEN {
            return Err(CryptoError::invalid_key(
                "unexpected ML-DSA-65 verifying key length",
            ));
        }
        let mut public_key = Box::new([0u8; ML_DSA_65_PUBLIC_KEY_LEN]);
        public_key.copy_from_slice(vk_bytes.as_slice());
        Ok(Self {
            seed,
            signing_key: Box::new(sk),
            public_key,
        })
    }

    /// Generates a fresh random `ML-DSA-65` signing keypair using OS entropy.
    pub fn generate() -> CryptoResult<Self> {
        let sk = MlDsaSk::<MlDsa65>::generate();
        let seed_bytes = Zeroizing::new(sk.to_seed());
        let mut seed = Zeroizing::new([0u8; ML_DSA_65_SEED_LEN]);
        seed.copy_from_slice(seed_bytes.as_slice());
        Self::from_parts(seed, sk)
    }

    /// Deterministically reconstructs an `ML-DSA-65` signing keypair from its 32-byte seed.
    pub fn from_seed(seed: [u8; ML_DSA_65_SEED_LEN]) -> CryptoResult<Self> {
        let seed = Zeroizing::new(seed);
        let seed_obj = Zeroizing::new(ml_dsa::Seed::from(*seed));
        let sk = MlDsaSk::<MlDsa65>::from_seed(&seed_obj);
        Self::from_parts(seed, sk)
    }

    /// Returns the 1,952-byte `ML-DSA-65` verifying (public) key.
    pub fn public_key(&self) -> &[u8; ML_DSA_65_PUBLIC_KEY_LEN] {
        &self.public_key
    }

    /// Returns the 32-byte signing seed. Callers must treat the seed as secret.
    pub fn seed(&self) -> Zeroizing<[u8; ML_DSA_65_SEED_LEN]> {
        self.seed.clone()
    }

    /// Signs `message` with `ML-DSA-65`, producing a 3,309-byte signature.
    pub fn sign(&self, message: &[u8]) -> CryptoResult<Box<[u8; ML_DSA_65_SIGNATURE_LEN]>> {
        let sig = self.signing_key.sign(message);
        let sig_bytes = sig.encode();
        if sig_bytes.len() != ML_DSA_65_SIGNATURE_LEN {
            return Err(CryptoError::invalid_argument(
                "unexpected ML-DSA-65 signature length",
            ));
        }
        let mut out = Box::new([0u8; ML_DSA_65_SIGNATURE_LEN]);
        out.copy_from_slice(sig_bytes.as_slice());
        Ok(out)
    }
}

/// Verifies an `ML-DSA-65` signature over `message` against a 1,952-byte public key.
pub fn ml_dsa_65_verify(
    public_key: &[u8; ML_DSA_65_PUBLIC_KEY_LEN],
    message: &[u8],
    signature: &[u8; ML_DSA_65_SIGNATURE_LEN],
) -> CryptoResult<()> {
    let vk_enc = ml_dsa::EncodedVerifyingKey::<MlDsa65>::try_from(public_key.as_slice())
        .map_err(|_| CryptoError::invalid_key("invalid ML-DSA-65 verifying key length"))?;
    let vk = MlDsaVk::<MlDsa65>::decode(&vk_enc);
    let sig_enc = ml_dsa::EncodedSignature::<MlDsa65>::try_from(signature.as_slice())
        .map_err(|_| CryptoError::invalid_argument("invalid ML-DSA-65 signature length"))?;
    let sig = MlDsaSig::<MlDsa65>::decode(&sig_enc)
        .ok_or_else(|| CryptoError::invalid_signature("malformed ML-DSA-65 signature"))?;
    vk.verify(message, &sig)
        .map_err(|_| CryptoError::invalid_signature("ML-DSA-65 signature verification failed"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ml_kem_768_round_trip_and_tamper_rejection() {
        let kp = MlKem768KeyPair::generate().expect("keygen");
        let pk = kp.public_key();
        assert_eq!(pk.len(), 1184);

        let (ct, ss_send) = ml_kem_768_encapsulate(pk).expect("encapsulate");
        assert_eq!(ct.len(), 1088);
        let ss_recv = kp.decapsulate(&ct).expect("decapsulate");
        assert_eq!(ss_send.as_slice(), ss_recv.as_slice());

        // Wrong keypair yields a different implicit-rejection shared secret (IND-CCA2).
        let other = MlKem768KeyPair::generate().expect("other keygen");
        let ss_other = other.decapsulate(&ct).expect("implicit reject");
        assert_ne!(ss_send.as_slice(), ss_other.as_slice());

        // Tampered ciphertext yields a different shared secret.
        let mut bad_ct = ct.clone();
        bad_ct[0] ^= 0x01;
        let ss_bad = kp.decapsulate(&bad_ct).expect("bad ct implicit reject");
        assert_ne!(ss_send.as_slice(), ss_bad.as_slice());

        // Debug must redact seed.
        let dbg = format!("{kp:?}");
        assert!(dbg.contains("[REDACTED]"));
    }

    #[test]
    fn ml_dsa_65_sign_verify_and_tamper_rejection() {
        let kp = MlDsa65KeyPair::generate().expect("keygen");
        let pk = kp.public_key();
        assert_eq!(pk.len(), 1952);

        let msg = b"neo-rs post-quantum NCSP manifest v1";
        let sig = kp.sign(msg).expect("sign");
        assert_eq!(sig.len(), 3309);
        assert!(ml_dsa_65_verify(pk, msg, &sig).is_ok());

        // Tampered message fails.
        assert!(ml_dsa_65_verify(pk, b"tampered message", &sig).is_err());

        // Tampered signature fails.
        let mut bad_sig = sig.clone();
        bad_sig[10] ^= 0x80;
        assert!(ml_dsa_65_verify(pk, msg, &bad_sig).is_err());

        // Wrong verifying key fails.
        let other = MlDsa65KeyPair::generate().expect("other keygen");
        assert!(ml_dsa_65_verify(other.public_key(), msg, &sig).is_err());

        let dbg = format!("{kp:?}");
        assert!(dbg.contains("[REDACTED]"));
    }
}
