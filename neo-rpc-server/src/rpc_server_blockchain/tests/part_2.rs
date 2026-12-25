#![allow(unused_imports)]

use super::super::*;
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

#[tokio::test(flavor = "multi_thread")]
async fn get_storage_rejects_null_params() {
    let system = test_system();
    let server = RpcServer::new(system, RpcServerConfig::default());
    let handlers = RpcServerBlockchain::register_handlers();
    let handler = find_handler(&handlers, "getstorage");

    let params = [Value::Null, Value::String(Base64::encode([0x01u8]))];
    let err = (handler.callback())(&server, &params).expect_err("null contract");
    let rpc_error: RpcError = err;
    assert_eq!(rpc_error.code(), RpcError::invalid_params().code());

    let params = [
        Value::String(
            UInt160::from_bytes(&[0x13u8; 20])
                .expect("hash")
                .to_string(),
        ),
        Value::Null,
    ];
    let err = (handler.callback())(&server, &params).expect_err("null key");
    let rpc_error: RpcError = err;
    assert_eq!(rpc_error.code(), RpcError::invalid_params().code());
}

#[tokio::test(flavor = "multi_thread")]
async fn find_storage_paginates_results() {
    let system = test_system();
    let config = RpcServerConfig {
        find_storage_page_size: 10,
        ..Default::default()
    };
    let server = RpcServer::new(system.clone(), config);
    let handlers = RpcServerBlockchain::register_handlers();
    let handler = find_handler(&handlers, "findstorage");

    let hash = UInt160::from_bytes(&[0x20u8; 20]).expect("hash");
    let contract = make_contract_state(200, hash, "FindStorage");
    let mut store = system.context().store_snapshot_cache();
    store_contract_state(&mut store, &contract);

    let page_size = server.settings().find_storage_page_size;
    let total_items = page_size + 5;
    for i in 0..total_items {
        let key = vec![0xAA, i as u8];
        let value = vec![i as u8];
        store.add(
            StorageKey::new(contract.id, key),
            StorageItem::from_bytes(value),
        );
    }
    store.commit();

    let prefix = Base64::encode([0xAAu8]);
    let params = [
        Value::String(hash.to_string()),
        Value::String(prefix.clone()),
    ];
    let result = (handler.callback())(&server, &params).expect("find storage page1");
    let obj = result.as_object().expect("object");
    assert!(
        obj.get("truncated")
            .and_then(Value::as_bool)
            .unwrap_or(false)
    );
    let page1_results = obj
        .get("results")
        .and_then(Value::as_array)
        .expect("page1 results");
    assert_eq!(page1_results.len(), page_size);
    let next = obj
        .get("next")
        .and_then(Value::as_str)
        .expect("next cursor");
    let expected_last_key = page1_results
        .last()
        .and_then(|v| v.get("key"))
        .and_then(Value::as_str)
        .expect("last key");
    assert_eq!(next, expected_last_key);

    let params = [
        Value::String(hash.to_string()),
        Value::String(prefix),
        Value::String(next.to_string()),
    ];
    let result = (handler.callback())(&server, &params).expect("find storage page2");
    let obj = result.as_object().expect("object");
    assert!(
        !obj.get("truncated")
            .and_then(Value::as_bool)
            .unwrap_or(true)
    );
    let page2_results = obj
        .get("results")
        .and_then(Value::as_array)
        .expect("page2 results");
    assert_eq!(page2_results.len(), 5);
    assert!(
        page2_results
            .iter()
            .all(|item| item.get("key").and_then(Value::as_str) != Some(next)),
        "exclusive cursor must not repeat last key from page1"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn find_storage_returns_empty_page_at_end() {
    let system = test_system();
    let server = RpcServer::new(system.clone(), RpcServerConfig::default());
    let handlers = RpcServerBlockchain::register_handlers();
    let handler = find_handler(&handlers, "findstorage");

    let hash = UInt160::from_bytes(&[0x21u8; 20]).expect("hash");
    let contract = make_contract_state(201, hash, "FindStorageEnd");
    let mut store = system.context().store_snapshot_cache();
    store_contract_state(&mut store, &contract);

    let prefix = [0xBBu8];
    for i in 0..3u8 {
        let key = vec![prefix[0], i];
        let value = vec![i];
        store.add(
            StorageKey::new(contract.id, key),
            StorageItem::from_bytes(value),
        );
    }
    store.commit();

    let prefix_b64 = Base64::encode(prefix);
    let params = [
        Value::String(hash.to_string()),
        Value::String(prefix_b64.clone()),
        Value::Null,
    ];
    let result = (handler.callback())(&server, &params).expect("find storage page1");
    let obj = result.as_object().expect("object");
    assert!(
        !obj.get("truncated")
            .and_then(Value::as_bool)
            .unwrap_or(true)
    );
    let results = obj
        .get("results")
        .and_then(Value::as_array)
        .expect("results");
    assert_eq!(results.len(), 3);
    let next = obj
        .get("next")
        .and_then(Value::as_str)
        .expect("next cursor");
    assert_eq!(next, Base64::encode([0xBBu8, 2]));

    let params = [
        Value::String(hash.to_string()),
        Value::String(prefix_b64),
        Value::String(next.to_string()),
    ];
    let result = (handler.callback())(&server, &params).expect("find storage page2");
    let obj = result.as_object().expect("object");
    assert!(
        !obj.get("truncated")
            .and_then(Value::as_bool)
            .unwrap_or(true)
    );
    let results = obj
        .get("results")
        .and_then(Value::as_array)
        .expect("results");
    assert!(results.is_empty());
    let next_end = obj
        .get("next")
        .and_then(Value::as_str)
        .expect("next cursor");
    assert_eq!(next_end, next);
}

#[tokio::test(flavor = "multi_thread")]
async fn find_storage_stops_at_contract_and_prefix_boundaries() {
    let system = test_system();
    let config = RpcServerConfig {
        find_storage_page_size: 2,
        ..Default::default()
    };
    let server = RpcServer::new(system.clone(), config);
    let handlers = RpcServerBlockchain::register_handlers();
    let handler = find_handler(&handlers, "findstorage");

    let target_hash = UInt160::from_bytes(&[0x22u8; 20]).expect("target hash");
    let target_contract = make_contract_state(300, target_hash, "FindTarget");
    let neighbor_hash = UInt160::from_bytes(&[0x23u8; 20]).expect("neighbor hash");
    let neighbor_contract = make_contract_state(301, neighbor_hash, "FindNeighbor");

    let mut store = system.context().store_snapshot_cache();
    store_contract_state(&mut store, &target_contract);
    store_contract_state(&mut store, &neighbor_contract);
    store.add(
        StorageKey::new(target_contract.id, vec![0x10, 0x01]),
        StorageItem::from_bytes(vec![1]),
    );
    store.add(
        StorageKey::new(target_contract.id, vec![0x10, 0x02]),
        StorageItem::from_bytes(vec![2]),
    );
    // Different prefix on the same contract and same prefix on neighbor contract
    // must never be included or mark truncated=true.
    store.add(
        StorageKey::new(target_contract.id, vec![0x11, 0x00]),
        StorageItem::from_bytes(vec![3]),
    );
    store.add(
        StorageKey::new(neighbor_contract.id, vec![0x10, 0x00]),
        StorageItem::from_bytes(vec![4]),
    );
    store.commit();

    let params = [
        Value::String(target_hash.to_string()),
        Value::String(Base64::encode([0x10u8])),
    ];
    let result = (handler.callback())(&server, &params).expect("findstorage bounded");
    let obj = result.as_object().expect("object");
    assert_eq!(obj.get("truncated").and_then(Value::as_bool), Some(false));
    assert_eq!(
        obj.get("next").and_then(Value::as_str),
        Some(Base64::encode([0x10u8, 0x02]).as_str())
    );
    assert_eq!(
        obj.get("results").and_then(Value::as_array).map(Vec::len),
        Some(2)
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn find_storage_rejects_invalid_and_non_prefix_start() {
    let system = test_system();
    let server = RpcServer::new(system.clone(), RpcServerConfig::default());
    let handlers = RpcServerBlockchain::register_handlers();
    let handler = find_handler(&handlers, "findstorage");

    let hash = UInt160::from_bytes(&[0x24u8; 20]).expect("hash");
    let contract = make_contract_state(204, hash, "FindInvalidStart");
    let mut store = system.context().store_snapshot_cache();
    store_contract_state(&mut store, &contract);
    store.commit();

    // Non-prefix start cursor must fail with -32602.
    let err = (handler.callback())(
        &server,
        &[
            Value::String(hash.to_string()),
            Value::String(Base64::encode([0xAAu8])),
            Value::String(Base64::encode([0xBBu8, 0x01])),
        ],
    )
    .expect_err("non-prefix start");
    assert_eq!(err.code(), RpcError::invalid_params().code());

    // Integer offset instead of Base64 start key must fail with -32602.
    let err = (handler.callback())(
        &server,
        &[
            Value::String(hash.to_string()),
            Value::String(Base64::encode([0xAAu8])),
            Value::Number(0u64.into()),
        ],
    )
    .expect_err("numeric start");
    assert_eq!(err.code(), RpcError::invalid_params().code());

    // Invalid base64 cursor must fail with -32602.
    let err = (handler.callback())(
        &server,
        &[
            Value::String(hash.to_string()),
            Value::String(Base64::encode([0xAAu8])),
            Value::String("%%%not-base64%%%".to_string()),
        ],
    )
    .expect_err("bad base64 start");
    assert_eq!(err.code(), RpcError::invalid_params().code());
}

#[tokio::test(flavor = "multi_thread")]
async fn find_storage_rejects_null_params() {
    let system = test_system();
    let server = RpcServer::new(system, RpcServerConfig::default());
    let handlers = RpcServerBlockchain::register_handlers();
    let handler = find_handler(&handlers, "findstorage");

    let params = [
        Value::Null,
        Value::String(Base64::encode([0x01u8])),
        Value::Null,
    ];
    let err = (handler.callback())(&server, &params).expect_err("null contract");
    let rpc_error: RpcError = err;
    assert_eq!(rpc_error.code(), RpcError::invalid_params().code());

    let params = [
        Value::String(
            UInt160::from_bytes(&[0x30u8; 20])
                .expect("hash")
                .to_string(),
        ),
        Value::Null,
    ];
    let err = (handler.callback())(&server, &params).expect_err("null prefix");
    let rpc_error: RpcError = err;
    assert_eq!(rpc_error.code(), RpcError::invalid_params().code());
}

#[tokio::test(flavor = "multi_thread")]
async fn get_transaction_height_reports_confirmed_height() {
    let system = test_system();
    let server = RpcServer::new(system.clone(), RpcServerConfig::default());
    let handlers = RpcServerBlockchain::register_handlers();
    let handler = find_handler(&handlers, "gettransactionheight");

    let tx = make_transaction(9);
    let block = make_ledger_block(&system.context().store_cache(), 2, vec![tx.clone()]);
    let mut store = system.context().store_snapshot_cache();
    store_block(&mut store, &block);

    let params = [Value::String(tx.hash().to_string())];
    let result = (handler.callback())(&server, &params).expect("transaction height");
    assert_eq!(result.as_u64().unwrap_or_default(), 2);
}

#[tokio::test(flavor = "multi_thread")]
async fn get_transaction_height_rejects_mempool_transaction() {
    let settings = ProtocolSettings::default();
    let system = test_system_with(settings.clone());
    let server = RpcServer::new(system.clone(), RpcServerConfig::default());
    let handlers = RpcServerBlockchain::register_handlers();
    let handler = find_handler(&handlers, "gettransactionheight");

    let keypair = KeyPair::from_private_key(&[0x23u8; 32]).expect("keypair");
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

    let params = [Value::String(tx.hash().to_string())];
    let err = (handler.callback())(&server, &params).expect_err("mempool tx");
    let rpc_error: RpcError = err;
    assert_eq!(rpc_error.code(), RpcError::unknown_transaction().code());
}

#[tokio::test(flavor = "multi_thread")]
async fn get_transaction_height_rejects_unknown_transaction() {
    let system = test_system();
    let server = RpcServer::new(system, RpcServerConfig::default());
    let handlers = RpcServerBlockchain::register_handlers();
    let handler = find_handler(&handlers, "gettransactionheight");

    let params = [Value::String(UInt256::from([0x44u8; 32]).to_string())];
    let err = (handler.callback())(&server, &params).expect_err("unknown tx");
    let rpc_error: RpcError = err;
    assert_eq!(rpc_error.code(), RpcError::unknown_transaction().code());
}

#[tokio::test(flavor = "multi_thread")]
async fn get_transaction_height_rejects_null_identifier() {
    let system = test_system();
    let server = RpcServer::new(system, RpcServerConfig::default());
    let handlers = RpcServerBlockchain::register_handlers();
    let handler = find_handler(&handlers, "gettransactionheight");

    let params = [Value::Null];
    let err = (handler.callback())(&server, &params).expect_err("null params");
    let rpc_error: RpcError = err;
    assert_eq!(rpc_error.code(), RpcError::invalid_params().code());
}

#[tokio::test(flavor = "multi_thread")]
async fn get_next_block_validators_returns_standby() {
    let settings = ProtocolSettings::default();
    let system = test_system_with(settings.clone());
    let server = RpcServer::new(system, RpcServerConfig::default());
    let handlers = RpcServerBlockchain::register_handlers();
    let handler = find_handler(&handlers, "getnextblockvalidators");

    let result = (handler.callback())(&server, &[]).expect("validators");
    let array = result.as_array().expect("array");
    assert_eq!(array.len(), settings.validators_count as usize);
    let expected: std::collections::HashSet<String> = settings
        .standby_validators()
        .into_iter()
        .map(|validator| Hex::encode(validator.as_bytes()))
        .collect();
    let received: std::collections::HashSet<String> = array
        .iter()
        .filter_map(|item| {
            item.as_object()?
                .get("publickey")
                .and_then(Value::as_str)
                .map(std::string::ToString::to_string)
        })
        .collect();
    assert_eq!(expected, received);
}

#[tokio::test(flavor = "multi_thread")]
async fn get_next_block_validators_reports_candidate_votes() {
    let settings = settings_with_standby_committee(1);
    let system = test_system_with(settings.clone());
    let server = RpcServer::new(system.clone(), RpcServerConfig::default());
    let handlers = RpcServerBlockchain::register_handlers();
    let handler = find_handler(&handlers, "getnextblockvalidators");

    let candidate = settings
        .standby_committee
        .first()
        .expect("committee")
        .clone();
    let mut store = system.context().store_snapshot_cache();
    store_candidate_state(&mut store, &candidate, true, BigInt::from(42));

    let result = (handler.callback())(&server, &[]).expect("validators");
    let array = result.as_array().expect("array");
    let key = Hex::encode(candidate.as_bytes());
    let entry = array
        .iter()
        .find_map(|item| {
            let obj = item.as_object()?;
            let public_key = obj.get("publickey")?.as_str()?;
            (public_key == key).then_some(obj)
        })
        .expect("candidate entry");
    assert_eq!(entry.get("votes").and_then(Value::as_i64), Some(42));
}

#[tokio::test(flavor = "multi_thread")]
async fn get_next_block_validators_reports_unregistered_as_negative_one() {
    let settings = settings_with_standby_committee(1);
    let system = test_system_with(settings.clone());
    let server = RpcServer::new(system.clone(), RpcServerConfig::default());
    let handlers = RpcServerBlockchain::register_handlers();
    let handler = find_handler(&handlers, "getnextblockvalidators");

    let candidate = settings
        .standby_committee
        .first()
        .expect("committee")
        .clone();
    let mut store = system.context().store_snapshot_cache();
    store_candidate_state(&mut store, &candidate, false, BigInt::from(11));

    let result = (handler.callback())(&server, &[]).expect("validators");
    let array = result.as_array().expect("array");
    let key = Hex::encode(candidate.as_bytes());
    let entry = array
        .iter()
        .find_map(|item| {
            let obj = item.as_object()?;
            let public_key = obj.get("publickey")?.as_str()?;
            (public_key == key).then_some(obj)
        })
        .expect("candidate entry");
    assert_eq!(entry.get("votes").and_then(Value::as_i64), Some(-1));
}

#[tokio::test(flavor = "multi_thread")]
async fn get_candidates_reports_registered_candidate() {
    let settings = settings_with_standby_committee(1);
    let system = test_system_with(settings.clone());
    let server = RpcServer::new(system.clone(), RpcServerConfig::default());
    let handlers = RpcServerBlockchain::register_handlers();
    let handler = find_handler(&handlers, "getcandidates");

    let candidate = settings
        .standby_committee
        .first()
        .expect("committee")
        .clone();
    let mut store = system.context().store_snapshot_cache();
    store_candidate_state(&mut store, &candidate, true, BigInt::from(10_000));

    let result = (handler.callback())(&server, &[]).expect("candidates");
    let array = result.as_array().expect("array");
    let key = Hex::encode(candidate.as_bytes());
    let entry = array
        .iter()
        .find_map(|item| {
            let obj = item.as_object()?;
            let public_key = obj.get("publickey")?.as_str()?;
            (public_key == key).then_some(obj)
        })
        .expect("candidate entry");
    assert_eq!(
        entry
            .get("votes")
            .and_then(Value::as_str)
            .unwrap_or_default(),
        "10000"
    );
    assert!(
        entry
            .get("active")
            .and_then(Value::as_bool)
            .unwrap_or(false)
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn get_candidates_skips_blocked_and_unregistered() {
    let settings = settings_with_standby_committee(3);
    let system = test_system_with(settings.clone());
    let server = RpcServer::new(system.clone(), RpcServerConfig::default());
    let handlers = RpcServerBlockchain::register_handlers();
    let handler = find_handler(&handlers, "getcandidates");

    let candidate_active = settings
        .standby_committee
        .first()
        .expect("candidate")
        .clone();
    let candidate_blocked = settings
        .standby_committee
        .get(1)
        .expect("candidate")
        .clone();
    let candidate_unregistered = settings
        .standby_committee
        .get(2)
        .expect("candidate")
        .clone();

    let blocked_account =
        neo_execution::contract::Contract::create_signature_contract(candidate_blocked.clone())
            .script_hash();
    let mut store = system.context().store_snapshot_cache();
    store_candidate_state(&mut store, &candidate_active, true, BigInt::from(7));
    store_candidate_state(&mut store, &candidate_blocked, true, BigInt::from(9));
    store_candidate_state(&mut store, &candidate_unregistered, false, BigInt::from(11));
    store_blocked_account(&mut store, &blocked_account);

    let result = (handler.callback())(&server, &[]).expect("candidates");
    let array = result.as_array().expect("array");
    let keys: std::collections::HashSet<String> = array
        .iter()
        .filter_map(|item| {
            item.as_object()?
                .get("publickey")
                .and_then(Value::as_str)
                .map(std::string::ToString::to_string)
        })
        .collect();

    assert!(keys.contains(&Hex::encode(candidate_active.as_bytes())));
    assert!(!keys.contains(&Hex::encode(candidate_blocked.as_bytes())));
    assert!(!keys.contains(&Hex::encode(candidate_unregistered.as_bytes())));
}

#[tokio::test(flavor = "multi_thread")]
async fn get_candidates_empty_vm_stack_precedes_validator_lookup() {
    let mut settings = ProtocolSettings::mainnet();
    settings.seed_list.clear();
    let system = test_system_with(settings.clone());
    let server = RpcServer::new(system.clone(), RpcServerConfig::default());
    let handlers = RpcServerBlockchain::register_handlers();
    let handler = find_handler(&handlers, "getcandidates");

    let candidate = settings
        .standby_committee
        .first()
        .expect("candidate")
        .clone();
    let bytes = serialize_test_stack_value(&StackValue::ByteString(vec![0x01]));
    let mut store = system.context().store_snapshot_cache();
    store_candidate_state_raw(&mut store, &candidate, bytes);

    // C# v3.11.6 returns [] for a FAULT without a result, even if the
    // committee is also unavailable.
    assert_eq!((handler.callback())(&server, &[]).unwrap(), json!([]));
    assert!(server.candidates.read().is_none());
    store
        .try_delete(StorageKey::create(NeoToken::ID, 0x0e))
        .unwrap();
    store.try_commit().unwrap();
    assert_eq!((handler.callback())(&server, &[]).unwrap(), json!([]));
}

#[tokio::test(flavor = "multi_thread")]
async fn get_candidates_empty_array_requires_validators() {
    let mut settings = ProtocolSettings::testnet();
    settings.seed_list.clear();
    let system = test_system_with(settings);
    let server = RpcServer::new(system.clone(), RpcServerConfig::default());
    let handlers = RpcServerBlockchain::register_handlers();
    let handler = find_handler(&handlers, "getcandidates");
    assert_eq!((handler.callback())(&server, &[]).unwrap(), json!([]));

    let mut store = system.context().store_snapshot_cache();
    store
        .try_delete(StorageKey::create(NeoToken::ID, 0x0e))
        .unwrap();
    store.try_commit().unwrap();
    let err = (handler.callback())(&server, &[]).expect_err("missing committee");
    assert_eq!(err.code(), RpcError::internal_server_error().code());
    assert_eq!(err.data(), Some("Can't get next block validators"));
}

#[tokio::test(flavor = "multi_thread")]
async fn get_candidates_observes_invoke_budget_and_same_height_updates() {
    // Measured with v3.11.6 ApplicationEngine.Run at genesis on both networks.
    const COST: i64 = 126_813_180;
    for mut settings in [ProtocolSettings::mainnet(), ProtocolSettings::testnet()] {
        settings.seed_list.clear();
        let candidate = settings.standby_committee[0].clone();
        let system = test_system_with(settings);
        let mut server = RpcServer::new(system.clone(), RpcServerConfig::default());
        let handlers = RpcServerBlockchain::register_handlers();
        let handler = find_handler(&handlers, "getcandidates");
        let mut store = system.context().store_snapshot_cache();
        store_candidate_state(&mut store, &candidate, true, BigInt::from(7));
        for gas in [COST, COST - 1, COST + 1, 0, COST] {
            server.update_settings(RpcServerConfig {
                max_gas_invoke: gas,
                ..Default::default()
            });
            let result = (handler.callback())(&server, &[]).unwrap();
            if gas < COST {
                assert_eq!(result, json!([]), "gas {gas}");
            } else {
                assert_eq!(result[0]["votes"], "7", "gas {gas}");
            }
        }
        store_candidate_state(&mut store, &candidate, true, BigInt::from(9));
        assert_eq!((handler.callback())(&server, &[]).unwrap()[0]["votes"], "9");
        let cached = server.candidates.read().clone().unwrap();
        assert_eq!((handler.callback())(&server, &[]).unwrap()[0]["votes"], "9");
        assert!(Arc::ptr_eq(
            &cached,
            server.candidates.read().as_ref().unwrap()
        ));

        store_blocked_account(&mut store, &NeoToken::contract_hash());
        assert_eq!((handler.callback())(&server, &[]).unwrap(), json!([]));
        assert!(Arc::ptr_eq(
            &cached,
            server.candidates.read().as_ref().unwrap()
        ));
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn get_candidates_raw_matches_value_json_and_shares_cache() {
    for mut settings in [ProtocolSettings::mainnet(), ProtocolSettings::testnet()] {
        settings.seed_list.clear();
        let candidate = settings.standby_committee[0].clone();
        let system = test_system_with(settings);
        let server = RpcServer::new(system.clone(), RpcServerConfig::default());
        let handlers = RpcServerBlockchain::register_handlers();
        let handler = find_handler(&handlers, "getcandidates");
        let raw_cb = handler
            .raw_callback()
            .expect("getcandidates should expose a raw JSON callback");

        let mut store = system.context().store_snapshot_cache();
        store_candidate_state(&mut store, &candidate, true, BigInt::from(42));

        let raw_cold = raw_cb(&server, &[]).expect("raw cold");
        let cached = server.candidates.read().clone().expect("cached entry");
        let raw_warm = raw_cb(&server, &[]).expect("raw warm");
        assert_eq!(raw_cold, raw_warm);
        assert!(Arc::ptr_eq(
            &cached,
            server.candidates.read().as_ref().unwrap()
        ));

        let val_warm = (handler.callback())(&server, &[]).expect("value warm");
        assert_eq!(raw_cold, serde_json::to_vec(&val_warm).unwrap());
        assert_eq!(val_warm[0]["votes"], "42");
        assert_eq!(val_warm[0]["active"], Value::Bool(true));
        assert!(Arc::ptr_eq(
            &cached,
            server.candidates.read().as_ref().unwrap()
        ));

        // Update candidate at same height -> new pinned view invalidates candidates
        // while keeping the byte-verified NeoToken deployment cached.
        store_candidate_state(&mut store, &candidate, true, BigInt::from(99));
        let raw_updated = raw_cb(&server, &[]).expect("raw updated");
        let parsed: Value = serde_json::from_slice(&raw_updated).unwrap();
        assert_eq!(parsed[0]["votes"], "99");
        assert!(!Arc::ptr_eq(
            &cached,
            server.candidates.read().as_ref().unwrap()
        ));
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn get_committee_returns_snapshot_members() {
    // A non-empty standby list is required: `store_committee` persists exactly
    // these members, and an empty array would deserialize back as
    // "committee cache empty" (the production decode rejects empty caches).
    let settings = settings_with_standby_committee(1);
    let system = test_system_with(settings.clone());
    let server = RpcServer::new(system.clone(), RpcServerConfig::default());
    let handlers = RpcServerBlockchain::register_handlers();
    let handler = find_handler(&handlers, "getcommittee");

    let mut store = system.context().store_snapshot_cache();
    store_committee(&mut store, &settings.standby_committee);

    let result = (handler.callback())(&server, &[]).expect("committee");
    let array = result.as_array().expect("array");
    assert_eq!(array.len(), settings.standby_committee.len());
    let expected = Hex::encode(settings.standby_committee[0].as_bytes());
    assert_eq!(array[0].as_str().unwrap_or_default(), expected);
}

#[tokio::test(flavor = "multi_thread")]
async fn get_native_contracts_includes_gas_token() {
    let settings = ProtocolSettings::default();
    let system = test_system_with(settings.clone());
    let server = RpcServer::new(system.clone(), RpcServerConfig::default());
    let handlers = RpcServerBlockchain::register_handlers();
    let handler = find_handler(&handlers, "getnativecontracts");

    let registry = neo_execution::native::composition::standard_registry();
    let gas_contract = registry.get_by_name("GasToken").expect("gas token");
    let gas_state = gas_contract
        .contract_state(&settings, 0)
        .expect("gas state");
    let gas_hash = gas_state.hash;

    let mut store = system.context().store_snapshot_cache();
    store_contract_state(&mut store, &gas_state);

    let result = (handler.callback())(&server, &[]).expect("native contracts");
    let array = result.as_array().expect("array");
    let has_gas = array.iter().any(|entry| {
        entry
            .as_object()
            .and_then(|obj| obj.get("hash").and_then(Value::as_str))
            .is_some_and(|hash| hash == gas_hash.to_string())
    });
    assert!(has_gas);
}

#[tokio::test(flavor = "multi_thread")]
async fn get_native_contracts_returns_all_registered_states() {
    let settings = ProtocolSettings::default();
    let system = test_system_with(settings.clone());
    let server = RpcServer::new(system.clone(), RpcServerConfig::default());
    let handlers = RpcServerBlockchain::register_handlers();
    let handler = find_handler(&handlers, "getnativecontracts");

    let registry = neo_execution::native::composition::standard_registry();
    let store = system.context().store_cache();
    let mut expected = Vec::new();
    for contract in registry.contracts() {
        if let Some(state) =
            ContractManagement::get_contract_from_store_cache(&store, &contract.hash())
                .expect("contract read")
        {
            expected.push(contract_state_to_json(&state));
        }
    }

    let result = (handler.callback())(&server, &[]).expect("native contracts");
    let result_array = result.as_array().expect("array");
    assert_eq!(result_array.len(), expected.len());

    let expected_by_hash: HashMap<String, Value> = expected
        .into_iter()
        .map(|value| {
            let hash = value
                .as_object()
                .and_then(|obj| obj.get("hash").and_then(Value::as_str))
                .expect("hash present")
                .to_string();
            (hash, value)
        })
        .collect();

    for value in result_array {
        let hash = value
            .as_object()
            .and_then(|obj| obj.get("hash").and_then(Value::as_str))
            .expect("hash present");
        let expected_value = expected_by_hash
            .get(hash)
            .unwrap_or_else(|| panic!("missing expected contract {hash}"));
        assert_eq!(value, expected_value);
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn get_block_reports_unknown_block() {
    let system = test_system();
    let server = RpcServer::new(system.clone(), RpcServerConfig::default());
    let handlers = RpcServerBlockchain::register_handlers();
    let handler = find_handler(&handlers, "getblock");

    let block = make_ledger_block(
        &system.context().store_cache(),
        1,
        vec![make_transaction(5)],
    );
    let mut store = system.context().store_snapshot_cache();
    store_block(&mut store, &block);

    let params = [Value::Number(999u64.into())];
    let err = (handler.callback())(&server, &params).expect_err("unknown index");
    let rpc_error: RpcError = err;
    assert_eq!(rpc_error.code(), RpcError::unknown_block().code());

    let params = [Value::String(UInt256::from([0x55u8; 32]).to_string())];
    let err = (handler.callback())(&server, &params).expect_err("unknown hash");
    let rpc_error: RpcError = err;
    assert_eq!(rpc_error.code(), RpcError::unknown_block().code());
}

#[tokio::test(flavor = "multi_thread")]
async fn get_block_hash_rejects_unknown_height() {
    let system = test_system();
    let server = RpcServer::new(system.clone(), RpcServerConfig::default());
    let handlers = RpcServerBlockchain::register_handlers();
    let handler = find_handler(&handlers, "getblockhash");

    let block = make_ledger_block(
        &system.context().store_cache(),
        1,
        vec![make_transaction(6)],
    );
    let mut store = system.context().store_snapshot_cache();
    store_block(&mut store, &block);

    let params = [Value::Number(2u64.into())];
    let err = (handler.callback())(&server, &params).expect_err("unknown height");
    let rpc_error: RpcError = err;
    assert_eq!(rpc_error.code(), RpcError::unknown_height().code());
}

#[tokio::test(flavor = "multi_thread")]
async fn get_native_contracts_omits_inactive_hardfork_contracts() {
    let mut settings = ProtocolSettings::default();
    settings
        .hardforks
        .insert(neo_protocol::hardfork::Hardfork::HfFaun, 100);
    let system = test_system_with(settings);
    let server = RpcServer::new(system, RpcServerConfig::default());
    let handlers = RpcServerBlockchain::register_handlers();
    let handler = find_handler(&handlers, "getnativecontracts");

    let registry = neo_execution::native::composition::standard_registry();
    let treasury_hash = registry
        .get_by_name("Treasury")
        .expect("treasury contract")
        .hash()
        .to_string();

    let result = (handler.callback())(&server, &[]).expect("native contracts");
    let array = result.as_array().expect("array");
    assert!(
        !array.iter().any(|entry| {
            entry
                .get("hash")
                .and_then(Value::as_str)
                .is_some_and(|h| h == treasury_hash)
        }),
        "Treasury not yet persisted before HF_Faun must be omitted from getnativecontracts"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn get_native_contracts_raw_matches_value_and_invalidates_on_commit() {
    use neo_execution::native::{ContractManagement, NativeContract, NeoToken};
    use neo_primitives::codec::{BinaryWriter, Serializable};

    let system = test_system();
    let server = RpcServer::new(Arc::clone(&system), RpcServerConfig::default());
    let handlers = RpcServerBlockchain::register_handlers();
    let handler = find_handler(&handlers, "getnativecontracts");
    let raw_cb = handler
        .raw_callback()
        .expect("getnativecontracts registers raw callback");

    let raw_first = raw_cb(&server, &[]).expect("cold raw");
    let val_warm = (handler.callback())(&server, &[]).expect("warm value");
    assert_eq!(raw_first, serde_json::to_vec(&val_warm).unwrap());
    let raw_warm = raw_cb(&server, &[]).expect("warm raw");
    assert_eq!(raw_warm, raw_first);

    // Mutate NeoToken update_counter in storage and verify the pinned-view cache invalidates.
    let neo_hash = NeoToken::contract_hash();
    {
        let mut store = system.context().store_snapshot_cache();
        let mut state = ContractManagement::get_contract_from_store_cache(&store, &neo_hash)
            .expect("read neo")
            .expect("neo deployed");
        state.update_counter += 1;
        let mut w = BinaryWriter::new();
        state.serialize(&mut w).expect("serialize");
        let mut key = vec![8u8];
        key.extend_from_slice(&neo_hash.to_bytes());
        store.update(
            StorageKey::new(ContractManagement::ID, key),
            StorageItem::from_bytes(w.into_bytes()),
        );
        store.commit();
    }

    let raw_after = raw_cb(&server, &[]).expect("raw after commit");
    assert_ne!(raw_after, raw_first);
    let val_after = (handler.callback())(&server, &[]).expect("val after commit");
    assert_eq!(raw_after, serde_json::to_vec(&val_after).unwrap());
    let neo_entry = val_after
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["manifest"]["name"] == "NeoToken")
        .expect("NeoToken entry");
    assert_eq!(neo_entry["updatecounter"].as_u64(), Some(1));
}
