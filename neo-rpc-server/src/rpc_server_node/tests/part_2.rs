#![allow(dead_code, unused_imports)]

use super::super::*;
use super::*;
use crate::rpc_error::RpcError;
use crate::rpc_server_settings::RpcServerConfig;
use crate::test_support::{
    build_signed_transaction, build_signed_transaction_custom, find_handler, mint_gas,
    parse_object, persist_transaction_record, sign_transaction, test_system, test_system_with,
};
use neo_cryptography::Base64;
use neo_execution::contract::Contract;
use neo_execution::ledger::TransactionVerificationContext;
use neo_execution::ledger::verify_transaction;
use neo_execution::native::GasToken;
use neo_execution::native::LedgerContract;
use neo_execution::native::NativeContract;
use neo_execution::native::Notary;
use neo_execution::native::PolicyContract;
use neo_execution::native::helpers::NativeHelpers;
use neo_execution::native::{Role, RoleManagement};
use neo_primitives::CallFlags;
use neo_primitives::VerifyResult;
use neo_primitives::codec::SerializableExtensions as SerializableExt;
use neo_primitives::{UInt256, WitnessScope};
use neo_protocol::ProtocolSettings;
use neo_protocol::get_sign_data_vec;
use neo_protocol::payloads::Signer;
use neo_protocol::payloads::TransactionAttribute;
use neo_protocol::payloads::TransactionAttributeType;
use neo_protocol::payloads::notary_assisted::NotaryAssisted;
use neo_protocol::payloads::oracle_response::{MAX_RESULT_SIZE, OracleResponse};
use neo_protocol::payloads::oracle_response_code::OracleResponseCode;
use neo_protocol::payloads::transaction::Transaction;
use neo_protocol::payloads::{Block, Header};
use neo_protocol::witness::{Witness, WitnessData};
use neo_storage::persistence::StoreCache;
use neo_storage::{StorageItem, StorageKey};
use neo_vm::OpCode;
use neo_vm::ScriptBuilder;
use neo_wallets::KeyPair;
use num_bigint::BigInt;
use std::net::SocketAddr;

#[tokio::test(flavor = "multi_thread")]
async fn submit_block_accepts_valid_block() {
    let validator = KeyPair::from_private_key(&[0x10u8; 32]).expect("validator key");
    let settings = single_validator_settings(&validator);
    let system = test_system_with(settings.clone());
    let server = RpcServer::new(system.clone(), RpcServerConfig::default());
    let handlers = RpcServerNode::register_handlers();
    let handler = find_handler(&handlers, "submitblock");

    let mut store = system.context().store_snapshot_cache();
    let account = validator.get_script_hash();
    mint_gas(
        &mut store,
        &settings,
        account,
        BigInt::from(50_0000_0000i64),
    );
    store.commit();

    let tx = build_signed_transaction_custom(
        &settings,
        &validator,
        1,
        1_0000_0000,
        1_0000_0000,
        vec![OpCode::PUSH1.byte()],
    );
    let snapshot = store.data_cache();
    let verification = verify_transaction(
        &tx,
        &settings,
        snapshot,
        Some(&TransactionVerificationContext::new()),
        &[],
    );
    assert_eq!(verification, VerifyResult::Succeed);
    let store = system.context().store_cache();
    let block = build_signed_block(&settings, &store, &validator, vec![tx]);
    let expected_hash = block.hash();

    let payload = Base64::encode(block.to_array().expect("serialize block"));
    let params = [Value::String(payload)];
    let result = tokio::task::block_in_place(|| (handler.callback())(&server, &params))
        .expect("submit block");
    let hash = result.get("hash").and_then(Value::as_str).expect("hash");
    assert_eq!(hash, expected_hash.to_string());
}

#[tokio::test(flavor = "multi_thread")]
async fn submit_block_reports_already_exists() {
    let validator = KeyPair::from_private_key(&[0x11u8; 32]).expect("validator key");
    let settings = single_validator_settings(&validator);
    let system = test_system_with(settings.clone());
    let server = RpcServer::new(system.clone(), RpcServerConfig::default());
    let handlers = RpcServerNode::register_handlers();
    let handler = find_handler(&handlers, "submitblock");

    let mut store = system.context().store_snapshot_cache();
    let account = validator.get_script_hash();
    mint_gas(
        &mut store,
        &settings,
        account,
        BigInt::from(50_0000_0000i64),
    );
    store.commit();

    let tx = build_signed_transaction_custom(
        &settings,
        &validator,
        2,
        1_0000_0000,
        1_0000_0000,
        vec![OpCode::PUSH1.byte()],
    );
    let store = system.context().store_cache();
    let mut block = build_signed_block(&settings, &store, &validator, vec![tx]);
    block.header.set_index(0);

    let payload = Base64::encode(block.to_array().expect("serialize block"));
    let params = [Value::String(payload)];
    let err = tokio::task::block_in_place(|| (handler.callback())(&server, &params))
        .expect_err("already exists");
    let rpc_error: RpcError = err;
    assert_eq!(rpc_error.code(), RpcError::already_exists().code());
}

#[tokio::test(flavor = "multi_thread")]
async fn submit_block_reports_invalid_block() {
    let validator = KeyPair::from_private_key(&[0x12u8; 32]).expect("validator key");
    let settings = single_validator_settings(&validator);
    let system = test_system_with(settings.clone());
    let server = RpcServer::new(system.clone(), RpcServerConfig::default());
    let handlers = RpcServerNode::register_handlers();
    let handler = find_handler(&handlers, "submitblock");

    let mut store = system.context().store_snapshot_cache();
    let account = validator.get_script_hash();
    mint_gas(
        &mut store,
        &settings,
        account,
        BigInt::from(50_0000_0000i64),
    );
    store.commit();

    let tx = build_signed_transaction_custom(
        &settings,
        &validator,
        3,
        1_0000_0000,
        1_0000_0000,
        vec![OpCode::PUSH1.byte()],
    );
    let store = system.context().store_cache();
    let mut block = build_signed_block(&settings, &store, &validator, vec![tx]);
    block.header.witness = Witness::new();

    let payload = Base64::encode(block.to_array().expect("serialize block"));
    let params = [Value::String(payload)];
    let err = tokio::task::block_in_place(|| (handler.callback())(&server, &params))
        .expect_err("invalid block");
    let rpc_error: RpcError = err;
    assert_eq!(rpc_error.code(), RpcError::verification_failed().code());
}

#[tokio::test(flavor = "multi_thread")]
async fn submit_block_reports_invalid_prev_hash() {
    let validator = KeyPair::from_private_key(&[0x13u8; 32]).expect("validator key");
    let settings = single_validator_settings(&validator);
    let system = test_system_with(settings.clone());
    let server = RpcServer::new(system.clone(), RpcServerConfig::default());
    let handlers = RpcServerNode::register_handlers();
    let handler = find_handler(&handlers, "submitblock");

    let mut store = system.context().store_snapshot_cache();
    let account = validator.get_script_hash();
    mint_gas(
        &mut store,
        &settings,
        account,
        BigInt::from(50_0000_0000i64),
    );
    store.commit();

    let tx = build_signed_transaction_custom(
        &settings,
        &validator,
        4,
        1_0000_0000,
        1_0000_0000,
        vec![OpCode::PUSH1.byte()],
    );
    let store = system.context().store_cache();
    let mut block = build_signed_block(&settings, &store, &validator, vec![tx]);
    block.header.set_prev_hash(UInt256::from([0xABu8; 32]));

    let payload = Base64::encode(block.to_array().expect("serialize block"));
    let params = [Value::String(payload)];
    let err = tokio::task::block_in_place(|| (handler.callback())(&server, &params))
        .expect_err("invalid prev hash");
    let rpc_error: RpcError = err;
    assert_eq!(rpc_error.code(), RpcError::verification_failed().code());
}

#[tokio::test(flavor = "multi_thread")]
async fn submit_block_reports_invalid_index() {
    let validator = KeyPair::from_private_key(&[0x14u8; 32]).expect("validator key");
    let settings = single_validator_settings(&validator);
    let system = test_system_with(settings.clone());
    let server = RpcServer::new(system.clone(), RpcServerConfig::default());
    let handlers = RpcServerNode::register_handlers();
    let handler = find_handler(&handlers, "submitblock");

    let mut store = system.context().store_snapshot_cache();
    let account = validator.get_script_hash();
    mint_gas(
        &mut store,
        &settings,
        account,
        BigInt::from(50_0000_0000i64),
    );
    store.commit();

    let tx = build_signed_transaction_custom(
        &settings,
        &validator,
        5,
        1_0000_0000,
        1_0000_0000,
        vec![OpCode::PUSH1.byte()],
    );
    let store = system.context().store_cache();
    let mut block = build_signed_block(&settings, &store, &validator, vec![tx]);
    block.header.set_index(block.header.index() + 10);

    let payload = Base64::encode(block.to_array().expect("serialize block"));
    let params = [Value::String(payload)];
    let err = tokio::task::block_in_place(|| (handler.callback())(&server, &params))
        .expect_err("invalid index");
    let rpc_error: RpcError = err;
    assert_eq!(rpc_error.code(), RpcError::verification_failed().code());
}

#[tokio::test(flavor = "multi_thread")]
async fn submit_block_rejects_null_input() {
    let system = test_system();
    let server = RpcServer::new(system, RpcServerConfig::default());
    let handlers = RpcServerNode::register_handlers();
    let handler = find_handler(&handlers, "submitblock");

    let params = [Value::Null];
    let err = (handler.callback())(&server, &params).expect_err("null input");
    let rpc_error: RpcError = err;
    assert_eq!(rpc_error.code(), RpcError::invalid_params().code());
}

#[tokio::test(flavor = "multi_thread")]
async fn submit_block_rejects_empty_input() {
    let system = test_system();
    let server = RpcServer::new(system, RpcServerConfig::default());
    let handlers = RpcServerNode::register_handlers();
    let handler = find_handler(&handlers, "submitblock");

    let params = [Value::String(String::new())];
    let err = (handler.callback())(&server, &params).expect_err("empty input");
    let rpc_error: RpcError = err;
    assert_eq!(rpc_error.code(), RpcError::invalid_params().code());
}

#[tokio::test(flavor = "multi_thread")]
async fn get_connection_count_defaults_to_zero() {
    let system = test_system();
    let server = RpcServer::new(system.clone(), RpcServerConfig::default());
    let handlers = RpcServerNode::register_handlers();
    let handler = find_handler(&handlers, "getconnectioncount");

    let result = (handler.callback())(&server, &[]).expect("get connection count");
    assert_eq!(result.as_u64().unwrap_or_default(), 0);
}

/// Node-level Notary roundtrip driven purely through the RPC handlers:
///
/// 1. block 1: committee designates a P2PNotary node and the payer deposits
///    10 GAS into the Notary contract via a real `GAS.transfer` invocation;
/// 2. `sendrawtransaction` admits a `NotaryAssisted` transaction whose first
///    signer is the Notary contract with an empty verification script. It is
///    verified by invoking the native `Notary.verify` through the deployed
///    contract state (deposit sufficiency + designated notary signature);
/// 3. block 2: `submitblock` persists the transaction, so `Notary::on_persist`
///    deducts `system_fee + network_fee` from the payer deposit;
/// 4. the deposit balance/expiration and the notary reward are asserted
///    against the persisted store.
#[tokio::test(flavor = "multi_thread")]
async fn notary_node_level_deposit_deduction_roundtrip() {
    let validator = KeyPair::from_private_key(&[0x10u8; 32]).expect("validator key");
    let payer_key = KeyPair::from_private_key(&[0x65u8; 32]).expect("payer key");
    let notary_node_key = KeyPair::from_private_key(&[0x66u8; 32]).expect("notary node key");
    let payer = payer_key.get_script_hash();
    let notary = Notary::new().hash();
    let role_management_hash = RoleManagement::new().hash();
    let gas = GasToken::new();
    let notary_pubkey = notary_node_key
        .get_public_key_point()
        .expect("notary pubkey");

    let settings = single_validator_settings(&validator);
    let system = test_system_with(settings.clone());
    let server = RpcServer::new(system.clone(), RpcServerConfig::default());
    let handlers = RpcServerNode::register_handlers();
    let send_handler = find_handler(&handlers, "sendrawtransaction");
    let submit_handler = find_handler(&handlers, "submitblock");

    // Fund the payer and the committee account directly in the store (same
    // fixture approach as the other tests). The Notary deposit itself is
    // created on-chain by the GAS transfer transaction inside block 1.
    let mut store = system.context().store_snapshot_cache();
    let committee_address = {
        let snapshot = store.data_cache();
        NativeHelpers::committee_address(&settings, Some(snapshot))
    };
    mint_gas(&mut store, &settings, payer, BigInt::from(100_0000_0000i64));
    mint_gas(
        &mut store,
        &settings,
        committee_address,
        BigInt::from(100_0000_0000i64),
    );
    store.commit();

    // ---- block 1 tx A: committee designates the notary node as P2PNotary ----
    let designate_script = {
        let mut sb = ScriptBuilder::new();
        // NeoVM PACK pops the stack top into items[0], so arguments are pushed
        // in reverse logical order. The syscall pops hash -> method -> flags ->
        // args, and `call_contract_internal` re-pushes the array items so the
        // native handler observes args[i] == args_array.items[i].
        sb.emit_push(&notary_pubkey.to_bytes()); // keys[0]: public key
        sb.emit_push_int(1);
        sb.emit_opcode(OpCode::PACK); // keys = [public key]
        sb.emit_push_int(Role::P2PNotary as i64); // pushed last -> items[0] = role
        sb.emit_push_int(2);
        sb.emit_opcode(OpCode::PACK); // args = [role, keys]
        sb.emit_push_int(CallFlags::ALL.bits() as i64);
        sb.emit_push("designateAsRole".as_bytes());
        sb.emit_push(&role_management_hash.to_bytes());
        sb.emit_syscall("System.Contract.Call")
            .expect("emit designate syscall");
        sb.to_array()
    };

    let mut designate_tx = Transaction::new();
    designate_tx.set_nonce(1);
    designate_tx.set_system_fee(1_0000_0000);
    designate_tx.set_network_fee(10_000_000);
    designate_tx.set_valid_until_block(1000);
    designate_tx.set_script(designate_script);
    designate_tx.set_signers(vec![Signer::new(committee_address, WitnessScope::GLOBAL)]);

    let validators = settings.standby_validators();
    let redeem_script = Contract::create_multi_sig_redeem_script(1, &validators);
    let sign_data =
        get_sign_data_vec(&designate_tx, settings.network).expect("designate sign data");
    let validator_signature = validator.sign(&sign_data).expect("validator sign");
    let mut validator_invocation = Vec::with_capacity(validator_signature.len() + 2);
    validator_invocation.push(OpCode::PUSHDATA1.byte());
    validator_invocation.push(validator_signature.len() as u8);
    validator_invocation.extend_from_slice(&validator_signature);
    designate_tx.set_witnesses(vec![Witness::new_with_scripts(
        validator_invocation,
        redeem_script,
    )]);

    // ---- block 1 tx B: payer deposits 10 GAS into the Notary contract ------
    let deposit_script = {
        let mut sb = ScriptBuilder::new();
        // PACK places the stack top at items[0]: push in reverse logical order.
        // transfer signature: transfer(from, to, amount, data) where the Notary
        // contract expects data = [owner, till].
        sb.emit_push_int(2000); // data.till (pushed first -> items[1])
        sb.emit_push(&payer.to_bytes()); // data.owner (pushed last -> items[0])
        sb.emit_push_int(2);
        sb.emit_opcode(OpCode::PACK); // data = [owner, till]; the array stays on
        // the stack and is consumed as args[3] by
        // the outer PACK below — nothing else may
        // be pushed between this PACK and it.
        sb.emit_push_int(10_0000_0000); // args[2]: amount
        sb.emit_push(&notary.to_bytes()); // args[1]: to
        sb.emit_push(&payer.to_bytes()); // args[0]: from (stack top)
        sb.emit_push_int(4);
        sb.emit_opcode(OpCode::PACK); // args = [from, to, amount, data]
        sb.emit_push_int(CallFlags::ALL.bits() as i64);
        sb.emit_push("transfer".as_bytes());
        sb.emit_push(&gas.hash().to_bytes());
        sb.emit_syscall("System.Contract.Call")
            .expect("emit transfer syscall");
        sb.to_array()
    };

    let mut deposit_tx = Transaction::new();
    deposit_tx.set_nonce(2);
    deposit_tx.set_system_fee(1_0000_0000);
    deposit_tx.set_network_fee(10_000_000);
    deposit_tx.set_valid_until_block(1000);
    deposit_tx.set_script(deposit_script);
    deposit_tx.set_signers(vec![Signer::new(payer, WitnessScope::GLOBAL)]);
    let sign_data = get_sign_data_vec(&deposit_tx, settings.network).expect("deposit sign data");
    let payer_signature = payer_key.sign(&sign_data).expect("payer sign");
    let mut payer_invocation = Vec::with_capacity(payer_signature.len() + 2);
    payer_invocation.push(OpCode::PUSHDATA1.byte());
    payer_invocation.push(payer_signature.len() as u8);
    payer_invocation.extend_from_slice(&payer_signature);
    deposit_tx.set_witnesses(vec![Witness::new_with_scripts(
        payer_invocation,
        payer_key.get_verification_script(),
    )]);

    // Admit both transactions through the real sendrawtransaction handler.
    for (tx, label) in [(&designate_tx, "designate"), (&deposit_tx, "deposit")] {
        let payload = Base64::encode(tx.to_bytes());
        let params = [Value::String(payload)];
        let result = tokio::task::block_in_place(|| (send_handler.callback())(&server, &params))
            .unwrap_or_else(|error| panic!("{label} transaction rejected: {error:?}"));
        let hash = result.get("hash").and_then(Value::as_str).expect("hash");
        assert_eq!(hash, tx.hash().to_string(), "{label} hash mismatch");
    }

    // ---- block 1: submitblock persists designation + deposit ---------------
    let store = system.context().store_cache();
    let block = build_signed_block(
        &settings,
        &store,
        &validator,
        vec![designate_tx, deposit_tx],
    );
    let payload = Base64::encode(block.to_array().expect("serialize block 1"));
    let params = [Value::String(payload)];
    let result = tokio::task::block_in_place(|| (submit_handler.callback())(&server, &params))
        .expect("submit block 1");
    assert!(result.get("hash").is_some());

    let store = system.context().store_snapshot_cache();
    assert_eq!(
        LedgerContract::new()
            .current_index(&store)
            .expect("current index after block 1"),
        1,
        "block 1 should be persisted (genesis + 1)"
    );

    let snapshot = store.data_cache();
    let designated = RoleManagement::new()
        .get_designated_by_role_at(snapshot, Role::P2PNotary, 2)
        .expect("notary designation for block 2");
    assert_eq!(designated.as_slice(), std::slice::from_ref(&notary_pubkey));
    let notary_contract = Notary::new();
    let deposit_before = notary_contract.balance_of(snapshot, &payer);
    assert_eq!(
        deposit_before,
        BigInt::from(10_0000_0000i64),
        "deposit must exist after the on-chain GAS transfer"
    );

    // ---- sendrawtransaction: NotaryAssisted tx with a notary-node witness --
    let mut notary_tx = Transaction::new();
    notary_tx.set_nonce(3);
    notary_tx.set_system_fee(0);
    notary_tx.set_network_fee(2_0000_0000);
    notary_tx.set_valid_until_block(1000);
    notary_tx.set_script(vec![OpCode::PUSH1.byte()]);
    notary_tx.set_attributes(vec![TransactionAttribute::NotaryAssisted(
        NotaryAssisted::new(1),
    )]);
    notary_tx.set_signers(vec![
        Signer::new(notary, WitnessScope::NONE),
        Signer::new(payer, WitnessScope::GLOBAL),
    ]);

    let sign_data = get_sign_data_vec(&notary_tx, settings.network).expect("notary tx sign data");
    let notary_signature = notary_node_key.sign(&sign_data).expect("notary node sign");
    let mut notary_invocation = Vec::with_capacity(notary_signature.len() + 2);
    notary_invocation.push(OpCode::PUSHDATA1.byte());
    notary_invocation.push(notary_signature.len() as u8);
    notary_invocation.extend_from_slice(&notary_signature);
    let payer_signature = payer_key.sign(&sign_data).expect("payer sign");
    let mut payer_invocation = Vec::with_capacity(payer_signature.len() + 2);
    payer_invocation.push(OpCode::PUSHDATA1.byte());
    payer_invocation.push(payer_signature.len() as u8);
    payer_invocation.extend_from_slice(&payer_signature);
    notary_tx.set_witnesses(vec![
        // The Notary signer has an empty verification script; verification
        // invokes the native `verify` method from the deployed contract state.
        Witness::new_with_scripts(notary_invocation, Vec::new()),
        Witness::new_with_scripts(payer_invocation, payer_key.get_verification_script()),
    ]);

    let hash = notary_tx.hash();
    let notary_tx_hash = hash.to_string();
    let payload = Base64::encode(notary_tx.to_bytes());
    let params = [Value::String(payload)];
    let context = system.context();
    let pool = context.memory_pool_handle();
    // This isolated node has one outstanding submission. Only a confirmed
    // local witness deadline permits another attempt with the same bytes.
    let mut first_timeout = None;
    let mut attempts = 0;
    let result = loop {
        attempts += 1;
        let before = context.witness_timeouts_total();
        match tokio::task::block_in_place(|| (send_handler.callback())(&server, &params)) {
            Ok(value) => break value,
            Err(err)
                if err.code() == RpcError::internal_server_error().code()
                    && context.witness_timeouts_total() == before + 1 =>
            {
                assert!(!pool.lock().contains_key(&hash));
                assert!(!context.is_recently_rejected(&hash));
                assert!(!context.is_local_transaction_tracked(&hash));
                assert!(
                    attempts < 3,
                    "notary witness timed out on every attempt: {err:?}, first: {first_timeout:?}"
                );
                first_timeout.get_or_insert(err);
            }
            Err(err) => panic!(
                "notary admission failed on attempt {attempts}: {err:?}, first timeout: {first_timeout:?}"
            ),
        }
    };
    assert_eq!(
        result.get("hash").and_then(Value::as_str),
        Some(notary_tx_hash.as_str())
    );
    assert!(!context.is_recently_rejected(&hash));
    assert!(context.is_local_transaction_tracked(&hash));
    assert!(matches!(
        pool.lock().try_get_with_verified(&hash),
        Some((_, true))
    ));

    // ---- block 2: submitblock persists the NotaryAssisted transaction ------
    let store = system.context().store_cache();
    let block = build_signed_block(&settings, &store, &validator, vec![notary_tx]);
    let payload = Base64::encode(block.to_array().expect("serialize block 2"));
    let params = [Value::String(payload)];
    let result = tokio::task::block_in_place(|| (submit_handler.callback())(&server, &params))
        .expect("submit block 2");
    assert!(result.get("hash").is_some());

    let store = system.context().store_snapshot_cache();
    assert_eq!(
        LedgerContract::new()
            .current_index(&store)
            .expect("current index after block 2"),
        2,
        "block 2 should be persisted (genesis + 2)"
    );

    let snapshot = store.data_cache();
    let notary_contract = Notary::new();
    let deposit_after = notary_contract.balance_of(snapshot, &payer);
    assert_eq!(
        deposit_after,
        deposit_before - BigInt::from(2_0000_0000i64),
        "Notary::on_persist must deduct system_fee + network_fee (0 + 2 GAS) from the payer deposit"
    );
    let expiration = notary_contract.expiration_of(snapshot, &payer);
    assert_eq!(expiration, 2000, "deposit expiration must stay unchanged");

    // Notary node reward: (nkeys + 1) * NotaryServiceFeePerKey / #notaries.
    // The fee is policy-configurable; with default policy it is 0, so assert
    // against the policy value instead of a hardcoded constant.
    let notary_account = Contract::create_signature_contract(notary_pubkey).script_hash();
    let reward = gas
        .balance_of_snapshot(snapshot, &notary_account)
        .expect("notary reward balance");
    let policy = PolicyContract::new();
    let fee_per_key = policy
        .get_attribute_fee_for_type(snapshot, TransactionAttributeType::NotaryAssisted as u8)
        .expect("notary attribute fee");
    let expected_reward = BigInt::from((1i64 + 1) * fee_per_key);
    assert_eq!(reward, expected_reward, "notary node reward");
}

#[tokio::test]
async fn relay_reports_a_new_exact_witness_delay_without_counting_a_second_hit() {
    use neo_p2p::p2p::{InventoryType, ports::RelayOutcome};
    use neo_primitives::time_provider::unix_millis;
    use neo_system::mempool::tx_firewall::{BlacklistDimension, WITNESS_BAN_TTL_MS, WitnessPhase};
    let system = test_system();
    let server = RpcServer::new(system.clone(), RpcServerConfig::default());
    let key = KeyPair::from_private_key(&[7; 32]).unwrap();
    let tx = build_signed_transaction(system.settings(), &key, 8, 1_000_000);
    let mut other = tx.clone();
    other.set_witnesses(vec![neo_protocol::payloads::Witness::empty()]);
    assert_eq!(tx.hash(), other.hash());
    let firewall = system.tx_firewall();
    let report = |submitted: &Transaction, result| {
        let reply = RelayOutcome {
            inventory_type: InventoryType::Transaction,
            hash: submitted.hash(),
            block_index: None,
            result,
        };
        map_transaction_relay_result(&server, submitted, reply).unwrap_err()
    };
    let first = report(&tx, VerifyResult::LocalFailure);
    assert_eq!(first.code(), RpcError::internal_server_error().code());
    let ban = firewall
        .record_witness_timeout(&tx, WitnessPhase::Admission, unix_millis())
        .unwrap();
    for result in [VerifyResult::LocalFailure, VerifyResult::UnableToVerify] {
        let late = report(&tx, result);
        assert_eq!(late.code(), RpcError::verification_failed().code());
        let hint: Value = serde_json::from_str(late.data().unwrap()).unwrap();
        assert_eq!(hint["reason"], "witness_timeout");
        assert_eq!(hint["verify_result"], "UnableToVerify");
        assert!((1..=WITNESS_BAN_TTL_MS).contains(&hint["retry_after_ms"].as_u64().unwrap()));
    }
    // Generic local error text has a fresh reference on each call.
    assert_eq!(
        report(&other, VerifyResult::LocalFailure).code(),
        first.code()
    );
    for (kind, hash) in [
        (InventoryType::Block, tx.hash()),
        (InventoryType::Transaction, neo_primitives::UInt256::zero()),
    ] {
        let unrelated = RelayOutcome {
            inventory_type: kind,
            hash,
            block_index: None,
            result: VerifyResult::LocalFailure,
        };
        assert_eq!(
            map_transaction_relay_result(&server, &tx, unrelated)
                .unwrap_err()
                .code(),
            first.code()
        );
    }
    assert_eq!(
        report(&other, VerifyResult::UnableToVerify).data(),
        Some("UnableToVerify")
    );
    assert_eq!(
        report(&tx, VerifyResult::InvalidSignature).data(),
        Some("InvalidSignature")
    );
    let target = BlacklistDimension::TxHash(tx.hash());
    firewall.blacklist(target, 10_000, "manual", "operator", false, unix_millis());
    assert_eq!(report(&tx, VerifyResult::LocalFailure).code(), first.code());
    assert!(firewall.unblacklist(&target));
    persist_transaction_record(&mut system.context().store_snapshot_cache(), &tx, 1);
    assert_eq!(
        report(&tx, VerifyResult::LocalFailure),
        RpcError::already_exists().with_data("AlreadyExists")
    );
    assert_eq!(firewall.hits_total(), 0);
    assert_eq!(firewall.witness_ban_metrics(unix_millis()).1.hits, 0);
    assert_eq!(firewall.witness_bans(unix_millis()), [ban]);
    assert_eq!(system.tracked_local_tx_count(), 0);
    assert_eq!(system.mempool().lock().count(), 0);
    system.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn witness_cooldown_send_and_relay_report_local_retry_without_admission() {
    use neo_primitives::time_provider::unix_millis;
    use neo_system::mempool::tx_firewall::{BlacklistDimension, WITNESS_BAN_TTL_MS, WitnessPhase};

    let system = test_system();
    let server = RpcServer::new(system.clone(), RpcServerConfig::default());
    let handlers = RpcServerNode::register_handlers();
    let key = KeyPair::from_private_key(&[7; 32]).unwrap();
    let account = key.get_script_hash();
    let mut store = system.context().store_snapshot_cache();
    mint_gas(
        &mut store,
        system.settings(),
        account,
        BigInt::from(500_000_000),
    );
    store.try_commit().unwrap();
    let tx = build_signed_transaction(system.settings(), &key, 7, 1_000_000);
    let raw = json!(Base64::encode(tx.to_bytes()));
    let mut unsigned = neo_primitives::codec::BinaryWriter::new();
    tx.serialize_unsigned(&mut unsigned).unwrap();
    let witness = &tx.witnesses()[0];
    let context = json!({
        "type": "Neo.Network.P2P.Payloads.Transaction",
        "hash": tx.hash().to_string(),
        "data": Base64::encode(unsigned.to_bytes()),
        "network": system.settings().network,
        "items": {
            account.to_string(): {
                "script": Base64::encode(witness.verification_script()),
                "parameters": [{"type":"Signature", "value":Base64::encode(&witness.invocation_script()[2..])}]
            }
        }
    });
    let submit = |method, input: &Value| {
        let handler = find_handler(&handlers, method);
        tokio::task::block_in_place(|| (handler.callback())(&server, std::slice::from_ref(input)))
            .expect_err("transaction should remain outside the pool")
    };
    let firewall = system.tx_firewall();
    let target = BlacklistDimension::TxHash(tx.hash());
    firewall.blacklist(
        target,
        WITNESS_BAN_TTL_MS,
        "manual",
        "operator",
        false,
        unix_millis(),
    );
    let manual = submit("sendrawtransaction", &raw);
    assert_eq!(manual.code(), RpcError::policy_failed().code());
    assert!(manual.data().unwrap().ends_with(": manual"));
    assert!(firewall.unblacklist(&target));

    firewall
        .record_witness_timeout(&tx, WitnessPhase::Reverification, unix_millis() - 10_000)
        .unwrap();
    let requests = [("sendrawtransaction", &raw), ("relay", &context)];
    for (method, input) in requests {
        let error = submit(method, input);
        assert_eq!(error.code(), RpcError::verification_failed().code());
        let details: Value = serde_json::from_str(error.data().unwrap()).unwrap();
        let retry = details["retry_after_ms"].as_u64().unwrap();
        assert!((1..=WITNESS_BAN_TTL_MS - 10_000).contains(&retry));
        assert_eq!(
            details,
            json!({
                "reason":"witness_timeout", "verify_result":"UnableToVerify", "retry_after_ms":retry
            })
        );
    }
    persist_transaction_record(&mut system.context().store_snapshot_cache(), &tx, 1);
    for (method, input) in requests {
        let error = submit(method, input);
        assert_eq!(error, RpcError::already_exists().with_data("AlreadyExists"));
    }
    assert_eq!(system.tracked_local_tx_count(), 0);
    assert_eq!(system.mempool().lock().count(), 0);
    assert!(!system.context().is_recently_rejected(&tx.hash()));
    system.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn relay_submits_completed_context_and_rejects_invalid_contexts() {
    let settings = ProtocolSettings::default();
    let system = test_system_with(settings.clone());
    let server = RpcServer::new(system.clone(), RpcServerConfig::default());
    let handlers = RpcServerNode::register_handlers();
    let relay_handler = find_handler(&handlers, "relay");

    // 1. Non-object parameter returns -32602.
    let err = (relay_handler.callback())(&server, &[Value::String("not-object".to_string())])
        .expect_err("non-object param");
    assert_eq!(err.code(), -32602);

    // Build an unsigned transaction with one signer.
    let keypair = KeyPair::generate().expect("key pair");
    let script_hash = keypair.get_script_hash();
    {
        let mut store = system.context().store_snapshot_cache();
        mint_gas(
            &mut store,
            &settings,
            script_hash,
            BigInt::from(50_0000_0000i64),
        );
        store.commit();
    }

    let mut tx = Transaction::new();
    tx.set_nonce(77);
    tx.set_system_fee(1_000_000);
    tx.set_network_fee(1_000_000);
    tx.set_valid_until_block(1000);
    tx.set_script(vec![OpCode::PUSH1.byte()]);
    tx.set_signers(vec![Signer::new(
        script_hash,
        WitnessScope::CALLED_BY_ENTRY,
    )]);

    let mut writer = neo_primitives::codec::BinaryWriter::new();
    tx.serialize_unsigned(&mut writer)
        .expect("serialize unsigned");
    let unsigned_b64 = Base64::encode(writer.to_bytes());
    let expected_hash = tx.hash().to_string();
    let sign_data = get_sign_data_vec(&tx, settings.network).expect("sign data");
    let signature = keypair.sign(&sign_data).expect("sign tx");
    let verification_b64 = Base64::encode(keypair.get_verification_script());
    let sig_b64 = Base64::encode(signature);

    // 2. Non-transaction known IVerifiable returns -32602 "Only support to relay transaction.".
    let non_tx_err = (relay_handler.callback())(
        &server,
        &[json!({
            "type": "Neo.Network.P2P.Payloads.Block",
            "data": unsigned_b64,
            "network": settings.network,
            "items": {}
        })],
    )
    .expect_err("non-tx verifiable");
    assert_eq!(non_tx_err.code(), -32602);
    assert!(
        non_tx_err
            .data()
            .is_some_and(|d| d.contains("Only support to relay transaction"))
    );

    // 3. Unknown verifiable type returns -32602.
    let unknown_err = (relay_handler.callback())(
        &server,
        &[json!({
            "type": "Neo.Unknown.Type",
            "data": unsigned_b64,
            "network": settings.network,
            "items": {}
        })],
    )
    .expect_err("unknown type");
    assert_eq!(unknown_err.code(), -32602);

    // 4. Hash mismatch returns -32602.
    let mismatch_err = (relay_handler.callback())(
        &server,
        &[json!({
            "type": "Neo.Network.P2P.Payloads.Transaction",
            "data": unsigned_b64,
            "hash": UInt256::zero().to_string(),
            "network": settings.network,
            "items": {}
        })],
    )
    .expect_err("hash mismatch");
    assert_eq!(mismatch_err.code(), -32602);

    // 5. Incomplete signature context (parameter missing value) returns -32602.
    let incomplete_err = (relay_handler.callback())(
        &server,
        &[json!({
            "type": "Neo.Network.P2P.Payloads.Transaction",
            "hash": expected_hash,
            "data": unsigned_b64,
            "network": settings.network,
            "items": {
                script_hash.to_string(): {
                    "script": verification_b64,
                    "parameters": [{ "type": "Signature" }],
                    "signatures": {}
                }
            }
        })],
    )
    .expect_err("incomplete context");
    assert_eq!(incomplete_err.code(), -32602);
    assert!(
        incomplete_err
            .data()
            .is_some_and(|d| d.contains("incomplete"))
    );

    // 6. Valid completed ContractParametersContext relays the transaction.
    let valid_ctx = json!({
        "type": "Neo.Network.P2P.Payloads.Transaction",
        "hash": expected_hash,
        "data": unsigned_b64,
        "network": settings.network,
        "items": {
            script_hash.to_string(): {
                "script": verification_b64,
                "parameters": [{ "type": "Signature", "value": sig_b64 }],
                "signatures": {}
            }
        }
    });
    let result = tokio::task::block_in_place(|| (relay_handler.callback())(&server, &[valid_ctx]))
        .expect("relay succeeds");
    assert_eq!(
        result.get("hash").and_then(Value::as_str),
        Some(expected_hash.as_str())
    );

    // 7. Wrong network magic in ContractParametersContext returns -32602.
    let wrong_net_err = (relay_handler.callback())(
        &server,
        &[json!({
            "type": "Neo.Network.P2P.Payloads.Transaction",
            "hash": expected_hash,
            "data": unsigned_b64,
            "network": settings.network.wrapping_add(1),
            "items": {
                script_hash.to_string(): {
                    "script": verification_b64,
                    "parameters": [{ "type": "Signature", "value": sig_b64 }],
                    "signatures": {}
                }
            }
        })],
    )
    .expect_err("wrong network magic must be rejected");
    assert_eq!(wrong_net_err.code(), -32602);
}

#[tokio::test(flavor = "multi_thread")]
async fn submit_block_rejects_trailing_bytes_and_oversized_payload() {
    let validator = KeyPair::from_private_key(&[0x19u8; 32]).expect("validator key");
    let settings = single_validator_settings(&validator);
    let system = test_system_with(settings);
    let server = RpcServer::new(system, RpcServerConfig::default());
    let handlers = RpcServerNode::register_handlers();
    let handler = find_handler(&handlers, "submitblock");

    let mut raw = Block::new().to_array().expect("serialize block");
    raw.push(0xAA);
    let trailing_err = (handler.callback())(&server, &[json!(Base64::encode(&raw))])
        .expect_err("trailing bytes must be rejected");
    assert_eq!(trailing_err.code(), -32602);

    let oversized = vec![0u8; neo_p2p::p2p::PAYLOAD_MAX_SIZE + 1];
    let size_err = (handler.callback())(&server, &[json!(Base64::encode(&oversized))])
        .expect_err("oversized block payload must be rejected");
    assert_eq!(size_err.code(), RpcError::invalid_size().code());
}

#[tokio::test(flavor = "multi_thread")]
async fn node_submission_rpcs_match_csharp_v3116_parameter_binding() {
    let server = RpcServer::new(test_system(), RpcServerConfig::default());
    let handlers = RpcServerNode::register_handlers();
    let send = find_handler(&handlers, "sendrawtransaction");
    let submit = find_handler(&handlers, "submitblock");
    let relay = find_handler(&handlers, "relay");

    let err = (send.callback())(&server, &[]).unwrap_err();
    assert_eq!(err.code(), -32602);
    assert_eq!(err.data(), Some("Required parameter 'base64Tx' is missing"));

    let err = (send.callback())(&server, &[json!("!!!")]).unwrap_err();
    assert_eq!(err.code(), -32602);
    assert_eq!(
        err.data(),
        Some("Invalid Transaction Format: Expected Base64-encoded string")
    );

    let err = (send.callback())(&server, &[json!(Base64::encode([0u8, 1, 2]))]).unwrap_err();
    assert_eq!(err.code(), -32602);
    assert_eq!(err.data(), Some("Invalid Transaction Format"));

    let err = (submit.callback())(&server, &[]).unwrap_err();
    assert_eq!(err.code(), -32602);
    assert_eq!(
        err.data(),
        Some("Required parameter 'base64Block' is missing")
    );

    let err = (submit.callback())(&server, &[json!("!!!")]).unwrap_err();
    assert_eq!(err.code(), -32602);
    assert_eq!(err.data(), Some("Invalid Block Format: !!!"));

    let err = (relay.callback())(&server, &[]).unwrap_err();
    assert_eq!(err.code(), -32602);
    assert_eq!(
        err.data(),
        Some("Required parameter 'contextJson' is missing")
    );

    let err = (relay.callback())(&server, &[json!(123)]).unwrap_err();
    assert_eq!(err.code(), -32602);
    assert_eq!(err.data(), Some("Invalid JSON object: 123"));
}
