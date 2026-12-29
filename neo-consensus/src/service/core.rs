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
    /// Locally accepted PrepareRequest (block hash, local receipt time in ms).
    /// Transient only. The receipt clock is local and not restored on replay.
    pub(super) accepted_prepare: Option<(neo_primitives::UInt256, u64)>,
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
    /// Optional injectable clock returning Unix milliseconds (defaults to system wall clock).
    pub(super) clock: Option<Arc<dyn Fn() -> u64 + Send + Sync>>,
    /// Optional injectable nonce generator (defaults to `neo_primitives::random::random_u64`).
    pub(super) nonce_source: Option<Arc<dyn Fn() -> u64 + Send + Sync>>,
    /// Set once the commit quorum is reached but `BlockCommitted` has not been
    /// delivered yet.
    ///
    /// Publication uses a bounded event channel, so `try_send` can fail
    /// transiently. While this flag is set the round is already decided: the
    /// finalization must be retried instead of being replaced by a view change,
    /// and `ConsensusState::Committed` must not be recorded until the event is
    /// actually published.
    pub(super) finalization_pending: bool,
    /// Set once a backup attempted to send `PrepareResponse` and failed before
    /// delivery (e.g. signing or bounded channel backpressure), so timer ticks
    /// retry it before advancing the view.
    pub(super) prepare_response_pending: bool,
    /// Set once this validator started signing/broadcasting its own `Commit`
    /// and failed before sealing it, so timer ticks retry it before timeout.
    pub(super) commit_pending: bool,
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
            .field("prepare_response_pending", &self.prepare_response_pending)
            .field("commit_pending", &self.commit_pending)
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
            accepted_prepare: None,
            is_recovering: false,
            #[cfg(test)]
            signature_verification_count: std::cell::Cell::new(0),
            pending_commits: HashMap::new(),
            finalization_pending: false,
            prepare_response_pending: false,
            commit_pending: false,
            clock: None,
            nonce_source: None,
        }
    }

    /// Overrides the local clock used for view timeouts, proposal timestamps, and
    /// replay-cache expiration (used by deterministic simulation testing).
    pub fn set_clock(&mut self, clock: Option<Arc<dyn Fn() -> u64 + Send + Sync>>) {
        self.clock = clock;
    }

    /// Overrides the block-proposal nonce generator (used by deterministic
    /// simulation testing for bit-exact single-seed replays).
    pub fn set_nonce_source(&mut self, source: Option<Arc<dyn Fn() -> u64 + Send + Sync>>) {
        self.nonce_source = source;
    }

    #[inline]
    pub(in crate::service) fn now_ms(&self) -> u64 {
        match &self.clock {
            Some(clock) => clock(),
            None => super::helpers::current_timestamp(),
        }
    }

    #[inline]
    pub(in crate::service) fn next_nonce(&self) -> u64 {
        match &self.nonce_source {
            Some(source) => source(),
            None => super::helpers::generate_nonce(),
        }
    }
}
