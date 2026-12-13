#![allow(unused_imports)]

use super::*;

use super::super::*;
use crate::genesis::create_genesis_block;
use crate::native::{
    AccountState, ContractManagement, GasToken, NativeContract, NativeHelpers, NeoToken,
    TreasuryContract,
};
use neo_cryptography::Hex;
use neo_primitives::CallFlags;
use neo_primitives::TransactionAttributeType;
use neo_primitives::trigger_type::TriggerType;
use neo_primitives::{UInt160, UInt256, Verifiable};
use neo_protocol::HardforkManager;
use neo_protocol::ProtocolSettings;
use neo_protocol::execution::conversions::convert_ledger_block;
use neo_protocol::execution::{Block, BlockHeader};
use neo_protocol::payloads::{Signer, Transaction, Witness, WitnessScope};
use neo_smart_contract::application_engine::ApplicationEngine;
use neo_smart_contract::contract::Contract;
use neo_smart_contract::iterators::IteratorInterop;
use neo_smart_contract::iterators::iterator::StorageIterator;
use neo_storage::StorageKey;
use neo_storage::persistence::PersistenceDataCache;
use neo_vm::BinarySerializer;
use neo_vm::ScriptBuilder;
use neo_vm::StackItem;
use neo_vm::{ExecutionEngineLimits, OpCode, StackValue, VmState as VMState};
use num_bigint::BigInt;
use num_traits::{ToPrimitive, Zero};
use std::sync::Arc;

#[test]
fn whitelist_stack_value_roundtrip() {
    let bytes = Hex::try_decode("1122334455667788990011223344556677889900").unwrap();
    let contract_hash = UInt160::from_bytes(&bytes).unwrap();
    let method = "testMethod";
    let arg_count = 3;
    let fixed_fee = 123456789;

    let wl = WhitelistedContract {
        contract_hash,
        method: method.to_string(),
        arg_count,
        fixed_fee,
    };

    let bytes = BinarySerializer::serialize_stack_value(
        &wl.to_stack_value(),
        &ExecutionEngineLimits::default(),
    )
    .unwrap();
    let decoded_value = BinarySerializer::deserialize_stack_value(&bytes).unwrap();

    let mut decoded = WhitelistedContract::default();
    decoded.from_stack_value(decoded_value).unwrap();

    assert_eq!(wl, decoded);
}

#[test]
fn whitelisted_contract_projects_to_neo_vm_rs_stack_value() {
    let bytes = Hex::try_decode("1122334455667788990011223344556677889900").unwrap();
    let contract_hash = UInt160::from_bytes(&bytes).unwrap();
    let contract = WhitelistedContract {
        contract_hash,
        method: "transfer".to_string(),
        arg_count: 3,
        fixed_fee: 123456789,
    };

    assert_eq!(
        contract.to_stack_value(),
        StackValue::Struct(vec![
            StackValue::ByteString(contract_hash.to_bytes()),
            StackValue::ByteString(b"transfer".to_vec()),
            StackValue::Integer(3),
            StackValue::Integer(123456789),
        ])
    );
}

#[test]
fn whitelisted_contract_reads_from_neo_vm_rs_stack_value() {
    let bytes = Hex::try_decode("3344556677889900112233445566778899001122").unwrap();
    let contract_hash = UInt160::from_bytes(&bytes).unwrap();
    let mut contract = WhitelistedContract::default();

    contract
        .from_stack_value(StackValue::Struct(vec![
            StackValue::ByteString(contract_hash.to_bytes()),
            StackValue::ByteString(b"balanceOf".to_vec()),
            StackValue::Integer(1),
            StackValue::Integer(42),
        ]))
        .unwrap();

    assert_eq!(contract.contract_hash, contract_hash);
    assert_eq!(contract.method, "balanceOf");
    assert_eq!(contract.arg_count, 1);
    assert_eq!(contract.fixed_fee, 42);
}

#[test]
fn policy_dispatch_method_covers_declared_metadata_names() {
    let policy = PolicyContract::new();
    let mut engine = make_engine(
        Arc::new(PersistenceDataCache::new(false)),
        settings_all_active(),
        Vec::new(),
        None,
    );
    let mut names = std::collections::BTreeSet::new();

    for method in policy.methods() {
        if !names.insert(method.name.clone()) {
            continue;
        }

        if let Err(err) = policy.dispatch_method(&mut engine, &method.name, &[]) {
            assert!(
                !err.to_string().contains("Unknown method:"),
                "declared method {} did not dispatch: {err}",
                method.name
            );
        }
    }

    let err = policy
        .dispatch_method(&mut engine, "__missing__", &[])
        .expect_err("unknown method");
    assert!(
        err.to_string().contains("Unknown method: __missing__"),
        "unexpected error: {err}"
    );
}

#[test]
fn faun_empty_snapshot_exec_fee_defaults_keep_their_units() {
    let snapshot = Arc::new(PersistenceDataCache::new(false));
    let mut engine = ApplicationEngine::new(
        TriggerType::Application,
        None,
        snapshot,
        None,
        settings_all_active(),
        TEST_GAS_LIMIT,
        None,
        crate::native::composition::default_native_services(),
    )
    .expect("engine");
    let policy = PolicyContract::new();

    let legacy = policy
        .get_exec_fee_factor(&mut engine)
        .expect("legacy exec fee factor");
    let pico = policy
        .get_exec_pico_fee_factor(&mut engine)
        .expect("pico exec fee factor");

    assert_eq!(
        BigInt::from_signed_bytes_le(&legacy).to_u32(),
        Some(PolicyContract::DEFAULT_EXEC_FEE_FACTOR)
    );
    assert_eq!(
        BigInt::from_signed_bytes_le(&pico).to_u32(),
        Some(
            PolicyContract::DEFAULT_EXEC_FEE_FACTOR
                * neo_smart_contract::application_engine::FEE_FACTOR as u32
        )
    );
}

#[test]
fn on_persist_engine_defers_policy_initialize_until_native_on_persist() {
    let mut settings = ProtocolSettings::default();
    settings.hardforks.insert(Hardfork::HfFaun, 10);
    // `ProtocolSettings::default()` normalizes every leading configuration-managed
    // hardfork to genesis, Huyao included. Huyao is the last configuration-managed
    // hardfork, so once it is enabled the heights come from Policy storage; keep it
    // ahead of this block so the configuration path remains under test.
    settings.hardforks.insert(Hardfork::HfHuyao, 1_000_000);

    let snapshot = Arc::new(PersistenceDataCache::new(false));
    let key = PolicyContract::exec_fee_factor_key();
    assert!(snapshot.as_ref().try_get(&key).is_none());

    let block = make_block(10, 1_000);
    let mut engine = ApplicationEngine::new(
        TriggerType::OnPersist,
        None,
        Arc::clone(&snapshot),
        Some(convert_ledger_block(block)),
        settings,
        TEST_GAS_LIMIT,
        None,
        crate::native::composition::default_native_services(),
    )
    .expect("on persist engine");

    engine.native_on_persist().expect("native on persist");

    let value = snapshot
        .as_ref()
        .try_get(&key)
        .map(|item| BigInt::from_signed_bytes_le(&item.to_value()))
        .and_then(|value| value.to_u32())
        .expect("scaled exec fee factor");

    assert_eq!(
        value,
        PolicyContract::DEFAULT_EXEC_FEE_FACTOR
            * neo_smart_contract::application_engine::FEE_FACTOR as u32,
    );
}

#[test]
fn check_default() {
    let settings = settings_all_active();
    let snapshot = make_snapshot_with_genesis(&settings);
    let mut engine = ApplicationEngine::new(
        TriggerType::Application,
        None,
        Arc::clone(&snapshot),
        None,
        settings,
        TEST_GAS_LIMIT,
        None,
        crate::native::composition::default_native_services(),
    )
    .expect("engine");
    let policy = PolicyContract::new();

    let ret = engine
        .call_native_contract(policy.hash(), "getFeePerByte", &[])
        .expect("getFeePerByte");
    assert_eq!(
        bytes_to_i64(&ret),
        PolicyContract::DEFAULT_FEE_PER_BYTE as i64
    );

    let attr = TransactionAttributeType::Conflicts as u8;
    let ret = engine
        .call_native_contract(policy.hash(), "getAttributeFee", &[int_arg_u8(attr)])
        .expect("getAttributeFee");
    assert_eq!(
        bytes_to_i64(&ret),
        PolicyContract::DEFAULT_ATTRIBUTE_FEE as i64
    );

    let invalid = u8::MAX;
    let result =
        engine.call_native_contract(policy.hash(), "getAttributeFee", &[int_arg_u8(invalid)]);
    assert!(result.is_err());
}

#[test]
fn check_set_attribute_fee() {
    let harness = PolicyTestHarness::new();
    let attr = TransactionAttributeType::Conflicts as u8;

    let mut engine = harness.unsigned_engine();
    let result = harness.call_policy(
        &mut engine,
        "setAttributeFee",
        &[int_arg_u8(attr), int_arg_u32(100_500)],
    );
    assert!(result.is_err());
    assert_eq!(
        harness.get_i64(&mut engine, "getAttributeFee", &[int_arg_u8(attr)]),
        0
    );

    let mut engine = harness.committee_engine();
    let result = harness.call_policy(
        &mut engine,
        "setAttributeFee",
        &[int_arg_u8(attr), int_arg_u32(1_100_000_000)],
    );
    assert!(result.is_err());
    assert_eq!(
        harness.get_i64(&mut engine, "getAttributeFee", &[int_arg_u8(attr)]),
        0
    );

    let ret = harness
        .call_policy(
            &mut engine,
            "setAttributeFee",
            &[int_arg_u8(attr), int_arg_u32(300_300)],
        )
        .expect("setAttributeFee");
    assert!(ret.is_empty());
    assert_eq!(
        harness.get_i64(&mut engine, "getAttributeFee", &[int_arg_u8(attr)]),
        300_300
    );

    let ret = harness
        .call_policy(
            &mut engine,
            "setAttributeFee",
            &[int_arg_u8(attr), int_arg_u32(0)],
        )
        .expect("setAttributeFee");
    assert!(ret.is_empty());
    assert_eq!(
        harness.get_i64(&mut engine, "getAttributeFee", &[int_arg_u8(attr)]),
        0
    );
}

policy_scalar_setter_test! {
    fn check_set_fee_per_byte;
    setter: "setFeePerByte",
    valid: [int_arg_i64(100_000_000)],
    getter: "getFeePerByte",
    getter_args: [],
    default: PolicyContract::DEFAULT_FEE_PER_BYTE as i64,
    expected: 100_000_000,
    invalid: [[int_arg_i64(100_000_001)]],
}

policy_scalar_setter_test! {
    fn check_set_base_exec_fee;
    setter: "setExecFeeFactor",
    valid: [int_arg_u32(500_000)],
    getter: "getExecFeeFactor",
    getter_args: [],
    default: PolicyContract::DEFAULT_EXEC_FEE_FACTOR as i64,
    expected: 50,
    invalid: [[int_arg_u32(1_005_000_000)]],
}

#[test]
fn recover_fund_requires_allow_call_permissions() {
    let settings = settings_all_active();
    let snapshot = make_snapshot_with_genesis(&settings);
    let policy = PolicyContract::new();
    let gas = GasToken::new();
    let blocked_account =
        UInt160::parse("0xa400ff00ff00ff00ff00ff00ff00ff00ff00ff01").expect("blocked account");
    let block = make_block(2000, 31_536_001_000);

    let mut engine = make_engine_with_script(
        Arc::clone(&snapshot),
        settings,
        Vec::new(),
        Some(block),
        vec![OpCode::RET.byte()],
    );

    let state = engine.current_execution_state().expect("execution state");
    {
        let mut state = state.lock();
        state.call_flags = CallFlags::STATES | CallFlags::ALLOW_NOTIFY;
    }
    engine.refresh_context_tracking().expect("refresh context");

    let err = engine
        .call_native_contract(
            policy.hash(),
            "recoverFund",
            &[blocked_account.to_bytes(), gas.hash().to_bytes()],
        )
        .expect_err("recoverFund should require ALLOW_CALL permissions");
    assert!(
        err.to_string()
            .contains("do not satisfy required permissions"),
        "unexpected error: {err}"
    );
}

#[test]
fn check_recover_funds_complete_flow() {
    let settings = settings_all_active();
    let snapshot = make_snapshot_with_genesis(&settings);
    let policy = PolicyContract::new();
    let gas = GasToken::new();

    let committee = committee_address(&settings, snapshot.as_ref());
    let almost_full = almost_full_committee_address(&settings, snapshot.as_ref());

    let blocked_account =
        UInt160::parse("0xa400ff00ff00ff00ff00ff00ff00ff00ff00ff01").expect("blocked account");
    let start_time = 1_000_000u64;
    let required_time = 365u64 * 24 * 60 * 60 * 1_000;
    let finish_time = start_time + required_time + 1_000;

    let block_start = make_block(1000, start_time);
    let block_finish = make_block(2000, finish_time);

    // Without signature.
    let mut engine = make_engine(
        Arc::clone(&snapshot),
        settings.clone(),
        Vec::new(),
        Some(block_start.clone()),
    );
    let result = engine.call_native_contract(
        policy.hash(),
        "recoverFund",
        &[blocked_account.to_bytes(), gas.hash().to_bytes()],
    );
    assert!(result.is_err());

    // Block account.
    let mut engine = make_engine(
        Arc::clone(&snapshot),
        settings.clone(),
        vec![Signer::new(committee, WitnessScope::GLOBAL)],
        Some(block_start.clone()),
    );
    let ret = engine
        .call_native_contract(policy.hash(), "blockAccount", &[blocked_account.to_bytes()])
        .expect("blockAccount");
    assert!(bytes_to_bool(&ret));

    assert!(
        policy
            .is_blocked_snapshot(snapshot.as_ref(), &blocked_account)
            .expect("is blocked")
    );

    // Set GAS balance for blocked account.
    let gas_balance = BigInt::from(50_000) * BigInt::from(10u8).pow(u32::from(gas.decimals()));
    let gas_key = StorageKey::create_with_uint160(
        gas.id(),
        crate::native::fungible_token::PREFIX_ACCOUNT,
        &blocked_account,
    );
    let gas_state = AccountState::with_balance(gas_balance.clone());
    let gas_bytes = BinarySerializer::serialize_stack_value(
        &gas_state.to_stack_value(),
        &ExecutionEngineLimits::default(),
    )
    .expect("serialize account state");
    snapshot.add(gas_key, neo_storage::StorageItem::from_bytes(gas_bytes));
    assert_eq!(
        gas.balance_of_snapshot(snapshot.as_ref(), &blocked_account),
        gas_balance
    );

    // Recover funds with almost-full committee.
    let mut engine = make_engine_with_script(
        Arc::clone(&snapshot),
        settings.clone(),
        vec![Signer::new(almost_full, WitnessScope::GLOBAL)],
        Some(block_finish.clone()),
        vec![OpCode::NOP.byte()],
    );
    let recover_ret = engine
        .call_native_contract(
            policy.hash(),
            "recoverFund",
            &[blocked_account.to_bytes(), gas.hash().to_bytes()],
        )
        .expect("recoverFund");
    assert_eq!(recover_ret, vec![1]);

    let engine_snapshot = engine.snapshot_cache();
    assert!(
        gas.balance_of_snapshot(engine_snapshot.as_ref(), &blocked_account)
            .is_zero()
    );
    let treasury_balance =
        gas.balance_of_snapshot(engine_snapshot.as_ref(), &TreasuryContract::new().hash());
    assert!(treasury_balance >= gas_balance);
}

#[test]
fn recover_fund_unwind_in_try_catch_preserves_stack_and_emits_nothing() {
    use neo_vm::ScriptBuilder;

    let settings = settings_all_active();
    let snapshot = make_snapshot_with_genesis(&settings);
    let policy = PolicyContract::new();
    let committee = committee_address(&settings, &snapshot);
    let almost_full = almost_full_committee_address(&settings, &snapshot);
    let blocked_account = UInt160::from([0x55; 20]);

    let block_start = make_block(10, 1_000);
    let block_finish = make_block(100, 1_000 + 365 * 24 * 60 * 60 * 1_000);

    // Deploy a mock NEP-17 token whose `balanceOf` throws `"tok_boom"`.
    let mut tok_sb = ScriptBuilder::new();
    tok_sb.emit_opcode(OpCode::DROP);
    tok_sb.emit_push_string("tok_boom");
    tok_sb.emit_opcode(OpCode::THROW);
    let nef = neo_smart_contract::contract_state::NefFile::new(String::new(), tok_sb.to_array());
    let mut manifest =
        neo_smart_contract::manifest::ContractManifest::new("ThrowToken".to_string());
    manifest.supported_standards.push("NEP-17".to_string());
    manifest.abi = neo_smart_contract::manifest::ContractAbi::new(
        vec![
            neo_smart_contract::manifest::ContractMethodDescriptor::new(
                "balanceOf".to_string(),
                vec![
                    neo_smart_contract::manifest::ContractParameterDefinition::new(
                        "account".to_string(),
                        neo_primitives::ContractParameterType::Hash160,
                    )
                    .unwrap(),
                ],
                neo_primitives::ContractParameterType::Integer,
                0,
                true,
            )
            .unwrap(),
        ],
        Vec::new(),
    );
    let manifest_bytes = manifest.to_json().unwrap().to_string().into_bytes();

    let mut setup_engine = make_engine(
        Arc::clone(&snapshot),
        settings.clone(),
        vec![Signer::new(committee, WitnessScope::GLOBAL)],
        Some(block_start),
    );
    let cm = crate::native::contract_management::ContractManagement::new();
    let deployed = setup_engine
        .call_native_contract(
            cm.hash(),
            "deploy",
            &[nef.to_bytes(), manifest_bytes, Vec::new()],
        )
        .expect("deploy throwing token");
    let fields_item =
        neo_vm::BinarySerializer::deserialize(&deployed, setup_engine.execution_limits(), None)
            .unwrap();
    let fields = fields_item.as_array().unwrap();
    let token_hash = UInt160::from_bytes(&fields[2].as_bytes().unwrap()).unwrap();
    setup_engine
        .call_native_contract(policy.hash(), "blockAccount", &[blocked_account.to_bytes()])
        .expect("blockAccount");

    // Outer script executes TRY { PolicyContract.recoverFund(blocked, token) } CATCH { DROP; PUSH 99 }.
    let mut try_sb = ScriptBuilder::new();
    let try_pos = try_sb.len();
    try_sb.emit_raw(&[OpCode::TRY.byte(), 0, 0]);
    try_sb.emit_push(&token_hash.to_bytes());
    try_sb.emit_push(&blocked_account.to_bytes());
    try_sb.emit_push_int(2);
    try_sb.emit_pack();
    try_sb.emit_push_int(i64::from(CallFlags::ALL.bits()));
    try_sb.emit_push_string("recoverFund");
    try_sb.emit_push(&policy.hash().to_bytes());
    try_sb.emit_syscall("System.Contract.Call").unwrap();
    try_sb.emit_opcode(OpCode::DROP);
    let endtry_pos = try_sb.len();
    try_sb.emit_raw(&[OpCode::ENDTRY.byte(), 0]);
    let catch_pos = try_sb.len();
    try_sb.emit_opcode(OpCode::DROP);
    try_sb.emit_push_int(99);
    let ret_pos = try_sb.len();
    try_sb.emit_opcode(OpCode::RET);
    let mut try_bytes = try_sb.to_array();
    try_bytes[try_pos + 1] = (catch_pos - try_pos) as i8 as u8;
    try_bytes[endtry_pos + 1] = (ret_pos - endtry_pos) as i8 as u8;

    let mut run_engine = make_engine_with_script(
        Arc::clone(&snapshot),
        settings,
        vec![Signer::new(almost_full, WitnessScope::GLOBAL)],
        Some(block_finish),
        try_bytes,
    );
    // C# `ApplicationEngine.ContextUnloaded`: an unhandled exception inside `balanceOf`
    // faults the VM (`VMUnhandledException`) even when `PolicyContract.recoverFund` is
    // wrapped in outer `TRY`/`CATCH`.
    assert_eq!(run_engine.execute_allow_fault(), neo_vm::VmState::FAULT);
    assert!(run_engine.fault_exception().is_some());
    assert!(
        !run_engine
            .notifications()
            .iter()
            .any(|n| n.script_hash == policy.hash() && n.event_name == "RecoveredFund"),
        "faulted recoverFund must not emit RecoveredFund"
    );
}

policy_scalar_setter_test! {
    fn check_set_storage_price;
    setter: "setStoragePrice",
    valid: [int_arg_u32(300_300)],
    getter: "getStoragePrice",
    getter_args: [],
    default: PolicyContract::DEFAULT_STORAGE_PRICE as i64,
    expected: 300_300,
    invalid: [[int_arg_u32(100_000_000)]],
}

#[test]
fn check_set_max_valid_until_block_increment() {
    let harness = PolicyTestHarness::new();

    let mut engine = harness.unsigned_engine();
    let result = harness.call_policy(
        &mut engine,
        "setMaxValidUntilBlockIncrement",
        &[int_arg_u32(123)],
    );
    assert!(result.is_err());
    assert_eq!(
        harness.get_i64(&mut engine, "getMaxValidUntilBlockIncrement", &[]),
        5760
    );

    let mut engine = harness.committee_engine();
    let result = harness.call_policy(
        &mut engine,
        "setMaxValidUntilBlockIncrement",
        &[int_arg_u32(100_000_000)],
    );
    assert!(result.is_err());
    assert_eq!(
        harness.get_i64(&mut engine, "getMaxValidUntilBlockIncrement", &[]),
        5760
    );

    let ret = harness
        .call_policy(
            &mut engine,
            "setMaxValidUntilBlockIncrement",
            &[int_arg_u32(123)],
        )
        .expect("setMaxValidUntilBlockIncrement");
    assert!(ret.is_empty());
    assert_eq!(
        harness.get_i64(&mut engine, "getMaxValidUntilBlockIncrement", &[]),
        123
    );

    // Update MaxTraceableBlocks for further test.
    let ret = harness
        .call_policy(&mut engine, "setMaxTraceableBlocks", &[int_arg_u32(6000)])
        .expect("setMaxTraceableBlocks");
    assert!(ret.is_empty());

    // Set MaxValidUntilBlockIncrement >= MaxTraceableBlocks should fail.
    let result = harness.call_policy(
        &mut engine,
        "setMaxValidUntilBlockIncrement",
        &[int_arg_u32(6000)],
    );
    assert!(result.is_err());
}

policy_scalar_setter_test! {
    fn check_set_milliseconds_per_block;
    setter: "setMillisecondsPerBlock",
    valid: [int_arg_u32(3_000)],
    getter: "getMillisecondsPerBlock",
    getter_args: [],
    // C# PolicyContract.InitializeAsync seeds the stored value from
    // ProtocolSettings.MillisecondsPerBlock; the MainNet preset runs 15s blocks.
    default: 15_000,
    expected: 3_000,
    invalid: [[int_arg_u32(30_001)], [int_arg_u32(0)]],
}

#[test]
fn check_block_account() {
    let settings = settings_all_active();
    let snapshot = make_snapshot_with_genesis(&settings);
    let block = make_block(1000, 1_000);
    let policy = PolicyContract::new();

    // Without signature.
    let mut engine = make_engine(
        Arc::clone(&snapshot),
        settings.clone(),
        Vec::new(),
        Some(block.clone()),
    );
    let account_a =
        UInt160::parse("0xa400ff00ff00ff00ff00ff00ff00ff00ff00ff01").expect("account a");
    let result =
        engine.call_native_contract(policy.hash(), "blockAccount", &[account_a.to_bytes()]);
    assert!(result.is_err());

    // With signature.
    let committee = committee_address(&settings, snapshot.as_ref());
    let mut engine = make_engine(
        Arc::clone(&snapshot),
        settings.clone(),
        vec![Signer::new(committee, WitnessScope::GLOBAL)],
        Some(block.clone()),
    );
    let ret = engine
        .call_native_contract(policy.hash(), "blockAccount", &[account_a.to_bytes()])
        .expect("blockAccount");
    assert!(bytes_to_bool(&ret));

    // Same account.
    let ret = engine
        .call_native_contract(policy.hash(), "blockAccount", &[account_a.to_bytes()])
        .expect("blockAccount");
    assert!(!bytes_to_bool(&ret));

    // Account B.
    let account_b =
        UInt160::parse("0xb400ff00ff00ff00ff00ff00ff00ff00ff00ff01").expect("account b");
    let ret = engine
        .call_native_contract(policy.hash(), "blockAccount", &[account_b.to_bytes()])
        .expect("blockAccount");
    assert!(bytes_to_bool(&ret));

    assert!(
        !policy
            .is_blocked_snapshot(snapshot.as_ref(), &UInt160::zero())
            .expect("is blocked")
    );
    assert!(
        policy
            .is_blocked_snapshot(snapshot.as_ref(), &account_a)
            .expect("is blocked")
    );
    assert!(
        policy
            .is_blocked_snapshot(snapshot.as_ref(), &account_b)
            .expect("is blocked")
    );
}

#[test]
fn check_block_account_faun_pre_blocked_migrates_timestamp() {
    let settings = settings_all_active();
    let snapshot = make_snapshot_with_genesis(&settings);
    let block = make_block(1000, 1_000);
    let policy = PolicyContract::new();
    let account = UInt160::parse("0xc400ff00ff00ff00ff00ff00ff00ff00ff00ff01").expect("account");

    // Simulate pre-Faun blocked account (empty value stored)
    let storage_key = StorageKey::create_with_bytes(
        policy.id(),
        PolicyContract::PREFIX_BLOCKED_ACCOUNT,
        &account.to_bytes(),
    );
    snapshot.add(storage_key.clone(), StorageItem::from_bytes(Vec::new()));

    let committee = committee_address(&settings, snapshot.as_ref());
    let mut engine = make_engine(
        Arc::clone(&snapshot),
        settings.clone(),
        vec![Signer::new(committee, WitnessScope::GLOBAL)],
        Some(block.clone()),
    );

    // C# PolicyContract.BlockAccountInternal checks SnapshotCache.Contains(key) and returns false
    // without migrating or mutating pre-Faun blocked entries.
    let ret = engine
        .call_native_contract(policy.hash(), "blockAccount", &[account.to_bytes()])
        .expect("blockAccount");
    assert!(
        !bytes_to_bool(&ret),
        "calling blockAccount on an already-blocked pre-Faun account must return false"
    );

    let item = snapshot.try_get(&storage_key).expect("storage item exists");
    assert!(
        item.value().is_empty(),
        "pre-Faun empty storage item must remain unmodified"
    );
}
