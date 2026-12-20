//! C# Neo v3.11.3 `UT_ContractScriptPointers` parity suite covering `CALLA`,
//! `EQUAL`, `NOTEQUAL`, `Struct` pointers, and `ContextUnloaded` across
//! separate and repeated contract invocations before and after `HF_Huyao`.

use super::*;
use neo_primitives::Hardfork;
use neo_storage::persistence::ReadOnlyStoreGeneric;
use neo_vm::{Script, ScriptBuilder, VmState, stack_item::Pointer};
use std::collections::HashMap;

fn before_huyao_settings() -> ProtocolSettings {
    let mut settings = ProtocolSettings::testnet();
    settings.hardforks.remove(&Hardfork::HfHuyao);
    settings
}

fn after_huyao_settings() -> ProtocolSettings {
    let mut settings = ProtocolSettings::testnet();
    settings.hardforks.insert(Hardfork::HfHuyao, 0);
    settings
}

fn run_with_settings(
    snapshot: Arc<PersistenceDataCache>,
    script: Vec<u8>,
    settings: ProtocolSettings,
) -> ApplicationEngine {
    let mut engine = ApplicationEngine::new(
        TriggerType::Application,
        None,
        snapshot,
        None,
        settings,
        20_0000_0000,
        None,
        crate::native::composition::default_native_services(),
    )
    .expect("engine");
    engine
        .load_script(script, CallFlags::ALL, None)
        .expect("load script");
    let _ = engine.execute_allow_fault();
    engine
}

fn create_pointer_contract() -> (Arc<PersistenceDataCache>, UInt160) {
    // getPtr (0): PUSHA 8, RET
    // callPtr (6): CALLA, RET
    // target (8): PUSHINT8 42, RET
    let contract_script = vec![
        OpCode::PUSHA.byte(),
        0x08,
        0x00,
        0x00,
        0x00,
        OpCode::RET.byte(),
        OpCode::CALLA.byte(),
        OpCode::RET.byte(),
        OpCode::PUSHINT8.byte(),
        42,
        OpCode::RET.byte(),
    ];

    let mut manifest = default_manifest();
    manifest.abi = ContractAbi::new(
        vec![
            ContractMethodDescriptor::new(
                "getPtr".to_string(),
                Vec::new(),
                ContractParameterType::Any,
                0,
                false,
            )
            .unwrap(),
            ContractMethodDescriptor::new(
                "callPtr".to_string(),
                vec![
                    ContractParameterDefinition::new("p".to_string(), ContractParameterType::Any)
                        .unwrap(),
                ],
                ContractParameterType::Any,
                6,
                false,
            )
            .unwrap(),
        ],
        Vec::new(),
    );

    let nef = NefFile::new("test".to_string(), contract_script);
    let mut contract = ContractState::new(1, UInt160::zero(), nef, manifest);
    contract.hash = ContractState::calculate_hash(
        &UInt160::zero(),
        contract.nef.checksum,
        &contract.manifest.name,
    );

    let snapshot = Arc::new(PersistenceDataCache::new(false));
    add_contract_to_snapshot(&snapshot, &contract);
    (snapshot, contract.hash)
}

fn compare_pointers(
    settings: ProtocolSettings,
    opcode: OpCode,
    in_struct: bool,
) -> ApplicationEngine {
    let snapshot = Arc::new(PersistenceDataCache::new(false));
    let mut engine = ApplicationEngine::new(
        TriggerType::Application,
        None,
        snapshot,
        None,
        settings,
        20_0000_0000,
        None,
        crate::native::composition::default_native_services(),
    )
    .expect("engine");
    engine
        .load_script(
            vec![opcode.byte(), OpCode::RET.byte()],
            CallFlags::ALL,
            None,
        )
        .expect("load script");

    let bytes = vec![OpCode::RET.byte()];
    let first = StackItem::Pointer(Pointer::new(
        Arc::new(Script::new_relaxed(bytes.clone())),
        0,
    ));
    let second = StackItem::Pointer(Pointer::new(Arc::new(Script::new_relaxed(bytes)), 0));
    let item1 = if in_struct {
        StackItem::from_struct(vec![first])
    } else {
        first
    };
    let item2 = if in_struct {
        StackItem::from_struct(vec![second])
    } else {
        second
    };
    engine.push(item1).expect("push first");
    engine.push(item2).expect("push second");
    let _ = engine.execute_allow_fault();
    engine
}

#[test]
fn pointer_from_different_script_instance_respects_huyao() {
    let bytes = vec![OpCode::CALLA.byte(), OpCode::RET.byte()];
    for (settings, expect_halt) in [
        (before_huyao_settings(), false),
        (after_huyao_settings(), true),
    ] {
        let snapshot = Arc::new(PersistenceDataCache::new(false));
        let mut engine = ApplicationEngine::new(
            TriggerType::Application,
            None,
            snapshot,
            None,
            settings,
            20_0000_0000,
            None,
            crate::native::composition::default_native_services(),
        )
        .expect("engine");
        engine
            .load_script(bytes.clone(), CallFlags::ALL, None)
            .expect("load");
        let separate = Arc::new(Script::new_relaxed(bytes.clone()));
        engine
            .push(StackItem::Pointer(Pointer::new(separate, 1)))
            .expect("push ptr");
        let state = engine.execute_allow_fault();
        if expect_halt {
            assert_eq!(state, VmState::HALT);
        } else {
            assert_eq!(state, VmState::FAULT);
            assert!(
                engine
                    .fault_exception()
                    .unwrap_or_default()
                    .contains("Pointers can't be shared between scripts")
            );
        }
    }
}

#[test]
fn pointers_from_different_script_instances_compare_unequal_before_huyao() {
    let engine = compare_pointers(before_huyao_settings(), OpCode::EQUAL, false);
    assert_eq!(engine.state(), VmState::HALT);
    assert!(!engine.result_stack().peek(0).unwrap().as_bool().unwrap());

    let after = compare_pointers(after_huyao_settings(), OpCode::EQUAL, false);
    assert_eq!(after.state(), VmState::HALT);
    assert!(after.result_stack().peek(0).unwrap().as_bool().unwrap());
}

#[test]
fn pointer_comparisons_in_structs_and_not_equal_respect_huyao() {
    let before_eq = compare_pointers(before_huyao_settings(), OpCode::EQUAL, true);
    assert_eq!(before_eq.state(), VmState::HALT);
    assert!(!before_eq.result_stack().peek(0).unwrap().as_bool().unwrap());

    let after_eq = compare_pointers(after_huyao_settings(), OpCode::EQUAL, true);
    assert_eq!(after_eq.state(), VmState::HALT);
    assert!(after_eq.result_stack().peek(0).unwrap().as_bool().unwrap());

    let before_ne = compare_pointers(before_huyao_settings(), OpCode::NOTEQUAL, false);
    assert_eq!(before_ne.state(), VmState::HALT);
    assert!(before_ne.result_stack().peek(0).unwrap().as_bool().unwrap());

    let after_ne = compare_pointers(after_huyao_settings(), OpCode::NOTEQUAL, false);
    assert_eq!(after_ne.state(), VmState::HALT);
    assert!(!after_ne.result_stack().peek(0).unwrap().as_bool().unwrap());
}

fn emit_dynamic_call_empty(sb: &mut ScriptBuilder, hash: UInt160, method: &str) {
    sb.emit_opcode(OpCode::NEWARRAY0);
    sb.emit_push_int(i64::from(CallFlags::ALL.bits()));
    sb.emit_push_string(method);
    sb.emit_push(&hash.to_bytes());
    sb.emit_syscall("System.Contract.Call").unwrap();
}

#[test]
fn pointers_from_separate_contract_calls_compare_equal() {
    let (snapshot, hash) = create_pointer_contract();
    let mut sb = ScriptBuilder::new();
    emit_dynamic_call_empty(&mut sb, hash, "getPtr");
    emit_dynamic_call_empty(&mut sb, hash, "getPtr");
    sb.emit_opcode(OpCode::EQUAL);
    let script = sb.to_array();

    let mut before = run_with_settings(
        Arc::clone(&snapshot),
        script.clone(),
        before_huyao_settings(),
    );
    assert_eq!(before.state(), VmState::HALT);
    assert!(before.result_stack().peek(0).unwrap().as_bool().unwrap());
    let _ = before.pop();

    let after = run_with_settings(snapshot, script, after_huyao_settings());
    assert_eq!(after.state(), VmState::HALT);
    assert!(after.result_stack().peek(0).unwrap().as_bool().unwrap());
}

#[test]
fn pointer_from_earlier_contract_call_can_be_called() {
    let (snapshot, hash) = create_pointer_contract();
    let mut sb = ScriptBuilder::new();
    emit_dynamic_call_empty(&mut sb, hash, "getPtr");
    sb.emit_push_int(1);
    sb.emit_opcode(OpCode::PACK);
    sb.emit_push_int(i64::from(CallFlags::ALL.bits()));
    sb.emit_push_string("callPtr");
    sb.emit_push(&hash.to_bytes());
    sb.emit_syscall("System.Contract.Call").unwrap();
    let script = sb.to_array();

    let before = run_with_settings(
        Arc::clone(&snapshot),
        script.clone(),
        before_huyao_settings(),
    );
    assert_eq!(before.state(), VmState::HALT);
    assert_eq!(
        before.result_stack().peek(0).unwrap().as_int().unwrap(),
        42.into()
    );

    let after = run_with_settings(snapshot, script, after_huyao_settings());
    assert_eq!(after.state(), VmState::HALT);
    assert_eq!(
        after.result_stack().peek(0).unwrap().as_int().unwrap(),
        42.into()
    );
}

#[test]
fn context_unloaded_commits_separate_script_instances() {
    for settings in [before_huyao_settings(), after_huyao_settings()] {
        let snapshot = Arc::new(PersistenceDataCache::new(false));
        let mut engine = ApplicationEngine::new(
            TriggerType::Application,
            None,
            Arc::clone(&snapshot),
            None,
            settings,
            20_0000_0000,
            None,
            crate::native::composition::default_native_services(),
        )
        .expect("engine");
        let bytes = vec![OpCode::RET.byte()];
        engine
            .load_script(bytes.clone(), CallFlags::ALL, None)
            .expect("outer script");
        let outer = engine.current_context().cloned().expect("outer context");
        let inner = engine
            .load_script_with_state(bytes, -1, 0, |state| {
                state.call_flags = CallFlags::ALL;
            })
            .expect("inner script");
        assert!(!Arc::ptr_eq(&inner.script_arc(), &outer.script_arc()));

        let inner_state = inner.get_state::<ExecutionContextState>();
        let key = StorageKey::new(ContractManagement::ID, vec![200, 1]);
        {
            let guard = inner_state.lock();
            guard
                .snapshot_cache
                .as_ref()
                .expect("inner snapshot")
                .add(key.clone(), StorageItem::from_bytes(vec![1]));
        }
        assert_eq!(engine.execute_allow_fault(), VmState::HALT);
        assert!(snapshot.try_get(&key).is_some());
    }
}

#[test]
fn call_native_checks_call_flags_and_charges_fee_before_arg_marshaling() {
    use crate::manifest::ContractParameterDefinition;

    let snapshot = Arc::new(PersistenceDataCache::new(false));
    let neo = crate::native::neo_token::NeoToken::new();

    // Calling NeoToken.balanceOf(account) with Null for non-nullable Hash160 must:
    // 1) With CallFlags::NONE: fail on CallFlags BEFORE arg conversion error;
    // 2) With CallFlags::READ_STATES: charge balanceOf cpu_fee BEFORE faulting on Null arg.
    let mut sb = ScriptBuilder::new();
    sb.emit_opcode(OpCode::PUSHNULL);
    sb.emit_push_int(1);
    sb.emit_opcode(OpCode::PACK);
    sb.emit_push_int(i64::from(CallFlags::NONE.bits()));
    sb.emit_push_string("balanceOf");
    sb.emit_push(&neo.hash().to_bytes());
    sb.emit_syscall("System.Contract.Call").unwrap();
    let script_no_flags = sb.to_array();

    let eng_no_flags = run_with_settings(
        Arc::clone(&snapshot),
        script_no_flags,
        after_huyao_settings(),
    );
    assert_eq!(eng_no_flags.state(), VmState::FAULT);
    assert!(
        eng_no_flags
            .fault_exception()
            .unwrap_or_default()
            .contains("permissions"),
        "expected CallFlags permission failure first, got {:?}",
        eng_no_flags.fault_exception()
    );

    let mut sb2 = ScriptBuilder::new();
    sb2.emit_opcode(OpCode::PUSHNULL);
    sb2.emit_push_int(1);
    sb2.emit_opcode(OpCode::PACK);
    sb2.emit_push_int(i64::from(CallFlags::READ_STATES.bits()));
    sb2.emit_push_string("balanceOf");
    sb2.emit_push(&neo.hash().to_bytes());
    sb2.emit_syscall("System.Contract.Call").unwrap();
    let script_with_flags = sb2.to_array();

    let mut eng_fee_check = ApplicationEngine::new(
        TriggerType::Application,
        None,
        Arc::clone(&snapshot),
        None,
        after_huyao_settings(),
        20_0000_0000,
        None,
        crate::native::composition::default_native_services(),
    )
    .expect("engine");
    eng_fee_check
        .load_script(script_with_flags, CallFlags::ALL, None)
        .expect("script");
    // Pre-Huyao ContractCall base baseline for comparison: validate fee exceeds just opcode + syscall fees.
    let _ = eng_fee_check.execute_allow_fault();
    assert_eq!(eng_fee_check.state(), VmState::FAULT);
    let _ = ContractParameterDefinition::new("x".to_string(), ContractParameterType::Any);
    // balanceOf cpu_fee = 1 << 15 = 32768 datoshi * exec_fee_factor(30) = 983_040 datoshi
    assert!(
        eng_fee_check.fee_consumed() >= 983_040,
        "native cpu_fee must be charged before arg marshaling fault; fee_consumed={}",
        eng_fee_check.fee_consumed()
    );
}

#[test]
fn deploy_and_update_call_flags_match_aspidochelone_hardfork() {
    let snapshot = Arc::new(PersistenceDataCache::new(false));
    let cm_hash = ContractManagement::new().hash();
    let states_notify = i64::from((CallFlags::STATES | CallFlags::ALLOW_NOTIFY).bits());

    let mut pre_map = HashMap::new();
    pre_map.insert(Hardfork::HfAspidochelone, 10);
    let pre_settings = ProtocolSettings {
        hardforks: pre_map,
        ..Default::default()
    };

    let mut post_settings = ProtocolSettings::testnet();
    post_settings.hardforks.insert(Hardfork::HfAspidochelone, 0);

    let mut deploy_sb = ScriptBuilder::new();
    deploy_sb.emit_push(&[]);
    deploy_sb.emit_push(&[]);
    deploy_sb.emit_push_int(2);
    deploy_sb.emit_opcode(OpCode::PACK);
    deploy_sb.emit_push_int(states_notify);
    deploy_sb.emit_push_string("deploy");
    deploy_sb.emit_push(&cm_hash.to_bytes());
    deploy_sb.emit_syscall("System.Contract.Call").unwrap();
    let deploy_script = deploy_sb.to_array();

    let pre_deploy = run_with_settings(
        Arc::clone(&snapshot),
        deploy_script.clone(),
        pre_settings.clone(),
    );
    assert_eq!(pre_deploy.state(), VmState::FAULT);
    assert!(
        pre_deploy
            .fault_exception()
            .unwrap_or_default()
            .contains("Deploy must be invoked by a transaction"),
        "pre-Aspidochelone STATES|ALLOW_NOTIFY must pass metadata CallFlags check, got {:?}",
        pre_deploy.fault_exception()
    );

    let post_deploy =
        run_with_settings(Arc::clone(&snapshot), deploy_script, post_settings.clone());
    assert_eq!(post_deploy.state(), VmState::FAULT);
    assert!(
        post_deploy
            .fault_exception()
            .unwrap_or_default()
            .contains("Cannot call Deploy with the flag"),
        "post-Aspidochelone must reject non-ALL CallFlags inside Deploy, got {:?}",
        post_deploy.fault_exception()
    );

    let mut update_sb = ScriptBuilder::new();
    update_sb.emit_opcode(OpCode::PUSHNULL);
    update_sb.emit_opcode(OpCode::PUSHNULL);
    update_sb.emit_push_int(2);
    update_sb.emit_opcode(OpCode::PACK);
    update_sb.emit_push_int(states_notify);
    update_sb.emit_push_string("update");
    update_sb.emit_push(&cm_hash.to_bytes());
    update_sb.emit_syscall("System.Contract.Call").unwrap();
    let update_script = update_sb.to_array();

    let pre_update = run_with_settings(Arc::clone(&snapshot), update_script.clone(), pre_settings);
    assert_eq!(pre_update.state(), VmState::FAULT);
    assert!(
        pre_update
            .fault_exception()
            .unwrap_or_default()
            .contains("NEF file and manifest cannot both be empty"),
        "pre-Aspidochelone STATES|ALLOW_NOTIFY must pass metadata CallFlags check, got {:?}",
        pre_update.fault_exception()
    );

    let post_update = run_with_settings(snapshot, update_script, post_settings);
    assert_eq!(post_update.state(), VmState::FAULT);
    assert!(
        post_update
            .fault_exception()
            .unwrap_or_default()
            .contains("Cannot call Update with the flag"),
        "post-Aspidochelone must reject non-ALL CallFlags inside Update, got {:?}",
        post_update.fault_exception()
    );
}

#[test]
fn pointer_passed_across_nested_self_call_respects_huyao() {
    // Inner self-call nesting:
    // outerCall (0): PUSHA(target), PUSH1, PACK, PUSH_ALL, "callPtr", GetExecutingScriptHash, Call, RET
    // callPtr:       CALLA, RET
    // target:        PUSHINT8 42, RET
    let mut dyn_sb = ScriptBuilder::new();
    dyn_sb.emit_opcode(OpCode::PUSHA);
    dyn_sb.emit_raw(&0i32.to_le_bytes());
    dyn_sb.emit_push_int(1);
    dyn_sb.emit_opcode(OpCode::PACK);
    dyn_sb.emit_push_int(i64::from(CallFlags::ALL.bits()));
    dyn_sb.emit_push_string("callPtr");
    dyn_sb
        .emit_syscall("System.Runtime.GetExecutingScriptHash")
        .unwrap();
    dyn_sb.emit_syscall("System.Contract.Call").unwrap();
    dyn_sb.emit_opcode(OpCode::RET);
    let call_ptr_offset = dyn_sb.len();
    dyn_sb.emit_opcode(OpCode::CALLA);
    dyn_sb.emit_opcode(OpCode::RET);
    let target_offset = dyn_sb.len();
    dyn_sb.emit_push_int(42);
    dyn_sb.emit_opcode(OpCode::RET);
    let mut script_bytes = dyn_sb.to_array();
    script_bytes[1..5].copy_from_slice(&(target_offset as i32).to_le_bytes());

    let mut manifest = default_manifest();
    manifest.abi = ContractAbi::new(
        vec![
            ContractMethodDescriptor::new(
                "outerCall".to_string(),
                Vec::new(),
                ContractParameterType::Any,
                0,
                false,
            )
            .unwrap(),
            ContractMethodDescriptor::new(
                "callPtr".to_string(),
                vec![
                    ContractParameterDefinition::new("p".to_string(), ContractParameterType::Any)
                        .unwrap(),
                ],
                ContractParameterType::Any,
                call_ptr_offset as i32,
                false,
            )
            .unwrap(),
        ],
        Vec::new(),
    );
    let nef = NefFile::new("test".to_string(), script_bytes);
    let mut contract = ContractState::new(7, UInt160::zero(), nef, manifest);
    contract.hash = ContractState::calculate_hash(
        &UInt160::zero(),
        contract.nef.checksum,
        &contract.manifest.name,
    );
    let snapshot = Arc::new(PersistenceDataCache::new(false));
    add_contract_to_snapshot(&snapshot, &contract);

    let mut caller = ScriptBuilder::new();
    caller.emit_push_int(0);
    caller.emit_opcode(OpCode::NEWARRAY);
    caller.emit_push_int(i64::from(CallFlags::ALL.bits()));
    caller.emit_push_string("outerCall");
    caller.emit_push(&contract.hash.to_bytes());
    caller.emit_syscall("System.Contract.Call").unwrap();
    caller.emit_opcode(OpCode::RET);
    let caller_bytes = caller.to_array();

    let pre = run_with_settings(
        Arc::clone(&snapshot),
        caller_bytes.clone(),
        before_huyao_settings(),
    );
    assert_eq!(pre.state(), VmState::FAULT);
    assert!(
        pre.fault_exception()
            .unwrap_or_default()
            .contains("Pointers can't be shared between scripts"),
        "pre-Huyao nested A->A CALLA must fail script identity, got {:?}",
        pre.fault_exception()
    );

    let post = run_with_settings(snapshot, caller_bytes, after_huyao_settings());
    assert_eq!(post.state(), VmState::HALT);
    assert_eq!(
        post.result_stack().peek(0).unwrap().as_integer().unwrap(),
        42.into()
    );
}
