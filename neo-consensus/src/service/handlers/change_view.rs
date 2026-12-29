use super::super::helpers::invocation_script_from_signature;
use super::super::{ConsensusEvent, ConsensusService};
use crate::messages::{ChangeViewMessage, ConsensusPayload, RecoveryRequestMessage};
use crate::{ChangeViewReason, ConsensusMessageType, ConsensusResult};
use tracing::{debug, info, warn};

impl ConsensusService {
    /// Handles `ChangeView` message
    #[tracing::instrument(name = "consensus_change_view", skip(self, payload), fields(block_index = self.context.block_index, view = payload.view_number, validator = payload.validator_index))]
    pub(in crate::service) fn on_change_view(
        &mut self,
        payload: &ConsensusPayload,
    ) -> ConsensusResult<()> {
        self.on_change_view_with_verification(payload, true)
    }

    pub(in crate::service) fn on_change_view_with_verification(
        &mut self,
        payload: &ConsensusPayload,
        verify_signature: bool,
    ) -> ConsensusResult<()> {
        if verify_signature {
            // SECURITY: Require non-empty witness and valid signature
            self.verify_payload_signature(payload, "ChangeView")?;
            self.context
                .update_last_seen_message(payload.validator_index, payload.block_index);
        }

        // Parse the ChangeView message from payload data
        let change_view_msg = ChangeViewMessage::deserialize(
            &payload.data,
            payload.block_index,
            payload.view_number,
            payload.validator_index,
        )?;

        // Validate the parsed message
        change_view_msg.validate()?;

        let new_view = change_view_msg.new_view_number()?;
        let timestamp = change_view_msg.timestamp;
        let reason = change_view_msg.reason;

        debug!(
            block_index = self.context.block_index,
            validator = payload.validator_index,
            new_view,
            ?reason,
            "Received ChangeView"
        );

        // A stale ChangeView doubles as a RecoveryRequest in C#. It must not
        // enter current-view accounting or overwrite monotonic state.
        if new_view <= self.context.view_number {
            if !self.is_recovering {
                self.maybe_send_recovery_response(payload)?;
            }
            return Ok(());
        }

        // SECURITY: every gate below runs *before* the sender's rejected hashes
        // are recorded. Accumulating them first let a Byzantine validator grow
        // `rejected_tx_validators` without bound by sending ChangeViews that
        // never pass these checks (stale view, duplicate view, commit sent),
        // each carrying fresh hashes.
        if self.context.has_sent_commit() || self.context.pending_commit_block_sig.is_some() {
            return Ok(());
        }

        if let Some((expected_view, _)) = self.context.change_views.get(&payload.validator_index)
            && new_view <= *expected_view
        {
            self.try_advance_ready_change_view()?;
            return Ok(());
        }

        // Track transactions rejected by >F validators so a later primary can
        // avoid re-proposing them (C# InvalidTransactions). The per-validator
        // budget bounds how much a single sender can add within one block.
        let offered = change_view_msg.rejected_hashes.len();
        let (recorded, budget_exhausted) = self
            .context
            .record_rejected_hashes(payload.validator_index, &change_view_msg.rejected_hashes);
        if budget_exhausted {
            warn!(
                block_index = self.context.block_index,
                validator = payload.validator_index,
                recorded,
                offered,
                limit = crate::context::MAX_REJECTED_HASHES_PER_VALIDATOR_PER_BLOCK,
                "Dropped rejected transaction hashes: per-validator budget exhausted"
            );
        }

        self.context
            .add_change_view(payload.validator_index, new_view, reason, timestamp)?;
        if change_view_msg.rejected_hashes.is_empty() && !payload.witness.is_empty() {
            self.context.change_view_invocations.insert(
                payload.validator_index,
                invocation_script_from_signature(&payload.witness),
            );
        } else {
            self.context
                .change_view_invocations
                .remove(&payload.validator_index);
        }

        // Check if we have enough change view requests for any view up to `new_view`
        if new_view > self.context.view_number
            && let Some(target_view) = ((self.context.view_number + 1)..=new_view)
                .rev()
                .find(|&v| self.context.has_enough_change_views(v))
        {
            self.change_view(target_view)?;
        }

        Ok(())
    }

    /// Requests a view change
    ///
    /// This method implements the critical logic from C# `DBFTPlugin`:
    /// - If more than F nodes have committed or are lost, request recovery instead
    /// - Otherwise, send a normal `ChangeView` message
    ///
    /// This prevents network splits when nodes are already committed or failed.
    pub fn request_change_view(
        &mut self,
        reason: ChangeViewReason,
        timestamp: u64,
    ) -> ConsensusResult<()> {
        // C# `RequestChangeView` is unreachable after `CommitSent`: committing
        // is final for the round. Without this guard this public entry point
        // (unlike `on_change_view` and the timer handler) would broadcast a
        // ChangeView and could adopt a later view, letting this node sign a
        // second block at the same height.
        if self.context.has_sent_commit() || self.context.pending_commit_block_sig.is_some() {
            warn!(
                block_index = self.context.block_index,
                view = self.context.view_number,
                ?reason,
                "Ignoring view change request: local Commit already sent"
            );
            return Ok(());
        }

        // C# `DBFTPlugin.RequestChangeView`: view 255 cannot advance further,
        // so reschedule the timer for view 255 and fall back to requesting recovery.
        if self.context.view_number == u8::MAX {
            self.request_recovery()?;
            self.context
                .change_timer_for_view(self.now_ms(), self.context.view_number);
            return Ok(());
        }

        let new_view = crate::context::next_view_number(self.context.view_number)?;

        // Check if we should request recovery instead of change view
        // This matches C# DBFTPlugin's RequestChangeView logic
        if self.context.more_than_f_nodes_committed_or_lost() {
            warn!(
                block_index = self.context.block_index,
                view = self.context.view_number,
                committed = self.context.count_committed(),
                failed = self.context.count_failed(),
                f = self.context.f(),
                "More than F nodes committed or lost, requesting recovery instead of change view"
            );
            let res = self.request_recovery();
            if res.is_ok() {
                // C# ChangeTimer uses the local clock; remote timestamps must not shift deadlines.
                self.context.change_timer_for_view(self.now_ms(), new_view);
            }
            return res;
        }

        warn!(
            block_index = self.context.block_index,
            current_view = self.context.view_number,
            new_view,
            ?reason,
            committed = self.context.count_committed(),
            failed = self.context.count_failed(),
            "Requesting view change"
        );

        // Add our own change view and broadcast it before advancing the round deadline.
        self.make_and_broadcast_change_view(new_view, reason, timestamp)?;
        self.context.change_timer_for_view(self.now_ms(), new_view);

        // Check if we already have enough for any view up to `new_view`
        if new_view > self.context.view_number
            && let Some(target_view) = ((self.context.view_number + 1)..=new_view)
                .rev()
                .find(|&v| self.context.has_enough_change_views(v))
        {
            self.change_view(target_view)?;
        }

        Ok(())
    }

    /// Builds, records and broadcasts a `ChangeView` advancing to `target_view`.
    ///
    /// Does not run the recovery/timer preconditions; callers that adopt an
    /// already-agreed view use this directly to emit `ChangeAgreement`.
    fn make_and_broadcast_change_view(
        &mut self,
        target_view: u8,
        reason: ChangeViewReason,
        timestamp: u64,
    ) -> ConsensusResult<()> {
        let original_view = target_view.saturating_sub(1);
        let my_index = self.my_index()?;

        let mut msg = ChangeViewMessage::new(
            self.context.block_index,
            original_view,
            my_index,
            timestamp,
            reason,
        );
        if matches!(
            reason,
            ChangeViewReason::TxInvalid | ChangeViewReason::TxRejectedByPolicy
        ) {
            let mut rejected: Vec<neo_primitives::UInt256> = self
                .context
                .rejected_tx_validators
                .iter()
                .filter_map(|(&hash, validators)| validators.contains(&my_index).then_some(hash))
                .collect();
            rejected.sort();
            msg = msg.with_rejected_hashes(rejected);
        }

        let payload = self.create_payload_for_view(
            original_view,
            ConsensusMessageType::ChangeView,
            msg.serialize(),
        )?;
        let cache_invocation = (msg.rejected_hashes.is_empty() && !payload.witness.is_empty())
            .then(|| invocation_script_from_signature(&payload.witness));

        self.broadcast(payload)?;
        // A retry carries a fresh timestamp. add_change_view keeps the first
        // vote for this target, so compact recovery must keep its witness too.
        if let Some((recorded_view, _)) = self.context.change_views.get(&my_index)
            && target_view <= *recorded_view
        {
            return Ok(());
        }
        self.context
            .add_change_view(my_index, target_view, reason, timestamp)?;
        // RecoveryMessage compact ChangeView entries do not carry rejected_hashes,
        // so caching a signature over non-empty rejected_hashes would produce an
        // unverifiable RecoveryMessage entry.
        if let Some(invocation) = cache_invocation {
            self.context
                .change_view_invocations
                .insert(my_index, invocation);
        } else {
            self.context.change_view_invocations.remove(&my_index);
        }
        Ok(())
    }

    /// Requests recovery from other nodes
    ///
    /// This is called instead of change view when more than F nodes have
    /// committed or are lost. It broadcasts a `RecoveryRequest` to get the
    /// current consensus state from other nodes.
    pub fn request_recovery(&mut self) -> ConsensusResult<()> {
        let timestamp = self.now_ms();

        info!(
            block_index = self.context.block_index,
            view = self.context.view_number,
            "Sending RecoveryRequest"
        );

        let recovery_request = RecoveryRequestMessage::new(
            self.context.block_index,
            self.context.view_number,
            self.my_index()?,
            timestamp,
        );

        let payload = self.create_payload(
            ConsensusMessageType::RecoveryRequest,
            recovery_request.serialize(),
        )?;
        self.broadcast(payload)?;

        Ok(())
    }

    /// Retries a view transition if recorded `ChangeView` votes already form a
    /// quorum for a higher view (e.g. after a transient channel send error).
    pub(in crate::service) fn try_advance_ready_change_view(&mut self) -> ConsensusResult<bool> {
        if self.finalization_pending
            || self.context.has_sent_commit()
            || self.context.pending_commit_block_sig.is_some()
            || self.context.view_number == u8::MAX
        {
            return Ok(false);
        }
        let Some(max_view) = self.context.change_views.values().map(|&(v, _)| v).max() else {
            return Ok(false);
        };
        if max_view > self.context.view_number
            && let Some(target_view) = ((self.context.view_number + 1)..=max_view)
                .rev()
                .find(|&v| self.context.has_enough_change_views(v))
        {
            self.change_view(target_view)?;
            return Ok(true);
        }
        Ok(false)
    }

    /// Changes to a new view
    fn change_view(&mut self, new_view: u8) -> ConsensusResult<()> {
        let old_view = self.context.view_number;
        let timestamp = self.now_ms();

        // The block is already decided once the commit quorum is reached; only
        // its publication is outstanding. Advancing the view would discard the
        // proposal the pending `BlockCommitted` refers to, so the finalization
        // is retried instead (see `check_commits` and the timer handler).
        if self.finalization_pending || self.context.pending_commit_block_sig.is_some() {
            warn!(
                block_index = self.context.block_index,
                old_view,
                new_view,
                "Ignoring view change: block finalization or commit signing is pending"
            );
            return Ok(());
        }

        // The view number must be monotonic; ignore any attempt to regress it.
        if new_view <= old_view {
            debug!(
                block_index = self.context.block_index,
                old_view, new_view, "ignoring view change that does not advance the view number"
            );
            return Ok(());
        }

        info!(
            block_index = self.context.block_index,
            old_view, new_view, "Changing view"
        );

        // C# `CheckExpectedView` re-broadcasts its own ChangeView with
        // `ChangeAgreement` when its stored CV is behind the view being
        // adopted. Without this a node that advances on M received CVs (or via
        // recovery) never advertises agreement, slowing convergence.
        let needs_agreement = self.context.my_index.is_some_and(|index| {
            self.context
                .change_views
                .get(&index)
                .is_none_or(|(stored_view, _)| *stored_view < new_view)
        });
        if needs_agreement {
            self.make_and_broadcast_change_view(
                new_view,
                ChangeViewReason::ChangeAgreement,
                timestamp,
            )?;
        }

        // Publish `ViewChanged` before mutating round state so a bounded-channel
        // failure leaves `view_number` and `pending_commits` intact for retry.
        self.send_event(ConsensusEvent::ViewChanged {
            block_index: self.context.block_index,
            old_view,
            new_view,
        })?;

        // Preserve current-view pending commits (received before PrepareRequest
        // in the old view) across view change so they stay counted toward
        // committed-or-lost checks, block duplicates, and appear in Recovery.
        for (validator_index, (view_number, signature, invocation)) in self.pending_commits.drain()
        {
            if let std::collections::hash_map::Entry::Vacant(entry) =
                self.context.commits.entry(validator_index)
            {
                entry.insert(signature);
                self.context
                    .commit_view_numbers
                    .insert(validator_index, view_number);
                self.context
                    .commit_invocations
                    .insert(validator_index, invocation);
            }
        }
        self.context.reset_for_new_view(new_view, timestamp);
        self.prepare_response_pending = false;
        self.commit_pending = false;
        // Recovery replay uses the C# recovery-primary branch: the new primary
        // gets the full backoff interval instead of the initial proposal delay.
        if self.is_recovering && self.context.is_primary() {
            self.context.change_timer_for_view(timestamp, new_view);
        }

        // The new primary starts its proposal only after the initial timer.
        Ok(())
    }
}
