//! Ciphertext-only privacy relay envelopes and `t-of-n` threshold share collector.
//!
//! Designed for validator-to-validator forwarding of encrypted mempool entries
//! and per-epoch [`EpochKeyShare`] distribution without ever placing plaintext
//! transactions on the wire.

use super::crypto::{CommitteeEpochKey, MempoolCiphertext};
use super::threshold::EpochKeyShare;
use crate::tee::error::{TeeError, TeeResult};
use neo_primitives::random;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fmt;
use zeroize::Zeroizing;

/// Hard cap for a relayed ciphertext envelope payload (matches `TeeMempool` cap).
pub(super) const MAX_RELAY_CIPHERTEXT_BYTES: usize = 1024 * 1024 + 4096;

/// Point-to-point ciphertext envelope forwarded from a backup/RPC node to the Primary.
///
/// Carries only the [`MempoolCiphertext`] wire bytes and metadata required for
/// admission checks; plaintext transaction bytes never enter this struct.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PrivacyRelayEnvelope {
    /// Claimed transaction hash bound as AEAD associated data.
    pub tx_hash: [u8; 32],
    /// Raw encoded [`MempoolCiphertext`] envelope bytes.
    pub ciphertext: Vec<u8>,
    /// Declared network fee (stroops/datoshi).
    pub network_fee: i64,
    /// Declared system fee (stroops/datoshi).
    pub system_fee: i64,
    /// First signer script hash (20 bytes).
    pub sender: [u8; 20],
    /// Validator index that originally accepted the encrypted intake.
    pub origin_validator_index: u16,
}

impl PrivacyRelayEnvelope {
    /// Validates envelope framing and size limits before pool admission.
    pub fn validate(&self) -> TeeResult<()> {
        if self.ciphertext.len() > MAX_RELAY_CIPHERTEXT_BYTES {
            return Err(TeeError::Other(format!(
                "relayed ciphertext ({} bytes) exceeds maximum {MAX_RELAY_CIPHERTEXT_BYTES}",
                self.ciphertext.len()
            )));
        }
        let _ = MempoolCiphertext::decode(&self.ciphertext)?;
        Ok(())
    }

    /// Serializes this envelope to canonical JSON bytes for relay transport.
    pub fn encode_bytes(&self) -> TeeResult<Vec<u8>> {
        self.validate()?;
        serde_json::to_vec(self).map_err(|err| TeeError::Other(err.to_string()))
    }

    /// Decodes and validates an envelope from relay transport bytes.
    pub fn decode_bytes(bytes: &[u8]) -> TeeResult<Self> {
        if bytes.len() > MAX_RELAY_CIPHERTEXT_BYTES.saturating_mul(4) {
            return Err(TeeError::Other(
                "relayed privacy envelope frame exceeds maximum size".to_string(),
            ));
        }
        let env: Self =
            serde_json::from_slice(bytes).map_err(|err| TeeError::Other(err.to_string()))?;
        env.validate()?;
        Ok(env)
    }
}

/// Directed committee share grant message sent from one validator to the Primary.
#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EpochShareGrant {
    /// Epoch identifier this share belongs to.
    pub epoch_id: u64,
    /// 1-based non-zero Shamir coordinate (`1..=total`).
    pub index: u8,
    /// Quorum threshold required to reconstruct the epoch key.
    pub threshold: u8,
    /// Total shares issued in this epoch.
    pub total: u8,
    /// Validator index sending this grant.
    pub sender_validator_index: u16,
    /// Validator index intended to receive this grant.
    pub target_validator_index: u16,
    /// Secret 32-byte share material (zeroized on drop, redacted in `Debug`).
    pub share_bytes: Zeroizing<[u8; 32]>,
}

impl fmt::Debug for EpochShareGrant {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("EpochShareGrant")
            .field("epoch_id", &self.epoch_id)
            .field("index", &self.index)
            .field("threshold", &self.threshold)
            .field("total", &self.total)
            .field("sender_validator_index", &self.sender_validator_index)
            .field("target_validator_index", &self.target_validator_index)
            .field("share_bytes", &"<redacted>")
            .finish()
    }
}

impl EpochShareGrant {
    /// Wraps an [`EpochKeyShare`] addressed from `sender` to `target`.
    pub fn from_share(
        share: &EpochKeyShare,
        sender_validator_index: u16,
        target_validator_index: u16,
    ) -> Self {
        Self {
            epoch_id: share.epoch_id,
            index: share.index,
            threshold: share.threshold,
            total: share.total,
            sender_validator_index,
            target_validator_index,
            share_bytes: share.value.clone(),
        }
    }

    /// Converts this grant back into an [`EpochKeyShare`], validating metadata.
    pub fn into_share(self) -> TeeResult<EpochKeyShare> {
        if self.threshold == 0
            || self.total == 0
            || self.threshold > self.total
            || self.index == 0
            || self.index > self.total
        {
            return Err(TeeError::Other(format!(
                "invalid epoch share grant metadata: index={} threshold={} total={}",
                self.index, self.threshold, self.total
            )));
        }
        Ok(EpochKeyShare {
            epoch_id: self.epoch_id,
            index: self.index,
            threshold: self.threshold,
            total: self.total,
            value: self.share_bytes,
        })
    }
}

/// Per-epoch quorum collector accumulating unique [`EpochKeyShare`] grants.
///
/// Rejects cross-epoch shares, mismatched threshold metadata, and duplicate
/// indices; returns `Ok(Some(CommitteeEpochKey))` as soon as `threshold`
/// distinct valid shares have been received.
#[derive(Debug)]
pub struct ThresholdShareCollector {
    epoch_id: u64,
    threshold: u8,
    total: u8,
    shares: BTreeMap<u8, EpochKeyShare>,
}

impl ThresholdShareCollector {
    /// Creates an empty collector expecting `(threshold, total)` shares for `epoch_id`.
    pub fn new(epoch_id: u64, threshold: u8, total: u8) -> TeeResult<Self> {
        if threshold == 0 || total == 0 || threshold > total {
            return Err(TeeError::Other(format!(
                "invalid collector threshold parameters: {threshold}/{total}"
            )));
        }
        Ok(Self {
            epoch_id,
            threshold,
            total,
            shares: BTreeMap::new(),
        })
    }

    /// Number of unique valid shares currently collected.
    pub fn collected_count(&self) -> usize {
        self.shares.len()
    }

    /// Ingests one directed [`EpochShareGrant`].
    ///
    /// Returns:
    /// - `Ok(Some(key))` once `collected_count() >= threshold`;
    /// - `Ok(None)` when the share was accepted but quorum is not yet reached;
    /// - `Err(_)` on cross-epoch, duplicate, or invalid-metadata grants.
    pub fn ingest_grant(&mut self, grant: EpochShareGrant) -> TeeResult<Option<CommitteeEpochKey>> {
        let share = grant.into_share()?;
        if share.epoch_id != self.epoch_id {
            return Err(TeeError::Other(format!(
                "cross-epoch share grant rejected: expected epoch {}, got {}",
                self.epoch_id, share.epoch_id
            )));
        }
        if share.threshold != self.threshold || share.total != self.total {
            return Err(TeeError::Other(
                "mismatched threshold/total metadata in share grant".to_string(),
            ));
        }
        if self.shares.contains_key(&share.index) {
            return Err(TeeError::Other(format!(
                "duplicate share index {} in epoch {}",
                share.index, self.epoch_id
            )));
        }
        self.shares.insert(share.index, share);
        if self.shares.len() >= usize::from(self.threshold) {
            let list: Vec<EpochKeyShare> = self.shares.values().cloned().collect();
            let key = CommitteeEpochKey::combine_shares(&list)?;
            Ok(Some(key))
        } else {
            Ok(None)
        }
    }

    /// Builds a random ephemeral placeholder key (used by tests to initialize
    /// encrypted pools prior to reconstructing the real quorum epoch key).
    pub fn random_placeholder_key(epoch_id: u64) -> CommitteeEpochKey {
        CommitteeEpochKey::from_secret(epoch_id, random::random_array::<32>())
    }
}
