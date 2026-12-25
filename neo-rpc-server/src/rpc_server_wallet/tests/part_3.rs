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
    let rpc_error: RpcError = err;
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
    let rpc_error: RpcError = err;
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
    let rpc_error: RpcError = err;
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
        let rpc_error: RpcError = err;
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
    assert_eq!(err.code(), RpcError::internal_server_error().code());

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
    let rpc_error: RpcError = err;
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
    let rpc_error: RpcError = err;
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
    let rpc_error: RpcError = err;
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
    let rpc_error: RpcError = err;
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
        let rpc_error: RpcError = err;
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
    assert_eq!(err.code(), RpcError::internal_server_error().code());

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
    let rpc_error: RpcError = err;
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
    let rpc_error: RpcError = err;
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
    let rpc_error: RpcError = err;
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
async fn calculate_network_fee_matches_csharp_v3116_errors_budget_and_empty_witness() {
    use neo_execution::contract_state::{ContractState, NefFile};
    use neo_execution::helper::Helper as ContractHelper;
    use neo_execution::manifest::{
        ContractAbi, ContractManifest, ContractMethodDescriptor, ContractParameterDefinition,
    };
    use neo_execution::native::{ContractManagement, CryptoLib, NativeContract};
    use neo_primitives::codec::{BinaryWriter, Serializable};
    use neo_primitives::{CallFlags, ContractParameterType};
    use neo_storage::{StorageItem, StorageKey};
    use neo_vm::ScriptBuilder;

    let mut settings = ProtocolSettings::mainnet();
    settings.seed_list.clear();
    let system = neo_system::NeoSystem::new(settings, None, None).expect("mainnet test system");
    let sender = UInt160::from([0x22u8; 20]);

    let deploy = |store: &mut neo_storage::persistence::StoreCache,
                  id: i32,
                  name: &str,
                  script: Vec<u8>,
                  methods: Vec<ContractMethodDescriptor>|
     -> ContractState {
        let nef = NefFile::new("r104-test".to_string(), script);
        let hash = ContractHelper::get_contract_hash(&sender, nef.checksum, name);
        let mut manifest = ContractManifest::new(name.to_string());
        manifest.abi = ContractAbi::new(methods, Vec::new());
        let cs = ContractState::new(id, hash, nef, manifest);
        let mut w = BinaryWriter::new();
        cs.serialize(&mut w).expect("serialize");
        let mut key_hash = vec![8u8];
        key_hash.extend_from_slice(&cs.hash.to_bytes());
        store.add(
            StorageKey::new(ContractManagement::ID, key_hash),
            StorageItem::from_bytes(w.into_bytes()),
        );
        cs
    };

    let build_sha_loop = |iters: i64| -> Vec<u8> {
        let mut sb = ScriptBuilder::new();
        sb.emit_push_int(iters);
        let head = sb.len();
        sb.emit_opcode(OpCode::DEC);
        sb.emit_push(&[0u8; 32]);
        sb.emit_push_int(1);
        sb.emit_opcode(OpCode::PACK);
        sb.emit_push_int(CallFlags::READ_ONLY.bits() as i64);
        sb.emit_push(b"sha256");
        sb.emit_push(&CryptoLib::new().hash().to_bytes());
        sb.emit_syscall("System.Contract.Call").expect("call");
        sb.emit_opcode(OpCode::DROP);
        sb.emit_opcode(OpCode::DUP);
        let offset = (head as isize - sb.len() as isize) as i32;
        sb.emit_opcode(OpCode::JMPIF_L);
        sb.emit_raw(&offset.to_le_bytes());
        sb.emit_opcode(OpCode::DROP);
        sb.emit_push_bool(true);
        sb.emit_opcode(OpCode::RET);
        sb.into_array()
    };

    let (arg_contract, mid_gas_contract, over20_contract) = {
        let mut store = system.store_cache();
        let arg_contract = deploy(
            &mut store,
            401,
            "ArgVerify1",
            vec![OpCode::RET.byte()],
            vec![
                ContractMethodDescriptor::new(
                    "verify".into(),
                    vec![
                        ContractParameterDefinition::new(
                            "flag".into(),
                            ContractParameterType::Boolean,
                        )
                        .unwrap(),
                    ],
                    ContractParameterType::Boolean,
                    0,
                    true,
                )
                .unwrap(),
            ],
        );
        let mid_gas_contract = deploy(
            &mut store,
            402,
            "MidGas",
            build_sha_loop(20),
            vec![
                ContractMethodDescriptor::new(
                    "verify".into(),
                    vec![],
                    ContractParameterType::Boolean,
                    0,
                    true,
                )
                .unwrap(),
            ],
        );
        let over20_contract = deploy(
            &mut store,
            403,
            "Over20Gas",
            build_sha_loop(1050),
            vec![
                ContractMethodDescriptor::new(
                    "verify".into(),
                    vec![],
                    ContractParameterType::Boolean,
                    0,
                    true,
                )
                .unwrap(),
            ],
        );
        store.commit();
        (arg_contract, mid_gas_contract, over20_contract)
    };

    let server = RpcServer::new(
        Arc::clone(&system),
        RpcServerConfig {
            max_gas_invoke: 5_000_000,
            ..RpcServerConfig::default()
        },
    );
    let handlers = RpcServerWallet::register_handlers();
    let handler = find_handler(&handlers, "calculatenetworkfee");

    // Parameter binding matches C# ParameterConverter.ToBytes + "Invalid tx.".
    let err = (handler.callback())(&server, &[]).unwrap_err();
    assert_eq!(err.code(), -32602);
    assert_eq!(err.data(), Some("Required parameter 'tx' is missing"));

    let err = (handler.callback())(&server, &[json!(123)]).unwrap_err();
    assert_eq!(err.code(), -32602);
    assert_eq!(err.data(), Some("Invalid base64-encoded bytes: 123"));

    let err = (handler.callback())(&server, &[json!("!!!")]).unwrap_err();
    assert_eq!(err.code(), -32602);
    assert_eq!(err.data(), Some("Invalid Base64-encoded bytes: \"!!!\""));

    let err = (handler.callback())(&server, &[json!(Base64::encode([0u8, 1, 2]))]).unwrap_err();
    assert_eq!(err.code(), -32602);
    assert_eq!(err.data(), Some("Invalid tx."));

    let make_contract_tx = |account: UInt160| -> String {
        let mut tx = Transaction::new();
        tx.set_nonce(42);
        tx.set_valid_until_block(100);
        tx.set_script(vec![OpCode::RET.byte()]);
        tx.set_signers(vec![Signer::new(account, WitnessScope::CALLED_BY_ENTRY)]);
        tx.set_witnesses(vec![Witness::empty()]);
        Base64::encode(tx.to_bytes())
    };

    // Present empty witness on deserialized tx does not synthesize placeholder args (53,000 datoshi).
    let arg_res =
        (handler.callback())(&server, &[json!(make_contract_tx(arg_contract.hash))]).unwrap();
    assert_eq!(arg_res["networkfee"], "53000");

    // Uses 20 GAS TestModeGas (succeeds above 0.05 GAS max_gas_invoke).
    let mid_res =
        (handler.callback())(&server, &[json!(make_contract_tx(mid_gas_contract.hash))]).unwrap();
    assert_eq!(mid_res["networkfee"], "40625720");

    // Exceeding 20 GAS or missing contract returns C# -32603 InternalServerError.
    let over_err = (handler.callback())(&server, &[json!(make_contract_tx(over20_contract.hash))])
        .unwrap_err();
    assert_eq!(over_err.code(), -32603);
    assert_eq!(over_err.data(), Some("Insufficient GAS."));

    let missing_err =
        (handler.callback())(&server, &[json!(make_contract_tx(sender))]).unwrap_err();
    assert_eq!(missing_err.code(), -32603);
}

#[tokio::test(flavor = "multi_thread")]
async fn get_wallet_balance_includes_locked_and_skips_watch_only_while_unclaimed_gas_includes_all()
{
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
        key_bytes.push(neo_execution::native::PREFIX_ACCOUNT);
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

    // Non-watch-only account is counted; watch-only account is excluded.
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
    // (including watch-only and locked accounts).
    let unclaimed_all = (unclaimed_handler.callback())(&server, &[]).expect("unclaimed gas");
    let unclaimed_all_num = unclaimed_all
        .as_str()
        .and_then(|s| s.parse::<u128>().ok())
        .expect("numeric unclaimed gas");
    assert!(
        unclaimed_all_num > 0,
        "NEO holders should report positive unclaimed GAS, got {unclaimed_all:?}"
    );

    // C# `Wallet.GetAvailable` (`Wallet.cs:327`) filters `!p.WatchOnly`
    // (`Contract != null`), so locking the wallet still includes non-watch-only
    // accounts in `getwalletbalance` as well as `getwalletunclaimedgas`.
    server.wallet().expect("opened wallet").lock();

    let gas_locked =
        (balance_handler.callback())(&server, &[Value::String(gas_hash)]).expect("locked gas");
    assert_eq!(
        gas_locked.get("balance").and_then(Value::as_str),
        Some("12300000000")
    );
    let neo_locked =
        (balance_handler.callback())(&server, &[Value::String(neo_hash)]).expect("locked neo");
    assert_eq!(
        neo_locked.get("balance").and_then(Value::as_str),
        Some("1000000")
    );
    let unclaimed_locked = (unclaimed_handler.callback())(&server, &[]).expect("locked unclaimed");
    assert_eq!(unclaimed_locked.as_str(), unclaimed_all.as_str());

    fs::remove_file(path).ok();
}

#[tokio::test(flavor = "multi_thread")]
async fn get_wallet_balance_custom_nep17_decimals_corrupt_and_tip_edges() {
    use neo_execution::contract_state::{ContractState, NefFile};
    use neo_execution::helper::Helper as ContractHelper;
    use neo_execution::manifest::{
        ContractAbi, ContractManifest, ContractMethodDescriptor, ContractParameterDefinition,
    };
    use neo_execution::native::{ContractManagement, LedgerContract};
    use neo_primitives::ContractParameterType;
    use neo_primitives::codec::{BinaryWriter, Serializable};
    use neo_vm::{BinarySerializer, ExecutionEngineLimits, StackValue};

    let password = test_passphrase();
    let (path, keypair, _address) = create_wallet_file(password).await;
    let system = test_system();
    let server = RpcServer::new(system, authenticated_config());
    let handlers = RpcServerWallet::register_handlers();
    let open_handler = find_handler(&handlers, "openwallet");
    let balance_handler = find_handler(&handlers, "getwalletbalance");
    let unclaimed_handler = find_handler(&handlers, "getwalletunclaimedgas");

    // Parameter binding happens before wallet-open check.
    let err = (balance_handler.callback())(&server, &[]).expect_err("missing assetId");
    assert_eq!(err.code(), RpcError::invalid_params().code());
    assert_eq!(err.data(), Some("Required parameter 'assetId' is missing"));
    let err = (balance_handler.callback())(&server, &[json!(123)]).expect_err("numeric assetId");
    assert_eq!(err.code(), RpcError::invalid_params().code());
    assert_eq!(err.data(), Some("Invalid UInt160: 123"));

    (open_handler.callback())(
        &server,
        &[
            Value::String(path.clone()),
            Value::String(password.to_string()),
        ],
    )
    .expect("open wallet");

    let deploy = |store: &mut neo_storage::persistence::StoreCache,
                  id: i32,
                  name: &str,
                  script: Vec<u8>,
                  bal_off: i32,
                  dec_off: i32| {
        let nef = NefFile::new("test".to_string(), script);
        let hash =
            ContractHelper::get_contract_hash(&keypair.get_script_hash(), nef.checksum, name);
        let mut manifest = ContractManifest::new(name.to_string());
        manifest.abi = ContractAbi::new(
            vec![
                ContractMethodDescriptor::new(
                    "balanceOf".to_string(),
                    vec![
                        ContractParameterDefinition::new(
                            "account".to_string(),
                            ContractParameterType::Hash160,
                        )
                        .unwrap(),
                    ],
                    ContractParameterType::Integer,
                    bal_off,
                    true,
                )
                .unwrap(),
                ContractMethodDescriptor::new(
                    "decimals".to_string(),
                    vec![],
                    ContractParameterType::Integer,
                    dec_off,
                    true,
                )
                .unwrap(),
            ],
            vec![],
        );
        manifest.supported_standards = vec!["NEP-17".to_string()];
        let cs = ContractState::new(id, hash, nef, manifest);
        let mut w = BinaryWriter::new();
        cs.serialize(&mut w).unwrap();
        let mut key = vec![8u8];
        key.extend_from_slice(&hash.to_bytes());
        store.add(
            StorageKey::new(ContractManagement::ID, key),
            StorageItem::from_bytes(w.into_bytes()),
        );
        hash
    };

    // Custom NEP-17 returning 125 and decimals=8
    let mut sb_ok = neo_vm::ScriptBuilder::new();
    let bal_ok = sb_ok.len() as i32;
    sb_ok.emit_opcode(OpCode::DROP);
    sb_ok.emit_push_int(125);
    sb_ok.emit_opcode(OpCode::RET);
    let dec_ok = sb_ok.len() as i32;
    sb_ok.emit_push_int(8);
    sb_ok.emit_opcode(OpCode::RET);

    // Custom NEP-17 reading persisting block timestamp
    let mut sb_time = neo_vm::ScriptBuilder::new();
    let bal_time = sb_time.len() as i32;
    sb_time.emit_opcode(OpCode::DROP);
    sb_time.emit_syscall("System.Runtime.GetTime").unwrap();
    sb_time.emit_push_int(1000);
    sb_time.emit_opcode(OpCode::MOD);
    sb_time.emit_push_int(1);
    sb_time.emit_opcode(OpCode::ADD);
    sb_time.emit_opcode(OpCode::RET);
    let dec_time = sb_time.len() as i32;
    sb_time.emit_push_int(8);
    sb_time.emit_opcode(OpCode::RET);

    // Custom NEP-17 returning decimals=256 (overflows C# `(byte)decimals`)
    let mut sb_ovf = neo_vm::ScriptBuilder::new();
    let bal_ovf = sb_ovf.len() as i32;
    sb_ovf.emit_opcode(OpCode::DROP);
    sb_ovf.emit_push_int(10);
    sb_ovf.emit_opcode(OpCode::RET);
    let dec_ovf = sb_ovf.len() as i32;
    sb_ovf.emit_push_int(256);
    sb_ovf.emit_opcode(OpCode::RET);

    let (ok_hash, time_hash, ovf_hash) = {
        let mut store = server.system().context().store_snapshot_cache();
        let h1 = deploy(&mut store, 201, "OkTok", sb_ok.into_array(), bal_ok, dec_ok);
        let h2 = deploy(
            &mut store,
            202,
            "TimeTok",
            sb_time.into_array(),
            bal_time,
            dec_time,
        );
        let h3 = deploy(
            &mut store,
            203,
            "OvfTok",
            sb_ovf.into_array(),
            bal_ovf,
            dec_ovf,
        );
        // Corrupt GAS account state for wallet account: VM faults -> {"balance": "0"}
        store.update(
            StorageKey::create_with_uint160(
                GasToken::ID,
                neo_execution::native::PREFIX_ACCOUNT,
                &keypair.get_script_hash(),
            ),
            StorageItem::from_bytes(vec![0x41, 0x01, 0xFF]),
        );
        store.commit();
        (h1, h2, h3)
    };

    let res_ok = (balance_handler.callback())(&server, &[json!(ok_hash.to_string())])
        .expect("custom NEP-17 balance");
    assert_eq!(res_ok["balance"], "125");

    let res_time = (balance_handler.callback())(&server, &[json!(time_hash.to_string())])
        .expect("time-dependent NEP-17 balance");
    assert_ne!(res_time["balance"], "0");

    let err_ovf = (balance_handler.callback())(&server, &[json!(ovf_hash.to_string())])
        .expect_err("decimals=256 overflows byte cast");
    assert_eq!(err_ovf.code(), -32603);

    let res_corrupt =
        (balance_handler.callback())(&server, &[json!(GasToken::contract_hash().to_string())])
            .expect("corrupt native GAS falls back to VM fault -> 0");
    assert_eq!(res_corrupt["balance"], "0");

    // Tip = u32::MAX wraps end height to 0 -> unclaimed GAS is "0".
    {
        let mut store = server.system().context().store_snapshot_cache();
        let gen_hash = LedgerContract::new().current_hash(&store).unwrap();
        let val = BinarySerializer::serialize_stack_value(
            &StackValue::Struct(vec![
                StackValue::ByteString(gen_hash.to_bytes()),
                StackValue::Integer(i64::from(u32::MAX)),
            ]),
            &ExecutionEngineLimits::default(),
        )
        .unwrap();
        store.update(
            StorageKey::create(LedgerContract::ID, 12),
            StorageItem::from_bytes(val),
        );
        store.commit();
    }
    let wug_umax = (unclaimed_handler.callback())(&server, &[]).expect("umax unclaimed");
    assert_eq!(wug_umax, Value::String("0".to_string()));

    // Missing PREFIX_CURRENT_BLOCK -> -32603 on both wallet balance and unclaimed gas.
    {
        let mut store = server.system().context().store_snapshot_cache();
        store.delete(StorageKey::create(LedgerContract::ID, 12));
        store.commit();
    }
    assert_eq!(
        (balance_handler.callback())(&server, &[json!(NeoToken::contract_hash().to_string())])
            .unwrap_err()
            .code(),
        -32603
    );
    assert_eq!(
        (unclaimed_handler.callback())(&server, &[])
            .unwrap_err()
            .code(),
        -32603
    );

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
    assert_eq!(err.code(), RpcError::invalid_params().code());

    let err = (sendtoaddress_handler.callback())(
        &server,
        &[
            Value::String(asset.clone()),
            Value::String(address.clone()),
            Value::String("1.5".to_string()),
        ],
    )
    .expect_err("sendtoaddress fractional amount");
    assert_eq!(err.code(), RpcError::invalid_params().code());

    let err = (sendmany_handler.callback())(
        &server,
        &[
            Value::String(address.clone()),
            json!([{ "asset": asset, "value": "1.5", "address": address }]),
        ],
    )
    .expect_err("sendmany fractional amount");
    assert_eq!(err.code(), RpcError::invalid_params().code());

    let result = (close_handler.callback())(&server, &[]).expect("close wallet");
    assert_eq!(result.as_bool(), Some(true));
    fs::remove_file(path).ok();
}
