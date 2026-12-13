use super::*;
use neo_primitives::{CallFlags, ContractParameterType, TriggerType, WitnessScope};
use neo_protocol::ProtocolSettings;
use neo_protocol::payloads::{Signer, Transaction};
use neo_smart_contract::contract_state::NefFile;
use neo_smart_contract::manifest::{
    ContractAbi, ContractManifest, ContractMethodDescriptor, ContractParameterDefinition,
};
use neo_storage::persistence::PersistenceDataCache;
use neo_vm::OpCode;
use std::sync::Arc;

#[test]
fn neo_transfer_emits_neo_transfer_and_invokes_payment_before_gas_mints() {
    let settings = ProtocolSettings::testnet();
    let snapshot = Arc::new(PersistenceDataCache::new(false));
    let genesis = crate::genesis::create_genesis_block(&settings);

    let mut persist = ApplicationEngine::new(
        TriggerType::OnPersist,
        None,
        Arc::clone(&snapshot),
        Some(genesis.clone()),
        settings.clone(),
        50_000_000_000,
        None,
        crate::native::composition::default_native_services(),
    )
    .expect("persist engine");
    persist.native_on_persist().expect("on persist");

    // Deploy contract that deploys its own empty onNEP17Payment and holds NEO.
    let mut manifest = ContractManifest::new("SenderContract".to_string());
    let on_payment = ContractMethodDescriptor::new(
        "onNEP17Payment".to_string(),
        vec![
            ContractParameterDefinition::new("from".to_string(), ContractParameterType::Hash160)
                .unwrap(),
            ContractParameterDefinition::new("amount".to_string(), ContractParameterType::Integer)
                .unwrap(),
            ContractParameterDefinition::new("data".to_string(), ContractParameterType::Any)
                .unwrap(),
        ],
        ContractParameterType::Void,
        0,
        false,
    )
    .unwrap();
    manifest.abi = ContractAbi::new(vec![on_payment], Vec::new());
    let nef = NefFile::new(
        String::new(),
        vec![OpCode::INITSLOT.byte(), 0x00, 0x03, OpCode::RET.byte()],
    );
    let manifest_bytes = manifest.to_json().unwrap().to_string().into_bytes();

    let bft = crate::native::NativeHelpers::get_bft_address(&settings.standby_validators());
    let mut tx = Transaction::new();
    tx.set_signers(vec![Signer::new(bft, WitnessScope::GLOBAL)]);
    let tx_arc: Arc<dyn neo_primitives::Verifiable> = Arc::new(tx);

    let mut engine = ApplicationEngine::new(
        TriggerType::Application,
        Some(Arc::clone(&tx_arc)),
        Arc::clone(&snapshot),
        Some(genesis.clone()),
        settings.clone(),
        50_000_000_000,
        None,
        crate::native::composition::default_native_services(),
    )
    .expect("engine");
    engine
        .load_script(vec![OpCode::RET.byte()], CallFlags::ALL, None)
        .expect("script");
    let cm = crate::native::contract_management::ContractManagement::new();
    let deployed_bytes = engine
        .call_native_contract(
            cm.hash(),
            "deploy",
            &[nef.to_bytes(), manifest_bytes, Vec::new()],
        )
        .expect("deploy");
    let value = neo_vm::BinarySerializer::deserialize_stack_value(&deployed_bytes).unwrap();
    let mut sender_contract = neo_smart_contract::ContractState::default();
    sender_contract.from_stack_value(value).unwrap();

    let neo = NeoToken::new();
    let empty_data =
        neo_vm::BinarySerializer::serialize(&StackItem::null(), engine.execution_limits()).unwrap();
    engine
        .call_native_contract(
            neo.hash(),
            "transfer",
            &[
                bft.to_bytes(),
                sender_contract.hash.to_bytes(),
                BigInt::from(1000).to_signed_bytes_le(),
                empty_data.clone(),
            ],
        )
        .expect("seed neo");
    engine
        .process_pending_native_calls()
        .expect("process callback");
    assert_eq!(engine.execute_allow_fault(), neo_vm::VmState::HALT);

    // Advance block so accrued GAS reward > 0 on sender_contract's transfer out.
    let mut block2 = genesis;
    block2.header.set_index(2);
    block2
        .header
        .set_timestamp(block2.header.timestamp() + 15_000);
    let mut tx2 = Transaction::new();
    tx2.set_signers(vec![Signer::new(bft, WitnessScope::GLOBAL)]);
    let mut engine2 = ApplicationEngine::new(
        TriggerType::Application,
        Some(Arc::new(tx2)),
        Arc::clone(&snapshot),
        Some(block2),
        settings,
        50_000_000_000,
        None,
        crate::native::composition::default_native_services(),
    )
    .expect("engine2");
    let sender_arc = Arc::new(sender_contract.clone());
    engine2
        .load_script_with_state(vec![OpCode::RET.byte()], -1, 0, move |state| {
            state.call_flags = CallFlags::ALL;
            state.script_hash = Some(sender_arc.hash);
            state.native_calling_script_hash = Some(sender_arc.hash);
            state.contract = Some(Arc::clone(&sender_arc));
        })
        .expect("load sender script");
    let transfer_ret = engine2
        .call_native_contract(
            neo.hash(),
            "transfer",
            &[
                sender_contract.hash.to_bytes(),
                bft.to_bytes(),
                BigInt::from(500).to_signed_bytes_le(),
                empty_data,
            ],
        )
        .expect("transfer from contract");
    assert_eq!(transfer_ret, vec![1]);

    // C# v3.11.2 NeoToken.PostTransferAsync emits NEO Transfer (followed by
    // to.onNEP17Payment if `to` is a contract) BEFORE minting accrued GAS
    // rewards for sender and recipient.
    let names: Vec<(&str, UInt160)> = engine2
        .notifications()
        .iter()
        .map(|n| (n.event_name.as_str(), n.script_hash))
        .collect();
    let gas_hash = crate::native::gas_token::GasToken::new().hash();
    assert_eq!(
        names,
        vec![
            ("Transfer", neo.hash()),
            ("Transfer", gas_hash),
            ("Transfer", gas_hash),
        ]
    );
}

#[test]
fn neo_transfer_reentrant_on_nep17_payment_prevents_inflation_and_preserves_vote() {
    use neo_cryptography::{ECC, ECCurve};
    use neo_vm::ScriptBuilder;

    fn deploy_reentrant_sender(
        engine: &mut ApplicationEngine,
        manifest_name: &str,
        script: Vec<u8>,
    ) -> neo_smart_contract::ContractState {
        let mut manifest = ContractManifest::new(manifest_name.to_string());
        manifest.permissions = vec![neo_smart_contract::manifest::ContractPermission::new(
            neo_smart_contract::manifest::ContractPermissionDescriptor::Wildcard,
            neo_smart_contract::manifest::WildCardContainer::Wildcard,
        )];
        let on_payment = ContractMethodDescriptor::new(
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
        .unwrap();
        manifest.abi = ContractAbi::new(vec![on_payment], Vec::new());
        let nef = NefFile::new(String::new(), script);
        let manifest_bytes = manifest.to_json().unwrap().to_string().into_bytes();
        let cm = crate::native::contract_management::ContractManagement::new();
        let deployed_bytes = engine
            .call_native_contract(
                cm.hash(),
                "deploy",
                &[nef.to_bytes(), manifest_bytes, Vec::new()],
            )
            .expect("deploy");
        let value = neo_vm::BinarySerializer::deserialize_stack_value(&deployed_bytes).unwrap();
        let mut state = neo_smart_contract::ContractState::default();
        state.from_stack_value(value).unwrap();
        state
    }

    let neo = NeoToken::new();
    let third_party = UInt160::from([0x77; 20]);

    // Scenario A: reentrant transfer within remaining balance conserves total NEO,
    // while overdrawing across outer + inner transfers fails cleanly (no inflation).
    for (inner_amount, should_succeed) in [(400i64, true), (600i64, false)] {
        let mut settings = ProtocolSettings::testnet();
        settings.hardforks.insert(Hardfork::HfEchidna, 0);
        let snapshot = Arc::new(PersistenceDataCache::new(false));
        let genesis = crate::genesis::create_genesis_block(&settings);
        let mut persist = ApplicationEngine::new(
            TriggerType::OnPersist,
            None,
            Arc::clone(&snapshot),
            Some(genesis.clone()),
            settings.clone(),
            50_000_000_000,
            None,
            crate::native::composition::default_native_services(),
        )
        .expect("persist");
        persist.native_on_persist().expect("on persist");

        let bft = crate::native::NativeHelpers::get_bft_address(&settings.standby_validators());
        let mut tx = Transaction::new();
        tx.set_signers(vec![Signer::new(bft, WitnessScope::GLOBAL)]);
        let mut engine = ApplicationEngine::new(
            TriggerType::Application,
            Some(Arc::new(tx)),
            Arc::clone(&snapshot),
            Some(genesis.clone()),
            settings.clone(),
            50_000_000_000,
            None,
            crate::native::composition::default_native_services(),
        )
        .expect("engine");
        engine
            .load_script(vec![OpCode::RET.byte()], CallFlags::ALL, None)
            .expect("script");

        let mut sb = ScriptBuilder::new();
        sb.emit_instruction(OpCode::INITSLOT, &[0x00, 0x03]);
        // Only trigger reentrancy on GAS mint callbacks (`from == Null`), skipping initial seed.
        sb.emit_opcode(OpCode::LDARG0);
        sb.emit_opcode(OpCode::ISNULL);
        sb.emit_jump(OpCode::JMPIF, 3).unwrap();
        sb.emit_opcode(OpCode::RET);
        sb.emit_opcode(OpCode::PUSHNULL);
        sb.emit_push_int(inner_amount);
        sb.emit_push(&third_party.to_bytes());
        sb.emit_syscall("System.Runtime.GetExecutingScriptHash")
            .unwrap();
        sb.emit_push_int(4);
        sb.emit_pack();
        sb.emit_push_int(i64::from(CallFlags::ALL.bits()));
        sb.emit_push_string("transfer");
        sb.emit_push(&neo.hash().to_bytes());
        sb.emit_syscall("System.Contract.Call").unwrap();
        sb.emit_opcode(OpCode::ASSERT);
        sb.emit_opcode(OpCode::RET);

        let sender_contract = deploy_reentrant_sender(&mut engine, "ReentXfer", sb.to_array());
        let empty_data =
            neo_vm::BinarySerializer::serialize(&StackItem::null(), engine.execution_limits())
                .unwrap();
        engine
            .call_native_contract(
                neo.hash(),
                "transfer",
                &[
                    bft.to_bytes(),
                    sender_contract.hash.to_bytes(),
                    BigInt::from(1000).to_signed_bytes_le(),
                    empty_data.clone(),
                ],
            )
            .expect("seed neo");
        engine.process_pending_native_calls().expect("callbacks");
        assert_eq!(engine.execute_allow_fault(), neo_vm::VmState::HALT);

        let mut block2 = genesis;
        block2.header.set_index(2);
        block2
            .header
            .set_timestamp(block2.header.timestamp() + 15_000);
        let mut tx2 = Transaction::new();
        tx2.set_signers(vec![Signer::new(bft, WitnessScope::GLOBAL)]);
        let mut engine2 = ApplicationEngine::new(
            TriggerType::Application,
            Some(Arc::new(tx2)),
            Arc::clone(&snapshot),
            Some(block2),
            settings,
            50_000_000_000,
            None,
            crate::native::composition::default_native_services(),
        )
        .expect("engine2");
        let sender_arc = Arc::new(sender_contract.clone());
        engine2
            .load_script_with_state(vec![OpCode::RET.byte()], -1, 0, move |state| {
                state.call_flags = CallFlags::ALL;
                state.script_hash = Some(sender_arc.hash);
                state.native_calling_script_hash = Some(sender_arc.hash);
                state.contract = Some(Arc::clone(&sender_arc));
            })
            .expect("load sender");
        let res = engine2.call_native_contract(
            neo.hash(),
            "transfer",
            &[
                sender_contract.hash.to_bytes(),
                third_party.to_bytes(),
                BigInt::from(500).to_signed_bytes_le(),
                empty_data,
            ],
        );
        assert_eq!(res.is_ok(), should_succeed);
        if should_succeed {
            let snap = engine2.snapshot_cache();
            let rem = neo
                .get_account_state(snap.as_ref(), &sender_contract.hash)
                .unwrap()
                .map_or(BigInt::zero(), |s| s.balance);
            let got = neo
                .get_account_state(snap.as_ref(), &third_party)
                .unwrap()
                .map_or(BigInt::zero(), |s| s.balance);
            assert_eq!(rem, BigInt::from(100));
            assert_eq!(got, BigInt::from(900));
        }
    }

    // Scenario B: reentrant vote inside onNEP17Payment must survive outer transfer.
    let mut settings = ProtocolSettings::testnet();
    settings.hardforks.insert(Hardfork::HfEchidna, 0);
    let snapshot = Arc::new(PersistenceDataCache::new(false));
    let genesis = crate::genesis::create_genesis_block(&settings);
    let mut persist = ApplicationEngine::new(
        TriggerType::OnPersist,
        None,
        Arc::clone(&snapshot),
        Some(genesis.clone()),
        settings.clone(),
        50_000_000_000,
        None,
        crate::native::composition::default_native_services(),
    )
    .expect("persist");
    persist.native_on_persist().expect("on persist");

    let cand_pk = ECC::generate_public_key(&[0x3b; 32], ECCurve::Secp256r1).expect("cand pk");
    let cand_account =
        neo_smart_contract::Contract::create_signature_contract(cand_pk.clone()).script_hash();
    let bft = crate::native::NativeHelpers::get_bft_address(&settings.standby_validators());
    let mut tx = Transaction::new();
    tx.set_signers(vec![
        Signer::new(bft, WitnessScope::GLOBAL),
        Signer::new(cand_account, WitnessScope::GLOBAL),
    ]);
    let mut engine = ApplicationEngine::new(
        TriggerType::Application,
        Some(Arc::new(tx)),
        Arc::clone(&snapshot),
        Some(genesis.clone()),
        settings.clone(),
        200_000_000_000,
        None,
        crate::native::composition::default_native_services(),
    )
    .expect("engine");
    engine
        .load_script(vec![OpCode::RET.byte()], CallFlags::ALL, None)
        .expect("script");
    // Fund candidate account with GAS and register it.
    let gas = GasToken::new();
    let empty_data =
        neo_vm::BinarySerializer::serialize(&StackItem::null(), engine.execution_limits()).unwrap();
    engine
        .call_native_contract(
            gas.hash(),
            "transfer",
            &[
                bft.to_bytes(),
                cand_account.to_bytes(),
                BigInt::from(NeoToken::DEFAULT_REGISTER_PRICE).to_signed_bytes_le(),
                empty_data.clone(),
            ],
        )
        .expect("fund candidate");
    assert_eq!(
        engine
            .call_native_contract(neo.hash(), "registerCandidate", &[cand_pk.to_bytes()])
            .expect("register"),
        vec![1]
    );

    let mut sb = ScriptBuilder::new();
    sb.emit_instruction(OpCode::INITSLOT, &[0x00, 0x03]);
    sb.emit_opcode(OpCode::LDARG0);
    sb.emit_opcode(OpCode::ISNULL);
    sb.emit_jump(OpCode::JMPIF, 3).unwrap();
    sb.emit_opcode(OpCode::RET);
    sb.emit_push(&cand_pk.to_bytes());
    sb.emit_syscall("System.Runtime.GetExecutingScriptHash")
        .unwrap();
    sb.emit_push_int(2);
    sb.emit_pack();
    sb.emit_push_int(i64::from(CallFlags::ALL.bits()));
    sb.emit_push_string("vote");
    sb.emit_push(&neo.hash().to_bytes());
    sb.emit_syscall("System.Contract.Call").unwrap();
    sb.emit_opcode(OpCode::ASSERT);
    sb.emit_opcode(OpCode::RET);

    let sender_contract = deploy_reentrant_sender(&mut engine, "ReentVote", sb.to_array());
    engine
        .call_native_contract(
            neo.hash(),
            "transfer",
            &[
                bft.to_bytes(),
                sender_contract.hash.to_bytes(),
                BigInt::from(1000).to_signed_bytes_le(),
                empty_data.clone(),
            ],
        )
        .expect("seed neo");
    engine.process_pending_native_calls().expect("callbacks");
    assert_eq!(engine.execute_allow_fault(), neo_vm::VmState::HALT);

    let mut block2 = genesis;
    block2.header.set_index(2);
    block2
        .header
        .set_timestamp(block2.header.timestamp() + 15_000);
    let mut tx2 = Transaction::new();
    tx2.set_signers(vec![Signer::new(bft, WitnessScope::GLOBAL)]);
    let mut engine2 = ApplicationEngine::new(
        TriggerType::Application,
        Some(Arc::new(tx2)),
        Arc::clone(&snapshot),
        Some(block2),
        settings,
        50_000_000_000,
        None,
        crate::native::composition::default_native_services(),
    )
    .expect("engine2");
    let sender_arc = Arc::new(sender_contract.clone());
    engine2
        .load_script_with_state(vec![OpCode::RET.byte()], -1, 0, move |state| {
            state.call_flags = CallFlags::ALL;
            state.script_hash = Some(sender_arc.hash);
            state.native_calling_script_hash = Some(sender_arc.hash);
            state.contract = Some(Arc::clone(&sender_arc));
        })
        .expect("load sender");
    assert_eq!(
        engine2
            .call_native_contract(
                neo.hash(),
                "transfer",
                &[
                    sender_contract.hash.to_bytes(),
                    third_party.to_bytes(),
                    BigInt::from(400).to_signed_bytes_le(),
                    empty_data,
                ],
            )
            .expect("outer transfer"),
        vec![1]
    );
    let snap = engine2.snapshot_cache();
    let acct = neo
        .get_account_state(snap.as_ref(), &sender_contract.hash)
        .unwrap()
        .expect("account state");
    assert_eq!(acct.balance, BigInt::from(600));
    assert_eq!(acct.vote_to, Some(cand_pk.clone()));
    let cand_state = neo
        .get_candidate_state(snap.as_ref(), &cand_pk)
        .unwrap()
        .expect("cand state");
    assert_eq!(cand_state.votes, BigInt::from(600));

    // Scenario C: zero-amount and self-transfers with 0 accrued GAS reward
    // must still persist updated balance_height (C# GetAndChange parity).
    let mut settings = ProtocolSettings::testnet();
    settings.hardforks.insert(Hardfork::HfEchidna, 0);
    let snapshot = Arc::new(PersistenceDataCache::new(false));
    let genesis = crate::genesis::create_genesis_block(&settings);
    let mut persist = ApplicationEngine::new(
        TriggerType::OnPersist,
        None,
        Arc::clone(&snapshot),
        Some(genesis.clone()),
        settings.clone(),
        50_000_000_000,
        None,
        crate::native::composition::default_native_services(),
    )
    .expect("persist");
    persist.native_on_persist().expect("on persist");

    let bft = crate::native::NativeHelpers::get_bft_address(&settings.standby_validators());
    let alice = UInt160::from([0x77; 20]);
    let mut tx_seed = Transaction::new();
    tx_seed.set_signers(vec![Signer::new(bft, WitnessScope::GLOBAL)]);
    let mut seed_engine = ApplicationEngine::new(
        TriggerType::Application,
        Some(Arc::new(tx_seed)),
        Arc::clone(&snapshot),
        Some(genesis.clone()),
        settings.clone(),
        50_000_000_000,
        None,
        crate::native::composition::default_native_services(),
    )
    .expect("seed engine");
    let empty_data =
        neo_vm::BinarySerializer::serialize(&StackItem::null(), seed_engine.execution_limits())
            .unwrap();
    seed_engine
        .call_native_contract(
            neo.hash(),
            "transfer",
            &[
                bft.to_bytes(),
                alice.to_bytes(),
                BigInt::from(1).to_signed_bytes_le(),
                empty_data.clone(),
            ],
        )
        .expect("seed 1 NEO");

    // Advance 1 block: 1 NEO * 5_00000000 * 10% / 100_000_000 == 0 datoshi.
    let mut block1 = genesis.clone();
    block1.header.set_index(1);
    block1
        .header
        .set_timestamp(genesis.header.timestamp() + 15_000);
    let mut tx_self = Transaction::new();
    tx_self.set_signers(vec![Signer::new(alice, WitnessScope::GLOBAL)]);
    let mut self_engine = ApplicationEngine::new(
        TriggerType::Application,
        Some(Arc::new(tx_self)),
        Arc::clone(&snapshot),
        Some(block1.clone()),
        settings.clone(),
        50_000_000_000,
        None,
        crate::native::composition::default_native_services(),
    )
    .expect("self engine");
    self_engine
        .call_native_contract(
            neo.hash(),
            "transfer",
            &[
                alice.to_bytes(),
                alice.to_bytes(),
                BigInt::from(1).to_signed_bytes_le(),
                empty_data.clone(),
            ],
        )
        .expect("self transfer");
    let acct_after_self = neo
        .get_account_state(self_engine.snapshot_cache().as_ref(), &alice)
        .unwrap()
        .expect("alice state");
    assert_eq!(acct_after_self.balance_height, 1);

    // Advance another block and perform a 0-amount transfer -> balance_height updates to 2.
    let mut block2 = block1;
    block2.header.set_index(2);
    block2
        .header
        .set_timestamp(block2.header.timestamp() + 15_000);
    let mut tx_zero = Transaction::new();
    tx_zero.set_signers(vec![Signer::new(alice, WitnessScope::GLOBAL)]);
    let mut zero_engine = ApplicationEngine::new(
        TriggerType::Application,
        Some(Arc::new(tx_zero)),
        Arc::clone(&snapshot),
        Some(block2),
        settings,
        50_000_000_000,
        None,
        crate::native::composition::default_native_services(),
    )
    .expect("zero engine");
    zero_engine
        .call_native_contract(
            neo.hash(),
            "transfer",
            &[
                alice.to_bytes(),
                UInt160::from([0x88; 20]).to_bytes(),
                BigInt::zero().to_signed_bytes_le(),
                empty_data,
            ],
        )
        .expect("zero transfer");
    let acct_after_zero = neo
        .get_account_state(zero_engine.snapshot_cache().as_ref(), &alice)
        .unwrap()
        .expect("alice state");
    assert_eq!(acct_after_zero.balance_height, 2);
}
