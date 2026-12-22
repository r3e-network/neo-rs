//! Content-encryption engine for the encrypted mempool (Privacy Mode Phase A).
//!
//! This module implements the "encrypted intake -> TEE decrypt -> ordered
//! hash table" link of Privacy Mode Phase A:
//!
//! 1. Transaction payloads are sealed at mempool intake under a fresh random
//!    AES-256-GCM *data key* ([`ContentCipher::seal`]).
//! 2. The data key itself is wrapped (KEM-style) by a [`KeyEncapsulation`]
//!    provider, in one of two opt-in modes:
//!    * [`KeyEncapsulation::CommitteeKey`] — a simulated Keypers committee
//!      epoch key encapsulates the data key. Phase A implements *single
//!      epoch key encapsulation*; splitting the epoch secret into `t`-of-`n`
//!      threshold shares (Shamir secret sharing or a threshold-encryption
//!      scheme such as Shoup-style threshold BLS) is deliberately left as a
//!      future extension — the [`KeyEncapsulation`] and [`MempoolCiphertext`]
//!      interfaces are the seams where share splitting plugs in.
//!    * [`KeyEncapsulation::TeeSealed`] — the enclave sealing key (via
//!      [`crate::tee::enclave::seal_data`]) encapsulates the data key, with the
//!      same external rollback-floor witness checks as
//!      [`crate::tee::wallet::SealedKey`], so a rolled-back floor/counter state
//!      fails closed at decapsulation time.
//! 3. Decryption goes through the mempool content state machine
//!    (`Encrypted -> Resolved | Rejected`); AEAD tag verification failure or
//!    decapsulation failure rejects the entry fail-closed (see
//!    `crate::tee_mempool::pool`).
//!
//! # Ciphertext envelope
//!
//! [`MempoolCiphertext`] is encoded as a compact binary envelope in the
//! crate's existing `to_bytes`/`from_bytes` style:
//!
//! ```text
//! offset  field
//! 0       version (u8)                = CIPHERTEXT_VERSION
//! 1       KEM mode (u8)               = MODE_COMMITTEE_KEY | MODE_TEE_SEALED_KEY
//! 2..10   epoch id (u64, little-endian)
//! 10..12  encapsulated key material length (u16, little-endian)
//! 12..    encapsulated key material (KEM-specific)
//! ..+12   AEAD nonce (12 bytes)
//! ..+4    ciphertext length (u32, little-endian)
//! ..      AES-256-GCM ciphertext || 16-byte tag
//! ```
//!
//! The envelope header (version, mode, epoch id) and the transaction hash are
//! bound into the AEAD additional authenticated data on both layers, so
//! header-field tampering, cross-epoch replay, and hash substitution all fail
//! authentication.
//!
//! # Simulation caveat (MUST READ)
//!
//! Under the `simulation` feature (and on the current strict-hardware path,
//! which still runs in the host process) this engine provides *interface and
//! flow verification only*: the keys and the plaintext live in ordinary host
//! memory, so host-side encryption does NOT provide real enclave isolation
//! guarantees. Production deployments require a real TEE path where payload
//! decryption, the data keys, and the resolved plaintext exist only inside
//! the enclave boundary. Phase A deliberately covers only the
//! "encrypted intake -> TEE decrypt -> ordered hash table" link.

#[cfg(test)]
use crate::tee::enclave::rollback_floor;
use crate::tee::enclave::{KeyDerivationParams, SealedData, TeeEnclave, derive_key_hkdf};
use crate::tee::error::{TeeError, TeeResult};
use aes_gcm::{
    Aes256Gcm, Nonce,
    aead::{Aead, KeyInit, Payload},
};
use neo_primitives::random;
use std::fmt;
use std::sync::Arc;
use zeroize::Zeroizing;

/// Version byte of the [`MempoolCiphertext`] envelope format.
pub const CIPHERTEXT_VERSION: u8 = 1;

/// KEM mode byte: simulated committee epoch-key encapsulation.
pub const MODE_COMMITTEE_KEY: u8 = 0;

/// KEM mode byte: enclave-sealed key encapsulation (rollback-floor protected).
pub const MODE_TEE_SEALED_KEY: u8 = 1;

/// KEM mode byte: post-quantum `ML-KEM-768` (FIPS 203) + HKDF-SHA256 + AES-256-GCM.
pub const MODE_ML_KEM_768: u8 = 2;

/// Domain separation info prefix for `ML-KEM-768` key wrapping.
const ML_KEM_768_CONTEXT: &[u8] = b"neo-tee-mempool-ml-kem-768-v1";

/// Epoch id used by the TEE-sealed KEM mode (the mode has no epoch rotation).
pub const TEE_SEALED_EPOCH_ID: u64 = 0;

/// AES-256 data-key length.
const DATA_KEY_LEN: usize = 32;

/// AES-GCM nonce length.
const NONCE_LEN: usize = 12;

/// Fixed envelope header length: version(1) + mode(1) + epoch id(8) + kem len(2).
const ENVELOPE_HEADER_LEN: usize = 12;

/// HKDF context used to derive the committee epoch wrapping key.
const COMMITTEE_KEM_CONTEXT: &str = "neo-tee-mempool-committee-epoch-v1";
/// Domain-separated enclave sealing context for mempool KEM blobs.
const SEALED_KEM_CONTEXT: &str = "mempool-kem";

/// A simulated Keypers committee epoch key.
///
/// Phase A implements *single epoch key* encapsulation: the epoch "public
/// key" is the symmetric epoch key itself, because in simulation there is no
/// committee to distribute shares to. The decapsulation holder must possess
/// the epoch secret.
///
/// # Future work: t-of-n threshold shares
///
/// The production Keypers-style design splits the epoch secret into `n`
/// shares (Shamir secret sharing, or a native threshold-encryption scheme
/// such as threshold BLS/Shoup) so that any `t` committee members can combine
/// their decapsulation shares to recover the data key while no fewer than
/// `t` can. The intended interface is:
///
/// ```text
/// CommitteeEpochKey::generate(epoch_id)
///     .split_into_shares(t, n) -> (epoch_public_key, Vec<Share>)
/// CommitteeShares::combine(shares) -> DecapsulationKey
/// ```
///
/// Only the `generate`/encapsulate/decapsulate single-key surface is
/// implemented here; share splitting is deliberately deferred.
pub struct CommitteeEpochKey {
    epoch_id: u64,
    secret: Zeroizing<[u8; 32]>,
}

impl fmt::Debug for CommitteeEpochKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // Never print the secret, even in trace logs.
        f.debug_struct("CommitteeEpochKey")
            .field("epoch_id", &self.epoch_id)
            .field("secret", &"<redacted>")
            .finish()
    }
}

impl CommitteeEpochKey {
    /// Generate a fresh random epoch key for the given epoch.
    pub fn generate(epoch_id: u64) -> Self {
        let secret = random::random_array::<DATA_KEY_LEN>();
        Self {
            epoch_id,
            secret: Zeroizing::new(secret),
        }
    }

    /// Build an epoch key from explicit secret material (provisioning/tests).
    pub fn from_secret(epoch_id: u64, secret: [u8; 32]) -> Self {
        Self {
            epoch_id,
            secret: Zeroizing::new(secret),
        }
    }

    /// The epoch this key is valid for.
    pub fn epoch_id(&self) -> u64 {
        self.epoch_id
    }

    /// The epoch public key material.
    ///
    /// Simulation caveat: Phase A uses a symmetric epoch key, so the "public
    /// key" IS the secret. A production KEM replaces this with an asymmetric
    /// (or threshold) public key that can encapsulate without being able to
    /// decapsulate; the caller-visible shape stays identical.
    pub fn public_key(&self) -> [u8; 32] {
        *self.secret
    }

    /// Derive the AES-256 wrapping key for this epoch via HKDF-SHA256.
    fn wrapping_key(&self) -> TeeResult<Zeroizing<[u8; 32]>> {
        let params = KeyDerivationParams {
            base_key: &self.secret,
            context: COMMITTEE_KEM_CONTEXT,
            salt: Some(b"neo-tee-mempool-kem"),
        };
        derive_key_hkdf(params).map(Zeroizing::new)
    }

    /// Wrap (encapsulate) a data key under the epoch key.
    fn encapsulate(&self, data_key: &[u8; DATA_KEY_LEN], tx_hash: &[u8; 32]) -> TeeResult<Vec<u8>> {
        let wrapping_key = self.wrapping_key()?;
        let nonce_bytes = random::random_array::<NONCE_LEN>();

        let cipher = aead_cipher(wrapping_key.as_slice(), "committee KEM cipher")?;
        let aad = committee_kem_aad(self.epoch_id, tx_hash);
        let wrapped = cipher
            .encrypt(
                Nonce::from_slice(&nonce_bytes),
                Payload {
                    msg: data_key,
                    aad: &aad,
                },
            )
            .map_err(|e| {
                TeeError::SealingFailed(format!("committee KEM encapsulation failed: {e}"))
            })?;

        let mut material = Vec::with_capacity(NONCE_LEN + wrapped.len());
        material.extend_from_slice(&nonce_bytes);
        material.extend_from_slice(&wrapped);
        Ok(material)
    }

    /// Unwrap (decapsulate) a data key previously encapsulated for this epoch.
    fn decapsulate(
        &self,
        epoch_id: u64,
        material: &[u8],
        tx_hash: &[u8; 32],
    ) -> TeeResult<Zeroizing<[u8; DATA_KEY_LEN]>> {
        if epoch_id != self.epoch_id {
            return Err(TeeError::CryptoError(format!(
                "ciphertext epoch {epoch_id} does not match committee epoch {}",
                self.epoch_id
            )));
        }
        if material.len() < NONCE_LEN + DATA_KEY_LEN {
            return Err(TeeError::CryptoError(
                "committee KEM material is too short".to_string(),
            ));
        }

        let wrapping_key = self.wrapping_key()?;
        let cipher = aead_cipher(wrapping_key.as_slice(), "committee KEM cipher")?;
        let aad = committee_kem_aad(self.epoch_id, tx_hash);
        let data_key = Zeroizing::new(
            cipher
                .decrypt(
                    Nonce::from_slice(&material[..NONCE_LEN]),
                    Payload {
                        msg: &material[NONCE_LEN..],
                        aad: &aad,
                    },
                )
                .map_err(|e| {
                    TeeError::UnsealingFailed(format!(
                        "committee KEM decapsulation failed (wrong epoch key or tampered material): {e}"
                    ))
                })?,
        );

        if data_key.len() != DATA_KEY_LEN {
            return Err(TeeError::UnsealingFailed(
                "committee KEM unwrapped a data key of unexpected length".to_string(),
            ));
        }

        let mut key = [0u8; DATA_KEY_LEN];
        key.copy_from_slice(&data_key);
        Ok(Zeroizing::new(key))
    }
}

/// Post-quantum `ML-KEM-768` (NIST FIPS 203) epoch keypair for public-key-only
/// encrypted mempool intake.
///
/// Clients receive only the 1,184-byte encapsulation public key (never the
/// 64-byte seed), protecting against both classical and harvest-now-decrypt-later
/// quantum adversaries.
#[derive(Clone)]
pub struct MlKem768KemKey {
    epoch_id: u64,
    keypair: neo_cryptography::pqc::MlKem768KeyPair,
}

impl fmt::Debug for MlKem768KemKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("MlKem768KemKey")
            .field("epoch_id", &self.epoch_id)
            .field(
                "public_key_len",
                &neo_cryptography::pqc::ML_KEM_768_PUBLIC_KEY_LEN,
            )
            .field("seed", &"[REDACTED]")
            .finish()
    }
}

impl MlKem768KemKey {
    /// Generate a fresh random `ML-KEM-768` epoch keypair.
    pub fn generate(epoch_id: u64) -> TeeResult<Self> {
        let keypair = neo_cryptography::pqc::MlKem768KeyPair::generate()
            .map_err(|e| TeeError::CryptoError(e.to_string()))?;
        Ok(Self { epoch_id, keypair })
    }

    /// Reconstruct an `ML-KEM-768` epoch keypair from a sealed 64-byte seed.
    pub fn from_seed(
        epoch_id: u64,
        seed: [u8; neo_cryptography::pqc::ML_KEM_768_SEED_LEN],
    ) -> TeeResult<Self> {
        let keypair = neo_cryptography::pqc::MlKem768KeyPair::from_seed(seed)
            .map_err(|e| TeeError::CryptoError(e.to_string()))?;
        Ok(Self { epoch_id, keypair })
    }

    /// The epoch identifier this keypair is valid for.
    pub fn epoch_id(&self) -> u64 {
        self.epoch_id
    }

    /// The 1,184-byte `ML-KEM-768` encapsulation public key safe to publish.
    pub fn public_key(&self) -> &[u8; neo_cryptography::pqc::ML_KEM_768_PUBLIC_KEY_LEN] {
        self.keypair.public_key()
    }

    /// The 64-byte private seed for sealing inside the enclave across restarts.
    pub fn seed(&self) -> zeroize::Zeroizing<[u8; neo_cryptography::pqc::ML_KEM_768_SEED_LEN]> {
        self.keypair.seed()
    }

    /// Encapsulate a data key to a recipient's 1,184-byte `ML-KEM-768` public key.
    pub fn encapsulate_to_public_key(
        epoch_id: u64,
        recipient_pk: &[u8; neo_cryptography::pqc::ML_KEM_768_PUBLIC_KEY_LEN],
        data_key: &[u8; DATA_KEY_LEN],
        tx_hash: &[u8; 32],
    ) -> TeeResult<Vec<u8>> {
        let (kem_ct, shared_secret) = neo_cryptography::pqc::ml_kem_768_encapsulate(recipient_pk)
            .map_err(|e| TeeError::SealingFailed(e.to_string()))?;
        let wrapping_key =
            derive_ml_kem_wrapping_key(shared_secret.as_slice(), epoch_id, &kem_ct, recipient_pk)?;
        let nonce_bytes = random::random_array::<NONCE_LEN>();
        let cipher = aead_cipher(wrapping_key.as_slice(), "ML-KEM-768 cipher")?;
        let aad = ml_kem_aad(epoch_id, tx_hash, &kem_ct);
        let wrapped = cipher
            .encrypt(
                Nonce::from_slice(&nonce_bytes),
                Payload {
                    msg: data_key,
                    aad: &aad,
                },
            )
            .map_err(|e| TeeError::SealingFailed(format!("ML-KEM-768 wrapping failed: {e}")))?;
        let mut material = Vec::with_capacity(
            neo_cryptography::pqc::ML_KEM_768_CIPHERTEXT_LEN + NONCE_LEN + wrapped.len(),
        );
        material.extend_from_slice(kem_ct.as_slice());
        material.extend_from_slice(&nonce_bytes);
        material.extend_from_slice(&wrapped);
        Ok(material)
    }

    fn decapsulate(
        &self,
        epoch_id: u64,
        material: &[u8],
        tx_hash: &[u8; 32],
    ) -> TeeResult<Zeroizing<[u8; DATA_KEY_LEN]>> {
        use neo_cryptography::pqc::ML_KEM_768_CIPHERTEXT_LEN;
        if epoch_id != self.epoch_id {
            return Err(TeeError::CryptoError(format!(
                "ciphertext epoch {epoch_id} does not match ML-KEM-768 epoch {}",
                self.epoch_id
            )));
        }
        if material.len() < ML_KEM_768_CIPHERTEXT_LEN + NONCE_LEN + DATA_KEY_LEN {
            return Err(TeeError::CryptoError(
                "ML-KEM-768 KEM material is too short".to_string(),
            ));
        }
        let kem_ct: &[u8; ML_KEM_768_CIPHERTEXT_LEN] = material[..ML_KEM_768_CIPHERTEXT_LEN]
            .try_into()
            .expect("bounds checked");
        let shared_secret = self
            .keypair
            .decapsulate(kem_ct)
            .map_err(|e| TeeError::UnsealingFailed(e.to_string()))?;
        let wrapping_key = derive_ml_kem_wrapping_key(
            shared_secret.as_slice(),
            epoch_id,
            kem_ct,
            self.keypair.public_key(),
        )?;
        let nonce_start = ML_KEM_768_CIPHERTEXT_LEN;
        let ct_start = nonce_start + NONCE_LEN;
        let cipher = aead_cipher(wrapping_key.as_slice(), "ML-KEM-768 cipher")?;
        let aad = ml_kem_aad(epoch_id, tx_hash, kem_ct);
        let data_key = Zeroizing::new(
            cipher
                .decrypt(
                    Nonce::from_slice(&material[nonce_start..ct_start]),
                    Payload {
                        msg: &material[ct_start..],
                        aad: &aad,
                    },
                )
                .map_err(|e| {
                    TeeError::UnsealingFailed(format!(
                        "ML-KEM-768 decapsulation failed (wrong key or tampered material): {e}"
                    ))
                })?,
        );
        if data_key.len() != DATA_KEY_LEN {
            return Err(TeeError::UnsealingFailed(
                "ML-KEM-768 unwrapped a data key of unexpected length".to_string(),
            ));
        }
        let mut key = [0u8; DATA_KEY_LEN];
        key.copy_from_slice(&data_key);
        Ok(Zeroizing::new(key))
    }
}

/// KEM-style key encapsulation provider for mempool content encryption.
///
/// Wraps a per-payload random AES-256 data key so that only the configured
/// decapsulation authority (the simulated committee epoch, the enclave
/// sealing key, or a post-quantum `ML-KEM-768` keypair) can recover it.
#[derive(Debug)]
pub enum KeyEncapsulation {
    /// Simulated Keypers committee: a single epoch key encapsulates data keys.
    CommitteeKey(CommitteeEpochKey),
    /// Enclave sealing key encapsulates data keys, guarded by the external
    /// rollback floor witness (same acceptance rule as `SealedKey::unseal`).
    TeeSealed(Arc<TeeEnclave>),
    /// Post-quantum `ML-KEM-768` (FIPS 203) keypair: only the 1,184-byte
    /// encapsulation public key is exposed to external clients.
    MlKem768(MlKem768KemKey),
}

impl KeyEncapsulation {
    /// Envelope mode byte for this KEM mode.
    pub fn mode_byte(&self) -> u8 {
        match self {
            Self::CommitteeKey(_) => MODE_COMMITTEE_KEY,
            Self::TeeSealed(_) => MODE_TEE_SEALED_KEY,
            Self::MlKem768(_) => MODE_ML_KEM_768,
        }
    }

    /// Envelope epoch id for this KEM mode.
    pub fn epoch_id(&self) -> u64 {
        match self {
            Self::CommitteeKey(key) => key.epoch_id(),
            Self::TeeSealed(_) => TEE_SEALED_EPOCH_ID,
            Self::MlKem768(key) => key.epoch_id(),
        }
    }

    /// Returns the public encryption key ONLY for post-quantum asymmetric KEM modes.
    /// Never returns symmetric secret material.
    pub fn public_key_bytes(&self) -> Option<Vec<u8>> {
        match self {
            Self::MlKem768(key) => Some(key.public_key().to_vec()),
            Self::CommitteeKey(_) | Self::TeeSealed(_) => None,
        }
    }

    /// Encapsulate a data key, returning mode-specific KEM material.
    fn encapsulate(&self, data_key: &[u8; DATA_KEY_LEN], tx_hash: &[u8; 32]) -> TeeResult<Vec<u8>> {
        match self {
            Self::CommitteeKey(key) => key.encapsulate(data_key, tx_hash),
            Self::TeeSealed(enclave) => {
                // Each encapsulation burns one monotonic counter tick and the
                // rollback floor is raised to cover it (mirrors
                // `SealedKey::seal`), so a later rollback of the floor/counter
                // state fails closed at decapsulation time.
                let aad = sealed_kem_aad(tx_hash);
                let sealed =
                    enclave.seal_with_rollback_floor(data_key, &aad, SEALED_KEM_CONTEXT)?;
                sealed.to_bytes()
            }
            Self::MlKem768(key) => MlKem768KemKey::encapsulate_to_public_key(
                key.epoch_id(),
                key.public_key(),
                data_key,
                tx_hash,
            ),
        }
    }

    /// Decapsulate the data key from KEM material previously produced by an
    /// encapsulation with the same mode, epoch, and transaction hash.
    fn decapsulate(
        &self,
        mode: u8,
        epoch_id: u64,
        material: &[u8],
        tx_hash: &[u8; 32],
    ) -> TeeResult<Zeroizing<[u8; DATA_KEY_LEN]>> {
        match self {
            Self::CommitteeKey(key) => {
                if mode != MODE_COMMITTEE_KEY {
                    return Err(TeeError::CryptoError(format!(
                        "KEM mode mismatch: committee provider cannot decapsulate mode {mode}"
                    )));
                }
                key.decapsulate(epoch_id, material, tx_hash)
            }
            Self::TeeSealed(enclave) => {
                if mode != MODE_TEE_SEALED_KEY {
                    return Err(TeeError::CryptoError(format!(
                        "KEM mode mismatch: tee-sealed provider cannot decapsulate mode {mode}"
                    )));
                }
                if epoch_id != TEE_SEALED_EPOCH_ID {
                    return Err(TeeError::CryptoError(format!(
                        "tee-sealed KEM has no epoch rotation but ciphertext claims epoch {epoch_id}"
                    )));
                }

                let sealed = SealedData::from_bytes(material)?;
                // Rollback-floor acceptance, shared with `SealedKey::unseal`:
                // context, AAD, and the external floor witness are all verified
                // inside `TeeEnclave::unseal_with_rollback_floor`. Any
                // inconsistency fails closed.
                let expected_aad = sealed_kem_aad(tx_hash);
                let data_key = enclave.unseal_with_rollback_floor(
                    &sealed,
                    SEALED_KEM_CONTEXT,
                    &expected_aad,
                    "sealed KEM blob",
                    "",
                    "decapsulate",
                )?;
                if data_key.len() != DATA_KEY_LEN {
                    return Err(TeeError::UnsealingFailed(
                        "sealed KEM unwrapped a data key of unexpected length".to_string(),
                    ));
                }

                let mut key = [0u8; DATA_KEY_LEN];
                key.copy_from_slice(&data_key);
                Ok(Zeroizing::new(key))
            }
            Self::MlKem768(key) => {
                if mode != MODE_ML_KEM_768 {
                    return Err(TeeError::CryptoError(format!(
                        "KEM mode mismatch: ML-KEM-768 provider cannot decapsulate mode {mode}"
                    )));
                }
                key.decapsulate(epoch_id, material, tx_hash)
            }
        }
    }
}

/// Encrypted mempool payload envelope.
///
/// Binary layout (little-endian) — see the module documentation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MempoolCiphertext {
    /// Envelope format version (`CIPHERTEXT_VERSION`).
    pub version: u8,
    /// KEM mode byte (`MODE_COMMITTEE_KEY` or `MODE_TEE_SEALED_KEY`).
    pub mode: u8,
    /// Epoch id the data key was encapsulated for.
    pub epoch_id: u64,
    /// Mode-specific encapsulated key material.
    pub encapsulated_key: Vec<u8>,
    /// AES-256-GCM nonce for the payload layer.
    pub nonce: [u8; NONCE_LEN],
    /// AES-256-GCM ciphertext || 16-byte tag over the payload.
    pub ciphertext: Vec<u8>,
}

impl MempoolCiphertext {
    /// Encode the envelope into the compact binary wire format.
    pub fn encode(&self) -> TeeResult<Vec<u8>> {
        if self.encapsulated_key.len() > u16::MAX as usize {
            return Err(TeeError::SerializationError(
                "encapsulated key material exceeds u16 length limit".to_string(),
            ));
        }
        if self.ciphertext.len() > u32::MAX as usize {
            return Err(TeeError::SerializationError(
                "ciphertext exceeds u32 length limit".to_string(),
            ));
        }

        let mut out = Vec::with_capacity(
            ENVELOPE_HEADER_LEN
                + self.encapsulated_key.len()
                + NONCE_LEN
                + 4
                + self.ciphertext.len(),
        );
        out.push(self.version);
        out.push(self.mode);
        out.extend_from_slice(&self.epoch_id.to_le_bytes());
        out.extend_from_slice(&(self.encapsulated_key.len() as u16).to_le_bytes());
        out.extend_from_slice(&self.encapsulated_key);
        out.extend_from_slice(&self.nonce);
        out.extend_from_slice(&(self.ciphertext.len() as u32).to_le_bytes());
        out.extend_from_slice(&self.ciphertext);
        Ok(out)
    }

    /// Decode and strictly validate an envelope. Any length, version, or mode
    /// deviation fails closed with a serialization error.
    pub fn decode(bytes: &[u8]) -> TeeResult<Self> {
        if bytes.len() < ENVELOPE_HEADER_LEN {
            return Err(TeeError::SerializationError(
                "mempool ciphertext envelope is too short".to_string(),
            ));
        }

        let version = bytes[0];
        if version != CIPHERTEXT_VERSION {
            return Err(TeeError::SerializationError(format!(
                "unsupported mempool ciphertext version {version}"
            )));
        }

        let mode = bytes[1];
        if mode != MODE_COMMITTEE_KEY && mode != MODE_TEE_SEALED_KEY && mode != MODE_ML_KEM_768 {
            return Err(TeeError::SerializationError(format!(
                "unknown mempool ciphertext KEM mode {mode}"
            )));
        }

        let epoch_id = u64::from_le_bytes(
            bytes[2..10]
                .try_into()
                .expect("slice between offsets 2 and 10 has exactly 8 bytes"),
        );
        let kem_len = u16::from_le_bytes(
            bytes[10..12]
                .try_into()
                .expect("slice between offsets 10 and 12 has exactly 2 bytes"),
        );

        let mut offset = ENVELOPE_HEADER_LEN;
        if bytes.len() < offset + kem_len as usize {
            return Err(TeeError::SerializationError(
                "mempool ciphertext envelope ends inside the KEM material".to_string(),
            ));
        }
        let encapsulated_key = bytes[offset..offset + kem_len as usize].to_vec();
        offset += kem_len as usize;

        if bytes.len() < offset + NONCE_LEN {
            return Err(TeeError::SerializationError(
                "mempool ciphertext envelope ends inside the nonce".to_string(),
            ));
        }
        let mut nonce = [0u8; NONCE_LEN];
        nonce.copy_from_slice(&bytes[offset..offset + NONCE_LEN]);
        offset += NONCE_LEN;

        if bytes.len() < offset + 4 {
            return Err(TeeError::SerializationError(
                "mempool ciphertext envelope ends inside the ciphertext length".to_string(),
            ));
        }
        let ct_len = u32::from_le_bytes(
            bytes[offset..offset + 4]
                .try_into()
                .expect("slice of exactly 4 bytes was just bounds-checked"),
        ) as usize;
        offset += 4;

        if bytes.len() != offset + ct_len {
            return Err(TeeError::SerializationError(
                "mempool ciphertext envelope length does not match its ciphertext length field"
                    .to_string(),
            ));
        }
        let ciphertext = bytes[offset..].to_vec();

        Ok(Self {
            version,
            mode,
            epoch_id,
            encapsulated_key,
            nonce,
            ciphertext,
        })
    }

    /// The authenticated header bytes: version || mode || epoch id.
    fn header_bytes(&self) -> [u8; 10] {
        let mut header = [0u8; 10];
        header[0] = self.version;
        header[1] = self.mode;
        header[2..].copy_from_slice(&self.epoch_id.to_le_bytes());
        header
    }
}

/// AEAD layer for mempool payload encryption.
///
/// Each payload is encrypted under a fresh random AES-256-GCM data key; the
/// data key is encapsulated by the configured [`KeyEncapsulation`] provider.
/// The envelope header and the transaction hash are authenticated on both the
/// payload layer and the KEM layer, binding each ciphertext to exactly one
/// transaction hash and epoch.
#[derive(Debug, Clone, Copy)]
pub struct ContentCipher;

impl ContentCipher {
    /// Encrypt a transaction payload for `tx_hash` under the given KEM mode.
    pub fn seal(
        payload: &[u8],
        tx_hash: &[u8; 32],
        kem: &KeyEncapsulation,
    ) -> TeeResult<MempoolCiphertext> {
        let data_key = Zeroizing::new(random::random_array::<DATA_KEY_LEN>());

        let encapsulated_key = kem.encapsulate(&data_key, tx_hash)?;

        let nonce = random::random_array::<NONCE_LEN>();

        let envelope = MempoolCiphertext {
            version: CIPHERTEXT_VERSION,
            mode: kem.mode_byte(),
            epoch_id: kem.epoch_id(),
            encapsulated_key,
            nonce,
            ciphertext: Vec::new(),
        };
        let aad = content_aad(&envelope.header_bytes(), tx_hash);

        let cipher = aead_cipher(&data_key[..], "content cipher")?;
        let ciphertext = cipher
            .encrypt(
                Nonce::from_slice(&nonce),
                Payload {
                    msg: payload,
                    aad: &aad,
                },
            )
            .map_err(|e| TeeError::SealingFailed(format!("content encryption failed: {e}")))?;

        Ok(MempoolCiphertext {
            ciphertext,
            ..envelope
        })
    }

    /// Encrypt a transaction payload for `tx_hash` using ONLY a recipient's
    /// 1,184-byte `ML-KEM-768` (FIPS 203) public key (no secret seed required).
    pub fn seal_for_ml_kem_768_public_key(
        epoch_id: u64,
        recipient_pk: &[u8; neo_cryptography::pqc::ML_KEM_768_PUBLIC_KEY_LEN],
        payload: &[u8],
        tx_hash: &[u8; 32],
    ) -> TeeResult<MempoolCiphertext> {
        let data_key = Zeroizing::new(random::random_array::<DATA_KEY_LEN>());
        let encapsulated_key =
            MlKem768KemKey::encapsulate_to_public_key(epoch_id, recipient_pk, &data_key, tx_hash)?;
        let nonce = random::random_array::<NONCE_LEN>();
        let envelope = MempoolCiphertext {
            version: CIPHERTEXT_VERSION,
            mode: MODE_ML_KEM_768,
            epoch_id,
            encapsulated_key,
            nonce,
            ciphertext: Vec::new(),
        };
        let aad = content_aad(&envelope.header_bytes(), tx_hash);
        let cipher = aead_cipher(&data_key[..], "content cipher")?;
        let ciphertext = cipher
            .encrypt(
                Nonce::from_slice(&nonce),
                Payload {
                    msg: payload,
                    aad: &aad,
                },
            )
            .map_err(|e| TeeError::SealingFailed(format!("content encryption failed: {e}")))?;
        Ok(MempoolCiphertext {
            ciphertext,
            ..envelope
        })
    }

    /// Decrypt a payload previously sealed with [`ContentCipher::seal`].
    ///
    /// Fails closed on any envelope, KEM, or AEAD-tag problem; never panics
    /// and never returns partially decrypted data.
    pub fn open(
        ciphertext: &MempoolCiphertext,
        tx_hash: &[u8; 32],
        kem: &KeyEncapsulation,
    ) -> TeeResult<Zeroizing<Vec<u8>>> {
        if ciphertext.version != CIPHERTEXT_VERSION {
            return Err(TeeError::SerializationError(format!(
                "unsupported mempool ciphertext version {}",
                ciphertext.version
            )));
        }
        if ciphertext.mode != kem.mode_byte() {
            return Err(TeeError::CryptoError(format!(
                "KEM mode mismatch: ciphertext mode {} cannot be opened by configured mode {}",
                ciphertext.mode,
                kem.mode_byte()
            )));
        }
        if ciphertext.epoch_id != kem.epoch_id() {
            return Err(TeeError::CryptoError(format!(
                "epoch mismatch: ciphertext epoch {} cannot be opened by configured epoch {}",
                ciphertext.epoch_id,
                kem.epoch_id()
            )));
        }

        let data_key = kem.decapsulate(
            ciphertext.mode,
            ciphertext.epoch_id,
            &ciphertext.encapsulated_key,
            tx_hash,
        )?;

        let aad = content_aad(&ciphertext.header_bytes(), tx_hash);
        let cipher = aead_cipher(&data_key[..], "content cipher")?;
        let plaintext = cipher
            .decrypt(
                Nonce::from_slice(&ciphertext.nonce),
                Payload {
                    msg: &ciphertext.ciphertext,
                    aad: &aad,
                },
            )
            .map_err(|e| {
                TeeError::CryptoError(format!(
                    "content decryption failed (AEAD tag rejected): {e}"
                ))
            })?;

        Ok(Zeroizing::new(plaintext))
    }
}

/// Build the AES-256-GCM cipher for `key`, naming `what` in the error text.
fn aead_cipher(key: &[u8], what: &str) -> TeeResult<Aes256Gcm> {
    Aes256Gcm::new_from_slice(key)
        .map_err(|e| TeeError::CryptoError(format!("failed to build {what}: {e}")))
}

/// AAD for the payload AEAD layer: authenticated header || tx hash.
fn content_aad(header: &[u8; 10], tx_hash: &[u8; 32]) -> Vec<u8> {
    let mut aad = Vec::with_capacity(10 + 32);
    aad.extend_from_slice(header);
    aad.extend_from_slice(tx_hash);
    aad
}

/// AAD for the committee KEM layer.
fn committee_kem_aad(epoch_id: u64, tx_hash: &[u8; 32]) -> Vec<u8> {
    let mut aad = Vec::with_capacity(31 + 8 + 32);
    aad.extend_from_slice(b"neo-tee-mempool-kem-committee");
    aad.extend_from_slice(&epoch_id.to_le_bytes());
    aad.extend_from_slice(tx_hash);
    aad
}

/// AAD for the tee-sealed KEM layer (the monotonic counter is additionally
/// bound into the AEAD tag by `seal_data` itself).
fn sealed_kem_aad(tx_hash: &[u8; 32]) -> Vec<u8> {
    let mut aad = Vec::with_capacity(29 + 32);
    aad.extend_from_slice(b"neo-tee-mempool-kem-sealed");
    aad.extend_from_slice(tx_hash);
    aad
}

fn derive_ml_kem_wrapping_key(
    shared_secret: &[u8],
    epoch_id: u64,
    kem_ct: &[u8; neo_cryptography::pqc::ML_KEM_768_CIPHERTEXT_LEN],
    recipient_pk: &[u8; neo_cryptography::pqc::ML_KEM_768_PUBLIC_KEY_LEN],
) -> TeeResult<Zeroizing<[u8; DATA_KEY_LEN]>> {
    use hkdf::Hkdf;
    use sha2::Sha256;
    let hk = Hkdf::<Sha256>::new(Some(b"neo-tee-mempool-ml-kem-768-salt"), shared_secret);
    let mut info = Vec::with_capacity(
        ML_KEM_768_CONTEXT.len()
            + 8
            + neo_cryptography::pqc::ML_KEM_768_CIPHERTEXT_LEN
            + neo_cryptography::pqc::ML_KEM_768_PUBLIC_KEY_LEN,
    );
    info.extend_from_slice(ML_KEM_768_CONTEXT);
    info.extend_from_slice(&epoch_id.to_le_bytes());
    info.extend_from_slice(kem_ct);
    info.extend_from_slice(recipient_pk);
    let mut okm = Zeroizing::new([0u8; DATA_KEY_LEN]);
    hk.expand(&info, &mut *okm)
        .map_err(|e| TeeError::CryptoError(format!("ML-KEM-768 HKDF expand failed: {e}")))?;
    Ok(okm)
}

fn ml_kem_aad(
    epoch_id: u64,
    tx_hash: &[u8; 32],
    kem_ct: &[u8; neo_cryptography::pqc::ML_KEM_768_CIPHERTEXT_LEN],
) -> Vec<u8> {
    let mut aad = Vec::with_capacity(
        ML_KEM_768_CONTEXT.len() + 8 + 32 + neo_cryptography::pqc::ML_KEM_768_CIPHERTEXT_LEN,
    );
    aad.extend_from_slice(ML_KEM_768_CONTEXT);
    aad.extend_from_slice(&epoch_id.to_le_bytes());
    aad.extend_from_slice(tx_hash);
    aad.extend_from_slice(kem_ct);
    aad
}

#[cfg(test)]
mod tests;
