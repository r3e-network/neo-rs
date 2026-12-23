use super::*;

use super::controller::WalletConsensusSigner;
use super::policy::fetch_block_timestamp;
use super::recovery::{accept_recovery_context, open_recovery_store, resolve_recovery_path};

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
impl ConsensusActor {
    #[cfg(test)]
    pub(super) fn new(
        system: Arc<neo_system::NeoSystem>,
        settings: DbftSettings,
        wallet: Arc<dyn Wallet>,
    ) -> Self {
        Self::new_with_source(system, settings, ConsensusSignerSource::Wallet(wallet))
    }

    pub(super) fn new_with_source(
        system: Arc<neo_system::NeoSystem>,
        settings: DbftSettings,
        signer_source: ConsensusSignerSource,
    ) -> Self {
        let recovery_path = resolve_recovery_path(&settings.recovery_logs);
        let recovery_store = open_recovery_store(&system, &settings);
        let base_dir = recovery_path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| std::path::Path::new("."));
        let flight_dir = base_dir.join("flight-recorder");
        let watermark_path = base_dir.join(format!(
            "consensus-watermark-{:08x}.jsonl",
            system.settings().network
        ));
        let watermark_guard = std::fs::create_dir_all(base_dir)
            .map_err(|err| format!("create watermark dir '{}': {err}", base_dir.display()))
            .and_then(|()| {
                neo_keystore::signing::DoubleSignGuard::open(&watermark_path)
                    .map(Arc::new)
                    .map_err(|err| format!("open '{}': {err}", watermark_path.display()))
            });
        if let Err(ref err) = watermark_guard {
            tracing::error!(
                target: "neo::consensus",
                error = %err,
                "failed to open durable dBFT double-sign watermark ledger; consensus signing will fail closed"
            );
        }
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
            signer_source,
            service: None,
            event_rx: None,
            proposal_transactions: HashMap::new(),
            candidate_template: None,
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
            watermark_guard,
            shadow_canary,
            flight_recorder,
        }
    }

    pub(super) fn current_time_ms() -> u64 {
        let millis = TimeProvider::current().utc_now_timestamp_millis();
        if millis < 0 { 0 } else { millis as u64 }
    }

    pub(super) fn reset_round_state(&mut self) {
        self.proposal_transactions.clear();
        self.pending_block = None;
        self.missing_transactions = None;
        self.proposal_rejected = false;
    }

    pub(super) fn sync_view_from_service(&mut self) {
        let Some(view) = self.service.as_ref().map(|s| s.context().view_number) else {
            return;
        };
        if view != self.current_view {
            if view > 0 {
                let height = self.current_block_index.unwrap_or(0);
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
    }

    fn export_consensus_snapshot(&self, event: &'static str) {
        let Some(service) = self.service.as_ref() else {
            return;
        };
        let context = service.context();
        let phase = if !context.commits.is_empty() {
            "commit"
        } else if context.proposed_block_hash.is_some() {
            "prepare"
        } else {
            "proposal"
        };
        debug!(
            target: "neo::consensus",
            event,
            view = context.view_number,
            phase,
            role = if context.is_primary() { "primary" } else { "backup" },
            prepare_votes = context.prepare_responses.len(),
            commit_votes = context.commits.len(),
            missing_transactions = self.missing_transactions.as_ref().map_or(0, HashSet::len),
            recovery_active = service.is_recovering(),
            signing_authority_available = self.my_index.is_some(),
            active_validators = self.validators.len(),
            expected_validators = self.validators.len(),
            "consensus state snapshot"
        );
        #[cfg(feature = "ai-diagnostics")]
        {
            let fields = std::collections::BTreeMap::from([
                ("view".to_owned(), serde_json::json!(context.view_number)),
                ("phase".to_owned(), serde_json::json!(phase)),
                ("event".to_owned(), serde_json::json!(event)),
                (
                    "active_validators".to_owned(),
                    serde_json::json!(self.validators.len()),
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
        match &self.signer_source {
            ConsensusSignerSource::Wallet(wallet) => find_signing_key(wallet, validators),
            ConsensusSignerSource::Unified(signer) => {
                find_signing_key_for_signer(signer.as_ref(), validators)
            }
        }
    }

    fn install_service(
        &mut self,
        service: ConsensusService,
        event_rx: mpsc::Receiver<ConsensusEvent>,
    ) {
        self.event_rx = Some(event_rx);
        self.service = Some(service);
    }

    fn start_round(&mut self, block_index: u32, prev_hash: UInt256, prev_timestamp: u64) {
        self.reset_round_state();
        self.current_block_index = Some(block_index);
        self.current_view = 0;
        self.current_prev_hash = Some(prev_hash);
        self.prev_timestamp = Some(prev_timestamp);

        let validators = self.load_validators();
        let next_consensus = compute_next_consensus(&self.system, block_index, &validators);
        let validator_infos = Self::build_validator_infos(&validators);
        let my_index = self.find_signing_key(&validators);
        let network = self.system.settings().network;
        let guard = match self.watermark_guard.as_ref() {
            Ok(guard) => Arc::clone(guard),
            Err(err) => {
                tracing::error!(
                    target: "neo::consensus",
                    error = %err,
                    block_index,
                    "refusing to start dBFT round without a healthy double-sign watermark ledger"
                );
                self.service = None;
                self.event_rx = None;
                return;
            }
        };
        let signer: Arc<dyn neo_consensus::ConsensusSigner> = match &self.signer_source {
            ConsensusSignerSource::Wallet(wallet) => Arc::new(
                WalletConsensusSigner::with_watermark(wallet.clone(), network, guard),
            ),
            ConsensusSignerSource::Unified(unified) => {
                Arc::clone(unified) as Arc<dyn neo_consensus::ConsensusSigner>
            }
        };

        self.validators = validators;
        self.validator_infos.clone_from(&validator_infos);
        self.my_index = my_index;

        let Some(my_index) = my_index else {
            warn!(
                target: "neo",
                "dBFT wallet has no signable validator account; consensus disabled"
            );
            self.service = None;
            self.event_rx = None;
            return;
        };
        let expected_block_time = self.system.time_per_block().as_millis() as u64;
        let max_transactions_per_block = self.system.settings().max_transactions_per_block as usize;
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
            }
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
            if let Err(err) = service.start(block_index, now, prev_hash, block_version) {
                warn!(target: "neo", %err, "failed to start consensus round");
            }
            service.set_prev_timestamp(prev_timestamp);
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
        if let Err(err) = service.start(block_index, now, prev_hash, block_version) {
            warn!(target: "neo", %err, "failed to start consensus round");
        }
        service.set_prev_timestamp(prev_timestamp);
        service.set_next_consensus(next_consensus);
        self.install_service(service, event_rx);
    }

    fn start_from_chain(&mut self) {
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
        let duration_us = self
            .last_persist_instant
            .map_or(0, |prev| prev.elapsed().as_micros() as u64);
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
        self.start_round(next_index, hash, prev_timestamp);
    }

    fn on_timer_tick(&mut self) {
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
        self.prewarm_candidate_template();
        self.export_consensus_snapshot("timer");
    }

    pub(super) fn should_drop_broadcast_message(&self, payload: &ConsensusPayload) -> bool {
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
                block_data,
                ..
            } => {
                if self
                    .current_block_index
                    .is_some_and(|current| block_index != current)
                {
                    return;
                }
                if !self.authorize_block_commit(&block_data) {
                    return;
                }
                #[cfg(feature = "ai-diagnostics")]
                crate::ai_agent_host::set_unpersisted_commit(&self.system, true);
                self.pending_block = Some(block_data);
                self.try_finalize_pending_block(Self::current_time_ms());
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
                if new_view > self.current_view {
                    self.current_view = new_view;
                    self.reset_round_state();
                }
                self.export_consensus_snapshot("view_changed");
            }
        }
    }

    pub(super) async fn broadcast_consensus_message(&mut self, payload: ConsensusPayload) {
        if !self.authorize_consensus_payload(&payload) {
            return;
        }
        if matches!(
            payload.message_type,
            ConsensusMessageType::PrepareRequest | ConsensusMessageType::Commit
        ) {
            match self.shadow_canary.as_ref() {
                Err(err) => {
                    tracing::error!(
                        target: "neo::consensus",
                        error = %err,
                        block_index = payload.block_index,
                        "shadow canary guard unavailable; withholding dBFT broadcast"
                    );
                    return;
                }
                Ok(Some(canary)) => {
                    if payload.block_index > 0
                        && let Some(prev_hash) = self.current_prev_hash
                        && let Err(err) = canary
                            .verify_block_hash(payload.block_index - 1, &prev_hash)
                            .await
                    {
                        tracing::error!(
                            target: "neo::consensus",
                            error = %err,
                            block_index = payload.block_index,
                            "shadow canary check failed; withholding dBFT broadcast"
                        );
                        return;
                    }
                }
                Ok(None) => {}
            }
        }

        let Some(extensible) = self.build_extensible_payload(&payload) else {
            return;
        };

        if let Err(err) = self
            .system
            .local_node_handle()
            .send_directly(RelayInventory::Extensible(extensible), None)
        {
            warn!(target: "neo", %err, "failed to broadcast consensus payload");
            return;
        }

        #[cfg(feature = "ai-diagnostics")]
        if payload.message_type == ConsensusMessageType::Commit {
            crate::ai_agent_host::set_unpersisted_commit(&self.system, true);
        }

        if payload.message_type == neo_consensus::ConsensusMessageType::PrepareRequest
            && let Ok(req) = neo_consensus::messages::PrepareRequestMessage::deserialize_body(
                &payload.data,
                payload.block_index,
                payload.view_number,
                payload.validator_index,
            )
            && !req.transaction_hashes.is_empty()
        {
            // Transactions proposed from the isolated TEE privacy mempool are absent
            // from the public MemoryPool / RelayCache. Push their revealed bodies
            // directly when broadcasting PrepareRequest so backups do not deadlock
            // waiting on GetData(Transaction) and ChangeView(TxNotFound).
            let mut public_hashes = Vec::with_capacity(req.transaction_hashes.len());
            let mut reveal_txs = Vec::new();
            {
                let pool = self.system.mempool();
                let pool_guard = pool.lock();
                for hash in req.transaction_hashes {
                    if pool_guard.contains_key(&hash) {
                        public_hashes.push(hash);
                    } else if let Some(tx) = self.proposal_transactions.get(&hash) {
                        reveal_txs.push(tx.clone());
                    } else {
                        public_hashes.push(hash);
                    }
                }
            }
            if !reveal_txs.is_empty() {
                // Once Primary has signed PrepareRequest, transaction order is locked:
                // publish the revealed transactions into the standard verified pool so
                // normal non-TEE validators can also satisfy late GetData(Transaction)
                // requests over the standard Neo N3 P2P protocol.
                let store_cache = self.system.store_cache();
                let snapshot = store_cache.data_cache();
                let settings = self.system.settings();
                let pool = self.system.mempool();
                let mut pool_guard = pool.lock();
                for tx in &reveal_txs {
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
    /// Runs the dBFT consensus event loop until cancelled.
    pub(super) async fn run(mut self, cancel: CancellationToken, manual_start: bool) {
        let mut persist_rx = self.system.event_bus().subscribe_persist_completed();
        let mut relay_rx = self.system.event_bus().subscribe_relay_outcome();
        #[cfg(feature = "ai-diagnostics")]
        let recovery_notify = crate::ai_agent_host::consensus_recovery_notify(&self.system);
        let mut timer = tokio::time::interval_at(
            tokio::time::Instant::now() + Duration::from_secs(1),
            Duration::from_secs(1),
        );
        timer.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

        if self.settings.auto_start || manual_start {
            self.start_from_chain();
        }

        loop {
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
                    Some(event) => self.on_service_event(event).await,
                    None => self.event_rx = None,
                },
                res = persist_rx.recv() => match res {
                    Ok(message) => self.on_persist_completed((*message.block).clone()),
                    Err(broadcast::error::RecvError::Lagged(skipped)) => {
                        warn!(target: "neo::consensus", skipped, "consensus persist_completed receiver lagged");
                    }
                    Err(broadcast::error::RecvError::Closed) => break,
                },
                res = relay_rx.recv() => match res {
                    Ok(outcome) => self.on_relay_result(outcome),
                    Err(broadcast::error::RecvError::Lagged(skipped)) => {
                        warn!(target: "neo::consensus", skipped, "consensus relay_outcome receiver lagged");
                    }
                    Err(broadcast::error::RecvError::Closed) => break,
                },
                _ = timer.tick() => self.on_timer_tick(),
            }
        }
    }
}
