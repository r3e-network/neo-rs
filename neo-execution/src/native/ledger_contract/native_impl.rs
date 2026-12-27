//! NativeContract trait implementation and method dispatch for LedgerContract.
//!
//! Migrated from `neo-core/src/smart_contract/native/ledger_contract/native_impl.rs`.
//!
//! Import adaptation:
//! - `crate::error::{CoreError, CoreResult}` → `crate::error::{CoreError, CoreResult}`
//! - `crate::hardfork::Hardfork` → `neo_protocol::Hardfork`
//! - `crate::neo_vm::StackItem` → `neo_vm::StackItem`
//! - `crate::network::p2p::payloads::transaction_attribute::TransactionAttribute` → `neo_protocol::payloads::transaction_attribute::TransactionAttribute`
//! - `crate::persistence::read_only_store::ReadOnlyStoreGeneric` → `neo_storage::persistence::read_only_store::ReadOnlyStoreGeneric`
//! - `crate::smart_contract::application_engine::ApplicationEngine` → `crate::application_engine::ApplicationEngine`
//! - `crate::smart_contract::binary_serializer::BinarySerializer` → `neo_vm::BinarySerializer`
//! - `crate::smart_contract::native::{NativeContract, NativeMethod}` → `super::{NativeContract, NativeMethod}`
//! - `crate::smart_contract::native::policy_contract::PolicyContract` → `crate::native::policy_contract::PolicyContract`
//! - `crate::smart_contract::{Interoperable, StorageItem, StorageKey}` → `neo_vm::Interoperable`, `neo_storage::{StorageItem, StorageKey}`
//! - `crate::{UInt160, UInt256}` → `neo_primitives::{UInt160, UInt256}`
//! - `crate::impl_default_via_new!` → `neo_storage::impl_default_via_new!`

use super::state::serialize_transaction_state_direct;
use super::{
    HashOrIndex, LedgerContract, LedgerTransactionStates, PersistedTransactionState,
    storage::max_traceable_blocks_from_snapshot,
};
use crate::application_engine::ApplicationEngine;
use crate::error::CoreResult;
use crate::error::{CoreError as Error, CoreResult as Result};
use crate::impl_native_contract;
use crate::native::NativeContract;
use crate::native::policy_contract::PolicyContract;
use crate::protocol_projection::{signer_to_stack_item, transaction_to_stack_item};
use neo_primitives::{UInt160, UInt256};
use neo_protocol::Hardfork;
use neo_protocol::payloads::transaction_attribute::TransactionAttribute;
use neo_storage::persistence::read_only_store::ReadOnlyStoreGeneric;
use neo_storage::{StorageItem, StorageKey};
use neo_vm::BinarySerializer;
use neo_vm::ExecutionEngineLimits;
use neo_vm::Interoperable;
use neo_vm::StackItem;
use neo_vm::VmState;
use num_bigint::BigInt;
use num_traits::ToPrimitive;

impl NativeContract for LedgerContract {
    impl_native_contract!(hash, "LedgerContract", methods);

    fn id(&self) -> i32 {
        self.id
    }

    fn try_invoke_stack_items(
        &self,
        engine: &mut ApplicationEngine,
        method: &str,
        args: &[StackItem],
        _huyao_enabled: bool,
    ) -> Option<CoreResult<StackItem>> {
        match method {
            "currentIndex" if args.is_empty() => {
                let snapshot = engine.snapshot_cache();
                Some(
                    self.current_index(snapshot.as_ref())
                        .map(|idx| StackItem::from_i64(i64::from(idx))),
                )
            }
            "currentHash" if args.is_empty() => {
                let snapshot = engine.snapshot_cache();
                Some(
                    self.current_hash(snapshot.as_ref())
                        .map(|hash| StackItem::from_byte_string(hash.as_byte_slice().as_slice())),
                )
            }
            "getBlock" if args.len() == 1 => {
                let target = match &args[0] {
                    StackItem::Integer(v) => {
                        HashOrIndex::Index(v.to_i64().and_then(|n| u32::try_from(n).ok())?)
                    }
                    StackItem::ByteString(bytes) if bytes.len() == neo_primitives::UINT256_SIZE => {
                        HashOrIndex::Hash(UInt256::from_bytes(bytes).ok()?)
                    }
                    _ => return None,
                };
                Some((|| {
                    let (snapshot, current_index, max_traceable_blocks) =
                        self.ledger_read_context(engine)?;
                    let snapshot = snapshot.as_ref();
                    let maybe_trimmed = match &target {
                        HashOrIndex::Hash(hash) => self.get_trimmed_block(snapshot, hash)?,
                        HashOrIndex::Index(index) => {
                            if let Some(hash) = self.load_block_hash(snapshot, *index)? {
                                self.get_trimmed_block(snapshot, &hash)?
                            } else {
                                None
                            }
                        }
                    };
                    match maybe_trimmed {
                        Some(trimmed)
                            if Self::is_traceable_block(
                                current_index,
                                trimmed.index(),
                                max_traceable_blocks,
                            ) =>
                        {
                            trimmed
                                .to_stack_item()
                                .map_err(|e| Error::native_contract(e.to_string()))
                        }
                        _ => Ok(StackItem::null()),
                    }
                })())
            }
            "getTransaction" if args.len() == 1 => {
                let StackItem::ByteString(bytes) = &args[0] else {
                    return None;
                };
                if bytes.len() != neo_primitives::UINT256_SIZE {
                    return None;
                }
                let hash = UInt256::from_bytes(bytes).ok()?;
                Some((|| {
                    let (snapshot, current_index, max_traceable_blocks) =
                        self.ledger_read_context(engine)?;
                    if let Some(state) = self.get_transaction_state_if_traceable(
                        snapshot.as_ref(),
                        &hash,
                        current_index,
                        max_traceable_blocks,
                    )? {
                        transaction_to_stack_item(state.transaction())
                            .map_err(|e| Error::native_contract(e.to_string()))
                    } else {
                        Ok(StackItem::null())
                    }
                })())
            }
            "getTransactionFromBlock" if args.len() == 2 => {
                let target = match &args[0] {
                    StackItem::Integer(v) => {
                        HashOrIndex::Index(v.to_i64().and_then(|n| u32::try_from(n).ok())?)
                    }
                    StackItem::ByteString(bytes) if bytes.len() == neo_primitives::UINT256_SIZE => {
                        HashOrIndex::Hash(UInt256::from_bytes(bytes).ok()?)
                    }
                    _ => return None,
                };
                let StackItem::Integer(tx_idx_val) = &args[1] else {
                    return None;
                };
                let tx_index = tx_idx_val.to_i64().and_then(|n| i32::try_from(n).ok())?;
                Some((|| {
                    let (snapshot, current_index, max_traceable_blocks) =
                        self.ledger_read_context(engine)?;
                    let snapshot = snapshot.as_ref();
                    let block_hash = match target {
                        HashOrIndex::Hash(hash) => Some(hash),
                        HashOrIndex::Index(index) => self.load_block_hash(snapshot, index)?,
                    };
                    if let Some(block_hash) = block_hash
                        && let Some(tx) = self.get_transaction_from_block(
                            snapshot,
                            &block_hash,
                            tx_index,
                            current_index,
                            max_traceable_blocks,
                        )?
                    {
                        transaction_to_stack_item(tx.transaction())
                            .map_err(|e| Error::native_contract(e.to_string()))
                    } else {
                        Ok(StackItem::null())
                    }
                })())
            }
            "getTransactionHeight" if args.len() == 1 => {
                let StackItem::ByteString(bytes) = &args[0] else {
                    return None;
                };
                if bytes.len() != neo_primitives::UINT256_SIZE {
                    return None;
                }
                let hash = UInt256::from_bytes(bytes).ok()?;
                Some((|| {
                    let (snapshot, current_index, max_traceable_blocks) =
                        self.ledger_read_context(engine)?;
                    if let Some(state) = self.get_transaction_state_if_traceable(
                        snapshot.as_ref(),
                        &hash,
                        current_index,
                        max_traceable_blocks,
                    )? {
                        Ok(StackItem::from_i64(i64::from(state.block_index())))
                    } else {
                        Ok(StackItem::from_i64(-1))
                    }
                })())
            }
            "getTransactionSigners" if args.len() == 1 => {
                let StackItem::ByteString(bytes) = &args[0] else {
                    return None;
                };
                if bytes.len() != neo_primitives::UINT256_SIZE {
                    return None;
                }
                let hash = UInt256::from_bytes(bytes).ok()?;
                Some((|| {
                    let (snapshot, current_index, max_traceable_blocks) =
                        self.ledger_read_context(engine)?;
                    if let Some(state) = self.get_transaction_state_if_traceable(
                        snapshot.as_ref(),
                        &hash,
                        current_index,
                        max_traceable_blocks,
                    )? {
                        let items = state
                            .transaction()
                            .signers()
                            .iter()
                            .map(signer_to_stack_item)
                            .collect::<std::result::Result<Vec<_>, _>>()
                            .map_err(|e| Error::native_contract(e.to_string()))?;
                        Ok(StackItem::from_array(items))
                    } else {
                        Ok(StackItem::null())
                    }
                })())
            }
            "getTransactionVMState" if args.len() == 1 => {
                let StackItem::ByteString(bytes) = &args[0] else {
                    return None;
                };
                if bytes.len() != neo_primitives::UINT256_SIZE {
                    return None;
                }
                let hash = UInt256::from_bytes(bytes).ok()?;
                Some((|| {
                    let (snapshot, current_index, max_traceable_blocks) =
                        self.ledger_read_context(engine)?;
                    if let Some(state) = self.get_transaction_state_if_traceable(
                        snapshot.as_ref(),
                        &hash,
                        current_index,
                        max_traceable_blocks,
                    )? {
                        Ok(StackItem::from_i64(i64::from(state.vm_state_raw())))
                    } else {
                        Ok(StackItem::from_i64(0))
                    }
                })())
            }
            _ => None,
        }
    }

    fn initialize(&self, _engine: &mut ApplicationEngine) -> CoreResult<()> {
        Ok(())
    }

    fn on_persist(&self, engine: &mut ApplicationEngine) -> CoreResult<()> {
        let snapshot = engine.snapshot_cache();
        let block = engine
            .persisting_block_arc()
            .ok_or_else(|| Error::native_contract("No current block available for persistence"))?;
        let tx_count = block.transactions.len();
        let mut tx_hashes = Vec::with_capacity(tx_count);
        for tx in &block.transactions {
            tx_hashes.push(
                tx.try_hash()
                    .map_err(|e| Error::serialization(e.to_string()))?,
            );
        }
        // Match C# LedgerContract.OnPersistAsync single-loop order: for each
        // transaction, persist its full TransactionState before writing its
        // Conflicts stubs so a later transaction in the same block overwrites
        // an earlier Conflicts stub targeting it. When no transaction declares a
        // `Conflicts` attribute, keys are distinct and the header entries and all
        // transaction records stage together in one batch under a single lock.
        let has_any_conflicts = block.transactions.iter().any(|tx| {
            tx.attributes()
                .iter()
                .any(|attr| matches!(attr, TransactionAttribute::Conflicts(_)))
        });
        let initial_state = VmState::NONE.to_byte();
        let block_index = block.index();
        if !has_any_conflicts {
            let header_entries =
                self.encode_payload_block_headers_and_trimmed(&block.header, &tx_hashes)?;
            let mut batch = Vec::with_capacity(2 + tx_count);
            batch.extend(header_entries);
            for (tx, tx_hash) in block.transactions.iter().zip(tx_hashes.iter()) {
                let tx_bytes = serialize_transaction_state_direct(tx, block_index, initial_state)?;
                batch.push((
                    self.transaction_storage_key(tx_hash),
                    StorageItem::from_bytes(tx_bytes),
                ));
            }
            snapshot.try_update_batch_uncached(batch).map_err(|err| {
                Error::native_contract(format!("failed to stage block state: {err}"))
            })?;
        } else {
            self.store_payload_block_headers_and_trimmed(
                snapshot.as_ref(),
                &block.header,
                &tx_hashes,
            )?;
            for (tx, tx_hash) in block.transactions.iter().zip(tx_hashes.iter()) {
                let tx_bytes = serialize_transaction_state_direct(tx, block_index, initial_state)?;
                let tx_key = self.transaction_storage_key(tx_hash);
                snapshot.update(tx_key, StorageItem::from_bytes(tx_bytes));

                let conflicts: Vec<UInt256> = tx
                    .attributes()
                    .iter()
                    .filter_map(|attr| match attr {
                        TransactionAttribute::Conflicts(conflict) => Some(conflict.hash),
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
                        snapshot.as_ref(),
                        &conflict_hash,
                        block_index,
                        &signer_accounts,
                    )?;
                }
            }
        }
        // Neo v3.11.6 (`LedgerContract.OnPersistAsync`, PR #4874):
        // Keep the last v1 header with a non-empty verification script for subsequent
        // scriptless v1 headers.
        if block.header.version() == 1 && !block.header.witness.verification_script().is_empty() {
            let block_hash = block
                .try_hash()
                .map_err(|e| Error::serialization(e.to_string()))?;
            let key = super::keys::last_header_with_script_storage_key(self.id);
            snapshot.update(key, StorageItem::from_bytes(block_hash.as_bytes().to_vec()));
        }
        engine.set_state(LedgerTransactionStates::from_hashes(tx_hashes));

        Ok(())
    }

    fn post_persist(&self, engine: &mut ApplicationEngine) -> CoreResult<()> {
        let snapshot = engine.snapshot_cache();
        let block = engine
            .persisting_block()
            .ok_or_else(|| Error::native_contract("No current block available for persistence"))?;
        let hash = block.hash();
        let index = block.index();
        self.update_current_block_state(snapshot.as_ref(), &hash, index)?;

        // The fallback write uses the same Settings gate as Blockchain.Persist.
        if let Some(state_cache) = engine.take_state::<LedgerTransactionStates>()
            && engine
                .protocol_settings()
                .is_hardfork_enabled(neo_protocol::Hardfork::HfHuyao, index)
        {
            let updates = state_cache.try_into_unpersisted_updates()?;
            if !updates.is_empty() {
                self.update_transaction_vm_states(snapshot.as_ref(), &updates)?;
            }
        }

        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use neo_primitives::TriggerType;
    use neo_protocol::ProtocolSettings;
    use neo_storage::persistence::PersistenceDataCache;
    use std::sync::Arc;

    fn application_engine(snapshot: Arc<PersistenceDataCache>) -> ApplicationEngine {
        ApplicationEngine::new(
            TriggerType::Application,
            None,
            snapshot,
            None,
            ProtocolSettings::default(),
            400_000_000,
            None,
            crate::native::composition::default_native_services(),
        )
        .expect("application engine")
    }

    #[test]
    fn dispatch_method_covers_declared_metadata_names() {
        let ledger = LedgerContract::new();
        let mut engine = application_engine(Arc::new(PersistenceDataCache::new(false)));
        let mut names = std::collections::BTreeSet::new();

        for method in ledger.methods() {
            if !names.insert(method.name.clone()) {
                continue;
            }

            if let Err(err) = ledger.dispatch_method(&mut engine, &method.name, &[]) {
                let message = err.to_string();
                assert!(
                    !message.contains("Method ") || !message.contains(" not found"),
                    "declared method {} did not dispatch: {err}",
                    method.name
                );
            }
        }

        let err = ledger
            .dispatch_method(&mut engine, "__missing__", &[])
            .expect_err("unknown method");
        assert!(
            err.to_string().contains("Method __missing__ not found"),
            "unexpected error: {err}"
        );
    }
}

neo_storage::impl_default_via_new!(LedgerContract);

impl LedgerContract {
    pub(super) fn invoke_current_hash(
        &self,
        engine: &mut ApplicationEngine,
        args: &[Vec<u8>],
    ) -> Result<Vec<u8>> {
        Self::require_no_args("currentHash", args)?;
        let snapshot = engine.snapshot_cache();
        let hash = self.current_hash(snapshot.as_ref())?;
        Ok(hash.to_bytes())
    }

    pub(super) fn invoke_current_index(
        &self,
        engine: &mut ApplicationEngine,
        args: &[Vec<u8>],
    ) -> Result<Vec<u8>> {
        Self::require_no_args("currentIndex", args)?;
        let snapshot = engine.snapshot_cache();
        let index = self.current_index(snapshot.as_ref())?;
        Ok(crate::native::helpers::encode_u64_signed_le(u64::from(
            index,
        )))
    }

    pub(super) fn invoke_get_block(
        &self,
        engine: &mut ApplicationEngine,
        args: &[Vec<u8>],
    ) -> Result<Vec<u8>> {
        Self::require_arg_count("getBlock", args, 1)?;
        let (snapshot, current_index, max_traceable_blocks) = self.ledger_read_context(engine)?;
        let snapshot = snapshot.as_ref();
        let target = self.parse_index_or_hash(&args[0], "indexOrHash")?;

        let maybe_trimmed = match &target {
            HashOrIndex::Hash(hash) => self.get_trimmed_block(snapshot, hash)?,
            HashOrIndex::Index(index) => {
                if let Some(hash) = self.load_block_hash(snapshot, *index)? {
                    self.get_trimmed_block(snapshot, &hash)?
                } else {
                    None
                }
            }
        };

        let item = match maybe_trimmed {
            Some(trimmed)
                if Self::is_traceable_block(
                    current_index,
                    trimmed.index(),
                    max_traceable_blocks,
                ) =>
            {
                trimmed.to_stack_item()?
            }
            _ => StackItem::null(),
        };
        Self::serialize_stack_item(item)
    }

    pub(super) fn invoke_get_transaction(
        &self,
        engine: &mut ApplicationEngine,
        args: &[Vec<u8>],
    ) -> Result<Vec<u8>> {
        Self::require_arg_count("getTransaction", args, 1)?;
        let (snapshot, current_index, max_traceable_blocks) = self.ledger_read_context(engine)?;
        let hash = Self::parse_transaction_hash(&args[0])?;
        let item = if let Some(state) = self.get_transaction_state_if_traceable(
            snapshot.as_ref(),
            &hash,
            current_index,
            max_traceable_blocks,
        )? {
            transaction_to_stack_item(state.transaction())?
        } else {
            StackItem::null()
        };
        Self::serialize_stack_item(item)
    }

    pub(super) fn invoke_get_transaction_from_block(
        &self,
        engine: &mut ApplicationEngine,
        args: &[Vec<u8>],
    ) -> Result<Vec<u8>> {
        Self::require_arg_count("getTransactionFromBlock", args, 2)?;
        let (snapshot, current_index, max_traceable_blocks) = self.ledger_read_context(engine)?;
        let snapshot = snapshot.as_ref();
        let target = self.parse_index_or_hash(&args[0], "blockIndexOrHash")?;
        let tx_index = BigInt::from_signed_bytes_le(&args[1])
            .to_i32()
            .ok_or_else(|| Error::invalid_argument("Invalid transaction index".to_string()))?;

        let block_hash = match target {
            HashOrIndex::Hash(hash) => Some(hash),
            HashOrIndex::Index(index) => self.load_block_hash(snapshot, index)?,
        };

        let item = if let Some(block_hash) = block_hash {
            if let Some(tx) = self.get_transaction_from_block(
                snapshot,
                &block_hash,
                tx_index,
                current_index,
                max_traceable_blocks,
            )? {
                transaction_to_stack_item(tx.transaction())?
            } else {
                StackItem::null()
            }
        } else {
            StackItem::null()
        };

        Self::serialize_stack_item(item)
    }

    pub(super) fn invoke_get_transaction_height(
        &self,
        engine: &mut ApplicationEngine,
        args: &[Vec<u8>],
    ) -> Result<Vec<u8>> {
        Self::require_arg_count("getTransactionHeight", args, 1)?;
        let (snapshot, current_index, max_traceable_blocks) = self.ledger_read_context(engine)?;
        let hash = Self::parse_transaction_hash(&args[0])?;
        let bytes = if let Some(state) = self.get_transaction_state_if_traceable(
            snapshot.as_ref(),
            &hash,
            current_index,
            max_traceable_blocks,
        )? {
            crate::native::helpers::encode_u64_signed_le(u64::from(state.block_index()))
        } else {
            vec![0xFF]
        };
        Ok(bytes)
    }

    pub(super) fn invoke_get_transaction_signers(
        &self,
        engine: &mut ApplicationEngine,
        args: &[Vec<u8>],
    ) -> Result<Vec<u8>> {
        Self::require_arg_count("getTransactionSigners", args, 1)?;
        let (snapshot, current_index, max_traceable_blocks) = self.ledger_read_context(engine)?;
        let hash = Self::parse_transaction_hash(&args[0])?;
        let item = if let Some(state) = self.get_transaction_state_if_traceable(
            snapshot.as_ref(),
            &hash,
            current_index,
            max_traceable_blocks,
        )? {
            let items = state
                .transaction()
                .signers()
                .iter()
                .map(signer_to_stack_item)
                .collect::<std::result::Result<Vec<_>, _>>()?;
            StackItem::from_array(items)
        } else {
            StackItem::null()
        };
        Self::serialize_stack_item(item)
    }

    pub(super) fn invoke_get_transaction_vm_state(
        &self,
        engine: &mut ApplicationEngine,
        args: &[Vec<u8>],
    ) -> Result<Vec<u8>> {
        Self::require_arg_count("getTransactionVMState", args, 1)?;
        let (snapshot, current_index, max_traceable_blocks) = self.ledger_read_context(engine)?;
        let hash = Self::parse_transaction_hash(&args[0])?;
        if let Some(state) = self.get_transaction_state_if_traceable(
            snapshot.as_ref(),
            &hash,
            current_index,
            max_traceable_blocks,
        )? {
            Ok(vec![state.vm_state_raw()])
        } else {
            Ok(vec![0])
        }
    }

    fn ledger_read_context(
        &self,
        engine: &ApplicationEngine,
    ) -> Result<(
        std::sync::Arc<neo_storage::persistence::PersistenceDataCache>,
        u32,
        u32,
    )> {
        let snapshot = engine.snapshot_cache();
        let current_index = self.current_index(snapshot.as_ref())?;
        let max_traceable_blocks = self.resolve_max_traceable_blocks(engine, snapshot.as_ref());
        Ok((snapshot, current_index, max_traceable_blocks))
    }

    fn require_no_args(method: &str, args: &[Vec<u8>]) -> Result<()> {
        if args.is_empty() {
            return Ok(());
        }
        Err(Error::invalid_argument(format!(
            "{method} requires no arguments"
        )))
    }

    fn require_arg_count(method: &str, args: &[Vec<u8>], expected: usize) -> Result<()> {
        if args.len() == expected {
            return Ok(());
        }
        let suffix = if expected == 1 {
            "argument"
        } else {
            "arguments"
        };
        Err(Error::invalid_argument(format!(
            "{method} requires {expected} {suffix}"
        )))
    }

    fn parse_transaction_hash(data: &[u8]) -> Result<UInt256> {
        UInt256::from_bytes(data)
            .map_err(|e| Error::invalid_argument(format!("Invalid transaction hash: {e}")))
    }

    fn parse_index_or_hash(&self, data: &[u8], name: &str) -> Result<HashOrIndex> {
        // C# checks the StackItem type: Integer => block index, ByteString with len==32 => hash.
        // By the time args reach invoke methods they are already serialized to raw bytes
        // (type tag stripped), so we discriminate by byte length instead:
        //   - exactly 32 bytes → UInt256 block hash (a ByteString of length 32 in C#)
        //   - fewer than 32 bytes → BigInt LE block index (an Integer in C#)
        //   - more than 32 bytes → invalid (would fault in C# as well)
        // This is equivalent for all well-formed inputs because a u32 block index
        // encodes to at most 4 bytes and a UInt256 hash is always exactly 32 bytes.
        match data.len().cmp(&32) {
            std::cmp::Ordering::Equal => {
                let hash = UInt256::from_bytes(data)
                    .map_err(|e| Error::invalid_argument(format!("Invalid {name}: {e}")))?;
                Ok(HashOrIndex::Hash(hash))
            }
            std::cmp::Ordering::Less => {
                let index = BigInt::from_signed_bytes_le(data)
                    .to_u32()
                    .ok_or_else(|| Error::invalid_argument(format!("Invalid {name} value")))?;
                Ok(HashOrIndex::Index(index))
            }
            std::cmp::Ordering::Greater => Err(Error::invalid_argument(format!(
                "Invalid {name} length: {}",
                data.len()
            ))),
        }
    }

    fn serialize_stack_item(item: StackItem) -> Result<Vec<u8>> {
        BinarySerializer::serialize(&item, &ExecutionEngineLimits::default())
            .map_err(|e| Error::serialization(format!("Failed to serialize ledger result: {e}")))
    }

    fn resolve_max_traceable_blocks<S>(&self, engine: &ApplicationEngine, snapshot: &S) -> u32
    where
        S: ReadOnlyStoreGeneric<StorageKey, StorageItem>,
    {
        let settings = engine.protocol_settings();
        let mut value = if engine.is_hardfork_enabled(Hardfork::HfEchidna) {
            max_traceable_blocks_from_snapshot(snapshot, settings.max_traceable_blocks)
        } else {
            settings.max_traceable_blocks
        };

        if value == 0 {
            value = settings.max_traceable_blocks;
        }

        value = value.min(PolicyContract::MAX_MAX_TRACEABLE_BLOCKS);
        value.max(1)
    }

    fn get_transaction_state_if_traceable<S>(
        &self,
        snapshot: &S,
        hash: &UInt256,
        current_index: u32,
        max_traceable: u32,
    ) -> Result<Option<PersistedTransactionState>>
    where
        S: ReadOnlyStoreGeneric<StorageKey, StorageItem>,
    {
        if let Some(state) = self.try_read_transaction_state(snapshot, hash)?
            && Self::is_traceable_block(current_index, state.block_index(), max_traceable)
        {
            return Ok(Some(state));
        }
        Ok(None)
    }

    fn get_transaction_from_block<S>(
        &self,
        snapshot: &S,
        block_hash: &UInt256,
        tx_index: i32,
        current_index: u32,
        max_traceable: u32,
    ) -> Result<Option<PersistedTransactionState>>
    where
        S: ReadOnlyStoreGeneric<StorageKey, StorageItem>,
    {
        if let Some(trimmed) = self.get_trimmed_block(snapshot, block_hash)? {
            if !Self::is_traceable_block(current_index, trimmed.header.index(), max_traceable) {
                return Ok(None);
            }

            if tx_index < 0 || (tx_index as usize) >= trimmed.hashes.len() {
                // C# throws ArgumentOutOfRangeException after block lookup + traceability check.
                return Err(Error::invalid_argument(
                    "Transaction index out of range".to_string(),
                ));
            }

            let tx_hash = trimmed.hashes[tx_index as usize];
            return self.get_transaction_state_if_traceable(
                snapshot,
                &tx_hash,
                current_index,
                max_traceable,
            );
        }
        Ok(None)
    }
}
