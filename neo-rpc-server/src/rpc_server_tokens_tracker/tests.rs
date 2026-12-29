use super::*;
use crate::rpc_server_settings::RpcServerConfig;
use crate::tokens_tracker::{
    Nep11Tracker, Nep11TransferKey, Nep17Tracker, Nep17TransferKey, TokenBalance, TokenTransfer,
    TokensTrackerService, TokensTrackerSettings, find_prefix, find_range,
};
use neo_cryptography::Base64;
use neo_cryptography::Hex;
use neo_execution::NativeContract;
use neo_execution::application_engine::{ApplicationEngine, TEST_MODE_GAS};
use neo_execution::contract_state::{ContractState, NefFile};
use neo_execution::manifest::{
    ContractAbi, ContractManifest, ContractMethodDescriptor, ContractParameterDefinition,
};
use neo_execution::native::contract_management::ContractManagement;
use neo_execution::native::{GasToken, StdLib};
use neo_primitives::UInt256;
use neo_primitives::codec::{Serializable, SerializableExtensions as SerializableExt};
use neo_primitives::{CallFlags, ContractParameterType, TriggerType, UInt160};
use neo_storage::persistence::Store;
use neo_storage::persistence::StoreProvider;
use neo_storage::persistence::providers::MemoryStoreProvider;
use neo_system::NeoSystem;
use neo_vm::OpCode;
use neo_vm::ScriptBuilder;
use neo_vm::VmState as VMState;
use neo_wallets::helper::Helper as WalletHelper;
use num_bigint::BigInt;
use num_traits::ToPrimitive;
use serde_json::json;
use std::collections::HashMap;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use crate::test_support::{find_handler, store_contract_state, test_system};

fn create_tracker_store() -> Arc<dyn Store> {
    let provider = MemoryStoreProvider::new();
    provider
        .get_store("tokens")
        .expect("memory store available")
}

fn write_tracker_entry<K, V>(store: &Arc<dyn Store>, prefix: u8, key: &K, value: &V)
where
    K: Serializable,
    V: Serializable,
{
    let mut key_bytes = Vec::with_capacity(1 + key.size());
    key_bytes.push(prefix);
    key_bytes.extend_from_slice(&key.to_array().expect("serialize key"));
    let value_bytes = value.to_array().expect("serialize value");

    let mut snapshot = store.snapshot();
    let snapshot = Arc::get_mut(&mut snapshot).expect("unique snapshot");
    snapshot
        .put(key_bytes, value_bytes)
        .expect("storage put failed");
    snapshot.commit();
}

fn attach_tokens_tracker(
    system: &Arc<NeoSystem>,
    store: Arc<dyn Store>,
    enabled_trackers: Vec<String>,
    track_history: bool,
) {
    let mut settings = TokensTrackerSettings::default();
    settings.enabled_trackers = enabled_trackers;
    settings.track_history = track_history;
    settings.network = system.settings().network;

    let service = Arc::new(TokensTrackerService::new(settings, store));
    system
        .add_service::<TokensTrackerService, _>(Arc::clone(&service))
        .expect("register tokens tracker service");
}

/// Writes the contract state through a snapshot of the system store.
fn persist_contract(system: &Arc<NeoSystem>, contract: &ContractState) {
    store_contract_state(&mut system.context().store_snapshot_cache(), contract);
}

fn emit_map_entry_string(builder: &mut ScriptBuilder, key: &str, value: &str) {
    builder.emit_opcode(OpCode::DUP);
    builder.emit_push_string(key);
    builder.emit_push_string(value);
    builder.emit_opcode(OpCode::SETITEM);
}

fn emit_map_entry_null(builder: &mut ScriptBuilder, key: &str) {
    builder.emit_opcode(OpCode::DUP);
    builder.emit_push_string(key);
    builder.emit_opcode(OpCode::PUSHNULL);
    builder.emit_opcode(OpCode::SETITEM);
}

fn emit_map_entry_bytes(builder: &mut ScriptBuilder, key: &str, value: &[u8]) {
    builder.emit_opcode(OpCode::DUP);
    builder.emit_push_string(key);
    builder.emit_push_byte_array(value);
    builder.emit_opcode(OpCode::SETITEM);
}

fn build_nep11_properties_contract() -> ContractState {
    let mut script = ScriptBuilder::new();
    script.emit_opcode(OpCode::DROP);
    script.emit_opcode(OpCode::NEWMAP);
    emit_map_entry_string(&mut script, "name", "Example NFT");
    emit_map_entry_string(&mut script, "image", "ipfs://example");
    emit_map_entry_null(&mut script, "tokenURI");
    emit_map_entry_bytes(&mut script, "extra", &[1u8, 2, 3]);
    script.emit_opcode(OpCode::RET);

    let nef = NefFile::new("nep11-properties".to_string(), script.to_array());
    let mut manifest = ContractManifest::new("Nep11Properties".to_string());
    manifest.supported_standards.push("NEP-11".to_string());

    let parameter =
        ContractParameterDefinition::new("tokenId".to_string(), ContractParameterType::ByteArray)
            .expect("parameter");
    let method = ContractMethodDescriptor::new(
        "properties".to_string(),
        vec![parameter],
        ContractParameterType::Map,
        0,
        true,
    )
    .expect("method");
    manifest.abi = ContractAbi::new(vec![method], Vec::new());

    let hash = ContractState::calculate_hash(&UInt160::zero(), nef.checksum, &manifest.name);
    ContractState::new(9, hash, nef, manifest)
}

#[tokio::test(flavor = "multi_thread")]
async fn get_nep17_balances_reports_asset_metadata() {
    let system = test_system();
    let store = create_tracker_store();
    attach_tokens_tracker(
        &system,
        Arc::clone(&store),
        vec!["NEP-17".to_string()],
        true,
    );

    let gas_token = GasToken::new();
    let asset = gas_token.hash();
    let contract = gas_token
        .contract_state(system.settings(), 0)
        .expect("gas contract");
    persist_contract(&system, &contract);
    let store_cache = system.store_cache();
    let snapshot = Arc::new(store_cache.data_cache().clone());
    let contract_lookup = ContractManagement::get_contract_from_snapshot(snapshot.as_ref(), &asset)
        .expect("contract lookup");
    assert!(contract_lookup.is_some());
    let mut script = ScriptBuilder::new();
    emit_contract_call(&mut script, &asset, "decimals").expect("emit decimals");
    emit_contract_call(&mut script, &asset, "symbol").expect("emit symbol");
    let mut engine = ApplicationEngine::new(
        TriggerType::Application,
        None,
        snapshot.clone(),
        None,
        system.settings().clone(),
        TEST_MODE_GAS,
        None,
        neo_execution::native::composition::default_native_services(),
    )
    .expect("engine");
    engine
        .load_script(script.to_array(), CallFlags::ALL, Some(asset))
        .expect("load script");
    engine.execute().expect("execute");
    assert_eq!(
        engine.state(),
        VMState::HALT,
        "fault: {:?}",
        engine.fault_exception()
    );
    let result_stack = engine.result_stack();
    let symbol_item = result_stack.peek(0).expect("symbol item");
    let decimals_item = result_stack.peek(1).expect("decimals item");
    let symbol_bytes = symbol_item.as_bytes().expect("symbol bytes");
    let symbol = String::from_utf8(symbol_bytes).expect("symbol utf8");
    let decimals = decimals_item
        .as_integer()
        .expect("decimals integer")
        .to_u32()
        .expect("decimals u32");
    assert_eq!(symbol, "GAS");
    assert_eq!(decimals, 8);
    assert!(query_asset_metadata(snapshot.as_ref(), system.settings(), &asset).is_some());
    let user = UInt160::from_bytes(&[1u8; 20]).expect("user hash");
    let balance = TokenBalance {
        balance: BigInt::from(42),
        last_updated_block: 7,
    };
    let key = Nep17BalanceKey::new(user, asset);
    let (balance_prefix, _, _) = Nep17Tracker::rpc_prefixes();
    write_tracker_entry(&store, balance_prefix, &key, &balance);
    let mut prefix = Vec::with_capacity(1 + UInt160::LENGTH);
    prefix.push(balance_prefix);
    prefix.extend_from_slice(&user.to_bytes());
    let entries = find_prefix::<Nep17BalanceKey, TokenBalance>(store.as_ref(), &prefix, 100)
        .expect("find prefix");
    assert_eq!(entries.len(), 1);

    let server = RpcServer::new(system, RpcServerConfig::default());
    let handlers = RpcServerTokensTracker::register_handlers();
    let handler = find_handler(&handlers, "getnep17balances");

    let address = WalletHelper::to_address(&user, server.system().settings().address_version);
    let params = [Value::String(address.clone())];
    let result = (handler.callback())(&server, &params).expect("getnep17balances");
    let obj = result.as_object().expect("result object");
    assert_eq!(
        obj.get("address").and_then(Value::as_str),
        Some(address.as_str())
    );

    let balances = obj
        .get("balance")
        .and_then(Value::as_array)
        .expect("balance array");
    assert_eq!(balances.len(), 1);
    let entry = balances[0].as_object().expect("balance entry");
    assert_eq!(
        entry.get("assethash").and_then(Value::as_str),
        Some(asset.to_string().as_str())
    );
    assert_eq!(entry.get("name").and_then(Value::as_str), Some("GasToken"));
    assert_eq!(entry.get("symbol").and_then(Value::as_str), Some("GAS"));
    assert_eq!(entry.get("decimals").and_then(Value::as_str), Some("8"));
    assert_eq!(entry.get("amount").and_then(Value::as_str), Some("42"));
    assert_eq!(
        entry.get("lastupdatedblock").and_then(Value::as_u64),
        Some(7)
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn get_nep11_balances_groups_tokens_by_asset() {
    let system = test_system();
    let store = create_tracker_store();
    attach_tokens_tracker(
        &system,
        Arc::clone(&store),
        vec!["NEP-11".to_string()],
        true,
    );

    let gas_token = GasToken::new();
    let asset = gas_token.hash();
    let contract = gas_token
        .contract_state(system.settings(), 0)
        .expect("gas contract");
    persist_contract(&system, &contract);

    let user = UInt160::from_bytes(&[6u8; 20]).expect("user hash");
    let token_a = vec![0x01];
    let token_b = vec![0x02, 0x03];
    let key_a = Nep11BalanceKey::new(user, asset, token_a.clone());
    let key_b = Nep11BalanceKey::new(user, asset, token_b.clone());
    let (balance_prefix, _, _) = Nep11Tracker::rpc_prefixes();

    write_tracker_entry(
        &store,
        balance_prefix,
        &key_a,
        &TokenBalance {
            balance: BigInt::from(5),
            last_updated_block: 10,
        },
    );
    write_tracker_entry(
        &store,
        balance_prefix,
        &key_b,
        &TokenBalance {
            balance: BigInt::from(7),
            last_updated_block: 11,
        },
    );

    let server = RpcServer::new(system, RpcServerConfig::default());
    let handlers = RpcServerTokensTracker::register_handlers();
    let handler = find_handler(&handlers, "getnep11balances");

    let address = WalletHelper::to_address(&user, server.system().settings().address_version);
    let params = [Value::String(address.clone())];
    let result = (handler.callback())(&server, &params).expect("getnep11balances");
    let obj = result.as_object().expect("result object");
    assert_eq!(
        obj.get("address").and_then(Value::as_str),
        Some(address.as_str())
    );

    let balances = obj
        .get("balance")
        .and_then(Value::as_array)
        .expect("balance array");
    assert_eq!(balances.len(), 1);
    let entry = balances[0].as_object().expect("balance entry");
    assert_eq!(
        entry.get("assethash").and_then(Value::as_str),
        Some(asset.to_string().as_str())
    );
    assert_eq!(entry.get("name").and_then(Value::as_str), Some("GasToken"));
    assert_eq!(entry.get("symbol").and_then(Value::as_str), Some("GAS"));
    assert_eq!(entry.get("decimals").and_then(Value::as_str), Some("8"));

    let tokens = entry
        .get("tokens")
        .and_then(Value::as_array)
        .expect("tokens array");
    assert_eq!(tokens.len(), 2);
    let mut token_map: HashMap<String, (String, u64)> = HashMap::new();
    for token in tokens {
        let token_obj = token.as_object().expect("token entry");
        let token_id = token_obj
            .get("tokenid")
            .and_then(Value::as_str)
            .expect("tokenid")
            .to_string();
        let amount = token_obj
            .get("amount")
            .and_then(Value::as_str)
            .expect("amount")
            .to_string();
        let last = token_obj
            .get("lastupdatedblock")
            .and_then(Value::as_u64)
            .expect("lastupdatedblock");
        token_map.insert(token_id, (amount, last));
    }

    let token_a_key = Hex::encode(&token_a);
    let token_b_key = Hex::encode(&token_b);
    assert_eq!(token_map.get(&token_a_key), Some(&(String::from("5"), 10)));
    assert_eq!(token_map.get(&token_b_key), Some(&(String::from("7"), 11)));
}

#[test]
fn token_records_read_signed_amounts_with_a_32_byte_limit() {
    use neo_primitives::codec::{IoError, MemoryReader};

    for len in [0_u8, 1, 31, 32, 33] {
        for byte in [0x7f, 0x80] {
            let amount = vec![byte; usize::from(len)];
            let expected = BigInt::from_signed_bytes_le(&amount);
            let mut balance = vec![len];
            balance.extend_from_slice(&amount);
            balance.extend_from_slice(&u32::MAX.to_le_bytes());
            balance.push(42);
            let mut transfer = vec![0; UInt160::LENGTH + 4 + UInt256::LENGTH];
            transfer.push(len);
            transfer.extend_from_slice(&amount);
            transfer.push(42);
            let mut br = MemoryReader::new(&balance);
            let mut tr = MemoryReader::new(&transfer);
            let b = TokenBalance::deserialize(&mut br);
            let t = TokenTransfer::deserialize(&mut tr);
            if len > 32 {
                assert!(matches!(b, Err(IoError::Format)));
                assert!(matches!(t, Err(IoError::Format)));
            } else {
                let b = b.unwrap();
                assert_eq!(b.balance, expected);
                assert_eq!(b.last_updated_block, u32::MAX);
                assert_eq!(t.unwrap().amount, expected);
                assert_eq!(br.remaining(), 1);
                assert_eq!(tr.remaining(), 1);
            }
        }
    }
}

fn limited_balance_server() -> (RpcServer, Arc<dyn Store>) {
    let system = test_system();
    let store = create_tracker_store();
    let settings = TokensTrackerSettings {
        enabled_trackers: vec!["NEP-11".into(), "NEP-17".into()],
        network: system.settings().network,
        max_results: 1,
        ..Default::default()
    };
    system
        .add_service::<TokensTrackerService, _>(TokensTrackerService::new(settings, store.clone()))
        .unwrap();
    (RpcServer::new(system, RpcServerConfig::default()), store)
}

fn write_both_balances(store: &Arc<dyn Store>, user: UInt160, asset: UInt160) {
    let value = TokenBalance {
        balance: BigInt::from(1),
        last_updated_block: 3,
    };
    write_tracker_entry(
        store,
        Nep17Tracker::rpc_prefixes().0,
        &Nep17BalanceKey::new(user, asset),
        &value,
    );
    write_tracker_entry(
        store,
        Nep11Tracker::rpc_prefixes().0,
        &Nep11BalanceKey::new(user, asset, vec![1]),
        &value,
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn reconciliation_checks_tracker_binding_in_the_balance_snapshot() {
    let (server, store) = limited_balance_server();
    let system = server.system();
    let network = system.settings().network;
    let genesis = system.genesis_block().hash();
    let balances = || {
        crate::exchange_api::get_batch_nep17_balances(
            &server,
            &[json!([UInt160::zero().to_string()])],
        )
        .unwrap()
    };
    let service = system
        .get_service::<TokensTrackerService>()
        .unwrap()
        .unwrap();
    service
        .commit_external_deltas_at(Default::default(), 0)
        .unwrap();
    let legacy = balances();
    assert_eq!(legacy["height_consistent"], true);
    assert_eq!(legacy["tracker_binding_verified"], false);
    assert_eq!(legacy["tracker_indexed_height"], 0);
    assert_eq!(service.last_indexed_height(), Some(0));
    let set_marker = |value: Vec<u8>| {
        let mut snapshot = store.try_snapshot().unwrap();
        let snapshot = Arc::get_mut(&mut snapshot).unwrap();
        snapshot.put(vec![0xfd], value).unwrap();
        snapshot.try_commit().unwrap();
    };
    for value in [vec![], vec![0; 39], vec![0; 41]] {
        set_marker(value);
        let report = balances();
        assert_eq!(report["height_consistent"], false);
        assert_eq!(report["tracker_binding_verified"], false);
    }
    for (magic, height, hash) in [
        (network, 0_u32, UInt256::zero()),
        (network ^ 1, 0, genesis),
        (network, 1, genesis),
    ] {
        let mut value = magic.to_be_bytes().to_vec();
        value.extend_from_slice(&height.to_be_bytes());
        value.extend_from_slice(hash.as_byte_slice());
        set_marker(value);
        let report = balances();
        assert_eq!(report["height_consistent"], false);
        assert_eq!(report["tracker_binding_verified"], false);
    }
    service.reset_store_after_rollback().unwrap();
    service
        .commit_external_deltas_with_tip(Default::default(), 0, Some(genesis))
        .unwrap();
    let report = balances();
    assert_eq!(report["height_consistent"], true);
    assert_eq!(report["tracker_binding_verified"], true);
    service
        .commit_external_deltas_with_tip(Default::default(), 1, Some(UInt256::zero()))
        .unwrap();
    let ahead = balances();
    assert_eq!(ahead["tracker_indexed_height"], 1);
    assert_eq!(ahead["height_consistent"], false);
    assert_eq!(ahead["tracker_binding_verified"], false);

    // Move the ledger past the tracker and then publish the matching cursor.
    let tip = UInt256::from_bytes(&[0x22; 32]).unwrap();
    let ledger = neo_execution::native::LedgerContract::new();
    let mut chain = system.context().store_snapshot_cache();
    let (key, value) = ledger.encode_block_hash_entry(2, &tip);
    chain.add(key, value);
    ledger
        .set_current_block_state(chain.data_cache(), &tip, 2)
        .unwrap();
    chain.try_commit().unwrap();
    let behind = balances();
    assert_eq!(behind["blockindex"], 2);
    assert_eq!(behind["tracker_indexed_height"], 1);
    assert_eq!(behind["height_consistent"], false);
    assert_eq!(behind["tracker_binding_verified"], false);
    service
        .commit_external_deltas_with_tip(Default::default(), 2, Some(tip))
        .unwrap();
    let caught_up = balances();
    assert_eq!(caught_up["height_consistent"], true);
    assert_eq!(caught_up["tracker_binding_verified"], true);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn reconciliation_reports_skipped_nep17_balances_even_at_the_bound_tip() {
    let (server, store) = limited_balance_server();
    let system = server.system();
    let network = system.settings().network;
    let hash = system.genesis_block().hash();
    let balances = || {
        crate::exchange_api::get_batch_nep17_balances(
            &server,
            &[json!([
                UInt160::zero().to_string(),
                UInt160::zero().to_string()
            ])],
        )
        .unwrap()
    };
    for standard in ["NEP-17", "NEP-11"] {
        let writer = TokensTrackerService::new(
            TokensTrackerSettings {
                network,
                enabled_trackers: vec![standard.into()],
                track_history: false,
                ..Default::default()
            },
            store.clone(),
        );
        writer.reset_store_after_rollback().unwrap();
        writer
            .commit_external_deltas_with_tip(Default::default(), 0, Some(hash))
            .unwrap();
        let report = balances();
        assert_eq!(report["height_consistent"], true);
        assert_eq!(report["tracker_binding_verified"], true);
        assert_eq!(report["accounts"].as_array().unwrap().len(), 2);
        let missing = standard == "NEP-11";
        assert_eq!(report["accounts"][0]["balances_complete"], !missing);
        assert_eq!(report["accounts"][1]["balances_complete"], !missing);
        assert_eq!(
            report["nep17_balance_gap"],
            if missing {
                json!({"reason":"skipped","height":0})
            } else {
                Value::Null
            }
        );
    }
    let mut view = store.try_snapshot().unwrap();
    let writer = Arc::get_mut(&mut view).unwrap();
    writer.put(b"\xfeTCAP\x01".to_vec(), vec![0; 2]).unwrap();
    writer.try_commit().unwrap();
    drop(view);
    let report = balances();
    assert_eq!(
        report["nep17_balance_gap"],
        json!({"reason":"invalid_record"})
    );
    assert_eq!(report["accounts"][0]["balances_complete"], false);
    system.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn reconciliation_tracks_unresolved_nep17_balances_across_retries_and_ranges() {
    use crate::tokens_tracker::{Tracker, trackers::tracker_base::TEST_RPC_TIMEOUT};
    use neo_execution::ledger::ApplicationExecuted;
    use neo_storage::persistence::DeltaRecordingStore;
    use neo_vm::NotifyEventArgs;

    let system = test_system();
    let store = create_tracker_store();
    attach_tokens_tracker(&system, store.clone(), vec!["NEP-17".into()], false);
    let server = RpcServer::new(system.clone(), RpcServerConfig::default());
    let token = |amount: i32| {
        let mut script = ScriptBuilder::new();
        script.emit_push_int(0);
        script.emit_opcode(OpCode::RET);
        let symbol = script.len() as i32;
        script.emit_push_string("TEST");
        script.emit_opcode(OpCode::RET);
        let offset = script.len() as i32;
        script.emit_opcode(OpCode::DROP);
        script.emit_push_int(amount.into());
        script.emit_opcode(OpCode::RET);
        let mut contract = token_with_metadata(script, symbol);
        contract.id += amount;
        contract.manifest.supported_standards.push("NEP-17".into());
        let owner =
            ContractParameterDefinition::new("owner".into(), ContractParameterType::Hash160)
                .unwrap();
        contract.manifest.abi.methods.push(
            ContractMethodDescriptor::new(
                "balanceOf".into(),
                vec![owner],
                ContractParameterType::Integer,
                offset,
                true,
            )
            .unwrap(),
        );
        persist_contract(&system, &contract);
        contract.hash
    };
    let (positive, cleared) = (token(7), token(0));
    let [stale, missing, untouched] = [1, 2, 3].map(|byte| UInt160::from([byte; 20]));
    write_tracker_entry(
        &store,
        Nep17Tracker::rpc_prefixes().0,
        &Nep17BalanceKey::new(stale, cleared),
        &TokenBalance {
            balance: 42.into(),
            last_updated_block: 0,
        },
    );
    let event = |asset, account: UInt160| {
        NotifyEventArgs::new_with_optional_container(
            None,
            asset,
            "Transfer",
            vec![
                StackItem::null(),
                StackItem::from_byte_string(account.to_bytes()),
                StackItem::from_int(1),
            ],
        )
    };
    let block = system.genesis_block();
    let view = system.context().store_snapshot_cache();
    let persist = |db: Arc<dyn Store>, events| {
        let mut tracker = Nep17Tracker::new(db, 100, false, system.clone());
        let execution = ApplicationExecuted::new(
            None,
            TriggerType::PostPersist,
            VMState::HALT,
            None,
            0,
            Vec::new(),
            events,
            Vec::new(),
        );
        tracker.reset_batch();
        tracker.on_persist(&block, view.data_cache(), &[execution]);
        tracker.commit().unwrap();
    };
    let report = || {
        crate::exchange_api::get_batch_nep17_balances(
            &server,
            &[json!([
                stale.to_string(),
                missing.to_string(),
                untouched.to_string(),
                stale.to_string()
            ])],
        )
        .unwrap()
    };

    // Only index-time balanceOf fails. Metadata is available at read time.
    let timeout = TEST_RPC_TIMEOUT.replace(std::time::Duration::ZERO);
    persist(
        store.clone(),
        vec![
            event(positive, stale),
            event(positive, missing),
            event(cleared, stale),
        ],
    );
    TEST_RPC_TIMEOUT.set(timeout);
    let first = report();
    assert_eq!(first["height_consistent"], true);
    assert_eq!(first["tracker_binding_verified"], true);
    assert_eq!(first["nep17_balance_gap"], Value::Null);
    assert_eq!(first["accounts"][0]["balance"][0]["amount"], "42");
    assert_eq!(first["accounts"][1]["balance"], json!([]));
    assert_eq!(first["accounts"][2]["balances_complete"], true);
    for index in [0, 1, 3] {
        assert_eq!(first["accounts"][index]["metadata_timed_out"], false);
        assert_eq!(
            first["accounts"][index]["balances_complete"], false,
            "{first}"
        );
    }
    let standard =
        RpcServerTokensTracker::get_nep17_balances(&server, &[json!(stale.to_string())]).unwrap();
    assert_eq!(standard["balance"], first["accounts"][0]["balance"]);
    assert!(standard.get("balances_complete").is_none());

    // Resolving one asset cannot clear a different unresolved asset on the same account.
    persist(
        store.clone(),
        vec![event(positive, stale), event(positive, missing)],
    );
    let partial = report();
    assert_eq!(partial["accounts"][0]["balances_complete"], false);
    assert_eq!(partial["accounts"][1]["balances_complete"], true);
    assert_eq!(partial["accounts"][1]["balance"][0]["amount"], "7");

    // A fresh range worker sees neither the stale row nor the pending repair.
    let delta = Arc::new(DeltaRecordingStore::new());
    persist(delta.clone(), vec![event(cleared, stale)]);
    let rows = delta.take_deltas();
    assert_eq!(rows.values().filter(|row| row.is_none()).count(), 2);
    system
        .get_service::<TokensTrackerService>()
        .unwrap()
        .unwrap()
        .commit_external_range(rows, Some(0), 0, Some(block.hash()))
        .unwrap();
    let repaired = report();
    assert_eq!(repaired["height_consistent"], true);
    assert_eq!(repaired["tracker_binding_verified"], true);
    for index in [0, 1, 3] {
        let account = &repaired["accounts"][index];
        assert_eq!(account["balances_complete"], true, "{repaired}");
        assert_eq!(account["balance"].as_array().unwrap().len(), 1);
        assert_eq!(account["balance"][0]["amount"], "7");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn reconciliation_reports_only_ncsp_seeds_matching_the_pinned_chain() {
    let (server, store) = limited_balance_server();
    let system = server.system();
    let network = system.settings().network;
    let cutoff = UInt256::from([0x11; 32]);
    let tip = UInt256::from([0x22; 32]);
    let ledger = neo_execution::native::LedgerContract::new();
    let mut chain = system.context().store_snapshot_cache();
    for (height, hash) in [(1, cutoff), (2, tip)] {
        let (key, value) = ledger.encode_block_hash_entry(height, &hash);
        chain.add(key, value);
    }
    ledger
        .set_current_block_state(chain.data_cache(), &tip, 2)
        .unwrap();
    chain.try_commit().unwrap();
    let service = system
        .get_service::<TokensTrackerService>()
        .unwrap()
        .unwrap();
    service
        .commit_external_deltas_with_tip(Default::default(), 2, Some(tip))
        .unwrap();
    let balances = || {
        crate::exchange_api::get_batch_nep17_balances(
            &server,
            &[json!([UInt160::zero().to_string()])],
        )
        .unwrap()
    };
    let write = |bytes: Vec<u8>| {
        let mut snapshot = store.try_snapshot().unwrap();
        let snapshot = Arc::get_mut(&mut snapshot).unwrap();
        snapshot.put(b"\xfeNCSP\x01".to_vec(), bytes).unwrap();
        snapshot.try_commit().unwrap();
    };
    let marker = |network: u32, height: u32, hash: UInt256, hints: u64, verified: u64| {
        let mut bytes = network.to_be_bytes().to_vec();
        bytes.extend_from_slice(&height.to_be_bytes());
        bytes.extend_from_slice(hash.as_byte_slice());
        bytes.extend_from_slice(&hints.to_be_bytes());
        bytes.extend_from_slice(&verified.to_be_bytes());
        bytes
    };
    assert!(balances()["ncsp_balance_seed"].is_null());
    for invalid in [
        vec![0; 55],
        vec![0; 57],
        marker(network ^ 1, 1, cutoff, 0, 0),
        marker(network, 0, system.genesis_block().hash(), 0, 0),
        marker(network, 1, tip, 0, 0),
        marker(network, 3, tip, 0, 0),
        marker(network, 1, cutoff, 1, 2),
        marker(network, 1, cutoff, 50_000_001, 0),
    ] {
        write(invalid);
        let report = balances();
        assert!(report["ncsp_balance_seed"].is_null());
        assert_eq!(report["tracker_binding_verified"], true);
        assert_eq!(report["height_consistent"], true);
    }
    for (hints, verified) in [(0, 0), (1, 0), (3, 1), (50_000_000, 0)] {
        write(marker(network, 1, cutoff, hints, verified));
        let report = balances();
        assert_eq!(
            report["ncsp_balance_seed"],
            json!({
                "cutoff_height": 1,
                "cutoff_hash": cutoff.to_string(),
                "holder_hints": hints,
                "nep17_verified_rows": verified,
            })
        );
        assert_eq!(report["accounts"][0]["balances_complete"], true);
    }
    // Replace the origin immediately after the tracker pins its read. Only
    // the next request can see this change, even with the same cursor.
    let mut next = store.try_snapshot().unwrap();
    Arc::get_mut(&mut next)
        .unwrap()
        .delete(b"\xfeNCSP\x01".to_vec())
        .unwrap();
    let pending = parking_lot::Mutex::new(Some(next));
    store.on_new_snapshot(Box::new(move |_, _| {
        if let Some(mut snapshot) = pending.lock().take() {
            Arc::get_mut(&mut snapshot).unwrap().try_commit().unwrap();
        }
    }));
    assert_eq!(balances()["ncsp_balance_seed"]["holder_hints"], 50_000_000);
    assert!(balances()["ncsp_balance_seed"].is_null());

    write(marker(network, 1, cutoff, 0, 0));
    let mut legacy = store.try_snapshot().unwrap();
    let legacy = Arc::get_mut(&mut legacy).unwrap();
    legacy.delete(vec![0xfd]).unwrap();
    legacy.try_commit().unwrap();
    let anonymous = balances();
    assert_eq!(anonymous["height_consistent"], true);
    assert_eq!(anonymous["tracker_binding_verified"], false);
    assert!(anonymous["ncsp_balance_seed"].is_null());
    service
        .commit_external_deltas_with_tip(Default::default(), 2, Some(tip))
        .unwrap();
    assert!(balances()["ncsp_balance_seed"].is_null());
    write(marker(network, 1, cutoff, 0, 0));
    service
        .commit_external_deltas_with_tip(Default::default(), 3, Some(tip))
        .unwrap();
    let ahead = balances();
    assert_eq!(ahead["height_consistent"], false);
    assert!(ahead["ncsp_balance_seed"].is_null());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn tracker_metadata_timeout_allows_retry_on_the_same_snapshot() {
    check_metadata_timeout(false);
    check_metadata_timeout(true);
}

fn check_metadata_timeout(by_offset: bool) {
    use crate::tokens_tracker::trackers::tracker_base::TEST_RPC_TIMEOUT;
    let (server, store) = limited_balance_server();
    let system = server.system();
    if by_offset {
        // Exercise the alternate native-hash path with a stored non-native ID.
        let mut contract = clock_sensitive_token();
        contract.hash = GasToken::contract_hash();
        let mut chain = system.context().store_snapshot_cache();
        stage_token_deployment(&BalanceContext::new(chain.data_cache()), &contract);
        chain.try_commit().unwrap();
    }
    let user = UInt160::zero();
    let second = UInt160::from([1; 20]);
    let empty = UInt160::from([2; 20]);
    for account in [user, second] {
        write_tracker_entry(
            &store,
            Nep17Tracker::rpc_prefixes().0,
            &Nep17BalanceKey::new(account, GasToken::contract_hash()),
            &TokenBalance {
                balance: BigInt::from(12345),
                last_updated_block: 0,
            },
        );
    }
    system
        .get_service::<TokensTrackerService>()
        .unwrap()
        .unwrap()
        .commit_external_deltas_with_tip(Default::default(), 0, Some(system.genesis_block().hash()))
        .unwrap();
    let report = |server: &RpcServer| {
        crate::exchange_api::get_batch_nep17_balances(
            server,
            &[json!([
                user.to_string(),
                second.to_string(),
                empty.to_string(),
                user.to_string()
            ])],
        )
    };
    let standard = |server: &RpcServer| {
        RpcServerTokensTracker::get_nep17_balances(server, &[json!(user.to_string())])
    };
    let other = RpcServer::new(system.clone(), RpcServerConfig::default());
    let timeout = TEST_RPC_TIMEOUT.replace(std::time::Duration::ZERO);
    let first = report(&server);
    let legacy = standard(&other);
    TEST_RPC_TIMEOUT.set(timeout);

    let first = first.unwrap();
    assert_eq!(first["height_consistent"], true);
    assert_eq!(first["tracker_binding_verified"], true);
    for index in [0, 1, 3] {
        let account = &first["accounts"][index];
        assert_eq!(account["balances_complete"], false);
        assert_eq!(account["metadata_timed_out"], true);
        assert_eq!(account["balance"], json!([]));
    }
    assert_eq!(first["accounts"][2]["metadata_timed_out"], false);
    assert_eq!(first["accounts"][2]["balances_complete"], true);
    let legacy = legacy.unwrap();
    assert_eq!(legacy["balance"], json!([]));
    assert!(legacy.get("metadata_timed_out").is_none());
    // Cross-check both cache writers and both readers without a new block.
    let retry = report(&other).unwrap();
    assert_eq!(retry["blockhash"], first["blockhash"]);
    assert_eq!(retry["accounts"][0]["balances_complete"], true, "{retry}");
    assert_eq!(retry["accounts"][0]["metadata_timed_out"], false);
    assert_eq!(
        retry["accounts"][0]["balance"][0]["symbol"],
        if by_offset { "DYN" } else { "GAS" }
    );
    assert_eq!(retry["accounts"][0]["balance"][0]["amount"], "12345");
    assert_eq!(standard(&server).unwrap()["balance"][0]["amount"], "12345");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn tracker_slow_asset_does_not_starve_gas_metadata() {
    use crate::tokens_tracker::trackers::tracker_base::TEST_RPC_TIMEOUT;
    let (server, store) = limited_balance_server();
    let system = server.system();

    let mut script = ScriptBuilder::new();
    // decimals() returns 0 immediately; symbol() loops until per-asset timeout or gas limit.
    script.emit_push_int(0);
    script.emit_opcode(OpCode::RET);
    let symbol = script.len() as i32;
    script.emit_jump(OpCode::JMP, 0).unwrap();
    let mut slow = token_with_metadata(script, symbol);
    slow.hash = UInt160::from([0x01; 20]);
    let mut chain = system.context().store_snapshot_cache();
    stage_token_deployment(&BalanceContext::new(chain.data_cache()), &slow);
    chain.try_commit().unwrap();

    let user = UInt160::from([0x09; 20]);
    for asset in [slow.hash, GasToken::contract_hash()] {
        write_tracker_entry(
            &store,
            Nep17Tracker::rpc_prefixes().0,
            &Nep17BalanceKey::new(user, asset),
            &TokenBalance {
                balance: BigInt::from(12345),
                last_updated_block: 0,
            },
        );
    }
    system
        .get_service::<TokensTrackerService>()
        .unwrap()
        .unwrap()
        .commit_external_deltas_with_tip(Default::default(), 0, Some(system.genesis_block().hash()))
        .unwrap();

    let prev = TEST_RPC_TIMEOUT.replace(std::time::Duration::from_millis(100));
    let single = RpcServerTokensTracker::get_nep17_balances(&server, &[json!(user.to_string())]);
    let batch =
        crate::exchange_api::get_batch_nep17_balances(&server, &[json!([user.to_string()])]);
    TEST_RPC_TIMEOUT.set(prev);

    let single = single.unwrap();
    let single_balances = single["balance"].as_array().expect("balance array");
    assert!(
        single_balances
            .iter()
            .any(|b| b["symbol"] == "GAS" && b["amount"] == "12345"),
        "GAS must survive slow asset before it: {single}"
    );
    let batch = batch.unwrap();
    let batch_balances = batch["accounts"][0]["balance"]
        .as_array()
        .expect("batch balance array");
    assert!(
        batch_balances
            .iter()
            .any(|b| b["symbol"] == "GAS" && b["amount"] == "12345"),
        "batch GAS must survive slow asset before it: {batch}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn nep11_max_results_counts_timed_out_asset_after_deadline() {
    use crate::rpc_server_tokens_tracker::helpers::{CachedAssetHead, asset_balances_raw};
    use crate::tokens_tracker::trackers::tracker_base::TEST_RPC_TIMEOUT;
    let (server, store) = limited_balance_server();
    let system = server.system();
    let user = UInt160::from([0x0a; 20]);

    let a1 = UInt160::from([0x01; 20]);
    let a2 = UInt160::from([0x02; 20]);
    for (id, hash) in [(21, a1), (22, a2)] {
        let mut script = ScriptBuilder::new();
        script.emit_push_int(0);
        script.emit_opcode(OpCode::RET);
        let symbol = script.len() as i32;
        script.emit_push_string("NFT");
        script.emit_opcode(OpCode::RET);
        let mut contract = token_with_metadata(script, symbol);
        contract.id = id;
        contract.hash = hash;
        let mut chain = system.context().store_snapshot_cache();
        stage_token_deployment(&BalanceContext::new(chain.data_cache()), &contract);
        chain.try_commit().unwrap();
        write_tracker_entry(
            &store,
            Nep11Tracker::rpc_prefixes().0,
            &Nep11BalanceKey::new(user, hash, vec![1]),
            &TokenBalance {
                balance: BigInt::from(1),
                last_updated_block: 0,
            },
        );
    }
    system
        .get_service::<TokensTrackerService>()
        .unwrap()
        .unwrap()
        .commit_external_deltas_with_tip(Default::default(), 0, Some(system.genesis_block().hash()))
        .unwrap();

    // Warm only a2 into asset_metadata_cache so a1 is an uncached miss.
    let snap = system.store().try_snapshot().unwrap();
    let view = snap.pinned_rpc_view().expect("view");
    drop(snap);
    server.asset_metadata_cache.insert_metadata(
        view,
        a2,
        &Ok(CachedAssetHead::new(
            a2,
            "NFT2".to_string(),
            Some("NFT2".to_string()),
            "0".to_string(),
        )),
        0,
    );

    // With max_results = 1 and an expired deadline, timed-out a1 counts against
    // remaining, so cached a2 must not bypass the cap.
    let prev = TEST_RPC_TIMEOUT.replace(std::time::Duration::ZERO);
    let bounded = asset_balances_raw::<Nep11BalanceKey>(
        &server,
        &[json!(user.to_string())],
        crate::rpc_server_tokens_tracker::helpers::NEP_11,
    )
    .unwrap();
    TEST_RPC_TIMEOUT.set(prev);
    assert!(bounded.1.is_empty(), "a2 must not bypass max_results=1");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn tracker_consistency_rejects_balance_rows_ahead_of_the_checkpoint() {
    let (server, store) = limited_balance_server();
    let system = server.system();
    let service = system
        .get_service::<TokensTrackerService>()
        .unwrap()
        .unwrap();
    service
        .commit_external_deltas_with_tip(Default::default(), 0, Some(system.genesis_block().hash()))
        .unwrap();
    let user = UInt160::zero();
    let other = UInt160::from_bytes(&[1; 20]).unwrap();
    let report = || {
        crate::exchange_api::get_batch_nep17_balances(
            &server,
            &[json!([user.to_string(), other.to_string()])],
        )
        .unwrap()
    };
    let update = |height| {
        write_tracker_entry(
            &store,
            Nep17Tracker::rpc_prefixes().0,
            &Nep17BalanceKey::new(user, GasToken::contract_hash()),
            &TokenBalance {
                balance: BigInt::from(1),
                last_updated_block: height,
            },
        );
    };
    update(0);
    let healthy = report();
    assert_eq!(healthy["height_consistent"], true);
    assert_eq!(healthy["tracker_binding_verified"], true);
    assert_eq!(healthy["accounts"][0]["balances_complete"], true);

    // A tracker can have published rows for one standard before the other
    // failed, leaving the shared checkpoint at the height of a restored chain.
    update(1);
    let partial = report();
    assert_eq!(partial["tracker_indexed_height"], 0);
    assert_eq!(partial["height_consistent"], false);
    assert_eq!(partial["tracker_binding_verified"], true);
    assert_eq!(partial["accounts"][0]["balance"][0]["lastupdatedblock"], 1);
    assert_eq!(partial["accounts"][0]["balances_complete"], false);
    assert_eq!(partial["accounts"][1]["balances_complete"], true);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn reconciliation_reports_incomplete_balances_and_preserves_address_order() {
    let (server, store) = limited_balance_server();
    let user = UInt160::from_bytes(&[42; 20]).unwrap();
    let other = UInt160::from_bytes(&[43; 20]).unwrap();
    let balances = || {
        crate::exchange_api::get_batch_nep17_balances(
            &server,
            &[json!([
                user.to_string(),
                other.to_string(),
                user.to_string()
            ])],
        )
        .unwrap()
    };
    write_both_balances(&store, user, GasToken::contract_hash());
    let first = balances();
    assert_eq!(first["accounts"][0]["balance"].as_array().unwrap().len(), 1);
    assert_eq!(first["accounts"][0]["balances_complete"], true);
    assert_eq!(first["height_consistent"], false);
    assert_eq!(first["tracker_binding_verified"], false);
    assert!(first["tracker_indexed_height"].is_null());
    write_both_balances(
        &store,
        user,
        neo_execution::native::NeoToken::contract_hash(),
    );
    let next = balances();
    assert_eq!(next["accounts"][0]["balances_complete"], false);
    assert_eq!(next["accounts"][0]["metadata_timed_out"], false);
    assert_eq!(next["accounts"][0]["balance"].as_array().unwrap().len(), 1);
    assert_eq!(next["accounts"][1]["balances_complete"], true);
    assert_eq!(next["accounts"][1]["balance"], json!([]));
    assert_eq!(next["accounts"][0], next["accounts"][2]);
    write_both_balances(&store, other, UInt160::from_bytes(&[1; 20]).unwrap());
    let unavailable = balances();
    assert_eq!(unavailable["accounts"][1]["balances_complete"], false);
    assert_eq!(unavailable["accounts"][1]["metadata_timed_out"], false);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn tracker_consistency_never_combines_balance_pages_across_commits() {
    let system = test_system();
    let store = create_tracker_store();
    attach_tokens_tracker(&system, store.clone(), vec!["NEP-11".into()], true);
    let server = RpcServer::new(system, RpcServerConfig::default());
    let user = UInt160::zero();
    let params = [json!(user.to_string())];
    let prepare = |height| {
        let value = TokenBalance {
            balance: BigInt::from(height),
            last_updated_block: height,
        }
        .to_array()
        .unwrap();
        let mut snapshot = store.snapshot();
        let writer = Arc::get_mut(&mut snapshot).unwrap();
        for id in 0..65 {
            let mut key = vec![Nep11Tracker::rpc_prefixes().0];
            key.extend(
                Nep11BalanceKey::new(user, GasToken::contract_hash(), vec![id])
                    .to_array()
                    .unwrap(),
            );
            writer.put(key, value.clone()).unwrap();
        }
        snapshot
    };
    Arc::get_mut(&mut prepare(1)).unwrap().try_commit().unwrap();
    let pending = parking_lot::Mutex::new(Some(prepare(2)));
    store.on_new_snapshot(Box::new(move |_, _| {
        if let Some(mut snapshot) = pending.lock().take() {
            Arc::get_mut(&mut snapshot).unwrap().try_commit().unwrap();
        }
    }));
    let read = || RpcServerTokensTracker::get_nep11_balances(&server, &params);
    match read() {
        Ok(result) => {
            let tokens = result["balance"][0]["tokens"].as_array().unwrap();
            assert_eq!(tokens.len(), 65);
            assert_eq!(tokens[0]["amount"], tokens[64]["amount"]);
        }
        Err(err) => {
            assert_eq!(err.code(), -32603);
            assert!(err.data().unwrap().contains("retry"));
        }
    }
    let stable = read().unwrap();
    let tokens = stable["balance"][0]["tokens"].as_array().unwrap();
    assert_eq!(tokens.len(), 65);
    assert!(tokens.iter().all(|row| row["amount"] == "2"));
    let raw = RpcServerTokensTracker::get_nep11_balances_raw(&server, &params).unwrap();
    assert_eq!(serde_json::from_slice::<Value>(&raw).unwrap(), stable);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn balance_pages_count_results_instead_of_missing_contracts() {
    let (server, store) = limited_balance_server();
    let gas = GasToken::new().hash();
    let handlers = RpcServerTokensTracker::register_handlers();
    let user = UInt160::from_bytes(&[42; 20]).unwrap();
    let methods = ["getnep11balances", "getnep17balances"];
    let balances = |method, account: UInt160| {
        find_handler(&handlers, method).callback()(&server, &[json!(account.to_string())])
    };

    write_both_balances(&store, user, gas);
    let mut inserted = 0;
    for missing in [0, 9, 10, 11, 63, 64, 65] {
        while inserted < missing {
            inserted += 1;
            write_both_balances(&store, user, UInt160::from_bytes(&[inserted; 20]).unwrap());
        }
        for method in methods {
            let result = balances(method, user).unwrap();
            assert_eq!(
                result["balance"][0]["assethash"],
                gas.to_string(),
                "{method} after {missing} missing assets"
            );
        }
    }

    // A short page of missing contracts must not spill into the next account.
    let previous = UInt160::from_bytes(&[41; 20]).unwrap();
    for n in 1..=11 {
        write_both_balances(&store, previous, UInt160::from_bytes(&[n; 20]).unwrap());
    }
    for method in methods {
        assert_eq!(balances(method, previous).unwrap()["balance"], json!([]));
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn balance_pages_decode_only_rows_visited_before_the_result_limit() {
    let (server, store) = limited_balance_server();
    let user = UInt160::zero();
    let gas = GasToken::new().hash();
    write_both_balances(&store, user, gas);
    for n in 1..=11 {
        write_both_balances(&store, user, UInt160::from_bytes(&[n; 20]).unwrap());
    }

    for (standard, is_nft) in [(NEP_11, true), (NEP_17, false)] {
        let method = format!("{}balances", standard.family);
        let handlers = RpcServerTokensTracker::register_handlers();
        let query = find_handler(&handlers, &method).callback();
        let params = [json!(user.to_string())];
        let insert_bad_value = |id, bytes| {
            let asset = UInt160::from_bytes(&[id; 20]).unwrap();
            let mut key = vec![(standard.prefixes)().0];
            key.extend(if is_nft {
                Nep11BalanceKey::new(user, asset, vec![1])
                    .to_array()
                    .unwrap()
            } else {
                Nep17BalanceKey::new(user, asset).to_array().unwrap()
            });
            let mut batch = store.snapshot();
            let writer = Arc::get_mut(&mut batch).unwrap();
            writer.put(key, bytes).unwrap();
            writer.try_commit().unwrap();
        };
        let mut oversized = vec![33];
        oversized.extend_from_slice(&[0; 33 + 4]);
        insert_bad_value(0xff, oversized.clone());
        assert!(query(&server, &params).is_ok());
        // The same malformed data is an error before the result limit,
        // even on a missing contract that would otherwise be skipped.
        for (bytes, detail) in [
            (oversized, "VarInt value is greater than max: 33/32"),
            (vec![], "Position 0 + Wanted 1 is exceeded boundary(0)"),
            (
                vec![0xfd, 1],
                "Position 1 + Wanted 2 is exceeded boundary(2)",
            ),
            (vec![0xfe], "Position 1 + Wanted 4 is exceeded boundary(1)"),
            (vec![0xff], "Position 1 + Wanted 8 is exceeded boundary(1)"),
            (vec![0xfd, 33, 0], "VarInt value is greater than max: 33/32"),
            (vec![2, 1], "Position 1 + Wanted 2 is exceeded boundary(2)"),
            (
                vec![1, 1, 0],
                "Position 2 + Wanted 4 is exceeded boundary(3)",
            ),
        ] {
            insert_bad_value(12, bytes);
            let error = query(&server, &params).unwrap_err();
            assert_eq!(error.code(), -32603);
            assert_eq!(error.data(), Some(detail));
        }
        insert_bad_value(12, vec![0xfd, 1, 0, 0x80, 4, 0, 0, 0, 7]);
        assert!(query(&server, &params).is_ok());
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn balance_limits_count_metadata_failures_only_for_nep11() {
    let (server, store) = limited_balance_server();
    let user = UInt160::from_bytes(&[42; 20]).unwrap();
    let no_symbol = StdLib::new().hash();
    assert!(no_symbol.as_bytes() < GasToken::new().hash().as_bytes());
    write_both_balances(&store, user, no_symbol);
    write_both_balances(&store, user, GasToken::new().hash());

    let params = [json!(user.to_string())];
    let nep11 = RpcServerTokensTracker::get_nep11_balances(&server, &params).unwrap();
    let nep17 = RpcServerTokensTracker::get_nep17_balances(&server, &params).unwrap();
    assert_eq!(nep11["balance"], json!([]));
    assert_eq!(nep17["balance"][0]["symbol"], "GAS");
}

fn clock_sensitive_token() -> ContractState {
    let mut script = ScriptBuilder::new();
    script.emit_syscall("System.Runtime.GetTime").unwrap();
    script.emit_push_int(13);
    script.emit_opcode(OpCode::MOD);
    script.emit_opcode(OpCode::RET);
    let symbol = script.len() as i32;
    script.emit_push_string("DYN");
    script.emit_opcode(OpCode::RET);
    token_with_metadata(script, symbol)
}

fn token_with_metadata(mut script: ScriptBuilder, symbol: i32) -> ContractState {
    let props = script.len() as i32;
    script.emit_opcode(OpCode::DROP);
    script.emit_opcode(OpCode::NEWMAP);
    script.emit_opcode(OpCode::DUP);
    script.emit_push_string("clock");
    script.emit_syscall("System.Runtime.GetTime").unwrap();
    script.emit_opcode(OpCode::SETITEM);
    script.emit_opcode(OpCode::RET);

    let nef = NefFile::new("clock".to_string(), script.into_array());
    let mut manifest = ContractManifest::new("ClockFixture".to_string());
    let token =
        ContractParameterDefinition::new("tokenId".to_string(), ContractParameterType::ByteArray)
            .unwrap();
    let method = |name: &str, args, result, offset| {
        ContractMethodDescriptor::new(name.to_string(), args, result, offset, true).unwrap()
    };
    manifest.abi = ContractAbi::new(
        vec![
            method("decimals", vec![], ContractParameterType::Integer, 0),
            method("symbol", vec![], ContractParameterType::String, symbol),
            method("properties", vec![token], ContractParameterType::Map, props),
        ],
        vec![],
    );
    let hash = ContractState::calculate_hash(&UInt160::zero(), nef.checksum, &manifest.name);
    ContractState::new(11, hash, nef, manifest)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn token_metadata_keeps_signed_decimals_and_distinguishes_null_from_empty() {
    let (server, store) = limited_balance_server();
    let handlers = RpcServerTokensTracker::register_handlers();
    for (id, decimal_bytes, text, expected) in [
        (21, vec![0x80], None, Some("-128")),
        (22, vec![0, 0, 0, 0, 1], Some(""), Some("4294967296")),
        (23, vec![0xff; 32], Some("OK"), Some("-1")),
        (24, vec![0; 33], Some("OK"), None),
    ] {
        let mut script = ScriptBuilder::new();
        script.emit_push_byte_array(&decimal_bytes);
        script.emit_opcode(OpCode::RET);
        let symbol = script.len() as i32;
        if let Some(name) = text {
            script.emit_push_string(name);
        } else {
            script.emit_opcode(OpCode::PUSHNULL);
        }
        script.emit_opcode(OpCode::RET);
        let mut asset = token_with_metadata(script, symbol);
        asset.id = id;
        persist_contract(&server.system(), &asset);
        let owner = UInt160::from([id as u8; 20]);
        write_both_balances(&store, owner, asset.hash);
        for method in ["getnep11balances", "getnep17balances"] {
            let result =
                find_handler(&handlers, method).callback()(&server, &[json!(owner.to_string())])
                    .unwrap();
            let rows = result["balance"].as_array().unwrap();
            if let Some(decimals) = expected {
                assert_eq!(rows.len(), 1, "{method} {id}");
                assert_eq!(rows[0]["decimals"], decimals);
                assert_eq!(rows[0].get("symbol"), Some(&json!(text)));
            } else {
                assert!(rows.is_empty());
            }
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn token_queries_reject_bad_clocks_and_recover_without_masking_invalid_rows() {
    use neo_execution::native::PolicyContract;
    use neo_storage::{StorageItem, StorageKey};

    let (server, store) = limited_balance_server();
    let user = UInt160::from([19; 20]);
    let nft = clock_sensitive_token();
    let asset = nft.hash;
    write_both_balances(&store, user, asset);
    persist_contract(&server.system(), &nft);
    let handlers = RpcServerTokensTracker::register_handlers();
    let balances =
        |name| (find_handler(&handlers, name).callback())(&server, &[json!(user.to_string())]);
    let properties = || {
        (find_handler(&handlers, "getnep11properties").callback())(
            &server,
            &[json!(nft.hash.to_string()), json!("01")],
        )
    };
    let set_policy = |prefix, bytes| {
        let mut view = server.system().context().store_snapshot_cache();
        let key = StorageKey::create(PolicyContract::ID, prefix);
        let item = StorageItem::from_bytes(bytes);
        if view.get(&key).is_some() {
            view.try_update(key, item).unwrap();
        } else {
            view.try_add(key, item).unwrap();
        }
        view.try_commit().unwrap();
    };
    for prefix in [22, 23] {
        set_policy(prefix, vec![0xff]);
    }
    let genesis = server.system().context().genesis_block().timestamp();
    for (bytes, interval) in [
        (7100_u32.to_le_bytes().to_vec(), Some(7100_u64)),
        (vec![0xff], None),
        (vec![0, 0, 0, 0, 1], None),
        (3100_u32.to_le_bytes().to_vec(), Some(3100)),
    ] {
        set_policy(21, bytes);
        for name in ["getnep11balances", "getnep17balances"] {
            let result = balances(name).unwrap();
            if let Some(ms) = interval {
                assert_eq!(
                    result["balance"][0]["decimals"],
                    ((genesis + ms) % 13).to_string()
                );
            } else {
                assert_eq!(result["balance"], json!([]));
            }
        }
        if let Some(ms) = interval {
            let stamp = BigInt::from(genesis + ms).to_signed_bytes_le();
            assert_eq!(properties().unwrap()["clock"], Base64::encode(stamp));
        } else {
            assert_eq!(properties().unwrap_err().code(), -32603);
        }
    }

    // A projection failure skips metadata only. Storage records must still be decoded.
    set_policy(21, vec![0xff]);
    let mut key = vec![Nep17Tracker::rpc_prefixes().0];
    key.extend(Nep17BalanceKey::new(user, asset).to_array().unwrap());
    let mut batch = store.snapshot();
    let writer = Arc::get_mut(&mut batch).unwrap();
    writer.put(key, vec![33]).unwrap();
    writer.try_commit().unwrap();
    assert_eq!(balances("getnep17balances").unwrap_err().code(), -32603);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn balances_distinguish_empty_from_misdirected_native_deployments() {
    use neo_execution::native::NeoToken;
    use neo_execution::native::contract_management::PREFIX_CONTRACT;
    use neo_storage::{StorageItem, StorageKey};

    let mut tokens = [NeoToken::contract_hash(), GasToken::contract_hash()];
    tokens.sort_by(|a, b| a.as_byte_slice().cmp(b.as_byte_slice()));
    for (asset, other) in [(tokens[0], tokens[1]), (tokens[1], tokens[0])] {
        let (server, store) = limited_balance_server();
        let account = UInt160::from([42; 20]);
        write_both_balances(&store, account, asset);
        let handlers = RpcServerTokensTracker::register_handlers();
        let balances =
            |name| find_handler(&handlers, name).callback()(&server, &[json!(account.to_string())]);
        let key = StorageKey::create_with_uint160(ContractManagement::ID, PREFIX_CONTRACT, &asset);
        let original = server
            .system()
            .context()
            .store_snapshot_cache()
            .get(&key)
            .unwrap();
        let set = |item| {
            let mut view = server.system().context().store_snapshot_cache();
            view.try_update(key.clone(), item).unwrap();
            view.try_commit().unwrap();
        };

        set(StorageItem::from_bytes(Vec::new()));
        for name in ["getnep11balances", "getnep17balances"] {
            let error = balances(name).unwrap_err();
            assert_eq!(error.code(), -32603);
            assert_eq!(
                error.data(),
                Some("Position 0 + Wanted 1 is exceeded boundary(0)")
            );
        }
        let mut deployed =
            ContractManagement::deserialize_contract_state(original.value()).unwrap();
        deployed.hash = other;
        let encoded = deployed
            .serialize_binary_stack_value(&neo_vm::ExecutionEngineLimits::default())
            .unwrap();
        let conflicted = ContractManagement::deserialize_contract_state(&encoded).unwrap();
        assert_eq!(conflicted.hash, other);
        assert_eq!(conflicted.id, deployed.id);
        set(StorageItem::from_bytes(encoded));
        for name in ["getnep11balances", "getnep17balances"] {
            assert_eq!(balances(name).unwrap()["balance"], json!([]));
        }
        if asset == tokens[0] {
            write_both_balances(&store, account, other);
            // NEP-11 counts existing tokens, NEP-17 only complete metadata.
            assert_eq!(balances("getnep11balances").unwrap()["balance"], json!([]));
            assert_eq!(
                balances("getnep17balances").unwrap()["balance"][0]["assethash"],
                other.to_string()
            );
        }
        set(original);
        for name in ["getnep11balances", "getnep17balances"] {
            assert_eq!(
                balances(name).unwrap()["balance"][0]["assethash"],
                asset.to_string()
            );
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn native_balance_metadata_reuses_only_matching_deployments() {
    use neo_execution::native::NeoToken;
    use neo_execution::native::contract_management::PREFIX_CONTRACT;
    use neo_storage::{StorageKey, persistence::StorageAccessObserver};
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct Reads(StorageKey, AtomicUsize);
    impl StorageAccessObserver for Reads {
        fn on_read(&self, key: &StorageKey, _: bool) {
            if *key == self.0 {
                self.1.fetch_add(1, Ordering::Relaxed);
            }
        }
        fn on_find(&self, _: Option<&StorageKey>, _: &[StorageKey]) {}
        fn on_write(&self, _: &StorageKey) {}
    }

    let system = test_system();
    let view = system.try_read_snapshot().unwrap();
    let snapshot = view.data_cache();
    let context = BalanceContext::new(snapshot);
    for (asset, symbol) in [
        (GasToken::contract_hash(), "GAS"),
        (NeoToken::contract_hash(), "NEO"),
    ] {
        let key = StorageKey::create_with_uint160(ContractManagement::ID, PREFIX_CONTRACT, &asset);
        let reads = Arc::new(Reads(key, AtomicUsize::new(0)));
        snapshot.set_access_observer(Some(reads.clone()));
        let contract = ContractManagement::get_contract_from_snapshot(snapshot, &asset)
            .unwrap()
            .unwrap();
        let query = |record| {
            let mut gas = TEST_MODE_GAS;
            let row = asset_row(&context, system.settings(), &asset, record, &mut gas).unwrap();
            assert_eq!(row.head["symbol"], symbol);
            gas
        };
        let remaining = query(contract.clone());
        assert_eq!(reads.1.load(Ordering::Relaxed), 1, "{symbol}");
        let mut wrong_id = contract.clone();
        wrong_id.id = 1;
        assert_eq!(query(wrong_id), remaining);
        let fallback = reads.1.load(Ordering::Relaxed);
        assert!(fallback > 1);
        let mut wrong_hash = contract;
        wrong_hash.hash = UInt160::zero();
        assert_eq!(query(wrong_hash), remaining);
        assert!(reads.1.load(Ordering::Relaxed) > fallback);
    }
}

fn stage_token_deployment(context: &BalanceContext<'_>, contract: &ContractState) {
    use neo_execution::native::contract_management::PREFIX_CONTRACT;
    use neo_storage::{StorageItem, StorageKey};
    let key =
        StorageKey::create_with_uint160(ContractManagement::ID, PREFIX_CONTRACT, &contract.hash);
    let encoded = contract
        .serialize_binary_stack_value(&neo_vm::ExecutionEngineLimits::default())
        .unwrap();
    context
        .snapshot
        .try_update(key, StorageItem::from_bytes(encoded))
        .unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn native_metadata_binds_only_the_direct_balance_query() {
    use neo_execution::native::PolicyContract;
    use neo_storage::{StorageItem, StorageKey};
    let system = crate::test_support::test_system_with(neo_protocol::ProtocolSettings::mainnet());
    let snapshot = system.try_read_snapshot().unwrap();
    let context = BalanceContext::new(snapshot.data_cache());
    let asset = GasToken::contract_hash();
    let mut contract = ContractManagement::get_contract_from_snapshot(context.snapshot, &asset)
        .unwrap()
        .unwrap();
    let query = |record: &ContractState, budget: &mut i64| {
        asset_row(&context, system.settings(), &asset, record.clone(), budget)
    };
    let mut script = ScriptBuilder::new();
    for method in ["decimals", "symbol"] {
        emit_contract_call(&mut script, &asset, method).unwrap();
    }
    let ordinary = || {
        TrackerBase::run_script_allow_fault(
            context.snapshot,
            context.block(system.settings()),
            system.settings(),
            TEST_MODE_GAS,
            &script.to_array(),
            None,
        )
        .unwrap()
        .state()
    };
    for id in [377, 0] {
        contract.id = id;
        stage_token_deployment(&context, &contract);
        assert_eq!(ordinary(), VMState::FAULT);
        let mut short = 1_968_119;
        assert!(query(&contract, &mut short).is_none());
        let mut exact = 1_968_120;
        let row = query(&contract, &mut exact).unwrap();
        assert_eq!(row.head["symbol"], "GAS");
        assert_eq!(row.head["decimals"], "8");
        assert_eq!(exact, 0);
        assert_eq!(ordinary(), VMState::FAULT);
    }

    let blocked = StorageKey::create_with_uint160(
        PolicyContract::ID,
        PolicyContract::PREFIX_BLOCKED_ACCOUNT,
        &asset,
    );
    context
        .snapshot
        .try_add(blocked, StorageItem::from_bytes(vec![1]))
        .unwrap();
    let mut gas = TEST_MODE_GAS;
    assert!(query(&contract, &mut gas).is_none());
    assert!(gas < TEST_MODE_GAS);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn native_metadata_uses_the_active_syscall_offset() {
    use neo_execution::native::NeoToken;
    let system = crate::test_support::test_system_with(neo_protocol::ProtocolSettings::mainnet());
    let snapshot = system.try_read_snapshot().unwrap();
    let context = BalanceContext::new(snapshot.data_cache());
    let asset = NeoToken::contract_hash();
    let original = ContractManagement::get_contract_from_snapshot(context.snapshot, &asset)
        .unwrap()
        .unwrap();
    let methods = &original.manifest.abi;
    let d = methods.get_method_ref("decimals", 0).unwrap().offset;
    let s = methods.get_method_ref("symbol", 0).unwrap().offset;
    for id in [original.id, -77, 377] {
        for (doff, soff, decimals, symbol) in [
            (s, d, "5195086", ""),
            (s, s, "5195086", "NEO"),
            (d, d, "0", ""),
            (d, s, "0", "NEO"),
        ] {
            let mut record = original.clone();
            record.id = id;
            for method in &mut record.manifest.abi.methods {
                match method.name.as_str() {
                    "decimals" => method.offset = doff,
                    "symbol" => method.offset = soff,
                    _ => {}
                }
            }
            stage_token_deployment(&context, &record);
            let mut gas = TEST_MODE_GAS;
            let row = asset_row(&context, system.settings(), &asset, record, &mut gas).unwrap();
            assert_eq!(row.head["symbol"], symbol);
            assert_eq!(row.head["decimals"], decimals);
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn native_hash_does_not_replace_a_custom_metadata_script() {
    let system = test_system();
    let snapshot = system.try_read_snapshot().unwrap();
    let context = BalanceContext::new(snapshot.data_cache());
    let asset = GasToken::contract_hash();
    for fail in [false, true] {
        let mut script = ScriptBuilder::new();
        script.emit_push_int(2);
        script.emit_opcode(OpCode::RET);
        let symbol = script.len() as i32;
        if fail {
            script.emit_opcode(OpCode::ABORT);
        } else {
            script.emit_push_string("SIM");
        }
        script.emit_opcode(OpCode::RET);
        let mut record = token_with_metadata(script, symbol);
        record.hash = asset;
        stage_token_deployment(&context, &record);
        let mut gas = TEST_MODE_GAS;
        let row = asset_row(&context, system.settings(), &asset, record, &mut gas);
        assert!(gas < TEST_MODE_GAS);
        if fail {
            assert!(row.is_none());
        } else {
            let row = row.unwrap();
            assert_eq!(row.head["symbol"], "SIM");
            assert_eq!(row.head["decimals"], "2");
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn native_metadata_requires_the_entire_active_script() {
    let system = test_system();
    let snapshot = system.try_read_snapshot().unwrap();
    let context = BalanceContext::new(snapshot.data_cache());
    let asset = GasToken::contract_hash();
    let mut record = ContractManagement::get_contract_from_snapshot(context.snapshot, &asset)
        .unwrap()
        .unwrap();
    // Keep both entry points and a valid checksum but append an unreachable byte.
    record.id = 377;
    record.nef.script.push(OpCode::NOP.byte());
    record.nef.update_checksum();
    stage_token_deployment(&context, &record);
    let stored = ContractManagement::get_contract_from_snapshot(context.snapshot, &asset)
        .unwrap()
        .unwrap();
    assert_eq!(stored.nef.script, record.nef.script);
    let mut gas = TEST_MODE_GAS;
    assert!(asset_row(&context, system.settings(), &asset, stored, &mut gas).is_none());
    assert!(gas < TEST_MODE_GAS);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn native_metadata_deadline_is_distinct_from_gas_exhaustion() {
    use neo_execution::application_engine::contract::{
        run_rpc_native_token_metadata, run_rpc_native_token_metadata_with_status,
    };
    let system = test_system();
    let snapshot = system.try_read_snapshot().unwrap();
    let context = BalanceContext::new(snapshot.data_cache());
    let settings = system.settings();
    let block = context.block(settings).unwrap();
    let asset = GasToken::contract_hash();
    let timeout = crate::session::DEFAULT_RPC_VM_TIMEOUT;
    let run = |gas, deadline| {
        run_rpc_native_token_metadata_with_status(
            context.snapshot,
            block,
            settings,
            asset,
            gas,
            deadline,
        )
        .unwrap()
    };
    let normal = run(TEST_MODE_GAS, timeout);
    assert!(normal.stack.is_some());
    assert!(!normal.timed_out);
    let legacy = run_rpc_native_token_metadata(
        context.snapshot,
        block,
        settings,
        asset,
        TEST_MODE_GAS,
        timeout,
    )
    .unwrap();
    assert_eq!(legacy, (normal.fee_consumed, normal.stack));

    let short = run(normal.fee_consumed - 1, timeout);
    assert!(short.stack.is_none());
    assert!(!short.timed_out);
    let expired = run(TEST_MODE_GAS, std::time::Duration::ZERO);
    assert!(expired.stack.is_none());
    assert!(expired.timed_out);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn native_metadata_rejects_other_contracts() {
    let system = test_system();
    let snapshot = system.try_read_snapshot().unwrap();
    let context = BalanceContext::new(snapshot.data_cache());
    let block = context.block(system.settings()).unwrap();
    for target in [StdLib::new().hash(), UInt160::zero()] {
        assert!(
            neo_execution::application_engine::contract::run_rpc_native_token_metadata(
                context.snapshot,
                block,
                system.settings(),
                target,
                TEST_MODE_GAS,
                crate::session::DEFAULT_RPC_VM_TIMEOUT,
            )
            .is_err()
        );
    }
}

#[test]
fn balance_metadata_script_matches_csharp_dynamic_calls() {
    let mut script = ScriptBuilder::new();
    for method in ["decimals", "symbol"] {
        emit_contract_call(&mut script, &GasToken::contract_hash(), method).unwrap();
    }
    // Neo v3.11.6 EmitDynamicCall(GAS, "decimals") followed by "symbol".
    assert_eq!(
        Base64::encode(script.into_array()),
        concat!(
            "wh8MCGRlY2ltYWxzDBTPduKL0AYsSkeO41VhARMZ88+k0kFifVtS",
            "wh8MBnN5bWJvbAwUz3bii9AGLEpHjuNVYQETGfPPpNJBYn1bUg=="
        )
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn balance_metadata_accepts_exact_csharp_script_budget() {
    let system = crate::test_support::test_system_with(neo_protocol::ProtocolSettings::mainnet());
    let mut script = ScriptBuilder::new();
    script.emit_push_int(2);
    script.emit_opcode(OpCode::RET);
    let symbol = script.len() as i32;
    script.emit_push_string("SIM");
    script.emit_opcode(OpCode::RET);
    let custom = token_with_metadata(script, symbol);
    persist_contract(&system, &custom);

    let snapshot = system.try_read_snapshot().unwrap();
    let context = BalanceContext::new(snapshot.data_cache());
    // v3.11.6 ApplicationEngine.Run, mainnet before HF_Faun.
    for (asset, symbol, decimals, fee) in [
        (GasToken::contract_hash(), "GAS", "8", 1_968_120),
        (custom.hash, "SIM", "2", 1_968_330),
    ] {
        let query = |budget: &mut i64| {
            query_asset_metadata_budgeted(
                &context,
                system.settings(),
                &asset,
                budget,
                None,
                std::time::Instant::now() + TrackerBase::rpc_vm_timeout(),
            )
        };
        let mut short = fee - 1;
        assert_eq!(query(&mut short), Err(MetadataFailure::Unavailable));
        assert!(short <= 0);
        for extra in [0, 1] {
            let mut budget = fee + extra;
            assert_eq!(
                query(&mut budget),
                Ok((Some(symbol.to_string()), decimals.to_string()))
            );
            assert_eq!(budget, extra);
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn failed_metadata_calls_still_consume_the_balance_budget() {
    let system = test_system();
    let snapshot = system.try_read_snapshot().unwrap();
    let context = BalanceContext::new(snapshot.data_cache());
    let query = |asset: &UInt160, budget: &mut i64| {
        query_asset_metadata_budgeted(
            &context,
            system.settings(),
            asset,
            budget,
            None,
            std::time::Instant::now() + TrackerBase::rpc_vm_timeout(),
        )
    };
    let missing = StdLib::new().hash();
    let gas = GasToken::new().hash();
    let mut budget = TEST_MODE_GAS;
    assert_eq!(
        query(&missing, &mut budget),
        Err(MetadataFailure::Unavailable)
    );
    assert!(budget < TEST_MODE_GAS, "remaining budget: {budget}");
    let fault_fee = TEST_MODE_GAS - budget;
    assert_eq!(
        query(&missing, &mut budget),
        Err(MetadataFailure::Unavailable)
    );
    assert_eq!(budget, TEST_MODE_GAS - 2 * fault_fee);

    let mut fresh = TEST_MODE_GAS;
    let expected = query(&gas, &mut fresh).unwrap();
    let fee = TEST_MODE_GAS - fresh;
    let mut short = fee - 1;
    assert_eq!(query(&gas, &mut short), Err(MetadataFailure::Unavailable));
    assert!(short <= 0);
    let mut exact = fee;
    assert_eq!(query(&gas, &mut exact), Ok(expected));
    assert_eq!(exact, 0);
    assert_eq!(query(&gas, &mut exact), Err(MetadataFailure::Unavailable));
    assert_eq!(exact, 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn get_nep11_transfers_orders_by_timestamp_descending() {
    let system = test_system();
    let store = create_tracker_store();
    attach_tokens_tracker(
        &system,
        Arc::clone(&store),
        vec!["NEP-11".to_string()],
        true,
    );

    let user = UInt160::from_bytes(&[8u8; 20]).expect("user hash");
    let other = UInt160::from_bytes(&[9u8; 20]).expect("other hash");
    let asset = UInt160::from_bytes(&[10u8; 20]).expect("asset hash");
    let tx1 = UInt256::from_bytes(&[11u8; 32]).expect("tx1");
    let tx2 = UInt256::from_bytes(&[12u8; 32]).expect("tx2");

    let now_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("time")
        .as_millis() as u64;
    let t1 = now_ms - 1_000;
    let t2 = now_ms - 500;

    let (_, sent_prefix, received_prefix) = Nep11Tracker::rpc_prefixes();
    let token_a = vec![0xAA];
    let token_b = vec![0xBB, 0xCC];

    let sent_key_1 = Nep11TransferKey::new(user, t1, asset, token_a.clone(), 0);
    let sent_key_2 = Nep11TransferKey::new(user, t2, asset, token_b.clone(), 1);
    write_tracker_entry(
        &store,
        sent_prefix,
        &sent_key_1,
        &TokenTransfer {
            user_script_hash: other,
            block_index: 1,
            tx_hash: tx1,
            amount: BigInt::from(5),
        },
    );
    write_tracker_entry(
        &store,
        sent_prefix,
        &sent_key_2,
        &TokenTransfer {
            user_script_hash: other,
            block_index: 2,
            tx_hash: tx2,
            amount: BigInt::from(7),
        },
    );

    let received_key = Nep11TransferKey::new(user, t1, asset, token_a.clone(), 0);
    write_tracker_entry(
        &store,
        received_prefix,
        &received_key,
        &TokenTransfer {
            user_script_hash: UInt160::zero(),
            block_index: 3,
            tx_hash: tx1,
            amount: BigInt::from(11),
        },
    );

    let server = RpcServer::new(system, RpcServerConfig::default());
    let handlers = RpcServerTokensTracker::register_handlers();
    let handler = find_handler(&handlers, "getnep11transfers");

    let address = WalletHelper::to_address(&user, server.system().settings().address_version);
    let params = [
        Value::String(address.clone()),
        json!(t1 - 1),
        json!(now_ms + 1),
    ];
    let result = (handler.callback())(&server, &params).expect("getnep11transfers");
    let obj = result.as_object().expect("result object");
    assert_eq!(
        obj.get("address").and_then(Value::as_str),
        Some(address.as_str())
    );

    let sent = obj
        .get("sent")
        .and_then(Value::as_array)
        .expect("sent array");
    assert_eq!(sent.len(), 2);
    assert_eq!(sent[0].get("timestamp").and_then(Value::as_u64), Some(t2));
    assert_eq!(sent[1].get("timestamp").and_then(Value::as_u64), Some(t1));
    let token_b_hex = Hex::encode(&token_b);
    assert_eq!(
        sent[0].get("tokenid").and_then(Value::as_str),
        Some(token_b_hex.as_str())
    );

    let received = obj
        .get("received")
        .and_then(Value::as_array)
        .expect("received array");
    assert_eq!(received.len(), 1);
    assert!(received[0].get("transferaddress").unwrap().is_null());
    let token_a_hex = Hex::encode(&token_a);
    assert_eq!(
        received[0].get("tokenid").and_then(Value::as_str),
        Some(token_a_hex.as_str())
    );
}

#[test]
fn nep11_properties_follow_hex_and_preserve_exact_integer_keys() {
    let hash = Value::String(UInt160::zero().to_string());
    let decode =
        |token| parse_nep11_properties_params(&[hash.clone(), token], 0x35).map(|(_, id)| id);
    for (token, expected) in [
        (json!(""), ""),
        (json!("aB00cD"), "ab00cd"),
        (json!("000042"), "000042"),
        (json!(42), "42"),
        (json!(42.0), "42"),
        (json!(4.2e1), "42"),
        (json!(9007199254740992_u64), "9007199254740992"),
        (json!(9007199254740993_u64), "9007199254740993"),
        (json!(9999999999999999_u64), "9999999999999999"),
        (json!("18446744073709551615"), "18446744073709551615"),
    ] {
        assert_eq!(Hex::encode(decode(token).unwrap()), expected);
    }
    for token in [
        json!("0x0102"),
        json!("F"),
        json!("AQI="),
        json!("#token-1"),
        json!(" 42 "),
        json!(1),
        json!(-42),
        json!(4.2),
        json!(9007199254740992.0),
        json!(100000000000000000_u64),
        json!(true),
        json!([]),
        json!({}),
    ] {
        let err = decode(token).unwrap_err();
        assert_eq!(err.code(), -32602);
        assert_eq!(err.data(), Some("Invalid token ID"));
    }
    for params in [vec![hash.clone()], vec![hash, Value::Null]] {
        let err = parse_nep11_properties_params(&params, 0x35).unwrap_err();
        assert_eq!(err.data(), Some("Required parameter 'tokenId' is missing"));
    }
}

#[test]
fn nep11_property_bytes_preserve_vm_encoding_and_borrow_immutable_values() {
    let bytes = vec![0xff; 1024];
    let immutable = StackItem::from_byte_string(bytes.clone());
    let mutable = StackItem::from_buffer(bytes.clone());
    assert!(matches!(property_bytes(&immutable), Ok(Cow::Borrowed(slice)) if slice == bytes));
    assert!(matches!(property_bytes(&mutable), Ok(Cow::Owned(data)) if data == bytes));
    for item in [
        StackItem::from_int(-129),
        StackItem::Boolean(false),
        StackItem::Boolean(true),
    ] {
        assert_eq!(
            property_bytes(&item).unwrap().as_ref(),
            item.as_bytes().unwrap()
        );
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn get_nep11_properties_returns_expected_fields() {
    let system = test_system();
    let store = create_tracker_store();
    attach_tokens_tracker(&system, store, vec!["NEP-11".to_string()], true);

    let contract = build_nep11_properties_contract();
    let contract_hash = contract.hash;
    persist_contract(&system, &contract);

    let server = RpcServer::new(system, RpcServerConfig::default());
    let handlers = RpcServerTokensTracker::register_handlers();
    let handler = find_handler(&handlers, "getnep11properties");

    let address =
        WalletHelper::to_address(&contract_hash, server.system().settings().address_version);
    // C# parity (Nep11Tracker.GetNep11Properties in neo-modules): tokenId is
    // parsed with `params[1].AsString().HexToBytes()` - plain hex, no "0x"
    // prefix. Responses also emit token ids via ToHexString(), so request and
    // response share the same hex convention.
    let params = [Value::String(address), Value::String("0102".to_string())];
    let result = (handler.callback())(&server, &params).expect("getnep11properties");
    let obj = result.as_object().expect("properties object");
    assert_eq!(obj.get("name").and_then(Value::as_str), Some("Example NFT"));
    assert_eq!(
        obj.get("image").and_then(Value::as_str),
        Some("ipfs://example")
    );
    assert!(obj.get("tokenURI").unwrap().is_null());
    let extra_encoded = Base64::encode([1u8, 2, 3]);
    assert_eq!(
        obj.get("extra").and_then(Value::as_str),
        Some(extra_encoded.as_str())
    );
    let extended = find_handler(&handlers, "getnep11propertiesbycontracthashtokenid");
    for token in ["0x0102", "AQI=", "#token-1"] {
        let args = [params[0].clone(), json!(token)];
        assert_eq!(
            (handler.callback())(&server, &args).unwrap_err().code(),
            -32602
        );
        assert_eq!((extended.callback())(&server, &args).unwrap(), result);
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn get_nep11_properties_returns_empty_object_on_contract_fault() {
    let system = test_system();
    let store = create_tracker_store();
    attach_tokens_tracker(&system, store, vec!["NEP-11".to_string()], true);

    let mut script = ScriptBuilder::new();
    script.emit_opcode(OpCode::DROP);
    script.emit_opcode(OpCode::ABORT);
    let nef = NefFile::new("nep11-fault-props".to_string(), script.to_array());
    let mut manifest = ContractManifest::new("Nep11FaultProps".to_string());
    manifest.supported_standards.push("NEP-11".to_string());
    let parameter =
        ContractParameterDefinition::new("tokenId".to_string(), ContractParameterType::ByteArray)
            .expect("parameter");
    let method = ContractMethodDescriptor::new(
        "properties".to_string(),
        vec![parameter],
        ContractParameterType::Map,
        0,
        true,
    )
    .expect("method");
    manifest.abi = ContractAbi::new(vec![method], Vec::new());
    let hash = ContractState::calculate_hash(&UInt160::zero(), nef.checksum, &manifest.name);
    let contract = ContractState::new(10, hash, nef, manifest);
    persist_contract(&system, &contract);

    let server = RpcServer::new(system, RpcServerConfig::default());
    let handlers = RpcServerTokensTracker::register_handlers();
    let handler = find_handler(&handlers, "getnep11properties");

    let address = WalletHelper::to_address(&hash, server.system().settings().address_version);
    let params = [Value::String(address), Value::String("0102".to_string())];
    let err = (handler.callback())(&server, &params).expect_err("fault returns execution failed");
    assert_eq!(err.code(), RpcError::execution_failed().code());
}

#[tokio::test(flavor = "multi_thread")]
async fn get_nep17_transfers_orders_by_timestamp_descending() {
    let system = test_system();
    let store = create_tracker_store();
    attach_tokens_tracker(
        &system,
        Arc::clone(&store),
        vec!["NEP-17".to_string()],
        true,
    );

    let gas_token = GasToken::new();
    let asset = gas_token.hash();
    let contract = gas_token
        .contract_state(system.settings(), 0)
        .expect("gas contract");
    persist_contract(&system, &contract);
    let user = UInt160::from_bytes(&[2u8; 20]).expect("user hash");
    let other = UInt160::from_bytes(&[3u8; 20]).expect("other hash");
    let tx1 = UInt256::from_bytes(&[4u8; 32]).expect("tx1");
    let tx2 = UInt256::from_bytes(&[5u8; 32]).expect("tx2");

    let now_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("time")
        .as_millis() as u64;
    let t1 = now_ms - 1_000;
    let t2 = now_ms - 500;

    let (_, sent_prefix, received_prefix) = Nep17Tracker::rpc_prefixes();
    let sent_key_1 = Nep17TransferKey::new(user, t1, asset, 0);
    let sent_key_2 = Nep17TransferKey::new(user, t2, asset, 1);
    write_tracker_entry(
        &store,
        sent_prefix,
        &sent_key_1,
        &TokenTransfer {
            user_script_hash: other,
            block_index: 1,
            tx_hash: tx1,
            amount: BigInt::from(5),
        },
    );
    write_tracker_entry(
        &store,
        sent_prefix,
        &sent_key_2,
        &TokenTransfer {
            user_script_hash: other,
            block_index: 2,
            tx_hash: tx2,
            amount: BigInt::from(7),
        },
    );

    let received_key = Nep17TransferKey::new(user, t1, asset, 0);
    write_tracker_entry(
        &store,
        received_prefix,
        &received_key,
        &TokenTransfer {
            user_script_hash: UInt160::zero(),
            block_index: 3,
            tx_hash: tx1,
            amount: BigInt::from(11),
        },
    );
    let mut prefix = Vec::with_capacity(1 + UInt160::LENGTH);
    prefix.push(sent_prefix);
    prefix.extend_from_slice(&user.to_bytes());
    let start_key = [prefix.as_slice(), &(t1 - 1).to_be_bytes()].concat();
    let end_key = [prefix.as_slice(), &(now_ms + 1).to_be_bytes()].concat();
    let sent_pairs =
        find_range::<Nep17TransferKey, TokenTransfer>(store.as_ref(), &start_key, &end_key, 100)
            .expect("find sent range");
    assert_eq!(sent_pairs.len(), 2);

    let server = RpcServer::new(system, RpcServerConfig::default());
    let handlers = RpcServerTokensTracker::register_handlers();
    let handler = find_handler(&handlers, "getnep17transfers");

    let address = WalletHelper::to_address(&user, server.system().settings().address_version);
    let params = [
        Value::String(address.clone()),
        json!(t1 - 1),
        json!(now_ms + 1),
    ];
    let result = (handler.callback())(&server, &params).expect("getnep17transfers");
    let obj = result.as_object().expect("result object");
    assert_eq!(
        obj.get("address").and_then(Value::as_str),
        Some(address.as_str())
    );

    let sent = obj
        .get("sent")
        .and_then(Value::as_array)
        .expect("sent array");
    assert_eq!(sent.len(), 2);
    assert_eq!(sent[0].get("timestamp").and_then(Value::as_u64), Some(t2));
    assert_eq!(sent[1].get("timestamp").and_then(Value::as_u64), Some(t1));
    assert_eq!(
        sent[0].get("transferaddress").and_then(Value::as_str),
        Some(WalletHelper::to_address(&other, server.system().settings().address_version).as_str())
    );

    let received = obj
        .get("received")
        .and_then(Value::as_array)
        .expect("received array");
    assert_eq!(received.len(), 1);
    assert!(received[0].get("transferaddress").unwrap().is_null());
}

#[tokio::test(flavor = "multi_thread")]
async fn get_nep17_balances_requires_enabled_tracker() {
    let system = test_system();
    let store = create_tracker_store();
    attach_tokens_tracker(&system, store, Vec::new(), true);

    let server = RpcServer::new(system, RpcServerConfig::default());
    let handlers = RpcServerTokensTracker::register_handlers();
    let handler = find_handler(&handlers, "getnep17balances");

    let params = [Value::String(UInt160::zero().to_address())];
    let err = (handler.callback())(&server, &params).expect_err("method not found");
    let rpc_error: RpcError = err;
    assert_eq!(rpc_error.code(), RpcError::method_not_found().code());
}

#[tokio::test(flavor = "multi_thread")]
async fn get_nep17_transfers_treats_zero_timestamps_as_default_window() {
    let system = test_system();
    let store = create_tracker_store();
    attach_tokens_tracker(&system, store.clone(), vec!["NEP-17".to_string()], true);

    let gas_token = GasToken::new();
    let asset = gas_token.hash();
    let contract = gas_token
        .contract_state(system.settings(), 0)
        .expect("gas contract");
    persist_contract(&system, &contract);

    let user = UInt160::from_bytes(&[9u8; 20]).expect("user hash");
    let other = UInt160::from_bytes(&[10u8; 20]).expect("other hash");
    let now_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("time")
        .as_millis() as u64;
    let recent_ts = now_ms - 1_000;

    let (_, sent_prefix, _) = Nep17Tracker::rpc_prefixes();
    write_tracker_entry(
        &store,
        sent_prefix,
        &Nep17TransferKey::new(user, recent_ts, asset, 0),
        &TokenTransfer {
            user_script_hash: other,
            block_index: 1,
            tx_hash: UInt256::from_bytes(&[11u8; 32]).expect("tx"),
            amount: BigInt::from(42),
        },
    );

    let server = RpcServer::new(system, RpcServerConfig::default());
    let handlers = RpcServerTokensTracker::register_handlers();
    let handler = find_handler(&handlers, "getnep17transfers");
    let address = WalletHelper::to_address(&user, server.system().settings().address_version);

    // Both startTime=0 and endTime=0 must default to the 7-day window ending now.
    let params = [Value::String(address), json!(0), json!(0)];
    let result = (handler.callback())(&server, &params).expect("transfers with 0 timestamps");
    let sent = result
        .get("sent")
        .and_then(Value::as_array)
        .expect("sent array");
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0].get("amount").and_then(Value::as_str), Some("42"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn transfer_times_bind_as_safe_unsigned_numbers() {
    let system = test_system();
    let store = create_tracker_store();
    attach_tokens_tracker(&system, store, vec!["NEP-11".into(), "NEP-17".into()], true);
    let server = RpcServer::new(system, RpcServerConfig::default());
    let account = json!(UInt160::zero().to_string());
    let safe = (1_u64 << 53) - 1;
    for standard in [NEP_11, NEP_17] {
        let call = |start, end| get_transfers(&server, &[account.clone(), start, end], standard);
        for time in [
            json!(true),
            json!("1.0"),
            json!(1e0),
            json!("+1e0 \0"),
            json!(safe),
        ] {
            assert!(call(time, json!(safe)).is_ok());
        }
        for zero in [
            json!(""),
            json!(false),
            json!(-0.0),
            json!("-0"),
            json!("5e-324"),
        ] {
            assert!(call(zero, Value::Null).is_ok());
        }
        for bad in [
            json!(safe + 1),
            json!("9007199254740992"),
            json!(u64::MAX),
            json!(1.1),
            json!("-5e-324"),
            json!("1e-323"),
            json!("\u{3000}1"),
            json!([1]),
        ] {
            let error = call(json!(1), bad).unwrap_err();
            assert_eq!(error.code(), -32602);
            assert!(
                error
                    .data()
                    .unwrap()
                    .starts_with("Invalid System.UInt64 value: ")
            );
        }
        assert_eq!(call(json!(2), json!(1)).unwrap_err().data(), None);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn tracker_parameters_are_bound_before_the_history_check() {
    let system = test_system();
    let store = create_tracker_store();
    attach_tokens_tracker(
        &system,
        store.clone(),
        vec!["NEP-11".into(), "NEP-17".into()],
        false,
    );
    let server = RpcServer::new(system, RpcServerConfig::default());
    let handlers = RpcServerTokensTracker::register_handlers();
    store.on_new_snapshot(Box::new(|_, _| {
        panic!("invalid parameters must not open a snapshot")
    }));
    let account = json!(UInt160::zero().to_string());
    for name in [
        "getnep11transfers",
        "getnep17transfers",
        "getnep11balances",
        "getnep17balances",
        "getnep11properties",
    ] {
        let handler = find_handler(&handlers, name);
        let error = |args: &[Value]| (handler.callback())(&server, args).unwrap_err();
        assert_eq!(
            error(&[]).data(),
            Some("Required parameter 'address' is missing")
        );
        assert_eq!(
            error(&[json!("bad"), json!(-1)]).data(),
            Some("Invalid Address: bad")
        );
        assert_eq!(error(&[json!([1])]).data(), Some("Invalid Address: [1]"));
        assert_eq!(
            error(&[json!("a".repeat(129))]).data(),
            Some("Invalid Address")
        );
        if name.ends_with("transfers") {
            assert_eq!(
                error(&[account.clone(), json!(-1), json!(-2)]).data(),
                Some("Invalid System.UInt64 value: -1")
            );
            assert_eq!(
                error(&[account.clone(), Value::Null, json!(-2)]).data(),
                Some("Invalid System.UInt64 value: -2")
            );
            // The disabled history gate precedes the range check.
            assert_eq!(
                error(&[account.clone(), json!(2), json!(1)]),
                RpcError::method_not_found()
            );
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn disabled_token_standard_reports_the_method_before_binding() {
    let handlers = RpcServerTokensTracker::register_handlers();
    for (enabled, disabled) in [("NEP-11", "getnep17"), ("NEP-17", "getnep11")] {
        let system = test_system();
        attach_tokens_tracker(&system, create_tracker_store(), vec![enabled.into()], true);
        let server = RpcServer::new(system, RpcServerConfig::default());
        for name in [
            "getnep11transfers",
            "getnep17transfers",
            "getnep11balances",
            "getnep17balances",
            "getnep11properties",
        ] {
            if name.starts_with(disabled) {
                let handler = find_handler(&handlers, name);
                let err = (handler.callback())(&server, &[]).unwrap_err();
                assert_eq!(err, RpcError::method_not_found().with_data(name));
            }
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn transfer_directions_share_one_snapshot() {
    let system = test_system();
    let store = create_tracker_store();
    attach_tokens_tracker(&system, store.clone(), vec!["NEP-17".into()], true);
    let server = RpcServer::new(system, RpcServerConfig::default());
    let user = UInt160::from_bytes(&[2; 20]).unwrap();
    let key = Nep17TransferKey::new(user, 123, UInt160::zero(), 1);
    let (_, sent, received) = Nep17Tracker::rpc_prefixes();
    let prepare = |amount: i32| {
        let value = TokenTransfer {
            user_script_hash: UInt160::zero(),
            block_index: 1,
            tx_hash: UInt256::zero(),
            amount: BigInt::from(amount),
        };
        let mut view = store.snapshot();
        for prefix in [sent, received] {
            let mut raw = vec![prefix];
            raw.extend(key.to_array().unwrap());
            Arc::get_mut(&mut view)
                .unwrap()
                .put(raw, value.to_array().unwrap())
                .unwrap();
        }
        view
    };
    Arc::get_mut(&mut prepare(1)).unwrap().try_commit().unwrap();
    // Publish both replacements immediately after the reader pins the old view.
    let pending = parking_lot::Mutex::new(Some(prepare(2)));
    store.on_new_snapshot(Box::new(move |_, _| {
        if let Some(mut view) = pending.lock().take() {
            Arc::get_mut(&mut view).unwrap().try_commit().unwrap();
        }
    }));
    let params = [json!(user.to_string()), json!(123), json!(123)];
    for expected in ["1", "2"] {
        let result = RpcServerTokensTracker::get_nep17_transfers(&server, &params).unwrap();
        assert_eq!(result["sent"][0]["amount"], expected);
        assert_eq!(result["received"][0]["amount"], expected);
    }
}

#[test]
fn transfer_ties_select_across_pages_and_decode_only_winners() {
    let user = UInt160::zero();
    let value = TokenTransfer {
        user_script_hash: user,
        block_index: 1,
        tx_hash: UInt256::zero(),
        amount: BigInt::from(1),
    }
    .to_array()
    .unwrap();

    for (standard, is_nft) in [(NEP_11, true), (NEP_17, false)] {
        let store = create_tracker_store();
        let (_, sent, _) = (standard.prefixes)();
        let mut batch = store.snapshot();
        let writer = Arc::get_mut(&mut batch).unwrap();
        let mut put = |timestamp, id, index, data| {
            let asset = UInt160::from_bytes(&[id; 20]).unwrap();
            let mut key = vec![sent];
            key.extend(if is_nft {
                Nep11TransferKey::new(user, timestamp, asset, vec![id], index)
                    .to_array()
                    .unwrap()
            } else {
                Nep17TransferKey::new(user, timestamp, asset, index)
                    .to_array()
                    .unwrap()
            });
            writer.put(key, data).unwrap();
        };
        put(256, 1, 0, value.clone());
        put(254, 1, u32::MAX, Vec::new());
        // The best two indices occur last in the backward seek. Equal indices
        // favor the earlier seek result (asset 2). Asset 1 is malformed.
        for id in 1_u8..=130 {
            let index = 132 - u32::from(id.max(2));
            put(
                255,
                id,
                index,
                if id == 1 { Vec::new() } else { value.clone() },
            );
        }
        writer.try_commit().unwrap();
        let snapshot = store.snapshot();
        let query =
            |limit| (standard.transfers)(snapshot.as_ref(), sent, &user, 254, 256, 0x35, limit);
        let rows = query(2).unwrap();
        assert_eq!(rows.as_array().unwrap().len(), 2);
        assert_eq!(rows[0]["timestamp"], 256);
        assert_eq!(rows[1]["timestamp"], 255);
        assert_eq!(rows[1]["transfernotifyindex"], 130);
        assert_eq!(
            rows[1]["assethash"],
            UInt160::from_bytes(&[2; 20]).unwrap().to_string()
        );
        assert_eq!(query(3).unwrap_err().code(), -32603);
        assert_eq!(query(2).unwrap(), rows);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn transfer_pages_keep_the_inclusive_end_and_equal_timestamp_order() {
    let system = test_system();
    let store = create_tracker_store();
    attach_tokens_tracker(&system, store.clone(), vec!["NEP-17".into()], true);
    let server = RpcServer::new(system, RpcServerConfig::default());
    let user = UInt160::from_bytes(&[0xff; 20]).unwrap();
    let (_, sent, _) = Nep17Tracker::rpc_prefixes();
    let value = TokenTransfer {
        user_script_hash: UInt160::zero(),
        block_index: 1,
        tx_hash: UInt256::zero(),
        amount: BigInt::from(1),
    };
    let mut batch = store.snapshot();
    let writer = Arc::get_mut(&mut batch).unwrap();
    for timestamp in [255, 256, u64::MAX] {
        for n in 0..65 {
            let key = Nep17TransferKey::new(user, timestamp, UInt160::zero(), n);
            let mut raw = vec![sent];
            raw.extend(key.to_array().unwrap());
            writer.put(raw, value.to_array().unwrap()).unwrap();
        }
    }
    writer.try_commit().unwrap();
    for timestamp in [255, 256, u64::MAX] {
        let params = [json!(user.to_string()), json!(timestamp), json!(timestamp)];
        let result = RpcServerTokensTracker::get_nep17_transfers(&server, &params);
        // UInt64::MAX is not a safe RPC integer. Still exercise the storage
        // cursor's inclusive upper bound and prefix carry independently.
        let rows = if timestamp == u64::MAX {
            assert_eq!(result.unwrap_err().code(), -32602);
            collect_nep17_transfers(
                store.snapshot().as_ref(),
                sent,
                &user,
                timestamp,
                timestamp,
                server.system().settings().address_version,
                65,
            )
            .unwrap()
        } else {
            result.unwrap()["sent"].take()
        };
        let sent = rows.as_array().unwrap();
        assert_eq!(sent.len(), 65);
        for (i, transfer) in sent.iter().enumerate() {
            assert_eq!(transfer["timestamp"], timestamp);
            assert_eq!(transfer["transfernotifyindex"], i);
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn query_asset_metadata_does_not_forge_calling_script_hash_as_asset() {
    use neo_execution::manifest::{
        ContractPermission, ContractPermissionDescriptor, WildCardContainer,
    };

    let system = test_system();

    // Deploy a contract whose `decimals()` returns `CallingScriptHash == GetExecutingScriptHash` (99 or 8),
    // and `symbol()` returns "REAL". If RPC passes `Some(asset)` to `load_script`,
    // CallingScriptHash == ExecutingScriptHash (forged)! When RPC passes `None`, they differ.
    let mut sb = ScriptBuilder::new();
    // offset 0: decimals() -> push (Calling == Executing ? 99 : 8); RET
    sb.emit_syscall("System.Runtime.GetCallingScriptHash")
        .unwrap();
    sb.emit_syscall("System.Runtime.GetExecutingScriptHash")
        .unwrap();
    sb.emit_opcode(OpCode::EQUAL);
    sb.emit_jump(OpCode::JMPIF, 4).unwrap();
    sb.emit_push_int(8);
    sb.emit_opcode(OpCode::RET);
    sb.emit_push_int(99);
    sb.emit_opcode(OpCode::RET);
    let symbol_offset = sb.len() as i32;
    sb.emit_push_string("REAL");
    sb.emit_opcode(OpCode::RET);

    let nef = NefFile::new("caller-check".to_string(), sb.to_array());
    let mut manifest = ContractManifest::new("CallerCheckToken".to_string());
    manifest.permissions = vec![ContractPermission::new(
        ContractPermissionDescriptor::Wildcard,
        WildCardContainer::Wildcard,
    )];
    manifest.abi = ContractAbi::new(
        vec![
            ContractMethodDescriptor::new(
                "decimals".to_string(),
                Vec::new(),
                ContractParameterType::Integer,
                0,
                true,
            )
            .unwrap(),
            ContractMethodDescriptor::new(
                "symbol".to_string(),
                Vec::new(),
                ContractParameterType::String,
                symbol_offset,
                true,
            )
            .unwrap(),
        ],
        Vec::new(),
    );
    let asset = ContractState::calculate_hash(&UInt160::zero(), nef.checksum, &manifest.name);
    let contract = ContractState::new(11, asset, nef, manifest);
    persist_contract(&system, &contract);

    let read_cache = system.store_cache();
    let (symbol, decimals) =
        super::helpers::query_asset_metadata(read_cache.data_cache(), system.settings(), &asset)
            .expect("metadata queried");
    assert_eq!(symbol.as_deref(), Some("REAL"));
    assert_eq!(
        decimals, "8",
        "CallingScriptHash must not be forged as asset"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn native_balance_deployment_cache_reuses_exact_bytes_and_invalidates_on_change() {
    use neo_execution::native::NeoToken;
    use neo_execution::native::contract_management::PREFIX_CONTRACT;
    use neo_storage::{StorageItem, StorageKey};

    let (server, store) = limited_balance_server();
    // Allow both NEO and GAS rows in the same balance response.
    let system = server.system();
    let settings = TokensTrackerSettings {
        enabled_trackers: vec!["NEP-11".into(), "NEP-17".into()],
        network: system.settings().network,
        max_results: 10,
        ..Default::default()
    };
    let tracker_store = create_tracker_store();
    let _ = store;
    system
        .add_service::<TokensTrackerService, _>(TokensTrackerService::new(
            settings,
            tracker_store.clone(),
        ))
        .unwrap();
    let server = RpcServer::new(system.clone(), RpcServerConfig::default());
    let server_b = RpcServer::new(system.clone(), RpcServerConfig::default());
    let handlers = RpcServerTokensTracker::register_handlers();
    let nep17 = find_handler(&handlers, "getnep17balances").callback();
    let nep11 = find_handler(&handlers, "getnep11balances").callback();

    let neo = NeoToken::contract_hash();
    let gas = GasToken::contract_hash();
    let user_a = UInt160::from([0x21; 20]);
    let user_b = UInt160::from([0x22; 20]);
    for user in [user_a, user_b] {
        write_both_balances(&tracker_store, user, neo);
        write_both_balances(&tracker_store, user, gas);
    }

    assert!(server.native_token_deployments[0].read().is_none());
    assert!(server.native_token_deployments[1].read().is_none());

    let r1 = nep17(&server, &[json!(user_a.to_string())]).unwrap();
    assert_eq!(r1["balance"].as_array().unwrap().len(), 2);
    let neo_entry_1 = server.native_token_deployments[0].read().clone().unwrap();
    let gas_entry_1 = server.native_token_deployments[1].read().clone().unwrap();
    // Separate RpcServer instance keeps its own isolated cache.
    assert!(server_b.native_token_deployments[0].read().is_none());

    // Subsequent queries across different users and NEP-11/NEP-17 reuse the exact cached entries.
    let r2 = nep11(&server, &[json!(user_b.to_string())]).unwrap();
    assert_eq!(r2["balance"].as_array().unwrap().len(), 2);
    assert!(Arc::ptr_eq(
        &neo_entry_1,
        server.native_token_deployments[0].read().as_ref().unwrap()
    ));
    assert!(Arc::ptr_eq(
        &gas_entry_1,
        server.native_token_deployments[1].read().as_ref().unwrap()
    ));

    let neo_key = StorageKey::create_with_uint160(ContractManagement::ID, PREFIX_CONTRACT, &neo);
    let orig_neo = system
        .context()
        .store_snapshot_cache()
        .get(&neo_key)
        .unwrap();
    let set_neo = |opt: Option<Vec<u8>>| {
        let mut view = system.context().store_snapshot_cache();
        match opt {
            Some(bytes) => {
                let item = StorageItem::from_bytes(bytes);
                if view.get(&neo_key).is_some() {
                    view.try_update(neo_key.clone(), item).unwrap();
                } else {
                    view.try_add(neo_key.clone(), item).unwrap();
                }
            }
            None => view.try_delete(neo_key.clone()).unwrap(),
        }
        view.try_commit().unwrap();
    };

    // Any byte change in canonical NEO deployment misses and refreshes the cache slot.
    let mut upgraded = ContractManagement::deserialize_contract_state(orig_neo.value()).unwrap();
    upgraded.manifest.name = "NeoTokenV2".to_string();
    let upgraded_bytes = upgraded
        .serialize_binary_stack_value(&neo_vm::ExecutionEngineLimits::default())
        .unwrap();
    set_neo(Some(upgraded_bytes));
    let r_up = nep17(&server, &[json!(user_a.to_string())]).unwrap();
    let neo_row = r_up["balance"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["assethash"] == neo.to_string())
        .unwrap();
    assert_eq!(neo_row["name"], "NeoTokenV2");
    let neo_entry_2 = server.native_token_deployments[0].read().clone().unwrap();
    assert!(!Arc::ptr_eq(&neo_entry_1, &neo_entry_2));

    // Positive-ID synthetic record must not overwrite the canonical cache slot.
    let mut positive_id = ContractManagement::deserialize_contract_state(orig_neo.value()).unwrap();
    positive_id.id = 377;
    let positive_bytes = positive_id
        .serialize_binary_stack_value(&neo_vm::ExecutionEngineLimits::default())
        .unwrap();
    set_neo(Some(positive_bytes));
    let r_pos = nep17(&server, &[json!(user_a.to_string())]).unwrap();
    assert_eq!(r_pos["balance"].as_array().unwrap().len(), 2);
    assert!(Arc::ptr_eq(
        &neo_entry_2,
        server.native_token_deployments[0].read().as_ref().unwrap()
    ));

    // Empty and corrupt bytes bypass the cache and report -32603 without poisoning the slot.
    set_neo(Some(Vec::new()));
    let empty_err = nep17(&server, &[json!(user_a.to_string())]).unwrap_err();
    assert_eq!(empty_err.code(), -32603);
    assert_eq!(
        empty_err.data(),
        Some("Position 0 + Wanted 1 is exceeded boundary(0)")
    );
    set_neo(Some(vec![0xff, 0x01]));
    assert_eq!(
        nep17(&server, &[json!(user_a.to_string())])
            .unwrap_err()
            .code(),
        -32603
    );

    // Deleting the deployment skips the asset; restoring original bytes recovers cleanly.
    set_neo(None);
    let r_del = nep17(&server, &[json!(user_a.to_string())]).unwrap();
    assert_eq!(r_del["balance"].as_array().unwrap().len(), 1);
    assert_eq!(r_del["balance"][0]["symbol"], "GAS");

    set_neo(Some(orig_neo.value().to_vec()));
    assert_eq!(nep17(&server, &[json!(user_a.to_string())]).unwrap(), r1);
}
