use super::helpers::{compute_header_hash, compute_merkle_root};
use super::{ConsensusEvent, ConsensusService};
use crate::messages::PrepareRequestMessage;
use crate::{ConsensusMessageType, ConsensusResult};
use neo_primitives::UInt256;
use tracing::info;

impl ConsensusService {
    /// Initiates a block proposal (called when we're the primary)
    pub(super) fn initiate_proposal(&mut self, _timestamp: u64) -> ConsensusResult<()> {
        info!(
            block_index = self.context.block_index,
            view = self.context.view_number,
            "Initiating block proposal as primary"
        );

        // Request transactions from mempool
        self.send_event(ConsensusEvent::RequestTransactions {
            block_index: self.context.block_index,
            max_count: self.context.max_transactions_per_block,
        })?;

        Ok(())
    }

    /// Called when transactions are received from mempool
    pub fn on_transactions_received(&mut self, tx_hashes: Vec<UInt256>) -> ConsensusResult<()> {
        if !self.running {
            return Ok(());
        }
        if self.context.is_primary() {
            if self.context.prepare_request_received {
                // Recovered primary already broadcast its PrepareRequest in this view,
                // so skip proposal creation and allow confirmation of `proposed_tx_hashes`.
                if self.context.transactions_available {
                    return Ok(());
                }
            } else if !self.context.proposal_requested() {
                // A mempool callback is one-shot for each primary/view unless the
                // primary recovered with an unconfirmed PrepareRequest.
                return Ok(());
            }
        }
        let confirming_committed = self.context.prepare_request_received
            && self
                .context
                .has_sent_commit_for_view(self.context.view_number);
        if !confirming_committed && self.context.not_accepting_payloads_due_to_view_changing() {
            return Ok(());
        }

        if self.context.is_primary()
            && !self.context.prepare_request_received
            && !self.context.has_sent_commit()
        {
            // C# `MakePrepareRequest`: max(now, PrevHeader.Timestamp + 1).
            // Using the local clock alone lets a slightly-behind primary emit
            // a timestamp that every validator rejects as non-increasing.
            let timestamp = self
                .now_ms()
                .max(self.context.prev_timestamp.saturating_add(1));
            let nonce = self.next_nonce();
            let my_index = self.my_index()?;

            // Build, sign, compute hashes, and broadcast BEFORE mutating context
            // so a signing or channel error leaves no partial dirty round state.
            let msg = PrepareRequestMessage::new(
                self.context.block_index,
                self.context.view_number,
                my_index,
                self.context.version,
                self.context.prev_hash,
                timestamp,
                nonce,
                tx_hashes.clone(),
            );

            let payload =
                self.create_payload(ConsensusMessageType::PrepareRequest, msg.serialize())?;
            let prep_hash = self.dbft_payload_hash(&payload).ok();
            let prepare_request_invocation = (!payload.witness.is_empty())
                .then(|| super::helpers::invocation_script_from_signature(&payload.witness));
            let merkle_root = compute_merkle_root(&tx_hashes);
            let next_consensus = self.context.next_consensus_address();
            let proposed_block_hash = compute_header_hash(
                self.context.version,
                self.context.prev_hash,
                merkle_root,
                timestamp,
                nonce,
                self.context.block_index,
                self.context.primary_index(),
                next_consensus,
            );

            self.broadcast(payload)?;

            self.context.proposed_timestamp = timestamp;
            self.context.proposed_tx_hashes = tx_hashes;
            self.context.mark_transactions_available();
            self.context.nonce = nonce;
            if let Some(hash) = prep_hash {
                self.context.preparation_hash = Some(hash);
                self.context.purge_mismatched_prepare_responses(hash);
            }
            self.context.prepare_request_invocation = prepare_request_invocation;
            self.context.proposed_block_hash = Some(proposed_block_hash);
            self.context.prepare_request_received = true;
            self.context
                .change_timer(self.now_ms(), self.context.prepare_request_timeout());

            // Reconcile and verify pre-proposal commits against the newly installed block hash.
            self.reconcile_current_view_commits();
            self.promote_pending_commits()?;

            // The primary's own `PrepareRequest` is its preparation vote, so a
            // small validator set can already satisfy the quorum right here and
            // nothing else would ever trigger the check: with N=1, M=1 no
            // backup exists to send a `PrepareResponse`. Backups run the same
            // check from `on_prepare_request`.
            self.check_prepare_responses()?;
            self.check_commits()?;

            return Ok(());
        }

        if !self.context.prepare_request_received {
            return Ok(());
        }

        if self.context.proposed_tx_hashes.is_empty() {
            self.context.mark_transactions_available();
            if !self.context.is_primary() {
                self.send_prepare_response()?;
            }
            self.check_prepare_responses()?;
            self.check_commits()?;
            return Ok(());
        }

        let available: std::collections::HashSet<UInt256> = tx_hashes.into_iter().collect();
        let all_present = self
            .context
            .proposed_tx_hashes
            .iter()
            .all(|hash| available.contains(hash));
        if all_present {
            self.context.mark_transactions_available();
            if !self.context.is_primary() {
                self.send_prepare_response()?;
            }
            self.check_prepare_responses()?;
            self.check_commits()?;
        }

        Ok(())
    }
}
