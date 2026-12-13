//! Ledger contract storage operations.
//!
//! Migrated from `neo-core/src/smart_contract/native/ledger_contract/storage.rs`.
//!
//! Import adaptation:
//! - `crate::error::{CoreError, CoreResult}` → `neo_smart_contract::error::{CoreError, CoreResult}`
//! - `crate::hardfork::Hardfork` → `neo_protocol::Hardfork`
//! - `crate::ledger::Block` → `neo_protocol::execution::Block`
//! - `crate::persistence::{PersistenceDataCache, read_only_store::ReadOnlyStoreGeneric}` → `neo_storage::persistence::{PersistenceDataCache, read_only_store::ReadOnlyStoreGeneric}`
//! - `crate::protocol_settings::ProtocolSettings` → `neo_protocol::ProtocolSettings`
//! - `crate::smart_contract::native::{policy_contract::PolicyContract, trimmed_block::TrimmedBlock}` → `crate::native::{policy_contract::PolicyContract, trimmed_block::TrimmedBlock}`
//! - `crate::smart_contract::{StorageItem, StorageKey}` → `neo_storage::{StorageItem, StorageKey}`
//! - `crate::{UInt160, UInt256}` → `neo_primitives::{UInt160, UInt256}`

use super::keys::{
    block_hash_storage_key, block_storage_key, current_block_storage_key,
    transaction_conflict_storage_key, transaction_storage_key,
};
use super::state::{
    TransactionStateRecord, deserialize_hash_index_state, deserialize_transaction_record,
    deserialize_trimmed_block, serialize_hash_index_state, serialize_transaction_record,
    serialize_trimmed_block,
};
use super::{HashOrIndex, LedgerContract, PersistedTransactionState};
use crate::native::{policy_contract::PolicyContract, trimmed_block::TrimmedBlock};
use neo_cryptography::Hex;
use neo_primitives::{UInt160, UInt256};
use neo_protocol::Hardfork;
use neo_protocol::ProtocolSettings;
use neo_protocol::execution::Block;
use neo_smart_contract::error::{CoreError as Error, CoreResult as Result};
use neo_storage::persistence::{PersistenceDataCache, read_only_store::ReadOnlyStoreGeneric};
use neo_storage::{StorageItem, StorageKey};
use neo_vm::VmState as VMState;

impl LedgerContract {
    /// Gets the current block hash from the persisted state.
    pub fn current_hash<S>(&self, snapshot: &S) -> Result<UInt256>
    where
        S: ReadOnlyStoreGeneric<StorageKey, StorageItem>,
    {
        let key = current_block_storage_key(self.id);
        if let Some(item) = snapshot.try_get(&key) {
            let state = deserialize_hash_index_state(&item.value_bytes())?;
            return Ok(state.hash);
        }
        Ok(UInt256::default())
    }

    /// Gets the current block index (height) from the persisted state.
    pub fn current_index<S>(&self, snapshot: &S) -> Result<u32>
    where
        S: ReadOnlyStoreGeneric<StorageKey, StorageItem>,
    {
        let key = current_block_storage_key(self.id);
        if let Some(item) = snapshot.try_get(&key) {
            let state = deserialize_hash_index_state(&item.value_bytes())?;
            return Ok(state.index);
        }
        Ok(0)
    }

    /// Retrieves a block by hash or index.
    pub fn get_block<S>(&self, snapshot: &S, hash_or_index: HashOrIndex) -> Result<Option<Block>>
    where
        S: ReadOnlyStoreGeneric<StorageKey, StorageItem>,
    {
        match hash_or_index {
            HashOrIndex::Hash(hash) => self.try_read_block(snapshot, &hash),
            HashOrIndex::Index(index) => {
                if let Some(hash) = self.load_block_hash(snapshot, index)? {
                    self.try_read_block(snapshot, &hash)
                } else {
                    Ok(None)
                }
            }
        }
    }

    /// Checks whether a block exists in storage.
    pub fn contains_block<S>(&self, snapshot: &S, hash: &UInt256) -> bool
    where
        S: ReadOnlyStoreGeneric<StorageKey, StorageItem>,
    {
        let key = block_storage_key(self.id, hash);
        snapshot.try_get(&key).is_some()
    }

    /// Checks whether a transaction exists in storage.
    pub fn contains_transaction<S>(&self, snapshot: &S, hash: &UInt256) -> Result<bool>
    where
        S: ReadOnlyStoreGeneric<StorageKey, StorageItem>,
    {
        Ok(self.try_read_transaction_state(snapshot, hash)?.is_some())
    }

    /// Checks whether a conflict stub for `hash` is stored for one of `signers` and
    /// is still within the traceable window.
    pub fn contains_conflict_hash<S>(
        &self,
        snapshot: &S,
        hash: &UInt256,
        signers: &[UInt160],
        max_traceable_blocks: u32,
    ) -> Result<bool>
    where
        S: ReadOnlyStoreGeneric<StorageKey, StorageItem>,
    {
        if signers.is_empty() {
            return Ok(false);
        }

        let current_index = self.current_index(snapshot)?;
        let key = transaction_storage_key(self.id, hash);

        let Some(TransactionStateRecord::ConflictStub {
            block_index: stub_index,
        }) = self.read_transaction_record(snapshot, &key)?
        else {
            return Ok(false);
        };

        if !Self::is_traceable_block(current_index, stub_index, max_traceable_blocks) {
            return Ok(false);
        }

        for signer in signers {
            let signer_key = transaction_conflict_storage_key(self.id, hash, signer);
            if let Some(TransactionStateRecord::ConflictStub { block_index }) =
                self.read_transaction_record(snapshot, &signer_key)?
                && Self::is_traceable_block(current_index, block_index, max_traceable_blocks)
            {
                return Ok(true);
            }
        }

        Ok(false)
    }

    /// Returns the effective `MaxTraceableBlocks` limit for the current height,
    /// applying hardfork activation and the policy contract ceiling.
    pub fn max_traceable_blocks_snapshot<S>(
        &self,
        snapshot: &S,
        settings: &ProtocolSettings,
    ) -> Result<u32>
    where
        S: ReadOnlyStoreGeneric<StorageKey, StorageItem>,
    {
        let current_index = self.current_index(snapshot)?;
        let mut value = if settings.is_hardfork_enabled(Hardfork::HfEchidna, current_index) {
            max_traceable_blocks_from_snapshot(snapshot, settings.max_traceable_blocks)
        } else {
            settings.max_traceable_blocks
        };

        if value == 0 {
            value = settings.max_traceable_blocks;
        }

        value = value.min(PolicyContract::MAX_MAX_TRACEABLE_BLOCKS);
        Ok(value.max(1))
    }

    pub(super) fn try_read_block<S>(&self, snapshot: &S, hash: &UInt256) -> Result<Option<Block>>
    where
        S: ReadOnlyStoreGeneric<StorageKey, StorageItem>,
    {
        let key = block_storage_key(self.id, hash);
        let Some(item) = snapshot.try_get(&key) else {
            return Ok(None);
        };

        let trimmed = deserialize_trimmed_block(&item.value_bytes())?;
        let mut transactions = Vec::with_capacity(trimmed.hashes.len());
        for tx_hash in &trimmed.hashes {
            if let Some(state) = self.try_read_transaction_state(snapshot, tx_hash)? {
                transactions.push(state.transaction().clone());
            } else {
                return Ok(None);
            }
        }

        Ok(Some(Block::new(trimmed.header, transactions)))
    }

    pub(super) fn load_block_hash<S>(&self, snapshot: &S, index: u32) -> Result<Option<UInt256>>
    where
        S: ReadOnlyStoreGeneric<StorageKey, StorageItem>,
    {
        let key = block_hash_storage_key(self.id, index);
        if let Some(item) = snapshot.try_get(&key) {
            let bytes = item.value_bytes();
            let hash = UInt256::from_bytes(&bytes)
                .map_err(|e| Error::invalid_data(format!("Invalid block hash bytes: {e}")))?;
            return Ok(Some(hash));
        }
        Ok(None)
    }

    /// Returns the block hash recorded for the given block index.
    pub fn get_block_hash_by_index<S>(&self, snapshot: &S, index: u32) -> Result<Option<UInt256>>
    where
        S: ReadOnlyStoreGeneric<StorageKey, StorageItem>,
    {
        self.load_block_hash(snapshot, index)
    }

    /// Returns the trimmed block (header plus transaction hashes) with the given hash.
    pub fn get_trimmed_block<S>(&self, snapshot: &S, hash: &UInt256) -> Result<Option<TrimmedBlock>>
    where
        S: ReadOnlyStoreGeneric<StorageKey, StorageItem>,
    {
        let key = block_storage_key(self.id, hash);
        tracing::debug!(
            contract_id = self.id,
            block_hash = %hash,
            storage_key = %Hex::encode(key.to_array()),
            "querying trimmed block from storage"
        );
        let Some(item) = snapshot.try_get(&key) else {
            return Ok(None);
        };

        let trimmed = deserialize_trimmed_block(&item.value_bytes())?;
        Ok(Some(trimmed))
    }

    pub(super) fn try_read_transaction_state<S>(
        &self,
        snapshot: &S,
        hash: &UInt256,
    ) -> Result<Option<PersistedTransactionState>>
    where
        S: ReadOnlyStoreGeneric<StorageKey, StorageItem>,
    {
        let key = transaction_storage_key(self.id, hash);
        match self.read_transaction_record(snapshot, &key)? {
            Some(TransactionStateRecord::Full(state)) => Ok(Some(state)),
            _ => Ok(None),
        }
    }

    fn read_transaction_record<S>(
        &self,
        snapshot: &S,
        key: &StorageKey,
    ) -> Result<Option<TransactionStateRecord>>
    where
        S: ReadOnlyStoreGeneric<StorageKey, StorageItem>,
    {
        snapshot
            .try_get(key)
            .map(|item| deserialize_transaction_record(&item.value_bytes()))
            .transpose()
    }

    /// Returns the persisted on-chain state of the transaction with the given hash.
    pub fn get_transaction_state<S>(
        &self,
        snapshot: &S,
        hash: &UInt256,
    ) -> Result<Option<PersistedTransactionState>>
    where
        S: ReadOnlyStoreGeneric<StorageKey, StorageItem>,
    {
        self.try_read_transaction_state(snapshot, hash)
    }

    /// Stores a trimmed block and its height index without transaction records.
    pub(super) fn store_block_headers_and_trimmed(
        &self,
        snapshot: &PersistenceDataCache,
        block: &Block,
    ) -> Result<()> {
        let block_hash = block.hash();
        let index = block.index();
        let trimmed = TrimmedBlock::try_from_block(block)?;
        let block_bytes = serialize_trimmed_block(&trimmed)?;

        let hash_key = block_hash_storage_key(self.id, index);
        put_item(
            snapshot,
            hash_key,
            StorageItem::from_bytes(block_hash.to_bytes().clone()),
        );

        let block_key = block_storage_key(self.id, &block_hash);
        tracing::debug!(
            contract_id = self.id,
            block_hash = %block_hash,
            storage_key = %Hex::encode(block_key.to_array()),
            "persisting trimmed block to storage"
        );
        put_item(snapshot, block_key, StorageItem::from_bytes(block_bytes));
        tracing::debug!(
            contract_id = self.id,
            block_hash = %block_hash,
            "trimmed block persisted to storage"
        );
        Ok(())
    }

    /// Stores a trimmed block, its height index, and its transaction records.
    ///
    /// Callers must also update the current-block pointer after all block state
    /// has been staged successfully, normally through [`Self::set_current_block_state`].
    pub fn store_block_state(
        &self,
        snapshot: &PersistenceDataCache,
        block: &Block,
        tx_states: &[PersistedTransactionState],
    ) -> Result<()> {
        let tx_records = self.prepare_transaction_records(tx_states)?;
        self.store_block_headers_and_trimmed(snapshot, block)?;
        debug_assert_eq!(block.transactions.len(), tx_states.len());
        self.put_transaction_records(snapshot, tx_records);
        Ok(())
    }

    pub(super) fn update_current_block_state(
        &self,
        snapshot: &PersistenceDataCache,
        hash: &UInt256,
        index: u32,
    ) -> Result<()> {
        let key = current_block_storage_key(self.id);
        let bytes = serialize_hash_index_state(hash, index)?;
        put_item(snapshot, key, StorageItem::from_bytes(bytes));
        Ok(())
    }

    /// Repairs or updates the persisted current block pointer.
    pub fn set_current_block_state(
        &self,
        snapshot: &PersistenceDataCache,
        hash: &UInt256,
        index: u32,
    ) -> Result<()> {
        self.update_current_block_state(snapshot, hash, index)
    }

    #[allow(dead_code)]
    pub(crate) fn persist_transaction_state(
        &self,
        snapshot: &PersistenceDataCache,
        state: &PersistedTransactionState,
    ) -> Result<()> {
        let tx_hash = state.try_transaction_hash()?;
        let tx_key = transaction_storage_key(self.id, &tx_hash);
        let tx_bytes = serialize_transaction_record(&TransactionStateRecord::Full(state.clone()))?;
        put_item(snapshot, tx_key, StorageItem::from_bytes(tx_bytes));
        Ok(())
    }

    pub(super) fn prepare_transaction_records(
        &self,
        states: &[PersistedTransactionState],
    ) -> Result<Vec<(UInt256, Vec<u8>)>> {
        states
            .iter()
            .map(|state| {
                let hash = state.try_transaction_hash()?;
                let bytes =
                    serialize_transaction_record(&TransactionStateRecord::Full(state.clone()))?;
                Ok((hash, bytes))
            })
            .collect()
    }

    fn put_transaction_records(
        &self,
        snapshot: &PersistenceDataCache,
        records: Vec<(UInt256, Vec<u8>)>,
    ) {
        for (tx_hash, tx_bytes) in records {
            let tx_key = transaction_storage_key(self.id, &tx_hash);
            put_item(snapshot, tx_key, StorageItem::from_bytes(tx_bytes));
        }
    }

    /// Returns the storage key holding a transaction's persisted state record.
    pub fn transaction_storage_key(&self, hash: &UInt256) -> StorageKey {
        transaction_storage_key(self.id, hash)
    }

    /// Rewrites the stored VM execution state (`HALT`/`FAULT`) of a transaction
    /// after its application.
    pub fn update_transaction_vm_state(
        &self,
        snapshot: &PersistenceDataCache,
        hash: &UInt256,
        vm_state: VMState,
    ) -> Result<()> {
        let key = transaction_storage_key(self.id, hash);
        if let Some(TransactionStateRecord::Full(mut state)) =
            self.read_transaction_record(snapshot, &key)?
        {
            state.set_vm_state(vm_state);
            let updated = serialize_transaction_record(&TransactionStateRecord::Full(state))?;
            put_item(snapshot, key, StorageItem::from_bytes(updated));
        }
        Ok(())
    }

    pub(super) fn persist_conflict_stub(
        &self,
        snapshot: &PersistenceDataCache,
        conflict_hash: &UInt256,
        block_index: u32,
        signers: &[UInt160],
    ) -> Result<()> {
        let record = TransactionStateRecord::ConflictStub { block_index };
        let bytes = serialize_transaction_record(&record)?;

        let key = transaction_storage_key(self.id, conflict_hash);
        put_item(snapshot, key, StorageItem::from_bytes(bytes.clone()));

        for signer in signers {
            let signer_key = transaction_conflict_storage_key(self.id, conflict_hash, signer);
            put_item(snapshot, signer_key, StorageItem::from_bytes(bytes.clone()));
        }

        Ok(())
    }

    /// Applies a batch of transaction VM state updates in order.
    pub fn update_transaction_vm_states(
        &self,
        snapshot: &PersistenceDataCache,
        updates: &[(UInt256, VMState)],
    ) -> Result<()> {
        for (hash, vm_state) in updates {
            self.update_transaction_vm_state(snapshot, hash, *vm_state)?;
        }
        Ok(())
    }
}

fn put_item(snapshot: &PersistenceDataCache, key: StorageKey, item: StorageItem) {
    // PersistenceDataCache::update is an upsert. A preceding get only repeated the
    // persistent point lookup; block/hash keys are new on the common path,
    // while current-block and VM-state records still replace existing values.
    snapshot.update(key, item);
}

pub(super) fn max_traceable_blocks_from_snapshot<S>(snapshot: &S, default: u32) -> u32
where
    S: ReadOnlyStoreGeneric<StorageKey, StorageItem>,
{
    PolicyContract::get_max_traceable_blocks_snapshot(snapshot)
        .filter(|&value| value > 0)
        .unwrap_or(default)
}
