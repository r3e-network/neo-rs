use crate::context::{ConsensusContext, ValidatorInfo};
use crate::{ConsensusError, ConsensusResult, ConsensusSigner};
use std::path::Path;
use std::sync::Arc;

use super::ConsensusService;

impl ConsensusService {
    /// Returns our validator index, or an error if we're not a validator.
    /// This is a safe alternative to `my_index.unwrap()` for production code.
    #[inline]
    pub(super) fn my_index(&self) -> ConsensusResult<u8> {
        self.context.my_index.ok_or(ConsensusError::NotValidator)
    }

    /// Returns the current context (for testing/debugging)
    #[must_use]
    pub const fn context(&self) -> &ConsensusContext {
        &self.context
    }

    /// First local millisecond at which a pending primary proposal is due.
    /// The context uses a strict timeout, so equality is still too early.
    #[must_use]
    pub fn primary_deadline_ms(&self) -> Option<u64> {
        let ctx = &self.context;
        if !self.running || self.finalization_pending || !self.primary_proposal_pending() {
            return None;
        }
        ctx.view_start_time
            .checked_add(ctx.get_timeout())?
            .checked_add(1)
    }

    pub(super) fn primary_proposal_pending(&self) -> bool {
        self.context.is_primary()
            && !self.context.proposal_requested()
            && !self.context.prepare_request_received
            && !self.context.has_sent_commit()
            && !self.context.view_changing()
    }

    /// Records a transaction this validator rejected during proposal checking.
    ///
    /// The hash is included in this node's next `ChangeView(TxInvalid/
    /// TxRejectedByPolicy)` so the network can converge on skipping it.
    pub fn record_rejected_transaction(&mut self, hash: neo_primitives::UInt256) {
        if let Some(index) = self.context.my_index {
            // The per-validator budget applies to this node as well; it is only
            // reachable with far more rejected transactions than a block holds.
            let _ = self.context.record_rejected_hashes(index, &[hash]);
        }
    }

    /// Updates the validator set and local validator index.
    ///
    /// Remaps `last_seen_messages` by validator public key so newly elected
    /// validators never inherit stale liveness from outgoing validators who
    /// previously occupied the same index (matching C# `Dictionary<ECPoint, uint>`).
    pub fn update_validators(&mut self, validators: Vec<ValidatorInfo>, my_index: Option<u8>) {
        assert!(
            validators.len() <= crate::context::MAX_VALIDATORS,
            "validator count {} exceeds MAX_VALIDATORS ({})",
            validators.len(),
            crate::context::MAX_VALIDATORS
        );
        if !self.context.last_seen_messages.is_empty() {
            let previous_by_pubkey: std::collections::HashMap<&[u8], u32> = self
                .context
                .validators
                .iter()
                .filter_map(|v| {
                    self.context
                        .last_seen_messages
                        .get(&v.index)
                        .map(|&height| (v.public_key.as_bytes(), height))
                })
                .collect();
            let default_height = self.context.block_index.saturating_sub(1);
            let mut remapped = std::collections::HashMap::with_capacity(validators.len());
            for v in &validators {
                let height = previous_by_pubkey
                    .get(v.public_key.as_bytes())
                    .copied()
                    .unwrap_or(default_height);
                remapped.insert(v.index, height);
            }
            if let Some(idx) = my_index {
                remapped.insert(idx, self.context.block_index);
            }
            self.context.last_seen_messages = remapped;
        }
        self.context.validators = validators;
        self.context.my_index = my_index;
    }

    /// Sets the expected block time (in milliseconds) for timeout calculations.
    pub fn set_expected_block_time(&mut self, expected_block_time_ms: u64) {
        self.context.expected_block_time = if expected_block_time_ms > 0 {
            expected_block_time_ms
        } else {
            crate::context::DEFAULT_BLOCK_TIME_MS
        };
    }

    /// Sets the protocol limit for transactions in a proposed block.
    pub fn set_max_transactions_per_block(&mut self, max_transactions: usize) {
        self.context.max_transactions_per_block = max_transactions;
    }

    /// Supplies the parent block's timestamp so `PrepareRequest` timestamps can be
    /// validated against it (C# compares against `context.PrevHeader.Timestamp`).
    /// Leaving it at `0` disables the lower-bound check.
    pub fn set_prev_timestamp(&mut self, prev_timestamp_ms: u64) {
        self.context.prev_timestamp = prev_timestamp_ms;
    }

    /// Configures the `NextConsensus` script hash for the current block header
    /// when a committee rotation occurs on persist.
    pub fn set_next_consensus(&mut self, next_consensus: neo_primitives::UInt160) {
        self.context.next_consensus = Some(next_consensus);
    }

    /// Updates the test-only private key used by consensus unit tests.
    #[cfg(test)]
    pub fn set_private_key(&mut self, private_key: Vec<u8>) {
        self.private_key = zeroize::Zeroizing::new(private_key);
    }

    /// Updates the signer used for consensus messages.
    pub fn set_signer(&mut self, signer: Option<Arc<dyn ConsensusSigner>>) {
        self.signer = signer;
    }

    /// Persists the current consensus context to disk for recovery.
    pub fn save_context(&self, path: &Path) -> ConsensusResult<()> {
        self.context.save(path)
    }

    /// Returns the network magic number this service is configured for.
    #[must_use]
    pub const fn network(&self) -> u32 {
        self.network
    }

    /// Returns whether the service is running
    #[must_use]
    pub const fn is_running(&self) -> bool {
        self.running
    }

    /// Returns whether a RecoveryMessage is currently being replayed.
    #[must_use]
    pub const fn is_recovering(&self) -> bool {
        self.is_recovering
    }
}
