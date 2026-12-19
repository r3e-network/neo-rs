//! Attestation-bound ephemeral epoch key release (`EpochKeyGrant`).
//!
//! Replaces static plaintext `committee_epoch_key_hex` in TOML configs with an
//! in-memory cryptographic handshake:
//!
//! 1. Joining TEE generates an ephemeral P-256 ECDH keypair in RAM and binds
//!    `SHA256(ephemeral_pubkey_uncompressed)` into `report_data[0..32]` of its
//!    hardware attestation quote.
//! 2. Peer committee node validates the evidence against [`TeeEvidencePolicy`]
//!    (requiring hardware + verified vendor chain + matching `report_data`) and
//!    seals the 32-byte epoch key using `ECDH-P256 -> HKDF-SHA256 -> AES-256-GCM`
//!    with `(epoch_id || recipient_pubkey)` as AAD.
//! 3. Joining TEE decrypts the secret directly into `Zeroizing<[u8; 32]>` RAM
//!    (never written to disk or configuration files).
//!
//! Written in 100% safe Rust (`#![forbid(unsafe_code)]`) reusing workspace
//! `ring`, `hkdf`, `sha2`, and `aes-gcm`.

#![forbid(unsafe_code)]

use aes_gcm::aead::{Aead, KeyInit, Payload};
use aes_gcm::{Aes256Gcm, Nonce};
use hkdf::Hkdf;
use ring::agreement::{self, EphemeralPrivateKey, UnparsedPublicKey};
use ring::rand::{SecureRandom, SystemRandom};
use serde::{Deserialize, Serialize};
use sha2::Sha256;
use zeroize::Zeroizing;

use crate::tee::error::{TeeError, TeeResult};
use crate::tee::providers::{TeeEvidencePolicy, TeeProvider};

const HKDF_INFO_PREFIX: &[u8] = b"neo-rs/tee-epoch-grant/v1";

/// Encrypted epoch key envelope delivered to an attested joining TEE node.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EpochKeyGrant {
    /// Epoch identifier bound into HKDF info and AEAD AAD.
    pub epoch_id: u64,
    /// Sender's ephemeral uncompressed P-256 public key (65 bytes).
    pub sender_ephemeral_pubkey: Vec<u8>,
    /// Intended recipient's uncompressed P-256 public key (65 bytes).
    pub recipient_ephemeral_pubkey: Vec<u8>,
    /// 96-bit AES-256-GCM nonce.
    pub nonce: [u8; 12],
    /// Ciphertext plus 16-byte GCM authentication tag.
    pub ciphertext: Vec<u8>,
}

/// Ephemeral in-memory P-256 ECDH receiver keypair for a joining TEE node.
pub struct EphemeralGrantReceiver {
    priv_key: EphemeralPrivateKey,
    pub_key: [u8; 65],
}

impl std::fmt::Debug for EphemeralGrantReceiver {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("EphemeralGrantReceiver")
            .field("pubkey_len", &self.pub_key.len())
            .finish_non_exhaustive()
    }
}

impl EphemeralGrantReceiver {
    /// Generates a fresh ephemeral P-256 ECDH keypair strictly in RAM.
    pub fn generate() -> TeeResult<Self> {
        let rng = SystemRandom::new();
        let priv_key =
            EphemeralPrivateKey::generate(&agreement::ECDH_P256, &rng).map_err(|_| {
                TeeError::CryptoError("failed to generate ephemeral P-256 ECDH keypair".to_string())
            })?;
        let pub_bytes = priv_key.compute_public_key().map_err(|_| {
            TeeError::CryptoError("failed to derive ephemeral P-256 public key".to_string())
        })?;
        let pub_key: [u8; 65] = pub_bytes
            .as_ref()
            .try_into()
            .map_err(|_| TeeError::CryptoError("unexpected P-256 public key length".to_string()))?;
        Ok(Self { priv_key, pub_key })
    }

    /// Returns the uncompressed 65-byte ephemeral public key to share with peers.
    #[must_use]
    pub const fn public_key_uncompressed(&self) -> &[u8; 65] {
        &self.pub_key
    }

    /// Computes the 64-byte `report_data` challenge binding this ephemeral key
    /// (`SHA256(pubkey) || 0u8[32]`).
    #[must_use]
    pub fn bound_report_data(&self) -> [u8; 64] {
        let digest = neo_cryptography::Crypto::sha256(&self.pub_key);
        let mut out = [0u8; 64];
        out[..32].copy_from_slice(&digest);
        out
    }

    /// Consumes the ephemeral private key and decrypts `grant` into `Zeroizing<[u8; 32]>`.
    pub fn open_grant(self, grant: &EpochKeyGrant) -> TeeResult<Zeroizing<[u8; 32]>> {
        if grant.recipient_ephemeral_pubkey != self.pub_key {
            return Err(TeeError::AttestationFailed(
                "EpochKeyGrant recipient public key does not match this receiver".to_string(),
            ));
        }
        let sender_pk =
            UnparsedPublicKey::new(&agreement::ECDH_P256, &grant.sender_ephemeral_pubkey);
        let derived_key = agreement::agree_ephemeral(self.priv_key, &sender_pk, |shared| {
            derive_grant_aead_key(shared, grant.epoch_id)
        })
        .map_err(|_| TeeError::CryptoError("ECDH-P256 agreement failed".to_string()))?;

        let aad = build_grant_aad(grant.epoch_id, &grant.recipient_ephemeral_pubkey);
        let cipher = Aes256Gcm::new_from_slice(&*derived_key)
            .map_err(|_| TeeError::CryptoError("invalid AES-256-GCM key length".to_string()))?;
        let plaintext = Zeroizing::new(
            cipher
                .decrypt(
                    Nonce::from_slice(&grant.nonce),
                    Payload {
                        msg: &grant.ciphertext,
                        aad: &aad,
                    },
                )
                .map_err(|_| {
                    TeeError::CryptoError("EpochKeyGrant AES-256-GCM decryption failed".to_string())
                })?,
        );
        let secret: [u8; 32] = plaintext.as_slice().try_into().map_err(|_| {
            TeeError::CryptoError("decrypted epoch key must be exactly 32 bytes".to_string())
        })?;
        Ok(Zeroizing::new(secret))
    }
}

/// Verifies a joining node's hardware attestation strictly against `policy` and
/// the SHA-256 binding to `recipient_ephemeral_pubkey`, then seals `epoch_key`
/// for in-memory delivery.
pub fn seal_epoch_key_for_attested_peer(
    provider: &dyn TeeProvider,
    evidence: &[u8],
    policy: &TeeEvidencePolicy,
    recipient_ephemeral_pubkey: &[u8; 65],
    epoch_id: u64,
    epoch_key: &[u8; 32],
) -> TeeResult<EpochKeyGrant> {
    let mut expected_report_data = [0u8; 64];
    expected_report_data[..32].copy_from_slice(&neo_cryptography::Crypto::sha256(
        recipient_ephemeral_pubkey,
    ));

    let mut bound_policy = policy.clone();
    bound_policy.expected_report_data = Some(expected_report_data.to_vec());
    let _verified = provider.verify_evidence(evidence, &bound_policy)?;

    let rng = SystemRandom::new();
    let sender_priv = EphemeralPrivateKey::generate(&agreement::ECDH_P256, &rng).map_err(|_| {
        TeeError::CryptoError("failed to generate sender ephemeral P-256 keypair".to_string())
    })?;
    let sender_pub = sender_priv
        .compute_public_key()
        .map_err(|_| TeeError::CryptoError("failed to compute sender public key".to_string()))?
        .as_ref()
        .to_vec();
    let peer_pk = UnparsedPublicKey::new(&agreement::ECDH_P256, recipient_ephemeral_pubkey);
    let derived_key = agreement::agree_ephemeral(sender_priv, &peer_pk, |shared| {
        derive_grant_aead_key(shared, epoch_id)
    })
    .map_err(|_| TeeError::CryptoError("ECDH-P256 agreement failed".to_string()))?;

    let mut nonce = [0u8; 12];
    rng.fill(&mut nonce)
        .map_err(|_| TeeError::CryptoError("failed to generate GCM nonce".to_string()))?;
    let aad = build_grant_aad(epoch_id, recipient_ephemeral_pubkey);
    let cipher = Aes256Gcm::new_from_slice(&*derived_key)
        .map_err(|_| TeeError::CryptoError("invalid AES-256-GCM key length".to_string()))?;
    let ciphertext = cipher
        .encrypt(
            Nonce::from_slice(&nonce),
            Payload {
                msg: epoch_key.as_slice(),
                aad: &aad,
            },
        )
        .map_err(|_| {
            TeeError::CryptoError("EpochKeyGrant AES-256-GCM encryption failed".to_string())
        })?;

    Ok(EpochKeyGrant {
        epoch_id,
        sender_ephemeral_pubkey: sender_pub,
        recipient_ephemeral_pubkey: recipient_ephemeral_pubkey.to_vec(),
        nonce,
        ciphertext,
    })
}

fn derive_grant_aead_key(shared_secret: &[u8], epoch_id: u64) -> Zeroizing<[u8; 32]> {
    let hk = Hkdf::<Sha256>::new(Some(&epoch_id.to_be_bytes()), shared_secret);
    let mut okm = Zeroizing::new([0u8; 32]);
    hk.expand(HKDF_INFO_PREFIX, &mut *okm)
        .expect("32-byte HKDF output is valid");
    okm
}

fn build_grant_aad(epoch_id: u64, recipient_pubkey: &[u8]) -> Vec<u8> {
    let mut aad = Vec::with_capacity(HKDF_INFO_PREFIX.len() + 8 + recipient_pubkey.len());
    aad.extend_from_slice(HKDF_INFO_PREFIX);
    aad.extend_from_slice(&epoch_id.to_be_bytes());
    aad.extend_from_slice(recipient_pubkey);
    aad
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tee::providers::AmdSevSnpProvider;
    use crate::tee::providers::amd_sev_snp::SEV_SNP_REPORT_LEN;
    use crate::tee::providers::chain_verifier::AmdSevSnpChainVerifier;
    use ring::signature::{ECDSA_P384_SHA384_FIXED_SIGNING, EcdsaKeyPair};
    use std::sync::Arc;

    fn signed_snp_provider_and_report(report_data: &[u8; 64]) -> (AmdSevSnpProvider, Vec<u8>) {
        let ark_der = include_bytes!("providers/amd_test_fixtures/ark.der").to_vec();
        let ask_der = include_bytes!("providers/amd_test_fixtures/ask.der").to_vec();
        let vcek_der = include_bytes!("providers/amd_test_fixtures/vcek.der").to_vec();
        let vcek_pkcs8 = include_bytes!("providers/amd_test_fixtures/vcek_pkcs8.der");

        let rng = SystemRandom::new();
        let signer =
            EcdsaKeyPair::from_pkcs8(&ECDSA_P384_SHA384_FIXED_SIGNING, vcek_pkcs8, &rng).unwrap();
        let mut report = vec![0u8; SEV_SNP_REPORT_LEN];
        report[0..4].copy_from_slice(&2u32.to_le_bytes());
        report[4..8].copy_from_slice(&3u32.to_le_bytes());
        report[52..56].copy_from_slice(&1u32.to_le_bytes());
        report[80..144].copy_from_slice(report_data);
        report[144..192].fill(0x42);
        let sig = signer.sign(&rng, &report[0..672]).unwrap();
        for i in 0..48 {
            report[672 + i] = sig.as_ref()[47 - i];
            report[744 + i] = sig.as_ref()[95 - i];
        }
        let provider = AmdSevSnpProvider::new().with_chain_verifier(Arc::new(
            AmdSevSnpChainVerifier::new(ark_der, ask_der, vcek_der),
        ));
        (provider, report)
    }

    #[test]
    fn epoch_key_grant_binds_to_verified_attestation_and_fails_closed() {
        let receiver = EphemeralGrantReceiver::generate().unwrap();
        let report_data = receiver.bound_report_data();
        let (provider, report) = signed_snp_provider_and_report(&report_data);
        let secret = [0xC3u8; 32];

        let policy = TeeEvidencePolicy {
            expected_primary_measurement: Some(vec![0x42; 48]),
            min_svn: Some(3),
            ..TeeEvidencePolicy::default()
        };
        let grant = seal_epoch_key_for_attested_peer(
            &provider,
            &report,
            &policy,
            receiver.public_key_uncompressed(),
            9,
            &secret,
        )
        .expect("attested grant seals");

        // Mismatched ephemeral key must be refused (prevents MITM quote replay).
        let other = EphemeralGrantReceiver::generate().unwrap();
        assert!(
            seal_epoch_key_for_attested_peer(
                &provider,
                &report,
                &policy,
                other.public_key_uncompressed(),
                9,
                &secret,
            )
            .is_err()
        );

        // Tampered epoch_id AAD fails decryption.
        let mut wrong_epoch = grant.clone();
        wrong_epoch.epoch_id = 10;
        assert!(other.open_grant(&wrong_epoch).is_err());

        // Intended attested receiver unseals exact epoch key in RAM.
        let opened = receiver.open_grant(&grant).expect("receiver opens grant");
        assert_eq!(*opened, secret);
    }
}
