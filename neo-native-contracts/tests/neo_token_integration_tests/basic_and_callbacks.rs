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
fn neo_token_has_correct_id() {
    let neo = NeoToken::new();
    assert_eq!(neo.id(), -5);
}

#[test]
fn neo_token_has_correct_name() {
    let neo = NeoToken::new();
    assert_eq!(neo.name(), "NeoToken");
}

#[test]
fn neo_token_hash_is_deterministic() {
    let neo1 = NeoToken::new();
    let neo2 = NeoToken::new();
    assert_eq!(neo1.hash(), neo2.hash());
}

#[test]
fn neo_token_symbol_is_neo() {
    let neo = NeoToken::new();
    assert_eq!(neo.symbol(), "NEO");
}

#[test]
fn neo_token_has_0_decimals() {
    let neo = NeoToken::new();
    assert_eq!(neo.decimals(), 0);
}

#[test]
fn neo_token_is_always_active() {
    let neo = NeoToken::new();
    let settings = ProtocolSettings::default();
    assert!(neo.is_active(&settings, 0));
    assert!(neo.is_active(&settings, 1000));
    assert!(neo.is_active(&settings, u32::MAX));
}

#[test]
fn neo_token_supports_nep17() {
    let neo = NeoToken::new();
    let settings = ProtocolSettings::default();
    let standards = neo.supported_standards(&settings, 0);
    assert!(standards.contains(&"NEP-17".to_string()));
}

#[test]
fn neo_token_active_in_returns_none() {
    let neo = NeoToken::new();
    assert_eq!(neo.active_in(), None);
}

#[test]
fn neo_token_has_required_methods() {
    let neo = NeoToken::new();
    let methods = neo.methods();

    let method_names: Vec<&str> = methods.iter().map(|m| m.name.as_str()).collect();
    assert!(method_names.contains(&"symbol"));
    assert!(method_names.contains(&"decimals"));
    assert!(method_names.contains(&"totalSupply"));
    assert!(method_names.contains(&"balanceOf"));
    assert!(method_names.contains(&"transfer"));
}

#[test]
fn neo_token_has_governance_methods() {
    let neo = NeoToken::new();
    let methods = neo.methods();

    let method_names: Vec<&str> = methods.iter().map(|m| m.name.as_str()).collect();
    assert!(method_names.contains(&"registerCandidate"));
    assert!(method_names.contains(&"unregisterCandidate"));
    assert!(method_names.contains(&"vote"));
    assert!(method_names.contains(&"getCandidates"));
    assert!(method_names.contains(&"getCommittee"));
}

#[test]
fn neo_token_total_supply_is_100_million() {
    let neo = NeoToken::new();
    let snapshot = Arc::new(PersistenceDataCache::new(false));
    let mut engine = make_test_engine(snapshot);

    let result = neo
        .invoke(&mut engine, "totalSupply", &[])
        .expect("totalSupply");
    assert_eq!(
        BigInt::from_signed_bytes_le(&result),
        BigInt::from(100_000_000)
    );
}

#[test]
fn neo_token_rejects_unknown_method() {
    let neo = NeoToken::new();
    let snapshot = Arc::new(PersistenceDataCache::new(false));
    let mut engine = make_test_engine(snapshot);

    let result = neo.invoke(&mut engine, "unknownMethod", &[]);
    assert!(result.is_err());
}

#[test]
fn try_catch_unwind_past_native_callbacks_and_factory_deploy() {
    use neo_native_contracts::ContractManagement;
    use neo_primitives::{
        CallFlags, ContractParameterType, Hardfork, TriggerType, UInt160, WitnessScope,
    };
    use neo_protocol::payloads::{Signer, Transaction};
    use neo_protocol::witness::Witness;
    use neo_smart_contract::application_engine::ApplicationEngine;
    use neo_smart_contract::contract_state::NefFile;
    use neo_smart_contract::manifest::{
        ContractAbi, ContractManifest, ContractMethodDescriptor, ContractParameterDefinition,
        ContractPermission, ContractPermissionDescriptor, WildCardContainer,
    };
    use neo_vm::{OpCode, ScriptBuilder, VmState};

    fn make_manifest(name: &str, methods: Vec<ContractMethodDescriptor>) -> Vec<u8> {
        let mut manifest = ContractManifest::new(name.to_string());
        manifest.permissions = vec![ContractPermission::new(
            ContractPermissionDescriptor::Wildcard,
            WildCardContainer::Wildcard,
        )];
        manifest.abi = ContractAbi::new(methods, Vec::new());
        manifest.to_json().unwrap().to_string().into_bytes()
    }

    fn deploy_via_native(
        engine: &mut ApplicationEngine,
        name: &str,
        script: Vec<u8>,
        methods: Vec<ContractMethodDescriptor>,
    ) -> UInt160 {
        let nef = NefFile::new(String::new(), script);
        let manifest_bytes = make_manifest(name, methods);
        let cm = ContractManagement::new();
        let bytes = engine
            .call_native_contract(
                cm.hash(),
                "deploy",
                &[nef.to_bytes(), manifest_bytes, Vec::new()],
            )
            .expect("deploy contract");
        let item = neo_vm::BinarySerializer::deserialize(&bytes, engine.execution_limits(), None)
            .expect("decode ContractState");
        let fields = item.as_array().expect("ContractState array");
        UInt160::from_bytes(&fields[2].as_bytes().unwrap()).unwrap()
    }

    // 1. TRY { NeoToken.transfer(...) } CATCH when onNEP17Payment THROWs:
    let mut settings = ProtocolSettings::testnet();
    settings.hardforks.insert(Hardfork::HfEchidna, 0);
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

    let neo = NeoToken::new();
    let cm = ContractManagement::new();
    let bft = neo_native_contracts::native::NativeHelpers::get_bft_address(
        &settings.standby_validators(),
    );
    let recipient = UInt160::from([0x33; 20]);

    // Contract that skips initial NEO receipt (from != Null) and THROWs on GAS mint (from == Null).
    // Method `run()` executes TRY { NeoToken.transfer(self, recipient, 100, null) } CATCH { DROP; PUSH 77 }.
    let mut contract_sb = ScriptBuilder::new();
    // offset 0: onNEP17Payment(from, amount, data) -> INITSLOT 0,3
    contract_sb.emit_instruction(OpCode::INITSLOT, &[0x00, 0x03]);
    contract_sb.emit_opcode(OpCode::LDARG0);
    contract_sb.emit_opcode(OpCode::ISNULL);
    contract_sb.emit_jump(OpCode::JMPIF, 3).unwrap();
    contract_sb.emit_opcode(OpCode::RET);
    contract_sb.emit_push_string("boom");
    contract_sb.emit_opcode(OpCode::THROW);
    let run_offset = contract_sb.len() as i32;
    // TRY/CATCH placeholder (emit_try / raw)
    let try_pos = contract_sb.len();
    contract_sb.emit_raw(&[OpCode::TRY.byte(), 0, 0]);
    contract_sb.emit_opcode(OpCode::PUSHNULL);
    contract_sb.emit_push_int(100);
    contract_sb.emit_push(&recipient.to_bytes());
    contract_sb
        .emit_syscall("System.Runtime.GetExecutingScriptHash")
        .unwrap();
    contract_sb.emit_push_int(4);
    contract_sb.emit_pack();
    contract_sb.emit_push_int(i64::from(CallFlags::ALL.bits()));
    contract_sb.emit_push_string("transfer");
    contract_sb.emit_push(&neo.hash().to_bytes());
    contract_sb.emit_syscall("System.Contract.Call").unwrap();
    contract_sb.emit_opcode(OpCode::DROP);
    let endtry_pos = contract_sb.len();
    contract_sb.emit_raw(&[OpCode::ENDTRY.byte(), 0]);
    let catch_pos = contract_sb.len();
    contract_sb.emit_opcode(OpCode::DROP);
    contract_sb.emit_push_int(77);
    let ret_pos = contract_sb.len();
    contract_sb.emit_opcode(OpCode::RET);

    let mut script_bytes = contract_sb.to_array();
    script_bytes[try_pos + 1] = (catch_pos - try_pos) as i8 as u8;
    script_bytes[endtry_pos + 1] = (ret_pos - endtry_pos) as i8 as u8;

    let methods = vec![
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
                ContractParameterDefinition::new("data".to_string(), ContractParameterType::Any)
                    .unwrap(),
            ],
            ContractParameterType::Void,
            0,
            false,
        )
        .unwrap(),
        ContractMethodDescriptor::new(
            "run".to_string(),
            Vec::new(),
            ContractParameterType::Integer,
            run_offset,
            false,
        )
        .unwrap(),
    ];

    let mut seed_tx = Transaction::new();
    seed_tx.set_signers(vec![Signer::new(bft, WitnessScope::GLOBAL)]);
    let mut seed_engine = ApplicationEngine::new(
        TriggerType::Application,
        Some(Arc::new(seed_tx)),
        Arc::clone(&snapshot),
        Some(genesis.clone()),
        settings.clone(),
        50_000_000_000,
        None,
        neo_native_contracts::native::composition::default_native_services(),
    )
    .expect("seed engine");
    seed_engine
        .load_script(vec![OpCode::RET.byte()], CallFlags::ALL, None)
        .unwrap();
    let contract_hash = deploy_via_native(&mut seed_engine, "UnwindSender", script_bytes, methods);
    let empty_data = neo_vm::BinarySerializer::serialize(
        &neo_vm::StackItem::null(),
        seed_engine.execution_limits(),
    )
    .unwrap();
    seed_engine
        .call_native_contract(
            neo.hash(),
            "transfer",
            &[
                bft.to_bytes(),
                contract_hash.to_bytes(),
                BigInt::from(100).to_signed_bytes_le(),
                empty_data,
            ],
        )
        .expect("seed 100 neo");
    seed_engine
        .process_pending_native_calls()
        .expect("callbacks");
    assert_eq!(seed_engine.execute_allow_fault(), VmState::HALT);

    // Block 2: run() invokes TRY { NeoToken.transfer(...) } CATCH -> GAS mint throws -> unwound.
    let mut block2 = genesis.clone();
    block2.header.set_index(2);
    block2.header.set_timestamp(31_000);
    let mut caller_sb = ScriptBuilder::new();
    caller_sb.emit_push_int(0);
    caller_sb.emit_pack();
    caller_sb.emit_push_int(i64::from(CallFlags::ALL.bits()));
    caller_sb.emit_push_string("run");
    caller_sb.emit_push(&contract_hash.to_bytes());
    caller_sb.emit_syscall("System.Contract.Call").unwrap();
    caller_sb.emit_opcode(OpCode::RET);

    let mut tx2 = Transaction::new();
    tx2.set_signers(vec![Signer::new(bft, WitnessScope::GLOBAL)]);
    tx2.set_witnesses(vec![Witness::empty()]);
    let tx2: Arc<dyn neo_primitives::Verifiable> = Arc::new(tx2);
    let mut run_engine = ApplicationEngine::new(
        TriggerType::Application,
        Some(Arc::clone(&tx2)),
        Arc::clone(&snapshot),
        Some(block2.clone()),
        settings.clone(),
        50_000_000_000,
        None,
        neo_native_contracts::native::composition::default_native_services(),
    )
    .expect("run engine");
    run_engine
        .load_script(caller_sb.to_array(), CallFlags::ALL, None)
        .unwrap();
    // 1. C# `ApplicationEngine.ContextUnloaded` (`contractTasks`): an unhandled exception unwinding out of
    // a native-contract callback (`onNEP17Payment`) faults the entire VM with `VMUnhandledException`,
    // even if the caller wrapped `NeoToken.transfer(...)` inside `TRY`/`CATCH`.
    assert_eq!(run_engine.execute_allow_fault(), VmState::FAULT);
    assert!(run_engine.fault_exception().is_some());
    assert!(
        !run_engine
            .notifications()
            .iter()
            .any(|n| n.script_hash == neo.hash() && n.event_name == "Transfer"),
        "faulted NeoToken.transfer must not leave Transfer notification"
    );
    assert_eq!(
        neo.balance_of_snapshot(snapshot.as_ref(), &contract_hash)
            .unwrap(),
        BigInt::from(100)
    );
    assert_eq!(
        neo.balance_of_snapshot(snapshot.as_ref(), &recipient)
            .unwrap(),
        BigInt::from(0)
    );

    // 2. ContractManagement.deploy inside TRY/CATCH when _deploy throws + factory deploy (#6a):
    let mut bad_child_sb = ScriptBuilder::new();
    bad_child_sb.emit_instruction(OpCode::INITSLOT, &[0x00, 0x02]);
    bad_child_sb.emit_push_string("bad_deploy");
    bad_child_sb.emit_opcode(OpCode::THROW);
    let bad_child_nef = NefFile::new(String::new(), bad_child_sb.to_array()).to_bytes();
    let bad_child_manifest = make_manifest(
        "ThrowingChild",
        vec![
            ContractMethodDescriptor::new(
                "_deploy".to_string(),
                vec![
                    ContractParameterDefinition::new(
                        "data".to_string(),
                        ContractParameterType::Any,
                    )
                    .unwrap(),
                    ContractParameterDefinition::new(
                        "update".to_string(),
                        ContractParameterType::Boolean,
                    )
                    .unwrap(),
                ],
                ContractParameterType::Void,
                0,
                false,
            )
            .unwrap(),
        ],
    );

    let mut try_deploy_sb = ScriptBuilder::new();
    let td_try = try_deploy_sb.len();
    try_deploy_sb.emit_raw(&[OpCode::TRY_L.byte(), 0, 0, 0, 0, 0, 0, 0, 0]);
    try_deploy_sb.emit_opcode(OpCode::PUSHNULL);
    try_deploy_sb.emit_push(&bad_child_manifest);
    try_deploy_sb.emit_push(&bad_child_nef);
    try_deploy_sb.emit_push_int(3);
    try_deploy_sb.emit_pack();
    try_deploy_sb.emit_push_int(i64::from(CallFlags::ALL.bits()));
    try_deploy_sb.emit_push_string("deploy");
    try_deploy_sb.emit_push(&cm.hash().to_bytes());
    try_deploy_sb.emit_syscall("System.Contract.Call").unwrap();
    try_deploy_sb.emit_opcode(OpCode::DROP);
    let td_endtry = try_deploy_sb.len();
    try_deploy_sb.emit_raw(&[OpCode::ENDTRY.byte(), 0]);
    let td_catch = try_deploy_sb.len();
    try_deploy_sb.emit_opcode(OpCode::DROP);
    try_deploy_sb.emit_push_int(88);
    let td_ret = try_deploy_sb.len();
    try_deploy_sb.emit_opcode(OpCode::RET);
    let mut td_bytes = try_deploy_sb.to_array();
    let catch_rel = ((td_catch - td_try) as i32).to_le_bytes();
    td_bytes[td_try + 1..td_try + 5].copy_from_slice(&catch_rel);
    td_bytes[td_endtry + 1] = (td_ret - td_endtry) as i8 as u8;

    let mut deploy_engine = ApplicationEngine::new(
        TriggerType::Application,
        Some(Arc::clone(&tx2)),
        Arc::clone(&snapshot),
        Some(block2.clone()),
        settings.clone(),
        50_000_000_000,
        None,
        neo_native_contracts::native::composition::default_native_services(),
    )
    .expect("deploy_engine");
    deploy_engine
        .load_script(td_bytes, CallFlags::ALL, None)
        .unwrap();
    // 2. Similarly, if `_deploy` throws an unhandled exception, ContextUnloaded faults even inside outer TRY/CATCH.
    assert_eq!(deploy_engine.execute_allow_fault(), VmState::FAULT);
    assert!(deploy_engine.fault_exception().is_some());
    assert!(
        !deploy_engine
            .notifications()
            .iter()
            .any(|n| n.script_hash == cm.hash() && n.event_name == "Deploy"),
        "faulted deploy must not emit Deploy notification"
    );

    // Factory contract whose `_deploy` deploys a valid child contract (#6a):
    let ok_child_nef = NefFile::new(String::new(), vec![OpCode::RET.byte()]).to_bytes();
    let ok_child_manifest = make_manifest(
        "FactoryChild",
        vec![
            ContractMethodDescriptor::new(
                "ping".to_string(),
                Vec::new(),
                ContractParameterType::Void,
                0,
                true,
            )
            .unwrap(),
        ],
    );
    let mut factory_deploy_sb = ScriptBuilder::new();
    factory_deploy_sb.emit_instruction(OpCode::INITSLOT, &[0x00, 0x02]);
    factory_deploy_sb.emit_opcode(OpCode::PUSHNULL);
    factory_deploy_sb.emit_push(&ok_child_manifest);
    factory_deploy_sb.emit_push(&ok_child_nef);
    factory_deploy_sb.emit_push_int(3);
    factory_deploy_sb.emit_pack();
    factory_deploy_sb.emit_push_int(i64::from(CallFlags::ALL.bits()));
    factory_deploy_sb.emit_push_string("deploy");
    factory_deploy_sb.emit_push(&cm.hash().to_bytes());
    factory_deploy_sb
        .emit_syscall("System.Contract.Call")
        .unwrap();
    factory_deploy_sb.emit_opcode(OpCode::DROP);
    factory_deploy_sb.emit_opcode(OpCode::RET);
    let factory_nef = NefFile::new(String::new(), factory_deploy_sb.to_array()).to_bytes();
    let factory_manifest = make_manifest(
        "Factory",
        vec![
            ContractMethodDescriptor::new(
                "_deploy".to_string(),
                vec![
                    ContractParameterDefinition::new(
                        "data".to_string(),
                        ContractParameterType::Any,
                    )
                    .unwrap(),
                    ContractParameterDefinition::new(
                        "update".to_string(),
                        ContractParameterType::Boolean,
                    )
                    .unwrap(),
                ],
                ContractParameterType::Void,
                0,
                false,
            )
            .unwrap(),
        ],
    );
    let mut factory_call_sb = ScriptBuilder::new();
    factory_call_sb.emit_opcode(OpCode::PUSHNULL);
    factory_call_sb.emit_push(&factory_manifest);
    factory_call_sb.emit_push(&factory_nef);
    factory_call_sb.emit_push_int(3);
    factory_call_sb.emit_pack();
    factory_call_sb.emit_push_int(i64::from(CallFlags::ALL.bits()));
    factory_call_sb.emit_push_string("deploy");
    factory_call_sb.emit_push(&cm.hash().to_bytes());
    factory_call_sb
        .emit_syscall("System.Contract.Call")
        .unwrap();
    factory_call_sb.emit_opcode(OpCode::RET);
    let mut factory_engine = ApplicationEngine::new(
        TriggerType::Application,
        Some(tx2),
        Arc::clone(&snapshot),
        Some(block2),
        settings,
        50_000_000_000,
        None,
        neo_native_contracts::native::composition::default_native_services(),
    )
    .expect("factory engine");
    factory_engine
        .load_script(factory_call_sb.to_array(), CallFlags::ALL, None)
        .unwrap();
    assert_eq!(factory_engine.execute_allow_fault(), VmState::HALT);
    let deploy_events = factory_engine
        .notifications()
        .iter()
        .filter(|n| n.script_hash == cm.hash() && n.event_name == "Deploy")
        .count();
    assert_eq!(deploy_events, 2);
}

#[test]
fn on_balance_changing_preserves_balance_height_when_callback_empties_neo_account() {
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
    let cm = ContractManagement::new();
    let bft = neo_native_contracts::native::NativeHelpers::get_bft_address(
        &settings.standby_validators(),
    );
    let drain_target = UInt160::from([0x77; 20]);
    let ref_acct = UInt160::from([0x78; 20]);

    // Contract whose `onNEP17Payment(from, amount, data)` when receiving GAS reward (`from == Null`)
    // transfers ALL of its existing 10 NEO out to `drain_target`, deleting its NeoAccountState.
    let mut sb = ScriptBuilder::new();
    sb.emit_instruction(OpCode::INITSLOT, &[0x00, 0x03]);
    sb.emit_opcode(OpCode::LDARG0);
    sb.emit_opcode(OpCode::ISNULL);
    sb.emit_jump(OpCode::JMPIF, 3).unwrap();
    sb.emit_opcode(OpCode::RET);
    sb.emit_opcode(OpCode::PUSHNULL);
    sb.emit_push_int(10);
    sb.emit_push(&drain_target.to_bytes());
    sb.emit_syscall("System.Runtime.GetExecutingScriptHash")
        .unwrap();
    sb.emit_push_int(4);
    sb.emit_pack();
    sb.emit_push_int(i64::from(CallFlags::ALL.bits()));
    sb.emit_push_string("transfer");
    sb.emit_push(&neo.hash().to_bytes());
    sb.emit_syscall("System.Contract.Call").unwrap();
    sb.emit_opcode(OpCode::DROP);
    sb.emit_opcode(OpCode::RET);

    let mut manifest = ContractManifest::new("DrainOnReward".to_string());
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

    let mut tx1 = Transaction::new();
    tx1.set_signers(vec![Signer::new(bft, WitnessScope::GLOBAL)]);
    tx1.set_witnesses(vec![Witness::empty()]);
    let mut seed_engine = ApplicationEngine::new(
        TriggerType::Application,
        Some(Arc::new(tx1)),
        Arc::clone(&snapshot),
        Some(genesis.clone()),
        settings.clone(),
        50_000_000_000,
        None,
        neo_native_contracts::native::composition::default_native_services(),
    )
    .expect("seed engine");
    seed_engine
        .load_script(vec![OpCode::RET.byte()], CallFlags::ALL, None)
        .unwrap();
    let deployed = seed_engine
        .call_native_contract(
            cm.hash(),
            "deploy",
            &[nef.to_bytes(), manifest_bytes, Vec::new()],
        )
        .expect("deploy");
    let fields_item =
        neo_vm::BinarySerializer::deserialize(&deployed, seed_engine.execution_limits(), None)
            .unwrap();
    let contract_hash =
        UInt160::from_bytes(&fields_item.as_array().unwrap()[2].as_bytes().unwrap()).unwrap();
    // Fund contract with 10 NEO at block 0 and BFT holds remaining NEO.
    let empty_data = neo_vm::BinarySerializer::serialize(
        &neo_vm::StackItem::null(),
        seed_engine.execution_limits(),
    )
    .unwrap();
    seed_engine
        .call_native_contract(
            neo.hash(),
            "transfer",
            &[
                bft.to_bytes(),
                contract_hash.to_bytes(),
                BigInt::from(10).to_signed_bytes_le(),
                empty_data.clone(),
            ],
        )
        .expect("seed 10 NEO");
    seed_engine.process_pending_native_calls().expect("cb");
    assert_eq!(seed_engine.execute_allow_fault(), VmState::HALT);

    // Advance to block 5 with GasPerBlock so `contract_hash` earns a GAS reward on transfer.
    let mut block5 = genesis;
    block5.header.set_index(5);
    block5.header.set_timestamp(75_000);
    let mut persist5 = ApplicationEngine::new(
        TriggerType::OnPersist,
        None,
        Arc::clone(&snapshot),
        Some(block5.clone()),
        settings.clone(),
        50_000_000_000,
        None,
        neo_native_contracts::native::composition::default_native_services(),
    )
    .expect("persist5");
    persist5.native_on_persist().expect("on_persist 5");

    let mut tx5 = Transaction::new();
    tx5.set_signers(vec![Signer::new(bft, WitnessScope::GLOBAL)]);
    tx5.set_witnesses(vec![Witness::empty()]);
    let mut attack_engine = ApplicationEngine::new(
        TriggerType::Application,
        Some(Arc::new(tx5)),
        Arc::clone(&snapshot),
        Some(block5),
        settings,
        50_000_000_000,
        None,
        neo_native_contracts::native::composition::default_native_services(),
    )
    .expect("attack engine");
    attack_engine
        .load_script(vec![OpCode::RET.byte()], CallFlags::ALL, None)
        .unwrap();
    // Transfer 5 NEO to `contract_hash` AND 5 NEO to fresh `ref_acct` at block 5.
    attack_engine
        .call_native_contract(
            neo.hash(),
            "transfer",
            &[
                bft.to_bytes(),
                contract_hash.to_bytes(),
                BigInt::from(5).to_signed_bytes_le(),
                empty_data.clone(),
            ],
        )
        .expect("transfer into draining contract");
    attack_engine.process_pending_native_calls().expect("cb5");
    attack_engine
        .call_native_contract(
            neo.hash(),
            "transfer",
            &[
                bft.to_bytes(),
                ref_acct.to_bytes(),
                BigInt::from(5).to_signed_bytes_le(),
                empty_data,
            ],
        )
        .expect("transfer into ref_acct");
    attack_engine
        .process_pending_native_calls()
        .expect("cb5_ref");
    assert_eq!(attack_engine.execute_allow_fault(), VmState::HALT);

    assert_eq!(
        neo.balance_of_snapshot(attack_engine.snapshot_cache().as_ref(), &contract_hash)
            .unwrap(),
        BigInt::from(5)
    );
    let contract_bonus = neo
        .unclaimed_gas(attack_engine.snapshot_cache().as_ref(), &contract_hash, 6)
        .unwrap();
    let ref_bonus = neo
        .unclaimed_gas(attack_engine.snapshot_cache().as_ref(), &ref_acct, 6)
        .unwrap();
    assert!(contract_bonus > BigInt::from(0));
    assert_eq!(
        contract_bonus, ref_bonus,
        "unclaimed GAS at block 6 must match block-5 receipt (balance_height must not reset to 0)"
    );
}
