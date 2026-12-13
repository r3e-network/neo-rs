#![allow(dead_code, unused_imports)]

use super::*;
use neo_ledger::validation::TransactionVerificationContext;
use neo_native_contracts::AccountState;
use neo_native_contracts::fungible_token::PREFIX_ACCOUNT;
use neo_native_contracts::gas_token::GasToken;
use neo_native_contracts::native_contract::NativeContract;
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

pub(super) fn add_quarantine_support(
    pool: &mut MemoryPool,
    snapshot: &PersistenceDataCache,
    settings: &ProtocolSettings,
    key: u16,
) {
    let tx = quarantine_tx(settings, key, 1_0000_0000);
    add_succeed(pool, tx, snapshot, settings);
}
