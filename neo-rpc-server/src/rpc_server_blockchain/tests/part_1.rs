#![allow(unused_imports)]

use super::super::*;
use super::*;
use crate::rpc_server_settings::RpcServerConfig;
use neo_cryptography::Hex;
use neo_protocol::witness::Witness as LedgerWitness;
use neo_rpc_client::models::RpcRawMemPool;
// `TrimmedBlock::try_from_block` and the RPC converters operate on the execution block
// representation owned by `neo-protocol`, matching the native `LedgerContract` API.
use crate::test_support::{
    build_signed_transaction, encode_transaction_record, find_handler, mint_gas, parse_object,
    store_contract_state, test_system, test_system_with,
};
use neo_codec::SerializableExtensions as SerializableExt;
use neo_codec::{MemoryReader, Serializable};
use neo_native_contracts::native::LedgerContract;
use neo_native_contracts::native::trimmed_block::TrimmedBlock;
use neo_primitives::VerifyResult;
use neo_primitives::{UInt160, UInt256, WitnessScope};
use neo_protocol::ProtocolSettings;
use neo_protocol::execution::Block as LedgerBlock;
use neo_protocol::execution::BlockHeader as LedgerBlockHeader;
use neo_protocol::payloads::Signer;
use neo_protocol::payloads::block::Block;
use neo_protocol::payloads::transaction::Transaction;
use neo_protocol::witness::Witness;
use neo_smart_contract::contract_state::{ContractState, NefFile};
use neo_smart_contract::manifest::ContractManifest;
use neo_storage::{StorageItem, StorageKey};
use neo_vm::BinarySerializer;
use neo_vm::ExecutionEngineLimits;
use neo_vm::{OpCode, StackValue};
use neo_wallets::KeyPair;
use num_bigint::BigInt;
use std::collections::{HashMap, HashSet};

#[tokio::test(flavor = "multi_thread")]
async fn get_raw_mem_pool_defaults_to_verified_hashes() {
    let system = test_system();
    let server = RpcServer::new(system, RpcServerConfig::default());
    let handlers = RpcServerBlockchain::register_handlers();
    let handler = find_handler(&handlers, "getrawmempool");

    let result = (handler.callback())(&server, &[]).expect("getrawmempool");
    let array = result.as_array().expect("array result");
    assert!(array.is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn get_raw_mem_pool_verbose_roundtrips_into_client_model() {
    let system = test_system();
    let server = RpcServer::new(system, RpcServerConfig::default());
    let handlers = RpcServerBlockchain::register_handlers();
    let handler = find_handler(&handlers, "getrawmempool");

    let params = [Value::Bool(true)];
    let result = (handler.callback())(&server, &params).expect("getrawmempool verbose");
    let parsed = RpcRawMemPool::from_json(&parse_object(&result)).expect("parse mempool");
    assert!(parsed.verified.is_empty());
    assert!(parsed.unverified.is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn get_raw_mem_pool_mixed_verified_and_unverified() {
    let settings = ProtocolSettings::default();
    let system = test_system_with(settings.clone());
    let server = RpcServer::new(system.clone(), RpcServerConfig::default());
    let handlers = RpcServerBlockchain::register_handlers();
    let handler = find_handler(&handlers, "getrawmempool");

    let keypair_a = KeyPair::from_private_key(&[0x11u8; 32]).expect("keypair a");
    let keypair_b = KeyPair::from_private_key(&[0x22u8; 32]).expect("keypair b");
    let keypair_c = KeyPair::from_private_key(&[0x33u8; 32]).expect("keypair c");

    let account_a = keypair_a.get_script_hash();
    let account_b = keypair_b.get_script_hash();
    let account_c = keypair_c.get_script_hash();

    let mut store = system.context().store_snapshot_cache();
    let funded = BigInt::from(50_0000_0000i64);
    mint_gas(&mut store, &settings, account_a, funded.clone());
    mint_gas(&mut store, &settings, account_b, funded.clone());
    mint_gas(&mut store, &settings, account_c, funded);
    store.commit();

    let tx1 = build_signed_transaction(&settings, &keypair_a, 1, 0);
    let tx2 = build_signed_transaction(&settings, &keypair_b, 2, 0);
    let tx3 = build_signed_transaction(&settings, &keypair_c, 3, 0);

    let pool_arc = system.mempool();
    {
        let mut pool = pool_arc.lock();
        assert_eq!(
            pool.try_add(tx1.clone(), store.data_cache(), &settings),
            VerifyResult::Succeed
        );
        assert_eq!(
            pool.try_add(tx2.clone(), store.data_cache(), &settings),
            VerifyResult::Succeed
        );

        let mut block = Block::new();
        block.header.set_index(1);
        pool.update_pool_for_block_persisted(&block, store.data_cache(), &settings, true);

        assert_eq!(
            pool.try_add(tx3.clone(), store.data_cache(), &settings),
            VerifyResult::Succeed
        );
    }

    let params = [Value::Bool(true)];
    let result = (handler.callback())(&server, &params).expect("getrawmempool verbose");
    let parsed = RpcRawMemPool::from_json(&parse_object(&result)).expect("parse mempool");

    let verified_hashes: HashSet<String> = parsed
        .verified
        .iter()
        .map(std::string::ToString::to_string)
        .collect();
    let unverified_hashes: HashSet<String> = parsed
        .unverified
        .iter()
        .map(std::string::ToString::to_string)
        .collect();

    assert!(verified_hashes.contains(&tx3.hash().to_string()));
    assert!(unverified_hashes.contains(&tx1.hash().to_string()));
    assert!(unverified_hashes.contains(&tx2.hash().to_string()));
    assert_eq!(verified_hashes.len(), 1);
    assert_eq!(unverified_hashes.len(), 2);
}

#[tokio::test(flavor = "multi_thread")]
async fn get_best_block_hash_reflects_current_state() {
    let system = test_system();
    let server = RpcServer::new(system.clone(), RpcServerConfig::default());
    let handlers = RpcServerBlockchain::register_handlers();
    let handler = find_handler(&handlers, "getbestblockhash");

    let mut store = system.context().store_snapshot_cache();
    let hash = UInt256::zero();
    let index = 100u32;
    let mut current_bytes = Vec::with_capacity(36);
    current_bytes.extend_from_slice(&hash.to_bytes());
    current_bytes.extend_from_slice(&index.to_le_bytes());
    let key = StorageKey::new(LedgerContract::ID, vec![0x0c]);
    store.add(key, StorageItem::from_bytes(current_bytes));
    store.commit();

    let result = (handler.callback())(&server, &[]).expect("get best block hash");
    assert_eq!(result.as_str().expect("hash"), hash.to_string());
}

#[tokio::test(flavor = "multi_thread")]
async fn get_block_count_defaults_to_one() {
    let system = test_system();
    let server = RpcServer::new(system, RpcServerConfig::default());
    let handlers = RpcServerBlockchain::register_handlers();
    let handler = find_handler(&handlers, "getblockcount");

    let result = (handler.callback())(&server, &[]).expect("get block count");
    assert_eq!(result.as_u64().unwrap_or_default(), 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn get_block_header_count_defaults_to_one() {
    let system = test_system();
    let server = RpcServer::new(system, RpcServerConfig::default());
    let handlers = RpcServerBlockchain::register_handlers();
    let handler = find_handler(&handlers, "getblockheadercount");

    let result = (handler.callback())(&server, &[]).expect("get block header count");
    assert_eq!(result.as_u64().unwrap_or_default(), 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn get_block_sys_fee_sums_transaction_fees() {
    let system = test_system();
    let server = RpcServer::new(system.clone(), RpcServerConfig::default());
    let handlers = RpcServerBlockchain::register_handlers();
    let handler = find_handler(&handlers, "getblocksysfee");

    let mut tx1 = make_transaction(1);
    tx1.set_system_fee(100_000_000);
    let mut tx2 = make_transaction(2);
    tx2.set_system_fee(200_000_000);
    let block = make_ledger_block(&system.context().store_cache(), 100, vec![tx1, tx2]);
    let mut store = system.context().store_snapshot_cache();
    store_block(&mut store, &block);

    let params = [Value::Number(100u32.into())];
    let result = (handler.callback())(&server, &params).expect("get block sys fee");
    assert_eq!(result.as_str().expect("sys fee"), "300000000");
}

#[tokio::test(flavor = "multi_thread")]
async fn get_block_sys_fee_rejects_invalid_param() {
    let system = test_system();
    let server = RpcServer::new(system, RpcServerConfig::default());
    let handlers = RpcServerBlockchain::register_handlers();
    let handler = find_handler(&handlers, "getblocksysfee");

    let params = [Value::String("not-a-number".to_string())];
    let err = (handler.callback())(&server, &params).expect_err("invalid params");
    assert_eq!(err.code(), RpcError::invalid_params().code());
}

#[tokio::test(flavor = "multi_thread")]
async fn get_block_sys_fee_reports_unknown_height() {
    let system = test_system();
    let server = RpcServer::new(system, RpcServerConfig::default());
    let handlers = RpcServerBlockchain::register_handlers();
    let handler = find_handler(&handlers, "getblocksysfee");

    let params = [Value::Number(1u32.into())];
    let err = (handler.callback())(&server, &params).expect_err("unknown height");
    assert_eq!(err.code(), RpcError::unknown_height().code());
}

#[tokio::test(flavor = "multi_thread")]
async fn get_block_hash_reports_hash_for_height() {
    let system = test_system();
    let server = RpcServer::new(system.clone(), RpcServerConfig::default());
    let handlers = RpcServerBlockchain::register_handlers();
    let handler = find_handler(&handlers, "getblockhash");

    let block = make_ledger_block(
        &system.context().store_cache(),
        1,
        vec![make_transaction(1)],
    );
    let mut store = system.context().store_snapshot_cache();
    store_block(&mut store, &block);

    let params = [Value::Number(1u32.into())];
    let result = (handler.callback())(&server, &params).expect("get block hash");
    assert_eq!(result.as_str().expect("hash"), block.hash().to_string());
}

#[tokio::test(flavor = "multi_thread")]
async fn get_block_roundtrips_by_hash_and_index() {
    let system = test_system();
    let server = RpcServer::new(system.clone(), RpcServerConfig::default());
    let handlers = RpcServerBlockchain::register_handlers();
    let handler = find_handler(&handlers, "getblock");

    let block = make_ledger_block(
        &system.context().store_cache(),
        1,
        vec![make_transaction(1)],
    );
    let mut store = system.context().store_snapshot_cache();
    store_block(&mut store, &block);

    let hash_params = [Value::String(block.hash().to_string())];
    let result = (handler.callback())(&server, &hash_params).expect("get block by hash");
    let bytes = Base64::decode(result.as_str().expect("base64")).expect("decode");
    let mut reader = MemoryReader::new(&bytes);
    let decoded = <Block as Serializable>::deserialize(&mut reader).expect("deserialize block");
    assert_eq!(decoded.hash(), block.hash());

    let index_params = [Value::Number(1u32.into())];
    let result = (handler.callback())(&server, &index_params).expect("get block by index");
    let bytes = Base64::decode(result.as_str().expect("base64")).expect("decode");
    let mut reader = MemoryReader::new(&bytes);
    let decoded = <Block as Serializable>::deserialize(&mut reader).expect("deserialize block");
    assert_eq!(decoded.hash(), block.hash());
}

#[tokio::test(flavor = "multi_thread")]
async fn get_block_genesis_roundtrips_and_reports_empty_txs() {
    let system = test_system();
    let server = RpcServer::new(system.clone(), RpcServerConfig::default());
    let handlers = RpcServerBlockchain::register_handlers();
    let handler = find_handler(&handlers, "getblock");

    let genesis = system.genesis_block();
    let genesis_hash = genesis.hash();

    let params = [Value::Number(0u32.into())];
    let result = (handler.callback())(&server, &params).expect("get genesis block");
    let bytes = Base64::decode(result.as_str().expect("base64")).expect("decode");
    let mut reader = MemoryReader::new(&bytes);
    let decoded = <Block as Serializable>::deserialize(&mut reader).expect("deserialize block");
    assert_eq!(decoded.hash(), genesis_hash);
    assert!(decoded.transactions.is_empty());

    let params = [Value::Number(0u32.into()), Value::Bool(true)];
    let result = (handler.callback())(&server, &params).expect("get genesis verbose");
    let obj = result.as_object().expect("object");
    assert_eq!(
        obj.get("hash").and_then(Value::as_str).unwrap(),
        genesis_hash.to_string()
    );
    let txs = obj.get("tx").and_then(Value::as_array).expect("tx array");
    assert!(txs.is_empty());
    assert_eq!(
        obj.get("confirmations")
            .and_then(Value::as_u64)
            .unwrap_or_default(),
        1
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn get_block_no_transactions_reports_empty_txs() {
    let system = test_system();
    let server = RpcServer::new(system.clone(), RpcServerConfig::default());
    let handlers = RpcServerBlockchain::register_handlers();
    let handler = find_handler(&handlers, "getblock");

    let block = make_ledger_block(&system.context().store_cache(), 1, Vec::new());
    let mut store = system.context().store_snapshot_cache();
    store_block(&mut store, &block);

    let params = [Value::Number(1u32.into())];
    let result = (handler.callback())(&server, &params).expect("get block");
    let bytes = Base64::decode(result.as_str().expect("base64")).expect("decode");
    let mut reader = MemoryReader::new(&bytes);
    let decoded = <Block as Serializable>::deserialize(&mut reader).expect("deserialize block");
    assert_eq!(decoded.hash(), block.hash());
    assert!(decoded.transactions.is_empty());

    let params = [Value::Number(1u32.into()), Value::Bool(true)];
    let result = (handler.callback())(&server, &params).expect("get block verbose");
    let obj = result.as_object().expect("object");
    assert_eq!(
        obj.get("hash").and_then(Value::as_str).unwrap(),
        block.hash().to_string()
    );
    let txs = obj.get("tx").and_then(Value::as_array).expect("tx array");
    assert!(txs.is_empty());
    assert_eq!(
        obj.get("confirmations")
            .and_then(Value::as_u64)
            .unwrap_or_default(),
        1
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn get_block_verbose_reports_confirmations() {
    let system = test_system();
    let server = RpcServer::new(system.clone(), RpcServerConfig::default());
    let handlers = RpcServerBlockchain::register_handlers();
    let handler = find_handler(&handlers, "getblock");

    let block = make_ledger_block(
        &system.context().store_cache(),
        1,
        vec![make_transaction(2)],
    );
    let mut store = system.context().store_snapshot_cache();
    store_block(&mut store, &block);

    let params = [Value::Number(1u32.into()), Value::Bool(true)];
    let result = (handler.callback())(&server, &params).expect("get block verbose");
    let obj = result.as_object().expect("object");
    assert_eq!(
        obj.get("hash").and_then(Value::as_str).unwrap(),
        block.hash().to_string()
    );
    assert_eq!(
        obj.get("confirmations")
            .and_then(Value::as_u64)
            .unwrap_or_default(),
        1
    );
    let txs = obj.get("tx").and_then(Value::as_array).expect("tx array");
    assert_eq!(txs.len(), 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn get_block_rejects_null_identifier() {
    let system = test_system();
    let server = RpcServer::new(system, RpcServerConfig::default());
    let handlers = RpcServerBlockchain::register_handlers();
    let handler = find_handler(&handlers, "getblock");

    let params = [Value::Null];
    let err = (handler.callback())(&server, &params).expect_err("null params");
    let rpc_error: RpcError = err.into();
    assert_eq!(rpc_error.code(), RpcError::invalid_params().code());
}

#[tokio::test(flavor = "multi_thread")]
async fn get_block_header_roundtrips() {
    let system = test_system();
    let server = RpcServer::new(system.clone(), RpcServerConfig::default());
    let handlers = RpcServerBlockchain::register_handlers();
    let handler = find_handler(&handlers, "getblockheader");

    let block = make_ledger_block(
        &system.context().store_cache(),
        1,
        vec![make_transaction(3)],
    );
    let mut store = system.context().store_snapshot_cache();
    store_block(&mut store, &block);

    let params = [Value::String(block.hash().to_string())];
    let result = (handler.callback())(&server, &params).expect("get block header");
    let bytes = Base64::decode(result.as_str().expect("base64")).expect("decode");
    let mut reader = MemoryReader::new(&bytes);
    let decoded = <Header as Serializable>::deserialize(&mut reader).expect("header");
    assert_eq!(decoded.index(), 1);

    let params = [Value::String(block.hash().to_string()), Value::Bool(true)];
    let result = (handler.callback())(&server, &params).expect("get block header verbose");
    let obj = result.as_object().expect("object");
    assert_eq!(
        obj.get("hash").and_then(Value::as_str).unwrap(),
        block.hash().to_string()
    );
    assert_eq!(
        obj.get("confirmations")
            .and_then(Value::as_u64)
            .unwrap_or_default(),
        1
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn get_block_header_rejects_null_identifier() {
    let system = test_system();
    let server = RpcServer::new(system, RpcServerConfig::default());
    let handlers = RpcServerBlockchain::register_handlers();
    let handler = find_handler(&handlers, "getblockheader");

    let params = [Value::Null];
    let err = (handler.callback())(&server, &params).expect_err("null params");
    let rpc_error: RpcError = err.into();
    assert_eq!(rpc_error.code(), RpcError::invalid_params().code());
}

#[tokio::test(flavor = "multi_thread")]
async fn get_contract_state_roundtrips_hash_and_id() {
    let system = test_system();
    let server = RpcServer::new(system.clone(), RpcServerConfig::default());
    let handlers = RpcServerBlockchain::register_handlers();
    let handler = find_handler(&handlers, "getcontractstate");

    let hash = UInt160::from_bytes(&[0x01u8; 20]).expect("hash");
    let contract = make_contract_state(42, hash, "TestContract");
    let mut store = system.context().store_snapshot_cache();
    store_contract_state(&mut store, &contract);

    let params = [Value::String(hash.to_string())];
    let result = (handler.callback())(&server, &params).expect("get contract");
    assert_eq!(result, contract_state_to_json(&contract));

    let params = [Value::Number(42i64.into())];
    let result = (handler.callback())(&server, &params).expect("get contract by id");
    assert_eq!(result, contract_state_to_json(&contract));
}

#[tokio::test(flavor = "multi_thread")]
async fn get_contract_state_roundtrips_native_name_and_id() {
    let settings = ProtocolSettings::default();
    let system = test_system_with(settings.clone());
    let server = RpcServer::new(system.clone(), RpcServerConfig::default());
    let handlers = RpcServerBlockchain::register_handlers();
    let handler = find_handler(&handlers, "getcontractstate");

    let registry = neo_native_contracts::native::composition::standard_registry();
    let contract = registry
        .get_by_name("ContractManagement")
        .expect("contract management");
    let state = contract
        .contract_state(&settings, 0)
        .expect("contract state");

    let mut store = system.context().store_snapshot_cache();
    store_contract_state(&mut store, &state);

    let params = [Value::Number(state.id.into())];
    let result_by_id = (handler.callback())(&server, &params).expect("get by id");

    let params = [Value::String("ContractManagement".to_string())];
    let result_by_name = (handler.callback())(&server, &params).expect("get by name");
    assert_eq!(result_by_id, result_by_name);
}

#[tokio::test(flavor = "multi_thread")]
async fn get_contract_state_resolves_native_case_insensitive() {
    let system = test_system();
    let server = RpcServer::new(system.clone(), RpcServerConfig::default());
    let handlers = RpcServerBlockchain::register_handlers();
    let handler = find_handler(&handlers, "getcontractstate");

    let registry = neo_native_contracts::native::composition::standard_registry();
    let gas_contract = registry.get_by_name("GasToken").expect("gas token");
    let gas_state = gas_contract
        .contract_state(system.settings(), 0)
        .expect("gas state");
    let gas_hash = gas_state.hash;

    let mut store = system.context().store_snapshot_cache();
    store_contract_state(&mut store, &gas_state);

    for name in ["gastoken", "GASTOKEN", "GasToken"] {
        let params = [Value::String(name.to_string())];
        let result = (handler.callback())(&server, &params).expect("get gas state");
        let obj = result.as_object().expect("object");
        assert_eq!(
            obj.get("hash").and_then(Value::as_str).unwrap_or_default(),
            gas_hash.to_string()
        );
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn get_contract_state_rejects_unknown_contract() {
    let system = test_system();
    let server = RpcServer::new(system, RpcServerConfig::default());
    let handlers = RpcServerBlockchain::register_handlers();
    let handler = find_handler(&handlers, "getcontractstate");

    let params = [Value::String(
        UInt160::from_bytes(&[0x22u8; 20])
            .expect("hash")
            .to_string(),
    )];
    let err = (handler.callback())(&server, &params).expect_err("unknown contract");
    let rpc_error: RpcError = err.into();
    assert_eq!(rpc_error.code(), RpcError::unknown_contract().code());
}

#[tokio::test(flavor = "multi_thread")]
async fn get_contract_state_rejects_invalid_identifier() {
    let system = test_system();
    let server = RpcServer::new(system, RpcServerConfig::default());
    let handlers = RpcServerBlockchain::register_handlers();
    let handler = find_handler(&handlers, "getcontractstate");

    let params = [Value::String("0xInvalidHashString".to_string())];
    let err = (handler.callback())(&server, &params).expect_err("invalid hash");
    let rpc_error: RpcError = err.into();
    assert_eq!(rpc_error.code(), RpcError::invalid_params().code());

    let params = [Value::String("InvalidContractName".to_string())];
    let err = (handler.callback())(&server, &params).expect_err("invalid name");
    let rpc_error: RpcError = err.into();
    assert_eq!(rpc_error.code(), RpcError::invalid_params().code());
}

#[tokio::test(flavor = "multi_thread")]
async fn get_contract_state_rejects_null_identifier() {
    let system = test_system();
    let server = RpcServer::new(system, RpcServerConfig::default());
    let handlers = RpcServerBlockchain::register_handlers();
    let handler = find_handler(&handlers, "getcontractstate");

    let params = [Value::Null];
    let err = (handler.callback())(&server, &params).expect_err("null params");
    let rpc_error: RpcError = err.into();
    assert_eq!(rpc_error.code(), RpcError::invalid_params().code());
}

#[tokio::test(flavor = "multi_thread")]
async fn get_raw_transaction_from_mempool() {
    let settings = ProtocolSettings::default();
    let system = test_system_with(settings.clone());
    let server = RpcServer::new(system.clone(), RpcServerConfig::default());
    let handlers = RpcServerBlockchain::register_handlers();
    let handler = find_handler(&handlers, "getrawtransaction");

    let keypair = KeyPair::from_private_key(&[0x21u8; 32]).expect("keypair");
    let account = keypair.get_script_hash();
    let mut store = system.context().store_snapshot_cache();
    mint_gas(
        &mut store,
        &settings,
        account,
        BigInt::from(50_0000_0000i64),
    );
    store.commit();

    let tx = build_signed_transaction(&settings, &keypair, 1, 0);
    let pool = system.mempool();
    {
        let mut pool = pool.lock();
        assert_eq!(
            pool.try_add(tx.clone(), store.data_cache(), &settings),
            VerifyResult::Succeed
        );
    }

    let params = [Value::String(tx.hash().to_string()), Value::Bool(false)];
    let result = (handler.callback())(&server, &params).expect("get raw tx");
    let bytes = Base64::decode(result.as_str().expect("base64")).expect("decode");
    let mut reader = MemoryReader::new(&bytes);
    let decoded = <Transaction as Serializable>::deserialize(&mut reader).expect("tx");
    assert_eq!(decoded.hash(), tx.hash());

    let params = [Value::String(tx.hash().to_string()), Value::Bool(true)];
    let result = (handler.callback())(&server, &params).expect("get raw tx verbose");
    let obj = result.as_object().expect("object");
    assert_eq!(
        obj.get("hash").and_then(Value::as_str).unwrap_or_default(),
        tx.hash().to_string()
    );
    assert!(obj.get("blockhash").is_none());
    assert!(obj.get("sysfee").is_some());
    assert!(obj.get("netfee").is_some());
}

#[tokio::test(flavor = "multi_thread")]
async fn get_raw_transaction_confirmed_in_block() {
    let system = test_system();
    let server = RpcServer::new(system.clone(), RpcServerConfig::default());
    let handlers = RpcServerBlockchain::register_handlers();
    let handler = find_handler(&handlers, "getrawtransaction");

    let tx = make_transaction(7);
    let block = make_ledger_block(&system.context().store_cache(), 1, vec![tx.clone()]);
    let block_hash = block.hash();
    let mut store = system.context().store_snapshot_cache();
    store_block(&mut store, &block);

    let params = [Value::String(tx.hash().to_string()), Value::Bool(false)];
    let result = (handler.callback())(&server, &params).expect("get raw tx");
    let bytes = Base64::decode(result.as_str().expect("base64")).expect("decode");
    let mut reader = MemoryReader::new(&bytes);
    let decoded = <Transaction as Serializable>::deserialize(&mut reader).expect("tx");
    assert_eq!(decoded.hash(), tx.hash());

    let params = [Value::String(tx.hash().to_string()), Value::Bool(true)];
    let result = (handler.callback())(&server, &params).expect("get raw tx verbose");
    let obj = result.as_object().expect("object");
    assert_eq!(
        obj.get("blockhash")
            .and_then(Value::as_str)
            .unwrap_or_default(),
        block_hash.to_string()
    );
    assert_eq!(
        obj.get("confirmations")
            .and_then(Value::as_u64)
            .unwrap_or_default(),
        1
    );
    assert_eq!(
        obj.get("blocktime")
            .and_then(Value::as_u64)
            .unwrap_or_default(),
        1
    );
    assert!(obj.get("sysfee").is_some());
    assert!(obj.get("netfee").is_some());
}

#[tokio::test(flavor = "multi_thread")]
async fn get_raw_transaction_rejects_unknown_hash() {
    let system = test_system();
    let server = RpcServer::new(system, RpcServerConfig::default());
    let handlers = RpcServerBlockchain::register_handlers();
    let handler = find_handler(&handlers, "getrawtransaction");

    let params = [Value::String(UInt256::from([0x99u8; 32]).to_string())];
    let err = (handler.callback())(&server, &params).expect_err("unknown tx");
    let rpc_error: RpcError = err.into();
    assert_eq!(rpc_error.code(), RpcError::unknown_transaction().code());
}

#[tokio::test(flavor = "multi_thread")]
async fn get_raw_transaction_rejects_null_identifier() {
    let system = test_system();
    let server = RpcServer::new(system, RpcServerConfig::default());
    let handlers = RpcServerBlockchain::register_handlers();
    let handler = find_handler(&handlers, "getrawtransaction");

    let params = [Value::Null];
    let err = (handler.callback())(&server, &params).expect_err("null params");
    let rpc_error: RpcError = err.into();
    assert_eq!(rpc_error.code(), RpcError::invalid_params().code());
}

#[tokio::test(flavor = "multi_thread")]
async fn get_storage_roundtrips_value() {
    let system = test_system();
    let server = RpcServer::new(system.clone(), RpcServerConfig::default());
    let handlers = RpcServerBlockchain::register_handlers();
    let handler = find_handler(&handlers, "getstorage");

    let hash = UInt160::from_bytes(&[0x10u8; 20]).expect("hash");
    let contract = make_contract_state(100, hash, "StorageTest");
    let mut store = system.context().store_snapshot_cache();
    store_contract_state(&mut store, &contract);
    store_storage_item(&mut store, contract.id, &[0x01], &[0x02]);

    let key_b64 = Base64::encode([0x01u8]);
    let params = [Value::String(hash.to_string()), Value::String(key_b64)];
    let result = (handler.callback())(&server, &params).expect("get storage");
    assert_eq!(
        result.as_str().unwrap_or_default(),
        Base64::encode([0x02u8])
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn get_storage_accepts_native_contract_name() {
    let system = test_system();
    let server = RpcServer::new(system.clone(), RpcServerConfig::default());
    let handlers = RpcServerBlockchain::register_handlers();
    let handler = find_handler(&handlers, "getstorage");

    let registry = neo_native_contracts::native::composition::standard_registry();
    let gas_contract = registry.get_by_name("GasToken").expect("gas token");
    let gas_state = gas_contract
        .contract_state(system.settings(), 0)
        .expect("gas state");

    let mut store = system.context().store_snapshot_cache();
    store_contract_state(&mut store, &gas_state);
    store_storage_item(&mut store, gas_state.id, &[0x01], &[0x02]);

    let key_b64 = Base64::encode([0x01u8]);
    let params = [
        Value::String("GasToken".to_string()),
        Value::String(key_b64),
    ];
    let result = (handler.callback())(&server, &params).expect("get storage");
    assert_eq!(
        result.as_str().unwrap_or_default(),
        Base64::encode([0x02u8])
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn find_storage_accepts_native_contract_name() {
    let system = test_system();
    let server = RpcServer::new(system.clone(), RpcServerConfig::default());
    let handlers = RpcServerBlockchain::register_handlers();
    let handler = find_handler(&handlers, "findstorage");

    let registry = neo_native_contracts::native::composition::standard_registry();
    let gas_contract = registry.get_by_name("GasToken").expect("gas token");
    let gas_state = gas_contract
        .contract_state(system.settings(), 0)
        .expect("gas state");

    let mut store = system.context().store_snapshot_cache();
    store_contract_state(&mut store, &gas_state);
    store_storage_item(&mut store, gas_state.id, &[0x01], &[0x02]);

    let key_b64 = Base64::encode([0x01u8]);
    let params = [
        Value::String("GasToken".to_string()),
        Value::String(key_b64),
    ];
    let result = (handler.callback())(&server, &params).expect("find storage");
    let obj = result.as_object().expect("object");
    let results = obj
        .get("results")
        .and_then(Value::as_array)
        .expect("results");
    let first = results.first().and_then(Value::as_object).expect("entry");
    assert_eq!(
        first
            .get("value")
            .and_then(Value::as_str)
            .unwrap_or_default(),
        Base64::encode([0x02u8])
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn get_storage_rejects_unknown_contract_or_key() {
    let system = test_system();
    let server = RpcServer::new(system.clone(), RpcServerConfig::default());
    let handlers = RpcServerBlockchain::register_handlers();
    let handler = find_handler(&handlers, "getstorage");

    let params = [
        Value::String(
            UInt160::from_bytes(&[0x11u8; 20])
                .expect("hash")
                .to_string(),
        ),
        Value::String(Base64::encode([0x01u8])),
    ];
    let err = (handler.callback())(&server, &params).expect_err("unknown contract");
    let rpc_error: RpcError = err.into();
    assert_eq!(rpc_error.code(), RpcError::unknown_contract().code());

    let hash = UInt160::from_bytes(&[0x12u8; 20]).expect("hash");
    let contract = make_contract_state(101, hash, "StorageTest2");
    let mut store = system.context().store_snapshot_cache();
    store_contract_state(&mut store, &contract);

    let params = [
        Value::String(hash.to_string()),
        Value::String(Base64::encode([0x01u8])),
    ];
    let err = (handler.callback())(&server, &params).expect_err("unknown storage item");
    let rpc_error: RpcError = err.into();
    assert_eq!(rpc_error.code(), RpcError::unknown_storage_item().code());
}
