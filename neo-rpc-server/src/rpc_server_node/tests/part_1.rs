#![allow(dead_code, unused_imports)]

use super::super::*;
use super::*;
use crate::rpc_error::RpcError;
use crate::rpc_server_settings::RpcServerConfig;
use crate::test_support::{
    build_signed_transaction, build_signed_transaction_custom, find_handler, mint_gas,
    parse_object, persist_transaction_record, sign_transaction, test_system, test_system_with,
};
use neo_cryptography::Base64;
use neo_execution::contract::Contract;
use neo_execution::ledger::TransactionVerificationContext;
use neo_execution::ledger::verify_transaction;
use neo_execution::native::GasToken;
use neo_execution::native::LedgerContract;
use neo_execution::native::NativeContract;
use neo_execution::native::Notary;
use neo_execution::native::PolicyContract;
use neo_execution::native::helpers::NativeHelpers;
use neo_execution::native::{Role, RoleManagement};
use neo_primitives::CallFlags;
use neo_primitives::VerifyResult;
use neo_primitives::codec::SerializableExtensions as SerializableExt;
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
use neo_storage::persistence::StoreCache;
use neo_storage::{StorageItem, StorageKey};
use neo_vm::OpCode;
use neo_vm::ScriptBuilder;
use neo_wallets::KeyPair;
use num_bigint::BigInt;
use std::net::SocketAddr;

#[tokio::test(flavor = "multi_thread")]
async fn get_peers_reports_unconnected_queue() {
    let system = test_system();
    let endpoint: SocketAddr = "127.0.0.1:25000".parse().unwrap();

    system
        .add_unconnected_peers(vec![endpoint])
        .expect("enqueue peers");

    let server = RpcServer::new(system.clone(), RpcServerConfig::default());
    let handlers = RpcServerNode::register_handlers();
    let peers_handler = find_handler(&handlers, "getpeers");

    let result = (peers_handler.callback())(&server, &[]).expect("get peers");
    let unconnected = result
        .get("unconnected")
        .and_then(|v| v.as_array())
        .expect("unconnected array");
    assert_eq!(unconnected.len(), 1);

    let bad = result
        .get("bad")
        .and_then(|v| v.as_array())
        .expect("bad array");
    assert!(bad.is_empty());

    let connected = result
        .get("connected")
        .and_then(|v| v.as_array())
        .expect("connected array");
    assert!(connected.is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn get_peers_empty_when_no_queue() {
    let system = test_system();
    let server = RpcServer::new(system.clone(), RpcServerConfig::default());
    let handlers = RpcServerNode::register_handlers();
    let peers_handler = find_handler(&handlers, "getpeers");

    let result = (peers_handler.callback())(&server, &[]).expect("get peers");
    let unconnected = result
        .get("unconnected")
        .and_then(|v| v.as_array())
        .expect("unconnected array");
    assert!(unconnected.is_empty());

    let bad = result
        .get("bad")
        .and_then(|v| v.as_array())
        .expect("bad array");
    assert!(bad.is_empty());

    let connected = result
        .get("connected")
        .and_then(|v| v.as_array())
        .expect("connected array");
    assert!(connected.is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn get_peers_roundtrips_into_client_model() {
    let system = test_system();
    let endpoint: SocketAddr = "127.0.0.1:25001".parse().unwrap();
    system
        .add_unconnected_peers(vec![endpoint])
        .expect("enqueue peers");

    let server = RpcServer::new(system, RpcServerConfig::default());
    let handlers = RpcServerNode::register_handlers();
    let peers_handler = find_handler(&handlers, "getpeers");

    let result = (peers_handler.callback())(&server, &[]).expect("get peers");
    let parsed = parse_object(&result);
    assert_eq!(
        parsed["unconnected"].as_array().expect("unconnected").len(),
        1
    );
    assert!(
        parsed["connected"]
            .as_array()
            .expect("connected")
            .is_empty()
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn get_version_policy_uses_one_view_across_echidna() {
    use neo_storage::persistence::ReadOnlyStoreGeneric;
    use parking_lot::Mutex;
    use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};

    for mut settings in [ProtocolSettings::mainnet(), ProtocolSettings::testnet()] {
        settings.seed_list.clear();
        let activation = settings.hardforks[&Hardfork::HfEchidna];
        let defaults = [
            settings.time_per_block().as_millis() as u64,
            u64::from(settings.max_traceable_blocks),
            u64::from(settings.max_valid_until_block_increment),
        ];
        let system = test_system_with(settings.clone());
        let server = RpcServer::new(system.clone(), RpcServerConfig::default());
        let stage = |height| {
            let store = system.context().store_snapshot_cache();
            LedgerContract::new()
                .set_current_block_state(store.data_cache(), &UInt256::zero(), height)
                .unwrap();
            store
        };
        let mut state = stage(activation - 1);
        // Populate only this isolated store's PolicyContract rows (prefixes 21–23).
        for (prefix, value) in [(21, 13_000u32), (22, 5_800), (23, 2_101_000)] {
            let key = StorageKey::create(PolicyContract::ID, prefix);
            let item = StorageItem::from_bytes(value.to_le_bytes().to_vec());
            if state.try_get(&key).is_some() {
                state.try_update(key, item).unwrap();
            } else {
                state.try_add(key, item).unwrap();
            }
        }
        state.commit();
        let snapshots = Arc::new(AtomicUsize::new(0));
        let pending = Arc::new(Mutex::new(None::<StoreCache>));
        let count = snapshots.clone();
        let change = pending.clone();
        system.store().on_new_snapshot(Box::new(move |_, _| {
            count.fetch_add(1, SeqCst);
            let next = change.lock().take();
            if let Some(mut next) = next {
                next.commit();
            }
        }));
        let read = || {
            snapshots.store(0, SeqCst);
            let value = RpcServerNode::get_version(&server, &[]).unwrap();
            let p = &value["protocol"];
            assert_eq!(p["network"], settings.network);
            let fields = [
                "msperblock",
                "maxtraceableblocks",
                "maxvaliduntilblockincrement",
            ]
            .map(|name| p[name].as_u64().unwrap());
            (fields, snapshots.load(SeqCst))
        };
        let before = read();
        assert_eq!(before.0, [13_000, 2_101_000, 5_800]);
        // Runtime accessors retain the activation gate even when Policy rows
        // already exist. The v3.11.6 getversion projection ignores that gate.
        let individual = || {
            [
                system.time_per_block().unwrap().as_millis() as u64,
                u64::from(system.max_traceable_blocks().unwrap()),
                u64::from(system.max_valid_until_block_increment().unwrap()),
            ]
        };
        assert_eq!(individual(), defaults);
        stage(activation).commit();
        let at = read();
        assert_eq!(at.0, before.0);
        assert_eq!(individual(), at.0);
        stage(activation + 1).commit();
        let after = read();
        assert_eq!(after.0, at.0);

        // Commit a different read view just after snapshot acquisition. A
        // single version response must not mix the two sets of fields.
        stage(activation - 1).commit();
        let mut changed = stage(activation);
        for (prefix, value) in [(21, 12_000u32), (22, 5_900), (23, 2_102_000)] {
            changed
                .try_update(
                    StorageKey::create(PolicyContract::ID, prefix),
                    StorageItem::from_bytes(value.to_le_bytes().to_vec()),
                )
                .unwrap();
        }
        *pending.lock() = Some(changed);
        let overlap = read();
        assert!(pending.lock().is_none());
        let next = read();
        assert_eq!(overlap.0, before.0);
        assert_eq!(next.0, [12_000, 2_102_000, 5_900]);
        assert_eq!([before.1, at.1, after.1, overlap.1, next.1], [1; 5]);

        // Corrupt rows fail the RPC. The individual accessors keep their
        // historical fallback for the affected field.
        let mut expected = next.0;
        for (i, prefix) in [21, 23, 22].into_iter().enumerate() {
            let key = StorageKey::create(PolicyContract::ID, prefix);
            expected[i] = defaults[i];
            for bytes in [vec![0xff], vec![0, 0, 0, 0, 1]] {
                let mut state = system.context().store_snapshot_cache();
                state
                    .try_update(key.clone(), StorageItem::from_bytes(bytes))
                    .unwrap();
                state.commit();
                assert_eq!(
                    RpcServerNode::get_version(&server, &[]).unwrap_err().code(),
                    -32603
                );
                assert_eq!(individual(), expected);
            }
            for (bytes, value) in [
                (vec![], 0),
                (vec![0xff, 0xff, 0xff, 0xff, 0], u64::from(u32::MAX)),
            ] {
                let mut state = system.context().store_snapshot_cache();
                state
                    .try_update(key.clone(), StorageItem::from_bytes(bytes))
                    .unwrap();
                state.commit();
                let mut with_value = expected;
                with_value[i] = value;
                assert_eq!(read(), (with_value, 1));
            }
            let mut state = system.context().store_snapshot_cache();
            state.try_delete(key).unwrap();
            state.commit();
            assert_eq!(read(), (expected, 1));
            assert_eq!(individual(), expected);
        }
        assert_eq!(expected, defaults);

        let current = StorageKey::create(
            LedgerContract::ID,
            neo_execution::native::ledger_contract::PREFIX_CURRENT_BLOCK,
        );
        let blockchain = crate::RpcServerBlockchain::register_handlers();
        let count = find_handler(&blockchain, "getblockcount").callback();
        for delete in [false, true] {
            let mut state = system.context().store_snapshot_cache();
            if delete {
                state.try_delete(current.clone()).unwrap();
            } else {
                state
                    .try_update(current.clone(), StorageItem::from_bytes(vec![0xff]))
                    .unwrap();
            }
            state.commit();
            assert_eq!(read(), (defaults, 1));
            assert_eq!(count(&server, &[]).unwrap_err().code(), -32603);
            assert!(system.time_per_block().is_err());
            assert!(system.max_traceable_blocks().is_err());
            assert!(system.max_valid_until_block_increment().is_err());
        }
        drop(server);
        system.shutdown().await.unwrap();
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn get_version_raw_preserves_wire_shape_and_dynamic_fields() {
    let handlers = RpcServerNode::register_handlers();
    let handler = find_handler(&handlers, "getversion");
    assert!(!handler.is_inline_safe());
    let raw = handler.raw_callback().expect("direct version writer");
    for mut settings in [ProtocolSettings::mainnet(), ProtocolSettings::testnet()] {
        settings.seed_list = vec!["synthetic-λ-\"\\\n".repeat(300)];
        let expected_committee: Vec<_> = settings
            .standby_committee
            .iter()
            .map(ToString::to_string)
            .collect();
        let expected_forks: Vec<_> = Hardfork::all()
            .iter()
            .filter_map(|fork| {
                settings.hardforks.get(fork).map(|height| {
                    json!({
                        "name": format!("{fork:?}").trim_start_matches("Hf"),
                        "blockheight": height,
                    })
                })
            })
            .collect();
        let system = test_system_with(settings.clone());
        let mut server = RpcServer::new(system.clone(), RpcServerConfig::default());
        let local = RpcServerNode::fetch_local_node(&server).unwrap();
        for (port, limit, enabled) in [(0, 1, false), (u16::MAX, 42, true)] {
            local.set_port(port);
            server.update_settings(RpcServerConfig {
                max_iterator_result_items: limit,
                session_enabled: enabled,
                ..Default::default()
            });
            let expected = json!({
                "tcpport": port,
                "nonce": local.nonce,
                "useragent": local.user_agent,
                "rpc": {"maxiteratorresultitems":limit,"sessionenabled":enabled},
                "protocol": {
                    "addressversion": settings.address_version,
                    "network": settings.network,
                    "validatorscount": settings.validators_count,
                    "msperblock": settings.time_per_block().as_millis() as u64,
                    "maxtraceableblocks": settings.max_traceable_blocks,
                    "maxvaliduntilblockincrement": settings.max_valid_until_block_increment,
                    "maxtransactionsperblock": settings.max_transactions_per_block,
                    "memorypoolmaxtransactions": settings.memory_pool_max_transactions,
                    "initialgasdistribution": settings.initial_gas_distribution,
                    "hardforks": expected_forks,
                    "standbycommittee": expected_committee,
                    "seedlist": settings.seed_list,
                }
            });
            let expected_bytes = serde_json::to_vec(&expected).unwrap();
            assert_eq!(raw(&server, &[]).unwrap(), expected_bytes);
            let value = handler.callback()(&server, &[]).unwrap();
            assert_eq!(serde_json::to_vec(&value).unwrap(), expected_bytes);
        }
        drop(server);
        system.shutdown().await.unwrap();
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn get_version_contains_expected_fields() {
    let system = test_system();
    let server = RpcServer::new(system, RpcServerConfig::default());
    let handlers = RpcServerNode::register_handlers();
    let handler = find_handler(&handlers, "getversion");

    let result = (handler.callback())(&server, &[]).expect("get version");
    let json = result.as_object().expect("version object");

    assert!(json.get("tcpport").is_some());
    assert!(json.get("nonce").is_some());
    assert!(json.get("useragent").is_some());

    let rpc = json
        .get("rpc")
        .and_then(Value::as_object)
        .expect("rpc object");
    assert!(rpc.get("maxiteratorresultitems").is_some());
    assert!(rpc.get("sessionenabled").is_some());

    let protocol = json
        .get("protocol")
        .and_then(Value::as_object)
        .expect("protocol object");
    for key in [
        "addressversion",
        "network",
        "validatorscount",
        "msperblock",
        "maxtraceableblocks",
        "maxvaliduntilblockincrement",
        "maxtransactionsperblock",
        "memorypoolmaxtransactions",
        "initialgasdistribution",
        "hardforks",
    ] {
        assert!(protocol.get(key).is_some(), "missing protocol field {key}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn get_version_hardforks_structure() {
    let system = test_system();
    let server = RpcServer::new(system, RpcServerConfig::default());
    let handlers = RpcServerNode::register_handlers();
    let handler = find_handler(&handlers, "getversion");

    let result = (handler.callback())(&server, &[]).expect("get version");
    let json = result.as_object().expect("version object");
    let protocol = json
        .get("protocol")
        .and_then(Value::as_object)
        .expect("protocol object");
    let hardforks = protocol
        .get("hardforks")
        .and_then(Value::as_array)
        .expect("hardforks array");

    for fork in hardforks {
        let fork_obj = fork.as_object().expect("hardfork object");
        let name = fork_obj
            .get("name")
            .and_then(Value::as_str)
            .expect("hardfork name");
        let blockheight = fork_obj
            .get("blockheight")
            .and_then(Value::as_u64)
            .expect("hardfork blockheight");
        assert!(!name.starts_with("HF_"));
        let _ = blockheight;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn get_version_includes_zero_height_hardforks() {
    let mut settings = ProtocolSettings::default();
    for height in settings.hardforks.values_mut() {
        *height = 0;
    }
    let expected = settings.hardforks.len();
    let system = test_system_with(settings);
    let server = RpcServer::new(system, RpcServerConfig::default());
    let handlers = RpcServerNode::register_handlers();
    let handler = find_handler(&handlers, "getversion");

    let result = (handler.callback())(&server, &[]).expect("get version");
    let json = result.as_object().expect("version object");
    let protocol = json
        .get("protocol")
        .and_then(Value::as_object)
        .expect("protocol object");
    let hardforks = protocol
        .get("hardforks")
        .and_then(Value::as_array)
        .expect("hardforks array");
    assert_eq!(hardforks.len(), expected);
    assert!(hardforks.iter().all(|fork| {
        fork.as_object()
            .and_then(|obj| obj.get("blockheight"))
            .and_then(Value::as_u64)
            == Some(0)
    }));
}

#[tokio::test(flavor = "multi_thread")]
async fn get_version_includes_standby_committee_and_seed_list() {
    let settings = ProtocolSettings::testnet();
    let expected_committee: Vec<String> = settings
        .standby_committee
        .iter()
        .map(ToString::to_string)
        .collect();
    let expected_seeds = settings.seed_list.clone();

    let system = test_system_with(settings);
    let server = RpcServer::new(system, RpcServerConfig::default());
    let handlers = RpcServerNode::register_handlers();
    let handler = find_handler(&handlers, "getversion");

    let result = (handler.callback())(&server, &[]).expect("get version");
    let protocol = result
        .as_object()
        .and_then(|obj| obj.get("protocol"))
        .and_then(Value::as_object)
        .expect("protocol object");

    let committee: Vec<String> = protocol
        .get("standbycommittee")
        .and_then(Value::as_array)
        .expect("standbycommittee array")
        .iter()
        .map(|val| val.as_str().expect("committee member string").to_string())
        .collect();
    let seeds: Vec<String> = protocol
        .get("seedlist")
        .and_then(Value::as_array)
        .expect("seedlist array")
        .iter()
        .map(|val| val.as_str().expect("seed string").to_string())
        .collect();

    assert_eq!(committee, expected_committee);
    assert_eq!(seeds, expected_seeds);
}

#[tokio::test(flavor = "multi_thread")]
async fn send_raw_transaction_rejects_null_input() {
    let system = test_system();
    let server = RpcServer::new(system, RpcServerConfig::default());
    let handlers = RpcServerNode::register_handlers();
    let handler = find_handler(&handlers, "sendrawtransaction");

    let params = [Value::Null];
    let err = (handler.callback())(&server, &params).expect_err("null input");
    let rpc_error: RpcError = err;
    assert_eq!(rpc_error.code(), RpcError::invalid_params().code());
}

#[tokio::test(flavor = "multi_thread")]
async fn send_raw_transaction_rejects_empty_input() {
    let system = test_system();
    let server = RpcServer::new(system, RpcServerConfig::default());
    let handlers = RpcServerNode::register_handlers();
    let handler = find_handler(&handlers, "sendrawtransaction");

    let params = [Value::String(String::new())];
    let err = (handler.callback())(&server, &params).expect_err("empty input");
    let rpc_error: RpcError = err;
    assert_eq!(rpc_error.code(), RpcError::invalid_params().code());
}

#[tokio::test(flavor = "multi_thread")]
async fn send_raw_transaction_rejects_invalid_base64() {
    let system = test_system();
    let server = RpcServer::new(system, RpcServerConfig::default());
    let handlers = RpcServerNode::register_handlers();
    let handler = find_handler(&handlers, "sendrawtransaction");

    let params = [Value::String("not_base64".to_string())];
    let err = (handler.callback())(&server, &params).expect_err("invalid base64");
    let rpc_error: RpcError = err;
    assert_eq!(rpc_error.code(), RpcError::invalid_params().code());
}

#[tokio::test(flavor = "multi_thread")]
async fn send_raw_transaction_rejects_invalid_transaction_bytes() {
    let system = test_system();
    let server = RpcServer::new(system, RpcServerConfig::default());
    let handlers = RpcServerNode::register_handlers();
    let handler = find_handler(&handlers, "sendrawtransaction");

    let payload = Base64::encode([0u8; 4]);
    let params = [Value::String(payload)];
    let err = (handler.callback())(&server, &params).expect_err("invalid tx bytes");
    let rpc_error: RpcError = err;
    assert_eq!(rpc_error.code(), RpcError::invalid_params().code());
    assert!(
        rpc_error
            .data()
            .unwrap_or_default()
            .contains("Invalid Transaction Format")
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn send_raw_transaction_accepts_valid_transaction() {
    let settings = ProtocolSettings::default();
    let system = test_system_with(settings.clone());
    let server = RpcServer::new(system.clone(), RpcServerConfig::default());
    let handlers = RpcServerNode::register_handlers();
    let handler = find_handler(&handlers, "sendrawtransaction");

    let keypair = KeyPair::from_private_key(&[0x44u8; 32]).expect("keypair");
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
    let payload = Base64::encode(tx.to_bytes());
    let params = [Value::String(payload)];
    let result =
        tokio::task::block_in_place(|| (handler.callback())(&server, &params)).expect("send raw");
    let hash = result.get("hash").and_then(Value::as_str).expect("hash");
    assert_eq!(hash, tx.hash().to_string());
}

#[tokio::test(flavor = "multi_thread")]
async fn send_raw_transaction_rejects_notary_sponsored_transaction_without_deposit() {
    let settings = ProtocolSettings::default();
    let system = test_system_with(settings.clone());
    let server = RpcServer::new(system, RpcServerConfig::default());
    let handlers = RpcServerNode::register_handlers();
    let handler = find_handler(&handlers, "sendrawtransaction");

    let payer_key = KeyPair::from_private_key(&[0x65u8; 32]).expect("payer keypair");
    let payer = payer_key.get_script_hash();
    let notary = Notary::new().hash();
    let mut tx = Transaction::new();
    tx.set_nonce(2);
    tx.set_network_fee(1_0000_0000);
    tx.set_system_fee(0);
    tx.set_valid_until_block(1);
    tx.set_script(vec![OpCode::PUSH1.byte()]);
    tx.set_attributes(vec![TransactionAttribute::NotaryAssisted(
        NotaryAssisted::new(1),
    )]);
    tx.set_signers(vec![
        Signer::new(notary, WitnessScope::NONE),
        Signer::new(payer, WitnessScope::GLOBAL),
    ]);

    let sign_data = get_sign_data_vec(&tx, settings.network).expect("sign data");
    let signature = payer_key.sign(&sign_data).expect("sign");
    let mut invocation = Vec::with_capacity(signature.len() + 2);
    invocation.push(OpCode::PUSHDATA1.byte());
    invocation.push(signature.len() as u8);
    invocation.extend_from_slice(&signature);
    tx.set_witnesses(vec![
        Witness::empty(),
        Witness::new_with_scripts(invocation, payer_key.get_verification_script()),
    ]);

    let payload = Base64::encode(tx.to_bytes());
    let params = [Value::String(payload)];
    let err = tokio::task::block_in_place(|| (handler.callback())(&server, &params))
        .expect_err("missing Notary deposit");
    let rpc_error: RpcError = err;
    assert_eq!(rpc_error.code(), RpcError::insufficient_funds().code());
}

#[tokio::test(flavor = "multi_thread")]
async fn send_raw_transaction_reports_insufficient_funds() {
    let settings = ProtocolSettings::default();
    let system = test_system_with(settings.clone());
    let server = RpcServer::new(system.clone(), RpcServerConfig::default());
    let handlers = RpcServerNode::register_handlers();
    let handler = find_handler(&handlers, "sendrawtransaction");

    let keypair = KeyPair::from_private_key(&[0x66u8; 32]).expect("keypair");
    let tx = build_signed_transaction(&settings, &keypair, 3, 0);
    let payload = Base64::encode(tx.to_bytes());
    let params = [Value::String(payload)];

    let err = tokio::task::block_in_place(|| (handler.callback())(&server, &params))
        .expect_err("insufficient funds");
    let rpc_error: RpcError = err;
    assert_eq!(rpc_error.code(), RpcError::insufficient_funds().code());
}

#[tokio::test(flavor = "multi_thread")]
async fn send_raw_transaction_reports_invalid_signature() {
    let settings = ProtocolSettings::default();
    let system = test_system_with(settings.clone());
    let server = RpcServer::new(system.clone(), RpcServerConfig::default());
    let handlers = RpcServerNode::register_handlers();
    let handler = find_handler(&handlers, "sendrawtransaction");

    let keypair = KeyPair::from_private_key(&[0x77u8; 32]).expect("keypair");
    let account = keypair.get_script_hash();
    let mut store = system.context().store_snapshot_cache();
    mint_gas(
        &mut store,
        &settings,
        account,
        BigInt::from(50_0000_0000i64),
    );
    store.commit();

    let mut tx = build_signed_transaction(&settings, &keypair, 4, 0);
    if let Some(witness) = tx.witnesses_mut().get_mut(0) {
        let mut invocation_script = witness.invocation_script().to_vec();
        if let Some(last) = invocation_script.last_mut() {
            *last ^= 0x01;
        }
        witness.set_invocation_script(invocation_script);
    }

    let payload = Base64::encode(tx.to_bytes());
    let params = [Value::String(payload)];
    let err = tokio::task::block_in_place(|| (handler.callback())(&server, &params))
        .expect_err("invalid signature");
    let rpc_error: RpcError = err;
    assert_eq!(rpc_error.code(), RpcError::invalid_signature().code());
}

#[tokio::test(flavor = "multi_thread")]
async fn send_raw_transaction_reports_invalid_size() {
    let settings = ProtocolSettings::default();
    let system = test_system_with(settings.clone());
    let server = RpcServer::new(system, RpcServerConfig::default());
    let handlers = RpcServerNode::register_handlers();
    let handler = find_handler(&handlers, "sendrawtransaction");

    let keypair = KeyPair::from_private_key(&[0x88u8; 32]).expect("keypair");
    let mut tx = Transaction::new();
    tx.set_nonce(13);
    tx.set_network_fee(0);
    tx.set_system_fee(0);
    tx.set_valid_until_block(1);
    tx.set_signers(vec![Signer::new(
        keypair.get_script_hash(),
        WitnessScope::GLOBAL,
    )]);
    tx.set_attributes(vec![TransactionAttribute::OracleResponse(
        OracleResponse::new(1, OracleResponseCode::Success, vec![0u8; MAX_RESULT_SIZE]),
    )]);
    tx.set_script(vec![OpCode::PUSH0.byte(); u16::MAX as usize]);
    tx.set_witnesses(vec![Witness::empty()]);

    let payload = Base64::encode(tx.to_bytes());
    let params = [Value::String(payload)];
    let err = tokio::task::block_in_place(|| (handler.callback())(&server, &params))
        .expect_err("invalid size");
    let rpc_error: RpcError = err;
    assert_eq!(rpc_error.code(), RpcError::invalid_size().code());
}

#[tokio::test(flavor = "multi_thread")]
async fn send_raw_transaction_reports_invalid_script() {
    let settings = ProtocolSettings::default();
    let system = test_system_with(settings.clone());
    let server = RpcServer::new(system, RpcServerConfig::default());
    let handlers = RpcServerNode::register_handlers();
    let handler = find_handler(&handlers, "sendrawtransaction");

    let keypair = KeyPair::from_private_key(&[0x11u8; 32]).expect("keypair");
    let tx = build_signed_transaction_with(
        &settings,
        &keypair,
        8,
        0,
        1_0000_0000,
        1,
        vec![0xff],
        Vec::new(),
    );
    let payload = Base64::encode(tx.to_bytes());
    let params = [Value::String(payload)];
    let err = tokio::task::block_in_place(|| (handler.callback())(&server, &params))
        .expect_err("invalid script");
    let rpc_error: RpcError = err;
    assert_eq!(rpc_error.code(), RpcError::invalid_script().code());
}

#[tokio::test(flavor = "multi_thread")]
async fn send_raw_transaction_reports_invalid_attribute() {
    let settings = ProtocolSettings::default();
    let system = test_system_with(settings.clone());
    let server = RpcServer::new(system.clone(), RpcServerConfig::default());
    let handlers = RpcServerNode::register_handlers();
    let handler = find_handler(&handlers, "sendrawtransaction");

    let keypair = KeyPair::from_private_key(&[0x22u8; 32]).expect("keypair");
    let account = keypair.get_script_hash();
    let mut store = system.context().store_snapshot_cache();
    mint_gas(
        &mut store,
        &settings,
        account,
        BigInt::from(50_0000_0000i64),
    );
    store.commit();

    let attributes = vec![TransactionAttribute::not_valid_before(5)];
    let tx = build_signed_transaction_with(
        &settings,
        &keypair,
        9,
        0,
        1_0000_0000,
        1,
        vec![OpCode::PUSH1.byte()],
        attributes,
    );
    let payload = Base64::encode(tx.to_bytes());
    let params = [Value::String(payload)];
    let err = tokio::task::block_in_place(|| (handler.callback())(&server, &params))
        .expect_err("invalid attribute");
    let rpc_error: RpcError = err;
    assert_eq!(rpc_error.code(), RpcError::invalid_attribute().code());
}

#[tokio::test(flavor = "multi_thread")]
async fn send_raw_transaction_reports_expired_transaction() {
    let settings = ProtocolSettings::default();
    let system = test_system_with(settings.clone());
    let server = RpcServer::new(system, RpcServerConfig::default());
    let handlers = RpcServerNode::register_handlers();
    let handler = find_handler(&handlers, "sendrawtransaction");

    let keypair = KeyPair::from_private_key(&[0x33u8; 32]).expect("keypair");
    let tx = build_signed_transaction_with(
        &settings,
        &keypair,
        10,
        0,
        1_0000_0000,
        0,
        vec![OpCode::PUSH1.byte()],
        Vec::new(),
    );
    let payload = Base64::encode(tx.to_bytes());
    let params = [Value::String(payload)];
    let err = tokio::task::block_in_place(|| (handler.callback())(&server, &params))
        .expect_err("expired transaction");
    let rpc_error: RpcError = err;
    assert_eq!(rpc_error.code(), RpcError::expired_transaction().code());
}

#[tokio::test(flavor = "multi_thread")]
async fn send_raw_transaction_reports_policy_failed() {
    let settings = ProtocolSettings::default();
    let system = test_system_with(settings.clone());
    let server = RpcServer::new(system.clone(), RpcServerConfig::default());
    let handlers = RpcServerNode::register_handlers();
    let handler = find_handler(&handlers, "sendrawtransaction");

    let keypair = KeyPair::from_private_key(&[0x44u8; 32]).expect("keypair");
    let account = keypair.get_script_hash();
    let policy = PolicyContract::new();
    let mut store = system.context().store_snapshot_cache();
    let key = StorageKey::create_with_uint160(policy.id(), 15, &account);
    store.add(key, StorageItem::from_bytes(Vec::new()));
    store.commit();

    let tx = build_signed_transaction_with(
        &settings,
        &keypair,
        11,
        0,
        1_0000_0000,
        1,
        vec![OpCode::PUSH1.byte()],
        Vec::new(),
    );
    let payload = Base64::encode(tx.to_bytes());
    let params = [Value::String(payload)];
    let err = tokio::task::block_in_place(|| (handler.callback())(&server, &params))
        .expect_err("policy failed");
    let rpc_error: RpcError = err;
    assert_eq!(rpc_error.code(), RpcError::policy_failed().code());
}

#[tokio::test(flavor = "multi_thread")]
async fn send_raw_transaction_reports_already_in_pool() {
    let settings = ProtocolSettings::default();
    let system = test_system_with(settings.clone());
    let server = RpcServer::new(system.clone(), RpcServerConfig::default());
    let handlers = RpcServerNode::register_handlers();
    let handler = find_handler(&handlers, "sendrawtransaction");

    let keypair = KeyPair::from_private_key(&[0x55u8; 32]).expect("keypair");
    let account = keypair.get_script_hash();
    let mut store = system.context().store_snapshot_cache();
    mint_gas(
        &mut store,
        &settings,
        account,
        BigInt::from(50_0000_0000i64),
    );
    store.commit();

    let tx = build_signed_transaction(&settings, &keypair, 12, 0);
    let mempool = system.mempool();
    let mut pool = mempool.lock();
    let result = pool.try_add(tx.clone(), store.data_cache(), &settings);
    assert_eq!(result, VerifyResult::Succeed);
    drop(pool);

    let payload = Base64::encode(tx.to_bytes());
    let params = [Value::String(payload)];
    let err = tokio::task::block_in_place(|| (handler.callback())(&server, &params))
        .expect_err("already in pool");
    let rpc_error: RpcError = err;
    assert_eq!(rpc_error.code(), RpcError::already_in_pool().code());
}

#[tokio::test(flavor = "multi_thread")]
async fn send_raw_transaction_reports_already_exists() {
    let settings = ProtocolSettings::default();
    let system = test_system_with(settings.clone());
    let server = RpcServer::new(system.clone(), RpcServerConfig::default());
    let handlers = RpcServerNode::register_handlers();
    let handler = find_handler(&handlers, "sendrawtransaction");

    let keypair = KeyPair::from_private_key(&[0x55u8; 32]).expect("keypair");
    let tx = build_signed_transaction(&settings, &keypair, 2, 0);
    let mut store = system.context().store_snapshot_cache();
    persist_transaction_record(&mut store, &tx, 1);

    let payload = Base64::encode(tx.to_bytes());
    let params = [Value::String(payload)];
    let err = tokio::task::block_in_place(|| (handler.callback())(&server, &params))
        .expect_err("already exists");
    let rpc_error: RpcError = err;
    assert_eq!(rpc_error.code(), RpcError::already_exists().code());
    assert_eq!(rpc_error.message(), RpcError::already_exists().message());
    assert_eq!(rpc_error.data(), Some("AlreadyExists"));
}

#[tokio::test(flavor = "multi_thread")]
async fn submit_block_rejects_invalid_base64() {
    let system = test_system();
    let server = RpcServer::new(system, RpcServerConfig::default());
    let handlers = RpcServerNode::register_handlers();
    let handler = find_handler(&handlers, "submitblock");

    let params = [Value::String("not_base64".to_string())];
    let err = (handler.callback())(&server, &params).expect_err("invalid base64");
    let rpc_error: RpcError = err;
    assert_eq!(rpc_error.code(), RpcError::invalid_params().code());
}

#[tokio::test(flavor = "multi_thread")]
async fn submit_block_rejects_invalid_block_bytes() {
    let system = test_system();
    let server = RpcServer::new(system, RpcServerConfig::default());
    let handlers = RpcServerNode::register_handlers();
    let handler = find_handler(&handlers, "submitblock");

    let payload = Base64::encode([0u8; 4]);
    let params = [Value::String(payload)];
    let err = (handler.callback())(&server, &params).expect_err("invalid block bytes");
    let rpc_error: RpcError = err;
    assert_eq!(rpc_error.code(), RpcError::invalid_params().code());
    assert!(
        rpc_error
            .data()
            .unwrap_or_default()
            .contains("Invalid Block Format:")
    );
}
