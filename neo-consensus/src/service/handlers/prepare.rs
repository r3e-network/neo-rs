use super::super::ConsensusService;
use super::super::helpers::invocation_script_from_signature;
use super::super::helpers::{compute_header_hash, compute_merkle_root};
use crate::context::{ConsensusState, MAX_PREPARE_REQUEST_FUTURE_MS_FACTOR};
use crate::messages::{ConsensusPayload, PrepareRequestMessage, PrepareResponseMessage};
use crate::{ChangeViewReason, ConsensusError, ConsensusMessageType, ConsensusResult};
use tracing::{debug, info, warn};

impl ConsensusService {
    /// Handles `PrepareRequest` message
    #[tracing::instrument(name = "consensus_prepare_request", skip(self, payload), fields(block_index = self.context.block_index, view = payload.view_number, validator = payload.validator_index))]
    pub(in crate::service) fn on_prepare_request(
        &mut self,
        payload: &ConsensusPayload,
    ) -> ConsensusResult<()> {
        if self.context.not_accepting_payloads_due_to_view_changing() {
            return Ok(());
        }
        if payload.block_index != self.context.block_index {
            return Err(ConsensusError::WrongBlock {
                expected: self.context.block_index,
                got: payload.block_index,
            });
        }
        if payload.view_number != self.context.view_number {
            return Err(ConsensusError::InvalidView {
                expected: u32::from(self.context.view_number),
                actual: u32::from(payload.view_number),
            });
        }

        // Verify sender is the primary
        let expected_primary = self.context.primary_index();
        if payload.validator_index != expected_primary {
            return Err(ConsensusError::InvalidPrimary {
                expected: expected_primary,
                got: payload.validator_index,
            });
        }

        // Check if we already received a prepare request before expensive ECDSA.
        if self.context.prepare_request_received {
            return Err(ConsensusError::AlreadyReceived(payload.validator_index));
        }

        // Verify the primary's signature
        // SECURITY: Require non-empty witness and valid signature
        self.verify_payload_signature(payload, "PrepareRequest")?;
        self.context
            .update_last_seen_message(payload.validator_index, payload.block_index);

        info!(
            block_index = self.context.block_index,
            view = self.context.view_number,
            primary = payload.validator_index,
            "Received PrepareRequest"
        );

        let expected_primary = self.context.primary_index();
        let Ok(prepare_request) = PrepareRequestMessage::deserialize_body_bounded(
            &payload.data,
            payload.block_index,
            payload.view_number,
            payload.validator_index,
            self.context.max_transactions_per_block,
        )?
        else {
            warn!(
                validator = payload.validator_index,
                limit = self.context.max_transactions_per_block,
                "PrepareRequest rejected: exceeds MaxTransactionsPerBlock"
            );
            self.request_change_view(ChangeViewReason::BlockRejectedByPolicy, self.now_ms())?;
            return Ok(());
        };
        prepare_request.validate(expected_primary)?;

        // C# `OnPrepareRequestReceived` rejects a proposal that disagrees with the
        // block *we* are building; it never adopts the primary's values. Blindly
        // overwriting them lets a faulty/malicious primary make this node sign a
        // proposal built on the wrong parent.
        if prepare_request.version != self.context.version {
            warn!(
                validator = payload.validator_index,
                local_version = self.context.version,
                proposal_version = prepare_request.version,
                "PrepareRequest rejected: invalid block version"
            );
            self.request_change_view(ChangeViewReason::BlockRejectedByPolicy, self.now_ms())?;
            return Ok(());
        }
        if prepare_request.prev_hash != self.context.prev_hash {
            warn!(
                validator = payload.validator_index,
                expected = %self.context.prev_hash,
                proposal_prev_hash = %prepare_request.prev_hash,
                "PrepareRequest rejected: prev_hash does not match local block"
            );
            self.request_change_view(ChangeViewReason::BlockRejectedByPolicy, self.now_ms())?;
            return Ok(());
        }

        // C#: `if (message.TransactionHashes.Length > MaxTransactionsPerBlock)` -> `RequestChangeView(BlockRejectedByPolicy)`.
        if prepare_request.transaction_hashes.len() > self.context.max_transactions_per_block {
            warn!(
                validator = payload.validator_index,
                count = prepare_request.transaction_hashes.len(),
                limit = self.context.max_transactions_per_block,
                "PrepareRequest rejected: exceeds MaxTransactionsPerBlock"
            );
            self.request_change_view(ChangeViewReason::BlockRejectedByPolicy, self.now_ms())?;
            return Ok(());
        }

        // C#: `if (message.Timestamp <= context.PrevHeader.Timestamp ||
        //          message.Timestamp > now + 8 * MillisecondsPerBlock)` -> `RequestChangeView(BlockRejectedByPolicy)`.
        // The lower bound only applies when the caller supplied the parent
        // timestamp (`prev_timestamp != 0`).
        if self.context.prev_timestamp > 0
            && prepare_request.timestamp <= self.context.prev_timestamp
        {
            warn!(
                validator = payload.validator_index,
                timestamp = prepare_request.timestamp,
                prev_timestamp = self.context.prev_timestamp,
                "PrepareRequest rejected: timestamp not after parent block"
            );
            self.request_change_view(ChangeViewReason::BlockRejectedByPolicy, self.now_ms())?;
            return Ok(());
        }
        let now_ms = self.now_ms();
        let horizon = self
            .context
            .effective_block_time()
            .saturating_mul(MAX_PREPARE_REQUEST_FUTURE_MS_FACTOR);
        if prepare_request.timestamp > now_ms.saturating_add(horizon) {
            warn!(
                validator = payload.validator_index,
                timestamp = prepare_request.timestamp,
                now = now_ms,
                "PrepareRequest rejected: timestamp too far in the future"
            );
            self.request_change_view(ChangeViewReason::BlockRejectedByPolicy, self.now_ms())?;
            return Ok(());
        }

        // C# extends the timer after a valid PrepareRequest is accepted.
        self.context.extend_timer_by_factor(self.now_ms(), 2);

        // Mark prepare request as received and store proposal fields.
        self.context.prepare_request_received = true;
        // witness is guaranteed non-empty: the empty-witness guard above returns
        // an error before we reach this point.
        self.context.prepare_request_invocation =
            Some(invocation_script_from_signature(&payload.witness));
        self.context.proposed_timestamp = prepare_request.timestamp;
        self.context.nonce = prepare_request.nonce;
        self.context.transactions_available = prepare_request.transaction_hashes.is_empty();
        self.context.proposed_tx_hashes = prepare_request.transaction_hashes;

        // Cache PrepareRequest payload hash (ExtensiblePayload.Hash) for PrepareResponse.
        self.context.preparation_hash = Some(self.dbft_payload_hash(payload)?);
        if let Some(expected) = self.context.preparation_hash {
            // Drop buffered PrepareResponses that voted for a different hash
            // (early responses stored before this PrepareRequest arrived).
            let purged = self.context.purge_mismatched_prepare_responses(expected);
            if purged > 0 {
                warn!(
                    block_index = self.context.block_index,
                    purged_count = purged,
                    "Purged PrepareResponses with mismatched preparation_hash - possible primary equivocation"
                );
                // Match Neo C# v3.11.3 (`ReconcilePreProposalPayloads`) and NeoGo `dbft`:
                // log loudly for operator alerting when > f mismatched pre-proposal
                // responses are purged, while continuing to process the valid
                // `PrepareRequest` so consensus transitions match both reference clients.
                if purged > self.context.f() {
                    warn!(
                        block_index = self.context.block_index,
                        purged_count = purged,
                        f = self.context.f(),
                        "Purged > f conflicting PrepareResponses (possible primary equivocation); following C#/NeoGo reconciliation"
                    );
                }
            }
        }

        // Calculate block header hash from proposal data (for commit signatures).
        let merkle_root = compute_merkle_root(&self.context.proposed_tx_hashes);
        let next_consensus = self.context.next_consensus_address();
        let block_hash = compute_header_hash(
            self.context.version,
            self.context.prev_hash,
            merkle_root,
            self.context.proposed_timestamp,
            self.context.nonce,
            self.context.block_index,
            self.context.primary_index(),
            next_consensus,
        );
        self.context.proposed_block_hash = Some(block_hash);
        self.accepted_prepare = (!self.is_recovering).then_some((block_hash, now_ms));

        // Reconcile and verify pre-proposal commits against the newly installed
        // block hash before deciding whether to emit `PrepareResponse`, matching
        // Neo C# v3.11.3 (`ReconcilePreProposalPayloads` -> `CheckPrepareResponse`)
        // and NeoGo `dbft`. An invalid buffered self-commit must be evicted first,
        // and a valid same-view self-commit still allows our `PrepareResponse`
        // for the identical proposal (while earlier-view commits stay locked).
        self.reconcile_current_view_commits();
        self.promote_pending_commits()?;
        self.check_commits()?;

        // If there are no transactions and we are not already finalized, respond immediately.
        if self.context.proposed_tx_hashes.is_empty()
            && self.context.state != ConsensusState::Committed
        {
            self.send_prepare_response()?;
        }

        // Buffered early PrepareResponses may now form a quorum.
        self.check_prepare_responses()?;

        // Reconciled pre-proposal commits may already form M; ensure finalization is retried.
        self.check_commits()?;

        Ok(())
    }

    /// Handles `PrepareResponse` message
    pub(in crate::service) fn on_prepare_response(
        &mut self,
        payload: &ConsensusPayload,
    ) -> ConsensusResult<()> {
        if self.context.not_accepting_payloads_due_to_view_changing() {
            return Ok(());
        }
        if payload.block_index != self.context.block_index {
            return Err(ConsensusError::WrongBlock {
                expected: self.context.block_index,
                got: payload.block_index,
            });
        }
        if payload.view_number != self.context.view_number {
            return Err(ConsensusError::InvalidView {
                expected: u32::from(self.context.view_number),
                actual: u32::from(payload.view_number),
            });
        }

        // Check if we already have this response
        if self
            .context
            .prepare_responses
            .contains_key(&payload.validator_index)
        {
            return Err(ConsensusError::AlreadyReceived(payload.validator_index));
        }

        // Verify the payload signature BEFORE ignoring primary PrepareResponse so
        // forged payloads cannot refresh `last_seen_messages` liveness tracking.
        // SECURITY: Require non-empty witness and valid signature
        self.verify_payload_signature(payload, "PrepareResponse")?;
        self.context
            .update_last_seen_message(payload.validator_index, payload.block_index);

        // C# `if (message.ValidatorIndex == context.Block.PrimaryIndex) return;`:
        // the primary's preparation vote is its PrepareRequest, so any explicit
        // PrepareResponse signed by the primary is ignored unconditionally.
        if payload.validator_index == self.context.primary_index() {
            debug!(
                validator = payload.validator_index,
                "Ignoring primary PrepareResponse: its PrepareRequest occupies its slot"
            );
            return Ok(());
        }

        debug!(
            block_index = self.context.block_index,
            validator = payload.validator_index,
            "Received PrepareResponse"
        );

        let msg = PrepareResponseMessage::deserialize_body(
            &payload.data,
            payload.block_index,
            payload.view_number,
            payload.validator_index,
        )?;

        // When PrepareRequest is already known, bind the response to its hash.
        // When it is not yet known (reordering / late join), buffer the signed
        // response; on_prepare_request retains only matching hashes (C# parity).
        if let Some(expected) = self.context.preparation_hash {
            msg.validate(&expected)?;
        }

        // C# extends the timer after a valid PrepareResponse is accepted.
        self.context.extend_timer_by_factor(self.now_ms(), 2);

        // Add the response
        let invocation_script = invocation_script_from_signature(&payload.witness);
        self.context.add_prepare_response(
            payload.validator_index,
            invocation_script,
            Some(msg.preparation_hash),
        )?;

        self.check_prepare_responses()?;

        Ok(())
    }

    /// Sends our `PrepareResponse` if needed and not already sent.
    pub(in crate::service) fn send_prepare_response(&mut self) -> ConsensusResult<()> {
        if self.context.is_primary() {
            self.prepare_response_pending = false;
            return Ok(());
        }

        let Some(my_index) = self.context.my_index else {
            self.prepare_response_pending = false;
            return Ok(());
        };

        if self.context.prepare_responses.contains_key(&my_index) {
            self.prepare_response_pending = false;
            return Ok(());
        }

        // Never emit a PrepareResponse if we already committed in a different view
        // (protects against cross-view equivocation). A verified commit in the
        // *same* view binds to this exact proposal, matching C# v3.11.3 / NeoGo.
        if self.context.has_sent_commit()
            && self.context.commit_view_numbers.get(&my_index).copied()
                != Some(self.context.view_number)
        {
            self.prepare_response_pending = false;
            return Ok(());
        }

        // R02: a response publishes our vote for a specific preparation hash.
        // Without a PrepareRequest there is nothing to vote for, and sending
        // the default hash would legitimize an unverified proposal.
        let Some(preparation_hash) = self.context.preparation_hash else {
            self.prepare_response_pending = false;
            return Ok(());
        };
        let response = PrepareResponseMessage::new(
            self.context.block_index,
            self.context.view_number,
            my_index,
            preparation_hash,
        );

        self.prepare_response_pending = true;
        let response_payload =
            self.create_payload(ConsensusMessageType::PrepareResponse, response.serialize())?;
        let my_witness = response_payload.witness.clone();
        let invocation_script = invocation_script_from_signature(&my_witness);
        self.broadcast(response_payload)?;
        self.prepare_response_pending = false;
        self.context.extend_timer_by_factor(self.now_ms(), 2);

        // Add our own response
        self.context
            .add_prepare_response(my_index, invocation_script, Some(preparation_hash))?;

        self.check_prepare_responses()?;

        Ok(())
    }

    /// Checks if we have enough prepare responses to send commit
    pub(in crate::service) fn check_prepare_responses(&mut self) -> ConsensusResult<()> {
        if !self.context.has_enough_prepare_responses() {
            return Ok(());
        }

        if self.context.state == ConsensusState::Committed || self.context.has_sent_commit() {
            return Ok(());
        }

        // R02: never sign a Commit without a verified proposal. Signing with
        // a default hash would bind this validator to the zero block hash when
        // the PrepareRequest has not been seen or verified.
        self.try_broadcast_own_commit()
    }
}
