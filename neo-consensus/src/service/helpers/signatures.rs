use super::super::ConsensusService;
use super::time::current_timestamp;
use crate::messages::CommitMessage;
use crate::{ConsensusError, ConsensusMessageType, ConsensusResult, ConsensusSignContext};
use neo_cryptography::Crypto;
use neo_primitives::{UInt160, UInt256};
use neo_vm::ScriptBuilder;
use tracing::{debug, info, warn};

pub(in crate::service) fn invocation_script_from_signature(signature: &[u8]) -> Vec<u8> {
    let mut builder = ScriptBuilder::new();
    builder.emit_push(signature);
    builder.to_array()
}

/// Extracts signature from invocation script.
///
/// Returns `Option<&[u8]>` to avoid unnecessary allocation.
/// The signature slice is a reference into the input invocation script,
/// valid for the lifetime of the input. The `PUSHDATA1`/length layout is owned
/// by `neo-vm` and shared with ledger witness validation.
pub(in crate::service) fn signature_from_invocation_script(invocation: &[u8]) -> Option<&[u8]> {
    neo_vm::script::parse_single_signature_invocation(invocation)
}

impl ConsensusService {
    fn my_script_hash(&self) -> ConsensusResult<UInt160> {
        let my_index = self.my_index()?;
        self.context
            .validators
            .get(my_index as usize)
            .map(|validator| validator.script_hash)
            .ok_or(ConsensusError::InvalidValidatorIndex(my_index))
    }

    /// Signs data with the private key using secp256r1 ECDSA
    pub(in crate::service) fn sign(
        &self,
        data: &[u8],
        sign_context: &ConsensusSignContext,
    ) -> ConsensusResult<Vec<u8>> {
        if let Some(signer) = &self.signer {
            let script_hash = self.my_script_hash()?;
            let signature = signer.sign(data, &script_hash, sign_context)?;
            if signature.len() != 64 {
                return Err(ConsensusError::InvalidSignatureLength {
                    expected: 64,
                    got: signature.len(),
                });
            }
            return Ok(signature);
        }

        #[cfg(test)]
        {
            use neo_cryptography::Secp256r1Crypto;
            use zeroize::Zeroizing;

            if self.private_key.len() != 32 {
                return Err(ConsensusError::state_error(
                    "Consensus signing key not available",
                ));
            }

            let mut key_bytes = Zeroizing::new([0u8; 32]);
            key_bytes.copy_from_slice(&self.private_key);

            Secp256r1Crypto::sign_prehash(&Crypto::sha256(data), &key_bytes)
                .map(|sig| sig.to_vec())
                .map_err(|e| {
                    warn!(error = %e, "ECDSA signing failed");
                    ConsensusError::state_error(format!("ECDSA signing failed: {e}"))
                })
        }

        #[cfg(not(test))]
        Err(ConsensusError::state_error(
            "Consensus signing requires an external ConsensusSigner in production",
        ))
    }

    /// Block sign data, i.e. C# `Block.GetSignData(network)`: `[network:4][block_hash:32]`.
    pub(in crate::service) fn block_sign_data(&self, hash: &UInt256) -> Vec<u8> {
        let mut sign_data = Vec::with_capacity(4 + 32);
        sign_data.extend_from_slice(&self.network.to_le_bytes());
        sign_data.extend_from_slice(&hash.as_bytes());
        sign_data
    }

    /// Signs a block hash
    pub(in crate::service) fn sign_block_hash(&self, hash: &UInt256) -> ConsensusResult<Vec<u8>> {
        let sign_data = self.block_sign_data(hash);
        self.sign(
            &sign_data,
            &ConsensusSignContext {
                block_index: self.context.block_index,
                view_number: self.context.view_number,
                message_type: ConsensusMessageType::Commit,
                proposal_digest: Some(*hash),
                commit_block_hash: true,
            },
        )
    }

    /// Broadcast this validator's Commit for the locally verified proposal.
    ///
    /// Fail-closed: without `can_sign_commit()` the node withholds rather than
    /// signing a zero/default hash. Idempotent for the current view.
    pub(in crate::service) fn try_broadcast_own_commit(&mut self) -> ConsensusResult<()> {
        let Some(my_index) = self.context.my_index else {
            return Ok(());
        };

        if self.context.commit_view_numbers.get(&my_index).copied()
            == Some(self.context.view_number)
        {
            return Ok(());
        }

        if !self.context.can_sign_commit() {
            warn!(
                block_index = self.context.block_index,
                responses = self.context.prepare_responses.len(),
                "Enough PrepareResponses but no verified proposal; withholding Commit"
            );
            return Ok(());
        }

        let block_hash = self
            .context
            .proposed_block_hash
            .expect("can_sign_commit guarantees proposed_block_hash");

        info!(
            block_index = self.context.block_index,
            responses = self.context.prepare_responses.len(),
            "Sending Commit for verified proposal"
        );

        let signature = self.sign_block_hash(&block_hash)?;
        let commit = CommitMessage::new(
            self.context.block_index,
            self.context.view_number,
            my_index,
            signature.clone(),
        );

        let payload = self.create_payload(ConsensusMessageType::Commit, commit.serialize())?;
        let commit_witness = payload.witness.clone();
        let commit_invocation = invocation_script_from_signature(&commit_witness);

        // Record the exact local signature before any event can expose it. The
        // broadcast helper derives its permit from this post-signing state.
        self.context
            .add_commit(my_index, self.context.view_number, signature)?;
        if !commit_witness.is_empty() {
            self.context
                .commit_invocations
                .insert(my_index, commit_invocation);
        }
        self.context.seal_commit_persistence_permit()?;
        self.broadcast(payload)?;
        self.context
            .change_timer(current_timestamp(), self.context.expected_block_time);
        self.check_commits()?;
        Ok(())
    }

    /// Verifies a signature against a public key
    pub(in crate::service) fn verify_signature(
        &self,
        data: &[u8],
        signature: &[u8],
        validator_index: u8,
    ) -> bool {
        use neo_cryptography::Secp256r1Crypto;

        // Get the validator's public key
        let Some(validator) = self.context.validators.get(validator_index as usize) else {
            return false;
        };

        // Verify signature length (64 bytes for secp256r1)
        if signature.len() != 64 {
            debug!(
                expected = 64,
                got = signature.len(),
                "Invalid signature length"
            );
            return false;
        }

        let mut sig_bytes = [0u8; 64];
        sig_bytes.copy_from_slice(signature);

        // Get public key bytes
        let pub_key_bytes = validator.public_key.encoded();

        // Test hook: count actual secp256r1 executions so replay-protection
        // tests can assert rejected replays never reach this point.
        #[cfg(test)]
        self.signature_verification_count
            .set(self.signature_verification_count.get() + 1);

        match Secp256r1Crypto::verify_prehash(&Crypto::sha256(data), &sig_bytes, &pub_key_bytes) {
            Ok(valid) => valid,
            Err(e) => {
                debug!(error = %e, "Signature verification failed");
                false
            }
        }
    }

    /// Authenticates a received consensus payload: rejects an empty witness and
    /// a witness that does not verify against the sender's validator key.
    ///
    /// `message` names the payload type for logs and errors (e.g. `"PrepareRequest"`).
    pub(in crate::service) fn verify_payload_signature(
        &self,
        payload: &crate::messages::ConsensusPayload,
        message: &str,
    ) -> ConsensusResult<()> {
        if payload.witness.is_empty() {
            warn!(
                validator = payload.validator_index,
                "{} missing witness", message
            );
            return Err(ConsensusError::signature_failed(format!(
                "{message} missing witness"
            )));
        }
        let sign_data = self.dbft_sign_data(payload)?;
        if !self.verify_signature(&sign_data, &payload.witness, payload.validator_index) {
            warn!(
                validator = payload.validator_index,
                "{} signature verification failed", message
            );
            return Err(ConsensusError::signature_failed(format!(
                "{message} signature invalid"
            )));
        }
        Ok(())
    }
}
