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

#[test]
fn import_priv_key_adds_account() {
    let password = test_passphrase();
    let rt = Runtime::new().expect("runtime");
    let (path, _keypair, _address) = rt.block_on(create_wallet_file(password));
    let system = rt.block_on(async { test_system() });
    drop(rt);

    let server = RpcServer::new(system, authenticated_config());
    let handlers = RpcServerWallet::register_handlers();
    let open_handler = find_handler(&handlers, "openwallet");
    let import_handler = find_handler(&handlers, "importprivkey");
    let list_handler = find_handler(&handlers, "listaddress");
    let close_handler = find_handler(&handlers, "closewallet");

    let params = [
        Value::String(path.clone()),
        Value::String(password.to_string()),
    ];
    (open_handler.callback())(&server, &params).expect("open wallet");

    let new_key = KeyPair::from_private_key(&[0x22u8; 32]).expect("keypair");
    let wif = new_key.to_wif();
    let expected_address = WalletHelper::to_address(
        &new_key.get_script_hash(),
        ProtocolSettings::default().address_version,
    );

    let params = [Value::String(wif)];
    let result = (import_handler.callback())(&server, &params).expect("import privkey");
    let obj = result.as_object().expect("account json");
    assert_eq!(
        obj.get("address").and_then(Value::as_str),
        Some(expected_address.as_str())
    );
    assert_eq!(obj.get("haskey").and_then(Value::as_bool), Some(true));
    assert_eq!(obj.get("watchonly").and_then(Value::as_bool), Some(false));

    let result = (list_handler.callback())(&server, &[]).expect("listaddress");
    let accounts = result.as_array().expect("account list");
    assert!(
        accounts
            .iter()
            .filter_map(|entry| entry.as_object())
            .any(|entry| entry.get("address").and_then(Value::as_str)
                == Some(expected_address.as_str()))
    );

    let result = (close_handler.callback())(&server, &[]).expect("close wallet");
    assert_eq!(result.as_bool(), Some(true));

    fs::remove_file(path).ok();
}

#[tokio::test(flavor = "multi_thread")]
async fn import_priv_key_rejects_invalid_wif() {
    let password = test_passphrase();
    let (path, _keypair, _address) = create_wallet_file(password).await;
    let system = test_system();
    let server = RpcServer::new(system, authenticated_config());
    let handlers = RpcServerWallet::register_handlers();
    let open_handler = find_handler(&handlers, "openwallet");
    let import_handler = find_handler(&handlers, "importprivkey");
    let close_handler = find_handler(&handlers, "closewallet");

    let params = [
        Value::String(path.clone()),
        Value::String(password.to_string()),
    ];
    (open_handler.callback())(&server, &params).expect("open wallet");

    let params = [Value::String("ThisIsAnInvalidWIFString".to_string())];
    let err = (import_handler.callback())(&server, &params).expect_err("invalid wif");
    let rpc_error: RpcError = err;
    assert_eq!(rpc_error.code(), RpcError::invalid_params().code());

    let result = (close_handler.callback())(&server, &[]).expect("close wallet");
    assert_eq!(result.as_bool(), Some(true));

    fs::remove_file(path).ok();
}

#[tokio::test(flavor = "multi_thread")]
async fn import_priv_key_returns_existing_account() {
    let password = test_passphrase();
    let (path, _keypair, _address) = create_wallet_file(password).await;
    let system = test_system();
    let server = RpcServer::new(system, authenticated_config());
    let handlers = RpcServerWallet::register_handlers();
    let open_handler = find_handler(&handlers, "openwallet");
    let import_handler = find_handler(&handlers, "importprivkey");
    let close_handler = find_handler(&handlers, "closewallet");

    let params = [
        Value::String(path.clone()),
        Value::String(password.to_string()),
    ];
    (open_handler.callback())(&server, &params).expect("open wallet");

    let wallet = server.wallet().expect("wallet");
    let existing = wallet
        .get_accounts()
        .into_iter()
        .find(|account| account.has_key())
        .expect("existing account");
    let existing_wif = existing.export_wif().expect("wif");
    let initial_count = wallet.get_accounts().len();

    let params = [Value::String(existing_wif)];
    let result = tokio::task::block_in_place(|| (import_handler.callback())(&server, &params))
        .unwrap_or_else(|error| panic!("import existing account failed: {error:?}"));
    let obj = result
        .as_object()
        .unwrap_or_else(|| panic!("existing account result is not an object: {result}"));
    assert_eq!(
        obj.get("address").and_then(Value::as_str),
        Some(existing.address().as_str())
    );
    assert_eq!(obj.get("haskey").and_then(Value::as_bool), Some(true));
    assert_eq!(obj.get("watchonly").and_then(Value::as_bool), Some(false));
    if let Some(label) = existing.label() {
        assert_eq!(obj.get("label").and_then(Value::as_str), Some(label));
    } else {
        assert!(obj.get("label").is_some_and(Value::is_null));
    }

    let current_count = wallet.get_accounts().len();
    assert_eq!(current_count, initial_count);

    let result = (close_handler.callback())(&server, &[]).expect("close wallet");
    assert_eq!(result.as_bool(), Some(true));

    fs::remove_file(path).ok();
}

#[tokio::test(flavor = "multi_thread")]
async fn dump_priv_key_rejects_unknown_account() {
    let password = test_passphrase();
    let (path, _keypair, _address) = create_wallet_file(password).await;

    let system = test_system();
    let server = RpcServer::new(system, authenticated_config());
    let handlers = RpcServerWallet::register_handlers();
    let open_handler = find_handler(&handlers, "openwallet");
    let dump_handler = find_handler(&handlers, "dumpprivkey");
    let close_handler = find_handler(&handlers, "closewallet");

    let params = [
        Value::String(path.clone()),
        Value::String(password.to_string()),
    ];
    (open_handler.callback())(&server, &params).expect("open wallet");

    let other_key = KeyPair::from_private_key(&[0x33u8; 32]).expect("keypair");
    let other_address = WalletHelper::to_address(
        &other_key.get_script_hash(),
        ProtocolSettings::default().address_version,
    );
    let params = [Value::String(other_address)];
    let err = (dump_handler.callback())(&server, &params).expect_err("unknown account");
    let rpc_error: RpcError = err;
    assert_eq!(rpc_error.code(), RpcError::unknown_account().code());
    let other_hash = other_key.get_script_hash().to_string();
    assert_eq!(rpc_error.data(), Some(other_hash.as_str()));

    let result = (close_handler.callback())(&server, &[]).expect("close wallet");
    assert_eq!(result.as_bool(), Some(true));

    fs::remove_file(path).ok();
}

#[tokio::test(flavor = "multi_thread")]
async fn dump_priv_key_rejects_invalid_address_format() {
    let password = test_passphrase();
    let (path, _keypair, _address) = create_wallet_file(password).await;

    let system = test_system();
    let server = RpcServer::new(system, authenticated_config());
    let handlers = RpcServerWallet::register_handlers();
    let open_handler = find_handler(&handlers, "openwallet");
    let dump_handler = find_handler(&handlers, "dumpprivkey");
    let close_handler = find_handler(&handlers, "closewallet");

    let params = [
        Value::String(path.clone()),
        Value::String(password.to_string()),
    ];
    (open_handler.callback())(&server, &params).expect("open wallet");

    let params = [Value::String("NotAValidAddress".to_string())];
    let err = (dump_handler.callback())(&server, &params).expect_err("invalid address");
    let rpc_error: RpcError = err;
    assert_eq!(rpc_error.code(), RpcError::invalid_params().code());

    let result = (close_handler.callback())(&server, &[]).expect("close wallet");
    assert_eq!(result.as_bool(), Some(true));

    fs::remove_file(path).ok();
}

#[test]
fn cancel_transaction_requires_wallet() {
    let server = make_authenticated_server();
    let handlers = RpcServerWallet::register_handlers();
    let handler = find_handler(&handlers, "canceltransaction");
    let txid = UInt256::from([0x11u8; 32]).to_string();
    let address =
        WalletHelper::to_address(&UInt160::zero(), server.system().settings().address_version);
    let params = [
        Value::String(txid),
        Value::Array(vec![Value::String(address)]),
    ];

    let err = (handler.callback())(&server, &params).expect_err("no wallet");
    let rpc_error: RpcError = err;
    assert_eq!(rpc_error.code(), RpcError::no_opened_wallet().code());
}

#[tokio::test(flavor = "multi_thread")]
async fn cancel_transaction_rejects_invalid_txid() {
    let password = test_passphrase();
    let (path, _keypair, address) = create_wallet_file(password).await;
    let server = make_authenticated_server();
    let handlers = RpcServerWallet::register_handlers();
    let open_handler = find_handler(&handlers, "openwallet");
    let handler = find_handler(&handlers, "canceltransaction");
    let close_handler = find_handler(&handlers, "closewallet");

    let params = [
        Value::String(path.clone()),
        Value::String(password.to_string()),
    ];
    (open_handler.callback())(&server, &params).expect("open wallet");

    let params = [
        Value::String("invalid_txid".to_string()),
        Value::Array(vec![Value::String(address)]),
    ];
    let err = (handler.callback())(&server, &params).expect_err("invalid txid");
    let rpc_error: RpcError = err;
    assert_eq!(rpc_error.code(), RpcError::invalid_params().code());

    let result = (close_handler.callback())(&server, &[]).expect("close wallet");
    assert_eq!(result.as_bool(), Some(true));

    fs::remove_file(path).ok();
}

#[tokio::test(flavor = "multi_thread")]
async fn cancel_transaction_rejects_empty_signers() {
    let password = test_passphrase();
    let (path, _keypair, _address) = create_wallet_file(password).await;
    let server = make_authenticated_server();
    let handlers = RpcServerWallet::register_handlers();
    let open_handler = find_handler(&handlers, "openwallet");
    let handler = find_handler(&handlers, "canceltransaction");
    let close_handler = find_handler(&handlers, "closewallet");

    let params = [
        Value::String(path.clone()),
        Value::String(password.to_string()),
    ];
    (open_handler.callback())(&server, &params).expect("open wallet");

    let params = [
        Value::String(UInt256::from([0x22u8; 32]).to_string()),
        Value::Array(Vec::new()),
    ];
    let err = (handler.callback())(&server, &params).expect_err("empty signers");
    let rpc_error: RpcError = err;
    assert_eq!(rpc_error.code(), RpcError::bad_request().code());

    let result = (close_handler.callback())(&server, &[]).expect("close wallet");
    assert_eq!(result.as_bool(), Some(true));

    fs::remove_file(path).ok();
}

#[tokio::test(flavor = "multi_thread")]
async fn cancel_transaction_rejects_too_many_signers() {
    let server = make_authenticated_server();
    let handlers = RpcServerWallet::register_handlers();
    let handler = find_handler(&handlers, "canceltransaction");
    let too_many = Value::Array(vec![
        Value::String(UInt160::zero().to_string());
        neo_protocol::payloads::transaction::MAX_TRANSACTION_ATTRIBUTES
            + 1
    ]);
    let params = [
        Value::String(UInt256::from([0x22u8; 32]).to_string()),
        too_many,
    ];
    let err = (handler.callback())(&server, &params).expect_err("too many signers");
    assert_eq!(err.code(), -32602);
}

#[tokio::test(flavor = "multi_thread")]
async fn cancel_transaction_returns_transaction_json() {
    let password = test_passphrase();
    let (path, keypair, address) = create_wallet_file(password).await;
    let server = make_authenticated_server();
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

    let params = [
        Value::String(path.clone()),
        Value::String(password.to_string()),
    ];
    (open_handler.callback())(&server, &params).expect("open wallet");

    let txid = UInt256::from([0x33u8; 32]).to_string();
    let params = [
        Value::String(txid),
        Value::Array(vec![Value::String(address.clone())]),
    ];
    let result = tokio::task::block_in_place(|| (handler.callback())(&server, &params))
        .expect("canceltransaction");
    let obj = result.as_object().expect("tx json");
    assert_eq!(
        obj.get("sender").and_then(Value::as_str),
        Some(address.as_str())
    );
    let signers = obj
        .get("signers")
        .and_then(Value::as_array)
        .expect("signers");
    let signer = signers[0].as_object().expect("signer");
    assert_eq!(signer.get("scopes").and_then(Value::as_str), Some("None"));
    let attributes = obj
        .get("attributes")
        .and_then(Value::as_array)
        .expect("attributes");
    assert_eq!(
        attributes[0].get("type").and_then(Value::as_str),
        Some("Conflicts")
    );

    let result = (close_handler.callback())(&server, &[]).expect("close wallet");
    assert_eq!(result.as_bool(), Some(true));

    fs::remove_file(path).ok();
}

#[tokio::test(flavor = "multi_thread")]
async fn cancel_transaction_rejects_invalid_signer_entry() {
    let password = test_passphrase();
    let (path, _keypair, _address) = create_wallet_file(password).await;
    let server = make_authenticated_server();
    let handlers = RpcServerWallet::register_handlers();
    let open_handler = find_handler(&handlers, "openwallet");
    let handler = find_handler(&handlers, "canceltransaction");
    let close_handler = find_handler(&handlers, "closewallet");

    let params = [
        Value::String(path.clone()),
        Value::String(password.to_string()),
    ];
    (open_handler.callback())(&server, &params).expect("open wallet");

    let params = [
        Value::String(UInt256::from([0x66u8; 32]).to_string()),
        json!([{"account": "not-an-address"}]),
    ];
    let err = (handler.callback())(&server, &params).expect_err("invalid signer entry");
    let rpc_error: RpcError = err;
    assert_eq!(rpc_error.code(), RpcError::invalid_params().code());

    let result = (close_handler.callback())(&server, &[]).expect("close wallet");
    assert_eq!(result.as_bool(), Some(true));

    fs::remove_file(path).ok();
}

#[tokio::test(flavor = "multi_thread")]
async fn cancel_transaction_rejects_confirmed_transaction() {
    let password = test_passphrase();
    let (path, keypair, address) = create_wallet_file(password).await;
    let server = make_authenticated_server();
    let handlers = RpcServerWallet::register_handlers();
    let open_handler = find_handler(&handlers, "openwallet");
    let handler = find_handler(&handlers, "canceltransaction");
    let close_handler = find_handler(&handlers, "closewallet");

    let params = [
        Value::String(path.clone()),
        Value::String(password.to_string()),
    ];
    (open_handler.callback())(&server, &params).expect("open wallet");

    let confirmed = build_signed_transaction_custom(
        server.system().settings(),
        &keypair,
        7,
        0,
        1,
        vec![OpCode::PUSH1.byte()],
    );
    let mut store = server.system().context().store_snapshot_cache();
    persist_transaction_record(&mut store, &confirmed, 0);

    let params = [
        Value::String(confirmed.hash().to_string()),
        Value::Array(vec![Value::String(address)]),
    ];
    let err = (handler.callback())(&server, &params).expect_err("confirmed tx");
    let rpc_error: RpcError = err;
    assert_eq!(rpc_error.code(), RpcError::already_exists().code());

    let result = (close_handler.callback())(&server, &[]).expect("close wallet");
    assert_eq!(result.as_bool(), Some(true));

    fs::remove_file(path).ok();
}

#[tokio::test(flavor = "multi_thread")]
async fn cancel_transaction_rejects_invalid_extra_fee() {
    let password = test_passphrase();
    let (path, _keypair, address) = create_wallet_file(password).await;
    let server = make_authenticated_server();
    let handlers = RpcServerWallet::register_handlers();
    let open_handler = find_handler(&handlers, "openwallet");
    let handler = find_handler(&handlers, "canceltransaction");
    let close_handler = find_handler(&handlers, "closewallet");

    let mut store = server.system().context().store_snapshot_cache();
    mint_gas(
        &mut store,
        server.system().settings(),
        WalletHelper::to_script_hash(&address, server.system().settings().address_version)
            .expect("script hash"),
        BigInt::from(50_0000_0000i64),
    );
    store.commit();

    let params = [
        Value::String(path.clone()),
        Value::String(password.to_string()),
    ];
    (open_handler.callback())(&server, &params).expect("open wallet");

    let params = [
        Value::String(UInt256::from([0x44u8; 32]).to_string()),
        Value::Array(vec![Value::String(address)]),
        Value::String("0".to_string()),
    ];
    let err = (handler.callback())(&server, &params).expect_err("invalid extra fee");
    let rpc_error: RpcError = err;
    assert_eq!(rpc_error.code(), RpcError::invalid_params().code());

    let result = (close_handler.callback())(&server, &[]).expect("close wallet");
    assert_eq!(result.as_bool(), Some(true));

    fs::remove_file(path).ok();
}

#[tokio::test(flavor = "multi_thread")]
async fn cancel_transaction_rejects_wallet_fee_limit() {
    let password = test_passphrase();
    let (path, keypair, address) = create_wallet_file(password).await;
    let server = make_authenticated_server_with_max_fee(1);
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

    let params = [
        Value::String(path.clone()),
        Value::String(password.to_string()),
    ];
    (open_handler.callback())(&server, &params).expect("open wallet");

    let params = [
        Value::String(UInt256::from([0x77u8; 32]).to_string()),
        Value::Array(vec![Value::String(address)]),
        Value::String("100".to_string()),
    ];
    let err = (handler.callback())(&server, &params).expect_err("wallet fee limit");
    let rpc_error: RpcError = err;
    assert_eq!(rpc_error.code(), RpcError::wallet_fee_limit().code());
    assert!(rpc_error.data().is_some());

    let result = (close_handler.callback())(&server, &[]).expect("close wallet");
    assert_eq!(result.as_bool(), Some(true));

    fs::remove_file(path).ok();
}

#[tokio::test(flavor = "multi_thread")]
async fn cancel_transaction_applies_extra_fee() {
    let password = test_passphrase();
    let (path, keypair, address) = create_wallet_file(password).await;
    let server = make_authenticated_server_with_max_fee(1_000_000_000);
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

    let params = [
        Value::String(path.clone()),
        Value::String(password.to_string()),
    ];
    (open_handler.callback())(&server, &params).expect("open wallet");

    let txid = UInt256::from([0x55u8; 32]);
    let conflict = TransactionAttribute::Conflicts(Conflicts::new(txid));
    let signers = vec![Signer::new(keypair.get_script_hash(), WitnessScope::NONE)];
    let snapshot = server.system().store_cache();
    let snapshot_arc = Arc::new(snapshot.data_cache().clone());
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
    let base_fee = base_tx.network_fee();

    let params = [
        Value::String(txid.to_string()),
        Value::Array(vec![Value::String(address)]),
        Value::String("1".to_string()),
    ];
    let result = tokio::task::block_in_place(|| (handler.callback())(&server, &params))
        .expect("canceltransaction");
    let net_fee = result
        .get("netfee")
        .and_then(Value::as_str)
        .and_then(|value| value.parse::<i64>().ok())
        .expect("netfee");
    let expected_extra = 10_i64.pow(GasToken::new().decimals() as u32);
    assert_eq!(net_fee, base_fee + expected_extra);

    let result = (close_handler.callback())(&server, &[]).expect("close wallet");
    assert_eq!(result.as_bool(), Some(true));

    fs::remove_file(path).ok();
}

#[tokio::test(flavor = "multi_thread")]
async fn cancel_transaction_bumps_fee_for_mempool_conflict() {
    let password = test_passphrase();
    let (path, keypair, address) = create_wallet_file(password).await;
    let server = make_authenticated_server_with_max_fee(1_000_000_000);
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

    let conflict_tx = build_signed_transaction_custom(
        server.system().settings(),
        &keypair,
        1,
        0,
        200_000_000,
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

    let params = [
        Value::String(path.clone()),
        Value::String(password.to_string()),
    ];
    (open_handler.callback())(&server, &params).expect("open wallet");

    let params = [
        Value::String(txid.to_string()),
        Value::Array(vec![Value::String(address)]),
    ];
    let result = tokio::task::block_in_place(|| (handler.callback())(&server, &params))
        .expect("canceltransaction");
    let net_fee = result
        .get("netfee")
        .and_then(Value::as_str)
        .and_then(|value| value.parse::<i64>().ok())
        .expect("netfee");
    assert_eq!(net_fee, conflict_tx.network_fee() + 1);

    let result = (close_handler.callback())(&server, &[]).expect("close wallet");
    assert_eq!(result.as_bool(), Some(true));

    fs::remove_file(path).ok();
}

#[test]
fn wallet_methods_require_open_wallet() {
    let server = make_authenticated_server();
    let handlers = RpcServerWallet::register_handlers();
    let address =
        WalletHelper::to_address(&UInt160::zero(), server.system().settings().address_version);
    let asset = GasToken::new().hash().to_string();
    let keypair = KeyPair::from_private_key(&[0x55u8; 32]).expect("keypair");
    let wif = keypair.to_wif();

    let cases = vec![
        ("dumpprivkey", vec![Value::String(address.clone())]),
        ("getnewaddress", vec![]),
        ("getwalletbalance", vec![Value::String(asset.clone())]),
        ("getwalletunclaimedgas", vec![]),
        ("importprivkey", vec![Value::String(wif.clone())]),
        ("listaddress", vec![]),
    ];

    for (name, params) in cases {
        let handler = find_handler(&handlers, name);
        let err = (handler.callback())(&server, &params).expect_err("no wallet");
        let rpc_error: RpcError = err;
        assert_eq!(
            rpc_error.code(),
            RpcError::no_opened_wallet().code(),
            "{name} should require a wallet"
        );
    }
}

#[test]
fn send_from_requires_wallet() {
    let server = make_authenticated_server();
    let handlers = RpcServerWallet::register_handlers();
    let send_handler = find_handler(&handlers, "sendfrom");
    let address =
        WalletHelper::to_address(&UInt160::zero(), server.system().settings().address_version);
    let asset = GasToken::new().hash().to_string();
    let params = [
        Value::String(asset),
        Value::String(address.clone()),
        Value::String(address),
        Value::String("1".to_string()),
    ];

    let err = (send_handler.callback())(&server, &params).expect_err("no wallet");
    let rpc_error: RpcError = err;
    assert_eq!(rpc_error.code(), RpcError::no_opened_wallet().code());
}

#[tokio::test(flavor = "multi_thread")]
async fn send_from_returns_transaction_json() {
    let password = test_passphrase();
    let (path, keypair, address) = create_wallet_file(password).await;
    let system = test_system();
    let server = RpcServer::new(system.clone(), authenticated_config());
    let handlers = RpcServerWallet::register_handlers();
    let open_handler = find_handler(&handlers, "openwallet");
    let send_handler = find_handler(&handlers, "sendfrom");
    let close_handler = find_handler(&handlers, "closewallet");

    let mut store = system.context().store_snapshot_cache();
    mint_gas(
        &mut store,
        system.settings(),
        keypair.get_script_hash(),
        BigInt::from(50_0000_0000i64),
    );
    store.commit();

    let params = [
        Value::String(path.clone()),
        Value::String(password.to_string()),
    ];
    (open_handler.callback())(&server, &params).expect("open wallet");

    let asset = GasToken::new().hash().to_string();
    let params = [
        Value::String(asset),
        Value::String(address.clone()),
        Value::String(address.clone()),
        Value::String("1".to_string()),
    ];
    let result = tokio::task::block_in_place(|| (send_handler.callback())(&server, &params))
        .expect("sendfrom");
    let obj = result.as_object().expect("tx json");
    assert_eq!(obj.len(), 12);
    assert_eq!(
        obj.get("sender").and_then(Value::as_str),
        Some(address.as_str())
    );

    let signers = obj
        .get("signers")
        .and_then(Value::as_array)
        .expect("signers");
    assert_eq!(signers.len(), 1);
    let signer = signers[0].as_object().expect("signer");
    let expected_account = keypair.get_script_hash().to_string();
    assert_eq!(
        signer.get("account").and_then(Value::as_str),
        Some(expected_account.as_str())
    );
    assert_eq!(
        signer.get("scopes").and_then(Value::as_str),
        Some("CalledByEntry")
    );

    let result = (close_handler.callback())(&server, &[]).expect("close wallet");
    assert_eq!(result.as_bool(), Some(true));

    fs::remove_file(path).ok();
}

#[tokio::test(flavor = "multi_thread")]
async fn send_from_returns_invalid_request_without_funds() {
    let password = test_passphrase();
    let (path, _keypair, address) = create_wallet_file(password).await;
    let system = test_system();
    let server = RpcServer::new(system, authenticated_config());
    let handlers = RpcServerWallet::register_handlers();
    let open_handler = find_handler(&handlers, "openwallet");
    let send_handler = find_handler(&handlers, "sendfrom");
    let close_handler = find_handler(&handlers, "closewallet");

    let params = [
        Value::String(path.clone()),
        Value::String(password.to_string()),
    ];
    (open_handler.callback())(&server, &params).expect("open wallet");

    let asset = GasToken::new().hash().to_string();
    let params = [
        Value::String(asset),
        Value::String(address.clone()),
        Value::String(address.clone()),
        Value::String("1".to_string()),
    ];
    let err = (send_handler.callback())(&server, &params).expect_err("insufficient funds");
    let rpc_error: RpcError = err;
    assert_eq!(rpc_error.code(), RpcError::invalid_request().code());

    let result = (close_handler.callback())(&server, &[]).expect("close wallet");
    assert_eq!(result.as_bool(), Some(true));

    fs::remove_file(path).ok();
}
