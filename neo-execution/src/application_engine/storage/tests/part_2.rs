#![allow(unused_imports)]

use super::super::*;
use super::*;
use crate::error::CoreResult;
use neo_protocol::signer::Signer;
use neo_vm::{RwKey, RwSetTracker, ScriptBuilder, VmState};

#[test]
fn runtime_notify_rejects_aliased_compound_and_oversized_payload_legacy_and_basilisk() {
    let setup_engine = |basilisk: bool, huyao: bool| {
        let mut settings = ProtocolSettings::default();
        if basilisk {
            settings.hardforks.insert(Hardfork::HfBasilisk, 0);
        }
        if huyao {
            settings.hardforks.insert(Hardfork::HfHuyao, 1);
        }
        let mut contract = ContractState {
            id: CONTRACT_ID,
            hash: UInt160::from_bytes(&[0x55; 20]).unwrap(),
            ..Default::default()
        };
        contract.manifest.abi.events.push(
            crate::manifest::ContractEventDescriptor::new(
                "Ev".to_string(),
                vec![
                    crate::manifest::ContractParameterDefinition::new(
                        "data".to_string(),
                        neo_primitives::ContractParameterType::Array,
                    )
                    .unwrap(),
                ],
            )
            .unwrap(),
        );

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
        engine.put_contract_cache(contract.hash, contract.clone());
        let contract_arc = Arc::new(contract);
        engine
            .load_script_with_state(vec![OpCode::RET.byte()], -1, 0, move |state| {
                state.call_flags = CallFlags::ALL;
                state.script_hash = Some(contract_arc.hash);
                state.contract = Some(Arc::clone(&contract_arc));
            })
            .expect("load script");
        engine
    };

    for (basilisk, huyao) in [(false, false), (true, false), (true, true)] {
        // 1. C# RuntimeNotify / RuntimeNotifyV1 calls BinarySerializer.Serialize(..., 1024, MaxStackSize),
        // which rejects repeated (non-circular aliased) compound references.
        let mut engine = setup_engine(basilisk, huyao);
        let shared_inner = StackItem::from_array(vec![StackItem::from_int(1)]);
        let aliased = StackItem::from_array(vec![shared_inner.clone(), shared_inner]);
        engine
            .push(StackItem::from_array(vec![aliased]))
            .expect("push state");
        engine
            .push(StackItem::from_byte_string(b"Ev".to_vec()))
            .expect("push event");
        assert!(
            engine.runtime_notify().is_err(),
            "aliased compound must fault under C# BinarySerializer (basilisk={basilisk})"
        );

        // 2. Serialized state > 1024 bytes must fault in both legacy and Basilisk paths.
        let mut engine = setup_engine(basilisk, huyao);
        let oversized = StackItem::from_byte_string(vec![0x42u8; 1025]);
        engine
            .push(StackItem::from_array(vec![oversized]))
            .expect("push state");
        engine
            .push(StackItem::from_byte_string(b"Ev".to_vec()))
            .expect("push event");
        assert!(
            engine.runtime_notify().is_err(),
            "oversized notification > 1024 bytes must fault (basilisk={basilisk})"
        );
    }

    // 3. Direct non-aliased RuntimeNotify succeeds and coerces Buffer -> ByteString.
    let mut engine = setup_engine(true, true);
    let inner = StackItem::from_array(vec![
        StackItem::from_int(1),
        StackItem::from_buffer(vec![0xAB, 0xCD]),
    ]);
    let outer = StackItem::from_array(vec![inner]);
    engine
        .push(StackItem::from_array(vec![outer]))
        .expect("push state");
    engine
        .push(StackItem::from_byte_string(b"Ev".to_vec()))
        .expect("push event");
    engine
        .runtime_notify()
        .expect("non-aliased notify succeeds");
    let emitted = engine
        .notifications()
        .first()
        .expect("notification")
        .state
        .clone();
    let StackItem::Array(outer_arr) = &emitted[0] else {
        panic!("expected outer array");
    };
    let StackItem::Array(inner_arr) = &outer_arr.items()[0] else {
        panic!("expected inner array");
    };
    assert!(matches!(&inner_arr.items()[1], StackItem::ByteString(b) if b == &[0xAB, 0xCD]));
}

#[test]
fn send_notification_counted_huyao_preserves_shared_compound_identity_and_coerces_buffer() {
    let mut settings = ProtocolSettings::default();
    settings.hardforks.insert(Hardfork::HfBasilisk, 0);
    // `NoopStateReader::current_index` returns 0 (so `persisting_index()` is 1).
    // Activating `HfHuyao` at 1 keeps `from_policy == false` while enabling `HfHuyao`.
    settings.hardforks.insert(Hardfork::HfHuyao, 1);

    let contract = ContractState {
        id: CONTRACT_ID,
        hash: UInt160::from_bytes(&[0x55; 20]).unwrap(),
        ..Default::default()
    };

    let run_send = |shared: bool| -> (i64, Vec<StackItem>) {
        let snapshot = Arc::new(PersistenceDataCache::new(false));
        let mut engine = ApplicationEngine::new(
            TriggerType::Application,
            None,
            snapshot,
            None,
            settings.clone(),
            TEST_MODE_GAS,
            None,
            test_services(),
        )
        .expect("engine");
        engine.put_contract_cache(contract.hash, contract.clone());

        let make_inner = || {
            StackItem::from_array(vec![
                StackItem::from_int(1),
                StackItem::from_int(2),
                StackItem::from_int(3),
                StackItem::from_buffer(vec![0xAB, 0xCD]),
            ])
        };
        let outer = if shared {
            let item = make_inner();
            StackItem::from_array(vec![item.clone(), item])
        } else {
            StackItem::from_array(vec![make_inner(), make_inner()])
        };
        let count = engine
            .send_notification_counted(contract.hash, "Ev".to_string(), vec![outer])
            .expect("send_notification_counted succeeds");

        let state = engine
            .notifications()
            .first()
            .expect("notification")
            .state
            .clone();
        (count, state)
    };

    let (shared_count, shared_state) = run_send(true);
    let (distinct_count, _distinct_state) = run_send(false);
    // Repeated compound reference avoids recounting its 4 inner elements in DeepCopy.
    assert_eq!(distinct_count - shared_count, 4);

    // Inner Buffer items are coerced to immutable ByteString in notification state.
    let StackItem::Array(outer) = &shared_state[0] else {
        panic!("expected outer array");
    };
    let outer_items = outer.items();
    let StackItem::Array(inner) = &outer_items[0] else {
        panic!("expected inner array");
    };
    let inner_items = inner.items();
    assert!(matches!(&inner_items[3], StackItem::ByteString(b) if b == &[0xAB, 0xCD]));
}

#[test]
fn runtime_log_succeeds_without_script_container() {
    let snapshot = Arc::new(PersistenceDataCache::new(false));
    let mut engine = ApplicationEngine::new(
        TriggerType::Application,
        None,
        snapshot,
        None,
        ProtocolSettings::default(),
        TEST_MODE_GAS,
        None,
        test_services(),
    )
    .expect("engine");
    engine
        .load_script(vec![OpCode::RET.byte()], CallFlags::ALL, None)
        .expect("load script");
    engine
        .push(StackItem::from_byte_string(b"containerless-log".to_vec()))
        .expect("push log message");
    engine
        .runtime_log()
        .expect("runtime_log must succeed without script container");
    assert_eq!(engine.logs().len(), 1);
    assert_eq!(engine.logs()[0].message, "containerless-log");
    assert!(engine.logs()[0].script_container.is_none());
}

#[test]
fn create_multisig_account_syscall_rejects_negative_i64_wrapping_to_one() {
    use neo_vm::ScriptBuilder;

    let pubkey =
        neo_cryptography::Secp256r1Crypto::derive_public_key(&[0x11; 32]).expect("derive pubkey");
    let mut builder = ScriptBuilder::new();
    builder.emit_push(&pubkey);
    builder.emit_push_int(1);
    builder.emit_opcode(OpCode::PACK);
    // -(1 << 32) + 1 truncates to 1i32 under `as i32`, which must FAULT.
    builder.emit_push_int(-(1i64 << 32) + 1);
    builder
        .emit_syscall("System.Contract.CreateMultisigAccount")
        .expect("syscall");
    builder.emit_opcode(OpCode::RET);

    let snapshot = Arc::new(PersistenceDataCache::new(false));
    let mut engine = ApplicationEngine::new(
        TriggerType::Application,
        None,
        snapshot,
        None,
        ProtocolSettings::default(),
        TEST_MODE_GAS,
        None,
        test_services(),
    )
    .expect("engine");
    engine
        .load_script(builder.to_array(), CallFlags::ALL, None)
        .expect("load script");
    let _ = engine.execute();
    assert_eq!(engine.state(), neo_vm::VmState::FAULT);
}

#[test]
fn create_multisig_account_converts_bytes_before_fee_and_decodes_after_fee() {
    use neo_protocol::hardfork::Hardfork;

    let mut settings = ProtocolSettings::testnet();
    settings.hardforks.remove(&Hardfork::HfHuyao);

    // 1. Non-byte element fails conversion before charging per-key CheckSig fee.
    let snapshot = Arc::new(PersistenceDataCache::new(false));
    let mut eng_bad_type = ApplicationEngine::new(
        TriggerType::Application,
        None,
        Arc::clone(&snapshot),
        None,
        settings.clone(),
        TEST_MODE_GAS,
        None,
        test_services(),
    )
    .expect("engine");
    eng_bad_type
        .load_script(vec![OpCode::RET.byte()], CallFlags::ALL, None)
        .expect("script");
    assert!(
        eng_bad_type
            .create_multisig_account(1, vec![StackItem::from_array(vec![])])
            .is_err()
    );
    assert_eq!(eng_bad_type.fee_consumed(), 0);

    // 2. Valid ByteString of bad curve bytes charges CheckSig fee before DecodePublicKeys fails.
    let mut eng_bad_curve = ApplicationEngine::new(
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
    eng_bad_curve
        .load_script(vec![OpCode::RET.byte()], CallFlags::ALL, None)
        .expect("script");
    assert!(
        eng_bad_curve
            .create_multisig_account(1, vec![StackItem::from_byte_string(vec![0xff; 33])])
            .is_err()
    );
    assert!(eng_bad_curve.fee_consumed() > 0);
}

#[test]
fn storage_get_delete_find_accept_keys_over_64_bytes_while_put_faults() {
    let long_key = vec![b'k'; MAX_STORAGE_KEY_SIZE + 17];

    // Put with >64-byte key still faults.
    {
        let snapshot = Arc::new(PersistenceDataCache::new(false));
        let mut script = ScriptBuilder::new();
        script.emit_push(b"v");
        script.emit_push(&long_key);
        emit_get_context(&mut script);
        script.emit_syscall("System.Storage.Put").expect("put");
        script.emit_opcode(OpCode::RET);
        let (mut engine, _) = contract_engine(snapshot, script.to_array());
        assert_eq!(engine.execute_allow_fault(), VmState::FAULT);
    }

    // Get, Delete, Find, and FindWithStart all accept >64-byte keys/prefixes without faulting.
    for (syscall, push_options, push_start) in [
        ("System.Storage.Get", false, false),
        ("System.Storage.Delete", false, false),
        ("System.Storage.Find", true, false),
        ("System.Storage.FindWithStart", true, true),
    ] {
        let snapshot = Arc::new(PersistenceDataCache::new(false));
        let mut script = ScriptBuilder::new();
        if push_options {
            script.emit_push_int(0);
        }
        if push_start {
            script.emit_push(b"0");
        }
        script.emit_push(&long_key);
        emit_get_context(&mut script);
        script.emit_syscall(syscall).expect("syscall");
        script.emit_opcode(OpCode::RET);
        let (mut engine, _) = huyao_contract_engine(snapshot, script.to_array());
        assert_eq!(
            engine.execute_allow_fault(),
            VmState::HALT,
            "{syscall} with >64-byte key must HALT"
        );
    }
}

#[test]
fn witness_condition_group_and_called_by_group_do_not_require_read_states() {
    let group_pub =
        neo_cryptography::Secp256r1Crypto::derive_public_key(&[0x22; 32]).expect("pubkey");
    let group_point = neo_cryptography::ECPoint::decode_compressed_with_curve(
        neo_cryptography::ECCurve::Secp256r1,
        &group_pub,
    )
    .expect("point");

    let mut caller_contract = ContractState {
        id: 10,
        hash: UInt160::from_bytes(&[0x10; 20]).unwrap(),
        ..Default::default()
    };
    caller_contract
        .manifest
        .groups
        .push(crate::manifest::ContractGroup {
            pub_key: group_point.clone(),
            signature: vec![0u8; 64],
        });

    let mut callee_contract = ContractState {
        id: 11,
        hash: UInt160::from_bytes(&[0x11; 20]).unwrap(),
        ..Default::default()
    };
    callee_contract
        .manifest
        .groups
        .push(crate::manifest::ContractGroup {
            pub_key: group_point,
            signature: vec![0u8; 64],
        });

    let snapshot = Arc::new(PersistenceDataCache::new(false));
    let mut engine = ApplicationEngine::new(
        TriggerType::Application,
        None,
        snapshot,
        None,
        ProtocolSettings::default(),
        TEST_MODE_GAS,
        None,
        test_services(),
    )
    .expect("engine");

    let caller_arc = Arc::new(caller_contract);
    let callee_arc = Arc::new(callee_contract);
    let caller_for_ctx = Arc::clone(&caller_arc);
    let callee_for_ctx = Arc::clone(&callee_arc);
    engine
        .load_script_with_state(vec![OpCode::RET.byte()], 0, 0, move |state| {
            state.call_flags = CallFlags::NONE;
            state.script_hash = Some(caller_for_ctx.hash);
            state.contract = Some(caller_for_ctx);
        })
        .expect("caller");
    let caller_ctx = engine.vm_engine.engine().current_context().cloned();
    engine
        .load_script_with_state(vec![OpCode::RET.byte()], 0, 0, move |state| {
            state.call_flags = CallFlags::NONE;
            state.script_hash = Some(callee_for_ctx.hash);
            state.contract = Some(callee_for_ctx);
            state.calling_context = caller_ctx;
        })
        .expect("callee");

    let group_cond = neo_primitives::WitnessCondition::Group {
        group: group_pub.clone(),
    };
    let called_by_group_cond = neo_primitives::WitnessCondition::CalledByGroup { group: group_pub };

    // 1. Without CallFlags::READ_STATES, both Group and CalledByGroup must fail.
    assert!(
        engine.match_witness_condition(&group_cond).is_err(),
        "Group condition must require CallFlags::READ_STATES"
    );
    assert!(
        engine
            .match_witness_condition(&called_by_group_cond)
            .is_err(),
        "CalledByGroup condition must require CallFlags::READ_STATES"
    );

    // 2. With READ_STATES, contracts only on ExecutionContextState (not in ContractManagement
    // snapshot) must return Ok(false).
    let mut noop_read_states_engine = ApplicationEngine::new(
        TriggerType::Application,
        None,
        Arc::new(PersistenceDataCache::new(false)),
        None,
        ProtocolSettings::default(),
        TEST_MODE_GAS,
        None,
        test_services(),
    )
    .expect("noop_read_states_engine");
    let caller_arc2 = Arc::clone(&caller_arc);
    let callee_arc2 = Arc::clone(&callee_arc);
    noop_read_states_engine
        .load_script_with_state(vec![OpCode::RET.byte()], 0, 0, move |state| {
            state.call_flags = CallFlags::READ_STATES;
            state.script_hash = Some(caller_arc2.hash);
            state.contract = Some(caller_arc2);
        })
        .expect("caller2");
    let caller2_ctx = noop_read_states_engine
        .vm_engine
        .engine()
        .current_context()
        .cloned();
    noop_read_states_engine
        .load_script_with_state(vec![OpCode::RET.byte()], 0, 0, move |state| {
            state.call_flags = CallFlags::READ_STATES;
            state.script_hash = Some(callee_arc2.hash);
            state.contract = Some(callee_arc2);
            state.calling_context = caller2_ctx;
        })
        .expect("callee2");
    assert!(
        !noop_read_states_engine
            .match_witness_condition(&group_cond)
            .expect("Group condition with READ_STATES")
    );
    assert!(
        !noop_read_states_engine
            .match_witness_condition(&called_by_group_cond)
            .expect("CalledByGroup condition with READ_STATES")
    );

    // 3. With READ_STATES and contracts present in the snapshot ContractManagement reader,
    // both return Ok(true).
    struct MapContractReader(std::collections::BTreeMap<UInt160, ContractState>);
    impl NativeStateReader for MapContractReader {
        fn contract(
            &self,
            _snapshot: &PersistenceDataCache,
            hash: &UInt160,
        ) -> CoreResult<Option<ContractState>> {
            Ok(self.0.get(hash).cloned())
        }
        fn current_index(&self, _snapshot: &PersistenceDataCache) -> CoreResult<u32> {
            Ok(0)
        }
        fn is_blocked(
            &self,
            _snapshot: &PersistenceDataCache,
            _hash: &UInt160,
        ) -> CoreResult<bool> {
            Ok(false)
        }
        fn whitelisted_fee(
            &self,
            _snapshot: &PersistenceDataCache,
            _hash: &UInt160,
            _method: &str,
            _param_count: u32,
        ) -> CoreResult<Option<i64>> {
            Ok(None)
        }
        fn oracle_original_signers(
            &self,
            _snapshot: &PersistenceDataCache,
            _id: u64,
        ) -> CoreResult<Option<Vec<Signer>>> {
            Ok(None)
        }
    }

    let mut contracts = std::collections::BTreeMap::new();
    contracts.insert(caller_arc.hash, (*caller_arc).clone());
    contracts.insert(callee_arc.hash, (*callee_arc).clone());
    let mut services = test_services();
    services.state_reader = Arc::new(MapContractReader(contracts));

    let mut live_engine = ApplicationEngine::new(
        TriggerType::Application,
        None,
        Arc::new(PersistenceDataCache::new(false)),
        None,
        ProtocolSettings::default(),
        TEST_MODE_GAS,
        None,
        services,
    )
    .expect("live engine");
    let live_caller = Arc::clone(&caller_arc);
    let live_callee = Arc::clone(&callee_arc);
    live_engine
        .load_script_with_state(vec![OpCode::RET.byte()], 0, 0, move |state| {
            state.call_flags = CallFlags::READ_STATES;
            state.script_hash = Some(live_caller.hash);
        })
        .expect("live caller");
    let live_caller_ctx = live_engine.vm_engine.engine().current_context().cloned();
    live_engine
        .load_script_with_state(vec![OpCode::RET.byte()], 0, 0, move |state| {
            state.call_flags = CallFlags::READ_STATES;
            state.script_hash = Some(live_callee.hash);
            state.calling_context = live_caller_ctx;
        })
        .expect("live callee");
    assert!(
        live_engine
            .match_witness_condition(&group_cond)
            .expect("Group condition with live ContractManagement")
    );
    assert!(
        live_engine
            .match_witness_condition(&called_by_group_cond)
            .expect("CalledByGroup condition with live ContractManagement")
    );
}

#[test]
fn check_multisig_accepts_struct_and_decodes_pubkeys_lazily() {
    let priv_key = [0x33u8; 32];
    let valid_pk = neo_cryptography::Secp256r1Crypto::derive_public_key(&priv_key).expect("pubkey");

    // 1. Struct operands for public keys and signatures must HALT false (valid 64-zero sig doesn't match).
    {
        let snapshot = Arc::new(PersistenceDataCache::new(false));
        let mut script = ScriptBuilder::new();
        script.emit_push(&[0u8; 64]);
        script.emit_push_int(1);
        script.emit_opcode(OpCode::PACKSTRUCT);
        script.emit_push(&valid_pk);
        script.emit_push_int(1);
        script.emit_opcode(OpCode::PACKSTRUCT);
        script
            .emit_syscall("System.Crypto.CheckMultisig")
            .expect("syscall");
        script.emit_opcode(OpCode::RET);
        let container: Arc<dyn Verifiable> =
            Arc::new(neo_protocol::transaction::Transaction::new());
        let (mut engine, _) =
            contract_engine_with_container(snapshot, script.to_array(), Some(container));
        assert_eq!(engine.execute_allow_fault(), VmState::HALT);
        assert!(
            !engine.result_stack().peek(0).unwrap().as_bool().unwrap(),
            "CheckMultisig with Struct arguments must HALT false"
        );
    }

    // 2. Unvisited trailing invalid public key `[valid_pk, b"bad"]` with a matching
    //    first signature must HALT true (C# v3.11.2 decodes pubkeys[j] lazily).
    {
        let tx = neo_protocol::transaction::Transaction::new();
        let settings = ProtocolSettings::default();
        let mut sign_data = Vec::with_capacity(36);
        sign_data.extend_from_slice(&settings.network.to_le_bytes());
        sign_data.extend_from_slice(&tx.hash().as_bytes());
        let valid_sig =
            neo_cryptography::Secp256r1Crypto::sign(&sign_data, &priv_key).expect("sign");

        let snapshot = Arc::new(PersistenceDataCache::new(false));
        let mut script = ScriptBuilder::new();
        script.emit_push(&valid_sig);
        script.emit_push_int(1);
        script.emit_opcode(OpCode::PACK);
        script.emit_push(b"bad");
        script.emit_push(&valid_pk);
        script.emit_push_int(2);
        script.emit_opcode(OpCode::PACK);
        script
            .emit_syscall("System.Crypto.CheckMultisig")
            .expect("syscall");
        script.emit_opcode(OpCode::RET);
        let container: Arc<dyn Verifiable> = Arc::new(tx);
        let (mut engine, _) =
            contract_engine_with_container(snapshot, script.to_array(), Some(container));
        assert_eq!(engine.execute_allow_fault(), VmState::HALT);
        assert!(
            engine.result_stack().peek(0).unwrap().as_bool().unwrap(),
            "CheckMultisig must HALT true without decoding unvisited trailing pubkey"
        );
    }

    // 3. When the loop actually visits the invalid trailing public key, it FAULTs.
    {
        let snapshot = Arc::new(PersistenceDataCache::new(false));
        let mut script = ScriptBuilder::new();
        script.emit_push(&[0u8; 64]);
        script.emit_push_int(1);
        script.emit_opcode(OpCode::PACK);
        script.emit_push(b"bad");
        script.emit_push(&valid_pk);
        script.emit_push_int(2);
        script.emit_opcode(OpCode::PACK);
        script
            .emit_syscall("System.Crypto.CheckMultisig")
            .expect("syscall");
        script.emit_opcode(OpCode::RET);
        let container: Arc<dyn Verifiable> =
            Arc::new(neo_protocol::transaction::Transaction::new());
        let (mut engine, _) =
            contract_engine_with_container(snapshot, script.to_array(), Some(container));
        assert_eq!(engine.execute_allow_fault(), VmState::FAULT);
    }

    // 4. 2-of-2 where sig[0] fails valid_pk hits `m - i > n - j` early exit and HALTs false
    //    without touching trailing `b"bad"`.
    {
        let snapshot = Arc::new(PersistenceDataCache::new(false));
        let mut script = ScriptBuilder::new();
        script.emit_push(&[0u8; 64]);
        script.emit_push(&[0u8; 64]);
        script.emit_push_int(2);
        script.emit_opcode(OpCode::PACK);
        script.emit_push(b"bad");
        script.emit_push(&valid_pk);
        script.emit_push_int(2);
        script.emit_opcode(OpCode::PACK);
        script
            .emit_syscall("System.Crypto.CheckMultisig")
            .expect("syscall");
        script.emit_opcode(OpCode::RET);
        let container: Arc<dyn Verifiable> =
            Arc::new(neo_protocol::transaction::Transaction::new());
        let (mut engine, _) =
            contract_engine_with_container(snapshot, script.to_array(), Some(container));
        assert_eq!(engine.execute_allow_fault(), VmState::HALT);
        assert!(
            !engine.result_stack().peek(0).unwrap().as_bool().unwrap(),
            "CheckMultisig must early-exit false before decoding skipped pubkey"
        );
    }
}

#[test]
fn check_multisig_validates_counts_before_charging_fee_and_check_sig_gorgon_rejects_short_sig() {
    let valid_pk =
        neo_cryptography::Secp256r1Crypto::derive_public_key(&[0x33; 32]).expect("pubkey");

    // n=0, m=0, m>n must error before charging CheckSig fee.
    for (pks, sigs) in [
        (vec![], vec![vec![0u8; 64]]),
        (vec![valid_pk.to_vec()], vec![]),
        (vec![valid_pk.to_vec()], vec![vec![0u8; 64], vec![0u8; 64]]),
    ] {
        let snapshot = Arc::new(PersistenceDataCache::new(false));
        let container: Arc<dyn Verifiable> =
            Arc::new(neo_protocol::transaction::Transaction::new());
        let mut engine = ApplicationEngine::new(
            TriggerType::Application,
            Some(container),
            snapshot,
            None,
            ProtocolSettings::default(),
            TEST_MODE_GAS,
            None,
            test_services(),
        )
        .expect("engine");
        engine
            .load_script(vec![OpCode::RET.byte()], CallFlags::ALL, None)
            .expect("load script");
        let sig_items: Vec<StackItem> = sigs.into_iter().map(StackItem::from_byte_string).collect();
        let pk_items: Vec<StackItem> = pks.into_iter().map(StackItem::from_byte_string).collect();
        engine
            .push(StackItem::from_array(sig_items))
            .expect("push sigs");
        engine
            .push(StackItem::from_array(pk_items))
            .expect("push pubkeys");
        assert!(engine.crypto_check_multisig().is_err());
        assert_eq!(
            engine.fee_consumed, 0,
            "CheckMultisig count validation must fail before charging fee"
        );
    }

    // CheckSig with 63-byte signature: pre-Gorgon returns false, post-Gorgon faults.
    for (gorgon_enabled, expect_fault) in [(false, false), (true, true)] {
        let mut settings = ProtocolSettings::default();
        // Keep config-based heights active by disabling Huyao (whose Policy lookup requires initialized storage).
        settings.hardforks.insert(Hardfork::HfHuyao, u32::MAX);
        settings.hardforks.insert(
            Hardfork::HfGorgon,
            if gorgon_enabled { 0 } else { u32::MAX },
        );
        let snapshot = Arc::new(PersistenceDataCache::new(false));
        let container: Arc<dyn Verifiable> =
            Arc::new(neo_protocol::transaction::Transaction::new());
        let mut script = ScriptBuilder::new();
        script.emit_push(&[0x55u8; 63]);
        script.emit_push(&valid_pk);
        script
            .emit_syscall("System.Crypto.CheckSig")
            .expect("syscall");
        script.emit_opcode(OpCode::RET);

        let mut engine = ApplicationEngine::new(
            TriggerType::Application,
            Some(container),
            snapshot,
            None,
            settings,
            TEST_MODE_GAS,
            None,
            test_services(),
        )
        .expect("engine");
        assert_eq!(
            engine.is_hardfork_enabled(Hardfork::HfGorgon),
            gorgon_enabled,
            "HfGorgon state must match test setup"
        );
        engine
            .load_script(script.to_array(), CallFlags::ALL, None)
            .expect("load");
        let state = engine.execute_allow_fault();
        if expect_fault {
            assert_eq!(state, VmState::FAULT, "post-Gorgon 63-byte sig must FAULT");
        } else {
            assert_eq!(
                state,
                VmState::HALT,
                "pre-Gorgon 63-byte sig must HALT false"
            );
            assert!(!engine.result_stack().peek(0).unwrap().as_bool().unwrap());
        }
    }
}

#[test]
fn check_multisig_rejects_huge_signature_count_without_oom() {
    let valid_pk =
        neo_cryptography::Secp256r1Crypto::derive_public_key(&[0x33; 32]).expect("pubkey");

    for huge_sig_count in [1_000_000_000i64, 1i64 << 60] {
        let snapshot = Arc::new(PersistenceDataCache::new(false));
        let mut script = ScriptBuilder::new();
        script.emit_push_int(huge_sig_count);
        script.emit_push(&valid_pk);
        script.emit_push_int(1);
        script.emit_opcode(OpCode::PACK);
        script
            .emit_syscall("System.Crypto.CheckMultisig")
            .expect("syscall");
        script.emit_opcode(OpCode::RET);
        let container: Arc<dyn Verifiable> =
            Arc::new(neo_protocol::transaction::Transaction::new());
        let (mut engine, _) =
            contract_engine_with_container(snapshot, script.to_array(), Some(container));
        assert_eq!(
            engine.execute_allow_fault(),
            VmState::FAULT,
            "CheckMultisig must fault cleanly for signature count {huge_sig_count}"
        );
    }
}
