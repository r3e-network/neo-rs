//
// transaction.rs - Transaction-related methods for Blockchain actor
//

use super::*;
use crate::mempool::{AdmissionChainPort, ChainQuery, ChainQueryError, ChainQueryResult};

/// The node's persisted chain state, as mempool admission asks for it.
///
/// Admission decides *whether* a transaction may enter the pool. This view only
/// answers the questions admission asks — the snapshot to verify and insert
/// against, the chain height for diagnostics, and the two persisted-state
/// lookups — over one store snapshot, so every gate and the insertion itself see
/// the same chain.
pub(super) struct PersistedChain<'a> {
    store_cache: &'a StoreCache,
    settings: &'a ProtocolSettings,
    ledger_contract: LedgerContract,
}

impl<'a> PersistedChain<'a> {
    /// Builds the view over one store snapshot and its protocol settings.
    pub(super) fn new(store_cache: &'a StoreCache, settings: &'a ProtocolSettings) -> Self {
        Self {
            store_cache,
            settings,
            ledger_contract: LedgerContract::new(),
        }
    }
}

impl AdmissionChainPort for PersistedChain<'_> {
    fn snapshot(&self) -> &PersistenceDataCache {
        self.store_cache.data_cache()
    }

    fn chain_height(&self) -> u32 {
        self.ledger_contract
            .current_index(self.store_cache)
            .unwrap_or(0)
    }

    fn contains_transaction(&self, hash: &UInt256) -> ChainQueryResult<bool> {
        self.ledger_contract
            .contains_transaction(self.store_cache, hash)
            .map_err(|error| {
                ChainQueryError::new(ChainQuery::TransactionExistence, error.to_string())
            })
    }

    fn max_traceable_blocks(&self) -> u32 {
        self.ledger_contract
            .max_traceable_blocks_snapshot(self.store_cache, self.settings)
            .unwrap_or(self.settings.max_traceable_blocks)
    }

    fn contains_conflict_hash(
        &self,
        hash: &UInt256,
        signers: &[UInt160],
        max_traceable_blocks: u32,
    ) -> ChainQueryResult<bool> {
        self.ledger_contract
            .contains_conflict_hash(self.store_cache, hash, signers, max_traceable_blocks)
            .map_err(|error| ChainQueryError::new(ChainQuery::ConflictExistence, error.to_string()))
    }

    fn check_transaction_presence_fast(
        &self,
        hash: &UInt256,
        signers: &[UInt160],
    ) -> Option<ChainQueryResult<neo_execution::TransactionPresence>> {
        Some(
            self.ledger_contract
                .check_transaction_presence_lazy(self.store_cache, hash, signers, self.settings)
                .map_err(|error| {
                    ChainQueryError::new(ChainQuery::TransactionExistence, error.to_string())
                }),
        )
    }
}

impl Blockchain {
    /// Admits a relayed transaction into the memory pool.
    ///
    /// The admission policy itself (pool membership, on-chain presence, persisted
    /// conflicts, then the pool's own checks) is owned by
    /// `crate::mempool::admit_transaction`; the actor only supplies the runtime pool
    /// handle and the chain-state view and returns the verdict.
    #[tracing::instrument(name = "blockchain_new_tx", skip(self, transaction), fields(tx_hash = tracing::field::Empty))]
    pub(super) fn on_new_transaction(&self, transaction: &Transaction) -> VerifyResult {
        self.admit_transaction_inner(transaction, false, None)
    }

    #[cfg(test)]
    #[tracing::instrument(name = "blockchain_preverified_tx", skip(self, transaction), fields(tx_hash = tracing::field::Empty))]
    pub(super) fn on_preverified_transaction(&self, transaction: &Transaction) -> VerifyResult {
        self.admit_transaction_inner(transaction, true, None)
    }

    #[tracing::instrument(name = "blockchain_preverified_tx", skip(self, transaction, classified), fields(tx_hash = tracing::field::Empty))]
    pub(super) fn on_preverified_transaction_classified(
        &self,
        transaction: &Transaction,
        classified: Option<&[neo_execution::ledger::StandardWitnessVerification]>,
    ) -> VerifyResult {
        self.admit_transaction_inner(transaction, true, classified)
    }

    fn admit_transaction_inner(
        &self,
        transaction: &Transaction,
        preverified: bool,
        classified: Option<&[neo_execution::ledger::StandardWitnessVerification]>,
    ) -> VerifyResult {
        let span = tracing::Span::current();
        if let Ok(hash) = transaction.try_hash() {
            span.record("tx_hash", tracing::field::display(&hash));
        }
        let Some(context) = &self.system_context else {
            return VerifyResult::Invalid;
        };

        // Pre-consensus anomaly firewall check (never applied to committed blocks).
        if let Some(matched) = context
            .tx_firewall()
            .check_transaction(transaction, neo_primitives::time_provider::unix_millis())
        {
            context
                .admission_failures_total
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            return matched.admission_result();
        }

        // Pin a consistent read snapshot so state-dependent validation and
        // view-scoped snapshot caching cannot observe torn mid-commit state.
        let Ok(store_cache) = context.try_read_snapshot_cache() else {
            context
                .admission_failures_total
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            return VerifyResult::UnableToVerify;
        };
        let settings = context.protocol_settings();
        let chain = PersistedChain::new(&store_cache, &settings);
        let memory_pool = context.memory_pool_handle();
        let mut pool = memory_pool.lock();
        let firewall_checked = pool.shares_tx_firewall(context.tx_firewall());
        let result = crate::mempool::admission::admit_transaction_checked(
            &mut pool,
            transaction,
            &chain,
            &settings,
            preverified,
            classified,
            firewall_checked,
        );
        if result != VerifyResult::Succeed {
            context
                .admission_failures_total
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            // Only a host witness deadline yields LocalFailure from the
            // admission path. Block processing has other local error modes.
            if result == VerifyResult::LocalFailure {
                context
                    .witness_timeouts_total
                    .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            }
        }
        result
    }
}
