#![allow(unused_imports)]

use super::*;

use super::super::*;
use crate::application_engine::ApplicationEngine;
use crate::contract::Contract;
use crate::genesis::create_genesis_block;
use crate::iterators::IteratorInterop;
use crate::iterators::iterator::StorageIterator;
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
use neo_protocol::payloads::{Block, Signer, Transaction, Witness, WitnessScope};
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

    // Neo v3.11.6 (PR #4928): contract fee whitelist has been removed.
    let mut engine = make_engine(
        Arc::clone(&snapshot),
        settings.clone(),
        vec![Signer::new(committee, WitnessScope::GLOBAL)],
        None,
    );
    let err = engine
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
        .expect_err("setWhitelistFeeContract must fail in v3.11.6");
    assert!(
        err.to_string()
            .contains("Contract fee whitelist has been removed."),
        "unexpected error: {err}"
    );
    let err = engine
        .call_native_contract(
            policy.hash(),
            "removeWhitelistFeeContract",
            &[neo.hash().to_bytes(), b"balanceOf".to_vec(), int_arg_u32(1)],
        )
        .expect_err("removeWhitelistFeeContract must fail in v3.11.6");
    assert!(
        err.to_string()
            .contains("Contract fee whitelist has been removed."),
        "unexpected error: {err}"
    );
    assert!(engine.notifications().is_empty());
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
fn set_whitelist_fee_contract_is_removed_in_v3_11_6() {
    let harness = PolicyTestHarness::new();
    let mut engine = harness.committee_engine_without_block();

    let err = harness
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
        .expect_err("setWhitelistFeeContract must fail in v3.11.6");
    assert!(
        err.to_string()
            .contains("Contract fee whitelist has been removed.")
    );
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
fn get_whitelist_fee_contracts_returns_empty_iterator_in_v3_11_6() {
    let harness = PolicyTestHarness::new();
    let mut engine = harness.committee_engine();
    let iter_bytes = harness
        .call_policy(&mut engine, "getWhitelistFeeContracts", &[])
        .expect("getWhitelistFeeContracts must return empty iterator");
    let iterator_id = u32::from_le_bytes(iter_bytes.as_slice().try_into().expect("iterator id"));
    assert!(
        !engine
            .iterator_next_internal(iterator_id)
            .expect("iterator next"),
        "v3.11.6 getWhitelistFeeContracts must return an empty iterator"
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
fn policy_forks_require_ordered_schedules_and_freeze_at_activation() {
    use Hardfork::{HfHuyao, HfIara, HfJackalope};

    let mut harness = PolicyTestHarness::new();
    harness.block = make_block(126, 127_000);
    // This harness deliberately supplies genesis entries for every fork.
    // Only entries through Huyao may be copied into Policy storage.
    let stored = |fork| {
        PolicyContract::try_get_activation_height_from_storage(harness.snapshot.as_ref(), fork)
    };
    assert_eq!(stored(HfHuyao), Some(0));
    assert_eq!(stored(HfIara), None);
    assert_eq!(stored(HfJackalope), None);

    let schedule = |fork: Hardfork, delay| {
        let mut engine = harness.committee_engine();
        let before = stored(fork);
        let result = harness.call_policy(
            &mut engine,
            "activateHardfork",
            &[fork.raw_name().as_bytes().to_vec(), int_arg_u32(delay)],
        );
        if result.is_ok() {
            assert_eq!(stored(fork), Some(126 + delay));
            assert_eq!(engine.notifications().len(), 1);
            assert_eq!(
                engine.notifications()[0].event_name,
                "HardforkActivationScheduled"
            );
        } else {
            assert_eq!(stored(fork), before);
            assert!(engine.notifications().is_empty());
        }
        result
    };
    assert!(schedule(HfHuyao, 1).is_err());
    assert!(schedule(HfJackalope, 2).is_err()); // Missing immediate predecessor.
    assert!(schedule(HfIara, 0).is_err());
    assert!(schedule(HfIara, u32::MAX).is_err());
    schedule(HfIara, 2).expect("schedule Iara at 128");
    assert!(schedule(HfJackalope, 1).is_err());
    // C# PolicyContract.ActivateHardfork rejects strict inversions only.
    schedule(HfJackalope, 2).expect("equal activation heights are valid");
    assert!(schedule(HfJackalope, 2).is_err()); // No-op reschedule.
    schedule(HfJackalope, 4).expect("move pending Jackalope to 130");
    assert!(schedule(HfIara, 5).is_err());

    // Recreate the engine at each height so reads include persisted Policy
    // values, including the positive signed-integer encoding of height 128.
    for height in 127..=131 {
        harness.block = make_block(height, u64::from(height + 1) * 1_000);
        let mut engine = harness.committee_engine();
        assert_eq!(
            engine.has_hardfork_activation_at(height),
            matches!(height, 128 | 130)
        );
        for (fork, activation) in [(HfIara, 128), (HfJackalope, 130)] {
            let name = fork.raw_name().as_bytes().to_vec();
            assert_eq!(
                harness.get_i64(
                    &mut engine,
                    "getHardforkActivationHeight",
                    std::slice::from_ref(&name)
                ),
                i64::from(activation)
            );
            assert_eq!(engine.hardfork_activation_height(fork), Some(activation));
            assert_eq!(engine.is_hardfork_enabled(fork), height >= activation);
            assert_eq!(
                PolicyContract::is_hardfork_enabled(
                    &harness.settings,
                    harness.snapshot.as_ref(),
                    fork,
                    height
                ),
                height >= activation
            );
            if height >= activation {
                let mut reschedule = harness.committee_engine();
                assert!(
                    harness
                        .call_policy(&mut reschedule, "activateHardfork", &[name, int_arg_u32(1)])
                        .is_err()
                );
                assert!(reschedule.notifications().is_empty());
                assert_eq!(stored(fork), Some(activation));
            }
        }
    }
}

#[test]
fn hf_iara_on_chain_activation_preserves_v3_11_3_manifest_and_unblock_flags() {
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
    assert!(
        activate_engine
            .notifications()
            .iter()
            .any(|n| n.event_name == "HardforkActivationScheduled")
    );

    // Block 3 (at Iara activation height): v3.11.6 PolicyContract exposes
    // AccountBlocked/AccountUnblocked events, deprecates whitelist methods, and
    // upgrades unblockAccount to require CallFlags::STATES | CallFlags::ALLOW_NOTIFY.
    let block3 = make_block(3, 4_000);
    let mut on_persist_3 = ApplicationEngine::new(
        TriggerType::OnPersist,
        None,
        Arc::clone(&snapshot),
        Some(block3.clone()),
        settings.clone(),
        TEST_GAS_LIMIT,
        None,
        crate::native::composition::default_native_services(),
    )
    .expect("on persist block 3");
    on_persist_3
        .native_on_persist()
        .expect("native on persist 3");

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
    assert!(
        !post_state
            .manifest
            .abi
            .methods
            .iter()
            .any(|m| m.name == "setWhitelistFeeContract"
                || m.name == "removeWhitelistFeeContract"
                || m.name == "getWhitelistFeeContracts")
    );

    let mut post_engine = make_engine(
        Arc::clone(&snapshot),
        settings.clone(),
        vec![Signer::new(committee, WitnessScope::GLOBAL)],
        Some(block3.clone()),
    );
    assert!(post_engine.is_hardfork_enabled(Hardfork::HfIara));
    assert_eq!(
        policy
            .block_account(&mut post_engine, &[target_account.to_bytes()])
            .expect("blockAccount under v3.11.6"),
        vec![1]
    );
    assert!(
        post_engine
            .notifications()
            .iter()
            .any(|n| n.event_name == "AccountBlocked")
    );

    // Without ALLOW_NOTIFY, unblockAccount faults under HF_Iara.
    let mut unblock_no_notify_sb = ScriptBuilder::new();
    unblock_no_notify_sb.emit_push(&target_account.to_bytes());
    unblock_no_notify_sb.emit_push_int(1);
    unblock_no_notify_sb.emit_pack();
    unblock_no_notify_sb.emit_push_int(i64::from(CallFlags::STATES.bits()));
    unblock_no_notify_sb.emit_push_string("unblockAccount");
    unblock_no_notify_sb.emit_push(&policy.hash().to_bytes());
    unblock_no_notify_sb
        .emit_syscall("System.Contract.Call")
        .unwrap();
    unblock_no_notify_sb.emit_opcode(OpCode::RET);

    let mut unblock_denied = make_engine_with_script(
        Arc::clone(&snapshot),
        settings.clone(),
        vec![Signer::new(committee, WitnessScope::GLOBAL)],
        Some(block3.clone()),
        unblock_no_notify_sb.to_array(),
    );
    assert_eq!(unblock_denied.execute_allow_fault(), neo_vm::VmState::FAULT);

    // With STATES | ALLOW_NOTIFY, unblockAccount succeeds and emits AccountUnblocked.
    let mut unblock_sb = ScriptBuilder::new();
    unblock_sb.emit_push(&target_account.to_bytes());
    unblock_sb.emit_push_int(1);
    unblock_sb.emit_pack();
    unblock_sb.emit_push_int(i64::from(
        (CallFlags::STATES | CallFlags::ALLOW_NOTIFY).bits(),
    ));
    unblock_sb.emit_push_string("unblockAccount");
    unblock_sb.emit_push(&policy.hash().to_bytes());
    unblock_sb.emit_syscall("System.Contract.Call").unwrap();
    unblock_sb.emit_opcode(OpCode::RET);

    let mut unblock_vm = make_engine_with_script(
        Arc::clone(&snapshot),
        settings,
        vec![Signer::new(committee, WitnessScope::GLOBAL)],
        Some(block3),
        unblock_sb.to_array(),
    );
    assert_eq!(unblock_vm.execute_allow_fault(), neo_vm::VmState::HALT);
    assert_eq!(
        unblock_vm.result_stack().peek(0).unwrap(),
        &StackItem::from_bool(true)
    );
    assert!(
        unblock_vm
            .notifications()
            .iter()
            .any(|n| n.event_name == "AccountUnblocked")
    );
}

#[test]
fn whitelist_methods_are_deprecated_at_hf_iara() {
    let harness = PolicyTestHarness::new();
    let policy = PolicyContract::new();
    for name in [
        "setWhitelistFeeContract",
        "removeWhitelistFeeContract",
        "getWhitelistFeeContracts",
    ] {
        let method = policy
            .methods()
            .iter()
            .find(|m| m.name == name)
            .expect("whitelist method metadata");
        assert_eq!(method.active_in, Some(Hardfork::HfFaun));
        assert_eq!(method.deprecated_in, Some(Hardfork::HfIara));
    }

    let mut engine = harness.committee_engine_without_block();
    let err = harness
        .call_policy(
            &mut engine,
            "removeWhitelistFeeContract",
            &[
                NeoToken::new().hash().to_bytes(),
                b"balanceOf".to_vec(),
                int_arg_u32(1),
            ],
        )
        .expect_err("removeWhitelistFeeContract must fail in v3.11.6");
    assert!(
        err.to_string()
            .contains("Contract fee whitelist has been removed.")
    );
}
