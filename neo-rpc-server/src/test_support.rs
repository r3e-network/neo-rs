//! Fixtures shared by the RPC server unit-test modules.
//!
//! Compiled only for this crate's own tests. Integration tests under
//! `tests/` locate handlers through [`crate::rpc_server::RpcHandler::find`].

use std::sync::Arc;

use neo_codec::{BinaryWriter, Serializable};
use neo_json::{JObject, JToken};
use neo_native_contracts::native::{GasToken, LedgerContract};
use neo_primitives::{TriggerType, UInt160, Verifiable, WitnessScope};
use neo_protocol::ProtocolSettings;
use neo_protocol::get_sign_data_vec;
use neo_protocol::payloads::{Signer, transaction::Transaction};
use neo_protocol::witness::Witness;
use neo_smart_contract::application_engine::ApplicationEngine;
use neo_smart_contract::contract_state::ContractState;
use neo_storage::persistence::StoreCache;
use neo_storage::persistence::transaction::apply_tracked_items;
use neo_storage::{StorageItem, StorageKey};
use neo_system::NeoSystem;
use neo_vm::OpCode;
use neo_vm::VmState;
use neo_wallets::KeyPair;
use num_bigint::BigInt;
use serde_json::Value;

use crate::rpc_server::RpcHandler;

/// Returns the handler registered for `name` (ASCII case-insensitive).
///
/// # Panics
///
/// Panics when no handler is registered under that name.
pub(crate) fn find_handler<'a>(handlers: &'a [RpcHandler], name: &str) -> &'a RpcHandler {
    RpcHandler::find(handlers, name).unwrap_or_else(|| panic!("handler {name} not found"))
}

/// Re-parses a handler result as a `neo_json` object, the way RPC clients do.
pub(crate) fn parse_object(value: &Value) -> JObject {
    let json = serde_json::to_string(value).expect("serialize");
    let token = JToken::parse(&json, 128).expect("parse");
    token.as_object().cloned().expect("expected JSON object")
}

/// Starts a node system with default protocol settings and no storage or
/// consensus service.
pub(crate) fn test_system() -> Arc<NeoSystem> {
    test_system_with(ProtocolSettings::default())
}

/// Starts a node system for `settings` and no storage or consensus service.
pub(crate) fn test_system_with(settings: ProtocolSettings) -> Arc<NeoSystem> {
    NeoSystem::new(settings, None, None).expect("system to start")
}

/// Encodes the `LedgerContract` record of `tx` as mined in block `block_index`.
pub(crate) fn encode_transaction_record(tx: &Transaction, block_index: u32) -> Vec<u8> {
    const RECORD_KIND_TRANSACTION: u8 = 0x01;

    let mut writer = BinaryWriter::new();
    writer
        .write_u8(RECORD_KIND_TRANSACTION)
        .expect("record kind");
    writer.write_u32(block_index).expect("block index");
    writer.write_u8(VmState::NONE.to_byte()).expect("vm state");
    writer.write_var_bytes(&tx.to_bytes()).expect("tx bytes");
    writer.to_bytes()
}

/// Writes the `LedgerContract` record of `tx` as mined in block `block_index`
/// to `store` and commits the store.
pub(crate) fn persist_transaction_record(
    store: &mut StoreCache,
    tx: &Transaction,
    block_index: u32,
) {
    const PREFIX_TRANSACTION: u8 = 0x0b;

    let mut key_bytes = Vec::with_capacity(1 + 32);
    key_bytes.push(PREFIX_TRANSACTION);
    key_bytes.extend_from_slice(&tx.hash().to_bytes());
    let key = StorageKey::new(LedgerContract::ID, key_bytes);
    store.add(
        key,
        StorageItem::from_bytes(encode_transaction_record(tx, block_index)),
    );
    store.commit();
}

/// Writes the `ContractManagement` state of `contract` (the hash-keyed state
/// plus the big-endian and the legacy little-endian id indexes) to `store` and
/// commits the store.
pub(crate) fn store_contract_state(store: &mut StoreCache, contract: &ContractState) {
    const PREFIX_CONTRACT: u8 = 0x08;
    const PREFIX_CONTRACT_HASH: u8 = 0x0c;

    let contract_mgmt_id = neo_native_contracts::native::composition::standard_registry()
        .get_by_name("ContractManagement")
        .expect("contract management")
        .id();

    let mut writer = BinaryWriter::new();
    contract.serialize(&mut writer).expect("serialize contract");

    let mut key_bytes = Vec::with_capacity(1 + 20);
    key_bytes.push(PREFIX_CONTRACT);
    key_bytes.extend_from_slice(&contract.hash.to_bytes());
    store.add(
        StorageKey::new(contract_mgmt_id, key_bytes),
        StorageItem::from_bytes(writer.into_bytes()),
    );

    let hash_bytes = contract.hash.to_bytes().clone();
    for id_bytes in [contract.id.to_be_bytes(), contract.id.to_le_bytes()] {
        let mut index_bytes = Vec::with_capacity(1 + 4);
        index_bytes.push(PREFIX_CONTRACT_HASH);
        index_bytes.extend_from_slice(&id_bytes);
        store.add(
            StorageKey::new(contract_mgmt_id, index_bytes),
            StorageItem::from_bytes(hash_bytes.clone()),
        );
    }

    store.commit();
}

/// Builds the invocation script that carries `keypair`'s signature over `data`.
fn signature_invocation(keypair: &KeyPair, data: &[u8]) -> Vec<u8> {
    let signature = keypair.sign(data).expect("sign");
    let mut invocation = Vec::with_capacity(signature.len() + 2);
    invocation.push(OpCode::PUSHDATA1.byte());
    invocation.push(signature.len() as u8);
    invocation.extend_from_slice(&signature);
    invocation
}

/// Signs `tx` with `keypair`: the signature goes into a `PUSHDATA1`
/// invocation script next to the key's verification script.
pub(crate) fn sign_transaction(
    tx: &mut Transaction,
    settings: &ProtocolSettings,
    keypair: &KeyPair,
) {
    let sign_data = get_sign_data_vec(tx, settings.network).expect("sign data");
    tx.set_witnesses(vec![Witness::new_with_scripts(
        signature_invocation(keypair, &sign_data),
        keypair.get_verification_script(),
    )]);
}

/// Builds a single-signer transaction signed by `keypair`.
///
/// The signer is the key owner with a `Global` scope.
pub(crate) fn build_signed_transaction_custom(
    settings: &ProtocolSettings,
    keypair: &KeyPair,
    nonce: u32,
    system_fee: i64,
    network_fee: i64,
    script: Vec<u8>,
) -> Transaction {
    let mut tx = Transaction::new();
    tx.set_nonce(nonce);
    tx.set_network_fee(network_fee);
    tx.set_system_fee(system_fee);
    tx.set_valid_until_block(1);
    tx.set_script(script);
    tx.set_signers(vec![Signer::new(
        keypair.get_script_hash(),
        WitnessScope::GLOBAL,
    )]);
    sign_transaction(&mut tx, settings, keypair);
    tx
}

/// Builds the default test transaction: script `PUSH1`, network fee 1 GAS.
pub(crate) fn build_signed_transaction(
    settings: &ProtocolSettings,
    keypair: &KeyPair,
    nonce: u32,
    system_fee: i64,
) -> Transaction {
    build_signed_transaction_custom(
        settings,
        keypair,
        nonce,
        system_fee,
        1_0000_0000,
        vec![OpCode::PUSH1.byte()],
    )
}

/// Mints `amount` of GAS to `account` through the native contract and writes
/// the result to `store`. The caller commits the store.
pub(crate) fn mint_gas(
    store: &mut StoreCache,
    settings: &ProtocolSettings,
    account: UInt160,
    amount: BigInt,
) {
    let snapshot = Arc::new(store.data_cache().clone());
    let mut container = Transaction::new();
    container.set_signers(vec![Signer::new(account, WitnessScope::GLOBAL)]);
    container.add_witness(Witness::new());
    let script_container: Arc<dyn Verifiable> = Arc::new(container);
    let mut engine = ApplicationEngine::new(
        TriggerType::Application,
        Some(script_container),
        snapshot,
        None,
        settings.clone(),
        400_000_000,
        None,
        neo_native_contracts::native::composition::default_native_services(),
    )
    .expect("engine");

    let gas = GasToken::new();
    gas.mint(&mut engine, &account, &amount, false)
        .expect("mint");
    apply_tracked_items(store, engine.snapshot_cache().tracked_items());
}
