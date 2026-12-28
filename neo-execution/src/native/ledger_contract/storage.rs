//! Ledger contract storage operations.
//!
//! Migrated from `neo-core/src/smart_contract/native/ledger_contract/storage.rs`.
//!
//! Import adaptation:
//! - `crate::error::{CoreError, CoreResult}` → `crate::error::{CoreError, CoreResult}`
//! - `crate::hardfork::Hardfork` → `neo_protocol::Hardfork`
//! - `crate::ledger::Block` → `neo_protocol::execution::Block`
//! - `crate::persistence::{PersistenceDataCache, read_only_store::ReadOnlyStoreGeneric}` → `neo_storage::persistence::{PersistenceDataCache, read_only_store::ReadOnlyStoreGeneric}`
//! - `crate::protocol_settings::ProtocolSettings` → `neo_protocol::ProtocolSettings`
//! - `crate::smart_contract::native::{policy_contract::PolicyContract, trimmed_block::TrimmedBlock}` → `crate::native::{policy_contract::PolicyContract, trimmed_block::TrimmedBlock}`
//! - `crate::smart_contract::{StorageItem, StorageKey}` → `neo_storage::{StorageItem, StorageKey}`
//! - `crate::{UInt160, UInt256}` → `neo_primitives::{UInt160, UInt256}`

use super::keys::{
    block_hash_storage_key, block_storage_key, current_block_storage_key,
    last_header_with_script_storage_key, raw_block_hash_key, raw_block_key, raw_current_block_key,
    raw_transaction_key, transaction_conflict_storage_key, transaction_storage_key,
};
use super::state::{
    TransactionStateRecord, TransactionVmStatePatch, deserialize_hash_index_state,
    deserialize_transaction_record, deserialize_trimmed_block, patch_transaction_record_vm_state,
    patch_transaction_record_vm_state_in_place, serialize_hash_index_state,
    serialize_payload_trimmed_block, serialize_transaction_record,
    serialize_transaction_state_direct, serialize_trimmed_block,
};
use super::{HashOrIndex, LedgerContract, PersistedTransactionState};
use crate::error::{CoreError as Error, CoreResult as Result};
use crate::native::{
    hash_index_state::HashIndexState, policy_contract::PolicyContract, trimmed_block::TrimmedBlock,
};
use neo_cryptography::Hex;
use neo_primitives::{UInt160, UInt256};
use neo_protocol::Hardfork;
use neo_protocol::ProtocolSettings;
use neo_protocol::payloads::Block;
use neo_storage::persistence::{PersistenceDataCache, read_only_store::ReadOnlyStoreGeneric};
use neo_storage::{StorageItem, StorageKey};
use neo_vm::VmState as VMState;

/// Single-lookup status of a transaction hash in [`LedgerContract`] storage.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TransactionPresence {
    /// Neither a persisted transaction nor an active signer conflict stub exists.
    Absent,
    /// A full or hash-only transaction record exists in ledger storage.
    Exists,
    /// An active conflict stub within `MaxTraceableBlocks` matches one of the queried signers.
    Conflicts,
}

/// Inclusion information retained by both full and compact ledgers.
/// Conflict stubs do not establish transaction inclusion.
#[derive(Debug, Clone)]
pub struct TransactionConfirmation {
    /// Height containing the confirmed transaction.
    pub block_index: u32,
    /// Transaction and VM state, absent below a compact ledger's traceable window.
    pub state: Option<PersistedTransactionState>,
}

impl LedgerContract {
    /// Decode an existing current-block record (canonical or legacy) for readers
    /// that must distinguish a missing pointer from a persisted genesis block.
    pub fn decode_current_block_state(bytes: &[u8]) -> Result<HashIndexState> {
        deserialize_hash_index_state(bytes)
    }

    /// Gets the current block hash from the persisted state.
    ///
    /// An empty store has no pointer yet, so the default hash is the pre-genesis
    /// value. A store that already holds genesis block `0` without
    /// `PREFIX_CURRENT_BLOCK` is corrupt and fails closed, matching
    /// [`Self::current_index`].
    pub fn current_hash<S>(&self, snapshot: &S) -> Result<UInt256>
    where
        S: ReadOnlyStoreGeneric<StorageKey, StorageItem>,
    {
        let key = current_block_storage_key(self.id);
        if let Some(item) = snapshot.try_get(&key) {
            let state = deserialize_hash_index_state(&item.value_bytes())?;
            return Ok(state.hash);
        }
        if self.get_block_hash_by_index(snapshot, 0)?.is_some() {
            return Err(Error::invalid_data(
                "Ledger current-block pointer is missing from a store that already contains genesis",
            ));
        }
        Ok(UInt256::default())
    }

    /// Gets the last persisted version-1 header whose witness carried a non-empty
    /// verification script (`Neo v3.11.6`, `LedgerContract.GetLastHeaderWithScript`, PR #4874).
    pub fn get_last_header_with_script<S>(
        &self,
        snapshot: &S,
    ) -> Result<Option<neo_protocol::payloads::Header>>
    where
        S: ReadOnlyStoreGeneric<StorageKey, StorageItem>,
    {
        let key = last_header_with_script_storage_key(self.id);
        let Some(item) = snapshot.try_get(&key) else {
            return Ok(None);
        };
        let hash = UInt256::from_bytes(&item.value_bytes())
            .map_err(|e| Error::serialization(e.to_string()))?;
        Ok(self.get_trimmed_block(snapshot, &hash)?.map(|tb| tb.header))
    }

    /// Gets the current block index (height) from the persisted state.
    ///
    /// An empty store has no pointer yet, so height `0` is the pre-genesis
    /// value. A store that already holds genesis block `0` without
    /// `PREFIX_CURRENT_BLOCK` is corrupt and fails closed, matching C#
    /// `LedgerContract.CurrentIndex`, which throws when the pointer is absent.
    pub fn current_index<S>(&self, snapshot: &S) -> Result<u32>
    where
        S: ReadOnlyStoreGeneric<StorageKey, StorageItem>,
    {
        let key = current_block_storage_key(self.id);
        if let Some(item) = snapshot.try_get(&key) {
            let state = deserialize_hash_index_state(&item.value_bytes())?;
            return Ok(state.index);
        }
        if self.get_block_hash_by_index(snapshot, 0)?.is_some() {
            return Err(Error::invalid_data(
                "Ledger current-block pointer is missing from a store that already contains genesis",
            ));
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
        Ok(self.get_transaction_confirmation(snapshot, hash)?.is_some())
    }

    /// Reads the inclusion height even when only the historical hash is retained.
    pub fn get_transaction_confirmation<S>(
        &self,
        snapshot: &S,
        hash: &UInt256,
    ) -> Result<Option<TransactionConfirmation>>
    where
        S: ReadOnlyStoreGeneric<StorageKey, StorageItem>,
    {
        let Some(item) = snapshot.try_get(&self.transaction_storage_key(hash)) else {
            return Ok(None);
        };
        Self::decode_transaction_confirmation(&item.value_bytes())
    }

    /// Read the VM state for a transaction listed in a trimmed block.
    /// Pruned or hash-only records have no state to compare. Reject a retained
    /// record that contradicts the inclusion height or is only a conflict stub.
    pub fn confirmed_transaction_vm_state(
        &self,
        snapshot: &PersistenceDataCache,
        hash: &UInt256,
        height: u32,
    ) -> Result<Option<VMState>> {
        snapshot
            .with_value_bytes(&self.transaction_storage_key(hash), |bytes| {
                super::state::confirmed_vm_state(bytes, height)
            })
            .unwrap_or(Ok(None))
    }

    /// Decode the value from a transaction-prefix scan without a second lookup.
    pub fn decode_transaction_confirmation(
        bytes: &[u8],
    ) -> Result<Option<TransactionConfirmation>> {
        Ok(match deserialize_transaction_record(bytes)? {
            TransactionStateRecord::Full(state) => Some(TransactionConfirmation {
                block_index: state.block_index(),
                state: Some(state),
            }),
            TransactionStateRecord::HashOnly { block_index } => Some(TransactionConfirmation {
                block_index,
                state: None,
            }),
            TransactionStateRecord::ConflictStub { .. } => None,
        })
    }

    /// Encode a historical transaction below the traceable window for compact import.
    pub fn encode_transaction_hash_only_entry(
        &self,
        hash: &UInt256,
        block_index: u32,
    ) -> Result<(StorageKey, StorageItem)> {
        let bytes = super::state::hash_only_record_bytes(block_index);
        Ok((
            self.transaction_storage_key(hash),
            StorageItem::from_slice(&bytes),
        ))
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
        Ok(matches!(
            self.check_transaction_presence(
                snapshot,
                hash,
                signers,
                current_index,
                max_traceable_blocks,
            )?,
            TransactionPresence::Conflicts
        ))
    }

    /// Checks whether `hash` exists as a persisted transaction or matches a traceable
    /// conflict stub for any of `signers` with a single base storage lookup.
    pub fn check_transaction_presence<S>(
        &self,
        snapshot: &S,
        hash: &UInt256,
        signers: &[UInt160],
        current_index: u32,
        max_traceable_blocks: u32,
    ) -> Result<TransactionPresence>
    where
        S: ReadOnlyStoreGeneric<StorageKey, StorageItem>,
    {
        self.check_transaction_presence_for_signers(
            snapshot,
            hash,
            signers.iter(),
            current_index,
            max_traceable_blocks,
        )
    }

    /// Single-read transaction existence/conflict check that avoids reading
    /// `CurrentBlock` and `Policy.MaxTraceableBlocks` unless a persisted
    /// conflict stub actually exists for `hash` (the rare <0.1% case).
    pub fn check_transaction_presence_lazy<S>(
        &self,
        snapshot: &S,
        hash: &UInt256,
        signers: &[UInt160],
        settings: &ProtocolSettings,
    ) -> Result<TransactionPresence>
    where
        S: ReadOnlyStoreGeneric<StorageKey, StorageItem>,
    {
        let key = transaction_storage_key(self.id, hash);
        match self.read_transaction_record(snapshot, &key)? {
            None => Ok(TransactionPresence::Absent),
            Some(TransactionStateRecord::Full(_) | TransactionStateRecord::HashOnly { .. }) => {
                Ok(TransactionPresence::Exists)
            }
            Some(TransactionStateRecord::ConflictStub {
                block_index: stub_index,
            }) => {
                let current_index = self.current_index(snapshot)?;
                let max_traceable_blocks = self
                    .max_traceable_blocks_snapshot(snapshot, settings)
                    .unwrap_or(settings.max_traceable_blocks);
                if !Self::is_traceable_block(current_index, stub_index, max_traceable_blocks) {
                    return Ok(TransactionPresence::Absent);
                }
                for signer in signers {
                    let signer_key = transaction_conflict_storage_key(self.id, hash, signer);
                    if let Some(TransactionStateRecord::ConflictStub { block_index }) =
                        self.read_transaction_record(snapshot, &signer_key)?
                        && Self::is_traceable_block(
                            current_index,
                            block_index,
                            max_traceable_blocks,
                        )
                    {
                        return Ok(TransactionPresence::Conflicts);
                    }
                }
                Ok(TransactionPresence::Absent)
            }
        }
    }

    /// Iterator variant of [`Self::check_transaction_presence`] avoiding caller `Vec` allocation.
    pub fn check_transaction_presence_for_signers<'a, S, I>(
        &self,
        snapshot: &S,
        hash: &UInt256,
        signers: I,
        current_index: u32,
        max_traceable_blocks: u32,
    ) -> Result<TransactionPresence>
    where
        S: ReadOnlyStoreGeneric<StorageKey, StorageItem>,
        I: IntoIterator<Item = &'a UInt160>,
    {
        let key = transaction_storage_key(self.id, hash);
        match self.read_transaction_record(snapshot, &key)? {
            None => Ok(TransactionPresence::Absent),
            Some(TransactionStateRecord::Full(_) | TransactionStateRecord::HashOnly { .. }) => {
                Ok(TransactionPresence::Exists)
            }
            Some(TransactionStateRecord::ConflictStub {
                block_index: stub_index,
            }) => {
                if !Self::is_traceable_block(current_index, stub_index, max_traceable_blocks) {
                    return Ok(TransactionPresence::Absent);
                }
                for signer in signers {
                    let signer_key = transaction_conflict_storage_key(self.id, hash, signer);
                    if let Some(TransactionStateRecord::ConflictStub { block_index }) =
                        self.read_transaction_record(snapshot, &signer_key)?
                        && Self::is_traceable_block(
                            current_index,
                            block_index,
                            max_traceable_blocks,
                        )
                    {
                        return Ok(TransactionPresence::Conflicts);
                    }
                }
                Ok(TransactionPresence::Absent)
            }
        }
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
                transactions.push(state.into_transaction());
            } else {
                return Ok(None);
            }
        }

        Ok(Some(Block::from_parts(trimmed.header, transactions)))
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
        Ok(self
            .get_transaction_confirmation(snapshot, hash)?
            .and_then(|record| record.state))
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

    /// Encodes the two storage entries (`height -> hash`, `hash -> trimmed block`) for a
    /// payload header and its transaction hashes without staging them.
    pub(super) fn encode_payload_block_headers_and_trimmed(
        &self,
        header: &neo_protocol::payloads::Header,
        tx_hashes: &[UInt256],
    ) -> Result<[(StorageKey, StorageItem); 2]> {
        let block_hash = header.hash();
        let index = header.index();
        let block_bytes = serialize_payload_trimmed_block(header, tx_hashes)?;
        Ok([
            (
                block_hash_storage_key(self.id, index),
                StorageItem::from_bytes(block_hash.as_ref().to_vec()),
            ),
            (
                block_storage_key(self.id, &block_hash),
                StorageItem::from_bytes(block_bytes),
            ),
        ])
    }

    /// Stores a trimmed block and its height index without deep-cloning a full `Block`.
    pub(super) fn store_payload_block_headers_and_trimmed(
        &self,
        snapshot: &PersistenceDataCache,
        header: &neo_protocol::payloads::Header,
        tx_hashes: &[UInt256],
    ) -> Result<()> {
        let block_hash = header.hash();
        let [(hash_key, hash_item), (block_key, block_item)] =
            self.encode_payload_block_headers_and_trimmed(header, tx_hashes)?;
        put_item(snapshot, hash_key, hash_item);

        tracing::debug!(
            contract_id = self.id,
            block_hash = %block_hash,
            storage_key = %Hex::encode(block_key.to_array()),
            "persisting trimmed block to storage"
        );
        put_item(snapshot, block_key, block_item);
        if header.version() == 1 && !header.witness.verification_script().is_empty() {
            put_item(
                snapshot,
                last_header_with_script_storage_key(self.id),
                StorageItem::from_slice(block_hash.as_byte_slice()),
            );
        }
        tracing::debug!(
            contract_id = self.id,
            block_hash = %block_hash,
            "trimmed block persisted to storage"
        );
        Ok(())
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
            StorageItem::from_slice(block_hash.as_byte_slice()),
        );

        let block_key = block_storage_key(self.id, &block_hash);
        tracing::debug!(
            contract_id = self.id,
            block_hash = %block_hash,
            storage_key = %Hex::encode(block_key.to_array()),
            "persisting trimmed block to storage"
        );
        put_item(snapshot, block_key, StorageItem::from_bytes(block_bytes));
        if block.header.version() == 1 && !block.header.witness.verification_script().is_empty() {
            put_item(
                snapshot,
                last_header_with_script_storage_key(self.id),
                StorageItem::from_slice(block_hash.as_byte_slice()),
            );
        }
        tracing::debug!(
            contract_id = self.id,
            block_hash = %block_hash,
            "trimmed block persisted to storage"
        );
        Ok(())
    }

    fn encode_block_trimmed_bytes(
        header: &neo_protocol::payloads::Header,
        tx_hashes: &[UInt256],
    ) -> Result<Vec<u8>> {
        use neo_primitives::codec::{BinaryWriter, Serializable};
        if tx_hashes.len() > u16::MAX as usize {
            return Err(Error::serialization(
                "trimmed block exceeds max transaction count".to_string(),
            ));
        }
        let mut writer = BinaryWriter::with_capacity(144 + tx_hashes.len().saturating_mul(32));
        <neo_protocol::payloads::Header as Serializable>::serialize(header, &mut writer)
            .map_err(|e| Error::serialization(e.to_string()))?;
        writer
            .write_var_uint(tx_hashes.len() as u64)
            .map_err(|e| Error::serialization(e.to_string()))?;
        for hash in tx_hashes {
            writer
                .write_bytes(hash.as_ref())
                .map_err(|e| Error::serialization(e.to_string()))?;
        }
        Ok(writer.into_bytes())
    }

    /// Encodes the `PREFIX_BLOCK_HASH` index entry for `index -> block_hash`.
    pub fn encode_block_hash_entry(
        &self,
        index: u32,
        block_hash: &UInt256,
    ) -> (StorageKey, StorageItem) {
        (
            block_hash_storage_key(self.id, index),
            StorageItem::from_bytes(block_hash.as_ref().to_vec()),
        )
    }

    /// Encodes an empty block's `PREFIX_BLOCK` trimmed payload entry keyed by `block_hash`.
    pub fn encode_trimmed_block_entry(
        &self,
        header: &neo_protocol::payloads::Header,
        block_hash: &UInt256,
        tx_hashes: &[UInt256],
    ) -> Result<(StorageKey, StorageItem)> {
        let block_bytes = Self::encode_block_trimmed_bytes(header, tx_hashes)?;
        Ok((
            block_storage_key(self.id, block_hash),
            StorageItem::from_bytes(block_bytes),
        ))
    }

    /// Serializes the two unique storage entries (`block_hash`, `trimmed_block`) for an empty block
    /// without touching the cache lock.
    pub fn encode_empty_block_entries(
        &self,
        header: &neo_protocol::payloads::Header,
        block_hash: &UInt256,
    ) -> Result<((StorageKey, StorageItem), (StorageKey, StorageItem))> {
        self.encode_block_entries(header, block_hash, &[])
    }

    /// Serializes the two unique storage entries (`block_hash`, `trimmed_block`) for any block
    /// without touching the cache lock.
    pub fn encode_block_entries(
        &self,
        header: &neo_protocol::payloads::Header,
        block_hash: &UInt256,
        tx_hashes: &[UInt256],
    ) -> Result<((StorageKey, StorageItem), (StorageKey, StorageItem))> {
        let block_bytes = Self::encode_block_trimmed_bytes(header, tx_hashes)?;
        let index = header.index();
        Ok((
            (
                block_hash_storage_key(self.id, index),
                StorageItem::from_bytes(block_hash.as_ref().to_vec()),
            ),
            (
                block_storage_key(self.id, block_hash),
                StorageItem::from_bytes(block_bytes),
            ),
        ))
    }

    /// Encodes the two unique storage entries (`block_hash`, `trimmed_block`) for an
    /// empty block directly onto stack-allocated raw keys and a caller-reused
    /// `BinaryWriter` (zero per-block heap allocations).
    pub fn encode_empty_block_raw_into(
        &self,
        header: &neo_protocol::payloads::Header,
        block_hash: &UInt256,
        writer: &mut neo_primitives::codec::BinaryWriter,
    ) -> Result<([u8; 9], [u8; 37])> {
        use neo_primitives::codec::Serializable;
        writer.clear();
        <neo_protocol::payloads::Header as Serializable>::serialize(header, writer)
            .map_err(|e| Error::serialization(e.to_string()))?;
        writer
            .write_var_uint(0)
            .map_err(|e| Error::serialization(e.to_string()))?;

        let id_bytes = self.id.to_le_bytes();
        let mut raw_hash_key = [0u8; 9];
        raw_hash_key[..4].copy_from_slice(&id_bytes);
        raw_hash_key[4] = super::PREFIX_BLOCK_HASH;
        raw_hash_key[5..9].copy_from_slice(&header.index().to_be_bytes());

        let mut raw_block_key = [0u8; 37];
        raw_block_key[..4].copy_from_slice(&id_bytes);
        raw_block_key[4] = super::PREFIX_BLOCK;
        raw_block_key[5..37].copy_from_slice(block_hash.as_ref());

        Ok((raw_hash_key, raw_block_key))
    }

    /// Serializes the two unique storage entries (`block_hash`, `trimmed_block`) for an empty block
    /// directly as raw serialized store `(key, value)` pairs without wrapping `StorageKey`/`StorageItem`.
    pub fn encode_empty_block_raw_entries(
        &self,
        header: &neo_protocol::payloads::Header,
        block_hash: &UInt256,
    ) -> Result<((Vec<u8>, Vec<u8>), (Vec<u8>, Vec<u8>))> {
        self.encode_block_raw_entries(header, block_hash, &[])
    }

    /// Serializes the two unique storage entries (`block_hash`, `trimmed_block`) for any block
    /// directly as raw serialized store `(key, value)` pairs without wrapping `StorageKey`/`StorageItem`.
    pub fn encode_block_raw_entries(
        &self,
        header: &neo_protocol::payloads::Header,
        block_hash: &UInt256,
        tx_hashes: &[UInt256],
    ) -> Result<((Vec<u8>, Vec<u8>), (Vec<u8>, Vec<u8>))> {
        let block_bytes = Self::encode_block_trimmed_bytes(header, tx_hashes)?;
        let index = header.index();
        Ok((
            (
                raw_block_hash_key(self.id, index),
                block_hash.as_ref().to_vec(),
            ),
            (raw_block_key(self.id, block_hash), block_bytes),
        ))
    }

    /// Encodes a transaction storage entry directly from payload transaction + final VM state.
    pub fn encode_transaction_entry(
        &self,
        tx: &neo_protocol::payloads::Transaction,
        tx_hash: &UInt256,
        block_index: u32,
        vm_state: VMState,
    ) -> Result<(StorageKey, StorageItem)> {
        let tx_bytes = serialize_transaction_state_direct(tx, block_index, vm_state.to_byte())?;
        Ok((
            transaction_storage_key(self.id, tx_hash),
            StorageItem::from_bytes(tx_bytes),
        ))
    }

    /// Encodes a transaction storage entry as raw serialized store `(key, value)` bytes.
    pub fn encode_transaction_raw_entry(
        &self,
        tx: &neo_protocol::payloads::Transaction,
        tx_hash: &UInt256,
        block_index: u32,
        vm_state: VMState,
    ) -> Result<(Vec<u8>, Vec<u8>)> {
        let tx_bytes = serialize_transaction_state_direct(tx, block_index, vm_state.to_byte())?;
        Ok((raw_transaction_key(self.id, tx_hash), tx_bytes))
    }

    /// Encodes the `current_block` pointer entry (`hash + height`) without acquiring cache locks.
    pub fn encode_current_block_entry(
        &self,
        block_hash: &UInt256,
        index: u32,
    ) -> Result<(StorageKey, StorageItem)> {
        Ok((
            current_block_storage_key(self.id),
            StorageItem::from_bytes(serialize_hash_index_state(block_hash, index)?),
        ))
    }

    /// Encodes the `current_block` pointer entry directly as a raw serialized store
    /// `(key, value)` pair without wrapping `StorageKey`/`StorageItem`.
    pub fn encode_current_block_raw_entry(
        &self,
        block_hash: &UInt256,
        index: u32,
    ) -> Result<(Vec<u8>, Vec<u8>)> {
        Ok((
            raw_current_block_key(self.id),
            serialize_hash_index_state(block_hash, index)?,
        ))
    }

    /// Persists an empty block directly from an execution header without cloning the header,
    /// allocating a `TrimmedBlock`, or converting to a payload block.
    pub fn persist_empty_block_fast(
        &self,
        snapshot: &PersistenceDataCache,
        header: &neo_protocol::payloads::Header,
        block_hash: &UInt256,
    ) -> Result<()> {
        let ((hash_key, hash_item), (block_key, block_item)) =
            self.encode_empty_block_entries(header, block_hash)?;
        let (current_key, current_item) =
            self.encode_current_block_entry(block_hash, header.index())?;
        put_item(snapshot, hash_key, hash_item);
        put_item(snapshot, block_key, block_item);
        if header.version() == 1 && !header.witness.verification_script().is_empty() {
            put_item(
                snapshot,
                last_header_with_script_storage_key(self.id),
                StorageItem::from_slice(block_hash.as_byte_slice()),
            );
        }
        put_item(snapshot, current_key, current_item);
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
        let tx_bytes = serialize_transaction_state_direct(
            state.transaction(),
            state.block_index(),
            state.vm_state_raw(),
        )?;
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
                let bytes = serialize_transaction_state_direct(
                    state.transaction(),
                    state.block_index(),
                    state.vm_state_raw(),
                )?;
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

    /// Returns the storage key holding a transaction's persisted state record without instantiating `LedgerContract`.
    #[inline]
    pub fn transaction_storage_key_static(hash: &UInt256) -> StorageKey {
        transaction_storage_key(Self::ID, hash)
    }

    /// Returns the storage key holding a transaction's persisted state record.
    pub fn transaction_storage_key(&self, hash: &UInt256) -> StorageKey {
        transaction_storage_key(self.id, hash)
    }

    /// Rewrites the stored VM execution state (`HALT`/`FAULT`) of a transaction
    /// after its application without constructing a `LedgerContract` instance.
    pub fn update_transaction_vm_state_static(
        snapshot: &PersistenceDataCache,
        hash: &UInt256,
        vm_state: VMState,
    ) -> Result<()> {
        let key = transaction_storage_key(Self::ID, hash);
        let mut unchanged = false;
        let patched = snapshot.try_patch_value_in_place(&key, |bytes| {
            match patch_transaction_record_vm_state_in_place(bytes, vm_state) {
                TransactionVmStatePatch::Patched => true,
                TransactionVmStatePatch::Unchanged => {
                    unchanged = true;
                    false
                }
                TransactionVmStatePatch::Fallback => false,
            }
        });
        if patched || unchanged {
            return Ok(());
        }
        let Some(item) = snapshot.try_get(&key) else {
            return Ok(());
        };
        let bytes = item.value_bytes();
        if let Some(patch) = patch_transaction_record_vm_state(bytes.as_ref(), vm_state) {
            if let Some(updated) = patch {
                put_item(snapshot, key, StorageItem::from_bytes(updated));
            }
            return Ok(());
        }
        if let TransactionStateRecord::Full(mut state) =
            deserialize_transaction_record(bytes.as_ref())?
        {
            state.set_vm_state(vm_state);
            let updated = serialize_transaction_state_direct(
                state.transaction(),
                state.block_index(),
                state.vm_state_raw(),
            )?;
            put_item(snapshot, key, StorageItem::from_bytes(updated));
        }
        Ok(())
    }

    /// Rewrites the stored VM execution state (`HALT`/`FAULT`) of a transaction
    /// after its application.
    pub fn update_transaction_vm_state(
        &self,
        snapshot: &PersistenceDataCache,
        hash: &UInt256,
        vm_state: VMState,
    ) -> Result<()> {
        Self::update_transaction_vm_state_static(snapshot, hash, vm_state)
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

    /// Writes one already-executed block and its transaction records without
    /// running the VM.
    ///
    /// Storage order matches C# `LedgerContract.OnPersist`: the height index and
    /// trimmed block are written first, then each transaction's full state
    /// (including the supplied VM state), then that transaction's `Conflicts`
    /// stubs. A later transaction in the same block therefore replaces an
    /// earlier conflict stub that named it.
    pub fn stage_anchor_block_with_vm_states(
        &self,
        snapshot: &PersistenceDataCache,
        block: &Block,
        vm_states: &[u8],
    ) -> Result<()> {
        if vm_states.len() != block.transactions.len() {
            return Err(Error::native_contract(format!(
                "anchor block {} has {} transactions but {} VM states",
                block.index(),
                block.transactions.len(),
                vm_states.len()
            )));
        }
        let block_index = block.index();
        let mut tx_hashes = Vec::with_capacity(block.transactions.len());
        for tx in &block.transactions {
            tx_hashes.push(
                tx.try_hash()
                    .map_err(|e| Error::serialization(e.to_string()))?,
            );
        }
        self.store_payload_block_headers_and_trimmed(snapshot, &block.header, &tx_hashes)?;
        for ((tx, tx_hash), vm_state) in block
            .transactions
            .iter()
            .zip(tx_hashes.iter())
            .zip(vm_states.iter())
        {
            let tx_bytes = serialize_transaction_state_direct(tx, block_index, *vm_state)?;
            put_item(
                snapshot,
                self.transaction_storage_key(tx_hash),
                StorageItem::from_bytes(tx_bytes),
            );
            let conflicts: Vec<UInt256> = tx
                .attributes()
                .iter()
                .filter_map(|attr| match attr {
                    neo_protocol::payloads::TransactionAttribute::Conflicts(conflict) => {
                        Some(conflict.hash)
                    }
                    _ => None,
                })
                .collect();
            if conflicts.is_empty() {
                continue;
            }
            let signer_accounts: Vec<UInt160> =
                tx.signers().iter().map(|signer| signer.account).collect();
            for conflict_hash in conflicts {
                self.persist_conflict_stub(
                    snapshot,
                    &conflict_hash,
                    block_index,
                    &signer_accounts,
                )?;
            }
        }
        Ok(())
    }

    /// Stores only the height-to-hash index entry for `index`.
    ///
    /// Used by compact imports that keep the parent hash of the traceable
    /// window without retaining that parent block body.
    pub fn stage_block_hash_index(
        &self,
        snapshot: &PersistenceDataCache,
        index: u32,
        hash: &UInt256,
    ) {
        put_item(
            snapshot,
            block_hash_storage_key(self.id, index),
            StorageItem::from_bytes(hash.as_ref().to_vec()),
        );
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

#[cfg(test)]
mod fast_persist_tests {
    use super::*;
    use neo_primitives::{UInt160, UInt256};
    use neo_protocol::payloads::{Header, Witness};

    #[test]
    fn hash_only_entry_preserves_record_tag_and_little_endian_height() {
        let ledger = LedgerContract::new();
        let hash = UInt256::from([0x52; 32]);
        for (block_index, expected) in [
            (0, [3u8, 0, 0, 0, 0]),
            (1, [3, 1, 0, 0, 0]),
            (0x8123_4567, [3, 0x67, 0x45, 0x23, 0x81]),
            (u32::MAX, [3, 0xff, 0xff, 0xff, 0xff]),
        ] {
            let (key, item) = ledger
                .encode_transaction_hash_only_entry(&hash, block_index)
                .unwrap();
            let owned =
                serialize_transaction_record(&TransactionStateRecord::HashOnly { block_index })
                    .unwrap();
            assert_eq!(key, LedgerContract::transaction_storage_key_static(&hash));
            assert_eq!(item.value(), expected);
            assert_eq!(owned, expected);
        }
    }

    #[test]
    fn hash_only_records_confirm_inclusion_without_creating_a_native_transaction() {
        let ledger = LedgerContract::new();
        let snapshot = PersistenceDataCache::new(false);
        let hash = UInt256::from([0x52; 32]);
        for height in [0, 1, u32::MAX] {
            let (key, item) = ledger
                .encode_transaction_hash_only_entry(&hash, height)
                .unwrap();
            let bytes = item.value_bytes();
            assert!(LedgerContract::decode_transaction_confirmation(&bytes[..4]).is_err());
            let mut trailing = bytes.to_vec();
            trailing.push(0);
            assert!(LedgerContract::decode_transaction_confirmation(&trailing).is_err());
            snapshot.update(key, item);
            let confirmation = ledger
                .get_transaction_confirmation(&snapshot, &hash)
                .unwrap()
                .unwrap();
            assert_eq!(confirmation.block_index, height);
            assert!(confirmation.state.is_none());
            assert!(ledger.contains_transaction(&snapshot, &hash).unwrap());
            assert!(
                ledger
                    .get_transaction_state(&snapshot, &hash)
                    .unwrap()
                    .is_none()
            );
        }
    }

    #[test]
    fn persist_empty_block_fast_matches_canonical_storage_items() {
        let header = Header::from_parts(
            0,
            UInt256::from([7u8; 32]),
            UInt256::from([8u8; 32]),
            1_700_000_000_000,
            42,
            19,
            2,
            UInt160::from([9u8; 20]),
            Witness::new_with_scripts(vec![1, 2], vec![3, 4]),
            None,
        );
        let block_hash = header.hash();
        let ledger = LedgerContract::new();

        let canonical = PersistenceDataCache::new(false);
        ledger
            .store_payload_block_headers_and_trimmed(&canonical, &header, &[])
            .expect("canonical trimmed");
        ledger
            .update_current_block_state(&canonical, &block_hash, header.index())
            .expect("canonical current");

        let fast = PersistenceDataCache::new(false);
        ledger
            .persist_empty_block_fast(&fast, &header, &block_hash)
            .expect("fast persist");

        assert_eq!(
            fast.extract_raw_changes().len(),
            canonical.extract_raw_changes().len()
        );
        let mut fast_entries = fast.extract_raw_changes();
        let mut canonical_entries = canonical.extract_raw_changes();
        fast_entries.sort();
        canonical_entries.sort();
        assert_eq!(fast_entries, canonical_entries);

        let ((k1, v1), (k2, v2)) = ledger
            .encode_empty_block_entries(&header, &block_hash)
            .expect("wrapped");
        let ((rk1, rv1), (rk2, rv2)) = ledger
            .encode_empty_block_raw_entries(&header, &block_hash)
            .expect("raw");
        assert_eq!((rk1, rv1), (k1.to_array(), v1.to_value()));
        assert_eq!((rk2, rv2), (k2.to_array(), v2.to_value()));
    }

    #[test]
    fn payload_trimmed_block_and_vm_state_patch_match_canonical_encoding() {
        let header = Header::from_parts(
            0,
            UInt256::from([3u8; 32]),
            UInt256::from([4u8; 32]),
            1_700_000_000_000,
            7,
            12,
            0,
            UInt160::from([5u8; 20]),
            Witness::new_with_scripts(vec![1, 2], vec![3, 4]),
            None,
        );
        let hashes = vec![UInt256::from([11u8; 32]), UInt256::from([22u8; 32])];
        let trimmed = TrimmedBlock::create(header.clone(), hashes.clone());
        let canonical_bytes = serialize_trimmed_block(&trimmed).expect("canonical trimmed");
        let direct_bytes =
            serialize_payload_trimmed_block(&header, &hashes).expect("direct trimmed");
        assert_eq!(direct_bytes, canonical_bytes);

        let mut tx = neo_protocol::payloads::Transaction::new();
        tx.set_nonce(99);
        tx.set_script(vec![0x40]);
        let mut full = PersistedTransactionState::new(&tx, 12);
        let initial =
            serialize_transaction_state_direct(&tx, 12, VMState::NONE.to_byte()).expect("initial");
        let patched_halt = patch_transaction_record_vm_state(&initial, VMState::HALT)
            .expect("recognized")
            .expect("changed");
        full.set_vm_state(VMState::HALT);
        let canonical_halt =
            serialize_transaction_record(&TransactionStateRecord::Full(full)).expect("halt");
        assert_eq!(patched_halt, canonical_halt);
        assert_eq!(
            patch_transaction_record_vm_state(&patched_halt, VMState::HALT),
            Some(None)
        );
        let stub =
            serialize_transaction_record(&TransactionStateRecord::ConflictStub { block_index: 12 })
                .expect("stub");
        assert_eq!(
            patch_transaction_record_vm_state(&stub, VMState::FAULT),
            None
        );
    }

    #[test]
    fn update_transaction_vm_state_static_patches_canonical_record_in_place() {
        let mut tx = neo_protocol::payloads::Transaction::new();
        tx.set_nonce(7);
        tx.set_script(vec![0x40]);
        let hash = tx.try_hash().expect("hash");
        let key = LedgerContract::transaction_storage_key_static(&hash);
        let initial = serialize_transaction_state_direct(&tx, 3, VMState::NONE.to_byte())
            .expect("initial record");
        let cache = PersistenceDataCache::new(false);
        cache.add(key.clone(), StorageItem::from_bytes(initial));

        let mut expected_halt = PersistedTransactionState::new(&tx, 3);
        expected_halt.set_vm_state(VMState::HALT);
        let canonical_halt =
            serialize_transaction_record(&TransactionStateRecord::Full(expected_halt))
                .expect("canonical halt");
        LedgerContract::update_transaction_vm_state_static(&cache, &hash, VMState::HALT)
            .expect("patch halt");
        assert_eq!(cache.get(&key).unwrap().to_value(), canonical_halt);

        // Re-applying the same state is a no-op that keeps the patched bytes.
        LedgerContract::update_transaction_vm_state_static(&cache, &hash, VMState::HALT)
            .expect("patch halt again");
        assert_eq!(cache.get(&key).unwrap().to_value(), canonical_halt);

        let mut expected_fault = PersistedTransactionState::new(&tx, 3);
        expected_fault.set_vm_state(VMState::FAULT);
        let canonical_fault =
            serialize_transaction_record(&TransactionStateRecord::Full(expected_fault))
                .expect("canonical fault");
        LedgerContract::update_transaction_vm_state_static(&cache, &hash, VMState::FAULT)
            .expect("patch fault");
        assert_eq!(cache.get(&key).unwrap().to_value(), canonical_fault);
    }
}
