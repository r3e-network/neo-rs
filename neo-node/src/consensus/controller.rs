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
}

pub(crate) struct DbftConsensusController {
    system: Arc<neo_system::NeoSystem>,
    settings: DbftSettings,
    unified_signer: Option<Arc<UnifiedConsensusSigner>>,
    running: Mutex<Option<RunningConsensus>>,
    _message_subscription: Option<MessageHandlerSubscription>,
}

impl DbftConsensusController {
    pub(crate) fn new(system: Arc<neo_system::NeoSystem>, settings: DbftSettings) -> Self {
        Self::build(system, settings, None)
    }

    pub(crate) fn new_with_unified_signer(
        system: Arc<neo_system::NeoSystem>,
        settings: DbftSettings,
        signer: Arc<UnifiedConsensusSigner>,
    ) -> Self {
        Self::build(system, settings, Some(signer))
    }

    fn build(
        system: Arc<neo_system::NeoSystem>,
        settings: DbftSettings,
        unified_signer: Option<Arc<UnifiedConsensusSigner>>,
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
            system,
            settings,
            unified_signer,
            running: Mutex::new(None),
            _message_subscription: subscription,
        }
    }

    pub(crate) fn start_with_wallet(&self, wallet: Arc<dyn Wallet>) -> bool {
        if let Some(signer) = &self.unified_signer {
            return self.start_with_source(ConsensusSignerSource::Unified(Arc::clone(signer)));
        }
        self.start_with_source(ConsensusSignerSource::Wallet(wallet))
    }

    pub(crate) fn start_with_unified_signer(&self) -> bool {
        let Some(signer) = &self.unified_signer else {
            return false;
        };
        self.start_with_source(ConsensusSignerSource::Unified(Arc::clone(signer)))
    }

    fn start_with_source(&self, source: ConsensusSignerSource) -> bool {
        let mut guard = self.running.lock();
        if guard.is_some() {
            return false;
        }

        let actor =
            ConsensusActor::new_with_source(self.system.clone(), self.settings.clone(), source);
        let cancel = CancellationToken::new();
        let manual_start = !self.settings.auto_start;
        let task = tokio::spawn(actor.run(cancel.child_token(), manual_start));
        *guard = Some(RunningConsensus { cancel, task });
        true
    }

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
        let running = self.running.lock().take();
        let Some(mut running) = running else {
            return false;
        };
        running.cancel.cancel();
        if tokio::time::timeout(timeout, &mut running.task)
            .await
            .is_err()
        {
            warn!(target: "neo", "dBFT consensus loop did not exit within grace window; aborting");
            running.task.abort();
        }
        true
    }

    pub(crate) fn is_running(&self) -> bool {
        self.running.lock().is_some()
    }
}

impl neo_system::events::handlers::WalletChangedHandler for DbftConsensusController {
    fn wallet_provider_wallet_changed_handler(&self, wallet: Option<Arc<dyn Wallet>>) {
        if !self.settings.auto_start {
            return;
        }
        if self.unified_signer.is_some() {
            // Unified signer validators (`tpm2_cng`, `remote`, `remote_tee`,
            // `remote_tss`) are not tied to local wallet lifecycle events.
            self.start_with_unified_signer();
            return;
        }

        self.stop();
        if let Some(wallet) = wallet {
            self.start_with_wallet(wallet);
        }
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

/// Consensus signer bridge backed by [`crate::keystore::signing_provider::NodeSignerRuntime`].
///
/// Runs async `TrustedSignerClient::resume_or_start` calls on a dedicated OS
/// worker thread owning a `current_thread` Tokio runtime so synchronous
/// [`ConsensusSigner::sign`] calls never panic or deadlock inside either
/// `multi_thread` or `current_thread` caller runtimes.
pub(crate) struct UnifiedConsensusSigner {
    network: u32,
    key_resolver: Arc<neo_keystore::signing::SigningKeyResolver>,
    policy_version: String,
    tx: std::sync::mpsc::Sender<UnifiedSignJob>,
}

struct UnifiedSignJob {
    operation_id: String,
    intent: neo_keystore::signing::FrozenSignIntent,
    reply: std::sync::mpsc::Sender<neo_consensus::ConsensusResult<Vec<u8>>>,
}

impl UnifiedConsensusSigner {
    pub(crate) fn new(
        network: u32,
        runtime: &crate::keystore::signing_provider::NodeSignerRuntime,
    ) -> anyhow::Result<Self> {
        let client = runtime
            .trusted_client(
                crate::keystore::signing_provider::CONSENSUS_SIGNING_PRINCIPAL,
                "node-local-consensus-service",
                "sign:consensus",
            )
            .map_err(|err| anyhow::anyhow!(err.to_string()))?;
        let key_resolver = runtime.key_resolver();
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
            key_resolver,
            policy_version,
            tx,
        })
    }

    pub(crate) fn phase_label(context: &neo_consensus::ConsensusSignContext) -> &'static str {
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
        self.key_resolver
            .resolve(
                &script_hash.to_string(),
                &neo_keystore::signing::SignPurpose::Consensus,
            )
            .is_ok()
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
            .key_resolver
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
        reply_rx.recv().map_err(|_| {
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

    fn watermark_slot(
        network_id: u32,
        context: &neo_consensus::ConsensusSignContext,
    ) -> Option<WatermarkSlot> {
        // Protect every equivocation-sensitive dBFT 2.0 slot. `RecoveryMessage`
        // and `RecoveryRequest` legitimately accumulate newer votes or retry
        // timestamps at the same `(height, view)`, and `ChangeView` may carry
        // retry timestamps; locking those would risk false liveness halts.
        let phase = match context.message_type {
            ConsensusMessageType::PrepareRequest => "prepare_request",
            ConsensusMessageType::PrepareResponse => "prepare_response",
            ConsensusMessageType::Commit if context.commit_block_hash => "commit_block",
            ConsensusMessageType::Commit => "commit_envelope",
            ConsensusMessageType::ChangeView
            | ConsensusMessageType::RecoveryRequest
            | ConsensusMessageType::RecoveryMessage => return None,
        };
        Some(WatermarkSlot::consensus(
            network_id,
            context.block_index,
            context.view_number,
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
