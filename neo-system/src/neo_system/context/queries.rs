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

    /// Remembers a transaction refusal under its unsigned hash only when the
    /// refusal cannot be caused by malleable witnesses or transient pool state.
    pub(crate) fn remember_rejection_for_tx(
        &self,
        tx: &neo_protocol::payloads::Transaction,
        hash: UInt256,
        result: VerifyResult,
    ) {
        let unsigned_invalid = result == VerifyResult::Invalid
            && (tx.signers().is_empty()
                || tx.script().is_empty()
                || tx.system_fee() < 0
                || tx.network_fee() < 0);
        if is_judgement(result) || unsigned_invalid {
            self.recent_rejects.lock().try_add(hash);
        }
    }

    /// Forgets every refused transaction. Called when a block is persisted:
    /// balances, conflicts and expiry all follow the chain tip, so a refusal
    /// may no longer hold.
    pub(crate) fn forget_rejections(&self) {
        self.recent_rejects.lock().clear();
    }

    /// Records a locally submitted transaction (`sendrawtransaction`) for status
    /// queries and optional periodic rebroadcasting until it confirms or expires.
    pub fn track_local_transaction(&self, hash: UInt256, valid_until_block: u32) {
        let mut tracked = self.tracked_local_txs.lock();
        if tracked.len() >= super::MAX_TRACKED_LOCAL_TXS
            && !tracked.contains_key(&hash)
            && let Some(evict_key) = tracked.iter().min_by_key(|(_, vub)| **vub).map(|(h, _)| *h)
        {
            tracked.remove(&evict_key);
        }
        tracked.insert(hash, valid_until_block);
    }

    /// Removes a transaction from the local tracking table (e.g. once confirmed).
    pub fn untrack_local_transaction(&self, hash: &UInt256) {
        self.tracked_local_txs.lock().remove(hash);
    }

    /// Returns `true` when `hash` is currently tracked as a locally submitted transaction.
    #[must_use]
    pub fn is_local_transaction_tracked(&self, hash: &UInt256) -> bool {
        self.tracked_local_txs.lock().contains_key(hash)
    }

    /// Maximum number of local registrations, independent of mempool capacity.
    #[must_use]
    pub const fn local_transaction_tracking_capacity(&self) -> usize {
        super::MAX_TRACKED_LOCAL_TXS
    }

    /// Return the registered valid-until height if it is still in the future.
    /// A registration can outlive pool membership. Inspecting it never prunes it.
    #[must_use]
    pub fn pending_local_transaction_expiry_at(&self, hash: &UInt256, height: u32) -> Option<u32> {
        self.tracked_local_txs
            .lock()
            .get(hash)
            .copied()
            .filter(|&expiry| expiry > height)
    }

    /// Observe the local relay registration without pruning it.
    #[must_use]
    pub fn has_pending_local_transaction_at(&self, hash: &UInt256, height: u32) -> bool {
        self.pending_local_transaction_expiry_at(hash, height)
            .is_some()
    }

    /// Return the registered valid-until height, pruning only this hash if it
    /// has expired at the height of the caller's ledger snapshot.
    #[must_use]
    pub fn pending_local_transaction_expiry_or_prune_at(
        &self,
        hash: &UInt256,
        height: u32,
    ) -> Option<u32> {
        let mut tracked = self.tracked_local_txs.lock();
        let &expiry = tracked.get(hash)?;
        if expiry <= height {
            tracked.remove(hash);
            return None;
        }
        Some(expiry)
    }

    /// Check a pending registration and remove it if it has expired.
    #[must_use]
    pub fn is_local_transaction_pending_at(&self, hash: &UInt256, height: u32) -> bool {
        self.pending_local_transaction_expiry_or_prune_at(hash, height)
            .is_some()
    }

    /// Returns the number of currently tracked locally submitted transactions.
    #[must_use]
    pub fn tracked_local_tx_count(&self) -> usize {
        self.tracked_local_txs.lock().len()
    }

    /// Prunes expired (`valid_until_block <= current_height`) and on-chain
    /// confirmed entries from `tracked_local_txs` so the gauge stays accurate
    /// even when periodic rebroadcasting is disabled.
    pub fn prune_tracked_local_transactions(&self) {
        self.pending_local_transactions();
    }

    fn pending_local_transactions(&self) -> Vec<(UInt256, u32)> {
        let current_height = self.current_block_index();
        let mut candidates: Vec<_> = {
            let mut tracked = self.tracked_local_txs.lock();
            tracked.retain(|_, vub| *vub > current_height);
            tracked.iter().map(|(h, vub)| (*h, *vub)).collect()
        };
        if candidates.is_empty() {
            return candidates;
        }
        // Never hold the tracker or global pool lock across up to 10,000 MDBX reads.
        let ledger = LedgerContract::new();
        let store_cache = self.store_cache();
        let mut confirmed = Vec::new();
        candidates.retain(|(hash, _)| {
            let included = ledger
                .contains_transaction(&store_cache, hash)
                .unwrap_or(false);
            if included {
                confirmed.push(*hash);
            }
            !included
        });
        drop(store_cache);
        if !confirmed.is_empty() {
            let mut tracked = self.tracked_local_txs.lock();
            for hash in confirmed {
                tracked.remove(&hash);
            }
        }
        candidates
    }

    /// Page through verified local transactions by expiry, breaking ties by hash.
    /// Once the last eligible hash is reached, start a new round on the next call.
    pub fn collect_pending_local_txs_for_rebroadcast(&self, max_batch: usize) -> Vec<UInt256> {
        let mut candidates = self.pending_local_transactions();
        if max_batch == 0 {
            return Vec::new();
        }
        let key = |(hash, expiry): &(UInt256, u32)| (*expiry, hash.as_bytes());
        candidates.sort_unstable_by_key(key);
        let mut after = self.local_tx_rebroadcast_after.lock();
        let start = after.take().map_or(0, |last| {
            let boundary = key(&last);
            candidates.partition_point(|entry| key(entry) <= boundary)
        });
        let mut ready = Vec::with_capacity(max_batch.min(candidates.len()));
        let pool = self.memory_pool.lock();
        // Only wrap if the entire suffix was ineligible. Never fill a short
        // final page with duplicates from the beginning of this round.
        for group in [&candidates[start..], &candidates[..start]] {
            for entry @ (hash, _) in group {
                if !pool
                    .try_get_with_verified(hash)
                    .is_some_and(|(_, verified)| verified)
                {
                    continue;
                }
                ready.push(*hash);
                if ready.len() == max_batch {
                    if candidates.last() != Some(entry) {
                        *after = Some(*entry);
                    }
                    return ready;
                }
            }
            if !ready.is_empty() {
                break;
            }
        }
        ready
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
        self.ledger.insert_or_reanchor_block(block).map_err(|e| {
            neo_execution::error::CoreError::invalid_operation(format!(
                "Failed to insert block: {e}"
            ))
        })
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

/// Whether `result` is a witness-independent, block-scoped refusal safe to
/// cache under the unsigned transaction hash (`tx.hash()` excludes witnesses).
///
/// Witness-dependent or transient outcomes (`InvalidSignature`, `Invalid`,
/// `OverSize`, `InsufficientFunds`, `HasConflicts`, `OutOfMemory`, `PolicyFail`)
/// are excluded so malleable witness bytes cannot censor an honest copy.
pub(super) fn is_judgement(result: VerifyResult) -> bool {
    matches!(
        result,
        VerifyResult::Expired
            | VerifyResult::NotYetValid
            | VerifyResult::InvalidScript
            | VerifyResult::InvalidAttribute
            | VerifyResult::AlreadyExists
    )
}

#[cfg(test)]
mod tracked_local_tx_tests {
    use super::*;
    use neo_protocol::ProtocolSettings;

    #[tokio::test]
    async fn local_expiry_inspection_keeps_registrations_until_explicit_pruning() {
        let mut settings = ProtocolSettings::testnet();
        settings.seed_list.clear();
        let system = crate::NeoSystem::new(settings, None, None).expect("system");
        let context = system.context();
        let hash = UInt256::from([0x31; 32]);
        let other = UInt256::from([0x32; 32]);
        context.track_local_transaction(other, 0);

        assert_eq!(context.pending_local_transaction_expiry_at(&hash, 0), None);
        assert_eq!(
            context.pending_local_transaction_expiry_or_prune_at(&hash, 0),
            None
        );
        for (expiry, height, expected) in [
            (0, 0, None),
            (1, 0, Some(1)),
            (500, 12, Some(500)),
            (500, 500, None),
            (500, 501, None),
            (u32::MAX, u32::MAX - 1, Some(u32::MAX)),
            (u32::MAX, u32::MAX, None),
        ] {
            context.track_local_transaction(hash, expiry);
            assert_eq!(
                context.pending_local_transaction_expiry_at(&hash, height),
                expected
            );
            assert_eq!(
                context.has_pending_local_transaction_at(&hash, height),
                expected.is_some()
            );
            assert!(context.is_local_transaction_tracked(&hash));
            assert_eq!(
                context.pending_local_transaction_expiry_or_prune_at(&hash, height),
                expected
            );
            assert_eq!(
                context.is_local_transaction_tracked(&hash),
                expected.is_some()
            );

            context.track_local_transaction(hash, expiry);
            assert_eq!(
                context.is_local_transaction_pending_at(&hash, height),
                expected.is_some()
            );
            assert_eq!(
                context.is_local_transaction_tracked(&hash),
                expected.is_some()
            );
            assert!(context.is_local_transaction_tracked(&other));
        }
    }

    #[tokio::test]
    async fn local_tracking_capacity_matches_the_eviction_boundary() {
        let mut settings = ProtocolSettings::testnet();
        settings.seed_list.clear();
        let system = crate::NeoSystem::new(settings, None, None).expect("system");
        let context = system.context();
        let capacity = context.local_transaction_tracking_capacity();
        let first = UInt256::zero();
        context.track_local_transaction(first, 1);
        for i in 1..capacity {
            let mut hash = [0; 32];
            hash[..8].copy_from_slice(&(i as u64).to_le_bytes());
            context.track_local_transaction(UInt256::from(hash), 100);
        }
        assert_eq!(context.tracked_local_tx_count(), capacity);
        context.track_local_transaction(first, 2);
        assert_eq!(
            context.pending_local_transaction_expiry_at(&first, 0),
            Some(2)
        );
        assert_eq!(context.tracked_local_tx_count(), capacity);
        let next = UInt256::from([0xff; 32]);
        context.track_local_transaction(next, u32::MAX);
        assert_eq!(context.tracked_local_tx_count(), capacity);
        assert!(!context.is_local_transaction_tracked(&first));
        assert!(context.is_local_transaction_tracked(&next));
    }

    #[tokio::test]
    async fn tracked_local_txs_prunes_expired_and_collects_verified_only() {
        let mut settings = ProtocolSettings::testnet();
        settings.seed_list.clear();
        let system = crate::NeoSystem::new(settings, None, None).expect("system");

        let expired_hash = UInt256::from([0x10; 32]);
        let pending_not_in_pool = UInt256::from([0x20; 32]);
        system.track_local_transaction(expired_hash, 0);
        system.track_local_transaction(pending_not_in_pool, 500);
        assert_eq!(system.tracked_local_tx_count(), 2);
        assert!(system.is_local_transaction_tracked(&expired_hash));
        assert!(system.is_local_transaction_tracked(&pending_not_in_pool));

        let ready = system.collect_pending_local_txs_for_rebroadcast(16);
        assert!(ready.is_empty());
        assert!(
            !system.is_local_transaction_tracked(&expired_hash),
            "expired local tx (vub <= current_height) must be pruned"
        );
        assert!(
            system.is_local_transaction_tracked(&pending_not_in_pool),
            "unexpired local tx must remain tracked until expiry or confirmation"
        );

        system.untrack_local_transaction(&pending_not_in_pool);
        assert!(!system.is_local_transaction_tracked(&pending_not_in_pool));
        assert_eq!(system.tracked_local_tx_count(), 0);

        system.track_local_transaction(expired_hash, 0);
        system.prune_tracked_local_transactions();
        assert_eq!(system.tracked_local_tx_count(), 0);
    }
}
