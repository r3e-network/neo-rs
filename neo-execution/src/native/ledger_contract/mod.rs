//! Native ledger contract: manages blocks and transactions on-chain.
//!
//! Migrated from `neo-core/src/smart_contract/native/ledger_contract/mod.rs`.
//!
//! Import adaptation:
//! - `crate::smart_contract::native::NativeMethod` → `super::NativeMethod`
//! - `crate::{UInt160, UInt256}` → `neo_primitives::{UInt160, UInt256}`
//! - `crate::smart_contract::native::static_contract_hash!` → `super::static_contract_hash!`
//! - `crate::smart_contract::native::static_native_methods!` → `super::static_native_methods!`

use super::NativeMethod;
use neo_primitives::{UInt160, UInt256};

/// Prefix for block-hash-by-index storage
pub const PREFIX_BLOCK_HASH: u8 = 9;
/// Prefix for block storage (trimmed block payloads)
pub const PREFIX_BLOCK: u8 = 5;
/// Prefix for transaction state storage
pub const PREFIX_TRANSACTION: u8 = 11;
/// Prefix for current block pointer storage
pub const PREFIX_CURRENT_BLOCK: u8 = 12;
/// Prefix for last version-1 header carrying a verification script (`Neo v3.11.6`, PR #4874).
pub const PREFIX_LAST_HEADER_WITH_SCRIPT: u8 = 13;

pub(crate) mod keys;
mod metadata;
mod native_impl;
mod state;
mod storage;
pub use state::{LedgerTransactionStates, PersistedTransactionState};
pub use storage::{TransactionConfirmation, TransactionPresence};

/// LedgerContract native contract
#[derive(Debug)]
pub struct LedgerContract {
    id: i32,
    hash: UInt160,
    methods: &'static [NativeMethod],
}

impl LedgerContract {
    /// Native contract identifier for LedgerContract (-4).
    pub const ID: i32 = -4;

    /// Creates a new LedgerContract instance.
    ///
    /// Hash: `0xda65b600f7124ce6c79950c1772a36403104f2be`.
    pub fn new() -> Self {
        super::stateless_native_contract!(
            LedgerContract,
            "0xda65b600f7124ce6c79950c1772a36403104f2be"
        )
    }

    fn is_traceable_block(current_index: u32, target_index: u32, max_traceable: u32) -> bool {
        if target_index > current_index {
            return false;
        }
        let window_end = target_index.saturating_add(max_traceable);
        window_end > current_index
    }
}

/// Hash or index parameter for block queries
#[derive(Debug)]
pub enum HashOrIndex {
    /// Queries by block hash.
    Hash(UInt256),
    /// Queries by block index.
    Index(u32),
}

#[cfg(test)]
mod tests {
    use self::keys::{block_hash_storage_key, block_storage_key, transaction_storage_key};
    use super::*;
    use neo_primitives::UInt160;
    use neo_primitives::WitnessScope;
    use neo_protocol::payloads::Transaction;
    use neo_protocol::payloads::Witness;
    use neo_protocol::payloads::signer::Signer;
    use neo_protocol::payloads::{Block, Header};
    use neo_storage::persistence::PersistenceDataCache;
    use neo_vm::OpCode;
    use neo_vm::VmState as VMState;

    fn make_signed_transaction() -> Transaction {
        let mut tx = Transaction::new();
        tx.set_valid_until_block(10);
        tx.add_signer(Signer::new(
            UInt160::default(),
            WitnessScope::CALLED_BY_ENTRY,
        ));
        tx.add_witness(Witness::new());
        tx
    }

    fn make_unserializable_transaction() -> Transaction {
        let mut tx = make_signed_transaction();
        tx.set_script(vec![OpCode::NOP.byte(); u16::MAX as usize + 1]);
        tx
    }

    #[test]
    fn update_vm_state_overwrites_persisted_value() {
        let ledger = LedgerContract::new();
        let snapshot = PersistenceDataCache::new(false);

        let mut tx = make_signed_transaction();
        tx.set_script(vec![0xAA]);
        let state = PersistedTransactionState::new(&tx, 42);
        ledger
            .persist_transaction_state(&snapshot, &state)
            .expect("persist state");

        let hash = tx.hash();
        ledger
            .update_transaction_vm_state(&snapshot, &hash, VMState::HALT)
            .expect("update state");

        let stored = ledger
            .get_transaction_state(&snapshot, &hash)
            .expect("read state")
            .expect("state present");
        assert_eq!(stored.vm_state(), VMState::HALT);
        assert_eq!(stored.block_index(), 42);
    }

    #[test]
    fn batch_vm_state_update_applies_all_entries() {
        let ledger = LedgerContract::new();
        let snapshot = PersistenceDataCache::new(false);

        let mut tx1 = make_signed_transaction();
        tx1.set_nonce(100);
        tx1.set_script(vec![0x01]);
        let mut tx2 = make_signed_transaction();
        tx2.set_nonce(200);
        tx2.set_script(vec![0x02]);

        let state1 = PersistedTransactionState::new(&tx1, 1);
        let state2 = PersistedTransactionState::new(&tx2, 2);
        ledger
            .persist_transaction_state(&snapshot, &state1)
            .expect("state1");
        ledger
            .persist_transaction_state(&snapshot, &state2)
            .expect("state2");

        let updates = vec![(tx1.hash(), VMState::FAULT), (tx2.hash(), VMState::HALT)];
        ledger
            .update_transaction_vm_states(&snapshot, &updates)
            .expect("updates");

        let state1 = ledger
            .get_transaction_state(&snapshot, &updates[0].0)
            .unwrap()
            .unwrap();
        let state2 = ledger
            .get_transaction_state(&snapshot, &updates[1].0)
            .unwrap()
            .unwrap();

        assert_eq!(state1.vm_state(), VMState::FAULT);
        assert_eq!(state2.vm_state(), VMState::HALT);
    }

    #[test]
    fn ledger_transaction_states_mark_vm_state() {
        let mut tx = Transaction::new();
        tx.set_script(vec![0x10]);
        let hash = tx.hash();
        let mut states = LedgerTransactionStates::new(vec![PersistedTransactionState::new(&tx, 0)]);
        let updated = states.mark_vm_state(&hash, VMState::FAULT);
        assert!(updated);
        let updates = states.try_into_updates().expect("updates");
        assert_eq!(updates.len(), 1);
        assert_eq!(updates[0].1, VMState::FAULT);
    }

    #[test]
    fn persist_transaction_state_rejects_unserializable_hash_without_zero_key() {
        let ledger = LedgerContract::new();
        let snapshot = PersistenceDataCache::new(false);
        let tx = make_unserializable_transaction();
        let state = PersistedTransactionState::new(&tx, 42);

        assert!(ledger.persist_transaction_state(&snapshot, &state).is_err());

        let zero_key = transaction_storage_key(ledger.id, &UInt256::zero());
        assert!(snapshot.get(&zero_key).is_none());
        assert!(snapshot.tracked_items().is_empty());
    }

    #[test]
    fn store_block_state_rejects_unserializable_transaction_before_tracking_writes() {
        let ledger = LedgerContract::new();
        let snapshot = PersistenceDataCache::new(false);
        let tx = make_unserializable_transaction();
        let block = Block::from_parts(Header::default(), vec![tx.clone()]);
        let tx_states = vec![PersistedTransactionState::new(&tx, block.index())];

        assert!(
            ledger
                .store_block_state(&snapshot, &block, &tx_states)
                .is_err()
        );

        let block_hash = block.hash();
        assert!(
            snapshot
                .get(&block_hash_storage_key(ledger.id, block.index()))
                .is_none()
        );
        assert!(
            snapshot
                .get(&block_storage_key(ledger.id, &block_hash))
                .is_none()
        );
        assert!(
            snapshot
                .get(&transaction_storage_key(ledger.id, &UInt256::zero()))
                .is_none()
        );
        assert!(snapshot.tracked_items().is_empty());
    }

    #[test]
    fn ledger_transaction_states_try_into_updates_rejects_unserializable_hash() {
        let tx = make_unserializable_transaction();
        let states = LedgerTransactionStates::new(vec![PersistedTransactionState::new(&tx, 0)]);

        assert!(states.try_into_updates().is_err());
    }

    #[test]
    fn traceable_block_window_matches_protocol_boundaries() {
        assert!(LedgerContract::is_traceable_block(100, 100, 1));
        assert!(LedgerContract::is_traceable_block(100, 91, 10));
        assert!(!LedgerContract::is_traceable_block(100, 90, 10));
        assert!(!LedgerContract::is_traceable_block(100, 101, 10));
    }

    #[test]
    fn conflict_stub_requires_traceable_base_and_matching_signer() {
        let ledger = LedgerContract::new();
        let snapshot = PersistenceDataCache::new(false);
        let current_hash = UInt256::from_bytes(&[0xCC; 32]).unwrap();
        ledger
            .set_current_block_state(&snapshot, &current_hash, 100)
            .expect("current block");

        let conflict_hash = UInt256::from_bytes(&[0xAB; 32]).unwrap();
        let signer = UInt160::from_bytes(&[0x11; 20]).unwrap();
        let other_signer = UInt160::from_bytes(&[0x22; 20]).unwrap();
        ledger
            .persist_conflict_stub(&snapshot, &conflict_hash, 95, &[signer])
            .expect("persist conflict stub");

        assert!(
            !ledger
                .contains_transaction(&snapshot, &conflict_hash)
                .unwrap()
        );
        assert!(
            ledger
                .get_transaction_confirmation(&snapshot, &conflict_hash)
                .unwrap()
                .is_none()
        );

        assert!(
            ledger
                .contains_conflict_hash(&snapshot, &conflict_hash, &[signer], 10)
                .expect("matching signer")
        );
        assert!(
            !ledger
                .contains_conflict_hash(&snapshot, &conflict_hash, &[other_signer], 10)
                .expect("different signer")
        );
        assert!(
            !ledger
                .contains_conflict_hash(&snapshot, &conflict_hash, &[], 10)
                .expect("empty signers")
        );

        let stale_conflict = UInt256::from_bytes(&[0xCD; 32]).unwrap();
        ledger
            .persist_conflict_stub(&snapshot, &stale_conflict, 90, &[signer])
            .expect("persist stale conflict stub");
        assert!(
            !ledger
                .contains_conflict_hash(&snapshot, &stale_conflict, &[signer], 10)
                .expect("stale conflict")
        );

        let base_only_conflict = UInt256::from_bytes(&[0xEF; 32]).unwrap();
        ledger
            .persist_conflict_stub(&snapshot, &base_only_conflict, 95, &[])
            .expect("persist base-only conflict stub");
        assert!(
            !ledger
                .contains_conflict_hash(&snapshot, &base_only_conflict, &[signer], 10)
                .expect("base-only conflict")
        );
    }

    #[test]
    fn get_transaction_from_block_checks_traceability_before_tx_index_range() {
        use std::sync::Arc;
        let ledger = LedgerContract::new();
        let snapshot = Arc::new(PersistenceDataCache::new(false));
        let settings = neo_protocol::ProtocolSettings::default();
        let genesis = crate::genesis::create_genesis_block(&settings);
        let genesis_hash = genesis.hash();
        let trimmed =
            crate::native::trimmed_block::TrimmedBlock::create(genesis.header.clone(), Vec::new());
        snapshot.add(
            block_storage_key(ledger.id, &genesis_hash),
            neo_storage::StorageItem::from_bytes(
                neo_primitives::codec::SerializableExtensions::to_array(&trimmed).unwrap(),
            ),
        );
        snapshot.add(
            block_hash_storage_key(ledger.id, 0),
            neo_storage::StorageItem::from_bytes(genesis_hash.to_bytes()),
        );
        ledger
            .set_current_block_state(&snapshot, &genesis_hash, 0)
            .unwrap();

        let mut engine = crate::application_engine::ApplicationEngine::new(
            neo_primitives::TriggerType::Application,
            None,
            Arc::clone(&snapshot),
            Some(genesis),
            settings,
            400_000_000,
            None,
            crate::native::composition::default_native_services(),
        )
        .unwrap();

        // 1. Missing block hash with negative tx_index (-1) returns Ok(Null) (block check happens first).
        let missing = ledger
            .invoke_get_transaction_from_block(
                &mut engine,
                &[UInt256::zero().to_bytes(), (-1i32).to_le_bytes().to_vec()],
            )
            .expect("missing block returns Ok(Null) before tx_index bounds check");
        assert!(matches!(
            neo_vm::BinarySerializer::deserialize_stack_value(&missing).unwrap(),
            neo_vm::StackValue::Null
        ));

        // 2. Existing traceable block (height 0, 0 txs) with tx_index = -1 or 0 returns Err (FAULT).
        assert!(
            ledger
                .invoke_get_transaction_from_block(
                    &mut engine,
                    &[genesis_hash.to_bytes(), (-1i32).to_le_bytes().to_vec()],
                )
                .is_err(),
            "negative tx_index on existing traceable block must FAULT"
        );
        assert!(
            ledger
                .invoke_get_transaction_from_block(
                    &mut engine,
                    &[genesis_hash.to_bytes(), 0i32.to_le_bytes().to_vec()],
                )
                .is_err(),
            "out-of-range tx_index on existing traceable block must FAULT"
        );
    }

    #[test]
    fn on_persist_single_loop_preserves_later_tx_overwritten_by_earlier_conflict_stub() {
        use crate::native::NativeContract;
        use neo_protocol::payloads::{
            Block, Conflicts, Signer, Transaction, TransactionAttribute, Witness, WitnessScope,
        };
        use std::sync::Arc;

        let ledger = LedgerContract::new();
        let snapshot = Arc::new(PersistenceDataCache::new(false));
        let mut settings = neo_protocol::ProtocolSettings::default();
        settings.hardforks.clear();
        let genesis = crate::genesis::create_genesis_block(&settings);
        ledger
            .store_block_state(&snapshot, &genesis, &[])
            .expect("store genesis");
        ledger
            .set_current_block_state(&snapshot, &genesis.hash(), 0)
            .expect("set genesis current");

        let alice = UInt160::from_bytes(&[0x11; 20]).unwrap();
        let bob = UInt160::from_bytes(&[0x22; 20]).unwrap();

        let mut tx2 = Transaction::new();
        tx2.set_nonce(2);
        tx2.set_script(vec![0x40]);
        tx2.set_signers(vec![Signer::new(bob, WitnessScope::NONE)]);
        tx2.set_witnesses(vec![Witness::new()]);
        let tx2_hash = tx2.hash();

        let mut tx1 = Transaction::new();
        tx1.set_nonce(1);
        tx1.set_script(vec![0x40]);
        tx1.set_signers(vec![Signer::new(alice, WitnessScope::NONE)]);
        tx1.set_attributes(vec![TransactionAttribute::Conflicts(Conflicts::new(
            tx2_hash,
        ))]);
        tx1.set_witnesses(vec![Witness::new()]);
        let tx1_hash = tx1.hash();

        let mut block1 = Block::new();
        block1.header.set_index(1);
        block1.header.set_prev_hash(genesis.hash());
        block1.transactions = vec![tx1.clone(), tx2.clone()];
        let block1_hash = block1.hash();

        let mut on_persist_engine = crate::application_engine::ApplicationEngine::new(
            neo_primitives::TriggerType::OnPersist,
            None,
            Arc::clone(&snapshot),
            Some(block1.clone()),
            settings.clone(),
            400_000_000,
            None,
            crate::native::composition::default_native_services(),
        )
        .unwrap();

        ledger
            .on_persist(&mut on_persist_engine)
            .expect("on_persist");
        ledger
            .update_current_block_state(snapshot.as_ref(), &block1_hash, 1)
            .expect("update current block");

        // `tx1` wrote a conflict stub for `tx2`, then `tx2` overwrote it with `Full`.
        assert!(
            ledger
                .contains_transaction(snapshot.as_ref(), &tx1_hash)
                .unwrap()
        );
        assert!(
            ledger
                .contains_transaction(snapshot.as_ref(), &tx2_hash)
                .unwrap()
        );

        // Now reverse the order (`tx2` then `tx1`): `tx1` writes ConflictStub over `tx2`.
        // `get_transaction_from_block(block, 1)` still returns `tx1` because it uses `TrimmedBlock`
        // rather than trying to read all transactions in the block.
        let snapshot2 = Arc::new(PersistenceDataCache::new(false));
        ledger
            .store_block_state(&snapshot2, &genesis, &[])
            .expect("store genesis 2");
        ledger
            .set_current_block_state(&snapshot2, &genesis.hash(), 0)
            .expect("set genesis current 2");
        let mut block2 = Block::new();
        block2.header.set_index(1);
        block2.header.set_prev_hash(genesis.hash());
        block2.transactions = vec![tx2, tx1];
        let block2_hash = block2.hash();

        let mut on_persist_2 = crate::application_engine::ApplicationEngine::new(
            neo_primitives::TriggerType::OnPersist,
            None,
            Arc::clone(&snapshot2),
            Some(block2.clone()),
            settings.clone(),
            400_000_000,
            None,
            crate::native::composition::default_native_services(),
        )
        .unwrap();
        ledger.on_persist(&mut on_persist_2).expect("on_persist 2");
        ledger
            .update_current_block_state(snapshot2.as_ref(), &block2_hash, 1)
            .expect("update current block 2");

        let mut app_engine = crate::application_engine::ApplicationEngine::new(
            neo_primitives::TriggerType::Application,
            None,
            Arc::clone(&snapshot2),
            Some(block2),
            settings,
            400_000_000,
            None,
            crate::native::composition::default_native_services(),
        )
        .unwrap();
        let tx_at_1 = ledger
            .invoke_get_transaction_from_block(
                &mut app_engine,
                &[block2_hash.to_bytes(), 1i32.to_le_bytes().to_vec()],
            )
            .expect("get_transaction_from_block(1) must succeed even when tx 0 is ConflictStub");
        assert!(!matches!(
            neo_vm::BinarySerializer::deserialize_stack_value(&tx_at_1).unwrap(),
            neo_vm::StackValue::Null
        ));
    }

    #[test]
    fn current_index_is_zero_on_an_empty_store() {
        let ledger = LedgerContract::new();
        let snapshot = PersistenceDataCache::new(false);
        assert_eq!(ledger.current_index(&snapshot).expect("empty store"), 0);
    }

    #[test]
    fn current_index_fails_closed_when_genesis_exists_without_pointer() {
        let ledger = LedgerContract::new();
        let snapshot = PersistenceDataCache::new(false);
        snapshot.add(
            block_hash_storage_key(ledger.id, 0),
            neo_storage::StorageItem::from_bytes(UInt256::zero().to_bytes()),
        );
        let err = ledger
            .current_index(&snapshot)
            .expect_err("missing pointer after genesis must fail closed");
        assert!(
            err.to_string().contains("current-block pointer"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn current_hash_is_default_on_an_empty_store() {
        let ledger = LedgerContract::new();
        let snapshot = PersistenceDataCache::new(false);
        assert_eq!(
            ledger.current_hash(&snapshot).expect("empty store"),
            UInt256::default()
        );
    }

    #[test]
    fn current_hash_fails_closed_when_genesis_exists_without_pointer() {
        let ledger = LedgerContract::new();
        let snapshot = PersistenceDataCache::new(false);
        snapshot.add(
            block_hash_storage_key(ledger.id, 0),
            neo_storage::StorageItem::from_bytes(UInt256::zero().to_bytes()),
        );
        let err = ledger
            .current_hash(&snapshot)
            .expect_err("missing pointer after genesis must fail closed");
        assert!(
            err.to_string().contains("current-block pointer"),
            "unexpected error: {err}"
        );
    }
}
