use super::*;

use super::actor::ConsensusActorMessage;

use neo_actors::ActorRef;
use neo_consensus::ConsensusSigner;
use neo_p2p::p2p::{
    MessageCommand, MessageHandlerSubscription,
    events::{MessageReceivedHandler, NetworkMessageRef},
    register_message_received_handler,
};
use neo_primitives::UInt160;
use parking_lot::Mutex;
use std::any::Any;
use std::sync::atomic::{AtomicU64, Ordering};
use tracing::warn;

pub(crate) struct DbftConsensusController {
    system: Arc<neo_system::NeoSystem>,
    settings: DbftSettings,
    actor: Mutex<Option<ActorRef>>,
    actor_generation: AtomicU64,
    _message_subscription: MessageHandlerSubscription,
}

impl DbftConsensusController {
    pub(crate) fn new(system: Arc<neo_system::NeoSystem>, settings: DbftSettings) -> Self {
        let filter = Arc::new(DbftMessageFilter::new(settings.max_block_system_fee));
        let subscription = register_message_received_handler(filter);
        install_mempool_filter(&system, settings.max_block_system_fee);
        Self {
            system,
            settings,
            actor: Mutex::new(None),
            actor_generation: AtomicU64::new(0),
            _message_subscription: subscription,
        }
    }

    pub(crate) fn start_with_wallet(&self, wallet: Arc<dyn Wallet>) -> bool {
        let mut guard = self.actor.lock();
        if guard.is_some() {
            return false;
        }

        let props =
            ConsensusActor::props(self.system.clone(), self.settings.clone(), wallet.clone());
        let actor_name = format!(
            "dbft-consensus-{}",
            self.actor_generation.fetch_add(1, Ordering::Relaxed)
        );
        match self.system.actor_system().actor_of(props, actor_name) {
            Ok(actor) => {
                if !self.settings.auto_start {
                    let _ = actor.tell(ConsensusActorMessage::ManualStart);
                }
                *guard = Some(actor);
                true
            }
            Err(err) => {
                warn!(target: "neo", %err, "failed to start dBFT consensus actor");
                false
            }
        }
    }

    pub(crate) fn stop(&self) -> bool {
        let mut guard = self.actor.lock();
        if let Some(actor) = guard.take() {
            if let Err(err) = self.system.actor_system().stop(&actor) {
                warn!(target: "neo", %err, "failed to stop dBFT consensus actor");
                return false;
            }
            return true;
        }
        false
    }

    pub(crate) fn is_running(&self) -> bool {
        self.actor.lock().is_some()
    }
}

impl neo_system::i_event_handlers::WalletChangedHandler for DbftConsensusController {
    fn wallet_provider_wallet_changed_handler(
        &self,
        _sender: &dyn std::any::Any,
        wallet: Option<Arc<dyn Wallet>>,
    ) {
        if !self.settings.auto_start {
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
    fn remote_node_message_received_handler(
        &self,
        _system: &dyn Any,
        message: &NetworkMessageRef,
    ) -> bool {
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

pub(super) struct WalletConsensusSigner {
    wallet: Arc<dyn Wallet>,
}

impl WalletConsensusSigner {
    pub(super) fn new(wallet: Arc<dyn Wallet>) -> Self {
        Self { wallet }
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
        _context: &neo_consensus::ConsensusSignContext,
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
        self.wallet.sign(data, script_hash).map_err(|error| {
            neo_consensus::ConsensusError::state_error(format!(
                "Consensus wallet signing failed for {script_hash}: {error}"
            ))
        })
    }
}
