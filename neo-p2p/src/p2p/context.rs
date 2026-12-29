//! System-access boundary for the P2P actor layer.
//!
//! `P2PContext` is the dependency-inversion joint that replaces the concrete
//! `NeoSystemContext` the networking actors used to hold. The trait is defined
//! here, on the P2P side, and implemented by the system runtime for its own
//! context type, so the P2P layer never names the orchestration crate it
//! serves. Every method mirrors the exact `NeoSystemContext` surface the
//! actors consume; vocabulary types are canonical protocol payloads,
//! primitives, ledger handles, or the actor runtime — never a system type.

use crate::p2p::payloads::{
    extensible_payload::ExtensiblePayload, header::Header, transaction::Transaction,
};
use crate::p2p::ports::{PersistCompleted, PersistFailed, RelayReply};
use crate::p2p::{PeerRef, TaskManagerHandle};
use async_trait::async_trait;
use neo_primitives::contains_transaction_type::ContainsTransactionType;
use neo_primitives::{UInt160, UInt256};
use neo_protocol::payloads::Block;
use std::sync::Arc;
use tokio::sync::broadcast;

/// Read-only system facilities plus typed handles required by the P2P layer.
///
/// Implementations must be cheap to call from task loops: the underlying
/// `NeoSystemContext` accessors are lock-free reads or handle clones. The trait
/// is object-safe so tasks can hold `Arc<dyn P2PContext>`.
#[async_trait]
pub trait P2PContext: Send + Sync + std::fmt::Debug {
    /// Subscribes to block-persistence completion events.
    fn subscribe_persist_completed(&self) -> broadcast::Receiver<PersistCompleted>;

    /// Subscribes to block-persistence failure events.
    fn subscribe_persist_failed(&self) -> broadcast::Receiver<PersistFailed>;

    /// Forwards a peer-delivered block to the blockchain loop for validation and persistence.
    async fn submit_inventory_block(
        &self,
        block: Arc<Block>,
        relay: bool,
        sender_id: Option<u64>,
        reply: Option<RelayReply>,
    ) -> Result<(), String>;

    /// Forwards a peer-delivered extensible payload to the blockchain loop.
    async fn submit_inventory_extensible(
        &self,
        payload: ExtensiblePayload,
        relay: bool,
        reply: Option<RelayReply>,
    ) -> Result<(), String>;

    /// Forwards peer-delivered block headers to the blockchain loop.
    ///
    /// When `peer` is supplied, the implementation notifies `task_manager().headers(peer)`
    /// strictly after the header cache finishes processing the batch (or on drop/failure).
    async fn submit_headers(
        &self,
        headers: Vec<Header>,
        peer: Option<PeerRef>,
    ) -> Result<(), String>;

    /// Returns the task manager actor handle (sync-task commands).
    fn task_manager(&self) -> TaskManagerHandle;

    /// Returns the current memory pool capacity (sizing dedup caches).
    fn mempool_capacity(&self) -> usize;

    /// Returns true when the node runs in fast-sync mode.
    fn is_fast_sync_mode(&self) -> bool;

    /// Returns true when the header tip leads persisted height deeply enough
    /// that relayed transactions would expire before catch-up finishes.
    fn is_deep_catchup(&self) -> bool {
        false
    }

    /// Returns the current persisted block index (height).
    fn current_block_index(&self) -> u32;

    /// Returns the highest header index persisted to the underlying store.
    fn highest_header_index(&self) -> u32;

    /// Returns the highest header index held by the in-memory header cache.
    ///
    /// `None` while the cache is still empty; callers combine this with
    /// [`Self::highest_header_index`] so a cold cache never rewinds the header
    /// request window.
    fn header_tip_index(&self) -> Option<u32>;

    /// Returns whether the header cache has room for another full `GetHeaders`
    /// batch (prevents re-fetching and discarding 2,000-header batches when full).
    fn can_accept_header_batch(&self) -> bool {
        true
    }

    /// Returns true when `hash` identifies an already-persisted block.
    fn contains_block(&self, hash: &UInt256) -> bool;

    /// Returns true when `hash` identifies a transaction already persisted in
    /// the ledger.
    ///
    /// Memory-pool presence is deliberately *not* reported: an announcement for
    /// a pooled transaction is still worth answering with `GetData`, and the
    /// task manager performs its own known-hash deduplication.
    fn contains_ledger_transaction(&self, hash: &UInt256) -> bool;

    /// Returns the stored block for `hash`, if present.
    fn try_get_block(&self, hash: &UInt256) -> Option<Block>;

    /// Returns a persisted extensible payload for `hash`, if present.
    fn try_get_extensible(&self, hash: &UInt256) -> Option<ExtensiblePayload>;

    /// Returns a relay-cached extensible payload for `hash`, if present.
    fn try_get_relay_extensible(&self, hash: &UInt256) -> Option<ExtensiblePayload>;

    /// Returns up to `count` block hashes starting at `hash_start`.
    fn block_hashes_from(&self, hash_start: &UInt256, count: usize) -> Vec<UInt256>;

    /// Returns the block hash at `index`, if known.
    fn block_hash_at(&self, index: u32) -> Option<UInt256>;

    /// Returns up to `count` headers starting at `index_start`.
    fn headers_from_index(&self, index_start: u32, count: usize) -> Vec<Header>;

    /// Returns a mempool transaction for `hash`, if present.
    fn try_get_transaction_from_mempool(&self, hash: &UInt256) -> Option<Transaction>;

    /// Classifies where a transaction is already known (pool/chain/conflict).
    fn contains_transaction(&self, hash: &UInt256) -> ContainsTransactionType;

    /// Returns true when a conflicting transaction hash is tracked.
    fn contains_conflict_hash(&self, hash: &UInt256, signers: &[UInt160]) -> bool;

    /// Returns true when the transaction was refused since the last block was
    /// persisted. Nothing about it can have changed in between, so it is not
    /// requested or verified again until then.
    fn is_recently_rejected(&self, hash: &UInt256) -> bool;

    /// Returns true when the transaction hash is actively blocked by the
    /// node-local pre-consensus anomaly firewall.
    fn is_transaction_hash_blacklisted(&self, _hash: &UInt256) -> bool {
        false
    }

    /// Cheap pre-consensus ingress screen executed before Rayon ECDSA
    /// preverification. Returns `Some(verdict)` to drop/reject immediately.
    fn precheck_transaction_ingress(
        &self,
        _tx: &Transaction,
    ) -> Option<neo_primitives::VerifyResult> {
        None
    }

    /// Returns the hashes of all relayable mempool transactions.
    fn mempool_transaction_hashes(&self) -> Vec<UInt256>;

    /// Enqueues a transaction for state-independent preverification.
    async fn enqueue_preverify(
        &self,
        transaction: Transaction,
        relay: bool,
        reply: Option<RelayReply>,
    ) -> Result<(), String>;
}
