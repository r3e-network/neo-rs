use super::*;

#[cfg(test)]
use super::controller::WalletConsensusSigner;
use super::policy::fetch_block_timestamp;
use super::proposal::PREPARATION_LEAD;
use super::recovery::{
    CommitFailure, accept_recovery_context, open_recovery_store, resolve_recovery_path,
};

use neo_consensus::{
    ChangeViewReason, ConsensusContext, ConsensusEvent, ConsensusMessageType, ConsensusPayload,
    RecoveryResumeAction, recovery_resume_action, should_request_recovery_on_start,
};
use neo_p2p::p2p::local_node::RelayInventory;
use neo_primitives::time_provider::TimeProvider;
use neo_protocol::payloads::Block;
use std::time::Duration;
use tokio::sync::{broadcast, mpsc};
use tokio_util::sync::CancellationToken;
use tracing::{debug, warn};

#[cfg(test)]
mod recovery_tests;

// The service stops after queuing BlockCommitted. Keep that exact decision
// separate from pending_block, which is already authorized for publication.
pub(super) struct BlockRetry {
    hash: UInt256,
    data: BlockData,
    due: tokio::time::Instant,
    delay: Duration,
}

impl ConsensusActor {
    #[cfg(test)]
    pub(super) fn new(
        system: Arc<neo_system::NeoSystem>,
        settings: DbftSettings,
        wallet: Arc<dyn Wallet>,
    ) -> Self {
        Self::new_with_signer(
            system,
            settings,
            Arc::new(WalletConsensusSigner::new(wallet)),
        )
    }

    pub(super) fn new_with_signer(
        system: Arc<neo_system::NeoSystem>,
        settings: DbftSettings,
        signer: Arc<dyn neo_consensus::ConsensusSigner>,
    ) -> Self {
        let recovery_path = resolve_recovery_path(&settings.recovery_logs);
        let recovery_store = open_recovery_store(&system, &settings);
        let base_dir = recovery_path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| std::path::Path::new("."));
        let flight_dir = base_dir.join("flight-recorder");
        let shadow_canary = crate::ops::shadow_canary::ShadowCanaryGuard::from_env()
            .map(|opt| opt.map(Arc::new))
            .map_err(|err| err.to_string());
        if let Err(ref err) = shadow_canary {
            tracing::error!(
                target: "neo::consensus",
                error = %err,
                "failed to initialize shadow canary guard; dBFT broadcasts will fail closed"
            );
        }
        let flight_recorder = crate::ops::flight_recorder::FlightRecorder::new(
            crate::ops::flight_recorder::DEFAULT_FLIGHT_RECORDER_CAPACITY,
            30_000,
            crate::ops::flight_recorder::DEFAULT_SLOW_BLOCK_THRESHOLD_MS,
            flight_dir,
        );
        Self {
            system,
            settings,
            signer,
            service: None,
            round: Arc::default(),
            watchdog: None,
            stopping: CancellationToken::new(),
            event_rx: None,
            proposal_transactions: HashMap::new(),
            candidate_template: None,
            pending_authorization: None,
            pending_block: None,
            missing_transactions: None,
            proposal_rejected: false,
            current_block_index: None,
            current_view: 0,
            current_prev_hash: None,
            prev_timestamp: None,
            iara_enabled: false,
            carries_verification_script: true,
            last_persist_instant: None,
            validators: Vec::new(),
            validator_infos: Vec::new(),
            my_index: None,
            recovery_path,
            recovery_store,
            recovery_requested: false,
            shadow_canary,
            flight_recorder,
        }
    }

    pub(super) fn current_time_ms() -> u64 {
        let millis = TimeProvider::current().utc_now_timestamp_millis();
        if millis < 0 { 0 } else { millis as u64 }
    }

    pub(super) fn reset_round_state(&mut self) {
        self.candidate_template = None;
        self.proposal_transactions.clear();
        self.pending_authorization = None;
        self.pending_block = None;
        self.missing_transactions = None;
        self.proposal_rejected = false;
    }

    pub(super) fn sync_view_from_service(&mut self) {
        if let Some(service) = &self.service {
            let context = service.context();
            self.apply_view(context.block_index, context.view_number);
        }
    }

    // A timer or relay callback can observe the new view before its queued ViewChanged.
    fn apply_view(&mut self, height: u32, view: u8) {
        if view == self.current_view {
            return;
        }
        if view > self.current_view {
            crate::ops::metrics::record_consensus_view_change(height, view);
            if let Some(dump_path) = self.flight_recorder.record(
                crate::ops::flight_recorder::FlightEvent::ConsensusViewChange {
                    timestamp_ms: Self::current_time_ms(),
                    height,
                    new_view: view,
                    reason: "view_transition".to_string(),
                },
            ) {
                warn!(
                    target: "neo::consensus",
                    height,
                    new_view = view,
                    path = %dump_path.display(),
                    "dBFT view change recorded to flight-recorder snapshot"
                );
            }
        }
        self.current_view = view;
        self.reset_round_state();
    }

    fn export_consensus_snapshot(&self, event: &'static str) {
        let Some(service) = self.service.as_ref() else {
            return;
        };
        let context = service.context();
        let progress = DbftProgress::read(
            context,
            self.missing_transactions.as_ref().map(HashSet::len),
            self.proposal_rejected,
        );
        self.round
            .lock()
            .publish(progress, std::time::Instant::now());
        let phase = if progress.commits > 0 {
            "commit"
        } else if progress.proposal_received {
            "prepare"
        } else {
            "proposal"
        };
        debug!(
            target: "neo::consensus",
            event,
            height = progress.height,
            view = context.view_number,
            phase,
            role = if context.is_primary() { "primary" } else { "backup" },
            quorum = progress.quorum,
            prepare_votes = progress.preparations,
            commit_votes = progress.commits,
            height_commits = progress.height_commits,
            change_view_votes = ?progress.change_view_votes,
            requested_view = ?progress.requested_view,
            missing_transactions = ?progress.missing_transactions,
            recovery_active = service.is_recovering(),
            signing_authority_available = self.my_index.is_some(),
            active_validators = progress.observed_seats,
            expected_validators = self.validators.len(),
            "consensus state snapshot"
        );
        #[cfg(feature = "ai-diagnostics")]
        {
            let fields = std::collections::BTreeMap::from([
                (
                    "signing_height".to_owned(),
                    serde_json::json!(progress.height),
                ),
                ("view".to_owned(), serde_json::json!(context.view_number)),
                ("phase".to_owned(), serde_json::json!(phase)),
                ("event".to_owned(), serde_json::json!(event)),
                (
                    "active_validators".to_owned(),
                    serde_json::json!(progress.observed_seats),
                ),
                (
                    "expected_validators".to_owned(),
                    serde_json::json!(self.validators.len()),
                ),
                (
                    "recovery_active".to_owned(),
                    serde_json::json!(service.is_recovering()),
                ),
            ]);
            crate::ai_agent_host::try_export_live_consensus_snapshot(fields);
        }
    }

    fn load_validators(&self) -> Vec<neo_cryptography::ECPoint> {
        load_validators(&self.system)
    }

    fn build_validator_infos(validators: &[neo_cryptography::ECPoint]) -> Vec<ValidatorInfo> {
        validators
            .iter()
            .enumerate()
            .map(|(idx, pubkey)| ValidatorInfo {
                index: idx as u8,
                public_key: pubkey.clone(),
                script_hash: Contract::create_signature_contract(pubkey.clone()).script_hash(),
            })
            .collect()
    }

    fn find_signing_key(&self, validators: &[neo_cryptography::ECPoint]) -> Option<u8> {
        find_signing_key_for_signer(self.signer.as_ref(), validators)
    }

    fn install_service(
        &mut self,
        service: ConsensusService,
        event_rx: mpsc::Receiver<ConsensusEvent>,
    ) {
        self.event_rx = Some(event_rx);
        self.service = Some(service);
    }

    fn deactivate(&mut self, state: DbftRound) {
        *self.round.lock() = state;
        self.service = None;
        self.event_rx = None;
        self.my_index = None;
        self.recovery_requested = false;
        self.current_block_index = match state {
            DbftRound::Standby(height) => Some(height),
            _ => None,
        };
        self.current_prev_hash = None;
        self.reset_round_state();
    }

    fn refresh_role_round(&mut self) -> anyhow::Result<()> {
        let next = self.system.current_block_index().checked_add(1);
        let Some(next) = next.filter(|&h| at_signing_tip(&self.system, h)) else {
            self.deactivate(DbftRound::Waiting);
            return Ok(());
        };
        // A wallet can be locked mid-round or while waiting for a seat.
        // Check only local availability, never unlock a key or request a signature.
        let same_round = self.current_block_index == Some(next);
        let account = self.settings.role.and_then(|r| r.account).or_else(|| {
            self.my_index
                .filter(|_| same_round)
                .map(|index| self.validator_infos[usize::from(index)].script_hash)
        });
        if account.is_some_and(|key| !self.signer.can_sign(&key)) {
            self.deactivate(DbftRound::SignerUnavailable(next));
            return Ok(());
        }
        if same_round {
            return Ok(());
        }
        let snapshot = self.system.try_read_snapshot()?;
        let settings = self.system.settings();
        let election = Election::read(&snapshot, settings)?;
        anyhow::ensure!(
            election.height.checked_add(1) == Some(next),
            "chain moved during election check"
        );
        let next_consensus = election.next_consensus(&snapshot, settings, next)?;
        drop(snapshot);
        let was_active = self.service.is_some();
        self.enter_round(
            next,
            election.hash,
            election.timestamp,
            election.validators,
            next_consensus,
        );
        if self.service.is_some() {
            if !was_active {
                tracing::info!(target: "neo::consensus", next, "validator seat active");
                self.request_recovery_on_start();
            }
        } else if was_active {
            tracing::info!(target: "neo::consensus", next, "validator seat no longer active");
        }
        Ok(())
    }

    fn start_round(&mut self, block_index: u32, prev_hash: UInt256, prev_timestamp: u64) {
        let validators = self.load_validators();
        let next_consensus = compute_next_consensus(&self.system, block_index, &validators);
        self.enter_round(
            block_index,
            prev_hash,
            prev_timestamp,
            validators,
            next_consensus,
        );
    }

    fn enter_round(
        &mut self,
        block_index: u32,
        prev_hash: UInt256,
        prev_timestamp: u64,
        validators: Vec<neo_cryptography::ECPoint>,
        next_consensus: neo_primitives::UInt160,
    ) {
        self.start_or_resume_service(
            block_index,
            prev_hash,
            prev_timestamp,
            validators,
            next_consensus,
        );
        // Both named roles and legacy [consensus] reach this point. A failed
        // start clears the service and sets Waiting or Standby. Preserve it.
        if self.service.is_some() {
            *self.round.lock() = DbftRound::Validating {
                height: block_index,
                sample: None,
            };
            self.export_consensus_snapshot("round_started");
        }
    }

    fn start_or_resume_service(
        &mut self,
        block_index: u32,
        prev_hash: UInt256,
        prev_timestamp: u64,
        validators: Vec<neo_cryptography::ECPoint>,
        next_consensus: neo_primitives::UInt160,
    ) {
        self.reset_round_state();
        self.current_block_index = Some(block_index);
        self.current_view = 0;
        self.current_prev_hash = Some(prev_hash);
        self.prev_timestamp = Some(prev_timestamp);

        let validator_infos = Self::build_validator_infos(&validators);
        let my_index = self.find_signing_key(&validators);
        let network = self.system.settings().network;
        let signer = Arc::clone(&self.signer);

        self.validators = validators;
        self.validator_infos.clone_from(&validator_infos);
        self.my_index = my_index;

        let Some(my_index) = my_index else {
            // Explicit roles already report seat transitions. An incumbent
            // can lose its seat and subsequently be elected again.
            if self.settings.role.is_none() {
                warn!(target: "neo", "dBFT wallet has no signable validator account; consensus disabled");
            }
            // Cache a missed seat only when the pinned account really is
            // absent. An elected but temporarily locked account can become
            // available again without another block being produced.
            let standby = self.settings.role.is_none_or(|role| {
                role.account.is_some_and(|account| {
                    !self
                        .validator_infos
                        .iter()
                        .any(|v| v.script_hash == account)
                })
            });
            self.deactivate(if standby {
                DbftRound::Standby(block_index)
            } else {
                DbftRound::Waiting
            });
            return;
        };
        let expected_block_time = match self.system.time_per_block() {
            Ok(duration) => duration.as_millis() as u64,
            Err(err) => {
                warn!(
                    target: "neo",
                    error = %err,
                    "ledger current-block pointer unreadable; consensus round refused"
                );
                self.deactivate(DbftRound::Waiting);
                return;
            }
        };
        let max_transactions_per_block = self.system.settings().max_transactions_per_block as usize;
        if let Some(watch) = &self.watchdog {
            watch.set_block_time(Duration::from_millis(expected_block_time));
        }
        let now = Self::current_time_ms();
        if !self.iara_enabled {
            let store_cache = self.system.store_cache();
            self.iara_enabled = neo_execution::native::PolicyContract::is_hardfork_enabled(
                self.system.settings(),
                store_cache.data_cache(),
                neo_protocol::Hardfork::HfIara,
                block_index,
            );
        }
        let block_version = u32::from(self.iara_enabled);
        self.carries_verification_script =
            read_carries_verification_script(&self.system, block_version, &prev_hash);

        let mut use_recovery = None;
        if !self.settings.ignore_recovery_logs {
            if self.recovery_store.is_some() {
                use_recovery = accept_recovery_context(
                    self.load_recovery_from_store(validator_infos.clone(), Some(my_index)),
                    block_index,
                );
            } else {
                let fallback_path = if self.recovery_path.is_dir() {
                    self.recovery_path.join("consensus.context")
                } else {
                    self.recovery_path.clone()
                };
                if fallback_path.is_file() {
                    let loaded = match ConsensusContext::load(
                        &fallback_path,
                        validator_infos.clone(),
                        Some(my_index),
                    ) {
                        Ok(context) => Some(context),
                        Err(err) => {
                            warn!(target: "neo", %err, "failed to load consensus recovery log");
                            None
                        }
                    };
                    use_recovery = accept_recovery_context(loaded, block_index);
                }
            }
        }

        if let Some(context) = use_recovery {
            let restored_view = context.view_number;
            let resume_action = recovery_resume_action(&context);
            let (event_tx, event_rx) = mpsc::channel(256);
            let mut service =
                ConsensusService::with_context(network, context, Vec::new(), event_tx);
            service.set_signer(Some(signer.clone()));
            service.set_expected_block_time(expected_block_time);
            service.set_max_transactions_per_block(max_transactions_per_block);
            service.set_prev_timestamp(prev_timestamp);
            service.set_next_consensus(next_consensus);
            if let Err(err) = service.resume(now, prev_hash, block_version) {
                warn!(target: "neo", %err, "failed to resume consensus from recovery log");
                self.deactivate(DbftRound::Waiting);
                return;
            }
            // Resuming an existing view is not a new transition.
            self.current_view = restored_view;
            self.install_service(service, event_rx);
            self.sync_view_from_service();
            match resume_action {
                RecoveryResumeAction::AnnounceEmptyProposal => {
                    if let Some(service) = self.service.as_mut() {
                        let _ = service.on_transactions_received(Vec::new());
                    }
                    self.sync_view_from_service();
                }
                RecoveryResumeAction::RebuildPrepareResponse => self.try_prepare_response(now),
            }
            return;
        }

        if let Some(service) = self.service.as_mut() {
            service.update_validators(validator_infos, Some(my_index));
            service.set_signer(Some(signer.clone()));
            service.set_expected_block_time(expected_block_time);
            service.set_max_transactions_per_block(max_transactions_per_block);
            if let Err(err) = service.start_from_persisted(
                block_index,
                now,
                prev_hash,
                prev_timestamp,
                block_version,
            ) {
                warn!(target: "neo", %err, "failed to start consensus round");
                self.deactivate(DbftRound::Waiting);
                return;
            }
            service.set_next_consensus(next_consensus);
            return;
        }

        let (event_tx, event_rx) = mpsc::channel(256);
        let mut service = ConsensusService::new(
            network,
            validator_infos,
            Some(my_index),
            Vec::new(),
            event_tx,
        );
        service.set_signer(Some(signer));
        service.set_expected_block_time(expected_block_time);
        service.set_max_transactions_per_block(max_transactions_per_block);
        if let Err(err) =
            service.start_from_persisted(block_index, now, prev_hash, prev_timestamp, block_version)
        {
            warn!(target: "neo", %err, "failed to start consensus round");
            self.deactivate(DbftRound::Waiting);
            return;
        }
        service.set_next_consensus(next_consensus);
        self.install_service(service, event_rx);
    }

    fn start_from_chain(&mut self) {
        if self.settings.role.is_some() {
            if let Err(error) = self.refresh_role_round() {
                self.deactivate(DbftRound::Waiting);
                warn!(target: "neo::consensus", %error, "waiting for a consistent election snapshot");
            }
            return;
        }
        let current_height = self.system.current_block_index();
        let prev_hash = self
            .system
            .block_hash_at(current_height)
            .unwrap_or_default();
        let prev_timestamp = fetch_block_timestamp(&self.system, current_height).unwrap_or(0);
        self.start_round(current_height.saturating_add(1), prev_hash, prev_timestamp);
        self.request_recovery_on_start();
    }

    fn request_recovery_on_start(&mut self) {
        if self.recovery_requested {
            return;
        }

        let Some(service) = self.service.as_mut() else {
            return;
        };

        let outcome = if should_request_recovery_on_start(service.context()) {
            Some(service.request_recovery())
        } else {
            None
        };
        self.recovery_requested = true;
        if let Some(Err(err)) = outcome {
            warn!(target: "neo", %err, "failed to request consensus recovery");
        }
    }

    fn on_persist_completed(&mut self, block: Block) {
        let now_inst = std::time::Instant::now();
        // Record actual persistence execution latency rather than the ~15s inter-block
        // interval (measuring inter-block elapsed time triggered a slow-block flight-recorder
        // snapshot fsync on every single normal block).
        let duration_us = self.system.execution_stats().last_block_persist_us();
        self.last_persist_instant = Some(now_inst);
        let next_index = block.index().saturating_add(1);
        let hash = block.hash();
        let _ =
            self.flight_recorder
                .record(crate::ops::flight_recorder::FlightEvent::BlockPersist {
                    timestamp_ms: Self::current_time_ms(),
                    height: block.index(),
                    tx_count: block.transactions.len(),
                    duration_us,
                    conflicts: 0,
                });
        debug!(
            target: "neo::consensus",
            block_index = block.index(),
            block_hash = %hash,
            transaction_count = block.transactions.len(),
            "consensus block persisted"
        );
        // C# compares PrepareRequest.Timestamp against the parent header's
        // timestamp. Using local wall-clock time here rejects honest proposals
        // that were built before this node finished persisting the parent.
        let prev_timestamp = block.header.timestamp();
        self.candidate_template = None;
        #[cfg(feature = "ai-diagnostics")]
        crate::ai_agent_host::set_unpersisted_commit(&self.system, false);
        if self.settings.role.is_some() {
            self.start_from_chain();
        } else {
            self.start_round(next_index, hash, prev_timestamp);
        }
    }

    fn on_timer_tick(&mut self) {
        if self.settings.role.is_some() {
            self.start_from_chain();
            if self.service.is_none() {
                return;
            }
        }
        let now = Self::current_time_ms();
        self.try_prepare_response(now);
        self.try_finalize_pending_block(now);

        let reason = if self
            .missing_transactions
            .as_ref()
            .is_some_and(|missing| !missing.is_empty())
        {
            ChangeViewReason::TxNotFound
        } else {
            ChangeViewReason::Timeout
        };
        let Some(service) = self.service.as_mut() else {
            return;
        };
        if let Err(err) = service.on_timer_tick_with_reason(now, reason) {
            warn!(target: "neo", %err, ?reason, "failed to process consensus timer");
        }
        self.sync_view_from_service();
        self.export_consensus_snapshot("timer");
    }

    pub(super) fn should_drop_broadcast_message(&self, payload: &ConsensusPayload) -> bool {
        if self.stopping.is_cancelled()
            || (self.settings.role.is_some() && !at_signing_tip(&self.system, payload.block_index))
        {
            return true;
        }
        // `ChangeView` payloads carry the view being left (`target_view - 1`),
        // so a view transition updates `self.current_view` to `target_view`
        // before this queued broadcast is delivered.
        let effective_view = if payload.message_type == ConsensusMessageType::ChangeView {
            payload.view_number.saturating_add(1)
        } else {
            payload.view_number
        };
        self.current_block_index
            .is_some_and(|block_index| payload.block_index != block_index)
            || effective_view < self.current_view
    }

    pub(super) async fn on_service_event(&mut self, event: ConsensusEvent) {
        match event {
            ConsensusEvent::BroadcastMessage(payload) => {
                if self.should_drop_broadcast_message(&payload) {
                    return;
                }
                self.broadcast_consensus_message(payload).await;
            }
            ConsensusEvent::RequestTransactions {
                block_index,
                max_count,
            } => {
                if self
                    .current_block_index
                    .is_some_and(|current| block_index != current)
                {
                    return;
                }
                self.propose_transactions(max_count);
            }
            ConsensusEvent::BlockCommitted {
                block_index,
                block_hash,
                block_data,
            } => {
                if block_index == block_data.block_index && self.pending_authorization.is_none() {
                    self.publish_final_block(block_hash, block_data, Duration::from_secs(1))
                        .await;
                }
            }
            ConsensusEvent::ViewChanged {
                block_index,
                new_view,
                ..
            } => {
                if self
                    .current_block_index
                    .is_some_and(|current| block_index != current)
                    || new_view < self.current_view
                {
                    return;
                }
                self.apply_view(block_index, new_view);
                self.export_consensus_snapshot("view_changed");
            }
        }
    }

    fn final_block_is_current(&self, height: u32, hash: UInt256) -> bool {
        let Some(service) = &self.service else {
            return false;
        };
        let ctx = service.context();
        !self.stopping.is_cancelled()
            && !service.is_running()
            && self.current_block_index == Some(height)
            && self.current_prev_hash == Some(ctx.prev_hash)
            && self.my_index.is_some()
            && self.my_index == ctx.my_index
            && ctx.block_index == height
            && ctx.view_number == self.current_view
            && ctx.proposed_block_hash == Some(hash)
            && self.system.current_block_index().checked_add(1) == Some(height)
            && (self.settings.role.is_none() || at_signing_tip(&self.system, height))
    }

    async fn publish_final_block(&mut self, hash: UInt256, data: BlockData, delay: Duration) {
        let height = data.block_index;
        if !self.final_block_is_current(height, hash)
            || !self.check_shadow_canary(height).await
            || !self.final_block_is_current(height, hash)
        {
            return;
        }
        let authorization = self.authorize_block_commit(&data);
        // The chain or cancellation token can change during durable I/O.
        if !self.final_block_is_current(height, hash) {
            return;
        }
        match authorization {
            Err(CommitFailure::InvalidPermit) => {
                tracing::error!(target: "neo", height, "invalid final block Commit permit; withholding block");
            }
            Err(CommitFailure::Storage) => {
                self.pending_authorization = Some(BlockRetry {
                    hash,
                    data,
                    due: tokio::time::Instant::now() + delay,
                    delay,
                });
            }
            Ok(()) => {
                #[cfg(feature = "ai-diagnostics")]
                crate::ai_agent_host::set_unpersisted_commit(&self.system, true);
                self.pending_block = Some(data);
                self.try_finalize_pending_block(Self::current_time_ms());
            }
        }
    }

    async fn retry_final_block(&mut self, now: tokio::time::Instant) {
        let Some(retry) = self.pending_authorization.take_if(|retry| now >= retry.due) else {
            return;
        };
        let delay = (retry.delay * 2).min(Duration::from_secs(30));
        self.publish_final_block(retry.hash, retry.data, delay)
            .await;
    }

    async fn check_shadow_canary(&self, block_index: u32) -> bool {
        match self.shadow_canary.as_ref() {
            Err(err) => {
                tracing::error!(
                    target: "neo::consensus",
                    error = %err,
                    block_index,
                    "shadow canary guard unavailable; withholding dBFT broadcast/commit"
                );
                false
            }
            Ok(Some(canary)) => {
                if block_index > 0
                    && let Some(prev_hash) = self.current_prev_hash
                    && let Err(err) = canary.verify_block_hash(block_index - 1, &prev_hash).await
                {
                    tracing::error!(
                        target: "neo::consensus",
                        error = %err,
                        block_index,
                        "shadow canary check failed; withholding dBFT broadcast/commit"
                    );
                    return false;
                }
                true
            }
            Ok(None) => true,
        }
    }

    pub(super) async fn broadcast_consensus_message(&mut self, payload: ConsensusPayload) {
        if matches!(
            payload.message_type,
            ConsensusMessageType::PrepareRequest
                | ConsensusMessageType::Commit
                | ConsensusMessageType::RecoveryMessage
        ) && !self.check_shadow_canary(payload.block_index).await
        {
            return;
        }
        // Re-check after the asynchronous canary and before publishing. The
        // worker can be retired or the tip can change while waiting.
        if self.should_drop_broadcast_message(&payload)
            || !self.authorize_consensus_payload(&payload)
        {
            return;
        }

        let Some(extensible) = self.build_extensible_payload(&payload) else {
            return;
        };

        // Before broadcasting a Primary PrepareRequest containing sealed TEE privacy
        // transactions, publish their revealed bodies into the standard verified pool
        // so fast non-TEE backups sending immediate GetData(Transaction) never race
        // against missing bodies and trigger ChangeView(TxNotFound).
        let mut prepare_reveal_public_hashes = Vec::new();
        let mut prepare_reveal_txs = Vec::new();
        if payload.message_type == neo_consensus::ConsensusMessageType::PrepareRequest
            && let Ok(req) = neo_consensus::messages::PrepareRequestMessage::deserialize_body(
                &payload.data,
                payload.block_index,
                payload.view_number,
                payload.validator_index,
            )
            && !req.transaction_hashes.is_empty()
        {
            {
                let pool = self.system.mempool();
                let pool_guard = pool.lock();
                for hash in req.transaction_hashes {
                    if pool_guard.contains_key(&hash) {
                        prepare_reveal_public_hashes.push(hash);
                    } else if let Some(tx) = self.proposal_transactions.get(&hash) {
                        prepare_reveal_txs.push(tx.clone());
                    } else {
                        prepare_reveal_public_hashes.push(hash);
                    }
                }
            }
            if !prepare_reveal_txs.is_empty() {
                let store_cache = self.system.store_cache();
                let snapshot = store_cache.data_cache();
                let settings = self.system.settings();
                let pool = self.system.mempool();
                let mut pool_guard = pool.lock();
                for tx in &prepare_reveal_txs {
                    let res = pool_guard.try_add_preverified(tx.clone(), snapshot, settings);
                    if res != neo_execution::ledger::VerifyResult::Succeed {
                        warn!(
                            target: "neo::consensus",
                            tx_hash = %tx.hash(),
                            result = ?res,
                            "revealed privacy transaction was not inserted into standard pool"
                        );
                    }
                }
            }
        }

        if self.should_drop_broadcast_message(&payload) {
            return;
        }
        if let Err(err) = self
            .system
            .local_node_handle()
            .send_directly(RelayInventory::Extensible(extensible), None)
        {
            warn!(target: "neo", %err, "failed to broadcast consensus payload");
            return;
        }

        match payload.message_type {
            ConsensusMessageType::Commit => {
                crate::ops::metrics::record_consensus_commit(
                    payload.block_index,
                    payload.view_number,
                );
                #[cfg(feature = "ai-diagnostics")]
                crate::ai_agent_host::set_unpersisted_commit(&self.system, true);
            }
            ConsensusMessageType::PrepareRequest => {
                crate::ops::metrics::record_consensus_primary_proposal(
                    payload.block_index,
                    payload.view_number,
                );
            }
            _ => {}
        }

        if !prepare_reveal_txs.is_empty() || !prepare_reveal_public_hashes.is_empty() {
            let public_hashes = prepare_reveal_public_hashes;
            let reveal_txs = prepare_reveal_txs;
            #[cfg(feature = "tee")]
            if let Some(runtime) = crate::keystore::tee_integration::active_runtime()
                && runtime.privacy_enabled()
            {
                for tx in &reveal_txs {
                    let _ = runtime.mempool.remove_transaction(&tx.hash().to_array());
                }
            }
            for tx in reveal_txs {
                if let Err(err) = self
                    .system
                    .local_node_handle()
                    .send_directly(RelayInventory::Transaction(tx), None)
                {
                    warn!(target: "neo", %err, "failed to push revealed privacy transaction for PrepareRequest");
                }
            }
            if !public_hashes.is_empty()
                && let Err(err) = self.system.local_node_handle().broadcast_inv(
                    neo_p2p::p2p::payloads::InventoryType::Transaction,
                    public_hashes,
                )
            {
                warn!(target: "neo", %err, "failed to broadcast PrepareRequest Inv(TX)");
            }
        }
    }
}

impl ConsensusActor {
    fn heartbeat(&self) {
        let Some(watch) = &self.watchdog else {
            return;
        };
        let height = self.system.current_block_index();
        let validating = self.service.as_ref().is_some_and(|svc| {
            self.my_index.is_some() && height.checked_add(1) == Some(svc.context().block_index)
        });
        watch.heartbeat(height, validating, std::time::Instant::now());
    }

    // This supplements the normal view-change and post-Commit timers. Never
    // discard votes, rewind a view or send a new vote to force progress.
    fn recover_stalled_round(&mut self) {
        let (Some(watch), Some(service), Some(seat)) =
            (&self.watchdog, &mut self.service, self.my_index)
        else {
            return;
        };
        let ctx = service.context();
        if self.stopping.is_cancelled()
            || !service.is_running()
            || self.pending_block.is_some()
            || self.system.is_draining()
            || ctx.my_index != Some(seat)
            || !should_request_recovery_on_start(ctx)
            || !at_signing_tip(&self.system, ctx.block_index)
            || !watch.recovery_due(std::time::Instant::now(), seat)
        {
            return;
        }
        let height = ctx.block_index;
        let view = ctx.view_number;
        match service.request_recovery() {
            Ok(()) => {
                watch.request_queued();
                warn!(target:"neo::consensus",height, view, "queued a dBFT RecoveryRequest after sustained lack of block progress");
            }
            Err(error) => {
                warn!(target:"neo::consensus", height, view, %error, "unable to queue dBFT recovery");
            }
        }
    }

    /// Runs the dBFT consensus event loop until cancelled.
    pub(super) async fn run(mut self, cancel: CancellationToken, manual_start: bool) {
        self.stopping = cancel.clone();
        if cancel.is_cancelled() {
            return;
        }
        if let Some(role) = self.settings.role {
            use election::SyncCheck;
            tracing::info!(target: "neo::consensus", min_peers = role.min_sync_peers, "waiting for initial chain synchronization");
            loop {
                let check = tokio::select! {
                    () = cancel.cancelled() => return,
                    check = tokio::time::timeout(Duration::from_secs(2),election::sync_check(&self.system, role.min_sync_peers)) => check.unwrap_or(SyncCheck::Waiting),
                };
                *self.round.lock() = match check {
                    SyncCheck::InsufficientPeers {
                        committed,
                        observed,
                    } => DbftRound::InitialSyncPeers {
                        committed,
                        observed,
                        minimum: role.min_sync_peers,
                    },
                    SyncCheck::Waiting | SyncCheck::Ready => DbftRound::Waiting,
                };
                self.heartbeat();
                if check == SyncCheck::Ready {
                    break;
                }
                tokio::select! {
                    () = cancel.cancelled() => return,
                    () = tokio::time::sleep(Duration::from_secs(1)) => {},
                }
            }
        }
        let mut persist_rx = self.system.event_bus().subscribe_persist_completed();
        let mut relay_rx = self.system.event_bus().subscribe_relay_outcome();
        #[cfg(feature = "ai-diagnostics")]
        let recovery_notify = crate::ai_agent_host::consensus_recovery_notify(&self.system);
        let mut timer = tokio::time::interval_at(
            tokio::time::Instant::now() + Duration::from_secs(1),
            Duration::from_secs(1),
        );
        timer.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        // Keep the existing one-second watchdog for retries and backups.
        // Schedule one candidate selection and one proposal per primary round.
        // Keep the original proposal wake armed while preparing transactions.
        let mut proposal_timer = std::pin::pin!(tokio::time::sleep(Duration::ZERO));
        let mut preparation_timer = std::pin::pin!(tokio::time::sleep(Duration::ZERO));
        let mut armed_for = None;
        let mut prepare_pending = false;

        if self.settings.auto_start || manual_start {
            self.start_from_chain();
        }
        self.heartbeat();

        loop {
            let deadline = self.service.as_ref().and_then(|service| {
                let ctx = service.context();
                Some((
                    ctx.block_index,
                    ctx.view_number,
                    service.primary_deadline_ms()?,
                ))
            });
            if deadline != armed_for {
                prepare_pending = false;
                armed_for = deadline.and_then(|key @ (_, _, at)| {
                    let delay = Duration::from_millis(at.saturating_sub(Self::current_time_ms()));
                    let wake = tokio::time::Instant::now().checked_add(delay)?;
                    proposal_timer.as_mut().reset(wake);
                    if delay >= PREPARATION_LEAD {
                        preparation_timer.as_mut().reset(wake - PREPARATION_LEAD);
                        prepare_pending = true;
                    }
                    Some(key)
                });
            }
            #[cfg(feature = "ai-diagnostics")]
            let recovery_wait = recovery_notify.notified();
            #[cfg(not(feature = "ai-diagnostics"))]
            let recovery_wait = std::future::pending::<()>();
            tokio::select! {
                biased;
                () = cancel.cancelled() => break,
                () = recovery_wait => {
                    warn!(target: "neo::consensus", "autonomous recovery signal received; refreshing consensus timers and recovery state");
                    self.recovery_requested = false;
                    self.request_recovery_on_start();
                    self.on_timer_tick();
                }
                evt = async {
                    match self.event_rx.as_mut() {
                        Some(rx) => rx.recv().await,
                        None => std::future::pending().await,
                    }
                } => match evt {
                    Some(event) => tokio::select!{
                        biased;
                        ()=cancel.cancelled()=>break,
                        ()=self.on_service_event(event)=>{}
                    },
                    None if self.watchdog.is_some() => break,
                    None => self.event_rx = None,
                },
                res = persist_rx.recv() => match res {
                    Ok(message) => {
                        self.on_persist_completed((*message.block).clone());
                        self.heartbeat();
                    },
                    Err(broadcast::error::RecvError::Lagged(skipped)) => {
                        warn!(
                            target: "neo::consensus",
                            skipped,
                            "consensus persist_completed receiver lagged; checking chain tip to re-anchor"
                        );
                        let expected_next = self.system.current_block_index().saturating_add(1);
                        if self
                            .current_block_index
                            .is_none_or(|cur| cur < expected_next)
                        {
                            self.start_from_chain();
                        }
                    }
                    Err(broadcast::error::RecvError::Closed) => break,
                },
                // Process persisted blocks before a due proposal. Only the
                // service can request it after rechecking the clock and round.
                () = &mut proposal_timer, if armed_for.is_some() => {
                    armed_for = None;
                    prepare_pending = false;
                    self.on_timer_tick();
                }
                // Keep authorization retries and the heartbeat on their own
                // cadence, ahead of optional preparation and relay traffic.
                _ = timer.tick() => {
                    self.on_timer_tick();
                    if self.pending_authorization.is_some() && !self.system.is_draining() {
                        tokio::select! {
                            biased;
                            () = cancel.cancelled() => break,
                            () = self.retry_final_block(tokio::time::Instant::now()) => {}
                        }
                    }
                    self.heartbeat();
                    if !cancel.is_cancelled(){self.recover_stalled_round();}
                },
                () = &mut preparation_timer, if prepare_pending => {
                    prepare_pending = false;
                    self.prewarm_candidate_template();
                }
                res = relay_rx.recv() => match res {
                    Ok(outcome) => self.on_relay_result(outcome),
                    Err(broadcast::error::RecvError::Lagged(skipped)) => {
                        warn!(target: "neo::consensus", skipped, "consensus relay_outcome receiver lagged");
                    }
                    Err(broadcast::error::RecvError::Closed) => break,
                },
            }
        }
    }
}
