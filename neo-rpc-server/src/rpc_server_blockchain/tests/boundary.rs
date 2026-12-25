//! Offline RPC fixtures. Each ledger is in memory and no block is validated or relayed.
use super::*;

use crate::routes::build_rpc_routes;
use crate::rpc_server_node::RpcServerNode;
use axum::{Router, body::Body, http::Request};
use neo_cryptography::Crypto;
use parking_lot::RwLock;
use std::path::Path;
use tower::ServiceExt;

const STAGES: [(&str, u32, i32); 7] = [
    ("00-genesis", 0, -1),
    ("01-pool", 0, 0),
    ("02-confirmed", 1, 0),
    ("03-lag", 2, 0),
    ("04-replaced", 2, 2),
    ("05-rollback", 0, 0),
    ("06-recovered", 2, 2),
];

struct Capture<'a> {
    network: &'static str,
    stage: &'static str,
    server: Arc<RwLock<RpcServer>>,
    router: Router,
    out: Option<&'a Path>,
    entries: &'a mut Vec<Value>,
}

impl Capture<'_> {
    /// Compare the HTTP byte path with the same registered in-process method.
    /// Save bare response bodies so consumers can replay the original envelopes.
    async fn call(&mut self, case: &str, method: &str, params: Value) -> Value {
        let req = json!({"jsonrpc":"2.0","id":1,"method":method,"params":params});
        let bytes = serde_json::to_vec(&req).unwrap();
        let http = Request::post("/")
            .header("content-length", bytes.len())
            .body(Body::from(bytes))
            .unwrap();
        let response = self.router.clone().oneshot(http).await.unwrap();
        assert_eq!(response.status(), 200, "{req}");
        let raw = axum::body::to_bytes(response.into_body(), 1024 * 1024)
            .await
            .unwrap();
        let mut body: Value = serde_json::from_slice(&raw).unwrap();
        let expected = self.server.read().dispatch_jsonrpc_call(
            Some(json!(1)),
            method,
            params.as_array().unwrap(),
        );
        assert_eq!(body, expected, "{case} {req}");
        // Eliminate ephemeral test process data and unordered map iteration.
        let mut normalized = false;
        if method == "getversion" {
            assert_eq!(body["result"]["protocol"]["seedlist"], json!([]));
            body["result"]["protocol"]["standbycommittee"] = json!([]);
            body["result"]["nonce"] = json!(0);
            normalized = true;
        } else if method == "getrawmempool" && body["result"].is_object() {
            for key in ["verified", "unverified"] {
                body["result"][key]
                    .as_array_mut()
                    .unwrap()
                    .sort_by(|a, b| a.as_str().cmp(&b.as_str()));
            }
            normalized = true;
        }
        let bytes = if normalized {
            serde_json::to_vec(&body).unwrap()
        } else {
            raw.to_vec()
        };
        let file = format!("{}/{}/{case}.json", self.network, self.stage);
        if let Some(out) = self.out {
            let path = out.join(&file);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, &bytes).unwrap();
        }
        self.entries.push(json!({
            "network":self.network,"stage":self.stage,"case":case,"file":file,"request":req,
            "http_status":200,"sha256":Hex::encode(Crypto::sha256(&bytes))
        }));
        body
    }

    async fn ok(&mut self, name: &str, method: &str, params: Value) -> Value {
        let mut body = self.call(name, method, params).await;
        assert!(body.get("result").is_some(), "{name} {body}");
        body["result"].take()
    }

    async fn err(&mut self, name: &str, method: &str, params: Value, code: i32) {
        let body = self.call(name, method, params).await;
        assert_eq!(body["error"]["code"], code, "{name} {body}");
    }

    async fn tip_queries(&mut self, tip: u32, best: &str) -> Value {
        let mut header = Value::Null;
        for method in ["getblockheader", "getblock"] {
            let block = self
                .ok(&format!("{method}-tip-index"), method, json!([tip, 1]))
                .await;
            assert_eq!(block["hash"], best);
            assert_eq!(block["index"], tip);
            assert_eq!(block["confirmations"], 1);
            assert!(block.get("nextblockhash").is_none());
            assert_eq!(
                block,
                self.ok(&format!("{method}-tip-hash"), method, json!([best, 1]))
                    .await
            );
            assert_eq!(
                block,
                self.ok(&format!("{method}-tip-true"), method, json!([tip, true]))
                    .await
            );
            self.err(
                &format!("{method}-beyond-tip"),
                method,
                json!([tip + 1, 1]),
                -101,
            )
            .await;
            if method == "getblockheader" {
                header = block;
            } else {
                assert_eq!(block["time"], header["time"]);
            }
        }
        header
    }

    async fn transaction_queries(
        &mut self,
        txs: &[Transaction; 3],
        blocks: &[LedgerBlock],
        pool: &[usize],
    ) {
        let list = self
            .ok("getrawmempool", "getrawmempool", json!([true]))
            .await;
        assert_eq!(list["height"], blocks.len());
        assert_eq!(list["verified"], json!([]));
        assert_eq!(list["unverified"].as_array().unwrap().len(), pool.len());
        assert_eq!(
            list,
            self.ok("getrawmempool-1", "getrawmempool", json!([1]))
                .await
        );
        assert_eq!(
            self.ok("getrawmempool-default", "getrawmempool", json!([]))
                .await,
            json!([])
        );
        for (i, name) in ["a", "b", "c"].into_iter().enumerate() {
            let hash = txs[i].hash().to_string();
            let block = blocks
                .iter()
                .find(|b| b.transactions.iter().any(|t| t.hash() == txs[i].hash()));
            let transaction = self
                .call(
                    &format!("getrawtransaction-{name}"),
                    "getrawtransaction",
                    json!([hash, 1]),
                )
                .await;
            let bool_tx = self
                .call(
                    &format!("getrawtransaction-{name}-true"),
                    "getrawtransaction",
                    json!([hash, true]),
                )
                .await;
            assert_eq!(transaction, bool_tx);
            let height = self
                .call(
                    &format!("gettransactionheight-{name}"),
                    "gettransactionheight",
                    json!([hash]),
                )
                .await;
            let value = &transaction["result"];
            if let Some(block) = block {
                assert_eq!(height["result"], block.index());
                assert_eq!(value["blockhash"], block.hash().to_string());
                assert_eq!(value["blocktime"], block.timestamp());
                assert_eq!(
                    value["confirmations"],
                    blocks.len() + 1 - block.index() as usize
                );
            } else {
                assert_eq!(height["error"]["code"], -103);
                if !pool.contains(&i) {
                    assert_eq!(transaction["error"]["code"], -103);
                    continue;
                }
                assert!(
                    list["unverified"]
                        .as_array()
                        .unwrap()
                        .contains(&json!(hash))
                );
                for field in ["confirmations", "blockhash", "blocktime"] {
                    assert!(value.get(field).is_none());
                }
            }
            assert_eq!(value["hash"], hash);
            assert!(value.get("blockindex").is_none() && value.get("vmstate").is_none());
            assert_eq!(value["netfee"], txs[i].network_fee().to_string());
            let binary = self
                .ok(
                    &format!("getrawtransaction-{name}-raw"),
                    "getrawtransaction",
                    json!([hash, 0]),
                )
                .await;
            assert_eq!(
                binary,
                self.ok(
                    &format!("getrawtransaction-{name}-false"),
                    "getrawtransaction",
                    json!([hash, false])
                )
                .await
            );
        }
    }
}

fn transactions(network: u32) -> [Transaction; 3] {
    // A deliberately shares its hash across both networks to test cache isolation.
    let mut txs = [
        make_transaction(7),
        make_transaction(network),
        make_transaction(network + 1),
    ];
    for tx in &mut txs {
        tx.set_valid_until_block(42);
    }
    txs[1].set_network_fee(9_007_199_254_740_993);
    txs
}

fn rpc_capture<'a>(
    network: &'static str,
    stage: &'static str,
    system: &Arc<neo_system::NeoSystem>,
    out: Option<&'a Path>,
    entries: &'a mut Vec<Value>,
) -> Capture<'a> {
    let config = RpcServerConfig {
        network: system.settings().network,
        ..Default::default()
    };
    let mut rpc = RpcServer::new(system.clone(), config.clone());
    rpc.register_handlers(RpcServerBlockchain::register_handlers());
    rpc.register_handlers(RpcServerNode::register_handlers());
    rpc.register_handlers(crate::rpc_server_state::RpcServerState::register_handlers());
    let server = Arc::new(RwLock::new(rpc));
    let router = build_rpc_routes(
        Arc::downgrade(&server),
        Arc::downgrade(system),
        Arc::new(HashSet::new()),
        Arc::new(None),
        config,
        None,
    );
    Capture {
        network,
        stage,
        server,
        router,
        out,
        entries,
    }
}

async fn replay_profile(
    network: &'static str,
    mut settings: ProtocolSettings,
    out: Option<&Path>,
    entries: &mut Vec<Value>,
) -> Value {
    settings.seed_list.clear();
    let txs = transactions(settings.network);
    let mut stages = Vec::new();
    let mut genesis = String::new();
    let mut old_hash = String::new();
    let mut replacement_hash = String::new();
    for (stage, tip, indexed) in STAGES {
        // Independent snapshots model read results across time. Never invoke rollback or
        // block processing, even for a same-height replacement.
        let system = test_system_with(settings.clone());
        let mut capture = rpc_capture(network, stage, &system, out, entries);
        let version = capture.ok("getversion", "getversion", json!([])).await;
        assert_eq!(version["protocol"]["network"], settings.network);
        let spacing = version["protocol"]["msperblock"].as_u64().unwrap();
        let base = LedgerContract::new()
            .get_block(&system.store_cache(), HashOrIndex::Index(0))
            .unwrap()
            .unwrap();
        if genesis.is_empty() {
            genesis = base.hash().to_string();
        }
        let mut blocks = Vec::new();
        for height in 1..=tip {
            let confirmed = if height == 1 {
                txs[..2].to_vec()
            } else {
                vec![txs[2].clone()]
            };
            let mut block = make_ledger_block(&system.store_cache(), height, confirmed);
            let branch = match stage {
                "04-replaced" if height == 2 => 1,
                "06-recovered" => 2,
                _ => 0,
            };
            block.header.set_nonce(branch);
            block
                .header
                .set_timestamp(base.timestamp() + u64::from(height) * spacing);
            store_block(&mut system.context().store_snapshot_cache(), &block);
            blocks.push(block);
        }
        let pool: &[usize] = match stage {
            "01-pool" => &[0, 1],
            "05-rollback" => &[0],
            _ => &[],
        };
        for &i in pool {
            assert!(system.mempool().lock().insert_unverified(txs[i].clone()));
        }
        if stage == "03-lag" {
            let mut candidate = make_ledger_block(&system.store_cache(), tip + 1, vec![]);
            candidate
                .header
                .set_timestamp(base.timestamp() + u64::from(tip + 1) * spacing);
            assert!(system.context().header_cache().add(candidate.header));
        } else if stage == "06-recovered" {
            assert!(
                system
                    .context()
                    .header_cache()
                    .add(blocks[0].header.clone())
            );
        }
        let count = capture
            .ok("getblockcount", "getblockcount", json!([]))
            .await;
        let header_count = capture
            .ok("getblockheadercount", "getblockheadercount", json!([]))
            .await;
        assert_eq!(count, tip + 1);
        // R75: matches C# `(HeaderCache.Last?.Index ?? CurrentIndex) + 1`, so
        // `06-recovered` with cached header index 1 reports 2 even when tip == 2.
        let expected_header_count = match stage {
            "03-lag" => tip + 2,
            "06-recovered" => blocks[0].header.index() + 1,
            _ => tip + 1,
        };
        assert_eq!(header_count, expected_header_count);
        let best = capture
            .ok("getbestblockhash", "getbestblockhash", json!([]))
            .await;
        let best = best.as_str().unwrap();
        assert_eq!(best, blocks.last().unwrap_or(&base).hash().to_string());
        assert_eq!(
            capture
                .ok("getblockhash-genesis", "getblockhash", json!([0]))
                .await,
            genesis
        );
        assert_eq!(
            capture
                .ok("getblockhash-tip", "getblockhash", json!([tip]))
                .await,
            best
        );
        capture
            .err(
                "getblockhash-beyond-tip",
                "getblockhash",
                json!([tip + 1]),
                -109,
            )
            .await;
        let header = capture.tip_queries(tip, best).await;
        // Include all historical tip predecessors for transaction-to-header lookups.
        for index in 0..tip {
            let hash = capture
                .ok(
                    &format!("getblockhash-{index}"),
                    "getblockhash",
                    json!([index]),
                )
                .await;
            for method in ["getblockheader", "getblock"] {
                let value = capture
                    .ok(
                        &format!("{method}-{index}-index"),
                        method,
                        json!([index, 1]),
                    )
                    .await;
                assert_eq!(value["hash"], hash);
                assert_eq!(
                    value["nextblockhash"],
                    blocks[index as usize].hash().to_string()
                );
                assert_eq!(
                    value,
                    capture
                        .ok(&format!("{method}-{index}-hash"), method, json!([hash, 1]))
                        .await
                );
            }
        }
        capture.transaction_queries(&txs, &blocks, pool).await;
        if stage == "03-lag" {
            old_hash = best.to_string();
        }
        if stage == "04-replaced" {
            replacement_hash = best.to_string();
            assert_ne!(replacement_hash, old_hash);
        }
        if !old_hash.is_empty() && stage != "03-lag" {
            for method in ["getblockheader", "getblock"] {
                capture
                    .err(
                        &format!("{method}-old-hash"),
                        method,
                        json!([old_hash, 1]),
                        -101,
                    )
                    .await;
            }
        }
        if matches!(stage, "05-rollback" | "06-recovered") {
            for method in ["getblockheader", "getblock"] {
                capture
                    .err(
                        &format!("{method}-replacement-hash"),
                        method,
                        json!([replacement_hash, 1]),
                        -101,
                    )
                    .await;
            }
        }
        if stage == "02-confirmed" {
            capture
                .err(
                    "getrawtransaction-invalid",
                    "getrawtransaction",
                    json!(["invalid", 1]),
                    -32602,
                )
                .await;
            let tx = capture
                .ok(
                    "getrawtransaction-flag",
                    "getrawtransaction",
                    json!([txs[0].hash().to_string(), "1"]),
                )
                .await;
            assert_eq!(tx["hash"], txs[0].hash().to_string());
            let pool = capture
                .ok("getrawmempool-flag", "getrawmempool", json!([2]))
                .await;
            assert_eq!(pool["height"], tip);
            capture
                .err("getblockhash-negative", "getblockhash", json!([-1]), -32602)
                .await;
            capture
                .err(
                    "getblockhash-overflow",
                    "getblockhash",
                    json!([u64::from(u32::MAX) + 1]),
                    -32602,
                )
                .await;
        }
        let indexed_hash = match indexed {
            -1 => Value::Null,
            0 => json!(genesis),
            _ if stage == "04-replaced" => json!(old_hash),
            _ => json!(best),
        };
        stages.push(json!({"stage":stage,"tip":tip,"block_count":count,"header_count":header_count,
            "indexed_height":indexed,"indexed_hash":indexed_hash,"best_hash":best,"time_ms":header["time"]}));
        drop(capture);
        system.shutdown().await.unwrap();
    }
    json!({"network":network,"magic":settings.network,"genesis_hash":genesis,
        "transactions":{"a":txs[0].hash().to_string(),"b":txs[1].hash().to_string(),"c":txs[2].hash().to_string()},
        "stages":stages})
}

async fn replay(out: Option<&Path>) {
    let mut entries = Vec::new();
    let mainnet = replay_profile("mainnet", ProtocolSettings::mainnet(), out, &mut entries).await;
    let testnet = replay_profile("testnet", ProtocolSettings::testnet(), out, &mut entries).await;
    assert_ne!(mainnet["genesis_hash"], testnet["genesis_hash"]);
    assert_eq!(mainnet["transactions"]["a"], testnet["transactions"]["a"]);
    assert_ne!(mainnet["transactions"]["b"], testnet["transactions"]["b"]);
    let mut files = HashSet::new();
    assert!(
        entries
            .iter()
            .all(|e| files.insert(e["file"].as_str().unwrap()))
    );
    if let Some(out) = out {
        let manifest = json!({
            "schema":1,"source":module_path!(),
            "provenance":"neo-rs embedded network profiles. Local Axum POST / responses checked against RpcServer::dispatch_jsonrpc_call. Independent in-memory storage views, synthetic unsigned transactions and blocks after genesis, no validation, signing, network or rollback.",
            "normalization":"No seed hosts. getversion standbycommittee omitted as [] and ephemeral node nonce normalized to 0. Unordered mempool sets sorted by hash. All other responses are the original HTTP response bytes.",
            "units":"Zero-based tip and header index. Counts include genesis. time, time_ms and blocktime in Unix ms. msperblock is a duration in ms. netfee and sysfee are integer strings in 10^-8 GAS. B exceeds JavaScript's exact integer range.",
            "replay":"cargo test --offline --locked -j 2 -p neo-rpc-server --features mcp --lib -- export_readonly_rpc_boundary --ignored --test-threads=1",
            "output":"target/neo-rpc-boundary",
            "consumer":"Select profile by magic and genesis_hash. Within a network advance stages in order. Match request method and params. JSON-RPC id is 1. Preserve error envelopes. indexed_height and indexed_hash are simulated consumer inputs, not RPC observations. -1 means no indexed block. A shares a hash across networks.",
            "branches":"03-lag has an extra cached header. 04-replaced has the same height and timestamp with a different hash and simulated stale indexed_hash. Old hashes are absent from the new view. 05-rollback returns A to the pool. 06-recovered uses new block hashes with a trailing header cache.",
            "profiles":[mainnet,testnet],"entries":entries
        });
        std::fs::write(
            out.join("manifest.json"),
            serde_json::to_vec_pretty(&manifest).unwrap(),
        )
        .unwrap();
        eprintln!("Recorded {} RPC responses", entries.len());
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn readonly_rpc_boundary_replays_both_networks() {
    replay(None).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "exports local fixtures into target/neo-rpc-boundary"]
async fn export_readonly_rpc_boundary() {
    let target = Path::new(env!("CARGO_MANIFEST_DIR")).join("../target/neo-rpc-boundary");
    replay(Some(&target)).await;
}

/// A separate set of node observations keeps the historical replay manifest stable.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "exports local fixtures into target/neo-rpc-node-status"]
async fn export_readonly_rpc_node_status() {
    use neo_system::state_service::{StateServiceSettings, UnhandledExceptionPolicy};
    let target = Path::new(env!("CARGO_MANIFEST_DIR")).join("../target/neo-rpc-node-status");
    std::fs::create_dir_all(&target).unwrap();
    let mut entries = Vec::new();
    let mut profiles = Vec::new();
    for (network, mut settings) in [
        ("mainnet", ProtocolSettings::mainnet()),
        ("testnet", ProtocolSettings::testnet()),
    ] {
        settings.seed_list.clear();
        let temp = tempfile::tempdir_in(&target).unwrap();
        for stage in ["00-genesis", "01-state-service"] {
            let system = if stage == "00-genesis" {
                test_system_with(settings.clone())
            } else {
                let state = StateServiceSettings {
                    full_state: true,
                    path: temp.path().to_string_lossy().into_owned(),
                    network: settings.network,
                    auto_verify: false,
                    max_find_result_items: 100,
                    exception_policy: UnhandledExceptionPolicy::StopPlugin,
                };
                neo_system::NeoSystem::new_with_state_service(
                    settings.clone(),
                    None,
                    None,
                    Some(state),
                )
                .unwrap()
            };
            let mut capture = rpc_capture(network, stage, &system, Some(&target), &mut entries);
            assert_eq!(
                capture
                    .ok("getconnectioncount", "getconnectioncount", json!([]))
                    .await,
                0
            );
            if stage == "00-genesis" {
                let genesis = LedgerContract::new()
                    .current_hash(&system.store_cache())
                    .unwrap();
                profiles.push(json!({"network":network,"magic":settings.network,"genesis_hash":genesis.to_string()}));
                capture
                    .err("getstateheight", "getstateheight", json!([]), -32601)
                    .await;
            } else {
                assert_eq!(
                    capture
                        .ok("getstateheight", "getstateheight", json!([]))
                        .await,
                    json!({"localrootindex":0,"validatedrootindex":null})
                );
            }
            drop(capture);
            system.shutdown().await.unwrap();
        }
    }
    let manifest = json!({
        "schema":1,"source":module_path!(),
        "provenance":"Offline neo-rs network profiles without seeds or connected peers. Axum POST / compared to direct RPC dispatch. Original response bytes.",
        "consumer":"Match network magic and genesis_hash to boundary. Both stages are at genesis. 00-genesis lacks StateService (-32601). 01-state-service uses temporary storage with automatic verification disabled. No connections is an observed count, not a sync verdict.",
        "units":"getconnectioncount counts peers. State root indices are zero-based block heights. A null validatedrootindex means no validated height.",
        "replay":"cargo test --offline --locked -j 2 -p neo-rpc-server --features mcp --lib -- export_readonly_rpc_node_status --ignored --test-threads=1",
        "output":"target/neo-rpc-node-status","profiles":profiles,"entries":entries
    });
    std::fs::write(
        target.join("manifest.json"),
        serde_json::to_vec_pretty(&manifest).unwrap(),
    )
    .unwrap();
}

#[tokio::test]
async fn ledger_reads_hold_one_view_across_head_changes() {
    use neo_execution::native::ledger_contract::{
        PREFIX_BLOCK, PREFIX_BLOCK_HASH, PREFIX_TRANSACTION,
    };
    use neo_storage::persistence::StoreSnapshot;
    use parking_lot::Mutex;
    use std::sync::Weak;

    let key =
        |prefix: u8, tail: &[u8]| StorageKey::new(LedgerContract::ID, [&[prefix], tail].concat());
    let mut missing_views = Vec::new();
    for mut profile in [ProtocolSettings::mainnet(), ProtocolSettings::testnet()] {
        profile.seed_list.clear();
        let system = test_system_with(profile);
        let server = RpcServer::new(system.clone(), RpcServerConfig::default());
        let handlers = RpcServerBlockchain::register_handlers();
        let genesis = LedgerContract::new()
            .current_hash(&system.store_cache())
            .unwrap();
        let original = make_ledger_block(&system.store_cache(), 1, vec![make_transaction(17)]);
        let replacement = make_ledger_block(&system.store_cache(), 1, vec![make_transaction(18)]);
        let tx = original.transactions[0].hash();
        let hash = original.hash();
        let views = Arc::new(Mutex::new(Vec::<Weak<dyn StoreSnapshot>>::new()));
        let pending = Arc::new(Mutex::new(None::<(StoreCache, Option<Block>)>));
        let pins = views.clone();
        let change = pending.clone();
        let owner = std::thread::current().id();
        system.store().on_new_snapshot(Box::new(move |_, view| {
            if std::thread::current().id() == owner {
                pins.lock().push(Arc::downgrade(&view));
                if let Some((mut staged, branch)) = change.lock().take() {
                    if let Some(block) = branch {
                        store_block(&mut staged, &block);
                    } else {
                        staged.commit();
                    }
                }
            }
        }));
        for (name, args, single_key) in [
            // GetBlockHash now reads just the index row, without opening a tip view.
            ("getblockhash", vec![json!(1)], true),
            ("getblockheader", vec![json!(0), json!(true)], false),
            ("getblockheader", vec![json!(1)], false),
            (
                "getblockheader",
                vec![json!(hash.to_string()), json!(1)],
                false,
            ),
            ("getblockheader", vec![json!(hash.to_string())], true),
            ("getblock", vec![json!(1), json!(1)], false),
            ("getblock", vec![json!(hash.to_string()), json!(0)], false),
            (
                "getrawtransaction",
                vec![json!(tx.to_string()), json!(true)],
                false,
            ),
            (
                "getrawtransaction",
                vec![json!(tx.to_string()), json!(false)],
                true,
            ),
        ] {
            let handler = find_handler(&handlers, name);
            for raw in [false, true] {
                let read = || {
                    let reply = if raw {
                        (handler.raw_callback().unwrap())(&server, &args)
                            .map(|bytes| serde_json::from_slice(&bytes).unwrap())
                    } else {
                        (handler.callback())(&server, &args)
                    };
                    reply.map_err(|err| err.code())
                };
                // Each transition changes only this test's in-memory rows. Trigger it
                // immediately after the first snapshot was pinned, before reading any key.
                store_block(&mut system.context().store_snapshot_cache(), &original);
                views.lock().clear();
                let old = read().unwrap();
                if single_key {
                    assert!(views.lock().is_empty(), "{name} {args:?}");
                    continue;
                }
                let mut staged = system.context().store_snapshot_cache();
                staged.delete(key(PREFIX_BLOCK, &hash.to_bytes()));
                staged.delete(key(PREFIX_TRANSACTION, &tx.to_bytes()));
                let to_genesis = args[0] == 0;
                if to_genesis {
                    staged.delete(key(PREFIX_BLOCK_HASH, &1u32.to_be_bytes()));
                    LedgerContract::new()
                        .set_current_block_state(staged.data_cache(), &genesis, 0)
                        .unwrap();
                }
                *pending.lock() = Some((staged, (!to_genesis).then(|| replacement.clone())));
                views.lock().clear();
                assert_eq!(read().unwrap(), old, "{name} {args:?} raw={raw}");
                if pending.lock().take().is_some() {
                    missing_views.push((name, raw));
                    continue;
                }
                let pins = std::mem::take(&mut *views.lock());
                assert_eq!(pins.len(), 1, "{name} {args:?}");
                assert!(pins[0].upgrade().is_none());
                let fresh = read();
                assert_ne!(fresh, Ok(old));
                match name {
                    "getrawtransaction" => assert_eq!(fresh, Err(-103)),
                    _ if to_genesis => assert_eq!(fresh.unwrap()["confirmations"], 1),
                    _ if args[0].is_string() => assert_eq!(fresh, Err(-101)),
                    _ => assert!(fresh.is_ok()),
                }
            }
        }
    }
    assert!(missing_views.is_empty(), "{missing_views:?}");
}

#[tokio::test]
async fn header_only_reads_match_the_ledger_for_wide_and_damaged_records() {
    let ledger = LedgerContract::new();
    let handlers = RpcServerBlockchain::register_handlers();
    for version in [0, 1] {
        let system = test_system();
        let server = RpcServer::new(system.clone(), RpcServerConfig::default());
        let mut block = make_ledger_block(&system.store_cache(), 1, vec![make_transaction(17)]);
        block.header.set_version(version);
        if version == 1 {
            block.header.witness = Witness::new_with_scripts(vec![0x11; 253], vec![0x22; 252]);
        }
        store_block(&mut system.context().store_snapshot_cache(), &block);
        let hash = block.hash();
        let tx = block.transactions[0].hash();
        let (key, _) = ledger
            .encode_trimmed_block_entry(&block.header, &hash, &[])
            .unwrap();
        let read = |name: &str, args: &[Value]| {
            let handler = find_handler(&handlers, name);
            let dom = (handler.callback())(&server, args).map_err(|e| e.code());
            let raw = (handler.raw_callback().unwrap())(&server, args)
                .map(|bytes| serde_json::from_slice::<Value>(&bytes).unwrap())
                .map_err(|e| e.code());
            assert_eq!(raw, dom, "{name}");
            dom
        };
        // Only the stored row changes. No block is submitted or validated.
        let check = |payload: Option<Vec<u8>>| {
            let mut write = system.context().store_snapshot_cache();
            if let Some(bytes) = payload {
                write
                    .try_update(key.clone(), StorageItem::from_bytes(bytes))
                    .unwrap();
            } else {
                write.delete(key.clone());
            }
            write.try_commit().unwrap();
            let header = read("getblockheader", &[json!(hash.to_string())]);
            let transaction = read("getrawtransaction", &[json!(tx.to_string()), json!(1)]);
            match ledger.get_trimmed_block(&system.store_cache(), &hash) {
                Ok(Some(record)) => {
                    assert_eq!(
                        header.unwrap(),
                        Base64::encode(record.header.to_array().unwrap())
                    );
                    assert_eq!(transaction.unwrap()["blocktime"], record.header.timestamp());
                    Ok(true)
                }
                Ok(None) => {
                    assert_eq!(header, Err(-101));
                    // A confirmed transaction requires its containing header for verbose output.
                    assert_eq!(transaction, Err(-32603));
                    Ok(false)
                }
                Err(_) => {
                    assert_eq!(header, Err(-32603));
                    assert_eq!(transaction, Err(-32603));
                    Err(())
                }
            }
        };
        for count in [0, 1, 252, 253, 512, 1000, usize::from(u16::MAX)] {
            let (_, item) = ledger
                .encode_trimmed_block_entry(&block.header, &hash, &vec![tx; count])
                .unwrap();
            let mut bytes = item.value_bytes().into_owned();
            assert_eq!(check(Some(bytes.clone())), Ok(true));
            bytes.pop();
            assert_eq!(check(Some(bytes)), Err(()));
        }
        let header = block.header.to_array().unwrap();
        // Preserve the codec's acceptance of non-minimal lengths and trailing data.
        assert_eq!(
            check(Some([header.as_slice(), &[0xfd, 0, 0, 0xab]].concat())),
            Ok(true)
        );
        let mut too_many = [header.as_slice(), &[0xfe, 0, 0, 1, 0]].concat();
        too_many.resize(too_many.len() + 65_536 * neo_primitives::UINT256_SIZE, 0);
        assert_eq!(check(Some(too_many)), Err(()));
        let mut invalid = [header.as_slice(), &[0]].concat();
        invalid[Header::UNSIGNED_WIRE_SIZE] = 2;
        assert_eq!(check(Some(invalid)), Err(()));
        let mut unsupported = block.header.clone();
        unsupported.set_version(2);
        let (_, item) = ledger
            .encode_trimmed_block_entry(&unsupported, &hash, &[])
            .unwrap();
        assert_eq!(check(Some(item.value_bytes().into_owned())), Err(()));
        assert_eq!(check(Some(vec![])), Err(()));
        assert_eq!(check(None), Ok(false));
    }
}

#[tokio::test]
#[ignore = "local comparison of callback overhead on synthetic ledger rows"]
async fn ledger_read_timing() {
    use std::time::Instant;
    let system = test_system();
    let server = RpcServer::new(system.clone(), RpcServerConfig::default());
    let block = make_ledger_block(&system.store_cache(), 1, vec![make_transaction(17)]);
    store_block(&mut system.context().store_snapshot_cache(), &block);
    let handlers = RpcServerBlockchain::register_handlers();
    let measure = |name: &str, args: &[Value], width| {
        let callback = find_handler(&handlers, name).raw_callback().unwrap();
        let read = || callback(&server, args).unwrap();
        let expected = read();
        let mut ns = [0; 7];
        for sample in &mut ns {
            let start = Instant::now();
            for _ in 0..256 {
                std::hint::black_box(read());
            }
            *sample = start.elapsed().as_nanos() / 256;
        }
        ns.sort_unstable();
        assert_eq!(read(), expected);
        eprintln!(
            "{name} width={width} bytes={} median_ns={}",
            expected.len(),
            ns[3]
        );
    };
    let tx = block.transactions[0].hash();
    measure("getblockhash", &[json!(1)], 1);
    measure("getblockheader", &[json!(0), json!(true)], 0);
    measure("getblock", &[json!(1), json!(true)], 1);
    measure(
        "getrawtransaction",
        &[json!(tx.to_string()), json!(false)],
        1,
    );
    for width in [1, 512, 1000] {
        let (key, item) = LedgerContract::new()
            .encode_trimmed_block_entry(&block.header, &block.hash(), &vec![tx; width])
            .unwrap();
        let mut store = system.context().store_snapshot_cache();
        store.try_update(key, item).unwrap();
        store.try_commit().unwrap();
        measure("getblockheader", &[json!(1), json!(true)], width);
        measure("getblockheader", &[json!(block.hash().to_string())], width);
        measure(
            "getrawtransaction",
            &[json!(tx.to_string()), json!(true)],
            width,
        );
    }
}

#[tokio::test]
async fn cached_header_count_precedes_even_a_newer_or_damaged_ledger() {
    let system = test_system();
    let server = RpcServer::new(system.clone(), RpcServerConfig::default());
    let cache = system.context().header_cache();
    let block = make_ledger_block(&system.store_cache(), 1, vec![]);
    assert!(cache.add(block.header.clone()));
    assert_eq!(
        RpcServerBlockchain::block_header_count_val(&server).unwrap(),
        2
    );
    store_block(&mut system.context().store_snapshot_cache(), &block);
    let next = make_ledger_block(&system.store_cache(), 2, vec![]);
    store_block(&mut system.context().store_snapshot_cache(), &next);
    let count = RpcServerBlockchain::block_count_val(&system).unwrap();
    assert_eq!(count, 3);
    assert_eq!(
        RpcServerBlockchain::block_header_count_val(&server).unwrap(),
        2
    );

    // RpcServer.Blockchain.cs only reads CurrentIndex when the header cache is empty.
    store_storage_item(
        &mut system.context().store_snapshot_cache(),
        LedgerContract::ID,
        &[neo_execution::native::ledger_contract::PREFIX_CURRENT_BLOCK],
        &[0xff],
    );
    assert_eq!(cache.last_index(), Some(1));
    let error = RpcServerBlockchain::block_count_val(&system).unwrap_err();
    assert_eq!(error.code(), -32603);
    assert_eq!(
        RpcServerBlockchain::block_header_count_val(&server).unwrap(),
        2
    );
}

#[tokio::test]
async fn head_reads_use_only_the_requested_ledger_record() {
    use neo_execution::native::ledger_contract::{PREFIX_BLOCK_HASH, PREFIX_CURRENT_BLOCK};

    let system = test_system();
    let server = RpcServer::new(system.clone(), RpcServerConfig::default());
    let handlers = RpcServerBlockchain::register_handlers();
    let read = |name: &str, args: &[Value]| {
        let handler = find_handler(&handlers, name);
        let value = (handler.callback())(&server, args).map_err(|error| error.code());
        let raw = (handler.raw_callback().unwrap())(&server, args)
            .map(|bytes| serde_json::from_slice::<Value>(&bytes).unwrap())
            .map_err(|error| error.code());
        assert_eq!(raw, value, "{name}");
        value
    };
    let head = StorageKey::create(LedgerContract::ID, PREFIX_CURRENT_BLOCK);
    let mapping =
        |height| StorageKey::create_with_uint32(LedgerContract::ID, PREFIX_BLOCK_HASH, height);
    let put = |prefix, suffix: &[u8], bytes: &[u8]| {
        store_storage_item(
            &mut system.context().store_snapshot_cache(),
            LedgerContract::ID,
            &[&[prefix][..], suffix].concat(),
            bytes,
        );
    };

    // A mapping may be present above the tip. GetBlockHash reads the mapping alone.
    let index = 0x01020304u32;
    let hash = UInt256::from_bytes(&[3; 32]).unwrap();
    put(PREFIX_BLOCK_HASH, &index.to_be_bytes(), &hash.to_bytes());
    assert_eq!(
        read("getblockhash", &[json!(index)]),
        Ok(json!(hash.to_string()))
    );
    put(PREFIX_CURRENT_BLOCK, &[], &[0xff]);
    assert_eq!(
        read("getblockhash", &[json!(index)]),
        Ok(json!(hash.to_string()))
    );
    assert_eq!(read("getblockhash", &[json!(2)]), Err(-109));
    put(PREFIX_BLOCK_HASH, &index.to_be_bytes(), &[0; 31]);
    assert_eq!(read("getblockhash", &[json!(index)]), Err(-32603));

    // Without either mapping or the head pointer, runtime accessors use pre-genesis defaults.
    let mut store = system.context().store_snapshot_cache();
    store.delete(mapping(0));
    store.delete(mapping(index));
    store.delete(head);
    store.commit();
    for name in ["getblockcount", "getbestblockhash", "getblockheadercount"] {
        assert_eq!(read(name, &[]), Err(-32603));
    }
    assert_eq!(read("getblockhash", &[json!(index)]), Err(-109));
    assert_eq!(read("getrawmempool", &[json!(true)]), Err(-32603));
    assert_eq!(read("getrawmempool", &[json!(false)]), Ok(json!([])));

    // Retain the 36-byte legacy pointer and the local saturated count at u32::MAX.
    let mut bytes = hash.to_bytes();
    bytes.extend_from_slice(&u32::MAX.to_le_bytes());
    put(PREFIX_CURRENT_BLOCK, &[], &bytes);
    assert_eq!(read("getblockcount", &[]), Ok(json!(u32::MAX)));
    assert_eq!(read("getblockheadercount", &[]), Ok(json!(u32::MAX)));
    assert_eq!(read("getbestblockhash", &[]), Ok(json!(hash.to_string())));
    assert_eq!(
        read("getrawmempool", &[json!(true)]).unwrap()["height"],
        u32::MAX
    );
}

#[tokio::test]
async fn last_u32_block_has_no_successor() {
    let system = test_system();
    let server = RpcServer::new(system.clone(), RpcServerConfig::default());
    let block = make_ledger_block(&system.store_cache(), u32::MAX, vec![]);
    store_block(&mut system.context().store_snapshot_cache(), &block);
    let handlers = RpcServerBlockchain::register_handlers();
    for name in ["getblock", "getblockheader"] {
        let handler = find_handler(&handlers, name);
        let params = [json!(u32::MAX), json!(true)];
        let value = (handler.callback())(&server, &params).unwrap();
        assert!(value.get("nextblockhash").is_none(), "{name} {value}");
        let raw = (handler.raw_callback().unwrap())(&server, &params).unwrap();
        assert_eq!(serde_json::from_slice::<Value>(&raw).unwrap(), value);
    }
}

#[tokio::test]
async fn genesis_confirmations_saturate_at_max_tip() {
    let system = test_system();
    let server = RpcServer::new(system.clone(), RpcServerConfig::default());
    let mut store = system.context().store_snapshot_cache();
    LedgerContract::new()
        .set_current_block_state(store.data_cache(), &UInt256::zero(), u32::MAX)
        .unwrap();
    store.commit();
    let handlers = RpcServerBlockchain::register_handlers();
    for name in ["getblock", "getblockheader"] {
        let handler = find_handler(&handlers, name);
        let params = [json!(0), json!(1)];
        let value = (handler.callback())(&server, &params).unwrap();
        assert_eq!(value["confirmations"], u32::MAX);
        let raw = (handler.raw_callback().unwrap())(&server, &params).unwrap();
        assert_eq!(serde_json::from_slice::<Value>(&raw).unwrap(), value);
    }
}
