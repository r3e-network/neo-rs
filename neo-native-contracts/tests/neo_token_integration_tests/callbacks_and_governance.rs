#[allow(unused_imports)]
use super::common::make_test_engine;
#[allow(unused_imports)]
use neo_native_contracts::{NativeContract, NeoToken};
#[allow(unused_imports)]
use neo_protocol::ProtocolSettings;
#[allow(unused_imports)]
use neo_storage::persistence::PersistenceDataCache;
#[allow(unused_imports)]
use num_bigint::BigInt;
#[allow(unused_imports)]
use std::sync::Arc;

#[test]
fn on_nep17_payment_inner_try_catch_catches_throw_and_halts() {
    use neo_native_contracts::ContractManagement;
    use neo_primitives::{CallFlags, ContractParameterType, TriggerType, UInt160, WitnessScope};
    use neo_protocol::payloads::{Signer, Transaction};
    use neo_protocol::witness::Witness;
    use neo_smart_contract::application_engine::ApplicationEngine;
    use neo_smart_contract::contract_state::NefFile;
    use neo_smart_contract::manifest::{
        ContractAbi, ContractEventDescriptor, ContractManifest, ContractMethodDescriptor,
        ContractParameterDefinition, ContractPermission, ContractPermissionDescriptor,
        WildCardContainer,
    };
    use neo_vm::{OpCode, ScriptBuilder, VmState};

    let settings = ProtocolSettings::testnet();
    let snapshot = Arc::new(PersistenceDataCache::new(false));
    let genesis = neo_native_contracts::genesis::create_genesis_block(&settings);
    let mut persist = ApplicationEngine::new(
        TriggerType::OnPersist,
        None,
        Arc::clone(&snapshot),
        Some(genesis.clone()),
        settings.clone(),
        50_000_000_000,
        None,
        neo_native_contracts::native::composition::default_native_services(),
    )
    .expect("persist");
    persist.native_on_persist().expect("on persist");

    // Receiver implements `onNEP17Payment` with an internal TRY { THROW } CATCH { DROP } RET.
    let mut sb = ScriptBuilder::new();
    sb.emit_instruction(OpCode::INITSLOT, &[0x00, 0x03]);
    let try_pos = sb.len();
    sb.emit_raw(&[OpCode::TRY.byte(), 0, 0]);
    sb.emit_push_string("handled_internally");
    sb.emit_opcode(OpCode::THROW);
    let endtry_pos = sb.len();
    sb.emit_raw(&[OpCode::ENDTRY.byte(), 0]);
    let catch_pos = sb.len();
    sb.emit_opcode(OpCode::DROP);
    let ret_pos = sb.len();
    sb.emit_opcode(OpCode::RET);
    let mut code = sb.to_array();
    code[try_pos + 1] = (catch_pos - try_pos) as i8 as u8;
    code[endtry_pos + 1] = (ret_pos - endtry_pos) as i8 as u8;

    let mut manifest = ContractManifest::new("InnerCatchReceiver".to_string());
    manifest.permissions = vec![ContractPermission::new(
        ContractPermissionDescriptor::Wildcard,
        WildCardContainer::Wildcard,
    )];
    manifest.abi = ContractAbi::new(
        vec![
            ContractMethodDescriptor::new(
                "onNEP17Payment".to_string(),
                vec![
                    ContractParameterDefinition::new(
                        "from".to_string(),
                        ContractParameterType::Hash160,
                    )
                    .unwrap(),
                    ContractParameterDefinition::new(
                        "amount".to_string(),
                        ContractParameterType::Integer,
                    )
                    .unwrap(),
                    ContractParameterDefinition::new(
                        "data".to_string(),
                        ContractParameterType::Any,
                    )
                    .unwrap(),
                ],
                ContractParameterType::Void,
                0,
                false,
            )
            .unwrap(),
        ],
        vec![
            ContractEventDescriptor::new(
                "StargGas".to_string(),
                vec![
                    ContractParameterDefinition::new(
                        "gas".to_string(),
                        ContractParameterType::Integer,
                    )
                    .unwrap(),
                ],
            )
            .unwrap(),
        ],
    );
    let nef = NefFile::new(String::new(), code);
    let manifest_bytes = manifest.to_json().unwrap().to_string().into_bytes();

    let bft = neo_native_contracts::native::NativeHelpers::get_bft_address(
        &settings.standby_validators(),
    );
    let cm = ContractManagement::new();
    let neo = NeoToken::new();
    let mut tx = Transaction::new();
    tx.set_signers(vec![Signer::new(bft, WitnessScope::GLOBAL)]);
    tx.set_witnesses(vec![Witness::empty()]);
    let mut engine = ApplicationEngine::new(
        TriggerType::Application,
        Some(Arc::new(tx)),
        Arc::clone(&snapshot),
        Some(genesis),
        settings,
        50_000_000_000,
        None,
        neo_native_contracts::native::composition::default_native_services(),
    )
    .expect("engine");
    engine
        .load_script(vec![OpCode::RET.byte()], CallFlags::ALL, None)
        .unwrap();
    let deployed = engine
        .call_native_contract(
            cm.hash(),
            "deploy",
            &[nef.to_bytes(), manifest_bytes, Vec::new()],
        )
        .expect("deploy");
    let item =
        neo_vm::BinarySerializer::deserialize(&deployed, engine.execution_limits(), None).unwrap();
    let receiver = UInt160::from_bytes(&item.as_array().unwrap()[2].as_bytes().unwrap()).unwrap();
    let empty_data =
        neo_vm::BinarySerializer::serialize(&neo_vm::StackItem::null(), engine.execution_limits())
            .unwrap();
    engine
        .call_native_contract(
            neo.hash(),
            "transfer",
            &[
                bft.to_bytes(),
                receiver.to_bytes(),
                BigInt::from(5).to_signed_bytes_le(),
                empty_data,
            ],
        )
        .expect("transfer succeeds when onNEP17Payment catches internally");
    engine.process_pending_native_calls().expect("callbacks");
    assert_eq!(engine.execute_allow_fault(), VmState::HALT);
    assert_eq!(
        neo.balance_of_snapshot(engine.snapshot_cache().as_ref(), &receiver)
            .unwrap(),
        BigInt::from(5)
    );
}

#[test]
fn native_callback_enforces_expected_return_value_type() {
    use neo_native_contracts::{ContractManagement, PolicyContract};
    use neo_primitives::{CallFlags, ContractParameterType, TriggerType, UInt160, WitnessScope};
    use neo_protocol::payloads::{Signer, Transaction};
    use neo_protocol::witness::Witness;
    use neo_smart_contract::application_engine::ApplicationEngine;
    use neo_smart_contract::contract_state::NefFile;
    use neo_smart_contract::manifest::{
        ContractAbi, ContractManifest, ContractMethodDescriptor, ContractParameterDefinition,
    };
    use neo_vm::{OpCode, ScriptBuilder, VmState};

    let settings = ProtocolSettings::testnet();
    let snapshot = Arc::new(PersistenceDataCache::new(false));
    let genesis = neo_native_contracts::genesis::create_genesis_block(&settings);
    let mut persist = ApplicationEngine::new(
        TriggerType::OnPersist,
        None,
        Arc::clone(&snapshot),
        Some(genesis.clone()),
        settings.clone(),
        50_000_000_000,
        None,
        neo_native_contracts::native::composition::default_native_services(),
    )
    .expect("persist");
    persist.native_on_persist().expect("on persist");

    // Deploy a NEP-17-claiming contract whose `onNEP17Payment` incorrectly returns Boolean
    // and whose `balanceOf` incorrectly returns Void.
    let mut sb = ScriptBuilder::new();
    // offset 0: onNEP17Payment(from, amount, data) -> INITSLOT 0,3; PUSH1; RET
    sb.emit_instruction(OpCode::INITSLOT, &[0x00, 0x03]);
    sb.emit_opcode(OpCode::PUSH1);
    sb.emit_opcode(OpCode::RET);
    let balance_offset = sb.len() as i32;
    // balanceOf(account) -> INITSLOT 0,1; RET (returns Void)
    sb.emit_instruction(OpCode::INITSLOT, &[0x00, 0x01]);
    sb.emit_opcode(OpCode::RET);
    let nef = NefFile::new(String::new(), sb.to_array());

    let mut manifest = ContractManifest::new("BadReturnContract".to_string());
    manifest.supported_standards = vec!["NEP-17".to_string()];
    manifest.abi = ContractAbi::new(
        vec![
            ContractMethodDescriptor::new(
                "onNEP17Payment".to_string(),
                vec![
                    ContractParameterDefinition::new(
                        "from".to_string(),
                        ContractParameterType::Hash160,
                    )
                    .unwrap(),
                    ContractParameterDefinition::new(
                        "amount".to_string(),
                        ContractParameterType::Integer,
                    )
                    .unwrap(),
                    ContractParameterDefinition::new(
                        "data".to_string(),
                        ContractParameterType::Any,
                    )
                    .unwrap(),
                ],
                ContractParameterType::Boolean,
                0,
                false,
            )
            .unwrap(),
            ContractMethodDescriptor::new(
                "balanceOf".to_string(),
                vec![
                    ContractParameterDefinition::new(
                        "account".to_string(),
                        ContractParameterType::Hash160,
                    )
                    .unwrap(),
                ],
                ContractParameterType::Void,
                balance_offset,
                true,
            )
            .unwrap(),
        ],
        Vec::new(),
    );
    let manifest_bytes = manifest.to_json().unwrap().to_string().into_bytes();

    let bft = neo_native_contracts::native::NativeHelpers::get_bft_address(
        &settings.standby_validators(),
    );
    let cm = ContractManagement::new();
    let neo = NeoToken::new();
    let policy = PolicyContract::new();
    let mut tx = Transaction::new();
    tx.set_signers(vec![Signer::new(bft, WitnessScope::GLOBAL)]);
    tx.set_witnesses(vec![Witness::empty()]);
    let mut engine = ApplicationEngine::new(
        TriggerType::Application,
        Some(Arc::new(tx)),
        Arc::clone(&snapshot),
        Some(genesis),
        settings,
        50_000_000_000,
        None,
        neo_native_contracts::native::composition::default_native_services(),
    )
    .expect("engine");
    engine
        .load_script(vec![OpCode::RET.byte()], CallFlags::ALL, None)
        .unwrap();
    let deployed = engine
        .call_native_contract(
            cm.hash(),
            "deploy",
            &[nef.to_bytes(), manifest_bytes, Vec::new()],
        )
        .expect("deploy");
    let item =
        neo_vm::BinarySerializer::deserialize(&deployed, engine.execution_limits(), None).unwrap();
    let bad_contract =
        UInt160::from_bytes(&item.as_array().unwrap()[2].as_bytes().unwrap()).unwrap();

    // Case A: onNEP17Payment declaring Boolean (not Void) must fail before running callback.
    let err = engine
        .call_from_native_contract_dynamic(
            &neo.hash(),
            &bad_contract,
            "onNEP17Payment",
            false,
            vec![
                neo_vm::StackItem::null(),
                neo_vm::StackItem::from_int(1),
                neo_vm::StackItem::null(),
            ],
        )
        .expect_err("non-Void onNEP17Payment must fail");
    assert!(err.to_string().contains("return value type does not match"));

    // Case B: Policy.recoverFund calling `balanceOf` declaring Void must fault (not fallback to 0).
    let blocked_account = UInt160::from([0x55; 20]);
    let err = engine
        .call_from_native_contract_dynamic(
            &policy.hash(),
            &bad_contract,
            "balanceOf",
            true,
            vec![neo_vm::StackItem::from_byte_string(
                blocked_account.to_bytes(),
            )],
        )
        .expect_err("Void balanceOf must fail return-type match");
    assert!(err.to_string().contains("return value type does not match"));
    assert_ne!(engine.state(), VmState::FAULT);
}

#[test]
fn post_persist_hf_gorgon_skips_unregistered_committee_member_reward() {
    use neo_primitives::Hardfork;
    use neo_primitives::TriggerType;
    use neo_smart_contract::application_engine::ApplicationEngine;

    let mut settings = ProtocolSettings::testnet();
    settings.hardforks.insert(Hardfork::HfGorgon, 0);
    let snapshot = Arc::new(PersistenceDataCache::new(false));
    let genesis = neo_native_contracts::genesis::create_genesis_block(&settings);
    let mut persist0 = ApplicationEngine::new(
        TriggerType::OnPersist,
        None,
        Arc::clone(&snapshot),
        Some(genesis.clone()),
        settings.clone(),
        50_000_000_000,
        None,
        neo_native_contracts::native::composition::default_native_services(),
    )
    .expect("persist0");
    persist0.native_on_persist().expect("on_persist 0");

    let neo = NeoToken::new();
    let committee_keys = neo
        .committee_from_snapshot(snapshot.as_ref())
        .expect("committee");
    let first_member = committee_keys[0].clone();

    // Seed candidate entry with positive votes but `registered = false`.
    let candidate_key =
        neo_storage::StorageKey::create_with_bytes(neo.id(), 33, first_member.as_bytes());
    let candidate_bytes = neo_vm::BinarySerializer::serialize_stack_value(
        &neo_vm::StackValue::Struct(vec![
            neo_vm::StackValue::Boolean(false),
            neo_vm::StackValue::Integer(100_000),
        ]),
        &neo_vm::ExecutionEngineLimits::default(),
    )
    .unwrap();
    snapshot.update(
        candidate_key,
        neo_storage::StorageItem::from_bytes(candidate_bytes),
    );

    // Trigger PostPersist on a committee-refresh height (block index 21 = settings.validators_count * 3 or committee.len()).
    let mut refresh_block = genesis;
    refresh_block.header.set_index(committee_keys.len() as u32);
    let mut post_persist = ApplicationEngine::new(
        TriggerType::PostPersist,
        None,
        Arc::clone(&snapshot),
        Some(refresh_block),
        settings,
        50_000_000_000,
        None,
        neo_native_contracts::native::composition::default_native_services(),
    )
    .expect("post_persist");
    post_persist.native_post_persist().expect("post_persist ok");

    // Prefix 23 is PREFIX_VOTER_REWARD_PER_COMMITTEE in NeoToken; unregistered candidate must not gain a reward entry.
    use neo_storage::persistence::ReadOnlyStoreGeneric as _;
    let reward_key =
        neo_storage::StorageKey::create_with_bytes(neo.id(), 23, first_member.as_bytes());
    assert!(
        snapshot.try_get(&reward_key).is_none(),
        "unregistered candidate under HF_Gorgon must receive no voter reward entry"
    );
}

#[test]
fn set_register_price_rejects_int64_overflow() {
    use neo_primitives::{CallFlags, TriggerType, WitnessScope};
    use neo_protocol::payloads::{Signer, Transaction};
    use neo_protocol::witness::Witness;
    use neo_smart_contract::application_engine::ApplicationEngine;
    use neo_vm::OpCode;

    let settings = ProtocolSettings::default_settings();
    let snapshot = Arc::new(PersistenceDataCache::new(false));
    let genesis = neo_native_contracts::genesis::create_genesis_block(&settings);
    let mut persist = ApplicationEngine::new(
        TriggerType::OnPersist,
        None,
        Arc::clone(&snapshot),
        Some(genesis),
        settings.clone(),
        50_000_000_000,
        None,
        neo_native_contracts::native::composition::default_native_services(),
    )
    .expect("persist");
    persist.native_on_persist().expect("on persist");

    let committee = neo_native_contracts::native::NativeHelpers::committee_address(
        &settings,
        Some(snapshot.as_ref()),
    );

    let mut tx = Transaction::new();
    tx.set_signers(vec![Signer::new(committee, WitnessScope::GLOBAL)]);
    tx.set_witnesses(vec![Witness::empty()]);
    let mut engine = ApplicationEngine::new(
        TriggerType::Application,
        Some(Arc::new(tx)),
        Arc::clone(&snapshot),
        None,
        settings,
        50_000_000_000,
        None,
        neo_native_contracts::native::composition::default_native_services(),
    )
    .expect("engine");
    engine
        .load_script(vec![OpCode::RET.byte()], CallFlags::ALL, None)
        .expect("load script");

    let neo = NeoToken::new();
    let overflow = (BigInt::from(i64::MAX) + BigInt::from(1u8)).to_signed_bytes_le();
    let err = engine
        .call_native_contract(neo.hash(), "setRegisterPrice", &[overflow])
        .expect_err("register price > i64::MAX must fail");
    assert!(err.to_string().contains("Int64"));

    let max_ok = BigInt::from(i64::MAX).to_signed_bytes_le();
    engine
        .call_native_contract(neo.hash(), "setRegisterPrice", &[max_ok])
        .expect("i64::MAX register price must succeed");
}

#[test]
fn hf_huyao_native_callback_retains_native_args_until_callback_unload() {
    use neo_native_contracts::native::ContractManagement;
    use neo_primitives::{CallFlags, ContractParameterType, Hardfork, TriggerType, WitnessScope};
    use neo_protocol::payloads::{Signer, Transaction};
    use neo_protocol::witness::Witness;
    use neo_smart_contract::application_engine::ApplicationEngine;
    use neo_smart_contract::contract_state::NefFile;
    use neo_smart_contract::manifest::{
        ContractAbi, ContractEventDescriptor, ContractManifest, ContractMethodDescriptor,
        ContractParameterDefinition, ContractPermission, ContractPermissionDescriptor,
        WildCardContainer,
    };
    use neo_vm::{OpCode, ScriptBuilder};

    let mut settings = ProtocolSettings::testnet();
    for hf in Hardfork::all() {
        settings.hardforks.insert(hf, 0);
    }
    let snapshot = Arc::new(PersistenceDataCache::new(false));
    let genesis = neo_native_contracts::genesis::create_genesis_block(&settings);
    let mut persist = ApplicationEngine::new(
        TriggerType::OnPersist,
        None,
        Arc::clone(&snapshot),
        Some(genesis.clone()),
        settings.clone(),
        50_000_000_000,
        None,
        neo_native_contracts::native::composition::default_native_services(),
    )
    .expect("persist");
    persist.native_on_persist().expect("on persist");

    // Receiver implements `onNEP17Payment(from, amount, data)` and overwrites `data`
    // (`PUSHNULL; STARG2`) while measuring GAS before & after `STARG2`.
    // Because CallNative retains the native arguments on its stack until the callback
    // unloads cleanly, `STARG2` drops refcount from 2 -> 1 (not 1 -> 0), so nested
    // array elements in `data` are NOT collected during `STARG2` (identical gas cost
    // for empty `[]` vs 8-element `[1..8]`).
    let mut sb = ScriptBuilder::new();
    sb.emit_instruction(OpCode::INITSLOT, &[0x02, 0x03]);
    sb.emit_syscall("System.Runtime.GasLeft").unwrap();
    sb.emit_opcode(OpCode::STLOC0);
    sb.emit_opcode(OpCode::PUSHNULL);
    sb.emit_opcode(OpCode::STARG2);
    sb.emit_syscall("System.Runtime.GasLeft").unwrap();
    sb.emit_opcode(OpCode::STLOC1);
    sb.emit_opcode(OpCode::LDLOC0);
    sb.emit_opcode(OpCode::LDLOC1);
    sb.emit_opcode(OpCode::SUB);
    sb.emit_push_int(1);
    sb.emit_pack();
    sb.emit_push_string("StargGas");
    sb.emit_syscall("System.Runtime.Notify").unwrap();
    sb.emit_opcode(OpCode::RET);

    let mut manifest = ContractManifest::new("RefCountProbeReceiver".to_string());
    manifest.permissions = vec![ContractPermission::new(
        ContractPermissionDescriptor::Wildcard,
        WildCardContainer::Wildcard,
    )];
    manifest.abi = ContractAbi::new(
        vec![
            ContractMethodDescriptor::new(
                "onNEP17Payment".to_string(),
                vec![
                    ContractParameterDefinition::new(
                        "from".to_string(),
                        ContractParameterType::Hash160,
                    )
                    .unwrap(),
                    ContractParameterDefinition::new(
                        "amount".to_string(),
                        ContractParameterType::Integer,
                    )
                    .unwrap(),
                    ContractParameterDefinition::new(
                        "data".to_string(),
                        ContractParameterType::Any,
                    )
                    .unwrap(),
                ],
                ContractParameterType::Void,
                0,
                false,
            )
            .unwrap(),
        ],
        vec![
            ContractEventDescriptor::new(
                "StargGas".to_string(),
                vec![
                    ContractParameterDefinition::new(
                        "gas".to_string(),
                        ContractParameterType::Integer,
                    )
                    .unwrap(),
                ],
            )
            .unwrap(),
        ],
    );
    let nef = NefFile::new(String::new(), sb.to_array());
    let manifest_bytes = manifest.to_json().unwrap().to_string().into_bytes();

    let bft = neo_native_contracts::native::NativeHelpers::get_bft_address(
        &settings.standby_validators(),
    );
    let cm = ContractManagement::new();
    let neo = NeoToken::new();
    let mut tx = Transaction::new();
    tx.set_signers(vec![Signer::new(bft, WitnessScope::GLOBAL)]);
    tx.set_witnesses(vec![Witness::empty()]);

    let mut deploy_engine = ApplicationEngine::new(
        TriggerType::Application,
        Some(Arc::new(tx.clone())),
        Arc::clone(&snapshot),
        Some(genesis.clone()),
        settings.clone(),
        50_000_000_000,
        None,
        neo_native_contracts::native::composition::default_native_services(),
    )
    .expect("deploy engine");
    deploy_engine
        .load_script(vec![OpCode::RET.byte()], CallFlags::ALL, None)
        .unwrap();
    let deployed = deploy_engine
        .call_native_contract(
            cm.hash(),
            "deploy",
            &[nef.to_bytes(), manifest_bytes, Vec::new()],
        )
        .expect("deploy");
    deploy_engine.execute().expect("commit deploy");
    let deployed_item =
        neo_vm::BinarySerializer::deserialize(&deployed, deploy_engine.execution_limits(), None)
            .unwrap();
    let receiver_hash = neo_primitives::UInt160::from_bytes(
        &deployed_item.as_array().unwrap()[2].as_bytes().unwrap(),
    )
    .unwrap();

    let measure_starg_gas = |element_count: i64| -> BigInt {
        let mut call_sb = ScriptBuilder::new();
        if element_count == 0 {
            call_sb.emit_opcode(OpCode::NEWARRAY0);
        } else {
            call_sb.emit_push_int(element_count);
            call_sb.emit_opcode(OpCode::NEWARRAY);
        }
        call_sb.emit_push_int(1);
        call_sb.emit_push(&receiver_hash.to_bytes());
        call_sb.emit_push(&bft.to_bytes());
        call_sb.emit_push_int(4);
        call_sb.emit_pack();
        call_sb.emit_push_int(i64::from(CallFlags::ALL.bits()));
        call_sb.emit_push_string("transfer");
        call_sb.emit_push(&neo.hash().to_bytes());
        call_sb.emit_syscall("System.Contract.Call").unwrap();
        call_sb.emit_opcode(OpCode::ASSERT);
        call_sb.emit_opcode(OpCode::RET);

        let mut engine = ApplicationEngine::new(
            TriggerType::Application,
            Some(Arc::new(tx.clone())),
            Arc::clone(&snapshot),
            Some(genesis.clone()),
            settings.clone(),
            50_000_000_000,
            None,
            neo_native_contracts::native::composition::default_native_services(),
        )
        .expect("run engine");
        engine
            .load_script(call_sb.to_array(), CallFlags::ALL, None)
            .unwrap();
        engine.execute().expect("transfer succeeds");
        let probe = engine
            .notifications()
            .iter()
            .find(|n| n.event_name == "StargGas")
            .expect("StargGas notification");
        probe.state[0].as_int().expect("gas delta int")
    };

    let empty_array_gas = measure_starg_gas(0);
    let large_array_gas = measure_starg_gas(500);
    let diff = if large_array_gas >= empty_array_gas {
        &large_array_gas - &empty_array_gas
    } else {
        &empty_array_gas - &large_array_gas
    };
    assert!(
        diff <= BigInt::from(1u8),
        "compound `data` must still be referenced on native frame during onNEP17Payment: empty={empty_array_gas} large={large_array_gas}"
    );
}

#[test]
fn uncaught_throw_preserves_invocation_stack_and_on_fault_clears_notifications() {
    use neo_native_contracts::native::ContractManagement;
    use neo_primitives::{CallFlags, TriggerType, WitnessScope};
    use neo_protocol::payloads::{Signer, Transaction};
    use neo_protocol::witness::Witness;
    use neo_smart_contract::application_engine::ApplicationEngine;
    use neo_smart_contract::contract_state::NefFile;
    use neo_smart_contract::manifest::{
        ContractAbi, ContractManifest, ContractMethodDescriptor, ContractPermission,
        ContractPermissionDescriptor, WildCardContainer,
    };
    use neo_vm::{OpCode, ScriptBuilder, VmState};

    let settings = ProtocolSettings::testnet();
    let snapshot = Arc::new(PersistenceDataCache::new(false));
    let genesis = neo_native_contracts::genesis::create_genesis_block(&settings);
    let mut persist = ApplicationEngine::new(
        TriggerType::OnPersist,
        None,
        Arc::clone(&snapshot),
        Some(genesis.clone()),
        settings.clone(),
        50_000_000_000,
        None,
        neo_native_contracts::native::composition::default_native_services(),
    )
    .expect("persist");
    persist.native_on_persist().expect("on persist");

    // Deploy a child contract that emits a notification and immediately executes THROW.
    let mut child_sb = ScriptBuilder::new();
    child_sb.emit_opcode(OpCode::NEWARRAY0);
    child_sb.emit_push_string("BeforeThrow");
    child_sb.emit_syscall("System.Runtime.Notify").unwrap();
    child_sb.emit_push_string("boom");
    child_sb.emit_opcode(OpCode::THROW);

    let mut manifest = ContractManifest::new("NotifyThenThrow".to_string());
    manifest.permissions = vec![ContractPermission::new(
        ContractPermissionDescriptor::Wildcard,
        WildCardContainer::Wildcard,
    )];
    manifest.abi = ContractAbi::new(
        vec![
            ContractMethodDescriptor::new(
                "run".to_string(),
                Vec::new(),
                neo_primitives::ContractParameterType::Void,
                0,
                false,
            )
            .unwrap(),
        ],
        Vec::new(),
    );
    let nef = NefFile::new(String::new(), child_sb.to_array());
    let manifest_bytes = manifest.to_json().unwrap().to_string().into_bytes();

    let cm = ContractManagement::new();
    let mut tx = Transaction::new();
    tx.set_signers(vec![Signer::new(
        neo_primitives::UInt160::zero(),
        WitnessScope::NONE,
    )]);
    tx.set_witnesses(vec![Witness::empty()]);

    let mut engine = ApplicationEngine::new(
        TriggerType::Application,
        Some(Arc::new(tx)),
        Arc::clone(&snapshot),
        Some(genesis),
        settings,
        50_000_000_000,
        None,
        neo_native_contracts::native::composition::default_native_services(),
    )
    .expect("engine");
    engine
        .load_script(vec![OpCode::RET.byte()], CallFlags::ALL, None)
        .unwrap();
    let deployed = engine
        .call_native_contract(
            cm.hash(),
            "deploy",
            &[nef.to_bytes(), manifest_bytes, Vec::new()],
        )
        .expect("deploy");
    let deployed_item =
        neo_vm::BinarySerializer::deserialize(&deployed, engine.execution_limits(), None).unwrap();
    let child_hash = neo_primitives::UInt160::from_bytes(
        &deployed_item.as_array().unwrap()[2].as_bytes().unwrap(),
    )
    .unwrap();

    let mut caller_sb = ScriptBuilder::new();
    caller_sb.emit_opcode(OpCode::NEWARRAY0);
    caller_sb.emit_push_int(i64::from(CallFlags::ALL.bits()));
    caller_sb.emit_push_string("run");
    caller_sb.emit_push(&child_hash.to_bytes());
    caller_sb.emit_syscall("System.Contract.Call").unwrap();
    caller_sb.emit_opcode(OpCode::RET);

    engine
        .load_script(caller_sb.to_array(), CallFlags::ALL, None)
        .unwrap();
    assert_eq!(engine.execute_allow_fault(), VmState::FAULT);
    // C# JumpTable.ExecuteThrow leaves the invocation stack intact on uncaught THROW;
    // C# ApplicationEngine.OnFault clears notifications on FAULT.
    assert!(
        engine.invocation_stack().len() >= 2,
        "uncaught THROW must preserve caller+callee frames on invocation_stack"
    );
    assert!(engine.current_context().is_some());
    assert!(
        engine.notifications().is_empty(),
        "ApplicationEngine.OnFault clears notifications on FAULT"
    );
}
