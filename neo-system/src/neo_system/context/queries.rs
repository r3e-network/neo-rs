//! Blockchain, mempool, relay-cache, and rejection-cache queries on `NeoSystemContext`.

use parking_lot::Mutex;
use std::any::Any;
use std::sync::Arc;

use neo_execution::error::CoreResult;
use neo_execution::ledger::LedgerContext;
use neo_execution::ledger_contract::{HashOrIndex, LedgerContract};
use neo_primitives::contains_transaction_type::ContainsTransactionType;
use neo_primitives::{UInt160, UInt256, VerifyResult};
use neo_protocol::protocol_settings::ProtocolSettings;

use super::NeoSystemContext;
use crate::mempool::MemoryPool;
use crate::neo_system::relay::RelayExtensibleEntry;
use neo_p2p::p2p::payloads::{
    extensible_payload::ExtensiblePayload, header::Header, transaction::Transaction,
};

const MAX_LEDGER_QUERY_COUNT: usize = 65_536;

impl NeoSystemContext {
    /// Retrieves the registered higher-layer extension service of type `T`.
    pub fn get_service<T>(&self) -> CoreResult<Option<Arc<T>>>
    where
        T: Any + Send + Sync + 'static,
    {
        let guard = self.extensions.read();
        Ok(guard
            .get(&std::any::TypeId::of::<T>())
            .and_then(|service| Arc::downcast::<T>(Arc::clone(service)).ok()))
    }

    /// Returns the current best block index known to the system. This will be wired
    /// to the ledger subsystem once the persistence layer is fully ported.
    pub fn current_block_index(&self) -> u32 {
        self.ledger.current_height()
    }

    /// Attempts to retrieve a transaction from the local mempool or persisted store.
    pub fn try_get_transaction(&self, hash: &UInt256) -> Option<Transaction> {
        if let Some(tx) = self.ledger.get_transaction(hash) {
            return Some(tx);
        }

        let ledger_contract = LedgerContract::new();
        let store_cache = self.store_cache();
        ledger_contract
            .get_transaction_state(&store_cache, hash)
            .ok()
            .flatten()
            .map(|state| state.transaction().clone())
    }

    /// Attempts to retrieve a block by its hash from the local store.
    pub fn try_get_block(&self, hash: &UInt256) -> Option<neo_execution::ledger::Block> {
        if let Some(block) = self.ledger.get_block(hash) {
            return Some(block);
        }

        let ledger_contract = LedgerContract::new();
        let store_cache = self.store_cache();
        ledger_contract
            .get_block(&store_cache, HashOrIndex::Hash(*hash))
            .ok()
            .flatten()
    }

    /// Attempts to retrieve an extensible payload by hash.
    pub fn try_get_extensible(&self, hash: &UInt256) -> Option<ExtensiblePayload> {
        self.ledger.get_extensible(hash)
    }

    /// Returns block hashes starting at the provided hash, limited by `count`.
    pub fn block_hashes_from(&self, hash_start: &UInt256, count: usize) -> Vec<UInt256> {
        let count = count.min(MAX_LEDGER_QUERY_COUNT);
        let mut hashes = self.ledger.block_hashes_from(hash_start, count);
        if count == 0 {
            return hashes;
        }

        if hashes.len() >= count {
            return hashes;
        }

        let ledger_contract = LedgerContract::new();
        let store_cache = self.store_cache();
        if let Ok(Some(block)) =
            ledger_contract.get_block(&store_cache, HashOrIndex::Hash(*hash_start))
        {
            let Some(delta) = u32::try_from(hashes.len())
                .ok()
                .and_then(|len| 1u32.checked_add(len))
            else {
                return hashes;
            };
            let Some(mut next_index) = block.index().checked_add(delta) else {
                return hashes;
            };
            while hashes.len() < count {
                match ledger_contract.get_block_hash_by_index(&store_cache, next_index) {
                    Ok(Some(hash)) => hashes.push(hash),
                    _ => break,
                }
                let Some(next) = next_index.checked_add(1) else {
                    break;
                };
                next_index = next;
            }
        }

        hashes
    }

    /// Exposes the shared memory pool instance.
    pub fn memory_pool(&self) -> Arc<Mutex<MemoryPool>> {
        self.memory_pool.clone()
    }

    /// Attempts to retrieve a transaction from the in-memory pool without touching persistence.
    /// Returns the `Transaction` by cloning from the internal `Arc<Transaction>`.
    pub fn try_get_transaction_from_mempool(&self, hash: &UInt256) -> Option<Transaction> {
        self.memory_pool
            .lock()
            .try_get(hash)
            .map(|arc| (*arc).clone())
    }

    /// Determines whether a transaction exists in the mempool or persisted store.
    pub fn contains_transaction(&self, hash: &UInt256) -> ContainsTransactionType {
        if self.memory_pool.lock().contains_key(hash) {
            return ContainsTransactionType::ExistsInPool;
        }

        let ledger_contract = LedgerContract::new();
        let store_cache = self.store_cache();
        match ledger_contract.contains_transaction(&store_cache, hash) {
            Ok(true) => return ContainsTransactionType::ExistsInLedger,
            Ok(false) => {}
            Err(error) => {
                tracing::warn!(
                    target: "neo",
                    error = %error,
                    "ledger contains_transaction failed; treating as ExistsInLedger (fail-closed)"
                );
                return ContainsTransactionType::ExistsInLedger;
            }
        }

        ContainsTransactionType::NotExist
    }

    /// Determines whether the supplied transaction conflicts with on-chain entries.
    pub fn contains_conflict_hash(&self, hash: &UInt256, signers: &[UInt160]) -> bool {
        if signers.is_empty() {
            return false;
        }

        let ledger_contract = LedgerContract::new();
        let store_cache = self.store_cache();
        let settings = self.settings();
        let max_traceable = ledger_contract
            .max_traceable_blocks_snapshot(&store_cache, &settings)
            .unwrap_or(settings.max_traceable_blocks);

        ledger_contract
            .contains_conflict_hash(&store_cache, hash, signers, max_traceable)
            .unwrap_or_else(|error| {
                tracing::warn!(
                    target: "neo",
                    error = %error,
                    "ledger contains_conflict_hash failed; treating as conflict (fail-closed)"
                );
                true
            })
    }

    /// Returns true when the transaction was refused since the last block was
    /// persisted.
    ///
    /// Nothing about a refused transaction can have changed in between, so a
    /// peer announcing it again is answered without another verification.
    pub fn is_recently_rejected(&self, hash: &UInt256) -> bool {
        self.recent_rejects.lock().contains(hash)
    }

    /// Remembers a transaction refused with `result` until the next block is
    /// persisted. A refusal that does not judge the transaction is not kept.
    pub(crate) fn remember_rejection(&self, hash: UInt256, result: VerifyResult) {
        if is_judgement(result) {
            self.recent_rejects.lock().try_add(hash);
        }
    }

    /// Forgets every refused transaction. Called when a block is persisted:
    /// balances, conflicts and expiry all follow the chain tip, so a refusal
    /// may no longer hold.
    pub(crate) fn forget_rejections(&self) {
        self.recent_rejects.lock().clear();
    }

    /// Protocol settings shared with network components.
    pub fn settings(&self) -> Arc<ProtocolSettings> {
        self.settings.clone()
    }

    /// Returns the block hash at the specified index if known.
    pub fn block_hash_at(&self, index: u32) -> Option<UInt256> {
        if let Some(hash) = self.ledger.block_hash_at(index) {
            return Some(hash);
        }

        let ledger_contract = LedgerContract::new();
        let store_cache = self.store_cache();
        ledger_contract
            .get_block_hash_by_index(&store_cache, index)
            .ok()
            .flatten()
    }

    /// Returns headers starting from the supplied index.
    pub fn headers_from_index(&self, index_start: u32, count: usize) -> Vec<Header> {
        let count = count.min(MAX_LEDGER_QUERY_COUNT);
        if count == 0 {
            return Vec::new();
        }
        let current_index = self.ledger.current_height();
        if index_start > current_index {
            return Vec::new();
        }

        let mut headers = self.ledger.headers_from_index(index_start, count);
        if headers.len() >= count {
            return headers;
        }

        let ledger_contract = LedgerContract::new();
        let store_cache = self.store_cache();
        let Some(delta) = u32::try_from(headers.len()).ok() else {
            return headers;
        };
        let Some(mut next_index) = index_start.checked_add(delta) else {
            return headers;
        };

        while headers.len() < count {
            if let Some(cached) = self.header_cache.get(next_index) {
                headers.push(cached);
                let Some(next) = next_index.checked_add(1) else {
                    break;
                };
                next_index = next;
                continue;
            }
            let Ok(Some(hash)) = ledger_contract.get_block_hash_by_index(&store_cache, next_index)
            else {
                break;
            };
            let Ok(Some(trimmed)) = ledger_contract.get_trimmed_block(&store_cache, &hash) else {
                break;
            };
            headers.push(trimmed.header);
            let Some(next) = next_index.checked_add(1) else {
                break;
            };
            next_index = next;
        }

        headers
    }

    /// Returns the hashes of verified transactions in the memory pool, as
    /// asked for by a `mempool` P2P message (C# `GetVerifiedTransactions`).
    pub fn mempool_transaction_hashes(&self) -> Vec<UInt256> {
        self.memory_pool.lock().verified_hashes()
    }

    /// Registers a block with the in-memory ledger cache and returns its hash.
    pub fn record_block(
        &self,
        block: neo_execution::ledger::Block,
    ) -> neo_execution::error::CoreResult<UInt256> {
        let index = block.index();
        let hash = self.ledger.insert_block(block.clone()).map_err(|e| {
            neo_execution::error::CoreError::invalid_operation(format!(
                "Failed to insert block: {e}"
            ))
        })?;
        if self.ledger.current_height() < index {
            self.ledger.reanchor_to_tip(block).map_err(|e| {
                neo_execution::error::CoreError::invalid_operation(format!(
                    "Failed to re-anchor ledger tip at {index}: {e}"
                ))
            })?;
        }
        Ok(hash)
    }

    /// Registers a batch of persisted `(hash, block)` entries in the ledger cache.
    pub fn record_blocks_batch(&self, blocks: Vec<(UInt256, neo_execution::ledger::Block)>) {
        let tip_block = blocks
            .iter()
            .max_by_key(|(_, block)| block.index())
            .map(|(_, block)| block.clone());
        self.ledger.insert_blocks_batch(blocks);
        if let Some(tip) = tip_block
            && self.ledger.current_height() < tip.index()
        {
            let _ = self.ledger.reanchor_to_tip(tip);
        }
    }

    /// Registers an extensible payload with the in-memory ledger cache.
    pub fn record_extensible(
        &self,
        payload: ExtensiblePayload,
    ) -> neo_execution::error::CoreResult<UInt256> {
        let entry = RelayExtensibleEntry::try_new(payload.clone())?;
        let hash = entry.hash();
        self.relay_cache.add(entry);
        self.ledger.insert_extensible(payload)?;
        Ok(hash)
    }

    /// Attempts to retrieve a recently relayed extensible payload from the cache.
    pub fn try_get_relay_extensible(&self, hash: &UInt256) -> Option<ExtensiblePayload> {
        self.relay_cache.try_get(hash).map(|entry| entry.payload())
    }

    /// Returns the effective block interval with Policy overrides after `HF_Echidna`.
    pub fn time_per_block(&self) -> std::time::Duration {
        let store_cache = self.store_cache();
        let index = LedgerContract::new()
            .current_index(&store_cache)
            .unwrap_or(0);
        if !self
            .settings
            .is_hardfork_enabled(neo_protocol::Hardfork::HfEchidna, index)
        {
            return self.settings.time_per_block();
        }
        neo_execution::PolicyContract::get_milliseconds_per_block_snapshot(&store_cache)
            .map_or_else(
                || self.settings.time_per_block(),
                |ms| std::time::Duration::from_millis(ms as u64),
            )
    }

    /// Provides shared access to the underlying ledger context for advanced consumers.
    pub fn ledger_handle(&self) -> Arc<LedgerContext> {
        Arc::clone(&self.ledger)
    }
}

/// Whether `result` judges the transaction it refused.
///
/// `Succeed` and `AlreadyInPool` are not refusals: the pool answers for the
/// transaction. `UnableToVerify`, `LocalFailure` and `Unknown` report this
/// node's condition rather than the transaction's, so a later attempt may
/// succeed.
pub(super) fn is_judgement(result: VerifyResult) -> bool {
    !matches!(
        result,
        VerifyResult::Succeed
            | VerifyResult::AlreadyInPool
            | VerifyResult::UnableToVerify
            | VerifyResult::LocalFailure
            | VerifyResult::Unknown
    )
}
