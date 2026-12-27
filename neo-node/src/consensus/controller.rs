use super::*;

use neo_consensus::{ConsensusMessageType, ConsensusSigner};
use neo_cryptography::Crypto;
use neo_keystore::signing::{DoubleSignGuard, WatermarkSlot};
use neo_p2p::p2p::{
    MessageCommand, MessageHandlerSubscription,
    events::{MessageReceivedHandler, NetworkMessageRef},
};
use neo_primitives::UInt160;
use parking_lot::Mutex;
use tokio_util::sync::CancellationToken;
use tracing::warn;

struct RunningConsensus {
    cancel: CancellationToken,
    task: JoinHandle<()>,
    round: Arc<Mutex<DbftRound>>,
}

pub(crate) struct DbftConsensusController {
    // The node owns the controller. Only a live consensus actor owns a
    // reference back to the node, released when stop_async joins the task.
    system: std::sync::Weak<neo_system::NeoSystem>,
    settings: DbftSettings,
    signer: Arc<dyn ConsensusSigner>,
    running: Mutex<Option<RunningConsensus>>,
    watchdog: Option<Arc<watchdog::Watchdog>>,
    _message_subscription: Option<MessageHandlerSubscription>,
}

impl DbftConsensusController {
    pub(crate) fn new_with_signer(
        system: Arc<neo_system::NeoSystem>,
        settings: DbftSettings,
        signer: Arc<dyn ConsensusSigner>,
    ) -> Self {
        let filter = Arc::new(DbftMessageFilter::new(settings.max_block_system_fee));
        let subscription = system
            .context()
            .local_node_service()
            .ok()
            .flatten()
            .map(|local_node| local_node.register_message_received_handler(filter));
        if subscription.is_none() {
            warn!(target: "neo", "LocalNode service unavailable; dBFT message filter not installed");
        }
        install_mempool_filter(&system, settings.max_block_system_fee);
        Self {
            system: Arc::downgrade(&system),
            watchdog: settings.role.map(|role| {
                Arc::new(watchdog::Watchdog::new(
                    role.auto_recover,
                    role.min_sync_peers,
                ))
            }),
            settings,
            signer,
            running: Mutex::new(None),
            _message_subscription: subscription,
        }
    }

    pub(crate) fn start(&self) -> bool {
        let mut guard = self.running.lock();
        if guard
            .as_ref()
            .is_some_and(|running| !running.task.is_finished())
        {
            return false;
        }

        let Ok(handle) = tokio::runtime::Handle::try_current() else {
            warn!(
                target: "neo",
                "dBFT consensus start ignored outside an active Tokio runtime"
            );
            return false;
        };

        let Some(system) = self.system.upgrade() else {
            return false;
        };
        if system.is_draining()
            || self
                .watchdog
                .as_ref()
                .is_some_and(|watch| watch.exhausted())
        {
            return false;
        }
        let cancel = CancellationToken::new();
        let manual_start = !self.settings.auto_start;
        let round = Arc::default();
        let shared = Arc::clone(&round);
        let shutdown = cancel.child_token();
        let settings = self.settings.clone();
        let signer = Arc::clone(&self.signer);
        let watch = self.watchdog.clone();
        let task = handle.spawn(async move {
            let run = |token| {
                let system = Arc::clone(&system);
                let signer = Arc::clone(&signer);
                let settings = settings.clone();
                let round = Arc::clone(&shared);
                let watchdog = watch.clone();
                async move {
                    let mut actor = ConsensusActor::new_with_signer(system, settings, signer);
                    actor.round = round;
                    actor.watchdog = watchdog;
                    actor.run(token, manual_start).await;
                }
            };
            if let Some(watchdog) = &watch {
                watchdog.supervise(&system, &shared, shutdown, run).await;
            } else {
                run(shutdown).await;
            }
        });
        *guard = Some(RunningConsensus {
            cancel,
            task,
            round,
        });
        true
    }

    #[cfg(test)]
    pub(crate) fn stop(&self) -> bool {
        let mut guard = self.running.lock();
        if let Some(running) = guard.take() {
            running.cancel.cancel();
            running.task.abort();
            return true;
        }
        warn!(target: "neo", "dBFT consensus loop was not running during stop");
        false
    }

    pub(crate) async fn stop_async(&self, timeout: std::time::Duration) -> bool {
        // Keep the join handle registered throughout cancellation, including
        // when a caller's grace period expires. Otherwise a wallet-change event
        // could start a second worker while the first is still finishing.
        let task = {
            let guard = self.running.lock();
            let Some(running) = guard.as_ref() else {
                return false;
            };
            if running.cancel.is_cancelled() {
                return false;
            }
            running.cancel.cancel();
            running.task.abort_handle()
        };
        if tokio::time::timeout(timeout, async {
            while !task.is_finished() {
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await
        .is_err()
        {
            warn!(target: "neo", "dBFT consensus loop still stopping; replacement blocked until it exits");
        }
        true
    }

    pub(crate) fn recovery_status(&self) -> Option<RecoveryStatus> {
        self.watchdog
            .as_ref()
            .map(|watch| watch.snapshot(std::time::Instant::now()))
    }

    pub(crate) fn is_running(&self) -> bool {
        self.running
            .lock()
            .as_ref()
            .is_some_and(|r| !r.cancel.is_cancelled() && !r.task.is_finished())
    }

    /// Resolve the same seat as the actor without asking the signer to sign.
    #[cfg(feature = "admin")]
    pub(crate) fn selected_validator(&self, election: &Election) -> Option<usize> {
        find_signing_key_for_signer(self.signer.as_ref(), &election.validators).map(usize::from)
    }

    /// None means stopped. A live task's decision is usable only for the
    /// election observed by the caller, and only while that tip is current.
    pub(crate) fn round_at(&self, committed: u32) -> Option<DbftRound> {
        let shared = {
            let running = self.running.lock();
            let actor = running
                .as_ref()
                .filter(|r| !r.cancel.is_cancelled() && !r.task.is_finished())?;
            Arc::clone(&actor.round)
        };
        let round = *shared.lock();
        let system = self.system.upgrade()?;
        if self
            .watchdog
            .as_ref()
            .is_some_and(|watch| !watch.can_report_round(std::time::Instant::now()))
            || !round.matches_committed_height(committed)
            || !signing_tip_is_current(&system, committed)
        {
            return Some(DbftRound::Waiting);
        }
        Some(round)
    }
}

impl neo_system::events::handlers::WalletChangedHandler for DbftConsensusController {
    fn wallet_provider_wallet_changed_handler(&self, wallet: Option<Arc<dyn Wallet>>) {
        if !self.settings.auto_start || wallet.is_none() {
            return;
        }
        self.start();
    }
}

struct DbftMessageFilter {
    max_block_system_fee: i64,
}

impl DbftMessageFilter {
    fn new(max_block_system_fee: i64) -> Self {
        Self {
            max_block_system_fee,
        }
    }
}

impl MessageReceivedHandler for DbftMessageFilter {
    fn remote_node_message_received_handler(&self, message: &NetworkMessageRef) -> bool {
        if message.command != MessageCommand::Transaction {
            return true;
        }

        // Wire format of Transaction: [version: u8][nonce: u32][system_fee: i64]...
        // Reading the 8-byte system_fee header field directly avoids allocating
        // and deserializing full signers/attributes/scripts/witnesses on every P2P tx.
        let Some(fee_bytes) = message.payload_raw.get(5..13) else {
            return true;
        };
        let Ok(fee_array) = <[u8; 8]>::try_from(fee_bytes) else {
            return true;
        };
        let system_fee = i64::from_le_bytes(fee_array);
        system_fee <= self.max_block_system_fee
    }
}

fn install_mempool_filter(system: &Arc<neo_system::NeoSystem>, max_block_system_fee: i64) {
    let mempool = system.mempool();
    let mut guard = mempool.lock();
    let existing = guard.new_transaction.take();
    guard.new_transaction = Some(Box::new(move |pool, args| {
        if let Some(handler) = &existing {
            handler(pool, args);
        }
        if !args.cancel && args.transaction.system_fee() > max_block_system_fee {
            args.cancel = true;
        }
    }));
}

/// Runs a short blocking wait without stalling a Tokio multi-thread worker.
pub(super) fn run_blocking_wait<T>(f: impl FnOnce() -> T) -> T {
    if tokio::runtime::Handle::try_current()
        .is_ok_and(|h| h.runtime_flavor() == tokio::runtime::RuntimeFlavor::MultiThread)
    {
        tokio::task::block_in_place(f)
    } else {
        f()
    }
}

/// Consensus signer bridge backed by [`crate::keystore::signing_provider::NodeSignerRuntime`].
///
/// Runs async `TrustedSignerClient::resume_or_start` calls on a dedicated OS
/// worker thread owning a `current_thread` Tokio runtime so synchronous
/// [`ConsensusSigner::sign`] calls never panic or deadlock inside either
/// `multi_thread` or `current_thread` caller runtimes.
pub(super) struct UnifiedConsensusSigner {
    network: u32,
    runtime: Arc<crate::keystore::signing_provider::NodeSignerRuntime>,
    check_local_binding: bool,
    policy_version: String,
    tx: std::sync::mpsc::Sender<UnifiedSignJob>,
}

struct UnifiedSignJob {
    operation_id: String,
    intent: neo_keystore::signing::FrozenSignIntent,
    reply: std::sync::mpsc::Sender<neo_consensus::ConsensusResult<Vec<u8>>>,
}

impl UnifiedConsensusSigner {
    pub(super) fn new(
        network: u32,
        runtime: &Arc<crate::keystore::signing_provider::NodeSignerRuntime>,
        check_local_binding: bool,
    ) -> anyhow::Result<Self> {
        let client = runtime
            .trusted_client(
                crate::keystore::signing_provider::CONSENSUS_SIGNING_PRINCIPAL,
                "node-local-consensus-service",
                "sign:consensus",
            )
            .map_err(|err| anyhow::anyhow!(err.to_string()))?;
        let policy_version = runtime.policy_version().to_string();
        let (tx, rx) = std::sync::mpsc::channel::<UnifiedSignJob>();
        std::thread::Builder::new()
            .name("neo-consensus-signer".to_string())
            .spawn(move || {
                let Ok(rt) = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                else {
                    return;
                };
                while let Ok(job) = rx.recv() {
                    let result = rt
                        .block_on(client.resume_or_start(&job.operation_id, job.intent))
                        .map(|resp| resp.signature)
                        .map_err(|err| {
                            neo_consensus::ConsensusError::state_error(format!(
                                "unified consensus signing failed: {err}"
                            ))
                        });
                    let _ = job.reply.send(result);
                }
            })
            .map_err(|err| anyhow::anyhow!("failed to spawn consensus signer thread: {err}"))?;
        Ok(Self {
            network,
            runtime: Arc::clone(runtime),
            check_local_binding,
            policy_version,
            tx,
        })
    }

    fn phase_label(context: &neo_consensus::ConsensusSignContext) -> &'static str {
        match context.message_type {
            ConsensusMessageType::PrepareRequest => "prepare_request",
            ConsensusMessageType::PrepareResponse => "prepare_response",
            ConsensusMessageType::Commit if context.commit_block_hash => "commit_block",
            ConsensusMessageType::Commit => "commit_envelope",
            ConsensusMessageType::ChangeView => "change_view",
            ConsensusMessageType::RecoveryRequest => "recovery_request",
            ConsensusMessageType::RecoveryMessage => "recovery_message",
        }
    }
}

impl ConsensusSigner for UnifiedConsensusSigner {
    fn can_sign(&self, script_hash: &UInt160) -> bool {
        self.runtime
            .key_resolver()
            .resolve(
                &script_hash.to_string(),
                &neo_keystore::signing::SignPurpose::Consensus,
            )
            .is_ok_and(|key| !self.check_local_binding || self.runtime.local_key_available(&key))
    }

    fn sign(
        &self,
        data: &[u8],
        script_hash: &UInt160,
        context: &neo_consensus::ConsensusSignContext,
    ) -> neo_consensus::ConsensusResult<Vec<u8>> {
        use neo_keystore::signing::{
            FrozenSignIntent, ProtocolContext, SIGNING_SCHEMA_VERSION, SignPayload, SignPurpose,
        };
        let account = script_hash.to_string();
        let key_ref = self
            .runtime.key_resolver()
            .resolve(&account, &SignPurpose::Consensus)
            .map_err(|err| {
                neo_consensus::ConsensusError::state_error(format!(
                    "consensus validator account {script_hash} is not authorized in signer policy: {err}"
                ))
            })?;
        let phase = Self::phase_label(context);
        let digest_hex = neo_cryptography::Hex::encode(Crypto::sha256(data));
        let operation_id = format!(
            "dbft:{:08x}:{}:{}:{}:{}",
            self.network,
            context.block_index,
            context.view_number,
            phase,
            &digest_hex[..16]
        );
        let fields = std::collections::BTreeMap::from([
            ("block_height".to_string(), context.block_index.to_string()),
            ("view_number".to_string(), context.view_number.to_string()),
            ("phase".to_string(), phase.to_string()),
        ]);
        let intent = FrozenSignIntent {
            schema_version: SIGNING_SCHEMA_VERSION,
            network: self.network,
            purpose: SignPurpose::Consensus,
            key_ref,
            payload: SignPayload::Canonical {
                encoding: crate::keystore::signing_provider::NEO_SIGN_DATA_ENCODING.to_string(),
                bytes: data.to_vec(),
            },
            protocol_context: ProtocolContext {
                schema_version: SIGNING_SCHEMA_VERSION,
                protocol: "neo-dbft".to_string(),
                protocol_version: "2".to_string(),
                fields,
            },
            policy_version: self.policy_version.clone(),
            fee_units: 0,
            quota_units: 1,
            account: Some(account),
            targets: std::collections::BTreeSet::new(),
        };
        let (reply_tx, reply_rx) = std::sync::mpsc::channel();
        self.tx
            .send(UnifiedSignJob {
                operation_id,
                intent,
                reply: reply_tx,
            })
            .map_err(|_| {
                neo_consensus::ConsensusError::state_error(
                    "unified consensus signer worker thread terminated",
                )
            })?;
        run_blocking_wait(|| reply_rx.recv()).map_err(|_| {
            neo_consensus::ConsensusError::state_error(
                "unified consensus signer worker dropped reply channel",
            )
        })?
    }
}

pub(super) struct WalletConsensusSigner {
    wallet: Arc<dyn Wallet>,
    watermark: Option<(u32, Arc<DoubleSignGuard>)>,
}

impl WalletConsensusSigner {
    #[cfg(test)]
    pub(super) fn new(wallet: Arc<dyn Wallet>) -> Self {
        Self {
            wallet,
            watermark: None,
        }
    }

    pub(super) fn with_watermark(
        wallet: Arc<dyn Wallet>,
        network_id: u32,
        guard: Arc<DoubleSignGuard>,
    ) -> Self {
        Self {
            wallet,
            watermark: Some((network_id, guard)),
        }
    }

    pub(super) fn watermark_slot(
        network_id: u32,
        context: &neo_consensus::ConsensusSignContext,
    ) -> Option<WatermarkSlot> {
        // Protect every equivocation-sensitive dBFT 2.0 slot. `RecoveryMessage`
        // and `RecoveryRequest` legitimately accumulate newer votes or retry
        // timestamps at the same `(height, view)`, and `ChangeView` may carry
        // retry timestamps; locking those would risk false liveness halts.
        let (view_number, phase) = match context.message_type {
            ConsensusMessageType::PrepareRequest => (context.view_number, "prepare_request"),
            ConsensusMessageType::PrepareResponse => (context.view_number, "prepare_response"),
            // In dBFT 2.0, `Commit` is height-sticky across ALL views: once a
            // validator commits a block hash at height `H`, it must never commit
            // a conflicting block at height `H` in any view `v' != v`.
            ConsensusMessageType::Commit if context.commit_block_hash => (0, "commit_block"),
            ConsensusMessageType::Commit => (0, "commit_envelope"),
            ConsensusMessageType::ChangeView
            | ConsensusMessageType::RecoveryRequest
            | ConsensusMessageType::RecoveryMessage => return None,
        };
        Some(WatermarkSlot::consensus(
            network_id,
            context.block_index,
            view_number,
            phase,
        ))
    }
}

impl ConsensusSigner for WalletConsensusSigner {
    fn can_sign(&self, script_hash: &UInt160) -> bool {
        self.wallet
            .get_account(script_hash)
            .is_some_and(|account| !account.is_locked() && account.has_key())
    }

    fn sign(
        &self,
        data: &[u8],
        script_hash: &UInt160,
        context: &neo_consensus::ConsensusSignContext,
    ) -> neo_consensus::ConsensusResult<Vec<u8>> {
        let account = self.wallet.get_account(script_hash).ok_or_else(|| {
            neo_consensus::ConsensusError::state_error(format!(
                "Consensus validator account {script_hash} is not present in the active wallet"
            ))
        })?;
        if account.is_locked() {
            return Err(neo_consensus::ConsensusError::state_error(format!(
                "Consensus validator account {script_hash} is locked"
            )));
        }
        if !account.has_key() {
            return Err(neo_consensus::ConsensusError::state_error(format!(
                "Consensus validator account {script_hash} has no signing key"
            )));
        }
        if let Some((network_id, ref guard)) = self.watermark
            && let Some(slot) = Self::watermark_slot(network_id, context)
        {
            let digest = Crypto::sha256(data);
            guard.check_and_record(slot, digest).map_err(|err| {
                neo_consensus::ConsensusError::state_error(format!(
                    "dBFT double-sign protection refused signing for {script_hash}: {err}"
                ))
            })?;
        }
        self.wallet.sign(data, script_hash).map_err(|error| {
            neo_consensus::ConsensusError::state_error(format!(
                "Consensus wallet signing failed for {script_hash}: {error}"
            ))
        })
    }
}
