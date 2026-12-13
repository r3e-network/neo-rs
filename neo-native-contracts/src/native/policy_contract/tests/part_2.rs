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
fn check_block_unblock_account() {
    let settings = settings_all_active();
    let snapshot = make_snapshot_with_genesis(&settings);
    let block = make_block(1000, 1_000);
    let policy = PolicyContract::new();
    let committee = committee_address(&settings, snapshot.as_ref());

    // Block without signature.
    let mut engine = make_engine(
        Arc::clone(&snapshot),
        settings.clone(),
        Vec::new(),
        Some(block.clone()),
    );
    let result =
        engine.call_native_contract(policy.hash(), "blockAccount", &[UInt160::zero().to_bytes()]);
    assert!(result.is_err());
    assert!(
        !policy
            .is_blocked_snapshot(snapshot.as_ref(), &UInt160::zero())
            .expect("is blocked")
    );

    // Block with signature.
    let mut engine = make_engine(
        Arc::clone(&snapshot),
        settings.clone(),
        vec![Signer::new(committee, WitnessScope::GLOBAL)],
        Some(block.clone()),
    );
    let ret = engine
        .call_native_contract(policy.hash(), "blockAccount", &[UInt160::zero().to_bytes()])
        .expect("blockAccount");
    assert!(bytes_to_bool(&ret));
    assert!(
        policy
            .is_blocked_snapshot(snapshot.as_ref(), &UInt160::zero())
            .expect("is blocked")
    );

    // Unblock without signature.
    let mut engine = make_engine(
        Arc::clone(&snapshot),
        settings.clone(),
        Vec::new(),
        Some(block.clone()),
    );
    let result = engine.call_native_contract(
        policy.hash(),
        "unblockAccount",
        &[UInt160::zero().to_bytes()],
    );
    assert!(result.is_err());
    assert!(
        policy
            .is_blocked_snapshot(snapshot.as_ref(), &UInt160::zero())
            .expect("is blocked")
    );

    // Unblock with signature.
    let mut engine = make_engine(
        Arc::clone(&snapshot),
        settings.clone(),
        vec![Signer::new(committee, WitnessScope::GLOBAL)],
        Some(block.clone()),
    );
    let ret = engine
        .call_native_contract(
            policy.hash(),
            "unblockAccount",
            &[UInt160::zero().to_bytes()],
        )
        .expect("unblockAccount");
    assert!(bytes_to_bool(&ret));
    assert!(
        !policy
            .is_blocked_snapshot(snapshot.as_ref(), &UInt160::zero())
            .expect("is blocked")
    );
}

#[test]
fn check_set_max_traceable_blocks() {
    let harness = PolicyTestHarness::new();

    let mut engine = harness.unsigned_engine();
    let result = harness.call_policy(&mut engine, "setMaxTraceableBlocks", &[int_arg_u32(123)]);
    assert!(result.is_err());
    assert_eq!(
        harness.get_i64(&mut engine, "getMaxTraceableBlocks", &[]),
        2_102_400
    );

    let mut engine = harness.committee_engine();
    let ret = harness
        .call_policy(&mut engine, "setMaxTraceableBlocks", &[int_arg_u32(5761)])
        .expect("setMaxTraceableBlocks");
    assert!(ret.is_empty());
    assert_eq!(
        harness.get_i64(&mut engine, "getMaxTraceableBlocks", &[]),
        5761
    );

    // Larger value should be prohibited.
    let result = harness.call_policy(&mut engine, "setMaxTraceableBlocks", &[int_arg_u32(5762)]);
    assert!(result.is_err());
}

#[test]
fn list_blocked_accounts() {
    let settings = settings_all_active();
    let snapshot = make_snapshot_with_genesis(&settings);
    let block = make_block(1000, 1_000);
    let policy = PolicyContract::new();
    let committee = committee_address(&settings, snapshot.as_ref());

    let mut engine = make_engine(
        Arc::clone(&snapshot),
        settings.clone(),
        vec![Signer::new(committee, WitnessScope::GLOBAL)],
        Some(block.clone()),
    );
    let ret = engine
        .call_native_contract(policy.hash(), "blockAccount", &[UInt160::zero().to_bytes()])
        .expect("blockAccount");
    assert!(bytes_to_bool(&ret));

    assert!(
        policy
            .is_blocked_snapshot(snapshot.as_ref(), &UInt160::zero())
            .expect("is blocked")
    );

    let mut script = ScriptBuilder::new();
    emit_dynamic_call(&mut script, &policy.hash(), "getBlockedAccounts", &[]);
    script.emit_opcode(OpCode::RET);

    let mut engine = make_engine_with_script(
        Arc::clone(&snapshot),
        settings.clone(),
        Vec::new(),
        Some(block.clone()),
        script.to_array(),
    );

    engine.execute().expect("execute");
    assert_eq!(engine.state(), VMState::HALT);

    let item = engine.result_stack().peek(0).expect("result item");
    let iterator = item
        .as_interface::<IteratorInterop>()
        .expect("iterator interface");
    let iter_id = iterator.id();
    let storage_iter = engine
        .get_storage_iterator_mut(iter_id)
        .expect("storage iterator");
    assert!(storage_iter.next());
    let value = storage_iter.value();
    let bytes = value.as_bytes().expect("bytes");
    let account = UInt160::from_bytes(&bytes).expect("account");
    assert_eq!(account, UInt160::zero());
}

#[test]
fn white_list_fee() {
    let settings = settings_all_active();
    let snapshot = make_snapshot_with_genesis(&settings);
    let policy = PolicyContract::new();
    let neo = NeoToken::new();
    let committee = committee_address(&settings, snapshot.as_ref());

    let mut script = ScriptBuilder::new();
    emit_dynamic_call(
        &mut script,
        &neo.hash(),
        "balanceOf",
        &[committee.to_bytes()],
    );
    script.emit_opcode(OpCode::RET);
    let script = script.to_array();

    // Not whitelisted.
    let mut engine = make_engine_with_script(
        Arc::clone(&snapshot),
        settings.clone(),
        vec![Signer::new(committee, WitnessScope::GLOBAL)],
        None,
        script.clone(),
    );
    engine.execute().expect("execute");
    assert_eq!(engine.state(), VMState::HALT);
    let result = engine
        .result_stack()
        .peek(0)
        .expect("result")
        .as_int()
        .expect("int");
    assert!(result.is_zero());
    // v3.11.2 dynamic pricing (all hardforks active): entry script opcodes
    // (13336) plus the native stub (3272) price units scaled by the exec fee
    // factor 30, the System.Contract.Call (2205000) and System.Contract.CallNative
    // (1130000) Huyao syscall prices, and the balanceOf CpuFee (1 << 15) scaled
    // the same way — ceil(femto / 1e7) = ceil(10835882.4) datoshi.
    assert_eq!(engine.fee_consumed(), 1_083_589);
    assert_eq!(
        policy
            .clean_whitelist(
                &mut engine,
                &ContractManagement::get_contract_from_snapshot(snapshot.as_ref(), &neo.hash())
                    .expect("contract")
                    .expect("state"),
            )
            .expect("clean whitelist"),
        0
    );
    assert!(engine.notifications().is_empty());

    // Whitelist.
    let mut engine = make_engine(
        Arc::clone(&snapshot),
        settings.clone(),
        vec![Signer::new(committee, WitnessScope::GLOBAL)],
        None,
    );
    let snapshot_before_uncommitted_change = Arc::new(snapshot.fork_isolated());
    let shared_fee_cache = engine.native_contract_cache_handle();
    // Populate a negative fee-cache entry before changing the whitelist in the
    // same transaction. The setter must invalidate it before the next call.
    engine
        .call_native_contract(neo.hash(), "balanceOf", &[committee.to_bytes()])
        .expect("balanceOf before whitelist");
    engine
        .call_native_contract(
            policy.hash(),
            "setWhitelistFeeContract",
            &[
                neo.hash().to_bytes(),
                b"balanceOf".to_vec(),
                int_arg_u32(1),
                int_arg_i64(0),
            ],
        )
        .expect("setWhitelistFeeContract");

    assert_eq!(engine.notifications().len(), 1);
    let fee_before_whitelisted_call = engine.fee_consumed();
    engine
        .call_native_contract(neo.hash(), "balanceOf", &[committee.to_bytes()])
        .expect("whitelisted balanceOf after cached miss");
    assert_eq!(engine.fee_consumed(), fee_before_whitelisted_call);

    // A different engine over the pre-transaction snapshot must not observe the
    // speculative whitelist decision, even though it shares the block cache.
    let mut next_engine = make_engine(
        snapshot_before_uncommitted_change,
        settings.clone(),
        vec![Signer::new(committee, WitnessScope::GLOBAL)],
        None,
    )
    .with_native_contract_cache_handle(shared_fee_cache);
    let fee_before_uncommitted_call = next_engine.fee_consumed();
    next_engine
        .call_native_contract(neo.hash(), "balanceOf", &[committee.to_bytes()])
        .expect("balanceOf on isolated pre-transaction state");
    assert!(next_engine.fee_consumed() > fee_before_uncommitted_call);

    // Whitelisted.
    let mut engine = make_engine_with_script(
        Arc::clone(&snapshot),
        settings.clone(),
        vec![Signer::new(committee, WitnessScope::GLOBAL)],
        None,
        script.clone(),
    );
    engine.execute().expect("execute");
    assert_eq!(engine.state(), VMState::HALT);
    let result = engine
        .result_stack()
        .peek(0)
        .expect("result")
        .as_int()
        .expect("int");
    assert!(result.is_zero());
    // Whitelisted: the callee context skips the stub opcodes, CallNative price
    // and CpuFee (fixed fee is 0), so only the entry opcodes and the
    // System.Contract.Call price are charged — ceil(665500800000 / 1e7).
    assert_eq!(engine.fee_consumed(), 66_551);

    // Clean whitelist.
    let mut engine = make_engine(
        Arc::clone(&snapshot),
        settings.clone(),
        vec![Signer::new(committee, WitnessScope::GLOBAL)],
        None,
    );
    let count = policy
        .clean_whitelist(
            &mut engine,
            &ContractManagement::get_contract_from_snapshot(snapshot.as_ref(), &neo.hash())
                .expect("contract")
                .expect("state"),
        )
        .expect("clean whitelist");
    assert_eq!(count, 1);
    assert_eq!(engine.notifications().len(), 1);
}

#[test]
fn set_whitelist_fee_contract_negative_fixed_fee() {
    let harness = PolicyTestHarness::new();
    let mut engine = harness.committee_engine_without_block();
    let result = harness.call_policy(
        &mut engine,
        "setWhitelistFeeContract",
        &[
            NeoToken::new().hash().to_bytes(),
            b"balanceOf".to_vec(),
            int_arg_u32(1),
            int_arg_i64(-1),
        ],
    );
    assert!(result.is_err());
}

#[test]
fn set_whitelist_fee_contract_when_contract_not_found() {
    let harness = PolicyTestHarness::new();
    let mut engine = harness.committee_engine_without_block();
    let random_hash = UInt160::from_bytes(&[1u8; 20]).expect("hash");
    let result = harness.call_policy(
        &mut engine,
        "setWhitelistFeeContract",
        &[
            random_hash.to_bytes(),
            b"transfer".to_vec(),
            int_arg_u32(3),
            int_arg_i64(10),
        ],
    );
    assert!(result.is_err());
}

#[test]
fn set_whitelist_fee_contract_when_contract_not_in_abi() {
    let harness = PolicyTestHarness::new();
    let mut engine = harness.committee_engine_without_block();
    let result = harness.call_policy(
        &mut engine,
        "setWhitelistFeeContract",
        &[
            NeoToken::new().hash().to_bytes(),
            b"noexists".to_vec(),
            int_arg_u32(0),
            int_arg_i64(10),
        ],
    );
    assert!(result.is_err());
}

#[test]
fn set_whitelist_fee_contract_when_arg_count_mismatch() {
    let harness = PolicyTestHarness::new();
    let mut engine = harness.committee_engine_without_block();
    let result = harness.call_policy(
        &mut engine,
        "setWhitelistFeeContract",
        &[
            NeoToken::new().hash().to_bytes(),
            b"transfer".to_vec(),
            int_arg_u32(0),
            int_arg_i64(10),
        ],
    );
    assert!(result.is_err());
}

#[test]
fn set_whitelist_fee_contract_when_not_committee() {
    let harness = PolicyTestHarness::new();
    let mut engine = harness.signer_engine_without_block(UInt160::zero());
    let result = harness.call_policy(
        &mut engine,
        "setWhitelistFeeContract",
        &[
            NeoToken::new().hash().to_bytes(),
            b"transfer".to_vec(),
            int_arg_u32(4),
            int_arg_i64(10),
        ],
    );
    assert!(result.is_err());
}

#[test]
fn set_whitelist_fee_contract_set_contract() {
    let harness = PolicyTestHarness::new();
    let mut engine = harness.committee_engine_without_block();

    harness
        .call_policy(
            &mut engine,
            "setWhitelistFeeContract",
            &[
                NeoToken::new().hash().to_bytes(),
                b"balanceOf".to_vec(),
                int_arg_u32(1),
                int_arg_i64(123_456),
            ],
        )
        .expect("setWhitelistFeeContract");

    let fixed_fee = harness
        .policy
        .get_whitelisted_fee(
            harness.snapshot.as_ref(),
            &NeoToken::new().hash(),
            "balanceOf",
            1,
        )
        .expect("get whitelisted fee");
    assert_eq!(fixed_fee, Some(123_456));
}

#[test]
fn activate_hardfork_unknown_name_raises_csharp_unknown_hardfork_exception() {
    let harness = PolicyTestHarness::new();
    let mut engine = harness.committee_engine();

    let error = harness
        .call_policy(
            &mut engine,
            "activateHardfork",
            &[b"HF_Basilisk".to_vec(), int_arg_u32(5)],
        )
        .expect_err("unknown hardfork must fault");
    assert_eq!(
        error.to_string(),
        "Unknown hardfork: HF_Basilisk. Update node software to the latest version to continue."
    );

    // C# `Blockchain.Persist` rethrows `UnknownHardforkException`, halting the
    // node. The engine exposes the typed name so the ledger can produce the
    // same halt; contract `THROW` text can never set it.
    assert_eq!(engine.fault_unknown_hardfork_name(), Some("HF_Basilisk"));
}

#[test]
fn activate_hardfork_unknown_name_requires_committee_first() {
    let harness = PolicyTestHarness::new();
    let mut engine = harness.signer_engine_without_block(UInt160::zero());

    let error = harness
        .call_policy(
            &mut engine,
            "activateHardfork",
            &[b"HF_Basilisk".to_vec(), int_arg_u32(5)],
        )
        .expect_err("non-committee caller must fault");

    // The committee check runs first (C# parity), so a random sender cannot
    // reach the unknown-hardfork branch and forge the node halt.
    assert!(!error.is_unknown_hardfork());
    assert_eq!(engine.fault_unknown_hardfork_name(), None);
}

#[test]
fn get_whitelist_fee_contracts_returns_iterable_entries() {
    let harness = PolicyTestHarness::new();
    let mut engine = harness.committee_engine();
    let target_hash = ContractManagement::new().hash();
    harness
        .call_policy(
            &mut engine,
            "setWhitelistFeeContract",
            &[
                target_hash.to_bytes(),
                b"getContract".to_vec(),
                int_arg_u32(1),
                int_arg_u32(42),
            ],
        )
        .expect("set whitelist");

    let iter_bytes = harness
        .call_policy(&mut engine, "getWhitelistFeeContracts", &[])
        .expect("getWhitelistFeeContracts must not reject FindOptions combination");
    let iterator_id = u32::from_le_bytes(iter_bytes.as_slice().try_into().expect("iterator id"));
    assert!(
        engine
            .iterator_next_internal(iterator_id)
            .expect("iterator next"),
        "expected whitelisted entry from iterator"
    );
}

#[test]
fn get_hardfork_activation_height_distinguishes_zero_from_null_over_vm_call() {
    use neo_vm::{OpCode, ScriptBuilder, StackItem};

    let settings = settings_all_active();
    let snapshot = make_snapshot_with_genesis(&settings);
    let policy = PolicyContract::new();

    // Active at height 0 (HF_Huyao) must push StackItem::Integer(0), NOT Null.
    let mut sb_zero = ScriptBuilder::new();
    sb_zero.emit_push_string("Huyao");
    sb_zero.emit_push_int(1);
    sb_zero.emit_pack();
    sb_zero.emit_push_int(i64::from(CallFlags::ALL.bits()));
    sb_zero.emit_push_string("getHardforkActivationHeight");
    sb_zero.emit_push(&policy.hash().to_bytes());
    sb_zero.emit_syscall("System.Contract.Call").unwrap();
    sb_zero.emit_opcode(OpCode::RET);

    let mut engine = make_engine_with_script(
        Arc::clone(&snapshot),
        settings.clone(),
        Vec::new(),
        None,
        sb_zero.to_array(),
    );
    assert_eq!(engine.execute_allow_fault(), neo_vm::VmState::HALT);
    assert_eq!(
        engine.result_stack().peek(0).unwrap(),
        &StackItem::from_int(0)
    );

    // Unscheduled / unknown hardfork name must push StackItem::Null.
    let mut sb_none = ScriptBuilder::new();
    sb_none.emit_push_string("HF_Unknown");
    sb_none.emit_push_int(1);
    sb_none.emit_pack();
    sb_none.emit_push_int(i64::from(CallFlags::ALL.bits()));
    sb_none.emit_push_string("getHardforkActivationHeight");
    sb_none.emit_push(&policy.hash().to_bytes());
    sb_none.emit_syscall("System.Contract.Call").unwrap();
    sb_none.emit_opcode(OpCode::RET);

    let mut engine_none =
        make_engine_with_script(snapshot, settings, Vec::new(), None, sb_none.to_array());
    assert_eq!(engine_none.execute_allow_fault(), neo_vm::VmState::HALT);
    assert!(engine_none.result_stack().peek(0).unwrap().is_null());
}

#[test]
fn hf_iara_on_chain_activation_updates_manifest_methods_and_emits_block_events() {
    use neo_vm::{OpCode, ScriptBuilder};

    let mut settings = ProtocolSettings::mainnet();
    let mut hardforks = std::collections::HashMap::new();
    for &hardfork in HardforkManager::all() {
        if hardfork.is_config_managed() {
            hardforks.insert(hardfork, 0);
        }
    }
    settings.hardforks = hardforks;

    let snapshot = make_snapshot_with_genesis(&settings);
    let policy = PolicyContract::new();
    let committee = committee_address(&settings, &snapshot);
    let target_account = UInt160::from([0x77; 20]);

    // Block 1: schedule Iara via Policy.activateHardfork("Iara", 2) -> activation height 3.
    let mut activate_engine = make_engine(
        Arc::clone(&snapshot),
        settings.clone(),
        vec![Signer::new(committee, WitnessScope::GLOBAL)],
        Some(make_block(1, 2_000)),
    );
    policy
        .activate_hardfork(
            &mut activate_engine,
            &[b"Iara".to_vec(), 2u32.to_le_bytes().to_vec()],
        )
        .expect("schedule HfIara at height 3");

    // Block 2 (pre-Iara): no AccountBlocked/AccountUnblocked events, and unblockAccount
    // succeeds with CallFlags::STATES (without ALLOW_NOTIFY) and emits no events.
    let block2 = make_block(2, 3_000);
    let mut on_persist_2 = ApplicationEngine::new(
        TriggerType::OnPersist,
        None,
        Arc::clone(&snapshot),
        Some(convert_ledger_block(block2.clone())),
        settings.clone(),
        TEST_GAS_LIMIT,
        None,
        crate::native::composition::default_native_services(),
    )
    .expect("on persist block 2");
    on_persist_2
        .native_on_persist()
        .expect("native on persist 2");
    assert!(
        !on_persist_2
            .notifications()
            .iter()
            .any(|n| n.event_name == "Update"
                && n.state == vec![StackItem::ByteString(policy.hash().to_bytes())]),
        "PolicyContract must not re-initialize before Iara activation"
    );

    let pre_state =
        ContractManagement::get_contract_from_snapshot(snapshot.as_ref(), &policy.hash())
            .expect("read policy state")
            .expect("policy contract state");
    assert!(
        !pre_state
            .manifest
            .abi
            .events
            .iter()
            .any(|e| e.name == "AccountBlocked" || e.name == "AccountUnblocked")
    );

    // Call blockAccount/unblockAccount via VM before HfIara: unblockAccount only requires STATES.
    let mut pre_block_engine = make_engine(
        Arc::clone(&snapshot),
        settings.clone(),
        vec![Signer::new(committee, WitnessScope::GLOBAL)],
        Some(block2.clone()),
    );
    assert_eq!(
        policy
            .block_account(&mut pre_block_engine, &[target_account.to_bytes()])
            .expect("pre-Iara blockAccount"),
        vec![1]
    );
    assert!(
        !pre_block_engine
            .notifications()
            .iter()
            .any(|n| n.event_name == "AccountBlocked")
    );

    let mut unblock_sb = ScriptBuilder::new();
    unblock_sb.emit_push(&target_account.to_bytes());
    unblock_sb.emit_push_int(1);
    unblock_sb.emit_pack();
    unblock_sb.emit_push_int(i64::from(CallFlags::STATES.bits()));
    unblock_sb.emit_push_string("unblockAccount");
    unblock_sb.emit_push(&policy.hash().to_bytes());
    unblock_sb.emit_syscall("System.Contract.Call").unwrap();
    unblock_sb.emit_opcode(OpCode::RET);

    let mut pre_unblock_vm = make_engine_with_script(
        Arc::clone(&snapshot),
        settings.clone(),
        vec![Signer::new(committee, WitnessScope::GLOBAL)],
        Some(block2),
        unblock_sb.to_array(),
    );
    assert_eq!(pre_unblock_vm.execute_allow_fault(), neo_vm::VmState::HALT);
    assert_eq!(
        pre_unblock_vm.result_stack().peek(0).unwrap(),
        &StackItem::from_bool(true)
    );
    assert!(
        !pre_unblock_vm
            .notifications()
            .iter()
            .any(|n| n.event_name == "AccountUnblocked")
    );

    // Block 3 (at Iara activation height): ContractManagement.OnPersist updates PolicyContract
    // manifest to expose AccountBlocked/AccountUnblocked events and requires ALLOW_NOTIFY on unblockAccount.
    let block3 = make_block(3, 4_000);
    let mut on_persist_3 = ApplicationEngine::new(
        TriggerType::OnPersist,
        None,
        Arc::clone(&snapshot),
        Some(convert_ledger_block(block3.clone())),
        settings.clone(),
        TEST_GAS_LIMIT,
        None,
        crate::native::composition::default_native_services(),
    )
    .expect("on persist block 3");
    on_persist_3
        .native_on_persist()
        .expect("native on persist 3");
    assert!(
        on_persist_3
            .notifications()
            .iter()
            .any(|n| n.event_name == "Update"
                && n.state == vec![StackItem::ByteString(policy.hash().to_bytes())]),
        "PolicyContract must update at on-chain HfIara activation height"
    );

    let post_state =
        ContractManagement::get_contract_from_snapshot(snapshot.as_ref(), &policy.hash())
            .expect("read post state")
            .expect("post contract state");
    let event_names: Vec<&str> = post_state
        .manifest
        .abi
        .events
        .iter()
        .map(|e| e.name.as_str())
        .collect();
    assert!(event_names.contains(&"AccountBlocked"));
    assert!(event_names.contains(&"AccountUnblocked"));

    // STATES alone is no longer enough for unblockAccount under HfIara.
    let mut missing_notify_vm = make_engine_with_script(
        Arc::clone(&snapshot),
        settings.clone(),
        vec![Signer::new(committee, WitnessScope::GLOBAL)],
        Some(block3.clone()),
        unblock_sb.to_array(),
    );
    assert_eq!(
        missing_notify_vm.execute_allow_fault(),
        neo_vm::VmState::FAULT
    );

    // Blocking and then unblocking emit AccountBlocked and AccountUnblocked, respectively;
    // unblocking an unblocked account returns false without emitting AccountUnblocked.
    let mut post_engine = make_engine(
        Arc::clone(&snapshot),
        settings,
        vec![Signer::new(committee, WitnessScope::GLOBAL)],
        Some(block3),
    );
    assert_eq!(
        policy
            .block_account(&mut post_engine, &[target_account.to_bytes()])
            .expect("post-Iara blockAccount"),
        vec![1]
    );
    assert_eq!(post_engine.notifications().len(), 1);
    assert_eq!(post_engine.notifications()[0].event_name, "AccountBlocked");
    assert_eq!(
        post_engine.notifications()[0].state,
        vec![StackItem::ByteString(target_account.to_bytes())]
    );

    assert_eq!(
        policy
            .unblock_account(&mut post_engine, &[target_account.to_bytes()])
            .expect("post-Iara unblockAccount"),
        vec![1]
    );
    assert_eq!(post_engine.notifications().len(), 2);
    assert_eq!(
        post_engine.notifications()[1].event_name,
        "AccountUnblocked"
    );
    assert_eq!(
        post_engine.notifications()[1].state,
        vec![StackItem::ByteString(target_account.to_bytes())]
    );

    assert_eq!(
        policy
            .unblock_account(&mut post_engine, &[target_account.to_bytes()])
            .expect("unblockAccount on non-blocked account"),
        vec![0]
    );
    assert_eq!(
        post_engine.notifications().len(),
        2,
        "unblocking an unblocked account must not emit AccountUnblocked"
    );
}

#[test]
fn set_whitelist_fee_contract_preserves_existing_method_and_arg_count_on_same_offset() {
    use neo_smart_contract::ContractState;
    use neo_smart_contract::contract_state::NefFile;
    use neo_smart_contract::manifest::ContractManifest;

    let harness = PolicyTestHarness::new();
    let contract_hash = UInt160::from_bytes(&[0x77; 20]).unwrap();
    let manifest_json = serde_json::json!({
        "name": "SharedOffsetContract",
        "groups": [],
        "features": {},
        "supportedstandards": [],
        "abi": {
            "methods": [
                {
                    "name": "methodA",
                    "parameters": [],
                    "returntype": "Void",
                    "offset": 0,
                    "safe": false
                },
                {
                    "name": "methodB",
                    "parameters": [{"name": "x", "type": "Integer"}],
                    "returntype": "Void",
                    "offset": 0,
                    "safe": false
                }
            ],
            "events": []
        },
        "permissions": [],
        "trusts": [],
        "extra": null
    });
    let manifest = ContractManifest::from_json(&manifest_json.to_string()).expect("manifest");
    let contract = ContractState::new(
        99,
        contract_hash,
        NefFile::new("test".to_string(), vec![OpCode::RET.byte()]),
        manifest,
    );
    let cm = ContractManagement::new();
    harness.snapshot.add(
        StorageKey::new(cm.id(), [vec![8u8], contract_hash.to_bytes()].concat()),
        neo_storage::StorageItem::from_bytes(
            neo_codec::SerializableExtensions::to_array(&contract).expect("serialize contract"),
        ),
    );

    let mut engine = harness.committee_engine_without_block();
    harness
        .call_policy(
            &mut engine,
            "setWhitelistFeeContract",
            &[
                contract_hash.to_bytes(),
                b"methodA".to_vec(),
                int_arg_u32(0),
                int_arg_i64(100),
            ],
        )
        .expect("whitelist methodA");

    harness
        .call_policy(
            &mut engine,
            "setWhitelistFeeContract",
            &[
                contract_hash.to_bytes(),
                b"methodB".to_vec(),
                int_arg_u32(1),
                int_arg_i64(250),
            ],
        )
        .expect("update same offset via methodB");

    let key = PolicyContract::whitelist_fee_contract_key(&contract_hash, 0);
    let stored = harness
        .snapshot
        .try_get(&key)
        .expect("stored whitelist entry");
    let decoded =
        PolicyContract::deserialize_whitelisted_contract(&stored.value_bytes()).expect("decode");
    assert_eq!(decoded.method, "methodA");
    assert_eq!(decoded.arg_count, 0);
    assert_eq!(decoded.fixed_fee, 250);
}
