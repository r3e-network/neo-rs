//! Internal task handles for the neo_system module.
//!
//! This module contains lightweight typed task handles that process internal
//! Neo system work without routing everything through boxed actor messages.
//!
//! # Tasks
//!
//! - `TransactionRouterHandle` - Routes and pre-verifies incoming transactions

use std::sync::Arc;

use neo_execution::ledger::RelayReply;
use tokio::{sync::mpsc, task::JoinHandle};
use tracing::warn;

use crate::blockchain::{BlockchainCommand, BlockchainHandle};
use crate::mempool::TransactionRouter as MempoolTransactionRouter;
use neo_p2p::p2p::payloads::transaction::Transaction;
use neo_protocol::protocol_settings::ProtocolSettings;

const TX_ROUTER_MAILBOX_CAPACITY: usize = 65_536;
/// Bounds speculative CPU work and queued results without delaying the first
/// transaction: only work already present in the mailbox is added to a batch.
const TX_ROUTER_PREVERIFY_BATCH_SIZE: usize = 64;

struct TransactionRouterEnvelope {
    transaction: Transaction,
    relay: bool,
    reply: Option<RelayReply>,
}

/// Simple transaction router for state-independent verification
#[derive(Clone)]
struct TransactionRouter {
    inner: MempoolTransactionRouter,
}

impl TransactionRouter {
    fn new(settings: ProtocolSettings) -> Self {
        Self {
            inner: MempoolTransactionRouter::new(settings),
        }
    }

    fn preverify_batch(
        &self,
        envelopes: Vec<TransactionRouterEnvelope>,
        snapshot: Option<&neo_storage::persistence::PersistenceDataCache>,
    ) -> Vec<(Option<RelayReply>, crate::blockchain::PreverifyCompleted)> {
        let (replies, transactions): (Vec<_>, Vec<_>) = envelopes
            .into_iter()
            .map(|envelope| (envelope.reply, (envelope.transaction, envelope.relay)))
            .unzip();

        let completed = match snapshot {
            Some(snap) => self.inner.preverify_batch_with_snapshot(transactions, snap),
            None => self.inner.preverify_batch(transactions),
        };
        completed
            .into_iter()
            .zip(replies)
            .map(|(completed, reply)| (reply, completed))
            .collect()
    }
}

/// Typed handle responsible for routing transaction verification requests.
///
/// It performs state-independent transaction verification and forwards the
/// results to the blockchain loop without boxed actor messages.
#[derive(Clone, Debug)]
pub struct TransactionRouterHandle {
    sender: mpsc::Sender<TransactionRouterEnvelope>,
    task: Arc<JoinHandle<()>>,
}

impl TransactionRouterHandle {
    /// Spawns a typed transaction-router worker.
    #[cfg(test)]
    pub(crate) fn spawn(
        settings: Arc<ProtocolSettings>,
        blockchain: impl Into<BlockchainHandle>,
    ) -> Self {
        Self::spawn_with_context(settings, blockchain, None)
    }

    /// Spawns a typed transaction-router worker with optional shared system context
    /// so cheap state-dependent prechecks run before ECDSA verification.
    pub(crate) fn spawn_with_context(
        settings: Arc<ProtocolSettings>,
        blockchain: impl Into<BlockchainHandle>,
        shared_ctx: Option<Arc<std::sync::OnceLock<Arc<super::NeoSystemContext>>>>,
    ) -> Self {
        let (sender, receiver) = mpsc::channel(TX_ROUTER_MAILBOX_CAPACITY);
        let router = TransactionRouter::new((*settings).clone());
        let task = Arc::new(tokio::spawn(run_transaction_router(
            router,
            blockchain.into(),
            receiver,
            shared_ctx,
        )));

        Self { sender, task }
    }

    /// Stops the router worker task.
    pub fn abort(&self) {
        self.task.abort();
    }

    /// Enqueues transaction pre-verification without waiting for mailbox capacity.
    pub fn try_enqueue_preverify(
        &self,
        transaction: Transaction,
        relay: bool,
    ) -> Result<(), String> {
        self.try_enqueue_preverify_from(transaction, relay, None)
    }

    /// Enqueues transaction pre-verification with an optional reply sink for relay outcomes.
    pub fn try_enqueue_preverify_from(
        &self,
        transaction: Transaction,
        relay: bool,
        reply: Option<RelayReply>,
    ) -> Result<(), String> {
        self.sender
            .try_send(TransactionRouterEnvelope {
                transaction,
                relay,
                reply,
            })
            .map_err(|error| error.to_string())
    }

    /// Enqueues transaction pre-verification with backpressure and an optional reply sink.
    pub async fn enqueue_preverify_from(
        &self,
        transaction: Transaction,
        relay: bool,
        reply: Option<RelayReply>,
    ) -> Result<(), String> {
        self.sender
            .send(TransactionRouterEnvelope {
                transaction,
                relay,
                reply,
            })
            .await
            .map_err(|error| error.to_string())
    }
}

impl super::core::NeoSystem {
    /// Release only the reviewed operator hold, then return the ordinary admission
    /// result asynchronously. Reserve space first so a busy router cannot lose a
    /// hold. No direct relay, preverified shortcut or bypass of other policies.
    pub fn release_held_transaction(
        &self,
        hash: &neo_primitives::UInt256,
        id: u64,
    ) -> Result<tokio::sync::oneshot::Receiver<neo_execution::ledger::RelayOutcome>, &'static str>
    {
        self.local_recheck(|| {
            self.tx_firewall()
                .take_hold(hash, id, neo_primitives::time_provider::unix_millis())
                .map(|hold| hold.transaction)
                .ok_or("the reviewed hold has expired or changed")
        })
    }

    /// Ask for fresh admission of one pending transaction. A verified entry
    /// must never be displaced by a stale review of the unverified queue.
    /// The caller's final check runs under the pool lock, before eviction.
    /// It must not block or reacquire that lock.
    pub fn recheck_unverified_transaction(
        &self,
        hash: &neo_primitives::UInt256,
        check: impl FnOnce(&mut crate::mempool::MemoryPool) -> Result<(), &'static str>,
    ) -> Result<tokio::sync::oneshot::Receiver<neo_execution::ledger::RelayOutcome>, &'static str>
    {
        self.local_recheck(|| {
            let handle = self.mempool();
            let mut pool = handle.lock();
            check(&mut pool)?;
            let Some((tx, false)) = pool.try_get_with_verified(hash) else {
                return Err("transaction is no longer pending verification");
            };
            #[cfg(feature = "quarantine")]
            if pool.is_quarantined(hash, neo_primitives::time_provider::unix_millis()) {
                return Err("review the quarantine first");
            }
            if !pool.evict_transaction(
                hash,
                neo_primitives::TransactionRemovalReason::NoLongerValid,
            ) {
                return Err("transaction left the pool");
            }
            Ok(tx)
        })
    }

    fn local_recheck(
        &self,
        retrieve: impl FnOnce() -> Result<Arc<Transaction>, &'static str>,
    ) -> Result<tokio::sync::oneshot::Receiver<neo_execution::ledger::RelayOutcome>, &'static str>
    {
        let router = self.tx_router_actor();
        let permit = router
            .sender
            .try_reserve()
            .map_err(|_| "transaction router is busy")?;
        let transaction = Arc::unwrap_or_clone(retrieve()?);
        let (sender, receiver) = tokio::sync::oneshot::channel();
        permit.send(TransactionRouterEnvelope {
            transaction,
            relay: false,
            reply: Some(RelayReply::Oneshot(sender)),
        });
        Ok(receiver)
    }
}

async fn run_transaction_router(
    router: TransactionRouter,
    blockchain: BlockchainHandle,
    mut receiver: mpsc::Receiver<TransactionRouterEnvelope>,
    shared_ctx: Option<Arc<std::sync::OnceLock<Arc<super::NeoSystemContext>>>>,
) {
    while let Some(first) = receiver.recv().await {
        let mut envelopes = Vec::with_capacity(TX_ROUTER_PREVERIFY_BATCH_SIZE);
        envelopes.push(first);
        for _ in 1..TX_ROUTER_PREVERIFY_BATCH_SIZE {
            match receiver.try_recv() {
                Ok(envelope) => envelopes.push(envelope),
                Err(mpsc::error::TryRecvError::Empty | mpsc::error::TryRecvError::Disconnected) => {
                    break;
                }
            }
        }

        let router_clone = router.clone();
        let ctx_opt = shared_ctx.as_ref().and_then(|c| c.get().cloned());
        let Ok(Ok(batch_results)) = tokio::task::spawn_blocking(move || {
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                if let Some(ctx) = ctx_opt {
                    if ctx.is_deep_catchup() {
                        return envelopes
                            .into_iter()
                            .map(|env| {
                                let hash = env.transaction.try_hash().unwrap_or_default();
                                (
                                    env.reply,
                                    crate::blockchain::PreverifyCompleted {
                                        hash,
                                        result: neo_primitives::VerifyResult::UnableToVerify,
                                        transaction: env.transaction,
                                        relay: env.relay,
                                        classified_witnesses: None,
                                        precheck_height: None,
                                    },
                                )
                            })
                            .collect();
                    }
                    if let Ok(store_cache) = ctx.try_read_snapshot_cache() {
                        return router_clone
                            .preverify_batch(envelopes, Some(store_cache.data_cache()));
                    }
                }
                router_clone.preverify_batch(envelopes, None)
            }))
        })
        .await
        else {
            tracing::error!(
                target: "neo",
                "transaction router preverify_batch panicked or was cancelled; dropping batch and keeping router alive"
            );
            continue;
        };
        for (reply, completed) in batch_results {
            if let Err(error) =
                blockchain.try_send(BlockchainCommand::PreverifyCompleted { completed, reply })
            {
                warn!(
                    target: "neo",
                    %error,
                    "failed to deliver preverify result to blockchain loop"
                );
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use neo_execution::ledger::VerifyResult;
    use std::time::Duration;
    use tokio::sync::oneshot;
    use tokio::time::timeout;

    #[tokio::test]
    async fn transaction_router_handle_delivers_preverify_completed_to_blockchain() {
        let (tx, mut rx) = mpsc::channel(8);
        let settings = Arc::new(ProtocolSettings::default());
        let handle = TransactionRouterHandle::spawn(settings.clone(), BlockchainHandle::new(tx));
        let transaction = Transaction::new();
        let expected =
            neo_execution::ledger::verify_transaction_state_independent(&transaction, &settings);

        handle
            .try_enqueue_preverify(transaction.clone(), true)
            .expect("send preverify");

        let command = timeout(Duration::from_secs(2), rx.recv())
            .await
            .expect("preverify timeout")
            .expect("preverify command");
        let BlockchainCommand::PreverifyCompleted { completed, reply } = command else {
            panic!("expected PreverifyCompleted");
        };

        assert!(reply.is_none());
        assert!(completed.relay);
        assert_eq!(completed.transaction.nonce(), transaction.nonce());
        assert_eq!(completed.result, expected);
        assert_eq!(completed.result, VerifyResult::Succeed);
    }

    #[tokio::test]
    async fn transaction_router_handle_preserves_reply_for_blockchain() {
        let (tx, mut rx) = mpsc::channel(8);
        let handle = TransactionRouterHandle::spawn(
            Arc::new(ProtocolSettings::default()),
            BlockchainHandle::new(tx),
        );
        let (reply_tx, reply_rx) = oneshot::channel();

        handle
            .try_enqueue_preverify_from(
                Transaction::new(),
                true,
                Some(RelayReply::Oneshot(reply_tx)),
            )
            .expect("send preverify");

        let command = timeout(Duration::from_secs(2), rx.recv())
            .await
            .expect("command timeout")
            .expect("command");
        let BlockchainCommand::PreverifyCompleted { reply, .. } = command else {
            panic!("expected PreverifyCompleted");
        };
        let reply = reply.expect("reply must be preserved");
        reply.deliver(neo_execution::ledger::RelayOutcome {
            inventory_type: neo_primitives::InventoryType::Transaction,
            hash: neo_primitives::UInt256::zero(),
            block_index: None,
            result: VerifyResult::Succeed,
        });

        let outcome = timeout(Duration::from_secs(2), reply_rx)
            .await
            .expect("reply timeout")
            .expect("reply result");
        assert_eq!(outcome.result, VerifyResult::Succeed);
    }

    #[test]
    fn transaction_router_batch_preserves_mailbox_order_and_relay_flags() {
        let router = TransactionRouter::new(ProtocolSettings::default());
        let envelopes = (0..TX_ROUTER_PREVERIFY_BATCH_SIZE)
            .map(|nonce| {
                let mut transaction = Transaction::new();
                transaction.set_nonce(nonce as u32);
                TransactionRouterEnvelope {
                    transaction,
                    relay: nonce % 2 == 0,
                    reply: None,
                }
            })
            .collect();

        let completed = router.preverify_batch(envelopes, None);

        assert_eq!(completed.len(), TX_ROUTER_PREVERIFY_BATCH_SIZE);
        for (nonce, (reply, result)) in completed.into_iter().enumerate() {
            assert!(reply.is_none());
            assert_eq!(result.transaction.nonce(), nonce as u32);
            assert_eq!(result.relay, nonce % 2 == 0);
            assert_eq!(result.result, VerifyResult::Succeed);
        }
    }
}
