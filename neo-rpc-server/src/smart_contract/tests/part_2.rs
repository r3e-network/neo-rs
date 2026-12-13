#![allow(unused_imports)]

use super::super::*;
use super::*;
use crate::rpc_server_settings::RpcServerConfig;
use crate::session::Session;
use crate::test_support::{find_handler, test_system};
use neo_cryptography::Base64;
use neo_native_contracts::native::{ContractManagement, CryptoLib, NativeContract, NeoToken};
use neo_primitives::{ContractParameterType, FindOptions, TriggerType, UInt160, WitnessScope};
use neo_protocol::ProtocolSettings;
use neo_protocol::payloads::Signer;
use neo_protocol::payloads::transaction::Transaction;
use neo_protocol::witness::Witness;
use neo_smart_contract::StorageItemExt;
use neo_smart_contract::application_engine::ApplicationEngine;
use neo_smart_contract::contract::Contract;
use neo_smart_contract::contract_state::{ContractState, NefFile};
use neo_smart_contract::helper::Helper as ContractHelper;
use neo_smart_contract::iterators::{IteratorInterop, StorageIterator};
use neo_smart_contract::manifest::{
    ContractAbi, ContractManifest, ContractMethodDescriptor, ContractParameterDefinition,
};
use neo_storage::persistence::transaction::apply_tracked_items;
use neo_storage::{StorageItem, StorageKey};
use neo_system::NeoSystem;
use neo_vm::stack_item::InteropInterface as VmInteropInterface;
use neo_vm::{BinarySerializer, ExecutionEngineLimits, Interoperable, OpCode, ScriptBuilder};
use neo_wallets::helper::Helper as WalletHelper;
use neo_wallets::wallet::{Wallet, WalletError, WalletResult};
use neo_wallets::{KeyPair, StandardWalletAccount, WalletAccount};
use num_bigint::BigInt;
use serde_json::{Value, json};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

#[tokio::test(flavor = "multi_thread")]
async fn terminate_session_returns_false_for_expired_session() {
    let config = RpcServerConfig {
        session_enabled: true,
        session_expiration_time: 0,
        ..Default::default()
    };
    let server = make_server(config);
    let handlers = RpcServerSmartContract::register_handlers();
    let terminate = find_handler(&handlers, "terminatesession");

    let session = Session::new(
        server.system(),
        vec![OpCode::RET.byte()],
        None,
        None,
        100_000_000,
        None,
    )
    .expect("session");
    let session_id = server.store_session(session).expect("store session");

    let params = [Value::String(session_id.to_string())];
    let result = (terminate.callback())(&server, &params).expect("expired session returns false");
    assert_eq!(result, Value::Bool(false));
}

#[tokio::test(flavor = "multi_thread")]
async fn traverse_iterator_rejects_count_limit_exceeded() {
    let config = RpcServerConfig {
        session_enabled: true,
        max_iterator_result_items: 1,
        ..Default::default()
    };
    let server = make_server(config);
    let handlers = RpcServerSmartContract::register_handlers();
    let traverse = find_handler(&handlers, "traverseiterator");

    let params = [
        Value::String(uuid::Uuid::new_v4().to_string()),
        Value::String(uuid::Uuid::new_v4().to_string()),
        Value::Number(serde_json::Number::from(2)),
    ];
    let err = (traverse.callback())(&server, &params).expect_err("count limit");
    assert_eq!(err.code(), -32602);
}

#[tokio::test(flavor = "multi_thread")]
async fn traverse_iterator_rejects_invalid_count_params_with_stable_messages() {
    let config = RpcServerConfig {
        session_enabled: true,
        ..Default::default()
    };
    let server = make_server(config);
    let handlers = RpcServerSmartContract::register_handlers();
    let traverse = find_handler(&handlers, "traverseiterator");
    let session_id = Value::String(uuid::Uuid::new_v4().to_string());
    let iterator_id = Value::String(uuid::Uuid::new_v4().to_string());

    for count in [
        Value::String("1".to_string()),
        Value::Number(serde_json::Number::from(-1)),
        Value::Number(serde_json::Number::from(u64::from(u32::MAX) + 1)),
    ] {
        let params = [session_id.clone(), iterator_id.clone(), count];
        let err = (traverse.callback())(&server, &params).expect_err("invalid count");
        assert_invalid_params_data(&err, "traverseiterator expects integer parameter 3");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn traverse_iterator_returns_items_and_can_terminate_session() {
    let config = RpcServerConfig {
        session_enabled: true,
        max_iterator_result_items: 10,
        ..Default::default()
    };
    let server = make_server(config);
    let handlers = RpcServerSmartContract::register_handlers();
    let traverse = find_handler(&handlers, "traverseiterator");
    let terminate = find_handler(&handlers, "terminatesession");

    let session = Session::new(
        server.system(),
        vec![OpCode::RET.byte()],
        None,
        None,
        100_000_000,
        None,
    )
    .expect("session");

    let entries = vec![
        (
            StorageKey::new(1, vec![0x01]),
            StorageItem::from_bytes(vec![0xaa]),
        ),
        (
            StorageKey::new(1, vec![0x02]),
            StorageItem::from_bytes(vec![0xbb]),
        ),
    ];
    let iterator = StorageIterator::new(entries, 0, FindOptions::None);
    let iterator_id = {
        let mut engine = session.engine_mut();
        engine
            .store_storage_iterator(iterator)
            .expect("store iterator")
    };
    let interop = Arc::new(IteratorInterop::new(iterator_id)) as Arc<dyn VmInteropInterface>;
    let iterator_uuid = session
        .register_iterator_interface(&interop)
        .expect("iterator uuid");

    let session_id = server.store_session(session).expect("store session");
    let params = [
        Value::String(session_id.to_string()),
        Value::String(iterator_uuid.to_string()),
        Value::Number(serde_json::Number::from(10)),
    ];
    let result = (traverse.callback())(&server, &params).expect("traverse result");

    let items = result.as_array().expect("array");
    assert_eq!(items.len(), 2);
    for (index, expected_key, expected_value) in [
        (0usize, vec![0x01u8], vec![0xaau8]),
        (1usize, vec![0x02u8], vec![0xbbu8]),
    ] {
        let entry = items[index].as_object().expect("entry object");
        assert_eq!(entry.get("type").and_then(Value::as_str), Some("Struct"));
        let values = entry
            .get("value")
            .and_then(Value::as_array)
            .expect("value array");
        let key_bytes = values
            .first()
            .and_then(|item| item.get("value"))
            .and_then(Value::as_str)
            .map(|s| Base64::decode(s).expect("base64 key"))
            .expect("key bytes");
        let value_bytes = values
            .get(1)
            .and_then(|item| item.get("value"))
            .and_then(Value::as_str)
            .map(|s| Base64::decode(s).expect("base64 value"))
            .expect("value bytes");
        assert_eq!(key_bytes, expected_key);
        assert_eq!(value_bytes, expected_value);
    }

    let tail = (traverse.callback())(&server, &params).expect("traverse tail");
    assert!(tail.as_array().expect("array").is_empty());

    let terminate_result =
        (terminate.callback())(&server, &[Value::String(session_id.to_string())])
            .expect("terminate session");
    assert_eq!(terminate_result, Value::Bool(true));

    let repeated = (terminate.callback())(&server, &[Value::String(session_id.to_string())])
        .expect("repeated termination returns false");
    assert_eq!(repeated, Value::Bool(false));

    let err = (traverse.callback())(&server, &params).expect_err("unknown session");
    assert_eq!(err.code(), -107);
}

#[tokio::test(flavor = "multi_thread")]
async fn invokefunction_never_signs_with_an_open_wallet() {
    let server = make_server(RpcServerConfig::default());
    let handlers = RpcServerSmartContract::register_handlers();
    let invokefunction = find_handler(&handlers, "invokefunction");

    let settings = Arc::new(ProtocolSettings::default());
    let key_pair = KeyPair::generate().expect("key pair");
    let contract = signature_contract_for_keypair(&key_pair);
    let account = StandardWalletAccount::new_with_key(key_pair, Some(contract), settings, None);
    let account_hash = account.script_hash();
    fund_gas(&server.system(), account_hash, 100_000_000);
    let lookups = Arc::new(AtomicUsize::new(0));
    server.set_wallet(Some(Arc::new(TestWallet {
        name: "test".to_string(),
        account: Arc::new(account),
        account_lookups: Arc::clone(&lookups),
    })));

    let signers = json!([{
        "signer": {
            "account": account_hash.to_string(),
            "scopes": "CalledByEntry"
        }
    }]);
    let params = [
        Value::String(NeoToken::new().hash().to_string()),
        Value::String("totalSupply".to_string()),
        Value::Array(Vec::new()),
        signers,
    ];
    let result = (invokefunction.callback())(&server, &params).expect("invoke result");

    assert_eq!(result.get("state").and_then(Value::as_str), Some("HALT"));
    // The signing bypass is gone: an open wallet plus signers no longer yields
    // a node-signed transaction or a signature context for later collection.
    assert!(result.get("tx").is_none(), "invocation must never sign");
    assert!(
        result.get("pendingsignature").is_none(),
        "invocation must never build a signing context"
    );
    // Simulation is wallet-free: the wallet is not even consulted.
    assert_eq!(
        lookups.load(Ordering::SeqCst),
        0,
        "invocation must not consult the node wallet"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn invokescript_never_builds_a_signing_context_for_a_locked_signer() {
    let server = make_server(RpcServerConfig::default());
    let handlers = RpcServerSmartContract::register_handlers();
    let invokescript = find_handler(&handlers, "invokescript");

    let settings = Arc::new(ProtocolSettings::default());
    let key_pair = KeyPair::generate().expect("key pair");
    let contract = signature_contract_for_keypair(&key_pair);
    let account_hash = contract.script_hash();
    // A locked NEP-2 account has key material in principle but cannot produce a
    // witness right now; this used to surface as a pending signature context.
    let nep2 = key_pair
        .to_nep2("pw", settings.address_version)
        .expect("nep2 payload");
    let account =
        StandardWalletAccount::new_from_encrypted(account_hash, nep2, Some(contract), settings);
    assert!(account.is_locked(), "precondition: account is locked");
    fund_gas(&server.system(), account_hash, 100_000_000);
    let lookups = Arc::new(AtomicUsize::new(0));
    server.set_wallet(Some(Arc::new(TestWallet {
        name: "test".to_string(),
        account: Arc::new(account),
        account_lookups: Arc::clone(&lookups),
    })));

    let signers = json!([{
        "signer": {
            "account": account_hash.to_string(),
            "scopes": "CalledByEntry"
        }
    }]);
    let params = [
        Value::String(Base64::encode([OpCode::PUSH1.byte()])),
        signers,
    ];
    let result = (invokescript.callback())(&server, &params).expect("invoke result");

    assert_eq!(result.get("state").and_then(Value::as_str), Some("HALT"));
    assert!(result.get("tx").is_none(), "invocation must never sign");
    assert!(
        result.get("pendingsignature").is_none(),
        "a signer that cannot sign must not produce a signing context"
    );
    assert_eq!(
        lookups.load(Ordering::SeqCst),
        0,
        "invocation must not consult the node wallet"
    );
}

#[test]
fn invocation_handlers_do_not_require_auth_because_they_never_sign() {
    // Task 20: `invokefunction`/`invokescript` are read-only simulation, so
    // they stay public. If signing is ever added back to this module, the
    // handler must move behind `rpc_handlers![protected; ...]` instead.
    let handlers = RpcServerSmartContract::register_handlers();
    for name in ["invokefunction", "invokescript"] {
        let handler = find_handler(&handlers, name);
        assert!(
            !handler.descriptor().requires_auth(),
            "{name} is read-only simulation and must not advertise signing"
        );
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn get_unclaimed_gas_rejects_invalid_address() {
    let server = make_server(RpcServerConfig::default());
    let handlers = RpcServerSmartContract::register_handlers();
    let get_unclaimed_gas = find_handler(&handlers, "getunclaimedgas");

    let params = [Value::String("not-an-address".to_string())];
    let err = (get_unclaimed_gas.callback())(&server, &params).expect_err("invalid address");
    assert_eq!(err.code(), -32602);
}

#[tokio::test(flavor = "multi_thread")]
async fn get_unclaimed_gas_returns_address_string() {
    let server = make_server(RpcServerConfig::default());
    let handlers = RpcServerSmartContract::register_handlers();
    let get_unclaimed_gas = find_handler(&handlers, "getunclaimedgas");

    let address =
        WalletHelper::to_address(&UInt160::zero(), server.system().settings().address_version);
    let params = [Value::String(address.clone())];
    let result = (get_unclaimed_gas.callback())(&server, &params).expect("unclaimed gas");

    let address_value = result
        .get("address")
        .and_then(Value::as_str)
        .expect("address");
    assert_eq!(address_value, address);

    let unclaimed = result
        .get("unclaimed")
        .and_then(Value::as_str)
        .expect("unclaimed");
    assert!(unclaimed.parse::<f64>().is_ok());
}

#[tokio::test(flavor = "multi_thread")]
async fn traverse_iterator_rejects_zero_count() {
    let config = RpcServerConfig {
        session_enabled: true,
        ..Default::default()
    };
    let server = make_server(config);
    let handlers = RpcServerSmartContract::register_handlers();
    let traverse = find_handler(&handlers, "traverseiterator");

    // R-7(a): count=0 used to only refresh the session TTL and let a client
    // hold the session forever without consuming any iterator item.
    let params = [
        Value::String(uuid::Uuid::new_v4().to_string()),
        Value::String(uuid::Uuid::new_v4().to_string()),
        Value::Number(serde_json::Number::from(0)),
    ];
    let err = (traverse.callback())(&server, &params).expect_err("zero count");
    assert_invalid_params_data(&err, "Invalid iterator items count 0");
}

#[test]
fn stack_item_conversion_charges_and_enforces_response_budget() {
    let item = neo_vm::StackItem::from_int(1i64);

    // A conversion consumes budget shared by the whole response.
    let mut budget = helpers::DEFAULT_RESPONSE_BUDGET_BYTES;
    helpers::stack_item_to_json(&item, None, &mut budget).expect("first item fits");
    assert!(
        budget < helpers::DEFAULT_RESPONSE_BUDGET_BYTES,
        "every converted value must be charged against the budget"
    );

    // R-4: once the budget is exhausted the conversion fails instead of
    // materialising further (unbounded) JSON.
    let mut exhausted = 0usize;
    let err = helpers::stack_item_to_json(&item, None, &mut exhausted).expect_err("exhausted");
    assert!(
        err.message().contains("budget"),
        "unexpected message: {}",
        err.message()
    );
    assert_eq!(exhausted, 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn store_session_enforces_per_client_quota() {
    let config = RpcServerConfig {
        session_enabled: true,
        max_sessions: 10,
        max_sessions_per_client: 1,
        ..Default::default()
    };
    let server = make_server(config);
    let new_session = || {
        Session::new(
            server.system(),
            vec![OpCode::RET.byte()],
            None,
            None,
            100_000_000,
            None,
        )
        .expect("session")
    };

    server
        .store_session_for_client(new_session(), Some("10.0.0.1"))
        .expect("first session for client");
    let err = server
        .store_session_for_client(new_session(), Some("10.0.0.1"))
        .expect_err("per-client quota");
    assert_eq!(err.code(), -600);
    server
        .store_session_for_client(new_session(), Some("10.0.0.2"))
        .expect("quota is per client");
}

#[test]
fn notification_state_is_the_json_of_one_array_stack_item() {
    let sender = [0x11u8; 20];
    let notification = neo_vm::NotifyEventArgs::new_with_optional_container(
        None,
        UInt160::zero(),
        "Transfer".to_string(),
        vec![
            neo_vm::StackItem::from_byte_string(sender.to_vec()),
            neo_vm::StackItem::from_int(5u8),
        ],
    );

    let mut budget = super::super::helpers::DEFAULT_RESPONSE_BUDGET_BYTES;
    let json = super::super::helpers::notification_to_json(&notification, None, &mut budget)
        .expect("notification");

    // The canonical wire form every node emits and every client model reads.
    assert_eq!(json["state"]["type"], "Array");
    assert_eq!(json["state"]["value"][0]["type"], "ByteString");
    assert_eq!(json["state"]["value"][1]["value"], "5");
    assert_eq!(json["eventname"], "Transfer");

    // The node's own client model decodes it.
    let token = neo_json::JToken::parse(&json.to_string(), 128).expect("token");
    let parsed = neo_rpc_client::models::RpcNotifyEventArgs::from_json(
        token.as_object().expect("object"),
        &ProtocolSettings::default_settings(),
    )
    .expect("the node's client model reads the node's own notification");
    assert_eq!(parsed.event_name, "Transfer");

    // The Array wrapper is part of the response and is charged like its items.
    let mut budget = 0;
    assert!(super::super::helpers::notification_to_json(&notification, None, &mut budget).is_err());
}

#[test]
fn stack_item_to_json_rejects_dag_bomb_without_oom_and_sizes_iteratively() {
    let mut dag = neo_vm::StackItem::from_array(vec![neo_vm::StackItem::from_int(0); 2]);
    for _ in 0..30 {
        dag = neo_vm::StackItem::from_array(vec![dag.clone(), dag]);
    }
    let mut budget = super::super::helpers::DEFAULT_RESPONSE_BUDGET_BYTES;
    let err = super::super::helpers::stack_item_to_json(&dag, None, &mut budget).unwrap_err();
    assert_eq!(budget, 0);
    assert!(!err.message().is_empty());

    // Deep JSON nesting must not overflow the thread stack, and object keys count.
    let mut deep = serde_json::Value::Null;
    for _ in 0..2048 {
        deep = serde_json::Value::Array(vec![deep]);
    }
    assert!(super::super::helpers::json_value_size(&deep) > 2048);

    let key = "a".repeat(200);
    let mut obj = serde_json::Map::new();
    obj.insert(key, serde_json::Value::Null);
    assert!(super::super::helpers::json_value_size(&serde_json::Value::Object(obj)) >= 200);
}

#[tokio::test(flavor = "multi_thread")]
async fn execute_script_serializes_nested_and_sessionless_iterators() {
    use super::super::helpers::{IteratorRenderMode, stack_item_to_json_with_mode};

    let config_no_session = RpcServerConfig {
        session_enabled: false,
        max_iterator_result_items: 1,
        ..Default::default()
    };
    let server_no_session = make_server(config_no_session);

    // 1. Sessionless mode drains top-level & nested IIterator into inline "iterator" + "truncated"
    // without emitting "id" or storing a session.
    let session = Session::new(
        server_no_session.system(),
        vec![OpCode::RET.byte()],
        None,
        None,
        100_000_000,
        None,
    )
    .expect("session");

    let entries = vec![
        (
            StorageKey::new(1, vec![0x01]),
            StorageItem::from_bytes(vec![0xaa]),
        ),
        (
            StorageKey::new(1, vec![0x02]),
            StorageItem::from_bytes(vec![0xbb]),
        ),
    ];
    let iter_id = session
        .engine_mut()
        .store_storage_iterator(StorageIterator::new(entries.clone(), 0, FindOptions::None))
        .expect("store iterator");
    let interop_item = neo_vm::StackItem::InteropInterface(
        Arc::new(IteratorInterop::new(iter_id)) as Arc<dyn VmInteropInterface>
    );
    let nested = neo_vm::StackItem::from_array(vec![interop_item]);

    let mut session_no_sess = session;
    let mut budget = super::super::helpers::DEFAULT_RESPONSE_BUDGET_BYTES;
    let mut mode = Some(IteratorRenderMode::Inline {
        session: &mut session_no_sess,
        max_items: server_no_session.settings().max_iterator_result_items,
    });
    let rendered = stack_item_to_json_with_mode(&nested, &mut mode, None, &mut budget, 0)
        .expect("render inline nested iterator");
    assert_eq!(rendered["type"], "Array");
    let inner = &rendered["value"][0];
    assert_eq!(inner["type"], "InteropInterface");
    assert_eq!(inner["interface"], "IIterator");
    assert!(inner.get("id").is_none());
    assert_eq!(inner["truncated"], Value::Bool(true));
    assert_eq!(
        inner["iterator"].as_array().expect("iterator array").len(),
        1
    );
    assert!(!session_no_sess.has_iterators());

    // 2. Session-enabled mode registers nested IIterator (inside Array & Map) with UUID `"id"`.
    let config_session = RpcServerConfig {
        session_enabled: true,
        ..Default::default()
    };
    let server_session = make_server(config_session);
    let mut sess = Session::new(
        server_session.system(),
        vec![OpCode::RET.byte()],
        None,
        None,
        100_000_000,
        None,
    )
    .expect("session");
    let nested_id = sess
        .engine_mut()
        .store_storage_iterator(StorageIterator::new(entries, 0, FindOptions::None))
        .expect("store nested iterator");
    let map = neo_vm::stack_item::Map::new(vec![(
        neo_vm::StackItem::from_byte_string(b"k".to_vec()),
        neo_vm::StackItem::InteropInterface(
            Arc::new(IteratorInterop::new(nested_id)) as Arc<dyn VmInteropInterface>
        ),
    )]);
    let mut budget2 = super::super::helpers::DEFAULT_RESPONSE_BUDGET_BYTES;
    let mut mode2 = Some(IteratorRenderMode::Session(&mut sess));
    let rendered2 = stack_item_to_json_with_mode(
        &neo_vm::StackItem::Map(map),
        &mut mode2,
        None,
        &mut budget2,
        0,
    )
    .expect("render session nested iterator");
    let entry_val = &rendered2["value"][0]["value"];
    assert_eq!(entry_val["type"], "InteropInterface");
    assert_eq!(entry_val["interface"], "IIterator");
    assert!(entry_val.get("id").and_then(Value::as_str).is_some());
    assert!(sess.has_iterators());
}

#[tokio::test(flavor = "multi_thread")]
async fn circular_stack_item_preserves_subsequent_items_and_dup_iterator_renders() {
    use super::super::helpers::{IteratorRenderMode, stack_item_to_json_with_mode};
    use neo_primitives::FindOptions;
    use neo_smart_contract::iterators::{IteratorInterop, StorageIterator};
    use neo_storage::{StorageItem, StorageKey};
    use neo_vm::{OpCode, StackItem, stack_item::InteropInterface as VmInteropInterface};

    let server = make_server(RpcServerConfig::default());
    let mut sess = Session::new(
        server.system(),
        vec![OpCode::RET.byte()],
        None,
        None,
        100_000_000,
        None,
    )
    .expect("session");

    // 1. Circular Array followed by Integer(42) must emit error for item 0 AND still render item 1.
    let circ = StackItem::from_array(vec![]);
    if let StackItem::Array(ref arr) = circ {
        arr.push(circ.clone()).expect("push circular ref");
    }
    let items = [circ, StackItem::from_int(42)];
    let mut budget = super::super::helpers::DEFAULT_RESPONSE_BUDGET_BYTES;
    let max_stack_size = Some(server.settings().max_stack_size);
    let mut rendered = Vec::new();
    {
        let mut mode = Some(IteratorRenderMode::Inline {
            session: &mut sess,
            max_items: server.settings().max_iterator_result_items,
        });
        for item in &items {
            match stack_item_to_json_with_mode(item, &mut mode, max_stack_size, &mut budget, 0) {
                Ok(v) => rendered.push(v),
                Err(err) => {
                    rendered.push(Value::String(format!("error: {err}")));
                    if budget == 0 {
                        break;
                    }
                }
            }
        }
    }
    assert_eq!(rendered.len(), 2);
    assert!(
        rendered[0]
            .as_str()
            .is_some_and(|s| s.starts_with("error:")),
        "expected circular reference error string, got {:?}",
        rendered[0]
    );
    assert_eq!(rendered[1], json!({"type": "Integer", "value": "42"}));

    // 2. Sessionless DUP'd IIterator handle renders `"interface": "IIterator"` on both stack entries.
    let iter_id = sess
        .engine_mut()
        .store_storage_iterator(StorageIterator::new(
            vec![(
                StorageKey::new(1, vec![0x01]),
                StorageItem::from_bytes(vec![0xAA]),
            )],
            0,
            FindOptions::None,
        ))
        .expect("store iterator");
    let interop = StackItem::InteropInterface(
        Arc::new(IteratorInterop::new(iter_id)) as Arc<dyn VmInteropInterface>
    );
    let mut mode = Some(IteratorRenderMode::Inline {
        session: &mut sess,
        max_items: server.settings().max_iterator_result_items,
    });
    let first = stack_item_to_json_with_mode(&interop, &mut mode, max_stack_size, &mut budget, 0)
        .expect("first iterator item");
    let second = stack_item_to_json_with_mode(&interop, &mut mode, max_stack_size, &mut budget, 0)
        .expect("duplicated iterator handle");
    assert_eq!(first["interface"], "IIterator");
    assert_eq!(first["iterator"].as_array().expect("first items").len(), 1);
    assert_eq!(second["interface"], "IIterator");
    assert_eq!(
        second["iterator"].as_array().expect("second items").len(),
        0
    );
    assert_eq!(second["truncated"], Value::Bool(false));
}

#[tokio::test(flavor = "multi_thread")]
async fn invokecontractverify_enforces_response_budget_across_stack_items() {
    let mut config = RpcServerConfig::default();
    config.max_stack_size = 4 * 1024 * 1024;
    let server = make_server(config);
    let system = server.system();
    let mut store_cache = system.context().store_snapshot_cache();
    let snapshot = Arc::new(store_cache.data_cache().clone());

    // Return a single Array (rvcount = 1) containing 40 x 50 KiB Buffers
    // (~2.67 MiB JSON: below config.max_stack_size 4 MiB, above DEFAULT_RESPONSE_BUDGET_BYTES 2 MiB).
    let mut builder = ScriptBuilder::new();
    for _ in 0..40 {
        builder.emit_push_int(50_000);
        builder.emit_opcode(OpCode::NEWBUFFER);
    }
    builder.emit_push_int(40);
    builder.emit_opcode(OpCode::PACK);
    builder.emit_opcode(OpCode::RET);
    let nef = NefFile::new("budget-test".to_string(), builder.to_array());

    let verify_method = ContractMethodDescriptor::new(
        "verify".to_string(),
        Vec::<ContractParameterDefinition>::new(),
        ContractParameterType::Boolean,
        0,
        false,
    )
    .expect("verify method");
    let mut manifest = ContractManifest::new("VerifyBudgetContract".to_string());
    manifest.abi = ContractAbi::new(vec![verify_method], Vec::new());
    let manifest_bytes =
        serde_json::to_vec(&manifest.to_json().expect("manifest json")).expect("manifest bytes");

    let key_pair = KeyPair::from_private_key(&[0x45u8; 32]).expect("keypair");
    let sender = key_pair.get_script_hash();
    let mut tx = Transaction::new();
    tx.set_signers(vec![Signer::new(sender, WitnessScope::CALLED_BY_ENTRY)]);
    tx.add_witness(Witness::new());

    let mut engine = ApplicationEngine::new(
        TriggerType::Application,
        Some(Arc::new(tx)),
        Arc::clone(&snapshot),
        None,
        system.settings().clone(),
        50_000_000_000,
        None,
        neo_native_contracts::native::composition::default_native_services(),
    )
    .expect("engine");
    let contract_bytes = engine
        .call_native_contract(
            ContractManagement::new().hash(),
            "deploy",
            &[nef.to_bytes(), manifest_bytes, Vec::new()],
        )
        .expect("deploy");
    let item =
        BinarySerializer::deserialize(&contract_bytes, &ExecutionEngineLimits::default(), None)
            .expect("contract stack item");
    let mut contract = ContractState::default();
    let _ = contract.from_stack_item(item);
    apply_tracked_items(&mut store_cache, engine.snapshot_cache().tracked_items());
    store_cache.commit();

    let handlers = RpcServerSmartContract::register_handlers();
    let invokecontractverify = find_handler(&handlers, "invokecontractverify");
    let result =
        (invokecontractverify.callback())(&server, &[Value::String(contract.hash.to_string())])
            .expect("invokecontractverify should return JSON object");
    assert_eq!(result.get("state").and_then(Value::as_str), Some("HALT"));
    assert!(
        result.get("exception").is_some_and(Value::is_null),
        "stack serialization errors belong in stack items, not exception"
    );
    let stack = result
        .get("stack")
        .and_then(Value::as_array)
        .expect("stack array");
    let item_err = stack[0].as_str().expect("error string item");
    assert!(
        item_err.starts_with("error: ")
            && (item_err.to_ascii_lowercase().contains("budget")
                || item_err.to_ascii_lowercase().contains("max size")),
        "unexpected stack error item: {item_err}"
    );
}
