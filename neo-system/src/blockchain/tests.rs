#![allow(dead_code, unused_imports)]
//
// tests.rs - Unit tests for Blockchain actor
//
#![allow(clippy::module_inception)]

use super::*;

use super::{
    Blockchain, ImportDisposition, InventoryCacheKey, InventoryPayload,
    MAX_REVERIFY_INVENTORY_CACHE, STATE_SERVICE_CATEGORY, StateRoot, VerifyResult,
    classify_import_block,
};
use crate::NeoSystem;
use crate::events::handlers::CoreResult;
use crate::i_event_handlers::CommittingHandler;
use crate::network::p2p::get_sign_data_vec;
use crate::network::p2p::payloads::extensible_payload::ExtensiblePayload;
use crate::network::p2p::payloads::{
    InventoryType, block::Block as PayloadBlock, header::Header, transaction::Transaction,
};
use crate::state_service::StateServiceSettings;
use neo_codec::BinaryWriter;
use neo_codec::Serializable;
use neo_ledger::{LedgerContext, MAX_UNVERIFIED_CANDIDATES_PER_HEIGHT};
use neo_native_contracts::fungible_token::{PREFIX_ACCOUNT, PREFIX_TOTAL_SUPPLY};
use neo_native_contracts::gas_token::GasToken;
use neo_native_contracts::{AccountState, NativeContract, Role, role_management::RoleManagement};
use neo_primitives::WitnessScope;
use neo_primitives::{UInt160, UInt256};
use neo_protocol::payloads::conflicts::Conflicts;
use neo_protocol::payloads::signer::Signer;
use neo_protocol::payloads::transaction_attribute::TransactionAttribute;
use neo_protocol::protocol_settings::ProtocolSettings;
use neo_protocol::witness::Witness as PayloadWitness;
use neo_protocol::witness::Witness;
use neo_smart_contract::Contract;
use neo_smart_contract::error::CoreError;
use neo_storage::persistence::StoreCache;
use neo_storage::{StorageItem, StorageKey};
use neo_vm::BinarySerializer;
use neo_vm::ExecutionEngineLimits;
use neo_vm::OpCode;
use neo_wallets::KeyPair;
use num_bigint::BigInt;
use std::any::Any;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use tokio::time::{Duration, sleep, timeout};

fn test_state_service_settings(network: u32) -> StateServiceSettings {
    // `StateServiceSettings` lost its `Default` impl during the neo-core
    // decomposition; construct the defaults the old `Default` provided.
    StateServiceSettings {
        full_state: true,
        path: String::new(),
        network,
        auto_verify: false,
        max_find_result_items: 100,
        exception_policy: crate::state_service::UnhandledExceptionPolicy::Ignore,
    }
}

struct FailOnceCommittingHandler {
    failed: AtomicBool,
}

impl CommittingHandler for FailOnceCommittingHandler {
    fn blockchain_committing_handler(
        &self,
        _system: &dyn Any,
        _block: &neo_protocol::execution::Block,
        _snapshot: &neo_storage::persistence::PersistenceDataCache,
        _application_executed_list: &[neo_protocol::execution::ApplicationExecuted],
    ) {
    }

    fn try_blockchain_committing_handler(
        &self,
        _system: &dyn Any,
        _block: &neo_protocol::execution::Block,
        _snapshot: &neo_storage::persistence::PersistenceDataCache,
        _application_executed_list: &[neo_protocol::execution::ApplicationExecuted],
    ) -> CoreResult<()> {
        if !self.failed.swap(true, Ordering::SeqCst) {
            return Err(CoreError::system("injected blockchain committing failure").into());
        }
        Ok(())
    }
}

fn sign_extensible_payload(
    payload: &mut ExtensiblePayload,
    keypair: &KeyPair,
    settings: &ProtocolSettings,
) {
    let mut payload_for_hash = payload.clone();
    let hash = payload_for_hash.hash();
    let mut sign_data = Vec::with_capacity(4 + 32);
    sign_data.extend_from_slice(&settings.network.to_le_bytes());
    sign_data.extend_from_slice(&hash.to_array());
    let signature = keypair.sign(&sign_data).expect("sign payload");

    let mut invocation = Vec::with_capacity(signature.len() + 2);
    invocation.push(OpCode::PUSHDATA1.byte());
    invocation.push(signature.len() as u8);
    invocation.extend_from_slice(&signature);
    payload.witness =
        PayloadWitness::new_with_scripts(invocation, keypair.get_verification_script());
}

fn build_signed_transaction(settings: &ProtocolSettings, keypair: &KeyPair) -> Transaction {
    build_signed_transaction_with_attrs(settings, keypair, 1, Vec::new())
}

fn transaction_with_oversized_script() -> Transaction {
    let mut tx = Transaction::new();
    tx.set_network_fee(1_0000_0000);
    tx.set_system_fee(30);
    tx.set_valid_until_block(1);
    tx.set_script(vec![OpCode::NOP.byte(); u16::MAX as usize + 1]);
    tx.set_signers(vec![Signer::new(UInt160::zero(), WitnessScope::NONE)]);
    tx.set_attributes(Vec::new());
    tx.set_witnesses(vec![Witness::empty()]);
    tx
}

fn build_signed_transaction_with_attrs(
    settings: &ProtocolSettings,
    keypair: &KeyPair,
    valid_until_block: u32,
    attributes: Vec<TransactionAttribute>,
) -> Transaction {
    let mut tx = Transaction::new();
    tx.set_network_fee(1_0000_0000);
    tx.set_system_fee(30);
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
    tx.set_witnesses(vec![Witness::new_with_scripts(
        invocation,
        keypair.get_verification_script(),
    )]);
    tx
}

fn seed_gas_balance(store: &mut StoreCache, account: UInt160, amount: i64) {
    let key = StorageKey::create_with_uint160(GasToken::new().id(), PREFIX_ACCOUNT, &account);
    let state = AccountState::with_balance(BigInt::from(amount));
    let bytes = BinarySerializer::serialize_stack_value(
        &state.to_stack_value(),
        &ExecutionEngineLimits::default(),
    )
    .expect("serialize account state");
    store
        .data_cache()
        .update(key, StorageItem::from_bytes(bytes));
    store.commit();
}

fn seed_gas_total_supply(store: &mut StoreCache, amount: u64) {
    let key = StorageKey::create(GasToken::new().id(), PREFIX_TOTAL_SUPPLY);
    let bytes = BigInt::from(amount).to_signed_bytes_le();
    store
        .data_cache()
        .update(key, StorageItem::from_bytes(bytes));
    store.commit();
}

fn test_blockchain() -> Blockchain {
    Blockchain::new(Arc::new(LedgerContext::default()))
}

fn inventory_cache_key(index: u32) -> InventoryCacheKey {
    let mut bytes = [0u8; 32];
    bytes[..4].copy_from_slice(&index.to_le_bytes());
    InventoryCacheKey {
        inventory_type: InventoryType::Transaction,
        payload_hash: UInt256::from_bytes(&bytes).expect("test hash"),
    }
}

fn raw_payload_bytes(index: u32) -> Vec<u8> {
    index.to_le_bytes().to_vec()
}

fn raw_inventory_payload(index: u32) -> InventoryPayload {
    InventoryPayload::Raw(InventoryType::Transaction, raw_payload_bytes(index))
}

async fn cached_raw_bytes(blockchain: &Blockchain, key: &InventoryCacheKey) -> Option<Vec<u8>> {
    match blockchain.inventory_cache_get(key).await {
        Some(InventoryPayload::Raw(_, bytes)) => Some(bytes),
        Some(payload) => panic!("unexpected cached payload: {payload:?}"),
        None => None,
    }
}

/// A future-height block that passes body integrity is parked in the
/// unverified cache (`UnableToVerify`); one that fails it is `Invalid`.
async fn ingress_verdict_for_future_block(transactions: Vec<Transaction>) -> VerifyResult {
    let settings = ProtocolSettings::default();
    let system = NeoSystem::new(settings, None, None).expect("neo system");
    let mut payload = PayloadBlock::new();
    payload.header.set_index(5);
    payload.header.witness = Witness::new();
    payload.transactions = transactions;
    payload.rebuild_merkle_root();

    let mut blockchain = Blockchain::new(system.ledger_context());
    blockchain.system_context = Some(system.context());
    blockchain
        .on_new_block(
            Arc::new(neo_protocol::execution::Block::from(&payload)),
            true,
        )
        .await
}

fn distinct_transactions(count: u32, script_len: usize) -> Vec<Transaction> {
    (0..count)
        .map(|nonce| {
            let mut tx = Transaction::new();
            tx.set_nonce(nonce);
            tx.set_script(vec![OpCode::NOP.byte(); script_len]);
            tx
        })
        .collect()
}

mod part_1;
mod part_2;
