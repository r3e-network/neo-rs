use super::super::helpers::invocation_script_from_signature;
use super::super::{BlockData, ConsensusEvent, ConsensusService};
use crate::context::ConsensusState;
use crate::messages::ConsensusPayload;
use crate::{ConsensusError, ConsensusResult};
use tracing::{debug, info, warn};

impl ConsensusService {
    /// Handles Commit message
    #[tracing::instrument(name = "consensus_commit", skip(self, payload), fields(block_index = self.context.block_index, view = payload.view_number, validator = payload.validator_index))]
    pub(in crate::service) fn on_commit(
        &mut self,
        payload: &ConsensusPayload,
    ) -> ConsensusResult<()> {
        if payload.block_index != self.context.block_index {
            return Ok(());
        }

        // C# `CommitPayloads[idx] != null`: a validator has a single commit slot
        // across all views for a height (either accepted or pending proposal verification).
        if self.context.commits.contains_key(&payload.validator_index)
            || self.pending_commits.contains_key(&payload.validator_index)
        {
            return Err(ConsensusError::AlreadyReceived(payload.validator_index));
        }

        debug!(
            block_index = self.context.block_index,
            validator = payload.validator_index,
            "Received Commit"
        );

        // SECURITY: A valid Commit always carries a 64-byte signature (the validator's
        // signature over the block's sign data). Empty data would allow a malicious
        // validator to inject fake commits that count toward the M-of-N threshold.
        //
        // C# v3.11.3 `Commit.Deserialize` reads exactly 64 bytes and ignores any
        // trailing bytes (`ConsensusMessage.DeserializeFrom` does not check for a
        // fully consumed buffer). Mirror that: shorter data is rejected, longer data
        // contributes only its first 64 bytes. The payload witness is still verified
        // over the original, untruncated bytes.
        if payload.data.len() < 64 {
            return Err(ConsensusError::InvalidSignatureLength {
                expected: 64,
                got: payload.data.len(),
            });
        }
        let commit_signature = payload.data[..64].to_vec();

        // Verify the ExtensiblePayload witness signature for **every** commit,
        // regardless of view. C# authenticates the payload in `OnConsensusPayload`
        // before dispatching; doing it only for current-view commits allows any peer
        // to forge a Commit under another validator's index. Because the per-index
        // commit slot is first-writer-wins (`commits.contains_key` above), a forged
        // off-view Commit permanently suppresses that validator's real Commit and
        // can stall the round indefinitely.
        self.verify_payload_signature(payload, "Commit")?;
        self.context
            .update_last_seen_message(payload.validator_index, payload.block_index);

        let is_current_view = payload.view_number == self.context.view_number;
        if !is_current_view {
            // Store off-view commit as recovery evidence. The witness signature
            // has already been verified above, which proves this validator sent
            // this payload. We cannot verify the block-hash signature without
            // that view's proposed block hash, so we store the raw signature for
            // recovery relay and skip the block-hash verification and check_commits.
            self.record_commit(payload, commit_signature)?;
            return Ok(());
        }

        // SECURITY: For current-view commits we must have a proposed block hash to
        // verify the commit signature against. Without it, we cannot authenticate
        // the signature and must reject the commit to prevent unverified commits
        // from counting toward the M-of-N threshold.
        let Some(block_hash) = self.context.proposed_block_hash else {
            // C# stores the payload and re-verifies it once the header is
            // known. Keep the witness-verified commit (the 64-byte block
            // signature is checked when the proposal arrives).
            self.pending_commits.insert(
                payload.validator_index,
                (
                    payload.view_number,
                    commit_signature,
                    invocation_script_from_signature(&payload.witness),
                ),
            );
            self.context
                .pending_commit_views
                .insert(payload.validator_index, payload.view_number);
            self.context.extend_timer_by_factor(self.now_ms(), 4);
            debug!(
                validator = payload.validator_index,
                "Commit buffered until the proposal block hash is available"
            );
            return Ok(());
        };

        // dBFT commit signature is a signature over block.GetSignData(network).
        let block_sign_data = self.block_sign_data(&block_hash);

        // Verify the commit signature over the block hash.
        if !self.verify_signature(&block_sign_data, &commit_signature, payload.validator_index) {
            warn!(
                validator = payload.validator_index,
                "Commit signature verification failed"
            );
            return Err(ConsensusError::signature_failed("Commit signature invalid"));
        }

        // Add the commit (signature is in the payload data) and extend the timer
        // only after block-hash signature verification and commit insertion succeed.
        self.record_commit(payload, commit_signature)?;
        self.context.extend_timer_by_factor(self.now_ms(), 4);

        self.check_commits()?;

        Ok(())
    }

    /// Records a verified commit in the context: the 64-byte block signature
    /// goes into the commit map and the invocation script of the (validated,
    /// non-empty) payload witness beside it.
    fn record_commit(
        &mut self,
        payload: &ConsensusPayload,
        signature: Vec<u8>,
    ) -> ConsensusResult<()> {
        self.context
            .add_commit(payload.validator_index, payload.view_number, signature)?;
        self.context.commit_invocations.insert(
            payload.validator_index,
            invocation_script_from_signature(&payload.witness),
        );
        Ok(())
    }

    /// Re-verifies commits recorded in earlier or future views whose view now matches the active view.
    ///
    /// Mirrors C# `ReconcilePreProposalPayloads`: once a `PrepareRequest` installs `proposed_block_hash`,
    /// any stored commit matching `context.view_number` that fails verification against that block hash
    /// is evicted.
    pub(in crate::service) fn reconcile_current_view_commits(&mut self) {
        let Some(block_hash) = self.context.proposed_block_hash else {
            return;
        };
        let block_sign_data = self.block_sign_data(&block_hash);
        let invalid: Vec<u8> = self
            .context
            .commits
            .iter()
            .filter_map(|(&validator_index, signature)| {
                (self
                    .context
                    .commit_view_numbers
                    .get(&validator_index)
                    .copied()
                    == Some(self.context.view_number)
                    && !self.verify_signature(&block_sign_data, signature, validator_index))
                .then_some(validator_index)
            })
            .collect();
        for validator_index in invalid {
            warn!(
                validator = validator_index,
                view = self.context.view_number,
                "Pre-proposal commit for current view failed block-hash signature verification"
            );
            self.context.commits.remove(&validator_index);
            self.context.commit_view_numbers.remove(&validator_index);
            self.context.commit_invocations.remove(&validator_index);
        }
    }

    /// Re-verifies commits that arrived before the proposal hash was known.
    ///
    /// Called after a `PrepareRequest` installs `proposed_block_hash`. This is
    /// the Rust equivalent of C#'s deferred commit verification; it lets a
    /// restarted or late-joining validator finalize the current round instead
    /// of discarding the commits it already received.
    pub(in crate::service) fn promote_pending_commits(&mut self) -> ConsensusResult<()> {
        let Some(block_hash) = self.context.proposed_block_hash else {
            return Ok(());
        };
        let pending = std::mem::take(&mut self.pending_commits);
        self.context.pending_commit_views.clear();
        if pending.is_empty() {
            return Ok(());
        }

        let block_sign_data = self.block_sign_data(&block_hash);

        for (validator_index, (view_number, signature, invocation)) in pending {
            if view_number != self.context.view_number {
                continue;
            }
            if !self.verify_signature(&block_sign_data, &signature, validator_index) {
                warn!(
                    validator = validator_index,
                    "Buffered commit failed block-hash signature verification"
                );
                continue;
            }
            match self
                .context
                .add_commit(validator_index, view_number, signature)
            {
                Ok(()) => {
                    self.context
                        .commit_invocations
                        .insert(validator_index, invocation);
                    self.context.extend_timer_by_factor(self.now_ms(), 4);
                }
                Err(ConsensusError::AlreadyReceived(_)) => {}
                Err(error) => {
                    warn!(validator = validator_index, %error, "Failed to promote buffered commit");
                }
            }
        }

        self.check_commits()
    }

    /// Checks if we have enough commits to finalize the block
    pub(in crate::service) fn check_commits(&mut self) -> ConsensusResult<()> {
        if !self.context.has_enough_commits() {
            // A pending finalization whose quorum disappeared (e.g. commits were
            // purged as invalid) must not pin the round forever.
            self.finalization_pending = false;
            return Ok(());
        }

        // SECURITY/LIVENESS: `Committed` is only recorded *after* the
        // `BlockCommitted` event was published (see below), so it is a reliable
        // "finalization already delivered" flag. Recording it earlier made a
        // single failed publication permanently suppress every retry.
        if self.context.state == ConsensusState::Committed {
            return Ok(());
        }

        let Some(block_hash) = self.context.proposed_block_hash else {
            warn!(
                block_index = self.context.block_index,
                commits = self.context.commits.len(),
                "Enough commits but no verified proposal hash; withholding BlockCommitted"
            );
            return Ok(());
        };

        // SECURITY: Re-verify current-view commit signatures against the proposed
        // block hash, leaving commits from earlier views intact as recovery
        // evidence. Without filtering by view number, earlier-view commits fail
        // against the current view's block hash (which depends on view_number via
        // header/primary), falsely purging valid recovery evidence.
        let block_sign_data = self.block_sign_data(&block_hash);

        let mut purged_count = 0;
        let current_view = self.context.view_number;
        let invalid_commits: Vec<u8> = self
            .context
            .commits
            .iter()
            .filter(|&(validator_index, signature)| {
                self.context
                    .commit_view_numbers
                    .get(validator_index)
                    .copied()
                    == Some(current_view)
                    && !self.verify_signature(&block_sign_data, signature, *validator_index)
            })
            .map(|(&validator_index, _)| validator_index)
            .collect();

        for validator_index in invalid_commits {
            warn!(
                block_index = self.context.block_index,
                validator = validator_index,
                "Purged commit with invalid block-hash signature"
            );
            self.context.commits.remove(&validator_index);
            self.context.commit_view_numbers.remove(&validator_index);
            self.context.commit_invocations.remove(&validator_index);
            purged_count += 1;
        }

        if purged_count > 0 {
            warn!(
                block_index = self.context.block_index,
                purged = purged_count,
                remaining = self.context.commits.len(),
                "Purged commits with invalid block-hash signatures"
            );
            // After purging, check if we still have enough commits
            if !self.context.has_enough_commits() {
                self.finalization_pending = false;
                return Ok(());
            }
        }

        // C# refuses to assemble a block before every proposed transaction is
        // locally present (`TransactionHashes.All(p => Transactions.ContainsKey(p))`).
        // Without this gate a node that received M commits but not the payloads
        // would emit BlockCommitted for a block it cannot construct.
        if !self.context.proposed_tx_hashes.is_empty() && !self.context.transactions_available {
            warn!(
                block_index = self.context.block_index,
                commits = self.context.commits.len(),
                "Enough commits but proposed transactions are not available; withholding BlockCommitted"
            );
            return Ok(());
        }

        // We have enough commits - block is finalized!
        info!(
            block_index = self.context.block_index,
            commits = self.context.commits.len(),
            "Block committed! Preparing block data for assembly..."
        );

        // Prepare block data for upper layer to assemble the final Block structure
        let block_data = self.prepare_block_data()?;

        // Publication is not atomic: the event channel is bounded, so
        // `try_send` fails while the consumer is behind. Keep the round in a
        // pending-finalization state and only record `Committed` once the event
        // is really delivered; otherwise the failure would silently drop the
        // finalized block for the rest of the round (every later quorum check
        // would see `Committed` and return immediately).
        self.finalization_pending = true;
        self.send_event(ConsensusEvent::BlockCommitted {
            block_index: self.context.block_index,
            block_hash,
            block_data,
        })?;
        self.finalization_pending = false;
        self.context.state = ConsensusState::Committed;

        self.running = false;

        Ok(())
    }

    /// Prepares block data for assembly by upper layers.
    ///
    /// This matches C# `DBFTPlugin`'s `CreateBlock()` preparation logic:
    /// 1. Collect M commit signatures from validators
    /// 2. Gather all metadata needed for block construction
    /// 3. Return structured data for upper layer to build Block + multi-sig witness
    ///
    /// The upper layer (neo-node) will:
    /// - Build multi-sig witness from signatures + validator pubkeys
    /// - Fetch actual transactions from mempool
    /// - Construct complete Block structure with header + transactions + witness
    /// - Calculate merkle root and finalize the block
    ///
    /// # Returns
    /// * `Ok(BlockData)` - Complete data for block assembly
    /// * `Err(ConsensusError)` - If data preparation fails
    fn prepare_block_data(&self) -> ConsensusResult<BlockData> {
        // Get validator public keys for multi-sig witness
        let validator_pubkeys: Vec<neo_cryptography::ECPoint> = self
            .context
            .validators
            .iter()
            .map(|v| v.public_key.clone())
            .collect();

        // Calculate M (required signatures for consensus)
        let m = self.context.m();

        // Collect commit signatures in validator index order
        let mut signatures: Vec<(u8, Vec<u8>)> = self.context.collect_commit_signatures();
        signatures.sort_by_key(|(idx, _)| *idx);

        if signatures.len() < m {
            return Err(ConsensusError::InsufficientSignatures {
                required: m,
                got: signatures.len(),
            });
        }

        info!(
            block_index = self.context.block_index,
            signatures = signatures.len(),
            required = m,
            validators = validator_pubkeys.len(),
            tx_count = self.context.proposed_tx_hashes.len(),
            "Block data prepared for assembly"
        );

        Ok(BlockData {
            version: self.context.version,
            block_index: self.context.block_index,
            timestamp: self.context.proposed_timestamp,
            nonce: self.context.nonce,
            primary_index: self.context.primary_index(),
            next_consensus: self.context.next_consensus_address(),
            transaction_hashes: self.context.proposed_tx_hashes.clone(),
            signatures,
            validator_pubkeys,
            required_signatures: m,
            commit_persistence: self.context.commit_persistence_permit()?,
        })
    }
}
