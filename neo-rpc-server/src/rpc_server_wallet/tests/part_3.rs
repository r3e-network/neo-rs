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
use neo_native_contracts::native::LedgerContract;
use neo_primitives::UInt256;
use neo_primitives::VerifyResult;
use neo_protocol::ProtocolSettings;
use neo_protocol::payloads::Signer;
use neo_protocol::payloads::conflicts::Conflicts;
use neo_protocol::payloads::transaction::Transaction;
use neo_protocol::payloads::transaction_attribute::TransactionAttribute;
use neo_protocol::witness::Witness;
use neo_smart_contract::helper::Helper as ContractHelper;
use neo_storage::{StorageItem, StorageKey};
use neo_wallets::SignatureAddOutcome;
use neo_wallets::signing::{
    AuthenticatedContext, KeyRef, SignRequest, SignerService, SigningKeyBinding, SigningKeyResolver,
};
use num_bigint::BigInt;
use std::fs;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::runtime::{Handle, Runtime};

#[test]
fn send_to_address_requires_wallet() {
    let server = make_authenticated_server();
    let handlers = RpcServerWallet::register_handlers();
    let handler = find_handler(&handlers, "sendtoaddress");
    let address =
        WalletHelper::to_address(&UInt160::zero(), server.system().settings().address_version);
    let asset = GasToken::new().hash().to_string();
    let params = [
        Value::String(asset),
        Value::String(address),
        Value::String("1".to_string()),
    ];

    let err = (handler.callback())(&server, &params).expect_err("no wallet");
    let rpc_error: RpcError = err.into();
    assert_eq!(rpc_error.code(), RpcError::no_opened_wallet().code());
}

#[tokio::test(flavor = "multi_thread")]
async fn send_to_address_rejects_invalid_asset_id() {
    let password = test_passphrase();
    let (path, _keypair, _address) = create_wallet_file(password).await;
    let system = test_system();
    let server = RpcServer::new(system, authenticated_config());
    let handlers = RpcServerWallet::register_handlers();
    let open_handler = find_handler(&handlers, "openwallet");
    let handler = find_handler(&handlers, "sendtoaddress");
    let close_handler = find_handler(&handlers, "closewallet");

    let params = [
        Value::String(path.clone()),
        Value::String(password.to_string()),
    ];
    (open_handler.callback())(&server, &params).expect("open wallet");

    let address =
        WalletHelper::to_address(&UInt160::zero(), server.system().settings().address_version);
    let params = [
        Value::String("NotAnAssetId".to_string()),
        Value::String(address),
        Value::String("1".to_string()),
    ];

    let err = (handler.callback())(&server, &params).expect_err("invalid asset");
    let rpc_error: RpcError = err.into();
    assert_eq!(rpc_error.code(), RpcError::invalid_params().code());

    let result = (close_handler.callback())(&server, &[]).expect("close wallet");
    assert_eq!(result.as_bool(), Some(true));

    fs::remove_file(path).ok();
}

#[tokio::test(flavor = "multi_thread")]
async fn send_to_address_rejects_invalid_to_address() {
    let password = test_passphrase();
    let (path, _keypair, _address) = create_wallet_file(password).await;
    let system = test_system();
    let server = RpcServer::new(system, authenticated_config());
    let handlers = RpcServerWallet::register_handlers();
    let open_handler = find_handler(&handlers, "openwallet");
    let handler = find_handler(&handlers, "sendtoaddress");
    let close_handler = find_handler(&handlers, "closewallet");

    let params = [
        Value::String(path.clone()),
        Value::String(password.to_string()),
    ];
    (open_handler.callback())(&server, &params).expect("open wallet");

    let asset = GasToken::new().hash().to_string();
    let params = [
        Value::String(asset),
        Value::String("NotAnAddress".to_string()),
        Value::String("1".to_string()),
    ];

    let err = (handler.callback())(&server, &params).expect_err("invalid address");
    let rpc_error: RpcError = err.into();
    assert_eq!(rpc_error.code(), RpcError::invalid_params().code());

    let result = (close_handler.callback())(&server, &[]).expect("close wallet");
    assert_eq!(result.as_bool(), Some(true));

    fs::remove_file(path).ok();
}

#[tokio::test(flavor = "multi_thread")]
async fn send_to_address_rejects_non_positive_amount() {
    let password = test_passphrase();
    let (path, _keypair, address) = create_wallet_file(password).await;
    let system = test_system();
    let server = RpcServer::new(system, authenticated_config());
    let handlers = RpcServerWallet::register_handlers();
    let open_handler = find_handler(&handlers, "openwallet");
    let handler = find_handler(&handlers, "sendtoaddress");
    let close_handler = find_handler(&handlers, "closewallet");

    let params = [
        Value::String(path.clone()),
        Value::String(password.to_string()),
    ];
    (open_handler.callback())(&server, &params).expect("open wallet");

    let asset = GasToken::new().hash().to_string();
    for amount in ["-1", "0"] {
        let params = [
            Value::String(asset.clone()),
            Value::String(address.clone()),
            Value::String(amount.to_string()),
        ];
        let err = (handler.callback())(&server, &params).expect_err("invalid amount");
        let rpc_error: RpcError = err.into();
        assert_eq!(rpc_error.code(), RpcError::invalid_params().code());
    }

    let result = (close_handler.callback())(&server, &[]).expect("close wallet");
    assert_eq!(result.as_bool(), Some(true));

    fs::remove_file(path).ok();
}

#[tokio::test(flavor = "multi_thread")]
async fn send_to_address_reports_invalid_operation_on_insufficient_funds() {
    let password = test_passphrase();
    let (path, _keypair, address) = create_wallet_file(password).await;
    let system = test_system();
    let server = RpcServer::new(system, authenticated_config());
    let handlers = RpcServerWallet::register_handlers();
    let open_handler = find_handler(&handlers, "openwallet");
    let handler = find_handler(&handlers, "sendtoaddress");
    let close_handler = find_handler(&handlers, "closewallet");

    let params = [
        Value::String(path.clone()),
        Value::String(password.to_string()),
    ];
    (open_handler.callback())(&server, &params).expect("open wallet");

    let asset = GasToken::new().hash().to_string();
    let params = [
        Value::String(asset),
        Value::String(address),
        Value::String("100000000000000000".to_string()),
    ];
    let err = (handler.callback())(&server, &params).expect_err("insufficient funds");
    assert_eq!(err.code(), INVALID_OPERATION_HRESULT);

    let result = (close_handler.callback())(&server, &[]).expect("close wallet");
    assert_eq!(result.as_bool(), Some(true));

    fs::remove_file(path).ok();
}

#[test]
fn send_many_requires_wallet() {
    let server = make_authenticated_server();
    let handlers = RpcServerWallet::register_handlers();
    let handler = find_handler(&handlers, "sendmany");
    let address =
        WalletHelper::to_address(&UInt160::zero(), server.system().settings().address_version);
    let asset = GasToken::new().hash().to_string();
    let outputs = json!([{
        "asset": asset,
        "value": "1",
        "address": address.clone()
    }]);
    let params = [Value::String(address), outputs];

    let err = (handler.callback())(&server, &params).expect_err("no wallet");
    let rpc_error: RpcError = err.into();
    assert_eq!(rpc_error.code(), RpcError::no_opened_wallet().code());
}

#[tokio::test(flavor = "multi_thread")]
async fn send_many_rejects_invalid_from() {
    let password = test_passphrase();
    let (path, _keypair, _address) = create_wallet_file(password).await;
    let system = test_system();
    let server = RpcServer::new(system, authenticated_config());
    let handlers = RpcServerWallet::register_handlers();
    let open_handler = find_handler(&handlers, "openwallet");
    let handler = find_handler(&handlers, "sendmany");
    let close_handler = find_handler(&handlers, "closewallet");

    let params = [
        Value::String(path.clone()),
        Value::String(password.to_string()),
    ];
    (open_handler.callback())(&server, &params).expect("open wallet");

    let asset = GasToken::new().hash().to_string();
    let outputs = json!([{
        "asset": asset,
        "value": "1",
        "address": WalletHelper::to_address(
            &UInt160::zero(),
            server.system().settings().address_version,
        )
    }]);
    let params = [Value::String("NotAnAddress".to_string()), outputs];

    let err = (handler.callback())(&server, &params).expect_err("invalid from");
    let rpc_error: RpcError = err.into();
    assert_eq!(rpc_error.code(), RpcError::invalid_params().code());

    let result = (close_handler.callback())(&server, &[]).expect("close wallet");
    assert_eq!(result.as_bool(), Some(true));

    fs::remove_file(path).ok();
}

#[tokio::test(flavor = "multi_thread")]
async fn send_many_rejects_empty_outputs() {
    let password = test_passphrase();
    let (path, _keypair, address) = create_wallet_file(password).await;
    let system = test_system();
    let server = RpcServer::new(system, authenticated_config());
    let handlers = RpcServerWallet::register_handlers();
    let open_handler = find_handler(&handlers, "openwallet");
    let handler = find_handler(&handlers, "sendmany");
    let close_handler = find_handler(&handlers, "closewallet");

    let params = [
        Value::String(path.clone()),
        Value::String(password.to_string()),
    ];
    (open_handler.callback())(&server, &params).expect("open wallet");

    let params = [Value::String(address), Value::Array(vec![])];
    let err = (handler.callback())(&server, &params).expect_err("empty outputs");
    let rpc_error: RpcError = err.into();
    assert_eq!(rpc_error.code(), RpcError::invalid_params().code());
    assert!(
        rpc_error
            .data()
            .unwrap_or_default()
            .contains("Argument 'to' can't be empty"),
        "unexpected error message: {:?}",
        rpc_error.data()
    );

    let result = (close_handler.callback())(&server, &[]).expect("close wallet");
    assert_eq!(result.as_bool(), Some(true));

    fs::remove_file(path).ok();
}

#[tokio::test(flavor = "multi_thread")]
async fn send_many_rejects_invalid_outputs_type() {
    let password = test_passphrase();
    let (path, _keypair, address) = create_wallet_file(password).await;
    let system = test_system();
    let server = RpcServer::new(system, authenticated_config());
    let handlers = RpcServerWallet::register_handlers();
    let open_handler = find_handler(&handlers, "openwallet");
    let handler = find_handler(&handlers, "sendmany");
    let close_handler = find_handler(&handlers, "closewallet");

    let params = [
        Value::String(path.clone()),
        Value::String(password.to_string()),
    ];
    (open_handler.callback())(&server, &params).expect("open wallet");

    let params = [
        Value::String(address),
        Value::String("not-an-array".to_string()),
    ];
    let err = (handler.callback())(&server, &params).expect_err("invalid outputs");
    let rpc_error: RpcError = err.into();
    assert_eq!(rpc_error.code(), RpcError::invalid_params().code());
    assert!(
        rpc_error
            .data()
            .unwrap_or_default()
            .contains("Invalid 'to' parameter"),
        "unexpected error message: {:?}",
        rpc_error.data()
    );

    let result = (close_handler.callback())(&server, &[]).expect("close wallet");
    assert_eq!(result.as_bool(), Some(true));

    fs::remove_file(path).ok();
}

#[tokio::test(flavor = "multi_thread")]
async fn send_many_rejects_non_positive_amount() {
    let password = test_passphrase();
    let (path, _keypair, address) = create_wallet_file(password).await;
    let system = test_system();
    let server = RpcServer::new(system, authenticated_config());
    let handlers = RpcServerWallet::register_handlers();
    let open_handler = find_handler(&handlers, "openwallet");
    let handler = find_handler(&handlers, "sendmany");
    let close_handler = find_handler(&handlers, "closewallet");

    let params = [
        Value::String(path.clone()),
        Value::String(password.to_string()),
    ];
    (open_handler.callback())(&server, &params).expect("open wallet");

    let asset_id = GasToken::new().hash();
    let asset = asset_id.to_string();
    for amount in ["-1", "0"] {
        let outputs = json!([{
            "asset": asset.clone(),
            "value": amount,
            "address": address.clone()
        }]);
        let params = [Value::String(address.clone()), outputs];
        let err = (handler.callback())(&server, &params).expect_err("invalid amount");
        let rpc_error: RpcError = err.into();
        assert_eq!(rpc_error.code(), RpcError::invalid_params().code());
        assert!(
            rpc_error
                .data()
                .unwrap_or_default()
                .contains(&format!("Amount of '{asset_id}' can't be negative.")),
            "unexpected error message: {:?}",
            rpc_error.data()
        );
    }

    let result = (close_handler.callback())(&server, &[]).expect("close wallet");
    assert_eq!(result.as_bool(), Some(true));

    fs::remove_file(path).ok();
}

#[tokio::test(flavor = "multi_thread")]
async fn send_many_returns_transaction_json() {
    let password = test_passphrase();
    let (path, keypair, address) = create_wallet_file(password).await;
    let system = test_system();
    let server = RpcServer::new(system.clone(), authenticated_config());
    let handlers = RpcServerWallet::register_handlers();
    let open_handler = find_handler(&handlers, "openwallet");
    let handler = find_handler(&handlers, "sendmany");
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
    let outputs = json!([{
        "asset": asset,
        "value": "1",
        "address": address.clone()
    }]);
    let params = [Value::String(address.clone()), outputs];
    let result =
        tokio::task::block_in_place(|| (handler.callback())(&server, &params)).expect("sendmany");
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
async fn send_many_reports_invalid_operation_on_insufficient_funds() {
    let password = test_passphrase();
    let (path, _keypair, address) = create_wallet_file(password).await;
    let system = test_system();
    let server = RpcServer::new(system, authenticated_config());
    let handlers = RpcServerWallet::register_handlers();
    let open_handler = find_handler(&handlers, "openwallet");
    let handler = find_handler(&handlers, "sendmany");
    let close_handler = find_handler(&handlers, "closewallet");

    let params = [
        Value::String(path.clone()),
        Value::String(password.to_string()),
    ];
    (open_handler.callback())(&server, &params).expect("open wallet");

    let outputs = json!([{
        "asset": GasToken::new().hash().to_string(),
        "value": "100000000000000000",
        "address": address.clone()
    }]);
    let params = [Value::String(address), outputs];
    let err = (handler.callback())(&server, &params).expect_err("insufficient funds");
    assert_eq!(err.code(), INVALID_OPERATION_HRESULT);

    let result = (close_handler.callback())(&server, &[]).expect("close wallet");
    assert_eq!(result.as_bool(), Some(true));

    fs::remove_file(path).ok();
}

#[test]
fn calculate_network_fee_requires_payload() {
    let server = make_authenticated_server();
    let handlers = RpcServerWallet::register_handlers();
    let handler = find_handler(&handlers, "calculatenetworkfee");

    let err = (handler.callback())(&server, &[]).expect_err("missing payload");
    let rpc_error: RpcError = err.into();
    assert_eq!(rpc_error.code(), RpcError::invalid_params().code());
}

#[test]
fn await_wallet_future_supports_current_thread_runtime() {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("current-thread runtime");

    let result = runtime.block_on(async {
        RpcServerWallet::await_wallet_future(async { Ok::<i32, WalletError>(7) })
    });

    assert_eq!(result.expect("await_wallet_future result"), 7);
}

#[test]
fn calculate_network_fee_returns_network_fee() {
    let server = make_authenticated_server();
    let handlers = RpcServerWallet::register_handlers();
    let handler = find_handler(&handlers, "calculatenetworkfee");

    let settings = ProtocolSettings::default();
    let keypair = KeyPair::from_private_key(&[0x66u8; 32]).expect("keypair");
    let tx =
        build_signed_transaction_custom(&settings, &keypair, 1, 0, 0, vec![OpCode::PUSH1.byte()]);
    let payload = Base64::encode(tx.to_bytes());

    let params = [Value::String(payload)];
    let result = (handler.callback())(&server, &params).expect("network fee");
    let obj = result.as_object().expect("network fee object");
    let fee = obj
        .get("networkfee")
        .and_then(Value::as_str)
        .expect("network fee");
    assert!(fee.parse::<i64>().is_ok());
}

#[test]
fn calculate_network_fee_rejects_invalid_payload() {
    let server = make_authenticated_server();
    let handlers = RpcServerWallet::register_handlers();
    let handler = find_handler(&handlers, "calculatenetworkfee");
    let params = [Value::String("invalid_base64".to_string())];

    let err = (handler.callback())(&server, &params).expect_err("invalid payload");
    let rpc_error: RpcError = err.into();
    assert_eq!(rpc_error.code(), RpcError::invalid_params().code());
}

#[test]
fn calculate_network_fee_rejects_invalid_transaction_bytes() {
    let server = make_authenticated_server();
    let handlers = RpcServerWallet::register_handlers();
    let handler = find_handler(&handlers, "calculatenetworkfee");

    let payload = Base64::encode([0x01u8, 0x02, 0x03]);
    let params = [Value::String(payload)];
    let err = (handler.callback())(&server, &params).expect_err("invalid tx bytes");
    let rpc_error: RpcError = err.into();
    assert_eq!(rpc_error.code(), RpcError::invalid_params().code());
}

#[tokio::test(flavor = "multi_thread")]
async fn calculate_network_fee_succeeds_without_auth_or_wallet() {
    let server = RpcServer::new(test_system(), RpcServerConfig::default());
    let handlers = RpcServerWallet::register_handlers();
    let handler = find_handler(&handlers, "calculatenetworkfee");
    assert!(!handler.descriptor().requires_auth());

    let settings = ProtocolSettings::default();
    let keypair = KeyPair::from_private_key(&[0x66u8; 32]).expect("keypair");
    let tx =
        build_signed_transaction_custom(&settings, &keypair, 1, 0, 0, vec![OpCode::PUSH1.byte()]);
    let payload = Base64::encode(tx.to_bytes());
    let result = (handler.callback())(&server, &[Value::String(payload)])
        .expect("public calculatenetworkfee");
    let fee = result
        .get("networkfee")
        .and_then(Value::as_str)
        .expect("networkfee string");
    assert!(fee.parse::<i64>().is_ok_and(|value| value > 0));
}

#[tokio::test(flavor = "multi_thread")]
async fn get_wallet_balance_skips_locked_and_watch_only_while_unclaimed_gas_includes_all() {
    let password = test_passphrase();
    let (path, keypair, _address) = create_wallet_file(password).await;

    let system = test_system();
    let server = RpcServer::new(system, authenticated_config());
    let handlers = RpcServerWallet::register_handlers();
    let open_handler = find_handler(&handlers, "openwallet");
    let balance_handler = find_handler(&handlers, "getwalletbalance");
    let unclaimed_handler = find_handler(&handlers, "getwalletunclaimedgas");

    (open_handler.callback())(
        &server,
        &[
            Value::String(path.clone()),
            Value::String(password.to_string()),
        ],
    )
    .expect("open wallet");

    let watch_hash = UInt160::from([0x77; 20]);
    server
        .wallet()
        .expect("opened wallet")
        .create_account_watch_only(watch_hash)
        .expect("watch-only account");

    let mut store = server.system().context().store_snapshot_cache();
    mint_gas(
        &mut store,
        server.system().settings(),
        keypair.get_script_hash(),
        BigInt::from(123_0000_0000i64),
    );
    mint_gas(
        &mut store,
        server.system().settings(),
        watch_hash,
        BigInt::from(999_0000_0000i64),
    );
    for (account, neo_amount) in [
        (keypair.get_script_hash(), 1_000_000i64),
        (watch_hash, 2_000_000i64),
    ] {
        let mut key_bytes = Vec::with_capacity(1 + 20);
        key_bytes.push(neo_native_contracts::native::PREFIX_ACCOUNT);
        key_bytes.extend_from_slice(&account.to_bytes());
        let state = neo_vm::StackValue::Struct(vec![
            neo_vm::StackValue::BigInteger(BigInt::from(neo_amount).to_signed_bytes_le()),
            neo_vm::StackValue::Integer(0),
            neo_vm::StackValue::Null,
            neo_vm::StackValue::BigInteger(Vec::new()),
        ]);
        let bytes = neo_vm::BinarySerializer::serialize_stack_value(
            &state,
            &neo_vm::ExecutionEngineLimits::default(),
        )
        .expect("serialize neo account");
        let neo_id = NeoToken::new().id();
        store.add(
            StorageKey::new(neo_id, key_bytes),
            StorageItem::from_bytes(bytes),
        );
    }
    store.commit();

    let gas_hash = GasToken::new().hash().to_string();
    let neo_hash = NeoToken::new().hash().to_string();

    // Unlocked keyed account is counted; watch-only account is excluded.
    let gas_unlocked = (balance_handler.callback())(&server, &[Value::String(gas_hash.clone())])
        .expect("gas balance");
    assert_eq!(
        gas_unlocked.get("balance").and_then(Value::as_str),
        Some("12300000000")
    );
    let neo_unlocked = (balance_handler.callback())(&server, &[Value::String(neo_hash.clone())])
        .expect("neo balance");
    assert_eq!(
        neo_unlocked.get("balance").and_then(Value::as_str),
        Some("1000000")
    );
    // C# `RpcServer.Wallet.GetWalletUnclaimedGas`: sums all wallet accounts
    // (including watch-only and locked accounts), whereas `getwalletbalance`
    // only sums spendable (unlocked, keyed) accounts.
    let unclaimed_all = (unclaimed_handler.callback())(&server, &[]).expect("unclaimed gas");
    let unclaimed_all_num = unclaimed_all
        .as_str()
        .and_then(|s| s.parse::<u128>().ok())
        .expect("numeric unclaimed gas");
    assert!(
        unclaimed_all_num > 0,
        "NEO holders should report positive unclaimed GAS, got {unclaimed_all:?}"
    );

    // Locking the wallet excludes locked accounts from balance, NOT from unclaimed GAS.
    server.wallet().expect("opened wallet").lock();

    let gas_locked =
        (balance_handler.callback())(&server, &[Value::String(gas_hash)]).expect("locked gas");
    assert_eq!(gas_locked.get("balance").and_then(Value::as_str), Some("0"));
    let neo_locked =
        (balance_handler.callback())(&server, &[Value::String(neo_hash)]).expect("locked neo");
    assert_eq!(neo_locked.get("balance").and_then(Value::as_str), Some("0"));
    let unclaimed_locked = (unclaimed_handler.callback())(&server, &[]).expect("locked unclaimed");
    assert_eq!(unclaimed_locked.as_str(), unclaimed_all.as_str());

    fs::remove_file(path).ok();
}

#[tokio::test(flavor = "multi_thread")]
async fn wallet_transfers_reject_fractional_decimal_amounts() {
    let password = test_passphrase();
    let (path, _keypair, address) = create_wallet_file(password).await;
    let system = test_system();
    let server = RpcServer::new(system, authenticated_config());
    let handlers = RpcServerWallet::register_handlers();
    let open_handler = find_handler(&handlers, "openwallet");
    let sendfrom_handler = find_handler(&handlers, "sendfrom");
    let sendtoaddress_handler = find_handler(&handlers, "sendtoaddress");
    let sendmany_handler = find_handler(&handlers, "sendmany");
    let close_handler = find_handler(&handlers, "closewallet");

    (open_handler.callback())(
        &server,
        &[
            Value::String(path.clone()),
            Value::String(password.to_string()),
        ],
    )
    .expect("open wallet");

    let asset = GasToken::new().hash().to_string();
    let err = (sendfrom_handler.callback())(
        &server,
        &[
            Value::String(asset.clone()),
            Value::String(address.clone()),
            Value::String(address.clone()),
            Value::String("1.5".to_string()),
        ],
    )
    .expect_err("sendfrom fractional amount");
    assert_eq!(
        RpcError::from(err).code(),
        RpcError::invalid_params().code()
    );

    let err = (sendtoaddress_handler.callback())(
        &server,
        &[
            Value::String(asset.clone()),
            Value::String(address.clone()),
            Value::String("1.5".to_string()),
        ],
    )
    .expect_err("sendtoaddress fractional amount");
    assert_eq!(
        RpcError::from(err).code(),
        RpcError::invalid_params().code()
    );

    let err = (sendmany_handler.callback())(
        &server,
        &[
            Value::String(address.clone()),
            json!([{ "asset": asset, "value": "1.5", "address": address }]),
        ],
    )
    .expect_err("sendmany fractional amount");
    assert_eq!(
        RpcError::from(err).code(),
        RpcError::invalid_params().code()
    );

    let result = (close_handler.callback())(&server, &[]).expect("close wallet");
    assert_eq!(result.as_bool(), Some(true));
    fs::remove_file(path).ok();
}
