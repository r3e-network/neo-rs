use super::ConsensusService;
use crate::messages::ConsensusPayload;
use crate::{ChangeViewReason, ConsensusError, ConsensusMessageType, ConsensusResult};
use neo_primitives::UInt256;
use tracing::{debug, info};

// A parent's timestamp can include clock skew. Bound its influence on
// scheduling independently of the protocol's header validity rules.
const MAX_PROPAGATION_CREDIT_MS: u64 = 150;

impl ConsensusService {
    /// Consume one observation of the exact parent, never a replay or another fork.
    fn take_parent_elapsed(
        &mut self,
        block_index: u32,
        prev_hash: UInt256,
        persisted_timestamp: Option<u64>,
        now: u64,
    ) -> Option<u64> {
        let (hash, received) = self.accepted_prepare.take()?;
        let ctx = &self.context;
        // A peer's complete block can reach the ledger before local assembly.
        // Only the ledger path can confirm that parent without a local quorum.
        let confirmed = match persisted_timestamp {
            Some(t) => t != 0 && t == ctx.proposed_timestamp,
            None => ctx.state == crate::ConsensusState::Committed,
        };
        if !confirmed
            || ctx.view_number != 0
            || ctx.block_index.checked_add(1) != Some(block_index)
            || ctx.proposed_block_hash != Some(hash)
            || prev_hash != hash
        {
            return None;
        }
        // Include time spent reaching quorum and persisting the parent (as in
        // Neo C# InitializeConsensus). Also account for its observed arrival
        // lag, capped at 5% of the new policy interval and 150 ms. Never try to
        // make up for time lost before that proposal, or a backward clock step.
        let local = now.checked_sub(received)?;
        let limit = (ctx.effective_block_time() / 20).min(MAX_PROPAGATION_CREDIT_MS);
        let propagation = received.saturating_sub(ctx.proposed_timestamp).min(limit);
        Some(local.saturating_add(propagation))
    }

    /// Starts consensus for a new block
    pub fn start(
        &mut self,
        block_index: u32,
        timestamp: u64,
        prev_hash: UInt256,
        version: u32,
    ) -> ConsensusResult<()> {
        self.start_round(block_index, timestamp, prev_hash, None, version)
    }

    /// Start from a parent already verified and persisted by the ledger.
    pub fn start_from_persisted(
        &mut self,
        block_index: u32,
        timestamp: u64,
        prev_hash: UInt256,
        prev_timestamp: u64,
        version: u32,
    ) -> ConsensusResult<()> {
        self.start_round(
            block_index,
            timestamp,
            prev_hash,
            Some(prev_timestamp),
            version,
        )
    }

    fn start_round(
        &mut self,
        block_index: u32,
        timestamp: u64,
        prev_hash: UInt256,
        persisted_timestamp: Option<u64>,
        version: u32,
    ) -> ConsensusResult<()> {
        if self.context.my_index.is_none() {
            return Err(ConsensusError::NotValidator);
        }

        info!(block_index, "Starting consensus");
        let parent_elapsed =
            self.take_parent_elapsed(block_index, prev_hash, persisted_timestamp, timestamp);
        self.context.reset_for_new_block(block_index, timestamp);
        if self.context.is_primary()
            && let Some(elapsed) = parent_elapsed
        {
            let remaining = self.context.get_timeout().saturating_sub(elapsed);
            self.context.change_timer(timestamp, remaining);
        }
        self.pending_commits.clear();
        self.finalization_pending = false;
        self.prepare_response_pending = false;
        self.commit_pending = false;
        self.context.prev_hash = prev_hash;
        self.context.prev_timestamp = persisted_timestamp.unwrap_or_default();
        self.context.version = version;
        self.running = true;

        // Only a timer may dispatch the primary proposal, even with no delay left.
        Ok(())
    }

    /// Resumes consensus from a recovered context.
    ///
    /// This restores transient fields that are not persisted and continues the round.
    pub fn resume(
        &mut self,
        timestamp: u64,
        prev_hash: UInt256,
        version: u32,
    ) -> ConsensusResult<()> {
        if self.context.my_index.is_none() {
            return Err(ConsensusError::NotValidator);
        }

        self.accepted_prepare = None;
        if self.context.last_seen_messages.is_empty() {
            let previous_block = self.context.block_index.saturating_sub(1);
            for validator in &self.context.validators {
                self.context
                    .last_seen_messages
                    .insert(validator.index, previous_block);
            }
        }
        if let Some(my_index) = self.context.my_index {
            self.context
                .last_seen_messages
                .insert(my_index, self.context.block_index);
        }
        self.context.prev_hash = prev_hash;
        self.context.version = version;
        let timeout = self.context.resume_timeout();
        self.context.change_timer(timestamp, timeout);
        self.context.state = if self.context.is_primary() {
            crate::context::ConsensusState::Primary
        } else {
            crate::context::ConsensusState::Backup
        };
        self.running = true;

        if self.context.is_primary()
            && !self.context.prepare_request_received
            && self.context.proposal_requested()
        {
            self.initiate_proposal(timestamp)?;
        } else {
            self.check_prepare_responses()?;
            self.check_commits()?;
        }

        Ok(())
    }

    pub(in crate::service) fn rejected_message_key(msg_hash: &UInt256, witness: &[u8]) -> UInt256 {
        let mut preimage = Vec::with_capacity(13 + 32 + witness.len());
        preimage.extend_from_slice(b"dBFT-rejected");
        preimage.extend_from_slice(&msg_hash.as_bytes());
        preimage.extend_from_slice(witness);
        let digest = neo_cryptography::Crypto::sha256(&preimage);
        UInt256::from(digest)
    }

    /// Processes a consensus message
    pub fn process_message(&mut self, payload: ConsensusPayload) -> ConsensusResult<()> {
        if !self.running {
            // Committed nodes must still respond to RecoveryRequests so that
            // lagging peers can collect the commit signatures needed to assemble
            // the block. Pre-start nodes and all other message types are ignored,
            // while RecoveryRequests still go through hash dedup, block index,
            // and rejected-signature caching below.
            if self.context.state != crate::context::ConsensusState::Committed
                || payload.message_type != ConsensusMessageType::RecoveryRequest
            {
                return Ok(());
            }
        }

        // Compute ExtensiblePayload.Hash for deduplication (replay attack prevention).
        // C# DBFTPlugin caches messages by ExtensiblePayload.Hash (SHA256 of unsigned payload).
        let msg_hash = self.dbft_payload_hash(&payload)?;

        // CPU-amplification guard: bind rejected-cache entries to both the unsigned
        // payload hash and its witness bytes so an attacker supplying a forged
        // witness cannot poison valid validator messages sharing the unsigned hash.
        let rejected_hash = Self::rejected_message_key(&msg_hash, &payload.witness);
        let now = self.now_ms();
        if self
            .context
            .has_recently_rejected_message(&rejected_hash, now)
        {
            debug!(
                block_index = payload.block_index,
                validator = payload.validator_index,
                msg_type = ?payload.message_type,
                "Ignoring replayed message rejected earlier (invalid signature)"
            );
            return Ok(());
        }

        // Check if we've already seen this message (replay attack prevention).
        // Already-seen messages previously passed signature verification, so
        // refreshing liveness for the current block matches C# OnMessage.
        if self.context.has_seen_message(&msg_hash) {
            if payload.block_index == self.context.block_index {
                self.context
                    .update_last_seen_message(payload.validator_index, payload.block_index);
            }
            debug!(
                block_index = payload.block_index,
                validator = payload.validator_index,
                msg_type = ?payload.message_type,
                "Ignoring duplicate message (already processed)"
            );
            return Ok(());
        }

        // Validate block index
        if payload.block_index != self.context.block_index {
            // Message for a future block - queue or ignore per dBFT spec
            if payload.block_index > self.context.block_index {
                debug!(
                    expected = self.context.block_index,
                    got = payload.block_index,
                    "Received message for future block"
                );
                return Ok(());
            }
            return Err(ConsensusError::WrongBlock {
                expected: self.context.block_index,
                got: payload.block_index,
            });
        }

        // Validate view number (ChangeView, Commit, and Recovery messages can cross views).
        if match payload.message_type {
            ConsensusMessageType::ChangeView
            | ConsensusMessageType::Commit
            | ConsensusMessageType::RecoveryRequest
            | ConsensusMessageType::RecoveryMessage => false,
            ConsensusMessageType::PrepareRequest | ConsensusMessageType::PrepareResponse => {
                payload.view_number != self.context.view_number
                    || self.context.not_accepting_payloads_due_to_view_changing()
            }
        } {
            // Off-view messages (and future-view Commits) are not accepted by
            // the current round. Leave them unmarked so a retransmission can be
            // handled after a view transition (RecoveryMessage is the explicit
            // cross-view path).
            return Ok(());
        }

        let dispatch = match payload.message_type {
            ConsensusMessageType::PrepareRequest => self.on_prepare_request(&payload),
            ConsensusMessageType::PrepareResponse => self.on_prepare_response(&payload),
            ConsensusMessageType::Commit => self.on_commit(&payload),
            ConsensusMessageType::ChangeView => self.on_change_view(&payload),
            ConsensusMessageType::RecoveryRequest => self.on_recovery_request(&payload),
            ConsensusMessageType::RecoveryMessage => self.on_recovery_message(&payload),
        };
        if let Err(err) = dispatch {
            // Only signature-verification failures populate the rejected cache:
            // other handler errors can be state-dependent, and their retry
            // semantics must remain unchanged. The gate on a non-empty witness
            // further restricts the cache to payloads that actually presented
            // a signature — i.e. the expensive secp256r1 path. Empty-witness
            // failures are O(1) and stay uncached so malformed payloads keep
            // erroring on every replay (the pre-fix contract).
            if matches!(err, ConsensusError::SignatureVerificationFailed { .. })
                && !payload.witness.is_empty()
            {
                self.context.mark_message_rejected(&rejected_hash, now);
            }
            return Err(err);
        }

        // Record liveness only after routing and handler validation succeed.
        self.context
            .update_last_seen_message(payload.validator_index, payload.block_index);
        // Cache only messages that passed routing and handler validation.
        // Exempt `RecoveryMessage` (matching C# v3.11.6 `OnRecoveryMessageReceived`):
        // recovery packages carry no timestamp, so retransmissions share the exact
        // same `msg_hash` and must remain reprocessable after a view transition or
        // after commits clear `not_accepting_payloads_due_to_view_changing()`;
        // inner recovered payloads remain individually deduplicated.
        if payload.message_type != ConsensusMessageType::RecoveryMessage {
            self.context.mark_message_seen(&msg_hash);
        }
        Ok(())
    }

    /// Handles timer tick for timeout detection.
    pub fn on_timer_tick(&mut self, timestamp: u64) -> ConsensusResult<()> {
        self.on_timer_tick_with_reason(timestamp, ChangeViewReason::Timeout)
    }

    /// Handles timer tick while preserving a node-level transaction timeout reason.
    pub fn on_timer_tick_with_reason(
        &mut self,
        timestamp: u64,
        reason: ChangeViewReason,
    ) -> ConsensusResult<()> {
        if !self.running {
            return Ok(());
        }

        // A round whose commit quorum was already reached but whose
        // `BlockCommitted` event could not be published (bounded channel) is
        // retried first. The round is decided, so advancing the view here would
        // abandon a finalized block.
        if self.finalization_pending
            || (self.context.has_enough_commits()
                && self.context.state != crate::context::ConsensusState::Committed)
        {
            self.check_commits()?;
            if !self.running {
                // Publication succeeded; the block is now committed.
                return Ok(());
            }
            // The quorum was lost again (e.g. commits were purged as invalid),
            // so the round continues with the normal timer handling below.
        }

        if self.try_advance_ready_change_view()? {
            return Ok(());
        }

        if self.prepare_response_pending {
            if self.context.state == crate::context::ConsensusState::Committed
                || self.context.not_accepting_payloads_due_to_view_changing()
                || !self.context.prepare_request_received
                || !self.context.transactions_available
            {
                self.prepare_response_pending = false;
            } else {
                self.send_prepare_response()?;
                self.check_prepare_responses()?;
                self.check_commits()?;
                if !self.running {
                    return Ok(());
                }
            }
        }

        if self.commit_pending || self.context.pending_commit_block_sig.is_some() {
            if self.context.state == crate::context::ConsensusState::Committed
                || self.context.has_sent_commit()
                || (self.context.pending_commit_block_sig.is_none()
                    && (self.context.not_accepting_payloads_due_to_view_changing()
                        || !self.context.has_enough_prepare_responses()
                        || !self.context.can_sign_commit()))
            {
                self.commit_pending = false;
            } else {
                self.try_broadcast_own_commit()?;
                if !self.running {
                    return Ok(());
                }
            }
        }

        if self.context.is_timed_out(timestamp) {
            if self.primary_proposal_pending() {
                self.initiate_proposal(timestamp)?;
                self.context.mark_proposal_requested();
                self.context
                    .change_timer(timestamp, self.context.prepare_request_timeout());
                return Ok(());
            }

            let commit_sent =
                self.context.has_sent_commit() || self.context.pending_commit_block_sig.is_some();
            if commit_sent {
                // C# resends a RecoveryMessage after CommitSent instead of
                // initiating another view change, then gives the network 2T.
                let recovery = self.build_recovery_message()?;
                let payload = self
                    .create_payload(ConsensusMessageType::RecoveryMessage, recovery.serialize())?;
                self.broadcast(payload)?;
                // Intentional liveness hardening proven by `dst_chaos` seed=105:
                // already-Committed peers drop incoming RecoveryMessage once stopped,
                // so a validator stuck at M-1 commits after packet loss must also emit
                // RecoveryRequest to pull the missing Commit signatures.
                if !self.context.has_enough_commits() {
                    self.request_recovery()?;
                }
                let two_block_times = self.context.effective_block_time().saturating_mul(2);
                self.context.change_timer(timestamp, two_block_times);
            } else {
                self.request_change_view(reason, timestamp)?;
            }
        }

        Ok(())
    }
}
