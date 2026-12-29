//! Speculative snapshot used to verify later blocks of a write-back batch.
//!
//! C# `Block.Verify` for height `H` reads ledger tip `H-1`. A coalesced import
//! or P2P persist must therefore check each block's transactions against a
//! snapshot that already includes every earlier block of the same run. This
//! overlay clones the committed tip, verifies against that clone, then applies
//! the verified block onto the clone without touching the durable store,
//! runtime caches, or commit participants.

use super::engine_port::SystemEngineFactory;
use super::*;
use neo_execution::application_engine::NativeContractsCache;
use neo_execution::ledger::persistence::{
    EvidenceSink, FaultObservation, PersistOptions, RuntimeCacheSink, SnapshotStore,
    StoreTransactionPort,
};
use neo_execution::ledger::{LedgerError, persist_block};
use neo_protocol::payloads::Block;
use neo_storage::persistence::PersistenceDataCache;
use std::sync::Arc;

/// In-memory ledger view that advances as verified batch blocks are applied.
#[derive(Debug)]
pub struct VerificationOverlay {
    snapshot: Arc<PersistenceDataCache>,
}

impl VerificationOverlay {
    /// Snapshot that subsequent transaction checks must read.
    #[must_use]
    pub fn snapshot(&self) -> &PersistenceDataCache {
        self.snapshot.as_ref()
    }
}

struct OverlaySnapshotStore {
    snapshot: Arc<PersistenceDataCache>,
}

struct OverlayStoreTransaction {
    parent: Arc<PersistenceDataCache>,
    base_snapshot: Arc<PersistenceDataCache>,
}

impl SnapshotStore for OverlaySnapshotStore {
    fn open_transaction(
        &self,
        _options: &PersistOptions,
    ) -> Result<Box<dyn StoreTransactionPort>, LedgerError> {
        let base_snapshot = Arc::new(self.snapshot.clone_cache_from_arc());
        Ok(Box::new(OverlayStoreTransaction {
            parent: Arc::clone(&self.snapshot),
            base_snapshot,
        }))
    }
}

impl StoreTransactionPort for OverlayStoreTransaction {
    fn base_snapshot(&self) -> Arc<PersistenceDataCache> {
        Arc::clone(&self.base_snapshot)
    }

    fn commit(self: Box<Self>) -> Result<(), String> {
        self.parent.merge_from_child(self.base_snapshot.as_ref());
        Ok(())
    }
}

struct OverlayRuntimeCache;

impl RuntimeCacheSink for OverlayRuntimeCache {
    fn record_block(&self, _block: &Block) -> Result<(), String> {
        Ok(())
    }

    fn record_tip(&self, _index: u32) {}

    fn broadcast_block_received(&self, _block_hash: neo_primitives::UInt256, _block_height: u32) {}
}

struct OverlayEvidenceSink;

impl EvidenceSink for OverlayEvidenceSink {
    fn available_capacity(&self) -> usize {
        0
    }

    fn try_emit(&self, _observation: &FaultObservation) -> bool {
        false
    }

    fn record_dropped(&self, _dropped: u64) {}
}

impl NeoSystem {
    /// Opens a writable clone of the committed tip for batch transaction checks.
    #[must_use]
    pub fn open_verification_overlay(&self) -> VerificationOverlay {
        let store_cache = self.store_cache();
        VerificationOverlay {
            snapshot: Arc::new(store_cache.data_cache().clone_cache()),
        }
    }

    /// Applies `block` onto `overlay` so later blocks of the same run verify
    /// against tip `block.index()`.
    ///
    /// The durable store, runtime ledger, and commit participants are left
    /// unchanged. A failure here means the block cannot be represented as the
    /// predecessor of the next height.
    pub fn apply_block_to_verification_overlay(
        &self,
        overlay: &VerificationOverlay,
        block: &Block,
    ) -> Result<(), String> {
        let recorder = Arc::new(ExecutionRecorder::default());
        recorder.set_materialize_executed(false);
        let engines = SystemEngineFactory {
            settings: self.context().settings(),
            native_services: self.native_services.clone(),
            native_method_cache: Arc::new(Mutex::new(NativeContractsCache::default())),
            native_engine_pool: None,
            tx_overlay_pool: None,
            recorder,
            execution_mode: ExecutionMode::Canonical,
            stats: Arc::new(ExecutionStats::default()),
            hybrid_fast_ctx: std::sync::OnceLock::new(),
            state_reads_collector: None,
        };
        persist_block(
            block.clone(),
            &OverlaySnapshotStore {
                snapshot: Arc::clone(&overlay.snapshot),
            },
            &engines,
            &OverlayRuntimeCache,
            &OverlayEvidenceSink,
            &[],
            &PersistOptions {
                fast_sync: true,
                update_runtime_cache: false,
                capture_receipts: Some(false),
            },
        )
        .map(|_| ())
        .map_err(|error| {
            format!(
                "failed to apply block {} onto the batch verification overlay: {error}",
                block.index()
            )
        })
    }
}
