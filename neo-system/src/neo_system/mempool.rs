//! Mempool callback wiring for `NeoSystem`.
//!
//! Keeps the `core` constructor lean by encapsulating callback registration and
//! plugin/event notifications for mempool activity.

use parking_lot::Mutex;
use std::sync::Arc;

use tracing::debug;

use super::context::NeoSystemContext;
use crate::blockchain::BlockchainHandle;
use neo_p2p::p2p::local_node::RelayInventory;
use neo_p2p::p2p::payloads::transaction::Transaction;
use neo_p2p::p2p::{LocalNodeHandle, TaskManagerCommand};

/// Attaches callbacks to the mempool to surface events and relay transactions.
pub(crate) fn attach_mempool_callbacks(
    context: &Arc<NeoSystemContext>,
    memory_pool: &Arc<Mutex<crate::mempool::MemoryPool>>,
    local_node: LocalNodeHandle,
    blockchain: BlockchainHandle,
) {
    let mut pool = memory_pool.lock();
    pool.set_tx_firewall(Some(Arc::clone(context.tx_firewall())));
    pool.transaction_added = Some(Box::new(|_sender, tx| {
        if tracing::enabled!(target: "neo::events", tracing::Level::DEBUG) {
            debug!(
                target: "neo::events",
                tx_hash = %tx.hash(),
                "mempool transaction added"
            );
        }
    }));

    let owner = Arc::downgrade(context);
    pool.transaction_removed = Some(Box::new(move |_sender, args| {
        // A timed-out encoding leaves the pool as a capacity eviction. Only
        // enqueue metadata here: this callback runs under the pool lock.
        if args.reason == neo_primitives::TransactionRemovalReason::CapacityExceeded
            && let Some(context) = owner.upgrade()
        {
            let now = neo_primitives::time_provider::unix_millis();
            for tx in &args.transactions {
                if let Some(hash) = context.tx_firewall().witness_timeout_hash(tx, now)
                    && let Err(error) = context
                        .task_manager
                        .tell(TaskManagerCommand::ForgetTimedOutTransactionHash { hash })
                {
                    tracing::warn!(target: "neo", %error, "failed to release timed-out transaction inventory");
                }
            }
        }
        if tracing::enabled!(target: "neo::events", tracing::Level::DEBUG) {
            debug!(
                target: "neo::events",
                count = args.transactions.len(),
                reason = ?args.reason,
                "mempool transactions removed"
            );
        }
    }));

    let local_node_ref = local_node.clone();
    let _ = blockchain;
    pool.transaction_relay = Some(Box::new(move |tx: &Transaction| {
        if let Err(error) =
            local_node_ref.relay_directly(RelayInventory::Transaction(tx.clone()), None)
        {
            debug!(
                target: "neo",
                %error,
                "failed to enqueue relayed transaction from memory pool"
            );
        }
    }));
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mempool::tx_firewall::WitnessPhase;
    use neo_p2p::p2p::payloads::{VersionPayload, inv_payload::InvPayload};
    use neo_p2p::p2p::{
        InventoryType, PeerRef, ProtocolMessage, RemoteNodeCommand, allocate_peer_id,
    };
    use neo_primitives::{TransactionRemovalReason, UInt160, UInt256, WitnessScope};
    use neo_protocol::{
        ProtocolSettings,
        payloads::{Signer, Witness},
    };
    use tokio::sync::mpsc;

    fn sample(nonce: u32, witness: u8) -> Transaction {
        let mut tx = Transaction::new();
        tx.set_nonce(nonce);
        tx.set_valid_until_block(42);
        tx.set_signers(vec![Signer::new(UInt160::zero(), WitnessScope::NONE)]);
        tx.set_script(vec![0x11]);
        tx.set_witnesses(vec![Witness::new_with_scripts(vec![witness], vec![0x11])]);
        tx
    }

    async fn requested(rx: &mut mpsc::Receiver<RemoteNodeCommand>) -> Vec<UInt256> {
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            loop {
                if let RemoteNodeCommand::Send(message) = rx.recv().await.expect("live peer")
                    && let ProtocolMessage::GetData(data) = message.payload
                    && data.inventory_type == InventoryType::Transaction
                {
                    return data.hashes;
                }
            }
        })
        .await
        .expect("transaction request")
    }

    #[tokio::test]
    async fn witness_eviction_reopens_only_removed_encodings_for_inventory() {
        let mut settings = ProtocolSettings::testnet();
        settings.seed_list.clear();
        let system = crate::NeoSystem::new(settings, None, None).unwrap();
        let tasks = system.task_manager_handle();
        let (commands, mut rx) = mpsc::channel(32);
        let peer = PeerRef::new(allocate_peer_id(), commands, mpsc::channel(1).0);
        tasks
            .register_peer(peer.clone(), VersionPayload::default())
            .unwrap();
        let mut hashes: Vec<_> = (0..5).map(|i| sample(i, 1).hash()).collect();
        let announce = |hashes: &[UInt256]| {
            tasks
                .new_tasks(
                    peer.clone(),
                    InvPayload::create(InventoryType::Transaction, hashes),
                )
                .unwrap();
        };
        announce(&hashes);
        assert_eq!(requested(&mut rx).await, hashes);
        for hash in &hashes {
            tasks
                .inventory_completed(peer.clone(), *hash, None, None)
                .unwrap();
        }

        let now = neo_primitives::time_provider::unix_millis();
        {
            let pool = system.mempool();
            let mut pool = pool.lock();
            for i in 0..5 {
                let tx = sample(i, 1);
                let hash = tx.hash();
                assert!(pool.insert_unverified(tx));
                // 2 is ordinary capacity pressure. 3 has a different encoding on cooldown.
                if i != 2 {
                    let phase = if i == 0 {
                        WitnessPhase::Reverification
                    } else {
                        WitnessPhase::Proposal
                    };
                    let blocked = sample(i, if i == 3 { 2 } else { 1 });
                    system
                        .tx_firewall()
                        .record_witness_timeout(&blocked, phase, now)
                        .unwrap();
                }
                assert!(pool.evict_transaction(&hash, TransactionRemovalReason::CapacityExceeded));
            }
            // Replaced before the queued removal can be processed.
            assert!(pool.insert_unverified(sample(4, 2)));
        }
        // The fresh sentinel forces a real reply even when all old IDs are still cached.
        let sentinel = sample(5, 1).hash();
        hashes.push(sentinel);
        announce(&hashes);
        assert_eq!(
            requested(&mut rx).await,
            vec![hashes[0], hashes[1], sentinel]
        );
        assert!(
            system
                .tx_firewall()
                .witness_bans(now)
                .iter()
                .all(|ban| ban.hits == 0)
        );
        system.shutdown().await.unwrap();
    }
}
