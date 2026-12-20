//! HSM Signer trait definition

use crate::hsm::device::HsmDeviceInfo;
use crate::hsm::error::{HsmError, HsmResult};
use async_trait::async_trait;
use neo_cryptography::{Base58, Crypto};
use neo_protocol::contract_scripts as ContractHelper;
#[cfg(any(feature = "hsm-ledger", feature = "hsm-pkcs11"))]
pub(crate) use parking_lot::RwLock;
use serde::{Deserialize, Serialize};

/// Information about a key stored in the HSM
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HsmKeyInfo {
    /// Key identifier (device-specific)
    pub key_id: String,

    /// Public key (compressed, 33 bytes for secp256r1)
    pub public_key: Vec<u8>,

    /// Neo script hash derived from the signature redeem script (20 bytes)
    pub script_hash: [u8; 20],

    /// Human-readable label
    pub label: Option<String>,

    /// Derivation path (for HD wallets like Ledger)
    pub derivation_path: Option<String>,

    /// Key algorithm (e.g., "secp256r1", "secp256k1")
    pub algorithm: String,
}

impl HsmKeyInfo {
    /// Create a new HsmKeyInfo
    pub fn new(key_id: impl Into<String>, public_key: Vec<u8>, script_hash: [u8; 20]) -> Self {
        Self {
            key_id: key_id.into(),
            public_key,
            script_hash,
            label: None,
            derivation_path: None,
            algorithm: "secp256r1".to_string(),
        }
    }

    /// Set the label
    pub fn with_label(mut self, label: impl Into<String>) -> Self {
        self.label = Some(label.into());
        self
    }

    /// Set the derivation path
    pub fn with_derivation_path(mut self, path: impl Into<String>) -> Self {
        self.derivation_path = Some(path.into());
        self
    }

    /// Get the Neo address (Base58Check encoded)
    pub fn neo_address(&self, address_version: u8) -> String {
        let mut data = vec![address_version];
        data.extend_from_slice(&self.script_hash);
        Base58::encode_check(&data)
    }
}

/// Ready/locked state shared by the device signers.
///
/// A device starts locked and unusable; only a successful
/// [`HsmSigner::unlock`] makes it ready, and [`HsmSigner::lock`] reverses that.
#[cfg(any(feature = "hsm-ledger", feature = "hsm-pkcs11"))]
pub(crate) struct DeviceState {
    is_ready: RwLock<bool>,
    is_locked: RwLock<bool>,
}

#[cfg(any(feature = "hsm-ledger", feature = "hsm-pkcs11"))]
impl DeviceState {
    pub(crate) fn new() -> Self {
        Self {
            is_ready: RwLock::new(false),
            is_locked: RwLock::new(true),
        }
    }

    /// Whether the device is ready for operations.
    pub(crate) fn is_ready(&self) -> bool {
        *self.is_ready.read()
    }

    /// Whether the device is locked.
    pub(crate) fn is_locked(&self) -> bool {
        *self.is_locked.read()
    }

    /// Marks the device unlocked and ready, announcing `device` as usable.
    pub(crate) fn activated(&self, what: &str, device: &HsmDeviceInfo) {
        *self.is_locked.write() = false;
        *self.is_ready.write() = true;

        tracing::info!(
            target: "neo::hsm",
            "{} device ready: {} {}",
            what,
            device.manufacturer,
            device.model
        );
    }

    /// Marks the device locked and no longer ready.
    pub(crate) fn lock(&self) {
        *self.is_locked.write() = true;
        *self.is_ready.write() = false;
    }
}

/// Common interface for all HSM implementations
#[async_trait]
pub trait HsmSigner: Send + Sync {
    /// Get device information
    fn device_info(&self) -> &HsmDeviceInfo;

    /// Check if the HSM is ready for operations
    fn is_ready(&self) -> bool;

    /// Unlock the HSM with PIN (if required)
    async fn unlock(&self, pin: &str) -> HsmResult<()>;

    /// Verify `pin` against the HSM without altering an already-unlocked session.
    ///
    /// When locked, unlocks and re-locks the device so a failed or probing check
    /// never leaves it unlocked. When already unlocked, implementations that validate
    /// credentials without disturbing the active session may do so; otherwise they
    /// should fail closed rather than blindly returning `Ok(())`.
    async fn verify_pin(&self, pin: &str) -> HsmResult<()> {
        let was_locked = self.is_locked();
        let result = self.unlock(pin).await;
        if was_locked {
            self.lock();
        }
        result
    }

    /// Lock the HSM
    fn lock(&self);

    /// Check if HSM is currently locked
    fn is_locked(&self) -> bool;

    /// List all available keys
    async fn list_keys(&self) -> HsmResult<Vec<HsmKeyInfo>>;

    /// Get a specific key by ID or derivation path
    async fn get_key(&self, key_id: &str) -> HsmResult<HsmKeyInfo>;

    /// Sign Neo message bytes with the specified key.
    ///
    /// Implementations must apply Neo's ECDsa.SignData semantics (SHA-256 over `data`)
    /// and return a 64-byte `r || s` signature for secp256r1.
    async fn sign(&self, key_id: &str, data: &[u8]) -> HsmResult<Vec<u8>>;

    /// Get the public key for a key ID
    async fn get_public_key(&self, key_id: &str) -> HsmResult<Vec<u8>>;

    /// Verify the HSM device is genuine (attestation)
    async fn verify_device(&self) -> HsmResult<bool>;

    /// Get the default key ID (first available key)
    async fn default_key_id(&self) -> HsmResult<String> {
        let keys = self.list_keys().await?;
        keys.first()
            .map(|k| k.key_id.clone())
            .ok_or_else(|| HsmError::KeyNotFound("No keys available".to_string()))
    }
}

/// Derives the Neo 20-byte standard signature contract script hash from `public_key`.
pub fn script_hash_from_public_key(public_key: &[u8]) -> HsmResult<[u8; 20]> {
    let script = signature_redeem_script(public_key)?;
    Ok(Crypto::hash160(&script))
}

fn signature_redeem_script(public_key: &[u8]) -> HsmResult<Vec<u8>> {
    let compressed = normalize_public_key(public_key)?;
    if compressed.len() != 33 || (compressed[0] != 0x02 && compressed[0] != 0x03) {
        return Err(HsmError::InvalidKeyFormat(
            "Public key must be 33-byte compressed secp256r1".to_string(),
        ));
    }

    // Layout is owned by `neo-smart-contract`; the HSM only normalizes the key.
    Ok(ContractHelper::signature_redeem_script(&compressed))
}

/// Normalizes a secp256r1 public key (33-byte compressed or 64/65-byte uncompressed) into compressed 33-byte form.
pub fn normalize_public_key(public_key: &[u8]) -> HsmResult<Vec<u8>> {
    let point = match public_key.len() {
        33 if public_key[0] == 0x02 || public_key[0] == 0x03 => {
            neo_cryptography::ECPoint::decode_secp256r1(public_key)
        }
        65 if public_key[0] == 0x04 => neo_cryptography::ECPoint::decode_secp256r1(public_key),
        64 => {
            let mut uncompressed = [0u8; 65];
            uncompressed[0] = 0x04;
            uncompressed[1..].copy_from_slice(public_key);
            neo_cryptography::ECPoint::decode_secp256r1(&uncompressed)
        }
        _ => {
            return Err(HsmError::InvalidKeyFormat(
                "Unsupported public key format".to_string(),
            ));
        }
    }
    .map_err(|_| {
        HsmError::InvalidKeyFormat("Public key is not a valid secp256r1 curve point".to_string())
    })?;
    point.encode_compressed().map_err(|_| {
        HsmError::InvalidKeyFormat("Public key is not a valid secp256r1 curve point".to_string())
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use neo_cryptography::Hex;
    use neo_cryptography::Secp256r1Crypto;

    const SAMPLE_PRIVATE_KEY: [u8; 32] = [1u8; 32];
    const SAMPLE_SCRIPT_HASH: &str = "6380ce3d7de7855bc5c1076d3b515eda380d2e90";

    #[test]
    fn script_hash_matches_neo_signature_contract() {
        let public_key = Secp256r1Crypto::derive_public_key(&SAMPLE_PRIVATE_KEY).expect("pubkey");
        let script_hash = script_hash_from_public_key(&public_key).expect("script hash");
        assert_eq!(Hex::encode(script_hash), SAMPLE_SCRIPT_HASH);
        assert_ne!(script_hash, Crypto::hash160(&public_key));
    }

    #[test]
    fn normalize_public_key_validates_full_xy_coordinates() {
        let compressed = Secp256r1Crypto::derive_public_key(&SAMPLE_PRIVATE_KEY).expect("pubkey");
        let uncompressed = neo_cryptography::ECPoint::decode_secp256r1(&compressed)
            .expect("decode")
            .encode_point(false)
            .expect("uncompressed");

        assert_eq!(normalize_public_key(&uncompressed).unwrap(), compressed);
        assert_eq!(
            normalize_public_key(&uncompressed[1..]).unwrap(),
            compressed
        );

        // Corrupt Y while keeping Y's parity bit identical: must be rejected.
        let mut bogus_y_65 = uncompressed.clone();
        bogus_y_65[33] ^= 0x01;
        assert!(normalize_public_key(&bogus_y_65).is_err());
        assert!(normalize_public_key(&bogus_y_65[1..]).is_err());
    }

    #[test]
    fn neo_address_uses_base58_check_with_requested_version() {
        let script_hash = [0xAB; 20];
        let key = HsmKeyInfo::new("key", Vec::new(), script_hash);
        let address = key.neo_address(0x17);

        let mut payload = vec![0x17];
        payload.extend_from_slice(&script_hash);

        assert_eq!(address, Base58::encode_check(&payload));
        assert_eq!(Base58::decode_check(&address).unwrap(), payload);
    }

    #[test]
    fn neo_address_preserves_zero_script_hash_payload() {
        let script_hash = [0; 20];
        let key = HsmKeyInfo::new("key", Vec::new(), script_hash);
        let address = key.neo_address(0x35);

        let mut payload = vec![0x35];
        payload.extend_from_slice(&script_hash);

        assert_eq!(Base58::decode_check(&address).unwrap(), payload);
    }
}
