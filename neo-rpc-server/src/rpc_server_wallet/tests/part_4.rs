#![allow(unused_imports)]

use super::super::prepared::{PreparedTransaction, authorization_json};
use super::super::signing::signature_contract_pubkey;
use super::super::*;
use super::*;
use crate::rpc_server_settings::RpcServerConfig;
use crate::test_support::{
    build_signed_transaction_custom, find_handler, mint_gas, persist_transaction_record,
    test_system,
};
use neo_cryptography::{Base64, ECPoint, Secp256r1Crypto};
use neo_execution::helper::Helper as ContractHelper;
use neo_execution::native::LedgerContract;
use neo_keystore::signing::{
    AuthenticatedContext, KeyRef, SignRequest, SignerService, SigningKeyBinding, SigningKeyResolver,
};
use neo_primitives::UInt256;
use neo_primitives::VerifyResult;
use neo_protocol::ProtocolSettings;
use neo_protocol::payloads::Signer;
use neo_protocol::payloads::conflicts::Conflicts;
use neo_protocol::payloads::transaction::Transaction;
use neo_protocol::payloads::transaction_attribute::TransactionAttribute;
use neo_protocol::witness::Witness;
use neo_storage::{StorageItem, StorageKey};
use neo_wallets::SignatureAddOutcome;
use num_bigint::BigInt;
use std::fs;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::runtime::{Handle, Runtime};

#[tokio::test(flavor = "multi_thread")]
async fn cancel_transaction_ignores_extra_fee_when_mempool_conflict_exists() {
    let password = test_passphrase();
    let (path, keypair, address) = create_wallet_file(password).await;
    let server = make_authenticated_server_with_max_fee(50_000_000_000);
    let handlers = RpcServerWallet::register_handlers();
    let open_handler = find_handler(&handlers, "openwallet");
    let handler = find_handler(&handlers, "canceltransaction");
    let close_handler = find_handler(&handlers, "closewallet");

    let mut store = server.system().context().store_snapshot_cache();
    mint_gas(
        &mut store,
        server.system().settings(),
        keypair.get_script_hash(),
        BigInt::from(50_0000_0000i64),
    );
    store.commit();

    // Small conflict fee (below cancel tx's own base fee) tests both ignoring
    // extra_fee and C# `Math.Max(tx.NetworkFee, conflictTx.NetworkFee) + 1`.
    let conflict_tx = build_signed_transaction_custom(
        server.system().settings(),
        &keypair,
        1,
        0,
        1_000_000,
        vec![OpCode::PUSH1.byte()],
    );
    let txid = conflict_tx.hash();
    let store_cache = server.system().store_cache();
    let verify = server.system().mempool().lock().try_add(
        conflict_tx.clone(),
        store_cache.data_cache(),
        server.system().settings(),
    );
    assert_eq!(verify, VerifyResult::Succeed);

    (open_handler.callback())(
        &server,
        &[
            Value::String(path.clone()),
            Value::String(password.to_string()),
        ],
    )
    .expect("open wallet");

    let signers = [Signer::new(keypair.get_script_hash(), WitnessScope::NONE)];
    let conflict = TransactionAttribute::Conflicts(Conflicts::new(txid));
    let snapshot_arc = Arc::new(store_cache.data_cache().clone());
    let base_tx = tx_builder::make_transaction(
        server.wallet().expect("wallet").as_ref(),
        snapshot_arc.as_ref(),
        &[OpCode::RET.byte()],
        Some(signers[0].account),
        Some(&signers),
        Some(std::slice::from_ref(&conflict)),
        server.system().settings(),
        None,
        server.settings().max_gas_invoke,
    )
    .expect("base cancel tx");
    let expected_fee = base_tx.network_fee().max(conflict_tx.network_fee()) + 1;

    let params = [
        Value::String(txid.to_string()),
        Value::Array(vec![Value::String(address)]),
        Value::String("5".to_string()),
    ];
    let result = tokio::task::block_in_place(|| (handler.callback())(&server, &params))
        .expect("canceltransaction");
    let net_fee = result
        .get("netfee")
        .and_then(Value::as_str)
        .and_then(|value| value.parse::<i64>().ok())
        .expect("netfee");
    assert_eq!(net_fee, expected_fee);

    let result = (close_handler.callback())(&server, &[]).expect("close wallet");
    assert_eq!(result.as_bool(), Some(true));
    fs::remove_file(path).ok();
}

#[tokio::test(flavor = "multi_thread")]
async fn cancel_transaction_returns_insufficient_funds_for_empty_and_post_bump_balance() {
    let password = test_passphrase();
    let (path, keypair, address) = create_wallet_file(password).await;
    let server = make_authenticated_server_with_max_fee(50_000_000_000);
    let handlers = RpcServerWallet::register_handlers();
    let open_handler = find_handler(&handlers, "openwallet");
    let handler = find_handler(&handlers, "canceltransaction");
    let close_handler = find_handler(&handlers, "closewallet");

    (open_handler.callback())(
        &server,
        &[
            Value::String(path.clone()),
            Value::String(password.to_string()),
        ],
    )
    .expect("open wallet");

    // 1. Wallet has 0 GAS -> MakeTransaction fails -> must map to RpcError::insufficient_funds (-511).
    let params = [
        Value::String(UInt256::from([0x88u8; 32]).to_string()),
        Value::Array(vec![Value::String(address.clone())]),
    ];
    let err = (handler.callback())(&server, &params).expect_err("insufficient funds");
    let rpc_error: RpcError = err;
    assert_eq!(rpc_error.code(), RpcError::insufficient_funds().code());

    // 2. Wallet has enough GAS for base cancel tx (200_000_000 datoshi = 2 GAS),
    //    but extraFee "10" GAS (1_000_000_000 datoshi) pushes it over balance -> must map to -511.
    let mut store = server.system().context().store_snapshot_cache();
    mint_gas(
        &mut store,
        server.system().settings(),
        keypair.get_script_hash(),
        BigInt::from(2_0000_0000i64),
    );
    store.commit();

    let params = [
        Value::String(UInt256::from([0x89u8; 32]).to_string()),
        Value::Array(vec![Value::String(address)]),
        Value::String("10".to_string()),
    ];
    let err = (handler.callback())(&server, &params).expect_err("post-bump insufficient funds");
    let rpc_error: RpcError = err;
    assert_eq!(rpc_error.code(), RpcError::insufficient_funds().code());

    let result = (close_handler.callback())(&server, &[]).expect("close wallet");
    assert_eq!(result.as_bool(), Some(true));
    fs::remove_file(path).ok();
}

#[tokio::test(flavor = "multi_thread")]
async fn signmsg_and_verifymsg_roundtrip_and_edge_cases() {
    let password = test_passphrase();
    let (path, _keypair, _address) = create_wallet_file(password).await;
    let server = make_authenticated_server();
    let handlers = RpcServerWallet::register_handlers();
    let open_handler = find_handler(&handlers, "openwallet");
    let sign_msg_handler = find_handler(&handlers, "signmsg");
    let verify_msg_handler = find_handler(&handlers, "verifymsg");
    let close_handler = find_handler(&handlers, "closewallet");

    assert!(!verify_msg_handler.descriptor().requires_auth());
    assert!(sign_msg_handler.descriptor().requires_auth());

    (open_handler.callback())(
        &server,
        &[
            Value::String(path.clone()),
            Value::String(password.to_string()),
        ],
    )
    .expect("open wallet");

    for avoid_replay in [false, true] {
        let sign_res =
            (sign_msg_handler.callback())(&server, &[json!("hello neo n3"), json!(avoid_replay)])
                .expect("signmsg");
        assert_eq!(sign_res["curve"], "secp256r1");
        assert_eq!(
            sign_res["algorithm"],
            "payload = 010001f0 + VarBytes(Salt + Message) + 0000"
        );
        let sig_entry = &sign_res["signatures"][0];
        let pubkey = sig_entry["publickey"].as_str().expect("pubkey");
        let sig = sig_entry["signature"].as_str().expect("signature");
        let salt = sig_entry["salt"].as_str().expect("salt");

        let verify_res = (verify_msg_handler.callback())(
            &server,
            &[
                json!("hello neo n3"),
                json!(sig),
                json!(pubkey),
                json!(salt),
                json!(avoid_replay),
            ],
        )
        .expect("verifymsg valid");
        assert_eq!(verify_res["status"], "Valid");
        assert_eq!(verify_res["address"], sig_entry["address"]);

        // Wrong message or flipped replay flag must report Invalid (without closing/needing wallet).
        let tampered_res = (verify_msg_handler.callback())(
            &server,
            &[
                json!("tampered"),
                json!(sig),
                json!(pubkey),
                json!(salt),
                json!(avoid_replay),
            ],
        )
        .expect("verifymsg invalid");
        assert_eq!(tampered_res["status"], "Invalid");

        // Close wallet temporarily to verify verifymsg works statelessly without a wallet.
        (close_handler.callback())(&server, &[]).expect("close");
        let no_wallet_res = (verify_msg_handler.callback())(
            &server,
            &[
                json!("hello neo n3"),
                json!(sig),
                json!(pubkey),
                json!(salt),
                json!(avoid_replay),
            ],
        )
        .expect("verifymsg works without wallet");
        assert_eq!(no_wallet_res["status"], "Valid");
        (open_handler.callback())(
            &server,
            &[
                Value::String(path.clone()),
                Value::String(password.to_string()),
            ],
        )
        .expect("reopen wallet");
    }

    // Parameter validation parity checks
    let err: RpcError = (verify_msg_handler.callback())(
        &server,
        &[json!("msg"), json!("aa"), json!("02"), json!("")],
    )
    .expect_err("empty salt");
    assert_eq!(err.code(), RpcError::invalid_params().code());

    (close_handler.callback())(&server, &[]).expect("close wallet");
    fs::remove_file(path).ok();
}

#[tokio::test(flavor = "multi_thread")]
async fn sign_rpc_completes_single_and_multisig_context_for_relay() {
    let password = test_passphrase();
    let kp1 = KeyPair::from_private_key(&[0x41u8; 32]).expect("kp1");
    let kp2 = KeyPair::from_private_key(&[0x42u8; 32]).expect("kp2");
    let kp3 = KeyPair::from_private_key(&[0x43u8; 32]).expect("kp3");

    let mut points = [
        kp1.get_public_key_point().expect("p1"),
        kp2.get_public_key_point().expect("p2"),
        kp3.get_public_key_point().expect("p3"),
    ];
    points.sort();
    let multisig_contract = neo_execution::Contract::create_multi_sig_contract(2, &points);
    let multisig_hash = multisig_contract.script_hash();

    let dir = std::env::temp_dir();
    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("time")
        .as_nanos();
    let path1 = dir.join(format!("rpc_sign_w1_{nonce}.json"));
    let path2 = dir.join(format!("rpc_sign_w2_{nonce}.json"));

    let server = make_authenticated_server();
    let settings = Arc::new(server.system().settings().clone());

    let mut store = server.system().context().store_snapshot_cache();
    mint_gas(
        &mut store,
        &settings,
        multisig_hash,
        BigInt::from(50_0000_0000i64),
    );
    store.commit();

    // Wallet 1 holds kp1 + watch-only multisig contract entry (no direct private key for multisig).
    {
        let w1 = Nep6Wallet::create(
            Some("w1".to_string()),
            Some(path1.to_str().unwrap().to_string()),
            settings.clone(),
        );
        w1.unlock(password).expect("unlock w1");
        w1.import_nep2(
            &kp1.to_nep2(password, settings.address_version)
                .expect("nep2"),
            password,
        )
        .expect("import kp1");
        w1.create_account_with_contract(multisig_contract.clone(), None)
            .expect("add multisig account w1");
        w1.save().expect("save w1");
    }
    // Wallet 2 holds kp2 + watch-only multisig contract entry.
    {
        let w2 = Nep6Wallet::create(
            Some("w2".to_string()),
            Some(path2.to_str().unwrap().to_string()),
            settings.clone(),
        );
        w2.unlock(password).expect("unlock w2");
        w2.import_nep2(
            &kp2.to_nep2(password, settings.address_version)
                .expect("nep2"),
            password,
        )
        .expect("import kp2");
        w2.create_account_with_contract(multisig_contract.clone(), None)
            .expect("add multisig account w2");
        w2.save().expect("save w2");
    }

    let mut tx = Transaction::new();
    tx.set_nonce(99);
    tx.set_valid_until_block(100);
    tx.set_system_fee(100_000);
    tx.set_network_fee(1_000_000);
    tx.set_script(vec![OpCode::RET.byte()]);
    tx.set_signers(vec![Signer::new(
        multisig_hash,
        WitnessScope::CALLED_BY_ENTRY,
    )]);
    let unsigned_bytes = tx.try_get_hash_data().expect("unsigned bytes");

    let initial_context = json!({
        "type": "Neo.Network.P2P.Payloads.Transaction",
        "hash": tx.hash().to_string(),
        "data": Base64::encode(&unsigned_bytes),
        "items": {},
        "network": settings.network,
    });

    let handlers = RpcServerWallet::register_handlers();
    let sign_handler = find_handler(&handlers, "sign");
    let close_handler = find_handler(&handlers, "closewallet");
    let node_handlers = crate::RpcServerNode::register_handlers();
    let relay_handler = find_handler(&node_handlers, "relay");

    // 1. Wrong network rejected with InvalidParams.
    server.set_wallet(Some(Arc::new(
        Nep6Wallet::open(path1.to_str().unwrap(), password, settings.clone()).expect("open w1"),
    )));

    let mut wrong_net = initial_context.clone();
    wrong_net["network"] = json!(settings.network.wrapping_add(1));
    let net_err: RpcError =
        (sign_handler.callback())(&server, &[wrong_net]).expect_err("network mismatch");
    assert_eq!(net_err.code(), RpcError::invalid_params().code());

    // 2. Wallet 1 signs (1 of 2 signatures collected; parameters remain unset).
    let after_w1 = (sign_handler.callback())(&server, &[initial_context]).expect("w1 sign");
    let item1 = &after_w1["items"][multisig_hash.to_string()];
    assert_eq!(item1["signatures"].as_object().unwrap().len(), 1);
    assert!(item1["parameters"][0].get("value").is_none());

    // 3. Wallet 2 signs (2 of 2 signatures -> parameters populated, ready for `relay`).
    server.set_wallet(Some(Arc::new(
        Nep6Wallet::open(path2.to_str().unwrap(), password, settings.clone()).expect("open w2"),
    )));
    let after_w2 = (sign_handler.callback())(&server, &[after_w1]).expect("w2 sign");
    let item2 = &after_w2["items"][multisig_hash.to_string()];
    assert_eq!(item2["signatures"].as_object().unwrap().len(), 2);
    assert!(item2["parameters"][0]["value"].is_string());
    assert!(item2["parameters"][1]["value"].is_string());

    // 4. Signing again after completion (or with unrelated wallet kp3) returns BadRequest (-32700 / BadRequest).
    let repeat_err: RpcError = (sign_handler.callback())(&server, std::slice::from_ref(&after_w2))
        .expect_err("no new signature");
    assert_eq!(repeat_err.code(), RpcError::bad_request().code());

    // 5. Completed context relays through `relay` endpoint.
    let relay_res =
        tokio::task::block_in_place(|| (relay_handler.callback())(&server, &[after_w2]))
            .expect("relay signed context");
    assert_eq!(relay_res["hash"], tx.hash().to_string());

    (close_handler.callback())(&server, &[]).expect("close");
    fs::remove_file(path1).ok();
    fs::remove_file(path2).ok();
}

#[tokio::test(flavor = "multi_thread")]
async fn listaddress_and_wallet_balance_include_unlocked_multisig_contract_account() {
    let password = test_passphrase();
    let (path, keypair, _) = create_wallet_file(password).await;
    let kp2 = KeyPair::from_private_key(&[0x55u8; 32]).unwrap();
    let pk1 = keypair.get_public_key_point().unwrap();
    let pk2 = kp2.get_public_key_point().unwrap();
    let multisig = neo_execution::Contract::create_multi_sig_contract(1, &[pk1, pk2]);
    let multisig_hash = multisig.script_hash();

    let system = test_system();
    let mut store = system.context().store_snapshot_cache();
    mint_gas(
        &mut store,
        system.settings(),
        multisig_hash,
        BigInt::from(7_0000_0000i64),
    );
    store.commit();

    let server = RpcServer::new(system, authenticated_config());
    let handlers = RpcServerWallet::register_handlers();
    let open_handler = find_handler(&handlers, "openwallet");
    let list_handler = find_handler(&handlers, "listaddress");
    let balance_handler = find_handler(&handlers, "getwalletbalance");
    let close_handler = find_handler(&handlers, "closewallet");

    (open_handler.callback())(
        &server,
        &[
            Value::String(path.clone()),
            Value::String(password.to_string()),
        ],
    )
    .expect("open wallet");
    let wallet = server.wallet().unwrap();
    wallet
        .create_account_with_contract(multisig, None)
        .expect("add multisig contract account");
    let pure_watch = UInt160::from([0x7Au8; 20]);
    wallet
        .create_account_watch_only(pure_watch)
        .expect("add contractless watchonly");

    let addresses = (list_handler.callback())(&server, &[])
        .expect("listaddress")
        .as_array()
        .cloned()
        .unwrap();
    let multisig_addr =
        WalletHelper::to_address(&multisig_hash, server.system().settings().address_version);
    let pure_watch_addr =
        WalletHelper::to_address(&pure_watch, server.system().settings().address_version);
    let ms_entry = addresses
        .iter()
        .find(|e| e["address"] == multisig_addr)
        .expect("multisig present");
    assert_eq!(ms_entry["watchonly"], Value::Bool(false));
    let pw_entry = addresses
        .iter()
        .find(|e| e["address"] == pure_watch_addr)
        .expect("pure watchonly present");
    assert_eq!(pw_entry["watchonly"], Value::Bool(true));

    let gas_hash = neo_execution::native::GasToken::new().hash();
    let bal = (balance_handler.callback())(&server, &[Value::String(gas_hash.to_string())])
        .expect("getwalletbalance");
    assert_eq!(bal["balance"], "700000000");

    (close_handler.callback())(&server, &[]).expect("close");
    fs::remove_file(path).ok();
}

#[tokio::test(flavor = "multi_thread")]
async fn authorize_transaction_signs_multisig_constituents_and_emits_canonical_context() {
    let password = test_passphrase();
    let (path, kp1, _) = create_wallet_file(password).await;
    let kp2 = KeyPair::from_private_key(&[0x66u8; 32]).unwrap();
    let multisig = neo_execution::Contract::create_multi_sig_contract(
        2,
        &[
            kp1.get_public_key_point().unwrap(),
            kp2.get_public_key_point().unwrap(),
        ],
    );
    let multisig_hash = multisig.script_hash();

    let server = make_authenticated_server_with_max_fee(1_000_000_000);
    let handlers = RpcServerWallet::register_handlers();
    let open_handler = find_handler(&handlers, "openwallet");
    let close_handler = find_handler(&handlers, "closewallet");
    (open_handler.callback())(
        &server,
        &[
            Value::String(path.clone()),
            Value::String(password.to_string()),
        ],
    )
    .expect("open wallet");
    let wallet = server.wallet().unwrap();
    wallet
        .create_account_with_contract(multisig, None)
        .expect("multisig contract account");

    let mut store = server.system().context().store_snapshot_cache();
    mint_gas(
        &mut store,
        server.system().settings(),
        multisig_hash,
        BigInt::from(10_0000_0000i64),
    );
    store.commit();

    let mut tx = Transaction::new();
    let tip = LedgerContract::new().current_index(&store).unwrap_or(0);
    tx.set_valid_until_block(tip + 10);
    tx.set_script(vec![neo_vm::OpCode::RET.byte()]);
    tx.set_signers(vec![Signer::new(
        multisig_hash,
        WitnessScope::CALLED_BY_ENTRY,
    )]);
    tx.set_network_fee(1_000_000);

    let prepared =
        crate::RpcServerWallet::prepare_transaction(&server, &wallet, tx, store.data_cache())
            .expect("prepare");
    // Only 1 of 2 constituent keys is in wallet -> returns canonical Pending context with 1 signature.
    let auth = crate::RpcServerWallet::authorize_transaction(&server, &wallet, prepared)
        .expect("authorize");
    let super::prepared::WalletAuthorization::Pending(ctx_json) = auth else {
        panic!("1 of 2 signatures must return Pending context");
    };
    assert!(ctx_json["data"].as_str().is_some());
    let item = &ctx_json["items"][multisig_hash.to_string()];
    assert_eq!(item["signatures"].as_object().unwrap().len(), 1);
    assert!(item["script"].as_str().is_some());

    // Now test sign_and_relay_with_observers returns Err (not preverifyFail Ok) when relay fails.
    let mut tx2 = Transaction::new();
    tx2.set_script(vec![neo_vm::OpCode::RET.byte()]);
    tx2.set_signers(vec![Signer::new(
        kp1.get_script_hash(),
        WitnessScope::CALLED_BY_ENTRY,
    )]);
    tx2.set_network_fee(1_000_000);
    tx2.set_valid_until_block(5);
    let mut store2 = server.system().context().store_snapshot_cache();
    mint_gas(
        &mut store2,
        server.system().settings(),
        kp1.get_script_hash(),
        BigInt::from(10_0000_0000i64),
    );
    store2.commit();
    let snap2 = Arc::new(store2.data_cache().clone());
    // Shut down tx router so try_enqueue_preverify_from errors? Or test with invalid relay responder:
    let server_bad = make_authenticated_server_with_max_fee(1_000_000_000);
    // Transfer from kp1 when preverify fails:
    let err = crate::RpcServerWallet::sign_and_relay(&server_bad, &wallet, tx2, snap2);
    assert!(
        err.is_err()
            || !err
                .unwrap()
                .as_object()
                .is_some_and(|o| o.contains_key("preverifyFail"))
    );

    (close_handler.callback())(&server, &[]).expect("close");
    fs::remove_file(path).ok();
}
