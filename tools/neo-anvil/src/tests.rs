use super::remote::*;
use super::*;
use parking_lot::Mutex;

async fn read_http_req(sock: &mut tokio::net::TcpStream) -> String {
    use tokio::io::AsyncReadExt;
    let mut data = Vec::new();
    let mut buf = [0u8; 4096];
    let mut head_end = None;
    let mut content_len = 0usize;
    loop {
        let n = sock.read(&mut buf).await.expect("read");
        if n == 0 {
            break;
        }
        data.extend_from_slice(&buf[..n]);
        if head_end.is_none()
            && let Some(pos) = data.windows(4).position(|w| w == b"\r\n\r\n")
        {
            let end = pos + 4;
            head_end = Some(end);
            let head = String::from_utf8_lossy(&data[..pos]);
            content_len = head
                .lines()
                .find_map(|line| {
                    let (name, val) = line.split_once(':')?;
                    name.trim()
                        .eq_ignore_ascii_case("content-length")
                        .then(|| val.trim().parse::<usize>().ok())
                        .flatten()
                })
                .unwrap_or(0);
        }
        if let Some(end) = head_end
            && data.len() >= end + content_len
        {
            break;
        }
    }
    String::from_utf8_lossy(&data).into_owned()
}

#[tokio::test]
async fn fork_sandbox_overrides_balance_mines_and_reverts_cleanly() {
    let mut sandbox = ForkSandbox::new_in_memory(ProtocolSettings::testnet()).expect("sandbox");
    let acct = UInt160::from_bytes(&[0x42; 20]).expect("acct");
    assert_eq!(sandbox.gas_balance(&acct), Some(0));
    assert_eq!(sandbox.current_height(), 0);

    let snap = sandbox.snapshot();
    sandbox
        .set_gas_balance(&acct, 123_456_789)
        .expect("set gas");
    sandbox.impersonate_account(acct);
    assert_eq!(sandbox.gas_balance(&acct), Some(123_456_789));
    assert!(sandbox.is_impersonated(&acct));

    let mined = sandbox.mine_empty_block().expect("mine");
    assert_eq!(mined, 1);
    assert_eq!(sandbox.current_height(), 1);

    sandbox.revert(snap).await.expect("revert");
    assert_eq!(sandbox.gas_balance(&acct), Some(0));
    assert!(!sandbox.is_impersonated(&acct));
    assert_eq!(sandbox.current_height(), 0);

    let snap2 = sandbox
        .dispatch_dev_rpc("anvil_snapshot", &[])
        .await
        .expect("snapshot rpc");
    let acct_hex = acct.to_string();
    sandbox
        .dispatch_dev_rpc(
            "anvil_setBalance",
            &[serde_json::json!(acct_hex), serde_json::json!("500000")],
        )
        .await
        .expect("setBalance rpc");
    assert_eq!(
        sandbox
            .dispatch_dev_rpc("anvil_getBalance", &[serde_json::json!(acct_hex)])
            .await
            .expect("getBalance rpc"),
        serde_json::json!("500000")
    );
    assert_eq!(
        sandbox
            .dispatch_dev_rpc("anvil_mine", &[serde_json::json!(2)])
            .await
            .expect("mine rpc"),
        serde_json::json!(2)
    );
    assert_eq!(
        sandbox
            .dispatch_dev_rpc("getblockcount", &[])
            .await
            .expect("getblockcount"),
        serde_json::json!(3)
    );
    assert!(
        sandbox
            .dispatch_dev_rpc("anvil_mine", &[serde_json::json!(1001)])
            .await
            .is_err()
    );
    assert!(
        sandbox
            .dispatch_dev_rpc("unknown_method", &[])
            .await
            .is_err()
    );
    sandbox
        .dispatch_dev_rpc("anvil_revert", &[snap2])
        .await
        .expect("revert rpc");
    assert_eq!(sandbox.current_height(), 0);

    sandbox.system().clone().shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn fork_sandbox_lazily_fetches_and_caches_remote_storage() {
    use tokio::io::AsyncWriteExt;

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind mock upstream");
    let addr = listener.local_addr().expect("local addr");
    let hits = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let methods_seen = Arc::new(Mutex::new(Vec::<String>::new()));
    let hits_srv = Arc::clone(&hits);
    let methods_srv = Arc::clone(&methods_seen);
    let server = tokio::spawn(async move {
        // Serve `getstateroot([1234])` followed by pinned `getstate([roothash, contract, key])`.
        for _ in 0..2 {
            let (mut sock, _) = listener.accept().await.expect("accept");
            let req_text = read_http_req(&mut sock).await;
            let json_body = req_text.split("\r\n\r\n").nth(1).unwrap_or("");
            let parsed: serde_json::Value = serde_json::from_str(json_body).expect("json req");
            let method = parsed["method"].as_str().unwrap_or("").to_string();
            methods_srv.lock().push(method.clone());
            hits_srv.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let body = if method == "getstateroot" {
                assert_eq!(parsed["params"], serde_json::json!([1234]));
                r#"{"jsonrpc":"2.0","id":1,"result":{"roothash":"0xaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"}}"#
            } else {
                assert_eq!(
                    method, "getstate",
                    "pinned fork must call getstate, not unpinned getstorage"
                );
                assert_eq!(
                    parsed["params"][0],
                    serde_json::json!(
                        "0xaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
                    )
                );
                r#"{"jsonrpc":"2.0","id":1,"result":"AQID"}"#
            };
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            sock.write_all(resp.as_bytes()).await.expect("write");
        }
    });

    let mut sandbox = ForkSandbox::new_in_memory(ProtocolSettings::testnet()).expect("sandbox");
    sandbox
        .attach_remote_fork(format!("http://{addr}/"), Some(1234))
        .await
        .expect("attach remote fork");
    let first = sandbox
        .dispatch_dev_rpc(
            "getstorage",
            &[
                serde_json::json!("0xd2a4cff31913016155e38e474a2c06d08be276cf"),
                serde_json::json!("FA=="),
            ],
        )
        .await
        .expect("first fetch");
    assert_eq!(first, serde_json::json!("AQID"));
    server.await.expect("join mock upstream");
    assert_eq!(
        *methods_seen.lock(),
        vec!["getstateroot".to_string(), "getstate".to_string()]
    );

    // Second identical read must serve from local cache without hitting upstream again.
    let second = sandbox
        .dispatch_dev_rpc(
            "getstorage",
            &[
                serde_json::json!("0xd2a4cff31913016155e38e474a2c06d08be276cf"),
                serde_json::json!("FA=="),
            ],
        )
        .await
        .expect("cached fetch");
    assert_eq!(second, serde_json::json!("AQID"));
    assert_eq!(hits.load(std::sync::atomic::Ordering::SeqCst), 2);

    // Verify live `ApplicationEngine` storage read hits `RemoteLazyForkStore`
    // AND `anvil_impersonateAccount` passes `System.Runtime.CheckWitness`.
    let acct = UInt160::from_bytes(&[0x42; 20]).expect("acct");
    sandbox
        .register_remote_contract_id(7, "0x1111111111111111111111111111111111111111".to_string());
    let lazy_listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind lazy mock");
    let lazy_addr = lazy_listener.local_addr().expect("lazy addr");
    let lazy_srv = tokio::spawn(async move {
        for _ in 0..2 {
            let (mut sock, _) = lazy_listener.accept().await.expect("accept");
            let req_text = read_http_req(&mut sock).await;
            let json_body = req_text.split("\r\n\r\n").nth(1).unwrap_or("");
            let parsed: serde_json::Value = serde_json::from_str(json_body).expect("json");
            let body = if parsed["method"] == "getstateroot" {
                r#"{"jsonrpc":"2.0","id":1,"result":{"roothash":"0xbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"}}"#
            } else {
                r#"{"jsonrpc":"2.0","id":1,"result":"BAUG"}"#
            };
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            sock.write_all(resp.as_bytes()).await.expect("write");
        }
    });
    sandbox
        .attach_remote_fork(format!("http://{lazy_addr}/"), Some(99))
        .await
        .expect("re-attach");
    sandbox
        .register_remote_contract_id(7, "0x1111111111111111111111111111111111111111".to_string());
    // Direct store lookup simulates `ApplicationEngine` missing slot read;
    // run via `spawn_blocking` so the single-threaded test runtime keeps serving mock RPCs.
    let store = sandbox.system().store();
    let hydrated = tokio::task::spawn_blocking(move || {
        store
            .try_get(&StorageKey::new(7, vec![0x01]))
            .expect("lazy store hydrate")
    })
    .await
    .expect("spawn_blocking join");
    assert_eq!(hydrated.value_bytes().as_ref(), &[4, 5, 6]);
    lazy_srv.await.expect("join lazy srv");

    // Build script: PUSHDATA1 <20-byte acct>; SYSCALL System.Runtime.CheckWitness; RET
    let mut sb = neo_vm::ScriptBuilder::new();
    sb.emit_push_byte_array(&acct.to_bytes());
    sb.emit_syscall("System.Runtime.CheckWitness")
        .expect("emit CheckWitness syscall");
    sb.emit_opcode(neo_vm::OpCode::RET);
    let script_b64 = neo_cryptography::Base64::encode(sb.to_array());

    let before = sandbox
        .dispatch_dev_rpc("invokescript", &[serde_json::json!(script_b64)])
        .await
        .expect("invoke before impersonate");
    assert_eq!(before["state"], "HALT");
    assert_eq!(before["stack"][0]["value"], false);

    sandbox.impersonate_account(acct);
    let during = sandbox
        .dispatch_dev_rpc("invokescript", &[serde_json::json!(script_b64)])
        .await
        .expect("invoke while impersonating");
    assert_eq!(during["state"], "HALT");
    assert_eq!(during["stack"][0]["value"], true);

    sandbox.stop_impersonating(&acct);
    let after = sandbox
        .dispatch_dev_rpc("invokescript", &[serde_json::json!(script_b64)])
        .await
        .expect("invoke after stop");
    assert_eq!(after["state"], "HALT");
    assert_eq!(after["stack"][0]["value"], false);

    sandbox.system().clone().shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn fork_sandbox_auto_hydrates_remote_contract_and_reads_pinned_slot_in_contract_call() {
    use tokio::io::AsyncWriteExt;

    // Tiny Neo N3 contract exposing `getVal()`: returns Storage.Get(ctx, [0x01]).
    let mut contract_script = neo_vm::ScriptBuilder::new();
    contract_script.emit_push_byte_array(&[0x01]);
    contract_script
        .emit_syscall("System.Storage.GetReadOnlyContext")
        .expect("ctx syscall");
    contract_script
        .emit_syscall("System.Storage.Get")
        .expect("get syscall");
    contract_script.emit_opcode(neo_vm::OpCode::RET);
    let contract_bytes = contract_script.to_array();
    let contract_hash = "0x2222222222222222222222222222222222222222".to_string();
    let contract_hash_parsed: UInt160 = contract_hash.parse().expect("hash");

    let contract_state = neo_execution::contract_state::ContractState::new(
        42,
        contract_hash_parsed,
        neo_execution::contract_state::NefFile::new("neo-rs-test".to_string(), contract_bytes),
        neo_execution::manifest::ContractManifest::from_json_object(
            serde_json::json!({
                "name": "RemoteVault",
                "groups": [],
                "features": {},
                "supportedstandards": [],
                "abi": {
                    "methods": [{
                        "name": "getVal",
                        "parameters": [],
                        "returntype": "ByteArray",
                        "offset": 0,
                        "safe": true
                    }],
                    "events": []
                },
                "permissions": [],
                "trusts": [],
                "extra": null
            })
            .as_object()
            .expect("manifest object"),
        )
        .expect("manifest"),
    );
    let contract_state_bytes = contract_state
        .serialize_binary_stack_value(&neo_vm::ExecutionEngineLimits::default())
        .expect("serialize contract state");
    let contract_state_b64 = neo_cryptography::Base64::encode(&contract_state_bytes);
    let cm_hash =
        neo_execution::native::contract_management::ContractManagement::contract_hash().to_string();
    let cm_key_b64 = neo_cryptography::Base64::encode(
        neo_execution::native::contract_management::ContractManagement::contract_storage_key(
            &contract_hash_parsed,
        ),
    );
    let pinned_root =
        "0xcccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccc".to_string();

    let policy_hash =
        neo_execution::native::NativeContract::hash(&neo_execution::PolicyContract::new())
            .to_string();
    let cm_hits = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let slot_hits = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let cm_hits_srv = Arc::clone(&cm_hits);
    let slot_hits_srv = Arc::clone(&slot_hits);
    let (stop_tx, mut stop_rx) = tokio::sync::oneshot::channel::<()>();

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind contract mock");
    let addr = listener.local_addr().expect("addr");
    let srv = tokio::spawn(async move {
        loop {
            let accepted = tokio::select! {
                res = listener.accept() => res.expect("accept"),
                _ = &mut stop_rx => break,
            };
            let (mut sock, _) = accepted;
            let req_text = read_http_req(&mut sock).await;
            let json_body = req_text.split("\r\n\r\n").nth(1).unwrap_or("");
            let parsed: serde_json::Value = serde_json::from_str(json_body).expect("json");
            let body = match parsed["method"].as_str().unwrap_or("") {
                "getstateroot" => serde_json::json!({
                    "jsonrpc": "2.0",
                    "id": 1,
                    "result": { "roothash": pinned_root }
                })
                .to_string(),
                "getstate" => {
                    let params = parsed["params"].as_array().expect("getstate params");
                    assert_eq!(params[0].as_str(), Some(pinned_root.as_str()));
                    if params[1].as_str() == Some(cm_hash.as_str()) {
                        assert_eq!(params[2].as_str(), Some(cm_key_b64.as_str()));
                        cm_hits_srv.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                        serde_json::json!({
                            "jsonrpc": "2.0",
                            "id": 1,
                            "result": contract_state_b64
                        })
                        .to_string()
                    } else if params[1].as_str() == Some(contract_hash.as_str()) {
                        slot_hits_srv.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                        r#"{"jsonrpc":"2.0","id":1,"result":"SEVMTE8="}"#.to_string()
                    } else if params[1].as_str() == Some(policy_hash.as_str()) {
                        // `ApplicationEngine` checks unset on-chain hardfork heights on `PolicyContract`.
                        r#"{"jsonrpc":"2.0","id":1,"result":null}"#.to_string()
                    } else {
                        panic!("unexpected pinned getstate target: {params:?}");
                    }
                }
                other => panic!(
                    "pinned fork must use getstate (not {other}) for contract & storage hydration"
                ),
            };
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            sock.write_all(resp.as_bytes()).await.expect("write");
        }
    });

    let mut sandbox = ForkSandbox::new_in_memory(ProtocolSettings::testnet()).expect("sandbox");
    sandbox
        .attach_remote_fork(format!("http://{addr}/"), Some(55))
        .await
        .expect("attach");

    // Call remote contract `getVal()` WITHOUT manually registering its id or NEF!
    let mut call_sb = neo_vm::ScriptBuilder::new();
    call_sb.emit_opcode(neo_vm::OpCode::NEWARRAY0);
    call_sb.emit_push_int(i64::from(CallFlags::ALL.bits()));
    call_sb.emit_push_string("getVal");
    call_sb.emit_push_byte_array(&contract_hash_parsed.to_bytes());
    call_sb
        .emit_syscall("System.Contract.Call")
        .expect("call syscall");
    call_sb.emit_opcode(neo_vm::OpCode::RET);
    let call_b64 = neo_cryptography::Base64::encode(call_sb.to_array());

    let res = sandbox
        .dispatch_dev_rpc("invokescript", &[serde_json::json!(call_b64)])
        .await
        .expect("auto-hydrated contract call");
    assert_eq!(res["state"], "HALT", "res={res}");
    assert_eq!(res["stack"][0]["value"], "SEVMTE8=");
    assert_eq!(cm_hits.load(std::sync::atomic::Ordering::SeqCst), 1);
    assert_eq!(slot_hits.load(std::sync::atomic::Ordering::SeqCst), 1);
    let _ = stop_tx.send(());
    srv.await.expect("join mock server");
    sandbox.system().clone().shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn fork_sandbox_hydrates_native_contracts_and_merges_paginated_findstates() {
    use tokio::io::AsyncWriteExt;

    let acct = UInt160::from_bytes(&[0x55; 20]).expect("acct");
    let (gas_key, gas_val) = GasToken::encode_account_entry_i128(&acct, 777_000);
    let gas_hash = neo_execution::native::NativeContract::hash(&GasToken::new()).to_string();
    let gas_key_b64 = neo_cryptography::Base64::encode(&gas_key.to_array()[4..]);
    let gas_val_b64 = neo_cryptography::Base64::encode(gas_val.value_bytes().as_ref());
    let neo_hash =
        neo_execution::native::NativeContract::hash(&neo_execution::NeoToken::new()).to_string();
    let find_contract_id = 88i32;
    let find_contract_hash = "0x4444444444444444444444444444444444444444".to_string();
    let pinned_root =
        "0xdddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddd".to_string();

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind mock");
    let addr = listener.local_addr().expect("addr");
    let find_hits = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let find_hits_srv = Arc::clone(&find_hits);
    let find_hash_srv = find_contract_hash.clone();
    let gas_hash_srv = gas_hash.clone();
    let gas_key_srv = gas_key_b64.clone();
    let gas_val_srv = gas_val_b64.clone();
    let root_srv = pinned_root.clone();
    let srv = tokio::spawn(async move {
        // Expect: 1x getstateroot, 1x getstate (GAS balance), 2x findstates (paginated).
        for _ in 0..4 {
            let (mut sock, _) = listener.accept().await.expect("accept");
            let req_text = read_http_req(&mut sock).await;
            let json_body = req_text.split("\r\n\r\n").nth(1).unwrap_or("");
            let parsed: serde_json::Value = serde_json::from_str(json_body).expect("json");
            let body = match parsed["method"].as_str().unwrap_or("") {
                "getstateroot" => serde_json::json!({
                    "jsonrpc": "2.0",
                    "id": 1,
                    "result": { "roothash": root_srv }
                })
                .to_string(),
                "getstate" => {
                    let params = parsed["params"].as_array().expect("params");
                    assert_eq!(params[0].as_str(), Some(root_srv.as_str()));
                    assert_eq!(params[1].as_str(), Some(gas_hash_srv.as_str()));
                    assert_eq!(params[2].as_str(), Some(gas_key_srv.as_str()));
                    serde_json::json!({
                        "jsonrpc": "2.0",
                        "id": 1,
                        "result": gas_val_srv
                    })
                    .to_string()
                }
                "findstates" => {
                    find_hits_srv.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    let params = parsed["params"].as_array().expect("params");
                    assert_eq!(params[0].as_str(), Some(root_srv.as_str()));
                    assert_eq!(params[1].as_str(), Some(find_hash_srv.as_str()));
                    assert_eq!(
                        params[2].as_str(),
                        Some(neo_cryptography::Base64::encode([0x20u8])).as_deref()
                    );
                    if params.len() == 3 {
                        serde_json::json!({
                            "jsonrpc": "2.0",
                            "id": 1,
                            "result": {
                                "truncated": true,
                                "results": [
                                    {
                                        "key": neo_cryptography::Base64::encode(b"\x20a"),
                                        "value": neo_cryptography::Base64::encode([1u8])
                                    },
                                    {
                                        "key": neo_cryptography::Base64::encode(b"\x20c"),
                                        "value": neo_cryptography::Base64::encode([3u8])
                                    }
                                ]
                            }
                        })
                        .to_string()
                    } else {
                        assert_eq!(params.len(), 4, "paginated findstates must send 4 params");
                        let start = params[3].as_str().expect("cursor string");
                        assert_eq!(start, neo_cryptography::Base64::encode(b"\x20c"));
                        serde_json::json!({
                            "jsonrpc": "2.0",
                            "id": 1,
                            "result": {
                                "truncated": false,
                                "results": [
                                    // Echo inclusive boundary key to verify client-side dedup.
                                    {
                                        "key": neo_cryptography::Base64::encode(b"\x20c"),
                                        "value": neo_cryptography::Base64::encode([3u8])
                                    },
                                    {
                                        "key": neo_cryptography::Base64::encode(b"\x20e"),
                                        "value": neo_cryptography::Base64::encode([5u8])
                                    }
                                ]
                            }
                        })
                        .to_string()
                    }
                }
                other => panic!("unexpected upstream method: {other}"),
            };
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            sock.write_all(resp.as_bytes()).await.expect("write");
        }
    });

    let mut sandbox = ForkSandbox::new_in_memory(ProtocolSettings::testnet()).expect("sandbox");
    sandbox
        .attach_remote_fork(format!("http://{addr}/"), Some(200))
        .await
        .expect("attach");

    // Verify stateful native contract IDs are pre-populated automatically while
    // local-only contracts (`ContractManagement`, `LedgerContract`) stay excluded.
    {
        let remote = sandbox.remote.read().clone().expect("remote");
        assert_eq!(
            remote.contract_hash_for_id(neo_execution::NeoToken::ID),
            Some(neo_hash)
        );
        assert_eq!(remote.contract_hash_for_id(GasToken::ID), Some(gas_hash));
        assert_eq!(remote.contract_hash_for_id(LedgerContract::ID), None);
        assert_eq!(
            remote.contract_hash_for_id(
                neo_execution::native::contract_management::ContractManagement::ID
            ),
            None
        );
    }

    // Reading GAS balance for a non-genesis account hydrates directly via `getstate`.
    let store_for_gas = sandbox.system().store();
    let gas_bal = tokio::task::spawn_blocking(move || {
        let cache = StoreCache::new_from_snapshot(store_for_gas.snapshot());
        GasToken::new().balance_of_i128_snapshot(cache.data_cache(), &acct)
    })
    .await
    .expect("join gas lookup");
    assert_eq!(gas_bal, Some(777_000));

    // Seed local-only key (`b`), local override (`c`), and tombstone (`a`).
    sandbox.register_remote_contract_id(find_contract_id, find_contract_hash);
    sandbox
        .dispatch_dev_rpc(
            "anvil_setStorageAt",
            &[
                serde_json::json!(find_contract_id),
                serde_json::json!(neo_cryptography::Base64::encode(b"\x20b")),
                serde_json::json!(neo_cryptography::Base64::encode([22u8])),
            ],
        )
        .await
        .expect("put b");
    sandbox
        .dispatch_dev_rpc(
            "anvil_setStorageAt",
            &[
                serde_json::json!(find_contract_id),
                serde_json::json!(neo_cryptography::Base64::encode(b"\x20c")),
                serde_json::json!(neo_cryptography::Base64::encode([99u8])),
            ],
        )
        .await
        .expect("override c");
    sandbox
        .dispatch_dev_rpc(
            "anvil_setStorageAt",
            &[
                serde_json::json!(find_contract_id),
                serde_json::json!(neo_cryptography::Base64::encode(b"\x20a")),
                serde_json::Value::Null,
            ],
        )
        .await
        .expect("tombstone a");

    // `RemoteLazyForkStore::find` merges paginated remote + local - tombstones in both directions.
    let store = sandbox.system().store();
    let prefix = StorageKey::new(find_contract_id, vec![0x20]);
    let (fwd, bwd) = tokio::task::spawn_blocking(move || {
        let fwd: Vec<(Vec<u8>, Vec<u8>)> = store
            .find(Some(&prefix), SeekDirection::Forward)
            .map(|(k, v)| (k.to_array()[4..].to_vec(), v.value_bytes().to_vec()))
            .collect();
        let bwd: Vec<(Vec<u8>, Vec<u8>)> = store
            .find(Some(&prefix), SeekDirection::Backward)
            .map(|(k, v)| (k.to_array()[4..].to_vec(), v.value_bytes().to_vec()))
            .collect();
        (fwd, bwd)
    })
    .await
    .expect("join store find");
    let expected_fwd = vec![
        (b"\x20b".to_vec(), vec![22]),
        (b"\x20c".to_vec(), vec![99]),
        (b"\x20e".to_vec(), vec![5]),
    ];
    assert_eq!(fwd, expected_fwd);
    let expected_bwd: Vec<_> = expected_fwd.iter().cloned().rev().collect();
    assert_eq!(bwd, expected_bwd);
    srv.await.expect("join mock");
    assert_eq!(find_hits.load(std::sync::atomic::Ordering::SeqCst), 2);

    // `RemoteLazyForkSnapshot::find` honors uncommitted writes/deletes and hits the pinned find cache.
    let raw_prefix = StorageKey::new(find_contract_id, vec![0x20]).to_array();
    let raw_d = StorageKey::new(find_contract_id, b"\x20d".to_vec()).to_array();
    let raw_e = StorageKey::new(find_contract_id, b"\x20e".to_vec()).to_array();
    let mut snap = sandbox.system().store().snapshot();
    {
        let snap_mut = Arc::get_mut(&mut snap).expect("unique snap");
        snap_mut.put(raw_d, vec![44]).expect("put d");
        snap_mut.delete(raw_e).expect("delete e");
    }
    let snap_fwd: Vec<(Vec<u8>, Vec<u8>)> = snap
        .find(Some(&raw_prefix), SeekDirection::Forward)
        .map(|(k, v)| (k[4..].to_vec(), v))
        .collect();
    let snap_bwd: Vec<(Vec<u8>, Vec<u8>)> = snap
        .find(Some(&raw_prefix), SeekDirection::Backward)
        .map(|(k, v)| (k[4..].to_vec(), v))
        .collect();
    let expected_snap_fwd = vec![
        (b"\x20b".to_vec(), vec![22]),
        (b"\x20c".to_vec(), vec![99]),
        (b"\x20d".to_vec(), vec![44]),
    ];
    assert_eq!(snap_fwd, expected_snap_fwd);
    assert_eq!(
        snap_bwd,
        expected_snap_fwd.iter().cloned().rev().collect::<Vec<_>>()
    );
    assert_eq!(find_hits.load(std::sync::atomic::Ordering::SeqCst), 2);

    sandbox.system().clone().shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn fork_sandbox_supports_increase_time_and_storage_overrides_with_revert() {
    let mut sandbox = ForkSandbox::new_in_memory(ProtocolSettings::testnet()).expect("sandbox");
    let snap = sandbox.snapshot();

    sandbox
        .dispatch_dev_rpc(
            "anvil_setNextBlockTimestamp",
            &[serde_json::json!(1_700_000_000_000u64)],
        )
        .await
        .expect("set ts");
    let bumped = sandbox
        .dispatch_dev_rpc("anvil_increaseTime", &[serde_json::json!(60_000u64)])
        .await
        .expect("increaseTime");
    assert_eq!(bumped, serde_json::json!(1_700_000_060_000u64));
    assert_eq!(
        sandbox
            .dispatch_dev_rpc("anvil_getBlockTimestamp", &[])
            .await
            .expect("getBlockTimestamp"),
        serde_json::json!(1_700_000_060_000u64)
    );
    assert_eq!(
        sandbox
            .dispatch_dev_rpc("anvil_getBlockNumber", &[])
            .await
            .expect("getBlockNumber"),
        serde_json::json!(0)
    );
    let evm_snap = sandbox
        .dispatch_dev_rpc("evm_snapshot", &[])
        .await
        .expect("evm_snapshot");
    assert_eq!(
        sandbox
            .dispatch_dev_rpc("anvil_mine", &[serde_json::json!(1)])
            .await
            .expect("mine"),
        serde_json::json!(1)
    );
    assert_eq!(
        sandbox
            .dispatch_dev_rpc("evm_revert", &[evm_snap])
            .await
            .expect("evm_revert"),
        serde_json::json!(true)
    );
    assert_eq!(
        sandbox
            .dispatch_dev_rpc("anvil_getBlockNumber", &[])
            .await
            .expect("reverted height"),
        serde_json::json!(0)
    );

    // Write, read, overwrite, delete storage slot.
    sandbox
        .dispatch_dev_rpc(
            "anvil_setStorageAt",
            &[
                serde_json::json!(42),
                serde_json::json!("AQ=="),
                serde_json::json!("AAECAw=="),
            ],
        )
        .await
        .expect("set storage");
    let read1 = sandbox
        .dispatch_dev_rpc(
            "anvil_getStorageAt",
            &[serde_json::json!(42), serde_json::json!("AQ==")],
        )
        .await
        .expect("get storage");
    assert_eq!(read1, serde_json::json!("AAECAw=="));

    sandbox
        .dispatch_dev_rpc(
            "anvil_setStorageAt",
            &[
                serde_json::json!(42),
                serde_json::json!("AQ=="),
                serde_json::Value::Null,
            ],
        )
        .await
        .expect("delete storage");
    let read2 = sandbox
        .dispatch_dev_rpc(
            "anvil_getStorageAt",
            &[serde_json::json!(42), serde_json::json!("AQ==")],
        )
        .await
        .expect("get deleted storage");
    assert_eq!(read2, serde_json::Value::Null);

    sandbox
        .dispatch_dev_rpc(
            "anvil_setStorageAt",
            &[
                serde_json::json!(42),
                serde_json::json!("Ag=="),
                serde_json::json!("AQ=="),
            ],
        )
        .await
        .expect("set slot 2");
    sandbox.revert(snap).await.expect("revert");
    let after_revert = sandbox
        .dispatch_dev_rpc(
            "anvil_getStorageAt",
            &[serde_json::json!(42), serde_json::json!("Ag==")],
        )
        .await
        .expect("get after revert");
    assert_eq!(after_revert, serde_json::Value::Null);

    sandbox.system().clone().shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn fork_sandbox_respects_tombstones_getstorage_overrides_and_runtime_time() {
    use tokio::io::AsyncWriteExt;

    let mut sandbox = ForkSandbox::new_in_memory(ProtocolSettings::testnet()).expect("sandbox");
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind mock");
    let addr = listener.local_addr().expect("addr");
    let remote_hits = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let hits_srv = Arc::clone(&remote_hits);
    let srv = tokio::spawn(async move {
        // Serve exactly one `getstorage` read before local deletion tombstones the key.
        let (mut sock, _) = listener.accept().await.expect("accept");
        let _ = read_http_req(&mut sock).await;
        hits_srv.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let body = r#"{"jsonrpc":"2.0","id":1,"result":"BAUG"}"#;
        let resp = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        sock.write_all(resp.as_bytes()).await.expect("write");
    });

    sandbox
        .attach_remote_fork(format!("http://{addr}/"), None)
        .await
        .expect("attach");
    sandbox
        .register_remote_contract_id(77, "0x3333333333333333333333333333333333333333".to_string());
    let store_before = sandbox.system().store();
    let initial = tokio::task::spawn_blocking(move || {
        store_before
            .try_get(&StorageKey::new(77, vec![0x01]))
            .expect("remote fetch")
    })
    .await
    .expect("join");
    assert_eq!(initial.value_bytes().as_ref(), &[4, 5, 6]);
    srv.await.expect("join srv");
    assert_eq!(remote_hits.load(std::sync::atomic::Ordering::SeqCst), 1);

    // Snapshot while key exists, then delete it via `anvil_setStorageAt(..., null)`.
    let snap = sandbox.snapshot();
    sandbox
        .dispatch_dev_rpc(
            "anvil_setStorageAt",
            &[
                serde_json::json!(77),
                serde_json::json!("AQ=="),
                serde_json::Value::Null,
            ],
        )
        .await
        .expect("tombstone delete");

    // Tombstone prevents zombie resurrection from remote upstream on both store and `getstorage`.
    assert!(
        sandbox
            .system()
            .store()
            .try_get(&StorageKey::new(77, vec![0x01]))
            .is_none()
    );
    let gs_deleted = sandbox
        .dispatch_dev_rpc(
            "getstorage",
            &[serde_json::json!("77"), serde_json::json!("AQ==")],
        )
        .await;
    assert!(gs_deleted.is_err());
    assert_eq!(remote_hits.load(std::sync::atomic::Ordering::SeqCst), 1);

    // Local override is returned by `getstorage` without hitting upstream.
    sandbox
        .dispatch_dev_rpc(
            "anvil_setStorageAt",
            &[
                serde_json::json!(77),
                serde_json::json!("AQ=="),
                serde_json::json!("CQ=="),
            ],
        )
        .await
        .expect("override write");
    assert_eq!(
        sandbox
            .dispatch_dev_rpc(
                "getstorage",
                &[serde_json::json!("77"), serde_json::json!("AQ==")],
            )
            .await
            .expect("override read"),
        serde_json::json!("CQ==")
    );

    // Reverting restores the pre-deletion value cleanly.
    sandbox.revert(snap).await.expect("revert");
    assert_eq!(
        sandbox
            .get_storage_at(77, vec![0x01])
            .expect("restored value"),
        vec![4, 5, 6]
    );

    // `System.Runtime.GetTime` reflects `anvil_setNextBlockTimestamp` / `anvil_increaseTime`.
    let mut time_sb = neo_vm::ScriptBuilder::new();
    time_sb
        .emit_syscall("System.Runtime.GetTime")
        .expect("GetTime syscall");
    time_sb.emit_opcode(neo_vm::OpCode::RET);
    let time_b64 = neo_cryptography::Base64::encode(time_sb.to_array());

    sandbox
        .dispatch_dev_rpc(
            "anvil_setNextBlockTimestamp",
            &[serde_json::json!(1_700_000_000_000u64)],
        )
        .await
        .expect("set ts");
    let res_ts = sandbox
        .dispatch_dev_rpc("invokescript", &[serde_json::json!(time_b64)])
        .await
        .expect("invoke GetTime");
    assert_eq!(res_ts["state"], "HALT", "res={res_ts}");
    assert_eq!(res_ts["stack"][0]["value"], "1700000000000");

    sandbox
        .dispatch_dev_rpc("anvil_increaseTime", &[serde_json::json!(45_000u64)])
        .await
        .expect("increaseTime");
    let res_ts2 = sandbox
        .dispatch_dev_rpc("invokescript", &[serde_json::json!(time_b64)])
        .await
        .expect("invoke GetTime 2");
    assert_eq!(res_ts2["stack"][0]["value"], "1700000045000");

    // `fork_registerContractId` rejects empty / oversized hash identifiers.
    assert!(
        sandbox
            .dispatch_dev_rpc(
                "fork_registerContractId",
                &[serde_json::json!(1), serde_json::json!("")],
            )
            .await
            .is_err()
    );

    sandbox.system().clone().shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn fork_sandbox_rejects_oversized_storage_inputs_and_bad_upstream_responses() {
    use tokio::io::AsyncWriteExt;

    let mut sandbox = ForkSandbox::new_in_memory(ProtocolSettings::testnet()).expect("sandbox");
    let huge_key = "A".repeat(MAX_SANDBOX_KEY_B64_LEN + 4);
    assert!(
        sandbox
            .dispatch_dev_rpc(
                "anvil_setStorageAt",
                &[serde_json::json!(1), serde_json::json!(huge_key)],
            )
            .await
            .is_err()
    );
    assert!(
        sandbox
            .dispatch_dev_rpc(
                "anvil_getStorageAt",
                &[serde_json::json!(1), serde_json::json!(huge_key)],
            )
            .await
            .is_err()
    );
    let huge_val = "A".repeat(MAX_SANDBOX_VALUE_B64_LEN + 4);
    assert!(
        sandbox
            .dispatch_dev_rpc(
                "anvil_setStorageAt",
                &[
                    serde_json::json!(1),
                    serde_json::json!("AQ=="),
                    serde_json::json!(huge_val),
                ],
            )
            .await
            .is_err()
    );

    // Non-2xx upstream response must fail instead of caching a bogus None.
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind mock 502 upstream");
    let addr = listener.local_addr().expect("local addr");
    let server_502 = tokio::spawn(async move {
        let (mut sock, _) = listener.accept().await.expect("accept");
        let _ = read_http_req(&mut sock).await;
        let resp = "HTTP/1.1 502 Bad Gateway\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
        sock.write_all(resp.as_bytes()).await.expect("write");
    });
    sandbox
        .attach_remote_fork(format!("http://{addr}/"), None)
        .await
        .expect("attach 502 upstream");
    let err = sandbox
        .dispatch_dev_rpc(
            "getstorage",
            &[
                serde_json::json!("0xd2a4cff31913016155e38e474a2c06d08be276cf"),
                serde_json::json!("FA=="),
            ],
        )
        .await
        .expect_err("502 must error");
    assert!(err.1.contains("502"), "unexpected error: {}", err.1);
    assert!(
        sandbox
            .remote
            .read()
            .as_ref()
            .unwrap()
            .state
            .lock()
            .storage_cache
            .is_empty()
    );
    server_502.await.expect("join 502 server");

    // Oversized upstream response body must fail before JSON parsing.
    let listener_big = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind mock oversized upstream");
    let addr_big = listener_big.local_addr().expect("local addr");
    let server_big = tokio::spawn(async move {
        let (mut sock, _) = listener_big.accept().await.expect("accept");
        let _ = read_http_req(&mut sock).await;
        let header = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            MAX_FORK_RPC_RESPONSE_BYTES + 64
        );
        let _ = sock.write_all(header.as_bytes()).await;
        let chunk = vec![b'a'; 64 * 1024];
        let mut remaining = MAX_FORK_RPC_RESPONSE_BYTES + 64;
        while remaining > 0 {
            let n = remaining.min(chunk.len());
            if sock.write_all(&chunk[..n]).await.is_err() {
                break;
            }
            remaining -= n;
        }
    });
    sandbox
        .attach_remote_fork(format!("http://{addr_big}/"), None)
        .await
        .expect("attach big upstream");
    let err_big = sandbox
        .dispatch_dev_rpc(
            "getstorage",
            &[
                serde_json::json!("0xd2a4cff31913016155e38e474a2c06d08be276cf"),
                serde_json::json!("FQ=="),
            ],
        )
        .await
        .expect_err("oversized body must error");
    assert!(
        err_big.1.contains("exceeds"),
        "unexpected error: {}",
        err_big.1
    );
    server_big.await.expect("join big server");

    // Verify FIFO cache bound.
    let remote = sandbox.remote.read().clone().unwrap();
    {
        let mut state = remote.state.lock();
        for i in 0..(MAX_FORK_STORAGE_CACHE_ENTRIES + 5) {
            state.insert_cached(("c".to_string(), i.to_string()), None);
        }
        assert_eq!(state.storage_cache.len(), MAX_FORK_STORAGE_CACHE_ENTRIES);
        assert!(
            !state
                .storage_cache
                .contains_key(&("c".to_string(), "0".to_string()))
        );
    }

    sandbox.system().clone().shutdown().await.expect("shutdown");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn call_blocking_uses_block_in_place_on_multithread_tokio() {
    use tokio::io::AsyncWriteExt;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind mock upstream");
    let addr = listener.local_addr().expect("local addr");
    let server = tokio::spawn(async move {
        let (mut sock, _) = listener.accept().await.expect("accept");
        let _ = read_http_req(&mut sock).await;
        let body = r#"{"jsonrpc":"2.0","id":1,"result":"ok"}"#;
        let resp = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            body.len(),
            body
        );
        sock.write_all(resp.as_bytes()).await.expect("write");
    });

    let remote = RemoteForkSource::new(format!("http://{addr}/"), None).expect("remote");
    let res = remote
        .call_blocking("getblockcount", serde_json::json!([]))
        .expect("call_blocking succeeds on multithread tokio worker");
    assert_eq!(res["result"], "ok");
    server.await.expect("join server");
}

#[tokio::test]
async fn attach_clears_genesis_native_and_rejects_bad_contract_state() {
    use neo_primitives::codec::Serializable;
    use tokio::io::AsyncWriteExt;

    let mut sandbox = ForkSandbox::new_in_memory(ProtocolSettings::testnet()).expect("sandbox");
    let gas_id = GasToken::ID;
    let has_genesis_gas = sandbox
        .local
        .snapshot()
        .find(None, SeekDirection::Forward)
        .any(|(k, _)| k.len() >= 4 && i32::from_le_bytes(k[..4].try_into().unwrap()) == gas_id);
    assert!(has_genesis_gas, "expected genesis GasToken state");

    let requested = UInt160::from_bytes(&[0x11; 20]).expect("requested");
    let wrong = UInt160::from_bytes(&[0x22; 20]).expect("wrong");
    let nef = neo_execution::contract_state::NefFile::new("bad".to_string(), vec![0x40]);
    let manifest = neo_execution::manifest::ContractManifest::new("Bad".to_string());
    let wrong_hash_state =
        neo_execution::contract_state::ContractState::new(7, wrong, nef.clone(), manifest.clone());
    let neg_id_state =
        neo_execution::contract_state::ContractState::new(-7, requested, nef, manifest);

    let to_json = |cs: &neo_execution::contract_state::ContractState| {
        serde_json::json!({
            "jsonrpc": "2.0",
            "id": 1,
            "result": {
                "id": cs.id,
                "updatecounter": cs.update_counter,
                "hash": cs.hash.to_string(),
                "nef": {
                    "magic": 0x3346_454Eu32,
                    "compiler": cs.nef.compiler,
                    "source": cs.nef.source,
                    "tokens": [],
                    "script": neo_cryptography::Base64::encode(&cs.nef.script),
                    "checksum": cs.nef.checksum,
                },
                "manifest": serde_json::to_value(&cs.manifest).expect("manifest json"),
            }
        })
        .to_string()
    };
    let to_b64 = |cs: &neo_execution::contract_state::ContractState| {
        let mut w = neo_primitives::codec::BinaryWriter::new();
        cs.serialize(&mut w).expect("serialize");
        neo_cryptography::Base64::encode(w.into_bytes())
    };
    let unpinned_responses = vec![to_json(&wrong_hash_state), to_json(&neg_id_state)];
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind");
    let addr = listener.local_addr().expect("addr");
    let srv = tokio::spawn(async move {
        for body in unpinned_responses {
            let (mut sock, _) = listener.accept().await.expect("accept");
            let _ = read_http_req(&mut sock).await;
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            sock.write_all(resp.as_bytes()).await.expect("write");
        }
    });

    sandbox
        .attach_remote_fork(format!("http://{addr}/"), None)
        .await
        .expect("attach");
    let still_has_gas = sandbox
        .local
        .snapshot()
        .find(None, SeekDirection::Forward)
        .any(|(k, _)| k.len() >= 4 && i32::from_le_bytes(k[..4].try_into().unwrap()) == gas_id);
    assert!(
        !still_has_gas,
        "genesis GasToken keys must be cleared on fork attach"
    );
    assert!(
        sandbox
            .tombstones
            .read()
            .iter()
            .all(|k| k.len() < 4 || i32::from_le_bytes(k[..4].try_into().unwrap()) != gas_id),
        "cleared native keys must not be tombstoned"
    );

    let remote = sandbox.remote.read().clone().expect("remote");
    let req_hex = requested.to_string();
    let r1 = Arc::clone(&remote);
    let h1 = req_hex.clone();
    assert!(
        tokio::task::spawn_blocking(move || r1.fetch_contract_state_sync(&h1))
            .await
            .expect("join1")
            .is_err()
    );
    let r2 = Arc::clone(&remote);
    let h2 = req_hex.clone();
    assert!(
        tokio::task::spawn_blocking(move || r2.fetch_contract_state_sync(&h2))
            .await
            .expect("join2")
            .is_err()
    );
    srv.await.expect("join unpinned");

    let pinned_root =
        "0xeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee".to_string();
    let pinned_body = serde_json::json!({
        "jsonrpc": "2.0",
        "id": 1,
        "result": to_b64(&neg_id_state),
    })
    .to_string();
    let listener2 = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind pinned");
    let addr2 = listener2.local_addr().expect("addr2");
    let srv2 = tokio::spawn(async move {
        for i in 0..2 {
            let (mut sock, _) = listener2.accept().await.expect("accept2");
            let _ = read_http_req(&mut sock).await;
            let body = if i == 0 {
                serde_json::json!({
                    "jsonrpc": "2.0",
                    "id": 1,
                    "result": { "roothash": pinned_root }
                })
                .to_string()
            } else {
                pinned_body.clone()
            };
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            sock.write_all(resp.as_bytes()).await.expect("write2");
        }
    });
    let remote2 = RemoteForkSource::new(format!("http://{addr2}/"), Some(10)).expect("remote2");
    let h3 = req_hex;
    assert!(
        tokio::task::spawn_blocking(move || remote2.fetch_contract_state_sync(&h3))
            .await
            .expect("join3")
            .is_err()
    );
    srv2.await.expect("join pinned");
    sandbox.system().clone().shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn getstorage_resolves_numeric_name_and_base58_contract_refs() {
    use neo_wallets::helper::Helper as WalletHelper;
    use tokio::io::AsyncWriteExt;

    let gas = GasToken::new();
    let gas_id = neo_execution::native::NativeContract::id(&gas);
    let gas_hash = neo_execution::native::NativeContract::hash(&gas);
    let gas_hash_str = gas_hash.to_string();
    let gas_addr = WalletHelper::to_address(&gas_hash, ProtocolSettings::default().address_version);
    let key_b64_1 = neo_cryptography::Base64::encode([0x14u8, 0x01]);
    let key_b64_2 = neo_cryptography::Base64::encode([0x14u8, 0x02]);
    let key_b64_3 = neo_cryptography::Base64::encode([0x14u8, 0x03]);
    let val_b64 = neo_cryptography::Base64::encode([0x42u8]);
    let pinned_root =
        "0xcccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccc".to_string();

    // Pinned fork: "-6", integer -6, and N3 Base58 address must send canonical GasToken hash to `getstate`.
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind pinned");
    let addr = listener.local_addr().expect("addr");
    let expected_hash = gas_hash_str.clone();
    let expected_key_1 = key_b64_1.clone();
    let expected_key_2 = key_b64_2.clone();
    let expected_key_3 = key_b64_3.clone();
    let root_srv = pinned_root.clone();
    let val_srv = val_b64.clone();
    let srv = tokio::spawn(async move {
        let mut getstate_calls = 0usize;
        for _ in 0..4 {
            let (mut sock, _) = listener.accept().await.expect("accept");
            let req = read_http_req(&mut sock).await;
            let body_str = req.split("\r\n\r\n").nth(1).unwrap_or("");
            let parsed: serde_json::Value = serde_json::from_str(body_str).expect("json");
            let body = match parsed["method"].as_str().unwrap_or("") {
                "getstateroot" => serde_json::json!({
                    "jsonrpc": "2.0",
                    "id": 1,
                    "result": { "roothash": root_srv }
                })
                .to_string(),
                "getstate" => {
                    getstate_calls += 1;
                    let expected_key = match getstate_calls {
                        1 => &expected_key_1,
                        2 => &expected_key_2,
                        _ => &expected_key_3,
                    };
                    let params = parsed["params"].as_array().expect("params");
                    assert_eq!(params[0].as_str(), Some(root_srv.as_str()));
                    assert_eq!(params[1].as_str(), Some(expected_hash.as_str()));
                    assert_eq!(params[2].as_str(), Some(expected_key.as_str()));
                    serde_json::json!({
                        "jsonrpc": "2.0",
                        "id": 1,
                        "result": val_srv
                    })
                    .to_string()
                }
                other => panic!("unexpected rpc method {other}"),
            };
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            sock.write_all(resp.as_bytes()).await.expect("write");
        }
        assert_eq!(getstate_calls, 3);
    });

    let mut pinned = ForkSandbox::new_in_memory(ProtocolSettings::default()).expect("sandbox");
    pinned
        .attach_remote_fork(format!("http://{addr}/"), Some(5))
        .await
        .expect("attach");
    let r_id = pinned
        .dispatch_dev_rpc(
            "getstorage",
            &[
                serde_json::json!(gas_id.to_string()),
                serde_json::json!(key_b64_1),
            ],
        )
        .await
        .expect("pinned numeric id");
    assert_eq!(r_id, serde_json::json!(val_b64));
    let r_addr = pinned
        .dispatch_dev_rpc(
            "getstorage",
            &[serde_json::json!(gas_addr), serde_json::json!(key_b64_2)],
        )
        .await
        .expect("pinned base58");
    assert_eq!(r_addr, serde_json::json!(val_b64));
    let r_int = pinned
        .dispatch_dev_rpc(
            "getstorage",
            &[serde_json::json!(gas_id), serde_json::json!(key_b64_3)],
        )
        .await
        .expect("pinned integer id");
    assert_eq!(r_int, serde_json::json!(val_b64));
    let err = pinned
        .dispatch_dev_rpc(
            "getstorage",
            &[serde_json::json!("9999"), serde_json::json!(key_b64_1)],
        )
        .await
        .expect_err("unknown numeric id on pinned fork must fail");
    assert_eq!(err.0, -100);
    assert!(err.1.contains("unknown contract"), "err={err:?}");
    srv.await.expect("join pinned");
    pinned
        .system()
        .clone()
        .shutdown()
        .await
        .expect("shutdown pinned");

    // Unpinned fork: "GasToken" must honor local overrides and tombstones before upstream RPC.
    let mut unpinned = ForkSandbox::new_in_memory(ProtocolSettings::default()).expect("sandbox");
    unpinned
        .attach_remote_fork("http://127.0.0.1:9/".to_string(), None)
        .await
        .expect("attach");
    let override_val = neo_cryptography::Base64::encode([0x99u8]);
    unpinned
        .dispatch_dev_rpc(
            "anvil_setStorageAt",
            &[
                serde_json::json!(gas_id),
                serde_json::json!(key_b64_1),
                serde_json::json!(override_val),
            ],
        )
        .await
        .expect("set override");
    let got = unpinned
        .dispatch_dev_rpc(
            "getstorage",
            &[serde_json::json!("GasToken"), serde_json::json!(key_b64_1)],
        )
        .await
        .expect("name resolves local override");
    assert_eq!(got, serde_json::json!(override_val));
    let got_int = unpinned
        .dispatch_dev_rpc(
            "getstorage",
            &[serde_json::json!(gas_id), serde_json::json!(key_b64_1)],
        )
        .await
        .expect("integer id resolves local override");
    assert_eq!(got_int, serde_json::json!(override_val));
    unpinned
        .dispatch_dev_rpc(
            "anvil_setStorageAt",
            &[
                serde_json::json!(gas_id),
                serde_json::json!(key_b64_1),
                serde_json::Value::Null,
            ],
        )
        .await
        .expect("delete override");
    let err = unpinned
        .dispatch_dev_rpc(
            "getstorage",
            &[serde_json::json!("GasToken"), serde_json::json!(key_b64_1)],
        )
        .await
        .expect_err("name resolves local tombstone");
    assert_eq!(err.0, -100);
    assert!(err.1.contains("unknown storage item"), "err={err:?}");
    unpinned
        .system()
        .clone()
        .shutdown()
        .await
        .expect("shutdown unpinned");
}

#[tokio::test]
async fn pinned_attach_failure_preserves_native_storage() {
    use tokio::io::AsyncWriteExt;

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind");
    let addr = listener.local_addr().expect("addr");
    let srv = tokio::spawn(async move {
        let (mut sock, _) = listener.accept().await.expect("accept");
        let _ = read_http_req(&mut sock).await;
        let body =
            r#"{"jsonrpc":"2.0","id":1,"error":{"code":-32601,"message":"method not found"}}"#;
        let resp = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        sock.write_all(resp.as_bytes()).await.expect("write");
    });

    let mut sandbox = ForkSandbox::new_in_memory(ProtocolSettings::default()).expect("sandbox");
    let err = sandbox
        .attach_remote_fork(format!("http://{addr}/"), Some(5))
        .await
        .expect_err("missing getstateroot must fail attach");
    assert!(err.to_string().contains("getstateroot") || err.to_string().contains("method"));
    assert!(sandbox.remote.read().is_none());
    srv.await.expect("join srv");
    sandbox.system().clone().shutdown().await.expect("shutdown");
}

#[test]
fn parse_storage_rpc_result_classifies_errors() {
    assert_eq!(
        remote::parse_storage_rpc_result(&serde_json::json!({"error": null, "result": "AQ=="}))
            .unwrap(),
        Some("AQ==".to_string())
    );
    assert_eq!(
        remote::parse_storage_rpc_result(&serde_json::json!({"error": {"code": -104}})).unwrap(),
        None
    );
    assert_eq!(
        remote::parse_storage_rpc_result(&serde_json::json!({"error": {"code": -102}})).unwrap(),
        None
    );
    assert!(
        remote::parse_storage_rpc_result(&serde_json::json!({"error": {"code": -103}})).is_err()
    );
    assert_eq!(
        remote::parse_storage_rpc_result(&serde_json::json!({"result": null})).unwrap(),
        None
    );
    assert!(remote::parse_storage_rpc_result(&serde_json::json!({"result": 123})).is_err());
    assert!(remote::parse_storage_rpc_result(&serde_json::json!({})).is_err());
    assert_eq!(
        remote::parse_storage_rpc_result(
            &serde_json::json!({"error": {"code": -32602, "message": "Unknown storage key"}})
        )
        .unwrap(),
        None
    );
    assert!(
        remote::parse_storage_rpc_result(
            &serde_json::json!({"error": {"code": -32603, "message": "internal error"}})
        )
        .is_err()
    );
    assert!(
        remote::parse_storage_rpc_result(
            &serde_json::json!({"error": {"code": -32601, "message": "method not found"}})
        )
        .is_err()
    );
}
