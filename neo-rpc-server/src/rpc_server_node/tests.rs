#![allow(dead_code, unused_imports)]
use super::*;
use crate::rpc_error::RpcError;
use crate::rpc_server_settings::RpcServerConfig;
use neo_codec::SerializableExtensions as SerializableExt;
use neo_cryptography::Base64;
use neo_ledger::TransactionVerificationContext;
use neo_ledger::verify_transaction;
use neo_native_contracts::native::GasToken;
use neo_native_contracts::native::LedgerContract;
use neo_native_contracts::native::NativeContract;
use neo_native_contracts::native::Notary;
use neo_native_contracts::native::PolicyContract;
use neo_native_contracts::native::helpers::NativeHelpers;
use neo_native_contracts::native::{Role, RoleManagement};
use neo_primitives::CallFlags;
use neo_primitives::VerifyResult;
use neo_primitives::{UInt256, WitnessScope};
use neo_protocol::ProtocolSettings;
use neo_protocol::get_sign_data_vec;
use neo_protocol::payloads::Signer;
use neo_protocol::payloads::TransactionAttribute;
use neo_protocol::payloads::TransactionAttributeType;
use neo_protocol::payloads::notary_assisted::NotaryAssisted;
use neo_protocol::payloads::oracle_response::{MAX_RESULT_SIZE, OracleResponse};
use neo_protocol::payloads::oracle_response_code::OracleResponseCode;
use neo_protocol::payloads::transaction::Transaction;
use neo_protocol::payloads::{Block, Header};
use neo_protocol::witness::{Witness, WitnessData};
use neo_rpc_client::models::RpcPeers;
use neo_smart_contract::contract::Contract;
use neo_storage::persistence::StoreCache;
use neo_storage::{StorageItem, StorageKey};
use neo_vm::OpCode;
use neo_vm::ScriptBuilder;
use neo_wallets::KeyPair;
use num_bigint::BigInt;
use std::net::SocketAddr;

use crate::test_support::{
    build_signed_transaction, build_signed_transaction_custom, find_handler, mint_gas,
    parse_object, persist_transaction_record, sign_transaction, test_system, test_system_with,
};

fn build_signed_transaction_with(
    settings: &ProtocolSettings,
    keypair: &KeyPair,
    nonce: u32,
    system_fee: i64,
    network_fee: i64,
    valid_until_block: u32,
    script: Vec<u8>,
    attributes: Vec<TransactionAttribute>,
) -> Transaction {
    let mut tx = Transaction::new();
    tx.set_nonce(nonce);
    tx.set_network_fee(network_fee);
    tx.set_system_fee(system_fee);
    tx.set_valid_until_block(valid_until_block);
    tx.set_script(script);
    tx.set_signers(vec![Signer::new(
        keypair.get_script_hash(),
        WitnessScope::GLOBAL,
    )]);
    tx.set_attributes(attributes);

    sign_transaction(&mut tx, settings, keypair);
    tx
}

fn single_validator_settings(keypair: &KeyPair) -> ProtocolSettings {
    let mut settings = ProtocolSettings::default();
    let validator = keypair
        .get_public_key_point()
        .expect("validator public key");
    settings.standby_committee = vec![validator];
    settings.validators_count = 1;
    settings
}

fn build_signed_block(
    settings: &ProtocolSettings,
    store: &StoreCache,
    validator: &KeyPair,
    transactions: Vec<Transaction>,
) -> Block {
    let snapshot = store.data_cache();
    let ledger = LedgerContract::new();
    let prev_hash = ledger.current_hash(snapshot).expect("current hash");
    let prev_trimmed = ledger
        .get_trimmed_block(snapshot, &prev_hash)
        .expect("prev trimmed query")
        .expect("prev trimmed block");
    let prev_index = prev_trimmed.header.index();
    let prev_timestamp = prev_trimmed.header.timestamp;

    let validators = settings.standby_validators();
    let next_consensus = NativeHelpers::get_bft_address(&validators);

    let mut header = Header::new();
    header.set_prev_hash(prev_hash);
    header.set_index(prev_index + 1);
    header.set_timestamp(prev_timestamp + settings.milliseconds_per_block as u64);
    header.set_primary_index(0);
    header.set_next_consensus(next_consensus);
    header.set_nonce(0);

    let mut block = Block::new();
    block.header = header;
    block.transactions = transactions;
    block.rebuild_merkle_root();

    let sign_data = get_sign_data_vec(&block.header, settings.network).expect("sign data");
    let signature = validator.sign(&sign_data).expect("sign header");
    let mut invocation = Vec::with_capacity(signature.len() + 2);
    invocation.push(OpCode::PUSHDATA1.byte());
    invocation.push(signature.len() as u8);
    invocation.extend_from_slice(&signature);
    let verification_script = Contract::create_multi_sig_redeem_script(1, &validators);
    block.header.witness = Witness::new_with_scripts(invocation, verification_script);

    block
}

mod part_1;
mod part_2;
