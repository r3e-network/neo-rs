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
fn signature_contract_pubkey_roundtrip() {
    let private_key = [1u8; 32];
    let public_key = Secp256r1Crypto::derive_public_key(&private_key).expect("pubkey");
    let script = ContractHelper::signature_redeem_script(&public_key);
    let recovered = signature_contract_pubkey(&script).expect("parse pubkey");
    assert_eq!(recovered, public_key);
}

#[test]
fn wallet_context_requires_m_of_n_multisig_signatures() {
    let keys: Vec<KeyPair> = (1u8..=3)
        .map(|seed| KeyPair::from_private_key(&[seed; 32]).expect("key"))
        .collect();
    let points: Vec<ECPoint> = keys
        .iter()
        .map(|key| key.get_public_key_point().expect("point"))
        .collect();
    // 2-of-3 contract: the threshold must come from the script's PUSH2 opcode.
    let contract = neo_execution::Contract::create_multi_sig_contract(2, &points);
    let mut tx = Transaction::new();
    tx.set_signers(vec![Signer::new(
        contract.script_hash(),
        WitnessScope::GLOBAL,
    )]);

    let mut authorizer = TransactionAuthorizer::new(
        tx,
        ProtocolSettings::default().network,
        AuthorizationLimits::new(ProtocolSettings::default().max_valid_until_block_increment),
    );
    authorizer
        .register_contract(&contract)
        .expect("multisig signer registered");
    assert!(
        !authorizer.is_complete(),
        "an unsigned contract stays pending"
    );

    let digest = b"wallet context multisig";
    fn add_signature(
        authorizer: &mut TransactionAuthorizer,
        contract: &neo_execution::Contract,
        key: &KeyPair,
        digest: &[u8],
    ) -> SignatureAddOutcome {
        authorizer
            .add_signature(
                &contract.script_hash(),
                AccountSignature::new(
                    key.compressed_public_key(),
                    key.sign(digest).expect("signature"),
                ),
            )
            .expect("signature accepted")
    }
    assert_eq!(
        add_signature(&mut authorizer, &contract, &keys[0], digest),
        SignatureAddOutcome::Added
    );
    assert!(
        !authorizer.is_complete(),
        "one of two required signatures must stay pending"
    );
    assert_eq!(
        add_signature(&mut authorizer, &contract, &keys[2], digest),
        SignatureAddOutcome::Added
    );
    assert!(authorizer.is_complete());

    let witnesses = authorizer.witnesses().expect("witnesses");
    assert_eq!(witnesses.len(), 1);
    let signatures: Vec<Vec<u8>> = witnesses[0]
        .invocation_script()
        .chunks(66)
        .map(|chunk| chunk[2..].to_vec())
        .collect();
    assert_eq!(signatures.len(), 2);
    let (_, script_keys) =
        ContractHelper::parse_multi_sig_contract(&contract.script).expect("canonical script");
    assert!(
        neo_execution::witness_verification::verify_witness_multi_signature(
            digest,
            &contract.script_hash(),
            2,
            &script_keys,
            &signatures
        )
        .expect("verifier must not fault")
    );

    let json = authorization_json(&authorizer, ProtocolSettings::default().network, None);
    let item = &json["items"][contract.script_hash().to_string()];
    assert!(json["data"].is_string());
    assert_eq!(
        item["signatures"].as_object().map(serde_json::Map::len),
        Some(2)
    );
    assert_eq!(item["parameters"].as_array().map(Vec::len), Some(2));
    assert!(item["parameters"][0]["value"].is_string());
    assert!(item["parameters"][1]["value"].is_string());
}

#[tokio::test]
async fn signer_runtime_rejects_missing_rpc_credentials() {
    let system = test_system();
    let mut server = RpcServer::new(system, RpcServerConfig::default());
    let signer_service = Arc::new(RecordingSignerService {
        private_key: [0x11u8; 32],
        expected_key_ref: KeyRef::new("rpc-hsm", "rpc-key-v2", 2),
        requests: Mutex::new(Vec::new()),
        resume_calls: AtomicUsize::new(0),
    });

    let error = server
        .set_signer_runtime(Some(RpcSignerRuntime {
            service: signer_service,
            default_provider: "wallet".to_string(),
            policy_version: "rpc-test-policy".to_string(),
            request_timeout: Duration::from_secs(5),
            key_resolver: Arc::new(SigningKeyResolver::default()),
            principal: "rpc-test".to_string(),
            tenant: "node-test".to_string(),
        }))
        .expect_err("unauthenticated server must reject protected signer runtime");

    assert!(error.contains("credentials"));
    assert!(server.signer_runtime().is_none());
}

#[tokio::test(flavor = "multi_thread")]
async fn rpc_uses_configured_non_default_key_after_finalizing_fee() {
    let password = test_passphrase();
    let (path, keypair, _) = create_wallet_file(password).await;
    let mut server = make_authenticated_server_with_max_fee(1_000_000_000);
    let signer_service = Arc::new(RecordingSignerService {
        private_key: [0x11u8; 32],
        expected_key_ref: KeyRef::new("rpc-hsm", "rpc-key-v2", 2),
        requests: Mutex::new(Vec::new()),
        resume_calls: AtomicUsize::new(0),
    });
    server
        .set_signer_runtime(Some(RpcSignerRuntime {
            service: signer_service.clone(),
            default_provider: "software-default".to_string(),
            policy_version: "rpc-test-policy".to_string(),
            request_timeout: Duration::from_secs(5),
            key_resolver: transaction_key_resolver(keypair.get_script_hash()),
            principal: "rpc-test".to_string(),
            tenant: "node-test".to_string(),
        }))
        .expect("authenticated RPC signer runtime");
    let handlers = RpcServerWallet::register_handlers();
    let open_handler = find_handler(&handlers, "openwallet");
    let close_handler = find_handler(&handlers, "closewallet");

    let mut store = server.system().context().store_snapshot_cache();
    mint_gas(
        &mut store,
        server.system().settings(),
        keypair.get_script_hash(),
        BigInt::from(50_0000_0000i64),
    );
    store.commit();
    (open_handler.callback())(
        &server,
        &[
            Value::String(path.clone()),
            Value::String(password.to_string()),
        ],
    )
    .expect("open wallet");

    let mut script = vec![OpCode::NOP.byte(); 1_100];
    script.push(OpCode::RET.byte());
    let tx = unsigned_wallet_transaction(&server, keypair.get_script_hash(), 1, script);
    let snapshot = server.system().store_cache();
    let snapshot_arc = Arc::new(snapshot.data_cache().clone());
    let wallet = server.wallet().expect("wallet");
    let finalized_fee =
        RpcServerWallet::prepare_transaction(&server, &wallet, tx.clone(), snapshot_arc.as_ref())
            .expect("prepare transaction")
            .transaction()
            .network_fee();
    assert!(
        finalized_fee > 1,
        "legacy large-transaction fee must be applied"
    );

    let preverify_calls = Arc::new(AtomicUsize::new(0));
    let preverify_calls_observer = Arc::clone(&preverify_calls);
    // v3.11.2 recalibrated witness costs: the Huyao signature contract cost is
    // 69,911 datoshi (Helper.SignatureContractCost via StaticCoefficients and
    // CHECK_SIG_PRICE_SINCE_HUYAO), so the post-fee-per-byte remainder
    // (1,361,000 - 1,261 * 1,000 = 100,000) now covers verification and the
    // relay succeeds instead of faulting with InsufficientFunds.
    let relayed = tokio::task::block_in_place(|| {
        RpcServerWallet::sign_and_relay_with_observers(
            &server,
            &wallet,
            tx,
            snapshot_arc,
            || {},
            move || {
                preverify_calls_observer.fetch_add(1, Ordering::SeqCst);
            },
        )
    })
    .expect("relay must succeed under the v3.11.2 fee schedule");
    assert!(
        relayed["hash"]
            .as_str()
            .is_some_and(|hash| hash.starts_with("0x"))
    );
    assert_eq!(
        relayed["netfee"].as_str(),
        Some(finalized_fee.to_string()).as_deref()
    );
    assert_eq!(preverify_calls.load(Ordering::SeqCst), 1);
    let recorded = signer_service
        .requests
        .lock()
        .expect("recording signer lock");
    assert_eq!(recorded.len(), 1);
    assert_eq!(
        recorded[0].0.key_ref,
        KeyRef::new("rpc-hsm", "rpc-key-v2", 2)
    );
    assert_eq!(recorded[0].0.purpose, SignPurpose::Transaction);
    assert_ne!(recorded[0].0.key_ref.provider, "software-default");
    assert_eq!(recorded[0].0.policy_version, "rpc-test-policy");
    assert_eq!(
        recorded[0].1.scopes,
        BTreeSet::from(["sign:transaction".to_string()])
    );
    assert_eq!(
        recorded[0].0.protocol_context.protocol,
        "neo-n3-transaction"
    );
    drop(recorded);
    assert_eq!(signer_service.resume_calls.load(Ordering::SeqCst), 1);

    (close_handler.callback())(&server, &[]).expect("close wallet");
    fs::remove_file(path).ok();
}

#[tokio::test(flavor = "multi_thread")]
async fn rpc_rejects_key_version_mismatch_without_default_fallback() {
    let password = test_passphrase();
    let (path, keypair, _) = create_wallet_file(password).await;
    let mut server = make_authenticated_server_with_max_fee(1_000_000_000);
    let configured = KeyRef::new("rpc-hsm", "rpc-key-v2", 2);
    let mismatched = KeyRef::new("rpc-hsm", "rpc-key-v2", 3);
    let signer_service = Arc::new(RecordingSignerService {
        private_key: [0x11u8; 32],
        expected_key_ref: configured,
        requests: Mutex::new(Vec::new()),
        resume_calls: AtomicUsize::new(0),
    });
    server
        .set_signer_runtime(Some(RpcSignerRuntime {
            service: signer_service.clone(),
            default_provider: "software-default".to_string(),
            policy_version: "rpc-test-policy".to_string(),
            request_timeout: Duration::from_secs(5),
            key_resolver: transaction_key_resolver_for(
                keypair.get_script_hash(),
                mismatched.clone(),
            ),
            principal: "rpc-test".to_string(),
            tenant: "node-test".to_string(),
        }))
        .expect("authenticated RPC signer runtime");
    let handlers = RpcServerWallet::register_handlers();
    let open_handler = find_handler(&handlers, "openwallet");
    let close_handler = find_handler(&handlers, "closewallet");
    let mut store = server.system().context().store_snapshot_cache();
    mint_gas(
        &mut store,
        server.system().settings(),
        keypair.get_script_hash(),
        BigInt::from(50_0000_0000i64),
    );
    store.commit();
    (open_handler.callback())(
        &server,
        &[
            Value::String(path.clone()),
            Value::String(password.to_string()),
        ],
    )
    .expect("open wallet");

    let tx = unsigned_wallet_transaction(
        &server,
        keypair.get_script_hash(),
        1,
        vec![OpCode::RET.byte()],
    );
    let snapshot = server.system().store_cache();
    let snapshot_arc = Arc::new(snapshot.data_cache().clone());
    let wallet = server.wallet().expect("wallet");
    let error = RpcServerWallet::prepare_transaction(&server, &wallet, tx, snapshot_arc.as_ref())
        .and_then(|prepared| RpcServerWallet::authorize_transaction(&server, &wallet, prepared))
        .err()
        .expect("version mismatch must fail closed");
    // R-10: the signer rejection detail is logged under a correlation id and
    // never echoed back, so only the sanitized envelope is observable here.
    assert_sanitized_internal_error(&error, "not registered");
    let recorded = signer_service
        .requests
        .lock()
        .expect("recording signer lock");
    assert_eq!(recorded.len(), 1);
    assert_eq!(recorded[0].0.key_ref, mismatched);
    assert_eq!(recorded[0].0.key_ref.version, 3);
    assert_ne!(recorded[0].0.key_ref.provider, "software-default");
    assert_eq!(recorded[0].0.purpose, SignPurpose::Transaction);
    assert_eq!(recorded[0].0.policy_version, "rpc-test-policy");
    assert_eq!(
        recorded[0].1.scopes,
        BTreeSet::from(["sign:transaction".to_string()])
    );
    drop(recorded);
    assert_eq!(signer_service.resume_calls.load(Ordering::SeqCst), 1);

    (close_handler.callback())(&server, &[]).expect("close wallet");
    fs::remove_file(path).ok();
}

#[tokio::test(flavor = "multi_thread")]
async fn recovered_signing_result_expired_before_relay_is_not_dispatched() {
    let password = test_passphrase();
    let (path, keypair, _) = create_wallet_file(password).await;
    let mut server = make_authenticated_server_with_max_fee(1_000_000_000);
    let configured = KeyRef::new("rpc-hsm", "rpc-key-v2", 2);
    let signer_service = Arc::new(RecordingSignerService {
        private_key: [0x11u8; 32],
        expected_key_ref: configured,
        requests: Mutex::new(Vec::new()),
        resume_calls: AtomicUsize::new(0),
    });
    server
        .set_signer_runtime(Some(RpcSignerRuntime {
            service: signer_service.clone(),
            default_provider: "software-default".to_string(),
            policy_version: "rpc-test-policy".to_string(),
            request_timeout: Duration::from_secs(5),
            key_resolver: transaction_key_resolver(keypair.get_script_hash()),
            principal: "rpc-test".to_string(),
            tenant: "node-test".to_string(),
        }))
        .expect("authenticated RPC signer runtime");
    let handlers = RpcServerWallet::register_handlers();
    let open_handler = find_handler(&handlers, "openwallet");
    let close_handler = find_handler(&handlers, "closewallet");
    let mut store = server.system().context().store_snapshot_cache();
    mint_gas(
        &mut store,
        server.system().settings(),
        keypair.get_script_hash(),
        BigInt::from(50_0000_0000i64),
    );
    store.commit();
    (open_handler.callback())(
        &server,
        &[
            Value::String(path.clone()),
            Value::String(password.to_string()),
        ],
    )
    .expect("open wallet");

    let mut tx = unsigned_wallet_transaction(
        &server,
        keypair.get_script_hash(),
        1,
        vec![OpCode::RET.byte()],
    );
    tx.set_valid_until_block(1);
    let snapshot = server.system().store_cache();
    let snapshot_arc = Arc::new(snapshot.data_cache().clone());
    let wallet = server.wallet().expect("wallet");
    let system = server.system();
    let relay_calls = Arc::new(AtomicUsize::new(0));
    let relay_calls_observer = relay_calls.clone();
    let error = RpcServerWallet::sign_and_relay_with_observers(
        &server,
        &wallet,
        tx,
        snapshot_arc,
        move || {
            let mut current = system.context().store_snapshot_cache();
            seed_ledger_current_index(&mut current, 1);
            current.commit();
        },
        move || {
            relay_calls_observer.fetch_add(1, Ordering::SeqCst);
        },
    )
    .expect_err("expired recovered signing result must fail before relay");
    assert!(error.to_string().contains("Invalid valid-until-block"));
    assert_eq!(signer_service.resume_calls.load(Ordering::SeqCst), 1);
    assert_eq!(
        signer_service
            .requests
            .lock()
            .expect("recording signer lock")
            .len(),
        1
    );
    assert_eq!(relay_calls.load(Ordering::SeqCst), 0);

    (close_handler.callback())(&server, &[]).expect("close wallet");
    fs::remove_file(path).ok();
}

#[test]
fn prepared_transaction_rejects_hash_field_mutation_before_completion() {
    let mut tx = Transaction::new();
    tx.set_nonce(0x0102_0304);
    tx.set_system_fee(1);
    tx.set_network_fee(2);
    tx.set_valid_until_block(3);
    tx.set_signers(vec![Signer::new(UInt160::zero(), WitnessScope::GLOBAL)]);
    tx.set_script(vec![OpCode::RET.byte()]);
    let unsigned_data = tx.try_get_hash_data().expect("unsigned transaction");
    let mut prepared = PreparedTransaction {
        authorizer: TransactionAuthorizer::new(
            tx,
            ProtocolSettings::default().network,
            AuthorizationLimits::new(ProtocolSettings::default().max_valid_until_block_increment),
        ),
        unsigned_data,
    };

    prepared.authorizer.set_network_fee(3);
    let err = prepared
        .complete(vec![Witness::new()])
        .expect_err("changed hash field must invalidate authorization");
    // R-10: the hash-mutation detail stays server-side; the client only gets
    // the correlation reference.
    assert_sanitized_internal_error(&err, "hash fields changed");
}

#[tokio::test(flavor = "multi_thread")]
async fn wallet_fee_limit_is_rejected_during_pre_sign_preparation() {
    let password = test_passphrase();
    let (path, keypair, _) = create_wallet_file(password).await;
    let server = make_authenticated_server_with_max_fee(1);
    let handlers = RpcServerWallet::register_handlers();
    let open_handler = find_handler(&handlers, "openwallet");
    let close_handler = find_handler(&handlers, "closewallet");

    let mut store = server.system().context().store_snapshot_cache();
    mint_gas(
        &mut store,
        server.system().settings(),
        keypair.get_script_hash(),
        BigInt::from(50_0000_0000i64),
    );
    store.commit();
    (open_handler.callback())(
        &server,
        &[
            Value::String(path.clone()),
            Value::String(password.to_string()),
        ],
    )
    .expect("open wallet");

    let tx = unsigned_wallet_transaction(
        &server,
        keypair.get_script_hash(),
        2,
        vec![OpCode::RET.byte()],
    );
    let snapshot = server.system().store_cache();
    let wallet = server.wallet().expect("wallet");
    let err = RpcServerWallet::prepare_transaction(&server, &wallet, tx, snapshot.data_cache())
        .expect_err("fee above MaxFee must fail before authorization");
    let rpc_error: RpcError = err;
    assert_eq!(rpc_error.code(), RpcError::wallet_fee_limit().code());

    (close_handler.callback())(&server, &[]).expect("close wallet");
    fs::remove_file(path).ok();
}

#[tokio::test(flavor = "multi_thread")]
async fn open_wallet_and_dump_priv_key_roundtrip() {
    let password = test_passphrase();
    let (path, keypair, address) = create_wallet_file(password).await;

    let system = test_system();
    let server = RpcServer::new(system, authenticated_config());
    let handlers = RpcServerWallet::register_handlers();
    let open_handler = handlers
        .iter()
        .find(|handler| handler.descriptor().name.eq_ignore_ascii_case("openwallet"))
        .expect("openwallet handler");
    let dump_handler = handlers
        .iter()
        .find(|handler| {
            handler
                .descriptor()
                .name
                .eq_ignore_ascii_case("dumpprivkey")
        })
        .expect("dumpprivkey handler");
    let close_handler = handlers
        .iter()
        .find(|handler| {
            handler
                .descriptor()
                .name
                .eq_ignore_ascii_case("closewallet")
        })
        .expect("closewallet handler");

    let params = [
        Value::String(path.clone()),
        Value::String(password.to_string()),
    ];
    let result = (open_handler.callback())(&server, &params).expect("open wallet");
    assert_eq!(result.as_bool(), Some(true));
    assert!(server.wallet().is_some());

    let params = [Value::String(address)];
    let result = (dump_handler.callback())(&server, &params).expect("dump priv key");
    assert_eq!(result.as_str().expect("wif"), keypair.to_wif());

    let result = (close_handler.callback())(&server, &[]).expect("close wallet");
    assert_eq!(result.as_bool(), Some(true));
    assert!(server.wallet().is_none());

    fs::remove_file(path).ok();
}

#[test]
fn close_wallet_returns_true_when_no_wallet_open() {
    let server = make_authenticated_server();
    let handlers = RpcServerWallet::register_handlers();
    let close_handler = find_handler(&handlers, "closewallet");

    assert!(server.wallet().is_none());
    let result = (close_handler.callback())(&server, &[]).expect("close wallet");
    assert_eq!(result.as_bool(), Some(true));
    assert!(server.wallet().is_none());
}

#[tokio::test(flavor = "multi_thread")]
async fn open_wallet_rejects_invalid_password() {
    let password = test_passphrase();
    let (path, _keypair, _address) = create_wallet_file(password).await;

    let system = test_system();
    let server = RpcServer::new(system, authenticated_config());
    let handlers = RpcServerWallet::register_handlers();
    let open_handler = handlers
        .iter()
        .find(|handler| handler.descriptor().name.eq_ignore_ascii_case("openwallet"))
        .expect("openwallet handler");

    let params = [
        Value::String(path.clone()),
        Value::String("wrong".to_string()),
    ];
    let err = (open_handler.callback())(&server, &params).expect_err("invalid password");
    let rpc_error: RpcError = err;
    assert_eq!(rpc_error.code(), RpcError::wallet_not_supported().code());
    assert_eq!(rpc_error.data(), Some("Invalid password."));

    fs::remove_file(path).ok();
}

#[tokio::test(flavor = "multi_thread")]
async fn open_wallet_rejects_missing_file() {
    let system = test_system();
    let server = RpcServer::new(system, authenticated_config());
    let handlers = RpcServerWallet::register_handlers();
    let open_handler = find_handler(&handlers, "openwallet");

    let path = temp_wallet_path();
    let params = [
        Value::String(path.clone()),
        Value::String("password".to_string()),
    ];
    let err = (open_handler.callback())(&server, &params).expect_err("missing wallet");
    let rpc_error: RpcError = err;
    assert_eq!(rpc_error.code(), RpcError::wallet_not_found().code());
}

#[tokio::test(flavor = "multi_thread")]
async fn open_wallet_rejects_invalid_wallet_format() {
    let system = test_system();
    let server = RpcServer::new(system, authenticated_config());
    let handlers = RpcServerWallet::register_handlers();
    let open_handler = find_handler(&handlers, "openwallet");

    let path = temp_wallet_path();
    fs::write(&path, "{}").expect("write invalid wallet");

    let params = [
        Value::String(path.clone()),
        Value::String("password".to_string()),
    ];
    let err = (open_handler.callback())(&server, &params).expect_err("invalid wallet");
    let rpc_error: RpcError = err;
    assert_eq!(rpc_error.code(), RpcError::wallet_not_supported().code());

    fs::remove_file(path).ok();
}

#[test]
fn get_new_address_adds_wallet_account() {
    let password = test_passphrase();
    let rt = Runtime::new().expect("runtime");
    let (path, _keypair, _address) = rt.block_on(create_wallet_file(password));
    let system = rt.block_on(async { test_system() });
    drop(rt);
    let server = RpcServer::new(system, authenticated_config());
    let handlers = RpcServerWallet::register_handlers();
    let open_handler = find_handler(&handlers, "openwallet");
    let new_address_handler = find_handler(&handlers, "getnewaddress");
    let close_handler = find_handler(&handlers, "closewallet");

    let params = [
        Value::String(path.clone()),
        Value::String(password.to_string()),
    ];
    let result = (open_handler.callback())(&server, &params).expect("open wallet");
    assert_eq!(result.as_bool(), Some(true));

    let result = (new_address_handler.callback())(&server, &[]).expect("get new address");
    let new_address = result.as_str().expect("address");
    let wallet = server.wallet().expect("wallet");
    let accounts = wallet.get_accounts();
    assert!(
        accounts
            .iter()
            .any(|account| account.address() == new_address)
    );

    let result = (close_handler.callback())(&server, &[]).expect("close wallet");
    assert_eq!(result.as_bool(), Some(true));

    fs::remove_file(path).ok();
}

#[tokio::test(flavor = "multi_thread")]
async fn get_wallet_balance_reports_balance_field() {
    let password = test_passphrase();
    let (path, _keypair, _address) = create_wallet_file(password).await;

    let system = test_system();
    let server = RpcServer::new(system, authenticated_config());
    let handlers = RpcServerWallet::register_handlers();
    let open_handler = find_handler(&handlers, "openwallet");
    let balance_handler = find_handler(&handlers, "getwalletbalance");
    let close_handler = find_handler(&handlers, "closewallet");

    let params = [
        Value::String(path.clone()),
        Value::String(password.to_string()),
    ];
    (open_handler.callback())(&server, &params).expect("open wallet");

    let asset = NeoToken::new().hash().to_string();
    let params = [Value::String(asset)];
    let result = (balance_handler.callback())(&server, &params).expect("get wallet balance");
    let obj = result.as_object().expect("balance object");
    assert!(obj.get("balance").is_some());

    let result = (close_handler.callback())(&server, &[]).expect("close wallet");
    assert_eq!(result.as_bool(), Some(true));

    fs::remove_file(path).ok();
}

#[tokio::test(flavor = "multi_thread")]
async fn get_wallet_balance_rejects_invalid_asset_id() {
    let password = test_passphrase();
    let (path, _keypair, _address) = create_wallet_file(password).await;

    let system = test_system();
    let server = RpcServer::new(system, authenticated_config());
    let handlers = RpcServerWallet::register_handlers();
    let open_handler = find_handler(&handlers, "openwallet");
    let balance_handler = find_handler(&handlers, "getwalletbalance");
    let close_handler = find_handler(&handlers, "closewallet");

    let params = [
        Value::String(path.clone()),
        Value::String(password.to_string()),
    ];
    (open_handler.callback())(&server, &params).expect("open wallet");

    let params = [Value::String("NotAValidAssetID".to_string())];
    let err = (balance_handler.callback())(&server, &params).expect_err("invalid asset id");
    let rpc_error: RpcError = err;
    assert_eq!(rpc_error.code(), RpcError::invalid_params().code());

    // Missing/faulting asset contracts should degrade to "0" instead of failing the RPC call.
    let missing_asset = UInt160::from([0xAB; 20]).to_string();
    let result = (balance_handler.callback())(&server, &[Value::String(missing_asset)])
        .expect("faulting balanceOf returns zero balance");
    assert_eq!(result.get("balance").and_then(Value::as_str), Some("0"));

    let result = (close_handler.callback())(&server, &[]).expect("close wallet");
    assert_eq!(result.as_bool(), Some(true));

    fs::remove_file(path).ok();
}

#[tokio::test(flavor = "multi_thread")]
async fn get_wallet_unclaimed_gas_returns_string() {
    let password = test_passphrase();
    let (path, _keypair, _address) = create_wallet_file(password).await;

    let system = test_system();
    let server = RpcServer::new(system, authenticated_config());
    let handlers = RpcServerWallet::register_handlers();
    let open_handler = find_handler(&handlers, "openwallet");
    let gas_handler = find_handler(&handlers, "getwalletunclaimedgas");
    let close_handler = find_handler(&handlers, "closewallet");

    let params = [
        Value::String(path.clone()),
        Value::String(password.to_string()),
    ];
    (open_handler.callback())(&server, &params).expect("open wallet");

    let result = (gas_handler.callback())(&server, &[]).expect("get wallet unclaimed gas");
    assert!(result.as_str().is_some());

    let result = (close_handler.callback())(&server, &[]).expect("close wallet");
    assert_eq!(result.as_bool(), Some(true));

    fs::remove_file(path).ok();
}

#[tokio::test(flavor = "multi_thread")]
async fn open_wallet_jails_under_configured_wallet_directory() {
    let password = test_passphrase();
    let (path, _keypair, _address) = create_wallet_file(password).await;
    let wallet_name = Path::new(&path)
        .file_name()
        .expect("wallet file name")
        .to_string_lossy()
        .into_owned();
    let jail = Path::new(&path)
        .parent()
        .expect("wallet parent")
        .to_path_buf();

    let system = test_system();
    let server = RpcServer::new(
        system,
        RpcServerConfig {
            wallet_directory: jail.to_string_lossy().into_owned(),
            ..authenticated_config()
        },
    );
    let handlers = RpcServerWallet::register_handlers();
    let open_handler = find_handler(&handlers, "openwallet");

    let ok = (open_handler.callback())(
        &server,
        &[
            Value::String(wallet_name),
            Value::String(password.to_string()),
        ],
    )
    .expect("relative path inside jail");
    assert_eq!(ok.as_bool(), Some(true));
    server.set_wallet(None);

    let err = (open_handler.callback())(
        &server,
        &[
            Value::String("../outside.json".into()),
            Value::String(password.to_string()),
        ],
    )
    .expect_err("parent traversal must be refused");
    assert_eq!(err.code(), RpcError::wallet_not_found().code());

    fs::remove_file(path).ok();
}

#[tokio::test(flavor = "multi_thread")]
async fn open_wallet_fails_closed_when_jail_root_cannot_canonicalize() {
    let system = test_system();
    let missing_jail = std::env::temp_dir().join(format!(
        "neo-rs-missing-wallet-jail-{}",
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("clock")
            .as_nanos()
    ));
    let server = RpcServer::new(
        system,
        RpcServerConfig {
            wallet_directory: missing_jail.to_string_lossy().into_owned(),
            ..authenticated_config()
        },
    );
    let handlers = RpcServerWallet::register_handlers();
    let open_handler = find_handler(&handlers, "openwallet");
    let err = (open_handler.callback())(
        &server,
        &[
            Value::String("wallet.json".into()),
            Value::String("pw".into()),
        ],
    )
    .expect_err("missing jail root must fail closed");
    assert_eq!(err.code(), RpcError::wallet_not_found().code());
}
