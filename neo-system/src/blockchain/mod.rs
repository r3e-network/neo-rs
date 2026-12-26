//! Blockchain actor: message handling over ledger-owned block policy.
//!
//! Every decision this actor makes *about blocks* is owned by `neo-ledger`:
//!
//! - [`neo_execution::ledger::admit_block_for_persistence`] decides whether a block may be
//!   persisted, reading the chain state through
//!   [`neo_execution::ledger::BlockAdmissionPort`], which the system context implements
//!   below;
//! - [`neo_execution::ledger::BlockCachePolicy`] owns the verified and unverified block
//!   caches, their shared byte budget and every retention, eviction and
//!   displacement decision.
//!
//! What is left here is orchestration: the actor loop, the system context it
//! borrows, the extensible whitelist and inventory bookkeeping, the persist and
//! relay plumbing, and the local-failure counter the inventory paths need to
//! tell a local storage failure from an invalid block.
//!
//! # Block cache budget
//!
//! The two block caches charge one budget shared with the block body cache of
//! [`LedgerContext`], so the three together never retain more bytes than its
//! limit. When a block does not fit, room is made inside the policy; the actor
//! only asks whether a block was retained and reports the verdict to the peer
//! that sent it.

use crate::neo_system::NeoSystemContext;
use crate::state_service::{STATE_SERVICE_CATEGORY, StateRoot};
use lru::LruCache;
use neo_execution::LedgerContract;
use neo_execution::error::CoreError;
use neo_execution::error::CoreResult;
use neo_execution::ledger::{
    BlockAdmissionPort, BlockCachePolicy, LedgerContext, MAX_BLOCK_CACHE_SIZE,
    MAX_UNVERIFIED_CACHE_BYTES, PersistenceAdmission, RelayReply,
};
use neo_p2p::p2p::{
    local_node::RelayInventory,
    payloads::{InventoryType, extensible_payload::ExtensiblePayload, transaction::Transaction},
};
use neo_primitives::codec::{MemoryReader, Serializable};
use neo_primitives::{UInt160, UInt256};
use neo_protocol::payloads::Block;
use neo_protocol::payloads::{Block as PayloadBlock, Header};
use neo_protocol::protocol_settings::ProtocolSettings;
use neo_storage::persistence::PersistenceDataCache;
use neo_storage::persistence::StoreCache;
use std::collections::HashSet;
use std::num::NonZeroUsize;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};
use tokio::sync::{RwLock, mpsc};
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;
use tracing::{debug, warn};

use neo_execution::ledger::blockchain::types::{ImportDisposition, classify_import_block};
use neo_primitives::VerifyResult;

const BLOCKCHAIN_MAILBOX_CAPACITY: usize = 65_536;

const MAX_TX_TO_REVERIFY_PER_IDLE: usize = 10;
const MAX_REVERIFY_INVENTORY_CACHE: usize = 256;

#[derive(Debug, Clone, Copy, Hash, PartialEq, Eq)]
struct InventoryCacheKey {
    inventory_type: InventoryType,
    payload_hash: UInt256,
}

impl InventoryCacheKey {
    fn new(inventory_type: InventoryType, payload: &[u8]) -> Self {
        let payload_hash = UInt256::from(neo_cryptography::Crypto::sha256(payload));
        Self {
            inventory_type,
            payload_hash,
        }
    }
}

// Beside a full unverified cache the default budget must still have room for
// the largest block a peer can send and for the body the ledger context keeps
// of it once it is persisted. The ledger owns the budget and the cache caps;
// only this crate knows how large a peer payload may be, so the check lives
// here.
const _: () = assert!(
    neo_execution::ledger::DEFAULT_BLOCK_CACHE_BUDGET_BYTES
        >= MAX_UNVERIFIED_CACHE_BYTES + 2 * neo_p2p::p2p::PAYLOAD_MAX_SIZE
);

/// Rust analogue of `Neo.Ledger.Blockchain` running on a typed Tokio loop.
pub struct Blockchain {
    ledger: Arc<LedgerContext>,
    system_context: Option<Arc<NeoSystemContext>>,
    /// Ledger-owned retention policy of the verified and unverified caches.
    cache: BlockCachePolicy,
    /// Tracks which peer/sender IDs have already submitted an unverified candidate per height.
    unverified_senders: parking_lot::Mutex<std::collections::BTreeMap<u32, HashSet<String>>>,
    _extensible_witness_white_list: Arc<RwLock<HashSet<UInt160>>>,
    _inventory_cache: Arc<RwLock<LruCache<InventoryCacheKey, InventoryPayload>>>,
    /// Number of times a local persistence attempt failed since task start.
    _local_persist_failures: Arc<AtomicU64>,
    /// Where the loop spends its time while blocks arrive in bulk.
    pipeline_perf: pipeline_perf::PipelinePerf,
}

impl std::fmt::Debug for Blockchain {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Blockchain")
            .field("has_system_context", &self.system_context.is_some())
            .field(
                "local_persist_failures",
                &self
                    ._local_persist_failures
                    .load(std::sync::atomic::Ordering::Relaxed),
            )
            .finish_non_exhaustive()
    }
}

impl Blockchain {
    /// Creates blockchain state over the given ledger context.
    pub fn new(ledger: Arc<LedgerContext>) -> Self {
        let block_cache_budget = ledger.block_cache_budget();
        Self {
            ledger,
            system_context: None,
            cache: BlockCachePolicy::new(block_cache_budget),
            unverified_senders: parking_lot::Mutex::new(std::collections::BTreeMap::new()),
            _extensible_witness_white_list: Arc::new(RwLock::new(HashSet::new())),
            _inventory_cache: Arc::new(RwLock::new(LruCache::new(
                NonZeroUsize::new(MAX_REVERIFY_INVENTORY_CACHE)
                    .expect("inventory cache capacity is non-zero"),
            ))),
            _local_persist_failures: Arc::new(AtomicU64::new(0)),
            pipeline_perf: pipeline_perf::PipelinePerf::default(),
        }
    }

    /// Spawns the typed Tokio blockchain loop and returns its handle, deferred
    /// context slot, and join handle.
    pub fn spawn(
        ledger: Arc<LedgerContext>,
        shutdown: CancellationToken,
    ) -> (
        BlockchainHandle,
        Arc<OnceLock<Arc<NeoSystemContext>>>,
        JoinHandle<()>,
    ) {
        let (tx, rx) = mpsc::channel(BLOCKCHAIN_MAILBOX_CAPACITY);
        let handle = BlockchainHandle::new(tx.clone());
        let shared_ctx = Arc::new(OnceLock::new());
        let run_ctx = Arc::clone(&shared_ctx);
        let task = tokio::spawn(actor::run_blockchain(
            Self::new(ledger),
            tx,
            rx,
            run_ctx,
            shutdown,
        ));
        (handle, shared_ctx, task)
    }

    fn try_block_hash(block: &Block) -> CoreResult<UInt256> {
        Ok(block.hash())
    }

    /// Verifies a block immediately before it is persisted.
    ///
    /// The admission policy itself (next-height check, body integrity, the
    /// cached-header fast path, transaction verification, and the choice
    /// between cached and store-backed header verification) is owned by
    /// `neo_execution::ledger::admit_block_for_persistence`; the actor only
    /// logs the verdict and reports it.
    fn verify_block_for_persistence(&self, block: &Block, context: &NeoSystemContext) -> bool {
        let verdict = neo_execution::ledger::admit_block_for_persistence(block, context);
        if verdict.is_accepted() {
            return true;
        }

        let block_hash = block.hash();
        match verdict {
            PersistenceAdmission::NotNextHeight { current_height } => warn!(
                target: "neo",
                index = block.index(),
                current_height,
                "refusing to persist block that is not the next height"
            ),
            PersistenceAdmission::BodyIntegrityFailed => warn!(
                target: "neo",
                index = block.index(),
                %block_hash,
                "refusing to persist block that failed body integrity check"
            ),
            PersistenceAdmission::HeaderHashMismatch => warn!(
                target: "neo",
                index = block.index(),
                %block_hash,
                "refusing to persist block whose hash differs from the verified cached header"
            ),
            PersistenceAdmission::CachedHeaderHashFailed => warn!(
                target: "neo",
                index = block.index(),
                error = "cached header hash failed",
                "refusing to persist block: cached header hash failed"
            ),
            PersistenceAdmission::VerificationFailed => warn!(
                target: "neo",
                index = block.index(),
                %block_hash,
                "refusing to persist block that failed verification"
            ),
            PersistenceAdmission::Accept => {}
        }
        false
    }

    pub(super) async fn persist_block_via_system(&self, block: &Arc<Block>) -> bool {
        let Some(context) = &self.system_context else {
            return false;
        };

        let Some(system) = context.neo_system() else {
            return false;
        };

        let hash = match Self::try_block_hash(block.as_ref()) {
            Ok(hash) => hash,
            Err(error) => {
                tracing::warn!(
                    target: "neo",
                    error = %error,
                    index = block.index(),
                    "failed to compute block hash before persistence"
                );
                return false;
            }
        };

        let started = std::time::Instant::now();
        let exec_block = Arc::clone(block);
        let outcome = if system.store().is_memory_mapped() || !exec_block.transactions.is_empty() {
            match tokio::task::spawn_blocking(move || system.persist_block_arc(exec_block)).await {
                Ok(result) => result,
                Err(join_err) => Err(format!("block persistence task failed: {join_err}")),
            }
        } else {
            system.persist_block_arc(exec_block)
        };
        let persist_elapsed = started.elapsed();
        if let Some(sys) = context.neo_system() {
            sys.execution_stats()
                .record_last_block_persist_us(persist_elapsed.as_micros() as u64);
        }
        let poisoned = context
            .neo_system()
            .is_some_and(|sys| sys.is_persistence_poisoned());
        self.pipeline_perf.persisted(persist_elapsed);
        match outcome {
            Ok(()) => {
                tracing::debug!(
                    target: "neo",
                    index = block.index(),
                    hash = %hash,
                    "persisted block successfully"
                );
                true
            }
            Err(error) => {
                tracing::warn!(
                    target: "neo",
                    %error,
                    index = block.index(),
                    hash = %hash,
                    poisoned,
                    "failed to persist block via NeoSystem"
                );
                // Record that the failure was local (storage/pipeline), not a
                // verdict about the block itself. Inventory handlers use this to
                // report a transient local failure to the peer-facing caller.
                self._local_persist_failures.fetch_add(1, Ordering::Relaxed);
                // Let the task manager release this height for a retry when
                // persistence is still healthy; when poisoned, avoid a futile
                // retry storm across the same poisoned instance.
                if !poisoned {
                    context.event_bus().publish_persist_failed(PersistFailed {
                        block: Arc::clone(block),
                        error: error.clone(),
                    });
                }
                false
            }
        }
    }

    /// Snapshot of the local persistence-failure counter.
    ///
    /// Callers sample this before triggering persistence and compare afterwards:
    /// an unchanged value means a persistence-rejecting verdict came from block
    /// validation, not from local storage.
    fn local_persist_failures(&self) -> u64 {
        self._local_persist_failures.load(Ordering::Relaxed)
    }

    fn deserialize_inventory<T>(payload: &[u8]) -> Option<T>
    where
        T: Serializable,
    {
        let mut reader = MemoryReader::new(payload);
        T::deserialize(&mut reader).ok()
    }

    async fn inventory_cache_get(&self, key: &InventoryCacheKey) -> Option<InventoryPayload> {
        self._inventory_cache.read().await.peek(key).cloned()
    }

    async fn inventory_cache_insert(&self, key: InventoryCacheKey, payload: InventoryPayload) {
        let mut cache = self._inventory_cache.write().await;
        if cache.peek(&key).is_some() {
            return;
        }
        cache.put(key, payload);
    }
}

/// Admission port that verifies transactions against a batch overlay.
///
/// Header and height checks still read the live context. Transaction expiry,
/// presence, conflicts and fees read `snapshot`, which already includes earlier
/// blocks of the same coalesced write-back.
pub(crate) struct OverlayAdmissionPort<'a> {
    context: &'a NeoSystemContext,
    snapshot: &'a neo_storage::persistence::PersistenceDataCache,
}

impl BlockAdmissionPort for OverlayAdmissionPort<'_> {
    fn persisted_height(&self) -> u32 {
        self.context.persisted_height()
    }

    fn header_at(&self, index: u32) -> Option<Header> {
        self.context.header_at(index)
    }

    fn last_header_height(&self) -> Option<u32> {
        self.context.last_header_height()
    }

    fn verify_against_cached_headers(&self, block: &PayloadBlock) -> bool {
        self.context.verify_against_cached_headers(block)
    }

    fn verify_against_store(&self, block: &PayloadBlock) -> bool {
        self.context.verify_against_store(block)
    }

    fn verify_header_witness(&self, block: &PayloadBlock) -> bool {
        neo_execution::ledger::verify_header_witness_v1(
            &block.header,
            self.context.settings().as_ref(),
            self.snapshot,
            Some(&self.context.header_cache()),
            neo_execution::ledger::HEADER_VERIFY_GAS,
        )
    }

    fn verify_transactions(&self, block: &PayloadBlock) -> bool {
        neo_execution::ledger::verify_block_transactions(
            &block.transactions,
            self.context.settings().as_ref(),
            self.snapshot,
        )
        .is_ok()
    }
}

/// The node's chain state, as the ledger admission policy asks for it.
///
/// The policy decides *whether* a block may be persisted; this only answers
/// what the policy asks: the persisted height, the verified headers, and the
/// two ways a header is verified. Nothing here decides anything itself.
impl BlockAdmissionPort for NeoSystemContext {
    fn persisted_height(&self) -> u32 {
        self.ledger().current_height()
    }

    fn header_at(&self, index: u32) -> Option<Header> {
        self.header_cache().get(index)
    }

    fn last_header_height(&self) -> Option<u32> {
        self.header_cache().last_index()
    }

    fn verify_against_cached_headers(&self, block: &PayloadBlock) -> bool {
        neo_execution::ledger::verify_block_with_cache(
            block,
            self.settings().as_ref(),
            &self.store_cache(),
            &self.header_cache(),
        )
    }

    fn verify_against_store(&self, block: &PayloadBlock) -> bool {
        neo_execution::ledger::verify_block(block, self.settings().as_ref(), &self.store_cache())
    }

    fn verify_header_witness(&self, block: &PayloadBlock) -> bool {
        neo_execution::ledger::verify_header_witness_v1(
            &block.header,
            self.settings().as_ref(),
            self.store_cache().data_cache(),
            Some(&self.header_cache()),
            neo_execution::ledger::HEADER_VERIFY_GAS,
        )
    }

    fn verify_transactions(&self, block: &PayloadBlock) -> bool {
        neo_execution::ledger::verify_block_transactions(
            &block.transactions,
            self.settings().as_ref(),
            self.store_cache().data_cache(),
        )
        .is_ok()
    }
}

mod actor;
mod block_processing;
mod handlers;
mod pipeline_perf;
mod transaction;

// Re-export types from neo-ledger
pub use neo_execution::ledger::blockchain::{
    BlockchainCommand, BlockchainHandle, FillCompleted, FillMemoryPool, Import, ImportError,
    ImportResult, InventoryPayload, PersistCompleted, PersistFailed, PreverifyCompleted,
    RelayResult, Reverify, ReverifyItem,
};

#[cfg(test)]
mod block_cache_budget_tests;
#[cfg(test)]
mod import_integrity_tests;
#[cfg(test)]
mod tests;
