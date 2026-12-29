//! Exercise the MCP adapter against an in-memory recorder, without running a VM.

use super::*;
use crate::rpc_server::{RpcHandler, RpcMethodDescriptor};
use crate::test_support::test_system;
use parking_lot::Mutex;
use tower::ServiceExt;

fn mcp_router(handle: Weak<RwLock<RpcServer>>) -> Router {
    build_discovery_and_mcp_routes(
        handle,
        Arc::new(HashSet::new()),
        Arc::new(None),
        "1.0.0",
        8192,
        None,
        crate::openapi::DiscoveryCapabilities {
            mcp: true,
            ..Default::default()
        },
    )
}

async fn request(router: &Router, method: &str, params: Value) -> Value {
    let body = json!({
        "jsonrpc": "2.0", "id": 17, "method": method, "params": params
    })
    .to_string();
    let req = axum::http::Request::post("/mcp")
        .header(CONTENT_LENGTH, body.len())
        .body(axum::body::Body::from(body))
        .unwrap();
    let response = router.clone().oneshot(req).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let bytes = axum::body::to_bytes(response.into_body(), 65536)
        .await
        .unwrap();
    serde_json::from_slice(&bytes).unwrap()
}

async fn simulate(router: &Router, fee: Option<Value>) -> Value {
    let mut arguments = json!({"script_base64": "QA=="});
    if let Some(fee) = fee {
        arguments["max_fee_datoshi"] = fee;
    }
    request(
        router,
        "tools/call",
        json!({"name": "neo_simulate_transaction", "arguments": arguments}),
    )
    .await
}

#[tokio::test]
async fn mcp_detached_node_allows_discovery_but_has_no_ledger_height() {
    let router = mcp_router(Weak::new());
    assert!(request(&router, "tools/list", json!({})).await["result"]["tools"].is_array());
    for name in ["neo_get_node_status", "neo_get_block_count"] {
        let response = request(&router, "tools/call", json!({"name": name})).await;
        assert_eq!(response["id"], 17);
        assert_eq!(response["error"]["code"], -32000, "{response}");
        assert!(response.get("result").is_none());
    }
}

#[tokio::test]
async fn mcp_count_and_status_follow_persisted_rpc_tip_even_if_cache_lags() {
    use crate::rpc_server_blockchain::RpcServerBlockchain;
    use neo_execution::native::LedgerContract;
    use neo_primitives::UInt256;

    let system = test_system();
    let mut rpc = RpcServer::new(system.clone(), RpcServerConfig::default());
    rpc.register_handlers(RpcServerBlockchain::register_handlers());
    let server = Arc::new(RwLock::new(rpc));
    let router = mcp_router(Arc::downgrade(&server));
    for index in [1, u32::MAX] {
        let mut store = system.context().store_snapshot_cache();
        LedgerContract::new()
            .set_current_block_state(store.data_cache(), &UInt256::zero(), index)
            .unwrap();
        store.commit();
        let rpc = server
            .read()
            .dispatch_jsonrpc_call(Some(json!(1)), "getblockcount", &[]);
        assert_eq!(rpc["result"], index.saturating_add(1));
        for name in ["neo_get_block_count", "neo_get_node_status"] {
            let response = request(&router, "tools/call", json!({"name":name})).await;
            let data: Value =
                serde_json::from_str(response["result"]["content"][0]["text"].as_str().unwrap())
                    .unwrap();
            assert_eq!(data["block_count"], rpc["result"], "{name}");
        }
    }
}

async fn check_status_networks(out: Option<&std::path::Path>) {
    use neo_cryptography::{Crypto, Hex};
    use neo_protocol::ProtocolSettings;
    let mut entries = Vec::new();
    for (network, mut settings) in [
        ("mainnet", ProtocolSettings::mainnet()),
        ("testnet", ProtocolSettings::testnet()),
    ] {
        settings.seed_list.clear();
        let magic = settings.network;
        let system = crate::test_support::test_system_with(settings);
        let server = Arc::new(RwLock::new(RpcServer::new(
            system.clone(),
            RpcServerConfig::default(),
        )));
        let router = mcp_router(Arc::downgrade(&server));
        let params = json!({"name":"neo_get_node_status"});
        let response = request(&router, "tools/call", params.clone()).await;
        let data: Value =
            serde_json::from_str(response["result"]["content"][0]["text"].as_str().unwrap())
                .unwrap();
        assert_eq!(data["block_count"], 1);
        assert_eq!(data["network_magic"], magic, "{network}");
        if let Some(dir) = out {
            let file = format!("{network}.json");
            let bytes = serde_json::to_vec_pretty(&response).unwrap();
            std::fs::write(dir.join(&file), &bytes).unwrap();
            entries.push(json!({"network":network,"network_magic":magic,"file":file,
                "request":{"jsonrpc":"2.0","id":17,"method":"tools/call","params":params},
                "sha256":Hex::encode(Crypto::sha256(&bytes))}));
        }
        system.shutdown().await.unwrap();
    }
    if let Some(dir) = out {
        let manifest = json!({"schema":1,"source":module_path!(),
            "provenance":"Offline Axum POST /mcp with each embedded node profile at genesis. No seeds or connected peers. Test adapter version 1.0.0. Responses reserialized with indentation.",
            "units":"block_count includes genesis. network_magic identifies the configured protocol network and does not verify the genesis hash. Compare an independent getblockhash [0] response before selecting a chain.",
            "replay":"cargo test --offline --locked -j 2 -p neo-rpc-server --features mcp --lib -- export_mcp_status_networks --ignored --test-threads=1",
            "output":"target/neo-mcp-status","entries":entries});
        std::fs::write(
            dir.join("manifest.json"),
            serde_json::to_vec_pretty(&manifest).unwrap(),
        )
        .unwrap();
    }
}

#[tokio::test]
async fn mcp_status_distinguishes_networks_with_the_same_count() {
    check_status_networks(None).await;
}

#[tokio::test]
#[ignore = "exports local fixtures into target/neo-mcp-status"]
async fn export_mcp_status_networks() {
    let target = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../target/neo-mcp-status");
    std::fs::create_dir_all(&target).unwrap();
    check_status_networks(Some(&target)).await;
}

#[tokio::test]
async fn mcp_busy_node_returns_retryable_error_and_recovers() {
    let server = Arc::new(RwLock::new(RpcServer::new(
        test_system(),
        RpcServerConfig::default(),
    )));
    let router = mcp_router(Arc::downgrade(&server));
    let locked = server.clone();
    let (ready, acquired) = tokio::sync::oneshot::channel();
    let (release, wait) = std::sync::mpsc::channel::<()>();
    let holder = tokio::task::spawn_blocking(move || {
        let _writer = locked.write();
        ready.send(()).unwrap();
        let _ = wait.recv_timeout(std::time::Duration::from_secs(2));
    });
    acquired.await.unwrap();
    let params = json!({"name": "neo_get_node_status"});
    let response = request(&router, "tools/call", params.clone()).await;
    drop(release);
    holder.await.unwrap();
    assert_eq!(response["id"], 17);
    assert_eq!(response["error"]["code"], -32000, "{response}");
    let response = request(&router, "tools/call", params).await;
    let status: Value =
        serde_json::from_str(response["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(status["block_count"], 1);
}

#[tokio::test]
async fn mcp_cancellation_releases_queued_jobs_but_keeps_running_permits() {
    use std::time::Duration;
    let (entered, started) = tokio::sync::oneshot::channel();
    let (release, wait) = std::sync::mpsc::channel::<()>();
    let latch = Mutex::new(Some((entered, wait)));
    let calls = Arc::new(Mutex::new(Vec::new()));
    let recorder = Arc::clone(&calls);
    let mut rpc = RpcServer::new(test_system(), RpcServerConfig::default());
    rpc.register_method(RpcHandler::new(
        RpcMethodDescriptor::new("getapplicationlog"),
        Arc::new(move |_, params| {
            let name = params[0].as_str().unwrap();
            recorder.lock().push(name.to_owned());
            if name == "running" {
                let (entered, wait) = latch.lock().take().unwrap();
                entered.send(()).unwrap();
                let _ = wait.recv_timeout(Duration::from_secs(5));
            }
            Ok(json!({"txid":name,"executions":[]}))
        }),
    ));
    let server = Arc::new(RwLock::new(rpc));
    let router = mcp_router(Arc::downgrade(&server));
    let limiter = server.read().heavy_rpc_limiter();
    limiter.set_effective_cap(1);
    tokio::task::spawn_blocking(move || {
        // One occupied blocking thread makes the distinction between queued and running deterministic.
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .max_blocking_threads(1)
            .build()
            .unwrap();
        rt.block_on(async move {
            let call = |key| {
                request(
                    &router,
                    "tools/call",
                    json!({"name":"neo_get_application_log","arguments":{"tx_hash":key}}),
                )
            };
            let (unblock, blocked) = std::sync::mpsc::channel::<()>();
            let (ready, occupied) = tokio::sync::oneshot::channel();
            let blocker = tokio::task::spawn_blocking(move || {
                ready.send(()).unwrap();
                let _ = blocked.recv_timeout(Duration::from_secs(5));
            });
            occupied.await.unwrap();
            let mut queued = Box::pin(call("queued"));
            assert!(
                tokio::time::timeout(Duration::from_millis(20), &mut queued)
                    .await
                    .is_err()
            );
            assert_eq!(limiter.stats().0, 1);
            drop(queued);
            let slots = limiter.stats().0;
            drop(unblock);
            blocker.await.unwrap();
            tokio::task::spawn_blocking(|| {}).await.unwrap();
            eprintln!(
                "queued after drop permits={slots}, dispatched={}",
                calls.lock().len()
            );
            assert_eq!(slots, 0);
            assert!(calls.lock().is_empty());

            let mut running = Box::pin(call("running"));
            tokio::select! {
                ready = started => ready.unwrap(),
                _ = &mut running => panic!("running request unexpectedly finished"),
            }
            drop(running);
            assert!(limiter.try_acquire().is_none());
            drop(release);
            tokio::task::spawn_blocking(|| {}).await.unwrap();
            assert_eq!(limiter.stats().0, 0);
            for key in ["retry", "fresh"] {
                let reply = call(key).await;
                assert_eq!(reply["id"], 17);
                let payload: Value =
                    serde_json::from_str(reply["result"]["content"][0]["text"].as_str().unwrap())
                        .unwrap();
                assert_eq!(payload["log"]["txid"], key);
            }
            assert_eq!(&*calls.lock(), &["running", "retry", "fresh"]);
        });
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn mcp_portfolio_uses_one_snapshot_for_both_native_balances() {
    use neo_execution::{GasToken, NeoToken, native::fungible_token::PREFIX_ACCOUNT};
    use neo_primitives::UInt160;
    use neo_storage::persistence::ReadOnlyStoreGeneric;
    use neo_storage::{StorageItem, StorageKey};
    let system = test_system();
    let rpc = RpcServer::new(system.clone(), RpcServerConfig::default());
    let server = Arc::new(RwLock::new(rpc));
    let router = mcp_router(Arc::downgrade(&server));
    let account = UInt160::from_bytes(&[0x37; 20]).unwrap();
    let stage = |neo, gas| {
        let mut store = system.context().store_snapshot_cache();
        for (id, row) in [
            (
                NeoToken::ID,
                vec![0x41, 4, 0x21, 1, neo, 0x21, 0, 0, 0x21, 0],
            ),
            (GasToken::ID, vec![0x41, 1, 0x21, 1, gas]),
        ] {
            let key = StorageKey::create_with_uint160(id, PREFIX_ACCOUNT, &account);
            let item = StorageItem::from_bytes(row);
            if store.try_get(&key).is_some() {
                store.update(key, item);
            } else {
                store.add(key, item);
            }
        }
        store
    };
    stage(7, 23).commit();
    let pending = Mutex::new(Some(stage(13, 41)));
    system.store().on_new_snapshot(Box::new(move |_, _| {
        if let Some(mut staged) = pending.lock().take() {
            staged.commit();
        }
    }));
    for expected in [["7", "23"], ["13", "41"]] {
        let reply = request(
            &router,
            "tools/call",
            json!({"name":"neo_get_account_portfolio","arguments":{"address":account.to_string()}}),
        )
        .await;
        let payload: Value =
            serde_json::from_str(reply["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
        let balances = &payload["portfolio"]["balance"];
        assert_eq!(
            [0, 1].map(|i| balances[i]["amount"]["content"].as_str().unwrap()),
            expected
        );
    }
}

#[tokio::test]
async fn mcp_portfolio_distinguishes_absent_accounts_from_unreadable_balances() {
    use neo_execution::native::fungible_token::PREFIX_ACCOUNT;
    use neo_execution::{GasToken, NeoToken};
    use neo_primitives::UInt160;
    use neo_storage::{StorageItem, StorageKey};

    for (token, contract) in [("NEO", NeoToken::ID), ("GAS", GasToken::ID)] {
        let system = test_system();
        let mut rpc = RpcServer::new(system.clone(), RpcServerConfig::default());
        rpc.register_method(RpcHandler::new(
            RpcMethodDescriptor::new("getnep17balances"),
            Arc::new(|_, _| Err(RpcError::method_not_found())),
        ));
        let server = Arc::new(RwLock::new(rpc));
        let router = mcp_router(Arc::downgrade(&server));
        let account = UInt160::from_bytes(&[0x37; 20]).unwrap();
        let portfolio = |address: String| {
            request(
                &router,
                "tools/call",
                json!({"name":"neo_get_account_portfolio", "arguments":{"address": address}}),
            )
        };
        let absent = portfolio(account.to_string()).await;
        let payload: Value =
            serde_json::from_str(absent["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
        assert_eq!(payload["portfolio"]["trackerFallback"], true);
        for item in payload["portfolio"]["balance"].as_array().unwrap() {
            assert_eq!(item["amount"]["content"], "0");
        }
        let mut store = system.context().store_snapshot_cache();
        store.add(
            StorageKey::create_with_uint160(contract, PREFIX_ACCOUNT, &account),
            StorageItem::from_bytes(vec![0xff]),
        );
        store.commit();
        let failed = portfolio(account.to_string()).await;
        eprintln!(
            "corrupt {token} returned success={}",
            failed.get("result").is_some()
        );
        assert_eq!(failed["id"], 17);
        assert_eq!(failed["error"]["code"], -32000, "{token}");
        assert!(failed["error"]["message"].as_str().unwrap().contains(token));
        assert!(failed.get("result").is_none());
        assert_eq!(
            portfolio("invalid".to_string()).await["error"]["code"],
            -32602
        );
        assert!(portfolio(UInt160::zero().to_string()).await["result"].is_object());
    }
}

async fn peer_request(router: &Router, body: Value) -> (StatusCode, bytes::Bytes) {
    let body = body.to_string();
    let req = axum::http::Request::post("/mcp")
        .header(CONTENT_LENGTH, body.len())
        .extension(SocketAddr::from(([127, 0, 0, 1], 41235)))
        .body(axum::body::Body::from(body))
        .unwrap();
    let response = router.clone().oneshot(req).await.unwrap();
    (
        response.status(),
        axum::body::to_bytes(response.into_body(), 3 * 1024 * 1024)
            .await
            .unwrap(),
    )
}

#[tokio::test]
async fn mcp_http_handshake_acknowledges_only_valid_notifications_and_pings() {
    let router = mcp_router(Weak::new());
    let send = |body| peer_request(&router, body);
    let (status, bytes) = send(json!({"jsonrpc":"2.0","method":"initialize","id":1})).await;
    assert_eq!(status, StatusCode::OK);
    let init: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(init["result"]["serverInfo"]["readOnly"], true);
    for name in ["notifications/initialized", "notifications/cancelled"] {
        let (status, bytes) =
            send(json!({"jsonrpc":"2.0","method":name,"params":{"requestId":42}})).await;
        assert_eq!(status, StatusCode::ACCEPTED, "{name}");
        assert!(bytes.is_empty());
    }
    for id in [json!("health"), json!(0), json!(9_007_199_254_740_993u64)] {
        let (status, bytes) = send(json!({"jsonrpc":"2.0","method":"ping","id":id})).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            serde_json::from_slice::<Value>(&bytes).unwrap(),
            json!({"jsonrpc":"2.0","id":id,"result":{}})
        );
    }
    for (body, code) in [
        (
            json!({"jsonrpc":"1.0","method":"notifications/initialized"}),
            -32600,
        ),
        (json!({"jsonrpc":"1.0","method":"ping","id":42}), -32600),
        (
            json!({"jsonrpc":"2.0","method":"notifications/initialized","id":"unexpected"}),
            -32601,
        ),
        (
            json!({"jsonrpc":"2.0","method":"notifications/initialized","id":null}),
            -32601,
        ),
        (json!({"jsonrpc":"2.0","method":"notifications/"}), -32601),
        (
            json!({"jsonrpc":"2.0","method":"notifications/initialized","params":42}),
            -32601,
        ),
    ] {
        let (status, bytes) = send(body.clone()).await;
        assert_eq!(status, StatusCode::OK);
        let reply: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(reply["id"], body["id"]);
        assert_eq!(reply["error"]["code"], code, "{body}");
    }
    let (status, bytes) = send(json!({"jsonrpc":"2.0","method":"tools/list"})).await;
    assert_eq!(status, StatusCode::OK);
    assert!(serde_json::from_slice::<Value>(&bytes).unwrap()["result"]["tools"].is_array());
}

#[tokio::test]
async fn mcp_handshake_reuses_auth_and_standard_quota() {
    let make = |auth| {
        build_discovery_and_mcp_routes(
            Weak::new(),
            Arc::new(HashSet::new()),
            Arc::new(auth),
            "1.0",
            8192,
            Some(Arc::new(GovernorRateLimiter::new(RateLimitConfig {
                max_rps: 1,
                burst: 1,
            }))),
            crate::openapi::DiscoveryCapabilities {
                mcp: true,
                ..Default::default()
            },
        )
    };
    let init = json!({"jsonrpc":"2.0","method":"notifications/initialized"});
    let ping = json!({"jsonrpc":"2.0","method":"ping","id":4});
    let protected = make(Some(BasicAuth {
        user: b"test".to_vec(),
        pass: b"fixture".to_vec(),
    }));
    for body in [&init, &ping] {
        assert_eq!(
            peer_request(&protected, body.clone()).await.0,
            StatusCode::UNAUTHORIZED
        );
    }
    let router = make(None);
    assert_eq!(peer_request(&router, init).await.0, StatusCode::ACCEPTED);
    assert_eq!(
        peer_request(&router, ping).await.0,
        StatusCode::TOO_MANY_REQUESTS
    );
}

#[tokio::test]
async fn mcp_standard_entrance_and_expensive_tier_are_each_charged_once() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    let mut rpc = RpcServer::new(test_system(), RpcServerConfig::default());
    let count = Arc::new(AtomicUsize::new(0));
    for method in ["getcontractstate", "getapplicationlog"] {
        let count = count.clone();
        rpc.register_method(RpcHandler::new(
            RpcMethodDescriptor::new(method),
            Arc::new(move |_, _| {
                count.fetch_add(1, Ordering::SeqCst);
                Ok(json!({"synthetic":true}))
            }),
        ));
    }
    let server = Arc::new(RwLock::new(rpc));
    let mut observed = Vec::new();
    for (burst, rps, name, arguments) in [
        (
            1,
            1,
            "neo_get_contract_manifest",
            json!({"contract":"example"}),
        ),
        (
            3,
            1,
            "neo_get_contract_manifest",
            json!({"contract":"example"}),
        ),
        (
            5,
            5,
            "neo_get_application_log",
            json!({"tx_hash":"example"}),
        ),
    ] {
        let limiter = Arc::new(GovernorRateLimiter::new(RateLimitConfig {
            max_rps: rps,
            burst,
        }));
        let router = build_discovery_and_mcp_routes(
            Arc::downgrade(&server),
            Arc::new(HashSet::new()),
            Arc::new(None),
            "1.0",
            8192,
            Some(limiter.clone()),
            crate::openapi::DiscoveryCapabilities {
                mcp: true,
                ..Default::default()
            },
        );
        let body = json!({"jsonrpc":"2.0","id":"peer","method":"tools/call","params":{"name":name,"arguments":arguments}});
        let mut errors = Vec::new();
        for _ in 0..burst {
            let (status, bytes) = peer_request(&router, body.clone()).await;
            let reply: Value = serde_json::from_slice(&bytes).unwrap();
            if reply.get("result").is_none() {
                errors.push((
                    status.as_u16(),
                    reply["error"]["code"].as_i64(),
                    reply["error"]["data"]["rpc_code"].as_i64(),
                ));
            }
        }
        let (next, _) = peer_request(&router, body.clone()).await;
        let starts = count.swap(0, Ordering::SeqCst);
        eprintln!("{name} burst={burst} starts={starts} refusals={errors:?} next={next}");
        observed.push((starts, errors, next));
    }
    let rate_limited = (200, Some(-32000), Some(-32001));
    assert_eq!(
        observed,
        vec![
            (1, vec![], StatusCode::TOO_MANY_REQUESTS),
            (3, vec![], StatusCode::TOO_MANY_REQUESTS),
            (1, vec![rate_limited; 4], StatusCode::TOO_MANY_REQUESTS),
        ]
    );
}

#[tokio::test]
async fn mcp_chain_errors_keep_business_codes_and_bound_server_details() {
    let mut rpc = RpcServer::new(test_system(), RpcServerConfig::default());
    rpc.register_method(RpcHandler::new(
        RpcMethodDescriptor::new("getapplicationlog"),
        Arc::new(|_, params| {
            let err = match params[0].as_str().unwrap() {
                "internal" => RpcError::internal_server_error().with_data("Z".repeat(1_050_000)),
                "limited" => RpcError::too_many_requests(),
                "denied" => RpcError::access_denied(),
                "argument" => RpcError::invalid_params().with_data("invalid height"),
                "large argument" => RpcError::invalid_params().with_data("Z".repeat(1_050_000)),
                "unknown" => RpcError::unknown_transaction(),
                _ => return Ok(json!({"synthetic":true})),
            };
            Err(err)
        }),
    ));
    let server = Arc::new(RwLock::new(rpc));
    let router = mcp_router(Arc::downgrade(&server));
    let mut seen = Vec::new();
    for name in [
        "internal",
        "limited",
        "denied",
        "argument",
        "large argument",
        "unknown",
        "retry",
    ] {
        let (status, bytes) = peer_request(&router,json!({"jsonrpc":"2.0","id":name,"method":"tools/call","params":{"name":"neo_get_application_log","arguments":{"tx_hash":name}}})).await;
        assert_eq!(status, StatusCode::OK);
        let reply: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(reply["id"], name);
        let msg = reply["error"]["message"].as_str().unwrap_or("");
        let code = reply["error"]["code"].as_i64();
        let rpc_code = reply["error"]["data"]["rpc_code"].as_i64();
        eprintln!(
            "name={name} length={} error={code:?} rpc={rpc_code:?}",
            bytes.len()
        );
        match name {
            "denied" => assert!(msg.starts_with("-600: ")),
            "argument" => assert!(msg.contains("invalid height")),
            "unknown" => assert!(msg.starts_with("-103: ")),
            "retry" => assert!(reply.get("result").is_some()),
            _ => {}
        }
        seen.push((code, rpc_code, bytes.len() < 512 && !msg.contains("ZZZ")));
    }
    let argument = (Some(-32602), None, true);
    assert_eq!(
        seen,
        vec![
            (Some(-32000), Some(-32603), true),
            (Some(-32000), Some(-32001), true),
            argument,
            argument,
            argument,
            argument,
            (None, None, true),
        ]
    );
    // The native RPC envelope retains its original code, message and data.
    let native = server.read().dispatch_jsonrpc_call(
        Some(json!(42)),
        "getapplicationlog",
        &[json!("argument")],
    );
    assert_eq!(native["error"]["code"], -32602);
    assert_eq!(native["error"]["data"], "invalid height");
    assert_eq!(native["id"], 42);
}

#[allow(clippy::await_holding_lock)]
#[tokio::test]
async fn mcp_rpc_busy_is_not_an_invalid_argument_or_a_tracker_fallback() {
    let mut rpc = RpcServer::new(test_system(), RpcServerConfig::default());
    for method in [
        "getnep17balances",
        "getcontractstate",
        "getapplicationlog",
        "experimental_agentsimulatetransaction",
    ] {
        rpc.register_method(RpcHandler::new(
            RpcMethodDescriptor::new(method),
            Arc::new(|_, _| Err(RpcError::new(-32000, "busy; retry", None))),
        ));
    }
    let server = Arc::new(RwLock::new(rpc));
    let router = mcp_router(Arc::downgrade(&server));
    for (name, arguments) in [
        (
            "neo_get_account_portfolio",
            json!({"address":"0000000000000000000000000000000000000000"}),
        ),
        ("neo_get_contract_manifest", json!({"contract":"mock"})),
        ("neo_get_application_log", json!({"tx_hash":"mock"})),
    ] {
        let call = |args: Value| {
            request(
                &router,
                "tools/call",
                json!({"name": name,"arguments":args}),
            )
        };
        let busy = call(arguments).await;
        assert_eq!(busy["id"], 17);
        assert_eq!(busy["error"]["code"], -32000, "{busy}");
        assert!(busy.get("result").is_none());
        assert_eq!(call(json!({})).await["error"]["code"], -32602);
    }
    let _write = server.write();
    let busy = simulate(&router, None).await;
    assert_eq!(busy["id"], 17);
    assert_eq!(busy["error"]["code"], -32000, "{busy}");
    assert!(busy.get("result").is_none());
    drop(_write);
    assert_eq!(
        request(
            &router,
            "tools/call",
            json!({"name": "neo_simulate_transaction", "arguments": {}})
        )
        .await["error"]["code"],
        -32602
    );
}

#[derive(Default)]
struct SreBridge {
    active: std::sync::atomic::AtomicUsize,
    peak: std::sync::atomic::AtomicUsize,
    rows: std::sync::atomic::AtomicUsize,
}

impl crate::mcp::McpAiOpsBridge for SreBridge {
    fn constitution(&self) -> Value {
        json!({"available":true})
    }
    fn perceive_node(&self) -> Value {
        json!({"available":false})
    }
    fn self_heal_status(&self) -> Value {
        use std::sync::atomic::Ordering::SeqCst;
        let active = self.active.fetch_add(1, SeqCst) + 1;
        self.peak.fetch_max(active, SeqCst);
        let rows = self.rows.load(SeqCst);
        if rows == 1 {
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        let result = Value::Array(vec![json!({"label":"x".repeat(270)}); rows]);
        self.active.fetch_sub(1, SeqCst);
        result
    }
    fn active_defenses(&self) -> Value {
        unreachable!()
    }
    fn query_episodic_memory(&self, _: &str, _: usize) -> Value {
        unreachable!()
    }
    fn list_learned_skills(&self) -> Value {
        unreachable!()
    }
    fn read_learned_skill(&self, _: &str) -> Option<String> {
        unreachable!()
    }
    fn propose_defense(&self, _: Value) -> Result<Value, String> {
        unreachable!()
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn mcp_sre_tool_and_resource_share_concurrency_and_output_limits() {
    use std::sync::atomic::Ordering::SeqCst;
    let bridge = Arc::new(SreBridge::default());
    let rpc = RpcServer::new(test_system(), RpcServerConfig::default());
    rpc.set_mcp_ai_bridge(Some(bridge.clone()), None);
    let limiter = rpc.heavy_rpc_limiter();
    limiter.set_effective_cap(1);
    let server = Arc::new(RwLock::new(rpc));
    let router = mcp_router(Arc::downgrade(&server));
    let read = || {
        request(
            &router,
            "resources/read",
            json!({"uri":"neo://node/sre/status"}),
        )
    };
    let tool = || {
        request(
            &router,
            "tools/call",
            json!({"name":"neo_ai_self_heal_status"}),
        )
    };
    let held = limiter.try_acquire().unwrap();
    for uri in ["neo://node/constitution", "neo://node/perception/live"] {
        assert!(request(&router, "resources/read", json!({"uri":uri})).await["result"].is_object());
    }
    assert!(request(&router, "tools/list", json!({})).await["result"].is_object());
    let (resource, call) = tokio::join!(read(), tool());
    assert_eq!(bridge.peak.load(SeqCst), 0);
    for reply in [resource, call] {
        assert_eq!(reply["id"], 17);
        assert_eq!(reply["error"]["code"], -32000);
    }
    drop(held);

    bridge.rows.store(1, SeqCst);
    let (one, two, three, four) = tokio::join!(read(), read(), tool(), read());
    assert_eq!(bridge.peak.load(SeqCst), 1);
    let expected = &three["result"]["content"][0]["text"];
    assert!(expected.is_string());
    for resource in [one, two, four] {
        assert_eq!(resource["result"]["contents"][0]["text"], *expected);
    }
    bridge.rows.store(4096, SeqCst);
    for reply in [read().await, tool().await] {
        assert_eq!(reply["id"], 17);
        assert_eq!(reply["error"]["code"], -32000);
        assert!(reply.get("result").is_none());
    }
    bridge.rows.store(0, SeqCst);
    assert_eq!(read().await["result"]["contents"][0]["text"], "[]");
    assert_eq!(tool().await["result"]["content"][0]["text"], "[]");
    assert_eq!(limiter.stats().0, 0);
}

#[tokio::test]
async fn mcp_simulation_fee_is_an_optional_nonnegative_integer_in_rpc_options() {
    let mut rpc = RpcServer::new(
        test_system(),
        RpcServerConfig {
            allow_diagnostic: true,
            ..Default::default()
        },
    );
    rpc.register_handlers(crate::smart_contract::RpcServerSmartContract::register_handlers());
    let server = Arc::new(RwLock::new(rpc));
    let router = mcp_router(Arc::downgrade(&server));

    let base = simulate(&router, None).await;
    assert!(base["result"].is_object(), "{base}");
    assert_ne!(base["result"]["isError"], json!(true), "{base}");
    let text = base["result"]["content"][0]["text"].as_str().unwrap();
    let parsed: Value = serde_json::from_str(text).unwrap();
    let sim = &parsed["simulation"];
    assert_eq!(sim["approved"], json!(true), "{parsed}");
    let ticket_hex = sim["simulationTicket"]["content"].as_str().unwrap();
    let hash = sim["summary"]["scriptHash"]["content"].as_str().unwrap();
    let fee: u64 = sim["summary"]["gasConsumed"]["content"]
        .as_str()
        .unwrap()
        .parse()
        .unwrap();
    // MCP preview must NOT register a usable PolicyVault ticket.
    let vault = server.read().policy_vault();
    vault.register_session(neo_keystore::signing::SessionPolicy {
        session_id: "mcp-s".to_string(),
        expires_at_ms: 100_000,
        max_fee_per_tx_datoshi: fee.saturating_add(100),
        max_spend_per_tx_datoshi: 500,
        max_spend_per_window_datoshi: 1000,
        window_ms: 5_000,
        allowed_contracts: [hash.parse().unwrap()].into_iter().collect(),
        require_simulation_ticket: true,
        approver_pubkey: None,
    });
    let mut ticket = [0u8; 32];
    ticket.copy_from_slice(&neo_cryptography::Hex::decode(ticket_hex).unwrap());
    let decision = vault.evaluate(&neo_keystore::signing::VaultRequest {
        session_id: "mcp-s".to_string(),
        script_hash: hash.parse().unwrap(),
        fee_datoshi: fee,
        spend_datoshi: 0,
        simulation_ticket: Some(ticket),
        signers_digest: None,
        now_ms: 1_000,
        human_approval: None,
    });
    assert!(matches!(
        decision,
        neo_keystore::signing::VaultDecision::Denied { .. }
    ));

    for limit in [0, 500_000, i64::MAX] {
        let resp = simulate(&router, Some(json!(limit))).await;
        assert!(resp["result"].is_object(), "{resp}");
        assert_ne!(resp["result"]["isError"], json!(true), "{resp}");
    }
    for invalid in [
        json!(-1),
        json!(1.5),
        json!("1"),
        json!(u64::MAX),
        json!(null),
        json!(true),
    ] {
        let response = simulate(&router, Some(invalid)).await;
        assert_eq!(response["error"]["code"], -32602, "{response}");
    }
}

#[tokio::test]
async fn mcp_simulate_uses_zero_sender_when_signers_unspecified() {
    let mut rpc = RpcServer::new(
        test_system(),
        RpcServerConfig {
            allow_diagnostic: true,
            ..Default::default()
        },
    );
    rpc.register_handlers(crate::smart_contract::RpcServerSmartContract::register_handlers());
    let server = Arc::new(RwLock::new(rpc));
    let router = mcp_router(Arc::downgrade(&server));

    // Transaction.ToStackItem() fails when Signers is empty; with Value::Null
    // Session supplies a default UInt160::zero() sender at index 3.
    let mut builder = neo_vm::ScriptBuilder::new();
    builder
        .emit_syscall("System.Runtime.GetScriptContainer")
        .unwrap();
    builder.emit_push_int(3);
    builder.emit_opcode(neo_vm::OpCode::PICKITEM);
    builder.emit_push(&[0u8; 20]);
    builder.emit_opcode(neo_vm::OpCode::EQUAL);
    builder.emit_opcode(neo_vm::OpCode::ASSERT);
    let script_b64 = neo_cryptography::Base64::encode(builder.to_array());

    for fee in [None, Some(json!(500_000))] {
        let mut arguments = json!({"script_base64": script_b64});
        if let Some(fee) = fee {
            arguments["max_fee_datoshi"] = fee;
        }
        let resp = request(
            &router,
            "tools/call",
            json!({"name": "neo_simulate_transaction", "arguments": arguments}),
        )
        .await;
        assert!(resp["result"].is_object(), "{resp}");
        assert_ne!(resp["result"]["isError"], json!(true), "{resp}");
        let text = resp["result"]["content"][0]["text"].as_str().unwrap();
        let parsed: Value = serde_json::from_str(text).unwrap();
        let sim = &parsed["simulation"];
        assert_eq!(
            sim["summary"]["state"]["content"],
            json!("HALT"),
            "{parsed}"
        );
        assert_eq!(sim["approved"], json!(true), "{parsed}");
    }
}
