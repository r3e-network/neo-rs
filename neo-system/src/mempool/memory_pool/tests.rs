#![allow(dead_code, unused_imports)]

use super::*;
use neo_execution::AccountState;
use neo_execution::fungible_token::PREFIX_ACCOUNT;
use neo_execution::gas_token::GasToken;
use neo_execution::ledger::validation::TransactionVerificationContext;
use neo_execution::native_contract::NativeContract;
use neo_primitives::{TransactionRemovalReason, UInt160, UInt256, VerifyResult, WitnessScope};
use neo_protocol::get_sign_data_vec;
use neo_protocol::payloads::block::Block;
use neo_protocol::payloads::conflicts::Conflicts;
use neo_protocol::payloads::signer::Signer;
use neo_protocol::payloads::transaction::Transaction;
use neo_protocol::payloads::transaction_attribute::TransactionAttribute;
use neo_protocol::payloads::witness::Witness;
use neo_protocol::protocol_settings::ProtocolSettings;
use neo_storage::persistence::PersistenceDataCache;
use neo_storage::{StorageItem, StorageKey};
use neo_vm::BinarySerializer;
use neo_vm::ExecutionEngineLimits;
use neo_vm::OpCode;
use neo_wallets::KeyPair;
use num_bigint::BigInt;
use std::collections::HashSet;
use std::sync::Arc;
use std::sync::Mutex as StdMutex;
use std::sync::atomic::{AtomicBool, Ordering as AtomicOrdering};

mod part_1;
mod part_2;
mod part_3;

pub(super) fn test_balance_pool(settings: &ProtocolSettings) -> MemoryPool {
    let mut pool = MemoryPool::new(settings);
    pool.verification_context =
        TransactionVerificationContext::with_balance_provider(|_, _| BigInt::from(50_0000_0000i64));
    pool
}

#[test]
fn ai_fee_floor_bps_defaults_and_clamps_to_constitutional_range() {
    let settings = ProtocolSettings::default();
    let mut pool = MemoryPool::new(&settings);
    assert_eq!(pool.ai_fee_floor_bps(), 10_000);
    assert_eq!(pool.set_ai_fee_floor_bps(1), 10_000);
    assert_eq!(pool.set_ai_fee_floor_bps(25_000), 25_000);
    assert_eq!(pool.ai_fee_floor_bps(), 25_000);
    assert_eq!(pool.set_ai_fee_floor_bps(999_999), 50_000);
    assert_eq!(pool.ai_fee_floor_bps(), 50_000);
    assert_eq!(pool.set_ai_fee_floor_bps(10_000), 10_000);
}

pub(super) fn set_gas_balance(snapshot: &PersistenceDataCache, account: UInt160, amount: i64) {
    let key = StorageKey::create_with_uint160(GasToken::new().id(), PREFIX_ACCOUNT, &account);
    let state = AccountState::with_balance(BigInt::from(amount));
    let bytes = BinarySerializer::serialize_stack_value(
        &state.to_stack_value(),
        &ExecutionEngineLimits::default(),
    )
    .expect("serialize account state");
    snapshot.update(key, StorageItem::from_bytes(bytes));
}

pub(super) fn build_signed_transaction(
    settings: &ProtocolSettings,
    private_key: [u8; 32],
    network_fee: i64,
    system_fee: i64,
    attributes: Vec<TransactionAttribute>,
) -> Transaction {
    build_signed_transaction_with_valid_until(
        settings,
        private_key,
        network_fee,
        system_fee,
        attributes,
        1,
    )
}

pub(super) fn build_signed_transaction_with_valid_until(
    settings: &ProtocolSettings,
    private_key: [u8; 32],
    network_fee: i64,
    system_fee: i64,
    attributes: Vec<TransactionAttribute>,
    valid_until_block: u32,
) -> Transaction {
    let keypair = KeyPair::from_private_key(&private_key).expect("keypair");
    let mut tx = Transaction::new();
    tx.set_network_fee(network_fee);
    tx.set_system_fee(system_fee);
    tx.set_valid_until_block(valid_until_block);
    tx.set_script(vec![OpCode::PUSH1.byte()]);
    tx.set_signers(vec![Signer::new(
        keypair.get_script_hash(),
        WitnessScope::GLOBAL,
    )]);
    tx.set_attributes(attributes);

    let sign_data = get_sign_data_vec(&tx, settings.network).expect("sign data");
    let signature = keypair.sign(&sign_data).expect("sign");
    let mut invocation = Vec::with_capacity(signature.len() + 2);
    invocation.push(OpCode::PUSHDATA1.byte());
    invocation.push(signature.len() as u8);
    invocation.extend_from_slice(&signature);
    let verification_script = keypair.get_verification_script();
    tx.set_witnesses(vec![Witness::new_with_scripts(
        invocation,
        verification_script,
    )]);
    tx
}

pub(super) fn signed_tx(
    settings: &ProtocolSettings,
    key_byte: u8,
    network_fee: i64,
) -> Transaction {
    build_signed_transaction(settings, [key_byte; 32], network_fee, 0, Vec::new())
}

pub(super) fn conflict_attribute(tx: &Transaction) -> TransactionAttribute {
    TransactionAttribute::Conflicts(Conflicts::new(tx.hash()))
}

pub(super) fn assert_add_result(
    pool: &mut MemoryPool,
    tx: Transaction,
    snapshot: &PersistenceDataCache,
    settings: &ProtocolSettings,
    expected: VerifyResult,
) {
    assert_eq!(pool.try_add(tx, snapshot, settings), expected);
}

pub(super) fn add_succeed(
    pool: &mut MemoryPool,
    tx: Transaction,
    snapshot: &PersistenceDataCache,
    settings: &ProtocolSettings,
) {
    assert_add_result(pool, tx, snapshot, settings, VerifyResult::Succeed);
}

#[cfg(feature = "quarantine")]
pub(super) fn quarantine_metadata(hash: UInt256, now: u64) -> QuarantineMetadata {
    QuarantineMetadata {
        transaction_hash: hash,
        evidence_refs: vec!["fixed-probe-rule-1".to_string()],
        context: "trusted double replay finding".to_string(),
        created_at_unix_ms: now,
        expires_at_unix_ms: now + super::quarantine::QUARANTINE_TTL_MS,
        rule_version: "restricted-probe-result-v1".to_string(),
        episode: 0,
        cumulative_active_ms: 0,
    }
}

#[cfg(feature = "quarantine")]
pub(super) fn enable_quarantine(pool: &mut MemoryPool, max_entries: usize, scan_budget: usize) {
    pool.configure_quarantine(
        QuarantineConfig {
            automatic_enabled: true,
            max_entries,
            max_ttl_ms: super::quarantine::QUARANTINE_TTL_MS,
            selection_scan_budget: scan_budget,
        },
        1_000,
    )
    .expect("enable quarantine");
}

pub(super) fn quarantine_tx(
    settings: &ProtocolSettings,
    key: u16,
    network_fee: i64,
) -> Transaction {
    let mut private_key = [0u8; 32];
    private_key[..2].copy_from_slice(&key.to_le_bytes());
    build_signed_transaction(settings, private_key, network_fee, 0, Vec::new())
}

#[cfg(feature = "quarantine")]
pub(super) fn add_quarantine_support(
    pool: &mut MemoryPool,
    snapshot: &PersistenceDataCache,
    settings: &ProtocolSettings,
    key: u16,
) {
    let tx = quarantine_tx(settings, key, 1_0000_0000);
    add_succeed(pool, tx, snapshot, settings);
}

#[test]
fn verified_revision_bumps_on_insert_remove_and_drain() {
    use super::index::PoolIndex;
    use crate::mempool::pool_item::PoolItem;

    let settings = ProtocolSettings::testnet();
    let tx1 = quarantine_tx(&settings, 1, 1_0000_0000);
    let tx2 = quarantine_tx(&settings, 2, 2_0000_0000);
    let h1 = tx1.hash();
    let h2 = tx2.hash();

    let mut index = PoolIndex::with_capacity(4);
    assert_eq!(index.revision(), 0);
    assert!(index.insert(h1, PoolItem::new(tx1)));
    let r1 = index.revision();
    assert!(r1 > 0);
    assert!(index.insert(h2, PoolItem::new(tx2)));
    assert!(index.revision() > r1);
    let r2 = index.revision();
    assert!(index.remove(&h1).is_some());
    assert!(index.revision() > r2);
    let r3 = index.revision();
    let drained = index.drain_by_priority();
    assert_eq!(drained.len(), 1);
    assert!(index.revision() > r3);
    let r4 = index.revision();
    assert!(index.drain_by_priority().is_empty());
    assert_eq!(index.revision(), r4);
}

#[test]
fn resolve_time_per_block_uses_settings_on_empty_store() {
    let settings = ProtocolSettings::default();
    let snapshot = PersistenceDataCache::new(false);
    assert_eq!(
        super::resolve_time_per_block(&snapshot, &settings),
        Some(settings.time_per_block())
    );
}

#[test]
fn resolve_time_per_block_fails_closed_when_genesis_exists_without_pointer() {
    let settings = ProtocolSettings::default();
    let snapshot = PersistenceDataCache::new(false);
    snapshot.add(
        StorageKey::new(-4, {
            let mut suffix = vec![9u8];
            suffix.extend_from_slice(&0u32.to_be_bytes());
            suffix
        }),
        StorageItem::from_bytes(UInt256::zero().to_bytes()),
    );
    assert_eq!(super::resolve_time_per_block(&snapshot, &settings), None);
}
