#![allow(unused_imports)]

use super::super::*;
use super::*;
use crate::error::CoreResult;
use neo_protocol::signer::Signer;
use neo_vm::{RwKey, RwSetTracker, ScriptBuilder, VmState};

#[test]
fn send_notification_tracks_context_count_and_enforces_engine_wide_cap() {
    let mut settings = ProtocolSettings::default();
    settings.hardforks.insert(Hardfork::HfEchidna, 0);
    // Keep config-based heights active by keeping Huyao disabled in this empty snapshot test.
    settings.hardforks.insert(Hardfork::HfHuyao, u32::MAX);

    let contract_hash = UInt160::from_bytes(&[0x55; 20]).unwrap();
    let contract = ContractState {
        id: CONTRACT_ID,
        hash: contract_hash,
        ..Default::default()
    };

    let snapshot = Arc::new(PersistenceDataCache::new(false));
    let mut engine = ApplicationEngine::new(
        TriggerType::Application,
        None,
        snapshot,
        None,
        settings,
        TEST_MODE_GAS,
        None,
        test_services(),
    )
    .expect("engine");
    assert!(engine.is_hardfork_enabled(Hardfork::HfEchidna));

    let contract_arc = Arc::new(contract);
    engine
        .load_script_with_state(vec![OpCode::RET.byte()], -1, 0, move |state| {
            state.call_flags = CallFlags::ALL;
            state.script_hash = Some(contract_arc.hash);
            state.contract = Some(Arc::clone(&contract_arc));
        })
        .expect("load script");

    engine
        .send_notification(contract_hash, "Transfer".to_string(), vec![])
        .expect("first notification");
    engine
        .send_notification(contract_hash, "Transfer".to_string(), vec![])
        .expect("second notification");

    let count = engine
        .current_execution_state()
        .expect("execution state")
        .lock()
        .notification_count;
    assert_eq!(count, 2);

    // Emit up to MAX_NOTIFICATION_COUNT (512 total across engine), then verify 513th errors.
    for _ in 2..crate::application_engine::MAX_NOTIFICATION_COUNT {
        engine
            .send_notification(contract_hash, "Transfer".to_string(), vec![])
            .expect("within limit");
    }
    let err = engine
        .send_notification(contract_hash, "Transfer".to_string(), vec![])
        .expect_err("513th notification must fail under Echidna");
    assert!(err.contains("Maximum number of notifications"));
}

#[test]
fn non_nullable_syscalls_reject_null_and_fault_clears_notifications() {
    let mut settings = ProtocolSettings::default();
    settings.hardforks.insert(Hardfork::HfHuyao, u32::MAX);
    let snapshot = Arc::new(PersistenceDataCache::new(false));
    let container: Arc<dyn Verifiable> = Arc::new(neo_protocol::transaction::Transaction::new());
    let mut engine = ApplicationEngine::new(
        TriggerType::Application,
        Some(container),
        snapshot,
        None,
        settings.clone(),
        TEST_MODE_GAS,
        None,
        test_services(),
    )
    .expect("engine");

    engine
        .load_script_with_state(vec![OpCode::RET.byte()], -1, 0, |state| {
            state.call_flags = CallFlags::ALL;
        })
        .expect("load script");

    // CheckMultisig with Null element must fault, not coerce Null -> [].
    engine
        .push(StackItem::from_array(vec![StackItem::from_byte_string(
            vec![1u8; 64],
        )]))
        .unwrap();
    engine
        .push(StackItem::from_array(vec![StackItem::null()]))
        .unwrap();
    assert!(engine.crypto_check_multisig().is_err());

    // Log(Null) and Notify(Null, []) must fault.
    engine.push(StackItem::null()).unwrap();
    assert!(engine.runtime_log().is_err());

    engine.push(StackItem::from_array(vec![])).unwrap();
    engine.push(StackItem::null()).unwrap();
    assert!(engine.runtime_notify().is_err());

    // Faulting execution clears notifications (C# ApplicationEngine.OnFault).
    let contract_hash = UInt160::from_bytes(&[0x11; 20]).unwrap();
    let mut sb = ScriptBuilder::new();
    sb.emit_opcode(OpCode::PUSH0);
    sb.emit_push_int(1);
    sb.emit_opcode(OpCode::PACK);
    sb.emit_push_string("Evt");
    sb.emit_syscall("System.Runtime.Notify").unwrap();
    sb.emit_opcode(OpCode::ABORT);
    let mut contract = test_contract_with_event(contract_hash, "Evt", ContractParameterType::Any);
    contract.nef.script = sb.to_array();
    let snapshot2 = Arc::new(PersistenceDataCache::new(false));
    let mut engine2 = ApplicationEngine::new(
        TriggerType::Application,
        None,
        snapshot2,
        None,
        settings,
        TEST_MODE_GAS,
        None,
        test_services(),
    )
    .expect("engine2");
    let contract_arc = Arc::new(contract);
    engine2
        .load_script_with_state(contract_arc.nef.script.clone(), -1, 0, move |state| {
            state.call_flags = CallFlags::ALL;
            state.script_hash = Some(contract_arc.hash);
            state.contract = Some(Arc::clone(&contract_arc));
        })
        .expect("load script");
    assert_eq!(engine2.execute_allow_fault(), neo_vm::VmState::FAULT);
    assert!(
        engine2.notifications().is_empty(),
        "VmState::FAULT must clear accumulated notifications"
    );
}

#[test]
fn notify_param_checks_reject_pointer_on_any_null_on_string_and_mutation_on_get_notifications() {
    let mut settings = ProtocolSettings::default();
    settings.hardforks.insert(Hardfork::HfBasilisk, 0);
    settings.hardforks.insert(Hardfork::HfDomovoi, 0);
    settings.hardforks.insert(Hardfork::HfHuyao, u32::MAX);

    // 1. Pointer on Any param faults post-Basilisk.
    let contract_hash = UInt160::from_bytes(&[0x22; 20]).unwrap();
    let pointer_contract = Arc::new(test_contract_with_event(
        contract_hash,
        "AnyEvt",
        ContractParameterType::Any,
    ));
    let mut eng_ptr = ApplicationEngine::new(
        TriggerType::Application,
        None,
        Arc::new(PersistenceDataCache::new(false)),
        None,
        settings.clone(),
        TEST_MODE_GAS,
        None,
        test_services(),
    )
    .unwrap();
    let ptr_c = Arc::clone(&pointer_contract);
    eng_ptr
        .load_script_with_state(vec![OpCode::RET.byte()], -1, 0, move |state| {
            state.call_flags = CallFlags::ALL;
            state.script_hash = Some(ptr_c.hash);
            state.contract = Some(Arc::clone(&ptr_c));
        })
        .unwrap();
    let ptr = StackItem::from_pointer(
        Arc::new(neo_vm::Script::new_relaxed(vec![OpCode::RET.byte()])),
        0,
    );
    eng_ptr.push(StackItem::from_array(vec![ptr])).unwrap();
    eng_ptr
        .push(StackItem::from_byte_string(b"AnyEvt"))
        .unwrap();
    assert!(eng_ptr.runtime_notify().is_err());

    // 2. Null on String param faults post-Basilisk.
    let str_contract = Arc::new(test_contract_with_event(
        contract_hash,
        "StrEvt",
        ContractParameterType::String,
    ));
    let mut eng_str = ApplicationEngine::new(
        TriggerType::Application,
        None,
        Arc::new(PersistenceDataCache::new(false)),
        None,
        settings,
        TEST_MODE_GAS,
        None,
        test_services(),
    )
    .unwrap();
    let str_c = Arc::clone(&str_contract);
    eng_str
        .load_script_with_state(vec![OpCode::RET.byte()], -1, 0, move |state| {
            state.call_flags = CallFlags::ALL;
            state.script_hash = Some(str_c.hash);
            state.contract = Some(Arc::clone(&str_c));
        })
        .unwrap();
    eng_str
        .push(StackItem::from_array(vec![StackItem::null()]))
        .unwrap();
    eng_str
        .push(StackItem::from_byte_string(b"StrEvt"))
        .unwrap();
    assert!(eng_str.runtime_notify().is_err());

    // 3. GetNotifications returns read-only state compounds.
    eng_str
        .push(StackItem::from_array(vec![StackItem::from_byte_string(
            b"ok",
        )]))
        .unwrap();
    eng_str
        .push(StackItem::from_byte_string(b"StrEvt"))
        .unwrap();
    eng_str.runtime_notify().expect("valid string notify");
    eng_str.push(StackItem::null()).unwrap();
    eng_str
        .runtime_get_notifications()
        .expect("get_notifications");
    let top = eng_str.pop().unwrap();
    let outer = top.as_array().unwrap();
    let notif = outer[0].as_array().unwrap();
    let StackItem::Array(state_arr) = &notif[2] else {
        panic!("expected State array");
    };
    assert!(state_arr.is_read_only());
}

#[test]
fn lazy_storage_iterator_sees_put_before_first_next_and_live_updates_and_dup_map_bytes_read() {
    use neo_vm::binary_serializer::BinarySerializer;

    let mut settings = ProtocolSettings::default();
    settings.hardforks.insert(Hardfork::HfHuyao, 0);
    let snapshot = Arc::new(PersistenceDataCache::new(false));
    let mut engine = ApplicationEngine::new(
        TriggerType::Application,
        None,
        snapshot,
        None,
        settings,
        TEST_MODE_GAS,
        None,
        test_services(),
    )
    .expect("engine");
    engine
        .load_script_with_state(vec![OpCode::RET.byte()], -1, 0, |state| {
            state.call_flags = CallFlags::ALL;
        })
        .expect("load script");

    let ctx = StorageContext {
        id: 7,
        is_read_only: false,
    };
    engine
        .storage_put(ctx.clone(), b"p_a".to_vec(), b"v1".to_vec())
        .unwrap();

    // Find before adding p_b; lazy iterator sees p_b on first Next().
    let iter = engine
        .find_storage_entries(&ctx, b"p_", FindOptions::ValuesOnly)
        .unwrap();
    let iter_id = engine.store_storage_iterator(iter).unwrap();

    engine
        .storage_put(ctx.clone(), b"p_b".to_vec(), b"v2".to_vec())
        .unwrap();

    assert!(engine.iterator_next_internal(iter_id).unwrap());
    assert_eq!(
        engine
            .iterator_value_internal(iter_id)
            .unwrap()
            .as_bytes()
            .unwrap(),
        b"v1"
    );
    // Live update to p_b before stepping onto it is reflected by Value().
    engine
        .storage_put(ctx.clone(), b"p_b".to_vec(), b"v2_updated".to_vec())
        .unwrap();
    assert!(engine.iterator_next_internal(iter_id).unwrap());
    assert_eq!(
        engine
            .iterator_value_internal(iter_id)
            .unwrap()
            .as_bytes()
            .unwrap(),
        b"v2_updated"
    );
    assert!(!engine.iterator_next_internal(iter_id).unwrap());

    // Duplicate Map keys in DeserializeValues preserve stream bytes_read for Huyao gas pricing.
    let mut dup_map_bytes = vec![neo_vm::StackItemType::Map.to_byte(), 2];
    dup_map_bytes.extend_from_slice(&[neo_vm::StackItemType::ByteString.to_byte(), 1, b'k']);
    dup_map_bytes.extend_from_slice(&[
        neo_vm::StackItemType::ByteString.to_byte(),
        5,
        1,
        2,
        3,
        4,
        5,
    ]);
    dup_map_bytes.extend_from_slice(&[neo_vm::StackItemType::ByteString.to_byte(), 1, b'k']);
    dup_map_bytes.extend_from_slice(&[neo_vm::StackItemType::ByteString.to_byte(), 1, 9]);
    let (_, direct_bytes) = BinarySerializer::deserialize_with_bytes_read(
        &dup_map_bytes,
        &neo_vm::ExecutionEngineLimits::default(),
        None,
    )
    .unwrap();
    assert_eq!(direct_bytes, 1 + 5 + 1 + 1);
    engine
        .storage_put(ctx.clone(), b"d_1".to_vec(), dup_map_bytes)
        .unwrap();
    let iter2 = engine
        .find_storage_entries(
            &ctx,
            b"d_",
            FindOptions::ValuesOnly | FindOptions::DeserializeValues,
        )
        .unwrap();
    let iter2_id = engine.store_storage_iterator(iter2).unwrap();
    assert!(engine.iterator_next_internal(iter2_id).unwrap());
    let (_, bytes_read) = engine.iterator_value_with_bytes(iter2_id).unwrap();
    assert_eq!(bytes_read, 8);
}

#[test]
fn witness_group_requires_read_states_and_create_multisig_accepts_integer_count() {
    use neo_cryptography::Secp256r1Crypto;
    use neo_primitives::{WitnessCondition, WitnessRule, WitnessRuleAction, WitnessScope};
    use neo_protocol::payloads::Signer;

    let mut settings = ProtocolSettings::default();
    settings.hardforks.insert(Hardfork::HfHuyao, u32::MAX);
    let sk = Secp256r1Crypto::generate_private_key();
    let pk = Secp256r1Crypto::derive_public_key(&sk).unwrap();
    let contract_hash = UInt160::from_bytes(&[0x33; 20]).unwrap();
    let account_hash = UInt160::from_bytes(&[0x44; 20]).unwrap();

    let mut tx = neo_protocol::transaction::Transaction::new();
    let mut signer = Signer::new(account_hash, WitnessScope::WITNESS_RULES);
    signer.rules.push(WitnessRule::new(
        WitnessRuleAction::Allow,
        WitnessCondition::Group { group: pk.clone() },
    ));
    tx.set_signers(vec![signer]);
    let container: Arc<dyn Verifiable> = Arc::new(tx);

    let mut engine = ApplicationEngine::new(
        TriggerType::Application,
        Some(container),
        Arc::new(PersistenceDataCache::new(false)),
        None,
        settings.clone(),
        TEST_MODE_GAS,
        None,
        test_services(),
    )
    .unwrap();
    engine
        .load_script_with_state(vec![OpCode::RET.byte()], -1, 0, |state| {
            state.call_flags = CallFlags::NONE;
            state.script_hash = Some(contract_hash);
        })
        .unwrap();
    engine
        .push(StackItem::from_byte_string(account_hash.to_bytes()))
        .unwrap();
    let err = engine
        .runtime_check_witness()
        .expect_err("Group witness condition must fault without CallFlags::READ_STATES");
    assert!(err.contains("READ_STATES"));

    // Integer-count format for System.Contract.CreateMultisigAccount(m=1, pubKeys=[pk]).
    let mut sb = ScriptBuilder::new();
    sb.emit_push_byte_array(&pk);
    sb.emit_push_int(1); // count = 1
    sb.emit_push_int(1); // m = 1
    sb.emit_syscall("System.Contract.CreateMultisigAccount")
        .unwrap();
    sb.emit_opcode(OpCode::RET);

    let mut eng2 = ApplicationEngine::new(
        TriggerType::Application,
        None,
        Arc::new(PersistenceDataCache::new(false)),
        None,
        settings,
        TEST_MODE_GAS,
        None,
        test_services(),
    )
    .unwrap();
    eng2.load_script(sb.to_array(), CallFlags::ALL, None)
        .unwrap();
    assert_eq!(
        eng2.execute_allow_fault(),
        neo_vm::VmState::HALT,
        "{:?}",
        eng2.fault_exception()
    );
    assert_eq!(
        eng2.result_stack()
            .peek(0)
            .unwrap()
            .as_bytes()
            .unwrap()
            .len(),
        20
    );
}

#[test]
fn create_standard_and_multisig_accept_65_byte_uncompressed_pubkeys() {
    let sk = [0x22u8; 32];
    let compressed = neo_cryptography::Secp256r1Crypto::derive_public_key(&sk).unwrap();
    let point = neo_cryptography::ECPoint::from_bytes_with_curve(
        neo_cryptography::ECCurve::Secp256r1,
        &compressed,
    )
    .unwrap();
    let uncompressed = point.encode_point(false).unwrap();
    assert_eq!(uncompressed.len(), 65);

    let mut eng = ApplicationEngine::new(
        TriggerType::Application,
        None,
        Arc::new(PersistenceDataCache::new(false)),
        None,
        ProtocolSettings::default(),
        TEST_MODE_GAS,
        None,
        test_services(),
    )
    .unwrap();
    assert_eq!(
        eng.create_standard_account(&uncompressed).unwrap(),
        eng.create_standard_account(&compressed).unwrap(),
    );
    assert_eq!(
        eng.create_multisig_account(1, vec![StackItem::from_byte_string(uncompressed)])
            .unwrap(),
        eng.create_multisig_account(1, vec![StackItem::from_byte_string(compressed)])
            .unwrap(),
    );
}

#[test]
fn pre_domovoi_call_contract_uses_live_snapshot_not_cached_context_contract() {
    use crate::manifest::{ContractAbi, ContractManifest, ContractMethodDescriptor};
    use crate::{ContractState, NefFile};

    let caller_hash = UInt160::from_bytes(&[0x31; 20]).unwrap();
    let target_hash = UInt160::from_bytes(&[0x32; 20]).unwrap();
    let target_method = ContractMethodDescriptor {
        name: "doWork".to_string(),
        parameters: Vec::new(),
        return_type: ContractParameterType::Void,
        offset: 0,
        safe: false,
    };
    let mut target_manifest = ContractManifest::new("Target".to_string());
    target_manifest.abi = ContractAbi::new(vec![target_method.clone()], Vec::new());
    let target = Arc::new(ContractState {
        id: 2,
        update_counter: 0,
        hash: target_hash,
        nef: NefFile::new("test".to_string(), vec![OpCode::RET.byte()]),
        manifest: target_manifest,
    });

    // Caller's cached context contract denies calling Target.doWork (`permissions: []`).
    let mut caller_manifest = ContractManifest::new("Caller".to_string());
    caller_manifest.permissions = Vec::new();
    let caller = Arc::new(ContractState {
        id: 1,
        update_counter: 0,
        hash: caller_hash,
        nef: NefFile::new("test".to_string(), vec![OpCode::RET.byte()]),
        manifest: caller_manifest,
    });

    let build_engine = |domovoi_height: u32| -> ApplicationEngine {
        let mut settings = ProtocolSettings::default();
        settings
            .hardforks
            .insert(Hardfork::HfDomovoi, domovoi_height);
        settings
            .hardforks
            .insert(Hardfork::LAST_CONFIG_MANAGED, u32::MAX);
        let mut eng = ApplicationEngine::new(
            TriggerType::Application,
            None,
            Arc::new(PersistenceDataCache::new(false)),
            None,
            settings,
            TEST_MODE_GAS,
            None,
            test_services(),
        )
        .unwrap();
        let c = Arc::clone(&caller);
        eng.load_script_with_state(vec![OpCode::RET.byte()], -1, 0, move |state| {
            state.call_flags = CallFlags::ALL;
            state.script_hash = Some(c.hash);
            state.contract = Some(Arc::clone(&c));
        })
        .unwrap();
        eng
    };

    // Post-Domovoi: reads cached `state.contract` and enforces permission denial.
    let mut post = build_engine(0);
    assert!(
        post.call_contract_internal(
            &target,
            &target_method,
            CallFlags::ALL,
            false,
            Vec::new(),
            None,
            false
        )
        .is_err()
    );

    // Pre-Domovoi: ignores cached `state.contract` and reads live snapshot (absent -> allowed).
    let mut pre = build_engine(u32::MAX);
    assert!(
        pre.call_contract_internal(
            &target,
            &target_method,
            CallFlags::ALL,
            false,
            Vec::new(),
            None,
            false
        )
        .is_ok()
    );
}

#[test]
fn called_by_entry_tracks_nested_calls_without_initialize_and_runtime_load_script() {
    use crate::manifest::{
        ContractAbi, ContractManifest, ContractMethodDescriptor, ContractPermission,
    };
    use crate::{ContractState, NefFile};
    use neo_primitives::WitnessScope;

    let signer_account = UInt160::from_bytes(&[0x77; 20]).unwrap();
    let mut tx = Transaction::new();
    tx.add_signer(Signer::new(signer_account, WitnessScope::CALLED_BY_ENTRY));
    let container: Arc<dyn Verifiable> = Arc::new(tx);

    let make_contract = |id: i32, hash_byte: u8, name: &str| {
        let method = ContractMethodDescriptor {
            name: "run".to_string(),
            parameters: Vec::new(),
            return_type: ContractParameterType::Void,
            offset: 0,
            safe: false,
        };
        let mut manifest = ContractManifest::new(name.to_string());
        manifest.abi = ContractAbi::new(vec![method.clone()], Vec::new());
        manifest.permissions = vec![ContractPermission::default_wildcard()];
        (
            Arc::new(ContractState {
                id,
                update_counter: 0,
                hash: UInt160::from_bytes(&[hash_byte; 20]).unwrap(),
                nef: NefFile::new("test".to_string(), vec![OpCode::RET.byte()]),
                manifest,
            }),
            method,
        )
    };

    let (contract_a, method_a) = make_contract(1, 0xA1, "ContractA");
    let (contract_b, method_b) = make_contract(2, 0xB2, "ContractB");

    let mut engine = ApplicationEngine::new(
        TriggerType::Application,
        Some(container),
        Arc::new(PersistenceDataCache::new(false)),
        None,
        ProtocolSettings::default(),
        TEST_MODE_GAS,
        None,
        test_services(),
    )
    .unwrap();

    // Depth 0: entry script -> CalledByEntry is true.
    engine
        .load_script(vec![OpCode::RET.byte()], CallFlags::ALL, None)
        .unwrap();
    assert!(engine.check_witness(&signer_account).unwrap());

    // Entry -> System.Runtime.LoadScript -> immediate caller is entry -> CalledByEntry is true.
    engine
        .runtime_load_script(vec![OpCode::RET.byte()], CallFlags::READ_ONLY, Vec::new())
        .unwrap();
    assert!(engine.check_witness(&signer_account).unwrap());
    engine.execute_until_invocation_stack_depth(1);
    assert!(engine.check_witness(&signer_account).unwrap());

    // Depth 1: Entry -> ContractA (no `_initialize`) -> CalledByEntry is true.
    engine
        .call_contract_internal(
            &contract_a,
            &method_a,
            CallFlags::ALL,
            false,
            Vec::new(),
            None,
            false,
        )
        .unwrap();
    assert!(engine.check_witness(&signer_account).unwrap());

    // Depth 2 (Bug #1): Entry -> ContractA -> ContractB (no `_initialize`) -> CalledByEntry MUST be false!
    engine
        .call_contract_internal(
            &contract_b,
            &method_b,
            CallFlags::ALL,
            false,
            Vec::new(),
            None,
            false,
        )
        .unwrap();
    assert!(
        !engine.check_witness(&signer_account).unwrap(),
        "Entry -> ContractA -> ContractB (without _initialize) must NOT satisfy CalledByEntry"
    );

    // Unwind ContractB -> back in ContractA -> CalledByEntry MUST be true again.
    engine.execute_until_invocation_stack_depth(2);
    assert!(
        engine.check_witness(&signer_account).unwrap(),
        "Returning to ContractA must restore CalledByEntry == true"
    );

    // Depth 2 (Bug #2): Entry -> ContractA -> System.Runtime.LoadScript -> CalledByEntry MUST be false!
    engine
        .runtime_load_script(vec![OpCode::RET.byte()], CallFlags::READ_ONLY, Vec::new())
        .unwrap();
    assert!(
        !engine.check_witness(&signer_account).unwrap(),
        "Entry -> ContractA -> System.Runtime.LoadScript must NOT satisfy CalledByEntry"
    );

    // Unwind dynamically loaded script -> back in ContractA -> CalledByEntry is true again.
    engine.execute_until_invocation_stack_depth(2);
    assert!(engine.check_witness(&signer_account).unwrap());
}

#[test]
fn lazy_storage_find_promotes_prior_reads_for_live_cell_aliasing() {
    let base = Arc::new(PersistenceDataCache::new(false));
    let ctx = StorageContext {
        id: 7,
        is_read_only: false,
    };
    let key = StorageKey::from_slice(ctx.id, b"p_alpha");
    base.add(key.clone(), StorageItem::from_bytes(b"v1".to_vec()));

    let tx_cache = Arc::new(base.clone_cache_from_arc());
    let mut engine = ApplicationEngine::new(
        TriggerType::Application,
        None,
        tx_cache,
        None,
        ProtocolSettings::default(),
        TEST_MODE_GAS,
        None,
        test_services(),
    )
    .unwrap();

    // 1. Read before any Storage.Find (lazy path: no live cell yet).
    assert_eq!(
        engine.get_storage_item(&ctx, b"p_alpha"),
        Some(b"v1".to_vec())
    );
    // 2. Open Storage.Find — must promote `p_alpha` into live_cells before scanning.
    let iter = engine
        .find_storage_entries(&ctx, b"p_", FindOptions::ValuesOnly)
        .unwrap();
    let iter_id = engine.store_storage_iterator(iter).unwrap();
    // 3. Mutate `p_alpha` after Find and before Next() (C# DataCache.Seek aliasing).
    engine
        .put_storage_item(&ctx, b"p_alpha", b"v2_updated")
        .unwrap();
    assert!(engine.iterator_next_internal(iter_id).unwrap());
    assert_eq!(
        engine.iterator_value(iter_id).unwrap(),
        StackItem::from_byte_string(b"v2_updated".as_slice())
    );
}

#[test]
fn callt_fault_messages_match_csharp_shapes() {
    use crate::manifest::{ContractAbi, ContractManifest, ContractMethodDescriptor};
    use crate::method_token::MethodToken;
    use crate::{ContractState, NefFile};
    use neo_vm::interop_service::InteropHost;

    let target_hash = UInt160::from_bytes(&[0x71; 20]).unwrap();
    let target_method = ContractMethodDescriptor {
        name: "doWork".to_string(),
        parameters: Vec::new(),
        return_type: ContractParameterType::Void,
        offset: 0,
        safe: true,
    };
    let mut target_manifest = ContractManifest::new("Target".to_string());
    target_manifest.abi = ContractAbi::new(vec![target_method], Vec::new());
    let missing_token =
        MethodToken::new(target_hash, "missing".to_string(), 0, false, CallFlags::ALL)
            .expect("token");
    let mut caller_nef = NefFile::new("test".to_string(), vec![OpCode::RET.byte()]);
    caller_nef.tokens = vec![missing_token];
    let caller_hash = UInt160::from_bytes(&[0x70; 20]).unwrap();
    let caller = Arc::new(ContractState {
        id: 1,
        update_counter: 0,
        hash: caller_hash,
        nef: caller_nef,
        manifest: ContractManifest::new("Caller".to_string()),
    });

    // Empty InvalidOperationException for out-of-range token (C# OnCallT).
    let mut engine = ApplicationEngine::new(
        TriggerType::Application,
        None,
        Arc::new(PersistenceDataCache::new(false)),
        None,
        ProtocolSettings::default(),
        TEST_MODE_GAS,
        None,
        test_services(),
    )
    .expect("engine");
    let caller_for_empty = Arc::clone(&caller);
    engine
        .load_script_with_state(vec![OpCode::RET.byte()], -1, 0, move |state| {
            state.call_flags = CallFlags::ALL;
            state.script_hash = Some(caller_for_empty.hash);
            state.contract = Some(caller_for_empty);
        })
        .expect("load for empty-token case");
    {
        let mut vm = engine.vm_engine.take();
        let err = engine.on_callt(&mut vm, 99).expect_err("bad token");
        engine.vm_engine.restore(vm);
        match err {
            neo_vm::VmError::CatchableException { message } => {
                assert_eq!(message, "", "C# empty InvalidOperationException");
            }
            other => panic!("expected empty catchable exception, got {other}"),
        }
    }

    // Missing method: fault exception / CATCH bytes observe C# Method "…" text.
    let mut script = ScriptBuilder::new();
    script.emit_instruction(OpCode::CALLT, &0u16.to_le_bytes());
    script.emit_opcode(OpCode::RET);
    let script_bytes = script.to_array();

    let mut engine = ApplicationEngine::new(
        TriggerType::Application,
        None,
        Arc::new(PersistenceDataCache::new(false)),
        None,
        ProtocolSettings::default(),
        TEST_MODE_GAS,
        None,
        test_services(),
    )
    .expect("engine");
    engine.put_contract_cache(
        target_hash,
        ContractState {
            id: 2,
            update_counter: 0,
            hash: target_hash,
            nef: NefFile::new("test".to_string(), vec![OpCode::RET.byte()]),
            manifest: target_manifest,
        },
    );
    let caller_for_state = Arc::clone(&caller);
    engine
        .load_script_with_state(script_bytes, -1, 0, move |state| {
            state.call_flags = CallFlags::ALL;
            state.script_hash = Some(caller_for_state.hash);
            state.contract = Some(caller_for_state);
        })
        .expect("load");

    let state = engine.execute_allow_fault();
    let expected = format!(
        "Method \"missing\" with 0 parameter(s) doesn't exist in the contract {target_hash}."
    );
    assert_eq!(state, VmState::FAULT);
    let fault = engine.fault_exception().expect("fault exception");
    assert!(
        fault == expected || fault.starts_with(&expected),
        "expected C# missing-method text, got: {fault}"
    );
    assert!(
        !fault.contains("CALLT failed:"),
        "must not wrap with CALLT failed: — got: {fault}"
    );
}
