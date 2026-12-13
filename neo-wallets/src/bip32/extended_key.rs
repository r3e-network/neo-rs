//! BIP-32 extended key derivation.
//!
//! Faithful port of `neo-core`'s `wallets::bip32::extended_key`, re-based onto
//! the standalone `neo-cryptography` dependency cone (`Bip32Crypto`, `ECC`, `ECCurve`,
//! `ECPoint`, `CryptoError`). Derivation behaviour is unchanged.

// Zeroize derive macro generates code that triggers false-positive unused_assignments
#![allow(unused_assignments)]

use super::key_path::KeyPath;
use neo_cryptography::{Bip32Crypto, CryptoError, ECC, ECCurve, ECPoint};
use zeroize::{Zeroize, Zeroizing};

/// A BIP-32 extended key holding a private key, its public key, and a chain code.
#[derive(Clone, Zeroize)]
#[zeroize(drop)]
pub struct ExtendedKey {
    /// Private key bytes — zeroized on drop.
    private_key: [u8; 32],
    /// Corresponding public key (not sensitive, skipped by zeroize).
    #[zeroize(skip)]
    public_key: ECPoint,
    /// BIP-32 chain code — zeroized on drop.
    chain_code: [u8; 32],
}

impl std::fmt::Debug for ExtendedKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ExtendedKey")
            .field("private_key", &"[REDACTED]")
            .field("public_key", &self.public_key)
            .field("chain_code", &"[REDACTED]")
            .finish()
    }
}

impl ExtendedKey {
    /// Returns a reference to the private key bytes.
    pub fn private_key(&self) -> &[u8; 32] {
        &self.private_key
    }

    /// Returns a reference to the public key.
    pub fn public_key(&self) -> &ECPoint {
        &self.public_key
    }

    /// Returns a reference to the chain code bytes.
    pub fn chain_code(&self) -> &[u8; 32] {
        &self.chain_code
    }

    /// Creates the master extended key from a seed (BIP-32 root key).
    pub fn create(seed: &[u8], curve: Option<ECCurve>) -> Result<Self, String> {
        let curve = curve.unwrap_or(ECCurve::Secp256r1);
        if matches!(curve, ECCurve::Ed25519) {
            return Err("Ed25519 is not supported for BIP32".to_string());
        }
        let i = Zeroizing::new(
            Bip32Crypto::hmac_sha512(b"Bitcoin seed", seed).map_err(bip32_error_message)?,
        );
        let mut private_key = Zeroizing::new([0u8; 32]);
        let mut chain_code = Zeroizing::new([0u8; 32]);
        private_key.copy_from_slice(&i[..32]);
        chain_code.copy_from_slice(&i[32..]);

        let public_key =
            ECC::generate_public_key(&private_key, curve).map_err(|e| e.to_string())?;

        Ok(Self {
            private_key: *private_key,
            public_key,
            chain_code: *chain_code,
        })
    }

    /// Creates a master key from the seed and derives the given BIP-32 path from it.
    pub fn create_with_path(
        seed: &[u8],
        path: &str,
        curve: Option<ECCurve>,
    ) -> Result<Self, String> {
        let key_path = KeyPath::parse(path)?;
        let mut ext_key = Self::create(seed, curve)?;
        for index in key_path.indices() {
            ext_key = ext_key.derive(*index)?;
        }
        Ok(ext_key)
    }

    /// Derives a child extended key for the given index (hardened when bit 31 is set).
    pub fn derive(&self, index: u32) -> Result<Self, String> {
        let mut data = Zeroizing::new([0u8; 37]);
        if index >= 0x8000_0000 {
            data[0] = 0;
            data[1..33].copy_from_slice(&self.private_key);
        } else {
            let pub_bytes = self
                .public_key
                .encode_point(true)
                .map_err(|e| e.to_string())?;
            if pub_bytes.len() != 33 {
                return Err("Invalid public key length".to_string());
            }
            data[..33].copy_from_slice(&pub_bytes);
        }
        data[33..].copy_from_slice(&index.to_be_bytes());

        let i = Zeroizing::new(
            Bip32Crypto::hmac_sha512(&self.chain_code, data.as_ref())
                .map_err(bip32_error_message)?,
        );
        let il: &[u8; 32] = i[..32]
            .try_into()
            .expect("HMAC-SHA512 left half is 32 bytes");
        let mut chain_code = Zeroizing::new([0u8; 32]);
        chain_code.copy_from_slice(&i[32..]);

        let private_key = Zeroizing::new(
            Bip32Crypto::add_private_keys_mod_order(il, &self.private_key, self.public_key.curve())
                .map_err(bip32_error_message)?,
        );
        let public_key = ECC::generate_public_key(&private_key, self.public_key.curve())
            .map_err(|e| e.to_string())?;

        Ok(Self {
            private_key: *private_key,
            public_key,
            chain_code: *chain_code,
        })
    }
}

fn bip32_error_message(error: CryptoError) -> String {
    match error {
        CryptoError::InvalidArgument { message } => message,
        error => error.to_string(),
    }
}
