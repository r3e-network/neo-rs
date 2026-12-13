use super::ConsensusEvent;
use crate::ConsensusSigner;
use crate::context::{ConsensusContext, ValidatorInfo};
use std::collections::HashMap;
use std::sync::Arc;
use tokio::sync::mpsc;
#[cfg(test)]
use zeroize::Zeroizing;

/// The main consensus service implementing dBFT 2.0
pub struct ConsensusService {
    /// Consensus context
    pub(super) context: ConsensusContext,
    /// Network magic number
    pub(super) network: u32,
    /// Test-only private key fallback for consensus unit tests.
    /// Production builds can sign only through `ConsensusSigner`.
    #[cfg(test)]
    pub(super) private_key: Zeroizing<Vec<u8>>,
    /// Optional signer for consensus messages (wallet/HSM/external signer).
    pub(super) signer: Option<Arc<dyn ConsensusSigner>>,
    /// Event sender
    pub(super) event_tx: mpsc::Sender<ConsensusEvent>,
    /// Whether the service is running
    pub(super) running: bool,
    /// True only while replaying a RecoveryMessage payload set.
    pub(super) is_recovering: bool,
    /// Test-only count of secp256r1 verifications executed by
    /// `verify_signature`. Lets replay-protection tests prove that a
    /// rejected replay skips verification while fresh traffic still hits it
    /// (non-zero executed counts on both sides of the assertion).
    #[cfg(test)]
    pub(super) signature_verification_count: std::cell::Cell<usize>,
    /// Current-view commits received before the proposal block hash is known.
    ///
    /// C# stores these payloads and re-verifies them once the header exists
    /// (`OnMessage.cs:122-130`). Dropping them made a late/restarted node
    /// unable to reach M commits after recovery installed the proposal.
    /// Key: validator index; value: (view, signature, invocation script).
    pub(super) pending_commits: HashMap<u8, (u8, Vec<u8>, Vec<u8>)>,
    /// Set once the commit quorum is reached but `BlockCommitted` has not been
    /// delivered yet.
    ///
    /// Publication uses a bounded event channel, so `try_send` can fail
    /// transiently. While this flag is set the round is already decided: the
    /// finalization must be retried instead of being replaced by a view change,
    /// and `ConsensusState::Committed` must not be recorded until the event is
    /// actually published.
    pub(super) finalization_pending: bool,
}

impl std::fmt::Debug for ConsensusService {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ConsensusService")
            .field("block_index", &self.context.block_index)
            .field("view_number", &self.context.view_number)
            .field("network", &self.network)
            .field("running", &self.running)
            .field("is_recovering", &self.is_recovering)
            .field("has_signer", &self.signer.is_some())
            .field("finalization_pending", &self.finalization_pending)
            .finish_non_exhaustive()
    }
}

impl ConsensusService {
    /// Creates a new consensus service
    #[must_use]
    pub fn new(
        network: u32,
        validators: Vec<ValidatorInfo>,
        my_index: Option<u8>,
        private_key: Vec<u8>,
        event_tx: mpsc::Sender<ConsensusEvent>,
    ) -> Self {
        let context = ConsensusContext::new(0, validators, my_index, None);
        Self::with_context(network, context, private_key, event_tx)
    }

    /// Creates a consensus service from a pre-loaded context (recovery logs).
    #[must_use]
    pub fn with_context(
        network: u32,
        context: ConsensusContext,
        private_key: Vec<u8>,
        event_tx: mpsc::Sender<ConsensusEvent>,
    ) -> Self {
        #[cfg(not(test))]
        let _ = private_key;
        Self {
            context,
            network,
            #[cfg(test)]
            private_key: Zeroizing::new(private_key),
            signer: None,
            event_tx,
            running: false,
            is_recovering: false,
            #[cfg(test)]
            signature_verification_count: std::cell::Cell::new(0),
            pending_commits: HashMap::new(),
            finalization_pending: false,
        }
    }
}
