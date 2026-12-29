use super::super::ConsensusService;
use super::super::helpers::signature_from_invocation_script;
use crate::context::ConsensusState;
use crate::messages::{
    ChangeViewMessage, ChangeViewPayloadCompact, CommitMessage, CommitPayloadCompact,
    ConsensusPayload, PreparationPayloadCompact, PrepareRequestMessage, PrepareResponseMessage,
    RecoveryMessage,
};
use crate::{ChangeViewReason, ConsensusError, ConsensusMessageType, ConsensusResult};
use tracing::{debug, info};

impl ConsensusService {
    /// Handles `RecoveryRequest` message
    pub(in crate::service) fn on_recovery_request(
        &mut self,
        payload: &ConsensusPayload,
    ) -> ConsensusResult<()> {
        debug!(
            block_index = self.context.block_index,
            validator = payload.validator_index,
            "Received RecoveryRequest"
        );

        // C# `RecoveryRequest.Deserialize` reads an 8-byte timestamp and ignores
        // trailing bytes; only shorter data fails to decode.
        if payload.data.len() < 8 {
            return Err(ConsensusError::invalid_proposal(format!(
                "RecoveryRequest payload must be at least 8 bytes, got {}",
                payload.data.len()
            )));
        }

        // SECURITY: Verify the requestor's signature
        self.verify_payload_signature(payload, "RecoveryRequest")?;

        self.maybe_send_recovery_response(payload)
    }

    /// Handles `RecoveryMessage` with a scoped recovery-replay guard.
    pub(in crate::service) fn on_recovery_message(
        &mut self,
        payload: &ConsensusPayload,
    ) -> ConsensusResult<()> {
        self.is_recovering = true;
        let result = self.on_recovery_message_inner(payload);
        self.is_recovering = false;
        result
    }

    fn on_recovery_message_inner(&mut self, payload: &ConsensusPayload) -> ConsensusResult<()> {
        // Verify the payload signature
        // SECURITY: Require non-empty witness and valid signature
        self.verify_payload_signature(payload, "RecoveryMessage")?;

        debug!(
            block_index = self.context.block_index,
            validator = payload.validator_index,
            "Received RecoveryMessage"
        );

        // Validate block index matches
        if payload.block_index != self.context.block_index {
            debug!(
                expected = self.context.block_index,
                received = payload.block_index,
                "RecoveryMessage block index mismatch, ignoring"
            );
            return Ok(());
        }

        // Parse the recovery message
        let recovery = RecoveryMessage::deserialize(
            &payload.data,
            payload.block_index,
            payload.view_number,
            payload.validator_index,
        )?;

        // Validate the recovery message
        recovery.validate()?;

        // C# `ConsensusService.OnConsensusPayload`: `if (!message.Verify(settings)) return;`
        // — an out-of-range compact entry discards the whole recovery message
        // instead of being skipped entry by entry.
        if !recovery.verify_against(
            self.context.validator_count(),
            self.context.max_transactions_per_block,
        ) {
            debug!("RecoveryMessage failed Verify (validator index / tx count), ignoring");
            return Ok(());
        }

        info!(
            block_index = payload.block_index,
            view_number = payload.view_number,
            change_views = recovery.change_view_messages.len(),
            preparations = recovery.preparation_messages.len(),
            commits = recovery.commit_messages.len(),
            has_prepare_request = recovery.prepare_request_message.is_some(),
            "Applying recovery message state"
        );

        let message_view = payload.view_number;
        let commit_sent =
            self.context.has_sent_commit() || self.context.pending_commit_block_sig.is_some();

        if message_view > self.context.view_number {
            if commit_sent {
                return Ok(());
            }

            const CANDIDATE_REASONS: [ChangeViewReason; 6] = [
                ChangeViewReason::Timeout,
                ChangeViewReason::ChangeAgreement,
                ChangeViewReason::TxNotFound,
                ChangeViewReason::TxInvalid,
                ChangeViewReason::TxRejectedByPolicy,
                ChangeViewReason::BlockRejectedByPolicy,
            ];

            let now_ms = self.now_ms();
            for cv in &recovery.change_view_messages {
                if cv.validator_index as usize >= self.context.validator_count() {
                    continue;
                }
                let Some(new_view) = cv.original_view_number.checked_add(1) else {
                    continue;
                };
                if self
                    .context
                    .change_views
                    .get(&cv.validator_index)
                    .is_some_and(|&(existing, _)| new_view <= existing)
                {
                    continue;
                }
                let Some(signature) = signature_from_invocation_script(&cv.invocation_script)
                else {
                    continue;
                };
                let mut fp_buf = Vec::with_capacity(4 + 1 + 1 + 8 + signature.len());
                fp_buf.extend_from_slice(&payload.block_index.to_le_bytes());
                fp_buf.push(cv.validator_index);
                fp_buf.push(cv.original_view_number);
                fp_buf.extend_from_slice(&cv.timestamp.to_le_bytes());
                fp_buf.extend_from_slice(signature);
                let fp = neo_primitives::UInt256::from(neo_cryptography::Crypto::sha256(&fp_buf));
                if self.context.has_recently_rejected_message(&fp, now_ms) {
                    continue;
                }
                let witness = signature.to_vec();
                let mut matched_payload = None;
                for reason in CANDIDATE_REASONS {
                    let msg = ChangeViewMessage::new(
                        payload.block_index,
                        cv.original_view_number,
                        cv.validator_index,
                        cv.timestamp,
                        reason,
                    );
                    let candidate = self.recovered_payload(
                        payload.block_index,
                        cv.validator_index,
                        cv.original_view_number,
                        ConsensusMessageType::ChangeView,
                        msg.serialize(),
                        &witness,
                    );
                    if let Ok(sign_data) = self.dbft_sign_data(&candidate)
                        && self.verify_signature(&sign_data, &candidate.witness, cv.validator_index)
                    {
                        self.context
                            .update_last_seen_message(cv.validator_index, payload.block_index);
                        matched_payload = Some(candidate);
                        break;
                    }
                }
                if let Some(recovered) = matched_payload {
                    if let Err(err) = self.on_change_view_with_verification(&recovered, false) {
                        debug!(error = %err, msg_type = ?recovered.message_type, "Ignored recovery payload");
                    }
                } else {
                    self.context.mark_message_rejected(&fp, now_ms);
                }
            }

            // R20: the change views above may have advanced us to
            // `message_view`. Fall through and consume the rest of this
            // package (prepare request/responses, commits) instead of
            // dropping it — the dedup cache would otherwise refuse a
            // retransmission carrying the same content.
            if self.context.view_number < message_view {
                self.try_advance_ready_change_view()?;
            }
            if self.context.view_number < message_view {
                return Ok(());
            }
        }

        let replay_prepares = |this: &mut Self, recovery: &RecoveryMessage| {
            if !this.context.prepare_request_received
                && let Some(ref prep_req) = recovery.prepare_request_message
            {
                let primary_index = this.context.primary_index();
                if prep_req.block_index == payload.block_index
                    && prep_req.view_number == message_view
                    && prep_req.validator_index == primary_index
                    && let Some(primary_prep) = recovery
                        .preparation_messages
                        .iter()
                        .find(|p| p.validator_index == primary_index)
                    && let Some(signature) =
                        signature_from_invocation_script(&primary_prep.invocation_script)
                {
                    let recovered = this.recovered_payload(
                        prep_req.block_index,
                        prep_req.validator_index,
                        prep_req.view_number,
                        ConsensusMessageType::PrepareRequest,
                        prep_req.serialize(),
                        signature,
                    );
                    this.reprocess_recovery_payload(recovered);
                }
            }

            // Do not publish a recovery message's claimed PreparationHash into
            // `context.preparation_hash`. C# keeps the recovery hash local and
            // only accepts the primary slot after a verified PrepareRequest;
            // setting it here let any single validator poison the expected hash
            // and reject every honest PrepareResponse for the view.
            let primary_index = this.context.primary_index();
            let prep_hash = recovery.preparation_hash.or(this.context.preparation_hash);
            if let Some(prep_hash) = prep_hash {
                for prep in &recovery.preparation_messages {
                    if prep.validator_index as usize >= this.context.validator_count() {
                        continue;
                    }
                    if prep.validator_index == primary_index {
                        continue;
                    }
                    let Some(signature) = signature_from_invocation_script(&prep.invocation_script)
                    else {
                        continue;
                    };

                    let msg = PrepareResponseMessage::new(
                        payload.block_index,
                        message_view,
                        prep.validator_index,
                        prep_hash,
                    );
                    let recovered = this.recovered_payload(
                        payload.block_index,
                        prep.validator_index,
                        message_view,
                        ConsensusMessageType::PrepareResponse,
                        msg.serialize(),
                        signature,
                    );
                    this.reprocess_recovery_payload(recovered);
                }
            }
        };

        let commit_sent =
            self.context.has_sent_commit() || self.context.pending_commit_block_sig.is_some();
        let can_replay_prepare = message_view == self.context.view_number
            && (!commit_sent
                || (!self.context.prepare_request_received
                    && self.context.has_sent_commit_for_view(message_view)));
        let mut skipped_prepare_for_view_change = false;
        if can_replay_prepare {
            if !self.context.not_accepting_payloads_due_to_view_changing() {
                replay_prepares(self, &recovery);
            } else {
                skipped_prepare_for_view_change = true;
            }
        }

        if message_view <= self.context.view_number {
            for commit in &recovery.commit_messages {
                if commit.validator_index as usize >= self.context.validator_count() {
                    continue;
                }
                let Some(signature) = signature_from_invocation_script(&commit.invocation_script)
                else {
                    continue;
                };
                let msg = CommitMessage::new(
                    payload.block_index,
                    commit.view_number,
                    commit.validator_index,
                    commit.signature.clone(),
                );
                let recovered = self.recovered_payload(
                    payload.block_index,
                    commit.validator_index,
                    commit.view_number,
                    ConsensusMessageType::Commit,
                    msg.serialize(),
                    signature,
                );
                self.reprocess_recovery_payload(recovered);
            }
        }

        // If commits inside this recovery package raised `count_committed() > F`
        // and exited `not_accepting_payloads_due_to_view_changing()`, replay the
        // skipped `PrepareRequest`/`PrepareResponse` payloads immediately so the
        // node can assemble and commit the block without waiting for a retry.
        if skipped_prepare_for_view_change
            && message_view == self.context.view_number
            && (!self.context.has_sent_commit()
                || (!self.context.prepare_request_received
                    && self.context.has_sent_commit_for_view(message_view)))
            && !self.context.not_accepting_payloads_due_to_view_changing()
        {
            replay_prepares(self, &recovery);
        }

        // Check if we can now commit after applying recovery state
        if !self.running || self.context.state == ConsensusState::Committed {
            return Ok(());
        }
        if self.context.has_enough_commits() {
            info!(
                block_index = self.context.block_index,
                commits = self.context.commits.len(),
                "Recovery enabled block commit"
            );
            self.check_commits()?;
        }
        // Check if we can now send commit after applying recovery state.
        // R02/A01: reuse try_broadcast_own_commit — never sign a zero/default
        // hash when recovery supplied prepare votes without a verified PrepareRequest.
        else if self.context.has_enough_prepare_responses() {
            self.try_broadcast_own_commit()?;
        }

        Ok(())
    }

    /// Wraps a recovered message body and the signature extracted from its
    /// compact payload into the payload shape the handlers re-dispatch on.
    /// Recovery payloads are never gated by a persistence permit.
    fn recovered_payload(
        &self,
        block_index: u32,
        validator_index: u8,
        view_number: u8,
        message_type: ConsensusMessageType,
        data: Vec<u8>,
        signature: &[u8],
    ) -> ConsensusPayload {
        ConsensusPayload {
            network: self.network,
            block_index,
            validator_index,
            view_number,
            message_type,
            data,
            witness: signature.to_vec(),
            commit_persistence: None,
        }
    }

    pub(in crate::service) fn reprocess_recovery_payload(&mut self, payload: ConsensusPayload) {
        if !self.running || self.context.state == ConsensusState::Committed {
            return;
        }
        let now_ms = self.now_ms();
        let mut fp_buf = Vec::with_capacity(8 + payload.data.len() + payload.witness.len());
        fp_buf.extend_from_slice(&payload.block_index.to_le_bytes());
        fp_buf.push(payload.validator_index);
        fp_buf.push(payload.view_number);
        fp_buf.push(payload.message_type as u8);
        fp_buf.extend_from_slice(&payload.data);
        fp_buf.extend_from_slice(&payload.witness);
        let fp = neo_primitives::UInt256::from(neo_cryptography::Crypto::sha256(&fp_buf));
        if self.context.has_recently_rejected_message(&fp, now_ms) {
            return;
        }
        let result = match payload.message_type {
            ConsensusMessageType::ChangeView => self.on_change_view(&payload),
            ConsensusMessageType::PrepareRequest => self.on_prepare_request(&payload),
            ConsensusMessageType::PrepareResponse => self.on_prepare_response(&payload),
            ConsensusMessageType::Commit => self.on_commit(&payload),
            _ => Ok(()),
        };
        if let Err(err) = result {
            if matches!(
                err,
                ConsensusError::SignatureVerificationFailed { .. }
                    | ConsensusError::InvalidSignatureLength { .. }
                    | ConsensusError::InvalidPrimary { .. }
                    | ConsensusError::InvalidValidatorIndex(_)
            ) {
                self.context.mark_message_rejected(&fp, now_ms);
            }
            debug!(error = %err, msg_type = ?payload.message_type, "Ignored recovery payload");
        }
    }

    /// Determines whether this node should respond with a `RecoveryMessage`.
    ///
    /// Mirrors C# `DBFTPlugin` behavior:
    /// - If we've already sent a commit, always respond.
    /// - Otherwise, only `f + 1` nodes respond, selected by validator index rotation.
    pub(in crate::service) fn should_send_recovery_response(
        &self,
        requester_index: u8,
    ) -> ConsensusResult<bool> {
        let my_index = self.my_index()?;
        if self.context.has_sent_commit() {
            return Ok(true);
        }

        let validators = self.context.validator_count();
        if validators == 0 {
            return Ok(false);
        }

        let allowed = self.context.f() + 1;
        for offset in 1..=allowed {
            let chosen = ((requester_index as usize + offset) % validators) as u8;
            if chosen == my_index {
                return Ok(true);
            }
        }

        Ok(false)
    }

    pub(in crate::service) fn maybe_send_recovery_response(
        &mut self,
        request_payload: &ConsensusPayload,
    ) -> ConsensusResult<()> {
        let request_hash = self.dbft_payload_hash(request_payload)?;
        if self.context.has_sent_recovery_response(&request_hash) {
            return Ok(());
        }
        if !self.should_send_recovery_response(request_payload.validator_index)? {
            return Ok(());
        }
        if !self
            .context
            .allow_recovery_response(request_payload.validator_index, self.now_ms())
        {
            debug!(
                validator = request_payload.validator_index,
                "Throttling excessive RecoveryRequest responses from validator"
            );
            return Ok(());
        }

        let mut recovery = self.build_recovery_message()?;
        // In a partition, the last member needed for quorum can return after
        // the others voted to leave this view. The response carries earlier
        // view transitions, not the pending votes. A lagging node can catch
        // up and replay preparations from that same packet. Either it or a
        // same-view requester could then commit alone while the others refuse
        // its PrepareResponse, preventing it from joining the view change.
        //
        // Keep evidence for earlier view transitions. Defer only the partial
        // preparations we no longer accept, with more than F independent
        // ChangeViews and no sign of a commit. A single timeout is insufficient.
        // Do not discard local votes, modify timers, or authorize a new view.
        if request_payload.view_number <= self.context.view_number
            && self.context.not_accepting_payloads_due_to_view_changing()
            && self
                .context
                .count_change_views(self.context.view_number.saturating_add(1))
                > self.context.f()
            && !self.context.has_enough_prepare_responses()
            && self.context.commits.is_empty()
            && self.pending_commits.is_empty()
        {
            recovery.prepare_request_message = None;
            recovery.preparation_hash = None;
            recovery.preparation_messages.clear();
        }
        let payload =
            self.create_payload(ConsensusMessageType::RecoveryMessage, recovery.serialize())?;
        self.broadcast(payload)?;
        self.context.mark_recovery_response_sent(&request_hash);
        Ok(())
    }

    pub(in crate::service) fn build_recovery_message(&self) -> ConsensusResult<RecoveryMessage> {
        let mut recovery = RecoveryMessage::new(
            self.context.block_index,
            self.context.view_number,
            self.my_index()?,
        );

        let change_view_limit = self.context.m();
        for (&validator_index, entry) in self
            .context
            .last_change_views
            .iter()
            .take(change_view_limit)
        {
            if entry.invocation_script.is_empty() {
                continue;
            }
            recovery
                .change_view_messages
                .push(ChangeViewPayloadCompact {
                    validator_index,
                    original_view_number: entry.original_view,
                    timestamp: entry.timestamp,
                    invocation_script: entry.invocation_script.clone(),
                });
        }

        let primary_index = self.context.primary_index();
        let has_prepare_request_invocation = self
            .context
            .prepare_request_invocation
            .as_ref()
            .is_some_and(|inv| !inv.is_empty());
        let include_prepare_request =
            self.context.prepare_request_received && has_prepare_request_invocation;

        if include_prepare_request {
            let prepare_request = PrepareRequestMessage::new(
                self.context.block_index,
                self.context.view_number,
                primary_index,
                self.context.version,
                self.context.prev_hash,
                self.context.proposed_timestamp,
                self.context.nonce,
                self.context.proposed_tx_hashes.clone(),
            );
            recovery.prepare_request_message = Some(prepare_request);

            if let Some(invocation_script) = self.context.prepare_request_invocation.clone() {
                recovery
                    .preparation_messages
                    .push(PreparationPayloadCompact {
                        validator_index: primary_index,
                        invocation_script,
                    });
            }
        } else {
            let mut counts = std::collections::HashMap::new();
            for hash in self.context.prepare_response_hashes.values() {
                *counts.entry(*hash).or_insert(0usize) += 1;
            }
            let majority = counts
                .into_iter()
                .max_by_key(|(_, count)| *count)
                .map(|(hash, _)| hash);
            if let Some(hash) = majority.or(self.context.preparation_hash) {
                recovery.preparation_hash = Some(hash);
            }
        }

        for (&validator_index, invocation_script) in &self.context.prepare_responses {
            if invocation_script.is_empty() {
                continue;
            }
            if validator_index == primary_index && include_prepare_request {
                continue;
            }
            if !include_prepare_request
                && let Some(selected_hash) = recovery.preparation_hash
                && self.context.prepare_response_hashes.get(&validator_index)
                    != Some(&selected_hash)
            {
                continue;
            }
            recovery
                .preparation_messages
                .push(PreparationPayloadCompact {
                    validator_index,
                    invocation_script: invocation_script.clone(),
                });
        }
        recovery
            .preparation_messages
            .sort_by_key(|p| p.validator_index);

        // C# includes stored commits only after this node has sent its own Commit
        // (`CommitSent`), skipping any entry without a witness invocation script.
        if self.context.has_sent_commit() {
            for (&validator_index, signature) in &self.context.commits {
                let Some(invocation_script) = self
                    .context
                    .commit_invocations
                    .get(&validator_index)
                    .filter(|inv| !inv.is_empty())
                    .cloned()
                else {
                    continue;
                };
                let commit_view = self
                    .context
                    .commit_view_numbers
                    .get(&validator_index)
                    .copied()
                    .unwrap_or(self.context.view_number);
                recovery.commit_messages.push(CommitPayloadCompact {
                    view_number: commit_view,
                    validator_index,
                    signature: signature.clone(),
                    invocation_script,
                });
            }
            for (&validator_index, (commit_view, signature, invocation_script)) in
                &self.pending_commits
            {
                if self.context.commits.contains_key(&validator_index)
                    || invocation_script.is_empty()
                {
                    continue;
                }
                recovery.commit_messages.push(CommitPayloadCompact {
                    view_number: *commit_view,
                    validator_index,
                    signature: signature.clone(),
                    invocation_script: invocation_script.clone(),
                });
            }
        }

        Ok(recovery)
    }
}
