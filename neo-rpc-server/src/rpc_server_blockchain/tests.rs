#![allow(dead_code, unused_imports)]

use super::*;
use crate::rpc_server_settings::RpcServerConfig;
use neo_cryptography::Hex;
use neo_protocol::witness::Witness as LedgerWitness;
// `TrimmedBlock::try_from_block` and the RPC converters operate on the execution block
// representation owned by `neo-protocol`, matching the native `LedgerContract` API.
use crate::test_support::{
    build_signed_transaction, encode_transaction_record, find_handler, mint_gas, parse_object,
    store_contract_state, test_system, test_system_with,
};
use neo_execution::contract_state::{ContractState, NefFile};
use neo_execution::manifest::ContractManifest;
use neo_execution::native::LedgerContract;
use neo_execution::native::trimmed_block::TrimmedBlock;
use neo_primitives::VerifyResult;
use neo_primitives::codec::SerializableExtensions as SerializableExt;
use neo_primitives::codec::{MemoryReader, Serializable};
use neo_primitives::{UInt160, UInt256, WitnessScope};
use neo_protocol::ProtocolSettings;
use neo_protocol::payloads::Block as LedgerBlock;
use neo_protocol::payloads::Header as LedgerBlockHeader;
use neo_protocol::payloads::Signer;
use neo_protocol::payloads::block::Block;
use neo_protocol::payloads::transaction::Transaction;
use neo_protocol::witness::Witness;
use neo_storage::{StorageItem, StorageKey};
use neo_vm::BinarySerializer;
use neo_vm::ExecutionEngineLimits;
use neo_vm::{OpCode, StackValue};
use neo_wallets::KeyPair;
use num_bigint::BigInt;
use std::collections::{HashMap, HashSet};

mod boundary;
mod part_1;
mod part_2;
mod part_3;

pub(super) fn make_transaction(nonce: u32) -> Transaction {
    let mut tx = Transaction::new();
    tx.set_nonce(nonce);
    tx.set_network_fee(1_0000_0000);
    tx.set_system_fee(0);
    tx.set_valid_until_block(1);
    tx.set_script(vec![OpCode::PUSH1.byte()]);
    tx.set_signers(vec![Signer::new(
        UInt160::from_bytes(&[7u8; 20]).expect("account"),
        WitnessScope::GLOBAL,
    )]);
    tx.set_witnesses(vec![Witness::empty()]);
    tx
}

pub(super) fn make_ledger_block(
    store: &neo_storage::persistence::StoreCache,
    index: u32,
    transactions: Vec<Transaction>,
) -> LedgerBlock {
    let ledger = LedgerContract::new();
    let prev_hash = ledger.current_hash(store).unwrap_or_default();

    let merkle_root = if transactions.is_empty() {
        UInt256::zero()
    } else {
        let hashes: Vec<UInt256> = transactions
            .iter()
            .map(neo_protocol::payloads::Transaction::hash)
            .collect();
        neo_cryptography::MerkleTree::compute_root(&hashes).unwrap_or_else(UInt256::zero)
    };

    let header = LedgerBlockHeader::from_parts(
        0,               // version
        prev_hash,       // previous_hash
        merkle_root,     // merkle_root
        1,               // timestamp
        0,               // nonce
        index,           // index
        0,               // primary_index
        UInt160::zero(), // next_consensus
        LedgerWitness::empty(),
        None,
    );

    LedgerBlock::from_parts(header, transactions)
}

pub(super) fn store_block(store: &mut neo_storage::persistence::StoreCache, block: &LedgerBlock) {
    const PREFIX_BLOCK: u8 = 0x05;
    const PREFIX_BLOCK_HASH: u8 = 0x09;
    const PREFIX_TRANSACTION: u8 = 0x0b;
    const PREFIX_CURRENT_BLOCK: u8 = 0x0c;

    let hash = block.hash();
    let index = block.index();

    let mut hash_key_bytes = Vec::with_capacity(1 + 4);
    hash_key_bytes.push(PREFIX_BLOCK_HASH);
    // The production key builder (LedgerContract block_hash_storage_key)
    // writes the index big-endian so key order matches numeric order; the
    // fixture must match byte-for-byte or the handler reads a different key.
    hash_key_bytes.extend_from_slice(&index.to_be_bytes());
    let hash_key = StorageKey::new(LedgerContract::ID, hash_key_bytes);
    store.add(hash_key, StorageItem::from_bytes(hash.to_bytes().clone()));

    let trimmed = TrimmedBlock::try_from_block(block).expect("trimmed block from fixture");
    let trimmed_bytes = trimmed.to_array().expect("serialize trimmed block");
    let mut block_key_bytes = Vec::with_capacity(1 + 32);
    block_key_bytes.push(PREFIX_BLOCK);
    block_key_bytes.extend_from_slice(&hash.to_bytes());
    let block_key = StorageKey::new(LedgerContract::ID, block_key_bytes);
    store.add(block_key, StorageItem::from_bytes(trimmed_bytes));

    for tx in &block.transactions {
        let mut tx_key_bytes = Vec::with_capacity(1 + 32);
        tx_key_bytes.push(PREFIX_TRANSACTION);
        tx_key_bytes.extend_from_slice(&tx.hash().to_bytes());
        let tx_key = StorageKey::new(LedgerContract::ID, tx_key_bytes);
        store.add(
            tx_key,
            StorageItem::from_bytes(encode_transaction_record(tx, index)),
        );
    }

    let mut current_bytes = Vec::with_capacity(36);
    current_bytes.extend_from_slice(&hash.to_bytes());
    current_bytes.extend_from_slice(&index.to_le_bytes());
    let current_key = StorageKey::new(LedgerContract::ID, vec![PREFIX_CURRENT_BLOCK]);
    store.add(current_key, StorageItem::from_bytes(current_bytes));
    store.commit();
}

pub(super) fn store_storage_item(
    store: &mut neo_storage::persistence::StoreCache,
    contract_id: i32,
    key: &[u8],
    value: &[u8],
) {
    let storage_key = StorageKey::new(contract_id, key.to_vec());
    store.add(storage_key, StorageItem::from_bytes(value.to_vec()));
    store.commit();
}

pub(super) fn serialize_test_stack_value(value: &StackValue) -> Vec<u8> {
    BinarySerializer::serialize_stack_value(value, &ExecutionEngineLimits::default())
        .expect("serialize stack value")
}

pub(super) fn store_committee(
    store: &mut neo_storage::persistence::StoreCache,
    committee: &[neo_cryptography::ECPoint],
) {
    const PREFIX_COMMITTEE: u8 = 0x0e;
    let neo_token_id = neo_execution::native::composition::standard_registry()
        .get_by_name("NeoToken")
        .expect("neo token")
        .id();

    let items: Vec<StackValue> = committee
        .iter()
        .map(|pk| {
            StackValue::Struct(vec![
                StackValue::ByteString(pk.as_bytes().to_vec()),
                StackValue::Integer(0),
            ])
        })
        .collect();
    let bytes = serialize_test_stack_value(&StackValue::Array(items));
    let key = StorageKey::create(neo_token_id, PREFIX_COMMITTEE);
    store.add(key, StorageItem::from_bytes(bytes));
    store.commit();
}

pub(super) fn store_candidate_state(
    store: &mut neo_storage::persistence::StoreCache,
    candidate: &neo_cryptography::ECPoint,
    registered: bool,
    votes: BigInt,
) {
    let item = StackValue::Struct(vec![
        StackValue::Boolean(registered),
        StackValue::BigInteger(votes.to_signed_bytes_le()),
    ]);
    let bytes = serialize_test_stack_value(&item);
    store_candidate_state_raw(store, candidate, bytes);
}

pub(super) fn store_candidate_state_raw(
    store: &mut neo_storage::persistence::StoreCache,
    candidate: &neo_cryptography::ECPoint,
    bytes: Vec<u8>,
) {
    const PREFIX_CANDIDATE: u8 = 0x21;
    let neo_token_id = neo_execution::native::composition::standard_registry()
        .get_by_name("NeoToken")
        .expect("neo token")
        .id();
    let mut key_bytes = Vec::with_capacity(1 + candidate.as_bytes().len());
    key_bytes.push(PREFIX_CANDIDATE);
    key_bytes.extend_from_slice(candidate.as_bytes());
    let key = StorageKey::new(neo_token_id, key_bytes);
    let item = StorageItem::from_bytes(bytes);
    if store.get(&key).is_some() {
        store.try_update(key, item).expect("update candidate");
    } else {
        store.try_add(key, item).expect("add candidate");
    }
    store.try_commit().expect("commit candidate");
}

pub(super) fn store_blocked_account(
    store: &mut neo_storage::persistence::StoreCache,
    account: &UInt160,
) {
    const PREFIX_BLOCKED_ACCOUNT: u8 = 0x0f;
    let policy_id = neo_execution::native::composition::standard_registry()
        .get_by_name("PolicyContract")
        .expect("policy")
        .id();
    let key = StorageKey::create_with_uint160(policy_id, PREFIX_BLOCKED_ACCOUNT, account);
    store.add(key, StorageItem::from_bytes(vec![1u8]));
    store.commit();
}

/// Builds settings with a deterministic standby committee so tests that read
/// committee/validator state do not panic on the empty `ProtocolSettings::default()`
/// standby list (real deployments always provide one via protocol.json).
pub(super) fn settings_with_standby_committee(size: usize) -> ProtocolSettings {
    let mut settings = ProtocolSettings::default();
    let mut committee = Vec::with_capacity(size);
    for index in 0..size {
        let mut seed = [0u8; 32];
        seed[0] = 0x50 + index as u8;
        let keypair = KeyPair::from_private_key(&seed).expect("keypair");
        committee.push(keypair.get_public_key_point().expect("public point"));
    }
    settings.standby_committee = committee;
    if settings.validators_count == 0 {
        settings.validators_count = 1;
    }
    settings
}

pub(super) fn make_contract_state(id: i32, hash: UInt160, name: &str) -> ContractState {
    let nef = NefFile::new("test".to_string(), vec![OpCode::PUSH1.byte()]);
    let manifest = ContractManifest::new(name.to_string());
    ContractState::new(id, hash, nef, manifest)
}
