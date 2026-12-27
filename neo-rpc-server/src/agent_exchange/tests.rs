use super::*;
use crate::application_logs::ApplicationLogsSettings;
use crate::test_support::test_system;
use crate::tokens_tracker::TokensTrackerSettings;
use neo_cryptography::Base64;
use neo_primitives::UInt160;
use neo_protocol::payloads::{Signer, Transaction, Witness};
use neo_storage::persistence::{Store, providers::MemoryStore, with_exclusive_snapshot};

fn invoke(server: &RpcServer, tool: &str, args: Value) -> Result<Value, RpcError> {
    call(&server.system(), Some(server), tool, &args)
}

#[tokio::test]
async fn catalog_and_dispatch_share_the_same_policy() {
    let node = test_system();
    let tx = json!({"tx_hash":UInt256::zero().to_string()});
    let offline = catalog(None);
    assert_eq!(offline.len(), 2);
    assert_eq!(offline[0]["name"], STATUS);
    assert_eq!(offline[1]["name"], STATUSES);
    assert!(available(None, STATUSES));
    assert!(!available(None, LOG));
    assert!(!available(None, "unknown_method"));
    let schema = &offline[1]["inputSchema"]["properties"]["tx_hashes"];
    assert_eq!(schema["minItems"], 1);
    assert_eq!(schema["maxItems"], 64);
    assert_eq!(schema["uniqueItems"], true);
    assert_eq!(
        call(&node, None, STATUS, &tx).unwrap()["status"],
        "not_found"
    );
    assert!(call(&node, None, FEES, &json!({})).is_err());

    let rpc = RpcServer::new(node.clone(), Default::default());
    let items = catalog(Some(&rpc));
    assert_eq!(items.len(), 4);
    for item in &items {
        assert_eq!(item["annotations"]["readOnlyHint"], true);
        assert_eq!(item["inputSchema"]["additionalProperties"], false);
    }
    for name in [
        LOG,
        BALANCES,
        TRANSFERS,
        TRANSFER_RANGE,
        "sendrawtransaction",
        "neo_sign",
    ] {
        let error = invoke(&rpc, name, json!({})).unwrap_err();
        assert_eq!(error.code(), RpcError::method_not_found().code());
    }
    let restricted = RpcServer::new(
        node.clone(),
        crate::RpcServerConfig {
            disabled_methods: TOOLS
                .iter()
                .map(|(_, method)| method.to_uppercase())
                .collect(),
            ..Default::default()
        },
    );
    assert!(catalog(Some(&restricted)).is_empty());
    for (name, _) in TOOLS {
        assert!(!available(Some(&restricted), name));
        let err = invoke(&restricted, name, tx.clone()).unwrap_err();
        assert_eq!(err.code(), RpcError::access_denied().code());
    }
    let hidden = RpcServer::new(
        node.clone(),
        crate::RpcServerConfig {
            disabled_methods: vec!["Experimental_GetTransactionStatus".into()],
            ..Default::default()
        },
    );
    assert!(
        catalog(Some(&hidden))
            .iter()
            .all(|tool| tool["name"] != STATUS && tool["name"] != STATUSES)
    );
    assert_eq!(
        invoke(&hidden, STATUSES, json!({"tx_hashes":[tx["tx_hash"]]}))
            .unwrap_err()
            .code(),
        RpcError::access_denied().code()
    );
    assert!(call(&test_system(), Some(&rpc), FEES, &json!({})).is_err());
    assert!(!rpc.settings().enable_experimental_methods);
    let fees = invoke(&rpc, FEES, json!({})).unwrap();
    assert_eq!(fees, exchange_api::get_fee_info(&rpc, &[]).unwrap());
    let limiter = rpc.heavy_call_limiter();
    let permits: Vec<_> = (0..limiter.stats().1)
        .map(|_| limiter.try_acquire().unwrap())
        .collect();
    assert_eq!(invoke(&rpc, FEES, json!({})).unwrap_err().code(), -32000);
    let batch = json!({"tx_hashes":[tx["tx_hash"]]});
    assert_eq!(
        invoke(&rpc, STATUSES, batch.clone()).unwrap_err().code(),
        -32000
    );
    drop(permits);
    assert_eq!(
        invoke(&rpc, STATUSES, batch).unwrap()["statuses"][0],
        invoke(&rpc, STATUS, tx).unwrap()
    );
    assert!(invoke(&rpc, FEES, json!({})).is_ok());
    assert_eq!(limiter.stats().0, 0);
}

#[tokio::test]
async fn transaction_statuses_reject_invalid_or_duplicate_hashes_before_reading() {
    let system = test_system();
    let read = |args| call(&system, None, STATUSES, &args);
    let id = "ab".repeat(32);
    let ids: Vec<_> = (1..=65).map(|n| format!("{n:064x}")).collect();
    for args in [
        json!({}),
        json!({"tx_hashes":[]}),
        json!({"tx_hashes":ids}),
        json!({"tx_hashes":[id, id]}),
        json!({"tx_hashes":[id, format!("0x{}", id.to_uppercase())]}),
        json!({"tx_hashes":[id, ""]}),
        json!({"tx_hashes":[id, "0x12"]}),
        json!({"tx_hashes":[id, "x".repeat(64)]}),
        json!({"tx_hashes":[id, null]}),
        json!({"tx_hashes":[42]}),
        json!({"tx_hashes":id}),
        json!({"tx_hashes":[id],"extra":true}),
    ] {
        assert_eq!(read(args).unwrap_err().code(), -32602);
    }
    let report = read(json!({"tx_hashes":&ids[..64]})).unwrap();
    assert_eq!(report["network_magic"], system.settings().network);
    assert_eq!(report["current_height"], 0);
    assert_eq!(
        report["tip_hash"],
        system.genesis_block().hash().to_string()
    );
    assert_eq!(report["mempool_atomic"], false);
    assert_eq!(report["not_found_scope"], "local_only");
    let statuses = report["statuses"].as_array().unwrap();
    assert_eq!(statuses.len(), 64);
    for (status, id) in statuses.iter().zip(ids) {
        assert_eq!(status["txid"], format!("0x{id}"));
        assert_eq!(status["status"], "not_found");
        assert_eq!(status["current_height"], report["current_height"]);
        assert_eq!(status["network_magic"], report["network_magic"]);
    }
}

#[tokio::test]
async fn signed_transaction_preflight_never_submits_or_echoes_bytes() {
    let node = test_system();
    let rpc = RpcServer::new(node.clone(), Default::default());
    let mut tx = Transaction::new();
    tx.set_valid_until_block(100);
    tx.set_system_fee(1_000_000);
    tx.set_signers(vec![Signer::new(
        UInt160::from([0x11; 20]),
        neo_primitives::WitnessScope::CALLED_BY_ENTRY,
    )]);
    tx.set_witnesses(vec![Witness::new()]);
    tx.set_script(vec![neo_vm::OpCode::PUSH1 as u8]);
    let raw = Base64::encode(tx.to_bytes());
    let preflight = invoke(&rpc, VALIDATE, json!({"tx":raw})).unwrap();
    assert_eq!(preflight["txid"], tx.hash().to_string());
    assert_eq!(preflight["valid"], false); // Empty witness, even though the script halts.
    assert_eq!(preflight["simulation"]["execution_outcome"], "HALT");
    assert!(!preflight.to_string().contains(&raw));
    let skip = invoke(&rpc, VALIDATE, json!({"tx":raw,"simulate":false})).unwrap();
    assert!(skip["simulation"].is_null());
    assert_eq!(node.mempool().lock().count(), 0);
    assert_eq!(node.tracked_local_tx_count(), 0);
    for (name, args) in [
        (FEES, json!({"method":"sendrawtransaction"})),
        (STATUS, json!({"tx_hash":"0x01"})),
        (STATUS, json!([UInt256::zero().to_string()])),
        (VALIDATE, json!({"tx":raw,"relay":true})),
        (VALIDATE, json!({"tx":raw,"simulate":null})),
        (VALIDATE, json!({"tx":raw,"simulate":"false"})),
        (VALIDATE, json!({"tx":"A".repeat(MAX_TX_BASE64 + 1)})),
    ] {
        assert_eq!(invoke(&rpc, name, args).unwrap_err().code(), -32602);
    }
}

#[tokio::test]
async fn indexed_tools_preserve_gaps_and_project_receipts() {
    let node = test_system();
    let rpc = RpcServer::new(node.clone(), Default::default());
    let store = Arc::new(MemoryStore::new());
    let logs = ApplicationLogsService::new(
        ApplicationLogsSettings {
            network: node.settings().network,
            ..Default::default()
        },
        store.clone(),
    );
    let genesis = node.genesis_block();
    logs.commit_external_batch(
        logs.encode_block_logs(&genesis, &[]).unwrap(),
        (0, genesis.hash()),
    )
    .unwrap();
    node.add_service::<ApplicationLogsService, _>(Arc::new(logs))
        .unwrap();
    let tracker = TokensTrackerService::new(
        TokensTrackerSettings {
            network: node.settings().network,
            enabled_trackers: vec!["NEP-17".into()],
            ..Default::default()
        },
        Arc::new(MemoryStore::new()),
    );
    node.add_service::<TokensTrackerService, _>(Arc::new(tracker))
        .unwrap();
    assert_eq!(catalog(Some(&rpc)).len(), TOOLS.len());
    assert!(TOOLS.iter().all(|(name, _)| available(Some(&rpc), name)));
    let block = invoke(
        &rpc,
        TRANSFERS,
        json!({"block":0,"assets":[],"verified_only":true}),
    )
    .unwrap();
    assert_eq!(block["blockhash"], genesis.hash().to_string());
    assert_eq!(block["nep17_transfers"], json!([]));
    assert_eq!(block["verified_only"], true);
    assert!(invoke(&rpc, TRANSFERS, json!({"block":genesis.hash().to_string()})).is_ok());
    let range = invoke(
        &rpc,
        TRANSFER_RANGE,
        json!({"from":0,"to":0,"assets":[],"verified_only":true}),
    )
    .unwrap();
    assert_eq!(range["tip_hash"], genesis.hash().to_string());
    assert_eq!(range["current_height"], 0);
    assert_eq!(range["network_magic"], node.settings().network);
    assert_eq!(range["blocks"][0]["blockhash"], block["blockhash"]);
    assert_eq!(
        range["blocks"][0]["previousblockhash"],
        UInt256::zero().to_string()
    );
    assert_eq!(
        range["blocks"][0]["previousblockhash"],
        block["previousblockhash"]
    );
    assert_eq!(
        range["blocks"][0]["nep17_transfers"],
        block["nep17_transfers"]
    );
    let restricted = RpcServer::new(
        node.clone(),
        crate::RpcServerConfig {
            disabled_methods: vec!["Experimental_GetBlockTransfersRange".to_owned()],
            ..Default::default()
        },
    );
    assert!(available(Some(&restricted), TRANSFERS));
    assert!(!available(Some(&restricted), TRANSFER_RANGE));
    assert_eq!(
        invoke(&restricted, TRANSFER_RANGE, json!({"from":0,"to":0}))
            .unwrap_err()
            .code(),
        RpcError::access_denied().code()
    );
    let address = UInt160::zero().to_string();
    let balances = invoke(&rpc, BALANCES, json!({"addresses":[address,address]})).unwrap();
    assert_eq!(balances["height_consistent"], false);
    assert_eq!(balances["tracker_binding_verified"], false);
    assert_eq!(balances["accounts"].as_array().unwrap().len(), 2);
    assert_eq!(balances["accounts"][0], balances["accounts"][1]);
    for (name, args) in [
        (BALANCES, json!({"addresses":[]})),
        (
            BALANCES,
            json!({"addresses":vec![&address; MAX_BATCH_BALANCE_ADDRESSES + 1]}),
        ),
        (TRANSFERS, json!({"block":-1})),
        (TRANSFERS, json!({"block":0,"to":0})),
        (TRANSFER_RANGE, json!({"block":0,"from":0,"to":0})),
        (TRANSFER_RANGE, json!({"from":1,"to":0})),
        (TRANSFER_RANGE, json!({"from":0,"to":64})),
        (TRANSFER_RANGE, json!({"from":0})),
        (TRANSFER_RANGE, json!({"to":0})),
        (TRANSFER_RANGE, json!({"from":-1,"to":0})),
        (TRANSFER_RANGE, json!({"from":0,"to":u64::from(u32::MAX)+1})),
        (
            TRANSFER_RANGE,
            json!({"from":0,"to":0,"assets":[address,"0x01"]}),
        ),
        (TRANSFERS, json!({"block":u64::from(u32::MAX)+1})),
        (
            TRANSFERS,
            json!({"block":0,"assets":vec![&address; MAX_ASSET_FILTER_ENTRIES + 1]}),
        ),
        (TRANSFERS, json!({"block":0,"verified_only":"true"})),
        (TRANSFERS, json!({"block":0,"asset":address})),
    ] {
        assert_eq!(invoke(&rpc, name, args).unwrap_err().code(), -32602);
    }

    let id = UInt256::from([0x81; 32]);
    let request = json!({"tx_hash":id.to_string()});
    assert_eq!(invoke(&rpc, LOG, request.clone()).unwrap_err().code(), -105);
    let log = json!({"txid":id.to_string(),"executions":[{
        "vmstate":"FAULT","gasconsumed":"9007199254740993","exception":"contract text",
        "stack":["private"],"script":"private",
        "notifications":[{"contract":address,"eventname":"Transfer","state":"private"}]
    }]});
    let mut key = vec![0x41];
    key.extend_from_slice(id.as_byte_slice());
    with_exclusive_snapshot(&mut store.snapshot(), "test receipt", |s| {
        s.put(key, serde_json::to_vec(&log).unwrap())
            .map_err(|e| e.to_string())?;
        s.try_commit().map_err(|e| e.to_string())
    })
    .unwrap();
    let report = invoke(&rpc, LOG, request).unwrap();
    let execution = &report["executions"][0];
    assert_eq!(execution["vmstate"], "FAULT");
    assert_eq!(execution["gasconsumed"], "9007199254740993");
    assert_eq!(execution["exception"]["taint"], "untrusted_onchain_data");
    assert_eq!(
        execution["notifications"][0]["eventname"]["taint"],
        "untrusted_onchain_data"
    );
    assert!(!report.to_string().contains("private"));

    // A compact ledger relies on the indexed execution. The batch must retain
    // the same projection, exception tagging and read-only tracking as a single.
    let ledger = neo_execution::native::ledger_contract::LedgerContract::new();
    let tip = UInt256::from([0x94; 32]);
    let missing = UInt256::from([0x17; 32]);
    let mut chain = node.context().store_snapshot_cache();
    let (key, data) = ledger.encode_transaction_hash_only_entry(&id, 7).unwrap();
    chain.add(key, data);
    ledger
        .set_current_block_state(chain.data_cache(), &tip, 12)
        .unwrap();
    chain.try_commit().unwrap();
    node.track_local_transaction(id, 20);
    let query = json!({"tx_hashes":[missing.to_string(),id.to_string()]});
    let batch = invoke(&rpc, STATUSES, query.clone()).unwrap();
    assert_eq!(batch["tip_hash"], tip.to_string());
    assert_eq!(batch["current_height"], 12);
    for (index, hash) in [missing, id].iter().enumerate() {
        let single = invoke(&rpc, STATUS, json!({"tx_hash":hash.to_string()})).unwrap();
        assert_eq!(batch["statuses"][index], single);
        assert_eq!(single["current_height"], 12);
    }
    let confirmed = &batch["statuses"][1];
    assert_eq!(confirmed["vmstate"], "FAULT");
    assert_eq!(confirmed["execution_evidence"], "log_only");
    assert_eq!(confirmed["confirmations"], 6);
    assert_eq!(confirmed["transaction_available"], false);
    assert_eq!(confirmed["exception"], execution["exception"]);
    assert!(node.is_local_transaction_tracked(&id));

    let mut chain = node.context().store_snapshot_cache();
    let (key, data) = ledger
        .encode_transaction_hash_only_entry(&missing, 13)
        .unwrap();
    chain.add(key, data);
    chain.try_commit().unwrap();
    assert_eq!(invoke(&rpc, STATUSES, query).unwrap_err().code(), -32603);
    assert!(node.is_local_transaction_tracked(&id));
}

#[test]
fn partial_receipts_and_oversized_ranges_never_look_like_complete_results() {
    let log = json!({"executions":[{"vmstate":"HALT","notifications":[],"notifications_truncated":true}]});
    assert!(output::receipt(&UInt256::zero(), log).is_err());
    for executions in [
        json!([{"vmstate":"HALT"}]),
        json!([{"vmstate":"HALT","notifications":[]},{"vmstate":"FAULT"}]),
        json!([{"vmstate":"HALT","trigger":"PostPersist","notifications":[]}]),
    ] {
        assert!(output::receipt(&UInt256::zero(), json!({"executions":executions})).is_err());
    }
    let page = json!({"blocks":[{"nep17_transfers":[{"trigger":"Application"}]},
        {"nep11_transfers":[{"trigger":"external string"}]}]});
    let page = output::finish(TRANSFER_RANGE, 12, page).unwrap();
    assert_eq!(
        page["blocks"][0]["nep17_transfers"][0]["trigger"],
        "Application"
    );
    assert_eq!(
        page["blocks"][1]["nep11_transfers"][0]["trigger"]["taint"],
        "untrusted_onchain_data"
    );
    let too_large = json!({"blocks":[{"nep17_transfers":[{"amount":"1".repeat(1 << 20)}]}]});
    assert_eq!(
        output::finish(TRANSFER_RANGE, 12, too_large)
            .unwrap_err()
            .code(),
        RESULT_TOO_LARGE
    );
}

#[test]
fn preflight_retry_hints_reach_agents_without_a_fabricated_vm_outcome() {
    for (reason, verify_result, retry) in [
        ("preflight_witness_timeout", "UnableToVerify", 4000),
        ("preflight_simulation_timeout", "Succeed", 4000),
        ("preflight_witness_busy", "UnableToVerify", 250),
        ("preflight_simulation_busy", "Succeed", 250),
        ("witness_timeout", "UnableToVerify", 4000),
    ] {
        let blocked = reason == "witness_timeout";
        let result = output::finish(
            VALIDATE,
            1,
            json!({
                "valid":false,"verify_result":verify_result,
                "firewall_blocked":blocked, "firewall_reason":"private",
                "reason":reason,"retry_after_ms":retry,"simulation":null
            }),
        )
        .unwrap();
        assert_eq!(result["reason"], reason);
        assert_eq!(result["retry_after_ms"], retry);
        assert_eq!(result["verify_result"], verify_result);
        assert_eq!(result["valid"], false);
        assert_eq!(result["firewall_blocked"], blocked);
        assert!(result["simulation"].is_null());
        assert!(result.get("firewall_reason").is_none());
    }
}

#[test]
fn local_deadlines_and_incomplete_balances_are_not_final_outcomes() {
    for (timeout, capped, outcome) in [
        (false, false, "FAULT"),
        (true, false, "unknown"),
        (false, true, "unknown"),
    ] {
        let result = output::finish(
            VALIDATE,
            1,
            json!({
                "valid":false,"firewall_reason":"private",
                "simulation":{"vmstate":"FAULT","timed_out":timeout,"rpc_gas_capped":capped}
            }),
        )
        .unwrap();
        assert_eq!(result["simulation"]["execution_outcome"], outcome);
        assert_eq!(result["simulation"]["vmstate"], "FAULT");
        assert!(result.get("firewall_reason").is_none());
    }
    let result = output::finish(
        BALANCES,
        1,
        json!({"accounts":[{
            "balances_complete":false,"metadata_timed_out":true,
            "balance":[{"name":"A","symbol":"B","amount":"9007199254740993"}]
        }]}),
    )
    .unwrap();
    let account = &result["accounts"][0];
    assert_eq!(account["balance"][0]["amount"], "9007199254740993");
    assert_eq!(
        account["balance"][0]["name"]["taint"],
        "untrusted_onchain_data"
    );
    assert_eq!(
        account["balance"][0]["symbol"]["taint"],
        "untrusted_onchain_data"
    );
    assert_eq!(account["balances_complete"], false);
    assert_eq!(account["metadata_timed_out"], true);
    let oversized = json!({"value":"\"".repeat(300_000)});
    assert_eq!(
        output::finish(FEES, 1, oversized).unwrap_err().code(),
        -32050
    );
}
